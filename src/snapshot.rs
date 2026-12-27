use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Snapshot {
    #[serde(default)]
    pub workspace: String,
    #[serde(default)]
    pub selected: String,
    #[serde(default)]
    pub focus: String,
    #[serde(default)]
    pub search: String,
    #[serde(default)]
    pub filter: String,
    #[serde(default)]
    pub scroll: BTreeMap<String, usize>,
    #[serde(default)]
    pub theme: String,
    #[serde(default)]
    pub zoom: bool,
    #[serde(default)]
    pub split: bool,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub wrap: bool,
    #[serde(default)]
    pub split_neighbor: String,
    #[serde(default)]
    pub overview_filter: usize,
    #[serde(default)]
    pub overview_sort: usize,
    #[serde(default)]
    pub task_selected: String,
    #[serde(default)]
    pub log_filter: String,
}

/// State path for a workspace snapshot. Temp configs keep their snapshot next
/// to the config so tests and temporary workspaces do not touch user state.
pub fn path_for(config_path: &Path) -> PathBuf {
    let canon = config_path
        .canonicalize()
        .unwrap_or_else(|_| config_path.to_path_buf());
    if canon.starts_with(std::env::temp_dir()) {
        return config_path.with_extension("snapshot.json");
    }
    if let Some(dir) = std::env::var_os("XDG_STATE_HOME") {
        if !dir.is_empty() {
            return PathBuf::from(dir).join("tux").join("snapshot.json");
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("tux")
                .join("snapshot.json");
        }
    }
    std::env::temp_dir().join("tux-snapshot.json")
}

pub fn save(path: &Path, snapshot: &Snapshot) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(snapshot)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(path, format!("{text}\n"))
}

pub fn load(path: &Path) -> Option<Snapshot> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_roundtrip() {
        let dir = std::env::temp_dir().join(format!("tux-snap-{}", std::process::id()));
        let path = dir.join("snapshot.json");
        let mut snap = Snapshot {
            workspace: "/tmp/a/tux.json".into(),
            selected: "core".into(),
            focus: "preview".into(),
            search: "error".into(),
            filter: "cor".into(),
            scroll: BTreeMap::new(),
            theme: "dark".into(),
            zoom: true,
            split: true,
            profile: "backend".into(),
            wrap: true,
            split_neighbor: "api".into(),
            overview_filter: 2,
            overview_sort: 1,
            task_selected: "migrate".into(),
            log_filter: "error".into(),
        };
        snap.scroll.insert("core".into(), 12);
        save(&path, &snap).unwrap();
        assert_eq!(load(&path), Some(snap));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_defaults_missing_new_fields() {
        let snap: Snapshot = serde_json::from_str(
            r#"{"workspace":"/tmp/a/tux.json","selected":"core","focus":"sidebar","search":""}"#,
        )
        .unwrap();
        assert!(snap.filter.is_empty());
        assert!(!snap.zoom);
        assert!(!snap.split);
        assert!(snap.profile.is_empty());
        assert!(!snap.wrap);
        assert!(snap.split_neighbor.is_empty());
        assert_eq!(snap.overview_filter, 0);
        assert_eq!(snap.overview_sort, 0);
        assert!(snap.task_selected.is_empty());
        assert!(snap.log_filter.is_empty());
    }
}
