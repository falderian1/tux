use crate::config::{Config, ServiceCfg};
use anyhow::{anyhow, bail, Result};
use std::collections::{HashMap, HashSet};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq)]
pub struct PaneObs {
    pub pane_id: String,
    pub window_id: String,
    pub window_name: String,
    pub pid: u32,
    pub dead: bool,
    pub command: String,
    pub shell_in_foreground: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CapturePane {
    pub bytes: Vec<u8>,
    pub history_size: usize,
}

pub const PANE_FORMAT: &str =
    "#{pane_id}|#{window_id}|#{window_name}|#{pane_pid}|#{pane_dead}|#{pane_current_command}";

pub fn escape_cmd(cmd: &str) -> String {
    if let Some(stripped) = cmd.strip_suffix(';') {
        format!("{stripped}\\;")
    } else {
        cmd.to_string()
    }
}

pub fn cd_line(cwd: &str) -> String {
    format!("cd '{cwd}'")
}

/// Human-readable key label for config keys like `C-q`, `M-x`, `S-Tab`.
pub fn pretty_key(detach_key: &str) -> String {
    if let Some(k) = detach_key.strip_prefix("C-") {
        format!("Ctrl+{k}")
    } else if let Some(k) = detach_key.strip_prefix("M-") {
        format!("Alt+{k}")
    } else if let Some(k) = detach_key.strip_prefix("S-") {
        format!("Shift+{k}")
    } else {
        detach_key.to_string()
    }
}

/// Human-readable status-right hint for the configured detach key.
pub fn status_hint(detach_key: &str) -> String {
    format!("{}: back to tux", pretty_key(detach_key))
}

/// Parse `list-panes` output. Command is last and split is bounded.
pub fn parse_list_panes(output: &str) -> Vec<PaneObs> {
    let mut out = Vec::new();
    for line in output.lines() {
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.splitn(6, '|').collect();
        if parts.len() != 6 {
            continue;
        }
        let pid = match parts[3].parse::<u32>() {
            Ok(p) => p,
            Err(_) => continue,
        };
        out.push(PaneObs {
            pane_id: parts[0].to_string(),
            window_id: parts[1].to_string(),
            window_name: parts[2].to_string(),
            pid,
            dead: parts[4] == "1",
            command: parts[5].to_string(),
            shell_in_foreground: None,
        });
    }
    out
}

/// Parse `ps -o pid=,pgid=,tpgid= -p ...` output.
/// Returns pid -> (tpgid == pgid) for rows with a usable tpgid.
pub fn parse_ps(output: &str) -> HashMap<u32, bool> {
    let mut map = HashMap::new();
    for line in output.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() != 3 {
            continue;
        }
        let (pid, pgid, tpgid) = match (
            f[0].parse::<i64>(),
            f[1].parse::<i64>(),
            f[2].parse::<i64>(),
        ) {
            (Ok(a), Ok(b), Ok(c)) => (a, b, c),
            _ => continue,
        };
        if pid <= 0 || tpgid <= 0 {
            continue;
        }
        map.insert(pid as u32, tpgid == pgid);
    }
    map
}

#[derive(Clone, Debug)]
pub struct Tmux {
    pub socket: Option<String>,
}

impl Tmux {
    pub fn new(socket: Option<String>) -> Self {
        Self { socket }
    }

    fn command(&self) -> Command {
        let mut c = Command::new("tmux");
        if let Some(s) = &self.socket {
            c.arg("-L").arg(s);
        }
        c
    }

    fn run(&self, args: &[&str]) -> Result<String> {
        let out = self
            .command()
            .args(args)
            .output()
            .map_err(|e| map_spawn_err(e, args))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!("tmux {} failed: {}", args.join(" "), stderr.trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn run_bytes(&self, args: &[&str]) -> Result<Vec<u8>> {
        let out = self
            .command()
            .args(args)
            .output()
            .map_err(|e| map_spawn_err(e, args))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!("tmux {} failed: {}", args.join(" "), stderr.trim());
        }
        Ok(out.stdout)
    }

    pub fn version_warning(&self) -> Result<Option<String>> {
        let out = self.run(&["-V"])?;
        let ver = out.trim().strip_prefix("tmux ").unwrap_or(out.trim());
        let mut nums = ver.split(|c: char| !c.is_ascii_digit());
        let major: u32 = nums.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let minor: u32 = nums.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        if (major, minor) < (3, 2) {
            Ok(Some(format!(
                "warning: tmux {} is older than 3.2, behavior may be wrong",
                ver
            )))
        } else {
            Ok(None)
        }
    }

    pub fn has_session(&self, session: &str) -> Result<bool> {
        let target = format!("={session}");
        let out = self
            .command()
            .args(["has-session", "-t", &target])
            .output()
            .map_err(|e| map_spawn_err(e, &["has-session"]))?;
        if out.status.success() {
            return Ok(true);
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains("can't find session")
            || stderr.contains("no server running")
            || stderr.contains("no sessions")
            || stderr.contains("session not found")
            || stderr.contains("error connecting")
        {
            Ok(false)
        } else {
            bail!("tmux has-session failed: {}", stderr.trim())
        }
    }

    pub fn new_session(
        &self,
        session: &str,
        name: &str,
        cwd: &str,
        cols: u16,
        rows: u16,
        env: &[(String, String)],
    ) -> Result<(String, String)> {
        let format = "#{window_id}|#{pane_id}";
        let mut args: Vec<String> = vec![
            "new-session".into(),
            "-d".into(),
            "-s".into(),
            session.into(),
            "-e".into(),
            "HISTFILE=/dev/null".into(),
            "-n".into(),
            name.into(),
            "-c".into(),
            cwd.into(),
        ];
        for (k, v) in env {
            args.push("-e".into());
            args.push(format!("{k}={v}"));
        }
        if cols > 0 && rows > 0 {
            args.push("-x".into());
            args.push(cols.to_string());
            args.push("-y".into());
            args.push(rows.to_string());
        }
        args.push("-P".into());
        args.push("-F".into());
        args.push(format.into());
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = self.run(&refs)?;
        parse_ids(&out)
    }

    pub fn new_window(
        &self,
        session: &str,
        name: &str,
        cwd: &str,
        env: &[(String, String)],
    ) -> Result<(String, String)> {
        let target = format!("={session}:");
        let format = "#{window_id}|#{pane_id}";
        let mut args: Vec<String> = vec![
            "new-window".into(),
            "-d".into(),
            "-e".into(),
            "HISTFILE=/dev/null".into(),
            "-t".into(),
            target,
            "-n".into(),
            name.into(),
            "-c".into(),
            cwd.into(),
        ];
        for (k, v) in env {
            args.push("-e".into());
            args.push(format!("{k}={v}"));
        }
        args.push("-P".into());
        args.push("-F".into());
        args.push(format.into());
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = self.run(&refs)?;
        parse_ids(&out)
    }

    pub fn list_panes(&self, session: &str) -> Result<Vec<PaneObs>> {
        let target = format!("={session}");
        let out = self.run(&["list-panes", "-s", "-t", &target, "-F", PANE_FORMAT])?;
        Ok(parse_list_panes(&out))
    }

    pub fn ps_foreground(&self, pids: &[u32]) -> Option<HashMap<u32, bool>> {
        if pids.is_empty() {
            return Some(HashMap::new());
        }
        let list = pids
            .iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let out = Command::new("ps")
            .args(["-o", "pid=,pgid=,tpgid=", "-p", &list])
            .stdin(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        Some(parse_ps(&String::from_utf8_lossy(&out.stdout)))
    }

    pub fn poll_panes(&self, session: &str) -> Result<Vec<PaneObs>> {
        let mut panes = self.list_panes(session)?;
        let pids: Vec<u32> = panes.iter().filter(|p| !p.dead).map(|p| p.pid).collect();
        let fg = self.ps_foreground(&pids);
        for p in panes.iter_mut() {
            if p.dead {
                p.shell_in_foreground = None;
                continue;
            }
            if let Some(map) = &fg {
                p.shell_in_foreground = map.get(&p.pid).copied();
            }
        }
        Ok(panes)
    }

    pub fn capture_pane(&self, pane_id: &str, lines: usize) -> Result<CapturePane> {
        let start = format!("-{lines}");
        let out = self.run_bytes(&[
            "capture-pane",
            "-p",
            "-e",
            "-t",
            pane_id,
            "-S",
            &start,
            ";",
            "display-message",
            "-p",
            "-t",
            pane_id,
            "TUXH:#{history_size}",
        ])?;
        Ok(parse_capture_output(out))
    }

    pub fn pane_current_path(&self, pane_id: &str) -> Result<String> {
        let out = self.run(&[
            "display-message",
            "-p",
            "-t",
            pane_id,
            "#{pane_current_path}",
        ])?;
        Ok(out.trim().to_string())
    }

    pub fn send_literal(&self, pane_id: &str, text: &str) -> Result<()> {
        self.run(&["send-keys", "-t", pane_id, "-l", "--", text])?;
        Ok(())
    }

    pub fn send_key(&self, pane_id: &str, key: &str) -> Result<()> {
        self.run(&["send-keys", "-t", pane_id, key])?;
        Ok(())
    }

    pub fn send_line(&self, pane_id: &str, text: &str) -> Result<()> {
        self.send_literal(pane_id, text)?;
        self.send_key(pane_id, "Enter")
    }

    pub fn set_option(&self, session: &str, name: &str, value: &str) -> Result<()> {
        // tmux 3.8 requires the trailing ':' for set-option targets; '=name' stays exact-match.
        let target = format!("={session}:");
        self.run(&["set-option", "-t", &target, name, value])?;
        Ok(())
    }

    pub fn list_keys(&self, table: &str, key: &str) -> Option<String> {
        let out = self
            .command()
            .args(["list-keys", "-T", table, key])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }

    pub fn check_detach_key(&self, key: &str) -> Result<()> {
        if let Some(existing) = self.list_keys("root", key) {
            if !existing.contains("@tux") {
                bail!(
                    "detach_key {:?} is already bound to something else; pick another detach_key",
                    key
                );
            }
        }
        Ok(())
    }

    pub fn bind_detach_key(&self, key: &str) -> Result<()> {
        self.check_detach_key(key)?;
        let fallthrough = format!("send-keys {key}");
        self.run(&[
            "bind-key",
            "-T",
            "root",
            key,
            "if-shell",
            "-F",
            "#{@tux}",
            "detach-client",
            &fallthrough,
        ])?;
        Ok(())
    }

    pub fn configure_session(&self, session: &str, detach_key: &str) -> Result<()> {
        self.set_option(session, "@tux", "1")?;
        let hint = status_hint(detach_key);
        self.set_option(session, "status-right", &hint)?;
        self.set_option(
            session,
            "status-left",
            " tmux attached │ Alt+1…9 service · Ctrl+C stop ",
        )?;
        self.set_option(session, "status-left-length", "60")?;
        self.bind_detach_key(detach_key)?;
        Ok(())
    }

    pub fn bind_window_keys(&self, windows: &[Option<String>], detach_key: &str) {
        for i in 0..9 {
            let key = format!("M-{}", i + 1);
            if key == detach_key {
                continue;
            }
            let existing = self.list_keys("root", &key);
            if let Some(e) = &existing {
                if !e.contains("@tux") {
                    continue;
                }
            }
            let window_id = windows.get(i).and_then(|w| w.as_ref());
            let Some(window_id) = window_id else {
                if existing.is_some() {
                    let _ = self.run(&["unbind-key", "-T", "root", &key]);
                }
                continue;
            };
            let select = format!("select-window -t {window_id}");
            let passthrough = format!("send-keys {key}");
            let _ = self.run(&[
                "bind-key",
                "-T",
                "root",
                &key,
                "if-shell",
                "-F",
                "#{@tux}",
                &select,
                &passthrough,
            ]);
        }
    }

    pub fn resize_window(&self, window_id: &str, cols: u16, rows: u16) -> Result<()> {
        let x = cols.to_string();
        let y = rows.to_string();
        self.run(&["resize-window", "-t", window_id, "-x", &x, "-y", &y])?;
        Ok(())
    }

    pub fn resize_window_auto(&self, window_id: &str) -> Result<()> {
        // Explicit -x/-y resizing (and resize-window -A itself) leaves tmux in
        // manual window sizing. Restore automatic sizing afterwards so the
        // attached client controls the window size during an attach.
        self.run(&["resize-window", "-A", "-t", window_id])?;
        self.run(&["set-option", "-w", "-t", window_id, "window-size", "latest"])?;
        Ok(())
    }

    pub fn select_window(&self, window_id: &str) -> Result<()> {
        self.run(&["select-window", "-t", window_id])?;
        Ok(())
    }

    pub fn attach(&self, session: &str) -> Result<()> {
        let target = format!("={session}");
        let mut c = self.command();
        c.args(["attach-session", "-t", &target]).env_remove("TMUX");
        let status = c
            .status()
            .map_err(|e| anyhow!("failed to run tmux attach-session: {e}"))?;
        if !status.success() {
            bail!("tmux attach-session exited with {status}");
        }
        Ok(())
    }

    pub fn kill_session(&self, session: &str) -> Result<()> {
        let target = format!("={session}");
        let out = self
            .command()
            .args(["kill-session", "-t", &target])
            .output()
            .map_err(|e| map_spawn_err(e, &["kill-session"]))?;
        if out.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains("can't find session")
            || stderr.contains("no server running")
            || stderr.contains("session not found")
            || stderr.contains("error connecting")
        {
            Ok(())
        } else {
            bail!("tmux kill-session failed: {}", stderr.trim())
        }
    }
}

fn map_spawn_err(e: std::io::Error, args: &[&str]) -> anyhow::Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        anyhow!("tmux not found in PATH. Install tmux 3.2 or newer (e.g. apt install tmux / brew install tmux).")
    } else {
        anyhow!("failed to run tmux {}: {}", args.join(" "), e)
    }
}

fn parse_capture_output(mut out: Vec<u8>) -> CapturePane {
    let mut end = out.len();
    while end > 0 && matches!(out[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    let start = out[..end]
        .iter()
        .rposition(|&b| b == b'\n')
        .map(|i| i + 1)
        .unwrap_or(0);
    if let Ok(line) = std::str::from_utf8(&out[start..end]) {
        if let Some(history_size) = line
            .strip_prefix("TUXH:")
            .and_then(|v| v.parse::<usize>().ok())
        {
            out.truncate(start);
            return CapturePane {
                bytes: out,
                history_size,
            };
        }
    }
    CapturePane {
        bytes: out,
        history_size: 0,
    }
}

fn parse_ids(out: &str) -> Result<(String, String)> {
    let line = out.lines().next().unwrap_or("").trim();
    let (w, p) = line
        .split_once('|')
        .ok_or_else(|| anyhow!("unexpected tmux id output: {:?}", out))?;
    Ok((w.to_string(), p.to_string()))
}

#[derive(Debug, Default)]
pub struct Reconcile {
    pub ids: Vec<Option<(String, String)>>,
    pub created: Vec<bool>,
    pub warnings: Vec<String>,
}

/// Bootstrap or reconcile the session. Returns per-service ids and whether the
/// service's window was created in this run (autostart applies only to those).
pub fn reconcile(tmux: &Tmux, cfg: &Config) -> Result<Reconcile> {
    // Fail before creating a session/windows if the detach key is taken.
    tmux.check_detach_key(&cfg.detach_key)?;
    let n = cfg.services.len();
    let mut res = Reconcile {
        ids: vec![None; n],
        created: vec![false; n],
        warnings: Vec::new(),
    };

    let exists = tmux.has_session(&cfg.session)?;
    if !exists {
        let first = &cfg.services[0];
        let ids = tmux.new_session(
            &cfg.session,
            &first.name,
            &first.cwd.to_string_lossy(),
            200,
            50,
            &first.env,
        )?;
        res.ids[0] = Some(ids);
        res.created[0] = true;
        for (i, svc) in cfg.services.iter().enumerate().skip(1) {
            res.ids[i] = Some(tmux.new_window(
                &cfg.session,
                &svc.name,
                &svc.cwd.to_string_lossy(),
                &svc.env,
            )?);
            res.created[i] = true;
        }
    } else {
        let panes = tmux.list_panes(&cfg.session)?;
        let mut by_name: HashMap<&str, Vec<&PaneObs>> = HashMap::new();
        for p in &panes {
            by_name.entry(p.window_name.as_str()).or_default().push(p);
        }
        for name in by_name.keys() {
            let window_ids: HashSet<&str> = by_name[name]
                .iter()
                .filter(|p| !p.dead)
                .map(|p| p.window_id.as_str())
                .collect();
            if cfg.services.iter().any(|s| s.name == *name) && window_ids.len() > 1 {
                res.warnings.push(format!(
                    "multiple windows named {:?} exist; using the first",
                    name
                ));
            }
        }
        for (i, svc) in cfg.services.iter().enumerate() {
            if let Some(p) = by_name
                .get(svc.name.as_str())
                .and_then(|v| v.iter().find(|p| !p.dead))
            {
                res.ids[i] = Some((p.window_id.clone(), p.pane_id.clone()));
            } else {
                res.ids[i] = Some(tmux.new_window(
                    &cfg.session,
                    &svc.name,
                    &svc.cwd.to_string_lossy(),
                    &svc.env,
                )?);
                res.created[i] = true;
            }
        }
    }

    tmux.configure_session(&cfg.session, &cfg.detach_key)?;
    let windows: Vec<Option<String>> = res
        .ids
        .iter()
        .map(|ids| ids.as_ref().map(|(w, _)| w.clone()))
        .collect();
    tmux.bind_window_keys(&windows, &cfg.detach_key);
    Ok(res)
}

/// Create the pane window for a single service (used by `s` on Missing).
/// Recreates the session when it is gone.
pub fn ensure_window(
    tmux: &Tmux,
    session: &str,
    svc: &ServiceCfg,
    detach_key: &str,
) -> Result<(String, String)> {
    tmux.check_detach_key(detach_key)?;
    let cwd = svc.cwd.to_string_lossy();
    let ids = if !tmux.has_session(session)? {
        tmux.new_session(session, &svc.name, &cwd, 200, 50, &svc.env)?
    } else {
        tmux.new_window(session, &svc.name, &cwd, &svc.env)?
    };
    tmux.configure_session(session, detach_key)?;
    Ok(ids)
}

/// Start a service in its pane: cd if needed, then type cmd.
pub fn start_service(tmux: &Tmux, cwd: &str, cmd: &str, pane_id: &str) -> Result<()> {
    let current = tmux.pane_current_path(pane_id)?;
    let want = std::fs::canonicalize(cwd)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| cwd.to_string());
    if current != want {
        tmux.send_line(pane_id, &cd_line(&want))?;
    }
    tmux.send_line(pane_id, &escape_cmd(cmd))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semicolon_escaping() {
        assert_eq!(escape_cmd("echo hi"), "echo hi");
        assert_eq!(escape_cmd("echo hi;"), "echo hi\\;");
        assert_eq!(escape_cmd(";"), "\\;");
        assert_eq!(escape_cmd("a;b"), "a;b");
    }

    #[test]
    fn cd_quoting() {
        assert_eq!(cd_line("/home/u/svc"), "cd '/home/u/svc'");
    }

    #[test]
    fn status_hint_formats_keys() {
        assert_eq!(status_hint("C-q"), "Ctrl+q: back to tux");
        assert_eq!(status_hint("M-x"), "Alt+x: back to tux");
        assert_eq!(status_hint("F5"), "F5: back to tux");
    }

    #[test]
    fn parse_capture_output_strips_history_marker() {
        let parsed = parse_capture_output(b"line 1\nline 2\nTUXH:42\n".to_vec());
        assert_eq!(parsed.bytes, b"line 1\nline 2\n");
        assert_eq!(parsed.history_size, 42);
        let plain = parse_capture_output(b"line 1\nline 2\n".to_vec());
        assert_eq!(plain.bytes, b"line 1\nline 2\n");
        assert_eq!(plain.history_size, 0);
    }

    #[test]
    fn parse_panes_keeps_separator_in_command() {
        let out = "%1|@2|api|1234|0|a|b|c\n%3|@4|web|99|1|zsh\n";
        let v = parse_list_panes(out);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].pane_id, "%1");
        assert_eq!(v[0].window_name, "api");
        assert_eq!(v[0].command, "a|b|c");
        assert!(!v[0].dead);
        assert_eq!(v[1].command, "zsh");
        assert!(v[1].dead);
    }

    #[test]
    fn parse_ps_output() {
        let out = "  100  100  100\n  200  200  300\n  250  300  300\n  300 -1 -1\n";
        let m = parse_ps(out);
        assert_eq!(m.get(&100), Some(&true));
        assert_eq!(m.get(&200), Some(&false));
        assert_eq!(m.get(&250), Some(&true));
        assert_eq!(m.get(&300), None);
    }
}
