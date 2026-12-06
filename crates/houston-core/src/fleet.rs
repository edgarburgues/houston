//! Applies configuration across EVERY Houston account at once. The shared
//! store already propagates FILES (skills, plugin installs, agents…) via
//! junctions; what never propagated is per-account CONFIG: user-scope MCP
//! servers live in each account's `.claude.json` and plugin enablement in each
//! account's `settings.json`.
//!
//! The pattern for add-operations is **passthrough-then-propagate**: the real
//! `claude` CLI runs ONCE against a source account (full flag parity, real
//! validation and downloads), and the resulting config diff is copied
//! surgically into every other account.

use crate::accounts::Account;
use crate::jsonedit::{self};
pub use crate::jsonedit::Obj;
use crate::launch;
use anyhow::Context;
use serde_json::Value;
use std::io;
use std::path::PathBuf;

/// Which per-account config map a fleet operation reads and patches. The two
/// differ only in the file and the key; everything else — strict reads,
/// backups, surgical patches — is one code path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sub {
    /// User-scope MCP servers: `.claude.json` → `mcpServers`.
    Mcp,
    /// Plugin enablement: `settings.json` → `enabledPlugins`.
    Plugins,
}

impl Sub {
    fn file(self) -> &'static str {
        match self {
            Sub::Mcp => ".claude.json",
            Sub::Plugins => "settings.json",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Sub::Mcp => "mcpServers",
            Sub::Plugins => "enabledPlugins",
        }
    }

    /// What one entry is called in messages.
    pub fn noun(self) -> &'static str {
        match self {
            Sub::Mcp => "mcp server",
            Sub::Plugins => "plugin",
        }
    }

    fn path(self, a: &Account) -> Option<PathBuf> {
        Some(a.resolve_config_dir()?.join(self.file()))
    }
}

/// How many fleet backups of each file are kept per account.
const KEEP_BACKUPS: usize = 5;

/// Run the real `claude` CLI once against the account's config dir with
/// inherited stdio, so its own prompts and errors reach the user directly.
pub fn run_claude(a: &Account, args: &[String]) -> std::io::Result<std::process::ExitStatus> {
    let mut cmd = launch::launch_command(&a.id, a.resolve_config_dir().as_deref());
    cmd.args(args);
    cmd.status()
}

/// An account's map for `sub`, read STRICTLY.
///
/// Empty only when there is genuinely nothing: no config dir, or no file yet
/// (an account that was never logged in has no servers, not an error). Every
/// other failure — a read refused by a sharing violation while Claude rewrites
/// the file, invalid JSON, a sub-key that is not an object — is an `Err`.
///
/// It used to be `unwrap_or_default()`, and that was the data-loss bug: the
/// diff then read an unreadable `after` as "everything was removed" and deleted
/// those servers from every OTHER account, and an unreadable `before` made
/// every entry look changed and overwrote the others' versions.
pub fn read_sub(a: &Account, sub: Sub) -> io::Result<Obj> {
    let Some(p) = sub.path(a) else { return Ok(Obj::new()) };
    let obj = match jsonedit::read_obj(&p) {
        Ok(o) => o,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Obj::new()),
        Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", p.display()))),
    };
    jsonedit::sub_object(&obj, sub.key()).map_err(|e| io::Error::other(format!("{}: {e}", p.display())))
}

/// An account's user-scope MCP servers (strict; see `read_sub`).
pub fn mcp_servers(a: &Account) -> io::Result<Obj> {
    read_sub(a, Sub::Mcp)
}

/// An account's plugin-enablement map (strict; see `read_sub`).
pub fn enabled_plugins(a: &Account) -> io::Result<Obj> {
    read_sub(a, Sub::Plugins)
}

/// Upsert `set` and delete `remove` in one account's `sub` map.
///
/// Returns `Ok(true)` when something actually changed and `Ok(false)` when the
/// account already matched — the difference callers need to say "removed from
/// 2 of 3 accounts" instead of claiming all of them. A real change backs the
/// file up first (`<file>.houston-fleet-<stamp>.bak`, newest few kept), taken
/// under the same lock as the edit, so the backup is exactly what was replaced.
/// The file is created when missing, so a not-yet-logged-in account still
/// receives the config.
pub fn patch_sub(a: &Account, sub: Sub, set: &Obj, remove: &[String]) -> io::Result<bool> {
    if set.is_empty() && remove.is_empty() {
        return Ok(false);
    }
    let p = sub.path(a).ok_or_else(|| io::Error::other("account has no config dir"))?;
    // Unlocked pre-check: no effective change means no write, no backup.
    let current = read_sub(a, sub)?;
    if !would_change(&current, set, remove) {
        return Ok(false);
    }
    let mut changed = false;
    jsonedit::patch(&p, true, |obj| {
        let mut m = jsonedit::sub_object(obj, sub.key())?;
        if !would_change(&m, set, remove) {
            return Ok(());
        }
        crate::atomic::backup(&p, "houston-fleet", KEEP_BACKUPS)?;
        for (k, v) in set {
            m.insert(k.clone(), v.clone());
        }
        for k in remove {
            m.shift_remove(k);
        }
        jsonedit::set_sub_object(obj, sub.key(), m);
        changed = true;
        Ok(())
    })?;
    Ok(changed)
}

fn would_change(m: &Obj, set: &Obj, remove: &[String]) -> bool {
    set.iter().any(|(k, v)| m.get(k) != Some(v)) || remove.iter().any(|k| m.contains_key(k))
}

/// What an add-style operation did across the fleet.
#[derive(Debug, Default)]
pub struct AddOutcome {
    /// Entries new or different at the source after the run, plus any entry the
    /// caller asked to re-assert: what was copied to every other account.
    pub changed: Obj,
    /// Entries that DISAPPEARED from the source while the command ran. An add
    /// never removes anything on purpose, so these are reported and NOT
    /// propagated — a concurrent edit or a half-written file must not delete
    /// config from every other account.
    pub vanished: Vec<String>,
    /// Per other account: `Ok(true)` patched, `Ok(false)` already matched.
    pub results: Vec<(String, io::Result<bool>)>,
}

/// The passthrough-then-propagate flow, with the `claude` run injected.
///
/// 1. Read the source's map strictly. Unreadable → abort before anything runs.
/// 2. `run` the real command against the source. An error aborts.
/// 3. Read it again strictly. Unreadable → abort, nothing propagated.
/// 4. Copy what is new or changed — plus every key in `reassert` that the
///    source holds, which is what repairs drift when the source already had the
///    entry and the run therefore changed nothing — to every other account.
///
/// Removals seen at the source are returned in `vanished`, never applied.
pub fn add_and_propagate(
    accs: &[Account],
    sub: Sub,
    reassert: impl FnOnce(&Obj) -> Vec<String>,
    run: impl FnOnce(&Account) -> anyhow::Result<()>,
) -> anyhow::Result<AddOutcome> {
    let src = accs.first().context("no accounts")?;
    let before = read_sub(src, sub)
        .with_context(|| format!("reading account-{}'s {}s before running claude; nothing was changed", src.id, sub.noun()))?;
    run(src)?;
    let after = read_sub(src, sub).with_context(|| {
        format!("claude ran, but account-{}'s {}s could not be read back; nothing was propagated", src.id, sub.noun())
    })?;
    let (mut changed, vanished) = diff(&before, &after);
    for k in reassert(&after) {
        if let Some(v) = after.get(&k) {
            changed.insert(k, v.clone());
        }
    }
    let results = if changed.is_empty() {
        Vec::new()
    } else {
        accs[1..].iter().map(|a| (a.id.clone(), patch_sub(a, sub, &changed, &[]))).collect()
    };
    Ok(AddOutcome { changed, vanished, results })
}

/// The keys matching a user-supplied plugin spec: an exact `name@marketplace`
/// first, else every key whose name part equals the spec.
pub fn match_plugin_keys(spec: &str, keys: &[String]) -> Vec<String> {
    let mut out: Vec<String> = keys
        .iter()
        .filter(|k| k.as_str() == spec || k.split('@').next() == Some(spec))
        .cloned()
        .collect();
    out.sort();
    out
}

// ------------------------------------------------------------------ diffing --

/// Compare two config maps: `changed` holds keys whose value is new or
/// different in `after`; `removed` holds keys that disappeared.
pub fn diff(before: &Obj, after: &Obj) -> (Obj, Vec<String>) {
    let mut changed = Obj::new();
    for (k, v) in after {
        if before.get(k) != Some(v) {
            changed.insert(k.clone(), v.clone());
        }
    }
    let mut removed: Vec<String> = before.keys().filter(|k| !after.contains_key(*k)).cloned().collect();
    removed.sort();
    (changed, removed)
}

/// The sorted union of the maps' keys.
pub fn keys(maps: &[Obj]) -> Vec<String> {
    let mut set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for m in maps {
        set.extend(m.keys().cloned());
    }
    set.into_iter().collect()
}

/// Whether a plugin-enablement value counts as ON. Claude Code stores `true`
/// or a small object; anything falsey reads as off.
pub fn is_enabled(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Null => false,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(pairs: &[(&str, Value)]) -> Obj {
        pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
    }

    #[test]
    fn diff_finds_added_changed_and_removed() {
        let before = obj(&[
            ("keep", serde_json::json!({"command": "a"})),
            ("edit", serde_json::json!({"command": "old"})),
            ("gone", serde_json::json!({"command": "x"})),
        ]);
        let after = obj(&[
            ("keep", serde_json::json!({"command": "a"})),
            ("edit", serde_json::json!({"command": "new"})),
            ("fresh", serde_json::json!({"command": "y"})),
        ]);
        let (changed, removed) = diff(&before, &after);
        // Untouched entries are NOT propagated (that would rewrite every account).
        assert!(!changed.contains_key("keep"));
        assert_eq!(changed["edit"]["command"], "new");
        assert_eq!(changed["fresh"]["command"], "y");
        assert_eq!(changed.len(), 2);
        assert_eq!(removed, vec!["gone"]);
    }

    #[test]
    fn diff_is_empty_when_nothing_moved() {
        let m = obj(&[("a", serde_json::json!(1))]);
        let (changed, removed) = diff(&m, &m);
        assert!(changed.is_empty() && removed.is_empty());
    }

    #[test]
    fn keys_are_the_sorted_union() {
        let a = obj(&[("b", serde_json::json!(1)), ("a", serde_json::json!(1))]);
        let b = obj(&[("c", serde_json::json!(1)), ("a", serde_json::json!(1))]);
        assert_eq!(keys(&[a, b]), vec!["a", "b", "c"]);
        assert!(keys(&[]).is_empty());
    }

    #[test]
    fn plugin_specs_match_bare_name_or_exact_key() {
        let ks: Vec<String> =
            ["fmt@market", "fmt@other", "lint@market"].iter().map(|s| s.to_string()).collect();
        // A bare name hits every marketplace it's installed from.
        assert_eq!(match_plugin_keys("fmt", &ks), vec!["fmt@market", "fmt@other"]);
        // A fully-qualified spec hits exactly one.
        assert_eq!(match_plugin_keys("fmt@other", &ks), vec!["fmt@other"]);
        assert!(match_plugin_keys("missing", &ks).is_empty());
    }

    #[test]
    fn enablement_reads_bools_and_objects() {
        assert!(is_enabled(&serde_json::json!(true)));
        assert!(!is_enabled(&serde_json::json!(false)));
        assert!(!is_enabled(&serde_json::json!(null)));
        assert!(is_enabled(&serde_json::json!({"version": "1"})));
    }

    fn account(dir: &std::path::Path, id: &str) -> Account {
        let cfg = dir.join(format!("account-{id}"));
        std::fs::create_dir_all(&cfg).unwrap();
        Account { id: id.into(), config_dir: cfg.to_string_lossy().into_owned(), ..Default::default() }
    }

    fn cfg_file(a: &Account, sub: Sub) -> PathBuf {
        sub.path(a).unwrap()
    }

    fn backups(a: &Account) -> usize {
        std::fs::read_dir(a.resolve_config_dir().unwrap())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".bak"))
            .count()
    }

    #[test]
    fn patch_sub_writes_into_an_account_dir_and_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let a = account(dir.path(), "x");

        // No file yet → no servers, and patch creates it (nothing to back up).
        assert!(mcp_servers(&a).unwrap().is_empty());
        let set = obj(&[("lifeos-db", serde_json::json!({"command": "ssh", "args": ["homelab"]}))]);
        assert!(patch_sub(&a, Sub::Mcp, &set, &[]).unwrap());
        assert_eq!(mcp_servers(&a).unwrap()["lifeos-db"]["command"], "ssh");
        assert_eq!(backups(&a), 0);

        // A second patch keeps the first entry (surgical, not a rewrite), and
        // backs up what it replaced.
        assert!(patch_sub(&a, Sub::Mcp, &obj(&[("git-server", serde_json::json!({"command": "docker"}))]), &[]).unwrap());
        let got = mcp_servers(&a).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got["lifeos-db"]["command"], "ssh");
        assert_eq!(backups(&a), 1);

        // Removal takes the named one only.
        assert!(patch_sub(&a, Sub::Mcp, &Obj::new(), &["lifeos-db".to_string()]).unwrap());
        assert_eq!(keys(&[mcp_servers(&a).unwrap()]), vec!["git-server"]);

        // Removing what is not there, re-setting what is, and the empty patch
        // all report "nothing changed", and neither write nor back up.
        let n = backups(&a);
        assert!(!patch_sub(&a, Sub::Mcp, &Obj::new(), &["lifeos-db".to_string()]).unwrap());
        assert!(!patch_sub(&a, Sub::Mcp, &obj(&[("git-server", serde_json::json!({"command": "docker"}))]), &[]).unwrap());
        assert!(!patch_sub(&a, Sub::Mcp, &Obj::new(), &[]).unwrap());
        assert_eq!(backups(&a), n);
    }

    #[test]
    fn plugin_enablement_round_trips_in_settings() {
        let dir = tempfile::tempdir().unwrap();
        let a = account(dir.path(), "y");
        // A settings.json with unrelated user preferences that must survive.
        std::fs::write(cfg_file(&a, Sub::Plugins), r#"{"model":"opus","statusLine":{"type":"command"}}"#).unwrap();

        patch_sub(&a, Sub::Plugins, &obj(&[("fmt@market", serde_json::json!(true))]), &[]).unwrap();
        assert!(is_enabled(&enabled_plugins(&a).unwrap()["fmt@market"]));

        let back = jsonedit::read_obj(&cfg_file(&a, Sub::Plugins)).unwrap();
        assert_eq!(back["model"], "opus", "unrelated settings survive");
        assert_eq!(back["statusLine"]["type"], "command");
    }

    /// With `preserve_order`, `Map::remove` is a swap_remove: dropping the first
    /// server would move the last one into its slot and reorder the user's file.
    #[test]
    fn removing_an_entry_keeps_the_order_of_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let a = account(dir.path(), "o");
        std::fs::write(
            cfg_file(&a, Sub::Mcp),
            r#"{"mcpServers":{"a":{"command":"1"},"b":{"command":"2"},"c":{"command":"3"}}}"#,
        )
        .unwrap();
        patch_sub(&a, Sub::Mcp, &Obj::new(), &["a".to_string()]).unwrap();
        let keys: Vec<String> = mcp_servers(&a).unwrap().keys().cloned().collect();
        assert_eq!(keys, ["b", "c"]);
    }

    /// The strict read: missing is empty, anything else that fails is an error.
    #[test]
    fn an_unreadable_config_is_an_error_never_an_empty_map() {
        let dir = tempfile::tempdir().unwrap();
        let a = account(dir.path(), "z");
        assert!(read_sub(&a, Sub::Mcp).unwrap().is_empty(), "no file yet is genuinely empty");

        std::fs::write(cfg_file(&a, Sub::Mcp), b"{\"mcpServers\":{\"a\":").unwrap();
        assert!(read_sub(&a, Sub::Mcp).is_err(), "truncated JSON");
        std::fs::write(cfg_file(&a, Sub::Mcp), b"{\"mcpServers\":[1]}").unwrap();
        assert!(read_sub(&a, Sub::Mcp).is_err(), "a sub-key of the wrong shape");
        // A path that exists but cannot be read as a file.
        std::fs::create_dir_all(cfg_file(&a, Sub::Plugins)).unwrap();
        assert!(read_sub(&a, Sub::Plugins).is_err(), "unreadable");
    }

    fn fleet_of_three(dir: &std::path::Path) -> Vec<Account> {
        let accs: Vec<Account> = ["src", "b", "c"].iter().map(|id| account(dir, id)).collect();
        let shared = obj(&[
            ("keep", serde_json::json!({"command": "k"})),
            ("other", serde_json::json!({"command": "o"})),
        ]);
        for a in &accs {
            patch_sub(a, Sub::Mcp, &shared, &[]).unwrap();
        }
        accs
    }

    /// B1, the `after` half: the run leaves the source file unreadable (a
    /// half-written rewrite, a sharing violation). The old code read that as
    /// "every server was removed" and deleted them from every other account.
    #[test]
    fn an_unreadable_after_aborts_and_touches_no_other_account() {
        let dir = tempfile::tempdir().unwrap();
        let accs = fleet_of_three(dir.path());
        let before_b = std::fs::read(cfg_file(&accs[1], Sub::Mcp)).unwrap();

        let res = add_and_propagate(&accs, Sub::Mcp, |_| Vec::new(), |src| {
            std::fs::write(cfg_file(src, Sub::Mcp), b"{\"mcpServers\":{\"new\":{\"comm").unwrap();
            Ok(())
        });
        let err = format!("{:#}", res.expect_err("an unreadable after must abort"));
        assert!(err.contains("nothing was propagated"), "{err}");
        for a in &accs[1..] {
            assert_eq!(keys(&[mcp_servers(a).unwrap()]), vec!["keep", "other"], "account-{} lost servers", a.id);
        }
        assert_eq!(std::fs::read(cfg_file(&accs[1], Sub::Mcp)).unwrap(), before_b, "not even rewritten");
    }

    /// B1, the `before` half: an unreadable source made every entry look new and
    /// overwrote the versions the other accounts had. Now claude does not run.
    #[test]
    fn an_unreadable_before_aborts_before_claude_runs() {
        let dir = tempfile::tempdir().unwrap();
        let accs = fleet_of_three(dir.path());
        // account-b has its own version of "keep" that must survive.
        patch_sub(&accs[1], Sub::Mcp, &obj(&[("keep", serde_json::json!({"command": "b-version"}))]), &[]).unwrap();
        std::fs::write(cfg_file(&accs[0], Sub::Mcp), b"not json").unwrap();

        let mut ran = false;
        let res = add_and_propagate(&accs, Sub::Mcp, |_| Vec::new(), |src| {
            ran = true;
            std::fs::write(cfg_file(src, Sub::Mcp), br#"{"mcpServers":{"keep":{"command":"k"}}}"#).unwrap();
            Ok(())
        });
        assert!(res.is_err());
        assert!(!ran, "claude must not run against a source that cannot be diffed");
        assert_eq!(mcp_servers(&accs[1]).unwrap()["keep"]["command"], "b-version");
    }

    /// Removals at the source during an add are reported, never propagated.
    #[test]
    fn a_removal_seen_during_an_add_is_reported_not_propagated() {
        let dir = tempfile::tempdir().unwrap();
        let accs = fleet_of_three(dir.path());
        let out = add_and_propagate(&accs, Sub::Mcp, |_| Vec::new(), |src| {
            // claude adds "new" while something else drops "other".
            patch_sub(src, Sub::Mcp, &obj(&[("new", serde_json::json!({"command": "n"}))]), &["other".into()])?;
            Ok(())
        })
        .unwrap();
        assert_eq!(keys(std::slice::from_ref(&out.changed)), vec!["new"]);
        assert_eq!(out.vanished, vec!["other"]);
        for a in &accs[1..] {
            assert_eq!(keys(&[mcp_servers(a).unwrap()]), vec!["keep", "new", "other"], "account-{}", a.id);
        }
        assert!(out.results.iter().all(|(_, r)| matches!(r, Ok(true))));
    }

    /// Drift repair: the source already has the entry, so the run changes
    /// nothing, and the accounts that lack it still get it.
    #[test]
    fn a_reasserted_entry_repairs_drift_even_when_the_run_changed_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let accs = fleet_of_three(dir.path());
        patch_sub(&accs[0], Sub::Mcp, &obj(&[("drifted", serde_json::json!({"command": "d"}))]), &[]).unwrap();
        let out = add_and_propagate(&accs, Sub::Mcp, |_| vec!["drifted".into(), "absent".into()], |_| Ok(())).unwrap();
        assert_eq!(keys(&[out.changed]), vec!["drifted"], "a name the source lacks is not invented");
        for a in &accs[1..] {
            assert_eq!(mcp_servers(a).unwrap()["drifted"]["command"], "d");
        }
    }
}
