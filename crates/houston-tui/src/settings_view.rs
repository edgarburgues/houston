//! The Settings tab — Houston's own, reached with `0`.
//!
//! It is not a plugin and not a view of your chats, which is why it sits on the
//! right of the bar rather than among the numbered views.
//!
//! Two kinds of row, and the difference is deliberate:
//!
//! - **Settings** come from `settings_schema::ENTRIES` and are editable. The
//!   schema says how (flag, vocabulary, text, action) and **who writes them**, so
//!   this file never touches a file another module owns: account values go through
//!   `policy::set_everywhere`, the status line through `claude_settings`, hooks
//!   through `hooks`, and Houston's own config through a request `App` applies.
//! - **Facts** are read-only: data-link health, policy drift, how much history
//!   sits past Claude's retention. A row that looked editable and silently was not
//!   would be worse than a row that says it only reports.
//!
//! Account settings are written to EVERY account, because "the same everywhere" is
//! the whole reason Houston manages a fleet — a value that drifts between accounts
//! is the bug this screen exists to prevent.
//!
//! Undo (`u`) restores the previous value of the last account-scope write. It is
//! the safety net where Houston does not own the schema: Claude parses these files
//! at startup, and a value it dislikes should cost one keystroke to take back.

use crate::world::{ConfigRequest, World};
use crate::Widget;
use houston_core::settings_schema::{self as schema, Kind, Owner, Scope};
use houston_core::{accounts::Account, claude_settings as cs, hooks, policy, segments};
use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
    Frame,
};
use serde_json::Value;
use std::time::{Duration, Instant};

/// How long a gathered snapshot is reused. The reads are local, but this pane
/// redraws on every keystroke and there is no reason to re-read the fleet's
/// settings sixty times a second.
const REFRESH: Duration = Duration::from_secs(5);

/// How long the history figure is reused. It walks every project of every
/// account, and it answers a question about days, not seconds.
const HISTORY_REFRESH: Duration = Duration::from_secs(120);

/// Ten years. What "keep my history" means in a setting that only takes days.
const KEEP_FOREVER_DAYS: i64 = 3650;

enum Row {
    Section(String),
    /// An editable row from the schema.
    Setting {
        entry: &'static schema::Entry,
        /// Rendered value, already reflecting disagreement across accounts.
        shown: String,
        /// The accounts do not agree, so any edit here will align them.
        mixed: bool,
    },
    /// Read-only.
    Fact {
        label: String,
        value: String,
        note: String,
        warn: bool,
    },
}

#[derive(Default)]
pub struct SettingsWidget {
    rows: Vec<Row>,
    at: Option<Instant>,
    cursor: usize,
    offset: usize,
    /// Text buffer while typing a value.
    editing: Option<String>,
    /// (key, value before the write) for account-scope changes, newest last.
    /// For `u`, most recent last. See [`UndoStep`].
    undo: Vec<UndoStep>,
    /// What the last action did, shown in the pane rather than the footer so it
    /// survives the next keystroke.
    said: String,
    /// A config change staged during a keypress, handed to `World` on the way out
    /// of `on_key` (the only place a widget can reach it).
    pending_config: Option<ConfigRequest>,
    /// A gather running on a background thread.
    inflight: Option<std::sync::mpsc::Receiver<Snapshot>>,
    /// Set when something was written while `inflight` ran: its answer may
    /// predate the write, so another read follows it.
    stale_inflight: bool,
    /// The last history walk: (figure, retention days it was measured
    /// against, when).
    history: Option<(cs::History, i64, Instant)>,
}

impl SettingsWidget {
    fn accounts(&self, world: &World) -> Vec<Account> {
        if world.accounts.is_empty() {
            houston_core::accounts::load().unwrap_or_default()
        } else {
            world.accounts.clone()
        }
    }

    /// The fleet's value for a key: `None` when unset everywhere, plus whether the
    /// accounts disagree.
    fn fleet_value(accs: &[Account], key: &str) -> (Option<Value>, bool) {
        let first = accs.first().and_then(|a| policy::get(a, key));
        let mixed = !policy::agrees(accs, key);
        (first, mixed)
    }

    fn shown_value(entry: &schema::Entry, v: Option<&Value>, houston_theme: &str) -> String {
        match (&entry.kind, entry.scope) {
            (Kind::Action(label), _) => (*label).to_string(),
            (_, Scope::Houston) => houston_theme.to_string(),
            (Kind::Flag, _) => match v {
                Some(Value::Bool(true)) => "on".into(),
                Some(Value::Bool(false)) => "off".into(),
                Some(other) => other.to_string(),
                None => "—".into(),
            },
            (_, _) => match v {
                Some(Value::String(s)) if s.is_empty() => "—".into(),
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => "—".into(),
            },
        }
    }

    /// Gather synchronously, on the calling thread. Tests use it; the pane itself
    /// goes through `spawn_gather`.
    #[cfg(test)]
    fn gather(&mut self, world: &World) {
        let snap = collect(self.accounts(world), world.theme_preset, None);
        self.apply(snap);
    }

    /// Start a gather on a background thread.
    ///
    /// It used to run in `post_render`, on the UI thread, every 5 s: the config,
    /// every schema key of every account's settings file, the hooks, the data
    /// links — and `claude_settings::history`, which walks every project of every
    /// account. On a large history or a slow disk that is a visible stutter every
    /// five seconds, on a screen the user is typing into. Decision: ALL of it
    /// moves off the UI thread (the reads are cheap individually, but none of
    /// them is the render's business), and the history walk — the only one whose
    /// cost grows without bound — is additionally reused for `HISTORY_REFRESH`
    /// instead of being repeated every 5 s. `r` forces both.
    fn spawn_gather(&mut self, world: &World) {
        let accs = self.accounts(world);
        let preset = world.theme_preset;
        let history = self
            .history
            .as_ref()
            .filter(|(_, _, at)| at.elapsed() < HISTORY_REFRESH)
            .map(|(h, days, _)| (h.clone(), *days));
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(collect(accs, preset, history));
        });
        self.inflight = Some(rx);
    }

    /// Take a finished background gather, if there is one. Never blocks.
    fn poll_gather(&mut self) {
        let Some(rx) = &self.inflight else { return };
        match rx.try_recv() {
            Ok(snap) => {
                self.inflight = None;
                let stale = std::mem::take(&mut self.stale_inflight);
                self.apply(snap);
                if stale {
                    // Something was written while this gather was running, so it
                    // may predate the write: read again rather than show it as
                    // current for the next five seconds.
                    self.at = None;
                }
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.inflight = None;
                self.said = "could not read the settings (the reader stopped)".into();
                self.at = Some(Instant::now());
            }
        }
    }

    fn apply(&mut self, snap: Snapshot) {
        self.rows = snap.rows;
        if snap.history_fresh || self.history.is_none() {
            self.history = Some((snap.history.0, snap.history.1, Instant::now()));
        }
        self.at = Some(Instant::now());
        self.clamp_cursor();
    }

    /// Ask for a re-read, so a row shows what is now on disk.
    fn invalidate(&mut self) {
        self.at = None;
        if self.inflight.is_some() {
            self.stale_inflight = true;
        }
    }

    fn clamp_cursor(&mut self) {
        let last = self.rows.len().saturating_sub(1);
        self.cursor = self.cursor.min(last);
        // Landing on a heading would make `enter` do nothing with no explanation.
        if matches!(self.rows.get(self.cursor), Some(Row::Section(_))) {
            self.move_cursor(1);
        }
    }

    /// Move, skipping headings so every stop is something you can act on.
    fn move_cursor(&mut self, delta: i32) {
        if self.rows.is_empty() {
            return;
        }
        let last = self.rows.len() as i32 - 1;
        let mut i = (self.cursor as i32 + delta).clamp(0, last);
        let step = if delta >= 0 { 1 } else { -1 };
        while matches!(self.rows.get(i as usize), Some(Row::Section(_))) {
            let next = i + step;
            if next < 0 || next > last {
                break;
            }
            i = next;
        }
        if !matches!(self.rows.get(i as usize), Some(Row::Section(_))) {
            self.cursor = i as usize;
        }
    }

    fn focused(&self) -> Option<(&'static schema::Entry, bool)> {
        match self.rows.get(self.cursor) {
            Some(Row::Setting { entry, mixed, .. }) => Some((entry, *mixed)),
            _ => None,
        }
    }

    /// Apply a value to every account, remembering the previous one for `u`.
    fn write_fleet(&mut self, world: &World, key: &'static str, value: Option<Value>) {
        let accs = self.accounts(world);
        let before: Vec<(String, Option<Value>)> =
            accs.iter().map(|a| (a.id.clone(), policy::get(a, key))).collect();
        let res = policy::set_everywhere(&accs, key, value.as_ref());
        let failed: Vec<String> = res
            .iter()
            .filter_map(|(id, r)| r.as_ref().err().map(|e| format!("account-{id}: {e}")))
            .collect();
        if failed.is_empty() {
            self.undo.push((key, before));
            let what = value.as_ref().map(trim_value).unwrap_or_else(|| "unset".into());
            self.said = format!("{key} → {what} in {} accounts · u undoes", accs.len());
        } else {
            self.said = failed.join(" · ");
        }
        self.invalidate(); // re-read, so the row shows what is now on disk
    }

    fn act(&mut self, world: &World, entry: &'static schema::Entry) {
        let accs = self.accounts(world);
        match (entry.owner, entry.key) {
            (Owner::Hooks, _) => {
                // Toggle: if every account has them, remove; otherwise install.
                let all = !accs.is_empty()
                    && accs.iter().all(|a| hooks::SPECS.iter().all(|s| hooks::state_of(a, s) == hooks::State::Ours));
                let rep = if all { hooks::uninstall(&accs) } else { hooks::install(&accs) };
                self.said = if rep.changed.is_empty() && rep.left_alone.is_empty() {
                    "hooks: nothing to change".into()
                } else {
                    format!(
                        "hooks: {} change(s){}",
                        rep.changed.len(),
                        if rep.left_alone.is_empty() { String::new() } else { format!(", {} left alone", rep.left_alone.len()) }
                    )
                };
            }
            (Owner::ClaudeSettings, "statusLine") => {
                let mut done = 0;
                let mut notes = Vec::new();
                for a in &accs {
                    match cs::ensure_statusline(a) {
                        Ok(Some(_)) => done += 1,
                        Ok(None) => {}
                        Err(e) => notes.push(format!("account-{}: {e}", a.id)),
                    }
                }
                self.said = if notes.is_empty() {
                    format!("status line: {done} account(s) changed")
                } else {
                    notes.join(" · ")
                };
            }
            (Owner::ClaudeSettings, "cleanupPeriodDays") => {
                // Explicit, and only ever from this keypress: Houston never
                // changes retention on its own (Phase 0.3). Pressing it again puts
                // it back to Claude's default, so the action is reversible.
                let r = cs::retention(&accs);
                // An explicit value that is NOT the one this key writes is
                // somebody's decision, and a two-state toggle has no business
                // overwriting it. `houston retention --keep 1000` had written
                // exactly that in four config dirs; this row counted it as "not
                // kept", so one Enter replaced it with 3650 and a second
                // dropped the key entirely — 1000 days of history down to
                // Claude's 30, in two keystrokes and no confirmation.
                if r.explicit && r.days != KEEP_FOREVER_DAYS {
                    self.said = format!(
                        "retention is already set to {} days; leaving it alone.                          `houston retention --keep <days>` changes it",
                        r.days
                    );
                    self.invalidate();
                    return;
                }
                let target = if r.explicit { None } else { Some(KEEP_FOREVER_DAYS) };
                let res = cs::set_cleanup_period(&accs, target);
                let bad: Vec<String> = res.iter().filter_map(|(id, r)| r.as_ref().err().map(|e| format!("{id}: {e}"))).collect();
                self.said = if bad.is_empty() {
                    // `res.len()`, not `accs.len()`: the write spans the same set
                    // the report folds — the accounts AND `~/.claude` when that
                    // holds transcripts of its own — so the accounts list names
                    // fewer dirs than were actually written. Measured rather
                    // than re-derived.
                    match target {
                        Some(d) => format!("history kept for {d} days in {} config dirs", res.len()),
                        None => format!("retention back to Claude's default in {} config dirs", res.len()),
                    }
                } else {
                    bad.join(" · ")
                };
            }
            _ => self.said = format!("{} has no action", entry.key),
        }
        self.invalidate();
    }

    /// `enter`: cycle, toggle, run, or start typing.
    fn primary(&mut self, world: &World) {
        let Some((entry, _)) = self.focused() else { return };
        match (&entry.kind, entry.scope) {
            (Kind::Action(_), _) => self.act(world, entry),
            (Kind::Choice(vals), Scope::Houston) => {
                // Houston's palette: the presets, applied by App — and read
                // from App's config, not from the file, which lags behind it.
                let now = world.theme_preset;
                let i = vals.iter().position(|v| *v == now).unwrap_or(0);
                let next = vals[(i + 1) % vals.len()];
                self.pending_config = Some(ConfigRequest::ThemePreset(next));
                self.said = format!("Houston colour → {next}");
                self.invalidate();
            }
            (Kind::Choice(vals), Scope::Fleet) => {
                let accs = self.accounts(world);
                let cur = accs
                    .first()
                    .and_then(|a| policy::get(a, entry.key))
                    .and_then(|v| v.as_str().map(|s| s.to_string()))
                    .unwrap_or_default();
                let i = vals.iter().position(|v| **v == cur).unwrap_or(0);
                let next = vals[(i + 1) % vals.len()];
                let value = (!next.is_empty()).then(|| Value::from(next));
                self.write_fleet(world, entry.key, value);
            }
            (Kind::Flag, _) => {
                let accs = self.accounts(world);
                let on = accs.first().and_then(|a| policy::get(a, entry.key)).and_then(|v| v.as_bool()).unwrap_or(false);
                self.write_fleet(world, entry.key, Some(Value::from(!on)));
            }
            (Kind::Text, _) | (Kind::Number, _) => self.begin_edit(world),
        }
    }

    fn begin_edit(&mut self, world: &World) {
        let Some((entry, _)) = self.focused() else { return };
        if matches!(entry.kind, Kind::Action(_)) || entry.scope == Scope::Houston {
            self.said = "this row is not typed in".into();
            return;
        }
        let accs = self.accounts(world);
        let seed = accs
            .first()
            .and_then(|a| policy::get(a, entry.key))
            .map(|v| v.as_str().map(|s| s.to_string()).unwrap_or_else(|| trim_value(&v)))
            .unwrap_or_default();
        self.editing = Some(seed);
    }

    fn commit_edit(&mut self, world: &World, text: String) {
        let Some((entry, _)) = self.focused() else { return };
        let t = text.trim().to_string();
        let value = if t.is_empty() {
            None
        } else if matches!(entry.kind, Kind::Number) {
            match t.parse::<i64>() {
                Ok(n) => Some(Value::from(n)),
                Err(_) => {
                    self.said = format!("{t:?} is not a whole number");
                    return;
                }
            }
        } else {
            Some(Value::from(t))
        };
        self.write_fleet(world, entry.key, value);
    }

    fn undo_last(&mut self, world: &World) {
        let Some((key, before)) = self.undo.pop() else {
            self.said = "nothing to undo".into();
            return;
        };
        let accs = self.accounts(world);
        // Each account gets its OWN previous value back. And the results are
        // collected, not `let _ =`: an undo that failed used to still announce
        // the value was restored, which is the one thing an undo must not do.
        let mut failed: Vec<String> = Vec::new();
        let mut done = 0;
        for (id, prev) in &before {
            let Some(a) = accs.iter().find(|a| &a.id == id) else {
                failed.push(format!("account-{id}: gone since the change"));
                continue;
            };
            for (id, r) in policy::set_everywhere(std::slice::from_ref(a), key, prev.as_ref()) {
                match r {
                    Ok(_) => done += 1,
                    Err(e) => failed.push(format!("account-{id}: {e}")),
                }
            }
        }
        self.said = if !failed.is_empty() {
            failed.join(" · ")
        } else {
            // Only claim a single value when every account really had it; a
            // `(differs)` key went back to several, and saying otherwise would
            // misdescribe what is now on disk.
            let what = match before.split_first() {
                Some(((_, first), rest)) if rest.iter().all(|(_, v)| v == first) => {
                    first.as_ref().map(trim_value).unwrap_or_else(|| "unset".into())
                }
                _ => "its previous per-account values".into(),
            };
            format!("{key} back to {what} in {done} accounts")
        };
        self.invalidate();
    }
}

/// What one gather produced. Built off the UI thread, so it owns everything.
struct Snapshot {
    rows: Vec<Row>,
    /// The history figure the rows were built from, and the retention period
    /// it was measured against.
    history: (cs::History, i64),
    /// Whether `history` was walked now, rather than reused from the caller.
    history_fresh: bool,
}

/// Read everything the pane shows. Pure with respect to the widget, so it can
/// run on a thread. `history` is a recent walk to reuse — taken only if it was
/// measured against the same retention period.
fn collect(accs: Vec<Account>, preset: &'static str, history: Option<(cs::History, i64)>) -> Snapshot {
    // Segments are config, but read-only and reported only: reading the file
    // here (off the UI thread) is fine. The THEME is not read from disk — it
    // comes from `App.cfg` through `preset`.
    let cfg = houston_core::config::Config::load();
    let mut rows = Vec::new();
    let mut scope_shown: Option<Scope> = None;
    for entry in schema::ENTRIES {
        if scope_shown != Some(entry.scope) {
            rows.push(Row::Section(
                match entry.scope {
                    Scope::Houston => "HOUSTON",
                    Scope::Fleet => "EVERY ACCOUNT",
                }
                .into(),
            ));
            scope_shown = Some(entry.scope);
        }
        let (value, mixed) = match entry.scope {
            Scope::Fleet => SettingsWidget::fleet_value(&accs, entry.key),
            Scope::Houston => (None, false),
        };
        // Actions describe their current state rather than a value.
        let shown = match (&entry.kind, entry.owner) {
            (Kind::Action(_), Owner::Hooks) => {
                let n = accs
                    .iter()
                    .filter(|a| {
                        hooks::SPECS.iter().all(|s| hooks::state_of(a, s) == hooks::State::Ours)
                    })
                    .count();
                format!("{n}/{} accounts", accs.len())
            }
            (Kind::Action(_), Owner::ClaudeSettings) if entry.key == "statusLine" => {
                let bad = accs.iter().filter(|a| cs::statusline_state(a).needs_fix()).count();
                if bad == 0 { "installed everywhere".into() } else { format!("{bad} need it") }
            }
            (Kind::Action(_), Owner::ClaudeSettings) => {
                let r = cs::retention(&accs);
                // Whether the number is a DECISION or Claude's default is
                // what the toggle keys off, so the row has to say which:
                // "30 days" read identically either way.
                format!("{} days ({})", r.days, if r.explicit { "set" } else { "Claude's default" })
            }
            _ => SettingsWidget::shown_value(entry, value.as_ref(), preset),
        };
        rows.push(Row::Setting { entry, shown, mixed });
    }

    rows.push(Row::Section("REPORTED ONLY".into()));
    let specs = cfg.segment_specs();
    rows.push(Row::Fact {
        label: "segments".into(),
        value: if specs.is_empty() {
            "none configured".into()
        } else {
            specs
                .iter()
                .map(|s| match segments::read(s) {
                    Some(t) => format!("{}={t:?}", s.name),
                    None => format!("{}=(silent)", s.name),
                })
                .collect::<Vec<_>>()
                .join(" ")
        },
        note: "houston segment set <name> <text>".into(),
        warn: false,
    });
    let drift: Vec<&str> = policy::KEYS.iter().map(|k| k.name).filter(|k| !policy::agrees(&accs, k)).collect();
    rows.push(Row::Fact {
        label: "policy".into(),
        value: if drift.is_empty() {
            format!("{} accounts agree on all {} keys", accs.len(), policy::KEYS.len())
        } else {
            format!("drifted: {}", drift.join(", "))
        },
        note: if drift.is_empty() { String::new() } else { "houston policy sync <key> --from <id>".into() },
        warn: !drift.is_empty(),
    });
    let shared = houston_core::heal::shared_dir();
    let mut drifted = 0usize;
    for cd in accs.iter().filter_map(|a| a.resolve_config_dir()).filter(|cd| cd.is_dir()) {
        for d in houston_core::heal::SHARE_DIRS {
            if houston_core::heal::classify(&cd.join(d), &shared.join(d)) != houston_core::heal::LinkState::Ok {
                drifted += 1;
            }
        }
    }
    rows.push(Row::Fact {
        label: "data links".into(),
        value: if drifted == 0 { "all linked".into() } else { format!("{drifted} drifted") },
        note: if drifted == 0 { String::new() } else { "houston doctor --fix".into() },
        warn: drifted > 0,
    });
    let ret = cs::retention(&accs);
    let (hist, history_fresh) = match history {
        Some((h, days)) if days == ret.days => (h, false),
        _ => (cs::history(ret.days), true),
    };
    rows.push(Row::Fact {
        label: "history".into(),
        value: format!("{} conversations, oldest {}d", hist.files, hist.oldest_days),
        note: if hist.at_risk > 0 { format!("{} past the {}-day limit", hist.at_risk, ret.days) } else { String::new() },
        warn: hist.at_risk > 0,
    });
    Snapshot { rows, history: (hist, ret.days), history_fresh }
}

/// One undoable change: the key, and what each account held before it.
///
/// Per account, not one value for the fleet. Remembering only `accounts[0]`'s
/// value and replaying it everywhere is an undo that destroys data: on a key
/// the screen marks `(differs)`, it overwrote every other account with account
/// 0's value and reported success, leaving no entry to undo THAT with.
type UndoStep = (&'static str, Vec<(String, Option<Value>)>);

/// A JSON value on one line, short enough for a status message.
fn trim_value(v: &Value) -> String {
    let s = match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    houston_core::text::clip(&s, 24)
}

impl Widget for SettingsWidget {
    fn id(&self) -> &str {
        "settings"
    }

    fn title(&self, _w: &World) -> String {
        let warnings = self.rows.iter().filter(|r| matches!(r, Row::Fact { warn: true, .. })).count();
        if warnings > 0 {
            format!("Settings · {warnings} to look at")
        } else {
            "Settings".into()
        }
    }

    fn render(&self, area: Rect, frame: &mut Frame, world: &World, focused: bool) {
        let p = &world.palette;
        let lw = self
            .rows
            .iter()
            .filter_map(|r| match r {
                Row::Setting { entry, .. } => Some(entry.label.chars().count()),
                Row::Fact { label, .. } => Some(label.chars().count()),
                _ => None,
            })
            .max()
            .unwrap_or(0).min((area.width as usize).saturating_sub(6) / 3);
        let value_w = (area.width as usize).saturating_sub(lw + 5);

        // The last two lines are reserved: what the last action did, and the keys.
        let reserved = if self.said.is_empty() { 1 } else { 2 };
        let body = (area.height as usize).saturating_sub(reserved);
        let mut lines: Vec<Line> = Vec::new();
        for (i, row) in self.rows.iter().enumerate().skip(self.offset).take(body) {
            let selected = i == self.cursor && focused;
            match row {
                Row::Section(t) => {
                    lines.push(Line::styled(t.clone(), Style::new().fg(p.accent).add_modifier(Modifier::BOLD)))
                }
                Row::Setting { entry, shown, mixed } => {
                    let editing = selected && self.editing.is_some();
                    let value = if editing {
                        houston_core::text::edit_line(self.editing.as_deref().unwrap_or_default(), value_w)
                    } else if *mixed {
                        format!("{shown} (differs)")
                    } else {
                        shown.clone()
                    };
                    let label = houston_core::text::clip(entry.label, lw);
                    let pad = " ".repeat(lw.saturating_sub(houston_core::text::width(&label)));
                    let mut spans = vec![
                        Span::styled(if selected { " › " } else { "   " }.to_string(), Style::new().fg(p.accent)),
                        Span::styled(label, Style::new().fg(p.fg)),
                        Span::raw(format!("{pad}  ")),
                        Span::styled(
                            value,
                            if editing {
                                Style::new().fg(p.sel_fg).bg(p.sel_bg)
                            } else if *mixed {
                                Style::new().fg(p.accent).add_modifier(Modifier::BOLD)
                            } else if shown == "—" {
                                Style::new().fg(p.grey)
                            } else {
                                Style::new().fg(p.fg).add_modifier(Modifier::BOLD)
                            },
                        ),
                    ];
                    if selected && self.editing.is_none() {
                        spans.push(Span::styled(
                            format!("   {}", entry.why),
                            Style::new().fg(p.grey).add_modifier(Modifier::DIM),
                        ));
                    }
                    lines.push(Line::from(spans));
                }
                Row::Fact { label, value, note, warn } => {
                    let label = houston_core::text::clip(label, lw);
                    let pad = " ".repeat(lw.saturating_sub(houston_core::text::width(&label)));
                    let mut spans = vec![
                        Span::styled(if selected { " › " } else { "   " }.to_string(), Style::new().fg(p.accent)),
                        Span::styled(label.clone(), Style::new().fg(p.grey)),
                        Span::raw(format!("{pad}  ")),
                        Span::styled(
                            value.clone(),
                            if *warn {
                                Style::new().fg(p.accent).add_modifier(Modifier::BOLD)
                            } else {
                                Style::new().fg(p.fg)
                            },
                        ),
                    ];
                    if !note.is_empty() {
                        spans.push(Span::styled(
                            format!("   {note}"),
                            Style::new().fg(p.grey).add_modifier(Modifier::DIM),
                        ));
                    }
                    lines.push(Line::from(spans));
                }
            }
        }
        if self.rows.is_empty() {
            lines.push(Line::styled("reading…", Style::new().fg(p.grey)));
        }
        if !self.said.is_empty() {
            lines.push(Line::styled(self.said.clone(), Style::new().fg(p.accent)));
        }
        let keys = if self.editing.is_some() {
            "↵ save · esc discard"
        } else {
            "↵ change · e type · d unset · u undo · r re-read"
        };
        lines.push(Line::styled(keys, Style::new().fg(p.grey).add_modifier(Modifier::DIM)));
        frame.render_widget(Paragraph::new(lines), area);
    }

    fn on_key(&mut self, key: char, world: &mut World) -> bool {
        // While typing, every printable key is text — including j/k/r.
        if let Some(buf) = self.editing.as_mut() {
            buf.push(key);
            return true;
        }
        match key {
            'j' => self.move_cursor(1),
            'k' => self.move_cursor(-1),
            'g' => {
                self.cursor = 0;
                self.clamp_cursor();
            }
            'G' => {
                self.cursor = self.rows.len().saturating_sub(1);
                self.clamp_cursor();
            }
            'e' => self.begin_edit(world),
            'd' => {
                if let Some((entry, _)) = self.focused() {
                    if entry.scope == Scope::Fleet && !matches!(entry.kind, Kind::Action(_)) {
                        self.write_fleet(world, entry.key, None);
                    } else {
                        self.said = "this row has nothing to unset".into();
                    }
                }
            }
            'u' => self.undo_last(world),
            'r' => {
                // An explicit re-read redoes the history walk too.
                self.history = None;
                self.invalidate();
            }
            ' ' => self.primary(world),
            _ => return false,
        }
        // A request raised while handling the key travels out through World, which
        // the event loop drains — a widget cannot reach `App.cfg` itself.
        if let Some(req) = self.pending_config.take() {
            world.config_request = Some(req);
        }
        // Handled. (`route_key` currently discards this, so the trait's "handled"
        // contract is advisory — but returning the truth costs nothing and the day
        // something reads it, this pane will not be the one that lies.)
        true
    }

    /// Enter belongs to this pane: it is the key the footer advertises, and the
    /// pane is not a list of chats to resume.
    fn on_enter(&mut self, world: &mut World) -> bool {
        self.primary(world);
        if let Some(req) = self.pending_config.take() {
            world.config_request = Some(req);
        }
        true
    }

    fn editing(&self) -> bool {
        self.editing.is_some()
    }

    fn on_edit_commit(&mut self, world: &mut World) {
        if let Some(text) = self.editing.take() {
            self.commit_edit(world, text);
        }
        if let Some(req) = self.pending_config.take() {
            world.config_request = Some(req);
        }
    }

    fn on_edit_cancel(&mut self) {
        // Leave the edit, not the pane: `esc` twice is how you get out entirely.
        self.editing = None;
    }

    fn on_edit_backspace(&mut self) {
        if let Some(b) = self.editing.as_mut() {
            b.pop();
        }
    }

    fn on_click(&mut self, row: u16, _col: u16, _w: &mut World) {
        let i = self.offset + row as usize;
        if i < self.rows.len() && !matches!(self.rows[i], Row::Section(_)) {
            self.cursor = i;
        }
    }

    fn on_scroll(&mut self, up: bool, _w: &mut World) {
        self.move_cursor(if up { -1 } else { 1 });
    }

    fn post_render(&mut self, area: Rect, world: &World, _focused: bool) {
        self.poll_gather();
        if self.inflight.is_none() && self.at.map(|t| t.elapsed() > REFRESH).unwrap_or(true) {
            self.spawn_gather(world);
        }
        // The rows `render` shows: the pane minus the reserved bottom lines —
        // the key hints, plus `said` when there is one. Scrolling against one
        // line fewer than that left the cursor on a row hidden under the
        // message, the moment any action had something to say.
        let reserved = if self.said.is_empty() { 1 } else { 2 };
        let h = (area.height as usize).saturating_sub(reserved);
        if h > 0 {
            if self.cursor < self.offset {
                self.offset = self.cursor;
            } else if self.cursor >= self.offset + h {
                self.offset = self.cursor + 1 - h;
            }
        }
    }

    fn commands(&self) -> Vec<crate::command::Command> {
        use crate::command::Command;
        vec![
            Command::widget("e", "type a value", "settings"),
            Command::widget("d", "unset it", "settings"),
            Command::widget("u", "undo the last change", "settings"),
            Command::widget("r", "re-read everything", "settings"),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gathered() -> (SettingsWidget, World) {
        let world = crate::world::tests::test_world();
        let mut w = SettingsWidget::default();
        w.gather(&world);
        (w, world)
    }

    /// Accounts whose config dirs are throwaway directories, so a test that
    /// WRITES settings cannot reach the real ones. Returns the tempdir, which
    /// the caller has to keep alive.
    fn fake_accounts(bodies: &[(&str, &str)]) -> (tempfile::TempDir, Vec<Account>) {
        let tmp = tempfile::tempdir().unwrap();
        let accs = bodies
            .iter()
            .map(|(id, body)| {
                let d = tmp.path().join(id);
                std::fs::create_dir_all(&d).unwrap();
                std::fs::write(d.join("settings.json"), body).unwrap();
                Account { id: (*id).into(), config_dir: d.to_string_lossy().into_owned(), ..Default::default() }
            })
            .collect();
        (tmp, accs)
    }

    /// The isolation this crate's retention tests depend on, asserted rather
    /// than assumed. `claude_settings::default_config_scope` reaches
    /// `~/.claude` without anybody passing it, its `cfg!(test)` guard does not
    /// cover this crate, and a test here deleted a real `cleanupPeriodDays`
    /// because of it. If this ever stops holding, the tests below start writing
    /// to the developer's config dir again — so it gets its own assertion
    /// instead of being a comment.
    #[test]
    fn the_test_setup_keeps_claude_settings_off_the_real_config_dir() {
        let (_tmp, accs) = fake_accounts(&[("a", "{}"), ("b", "{}")]);
        assert_eq!(
            std::env::var("HOUSTON_DEFAULT_SCOPE").as_deref(),
            Ok("0"),
            "test setup must disable the ambient ~/.claude participant"
        );
        let r = cs::retention(&accs);
        assert_eq!(r.accounts, accs.len(), "an ambient config dir joined the fold");
        assert!(!r.includes_default, "the real ~/.claude must take no part in a test");
    }

    /// The undo used to remember only `accounts[0]`'s value and replay it
    /// everywhere. On a key the screen marks `(differs)`, that DESTROYED the
    /// other accounts' values — and reported success, so there was no entry
    /// left to undo it with.
    #[test]
    fn undo_gives_each_account_its_own_value_back() {
        let (_tmp, accs) = fake_accounts(&[("a", r#"{"theme":"dark"}"#), ("b", r#"{"theme":"light"}"#)]);
        let mut world = crate::world::tests::test_world();
        world.accounts = accs.clone();
        let mut w = SettingsWidget::default();

        w.write_fleet(&world, "theme", Some(Value::from("daltonized")));
        assert!(w.said.contains("daltonized"), "{}", w.said);
        for a in &accs {
            assert_eq!(policy::get(a, "theme"), Some(Value::from("daltonized")));
        }

        w.undo_last(&world);
        assert_eq!(policy::get(&accs[0], "theme"), Some(Value::from("dark")));
        assert_eq!(policy::get(&accs[1], "theme"), Some(Value::from("light")), "account b got account a's value");
        // And it must not claim a single value it did not restore.
        assert!(!w.said.contains("dark"), "a per-account undo must not name one value: {}", w.said);
        assert!(w.said.contains("per-account"), "{}", w.said);

        // A key they DO agree on still reads naturally.
        w.write_fleet(&world, "editorMode", Some(Value::from("vim")));
        w.undo_last(&world);
        assert!(w.said.contains("unset"), "{}", w.said);
        assert_eq!(policy::get(&accs[0], "editorMode"), None);
    }

    /// An undo whose write fails must say so, not announce a restore that did
    /// not happen. It used to discard the results with `let _ =`.
    #[test]
    fn a_failed_undo_reports_the_failure() {
        let (_tmp, accs) = fake_accounts(&[("a", r#"{"theme":"dark"}"#)]);
        let mut world = crate::world::tests::test_world();
        world.accounts = accs.clone();
        let mut w = SettingsWidget::default();
        w.write_fleet(&world, "theme", Some(Value::from("light")));

        // The account's config dir is unreachable by the time `u` is pressed.
        world.accounts = vec![Account { id: "a".into(), config_dir: "Z:\\definitely\\not\\here".into(), ..Default::default() }];
        w.undo_last(&world);
        assert!(w.said.contains("account-a"), "the failing account is named: {}", w.said);
        assert!(!w.said.contains("back to"), "a failed undo must not claim a restore: {}", w.said);
    }

    /// `houston retention --keep 1000` wrote an explicit 1000 in four config
    /// dirs. This row counted anything that was not 3650 as "not kept", so one
    /// Enter replaced it with 3650 and a second dropped the key entirely —
    /// 1000 days of history down to Claude's 30, in two keystrokes.
    #[test]
    fn the_retention_row_leaves_an_explicit_value_alone() {
        let (_tmp, accs) = fake_accounts(&[("a", r#"{"cleanupPeriodDays":1000}"#)]);
        let mut world = crate::world::tests::test_world();
        world.accounts = accs.clone();
        let mut w = SettingsWidget::default();
        let entry = schema::find("cleanupPeriodDays").expect("the retention row exists");

        w.act(&world, entry);
        assert_eq!(
            cs::cleanup_period_days(&accs[0]),
            Some(1000),
            "a value somebody set was overwritten by the toggle"
        );
        assert!(w.said.contains("1000"), "the message says what is there: {}", w.said);
        assert!(w.said.contains("houston retention"), "and where to change it: {}", w.said);

        // Pressing again does not creep either: the answer is stable.
        w.act(&world, entry);
        assert_eq!(cs::cleanup_period_days(&accs[0]), Some(1000));
    }

    /// The other half: with nothing set, the row still does its job, and
    /// pressing it twice is the reversible toggle it advertises.
    #[test]
    fn the_retention_row_still_toggles_when_nothing_is_set() {
        let (_tmp, accs) = fake_accounts(&[("a", "{}")]);
        let mut world = crate::world::tests::test_world();
        world.accounts = accs.clone();
        let mut w = SettingsWidget::default();
        let entry = schema::find("cleanupPeriodDays").expect("the retention row exists");

        w.act(&world, entry);
        assert_eq!(cs::cleanup_period_days(&accs[0]), Some(KEEP_FOREVER_DAYS));
        w.act(&world, entry);
        assert_eq!(cs::cleanup_period_days(&accs[0]), None, "back to Claude's default");
    }

    /// The row has to distinguish a decision from an inherited default: "30
    /// days" read identically either way, and it is what the toggle keys off.
    #[test]
    fn the_retention_row_says_whether_the_value_was_set() {
        let (_tmp, accs) = fake_accounts(&[("a", r#"{"cleanupPeriodDays":1000}"#)]);
        let mut world = crate::world::tests::test_world();
        world.accounts = accs;
        let mut w = SettingsWidget::default();
        w.gather(&world);
        let shown = w
            .rows
            .iter()
            .find_map(|r| match r {
                Row::Setting { entry, shown, .. } if entry.key == "cleanupPeriodDays" => Some(shown.clone()),
                _ => None,
            })
            .expect("the retention row exists");
        assert!(shown.contains("1000 days"), "{shown}");
        assert!(shown.contains("set"), "{shown}");
    }

    #[test]
    fn every_schema_entry_gets_a_row_under_its_scope() {
        let (w, _) = gathered();
        for e in schema::ENTRIES {
            assert!(
                w.rows.iter().any(|r| matches!(r, Row::Setting { entry, .. } if entry.key == e.key)),
                "{} has no row",
                e.key
            );
        }
        let sections: Vec<&String> = w
            .rows
            .iter()
            .filter_map(|r| match r {
                Row::Section(t) => Some(t),
                _ => None,
            })
            .collect();
        assert!(sections.iter().any(|s| *s == "HOUSTON"));
        assert!(sections.iter().any(|s| *s == "EVERY ACCOUNT"));
        assert!(sections.iter().any(|s| *s == "REPORTED ONLY"));
    }

    /// The cursor must never rest on a heading: `enter` there would do nothing and
    /// say nothing, which reads as a broken key.
    #[test]
    fn the_cursor_skips_headings_and_stays_in_range() {
        let (mut w, _) = gathered();
        w.cursor = 0;
        w.clamp_cursor();
        assert!(!matches!(w.rows[w.cursor], Row::Section(_)));
        for _ in 0..w.rows.len() + 5 {
            w.move_cursor(1);
            assert!(!matches!(w.rows[w.cursor], Row::Section(_)), "landed on a heading");
            assert!(w.cursor < w.rows.len());
        }
        for _ in 0..w.rows.len() + 5 {
            w.move_cursor(-1);
            assert!(!matches!(w.rows[w.cursor], Row::Section(_)));
        }
    }

    #[test]
    fn typing_beats_navigation_while_editing() {
        let (mut w, mut world) = gathered();
        w.editing = Some(String::new());
        let before = w.cursor;
        for c in "jkr".chars() {
            w.on_key(c, &mut world);
        }
        assert_eq!(w.editing.as_deref(), Some("jkr"), "keys are text, not movement");
        assert_eq!(w.cursor, before);
    }

    /// Houston's own palette cannot be written by the widget: it must ask.
    #[test]
    fn the_houston_row_raises_a_request_instead_of_writing() {
        let (mut w, mut world) = gathered();
        let i = w
            .rows
            .iter()
            .position(|r| matches!(r, Row::Setting { entry, .. } if entry.scope == Scope::Houston))
            .expect("a Houston row exists");
        w.cursor = i;
        w.primary(&world);
        // primary() stages it; on_key is what hands it to the world.
        assert!(w.pending_config.is_some());
        w.on_key(' ', &mut world);
        match world.config_request {
            Some(ConfigRequest::ThemePreset(p)) => assert!(p == "blue" || p == "mono", "{p}"),
            other => panic!("expected a theme request, got {other:?}"),
        }
    }

    #[test]
    fn a_number_row_refuses_text_and_says_so() {
        let (mut w, world) = gathered();
        // Point at any Fleet text row and commit nonsense as a number by forcing
        // the kind through the schema lookup the commit path uses.
        if let Some(i) = w.rows.iter().position(|r| matches!(r, Row::Setting { entry, .. } if entry.kind == Kind::Number))
        {
            w.cursor = i;
            w.commit_edit(&world, "not a number".into());
            assert!(w.said.contains("not a whole number"), "{}", w.said);
        }
    }

    /// A row whose key has an OWNER must not offer a raw editor. Editing
    /// `statusLine` or `hooks` as text here would mean two subsystems writing one
    /// file, and they would eventually disagree about what is in it.
    #[test]
    fn owned_rows_refuse_a_raw_editor_and_say_why() {
        let (mut w, world) = gathered();
        // Collect the indices first: walking the rows while calling &mut methods
        // would hold a borrow of the very thing being edited.
        let action_rows: Vec<(usize, &'static str)> = w
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| match r {
                Row::Setting { entry, .. } if matches!(entry.kind, Kind::Action(_)) => Some((i, entry.key)),
                _ => None,
            })
            .collect();
        let mut checked = 0;
        for (i, key) in action_rows {
            w.cursor = i;
            w.begin_edit(&world);
            assert!(w.editing.is_none(), "{key} opened a text editor");
            assert!(!w.said.is_empty(), "{key} refused silently");
            checked += 1;
        }
        assert!(checked >= 3, "expected the statusLine/hooks/retention rows, saw {checked}");

        // Houston's own palette is a preset, not text either.
        let i = w
            .rows
            .iter()
            .position(|r| matches!(r, Row::Setting { entry, .. } if entry.scope == Scope::Houston))
            .expect("a Houston row exists");
        w.cursor = i;
        w.begin_edit(&world);
        assert!(w.editing.is_none());

        // And `d` does not pretend to unset them either.
        w.said.clear();
        let mut world = world;
        w.on_key('d', &mut world);
        assert!(w.said.contains("nothing to unset"), "{}", w.said);
    }

    /// `gather()` ran in `post_render` — the UI thread — every 5 s, including
    /// `claude_settings::history`, which walks every project. The render must
    /// only start it and pick the answer up on a later frame.
    #[test]
    fn the_settings_are_gathered_off_the_render_thread() {
        let world = crate::world::tests::test_world();
        let mut w = SettingsWidget::default();
        w.post_render(Rect::new(0, 0, 80, 30), &world, true);
        assert!(w.inflight.is_some(), "post_render gathered on the render thread");
        assert!(w.rows.is_empty());
        let deadline = Instant::now() + Duration::from_secs(30);
        while w.rows.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            w.post_render(Rect::new(0, 0, 80, 30), &world, true);
        }
        assert!(!w.rows.is_empty(), "the background gather never landed");
        assert!(w.history.is_some(), "and its history walk is kept for reuse");
        // A write while a gather is in flight asks for one more read after it.
        w.spawn_gather(&world);
        w.invalidate();
        assert!(w.stale_inflight);
    }

    /// The theme row read `config-v2.json` from disk, so it disagreed with the
    /// theme actually in use whenever the file lagged behind `App.cfg` (a save
    /// that failed, or another instance's file).
    #[test]
    fn the_theme_row_reports_the_apps_theme_not_the_file() {
        let mut world = crate::world::tests::test_world();
        let theme_shown = |w: &SettingsWidget| {
            w.rows
                .iter()
                .find_map(|r| match r {
                    Row::Setting { entry, shown, .. } if entry.scope == Scope::Houston => Some(shown.clone()),
                    _ => None,
                })
                .expect("a Houston row exists")
        };
        for preset in ["blue", "mono"] {
            world.theme_preset = preset;
            let mut w = SettingsWidget::default();
            w.gather(&world);
            assert_eq!(theme_shown(&w), preset);
            // And the cycle starts from it: the next preset is the other one.
            w.cursor = w.rows.iter().position(|r| matches!(r, Row::Setting { entry, .. } if entry.scope == Scope::Houston)).unwrap();
            w.primary(&world);
            let other = if preset == "blue" { "mono" } else { "blue" };
            assert_eq!(w.pending_config, Some(ConfigRequest::ThemePreset(other)));
        }
    }

    /// With a message showing, the pane reserves two lines instead of one, but
    /// the scroll still assumed one — the selected row could sit hidden under
    /// the message.
    #[test]
    fn the_cursor_stays_visible_while_a_message_is_shown() {
        let (mut w, world) = gathered();
        let area = Rect::new(0, 0, 80, 10);
        w.said = "something happened".into();
        let last = w.rows.len() - 1;
        for target in [8, 9, 12, last] {
            w.cursor = target.min(last);
            w.clamp_cursor();
            w.post_render(area, &world, true);
            let backend = ratatui::backend::TestBackend::new(area.width, area.height);
            let mut term = ratatui::Terminal::new(backend).unwrap();
            term.draw(|f| w.render(area, f, &world, true)).unwrap();
            let cells: String = term.backend().buffer().content().iter().map(|c| c.symbol()).collect();
            assert!(cells.contains('›'), "cursor row {} is hidden: offset {}", w.cursor, w.offset);
        }
    }

    #[test]
    fn undo_with_nothing_to_undo_says_so_rather_than_doing_something() {
        let (mut w, world) = gathered();
        assert!(w.undo.is_empty());
        w.undo_last(&world);
        assert_eq!(w.said, "nothing to undo");
    }

    /// Not an assertion — prints the tab:
    /// `cargo test -p houston-tui shot_settings -- --ignored --nocapture`
    #[test]
    #[ignore = "prints the pane for eyeballing; asserts nothing"]
    fn shot_settings() {
        let (w, _) = gathered();
        for row in &w.rows {
            match row {
                Row::Section(t) => println!("\n{t}"),
                Row::Setting { entry, shown, mixed } => println!(
                    "  {:<20} {}{}",
                    entry.label,
                    shown,
                    if *mixed { "  (differs)" } else { "" }
                ),
                Row::Fact { label, value, note, warn } => println!(
                    "{} {:<20} {}{}",
                    if *warn { "!" } else { " " },
                    label,
                    value,
                    if note.is_empty() { String::new() } else { format!("   ({note})") }
                ),
            }
        }
    }
}
