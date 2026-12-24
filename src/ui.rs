//! Signal Board renderer.
//!
//! Colour policy: every colour is owned by the terminal theme. The UI only asks for
//! `Color::Reset` or named ANSI slots (Red, Green, Yellow, Cyan, and DarkGray for
//! structural lines and borders) and relies on REVERSED, BOLD and DIM modifiers.
//! There is no RGB, no fixed hex and no forced background colour anywhere in the TUI.

use crate::app::{App, Focus, Mode, Service};
use crate::config::{Keymap, Theme};
use crate::editor::{format_env_line, EnvEditor, ServiceEditor};
use crate::external_editor::EditFailure;
use crate::state::{max_scroll, visible_range, Op, ServiceState};
use crate::workspaces::WorkspaceEntry;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
    Wrap,
};
use ratatui::Frame;
use std::path::{Component, Path};
use std::time::Instant;

const TOP_BAR_H: u16 = 1;
const FOOTER_H: u16 = 1;
const NARROW_BREAKPOINT: u16 = 72;
const SIDEBAR_HEADER_H: u16 = 2; // header + rule
const STAGE_TOP_PAD: u16 = 1;
const STAGE_BOTTOM_PAD: u16 = 1;
const STAGE_HPAD: u16 = 1;
const HERO_H: u16 = 3;
const HERO_GAP: u16 = 1;
const ACTIONLINE_H: u16 = 1;
const CONSOLE_BORDER: u16 = 2;
const CONSOLE_HPAD: u16 = 1;
const MIN_SIDEBAR: u16 = 28;
const MAX_SIDEBAR: u16 = 42;
const HELP_KEY_W: usize = 10;

type RawHint = (&'static str, &'static str, u8);
type Hint = (String, &'static str, u8);

const SIDEBAR_HINTS: &[RawHint] = &[
    ("1–9", "select", 2),
    ("j/k", "move", 2),
    ("enter", "types into output", 0),
    ("s", "start", 0),
    ("x", "stop", 0),
    ("r", "restart", 0),
    ("tab", "output", 1),
    ("/", "filter", 1),
    ("h/l", "panes", 2),
    ("?", "help", 0),
    ("q", "quit", 0),
];

const PREVIEW_HINTS: &[RawHint] = &[
    ("1–9", "select", 2),
    ("j/k", "scroll", 0),
    ("/", "search", 1),
    ("v", "select lines", 1),
    ("y", "copy", 1),
    ("o", "open", 2),
    ("enter", "type", 0),
    ("tab", "services", 1),
    ("PgUp/PgDn", "page", 1),
    ("C-d/C-u", "half", 2),
    ("C-f/C-b", "page", 2),
    ("Home/End", "top/follow", 2),
    ("wheel", "scroll", 2),
    ("h/l", "panes", 2),
    ("?", "help", 0),
    ("q", "quit", 0),
];

const NARROW_SIDEBAR_HINTS: &[RawHint] = &[
    ("j/k", "move", 2),
    ("tab", "output", 1),
    ("s/x/r", "start/stop/restart", 1),
    ("?", "help", 0),
    ("q", "quit", 0),
];

const NARROW_PREVIEW_HINTS: &[RawHint] = &[
    ("j/k", "scroll", 2),
    ("tab", "list", 1),
    ("/", "find", 2),
    ("?", "help", 0),
    ("q", "quit", 0),
];

const INTERACTIVE_HINTS: &[RawHint] = &[
    ("keys", "→ pane", 0),
    ("Ctrl+C", "stop", 1),
    ("Alt+1–9", "service", 2),
    ("Esc", "exit typing", 0),
];

fn remap_hints(items: &[RawHint], keymap: &Keymap) -> Vec<Hint> {
    items
        .iter()
        .map(|(key, label, prio)| (remap_key_label(key, keymap), *label, *prio))
        .collect()
}

struct HelpSection {
    title: &'static str,
    rows: &'static [(&'static str, &'static str)],
}

const HELP_GLOBAL: HelpSection = HelpSection {
    title: "Global",
    rows: &[
        ("1–9", "select a service"),
        ("Tab/S-Tab", "switch focus panes"),
        ("h / l", "focus sidebar / output"),
        ("R", "reload config"),
        ("E", "edit tux.json in $EDITOR"),
        ("W", "switch workspace"),
        ("Ctrl+P", "command palette"),
        ("?", "show this help"),
        ("q", "quit; leave services up"),
        ("X then y", "kill session + services"),
        ("Ctrl+C", "ignored in tux; stops pane while typing"),
    ],
};

const HELP_SERVICES: HelpSection = HelpSection {
    title: "Services",
    rows: &[
        ("j/k, ↑/↓", "select prev / next"),
        ("Enter", "type into the output pane"),
        ("s", "start / recreate missing"),
        ("x", "stop; again if slow"),
        ("r", "restart via stop + start"),
        ("e", "edit service config"),
        ("Ctrl+E", "edit service env vars (in editor)"),
        ("Ctrl+O", "open config in $EDITOR (in editor)"),
        ("/", "filter services"),
    ],
};

const HELP_OUTPUT: HelpSection = HelpSection {
    title: "Output",
    rows: &[
        ("j/k, ↑/↓", "scroll one line"),
        ("Ctrl+e/y", "scroll line down / up"),
        ("Ctrl+d/u", "half page down / up"),
        ("Ctrl+f/b", "page down / up"),
        ("PgUp/PgDn", "scroll one page"),
        ("Home/End", "top / bottom + follow"),
        ("wheel", "scroll three lines"),
        ("/", "search output"),
        ("n / N", "next / prev match"),
        ("y", "copy selection / visible output"),
        ("v", "select lines · Space one · page extends"),
        ("o", "open service URL / port"),
        ("drag", "select logs; right-click copies"),
        ("Enter", "type into the pane"),
        ("Esc", "back to services"),
    ],
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Counts {
    running: usize,
    idle: usize,
    stopping: usize,
    crashed: usize,
    missing: usize,
    unknown: usize,
}

struct StatusInfo {
    glyph: &'static str,
    color: Color,
    word: &'static str,
    proc: String,
    slow: bool,
    dim: bool,
}

impl StatusInfo {
    fn tag(&self) -> String {
        if self.proc.is_empty() {
            String::new()
        } else if self.slow {
            format!("[{}] !", self.proc)
        } else {
            format!("[{}]", self.proc)
        }
    }
}

// ---------- geometry (shared with app.rs and main.rs) ----------

/// Below this width the services rail becomes an on-demand overlay so the
/// live output keeps a usable width.
pub fn is_narrow(total_width: u16) -> bool {
    total_width < NARROW_BREAKPOINT
}

/// Width of the services rail in cells, including its padding. Returns 0 in
/// narrow mode, where the rail is rendered as an overlay instead.
pub fn sidebar_width(total_width: u16) -> u16 {
    if is_narrow(total_width) {
        return 0;
    }
    let pct = (u32::from(total_width) * 26 + 50) / 100;
    (pct as u16)
        .clamp(MIN_SIDEBAR, MAX_SIDEBAR)
        .min(total_width.saturating_sub(10))
}

/// Size of the visible tmux pane area inside the output block.
pub fn preview_inner_size(width: u16, height: u16) -> (u16, u16) {
    let sw = sidebar_width(width);
    let sep = u16::from(!is_narrow(width) && width > sw);
    let stage_w = width.saturating_sub(sw).saturating_sub(sep);
    let cols = stage_w
        .saturating_sub(2) // outer pane border
        .saturating_sub(2 * STAGE_HPAD) // padding from main border
        .saturating_sub(CONSOLE_BORDER)
        .saturating_sub(2 * CONSOLE_HPAD)
        .max(1);
    let workspace_h = height.saturating_sub(TOP_BAR_H + FOOTER_H);
    let console_h = workspace_h
        .saturating_sub(2) // outer pane border
        .saturating_sub(STAGE_TOP_PAD + STAGE_BOTTOM_PAD) // padding from main border
        .saturating_sub(HERO_H + HERO_GAP)
        .saturating_sub(ACTIONLINE_H);
    let rows = console_h.saturating_sub(CONSOLE_BORDER).max(1);
    (cols, rows)
}

/// Map a terminal cell to the preview text line and column inside the console.
pub fn preview_text_position(
    term: (u16, u16),
    lines: usize,
    scroll_from_bottom: usize,
    col: u16,
    row: u16,
) -> Option<(usize, usize)> {
    let (w, h) = term;
    if w == 0 || h == 0 {
        return None;
    }
    let workspace_y = TOP_BAR_H.min(h);
    let workspace_h = h.saturating_sub(TOP_BAR_H + FOOTER_H);
    let stage_x = if is_narrow(w) {
        0
    } else {
        sidebar_width(w).saturating_add(1)
    };
    if stage_x >= w {
        return None;
    }
    let outer = Rect::new(stage_x, workspace_y, w - stage_x, workspace_h);
    let inner = Rect::new(
        outer.x + 1,
        outer.y + 1,
        outer.width.saturating_sub(2),
        outer.height.saturating_sub(2),
    );
    if inner.width == 0 || inner.height == 0 {
        return None;
    }
    let content = Rect::new(
        inner.x.saturating_add(STAGE_HPAD),
        inner.y.saturating_add(STAGE_TOP_PAD),
        inner.width.saturating_sub(2 * STAGE_HPAD),
        inner
            .height
            .saturating_sub(STAGE_TOP_PAD + STAGE_BOTTOM_PAD),
    );
    if content.width == 0 || content.height == 0 {
        return None;
    }
    let console_y = content.y.saturating_add(HERO_H + HERO_GAP);
    let console_h = content
        .height
        .saturating_sub(HERO_H + HERO_GAP + ACTIONLINE_H);
    if console_h < 3 {
        return None;
    }
    let c_inner = Rect::new(
        content.x + 1,
        console_y + 1,
        content.width.saturating_sub(CONSOLE_BORDER),
        console_h.saturating_sub(CONSOLE_BORDER),
    );
    let body_x = c_inner.x.saturating_add(CONSOLE_HPAD);
    let body_y = c_inner.y;
    let body_w = c_inner.width.saturating_sub(2 * CONSOLE_HPAD);
    let body_h = c_inner.height;
    if body_w == 0 || body_h == 0 {
        return None;
    }
    let show_scrollbar = max_scroll(lines, body_h as usize) > 0 && body_w > 1;
    let text_w = body_w.saturating_sub(u16::from(show_scrollbar));
    if col < body_x || col >= body_x + text_w || row < body_y || row >= body_y + body_h {
        return None;
    }
    let (start, end) = visible_range(lines, body_h as usize, scroll_from_bottom);
    let line = start + (row - body_y) as usize;
    if line >= end || line >= lines {
        return None;
    }
    Some((line, (col - body_x) as usize))
}

fn sidebar_list_geometry(height: u16) -> (u16, u16) {
    let workspace_y = TOP_BAR_H.min(height);
    let workspace_h = height.saturating_sub(TOP_BAR_H + FOOTER_H);
    let inner_y = workspace_y.saturating_add(1);
    let inner_h = workspace_h.saturating_sub(2);
    let list_y = inner_y.saturating_add(SIDEBAR_HEADER_H);
    let foot_h = u16::from(inner_h >= SIDEBAR_HEADER_H + 2);
    let list_h = inner_h
        .saturating_sub(SIDEBAR_HEADER_H)
        .saturating_sub(foot_h);
    (list_y, list_h)
}

/// Floating services list used in narrow mode. Empty when the terminal is too
/// small to fit a usable panel.
fn narrow_overlay_rect(term: (u16, u16), total: usize) -> Rect {
    let (w, h) = term;
    if !is_narrow(w) || w < 8 || h < 8 {
        return Rect::default();
    }
    let workspace_h = h.saturating_sub(TOP_BAR_H + FOOTER_H);
    let max_h = workspace_h.saturating_sub(1);
    if max_h < 4 {
        return Rect::default();
    }
    let pw = (u32::from(w) * 3).div_ceil(4) as u16;
    let pw = pw.clamp(20, MAX_SIDEBAR).min(w.saturating_sub(2)).max(1);
    let desired = (total.min(u16::MAX as usize) as u16).saturating_add(4);
    let ph = desired.min(max_h).max(4);
    Rect::new(1, TOP_BAR_H.min(h).saturating_add(1), pw, ph)
}

fn service_window(selected: usize, total: usize, height: usize) -> usize {
    if height == 0 || total <= height {
        return 0;
    }
    let selected = selected.min(total - 1);
    selected.saturating_sub(height / 2).min(total - height)
}

pub fn narrow_overlay_contains(term: (u16, u16), col: u16, row: u16, total: usize) -> bool {
    let rect = narrow_overlay_rect(term, total);
    rect.width > 0
        && rect.height > 0
        && col >= rect.x
        && col < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}

/// Which service row is under a mouse click, if any.
pub fn service_at_position(
    term: (u16, u16),
    col: u16,
    row: u16,
    selected: usize,
    total: usize,
) -> Option<usize> {
    if total == 0 {
        return None;
    }
    if is_narrow(term.0) {
        let rect = narrow_overlay_rect(term, total);
        if rect.width < 4 || rect.height < 4 {
            return None;
        }
        let inner_x = rect.x.saturating_add(1);
        let inner_w = rect.width.saturating_sub(2);
        let list_y = rect.y.saturating_add(3);
        let list_h = rect.height.saturating_sub(4) as usize;
        if col < inner_x || col >= inner_x.saturating_add(inner_w) {
            return None;
        }
        if list_h == 0 || row < list_y || row >= list_y.saturating_add(list_h as u16) {
            return None;
        }
        let start = service_window(selected, total, list_h);
        let visible = total.saturating_sub(start).min(list_h);
        let offset = (row - list_y) as usize;
        return (offset < visible).then_some(start + offset);
    }
    if col == 0 || col >= sidebar_width(term.0) {
        return None;
    }
    let (list_y, list_h) = sidebar_list_geometry(term.1);
    let list_h = list_h as usize;
    if list_h == 0 || row < list_y || row >= list_y.saturating_add(list_h as u16) {
        return None;
    }
    let start = service_window(selected, total, list_h);
    let visible = total.saturating_sub(start).min(list_h);
    let offset = (row - list_y) as usize;
    (offset < visible).then_some(start + offset)
}

// ---------- text helpers ----------

fn truncate_chars(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if s.chars().count() <= max {
        return s.to_string();
    }
    if max == 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

fn tail_chars(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max {
        return s.to_string();
    }
    if max == 1 {
        return "…".to_string();
    }
    let mut out = String::from("…");
    out.extend(s.chars().skip(count - (max - 1)));
    out
}

fn field_with_cursor(prefix: &str, buffer: &str, width: usize) -> String {
    let avail = width.saturating_sub(prefix.chars().count());
    if avail == 0 {
        return truncate_chars(prefix, width);
    }
    format!("{prefix}{}", tail_chars(&format!("{buffer}▌"), avail))
}

fn centered_popup(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    )
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(Span::width).sum()
}

fn two_ends(mut left: Vec<Span<'static>>, right: Vec<Span<'static>>, width: u16) -> Line<'static> {
    let width = width as usize;
    let lw = spans_width(&left);
    let rw = spans_width(&right);
    if lw + rw < width {
        left.push(Span::raw(" ".repeat(width - lw - rw)));
        left.extend(right);
    } else if lw + rw <= width {
        left.extend(right);
    }
    Line::from(left)
}

fn short_cwd(path: &Path) -> String {
    let mut names: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    match names.len() {
        0 => path.display().to_string(),
        1 => names.remove(0),
        n => format!("{}/{}", names[n - 2], names[n - 1]),
    }
}

fn fit_legend(items: &[Hint], width: usize) -> Vec<Span<'static>> {
    let sep = 2usize;
    let item_width = |it: &Hint| it.0.chars().count() + 1 + it.1.chars().count();
    let mut include = vec![true; items.len()];
    let total = |inc: &[bool]| -> usize {
        let shown = inc.iter().filter(|v| **v).count();
        let content: usize = items
            .iter()
            .zip(inc)
            .filter(|(_, keep)| **keep)
            .map(|(it, _)| item_width(it))
            .sum();
        content + sep * shown.saturating_sub(1)
    };
    let mut used = total(&include);
    for prio in [2u8, 1, 0] {
        if used <= width {
            break;
        }
        for i in (0..items.len()).rev() {
            if include[i] && items[i].2 == prio {
                include[i] = false;
                used = total(&include);
                if used <= width {
                    break;
                }
            }
        }
    }
    let mut spans = Vec::new();
    let mut first = true;
    for (i, item) in items.iter().enumerate() {
        if !include[i] {
            continue;
        }
        if !first {
            spans.push(Span::raw("  "));
        }
        first = false;
        spans.push(Span::styled(
            item.0.clone(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(item.1, muted_style()));
    }
    spans
}

// ---------- semantic state ----------

fn status_info(svc: &Service, now: Instant, shell_name: &str) -> StatusInfo {
    if matches!(svc.state, ServiceState::Unknown) {
        return unknown_status();
    }
    if let Op::Stopping { since, .. } = svc.op {
        let elapsed = now.saturating_duration_since(since).as_secs();
        let slow = elapsed > svc.cfg.stop_timeout_secs;
        let proc = if svc.last_command.is_empty() {
            shell_name.to_string()
        } else {
            svc.last_command.clone()
        };
        return StatusInfo {
            glyph: "◐",
            color: Color::Yellow,
            word: "stopping",
            proc,
            slow,
            dim: false,
        };
    }
    match &svc.state {
        ServiceState::Running(cmd) => StatusInfo {
            glyph: "●",
            color: Color::Green,
            word: "running",
            proc: cmd.clone(),
            slow: false,
            dim: false,
        },
        ServiceState::Crashed(code) => StatusInfo {
            glyph: "▲",
            color: Color::Red,
            word: "crashed",
            proc: format!("exit {code}"),
            slow: false,
            dim: false,
        },
        ServiceState::Idle => StatusInfo {
            glyph: "○",
            color: Color::Reset,
            word: "idle",
            proc: shell_name.to_string(),
            slow: false,
            dim: true,
        },
        ServiceState::Missing => StatusInfo {
            glyph: "✕",
            color: Color::Red,
            word: "missing",
            proc: "gone".to_string(),
            slow: false,
            dim: false,
        },
        ServiceState::Unknown => unknown_status(),
    }
}

fn unknown_status() -> StatusInfo {
    StatusInfo {
        glyph: "◌",
        color: Color::Yellow,
        word: "unknown",
        proc: String::new(),
        slow: false,
        dim: true,
    }
}

fn state_style(info: &StatusInfo) -> Style {
    let mut style = Style::default().fg(info.color);
    if info.dim {
        style = style.add_modifier(Modifier::DIM);
    }
    style
}

/// Secondary text keeps the terminal's default foreground and only asks for DIM,
/// so it stays readable on both dark and light themes (ANSI white/bright-black are
/// unreliable for body text across terminal themes).
fn muted_style() -> Style {
    Style::default()
        .fg(Color::Reset)
        .add_modifier(Modifier::DIM)
}

fn summary_counts(app: &App) -> Counts {
    let mut c = Counts::default();
    for svc in &app.services {
        match (&svc.state, svc.op) {
            (ServiceState::Unknown, _) => c.unknown += 1,
            (_, Op::Stopping { .. }) => c.stopping += 1,
            (ServiceState::Running(_), _) => c.running += 1,
            (ServiceState::Idle, _) => c.idle += 1,
            (ServiceState::Crashed(_), _) => c.crashed += 1,
            (ServiceState::Missing, _) => c.missing += 1,
        }
    }
    c
}

// ---------- rendering ----------

pub fn render_workspace_picker(frame: &mut Frame, entries: &[WorkspaceEntry], selected: usize) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let w = area.width.saturating_sub(4).clamp(20, 96);
    let base_h = if entries.is_empty() {
        7
    } else {
        entries.len() as u16 + 5
    };
    let h = base_h.min(area.height.saturating_sub(2)).max(5);
    let popup = centered_popup(area, w, h);
    let border_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(border_style)
        .title_top(Line::from(Span::styled(" workspaces ", border_style)))
        .title_top(
            Line::from(Span::styled(
                " Esc close ",
                Style::default().add_modifier(Modifier::DIM),
            ))
            .right_aligned(),
        );
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let subtitle = Span::styled(
        truncate_chars(
            " select a tux config · Enter open · j/k move",
            inner.width as usize,
        ),
        muted_style(),
    );
    frame.render_widget(
        Paragraph::new(Line::from(subtitle)),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );
    if inner.height <= 2 {
        return;
    }
    if entries.is_empty() {
        let lines = vec![
            Line::from(Span::styled(
                " no workspaces registered yet",
                Style::default().add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(Span::styled(
                truncate_chars(
                    " run tux in a project or with -c PATH once to register one",
                    inner.width as usize,
                ),
                muted_style(),
            )),
        ];
        frame.render_widget(
            Paragraph::new(Text::from(lines)),
            Rect::new(
                inner.x,
                inner.y + 2,
                inner.width,
                inner.height.saturating_sub(2),
            ),
        );
        return;
    }
    let list_y = inner.y + 2;
    let list_h = inner.height.saturating_sub(2) as usize;
    if list_h == 0 {
        return;
    }
    let selected = selected.min(entries.len().saturating_sub(1));
    let start = selected
        .saturating_sub(list_h / 2)
        .min(entries.len().saturating_sub(list_h));
    for (offset, (idx, entry)) in entries
        .iter()
        .enumerate()
        .skip(start)
        .take(list_h)
        .enumerate()
    {
        let row = Rect::new(inner.x, list_y + offset as u16, inner.width, 1);
        let count = format!(
            "{} service{}",
            entry.services,
            if entry.services == 1 { "" } else { "s" }
        );
        let prefix = format!(" {:>2}  ", idx + 1);
        let suffix = format!("  {} · {}", entry.session, count);
        let budget = inner.width as usize;
        let path_budget = budget.saturating_sub(prefix.chars().count());
        let path = truncate_chars(&entry.path.display().to_string(), path_budget);
        let mut text = format!("{prefix}{path}");
        if text.chars().count() + suffix.chars().count() <= budget {
            text.push_str(&suffix);
        }
        let style = if idx == selected {
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::default()
        };
        frame.render_widget(Paragraph::new(Line::from(Span::styled(text, style))), row);
    }
}

pub fn render(frame: &mut Frame, app: &App) {
    render_with_now(frame, app, Instant::now());
}

pub fn render_with_now(frame: &mut Frame, app: &App, now: Instant) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    render_top_bar(frame, app);

    let workspace_y = TOP_BAR_H.min(area.height);
    let workspace_h = area.height.saturating_sub(TOP_BAR_H + FOOTER_H);
    if workspace_h > 0 {
        let narrow = is_narrow(area.width);
        if !narrow {
            let sw = sidebar_width(area.width);
            render_sidebar(frame, app, now, sw, workspace_y, workspace_h);
        }
        render_stage(frame, app, now);
        if narrow && app.focus == Focus::Sidebar {
            render_sidebar_overlay(frame, app, now, area);
        }
    }
    if area.height >= TOP_BAR_H + FOOTER_H {
        render_footer(frame, app, area);
    }
    if app.help_open {
        render_help(frame, area, &app.keymap, &app.help_query, app.help_scroll);
    }
    if app.mode == Mode::ConfirmKill {
        render_confirm_kill(frame, app, area);
    }
    if app.palette_open {
        render_palette(frame, app);
    }
    if let Some(editor) = &app.service_editor {
        render_service_editor(frame, editor);
    }
    if let Some(env) = &app.env_editor {
        render_env_editor(frame, env);
    }
    if let Some(picker) = &app.workspace_picker {
        render_workspace_picker(frame, &picker.entries, picker.selected);
    }
    if let Some(failure) = &app.edit_failure {
        render_edit_failure(frame, failure);
    }
    apply_theme(frame, app.theme);
}

fn render_edit_failure(frame: &mut Frame, failure: &EditFailure) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let w = area.width.saturating_sub(4).clamp(34, 96);
    let h = area.height.saturating_sub(4).clamp(8, 16);
    let popup = centered_popup(area, w, h);
    let border_style = Style::default().fg(Color::Red).add_modifier(Modifier::BOLD);
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(border_style)
        .title_top(Line::from(Span::styled(
            format!(" edit not saved: {} ", failure.session.target.label()),
            border_style,
        )))
        .title_top(
            Line::from(Span::styled(
                " live file unchanged ",
                Style::default().add_modifier(Modifier::DIM),
            ))
            .right_aligned(),
        );
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    if inner.width == 0 || inner.height < 3 {
        return;
    }
    let text_area = Rect::new(inner.x, inner.y, inner.width, inner.height - 2);
    frame.render_widget(
        Paragraph::new(Text::from(Line::from(Span::styled(
            format!(" {}", failure.error),
            Style::default().fg(Color::Red),
        ))))
        .wrap(Wrap { trim: false }),
        text_area,
    );
    let error_note = " fix the file or reopen it with your editor";
    frame.render_widget(
        Paragraph::new(Span::styled(
            truncate_chars(error_note, inner.width as usize),
            muted_style(),
        )),
        Rect::new(inner.x, inner.y + inner.height - 2, inner.width, 1),
    );
    let hint = " e reopen $EDITOR · d discard";
    frame.render_widget(
        Paragraph::new(Span::styled(
            truncate_chars(hint, inner.width as usize),
            muted_style(),
        )),
        Rect::new(inner.x, inner.y + inner.height - 1, inner.width, 1),
    );
}

fn render_service_editor(frame: &mut Frame, editor: &ServiceEditor) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let w = area.width.saturating_sub(4).clamp(32, 96);
    let h = (editor.fields.len() as u16 + 5)
        .min(area.height.saturating_sub(2))
        .max(6);
    let popup = centered_popup(area, w, h);
    let border_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(border_style)
        .title_top(Line::from(Span::styled(
            format!(" edit service: {} ", editor.service_name),
            border_style,
        )))
        .title_top(
            Line::from(Span::styled(
                " Ctrl+S save · Esc close ",
                Style::default().add_modifier(Modifier::DIM),
            ))
            .right_aligned(),
        );
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let list_h = inner.height.saturating_sub(2) as usize;
    if list_h > 0 {
        let selected = editor.selected.min(editor.fields.len().saturating_sub(1));
        let start = selected
            .saturating_sub(list_h / 2)
            .min(editor.fields.len().saturating_sub(list_h));
        for (offset, (idx, field)) in editor
            .fields
            .iter()
            .enumerate()
            .skip(start)
            .take(list_h)
            .enumerate()
        {
            let row = Rect::new(inner.x, inner.y + offset as u16, inner.width, 1);
            let is_selected = idx == selected;
            let prefix = format!(" {:<12} ", field.label);
            let text = if is_selected && editor.editing {
                field_with_cursor(&prefix, &editor.buffer, inner.width as usize)
            } else {
                truncate_chars(&format!("{prefix}{}", field.value), inner.width as usize)
            };
            let style = if is_selected {
                Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
            } else {
                Style::default()
            };
            frame.render_widget(Paragraph::new(Line::from(Span::styled(text, style))), row);
        }
    }
    if inner.height >= 2 {
        let hint = if editor.editing {
            " Enter apply · Esc cancel edit · Ctrl+S save"
        } else {
            " Enter edit · Ctrl+E env · Ctrl+O $EDITOR · Ctrl+N new · Ctrl+S save · Esc close"
        };
        frame.render_widget(
            Paragraph::new(Span::styled(
                truncate_chars(hint, inner.width as usize),
                muted_style(),
            )),
            Rect::new(
                inner.x,
                inner.y + inner.height.saturating_sub(1),
                inner.width,
                1,
            ),
        );
    }
}

fn render_env_editor(frame: &mut Frame, env: &EnvEditor) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let w = area.width.saturating_sub(4).clamp(40, 104);
    let h = area.height.saturating_sub(4).clamp(9, 18);
    let popup = centered_popup(area, w, h);
    let border_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(border_style)
        .title_top(Line::from(Span::styled(
            format!(" env vars: {} ", env.service_name),
            border_style,
        )))
        .title_top(
            Line::from(Span::styled(
                " Ctrl+S save · Esc back ",
                Style::default().add_modifier(Modifier::DIM),
            ))
            .right_aligned(),
        );
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let mut header = env.target_label();
    let other = env.other_source_hint();
    if !other.is_empty() {
        header.push_str(" · ");
        header.push_str(&other);
    }
    frame.render_widget(
        Paragraph::new(Span::styled(
            truncate_chars(&format!(" {header}"), inner.width as usize),
            Style::default().add_modifier(Modifier::DIM),
        )),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );

    let list_y = inner.y + 1;
    let list_h = inner.height.saturating_sub(3) as usize;
    let entries = env.entries();
    if list_h > 0 {
        if env.editing && env.adding {
            let text = field_with_cursor(" > + ", &env.buffer, inner.width as usize);
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    text,
                    Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD),
                ))),
                Rect::new(inner.x, list_y, inner.width, 1),
            );
            if list_h > 1 {
                let remaining = list_h - 1;
                for (offset, entry) in entries.iter().take(remaining).enumerate() {
                    let text = truncate_chars(
                        &format!("   {}", format_env_line(entry)),
                        inner.width as usize,
                    );
                    frame.render_widget(
                        Paragraph::new(Line::from(Span::styled(text, muted_style()))),
                        Rect::new(inner.x, list_y + 1 + offset as u16, inner.width, 1),
                    );
                }
            }
        } else if entries.is_empty() {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    truncate_chars(" (no variables) · press a to add", inner.width as usize),
                    muted_style(),
                )),
                Rect::new(inner.x, list_y, inner.width, 1),
            );
        } else {
            let selected = env.selected.min(entries.len() - 1);
            let start = if selected >= list_h {
                selected + 1 - list_h
            } else {
                0
            };
            for (offset, entry) in entries.iter().enumerate().skip(start).take(list_h) {
                let is_selected = offset == selected;
                let text = if is_selected && env.editing {
                    field_with_cursor(" > ", &env.buffer, inner.width as usize)
                } else {
                    truncate_chars(
                        &format!(
                            " {} {}",
                            if is_selected { ">" } else { " " },
                            format_env_line(entry)
                        ),
                        inner.width as usize,
                    )
                };
                let style = if is_selected {
                    Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
                } else {
                    Style::default()
                };
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(text, style))),
                    Rect::new(inner.x, list_y + (offset - start) as u16, inner.width, 1),
                );
            }
        }
    }

    let status_y = inner.y + inner.height.saturating_sub(2);
    let status = if let Some(err) = &env.error {
        Some((err.clone(), Style::default().fg(Color::Red)))
    } else if env.file_dirty || env.inline_dirty {
        Some((
            " unsaved changes".to_string(),
            Style::default().add_modifier(Modifier::DIM),
        ))
    } else {
        None
    };
    if let Some((text, style)) = status {
        frame.render_widget(
            Paragraph::new(Span::styled(
                truncate_chars(&text, inner.width as usize),
                style,
            )),
            Rect::new(inner.x, status_y, inner.width, 1),
        );
    }

    let hint = if env.editing {
        if env.adding {
            " Enter add · Esc cancel · Ctrl+U clear · Ctrl+S save"
        } else {
            " Enter apply · Esc cancel · Ctrl+U clear · Ctrl+S save"
        }
    } else {
        " Enter edit · a add · d delete · Tab source · Ctrl+O $EDITOR · Ctrl+S save · Esc back"
    };
    frame.render_widget(
        Paragraph::new(Span::styled(
            truncate_chars(hint, inner.width as usize),
            muted_style(),
        )),
        Rect::new(
            inner.x,
            inner.y + inner.height.saturating_sub(1),
            inner.width,
            1,
        ),
    );
}

fn render_palette(frame: &mut Frame, app: &App) {
    let items = app.palette_items();
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let w = area.width.saturating_sub(4).clamp(24, 84);
    let h = (items.len() as u16 + 4)
        .min(area.height.saturating_sub(2))
        .max(5);
    let popup = centered_popup(area, w, h);
    let border_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(border_style)
        .title_top(Line::from(Span::styled(" command palette ", border_style)))
        .title_top(
            Line::from(Span::styled(
                " Enter run · Esc close ",
                Style::default().add_modifier(Modifier::DIM),
            ))
            .right_aligned(),
        );
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let input = if app.palette_query.is_empty() {
        Line::from(vec![
            Span::styled(" › ", border_style),
            Span::styled("type a command…", muted_style()),
        ])
    } else {
        Line::from(vec![
            Span::styled(" › ", border_style),
            Span::raw(app.palette_query.clone()),
            Span::styled("▌", border_style),
        ])
    };
    frame.render_widget(
        Paragraph::new(input),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );
    if inner.height <= 2 {
        return;
    }
    let list_y = inner.y + 2;
    let list_h = inner.height.saturating_sub(2) as usize;
    if list_h == 0 {
        return;
    }
    if items.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled(" no matching actions", muted_style())),
            Rect::new(inner.x, list_y, inner.width, 1),
        );
        return;
    }
    let selected = app.palette_selected.min(items.len().saturating_sub(1));
    let start = selected
        .saturating_sub(list_h / 2)
        .min(items.len().saturating_sub(list_h));
    for (offset, item) in items.iter().skip(start).take(list_h).enumerate() {
        let row = Rect::new(inner.x, list_y + offset as u16, inner.width, 1);
        let text = truncate_chars(
            &format!(" {:<24} {}", item.label, item.detail),
            inner.width as usize,
        );
        let style = if start + offset == selected {
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::default()
        };
        frame.render_widget(Paragraph::new(Line::from(Span::styled(text, style))), row);
    }
}

fn apply_theme(frame: &mut Frame, theme: Theme) {
    if theme == Theme::Auto {
        return;
    }
    let area = frame.area();
    let buf = frame.buffer_mut();
    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            let Some(cell) = buf.cell_mut((x, y)) else {
                continue;
            };
            let style = cell.style();
            let Some(fg) = style.fg else {
                continue;
            };
            let mapped = match theme {
                Theme::Mono => Color::Reset,
                Theme::Auto => unreachable!("Auto returned early"),
                Theme::Dark => match fg {
                    Color::Cyan => Color::LightCyan,
                    Color::Yellow => Color::LightYellow,
                    Color::Green => Color::LightGreen,
                    Color::Red => Color::LightRed,
                    Color::DarkGray => Color::Gray,
                    other => other,
                },
                Theme::Light => match fg {
                    Color::Cyan => Color::Blue,
                    Color::Yellow => Color::Magenta,
                    Color::DarkGray => Color::Gray,
                    other => other,
                },
            };
            if mapped != fg {
                cell.set_style(style.fg(mapped));
            }
        }
    }
}

fn render_top_bar(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let bar = Rect::new(area.x, area.y, area.width, TOP_BAR_H.min(area.height));
    if bar.width == 0 || bar.height == 0 {
        return;
    }
    let bar_style = Style::default().add_modifier(Modifier::REVERSED);
    let bold = bar_style.add_modifier(Modifier::BOLD);
    let mut base = vec![
        Span::styled(" tux ", bold),
        Span::styled(format!("│ {} ", app.session), bar_style),
    ];
    let base_w = spans_width(&base);
    let right = vec![Span::styled("? help ", bar_style)];
    let right_w = spans_width(&right);
    let available = (bar.width as usize).saturating_sub(base_w + right_w + 1);
    let counts = summary_counts(app);
    for compact in [false, true] {
        let candidate = summary_spans(&counts, bar_style, compact);
        if !candidate.is_empty() && spans_width(&candidate) <= available {
            base.extend(candidate);
            break;
        }
    }
    let line = two_ends(base, right, bar.width);
    frame.render_widget(Paragraph::new(line).style(bar_style), bar);
}

fn summary_spans(counts: &Counts, base: Style, compact: bool) -> Vec<Span<'static>> {
    let entries: Vec<(&'static str, usize, &'static str)> = [
        ("●", counts.running, "running"),
        ("○", counts.idle, "idle"),
        ("◐", counts.stopping, "stopping"),
        ("▲", counts.crashed, "crashed"),
        ("✕", counts.missing, "missing"),
        ("◌", counts.unknown, "unknown"),
    ]
    .into_iter()
    .filter(|(_, n, label)| *n > 0 || *label == "running")
    .collect();
    if entries.is_empty() {
        return Vec::new();
    }
    let number_style = base.add_modifier(Modifier::BOLD);
    let mut spans = vec![Span::styled("  ", base)];
    for (i, (glyph, n, label)) in entries.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("  ", base));
        }
        spans.push(Span::styled(*glyph, base));
        if compact {
            spans.push(Span::styled(n.to_string(), number_style));
        } else {
            spans.push(Span::styled(" ", base));
            spans.push(Span::styled(n.to_string(), number_style));
            spans.push(Span::styled(format!(" {label}"), base));
        }
    }
    spans
}

fn render_sidebar(frame: &mut Frame, app: &App, now: Instant, sw: u16, y0: u16, workspace_h: u16) {
    if sw == 0 || workspace_h == 0 {
        return;
    }
    let outer = Rect::new(0, y0, sw.saturating_add(1), workspace_h);
    let focused = app.focus == Focus::Sidebar;
    let border_style = if focused {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(border_style);
    let inner = block.inner(outer);
    frame.render_widget(block, outer);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    // header
    let indices = app.visible_service_indices();
    let (left, right) = if app.filter_editing {
        let count = indices.len();
        (
            vec![Span::styled(
                format!(" / {}▌", app.filter_query),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )],
            vec![Span::styled(
                format!("{count} match{} ", if count == 1 { "" } else { "es" }),
                muted_style(),
            )],
        )
    } else {
        let target_label = if focused { "output" } else { "services" };
        (
            vec![Span::styled(
                " services",
                Style::default().add_modifier(Modifier::BOLD),
            )],
            vec![
                Span::styled("tab → ", muted_style()),
                Span::styled(
                    target_label,
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
            ],
        )
    };
    frame.render_widget(
        Paragraph::new(two_ends(left, right, inner.width)),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );

    // rule
    if inner.height > 1 {
        frame.render_widget(
            Paragraph::new(Span::styled(
                "─".repeat(inner.width as usize),
                Style::default().fg(Color::DarkGray),
            )),
            Rect::new(inner.x, inner.y + 1, inner.width, 1),
        );
    }

    // service rows
    let (list_y, list_h) = sidebar_list_geometry(frame.area().height);
    let list_end = list_y.saturating_add(list_h);
    let inner_end = inner.y.saturating_add(inner.height);
    if list_h > 0 && list_y < inner_end {
        let visible_h = list_end.min(inner_end).saturating_sub(list_y);
        let n = indices.len();
        if n == 0 {
            frame.render_widget(
                Paragraph::new(Span::styled(
                    truncate_chars(" no matching services", inner.width as usize),
                    muted_style(),
                )),
                Rect::new(inner.x, list_y, inner.width, 1),
            );
        } else {
            let sel_pos = indices.iter().position(|&i| i == app.selected).unwrap_or(0);
            let start = service_window(sel_pos, n, visible_h as usize);
            for (offset, &idx) in indices
                .iter()
                .skip(start)
                .take(visible_h as usize)
                .enumerate()
            {
                let row = Rect::new(inner.x, list_y + offset as u16, inner.width, 1);
                render_service_row(frame, row, app, idx, now);
            }
        }
    }

    // footer note
    let foot_h = u16::from(inner.height >= SIDEBAR_HEADER_H + 2);
    if foot_h > 0 {
        let autostart = app.services.iter().filter(|s| s.cfg.autostart).count();
        let cfg_name = app
            .config_path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .unwrap_or("tux.json");
        let text = if app.filter_editing {
            " enter choose · esc cancel".to_string()
        } else if inner.width >= 36 {
            format!(
                " {cfg_name} · {} services · {} autostart",
                app.services.len(),
                autostart
            )
        } else {
            format!(" {cfg_name} · {} services", app.services.len())
        };
        frame.render_widget(
            Paragraph::new(Span::styled(
                truncate_chars(&text, inner.width as usize),
                muted_style(),
            )),
            Rect::new(inner.x, inner.y + inner.height - 1, inner.width, 1),
        );
    }
}

fn render_sidebar_overlay(frame: &mut Frame, app: &App, now: Instant, area: Rect) {
    let total = app.services.len();
    let popup = narrow_overlay_rect((area.width, area.height), total);
    if popup.width < 4 || popup.height < 4 {
        return;
    }
    let border_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(border_style);
    let inner = block.inner(popup);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);

    let indices = app.visible_service_indices();
    let (left, right) = if app.filter_editing {
        let count = indices.len();
        (
            vec![Span::styled(
                format!(" / {}▌", app.filter_query),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )],
            vec![Span::styled(
                format!("{count} match{} ", if count == 1 { "" } else { "es" }),
                muted_style(),
            )],
        )
    } else {
        (
            vec![Span::styled(
                " services",
                Style::default().add_modifier(Modifier::BOLD),
            )],
            vec![Span::styled("Esc close ", muted_style())],
        )
    };
    frame.render_widget(
        Paragraph::new(two_ends(left, right, inner.width)),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );
    if inner.height > 1 {
        frame.render_widget(
            Paragraph::new(Span::styled(
                "─".repeat(inner.width as usize),
                Style::default().fg(Color::DarkGray),
            )),
            Rect::new(inner.x, inner.y + 1, inner.width, 1),
        );
    }
    let list_y = inner.y.saturating_add(SIDEBAR_HEADER_H);
    let list_h = inner.height.saturating_sub(SIDEBAR_HEADER_H) as usize;
    if list_h == 0 {
        return;
    }
    let n = indices.len();
    if n == 0 {
        frame.render_widget(
            Paragraph::new(Span::styled(
                truncate_chars(" no matching services", inner.width as usize),
                muted_style(),
            )),
            Rect::new(inner.x, list_y, inner.width, 1),
        );
        return;
    }
    let sel_pos = indices.iter().position(|&i| i == app.selected).unwrap_or(0);
    let start = service_window(sel_pos, n, list_h);
    for (offset, &idx) in indices.iter().skip(start).take(list_h).enumerate() {
        let row = Rect::new(inner.x, list_y + offset as u16, inner.width, 1);
        render_service_row(frame, row, app, idx, now);
    }
}

fn render_service_row(frame: &mut Frame, row: Rect, app: &App, idx: usize, now: Instant) {
    let Some(svc) = app.services.get(idx) else {
        return;
    };
    let width = row.width as usize;
    if width == 0 {
        return;
    }
    let info = status_info(svc, now, &app.shell_name);
    let tag = info.tag();
    let tag_w = tag.chars().count().min(width.saturating_sub(8));
    let tag = truncate_chars(&tag, tag_w);
    let name_max = width.saturating_sub(8 + tag_w);
    let name = truncate_chars(&svc.cfg.name, name_max);
    let pad = name_max.saturating_sub(name.chars().count());
    let selected = idx == app.selected;

    if selected && app.focus == Focus::Sidebar {
        let inverted = Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD);
        let text = format!(
            " {:02} {} {}{} {} ",
            idx + 1,
            info.glyph,
            name,
            " ".repeat(pad),
            tag
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(text, inverted))).style(inverted),
            row,
        );
        return;
    }

    let marker = if selected {
        Span::styled(
            "▌",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::raw(" ")
    };
    let num_style = if selected {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        muted_style()
    };
    let tag_style = if info.slow {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        muted_style()
    };
    let spans = vec![
        marker,
        Span::styled(format!("{:02}", idx + 1), num_style),
        Span::raw(" "),
        Span::styled(info.glyph, state_style(&info)),
        Span::raw(" "),
        Span::styled(name, Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(" ".repeat(pad + 1)),
        Span::styled(tag, tag_style),
        Span::raw(" "),
    ];
    frame.render_widget(Paragraph::new(Line::from(spans)), row);
}

fn render_stage(frame: &mut Frame, app: &App, now: Instant) {
    let area = frame.area();
    let workspace_y = TOP_BAR_H.min(area.height);
    let workspace_h = area.height.saturating_sub(TOP_BAR_H + FOOTER_H);
    let narrow = is_narrow(area.width);
    let stage_x = if narrow {
        0
    } else {
        sidebar_width(area.width).saturating_add(1)
    };
    if stage_x >= area.width {
        return;
    }
    let stage_w = area.width.saturating_sub(stage_x);
    let outer = Rect::new(stage_x, workspace_y, stage_w, workspace_h);
    let focused = app.focus == Focus::Preview;
    let border_style = if app.interactive {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else if focused {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(border_style);
    let inner = block.inner(outer);
    frame.render_widget(block, outer);
    let content = Rect::new(
        inner.x.saturating_add(STAGE_HPAD),
        inner.y.saturating_add(STAGE_TOP_PAD),
        inner.width.saturating_sub(2 * STAGE_HPAD),
        inner
            .height
            .saturating_sub(STAGE_TOP_PAD + STAGE_BOTTOM_PAD),
    );
    if content.width == 0 || content.height == 0 {
        return;
    }
    let svc = app.selected_service();
    let info = status_info(svc, now, &app.shell_name);
    render_hero(
        frame,
        app,
        svc,
        &info,
        Rect::new(
            content.x,
            content.y,
            content.width,
            HERO_H.min(content.height),
        ),
    );
    let console_y = content.y.saturating_add(HERO_H + HERO_GAP);
    let console_h = content
        .height
        .saturating_sub(HERO_H + HERO_GAP + ACTIONLINE_H);
    if console_h >= 3 {
        render_console(
            frame,
            app,
            svc,
            &info,
            Rect::new(content.x, console_y, content.width, console_h),
        );
    }
    if content.height > HERO_H + HERO_GAP + ACTIONLINE_H {
        let action_y = console_y.saturating_add(console_h);
        render_actionline(
            frame,
            app,
            svc,
            &info,
            now,
            Rect::new(content.x, action_y, content.width, ACTIONLINE_H),
        );
    }
}

fn action_item(key: &str, label: &str, primary: bool) -> Vec<Span<'static>> {
    let key_style = if primary {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        muted_style()
    };
    let label_style = if primary {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        muted_style()
    };
    vec![
        Span::styled(key.to_string(), key_style),
        Span::raw(" "),
        Span::styled(label.to_string(), label_style),
    ]
}

fn render_actionline(
    frame: &mut Frame,
    app: &App,
    svc: &Service,
    info: &StatusInfo,
    now: Instant,
    area: Rect,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    if app.selection.is_some() {
        render_selectionline(frame, app, area);
        return;
    }
    if app.search_editing || !app.search_query.is_empty() {
        render_searchline(frame, app, svc, area);
        return;
    }
    if info.slow {
        if let Op::Stopping { since, .. } = svc.op {
            let secs = now.saturating_duration_since(since).as_secs();
            let line = Line::from(vec![
                Span::styled(
                    " slow stop ",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD | Modifier::REVERSED),
                ),
                Span::styled(
                    format!(
                        " still running after {secs}s · {}/{} Ctrl+C",
                        app.keymap.stop(),
                        app.keymap.restart()
                    ),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
            ]);
            frame.render_widget(Paragraph::new(line), area);
        }
        return;
    }
    if app.interactive {
        let line = Line::from(vec![
            Span::styled(
                " typing ",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD | Modifier::REVERSED),
            ),
            Span::raw(" "),
            Span::styled(
                format!("{} › ", svc.cfg.name),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "▌",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" keys go to pane · Esc exits", muted_style()),
        ]);
        frame.render_widget(Paragraph::new(line), area);
        return;
    }
    if let Some(dep) = blocking_dependency(app, svc) {
        let line = Line::from(vec![
            Span::styled(
                " blocked ",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD | Modifier::REVERSED),
            ),
            Span::styled(
                format!(
                    " waiting for dependency {dep} · {} starts deps first",
                    app.keymap.start()
                ),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
        ]);
        frame.render_widget(Paragraph::new(line), area);
        return;
    }
    let mut items: Vec<(String, String)> = Vec::new();
    match svc.state {
        ServiceState::Unknown => {
            items.push((app.keymap.help().to_string(), "help".to_string()));
        }
        ServiceState::Missing => {
            items.push((app.keymap.start().to_string(), "start".to_string()));
        }
        ServiceState::Running(_) => {
            items.push(("enter".to_string(), "types into output".to_string()));
            items.push((app.keymap.restart().to_string(), "restart".to_string()));
            items.push((app.keymap.stop().to_string(), "stop".to_string()));
        }
        ServiceState::Idle | ServiceState::Crashed(_) => {
            items.push(("enter".to_string(), "types into output".to_string()));
            items.push((app.keymap.start().to_string(), "start".to_string()));
        }
    }
    if !matches!(svc.state, ServiceState::Missing | ServiceState::Unknown)
        && (svc.cfg.port.is_some() || svc.cfg.url.is_some())
    {
        items.push((app.keymap.open().to_string(), "open".to_string()));
    }
    let sep_w = 3usize;
    let item_w = |(k, l): &(String, String)| k.chars().count() + 1 + l.chars().count();
    let mut width = items.iter().map(item_w).sum::<usize>() + sep_w * items.len().saturating_sub(1);
    let avail = (area.width as usize).saturating_sub(1);
    while items.len() > 1 && width > avail {
        let removed = items.pop().unwrap();
        width = width.saturating_sub(sep_w + item_w(&removed));
    }
    let mut left: Vec<Span<'static>> = Vec::new();
    for (i, (k, l)) in items.iter().enumerate() {
        if i > 0 {
            left.push(Span::styled(" · ", muted_style()));
        }
        left.extend(action_item(k, l, i == 0));
    }
    frame.render_widget(Paragraph::new(Line::from(left)), area);
}

fn render_selectionline(frame: &mut Frame, app: &App, area: Rect) {
    let Some(sel) = app.selection else {
        return;
    };
    let (start, end) = sel.normalized();
    let count = end.line.saturating_sub(start.line) + 1;
    let badge = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD | Modifier::REVERSED);
    let left = vec![
        Span::styled(" select ", badge),
        Span::raw(" "),
        Span::styled(
            format!("{count} line{}", if count == 1 { "" } else { "s" }),
            Style::default().add_modifier(Modifier::BOLD),
        ),
    ];
    let full = "Space one line · y copy · Esc cancel";
    let short = "y copy · esc";
    let hint = if spans_width(&left) + full.chars().count() + 2 <= area.width as usize {
        full
    } else {
        short
    };
    let line = add_right_hint(left, hint, area.width);
    frame.render_widget(Paragraph::new(line), area);
}

fn add_right_hint(mut left: Vec<Span<'static>>, hint: &str, width: u16) -> Line<'static> {
    let w = spans_width(&left);
    let hint_w = hint.chars().count();
    let total = width as usize;
    if w + hint_w + 2 <= total {
        let gap = total.saturating_sub(w + hint_w + 1);
        left.push(Span::raw(" ".repeat(gap)));
        left.push(Span::styled(hint.to_string(), muted_style()));
        left.push(Span::raw(" "));
    }
    Line::from(left)
}

fn render_searchline(frame: &mut Frame, app: &App, svc: &Service, area: Rect) {
    let query = app.search_query.as_str();
    let matches = crate::state::matching_lines(&svc.preview.text, query);
    let badge = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD | Modifier::REVERSED);
    let mut left = vec![
        Span::styled(" search ", badge),
        Span::raw(" "),
        Span::styled(
            format!("{} › ", svc.cfg.name),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if app.search_editing {
        if query.is_empty() {
            left.push(Span::styled("type to find…", muted_style()));
        } else {
            left.push(Span::styled(
                query.to_string(),
                Style::default().add_modifier(Modifier::BOLD),
            ));
        }
        left.push(Span::styled(
            "▌",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
        if !query.is_empty() {
            let plural = if matches.len() == 1 { "" } else { "es" };
            left.push(Span::styled(
                format!("  {} match{plural}", matches.len()),
                muted_style(),
            ));
        }
        let full = "enter apply · esc cancel";
        let short = "enter · esc";
        let hint = if spans_width(&left) + full.chars().count() + 2 <= area.width as usize {
            full
        } else {
            short
        };
        let line = add_right_hint(left, hint, area.width);
        frame.render_widget(Paragraph::new(line), area);
        return;
    }
    left.push(Span::styled(
        query.to_string(),
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    ));
    let plural = if matches.len() == 1 { "" } else { "es" };
    left.push(Span::styled(
        format!("  {} match{plural}", matches.len()),
        muted_style(),
    ));
    let full = "n/N next/prev · / edit · Esc clear";
    let short = "n/N · esc";
    let hint = if spans_width(&left) + full.chars().count() + 2 <= area.width as usize {
        full
    } else {
        short
    };
    let line = add_right_hint(left, hint, area.width);
    frame.render_widget(Paragraph::new(line), area);
}

fn highlight_byte_ranges(
    line: &Line<'static>,
    ranges: &[(usize, usize)],
    highlight: Style,
) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut span_start = 0usize;
    for span in &line.spans {
        let text = span.content.as_ref();
        let span_end = span_start + text.len();
        let mut cursor = 0usize;
        for &(ms, me) in ranges {
            let a = ms.max(span_start);
            let b = me.min(span_end);
            if a >= b {
                continue;
            }
            let la = a - span_start;
            let lb = b - span_start;
            if la > cursor {
                spans.push(Span::styled(text[cursor..la].to_string(), span.style));
            }
            spans.push(Span::styled(text[la..lb].to_string(), highlight));
            cursor = lb;
        }
        if cursor < text.len() {
            spans.push(Span::styled(text[cursor..].to_string(), span.style));
        }
        span_start = span_end;
    }
    Line::from(spans)
}

fn highlight_line(line: &Line<'static>, query: &str) -> Line<'static> {
    let plain: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    let ranges = crate::state::match_ranges(&plain, query);
    if ranges.is_empty() {
        return line.clone();
    }
    let highlight = Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD | Modifier::REVERSED);
    highlight_byte_ranges(line, &ranges, highlight)
}

fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(i, _)| i)
        .unwrap_or(s.len())
}

fn decorate_log_line(
    line: &Line<'static>,
    line_idx: usize,
    query: &str,
    selection: Option<crate::app::LogSelection>,
) -> Line<'static> {
    let mut out = if query.is_empty() {
        line.clone()
    } else {
        highlight_line(line, query)
    };
    if let Some(sel) = selection {
        let plain: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        let n_chars = plain.chars().count();
        if let Some((a, b)) = sel.bounds_for_line(line_idx, n_chars) {
            if a < b {
                let ba = char_to_byte(&plain, a);
                let bb = char_to_byte(&plain, b);
                let style = Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD | Modifier::REVERSED);
                out = highlight_byte_ranges(&out, &[(ba, bb)], style);
            }
        }
    }
    out
}

fn blocking_dependency<'a>(app: &'a App, svc: &'a Service) -> Option<&'a str> {
    if matches!(svc.state, ServiceState::Running(_) | ServiceState::Unknown) {
        return None;
    }
    svc.cfg.depends_on.iter().find_map(|dep| {
        let running = app
            .services
            .iter()
            .find(|s| s.cfg.name == *dep)
            .map(|s| matches!(s.state, ServiceState::Running(_)))
            .unwrap_or(false);
        (!running).then_some(dep.as_str())
    })
}

fn render_hero(frame: &mut Frame, app: &App, svc: &Service, info: &StatusInfo, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let width = area.width;
    let total = app.services.len();
    let mut left = vec![
        Span::styled(
            format!("{:02}", app.selected + 1),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("/{total:02}"), muted_style()),
        Span::raw("  "),
        Span::styled(info.glyph, state_style(info)),
        Span::raw(" "),
        Span::styled(info.word, Style::default().add_modifier(Modifier::BOLD)),
    ];
    if !info.proc.is_empty() {
        left.push(Span::raw(" "));
        left.push(Span::styled(format!("[{}]", info.proc), muted_style()));
    }
    if info.slow {
        left.push(Span::raw(" "));
        left.push(Span::styled(
            "· slow",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }
    let mut right = Vec::new();
    if let Some(port) = svc.cfg.port {
        let ready = svc.port_ready.unwrap_or(false);
        let active =
            matches!(svc.state, ServiceState::Running(_)) || matches!(svc.op, Op::Stopping { .. });
        let text = if ready && active {
            format!(":{port} ready")
        } else if active {
            format!(":{port} waiting")
        } else {
            format!(":{port}")
        };
        let style = if ready && active {
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD)
        } else if active {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            muted_style()
        };
        right.push(Span::styled(text, style));
        right.push(Span::raw("  "));
    }
    if let Some(usage) = svc.usage {
        let rss = if usage.rss_kb >= 1024 {
            format!("{:.0}M", usage.rss_kb as f64 / 1024.0)
        } else {
            format!("{}K", usage.rss_kb)
        };
        right.push(Span::styled(
            format!("cpu {:.0}% · rss {}", usage.cpu_pct, rss),
            muted_style(),
        ));
        right.push(Span::raw("  "));
    }
    right.push(Span::styled(short_cwd(&svc.cfg.cwd), muted_style()));
    frame.render_widget(
        Paragraph::new(two_ends(left, right, width)),
        Rect::new(area.x, area.y, width, 1),
    );

    if area.height > 1 {
        let name = truncate_chars(&svc.cfg.name, width as usize);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                name,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))),
            Rect::new(area.x, area.y + 1, width, 1),
        );
    }

    if area.height > 2 {
        let chip = Span::styled(" cmd ", Style::default().add_modifier(Modifier::REVERSED));
        let avail = (width as usize).saturating_sub(6);
        let cmd = truncate_chars(&svc.cfg.cmd, avail);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                chip,
                Span::raw(" "),
                Span::styled(cmd, muted_style()),
            ])),
            Rect::new(area.x, area.y + 2, width, 1),
        );
    }
}

fn console_left_title(info: &StatusInfo, interactive: bool, compact: bool) -> Line<'static> {
    let label = if compact { "output" } else { "live output" };
    let mut spans = vec![
        Span::raw(" "),
        Span::styled(info.glyph, state_style(info)),
        Span::raw(" "),
        Span::styled(
            label,
            Style::default()
                .fg(Color::Reset)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if interactive {
        spans.push(Span::styled(
            " interactive ",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        spans.push(Span::raw(" "));
    }
    Line::from(spans)
}

fn console_right_title(svc: &Service, out_of_window: bool, level: u8) -> Line<'static> {
    if matches!(svc.state, ServiceState::Unknown) {
        return Line::from(Span::styled(" tmux unavailable ", muted_style()));
    }
    if out_of_window {
        return Line::from(Span::styled(" no window ", muted_style()));
    }
    let lines = svc.preview.lines;
    let noun = if lines == 1 { "line" } else { "lines" };
    let unseen = svc.preview.new_lines;
    let mut spans: Vec<Span<'static>> = Vec::new();
    if level >= 3 {
        spans.push(Span::styled(format!(" {lines} {noun} ·"), muted_style()));
    }
    if unseen > 0 && level >= 1 {
        spans.push(Span::styled(
            format!(" {unseen} new ↓ ·"),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }
    let show_status = level >= 2 || (level == 1 && unseen == 0);
    if show_status {
        let (text, style) = if svc.preview.follow {
            (
                "following".to_string(),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            let text = match level {
                3 | 2 => "scrolled · End to follow",
                1 => "scrolled · End",
                _ => "scrolled",
            };
            (
                text.to_string(),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
        };
        spans.push(Span::styled(format!(" {text} "), style));
    } else if !spans.is_empty() {
        spans.push(Span::raw(" "));
    }
    Line::from(spans)
}

/// Pick the richest title pair that fits the console width.
fn console_titles(
    svc: &Service,
    info: &StatusInfo,
    interactive: bool,
    out_of_window: bool,
    width: u16,
) -> (Line<'static>, Line<'static>) {
    let titles_w = (width as usize).saturating_sub(2);
    let combos: [(bool, u8); 8] = [
        (false, 3),
        (true, 3),
        (false, 2),
        (true, 2),
        (false, 1),
        (true, 1),
        (false, 0),
        (true, 0),
    ];
    for &(compact, level) in &combos[..combos.len() - 1] {
        let left = console_left_title(info, interactive, compact);
        let right = console_right_title(svc, out_of_window, level);
        if left.width() + right.width() < titles_w {
            return (left, right);
        }
    }
    (
        console_left_title(info, interactive, true),
        console_right_title(svc, out_of_window, 0),
    )
}

fn render_console(frame: &mut Frame, app: &App, svc: &Service, info: &StatusInfo, area: Rect) {
    if area.width < 4 || area.height < 3 {
        return;
    }
    let border_style = Style::default().fg(Color::DarkGray);
    let out_of_window = matches!(svc.state, ServiceState::Missing | ServiceState::Unknown);
    let (left_title, right_title) =
        console_titles(svc, info, app.interactive, out_of_window, area.width);
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(border_style)
        .title_top(left_title)
        .title_top(right_title.right_aligned());
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let body = if inner.width > 2 * CONSOLE_HPAD {
        Rect::new(
            inner.x + CONSOLE_HPAD,
            inner.y,
            inner.width - 2 * CONSOLE_HPAD,
            inner.height,
        )
    } else {
        inner
    };

    if out_of_window {
        render_empty_state(frame, body, svc, info, app.keymap.start());
        return;
    }

    let inner_h = body.height as usize;
    let total = svc.preview.lines;
    let (start, end) = visible_range(total, inner_h, svc.preview.scroll_from_bottom);
    let query = app.search_query.as_str();
    let lines: Vec<Line<'static>> = if inner_h == 0 {
        Vec::new()
    } else {
        (start..end)
            .filter_map(|line_idx| {
                svc.preview
                    .text
                    .lines
                    .get(line_idx)
                    .map(|line| decorate_log_line(line, line_idx, query, app.selection))
            })
            .collect()
    };
    let show_scrollbar = max_scroll(total, inner_h) > 0 && body.width > 1;
    let text_w = body.width.saturating_sub(u16::from(show_scrollbar));
    frame.render_widget(
        Paragraph::new(Text::from(lines)),
        Rect::new(body.x, body.y, text_w, body.height),
    );
    if app.interactive {
        if let Some((line, col)) = svc.cursor {
            if line >= start && line < end && body.height > 0 && text_w > 0 {
                let row = body.y + (line - start) as u16;
                let x = body.x + (col as u16).min(text_w.saturating_sub(1));
                if row < body.y + body.height {
                    {
                        let buf = frame.buffer_mut();
                        if let Some(cell) = buf.cell_mut((x, row)) {
                            cell.set_style(
                                Style::default()
                                    .fg(Color::Cyan)
                                    .add_modifier(Modifier::REVERSED | Modifier::BOLD),
                            );
                        }
                    }
                    frame.set_cursor_position((x, row));
                }
            }
        }
    }
    if show_scrollbar {
        let thumb_color = if app.interactive {
            Color::Yellow
        } else if app.focus == Focus::Preview {
            Color::Cyan
        } else {
            Color::DarkGray
        };
        let mut state = ScrollbarState::new(total)
            .position(start)
            .viewport_content_length(inner_h);
        let scrollbar = Scrollbar::default()
            .orientation(ScrollbarOrientation::VerticalRight)
            .thumb_symbol("█")
            .track_symbol(Some("░"))
            .thumb_style(Style::default().fg(thumb_color))
            .track_style(Style::default().fg(Color::DarkGray));
        frame.render_stateful_widget(
            scrollbar,
            Rect::new(body.x + body.width - 1, body.y, 1, body.height),
            &mut state,
        );
    }
}

fn render_empty_state(
    frame: &mut Frame,
    inner: Rect,
    svc: &Service,
    info: &StatusInfo,
    start_key: char,
) {
    let pad = u16::from(inner.width > 8);
    let content = Rect::new(
        inner.x.saturating_add(pad),
        inner.y,
        inner.width.saturating_sub(2 * pad),
        inner.height,
    );
    if content.width == 0 || content.height == 0 {
        return;
    }
    let content_h = content.height as usize;
    let top_pad = content_h.saturating_sub(9) / 2;
    let mut lines: Vec<Line<'static>> = vec![Line::from(""); top_pad];
    let muted = muted_style();
    lines.push(Line::from(Span::styled(
        format!(" {} ", info.word),
        Style::default().fg(info.color).add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(""));
    let unknown = matches!(svc.state, ServiceState::Unknown);
    let title = if unknown {
        "Can't reach tmux."
    } else {
        "Window is gone."
    };
    lines.push(Line::from(Span::styled(
        title,
        Style::default().add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(""));
    if unknown {
        lines.push(Line::from(Span::styled(
            "The poller will keep trying. Status returns as soon as tmux answers again.",
            muted,
        )));
    } else {
        lines.push(Line::from(Span::styled(
            format!(
                "{} was closed in tmux, or the session was killed.",
                svc.cfg.name
            ),
            muted,
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled("Press ", muted),
            Span::styled(
                start_key.to_string(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" to recreate its window and start it again.", muted),
        ]));
    }
    frame.render_widget(
        Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }),
        content,
    );
}

fn footer_hints(app: &App, width: u16) -> Vec<Hint> {
    let raw = if app.interactive {
        INTERACTIVE_HINTS
    } else {
        match (is_narrow(width), app.focus) {
            (true, Focus::Sidebar) => NARROW_SIDEBAR_HINTS,
            (true, Focus::Preview) => NARROW_PREVIEW_HINTS,
            (false, Focus::Sidebar) => SIDEBAR_HINTS,
            (false, Focus::Preview) => PREVIEW_HINTS,
        }
    };
    remap_hints(raw, &app.keymap)
}

fn render_footer(frame: &mut Frame, app: &App, area: Rect) {
    if area.height < 2 || area.width == 0 {
        return;
    }
    let footer = Rect::new(
        area.x,
        area.y + area.height.saturating_sub(FOOTER_H),
        area.width,
        FOOTER_H,
    );
    // Keep roughly 18 columns free for status/hints before truncating the session.
    let session_max = (footer.width as usize).saturating_sub(21).max(9);
    let session_name = truncate_chars(&app.session, session_max.saturating_sub(9).max(1));
    let session = vec![
        Span::styled("session ", muted_style()),
        Span::styled(
            format!("{} ", session_name),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    let right_w = spans_width(&session);
    let avail = (footer.width as usize).saturating_sub(right_w + 3);
    if app.help_open
        || app.mode == Mode::ConfirmKill
        || app.palette_open
        || app.service_editor.is_some()
        || app.env_editor.is_some()
        || app.workspace_picker.is_some()
        || app.edit_failure.is_some()
    {
        let line = two_ends(vec![Span::raw(" ")], session, footer.width);
        frame.render_widget(Paragraph::new(line), footer);
        return;
    }
    let mut left: Vec<Span<'static>> = vec![Span::raw(" ")];
    if let Some((msg, _)) = &app.status_msg {
        left.push(Span::styled(
            truncate_chars(msg, avail),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
        left.push(Span::raw(" "));
    } else {
        let hints = footer_hints(app, footer.width);
        left.extend(fit_legend(&hints, avail));
        left.push(Span::raw(" "));
    }
    let line = two_ends(left, session, footer.width);
    frame.render_widget(Paragraph::new(line), footer);
}

fn render_confirm_kill(frame: &mut Frame, app: &App, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let max_w = u32::from(area.width.saturating_sub(2)).clamp(1, 68);
    let w = ((u32::from(area.width) * 2) / 3).max(24).min(max_w) as u16;
    let h = 9u16
        .min(area.height.saturating_sub(2))
        .max(5)
        .min(area.height)
        .max(1);
    let popup = centered_popup(area, w, h);
    frame.render_widget(Clear, popup);
    let border_style = Style::default().fg(Color::Red).add_modifier(Modifier::BOLD);
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(border_style)
        .title_top(Line::from(Span::styled(" kill session ", border_style)));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.width < 4 || inner.height < 3 {
        return;
    }
    let title = Line::from(vec![
        Span::raw(" "),
        Span::styled(
            "Kill session and all services?",
            Style::default().add_modifier(Modifier::BOLD),
        ),
    ]);
    frame.render_widget(
        Paragraph::new(title),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );
    let body_h = inner.height.saturating_sub(3);
    if body_h > 0 {
        let n = app.services.len();
        let body = Line::from(Span::styled(
            format!(
                "This closes session {} and all {} tmux window{}. Their processes will not keep running.",
                app.session,
                n,
                if n == 1 { "" } else { "s" }
            ),
            muted_style(),
        ));
        let body_area = Rect::new(
            inner.x + 1,
            inner.y + 1,
            inner.width.saturating_sub(2),
            body_h,
        );
        frame.render_widget(Paragraph::new(body).wrap(Wrap { trim: false }), body_area);
    }
    let full_actions = vec![
        Span::raw(" "),
        Span::styled(
            " Kill everything ",
            Style::default()
                .fg(Color::Red)
                .add_modifier(Modifier::BOLD | Modifier::REVERSED),
        ),
        Span::raw(" y "),
        Span::raw("   "),
        Span::styled(
            " Keep services ",
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::styled(" esc ", muted_style()),
    ];
    let actions = if spans_width(&full_actions) <= inner.width as usize {
        Line::from(full_actions)
    } else {
        let compact = vec![
            Span::styled(
                "y kill",
                Style::default()
                    .fg(Color::Red)
                    .add_modifier(Modifier::BOLD | Modifier::REVERSED),
            ),
            Span::raw("  "),
            Span::styled("esc keep", Style::default().add_modifier(Modifier::BOLD)),
        ];
        let compact = if spans_width(&compact) <= inner.width as usize {
            compact
        } else {
            vec![Span::raw("y kill esc")]
        };
        Line::from(compact)
    };
    let action_y = inner.y + inner.height.saturating_sub(1);
    frame.render_widget(
        Paragraph::new(actions),
        Rect::new(inner.x, action_y, inner.width, 1),
    );
}

// ---------- help ----------

fn remap_key_label(key: &str, keymap: &Keymap) -> String {
    match key {
        "q" => keymap.quit().to_string(),
        "s" => keymap.start().to_string(),
        "x" => keymap.stop().to_string(),
        "r" => keymap.restart().to_string(),
        "X then y" => format!("{} then y", keymap.kill()),
        "X" => keymap.kill().to_string(),
        "Q" => keymap.quit().to_string(),
        "H" => keymap.help().to_string(),
        "?" => keymap.help().to_string(),
        "/" => keymap.search().to_string(),
        "y" => keymap.copy().to_string(),
        "v" => keymap.select().to_string(),
        "o" => keymap.open().to_string(),
        "R" => keymap.reload().to_string(),
        "W" => keymap.workspace().to_string(),
        other => other.to_string(),
    }
}

fn help_lines(sections: &[&HelpSection], keymap: &Keymap, query: &str) -> Vec<Line<'static>> {
    let heading = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let key = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let desc = Style::default().fg(Color::Reset);
    let mut lines = Vec::new();
    let q = query.trim().to_lowercase();
    for section in sections {
        let title_matches = !q.is_empty() && section.title.to_lowercase().contains(&q);
        let mut rows: Vec<(String, &'static str)> = Vec::new();
        for (k, d) in section.rows {
            let label = remap_key_label(k, keymap);
            let matches = q.is_empty()
                || title_matches
                || label.to_lowercase().contains(&q)
                || d.to_lowercase().contains(&q);
            if matches {
                rows.push((label, *d));
            }
        }
        if rows.is_empty() {
            continue;
        }
        if !lines.is_empty() {
            lines.push(Line::from(""));
        }
        lines.push(Line::from(Span::styled(
            format!(" {}", section.title),
            heading,
        )));
        for (label, d) in rows {
            lines.push(Line::from(vec![
                Span::styled(format!(" {label:<HELP_KEY_W$}"), key),
                Span::raw("  "),
                Span::styled(d, desc),
            ]));
        }
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            " no matching hotkeys",
            muted_style(),
        )));
    }
    lines
}

fn render_help(frame: &mut Frame, area: Rect, keymap: &Keymap, query: &str, scroll: usize) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    // Compact centered popup around 50% of the terminal.
    let max_w = area.width.saturating_sub(2).max(1);
    let max_h = area.height.saturating_sub(2).max(1);
    let w = ((u32::from(area.width) * 3 / 5) as u16)
        .max(32)
        .min(max_w)
        .min(110)
        .min(area.width);
    let h = ((u32::from(area.height) * 2 / 3) as u16)
        .max(8)
        .min(max_h)
        .min(30)
        .min(area.height);
    let popup = centered_popup(area, w, h);
    frame.render_widget(Clear, popup);

    let sections: [&HelpSection; 3] = [&HELP_GLOBAL, &HELP_SERVICES, &HELP_OUTPUT];
    let all_lines = help_lines(&sections, keymap, query);
    let inner_h = h.saturating_sub(2);
    let body_h = inner_h.saturating_sub(2) as usize;
    let max_start = all_lines.len().saturating_sub(body_h);
    let start = scroll.min(max_start);
    let end = (start + body_h).min(all_lines.len());
    let title_right = if all_lines.len() > body_h && body_h > 0 {
        format!(
            " ↑↓ scroll  {}-{}/{} · Esc close ",
            start + 1,
            end,
            all_lines.len()
        )
    } else {
        " Esc close ".to_string()
    };

    let title_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let border_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Double)
        .border_style(border_style)
        .title_top(Line::from(Span::styled(" hotkeys ", title_style)))
        .title_top(
            Line::from(Span::styled(
                title_right,
                Style::default().add_modifier(Modifier::DIM),
            ))
            .right_aligned(),
        );
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let label_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let search_line = if query.is_empty() {
        Line::from(vec![
            Span::raw(" "),
            Span::styled("Search: ", label_style),
            Span::styled("type to filter…", muted_style()),
        ])
    } else {
        Line::from(vec![
            Span::raw(" "),
            Span::styled("Search: ", label_style),
            Span::raw(query.to_string()),
            Span::styled("▌", label_style),
        ])
    };
    frame.render_widget(
        Paragraph::new(search_line),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );
    if inner.height >= 2 {
        frame.render_widget(
            Paragraph::new(Span::styled(
                "─".repeat(inner.width as usize),
                Style::default().fg(Color::DarkGray),
            )),
            Rect::new(inner.x, inner.y + 1, inner.width, 1),
        );
    }
    if inner.height <= 2 {
        return;
    }
    let body = Rect::new(inner.x, inner.y + 2, inner.width, inner.height - 2);
    if body.width == 0 || body.height == 0 {
        return;
    }
    let visible: Vec<Line<'static>> = all_lines
        .into_iter()
        .skip(start)
        .take(body.height as usize)
        .collect();
    frame.render_widget(Paragraph::new(Text::from(visible)), body);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_width_stays_in_bounds() {
        assert_eq!(sidebar_width(80), 28);
        assert_eq!(sidebar_width(120), 31);
        assert_eq!(sidebar_width(160), 42);
        assert_eq!(sidebar_width(240), 42);
        assert!(sidebar_width(40) <= 40);
        assert_eq!(sidebar_width(0), 0);
    }

    #[test]
    fn narrow_widths_drop_the_rail_and_keep_full_output_width() {
        assert!(!is_narrow(72));
        assert!(is_narrow(71));
        assert_eq!(sidebar_width(71), 0);
        assert_eq!(sidebar_width(40), 0);
        assert_eq!(sidebar_width(72), 28);
        assert_eq!(preview_inner_size(60, 20), (52, 7));
    }

    #[test]
    fn narrow_overlay_rows_map_to_services() {
        // 60x20: overlay starts at (1,2), rows start at y=5 and fit 3 services.
        assert_eq!(service_at_position((60, 20), 5, 5, 0, 3), Some(0));
        assert_eq!(service_at_position((60, 20), 5, 6, 0, 3), Some(1));
        assert_eq!(service_at_position((60, 20), 5, 7, 0, 3), Some(2));
        assert_eq!(service_at_position((60, 20), 5, 4, 0, 3), None);
        assert_eq!(service_at_position((60, 20), 0, 5, 0, 3), None);
        assert_eq!(service_at_position((60, 20), 5, 8, 0, 3), None);
        assert_eq!(service_at_position((80, 24), 0, 4, 0, 3), None);
    }

    #[test]
    fn preview_size_matches_console_inner_area() {
        assert_eq!(preview_inner_size(160, 40), (109, 27));
        assert_eq!(preview_inner_size(80, 24), (43, 11));
        assert_eq!(preview_inner_size(100, 30), (63, 17));
    }

    #[test]
    fn mouse_hit_testing_maps_list_rows() {
        // 160x40: sidebar border at row 1, list starts at row 4 and has 33 rows.
        assert_eq!(service_at_position((160, 40), 10, 4, 0, 9), Some(0));
        assert_eq!(service_at_position((160, 40), 10, 12, 0, 9), Some(8));
        assert_eq!(service_at_position((160, 40), 10, 13, 0, 9), None);
        assert_eq!(service_at_position((160, 40), 42, 4, 0, 9), None);
        assert_eq!(service_at_position((160, 40), 0, 4, 0, 9), None);
        assert_eq!(service_at_position((160, 40), 10, 3, 0, 9), None);
        assert_eq!(service_at_position((160, 40), 10, 4, 0, 0), None);
    }

    #[test]
    fn mouse_hit_testing_follows_a_scrolled_window() {
        // 80x12: inner list starts at row 4 and has 5 rows.
        // 20 services with index 12 selected => window starts at 12 - 2 = 10.
        assert_eq!(service_at_position((80, 12), 5, 4, 12, 20), Some(10));
        assert_eq!(service_at_position((80, 12), 5, 8, 12, 20), Some(14));
        assert_eq!(service_at_position((80, 12), 5, 9, 12, 20), None);
    }

    #[test]
    fn legend_drops_low_priority_items_to_fit() {
        let hints = remap_hints(SIDEBAR_HINTS, &Keymap::default());
        let spans = fit_legend(&hints, 60);
        let line = Line::from(spans);
        assert!(line.width() <= 60);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("enter"));
        assert!(!text.contains("1–9"));
    }

    #[test]
    fn legend_keeps_everything_when_wide() {
        let hints = remap_hints(SIDEBAR_HINTS, &Keymap::default());
        let spans = fit_legend(&hints, 200);
        let line = Line::from(spans);
        assert_eq!(line.width(), 122);
    }

    #[test]
    fn highlight_line_marks_matches_across_spans() {
        let line = Line::from(vec![
            Span::raw("ok "),
            Span::styled("err", Style::default().fg(Color::Red)),
            Span::raw("or done"),
        ]);
        let out = highlight_line(&line, "ERROR");
        let text: String = out.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "ok error done");
        assert_eq!(out.width(), line.width());
        let hit = Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD | Modifier::REVERSED);
        assert_eq!(out.spans[1].content, "err");
        assert_eq!(out.spans[1].style, hit);
        assert_eq!(out.spans[2].content, "or");
        assert_eq!(out.spans[2].style, hit);
    }

    #[test]
    fn render_smoke_all_states_and_help() {
        use crate::app::{App, Preview};
        use crate::config::{Config, ServiceCfg};
        use crate::tmux::Tmux;
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        use std::path::PathBuf;
        use std::sync::mpsc;

        let mk = |name: &str| ServiceCfg {
            name: name.into(),
            cwd: PathBuf::from("/tmp"),
            cmd: "npm run dev".into(),
            autostart: false,
            stop_timeout_secs: 15,
            env: Vec::new(),
            shell: None,
            groups: Vec::new(),
            depends_on: Vec::new(),
            port: None,
            url: None,
        };
        let cfg = Config {
            path: PathBuf::new(),
            session: "telegram".into(),
            socket: None,
            detach_key: "C-q".into(),
            stop_timeout_secs: 15,
            preview_lines: 500,
            log_dir: None,
            theme: Default::default(),
            notify: false,
            profiles: Default::default(),
            keymap: Default::default(),
            active_profile: None,
            services: vec![mk("core"), mk("messages-db"), mk("max-bot")],
        };
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(&cfg, vec![None, None, None], Tmux::new(None), tx, None);
        app.set_terminal_size(100, 30);
        app.services[0].state = ServiceState::Running("node".into());
        app.services[0].preview = Preview {
            text: Text::from(vec![
                Line::from("READY listening on :19000"),
                Line::from("INFO ok"),
            ]),
            lines: 2,
            scroll_from_bottom: 0,
            follow: true,
            new_lines: 0,
        };
        app.services[1].state = ServiceState::Idle;
        app.services[2].state = ServiceState::Missing;

        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        for size in [(100u16, 30u16), (80, 24), (160, 40)] {
            app.set_terminal_size(size.0, size.1);
            terminal.backend_mut().resize(size.0, size.1);
            for (idx, focus, interactive) in [
                (0, Focus::Sidebar, false),
                (0, Focus::Preview, false),
                (0, Focus::Preview, true),
                (1, Focus::Sidebar, false),
                (2, Focus::Preview, false),
            ] {
                app.selected = idx;
                app.focus = focus;
                app.interactive = interactive;
                terminal.draw(|f| render(f, &app)).unwrap();
            }
        }
        app.selected = 0;
        app.focus = Focus::Sidebar;
        app.interactive = false;
        app.help_open = true;
        app.set_terminal_size(80, 24);
        terminal.backend_mut().resize(80, 24);
        terminal.draw(|f| render(f, &app)).unwrap();
        app.help_open = false;
        app.mode = Mode::ConfirmKill;
        app.set_msg("core: still running after 20s, press x or r to send Ctrl+C again");
        terminal.draw(|f| render(f, &app)).unwrap();
        app.mode = Mode::Normal;
        let entries = vec![
            WorkspaceEntry {
                path: PathBuf::from("/tmp/a/tux.json"),
                session: "alpha".into(),
                services: 2,
            },
            WorkspaceEntry {
                path: PathBuf::from("/tmp/b/tux.json"),
                session: "beta".into(),
                services: 1,
            },
        ];
        terminal
            .draw(|f| render_workspace_picker(f, &entries, 0))
            .unwrap();
    }

    #[test]
    fn editing_field_keeps_tail_and_cursor_visible() {
        let out = field_with_cursor(" cmd  ", "abcdefghijklmnop", 10);
        assert_eq!(out, " cmd  …op▌");
        assert_eq!(out.chars().count(), 10);
        assert_eq!(field_with_cursor(" > ", "short", 30), " > short▌");
    }
}
