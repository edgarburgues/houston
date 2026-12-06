//! Streaming .jsonl transcript parser. Read-only; files are parsed line by
//! line so 30 MB transcripts never land in memory whole. `scan_all` (roots.rs)
//! fans out across every discovered root and dedupes by logical key.

mod cache;
mod roots;

pub use cache::Cache;
pub use roots::{project_roots, scan_all};

use crate::model::Mission;
use crate::pathenc;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

/// The subset of a transcript line Houston cares about.
///
/// Every field tolerates an explicit `null` (`nullable`): `#[serde(default)]`
/// only covers a MISSING key, and one `"gitBranch": null` would otherwise throw
/// away the whole line — prompt, timestamp and all.
#[derive(Deserialize, Default)]
#[serde(default)]
struct RawEntry<'a> {
    #[serde(rename = "type", deserialize_with = "nullable")]
    kind: String,
    #[serde(deserialize_with = "nullable")]
    cwd: String,
    #[serde(rename = "gitBranch", deserialize_with = "nullable")]
    git_branch: String,
    #[serde(deserialize_with = "nullable")]
    version: String,
    #[serde(deserialize_with = "nullable")]
    slug: String,
    // User-set names. Each is a record type of its own, not a field on the
    // message lines (see compat::ASSUMPTIONS):
    //   {"type":"custom-title","customTitle":…}  — `claude -n` / `/rename`
    //   {"type":"agent-name","agentName":…}      — the session's agent name
    #[serde(rename = "customTitle", deserialize_with = "nullable")]
    custom_title: String,
    #[serde(rename = "agentName", deserialize_with = "nullable")]
    agent_name: String,
    #[serde(deserialize_with = "nullable")]
    timestamp: String,
    #[serde(rename = "isMeta", deserialize_with = "nullable")]
    is_meta: bool,
    #[serde(rename = "aiTitle", deserialize_with = "nullable")]
    ai_title: String,
    #[serde(rename = "lastPrompt", deserialize_with = "nullable")]
    last_prompt: String,
    #[serde(borrow)]
    message: Option<RawMessage<'a>>,
}

/// A field that may be absent, `null`, or a value: the first two both read as
/// the type's default.
fn nullable<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Deserialize)]
struct RawMessage<'a> {
    #[serde(rename = "role")]
    _role: Option<String>,
    #[serde(borrow)]
    content: Option<&'a RawValue>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ContentPart {
    #[serde(rename = "type", deserialize_with = "nullable")]
    kind: String,
    #[serde(deserialize_with = "nullable")]
    text: String,
    /// For tool_use parts.
    #[serde(deserialize_with = "nullable")]
    name: String,
}

/// Names seen so far in one transcript. The last record of each kind wins: a
/// second `/rename` replaces the first.
#[derive(Default)]
struct Names {
    custom_title: String,
    agent_name: String,
    ai_title: String,
}

/// Parse one transcript into a Mission. Returns None when the file is
/// unreadable or carries no id.
pub fn parse_file(path: &Path) -> Option<Mission> {
    let f = File::open(path).ok()?;
    let meta = f.metadata().ok();

    let mut m = Mission {
        path: path.to_string_lossy().into_owned(),
        id: path.file_stem()?.to_string_lossy().into_owned(),
        project: path.parent()?.file_name()?.to_string_lossy().into_owned(),
        ..Default::default()
    };
    if let Some(fi) = &meta {
        m.size_bytes = fi.len();
        m.mtime_ns = mtime_ns(fi);
    }
    // A "subagents" dir under <dir>/<id>/ means this mission spawned subagents.
    if let Some(dir) = path.parent() {
        if dir.join(&m.id).join("subagents").is_dir() {
            m.has_subagents = true;
        }
    }

    let mut reader = BufReader::with_capacity(1 << 20, f);
    let mut names = Names::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        // Bytes, not `read_line`: a line that is not valid UTF-8 (a write torn
        // by a crash, a pasted binary blob) must cost that line only. With
        // `read_line` it was an Err that ended the parse, and the truncated
        // mission was then cached as if it were complete.
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) => {
                let Ok(s) = std::str::from_utf8(&line) else { continue };
                let s = s.trim();
                if !s.is_empty() {
                    ingest(&mut m, &mut names, s);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    // Precedence: a title the user typed (`/rename`, `-n`) beats the agent's
    // name, which beats Claude's generated aiTitle, which beats the first prompt.
    m.name = if !names.custom_title.is_empty() { names.custom_title } else { names.agent_name };
    m.title = if !m.name.is_empty() {
        m.name.clone()
    } else if !names.ai_title.is_empty() {
        names.ai_title
    } else {
        first_line(&m.first_prompt).to_string()
    };
    // m.cwd currently holds the creation cwd; resolve the dir that actually
    // encodes back to the project folder so `claude --resume` finds the session.
    m.cwd = pathenc::resolve_resume_dir(&m.cwd, &m.last_cwd, &m.project);
    Some(m)
}

pub(crate) fn mtime_ns(fi: &std::fs::Metadata) -> i64 {
    fi.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

/// One-line display text from a transcript: sanitized at ingestion, so nothing
/// downstream (TUI, CLI, cache, export list) ever sees a raw escape sequence.
fn clean(s: &str) -> String {
    crate::text::sanitize_line(s).trim().to_string()
}

/// Replace `slot` with the cleaned `value` unless that leaves nothing to show.
fn keep(slot: &mut String, value: &str) {
    let v = clean(value);
    if !v.is_empty() {
        *slot = v;
    }
}

fn ingest(m: &mut Mission, names: &mut Names, line: &str) {
    let Ok(e) = serde_json::from_str::<RawEntry>(line) else {
        return;
    };
    // Capture common fields wherever they appear (they repeat on most lines).
    // Cwd: keep the FIRST seen as creation cwd and the latest as last_cwd.
    if !e.cwd.is_empty() {
        if m.cwd.is_empty() {
            m.cwd = e.cwd.clone();
        }
        m.last_cwd = e.cwd;
    }
    if !e.git_branch.is_empty() {
        m.git_branch = clean(&e.git_branch);
    }
    if !e.version.is_empty() {
        m.version = clean(&e.version);
    }
    if !e.slug.is_empty() {
        m.slug = clean(&e.slug);
    }
    match e.kind.as_str() {
        "custom-title" => keep(&mut names.custom_title, &e.custom_title),
        "agent-name" => keep(&mut names.agent_name, &e.agent_name),
        "ai-title" => keep(&mut names.ai_title, &e.ai_title),
        "last-prompt" => {
            let txt = crate::text::sanitize_text(&e.last_prompt);
            if !txt.trim().is_empty() {
                m.last_prompt = txt;
            }
        }
        "user" => {
            let txt = message_text(e.message.as_ref());
            if !txt.is_empty() && !e.is_meta {
                m.user_msgs += 1;
                if m.first_prompt.is_empty() {
                    m.first_prompt = crate::text::sanitize_text(&txt);
                }
            }
            stamp_time(m, &e.timestamp);
        }
        "assistant" => {
            m.assistant_msgs += 1;
            for name in tool_names(e.message.as_ref()) {
                *m.tools.entry(clean(&name)).or_insert(0) += 1;
            }
            stamp_time(m, &e.timestamp);
        }
        _ => {}
    }
}

/// Pull human/assistant prose out of a message, ignoring tool_result /
/// tool_use / image payloads (huge and not useful to search).
fn message_text(msg: Option<&RawMessage>) -> String {
    let Some(raw) = msg.and_then(|m| m.content) else {
        return String::new();
    };
    let trimmed = raw.get().trim_start();
    if trimmed.starts_with('"') {
        return serde_json::from_str::<String>(raw.get()).unwrap_or_default();
    }
    let Ok(parts) = serde_json::from_str::<Vec<ContentPart>>(raw.get()) else {
        return String::new();
    };
    parts
        .into_iter()
        .filter(|p| p.kind == "text" && !p.text.trim().is_empty())
        .map(|p| p.text)
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_names(msg: Option<&RawMessage>) -> Vec<String> {
    let Some(raw) = msg.and_then(|m| m.content) else {
        return Vec::new();
    };
    if raw.get().trim_start().starts_with('"') {
        return Vec::new();
    }
    let Ok(parts) = serde_json::from_str::<Vec<ContentPart>>(raw.get()) else {
        return Vec::new();
    };
    parts
        .into_iter()
        .filter(|p| p.kind == "tool_use" && !p.name.is_empty())
        .map(|p| p.name)
        .collect()
}

fn stamp_time(m: &mut Mission, ts: &str) {
    if ts.is_empty() {
        return;
    }
    let Ok(t) = DateTime::parse_from_rfc3339(ts) else {
        return;
    };
    let t: DateTime<Utc> = t.with_timezone(&Utc);
    if m.first_time.is_none_or(|f| t < f) {
        m.first_time = Some(t);
    }
    if m.last_time.is_none_or(|l| t > l) {
        m.last_time = Some(t);
    }
}

fn first_line(s: &str) -> &str {
    let s = s.trim();
    s.split('\n').next().unwrap_or("").trim_end()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_transcript(dir: &Path, project: &str, id: &str, lines: &[&str]) -> std::path::PathBuf {
        let pdir = dir.join(project);
        std::fs::create_dir_all(&pdir).unwrap();
        let p = pdir.join(format!("{id}.jsonl"));
        let mut f = File::create(&p).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
        p
    }

    #[test]
    fn parses_a_minimal_transcript() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write_transcript(
            tmp.path(),
            "C--work-proj",
            "sess1",
            &[
                r#"{"type":"user","cwd":"C:\\work\\proj","gitBranch":"main","version":"2.1.0","timestamp":"2026-07-01T10:00:00Z","message":{"role":"user","content":"hola houston"}}"#,
                r#"{"type":"assistant","timestamp":"2026-07-01T10:00:05Z","message":{"role":"assistant","content":[{"type":"text","text":"hola!"},{"type":"tool_use","name":"Bash"}]}}"#,
                r#"{"type":"ai-title","aiTitle":"Saludo inicial"}"#,
            ],
        );
        let m = parse_file(&p).unwrap();
        assert_eq!(m.id, "sess1");
        assert_eq!(m.project, "C--work-proj");
        assert_eq!(m.title, "Saludo inicial");
        assert_eq!(m.first_prompt, "hola houston");
        assert_eq!(m.user_msgs, 1);
        assert_eq!(m.assistant_msgs, 1);
        assert_eq!(m.tools.get("Bash"), Some(&1));
        assert_eq!(m.git_branch, "main");
        assert!(m.first_time.is_some());
    }

    #[test]
    fn meta_user_lines_do_not_count_or_set_first_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write_transcript(
            tmp.path(),
            "C--x",
            "s",
            &[
                r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"<system>meta</system>"}}"#,
                r#"{"type":"user","message":{"role":"user","content":"the real one"}}"#,
            ],
        );
        let m = parse_file(&p).unwrap();
        assert_eq!(m.user_msgs, 1);
        assert_eq!(m.first_prompt, "the real one");
        assert_eq!(m.title, "the real one");
    }

    /// A synthetic transcript with the record shapes a current Claude Code
    /// writes (2.1.2xx/3xx): name records of their own, attachments, cost and
    /// request bookkeeping, nulls in places serde used to choke on. The values
    /// are invented; only the shapes are copied.
    const CURRENT: &[&str] = &[
        r#"{"type":"custom-title","customTitle":"first rename","sessionId":"s"}"#,
        r#"{"type":"agent-name","agentName":"helper","sessionId":"s"}"#,
        r#"{"type":"permission-mode","permissionMode":"default","sessionId":"s"}"#,
        r#"{"type":"file-history-snapshot","messageId":"m1","snapshot":{"messageId":"m1","trackedFileBackups":{},"timestamp":"2026-11-01T10:00:00Z"},"isSnapshotUpdate":false}"#,
        r#"{"parentUuid":null,"isSidechain":false,"promptId":"p1","type":"user","message":{"role":"user","content":"fix the \u001b[31mred\u001b[0m build"},"uuid":"u1","timestamp":"2026-11-01T10:00:00Z","permissionMode":"default","origin":{"kind":"human"},"sessionKind":"interactive","userType":"external","entrypoint":"cli","cwd":"C:\\work\\proj","sessionId":"s","version":"2.1.300","gitBranch":"main"}"#,
        r#"{"parentUuid":"u1","isSidechain":false,"attachment":{"type":"todo","snapshot":{}},"type":"attachment","uuid":"a1","timestamp":"2026-11-01T10:00:01Z","rendered":[{}],"cwd":"C:\\work\\proj","sessionId":"s","version":"2.1.300","gitBranch":"main"}"#,
        r#"{"parentUuid":"a1","isSidechain":false,"message":{"model":"m","id":"x","type":"message","role":"assistant","content":[{"type":"thinking","thinking":"…"},{"type":"text","text":"on it"},{"type":"tool_use","id":"t1","name":"Bash","input":{}}],"container":null,"stop_reason":"tool_use","stop_sequence":null,"usage":{}},"type":"assistant","uuid":"r1","timestamp":"2026-11-01T10:00:05Z","cwd":"C:\\work\\proj","sessionId":"s","version":"2.1.300","gitBranch":null}"#,
        r#"{"type":"ai-title","aiTitle":"Generated title","sessionId":"s"}"#,
        r#"{"type":"api-request-blob","sessionId":"s","hash":"h","message":{"role":"user","content":[{"type":"text","text":"not a turn"}]}}"#,
        r#"{"type":"system","subtype":"turn_duration","durationMs":1,"timestamp":"2026-11-01T10:00:06Z","isMeta":true,"cwd":"C:\\work\\proj","sessionId":"s","version":"2.1.300","gitBranch":"main"}"#,
        r#"{"type":"custom-title","customTitle":"second rename","sessionId":"s"}"#,
        r#"{"type":"last-prompt","lastPrompt":"fix the build","leafUuid":"r1","sessionId":"s"}"#,
        r#"{"type":"cost-state","sessionId":"s","totalCostUSD":0.5,"modelUsage":{}}"#,
    ];

    #[test]
    fn a_current_transcript_parses_with_its_real_names() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write_transcript(tmp.path(), "C--work-proj", "s", CURRENT);
        let m = parse_file(&p).unwrap();
        // custom-title beats agent-name and aiTitle, and the LAST rename wins.
        assert_eq!(m.name, "second rename");
        assert_eq!(m.title, "second rename");
        assert_eq!(m.user_msgs, 1, "api-request-blob is not a turn");
        assert_eq!(m.assistant_msgs, 1, "the assistant line with a null gitBranch is not dropped");
        assert_eq!(m.tools.get("Bash"), Some(&1));
        // Sanitized at ingestion: no ESC, and no `[31m` debris either.
        assert_eq!(m.first_prompt, "fix the red build");
        assert_eq!(m.last_prompt, "fix the build");
        assert_eq!(m.git_branch, "main", "a null gitBranch does not clear the branch");
        assert_eq!(m.version, "2.1.300");
        assert!(m.last_time.is_some());
    }

    #[test]
    fn name_precedence_is_custom_title_then_agent_name_then_ai_title() {
        let tmp = tempfile::tempdir().unwrap();
        let only_agent = write_transcript(
            tmp.path(),
            "C--x",
            "a",
            &[
                r#"{"type":"ai-title","aiTitle":"generated"}"#,
                r#"{"type":"agent-name","agentName":"old agent"}"#,
                r#"{"type":"agent-name","agentName":"new agent"}"#,
                r#"{"type":"user","message":{"role":"user","content":"hi"}}"#,
            ],
        );
        let m = parse_file(&only_agent).unwrap();
        assert_eq!(m.title, "new agent");
        // A rename beats the agent name even when the agent name comes later.
        let both = write_transcript(
            tmp.path(),
            "C--x",
            "b",
            &[
                r#"{"type":"custom-title","customTitle":"mine"}"#,
                r#"{"type":"agent-name","agentName":"agent"}"#,
                r#"{"type":"ai-title","aiTitle":"generated"}"#,
            ],
        );
        assert_eq!(parse_file(&both).unwrap().title, "mine");
        // Neither: the generated title, then the first prompt.
        let none = write_transcript(tmp.path(), "C--x", "c", &[r#"{"type":"ai-title","aiTitle":"generated"}"#]);
        assert_eq!(parse_file(&none).unwrap().title, "generated");
        // A title carrying escapes or bidi controls is cleaned before display.
        let dirty = write_transcript(
            tmp.path(),
            "C--x",
            "d",
            &[r#"{"type":"custom-title","customTitle":"\u001b]0;pwned\u0007ok\u202e\u009b2J"}"#],
        );
        assert_eq!(parse_file(&dirty).unwrap().title, "ok");
    }

    /// A torn write in the middle of a transcript costs that line, not the rest
    /// of the file (which used to be lost AND cached as complete).
    #[test]
    fn invalid_utf8_mid_file_skips_only_that_line() {
        let tmp = tempfile::tempdir().unwrap();
        let pdir = tmp.path().join("C--x");
        std::fs::create_dir_all(&pdir).unwrap();
        let p = pdir.join("s.jsonl");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"{\"type\":\"user\",\"message\":{\"content\":\"one\"}}\n");
        bytes.extend_from_slice(b"{\"type\":\"user\",\"message\":{\"content\":\"\xff\xfe broken\"}}\n");
        bytes.extend_from_slice(b"{\"type\":\"user\",\"message\":{\"content\":\"three\"}}\n");
        bytes.extend_from_slice(b"{\"type\":\"custom-title\",\"customTitle\":\"after the tear\"}\n");
        std::fs::write(&p, bytes).unwrap();
        let m = parse_file(&p).unwrap();
        assert_eq!(m.user_msgs, 2);
        assert_eq!(m.title, "after the tear");
    }

    #[test]
    fn null_fields_do_not_drop_the_line() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write_transcript(
            tmp.path(),
            "C--x",
            "s",
            &[
                r#"{"type":"user","cwd":null,"slug":null,"isMeta":null,"timestamp":null,"version":null,"message":{"role":null,"content":[{"type":"text","text":"kept"},{"type":"text","text":null}]}}"#,
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":null},{"type":"tool_use","name":"Read"}]}}"#,
            ],
        );
        let m = parse_file(&p).unwrap();
        assert_eq!(m.user_msgs, 1);
        assert_eq!(m.first_prompt, "kept");
        assert_eq!(m.tools.get("Read"), Some(&1));
    }

    #[test]
    fn garbage_lines_are_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write_transcript(
            tmp.path(),
            "C--x",
            "s",
            &["not json at all", r#"{"type":"user","message":{"content":"ok"}}"#],
        );
        let m = parse_file(&p).unwrap();
        assert_eq!(m.user_msgs, 1);
    }
}
