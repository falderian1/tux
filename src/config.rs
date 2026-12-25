use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    session: String,
    #[serde(default)]
    socket: Option<String>,
    #[serde(default)]
    detach_key: Option<String>,
    #[serde(default)]
    stop_timeout_secs: Option<u64>,
    #[serde(default)]
    preview_lines: Option<usize>,
    #[serde(default)]
    log_dir: Option<String>,
    #[serde(default)]
    theme: Option<String>,
    #[serde(default)]
    theme_file: Option<String>,
    #[serde(default)]
    severity: Option<Vec<RawSeverityRule>>,
    #[serde(default)]
    notify: Option<bool>,
    #[serde(default)]
    profiles: Option<BTreeMap<String, Vec<String>>>,
    #[serde(default)]
    keymap: Option<BTreeMap<String, String>>,
    #[serde(default)]
    tasks: Option<Vec<RawTask>>,
    services: Vec<RawService>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTask {
    name: String,
    cmd: String,
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeverityRule {
    level: String,
    pattern: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeverityLevel {
    Error,
    Warn,
    Info,
}

#[derive(Debug, Clone)]
pub struct SeverityRule {
    pub level: SeverityLevel,
    pub pattern: String,
    pub regex: regex::Regex,
}

pub const ANSI_SLOTS: &[&str] = &[
    "reset",
    "black",
    "red",
    "green",
    "yellow",
    "blue",
    "magenta",
    "cyan",
    "gray",
    "darkgray",
    "lightred",
    "lightgreen",
    "lightyellow",
    "lightblue",
    "lightmagenta",
    "lightcyan",
    "white",
];

/// Named ANSI slot overrides loaded from `theme_file`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThemeOverrides {
    pub map: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawService {
    name: String,
    #[serde(default)]
    cwd: Option<String>,
    cmd: String,
    #[serde(default)]
    autostart: Option<bool>,
    #[serde(default)]
    stop_timeout_secs: Option<u64>,
    #[serde(default)]
    env_file: Option<String>,
    #[serde(default)]
    env: Option<BTreeMap<String, String>>,
    #[serde(default)]
    shell: Option<String>,
    #[serde(default)]
    groups: Option<Vec<String>>,
    #[serde(default)]
    depends_on: Option<Vec<String>>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ServiceCfg {
    pub name: String,
    pub cwd: PathBuf,
    pub cmd: String,
    pub autostart: bool,
    pub stop_timeout_secs: u64,
    pub env: Vec<(String, String)>,
    pub shell: Option<String>,
    pub groups: Vec<String>,
    pub depends_on: Vec<String>,
    pub port: Option<u16>,
    pub url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TaskCfg {
    pub name: String,
    pub cmd: String,
    pub cwd: PathBuf,
}

pub const KEYMAP_ACTIONS: &[&str] = &[
    "quit",
    "start",
    "stop",
    "restart",
    "kill",
    "reload",
    "workspace",
    "help",
    "search",
    "copy",
    "select",
    "open",
    "details",
    "messages",
    "zoom",
    "theme",
    "search_all",
    "keymap_editor",
    "collapse",
    "edit_service",
    "edit_config",
    "palette",
    "next_match",
    "prev_match",
    "split",
    "overview",
    "move_up",
    "move_down",
    "next_severity",
    "prev_severity",
    "focus_next",
    "focus_prev",
    "focus_rail",
    "focus_preview",
    "down",
    "up",
    "down_arrow",
    "up_arrow",
    "interactive",
    "back",
    "select_index",
    "scroll_line_down",
    "scroll_line_up",
    "scroll_half_down",
    "scroll_half_up",
    "scroll_page_down",
    "scroll_page_up",
    "page_down",
    "page_up",
    "top",
    "follow",
    "editor_edit",
    "editor_cancel",
    "editor_env",
    "editor_raw",
    "editor_new",
    "editor_save",
    "env_edit",
    "env_cancel",
    "env_add",
    "env_delete",
    "env_source",
    "env_save",
    "env_raw",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyScope {
    Global,
    Editor,
    Env,
}

pub const KEYMAP_SPECS: &[(&str, &str, KeyScope)] = &[
    ("quit", "q", KeyScope::Global),
    ("start", "s", KeyScope::Global),
    ("stop", "x", KeyScope::Global),
    ("restart", "r", KeyScope::Global),
    ("kill", "X", KeyScope::Global),
    ("reload", "R", KeyScope::Global),
    ("workspace", "W", KeyScope::Global),
    ("help", "?", KeyScope::Global),
    ("search", "/", KeyScope::Global),
    ("copy", "y", KeyScope::Global),
    ("select", "v", KeyScope::Global),
    ("open", "o", KeyScope::Global),
    ("details", "i", KeyScope::Global),
    ("messages", "m", KeyScope::Global),
    ("zoom", "z", KeyScope::Global),
    ("theme", "t", KeyScope::Global),
    ("search_all", "S", KeyScope::Global),
    ("keymap_editor", "K", KeyScope::Global),
    ("collapse", "c", KeyScope::Global),
    ("edit_service", "e", KeyScope::Global),
    ("edit_config", "E", KeyScope::Global),
    ("palette", "C-p", KeyScope::Global),
    ("next_match", "n", KeyScope::Global),
    ("prev_match", "N", KeyScope::Global),
    ("split", "\\", KeyScope::Global),
    ("overview", "g", KeyScope::Global),
    ("move_up", "[", KeyScope::Global),
    ("move_down", "]", KeyScope::Global),
    ("next_severity", ">", KeyScope::Global),
    ("prev_severity", "<", KeyScope::Global),
    ("focus_next", "Tab", KeyScope::Global),
    ("focus_prev", "S-Tab", KeyScope::Global),
    ("focus_rail", "h", KeyScope::Global),
    ("focus_preview", "l", KeyScope::Global),
    ("down", "j", KeyScope::Global),
    ("up", "k", KeyScope::Global),
    ("down_arrow", "Down", KeyScope::Global),
    ("up_arrow", "Up", KeyScope::Global),
    ("interactive", "Enter", KeyScope::Global),
    ("back", "Esc", KeyScope::Global),
    ("select_index", "1-9", KeyScope::Global),
    ("scroll_line_down", "C-e", KeyScope::Global),
    ("scroll_line_up", "C-y", KeyScope::Global),
    ("scroll_half_down", "C-d", KeyScope::Global),
    ("scroll_half_up", "C-u", KeyScope::Global),
    ("scroll_page_down", "C-f", KeyScope::Global),
    ("scroll_page_up", "C-b", KeyScope::Global),
    ("page_down", "PgDn", KeyScope::Global),
    ("page_up", "PgUp", KeyScope::Global),
    ("top", "Home", KeyScope::Global),
    ("follow", "End", KeyScope::Global),
    ("editor_edit", "Enter", KeyScope::Editor),
    ("editor_cancel", "Esc", KeyScope::Editor),
    ("editor_env", "C-e", KeyScope::Editor),
    ("editor_raw", "C-o", KeyScope::Editor),
    ("editor_new", "C-n", KeyScope::Editor),
    ("editor_save", "C-s", KeyScope::Editor),
    ("env_edit", "Enter", KeyScope::Env),
    ("env_cancel", "Esc", KeyScope::Env),
    ("env_add", "a", KeyScope::Env),
    ("env_delete", "d", KeyScope::Env),
    ("env_source", "Tab", KeyScope::Env),
    ("env_save", "C-s", KeyScope::Env),
    ("env_raw", "C-o", KeyScope::Env),
];

pub fn validate_key(action: &str, ch: char) -> std::result::Result<(), String> {
    if ch.is_control() || ch.is_whitespace() {
        return Err(format!(
            "keymap {action:?}: key must be a printable non-space character"
        ));
    }
    Ok(())
}

pub fn parse_key_token(action: &str, raw: &str) -> std::result::Result<KeyBinding, String> {
    let s = raw;
    if action == "select_index" {
        let Some((a, b)) = s.split_once('-') else {
            return Err(format!(
                "keymap {action:?}: expected a nine-key range like \"1-9\", got {s:?}"
            ));
        };
        let mut ac = a.chars();
        let mut bc = b.chars();
        let (Some(a), None, Some(b), None) = (ac.next(), ac.next(), bc.next(), bc.next()) else {
            return Err(format!(
                "keymap {action:?}: expected a nine-key range like \"1-9\", got {s:?}"
            ));
        };
        if !a.is_ascii_graphic() || !b.is_ascii_graphic() || (b as u32) != (a as u32) + 8 {
            return Err(format!(
                "keymap {action:?}: range must be nine consecutive printable ASCII keys, got {s:?}"
            ));
        }
        return Ok(KeyBinding::Range(a, b));
    }
    if let Some(rest) = s
        .strip_prefix("C-")
        .or_else(|| s.strip_prefix("c-"))
        .or_else(|| s.strip_prefix("ctrl+"))
        .or_else(|| s.strip_prefix("Ctrl+"))
    {
        let mut chars = rest.chars();
        let (Some(ch), None) = (chars.next(), chars.next()) else {
            return Err(format!(
                "keymap {action:?}: Ctrl binding must be C-<letter>, got {s:?}"
            ));
        };
        if !ch.is_ascii_alphabetic() {
            return Err(format!(
                "keymap {action:?}: Ctrl binding must be C-<letter>, got {s:?}"
            ));
        }
        return Ok(KeyBinding::Ctrl(ch.to_ascii_lowercase()));
    }
    if let Some(rest) = s.strip_prefix("M-").or_else(|| s.strip_prefix("m-")) {
        let mut chars = rest.chars();
        let (Some(ch), None) = (chars.next(), chars.next()) else {
            return Err(format!(
                "keymap {action:?}: Alt binding must be M-<char>, got {s:?}"
            ));
        };
        validate_key(action, ch)?;
        return Ok(KeyBinding::Alt(ch));
    }
    if let Some(named) = named_key(s) {
        return Ok(KeyBinding::Named(named.to_string()));
    }
    let mut chars = s.chars();
    let (Some(ch), None) = (chars.next(), chars.next()) else {
        return Err(format!(
            "keymap {action:?}: expected a single key, a named key, C-x/M-x or range, got {s:?}"
        ));
    };
    validate_key(action, ch)?;
    Ok(KeyBinding::Char(ch))
}

fn named_key(s: &str) -> Option<&'static str> {
    Some(match s.to_ascii_lowercase().as_str() {
        "enter" | "return" => "Enter",
        "esc" | "escape" => "Esc",
        "tab" => "Tab",
        "s-tab" | "backtab" | "btab" => "S-Tab",
        "up" => "Up",
        "down" => "Down",
        "left" => "Left",
        "right" => "Right",
        "home" => "Home",
        "end" => "End",
        "pgup" | "pageup" | "page_up" => "PgUp",
        "pgdn" | "pagedown" | "page_down" => "PgDn",
        "bspace" | "backspace" => "Backspace",
        "del" | "delete" => "Delete",
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyBinding {
    Char(char),
    Named(String),
    Ctrl(char),
    Alt(char),
    Range(char, char),
}

impl KeyBinding {
    pub fn display(&self) -> String {
        match self {
            KeyBinding::Char(c) => c.to_string(),
            KeyBinding::Named(n) => match n.as_str() {
                "Up" => "↑".into(),
                "Down" => "↓".into(),
                "Left" => "←".into(),
                "Right" => "→".into(),
                other => other.to_string(),
            },
            KeyBinding::Ctrl(c) => format!("ctrl+{c}"),
            KeyBinding::Alt(c) => format!("alt+{c}"),
            KeyBinding::Range(a, b) => format!("{a}-{b}"),
        }
    }

    pub fn token(&self) -> String {
        match self {
            KeyBinding::Char(c) => c.to_string(),
            KeyBinding::Named(n) => n.clone(),
            KeyBinding::Ctrl(c) => format!("C-{c}"),
            KeyBinding::Alt(c) => format!("M-{c}"),
            KeyBinding::Range(a, b) => format!("{a}-{b}"),
        }
    }

    fn tokens(&self) -> Vec<String> {
        match self {
            KeyBinding::Char(c) => vec![format!("char:{c}")],
            KeyBinding::Named(n) => vec![format!("named:{n}")],
            KeyBinding::Ctrl(c) => vec![format!("ctrl:{c}")],
            KeyBinding::Alt(c) => vec![format!("alt:{c}")],
            KeyBinding::Range(a, b) => {
                let mut out = Vec::new();
                let mut ch = *a as u32;
                while ch <= *b as u32 {
                    if let Some(c) = char::from_u32(ch) {
                        out.push(format!("char:{c}"));
                    }
                    ch += 1;
                }
                out
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct Keymap {
    bindings: BTreeMap<String, KeyBinding>,
}

impl Default for Keymap {
    fn default() -> Self {
        let mut bindings = BTreeMap::new();
        for &(action, token, _) in KEYMAP_SPECS {
            let binding = parse_key_token(action, token).expect("valid default keybinding");
            bindings.insert(action.to_string(), binding);
        }
        Self { bindings }
    }
}

pub fn key_scope(action: &str) -> KeyScope {
    KEYMAP_SPECS
        .iter()
        .find(|(name, _, _)| *name == action)
        .map(|(_, _, scope)| *scope)
        .unwrap_or(KeyScope::Global)
}

impl Keymap {
    pub fn from_overrides(
        overrides: &BTreeMap<String, String>,
    ) -> std::result::Result<Self, String> {
        let mut keymap = Self::default();
        for (action, token) in overrides {
            keymap.set_token_checked(action, token)?;
        }
        Ok(keymap)
    }

    fn validate_conflicts(&self) -> std::result::Result<(), String> {
        for scope in [KeyScope::Global, KeyScope::Editor, KeyScope::Env] {
            let mut seen: BTreeMap<String, &str> = BTreeMap::new();
            for action in KEYMAP_ACTIONS {
                if key_scope(action) != scope {
                    continue;
                }
                let Some(binding) = self.bindings.get(*action) else {
                    continue;
                };
                for token in binding.tokens() {
                    if let Some(prev) = seen.insert(token.clone(), action) {
                        return Err(format!(
                            "keymap conflict: key {} bound to {prev:?} and {action:?}",
                            binding.display()
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn key(&self, action: &str) -> char {
        match self.bindings.get(action) {
            Some(KeyBinding::Char(c)) => *c,
            Some(KeyBinding::Range(a, _)) => *a,
            Some(KeyBinding::Ctrl(c)) | Some(KeyBinding::Alt(c)) => *c,
            _ => '?',
        }
    }

    pub fn binding(&self, action: &str) -> Option<&KeyBinding> {
        self.bindings.get(action)
    }

    pub fn label(&self, action: &str) -> String {
        self.bindings
            .get(action)
            .map(KeyBinding::display)
            .unwrap_or_else(|| "?".to_string())
    }

    pub fn token(&self, action: &str) -> String {
        self.bindings
            .get(action)
            .map(KeyBinding::token)
            .unwrap_or_else(|| "?".to_string())
    }

    pub fn index_for(&self, ch: char) -> Option<usize> {
        match self.bindings.get("select_index") {
            Some(KeyBinding::Range(a, b)) if ch >= *a && ch <= *b => {
                Some((ch as u32 - *a as u32) as usize)
            }
            _ => None,
        }
    }

    pub fn quit(&self) -> char {
        self.key("quit")
    }
    pub fn start(&self) -> char {
        self.key("start")
    }
    pub fn stop(&self) -> char {
        self.key("stop")
    }
    pub fn restart(&self) -> char {
        self.key("restart")
    }
    pub fn kill(&self) -> char {
        self.key("kill")
    }
    pub fn reload(&self) -> char {
        self.key("reload")
    }
    pub fn workspace(&self) -> char {
        self.key("workspace")
    }
    pub fn help(&self) -> char {
        self.key("help")
    }
    pub fn search(&self) -> char {
        self.key("search")
    }
    pub fn copy(&self) -> char {
        self.key("copy")
    }
    pub fn select(&self) -> char {
        self.key("select")
    }
    pub fn open(&self) -> char {
        self.key("open")
    }
    pub fn details(&self) -> char {
        self.key("details")
    }
    pub fn messages(&self) -> char {
        self.key("messages")
    }
    pub fn zoom(&self) -> char {
        self.key("zoom")
    }
    pub fn theme(&self) -> char {
        self.key("theme")
    }
    pub fn search_all(&self) -> char {
        self.key("search_all")
    }
    pub fn keymap_editor(&self) -> char {
        self.key("keymap_editor")
    }
    pub fn collapse(&self) -> char {
        self.key("collapse")
    }
    pub fn edit_service(&self) -> char {
        self.key("edit_service")
    }
    pub fn edit_config(&self) -> char {
        self.key("edit_config")
    }
    pub fn palette(&self) -> char {
        self.key("palette")
    }
    pub fn next_match(&self) -> char {
        self.key("next_match")
    }
    pub fn prev_match(&self) -> char {
        self.key("prev_match")
    }
    pub fn split(&self) -> char {
        self.key("split")
    }
    pub fn overview(&self) -> char {
        self.key("overview")
    }
    pub fn move_up(&self) -> char {
        self.key("move_up")
    }
    pub fn move_down(&self) -> char {
        self.key("move_down")
    }
    pub fn next_severity(&self) -> char {
        self.key("next_severity")
    }
    pub fn prev_severity(&self) -> char {
        self.key("prev_severity")
    }

    pub fn set_token_checked(
        &mut self,
        action: &str,
        token: &str,
    ) -> std::result::Result<(), String> {
        if !KEYMAP_ACTIONS.contains(&action) {
            return Err(format!("unknown keymap action {action:?}"));
        }
        let binding = parse_key_token(action, token)?;
        let mut candidate = self.clone();
        candidate.bindings.insert(action.to_string(), binding);
        candidate.validate_conflicts()?;
        self.bindings
            .insert(action.to_string(), candidate.bindings[action].clone());
        Ok(())
    }

    pub fn set_checked(&mut self, action: &str, ch: char) -> std::result::Result<(), String> {
        self.set_token_checked(action, &ch.to_string())
    }

    pub fn bindings(&self) -> &BTreeMap<String, KeyBinding> {
        &self.bindings
    }

    /// Check per-scope token uniqueness for every bound action.
    pub fn validate(&self) -> std::result::Result<(), String> {
        self.validate_conflicts()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Theme {
    #[default]
    Auto,
    Dark,
    Light,
    Mono,
    Ocean,
    Forest,
    Sunset,
    Rose,
    Nord,
    Dracula,
    Gruvbox,
    Solarized,
    Monokai,
    Catppuccin,
}

impl Theme {
    pub const ALL: [Theme; 14] = [
        Self::Auto,
        Self::Dark,
        Self::Light,
        Self::Mono,
        Self::Ocean,
        Self::Forest,
        Self::Sunset,
        Self::Rose,
        Self::Nord,
        Self::Dracula,
        Self::Gruvbox,
        Self::Solarized,
        Self::Monokai,
        Self::Catppuccin,
    ];

    pub fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|t| *t == self)
            .unwrap_or_default()
    }

    pub fn from_index(idx: usize) -> Self {
        Self::ALL[idx % Self::ALL.len()]
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            "mono" => Some(Self::Mono),
            "ocean" => Some(Self::Ocean),
            "forest" => Some(Self::Forest),
            "sunset" => Some(Self::Sunset),
            "rose" => Some(Self::Rose),
            "nord" => Some(Self::Nord),
            "dracula" => Some(Self::Dracula),
            "gruvbox" => Some(Self::Gruvbox),
            "solarized" => Some(Self::Solarized),
            "monokai" => Some(Self::Monokai),
            "catppuccin" => Some(Self::Catppuccin),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Dark => "dark",
            Self::Light => "light",
            Self::Mono => "mono",
            Self::Ocean => "ocean",
            Self::Forest => "forest",
            Self::Sunset => "sunset",
            Self::Rose => "rose",
            Self::Nord => "nord",
            Self::Dracula => "dracula",
            Self::Gruvbox => "gruvbox",
            Self::Solarized => "solarized",
            Self::Monokai => "monokai",
            Self::Catppuccin => "catppuccin",
        }
    }

    pub fn next(self) -> Self {
        Self::from_index(self.index() + 1)
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub path: PathBuf,
    pub session: String,
    pub socket: Option<String>,
    pub detach_key: String,
    pub stop_timeout_secs: u64,
    pub preview_lines: usize,
    pub log_dir: Option<PathBuf>,
    pub theme: Theme,
    pub theme_overrides: ThemeOverrides,
    pub severity: Vec<SeverityRule>,
    pub notify: bool,
    pub profiles: BTreeMap<String, Vec<String>>,
    pub keymap: Keymap,
    pub active_profile: Option<String>,
    pub services: Vec<ServiceCfg>,
    pub tasks: Vec<TaskCfg>,
}

impl Config {
    pub fn apply_profile(&mut self, name: &str) -> Result<()> {
        let Some(targets) = self.profiles.get(name).cloned() else {
            bail!("unknown profile {name:?}");
        };
        let mut selected: HashSet<String> = self
            .services
            .iter()
            .filter(|s| targets.contains(&s.name) || s.groups.iter().any(|g| targets.contains(g)))
            .map(|s| s.name.clone())
            .collect();
        if selected.is_empty() {
            bail!("profile {name:?} selects no services");
        }
        let mut changed = true;
        while changed {
            changed = false;
            for svc in &self.services {
                if selected.contains(&svc.name) {
                    for dep in &svc.depends_on {
                        if selected.insert(dep.clone()) {
                            changed = true;
                        }
                    }
                }
            }
        }
        self.services.retain(|s| selected.contains(&s.name));
        self.active_profile = Some(name.to_string());
        Ok(())
    }
}

pub fn discover(start: &Path) -> Result<PathBuf> {
    let mut dir = start.to_path_buf();
    loop {
        let cand = dir.join("tux.json");
        if cand.is_file() {
            return Ok(cand);
        }
        if !dir.pop() {
            bail!("no tux.json found in {} or any parent", start.display());
        }
    }
}

pub fn load(path: &Path) -> Result<Config> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read config {}", path.display()))?;
    let raw: RawConfig = serde_json::from_str(&text)
        .map_err(|e| anyhow::anyhow!("{}:{}:{}: {}", path.display(), e.line(), e.column(), e))?;
    validate(raw, path)
}

pub(crate) fn parse_env_line(raw_line: &str, line_no: usize) -> Result<Option<(String, String)>> {
    let mut line = raw_line.trim();
    if line.is_empty() || line.starts_with('#') {
        return Ok(None);
    }
    line = strip_export_prefix(line);
    let Some(eq) = line.find('=') else {
        bail!("line {}: expected KEY=VALUE", line_no);
    };
    let key = line[..eq].trim();
    if !valid_env_key(key) {
        bail!("line {}: invalid variable name {:?}", line_no, key);
    }
    let value = parse_env_value(line[eq + 1..].trim(), line_no)?;
    Ok(Some((key.to_string(), value)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnvBlock {
    pub key: String,
    pub value: String,
    pub start: usize,
    pub end: usize,
}

fn quote_is_unclosed(raw: &str, quote: char) -> bool {
    let mut chars = raw.chars();
    if chars.next() != Some(quote) {
        return false;
    }
    let mut escaped = false;
    for c in chars {
        if quote == '"' && escaped {
            escaped = false;
            continue;
        }
        if quote == '"' && c == '\\' {
            escaped = true;
            continue;
        }
        if c == quote {
            return false;
        }
    }
    true
}

fn strip_export_prefix(line: &str) -> &str {
    match line.strip_prefix("export") {
        Some(rest) if rest.chars().next().is_some_and(|c| c.is_whitespace()) => rest.trim_start(),
        _ => line,
    }
}

fn valid_env_key(key: &str) -> bool {
    key.chars()
        .next()
        .map(|c| c.is_ascii_alphabetic() || c == '_')
        .unwrap_or(false)
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub(crate) fn parse_env_blocks(text: &str) -> Result<Vec<EnvBlock>> {
    let lines: Vec<&str> = text.lines().collect();
    let mut blocks = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let mut line = lines[i].trim();
        if line.is_empty() || line.starts_with('#') {
            i += 1;
            continue;
        }
        line = strip_export_prefix(line);
        let Some(eq) = line.find('=') else {
            bail!("line {}: expected KEY=VALUE", i + 1);
        };
        let key = line[..eq].trim();
        if !valid_env_key(key) {
            bail!("line {}: invalid variable name {:?}", i + 1, key);
        }
        let start = i;
        let mut combined = line[eq + 1..].trim_start().to_string();
        if let Some(quote) = combined.chars().next().filter(|c| *c == '\'' || *c == '"') {
            while quote_is_unclosed(&combined, quote) && i + 1 < lines.len() {
                i += 1;
                combined.push('\n');
                combined.push_str(lines[i]);
            }
        }
        let value = parse_env_value(combined.trim(), start + 1)?;
        blocks.push(EnvBlock {
            key: key.to_string(),
            value,
            start,
            end: i,
        });
        i += 1;
    }
    Ok(blocks)
}

pub(crate) fn parse_env_file(path: &Path) -> Result<Vec<(String, String)>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut vars: Vec<(String, String)> = Vec::new();
    for block in parse_env_blocks(&text)? {
        if let Some(slot) = vars.iter_mut().find(|(k, _)| k == &block.key) {
            slot.1 = block.value;
        } else {
            vars.push((block.key, block.value));
        }
    }
    Ok(vars)
}

fn parse_env_value(raw: &str, line_no: usize) -> Result<String> {
    let raw = raw.trim();
    if raw.starts_with('"') || raw.starts_with('\'') {
        let quote = raw.chars().next().unwrap();
        let mut chars = raw.char_indices();
        chars.next();
        let mut escaped = false;
        let mut close = None;
        for (idx, c) in chars {
            if quote == '"' && escaped {
                escaped = false;
                continue;
            }
            if quote == '"' && c == '\\' {
                escaped = true;
                continue;
            }
            if c == quote {
                close = Some(idx);
                break;
            }
        }
        let Some(close) = close else {
            let kind = if quote == '"' { "double" } else { "single" };
            bail!("line {}: unterminated {} quote", line_no, kind);
        };
        let rest = raw[close + 1..].trim();
        if !rest.is_empty() && !rest.starts_with('#') {
            bail!("line {}: unexpected text after closing quote", line_no);
        }
        let inner = &raw[1..close];
        if quote == '\'' {
            return Ok(inner.to_string());
        }
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        Ok(out)
    } else {
        let mut value = raw.to_string();
        let mut prev_ws = false;
        for (i, c) in raw.char_indices() {
            if c == '#' && prev_ws {
                value = raw[..i].trim_end().to_string();
                break;
            }
            prev_ws = c.is_whitespace();
        }
        Ok(value)
    }
}

fn validate(raw: RawConfig, path: &Path) -> Result<Config> {
    let ctx = |msg: String| anyhow::anyhow!("{}: {}", path.display(), msg);

    if raw.session.is_empty()
        || raw.session.len() > 64
        || !raw
            .session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(ctx(format!(
            "session must be 1-64 chars of [A-Za-z0-9_-], got {:?}",
            raw.session
        )));
    }

    let detach_key = raw.detach_key.unwrap_or_else(|| "C-q".to_string());
    if !is_valid_tmux_key(&detach_key) {
        return Err(ctx(format!(
            "detach_key {:?} is not a valid tmux key name",
            detach_key
        )));
    }

    let theme = match raw.theme.as_deref() {
        None => Theme::Auto,
        Some(value) => Theme::parse(value).ok_or_else(|| {
            let allowed = Theme::ALL
                .iter()
                .map(|t| t.label())
                .collect::<Vec<_>>()
                .join(", ");
            ctx(format!("theme must be one of {}, got {:?}", allowed, value))
        })?,
    };
    let notify = raw.notify.unwrap_or(false);
    let keymap = match &raw.keymap {
        Some(map) => Keymap::from_overrides(map).map_err(&ctx)?,
        None => Keymap::default(),
    };
    let profiles = raw.profiles.clone().unwrap_or_default();

    let stop_timeout_secs = raw.stop_timeout_secs.unwrap_or(15);
    let preview_lines = raw.preview_lines.unwrap_or(500);

    if raw.services.is_empty() {
        return Err(ctx("services must not be empty".into()));
    }

    let base_dir = path.parent().unwrap_or(Path::new("."));
    let theme_overrides = match &raw.theme_file {
        None => ThemeOverrides::default(),
        Some(raw_path) => {
            if raw_path.is_empty() || raw_path.chars().any(|c| c.is_control()) {
                return Err(ctx(
                    "theme_file must not be empty or contain control characters".into(),
                ));
            }
            let p = if Path::new(raw_path).is_absolute() {
                PathBuf::from(raw_path)
            } else {
                base_dir.join(raw_path)
            };
            let text = std::fs::read_to_string(&p)
                .map_err(|e| ctx(format!("theme_file {}: {}", p.display(), e)))?;
            let map: BTreeMap<String, String> = serde_json::from_str(&text)
                .map_err(|e| ctx(format!("theme_file {}: {}", p.display(), e)))?;
            for (from, to) in &map {
                if !ANSI_SLOTS.contains(&from.as_str()) {
                    return Err(ctx(format!(
                        "theme_file {}: unknown ANSI slot {:?} (allowed: {})",
                        p.display(),
                        from,
                        ANSI_SLOTS.join(", ")
                    )));
                }
                if !ANSI_SLOTS.contains(&to.as_str()) {
                    return Err(ctx(format!(
                        "theme_file {}: value {to:?} for {from:?} is not a named ANSI slot",
                        p.display()
                    )));
                }
            }
            ThemeOverrides { map }
        }
    };
    let mut severity = Vec::new();
    for raw_rule in raw.severity.unwrap_or_default() {
        let level = match raw_rule.level.to_ascii_lowercase().as_str() {
            "error" => SeverityLevel::Error,
            "warn" | "warning" => SeverityLevel::Warn,
            "info" => SeverityLevel::Info,
            other => {
                return Err(ctx(format!(
                    "severity level must be error, warn, or info, got {other:?}"
                )));
            }
        };
        if raw_rule.pattern.is_empty() {
            return Err(ctx("severity pattern must not be empty".into()));
        }
        let regex = regex::RegexBuilder::new(&raw_rule.pattern)
            .case_insensitive(true)
            .build()
            .map_err(|e| {
                ctx(format!(
                    "invalid severity pattern {:?}: {e}",
                    raw_rule.pattern
                ))
            })?;
        severity.push(SeverityRule {
            level,
            pattern: raw_rule.pattern,
            regex,
        });
    }
    let mut seen = HashSet::new();
    let mut services = Vec::with_capacity(raw.services.len());

    for svc in raw.services {
        if svc.name.is_empty()
            || svc.name.len() > 32
            || !svc
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        {
            return Err(ctx(format!(
                "service name must be 1-32 chars of [A-Za-z0-9._-], got {:?}",
                svc.name
            )));
        }
        if !seen.insert(svc.name.clone()) {
            return Err(ctx(format!("duplicate service name {:?}", svc.name)));
        }
        if svc.cmd.is_empty() {
            return Err(ctx(format!(
                "service {:?}: cmd must not be empty",
                svc.name
            )));
        }
        if svc.cmd.contains('\n') || svc.cmd.contains('\r') {
            return Err(ctx(format!(
                "service {:?}: cmd must be single-line",
                svc.name
            )));
        }
        let cwd_raw = svc.cwd.unwrap_or_else(|| ".".to_string());
        if cwd_raw.contains('\'') || cwd_raw.chars().any(|c| c.is_control()) {
            return Err(ctx(format!(
                "service {:?}: cwd must not contain single quotes or control characters",
                svc.name
            )));
        }
        // Quote check also applies to the resolved path.
        let cwd_joined = if Path::new(&cwd_raw).is_absolute() {
            PathBuf::from(&cwd_raw)
        } else {
            base_dir.join(&cwd_raw)
        };
        let cwd = cwd_joined.canonicalize().map_err(|e| {
            ctx(format!(
                "service {:?}: cwd {}: {}",
                svc.name,
                cwd_joined.display(),
                e
            ))
        })?;
        if !cwd.is_dir() {
            return Err(ctx(format!(
                "service {:?}: cwd {} is not a directory",
                svc.name,
                cwd.display()
            )));
        }
        let cwd_str = cwd.to_string_lossy();
        if cwd_str.contains('\'') || cwd_str.chars().any(|c| c.is_control()) {
            return Err(ctx(format!(
                "service {:?}: resolved cwd must not contain single quotes or control characters",
                svc.name
            )));
        }
        let mut env = match &svc.env_file {
            None => {
                let auto = cwd.join(".env");
                if auto.is_file() {
                    parse_env_file(&auto).map_err(|e| {
                        ctx(format!(
                            "service {:?}: .env {}: {}",
                            svc.name,
                            auto.display(),
                            e
                        ))
                    })?
                } else {
                    Vec::new()
                }
            }
            Some(raw) => {
                if raw.is_empty() || raw.chars().any(|c| c.is_control()) {
                    return Err(ctx(format!(
                        "service {:?}: env_file must not be empty or contain control characters",
                        svc.name
                    )));
                }
                let path_buf = if Path::new(raw).is_absolute() {
                    PathBuf::from(raw)
                } else {
                    cwd.join(raw)
                };
                let env_path = path_buf.canonicalize().map_err(|e| {
                    ctx(format!(
                        "service {:?}: env_file {}: {}",
                        svc.name,
                        path_buf.display(),
                        e
                    ))
                })?;
                if !env_path.is_file() {
                    return Err(ctx(format!(
                        "service {:?}: env_file {} is not a file",
                        svc.name,
                        env_path.display()
                    )));
                }
                parse_env_file(&env_path).map_err(|e| {
                    ctx(format!(
                        "service {:?}: env_file {}: {}",
                        svc.name,
                        env_path.display(),
                        e
                    ))
                })?
            }
        };
        if let Some(inline) = svc.env {
            for (key, value) in inline {
                let valid_key = key
                    .chars()
                    .next()
                    .map(|c| c.is_ascii_alphabetic() || c == '_')
                    .unwrap_or(false)
                    && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                if !valid_key {
                    return Err(ctx(format!(
                        "service {:?}: invalid env variable name {:?}",
                        svc.name, key
                    )));
                }
                if value.contains('\0') {
                    return Err(ctx(format!(
                        "service {:?}: env {} value must not contain NUL",
                        svc.name, key
                    )));
                }
                if let Some(slot) = env.iter_mut().find(|(k, _)| k == &key) {
                    slot.1 = value;
                } else {
                    env.push((key, value));
                }
            }
        }
        let shell = match svc.shell {
            None => None,
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty()
                    || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
                {
                    return Err(ctx(format!(
                        "service {:?}: shell must be a non-empty executable without whitespace or control characters",
                        svc.name
                    )));
                }
                Some(trimmed.to_string())
            }
        };
        let mut groups: Vec<String> = Vec::new();
        for group in svc.groups.unwrap_or_default() {
            if group.is_empty()
                || group.len() > 32
                || !group
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            {
                return Err(ctx(format!(
                    "service {:?}: group must be 1-32 chars of [A-Za-z0-9_-], got {:?}",
                    svc.name, group
                )));
            }
            if !groups.contains(&group) {
                groups.push(group);
            }
        }
        let mut depends_on: Vec<String> = Vec::new();
        for dep in svc.depends_on.unwrap_or_default() {
            if dep.is_empty()
                || dep.len() > 32
                || !dep
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            {
                return Err(ctx(format!(
                    "service {:?}: invalid depends_on name {:?}",
                    svc.name, dep
                )));
            }
            if dep == svc.name {
                return Err(ctx(format!(
                    "service {:?}: cannot depend on itself",
                    svc.name
                )));
            }
            if !depends_on.contains(&dep) {
                depends_on.push(dep);
            }
        }
        if matches!(svc.port, Some(0)) {
            return Err(ctx(format!(
                "service {:?}: port must be between 1 and 65535",
                svc.name
            )));
        }
        let url = match svc.url {
            None => None,
            Some(raw_url) => {
                let trimmed = raw_url.trim();
                if trimmed.is_empty()
                    || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
                {
                    return Err(ctx(format!(
                        "service {:?}: url must be non-empty without whitespace or control characters",
                        svc.name
                    )));
                }
                Some(trimmed.to_string())
            }
        };
        services.push(ServiceCfg {
            name: svc.name,
            cwd,
            cmd: svc.cmd,
            autostart: svc.autostart.unwrap_or(false),
            stop_timeout_secs: svc.stop_timeout_secs.unwrap_or(stop_timeout_secs),
            env,
            shell,
            groups,
            depends_on,
            port: svc.port,
            url,
        });
    }

    let mut tasks = Vec::new();
    let mut task_names = HashSet::new();
    for task in raw.tasks.unwrap_or_default() {
        if task.name.is_empty()
            || task.name.len() > 32
            || !task
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        {
            return Err(ctx(format!(
                "task name must be 1-32 chars of [A-Za-z0-9._-], got {:?}",
                task.name
            )));
        }
        if !task_names.insert(task.name.clone()) {
            return Err(ctx(format!("duplicate task name {:?}", task.name)));
        }
        if task.cmd.is_empty() {
            return Err(ctx(format!("task {:?}: cmd must not be empty", task.name)));
        }
        if task.cmd.contains('\n') || task.cmd.contains('\r') {
            return Err(ctx(format!(
                "task {:?}: cmd must be single-line",
                task.name
            )));
        }
        let cwd_raw = task.cwd.unwrap_or_else(|| ".".to_string());
        let cwd_joined = if Path::new(&cwd_raw).is_absolute() {
            PathBuf::from(&cwd_raw)
        } else {
            base_dir.join(&cwd_raw)
        };
        let cwd = cwd_joined.canonicalize().map_err(|e| {
            ctx(format!(
                "task {:?}: cwd {}: {}",
                task.name,
                cwd_joined.display(),
                e
            ))
        })?;
        if !cwd.is_dir() {
            return Err(ctx(format!(
                "task {:?}: cwd {} is not a directory",
                task.name,
                cwd.display()
            )));
        }
        tasks.push(TaskCfg {
            name: task.name,
            cmd: task.cmd,
            cwd,
        });
    }

    let service_names: HashSet<&str> = services.iter().map(|s| s.name.as_str()).collect();
    let group_names: HashSet<&str> = services
        .iter()
        .flat_map(|s| s.groups.iter().map(String::as_str))
        .collect();
    for svc in &services {
        for dep in &svc.depends_on {
            if !service_names.contains(dep.as_str()) {
                return Err(ctx(format!(
                    "service {:?}: depends_on unknown service {:?}",
                    svc.name, dep
                )));
            }
        }
    }
    // Kahn topological check for dependency cycles.
    let mut indegree: BTreeMap<&str, usize> = services
        .iter()
        .map(|s| (s.name.as_str(), s.depends_on.len()))
        .collect();
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for svc in &services {
        for dep in &svc.depends_on {
            dependents
                .entry(dep.as_str())
                .or_default()
                .push(svc.name.as_str());
        }
    }
    let mut queue: Vec<&str> = indegree
        .iter()
        .filter(|(_, degree)| **degree == 0)
        .map(|(name, _)| *name)
        .collect();
    let mut visited = 0usize;
    while let Some(name) = queue.pop() {
        visited += 1;
        if let Some(children) = dependents.get(name).cloned() {
            for child in children {
                if let Some(degree) = indegree.get_mut(child) {
                    *degree = degree.saturating_sub(1);
                    if *degree == 0 {
                        queue.push(child);
                    }
                }
            }
        }
    }
    if visited < services.len() {
        return Err(ctx("depends_on contains a cycle".into()));
    }
    for (profile, targets) in &profiles {
        if profile.is_empty()
            || profile.len() > 32
            || !profile
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        {
            return Err(ctx(format!(
                "profile name must be 1-32 chars of [A-Za-z0-9_-], got {:?}",
                profile
            )));
        }
        if targets.is_empty() {
            return Err(ctx(format!("profile {profile:?} must not be empty")));
        }
        for target in targets {
            if !service_names.contains(target.as_str()) && !group_names.contains(target.as_str()) {
                return Err(ctx(format!(
                    "profile {profile:?}: unknown service or group {target:?}"
                )));
            }
        }
    }

    let log_dir = match raw.log_dir {
        None => None,
        Some(raw_dir) => {
            if raw_dir.is_empty() || raw_dir.chars().any(|c| c.is_control()) {
                return Err(ctx(
                    "log_dir must not be empty or contain control characters".into(),
                ));
            }
            let dir = if Path::new(&raw_dir).is_absolute() {
                PathBuf::from(raw_dir)
            } else {
                base_dir.join(raw_dir)
            };
            Some(dir)
        }
    };

    Ok(Config {
        path: path.to_path_buf(),
        session: raw.session,
        socket: raw.socket,
        detach_key,
        stop_timeout_secs,
        preview_lines,
        log_dir,
        theme,
        theme_overrides,
        severity,
        notify,
        profiles,
        keymap,
        active_profile: None,
        services,
        tasks,
    })
}

fn is_valid_tmux_key(key: &str) -> bool {
    if key.is_empty() || key.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let mut rest = key;
    loop {
        if let Some(r) = rest.strip_prefix("C-") {
            rest = r;
        } else if let Some(r) = rest.strip_prefix("M-") {
            rest = r;
        } else if let Some(r) = rest.strip_prefix("S-") {
            rest = r;
        } else {
            break;
        }
    }
    if rest.is_empty() {
        return false;
    }
    if rest.chars().count() == 1 {
        return !matches!(rest, ";" | "'" | "\"");
    }
    const NAMED: &[&str] = &[
        "Enter",
        "Space",
        "Tab",
        "BTab",
        "Escape",
        "BSpace",
        "Backspace",
        "Up",
        "Down",
        "Left",
        "Right",
        "Home",
        "End",
        "PageUp",
        "PageDown",
        "PPage",
        "NPage",
        "IC",
        "DC",
        "Insert",
        "Delete",
        "F1",
        "F2",
        "F3",
        "F4",
        "F5",
        "F6",
        "F7",
        "F8",
        "F9",
        "F10",
        "F11",
        "F12",
        "KP0",
        "KP1",
        "KP2",
        "KP3",
        "KP4",
        "KP5",
        "KP6",
        "KP7",
        "KP8",
        "KP9",
    ];
    NAMED.contains(&rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write_cfg(dir: &Path, body: &str) -> PathBuf {
        let p = dir.join("tux.json");
        fs::write(&p, body).unwrap();
        p
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tux-cfg-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn loads_defaults_and_resolves_cwd_against_config_dir() {
        let d = tmpdir("ok");
        fs::create_dir(d.join("svc")).unwrap();
        let sub = d.join("sub");
        fs::create_dir(&sub).unwrap();
        let p = write_cfg(
            &d,
            "{\"session\": \"demo\", \"services\": [{\"name\": \"a\", \"cwd\": \"./svc\", \"cmd\": \"echo hi\"}]}",
        );
        let cfg = load(&p).unwrap();
        assert_eq!(cfg.session, "demo");
        assert_eq!(cfg.detach_key, "C-q");
        assert_eq!(cfg.stop_timeout_secs, 15);
        assert_eq!(cfg.preview_lines, 500);
        assert!(cfg.log_dir.is_none());
        assert!(!cfg.services[0].autostart);
        assert_eq!(cfg.services[0].cwd, d.join("svc").canonicalize().unwrap());
        assert_eq!(cfg.services[0].stop_timeout_secs, 15);
    }

    #[test]
    fn loads_and_validates_custom_tasks() {
        let d = tmpdir("tasks");
        fs::create_dir(d.join("taskdir")).unwrap();
        let p = write_cfg(
            &d,
            r#"{"session":"demo","tasks":[{"name":"migrate","cmd":"echo hi","cwd":"./taskdir"},{"name":"test","cmd":"cargo test"}],"services":[{"name":"a","cmd":"x"}]}"#,
        );
        let cfg = load(&p).unwrap();
        assert_eq!(cfg.tasks.len(), 2);
        assert_eq!(cfg.tasks[0].name, "migrate");
        assert_eq!(cfg.tasks[0].cmd, "echo hi");
        assert_eq!(cfg.tasks[0].cwd, d.join("taskdir").canonicalize().unwrap());
        assert_eq!(cfg.tasks[1].cwd, d.canonicalize().unwrap());

        for body in [
            r#"{"session":"demo","services":[{"name":"a","cmd":"x"}],"tasks":[{"name":"t","cmd":"x"},{"name":"t","cmd":"y"}]}"#,
            r#"{"session":"demo","services":[{"name":"a","cmd":"x"}],"tasks":[{"name":"bad name","cmd":"x"}]}"#,
            r#"{"session":"demo","services":[{"name":"a","cmd":"x"}],"tasks":[{"name":"t","cmd":""}]}"#,
            r#"{"session":"demo","services":[{"name":"a","cmd":"x"}],"tasks":[{"name":"t","cmd":"a\nb"}]}"#,
            r#"{"session":"demo","services":[{"name":"a","cmd":"x"}],"tasks":[{"name":"t","cmd":"x","cwd":"./missing"}]}"#,
            r#"{"session":"demo","services":[{"name":"a","cmd":"x"}],"tasks":[{"name":"t","cmd":"x","bogus":1}]}"#,
        ] {
            let bad = write_cfg(&d, body);
            assert!(load(&bad).is_err(), "expected invalid tasks: {body}");
        }
    }

    #[test]
    fn validates_groups_profiles_deps_health_and_keymap() {
        let d = tmpdir("roadmapfields");
        fs::create_dir(d.join("svc")).unwrap();
        let p = write_cfg(
            &d,
            "{\"session\": \"demo\", \"notify\": true, \"profiles\": {\"api\": [\"b\"]}, \"keymap\": {\"quit\": \"Q\"}, \"services\": [{\"name\": \"a\", \"cwd\": \"./svc\", \"cmd\": \"x\", \"groups\": [\"backend\"], \"port\": 18080, \"url\": \"http://localhost:18080\"}, {\"name\": \"b\", \"cwd\": \"./svc\", \"cmd\": \"x\", \"depends_on\": [\"a\"]}]}",
        );
        let mut cfg = load(&p).unwrap();
        assert!(cfg.notify);
        assert_eq!(cfg.keymap.quit(), 'Q');
        assert_eq!(cfg.keymap.start(), 's');
        assert_eq!(cfg.services[1].depends_on, vec!["a".to_string()]);
        cfg.apply_profile("api").unwrap();
        let names: Vec<&str> = cfg.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b"], "profile pulls in dependency");
        assert_eq!(cfg.active_profile.as_deref(), Some("api"));

        let cycle = write_cfg(
            &d,
            "{\"session\": \"demo\", \"services\": [{\"name\": \"a\", \"cmd\": \"x\", \"depends_on\": [\"b\"]}, {\"name\": \"b\", \"cmd\": \"x\", \"depends_on\": [\"a\"]}]}",
        );
        assert!(load(&cycle).is_err());
        let conflict = write_cfg(
            &d,
            "{\"session\": \"demo\", \"keymap\": {\"quit\": \"s\"}, \"services\": [{\"name\": \"a\", \"cmd\": \"x\"}]}",
        );
        assert!(load(&conflict).is_err());
    }

    #[test]
    fn parses_theme_and_rejects_unknown_theme() {
        let d = tmpdir("theme");
        let p = write_cfg(
            &d,
            "{\"session\": \"demo\", \"theme\": \"dark\", \"services\": [{\"name\": \"a\", \"cmd\": \"x\"}]}",
        );
        assert_eq!(load(&p).unwrap().theme, Theme::Dark);
        for theme in Theme::ALL {
            assert_eq!(Theme::parse(theme.label()), Some(theme));
            assert_eq!(Theme::from_index(theme.index()), theme);
            assert_eq!(
                theme.next(),
                Theme::from_index((theme.index() + 1) % Theme::ALL.len())
            );
            let cfg = write_cfg(
                &d,
                &format!(
                    "{{\"session\": \"demo\", \"theme\": \"{}\", \"services\": [{{\"name\": \"a\", \"cmd\": \"x\"}}]}}",
                    theme.label()
                ),
            );
            assert_eq!(load(&cfg).unwrap().theme, theme);
        }
        let bad = write_cfg(
            &d,
            "{\"session\": \"demo\", \"theme\": \"neon\", \"services\": [{\"name\": \"a\", \"cmd\": \"x\"}]}",
        );
        assert!(load(&bad).is_err());
    }

    #[test]
    fn discovers_and_loads_json_config() {
        let d = tmpdir("json");
        fs::create_dir(d.join("svc")).unwrap();
        let body = r#"{"session":"demo","log_dir":"logs","services":[{"name":"a","cwd":"./svc","cmd":"echo hi","autostart":true}]}"#;
        let json_path = d.join("tux.json");
        fs::write(&json_path, body).unwrap();
        assert_eq!(discover(&d).unwrap(), json_path);
        let cfg = load(&json_path).unwrap();
        assert_eq!(cfg.session, "demo");
        assert_eq!(cfg.log_dir, Some(d.join("logs")));
        assert!(cfg.services[0].autostart);
        assert_eq!(cfg.services[0].cmd, "echo hi");
    }

    #[test]
    fn rejects_unknown_field() {
        let d = tmpdir("unknown");
        let p = write_cfg(
            &d,
            "{\"session\": \"demo\", \"bogus\": 1, \"services\": [{\"name\": \"a\", \"cmd\": \"x\"}]}",
        );
        let err = load(&p).unwrap_err().to_string();
        assert!(err.contains("bogus"), "{err}");
        assert!(err.contains("tux.json"), "{err}");
    }

    #[test]
    fn rejects_bad_session_and_names() {
        let d = tmpdir("bad");
        for body in [
            "{\"session\": \"has.dot\", \"services\": [{\"name\": \"a\", \"cmd\": \"x\"}]}",
            "{\"session\": \"ok\", \"services\": []}",
            "{\"session\": \"ok\", \"services\": [{\"name\": \"a\", \"cmd\": \"x\"}, {\"name\": \"a\", \"cmd\": \"y\"}]}",
            "{\"session\": \"ok\", \"services\": [{\"name\": \"a b\", \"cmd\": \"x\"}]}",
            "{\"session\": \"ok\", \"services\": [{\"name\": \"a\", \"cmd\": \"\"}]}",
            "{\"session\": \"ok\", \"services\": [{\"name\": \"a\", \"cmd\": \"a\\nb\"}]}",
            "{\"session\": \"ok\", \"services\": [{\"name\": \"a\", \"cmd\": \"x\", \"cwd\": \"/definitely/missing/dir\"}]}",
            "{\"session\": \"ok\", \"detach_key\": \"notakey\", \"services\": [{\"name\": \"a\", \"cmd\": \"x\"}]}",
        ] {
            let p = write_cfg(&d, body);
            assert!(load(&p).is_err(), "should reject:\n{body}");
        }
    }

    #[test]
    fn parses_multiline_quoted_env_values() {
        let d = tmpdir("multiline-env");
        let p = d.join("values.env");
        fs::write(
            &p,
            "PLAIN=one\n\
             SINGLE='line one\n\
             line two\n\
             \n\
             # inside value\n\
             last'\n\
             export DOUBLE=\"line a\n\
             line \\\"b\\\"\n\
             \n\
             end\"\n\
             TAIL='closed' # trailing comment\n\
             AFTER=after\n",
        )
        .unwrap();
        let vars = parse_env_file(&p).unwrap();
        let get = |k: &str| {
            vars.iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("PLAIN"), Some("one"));
        assert_eq!(
            get("SINGLE"),
            Some("line one\nline two\n\n# inside value\nlast")
        );
        assert_eq!(get("DOUBLE"), Some("line a\nline \"b\"\n\nend"));
        assert_eq!(get("TAIL"), Some("closed"));
        assert_eq!(get("AFTER"), Some("after"));
        assert_eq!(vars.len(), 5);

        fs::write(&p, "A=1\nB='oops\nC=3\n").unwrap();
        let err = parse_env_file(&p).unwrap_err().to_string();
        assert!(err.contains("line 2"), "{err}");
        assert!(err.contains("unterminated single quote"), "{err}");
    }

    #[test]
    fn loads_multiline_env_file_into_service_environment() {
        let d = tmpdir("multiline-load");
        fs::create_dir(d.join("svc")).unwrap();
        fs::write(
            d.join("svc/.env"),
            "CERT='-----BEGIN KEY-----\nline 2\n-----END KEY-----'\nOTHER=ok\n",
        )
        .unwrap();
        let p = write_cfg(
            &d,
            "{\"session\": \"ok\", \"services\": [{\"name\": \"a\", \"cwd\": \"./svc\", \"cmd\": \"x\"}]}",
        );
        let cfg = load(&p).unwrap();
        let env = &cfg.services[0].env;
        let cert = env.iter().find(|(k, _)| k == "CERT").unwrap().1.as_str();
        assert_eq!(cert, "-----BEGIN KEY-----\nline 2\n-----END KEY-----");
        assert!(env.iter().any(|(k, v)| k == "OTHER" && v == "ok"));
    }

    #[test]
    fn rejects_cwd_with_quote() {
        let d = tmpdir("quote");
        let p = write_cfg(
            &d,
            "{\"session\": \"ok\", \"services\": [{\"name\": \"a\", \"cmd\": \"x\", \"cwd\": \"it's\"}]}",
        );
        assert!(load(&p).is_err());
    }

    #[test]
    fn valid_keys() {
        for k in ["C-q", "C-a", "M-x", "F5", "Enter", "a", "C-M-b", "PageUp"] {
            assert!(is_valid_tmux_key(k), "{k}");
        }
        for k in ["", "C-", "bogus", "a b", ";", "C-;"] {
            assert!(!is_valid_tmux_key(k), "{k}");
        }
    }

    #[test]
    fn discover_finds_nearest_parent_config() {
        let d = tmpdir("discover");
        let nested = d.join("a").join("b");
        fs::create_dir_all(&nested).unwrap();
        let cfg = write_cfg(
            &d,
            "{\"session\": \"ok\", \"services\": [{\"name\": \"a\", \"cmd\": \"x\"}]}",
        );
        assert_eq!(discover(&nested).unwrap(), cfg);
        assert_eq!(discover(&d).unwrap(), cfg);

        let empty = tmpdir("nodesc");
        fs::create_dir_all(empty.join("child")).unwrap();
        let err = discover(&empty.join("child")).unwrap_err().to_string();
        assert!(err.contains("no tux.json"), "{err}");
    }

    #[test]
    fn config_edge_cases_and_service_validation() {
        let d = tmpdir("edges");
        fs::create_dir(d.join("svc")).unwrap();
        let p = write_cfg(
            &d,
            "{\"session\": \"ok\", \"services\": [{\"name\": \"a\", \"cmd\": \"x\", \"bogus\": 1}]}",
        );
        assert!(load(&p).is_err(), "unknown service field must fail");

        let session64 = "a".repeat(64);
        let name32 = "b".repeat(32);
        let body = format!(
            "{{\"session\": \"{session64}\", \"stop_timeout_secs\": 9, \"preview_lines\": 0, \"services\": [{{\"name\": \"{name32}\", \"cwd\": \"./svc\", \"cmd\": \"x\", \"stop_timeout_secs\": 3}}]}}"
        );
        let p = write_cfg(&d, &body);
        let cfg = load(&p).unwrap();
        assert_eq!(cfg.session.len(), 64);
        assert_eq!(cfg.preview_lines, 0);
        assert_eq!(cfg.services[0].stop_timeout_secs, 3);

        let too_long = format!(
            "{{\"session\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"./svc\", \"cmd\": \"x\"}}]}}",
            "s".repeat(65)
        );
        assert!(load(&write_cfg(&d, &too_long)).is_err());
        let too_long_name = format!(
            "{{\"session\": \"ok\", \"services\": [{{\"name\": \"{}\", \"cwd\": \"./svc\", \"cmd\": \"x\"}}]}}",
            "n".repeat(33)
        );
        assert!(load(&write_cfg(&d, &too_long_name)).is_err());
    }

    #[test]
    fn loads_auto_dotenv_inline_env_and_shell() {
        let d = tmpdir("envshell");
        let svc_dir = d.join("svc");
        fs::create_dir(&svc_dir).unwrap();
        fs::write(
            svc_dir.join(".env"),
            "AUTO=from-dotenv\nOVERRIDE=from-file\n",
        )
        .unwrap();
        let p = write_cfg(
            &d,
            "{\"session\": \"env\", \"services\": [{\"name\": \"a\", \"cwd\": \"./svc\", \"cmd\": \"x\", \"env\": {\"OVERRIDE\": \"inline\", \"EXTRA\": \"yes\"}, \"shell\": \"sh\"}]}",
        );
        let cfg = load(&p).unwrap();
        let get = |key: &str| {
            cfg.services[0]
                .env
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("AUTO"), Some("from-dotenv"));
        assert_eq!(get("OVERRIDE"), Some("inline"));
        assert_eq!(get("EXTRA"), Some("yes"));
        assert_eq!(cfg.services[0].shell.as_deref(), Some("sh"));

        let bad_shell = write_cfg(
            &d,
            "{\"session\": \"env\", \"services\": [{\"name\": \"a\", \"cmd\": \"x\", \"shell\": \"bash -l\"}]}",
        );
        assert!(load(&bad_shell).is_err());
        let bad_env = write_cfg(
            &d,
            "{\"session\": \"env\", \"services\": [{\"name\": \"a\", \"cmd\": \"x\", \"env\": {\"1BAD\": \"x\"}}]}",
        );
        assert!(load(&bad_env).is_err());
    }

    #[test]
    fn loads_env_file_values_relative_to_service_cwd() {
        let d = tmpdir("envfile");
        let svc_dir = d.join("svc");
        fs::create_dir(&svc_dir).unwrap();
        fs::write(
            svc_dir.join("project.env"),
            "# comment\nFOO=bar\nexport SPACED=\"hello world\"\nQUOTED='single # literal'\nESC=\"line\\nnext\"\nINLINE=value # trailing comment\nEMPTY=\nFOO=override\n",
        )
        .unwrap();
        let p = write_cfg(
            &d,
            "{\"session\": \"env\", \"services\": [{\"name\": \"a\", \"cwd\": \"./svc\", \"cmd\": \"x\", \"env_file\": \"project.env\"}]}",
        );
        let cfg = load(&p).unwrap();
        assert_eq!(
            cfg.services[0].env,
            vec![
                ("FOO".into(), "override".into()),
                ("SPACED".into(), "hello world".into()),
                ("QUOTED".into(), "single # literal".into()),
                ("ESC".into(), "line\nnext".into()),
                ("INLINE".into(), "value".into()),
                ("EMPTY".into(), "".into()),
            ]
        );

        let p = write_cfg(
            &d,
            "{\"session\": \"env\", \"services\": [{\"name\": \"a\", \"cwd\": \"./svc\", \"cmd\": \"x\", \"env_file\": \"missing.env\"}]}",
        );
        let err = load(&p).unwrap_err().to_string();
        assert!(err.contains("env_file"), "{err}");

        fs::write(svc_dir.join("bad.env"), "NOT_A_PAIR\n").unwrap();
        let p = write_cfg(
            &d,
            "{\"session\": \"env\", \"services\": [{\"name\": \"a\", \"cwd\": \"./svc\", \"cmd\": \"x\", \"env_file\": \"bad.env\"}]}",
        );
        let err = load(&p).unwrap_err().to_string();
        assert!(err.contains("line 1"), "{err}");

        fs::write(svc_dir.join("bad2.env"), "1BAD=x\n").unwrap();
        let p = write_cfg(
            &d,
            "{\"session\": \"env\", \"services\": [{\"name\": \"a\", \"cwd\": \"./svc\", \"cmd\": \"x\", \"env_file\": \"bad2.env\"}]}",
        );
        assert!(load(&p).is_err());
    }
}
