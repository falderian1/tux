//! Layer 3 PTY smoke tests: real binary in a pseudo-terminal, no tmux driver.

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tux::backend::Backend;

struct PtySession {
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    raw: Arc<Mutex<Vec<u8>>>,
    reader: Option<std::thread::JoinHandle<()>>,
    parser: vt100::Parser,
    consumed: usize,
    tmp: PathBuf,
    socket: String,
}

impl PtySession {
    fn spawn(tag: &str, cols: u16, rows: u16) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let unique = format!("{}-{nanos}", std::process::id());
        let tmp = std::env::temp_dir().join(format!("tux-pty-{tag}-{unique}"));
        std::fs::create_dir_all(&tmp).unwrap();
        let cfg_path = tmp.join("tux.json");
        let socket = format!("tux-pty-{tag}-{unique}");
        let session = format!("pty-{tag}");
        let cfg = format!(
            "{{\"session\":\"{session}\",\"socket\":\"{socket}\",\"services\":[{{\"name\":\"alpha\",\"cwd\":\"/tmp\",\"cmd\":\"sleep 30\"}}]}}"
        );
        std::fs::write(&cfg_path, cfg).unwrap();

        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("openpty");
        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_tux"));
        cmd.args(["-c", cfg_path.to_str().unwrap()]);
        cmd.env("TERM", "xterm-256color");
        cmd.env("LANG", "C.UTF-8");
        cmd.env_remove("TMUX");
        cmd.env_remove("VISUAL");
        let child = pair.slave.spawn_command(cmd).expect("spawn tux");
        drop(pair.slave);
        let writer = pair.master.take_writer().expect("writer");
        let mut reader = pair.master.try_clone_reader().expect("reader");
        let raw = Arc::new(Mutex::new(Vec::new()));
        let raw_reader = raw.clone();
        let handle = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => raw_reader.lock().unwrap().extend_from_slice(&buf[..n]),
                }
            }
        });
        Self {
            master: pair.master,
            child,
            writer,
            raw,
            reader: Some(handle),
            parser: vt100::Parser::new(rows, cols, 0),
            consumed: 0,
            tmp,
            socket,
        }
    }

    fn pump(&mut self) {
        let data = self.raw.lock().unwrap();
        if data.len() > self.consumed {
            self.parser.process(&data[self.consumed..]);
            self.consumed = data.len();
        }
    }

    fn screen(&mut self) -> String {
        self.pump();
        self.parser.screen().contents()
    }

    fn wait_for<F: FnMut(&str) -> bool>(&mut self, what: &str, mut pred: F, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let screen = self.screen();
            if pred(&screen) {
                return;
            }
            if Instant::now() >= deadline {
                panic!("timed out waiting for {what}\n--- screen ---\n{screen}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn send(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).expect("write pty");
        self.writer.flush().expect("flush pty");
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("resize pty");
        self.parser.set_size(rows, cols);
    }

    fn wait_exit(&mut self, timeout: Duration) -> portable_pty::ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let screen = self.screen();
                panic!("tux did not exit in time\n--- screen ---\n{screen}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn finish_reader(&mut self) {
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = Backend::new(Some(self.socket.clone())).shutdown();
        let _ = Command::new("tmux")
            .args(["-L", &self.socket, "kill-server"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        let _ = std::fs::remove_dir_all(&self.tmp);
    }
}

#[test]
fn pty_smoke_start_key_resize_quit_and_terminal_teardown() {
    let mut s = PtySession::spawn("smoke", 80, 24);
    s.wait_for(
        "initial screen",
        |screen| screen.contains("tux") && screen.contains("alpha"),
        Duration::from_secs(10),
    );

    // One key cycle: help opens and closes.
    s.send(b"?");
    s.wait_for(
        "help overlay",
        |screen| screen.contains("hotkeys") && screen.contains("Search:"),
        Duration::from_secs(5),
    );
    s.send(b"\x1b");
    s.wait_for(
        "help closed",
        |screen| !screen.contains("hotkeys") && screen.contains("alpha"),
        Duration::from_secs(5),
    );

    // Resize narrow and back; the app must redraw and stay responsive.
    s.resize(60, 14);
    s.wait_for(
        "narrow redraw",
        |screen| screen.contains("tux") && screen.contains("Esc close"),
        Duration::from_secs(5),
    );
    s.resize(80, 24);
    s.wait_for(
        "wide redraw",
        |screen| screen.contains("tux") && screen.contains("tab → output"),
        Duration::from_secs(5),
    );

    s.send(b"q");
    let status = s.wait_exit(Duration::from_secs(5));
    assert!(status.success(), "tux should exit cleanly: {status:?}");
    s.finish_reader();
    let raw = s.raw.lock().unwrap().clone();
    let raw_text = String::from_utf8_lossy(&raw);
    assert!(
        raw.windows(8).any(|w| w == b"\x1b[?1049h"),
        "alternate screen entered"
    );
    assert!(
        raw.windows(8).any(|w| w == b"\x1b[?1049l"),
        "alternate screen left on exit"
    );
    assert!(
        raw_text.contains("\x1b[?25h"),
        "cursor restored on exit: {raw_text:?}"
    );
    assert!(
        raw_text.contains("\x1b[?100"),
        "mouse capture toggles present"
    );
    assert!(
        raw_text.contains("\x1b[?2004h") && raw_text.contains("\x1b[?2004l"),
        "bracketed paste enabled and disabled: {raw_text:?}"
    );
}

#[test]
fn pty_smoke_tiny_terminal_starts_and_quits_cleanly() {
    let mut s = PtySession::spawn("tiny", 10, 3);
    s.wait_for(
        "tiny initial screen renders tux",
        |screen| screen.contains("tux") || screen.contains("? help"),
        Duration::from_secs(10),
    );
    s.resize(1, 1);
    std::thread::sleep(Duration::from_millis(100));
    let _ = s.screen();
    s.resize(40, 10);
    s.wait_for(
        "tiny terminal recovers",
        |screen| screen.contains("tux"),
        Duration::from_secs(5),
    );
    s.send(b"q");
    let status = s.wait_exit(Duration::from_secs(5));
    assert!(status.success(), "tiny tux should exit cleanly: {status:?}");
    s.finish_reader();
    let raw = s.raw.lock().unwrap().clone();
    assert!(
        raw.windows(8).any(|w| w == b"\x1b[?1049l"),
        "tiny terminal leaves alternate screen"
    );
}
