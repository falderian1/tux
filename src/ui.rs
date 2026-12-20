//! Signal Board renderer.
//!
//! Colour policy: every colour is owned by the terminal theme. The UI only asks for
//! `Color::Reset` or named ANSI slots (Red, Green, Yellow, Cyan, and DarkGray for
//! structural lines and borders) and relies on REVERSED, BOLD and DIM modifiers.
//! There is no RGB, no fixed hex and no forced background colour anywhere in the TUI.

use crate::app::{App, Focus, Mode, Service};
use crate::state::{max_scroll, visible_range, Op, ServiceState};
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

type Hint = (&'static str, &'static str, u8);

const SIDEBAR_HINTS: &[Hint] = &[
    ("1–9", "select", 2),
    ("j/k", "move", 2),
    ("enter", "attach", 0),
    ("s", "start", 0),
    ("x", "stop", 0),
    ("r", "restart", 0),
    ("tab", "output", 1),
    ("h/l", "panes", 2),
    ("?", "help", 0),
    ("q", "quit", 0),
];

const PREVIEW_HINTS: &[Hint] = &[
    ("1–9", "select", 2),
    ("j/k", "scroll", 0),
    ("PgUp/PgDn", "page", 1),
    ("C-d/C-u", "half", 2),
    ("C-f/C-b", "page", 2),
    ("Home/End", "top/follow", 2),
    ("wheel", "scroll", 2),
    ("enter", "type", 0),
    ("tab", "services", 1),
    ("h/l", "panes", 2),
    ("?", "help", 0),
    ("q", "quit", 0),
];

const NARROW_SIDEBAR_HINTS: &[Hint] = &[
    ("j/k", "move", 2),
    ("tab", "output", 1),
    ("?", "help", 0),
    ("q", "quit", 0),
];

const NARROW_PREVIEW_HINTS: &[Hint] = &[
    ("j/k", "scroll", 2),
    ("tab", "list", 1),
    ("?", "help", 0),
    ("q", "quit", 0),
];

const INTERACTIVE_HINTS: &[Hint] = &[
    ("keys", "→ pane", 0),
    ("Ctrl+C", "stop", 1),
    ("Alt+1–9", "service", 2),
    ("Esc", "exit typing", 0),
];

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
        ("?", "show this help"),
        ("q", "quit; leave services up"),
        ("X then y", "kill session + services"),
        ("Ctrl+C", "ignored in tux"),
    ],
};

const HELP_SERVICES: HelpSection = HelpSection {
    title: "Services",
    rows: &[
        ("j/k, ↑/↓", "select prev / next"),
        ("Enter", "attach in tmux"),
        ("s", "start / recreate missing"),
        ("x", "stop; again if slow"),
        ("r", "restart via stop + start"),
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
        ("Enter", "type into the pane"),
        ("Esc", "back to services"),
    ],
};

const HELP_ATTACHED: HelpSection = HelpSection {
    title: "Attached pane",
    rows: &[
        ("Alt+1…9", "switch service"),
        ("Ctrl+C", "stop; prompt stays"),
        ("Ctrl+q", "detach back to tux"),
        ("Ctrl+b 0–9", "tmux window switch"),
        ("Ctrl+b [", "tmux copy-mode"),
    ],
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Counts {
    running: usize,
    idle: usize,
    stopping: usize,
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
            item.0,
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
        return StatusInfo {
            glyph: "◌",
            color: Color::Yellow,
            word: "unknown",
            proc: String::new(),
            slow: false,
            dim: true,
        };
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
        ServiceState::Unknown => StatusInfo {
            glyph: "◌",
            color: Color::Yellow,
            word: "unknown",
            proc: String::new(),
            slow: false,
            dim: true,
        },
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
        if matches!(svc.state, ServiceState::Unknown) {
            c.unknown += 1;
            continue;
        }
        if matches!(svc.op, Op::Stopping { .. }) {
            c.stopping += 1;
            continue;
        }
        match svc.state {
            ServiceState::Running(_) => c.running += 1,
            ServiceState::Idle => c.idle += 1,
            ServiceState::Missing => c.missing += 1,
            ServiceState::Unknown => {}
        }
    }
    c
}

// ---------- rendering ----------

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
        render_help(
            frame,
            area,
            &app.detach_key,
            &app.help_query,
            app.help_scroll,
        );
    }
    if app.mode == Mode::ConfirmKill {
        render_confirm_kill(frame, app, area);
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
    let border_type = if focused {
        BorderType::Double
    } else {
        BorderType::Plain
    };
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(border_style);
    let inner = block.inner(outer);
    frame.render_widget(block, outer);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    // header
    let focus_label = if focused { "services" } else { "output" };
    let left = vec![Span::styled(
        " services",
        Style::default().add_modifier(Modifier::BOLD),
    )];
    let right = vec![
        Span::styled("focus ", muted_style()),
        Span::styled(
            focus_label,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];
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
        let n = app.services.len();
        let start = service_window(app.selected, n, visible_h as usize);
        for (offset, idx) in (start..n).take(visible_h as usize).enumerate() {
            let row = Rect::new(inner.x, list_y + offset as u16, inner.width, 1);
            render_service_row(frame, row, app, idx, now);
        }
    }

    // footer note
    let foot_h = u16::from(inner.height >= SIDEBAR_HEADER_H + 2);
    if foot_h > 0 {
        let autostart = app.services.iter().filter(|s| s.cfg.autostart).count();
        let text = if inner.width >= 36 {
            format!(
                " tux.yaml · {} services · {} autostart",
                app.services.len(),
                autostart
            )
        } else {
            format!(" tux.yaml · {} services", app.services.len())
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

    let left = vec![Span::styled(
        " services",
        Style::default().add_modifier(Modifier::BOLD),
    )];
    let right = vec![Span::styled("Esc close ", muted_style())];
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
    let start = service_window(app.selected, total, list_h);
    for (offset, idx) in (start..total).take(list_h).enumerate() {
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
    let border_type = if app.interactive || focused {
        BorderType::Double
    } else {
        BorderType::Plain
    };
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(border_type)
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

fn action_item(key: &'static str, label: &'static str, primary: bool) -> Vec<Span<'static>> {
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
        Span::styled(key, key_style),
        Span::raw(" "),
        Span::styled(label, label_style),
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
                    format!(" still running after {secs}s · x/r Ctrl+C"),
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
                format!("{} ›", svc.cfg.name),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" keys go to pane · Esc exits", muted_style()),
        ]);
        frame.render_widget(Paragraph::new(line), area);
        return;
    }
    let primary = if app.focus == Focus::Preview {
        "type"
    } else {
        "attach"
    };
    let mut items = vec![
        ("enter", primary),
        ("r", "restart"),
        ("x", "stop"),
        ("s", "start"),
    ];
    let sep_w = 3usize;
    let item_w = |(k, l): (&str, &str)| k.chars().count() + 1 + l.chars().count();
    let mut width =
        items.iter().map(|it| item_w(*it)).sum::<usize>() + sep_w * items.len().saturating_sub(1);
    let avail = area.width as usize;
    while items.len() > 1 && width > avail {
        let removed = items.pop().unwrap();
        width = width.saturating_sub(sep_w + item_w(removed));
    }
    let mut left: Vec<Span<'static>> = Vec::new();
    for (i, (k, l)) in items.into_iter().enumerate() {
        if i > 0 {
            left.push(Span::styled(" · ", muted_style()));
        }
        left.extend(action_item(k, l, i == 0));
    }
    let hint = if app.focus == Focus::Preview {
        "enter types into output"
    } else {
        "enter acts on services"
    };
    let hint_w = hint.chars().count() + 3;
    if width + hint_w <= avail {
        left.push(Span::raw(" ".repeat(avail.saturating_sub(width + hint_w))));
        left.push(Span::raw("  "));
        left.push(Span::styled(hint.to_string(), muted_style()));
        left.push(Span::raw(" "));
    }
    frame.render_widget(Paragraph::new(Line::from(left)), area);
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
    let right = vec![Span::styled(short_cwd(&svc.cfg.cwd), muted_style())];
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
    let mut left_title = console_left_title(info, interactive, false);
    let mut right_title = console_right_title(svc, out_of_window, 3);
    for (compact, level) in combos {
        left_title = console_left_title(info, interactive, compact);
        right_title = console_right_title(svc, out_of_window, level);
        if left_title.width() + right_title.width() < titles_w {
            break;
        }
    }
    (left_title, right_title)
}

fn render_console(frame: &mut Frame, app: &App, svc: &Service, info: &StatusInfo, area: Rect) {
    if area.width < 4 || area.height < 3 {
        return;
    }
    let border_style = if app.interactive {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let border_type = if app.interactive {
        BorderType::Double
    } else {
        BorderType::Plain
    };
    let out_of_window = matches!(svc.state, ServiceState::Missing | ServiceState::Unknown);
    let (left_title, right_title) =
        console_titles(svc, info, app.interactive, out_of_window, area.width);
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(border_type)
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
        render_empty_state(frame, body, svc, info);
        return;
    }

    let inner_h = body.height as usize;
    let total = svc.preview.lines;
    let (start, end) = visible_range(total, inner_h, svc.preview.scroll_from_bottom);
    let lines: Vec<Line<'static>> = if inner_h == 0 {
        Vec::new()
    } else {
        svc.preview
            .text
            .lines
            .iter()
            .skip(start)
            .take(end.saturating_sub(start))
            .cloned()
            .collect()
    };
    let show_scrollbar = max_scroll(total, inner_h) > 0 && body.width > 1;
    let text_w = body.width.saturating_sub(u16::from(show_scrollbar));
    frame.render_widget(
        Paragraph::new(Text::from(lines)),
        Rect::new(body.x, body.y, text_w, body.height),
    );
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

fn render_empty_state(frame: &mut Frame, inner: Rect, svc: &Service, info: &StatusInfo) {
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
                "s",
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

fn footer_hints(app: &App, width: u16) -> &'static [Hint] {
    if app.interactive {
        return INTERACTIVE_HINTS;
    }
    match (is_narrow(width), app.focus) {
        (true, Focus::Sidebar) => NARROW_SIDEBAR_HINTS,
        (true, Focus::Preview) => NARROW_PREVIEW_HINTS,
        (false, Focus::Sidebar) => SIDEBAR_HINTS,
        (false, Focus::Preview) => PREVIEW_HINTS,
    }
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
    let session = vec![
        Span::styled("session ", muted_style()),
        Span::styled(
            format!("{} ", app.session),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    let right_w = spans_width(&session);
    let avail = (footer.width as usize).saturating_sub(right_w + 3);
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
        left.extend(fit_legend(footer_hints(app, footer.width), avail));
        left.push(Span::raw(" "));
    }
    let line = two_ends(left, session, footer.width);
    frame.render_widget(Paragraph::new(line), footer);
}

fn render_confirm_kill(frame: &mut Frame, app: &App, area: Rect) {
    if area.width < 16 || area.height < 5 {
        return;
    }
    let w = ((u32::from(area.width) * 2) / 3)
        .max(24)
        .min(u32::from(area.width.saturating_sub(2)))
        .min(68) as u16;
    let h = 9u16.min(area.height.saturating_sub(2)).max(5);
    if w < 16 || h < 5 {
        return;
    }
    let popup = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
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
    let actions = Line::from(vec![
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
    ]);
    let action_y = inner.y + inner.height.saturating_sub(1);
    frame.render_widget(
        Paragraph::new(actions),
        Rect::new(inner.x, action_y, inner.width, 1),
    );
}

// ---------- help ----------

fn help_lines(sections: &[&HelpSection], detach_key: &str, query: &str) -> Vec<Line<'static>> {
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
            let label = if section.title == "Attached pane" && *k == "Ctrl+q" {
                crate::tmux::pretty_key(detach_key)
            } else {
                (*k).to_string()
            };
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

fn render_help(frame: &mut Frame, area: Rect, detach_key: &str, query: &str, scroll: usize) {
    if area.width < 16 || area.height < 6 {
        return;
    }
    // Compact centered popup around 50% of the terminal.
    let w = (area.width / 2)
        .max(24)
        .min(area.width.saturating_sub(2))
        .min(100);
    let h = (area.height / 2)
        .max(8)
        .min(area.height.saturating_sub(2))
        .min(24);
    if w < 10 || h < 6 {
        return;
    }
    let popup = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    frame.render_widget(Clear, popup);

    let sections: [&HelpSection; 4] = [&HELP_GLOBAL, &HELP_SERVICES, &HELP_OUTPUT, &HELP_ATTACHED];
    let all_lines = help_lines(&sections, detach_key, query);
    let inner_h = h.saturating_sub(2);
    let body_h = inner_h.saturating_sub(2) as usize;
    let max_start = all_lines.len().saturating_sub(body_h);
    let start = scroll.min(max_start);
    let end = (start + body_h).min(all_lines.len());
    let title_right = if all_lines.len() > body_h && body_h > 0 {
        format!(" Esc closes  {}-{}/{} ", start + 1, end, all_lines.len())
    } else {
        " Esc closes ".to_string()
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
        let spans = fit_legend(SIDEBAR_HINTS, 18);
        let line = Line::from(spans);
        assert!(line.width() <= 18);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("enter"));
        assert!(!text.contains("1–9"));
    }

    #[test]
    fn legend_keeps_everything_when_wide() {
        let spans = fit_legend(SIDEBAR_HINTS, 200);
        let line = Line::from(spans);
        assert_eq!(line.width(), 101);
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
        };
        let cfg = Config {
            path: PathBuf::new(),
            session: "telegram".into(),
            socket: None,
            detach_key: "C-q".into(),
            stop_timeout_secs: 15,
            preview_lines: 500,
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
    }
}
