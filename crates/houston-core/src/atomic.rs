//! One atomic file write, shared.
//!
//! Every file Houston owns is replaced rather than edited in place, so a crash
//! or a kill mid-write can never leave a truncated document where a valid one
//! was. Two details in here are the ones that actually bite, and both were
//! learned the hard way:
//!
//! - **The temp file must be uniquely named.** A fixed `.tmp` lets two writers
//!   interleave — A writes half, B writes half, A renames — and rename half a
//!   document into place. An exclusive create and per-write counter separate threads and processes.
//! - **The rename installs the TEMP file's permissions**, not the target's. So
//!   creating the temp with the default umask silently WIDENS a 0600 file on
//!   every write, which is how a credential store quietly became world-readable
//!   once. The temp is therefore CREATED with the destination's mode (0600 when
//!   there is no destination yet) rather than chmod'ed afterwards — patching it
//!   after the write still leaves the contents exposed while the write runs.
//!
//! This is the one atomic writer in the crate. There used to be three: this
//! one, a copy in `accounts` that got the mode right, and a hand-rolled
//! temp+rename for the refresh stamp in `usage`. Three writers meant the
//! lesson above was learned in one of them and not the others.

use std::fs;
use std::io;
use std::path::Path;

/// Replace `path` with `bytes` atomically, keeping the destination's
/// permissions when it already exists.
pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let base = path.file_name().unwrap_or_default().to_string_lossy();
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        // The mode is set when the temp is CREATED, not patched afterwards.
        // Writing under the default umask and chmod'ing after still exposes
        // the new contents for the length of the write, and for a credential
        // file that is the whole problem rather than a smaller version of it.
        // An existing destination lends its mode; a new file gets 0600,
        // because everything routed through here is Houston's own state.
        let mode = fs::metadata(path).map(|m| m.permissions().mode() & 0o777).unwrap_or(0o600);
        opts.mode(mode);
    }
    let (tmp, mut file) = loop {
        let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = dir.join(format!(".{base}.{}.{seq}.tmp", std::process::id()));
        match opts.open(&tmp) {
            Ok(file) => break (tmp, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    use io::Write;
    // `sync_all` before the rename: without it a power cut right after the
    // rename can leave the NEW name pointing at a file whose data never reached
    // the disk — an empty `.credentials.json` whose old refresh token was
    // already spent server-side is exactly that.
    let result = file.write_all(bytes).and_then(|_| file.flush()).and_then(|_| file.sync_all());
    drop(file);
    let result = result.and_then(|_| rename_retrying(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    } else {
        sync_dir(dir);
    }
    result
}

/// How many times a rename that Windows refused as "in use" is tried.
const RENAME_TRIES: u32 = 6;

/// `fs::rename`, retried briefly when Windows reports the destination as busy.
///
/// On Windows a rename over a file that someone else holds open without
/// `FILE_SHARE_DELETE` fails with a sharing violation (32), a lock violation
/// (33) or ACCESS_DENIED (5): an antivirus scanning the file Houston just wrote,
/// the search indexer, Claude Code reading its own config. Those holds last
/// milliseconds, and giving up on the first one turns a transient into a lost
/// write. The total wait is bounded (~300 ms) so a file that is genuinely locked
/// still fails promptly. Every other error — and every error on other
/// platforms — returns at once.
pub fn rename_retrying(from: &Path, to: &Path) -> io::Result<()> {
    let mut attempt = 0;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if attempt + 1 < RENAME_TRIES && is_transient_share_error(&e) => {
                std::thread::sleep(std::time::Duration::from_millis(10 << attempt));
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Whether an error is Windows' "somebody has it open", worth a short retry.
fn is_transient_share_error(e: &io::Error) -> bool {
    cfg!(windows) && matches!(e.raw_os_error(), Some(5) | Some(32) | Some(33))
}

/// Make the rename itself durable on unix by syncing the directory entry. Best
/// effort: Windows has no directory handle to sync this way, and a failure here
/// cannot undo a rename that already happened.
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = fs::File::open(if dir.as_os_str().is_empty() { Path::new(".") } else { dir }) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Copy `path` aside as `<name>.<tag>-<timestamp>.bak` before a destructive
/// edit, keeping at most `keep` such backups of that file (oldest pruned).
///
/// `Ok(None)` when there is nothing to back up (the file does not exist). The
/// copy goes through `write`, so it is atomic and owner-only when new — the
/// files backed up this way (`.claude.json`, `settings.json`) can hold tokens.
/// The name is unique per call, so a backup never overwrites an earlier one:
/// that is the property a single fixed `.bak` lacks, whose second write
/// destroys the original it was meant to keep.
pub fn backup(path: &Path, tag: &str, keep: usize) -> io::Result<Option<std::path::PathBuf>> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let dir = path.parent().unwrap_or(Path::new("."));
    let base = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let prefix = format!("{base}.{tag}-");
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S%3f").to_string();
    let mut dest = dir.join(format!("{prefix}{stamp}.bak"));
    let mut n = 2;
    while dest.exists() {
        dest = dir.join(format!("{prefix}{stamp}-{n}.bak"));
        n += 1;
    }
    write(&dest, &bytes)?;
    prune_backups(dir, &prefix, keep.max(1));
    Ok(Some(dest))
}

/// Remove the oldest `<prefix>*.bak` files in `dir` beyond `keep`. The names
/// carry a sortable timestamp, so name order is age order.
fn prune_backups(dir: &Path, prefix: &str, keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut found: Vec<std::path::PathBuf> = entries
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.starts_with(prefix) && n.ends_with(".bak")
        })
        .map(|e| e.path())
        .collect();
    found.sort();
    let excess = found.len().saturating_sub(keep);
    for p in &found[..excess] {
        let _ = fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simultaneous_threads_never_share_a_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for n in 0..8u8 {
                let (path, barrier) = (&path, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    for _ in 0..20 { write(path, &vec![n; 64 * 1024]).unwrap(); }
                });
            }
        });
        let bytes = fs::read(path).unwrap();
        assert_eq!(bytes.len(), 64 * 1024);
        assert!(bytes.iter().all(|b| *b == bytes[0]));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn replaces_content_and_leaves_no_temp_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("f.json");
        write(&p, b"first").unwrap();
        write(&p, b"second").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"second");
        let leftovers: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n != "f.json")
            .collect();
        assert!(leftovers.is_empty(), "temp files must not survive a successful write: {leftovers:?}");
    }

    /// The regression this helper exists to prevent: a rename installs the temp
    /// file's mode, so a restrictive destination must not be widened by a write.
    #[cfg(unix)]
    #[test]
    fn an_owner_only_file_stays_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("secret.json");
        fs::write(&p, b"{}").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        write(&p, b"{\"token\":\"x\"}").unwrap();
        let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the write widened a credential file");
    }

    #[test]
    fn backups_never_overwrite_each_other_and_are_pruned() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("settings.json");
        assert!(backup(&p, "fleet", 3).unwrap().is_none(), "nothing to back up");
        let mut made = Vec::new();
        for i in 0..5 {
            write(&p, format!("v{i}").as_bytes()).unwrap();
            made.push(backup(&p, "fleet", 3).unwrap().unwrap());
        }
        let left = fs::read_dir(tmp.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".bak"))
            .count();
        assert_eq!(left, 3, "only the newest three survive");
        assert_eq!(fs::read(&made[4]).unwrap(), b"v4");
        assert_eq!(fs::read(&made[2]).unwrap(), b"v2");
        assert!(!made[0].exists() && !made[1].exists());
        // Another tag's backups are not this tag's to prune.
        backup(&p, "resync", 1).unwrap().unwrap();
        assert!(made[2].exists());
    }

    #[test]
    fn only_windows_sharing_errors_are_retried() {
        let share = io::Error::from_raw_os_error(32);
        let denied = io::Error::from_raw_os_error(5);
        let missing = io::Error::from(io::ErrorKind::NotFound);
        assert_eq!(is_transient_share_error(&share), cfg!(windows));
        assert_eq!(is_transient_share_error(&denied), cfg!(windows));
        assert!(!is_transient_share_error(&missing));
    }

    /// A rename blocked by a reader that did not allow deletion succeeds once
    /// the reader lets go, instead of failing on the first sharing violation.
    #[cfg(windows)]
    #[test]
    fn a_briefly_held_destination_does_not_fail_the_write() {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("busy.json");
        fs::write(&p, b"old").unwrap();
        // FILE_SHARE_READ | FILE_SHARE_WRITE, but not DELETE: a rename over it
        // is refused while this handle is open.
        let holder = fs::OpenOptions::new().read(true).share_mode(0x1 | 0x2).open(&p).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(40));
            drop(holder);
        });
        write(&p, b"new").unwrap();
        release.join().unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"new");
    }

    #[test]
    fn a_missing_parent_is_an_error_not_a_panic() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("nope").join("f.json");
        assert!(write(&p, b"x").is_err());
    }
}
