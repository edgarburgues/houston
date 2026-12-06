//! The scan cache: remembers the parsed Mission of every transcript keyed by
//! its LOGICAL key (`<project>/<file>`, see `logical_key`) and validated by
//! (size, mtime), so TUI launches and rescans only re-read files that actually
//! changed. A pure accelerator: any load/save problem simply means a full
//! re-parse. Its own FILE (`<store>/scan-cache-v2.json`), apart from v1's.
//!
//! Stamped with `PARSER_VERSION`: (size, mtime) says whether the FILE changed,
//! not whether the PARSER did, and without the stamp a parser fix never reached
//! a transcript that is no longer being written — which is most of them.

use crate::model::Mission;
use crate::paths::store_dir;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Bump whenever `parse_file` would produce a different Mission from the same
/// bytes (a field read differently, a new sanitizer, a new precedence). A cache
/// written under another version is discarded whole on load.
///
/// 1 was the implicit version of every cache written before the stamp existed
/// (it deserializes as 0, which is just as stale).
pub const PARSER_VERSION: u32 = 2;

#[derive(Serialize, Deserialize, Clone)]
struct Entry {
    size: u64,
    #[serde(rename = "mtimeNs")]
    mtime_ns: i64,
    mission: Mission,
}

#[derive(Serialize, Deserialize, Default)]
struct OnDisk {
    #[serde(default)]
    version: u32,
    entries: HashMap<String, Entry>,
}

/// The logical identity of a transcript: its project dir and file name. The
/// same rule as `claude_settings::history_in` and `Mission::key`, and for the
/// same reason: on Windows the same physical file is reached through several
/// junctioned roots, and canonicalizing paths across junctions is unreliable,
/// while `<project>/<file>` is the same under every root.
pub(crate) fn logical_key(path: &Path) -> String {
    let proj = path.parent().and_then(Path::file_name).unwrap_or_default();
    let file = path.file_name().unwrap_or_default();
    format!("{}/{}", proj.to_string_lossy(), file.to_string_lossy())
}

pub struct Cache {
    path: PathBuf,
    entries: HashMap<String, Entry>,
    /// Paths seen this run; save() prunes the rest.
    used: HashSet<String>,
    dirty: bool,
}

impl Cache {
    /// Read the scan cache from Houston's data dir (empty if missing/unreadable).
    pub fn load() -> Self {
        Self::load_from(store_dir().join("scan-cache-v2.json"))
    }

    pub fn load_from(path: PathBuf) -> Self {
        let entries = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<OnDisk>(&b).ok())
            .filter(|d| d.version == PARSER_VERSION)
            .map(|d| d.entries)
            .unwrap_or_default();
        Cache { path, entries, used: HashSet::new(), dirty: false }
    }

    /// The cached mission if the file is unchanged. Its `path` is the one asked
    /// about, whichever root the entry was first parsed through.
    pub fn lookup(&mut self, path: &Path, fi: &fs::Metadata) -> Option<Mission> {
        let key = logical_key(path);
        let e = self.entries.get(&key)?;
        if e.size != fi.len() || e.mtime_ns != super::mtime_ns(fi) {
            return None;
        }
        let mut m = e.mission.clone();
        m.path = path.to_string_lossy().into_owned();
        self.used.insert(key);
        Some(m)
    }

    pub fn put(&mut self, path: &Path, fi: &fs::Metadata, m: &Mission) {
        let key = logical_key(path);
        self.entries.insert(
            key.clone(),
            Entry { size: fi.len(), mtime_ns: super::mtime_ns(fi), mission: m.clone() },
        );
        self.used.insert(key);
        self.dirty = true;
    }

    /// Persist, pruning entries whose files were not seen this run. Best-effort.
    pub fn save(&mut self) {
        let pruned = self.entries.len() != self.used.len();
        if !self.dirty && !pruned {
            return;
        }
        self.entries.retain(|k, _| self.used.contains(k));
        let disk = OnDisk { version: PARSER_VERSION, entries: std::mem::take(&mut self.entries) };
        if let Some(dir) = self.path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        if let Ok(b) = serde_json::to_vec(&disk) {
            // Two processes may save at once (two TUIs, or a TUI and `houston
            // scan`); `atomic::write` gives each its own temp and renames whole
            // documents only. Best-effort: a failed save costs a re-parse.
            let _ = crate::atomic::write(&self.path, &b);
        }
        self.entries = disk.entries;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn cache_roundtrip_hit_and_invalidation() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("s.jsonl");
        let mut f = fs::File::create(&file).unwrap();
        writeln!(f, r#"{{"type":"user","message":{{"content":"hi"}}}}"#).unwrap();
        drop(f);

        let cache_path = tmp.path().join("cache.json");
        let mut c = Cache::load_from(cache_path.clone());
        let fi = fs::metadata(&file).unwrap();
        assert!(c.lookup(&file, &fi).is_none(), "cold cache must miss");

        let m = crate::scan::parse_file(&file).unwrap();
        c.put(&file, &fi, &m);
        assert!(c.lookup(&file, &fi).is_some(), "hot cache must hit");
        c.save();

        // Reload: still hits for the unchanged file.
        let mut c2 = Cache::load_from(cache_path.clone());
        assert!(c2.lookup(&file, &fi).is_some(), "persisted cache must hit");

        // Grow the file: size changes → miss.
        let mut f = fs::OpenOptions::new().append(true).open(&file).unwrap();
        writeln!(f, r#"{{"type":"user","message":{{"content":"more"}}}}"#).unwrap();
        drop(f);
        let fi2 = fs::metadata(&file).unwrap();
        let mut c3 = Cache::load_from(cache_path);
        assert!(c3.lookup(&file, &fi2).is_none(), "changed file must miss");
    }

    /// An unchanged transcript must still be re-parsed after a parser change:
    /// (size, mtime) cannot see that, the version stamp can.
    #[test]
    fn a_different_parser_version_discards_the_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("p").join("s.jsonl");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "{\"type\":\"user\",\"message\":{\"content\":\"hi\"}}\n").unwrap();
        let fi = fs::metadata(&file).unwrap();
        let cache_path = tmp.path().join("cache.json");

        let mut c = Cache::load_from(cache_path.clone());
        c.put(&file, &fi, &crate::scan::parse_file(&file).unwrap());
        c.save();
        assert!(Cache::load_from(cache_path.clone()).lookup(&file, &fi).is_some(), "same version hits");

        // Same file, same metadata, cache written by another parser version.
        let mut disk: serde_json::Value = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        disk["version"] = serde_json::json!(PARSER_VERSION - 1);
        fs::write(&cache_path, serde_json::to_vec(&disk).unwrap()).unwrap();
        assert!(Cache::load_from(cache_path.clone()).lookup(&file, &fi).is_none(), "old version must miss");

        // A pre-stamp cache (no version at all) is just as stale.
        disk.as_object_mut().unwrap().remove("version");
        fs::write(&cache_path, serde_json::to_vec(&disk).unwrap()).unwrap();
        assert!(Cache::load_from(cache_path).lookup(&file, &fi).is_none(), "unstamped cache must miss");
    }

    #[test]
    fn save_prunes_unseen_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("s.jsonl");
        fs::write(&file, "{}\n").unwrap();
        let cache_path = tmp.path().join("cache.json");

        let mut c = Cache::load_from(cache_path.clone());
        let fi = fs::metadata(&file).unwrap();
        c.put(&file, &fi, &Mission::default());
        c.save();

        // Next run never touches the file → save() drops it.
        let mut c2 = Cache::load_from(cache_path.clone());
        c2.dirty = true;
        c2.save();
        let c3 = Cache::load_from(cache_path);
        assert!(c3.entries.is_empty(), "unseen entries must be pruned");
    }
}
