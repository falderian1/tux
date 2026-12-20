use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn tmux_available() -> bool {
    Command::new("tmux")
        .arg("-V")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

struct E2e {
    dir: PathBuf,
    socket: String,
    driver_socket: String,
    driver: String,
    service_session: String,
}

impl E2e {
    fn new(tag: &str) -> Self {
        Self::build(tag, false)
    }

    fn new_split(tag: &str) -> Self {
        Self::build(tag, true)
    }

    fn build(tag: &str, split_driver: bool) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let unique = format!("{}-{nanos}", std::process::id());
        let dir = std::env::temp_dir().join(format!("tux-e2e-{tag}-{unique}"));
        fs::create_dir_all(&dir).unwrap();
        let dir = fs::canonicalize(&dir).unwrap();
        let socket = format!("tux-e2e-{tag}-{unique}");
        let driver_socket = if split_driver {
            format!("tux-e2e-drv-{tag}-{unique}")
        } else {
            socket.clone()
        };
        let driver = format!("drv-{tag}");
        let service_session = format!("svc-{tag}");
        let me = Self {
            dir,
            socket,
            driver_socket,
            driver,
            service_session,
        };
        let _ = me.tmux(&["kill-server"]);
        if split_driver {
            let _ = me.driver_tmux(&["kill-server"]);
        }
        let cwd = me.dir.to_string_lossy();
        let cfg = format!(
            "session: {}\nsocket: {}\nstop_timeout_secs: 2\nservices:\n  - name: alpha\n    cwd: {cwd}\n    cmd: sh -c 'echo alpha-ready; sleep 300'\n    autostart: true\n  - name: beta\n    cwd: {cwd}\n    cmd: sh -c 'echo beta-ready; sleep 300'\n",
            me.service_session, me.socket
        );
        fs::write(me.dir.join("tux.yaml"), cfg).unwrap();
        me
    }

    fn tmux_output(socket: &str, args: &[&str]) -> std::process::Output {
        Command::new("tmux")
            .arg("-L")
            .arg(socket)
            .args(args)
            .output()
            .expect("failed to run tmux")
    }

    fn tmux(&self, args: &[&str]) -> std::process::Output {
        Self::tmux_output(&self.socket, args)
    }

    fn driver_tmux(&self, args: &[&str]) -> std::process::Output {
        Self::tmux_output(&self.driver_socket, args)
    }

    fn tmux_ok(&self, args: &[&str]) -> bool {
        self.tmux(args).status.success()
    }

    fn has_session(&self, session: &str) -> bool {
        self.tmux_ok(&["has-session", "-t", &format!("={session}")])
    }

    fn has_driver_session(&self) -> bool {
        self.driver_tmux(&["has-session", "-t", &format!("={}", self.driver)])
            .status
            .success()
    }

    fn start(&self) {
        let bin = env!("CARGO_BIN_EXE_tux");
        let cfg = self.dir.join("tux.yaml");
        let out = Command::new("tmux")
            .env("TERM", "xterm-256color")
            .args([
                "-L",
                &self.driver_socket,
                "new-session",
                "-d",
                "-s",
                &self.driver,
                "-x",
                "100",
                "-y",
                "30",
                bin,
                "-c",
                cfg.to_str().unwrap(),
            ])
            .output()
            .expect("failed to spawn tmux driver");
        assert!(
            out.status.success(),
            "tmux driver failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn try_screen(&self) -> Option<String> {
        let out = self.driver_tmux(&["capture-pane", "-p", "-t", &self.driver]);
        if out.status.success() {
            Some(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            None
        }
    }

    fn send_keys(&self, keys: &[&str]) {
        let mut args = vec!["send-keys", "-t", self.driver.as_str()];
        args.extend_from_slice(keys);
        let out = self.driver_tmux(&args);
        assert!(
            out.status.success(),
            "send-keys failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn send_text(&self, text: &str) {
        let out = self.driver_tmux(&["send-keys", "-t", &self.driver, "-l", "--", text]);
        assert!(
            out.status.success(),
            "send-keys literal failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn active_window(&self) -> String {
        let target = format!("={}", self.service_session);
        let out = self.tmux(&[
            "list-windows",
            "-t",
            &target,
            "-F",
            "#{window_name}|#{window_active}",
        ]);
        if !out.status.success() {
            return String::new();
        }
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines()
            .filter_map(|line| line.strip_suffix("|1"))
            .next()
            .unwrap_or("")
            .to_string()
    }

    fn window_width(&self, window: &str) -> u32 {
        let target = format!("={}", self.service_session);
        let out = self.tmux(&[
            "list-windows",
            "-t",
            &target,
            "-F",
            "#{window_name}|#{window_width}",
        ]);
        if !out.status.success() {
            return 0;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines()
            .filter_map(|line| line.strip_prefix(&format!("{window}|")))
            .next()
            .and_then(|w| w.trim().parse().ok())
            .unwrap_or(0)
    }

    fn window_command(&self, window: &str) -> String {
        let target = format!("={}", self.service_session);
        let out = self.tmux(&[
            "list-panes",
            "-s",
            "-t",
            &target,
            "-F",
            "#{window_name}|#{pane_current_command}",
        ]);
        if !out.status.success() {
            return String::new();
        }
        let text = String::from_utf8_lossy(&out.stdout);
        text.lines()
            .filter_map(|line| line.strip_prefix(&format!("{window}|")))
            .next()
            .unwrap_or("")
            .trim()
            .to_string()
    }

    fn active_pane_in_mode(&self) -> bool {
        let target = format!("={}", self.service_session);
        let out = self.tmux(&[
            "list-panes",
            "-s",
            "-t",
            &target,
            "-F",
            "#{window_active}|#{pane_in_mode}",
        ]);
        out.status.success()
            && String::from_utf8_lossy(&out.stdout)
                .lines()
                .any(|line| line == "1|1")
    }

    fn wait_for<F>(&self, what: &str, mut pred: F, timeout: Duration) -> String
    where
        F: FnMut(&str) -> bool,
    {
        let start = Instant::now();
        let mut last = String::new();
        loop {
            if let Some(screen) = self.try_screen() {
                if pred(&screen) {
                    return screen;
                }
                last = screen;
            }
            if start.elapsed() >= timeout {
                panic!("timed out waiting for {what}\n--- screen ---\n{last}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait_until<F>(&self, what: &str, mut pred: F, timeout: Duration)
    where
        F: FnMut() -> bool,
    {
        let start = Instant::now();
        loop {
            if pred() {
                return;
            }
            if start.elapsed() >= timeout {
                let screen = self.try_screen().unwrap_or_default();
                panic!("timed out waiting for {what}\n--- screen ---\n{screen}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn service_output(&self, window: &str) -> String {
        let target = format!("{}:{window}", self.service_session);
        let out = self.tmux(&["capture-pane", "-p", "-t", &target]);
        if out.status.success() {
            String::from_utf8_lossy(&out.stdout).into_owned()
        } else {
            String::new()
        }
    }

    fn exact_line_count(&self, window: &str, line: &str) -> usize {
        self.service_output(window)
            .lines()
            .filter(|l| l.trim() == line)
            .count()
    }
}

impl Drop for E2e {
    fn drop(&mut self) {
        let _ = self.tmux(&["kill-server"]);
        let _ = self.driver_tmux(&["kill-server"]);
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn live_tui_smoke_navigation_help_resize_and_quit() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = E2e::new("smoke");
    env.start();
    env.wait_for(
        "initial frame",
        |s| s.contains("alpha") && s.contains("beta") && s.contains("focus services"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha autostart output",
        || env.exact_line_count("alpha", "alpha-ready") >= 1,
        Duration::from_secs(8),
    );
    env.wait_for(
        "alpha running summary",
        |s| s.contains("1 running"),
        Duration::from_secs(8),
    );

    // Cycle: move selection to beta.
    env.send_keys(&["j"]);
    let screen = env.wait_for(
        "beta selected",
        |s| s.contains("02/02") && s.contains("beta"),
        Duration::from_secs(5),
    );
    assert!(screen.contains("focus services"), "{screen}");

    // Cycle: open searchable help, filter, then close without moving selection.
    env.send_keys(&["?"]);
    env.wait_for(
        "help overlay",
        |s| s.contains("hotkeys") && s.contains("Search:"),
        Duration::from_secs(5),
    );
    env.send_text("page");
    env.wait_for(
        "help filtered by search",
        |s| s.contains("page down / up") && !s.contains("kill session + services"),
        Duration::from_secs(5),
    );
    env.send_keys(&["Escape"]);
    env.wait_for(
        "help closed",
        |s| s.contains("02/02") && !s.contains("Search:"),
        Duration::from_secs(5),
    );

    // Cycle: resize narrow and back.
    let out = env.tmux(&["resize-window", "-t", &env.driver, "-x", "40", "-y", "10"]);
    assert!(
        out.status.success(),
        "resize failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let screen = env.wait_for(
        "narrow layout",
        |s| s.contains("services") && s.contains("session"),
        Duration::from_secs(5),
    );
    assert!(screen.lines().count() <= 11, "{screen}");
    let out = env.tmux(&["resize-window", "-t", &env.driver, "-x", "100", "-y", "30"]);
    assert!(out.status.success());

    // Cycle: quit cleanly; services stay up.
    env.send_keys(&["q"]);
    env.wait_until(
        "tux to exit",
        || !env.has_session(&env.driver),
        Duration::from_secs(5),
    );
    assert!(
        env.has_session(&env.service_session),
        "q must leave the service session running"
    );
}

#[test]
fn live_tui_start_stop_restart_and_kill_session() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = E2e::new("actions");
    env.start();
    env.wait_for(
        "initial frame",
        |s| s.contains("alpha") && s.contains("focus services"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha autostart output",
        || env.exact_line_count("alpha", "alpha-ready") >= 1,
        Duration::from_secs(8),
    );

    env.send_keys(&["j"]);
    env.wait_for(
        "beta selected idle",
        |s| s.contains("02/02") && s.contains("○ idle"),
        Duration::from_secs(5),
    );

    // x on idle reports an error and changes nothing.
    env.send_keys(&["x"]);
    env.wait_for(
        "not running message",
        |s| s.contains("not running"),
        Duration::from_secs(5),
    );

    // s starts beta; the command output appears in the real pane.
    env.send_keys(&["s"]);
    env.wait_for(
        "beta running",
        |s| s.contains("02/02") && s.contains("● running [sleep]"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "beta start output",
        || env.exact_line_count("beta", "beta-ready") >= 1,
        Duration::from_secs(8),
    );

    // r stops and starts again, producing a second run of the command.
    let runs = env.exact_line_count("beta", "beta-ready");
    env.send_keys(&["r"]);
    env.wait_until(
        "beta restart output",
        || env.exact_line_count("beta", "beta-ready") > runs,
        Duration::from_secs(10),
    );
    env.wait_for(
        "beta running after restart",
        |s| s.contains("02/02") && s.contains("● running [sleep]"),
        Duration::from_secs(8),
    );

    // x stops beta and returns it to idle.
    env.send_keys(&["x"]);
    env.wait_for(
        "beta idle after stop",
        |s| s.contains("02/02") && s.contains("○ idle") && s.contains("1 running"),
        Duration::from_secs(8),
    );

    // X then n cancels without killing the session.
    env.send_keys(&["X"]);
    env.wait_for(
        "kill confirmation",
        |s| s.contains("Kill session and all services?") && s.contains("Kill everything"),
        Duration::from_secs(5),
    );
    env.send_keys(&["n"]);
    env.wait_for(
        "kill cancelled",
        |s| s.contains("kill cancelled"),
        Duration::from_secs(5),
    );
    assert!(env.has_session(&env.service_session));

    // X then y kills the tmux session and exits tux.
    env.send_keys(&["X"]);
    env.wait_for(
        "kill confirmation again",
        |s| s.contains("Kill session and all services?") && s.contains("Kill everything"),
        Duration::from_secs(5),
    );
    env.send_keys(&["y"]);
    env.wait_until(
        "service session killed",
        || !env.has_session(&env.service_session),
        Duration::from_secs(5),
    );
    env.wait_until(
        "tux to exit",
        || !env.has_session(&env.driver),
        Duration::from_secs(5),
    );
}

#[test]
fn live_tui_attach_switch_stop_and_detach_restores_terminal() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = E2e::new("attach");
    env.start();
    env.wait_for(
        "initial frame",
        |s| s.contains("alpha") && s.contains("focus services"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha autostart output",
        || env.exact_line_count("alpha", "alpha-ready") >= 1,
        Duration::from_secs(8),
    );

    env.send_keys(&["Enter"]);
    let screen = env.wait_for(
        "attached tmux session",
        |s| s.contains("Ctrl+q: back to tux"),
        Duration::from_secs(8),
    );
    assert!(screen.contains("alpha"), "{screen}");

    env.send_keys(&["M-2"]);
    env.wait_until(
        "attached Alt+2 selects beta window",
        || env.active_window() == "beta",
        Duration::from_secs(5),
    );
    env.send_keys(&["M-1"]);
    env.wait_until(
        "attached Alt+1 selects alpha window",
        || env.active_window() == "alpha",
        Duration::from_secs(5),
    );
    env.send_keys(&["C-b", "1"]);
    env.wait_until(
        "tmux prefix 1 selects beta window",
        || env.active_window() == "beta",
        Duration::from_secs(5),
    );
    env.send_keys(&["C-b", "0"]);
    env.wait_until(
        "tmux prefix 0 selects alpha window",
        || env.active_window() == "alpha",
        Duration::from_secs(5),
    );
    env.send_keys(&["C-b", "["]);
    env.wait_until(
        "tmux prefix [ enters copy-mode",
        || env.active_pane_in_mode(),
        Duration::from_secs(5),
    );
    env.send_keys(&["q"]);
    env.wait_until(
        "leaving copy-mode with q",
        || !env.active_pane_in_mode(),
        Duration::from_secs(5),
    );

    env.send_keys(&["C-c"]);
    env.wait_until(
        "attached Ctrl+C stops alpha",
        || env.service_output("alpha").contains("^C"),
        Duration::from_secs(5),
    );
    let screen = env.try_screen().unwrap_or_default();
    assert!(
        screen.contains("Ctrl+q: back to tux"),
        "Ctrl+C detached the client:\n{screen}"
    );

    env.send_keys(&["C-q"]);
    env.wait_for(
        "TUI restored after detach",
        |s| s.contains("focus services") && s.contains("tux.yaml"),
        Duration::from_secs(8),
    );
    env.wait_for(
        "alpha idle after detach",
        |s| s.contains("01/02") && s.contains("○ idle"),
        Duration::from_secs(8),
    );

    env.send_keys(&["Enter"]);
    env.wait_for(
        "re-attached alpha shell",
        |s| s.contains("Ctrl+q: back to tux"),
        Duration::from_secs(8),
    );
    env.send_text("exit");
    env.send_keys(&["Enter"]);
    env.wait_until(
        "exit closes alpha and session falls back to beta",
        || env.active_window() == "beta",
        Duration::from_secs(8),
    );
    env.send_keys(&["C-q"]);
    env.wait_for(
        "TUI restored after exited shell detach",
        |s| s.contains("focus services") && s.contains("tux.yaml"),
        Duration::from_secs(8),
    );
    env.wait_for(
        "alpha missing after exit in attached shell",
        |s| s.contains("01/02") && s.contains("✕ missing"),
        Duration::from_secs(8),
    );
    env.send_keys(&["s"]);
    env.wait_for(
        "alpha recreated with s after exit",
        |s| s.contains("01/02") && s.contains("● running [sleep]"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha output after s recreate",
        || env.exact_line_count("alpha", "alpha-ready") >= 1,
        Duration::from_secs(8),
    );

    env.send_keys(&["q"]);
    env.wait_until(
        "tux to exit after attach",
        || !env.has_session(&env.driver),
        Duration::from_secs(5),
    );
    assert!(env.has_session(&env.service_session));
}

#[test]
fn live_tui_interactive_preview_sends_keys_and_keeps_prompt() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = E2e::new("interactive");
    env.start();
    env.wait_for(
        "initial frame",
        |s| s.contains("alpha") && s.contains("focus services"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha autostart output",
        || env.exact_line_count("alpha", "alpha-ready") >= 1,
        Duration::from_secs(8),
    );

    env.send_keys(&["j"]);
    env.wait_for(
        "beta selected idle",
        |s| s.contains("02/02") && s.contains("○ idle"),
        Duration::from_secs(5),
    );
    env.send_keys(&["Tab", "Enter"]);
    env.wait_for(
        "interactive preview",
        |s| s.contains("interactive preview: keys go to pane"),
        Duration::from_secs(5),
    );

    env.send_text("echo hix");
    env.send_keys(&["BSpace", "Enter"]);
    env.wait_until(
        "interactive typed command output",
        || env.service_output("beta").lines().any(|l| l.trim() == "hi"),
        Duration::from_secs(8),
    );
    env.wait_for(
        "preview displays hi",
        |s| s.lines().any(|l| l.contains('║') && l.contains(" hi ")),
        Duration::from_secs(5),
    );

    env.send_keys(&["C-c"]);
    env.wait_until(
        "interactive Ctrl+C reaches pane",
        || env.service_output("beta").contains("^C"),
        Duration::from_secs(5),
    );
    env.wait_for(
        "interactive stays open after Ctrl+C",
        |s| s.contains("live output interactive"),
        Duration::from_secs(5),
    );

    env.send_keys(&["M-1"]);
    env.wait_for(
        "Alt+1 switches service while interactive",
        |s| s.contains("01/02") && s.contains("live output interactive"),
        Duration::from_secs(5),
    );

    env.send_keys(&["Escape"]);
    env.wait_for(
        "interactive closed",
        |s| s.contains("interactive preview closed") && !s.contains("live output interactive"),
        Duration::from_secs(5),
    );

    env.send_keys(&["q"]);
    env.wait_until(
        "tux to exit after interactive",
        || !env.has_session(&env.driver),
        Duration::from_secs(5),
    );
}

#[test]
fn live_tui_recreates_missing_window_and_session() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = E2e::new("recreate");
    env.start();
    env.wait_for(
        "initial frame",
        |s| s.contains("alpha") && s.contains("focus services"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha autostart output",
        || env.exact_line_count("alpha", "alpha-ready") >= 1,
        Duration::from_secs(8),
    );

    let target = format!("{}:alpha", env.service_session);
    let out = env.tmux(&["kill-window", "-t", &target]);
    assert!(
        out.status.success(),
        "kill-window failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    env.wait_for(
        "alpha missing after window kill",
        |s| s.contains("01/02") && s.contains("✕ missing"),
        Duration::from_secs(8),
    );

    env.send_keys(&["s"]);
    env.wait_for(
        "alpha recreated and running",
        |s| s.contains("01/02") && s.contains("● running [sleep]"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha output after window recreate",
        || env.exact_line_count("alpha", "alpha-ready") >= 1,
        Duration::from_secs(8),
    );

    let target = format!("={}", env.service_session);
    let out = env.tmux(&["kill-session", "-t", &target]);
    assert!(
        out.status.success(),
        "kill-session failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    env.wait_for(
        "all services missing after session kill",
        |s| {
            s.contains("missing")
                && (s.contains("✕ 2 missing") || (s.contains("✕ beta") && s.contains("✕ missing")))
        },
        Duration::from_secs(8),
    );

    env.send_keys(&["s"]);
    env.wait_for(
        "alpha running after session recreate",
        |s| s.contains("01/02") && s.contains("● running [sleep]"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha output after session recreate",
        || env.exact_line_count("alpha", "alpha-ready") >= 1,
        Duration::from_secs(8),
    );

    env.send_keys(&["j"]);
    env.wait_for(
        "beta selected missing",
        |s| s.contains("02/02") && s.contains("✕ missing"),
        Duration::from_secs(5),
    );
    env.send_keys(&["s"]);
    env.wait_for(
        "beta running after recreate",
        |s| s.contains("02/02") && s.contains("● running [sleep]"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "beta output after recreate",
        || env.exact_line_count("beta", "beta-ready") >= 1,
        Duration::from_secs(8),
    );
    env.wait_for(
        "both services running",
        |s| s.contains("2 running"),
        Duration::from_secs(5),
    );

    let windows = String::from_utf8_lossy(
        &env.tmux(&[
            "list-windows",
            "-t",
            &format!("={}", env.service_session),
            "-F",
            "#{window_id}|#{window_name}",
        ])
        .stdout,
    )
    .into_owned();
    let alpha_id = windows
        .lines()
        .find_map(|l| l.strip_suffix("|alpha"))
        .expect("alpha window id");
    let beta_id = windows
        .lines()
        .find_map(|l| l.strip_suffix("|beta"))
        .expect("beta window id");
    let m1 =
        String::from_utf8_lossy(&env.tmux(&["list-keys", "-T", "root", "M-1"]).stdout).into_owned();
    let m2 =
        String::from_utf8_lossy(&env.tmux(&["list-keys", "-T", "root", "M-2"]).stdout).into_owned();
    assert!(m1.contains(alpha_id), "M-1 not rebound to {alpha_id}: {m1}");
    assert!(m2.contains(beta_id), "M-2 not rebound to {beta_id}: {m2}");

    env.send_keys(&["q"]);
    env.wait_until(
        "tux to exit after recreate",
        || !env.has_session(&env.driver),
        Duration::from_secs(5),
    );
    assert!(env.has_session(&env.service_session));
}

#[test]
fn live_tui_does_not_adopt_same_named_window_after_window_loss() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = E2e::new("noadopt");
    env.start();
    env.wait_for(
        "initial frame",
        |s| s.contains("alpha") && s.contains("focus services"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha autostart output",
        || env.exact_line_count("alpha", "alpha-ready") >= 1,
        Duration::from_secs(8),
    );

    let target = format!("{}:alpha", env.service_session);
    let out = env.tmux(&["kill-window", "-t", &target]);
    assert!(out.status.success());
    env.wait_for(
        "alpha missing after window kill",
        |s| s.contains("01/02") && s.contains("✕ missing"),
        Duration::from_secs(8),
    );

    let target = format!("={}:", env.service_session);
    let out = env.tmux(&[
        "new-window",
        "-d",
        "-t",
        &target,
        "-n",
        "alpha",
        "-c",
        env.dir.to_str().unwrap(),
    ]);
    assert!(
        out.status.success(),
        "new-window failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::thread::sleep(Duration::from_millis(1200));
    let screen = env.try_screen().unwrap_or_default();
    assert!(
        screen.contains("01/02") && screen.contains("✕ missing"),
        "tux adopted unrelated same-named window:\n{screen}"
    );
    assert!(
        !screen.contains("01/02  ○ idle"),
        "tux relinked to user window as idle:\n{screen}"
    );

    env.send_keys(&["q"]);
    env.wait_until(
        "tux exit after no-adopt",
        || !env.has_session(&env.driver),
        Duration::from_secs(5),
    );
    assert!(env.has_session(&env.service_session));
}

#[test]
fn live_tui_external_session_recreate_relinks_once() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = E2e::new("extrelink");
    env.start();
    env.wait_for(
        "initial frame",
        |s| s.contains("alpha") && s.contains("focus services"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha autostart output",
        || env.exact_line_count("alpha", "alpha-ready") >= 1,
        Duration::from_secs(8),
    );

    let target = format!("={}", env.service_session);
    let out = env.tmux(&["kill-session", "-t", &target]);
    assert!(out.status.success());
    env.wait_for(
        "both missing after session kill",
        |s| {
            s.contains("missing")
                && (s.contains("✕ 2 missing") || (s.contains("✕ beta") && s.contains("✕ missing")))
        },
        Duration::from_secs(8),
    );

    let out = env.tmux(&[
        "new-session",
        "-d",
        "-s",
        &env.service_session,
        "-n",
        "alpha",
        "sh",
        "-c",
        "echo external-alpha; sleep 300",
    ]);
    assert!(
        out.status.success(),
        "external new-session failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let screen = env.wait_for(
        "external alpha relinked and captured",
        |s| s.contains("01/02") && !s.contains("01/02  ✕ missing") && s.contains("external-alpha"),
        Duration::from_secs(8),
    );
    assert!(
        screen.contains("✕ beta") || screen.contains("1 missing"),
        "{screen}"
    );

    let opt = |name: &str| -> String {
        let target = format!("={}:", env.service_session);
        let out = env.tmux(&["show-options", "-t", &target, "-v", name]);
        assert!(out.status.success(), "show-options {name}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert_eq!(opt("@tux"), "1");
    assert_eq!(opt("status-right"), "Ctrl+q: back to tux");
    let detach_binding = env.tmux(&["list-keys", "-T", "root", "C-q"]);
    assert!(
        String::from_utf8_lossy(&detach_binding.stdout).contains("detach-client"),
        "detach key was not re-bound after external session recreation"
    );
    env.send_keys(&["Enter"]);
    env.wait_for(
        "attach works after external session relink",
        |s| s.contains("Ctrl+q: back to tux"),
        Duration::from_secs(8),
    );
    env.send_keys(&["C-q"]);
    env.wait_for(
        "detach restores TUI after external session relink",
        |s| s.contains("focus services") && s.contains("tux.yaml"),
        Duration::from_secs(8),
    );

    // The one-shot relink permission is consumed; a later same-named beta
    // window must not be adopted.
    let out = env.tmux(&[
        "new-window",
        "-d",
        "-t",
        &format!("={}:", env.service_session),
        "-n",
        "beta",
        "sh",
        "-c",
        "echo stray-beta; sleep 300",
    ]);
    assert!(out.status.success());
    std::thread::sleep(Duration::from_millis(1200));
    let screen = env.try_screen().unwrap_or_default();
    assert!(
        !screen.contains("2 running") && screen.contains("1 missing"),
        "tux adopted unrelated beta window:\n{screen}"
    );

    env.send_keys(&["q"]);
    env.wait_until(
        "tux exit after external relink",
        || !env.has_session(&env.driver),
        Duration::from_secs(5),
    );
    assert!(env.has_session(&env.service_session));
}

#[test]
fn live_tui_attach_auto_sizes_all_service_windows() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = E2e::new("attachsize");
    env.start();
    env.wait_for(
        "initial frame",
        |s| s.contains("alpha") && s.contains("focus services"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha autostart output",
        || env.exact_line_count("alpha", "alpha-ready") >= 1,
        Duration::from_secs(8),
    );

    // Selecting beta makes the poller resize its window to the preview width.
    env.send_keys(&["j"]);
    env.wait_for(
        "beta selected",
        |s| s.contains("02/02"),
        Duration::from_secs(5),
    );
    env.wait_until(
        "beta resized to preview inner width",
        || env.window_width("beta") == 63,
        Duration::from_secs(5),
    );
    env.send_keys(&["k"]);
    env.wait_for(
        "alpha selected again",
        |s| s.contains("01/02"),
        Duration::from_secs(5),
    );
    env.wait_until(
        "alpha resized to preview inner width",
        || env.window_width("alpha") == 63,
        Duration::from_secs(5),
    );

    env.send_keys(&["Enter"]);
    env.wait_for(
        "attached alpha",
        |s| s.contains("Ctrl+q: back to tux"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha fills attached client",
        || env.window_width("alpha") == 100,
        Duration::from_secs(8),
    );
    env.send_keys(&["M-2"]);
    env.wait_until(
        "Alt+2 switches to beta",
        || env.active_window() == "beta",
        Duration::from_secs(5),
    );
    env.wait_until(
        "beta fills attached client after switch",
        || env.window_width("beta") == 100,
        Duration::from_secs(8),
    );

    env.send_keys(&["C-q"]);
    env.wait_for(
        "TUI restored after auto-size test",
        |s| s.contains("focus services") && s.contains("tux.yaml"),
        Duration::from_secs(8),
    );
    env.send_keys(&["q"]);
    env.wait_until(
        "tux exit after auto-size test",
        || !env.has_session(&env.driver),
        Duration::from_secs(5),
    );
    assert!(env.has_session(&env.service_session));
}

#[test]
fn live_tui_helix_pane_and_scroll_keys() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = E2e::new("helix");
    env.start();
    env.wait_for(
        "initial frame",
        |s| s.contains("alpha") && s.contains("focus services"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha autostart output",
        || env.exact_line_count("alpha", "alpha-ready") >= 1,
        Duration::from_secs(8),
    );

    env.send_keys(&["l"]);
    env.wait_for(
        "l focuses output",
        |s| s.contains("focus output"),
        Duration::from_secs(5),
    );
    env.send_keys(&["h"]);
    env.wait_for(
        "h focuses services",
        |s| s.contains("focus services"),
        Duration::from_secs(5),
    );

    env.send_keys(&["C-d"]);
    env.wait_for(
        "Ctrl+d keeps UI responsive",
        |s| s.contains("focus services") && s.contains("session"),
        Duration::from_secs(5),
    );
    env.send_keys(&["l"]);
    env.wait_for(
        "l focuses output again",
        |s| s.contains("focus output"),
        Duration::from_secs(5),
    );

    env.send_keys(&["q"]);
    env.wait_until(
        "tux exit after helix keys",
        || !env.has_session(&env.driver),
        Duration::from_secs(5),
    );
    assert!(env.has_session(&env.service_session));
}

#[test]
fn live_tui_interactive_special_keys_reach_pane() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = E2e::new("special");
    env.start();
    env.wait_for(
        "initial frame",
        |s| s.contains("alpha") && s.contains("focus services"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha autostart output",
        || env.exact_line_count("alpha", "alpha-ready") >= 1,
        Duration::from_secs(8),
    );
    env.send_keys(&["j"]);
    env.wait_for(
        "beta selected idle",
        |s| s.contains("02/02") && s.contains("○ idle"),
        Duration::from_secs(5),
    );
    env.send_keys(&["Tab", "Enter"]);
    env.wait_for(
        "interactive preview",
        |s| s.contains("interactive preview: keys go to pane"),
        Duration::from_secs(5),
    );
    env.send_text("cat -v");
    env.send_keys(&["Enter"]);
    env.wait_until(
        "cat running in beta pane",
        || env.window_command("beta") == "cat",
        Duration::from_secs(5),
    );

    env.send_keys(&[
        "Up", "Down", "Left", "Right", "Home", "End", "PageUp", "PageDown", "Delete", "Tab",
        "Enter",
    ]);
    env.wait_until(
        "special keys transformed by cat -v",
        || {
            let out = env.service_output("beta");
            [
                "^[[A", "^[[B", "^[[C", "^[[D", "^[[1~", "^[[4~", "^[[5~", "^[[6~", "^[[3~",
            ]
            .iter()
            .all(|needle| out.contains(needle))
                && out.contains('\t')
        },
        Duration::from_secs(8),
    );

    env.send_keys(&["C-c"]);
    env.wait_until(
        "interactive Ctrl+C stops cat",
        || env.window_command("beta") != "cat",
        Duration::from_secs(5),
    );
    env.wait_for(
        "interactive remains after stopping cat",
        |s| s.contains("live output interactive"),
        Duration::from_secs(5),
    );
    env.send_keys(&["Escape"]);
    env.wait_for(
        "interactive closed after special keys",
        |s| !s.contains("live output interactive"),
        Duration::from_secs(5),
    );
    env.send_keys(&["q"]);
    env.wait_until(
        "tux to exit after special keys",
        || !env.has_session(&env.driver),
        Duration::from_secs(5),
    );
}

#[test]
fn live_tui_recovers_after_service_tmux_server_loss() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = E2e::new_split("loss");
    env.start();
    env.wait_for(
        "initial frame",
        |s| s.contains("alpha") && s.contains("focus services"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha autostart output",
        || env.exact_line_count("alpha", "alpha-ready") >= 1,
        Duration::from_secs(8),
    );

    let out = env.tmux(&["kill-server"]);
    assert!(
        out.status.success(),
        "kill-server failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    env.wait_for(
        "services missing after tmux server loss",
        |s| s.contains("01/02") && s.contains("✕ missing"),
        Duration::from_secs(8),
    );
    assert!(env.has_driver_session(), "driver tmux must remain alive");

    env.send_keys(&["s"]);
    env.wait_for(
        "alpha recreated after tmux server loss",
        |s| s.contains("01/02") && s.contains("● running [sleep]"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha output after tmux server loss",
        || env.exact_line_count("alpha", "alpha-ready") >= 1,
        Duration::from_secs(8),
    );

    env.send_keys(&["j"]);
    env.wait_for(
        "beta selected missing after server loss",
        |s| s.contains("02/02") && s.contains("✕ missing"),
        Duration::from_secs(5),
    );
    env.send_keys(&["s"]);
    env.wait_for(
        "beta recreated after tmux server loss",
        |s| s.contains("02/02") && s.contains("● running [sleep]"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "beta output after tmux server loss",
        || env.exact_line_count("beta", "beta-ready") >= 1,
        Duration::from_secs(8),
    );
    env.wait_for(
        "both running after recovery",
        |s| s.contains("2 running"),
        Duration::from_secs(5),
    );

    env.send_keys(&["q"]);
    env.wait_until(
        "tux to exit after server loss recovery",
        || !env.has_driver_session(),
        Duration::from_secs(5),
    );
    assert!(env.has_session(&env.service_session));
}

#[test]
fn live_tui_relaunch_does_not_double_start_existing_services() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = E2e::new("relaunch");
    env.start();
    env.wait_for(
        "initial frame",
        |s| s.contains("alpha") && s.contains("focus services"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha autostart output",
        || env.exact_line_count("alpha", "alpha-ready") >= 1,
        Duration::from_secs(8),
    );
    let runs_before = env.exact_line_count("alpha", "alpha-ready");

    env.send_keys(&["q"]);
    env.wait_until(
        "first tux exit",
        || !env.has_session(&env.driver),
        Duration::from_secs(5),
    );
    assert!(env.has_session(&env.service_session));

    env.start();
    env.wait_for(
        "relaunched TUI frame",
        |s| s.contains("alpha") && s.contains("focus services"),
        Duration::from_secs(8),
    );
    env.wait_for(
        "existing alpha still running",
        |s| s.contains("alpha") && s.contains("● running"),
        Duration::from_secs(5),
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        env.exact_line_count("alpha", "alpha-ready"),
        runs_before,
        "relaunch must not autostart an existing service again"
    );

    env.send_keys(&["q"]);
    env.wait_until(
        "second tux exit",
        || !env.has_session(&env.driver),
        Duration::from_secs(5),
    );
    assert!(env.has_session(&env.service_session));
}

#[test]
fn plain_pty_attach_resize_detach_and_quit() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let python = Command::new("python3")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !python {
        eprintln!("skipping: python3 not available");
        return;
    }
    let env = E2e::new("pty");
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("pty_plain_attach.py");
    let out = Command::new("python3")
        .arg(&script)
        .arg(env!("CARGO_BIN_EXE_tux"))
        .arg(env.dir.join("tux.yaml"))
        .arg(&env.socket)
        .arg(&env.service_session)
        .output()
        .expect("failed to run PTY helper");
    assert!(
        out.status.success(),
        "plain PTY helper failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("PTY_OK"), "{stdout}");
    assert!(
        env.has_session(&env.service_session),
        "q must leave services up after plain PTY run"
    );
}

#[test]
fn live_tui_custom_detach_key_binds_and_detaches() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = E2e::new("customdetach");
    let cfg_path = env.dir.join("tux.yaml");
    let cfg = fs::read_to_string(&cfg_path).unwrap();
    fs::write(
        &cfg_path,
        cfg.replace(
            "stop_timeout_secs: 2\n",
            "stop_timeout_secs: 2\ndetach_key: M-x\n",
        ),
    )
    .unwrap();
    env.start();
    env.wait_for(
        "initial frame",
        |s| s.contains("alpha") && s.contains("focus services"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha autostart output",
        || env.exact_line_count("alpha", "alpha-ready") >= 1,
        Duration::from_secs(8),
    );

    env.send_keys(&["Enter"]);
    env.wait_for(
        "custom detach hint",
        |s| s.contains("Alt+x: back to tux"),
        Duration::from_secs(8),
    );
    env.send_keys(&["M-x"]);
    env.wait_for(
        "TUI restored after custom detach",
        |s| s.contains("focus services") && s.contains("tux.yaml"),
        Duration::from_secs(8),
    );
    env.send_keys(&["q"]);
    env.wait_until(
        "tux exit after custom detach",
        || !env.has_session(&env.driver),
        Duration::from_secs(5),
    );
    assert!(env.has_session(&env.service_session));
}
