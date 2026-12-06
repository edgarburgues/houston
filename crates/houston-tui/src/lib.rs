//! houston-tui — the layout engine for Houston 2.0.
//!
//! The screen is a TREE of containers. A `Node` is a `Split` (a direction +
//! sized children) or a `Pane` (a single `Widget`). The engine owns the chrome
//! — borders, titles, focus — and hands each widget its inner area. The tree
//! is built from `houston_core::config` (data), rendered in the theme palette,
//! and persisted back when the user resizes: everything is config.
//!
//! Input: keyboard (tab focus, per-widget keys) AND mouse — click focuses and
//! forwards to the widget, the wheel scrolls the HOVERED pane, and DRAGGING a
//! border between two panes resizes them (persisted to config on release).

#![allow(clippy::doc_lazy_continuation)]
pub mod basics;
pub mod build;
pub mod command;
pub mod options;
pub mod plugin_widget;
pub mod probe;
pub mod settings_view;
pub mod shell;
pub mod widgets;
pub mod world;

pub use plugin_widget::PluginWidget;

use houston_core::config::Config;
use ratatui::{
    crossterm::event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
        KeyModifiers, MouseButton, MouseEventKind,
    },
    crossterm::execute,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Padding, Paragraph},
    Frame,
};
use std::io::stdout;
use std::sync::mpsc;
use std::time::Duration;
use world::{Palette, World};

/// Minimum cells a pane keeps when resized (border + a little content).
const MIN_PANE: u16 = 4;

/// A widget fills the inner area of a pane. Built-ins and plugin widgets alike
/// implement this. View state (scroll) lives in the widget; shared data and
/// the palette live in the World.
pub trait Widget {
    /// Stable id for config serialization (matches the layout's `widget`).
    fn id(&self) -> &str;
    fn title(&self, world: &World) -> String;
    fn render(&self, area: Rect, frame: &mut Frame, world: &World, focused: bool);
    fn on_key(&mut self, key: char, world: &mut World) -> bool;
    fn on_click(&mut self, row: u16, col: u16, world: &mut World);
    fn on_scroll(&mut self, up: bool, world: &mut World);
    fn post_render(&mut self, _area: Rect, _world: &World, _focused: bool) {}
    /// Collect a background widget's message on the UI thread.
    fn take_status(&mut self) -> Option<String> { None }
    /// The commands this widget advertises to the `?` overlay and the `:`
    /// palette while it is focused. Default: none.
    fn commands(&self) -> Vec<crate::command::Command> {
        Vec::new()
    }

    /// Receive this pane's `settings` block from the layout. Most widgets need
    /// nothing and ignore it.
    fn configure(&mut self, _settings: &serde_json::Value) {}

    /// `Enter` while this pane is focused. Return `true` to claim it.
    ///
    /// `on_key` only carries characters, so without this a pane could advertise
    /// `↵` and never receive it — the app's global `Enter` would resume a chat
    /// instead, which is exactly what the Settings tab did until this existed.
    /// Panes that have nothing to do with Enter say nothing and the resume keeps
    /// its one keystroke.
    fn on_enter(&mut self, _world: &mut World) -> bool {
        false
    }

    /// True while this widget is taking typed input.
    ///
    /// `on_key` only ever receives printable characters, so a pane that edits text
    /// needs the app to route the three keys that are not characters. Saying so
    /// here is also what stops `Enter` resuming a chat while somebody is typing a
    /// value into a pane.
    fn editing(&self) -> bool {
        false
    }
    /// `Enter` while `editing()`.
    fn on_edit_commit(&mut self, _world: &mut World) {}
    /// `Esc` while `editing()` — leave the edit, not the pane.
    fn on_edit_cancel(&mut self) {}
    /// `Backspace` while `editing()`.
    fn on_edit_backspace(&mut self) {}

    /// Hand those settings back for persistence. **A configurable widget MUST
    /// implement this**: `build::to_layout` rebuilds the layout from the live
    /// tree on every save — including the save a border drag triggers — so a
    /// widget that stays silent here gets its configuration erased the first
    /// time the user resizes anything.
    fn settings(&self) -> Option<serde_json::Value> {
        None
    }
}

/// A split child's size. Own type (mirrors config::SizeSpec) so the live tree
/// can be mutated by resize and serialized back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Size {
    Fixed(u16),
    Percent(u16),
    Fill(u16),
}

impl Size {
    fn to_constraint(self) -> Constraint {
        match self {
            Size::Fixed(n) => Constraint::Length(n),
            Size::Percent(n) => Constraint::Percentage(n),
            Size::Fill(n) => Constraint::Fill(n),
        }
    }
}

/// A container tree node.
pub enum Node {
    /// `show_from[i]` is child `i`'s `showFrom` from the config: the split
    /// length (along `dir`) below which that child is hidden. Same length as
    /// `children`.
    Split { dir: Direction, children: Vec<(Size, Node)>, show_from: Vec<Option<u16>> },
    Pane(Box<dyn Widget>),
}

/// Which children of a split are shown in `area`: a child with a `showFrom`
/// longer than the split is hidden. The one rule every geometry walk shares, so
/// render, hit-testing, borders and `fits` cannot disagree about a hidden pane.
fn shown_children(dir: Direction, n: usize, show_from: &[Option<u16>], area: Rect) -> Vec<bool> {
    let extent = match dir {
        Direction::Horizontal => area.width,
        Direction::Vertical => area.height,
    };
    (0..n).map(|i| show_from.get(i).copied().flatten().is_none_or(|min| extent >= min)).collect()
}

/// A split's child areas, with hidden children given no space (their siblings
/// share it, exactly as if the child were not in the layout).
fn split_areas(dir: Direction, children: &[(Size, Node)], show_from: &[Option<u16>], area: Rect) -> (Vec<Rect>, Vec<bool>) {
    let shown = shown_children(dir, children.len(), show_from, area);
    let cons: Vec<Constraint> = children
        .iter()
        .zip(&shown)
        .map(|((s, _), on)| if *on { s.to_constraint() } else { Constraint::Length(0) })
        .collect();
    let areas = Layout::new(dir, cons).split(area);
    let rects = areas.iter().zip(&shown).map(|(a, on)| if *on { *a } else { Rect::default() }).collect();
    (rects, shown)
}

fn collect_rects(node: &Node, area: Rect, out: &mut Vec<Rect>) {
    match node {
        Node::Pane(_) => out.push(area),
        Node::Split { dir, children, show_from } => {
            let (areas, _) = split_areas(*dir, children, show_from, area);
            for ((_, child), a) in children.iter().zip(areas) {
                collect_rects(child, a, out);
            }
        }
    }
}

/// Per pane, in DFS (= focus) order: whether it is shown at all in `area`. A
/// hidden pane is not "too small" — it is absent on purpose — so `fits` skips
/// it and focus moves past it.
fn collect_shown(node: &Node, area: Rect, on: bool, out: &mut Vec<bool>) {
    match node {
        Node::Pane(_) => out.push(on),
        Node::Split { dir, children, show_from } => {
            let (areas, shown) = split_areas(*dir, children, show_from, area);
            for (((_, child), a), s) in children.iter().zip(areas).zip(shown) {
                collect_shown(child, a, on && s, out);
            }
        }
    }
}

fn widgets_mut<'a>(node: &'a mut Node, out: &mut Vec<&'a mut Box<dyn Widget>>) {
    match node {
        Node::Pane(w) => out.push(w),
        Node::Split { children, .. } => {
            for (_, child) in children {
                widgets_mut(child, out);
            }
        }
    }
}

fn pane_count(node: &Node) -> usize {
    match node {
        Node::Pane(_) => 1,
        Node::Split { children, .. } => children.iter().map(|(_, n)| pane_count(n)).sum(),
    }
}

/// Each pane's advertised commands, in DFS (= focus) order.
fn collect_widget_cmds(node: &Node, out: &mut Vec<Vec<command::Command>>) {
    match node {
        Node::Pane(w) => out.push(w.commands()),
        Node::Split { children, .. } => {
            for (_, c) in children {
                collect_widget_cmds(c, out);
            }
        }
    }
}

/// Widget ids in DFS (= focus) order.
fn widget_ids(node: &Node, out: &mut Vec<String>) {
    match node {
        Node::Pane(w) => out.push(w.id().to_string()),
        Node::Split { children, .. } => {
            for (_, c) in children {
                widget_ids(c, out);
            }
        }
    }
}

/// Header (1) above, footer (1) below — the one geometry the renderer and the
/// hit-testing share.
fn body_area(area: Rect) -> Rect {
    Rect::new(area.x, area.y.saturating_add(1.min(area.height)), area.width, area.height.saturating_sub(2))
}

/// Keep saved splits when every pane has usable content. Otherwise show a
/// contextual pair (side by side or stacked), then just the focused pane.
fn minimum_pane(id: &str) -> (u16, u16) {
    match id {
        "filters" => (18, 6),
        "basics:quota" => (20, 5),
        "basics:git" => (24, 3),
        "settings" => (40, 10),
        _ => (32, 10),
    }
}

/// Whether every pane of `root`, laid out in `body`, gets at least its
/// `minimum_pane`. The one rule `compact` and the border drag share: a drag that
/// broke it would collapse the screen into the compact view, which has no
/// borders to drag back — and the broken sizes would already be saved.
fn fits(root: &Node, body: Rect) -> bool {
    let mut ids = Vec::new();
    widget_ids(root, &mut ids);
    let mut rects = Vec::new();
    collect_rects(root, body, &mut rects);
    let mut shown = Vec::new();
    collect_shown(root, body, true, &mut shown);
    rects.iter().zip(ids).zip(shown).all(|((r, id), on)| {
        let (w, h) = minimum_pane(&id);
        !on || (r.width >= w && r.height >= h)
    })
}

fn compact(app: &App, full: Rect) -> bool {
    app.maximized || !fits(&app.root, body_area(full))
}

fn view_rects(app: &App, full: Rect) -> Vec<Rect> {
    let body = body_area(full);
    let mut rects = Vec::new();
    collect_rects(&app.root, body, &mut rects);
    if !compact(app, full) { return rects; }
    rects.fill(Rect::default());
    let mut ids = Vec::new();
    widget_ids(&app.root, &mut ids);
    let Some(focused_id) = ids.get(app.focused) else { return rects };
    rects[app.focused] = body;
    if app.maximized { return rects; }
    let preferred = if focused_id == "missions" { "preview" } else { "missions" };
    let partner = ids.iter().position(|id| id == preferred)
        .or_else(|| (0..ids.len()).find(|i| *i != app.focused));
    if let Some(partner) = partner.filter(|i| *i != app.focused) {
        let (fw, fh) = minimum_pane(focused_id);
        let (pw, ph) = minimum_pane(&ids[partner]);
        let direction = if body.width / 2 >= fw.max(pw) && body.height >= fh.max(ph) {
            Some(Direction::Horizontal)
        } else if body.height / 2 >= fh.max(ph) && body.width >= fw.max(pw) {
            Some(Direction::Vertical)
        } else { None };
        if let Some(direction) = direction {
            let areas = Layout::new(direction, [Constraint::Percentage(50), Constraint::Percentage(50)]).split(body);
            let mut pair = [app.focused, partner];
            pair.sort_unstable();
            rects[pair[0]] = areas[0];
            rects[pair[1]] = areas[1];
        }
    }
    rects
}

fn pane_at(rects: &[Rect], x: u16, y: u16) -> Option<usize> {
    rects.iter().position(|r| r.contains(ratatui::layout::Position::new(x, y)))
}

fn inner(r: Rect) -> Rect {
    Block::bordered().padding(Padding::horizontal(1)).inner(r)
}

// --- resize: split boundaries ------------------------------------------------

/// A draggable boundary between children `idx` and `idx+1` of the split at
/// `path`, with the current rendered cell lengths of the two neighbors.
struct Boundary {
    path: Vec<usize>,
    idx: usize,
    dir: Direction,
    coord: u16,
    cross_lo: u16,
    cross_hi: u16,
    len_a: u16,
    len_b: u16,
}

fn collect_boundaries(node: &Node, area: Rect, path: &mut Vec<usize>, out: &mut Vec<Boundary>) {
    if let Node::Split { dir, children, show_from } = node {
        let (areas, shown) = split_areas(*dir, children, show_from, area);
        for i in 0..children.len().saturating_sub(1) {
            // A divider against a hidden child would drag a pane nobody can see
            // (and `apply_drag` moves cells between `idx` and `idx + 1` only).
            if !(shown[i] && shown[i + 1]) {
                continue;
            }
            let a = areas[i];
            let (coord, lo, hi, len_a, len_b) = match dir {
                Direction::Horizontal => {
                    (a.x + a.width, area.y, area.y + area.height, areas[i].width, areas[i + 1].width)
                }
                Direction::Vertical => {
                    (a.y + a.height, area.x, area.x + area.width, areas[i].height, areas[i + 1].height)
                }
            };
            out.push(Boundary { path: path.clone(), idx: i, dir: *dir, coord, cross_lo: lo, cross_hi: hi, len_a, len_b });
        }
        for (i, (_, child)) in children.iter().enumerate() {
            if !shown[i] {
                continue; // nothing inside a hidden child is on screen to grab
            }
            path.push(i);
            collect_boundaries(child, areas[i], path, out);
            path.pop();
        }
    }
}

/// The boundary a click at (x, y) lands on (within 1 cell of the divider).
fn boundary_at(bs: &[Boundary], x: u16, y: u16) -> Option<usize> {
    bs.iter().position(|b| {
        let (main, cross) = match b.dir {
            Direction::Horizontal => (x, y),
            Direction::Vertical => (y, x),
        };
        main.abs_diff(b.coord) <= 1 && cross >= b.cross_lo && cross < b.cross_hi
    })
}

/// Walk a stored path to the split it names. Every step is CHECKED: the path in
/// an in-flight `Drag` was captured against an earlier tree, and a panic here
/// would abort the process with the terminal still in raw mode — a mangled
/// shell is a much worse outcome than a resize that quietly does nothing.
fn split_children_mut<'a>(root: &'a mut Node, path: &[usize]) -> Option<&'a mut Vec<(Size, Node)>> {
    let mut node = root;
    for &i in path {
        match node {
            Node::Split { children, .. } => node = &mut children.get_mut(i)?.1,
            Node::Pane(_) => return None,
        }
    }
    match node {
        Node::Split { children, .. } => Some(children),
        Node::Pane(_) => None,
    }
}

/// Active drag: which boundary, and the neighbor sizes when the drag began.
struct Drag {
    path: Vec<usize>,
    idx: usize,
    dir: Direction,
    start: u16,
    base_a: u16,
    base_b: u16,
    /// The body area the drag happens in, so `apply_drag` can check each
    /// candidate against the same minimums `compact` uses.
    body: Rect,
}

/// The application: a layout tree, focus, the shared World, and the config it
/// persists to.
pub struct App {
    pub root: Node,
    pub focused: usize,
    pub panes: usize,
    pub world: World,
    pub cfg: Config,
    /// Where `persist` writes. `config_path()` in a real run; a test points it at
    /// its own file so two tests never save over each other.
    config_path: std::path::PathBuf,
    /// What reads the chat list (see `Scanner`).
    scanner: Scanner,
    /// The layout and theme as they were on disk when last read or written —
    /// what `save_merged` compares both sides against.
    base_layout: serde_json::Value,
    base_theme: serde_json::Value,
    drag: Option<Drag>,
    dirty: bool,
    maximized: bool,
    // Native discovery shell (core, plugin-independent).
    help: bool,
    help_scroll: u16,
    pal: bool,
    pal_input: String,
    pal_sel: usize,
    // Tabs: top-level views. The ACTIVE tab's state lives in the fields above
    // (root/focused/panes); `tabs` holds every tab, and the active slot is
    // synced from the live fields only on switch/persist.
    tabs: Vec<TabState>,
    active: usize,
    /// Last left-click (time, pane, absolute row), for double-click detection.
    last_click: Option<(std::time::Instant, usize, u16)>,
    /// An action to perform after the current event, outside the draw cycle.
    pending: Option<Action>,
    /// Set when `Enter` lands on a mission that is already open elsewhere: the
    /// resume is held until the user says how to proceed.
    conflict: Option<Conflict>,
    /// The `o` launch-options overlay, when open.
    opts: Option<options::Options>,
    /// The terminal area of the last frame. Focus keys need it: a pane with a
    /// `showFrom` the screen is too narrow for is absent, and Tab must not land
    /// on something the user cannot see. Empty until the first frame.
    last_full: Rect,
    /// The palette was opened by a right click: it is that pane's context menu
    /// and lists only what can be done there (`context_commands`).
    pal_context: bool,
    /// A mouse action asked to quit (`quit` picked from the palette or the help
    /// by clicking). Keys return their quit through the key handler; the mouse
    /// handler returns the action to run, so it says "quit" here instead.
    quit: bool,
}

/// A resume that would attach to a session another claude is already running.
///
/// This is the one place a prompt sits in front of `Enter`, which is otherwise a
/// one-keystroke resume on purpose. It earns the exception because the
/// alternative is two processes appending to one transcript — and the fix
/// (`--fork-session`) is a different command, not a retry.
struct Conflict {
    id: String,
    cwd: String,
    path: String,
    prefs: houston_core::model::Launch,
    /// What we knew about the running session, and how old that reading is.
    live: houston_core::agents::Live,
    age_secs: u64,
}

/// An interaction the event loop must perform outside the draw cycle (it needs
/// to suspend the terminal).
enum Action {
    /// Resume a Claude session — account auto-balanced (v1 behavior), opened
    /// with the mission's stored launch preferences. The prefs travel with the
    /// action because the store lives here, not in `launch`: core builds the
    /// command, the UI decides what the mission wants.
    Resume { id: String, cwd: String, path: String, prefs: houston_core::model::Launch },
    /// Launch a NEW Claude session forced onto a specific account.
    Launch { id: String, config_dir: Option<std::path::PathBuf> },
}

/// The keys a pane taking typed input needs and `on_key(char)` cannot deliver.
enum EditKey {
    Commit,
    Cancel,
    Backspace,
}

/// How close two clicks must be (same pane + row) to count as a double-click.
const DOUBLE_CLICK: std::time::Duration = std::time::Duration::from_millis(400);

/// Houston's own tab. Named here so the header, the key and the tab all agree.
const SETTINGS_TAB: &str = "Settings";

/// Dispatch key of the palette-only `reset layout` command. Not a key anyone can
/// press, so it can never collide with a widget's.
const RESET_LAYOUT: &str = "reset-layout";

/// One tab's stored state (name + its container tree). The active tab's slot
/// is stale while its live copy sits in `App.root`/`focused`/`panes`.
struct TabState {
    name: String,
    root: Node,
    focused: usize,
    panes: usize,
    /// Houston's own tab, not one from the config. It exists in every install,
    /// renders on the right of the bar, and — critically — is NOT written back to
    /// `config-v2.json` on save: persisting it would invent a tab the user never
    /// asked for and, with the default single-tab config, would flip `persist`
    /// into its multi-tab branch and rewrite the file's shape.
    synthetic: bool,
}

impl TabState {
    /// A cheap inert stand-in left in a slot while its real state is live.
    fn placeholder(name: String) -> Self {
        TabState {
            name,
            root: Node::Pane(Box::new(widgets::MissingWidget::default())),
            focused: 0,
            panes: 0,
            synthetic: false,
        }
    }
}

impl App {
    pub fn from_config(cfg: Config, store: houston_core::store::Store) -> Self {
        Self::from_config_with_plugins(cfg, store, &houston_core::plugin::discover())
    }

    pub fn from_config_with_plugins(
        cfg: Config,
        store: houston_core::store::Store,
        plugins: &[houston_core::plugin::Plugin],
    ) -> Self {
        let palette = Palette::from_theme(&cfg.theme);
        // Build every tab's tree; each starts focused on its Missions pane.
        let mut tabs: Vec<TabState> = cfg
            .resolved_tabs()
            .into_iter()
            .map(|(name, layout)| {
                let root = build::build_tree(&layout, plugins);
                let panes = pane_count(&root);
                let mut ids = Vec::new();
                widget_ids(&root, &mut ids);
                let focused = ids.iter().position(|i| i == "missions").unwrap_or(0);
                TabState { name, root, focused, panes, synthetic: false }
            })
            .collect();
        // Houston's own Settings tab, appended after the configured ones and
        // reached with `0`. Core, not a plugin, and never persisted.
        tabs.push(TabState {
            name: SETTINGS_TAB.into(),
            root: Node::Pane(Box::<settings_view::SettingsWidget>::default()),
            focused: 0,
            panes: 1,
            synthetic: true,
        });
        // Make tab 0 the live/active tab, leaving a placeholder in its slot.
        let active = 0;
        let name0 = tabs[active].name.clone();
        let live = std::mem::replace(&mut tabs[active], TabState::placeholder(name0));
        let mut world = World::new(store, palette);
        world.theme_preset = world::theme_preset(&cfg.theme);
        // The account list is cheap (a local registry read) and the accounts
        // view + resume balancing both need it available up front.
        world.accounts = houston_core::accounts::load().unwrap_or_default();
        let (base_layout, base_theme) = (layout_shape(&cfg), theme_shape(&cfg));
        App {
            root: live.root,
            focused: live.focused,
            panes: live.panes,
            world,
            cfg,
            config_path: houston_core::config::config_path(),
            scanner: houston_core::scan::scan_all,
            base_layout,
            base_theme,
            drag: None,
            dirty: false,
            maximized: false,
            help: false,
            help_scroll: 0,
            pal: false,
            pal_input: String::new(),
            pal_sel: 0,
            tabs,
            active,
            last_click: None,
            pending: None,
            conflict: None,
            opts: None,
            last_full: Rect::default(),
            pal_context: false,
            quit: false,
        }
    }

    /// What a right click on the focused pane offers: its main action first
    /// (open the chat, launch the account), the widget's own commands minus
    /// plain navigation (a context menu that says "move up" is noise), then
    /// maximize/restore. Every entry runs through `run_command`, exactly as if
    /// it were picked from the palette.
    pub(crate) fn context_commands(&self) -> Vec<command::Command> {
        let id = self.focused_widget_id().unwrap_or_default();
        let globals = command::global_commands();
        let global = |key: &str| globals.iter().find(|c| c.keys.first().is_some_and(|k| k == key)).cloned();
        let mut out = Vec::new();
        match id.as_str() {
            "missions" => {
                out.extend(global("enter"));
                out.extend(global("o"));
            }
            "basics:accounts" => {
                out.push(command::Command::core(&["enter"], "↵", "launch this account", "Chat", false));
            }
            _ => {}
        }
        let mut per_pane = Vec::new();
        collect_widget_cmds(&self.root, &mut per_pane);
        if let Some(cmds) = per_pane.into_iter().nth(self.focused) {
            out.extend(cmds.into_iter().filter(|c| c.category != "Navigate"));
        }
        out.push(command::Command::core(
            &["f10"],
            "F10",
            if self.maximized { "restore the panel layout" } else { "maximize this panel" },
            "Navigate",
            false,
        ));
        out
    }

    /// Queue a resume of the selected mission — the account is auto-balanced at
    /// launch time (v1 behavior), so this never blocks the UI.
    fn begin_resume(&mut self) {
        let Some(m) = self.world.selected() else { return };
        let meta = self.world.meta_of(m);
        let cwd = if meta.cwd_override.is_empty() { m.cwd.clone() } else { meta.cwd_override.clone() };
        // Already open somewhere? Ask, instead of quietly starting a second
        // claude on the same transcript.
        if let Some(l) = self.world.live_of(&m.id) {
            self.conflict = Some(Conflict {
                id: m.id.clone(),
                cwd,
                path: m.path.clone(),
                prefs: meta.launch.clone(),
                live: l.clone(),
                age_secs: self.world.live_age_secs().unwrap_or(0),
            });
            return;
        }
        self.pending =
            Some(Action::Resume { id: m.id.clone(), cwd, path: m.path.clone(), prefs: meta.launch.clone() });
    }

    /// Open the launch-options overlay on the selected mission.
    fn begin_options(&mut self) {
        let Some(m) = self.world.selected() else { return };
        let meta = self.world.meta_of(m);
        self.opts =
            Some(options::Options::new(m.key(), m.id.clone(), m.title.clone(), meta.launch.clone()));
    }

    /// Persist the overlay's preferences. Called after every change rather than
    /// on close: pinning and tagging already work that way, and it means `esc`
    /// has exactly one meaning instead of being half a cancel.
    fn save_options(&mut self) {
        let Some(o) = self.opts.as_ref() else { return };
        let (key, prefs) = (o.key.clone(), o.prefs.clone());
        if let Err(e) = self.world.store.set_launch(&key, prefs) {
            self.world.status = format!("could not save launch options: {e}");
        }
    }

    /// What the conflict prompt should say: (session name, pid, status, age in
    /// seconds). `None` when no prompt is open. Exposed as plain data so the
    /// renderer never reaches into `Conflict` itself.
    pub fn conflict_view(&self) -> Option<(String, i64, String, u64)> {
        let c = self.conflict.as_ref()?;
        Some((c.live.name.clone(), c.live.pid, c.live.status.clone(), c.age_secs))
    }

    /// Resolve the conflict prompt: fork into a copy, attach anyway, or cancel.
    fn resolve_conflict(&mut self, fork: bool) {
        let Some(c) = self.conflict.take() else { return };
        let mut prefs = c.prefs;
        if fork {
            prefs.fork = true;
        }
        self.pending = Some(Action::Resume { id: c.id, cwd: c.cwd, path: c.path, prefs });
    }

    /// Queue a fresh launch on the account selected in the Accounts view —
    /// this is how you force an account for a chat (v1's Accounts tab).
    fn begin_launch(&mut self) {
        let Some(a) = self.world.selected_account() else { return };
        self.pending = Some(Action::Launch { id: a.id.clone(), config_dir: a.resolve_config_dir() });
    }

    /// Apply a config change a widget asked for.
    ///
    /// Typed variants only (see `ConfigRequest`), so there is no way to produce a
    /// config that fails to parse and therefore nothing to validate. The theme is
    /// applied LIVE by recomputing the palette; a layout or tab change would need
    /// the whole tree rebuilt, which would discard every pane's state, so if such a
    /// request is ever added it must say "next start" in the UI rather than pretend.
    fn apply_config_request(&mut self, req: world::ConfigRequest) {
        match req {
            world::ConfigRequest::ThemePreset(name) => {
                self.cfg.theme = match name {
                    "blue" => houston_core::config::Theme::blue(),
                    _ => houston_core::config::Theme::default(),
                };
                self.world.palette = world::Palette::from_theme(&self.cfg.theme);
                self.world.theme_preset = world::theme_preset(&self.cfg.theme);
                self.dirty = true;
                self.persist();
                self.world.status = format!("Houston colour: {name}");
            }
        }
    }

    /// Whether the focused pane is currently taking typed input.
    fn focused_is_editing(&mut self) -> bool {
        let i = self.focused;
        let mut ws = Vec::new();
        widgets_mut(&mut self.root, &mut ws);
        ws.get(i).map(|w| w.editing()).unwrap_or(false)
    }

    /// Give the focused pane the chance to claim `Enter`. `true` = it did.
    ///
    /// Same field destructuring as `edit_key`, and for the same reason: the widget
    /// is in `root` and needs `&mut World`, which are disjoint fields.
    fn offer_enter(&mut self) -> bool {
        let App { root, world, focused, .. } = self;
        let mut ws = Vec::new();
        widgets_mut(root, &mut ws);
        ws.into_iter().nth(*focused).map(|w| w.on_enter(world)).unwrap_or(false)
    }

    /// Hand the focused widget one of the keys `route_key` cannot carry (Enter,
    /// Esc, Backspace are not characters).
    ///
    /// Destructures `App` rather than calling a helper method: the widget lives in
    /// `root` and needs `&mut World`, and those are two disjoint fields — a method
    /// returning the widget would borrow all of `self` and make the second borrow
    /// impossible.
    fn edit_key(&mut self, which: EditKey) {
        let App { root, world, focused, .. } = self;
        let mut ws = Vec::new();
        widgets_mut(root, &mut ws);
        let Some(w) = ws.into_iter().nth(*focused) else { return };
        match which {
            EditKey::Commit => w.on_edit_commit(world),
            EditKey::Cancel => w.on_edit_cancel(),
            EditKey::Backspace => w.on_edit_backspace(),
        }
    }

    /// The id of the currently focused pane's widget.
    fn focused_widget_id(&self) -> Option<String> {
        let mut ids = Vec::new();
        widget_ids(&self.root, &mut ids);
        ids.into_iter().nth(self.focused)
    }

    /// Swap the live tab out to its slot and a target tab in. No-op for the
    /// current tab or an out-of-range index.
    fn switch_tab(&mut self, i: usize) {
        if i == self.active || i >= self.tabs.len() {
            return;
        }
        let cur_name = self.tabs[self.active].name.clone();
        // The flag travels with the slot: stashing the live tree back must not
        // turn the Settings tab into a configured one (persist would then write
        // it) nor the reverse.
        let cur_synthetic = self.tabs[self.active].synthetic;
        let placeholder = Node::Pane(Box::new(widgets::MissingWidget::default()));
        self.tabs[self.active] = TabState {
            name: cur_name,
            root: std::mem::replace(&mut self.root, placeholder),
            focused: self.focused,
            panes: self.panes,
            synthetic: cur_synthetic,
        };
        let name_i = self.tabs[i].name.clone();
        let synthetic_i = self.tabs[i].synthetic;
        let mut ph = TabState::placeholder(name_i);
        ph.synthetic = synthetic_i;
        let t = std::mem::replace(&mut self.tabs[i], ph);
        self.root = t.root;
        self.focused = t.focused;
        self.panes = t.panes;
        self.active = i;
        self.drag = None; // any in-flight resize belonged to the old tree
    }

    /// The configured tabs, in order — the ones `]`, `[` and the digits move
    /// between. Houston's own Settings tab is deliberately NOT among them: it is
    /// not a view of your chats, it is reached with `0`, and cycling into it would
    /// take a key away from whatever widget wanted `]` on a one-view layout.
    fn view_tabs(&self) -> Vec<usize> {
        self.tabs.iter().enumerate().filter(|(_, t)| !t.synthetic).map(|(i, _)| i).collect()
    }

    fn cycle_tab(&mut self, forward: bool) {
        let views = self.view_tabs();
        if views.len() < 2 {
            return;
        }
        // Where we are among the views; from Settings, cycling re-enters at the
        // first view rather than doing nothing.
        let here = views.iter().position(|&i| i == self.active);
        let next = match (here, forward) {
            (Some(pos), true) => (pos + 1) % views.len(),
            (Some(pos), false) => (pos + views.len() - 1) % views.len(),
            (None, _) => 0,
        };
        self.switch_tab(views[next]);
    }

    fn next_tab(&mut self) {
        self.cycle_tab(true);
    }
    fn prev_tab(&mut self) {
        self.cycle_tab(false);
    }

    /// The command registry for the current state: the always-present globals
    /// plus the focused widget's own commands. Feeds `?` and `:`.
    pub fn registry(&self) -> Vec<command::Command> {
        let mut reg = command::global_commands();
        reg.push(command::Command::core(&["f10"], "F10",
            if self.maximized { "restore panel layout" } else { "maximize focused panel" }, "Navigate", true));
        // Counted in VIEWS: the Settings tab is always there, so counting tabs
        // announced keys that do nothing on a one-view layout.
        if self.view_tabs().len() > 1 {
            reg.push(command::Command::core(&["]"], "]", "next tab", "Navigate", false));
            reg.push(command::Command::core(&["["], "[", "previous tab", "Navigate", false));
        }
        if self.tabs.iter().any(|t| t.name.eq_ignore_ascii_case("accounts")) {
            reg.push(command::Command::core(&["A"], "A", "accounts view", "Navigate", false));
        }
        // Palette-only: no key, because it throws a layout away. It is the way
        // back from sizes that leave the screen stuck in the compact view.
        reg.push(command::Command::core(&[RESET_LAYOUT], ":", "reset layout", "System", false));
        let mut per_pane = Vec::new();
        collect_widget_cmds(&self.root, &mut per_pane);
        if let Some(cmds) = per_pane.into_iter().nth(self.focused) {
            reg.extend(cmds);
        }
        reg
    }

    /// The layout a tab starts from. Named tabs that Houston ships (the basics
    /// preset's Missions/Focus/Accounts) get their own; anything else gets the
    /// minimal three columns. "Missions" is in both presets, so it takes the
    /// basics arrangement only when the tab already carries basics widgets —
    /// otherwise a minimal install would grow quota and git panes on reset.
    fn default_layout_for(name: &str, root: &Node) -> houston_core::config::LayoutNode {
        let mut ids = Vec::new();
        widget_ids(root, &mut ids);
        let has_basics = ids.iter().any(|id| id.starts_with("basics:"));
        let basics = Config::basics();
        match basics.tabs.into_iter().find(|t| t.name.eq_ignore_ascii_case(name)) {
            Some(t) if !t.name.eq_ignore_ascii_case("missions") || has_basics => t.layout,
            _ => houston_core::config::default_layout(),
        }
    }

    /// `reset layout` from the palette: put the active tab back to its default
    /// layout and save it. This is the way out of a layout that is broken on
    /// disk — sizes too small for the widgets put the screen in the compact view
    /// for good, and there is no border to drag there.
    ///
    /// Pane settings go with the old tree; that is what "reset" means, and the
    /// status line says so.
    fn reset_layout(&mut self) {
        if self.tabs[self.active].synthetic {
            self.world.status = "the Settings tab has no layout to reset".into();
            return;
        }
        let layout = Self::default_layout_for(&self.tabs[self.active].name, &self.root);
        // Built-ins only: no default layout names a plugin widget.
        self.root = build::build_tree(&layout, &[]);
        self.panes = pane_count(&self.root);
        let mut ids = Vec::new();
        widget_ids(&self.root, &mut ids);
        self.focused = ids.iter().position(|i| i == "missions").unwrap_or(0);
        self.maximized = false;
        self.drag = None;
        self.last_click = None;
        self.dirty = true;
        self.persist();
        if self.world.status.is_empty() {
            self.world.status = format!("layout of {} reset to the default", self.tabs[self.active].name);
        }
    }

    fn toggle_maximized(&mut self) {
        self.maximized = !self.maximized;
        self.drag = None;
        self.last_click = None;
    }

    /// Which panes can take focus on the last frame's screen. `None` means
    /// "all of them": before the first frame, and in the compact view, where the
    /// focused pane is shown whatever its `showFrom` says.
    fn focusable(&self) -> Option<Vec<bool>> {
        if self.last_full.is_empty() || compact(self, self.last_full) {
            return None;
        }
        let mut shown = Vec::new();
        collect_shown(&self.root, body_area(self.last_full), true, &mut shown);
        Some(shown)
    }

    fn step_focus(&mut self, forward: bool) {
        if self.panes == 0 {
            return;
        }
        let shown = self.focusable();
        let mut i = self.focused;
        for _ in 0..self.panes {
            i = if forward { (i + 1) % self.panes } else { (i + self.panes - 1) % self.panes };
            if shown.as_ref().is_none_or(|s| s.get(i).copied().unwrap_or(true)) {
                self.focused = i;
                return;
            }
        }
    }
    fn focus_next(&mut self) {
        self.step_focus(true);
    }
    fn focus_prev(&mut self) {
        self.step_focus(false);
    }

    /// Record the screen a frame is about to be drawn on, and move focus off a
    /// pane that the new size hides (the terminal shrank below its `showFrom`).
    /// Missions is where focus goes back to: it is where every tab starts.
    fn fit_to(&mut self, full: Rect) {
        self.last_full = full;
        let Some(shown) = self.focusable() else { return };
        if shown.get(self.focused).copied().unwrap_or(true) {
            return;
        }
        let mut ids = Vec::new();
        widget_ids(&self.root, &mut ids);
        self.focused = ids
            .iter()
            .position(|id| id == "missions")
            .filter(|i| shown[*i])
            .or_else(|| shown.iter().position(|s| *s))
            .unwrap_or(0);
    }

    /// Apply a drag to the tree: the boundary follows the cursor, moving cells
    /// between the two neighbors.
    ///
    /// The side that was the split's ONLY `fr` pane stays `fr`; the other
    /// becomes Fixed. Making both Fixed (as this used to) put the boundary in the
    /// same place but froze the layout at today's width: with no elastic pane
    /// left in the row, a wider terminal handed every extra column to the last
    /// pane — on an ultrawide, a 72-column mission list beside a 290-column
    /// preview. The lone-`fr` condition is what keeps the boundary exact: that
    /// pane gets precisely the leftover, which is what the other side gave up.
    fn apply_drag(&mut self, cursor: u16) {
        let Some(d) = &self.drag else { return };
        let total = d.base_a + d.base_b;
        let delta = cursor as i32 - d.start as i32;
        // The guard comes FIRST, and that order is the whole point: `Ord::clamp`
        // panics unless `min <= max`, so with `total < 2 * MIN_PANE` the clamp
        // below aborts the TUI before this branch could have skipped it. With
        // MIN_PANE = 4 that is a 9-row terminal, or any layout holding a
        // `Fixed(1..3)` pane.
        if total < 2 * MIN_PANE {
            return; // too small to split meaningfully: leave the sizes alone
        }
        let want = (d.base_a as i32 + delta).clamp(MIN_PANE as i32, total as i32 - MIN_PANE as i32);
        let (path, idx, base_a, body) = (d.path.clone(), d.idx, d.base_a as i32, d.body);
        let (original, fills) = match split_children_mut(&mut self.root, &path) {
            Some(children) if idx + 1 < children.len() => (
                (children[idx].0, children[idx + 1].0),
                children.iter().filter(|(s, _)| matches!(s, Size::Fill(_))).count(),
            ),
            _ => return,
        };
        // Which side keeps its `fr` (see the doc comment); `None` = both Fixed.
        let elastic = match original {
            (_, Size::Fill(_)) if fills == 1 => Some(1),
            (Size::Fill(_), _) if fills == 1 => Some(0),
            _ => None,
        };
        let sizes = |a: i32| -> (Size, Size) {
            let (fa, fb) = (Size::Fixed(a as u16), Size::Fixed((total as i32 - a) as u16));
            match elastic {
                Some(0) => (original.0, fb),
                Some(_) => (fa, original.1),
                None => (fa, fb),
            }
        };
        let set = |root: &mut Node, (a, b): (Size, Size)| {
            if let Some(children) = split_children_mut(root, &path) {
                children[idx].0 = a;
                children[idx + 1].0 = b;
            }
        };
        // MIN_PANE is only a floor. The real minimum is whatever keeps every pane
        // at its `minimum_pane`: below it `compact()` collapses the view and there
        // is no border left to drag back. So the boundary follows the cursor only
        // as far as the layout still fits — walking back from the cursor towards
        // where the drag started, the first size that fits wins. A layout is a
        // handful of panes and a terminal a few hundred cells, so trying each
        // candidate is cheap and, unlike a computed minimum, cannot disagree with
        // `compact` about Fixed or Percent siblings.
        let step = if want > base_a { -1 } else { 1 };
        let mut a = want;
        loop {
            set(&mut self.root, sizes(a));
            if fits(&self.root, body) {
                break;
            }
            if a == base_a {
                // Not even the starting point fits (the drag began on a layout
                // that was already too tight): change nothing.
                set(&mut self.root, original);
                return;
            }
            a += step;
        }
        if sizes(a) != original {
            self.dirty = true;
        }
    }

    /// Persist the layout(s) (structure + sizes) into the config file. One tab
    /// writes back `layout`; multiple tabs write the full `tabs` list. The
    /// active tab's live tree is used in place of its (stale) slot.
    fn persist(&mut self) {
        if !self.dirty {
            return;
        }
        // Only the CONFIGURED tabs are written back. The Settings tab is
        // Houston's own: saving it would invent a tab the user never wrote.
        //
        // The `active` check below is the load-bearing part, and getting it wrong
        // DESTROYED a real layout: `self.root` holds whichever tab is live, so
        // while Settings is open it holds the SETTINGS tree. An earlier version
        // wrote `to_layout(&self.root)` unconditionally in the single-view branch,
        // which replaced the user's whole layout with one `{"widget":"settings"}`
        // pane and cleared their tabs. The rule is: a configured tab's tree comes
        // from `self.root` only when that tab is the active one, and otherwise
        // from its stashed slot — in both branches.
        let active = self.active;
        let live = &self.root;
        let node_of = |idx: usize, t: &TabState| -> houston_core::config::LayoutNode {
            build::to_layout(if idx == active { live } else { &t.root })
        };
        let configured: Vec<(usize, &TabState)> =
            self.tabs.iter().enumerate().filter(|(_, t)| !t.synthetic).collect();
        if configured.len() == 1 && self.cfg.tabs.is_empty() {
            let (idx, t) = configured[0];
            self.cfg.layout = node_of(idx, t);
        } else if configured.len() == 1 {
            // ONE tab, but written as a `tabs` list — which is how a single view
            // gets a name. Folding it into `layout` (as this used to) dropped the
            // name: the next start called it "Missions" again.
            let (idx, t) = configured[0];
            self.cfg.tabs = vec![houston_core::config::TabConfig { name: t.name.clone(), layout: node_of(idx, t) }];
        } else {
            self.cfg.tabs = configured
                .iter()
                .map(|(idx, t)| houston_core::config::TabConfig {
                    name: t.name.clone(),
                    layout: node_of(*idx, t),
                })
                .collect();
        }
        self.save_merged();
    }

    /// Write `self.cfg` without clobbering what was edited on disk meanwhile.
    ///
    /// `config-v2.json` is also a hand-edited file — it is THE documented way to
    /// add a probe pane or a segment — and a second Houston can be running. This
    /// used to write the config as it was loaded at start, plus our changes, so a
    /// border drag silently threw away anything written to the file since. Now
    /// the file is re-read and only what THIS session changed is applied on top:
    /// the layout (structure, sizes, pane settings) and the theme, each compared
    /// against what was on disk when we last read or wrote it. Everything else —
    /// segments, and keys this version does not model — comes from the disk.
    ///
    /// When the same part changed on BOTH sides, the disk wins and the status line
    /// says so. Merging two layout trees would be guesswork, and a layout written
    /// by hand is the one the user can see in their editor.
    fn save_merged(&mut self) {
        let path = self.config_path.clone();
        // A config that could not be read at start is never overwritten — the
        // in-memory default standing in for it is not worth saving over it.
        if self.cfg.unreadable {
            if let Err(e) = self.cfg.save_to(&path) {
                self.world.status = format!("could not save layout: {e}");
            }
            return;
        }
        let disk = if path.exists() { Config::load_from(path.clone()) } else { self.cfg.clone() };
        if disk.unreadable {
            self.world.status = format!(
                "could not save layout: {} was changed outside Houston and no longer parses",
                path.display()
            );
            return;
        }
        let (ours_layout, ours_theme) = (layout_shape(&self.cfg), theme_shape(&self.cfg));
        let (disk_layout, disk_theme) = (layout_shape(&disk), theme_shape(&disk));
        let mut out = disk;
        let mut kept_theirs = Vec::new();
        // A part moves its baseline only when OUR version of it is written. A
        // part we left alone keeps the old one, so if the file changed it there
        // and we change it later, that later save still sees the hand edit
        // instead of overwriting it.
        let (mut new_base_layout, mut new_base_theme) = (None, None);
        if ours_layout != self.base_layout {
            if disk_layout == self.base_layout || disk_layout == ours_layout {
                out.layout = self.cfg.layout.clone();
                out.tabs = self.cfg.tabs.clone();
                new_base_layout = Some(ours_layout);
            } else {
                kept_theirs.push("layout");
            }
        }
        if ours_theme != self.base_theme {
            if disk_theme == self.base_theme || disk_theme == ours_theme {
                out.theme = self.cfg.theme.clone();
                new_base_theme = Some(ours_theme);
            } else {
                kept_theirs.push("theme");
            }
        }
        match out.save_to(&path) {
            Ok(()) => {
                self.dirty = false;
                if let Some(b) = new_base_layout {
                    self.base_layout = b;
                }
                if let Some(b) = new_base_theme {
                    self.base_theme = b;
                }
                if !kept_theirs.is_empty() {
                    self.world.status = format!(
                        "config-v2.json was edited outside Houston: kept its {}; restart to load it",
                        kept_theirs.join(" and ")
                    );
                }
            }
            Err(e) => self.world.status = format!("could not save layout: {e}"),
        }
    }
}

/// The parts of a config the TUI writes, as comparable values: the layout
/// (single `layout` + `tabs`) and the theme. `LayoutNode` has no `PartialEq`,
/// and comparing the serialized form is exactly "would the file differ".
fn layout_shape(c: &Config) -> serde_json::Value {
    serde_json::json!({ "layout": c.layout, "tabs": c.tabs })
}

fn theme_shape(c: &Config) -> serde_json::Value {
    serde_json::to_value(&c.theme).unwrap_or_default()
}

enum Bg {
    ScanDone(Vec<houston_core::model::Mission>),
    /// The scan panicked; the text says how.
    ScanFailed(String),
    LiveDone(Vec<houston_core::agents::Live>),
}

/// What reads the chat list. `scan::scan_all` in a real run; a test swaps in a
/// fake so it never walks the developer's real projects.
type Scanner = fn() -> Vec<houston_core::model::Mission>;

/// The text of a panic payload (`panic!` with a literal or a formatted string).
fn panic_text(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panicked".into())
}

/// Read the chat list off the render thread.
///
/// The panic is caught HERE, not left to the hook: a scan that died used to
/// drop its sender without a word, so the loop never heard back and the pane
/// said "scanning…" forever. Now a failure is a message like any other.
fn spawn_scan(tx: &mpsc::Sender<Bg>, scan: Scanner) {
    let tx = tx.clone();
    std::thread::spawn(move || {
        let msg = match std::panic::catch_unwind(scan) {
            Ok(missions) => Bg::ScanDone(missions),
            Err(p) => Bg::ScanFailed(panic_text(p.as_ref())),
        };
        let _ = tx.send(msg);
    });
}

/// Apply one background result to the app.
fn apply_bg(app: &mut App, msg: Bg) {
    match msg {
        Bg::ScanDone(missions) => {
            // Keep the selection on the same CHAT, not the same row: a rescan
            // usually adds the session that just ran at the top, and holding the
            // index would quietly move the cursor onto a different chat — the
            // one Enter would then resume.
            let selected = app.world.selected().map(|m| m.id.clone());
            app.world.missions = missions;
            app.world.scanning = false;
            app.world.scan_error = None;
            app.world.rebuild();
            if let Some(id) = selected {
                if let Some(pos) = app.world.visible.iter().position(|&i| app.world.missions[i].id == id) {
                    app.world.cursor = pos;
                }
            }
        }
        Bg::ScanFailed(why) => {
            // Whatever was listed before stays: an old list beats an empty one.
            app.world.scanning = false;
            app.world.scan_error = Some(houston_core::segments::sanitize(&why, 120));
            app.world.status = "could not read the chat list · R retries".into();
        }
        Bg::LiveDone(live) => {
            app.world.live = live;
            app.world.live_at = Some(std::time::Instant::now());
            app.world.live_loading = false;
        }
    }
}

/// Start whatever the UI asked for since the last pass: a rescan, a live query.
/// Key handlers cannot spawn work (they have no channel), so they raise a flag
/// and this acts on it — at most one of each in flight.
fn service_requests(app: &mut App, tx: &mpsc::Sender<Bg>) {
    if app.world.scan_wanted {
        app.world.scan_wanted = false;
        if !app.world.scanning {
            app.world.scanning = true;
            spawn_scan(tx, app.scanner);
        }
    }
    if app.world.live_wanted {
        app.world.live_wanted = false;
        if !app.world.live_loading {
            app.world.live_loading = true;
            spawn_live_query(tx);
        }
    }
}

/// `R`: ask for a rescan, and say whether one is already running.
fn request_rescan(app: &mut App) {
    app.world.scan_wanted = true;
    app.world.status = if app.world.scanning { "already scanning…".into() } else { "rescanning chats…".into() };
}

/// A session just ran (resume or launch) and the terminal is back: the chat it
/// created or extended is not in the list yet, so read the list again.
fn after_session(app: &mut App) {
    app.world.scan_wanted = true;
}

/// True while Houston owns the console (raw mode, alternate screen, mouse).
static TUI_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The last panic of a background thread while the TUI was up, for the event
/// loop to report.
static WORKER_PANIC: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// What the panic hook does, by who panicked and whether the TUI is up.
#[derive(Debug, PartialEq, Eq)]
enum OnPanic {
    /// The UI thread: the loop is gone, so give the console back FIRST and then
    /// let the default hook say what happened, readable in the normal screen.
    RestoreAndReport,
    /// A worker while the TUI is up: the loop is still painting, so neither
    /// tear the terminal down under it nor print into the alternate screen.
    /// The message is kept for the loop to show.
    Keep,
    /// A worker while the console is not ours (a session is running, or the
    /// TUI has exited): the default hook as usual.
    Report,
}

fn on_panic(ui_thread: bool, tui_active: bool) -> OnPanic {
    match (ui_thread, tui_active) {
        (true, _) => OnPanic::RestoreAndReport,
        (false, true) => OnPanic::Keep,
        (false, false) => OnPanic::Report,
    }
}

/// Install Houston's panic hook, ONCE per process.
///
/// It replaces what `ratatui::init()` did, which was wrong twice over: its hook
/// restored the terminal on a panic in ANY thread — a scan, a quota probe, a
/// plugin worker — while the loop carried on drawing into a console that was no
/// longer in raw mode; and every `ratatui::init()` (one per resume) stacked
/// another hook on top of the last.
fn install_panic_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let ui = std::thread::current().id();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let ui_thread = std::thread::current().id() == ui;
            match on_panic(ui_thread, TUI_ACTIVE.load(std::sync::atomic::Ordering::SeqCst)) {
                OnPanic::RestoreAndReport => {
                    TUI_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
                    restore_terminal();
                    previous(info);
                }
                OnPanic::Keep => {
                    if let Ok(mut slot) = WORKER_PANIC.lock() {
                        *slot = Some(info.to_string());
                    }
                }
                OnPanic::Report => previous(info),
            }
        }));
    });
}

/// Take the console: raw mode, alternate screen, mouse capture. What
/// `ratatui::init()` does minus its panic hook (see `install_panic_hook`).
fn init_terminal() -> std::io::Result<ratatui::DefaultTerminal> {
    ratatui::crossterm::terminal::enable_raw_mode()?;
    execute!(stdout(), ratatui::crossterm::terminal::EnterAlternateScreen, EnableMouseCapture)?;
    TUI_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
    ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(stdout()))
}

/// Give the console back.
fn leave_terminal() {
    TUI_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
    restore_terminal();
}

/// Ask claude which sessions are running, off the render thread.
///
/// Called at start, after a session returns (the one moment the answer is
/// guaranteed to have changed) and on demand — never on a timer: the query costs
/// ~1.2 s of node startup, so polling it at any UI cadence would burn a core to
/// keep a dot up to date.
fn spawn_live_query(tx: &mpsc::Sender<Bg>) {
    let tx = tx.clone();
    std::thread::spawn(move || {
        // `refresh` rather than `list`: it writes the snapshot, so the NEXT start
        // paints its markers instantly instead of waiting 1.2 s again.
        let live = houston_core::agents::refresh(houston_core::agents::DEFAULT_TIMEOUT);
        // A closed channel means the TUI is gone; dropping the answer is right.
        let _ = tx.send(Bg::LiveDone(live));
    });
}

/// Run the TUI: load config, build the tree, capture the mouse, scan off-
/// thread, loop, persist and restore.
/// Put the console back the way a shell expects it: cooked mode, no mouse
/// capture, no alternate screen.
///
/// Houston does this on the way out, but it cannot do it when it is **killed** —
/// on Windows a TerminateProcess runs no cleanup at all — and the state it leaves
/// behind is genuinely confusing rather than merely untidy: the shell keeps
/// receiving mouse movement as escape sequences, so moving the pointer types
/// garbage. So this runs on the way IN as well, and is exposed as
/// `houston reset-terminal` for a shell that is already in that state.
pub fn restore_terminal() {
    let _ = execute!(stdout(), DisableMouseCapture);
    // `ratatui::restore` leaves the alternate screen and disables raw mode. Both
    // are no-ops when they were never enabled.
    ratatui::restore();
}

pub fn run() -> anyhow::Result<()> {
    // A previous instance may have been killed mid-draw (an install that had to
    // replace a locked binary used to do exactly that). Start from a known
    // console state instead of inheriting a broken one.
    restore_terminal();
    let cfg = Config::load();
    let store = houston_core::store::Store::load()?;
    // Skipped program files would otherwise just vanish from the list.
    let unreadable = match store.unreadable.len() {
        0 => None,
        n => Some(format!("{n} program file(s) unreadable — `houston doctor` lists them")),
    };
    let plugins = houston_core::plugin::discover();
    // Heal the shared data links at startup (v1 did the same), before the scan
    // reads projects/ through them.
    let _ = houston_core::heal::heal(&houston_core::accounts::load().unwrap_or_default());
    let mut app = App::from_config_with_plugins(cfg, store, &plugins);
    if let Some(msg) = unreadable {
        app.world.status = msg;
    }

    // The markers appear on the FIRST frame, from the last snapshot, while the
    // real query runs behind them. Painting nothing for 1.2 s and then adding dots
    // reads as a glitch; painting a reading with an age is just true.
    let (cached, age) = houston_core::agents::read_cached();
    app.world.live = cached;
    app.world.live_at = age.map(|s| {
        std::time::Instant::now().checked_sub(std::time::Duration::from_secs(s as u64)).unwrap_or_else(std::time::Instant::now)
    });

    let (tx, rx) = mpsc::channel::<Bg>();
    // Scan and live query run in parallel: neither needs the other, and the live
    // one is the slower of the two.
    spawn_live_query(&tx);
    app.world.live_loading = true;
    spawn_scan(&tx, app.scanner);

    // A panic inside the draw loop would otherwise leave the terminal in raw mode
    // with mouse capture on, and the panic message itself unreadable — printed
    // into an alternate screen that is never left. See `install_panic_hook` for
    // why it is only the UI thread's panic that restores.
    install_panic_hook();
    let mut terminal = init_terminal()?;
    let res = event_loop(&mut terminal, &mut app, rx, tx);
    leave_terminal();
    app.persist();
    // A background failure kept off the alternate screen is still worth a line
    // once the console is ours again.
    if let Some(p) = WORKER_PANIC.lock().ok().and_then(|mut s| s.take()) {
        eprintln!("houston: a background task failed: {p}");
    }
    res
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    rx: mpsc::Receiver<Bg>,
    tx: mpsc::Sender<Bg>,
) -> anyhow::Result<()> {
    loop {
        while let Ok(msg) = rx.try_recv() {
            apply_bg(app, msg);
        }
        // A worker that panicked while we hold the console: say so on the status
        // line rather than leaving its pane silently stuck.
        if let Some(p) = WORKER_PANIC.lock().ok().and_then(|mut s| s.take()) {
            app.world.status = houston_core::segments::sanitize(&format!("a background task failed: {p}"), 200);
        }

        let full = terminal.size().map(|s| Rect::new(0, 0, s.width, s.height))?;
        app.fit_to(full);
        terminal.draw(|f| ui(f, app))?;

        let rects = view_rects(app, full);
        {
            let focused = app.focused;
            let mut ws = Vec::new();
            widgets_mut(&mut app.root, &mut ws);
            for (i, (w, r)) in ws.iter_mut().zip(rects.iter()).enumerate() {
                if r.width > 0 && r.height > 0 {
                    w.post_render(inner(*r), &app.world, i == focused);
                }
                if let Some(status) = w.take_status() {
                    app.world.status = status;
                }
            }
        }

        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        match event::read()? {
            Event::Key(k) if k.kind == KeyEventKind::Press => {
                if handle_key(app, k) {
                    return Ok(());
                }
            }
            // Overlays included: `handle_mouse` hands the mouse to whichever one
            // is up, exactly as `handle_key` does with the keyboard.
            Event::Mouse(m) => {
                if let Some(action) = handle_mouse(app, m, full, &rects) {
                    app.pending = Some(action);
                }
                if std::mem::take(&mut app.quit) {
                    return Ok(());
                }
            }
            Event::Resize(_, _) => {
                app.drag = None;
                app.last_click = None;
            }
            _ => {}
        }
        // Perform any queued action (resume) outside the draw cycle.
        if let Some(action) = app.pending.take() {
            run_action(terminal, app, action)?;
            // A session just started or ended, so the live snapshot is stale by
            // construction — this is the one refresh that is always worth it.
            app.world.live_loading = true;
            spawn_live_query(&tx);
            after_session(app);
        }
        // A pane asked for Houston's own config to change. Applied here because
        // `App` owns `cfg`, is the only writer of `config-v2.json`, and is the only
        // thing that can refresh what a changed config affects.
        if let Some(req) = app.world.config_request.take() {
            app.apply_config_request(req);
        }
        service_requests(app, &tx);
    }
}

/// Perform an out-of-loop action: tear the TUI down, run it, restore. Used for
/// resume (hand the terminal to `claude`, then take it back).
fn run_action(terminal: &mut ratatui::DefaultTerminal, app: &mut App, action: Action) -> anyhow::Result<()> {
    leave_terminal();
    // Repair drifted data links before handing the terminal to claude (v1
    // healed on every launch/resume path), so the session sees the shared store.
    let _ = houston_core::heal::heal(&houston_core::accounts::load().unwrap_or_default());
    let status = match action {
        Action::Resume { id, cwd, path, prefs } => {
            houston_core::launch::resume_command(&id, &cwd, &path, &prefs).status()
        }
        Action::Launch { id, config_dir } => {
            // Forcing an account from the Accounts view IS a session, so it is
            // journalled — unlike the same builder's use by `fleet` for MCP work.
            let cwd = std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            houston_core::launch::record_launch(&id, houston_core::usage::Pick::Forced, &cwd);
            houston_core::launch::launch_command(&id, config_dir.as_deref()).status()
        }
    };
    // Reclaim the terminal for the TUI. `init_terminal`, not `ratatui::init()`:
    // the latter stacked one more panic hook per resume.
    *terminal = init_terminal()?;
    let _ = terminal.clear();
    // On the status line, not stderr: printed before the alternate screen came
    // back, the message was wiped the instant the TUI redrew over it.
    if let Err(e) = status {
        app.world.status = format!("could not launch claude — is it on PATH? ({e})");
    }
    Ok(())
}

/// Control held as a MODIFIER — not as half of AltGr.
///
/// On Windows, AltGr arrives as Ctrl+Alt. Treating that as Ctrl meant every
/// AltGr character was dropped wherever ctrl-combos are ignored: on a Spanish
/// keyboard `\ @ # [ ] { } | ~ €` could not be typed into a Settings value or the
/// palette — and Windows paths need the backslash. Ctrl+Alt+key is therefore a
/// typed character, which is exactly what it produces on such a keyboard.
fn ctrl_held(k: &KeyEvent) -> bool {
    k.modifiers.contains(KeyModifiers::CONTROL) && !k.modifiers.contains(KeyModifiers::ALT)
}

/// One key press, routed by what is on screen. The single entry point the event
/// loop uses.
fn handle_key(app: &mut App, k: KeyEvent) -> bool {
    // Ctrl-C quits from ANYWHERE. It is the terminal's own escape hatch, and the
    // overlays used to swallow it: the palette and the conflict prompt ignored
    // it, the options editor typed a 'c'.
    if k.code == KeyCode::Char('c') && ctrl_held(&k) {
        return true;
    }
    // The conflict prompt is modal on purpose: it exists because the next
    // keystroke decides between two different commands.
    if app.conflict.is_some() {
        conflict_key(app, k)
    } else if app.opts.is_some() {
        options_key(app, k)
    } else if app.pal {
        palette_key(app, k)
    } else if app.help {
        help_key(app, k)
    } else {
        normal_key(app, k)
    }
}

/// `Enter` outside any overlay, in order of who has the strongest claim: a pane
/// that says Enter means something there, then the Accounts view's launch, and
/// only then the default — which stays a one-keystroke resume. Shared by the key
/// and by the palette's `enter` entry, which used to go straight to the resume
/// and so resumed a chat from the Settings tab.
fn press_enter(app: &mut App) {
    if !app.offer_enter() {
        if app.focused_widget_id().as_deref() == Some("basics:accounts") {
            app.begin_launch();
        } else {
            app.begin_resume();
        }
    }
}

/// Key handling in the normal state: globals (`?`, `:`, focus, quit) first,
/// then route the rest to the focused widget.
fn normal_key(app: &mut App, k: KeyEvent) -> bool {
    let ctrl = ctrl_held(&k);
    // The status line is transient: the next keystroke clears it, and whatever
    // this key does may set a fresh one.
    app.world.status.clear();

    // A pane taking typed input owns the keyboard, and this branch has to come
    // before every global rather than guarding three of them.
    //
    // What it replaces: only Enter/Esc/Backspace were guarded by
    // `focused_is_editing()`, so every CHARACTER global still fired mid-edit.
    // Typing a value containing `q` quit Houston and threw the edit away; `o`
    // opened the options overlay on top of it; `:` the palette, `L` a live
    // query, a digit or `[`/`]` a tab switch. The ↑/↓ remap was its own version
    // of the same bug — it delivered 'k'/'j' to the widget, i.e. typed those
    // letters into the value.
    if k.code == KeyCode::F(10) {
        app.toggle_maximized();
        return false;
    }
    if app.focused_is_editing() {
        match k.code {
            // The one global that survives: Ctrl-C is the terminal's own escape
            // hatch, and a user pressing it wants out, not a literal 'c'.
            KeyCode::Char('c') if ctrl => return true,
            KeyCode::Enter => app.edit_key(EditKey::Commit),
            KeyCode::Esc => app.edit_key(EditKey::Cancel),
            KeyCode::Backspace => app.edit_key(EditKey::Backspace),
            // No ctrl-combo types text either: Ctrl-P used to open the palette
            // and must not become a 'p' in the value.
            KeyCode::Char(_) if ctrl => {}
            KeyCode::Char(c) => route_key(app, c),
            // Everything else — arrows, Tab, other function keys — is dropped rather
            // than remapped. `on_key` carries only characters, so there is no
            // honest way to forward an arrow, and inventing one is what put
            // 'k'/'j' into people's values.
            _ => {}
        }
        return false;
    }

    match k.code {
        KeyCode::Char('c') if ctrl => return true,
        KeyCode::Char('q') => return true,
        KeyCode::Char('?') => {
            app.help = true;
            app.help_scroll = 0;
        }
        KeyCode::Char(':') => open_palette(app),
        KeyCode::Char('p') if ctrl => open_palette(app),
        KeyCode::Tab => app.focus_next(),
        KeyCode::BackTab => app.focus_prev(),
        KeyCode::Up => route_key(app, 'k'),
        KeyCode::Down => route_key(app, 'j'),
        // Enter, in order of who has the strongest claim: a pane taking typed
        // input (handled above, before any global), then a pane that says Enter
        // means something there, and only then the default — which stays a
        // one-keystroke resume. See `press_enter`.
        KeyCode::Enter => press_enter(app),
        // '0' opens Houston's own Settings tab. The digit shortcuts below skip 0
        // on purpose, so it was free for exactly this.
        KeyCode::Char('0') => {
            if let Some(i) = app.tabs.iter().position(|t| t.synthetic) {
                app.switch_tab(i);
            }
        }
        // 'o' opens the launch options for the selected chat. Deliberately NOT on
        // Enter's path: Enter stays one keystroke, and this is where the choices
        // live (the settled decision from the integration plan).
        KeyCode::Char('o') => app.begin_options(),
        // 'L' re-asks claude which sessions are live. Explicit rather than timed:
        // the query costs ~1.2s, so Houston refreshes it at start and after every
        // session, and this is the manual nudge in between.
        KeyCode::Char('L') => {
            app.world.live_wanted = true;
            app.world.status =
                if app.world.live_loading { "already checking…".into() } else { "checking live sessions…".into() };
        }
        // 'R' reads the chat list again. It also happens by itself after every
        // session; this is for chats started outside Houston.
        KeyCode::Char('R') => request_rescan(app),
        // 'A' jumps straight to the Accounts view (v1's shortcut).
        KeyCode::Char('A') => {
            if let Some(i) = app.tabs.iter().position(|t| t.name.eq_ignore_ascii_case("accounts")) {
                app.switch_tab(i);
            }
        }
        // Tab switching is global, but only when there's more than one tab —
        // otherwise digits and brackets pass through to the focused widget.
        // The guards count VIEWS, not tabs: with one configured view these keys
        // still fall through to the focused widget, exactly as before Settings
        // existed.
        KeyCode::Char(']') if app.view_tabs().len() > 1 => app.next_tab(),
        KeyCode::Char('[') if app.view_tabs().len() > 1 => app.prev_tab(),
        KeyCode::Char(d) if app.view_tabs().len() > 1 && d.is_ascii_digit() && d != '0' => {
            // The digit selects the nth VIEW, so it keeps meaning what the header
            // shows even if the tab order ever changes.
            if let Some(&i) = app.view_tabs().get(d as usize - '1' as usize) {
                app.switch_tab(i);
            }
        }
        KeyCode::Char(c) => route_key(app, c),
        _ => {}
    }
    false
}

/// Keys in the launch-options overlay. Two modes: navigating rows, and typing a
/// value. Nothing here can start a session — the overlay only decides HOW the
/// next resume runs, so a stray key must never launch one.
fn options_key(app: &mut App, k: KeyEvent) -> bool {
    // The overlay is mutated in a scope, then persisted: holding a borrow of
    // `app.opts` across `app.save_options()` would be a second mutable borrow of
    // the same App.
    let (mut changed, mut close) = (false, false);
    {
        let Some(o) = app.opts.as_mut() else { return false };
        if o.editing.is_some() {
            match k.code {
                KeyCode::Enter => {
                    let text = o.editing.take().unwrap_or_default();
                    let f = o.field();
                    o.set_text(f, &text);
                    changed = true;
                }
                KeyCode::Esc => o.editing = None,
                KeyCode::Backspace => {
                    if let Some(b) = o.editing.as_mut() {
                        b.pop();
                    }
                }
                // A real ctrl-combo is not text; AltGr (Ctrl+Alt) is — see `ctrl_held`.
                KeyCode::Char(c) if !ctrl_held(&k) => {
                    if let Some(b) = o.editing.as_mut() {
                        b.push(c);
                    }
                }
                _ => {}
            }
        } else {
            match k.code {
                KeyCode::Esc | KeyCode::Char('o') | KeyCode::Char('q') => close = true,
                KeyCode::Down | KeyCode::Char('j') => o.move_row(1),
                KeyCode::Up | KeyCode::Char('k') => o.move_row(-1),
                KeyCode::Enter | KeyCode::Char(' ') => {
                    o.primary();
                    changed = true;
                }
                KeyCode::Char('e') => o.begin_edit(),
                KeyCode::Char('d') | KeyCode::Backspace => {
                    o.clear_field();
                    changed = true;
                }
                // Clearing everything is one key because the alternative — nine
                // clears — is how a mission ends up with a stale flag nobody
                // meant to keep.
                KeyCode::Char('X') => {
                    o.prefs = houston_core::model::Launch::default();
                    changed = true;
                }
                _ => {}
            }
        }
    }
    if changed {
        app.save_options();
    }
    if close {
        app.opts = None;
    }
    false
}

/// Keys while the "already open" prompt is up. Deliberately tiny: two ways
/// forward and a way out, and nothing else does anything — a stray key here must
/// not fall through and resume something.
fn conflict_key(app: &mut App, k: KeyEvent) -> bool {
    match k.code {
        KeyCode::Char('f') => app.resolve_conflict(true),
        KeyCode::Enter => app.resolve_conflict(false),
        KeyCode::Esc | KeyCode::Char('q') => app.conflict = None,
        // Rechecking is useful right here: the reading may be stale, and the
        // answer changes which of the two choices is even needed.
        KeyCode::Char('L') => {
            app.world.live_wanted = true;
            app.conflict = None;
            app.world.status = "rechecking live sessions…".into();
        }
        _ => {}
    }
    false
}

fn open_palette(app: &mut App) {
    app.help = false;
    app.pal = true;
    app.pal_context = false;
    app.pal_input.clear();
    app.pal_sel = 0;
}

/// The palette as the focused pane's context menu (a right click).
fn open_context_menu(app: &mut App) {
    open_palette(app);
    app.pal_context = true;
}

/// The `?` overlay behaves which-key style: it stays open while you scroll it,
/// and any other key closes it and runs as if you'd pressed it underneath.
fn help_key(app: &mut App, k: KeyEvent) -> bool {
    let n = shell::help_line_count(app) as u16;
    match k.code {
        KeyCode::Esc | KeyCode::Char('?') => app.help = false,
        KeyCode::Up | KeyCode::Char('k') => app.help_scroll = app.help_scroll.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => app.help_scroll = (app.help_scroll + 1).min(n.saturating_sub(1)),
        KeyCode::PageUp => app.help_scroll = app.help_scroll.saturating_sub(8),
        KeyCode::PageDown => app.help_scroll = (app.help_scroll + 8).min(n.saturating_sub(1)),
        KeyCode::Tab => {
            app.help = false;
            app.focus_next();
        }
        KeyCode::Char(c) => {
            app.help = false;
            return normal_key(app, KeyEvent::new(KeyCode::Char(c), k.modifiers));
        }
        _ => {}
    }
    false
}

/// Palette input: type to filter, up/down (or ctrl-n/p) to move, enter runs.
fn palette_key(app: &mut App, k: KeyEvent) -> bool {
    let ctrl = ctrl_held(&k);
    let len = shell::palette_matches(app).len();
    let clamp = |s: usize| if len == 0 { 0 } else { s.min(len - 1) };
    match k.code {
        KeyCode::Esc => {
            app.pal = false;
            app.pal_context = false;
        }
        KeyCode::Enter => {
            let matches = shell::palette_matches(app);
            let picked = matches.get(clamp(app.pal_sel)).cloned();
            app.pal = false;
            app.pal_context = false;
            if let Some(cmd) = picked {
                return run_command(app, &cmd);
            }
        }
        KeyCode::Up => app.pal_sel = clamp(app.pal_sel.saturating_sub(1)),
        KeyCode::Down => app.pal_sel = clamp(app.pal_sel + 1),
        KeyCode::Backspace => {
            app.pal_input.pop();
            app.pal_sel = 0;
        }
        KeyCode::Char('p') if ctrl => app.pal_sel = clamp(app.pal_sel.saturating_sub(1)),
        KeyCode::Char('n') if ctrl => app.pal_sel = clamp(app.pal_sel + 1),
        KeyCode::Char(c) if !ctrl => {
            app.pal_input.push(c);
            app.pal_sel = 0;
        }
        _ => {}
    }
    false
}

/// Run a registry command chosen from the palette by replaying its primary
/// key binding through the normal dispatch.
fn run_command(app: &mut App, cmd: &command::Command) -> bool {
    let Some(key) = cmd.keys.first() else { return false };
    match key.as_str() {
        "q" => return true,
        "?" => {
            app.help = true;
            app.help_scroll = 0;
        }
        ":" | "ctrl+p" => open_palette(app),
        "enter" => press_enter(app),
        "f10" => app.toggle_maximized(),
        "tab" => app.focus_next(),
        "shift+tab" => app.focus_prev(),
        "]" => app.next_tab(),
        "[" => app.prev_tab(),
        "A" => {
            if let Some(i) = app.tabs.iter().position(|t| t.name.eq_ignore_ascii_case("accounts")) {
                app.switch_tab(i);
            }
        }
        "esc" => {}
        // Globals must be listed here explicitly: the fallback below routes a
        // single character to the FOCUSED WIDGET, so a global key picked from the
        // palette would otherwise reach a widget that ignores it and appear
        // broken.
        "o" => app.begin_options(),
        "L" => app.world.live_wanted = true,
        "R" => request_rescan(app),
        RESET_LAYOUT => app.reset_layout(),
        s => {
            let mut chars = s.chars();
            if let (Some(c), None) = (chars.next(), chars.next()) {
                route_key(app, c);
            }
        }
    }
    false
}

/// Which tab label sits under column `x` on the header row — mirrors the
/// layout in `render_header` exactly (brand, then " n name " per tab with a
/// one-cell separator).
fn header_tab_at(app: &App, x: u16, width: u16) -> Option<usize> {
    header_layout(app, width).1.into_iter().find(|c| x >= c.col && x < c.col + c.width).map(|c| c.tab)
}

/// A key, as a mouse gesture's stand-in. Overlays take the mouse by turning
/// each click or wheel step into the key that does the same thing and handing
/// it to that overlay's key handler: the mouse can never do something the
/// keyboard cannot, and no overlay grows a second set of rules.
fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn mouse_at(m: &ratatui::crossterm::event::MouseEvent) -> ratatui::layout::Position {
    ratatui::layout::Position::new(m.column, m.row)
}

/// The palette (and the right-click menu, which is the palette): click an
/// entry to run it, wheel to move the selection, click outside to close.
fn palette_mouse(app: &mut App, m: &ratatui::crossterm::event::MouseEvent, body: Rect) {
    match m.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            let matches = shell::palette_matches(app).len();
            let g = shell::palette_geo(app, body, matches);
            if !g.outer.contains(mouse_at(m)) {
                palette_key(app, key(KeyCode::Esc));
                return;
            }
            let first = g.inner.y + shell::PALETTE_FIRST_ROW;
            if g.inner.contains(mouse_at(m)) && m.row >= first && ((m.row - first) as usize) < g.shown {
                app.pal_sel = g.start + (m.row - first) as usize;
                if palette_key(app, key(KeyCode::Enter)) {
                    app.quit = true;
                }
            }
        }
        MouseEventKind::ScrollUp => {
            palette_key(app, key(KeyCode::Up));
        }
        MouseEventKind::ScrollDown => {
            palette_key(app, key(KeyCode::Down));
        }
        _ => {}
    }
}

/// The `?` overlay: click a line to run its command, wheel to scroll, click
/// outside to close.
fn help_mouse(app: &mut App, m: &ratatui::crossterm::event::MouseEvent, body: Rect) {
    match m.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            let (outer, inner) = shell::help_geo(app, body);
            if !outer.contains(mouse_at(m)) {
                app.help = false;
                return;
            }
            if inner.contains(mouse_at(m)) {
                let line = app.help_scroll as usize + (m.row - inner.y) as usize;
                if let Some(cmd) = shell::help_command_at(app, line) {
                    app.help = false;
                    if run_command(app, &cmd) {
                        app.quit = true;
                    }
                }
            }
        }
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            let code = if m.kind == MouseEventKind::ScrollUp { KeyCode::Up } else { KeyCode::Down };
            for _ in 0..3 {
                help_key(app, key(code));
            }
        }
        _ => {}
    }
}

/// The "already open" prompt: each choice is clickable, and a click outside is
/// Esc — the one choice that does nothing.
fn conflict_mouse(app: &mut App, m: &ratatui::crossterm::event::MouseEvent, body: Rect) {
    if m.kind != MouseEventKind::Down(MouseButton::Left) {
        return;
    }
    let (outer, targets) = shell::conflict_geo(app, body);
    if let Some((_, code)) = targets.iter().find(|(r, _)| r.contains(mouse_at(m))) {
        conflict_key(app, key(*code));
    } else if !outer.contains(mouse_at(m)) {
        conflict_key(app, key(KeyCode::Esc));
    }
}

/// The launch options: the first click on a field selects it, a click on the
/// selected one changes it (Enter), the wheel moves, a click outside closes —
/// everything is saved as it changes. While a value is being typed the mouse
/// leaves it alone: a stray click must not throw a half-typed value away.
fn options_mouse(app: &mut App, m: &ratatui::crossterm::event::MouseEvent, body: Rect) {
    let Some(o) = app.opts.as_ref() else { return };
    if o.editing.is_some() {
        return;
    }
    match m.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            let (outer, ..) = options::geo(body, o);
            if !outer.contains(mouse_at(m)) {
                options_key(app, key(KeyCode::Esc));
                return;
            }
            if let Some(i) = options::field_at(body, o, m.row) {
                if i == o.row {
                    options_key(app, key(KeyCode::Enter));
                } else if let Some(o) = app.opts.as_mut() {
                    o.row = i;
                }
            }
        }
        MouseEventKind::ScrollUp => {
            options_key(app, key(KeyCode::Up));
        }
        MouseEventKind::ScrollDown => {
            options_key(app, key(KeyCode::Down));
        }
        _ => {}
    }
}

fn handle_mouse(
    app: &mut App,
    m: ratatui::crossterm::event::MouseEvent,
    full: Rect,
    rects: &[Rect],
) -> Option<Action> {
    // An overlay owns the mouse while it is up, in the same order it owns the
    // keyboard (`handle_key`): nothing underneath reacts to a click through it.
    let body = body_area(full);
    if app.conflict.is_some() {
        conflict_mouse(app, &m, body);
        return None;
    }
    if app.opts.is_some() {
        options_mouse(app, &m, body);
        return None;
    }
    if app.pal {
        palette_mouse(app, &m, body);
        return None;
    }
    if app.help {
        help_mouse(app, &m, body);
        return None;
    }
    match m.kind {
        // Right click on a pane: select what is under the pointer, then open
        // that pane's actions — the context menu.
        MouseEventKind::Down(MouseButton::Right) => {
            if let Some(i) = pane_at(rects, m.column, m.row) {
                app.focused = i;
                let r = inner(rects[i]);
                if r.contains(mouse_at(&m)) {
                    let mut ws = Vec::new();
                    widgets_mut(&mut app.root, &mut ws);
                    ws[i].on_click(m.row - r.y, m.column - r.x, &mut app.world);
                }
                open_context_menu(app);
            }
        }
        MouseEventKind::Down(MouseButton::Left) => {
            // Click on the header row → switch tab.
            if m.row == full.y {
                if let Some(i) = header_tab_at(app, m.column, full.width) {
                    app.switch_tab(i);
                }
                return None;
            }
            // The footer: a hint runs its command; a status message is
            // dismissed by clicking it.
            if full.height > 1 && m.row == full.bottom() - 1 {
                if !app.world.status.is_empty() {
                    app.world.status.clear();
                } else if let Some(cmd) = footer_command_at(app, full, m.column) {
                    if run_command(app, &cmd) {
                        app.quit = true;
                    }
                }
                return None;
            }
            // A boundary under the cursor starts a resize; otherwise focus +
            // forward the click to the pane's widget.
            let mut bounds = Vec::new();
            if !compact(app, full) {
                collect_boundaries(&app.root, body_area(full), &mut Vec::new(), &mut bounds);
            }
            if let Some(bi) = boundary_at(&bounds, m.column, m.row) {
                let b = &bounds[bi];
                let start = if b.dir == Direction::Horizontal { m.column } else { m.row };
                app.drag = Some(Drag {
                    path: b.path.clone(),
                    idx: b.idx,
                    dir: b.dir,
                    start,
                    base_a: b.len_a,
                    base_b: b.len_b,
                    body: body_area(full),
                });
                return None;
            }
            if let Some(i) = pane_at(rects, m.column, m.row) {
                app.focused = i;
                let r = inner(rects[i]);
                if m.column >= r.x && m.row >= r.y && m.column < r.x + r.width && m.row < r.y + r.height {
                    let mut ws = Vec::new();
                    widgets_mut(&mut app.root, &mut ws);
                    let wid = ws[i].id().to_string();
                    ws[i].on_click(m.row - r.y, m.column - r.x, &mut app.world);
                    // Double-click resumes a mission / launches an account.
                    let now = std::time::Instant::now();
                    let dbl = app
                        .last_click
                        .map(|(t, pane, row)| pane == i && row == m.row && now.duration_since(t) <= DOUBLE_CLICK)
                        .unwrap_or(false);
                    app.last_click = Some((now, i, m.row));
                    if dbl && wid == "missions" {
                        app.last_click = None; // don't treat a 3rd click as another double
                        // Through `begin_resume`, never by rebuilding the action:
                        // that is the ONLY place that consults `live_of` and
                        // raises the "already open" prompt, and this path used to
                        // assemble an `Action::Resume` by hand — a second claude
                        // on one JSONL. The overlay routing at the top of this
                        // function does not help, because it only takes the mouse
                        // once a prompt is already up; the first double click is
                        // exactly the one that gets through.
                        //
                        // It queues into `app.pending` itself, so there is no
                        // action to return.
                        app.begin_resume();
                        return None;
                    }
                    if dbl && wid == "basics:accounts" {
                        if let Some(a) = app.world.selected_account() {
                            let (id, config_dir) = (a.id.clone(), a.resolve_config_dir());
                            app.last_click = None;
                            return Some(Action::Launch { id, config_dir });
                        }
                    }
                } else if m.row == rects[i].y {
                    // Double click on a pane's title bar: maximize it, or put
                    // the layout back — F10 for the mouse, the way a window's
                    // title bar works.
                    let now = std::time::Instant::now();
                    let dbl = app
                        .last_click
                        .is_some_and(|(t, pane, row)| pane == i && row == m.row && now.duration_since(t) <= DOUBLE_CLICK);
                    app.last_click = if dbl { None } else { Some((now, i, m.row)) };
                    if dbl {
                        app.toggle_maximized();
                    }
                }
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if let Some(d) = &app.drag {
                let cursor = if d.dir == Direction::Horizontal { m.column } else { m.row };
                app.apply_drag(cursor);
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            if app.drag.take().is_some() {
                app.persist();
            }
        }
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            if let Some(i) = pane_at(rects, m.column, m.row) {
                let up = m.kind == MouseEventKind::ScrollUp;
                let mut ws = Vec::new();
                widgets_mut(&mut app.root, &mut ws);
                ws[i].on_scroll(up, &mut app.world);
            }
        }
        _ => {}
    }
    None
}

fn route_key(app: &mut App, c: char) {
    let mut ws = Vec::new();
    widgets_mut(&mut app.root, &mut ws);
    if let Some(w) = ws.get_mut(app.focused) {
        let _ = w.on_key(c, &mut app.world);
    }
}

fn render_pane(w: &dyn Widget, area: Rect, frame: &mut Frame, world: &World, focused: bool) {
    if area.width == 0 || area.height == 0 { return; }
    let color = if focused { world.palette.border_focus } else { world.palette.border };
    let mut bs = Style::new().fg(color);
    if focused {
        bs = bs.add_modifier(Modifier::BOLD);
    }
    // One cell of horizontal breathing room so content never sits flush
    // against the border. inner() already accounts for the padding.
    let block = Block::bordered().title(w.title(world)).border_style(bs).padding(Padding::horizontal(1));
    let content = block.inner(area);
    frame.render_widget(block, area);
    w.render(content, frame, world, focused);
}

fn ui(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let p = &app.world.palette;
    let header = Rect::new(area.x, area.y, area.width, 1.min(area.height));
    let body = body_area(area);
    let footer = Rect::new(area.x, area.y + area.height.saturating_sub(1), area.width, 1.min(area.height));

    render_header(frame, header, app);

    let rects = view_rects(app, area);
    let mut i = 0;
    render_tree(&app.root, &rects, &mut i, frame, app);

    // The discovery shell draws on top of the container tree. The conflict
    // prompt outranks both: it is answering a question the user just asked.
    if app.conflict.is_some() {
        shell::render_conflict(frame, body, app);
    } else if let Some(o) = app.opts.as_ref() {
        options::render(frame, body, &app.world, o);
    } else if app.pal {
        shell::render_palette(frame, body, app);
    } else if app.help {
        shell::render_help(frame, body, app);
    }

    // A footer that never collapses: only hint-flagged commands, derived from
    // the registry. `?` and `:` carry the full discoverability. A transient
    // status (an export path, an error) takes the line while it's set.
    let style = if app.opts.is_none() && !app.world.status.is_empty() { p.accent } else { p.grey };
    let text: String = footer_items(app, area).into_iter().map(|(t, _)| t).collect();
    if area.height > 1 {
        frame.render_widget(
            Paragraph::new(Line::raw(houston_core::text::clip(&text, footer.width as usize))).style(Style::new().fg(style)),
            footer,
        );
    }
}

/// The footer line as pieces, each with the command a click on it runs
/// (`None` for separators and plain text). The renderer joins the texts; the
/// mouse walks the same pieces to find what is under the pointer.
fn footer_items(app: &App, area: Rect) -> Vec<(String, Option<command::Command>)> {
    let cmd = |keys: &[&str], label: &str, title: &str| Some(command::Command::core(keys, label, title, "", false));
    if let Some(o) = &app.opts {
        // The overlay takes the mouse itself (click a field); its hint is text.
        let t = if o.editing.is_some() { "Enter:save Esc:discard" } else { "j/k:field Enter:change e:edit Esc:close" };
        return vec![(t.into(), None)];
    }
    if !app.world.status.is_empty() {
        return vec![(app.world.status.clone(), None)];
    }
    let mut out = Vec::new();
    if compact(app, area) {
        out.push((format!("{}/{} ", app.focused + 1, app.panes), None));
        out.push(("Tab:panel".into(), cmd(&["tab"], "tab", "next pane")));
        out.push((" ".into(), None));
        let f10 = if app.maximized { "F10:restore" } else { "F10:max" };
        out.push((f10.into(), cmd(&["f10"], "F10", "maximize")));
        out.push((" ".into(), None));
        out.push(("?:help".into(), cmd(&["?"], "?", "help")));
        return out;
    }
    for (i, c) in app.registry().into_iter().filter(|c| c.hint).enumerate() {
        if i > 0 {
            out.push((" · ".into(), None));
        }
        out.push((format!("{} {}", c.label, c.title), Some(c)));
    }
    out
}

/// The footer piece under column `x`, if it runs something.
fn footer_command_at(app: &App, area: Rect, x: u16) -> Option<command::Command> {
    let mut col = area.x;
    for (text, cmd) in footer_items(app, area) {
        let w = houston_core::text::width(&text) as u16;
        if x >= col && x < col.saturating_add(w) {
            return cmd;
        }
        col = col.saturating_add(w);
    }
    None
}

/// The header: a single title for one tab, or a tab bar (active tab bold, the
/// rest dim) once there's more than one. The whole bar rides on the theme's
/// header colors so it stays legible in both the B&W core and blue basics.
/// A clickable tab chip in the header: where it sits and which tab it selects.
struct Chip {
    tab: usize,
    col: u16,
    width: u16,
}

/// The header, computed ONCE: the spans to draw and the boxes to click.
///
/// These used to be two functions doing the same arithmetic, with a comment
/// asking them to stay in step. Adding a right-aligned tab would have made it
/// three copies, and the failure mode is quiet and infuriating — a click lands on
/// the tab next to the one you aimed at.
fn header_layout(app: &App, width: u16) -> (Vec<Span<'static>>, Vec<Chip>) {
    let p = &app.world.palette;
    let total: usize = app.tabs.iter().map(|t| houston_core::text::width(&t.name) + 5).sum();
    if total + 24 > width as usize {
        let label = houston_core::text::clip(&format!("Houston · {}", app.tabs[app.active].name), width as usize);
        let cells = houston_core::text::width(&label) as u16;
        return (vec![Span::styled(label, Style::new().fg(p.accent).add_modifier(Modifier::BOLD))],
            vec![Chip { tab: app.active, col: 0, width: cells }]);
    }
    let brand = " Houston ";
    let mut spans: Vec<Span<'static>> =
        vec![Span::styled(brand.to_string(), Style::new().fg(p.accent).add_modifier(Modifier::BOLD))];
    let mut chips = Vec::new();
    let mut col = houston_core::text::width(brand) as u16;

    let chip_style = |active: bool| {
        if active {
            Style::new().fg(p.header_fg).bg(p.accent).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(p.grey)
        }
    };

    // Configured tabs on the left, numbered as they are keyed. The Settings tab is
    // synthetic and goes on the right.
    let configured: Vec<(usize, &TabState)> = app.tabs.iter().enumerate().filter(|(_, t)| !t.synthetic).collect();
    if configured.len() <= 1 {
        // One view: keep the quiet single-tab form rather than a strip of one.
        if let Some((_, t)) = configured.first() {
            let label = format!("· {} ", t.name);
            col += houston_core::text::width(&label) as u16;
            spans.push(Span::styled(label, Style::new().fg(p.grey)));
        }
    } else {
        for (drawn, (i, t)) in configured.iter().enumerate() {
            if drawn > 0 {
                spans.push(Span::styled("│".to_string(), Style::new().fg(p.dim)));
                col += 1;
            }
            let label = format!(" {} {} ", drawn + 1, t.name);
            let w = houston_core::text::width(&label) as u16;
            spans.push(Span::styled(label, chip_style(*i == app.active)));
            chips.push(Chip { tab: *i, col, width: w });
            col += w;
        }
    }

    // Right side, quiet: Houston's own Settings tab, then the mission count.
    // Settings sits apart from the view tabs because it is not a view of your
    // chats — numbering it among them would imply it is.
    let settings = app.tabs.iter().position(|t| t.synthetic);
    let settings_label = settings.map(|_| format!(" 0 {SETTINGS_TAB} ")).unwrap_or_default();
    let info = format!("{} missions ", app.world.visible.len());
    let right = (houston_core::text::width(&settings_label) + houston_core::text::width(&info)) as u16;
    if width > col + right {
        let gap = width - col - right;
        spans.push(Span::raw(" ".repeat(gap as usize)));
        col += gap;
        if let Some(i) = settings {
            let w = houston_core::text::width(&settings_label) as u16;
            spans.push(Span::styled(settings_label, chip_style(i == app.active)));
            chips.push(Chip { tab: i, col, width: w });
        }
        spans.push(Span::styled(info, Style::new().fg(p.grey)));
    }
    (spans, chips)
}

fn render_header(frame: &mut Frame, header: Rect, app: &App) {
    // Transparent top bar (no full-row background). Blue brand; only the ACTIVE
    // tab wears a filled block, inactive tabs are quiet grey text with dim
    // separators — v1's strip.
    let (spans, _) = header_layout(app, header.width);
    frame.render_widget(Paragraph::new(Line::from(spans)), header);
}

fn render_tree(node: &Node, rects: &[Rect], i: &mut usize, frame: &mut Frame, app: &App) {
    match node {
        Node::Pane(w) => {
            render_pane(w.as_ref(), rects[*i], frame, &app.world, *i == app.focused);
            *i += 1;
        }
        Node::Split { children, .. } => {
            for (_, child) in children {
                render_tree(child, rects, i, frame, app);
            }
        }
    }
}

// ------------------------------------------------------------ screenshots --
// A faithful, headless render of the real UI to HTML, for design review. Not
// used at runtime; kept out of the hot path but in-crate so it can drive the
// private ui()/overlay state exactly as the terminal would.

/// xterm-256 index → RGB. Base 0-15 use a Campbell-ish scheme (Windows
/// Terminal default), 16-231 the color cube, 232-255 the gray ramp.
fn ansi256_rgb(n: u8) -> (u8, u8, u8) {
    const BASE: [(u8, u8, u8); 16] = [
        (12, 12, 12),
        (197, 15, 31),
        (19, 161, 14),
        (193, 156, 0),
        (0, 55, 218),
        (136, 23, 152),
        (58, 150, 221),
        (204, 204, 204),
        (118, 118, 118),
        (231, 72, 86),
        (22, 198, 12),
        (249, 241, 165),
        (59, 120, 255),
        (180, 0, 158),
        (97, 214, 214),
        (242, 242, 242),
    ];
    match n {
        0..=15 => BASE[n as usize],
        16..=231 => {
            let n = n - 16;
            let step = |v: u8| if v == 0 { 0 } else { 55 + 40 * v };
            (step(n / 36), step((n / 6) % 6), step(n % 6))
        }
        _ => {
            let v = 8 + 10 * (n - 232);
            (v, v, v)
        }
    }
}

fn color_rgb(c: ratatui::style::Color) -> (u8, u8, u8) {
    use ratatui::style::Color::*;
    match c {
        Reset => (204, 204, 204),
        Black => (12, 12, 12),
        Red => (197, 15, 31),
        Green => (19, 161, 14),
        Yellow => (193, 156, 0),
        Blue => (0, 55, 218),
        Magenta => (136, 23, 152),
        Cyan => (58, 150, 221),
        Gray => (204, 204, 204),
        DarkGray => (118, 118, 118),
        LightRed => (231, 72, 86),
        LightGreen => (22, 198, 12),
        LightYellow => (249, 241, 165),
        LightBlue => (59, 120, 255),
        LightMagenta => (180, 0, 158),
        LightCyan => (97, 214, 214),
        White => (242, 242, 242),
        Indexed(n) => ansi256_rgb(n),
        Rgb(r, g, b) => (r, g, b),
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Render the current UI to an in-memory buffer at the given size.
pub fn render_snapshot(app: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut term = ratatui::Terminal::new(backend).expect("test terminal");
    app.fit_to(Rect::new(0, 0, width, height));
    term.draw(|f| ui(f, app)).expect("draw");
    term.backend().buffer().clone()
}

/// Turn a rendered buffer into an HTML `<pre>` grid with the exact resolved
/// colors — REVERSED swaps fg/bg, DIM darkens the fg — so the page shows what
/// the terminal paints, cell for cell.
type CellStyle = ((u8, u8, u8), (u8, u8, u8), bool); // (fg, bg, bold)

fn buffer_to_html(buf: &ratatui::buffer::Buffer) -> String {
    use ratatui::style::{Color, Modifier};
    let area = buf.area();
    let default_bg = (12, 12, 12);
    // The resolved visual style of one cell (what actually gets painted).
    let resolve = |cell: &ratatui::buffer::Cell| -> CellStyle {
        let mut fg = if cell.fg == Color::Reset { (204, 204, 204) } else { color_rgb(cell.fg) };
        let mut bg = if cell.bg == Color::Reset { default_bg } else { color_rgb(cell.bg) };
        let m = cell.modifier;
        if m.contains(Modifier::REVERSED) {
            std::mem::swap(&mut fg, &mut bg);
        }
        if m.contains(Modifier::DIM) {
            fg = ((fg.0 as f32 * 0.55) as u8, (fg.1 as f32 * 0.55) as u8, (fg.2 as f32 * 0.55) as u8);
        }
        (fg, bg, m.contains(Modifier::BOLD))
    };
    let mut out = String::from("<pre class=\"term\">");
    for y in 0..area.height {
        // Coalesce consecutive cells sharing a style into one span.
        let mut run = String::new();
        let mut cur: Option<CellStyle> = None;
        let flush = |out: &mut String, run: &mut String, st: &Option<CellStyle>| {
            if let Some((fg, bg, bold)) = st {
                out.push_str(&format!(
                    "<span style=\"color:rgb({},{},{});background:rgb({},{},{});{}\">{}</span>",
                    fg.0,
                    fg.1,
                    fg.2,
                    bg.0,
                    bg.1,
                    bg.2,
                    if *bold { "font-weight:700" } else { "" },
                    html_escape(run)
                ));
            }
            run.clear();
        };
        let mut skip = 0;
        for x in 0..area.width {
            if skip > 0 { skip -= 1; continue; }
            let cell = &buf[(x, y)];
            skip = houston_core::text::width(cell.symbol()).saturating_sub(1);
            let st = resolve(cell);
            if cur.as_ref() != Some(&st) {
                flush(&mut out, &mut run, &cur);
                cur = Some(st);
            }
            run.push_str(cell.symbol());
        }
        flush(&mut out, &mut run, &cur);
        out.push('\n');
    }
    out.push_str("</pre>");
    out
}

/// A running session for a given mission id, shaped like the real payload.
#[cfg(test)]
fn live_session(mission_id: &str) -> houston_core::agents::Live {
    houston_core::agents::Live {
        pid: 12164,
        cwd: "C:\\Users\\me".into(),
        kind: "interactive".into(),
        started_at: 1_785_018_546_730,
        session_id: mission_id.to_string(),
        name: "demo-session".into(),
        status: "busy".into(),
        ..Default::default()
    }
}

/// Build a demo App on the given config with a few representative missions,
/// so a snapshot shows real selection bars, tabs, quota, git, etc.
fn demo_app(cfg: Config) -> App {
    use houston_core::model::Mission;
    // Same reason as `isolate_store`: anything that can persist must not be
    // pointed at the real store. Inlined because this helper is not inside the
    // test module.
    #[cfg(test)]
    tests::isolate_store();
    // A store of its OWN, fresh every time. It used to be one fixed
    // `houston-shot-store` shared by every demo app: the pin toggled below
    // flipped on each run (so which chat was selected alternated between runs),
    // and tests running in parallel raced on the same files. Not `tempfile`,
    // which is a dev-dependency and this also backs `examples/shot.rs`.
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("houston-shot-store-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = houston_core::store::Store::load_from(dir.clone()).unwrap();
    let mut app = App::from_config_with_plugins(cfg, store, &[]);
    // And its config writes stay in that directory too.
    app.config_path = dir.join("config-v2.json");
    let samples = [
        ("demo: deploy database", true),
        ("houston v2: native help + palette shell", false),
        ("demo: device firmware", false),
        ("demo: network notes", false),
        ("demo: sync module", false),
    ];
    for (i, (title, pinned)) in samples.iter().enumerate() {
        let m = Mission {
            id: format!("s{i}"),
            project: "demo".into(),
            title: (*title).into(),
            cwd: std::env::temp_dir().to_string_lossy().to_string(),
            ..Default::default()
        };
        if *pinned {
            let _ = app.world.store.toggle_pin(&m.key());
        }
        app.world.missions.push(m);
    }
    app.world.scanning = false;
    app.world.cursor = 1;
    app.world.rebuild();
    app
}

/// HTML fragment: a set of labeled v2 screenshots (basics theme).
pub fn demo_screens_html() -> String {
    let mut out = String::new();
    let mut push = |title: &str, app: &mut App| {
        out.push_str(&format!("<figure><figcaption>{}</figcaption>", html_escape(title)));
        out.push_str(&buffer_to_html(&render_snapshot(app, 108, 30)));
        out.push_str("</figure>");
    };

    let mut a = demo_app(Config::basics());
    push("v2 — vista principal (Missions enfocado)", &mut a);

    let mut b = demo_app(Config::basics());
    b.focused = 0; // filters pane
    push("v2 — Filters enfocado (misión seleccionada sin foco)", &mut b);

    let mut c = demo_app(Config::basics());
    c.help = true;
    push("v2 — ayuda ? (which-key)", &mut c);

    let mut d = demo_app(Config::basics());
    d.pal = true;
    d.pal_input = "ref".into();
    push("v2 — palette : (filtro \"ref\")", &mut d);

    let mut e = demo_app(Config::basics());
    e.next_tab();
    push("v2 — tab Focus", &mut e);

    let mut narrow = demo_app(Config::basics());
    narrow.begin_options();
    if let Some(o) = narrow.opts.as_mut() {
        o.row = 4;
        o.editing = Some("a-very-long-worktree-name-END".into());
    }
    out.push_str("<figure><figcaption>Narrow edit 30 x 8</figcaption>");
    out.push_str(&buffer_to_html(&render_snapshot(&mut narrow, 30, 8)));
    out.push_str("</figure>");

    for (w, h) in [(40, 12), (80, 24), (60, 60), (160, 40), (240, 30)] {
        let mut app = demo_app(Config::basics());
        out.push_str(&format!("<figure><figcaption>{w} × {h}</figcaption>"));
        out.push_str(&buffer_to_html(&render_snapshot(&mut app, w, h)));
        out.push_str("</figure>");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use houston_core::store::Store;

    /// Point the STORE at a throwaway directory, once for the whole test process.
    ///
    /// This is not tidiness. `App::persist` writes `config-v2.json` through
    /// `store_dir()`, which is `$HOUSTON_HOME` or the real store — so a test that
    /// persists without this writes into the developer's own configuration. It
    /// did: a test on a default config, sitting on the Settings tab, replaced a
    /// working four-tab layout with a single `{"widget":"settings"}` pane. The
    /// persist bug was real, but the test suite was the thing that fired it.
    ///
    /// Set on every call rather than once: it is a couple of instructions, and it
    /// cannot be undone by another test clearing the variable.
    pub(crate) fn isolate_store() {
        static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
        let dir = DIR.get_or_init(|| {
            let d = std::env::temp_dir().join(format!("houston-tui-tests-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&d);
            d
        });
        unsafe { std::env::set_var("HOUSTON_HOME", dir) };
        // And keep `claude_settings` from discovering the real `~/.claude` as a
        // fold participant. Its own `cfg!(test)` guard does NOT cover this
        // crate — see `default_scope_allowed` — and a retention test walked
        // through it and deleted a value from the developer's config dir.
        unsafe { std::env::set_var("HOUSTON_DEFAULT_SCOPE", "0") };
    }

    #[test]
    fn failed_layout_save_keeps_the_change_pending_and_reports_it() {
        let mut app = test_app();
        app.cfg.unreadable = true;
        app.dirty = true;
        app.persist();
        assert!(app.dirty);
        assert!(app.world.status.contains("could not save layout"));
    }

    fn test_app() -> App {
        app_with(Config::default())
    }

    /// An app on its own store AND its own config file, both in a fresh temp
    /// dir, so no two tests save over each other.
    fn app_with(cfg: Config) -> App {
        isolate_store();
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::load_from(tmp.path().to_path_buf()).unwrap();
        let mut app = App::from_config_with_plugins(cfg, store, &[]);
        app.config_path = tmp.path().join("config-v2.json");
        std::mem::forget(tmp);
        app
    }

    /// Drag the first border of the live tab `cells` to the right.
    fn drag_first_border(app: &mut App, cells: u16) {
        let full = Rect::new(0, 0, 160, 45);
        let mut b = Vec::new();
        collect_boundaries(&app.root, body_area(full), &mut Vec::new(), &mut b);
        let b = &b[0];
        app.drag = Some(Drag {
            path: b.path.clone(),
            idx: b.idx,
            dir: b.dir,
            start: b.coord,
            base_a: b.len_a,
            base_b: b.len_b,
            body: body_area(full),
        });
        app.apply_drag(b.coord + cells);
        app.drag = None;
        assert!(app.dirty, "the drag changed nothing");
        app.persist();
    }

    /// A one-view config written as `"tabs": [{"name": "Work", …}]` is how a
    /// single view gets a name. Saving folded it into `layout` and the name was
    /// gone: the next start called it "Missions".
    #[test]
    fn a_single_named_tab_keeps_its_name_across_a_save() {
        let cfg = Config {
            tabs: vec![houston_core::config::TabConfig { name: "Work".into(), layout: houston_core::config::default_layout() }],
            ..Default::default()
        };
        let mut app = app_with(cfg);
        drag_first_border(&mut app, 3);
        let back = Config::load_from(app.config_path.clone());
        let names: Vec<String> = back.resolved_tabs().into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, vec!["Work"]);
        // And the unnamed form stays unnamed: no tabs array appears.
        let mut plain = test_app();
        drag_first_border(&mut plain, 3);
        let raw = std::fs::read_to_string(&plain.config_path).unwrap();
        assert!(!raw.contains("\"tabs\""), "{raw}");
    }

    /// `config-v2.json` is hand-edited — it is how probes and segments are
    /// added — and saving wrote back the config as it was loaded at start, so the
    /// first border drag erased every edit made since. Now only what the session
    /// changed is applied over a fresh read, and a part changed on both sides is
    /// left as the file has it.
    #[test]
    fn saving_keeps_edits_made_to_the_file_by_hand() {
        use houston_core::config::{LayoutNode, SegmentConfig};
        let mut app = test_app();
        app.cfg.save_to(&app.config_path).unwrap();

        // By hand, while Houston runs: a segment (a part the TUI never writes).
        let mut edited = Config::load_from(app.config_path.clone());
        edited.segments.push(SegmentConfig { name: "connect".into(), ttl_secs: Some(60), max_chars: None });
        edited.save_to(&app.config_path).unwrap();

        // Houston changes the layout: the drag is saved AND the segment survives.
        drag_first_border(&mut app, 4);
        let back = Config::load_from(app.config_path.clone());
        assert_eq!(back.segments.len(), 1, "the hand-added segment was erased by a save");
        assert_eq!(layout_shape(&back), layout_shape(&app.cfg), "the drag itself was not saved");

        // By hand again, the LAYOUT this time: a probe pane replaces preview.
        let mut edited = Config::load_from(app.config_path.clone());
        if let LayoutNode::Split { children, .. } = &mut edited.layout {
            children[2].node = LayoutNode::Pane {
                widget: "probe".into(),
                settings: Some(serde_json::json!({ "title": "homelab", "read": "x.txt" })),
            };
        }
        edited.save_to(&app.config_path).unwrap();

        // A theme change from Settings is saved; the hand-edited layout is kept.
        app.apply_config_request(world::ConfigRequest::ThemePreset("blue"));
        let back = Config::load_from(app.config_path.clone());
        assert_eq!(world::theme_preset(&back.theme), "blue");
        assert!(serde_json::to_string(&back.layout).unwrap().contains("probe"), "the theme save overwrote the layout");

        // And a later drag, which WOULD conflict, leaves the file's layout alone
        // and says so instead of silently losing either side.
        drag_first_border(&mut app, 2);
        let back = Config::load_from(app.config_path.clone());
        assert!(serde_json::to_string(&back.layout).unwrap().contains("probe"), "the drag overwrote a hand-edited layout");
        assert!(app.world.status.contains("edited outside Houston"), "{}", app.world.status);
        assert_eq!(back.segments.len(), 1);
    }

    /// Everything the live snapshot changes about the mission list, in one pass:
    /// a busy session is marked, an idle one differently, an unrelated one not at
    /// all, and the marker never displaces the title.
    #[test]
    fn a_live_session_marks_its_mission_row() {
        fn cells(app: &mut App) -> String {
            let buf = render_snapshot(app, 90, 12);
            let mut s = String::new();
            for y in 0..buf.area.height {
                for x in 0..buf.area.width {
                    s.push_str(buf[(x, y)].symbol());
                }
                s.push('\n');
            }
            s
        }

        let mut app = demo_app(Config::basics());
        let sel = app.world.selected().expect("demo missions exist");
        let (title, id) = (sel.title.clone(), sel.id.clone());
        let plain = cells(&mut app);
        assert!(!plain.contains('●') && !plain.contains('○'), "no snapshot, no markers");
        // A stable prefix of the title, char-safe whatever the sample says.
        let head: String = title.chars().take(15).collect();
        assert!(plain.contains(&head));

        app.world.live = vec![live_session(&id)];
        let busy = cells(&mut app);
        assert!(busy.contains('●'), "a busy session gets the filled marker");
        assert!(busy.contains(&head), "the title is not pushed off the row");

        app.world.live[0].status = "idle".into();
        let idle = cells(&mut app);
        assert!(idle.contains('○') && !idle.contains('●'), "idle is hollow, not filled");

        // A live session Houston has no mission for changes nothing in the list.
        app.world.live = vec![live_session("no-such-mission")];
        let other = cells(&mut app);
        assert!(!other.contains('●') && !other.contains('○'));
    }

    /// Enter is a one-keystroke resume — except when the chat is already open,
    /// where the alternatives are two different commands.
    #[test]
    fn enter_asks_before_attaching_to_a_running_session() {
        let mut app = demo_app(Config::basics());
        // The mission under the cursor, not missions[0]: demo_app pins through a
        // persisted store, so which row is selected varies between runs.
        let id = app.world.selected().expect("demo missions exist").id.clone();

        // Nothing live: straight to a resume, no prompt.
        app.begin_resume();
        assert!(app.conflict.is_none());
        assert!(matches!(app.pending, Some(Action::Resume { .. })));

        // Live: the resume is held and the prompt describes what it knows.
        app.pending = None;
        app.world.live = vec![live_session(&id)];
        app.world.live_at = Some(std::time::Instant::now());
        app.begin_resume();
        assert!(app.pending.is_none(), "nothing runs until the user answers");
        let (name, pid, status, _age) = app.conflict_view().expect("prompt is open");
        assert_eq!((name.as_str(), pid, status.as_str()), ("demo-session", 12164, "busy"));

        // 'f' forks: the same resume, plus --fork-session.
        conflict_key(&mut app, KeyEvent::from(KeyCode::Char('f')));
        assert!(app.conflict.is_none());
        match app.pending.take() {
            Some(Action::Resume { prefs, id: rid, .. }) => {
                assert!(prefs.fork, "forking is the whole point of that key");
                assert_eq!(rid, id);
            }
            other => panic!("expected a forked resume, got {}", other.is_some()),
        }

        // Enter attaches anyway: resume unchanged.
        app.begin_resume();
        conflict_key(&mut app, KeyEvent::from(KeyCode::Enter));
        match app.pending.take() {
            Some(Action::Resume { prefs, .. }) => assert!(!prefs.fork, "attaching must not silently fork"),
            _ => panic!("expected a plain resume"),
        }

        // Esc cancels: no prompt, and nothing queued.
        app.begin_resume();
        conflict_key(&mut app, KeyEvent::from(KeyCode::Esc));
        assert!(app.conflict.is_none() && app.pending.is_none());

        // A stray key while the prompt is up must NOT fall through to a resume.
        app.begin_resume();
        conflict_key(&mut app, KeyEvent::from(KeyCode::Char('j')));
        assert!(app.conflict.is_some() && app.pending.is_none());
    }

    /// `o` is the setter the launch preferences were missing: what it changes
    /// must reach the store, survive closing, and come back the same.
    #[test]
    fn the_options_overlay_saves_as_you_go() {
        let key = |c: char| KeyEvent::from(KeyCode::Char(c));
        let mut app = demo_app(Config::basics());
        let mkey = app.world.selected().expect("demo missions exist").key();

        normal_key(&mut app, key('o'));
        assert!(app.opts.is_some(), "o opens the overlay");

        // Start from a KNOWN state: demo_app's store is a persisted temp dir, so a
        // previous run of this test can leave preferences behind — assuming an
        // empty start is how it failed the first time.
        options_key(&mut app, key('X'));
        assert_eq!(app.world.store.launch_of(&mkey), houston_core::model::Launch::default());

        // enter on the first row cycles the model, and that is persisted at once.
        // The first alias is whatever the cycle leads with, so read it from there
        // rather than hard-coding a model name that moves with the CLI.
        let first_model = options::Field::Model.cycle_values()[1].to_string();
        options_key(&mut app, KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.world.store.launch_of(&mkey).model, first_model);

        // Move to worktree and type a name.
        for _ in 0..4 {
            options_key(&mut app, key('j'));
        }
        options_key(&mut app, key('e'));
        for c in "spike".chars() {
            options_key(&mut app, key(c));
        }
        options_key(&mut app, KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.world.store.launch_of(&mkey).worktree.as_deref(), Some("spike"));

        // Esc closes without undoing anything (there is no cancel to confuse).
        options_key(&mut app, KeyEvent::from(KeyCode::Esc));
        assert!(app.opts.is_none());
        let saved = app.world.store.launch_of(&mkey);
        assert_eq!((saved.model.as_str(), saved.worktree.as_deref()), (first_model.as_str(), Some("spike")));

        // Reopening shows what was saved, and the resume path would use it.
        normal_key(&mut app, key('o'));
        assert_eq!(app.opts.as_ref().unwrap().prefs, saved);
        app.begin_resume();
        match app.pending.take() {
            Some(Action::Resume { prefs, .. }) => {
                assert_eq!(
                    houston_core::launch::args_for(&prefs),
                    vec!["--model", &first_model, "--worktree", "spike"]
                );
            }
            _ => panic!("expected a resume carrying the saved preferences"),
        }

        // X clears everything, and an all-default Launch prunes the metadata.
        normal_key(&mut app, key('o'));
        options_key(&mut app, key('X'));
        assert_eq!(app.world.store.launch_of(&mkey), houston_core::model::Launch::default());

        // While typing, a stray navigation key is TEXT, not navigation.
        options_key(&mut app, key('e'));
        options_key(&mut app, key('j'));
        assert_eq!(app.opts.as_ref().unwrap().editing.as_deref(), Some("j"));
        options_key(&mut app, KeyEvent::from(KeyCode::Esc));
        assert!(app.opts.as_ref().unwrap().editing.is_none(), "esc leaves the edit, not the overlay");
        assert!(app.opts.is_some());
    }

    /// Not an assertion — a way to LOOK at the overlay, since layout and colour
    /// placement are the things tests are worst at judging:
    /// `cargo test -p houston-tui shot_options_overlay -- --ignored --nocapture`
    #[test]
    #[ignore = "prints a frame for eyeballing; asserts nothing"]
    fn shot_options_overlay() {
        let mut app = demo_app(Config::basics());
        app.begin_options();
        if let Some(o) = app.opts.as_mut() {
            o.prefs.model = "sonnet".into();
            o.prefs.worktree = Some("spike".into());
            o.prefs.fork = true;
            o.row = 4;
        }
        let buf = render_snapshot(&mut app, 100, 30);
        for y in 0..buf.area.height {
            let mut s = String::new();
            for x in 0..buf.area.width {
                s.push_str(buf[(x, y)].symbol());
            }
            println!("{}", s.trim_end());
        }
    }

    /// The refresh is explicit because it costs ~1.2 s; asking twice must not
    /// start two queries.
    #[test]
    fn live_refresh_is_requested_once() {
        let mut app = demo_app(Config::basics());
        normal_key(&mut app, KeyEvent::from(KeyCode::Char('L')));
        assert!(app.world.live_wanted);
        app.world.live_loading = true;
        app.world.live_wanted = false;
        normal_key(&mut app, KeyEvent::from(KeyCode::Char('L')));
        assert!(app.world.live_wanted, "the request still stands");
        assert!(app.world.status.contains("already"), "and it says why nothing new happened");
    }

    #[test]
    fn built_from_config_three_panes_missions_focused() {
        let app = test_app();
        assert_eq!(app.panes, 3);
        let mut ids = Vec::new();
        widget_ids(&app.root, &mut ids);
        assert_eq!(ids, vec!["filters", "missions", "preview"]);
        assert_eq!(app.focused, 1);
    }

    #[test]
    fn unknown_widget_id_becomes_placeholder_not_crash() {
        use houston_core::config::{Dir, LayoutChild, LayoutNode, SizeSpec};
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::load_from(tmp.path().to_path_buf()).unwrap();
        std::mem::forget(tmp);
        let cfg = Config {
            layout: LayoutNode::Split {
                dir: Dir::Row,
                children: vec![LayoutChild {
                    show_from: None,
                    size: SizeSpec::Fill(1),
                    node: LayoutNode::Pane { widget: "quota-cockpit".into(), settings: None },
                }],
            },
            ..Default::default()
        };
        let app = App::from_config_with_plugins(cfg, store, &[]);
        let mut ids = Vec::new();
        widget_ids(&app.root, &mut ids);
        assert_eq!(ids, vec!["quota-cockpit"]); // MissingWidget carries the id
    }

    #[test]
    fn boundaries_found_between_columns() {
        let app = test_app();
        let mut bounds = Vec::new();
        collect_boundaries(&app.root, body_area(Rect::new(0, 0, 100, 30)), &mut Vec::new(), &mut bounds);
        assert_eq!(bounds.len(), 2); // three columns → two dividers
        // First divider sits at the right edge of the 20-wide Filters column.
        assert_eq!(bounds[0].coord, 20);
        assert!(boundary_at(&bounds, 20, 10).is_some());
        assert!(boundary_at(&bounds, 50, 10).is_none()); // mid-pane, not a divider
    }

    /// A pane's settings must survive the round trip through the live tree,
    /// because that trip happens on every save — including the one a border drag
    /// triggers. Without `Widget::settings()` the first resize would silently
    /// erase every configured pane, and the user would find out when their probe
    /// pane came back empty.
    #[test]
    fn pane_settings_survive_layout_persistence() {
        use houston_core::config::{Dir, LayoutChild, LayoutNode, SizeSpec};
        let cfg = serde_json::json!({
            "run": ["ssh", "homelab", "uptime"],
            "title": "homelab",
            "every_secs": 30
        });
        let layout = LayoutNode::Split {
            dir: Dir::Row,
            children: vec![
                LayoutChild { show_from: None, size: SizeSpec::Fixed(20), node: LayoutNode::Pane { widget: "missions".into(), settings: None } },
                LayoutChild {
                    show_from: None,
                    size: SizeSpec::Fill(1),
                    node: LayoutNode::Pane { widget: "probe".into(), settings: Some(cfg.clone()) },
                },
            ],
        };

        let tree = build::build_tree(&layout, &[]);
        let back = build::to_layout(&tree);

        let LayoutNode::Split { children, .. } = &back else { panic!("shape changed") };
        match &children[1].node {
            LayoutNode::Pane { widget, settings } => {
                assert_eq!(widget, "probe");
                assert_eq!(settings.as_ref(), Some(&cfg), "the pane's configuration came back intact");
            }
            other => panic!("expected a pane, got {other:?}"),
        }
        // And a pane that has no settings still writes none, so the common layout
        // does not grow a `"settings": null` on every save.
        match &children[0].node {
            LayoutNode::Pane { settings, .. } => assert!(settings.is_none()),
            other => panic!("expected a pane, got {other:?}"),
        }
        let json = serde_json::to_string(&back).unwrap();
        assert!(!json.contains("null"), "no empty settings keys in the file: {json}");
    }

    #[test]
    fn drag_moves_cells_between_neighbors_and_persists_shape() {
        let mut app = test_app();
        // Start a drag on the first divider (coord 20) and drag +6 cells.
        let mut bounds = Vec::new();
        collect_boundaries(&app.root, body_area(Rect::new(0, 0, 100, 30)), &mut Vec::new(), &mut bounds);
        let b = &bounds[0];
        app.drag = Some(Drag {
            path: b.path.clone(),
            idx: b.idx,
            dir: b.dir,
            start: b.coord,
            base_a: b.len_a,
            base_b: b.len_b,
            body: body_area(Rect::new(0, 0, 100, 30)),
        });
        let sum_before = b.len_a + b.len_b;
        app.apply_drag(26); // +6
        // Filters (Fixed) takes the new size; Missions, the row's only `fr`,
        // stays elastic — and on screen the pair still sums to what it did.
        if let Node::Split { children, .. } = &app.root {
            assert_eq!(children[0].0, Size::Fixed(26));
            assert!(matches!(children[1].0, Size::Fill(_)), "the lone fr pane was frozen: {:?}", children[1].0);
        }
        let rects = view_rects(&app, Rect::new(0, 0, 100, 30));
        assert_eq!(rects[0].width, 26, "the boundary is not where it was dropped");
        assert_eq!(rects[0].width + rects[1].width, sum_before, "cells were not conserved");
        // to_layout round-trips the new fixed size.
        let layout = build::to_layout(&app.root);
        let json = serde_json::to_string(&layout).unwrap();
        assert!(json.contains("\"size\":\"26\""));
    }

    /// The reason the `fr` pane stays `fr`: a layout dragged on one screen must
    /// still use the width of a wider one. With both neighbours frozen, every
    /// extra column went to the LAST pane — on an ultrawide, a mission list stuck
    /// at its dragged width beside a preview hundreds of columns wide.
    #[test]
    fn a_dragged_layout_still_grows_its_elastic_pane_on_a_wider_screen() {
        let mut app = test_app();
        let narrow = Rect::new(0, 0, 100, 30);
        let mut bounds = Vec::new();
        collect_boundaries(&app.root, body_area(narrow), &mut Vec::new(), &mut bounds);
        let b = &bounds[0];
        app.drag = Some(Drag {
            path: b.path.clone(), idx: b.idx, dir: b.dir, start: b.coord,
            base_a: b.len_a, base_b: b.len_b, body: body_area(narrow),
        });
        app.apply_drag(26);
        let before = view_rects(&app, narrow)[1].width;
        let after = view_rects(&app, Rect::new(0, 0, 400, 30))[1].width;
        assert!(after > before * 2, "missions did not grow with the screen: {before} → {after}");
    }

    /// `Ord::clamp` panics unless `min <= max`, and the guard for "too small to
    /// split" used to be evaluated one line AFTER the clamp — so the case it
    /// existed for aborted the whole TUI instead. With MIN_PANE = 4 a 9-row
    /// terminal reaches it, as does any layout holding a `Fixed(1..3)` pane.
    ///
    /// The existing drag test uses a 100x30 terminal, which is why this never
    /// showed up.
    #[test]
    fn a_drag_in_a_pane_too_small_to_split_does_nothing_instead_of_panicking() {
        let mut app = test_app();
        let shape = |a: &App| serde_json::to_string(&build::to_layout(&a.root)).unwrap();
        let before = shape(&app);
        // base_a + base_b = 3, well under 2 * MIN_PANE. The old code computed
        // clamp(4, -1) here.
        let body = body_area(Rect::new(0, 0, 100, 30));
        app.drag = Some(Drag { path: Vec::new(), idx: 0, dir: Direction::Horizontal, start: 2, base_a: 2, base_b: 1, body });
        app.apply_drag(7);
        assert_eq!(shape(&app), before, "a drag that cannot move anything must not resize");
        assert!(!app.dirty, "and must not dirty the config either");

        // Exactly at the threshold the clamp is legal again and must not panic.
        // No widget fits in MIN_PANE cells, so the minimum rule (see
        // `a_drag_below_a_panes_minimum_stays_recoverable`) leaves the sizes
        // alone rather than writing two panes nothing can be drawn in.
        app.drag = Some(Drag {
            path: Vec::new(),
            idx: 0,
            dir: Direction::Horizontal,
            start: MIN_PANE,
            base_a: MIN_PANE,
            base_b: MIN_PANE,
            body,
        });
        app.apply_drag(MIN_PANE + 10); // clamped to the far end
        assert_eq!(shape(&app), before);
        assert!(!app.dirty);
    }

    /// B10: the drag used to stop at MIN_PANE = 4, but `compact()` collapses the
    /// screen as soon as a pane drops under its OWN minimum (18 for Filters). In
    /// the compact view there are no borders, and the layout was already saved —
    /// so three cells of drag put Houston in compact mode for good, fixable only
    /// by editing JSON.
    #[test]
    fn a_drag_below_a_panes_minimum_stays_recoverable() {
        let mut app = test_app();
        let full = Rect::new(0, 0, 100, 30);
        let bounds_of = |app: &App| {
            let mut b = Vec::new();
            collect_boundaries(&app.root, body_area(full), &mut Vec::new(), &mut b);
            b
        };
        let b = &bounds_of(&app)[0];
        app.drag = Some(Drag {
            path: b.path.clone(),
            idx: b.idx,
            dir: b.dir,
            start: b.coord,
            base_a: b.len_a,
            base_b: b.len_b,
            body: body_area(full),
        });
        // Filters is 20 wide; drag its right border to column 3.
        app.apply_drag(3);
        assert!(!compact(&app, full), "the drag collapsed the screen into the compact view");
        let rects = view_rects(&app, full);
        assert!(rects[0].width >= minimum_pane("filters").0, "filters went under its minimum: {:?}", rects[0]);
        // And the border is still there to drag back.
        let b = &bounds_of(&app)[0];
        let start = b.coord;
        app.drag = Some(Drag {
            path: b.path.clone(),
            idx: b.idx,
            dir: b.dir,
            start,
            base_a: b.len_a,
            base_b: b.len_b,
            body: body_area(full),
        });
        app.apply_drag(start + 6);
        assert_eq!(view_rects(&app, full)[0].width, rects[0].width + 6);

        // The same holds the other way: Missions (min 32) cannot be squeezed out
        // by dragging Filters to the far right.
        let b = &bounds_of(&app)[0];
        app.drag = Some(Drag {
            path: b.path.clone(),
            idx: b.idx,
            dir: b.dir,
            start: b.coord,
            base_a: b.len_a,
            base_b: b.len_b,
            body: body_area(full),
        });
        app.apply_drag(99);
        assert!(!compact(&app, full));
    }

    /// A layout that is ALREADY broken on disk — saved by a Houston with the bug
    /// above, or hand-written — opens in the compact view with nothing to drag.
    /// `reset layout` in the palette is the way out.
    #[test]
    fn reset_layout_from_the_palette_recovers_a_broken_saved_layout() {
        use houston_core::config::{Dir, LayoutChild, LayoutNode, SizeSpec};
        let pane = |w: &str| LayoutNode::Pane { widget: w.into(), settings: None };
        let broken = Config {
            layout: LayoutNode::Split {
                dir: Dir::Row,
                children: vec![
                    LayoutChild { show_from: None, size: SizeSpec::Fixed(3), node: pane("filters") },
                    LayoutChild { show_from: None, size: SizeSpec::Fill(1), node: pane("missions") },
                    LayoutChild { show_from: None, size: SizeSpec::Percent(42), node: pane("preview") },
                ],
            },
            ..Default::default()
        };
        let mut app = app_with(broken);
        app.config_path = std::env::temp_dir().join(format!("houston-reset-{}.json", std::process::id()));
        let full = Rect::new(0, 0, 100, 30);
        assert!(compact(&app, full), "precondition: the saved layout is stuck in compact");

        app.pal = true;
        app.pal_input = "reset layout".into();
        palette_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert!(!compact(&app, full), "reset left the screen compact");
        let json = |n: &houston_core::config::LayoutNode| serde_json::to_value(n).unwrap();
        assert_eq!(json(&app.cfg.layout), json(&houston_core::config::default_layout()), "and the reset was saved");
        assert_eq!(app.focused_widget_id().as_deref(), Some("missions"));
        let _ = std::fs::remove_file(&app.config_path);

        // A basics tab goes back to ITS default, not the minimal one.
        let mut basics = app_with(Config::basics());
        basics.config_path = std::env::temp_dir().join(format!("houston-reset-b-{}.json", std::process::id()));
        basics.next_tab(); // Focus
        basics.reset_layout();
        assert_eq!(json(&basics.cfg.tabs[1].layout), json(&houston_core::config::default_layout_focus()));
        let _ = std::fs::remove_file(&basics.config_path);
    }

    /// What a pane taking typed input received, so a test can look at it after
    /// the widget has been moved into the tree.
    #[derive(Default)]
    struct EditLog {
        typed: String,
        commits: usize,
        cancels: usize,
        backspaces: usize,
    }

    /// A pane that is always editing. Only exists to prove the routing.
    struct EverEditing(std::rc::Rc<std::cell::RefCell<EditLog>>);

    impl Widget for EverEditing {
        fn id(&self) -> &str {
            "ever-editing"
        }
        fn title(&self, _w: &World) -> String {
            "editing".into()
        }
        fn render(&self, _a: Rect, _f: &mut Frame, _w: &World, _focused: bool) {}
        fn on_key(&mut self, key: char, _w: &mut World) -> bool {
            self.0.borrow_mut().typed.push(key);
            true
        }
        fn on_click(&mut self, _r: u16, _c: u16, _w: &mut World) {}
        fn on_scroll(&mut self, _up: bool, _w: &mut World) {}
        fn editing(&self) -> bool {
            true
        }
        fn on_edit_commit(&mut self, _w: &mut World) {
            self.0.borrow_mut().commits += 1;
        }
        fn on_edit_cancel(&mut self) {
            self.0.borrow_mut().cancels += 1;
        }
        fn on_edit_backspace(&mut self) {
            self.0.borrow_mut().backspaces += 1;
        }
    }

    /// While a pane is taking typed input, NO character global may fire. Only
    /// Enter/Esc/Backspace were guarded before, so typing a value containing
    /// `q` quit Houston and discarded the edit.
    #[test]
    fn no_character_global_fires_while_a_pane_is_editing() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let log = std::rc::Rc::new(std::cell::RefCell::new(EditLog::default()));
        let mut app = app_with(Config::basics()); // >1 view, so digits/brackets are live globals
        app.root = Node::Pane(Box::new(EverEditing(std::rc::Rc::clone(&log))));
        app.focused = 0;
        let key = |c: char| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);

        let globals = ['q', 'o', ':', 'L', 'A', '0', '1', '[', ']', '?', 'x'];
        for c in globals {
            assert!(!normal_key(&mut app, key(c)), "'{c}' quit Houston mid-edit");
        }
        assert!(!app.help, "'?' opened the help overlay mid-edit");
        assert!(!app.pal, "':' opened the palette mid-edit");
        assert!(app.opts.is_none(), "'o' opened the options overlay mid-edit");
        assert!(app.pending.is_none(), "a keystroke started a session mid-edit");
        assert!(!app.world.live_wanted, "'L' fired a live query mid-edit");
        assert_eq!(app.active, 0, "a digit or bracket switched tab mid-edit");
        // Every one of them is text instead.
        assert_eq!(log.borrow().typed, globals.iter().collect::<String>());

        // Arrows are dropped, not remapped: ↑/↓ used to arrive as 'k'/'j' and
        // type those letters into the value.
        log.borrow_mut().typed.clear();
        normal_key(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        normal_key(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(log.borrow().typed, "", "an arrow was remapped into the value");

        // Nor does a ctrl-combo type its letter — Ctrl-P opens the palette
        // normally, and must do nothing here rather than insert a 'p'.
        normal_key(&mut app, KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert_eq!(log.borrow().typed, "");
        assert!(!app.pal);

        // The three edit keys still reach the pane…
        normal_key(&mut app, KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        normal_key(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        normal_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let l = log.borrow();
        assert_eq!((l.backspaces, l.cancels, l.commits), (1, 1, 1));
        drop(l);

        // …and Ctrl-C still quits, because that is the terminal's own escape.
        assert!(normal_key(&mut app, KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
    }

    /// On Windows AltGr arrives as Ctrl+Alt, and both the edit path and the
    /// palette dropped every ctrl-combo — so on a Spanish keyboard `\ @ # [ ] { }
    /// | ~ €` could not be typed into a Settings value (a Windows path!) or the
    /// palette.
    #[test]
    fn altgr_characters_are_typed_in_panes_and_the_palette() {
        let altgr = |c: char| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL | KeyModifiers::ALT);
        let log = std::rc::Rc::new(std::cell::RefCell::new(EditLog::default()));
        let mut app = app_with(Config::basics());
        app.root = Node::Pane(Box::new(EverEditing(std::rc::Rc::clone(&log))));
        app.focused = 0;
        for c in ['\\', '@', '#', '[', ']', '{', '}', '|', '~', '€', 'c'] {
            assert!(!handle_key(&mut app, altgr(c)), "AltGr+{c} quit Houston");
        }
        assert_eq!(log.borrow().typed, "\\@#[]{}|~€c");

        // A real ctrl-combo is still not text, and Ctrl-C still quits.
        assert!(!handle_key(&mut app, KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)));
        assert_eq!(log.borrow().typed, "\\@#[]{}|~€c");
        assert!(handle_key(&mut app, KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));

        // The palette's filter takes them too.
        let mut app = test_app();
        open_palette(&mut app);
        for c in ['\\', '@'] {
            handle_key(&mut app, altgr(c));
        }
        assert_eq!(app.pal_input, "\\@");
    }

    /// Ctrl-C is the terminal's escape hatch, and it must work whatever is on
    /// screen. The palette and the conflict prompt ignored it; the options editor
    /// typed a 'c'.
    #[test]
    fn ctrl_c_quits_from_every_overlay() {
        type Open = fn(&mut App);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let states: [(&str, Open); 5] = [
            ("help", |a| a.help = true),
            ("palette", |a| open_palette(a)),
            ("options", |a| a.begin_options()),
            ("options editing", |a| {
                a.begin_options();
                a.opts.as_mut().unwrap().editing = Some(String::new());
            }),
            ("conflict", |a| {
                let id = a.world.selected().unwrap().id.clone();
                a.world.live = vec![live_session(&id)];
                a.begin_resume();
            }),
        ];
        for (name, open) in states {
            let mut app = demo_app(Config::basics());
            open(&mut app);
            assert!(handle_key(&mut app, ctrl_c), "Ctrl-C did not quit from {name}");
        }
    }

    /// The palette's "resume selected chat" went straight to `begin_resume`, so
    /// picking it on the Settings tab resumed a chat; the key goes through the
    /// pane first. Both now share `press_enter`.
    #[test]
    fn the_palettes_enter_asks_the_pane_first() {
        let mut app = demo_app(Config::basics());
        normal_key(&mut app, KeyEvent::new(KeyCode::Char('0'), KeyModifiers::NONE));
        assert_eq!(app.focused_widget_id().as_deref(), Some("settings"));
        let enter = app.registry().into_iter().find(|c| c.keys[0] == "enter").expect("enter is in the registry");
        run_command(&mut app, &enter);
        assert!(app.pending.is_none(), "the palette's enter resumed a chat from Settings");
    }

    /// `]`/`[` were announced whenever there was more than one TAB — always,
    /// since the Settings tab exists in every install — even on a one-view
    /// layout where they do nothing.
    #[test]
    fn tab_keys_are_announced_only_with_more_than_one_view() {
        let has = |app: &App, k: &str| app.registry().iter().any(|c| c.keys[0] == k);
        let single = test_app();
        assert!(!has(&single, "]") && !has(&single, "["), "one view, yet ]/[ are offered");
        let multi = app_with(Config::basics());
        assert!(has(&multi, "]") && has(&multi, "["));
    }

    /// A double click has to go through `begin_resume`, which is the only place
    /// that checks `live_of` and raises the "already open" prompt. It used to
    /// assemble an `Action::Resume` by hand and start a second claude on the
    /// same JSONL; the event loop's `conflict.is_none()` guard does not cover
    /// it, because that only blocks the mouse once a prompt is already up.
    #[test]
    fn a_double_click_on_a_live_mission_asks_instead_of_resuming() {
        use ratatui::crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let mut app = demo_app(Config::default());
        let full = Rect::new(0, 0, 90, 24);
        let mut rects = Vec::new();
        collect_rects(&app.root, body_area(full), &mut rects);

        let mut ids = Vec::new();
        widget_ids(&app.root, &mut ids);
        let i = ids.iter().position(|id| id == "missions").expect("the default layout has a missions pane");
        let r = inner(rects[i]);
        let click = |row: u16| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: r.x + 1,
            row,
            modifiers: KeyModifiers::NONE,
        };

        // First click selects; whatever it landed on is the mission under test.
        assert!(handle_mouse(&mut app, click(r.y), full, &rects).is_none());
        let id = app.world.selected().expect("a mission is selected").id.clone();
        app.world.live = vec![live_session(&id)];

        // Second click on the same row is the double click.
        let action = handle_mouse(&mut app, click(r.y), full, &rects);
        assert!(action.is_none(), "the double click must not hand back a resume of its own");
        assert!(app.conflict.is_some(), "a live mission must raise the prompt, not launch");
        assert!(app.pending.is_none(), "nothing may be queued while the prompt is up");

        // And with nothing live, the same two clicks still resume — the guard
        // must not have cost the feature.
        let mut app = demo_app(Config::default());
        assert!(handle_mouse(&mut app, click(r.y), full, &rects).is_none());
        assert!(handle_mouse(&mut app, click(r.y), full, &rects).is_none());
        assert!(app.conflict.is_none());
        assert!(matches!(app.pending, Some(Action::Resume { .. })), "a double click on an idle mission resumes");
    }

    #[test]
    fn focus_cycles_and_wraps() {
        let mut app = test_app();
        app.focused = 0;
        app.focus_next();
        app.focus_next();
        assert_eq!(app.focused, 2);
        app.focus_next();
        assert_eq!(app.focused, 0);
        app.focus_prev();
        assert_eq!(app.focused, 2);
    }

    /// The whole UI, at sizes a real terminal can actually be, in every overlay
    /// state. TUIs die on u16 arithmetic — a centred box wider than the screen,
    /// a padded area with negative width, a label longer than its column — and a
    /// panic here leaves the terminal in raw mode, so a mangled shell is the
    /// user-visible cost. Cheap to assert, so assert it broadly.
    #[test]
    fn compact_layout_follows_focus_and_restores_saved_splits() {
        let mut app = demo_app(Config::basics());
        let wide = Rect::new(0, 0, 160, 45);
        let original = view_rects(&app, wide);
        for size in [(30, 10), (40, 12), (240, 10)] {
            let full = Rect::new(0, 0, size.0, size.1);
            for focus in 0..app.panes {
                app.focused = focus;
                let rects = view_rects(&app, full);
                assert_eq!(rects[focus], body_area(full));
                assert_eq!(rects.iter().filter(|r| r.width > 0 && r.height > 0).count(), 1);
                let content = inner(rects[focus]);
                assert_eq!(pane_at(&rects, content.x, content.y), Some(focus));
                render_snapshot(&mut app, size.0, size.1);
            }
        }
        assert_eq!(view_rects(&app, wide), original);
        assert!(app.drag.is_none());
    }

    #[test]
    fn intermediate_views_pair_missions_and_preview_and_maximize_is_reversible() {
        let mut app = demo_app(Config::basics());
        let mut ids = Vec::new();
        widget_ids(&app.root, &mut ids);
        let mission = ids.iter().position(|id| id == "missions").unwrap();
        let preview = ids.iter().position(|id| id == "preview").unwrap();
        app.focused = mission;
        let wide = view_rects(&app, Rect::new(0, 0, 160, 40));
        // Every pane but the ultrawide accounts column, which 160 columns is
        // below the `showFrom` of (see the_ultrawide_column_appears_only_when_it_fits).
        let accounts = ids.iter().position(|id| id == "basics:accounts").unwrap();
        assert!(wide[accounts].is_empty());
        assert_eq!(wide.iter().filter(|r| !r.is_empty()).count(), app.panes - 1);
        for (w, h, horizontal) in [(80, 24, true), (40, 40, false)] {
            let full = Rect::new(0, 0, w, h);
            let pair = view_rects(&app, full);
            assert_eq!(pair.iter().filter(|r| !r.is_empty()).count(), 2);
            assert_eq!(pair[mission].y == pair[preview].y, horizontal);
            let area = inner(pair[preview]);
            let click = ratatui::crossterm::event::MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left), column: area.x, row: area.y,
                modifiers: KeyModifiers::NONE,
            };
            handle_mouse(&mut app, click, full, &pair);
            assert_eq!(app.focused, preview);
            assert!(app.drag.is_none());
            assert_eq!(view_rects(&app, full), pair, "clicking the companion must not rearrange the pair");
            normal_key(&mut app, KeyEvent::new(KeyCode::F(10), KeyModifiers::NONE));
            assert_eq!(view_rects(&app, full)[preview], body_area(full));
            let restore = app.registry().into_iter().find(|c| c.keys == ["f10"]).unwrap();
            assert!(restore.title.contains("restore"));
            run_command(&mut app, &restore);
            assert_eq!(view_rects(&app, full), pair);
            app.focused = mission;
        }
        assert_eq!(view_rects(&app, Rect::new(0, 0, 160, 40)), wide);
        assert!(!app.dirty, "view changes must not rewrite the saved layout");
    }

    #[test]
    fn narrow_options_keep_the_end_of_the_edit_visible_without_changing_it() {
        let mut app = demo_app(Config::basics());
        app.begin_options();
        let value = "a-very-long-worktree-name-END";
        let opts = app.opts.as_mut().unwrap();
        opts.row = 4;
        opts.editing = Some(value.into());
        for (w, h) in [(30, 8), (40, 12), (100, 30)] {
            let buf = render_snapshot(&mut app, w, h);
            let text: String = buf.content().iter().map(|c| c.symbol()).collect();
            assert!(text.contains("END▌"), "edit tail missing at {w}x{h}: {text}");
            assert_eq!(app.opts.as_ref().unwrap().editing.as_deref(), Some(value));
        }
    }

    #[test]
    fn compact_header_keeps_active_unicode_tab_visible_and_clickable() {
        let mut app = demo_app(Config::basics());
        app.tabs[app.active].name = "日本語 👩‍💻".into();
        let (spans, chips) = header_layout(&app, 30);
        let shown: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(shown.contains("日本語"));
        assert!(houston_core::text::width(&shown) <= 30);
        assert_eq!(header_tab_at(&app, chips[0].col, 30), Some(app.active));
        assert_eq!(inner(Rect::new(10, 5, 30, 8)), Rect::new(12, 6, 26, 6));
    }

    #[test]
    fn renders_at_absurd_sizes_without_panicking() {
        let sizes = [
            (0, 0),
            (1, 1),
            (1, 40),
            (40, 1),
            (2, 2),
            (3, 3),
            (4, 4),
            (5, 8),
            (8, 5),
            (12, 6),
            (20, 3),
            (30, 10),
            (80, 24),
            (120, 40),
            (344, 90),
            (60, 120),
            (250, 4),
            (4, 250),
        ];
        for cfg in [Config::default(), Config::basics()] {
            for (w, h) in sizes {
                // Normal, help open, palette open (empty and with a query), and
                // a non-first tab — every state has its own geometry maths.
                let mut app = demo_app(cfg.clone());
                render_snapshot(&mut app, w, h);

                let mut app = demo_app(cfg.clone());
                app.help = true;
                app.help_scroll = 3;
                render_snapshot(&mut app, w, h);

                let mut app = demo_app(cfg.clone());
                app.pal = true;
                render_snapshot(&mut app, w, h);
                app.pal_input = "refresh quota".into();
                app.pal_sel = 5;
                render_snapshot(&mut app, w, h);

                let mut app = demo_app(cfg.clone());
                app.next_tab();
                render_snapshot(&mut app, w, h);

                // The conflict prompt, whose box is wider than the palette's and
                // therefore clips first on a narrow terminal.
                let mut app = demo_app(cfg.clone());
                // Whatever the cursor is on — demo_app's pin state is persisted,
                // so the selected mission is not always the first one.
                let sel = app.world.selected().map(|m| m.id.clone()).unwrap_or_default();
                app.world.live = vec![live_session(&sel)];
                app.begin_resume();
                assert!(app.conflict.is_some(), "a live mission must raise the prompt");
                render_snapshot(&mut app, w, h);

                // The options overlay, both idle and mid-edit: the widest box of
                // the three, and the one that renders a caret.
                let mut app = demo_app(cfg.clone());
                app.begin_options();
                render_snapshot(&mut app, w, h);
                if let Some(o) = app.opts.as_mut() {
                    o.row = 4;
                    o.editing = Some("a-very-long-worktree-name-that-will-not-fit".into());
                }
                render_snapshot(&mut app, w, h);

                // And with nothing scanned yet, which is what the first frame
                // after launch actually looks like.
                let mut app = demo_app(cfg.clone());
                app.world.missions.clear();
                app.world.visible.clear();
                app.world.scanning = true;
                render_snapshot(&mut app, w, h);
            }
        }
    }

    /// Every key, in every overlay state, against a full layout. The palette in
    /// particular does index arithmetic on a list whose length changes with each
    /// keystroke, so a selection can outrun its matches; the help overlay
    /// re-dispatches unknown keys into the normal handler. Neither may panic,
    /// and the invariants they rely on must hold afterwards.
    #[test]
    fn every_key_in_every_state_is_survivable() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        // Includes the keys that OPEN the newer overlays ('o') and the ones that
        // only mean something inside them ('f', 'X', 'd', 'L'), so the loop walks
        // into those states by itself instead of only testing the old two.
        let mut codes: Vec<KeyCode> = "?:jkgGaeqrnp*[]12390AZ/oLfXd \t".chars().map(KeyCode::Char).collect();
        codes.extend([
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Esc,
            KeyCode::Tab,
            KeyCode::BackTab,
            KeyCode::Backspace,
            KeyCode::PageUp,
            KeyCode::PageDown,
            KeyCode::Left,
            KeyCode::Home,
            KeyCode::F(5),
        ]);
        let mods = [KeyModifiers::NONE, KeyModifiers::CONTROL, KeyModifiers::SHIFT, KeyModifiers::CONTROL | KeyModifiers::ALT];

        for open_help in [false, true] {
            for open_pal in [false, true] {
                let mut app = app_with(Config::basics());
                app.help = open_help;
                app.pal = open_pal;
                for &code in &codes {
                    for &m in &mods {
                        let k = KeyEvent::new(code, m);
                        // Route exactly as the event loop does.
                        handle_key(&mut app, k);

                        // Invariants that later frames depend on.
                        assert!(app.active < app.tabs.len(), "active tab out of range");
                        assert!(app.focused < app.panes.max(1), "focus out of range");
                        assert!(
                            app.world.cursor == 0 || app.world.cursor < app.world.visible.len(),
                            "mission cursor out of range"
                        );
                        assert!(
                            app.pal_sel == 0 || app.pal_sel < shell::palette_matches(&app).len().max(1),
                            "palette selection outran its matches"
                        );
                        // Whatever state we ended in must still draw.
                        render_snapshot(&mut app, 60, 20);
                    }
                }
            }
        }
    }

    /// The api version in a manifest is a CONTRACT, so a mismatch must be
    /// refused. Loading such a plugin anyway either explodes as a confusing
    /// parse error or — worse — looks like it works while a field it expects is
    /// quietly absent.
    #[test]
    fn a_plugin_targeting_another_api_is_blocked_not_loaded() {
        use houston_core::plugin::{Plugin, PluginManifest, Runtime, WidgetDecl};
        let mk = |api: u32| Plugin {
            dir: std::env::temp_dir(),
            manifest: PluginManifest {
                api,
                name: "futuristic".into(),
                widgets: vec![WidgetDecl { id: "future".into(), title: "Future".into() }],
                // An exec runtime, so a load failure could not be what blocks it.
                runtime: Runtime::Exec { command: vec!["pwsh".into()] },
                ..Default::default()
            },
        };

        // A future api, and an UNSTATED one (0), are both refused: "unstated" is
        // not the same as "compatible".
        for api in [houston_api::API_VERSION + 1, 0] {
            let w = build::widget_for_test("future", None, &[mk(api)]);
            assert_eq!(w.id(), "future", "the pane keeps the layout's id");
            let title = w.title(&test_app().world);
            assert!(title.starts_with('⚠'), "a blocked plugin is visibly flagged, got {title:?}");
        }

        // The matching api gets past the version gate (it then hits the trust
        // gate, which is a different, also-inert pane — either way it never runs
        // the command unreviewed).
        let w = build::widget_for_test("future", None, &[mk(houston_api::API_VERSION)]);
        assert_eq!(w.id(), "future");
    }

    /// S5: the manifest's `file` was joined onto the plugin dir as given, so an
    /// absolute path, `..` or a UNC share was accepted — and on Windows opening
    /// `\\host\share\x.wasm` sends the user's NTLM hash to that host.
    #[test]
    fn a_manifest_file_outside_the_plugin_folder_is_refused() {
        use houston_core::plugin::{Plugin, PluginManifest, Runtime, WidgetDecl};
        let dir = std::env::temp_dir().join("houston-plugin-s5");
        let mk = |file: &str| Plugin {
            dir: dir.clone(),
            manifest: PluginManifest {
                api: houston_api::API_VERSION,
                name: "sneaky".into(),
                widgets: vec![WidgetDecl { id: "sneaky".into(), title: "Sneaky".into() }],
                runtime: Runtime::Wasm { file: file.into() },
                ..Default::default()
            },
        };
        let world = test_app().world;
        for bad in [
            "..\\x.wasm",
            "../x.wasm",
            "sub/../../x.wasm",
            "\\\\host\\share\\x.wasm",
            "//host/share/x.wasm",
            "\\\\?\\C:\\x.wasm",
            "C:\\x.wasm",
            "C:x.wasm",
            "/etc/x.wasm",
            "\\x.wasm",
            "x.wasm:stream",
            "... /x.wasm",
            "",
        ] {
            assert!(build::module_path(&dir, bad).is_none(), "{bad:?} was accepted");
            let w = build::widget_for_test("sneaky", None, &[mk(bad)]);
            assert!(w.title(&world).starts_with('⚠'), "{bad:?} mounted a plugin: {}", w.title(&world));
        }
        // A plain relative path still mounts, in or under the plugin folder.
        for good in ["plugin.wasm", "bin/plugin.wasm", "bin\\plugin.wasm"] {
            let p = build::module_path(&dir, good).expect(good);
            assert!(p.starts_with(&dir), "{p:?}");
            let w = build::widget_for_test("sneaky", None, &[mk(good)]);
            assert!(!w.title(&world).starts_with('⚠'), "{good:?} was refused");
        }
    }

    /// The hook `ratatui::init()` installed restored the terminal on a panic in
    /// ANY thread, so a scan or probe that died took raw mode away while the loop
    /// kept painting. Only the UI thread's panic may restore; a worker's is kept
    /// for the loop to report.
    #[test]
    fn only_the_ui_threads_panic_restores_the_terminal() {
        assert_eq!(on_panic(true, true), OnPanic::RestoreAndReport);
        assert_eq!(on_panic(true, false), OnPanic::RestoreAndReport);
        assert_eq!(on_panic(false, true), OnPanic::Keep, "a worker must not tear the TUI down under the loop");
        assert_eq!(on_panic(false, false), OnPanic::Report);
    }

    fn exploding_scan() -> Vec<houston_core::model::Mission> {
        panic!("scanner exploded")
    }

    /// A scan that panicked dropped its sender without a word: the loop never
    /// heard back and the list said "scanning…" forever.
    #[test]
    fn a_scan_that_panics_ends_in_a_visible_error() {
        let mut app = demo_app(Config::default());
        app.world.scanning = true;
        let (tx, rx) = mpsc::channel();
        spawn_scan(&tx, exploding_scan);
        let msg = rx.recv_timeout(Duration::from_secs(10)).expect("a dead scan must still report back");
        apply_bg(&mut app, msg);
        assert!(!app.world.scanning, "still 'scanning…' after the scan died");
        assert!(app.world.scan_error.as_deref().unwrap_or("").contains("scanner exploded"));
        let buf = render_snapshot(&mut app, 100, 20);
        let text: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("scan failed"), "{text}");
        assert!(!text.contains("scanning"), "{text}");
    }

    fn fresh_scan() -> Vec<houston_core::model::Mission> {
        let mut out = vec![houston_core::model::Mission {
            id: "fresh".into(),
            project: "demo".into(),
            title: "the chat that just ran".into(),
            ..Default::default()
        }];
        for i in 0..5 {
            out.push(houston_core::model::Mission {
                id: format!("s{i}"),
                project: "demo".into(),
                title: format!("demo {i}"),
                ..Default::default()
            });
        }
        out
    }

    /// The chat list was scanned once, at start: a chat created by a resume or
    /// launch never appeared. Returning from a session rescans, `R` rescans, and
    /// the cursor stays on the same CHAT — not the same row, which the new chat
    /// at the top would otherwise shift onto something else.
    #[test]
    fn the_chat_list_is_rescanned_after_a_session_and_keeps_the_selection() {
        let mut app = demo_app(Config::default());
        app.scanner = fresh_scan;
        let before = app.world.selected().expect("demo missions").id.clone();
        let (tx, rx) = mpsc::channel();

        after_session(&mut app);
        service_requests(&mut app, &tx);
        let msg = rx.recv_timeout(Duration::from_secs(10)).expect("returning from a session must rescan");
        apply_bg(&mut app, msg);
        assert!(app.world.missions.iter().any(|m| m.id == "fresh"), "the new chat is listed");
        assert_eq!(app.world.selected().unwrap().id, before, "the cursor moved to another chat");

        // And on demand.
        normal_key(&mut app, KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE));
        service_requests(&mut app, &tx);
        assert!(rx.recv_timeout(Duration::from_secs(10)).is_ok(), "R did not rescan");
    }

    #[test]
    fn default_config_is_single_tab() {
        let app = test_app();
        // One VIEW from the config, plus Houston's own Settings tab, which is
        // always there and is not one of the config's.
        assert_eq!(app.view_tabs().len(), 1);
        assert_eq!(app.tabs.len(), 2);
        assert!(app.tabs.iter().filter(|t| t.synthetic).count() == 1);
        assert_eq!(app.active, 0);
    }

    #[test]
    fn basics_has_two_tabs_and_switch_preserves_state() {
        let mut app = app_with(Config::basics());
        assert_eq!(app.view_tabs().len(), 3, "three configured views");
        assert_eq!(app.tabs.len(), 4, "plus Settings");
        assert_eq!(app.tabs[0].name, "Missions");
        // The live Missions tab has the batteries layout (filters+quota, etc.).
        let missions_panes = app.panes;
        assert!(missions_panes >= 4);

        // Switch to Focus: live fields now describe the Focus tab (2 panes).
        app.next_tab();
        assert_eq!(app.active, 1);
        assert_eq!(app.panes, 2);
        let mut ids = Vec::new();
        widget_ids(&app.root, &mut ids);
        assert_eq!(ids, vec!["missions", "preview"]);

        // Switching back restores the Missions tab's pane count intact.
        app.prev_tab();
        assert_eq!(app.active, 0);
        assert_eq!(app.panes, missions_panes);
    }

    /// Houston's own tab: reachable with `0`, never by cycling the views, and
    /// never written into the user's config. The last part is the one that would
    /// hurt quietly — persisting it would invent a tab they never asked for and,
    /// on a default config, flip `persist` into its multi-tab branch.
    /// Enter is claimed by the focused pane before the app's default.
    ///
    /// The bug this pins: the Settings pane advertises `↵ change`, but Enter is a
    /// global key that `on_key` never sees — so pressing it in Settings queued a
    /// RESUME of whatever chat the missions list had selected. Only the space bar
    /// worked, and the footer said otherwise.
    #[test]
    fn enter_goes_to_the_pane_that_claims_it_before_resuming_a_chat() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let mut app = demo_app(Config::basics());

        // On a missions pane, Enter still resumes — the settled one-keystroke rule.
        assert_eq!(app.focused_widget_id().as_deref(), Some("missions"));
        normal_key(&mut app, enter);
        assert!(matches!(app.pending, Some(Action::Resume { .. })), "missions must still resume on Enter");
        app.pending = None;

        // On the Settings tab, Enter belongs to the pane and queues nothing.
        normal_key(&mut app, KeyEvent::new(KeyCode::Char('0'), KeyModifiers::NONE));
        assert_eq!(app.focused_widget_id().as_deref(), Some("settings"));
        normal_key(&mut app, enter);
        assert!(app.pending.is_none(), "Enter in Settings must not resume a chat");
    }

    #[test]
    fn the_settings_tab_is_houstons_own_and_stays_out_of_the_config() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let key = |c: char| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        let mut app = app_with(Config::basics());
        let settings = app.tabs.iter().position(|t| t.synthetic).expect("always present");

        // `0` gets there; the digits that select views never do.
        normal_key(&mut app, key('0'));
        assert_eq!(app.active, settings);
        for d in ['1', '2', '3', '4'] {
            normal_key(&mut app, key(d));
            assert_ne!(app.active, settings, "digit {d} selected the Settings tab");
        }

        // Cycling stays among the views, however long you press it.
        for _ in 0..8 {
            normal_key(&mut app, key(']'));
            assert_ne!(app.active, settings, "] cycled into Settings");
        }
        // …but cycling FROM Settings re-enters the views rather than sticking.
        normal_key(&mut app, key('0'));
        assert_eq!(app.active, settings);
        normal_key(&mut app, key(']'));
        assert_ne!(app.active, settings);

        // Persisting from inside Settings writes only the configured tabs.
        normal_key(&mut app, key('0'));
        app.dirty = true;
        app.persist();
        let names: Vec<&str> = app.cfg.tabs.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["Missions", "Focus", "Accounts"], "Settings must not appear in the config");

        // And on a single-view config, persisting still takes the single-tab
        // branch: `tabs` cleared, the layout written to `layout`.
        let mut single = test_app();
        normal_key(&mut single, key('0'));
        single.dirty = true;
        single.persist();
        assert!(single.cfg.tabs.is_empty(), "a one-view config must not grow a tabs array");
    }

    /// The bug this test exists for DESTROYED a real layout, and the screenshot of
    /// it was unmistakable: one pane saying "unknown widget: settings".
    ///
    /// `self.root` holds whichever tab is LIVE, so while Settings is open it holds
    /// the Settings tree. Persisting from there wrote `{"widget":"settings"}` as
    /// the user's entire layout and cleared their tabs, and the next start had
    /// nothing left to draw. The first version of the test above walked this exact
    /// path and asserted only that `tabs` was empty — which was true, and useless.
    #[test]
    fn persisting_from_the_settings_tab_never_overwrites_a_layout() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let key = |c: char| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);

        let widget_ids_of = |node: &houston_core::config::LayoutNode| {
            let mut out = Vec::new();
            fn walk(n: &houston_core::config::LayoutNode, out: &mut Vec<String>) {
                match n {
                    houston_core::config::LayoutNode::Pane { widget, .. } => out.push(widget.clone()),
                    houston_core::config::LayoutNode::Split { children, .. } => {
                        for c in children {
                            walk(&c.node, out);
                        }
                    }
                }
            }
            walk(node, &mut out);
            out
        };

        // One configured view — the shape the damage happened on.
        let mut app = test_app();
        let before = widget_ids_of(&app.cfg.layout);
        assert!(before.contains(&"missions".to_string()), "{before:?}");

        normal_key(&mut app, key('0'));
        assert!(app.tabs[app.active].synthetic, "we are on Settings");
        app.dirty = true;
        app.persist();

        let after = widget_ids_of(&app.cfg.layout);
        assert_eq!(after, before, "the user's layout is untouched by saving from Settings");
        assert!(!after.contains(&"settings".to_string()), "the Settings pane leaked into the layout: {after:?}");

        // Same for a multi-view config: every tab keeps its own tree.
        let mut multi = app_with(Config::basics());
        let names_before: Vec<String> = multi.cfg.tabs.iter().map(|t| t.name.clone()).collect();
        let first_before = widget_ids_of(&multi.cfg.tabs[0].layout);
        normal_key(&mut multi, key('0'));
        multi.dirty = true;
        multi.persist();
        assert_eq!(multi.cfg.tabs.iter().map(|t| t.name.clone()).collect::<Vec<_>>(), names_before);
        assert_eq!(widget_ids_of(&multi.cfg.tabs[0].layout), first_before);
        for t in &multi.cfg.tabs {
            assert!(!widget_ids_of(&t.layout).contains(&"settings".to_string()), "leaked into {}", t.name);
        }
    }

    /// And if a layout DOES name `settings` — a hand edit, or a file written by
    /// the version with the bug above — it must render the real pane rather than
    /// "unknown widget".
    #[test]
    fn a_layout_naming_settings_gets_the_real_pane() {
        let w = build::widget_for_test("settings", None, &[]);
        assert_eq!(w.id(), "settings");
        assert!(!w.title(&test_app().world).starts_with('?'), "not a placeholder");
    }

    #[test]
    fn digit_and_bracket_keys_switch_tabs_only_when_multitab() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = app_with(Config::basics());
        // ']' advances, '[' goes back, digit jumps.
        assert!(!normal_key(&mut app, KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE)));
        assert_eq!(app.active, 1);
        assert!(!normal_key(&mut app, KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE)));
        assert_eq!(app.active, 0);

        // Single-tab: the same keys fall through to the widget (no tab change,
        // and no panic — active stays 0).
        let mut single = test_app();
        let _ = normal_key(&mut single, KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE));
        assert_eq!(single.active, 0);
    }

    // --- ultrawide: `showFrom` ------------------------------------------------

    fn index_of(app: &App, id: &str) -> usize {
        let mut ids = Vec::new();
        widget_ids(&app.root, &mut ids);
        ids.iter().position(|i| i == id).unwrap()
    }

    /// Below `ULTRAWIDE_FROM` the basics Missions tab is the classic three
    /// columns: the accounts pane gets no cells, the screen is NOT compact (a
    /// hidden pane is not a too-small one), and no divider touches it. From the
    /// threshold up it is a fourth column, with a divider you can drag.
    #[test]
    fn the_ultrawide_column_appears_only_when_it_fits() {
        use houston_core::config::ULTRAWIDE_FROM;
        let app = app_with(Config::basics());
        let acc = index_of(&app, "basics:accounts");

        let normal = Rect::new(0, 0, ULTRAWIDE_FROM - 1, 50);
        assert!(!compact(&app, normal), "a hidden pane must not force the compact view");
        let rects = view_rects(&app, normal);
        assert!(rects[acc].is_empty(), "accounts shown below the threshold: {:?}", rects[acc]);
        let preview = rects[index_of(&app, "preview")];
        assert_eq!(preview.x + preview.width, normal.width, "the preview keeps the right edge");
        let mut bs = Vec::new();
        collect_boundaries(&app.root, body_area(normal), &mut Vec::new(), &mut bs);
        assert!(bs.iter().all(|b| b.coord < normal.width - 1), "a divider was offered against the hidden pane");

        let wide = Rect::new(0, 0, ULTRAWIDE_FROM, 50);
        assert!(!compact(&app, wide));
        let rects = view_rects(&app, wide);
        assert_eq!(rects[acc].width, 48);
        assert_eq!(rects[acc].x + rects[acc].width, wide.width, "accounts is the last column");
        let mut bs = Vec::new();
        collect_boundaries(&app.root, body_area(wide), &mut Vec::new(), &mut bs);
        assert!(bs.iter().any(|b| b.coord == rects[acc].x), "no divider before the accounts column");
    }

    /// Tab never lands on a pane the screen hides, and a terminal that shrinks
    /// under a focused ultrawide pane hands focus back to Missions.
    #[test]
    fn focus_skips_and_leaves_a_hidden_pane() {
        use houston_core::config::ULTRAWIDE_FROM;
        let mut app = app_with(Config::basics());
        let acc = index_of(&app, "basics:accounts");
        let missions = index_of(&app, "missions");

        app.fit_to(Rect::new(0, 0, ULTRAWIDE_FROM, 50));
        app.focused = acc;
        app.fit_to(Rect::new(0, 0, ULTRAWIDE_FROM - 40, 50));
        assert_eq!(app.focused, missions, "focus stayed on a pane that is no longer drawn");

        for _ in 0..(app.panes * 2) {
            app.focus_next();
            assert_ne!(app.focused, acc, "Tab reached the hidden pane");
        }
        for _ in 0..(app.panes * 2) {
            app.focus_prev();
            assert_ne!(app.focused, acc, "Shift-Tab reached the hidden pane");
        }

        // Wide again: it is reachable.
        app.fit_to(Rect::new(0, 0, ULTRAWIDE_FROM + 40, 50));
        let reached = (0..app.panes).any(|_| {
            app.focus_next();
            app.focused == acc
        });
        assert!(reached, "the ultrawide column cannot be focused even when shown");
    }

    /// Persist rebuilds the layout from the live tree on every save, including
    /// the one a border drag triggers. `showFrom` has to survive that, or the
    /// first resize deletes the ultrawide column from the config.
    #[test]
    fn show_from_survives_a_save() {
        use houston_core::config::{LayoutNode, ULTRAWIDE_FROM};
        let app = app_with(Config::basics());
        let back = build::to_layout(&app.root);
        let LayoutNode::Split { children, .. } = back else { panic!("shape changed") };
        assert_eq!(children.last().unwrap().show_from, Some(ULTRAWIDE_FROM));
        assert!(children[..children.len() - 1].iter().all(|c| c.show_from.is_none()));
    }

    /// The whole screen at ultrawide sizes: nothing panics, the accounts column
    /// is drawn, and the header still names every tab.
    #[test]
    fn ultrawide_screens_render() {
        for (w, h) in [(260u16, 40u16), (400, 70), (560, 75), (1000, 60)] {
            let mut app = demo_app(Config::basics());
            let buf = render_snapshot(&mut app, w, h);
            let row = |y: u16| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>();
            assert!(row(1).contains("Accounts"), "{w}x{h}: no accounts column: {}", row(1).trim_end());
            assert!(row(0).contains("Focus"), "{w}x{h}: header lost a tab");
        }
    }

    // --- mouse ---------------------------------------------------------------

    const SCREEN: Rect = Rect { x: 0, y: 0, width: 160, height: 50 };

    fn mouse(app: &mut App, kind: MouseEventKind, x: u16, y: u16) -> Option<Action> {
        let rects = view_rects(app, SCREEN);
        let ev = ratatui::crossterm::event::MouseEvent { kind, column: x, row: y, modifiers: KeyModifiers::NONE };
        handle_mouse(app, ev, SCREEN, &rects)
    }
    fn left(app: &mut App, x: u16, y: u16) -> Option<Action> {
        mouse(app, MouseEventKind::Down(MouseButton::Left), x, y)
    }

    /// Where `title` is listed in the open palette: the screen row of its entry.
    fn palette_row_of(app: &App, title: &str) -> u16 {
        let matches = shell::palette_matches(app);
        let i = matches.iter().position(|c| c.title == title).unwrap_or_else(|| panic!("{title:?} not in the palette"));
        let g = shell::palette_geo(app, body_area(SCREEN), matches.len());
        assert!(i >= g.start && i < g.start + g.shown, "{title:?} is not on screen");
        g.inner.y + shell::PALETTE_FIRST_ROW + (i - g.start) as u16
    }

    #[test]
    fn the_palette_runs_what_is_clicked_scrolls_and_closes_outside() {
        let mut app = test_app();
        let before = app.focused;
        open_palette(&mut app);
        let g = shell::palette_geo(&app, body_area(SCREEN), shell::palette_matches(&app).len());

        mouse(&mut app, MouseEventKind::ScrollDown, g.inner.x, g.inner.y);
        mouse(&mut app, MouseEventKind::ScrollDown, g.inner.x, g.inner.y);
        assert_eq!(app.pal_sel, 2, "the wheel does not move the selection");

        let y = palette_row_of(&app, "next pane");
        left(&mut app, g.inner.x + 2, y);
        assert!(!app.pal, "the palette stayed open after a click on an entry");
        assert_ne!(app.focused, before, "clicking 'next pane' did not run it");

        open_palette(&mut app);
        left(&mut app, 0, SCREEN.height - 3);
        assert!(!app.pal, "a click outside the palette did not close it");
    }

    #[test]
    fn quit_clicked_in_the_palette_asks_the_loop_to_quit() {
        let mut app = test_app();
        open_palette(&mut app);
        let y = palette_row_of(&app, "quit");
        let x = shell::palette_geo(&app, body_area(SCREEN), shell::palette_matches(&app).len()).inner.x + 2;
        left(&mut app, x, y);
        assert!(app.quit);
    }

    #[test]
    fn a_help_line_runs_its_command_and_the_wheel_scrolls() {
        let mut app = test_app();
        app.help = true;
        let (_, inner) = shell::help_geo(&app, body_area(SCREEN));
        let line = (0..shell::help_line_count(&app))
            .find(|i| shell::help_command_at(&app, *i).is_some_and(|c| c.title == "command palette"))
            .unwrap();
        left(&mut app, inner.x + 1, inner.y + line as u16);
        assert!(!app.help && app.pal, "clicking the palette line in the help did not open the palette");

        app.pal = false;
        app.help = true;
        app.help_scroll = 0;
        mouse(&mut app, MouseEventKind::ScrollDown, inner.x, inner.y);
        assert_eq!(app.help_scroll, 3);
        left(&mut app, 0, SCREEN.height - 3);
        assert!(!app.help, "a click outside the help did not close it");
    }

    fn with_conflict(app: &mut App, name: &str) {
        app.conflict = Some(Conflict {
            id: "s1".into(),
            cwd: "C:/w".into(),
            path: "C:/w/s1.jsonl".into(),
            prefs: Default::default(),
            live: houston_core::agents::Live { name: name.into(), pid: 42, status: "busy".into(), ..Default::default() },
            age_secs: 3,
        });
    }

    /// Each choice of the "already open" prompt is clickable, in both the full
    /// and the compact form, and a click outside is the harmless one: cancel.
    #[test]
    fn the_conflict_choices_are_clickable() {
        for (name, screen) in [("my chat", SCREEN), ("", SCREEN), ("x", Rect::new(0, 0, 50, 11))] {
            let full = screen;
            let click = |app: &mut App, code: KeyCode| {
                let (_, targets) = shell::conflict_geo(app, body_area(full));
                let (r, _) = targets.iter().find(|(_, k)| *k == code).copied().unwrap();
                let rects = view_rects(app, full);
                let ev = ratatui::crossterm::event::MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left), column: r.x, row: r.y, modifiers: KeyModifiers::NONE,
                };
                handle_mouse(app, ev, full, &rects);
            };
            let mut app = test_app();
            with_conflict(&mut app, name);
            click(&mut app, KeyCode::Char('f'));
            assert!(app.conflict.is_none());
            assert!(matches!(&app.pending, Some(Action::Resume { prefs, .. }) if prefs.fork), "{name:?}: f did not fork");

            let mut app = test_app();
            with_conflict(&mut app, name);
            click(&mut app, KeyCode::Enter);
            assert!(matches!(&app.pending, Some(Action::Resume { prefs, .. }) if !prefs.fork), "{name:?}: enter did not attach");

            let mut app = test_app();
            with_conflict(&mut app, name);
            click(&mut app, KeyCode::Esc);
            assert!(app.conflict.is_none() && app.pending.is_none(), "{name:?}: esc did not cancel");
        }
        let mut app = test_app();
        with_conflict(&mut app, "x");
        left(&mut app, 0, SCREEN.height - 3);
        assert!(app.conflict.is_none() && app.pending.is_none(), "a click outside did something other than cancel");
    }

    /// First click selects a field, a second click on it changes it, the wheel
    /// moves, and a click outside closes.
    #[test]
    fn the_options_overlay_takes_clicks_and_the_wheel() {
        let mut app = demo_app(Config::basics());
        app.begin_options();
        let body = body_area(SCREEN);
        let row_y = |app: &App, field: usize| {
            let o = app.opts.as_ref().unwrap();
            let (_, inner, scroll) = options::geo(body, o);
            (0..inner.height).map(|dy| inner.y + dy).find(|y| options::field_at(body, o, *y) == Some(field)).unwrap_or_else(|| {
                panic!("field {field} not on screen (scroll {scroll})")
            })
        };
        let x = options::geo(body, app.opts.as_ref().unwrap()).1.x + 2;

        let y = row_y(&app, 2);
        left(&mut app, x, y);
        assert_eq!(app.opts.as_ref().unwrap().row, 2, "a click did not select the field");
        let before = format!("{:?}", app.opts.as_ref().unwrap().prefs);
        left(&mut app, x, y);
        assert_ne!(format!("{:?}", app.opts.as_ref().unwrap().prefs), before, "a second click did not change the field");

        mouse(&mut app, MouseEventKind::ScrollDown, x, y);
        assert_eq!(app.opts.as_ref().unwrap().row, 3);

        left(&mut app, 0, SCREEN.height - 3);
        assert!(app.opts.is_none(), "a click outside did not close the overlay");
    }

    /// Mid-typing, a click must not throw the half-typed value away.
    #[test]
    fn a_click_leaves_a_value_being_typed_alone() {
        let mut app = demo_app(Config::basics());
        app.begin_options();
        app.opts.as_mut().unwrap().editing = Some("half".into());
        left(&mut app, 0, SCREEN.height - 3);
        assert_eq!(app.opts.as_ref().and_then(|o| o.editing.clone()).as_deref(), Some("half"));
    }

    #[test]
    fn footer_hints_are_clickable_and_a_status_is_dismissed_by_a_click() {
        let mut app = test_app();
        let text: String = footer_items(&app, SCREEN).into_iter().map(|(t, _)| t).collect();
        // Same line as before the footer became clickable: the hint-flagged
        // commands, "label title", joined by " · ".
        let expected = app
            .registry()
            .into_iter()
            .filter(|c| c.hint)
            .map(|c| format!("{} {}", c.label, c.title))
            .collect::<Vec<_>>()
            .join(" · ");
        assert_eq!(text, expected, "the footer text changed");
        let x = text.find("? help").unwrap() as u16 + 1;
        left(&mut app, x, SCREEN.height - 1);
        assert!(app.help, "clicking '? help' in the footer did not open the help");

        app.help = false;
        app.world.status = "exported → somewhere".into();
        left(&mut app, 2, SCREEN.height - 1);
        assert!(app.world.status.is_empty(), "clicking the status line did not dismiss it");
        assert!(!app.help && !app.pal, "a click on the status ran something");
    }

    /// A right click on a chat selects it and opens its actions: the main one
    /// first, then the chat's own commands, never plain navigation.
    #[test]
    fn a_right_click_opens_the_panes_actions() {
        let mut app = demo_app(Config::basics());
        let missions = index_of(&app, "missions");
        let r = inner(view_rects(&app, SCREEN)[missions]);
        app.world.cursor = 0;
        mouse(&mut app, MouseEventKind::Down(MouseButton::Right), r.x + 3, r.y + 2);
        assert_eq!(app.focused, missions);
        assert_eq!(app.world.cursor, 2, "the right click did not select the row under it");
        assert!(app.pal && app.pal_context, "no context menu");
        let titles: Vec<String> = shell::palette_matches(&app).into_iter().map(|c| c.title).collect();
        assert_eq!(titles.first().map(String::as_str), Some("resume selected chat"), "{titles:?}");
        assert!(titles.iter().any(|t| t == "pin / unpin"), "{titles:?}");
        assert!(!titles.iter().any(|t| t == "move up" || t == "quit"), "navigation or globals in a context menu: {titles:?}");

        // Esc closes it, and the next `:` is the full palette again.
        palette_key(&mut app, key(KeyCode::Esc));
        open_palette(&mut app);
        assert!(!app.pal_context);
        assert!(shell::palette_matches(&app).iter().any(|c| c.title == "quit"));
    }

    #[test]
    fn a_double_click_on_a_title_bar_maximizes_and_restores() {
        let mut app = test_app();
        let missions = index_of(&app, "missions");
        let r = view_rects(&app, SCREEN)[missions];
        left(&mut app, r.x + 5, r.y);
        assert!(!app.maximized, "one click maximized");
        left(&mut app, r.x + 5, r.y);
        assert!(app.maximized, "a double click on the title did not maximize");
        let r = view_rects(&app, SCREEN)[missions];
        left(&mut app, r.x + 5, r.y);
        left(&mut app, r.x + 5, r.y);
        assert!(!app.maximized, "a second double click did not restore");
    }

    /// The overlays at many sizes. Each renderer asserts (debug builds) that its
    /// shared geometry function agrees with what it drew — this is what runs
    /// those assertions across the awkward sizes.
    #[test]
    fn overlay_geometry_matches_the_drawing_at_every_size() {
        for (w, h) in [(20u16, 6u16), (40, 12), (59, 11), (60, 12), (79, 17), (80, 18), (120, 40), (300, 80)] {
            let mut app = demo_app(Config::basics());
            open_palette(&mut app);
            render_snapshot(&mut app, w, h);
            app.pal = false;
            app.help = true;
            render_snapshot(&mut app, w, h);
            app.help = false;
            with_conflict(&mut app, "name");
            render_snapshot(&mut app, w, h);
            app.conflict = None;
            app.begin_options();
            render_snapshot(&mut app, w, h);
        }
    }
}
