use crate::backend::{self, Backend, PaneObs, PaneUsage};
use crate::config::{Config, KeyBinding, Keymap, SeverityRule, TaskCfg, Theme, ThemeOverrides};
use crate::editor::{self, EnvEditor, ServiceEditor};
use crate::external_editor::{
    self, EditFailure, EditOutcome, EditRequest, EditTarget, EnvRollback,
};
use crate::poller::{HealthTarget, PollCmd, PollMsg};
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

pub const RESTART_STABLE_AFTER: Duration = Duration::from_secs(30);

pub fn restart_backoff_ms(base_ms: u64, attempt: u32) -> u64 {
    if base_ms == 0 {
        return 0;
    }
    let shift = attempt.saturating_sub(1).min(60);
    base_ms
        .saturating_mul(1u64 << shift)
        .min(crate::config::MAX_RESTART_DELAY_MS)
}

fn should_auto_restart(
    policy: crate::config::RestartPolicy,
    old_state: &ServiceState,
    new_state: &ServiceState,
) -> bool {
    use crate::config::RestartPolicy;
    match policy {
        RestartPolicy::No => false,
        RestartPolicy::OnFailure => {
            matches!(new_state, ServiceState::Crashed(_))
                && !matches!(old_state, ServiceState::Crashed(_))
        }
        RestartPolicy::Always => {
            (matches!(new_state, ServiceState::Crashed(_))
                && !matches!(old_state, ServiceState::Crashed(_)))
                || (matches!(old_state, ServiceState::Running(_))
                    && matches!(new_state, ServiceState::Idle))
        }
    }
}

#[derive(Debug, Clone)]
pub struct PendingStart {
    pub service: String,
    pub waiting_on: String,
    pub deadline: Instant,
    pub seen_running: bool,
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
    pub restart_attempts: u32,
    pub restart_pending: Option<Instant>,
    pub running_since: Option<Instant>,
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
    pub query: String,
    pub filter_editing: bool,
}

impl KeymapEditor {
    pub fn visible_actions(&self) -> Vec<usize> {
        let q = self.query.trim().to_lowercase();
        crate::config::KEYMAP_ACTIONS
            .iter()
            .enumerate()
            .filter_map(|(i, action)| {
                let scope = crate::config::key_scope(action);
                let scope_label = match scope {
                    crate::config::KeyScope::Global => "global",
                    crate::config::KeyScope::Editor => "editor",
                    crate::config::KeyScope::Env => "env",
                };
                if q.is_empty() || action.to_lowercase().contains(&q) || scope_label.contains(&q) {
                    Some(i)
                } else {
                    None
                }
            })
            .collect()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProfilePicker {
    pub names: Vec<String>,
    pub selected: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageLevel {
    Error,
    Warn,
    Info,
}

#[derive(Debug, Clone)]
pub struct MessageMeta {
    pub source: String,
    pub level: MessageLevel,
    pub at: Instant,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TaskStatus {
    Running,
    Exited(i32),
    Failed(String),
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct TaskRun {
    pub name: String,
    pub cmd: String,
    pub status: TaskStatus,
    pub exit_code: Option<i32>,
    pub output: Vec<String>,
    pub started: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Focus {
    Sidebar,
    Preview,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteAction {
    StartAll,
    StartDeps,
    StopDependents,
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
    ShowGraph,
    MoveServiceUp,
    MoveServiceDown,
    ToggleCollapse,
    DeleteService,
    DuplicateService,
    ProfilePicker,
    TaskManager,
    SettingsEditor,
    ToggleWrap,
    FilterLogs,
    PanLeft,
    PanRight,
    SplitNext,
    CopyLogPath,
    CopyServiceName,
    CopyServiceCommand,
    CopyServiceCwd,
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
            "start selected + dependencies",
            "start transitive dependencies first, then selected (A)",
            PaletteAction::StartDeps,
        ),
        palette_item(
            "stop selected + dependents",
            "stop transitive dependents first, then selected (D)",
            PaletteAction::StopDependents,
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
            "dependency graph",
            "topology view with readiness, ports and groups (G)",
            PaletteAction::ShowGraph,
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
        palette_item(
            "delete selected service",
            "remove a service from tux.json (asks to confirm)",
            PaletteAction::DeleteService,
        ),
        palette_item(
            "duplicate selected service",
            "copy a service entry and write tux.json",
            PaletteAction::DuplicateService,
        ),
        palette_item(
            "switch profile",
            "pick a configured service profile (P)",
            PaletteAction::ProfilePicker,
        ),
        palette_item(
            "task manager",
            "run, edit and inspect configured tasks (T)",
            PaletteAction::TaskManager,
        ),
        palette_item(
            "settings",
            "edit top-level tux.json options (,)",
            PaletteAction::SettingsEditor,
        ),
        palette_item(
            "toggle line wrap",
            "wrap long log lines instead of clipping them (~)",
            PaletteAction::ToggleWrap,
        ),
        palette_item(
            "filter output lines",
            "show only matching output lines (f)",
            PaletteAction::FilterLogs,
        ),
        palette_item(
            "pan output left",
            "scroll long lines left and right ({ / })",
            PaletteAction::PanLeft,
        ),
        palette_item(
            "pan output right",
            "scroll long lines right (})",
            PaletteAction::PanRight,
        ),
        palette_item(
            "split: next service",
            "choose the service shown beside the selected one (|)",
            PaletteAction::SplitNext,
        ),
        palette_item(
            "copy log file path",
            "copy the configured persistent log path for the selected service",
            PaletteAction::CopyLogPath,
        ),
        palette_item(
            "copy service name",
            "copy the selected service name to the clipboard",
            PaletteAction::CopyServiceName,
        ),
        palette_item(
            "copy service command",
            "copy the selected service shell command to the clipboard",
            PaletteAction::CopyServiceCommand,
        ),
        palette_item(
            "copy service cwd",
            "copy the selected service working directory to the clipboard",
            PaletteAction::CopyServiceCwd,
        ),
    ]
}

#[derive(Debug, Clone, Default)]
pub struct WorkspacePicker {
    pub entries: Vec<WorkspaceEntry>,
    pub selected: usize,
    pub query: String,
}

impl WorkspacePicker {
    pub fn visible_indices(&self) -> Vec<usize> {
        let q = self.query.trim().to_lowercase();
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                if q.is_empty()
                    || e.path.to_string_lossy().to_lowercase().contains(&q)
                    || e.session.to_lowercase().contains(&q)
                {
                    Some(i)
                } else {
                    None
                }
            })
            .collect()
    }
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
    pub profile_picker: Option<ProfilePicker>,
    pub profiles: std::collections::BTreeMap<String, Vec<String>>,
    pub settings_editor: Option<crate::editor::SettingsEditor>,
    pub task_manager_open: bool,
    pub task_manager_selected: usize,
    pub task_editor: Option<crate::editor::TaskEditor>,
    pub task_delete_confirm: Option<String>,
    pub task_runs: Vec<TaskRun>,
    pub task_cancel_request: Option<String>,
    pub task_scroll: usize,
    pub config_path: PathBuf,
    pub tasks: Vec<TaskCfg>,
    pub log_dir: Option<PathBuf>,
    pub log_max_bytes: u64,
    pub log_max_files: u32,
    pub interactive: bool,
    pub term_size: (u16, u16),
    pub status_msg: Option<(String, Instant)>,
    queued_msgs: Vec<String>,
    pub msg_history: Vec<String>,
    pub msg_meta: Vec<MessageMeta>,
    pub messages_filter: String,
    pub messages_editing: bool,
    pub status_pinned: bool,
    pub messages_open: bool,
    pub messages_scroll: usize,
    pub details_open: bool,
    pub details_scroll: usize,
    pub zoom: bool,
    pub wrap_logs: bool,
    pub hscroll: usize,
    pub log_filter_query: String,
    pub log_filter_editing: bool,
    pub theme_picker: Option<usize>,
    theme_before_picker: Option<Theme>,
    pub theme_override: bool,
    pub pending_bulk: Option<PendingBulk>,
    pub pending_starts: Vec<PendingStart>,
    pub global_search: Option<GlobalSearch>,
    pub keymap_editor: Option<KeymapEditor>,
    pub help_context: Option<String>,
    pub split: bool,
    pub split_neighbor: Option<usize>,
    pub split_focus_right: bool,
    pub overview: Option<usize>,
    pub overview_filter: usize,
    pub overview_sort: usize,
    pub graph_open: bool,
    pub graph_selected: usize,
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
                restart_attempts: 0,
                restart_pending: None,
                running_since: None,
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
            profile_picker: None,
            profiles: cfg.profiles.clone(),
            settings_editor: None,
            task_manager_open: false,
            task_manager_selected: 0,
            task_editor: None,
            task_delete_confirm: None,
            task_runs: Vec::new(),
            task_cancel_request: None,
            task_scroll: 0,
            config_path: cfg.path.clone(),
            log_dir: cfg.log_dir.clone(),
            log_max_bytes: cfg.log_max_bytes,
            log_max_files: cfg.log_max_files,
            interactive: false,
            term_size: (0, 0),
            status_msg: initial_msg.map(|m| (m, Instant::now())),
            queued_msgs: Vec::new(),
            msg_history: Vec::new(),
            msg_meta: Vec::new(),
            messages_filter: String::new(),
            messages_editing: false,
            status_pinned: false,
            messages_open: false,
            messages_scroll: 0,
            details_open: false,
            details_scroll: 0,
            zoom: false,
            wrap_logs: false,
            hscroll: 0,
            log_filter_query: String::new(),
            log_filter_editing: false,
            theme_picker: None,
            theme_before_picker: None,
            theme_override: false,
            pending_bulk: None,
            pending_starts: Vec::new(),
            global_search: None,
            keymap_editor: None,
            help_context: None,
            split: false,
            split_neighbor: None,
            split_focus_right: false,
            overview: None,
            overview_filter: 0,
            overview_sort: 0,
            graph_open: false,
            graph_selected: 0,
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
        let targets: Vec<HealthTarget> = self
            .services
            .iter()
            .filter_map(|s| {
                s.cfg.port.map(|port| HealthTarget {
                    service: s.cfg.name.clone(),
                    port,
                    path: s.cfg.health_path.clone(),
                    timeout_ms: s.cfg.health_timeout_ms,
                    expect: s.cfg.health_expect.clone(),
                })
            })
            .collect();
        if targets.is_empty() && !force {
            return;
        }
        let _ = self.tx.send(PollCmd::HealthConfig(targets));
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
            profile: self.active_profile.clone().unwrap_or_default(),
            wrap: self.wrap_logs,
            split_neighbor: self
                .split_neighbor
                .and_then(|idx| self.services.get(idx))
                .map(|s| s.cfg.name.clone())
                .unwrap_or_default(),
            overview_filter: self.overview_filter,
            overview_sort: self.overview_sort,
            task_selected: self
                .tasks
                .get(self.task_manager_selected)
                .map(|t| t.name.clone())
                .unwrap_or_default(),
            log_filter: self.log_filter_query.clone(),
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
        self.active_profile = if snap.profile.is_empty() {
            None
        } else if self.profiles.contains_key(&snap.profile) {
            Some(snap.profile.clone())
        } else {
            None
        };
        if let Some(idx) = self
            .services
            .iter()
            .position(|s| s.cfg.name == snap.selected)
        {
            self.selected = idx;
        }
        self.zoom = snap.zoom;
        self.split = snap.split && self.services.len() >= 2;
        self.split_neighbor = if self.split && !snap.split_neighbor.is_empty() {
            self.services
                .iter()
                .position(|s| s.cfg.name == snap.split_neighbor)
                .filter(|&idx| idx != self.selected)
        } else {
            None
        };
        self.wrap_logs = snap.wrap;
        if self.wrap_logs {
            self.hscroll = 0;
        }
        self.overview_filter = snap.overview_filter % 4;
        self.overview_sort = snap.overview_sort % 3;
        if let Some(idx) = self.tasks.iter().position(|t| t.name == snap.task_selected) {
            self.task_manager_selected = idx;
        }
        self.log_filter_query = snap.log_filter.clone();
        self.log_filter_editing = false;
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

    pub fn message_meta_len(&self) -> usize {
        self.msg_meta.len()
    }

    fn record_msg(&mut self, msg: &str) {
        if self.msg_history.last().map(String::as_str) != Some(msg) {
            self.msg_history.push(msg.to_string());
            let source = self
                .services
                .iter()
                .map(|s| s.cfg.name.as_str())
                .find(|name| {
                    msg.starts_with(&format!("{name}:")) || msg.starts_with(&format!("{name} "))
                })
                .unwrap_or("tux")
                .to_string();
            let lower = msg.to_ascii_lowercase();
            let level = if Self::looks_like_error(msg) {
                MessageLevel::Error
            } else if lower.contains("cancel")
                || lower.contains("slow")
                || lower.contains("waiting")
                || lower.contains("blocked")
                || lower.contains("unsaved")
            {
                MessageLevel::Warn
            } else {
                MessageLevel::Info
            };
            self.msg_meta.push(MessageMeta {
                source,
                level,
                at: Instant::now(),
            });
            if self.msg_history.len() > 100 {
                self.msg_history.remove(0);
                if !self.msg_meta.is_empty() {
                    self.msg_meta.remove(0);
                }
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
        self.hscroll = 0;
        self.split_focus_right = false;
        self.split_neighbor = None;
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
        self.split_focus_right = false;
        if self.split {
            self.focus = Focus::Preview;
            if self.split_neighbor == Some(self.selected)
                || self
                    .split_neighbor
                    .is_some_and(|i| i >= self.services.len())
            {
                self.split_neighbor = None;
            }
        } else {
            self.split_neighbor = None;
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
        let visible = self.overview_indices();
        let sel = if visible.contains(&self.selected) {
            self.selected
        } else {
            visible.first().copied().unwrap_or(self.selected)
        };
        self.overview = Some(sel);
        self.dirty = true;
    }

    /// Dependency-first service indices, stable by config order.
    pub fn graph_order(&self) -> Vec<usize> {
        let cfgs: Vec<crate::config::ServiceCfg> =
            self.services.iter().map(|s| s.cfg.clone()).collect();
        crate::config::service_topological_order(&cfgs)
            .unwrap_or_else(|_| cfgs.iter().collect())
            .into_iter()
            .filter_map(|svc| self.services.iter().position(|s| s.cfg.name == svc.name))
            .collect()
    }

    /// Graph rows as (service index, dependency depth), roots first.
    pub fn graph_rows(&self) -> Vec<(usize, usize)> {
        let mut depths: HashMap<String, usize> = HashMap::new();
        let mut rows = Vec::new();
        for idx in self.graph_order() {
            let svc = &self.services[idx];
            let depth = svc
                .cfg
                .depends_on
                .iter()
                .filter_map(|dep| depths.get(dep))
                .max()
                .map(|d| d + 1)
                .unwrap_or(0);
            depths.insert(svc.cfg.name.clone(), depth);
            rows.push((idx, depth));
        }
        rows
    }

    pub fn open_graph(&mut self) {
        let order = self.graph_order();
        self.graph_selected = order.iter().position(|&i| i == self.selected).unwrap_or(0);
        self.graph_open = true;
        self.dirty = true;
    }

    fn handle_graph_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        if ctrl || alt {
            return;
        }
        let last = self.graph_order().len().saturating_sub(1);
        if matches!(key.code, KeyCode::Esc | KeyCode::Char('q'))
            || self.bound("graph", key.code, ctrl, alt)
        {
            self.graph_open = false;
            return;
        }
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                self.graph_selected = (self.graph_selected + 1).min(last);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.graph_selected = self.graph_selected.saturating_sub(1);
            }
            KeyCode::PageDown => {
                self.graph_selected = (self.graph_selected + 8).min(last);
            }
            KeyCode::PageUp => {
                self.graph_selected = self.graph_selected.saturating_sub(8);
            }
            KeyCode::Home => self.graph_selected = 0,
            KeyCode::End => self.graph_selected = last,
            KeyCode::Enter => {
                if let Some(idx) = self.graph_order().get(self.graph_selected).copied() {
                    self.selected = idx;
                    self.focus = Focus::Sidebar;
                    self.split_focus_right = false;
                }
                self.graph_open = false;
            }
            _ => {}
        }
    }

    fn handle_overview_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool, now: Instant) {
        if ctrl || alt {
            return;
        }
        let Some(sel) = self.overview else {
            return;
        };
        let visible = self.overview_indices();
        if visible.is_empty() {
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('g')
            ) {
                self.overview = None;
            }
            return;
        }
        let cols = crate::ui::overview_columns(self.term_size.0);
        let mut pos = visible.iter().position(|&i| i == sel).unwrap_or(0);
        let mut activate = false;
        let mut open_details = false;
        let mut changed_filter = false;
        let mut changed_sort = false;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('g') => self.overview = None,
            KeyCode::Up | KeyCode::Char('k') => pos = pos.saturating_sub(cols),
            KeyCode::Down | KeyCode::Char('j') => pos = (pos + cols).min(visible.len() - 1),
            KeyCode::Left | KeyCode::Char('h') => pos = pos.saturating_sub(1),
            KeyCode::Right | KeyCode::Char('l') => pos = (pos + 1).min(visible.len() - 1),
            KeyCode::Home => pos = 0,
            KeyCode::End => pos = visible.len() - 1,
            KeyCode::Enter => {
                activate = true;
            }
            KeyCode::Char('i') => {
                open_details = true;
            }
            KeyCode::Char('f') => {
                self.overview_filter = (self.overview_filter + 1) % 4;
                changed_filter = true;
            }
            KeyCode::Char('o') => {
                self.overview_sort = (self.overview_sort + 1) % 3;
                changed_sort = true;
            }
            KeyCode::Char('s') => {
                let idx = visible[pos];
                match start_key(&self.services[idx].state) {
                    Ok(actions) => {
                        for a in actions {
                            if matches!(a, Action::Start) {
                                self.start_service(idx);
                            }
                        }
                    }
                    Err(msg) => self.set_msg(msg),
                }
            }
            KeyCode::Char('x') => {
                let idx = visible[pos];
                match stop_key(&self.services[idx].state, self.services[idx].op, now) {
                    Ok((op, actions)) => {
                        self.services[idx].op = op;
                        for a in actions {
                            if matches!(a, Action::SendCtrlC) {
                                self.send_ctrl_c(idx);
                            }
                        }
                    }
                    Err(msg) => self.set_msg(msg),
                }
            }
            KeyCode::Char('r') => {
                let idx = visible[pos];
                let (op, actions) =
                    restart_key(&self.services[idx].state, self.services[idx].op, now);
                self.services[idx].op = op;
                for a in actions {
                    match a {
                        Action::SendCtrlC => self.send_ctrl_c(idx),
                        Action::Start => {
                            self.start_service(idx);
                        }
                        Action::SlowNotice { .. } => {}
                    }
                }
            }
            _ => {}
        }
        if changed_filter || changed_sort {
            let visible = self.overview_indices();
            if let Some(&first) = visible.first() {
                self.overview = Some(first);
            }
        } else if activate || open_details {
            let idx = visible[pos];
            self.overview = None;
            self.select(idx);
            if open_details {
                self.details_open = true;
                self.details_scroll = 0;
            }
        } else if self.overview.is_some() {
            self.overview = Some(visible[pos]);
        }
        self.dirty = true;
    }

    pub fn split_neighbor_index(&self) -> usize {
        if self.services.len() < 2 {
            return self.selected;
        }
        if let Some(idx) = self.split_neighbor {
            if idx < self.services.len() && idx != self.selected {
                return idx;
            }
        }
        (self.selected + 1) % self.services.len()
    }

    pub fn active_preview_index(&self) -> usize {
        if self.split && self.split_focus_right && self.services.len() > 1 {
            self.split_neighbor_index()
        } else {
            self.selected
        }
    }

    pub fn next_split_neighbor(&mut self) {
        if self.services.len() < 2 {
            self.set_msg("split stage needs two services");
            return;
        }
        let current = self.split_neighbor_index();
        let mut next = (current + 1) % self.services.len();
        if next == self.selected {
            next = (next + 1) % self.services.len();
        }
        self.split_neighbor = Some(next);
        let name = self.services[next].cfg.name.clone();
        self.set_msg(format!("split neighbour: {name}"));
        self.dirty = true;
    }

    pub fn toggle_wrap(&mut self) {
        self.wrap_logs = !self.wrap_logs;
        if self.wrap_logs {
            self.hscroll = 0;
        }
        self.set_msg(if self.wrap_logs {
            "line wrap on".to_string()
        } else {
            format!(
                "line wrap off · {}/{} pan long lines",
                self.keymap.pan_left(),
                self.keymap.pan_right()
            )
        });
        self.dirty = true;
    }

    pub fn open_log_filter(&mut self) {
        self.focus = Focus::Preview;
        self.split_focus_right = false;
        self.log_filter_editing = true;
        self.set_msg("output filter · Enter apply · Esc clear");
        self.dirty = true;
    }

    pub fn clear_log_filter(&mut self) {
        self.log_filter_query.clear();
        self.log_filter_editing = false;
        self.services[self.selected].preview.scroll_from_bottom = 0;
        self.services[self.selected].preview.follow = true;
        self.dirty = true;
    }

    fn max_log_line_width(&self) -> usize {
        self.services[self.active_preview_index()]
            .preview
            .text
            .lines
            .iter()
            .map(|l| l.width())
            .max()
            .unwrap_or(0)
    }

    pub fn pan_output(&mut self, right: bool) {
        if self.wrap_logs {
            self.set_msg("line wrap is on · disable wrap to pan");
            return;
        }
        let view = self.preview_size.0.max(1) as usize;
        let max = self.max_log_line_width().saturating_sub(view);
        if right {
            self.hscroll = (self.hscroll + 4).min(max);
        } else {
            self.hscroll = self.hscroll.saturating_sub(4);
        }
        self.set_msg(format!("output column {}", self.hscroll));
        self.dirty = true;
    }

    pub fn copy_service_name(&mut self) {
        let name = self.services[self.selected].cfg.name.clone();
        self.copy_request = Some(name.clone());
        self.set_msg(format!("copied service name: {name}"));
    }

    pub fn copy_service_command(&mut self) {
        let cmd = self.services[self.selected].cfg.cmd.clone();
        self.copy_request = Some(cmd.clone());
        self.set_msg(format!("copied service command: {cmd}"));
    }

    pub fn copy_service_cwd(&mut self) {
        let cwd = self.services[self.selected].cfg.cwd.display().to_string();
        self.copy_request = Some(cwd.clone());
        self.set_msg(format!("copied service cwd: {cwd}"));
    }

    pub fn copy_log_path(&mut self) {
        let Some(log_dir) = &self.log_dir else {
            self.set_msg("log_dir is not configured");
            return;
        };
        let name = self.services[self.selected].cfg.name.clone();
        let path = backend::service_log_path(log_dir, &self.session, &name);
        let text = path.display().to_string();
        self.copy_request = Some(text.clone());
        self.set_msg(format!("copied log path: {text}"));
    }

    pub fn open_selected_log(&mut self) {
        let Some(path) = self.log_path_for_selected() else {
            self.set_msg("log_dir is not configured");
            return;
        };
        if !path.is_file() {
            self.set_msg(format!("log file not created yet: {}", path.display()));
            return;
        }
        let text = path.display().to_string();
        self.open_request = Some(text.clone());
        self.set_msg(format!("opening log: {text}"));
    }

    pub fn log_path_for_selected(&self) -> Option<PathBuf> {
        let log_dir = self.log_dir.as_ref()?;
        let name = &self.services[self.selected].cfg.name;
        Some(backend::service_log_path(log_dir, &self.session, name))
    }

    pub fn open_profile_picker(&mut self) {
        let names: Vec<String> = self.profiles.keys().cloned().collect();
        if names.is_empty() {
            self.set_msg("no profiles configured in tux.json");
            return;
        }
        let selected = self
            .active_profile
            .as_ref()
            .and_then(|p| names.iter().position(|n| n == p))
            .map(|i| i + 1)
            .unwrap_or(0);
        self.profile_picker = Some(ProfilePicker { names, selected });
        self.dirty = true;
    }

    pub fn profile_matches(&self, idx: usize) -> bool {
        let Some(profile) = self.active_profile.as_deref() else {
            return true;
        };
        let Some(targets) = self.profiles.get(profile) else {
            return true;
        };
        let Some(svc) = self.services.get(idx) else {
            return false;
        };
        targets.contains(&svc.cfg.name)
            || svc.cfg.groups.iter().any(|g| targets.contains(g))
            || svc.cfg.depends_on.iter().any(|d| targets.contains(d))
    }

    fn apply_profile_picker(&mut self, selected: usize) {
        let profile = self.profile_picker.as_ref().and_then(|p| {
            if selected == 0 {
                None
            } else {
                p.names.get(selected - 1).cloned()
            }
        });
        self.profile_picker = None;
        self.active_profile = profile;
        self.filter_query.clear();
        self.filter_editing = false;
        self.clear_search();
        let visible = self.visible_service_indices();
        if let Some(&idx) = visible.first() {
            if idx != self.selected {
                self.select(idx);
            } else {
                self.request_capture_for_selected();
            }
        }
        if let Some(profile) = self.active_profile.clone() {
            self.set_msg(format!("profile: {profile}"));
        } else {
            self.set_msg("profile: all services");
        }
        self.dirty = true;
    }

    pub fn open_settings_editor(&mut self) {
        let fields = editor::load_settings_fields(&self.config_path);
        self.settings_editor = Some(crate::editor::SettingsEditor {
            fields,
            selected: 0,
            editing: false,
            buffer: String::new(),
            error: None,
            dirty: false,
            confirm_discard: false,
        });
        self.set_msg("settings · Enter edit · Ctrl+S save · Esc close");
        self.dirty = true;
    }

    fn handle_settings_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        let edit_commit = self.bound("editor_edit", key.code, ctrl, alt);
        let cancel = self.bound("editor_cancel", key.code, ctrl, alt);
        let save_key = self.bound("editor_save", key.code, ctrl, alt);
        let mut save = false;
        let mut close = false;
        {
            let Some(ed) = self.settings_editor.as_mut() else {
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
                if ed.dirty && !ed.confirm_discard {
                    ed.confirm_discard = true;
                    self.set_msg("unsaved settings · Esc again to discard · Ctrl+S save");
                } else {
                    close = true;
                }
            } else if edit_commit {
                ed.buffer = ed
                    .fields
                    .get(ed.selected)
                    .map(|f| f.value.clone())
                    .unwrap_or_default();
                ed.editing = true;
                ed.error = None;
                ed.confirm_discard = false;
            } else if save_key {
                save = true;
            } else {
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt => {
                        ed.selected = ed.selected.saturating_sub(1);
                        ed.error = None;
                        ed.confirm_discard = false;
                    }
                    KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt => {
                        if ed.selected + 1 < ed.fields.len() {
                            ed.selected += 1;
                        }
                        ed.error = None;
                        ed.confirm_discard = false;
                    }
                    _ => {}
                }
            }
        }
        if close {
            self.settings_editor = None;
            self.set_msg("settings closed");
            self.dirty = true;
            return;
        }
        if save {
            self.save_settings_editor();
        }
        self.dirty = true;
    }

    fn save_settings_editor(&mut self) {
        let Some(mut ed) = self.settings_editor.clone() else {
            return;
        };
        if ed.editing {
            ed.commit_buffer();
        }
        match editor::save_settings_fields(&self.config_path, &ed.fields) {
            Ok(()) => {
                self.settings_editor = None;
                self.reload_config();
                self.set_msg("settings saved · config reloaded");
            }
            Err(e) => {
                ed.error = Some(e.to_string());
                self.settings_editor = Some(ed);
                self.set_msg("settings save failed");
            }
        }
        self.dirty = true;
    }

    pub fn open_task_manager(&mut self) {
        self.task_manager_open = true;
        self.task_manager_selected = self
            .task_manager_selected
            .min(self.tasks.len().saturating_sub(1));
        self.task_delete_confirm = None;
        self.task_scroll = 0;
        self.set_msg("tasks · Enter run · e edit · n new · d delete · x cancel · Esc close");
        self.dirty = true;
    }

    pub fn selected_task(&self) -> Option<&TaskCfg> {
        self.tasks.get(self.task_manager_selected)
    }

    pub fn task_run_plan(&self, name: &str) -> Vec<TaskCfg> {
        crate::config::task_plan(&self.tasks, name)
            .map(|plan| plan.into_iter().cloned().collect())
            .unwrap_or_default()
    }

    fn handle_task_manager_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool, now: Instant) {
        if self.task_editor.is_some() {
            self.handle_task_editor_key(key, ctrl, alt);
            return;
        }
        if ctrl || alt {
            return;
        }
        if key.code == KeyCode::Esc && self.task_delete_confirm.is_some() {
            self.task_delete_confirm = None;
            self.set_msg("delete cancelled");
            self.dirty = true;
            return;
        }
        let n = self.tasks.len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('T') => {
                self.task_manager_open = false;
                self.task_delete_confirm = None;
                self.dirty = true;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.task_manager_selected = self.task_manager_selected.saturating_sub(1);
                self.task_delete_confirm = None;
                self.task_scroll = 0;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if n > 0 {
                    self.task_manager_selected = (self.task_manager_selected + 1).min(n - 1);
                }
                self.task_delete_confirm = None;
                self.task_scroll = 0;
            }
            KeyCode::PageUp => {
                self.task_scroll = self.task_scroll.saturating_add(5);
            }
            KeyCode::PageDown => {
                self.task_scroll = self.task_scroll.saturating_sub(5);
            }
            KeyCode::Char('[') => self.task_scroll = self.task_scroll.saturating_add(1),
            KeyCode::Char(']') => self.task_scroll = self.task_scroll.saturating_sub(1),
            KeyCode::Enter | KeyCode::Char('r') => {
                if let Some(task) = self.selected_task().cloned() {
                    let running = self
                        .task_runs
                        .iter()
                        .rev()
                        .find(|r| r.name == task.name)
                        .is_some_and(|r| r.status == TaskStatus::Running);
                    if running {
                        self.set_msg(format!("task {} is already running", task.name));
                    } else {
                        self.task_request = Some(task.clone());
                        self.set_msg(format!("task queued: {}", task.name));
                    }
                }
            }
            KeyCode::Char('x') => {
                if let Some(task) = self.selected_task().cloned() {
                    let running = self
                        .task_runs
                        .iter()
                        .rev()
                        .find(|r| r.name == task.name)
                        .is_some_and(|r| r.status == TaskStatus::Running);
                    if running {
                        self.task_cancel_request = Some(task.name.clone());
                        self.set_msg(format!("cancelling task: {}", task.name));
                    } else {
                        self.set_msg(format!("task {} is not running", task.name));
                    }
                }
            }
            KeyCode::Char('n') => {
                self.task_editor = Some(crate::editor::TaskEditor {
                    index: self.tasks.len(),
                    is_new: true,
                    fields: editor::blank_task_fields(),
                    selected: 0,
                    editing: false,
                    buffer: String::new(),
                    error: None,
                    dirty: false,
                    confirm_discard: false,
                });
                self.set_msg("new task · Enter edit · Ctrl+S save · Esc close");
            }
            KeyCode::Char('e') => {
                if let Some(task) = self.selected_task().cloned() {
                    let index = self.task_manager_selected;
                    let fields = editor::load_task_fields(&self.config_path, index, &task);
                    self.task_editor = Some(crate::editor::TaskEditor {
                        index,
                        is_new: false,
                        fields,
                        selected: 0,
                        editing: false,
                        buffer: String::new(),
                        error: None,
                        dirty: false,
                        confirm_discard: false,
                    });
                }
            }
            KeyCode::Char('d') => {
                if let Some(task) = self.selected_task().cloned() {
                    if self.task_delete_confirm.as_deref() == Some(task.name.as_str()) {
                        let index = self.task_manager_selected;
                        match editor::delete_task(&self.config_path, index) {
                            Ok(()) => {
                                self.task_delete_confirm = None;
                                self.reload_config();
                                self.task_manager_selected = self
                                    .task_manager_selected
                                    .min(self.tasks.len().saturating_sub(1));
                                self.set_msg(format!("task deleted: {}", task.name));
                            }
                            Err(e) => self.set_msg(format!("task delete failed: {e}")),
                        }
                    } else {
                        self.task_delete_confirm = Some(task.name.clone());
                        self.set_msg(format!(
                            "delete task {}? press d again to confirm · Esc cancels",
                            task.name
                        ));
                    }
                }
            }
            KeyCode::Char('?') => {
                self.open_help(Some("tasks"));
            }
            _ => {}
        }
        let _ = now;
        self.dirty = true;
    }

    fn handle_task_editor_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        let edit_commit = self.bound("editor_edit", key.code, ctrl, alt);
        let cancel = self.bound("editor_cancel", key.code, ctrl, alt);
        let save_key = self.bound("editor_save", key.code, ctrl, alt);
        let mut save = false;
        let mut close = false;
        {
            let Some(ed) = self.task_editor.as_mut() else {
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
                if ed.dirty && !ed.confirm_discard {
                    ed.confirm_discard = true;
                    self.set_msg("unsaved task · Esc again to discard · Ctrl+S save");
                } else {
                    close = true;
                }
            } else if edit_commit {
                ed.buffer = ed
                    .fields
                    .get(ed.selected)
                    .map(|f| f.value.clone())
                    .unwrap_or_default();
                ed.editing = true;
                ed.error = None;
                ed.confirm_discard = false;
            } else if save_key {
                save = true;
            } else {
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt => {
                        ed.selected = ed.selected.saturating_sub(1);
                        ed.error = None;
                        ed.confirm_discard = false;
                    }
                    KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt => {
                        if ed.selected + 1 < ed.fields.len() {
                            ed.selected += 1;
                        }
                        ed.error = None;
                        ed.confirm_discard = false;
                    }
                    _ => {}
                }
            }
        }
        if close {
            self.task_editor = None;
            self.dirty = true;
            return;
        }
        if save {
            self.save_task_editor();
        }
        self.dirty = true;
    }

    fn save_task_editor(&mut self) {
        let Some(mut ed) = self.task_editor.clone() else {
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
        match editor::save_task_fields(&self.config_path, ed.index, ed.is_new, &ed.fields) {
            Ok(()) => {
                self.task_editor = None;
                self.reload_config();
                if let Some(idx) = self.tasks.iter().position(|t| t.name == name) {
                    self.task_manager_selected = idx;
                }
                self.set_msg(format!("task saved: {name}"));
            }
            Err(e) => {
                ed.error = Some(e.to_string());
                self.task_editor = Some(ed);
            }
        }
        self.dirty = true;
    }

    pub fn task_started(&mut self, task: &TaskCfg) {
        self.task_runs.push(TaskRun {
            name: task.name.clone(),
            cmd: task.cmd.clone(),
            status: TaskStatus::Running,
            exit_code: None,
            output: Vec::new(),
            started: Instant::now(),
        });
        if self.task_runs.len() > 50 {
            let drop = self.task_runs.len() - 50;
            self.task_runs.drain(0..drop);
        }
        self.set_msg(format!("task started: {}", task.name));
        self.dirty = true;
    }

    pub fn task_output(&mut self, name: &str, line: String) {
        if let Some(run) = self
            .task_runs
            .iter_mut()
            .rev()
            .find(|r| r.name == name && r.status == TaskStatus::Running)
        {
            run.output.push(line);
            if run.output.len() > 500 {
                run.output.remove(0);
            }
            self.dirty = true;
        }
    }

    pub fn task_finished(&mut self, name: &str, code: i32, cancelled: bool) {
        if let Some(run) = self
            .task_runs
            .iter_mut()
            .rev()
            .find(|r| r.name == name && r.status == TaskStatus::Running)
        {
            if cancelled {
                run.status = TaskStatus::Cancelled;
            } else {
                run.status = TaskStatus::Exited(code);
            }
            run.exit_code = Some(code);
        }
        if cancelled {
            self.set_msg(format!("task cancelled: {name}"));
        } else {
            self.set_msg(format!("task {name} exited with {code}"));
            if self.notify {
                let (title, body) = if code == 0 {
                    (format!("task {name} completed"), "exit code 0".to_string())
                } else {
                    (format!("task {name} failed"), format!("exit code {code}"))
                };
                self.notify_request = Some((title, body));
            }
        }
        self.dirty = true;
    }

    pub fn task_timed_out(&mut self, name: &str, secs: u64) {
        if let Some(run) = self
            .task_runs
            .iter_mut()
            .rev()
            .find(|r| r.name == name && r.status == TaskStatus::Running)
        {
            run.status = TaskStatus::Failed(format!("timed out after {secs}s"));
            run.exit_code = Some(124);
        }
        self.set_msg(format!("task {name} timed out after {secs}s"));
        if self.notify {
            self.notify_request =
                Some((format!("task {name} timed out"), format!("after {secs}s")));
        }
        self.dirty = true;
    }

    pub fn task_failed(&mut self, task: &TaskCfg, error: String) {
        self.task_runs.push(TaskRun {
            name: task.name.clone(),
            cmd: task.cmd.clone(),
            status: TaskStatus::Failed(error.clone()),
            exit_code: None,
            output: vec![error.clone()],
            started: Instant::now(),
        });
        self.set_msg(format!("task {} failed: {error}", task.name));
        if self.notify {
            self.notify_request = Some((format!("task {} failed", task.name), error));
        }
        self.dirty = true;
    }

    pub fn open_delete_service_editor(&mut self) {
        if self.services.len() <= 1 {
            self.set_msg("cannot delete the last service");
            return;
        }
        self.open_service_editor();
        if let Some(ed) = self.service_editor.as_mut() {
            ed.confirm_delete = true;
            let name = ed.service_name.clone();
            self.set_msg(format!(
                "delete service {name}? press Delete again to confirm · Esc cancels"
            ));
        }
        self.dirty = true;
    }

    pub fn duplicate_selected_service(&mut self) {
        let idx = self.selected;
        let fallback = self.services[idx].cfg.clone();
        let fields = editor::load_fields(&self.config_path, idx, &fallback);
        match editor::duplicate_service(&self.config_path, idx, &fields) {
            Ok(name) => {
                self.reload_config();
                if let Some(new_idx) = self.services.iter().position(|s| s.cfg.name == name) {
                    self.select(new_idx);
                }
                self.set_msg(format!("duplicated service as {name}"));
            }
            Err(e) => self.set_msg(format!("duplicate failed: {e}")),
        }
        self.dirty = true;
    }

    pub fn overview_indices(&self) -> Vec<usize> {
        let mut indices: Vec<usize> = (0..self.services.len())
            .filter(|&i| {
                let state = &self.services[i].state;
                match self.overview_filter {
                    1 => matches!(state, ServiceState::Running(_)),
                    2 => matches!(
                        state,
                        ServiceState::Crashed(_) | ServiceState::Missing | ServiceState::Unknown
                    ),
                    3 => {
                        matches!(state, ServiceState::Idle)
                            || matches!(self.services[i].op, Op::Stopping { .. })
                    }
                    _ => true,
                }
            })
            .collect();
        match self.overview_sort {
            1 => {
                indices.sort_by(|&a, &b| self.services[a].cfg.name.cmp(&self.services[b].cfg.name))
            }
            2 => indices.sort_by_key(|&i| match self.services[i].state {
                ServiceState::Running(_) => 0,
                ServiceState::Crashed(_) => 2,
                ServiceState::Missing => 3,
                ServiceState::Unknown => 4,
                ServiceState::Idle => {
                    if matches!(self.services[i].op, Op::Stopping { .. }) {
                        1
                    } else {
                        5
                    }
                }
            }),
            _ => {}
        }
        indices
    }

    pub fn overview_filter_label(&self) -> &'static str {
        match self.overview_filter {
            1 => "running",
            2 => "problems",
            3 => "idle/stopping",
            _ => "all",
        }
    }

    pub fn overview_sort_label(&self) -> &'static str {
        match self.overview_sort {
            1 => "name",
            2 => "state",
            _ => "config",
        }
    }

    pub fn open_help(&mut self, context: Option<&str>) {
        self.help_open = true;
        self.help_context = context.map(str::to_string);
        self.help_query.clear();
        self.help_scroll = 0;
        self.dirty = true;
    }

    pub fn visible_service_indices(&self) -> Vec<usize> {
        let base: Vec<usize> = (0..self.services.len())
            .filter(|&i| self.profile_matches(i))
            .collect();
        if self.filter_query.trim().is_empty() {
            return base;
        }
        let mut group_terms: Vec<String> = Vec::new();
        let mut state_terms: Vec<String> = Vec::new();
        let mut name_terms: Vec<&str> = Vec::new();
        for token in self.filter_query.split_whitespace() {
            if let Some(group) = token.strip_prefix("group:") {
                if !group.is_empty() {
                    group_terms.push(group.to_lowercase());
                    continue;
                }
            }
            if let Some(state) = token.strip_prefix("state:") {
                if !state.is_empty() {
                    state_terms.push(state.to_lowercase());
                    continue;
                }
            }
            name_terms.push(token);
        }
        let mut scored: Vec<(i32, usize)> = base
            .into_iter()
            .filter_map(|i| {
                let svc = &self.services[i];
                let groups_ok = group_terms.iter().all(|wanted| {
                    svc.cfg
                        .groups
                        .iter()
                        .any(|group| group.eq_ignore_ascii_case(wanted))
                });
                if !groups_ok {
                    return None;
                }
                let label = match svc.state {
                    ServiceState::Running(_) => "running",
                    ServiceState::Idle => "idle",
                    ServiceState::Crashed(_) => "crashed",
                    ServiceState::Missing => "missing",
                    ServiceState::Unknown => "unknown",
                };
                if !state_terms.iter().all(|wanted| wanted == label) {
                    return None;
                }
                if name_terms.is_empty() {
                    return Some((0, i));
                }
                let mut score = 0;
                for term in &name_terms {
                    score += crate::state::fuzzy_score(term, &svc.cfg.name)?;
                }
                Some((score, i))
            })
            .collect();
        if !name_terms.is_empty() {
            scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        }
        scored.into_iter().map(|(_, i)| i).collect()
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
            query: String::new(),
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
            PaletteAction::StartDeps => {
                let idx = self.selected;
                self.start_selected_with_deps(idx);
            }
            PaletteAction::StopDependents => {
                let idx = self.selected;
                self.stop_selected_with_dependents(idx);
            }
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
            PaletteAction::ShowGraph => self.open_graph(),
            PaletteAction::MoveServiceUp => self.move_selected_service(true),
            PaletteAction::MoveServiceDown => self.move_selected_service(false),
            PaletteAction::ToggleCollapse => self.toggle_selected_group(),
            PaletteAction::DeleteService => self.open_delete_service_editor(),
            PaletteAction::DuplicateService => self.duplicate_selected_service(),
            PaletteAction::ProfilePicker => self.open_profile_picker(),
            PaletteAction::TaskManager => self.open_task_manager(),
            PaletteAction::SettingsEditor => self.open_settings_editor(),
            PaletteAction::ToggleWrap => self.toggle_wrap(),
            PaletteAction::FilterLogs => self.open_log_filter(),
            PaletteAction::PanLeft => self.pan_output(false),
            PaletteAction::PanRight => self.pan_output(true),
            PaletteAction::SplitNext => self.next_split_neighbor(),
            PaletteAction::CopyLogPath => self.copy_log_path(),
            PaletteAction::CopyServiceName => self.copy_service_name(),
            PaletteAction::CopyServiceCommand => self.copy_service_command(),
            PaletteAction::CopyServiceCwd => self.copy_service_cwd(),
            PaletteAction::RunTask(name) => {
                if let Some(task) = self.tasks.iter().find(|t| t.name == name).cloned() {
                    self.task_request = Some(task);
                    self.set_msg(format!("task queued: {name}"));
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
        if self.messages_editing {
            match key.code {
                KeyCode::Esc => {
                    self.messages_editing = false;
                    self.messages_filter.clear();
                    self.messages_scroll = 0;
                }
                KeyCode::Enter => self.messages_editing = false,
                KeyCode::Backspace => {
                    self.messages_filter.pop();
                    self.messages_scroll = 0;
                }
                KeyCode::Char('u') if ctrl => {
                    self.messages_filter.clear();
                    self.messages_scroll = 0;
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    self.messages_filter.push(c);
                    self.messages_scroll = 0;
                }
                _ => {}
            }
            self.dirty = true;
            return;
        }
        if ctrl || alt {
            return;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('m') => {
                self.messages_open = false;
                self.messages_filter.clear();
                self.messages_editing = false;
            }
            KeyCode::Char('/') => {
                self.messages_editing = true;
                self.messages_scroll = 0;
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
            KeyCode::Char('y') => {
                let q = self.messages_filter.to_lowercase();
                let copied: Vec<String> = self
                    .msg_history
                    .iter()
                    .filter(|m| q.is_empty() || m.to_lowercase().contains(&q))
                    .cloned()
                    .collect();
                if copied.is_empty() {
                    self.set_msg("nothing to copy");
                } else {
                    let count = copied.len();
                    self.copy_request = Some(copied.join("\n"));
                    self.status_msg = Some((format!("copied {count} messages"), Instant::now()));
                }
            }
            KeyCode::Char('c') => {
                let count = self.msg_history.len();
                self.msg_history.clear();
                self.msg_meta.clear();
                self.messages_scroll = 0;
                self.messages_filter.clear();
                self.messages_editing = false;
                self.status_msg = Some((format!("cleared {count} messages"), Instant::now()));
            }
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
            KeyCode::Char('o') => self.open_selected_url(),
            KeyCode::Char('p') => self.copy_log_path(),
            KeyCode::Char('l') => self.open_selected_log(),
            KeyCode::Char('e') => {
                self.details_open = false;
                self.open_service_editor();
            }
            _ => {}
        }
    }

    fn handle_keymap_editor_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool) {
        let Some(ed) = self.keymap_editor.as_ref() else {
            return;
        };
        let capturing = ed.capturing;
        let filter_editing = ed.filter_editing;
        if filter_editing {
            match key.code {
                KeyCode::Esc | KeyCode::Enter => {
                    let ed = self.keymap_editor.as_mut().unwrap();
                    ed.filter_editing = false;
                    if key.code == KeyCode::Esc {
                        ed.query.clear();
                        ed.selected = 0;
                    }
                }
                KeyCode::Backspace => {
                    let ed = self.keymap_editor.as_mut().unwrap();
                    ed.query.pop();
                    ed.selected = 0;
                }
                KeyCode::Char('u') if ctrl => {
                    let ed = self.keymap_editor.as_mut().unwrap();
                    ed.query.clear();
                    ed.selected = 0;
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    let ed = self.keymap_editor.as_mut().unwrap();
                    ed.query.push(c);
                    ed.selected = 0;
                }
                _ => {}
            }
            self.dirty = true;
            return;
        }
        let visible = ed.visible_actions();
        let selected_pos = ed.selected.min(visible.len().saturating_sub(1));
        let selected = visible.get(selected_pos).copied().unwrap_or(0);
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
            KeyCode::Char('/') if !ctrl && !alt => {
                let ed = self.keymap_editor.as_mut().unwrap();
                ed.filter_editing = true;
            }
            KeyCode::Char('j') | KeyCode::Down if !ctrl && !alt => {
                let ed = self.keymap_editor.as_mut().unwrap();
                if ed.selected + 1 < ed.visible_actions().len() {
                    ed.selected += 1;
                }
            }
            KeyCode::Char('k') | KeyCode::Up if !ctrl && !alt => {
                let ed = self.keymap_editor.as_mut().unwrap();
                ed.selected = ed.selected.saturating_sub(1);
            }
            KeyCode::PageDown if !ctrl && !alt => {
                let ed = self.keymap_editor.as_mut().unwrap();
                let next = (ed.selected + 8).min(ed.visible_actions().len().saturating_sub(1));
                ed.selected = next;
            }
            KeyCode::PageUp if !ctrl && !alt => {
                let ed = self.keymap_editor.as_mut().unwrap();
                ed.selected = ed.selected.saturating_sub(8);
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
            KeyCode::Enter if !ctrl && !alt => {
                self.keymap_editor.as_mut().unwrap().capturing = true;
            }
            _ => {}
        }
        self.dirty = true;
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
            dirty: false,
            confirm_discard: false,
            confirm_delete: false,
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
            dirty: false,
            confirm_discard: false,
            confirm_delete: false,
        });
        self.set_msg(
            "edit service · Enter edit · Delete remove · Ctrl+D duplicate · Ctrl+E env · Ctrl+S save",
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
            dirty: false,
            confirm_discard: false,
            confirm_delete: false,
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
        let mut delete_now = false;
        let mut duplicate_now = false;
        let mut notice: Option<String> = None;
        let edit_commit = self.bound("editor_edit", key.code, ctrl, alt);
        let cancel = self.bound("editor_cancel", key.code, ctrl, alt);
        let save_key = self.bound("editor_save", key.code, ctrl, alt);
        let new_key = self.bound("editor_new", key.code, ctrl, alt);
        let env_key = self.bound("editor_env", key.code, ctrl, alt);
        let raw_key = self.bound("editor_raw", key.code, ctrl, alt);
        let delete_key = self.bound("editor_delete", key.code, ctrl, alt);
        let duplicate_key = self.bound("editor_duplicate", key.code, ctrl, alt);
        let service_names: Vec<String> = self.services.iter().map(|s| s.cfg.name.clone()).collect();
        let group_names: Vec<String> = self
            .services
            .iter()
            .flat_map(|s| s.cfg.groups.iter().cloned())
            .collect();
        {
            let Some(ed) = self.service_editor.as_mut() else {
                return;
            };
            if ed.editing {
                if cancel {
                    ed.editing = false;
                    ed.buffer.clear();
                    if ed.dirty {
                        ed.confirm_discard = true;
                    }
                } else if edit_commit {
                    ed.commit_buffer();
                } else if save_key {
                    save = true;
                } else if key.code == KeyCode::Tab && !ctrl && !alt {
                    let field = ed.fields.get(ed.selected).map(|f| f.label).unwrap_or("");
                    let candidates: Vec<String> = match field {
                        "depends_on" => service_names
                            .iter()
                            .filter(|n| n.as_str() != ed.service_name)
                            .cloned()
                            .collect(),
                        "groups" => group_names.clone(),
                        _ => Vec::new(),
                    };
                    if !candidates.is_empty() {
                        let existing: Vec<String> = ed
                            .buffer
                            .split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect();
                        if let Some(next) = candidates.iter().find(|c| !existing.contains(c)) {
                            if ed.buffer.trim().is_empty() {
                                ed.buffer = next.clone();
                            } else {
                                let trimmed = ed.buffer.trim_end().trim_end_matches(',');
                                ed.buffer = format!("{trimmed}, {next}");
                            }
                            ed.error = None;
                            ed.dirty = true;
                            ed.confirm_discard = false;
                        }
                    }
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
                if ed.confirm_delete {
                    ed.confirm_delete = false;
                    notice = Some("delete cancelled".into());
                } else if ed.dirty && !ed.confirm_discard {
                    ed.confirm_discard = true;
                    notice =
                        Some("unsaved changes · Esc again to discard · Ctrl+S save".to_string());
                } else {
                    close_editor = true;
                }
            } else if edit_commit {
                ed.buffer = ed.selected_value().to_string();
                ed.editing = true;
                ed.error = None;
                ed.confirm_discard = false;
                ed.confirm_delete = false;
            } else if save_key {
                save = true;
            } else if new_key {
                new_service = true;
            } else if env_key {
                env_edit = true;
            } else if raw_key {
                raw_edit = true;
            } else if delete_key {
                if ed.is_new {
                    notice = Some("save the service before deleting it".into());
                } else if ed.confirm_delete {
                    delete_now = true;
                } else {
                    ed.confirm_delete = true;
                    notice = Some(format!(
                        "delete service {}? press Delete again to confirm · Esc cancels",
                        ed.service_name
                    ));
                }
            } else if duplicate_key {
                if ed.is_new {
                    notice = Some("save the service before duplicating it".into());
                } else {
                    duplicate_now = true;
                }
            } else {
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt => {
                        ed.selected = ed.selected.saturating_sub(1);
                        ed.error = None;
                        ed.confirm_discard = false;
                        ed.confirm_delete = false;
                    }
                    KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt => {
                        if ed.selected + 1 < ed.fields.len() {
                            ed.selected += 1;
                        }
                        ed.error = None;
                        ed.confirm_discard = false;
                        ed.confirm_delete = false;
                    }
                    _ => {}
                }
            }
        }
        if let Some(msg) = notice {
            self.set_msg(msg);
        }
        if close_editor {
            self.service_editor = None;
            self.set_msg("config edit cancelled");
            self.dirty = true;
            return;
        }
        if delete_now {
            self.delete_service_from_editor();
        } else if duplicate_now {
            self.duplicate_service_from_editor();
        } else if save {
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

    fn delete_service_from_editor(&mut self) {
        let Some(ed) = self.service_editor.clone() else {
            return;
        };
        let name = ed.service_name.clone();
        match editor::delete_service(&self.config_path, ed.service_index) {
            Ok(()) => {
                self.service_editor = None;
                self.reload_config();
                self.set_msg(format!("service deleted: {name}"));
            }
            Err(e) => {
                if let Some(ed) = self.service_editor.as_mut() {
                    ed.error = Some(e.to_string());
                    ed.confirm_delete = false;
                }
            }
        }
        self.dirty = true;
    }

    fn duplicate_service_from_editor(&mut self) {
        let Some(ed) = self.service_editor.clone() else {
            return;
        };
        match editor::duplicate_service(&self.config_path, ed.service_index, &ed.fields) {
            Ok(name) => {
                self.service_editor = None;
                self.reload_config();
                if let Some(idx) = self.services.iter().position(|s| s.cfg.name == name) {
                    self.select(idx);
                }
                self.set_msg(format!("duplicated service as {name}"));
            }
            Err(e) => {
                if let Some(ed) = self.service_editor.as_mut() {
                    ed.error = Some(e.to_string());
                }
            }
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
                if env.is_dirty() && !env.confirm_discard {
                    env.confirm_discard = true;
                    self.set_msg("unsaved env changes · Esc again to discard · Ctrl+S save");
                } else {
                    close_env = true;
                }
            } else if env_edit {
                env.start_edit_selected();
                env.confirm_discard = false;
            } else if env_add {
                env.start_add();
                env.confirm_discard = false;
            } else if env_delete {
                env.delete_selected();
                env.confirm_discard = false;
            } else if env_source {
                env.toggle_target();
                env.confirm_discard = false;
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

    fn start_selected_with_deps(&mut self, idx: usize) {
        let name = self.services[idx].cfg.name.clone();
        let plan: Vec<String> = self
            .topo_order(&[idx])
            .into_iter()
            .map(|i| self.services[i].cfg.name.clone())
            .collect();
        let started = self.start_service(idx);
        let detail = plan.join(", ");
        if started {
            self.set_msg(format!("start {name} + deps: {detail}"));
        } else {
            self.set_msg(format!("start {name} + deps failed"));
        }
        self.dirty = true;
    }

    fn stop_selected_with_dependents(&mut self, idx: usize) {
        let name = self.services[idx].cfg.name.clone();
        let mut order = vec![idx];
        let mut cursor = 0usize;
        while cursor < order.len() {
            let current = self.services[order[cursor]].cfg.name.clone();
            for (i, svc) in self.services.iter().enumerate() {
                if svc.cfg.depends_on.iter().any(|d| d == &current) && !order.contains(&i) {
                    order.push(i);
                }
            }
            cursor += 1;
        }
        let now = Instant::now();
        let mut stopping = 0usize;
        for &i in order.iter().rev() {
            if let Ok((op, acts)) = stop_key(&self.services[i].state, self.services[i].op, now) {
                self.services[i].op = op;
                for act in acts {
                    if matches!(act, Action::SendCtrlC) {
                        self.send_ctrl_c(i);
                        stopping += 1;
                    }
                }
            }
        }
        let names: Vec<String> = order
            .iter()
            .map(|&i| self.services[i].cfg.name.clone())
            .collect();
        self.set_msg(format!(
            "stop {name} + dependents: {stopping} service{} ({})",
            if stopping == 1 { "" } else { "s" },
            names.join(", ")
        ));
        self.dirty = true;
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
        let cfg = crate::config::load(&self.config_path)?;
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
                    svc.restart_attempts = 0;
                    svc.restart_pending = None;
                    svc.running_since = None;
                    backend::clear_exit_status(&self.backend, &self.session, &scfg.name);
                } else if svc.ids != ids {
                    svc.state = ServiceState::Unknown;
                    svc.op = Op::None;
                    svc.restart_pending = None;
                    svc.running_since = None;
                }
                if svc.cfg.restart != scfg.restart
                    || svc.cfg.restart_delay_ms != scfg.restart_delay_ms
                    || svc.cfg.restart_max != scfg.restart_max
                {
                    svc.restart_attempts = 0;
                    svc.restart_pending = None;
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
                    restart_attempts: 0,
                    restart_pending: None,
                    running_since: None,
                });
            }
        }
        self.services = new_services;
        self.pending_starts.clear();
        self.collapsed_groups.clear();
        self.log_dir = cfg.log_dir.clone();
        self.log_max_bytes = cfg.log_max_bytes;
        self.log_max_files = cfg.log_max_files;
        self.detach_key = cfg.detach_key.clone();
        if !self.theme_override {
            self.theme = cfg.theme;
        }
        self.theme_overrides = cfg.theme_overrides.clone();
        self.severity = cfg.severity.clone();
        self.keymap = cfg.keymap.clone();
        self.notify = cfg.notify;
        self.tasks = cfg.tasks.clone();
        self.profiles = cfg.profiles.clone();
        if self
            .active_profile
            .as_ref()
            .is_some_and(|p| !self.profiles.contains_key(p))
        {
            self.active_profile = None;
        }
        self.send_health_config(true);
        self.clear_search();
        self.filter_query.clear();
        self.filter_editing = false;
        self.filter_orig = None;
        self.selected = selected_name
            .and_then(|name| self.services.iter().position(|s| s.cfg.name == name))
            .unwrap_or_else(|| old_selected.min(self.services.len().saturating_sub(1)));
        if !self.profile_matches(self.selected) {
            if let Some(&idx) = self.visible_service_indices().first() {
                self.selected = idx;
            }
        }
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
        self.tick_restarts(now);
        self.process_pending_starts(now);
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

    fn tick_restarts(&mut self, now: Instant) {
        let mut due = Vec::new();
        for (i, svc) in self.services.iter_mut().enumerate() {
            if matches!(svc.state, ServiceState::Running(_)) {
                match svc.running_since {
                    Some(since) => {
                        let stable_after = Duration::from_secs(svc.cfg.restart_reset_secs.max(1));
                        if svc.restart_attempts > 0
                            && now.saturating_duration_since(since) >= stable_after
                        {
                            svc.restart_attempts = 0;
                            svc.restart_pending = None;
                            self.dirty = true;
                        }
                    }
                    None => svc.running_since = Some(now),
                }
                continue;
            }
            svc.running_since = None;
            if svc.restart_pending.is_some_and(|at| now >= at) {
                due.push(i);
            }
        }
        for idx in due {
            if matches!(self.services[idx].state, ServiceState::Running(_)) {
                continue;
            }
            self.services[idx].restart_pending = None;
            self.start_service_inner(idx, false);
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
                self.process_pending_starts(Instant::now());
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
                    if matches!(self.services[i].state, ServiceState::Running(_)) {
                        if !matches!(old_state, ServiceState::Running(_)) {
                            self.services[i].running_since = Some(now);
                        }
                        self.services[i].restart_pending = None;
                    } else {
                        self.services[i].running_since = None;
                        let policy = self.services[i].cfg.restart;
                        let eligible = !matches!(old_op, Op::Stopping { .. })
                            && self.services[i].restart_pending.is_none()
                            && should_auto_restart(policy, &old_state, &self.services[i].state);
                        if eligible {
                            let name = self.services[i].cfg.name.clone();
                            let max = self.services[i].cfg.restart_max;
                            let cause = match &self.services[i].state {
                                ServiceState::Crashed(code) => {
                                    format!("crashed (exit {code})")
                                }
                                _ => "exited cleanly".to_string(),
                            };
                            if self.services[i].restart_attempts >= max {
                                self.set_msg(format!(
                                    "{name}: {cause} · restart limit reached ({max})"
                                ));
                            } else {
                                self.services[i].restart_attempts += 1;
                                let attempt = self.services[i].restart_attempts;
                                let delay_ms = restart_backoff_ms(
                                    self.services[i].cfg.restart_delay_ms,
                                    attempt,
                                );
                                self.services[i].restart_pending =
                                    Some(now + Duration::from_millis(delay_ms));
                                self.set_msg(format!(
                                    "{name}: {cause} · restart attempt {attempt}/{max} in {delay_ms}ms"
                                ));
                            }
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
                self.process_pending_starts(Instant::now());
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
                    s.restart_attempts = 0;
                    s.restart_pending = None;
                    s.running_since = None;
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
            if let Err(e) =
                self.backend
                    .ensure_log_pipe(&ids.1, &path, self.log_max_bytes, self.log_max_files)
            {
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
        self.start_service_inner(idx, true)
    }

    fn restart_state_reset(&mut self, idx: usize, reset_restart: bool) {
        if reset_restart {
            self.services[idx].restart_attempts = 0;
            self.services[idx].restart_pending = None;
            self.services[idx].running_since = None;
        } else {
            self.services[idx].restart_pending = None;
            self.services[idx].running_since = None;
        }
    }

    fn dep_ready(&self, idx: usize) -> bool {
        matches!(self.services[idx].state, ServiceState::Running(_))
            && (self.services[idx].cfg.port.is_none()
                || self.services[idx].port_ready == Some(true))
    }

    fn start_service_inner(&mut self, idx: usize, reset_restart: bool) -> bool {
        self.restart_state_reset(idx, reset_restart);
        if reset_restart {
            self.pending_starts
                .retain(|p| p.service != self.services[idx].cfg.name);
        }
        let deps = self.services[idx].cfg.depends_on.clone();
        for dep in &deps {
            let Some(di) = self.services.iter().position(|s| s.cfg.name == *dep) else {
                let name = self.services[idx].cfg.name.clone();
                self.set_msg(format!("{name}: blocked by unknown dependency {dep}"));
                return false;
            };
            match self.services[di].state.clone() {
                ServiceState::Running(_) => {}
                ServiceState::Idle | ServiceState::Crashed(_) | ServiceState::Missing => {
                    if !self.start_service_inner(di, reset_restart) {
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
        if self.services[idx].cfg.wait_for_ready {
            for dep in &deps {
                let Some(di) = self.services.iter().position(|s| s.cfg.name == *dep) else {
                    continue;
                };
                if !self.dep_ready(di) {
                    let name = self.services[idx].cfg.name.clone();
                    let deadline = self
                        .pending_starts
                        .iter()
                        .find(|p| p.service == name)
                        .map(|p| p.deadline)
                        .unwrap_or_else(|| {
                            Instant::now()
                                + Duration::from_secs(self.services[idx].cfg.ready_timeout_secs)
                        });
                    let seen_running = self
                        .services
                        .iter()
                        .position(|s| s.cfg.name == *dep)
                        .is_some_and(|di| {
                            matches!(self.services[di].state, ServiceState::Running(_))
                        });
                    if let Some(p) = self.pending_starts.iter_mut().find(|p| p.service == name) {
                        p.waiting_on = dep.clone();
                        p.seen_running = seen_running;
                    } else {
                        self.pending_starts.push(PendingStart {
                            service: name.clone(),
                            waiting_on: dep.clone(),
                            deadline,
                            seen_running,
                        });
                    }
                    self.set_msg(format!("{name}: waiting for {dep}"));
                    self.dirty = true;
                    return true;
                }
            }
        }
        self.launch_service(idx, reset_restart)
    }

    fn launch_service(&mut self, idx: usize, reset_restart: bool) -> bool {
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
                self.services[idx].restart_pending = None;
                if reset_restart {
                    self.services[idx].restart_attempts = 0;
                    self.services[idx].running_since = None;
                }
                let name = self.services[idx].cfg.name.clone();
                self.set_msg(format!("{name}: start sent"));
                self.dirty = true;
                true
            }
            Err(e) => {
                self.services[idx].restart_pending = None;
                self.set_msg(format!("start failed: {e}"));
                false
            }
        }
    }

    fn process_pending_starts(&mut self, now: Instant) {
        let mut progressed = true;
        let mut guard = 0;
        while progressed && guard < 32 {
            progressed = false;
            guard += 1;
            let mut idx = 0;
            while idx < self.pending_starts.len() {
                let service = self.pending_starts[idx].service.clone();
                let waiting_on = self.pending_starts[idx].waiting_on.clone();
                let deadline = self.pending_starts[idx].deadline;
                let Some(si) = self.services.iter().position(|s| s.cfg.name == service) else {
                    self.pending_starts.remove(idx);
                    continue;
                };
                if matches!(self.services[si].state, ServiceState::Running(_)) {
                    self.pending_starts.remove(idx);
                    continue;
                }
                let dep_state = self
                    .services
                    .iter()
                    .position(|s| s.cfg.name == waiting_on)
                    .map(|di| {
                        let svc = &self.services[di];
                        let pending = self
                            .pending_starts
                            .iter()
                            .any(|p| p.service == svc.cfg.name);
                        (svc.state.clone(), svc.restart_pending.is_some(), pending)
                    });
                if let Some((ref dep_state, restarting, dep_pending)) = dep_state {
                    if matches!(dep_state, ServiceState::Running(_)) {
                        self.pending_starts[idx].seen_running = true;
                    }
                    let seen_running = self.pending_starts[idx].seen_running;
                    let reason = match dep_state {
                        ServiceState::Crashed(code) => Some(format!("crashed, exit {code}")),
                        ServiceState::Idle if seen_running => Some("stopped".to_string()),
                        ServiceState::Missing => Some("missing".to_string()),
                        _ => None,
                    };
                    if let Some(reason) = reason {
                        if !restarting && !dep_pending {
                            self.pending_starts.remove(idx);
                            self.set_msg(format!(
                                "{service}: dependency {waiting_on} failed ({reason})"
                            ));
                            continue;
                        }
                    }
                }
                if now >= deadline {
                    self.pending_starts.remove(idx);
                    self.set_msg(format!(
                        "{service}: readiness timeout waiting for {waiting_on}"
                    ));
                    continue;
                }
                let ready = match self.services.iter().position(|s| s.cfg.name == waiting_on) {
                    Some(di) => self.dep_ready(di),
                    None => self.services[si]
                        .cfg
                        .depends_on
                        .iter()
                        .filter_map(|d| self.services.iter().position(|s| s.cfg.name == *d))
                        .all(|di| self.dep_ready(di)),
                };
                if ready {
                    self.pending_starts.remove(idx);
                    self.start_service_inner(si, false);
                    progressed = true;
                    continue;
                }
                idx += 1;
            }
        }
    }

    fn send_ctrl_c(&mut self, idx: usize) {
        let name = self.services[idx].cfg.name.clone();
        self.pending_starts.retain(|p| p.service != name);
        self.services[idx].restart_pending = None;
        if let Some((_, pane)) = self.services[idx].ids.clone() {
            let r = self.backend.send_key(&pane, "C-c");
            self.report(r);
        }
    }

    pub fn handle_mouse(&mut self, me: MouseEvent) {
        if self.handle_overlay_mouse(me) {
            self.dirty = true;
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
                    self.split_focus_right = false;
                    self.dirty = true;
                }
                if self.focus == Focus::Preview
                    && self.split
                    && crate::ui::split_right_contains(
                        self.term_size,
                        self.zoom,
                        self.selected,
                        self.services.len(),
                        me.column,
                        me.row,
                    )
                {
                    self.split_focus_right = true;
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
                            self.split_focus_right = self.split
                                && crate::ui::split_right_contains(
                                    self.term_size,
                                    self.zoom,
                                    self.selected,
                                    self.services.len(),
                                    me.column,
                                    me.row,
                                );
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

    fn handle_overlay_mouse(&mut self, me: MouseEvent) -> bool {
        let active = self.edit_failure.is_some()
            || matches!(self.mode, Mode::ConfirmKill | Mode::ConfirmBulk)
            || self.help_open
            || self.graph_open
            || self.details_open
            || self.messages_open
            || self.global_search.is_some()
            || self.palette_open
            || self.service_editor.is_some()
            || self.env_editor.is_some()
            || self.settings_editor.is_some()
            || self.task_manager_open
            || self.keymap_editor.is_some()
            || self.theme_picker.is_some()
            || self.workspace_picker.is_some()
            || self.overview.is_some()
            || self.profile_picker.is_some()
            || self.filter_editing
            || self.log_filter_editing
            || self.search_editing;
        if !active {
            return false;
        }
        match me.kind {
            MouseEventKind::ScrollUp => self.scroll_overlay(true),
            MouseEventKind::ScrollDown => self.scroll_overlay(false),
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(hit) = crate::ui::overlay_hit(self, me.column, me.row) {
                    match hit {
                        crate::ui::OverlayHit::Palette(i) => self.palette_selected = i,
                        crate::ui::OverlayHit::Workspace(i) => {
                            if let Some(p) = self.workspace_picker.as_mut() {
                                p.selected = i;
                            }
                        }
                        crate::ui::OverlayHit::Theme(i) => {
                            self.theme_picker = Some(i);
                            self.theme = Theme::from_index(i);
                        }
                        crate::ui::OverlayHit::Keymap(i) => {
                            if let Some(ed) = self.keymap_editor.as_mut() {
                                ed.selected = i;
                            }
                        }
                        crate::ui::OverlayHit::Overview(i) => self.overview = Some(i),
                        crate::ui::OverlayHit::GlobalSearch(i) => {
                            if let Some(gs) = self.global_search.as_mut() {
                                gs.selected = i;
                            }
                        }
                        crate::ui::OverlayHit::Profile(i) => {
                            if let Some(p) = self.profile_picker.as_mut() {
                                p.selected = i;
                            }
                        }
                        crate::ui::OverlayHit::Task(i) => {
                            self.task_manager_selected = i;
                            self.task_delete_confirm = None;
                            self.task_scroll = 0;
                        }
                        crate::ui::OverlayHit::ServiceEditor(i) => {
                            if let Some(ed) = self.service_editor.as_mut() {
                                ed.selected = i;
                                ed.confirm_discard = false;
                            }
                        }
                        crate::ui::OverlayHit::TaskEditor(i) => {
                            if let Some(ed) = self.task_editor.as_mut() {
                                ed.selected = i;
                                ed.confirm_discard = false;
                            }
                        }
                        crate::ui::OverlayHit::Settings(i) => {
                            if let Some(ed) = self.settings_editor.as_mut() {
                                ed.selected = i;
                                ed.confirm_discard = false;
                            }
                        }
                        crate::ui::OverlayHit::EnvEditor(i) => {
                            if let Some(ed) = self.env_editor.as_mut() {
                                ed.selected = i;
                                ed.confirm_discard = false;
                            }
                        }
                        crate::ui::OverlayHit::ScrollPage(dir) => {
                            for _ in 0..8usize {
                                self.scroll_overlay(dir < 0);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        true
    }

    fn scroll_overlay(&mut self, up: bool) {
        let step: usize = 1;
        if self.help_open {
            self.help_scroll = if up {
                self.help_scroll.saturating_sub(3)
            } else {
                self.help_scroll.saturating_add(3)
            };
        } else if self.graph_open {
            let last = self.graph_order().len().saturating_sub(1);
            if up {
                self.graph_selected = self.graph_selected.saturating_sub(step);
            } else {
                self.graph_selected = (self.graph_selected + step).min(last);
            }
        } else if self.details_open {
            self.details_scroll = if up {
                self.details_scroll.saturating_sub(3)
            } else {
                self.details_scroll.saturating_add(3)
            };
        } else if self.messages_open {
            self.messages_scroll = if up {
                self.messages_scroll.saturating_sub(3)
            } else {
                self.messages_scroll.saturating_add(3)
            };
        } else if let Some(gs) = self.global_search.as_mut() {
            if up {
                gs.selected = gs.selected.saturating_sub(step);
            } else {
                gs.selected = gs.selected.saturating_add(step);
            }
        } else if self.palette_open {
            if up {
                self.palette_selected = self.palette_selected.saturating_sub(1);
            } else {
                let len = self.palette_items().len();
                self.palette_selected = (self.palette_selected + 1).min(len.saturating_sub(1));
            }
        } else if let Some(idx) = self.theme_picker {
            let next = if up {
                (idx + Theme::ALL.len() - 1) % Theme::ALL.len()
            } else {
                (idx + 1) % Theme::ALL.len()
            };
            self.theme_picker = Some(next);
            self.theme = Theme::from_index(next);
        } else if self.keymap_editor.is_some() {
            let len = self
                .keymap_editor
                .as_ref()
                .map(|e| e.visible_actions().len())
                .unwrap_or(0);
            if let Some(ed) = self.keymap_editor.as_mut() {
                if up {
                    ed.selected = ed.selected.saturating_sub(1);
                } else {
                    ed.selected = (ed.selected + 1).min(len.saturating_sub(1));
                }
            }
        } else if self.workspace_picker.is_some() {
            let len = self
                .workspace_picker
                .as_ref()
                .map(|p| p.visible_indices().len())
                .unwrap_or(0);
            if let Some(p) = self.workspace_picker.as_mut() {
                if up {
                    p.selected = p.selected.saturating_sub(1);
                } else {
                    p.selected = (p.selected + 1).min(len.saturating_sub(1));
                }
            }
        } else if self.overview.is_some() {
            let visible = self.overview_indices();
            if !visible.is_empty() {
                let cur = self.overview.unwrap_or(0);
                let pos = visible.iter().position(|&i| i == cur).unwrap_or(0);
                let next = if up {
                    pos.saturating_sub(1)
                } else {
                    (pos + 1).min(visible.len() - 1)
                };
                self.overview = Some(visible[next]);
            }
        } else if let Some(p) = self.profile_picker.as_mut() {
            let last = p.names.len();
            if up {
                p.selected = p.selected.saturating_sub(1);
            } else {
                p.selected = (p.selected + 1).min(last);
            }
        } else if self.task_manager_open && self.task_editor.is_none() {
            let len = self.tasks.len();
            if up {
                self.task_manager_selected = self.task_manager_selected.saturating_sub(1);
            } else {
                self.task_manager_selected =
                    (self.task_manager_selected + 1).min(len.saturating_sub(1));
            }
        } else if self.service_editor.is_some() {
            if let Some(ed) = self.service_editor.as_mut() {
                if up {
                    ed.selected = ed.selected.saturating_sub(1);
                } else {
                    ed.selected = (ed.selected + 1).min(ed.fields.len().saturating_sub(1));
                }
            }
        } else if self.env_editor.is_some() {
            if let Some(ed) = self.env_editor.as_mut() {
                ed.move_selection(up);
            }
        } else if self.settings_editor.is_some() {
            if let Some(ed) = self.settings_editor.as_mut() {
                if up {
                    ed.selected = ed.selected.saturating_sub(1);
                } else {
                    ed.selected = (ed.selected + 1).min(ed.fields.len().saturating_sub(1));
                }
            }
        } else if self.task_editor.is_some() {
            if let Some(ed) = self.task_editor.as_mut() {
                if up {
                    ed.selected = ed.selected.saturating_sub(1);
                } else {
                    ed.selected = (ed.selected + 1).min(ed.fields.len().saturating_sub(1));
                }
            }
        }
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
        let idx = self.active_preview_index();
        let svc = &mut self.services[idx];
        if up {
            svc.preview.scroll_up_by(vp, 1);
        } else {
            svc.preview.scroll_down_by(vp, 1);
        }
    }

    fn scroll_selected(&mut self, delta: i32) {
        let vp = self.viewport();
        let idx = self.active_preview_index();
        let svc = &mut self.services[idx];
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
        if self.help_open {
            match key.code {
                KeyCode::Esc => {
                    self.help_open = false;
                    self.help_query.clear();
                    self.help_scroll = 0;
                    self.help_context = None;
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
        if code == KeyCode::Char('?') && !ctrl && !alt {
            let context = if self.graph_open {
                Some("graph")
            } else if self.details_open {
                Some("details")
            } else if self.messages_open {
                Some("messages")
            } else if self.overview.is_some() {
                Some("overview")
            } else if self.profile_picker.is_some() {
                Some("profile")
            } else if self.theme_picker.is_some() {
                Some("theme")
            } else if self.settings_editor.as_ref().is_some_and(|e| !e.editing) {
                Some("settings")
            } else if self.task_manager_open && self.task_editor.is_none() {
                Some("tasks")
            } else if self
                .keymap_editor
                .as_ref()
                .is_some_and(|e| !e.capturing && !e.filter_editing)
            {
                Some("keymap")
            } else if self.service_editor.as_ref().is_some_and(|e| !e.editing) {
                Some("editor")
            } else if self.env_editor.as_ref().is_some_and(|e| !e.editing) {
                Some("env")
            } else if matches!(self.mode, Mode::ConfirmKill | Mode::ConfirmBulk) {
                Some("confirm")
            } else {
                None
            };
            if let Some(ctx) = context {
                self.open_help(Some(ctx));
                return;
            }
        }
        if self.profile_picker.is_some() {
            let mut close = false;
            let mut apply: Option<usize> = None;
            if let Some(picker) = self.profile_picker.as_mut() {
                let last = picker.names.len();
                match code {
                    KeyCode::Esc | KeyCode::Char('q') if !ctrl && !alt => close = true,
                    KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt => {
                        picker.selected = picker.selected.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt => {
                        picker.selected = (picker.selected + 1).min(last);
                    }
                    KeyCode::Home if !ctrl && !alt => picker.selected = 0,
                    KeyCode::End if !ctrl && !alt => picker.selected = last,
                    KeyCode::Enter if !ctrl && !alt => apply = Some(picker.selected),
                    _ => {}
                }
            }
            if close {
                self.profile_picker = None;
            }
            if let Some(sel) = apply {
                self.apply_profile_picker(sel);
            }
            self.dirty = true;
            return;
        }
        if self.settings_editor.is_some() {
            self.handle_settings_key(key, ctrl, alt);
            return;
        }
        if self.task_manager_open {
            self.handle_task_manager_key(key, ctrl, alt, now);
            return;
        }
        if self.workspace_picker.is_some() {
            let mut close = false;
            let mut open: Option<PathBuf> = None;
            let mut remove: Option<PathBuf> = None;
            let close_by_key =
                self.bound("quit", code, ctrl, alt) || self.bound("workspace", code, ctrl, alt);
            {
                let picker = self.workspace_picker.as_mut().expect("picker checked");
                let visible = picker.visible_indices();
                let last = visible.len().saturating_sub(1);
                match code {
                    KeyCode::Esc if !ctrl && !alt => {
                        if picker.query.is_empty() {
                            close = true;
                        } else {
                            picker.query.clear();
                            picker.selected = 0;
                        }
                    }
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
                    KeyCode::Char('u') if ctrl && !alt => {
                        picker.query.clear();
                        picker.selected = 0;
                    }
                    KeyCode::Backspace if !ctrl && !alt => {
                        picker.query.pop();
                        picker.selected = 0;
                    }
                    KeyCode::Enter if !ctrl && !alt => {
                        if let Some(&idx) = visible.get(picker.selected) {
                            if let Some(entry) = picker.entries.get(idx) {
                                open = Some(entry.path.clone());
                            }
                        }
                    }
                    KeyCode::Delete if !ctrl && !alt => {
                        if let Some(&idx) = visible.get(picker.selected) {
                            if let Some(entry) = picker.entries.get(idx) {
                                remove = Some(entry.path.clone());
                            }
                        }
                    }
                    KeyCode::Char(c) if !ctrl && !alt => {
                        picker.query.push(c);
                        picker.selected = 0;
                    }
                    _ => {}
                }
            }
            if let Some(path) = remove {
                let _ = workspaces::unregister(&path);
                if let Some(picker) = self.workspace_picker.as_mut() {
                    picker.entries.retain(|e| e.path != path);
                    picker.selected = picker
                        .selected
                        .min(picker.visible_indices().len().saturating_sub(1));
                }
                self.set_msg(format!("removed workspace: {}", path.display()));
            }
            if close {
                self.workspace_picker = None;
            }
            if let Some(path) = open {
                self.workspace_picker = None;
                self.workspace_request = Some(path);
            }
            self.dirty = true;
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
            self.handle_overview_key(key, ctrl, alt, now);
            return;
        }
        if self.messages_open {
            self.handle_messages_key(key, ctrl, alt);
            return;
        }
        if self.graph_open {
            self.handle_graph_key(key, ctrl, alt);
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
        if self.log_filter_editing {
            match key.code {
                KeyCode::Esc => self.clear_log_filter(),
                KeyCode::Enter => {
                    if self.log_filter_query.trim().is_empty() {
                        self.clear_log_filter();
                    } else {
                        self.log_filter_editing = false;
                        self.set_msg(format!("output filter: {:?}", self.log_filter_query));
                    }
                }
                KeyCode::Backspace => {
                    self.log_filter_query.pop();
                }
                KeyCode::Char('u') if ctrl => {
                    self.log_filter_query.clear();
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    self.log_filter_query.push(c);
                }
                _ => {}
            }
            self.dirty = true;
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
            _ if self.bound("profile", code, ctrl, alt) => self.open_profile_picker(),
            _ if self.bound("settings", code, ctrl, alt) => self.open_settings_editor(),
            _ if self.bound("tasks", code, ctrl, alt) => self.open_task_manager(),
            _ if self.bound("wrap", code, ctrl, alt) => self.toggle_wrap(),
            _ if self.bound("log_filter", code, ctrl, alt) => self.open_log_filter(),
            _ if self.bound("pan_left", code, ctrl, alt) => self.pan_output(false),
            _ if self.bound("pan_right", code, ctrl, alt) => self.pan_output(true),
            _ if self.bound("split_next", code, ctrl, alt) => self.next_split_neighbor(),
            _ if self.bound("collapse", code, ctrl, alt) => self.toggle_selected_group(),
            _ if self.bound("split", code, ctrl, alt) => self.toggle_split(),
            _ if self.bound("overview", code, ctrl, alt) => self.open_overview(),
            _ if self.bound("graph", code, ctrl, alt) => self.open_graph(),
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
            _ if self.bound("back", code, ctrl, alt) && !self.log_filter_query.is_empty() => {
                self.clear_log_filter();
            }
            KeyCode::Char(' ') if !ctrl && !alt && self.selection_keyboard => {
                self.collapse_selection_to_head();
            }
            _ if self.bound("focus_next", code, ctrl, alt)
                || self.bound("focus_prev", code, ctrl, alt) =>
            {
                if self.split && self.services.len() > 1 && self.focus == Focus::Preview {
                    self.split_focus_right = !self.split_focus_right;
                } else {
                    self.split_focus_right = false;
                    self.focus = match self.focus {
                        Focus::Sidebar => Focus::Preview,
                        Focus::Preview => Focus::Sidebar,
                    };
                }
            }
            _ if self.bound("focus_rail", code, ctrl, alt) => {
                self.focus = Focus::Sidebar;
                self.split_focus_right = false;
            }
            _ if self.bound("focus_preview", code, ctrl, alt) => {
                self.focus = Focus::Preview;
                self.split_focus_right = false;
            }
            _ if self.bound("back", code, ctrl, alt) && self.focus == Focus::Preview => {
                if self.split_focus_right {
                    self.split_focus_right = false;
                } else {
                    self.focus = Focus::Sidebar;
                }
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
                self.open_help(None);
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
                if self.split && self.split_focus_right {
                    self.set_msg("right split pane is read-only · Tab focuses the left pane");
                } else if self.selected_service().ids.is_some() {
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
            _ if self.bound("start_deps", code, ctrl, alt) => {
                let idx = self.selected;
                self.start_selected_with_deps(idx);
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
            _ if self.bound("stop_dependents", code, ctrl, alt) => {
                let idx = self.selected;
                self.stop_selected_with_dependents(idx);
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
                if self.selection_keyboard && !self.split_focus_right {
                    self.move_selection_head_by(-(vp.max(1) as i32));
                } else {
                    let idx = self.active_preview_index();
                    self.services[idx].preview.scroll_up_by(vp, vp);
                }
            }
            _ if self.bound("page_down", code, ctrl, alt) => {
                let vp = self.viewport();
                if self.selection_keyboard && !self.split_focus_right {
                    self.move_selection_head_by(vp.max(1) as i32);
                } else {
                    let idx = self.active_preview_index();
                    self.services[idx].preview.scroll_down_by(vp, vp);
                }
            }
            _ if self.bound("top", code, ctrl, alt) => {
                if self.selection_keyboard && !self.split_focus_right {
                    self.set_selection_head_line(0);
                } else {
                    let vp = self.viewport();
                    let idx = self.active_preview_index();
                    self.services[idx].preview.scroll_to_top(vp);
                }
            }
            _ if self.bound("follow", code, ctrl, alt) => {
                if self.selection_keyboard && !self.split_focus_right {
                    let total = self.services[self.selected].preview.lines;
                    self.set_selection_head_line(total.saturating_sub(1));
                } else {
                    let idx = self.active_preview_index();
                    let svc = &mut self.services[idx];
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
            description: None,
            autostart: false,
            stop_timeout_secs: 15,
            env: Vec::new(),
            shell: None,
            groups: Vec::new(),
            depends_on: Vec::new(),
            port: None,
            url: None,
            restart: crate::config::RestartPolicy::No,
            restart_delay_ms: 1000,
            restart_max: 5,
            restart_reset_secs: 30,
            health_path: None,
            health_timeout_ms: crate::config::DEFAULT_HEALTH_TIMEOUT_MS,
            health_expect: None,
            wait_for_ready: false,
            ready_timeout_secs: 30,
        };
        Config {
            path: std::path::PathBuf::new(),
            session: "s".into(),
            socket: None,
            detach_key: "C-q".into(),
            stop_timeout_secs: 15,
            preview_lines: 500,
            log_dir: None,
            log_max_bytes: 0,
            log_max_files: 3,
            theme: Default::default(),
            theme_overrides: Default::default(),
            severity: Vec::new(),
            notify: false,
            profiles: Default::default(),
            default_profile: None,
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

    fn restart_app(policy: crate::config::RestartPolicy, max: u32) -> (App, Instant) {
        let mut cfg = test_cfg();
        cfg.session = format!(
            "s-restart-{}-{}",
            policy.label(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        cfg.socket = Some(format!("tux-restart-test-{}", cfg.session));
        cfg.services[0].restart = policy;
        cfg.services[0].restart_delay_ms = 1000;
        cfg.services[0].restart_max = max;
        let app = App::new(
            &cfg,
            vec![
                Some(("@0".into(), "%0".into())),
                Some(("@1".into(), "%1".into())),
            ],
            Backend::new(cfg.socket.clone()),
            mpsc::channel().0,
            None,
        );
        (app, Instant::now())
    }

    fn idle_obs(name: &str, wid: &str, pid: &str) -> PaneObs {
        PaneObs {
            command: "bash".into(),
            shell_in_foreground: Some(true),
            ..obs(name, wid, pid)
        }
    }

    fn write_crash_status(app: &App, service: &str, code: i32) {
        let path = backend::exit_status_path(&app.backend, &app.session, service);
        std::fs::write(path, format!("{code}\n")).unwrap();
    }

    #[test]
    fn restart_backoff_doubles_and_caps() {
        assert_eq!(restart_backoff_ms(0, 1), 0);
        assert_eq!(restart_backoff_ms(1000, 1), 1000);
        assert_eq!(restart_backoff_ms(1000, 2), 2000);
        assert_eq!(restart_backoff_ms(1000, 4), 8000);
        assert_eq!(restart_backoff_ms(1000, 20), 60_000);
        assert_eq!(restart_backoff_ms(60_000, 2), 60_000);
    }

    #[test]
    fn on_failure_schedules_restart_with_backoff_and_limit() {
        use crate::config::RestartPolicy;
        let (mut app, now) = restart_app(RestartPolicy::OnFailure, 2);
        write_crash_status(&app, "alpha", 7);
        app.apply(PollMsg::Panes(vec![idle_obs("alpha", "@0", "%0")]), now);
        assert_eq!(app.services[0].state, ServiceState::Crashed(7));
        assert_eq!(app.services[0].restart_attempts, 1);
        assert_eq!(
            app.services[0].restart_pending,
            Some(now + Duration::from_millis(1000))
        );
        assert!(app
            .status_msg
            .as_ref()
            .is_some_and(|(m, _)| m.contains("crashed (exit 7)")
                && m.contains("restart attempt 1/2 in 1000ms")));

        // Repeated observations of the same crash do not double-schedule.
        app.apply(PollMsg::Panes(vec![idle_obs("alpha", "@0", "%0")]), now);
        assert_eq!(app.services[0].restart_attempts, 1);

        // Reaching the limit clears any pending restart.
        app.services[0].restart_attempts = 2;
        app.services[0].restart_pending = None;
        app.services[0].state = ServiceState::Running("node".into());
        app.apply(PollMsg::Panes(vec![idle_obs("alpha", "@0", "%0")]), now);
        assert_eq!(app.services[0].state, ServiceState::Crashed(7));
        assert_eq!(app.services[0].restart_attempts, 2);
        assert!(app.services[0].restart_pending.is_none());
        assert!(app
            .status_msg
            .as_ref()
            .is_some_and(|(m, _)| m.contains("restart limit reached (2)")));
    }

    #[test]
    fn restart_policy_modes_and_manual_stop_suppression() {
        use crate::config::RestartPolicy;
        // no: crash never schedules.
        let (mut app, now) = restart_app(RestartPolicy::No, 3);
        write_crash_status(&app, "alpha", 9);
        app.apply(PollMsg::Panes(vec![idle_obs("alpha", "@0", "%0")]), now);
        assert!(app.services[0].restart_pending.is_none());
        assert_eq!(app.services[0].restart_attempts, 0);

        // always: clean exit schedules.
        let (mut app, now) = restart_app(RestartPolicy::Always, 3);
        app.apply(PollMsg::Panes(vec![obs("alpha", "@0", "%0")]), now);
        assert!(matches!(app.services[0].state, ServiceState::Running(_)));
        app.apply(PollMsg::Panes(vec![idle_obs("alpha", "@0", "%0")]), now);
        assert_eq!(app.services[0].state, ServiceState::Idle);
        assert_eq!(app.services[0].restart_attempts, 1);
        assert!(app.services[0].restart_pending.is_some());
        assert!(app
            .status_msg
            .as_ref()
            .is_some_and(|(m, _)| m.contains("exited cleanly")));

        // on-failure: clean exit does not schedule.
        let (mut app, now) = restart_app(RestartPolicy::OnFailure, 3);
        app.apply(PollMsg::Panes(vec![obs("alpha", "@0", "%0")]), now);
        app.apply(PollMsg::Panes(vec![idle_obs("alpha", "@0", "%0")]), now);
        assert!(app.services[0].restart_pending.is_none());

        // manual stop suppresses auto-restart.
        let (mut app, now) = restart_app(RestartPolicy::Always, 3);
        app.apply(PollMsg::Panes(vec![obs("alpha", "@0", "%0")]), now);
        app.services[0].op = Op::Stopping {
            since: now,
            restart: false,
        };
        write_crash_status(&app, "alpha", 7);
        app.apply(PollMsg::Panes(vec![idle_obs("alpha", "@0", "%0")]), now);
        assert!(app.services[0].restart_pending.is_none());
        assert_eq!(app.services[0].restart_attempts, 0);
    }

    #[test]
    fn tick_fires_due_restart_and_stable_running_resets_attempts() {
        use crate::config::RestartPolicy;
        let (mut app, now) = restart_app(RestartPolicy::OnFailure, 3);
        write_crash_status(&app, "alpha", 7);
        app.apply(PollMsg::Panes(vec![idle_obs("alpha", "@0", "%0")]), now);
        let due = app.services[0].restart_pending.expect("pending");
        app.tick(due - Duration::from_millis(1));
        assert!(app.services[0].restart_pending.is_some());
        app.tick(due);
        assert!(app.services[0].restart_pending.is_none());
        assert_eq!(app.services[0].restart_attempts, 1);

        app.services[0].state = ServiceState::Running("node".into());
        app.services[0].running_since = Some(now);
        app.services[0].restart_attempts = 3;
        app.tick(now + Duration::from_secs(29));
        assert_eq!(app.services[0].restart_attempts, 3);
        app.tick(now + RESTART_STABLE_AFTER);
        assert_eq!(app.services[0].restart_attempts, 0);

        app.services[0].cfg.restart_reset_secs = 5;
        app.services[0].running_since = Some(now);
        app.services[0].restart_attempts = 2;
        app.tick(now + Duration::from_secs(4));
        assert_eq!(app.services[0].restart_attempts, 2);
        app.tick(now + Duration::from_secs(5));
        assert_eq!(app.services[0].restart_attempts, 0);
    }

    #[test]
    fn config_change_resets_restart_state() {
        let dir = std::env::temp_dir().join(format!(
            "tux-restart-reload-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tux.json");
        std::fs::write(
            &path,
            "{\"session\": \"s\", \"services\": [{\"name\": \"alpha\", \"cmd\": \"sleep 30\", \"restart\": \"no\"}]}",
        )
        .unwrap();
        let cfg = crate::config::load(&path).unwrap();
        let mut app = App::new(
            &cfg,
            vec![Some(("@0".into(), "%0".into()))],
            Backend::recording(),
            mpsc::channel().0,
            None,
        );
        app.services[0].restart_attempts = 2;
        app.services[0].restart_pending = Some(Instant::now());
        std::fs::write(
            &path,
            "{\"session\": \"s\", \"services\": [{\"name\": \"alpha\", \"cmd\": \"sleep 30\", \"restart\": \"always\"}]}",
        )
        .unwrap();
        app.try_reload_config().unwrap();
        assert_eq!(
            app.services[0].cfg.restart,
            crate::config::RestartPolicy::Always
        );
        assert_eq!(app.services[0].restart_attempts, 0);
        assert!(app.services[0].restart_pending.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
    fn readiness_cfg() -> Config {
        let mut cfg = test_cfg();
        cfg.services[0].port = Some(18081);
        cfg.services[0].health_path = Some("/ready".into());
        cfg.services[1].depends_on = vec!["alpha".into()];
        cfg.services[1].wait_for_ready = true;
        cfg.services[1].ready_timeout_secs = 5;
        cfg
    }

    #[test]
    fn wait_for_ready_queues_until_dependency_health_then_launches() {
        let cfg = readiness_cfg();
        let backend = Backend::recording();
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(&cfg, vec![None, None], backend.clone(), tx, None);
        app.services[0].state = ServiceState::Idle;
        let mut targets = None;
        while let Ok(cmd) = rx.try_recv() {
            if let PollCmd::HealthConfig(t) = cmd {
                targets = Some(t);
            }
        }
        let targets = targets.expect("health config sent");
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].service, "alpha");
        assert_eq!(targets[0].port, 18081);
        assert_eq!(targets[0].path.as_deref(), Some("/ready"));

        assert!(app.start_service(1));
        assert_eq!(app.pending_starts.len(), 1);
        assert_eq!(app.pending_starts[0].service, "beta");
        assert_eq!(app.pending_starts[0].waiting_on, "alpha");
        assert!(app
            .status_msg
            .as_ref()
            .is_some_and(|(m, _)| m.contains("beta: waiting for alpha")));
        assert!(backend
            .recorded()
            .iter()
            .any(|r| r.contains("StartService")));

        let now = Instant::now();
        let (wid, pid) = app.services[0].ids.clone().expect("alpha ids");
        app.apply(PollMsg::Panes(vec![obs("alpha", &wid, &pid)]), now);
        assert_eq!(
            app.pending_starts.len(),
            1,
            "running without port ready waits"
        );
        app.apply(
            PollMsg::Health(std::collections::HashMap::from([(
                "alpha".to_string(),
                false,
            )])),
            now,
        );
        assert_eq!(app.pending_starts.len(), 1);

        let starts_before = backend
            .recorded()
            .iter()
            .filter(|r| r.contains("StartService"))
            .count();
        app.apply(
            PollMsg::Health(std::collections::HashMap::from([(
                "alpha".to_string(),
                true,
            )])),
            now,
        );
        assert!(app.pending_starts.is_empty());
        let starts_after = backend
            .recorded()
            .iter()
            .filter(|r| r.contains("StartService"))
            .count();
        assert_eq!(starts_after, starts_before + 1);
        assert!(app
            .status_msg
            .as_ref()
            .is_some_and(|(m, _)| m.contains("beta: start sent")));
    }

    #[test]
    fn wait_for_ready_times_out_and_clears_on_stop() {
        let cfg = readiness_cfg();
        let backend = Backend::recording();
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(&cfg, vec![None, None], backend, tx, None);
        app.services[0].state = ServiceState::Idle;
        assert!(app.start_service(1));
        let deadline = app.pending_starts[0].deadline;
        app.tick(deadline - Duration::from_millis(1));
        assert_eq!(app.pending_starts.len(), 1);
        app.pending_starts[0].deadline = Instant::now() - Duration::from_millis(1);
        app.tick(Instant::now());
        assert!(app.pending_starts.is_empty());
        assert!(app
            .status_msg
            .as_ref()
            .is_some_and(|(m, _)| m.contains("beta: readiness timeout waiting for alpha")));

        assert!(app.start_service(1));
        assert_eq!(app.pending_starts.len(), 1);
        app.send_ctrl_c(1);
        assert!(app.pending_starts.is_empty());
    }

    #[test]
    fn wait_for_ready_fails_when_dependency_fails_unless_restarting() {
        let cfg = readiness_cfg();
        let backend = Backend::recording();
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(&cfg, vec![None, None], backend, tx, None);
        let now = Instant::now();
        app.services[0].state = ServiceState::Idle;
        assert!(app.start_service(1));
        assert_eq!(app.pending_starts.len(), 1);

        app.services[0].state = ServiceState::Crashed(2);
        app.services[0].restart_pending = Some(now + Duration::from_secs(5));
        app.tick(now + Duration::from_secs(1));
        assert_eq!(
            app.pending_starts.len(),
            1,
            "waits while dependency restarts"
        );

        app.services[0].restart_pending = None;
        app.tick(now + Duration::from_secs(2));
        assert!(app.pending_starts.is_empty());
        assert!(app
            .status_msg
            .as_ref()
            .is_some_and(|(m, _)| m.contains("beta: dependency alpha failed (crashed, exit 2)")));

        app.services[0].state = ServiceState::Missing;
        assert!(app.start_service(1));
        app.tick(now + Duration::from_secs(3));
        assert!(app.pending_starts.is_empty());
        assert!(app
            .status_msg
            .as_ref()
            .is_some_and(|(m, _)| m.contains("beta: dependency alpha failed (missing)")));
    }

    #[test]
    fn wait_for_ready_without_dep_port_launches_when_dependency_runs() {
        let mut cfg = readiness_cfg();
        cfg.services[0].port = None;
        cfg.services[0].health_path = None;
        let backend = Backend::recording();
        let (tx, _rx) = mpsc::channel();
        let mut app = App::new(&cfg, vec![None, None], backend.clone(), tx, None);
        app.services[0].state = ServiceState::Idle;
        assert!(app.start_service(1));
        assert_eq!(app.pending_starts.len(), 1);
        let before = backend
            .recorded()
            .iter()
            .filter(|r| r.contains("StartService"))
            .count();
        let (wid, pid) = app.services[0].ids.clone().expect("alpha ids");
        app.apply(
            PollMsg::Panes(vec![obs("alpha", &wid, &pid)]),
            Instant::now(),
        );
        assert!(app.pending_starts.is_empty());
        let after = backend
            .recorded()
            .iter()
            .filter(|r| r.contains("StartService"))
            .count();
        assert_eq!(after, before + 1);
    }
}
