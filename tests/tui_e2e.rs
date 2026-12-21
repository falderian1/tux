use std::fs;
use std::os::unix::fs::PermissionsExt;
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
            "{{\"session\": \"{}\", \"socket\": \"{}\", \"stop_timeout_secs\": 2, \"services\": [{{\"name\": \"alpha\", \"cwd\": \"{cwd}\", \"cmd\": \"sh -c 'echo alpha-ready; sleep 300'\", \"autostart\": true}}, {{\"name\": \"beta\", \"cwd\": \"{cwd}\", \"cmd\": \"sh -c 'echo beta-ready; sleep 300'\"}}]}}",
            me.service_session, me.socket
        );
        fs::write(me.dir.join("tux.json"), cfg).unwrap();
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
        self.start_with_editor(None);
    }

    fn start_with_editor(&self, editor: Option<&str>) {
        let bin = env!("CARGO_BIN_EXE_tux");
        let cfg = self.dir.join("tux.json");
        let mut cmd = Command::new("tmux");
        cmd.env("TERM", "xterm-256color").env_remove("VISUAL");
        if let Some(editor) = editor {
            cmd.env("EDITOR", editor);
        }
        let out = cmd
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
fn live_tui_reports_crash_and_starts_again() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = E2e::new("crash");
    let dir = env.dir.to_string_lossy();
    let cfg = format!(
        "{{\"session\": \"{}\", \"socket\": \"{}\", \"stop_timeout_secs\": 2, \"services\": [{{\"name\": \"crashy\", \"cwd\": \"{dir}\", \"cmd\": \"sh -c 'if [ -f run ]; then echo recovered; sleep 60; else touch run; echo boom; exit 7; fi'\", \"autostart\": true}}]}}",
        env.service_session, env.socket
    );
    fs::write(env.dir.join("tux.json"), cfg).unwrap();
    env.start();
    env.wait_for(
        "crashed status",
        |s| s.contains("▲") && s.contains("crashed") && s.contains("exit 7"),
        Duration::from_secs(8),
    );
    env.wait_for(
        "crash output",
        |s| s.contains("boom"),
        Duration::from_secs(5),
    );
    env.send_keys(&["s"]);
    env.wait_for(
        "restarted after crash",
        |s| s.contains("● running") && s.contains("recovered") && !s.contains("crashed"),
        Duration::from_secs(8),
    );
    env.send_keys(&["q"]);
    env.wait_until(
        "tux exit after crash test",
        || !env.has_session(&env.driver),
        Duration::from_secs(5),
    );
}

#[test]
fn live_tui_reloads_config_adds_removes_and_rejects_invalid() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = E2e::new("reload");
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
    assert_eq!(env.exact_line_count("alpha", "alpha-ready"), 1);

    let cwd = env.dir.to_string_lossy();
    let next_cfg = format!(
        "{{\"session\": \"{}\", \"socket\": \"{}\", \"stop_timeout_secs\": 2, \"services\": [{{\"name\": \"alpha\", \"cwd\": \"{cwd}\", \"cmd\": \"sh -c 'echo alpha-ready; sleep 300'\", \"autostart\": true}}, {{\"name\": \"gamma\", \"cwd\": \"{cwd}\", \"cmd\": \"sh -c 'echo gamma-ready; sleep 300'\", \"autostart\": true}}]}}",
        env.service_session, env.socket
    );
    fs::write(env.dir.join("tux.json"), &next_cfg).unwrap();
    env.send_text("R");
    env.wait_for(
        "reload applied",
        |s| s.contains("gamma") && !s.contains("beta") && s.contains("config reloaded"),
        Duration::from_secs(8),
    );
    assert_eq!(
        env.exact_line_count("alpha", "alpha-ready"),
        1,
        "existing service must not restart on reload"
    );
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        env.exact_line_count("gamma", "gamma-ready"),
        0,
        "new service must not autostart on reload"
    );
    let out = env.tmux(&[
        "list-windows",
        "-t",
        &format!("={}", env.service_session),
        "-F",
        "#{window_name}",
    ]);
    let windows = String::from_utf8_lossy(&out.stdout);
    assert!(!windows.lines().any(|w| w == "beta"), "{windows}");
    assert!(windows.lines().any(|w| w == "alpha"), "{windows}");
    assert!(windows.lines().any(|w| w == "gamma"), "{windows}");

    fs::write(
        env.dir.join("tux.json"),
        "{\"session\": \"broken\", \"services\": [{\"name\": \"x\", \"cmd\": \"\"}]}",
    )
    .unwrap();
    env.send_text("R");
    env.wait_for(
        "reload error shown",
        |s| s.contains("reload failed") && s.contains("gamma") && !s.contains("broken"),
        Duration::from_secs(5),
    );
    env.send_keys(&["q"]);
    env.wait_until(
        "tux exit after reload test",
        || !env.has_session(&env.driver),
        Duration::from_secs(5),
    );
}

#[test]
fn live_tui_raw_config_editor_saves_and_reloads_without_restart() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = E2e::new("rawedit");
    let editor = env.dir.join("fake-editor.sh");
    fs::write(
        &editor,
        "#!/bin/sh\nsed -i 's/alpha-ready/alpha-edited/g' \"$1\"\n",
    )
    .unwrap();
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o755)).unwrap();
    env.start_with_editor(Some(editor.to_str().unwrap()));
    env.wait_for(
        "initial frame",
        |s| s.contains("alpha") && s.contains("focus services"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha initial output",
        || env.exact_line_count("alpha", "alpha-ready") >= 1,
        Duration::from_secs(8),
    );

    env.send_keys(&["E"]);
    env.wait_until(
        "raw config saved",
        || {
            fs::read_to_string(env.dir.join("tux.json"))
                .map(|s| s.contains("alpha-edited"))
                .unwrap_or(false)
        },
        Duration::from_secs(8),
    );
    env.wait_for(
        "raw edit saved status",
        |s| s.contains("edit saved") && s.contains("config reloaded"),
        Duration::from_secs(5),
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        env.exact_line_count("alpha", "alpha-edited"),
        0,
        "raw config save must not auto-restart running services"
    );

    env.send_keys(&["r"]);
    env.wait_until(
        "alpha restarted with raw-edited command",
        || env.exact_line_count("alpha", "alpha-edited") >= 1,
        Duration::from_secs(10),
    );
    env.send_keys(&["q"]);
    env.wait_until(
        "tux exit after raw edit test",
        || !env.has_session(&env.driver),
        Duration::from_secs(5),
    );
}

#[test]
fn live_tui_editor_saves_and_restarts_edited_service() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = E2e::new("editrestart");
    let dir = env.dir.to_string_lossy();
    let cfg = format!(
        "{{\"session\": \"{}\", \"socket\": \"{}\", \"services\": [{{\"name\": \"alpha\", \"cwd\": \"{dir}\", \"cmd\": \"sh -c 'echo alpha-v1; sleep 300'\", \"autostart\": true}}]}}",
        env.service_session, env.socket
    );
    fs::write(env.dir.join("tux.json"), cfg).unwrap();
    env.start();
    env.wait_for(
        "initial frame",
        |s| s.contains("alpha") && s.contains("focus services"),
        Duration::from_secs(8),
    );
    env.wait_until(
        "alpha v1 output",
        || env.exact_line_count("alpha", "alpha-v1") >= 1,
        Duration::from_secs(8),
    );

    env.send_text("e");
    env.wait_for(
        "service editor open",
        |s| s.contains("edit service: alpha") && s.contains("cmd"),
        Duration::from_secs(5),
    );
    env.send_keys(&["Down", "Enter", "C-u"]);
    env.send_text("sh -c 'echo alpha-v2; sleep 300'");
    env.send_keys(&["Enter"]);
    env.send_keys(&["C-s"]);
    env.wait_until(
        "edited service restarted with new command",
        || env.exact_line_count("alpha", "alpha-v2") >= 1,
        Duration::from_secs(10),
    );
    let saved = fs::read_to_string(env.dir.join("tux.json")).unwrap();
    assert!(saved.contains("alpha-v2"), "{saved}");
    env.send_keys(&["q"]);
    env.wait_until(
        "tux exit after edit test",
        || !env.has_session(&env.driver),
        Duration::from_secs(5),
    );
}

#[test]
fn live_tui_palette_bulk_actions_and_theme() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = E2e::new("bulk");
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
        "beta starts idle",
        |s| s.contains("● 1 running") && s.contains("○ 1 idle"),
        Duration::from_secs(8),
    );

    // Start all through the palette.
    env.send_keys(&["C-p"]);
    env.wait_for(
        "palette open",
        |s| s.contains("command palette"),
        Duration::from_secs(5),
    );
    env.send_text("start all");
    env.send_keys(&["Enter"]);
    env.wait_for(
        "start all starts beta",
        |s| s.contains("● 2 running"),
        Duration::from_secs(8),
    );

    // Restart all should re-run the autostart commands.
    env.send_keys(&["C-p"]);
    env.wait_for(
        "palette open for restart",
        |s| s.contains("command palette"),
        Duration::from_secs(5),
    );
    env.send_text("restart all");
    env.send_keys(&["Enter"]);
    env.wait_until(
        "restart all reran both commands",
        || {
            env.exact_line_count("alpha", "alpha-ready") >= 2
                && env.exact_line_count("beta", "beta-ready") >= 2
        },
        Duration::from_secs(10),
    );

    // Stop all should leave both services idle.
    env.send_keys(&["C-p"]);
    env.wait_for(
        "palette open for stop",
        |s| s.contains("command palette"),
        Duration::from_secs(5),
    );
    env.send_text("stop all");
    env.send_keys(&["Enter"]);
    env.wait_for(
        "stop all idles services",
        |s| s.contains("○ 2 idle"),
        Duration::from_secs(10),
    );

    // Cycle theme via palette.
    env.send_keys(&["C-p"]);
    env.wait_for(
        "palette open for theme",
        |s| s.contains("command palette"),
        Duration::from_secs(5),
    );
    env.send_text("theme");
    env.send_keys(&["Enter"]);
    env.wait_for(
        "theme cycled",
        |s| s.contains("theme: dark"),
        Duration::from_secs(5),
    );

    // Kill all opens the confirmation modal; Esc cancels.
    env.send_keys(&["C-p"]);
    env.wait_for(
        "palette open for kill",
        |s| s.contains("command palette"),
        Duration::from_secs(5),
    );
    env.send_text("kill session");
    env.send_keys(&["Enter"]);
    env.wait_for(
        "kill modal from palette",
        |s| s.contains("Kill session and all services?"),
        Duration::from_secs(5),
    );
    env.send_keys(&["Escape"]);
    env.wait_for(
        "kill modal cancelled",
        |s| !s.contains("Kill session and all services?"),
        Duration::from_secs(5),
    );
    env.send_keys(&["q"]);
    env.wait_until(
        "tux exit after palette test",
        || !env.has_session(&env.driver),
        Duration::from_secs(5),
    );
}
