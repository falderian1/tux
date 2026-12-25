use crate::config;
use anyhow::{bail, Context, Result};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditTarget {
    Config,
    EnvFile(PathBuf),
}

impl EditTarget {
    pub fn label(&self) -> String {
        match self {
            Self::Config => "tux.json".to_string(),
            Self::EnvFile(path) => path.display().to_string(),
        }
    }
}

#[derive(Debug)]
pub struct EditSession {
    pub target: EditTarget,
    pub live_path: PathBuf,
    pub temp_path: PathBuf,
    pub original: Option<Vec<u8>>,
    pub original_permissions: Option<fs::Permissions>,
}

impl Drop for EditSession {
    fn drop(&mut self) {
        if self.temp_path.exists() {
            let _ = fs::remove_file(&self.temp_path);
        }
    }
}

#[derive(Debug)]
pub enum EditRequest {
    Open(EditTarget),
    Retry(EditSession),
}

#[derive(Debug)]
pub struct EditFailure {
    pub session: EditSession,
    pub error: String,
}

#[derive(Debug)]
pub struct ValidationContext {
    pub active_profile: Option<String>,
    pub session: Option<String>,
    pub socket: Option<String>,
}

#[derive(Debug)]
pub struct EnvRollback {
    pub live_path: PathBuf,
    pub original: Option<Vec<u8>>,
    pub permissions: Option<fs::Permissions>,
}

#[derive(Debug)]
pub enum EditOutcome {
    Unchanged {
        target: EditTarget,
    },
    Saved {
        target: EditTarget,
        rollback: Option<EnvRollback>,
    },
    Invalid {
        session: EditSession,
        error: String,
    },
}

pub fn resolve_editor(visual: Option<&str>, editor: Option<&str>) -> String {
    for cmd in [visual, editor].into_iter().flatten() {
        let cmd = cmd.trim();
        if !cmd.is_empty() {
            return cmd.to_string();
        }
    }
    "vi".to_string()
}

pub fn editor_command() -> String {
    let visual = std::env::var("VISUAL").ok();
    let editor = std::env::var("EDITOR").ok();
    resolve_editor(visual.as_deref(), editor.as_deref())
}

pub fn run_editor(path: &Path) -> Result<()> {
    let editor = editor_command();
    let status = Command::new("sh")
        .arg("-c")
        .arg(format!("exec {editor} \"$1\""))
        .arg("tux-editor")
        .arg(path)
        .status()
        .with_context(|| format!("cannot start editor {editor:?}"))?;
    if !status.success() {
        bail!("editor {editor:?} exited with {status}");
    }
    Ok(())
}

fn absolute(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()
            .context("cannot determine current directory")?
            .join(path))
    }
}

fn resolve_live_path(target: &EditTarget, config_path: &Path) -> Result<PathBuf> {
    match target {
        EditTarget::Config => absolute(config_path),
        EditTarget::EnvFile(path) => {
            let abs = absolute(path)?;
            if abs.exists() {
                let canonical = abs
                    .canonicalize()
                    .with_context(|| format!("cannot resolve env file {}", abs.display()))?;
                if !canonical.is_file() {
                    bail!("env file {} is not a file", canonical.display());
                }
                Ok(canonical)
            } else {
                Ok(abs)
            }
        }
    }
}

fn temp_path_for(live: &Path) -> Result<PathBuf> {
    let parent = live
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = live
        .file_name()
        .and_then(|n| n.to_str())
        .context("target path has no file name")?;
    Ok(parent.join(format!(".{name}.edit-{}", std::process::id())))
}

pub fn prepare(target: EditTarget, config_path: &Path) -> Result<EditSession> {
    let live_path = resolve_live_path(&target, config_path)?;
    let parent = live_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let original = match fs::read(&live_path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", live_path.display())),
    };
    if original.is_none() && matches!(target, EditTarget::Config) {
        bail!("config file {} does not exist", live_path.display());
    }
    let original_permissions = fs::metadata(&live_path).ok().map(|m| m.permissions());
    let temp_path = temp_path_for(&live_path)?;
    let write_result = (|| -> Result<()> {
        if original.is_none() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        fs::write(&temp_path, original.as_deref().unwrap_or(b""))
            .with_context(|| format!("cannot write {}", temp_path.display()))?;
        if let Some(perms) = original_permissions.clone() {
            fs::set_permissions(&temp_path, perms)
                .with_context(|| format!("cannot set permissions on {}", temp_path.display()))?;
        } else if matches!(target, EditTarget::EnvFile(_)) {
            fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o600))
                .with_context(|| format!("cannot set permissions on {}", temp_path.display()))?;
        }
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(e);
    }
    Ok(EditSession {
        target,
        live_path,
        temp_path,
        original,
        original_permissions,
    })
}

fn atomic_replace(temp: &Path, live: &Path) -> Result<()> {
    if let Some(parent) = live.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
    }
    fs::rename(temp, live).with_context(|| format!("cannot replace {}", live.display()))
}

pub fn finish(session: EditSession, ctx: &ValidationContext) -> EditOutcome {
    let perms = if let Some(perms) = session.original_permissions.clone() {
        Some(perms)
    } else if matches!(session.target, EditTarget::EnvFile(_)) {
        Some(fs::Permissions::from_mode(0o600))
    } else {
        None
    };
    if let Some(perms) = perms {
        if let Err(e) = fs::set_permissions(&session.temp_path, perms) {
            return EditOutcome::Invalid {
                error: format!("cannot set permissions: {e}"),
                session,
            };
        }
    }
    let edited = match fs::read(&session.temp_path) {
        Ok(bytes) => bytes,
        Err(e) => {
            return EditOutcome::Invalid {
                error: format!("cannot read edited file: {e}"),
                session,
            };
        }
    };
    let unchanged = match &session.original {
        Some(original) => original == &edited,
        None => edited.is_empty(),
    };
    if unchanged {
        return EditOutcome::Unchanged {
            target: session.target.clone(),
        };
    }
    match &session.target {
        EditTarget::Config => {
            let validation = (|| -> Result<()> {
                let mut cfg = config::load(&session.temp_path)?;
                if let Some(profile) = ctx.active_profile.as_deref() {
                    cfg.apply_profile(profile)?;
                }
                if let Some(runtime_session) = ctx.session.as_deref() {
                    if cfg.session != runtime_session || cfg.socket != ctx.socket {
                        bail!("session/socket cannot change while running");
                    }
                }
                Ok(())
            })();
            if let Err(e) = validation {
                return EditOutcome::Invalid {
                    error: format!("{e:#}"),
                    session,
                };
            }
            if let Err(e) = atomic_replace(&session.temp_path, &session.live_path) {
                return EditOutcome::Invalid {
                    error: format!("{e:#}"),
                    session,
                };
            }
            EditOutcome::Saved {
                target: session.target.clone(),
                rollback: None,
            }
        }
        EditTarget::EnvFile(_) => {
            if let Err(e) = config::parse_env_file(&session.temp_path) {
                return EditOutcome::Invalid {
                    error: format!("{e:#}"),
                    session,
                };
            }
            let rollback = EnvRollback {
                live_path: session.live_path.clone(),
                original: session.original.clone(),
                permissions: session.original_permissions.clone(),
            };
            if let Err(e) = atomic_replace(&session.temp_path, &session.live_path) {
                return EditOutcome::Invalid {
                    error: format!("{e:#}"),
                    session,
                };
            }
            EditOutcome::Saved {
                target: session.target.clone(),
                rollback: Some(rollback),
            }
        }
    }
}

pub fn rollback_env(rollback: &EnvRollback) -> Result<()> {
    match &rollback.original {
        Some(bytes) => {
            let parent = rollback
                .live_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let name = rollback
                .live_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(".env");
            let tmp = parent.join(format!(".{name}.rollback-{}", std::process::id()));
            let result = (|| -> Result<()> {
                fs::write(&tmp, bytes)?;
                if let Some(perms) = &rollback.permissions {
                    fs::set_permissions(&tmp, perms.clone())?;
                }
                fs::rename(&tmp, &rollback.live_path)?;
                Ok(())
            })();
            if result.is_err() {
                let _ = fs::remove_file(&tmp);
            }
            result
        }
        None => {
            if rollback.live_path.exists() {
                fs::remove_file(&rollback.live_path)?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tux-ext-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn ctx() -> ValidationContext {
        ValidationContext {
            active_profile: None,
            session: Some("demo".into()),
            socket: None,
        }
    }

    #[test]
    fn resolve_editor_prefers_visual_then_editor_then_vi() {
        assert_eq!(
            resolve_editor(Some(" code --wait "), Some("vim")),
            "code --wait"
        );
        assert_eq!(resolve_editor(Some("   "), Some("nano -w")), "nano -w");
        assert_eq!(resolve_editor(None, Some("")), "vi");
        assert_eq!(resolve_editor(None, None), "vi");
    }

    #[test]
    fn invalid_config_keeps_live_file_and_allows_retry() {
        let d = tmpdir("invalid");
        fs::create_dir(d.join("svc")).unwrap();
        let cfg_path = d.join("tux.json");
        let original = "{\"session\":\"demo\",\"services\":[{\"name\":\"a\",\"cwd\":\"./svc\",\"cmd\":\"sleep 30\"}]}";
        fs::write(&cfg_path, original).unwrap();
        let session = prepare(EditTarget::Config, &cfg_path).unwrap();
        assert_eq!(fs::read_to_string(&session.temp_path).unwrap(), original);
        fs::write(&session.temp_path, "{ not json").unwrap();
        let outcome = finish(session, &ctx());
        let EditOutcome::Invalid { session, error } = outcome else {
            panic!("expected invalid outcome");
        };
        assert!(error.contains("key must be a string"), "{error}");
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), original);
        assert!(session.temp_path.exists());
        let fixed = "{\"session\":\"demo\",\"services\":[{\"name\":\"a\",\"cwd\":\"./svc\",\"cmd\":\"echo fixed\"}]}";
        fs::write(&session.temp_path, fixed).unwrap();
        let outcome = finish(session, &ctx());
        assert!(matches!(
            outcome,
            EditOutcome::Saved {
                target: EditTarget::Config,
                ..
            }
        ));
        assert_eq!(fs::read_to_string(&cfg_path).unwrap(), fixed);
    }

    #[test]
    fn config_edit_preserves_permissions_and_rejects_session_change() {
        let d = tmpdir("perms");
        fs::create_dir(d.join("svc")).unwrap();
        let cfg_path = d.join("tux.json");
        fs::write(
            &cfg_path,
            "{\"session\":\"demo\",\"services\":[{\"name\":\"a\",\"cwd\":\"./svc\",\"cmd\":\"sleep 30\"}]}",
        )
        .unwrap();
        fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o640)).unwrap();
        let session = prepare(EditTarget::Config, &cfg_path).unwrap();
        assert_eq!(
            fs::metadata(&session.temp_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
        fs::write(
            &session.temp_path,
            "{\"session\":\"other\",\"services\":[{\"name\":\"a\",\"cwd\":\"./svc\",\"cmd\":\"sleep 30\"}]}",
        )
        .unwrap();
        let outcome = finish(session, &ctx());
        let EditOutcome::Invalid { session, error } = outcome else {
            panic!("expected invalid outcome");
        };
        assert!(error.contains("session/socket"), "{error}");
        fs::write(
            &session.temp_path,
            "{\"session\":\"demo\",\"services\":[{\"name\":\"a\",\"cwd\":\"./svc\",\"cmd\":\"echo ok\"}]}",
        )
        .unwrap();
        let outcome = finish(session, &ctx());
        assert!(matches!(outcome, EditOutcome::Saved { .. }));
        assert_eq!(
            fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[test]
    fn new_env_file_is_unchanged_until_edited_and_gets_0600() {
        let d = tmpdir("newenv");
        fs::create_dir(d.join("svc")).unwrap();
        let env_path = d.join("svc/.env");
        let session = prepare(EditTarget::EnvFile(env_path.clone()), &d.join("tux.json")).unwrap();
        assert_eq!(
            fs::metadata(&session.temp_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let outcome = finish(session, &ctx());
        assert!(matches!(outcome, EditOutcome::Unchanged { .. }));
        assert!(!env_path.exists());

        let session = prepare(EditTarget::EnvFile(env_path.clone()), &d.join("tux.json")).unwrap();
        fs::write(&session.temp_path, "FOO=bar\n").unwrap();
        let outcome = finish(session, &ctx());
        assert!(matches!(outcome, EditOutcome::Saved { .. }));
        assert_eq!(fs::read_to_string(&env_path).unwrap(), "FOO=bar\n");
        assert_eq!(
            fs::metadata(&env_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn env_file_symlink_edits_target_and_rollback_restores_it() {
        let d = tmpdir("symlink");
        let target = d.join("real.env");
        fs::write(&target, "A=one\n").unwrap();
        let link = d.join("link.env");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let session = prepare(EditTarget::EnvFile(link.clone()), &d.join("tux.json")).unwrap();
        assert_eq!(session.live_path, target.canonicalize().unwrap());
        fs::write(&session.temp_path, "A=two\n").unwrap();
        let outcome = finish(session, &ctx());
        let EditOutcome::Saved {
            rollback: Some(rollback),
            ..
        } = outcome
        else {
            panic!("expected saved env outcome");
        };
        assert_eq!(fs::read_to_string(&target).unwrap(), "A=two\n");
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        rollback_env(&rollback).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "A=one\n");
    }

    #[test]
    fn invalid_env_line_leaves_live_file_untouched() {
        let d = tmpdir("badenv");
        let env_path = d.join(".env");
        fs::write(&env_path, "A=one\n").unwrap();
        let session = prepare(EditTarget::EnvFile(env_path.clone()), &d.join("tux.json")).unwrap();
        fs::write(&session.temp_path, "NOT_A_PAIR\n").unwrap();
        let outcome = finish(session, &ctx());
        let EditOutcome::Invalid { error, .. } = outcome else {
            panic!("expected invalid outcome");
        };
        assert!(error.contains("KEY=VALUE"), "{error}");
        assert_eq!(fs::read_to_string(&env_path).unwrap(), "A=one\n");
    }
}
