//! The CLI as a binary: exit codes, unknown verbs and flags, and the
//! sign → verify chain. Driven through the real executable because these are
//! properties of `main`, of argument handling and of the process exit code,
//! none of which a unit test of one verb can see.
//!
//! Every run is sealed into a temp dir: HOUSTON_HOME, the accounts and shared
//! dirs, the home directory and PATH all point inside it, and the default
//! config scope is off. A test that escapes it would touch the real store
//! (it has happened four times; see CLAUDE.md). PATH is emptied so nothing
//! can launch a real `claude`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Sandbox {
    dir: tempfile::TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for d in ["home", "store", "accounts", "shared", "path", "cwd"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        Sandbox { dir }
    }

    fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }

    /// Run `houston <args>` sealed in the sandbox. Killed after 30 s, so a
    /// regression that opens the TUI fails the test instead of hanging it.
    fn run(&self, args: &[&str]) -> Output {
        self.run_env(args, &[])
    }

    fn run_env(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_houston"));
        cmd.args(args)
            .current_dir(self.path("cwd"))
            .env("HOUSTON_HOME", self.path("store"))
            .env("HOUSTON_ACCOUNTS_DIR", self.path("accounts"))
            .env("HOUSTON_SHARED_DIR", self.path("shared"))
            .env("HOUSTON_DEFAULT_SCOPE", "off")
            .env("USERPROFILE", self.path("home"))
            .env("HOME", self.path("home"))
            .env("PATH", self.path("path"))
            // Nothing from the developer's shell that changes behaviour.
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("HOUSTON_SIGNING_KEY")
            .env_remove("HOUSTON_UPDATE_PUBKEY")
            .env_remove("HOUSTON_REPO")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn houston");
        let deadline = Instant::now() + Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("houston {args:?} did not finish in 30 s (did it open the TUI?)");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        child.wait_with_output().unwrap()
    }
}

fn code(o: &Output) -> i32 {
    o.status.code().unwrap_or(-1)
}
fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}
fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// A typo used to open the TUI: first-run provisioning wrote a config, an
/// update check went to the network, and the screen was taken over.
#[test]
fn an_unknown_verb_is_an_error_with_the_verb_list() {
    let s = Sandbox::new();
    for verb in ["frobnicate", "--frobnicate", "doctr"] {
        let o = s.run(&[verb]);
        assert_eq!(code(&o), 2, "{verb}: stderr={}", err(&o));
        assert!(err(&o).contains("unknown command"), "{}", err(&o));
        assert!(err(&o).contains("doctor") && err(&o).contains("retention"), "lists the verbs: {}", err(&o));
    }
    assert!(!s.path("store").join("config-v2.json").exists(), "first-run provisioning must not run");
}

#[test]
fn help_and_version_answer_without_opening_anything() {
    let s = Sandbox::new();
    for h in ["help", "--help", "-h"] {
        let o = s.run(&[h]);
        assert_eq!(code(&o), 0, "{h}");
        assert!(out(&o).contains("usage:") && out(&o).contains("exit codes"), "{h}: {}", out(&o));
    }
    let o = s.run(&["--version"]);
    assert_eq!(code(&o), 0);
    assert!(out(&o).contains(env!("CARGO_PKG_VERSION")));
    // Per-verb help prints that verb's usage.
    let o = s.run(&["doctor", "--help"]);
    assert_eq!(code(&o), 0);
    assert!(out(&o).contains("houston doctor [--fix]"), "{}", out(&o));
}

/// Unknown flags used to be ignored: `provision --minimall` applied the
/// basics preset without a backup.
#[test]
fn an_unknown_flag_is_an_error_and_changes_nothing() {
    let s = Sandbox::new();
    let o = s.run(&["provision", "--minimall"]);
    assert_eq!(code(&o), 2, "{}", err(&o));
    assert!(err(&o).contains("unknown flag \"--minimall\""), "{}", err(&o));
    assert!(err(&o).contains("usage: houston provision"), "{}", err(&o));
    assert!(!s.path("store").join("config-v2.json").exists(), "nothing may be written");
    for args in [&["doctor", "--fixx"][..], &["journal", "--jsno"], &["update", "--chek"], &["scan", "--jsn"]] {
        let o = s.run(args);
        assert_eq!(code(&o), 2, "{args:?}: {}", err(&o));
    }
}

/// A value-taking flag with no value fell through: `--tail` kept the default,
/// `--keep` went on to report as if nothing had been asked.
#[test]
fn a_missing_value_is_an_error() {
    let s = Sandbox::new();
    for args in [&["journal", "--tail"][..], &["retention", "--keep"], &["journal", "--tail", "--json"]] {
        let o = s.run(args);
        assert_eq!(code(&o), 2, "{args:?}: {}", err(&o));
        assert!(err(&o).contains("needs a value"), "{args:?}: {}", err(&o));
    }
}

/// `keygen --help` created a key directory called `--help`; `accounts add
/// --help` registered an account called `--help`.
#[test]
fn help_is_never_taken_as_a_value() {
    let s = Sandbox::new();
    let o = s.run(&["keygen", "--help"]);
    assert_eq!(code(&o), 0, "{}", err(&o));
    assert!(out(&o).contains("usage: houston keygen"), "{}", out(&o));
    assert!(!s.path("cwd").join("--help").exists(), "no directory called --help");

    let o = s.run(&["accounts", "add", "--help"]);
    assert_eq!(code(&o), 0, "{}", err(&o));
    let reg = std::fs::read_to_string(s.path("store").join("accounts.json")).unwrap_or_default();
    assert!(!reg.contains("--help"), "no account called --help: {reg}");
    assert!(!s.path("accounts").join("account---help").exists());

    // A flag-looking account label is refused rather than registered.
    let o = s.run(&["accounts", "add", "-x"]);
    assert_eq!(code(&o), 2);
}

fn keypair(s: &Sandbox) -> (PathBuf, PathBuf) {
    let keys = s.path("keys");
    let o = s.run(&["keygen", keys.to_str().unwrap()]);
    assert_eq!(code(&o), 0, "keygen: {}", err(&o));
    (keys.join("houston.key"), keys.join("houston.pub"))
}

fn write(p: &Path, s: &str) {
    std::fs::write(p, s).unwrap();
}

/// The signature is bound to a release: verifying it for another tag must
/// fail with a non-zero exit, and the matching tag must pass.
#[test]
fn sign_then_verify_rejects_the_wrong_tag() {
    let s = Sandbox::new();
    let (key, pubkey) = keypair(&s);
    let file = s.path("checksums.txt");
    write(&file, "abc  houston.exe\n");
    let (f, k, p) = (file.to_str().unwrap(), key.to_str().unwrap(), pubkey.to_str().unwrap());

    let o = s.run(&["sign", f, "--tag", "v9.9.1", "--key", k]);
    assert_eq!(code(&o), 0, "sign: {}", err(&o));

    let o = s.run(&["verify", f, "--tag", "v9.9.1", "--pubkey", p]);
    assert_eq!(code(&o), 0, "the right tag verifies: {}", err(&o));
    assert!(out(&o).contains("(matches)"));

    let o = s.run(&["verify", f, "--tag", "v9.9.2", "--pubkey", p]);
    assert_eq!(code(&o), 1, "the wrong tag must fail");
    assert!(err(&o).contains("names release v9.9.1, expected v9.9.2"), "{}", err(&o));
    assert!(!out(&o).contains("OK"), "nothing is called OK on a mismatch: {}", out(&o));

    // A tampered file fails too.
    write(&file, "abd  houston.exe\n");
    let o = s.run(&["verify", f, "--tag", "v9.9.1", "--pubkey", p]);
    assert_eq!(code(&o), 1, "a changed file must not verify");
}

/// An explicit `--key` wins over $HOUSTON_SIGNING_KEY. The variable used to
/// win, so a stale one in the shell signed with a key nobody named.
#[test]
fn an_explicit_key_beats_the_environment() {
    let s = Sandbox::new();
    let (key, pubkey) = keypair(&s);
    let file = s.path("checksums.txt");
    write(&file, "x\n");
    let (f, k, p) = (file.to_str().unwrap(), key.to_str().unwrap(), pubkey.to_str().unwrap());
    let o = s.run_env(&["sign", f, "--tag", "v1", "--key", k], &[("HOUSTON_SIGNING_KEY", "not a key at all")]);
    assert_eq!(code(&o), 0, "the named key file is used: {}", err(&o));
    let o = s.run(&["verify", f, "--tag", "v1", "--pubkey", p]);
    assert_eq!(code(&o), 0, "{}", err(&o));
    // Without --key the variable is still honoured (that is how CI signs).
    let o = s.run_env(&["sign", f, "--tag", "v1"], &[("HOUSTON_SIGNING_KEY", "not a key at all")]);
    assert_ne!(code(&o), 0, "the bogus variable is what got used");
}

/// `doctor` exits 1 when it finds a problem, 0 when it does not.
#[test]
fn doctor_exit_code_reflects_problems() {
    let s = Sandbox::new();
    let o = s.run(&["doctor"]);
    assert_eq!(code(&o), 0, "an empty, valid setup has no problems: {}{}", out(&o), err(&o));
    assert!(out(&o).contains("All checks ran."));

    write(&s.path("store").join("config-v2.json"), "{ not json");
    let o = s.run(&["doctor"]);
    assert_eq!(code(&o), 1, "an invalid config is a problem: {}", out(&o));
    assert!(out(&o).contains("problem(s)"), "{}", out(&o));
}

/// The loader skips a program file that does not parse; doctor is where the
/// user finds out which one, instead of the program silently vanishing.
#[test]
fn doctor_names_an_unreadable_program_file() {
    let s = Sandbox::new();
    std::fs::create_dir_all(s.path("store").join("programs")).unwrap();
    write(&s.path("store").join("programs").join("broken.prog"), "{ not json");
    let o = s.run(&["doctor"]);
    assert_eq!(code(&o), 1, "an unreadable program is a problem: {}", out(&o));
    assert!(out(&o).contains("unreadable program:"), "{}", out(&o));
    assert!(out(&o).contains("broken.prog"), "{}", out(&o));
}

/// `doctor` without `--fix` used to relink drifted data dirs on every run.
#[test]
fn doctor_without_fix_repairs_nothing() {
    let s = Sandbox::new();
    let acc_dir = s.path("accounts").join("account-work");
    std::fs::create_dir_all(&acc_dir).unwrap();
    write(
        &s.path("store").join("accounts.json"),
        &format!(r#"[{{"id":"work","label":"work","configDir":{:?}}}]"#, acc_dir.to_str().unwrap()),
    );
    let o = s.run(&["doctor"]);
    assert_eq!(code(&o), 1, "missing links are a problem: {}", out(&o));
    assert!(out(&o).contains("drifted"), "{}", out(&o));
    let made: Vec<_> = std::fs::read_dir(&acc_dir).unwrap().flatten().map(|e| e.file_name()).collect();
    assert!(made.is_empty(), "doctor without --fix wrote into the account dir: {made:?}");
}
