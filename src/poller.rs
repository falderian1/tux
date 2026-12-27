use crate::backend::{Backend, CursorPos, PaneObs, PaneUsage};
use crate::state::{plain_text_to_text, strip_ansi, trim_trailing_blanks};
use ratatui::text::Text;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub enum PollMsg {
    Panes(Vec<PaneObs>),
    Usage(HashMap<String, PaneUsage>),
    Health(HashMap<String, bool>),
    SessionLost,
    Capture {
        pane_id: String,
        text: Text<'static>,
        lines: usize,
        history_delta: usize,
        cursor: Option<(usize, usize)>,
    },
    CaptureError(String),
    Warning(String),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthTarget {
    pub service: String,
    pub port: u16,
    pub path: Option<String>,
    pub timeout_ms: u64,
    pub expect: Option<String>,
}

pub enum PollCmd {
    Select { window_id: String, pane_id: String },
    Watch { panes: Vec<(String, String)> },
    Resize { cols: u16, rows: u16 },
    Pause(Sender<()>),
    Resume,
    Shutdown,
    CaptureNow,
    HealthConfig(Vec<HealthTarget>),
}

const PANES_INTERVAL: Duration = Duration::from_millis(500);
const CAPTURE_INTERVAL: Duration = Duration::from_millis(200);
const WATCH_INTERVAL: Duration = Duration::from_millis(120);
const USAGE_INTERVAL: Duration = Duration::from_secs(1);

pub fn spawn(
    backend: Backend,
    session: String,
    preview_lines: usize,
    rx_cmd: Receiver<PollCmd>,
    tx_msg: Sender<PollMsg>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut paused = false;
        let mut selected: Option<(String, String)> = None;
        let mut watch: Vec<(String, String)> = Vec::new();
        let mut watch_cursor = 0usize;
        let mut watch_history: HashMap<String, usize> = HashMap::new();
        let mut size: (u16, u16) = (0, 0);

        let mut next_panes = Instant::now();
        let mut next_capture = Instant::now();
        let mut next_watch = Instant::now();
        let mut next_usage = Instant::now();
        let mut next_health = Instant::now();
        let mut health_targets: Vec<HealthTarget> = Vec::new();
        let mut force_capture = true;
        let mut last_pane: Option<String> = None;
        let mut last_bytes: Vec<u8> = Vec::new();
        let mut last_history: usize = 0;
        let mut last_cursor: Option<CursorPos> = None;
        let mut last_capture_error: Option<String> = None;
        let mut session_lost_sent = false;

        loop {
            let now = Instant::now();
            let timeout = if paused {
                Duration::from_millis(100)
            } else {
                let np = next_panes.saturating_duration_since(now);
                let nc = next_capture.saturating_duration_since(now);
                let nw = next_watch.saturating_duration_since(now);
                np.min(nc).min(nw)
            };

            let first = match rx_cmd.recv_timeout(timeout) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            let mut cmds = Vec::new();
            if let Some(c) = first {
                cmds.push(c);
            }
            while let Ok(c) = rx_cmd.try_recv() {
                cmds.push(c);
            }
            let mut shutdown = false;
            for cmd in cmds {
                match cmd {
                    PollCmd::Select { window_id, pane_id } => {
                        selected = Some((window_id, pane_id));
                        force_capture = true;
                        next_capture = Instant::now();
                        last_capture_error = None;
                        session_lost_sent = false;
                        if size.0 > 0 && size.1 > 0 {
                            if let Some((w, _)) = &selected {
                                if let Err(e) = backend.resize_window(w, size.0, size.1) {
                                    let _ = tx_msg.send(PollMsg::Warning(e.to_string()));
                                }
                            }
                        }
                    }
                    PollCmd::Watch { panes } => {
                        watch = panes;
                        watch_cursor = 0;
                        next_watch = Instant::now();
                    }
                    PollCmd::Resize { cols, rows } => {
                        size = (cols, rows);
                        force_capture = true;
                        next_capture = Instant::now();
                        if cols > 0 && rows > 0 {
                            if let Some((w, _)) = &selected {
                                if let Err(e) = backend.resize_window(w, cols, rows) {
                                    let _ = tx_msg.send(PollMsg::Warning(e.to_string()));
                                }
                            }
                        }
                    }
                    PollCmd::Pause(ack) => {
                        paused = true;
                        let _ = ack.send(());
                    }
                    PollCmd::Resume => {
                        paused = false;
                        next_panes = Instant::now();
                        next_capture = Instant::now();
                        next_watch = Instant::now();
                        next_usage = Instant::now();
                        force_capture = true;
                        last_bytes.clear();
                        watch_history.clear();
                        last_pane = None;
                        last_history = 0;
                        last_cursor = None;
                        last_capture_error = None;
                        session_lost_sent = false;
                    }
                    PollCmd::Shutdown => {
                        shutdown = true;
                    }
                    PollCmd::CaptureNow => {
                        next_capture = Instant::now();
                        force_capture = true;
                    }
                    PollCmd::HealthConfig(targets) => {
                        health_targets = targets;
                        next_health = Instant::now();
                    }
                }
            }
            if shutdown {
                break;
            }
            if paused {
                continue;
            }

            let now = Instant::now();
            if now >= next_panes {
                next_panes = now + PANES_INTERVAL;
                match backend.poll_panes(&session) {
                    Ok(panes) => {
                        session_lost_sent = false;
                        if now >= next_usage {
                            next_usage = now + USAGE_INTERVAL;
                            if let Some(usage) = backend.pane_usage(&panes) {
                                let _ = tx_msg.send(PollMsg::Usage(usage));
                            }
                        }
                        if !health_targets.is_empty() && now >= next_health {
                            next_health = now + USAGE_INTERVAL;
                            let mut health = HashMap::new();
                            for target in &health_targets {
                                let present = panes
                                    .iter()
                                    .any(|p| !p.dead && p.window_name == target.service);
                                let ready = present && probe_health(target);
                                health.insert(target.service.clone(), ready);
                            }
                            let _ = tx_msg.send(PollMsg::Health(health));
                        }
                        let _ = tx_msg.send(PollMsg::Panes(panes));
                    }
                    Err(e) => {
                        // Session killed externally: distinguish confirmed
                        // session loss from a missing single window.
                        match backend.has_session(&session) {
                            Ok(false) => {
                                if !session_lost_sent {
                                    session_lost_sent = true;
                                    let _ = tx_msg.send(PollMsg::SessionLost);
                                }
                            }
                            _ => {
                                let _ = tx_msg.send(PollMsg::Error(e.to_string()));
                            }
                        }
                    }
                }
            }

            let now = Instant::now();
            if now >= next_capture {
                next_capture = now + CAPTURE_INTERVAL;
                if let Some((_, pane_id)) = selected.clone() {
                    match backend.capture_pane_cached(&pane_id, preview_lines, force_capture) {
                        Ok(Some(captured)) => {
                            last_capture_error = None;
                            session_lost_sent = false;
                            let same_pane = last_pane.as_deref() == Some(pane_id.as_str());
                            let history_delta = if same_pane && !force_capture {
                                captured.history_size.saturating_sub(last_history)
                            } else {
                                0
                            };
                            if force_capture
                                || !same_pane
                                || captured.bytes != last_bytes
                                || captured.history_size != last_history
                                || captured.cursor != last_cursor
                            {
                                force_capture = false;
                                last_pane = Some(pane_id.clone());
                                last_bytes = captured.bytes.clone();
                                last_history = captured.history_size;
                                last_cursor = captured.cursor.clone();
                                let mut text = parse_capture_raw(&captured.bytes);
                                let raw_lines = text.lines.len();
                                let cursor = captured
                                    .cursor
                                    .as_ref()
                                    .map(|c| (raw_lines.saturating_sub(c.height) + c.y, c.x));
                                trim_trailing_blanks(&mut text);
                                let lines = text.lines.len();
                                let cursor = cursor.filter(|&(line, _)| line < lines);
                                let _ = tx_msg.send(PollMsg::Capture {
                                    pane_id,
                                    text,
                                    lines,
                                    history_delta,
                                    cursor,
                                });
                            }
                        }
                        Ok(None) => {
                            last_capture_error = None;
                            session_lost_sent = false;
                        }
                        Err(e) => match backend.has_session(&session) {
                            Ok(false) => {
                                if !session_lost_sent {
                                    session_lost_sent = true;
                                    let _ = tx_msg.send(PollMsg::SessionLost);
                                }
                            }
                            Ok(true) => {
                                let msg = format!("preview capture failed: {e}");
                                if last_capture_error.as_deref() != Some(&msg) {
                                    last_capture_error = Some(msg.clone());
                                    let _ = tx_msg.send(PollMsg::CaptureError(msg));
                                }
                            }
                            Err(he) => {
                                let _ = tx_msg.send(PollMsg::Error(he.to_string()));
                            }
                        },
                    }
                }
            }
            // Background captures for non-selected services feed unseen
            // activity markers and the global log search.
            let now = Instant::now();
            if now >= next_watch && !watch.is_empty() {
                next_watch = now + WATCH_INTERVAL;
                for _ in 0..watch.len() {
                    if watch.is_empty() {
                        break;
                    }
                    watch_cursor %= watch.len();
                    let (_, pane_id) = watch[watch_cursor].clone();
                    watch_cursor += 1;
                    if selected.as_ref().map(|(_, p)| p.as_str()) == Some(pane_id.as_str()) {
                        continue;
                    }
                    match backend.capture_pane_cached(&pane_id, preview_lines, false) {
                        Ok(Some(captured)) => {
                            let old_history = watch_history.get(&pane_id).copied().unwrap_or(0);
                            let history_delta = captured.history_size.saturating_sub(old_history);
                            watch_history.insert(pane_id.clone(), captured.history_size);
                            let mut text = parse_capture_raw(&captured.bytes);
                            trim_trailing_blanks(&mut text);
                            let lines = text.lines.len();
                            let _ = tx_msg.send(PollMsg::Capture {
                                pane_id,
                                text,
                                lines,
                                history_delta,
                                cursor: None,
                            });
                            break;
                        }
                        Ok(None) => continue,
                        Err(_) => continue,
                    }
                }
            }
        }
    })
}

fn parse_capture_raw(bytes: &[u8]) -> Text<'static> {
    use ansi_to_tui::IntoText;
    if std::str::from_utf8(bytes).is_ok() {
        if let Ok(t) = bytes.into_text() {
            return t;
        }
    }
    let s = strip_ansi(bytes);
    plain_text_to_text(&s)
}

pub fn probe_health(target: &HealthTarget) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], target.port));
    let timeout = Duration::from_millis(target.timeout_ms.max(1));
    let mut stream = match TcpStream::connect_timeout(&addr, timeout) {
        Ok(stream) => stream,
        Err(_) => return false,
    };
    let Some(path) = target.path.as_deref() else {
        return true;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let request = format!("GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut reader = BufReader::new(stream);
    let mut status = String::new();
    if reader.read_line(&mut status).is_err() || status.len() > 1024 {
        return false;
    }
    let mut parts = status.split_whitespace();
    let Some(version) = parts.next() else {
        return false;
    };
    let Some(code) = parts.next().and_then(|c| c.parse::<u16>().ok()) else {
        return false;
    };
    if !version.starts_with("HTTP/1.") || !(200..400).contains(&code) {
        return false;
    }
    let Some(expect) = target.expect.as_deref() else {
        return true;
    };
    let mut header_bytes = 0usize;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => return false,
            Ok(n) => header_bytes += n,
            Err(_) => return false,
        }
        if header_bytes > 16_384 {
            return false;
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
    }
    let mut body = Vec::new();
    if reader.take(16_384).read_to_end(&mut body).is_err() {
        return false;
    }
    String::from_utf8_lossy(&body).contains(expect)
}

#[cfg(test)]
fn parse_capture(bytes: &[u8]) -> (Text<'static>, usize) {
    let mut t = parse_capture_raw(bytes);
    trim_trailing_blanks(&mut t);
    let n = t.lines.len();
    (t, n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;
    use std::io::Read;

    fn joined(text: &Text<'_>) -> String {
        text.lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn parse_capture_preserves_sgr_color_and_trims_blank_tail() {
        let (text, lines) = parse_capture(b"\x1b[31mred\x1b[0m\n\x1b[0m\n");
        assert_eq!(lines, 1);
        assert_eq!(joined(&text), "red");
        let red = text
            .lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .find(|s| s.content.contains("red"))
            .expect("red span");
        assert_eq!(red.style.fg, Some(Color::Red));
    }

    #[test]
    fn http_health_probe_checks_path_and_status_code() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            for _ in 0..3 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 256];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("GET /ok ") {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
                } else {
                    let _ = stream.write_all(b"HTTP/1.1 503 Unavailable\r\n\r\n");
                }
            }
        });
        let ok = HealthTarget {
            service: "a".into(),
            port,
            path: Some("/ok".into()),
            timeout_ms: 300,
            expect: None,
        };
        assert!(probe_health(&ok));
        let bad = HealthTarget {
            service: "a".into(),
            port,
            path: Some("/down".into()),
            timeout_ms: 300,
            expect: None,
        };
        assert!(!probe_health(&bad));
        let tcp_only = HealthTarget {
            service: "a".into(),
            port,
            path: None,
            timeout_ms: 300,
            expect: None,
        };
        assert!(probe_health(&tcp_only));
        handle.join().unwrap();
    }

    #[test]
    fn health_probe_checks_response_expectation_and_timeout() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 256];
                let _ = stream.read(&mut buf);
                let _ =
                    stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\nstatus=up!!");
            }
            // A connection accepted but never answered exercises the timeout.
            if let Ok((_stream, _)) = listener.accept() {
                thread::sleep(Duration::from_millis(300));
            }
        });
        let matching = HealthTarget {
            service: "a".into(),
            port,
            path: Some("/health".into()),
            timeout_ms: 300,
            expect: Some("status=up".into()),
        };
        assert!(probe_health(&matching));
        let mismatched = HealthTarget {
            expect: Some("status=down".into()),
            ..matching.clone()
        };
        assert!(!probe_health(&mismatched));
        let slow = HealthTarget {
            service: "a".into(),
            port,
            path: Some("/health".into()),
            timeout_ms: 50,
            expect: None,
        };
        let started = Instant::now();
        assert!(!probe_health(&slow));
        assert!(started.elapsed() < Duration::from_millis(250));
        handle.join().unwrap();
    }

    #[test]
    fn parse_capture_invalid_utf8_uses_plain_fallback() {
        let (text, lines) = parse_capture(b"plain \xff text\n\n");
        assert!(lines >= 1);
        let out = joined(&text);
        assert!(out.contains("plain"), "{out:?}");
        assert!(!out.contains('\x1b'));
    }
}
