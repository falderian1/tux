use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::HashSet;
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
    services: Vec<RawService>,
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
}

#[derive(Debug, Clone)]
pub struct ServiceCfg {
    pub name: String,
    pub cwd: PathBuf,
    pub cmd: String,
    pub autostart: bool,
    pub stop_timeout_secs: u64,
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub path: PathBuf,
    pub session: String,
    pub socket: Option<String>,
    pub detach_key: String,
    pub stop_timeout_secs: u64,
    pub preview_lines: usize,
    pub services: Vec<ServiceCfg>,
}

pub fn discover(start: &Path) -> Result<PathBuf> {
    let mut dir = start.to_path_buf();
    loop {
        for name in ["tux.yaml", "tux.yml"] {
            let cand = dir.join(name);
            if cand.is_file() {
                return Ok(cand);
            }
        }
        if !dir.pop() {
            bail!(
                "no tux.yaml or tux.yml found in {} or any parent",
                start.display()
            );
        }
    }
}

pub fn load(path: &Path) -> Result<Config> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read config {}", path.display()))?;
    let raw: RawConfig = serde_yaml_ng::from_str(&text).map_err(|e| {
        let loc = e
            .location()
            .map(|l| format!(":{}", l.line()))
            .unwrap_or_default();
        anyhow::anyhow!("{}{}: {}", path.display(), loc, e)
    })?;
    validate(raw, path)
}

fn parse_env_file(path: &Path) -> Result<Vec<(String, String)>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut vars: Vec<(String, String)> = Vec::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let mut line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("export ") {
            line = rest.trim_start();
        }
        let Some(eq) = line.find('=') else {
            bail!("line {}: expected KEY=VALUE", line_no);
        };
        let key = line[..eq].trim();
        let valid_key = key
            .chars()
            .next()
            .map(|c| c.is_ascii_alphabetic() || c == '_')
            .unwrap_or(false)
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid_key {
            bail!("line {}: invalid variable name {:?}", line_no, key);
        }
        let value = parse_env_value(line[eq + 1..].trim(), line_no)?;
        if let Some(slot) = vars.iter_mut().find(|(k, _)| k == key) {
            slot.1 = value;
        } else {
            vars.push((key.to_string(), value));
        }
    }
    Ok(vars)
}

fn parse_env_value(raw: &str, line_no: usize) -> Result<String> {
    if raw.starts_with('"') {
        if raw.len() < 2 || !raw.ends_with('"') {
            bail!("line {}: unterminated double quote", line_no);
        }
        let inner = &raw[1..raw.len() - 1];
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
    } else if raw.starts_with('\'') {
        if raw.len() < 2 || !raw.ends_with('\'') {
            bail!("line {}: unterminated single quote", line_no);
        }
        Ok(raw[1..raw.len() - 1].to_string())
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

    let stop_timeout_secs = raw.stop_timeout_secs.unwrap_or(15);
    let preview_lines = raw.preview_lines.unwrap_or(500);

    if raw.services.is_empty() {
        return Err(ctx("services must not be empty".into()));
    }

    let base_dir = path.parent().unwrap_or(Path::new("."));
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
        let env = match svc.env_file {
            None => Vec::new(),
            Some(raw) => {
                if raw.is_empty() || raw.chars().any(|c| c.is_control()) {
                    return Err(ctx(format!(
                        "service {:?}: env_file must not be empty or contain control characters",
                        svc.name
                    )));
                }
                let path_buf = if Path::new(&raw).is_absolute() {
                    PathBuf::from(&raw)
                } else {
                    cwd.join(&raw)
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
        services.push(ServiceCfg {
            name: svc.name,
            cwd,
            cmd: svc.cmd,
            autostart: svc.autostart.unwrap_or(false),
            stop_timeout_secs: svc.stop_timeout_secs.unwrap_or(stop_timeout_secs),
            env,
        });
    }

    Ok(Config {
        path: path.to_path_buf(),
        session: raw.session,
        socket: raw.socket,
        detach_key,
        stop_timeout_secs,
        preview_lines,
        services,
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
        let p = dir.join("tux.yaml");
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
            "session: demo\nservices:\n  - name: a\n    cwd: ./svc\n    cmd: echo hi\n",
        );
        let cfg = load(&p).unwrap();
        assert_eq!(cfg.session, "demo");
        assert_eq!(cfg.detach_key, "C-q");
        assert_eq!(cfg.stop_timeout_secs, 15);
        assert_eq!(cfg.preview_lines, 500);
        assert!(!cfg.services[0].autostart);
        assert_eq!(cfg.services[0].cwd, d.join("svc").canonicalize().unwrap());
        assert_eq!(cfg.services[0].stop_timeout_secs, 15);
    }

    #[test]
    fn rejects_unknown_field() {
        let d = tmpdir("unknown");
        let p = write_cfg(
            &d,
            "session: demo\nbogus: 1\nservices:\n  - name: a\n    cmd: x\n",
        );
        let err = load(&p).unwrap_err().to_string();
        assert!(err.contains("bogus"), "{err}");
        assert!(err.contains("tux.yaml"), "{err}");
    }

    #[test]
    fn rejects_bad_session_and_names() {
        let d = tmpdir("bad");
        for body in [
            "session: has.dot\nservices:\n  - name: a\n    cmd: x\n",
            "session: ok\nservices: []\n",
            "session: ok\nservices:\n  - name: a\n    cmd: x\n  - name: a\n    cmd: y\n",
            "session: ok\nservices:\n  - name: a b\n    cmd: x\n",
            "session: ok\nservices:\n  - name: a\n    cmd: \"\"\n",
            "session: ok\nservices:\n  - name: a\n    cmd: \"a\\nb\"\n",
            "session: ok\nservices:\n  - name: a\n    cmd: x\n    cwd: /definitely/missing/dir\n",
            "session: ok\ndetach_key: notakey\nservices:\n  - name: a\n    cmd: x\n",
        ] {
            let p = write_cfg(&d, body);
            assert!(load(&p).is_err(), "should reject:\n{body}");
        }
    }

    #[test]
    fn rejects_cwd_with_quote() {
        let d = tmpdir("quote");
        let p = write_cfg(
            &d,
            "session: ok\nservices:\n  - name: a\n    cmd: x\n    cwd: \"it's\"\n",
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
        let cfg = write_cfg(&d, "session: ok\nservices:\n  - name: a\n    cmd: x\n");
        assert_eq!(discover(&nested).unwrap(), cfg);
        assert_eq!(discover(&d).unwrap(), cfg);

        let empty = tmpdir("nodesc");
        fs::create_dir_all(empty.join("child")).unwrap();
        let err = discover(&empty.join("child")).unwrap_err().to_string();
        assert!(err.contains("no tux.yaml"), "{err}");
    }

    #[test]
    fn config_edge_cases_and_service_validation() {
        let d = tmpdir("edges");
        fs::create_dir(d.join("svc")).unwrap();
        let p = write_cfg(
            &d,
            "session: ok\nservices:\n  - name: a\n    cmd: x\n    bogus: 1\n",
        );
        assert!(load(&p).is_err(), "unknown service field must fail");

        let session64 = "a".repeat(64);
        let name32 = "b".repeat(32);
        let body = format!(
            "session: {session64}\nstop_timeout_secs: 9\npreview_lines: 0\nservices:\n  - name: {name32}\n    cwd: ./svc\n    cmd: x\n    stop_timeout_secs: 3\n"
        );
        let p = write_cfg(&d, &body);
        let cfg = load(&p).unwrap();
        assert_eq!(cfg.session.len(), 64);
        assert_eq!(cfg.preview_lines, 0);
        assert_eq!(cfg.services[0].stop_timeout_secs, 3);

        let too_long = format!(
            "session: {}\nservices:\n  - name: a\n    cwd: ./svc\n    cmd: x\n",
            "s".repeat(65)
        );
        assert!(load(&write_cfg(&d, &too_long)).is_err());
        let too_long_name = format!(
            "session: ok\nservices:\n  - name: {}\n    cwd: ./svc\n    cmd: x\n",
            "n".repeat(33)
        );
        assert!(load(&write_cfg(&d, &too_long_name)).is_err());

        let d2 = tmpdir("yml");
        let nested = d2.join("svc");
        fs::create_dir(&nested).unwrap();
        fs::write(
            d2.join("tux.yml"),
            "session: y\nservices:\n  - name: a\n    cwd: ./svc\n    cmd: x\n",
        )
        .unwrap();
        assert_eq!(discover(&nested).unwrap(), d2.join("tux.yml"));
        write_cfg(
            &d2,
            "session: y2\nservices:\n  - name: a\n    cwd: ./svc\n    cmd: x\n",
        );
        assert_eq!(discover(&nested).unwrap(), d2.join("tux.yaml"));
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
            "session: env\nservices:\n  - name: a\n    cwd: ./svc\n    cmd: x\n    env_file: project.env\n",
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
            "session: env\nservices:\n  - name: a\n    cwd: ./svc\n    cmd: x\n    env_file: missing.env\n",
        );
        let err = load(&p).unwrap_err().to_string();
        assert!(err.contains("env_file"), "{err}");

        fs::write(svc_dir.join("bad.env"), "NOT_A_PAIR\n").unwrap();
        let p = write_cfg(
            &d,
            "session: env\nservices:\n  - name: a\n    cwd: ./svc\n    cmd: x\n    env_file: bad.env\n",
        );
        let err = load(&p).unwrap_err().to_string();
        assert!(err.contains("line 1"), "{err}");

        fs::write(svc_dir.join("bad2.env"), "1BAD=x\n").unwrap();
        let p = write_cfg(
            &d,
            "session: env\nservices:\n  - name: a\n    cwd: ./svc\n    cmd: x\n    env_file: bad2.env\n",
        );
        assert!(load(&p).is_err());
    }
}
