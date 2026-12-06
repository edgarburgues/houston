//! The native discovery shell: the `?` which-key help overlay and the `:`
//! command palette, both derived from the command registry (globals + the
//! focused widget's commands). These are CORE — always present, independent
//! of houston-basics — because a one-line footer collapses once plugins pile
//! on, and these are how you actually discover and run everything.

use crate::command::{self, Command};
use crate::App;
use ratatui::crossterm::event::KeyCode;
use houston_core::text::{clip, width};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Padding, Paragraph},
    Frame,
};

/// The raised surface behind a modal — a touch lighter than the terminal
/// ground so the panel reads as floating.
const MODAL_BG: Color = Color::Indexed(235);

/// Draw a floating modal box of (w, h) centered in `body`, with a solid thick
/// border and a blanked margin around it that masks the text underneath —
/// giving a sense of relief. Returns the inner content area.
pub(crate) fn draw_modal(
    frame: &mut Frame,
    body: Rect,
    w: u16,
    h: u16,
    top: bool,
    accent: Color,
    title: &str,
) -> Rect {
    let area = modal_area(body, w, h, top);
    // Relief margin: clear a ring around the box (2 cols, 1 row), so nearby
    // letters vanish and the panel looks lifted off the page.
    let (mx, my) = (2u16, 1u16);
    let ox = area.x.saturating_sub(mx).max(body.x);
    let oy = area.y.saturating_sub(my).max(body.y);
    // Saturating: `area` already sits inside `body`, so the ring can only be
    // clipped, never inverted — but the intermediate `x + width + margin` is one
    // of the few sums here that could top u16 on an absurdly wide surface, and
    // that would panic in a debug build rather than clamp.
    let right = area.x.saturating_add(area.width).saturating_add(mx).min(body.x.saturating_add(body.width));
    let bottom = area.y.saturating_add(area.height).saturating_add(my).min(body.y.saturating_add(body.height));
    frame.render_widget(Clear, Rect::new(ox, oy, right - ox, bottom - oy));
    let block = Block::bordered()
        .border_type(BorderType::Thick)
        .title(title)
        .border_style(Style::new().fg(accent))
        .style(Style::new().bg(MODAL_BG))
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
}

/// Where `draw_modal` puts a (w, h) box in `body`: the outer box, border
/// included. Mouse hit-testing calls this too, so a click lands on exactly what
/// was drawn — the renderer and the mouse cannot disagree about a modal.
pub(crate) fn modal_area(body: Rect, w: u16, h: u16, top: bool) -> Rect {
    centered(body, if body.width < 80 { body.width } else { w }, if body.height < 18 { body.height } else { h }, top)
}

/// The content area inside a modal box (border and horizontal padding off).
pub(crate) fn modal_inner(area: Rect) -> Rect {
    Block::bordered().padding(Padding::horizontal(1)).inner(area)
}

fn centered(area: Rect, w: u16, h: u16, top_bias: bool) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    let x = area.x + (area.width - w) / 2;
    let y = if top_bias {
        area.y + (area.height.saturating_sub(h)) / 4
    } else {
        area.y + (area.height - h) / 2
    };
    Rect::new(x, y, w, h)
}

/// The candidate list for the palette, filtered+ranked by the current query.
/// Opened by a right click, the palette is that pane's context menu and lists
/// only what can be done there.
pub fn palette_matches(app: &App) -> Vec<Command> {
    let reg = if app.pal_context { app.context_commands() } else { app.registry() };
    let q = app.pal_input.trim();
    if q.is_empty() {
        return reg;
    }
    let mut scored: Vec<(usize, Command)> = reg
        .into_iter()
        .filter_map(|c| {
            let hay = format!("{} {}", c.title, c.source);
            command::fuzzy_score(q, &hay).map(|s| (s, c))
        })
        .collect();
    scored.sort_by_key(|(s, _)| *s);
    scored.into_iter().map(|(_, c)| c).collect()
}

/// Lines of the help overlay body, each with the command it shows (`None` for
/// headings and blanks) — the renderer draws the lines, the mouse runs the
/// command of the line clicked, and the scroll clamp counts them.
fn help_rows(app: &App) -> Vec<(Line<'static>, Option<Command>)> {
    let p = &app.world.palette;
    let reg = app.registry();
    let mut out: Vec<(Line, Option<Command>)> = Vec::new();
    for (title, is_widget, rows) in command::sections(&reg) {
        let hstyle = if is_widget {
            Style::new().fg(p.accent).add_modifier(Modifier::BOLD).add_modifier(Modifier::DIM)
        } else {
            Style::new().fg(p.accent).add_modifier(Modifier::BOLD)
        };
        out.push((Line::styled(title, hstyle), None));
        let lw = rows.iter().map(|c| width(&c.label)).max().unwrap_or(0);
        for c in rows {
            let pad = " ".repeat(lw - width(&c.label));
            let line = Line::from(vec![
                Span::raw(" "),
                Span::styled(c.label.clone(), Style::new().fg(p.accent)),
                Span::raw(format!("{pad}  ")),
                Span::styled(c.title.clone(), Style::new().fg(p.fg)),
            ]);
            out.push((line, Some(c)));
        }
        out.push((Line::raw(""), None));
    }
    out
}

pub fn help_line_count(app: &App) -> usize {
    help_rows(app).len()
}

/// The command on help line `i` (counted from the top of the list, not of the
/// box), if that line shows one.
pub(crate) fn help_command_at(app: &App, i: usize) -> Option<Command> {
    help_rows(app).into_iter().nth(i).and_then(|(_, c)| c)
}

/// The help box, outer and inner. Shared by the renderer and the mouse.
pub(crate) fn help_geo(app: &App, body: Rect) -> (Rect, Rect) {
    let n = help_line_count(app) as u16;
    let w = 64u16.min(body.width.saturating_sub(6)).max(20);
    let h = (n + 2).min(body.height.saturating_sub(2));
    let outer = modal_area(body, w, h, false);
    (outer, modal_inner(outer))
}

pub fn render_help(frame: &mut Frame, body: Rect, app: &App) {
    let p = &app.world.palette;
    let lines: Vec<Line> = help_rows(app).into_iter().map(|(l, _)| l).collect();
    let w = 64u16.min(body.width.saturating_sub(6)).max(20);
    let h = ((lines.len() as u16) + 2).min(body.height.saturating_sub(2));
    let inner = draw_modal(frame, body, w, h, false, p.accent, " Help — press a key or click a line · esc closes ");
    debug_assert_eq!(inner, help_geo(app, body).1, "help_geo disagrees with what is drawn");
    frame.render_widget(Paragraph::new(lines).scroll((app.help_scroll, 0)), inner);
}

/// The compact form's first line: its three choices, in order, each with the
/// key it stands for. Used to draw the line and to find which choice a click
/// is on, so the two cannot drift.
const CONFLICT_SHORT: [(&str, KeyCode); 3] =
    [("f:copy", KeyCode::Char('f')), ("Enter:attach", KeyCode::Enter), ("Esc:cancel", KeyCode::Esc)];

/// Whether the conflict prompt draws its compact form in `body`.
fn conflict_is_short(body: Rect) -> bool {
    body.width < 60 || body.height < 12
}

/// The conflict prompt's outer box and its clickable choices: each a one-row
/// area and the key it stands for (`f` copy, Enter attach, Esc cancel, `L`
/// recheck). Shared by the renderer and the mouse.
pub(crate) fn conflict_geo(app: &App, body: Rect) -> (Rect, Vec<(Rect, KeyCode)>) {
    let Some((name, ..)) = app.conflict_view() else { return (Rect::default(), Vec::new()) };
    if conflict_is_short(body) {
        let outer = modal_area(body, body.width, body.height, false);
        let inner = modal_inner(outer);
        let mut targets = Vec::new();
        let mut x = inner.x;
        for (text, key) in CONFLICT_SHORT {
            let w = (width(text) as u16).min(inner.right().saturating_sub(x));
            targets.push((Rect::new(x, inner.y, w, 1.min(inner.height)), key));
            x = x.saturating_add(w + 1);
        }
        if inner.height > 3 {
            targets.push((Rect::new(inner.x, inner.y + 3, inner.width, 1), KeyCode::Char('L')));
        }
        return (outer, targets);
    }
    // Rows of the full form, as `render_conflict` lays them out: the headline,
    // the session name if there is one, a blank, the three choices, a blank, the
    // "seen … · L rechecks" line.
    let named = usize::from(!name.is_empty());
    let lines = 7 + named;
    let w = 68u16.min(body.width.saturating_sub(6)).max(24);
    let h = (lines as u16 + 2).min(body.height.saturating_sub(2));
    let outer = modal_area(body, w, h, false);
    let inner = modal_inner(outer);
    let first = 2 + named as u16;
    let rows = [(first, KeyCode::Char('f')), (first + 1, KeyCode::Enter), (first + 2, KeyCode::Esc), (first + 4, KeyCode::Char('L'))];
    let targets = rows
        .into_iter()
        .filter(|(dy, _)| *dy < inner.height)
        .map(|(dy, key)| (Rect::new(inner.x, inner.y + dy, inner.width, 1), key))
        .collect();
    (outer, targets)
}

/// The "already open elsewhere" prompt. Says what it knows AND how old that
/// knowledge is: the live snapshot is refreshed on the scan's rhythm, not
/// continuously, so a stale reading is possible and pretending otherwise would
/// make the wrong choice look authoritative.
pub fn render_conflict(frame: &mut Frame, body: Rect, app: &App) {
    let Some(c) = app.conflict_view() else { return };
    let p = &app.world.palette;
    let (name, pid, status, age) = c;
    if conflict_is_short(body) {
        let inner = draw_modal(frame, body, body.width, body.height, false, p.accent, " Already open ");
        let short = CONFLICT_SHORT.iter().map(|(t, _)| *t).collect::<Vec<_>>().join(" ");
        let lines = vec![Line::raw(short),
            Line::raw("Attach shares a live transcript"),
            Line::raw(clip(&name, inner.width as usize)),
            Line::raw(format!("seen {age}s ago; L:recheck"))];
        frame.render_widget(Paragraph::new(lines), inner);
        return;
    }

    let mut lines: Vec<Line> = Vec::new();
    // A session with no pid is not on this machine — Claude's registry also lists
    // cloud sessions and disconnected Remote Control ones. Printing "pid 0" would
    // be a fact Houston does not have, and the consequence of attaching is a
    // different one, so both the label and the caption below change.
    let local = pid > 0;
    lines.push(Line::from(vec![
        Span::styled("This chat is already open", Style::new().fg(p.fg).add_modifier(Modifier::BOLD)),
        Span::styled(
            if local { format!("  (pid {pid}, {status})") } else { format!("  (on another host, {status})") },
            Style::new().fg(p.grey),
        ),
    ]));
    if !name.is_empty() {
        lines.push(Line::styled(format!("  {name}"), Style::new().fg(p.grey)));
    }
    lines.push(Line::raw(""));
    lines.push(Line::from(vec![
        Span::styled("f", Style::new().fg(p.accent).add_modifier(Modifier::BOLD)),
        Span::styled("  open a copy instead", Style::new().fg(p.fg)),
        Span::styled("   (--fork-session, leaves the original alone)", Style::new().fg(p.grey)),
    ]));
    lines.push(Line::from(vec![
        Span::styled("↵", Style::new().fg(p.accent).add_modifier(Modifier::BOLD)),
        Span::styled("  attach anyway", Style::new().fg(p.fg)),
        Span::styled(
            if local { "   (two claudes on one transcript)" } else { "   (a local claude on a transcript another host is writing)" },
            Style::new().fg(p.grey),
        ),
    ]));
    lines.push(Line::from(vec![
        Span::styled("esc", Style::new().fg(p.accent).add_modifier(Modifier::BOLD)),
        Span::styled("  cancel", Style::new().fg(p.fg)),
    ]));
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        format!("seen running {age}s ago · L rechecks"),
        Style::new().fg(p.grey).add_modifier(Modifier::DIM),
    ));

    let w = 68u16.min(body.width.saturating_sub(6)).max(24);
    let h = (lines.len() as u16 + 2).min(body.height.saturating_sub(2));
    let inner = draw_modal(frame, body, w, h, false, p.accent, " Already open ");
    debug_assert_eq!(inner, modal_inner(conflict_geo(app, body).0), "conflict_geo disagrees with what is drawn");
    frame.render_widget(Paragraph::new(lines), inner);
}

/// The palette's geometry: the outer box, and which matches are shown — the
/// first visible index and how many, the first one on the row
/// `inner.y + PALETTE_FIRST_ROW`. Shared by the renderer and the mouse.
pub(crate) struct PaletteGeo {
    pub outer: Rect,
    pub inner: Rect,
    pub start: usize,
    pub shown: usize,
}

/// Rows above the first match: the input line and a blank one.
pub(crate) const PALETTE_FIRST_ROW: u16 = 2;

pub(crate) fn palette_geo(app: &App, body: Rect, matches: usize) -> PaletteGeo {
    let sel = app.pal_sel.min(matches.saturating_sub(1));
    let w = 66u16.min(body.width.saturating_sub(6)).max(24);
    let max_rows = 12usize.min(body.height.saturating_sub(7) as usize).max(1);
    let start = if sel >= max_rows { sel + 1 - max_rows } else { 0 };
    let shown = matches.saturating_sub(start).min(max_rows);
    // Input + blank + the rows (or the one "no matching" line), plus the border.
    let lines = PALETTE_FIRST_ROW as usize + shown.max(1);
    let h = (lines as u16 + 2).min(body.height.saturating_sub(2));
    let outer = modal_area(body, w, h, true);
    PaletteGeo { outer, inner: modal_inner(outer), start, shown }
}

pub fn render_palette(frame: &mut Frame, body: Rect, app: &App) {
    let p = &app.world.palette;
    let matches = palette_matches(app);
    let sel = app.pal_sel.min(matches.len().saturating_sub(1));
    let w = 66u16.min(body.width.saturating_sub(6)).max(24);
    let content_w = (if body.width < 80 { body.width } else { w }).saturating_sub(4) as usize;
    let geo = palette_geo(app, body, matches.len());
    let (start, max_rows) = (geo.start, geo.shown.max(1));

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled("› ", Style::new().fg(p.accent).add_modifier(Modifier::BOLD)),
        Span::styled(houston_core::text::edit_line(&app.pal_input, content_w.saturating_sub(2)), Style::new().fg(p.fg)),
    ]));
    lines.push(Line::raw(""));
    if matches.is_empty() {
        lines.push(Line::styled("  (no matching command)", Style::new().fg(p.grey)));
    }
    for (i, c) in matches.iter().enumerate().skip(start).take(max_rows) {
        let mut title = c.title.clone();
        if !c.source.is_empty() {
            title.push_str(&format!("  · {}", c.source));
        }
        let label = &c.label;
        let tclip = clip(&title, content_w.saturating_sub(width(label) + 2));
        let gap = content_w.saturating_sub(width(&tclip) + width(label)).max(1);
        if i == sel {
            let row = format!("{tclip}{}{label}", " ".repeat(gap));
            lines.push(Line::styled(row, Style::new().fg(p.sel_fg).bg(p.sel_bg).add_modifier(Modifier::BOLD)));
        } else {
            lines.push(Line::from(vec![
                Span::styled(tclip, Style::new().fg(p.fg)),
                Span::raw(" ".repeat(gap)),
                Span::styled(label.clone(), Style::new().fg(p.accent)),
            ]));
        }
    }

    let h = (lines.len() as u16 + 2).min(body.height.saturating_sub(2));
    let title = if app.pal_context {
        " Actions — click or enter runs · esc closes "
    } else {
        " Palette — enter or click runs · esc closes "
    };
    let inner = draw_modal(frame, body, w, h, true, p.accent, title);
    debug_assert_eq!(inner, geo.inner, "palette_geo disagrees with what is drawn");
    frame.render_widget(Paragraph::new(lines), inner);
}

