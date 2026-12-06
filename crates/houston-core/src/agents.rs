//! Live sessions, from `claude agents --json`.
//!
//! This is the one thing Houston cannot learn by scanning: a transcript on disk
//! says a conversation exists, never whether a claude is running on it right
//! now. One cheap subprocess call answers it — pid, cwd, busy/idle — and the
//! `sessionId` it reports is exactly Houston's mission id, so it joins straight
//! onto the mission list.
//!
//! Two measured facts shape the whole module:
//!
//! - **It costs ~1.2 s** (node startup), which rules out polling on any UI
//!   cadence. Callers refresh it on the scan's rhythm — start, `r`, and after a
//!   session returns — and treat the answer as a snapshot with an age, not as
//!   live truth.
//! - **The query must name a config dir.** The live registry lives in
//!   `sessions/`, which Houston junctions into every account, so asking through
//!   ANY account sees EVERY Houston session. Asking with `CLAUDE_CONFIG_DIR`
//!   unset reads `~/.claude/sessions`, which Houston leaves empty — that returns
//!   `[]` and would look exactly like "nothing is running".
//!
//! Consequence worth stating: a claude started outside Houston, on the default
//! config, is invisible here. Finding it would cost a second 1.2 s call for a
//! case Houston's premise (you launch through it) makes rare.

use crate::accounts;
use crate::launch::claude_bin;
use crate::now_secs;
use serde::{Deserialize, Serialize};
use std::process::{Command, Stdio};
use std::time::Duration;

/// How long we wait for the query before giving up on it.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// One running session.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Live {
    pub pid: i64,
    pub cwd: String,
    /// `interactive` for a session at a terminal, or a background agent.
    pub kind: String,
    /// Unix **milliseconds** — Claude's own unit here, kept as reported rather
    /// than silently converted, so a mismatch is visible instead of subtle.
    pub started_at: i64,
    /// Claude's session id === Houston's mission id.
    pub session_id: String,
    /// The session's name (`claude -n`, `/rename`), when it has one.
    pub name: String,
    /// `busy`, `idle`, … taken verbatim: Claude owns this vocabulary and may
    /// extend it, and a Houston that mapped it to an enum would show a session
    /// in an unknown state as nothing at all.
    pub status: String,
    /// A background session's short id — what `claude --bg` prints and what
    /// `attach`, `logs`, `stop` and `rm` take. Empty for interactive sessions.
    pub id: String,
    /// A background session's outcome (`done`, `failed` measured on 2.1.310),
    /// separate from `status`: a finished session stays `idle` with its pid
    /// alive until stopped. Verbatim for the same reason as `status`.
    pub state: String,
    /// What a session that cannot go on is waiting for, verbatim: a background
    /// session at a permission prompt reads `status: waiting`, `waitingFor:
    /// permission prompt`, `state: blocked` (measured on 2.1.310).
    pub waiting_for: String,
}

impl Live {
    /// Whether the session is working right now (as opposed to waiting).
    pub fn busy(&self) -> bool {
        self.status.eq_ignore_ascii_case("busy")
    }

    /// Whether this is a process on THIS machine — something the pid identifies,
    /// and something a local resume would collide with.
    ///
    /// The registry is not only local sessions: Claude also lists cloud sessions
    /// and disconnected Remote Control ones (labelling them `cloud` and `offline`
    /// since 2.1.229). Houston deliberately does not enumerate that vocabulary —
    /// see `status` above — so it checks the thing it can actually verify. A
    /// missing pid changes the advice rather than the marker: the chat is open, so
    /// say so, but "two claudes on one transcript" is not what attaching would do
    /// when the other one is on someone else's machine.
    pub fn local(&self) -> bool {
        self.pid > 0
    }

    /// Seconds this session has been up, given the current unix seconds.
    pub fn uptime_secs(&self, now: i64) -> i64 {
        (now - self.started_at / 1000).max(0)
    }
}

/// Decode the command's output. Pure, so the shape is tested without spawning
/// anything.
///
/// Unknown fields are ignored and `kind`/`status` are Strings taken verbatim, so
/// a release that extends either vocabulary — as 2.1.229 did, adding `cloud` and
/// `offline` — adds information here instead of erasing the session.
///
/// Tolerates a non-array payload (an error object, an empty stream) by returning
/// nothing, and tolerates junk *around* the array — a version notice or a
/// warning line printed before the JSON would otherwise turn every live session
/// into no live sessions.
pub fn parse(text: &str) -> Vec<Live> {
    parse_strict(text).unwrap_or_default()
}

/// The sessions array in `text`: the first `[` that starts a JSON array that
/// is empty or holds objects, whatever comes before or after it. Trying each
/// `[` in turn is what lets a `[warn] …` line before the payload through —
/// taking the span from the first `[` to the last `]` would swallow it into
/// the JSON and fail.
fn find_array(text: &str) -> Option<Vec<serde_json::Value>> {
    text.match_indices('[').find_map(|(i, _)| {
        let mut values = serde_json::Deserializer::from_str(&text[i..]).into_iter::<serde_json::Value>();
        match values.next()? {
            Ok(serde_json::Value::Array(items)) if items.is_empty() || items.iter().any(|v| v.is_object()) => {
                Some(items)
            }
            _ => None,
        }
    })
}

/// One session, decoded on its own so a malformed neighbour cannot take it
/// down. A field of an unexpected type (`pid: null`, `state` as an object)
/// degrades to its default instead of rejecting the session: a session read
/// with a blank field is still a session, while a dropped one reads to the OS
/// kernel as "ended".
fn decode(v: &serde_json::Value) -> Option<Live> {
    if let Ok(l) = serde_json::from_value::<Live>(v.clone()) {
        return Some(l);
    }
    let o = v.as_object()?;
    let s = |k: &str| o.get(k).and_then(|x| x.as_str()).unwrap_or_default().to_string();
    let n = |k: &str| o.get(k).and_then(|x| x.as_i64()).unwrap_or_default();
    Some(Live {
        pid: n("pid"),
        cwd: s("cwd"),
        kind: s("kind"),
        started_at: n("startedAt"),
        session_id: s("sessionId"),
        name: s("name"),
        status: s("status"),
        id: s("id"),
        state: s("state"),
        waiting_for: s("waitingFor"),
    })
}

/// The config dir to ask through: any account Houston manages, since they all
/// share one `sessions/` registry. `None` means "let claude use its default",
/// which is right for a machine with no Houston accounts and wrong everywhere
/// else — see the module docs.
pub(crate) fn query_config_dir() -> Option<std::path::PathBuf> {
    let accs = accounts::load().unwrap_or_default();
    accs.iter().find_map(|a| a.resolve_config_dir().filter(|d| d.is_dir()))
}

/// Ask claude for its live sessions. Never an error: anything unexpected — no
/// claude on PATH, an old version without the verb, a timeout, unparseable
/// output — means "no live information", which the UI shows as an unadorned
/// mission list.
pub fn list(timeout: Duration) -> Vec<Live> {
    query(&["agents", "--json"], query_config_dir(), timeout).unwrap_or_default()
}

/// Every session claude knows, finished background sessions included
/// (`agents --json --all`), or `None` when the question could not be asked.
///
/// The `None` is the point. `list` folds a failed query into "nothing is
/// running", which is harmless for a marker and wrong for the OS kernel: there,
/// a background session missing from the answer is evidence that it ended, and a
/// claude that failed to start would otherwise read as every agent having died.
///
/// **Background sessions are per account.** Interactive sessions share one
/// registry through the `sessions/` junction, but the `--bg` service keeps its
/// jobs per config dir: measured on 2.1.310, a session started on one account is
/// listed only when asking through that account, and `claude logs <id>` from
/// another answers "No job matching". So the caller names the config dir.
pub fn query_all_in(config_dir: Option<&std::path::Path>, timeout: Duration) -> Option<Vec<Live>> {
    query(&["agents", "--json", "--all"], config_dir.map(|d| d.to_path_buf()).or_else(query_config_dir), timeout)
}

fn query(args: &[&str], config_dir: Option<std::path::PathBuf>, timeout: Duration) -> Option<Vec<Live>> {
    let mut cmd = Command::new(claude_bin());
    cmd.args(args);
    if let Some(dir) = config_dir {
        cmd.env("CLAUDE_CONFIG_DIR", dir);
    }
    // `process::output` pipes every stream and hides the console window: this
    // runs while a TUI owns the terminal, and a child writing to it would
    // corrupt the screen.
    match crate::process::output(&mut cmd, timeout, 4 << 20) {
        Ok(out) if out.status.success() => parse_strict(&String::from_utf8_lossy(&out.stdout)),
        _ => None,
    }
}

/// `parse`, but saying whether there was an answer at all: `[]` is one; an
/// error object, an empty stream, or an array none of whose entries could be
/// read is not. The last case is the one that matters to the OS kernel: an
/// answer it cannot read must never stand in for "no sessions", which it acts
/// on by failing every running task.
fn parse_strict(text: &str) -> Option<Vec<Live>> {
    let items = find_array(text)?;
    let live: Vec<Live> = items.iter().filter_map(decode).collect();
    (items.is_empty() || !live.is_empty()).then_some(live)
}

// --- the snapshot on disk, so the first paint is not 1.2 s late ----------------

/// Why this is a cache and not an event-sourced live set.
///
/// The tempting design is to keep the live set up to date from `session-start`
/// hooks and skip the query. It cannot work: `SessionStart`'s payload carries no
/// pid, and `SessionEnd` was retired because it is always cancelled — so events
/// can say a session *began* and never that it stopped. A set built from starts
/// alone would mark every chat ever opened as live, permanently, and that lie
/// changes behaviour: `Enter` would offer to fork a chat nobody has open.
///
/// So liveness stays a *measurement* (pids, from `agents --json`) and the events
/// do what Decision 1 allows them to do — say "now is a good moment to measure
/// again". This cache is the other half: the last measurement, with its age, so
/// the markers appear instantly and the query happens behind them.
#[derive(Serialize, Deserialize, Default)]
struct Snapshot {
    /// Unix seconds the query ran.
    taken_at: i64,
    live: Vec<Live>,
}

fn cache_path() -> std::path::PathBuf {
    crate::paths::store_dir().join("live-cache-v2.json")
}

/// The last snapshot and how many seconds ago it was taken. Instant: one file
/// read, no subprocess. `None` age = never measured, which the UI must not
/// confuse with "nothing is running".
pub fn read_cached() -> (Vec<Live>, Option<i64>) {
    let Ok(b) = std::fs::read(cache_path()) else { return (Vec::new(), None) };
    let Ok(s) = serde_json::from_slice::<Snapshot>(&b) else { return (Vec::new(), None) };
    (s.live, Some((now_secs() - s.taken_at).max(0)))
}

/// Measure, and write the snapshot. Blocking (~1.2 s) — the caller must be off
/// any render path.
///
/// Single-flighted across processes: a `session-start` hook and a TUI refresh can
/// easily coincide, and two node startups for one answer is the kind of waste that
/// makes people turn features off.
pub fn refresh(timeout: Duration) -> Vec<Live> {
    let path = cache_path();
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(std::path::Path::new(".")));
    let mut lock_name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    lock_name.push(".lock");
    let Some(_lk) = crate::flock::try_acquire(&path.with_file_name(lock_name)) else {
        // Somebody else is asking right now; their answer will land in the cache.
        return read_cached().0;
    };
    let live = list(timeout);
    if let Ok(b) = serde_json::to_vec(&Snapshot { taken_at: now_secs(), live: live.clone() }) {
        let _ = crate::atomic::write(&path, &b);
    }
    live
}

/// Start `houston live --refresh` detached and return at once.
///
/// Used by the `session-start` hook: the one moment the answer is known to have
/// changed. The hook itself must not wait 1.2 s inside somebody's session.
pub fn spawn_background_refresh() {
    let exe = std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("houston"));
    let mut cmd = Command::new(exe);
    cmd.args(["live", "--refresh"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }
    let _ = cmd.spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exact shape a real `claude agents --json` returns.
    const REAL: &str = r#"[
      { "pid": 12164, "cwd": "C:\\Users\\me", "kind": "interactive",
        "startedAt": 1785018546730, "sessionId": "916d51ed-5c03-4e43-a1e3-2837fc2a1af7",
        "name": "houston-store-format-design", "status": "busy" }
    ]"#;

    #[test]
    fn parses_the_real_payload() {
        let v = parse(REAL);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].pid, 12164);
        assert_eq!(v[0].session_id, "916d51ed-5c03-4e43-a1e3-2837fc2a1af7");
        assert_eq!(v[0].name, "houston-store-format-design");
        assert!(v[0].busy());
        assert_eq!(v[0].kind, "interactive");
        // startedAt is MILLIS; uptime is seconds.
        assert_eq!(v[0].uptime_secs(1785018546 + 90), 90);
        // A clock behind the session's start reads as 0, not negative.
        assert_eq!(v[0].uptime_secs(0), 0);
    }

    /// Claude extends `kind` and `status` over time — 2.1.229 added `cloud` and
    /// `offline` — and it may carry fields Houston has never heard of. Neither may
    /// turn a live session into no live session, which is what a strict enum or
    /// `deny_unknown_fields` would do.
    #[test]
    fn an_extended_vocabulary_and_unknown_fields_survive() {
        let v = parse(
            r#"[{ "pid": 0, "cwd": "", "kind": "cloud", "status": "offline",
                  "sessionId": "s1", "name": "n", "startedAt": 1,
                  "someFieldFromTheFuture": {"a":1} }]"#,
        );
        assert_eq!(v.len(), 1, "an unknown field must not drop the session");
        assert_eq!(v[0].kind, "cloud", "taken verbatim, not mapped to an enum");
        assert_eq!(v[0].status, "offline");
        assert!(!v[0].busy());
        // No pid: the chat is open, but not here. The prompt says something else.
        assert!(!v[0].local());
        assert!(parse(REAL)[0].local(), "a real local session has a pid");
    }

    #[test]
    fn no_sessions_and_junk_both_mean_nothing_is_running() {
        assert!(parse("[]").is_empty());
        assert!(parse("").is_empty());
        assert!(parse("not json at all").is_empty());
        // An error object rather than a list.
        assert!(parse(r#"{"error":"unknown flag"}"#).is_empty());
        assert!(parse("[").is_empty());
    }

    /// A notice printed before the JSON must not hide every live session.
    #[test]
    fn junk_around_the_array_is_stripped() {
        let noisy = format!("(node:1) ExperimentalWarning: something\n{REAL}\n");
        assert_eq!(parse(&noisy).len(), 1);
    }

    /// The cache exists so the markers are not 1.2 s late, and it must be honest
    /// about its own age — "never measured" is not "nothing is running".
    #[test]
    fn the_snapshot_survives_a_round_trip_and_reports_its_age() {
        let _g = crate::TEST_ENV_LOCK.lock().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("HOUSTON_HOME", tmp.path()) };

        let (live, age) = read_cached();
        assert!(live.is_empty() && age.is_none(), "never measured is distinguishable from empty");

        // Write a snapshot the way refresh() would, without spawning claude.
        let one = parse(REAL);
        let snap = Snapshot { taken_at: now_secs() - 7, live: one.clone() };
        std::fs::create_dir_all(cache_path().parent().unwrap()).unwrap();
        std::fs::write(cache_path(), serde_json::to_vec(&snap).unwrap()).unwrap();

        let (live, age) = read_cached();
        assert_eq!(live, one, "the whole Live survives, pid and all");
        assert_eq!(age, Some(7), "and says how stale it is");

        // Corruption reads as "never measured" rather than as an error or a panic.
        std::fs::write(cache_path(), "{not json").unwrap();
        assert_eq!(read_cached(), (Vec::new(), None));

        unsafe { std::env::remove_var("HOUSTON_HOME") };
    }

    /// `agents --json --all` on 2.1.310, trimmed: a finished background session
    /// keeps its pid and reads `idle`, and only `state` says it is over.
    #[test]
    fn background_sessions_carry_their_short_id_and_state() {
        let v = parse(
            r#"[{"id":"26f2735e","cwd":"C:\\p","kind":"background","startedAt":1,
                 "sessionId":"26f2735e-7618-4085-8860-01bbd6f7cc06","name":"x","state":"failed"},
                {"pid":21184,"id":"eb8fbe7f","kind":"background","sessionId":"eb8fbe7f-fcfd",
                 "name":"bg-probe","status":"idle","state":"done"},
                {"pid":23196,"id":"c7e0c68c","kind":"background","sessionId":"c7e0c68c-86de",
                 "name":"os-measure-perm2","status":"waiting","waitingFor":"permission prompt","state":"blocked"}]"#,
        );
        assert_eq!(v[0].id, "26f2735e");
        assert_eq!(v[0].state, "failed");
        assert_eq!(v[1].state, "done");
        assert_eq!(v[1].status, "idle", "done and idle are two different fields");
        assert_eq!(v[2].waiting_for, "permission prompt");
        assert_eq!(v[2].state, "blocked");
    }

    #[test]
    fn a_failed_query_is_not_an_empty_one() {
        assert_eq!(parse_strict("[]"), Some(Vec::new()), "no sessions is an answer");
        assert_eq!(parse_strict(""), None);
        assert_eq!(parse_strict(r#"{"error":"unknown flag"}"#), None);
        assert_eq!(parse_strict(REAL).map(|v| v.len()), Some(1));
    }

    /// B2: one malformed entry used to fail the whole `Vec<Live>` decode, and
    /// `parse_strict` still said "there was an array" — so the kernel read
    /// `Some([])`, "no sessions", and failed every running task after the grace.
    #[test]
    fn one_malformed_session_does_not_erase_the_others() {
        let text = r#"[{"id":"aa11bb22","pid":null,"state":"done","sessionId":"s1"},
                       {"id":"cc33dd44","pid":7,"state":{"odd":true},"name":"os-w-1"},
                       {"id":"ee55ff66","pid":8,"state":"blocked"}]"#;
        let v = parse_strict(text).expect("an answer, not a failed query");
        assert_eq!(v.len(), 3, "every session survives: {v:?}");
        assert_eq!((v[0].id.as_str(), v[0].pid, v[0].state.as_str()), ("aa11bb22", 0, "done"));
        assert_eq!((v[1].pid, v[1].state.as_str(), v[1].name.as_str()), (7, "", "os-w-1"), "a bad field degrades");
        assert_eq!(v[2].state, "blocked");
    }

    /// A bracketed log prefix before the payload: first-`[`-to-last-`]` took
    /// `[warn] … [ … ]` as the JSON and read every session as gone.
    #[test]
    fn a_bracketed_notice_before_the_payload_is_skipped() {
        let noisy = format!("[warn] something odd [1/2]\n{REAL}\n");
        assert_eq!(parse_strict(&noisy).map(|v| v.len()), Some(1));
        assert_eq!(parse_strict("[warn] no payload at all"), None, "a notice alone is not an answer");
        assert_eq!(parse_strict("[1, 2]"), None, "an array of no sessions at all is not an answer");
    }

    #[test]
    fn unknown_fields_and_unknown_statuses_survive() {
        let v = parse(
            r#"[{"pid":1,"sessionId":"s","status":"compacting","somethingNew":42},
                {"sessionId":"t"}]"#,
        );
        assert_eq!(v.len(), 2, "an unknown field does not reject the entry");
        assert_eq!(v[0].status, "compacting", "an unknown status is kept verbatim");
        assert!(!v[0].busy());
        // A sparse entry degrades to defaults rather than failing the batch.
        assert_eq!(v[1].pid, 0);
        assert!(v[1].status.is_empty());
    }
}
