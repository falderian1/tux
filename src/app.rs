use crate::backend::{self, Backend, PaneObs, PaneUsage};
use crate::config::{Config, KeyBinding, Keymap, SeverityRule, TaskCfg, Theme, ThemeOverrides};
use crate::editor::{self, EnvEditor, ServiceEditor};
use crate::external_editor::{
    self, EditFailure, EditOutcome, EditRequest, EditTarget, EnvRollback,
};
use crate::poller::{PollCmd, PollMsg};
use crate::snapshot;
use crate::state::{
    advance, appended_lines, clamp_scroll, max_scroll, restart_key, scroll_down, scroll_home,
    scroll_up, start_key, stop_key, visible_range, Action, Op, ServiceState, CPU_HISTORY_LEN,
};
use crate::workspaces::{self, WorkspaceEntry};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::text::Text;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

fn binding_matches(binding: &KeyBinding, code: KeyCode, ctrl: bool, alt: bool) -> bool {
    match binding {
        KeyBinding::Char(c) => !ctrl && !alt && matches!(code, KeyCode::Char(x) if x == *c),
        KeyBinding::Ctrl(c) => {
            ctrl && !alt && matches!(code, KeyCode::Char(x) if x.eq_ignore_ascii_case(c))
        }
        KeyBinding::Alt(c) => alt && !ctrl && matches!(code, KeyCode::Char(x) if x == *c),
        KeyBinding::Named(name) => !ctrl && !alt && named_key_matches(name, code),
        KeyBinding::Range(_, _) => false,
    }
}

fn named_key_matches(name: &str, code: KeyCode) -> bool {
    match name {
        "Enter" => matches!(code, KeyCode::Enter),
        "Esc" => matches!(code, KeyCode::Esc),
        "Tab" => matches!(code, KeyCode::Tab),
        "S-Tab" => matches!(code, KeyCode::BackTab),
        "Up" => matches!(code, KeyCode::Up),
        "Down" => matches!(code, KeyCode::Down),
        "Left" => matches!(code, KeyCode::Left),
        "Right" => matches!(code, KeyCode::Right),
        "Home" => matches!(code, KeyCode::Home),
        "End" => matches!(code, KeyCode::End),
        "PgUp" => matches!(code, KeyCode::PageUp),
        "PgDn" => matches!(code, KeyCode::PageDown),
        "Backspace" => matches!(code, KeyCode::Backspace),
        "Delete" => matches!(code, KeyCode::Delete),
        _ => false,
    }
}

fn event_token(code: KeyCode, ctrl: bool, alt: bool) -> Option<String> {
    match code {
        KeyCode::Char(c) if ctrl && !alt && c.is_ascii_alphabetic() => {
            Some(format!("C-{}", c.to_ascii_lowercase()))
        }
        KeyCode::Char(c) if alt && !ctrl => Some(format!("M-{c}")),
        KeyCode::Char(c) if !ctrl && !alt => Some(c.to_string()),
        KeyCode::Enter if !ctrl && !alt => Some("Enter".into()),
        KeyCode::Esc if !ctrl && !alt => Some("Esc".into()),
        KeyCode::Tab if !ctrl && !alt => Some("Tab".into()),
        KeyCode::BackTab if !ctrl && !alt => Some("S-Tab".into()),
        KeyCode::Up if !ctrl && !alt => Some("Up".into()),
        KeyCode::Down if !ctrl && !alt => Some("Down".into()),
        KeyCode::Left if !ctrl && !alt => Some("Left".into()),
        KeyCode::Right if !ctrl && !alt => Some("Right".into()),
        KeyCode::Home if !ctrl && !alt => Some("Home".into()),
        KeyCode::End if !ctrl && !alt => Some("End".into()),
        KeyCode::PageUp if !ctrl && !alt => Some("PgUp".into()),
        KeyCode::PageDown if !ctrl && !alt => Some("PgDn".into()),
        KeyCode::Backspace if !ctrl && !alt => Some("Backspace".into()),
        KeyCode::Delete if !ctrl && !alt => Some("Delete".into()),
        _ => None,
    }
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogPos {
    pub line: usize,
    pub col: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogSelection {
    pub anchor: LogPos,
    pub head: LogPos,
}

impl LogSelection {
    pub fn normalized(&self) -> (LogPos, LogPos) {
        let a = (self.anchor.line, self.anchor.col);
        let b = (self.head.line, self.head.col);
        if a <= b {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    pub fn bounds_for_line(&self, line: usize, line_len: usize) -> Option<(usize, usize)> {
        let (start, end) = self.normalized();
        if line < start.line || line > end.line {
            return None;
        }
        let from = if line == start.line {
            start.col.min(line_len)
        } else {
            0
        };
        let to = if line == end.line {
            end.col.saturating_add(1).min(line_len)
        } else {
            line_len
        };
        Some((from.min(to), to))
    }
}

#[derive(Debug, Clone)]
pub struct Service {
    pub cfg: crate::config::ServiceCfg,
    pub ids: Option<(String, String)>,
    pub state: ServiceState,
    pub op: Op,
    pub preview: Preview,
    pub cursor: Option<(usize, usize)>,
    pub usage: Option<PaneUsage>,
    pub cpu_history: Vec<u8>,
    pub port_ready: Option<bool>,
    pub last_command: String,
    pub unseen: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    Normal,
    ConfirmKill,
    ConfirmBulk,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingBulk {
    StopAll,
    RestartAll,
    StopGroup(String),
    RestartGroup(String),
}

#[derive(Debug, Clone, Default)]
pub struct GlobalSearch {
    pub query: String,
    pub editing: bool,
    pub selected: usize,
}

#[derive(Debug, Clone)]
pub struct GlobalHit {
    pub service: usize,
    pub line: usize,
    pub text: String,
}

#[derive(Debug, Clone, Default)]
pub struct KeymapEditor {
    pub selected: usize,
    pub capturing: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Focus {
    Sidebar,
    Preview,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteAction {
    StartAll,
    RestartAll,
    StopAll,
    KillAll,
    ReloadConfig,
    SwitchWorkspace,
    CycleTheme,
    SearchLogs,
    CopyLogs,
    StartGroup(String),
    RestartGroup(String),
    StopGroup(String),
    SaveSnapshot,
    RestoreSnapshot,
    OpenUrl,
    EditService,
    NewService,
    EditServiceEnv,
    EditConfigRaw,
    EditEnvRaw,
    ServiceDetails,
    ShowMessages,
    ThemePicker,
    GlobalSearch,
    RebindKeys,
    ToggleSplit,
    ShowOverview,
    MoveServiceUp,
    MoveServiceDown,
    ToggleCollapse,
    RunTask(String),
}

#[derive(Debug, Clone)]
pub struct PaletteItem {
    pub label: String,
    pub detail: String,
    pub action: PaletteAction,
}

fn palette_item(label: &str, detail: &str, action: PaletteAction) -> PaletteItem {
    PaletteItem {
        label: label.to_string(),
        detail: detail.to_string(),
        action,
    }
}

fn base_palette_actions() -> Vec<PaletteItem> {
    vec![
        palette_item(
            "start all services",
            "start every idle / crashed / missing service",
            PaletteAction::StartAll,
        ),
        palette_item(
            "restart all services",
            "stop running services, then start them again",
            PaletteAction::RestartAll,
        ),
        palette_item(
            "stop all services",
            "send Ctrl+C to every running service",
            PaletteAction::StopAll,
        ),
        palette_item(
            "kill session + services",
            "close all service windows (asks to confirm)",
            PaletteAction::KillAll,
        ),
        palette_item(
            "reload config",
            "re-read tux.json on demand (R)",
            PaletteAction::ReloadConfig,
        ),
        palette_item(
            "switch workspace",
            "open the workspace picker (W)",
            PaletteAction::SwitchWorkspace,
        ),
        palette_item(
            "cycle theme",
            "advance to the next of 14 themes",
            PaletteAction::CycleTheme,
        ),
        palette_item(
            "search logs",
            "find in output, highlight matches (/)",
            PaletteAction::SearchLogs,
        ),
        palette_item(
            "copy logs",
            "copy selection or visible output (y)",
            PaletteAction::CopyLogs,
        ),
        palette_item(
            "save snapshot",
            "save workspace, layout, filters, scroll and theme",
            PaletteAction::SaveSnapshot,
        ),
        palette_item(
            "restore snapshot",
            "restore saved workspace, layout, filters and scroll",
            PaletteAction::RestoreSnapshot,
        ),
        palette_item(
            "open service URL",
            "open configured url or localhost port (o)",
            PaletteAction::OpenUrl,
        ),
        palette_item(
            "edit service config",
            "edit fields for selected service and save",
            PaletteAction::EditService,
        ),
        palette_item(
            "add new service",
            "append a service entry and start it",
            PaletteAction::NewService,
        ),
        palette_item(
            "edit service env vars",
            "edit .env or inline env for selected service",
            PaletteAction::EditServiceEnv,
        ),
        palette_item(
            "edit config in $EDITOR",
            "open raw tux.json in $VISUAL/$EDITOR (E)",
            PaletteAction::EditConfigRaw,
        ),
        palette_item(
            "edit env file in $EDITOR",
            "open selected service env_file or .env raw",
            PaletteAction::EditEnvRaw,
        ),
        palette_item(
            "service details",
            "show the full config and dependency state (i)",
            PaletteAction::ServiceDetails,
        ),
        palette_item(
            "message history",
            "review recent status and error messages (m)",
            PaletteAction::ShowMessages,
        ),
        palette_item(
            "preview themes",
            "browse all 14 themes with a live preview (t)",
            PaletteAction::ThemePicker,
        ),
        palette_item(
            "search all logs",
            "find a match across every service (S)",
            PaletteAction::GlobalSearch,
        ),
        palette_item(
            "rebind keys",
            "change key bindings and write tux.json (K)",
            PaletteAction::RebindKeys,
        ),
        palette_item(
            "toggle split stage",
            "show selected and next service side by side (\\)",
            PaletteAction::ToggleSplit,
        ),
        palette_item(
            "overview grid",
            "dashboard of every service state and port (g)",
            PaletteAction::ShowOverview,
        ),
        palette_item(
            "move service up",
            "reorder the selected service and save tux.json ([)",
            PaletteAction::MoveServiceUp,
        ),
        palette_item(
            "move service down",
            "reorder the selected service and save tux.json (])",
            PaletteAction::MoveServiceDown,
        ),
        palette_item(
            "collapse group",
            "fold or unfold the selected service group (c)",
            PaletteAction::ToggleCollapse,
        ),
    ]
}

#[derive(Debug, Clone, Default)]
pub struct WorkspacePicker {
    pub entries: Vec<WorkspaceEntry>,
    pub selected: usize,
}

pub struct App {
    pub services: Vec<Service>,
    pub selected: usize,
    pub focus: Focus,
    pub mode: Mode,
    pub help_open: bool,
    pub help_query: String,
    pub help_scroll: usize,
    pub search_query: String,
    pub search_editing: bool,
    pub search_line: Option<usize>,
    pub filter_query: String,
    pub filter_editing: bool,
    filter_orig: Option<usize>,
    pub selection_keyboard: bool,
    pub selection: Option<LogSelection>,
    selection_pending: Option<LogPos>,
    pub theme: Theme,
    pub keymap: Keymap,
    pub active_profile: Option<String>,
    pub notify: bool,
    pub notify_request: Option<(String, String)>,
    pub open_request: Option<String>,
    pub task_request: Option<TaskCfg>,
    pub palette_open: bool,
    pub palette_query: String,
    pub palette_selected: usize,
    pub service_editor: Option<ServiceEditor>,
    pub env_editor: Option<EnvEditor>,
    pub edit_request: Option<EditRequest>,
    pub edit_failure: Option<EditFailure>,
    pub copy_request: Option<String>,
    pub workspace_picker: Option<WorkspacePicker>,
    pub workspace_request: Option<PathBuf>,
    pub config_path: PathBuf,
    pub tasks: Vec<TaskCfg>,
    pub log_dir: Option<PathBuf>,
    pub interactive: bool,
    pub term_size: (u16, u16),
    pub status_msg: Option<(String, Instant)>,
    queued_msgs: Vec<String>,
    pub msg_history: Vec<String>,
    pub status_pinned: bool,
    pub messages_open: bool,
    pub messages_scroll: usize,
    pub details_open: bool,
    pub details_scroll: usize,
    pub zoom: bool,
    pub theme_picker: Option<usize>,
    theme_before_picker: Option<Theme>,
    pub theme_override: bool,
    pub pending_bulk: Option<PendingBulk>,
    pub global_search: Option<GlobalSearch>,
    pub keymap_editor: Option<KeymapEditor>,
    pub split: bool,
    pub overview: Option<usize>,
    pub collapsed_groups: BTreeSet<String>,
    pub severity: Vec<SeverityRule>,
    pub theme_overrides: ThemeOverrides,
    pub preview_size: (u16, u16),
    pub dirty: bool,
    pub quit: bool,
    pub backend: Backend,
    pub session: String,
    pub detach_key: String,
    pub shell_name: String,
    relink_on_next_panes: bool,
    tx: Sender<PollCmd>,
}

fn clear_status_file(path: &std::path::Path, app: &mut App) {
    if let Err(e) = std::fs::remove_file(path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            app.set_msg(format!("cannot clear {}: {e}", path.display()));
        }
    }
}

fn same_workspace(recorded: &str, path: &std::path::Path) -> bool {
    let a = PathBuf::from(recorded)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(recorded));
    let b = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    a == b
}

impl App {
    pub fn new(
        cfg: &Config,
        ids: Vec<Option<(String, String)>>,
        backend: Backend,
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
                cursor: None,
                usage: None,
                cpu_history: Vec::new(),
                port_ready: None,
                last_command: String::new(),
                unseen: 0,
            })
            .collect();
        let mut app = Self {
            services,
            selected: 0,
            focus: Focus::Sidebar,
            mode: Mode::Normal,
            help_open: false,
            help_query: String::new(),
            help_scroll: 0,
            search_query: String::new(),
            search_editing: false,
            search_line: None,
            filter_query: String::new(),
            filter_editing: false,
            filter_orig: None,
            selection_keyboard: false,
            selection: None,
            selection_pending: None,
            theme: cfg.theme,
            keymap: cfg.keymap.clone(),
            active_profile: cfg.active_profile.clone(),
            notify: cfg.notify,
            notify_request: None,
            open_request: None,
            task_request: None,
            tasks: cfg.tasks.clone(),
            palette_open: false,
            palette_query: String::new(),
            palette_selected: 0,
            service_editor: None,
            env_editor: None,
            edit_request: None,
            edit_failure: None,
            copy_request: None,
            workspace_picker: None,
            workspace_request: None,
            config_path: cfg.path.clone(),
            log_dir: cfg.log_dir.clone(),
            interactive: false,
            term_size: (0, 0),
            status_msg: initial_msg.map(|m| (m, Instant::now())),
            queued_msgs: Vec::new(),
            msg_history: Vec::new(),
            status_pinned: false,
            messages_open: false,
            messages_scroll: 0,
            details_open: false,
            details_scroll: 0,
            zoom: false,
            theme_picker: None,
            theme_before_picker: None,
            theme_override: false,
            pending_bulk: None,
            global_search: None,
            keymap_editor: None,
            split: false,
            overview: None,
            collapsed_groups: BTreeSet::new(),
            severity: cfg.severity.clone(),
            theme_overrides: cfg.theme_overrides.clone(),
            preview_size: (0, 0),
            dirty: true,
            quit: false,
            backend,
            session: cfg.session.clone(),
            detach_key: cfg.detach_key.clone(),
            shell_name,
            relink_on_next_panes: false,
            tx,
        };
        app.send_health_config(false);
        if let Some(snap) = snapshot::load(&snapshot::path_for(&cfg.path)) {
            if same_workspace(&snap.workspace, &cfg.path) {
                app.apply_snapshot(&snap);
            }
        }
        app
    }

    fn send_health_config(&self, force: bool) {
        let ports: Vec<(String, u16)> = self
            .services
            .iter()
            .filter_map(|s| s.cfg.port.map(|port| (s.cfg.name.clone(), port)))
            .collect();
        if ports.is_empty() && !force {
            return;
        }
        let _ = self.tx.send(PollCmd::HealthConfig(ports));
    }

    fn snapshot_state(&self) -> snapshot::Snapshot {
        let workspace = self
            .config_path
            .canonicalize()
            .unwrap_or_else(|_| self.config_path.clone())
            .to_string_lossy()
            .into_owned();
        let mut scroll = std::collections::BTreeMap::new();
        for s in &self.services {
            if s.preview.scroll_from_bottom > 0 {
                scroll.insert(s.cfg.name.clone(), s.preview.scroll_from_bottom);
            }
        }
        snapshot::Snapshot {
            workspace,
            selected: self.services[self.selected].cfg.name.clone(),
            focus: match self.focus {
                Focus::Sidebar => "sidebar".into(),
                Focus::Preview => "preview".into(),
            },
            search: self.search_query.clone(),
            filter: self.filter_query.clone(),
            scroll,
            theme: self.theme.label().to_string(),
            zoom: self.zoom,
            split: self.split,
        }
    }

    pub fn save_snapshot(&mut self) {
        let path = snapshot::path_for(&self.config_path);
        let snap = self.snapshot_state();
        match snapshot::save(&path, &snap) {
            Ok(()) => self.set_msg("snapshot saved"),
            Err(e) => self.set_msg(format!("snapshot save failed: {e}")),
        }
    }

    fn apply_snapshot(&mut self, snap: &snapshot::Snapshot) {
        if let Some(idx) = self
            .services
            .iter()
            .position(|s| s.cfg.name == snap.selected)
        {
            self.selected = idx;
        }
        self.zoom = snap.zoom;
        self.split = snap.split && self.services.len() >= 2;
        self.focus = if self.zoom || snap.focus == "preview" {
            Focus::Preview
        } else {
            Focus::Sidebar
        };
        self.filter_query = snap.filter.clone();
        self.filter_editing = false;
        self.filter_orig = None;
        if !self.filter_query.is_empty() {
            let visible = self.visible_service_indices();
            if visible.is_empty() {
                self.filter_query.clear();
            } else if !visible.contains(&self.selected) {
                self.selected = visible[0];
            }
        }
        self.search_query = snap.search.clone();
        self.search_editing = false;
        self.search_line = None;
        if let Some(theme) = Theme::parse(&snap.theme) {
            self.theme = theme;
            self.theme_override = true;
        }
        for s in &mut self.services {
            let offset = snap.scroll.get(&s.cfg.name).copied().unwrap_or(0);
            s.preview.scroll_from_bottom = offset;
            if offset > 0 {
                s.preview.follow = false;
            }
        }
        if self.term_size != (0, 0) {
            self.apply_preview_layout();
        }
        self.clamp_previews();
        self.request_capture_for_selected();
        self.dirty = true;
    }

    pub fn restore_snapshot(&mut self) {
        let path = snapshot::path_for(&self.config_path);
        let Some(snap) = snapshot::load(&path) else {
            self.set_msg("no snapshot saved");
            return;
        };
        if !snap.workspace.is_empty() && !same_workspace(&snap.workspace, &self.config_path) {
            let target = PathBuf::from(&snap.workspace);
            if target.is_file() {
                self.set_msg("restoring workspace from snapshot");
                self.workspace_request = Some(target);
            } else {
                self.set_msg("snapshot workspace file is missing");
            }
            return;
        }
        self.apply_snapshot(&snap);
        self.set_msg("snapshot restored");
    }

    pub fn open_selected_url(&mut self) {
        let cfg = &self.services[self.selected].cfg;
        let url = cfg
            .url
            .clone()
            .or_else(|| cfg.port.map(|port| format!("http://localhost:{port}")));
        match url {
            Some(url) => {
                self.open_request = Some(url.clone());
                self.set_msg(format!("opening {url}"));
            }
            None => self.set_msg("no url or port configured for this service"),
        }
    }

    pub fn group_action_targets(&self, group: &str) -> Vec<usize> {
        self.services
            .iter()
            .enumerate()
            .filter_map(|(idx, s)| s.cfg.groups.iter().any(|g| g == group).then_some(idx))
            .collect()
    }

    pub fn selected_service(&self) -> &Service {
        &self.services[self.selected]
    }

    fn record_msg(&mut self, msg: &str) {
        if self.msg_history.last().map(String::as_str) != Some(msg) {
            self.msg_history.push(msg.to_string());
            if self.msg_history.len() > 100 {
                self.msg_history.remove(0);
            }
        }
    }

    fn looks_like_error(msg: &str) -> bool {
        let m = msg.to_ascii_lowercase();
        [
            "failed",
            "error",
            "cannot",
            "blocked",
            "lost",
            "disconnected",
            "invalid",
        ]
        .iter()
        .any(|k| m.contains(k))
    }

    pub fn set_msg(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        self.record_msg(&msg);
        self.status_pinned = Self::looks_like_error(&msg);
        self.status_msg = Some((msg, Instant::now()));
    }

    pub fn dismiss_status(&mut self) {
        self.status_pinned = false;
        self.status_msg = None;
    }

    pub fn queue_msg(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        self.record_msg(&msg);
        if self.status_msg.is_none() {
            self.status_pinned = Self::looks_like_error(&msg);
            self.status_msg = Some((msg, Instant::now()));
        } else {
            self.queued_msgs.push(msg);
        }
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
        let (cols, rows) =
            crate::ui::preview_inner_size_layout(width, height, self.zoom, self.split);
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
        self.services[idx].unseen = 0;
        if !self.collapsed_groups.is_empty() {
            let group = self.services[idx]
                .cfg
                .groups
                .first()
                .cloned()
                .unwrap_or_else(|| "other".into());
            self.collapsed_groups.remove(&group);
        }
        self.search_query.clear();
        self.search_editing = false;
        self.search_line = None;
        self.clear_selection();
        self.clamp_previews();
        self.request_capture_for_selected();
        self.dirty = true;
    }

    pub fn toggle_zoom(&mut self) {
        self.zoom = !self.zoom;
        if self.zoom {
            self.focus = Focus::Preview;
        }
        self.apply_preview_layout();
        self.set_msg(if self.zoom {
            "output zoomed · z restores the rail"
        } else {
            "rail restored"
        });
        self.dirty = true;
    }

    fn apply_preview_layout(&mut self) {
        let (w, h) = self.term_size;
        let (cols, rows) = crate::ui::preview_inner_size_layout(w, h, self.zoom, self.split);
        if self.preview_size != (cols, rows) {
            self.preview_size = (cols, rows);
            let _ = self.tx.send(PollCmd::Resize { cols, rows });
            self.clamp_previews();
            self.request_capture_for_selected();
        }
    }

    pub fn toggle_split(&mut self) {
        if self.services.len() < 2 {
            self.set_msg("split stage needs two services");
            return;
        }
        self.split = !self.split;
        if self.split {
            self.focus = Focus::Preview;
        }
        self.apply_preview_layout();
        self.set_msg(if self.split {
            "split stage on · \\ restores one output"
        } else {
            "split stage off"
        });
        self.dirty = true;
    }

    pub fn open_overview(&mut self) {
        self.overview = Some(self.selected);
        self.dirty = true;
    }

    fn handle_overview_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        if ctrl || alt {
            return;
        }
        let Some(mut sel) = self.overview else {
            return;
        };
        let n = self.services.len();
        if n == 0 {
            self.overview = None;
            return;
        }
        let cols = if self.term_size.0 >= 120 { 2 } else { 1 };
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('g') => self.overview = None,
            KeyCode::Up | KeyCode::Char('k') => sel = sel.saturating_sub(cols),
            KeyCode::Down | KeyCode::Char('j') => sel = (sel + cols).min(n - 1),
            KeyCode::Left | KeyCode::Char('h') => sel = sel.saturating_sub(1),
            KeyCode::Right | KeyCode::Char('l') => sel = (sel + 1).min(n - 1),
            KeyCode::Home => sel = 0,
            KeyCode::End => sel = n - 1,
            KeyCode::Enter => {
                self.overview = None;
                self.select(sel);
            }
            _ => {}
        }
        if self.overview.is_some() {
            self.overview = Some(sel);
        }
        self.dirty = true;
    }

    pub fn move_selected_service(&mut self, up: bool) {
        let idx = self.selected;
        let target = if up {
            idx.checked_sub(1)
        } else if idx + 1 < self.services.len() {
            Some(idx + 1)
        } else {
            None
        };
        let Some(target) = target else {
            return;
        };
        self.services.swap(idx, target);
        self.selected = target;
        let names: Vec<String> = self.services.iter().map(|s| s.cfg.name.clone()).collect();
        match editor::save_service_order(&self.config_path, &names) {
            Ok(()) => {
                let name = self.services[target].cfg.name.clone();
                self.set_msg(format!(
                    "moved {name} {} · config saved",
                    if up { "up" } else { "down" }
                ));
            }
            Err(e) => self.set_msg(format!("reorder failed: {e}")),
        }
        self.refresh_window_keys();
        self.dirty = true;
    }

    pub fn selected_group(&self) -> String {
        self.services[self.selected]
            .cfg
            .groups
            .first()
            .cloned()
            .unwrap_or_else(|| "other".into())
    }

    pub fn toggle_group_collapsed(&mut self, group: &str) {
        if self.collapsed_groups.contains(group) {
            self.collapsed_groups.remove(group);
        } else {
            let would_hide_all = self.services.iter().all(|s| {
                let g = s
                    .cfg
                    .groups
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "other".into());
                g == group || self.collapsed_groups.contains(&g)
            });
            if would_hide_all {
                self.set_msg("cannot collapse the last visible group");
                return;
            }
            self.collapsed_groups.insert(group.to_string());
            let selected_group = self.selected_group();
            if selected_group == group {
                if let Some(idx) = self.services.iter().position(|s| {
                    let g = s
                        .cfg
                        .groups
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "other".into());
                    !self.collapsed_groups.contains(&g)
                }) {
                    self.select(idx);
                }
            }
        }
        self.set_msg(if self.collapsed_groups.contains(group) {
            format!("group {group} collapsed")
        } else {
            format!("group {group} expanded")
        });
        self.dirty = true;
    }

    pub fn toggle_selected_group(&mut self) {
        let group = self.selected_group();
        self.toggle_group_collapsed(&group);
    }

    fn line_has_severity(&self, line: usize) -> bool {
        let Some(svc) = self.services.get(self.selected) else {
            return false;
        };
        let Some(text_line) = svc.preview.text.lines.get(line) else {
            return false;
        };
        if self.severity.is_empty() {
            return false;
        }
        let plain: String = text_line.spans.iter().map(|s| s.content.as_ref()).collect();
        self.severity.iter().any(|r| r.regex.is_match(&plain))
    }

    pub fn jump_severity(&mut self, next: bool) {
        if self.severity.is_empty() {
            self.set_msg("no severity rules configured");
            return;
        }
        let total = self.services[self.selected].preview.lines;
        let matches: Vec<usize> = (0..total).filter(|&l| self.line_has_severity(l)).collect();
        if matches.is_empty() {
            self.set_msg("no severity matches");
            return;
        }
        let vp = self.viewport();
        let max_start = max_scroll(total, vp);
        let scroll = self.services[self.selected].preview.scroll_from_bottom;
        let top = max_start.saturating_sub(scroll);
        let current = top + vp / 2;
        let target = if next {
            matches
                .iter()
                .copied()
                .find(|&l| l > current)
                .unwrap_or(matches[0])
        } else {
            matches
                .iter()
                .rev()
                .copied()
                .find(|&l| l < current)
                .unwrap_or(*matches.last().unwrap())
        };
        let start = target.saturating_sub(vp / 2).min(max_start);
        let svc = &mut self.services[self.selected];
        svc.preview.scroll_from_bottom = max_start - start;
        svc.preview.follow = false;
        svc.preview.new_lines = 0;
        self.set_msg(format!("severity match · line {}", target + 1));
        self.dirty = true;
    }

    pub fn clear_search(&mut self) {
        self.search_query.clear();
        self.search_editing = false;
        self.search_line = None;
    }

    fn open_search(&mut self) {
        self.focus = Focus::Preview;
        self.search_editing = true;
        self.search_line = None;
        self.clear_selection();
    }

    fn jump_search_line(&mut self, line: usize) {
        let vp = self.viewport();
        let svc = &mut self.services[self.selected];
        let max_start = max_scroll(svc.preview.lines, vp);
        if max_start == 0 {
            return;
        }
        let clamped = line.min(svc.preview.lines.saturating_sub(1));
        let start = clamped.saturating_sub(vp / 2).min(max_start);
        svc.preview.scroll_from_bottom = max_start - start;
        svc.preview.follow = false;
        svc.preview.new_lines = 0;
    }

    fn commit_search(&mut self) {
        self.search_editing = false;
        if self.search_query.is_empty() {
            self.clear_search();
            return;
        }
        let query = self.search_query.clone();
        let matches =
            crate::state::matching_lines(&self.services[self.selected].preview.text, &query);
        if matches.is_empty() {
            self.search_line = None;
            self.set_msg(format!("no matches for {query:?}"));
            return;
        }
        let line = *matches.last().unwrap();
        self.search_line = Some(line);
        self.jump_search_line(line);
    }

    fn search_jump(&mut self, next: bool) {
        let query = self.search_query.clone();
        if query.is_empty() {
            return;
        }
        let matches =
            crate::state::matching_lines(&self.services[self.selected].preview.text, &query);
        if matches.is_empty() {
            self.search_line = None;
            self.set_msg(format!("no matches for {query:?}"));
            return;
        }
        let cur = self
            .search_line
            .and_then(|line| matches.iter().position(|&m| m == line));
        let idx = match cur {
            Some(i) if next => (i + 1) % matches.len(),
            Some(i) => (i + matches.len() - 1) % matches.len(),
            None => matches.len() - 1,
        };
        let line = matches[idx];
        self.search_line = Some(line);
        self.jump_search_line(line);
    }

    /// Service indices in display order: all services normally, or fuzzy
    /// matches ranked by score while the sidebar filter is open.
    pub fn visible_service_indices(&self) -> Vec<usize> {
        if self.filter_query.is_empty() {
            return (0..self.services.len()).collect();
        }
        let q = self.filter_query.as_str();
        let mut scored: Vec<(i32, usize)> = self
            .services
            .iter()
            .enumerate()
            .filter_map(|(i, s)| crate::state::fuzzy_score(q, &s.cfg.name).map(|score| (score, i)))
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        scored.into_iter().map(|(_, i)| i).collect()
    }

    fn open_filter(&mut self) {
        self.focus = Focus::Sidebar;
        self.filter_editing = true;
        self.filter_query.clear();
        self.filter_orig = Some(self.selected);
    }

    fn close_filter(&mut self, restore: bool) {
        let orig = self.filter_orig.take();
        self.filter_editing = false;
        self.filter_query.clear();
        if restore {
            if let Some(idx) = orig {
                self.select(idx);
            }
        }
    }

    fn filter_update_selection(&mut self) {
        let matches = self.visible_service_indices();
        if matches.is_empty() {
            return;
        }
        if !matches.contains(&self.selected) {
            let target = matches[0];
            self.select(target);
        }
    }

    fn filter_move(&mut self, down: bool) {
        let matches = self.visible_service_indices();
        if matches.is_empty() {
            return;
        }
        let pos = matches.iter().position(|&i| i == self.selected);
        let next = match pos {
            Some(i) if down => (i + 1) % matches.len(),
            Some(i) => (i + matches.len() - 1) % matches.len(),
            None => 0,
        };
        let target = matches[next];
        self.select(target);
    }

    pub fn open_workspace_picker(&mut self, entries: Vec<WorkspaceEntry>) {
        self.workspace_picker = Some(WorkspacePicker {
            entries,
            selected: 0,
        });
    }

    pub fn palette_items(&self) -> Vec<PaletteItem> {
        let query = self.palette_query.trim();
        let mut actions = base_palette_actions();
        let groups: BTreeSet<String> = self
            .services
            .iter()
            .flat_map(|s| s.cfg.groups.iter().cloned())
            .collect();
        for group in groups {
            actions.push(palette_item(
                &format!("start group {group}"),
                "start services tagged with this group",
                PaletteAction::StartGroup(group.clone()),
            ));
            actions.push(palette_item(
                &format!("restart group {group}"),
                "restart services tagged with this group",
                PaletteAction::RestartGroup(group.clone()),
            ));
            actions.push(palette_item(
                &format!("stop group {group}"),
                "stop services tagged with this group",
                PaletteAction::StopGroup(group),
            ));
        }
        for task in &self.tasks {
            actions.push(palette_item(
                &format!("run task {}", task.name),
                &format!("run configured shell task: {}", task.cmd),
                PaletteAction::RunTask(task.name.clone()),
            ));
        }
        let mut items: Vec<(i32, PaletteItem)> = actions
            .into_iter()
            .filter_map(|item| {
                if query.is_empty() {
                    return Some((0, item));
                }
                crate::state::fuzzy_score(query, &item.label).map(|s| (s, item))
            })
            .collect();
        if !query.is_empty() {
            items.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        }
        items.into_iter().map(|(_, item)| item).collect()
    }

    fn open_palette(&mut self) {
        self.palette_open = true;
        self.palette_query.clear();
        self.palette_selected = 0;
    }

    fn handle_palette_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        match key.code {
            KeyCode::Esc => self.palette_open = false,
            KeyCode::Char('p') if ctrl && !alt => self.palette_open = false,
            KeyCode::Up if !ctrl && !alt => {
                self.palette_selected = self.palette_selected.saturating_sub(1);
            }
            KeyCode::Down if !ctrl && !alt => {
                let len = self.palette_items().len();
                if self.palette_selected + 1 < len {
                    self.palette_selected += 1;
                }
            }
            KeyCode::Enter if !ctrl && !alt => {
                let items = self.palette_items();
                if let Some(item) = items.get(self.palette_selected) {
                    let action = item.action.clone();
                    self.run_palette_action(action);
                }
            }
            KeyCode::Backspace => {
                self.palette_query.pop();
                self.palette_selected = 0;
            }
            KeyCode::Char('u') if ctrl => {
                self.palette_query.clear();
                self.palette_selected = 0;
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.palette_query.push(c);
                self.palette_selected = 0;
            }
            _ => {}
        }
    }

    fn run_palette_action(&mut self, action: PaletteAction) {
        self.palette_open = false;
        match action {
            PaletteAction::StartAll => self.bulk_start(),
            PaletteAction::RestartAll => self.confirm_or_bulk(PendingBulk::RestartAll),
            PaletteAction::StopAll => self.confirm_or_bulk(PendingBulk::StopAll),
            PaletteAction::KillAll => self.mode = Mode::ConfirmKill,
            PaletteAction::ReloadConfig => self.reload_config(),
            PaletteAction::SwitchWorkspace => self.load_workspace_picker(),
            PaletteAction::CycleTheme => {
                self.theme = self.theme.next();
                self.theme_override = true;
                self.set_msg(format!("theme: {}", self.theme.label()));
            }
            PaletteAction::SearchLogs => self.open_search(),
            PaletteAction::CopyLogs => self.copy_selection_or_visible(),
            PaletteAction::StartGroup(group) => self.bulk_start_group(&group),
            PaletteAction::RestartGroup(group) => {
                self.confirm_or_bulk(PendingBulk::RestartGroup(group))
            }
            PaletteAction::StopGroup(group) => self.confirm_or_bulk(PendingBulk::StopGroup(group)),
            PaletteAction::SaveSnapshot => self.save_snapshot(),
            PaletteAction::RestoreSnapshot => self.restore_snapshot(),
            PaletteAction::OpenUrl => self.open_selected_url(),
            PaletteAction::EditService => self.open_service_editor(),
            PaletteAction::NewService => self.open_new_service_editor(),
            PaletteAction::EditServiceEnv => {
                if self.service_editor.is_none() {
                    self.open_service_editor();
                }
                self.open_env_editor();
            }
            PaletteAction::EditConfigRaw => self.request_edit_config(),
            PaletteAction::EditEnvRaw => self.request_edit_selected_env_file(),
            PaletteAction::ServiceDetails => {
                self.details_open = true;
                self.details_scroll = 0;
            }
            PaletteAction::ShowMessages => {
                self.messages_open = true;
                self.messages_scroll = 0;
            }
            PaletteAction::ThemePicker => self.open_theme_picker(),
            PaletteAction::GlobalSearch => self.open_global_search(),
            PaletteAction::RebindKeys => {
                self.keymap_editor = Some(KeymapEditor::default());
            }
            PaletteAction::ToggleSplit => self.toggle_split(),
            PaletteAction::ShowOverview => self.open_overview(),
            PaletteAction::MoveServiceUp => self.move_selected_service(true),
            PaletteAction::MoveServiceDown => self.move_selected_service(false),
            PaletteAction::ToggleCollapse => self.toggle_selected_group(),
            PaletteAction::RunTask(name) => {
                if let Some(task) = self.tasks.iter().find(|t| t.name == name).cloned() {
                    self.task_request = Some(task);
                } else {
                    self.set_msg(format!("task not found: {name}"));
                }
            }
        }
        self.dirty = true;
    }

    fn bulk_targets(&self, pending: &PendingBulk) -> Vec<usize> {
        match pending {
            PendingBulk::StopAll | PendingBulk::RestartAll => (0..self.services.len()).collect(),
            PendingBulk::StopGroup(g) | PendingBulk::RestartGroup(g) => {
                self.group_action_targets(g)
            }
        }
    }

    fn confirm_or_bulk(&mut self, pending: PendingBulk) {
        let targets = self.bulk_targets(&pending);
        let may_interrupt = targets.iter().any(|&i| {
            !matches!(
                self.services[i].state,
                ServiceState::Idle | ServiceState::Crashed(_) | ServiceState::Missing
            ) || matches!(self.services[i].op, Op::Stopping { .. })
        });
        if may_interrupt {
            self.pending_bulk = Some(pending);
            self.mode = Mode::ConfirmBulk;
        } else {
            self.execute_bulk(pending);
        }
    }

    fn execute_bulk(&mut self, pending: PendingBulk) {
        match pending {
            PendingBulk::StopAll => self.bulk_stop(),
            PendingBulk::RestartAll => self.bulk_restart(),
            PendingBulk::StopGroup(g) => self.bulk_stop_group(&g),
            PendingBulk::RestartGroup(g) => self.bulk_restart_group(&g),
        }
    }

    pub fn bulk_confirm_targets(&self) -> Vec<String> {
        let Some(pending) = &self.pending_bulk else {
            return Vec::new();
        };
        self.bulk_targets(pending)
            .into_iter()
            .map(|i| self.services[i].cfg.name.clone())
            .collect()
    }

    pub fn bulk_confirm_title(&self) -> String {
        match &self.pending_bulk {
            Some(PendingBulk::StopAll) => "stop all services".into(),
            Some(PendingBulk::RestartAll) => "restart all services".into(),
            Some(PendingBulk::StopGroup(g)) => format!("stop group {g}"),
            Some(PendingBulk::RestartGroup(g)) => format!("restart group {g}"),
            None => String::new(),
        }
    }

    pub fn open_theme_picker(&mut self) {
        self.theme_before_picker = Some(self.theme);
        self.theme_picker = Some(self.theme.index());
    }

    fn handle_theme_picker_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        if ctrl || alt {
            return;
        }
        let current = self.theme_picker.unwrap_or(0);
        match key.code {
            KeyCode::Left | KeyCode::Char('h') | KeyCode::Up | KeyCode::Char('k') => {
                let idx = (current + Theme::ALL.len() - 1) % Theme::ALL.len();
                self.theme_picker = Some(idx);
                self.theme = Theme::from_index(idx);
            }
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Down | KeyCode::Char('j') => {
                let idx = (current + 1) % Theme::ALL.len();
                self.theme_picker = Some(idx);
                self.theme = Theme::from_index(idx);
            }
            KeyCode::Enter => {
                self.theme_override = true;
                let label = self.theme.label();
                self.theme_picker = None;
                self.theme_before_picker = None;
                self.save_snapshot();
                self.set_msg(format!("theme: {label} saved"));
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                if let Some(prev) = self.theme_before_picker.take() {
                    self.theme = prev;
                }
                self.theme_picker = None;
            }
            _ => {}
        }
    }

    pub fn open_global_search(&mut self) {
        self.global_search = Some(GlobalSearch {
            query: String::new(),
            editing: true,
            selected: 0,
        });
    }

    pub fn global_search_hits(&self) -> Vec<GlobalHit> {
        let Some(gs) = &self.global_search else {
            return Vec::new();
        };
        let query = gs.query.trim();
        if query.is_empty() {
            return Vec::new();
        }
        let mut hits = Vec::new();
        for (idx, svc) in self.services.iter().enumerate() {
            for line in crate::state::matching_lines(&svc.preview.text, query) {
                let text: String = svc
                    .preview
                    .text
                    .lines
                    .get(line)
                    .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
                    .unwrap_or_default();
                hits.push(GlobalHit {
                    service: idx,
                    line,
                    text: text.trim().to_string(),
                });
                if hits.len() >= 200 {
                    return hits;
                }
            }
        }
        hits
    }

    fn handle_global_search_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        let hits = self.global_search_hits();
        let Some(gs) = self.global_search.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Esc => {
                self.global_search = None;
            }
            KeyCode::Up if !ctrl && !alt => {
                gs.selected = gs.selected.saturating_sub(1);
            }
            KeyCode::Down if !ctrl && !alt => {
                if gs.selected + 1 < hits.len() {
                    gs.selected += 1;
                }
            }
            KeyCode::PageUp if !ctrl && !alt => {
                gs.selected = gs.selected.saturating_sub(8);
            }
            KeyCode::PageDown if !ctrl && !alt => {
                gs.selected = if hits.is_empty() {
                    0
                } else {
                    (gs.selected + 8).min(hits.len() - 1)
                };
            }
            KeyCode::Backspace => {
                gs.query.pop();
                gs.selected = 0;
            }
            KeyCode::Char('u') if ctrl => {
                gs.query.clear();
                gs.selected = 0;
            }
            KeyCode::Enter if !ctrl && !alt => {
                let Some(hit) = hits.get(gs.selected).cloned() else {
                    return;
                };
                let query = gs.query.trim().to_string();
                self.global_search = None;
                self.select(hit.service);
                self.focus = Focus::Preview;
                self.search_query = query;
                self.search_line = Some(hit.line);
                self.jump_search_line(hit.line);
                let name = self.services[hit.service].cfg.name.clone();
                self.set_msg(format!("{name}: line {} match", hit.line + 1));
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                gs.query.push(c);
                gs.selected = 0;
            }
            _ => {}
        }
    }

    fn handle_messages_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        if ctrl || alt {
            return;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('m') => {
                self.messages_open = false;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.messages_scroll = self.messages_scroll.saturating_add(1);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.messages_scroll = self.messages_scroll.saturating_sub(1);
            }
            KeyCode::PageDown => self.messages_scroll = self.messages_scroll.saturating_add(8),
            KeyCode::PageUp => self.messages_scroll = self.messages_scroll.saturating_sub(8),
            KeyCode::Home => self.messages_scroll = 0,
            KeyCode::End => self.messages_scroll = usize::MAX / 2,
            _ => {}
        }
    }

    fn handle_details_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        if ctrl || alt {
            return;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('i') => {
                self.details_open = false;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.details_scroll = self.details_scroll.saturating_add(1);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.details_scroll = self.details_scroll.saturating_sub(1);
            }
            KeyCode::PageDown => self.details_scroll = self.details_scroll.saturating_add(8),
            KeyCode::PageUp => self.details_scroll = self.details_scroll.saturating_sub(8),
            KeyCode::Home => self.details_scroll = 0,
            KeyCode::End => self.details_scroll = usize::MAX / 2,
            _ => {}
        }
    }

    fn handle_keymap_editor_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        let Some(ed) = self.keymap_editor.as_ref() else {
            return;
        };
        let capturing = ed.capturing;
        let selected = ed.selected.min(crate::config::KEYMAP_ACTIONS.len() - 1);
        let action = crate::config::KEYMAP_ACTIONS[selected];
        if capturing {
            if key.code == KeyCode::Esc && !ctrl && !alt {
                self.keymap_editor.as_mut().unwrap().capturing = false;
                return;
            }
            let Some(token) = event_token(key.code, ctrl, alt) else {
                self.set_msg("unsupported key for binding");
                return;
            };
            let token = if action == "select_index" {
                match token.chars().collect::<Vec<_>>().as_slice() {
                    [c] => match char::from_u32(*c as u32 + 8) {
                        Some(end) if c.is_ascii_graphic() && end.is_ascii_graphic() => {
                            format!("{c}-{end}")
                        }
                        _ => {
                            self.set_msg("select_index needs nine consecutive printable keys");
                            return;
                        }
                    },
                    _ => token,
                }
            } else {
                token
            };
            let mut next = self.keymap.clone();
            match next.set_token_checked(action, &token) {
                Ok(()) => match editor::save_keymap_binding(&self.config_path, action, &token) {
                    Ok(()) => {
                        let label = next.label(action);
                        self.keymap = next;
                        self.keymap_editor.as_mut().unwrap().capturing = false;
                        self.set_msg(format!("{action} bound to {label}"));
                    }
                    Err(e) => self.set_msg(format!("keymap save failed: {e}")),
                },
                Err(e) => self.set_msg(e),
            }
            return;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('K') => {
                self.keymap_editor = None;
            }
            KeyCode::Char('j') | KeyCode::Down if !ctrl && !alt => {
                let ed = self.keymap_editor.as_mut().unwrap();
                if ed.selected + 1 < crate::config::KEYMAP_ACTIONS.len() {
                    ed.selected += 1;
                }
            }
            KeyCode::Char('k') | KeyCode::Up if !ctrl && !alt => {
                let ed = self.keymap_editor.as_mut().unwrap();
                ed.selected = ed.selected.saturating_sub(1);
            }
            KeyCode::Enter if !ctrl && !alt => {
                self.keymap_editor.as_mut().unwrap().capturing = true;
            }
            KeyCode::Char('d') if !ctrl && !alt => {
                let token = Keymap::default().token(action);
                let mut next = self.keymap.clone();
                match next.set_token_checked(action, &token) {
                    Ok(()) => {
                        match editor::save_keymap_binding(&self.config_path, action, &token) {
                            Ok(()) => {
                                let label = next.label(action);
                                self.keymap = next;
                                self.set_msg(format!("{action} reset to {label}"));
                            }
                            Err(e) => self.set_msg(format!("keymap save failed: {e}")),
                        }
                    }
                    Err(e) => self.set_msg(e),
                }
            }
            _ => {}
        }
    }

    pub fn handle_paste(&mut self, text: String) {
        if !self.interactive {
            return;
        }
        let Some((_, pane)) = self.services[self.selected].ids.clone() else {
            return;
        };
        match self.backend.send_literal(&pane, &text) {
            Ok(()) => {
                let _ = self.tx.send(PollCmd::CaptureNow);
            }
            Err(e) => self.set_msg(format!("paste failed: {e}")),
        }
    }

    pub fn request_edit_config(&mut self) {
        self.edit_request = Some(EditRequest::Open(EditTarget::Config));
        self.set_msg("opening tux.json in $EDITOR...");
        self.dirty = true;
    }

    pub fn request_edit_selected_env_file(&mut self) {
        if self.services.is_empty() || self.selected >= self.services.len() {
            return;
        }
        let idx = self.selected;
        let fallback = self.services[idx].cfg.clone();
        let fields = editor::load_fields(&self.config_path, idx, &fallback);
        match editor::resolve_env_file_path(&self.config_path, &fields) {
            Ok(path) => {
                self.edit_request = Some(EditRequest::Open(EditTarget::EnvFile(path)));
                self.set_msg("opening env file in $EDITOR...");
            }
            Err(e) => self.set_msg(format!("env edit failed: {e}")),
        }
        self.dirty = true;
    }

    pub fn request_edit_env_source(&mut self) {
        let target = match self.env_editor.as_ref() {
            Some(env) => match env.target {
                editor::EnvTarget::File => EditTarget::EnvFile(env.file_path.clone()),
                editor::EnvTarget::Inline => EditTarget::Config,
            },
            None => return,
        };
        self.edit_request = Some(EditRequest::Open(target));
        self.set_msg("opening env source in $EDITOR...");
        self.dirty = true;
    }

    fn handle_edit_failure_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        match key.code {
            KeyCode::Char('e') if !ctrl && !alt => {
                if let Some(failure) = self.edit_failure.take() {
                    self.edit_request = Some(EditRequest::Retry(failure.session));
                    self.set_msg("reopening $EDITOR...");
                }
            }
            KeyCode::Char('d') if !ctrl && !alt => {
                self.edit_failure = None;
                self.set_msg("edit discarded; file unchanged");
            }
            _ => {}
        }
        self.dirty = true;
    }

    pub fn apply_external_edit(&mut self, outcome: EditOutcome) {
        match outcome {
            EditOutcome::Unchanged { target } => {
                self.edit_failure = None;
                self.set_msg(format!("no changes in {}", target.label()));
            }
            EditOutcome::Invalid { session, error } => {
                self.edit_failure = Some(EditFailure { session, error });
                self.set_msg("edit not saved: live file unchanged · e re-edit · d discard");
            }
            EditOutcome::Saved { target, rollback } => {
                self.edit_failure = None;
                self.handle_external_saved(target, rollback);
            }
        }
        self.dirty = true;
    }

    fn handle_external_saved(&mut self, target: EditTarget, rollback: Option<EnvRollback>) {
        match self.try_reload_config() {
            Ok(()) => {
                self.refresh_editors_after_external();
                self.set_msg(format!("edit saved: {} · config reloaded", target.label()));
            }
            Err(e) => {
                if let Some(rb) = rollback {
                    match external_editor::rollback_env(&rb) {
                        Ok(()) => match self.try_reload_config() {
                            Ok(()) => self.set_msg(format!(
                                "reload failed: {e}; env file restored and config reloaded"
                            )),
                            Err(e2) => self.set_msg(format!(
                                "reload failed: {e}; env file restored, reload failed again: {e2}"
                            )),
                        },
                        Err(rb_err) => {
                            self.set_msg(format!("reload failed: {e}; rollback failed: {rb_err}"));
                        }
                    }
                } else {
                    self.set_msg(format!("saved, but reload failed: {e}"));
                }
            }
        }
    }

    fn refresh_editors_after_external(&mut self) {
        let Some(ed) = self.service_editor.clone() else {
            return;
        };
        if ed.is_new {
            return;
        }
        let name = ed
            .fields
            .iter()
            .find(|f| f.label == "name")
            .map(|f| f.value.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| ed.service_name.clone());
        let Some(idx) = self.services.iter().position(|s| s.cfg.name == name) else {
            self.service_editor = None;
            self.env_editor = None;
            return;
        };
        let fallback = self.services[idx].cfg.clone();
        let fields = editor::load_fields(&self.config_path, idx, &fallback);
        let selected = ed.selected.min(fields.len().saturating_sub(1));
        self.service_editor = Some(ServiceEditor {
            service_index: idx,
            service_name: fallback.name.clone(),
            is_new: false,
            fields,
            selected,
            editing: false,
            buffer: String::new(),
            error: None,
        });
        if self.env_editor.is_some() {
            self.open_env_editor();
        }
    }

    pub fn open_service_editor(&mut self) {
        let idx = self.selected;
        let fallback = self.services[idx].cfg.clone();
        let fields = editor::load_fields(&self.config_path, idx, &fallback);
        let service_name = fallback.name.clone();
        self.service_editor = Some(ServiceEditor {
            service_index: idx,
            service_name,
            is_new: false,
            fields,
            selected: 0,
            editing: false,
            buffer: String::new(),
            error: None,
        });
        self.set_msg(
            "edit service · Enter edit · Ctrl+E env · Ctrl+N new · Ctrl+S save · Esc close",
        );
        self.dirty = true;
    }

    pub fn open_new_service_editor(&mut self) {
        self.service_editor = Some(ServiceEditor {
            service_index: self.services.len(),
            service_name: "new service".into(),
            is_new: true,
            fields: editor::blank_fields(),
            selected: 0,
            editing: false,
            buffer: String::new(),
            error: None,
        });
        self.set_msg("new service · Enter edit fields · Ctrl+S save · Esc close");
        self.dirty = true;
    }

    fn handle_editor_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        let mut save = false;
        let mut new_service = false;
        let mut env_edit = false;
        let mut raw_edit = false;
        let mut close_editor = false;
        let edit_commit = self.bound("editor_edit", key.code, ctrl, alt);
        let cancel = self.bound("editor_cancel", key.code, ctrl, alt);
        let save_key = self.bound("editor_save", key.code, ctrl, alt);
        let new_key = self.bound("editor_new", key.code, ctrl, alt);
        let env_key = self.bound("editor_env", key.code, ctrl, alt);
        let raw_key = self.bound("editor_raw", key.code, ctrl, alt);
        {
            let Some(ed) = self.service_editor.as_mut() else {
                return;
            };
            if ed.editing {
                if cancel {
                    ed.editing = false;
                    ed.buffer.clear();
                } else if edit_commit {
                    ed.commit_buffer();
                } else if save_key {
                    save = true;
                } else {
                    match key.code {
                        KeyCode::Backspace => {
                            ed.buffer.pop();
                        }
                        KeyCode::Char('u') if ctrl => ed.buffer.clear(),
                        KeyCode::Char(c) if !ctrl && !alt => {
                            ed.buffer.push(c);
                            ed.error = None;
                        }
                        _ => {}
                    }
                }
            } else if cancel {
                close_editor = true;
            } else if edit_commit {
                ed.buffer = ed.selected_value().to_string();
                ed.editing = true;
                ed.error = None;
            } else if save_key {
                save = true;
            } else if new_key {
                new_service = true;
            } else if env_key {
                env_edit = true;
            } else if raw_key {
                raw_edit = true;
            } else {
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt => {
                        ed.selected = ed.selected.saturating_sub(1);
                        ed.error = None;
                    }
                    KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt => {
                        if ed.selected + 1 < ed.fields.len() {
                            ed.selected += 1;
                        }
                        ed.error = None;
                    }
                    _ => {}
                }
            }
        }
        if close_editor {
            self.service_editor = None;
            self.set_msg("config edit cancelled");
            self.dirty = true;
            return;
        }
        if save {
            self.save_service_editor();
        } else if new_service {
            self.open_new_service_editor();
        } else if env_edit {
            self.open_env_editor();
        } else if raw_edit {
            self.request_edit_config();
        }
        self.dirty = true;
    }

    pub fn open_env_editor(&mut self) {
        let Some(ed) = self.service_editor.clone() else {
            return;
        };
        match editor::load_env_editor(
            &self.config_path,
            ed.service_index,
            &ed.service_name,
            ed.is_new,
            &ed.fields,
        ) {
            Ok(env) => {
                self.env_editor = Some(env);
                self.set_msg(
                    "env vars · Enter edit · a add · d delete · Tab source · Ctrl+S save · Esc back",
                );
            }
            Err(e) => self.set_msg(format!("env edit failed: {e}")),
        }
        self.dirty = true;
    }

    fn handle_env_editor_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        let mut save = false;
        let mut raw_edit = false;
        let mut close_env = false;
        let env_edit = self.bound("env_edit", key.code, ctrl, alt);
        let env_cancel = self.bound("env_cancel", key.code, ctrl, alt);
        let env_add = self.bound("env_add", key.code, ctrl, alt);
        let env_delete = self.bound("env_delete", key.code, ctrl, alt);
        let env_source = self.bound("env_source", key.code, ctrl, alt);
        let env_save = self.bound("env_save", key.code, ctrl, alt);
        let env_raw = self.bound("env_raw", key.code, ctrl, alt);
        {
            let Some(env) = self.env_editor.as_mut() else {
                return;
            };
            if env.editing {
                if env_cancel {
                    env.cancel_edit();
                } else if env_edit {
                    if let Err(e) = env.commit_buffer() {
                        env.error = Some(e.to_string());
                    }
                } else if env_save {
                    save = true;
                } else {
                    match key.code {
                        KeyCode::Backspace => {
                            env.buffer.pop();
                        }
                        KeyCode::Char('u') if ctrl => env.buffer.clear(),
                        KeyCode::Char(c) if !ctrl && !alt => env.buffer.push(c),
                        _ => {}
                    }
                }
            } else if env_cancel {
                close_env = true;
            } else if env_edit {
                env.start_edit_selected();
            } else if env_add {
                env.start_add();
            } else if env_delete {
                env.delete_selected();
            } else if env_source {
                env.toggle_target();
            } else if env_save {
                save = true;
            } else if env_raw {
                raw_edit = true;
            } else {
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt => env.move_selection(true),
                    KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt => {
                        env.move_selection(false)
                    }
                    KeyCode::PageUp => {
                        for _ in 0..8 {
                            env.move_selection(true);
                        }
                    }
                    KeyCode::PageDown => {
                        for _ in 0..8 {
                            env.move_selection(false);
                        }
                    }
                    KeyCode::Home => env.selected = 0,
                    KeyCode::End => env.selected = env.entries().len().saturating_sub(1),
                    _ => {}
                }
            }
        }
        if close_env {
            self.env_editor = None;
            self.set_msg("env edit cancelled");
            self.dirty = true;
            return;
        }
        if save {
            self.save_env_editor();
        } else if raw_edit {
            self.request_edit_env_source();
        }
        self.dirty = true;
    }

    fn save_env_editor(&mut self) {
        let Some(mut env) = self.env_editor.clone() else {
            return;
        };
        if env.editing {
            if let Err(e) = env.commit_buffer() {
                env.error = Some(e.to_string());
                self.env_editor = Some(env);
                self.dirty = true;
                return;
            }
        }
        match env.save_changes(&self.config_path) {
            Ok(()) => {
                self.env_editor = None;
                self.set_msg("env saved · Ctrl+S save & restart service");
            }
            Err(e) => {
                env.error = Some(e.to_string());
                self.env_editor = Some(env);
                self.set_msg(format!("env save failed: {e}"));
            }
        }
        self.dirty = true;
    }

    fn save_service_editor(&mut self) {
        let Some(mut ed) = self.service_editor.clone() else {
            return;
        };
        if ed.editing {
            ed.commit_buffer();
        }
        let name = ed
            .fields
            .iter()
            .find(|f| f.label == "name")
            .map(|f| f.value.trim().to_string())
            .unwrap_or_default();
        let is_new = ed.is_new;
        if let Err(e) = editor::save_fields(&self.config_path, ed.service_index, is_new, &ed.fields)
        {
            ed.error = Some(e.to_string());
            self.service_editor = Some(ed);
            return;
        }
        self.service_editor = None;
        self.set_msg("config saved");
        self.reload_config();
        if let Some(idx) = self.services.iter().position(|s| s.cfg.name == name) {
            let live = self.live_service_state(idx);
            let running = matches!(live, ServiceState::Running(_))
                || (matches!(live, ServiceState::Unknown)
                    && matches!(self.services[idx].state, ServiceState::Running(_)));
            if running {
                let now = Instant::now();
                self.services[idx].op = Op::Stopping {
                    since: now,
                    restart: true,
                };
                self.send_ctrl_c(idx);
                self.set_msg(format!("config saved; restarting {name}"));
            } else if self.start_service(idx) {
                self.set_msg(format!("config saved; starting {name}"));
            }
        }
        self.dirty = true;
    }

    fn live_service_state(&self, idx: usize) -> ServiceState {
        let Some((_, pane)) = &self.services[idx].ids else {
            return ServiceState::Missing;
        };
        let Ok(panes) = self.backend.poll_panes(&self.session) else {
            return ServiceState::Unknown;
        };
        let obs = panes.iter().find(|p| &p.pane_id == pane);
        crate::state::classify(obs)
    }

    fn topo_order(&self, targets: &[usize]) -> Vec<usize> {
        let mut wanted: Vec<usize> = targets.to_vec();
        let mut cursor = 0usize;
        while cursor < wanted.len() {
            let deps = self.services[wanted[cursor]].cfg.depends_on.clone();
            for dep in deps {
                if let Some(di) = self.services.iter().position(|s| s.cfg.name == dep) {
                    if !wanted.contains(&di) {
                        wanted.push(di);
                    }
                }
            }
            cursor += 1;
        }
        let mut indegree: HashMap<usize, usize> = wanted.iter().map(|&i| (i, 0)).collect();
        let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
        for &idx in &wanted {
            for dep in &self.services[idx].cfg.depends_on {
                if let Some(di) = self.services.iter().position(|s| s.cfg.name == *dep) {
                    if wanted.contains(&di) {
                        *indegree.entry(idx).or_insert(0) += 1;
                        children.entry(di).or_default().push(idx);
                    }
                }
            }
        }
        let mut queue: Vec<usize> = wanted
            .iter()
            .filter(|idx| indegree.get(idx).copied().unwrap_or(0) == 0)
            .copied()
            .collect();
        queue.sort_by_key(|&idx| self.services[idx].cfg.name.clone());
        let mut order = Vec::with_capacity(wanted.len());
        while let Some(idx) = queue.pop() {
            order.push(idx);
            if let Some(list) = children.get(&idx) {
                for &child in list {
                    if let Some(deg) = indegree.get_mut(&child) {
                        *deg = deg.saturating_sub(1);
                        if *deg == 0 {
                            queue.push(child);
                        }
                    }
                }
            }
        }
        for idx in wanted {
            if !order.contains(&idx) {
                order.push(idx);
            }
        }
        order
    }

    fn bulk_start_targets(&mut self, targets: &[usize]) -> usize {
        let order = self.topo_order(targets);
        let mut started = 0usize;
        for idx in order {
            if start_key(&self.services[idx].state).is_ok() && self.start_service(idx) {
                started += 1;
            }
        }
        started
    }

    fn bulk_start(&mut self) {
        let targets: Vec<usize> = (0..self.services.len()).collect();
        let started = self.bulk_start_targets(&targets);
        self.set_msg(format!(
            "start all: {started} service{}",
            if started == 1 { "" } else { "s" }
        ));
        self.dirty = true;
    }

    fn bulk_restart_targets(&mut self, targets: &[usize]) -> usize {
        let now = Instant::now();
        let order = self.topo_order(targets);
        let mut touched = 0usize;
        for &idx in order.iter().rev() {
            if matches!(self.services[idx].state, ServiceState::Running(_)) {
                let (op, acts) = restart_key(&self.services[idx].state, self.services[idx].op, now);
                self.services[idx].op = op;
                for act in acts {
                    match act {
                        Action::SendCtrlC => {
                            self.send_ctrl_c(idx);
                            touched += 1;
                        }
                        Action::Start => {
                            if self.start_service(idx) {
                                touched += 1;
                            }
                        }
                        Action::SlowNotice { .. } => {}
                    }
                }
            }
        }
        for &idx in &order {
            if matches!(
                self.services[idx].state,
                ServiceState::Idle | ServiceState::Crashed(_) | ServiceState::Missing
            ) && self.start_service(idx)
            {
                touched += 1;
            }
        }
        touched
    }

    fn bulk_restart(&mut self) {
        let targets: Vec<usize> = (0..self.services.len()).collect();
        let touched = self.bulk_restart_targets(&targets);
        self.set_msg(format!(
            "restart all: {touched} service{}",
            if touched == 1 { "" } else { "s" }
        ));
        self.dirty = true;
    }

    fn bulk_stop_targets(&mut self, targets: &[usize]) -> usize {
        let now = Instant::now();
        let order = self.topo_order(targets);
        let mut stopping = 0usize;
        for &idx in order.iter().rev() {
            if !targets.contains(&idx) {
                continue;
            }
            if let Ok((op, acts)) = stop_key(&self.services[idx].state, self.services[idx].op, now)
            {
                self.services[idx].op = op;
                for act in acts {
                    if matches!(act, Action::SendCtrlC) {
                        self.send_ctrl_c(idx);
                        stopping += 1;
                    }
                }
            }
        }
        stopping
    }

    fn bulk_stop(&mut self) {
        let targets: Vec<usize> = (0..self.services.len()).collect();
        let stopping = self.bulk_stop_targets(&targets);
        self.set_msg(format!(
            "stop all: {stopping} service{}",
            if stopping == 1 { "" } else { "s" }
        ));
        self.dirty = true;
    }

    fn bulk_start_group(&mut self, group: &str) {
        let targets = self.group_action_targets(group);
        let started = self.bulk_start_targets(&targets);
        self.set_msg(format!(
            "start group {group}: {started} service{}",
            if started == 1 { "" } else { "s" }
        ));
        self.dirty = true;
    }

    fn bulk_restart_group(&mut self, group: &str) {
        let targets = self.group_action_targets(group);
        let touched = self.bulk_restart_targets(&targets);
        self.set_msg(format!(
            "restart group {group}: {touched} service{}",
            if touched == 1 { "" } else { "s" }
        ));
        self.dirty = true;
    }

    fn bulk_stop_group(&mut self, group: &str) {
        let targets = self.group_action_targets(group);
        let stopping = self.bulk_stop_targets(&targets);
        self.set_msg(format!(
            "stop group {group}: {stopping} service{}",
            if stopping == 1 { "" } else { "s" }
        ));
        self.dirty = true;
    }

    fn load_workspace_picker(&mut self) {
        let entries = workspaces::registered_entries();
        self.open_workspace_picker(entries);
    }

    pub fn clear_selection(&mut self) {
        self.selection = None;
        self.selection_keyboard = false;
        self.selection_pending = None;
    }

    fn selection_text(&self) -> Option<String> {
        let sel = self.selection?;
        let lines = &self.services[self.selected].preview.text.lines;
        if lines.is_empty() {
            return None;
        }
        let (start, end) = sel.normalized();
        let last_line = end.line.min(lines.len() - 1);
        if start.line > last_line {
            return None;
        }
        let mut out = Vec::new();
        for (idx, text_line) in lines
            .iter()
            .enumerate()
            .take(last_line + 1)
            .skip(start.line)
        {
            let plain: String = text_line.spans.iter().map(|s| s.content.as_ref()).collect();
            let chars: Vec<char> = plain.chars().collect();
            let a = if idx == start.line {
                start.col.min(chars.len())
            } else {
                0
            };
            let b = if idx == end.line {
                end.col.saturating_add(1).min(chars.len())
            } else {
                chars.len()
            };
            let b = b.max(a);
            out.push(chars[a..b].iter().collect::<String>());
        }
        let text = out.join("\n");
        if text.trim().is_empty() {
            None
        } else {
            Some(text)
        }
    }

    pub fn copy_selection_or_visible(&mut self) {
        if self.selection.is_some() {
            let text = self.selection_text();
            self.clear_selection();
            match text {
                Some(text) => {
                    let count = text.lines().count();
                    self.copy_request = Some(text);
                    self.set_msg(format!(
                        "copied {count} line{}",
                        if count == 1 { "" } else { "s" }
                    ));
                }
                None => self.set_msg("nothing to copy"),
            }
        } else {
            self.copy_visible();
        }
    }

    fn preview_line_pos(&self, column: u16, row: u16) -> Option<LogPos> {
        let svc = self.services.get(self.selected)?;
        let (line, cell_col) = crate::ui::preview_text_position_layout(
            self.term_size,
            svc.preview.lines,
            svc.preview.scroll_from_bottom,
            column,
            row,
            self.zoom,
            self.split,
        )?;
        let text_line = svc.preview.text.lines.get(line)?;
        let plain: String = text_line.spans.iter().map(|s| s.content.as_ref()).collect();
        let n_chars = plain.chars().count();
        let col = if n_chars == 0 {
            0
        } else {
            cell_col.min(n_chars - 1)
        };
        Some(LogPos { line, col })
    }

    fn selection_start_pending(&mut self, column: u16, row: u16) -> bool {
        if let Some(pos) = self.preview_line_pos(column, row) {
            self.focus = Focus::Preview;
            self.selection_pending = Some(pos);
            true
        } else {
            false
        }
    }

    fn selection_drag_to(&mut self, column: u16, row: u16) {
        let Some(anchor) = self.selection_pending else {
            return;
        };
        let Some(pos) = self.preview_line_pos(column, row) else {
            return;
        };
        if self.interactive {
            self.interactive = false;
        }
        self.selection = Some(LogSelection { anchor, head: pos });
        self.selection_keyboard = false;
        self.dirty = true;
    }

    fn selection_finish(&mut self, button: MouseButton) {
        let Some(pos) = self.selection_pending.take() else {
            return;
        };
        if self.selection.is_none() && button == MouseButton::Right {
            // Right-click without dragging copies the clicked line.
            self.selection = Some(LogSelection {
                anchor: LogPos {
                    line: pos.line,
                    col: 0,
                },
                head: LogPos {
                    line: pos.line,
                    col: usize::MAX,
                },
            });
            self.selection_keyboard = false;
            self.copy_selection_or_visible();
        }
    }

    fn toggle_keyboard_selection(&mut self) {
        if self.selection_keyboard {
            self.clear_selection();
            self.dirty = true;
            return;
        }
        let vp = self.viewport();
        let svc = &self.services[self.selected];
        if svc.preview.lines == 0 {
            return;
        }
        let (start, _) = visible_range(svc.preview.lines, vp, svc.preview.scroll_from_bottom);
        let anchor = LogPos {
            line: start.min(svc.preview.lines.saturating_sub(1)),
            col: 0,
        };
        self.focus = Focus::Preview;
        self.selection = Some(LogSelection {
            anchor,
            head: LogPos {
                line: anchor.line,
                col: usize::MAX,
            },
        });
        self.selection_keyboard = true;
        self.selection_pending = None;
        self.dirty = true;
    }

    fn collapse_selection_to_head(&mut self) {
        let Some(sel) = &mut self.selection else {
            return;
        };
        let line = sel.head.line;
        sel.anchor = LogPos { line, col: 0 };
        sel.head = LogPos {
            line,
            col: usize::MAX,
        };
        self.dirty = true;
    }

    fn move_selection_head(&mut self, down: bool) {
        self.move_selection_head_by(if down { 1 } else { -1 });
    }

    fn move_selection_head_by(&mut self, delta: i32) {
        let total = self.services[self.selected].preview.lines;
        if total == 0 {
            return;
        }
        let Some(sel) = &mut self.selection else {
            return;
        };
        let max_line = total.saturating_sub(1);
        let new_line = if delta >= 0 {
            sel.head.line.saturating_add(delta as usize).min(max_line)
        } else {
            sel.head.line.saturating_sub(delta.unsigned_abs() as usize)
        };
        if new_line == sel.head.line {
            return;
        }
        sel.head.line = new_line;
        sel.head.col = usize::MAX;
        self.ensure_line_visible(new_line);
        self.dirty = true;
    }

    fn set_selection_head_line(&mut self, line: usize) {
        let total = self.services[self.selected].preview.lines;
        if total == 0 {
            return;
        }
        let new_line = line.min(total - 1);
        let Some(sel) = &mut self.selection else {
            return;
        };
        if new_line == sel.head.line {
            return;
        }
        sel.head.line = new_line;
        sel.head.col = usize::MAX;
        self.ensure_line_visible(new_line);
        self.dirty = true;
    }

    fn ensure_line_visible(&mut self, line: usize) {
        let vp = self.viewport();
        let total = self.services[self.selected].preview.lines;
        if total == 0 || vp == 0 {
            return;
        }
        let max_start = max_scroll(total, vp);
        let svc = &mut self.services[self.selected];
        let (start, end) = visible_range(total, vp, svc.preview.scroll_from_bottom);
        let target_start = if line < start {
            line
        } else if line >= end {
            line.saturating_sub(vp.saturating_sub(1))
        } else {
            return;
        }
        .min(max_start);
        svc.preview.scroll_from_bottom = max_start.saturating_sub(target_start);
        if svc.preview.scroll_from_bottom > 0 {
            svc.preview.follow = false;
        }
    }

    pub fn copy_visible(&mut self) {
        let vp = self.viewport();
        let svc = &self.services[self.selected];
        let (start, end) = visible_range(svc.preview.lines, vp, svc.preview.scroll_from_bottom);
        let lines = &svc.preview.text.lines;
        let end = end.min(lines.len());
        let start = start.min(end);
        let mut copied: Vec<String> = lines[start..end]
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        while copied.last().is_some_and(|l| l.trim().is_empty()) {
            copied.pop();
        }
        if copied.is_empty() {
            self.set_msg("nothing to copy");
            return;
        }
        let count = copied.len();
        self.copy_request = Some(copied.join("\n"));
        self.set_msg(format!(
            "copied {count} line{}",
            if count == 1 { "" } else { "s" }
        ));
    }

    pub fn reload_config(&mut self) {
        match self.try_reload_config() {
            Ok(()) => {}
            Err(e) => self.set_msg(format!("reload failed: {e}")),
        }
        self.dirty = true;
    }

    pub fn try_reload_config(&mut self) -> anyhow::Result<()> {
        let mut cfg = crate::config::load(&self.config_path)?;
        if let Some(profile) = self.active_profile.as_deref() {
            cfg.apply_profile(profile)?;
        }
        if cfg.session != self.session || cfg.socket != self.backend.socket {
            anyhow::bail!("session/socket cannot change while running");
        }
        let rec = backend::reconcile(&self.backend, &cfg)?;
        let old_services = std::mem::take(&mut self.services);
        let selected_name = old_services.get(self.selected).map(|s| s.cfg.name.clone());
        let old_selected = self.selected;
        let mut old_by_name: HashMap<String, Service> = old_services
            .into_iter()
            .map(|s| (s.cfg.name.clone(), s))
            .collect();
        let new_names: HashSet<&str> = cfg.services.iter().map(|s| s.name.as_str()).collect();
        let removed: Vec<String> = old_by_name
            .keys()
            .filter(|name| !new_names.contains(name.as_str()))
            .cloned()
            .collect();
        for name in removed {
            if let Some(old) = old_by_name.remove(&name) {
                if let Some((window_id, _)) = old.ids {
                    if let Err(e) = self.backend.kill_window(&window_id) {
                        self.set_msg(format!("{name}: kill window failed: {e}"));
                    }
                }
            }
            backend::clear_exit_status(&self.backend, &self.session, &name);
        }
        let mut new_services = Vec::with_capacity(cfg.services.len());
        for (i, scfg) in cfg.services.iter().enumerate() {
            let ids = rec.ids.get(i).cloned().flatten();
            let created = rec.created.get(i).copied().unwrap_or(false);
            if let Some(mut svc) = old_by_name.remove(&scfg.name) {
                if created {
                    svc.preview = Preview::default();
                    svc.state = ServiceState::Unknown;
                    svc.op = Op::None;
                    svc.last_command.clear();
                    svc.cpu_history.clear();
                    backend::clear_exit_status(&self.backend, &self.session, &scfg.name);
                } else if svc.ids != ids {
                    svc.state = ServiceState::Unknown;
                    svc.op = Op::None;
                }
                svc.ids = ids;
                svc.cfg = scfg.clone();
                new_services.push(svc);
            } else {
                new_services.push(Service {
                    cfg: scfg.clone(),
                    ids,
                    state: ServiceState::Unknown,
                    op: Op::None,
                    preview: Preview::default(),
                    cursor: None,
                    usage: None,
                    cpu_history: Vec::new(),
                    port_ready: None,
                    last_command: String::new(),
                    unseen: 0,
                });
            }
        }
        self.services = new_services;
        self.collapsed_groups.clear();
        self.log_dir = cfg.log_dir.clone();
        self.detach_key = cfg.detach_key.clone();
        if !self.theme_override {
            self.theme = cfg.theme;
        }
        self.theme_overrides = cfg.theme_overrides.clone();
        self.severity = cfg.severity.clone();
        self.keymap = cfg.keymap.clone();
        self.notify = cfg.notify;
        self.tasks = cfg.tasks.clone();
        self.send_health_config(true);
        self.clear_search();
        self.filter_query.clear();
        self.filter_editing = false;
        self.filter_orig = None;
        self.selected = selected_name
            .and_then(|name| self.services.iter().position(|s| s.cfg.name == name))
            .unwrap_or_else(|| old_selected.min(self.services.len().saturating_sub(1)));
        if let Some(idx) = self.overview.as_mut() {
            *idx = (*idx).min(self.services.len().saturating_sub(1));
        }
        self.split = self.split && self.services.len() >= 2;
        if self.term_size != (0, 0) {
            self.apply_preview_layout();
        }
        self.clamp_previews();
        self.request_capture_for_selected();
        self.refresh_window_keys();
        let n = self.services.len();
        let warnings = if rec.warnings.is_empty() {
            String::new()
        } else {
            format!(" · {}", rec.warnings.join("; "))
        };
        self.set_msg(format!("config reloaded: {n} services{warnings}"));
        self.dirty = true;
        Ok(())
    }

    pub fn request_capture_for_selected(&mut self) {
        if let Some((w, p)) = self.selected_service().ids.clone() {
            let _ = self.tx.send(PollCmd::Select {
                window_id: w,
                pane_id: p,
            });
        }
        self.sync_watch();
    }

    fn sync_watch(&self) {
        let panes: Vec<(String, String)> =
            self.services.iter().filter_map(|s| s.ids.clone()).collect();
        let _ = self.tx.send(PollCmd::Watch { panes });
    }

    /// Keep the root-table Alt+1..9 bindings in sync with the current window ids.
    pub fn refresh_window_keys(&self) {
        let windows: Vec<Option<String>> = self
            .services
            .iter()
            .map(|s| s.ids.as_ref().map(|(w, _)| w.clone()))
            .collect();
        self.backend.bind_window_keys(&windows, &self.detach_key);
    }

    pub fn tick(&mut self, now: Instant) {
        if let Some((_, t)) = &self.status_msg {
            if self.status_pinned {
                return;
            }
            if now.duration_since(*t) > Duration::from_secs(3) {
                if self.queued_msgs.is_empty() {
                    self.status_msg = None;
                } else {
                    let next = self.queued_msgs.remove(0);
                    self.status_pinned = Self::looks_like_error(&next);
                    self.status_msg = Some((next, now));
                }
                self.dirty = true;
            }
        }
    }

    pub fn apply(&mut self, msg: PollMsg, now: Instant) {
        match msg {
            PollMsg::Usage(usage) => {
                if self.status_pinned {
                    self.dismiss_status();
                }
                for s in &mut self.services {
                    let next = s
                        .ids
                        .as_ref()
                        .and_then(|(_, pane)| usage.get(pane).copied());
                    s.usage = next;
                    if let Some(u) = next {
                        s.cpu_history
                            .push(u.cpu_pct.round().clamp(0.0, 100.0) as u8);
                        if s.cpu_history.len() > CPU_HISTORY_LEN {
                            let drop = s.cpu_history.len() - CPU_HISTORY_LEN;
                            s.cpu_history.drain(0..drop);
                        }
                    } else {
                        s.cpu_history.clear();
                    }
                }
                self.dirty = true;
            }
            PollMsg::Health(health) => {
                if self.status_pinned {
                    self.dismiss_status();
                }
                for s in &mut self.services {
                    s.port_ready = health.get(&s.cfg.name).copied();
                }
                self.dirty = true;
            }
            PollMsg::Panes(obs) => {
                let selected = self.selected;
                let allow_relink = self.relink_on_next_panes;
                let mut ids_changed = false;
                let mut watch_changed = false;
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
                    let old_state = self.services[i].state.clone();
                    let old_op = self.services[i].op;
                    let base_observed = crate::state::classify(found);
                    let status_path = backend::exit_status_path(
                        &self.backend,
                        &self.session,
                        &self.services[i].cfg.name,
                    );
                    let observed = if matches!(base_observed, ServiceState::Idle) {
                        match old_op {
                            // A exit status from a requested stop is not a crash.
                            Op::Stopping { .. } => {
                                clear_status_file(&status_path, self);
                                ServiceState::Idle
                            }
                            Op::None => backend::read_exit_status(&status_path)
                                .map(crate::state::state_from_exit)
                                .unwrap_or(ServiceState::Idle),
                        }
                    } else {
                        base_observed
                    };
                    if let ServiceState::Running(c) = &observed {
                        self.services[i].last_command = c.clone();
                    }
                    let (state, op, actions) =
                        advance(old_state.clone(), old_op, observed, now, timeout);
                    if matches!(state, ServiceState::Missing) {
                        if self.services[i].ids.is_some() {
                            ids_changed = true;
                        }
                        self.services[i].ids = None;
                    } else if let Some(o) = found {
                        let new_ids = (o.window_id.clone(), o.pane_id.clone());
                        if self.services[i].ids.as_ref() != Some(&new_ids) {
                            ids_changed = true;
                            watch_changed = true;
                            self.services[i].ids = Some(new_ids.clone());
                            if i == selected {
                                let _ = self.tx.send(PollCmd::Select {
                                    window_id: new_ids.0,
                                    pane_id: new_ids.1,
                                });
                            }
                        }
                    }
                    let changed = state != old_state || op != old_op;
                    let crash = match &state {
                        ServiceState::Crashed(code)
                            if !matches!(old_state, ServiceState::Crashed(_)) =>
                        {
                            Some(*code)
                        }
                        _ => None,
                    };
                    self.services[i].state = state;
                    self.services[i].op = op;
                    if let Some(code) = crash {
                        let name = self.services[i].cfg.name.clone();
                        self.set_msg(format!("{name}: crashed (exit {code})"));
                        if self.notify {
                            self.notify_request =
                                Some((format!("{name} crashed"), format!("exit code {code}")));
                        }
                    }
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
                    if let Err(e) = self
                        .backend
                        .configure_session(&self.session, &self.detach_key)
                    {
                        self.set_msg(format!("{e}"));
                    }
                }
                if ids_changed {
                    self.refresh_window_keys();
                }
                if watch_changed {
                    self.sync_watch();
                }
            }
            PollMsg::SessionLost => {
                let had_ids = self.services.iter().any(|s| s.ids.is_some());
                let backend = self.backend.clone();
                let session = self.session.clone();
                for s in &mut self.services {
                    s.state = ServiceState::Missing;
                    s.op = Op::None;
                    s.ids = None;
                    s.usage = None;
                    s.unseen = 0;
                    backend::clear_exit_status(&backend, &session, &s.cfg.name);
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
                cursor,
            } => {
                let vp = self.viewport();
                let mut hit = false;
                let selected = self.selected;
                for (i, s) in self.services.iter_mut().enumerate() {
                    if s.ids.as_ref().map(|(_, p)| p.as_str()) == Some(pane_id.as_str()) {
                        let old_lines = s.preview.lines;
                        let old_text = std::mem::take(&mut s.preview.text);
                        let added = if !s.preview.follow && lines >= old_lines {
                            appended_lines(&old_text, &text).max(history_delta)
                        } else {
                            0
                        };
                        if i != selected && lines > old_lines {
                            s.unseen = s.unseen.saturating_add(lines - old_lines);
                        }
                        s.preview.text = text.clone();
                        s.preview.lines = lines;
                        s.cursor = cursor;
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
                    if self.status_pinned {
                        self.dismiss_status();
                    }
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
            Action::Start => {
                self.start_service(idx);
            }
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
                if self.notify {
                    self.notify_request = Some((
                        format!("{name} slow stop"),
                        format!("still running after {secs}s (limit {t}s)"),
                    ));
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
        let ids = backend::ensure_window(&self.backend, &self.session, &svc, &self.detach_key)?;
        if let Some(log_dir) = &self.log_dir {
            let path = backend::service_log_path(log_dir, &self.session, &svc.name);
            if let Err(e) = self.backend.ensure_log_pipe(&ids.1, &path) {
                self.set_msg(format!("{}: log pipe failed: {e}", svc.name));
            }
        }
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

    fn start_service(&mut self, idx: usize) -> bool {
        let deps = self.services[idx].cfg.depends_on.clone();
        for dep in deps {
            let Some(di) = self.services.iter().position(|s| s.cfg.name == dep) else {
                let name = self.services[idx].cfg.name.clone();
                self.set_msg(format!("{name}: blocked by unknown dependency {dep}"));
                return false;
            };
            match self.services[di].state.clone() {
                ServiceState::Running(_) => {}
                ServiceState::Idle | ServiceState::Crashed(_) | ServiceState::Missing => {
                    if !self.start_service(di) {
                        let name = self.services[idx].cfg.name.clone();
                        self.set_msg(format!("{name}: blocked by dependency {dep}"));
                        return false;
                    }
                }
                ServiceState::Unknown => {
                    let name = self.services[idx].cfg.name.clone();
                    self.set_msg(format!("{name}: blocked by dependency {dep}"));
                    return false;
                }
            }
        }
        let res = (|| -> anyhow::Result<()> {
            let (_, pane_id) = self.ensure_ids(idx)?;
            let svc = &self.services[idx];
            let cwd = svc.cfg.cwd.to_string_lossy().into_owned();
            backend::start_tracked_service(
                &self.backend,
                &self.session,
                &svc.cfg.name,
                &cwd,
                &svc.cfg.cmd,
                &pane_id,
            )
        })();
        match res {
            Ok(()) => {
                self.services[idx].op = Op::None;
                let name = self.services[idx].cfg.name.clone();
                self.set_msg(format!("{name}: start sent"));
                self.dirty = true;
                true
            }
            Err(e) => {
                self.set_msg(format!("start failed: {e}"));
                false
            }
        }
    }

    fn send_ctrl_c(&mut self, idx: usize) {
        if let Some((_, pane)) = self.services[idx].ids.clone() {
            let r = self.backend.send_key(&pane, "C-c");
            self.report(r);
        }
    }

    pub fn handle_mouse(&mut self, me: MouseEvent) {
        if self.help_open
            || self.mode == Mode::ConfirmKill
            || self.mode == Mode::ConfirmBulk
            || self.filter_editing
            || self.palette_open
            || self.service_editor.is_some()
            || self.env_editor.is_some()
            || self.workspace_picker.is_some()
            || self.edit_failure.is_some()
            || self.messages_open
            || self.details_open
            || self.global_search.is_some()
            || self.theme_picker.is_some()
            || self.keymap_editor.is_some()
            || self.overview.is_some()
        {
            return;
        }
        match me.kind {
            MouseEventKind::Moved => {
                if self.interactive || self.selection.is_some() || self.selection_pending.is_some()
                {
                    return;
                }
                let (w, h) = self.term_size;
                if me.row < 1 || me.row >= h.saturating_sub(1) {
                    return;
                }
                let target = if crate::ui::is_narrow(w) {
                    if self.focus == Focus::Sidebar
                        && !crate::ui::narrow_overlay_contains(
                            self.term_size,
                            me.column,
                            me.row,
                            self.services.len(),
                        )
                    {
                        Focus::Preview
                    } else if self.focus == Focus::Sidebar {
                        Focus::Sidebar
                    } else {
                        Focus::Preview
                    }
                } else if !self.zoom && me.column < crate::ui::sidebar_width(w) {
                    Focus::Sidebar
                } else {
                    Focus::Preview
                };
                if self.focus != target {
                    self.focus = target;
                    self.dirty = true;
                }
                return;
            }
            MouseEventKind::ScrollUp => {
                self.selection_pending = None;
                self.focus = Focus::Preview;
                self.scroll_selected(-3);
            }
            MouseEventKind::ScrollDown => {
                self.selection_pending = None;
                self.focus = Focus::Preview;
                self.scroll_selected(3);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if self.selection_start_pending(me.column, me.row) {
                    self.dirty = true;
                    return;
                }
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
                        let sidebar = if self.zoom {
                            0
                        } else {
                            crate::ui::sidebar_width(w)
                        };
                        if me.column < sidebar {
                            if self.interactive {
                                self.interactive = false;
                            }
                            self.focus = Focus::Sidebar;
                            match crate::ui::rail_hit_at(self.term_size, me.column, me.row, self) {
                                Some(crate::ui::RailHit::Service(idx)) => self.select(idx),
                                Some(crate::ui::RailHit::Group(group)) => {
                                    self.toggle_group_collapsed(&group)
                                }
                                None => {}
                            }
                        } else {
                            self.focus = Focus::Preview;
                        }
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Right) => {
                if self.selection.is_some() {
                    self.copy_selection_or_visible();
                } else {
                    self.selection_start_pending(me.column, me.row);
                }
            }
            MouseEventKind::Drag(MouseButton::Left | MouseButton::Right) => {
                self.selection_drag_to(me.column, me.row);
            }
            MouseEventKind::Up(button @ (MouseButton::Left | MouseButton::Right)) => {
                self.selection_finish(button);
            }
            _ => return,
        }
        self.dirty = true;
    }

    fn handle_interactive_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if self.bound("back", key.code, ctrl, alt) || (ctrl && key.code == KeyCode::Char('q')) {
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
            KeyCode::Enter => self.backend.send_key(&pane, "Enter"),
            KeyCode::Backspace => self.backend.send_key(&pane, "BSpace"),
            KeyCode::Tab => self.backend.send_key(&pane, "Tab"),
            KeyCode::Up => self.backend.send_key(&pane, "Up"),
            KeyCode::Down => self.backend.send_key(&pane, "Down"),
            KeyCode::Left => self.backend.send_key(&pane, "Left"),
            KeyCode::Right => self.backend.send_key(&pane, "Right"),
            KeyCode::Home => self.backend.send_key(&pane, "Home"),
            KeyCode::End => self.backend.send_key(&pane, "End"),
            KeyCode::PageUp => self.backend.send_key(&pane, "PageUp"),
            KeyCode::PageDown => self.backend.send_key(&pane, "PageDown"),
            KeyCode::Delete => self.backend.send_key(&pane, "DC"),
            KeyCode::Char(c) if ctrl => {
                let k = format!("C-{}", c.to_ascii_lowercase());
                self.backend.send_key(&pane, &k)
            }
            KeyCode::Char(c) => self.backend.send_literal(&pane, &c.to_string()),
            _ => Ok(()),
        };
        if let Err(e) = res {
            self.set_msg(format!("send failed: {e}"));
        }
        if let Err(e) = self.tx.send(PollCmd::CaptureNow) {
            self.set_msg(format!("poller disconnected: {e}"));
        }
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

    fn bound(&self, action: &str, code: KeyCode, ctrl: bool, alt: bool) -> bool {
        self.keymap
            .binding(action)
            .is_some_and(|binding| binding_matches(binding, code, ctrl, alt))
    }

    fn bound_index(&self, code: KeyCode, ctrl: bool, alt: bool) -> Option<usize> {
        if ctrl || alt {
            return None;
        }
        match code {
            KeyCode::Char(c) => self.keymap.index_for(c),
            _ => None,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, now: Instant) {
        self.dirty = true;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let code = key.code;
        if self.edit_failure.is_some() {
            self.handle_edit_failure_key(key, ctrl, alt);
            return;
        }
        if self.workspace_picker.is_some() {
            let mut close = false;
            let mut open: Option<PathBuf> = None;
            let close_by_key =
                self.bound("quit", code, ctrl, alt) || self.bound("workspace", code, ctrl, alt);
            {
                let picker = self.workspace_picker.as_mut().expect("picker checked");
                let last = picker.entries.len().saturating_sub(1);
                match code {
                    KeyCode::Esc if !ctrl && !alt => close = true,
                    KeyCode::Char('c') if ctrl && !alt => close = true,
                    _ if close_by_key => {
                        close = true;
                    }
                    KeyCode::Char('j') | KeyCode::Down if !ctrl && !alt => {
                        picker.selected = (picker.selected + 1).min(last);
                    }
                    KeyCode::Char('k') | KeyCode::Up if !ctrl && !alt => {
                        picker.selected = picker.selected.saturating_sub(1);
                    }
                    KeyCode::PageDown if !ctrl && !alt => {
                        picker.selected = (picker.selected + 10).min(last);
                    }
                    KeyCode::PageUp if !ctrl && !alt => {
                        picker.selected = picker.selected.saturating_sub(10);
                    }
                    KeyCode::Home if !ctrl && !alt => picker.selected = 0,
                    KeyCode::End if !ctrl && !alt => picker.selected = last,
                    KeyCode::Enter if !ctrl && !alt => {
                        if let Some(entry) = picker.entries.get(picker.selected) {
                            open = Some(entry.path.clone());
                        }
                    }
                    _ => {}
                }
            }
            if close {
                self.workspace_picker = None;
            }
            if let Some(path) = open {
                self.workspace_picker = None;
                self.workspace_request = Some(path);
            }
            return;
        }
        if self.env_editor.is_some() {
            self.handle_env_editor_key(key, ctrl, alt);
            return;
        }
        if self.service_editor.is_some() {
            self.handle_editor_key(key, ctrl, alt);
            return;
        }
        if self.keymap_editor.is_some() {
            self.handle_keymap_editor_key(key, ctrl, alt);
            return;
        }
        if self.overview.is_some() {
            self.handle_overview_key(key, ctrl, alt);
            return;
        }
        if self.messages_open {
            self.handle_messages_key(key, ctrl, alt);
            return;
        }
        if self.details_open {
            self.handle_details_key(key, ctrl, alt);
            return;
        }
        if self.global_search.is_some() {
            self.handle_global_search_key(key, ctrl, alt);
            return;
        }
        if self.theme_picker.is_some() {
            self.handle_theme_picker_key(key, ctrl, alt);
            return;
        }
        if self.palette_open {
            self.handle_palette_key(key, ctrl, alt);
            return;
        }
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
        if self.filter_editing {
            match key.code {
                KeyCode::Esc => self.close_filter(true),
                KeyCode::Enter => {
                    if !self.visible_service_indices().is_empty() {
                        self.close_filter(false);
                    }
                }
                KeyCode::Backspace => {
                    self.filter_query.pop();
                    self.filter_update_selection();
                }
                KeyCode::Char('u') if ctrl => {
                    self.filter_query.clear();
                    self.filter_update_selection();
                }
                KeyCode::Down => self.filter_move(true),
                KeyCode::Up => self.filter_move(false),
                KeyCode::Char(c) if !ctrl && !alt => {
                    self.filter_query.push(c);
                    self.filter_update_selection();
                }
                _ => {}
            }
            return;
        }
        if self.search_editing {
            match key.code {
                KeyCode::Esc => self.clear_search(),
                KeyCode::Enter => self.commit_search(),
                KeyCode::Backspace => {
                    self.search_query.pop();
                    self.search_line = None;
                }
                KeyCode::Char('u') if ctrl => {
                    self.search_query.clear();
                    self.search_line = None;
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    self.search_query.push(c);
                    self.search_line = None;
                }
                _ => {}
            }
            return;
        }
        if self.interactive {
            self.handle_interactive_key(key);
            return;
        }
        if self.mode == Mode::ConfirmKill {
            if !ctrl && !alt && (key.code == KeyCode::Char('y') || key.code == KeyCode::Char('Y')) {
                self.mode = Mode::Normal;
                let r = self.backend.kill_session(&self.session);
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
        if self.mode == Mode::ConfirmBulk {
            self.mode = Mode::Normal;
            let pending = self.pending_bulk.take();
            if !ctrl && !alt && (key.code == KeyCode::Char('y') || key.code == KeyCode::Char('Y')) {
                if let Some(pending) = pending {
                    self.execute_bulk(pending);
                }
            } else {
                self.set_msg("bulk action cancelled");
            }
            return;
        }

        match code {
            _ if self.bound("search", code, ctrl, alt) && self.focus == Focus::Sidebar => {
                self.open_filter()
            }
            _ if self.bound("search", code, ctrl, alt) => self.open_search(),
            _ if self.bound("copy", code, ctrl, alt) => self.copy_selection_or_visible(),
            _ if self.bound("select", code, ctrl, alt) => self.toggle_keyboard_selection(),
            _ if self.bound("reload", code, ctrl, alt) => self.reload_config(),
            _ if self.bound("workspace", code, ctrl, alt) => self.load_workspace_picker(),
            _ if self.bound("open", code, ctrl, alt) => self.open_selected_url(),
            _ if self.bound("details", code, ctrl, alt) => {
                self.details_open = true;
                self.details_scroll = 0;
            }
            _ if self.bound("messages", code, ctrl, alt) => {
                self.messages_open = true;
                self.messages_scroll = 0;
            }
            _ if self.bound("zoom", code, ctrl, alt) => self.toggle_zoom(),
            _ if self.bound("theme", code, ctrl, alt) => self.open_theme_picker(),
            _ if self.bound("search_all", code, ctrl, alt) => self.open_global_search(),
            _ if self.bound("keymap_editor", code, ctrl, alt) => {
                self.keymap_editor = Some(KeymapEditor::default());
            }
            _ if self.bound("collapse", code, ctrl, alt) => self.toggle_selected_group(),
            _ if self.bound("split", code, ctrl, alt) => self.toggle_split(),
            _ if self.bound("overview", code, ctrl, alt) => self.open_overview(),
            _ if self.bound("move_up", code, ctrl, alt) => self.move_selected_service(true),
            _ if self.bound("move_down", code, ctrl, alt) => self.move_selected_service(false),
            _ if self.bound("next_severity", code, ctrl, alt) => self.jump_severity(true),
            _ if self.bound("prev_severity", code, ctrl, alt) => self.jump_severity(false),
            _ if self.bound("back", code, ctrl, alt) && self.status_pinned => self.dismiss_status(),
            _ if self.bound("edit_service", code, ctrl, alt) => self.open_service_editor(),
            _ if self.bound("edit_config", code, ctrl, alt) => self.request_edit_config(),
            _ if self.bound("palette", code, ctrl, alt) => self.open_palette(),
            _ if self.bound("next_match", code, ctrl, alt) && !self.search_query.is_empty() => {
                self.search_jump(true)
            }
            _ if self.bound("prev_match", code, ctrl, alt) && !self.search_query.is_empty() => {
                self.search_jump(false)
            }
            _ if self.bound("back", code, ctrl, alt) && !self.search_query.is_empty() => {
                self.clear_search();
            }
            _ if self.bound("back", code, ctrl, alt) && self.selection.is_some() => {
                self.clear_selection();
            }
            KeyCode::Char(' ') if !ctrl && !alt && self.selection_keyboard => {
                self.collapse_selection_to_head();
            }
            _ if self.bound("focus_next", code, ctrl, alt)
                || self.bound("focus_prev", code, ctrl, alt) =>
            {
                self.focus = match self.focus {
                    Focus::Sidebar => Focus::Preview,
                    Focus::Preview => Focus::Sidebar,
                };
            }
            _ if self.bound("focus_rail", code, ctrl, alt) => self.focus = Focus::Sidebar,
            _ if self.bound("focus_preview", code, ctrl, alt) => self.focus = Focus::Preview,
            _ if self.bound("back", code, ctrl, alt) && self.focus == Focus::Preview => {
                self.focus = Focus::Sidebar;
            }
            _ if self.bound("back", code, ctrl, alt)
                && self.focus == Focus::Sidebar
                && crate::ui::is_narrow(self.term_size.0) =>
            {
                self.focus = Focus::Preview;
            }
            KeyCode::Char('c') if ctrl && !alt => {
                self.set_msg("q quits, x stops the selected service");
            }
            _ if self.bound("quit", code, ctrl, alt) => {
                self.quit = true;
                let _ = self.tx.send(PollCmd::Shutdown);
            }
            _ if self.bound("help", code, ctrl, alt) => {
                self.help_open = true;
                self.help_query.clear();
                self.help_scroll = 0;
            }
            _ if self.bound("kill", code, ctrl, alt) => {
                self.mode = Mode::ConfirmKill;
            }
            KeyCode::Char(_) if self.bound_index(code, ctrl, alt).is_some() => {
                let idx = self.bound_index(code, ctrl, alt).unwrap_or(0);
                if idx < self.services.len() {
                    self.select(idx);
                }
            }
            KeyCode::Char(_) | KeyCode::Down
                if self.bound("down", code, ctrl, alt)
                    || self.bound("down_arrow", code, ctrl, alt) =>
            {
                match self.focus {
                    Focus::Sidebar => {
                        if self.selected + 1 < self.services.len() {
                            self.select(self.selected + 1);
                        }
                    }
                    Focus::Preview => {
                        if self.selection_keyboard {
                            self.move_selection_head(true);
                        } else {
                            self.scroll_selected_lines(false);
                        }
                    }
                }
            }
            KeyCode::Char(_) | KeyCode::Up
                if self.bound("up", code, ctrl, alt) || self.bound("up_arrow", code, ctrl, alt) =>
            {
                match self.focus {
                    Focus::Sidebar => {
                        if self.selected > 0 {
                            self.select(self.selected - 1);
                        }
                    }
                    Focus::Preview => {
                        if self.selection_keyboard {
                            self.move_selection_head(false);
                        } else {
                            self.scroll_selected_lines(true);
                        }
                    }
                }
            }
            _ if self.bound("interactive", code, ctrl, alt) => {
                if self.selected_service().ids.is_some() {
                    self.clear_search();
                    self.clear_selection();
                    self.focus = Focus::Preview;
                    self.interactive = true;
                    let name = self.services[self.selected].cfg.name.clone();
                    backend::clear_exit_status(&self.backend, &self.session, &name);
                    self.set_msg("interactive preview: keys go to pane, Esc/Ctrl+q exits");
                } else {
                    self.set_msg("service is missing: press s to recreate it");
                }
            }
            _ if self.bound("start", code, ctrl, alt) => {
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
            _ if self.bound("stop", code, ctrl, alt) => {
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
            _ if self.bound("restart", code, ctrl, alt) => {
                let idx = self.selected;
                let (op, acts) = restart_key(&self.services[idx].state, self.services[idx].op, now);
                self.services[idx].op = op;
                for a in acts {
                    match a {
                        Action::SendCtrlC => self.send_ctrl_c(idx),
                        Action::Start => {
                            self.start_service(idx);
                        }
                        Action::SlowNotice { .. } => {}
                    }
                }
            }
            _ if self.bound("scroll_half_down", code, ctrl, alt) => {
                let half = (self.viewport() / 2).max(1) as i32;
                if self.selection_keyboard {
                    self.move_selection_head_by(half);
                } else {
                    self.scroll_selected(half);
                }
            }
            _ if self.bound("scroll_half_up", code, ctrl, alt) => {
                let half = (self.viewport() / 2).max(1) as i32;
                if self.selection_keyboard {
                    self.move_selection_head_by(-half);
                } else {
                    self.scroll_selected(-half);
                }
            }
            _ if self.bound("scroll_page_down", code, ctrl, alt) => {
                let page = self.viewport().max(1) as i32;
                if self.selection_keyboard {
                    self.move_selection_head_by(page);
                } else {
                    self.scroll_selected(page);
                }
            }
            _ if self.bound("scroll_page_up", code, ctrl, alt) => {
                let page = self.viewport().max(1) as i32;
                if self.selection_keyboard {
                    self.move_selection_head_by(-page);
                } else {
                    self.scroll_selected(-page);
                }
            }
            _ if self.bound("scroll_line_down", code, ctrl, alt) => {
                if self.selection_keyboard {
                    self.move_selection_head_by(1);
                } else {
                    self.scroll_selected(1);
                }
            }
            _ if self.bound("scroll_line_up", code, ctrl, alt) => {
                if self.selection_keyboard {
                    self.move_selection_head_by(-1);
                } else {
                    self.scroll_selected(-1);
                }
            }
            _ if self.bound("page_up", code, ctrl, alt) => {
                let vp = self.viewport();
                if self.selection_keyboard {
                    self.move_selection_head_by(-(vp.max(1) as i32));
                } else {
                    self.services[self.selected].preview.scroll_up_by(vp, vp);
                }
            }
            _ if self.bound("page_down", code, ctrl, alt) => {
                let vp = self.viewport();
                if self.selection_keyboard {
                    self.move_selection_head_by(vp.max(1) as i32);
                } else {
                    self.services[self.selected].preview.scroll_down_by(vp, vp);
                }
            }
            _ if self.bound("top", code, ctrl, alt) => {
                if self.selection_keyboard {
                    self.set_selection_head_line(0);
                } else {
                    let vp = self.viewport();
                    self.services[self.selected].preview.scroll_to_top(vp);
                }
            }
            _ if self.bound("follow", code, ctrl, alt) => {
                if self.selection_keyboard {
                    let total = self.services[self.selected].preview.lines;
                    self.set_selection_head_line(total.saturating_sub(1));
                } else {
                    let svc = &mut self.services[self.selected];
                    svc.preview.follow = true;
                    svc.preview.scroll_from_bottom = 0;
                    svc.preview.new_lines = 0;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::PaneObs;
    use crate::config::{Config, ServiceCfg};
    use std::sync::mpsc;

    fn test_cfg() -> Config {
        let svc = |name: &str| ServiceCfg {
            name: name.into(),
            cwd: std::path::PathBuf::from("/tmp"),
            cmd: "sleep 30".into(),
            autostart: false,
            stop_timeout_secs: 15,
            env: Vec::new(),
            shell: None,
            groups: Vec::new(),
            depends_on: Vec::new(),
            port: None,
            url: None,
        };
        Config {
            path: std::path::PathBuf::new(),
            session: "s".into(),
            socket: None,
            detach_key: "C-q".into(),
            stop_timeout_secs: 15,
            preview_lines: 500,
            log_dir: None,
            theme: Default::default(),
            theme_overrides: Default::default(),
            severity: Vec::new(),
            notify: false,
            profiles: Default::default(),
            keymap: Default::default(),
            active_profile: None,
            services: vec![svc("alpha"), svc("beta")],
            tasks: Vec::new(),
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
        let app = App::new(&test_cfg(), vec![None, None], Backend::new(None), tx, None);
        (app, rx)
    }

    #[test]
    fn topo_orders_dependencies_and_blocks_unknown_dependency() {
        let mut cfg = test_cfg();
        cfg.services[1].depends_on = vec!["alpha".into()];
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(&cfg, vec![None, None], Backend::new(None), tx, None);
        assert_eq!(app.topo_order(&[1]), vec![0, 1]);
        assert_eq!(app.topo_order(&[1, 0]), vec![0, 1]);

        app.services[0].state = ServiceState::Unknown;
        app.services[1].state = ServiceState::Idle;
        assert!(!app.start_service(1));
        assert!(app
            .status_msg
            .as_ref()
            .is_some_and(|(m, _)| m.contains("blocked by dependency alpha")));
    }

    #[test]
    fn crash_exit_status_sets_crashed_and_stop_discards_it() {
        let mut cfg = test_cfg();
        cfg.session = "s-crash".into();
        cfg.socket = Some("tux-app-crash-test".into());
        let backend = Backend::new(cfg.socket.clone());
        let status = backend::exit_status_path(&backend, &cfg.session, "alpha");
        std::fs::write(&status, "7\n").unwrap();

        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(
            &cfg,
            vec![
                Some(("@0".into(), "%0".into())),
                Some(("@1".into(), "%1".into())),
            ],
            backend.clone(),
            tx,
            None,
        );
        app.notify = true;
        let now = Instant::now();
        let idle = PaneObs {
            command: "bash".into(),
            shell_in_foreground: Some(true),
            ..obs("alpha", "@0", "%0")
        };
        app.apply(PollMsg::Panes(vec![idle.clone()]), now);
        assert_eq!(app.services[0].state, ServiceState::Crashed(7));
        assert!(app
            .status_msg
            .as_ref()
            .is_some_and(|(m, _)| m.contains("crashed (exit 7)")));
        let (title, body) = app.notify_request.take().expect("crash notification");
        assert!(title.contains("alpha crashed"), "{title}");
        assert!(body.contains('7'), "{body}");

        // A requested stop clears the recorded status instead of reporting a crash.
        std::fs::write(&status, "1\n").unwrap();
        app.services[0].op = Op::Stopping {
            since: now,
            restart: false,
        };
        app.apply(PollMsg::Panes(vec![idle]), now);
        assert_eq!(app.services[0].state, ServiceState::Idle);
        assert!(!status.exists());

        // Ctrl+C (130) while idle is not a crash either.
        std::fs::write(&status, "130\n").unwrap();
        let idle2 = PaneObs {
            command: "bash".into(),
            shell_in_foreground: Some(true),
            ..obs("alpha", "@0", "%0")
        };
        app.apply(PollMsg::Panes(vec![idle2]), now);
        assert_eq!(app.services[0].state, ServiceState::Idle);

        // A stale crash file is not deleted by a Running poll: a stale Running
        // snapshot can arrive after a fast crash wrote its exit status. Start
        // paths remove stale status files before spawning.
        std::fs::write(&status, "7\n").unwrap();
        app.apply(PollMsg::Panes(vec![obs("alpha", "@0", "%0")]), now);
        assert!(matches!(app.services[0].state, ServiceState::Running(_)));
        assert!(status.exists());
        let _ = std::fs::remove_file(&status);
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
            Backend::new(None),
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
            Backend::new(None),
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
            Backend::new(None),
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
            Backend::new(None),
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
            Backend::new(None),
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
            Backend::new(None),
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
            Backend::new(None),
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
