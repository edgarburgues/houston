//! Renders a mission's transcript to a readable Markdown file.

use crate::model::Mission;
use std::io::{BufRead, BufWriter, Write};
use std::path::{Path, PathBuf};

/// One line of the .jsonl transcript, reduced to what the export needs.
#[derive(serde::Deserialize)]
struct RawEntry {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    message: Option<Msg>,
    #[serde(default, rename = "isMeta")]
    is_meta: bool,
}

#[derive(serde::Deserialize)]
struct Msg {
    #[serde(default)]
    content: serde_json::Value,
}

/// Write the mission as Markdown to `out_path` and return the path.
pub fn mission(m: &Mission, out_path: &Path) -> std::io::Result<PathBuf> {
    let file = std::fs::File::open(&m.path)?;
    if let Some(dir) = out_path.parent() {
        ensure_export_dir(dir)?;
    }
    // Transcripts routinely contain secrets (keys pasted into prompts, tool
    // output), so the file is created for the owner only — never handed to
    // every local user via default perms.
    let out = create_private(out_path)?;
    let mut w = BufWriter::new(out);

    let title = if m.title.is_empty() { m.id.as_str() } else { m.title.as_str() };
    writeln!(w, "# {title}\n")?;
    writeln!(
        w,
        "- **Mission**: `{}`\n- **Project**: {}\n- **cwd**: `{}`\n- **Branch**: {}",
        m.id, m.project, m.cwd, m.git_branch
    )?;
    if let (Some(first), Some(last)) = (m.first_time, m.last_time) {
        writeln!(
            w,
            "- **Period**: {} → {}",
            first.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M"),
            last.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M")
        )?;
    }
    writeln!(w, "- **Messages**: {} · **Tool calls**: {}\n\n---\n", m.message_count(), m.tool_calls())?;

    // 1 MiB buffer: transcript lines can be very long (whole file contents).
    // Lines are read as BYTES: `lines()` fails on the first invalid UTF-8 and
    // the old `break` there silently truncated the export at that point. One
    // bad line (a write cut inside a multibyte character) now costs that line.
    let mut reader = std::io::BufReader::with_capacity(1 << 20, file);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break, // an unreadable tail ends the export, never fails it
        }
        let Ok(line) = std::str::from_utf8(&buf) else { continue };
        let line = line.trim();
        if !line.is_empty() {
            write_turn(&mut w, line)?;
        }
    }
    w.flush()?;
    Ok(out_path.to_path_buf())
}

/// Create/truncate a file readable only by its owner.
///
/// On unix that is a 0600 mode. On Windows a new file INHERITS the directory's
/// ACL, which for a shared or reconfigured location can be wider than the
/// profile default — so the inherited entries are stripped and an explicit
/// owner-only ACL is applied with `icacls`. Best effort: if `icacls` is missing
/// the export still happens (refusing to export would be worse), but the caller
/// is told the file holds secrets either way.
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let f = opts.open(path)?;
    #[cfg(windows)]
    restrict_to_owner_windows(path);
    Ok(f)
}

/// The broad groups that must never keep access to a private file: Everyone,
/// Authenticated Users and BUILTIN\Users. By SID, so it works whatever language
/// Windows names them in.
#[cfg(windows)]
const BROAD_GROUPS: [&str; 3] = ["*S-1-1-0", "*S-1-5-11", "*S-1-5-32-545"];

/// Make a file or folder private to the current user.
///
/// What this guarantees: no inherited entries, full control for the current
/// user, and no entry for any of `BROAD_GROUPS` — so no other ordinary account
/// can read it. What it does NOT do is empty the DACL of everything else:
/// `/inheritance:r` drops only INHERITED entries, so where a folder was created
/// with explicit ones (a parent with nothing inheritable, as on CI runners,
/// gets the token's default DACL), SYSTEM and Administrators stay. Those can
/// read any file on the machine anyway. An earlier comment here claimed it
/// "leaves nobody else on the DACL"; a CI run showed otherwise.
#[cfg(windows)]
fn restrict_to_owner_windows(path: &Path) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let Ok(user) = std::env::var("USERNAME") else { return };
    let icacls = |args: &[&str]| {
        let _ = std::process::Command::new("icacls")
            .arg(path)
            .args(args)
            .arg("/q")
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    };
    icacls(&["/inheritance:r", "/grant:r", &format!("{user}:F")]);
    // Explicit grants to the broad groups survive `/inheritance:r`.
    let mut remove = vec!["/remove:g"];
    remove.extend(BROAD_GROUPS);
    icacls(&remove);
}

/// Make sure `dir` exists, and make owner-only ONLY the directories this call
/// creates, so a transcript is never briefly world-readable via a permissive
/// parent Houston made.
///
/// A directory that already existed is the user's, and its ACL is not ours to
/// change. This used to restrict `dir` unconditionally — and `dir` is whatever
/// the user named: `houston export <id> ~/Desktop/a.md` stripped the Desktop's
/// inherited SYSTEM/Administrators entries (`icacls /inheritance:r`), and
/// Windows propagates that to everything under it. The exported FILE is still
/// made owner-only by `create_private`, which is what protects its contents.
pub fn ensure_export_dir(dir: &Path) -> std::io::Result<()> {
    for d in create_dirs(dir)? {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700));
        }
        #[cfg(windows)]
        restrict_to_owner_windows(&d);
        #[cfg(not(any(unix, windows)))]
        let _ = d;
    }
    Ok(())
}

/// `create_dir_all`, returning the directories that did not exist before
/// (outermost first) — the only ones whose permissions are Houston's to set.
fn create_dirs(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut missing = Vec::new();
    let mut cur = Some(dir);
    while let Some(d) = cur {
        if d.as_os_str().is_empty() || d.exists() {
            break;
        }
        missing.push(d.to_path_buf());
        cur = d.parent();
    }
    missing.reverse();
    std::fs::create_dir_all(dir)?;
    Ok(missing)
}

/// The one-line warning a caller should show after exporting. Transcripts
/// routinely contain API keys pasted into prompts and secrets surfaced by tool
/// output, and the file is plaintext on disk from here on.
pub fn secrets_warning(path: &Path) -> String {
    format!("{} is PLAINTEXT and may contain secrets from the transcript", path.display())
}

fn write_turn<W: Write>(w: &mut W, line: &str) -> std::io::Result<()> {
    let Ok(e) = serde_json::from_str::<RawEntry>(line) else { return Ok(()) };
    let Some(msg) = e.message else { return Ok(()) };
    let txt = text(&msg.content);
    if txt.trim().is_empty() {
        return Ok(());
    }
    match e.kind.as_str() {
        // Meta user entries are machinery (command output, hook noise), not
        // something the person typed.
        "user" if !e.is_meta => writeln!(w, "### 🧑 User\n\n{txt}\n"),
        "assistant" => writeln!(w, "### 🤖 Claude\n\n{txt}\n"),
        _ => Ok(()),
    }
}

/// The prose of a message's content: either a bare string or the text parts of
/// a content array (tool_use/tool_result blocks are skipped).
fn text(raw: &serde_json::Value) -> String {
    if let Some(s) = raw.as_str() {
        return s.to_string();
    }
    let Some(parts) = raw.as_array() else { return String::new() };
    parts
        .iter()
        .filter(|p| p.get("type").and_then(|t| t.as_str()) == Some("text"))
        .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
        .filter(|t| !t.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// A filesystem-safe default file name for a mission's export.
pub fn default_name(m: &Mission) -> String {
    let short: String = m.id.chars().take(8).collect();
    // No title: the short id alone, not "<full-id>-<short-id>".
    if m.title.trim().is_empty() {
        return format!("{short}.md");
    }
    let slug: String = m
        .title
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    let slug = slug.trim_matches('-').to_lowercase();
    let slug: String = slug.chars().take(60).collect();
    // A title of only punctuation slugs to nothing — fall back to the id.
    if slug.is_empty() {
        format!("{short}.md")
    } else {
        format!("{slug}-{short}.md")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transcript() -> String {
        [
            // A plain-string user turn.
            r#"{"type":"user","message":{"role":"user","content":"arregla el bug"}}"#,
            // An assistant turn with mixed parts: text survives, tool_use doesn't.
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Mirando el código"},{"type":"tool_use","name":"Read","input":{}},{"type":"text","text":"Ya está"}]}}"#,
            // Meta user entries are machinery, not prose.
            r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"<command-output>noise</command-output>"}}"#,
            // Empty content is skipped.
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"   "}]}}"#,
            // A summary line has no message at all.
            r#"{"type":"summary","summary":"x"}"#,
            // A malformed line must not abort the export.
            r#"{not json"#,
        ]
        .join("\n")
    }

    #[test]
    fn renders_prose_and_skips_machinery() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("t.jsonl");
        std::fs::write(&src, transcript()).unwrap();

        let mut m = Mission {
            id: "abcd1234efgh".into(),
            project: "C--Users-me-proj".into(),
            title: "Arreglar el scanner".into(),
            cwd: r"C:\p".into(),
            git_branch: "v2".into(),
            path: src.to_string_lossy().into_owned(),
            user_msgs: 2,
            assistant_msgs: 2,
            ..Default::default()
        };
        m.tools.insert("Read".into(), 3);

        let out = dir.path().join("out.md");
        mission(&m, &out).unwrap();
        let md = std::fs::read_to_string(&out).unwrap();

        // Header carries the identity and the counters.
        assert!(md.starts_with("# Arreglar el scanner"));
        assert!(md.contains("`abcd1234efgh`"));
        assert!(md.contains("**Branch**: v2"));
        assert!(md.contains("**Messages**: 4 · **Tool calls**: 3"));
        // Prose from both roles, in order.
        assert!(md.contains("### 🧑 User\n\narregla el bug"));
        assert!(md.contains("### 🤖 Claude\n\nMirando el código\n\nYa está"));
        // Machinery, empties and junk are all absent.
        assert!(!md.contains("command-output"), "meta turns excluded");
        assert!(!md.contains("tool_use"), "tool blocks excluded");
        assert_eq!(md.matches("### 🤖 Claude").count(), 1, "empty turn skipped");
    }

    fn mission_at(src: &Path) -> Mission {
        Mission { id: "abcd1234".into(), path: src.to_string_lossy().into_owned(), ..Default::default() }
    }

    /// A line cut inside a multibyte character costs that line, not the rest
    /// of the export: `lines()` + `break` used to truncate everything after it.
    #[test]
    fn invalid_utf8_mid_file_skips_the_line_and_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("t.jsonl");
        let mut raw = br#"{"type":"user","message":{"content":"antes"}}"#.to_vec();
        raw.push(b'\n');
        raw.extend_from_slice(b"{\"type\":\"user\",\"message\":{\"content\":\"roto \xC3\"}}\n");
        raw.extend_from_slice(br#"{"type":"assistant","message":{"content":"despues"}}"#);
        std::fs::write(&src, raw).unwrap();
        let out = dir.path().join("out.md");
        mission(&mission_at(&src), &out).unwrap();
        let md = std::fs::read_to_string(&out).unwrap();
        assert!(md.contains("antes"));
        assert!(md.contains("despues"), "everything after the bad line was lost:\n{md}");
        assert!(!md.contains("roto"));
    }

    #[test]
    fn only_directories_the_export_creates_are_reported_as_ours() {
        let dir = tempfile::tempdir().unwrap();
        assert!(create_dirs(dir.path()).unwrap().is_empty(), "an existing dir is not ours");
        let deep = dir.path().join("a").join("b");
        assert_eq!(create_dirs(&deep).unwrap(), vec![dir.path().join("a"), deep.clone()]);
        assert!(deep.is_dir());
    }

    /// B9: exporting into a folder the user chose must not touch its ACL.
    ///
    /// Compared before/after rather than by looking for inherited `(I)` entries:
    /// whether a new folder inherits depends on its parent, and on the CI runner
    /// the temp dir has no inheritable entries, so a fresh folder gets explicit
    /// ones from the token's default DACL. An earlier version made "inherits" a
    /// precondition and failed there before testing anything.
    #[cfg(windows)]
    #[test]
    fn exporting_into_an_existing_folder_leaves_its_acl_alone() {
        // The ACE lines of `icacls <p>`: the first follows the path, the rest are
        // indented under it; the trailing summary line has no ":(".
        let aces = |p: &Path| -> Vec<String> {
            let out = std::process::Command::new("icacls").arg(p).output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            let path = p.display().to_string();
            text.lines()
                .filter(|l| l.contains(":("))
                .map(|l| l.trim_start_matches(path.as_str()).trim().to_string())
                .collect()
        };
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("t.jsonl");
        std::fs::write(&src, r#"{"type":"user","message":{"content":"hola"}}"#).unwrap();
        let users = dir.path().join("Desktop");
        std::fs::create_dir_all(&users).unwrap();
        let before = aces(&users);
        assert!(before.len() > 1, "precondition: more than one principal on the folder: {before:?}");

        mission(&mission_at(&src), &users.join("a.md")).unwrap();
        assert_eq!(aces(&users), before, "exporting changed the ACL of a folder the user chose");

        // A folder the export itself creates IS made private: nothing inherited,
        // full control for the current user. (Explicit SYSTEM/Administrators may
        // remain where the folder was born with them — see
        // `restrict_to_owner_windows`; the broad groups are covered below.)
        let made = users.join("houston-made");
        mission(&mission_at(&src), &made.join("a.md")).unwrap();
        let made_aces = aces(&made);
        assert!(made_aces.iter().all(|a| !a.contains("(I)")), "a folder Houston created still inherits: {made_aces:?}");
        let me = std::env::var("USERNAME").unwrap().to_lowercase();
        assert!(
            made_aces.iter().any(|a| a.to_lowercase().contains(&format!("\\{me}:")) && a.contains("(F)")),
            "the current user has no full control on a folder Houston created: {made_aces:?}"
        );
    }

    /// An explicit grant to a broad group survives `/inheritance:r`, so making a
    /// path private has to remove it on purpose.
    ///
    /// The folder gets an explicit read-only grant for BUILTIN\Users (by SID).
    /// It is recognised by its rights, `:(R)` with no inheritance flags — the
    /// only such entry — rather than by name, which Windows localises, and
    /// nothing is assumed about what ELSE the folder holds: on the CI runner a
    /// new folder also carries explicit SYSTEM/Administrators/owner entries,
    /// which a first version of this test assumed away.
    #[cfg(windows)]
    #[test]
    fn making_a_path_private_drops_explicit_broad_groups() {
        let entries = |p: &Path| -> Vec<String> {
            let out = std::process::Command::new("icacls").arg(p).output().unwrap();
            let path = p.display().to_string();
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| l.contains(":("))
                .map(|l| l.trim_start_matches(path.as_str()).trim().to_string())
                .collect()
        };
        let users_read = |es: &[String]| es.iter().any(|e| e.ends_with(":(R)"));
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("private");
        std::fs::create_dir(&p).unwrap();
        std::process::Command::new("icacls").arg(&p).args(["/grant", "*S-1-5-32-545:(R)"]).output().unwrap();
        assert!(users_read(&entries(&p)), "precondition: an explicit read for Users: {:?}", entries(&p));

        restrict_to_owner_windows(&p);
        let after = entries(&p);
        assert!(!users_read(&after), "the explicit grant to Users survived: {after:?}");
        let me = std::env::var("USERNAME").unwrap().to_lowercase();
        assert!(
            after.iter().any(|e| e.to_lowercase().contains(&format!("\\{me}:")) && e.contains("(F)")),
            "the owner has no full control: {after:?}"
        );
    }

    #[test]
    fn title_falls_back_to_id_and_names_are_safe() {
        let m = Mission { id: "0123456789".into(), ..Default::default() };
        assert_eq!(default_name(&m), "01234567.md");
        let m2 = Mission { id: "0123456789".into(), title: "Fix: the/thing (v2)!".into(), ..Default::default() };
        let n = default_name(&m2);
        // Punctuation becomes '-', and the trailing run is trimmed.
        assert_eq!(n, "fix--the-thing--v2-01234567.md");
        assert!(!n.contains('/') && !n.contains(':'), "no path separators");
        // A title that slugs to nothing also falls back to the id.
        let m3 = Mission { id: "0123456789".into(), title: "!!! ///".into(), ..Default::default() };
        assert_eq!(default_name(&m3), "01234567.md");
    }

    #[test]
    fn text_handles_both_content_shapes() {
        assert_eq!(text(&serde_json::json!("hola")), "hola");
        assert_eq!(text(&serde_json::json!([{"type":"text","text":"a"},{"type":"text","text":"b"}])), "a\n\nb");
        assert_eq!(text(&serde_json::json!([{"type":"tool_result","content":"x"}])), "");
        assert_eq!(text(&serde_json::json!(null)), "");
        assert_eq!(text(&serde_json::json!(42)), "");
    }
}
