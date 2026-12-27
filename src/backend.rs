use crate::config::{Config, ServiceCfg};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaneUsage {
    pub cpu_pct: f32,
    pub rss_kb: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CursorPos {
    pub x: usize,
    pub y: usize,
    pub height: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CapturePane {
    pub bytes: Vec<u8>,
    pub history_size: usize,
    pub cursor: Option<CursorPos>,
}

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

#[derive(Debug)]
struct Conn {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

#[derive(Debug, Clone)]
pub struct Backend {
    pub socket: Option<String>,
    capture_cache: Arc<Mutex<HashMap<String, CaptureCacheEntry>>>,
    conn: Arc<Mutex<Option<Conn>>>,
    recorded: Option<Arc<Mutex<Vec<String>>>>,
}

#[derive(Debug, Clone)]
struct CaptureCacheEntry {
    log_path: String,
    len: u64,
    lines: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WindowSpec {
    name: String,
    cwd: String,
    env: Vec<(String, String)>,
    shell: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfo {
    pub window_id: String,
    pub pane_id: String,
    pub session: String,
    pub name: String,
    pub cwd: String,
    pub shell: String,
    pub command: String,
    pub running: bool,
    pub pid: u32,
    pub log_path: String,
    #[serde(default)]
    pub started_at_ms: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
enum Request {
    Ping,
    HasSession {
        session: String,
    },
    NewSession {
        session: String,
        window: WindowSpec,
    },
    NewWindow {
        session: String,
        window: WindowSpec,
    },
    ListWindows {
        session: String,
    },
    GetWindow {
        pane_id: String,
    },
    StartService {
        pane_id: String,
        cwd: String,
        cmd: String,
        tracked: bool,
        status_path: Option<String>,
    },
    Signal {
        pane_id: String,
        signal: i32,
    },
    Input {
        pane_id: String,
        bytes: Vec<u8>,
    },
    KillWindow {
        window_id: String,
    },
    KillSession {
        session: String,
    },
    SetLogPath {
        pane_id: String,
        path: String,
        #[serde(default)]
        max_bytes: u64,
        #[serde(default = "default_log_max_files")]
        max_files: u32,
    },
    SelectWindow {
        window_id: String,
    },
    GetSelected {
        session: String,
    },
    Shutdown,
}

#[derive(Debug, Serialize, Deserialize)]
enum Response {
    Ok,
    Bool(bool),
    Ids((String, String)),
    Windows(Vec<WindowInfo>),
    Window(Option<WindowInfo>),
    Info(Option<WindowInfo>),
    Error(String),
}

fn path_hash(parts: &[&str]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for part in parts {
        for byte in part.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn namespace_key(socket: Option<&str>) -> &str {
    socket.unwrap_or("default")
}

fn socket_path_for(socket: Option<&str>) -> PathBuf {
    let hash = path_hash(&[namespace_key(socket)]);
    std::env::temp_dir().join(format!("tux-{hash:016x}.sock"))
}

fn state_dir_for(socket: Option<&str>) -> PathBuf {
    let hash = path_hash(&[namespace_key(socket)]);
    std::env::temp_dir().join(format!("tux-{hash:016x}.d"))
}

fn sanitize_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn active_inproc() -> &'static Mutex<HashSet<PathBuf>> {
    static SET: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

impl Backend {
    pub fn new(socket: Option<String>) -> Self {
        Self {
            socket,
            capture_cache: Arc::new(Mutex::new(HashMap::new())),
            conn: Arc::new(Mutex::new(None)),
            recorded: None,
        }
    }

    /// Backend that records what the app would send and returns synthetic
    /// success responses, so logic tests never touch tmux or a supervisor.
    pub fn recording() -> Self {
        Self {
            socket: None,
            capture_cache: Arc::new(Mutex::new(HashMap::new())),
            conn: Arc::new(Mutex::new(None)),
            recorded: Some(Arc::new(Mutex::new(Vec::new()))),
        }
    }

    pub fn recorded(&self) -> Vec<String> {
        self.recorded
            .as_ref()
            .map(|r| r.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .unwrap_or_default()
    }

    fn is_recording(&self) -> bool {
        self.recorded.is_some()
    }

    fn record(&self, entry: impl Into<String>) -> bool {
        if let Some(r) = &self.recorded {
            r.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(entry.into());
            true
        } else {
            false
        }
    }

    fn record_request(&self, req: &Request) -> bool {
        match serde_json::to_string(req) {
            Ok(json) => self.record(json),
            Err(_) => self.is_recording(),
        }
    }

    fn connect_conn(&self) -> Result<Conn> {
        let stream = self.connect()?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        let writer = stream.try_clone()?;
        Ok(Conn {
            reader: BufReader::new(stream),
            writer,
        })
    }

    fn clear_capture_cache(&self, pane_id: Option<&str>) {
        let mut cache = self.capture_cache.lock().unwrap_or_else(|e| e.into_inner());
        match pane_id {
            Some(id) => {
                cache.remove(id);
            }
            None => cache.clear(),
        }
    }

    fn socket_path(&self) -> PathBuf {
        socket_path_for(self.socket.as_deref())
    }

    fn state_dir(&self) -> PathBuf {
        state_dir_for(self.socket.as_deref())
    }

    fn connect(&self) -> std::io::Result<UnixStream> {
        UnixStream::connect(self.socket_path())
    }

    fn send_raw(&self, req: &Request) -> Result<Response> {
        if self.record_request(req) {
            return Ok(Response::Ok);
        }
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut line = serde_json::to_string(req)?;
        line.push('\n');
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 0..2 {
            if guard.is_none() {
                match self.connect_conn() {
                    Ok(c) => *guard = Some(c),
                    Err(e) => return Err(e).context("cannot connect to tux supervisor"),
                }
            }
            let conn = guard.as_mut().expect("connection");
            let send = (|| -> std::io::Result<()> {
                conn.writer.write_all(line.as_bytes())?;
                conn.writer.flush()
            })();
            if let Err(e) = send {
                last_err = Some(e.into());
                *guard = None;
                continue;
            }
            let mut reply = String::new();
            match conn.reader.read_line(&mut reply) {
                Ok(0) => {
                    last_err = Some(anyhow!("tux supervisor closed the connection"));
                    *guard = None;
                    continue;
                }
                Ok(_) => {}
                Err(e) => {
                    last_err = Some(e.into());
                    *guard = None;
                    continue;
                }
            }
            let resp: Response = match serde_json::from_str(&reply) {
                Ok(r) => r,
                Err(e) => {
                    last_err = Some(e.into());
                    *guard = None;
                    continue;
                }
            };
            if attempt >= 1 {
                // Keep the compiler from treating attempt as unused in success path.
            }
            return match resp {
                Response::Error(e) => bail!(e),
                other => Ok(other),
            };
        }
        Err(last_err.unwrap_or_else(|| anyhow!("tux supervisor request failed")))
    }

    fn request(&self, req: &Request) -> Result<Response> {
        self.send_raw(req)
    }

    fn mutation(&self, req: &Request) -> Result<Response> {
        if self.record_request(req) {
            return Ok(Response::Ok);
        }
        self.ensure_supervisor()?;
        self.send_raw(req)
    }

    fn ensure_supervisor(&self) -> Result<()> {
        if self.connect().is_ok() {
            return Ok(());
        }
        let sock = self.socket_path();
        let _ = fs::remove_file(&sock);
        let _ = fs::remove_dir_all(self.state_dir());
        let exe = std::env::current_exe().context("cannot resolve tux executable")?;
        let is_bin = exe
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n == "tux" || n == "tux.exe")
            .unwrap_or(false);
        if is_bin {
            let mut cmd = Command::new(&exe);
            cmd.arg("__supervise")
                .arg(self.socket.clone().unwrap_or_default())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let mut child = cmd.spawn().context("cannot start tux supervisor")?;
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        } else {
            let mut active = active_inproc().lock().unwrap_or_else(|e| e.into_inner());
            if !active.contains(&sock) {
                active.insert(sock.clone());
                let socket = self.socket.clone();
                let sock2 = sock.clone();
                std::thread::spawn(move || {
                    let _ = run_supervisor(socket);
                    let mut active = active_inproc().lock().unwrap_or_else(|e| e.into_inner());
                    active.remove(&sock2);
                });
            }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.connect().is_ok() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        bail!("timed out waiting for tux supervisor")
    }

    pub fn shutdown(&self) -> Result<()> {
        if !self.socket_path().exists() {
            return Ok(());
        }
        let _ = self.send_raw(&Request::Shutdown);
        Ok(())
    }

    pub fn version_warning(&self) -> Result<Option<String>> {
        Ok(None)
    }

    /// Ask every tux supervisor in the temp directory to stop all its sessions
    /// and exit. Returns how many supervisors acknowledged the shutdown.
    pub fn shutdown_all_supervisors() -> usize {
        shutdown_all_in(&std::env::temp_dir())
    }

    pub fn has_session(&self, session: &str) -> Result<bool> {
        if self.is_recording() {
            self.record(format!("has_session:{session}"));
            return Ok(true);
        }
        if !self.socket_path().exists() {
            return Ok(false);
        }
        match self.send_raw(&Request::HasSession {
            session: session.to_string(),
        }) {
            Ok(Response::Bool(v)) => Ok(v),
            Ok(_) => bail!("unexpected supervisor response"),
            Err(_) => Ok(false),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_session(
        &self,
        session: &str,
        name: &str,
        cwd: &str,
        _cols: u16,
        _rows: u16,
        env: &[(String, String)],
        shell: Option<&str>,
    ) -> Result<(String, String)> {
        let resp = self.mutation(&Request::NewSession {
            session: session.to_string(),
            window: WindowSpec {
                name: name.to_string(),
                cwd: cwd.to_string(),
                env: env.to_vec(),
                shell: shell.map(str::to_string),
            },
        })?;
        if self.is_recording() {
            return Ok((format!("@rec-{name}"), format!("%rec-{name}")));
        }
        match resp {
            Response::Ids(ids) => Ok(ids),
            _ => bail!("unexpected supervisor response"),
        }
    }

    pub fn new_window(
        &self,
        session: &str,
        name: &str,
        cwd: &str,
        env: &[(String, String)],
        shell: Option<&str>,
    ) -> Result<(String, String)> {
        let resp = self.mutation(&Request::NewWindow {
            session: session.to_string(),
            window: WindowSpec {
                name: name.to_string(),
                cwd: cwd.to_string(),
                env: env.to_vec(),
                shell: shell.map(str::to_string),
            },
        })?;
        if self.is_recording() {
            return Ok((format!("@rec-{name}"), format!("%rec-{name}")));
        }
        match resp {
            Response::Ids(ids) => Ok(ids),
            _ => bail!("unexpected supervisor response"),
        }
    }

    pub fn list_windows(&self, session: &str) -> Result<Vec<WindowInfo>> {
        if self.is_recording() {
            self.record(format!("list_windows:{session}"));
            return Ok(Vec::new());
        }
        match self.request(&Request::ListWindows {
            session: session.to_string(),
        })? {
            Response::Windows(w) => Ok(w),
            _ => bail!("unexpected supervisor response"),
        }
    }

    fn get_window(&self, pane_id: &str) -> Result<Option<WindowInfo>> {
        if self.is_recording() {
            self.record(format!("get_window:{pane_id}"));
            return Ok(None);
        }
        match self.request(&Request::GetWindow {
            pane_id: pane_id.to_string(),
        })? {
            Response::Window(w) | Response::Info(w) => Ok(w),
            _ => bail!("unexpected supervisor response"),
        }
    }

    pub fn list_panes(&self, session: &str) -> Result<Vec<PaneObs>> {
        let windows = self.list_windows(session)?;
        Ok(windows
            .into_iter()
            .map(|w| PaneObs {
                pane_id: w.pane_id,
                window_id: w.window_id,
                window_name: w.name,
                pid: w.pid,
                dead: false,
                command: w.command,
                shell_in_foreground: Some(!w.running),
            })
            .collect())
    }

    pub fn ps_foreground(&self, pids: &[u32]) -> Option<std::collections::HashMap<u32, bool>> {
        let pids: Vec<u32> = pids.iter().copied().filter(|p| *p > 0).collect();
        if pids.is_empty() {
            return Some(std::collections::HashMap::new());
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
        self.list_panes(session)
    }

    pub fn pane_usage(&self, panes: &[PaneObs]) -> Option<HashMap<String, PaneUsage>> {
        let live: Vec<&PaneObs> = panes.iter().filter(|p| !p.dead && p.pid > 0).collect();
        if live.is_empty() {
            return Some(HashMap::new());
        }
        let procs = read_proc_stats();
        if procs.is_empty() {
            return None;
        }
        let clk = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
        let page_kb = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64 / 1024;
        let uptime = fs::read_to_string("/proc/uptime")
            .ok()
            .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
            .unwrap_or(1.0);
        let mut sums: HashMap<u32, (f64, u64)> = HashMap::new();
        for p in procs.values() {
            let elapsed = (uptime - (p.start_ticks as f64 / clk)).max(0.01);
            let cpu = (p.ticks as f64 / clk) / elapsed * 100.0;
            let entry = sums.entry(p.pgid).or_insert((0.0, 0));
            entry.0 += cpu;
            entry.1 += p.rss_pages.saturating_mul(page_kb);
        }
        let mut usage = HashMap::new();
        for p in live {
            let pgid = procs
                .get(&p.pid)
                .map(|st| if st.tpgid > 0 { st.tpgid } else { p.pid })
                .unwrap_or(p.pid);
            if let Some(&(cpu, rss)) = sums.get(&pgid) {
                usage.insert(
                    p.pane_id.clone(),
                    PaneUsage {
                        cpu_pct: cpu as f32,
                        rss_kb: rss,
                    },
                );
            }
        }
        Some(usage)
    }

    pub fn capture_pane(&self, pane_id: &str, lines: usize) -> Result<CapturePane> {
        let Some(info) = self.get_window(pane_id)? else {
            bail!("pane not found: {pane_id}");
        };
        let bytes = fs::read(&info.log_path).unwrap_or_default();
        let history_size = bytes.iter().filter(|b| **b == b'\n').count();
        let bytes = sanitize_capture(&tail_lines(&bytes, lines));
        Ok(CapturePane {
            bytes,
            history_size,
            cursor: None,
        })
    }

    pub fn capture_pane_cached(
        &self,
        pane_id: &str,
        lines: usize,
        force: bool,
    ) -> Result<Option<CapturePane>> {
        let cached = {
            let cache = self.capture_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.get(pane_id).cloned()
        };
        let log_path = match cached {
            Some(entry) => {
                if !force && entry.lines == lines {
                    let current_len = fs::metadata(&entry.log_path).map(|m| m.len()).unwrap_or(0);
                    if current_len == entry.len {
                        return Ok(None);
                    }
                }
                entry.log_path
            }
            None => {
                let Some(info) = self.get_window(pane_id)? else {
                    bail!("pane not found: {pane_id}");
                };
                info.log_path
            }
        };
        let len = fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
        let raw = fs::read(&log_path).unwrap_or_default();
        let history_size = raw.iter().filter(|b| **b == b'\n').count();
        let bytes = sanitize_capture(&tail_lines(&raw, lines));
        {
            let mut cache = self.capture_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.insert(
                pane_id.to_string(),
                CaptureCacheEntry {
                    log_path,
                    len,
                    lines,
                },
            );
        }
        Ok(Some(CapturePane {
            bytes,
            history_size,
            cursor: None,
        }))
    }

    pub fn pane_current_path(&self, pane_id: &str) -> Result<String> {
        self.get_window(pane_id)?
            .map(|w| w.cwd)
            .ok_or_else(|| anyhow!("pane not found: {pane_id}"))
    }

    pub fn pane_current_command(&self, pane_id: &str) -> Result<String> {
        self.get_window(pane_id)?
            .map(|w| w.command)
            .ok_or_else(|| anyhow!("pane not found: {pane_id}"))
    }

    pub fn default_shell(&self) -> Option<String> {
        std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| Some("/bin/sh".to_string()))
    }

    pub fn send_literal(&self, pane_id: &str, text: &str) -> Result<()> {
        self.record(format!("send_literal:{pane_id}:{text}"));
        self.mutation(&Request::Input {
            pane_id: pane_id.to_string(),
            bytes: text.as_bytes().to_vec(),
        })?;
        Ok(())
    }

    pub fn send_key(&self, pane_id: &str, key: &str) -> Result<()> {
        self.record(format!("send_key:{pane_id}:{key}"));
        if key == "C-c" {
            self.request(&Request::Input {
                pane_id: pane_id.to_string(),
                bytes: vec![0x03],
            })?;
            return Ok(());
        }
        let bytes: Vec<u8> = match key {
            "Enter" => b"\n".to_vec(),
            "BSpace" => vec![0x7f],
            "Tab" => vec![b'\t'],
            "Up" => b"\x1b[A".to_vec(),
            "Down" => b"\x1b[B".to_vec(),
            "Right" => b"\x1b[C".to_vec(),
            "Left" => b"\x1b[D".to_vec(),
            "Home" => b"\x1b[H".to_vec(),
            "End" => b"\x1b[F".to_vec(),
            "PageUp" => b"\x1b[5~".to_vec(),
            "PageDown" => b"\x1b[6~".to_vec(),
            "DC" => b"\x1b[3~".to_vec(),
            _ => {
                if let Some(rest) = key.strip_prefix("C-") {
                    let mut chars = rest.chars();
                    if let (Some(c), None) = (chars.next(), chars.next()) {
                        let c = c.to_ascii_lowercase() as u8;
                        if c.is_ascii_lowercase() {
                            vec![c & 0x1f]
                        } else {
                            bail!("unsupported key: {key}");
                        }
                    } else {
                        bail!("unsupported key: {key}");
                    }
                } else if key.len() == 1 {
                    key.as_bytes().to_vec()
                } else {
                    bail!("unsupported key: {key}");
                }
            }
        };
        self.mutation(&Request::Input {
            pane_id: pane_id.to_string(),
            bytes,
        })?;
        Ok(())
    }

    pub fn send_line(&self, pane_id: &str, text: &str) -> Result<()> {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(b'\n');
        self.mutation(&Request::Input {
            pane_id: pane_id.to_string(),
            bytes,
        })?;
        Ok(())
    }

    pub fn set_option(&self, _session: &str, _name: &str, _value: &str) -> Result<()> {
        Ok(())
    }

    pub fn list_keys(&self, _table: &str, _key: &str) -> Option<String> {
        None
    }

    pub fn check_detach_key(&self, _key: &str) -> Result<()> {
        Ok(())
    }

    pub fn bind_detach_key(&self, _key: &str) -> Result<()> {
        Ok(())
    }

    pub fn configure_session(&self, _session: &str, _detach_key: &str) -> Result<()> {
        Ok(())
    }

    pub fn bind_window_keys(&self, windows: &[Option<String>], detach_key: &str) {
        self.record(format!("bind_window_keys:{}:{detach_key}", windows.len()));
    }

    pub fn resize_window(&self, window_id: &str, cols: u16, rows: u16) -> Result<()> {
        self.record(format!("resize_window:{window_id}:{cols}x{rows}"));
        Ok(())
    }

    pub fn resize_window_auto(&self, window_id: &str) -> Result<()> {
        self.record(format!("resize_window_auto:{window_id}"));
        Ok(())
    }

    pub fn select_window(&self, window_id: &str) -> Result<()> {
        self.mutation(&Request::SelectWindow {
            window_id: window_id.to_string(),
        })?;
        Ok(())
    }

    pub fn kill_window(&self, window_id: &str) -> Result<()> {
        if !self.is_recording() && !self.socket_path().exists() {
            return Ok(());
        }
        self.request(&Request::KillWindow {
            window_id: window_id.to_string(),
        })?;
        self.clear_capture_cache(None);
        Ok(())
    }

    pub fn ensure_log_pipe(
        &self,
        pane_id: &str,
        log_path: &Path,
        max_bytes: u64,
        max_files: u32,
    ) -> Result<()> {
        if let Some(parent) = log_path.parent() {
            fs::create_dir_all(parent)?;
        }
        self.mutation(&Request::SetLogPath {
            pane_id: pane_id.to_string(),
            path: log_path.to_string_lossy().into_owned(),
            max_bytes,
            max_files,
        })?;
        self.clear_capture_cache(Some(pane_id));
        Ok(())
    }

    pub fn follow_log(&self, window_id: &str) -> Result<()> {
        let Some(info) = self.get_window(window_id)? else {
            bail!("window not found: {window_id}");
        };
        let path = info.log_path;
        let mut offset = 0u64;
        loop {
            if let Ok(mut f) = fs::File::open(&path) {
                let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                if len < offset {
                    offset = 0;
                }
                if len > offset {
                    f.seek(std::io::SeekFrom::Start(offset))?;
                    let mut buf = Vec::new();
                    f.read_to_end(&mut buf)?;
                    offset += buf.len() as u64;
                    std::io::stdout().write_all(&buf)?;
                    std::io::stdout().flush()?;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn attach(&self, session: &str) -> Result<()> {
        let selected = self.mutation(&Request::GetSelected {
            session: session.to_string(),
        })?;
        let Some(info) = (match selected {
            Response::Window(w) => w,
            _ => None,
        }) else {
            bail!("no selected service in session {session:?}");
        };
        self.follow_log(&info.window_id)
    }

    pub fn kill_session(&self, session: &str) -> Result<()> {
        if !self.is_recording() && !self.socket_path().exists() {
            return Ok(());
        }
        match self.send_raw(&Request::KillSession {
            session: session.to_string(),
        }) {
            Ok(_) => {
                self.clear_capture_cache(None);
                Ok(())
            }
            Err(e) if e.to_string().contains("cannot connect") => Ok(()),
            Err(e) => Err(e),
        }
    }
}

fn shutdown_all_in(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut count = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !(name.starts_with("tux-") && name.ends_with(".sock")) {
            continue;
        }
        let Ok(mut stream) = UnixStream::connect(&path) else {
            // Stale socket from a supervisor that is already gone.
            let _ = fs::remove_file(&path);
            let stem = name.trim_end_matches(".sock");
            let _ = fs::remove_dir_all(dir.join(format!("{stem}.d")));
            let _ = fs::remove_file(dir.join(format!("{stem}.rc")));
            continue;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let Ok(mut line) = serde_json::to_string(&Request::Shutdown) else {
            continue;
        };
        line.push('\n');
        if stream.write_all(line.as_bytes()).is_ok() && stream.flush().is_ok() {
            let mut reader = BufReader::new(stream);
            let mut response = String::new();
            if reader.read_line(&mut response).is_ok() {
                count += 1;
            }
        }
    }
    count
}

fn tail_lines(bytes: &[u8], lines: usize) -> Vec<u8> {
    if lines == 0 || bytes.is_empty() {
        return Vec::new();
    }
    let mut seen = 0usize;
    let mut start = 0usize;
    let mut idx = bytes.len();
    while idx > 0 {
        idx -= 1;
        if bytes[idx] == b'\n' && idx + 1 < bytes.len() {
            seen += 1;
            if seen == lines {
                start = idx + 1;
                break;
            }
        }
    }
    bytes[start..].to_vec()
}

struct ManagedProc {
    child: Child,
    pgid: i32,
    start_ticks: Option<u64>,
    tracked_status: Option<PathBuf>,
    master: fs::File,
    log: fs::File,
    cmd: String,
}

pub struct ManagedWindow {
    window_id: String,
    pane_id: String,
    session: String,
    name: String,
    cwd: String,
    env: Vec<(String, String)>,
    shell: String,
    log_path: String,
    log_max_bytes: u64,
    log_max_files: u32,
    started_at_ms: Option<u64>,
    running: Option<ManagedProc>,
}

impl ManagedWindow {
    fn info(&self) -> WindowInfo {
        let running = self.running.as_ref().map(proc_alive).unwrap_or(false);
        let pid = if running {
            self.running.as_ref().map(|p| p.child.id()).unwrap_or(0)
        } else {
            0
        };
        let command = if running {
            command_label(self.running.as_ref().map(|p| p.cmd.as_str()).unwrap_or(""))
        } else {
            crate::state::basename(&self.shell).to_string()
        };
        WindowInfo {
            window_id: self.window_id.clone(),
            pane_id: self.pane_id.clone(),
            session: self.session.clone(),
            name: self.name.clone(),
            cwd: self.cwd.clone(),
            shell: self.shell.clone(),
            command,
            running,
            pid,
            log_path: self.log_path.clone(),
            started_at_ms: if running { self.started_at_ms } else { None },
        }
    }
}

struct Supervisor {
    socket_path: PathBuf,
    state_dir: PathBuf,
    sessions: HashSet<String>,
    windows: Vec<ManagedWindow>,
    next_id: u64,
    selected: Option<String>,
}

pub fn run_supervisor(socket: Option<String>) -> Result<()> {
    let socket_path = socket_path_for(socket.as_deref());
    let state_dir = state_dir_for(socket.as_deref());
    let _ = fs::remove_file(&socket_path);
    fs::create_dir_all(&state_dir)?;
    let listener = UnixListener::bind(&socket_path)
        .with_context(|| format!("cannot bind {}", socket_path.display()))?;
    listener.set_nonblocking(true)?;
    let mut sup = Supervisor {
        socket_path: socket_path.clone(),
        state_dir,
        sessions: HashSet::new(),
        windows: Vec::new(),
        next_id: 1,
        selected: None,
    };
    let mut clients: Vec<UnixStream> = Vec::new();
    let mut empty_since = Instant::now();
    loop {
        sup.reap();
        sup.pump();
        let client_count = clients.len();
        let mut fds = Vec::with_capacity(1 + client_count + sup.windows.len());
        fds.push(libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        for c in &clients {
            fds.push(libc::pollfd {
                fd: c.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let pty_start = 1 + client_count;
        for w in &sup.windows {
            if let Some(p) = &w.running {
                fds.push(libc::pollfd {
                    fd: p.master.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 100) };
        let mut shutdown_requested = false;
        if rc > 0 {
            if fds[0].revents & libc::POLLIN != 0 {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        clients.push(stream);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => break,
                }
            }
            let mut remove = Vec::new();
            for i in 0..client_count {
                let revents = fds[1 + i].revents;
                if revents == 0 {
                    continue;
                }
                if revents & libc::POLLIN != 0 {
                    match read_request(&clients[i]) {
                        Ok(req) => {
                            let (resp, shutdown) = sup.handle(req);
                            if write_response(&mut clients[i], &resp).is_err() {
                                remove.push(i);
                            }
                            if shutdown {
                                shutdown_requested = true;
                                break;
                            }
                        }
                        Err(_) => remove.push(i),
                    }
                } else if revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    remove.push(i);
                }
            }
            for i in remove.into_iter().rev() {
                clients.remove(i);
            }
            if shutdown_requested {
                break;
            }
            if fds
                .iter()
                .skip(pty_start)
                .any(|fd| fd.revents & libc::POLLIN != 0)
            {
                sup.pump();
            }
        }
        sup.reap();
        if sup.sessions.is_empty() && empty_since.elapsed() > Duration::from_secs(5) {
            break;
        } else if !sup.sessions.is_empty() {
            empty_since = Instant::now();
        }
    }
    sup.stop_all();
    let _ = fs::remove_file(&sup.socket_path);
    let _ = fs::remove_dir_all(&sup.state_dir);
    Ok(())
}

fn read_request(stream: &UnixStream) -> Result<Request> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if line.is_empty() {
        bail!("empty request");
    }
    Ok(serde_json::from_str(&line)?)
}

fn write_response(stream: &mut UnixStream, resp: &Response) -> Result<()> {
    let mut line = serde_json::to_string(resp)?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.flush()?;
    Ok(())
}

impl Supervisor {
    fn reap(&mut self) {
        for w in &mut self.windows {
            let outcome = if let Some(p) = w.running.as_mut() {
                pump_proc(p);
                match p.child.try_wait() {
                    Ok(Some(status)) => {
                        pump_proc(p);
                        let code = status
                            .code()
                            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
                        if let Some(path) = &p.tracked_status {
                            if !path.exists() {
                                let _ = fs::write(path, format!("{code}\n"));
                            }
                        }
                        Some(())
                    }
                    _ => None,
                }
            } else {
                None
            };
            if outcome.is_some() {
                w.running = None;
                w.started_at_ms = None;
            }
        }
    }

    fn pump(&mut self) {
        for w in &mut self.windows {
            if let Some(p) = w.running.as_mut() {
                pump_proc(p);
            }
        }
    }

    fn find_pane_mut(&mut self, pane_id: &str) -> Option<&mut ManagedWindow> {
        self.windows.iter_mut().find(|w| w.pane_id == pane_id)
    }

    fn handle(&mut self, req: Request) -> (Response, bool) {
        self.reap();
        self.pump();
        match req {
            Request::Ping => (Response::Ok, false),
            Request::HasSession { session } => {
                (Response::Bool(self.sessions.contains(&session)), false)
            }
            Request::NewSession { session, window } => {
                if self.sessions.contains(&session) {
                    return (Response::Error("session already exists".into()), false);
                }
                self.sessions.insert(session.clone());
                let ids = self.add_window(session, window);
                (Response::Ids(ids), false)
            }
            Request::NewWindow { session, window } => {
                if !self.sessions.contains(&session) {
                    return (Response::Error("session not found".into()), false);
                }
                let ids = self.add_window(session, window);
                (Response::Ids(ids), false)
            }
            Request::ListWindows { session } => {
                if !self.sessions.contains(&session) {
                    return (Response::Error("session not found".into()), false);
                }
                let windows = self
                    .windows
                    .iter()
                    .filter(|w| w.session == session)
                    .map(ManagedWindow::info)
                    .collect();
                (Response::Windows(windows), false)
            }
            Request::GetWindow { pane_id } => {
                let info = self
                    .windows
                    .iter()
                    .find(|w| w.pane_id == pane_id)
                    .map(ManagedWindow::info);
                (Response::Window(info), false)
            }
            Request::StartService {
                pane_id,
                cwd,
                cmd,
                tracked,
                status_path,
            } => {
                let Some(w) = self.find_pane_mut(&pane_id) else {
                    return (Response::Error(format!("pane not found: {pane_id}")), false);
                };
                if w.running.as_ref().map(proc_alive).unwrap_or(false) {
                    return (Response::Error("already running".into()), false);
                }
                w.running = None;
                w.started_at_ms = None;
                w.cwd = cwd;
                match spawn_service(w, &cmd, tracked, status_path.map(PathBuf::from)) {
                    Ok(()) => (Response::Ok, false),
                    Err(e) => (Response::Error(e.to_string()), false),
                }
            }
            Request::Signal { pane_id, signal } => {
                let Some(w) = self.find_pane_mut(&pane_id) else {
                    return (Response::Error(format!("pane not found: {pane_id}")), false);
                };
                let Some(p) = w.running.as_ref() else {
                    return (Response::Error("service is not running".into()), false);
                };
                let rc = unsafe { libc::kill(-p.pgid, signal) };
                if rc != 0 {
                    let err = std::io::Error::last_os_error();
                    return (Response::Error(format!("signal failed: {err}")), false);
                }
                (Response::Ok, false)
            }
            Request::Input { pane_id, bytes } => {
                let Some(w) = self.find_pane_mut(&pane_id) else {
                    return (Response::Error(format!("pane not found: {pane_id}")), false);
                };
                let Some(p) = w.running.as_ref() else {
                    return (Response::Error("service is not running".into()), false);
                };
                match write_master(&p.master, &bytes) {
                    Ok(()) => (Response::Ok, false),
                    Err(e) => (Response::Error(format!("input failed: {e}")), false),
                }
            }
            Request::KillWindow { window_id } => {
                let Some(idx) = self.windows.iter().position(|w| w.window_id == window_id) else {
                    return (Response::Ok, false);
                };
                let mut w = self.windows.remove(idx);
                stop_window(&mut w);
                (Response::Ok, false)
            }
            Request::KillSession { session } => {
                let mut kept = Vec::new();
                let mut removed = Vec::new();
                for w in self.windows.drain(..) {
                    if w.session == session {
                        removed.push(w);
                    } else {
                        kept.push(w);
                    }
                }
                self.windows = kept;
                for mut w in removed {
                    stop_window(&mut w);
                }
                self.sessions.remove(&session);
                if self
                    .selected
                    .as_deref()
                    .map(|s| s == session)
                    .unwrap_or(false)
                {
                    self.selected = None;
                }
                let shutdown = self.sessions.is_empty();
                (Response::Ok, shutdown)
            }
            Request::SetLogPath {
                pane_id,
                path,
                max_bytes,
                max_files,
            } => {
                let Some(w) = self.find_pane_mut(&pane_id) else {
                    return (Response::Error(format!("pane not found: {pane_id}")), false);
                };
                if let Some(parent) = Path::new(&path).parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if w.running.is_none() && w.log_path != path && Path::new(&w.log_path).exists() {
                    let _ = fs::copy(&w.log_path, &path);
                }
                w.log_path = path;
                w.log_max_bytes = max_bytes;
                w.log_max_files = max_files;
                (Response::Ok, false)
            }
            Request::SelectWindow { window_id } => {
                if self.windows.iter().any(|w| w.window_id == window_id) {
                    self.selected = Some(window_id);
                    (Response::Ok, false)
                } else {
                    (
                        Response::Error(format!("window not found: {window_id}")),
                        false,
                    )
                }
            }
            Request::GetSelected { session } => {
                let info = self
                    .selected
                    .as_ref()
                    .and_then(|id| self.windows.iter().find(|w| &w.window_id == id))
                    .filter(|w| w.session == session)
                    .or_else(|| self.windows.iter().find(|w| w.session == session))
                    .map(ManagedWindow::info);
                (Response::Window(info), false)
            }
            Request::Shutdown => {
                let windows: Vec<ManagedWindow> = std::mem::take(&mut self.windows);
                for mut w in windows {
                    stop_window(&mut w);
                }
                self.sessions.clear();
                (Response::Ok, true)
            }
        }
    }

    fn add_window(&mut self, session: String, spec: WindowSpec) -> (String, String) {
        let id = self.next_id;
        self.next_id += 1;
        let window_id = format!("@{id}");
        let pane_id = format!("%{id}");
        let shell = spec
            .shell
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| std::env::var("SHELL").ok())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "/bin/sh".to_string());
        let log_path = self
            .state_dir
            .join("logs")
            .join(sanitize_name(&session))
            .join(format!(
                "{}-{}.log",
                sanitize_name(&spec.name),
                pane_id.trim_start_matches('%')
            ));
        if let Some(parent) = log_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let window = ManagedWindow {
            window_id: window_id.clone(),
            pane_id: pane_id.clone(),
            session,
            name: spec.name,
            cwd: spec.cwd,
            env: spec.env,
            shell,
            log_path: log_path.to_string_lossy().into_owned(),
            log_max_bytes: 0,
            log_max_files: default_log_max_files(),
            started_at_ms: None,
            running: None,
        };
        self.windows.push(window);
        (window_id, pane_id)
    }

    fn stop_all(&mut self) {
        let windows: Vec<ManagedWindow> = std::mem::take(&mut self.windows);
        for mut w in windows {
            stop_window(&mut w);
        }
        self.sessions.clear();
    }
}

fn stop_window(w: &mut ManagedWindow) {
    w.started_at_ms = None;
    if let Some(mut p) = w.running.take() {
        pump_proc(&mut p);
        let _ = unsafe { libc::kill(-p.pgid, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = p.child.try_wait() {
                break;
            }
            pump_proc(&mut p);
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = p.child.kill();
        let _ = p.child.wait();
    }
}

fn pump_proc(p: &mut ManagedProc) {
    let fd = p.master.as_raw_fd();
    let mut buf = [0u8; 8192];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n > 0 {
            if p.log.write_all(&buf[..n as usize]).is_err() {
                break;
            }
        } else if n == 0 {
            break;
        } else {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
    }
}

fn write_master(file: &fs::File, bytes: &[u8]) -> std::io::Result<()> {
    let mut rest = bytes;
    while !rest.is_empty() {
        let n = unsafe {
            libc::write(
                file.as_raw_fd(),
                rest.as_ptr() as *const libc::c_void,
                rest.len(),
            )
        };
        if n > 0 {
            rest = &rest[n as usize..];
        } else if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "write zero",
            ));
        } else {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }
    Ok(())
}

fn sanitize_capture(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                let start = i;
                let mut j = i + 2;
                while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                    j += 1;
                }
                if j < bytes.len() {
                    if bytes[j] == b'm' {
                        out.extend_from_slice(&bytes[start..=j]);
                    }
                    i = j + 1;
                } else {
                    break;
                }
            } else if i + 1 < bytes.len() && bytes[i + 1] == b']' {
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            } else if i + 1 < bytes.len() && matches!(bytes[i + 1], b'(' | b')' | b'*' | b'+') {
                i = (i + 3).min(bytes.len());
            } else {
                i = (i + 2).min(bytes.len());
            }
            continue;
        }
        match b {
            b'\r' => {}
            b'\n' | b'\t' => out.push(b),
            0x00..=0x1f | 0x7f => {}
            _ => out.push(b),
        }
        i += 1;
    }
    out
}

fn pty_slave_path(fd: libc::c_int) -> Option<Vec<u8>> {
    let mut buf = [0 as libc::c_char; 256];
    let rc = unsafe { libc::ttyname_r(fd, buf.as_mut_ptr(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let path = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
    Some(path.to_bytes().to_vec())
}

fn default_log_max_files() -> u32 {
    crate::config::DEFAULT_LOG_MAX_FILES
}

fn log_backup_path(path: &Path, n: u32) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".{n}"));
    PathBuf::from(os)
}

fn rotate_log_if_needed(path: &Path, max_bytes: u64, max_files: u32) -> Result<()> {
    if max_bytes == 0 || max_files == 0 {
        return Ok(());
    }
    let len = match fs::metadata(path) {
        Ok(meta) => meta.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("cannot inspect {}", path.display())),
    };
    if len < max_bytes {
        return Ok(());
    }
    let oldest = log_backup_path(path, max_files);
    match fs::remove_file(&oldest) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("cannot remove {}", oldest.display())),
    }
    for n in (1..max_files).rev() {
        let from = log_backup_path(path, n);
        if from.exists() {
            let to = log_backup_path(path, n + 1);
            fs::rename(&from, &to)
                .with_context(|| format!("cannot rotate {} to {}", from.display(), to.display()))?;
        }
    }
    let first = log_backup_path(path, 1);
    fs::rename(path, &first)
        .with_context(|| format!("cannot rotate {} to {}", path.display(), first.display()))?;
    Ok(())
}

fn ensure_log_boundary(path: &Path, log: &mut fs::File) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if meta.len() == 0 {
        return;
    }
    let Ok(mut f) = fs::File::open(path) else {
        return;
    };
    if f.seek(std::io::SeekFrom::End(-1)).is_ok() {
        let mut last = [0u8; 1];
        if f.read(&mut last).map(|n| n == 1).unwrap_or(false) && last[0] != b'\n' {
            let _ = log.write_all(b"\n");
        }
    }
}

fn spawn_service(
    w: &mut ManagedWindow,
    cmd: &str,
    tracked: bool,
    status_path: Option<PathBuf>,
) -> Result<()> {
    if let Some(parent) = Path::new(&w.log_path).parent() {
        fs::create_dir_all(parent)?;
    }
    rotate_log_if_needed(Path::new(&w.log_path), w.log_max_bytes, w.log_max_files)?;
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&w.log_path)
        .with_context(|| format!("cannot open {}", w.log_path))?;
    ensure_log_boundary(Path::new(&w.log_path), &mut log);
    let mut master_fd: libc::c_int = -1;
    let mut slave_fd: libc::c_int = -1;
    let rc = unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("cannot open pty");
    }
    let ws = libc::winsize {
        ws_row: 50,
        ws_col: 200,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        libc::ioctl(slave_fd, libc::TIOCSWINSZ, &ws);
    }
    let mut termios: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(slave_fd, &mut termios) } == 0 {
        termios.c_oflag &= !libc::OPOST;
        unsafe {
            libc::tcsetattr(slave_fd, libc::TCSANOW, &termios);
        }
    }
    let flags = unsafe { libc::fcntl(master_fd, libc::F_GETFL) };
    if flags >= 0 {
        unsafe {
            libc::fcntl(master_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    let slave_path = pty_slave_path(slave_fd);
    let slave = unsafe { fs::File::from_raw_fd(slave_fd) };
    let stdin = slave.try_clone()?;
    let stdout = slave.try_clone()?;
    let master = unsafe { fs::File::from_raw_fd(master_fd) };
    let shell = w.shell.clone();
    let mut actual_tracked = None;
    let args: Vec<String> = vec!["-c".into(), cmd.to_string()];
    if tracked {
        if let Some(status) = status_path {
            let _ = fs::remove_file(&status);
            actual_tracked = Some(status);
        }
    }
    let mut command = Command::new(&shell);
    command
        .args(&args)
        .current_dir(&w.cwd)
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(slave));
    for (k, v) in &w.env {
        command.env(k, v);
    }
    command.env("TERM", "xterm-256color");
    let slave_cpath = slave_path.and_then(|p| std::ffi::CString::new(p).ok());
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if let Some(path) = &slave_cpath {
                let fd = libc::open(path.as_ptr(), libc::O_RDWR);
                if fd >= 0 {
                    libc::close(fd);
                }
            }
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            Ok(())
        });
    }
    let child = command
        .spawn()
        .with_context(|| format!("cannot start {shell}"))?;
    let pid = child.id();
    let start_ticks = proc_start_ticks(pid);
    w.running = Some(ManagedProc {
        child,
        pgid: pid as i32,
        start_ticks,
        tracked_status: actual_tracked,
        master,
        log,
        cmd: cmd.to_string(),
    });
    w.started_at_ms = Some(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
    );
    Ok(())
}

fn proc_start_ticks(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = stat.rsplit_once(')')?.1;
    let tokens: Vec<&str> = after.split_whitespace().collect();
    tokens.get(19)?.parse().ok()
}

fn proc_alive(p: &ManagedProc) -> bool {
    let pid = p.child.id();
    if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
        if let Some(after) = stat.rsplit_once(')').map(|(_, r)| r) {
            let tokens: Vec<&str> = after.split_whitespace().collect();
            if let Some(state) = tokens.first() {
                if matches!(*state, "Z" | "X" | "x") {
                    return false;
                }
            }
            if let Some(ticks) = p.start_ticks {
                if let Some(now) = tokens.get(19).and_then(|v| v.parse::<u64>().ok()) {
                    if now != ticks {
                        return false;
                    }
                }
            }
            return true;
        }
    }
    let rc = unsafe { libc::kill(pid as i32, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn command_label(cmd: &str) -> String {
    let first = cmd.split_whitespace().next().unwrap_or("");
    let base = crate::state::basename(first);
    if base.is_empty() {
        "sh".to_string()
    } else {
        base.to_string()
    }
}

// ---- reconcile / public helpers ----

struct ProcStat {
    pgid: u32,
    tpgid: u32,
    ticks: u64,
    start_ticks: u64,
    rss_pages: u64,
}

fn read_proc_stats() -> HashMap<u32, ProcStat> {
    let mut out = HashMap::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(rest) = stat.rfind(')').map(|i| &stat[i + 1..]) else {
            continue;
        };
        let fields: Vec<&str> = rest.split_whitespace().collect();
        if fields.len() < 22 {
            continue;
        }
        let pgid = fields[2].parse::<u32>().unwrap_or(0);
        let tpgid_raw = fields[5].parse::<i64>().unwrap_or(-1);
        let utime = fields[11].parse::<u64>().unwrap_or(0);
        let stime = fields[12].parse::<u64>().unwrap_or(0);
        let start_ticks = fields[19].parse::<u64>().unwrap_or(0);
        let rss_pages = fields[21].parse::<u64>().unwrap_or(0);
        out.insert(
            pid,
            ProcStat {
                pgid,
                tpgid: if tpgid_raw > 0 { tpgid_raw as u32 } else { 0 },
                ticks: utime.saturating_add(stime),
                start_ticks,
                rss_pages,
            },
        );
    }
    out
}

#[derive(Debug, Default)]
pub struct Reconcile {
    pub ids: Vec<Option<(String, String)>>,
    pub created: Vec<bool>,
    pub warnings: Vec<String>,
}

pub fn reconcile(backend: &Backend, cfg: &Config) -> Result<Reconcile> {
    backend.check_detach_key(&cfg.detach_key)?;
    let n = cfg.services.len();
    let mut res = Reconcile {
        ids: vec![None; n],
        created: vec![false; n],
        warnings: Vec::new(),
    };
    let exists = backend.has_session(&cfg.session)?;
    if !exists {
        let first = &cfg.services[0];
        let ids = backend.new_session(
            &cfg.session,
            &first.name,
            &first.cwd.to_string_lossy(),
            200,
            50,
            &first.env,
            first.shell.as_deref(),
        )?;
        res.ids[0] = Some(ids);
        res.created[0] = true;
        for (i, svc) in cfg.services.iter().enumerate().skip(1) {
            res.ids[i] = Some(backend.new_window(
                &cfg.session,
                &svc.name,
                &svc.cwd.to_string_lossy(),
                &svc.env,
                svc.shell.as_deref(),
            )?);
            res.created[i] = true;
        }
    } else {
        let windows = backend.list_windows(&cfg.session)?;
        let mut by_name: std::collections::HashMap<&str, Vec<String>> =
            std::collections::HashMap::new();
        for w in &windows {
            by_name
                .entry(w.name.as_str())
                .or_default()
                .push(w.window_id.clone());
        }
        for name in by_name.keys() {
            if cfg.services.iter().any(|s| s.name == *name) && by_name[name].len() > 1 {
                res.warnings.push(format!(
                    "multiple windows named {name:?} exist; using the first"
                ));
            }
        }
        for (i, svc) in cfg.services.iter().enumerate() {
            if let Some(w) = windows.iter().find(|w| w.name == svc.name) {
                res.ids[i] = Some((w.window_id.clone(), w.pane_id.clone()));
            } else {
                res.ids[i] = Some(backend.new_window(
                    &cfg.session,
                    &svc.name,
                    &svc.cwd.to_string_lossy(),
                    &svc.env,
                    svc.shell.as_deref(),
                )?);
                res.created[i] = true;
            }
        }
    }
    if let Some(log_dir) = &cfg.log_dir {
        for (i, svc) in cfg.services.iter().enumerate() {
            if let Some((_, pane)) = &res.ids[i] {
                let path = service_log_path(log_dir, &cfg.session, &svc.name);
                if let Err(e) =
                    backend.ensure_log_pipe(pane, &path, cfg.log_max_bytes, cfg.log_max_files)
                {
                    res.warnings.push(format!("log tee {}: {e}", svc.name));
                }
            }
        }
    }
    backend.configure_session(&cfg.session, &cfg.detach_key)?;
    let windows: Vec<Option<String>> = res
        .ids
        .iter()
        .map(|ids| ids.as_ref().map(|(w, _)| w.clone()))
        .collect();
    backend.bind_window_keys(&windows, &cfg.detach_key);
    Ok(res)
}

pub fn ensure_window(
    backend: &Backend,
    session: &str,
    svc: &ServiceCfg,
    detach_key: &str,
) -> Result<(String, String)> {
    backend.check_detach_key(detach_key)?;
    let cwd = svc.cwd.to_string_lossy();
    let ids = if !backend.has_session(session)? {
        backend.new_session(
            session,
            &svc.name,
            &cwd,
            200,
            50,
            &svc.env,
            svc.shell.as_deref(),
        )?
    } else {
        backend.new_window(session, &svc.name, &cwd, &svc.env, svc.shell.as_deref())?
    };
    backend.configure_session(session, detach_key)?;
    Ok(ids)
}

/// Per-service file written by the tracked command wrapper with its exit code.
pub fn exit_status_path(backend: &Backend, session: &str, service: &str) -> PathBuf {
    let socket = backend.socket.as_deref().unwrap_or("default");
    let hash = path_hash(&[socket, session, service]);
    std::env::temp_dir().join(format!("tux-{hash:016x}.rc"))
}

pub fn read_exit_status(path: &Path) -> Option<i32> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
}

pub fn clear_exit_status(backend: &Backend, session: &str, service: &str) {
    let status = exit_status_path(backend, session, service);
    let _ = std::fs::remove_file(&status);
    let _ = std::fs::remove_file(status.with_extension("sh"));
    let _ = std::fs::remove_file(status.with_extension("fish"));
}

pub fn service_log_path(log_dir: &Path, session: &str, service: &str) -> PathBuf {
    log_dir.join(session).join(format!("{service}.log"))
}

/// Start a service in its pane without exit-code tracking.
pub fn start_service(backend: &Backend, cwd: &str, cmd: &str, pane_id: &str) -> Result<()> {
    backend.mutation(&Request::StartService {
        pane_id: pane_id.to_string(),
        cwd: cwd.to_string(),
        cmd: cmd.to_string(),
        tracked: false,
        status_path: None,
    })?;
    Ok(())
}

/// Start a service through a per-service wrapper that records its exit code.
pub fn start_tracked_service(
    backend: &Backend,
    session: &str,
    service: &str,
    cwd: &str,
    cmd: &str,
    pane_id: &str,
) -> Result<()> {
    let status_path = exit_status_path(backend, session, service);
    let _ = fs::remove_file(&status_path);
    backend.mutation(&Request::StartService {
        pane_id: pane_id.to_string(),
        cwd: cwd.to_string(),
        cmd: cmd.to_string(),
        tracked: true,
        status_path: Some(status_path.to_string_lossy().into_owned()),
    })?;
    Ok(())
}

/// Parse `ps -o pid=,pgid=,tpgid= -p ...` output.
/// Returns pid -> (tpgid == pgid) for rows with a usable tpgid.
pub fn parse_ps(output: &str) -> std::collections::HashMap<u32, bool> {
    let mut map = std::collections::HashMap::new();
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

/// Parse `list-panes` output (kept for compatibility with existing tests).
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semicolon_escaping_preserves_non_trailing_semicolons() {
        assert_eq!(escape_cmd("echo hi; sleep 1"), "echo hi; sleep 1");
        assert_eq!(escape_cmd("echo hi;"), "echo hi\\;");
    }

    #[test]
    fn cd_quoting_handles_plain_paths() {
        assert_eq!(cd_line("/tmp/svc"), "cd '/tmp/svc'");
    }

    #[test]
    fn status_hint_formats_keys() {
        assert_eq!(status_hint("C-q"), "Ctrl+q: back to tux");
        assert_eq!(status_hint("M-x"), "Alt+x: back to tux");
        assert_eq!(status_hint("F5"), "F5: back to tux");
    }

    #[test]
    fn exit_status_path_is_deterministic_and_scoped() {
        let a = Backend::new(Some("one".into()));
        let b = Backend::new(Some("two".into()));
        let p1 = exit_status_path(&a, "s", "svc");
        let p2 = exit_status_path(&a, "s", "svc");
        let p3 = exit_status_path(&b, "s", "svc");
        let p4 = exit_status_path(&a, "s", "other");
        assert_eq!(p1, p2);
        assert_ne!(p1, p3);
        assert_ne!(p1, p4);
        assert_eq!(p1.parent(), Some(std::env::temp_dir().as_path()));
        let name = p1.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("tux-") && name.ends_with(".rc"), "{name}");
    }

    #[test]
    fn parses_ps_and_list_panes() {
        let ps = parse_ps("10 10 10\n11 11 0\nbad row\n");
        assert_eq!(ps.get(&10), Some(&true));
        assert_eq!(ps.get(&11), None);
        let panes = parse_list_panes("%1|@1|alpha|123|0|sleep 30\n");
        assert_eq!(panes.len(), 1);
        assert_eq!(panes[0].pane_id, "%1");
        assert_eq!(panes[0].window_id, "@1");
        assert_eq!(panes[0].window_name, "alpha");
        assert_eq!(panes[0].pid, 123);
        assert!(!panes[0].dead);
        assert_eq!(panes[0].command, "sleep 30");
    }

    #[test]
    fn shutdown_all_in_stops_supervisors_and_prunes_stale_sockets() {
        let dir = std::env::temp_dir().join(format!(
            "tux-shut-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("tux-live.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line.trim(), "\"Shutdown\"");
            let mut writer = stream;
            let _ = writer.write_all(b"\"Ok\"\n");
        });
        let stale = dir.join("tux-stale.sock");
        fs::write(&stale, b"").unwrap();
        let stale_dir = dir.join("tux-stale.d");
        fs::create_dir_all(&stale_dir).unwrap();
        let count = shutdown_all_in(&dir);
        server.join().unwrap();
        assert_eq!(count, 1);
        assert!(!stale.exists());
        assert!(!stale_dir.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_rotation_shifts_backups_and_respects_limits() {
        let dir = std::env::temp_dir().join(format!(
            "tux-rotate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("api.log");
        fs::write(&path, "x".repeat(2048)).unwrap();
        fs::write(log_backup_path(&path, 1), "old-1").unwrap();
        fs::write(log_backup_path(&path, 2), "old-2").unwrap();
        rotate_log_if_needed(&path, 1024, 2).unwrap();
        assert_eq!(
            fs::read(log_backup_path(&path, 1)).unwrap(),
            "x".repeat(2048).as_bytes()
        );
        assert_eq!(fs::read(log_backup_path(&path, 2)).unwrap(), b"old-1");
        assert!(!log_backup_path(&path, 3).exists());
        assert!(!path.exists());

        fs::write(&path, "small").unwrap();
        rotate_log_if_needed(&path, 1024, 2).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"small");
        assert_eq!(
            fs::read(log_backup_path(&path, 1)).unwrap(),
            "x".repeat(2048).as_bytes()
        );

        rotate_log_if_needed(&path, 0, 2).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"small");
        let _ = fs::remove_dir_all(&dir);
    }
}
