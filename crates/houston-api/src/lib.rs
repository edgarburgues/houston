//! houston-api — the versioned component contract Houston 2.0 plugins build
//! against. Language-agnostic (serde/JSON), used by compiled WASM plugins. Built-in widgets use
//! the richer in-process `Widget` trait directly; this is the shape everything
//! crosses the plugin boundary as.
//!
//! Stability: the host announces `API_VERSION`; a plugin manifest states the
//! `api` it targets. The host refuses a plugin whose api it doesn't implement,
//! with a clear message — never a silent misbehavior.

use serde::{Deserialize, Serialize};

/// The contract version. Bump on any breaking change to the types below.
pub const API_VERSION: u32 = 1;

/// A read-only snapshot of the selected mission, handed to a widget so it can
/// render context (git badges, jira keys, quota for the active account…). A
/// subset of the full model — the plugin boundary never carries the whole
/// transcript.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MissionInfo {
    pub key: String,
    pub id: String,
    pub project: String,
    pub title: String,
    pub cwd: String,
    pub git_branch: String,
    pub version: String,
    pub tags: Vec<String>,
}

/// What the host asks a widget to produce, for a given pane geometry.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RenderRequest {
    pub api: u32,
    /// Inner width/height in cells (inside the pane border).
    pub width: u16,
    pub height: u16,
    pub focused: bool,
    /// The selected mission, if any.
    pub selection: Option<MissionInfo>,
    /// The plugin's settings from config (opaque; the plugin documents it).
    pub settings: serde_json::Value,
}

/// A single input event delivered to a focused/hovered widget.
///
/// `Unknown` is the forward-compatibility valve: a plugin built against this
/// version must keep working when a newer host starts sending an event kind it
/// has never heard of. Without it the WHOLE `Call` fails to deserialize and the
/// plugin cannot even render. A plugin should treat `Unknown` as "ignore the
/// event, just render".
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Event {
    Key { ch: char },
    Click { row: u16, col: u16 },
    Scroll { up: bool },
    /// Any event kind this version of the contract does not know.
    #[serde(other)]
    Unknown,
}

/// A call across the boundary: render, or handle an event then render. One
/// entrypoint serves both — the plugin switches on the variant.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "call", rename_all = "lowercase")]
pub enum Call {
    Render { req: RenderRequest },
    Event { event: Event, req: RenderRequest },
}

/// A styled color: a name ("white", "cyan"), an ANSI-256 index as a string
/// ("240"), or None to inherit the pane's default. The host maps it through
/// the theme, so plugins stay theme-friendly.
pub type ColorSpec = Option<String>;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SpanStyle {
    pub fg: ColorSpec,
    pub bold: bool,
    pub dim: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Span {
    pub text: String,
    #[serde(flatten)]
    pub style: SpanStyle,
}

impl Span {
    pub fn plain(text: impl Into<String>) -> Self {
        Span { text: text.into(), style: SpanStyle::default() }
    }
}

/// One rendered line: a sequence of styled spans.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Line {
    pub spans: Vec<Span>,
}

impl Line {
    pub fn plain(text: impl Into<String>) -> Self {
        Line { spans: vec![Span::plain(text)] }
    }
}

/// A side effect a widget can request from the host.
///
/// This is the ONLY channel out of a plugin, so it is deliberately tiny. A WASM
/// plugin has no WASI: no files, no network, no syscalls. Anything added here is
/// therefore a hole punched in that boundary, and has to earn it.
///
/// An `OpenUrl` effect used to live here. It was never implemented, and it is a
/// textbook exfiltration channel: a guest with no network could still encode
/// whatever it can see (mission titles, paths, branches) into a URL and have the
/// HOST fetch it. It was removed rather than wired, because "the plugin cannot
/// reach the network" should be a property of the design, not a promise that one
/// convenience feature quietly voids.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "effect", rename_all = "lowercase")]
pub enum Effect {
    /// A one-line message for the footer. The host prefixes it with the
    /// plugin's id, so a plugin cannot impersonate Houston's own messages.
    Status { text: String },
}

/// Read `effects` tolerantly: an effect this host does not know is DROPPED,
/// not a reason to reject the whole reply.
///
/// This is the `Effect` half of forward compatibility. A plugin built against
/// a newer contract may request an effect this host never implemented; failing
/// the reply would blank the pane over a side effect, while dropping it is
/// exactly what "not implemented here" means. It is done in the deserializer
/// rather than with a catch-all variant so that hosts keep matching `Effect`
/// exhaustively: a new real effect must still be a compile error at every match.
fn effects_lenient<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Effect>, D::Error> {
    let raw: Vec<serde_json::Value> = Deserialize::deserialize(d)?;
    Ok(raw.into_iter().filter_map(|v| serde_json::from_value(v).ok()).collect())
}

/// A widget's reply: what to draw, plus any effects. An optional title
/// overrides the pane title (e.g. a live counter).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Response {
    pub title: Option<String>,
    pub lines: Vec<Line>,
    #[serde(deserialize_with = "effects_lenient")]
    pub effects: Vec<Effect>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_and_response_roundtrip_json() {
        let call = Call::Event {
            event: Event::Key { ch: 'r' },
            req: RenderRequest { api: API_VERSION, width: 40, height: 10, focused: true, ..Default::default() },
        };
        let s = serde_json::to_string(&call).unwrap();
        assert!(s.contains("\"call\":\"event\""));
        assert!(s.contains("\"kind\":\"key\""));
        let back: Call = serde_json::from_str(&s).unwrap();
        matches!(back, Call::Event { .. });

        let resp = Response {
            title: Some("Quota (2)".into()),
            lines: vec![Line {
                spans: vec![Span { text: "5h ".into(), style: SpanStyle { fg: Some("cyan".into()), bold: true, dim: false } }],
            }],
            effects: vec![Effect::Status { text: "refreshed".into() }],
        };
        let s = serde_json::to_string(&resp).unwrap();
        let back: Response = serde_json::from_str(&s).unwrap();
        assert_eq!(back.title.as_deref(), Some("Quota (2)"));
        assert_eq!(back.lines[0].spans[0].text, "5h ");
        assert!(back.lines[0].spans[0].style.bold);
    }

    /// The wire format, frozen. A round-trip test passes even if a `rename`
    /// changes every field name, because both sides change together — while
    /// every plugin already compiled against the old names breaks. These are
    /// literal JSON strings on purpose: if one has to change, API_VERSION must.
    #[test]
    fn wire_format_is_pinned() {
        let req = RenderRequest {
            api: 1,
            width: 40,
            height: 10,
            focused: true,
            selection: Some(MissionInfo {
                key: "k".into(),
                id: "abc".into(),
                project: "p".into(),
                title: "t".into(),
                cwd: "C:/w".into(),
                git_branch: "main".into(),
                version: "2.1.0".into(),
                tags: vec!["x".into()],
            }),
            settings: serde_json::json!({"a": 1}),
        };
        let render = Call::Render { req: req.clone() };
        assert_eq!(
            serde_json::to_string(&render).unwrap(),
            r#"{"call":"render","req":{"api":1,"width":40,"height":10,"focused":true,"selection":{"key":"k","id":"abc","project":"p","title":"t","cwd":"C:/w","gitBranch":"main","version":"2.1.0","tags":["x"]},"settings":{"a":1}}}"#
        );
        let small = RenderRequest { api: 1, ..Default::default() };
        let ev = |event| serde_json::to_string(&Call::Event { event, req: small.clone() }).unwrap();
        let tail = r#","req":{"api":1,"width":0,"height":0,"focused":false,"selection":null,"settings":null}}"#;
        assert_eq!(ev(Event::Key { ch: 'r' }), format!(r#"{{"call":"event","event":{{"kind":"key","ch":"r"}}{tail}"#));
        assert_eq!(ev(Event::Click { row: 2, col: 3 }), format!(r#"{{"call":"event","event":{{"kind":"click","row":2,"col":3}}{tail}"#));
        assert_eq!(ev(Event::Scroll { up: true }), format!(r#"{{"call":"event","event":{{"kind":"scroll","up":true}}{tail}"#));

        // What a guest sends back, as a guest written by hand would write it.
        let reply = r#"{"title":"Quota","lines":[{"spans":[{"text":"5h ","fg":"cyan","bold":true},{"text":"27%","dim":true}]}],"effects":[{"effect":"status","text":"refreshed"}]}"#;
        let r: Response = serde_json::from_str(reply).unwrap();
        assert_eq!(r.title.as_deref(), Some("Quota"));
        assert_eq!(r.lines[0].spans[0].style.fg.as_deref(), Some("cyan"));
        assert!(r.lines[0].spans[0].style.bold && r.lines[0].spans[1].style.dim);
        assert!(matches!(&r.effects[..], [Effect::Status { text }] if text == "refreshed"));
        // And what the host-side types serialize to (built-in tooling and tests
        // write replies this way).
        let out = Response {
            title: Some("t".into()),
            lines: vec![Line {
                spans: vec![Span { text: "a".into(), style: SpanStyle { fg: Some("cyan".into()), bold: true, dim: false } }],
            }],
            effects: vec![Effect::Status { text: "s".into() }],
        };
        assert_eq!(
            serde_json::to_string(&out).unwrap(),
            r#"{"title":"t","lines":[{"spans":[{"text":"a","fg":"cyan","bold":true,"dim":false}]}],"effects":[{"effect":"status","text":"s"}]}"#
        );
        // Every field is optional on the way in: the smallest valid reply.
        let empty: Response = serde_json::from_str("{}").unwrap();
        assert!(empty.title.is_none() && empty.lines.is_empty() && empty.effects.is_empty());
    }

    /// A newer host may send an event an older plugin has never heard of; the
    /// plugin must still be able to read the call and render.
    #[test]
    fn an_unknown_event_kind_still_parses() {
        let call = r#"{"call":"event","event":{"kind":"paste","text":"hi"},"req":{"api":1}}"#;
        let c: Call = serde_json::from_str(call).expect("a new event kind must not break an old plugin");
        assert!(matches!(c, Call::Event { event: Event::Unknown, .. }));
    }

    /// A newer plugin may request an effect this host does not implement; the
    /// reply is still drawn and only that effect is dropped.
    #[test]
    fn an_unknown_effect_is_dropped_not_fatal() {
        let reply = r#"{"title":"t","effects":[{"effect":"notify","level":3},{"effect":"status","text":"ok"}]}"#;
        let r: Response = serde_json::from_str(reply).expect("an unknown effect must not blank the pane");
        assert_eq!(r.title.as_deref(), Some("t"));
        assert!(matches!(&r.effects[..], [Effect::Status { text }] if text == "ok"));
    }

    #[test]
    fn helpers_build_plain_content() {
        let l = Line::plain("hello");
        assert_eq!(l.spans.len(), 1);
        assert_eq!(l.spans[0].text, "hello");
        assert!(!l.spans[0].style.bold);
    }
}
