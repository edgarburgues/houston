//! The security property behind process-isolated plugins: a WASM guest that
//! loops forever must be KILLED, not merely abandoned. With the old
//! thread-based host the call timed out but the runaway thread kept a CPU core
//! pegged for the rest of the session, and wasm fuel/epoch interruption is
//! unusable here (its trap aborts the whole process on this toolchain).
//!
//! These tests drive the real binary through `houston wasm-host`, so they cover
//! the actual parent/child protocol rather than a stand-in.

use houston_api as api;
use houston_plugins::ProcHost;
use std::time::{Duration, Instant};

/// A guest whose `houston_call` never returns.
const SPINNER: &str = r#"(module
  (memory (export "memory") 1)
  (func (export "houston_alloc") (param i32) (result i32) (i32.const 0))
  (func (export "houston_call") (param i32) (param i32) (result i64)
    (loop $l br $l) (i64.const 0))
)"#;

/// A well-behaved guest that answers with a fixed Response.
fn responder(json: &str) -> String {
    let off = 1024u64;
    let packed = (off << 32) | json.len() as u64;
    let escaped: String = json.bytes().map(|b| format!("\\{b:02x}")).collect();
    format!(
        r#"(module
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 8192))
  (data (i32.const {off}) "{escaped}")
  (func (export "houston_alloc") (param $len i32) (result i32)
    (local $p i32)
    global.get $bump local.set $p
    global.get $bump local.get $len i32.add global.set $bump
    local.get $p)
  (func (export "houston_call") (param i32) (param i32) (result i64) (i64.const {packed}))
)"#
    )
}

fn host_for(source: &str, timeout: Duration) -> (ProcHost, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let module = dir.path().join("guest.wat");
    std::fs::write(&module, source).unwrap();
    let exe = std::path::PathBuf::from(env!("CARGO_BIN_EXE_houston"));
    (ProcHost::new(exe, module, timeout), dir)
}

fn render() -> api::Call {
    api::Call::Render { req: api::RenderRequest { api: api::API_VERSION, ..Default::default() } }
}

#[test]
fn a_runaway_guest_is_killed_not_left_spinning() {
    let (host, _dir) = host_for(SPINNER, Duration::from_millis(400));
    assert!(!host.is_running(), "nothing spawns until the first call");

    let t0 = Instant::now();
    let err = host.call(&render()).expect_err("a spinning guest must not return Ok");
    let waited = t0.elapsed();

    assert!(err.to_string().contains("timed out"), "unexpected error: {err}");
    // The UI is not held hostage: the call returns near the timeout, not later.
    assert!(waited < Duration::from_secs(5), "call took {waited:?}");
    // THE point: no child survives to burn a core.
    assert!(!host.is_running(), "the runaway child must be dead, not abandoned");
    assert!(host.pid().is_none());
}

#[test]
fn the_host_recovers_after_killing_a_runaway() {
    // A timeout must not poison the widget: the next call gets a fresh child.
    let (spin, _d1) = host_for(SPINNER, Duration::from_millis(300));
    assert!(spin.call(&render()).is_err());
    assert!(spin.call(&render()).is_err(), "a second attempt still times out cleanly");
    assert!(!spin.is_running());

    let json = r#"{"title":"alive","lines":[{"spans":[{"text":"ok"}]}]}"#;
    let (good, _d2) = host_for(&responder(json), Duration::from_secs(10));
    let r = good.call(&render()).expect("a healthy guest answers");
    assert_eq!(r.title.as_deref(), Some("alive"));
    assert!(good.is_running(), "a healthy child stays up for the next call");
    // State persists across calls: the same child answers again.
    let pid = good.pid();
    assert!(good.call(&render()).is_ok());
    assert_eq!(good.pid(), pid, "the child is reused, not respawned per call");
}

#[test]
fn a_broken_module_fails_without_leaving_a_child() {
    let (host, _dir) = host_for("(module (func))", Duration::from_secs(5));
    // No `memory`/`houston_alloc` exports: the child reports and exits.
    assert!(host.call(&render()).is_err());
    assert!(!host.is_running());
}

#[test]
fn a_hung_start_cannot_block_a_request_larger_than_the_pipe() {
    let start_loop = r#"(module
      (func $start (loop $forever br $forever)) (start $start)
    )"#;
    let (host, _dir) = host_for(start_loop, Duration::from_millis(400));
    // A start function is guest code that runs at instantiation, so it is
    // bounded by the STARTUP budget; shorten it so the test stays quick.
    let host = host.with_startup_timeout(Duration::from_millis(400));
    let call = api::Call::Render {
        req: api::RenderRequest {
            settings: serde_json::json!({"large": "x".repeat(2 << 20)}),
            ..Default::default()
        },
    };
    let started = Instant::now();
    assert!(host.call(&call).unwrap_err().to_string().contains("timed out"));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(!host.is_running());
}

#[test]
fn dropping_the_host_reaps_its_child() {
    let json = r#"{"lines":[]}"#;
    let (host, _dir) = host_for(&responder(json), Duration::from_secs(10));
    host.call(&render()).unwrap();
    let pid = host.pid().expect("a child is live");
    drop(host);
    // The pid must no longer be a live houston process. Give the OS a moment to
    // finish the kill+reap before looking.
    std::thread::sleep(Duration::from_millis(300));
    assert!(!pid_is_live(pid), "pid {pid} outlived its host");
}

/// Pack a reply pointer and length the way `houston_call` returns them.
fn packed(off: u64, len: usize) -> u64 {
    (off << 32) | len as u64
}

/// Hex-escape bytes for a WAT data segment.
fn wat_bytes(s: &str) -> String {
    s.bytes().map(|b| format!("\\{b:02x}")).collect()
}

/// A guest that asks for 256 MiB more memory and reports whether it got it.
/// Without store limits `memory.grow` succeeds (wasmtime allows up to 4 GiB),
/// and the guest is free to touch all of it within one call's timeout. 256 MiB
/// is deliberately under the child's job-object ceiling, so this exercises the
/// store limits and not the backstop behind them.
#[test]
fn a_memory_bomb_is_refused_its_memory() {
    let (grew, refused) = (r#"{"title":"grew"}"#, r#"{"title":"refused"}"#);
    let wat = format!(
        r#"(module
  (memory (export "memory") 1)
  (data (i32.const 1024) "{g}")
  (data (i32.const 2048) "{r}")
  (func (export "houston_alloc") (param i32) (result i32) (i32.const 8192))
  (func (export "houston_call") (param i32) (param i32) (result i64)
    (if (result i64) (i32.eq (memory.grow (i32.const 4096)) (i32.const -1))
      (then (i64.const {pr}))
      (else (i64.const {pg})))))"#,
        g = wat_bytes(grew),
        r = wat_bytes(refused),
        pg = packed(1024, grew.len()),
        pr = packed(2048, refused.len()),
    );
    let (host, _dir) = host_for(&wat, Duration::from_secs(10));
    let r = host.call(&render()).expect("the guest answers either way");
    assert_eq!(r.title.as_deref(), Some("refused"), "a guest must not get 256 MiB of memory");
    assert!(host.is_running(), "a refused grow is not a crash");

    // And a module that DECLARES more than the cap cannot even start.
    let (big, _d2) = host_for(
        r#"(module (memory (export "memory") 2000)
  (func (export "houston_alloc") (param i32) (result i32) (i32.const 0))
  (func (export "houston_call") (param i32) (param i32) (result i64) (i64.const 0)))"#,
        Duration::from_secs(10),
    );
    assert!(big.call(&render()).is_err(), "125 MiB of initial memory is over the 64 MiB cap");
    assert!(!big.is_running());
}

/// `{"error": ...}` is the guest failing ONE call; the child is healthy. It used
/// to be killed and respawned like a hung one, which threw away the plugin's
/// state on every error (and contradicted serve_stdio's own doc comment).
#[test]
fn a_guest_error_does_not_cost_a_respawn() {
    let ok = r#"{"title":"second call"}"#;
    // Traps on its FIRST call only. A respawned child starts the count again
    // and traps again, so the second call succeeds only in the same process.
    let wat = format!(
        r#"(module
  (memory (export "memory") 1)
  (global $n (mut i32) (i32.const 0))
  (data (i32.const 1024) "{d}")
  (func (export "houston_alloc") (param i32) (result i32) (i32.const 8192))
  (func (export "houston_call") (param i32) (param i32) (result i64)
    global.get $n i32.const 1 i32.add global.set $n
    (if (i32.eq (global.get $n) (i32.const 1)) (then unreachable))
    (i64.const {p})))"#,
        d = wat_bytes(ok),
        p = packed(1024, ok.len()),
    );
    let (host, _dir) = host_for(&wat, Duration::from_secs(10));
    let err = host.call(&render()).expect_err("the first call traps");
    assert!(format!("{err:#}").contains("trapped"), "the guest's own error comes back: {err:#}");
    let pid = host.pid().expect("the child survives a guest error");
    let r = host.call(&render()).expect("same child, state intact, second call answers");
    assert_eq!(r.title.as_deref(), Some("second call"));
    assert_eq!(host.pid(), Some(pid), "no respawn after a guest error");
}

/// A reply over the 4 MiB cap is refused in the PARENT without reading it all,
/// and the child that produced it is dropped.
#[test]
fn an_oversized_reply_is_refused_not_buffered() {
    const N: usize = 5 << 20; // 5 MiB of 'x' inside a title
    let wat = format!(
        r#"(module
  (memory (export "memory") 100)
  (data (i32.const 0) "{head}")
  (func (export "houston_alloc") (param i32) (result i32) (i32.const 6000000))
  (func (export "houston_call") (param i32) (param i32) (result i64)
    (memory.fill (i32.const 10) (i32.const 120) (i32.const {N}))
    (i32.store16 (i32.const {tail}) (i32.const 0x7d22))
    (i64.const {p})))"#,
        head = wat_bytes(r#"{"title":""#),
        tail = 10 + N,
        p = packed(0, 10 + N + 2),
    );
    let (host, _dir) = host_for(&wat, Duration::from_secs(20));
    let err = host.call(&render()).expect_err("a 5 MiB reply must not be accepted");
    assert!(err.to_string().contains("exceeds"), "says why: {err:#}");
    assert!(!host.is_running(), "a child that broke the protocol is dropped");
}

/// Compiling the module is the host's work, not the guest's, and it grows with
/// the module. Charged to the first call's timeout, a big enough plugin was
/// killed before it ever answered, then recompiled and killed again on every
/// call. Startup now has its own budget, marked by a ready line.
///
/// The proof needs startup to take longer than the call timeout, and how long a
/// given module takes to compile depends on the machine: 1500 functions took
/// well over 150 ms here and 62 ms on GitHub's arm64 runner, which failed the
/// v2.2.0 release build as "too fast to prove anything". So the module grows
/// (×4 per round) until it is slow enough to prove the point on THIS machine.
#[test]
fn compiling_a_big_module_does_not_eat_the_first_call_timeout() {
    const CALL_TIMEOUT: Duration = Duration::from_millis(150);
    let reply = r#"{"title":"big"}"#;
    let mut n = 1500;
    loop {
        let mut funcs = String::new();
        for i in 0..n {
            funcs.push_str(&format!(
                "  (func $f{i} (param i32) (result i32) local.get 0 i32.const {i} i32.mul i32.const 7 i32.xor i32.const 3 i32.rotl)\n"
            ));
        }
        let wat = format!(
            r#"(module
  (memory (export "memory") 1)
  (data (i32.const 1024) "{d}")
{funcs}
  (func (export "houston_alloc") (param i32) (result i32) (i32.const 8192))
  (func (export "houston_call") (param i32) (param i32) (result i64) (i64.const {p})))"#,
            d = wat_bytes(reply),
            p = packed(1024, reply.len()),
        );
        let (host, _dir) = host_for(&wat, CALL_TIMEOUT);
        let t = Instant::now();
        let r = host.call(&render()).expect("startup has its own budget; the call itself is instant");
        let first = t.elapsed();
        assert_eq!(r.title.as_deref(), Some("big"));
        // Proven once startup really took longer than the call timeout: with
        // the old accounting, this very call would have failed.
        if first > CALL_TIMEOUT {
            return;
        }
        assert!(n < 100_000, "even {n} functions compiled in {first:?}: cannot prove anything here");
        n *= 4;
    }
}

/// Whether a pid is still a running process (best effort, per platform).
fn pid_is_live(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output();
        match out {
            Ok(o) => {
                let s = String::from_utf8_lossy(&o.stdout);
                s.contains(&pid.to_string())
            }
            Err(_) => false,
        }
    }
    #[cfg(not(windows))]
    {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
            || std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
    }
}
