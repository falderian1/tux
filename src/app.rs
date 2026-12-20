use crate::config::Config;
use crate::poller::{PollCmd, PollMsg};
use crate::state::{
    advance, appended_lines, clamp_scroll, restart_key, scroll_down, scroll_home, scroll_up,
    start_key, stop_key, Action, Op, ServiceState,
};
use crate::tmux::{self, PaneObs, Tmux};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::text::Text;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Preview {
    pub text: Text<'static>,
    pub lines: usize,
    pub scroll_from_bottom: usize,
    pub follow: bool,
    pub new_lines: usize,
}

impl Default for Preview {
    fn default() -> Self {
        Self {
            text: Text::default(),
            lines: 0,
            scroll_from_bottom: 0,
            follow: true,
            new_lines: 0,
        }
    }
}

impl Preview {
    /// Scroll back. A viewport that already shows every line stays following;
    /// clutter of a no-op scroll must not claim the output is scrolled.
    fn scroll_up_by(&mut self, vp: usize, step: usize) {
        let next = scroll_up(self.scroll_from_bottom, self.lines, vp, step);
        if next > 0 {
            self.follow = false;
        }
        self.scroll_from_bottom = next;
    }

    /// Scroll toward the bottom. New lines still below the viewport are the
    /// only ones left to show in the badge.
    fn scroll_down_by(&mut self, vp: usize, step: usize) {
        let next = scroll_down(self.scroll_from_bottom, self.lines, vp, step);
        self.scroll_from_bottom = next;
        self.new_lines = self.new_lines.min(next);
    }

    fn scroll_to_top(&mut self, vp: usize) {
        let next = scroll_home(self.lines, vp);
        if next > 0 {
            self.follow = false;
        }
        self.scroll_from_bottom = next;
    }
}

#[derive(Debug, Clone)]
pub struct Service {
    pub cfg: crate::config::ServiceCfg,
    pub ids: Option<(String, String)>,
    pub state: ServiceState,
    pub op: Op,
    pub preview: Preview,
    pub last_command: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    Normal,
    ConfirmKill,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Focus {
    Sidebar,
    Preview,
}

pub struct App {
    pub services: Vec<Service>,
    pub selected: usize,
    pub focus: Focus,
    pub mode: Mode,
    pub help_open: bool,
    pub help_query: String,
    pub help_scroll: usize,
    pub interactive: bool,
    pub term_size: (u16, u16),
    pub status_msg: Option<(String, Instant)>,
    pub preview_size: (u16, u16),
    pub dirty: bool,
    pub quit: bool,
    pub attach_request: Option<usize>,
    pub tmux: Tmux,
    pub session: String,
    pub detach_key: String,
    pub shell_name: String,
    relink_on_next_panes: bool,
    tx: Sender<PollCmd>,
}

impl App {
    pub fn new(
        cfg: &Config,
        ids: Vec<Option<(String, String)>>,
        tmux: Tmux,
        tx: Sender<PollCmd>,
        initial_msg: Option<String>,
    ) -> Self {
        let shell_name = std::env::var("SHELL")
            .ok()
            .and_then(|s| s.rsplit('/').next().map(|x| x.to_string()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "shell".to_string());
        let services = cfg
            .services
            .iter()
            .enumerate()
            .map(|(i, scfg)| Service {
                cfg: scfg.clone(),
                ids: ids.get(i).cloned().flatten(),
                state: ServiceState::Unknown,
                op: Op::None,
                preview: Preview::default(),
                last_command: String::new(),
            })
            .collect();
        Self {
            services,
            selected: 0,
            focus: Focus::Sidebar,
            mode: Mode::Normal,
            help_open: false,
            help_query: String::new(),
            help_scroll: 0,
            interactive: false,
            term_size: (0, 0),
            status_msg: initial_msg.map(|m| (m, Instant::now())),
            preview_size: (0, 0),
            dirty: true,
            quit: false,
            attach_request: None,
            tmux,
            session: cfg.session.clone(),
            detach_key: cfg.detach_key.clone(),
            shell_name,
            relink_on_next_panes: false,
            tx,
        }
    }

    pub fn selected_service(&self) -> &Service {
        &self.services[self.selected]
    }

    pub fn set_msg(&mut self, msg: impl Into<String>) {
        self.status_msg = Some((msg.into(), Instant::now()));
    }

    fn report(&mut self, r: anyhow::Result<()>) {
        if let Err(e) = r {
            self.set_msg(format!("{e}"));
        }
    }

    /// Compute preview inner size from terminal size and notify poller.
    pub fn set_terminal_size(&mut self, width: u16, height: u16) {
        let size_changed = self.term_size != (width, height);
        self.term_size = (width, height);
        let (cols, rows) = crate::ui::preview_inner_size(width, height);
        if self.preview_size != (cols, rows) {
            self.preview_size = (cols, rows);
            let _ = self.tx.send(PollCmd::Resize { cols, rows });
            self.clamp_previews();
            self.dirty = true;
        } else if size_changed {
            self.dirty = true;
        }
    }

    fn viewport(&self) -> usize {
        self.preview_size.1.max(1) as usize
    }

    fn clamp_previews(&mut self) {
        let vp = self.viewport();
        for s in &mut self.services {
            s.preview.scroll_from_bottom =
                clamp_scroll(s.preview.scroll_from_bottom, s.preview.lines, vp);
            s.preview.new_lines = s.preview.new_lines.min(s.preview.scroll_from_bottom);
        }
    }

    fn select(&mut self, idx: usize) {
        let idx = idx.min(self.services.len().saturating_sub(1));
        if idx == self.selected {
            return;
        }
        self.selected = idx;
        self.clamp_previews();
        self.request_capture_for_selected();
        self.dirty = true;
    }

    pub fn request_capture_for_selected(&mut self) {
        if let Some((w, p)) = self.selected_service().ids.clone() {
            let _ = self.tx.send(PollCmd::Select {
                window_id: w,
                pane_id: p,
            });
        }
    }

    /// Keep the root-table Alt+1..9 bindings in sync with the current window ids.
    pub fn refresh_window_keys(&self) {
        let windows: Vec<Option<String>> = self
            .services
            .iter()
            .map(|s| s.ids.as_ref().map(|(w, _)| w.clone()))
            .collect();
        self.tmux.bind_window_keys(&windows, &self.detach_key);
    }

    pub fn tick(&mut self, now: Instant) {
        if let Some((_, t)) = &self.status_msg {
            if now.duration_since(*t) > Duration::from_secs(3) {
                self.status_msg = None;
                self.dirty = true;
            }
        }
    }

    pub fn apply(&mut self, msg: PollMsg, now: Instant) {
        match msg {
            PollMsg::Panes(obs) => {
                let selected = self.selected;
                let allow_relink = self.relink_on_next_panes;
                let mut ids_changed = false;
                for i in 0..self.services.len() {
                    let timeout = Duration::from_secs(self.services[i].cfg.stop_timeout_secs);
                    let ids = self.services[i].ids.clone();
                    let found: Option<&PaneObs> = match &ids {
                        Some((w, p)) => obs
                            .iter()
                            .find(|o| &o.window_id == w && &o.pane_id == p)
                            .or_else(|| obs.iter().find(|o| &o.pane_id == p)),
                        // Name-based relinking is only allowed for the first
                        // poll after a confirmed session loss, never after a
                        // single vanished window.
                        None if allow_relink => obs
                            .iter()
                            .find(|o| o.window_name == self.services[i].cfg.name),
                        None => None,
                    };
                    let observed = crate::state::classify(found);
                    if matches!(observed, ServiceState::Running(_)) {
                        if let ServiceState::Running(c) = &observed {
                            self.services[i].last_command = c.clone();
                        }
                    }
                    let (state, op, actions) = advance(
                        self.services[i].state.clone(),
                        self.services[i].op,
                        observed,
                        now,
                        timeout,
                    );
                    if matches!(state, ServiceState::Missing) {
                        if self.services[i].ids.is_some() {
                            ids_changed = true;
                        }
                        self.services[i].ids = None;
                    } else if let Some(o) = found {
                        let new_ids = (o.window_id.clone(), o.pane_id.clone());
                        if self.services[i].ids.as_ref() != Some(&new_ids) {
                            ids_changed = true;
                            self.services[i].ids = Some(new_ids.clone());
                            if i == selected {
                                let _ = self.tx.send(PollCmd::Select {
                                    window_id: new_ids.0,
                                    pane_id: new_ids.1,
                                });
                            }
                        }
                    }
                    let changed = state != self.services[i].state || op != self.services[i].op;
                    self.services[i].state = state;
                    self.services[i].op = op;
                    if changed {
                        self.dirty = true;
                    }
                    for act in actions {
                        self.run_action(i, act);
                    }
                }
                if !obs.is_empty() {
                    self.relink_on_next_panes = false;
                }
                if allow_relink && ids_changed {
                    if let Err(e) = self.tmux.configure_session(&self.session, &self.detach_key) {
                        self.set_msg(format!("{e}"));
                    }
                }
                if ids_changed {
                    self.refresh_window_keys();
                }
            }
            PollMsg::SessionLost => {
                let had_ids = self.services.iter().any(|s| s.ids.is_some());
                for s in &mut self.services {
                    s.state = ServiceState::Missing;
                    s.op = Op::None;
                    s.ids = None;
                }
                self.relink_on_next_panes = true;
                if had_ids {
                    self.refresh_window_keys();
                }
                self.dirty = true;
            }
            PollMsg::Capture {
                pane_id,
                text,
                lines,
                history_delta,
            } => {
                let vp = self.viewport();
                let mut hit = false;
                for s in &mut self.services {
                    if s.ids.as_ref().map(|(_, p)| p.as_str()) == Some(pane_id.as_str()) {
                        let old_lines = s.preview.lines;
                        let old_text = std::mem::take(&mut s.preview.text);
                        let added = if !s.preview.follow && lines >= old_lines {
                            appended_lines(&old_text, &text).max(history_delta)
                        } else {
                            0
                        };
                        s.preview.text = text.clone();
                        s.preview.lines = lines;
                        if s.preview.follow {
                            s.preview.scroll_from_bottom = 0;
                            s.preview.new_lines = 0;
                        } else {
                            if lines < old_lines {
                                s.preview.new_lines = 0;
                            } else {
                                s.preview.new_lines = s.preview.new_lines.saturating_add(added);
                            }
                            // Pin the visible lines while the user reads back: new
                            // output grows the offset instead of pushing the view.
                            s.preview.scroll_from_bottom = clamp_scroll(
                                s.preview.scroll_from_bottom.saturating_add(added),
                                lines,
                                vp,
                            );
                            s.preview.new_lines =
                                s.preview.new_lines.min(s.preview.scroll_from_bottom);
                        }
                        hit = true;
                    }
                }
                if hit {
                    self.dirty = true;
                }
            }
            PollMsg::CaptureError(msg) | PollMsg::Warning(msg) => {
                self.set_msg(msg);
                self.dirty = true;
            }
            PollMsg::Error(msg) => {
                for s in &mut self.services {
                    s.state = ServiceState::Unknown;
                }
                self.set_msg(msg);
                self.dirty = true;
            }
        }
    }

    fn run_action(&mut self, idx: usize, act: Action) {
        match act {
            Action::Start => self.start_service(idx),
            Action::SendCtrlC => self.send_ctrl_c(idx),
            Action::SlowNotice { secs } => {
                let t = self.services[idx].cfg.stop_timeout_secs;
                let name = self.services[idx].cfg.name.clone();
                let msg = format!(
                    "{name}: still running after {}s (limit {}s), press x or r to send Ctrl+C again",
                    secs, t
                );
                // Polls arrive every 500ms; only refresh the footer once per second.
                let same = self
                    .status_msg
                    .as_ref()
                    .map(|(m, _)| m == &msg)
                    .unwrap_or(false);
                if !same {
                    self.set_msg(msg);
                }
                self.dirty = true;
            }
        }
    }

    fn ensure_ids(&mut self, idx: usize) -> anyhow::Result<(String, String)> {
        if let Some(ids) = self.services[idx].ids.clone() {
            return Ok(ids);
        }
        let svc = self.services[idx].cfg.clone();
        let ids = tmux::ensure_window(&self.tmux, &self.session, &svc, &self.detach_key)?;
        self.services[idx].ids = Some(ids.clone());
        self.refresh_window_keys();
        if idx == self.selected {
            let _ = self.tx.send(PollCmd::Select {
                window_id: ids.0.clone(),
                pane_id: ids.1.clone(),
            });
        }
        let _ = self.tx.send(PollCmd::Resize {
            cols: self.preview_size.0,
            rows: self.preview_size.1,
        });
        Ok(ids)
    }

    fn start_service(&mut self, idx: usize) {
        let res = (|| -> anyhow::Result<()> {
            let (_, pane_id) = self.ensure_ids(idx)?;
            let svc = &self.services[idx];
            let cwd = svc.cfg.cwd.to_string_lossy().into_owned();
            tmux::start_service(&self.tmux, &cwd, &svc.cfg.cmd, &pane_id)
        })();
        match res {
            Ok(()) => {
                self.services[idx].op = Op::None;
                let name = self.services[idx].cfg.name.clone();
                self.set_msg(format!("{name}: start sent"));
                self.dirty = true;
            }
            Err(e) => self.set_msg(format!("start failed: {e}")),
        }
    }

    fn send_ctrl_c(&mut self, idx: usize) {
        if let Some((_, pane)) = self.services[idx].ids.clone() {
            let r = self.tmux.send_key(&pane, "C-c");
            self.report(r);
        }
    }

    pub fn handle_mouse(&mut self, me: MouseEvent, now: Instant) {
        if self.help_open || self.mode == Mode::ConfirmKill {
            return;
        }
        match me.kind {
            MouseEventKind::ScrollUp => {
                self.focus = Focus::Preview;
                self.scroll_selected(-3);
            }
            MouseEventKind::ScrollDown => {
                self.focus = Focus::Preview;
                self.scroll_selected(3);
            }
            MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left) => {
                let (w, h) = self.term_size;
                // Only the workspace takes clicks; the title bar and footer do not.
                if me.row >= 1 && me.row < h.saturating_sub(1) {
                    if crate::ui::is_narrow(w) {
                        if self.focus == Focus::Sidebar {
                            if let Some(idx) = crate::ui::service_at_position(
                                self.term_size,
                                me.column,
                                me.row,
                                self.selected,
                                self.services.len(),
                            ) {
                                self.select(idx);
                            } else {
                                self.focus = Focus::Preview;
                            }
                        } else {
                            self.focus = Focus::Preview;
                        }
                    } else {
                        let sidebar = crate::ui::sidebar_width(w);
                        if me.column < sidebar {
                            self.focus = Focus::Sidebar;
                            if let Some(idx) = crate::ui::service_at_position(
                                self.term_size,
                                me.column,
                                me.row,
                                self.selected,
                                self.services.len(),
                            ) {
                                self.select(idx);
                            }
                        } else {
                            self.focus = Focus::Preview;
                        }
                    }
                }
            }
            _ => return,
        }
        let _ = now;
        self.dirty = true;
    }

    fn handle_interactive_key(&mut self, key: KeyEvent, now: Instant) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if key.code == KeyCode::Esc || (ctrl && key.code == KeyCode::Char('q')) {
            self.interactive = false;
            self.set_msg("interactive preview closed");
            return;
        }
        if alt {
            if let KeyCode::Char(c @ '1'..='9') = key.code {
                let idx = (c as u8 - b'1') as usize;
                if idx < self.services.len() {
                    self.select(idx);
                }
            }
            // Swallow all other Alt-combos, including a fast Esc followed by a
            // key (which terminals decode as Alt+key), instead of typing them.
            return;
        }
        let Some((_, pane)) = self.services[self.selected].ids.clone() else {
            self.interactive = false;
            self.set_msg("service is missing: press s to recreate it");
            return;
        };
        let res = match key.code {
            KeyCode::Enter => self.tmux.send_key(&pane, "Enter"),
            KeyCode::Backspace => self.tmux.send_key(&pane, "BSpace"),
            KeyCode::Tab => self.tmux.send_key(&pane, "Tab"),
            KeyCode::Up => self.tmux.send_key(&pane, "Up"),
            KeyCode::Down => self.tmux.send_key(&pane, "Down"),
            KeyCode::Left => self.tmux.send_key(&pane, "Left"),
            KeyCode::Right => self.tmux.send_key(&pane, "Right"),
            KeyCode::Home => self.tmux.send_key(&pane, "Home"),
            KeyCode::End => self.tmux.send_key(&pane, "End"),
            KeyCode::PageUp => self.tmux.send_key(&pane, "PageUp"),
            KeyCode::PageDown => self.tmux.send_key(&pane, "PageDown"),
            KeyCode::Delete => self.tmux.send_key(&pane, "DC"),
            KeyCode::Char(c) if ctrl => {
                let k = format!("C-{}", c.to_ascii_lowercase());
                self.tmux.send_key(&pane, &k)
            }
            KeyCode::Char(c) => self.tmux.send_literal(&pane, &c.to_string()),
            _ => Ok(()),
        };
        if let Err(e) = res {
            self.set_msg(format!("send failed: {e}"));
        }
        let _ = self.tx.send(PollCmd::CaptureNow);
        let _ = now;
    }

    fn scroll_selected_lines(&mut self, up: bool) {
        let vp = self.viewport();
        let svc = &mut self.services[self.selected];
        if up {
            svc.preview.scroll_up_by(vp, 1);
        } else {
            svc.preview.scroll_down_by(vp, 1);
        }
    }

    fn scroll_selected(&mut self, delta: i32) {
        let vp = self.viewport();
        let svc = &mut self.services[self.selected];
        if delta < 0 {
            svc.preview.scroll_up_by(vp, (-delta) as usize);
        } else {
            svc.preview.scroll_down_by(vp, delta as usize);
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, now: Instant) {
        self.dirty = true;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if self.help_open {
            match key.code {
                KeyCode::Esc => {
                    self.help_open = false;
                    self.help_query.clear();
                    self.help_scroll = 0;
                }
                KeyCode::Backspace => {
                    self.help_query.pop();
                    self.help_scroll = 0;
                }
                KeyCode::Char('u') if ctrl => {
                    self.help_query.clear();
                    self.help_scroll = 0;
                }
                KeyCode::Up => self.help_scroll = self.help_scroll.saturating_sub(1),
                KeyCode::Down => self.help_scroll = self.help_scroll.saturating_add(1),
                KeyCode::PageUp => self.help_scroll = self.help_scroll.saturating_sub(5),
                KeyCode::PageDown => self.help_scroll = self.help_scroll.saturating_add(5),
                KeyCode::Home => self.help_scroll = 0,
                KeyCode::End => self.help_scroll = usize::MAX / 2,
                KeyCode::Char(c) if !ctrl && !alt => {
                    self.help_query.push(c);
                    self.help_scroll = 0;
                }
                _ => {}
            }
            return;
        }
        if self.interactive {
            self.handle_interactive_key(key, now);
            return;
        }
        if self.mode == Mode::ConfirmKill {
            if !ctrl && !alt && (key.code == KeyCode::Char('y') || key.code == KeyCode::Char('Y')) {
                self.mode = Mode::Normal;
                let r = self.tmux.kill_session(&self.session);
                match r {
                    Ok(()) => {
                        self.quit = true;
                        let _ = self.tx.send(PollCmd::Shutdown);
                    }
                    Err(e) => self.set_msg(format!("kill failed: {e}")),
                }
            } else {
                self.mode = Mode::Normal;
                self.set_msg("kill cancelled");
            }
            return;
        }

        match key.code {
            KeyCode::Tab | KeyCode::BackTab if !ctrl && !alt => {
                self.focus = match self.focus {
                    Focus::Sidebar => Focus::Preview,
                    Focus::Preview => Focus::Sidebar,
                };
            }
            KeyCode::Char('h') if !ctrl && !alt => self.focus = Focus::Sidebar,
            KeyCode::Char('l') if !ctrl && !alt => self.focus = Focus::Preview,
            KeyCode::Esc if !ctrl && !alt && self.focus == Focus::Preview => {
                self.focus = Focus::Sidebar;
            }
            KeyCode::Esc
                if !ctrl
                    && !alt
                    && self.focus == Focus::Sidebar
                    && crate::ui::is_narrow(self.term_size.0) =>
            {
                self.focus = Focus::Preview;
            }
            KeyCode::Char('c') if ctrl && !alt => {
                self.set_msg("q quits, x stops the selected service");
            }
            KeyCode::Char('q') if !ctrl && !alt => {
                self.quit = true;
                let _ = self.tx.send(PollCmd::Shutdown);
            }
            KeyCode::Char('?') if !ctrl && !alt => {
                self.help_open = true;
                self.help_query.clear();
                self.help_scroll = 0;
            }
            KeyCode::Char('X') if !ctrl && !alt => {
                self.mode = Mode::ConfirmKill;
            }
            KeyCode::Char(c @ '1'..='9') if !ctrl && !alt => {
                let idx = (c as u8 - b'1') as usize;
                if idx < self.services.len() {
                    self.select(idx);
                }
            }
            KeyCode::Char('j') if !ctrl && !alt => match self.focus {
                Focus::Sidebar => {
                    if self.selected + 1 < self.services.len() {
                        self.select(self.selected + 1);
                    }
                }
                Focus::Preview => self.scroll_selected_lines(false),
            },
            KeyCode::Down if !ctrl && !alt => match self.focus {
                Focus::Sidebar => {
                    if self.selected + 1 < self.services.len() {
                        self.select(self.selected + 1);
                    }
                }
                Focus::Preview => self.scroll_selected_lines(false),
            },
            KeyCode::Char('k') if !ctrl && !alt => match self.focus {
                Focus::Sidebar => {
                    if self.selected > 0 {
                        self.select(self.selected - 1);
                    }
                }
                Focus::Preview => self.scroll_selected_lines(true),
            },
            KeyCode::Up if !ctrl && !alt => match self.focus {
                Focus::Sidebar => {
                    if self.selected > 0 {
                        self.select(self.selected - 1);
                    }
                }
                Focus::Preview => self.scroll_selected_lines(true),
            },
            KeyCode::Enter if !ctrl && !alt => {
                if self.selected_service().ids.is_some() {
                    if self.focus == Focus::Preview {
                        self.interactive = true;
                        self.set_msg("interactive preview: keys go to pane, Esc/Ctrl+q exits");
                    } else {
                        self.attach_request = Some(self.selected);
                    }
                } else {
                    self.set_msg("service is missing: press s to recreate it");
                }
            }
            KeyCode::Char('s') if !ctrl && !alt => {
                let idx = self.selected;
                match start_key(&self.services[idx].state) {
                    Ok(acts) => {
                        for a in acts {
                            if matches!(a, Action::Start) {
                                self.start_service(idx);
                            }
                        }
                    }
                    Err(msg) => self.set_msg(msg),
                }
            }
            KeyCode::Char('x') if !ctrl && !alt => {
                let idx = self.selected;
                match stop_key(&self.services[idx].state, self.services[idx].op, now) {
                    Ok((op, acts)) => {
                        self.services[idx].op = op;
                        for a in acts {
                            if matches!(a, Action::SendCtrlC) {
                                self.send_ctrl_c(idx);
                            }
                        }
                    }
                    Err(msg) => self.set_msg(msg),
                }
            }
            KeyCode::Char('r') if !ctrl && !alt => {
                let idx = self.selected;
                let (op, acts) = restart_key(&self.services[idx].state, self.services[idx].op, now);
                self.services[idx].op = op;
                for a in acts {
                    match a {
                        Action::SendCtrlC => self.send_ctrl_c(idx),
                        Action::Start => self.start_service(idx),
                        Action::SlowNotice { .. } => {}
                    }
                }
            }
            KeyCode::Char('d') if ctrl && !alt => {
                let half = (self.viewport() / 2).max(1) as i32;
                self.scroll_selected(half);
            }
            KeyCode::Char('u') if ctrl && !alt => {
                let half = (self.viewport() / 2).max(1) as i32;
                self.scroll_selected(-half);
            }
            KeyCode::Char('f') if ctrl && !alt => {
                let page = self.viewport().max(1) as i32;
                self.scroll_selected(page);
            }
            KeyCode::Char('b') if ctrl && !alt => {
                let page = self.viewport().max(1) as i32;
                self.scroll_selected(-page);
            }
            KeyCode::Char('e') if ctrl && !alt => self.scroll_selected(1),
            KeyCode::Char('y') if ctrl && !alt => self.scroll_selected(-1),
            KeyCode::PageUp if !ctrl && !alt => {
                let vp = self.viewport();
                self.services[self.selected].preview.scroll_up_by(vp, vp);
            }
            KeyCode::PageDown if !ctrl && !alt => {
                let vp = self.viewport();
                self.services[self.selected].preview.scroll_down_by(vp, vp);
            }
            KeyCode::Home if !ctrl && !alt => {
                let vp = self.viewport();
                self.services[self.selected].preview.scroll_to_top(vp);
            }
            KeyCode::End if !ctrl && !alt => {
                let svc = &mut self.services[self.selected];
                svc.preview.follow = true;
                svc.preview.scroll_from_bottom = 0;
                svc.preview.new_lines = 0;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, ServiceCfg};
    use crate::tmux::PaneObs;
    use std::sync::mpsc;

    fn test_cfg() -> Config {
        let svc = |name: &str| ServiceCfg {
            name: name.into(),
            cwd: std::path::PathBuf::from("/tmp"),
            cmd: "sleep 30".into(),
            autostart: false,
            stop_timeout_secs: 15,
            env: Vec::new(),
        };
        Config {
            path: std::path::PathBuf::new(),
            session: "s".into(),
            socket: None,
            detach_key: "C-q".into(),
            stop_timeout_secs: 15,
            preview_lines: 500,
            services: vec![svc("alpha"), svc("beta")],
        }
    }

    fn obs(window_name: &str, window_id: &str, pane_id: &str) -> PaneObs {
        PaneObs {
            pane_id: pane_id.into(),
            window_id: window_id.into(),
            window_name: window_name.into(),
            pid: 100,
            dead: false,
            command: "node".into(),
            shell_in_foreground: Some(false),
        }
    }

    fn app_with_cfg() -> (App, mpsc::Receiver<PollCmd>) {
        let (tx, rx) = mpsc::channel();
        let app = App::new(&test_cfg(), vec![None, None], Tmux::new(None), tx, None);
        (app, rx)
    }

    #[test]
    fn relinks_service_by_window_name_after_ids_are_lost() {
        let (tx, rx) = mpsc::channel();
        let app = App::new(
            &test_cfg(),
            vec![
                Some(("@0".into(), "%0".into())),
                Some(("@1".into(), "%1".into())),
            ],
            Tmux::new(None),
            tx,
            None,
        );
        let mut app = app;
        let now = Instant::now();
        app.apply(
            PollMsg::Panes(vec![obs("alpha", "@0", "%0"), obs("beta", "@1", "%1")]),
            now,
        );
        assert!(matches!(app.services[0].state, ServiceState::Running(_)));
        assert_eq!(app.services[0].ids, Some(("@0".into(), "%0".into())));

        // Confirmed session loss clears ids, marks Missing, enables one relink.
        app.apply(PollMsg::SessionLost, now);
        assert_eq!(app.services[0].state, ServiceState::Missing);
        assert_eq!(app.services[0].ids, None);

        // Next poll finds the window again by name and re-links it.
        app.apply(PollMsg::Panes(vec![obs("alpha", "@2", "%2")]), now);
        assert!(matches!(app.services[0].state, ServiceState::Running(_)));
        assert_eq!(app.services[0].ids, Some(("@2".into(), "%2".into())));
        // Selected service asks the poller to follow the new pane.
        match rx.try_recv() {
            Ok(PollCmd::Select { window_id, pane_id }) => {
                assert_eq!((window_id.as_str(), pane_id.as_str()), ("@2", "%2"))
            }
            _ => panic!("expected Select for relinked selected service"),
        }
        // beta has no matching window in this poll.
        assert_eq!(app.services[1].state, ServiceState::Missing);
    }

    #[test]
    fn does_not_relink_by_name_after_window_only_loss() {
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(
            &test_cfg(),
            vec![
                Some(("@0".into(), "%0".into())),
                Some(("@1".into(), "%1".into())),
            ],
            Tmux::new(None),
            tx,
            None,
        );
        let now = Instant::now();
        app.apply(
            PollMsg::Panes(vec![obs("alpha", "@0", "%0"), obs("beta", "@1", "%1")]),
            now,
        );
        // Alpha's window vanishes while the session stays alive.
        app.apply(PollMsg::Panes(vec![obs("beta", "@1", "%1")]), now);
        assert_eq!(app.services[0].state, ServiceState::Missing);
        assert_eq!(app.services[0].ids, None);
        while rx.try_recv().is_ok() {}

        // A user-created window named alpha must not be adopted.
        app.apply(
            PollMsg::Panes(vec![obs("alpha", "@9", "%9"), obs("beta", "@1", "%1")]),
            now,
        );
        assert_eq!(app.services[0].state, ServiceState::Missing);
        assert_eq!(app.services[0].ids, None);
        assert!(rx.try_recv().is_err(), "must not Select unrelated window");
    }

    #[test]
    fn relink_name_adopts_only_once_after_session_loss() {
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            &test_cfg(),
            vec![
                Some(("@0".into(), "%0".into())),
                Some(("@1".into(), "%1".into())),
            ],
            Tmux::new(None),
            tx,
            None,
        );
        let now = Instant::now();
        app.apply(PollMsg::SessionLost, now);
        app.apply(
            PollMsg::Panes(vec![obs("alpha", "@2", "%2"), obs("beta", "@3", "%3")]),
            now,
        );
        assert!(matches!(app.services[0].state, ServiceState::Running(_)));
        assert!(matches!(app.services[1].state, ServiceState::Running(_)));

        // Later window-only loss must not relink again.
        app.apply(PollMsg::Panes(vec![obs("beta", "@3", "%3")]), now);
        assert_eq!(app.services[0].ids, None);
        app.apply(
            PollMsg::Panes(vec![obs("alpha", "@9", "%9"), obs("beta", "@3", "%3")]),
            now,
        );
        assert_eq!(app.services[0].state, ServiceState::Missing);
        assert_eq!(app.services[0].ids, None);
    }

    #[test]
    fn session_lost_clears_stopping_op_and_ids() {
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            &test_cfg(),
            vec![Some(("@0".into(), "%0".into()))],
            Tmux::new(None),
            tx,
            None,
        );
        app.services[0].op = Op::Stopping {
            since: Instant::now(),
            restart: true,
        };
        app.apply(PollMsg::SessionLost, Instant::now());
        assert_eq!(app.services[0].state, ServiceState::Missing);
        assert_eq!(app.services[0].op, Op::None);
        assert_eq!(app.services[0].ids, None);
    }

    #[test]
    fn capture_error_sets_footer_without_state_change() {
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            &test_cfg(),
            vec![Some(("@0".into(), "%0".into()))],
            Tmux::new(None),
            tx,
            None,
        );
        let now = Instant::now();
        app.apply(PollMsg::Panes(vec![obs("alpha", "@0", "%0")]), now);
        app.dirty = false;
        app.apply(
            PollMsg::CaptureError("preview capture failed: boom".into()),
            now,
        );
        assert_eq!(app.services[0].state, ServiceState::Running("node".into()));
        assert_eq!(app.services[0].ids, Some(("@0".into(), "%0".into())));
        assert_eq!(
            app.status_msg.as_ref().map(|(m, _)| m.as_str()),
            Some("preview capture failed: boom")
        );
        assert!(app.dirty);
    }

    #[test]
    fn session_lost_keeps_relink_armed_across_empty_polls() {
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(
            &test_cfg(),
            vec![Some(("@0".into(), "%0".into()))],
            Tmux::new(None),
            tx,
            None,
        );
        let now = Instant::now();
        app.apply(PollMsg::Panes(vec![obs("alpha", "@0", "%0")]), now);
        while rx.try_recv().is_ok() {}
        app.apply(PollMsg::SessionLost, now);
        app.apply(PollMsg::Panes(vec![]), now);
        assert_eq!(app.services[0].state, ServiceState::Missing);
        assert_eq!(app.services[0].ids, None);
        app.apply(PollMsg::Panes(vec![obs("alpha", "@2", "%2")]), now);
        assert!(matches!(app.services[0].state, ServiceState::Running(_)));
        assert_eq!(app.services[0].ids, Some(("@2".into(), "%2".into())));
        assert!(matches!(rx.try_recv(), Ok(PollCmd::Select { .. })));
    }

    #[test]
    fn stale_empty_poll_while_ids_known_does_not_arm_relink() {
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(
            &test_cfg(),
            vec![Some(("@0".into(), "%0".into()))],
            Tmux::new(None),
            tx,
            None,
        );
        let now = Instant::now();
        app.apply(PollMsg::Panes(vec![obs("alpha", "@0", "%0")]), now);
        while rx.try_recv().is_ok() {}
        app.apply(PollMsg::Panes(vec![]), now);
        assert_eq!(app.services[0].state, ServiceState::Missing);
        assert_eq!(app.services[0].ids, None);
        app.apply(PollMsg::Panes(vec![obs("alpha", "@9", "%9")]), now);
        assert_eq!(app.services[0].state, ServiceState::Missing);
        assert_eq!(app.services[0].ids, None);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn panes_empty_without_session_lost_does_not_relink() {
        let (mut app, _rx) = app_with_cfg();
        app.apply(PollMsg::Panes(vec![]), Instant::now());
        app.apply(
            PollMsg::Panes(vec![obs("alpha", "@0", "%0")]),
            Instant::now(),
        );
        assert_eq!(app.services[0].state, ServiceState::Missing);
        assert_eq!(app.services[0].ids, None);
    }

    #[test]
    fn relink_ignores_windows_with_other_names() {
        let (mut app, _rx) = app_with_cfg();
        app.apply(PollMsg::SessionLost, Instant::now());
        app.apply(
            PollMsg::Panes(vec![obs("gamma", "@5", "%5")]),
            Instant::now(),
        );
        assert_eq!(app.services[0].ids, None);
        assert_eq!(app.services[0].state, ServiceState::Missing);
    }
}
