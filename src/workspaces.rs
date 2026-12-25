use crate::config;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceEntry {
    pub path: PathBuf,
    pub session: String,
    pub services: usize,
}

pub fn default_registry_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        if !dir.is_empty() {
            return PathBuf::from(dir).join("tux").join("workspaces");
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home)
                .join(".config")
                .join("tux")
                .join("workspaces");
        }
    }
    std::env::temp_dir().join("tux-workspaces")
}

fn read_lines(registry: &Path) -> Vec<String> {
    std::fs::read_to_string(registry)
        .map(|text| {
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn write_registry(registry: &Path, lines: &[String]) -> std::io::Result<()> {
    if let Some(parent) = registry.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut text = lines.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    std::fs::write(registry, text)
}

/// Remember a config path so `tux` started elsewhere can offer it as a workspace.
/// Paths inside the temp directory are ignored so test runs do not pollute it.
pub fn register(path: &Path) {
    let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if canon.starts_with(std::env::temp_dir()) {
        return;
    }
    let _ = register_in(&default_registry_path(), &canon);
}

pub fn register_in(registry: &Path, path: &Path) -> std::io::Result<()> {
    let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let value = canon.to_string_lossy().into_owned();
    let mut lines = read_lines(registry);
    if lines.iter().any(|line| line == &value) {
        return Ok(());
    }
    lines.push(value);
    write_registry(registry, &lines)
}

fn paths_from(registry: &Path) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut paths = Vec::new();
    for line in read_lines(registry) {
        let path = PathBuf::from(line);
        let canon = path.canonicalize().unwrap_or(path);
        if canon.is_file() && seen.insert(canon.clone()) {
            paths.push(canon);
        }
    }
    paths
}

pub fn entries_from(registry: &Path) -> Vec<WorkspaceEntry> {
    paths_from(registry)
        .into_iter()
        .filter_map(|path| {
            let cfg = config::load(&path).ok()?;
            Some(WorkspaceEntry {
                path,
                session: cfg.session,
                services: cfg.services.len(),
            })
        })
        .collect()
}

pub fn registered_entries() -> Vec<WorkspaceEntry> {
    entries_from(&default_registry_path())
}

/// Remove every registered workspace entry.
pub fn clear() -> std::io::Result<()> {
    clear_in(&default_registry_path())
}

pub fn clear_in(registry: &Path) -> std::io::Result<()> {
    write_registry(registry, &[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tux-ws-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn registry_adds_dedupes_and_loads_entries() {
        let dir = tmp("reg");
        let registry = dir.join("workspaces");
        let cfg_a = dir.join("a.json");
        let cfg_b = dir.join("b.json");
        fs::write(
            &cfg_a,
            r#"{"session":"alpha","services":[{"name":"a","cmd":"sleep 1"}]}"#,
        )
        .unwrap();
        fs::write(
            &cfg_b,
            "{\"session\": \"beta\", \"services\": [{\"name\": \"b\", \"cmd\": \"sleep 1\"}, {\"name\": \"c\", \"cmd\": \"sleep 1\"}]}",
        )
        .unwrap();
        register_in(&registry, &cfg_a).unwrap();
        register_in(&registry, &cfg_a).unwrap();
        register_in(&registry, &cfg_b).unwrap();
        let paths = paths_from(&registry);
        assert_eq!(paths.len(), 2);
        let entries = entries_from(&registry);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].session, "alpha");
        assert_eq!(entries[0].services, 1);
        assert_eq!(entries[1].session, "beta");
        assert_eq!(entries[1].services, 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_in_removes_every_registered_workspace() {
        let dir = tmp("clear");
        let registry = dir.join("workspaces");
        let cfg = dir.join("a.json");
        fs::write(
            &cfg,
            r#"{"session":"alpha","services":[{"name":"a","cmd":"sleep 1"}]}"#,
        )
        .unwrap();
        register_in(&registry, &cfg).unwrap();
        assert_eq!(paths_from(&registry).len(), 1);
        clear_in(&registry).unwrap();
        assert!(paths_from(&registry).is_empty());
        assert_eq!(fs::read_to_string(&registry).unwrap(), "");
        let _ = fs::remove_dir_all(&dir);
    }
}
