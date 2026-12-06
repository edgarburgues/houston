//! Surgical edits to JSON config files that OTHER programs own (Claude Code's
//! `.claude.json` and `settings.json`): read → patch the top-level object →
//! atomic write, under an advisory lock. Unrelated fields are carried through
//! untouched, so nothing we don't model is ever dropped, and keys keep the
//! order they had in the file (serde_json's `preserve_order`; new keys go at
//! the end). Only the indentation is Houston's.
//!
//! The lock only excludes other Houstons: Claude Code writes these files
//! without it. So a patch re-reads the file just before writing, and if
//! somebody changed it in between, replays the same top-level edits onto the
//! new contents (once) instead of overwriting them with a stale copy.

use crate::flock;
use serde_json::{Map, Value};
use std::path::Path;
use std::time::Duration;

/// How long a patch waits for another writer of the same file.
const LOCK_WAIT: Duration = Duration::from_secs(5);

/// A top-level JSON object. Built with serde_json's `preserve_order`, so keys
/// keep the order they were read in — a patch must not reshuffle a file another
/// program owns.
pub type Obj = Map<String, Value>;

/// Edit the top-level object of the JSON file at `path` under an advisory lock.
/// A missing file starts from `{}` when `create`, else it's an error. The result
/// is written via unique-temp + rename, keeping the original file's mode.
///
/// What `f` changes is captured as a set of top-level edits (key set to a value,
/// or removed) and applied to the file's own object, which is what keeps the key
/// order and lets the edits be replayed. If the file changed on disk while `f`
/// ran, the edits are replayed onto the new contents and checked again; a
/// second change in that window is an error rather than a lost write. A
/// concurrent change to the SAME top-level key Houston edits is overwritten:
/// that key is Houston's edit.
pub fn patch<F>(path: &Path, create: bool, f: F) -> std::io::Result<()>
where
    F: FnOnce(&mut Obj) -> std::io::Result<()>,
{
    // Append ".lock" to the FULL name rather than rewriting the extension: a
    // path with no extension would otherwise become "foo..lock", and two files
    // like `a.json` and `a.yaml` must not share one lock.
    let mut lock_name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    lock_name.push(".lock");
    let lock_path = path.with_file_name(lock_name);
    let _lk = flock::acquire(&lock_path, LOCK_WAIT)
        .map_err(|e| std::io::Error::other(format!("config busy in another process: {e}")))?;

    let mut seen = read_raw(path)?;
    if seen.is_none() && !create {
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, format!("{} not found", path.display())));
    }
    let mut base = parse_obj(path, seen.as_deref())?;
    let mut edited = base.clone();
    f(&mut edited)?;
    let edits = diff(&base, &edited);
    for attempt in 0..2 {
        apply(&mut base, &edits);
        let mut out = serde_json::to_vec_pretty(&base)?;
        out.push(b'\n');
        let now = read_raw(path)?;
        if now == seen {
            return write_atomic(path, &out);
        }
        if attempt == 1 {
            break;
        }
        // Somebody (Claude, most likely) wrote the file after we read it.
        // Writing `out` now would put back the stale copy and drop their change.
        base = parse_obj(path, now.as_deref())?;
        seen = now;
    }
    Err(std::io::Error::other(format!(
        "{} kept changing while Houston edited it; nothing was written — try again",
        path.display()
    )))
}

/// The file's bytes, or `None` when it does not exist.
fn read_raw(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Parse file bytes (`None` = missing = `{}`) into the top-level object.
fn parse_obj(path: &Path, bytes: Option<&[u8]>) -> std::io::Result<Obj> {
    let bytes = bytes.unwrap_or(b"{}");
    // Strip a UTF-8 BOM some editors prepend; serde would reject it.
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(Value::Null) => Ok(Obj::new()),
        Ok(_) => Err(std::io::Error::other(format!("{} is not a JSON object", path.display()))),
        Err(e) => Err(std::io::Error::other(format!("{} is not valid JSON: {e}", path.display()))),
    }
}

/// The top-level edits that turn `before` into `after`: `Some` sets a key,
/// `None` removes it. Keys new in `after` come in `after`'s order.
fn diff(before: &Obj, after: &Obj) -> Vec<(String, Option<Value>)> {
    let mut edits: Vec<(String, Option<Value>)> = after
        .iter()
        .filter(|(k, v)| before.get(*k) != Some(*v))
        .map(|(k, v)| (k.clone(), Some(v.clone())))
        .collect();
    edits.extend(before.keys().filter(|k| !after.contains_key(*k)).map(|k| (k.clone(), None)));
    edits
}

/// Apply `diff`'s edits in place. An existing key keeps its position; removal
/// shifts rather than swaps, so the keys after it keep their order too.
fn apply(obj: &mut Obj, edits: &[(String, Option<Value>)]) {
    for (k, v) in edits {
        match v {
            Some(v) => {
                obj.insert(k.clone(), v.clone());
            }
            None => {
                obj.shift_remove(k);
            }
        }
    }
}

/// Read and parse a JSON object from `path` (no lock: the rename-based writers
/// make reads atomic).
pub fn read_obj(path: &Path) -> std::io::Result<Obj> {
    let bytes = std::fs::read(path)?;
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes).to_vec();
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(std::io::Error::other("not a JSON object")),
        Err(e) => Err(std::io::Error::other(format!("invalid JSON: {e}"))),
    }
}

/// The object stored under `key` (empty when the key is absent or null).
/// Errors if the key holds a non-object.
pub fn sub_object(obj: &Obj, key: &str) -> std::io::Result<Obj> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(Obj::new()),
        Some(Value::Object(m)) => Ok(m.clone()),
        Some(_) => Err(std::io::Error::other(format!("{key:?} is not a JSON object"))),
    }
}

/// Store `sub` under `key`. An empty sub-object removes the key entirely, which
/// keeps configs tidy.
pub fn set_sub_object(obj: &mut Obj, key: &str, sub: Obj) {
    if sub.is_empty() {
        obj.shift_remove(key);
    } else {
        obj.insert(key.to_string(), Value::Object(sub));
    }
}

/// Write via a uniquely-named same-dir temp file + rename. Unique because a
/// fixed temp name can interleave between two writers and rename half-written
/// bytes into place. New files are owner-only: these configs embed tokens.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    crate::atomic::write(path, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn top_keys(p: &Path) -> Vec<String> {
        read_obj(p).unwrap().keys().cloned().collect()
    }

    /// Every patch used to rewrite the whole file in alphabetical order.
    #[test]
    fn patch_keeps_the_key_order_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("settings.json");
        std::fs::write(&p, r#"{"zeta":1,"model":"opus","alpha":{"z":1,"a":2},"mid":true,"beta":2,"omega":3}"#)
            .unwrap();
        patch(&p, false, |obj| {
            obj.insert("mid".into(), Value::from(false)); // in place
            // `Map::remove` is a swap_remove under preserve_order: on its own it
            // would move "omega" into this slot. The patch must not.
            obj.remove("model");
            obj.insert("new".into(), Value::from(1)); // appended
            Ok(())
        })
        .unwrap();
        assert_eq!(top_keys(&p), ["zeta", "alpha", "mid", "beta", "omega", "new"]);
        let nested: Vec<String> = read_obj(&p).unwrap()["alpha"].as_object().unwrap().keys().cloned().collect();
        assert_eq!(nested, ["z", "a"], "nested objects keep their order too");
        assert_eq!(read_obj(&p).unwrap()["mid"], false);
    }

    /// Claude writes these files without Houston's lock. A write that lands
    /// between the read and the rename must survive the patch.
    #[test]
    fn a_concurrent_external_write_is_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".claude.json");
        std::fs::write(&p, r#"{"numStartups":1,"keep":"x"}"#).unwrap();
        patch(&p, false, |obj| {
            // The "other program": rewrites the file while Houston is editing.
            std::fs::write(&p, r#"{"numStartups":2,"keep":"x","claudeAdded":true}"#).unwrap();
            obj.insert("mcpServers".into(), serde_json::json!({"a": {"command": "x"}}));
            Ok(())
        })
        .unwrap();
        let back = read_obj(&p).unwrap();
        assert_eq!(back["numStartups"], 2, "the external change survives");
        assert_eq!(back["claudeAdded"], true);
        assert_eq!(back["mcpServers"]["a"]["command"], "x", "and so does Houston's");
        assert_eq!(top_keys(&p), ["numStartups", "keep", "claudeAdded", "mcpServers"]);
    }

    #[test]
    fn patch_preserves_unrelated_fields_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".claude.json");
        // A config with fields Houston knows nothing about, including a nested
        // object and a large number whose value must survive.
        std::fs::write(
            &p,
            r#"{"numStartups":42,"installMethod":"native","tipsHistory":{"x":1},
                "mcpServers":{"old":{"command":"a"}},"bigId":9007199254740993}"#,
        )
        .unwrap();

        patch(&p, false, |obj| {
            let mut sub = sub_object(obj, "mcpServers")?;
            sub.insert("new".into(), serde_json::json!({"command": "b"}));
            set_sub_object(obj, "mcpServers", sub);
            Ok(())
        })
        .unwrap();

        let back = read_obj(&p).unwrap();
        assert_eq!(back["numStartups"], 42);
        assert_eq!(back["installMethod"], "native");
        assert_eq!(back["tipsHistory"]["x"], 1);
        assert_eq!(back["bigId"], 9007199254740993i64, "large ints keep their value");
        assert_eq!(back["mcpServers"]["old"]["command"], "a", "existing entry untouched");
        assert_eq!(back["mcpServers"]["new"]["command"], "b");
    }

    #[test]
    fn patch_creates_when_asked_and_refuses_when_not() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("new.json");
        patch(&missing, true, |o| {
            o.insert("a".into(), serde_json::json!(1));
            Ok(())
        })
        .unwrap();
        assert_eq!(read_obj(&missing).unwrap()["a"], 1);

        let other = dir.path().join("nope.json");
        assert!(patch(&other, false, |_| Ok(())).is_err());
        assert!(!other.exists());
    }

    #[test]
    fn empty_sub_object_drops_the_key_and_bad_shapes_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.json");
        std::fs::write(&p, r#"{"enabledPlugins":{"x@m":true},"keep":1}"#).unwrap();
        patch(&p, false, |obj| {
            set_sub_object(obj, "enabledPlugins", Obj::new());
            Ok(())
        })
        .unwrap();
        let back = read_obj(&p).unwrap();
        assert!(!back.contains_key("enabledPlugins"), "empty map removes the key");
        assert_eq!(back["keep"], 1);

        // A non-object under the key is an error, not a silent overwrite.
        std::fs::write(&p, r#"{"mcpServers":["not","an","object"]}"#).unwrap();
        let obj = read_obj(&p).unwrap();
        assert!(sub_object(&obj, "mcpServers").is_err());

        // A file that isn't JSON at all fails loudly.
        std::fs::write(&p, "{ nope").unwrap();
        assert!(patch(&p, false, |_| Ok(())).is_err());
    }

    #[test]
    fn a_failing_patch_leaves_the_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.json");
        std::fs::write(&p, r#"{"a":1}"#).unwrap();
        let err = patch(&p, false, |_| Err(std::io::Error::other("nope")));
        assert!(err.is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), r#"{"a":1}"#, "no partial write");
        // And no temp files were left behind.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files cleaned up");
    }
}
