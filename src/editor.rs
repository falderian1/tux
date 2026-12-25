use crate::config::{self, ServiceCfg};
use anyhow::{bail, Context, Result};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditField {
    pub label: &'static str,
    pub value: String,
}

#[derive(Debug, Clone)]
pub struct ServiceEditor {
    pub service_index: usize,
    pub service_name: String,
    pub is_new: bool,
    pub fields: Vec<EditField>,
    pub selected: usize,
    pub editing: bool,
    pub buffer: String,
    pub error: Option<String>,
}

pub fn field_help(label: &str) -> &'static str {
    match label {
        "name" => "unique name: letters, digits, . _ - (max 32 chars)",
        "cmd" => "shell command run inside cwd (single line)",
        "cwd" => "working directory; relative resolves from tux.json",
        "shell" => "optional shell override, e.g. bash or zsh",
        "env_file" => "optional .env path; defaults to .env in cwd",
        "autostart" => "true or false: start with the tux session",
        "timeout" => "seconds after Ctrl+C before force kill",
        "groups" => "comma-separated group names",
        "depends_on" => "comma-separated services that start first",
        "port" => "optional localhost port probed for readiness",
        "url" => "optional URL opened with o",
        _ => "",
    }
}

pub fn save_keymap_binding(path: &Path, action: &str, token: &str) -> Result<()> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut root: Value = serde_json::from_str(&text)
        .with_context(|| format!("invalid JSON in {}", path.display()))?;
    let obj = root
        .as_object_mut()
        .context("config root is not an object")?;
    let map = obj
        .entry("keymap")
        .or_insert_with(|| Value::Object(Map::new()));
    let map = map.as_object_mut().context("keymap is not an object")?;
    map.insert(action.to_string(), Value::String(token.to_string()));
    save_root_validated(path, &root)
}

/// Rewrite the `services` array order in tux.json to match `names`.
pub fn save_service_order(path: &Path, names: &[String]) -> Result<()> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut root: Value = serde_json::from_str(&text)
        .with_context(|| format!("invalid JSON in {}", path.display()))?;
    let services = root
        .get("services")
        .and_then(Value::as_array)
        .cloned()
        .context("services array missing")?;
    if services.len() != names.len() {
        bail!("config services changed on disk; reload and retry");
    }
    let mut by_name: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    for svc in services {
        let name = svc
            .get("name")
            .and_then(Value::as_str)
            .context("service is missing name")?
            .to_string();
        by_name.insert(name, svc);
    }
    let mut ordered = Vec::with_capacity(names.len());
    for name in names {
        let svc = by_name
            .remove(name)
            .with_context(|| format!("service {name:?} missing from config"))?;
        ordered.push(svc);
    }
    let obj = root
        .as_object_mut()
        .context("config root is not an object")?;
    obj.insert("services".into(), Value::Array(ordered));
    save_root_validated(path, &root)
}

impl ServiceEditor {
    pub fn selected_value(&self) -> &str {
        self.fields
            .get(self.selected)
            .map(|f| f.value.as_str())
            .unwrap_or("")
    }

    pub fn commit_buffer(&mut self) {
        if let Some(field) = self.fields.get_mut(self.selected) {
            field.value = self.buffer.trim().to_string();
        }
        self.editing = false;
        self.error = None;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvTarget {
    File,
    Inline,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvVar {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone)]
pub struct EnvEditor {
    pub service_index: usize,
    pub service_name: String,
    pub is_new: bool,
    pub file_path: PathBuf,
    pub file_exists: bool,
    pub file_entries: Vec<EnvVar>,
    pub file_dirty: bool,
    pub inline_available: bool,
    pub inline_entries: Vec<EnvVar>,
    pub inline_dirty: bool,
    pub target: EnvTarget,
    pub selected: usize,
    pub editing: bool,
    pub adding: bool,
    pub buffer: String,
    pub error: Option<String>,
}

fn encode_env_value(value: &str) -> String {
    let bare = !value.is_empty()
        && value.chars().all(|c| {
            !c.is_whitespace() && !c.is_control() && c != '#' && c != '"' && c != '\'' && c != '\\'
        });
    if bare {
        return value.to_string();
    }
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

pub fn format_env_line(entry: &EnvVar) -> String {
    format!("{}={}", entry.key, encode_env_value(&entry.value))
}

fn parse_env_input(raw: &str) -> Result<EnvVar> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("enter KEY=VALUE");
    }
    let Some((key, value)) = config::parse_env_line(trimmed, 1)? else {
        bail!("enter KEY=VALUE");
    };
    if value.contains('\0') {
        bail!("value must not contain NUL");
    }
    Ok(EnvVar { key, value })
}

impl EnvEditor {
    pub fn entries(&self) -> &[EnvVar] {
        match self.target {
            EnvTarget::File => &self.file_entries,
            EnvTarget::Inline => &self.inline_entries,
        }
    }

    fn entries_mut(&mut self) -> &mut Vec<EnvVar> {
        match self.target {
            EnvTarget::File => &mut self.file_entries,
            EnvTarget::Inline => &mut self.inline_entries,
        }
    }

    pub fn mark_dirty(&mut self) {
        match self.target {
            EnvTarget::File => self.file_dirty = true,
            EnvTarget::Inline => self.inline_dirty = true,
        }
    }

    pub fn toggle_target(&mut self) {
        if !self.inline_available {
            return;
        }
        self.target = match self.target {
            EnvTarget::File => EnvTarget::Inline,
            EnvTarget::Inline => EnvTarget::File,
        };
        self.selected = 0;
        self.editing = false;
        self.adding = false;
        self.buffer.clear();
        self.error = None;
    }

    pub fn move_selection(&mut self, up: bool) {
        let len = self.entries().len();
        if len == 0 {
            self.selected = 0;
            return;
        }
        if up {
            self.selected = self.selected.saturating_sub(1);
        } else if self.selected + 1 < len {
            self.selected += 1;
        }
    }

    pub fn target_label(&self) -> String {
        match self.target {
            EnvTarget::File => {
                let suffix = if self.file_exists { "" } else { " (new)" };
                format!(
                    "file {} · {}{}",
                    self.file_path.display(),
                    self.entries().len(),
                    suffix
                )
            }
            EnvTarget::Inline => format!("inline env (tux.json) · {}", self.entries().len()),
        }
    }

    pub fn other_source_hint(&self) -> String {
        match self.target {
            EnvTarget::File if self.inline_available => {
                format!("Tab: inline env ({})", self.inline_entries.len())
            }
            EnvTarget::Inline => format!("Tab: env file ({})", self.file_entries.len()),
            _ => String::new(),
        }
    }

    pub fn start_edit_selected(&mut self) {
        let Some(entry) = self.entries().get(self.selected) else {
            return;
        };
        self.buffer = format_env_line(entry);
        self.editing = true;
        self.adding = false;
        self.error = None;
    }

    pub fn start_add(&mut self) {
        self.buffer.clear();
        self.editing = true;
        self.adding = true;
        self.error = None;
    }

    pub fn cancel_edit(&mut self) {
        self.editing = false;
        self.adding = false;
        self.buffer.clear();
        self.error = None;
    }

    pub fn delete_selected(&mut self) {
        if self.entries().is_empty() {
            return;
        }
        let idx = self.selected.min(self.entries().len() - 1);
        self.entries_mut().remove(idx);
        let len = self.entries().len();
        self.selected = self.selected.min(len.saturating_sub(1));
        self.mark_dirty();
    }

    pub fn commit_buffer(&mut self) -> Result<()> {
        let parsed = parse_env_input(&self.buffer)?;
        if self.adding {
            if self.entries().iter().any(|e| e.key == parsed.key) {
                bail!("env var {} already exists", parsed.key);
            }
            self.entries_mut().push(parsed);
        } else {
            if self.selected >= self.entries().len() {
                bail!("no env var selected");
            }
            if self
                .entries()
                .iter()
                .enumerate()
                .any(|(i, e)| i != self.selected && e.key == parsed.key)
            {
                bail!("env var {} already exists", parsed.key);
            }
            let idx = self.selected;
            self.entries_mut()[idx] = parsed;
        }
        self.editing = false;
        self.adding = false;
        self.buffer.clear();
        self.error = None;
        self.mark_dirty();
        Ok(())
    }

    pub fn save_changes(&mut self, config_path: &Path) -> Result<()> {
        if self.inline_dirty && self.inline_available {
            save_inline_env(config_path, self.service_index, &self.inline_entries)?;
            self.inline_dirty = false;
        }
        if self.file_dirty {
            write_env_file(&self.file_path, &self.file_entries)?;
            self.file_dirty = false;
            self.file_exists = self.file_path.is_file();
        }
        Ok(())
    }
}

pub fn resolve_env_file_path(path: &Path, fields: &[EditField]) -> Result<PathBuf> {
    let field = |label: &str| -> String {
        fields
            .iter()
            .find(|f| f.label == label)
            .map(|f| f.value.trim().to_string())
            .unwrap_or_default()
    };
    let base_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let cwd_raw = field("cwd");
    let cwd_raw = if cwd_raw.is_empty() {
        ".".to_string()
    } else {
        cwd_raw
    };
    let cwd_joined = if Path::new(&cwd_raw).is_absolute() {
        PathBuf::from(&cwd_raw)
    } else {
        base_dir.join(&cwd_raw)
    };
    let cwd = cwd_joined
        .canonicalize()
        .with_context(|| format!("cwd {}", cwd_joined.display()))?;
    if !cwd.is_dir() {
        bail!("cwd {} is not a directory", cwd.display());
    }
    let env_file = field("env_file");
    let file_path = if env_file.is_empty() {
        cwd.join(".env")
    } else if Path::new(&env_file).is_absolute() {
        PathBuf::from(&env_file)
    } else {
        cwd.join(&env_file)
    };
    if file_path.exists() && !file_path.is_file() {
        bail!("env_file {} is not a file", file_path.display());
    }
    Ok(file_path)
}

pub fn load_env_editor(
    path: &Path,
    index: usize,
    service_name: &str,
    is_new: bool,
    fields: &[EditField],
) -> Result<EnvEditor> {
    let file_path = resolve_env_file_path(path, fields)?;
    let file_exists = file_path.is_file();
    let file_entries = if file_exists {
        config::parse_env_file(&file_path)
            .with_context(|| format!("env_file {}", file_path.display()))?
            .into_iter()
            .map(|(key, value)| EnvVar { key, value })
            .collect()
    } else {
        Vec::new()
    };
    let env_file = fields
        .iter()
        .find(|f| f.label == "env_file")
        .map(|f| f.value.trim().to_string())
        .unwrap_or_default();
    let raw = raw_service(path, index);
    let inline_available = !is_new && raw.is_some();
    let inline_entries: Vec<EnvVar> = raw
        .as_ref()
        .and_then(|obj| obj.get("env"))
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .map(|(key, value)| EnvVar {
                    key: key.clone(),
                    value: value.as_str().unwrap_or("").to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    let target =
        if !env_file.is_empty() || file_exists || !inline_available || inline_entries.is_empty() {
            EnvTarget::File
        } else {
            EnvTarget::Inline
        };
    Ok(EnvEditor {
        service_index: index,
        service_name: service_name.to_string(),
        is_new,
        file_path,
        file_exists,
        file_entries,
        file_dirty: false,
        inline_available,
        inline_entries,
        inline_dirty: false,
        target,
        selected: 0,
        editing: false,
        adding: false,
        buffer: String::new(),
        error: None,
    })
}

pub fn write_env_file(path: &Path, entries: &[EnvVar]) -> Result<()> {
    let original = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    if original.is_none() && entries.is_empty() {
        return Ok(());
    }
    let original = original.unwrap_or_default();
    let blocks = config::parse_env_blocks(&original)?;
    let lines: Vec<&str> = original.lines().collect();
    let mut out: Vec<String> = Vec::new();
    let mut written: HashSet<String> = HashSet::new();
    let mut cursor = 0usize;
    for block in blocks {
        while cursor < block.start {
            out.push(lines[cursor].to_string());
            cursor += 1;
        }
        let first = written.insert(block.key.clone());
        if first {
            if let Some(entry) = entries.iter().find(|e| e.key == block.key) {
                if entry.value == block.value {
                    for line in &lines[block.start..=block.end] {
                        out.push((*line).to_string());
                    }
                } else {
                    let prefix = if lines[block.start].trim_start().starts_with("export ") {
                        "export "
                    } else {
                        ""
                    };
                    out.push(format!(
                        "{prefix}{}={}",
                        entry.key,
                        encode_env_value(&entry.value)
                    ));
                }
            }
        }
        cursor = block.end + 1;
    }
    while cursor < lines.len() {
        out.push(lines[cursor].to_string());
        cursor += 1;
    }
    for entry in entries {
        if !written.contains(&entry.key) {
            out.push(format_env_line(entry));
            written.insert(entry.key.clone());
        }
    }
    let mut text = out.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
    }
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or(".env");
    let tmp = path.with_file_name(format!(".{file_name}.tmp-{}", std::process::id()));
    std::fs::write(&tmp, &text).with_context(|| format!("cannot write {}", tmp.display()))?;
    if let Err(e) = config::parse_env_file(&tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path).with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

pub fn save_inline_env(path: &Path, index: usize, entries: &[EnvVar]) -> Result<()> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut root: Value = serde_json::from_str(&text)
        .with_context(|| format!("invalid JSON in {}", path.display()))?;
    let services = root
        .get_mut("services")
        .and_then(Value::as_array_mut)
        .context("services array missing")?;
    let svc = services
        .get_mut(index)
        .context("service index out of range")?
        .as_object_mut()
        .context("service entry is not an object")?;
    if entries.is_empty() {
        svc.remove("env");
    } else {
        let mut map = Map::new();
        for entry in entries {
            map.insert(entry.key.clone(), Value::String(entry.value.clone()));
        }
        svc.insert("env".into(), Value::Object(map));
    }
    save_root_validated(path, &root)
}

fn save_root_validated(path: &Path, root: &Value) -> Result<()> {
    let pretty = serde_json::to_string_pretty(root)? + "\n";
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tux.json");
    let tmp = path.with_file_name(format!(".{file_name}.tmp-{}", std::process::id()));
    std::fs::write(&tmp, &pretty)?;
    if let Err(e) = config::load(&tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn raw_service(path: &Path, index: usize) -> Option<Map<String, Value>> {
    let text = std::fs::read_to_string(path).ok()?;
    let root: Value = serde_json::from_str(&text).ok()?;
    root.get("services")?
        .as_array()?
        .get(index)?
        .as_object()
        .cloned()
}

fn string_value(obj: &Map<String, Value>, key: &str, fallback: &str) -> String {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| fallback.to_string())
}

fn list_value(obj: &Map<String, Value>, key: &str, fallback: &[String]) -> String {
    match obj.get(key).and_then(Value::as_array) {
        Some(items) => items
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", "),
        None => fallback.join(", "),
    }
}

pub fn blank_fields() -> Vec<EditField> {
    vec![
        EditField {
            label: "name",
            value: String::new(),
        },
        EditField {
            label: "cmd",
            value: String::new(),
        },
        EditField {
            label: "cwd",
            value: String::new(),
        },
        EditField {
            label: "shell",
            value: String::new(),
        },
        EditField {
            label: "env_file",
            value: String::new(),
        },
        EditField {
            label: "autostart",
            value: "false".into(),
        },
        EditField {
            label: "timeout",
            value: String::new(),
        },
        EditField {
            label: "groups",
            value: String::new(),
        },
        EditField {
            label: "depends_on",
            value: String::new(),
        },
        EditField {
            label: "port",
            value: String::new(),
        },
        EditField {
            label: "url",
            value: String::new(),
        },
    ]
}

pub fn load_fields(path: &Path, index: usize, fallback: &ServiceCfg) -> Vec<EditField> {
    let obj = raw_service(path, index).unwrap_or_default();
    let value = |key: &str, fallback: &str| {
        obj.get(key)
            .map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => String::new(),
            })
            .unwrap_or_else(|| fallback.to_string())
    };
    vec![
        EditField {
            label: "name",
            value: string_value(&obj, "name", &fallback.name),
        },
        EditField {
            label: "cmd",
            value: string_value(&obj, "cmd", &fallback.cmd),
        },
        EditField {
            label: "cwd",
            value: string_value(&obj, "cwd", &fallback.cwd.to_string_lossy()),
        },
        EditField {
            label: "shell",
            value: value("shell", fallback.shell.as_deref().unwrap_or("")),
        },
        EditField {
            label: "env_file",
            value: value("env_file", ""),
        },
        EditField {
            label: "autostart",
            value: value(
                "autostart",
                if fallback.autostart { "true" } else { "false" },
            ),
        },
        EditField {
            label: "timeout",
            value: value("stop_timeout_secs", &fallback.stop_timeout_secs.to_string()),
        },
        EditField {
            label: "groups",
            value: list_value(&obj, "groups", &fallback.groups),
        },
        EditField {
            label: "depends_on",
            value: list_value(&obj, "depends_on", &fallback.depends_on),
        },
        EditField {
            label: "port",
            value: value(
                "port",
                &fallback.port.map(|p| p.to_string()).unwrap_or_default(),
            ),
        },
        EditField {
            label: "url",
            value: string_value(&obj, "url", fallback.url.as_deref().unwrap_or("")),
        },
    ]
}

fn parse_list(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in raw.split(',') {
        let item = item.trim();
        if !item.is_empty() && !out.iter().any(|existing| existing == item) {
            out.push(item.to_string());
        }
    }
    out
}

fn parse_bool(raw: &str) -> Result<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" | "on" => Ok(true),
        "false" | "no" | "0" | "off" | "" => Ok(false),
        other => bail!("autostart must be true or false, got {other:?}"),
    }
}

pub fn save_fields(path: &Path, index: usize, is_new: bool, fields: &[EditField]) -> Result<()> {
    let field = |label: &str| -> String {
        fields
            .iter()
            .find(|f| f.label == label)
            .map(|f| f.value.trim().to_string())
            .unwrap_or_default()
    };
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut root: Value = serde_json::from_str(&text)
        .with_context(|| format!("invalid JSON in {}", path.display()))?;
    let services = root
        .get_mut("services")
        .and_then(Value::as_array_mut)
        .context("services array missing")?;
    let mut svc: Map<String, Value> = if is_new {
        Map::new()
    } else {
        services
            .get(index)
            .context("service index out of range")?
            .as_object()
            .cloned()
            .context("service entry is not an object")?
    };

    let name = field("name");
    let cmd = field("cmd");
    if name.is_empty() {
        bail!("name must not be empty");
    }
    if cmd.is_empty() {
        bail!("cmd must not be empty");
    }
    svc.insert("name".into(), Value::String(name.clone()));
    svc.insert("cmd".into(), Value::String(cmd));

    for (label, key) in [
        ("cwd", "cwd"),
        ("shell", "shell"),
        ("env_file", "env_file"),
        ("url", "url"),
    ] {
        let value = field(label);
        if value.is_empty() {
            svc.remove(key);
        } else {
            svc.insert(key.into(), Value::String(value));
        }
    }
    svc.insert(
        "autostart".into(),
        Value::Bool(parse_bool(&field("autostart"))?),
    );
    let timeout = field("timeout");
    if timeout.is_empty() {
        svc.remove("stop_timeout_secs");
    } else {
        let secs: u64 = timeout
            .parse()
            .with_context(|| format!("invalid timeout {timeout:?}"))?;
        svc.insert("stop_timeout_secs".into(), Value::from(secs));
    }
    for (label, key) in [("groups", "groups"), ("depends_on", "depends_on")] {
        let items = parse_list(&field(label));
        if items.is_empty() {
            svc.remove(key);
        } else {
            svc.insert(
                key.into(),
                Value::Array(items.into_iter().map(Value::String).collect()),
            );
        }
    }
    let port = field("port");
    if port.is_empty() {
        svc.remove("port");
    } else {
        let parsed: u16 = port
            .parse()
            .with_context(|| format!("invalid port {port:?}"))?;
        if parsed == 0 {
            bail!("port must be between 1 and 65535");
        }
        svc.insert("port".into(), Value::from(parsed));
    }
    if is_new {
        services.push(Value::Object(svc));
    } else {
        *services
            .get_mut(index)
            .context("service index out of range")? = Value::Object(svc);
    }
    save_root_validated(path, &root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("tux-ed-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn edits_and_saves_service_fields_with_validation() {
        let d = tmpdir("save");
        fs::create_dir(d.join("svc")).unwrap();
        let cfg_path = d.join("tux.json");
        fs::write(
            &cfg_path,
            r#"{
  "session": "demo",
  "services": [
    {"name": "a", "cwd": "./svc", "cmd": "sleep 30"}
  ]
}"#,
        )
        .unwrap();
        let cfg = config::load(&cfg_path).unwrap();
        let mut fields = load_fields(&cfg_path, 0, &cfg.services[0]);
        let labels: Vec<&str> = fields.iter().map(|f| f.label).collect();
        assert!(labels.contains(&"cmd"));
        assert!(labels.contains(&"depends_on"));
        for field in &mut fields {
            match field.label {
                "cmd" => field.value = "echo updated; sleep 5".into(),
                "autostart" => field.value = "true".into(),
                "groups" => field.value = "backend, api".into(),
                "depends_on" => field.value = "b".into(),
                "port" => field.value = "18080".into(),
                "url" => field.value = "http://localhost:18080".into(),
                "shell" => field.value = "sh".into(),
                _ => {}
            }
        }
        // Add a second service so depends_on validation succeeds.
        let text = fs::read_to_string(&cfg_path).unwrap().replace(
            "]",
            ",{\"name\": \"b\", \"cwd\": \"./svc\", \"cmd\": \"sleep 30\"}]",
        );
        fs::write(&cfg_path, text).unwrap();
        save_fields(&cfg_path, 0, false, &fields).unwrap();
        let reloaded = config::load(&cfg_path).unwrap();
        let svc = &reloaded.services[0];
        assert_eq!(svc.cmd, "echo updated; sleep 5");
        assert!(svc.autostart);
        assert_eq!(svc.groups, vec!["backend", "api"]);
        assert_eq!(svc.depends_on, vec!["b"]);
        assert_eq!(svc.port, Some(18080));
        assert_eq!(svc.url.as_deref(), Some("http://localhost:18080"));
        assert_eq!(svc.shell.as_deref(), Some("sh"));

        // Invalid value leaves the file untouched.
        let before = fs::read_to_string(&cfg_path).unwrap();
        for field in &mut fields {
            if field.label == "cmd" {
                field.value.clear();
            }
        }
        assert!(save_fields(&cfg_path, 0, false, &fields).is_err());
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), before);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn appends_new_service_entry() {
        let d = tmpdir("new");
        let cfg_path = d.join("tux.json");
        fs::write(&cfg_path, "{\"session\": \"demo\", \"services\": []}").unwrap();
        // Empty services is rejected by validation, so start with one.
        fs::write(
            &cfg_path,
            "{\"session\": \"demo\", \"services\": [{\"name\": \"a\", \"cmd\": \"sleep 1\"}]}",
        )
        .unwrap();
        let mut fields = blank_fields();
        for f in &mut fields {
            match f.label {
                "name" => f.value = "b".into(),
                "cmd" => f.value = "echo new".into(),
                "groups" => f.value = "extra".into(),
                _ => {}
            }
        }
        save_fields(&cfg_path, 0, true, &fields).unwrap();
        let cfg = config::load(&cfg_path).unwrap();
        assert_eq!(cfg.services.len(), 2);
        assert_eq!(cfg.services[1].name, "b");
        assert_eq!(cfg.services[1].cmd, "echo new");
        assert_eq!(cfg.services[1].groups, vec!["extra"]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn env_file_editor_preserves_and_edits_multiline_values() {
        let d = tmpdir("envmultiedit");
        fs::create_dir(d.join("svc")).unwrap();
        let env_path = d.join("svc/.env");
        fs::write(
            &env_path,
            "# header\nMULTI='first\nsecond\n# kept inside value\nthird'\nFOO=one\n",
        )
        .unwrap();
        let cfg_path = d.join("tux.json");
        fs::write(
            &cfg_path,
            "{\"session\": \"demo\", \"services\": [{\"name\": \"a\", \"cwd\": \"./svc\", \"cmd\": \"sleep 30\"}]}",
        )
        .unwrap();
        let cfg = config::load(&cfg_path).unwrap();
        let fields = load_fields(&cfg_path, 0, &cfg.services[0]);
        let mut env = load_env_editor(&cfg_path, 0, "a", false, &fields).unwrap();
        assert_eq!(env.entries().len(), 2);
        assert_eq!(env.entries()[0].key, "MULTI");
        assert_eq!(
            env.entries()[0].value,
            "first\nsecond\n# kept inside value\nthird"
        );

        env.selected = 1;
        env.start_edit_selected();
        env.buffer = "FOO=updated value".into();
        env.commit_buffer().unwrap();
        env.save_changes(&cfg_path).unwrap();
        let text = fs::read_to_string(&env_path).unwrap();
        assert!(text.contains("# header"), "{text}");
        assert!(
            text.contains("MULTI='first\nsecond\n# kept inside value\nthird'"),
            "{text}"
        );
        assert!(text.contains("FOO=\"updated value\""), "{text}");

        env.selected = 0;
        env.start_edit_selected();
        env.buffer = "MULTI='new line 1\nnew line 2'".into();
        env.commit_buffer().unwrap();
        env.save_changes(&cfg_path).unwrap();
        let parsed = config::parse_env_file(&env_path).unwrap();
        assert_eq!(parsed[0], ("MULTI".into(), "new line 1\nnew line 2".into()));

        env.selected = 0;
        env.delete_selected();
        env.save_changes(&cfg_path).unwrap();
        let text = fs::read_to_string(&env_path).unwrap();
        assert!(!text.contains("MULTI"), "{text}");
        assert!(text.contains("FOO=\"updated value\""), "{text}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn env_file_editor_edits_adds_deletes_and_preserves_comments() {
        let d = tmpdir("envfileedit");
        fs::create_dir(d.join("svc")).unwrap();
        fs::write(
            d.join("svc/.env"),
            "# top comment\nFOO=one\nexport BAR=\"two words\"\n\n# keep me\nBAZ=three\n",
        )
        .unwrap();
        let cfg_path = d.join("tux.json");
        fs::write(
            &cfg_path,
            "{\"session\": \"demo\", \"services\": [{\"name\": \"a\", \"cwd\": \"./svc\", \"cmd\": \"sleep 30\"}]}",
        )
        .unwrap();
        let cfg = config::load(&cfg_path).unwrap();
        let fields = load_fields(&cfg_path, 0, &cfg.services[0]);
        let mut env = load_env_editor(&cfg_path, 0, "a", false, &fields).unwrap();
        assert_eq!(env.target, EnvTarget::File);
        assert_eq!(env.entries().len(), 3);
        assert_eq!(env.entries()[0].value, "one");
        assert_eq!(env.entries()[1].value, "two words");
        assert_eq!(env.entries()[2].value, "three");

        env.selected = 0;
        env.start_edit_selected();
        env.buffer = "FOO=updated value".into();
        env.commit_buffer().unwrap();
        env.selected = 2;
        env.delete_selected();
        env.start_add();
        env.buffer = "QUX=\"with # hash\"".into();
        env.commit_buffer().unwrap();
        env.save_changes(&cfg_path).unwrap();

        let text = fs::read_to_string(d.join("svc/.env")).unwrap();
        assert!(text.contains("# top comment"), "{text}");
        assert!(text.contains("# keep me"), "{text}");
        assert!(text.contains("FOO=\"updated value\""), "{text}");
        assert!(text.contains("export BAR=\"two words\""), "{text}");
        assert!(!text.contains("BAZ"), "{text}");
        assert!(text.contains("QUX=\"with # hash\""), "{text}");
        let parsed = config::parse_env_file(&d.join("svc/.env")).unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0], ("FOO".into(), "updated value".into()));
        assert_eq!(parsed[1], ("BAR".into(), "two words".into()));
        assert_eq!(parsed[2], ("QUX".into(), "with # hash".into()));
        let reloaded = config::load(&cfg_path).unwrap();
        assert!(reloaded.services[0]
            .env
            .iter()
            .any(|(k, v)| k == "QUX" && v == "with # hash"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn env_editor_creates_missing_file_and_reports_duplicates() {
        let d = tmpdir("envnew");
        fs::create_dir(d.join("svc")).unwrap();
        let cfg_path = d.join("tux.json");
        fs::write(
            &cfg_path,
            "{\"session\": \"demo\", \"services\": [{\"name\": \"a\", \"cwd\": \"./svc\", \"cmd\": \"sleep 30\"}]}",
        )
        .unwrap();
        let cfg = config::load(&cfg_path).unwrap();
        let fields = load_fields(&cfg_path, 0, &cfg.services[0]);
        let mut env = load_env_editor(&cfg_path, 0, "a", false, &fields).unwrap();
        assert!(!env.file_exists);
        env.start_add();
        env.buffer = "HELLO=world".into();
        env.commit_buffer().unwrap();
        env.start_add();
        env.buffer = "HELLO=again".into();
        assert!(env.commit_buffer().is_err());
        env.buffer = "BAD-KEY=x".into();
        assert!(env.commit_buffer().is_err());
        env.cancel_edit();
        env.save_changes(&cfg_path).unwrap();
        assert_eq!(
            fs::read_to_string(d.join("svc/.env")).unwrap(),
            "HELLO=world\n"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn inline_env_editor_saves_without_clobbering_service_fields() {
        let d = tmpdir("inlineenv");
        let cfg_path = d.join("tux.json");
        fs::write(
            &cfg_path,
            r#"{
  "session": "demo",
  "keymap": {"quit": "Q"},
  "services": [
    {"name": "a", "cmd": "sleep 30", "groups": ["backend"], "env": {"A": "1", "B": "two words"}}
  ]
}"#,
        )
        .unwrap();
        let cfg = config::load(&cfg_path).unwrap();
        let fields = load_fields(&cfg_path, 0, &cfg.services[0]);
        let mut env = load_env_editor(&cfg_path, 0, "a", false, &fields).unwrap();
        assert_eq!(env.target, EnvTarget::Inline);
        assert_eq!(env.entries().len(), 2);
        env.selected = 0;
        env.start_edit_selected();
        env.buffer = "A=updated".into();
        env.commit_buffer().unwrap();
        env.start_add();
        env.buffer = "C=new value".into();
        env.commit_buffer().unwrap();
        env.selected = 1;
        env.delete_selected();
        env.save_changes(&cfg_path).unwrap();

        let reloaded = config::load(&cfg_path).unwrap();
        assert_eq!(reloaded.services[0].groups, vec!["backend"]);
        let env_map = &reloaded.services[0].env;
        assert!(env_map.contains(&("A".into(), "updated".into())));
        assert!(env_map.contains(&("C".into(), "new value".into())));
        assert!(!env_map.iter().any(|(k, _)| k == "B"));
        let raw = fs::read_to_string(&cfg_path).unwrap();
        assert!(raw.contains("\"quit\": \"Q\""), "{raw}");
        assert!(raw.contains("\"groups\""), "{raw}");
        let _ = fs::remove_dir_all(&d);
    }
}
