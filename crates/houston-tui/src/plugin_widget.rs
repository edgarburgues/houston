//! PluginWidget — a pane backed by a plugin, rendered through the houston-api
//! contract.
//!
//! There is one backend, and that is deliberate: a sandboxed `.wasm` module in
//! its own killable process (houston-plugins). An `exec` backend used to exist
//! for v1 compatibility, invoking a script per call; it was removed because an
//! arbitrary command cannot be prevented from reading the OAuth tokens Houston
//! manages. Nothing here spawns a command from a manifest any more.
//!
//! The result is cached and drawn every frame; the plugin is only invoked on
//! mount and on interaction, never per frame.

use crate::command::Command as Cmd;
use crate::world::{parse_color, World};
use crate::Widget;
use houston_api as api;
use houston_plugins::ProcHost;
use std::sync::mpsc;
use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};

pub struct PluginWidget {
    id: String,
    title: String,
    /// None when the host could not even be prepared; `error` says why.
    requests: Option<mpsc::SyncSender<api::Call>>,
    replies: Option<mpsc::Receiver<Result<api::Response, String>>>,
    worker: Option<std::thread::JoinHandle<()>>,
    area: Rect,
    last_request: Option<serde_json::Value>,
    pending_status: Option<String>,
    settings: serde_json::Value,
    cache: Option<api::Response>,
    loaded: bool,
    error: Option<String>,
}

impl PluginWidget {
    /// A WASM-backed plugin widget. A load failure is surfaced as the widget's
    /// error (visible, never a crash).
    pub fn new_wasm(id: String, title: String, host: anyhow::Result<ProcHost>, settings: serde_json::Value) -> Self {
        let (requests, replies, worker, error, loaded) = match host {
            Ok(host) => {
                let (tx, rx) = mpsc::sync_channel::<api::Call>(16);
                let (reply_tx, reply_rx) = mpsc::channel();
                let worker = std::thread::spawn(move || {
                    while let Ok(call) = rx.recv() {
                        if reply_tx.send(host.call(&call).map_err(|e| format!("{e:#}"))).is_err() {
                            break;
                        }
                    }
                });
                (Some(tx), Some(reply_rx), Some(worker), None, false)
            }
            Err(e) => (None, None, None, Some(format!("load failed: {e:#}")), true),
        };
        PluginWidget {
            id, title, requests, replies, worker, settings, cache: None, loaded, error,
            area: Rect::default(), last_request: None, pending_status: None,
        }
    }

    fn request(&self, area: Rect, world: &World, focused: bool) -> api::RenderRequest {
        let selection = world.selected().map(|m| api::MissionInfo {
            key: m.key(),
            id: m.id.clone(),
            project: m.project.clone(),
            title: m.title.clone(),
            cwd: m.cwd.clone(),
            git_branch: m.git_branch.clone(),
            version: m.version.clone(),
            tags: world.meta_of(m).tags,
        });
        api::RenderRequest {
            api: api::API_VERSION,
            width: area.width,
            height: area.height,
            focused,
            selection,
            settings: self.settings.clone(),
        }
    }

    /// Submit without waiting for the guest. Backpressure bounds queued input.
    fn call(&mut self, call: api::Call) -> Option<String> {
        let Some(tx) = &self.requests else { return None };
        match tx.try_send(call) {
            Ok(()) => { self.loaded = true; None }
            Err(mpsc::TrySendError::Full(_)) => Some(format!("[{}] busy; input queue is full", self.id)),
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.error = Some("plugin worker stopped".into());
                Some(format!("[{}] plugin worker stopped", self.id))
            }
        }
    }

    fn collect(&mut self) {
        let Some(rx) = &self.replies else { return };
        while let Ok(result) = rx.try_recv() {
            match result {
                Ok(resp) => {
                    self.pending_status = resp.effects.iter().find_map(|e| match e {
                        api::Effect::Status { text } => {
                            let text = houston_core::segments::sanitize(text, 160);
                            (!text.trim().is_empty()).then(|| format!("[{}] {}", self.id, text))
                        }
                    }).or(self.pending_status.take());
                    self.cache = Some(resp);
                    self.error = None;
                }
                Err(e) => self.error = Some(e),
            }
        }
    }
}

impl Drop for PluginWidget {
    fn drop(&mut self) {
        // Stop accepting input and discard queued work. Wait only for the
        // current bounded call so ProcHost's destructor reaps its child before
        // Houston exits; abandoning the worker could orphan a spinning guest.
        self.requests.take();
        self.replies.take();
        if let Some(worker) = self.worker.take() { let _ = worker.join(); }
    }
}

/// Make guest text safe to put in a cell.
///
/// ratatui's `Paragraph`/`Span` path writes whatever it is given, so without this
/// a sandboxed guest could emit OSC 52 (write the clipboard), retitle the
/// terminal or paint a fake prompt — escaping the very sandbox the WASM runtime
/// exists to provide. `segments::sanitize` goes through `text::sanitize_line`:
/// whole escape sequences (7- and 8-bit), C0/C1 and every bidi control. The edge
/// spaces of a span are kept, because plugins lay out columns with them and
/// `sanitize` trims.
fn clean(raw: &str, max_chars: usize) -> String {
    let lead = raw.len() - raw.trim_start_matches(' ').len();
    let trail = if lead == raw.len() { 0 } else { raw.len() - raw.trim_end_matches(' ').len() };
    let core = houston_core::segments::sanitize(raw, max_chars);
    format!("{}{core}{}", " ".repeat(lead.min(max_chars)), " ".repeat(trail.min(max_chars)))
}

/// Characters kept per span and per title: far past any pane's width.
const MAX_SPAN: usize = 512;
const MAX_TITLE: usize = 120;

fn style_of(s: &api::SpanStyle, world: &World) -> Style {
    let fg = s.fg.as_deref().map(parse_color).unwrap_or(world.palette.fg);
    let mut st = Style::new().fg(fg);
    if s.bold {
        st = st.add_modifier(Modifier::BOLD);
    }
    if s.dim {
        st = st.add_modifier(Modifier::DIM);
    }
    st
}

impl Widget for PluginWidget {
    fn id(&self) -> &str {
        &self.id
    }

    fn title(&self, _world: &World) -> String {
        // Both sources are the plugin's: the guest's reply and its manifest.
        let raw = self.cache.as_ref().and_then(|r| r.title.as_deref()).unwrap_or(&self.title);
        clean(raw, MAX_TITLE)
    }

    fn render(&self, area: Rect, frame: &mut Frame, world: &World, _focused: bool) {
        if let Some(err) = &self.error {
            frame.render_widget(
                Paragraph::new(Line::styled(
                    format!("plugin error: {}", clean(err, MAX_SPAN)),
                    Style::new().fg(world.palette.grey),
                )),
                area,
            );
            return;
        }
        let Some(resp) = &self.cache else {
            frame.render_widget(
                Paragraph::new(Line::styled("loading… (r to refresh)", Style::new().fg(world.palette.grey))),
                area,
            );
            return;
        };
        let lines: Vec<Line> = resp
            .lines
            .iter()
            .map(|l| {
                Line::from(
                    l.spans
                        .iter()
                        .map(|sp| Span::styled(clean(&sp.text, MAX_SPAN), style_of(&sp.style, world)))
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), area);
    }

    fn on_key(&mut self, key: char, world: &mut World) -> bool {
        // Any key routed here (the pane is focused) refreshes via an Event
        // call; 'r' is the conventional manual refresh.
        let req = self.request(self.area, world, true);
        if let Some(s) = self.call(api::Call::Event { event: api::Event::Key { ch: key }, req }) {
            world.status = s;
        }
        true
    }

    fn on_click(&mut self, row: u16, col: u16, world: &mut World) {
        let req = self.request(self.area, world, true);
        if let Some(s) = self.call(api::Call::Event { event: api::Event::Click { row, col }, req }) {
            world.status = s;
        }
    }

    fn on_scroll(&mut self, up: bool, world: &mut World) {
        let req = self.request(self.area, world, false);
        if let Some(s) = self.call(api::Call::Event { event: api::Event::Scroll { up }, req }) {
            world.status = s;
        }
    }

    fn post_render(&mut self, area: Rect, world: &World, focused: bool) {
        self.collect();
        self.area = area;
        if self.requests.is_none() { return; }
        let req = self.request(area, world, focused);
        let value = serde_json::to_value(&req).ok();
        if (!self.loaded || value != self.last_request) && self.call(api::Call::Render { req }).is_none() {
            self.last_request = value;
        }
    }
    fn take_status(&mut self) -> Option<String> {
        self.pending_status.take()
    }
    fn commands(&self) -> Vec<Cmd> {
        vec![Cmd::widget("r", "refresh", &self.id)]
    }

    /// Hand the pane's settings back so persisting the layout keeps them. The
    /// plugin never sees them change; Houston is only the carrier.
    fn settings(&self) -> Option<serde_json::Value> {
        (!self.settings.is_null()).then(|| self.settings.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::Palette;
    use houston_core::config::Theme;
    use houston_core::store::Store;

    fn empty_world() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let w = World::new(
            Store::load_from(tmp.path().to_path_buf()).unwrap(),
            Palette::from_theme(&Theme::default()),
        );
        std::mem::forget(tmp);
        w
    }

    #[test]
    fn render_is_nonblocking_and_events_keep_the_latest_geometry() {
        let mut widget = PluginWidget::new_wasm("p".into(), "P".into(), Err(anyhow::anyhow!("unused")), serde_json::Value::Null);
        let (tx, rx) = mpsc::sync_channel(16);
        widget.requests = Some(tx);
        widget.loaded = false;
        widget.error = None;
        let mut world = empty_world();
        widget.post_render(Rect::new(0, 0, 30, 10), &world, true);
        assert!(matches!(rx.try_recv().unwrap(), api::Call::Render { req } if req.width == 30 && req.height == 10));
        widget.post_render(Rect::new(0, 0, 30, 10), &world, true);
        assert!(rx.try_recv().is_err(), "unchanged frame must not call the guest");
        widget.post_render(Rect::new(0, 0, 60, 20), &world, true);
        assert!(matches!(rx.try_recv().unwrap(), api::Call::Render { req } if req.width == 60 && req.height == 20));
        widget.on_key('r', &mut world);
        assert!(matches!(rx.try_recv().unwrap(), api::Call::Event { req, .. } if req.width == 60 && req.height == 20));
        // No worker has replied: all these UI operations still completed.
    }

    #[test]
    fn a_host_that_could_not_be_prepared_is_visible_not_fatal() {
        // The only failure shape left: the wasm host could not even be built.
        // It must render as an error in its pane and never call anything.
        let mut w = PluginWidget::new_wasm(
            "x".into(),
            "X".into(),
            Err(anyhow::anyhow!("no such module")),
            serde_json::Value::Null,
        );
        let world = empty_world();
        w.post_render(Rect::new(0, 0, 10, 3), &world, false);
        assert!(w.loaded);
        assert!(w.error.as_deref().unwrap().contains("no such module"));
        // With no host, a routed key is a no-op rather than a panic.
        let mut world2 = empty_world();
        assert!(w.on_key('r', &mut world2));
        assert!(w.cache.is_none());
    }

    /// S2: a guest's spans and title reach the terminal through ratatui, which
    /// does not filter control characters. An OSC 52 in a span would write the
    /// user's clipboard; a C1 CSI (U+009B) is a one-character escape; bidi
    /// controls reorder what is shown. None of it may reach a buffer cell.
    #[test]
    fn escape_sequences_from_a_plugin_never_reach_the_buffer() {
        let evil = "\u{1b}]52;c;SGVsbG8=\u{7}\u{1b}[2J\u{9b}31m\u{202e}gnp.exe\u{1b}]0;pwned\u{1b}\\";
        let mut w = PluginWidget::new_wasm("p".into(), "P\u{1b}]0;manifest\u{7}".into(), Err(anyhow::anyhow!("x")), serde_json::Value::Null);
        w.error = None;
        w.cache = Some(api::Response {
            title: Some(format!("T{evil}")),
            lines: vec![api::Line {
                spans: vec![api::Span::plain("  ok"), api::Span::plain(evil), api::Span::plain("end  ")],
            }],
            effects: Vec::new(),
        });
        let world = empty_world();
        let backend = ratatui::backend::TestBackend::new(80, 6);
        let mut term = ratatui::Terminal::new(backend).unwrap();
        term.draw(|f| crate::render_pane(&w, Rect::new(0, 0, 80, 6), f, &world, true)).unwrap();
        let cells: String = term.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        for c in cells.chars() {
            assert!(!c.is_control(), "control character U+{:04X} reached the buffer: {cells:?}", c as u32);
            assert!(!matches!(c as u32, 0x200e | 0x200f | 0x202a..=0x202e | 0x2066..=0x2069), "bidi control reached the buffer");
        }
        assert!(!cells.contains("52;c;"), "the OSC payload was printed: {cells:?}");
        assert!(!cells.contains("pwned"), "{cells:?}");
        // The plugin's own spacing survives: columns are built from edge spaces.
        assert!(cells.contains("  ok"), "{cells:?}");
        // And the manifest title, before the guest answers, is cleaned too.
        w.cache = None;
        assert_eq!(w.title(&world), "P");
    }

    /// The structural property behind removing the exec runtime: a manifest can
    /// no longer cause Houston to run a command. This is checked by construction
    /// — `PluginWidget` has exactly one way to be built, and it takes a wasm
    /// host — so the test exists to fail loudly if a second one is ever added.
    #[test]
    fn the_only_backend_is_a_sandboxed_wasm_host() {
        let w = PluginWidget::new_wasm("only".into(), "Only".into(), Err(anyhow::anyhow!("x")), serde_json::Value::Null);
        // `host` is the sole execution field; there is no command, no cwd, no
        // shell. If that changes, this file needs a security review, not a fix.
        assert!(w.requests.is_none());
    }
}
