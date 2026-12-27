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

pub fn unregister(path: &Path) -> std::io::Result<bool> {
    unregister_in(&default_registry_path(), path)
}

pub fn unregister_in(registry: &Path, path: &Path) -> std::io::Result<bool> {
    let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let value = canon.to_string_lossy().into_owned();
    let mut lines = read_lines(registry);
    let before = lines.len();
    lines.retain(|line| line != &value);
    if lines.len() == before {
        return Ok(false);
    }
    write_registry(registry, &lines)?;
    Ok(true)
}

pub fn registered_entries() -> Vec<WorkspaceEntry> {
    entries_from(&default_registry_path())
}

/// Drop registry entries whose files are missing, unreadable or invalid configs.
/// Returns the raw entries that were removed.
pub fn prune_in(registry: &Path) -> std::io::Result<Vec<String>> {
    let lines = read_lines(registry);
    let mut seen = HashSet::new();
    let mut kept = Vec::new();
    let mut removed = Vec::new();
    for line in lines {
        let path = PathBuf::from(&line);
        let canon = path.canonicalize().unwrap_or(path);
        if canon.is_file() && config::load(&canon).is_ok() && seen.insert(canon.clone()) {
            kept.push(canon.to_string_lossy().into_owned());
        } else {
            removed.push(line);
        }
    }
    if !removed.is_empty() {
        write_registry(registry, &kept)?;
    }
    Ok(removed)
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
    fn prune_in_removes_missing_invalid_and_duplicate_entries() {
        let dir = tmp("prune");
        let registry = dir.join("workspaces");
        let valid = dir.join("valid.json");
        let invalid = dir.join("invalid.json");
        let missing = dir.join("missing.json");
        fs::write(
            &valid,
            r#"{"session":"alpha","services":[{"name":"a","cmd":"sleep 1"}]}"#,
        )
        .unwrap();
        fs::write(&invalid, r#"{"session":"beta"}"#).unwrap();
        register_in(&registry, &valid).unwrap();
        let mut lines = read_lines(&registry);
        let canon_valid = valid.canonicalize().unwrap().to_string_lossy().into_owned();
        lines.push(canon_valid.clone());
        lines.push(invalid.to_string_lossy().into_owned());
        lines.push(missing.to_string_lossy().into_owned());
        write_registry(&registry, &lines).unwrap();
        let removed = prune_in(&registry).unwrap();
        assert_eq!(removed.len(), 3, "{removed:?}");
        assert_eq!(read_lines(&registry), vec![canon_valid]);
        assert_eq!(entries_from(&registry).len(), 1);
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
