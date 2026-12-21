use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{mpsc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tux::config::{self, Config};
use tux::poller::{self, PollCmd, PollMsg};
use tux::state::{self, Action, Op, ServiceState};
use tux::tmux::{self, Tmux};

fn tmux_available() -> bool {
    Command::new("tmux")
        .arg("-V")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

static TEST_LOCK: Mutex<()> = Mutex::new(());

struct TestEnv {
    dir: PathBuf,
    socket: String,
    _guard: MutexGuard<'static, ()>,
}

impl TestEnv {
    fn new(tag: &str) -> Self {
        let guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("tux-it-{}-{}-{}", tag, std::process::id(), nanos));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let socket = format!("tux-test-{}-{}", tag, std::process::id());
        let _ = Command::new("tmux")
            .args(["-L", &socket, "kill-server"])
            .output();
        Self {
            dir,
            socket,
            _guard: guard,
        }
    }
    fn write_cfg(&self, body: &str) -> PathBuf {
        let p = self.dir.join("tux.json");
        fs::write(&p, body).unwrap();
        p
    }
    fn config(&self) -> Config {
        config::load(&self.dir.join("tux.json")).unwrap()
    }
    fn tmux(&self) -> Tmux {
        Tmux::new(Some(self.socket.clone()))
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = Command::new("tmux")
            .args(["-L", &self.socket, "kill-server"])
            .output();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn wait_until<F: FnMut() -> bool>(mut f: F, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    f()
}

#[test]
fn bootstrap_reconcile_autostart() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("boot");
    let dir = env.dir.to_string_lossy().replace('\'', "''");
    env.write_cfg(&format!(
        "{{\"session\": \"s1\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"echo ran > marker_a\", \"autostart\": true}}, {{\"name\": \"b\", \"cwd\": \"{dir}\", \"cmd\": \"echo ran > marker_b\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = tmux::reconcile(&tmux, &cfg).unwrap();
    assert_eq!(rec.created, vec![true, true]);
    assert_eq!(rec.ids.iter().filter(|x| x.is_some()).count(), 2);
    // only autostart service started
    let svc = &cfg.services[0];
    let pane = env_pane(&rec, 0);
    tmux::start_service(&tmux, &svc.cwd.to_string_lossy(), &svc.cmd, &pane).unwrap();
    assert!(wait_until(
        || env.dir.join("marker_a").exists(),
        Duration::from_secs(5)
    ));
    assert!(!env.dir.join("marker_b").exists());

    // Reconcile existing: nothing created, nothing restarted
    fs::remove_file(env.dir.join("marker_a")).unwrap();
    let rec2 = tmux::reconcile(&tmux, &cfg).unwrap();
    assert_eq!(rec2.created, vec![false, false]);
    assert_eq!(rec2.ids, rec.ids);
    std::thread::sleep(Duration::from_millis(500));
    assert!(!env.dir.join("marker_a").exists());

    // Add service c: only c created
    env.write_cfg(&format!(
        "{{\"session\": \"s1\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"echo ran > marker_a\", \"autostart\": true}}, {{\"name\": \"b\", \"cwd\": \"{dir}\", \"cmd\": \"echo ran > marker_b\"}}, {{\"name\": \"c\", \"cwd\": \"{dir}\", \"cmd\": \"echo ran > marker_c\"}}]}}",
        env.socket
    ));
    let cfg3 = env.config();
    let rec3 = tmux::reconcile(&tmux, &cfg3).unwrap();
    assert_eq!(rec3.created, vec![false, false, true]);
    assert!(rec3.ids[2].is_some());
    assert!(!env.dir.join("marker_a").exists());
}

fn env_pane(rec: &tmux::Reconcile, i: usize) -> String {
    rec.ids[i].as_ref().unwrap().1.clone()
}

#[test]
fn running_stop_idle_restart() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("run");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"s2\", \"socket\": \"{}\", \"services\": [{{\"name\": \"sleeper\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\", \"autostart\": true}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = tmux::reconcile(&tmux, &cfg).unwrap();
    let svc = &cfg.services[0];
    let pane = env_pane(&rec, 0);
    let cwd = svc.cwd.to_string_lossy();
    tmux::start_service(&tmux, &cwd, &svc.cmd, &pane).unwrap();

    let running = || -> bool {
        let panes = tmux.poll_panes(&cfg.session).unwrap();
        let obs = panes.iter().find(|p| p.pane_id == pane);
        matches!(state::classify(obs), ServiceState::Running(c) if c.starts_with("sleep"))
    };
    assert!(
        wait_until(running, Duration::from_secs(5)),
        "service did not become Running"
    );

    // Stop: Ctrl+C returns to prompt (Idle)
    tmux.send_key(&pane, "C-c").unwrap();
    let idle = || -> bool {
        let panes = tmux.poll_panes(&cfg.session).unwrap();
        let obs = panes.iter().find(|p| p.pane_id == pane);
        matches!(state::classify(obs), ServiceState::Idle)
    };
    assert!(
        wait_until(idle, Duration::from_secs(5)),
        "did not return to Idle"
    );

    // Start again -> Running
    tmux::start_service(&tmux, &cwd, &svc.cmd, &pane).unwrap();
    assert!(
        wait_until(running, Duration::from_secs(5)),
        "restart did not run command again"
    );
    tmux.send_key(&pane, "C-c").unwrap();
    assert!(wait_until(idle, Duration::from_secs(5)));
}

#[test]
fn service_ignoring_ctrl_c_reaches_slow_stop() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("slow");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"s3\", \"socket\": \"{}\", \"services\": [{{\"name\": \"stubborn\", \"cwd\": \"{dir}\", \"cmd\": \"bash -c 'trap \\\"\\\" INT; while true; do sleep 1; done'\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = tmux::reconcile(&tmux, &cfg).unwrap();
    let svc = &cfg.services[0];
    let pane = env_pane(&rec, 0);
    let cwd = svc.cwd.to_string_lossy();
    tmux::start_service(&tmux, &cwd, &svc.cmd, &pane).unwrap();

    let observe = || -> ServiceState {
        let panes = tmux.poll_panes(&cfg.session).unwrap();
        let obs = panes.iter().find(|p| p.pane_id == pane);
        state::classify(obs)
    };
    assert!(wait_until(
        || matches!(observe(), ServiceState::Running(_)),
        Duration::from_secs(5)
    ));
    let now = Instant::now();
    tmux.send_key(&pane, "C-c").unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    let observed = observe();
    assert!(
        matches!(observed, ServiceState::Running(_)),
        "expected still running, got {observed:?}"
    );
    let timeout = Duration::from_secs(1);
    let (st, op, acts) = state::advance(
        ServiceState::Running("bash".into()),
        Op::Stopping {
            since: now,
            restart: false,
        },
        observed,
        Instant::now(),
        timeout,
    );
    assert!(matches!(st, ServiceState::Running(_)));
    assert!(matches!(op, Op::Stopping { .. }));
    assert!(acts.iter().any(|a| matches!(a, Action::SlowNotice { .. })));
}

#[test]
fn cli_help_version_and_missing_config() {
    let bin = env!("CARGO_BIN_EXE_tux");
    let version = Command::new(bin).arg("--version").output().unwrap();
    assert!(version.status.success());
    let stdout = String::from_utf8_lossy(&version.stdout);
    assert!(stdout.contains("tux"), "{stdout}");

    let help = Command::new(bin).arg("--help").output().unwrap();
    assert!(help.status.success());
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("up"), "{stdout}");
    assert!(stdout.contains("down"), "{stdout}");
    assert!(stdout.contains("--config"), "{stdout}");

    let missing = Command::new(bin)
        .args(["-c", "/definitely/missing/tux.json", "up"])
        .output()
        .unwrap();
    assert!(!missing.status.success());
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("cannot read config"), "{stderr}");

    let bogus = Command::new(bin).arg("--bogus").output().unwrap();
    assert_eq!(bogus.status.code(), Some(1));
    assert!(!bogus.stderr.is_empty());
    let bare_c = Command::new(bin).arg("-c").output().unwrap();
    assert_eq!(bare_c.status.code(), Some(1));
    assert!(!bare_c.stderr.is_empty());
    assert_eq!(version.status.code(), Some(0));
    assert_eq!(help.status.code(), Some(0));
}

#[test]
fn cli_up_and_down() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("cli");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"s4\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 20\", \"autostart\": true}}, {{\"name\": \"b\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 20\"}}]}}",
        env.socket
    ));
    let bin = env!("CARGO_BIN_EXE_tux");
    let out = Command::new(bin)
        .args(["-c", env.dir.join("tux.json").to_str().unwrap(), "up"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "up failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("a: started"), "{stdout}");
    assert!(stdout.contains("b: created"), "{stdout}");

    let out2 = Command::new(bin)
        .args(["-c", env.dir.join("tux.json").to_str().unwrap(), "up"])
        .output()
        .unwrap();
    assert!(out2.status.success());
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(stdout2.contains("a: existing"), "{stdout2}");
    assert!(stdout2.contains("b: existing"), "{stdout2}");

    let down = Command::new(bin)
        .args(["-c", env.dir.join("tux.json").to_str().unwrap(), "down"])
        .output()
        .unwrap();
    assert!(
        down.status.success(),
        "{}",
        String::from_utf8_lossy(&down.stderr)
    );
    assert!(!env.tmux().has_session("s4").unwrap());
    // down again is still 0
    let down2 = Command::new(bin)
        .args(["-c", env.dir.join("tux.json").to_str().unwrap(), "down"])
        .output()
        .unwrap();
    assert!(down2.status.success());
    let _ = Path::new(&env.dir);
}

fn capture_text(text: &ratatui::text::Text<'_>) -> String {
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
fn poller_stale_socket_reports_empty_panes_and_shuts_down() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("pollstale");
    let (tx_cmd, rx_cmd) = mpsc::channel();
    let (tx_msg, rx_msg) = mpsc::channel();
    let handle = poller::spawn(env.tmux(), "nonexistent".into(), 100, rx_cmd, tx_msg);

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut got_empty = false;
    while Instant::now() < deadline && !got_empty {
        match rx_msg.recv_timeout(Duration::from_millis(200)) {
            Ok(PollMsg::SessionLost) => got_empty = true,
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(got_empty, "stale socket should report SessionLost");

    let observe_until = Instant::now() + Duration::from_millis(1000);
    while Instant::now() < observe_until {
        if let Ok(PollMsg::SessionLost) = rx_msg.recv_timeout(Duration::from_millis(100)) {
            panic!("SessionLost must be emitted only once per outage");
        }
    }

    tx_cmd.send(PollCmd::Shutdown).unwrap();
    handle.join().unwrap();
    assert!(matches!(
        rx_msg.recv_timeout(Duration::from_millis(200)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
}

#[test]
fn poller_pause_resume_capture_resize_and_shutdown() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("poll");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"sp\", \"socket\": \"{}\", \"services\": [{{\"name\": \"sleeper\", \"cwd\": \"{dir}\", \"cmd\": \"sh -c 'echo poller-ready; sleep 30'\", \"autostart\": true}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = tmux::reconcile(&tmux, &cfg).unwrap();
    let (window_id, pane_id) = rec.ids[0].clone().unwrap();
    let svc = &cfg.services[0];
    let cwd = svc.cwd.to_string_lossy();
    tmux::start_service(&tmux, &cwd, &svc.cmd, &pane_id).unwrap();

    let (tx_cmd, rx_cmd) = mpsc::channel();
    let (tx_msg, rx_msg) = mpsc::channel();
    let handle = poller::spawn(tmux, cfg.session.clone(), 100, rx_cmd, tx_msg);
    tx_cmd.send(PollCmd::Resize { cols: 80, rows: 24 }).unwrap();
    tx_cmd
        .send(PollCmd::Select {
            window_id,
            pane_id: pane_id.clone(),
        })
        .unwrap();

    let mut got_panes = false;
    let mut got_ready = false;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && !(got_panes && got_ready) {
        match rx_msg.recv_timeout(Duration::from_millis(200)) {
            Ok(PollMsg::Panes(panes)) => {
                if panes.iter().any(|p| p.pane_id == pane_id) {
                    got_panes = true;
                }
            }
            Ok(PollMsg::Capture {
                pane_id: p,
                text,
                lines,
                ..
            }) if p == pane_id => {
                if capture_text(&text).contains("poller-ready") {
                    assert!(lines >= 1);
                    got_ready = true;
                }
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(got_panes, "did not receive Panes for service pane");
    assert!(got_ready, "did not receive Capture with service output");

    let mut resized = false;
    for _ in 0..40 {
        let out = Command::new("tmux")
            .args([
                "-L",
                &env.socket,
                "list-windows",
                "-t",
                "=sp",
                "-F",
                "#{window_width}|#{window_height}",
            ])
            .output()
            .unwrap();
        if String::from_utf8_lossy(&out.stdout).trim() == "80|24" {
            resized = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        resized,
        "poller Resize did not resize the tmux window to 80x24"
    );

    let (tx_pause, rx_pause) = mpsc::channel();
    tx_cmd.send(PollCmd::Pause(tx_pause)).unwrap();
    rx_pause.recv_timeout(Duration::from_secs(1)).unwrap();
    std::thread::sleep(Duration::from_millis(350));
    while rx_msg.try_recv().is_ok() {}
    assert!(
        rx_msg.recv_timeout(Duration::from_millis(600)).is_err(),
        "paused poller sent a message"
    );

    tx_cmd.send(PollCmd::Resume).unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut resumed = false;
    while Instant::now() < deadline && !resumed {
        match rx_msg.recv_timeout(Duration::from_millis(200)) {
            Ok(PollMsg::Capture {
                pane_id: p, text, ..
            }) if p == pane_id => {
                if capture_text(&text).contains("poller-ready") {
                    resumed = true;
                }
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(resumed, "Resume did not force a fresh capture");

    tx_cmd.send(PollCmd::CaptureNow).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut forced = false;
    while Instant::now() < deadline && !forced {
        match rx_msg.recv_timeout(Duration::from_millis(200)) {
            Ok(PollMsg::Capture { pane_id: p, .. }) if p == pane_id => forced = true,
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(forced, "CaptureNow did not force a capture");

    tx_cmd.send(PollCmd::Shutdown).unwrap();
    handle.join().unwrap();
}

#[test]
fn poller_stops_when_command_channel_disconnects() {
    let env = TestEnv::new("polldrop");
    let (tx_cmd, rx_cmd) = mpsc::channel();
    drop(tx_cmd);
    let (tx_msg, _rx_msg) = mpsc::channel();
    let handle = poller::spawn(env.tmux(), "s".into(), 100, rx_cmd, tx_msg);
    handle.join().unwrap();
}

#[test]
fn detach_key_conflict_aborts_reconcile() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("conflict");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"sc\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let out = Command::new("tmux")
        .args([
            "-L",
            &env.socket,
            "new-session",
            "-d",
            "-s",
            "holder",
            "sleep",
            "30",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = Command::new("tmux")
        .args([
            "-L",
            &env.socket,
            "bind-key",
            "-T",
            "root",
            "C-q",
            "display-message",
            "custom",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    let err = tmux::reconcile(&tmux, &cfg).unwrap_err().to_string();
    assert!(err.contains("already bound"), "{err}");
    assert!(
        !tmux.has_session("sc").unwrap(),
        "conflict must not create the service session"
    );
}

#[test]
fn pane_usage_reports_running_process() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("usage");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"suse\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = tmux::reconcile(&tmux, &cfg).unwrap();
    let (_, pane) = rec.ids[0].clone().unwrap();
    let cwd = cfg.services[0].cwd.to_string_lossy();
    tmux::start_service(&tmux, &cwd, "sleep 30", &pane).unwrap();
    assert!(
        wait_until(
            || {
                let panes = tmux.poll_panes(&cfg.session).unwrap_or_default();
                tmux.pane_usage(&panes)
                    .and_then(|u| u.get(&pane).copied())
                    .map(|u| u.rss_kb > 0)
                    .unwrap_or(false)
            },
            Duration::from_secs(5)
        ),
        "no usage reported for sleeping service"
    );
}

#[test]
fn auto_dotenv_inline_env_and_shell_apply_to_window() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("envshell");
    let svc_dir = env.dir.join("svc");
    fs::create_dir_all(&svc_dir).unwrap();
    fs::write(svc_dir.join(".env"), "AUTO=auto-val\nOVERRIDE=file-val\n").unwrap();
    env.write_cfg(&format!(
        "{{\"session\": \"sshell\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{}\", \"cmd\": \"sh -c 'printf \\\"%s|%s|%s\\\" \\\"$AUTO\\\" \\\"$OVERRIDE\\\" \\\"$INLINE\\\" > marker; sleep 5'\", \"env\": {{\"OVERRIDE\": \"inline-val\", \"INLINE\": \"inline-ok\"}}, \"shell\": \"sh\"}}]}}",
        env.socket,
        svc_dir.to_string_lossy()
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = tmux::reconcile(&tmux, &cfg).unwrap();
    let (_, pane) = rec.ids[0].clone().unwrap();
    assert!(
        wait_until(
            || tmux
                .pane_current_command(&pane)
                .map(|c| c == "sh")
                .unwrap_or(false),
            Duration::from_secs(10)
        ),
        "custom shell was not started"
    );
    let cwd = cfg.services[0].cwd.to_string_lossy();
    tmux::start_service(&tmux, &cwd, &cfg.services[0].cmd, &pane).unwrap();
    let marker = svc_dir.join("marker");
    assert!(
        wait_until(|| marker.exists(), Duration::from_secs(5)),
        "marker not created"
    );
    assert_eq!(
        fs::read_to_string(&marker).unwrap(),
        "auto-val|inline-val|inline-ok"
    );
}

#[test]
fn cli_profile_limits_services_and_status_json_works() {
    let env = TestEnv::new("profile");
    let dir = env.dir.to_string_lossy();
    let cfg_path = env.write_cfg(&format!(
        "{{\"session\": \"sprof\", \"socket\": \"{}\", \"profiles\": {{\"backend\": [\"backend\"], \"all\": [\"a\", \"b\"]}}, \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\", \"groups\": [\"backend\"]}}, {{\"name\": \"b\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\", \"groups\": [\"frontend\"]}}]}}",
        env.socket
    ));
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");
    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "--profile", "backend", "status", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"name\":\"a\""), "{stdout}");
    assert!(!stdout.contains("\"name\":\"b\""), "{stdout}");

    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "--profile", "all", "status", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"name\":\"a\""), "{stdout}");
    assert!(stdout.contains("\"name\":\"b\""), "{stdout}");

    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "--profile", "missing", "status", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown profile"));
}

#[test]
fn poller_reports_health_for_configured_port() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("health");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"shealth\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    tmux::reconcile(&tmux, &cfg).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx_cmd, rx_cmd) = mpsc::channel();
    let (tx_msg, rx_msg) = mpsc::channel();
    let handle = poller::spawn(tmux, cfg.session.clone(), 100, rx_cmd, tx_msg);
    tx_cmd
        .send(PollCmd::HealthConfig(vec![("a".into(), port)]))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut ready = false;
    while Instant::now() < deadline && !ready {
        if let Ok(PollMsg::Health(map)) = rx_msg.recv_timeout(Duration::from_millis(200)) {
            ready = map.get("a").copied().unwrap_or(false);
        }
    }
    drop(listener);
    tx_cmd.send(PollCmd::Shutdown).unwrap();
    handle.join().unwrap();
    assert!(ready, "healthy port was not reported ready");
}

#[test]
fn cli_workspace_registry_works_from_any_directory() {
    let env = TestEnv::new("wscli");
    let dir = env.dir.to_string_lossy();
    let project = env.dir.join("project");
    fs::create_dir_all(&project).unwrap();
    let cfg_a = project.join("tux.json");
    fs::write(
        &cfg_a,
        format!(
            r#"{{"session":"sws","socket":"{}","services":[{{"name":"a","cwd":"{dir}","cmd":"sleep 30"}}]}}"#,
            env.socket
        ),
    )
    .unwrap();
    let cfg_b = env.dir.join("other.json");
    fs::write(
        &cfg_b,
        format!(
            r#"{{"session":"sws2","socket":"{}","services":[{{"name":"b","cwd":"{dir}","cmd":"sleep 30"}}]}}"#,
            env.socket
        ),
    )
    .unwrap();
    let xdg = env.dir.join("xdg");
    let registry = xdg.join("tux").join("workspaces");
    fs::create_dir_all(registry.parent().unwrap()).unwrap();
    fs::write(&registry, format!("{}\n", cfg_a.display())).unwrap();
    let empty = env.dir.join("empty");
    fs::create_dir_all(&empty).unwrap();
    let bin = env!("CARGO_BIN_EXE_tux");

    let out = Command::new(bin)
        .current_dir(&empty)
        .env("XDG_CONFIG_HOME", &xdg)
        .args(["--workspaces", "status", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "workspace status failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"session\":\"sws\""), "{stdout}");
    assert!(stdout.contains("\"name\":\"a\""), "{stdout}");

    fs::write(
        &registry,
        format!("{}\n{}\n", cfg_a.display(), cfg_b.display()),
    )
    .unwrap();
    let out = Command::new(bin)
        .current_dir(&empty)
        .env("XDG_CONFIG_HOME", &xdg)
        .args(["--workspaces", "status", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("multiple workspaces"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn log_dir_pipes_service_output_to_files() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("logtee");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"slog\", \"socket\": \"{}\", \"log_dir\": \"logs\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    assert_eq!(cfg.log_dir, Some(env.dir.join("logs")));
    let tmux = env.tmux();
    let rec = tmux::reconcile(&tmux, &cfg).unwrap();
    let (_, pane) = rec.ids[0].clone().unwrap();
    tmux::start_tracked_service(
        &tmux,
        &cfg.session,
        "a",
        &dir,
        "printf 'logged-line\\n'; sleep 5",
        &pane,
    )
    .unwrap();
    let log_path = tmux::service_log_path(cfg.log_dir.as_ref().unwrap(), &cfg.session, "a");
    assert!(
        wait_until(
            || std::fs::read_to_string(&log_path)
                .map(|s| s.contains("logged-line"))
                .unwrap_or(false),
            Duration::from_secs(5)
        ),
        "log tee did not write {}",
        log_path.display()
    );
}

#[test]
fn cli_status_start_and_stop_shortcuts() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("clistatus");
    let dir = env.dir.to_string_lossy();
    let cfg_path = env.write_cfg(&format!(
        "{{\"session\": \"scli\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sh -c 'echo cli-ready; sleep 30'\"}}, {{\"name\": \"b\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");
    let status_json = || -> String {
        let out = Command::new(bin)
            .args(["-c", &cfg_arg, "status", "--json"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "status failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert!(status_json().contains("\"state\":\"missing\""));

    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "start", "a"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("a: start sent"));
    assert!(
        wait_until(
            || {
                let s = status_json();
                s.contains("\"name\":\"a\"") && s.contains("\"state\":\"running\"")
            },
            Duration::from_secs(5)
        ),
        "status never reported a running: {}",
        status_json()
    );

    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "stop", "a"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stop failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("a: stop sent"));
    assert!(
        wait_until(
            || {
                let s = status_json();
                s.contains("\"name\":\"a\"") && s.contains("\"state\":\"idle\"")
            },
            Duration::from_secs(5)
        ),
        "status never reported a idle: {}",
        status_json()
    );

    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "attach", "nope"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown service"));
}

#[test]
fn start_tracked_service_records_exit_codes() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("tracked");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"strack\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = tmux::reconcile(&tmux, &cfg).unwrap();
    let (_, pane) = rec.ids[0].clone().unwrap();
    let status = tmux::exit_status_path(&tmux, &cfg.session, "a");
    tmux::clear_exit_status(&tmux, &cfg.session, "a");

    tmux::start_tracked_service(&tmux, &cfg.session, "a", &dir, "sh -c 'exit 7'", &pane).unwrap();
    assert!(
        wait_until(
            || tmux::read_exit_status(&status) == Some(7),
            Duration::from_secs(5)
        ),
        "tracked command did not record exit 7"
    );

    tmux::start_tracked_service(
        &tmux,
        &cfg.session,
        "a",
        &dir,
        "sh -c 'printf ok > marker; exit 0'",
        &pane,
    )
    .unwrap();
    assert!(wait_until(
        || env.dir.join("marker").exists(),
        Duration::from_secs(5)
    ));
    assert!(wait_until(
        || tmux::read_exit_status(&status) == Some(0),
        Duration::from_secs(5)
    ));

    tmux::clear_exit_status(&tmux, &cfg.session, "a");
    assert!(!status.exists());
}

#[test]
fn start_service_changes_cwd_before_running_command() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("cwd");
    let sub = env.dir.join("sub");
    fs::create_dir_all(&sub).unwrap();
    let sub = fs::canonicalize(&sub).unwrap();
    let sub_str = sub.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"scwd\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{sub_str}\", \"cmd\": \"echo x\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = tmux::reconcile(&tmux, &cfg).unwrap();
    let (_, pane) = rec.ids[0].clone().unwrap();
    tmux.send_line(&pane, "cd /").unwrap();
    assert!(
        wait_until(
            || tmux.pane_current_path(&pane).unwrap() == "/",
            Duration::from_secs(5)
        ),
        "pane did not enter / before start_service"
    );

    tmux::start_service(&tmux, &sub_str, "pwd > marker", &pane).unwrap();
    let marker = sub.join("marker");
    assert!(
        wait_until(|| marker.exists(), Duration::from_secs(5)),
        "command did not run in configured cwd"
    );
    let printed = fs::canonicalize(fs::read_to_string(&marker).unwrap().trim()).unwrap();
    assert_eq!(printed, sub);
}

#[test]
fn detach_key_m1_is_not_overwritten_by_window_keys() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("m1");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"sm1\", \"socket\": \"{}\", \"detach_key\": \"M-1\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}, {{\"name\": \"b\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    tmux::reconcile(&tmux, &cfg).unwrap();
    let m1 = tmux.list_keys("root", "M-1").unwrap();
    assert!(m1.contains("detach-client"), "{m1}");
    assert!(!m1.contains("select-window"), "{m1}");
    let m2 = tmux.list_keys("root", "M-2").unwrap();
    assert!(m2.contains("select-window"), "{m2}");
}

#[test]
fn poller_reports_capture_error_while_session_alive() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("caperr");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"scape\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = tmux::reconcile(&tmux, &cfg).unwrap();
    let (window_id, real_pane) = rec.ids[0].clone().unwrap();
    let (tx_cmd, rx_cmd) = mpsc::channel();
    let (tx_msg, rx_msg) = mpsc::channel();
    let handle = poller::spawn(tmux.clone(), cfg.session.clone(), 100, rx_cmd, tx_msg);
    tx_cmd
        .send(PollCmd::Select {
            window_id: window_id.clone(),
            pane_id: "%999999".into(),
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(4);
    let mut err = None;
    while Instant::now() < deadline && err.is_none() {
        match rx_msg.recv_timeout(Duration::from_millis(200)) {
            Ok(PollMsg::CaptureError(msg)) => err = Some(msg),
            Ok(PollMsg::Error(msg)) => err = Some(msg),
            Ok(_) => {}
            Err(_) => {}
        }
    }
    let err = err.expect("capture failure should surface while session is alive");
    assert!(err.contains("preview capture failed"), "{err}");
    assert!(tmux.has_session(&cfg.session).unwrap());

    // Same error is deduplicated between capture intervals.
    let quiet_until = Instant::now() + Duration::from_millis(400);
    while Instant::now() < quiet_until {
        if let Ok(PollMsg::CaptureError(msg)) = rx_msg.recv_timeout(Duration::from_millis(50)) {
            panic!("duplicate capture error: {msg}");
        }
    }

    // Selecting a real pane clears the error state and emits Capture.
    tx_cmd
        .send(PollCmd::Select {
            window_id,
            pane_id: real_pane,
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut captured = false;
    while Instant::now() < deadline && !captured {
        if let Ok(PollMsg::Capture { .. }) = rx_msg.recv_timeout(Duration::from_millis(100)) {
            captured = true;
        }
    }
    assert!(captured, "real pane should capture after error");

    // The same broken pane reports again after recovery.
    tx_cmd
        .send(PollCmd::Select {
            window_id: rec.ids[0].clone().unwrap().0,
            pane_id: "%999999".into(),
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut second = false;
    while Instant::now() < deadline && !second {
        if let Ok(PollMsg::CaptureError(msg)) = rx_msg.recv_timeout(Duration::from_millis(100)) {
            assert!(msg.contains("preview capture failed"), "{msg}");
            second = true;
        }
    }
    assert!(
        second,
        "capture error should repeat after a successful capture"
    );

    tx_cmd.send(PollCmd::Shutdown).unwrap();
    handle.join().unwrap();
}

#[test]
fn poller_resize_failure_is_warning_not_error() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("resizewarn");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"sres\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = tmux::reconcile(&tmux, &cfg).unwrap();
    let (_, pane_id) = rec.ids[0].clone().unwrap();
    let (tx_cmd, rx_cmd) = mpsc::channel();
    let (tx_msg, rx_msg) = mpsc::channel();
    let handle = poller::spawn(tmux, cfg.session.clone(), 100, rx_cmd, tx_msg);
    tx_cmd.send(PollCmd::Resize { cols: 80, rows: 24 }).unwrap();
    tx_cmd
        .send(PollCmd::Select {
            window_id: "@999999".into(),
            pane_id,
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut warning = None;
    while Instant::now() < deadline && warning.is_none() {
        match rx_msg.recv_timeout(Duration::from_millis(100)) {
            Ok(PollMsg::Warning(msg)) => warning = Some(msg),
            Ok(PollMsg::Error(msg)) => panic!("resize failure escalated to Error: {msg}"),
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(
        warning.as_deref().unwrap_or("").contains("resize-window"),
        "missing resize warning: {warning:?}"
    );
    tx_cmd.send(PollCmd::Shutdown).unwrap();
    handle.join().unwrap();
}

#[test]
fn ensure_window_creates_named_window_in_cwd_in_existing_session() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("ensurewin");
    let sub = fs::canonicalize(env.dir.join("svc")).unwrap_or_else(|_| {
        fs::create_dir_all(env.dir.join("svc")).unwrap();
        fs::canonicalize(env.dir.join("svc")).unwrap()
    });
    let sub_str = sub.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"sew\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{sub_str}\", \"cmd\": \"sleep 30\"}}, {{\"name\": \"b\", \"cwd\": \"{sub_str}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    tmux::reconcile(&tmux, &cfg).unwrap();
    let panes = tmux.list_panes(&cfg.session).unwrap();
    let b_wid = panes
        .iter()
        .find(|p| p.window_name == "b")
        .unwrap()
        .window_id
        .clone();
    let out = Command::new("tmux")
        .args(["-L", &env.socket, "kill-window", "-t", &b_wid])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(wait_until(
        || !tmux
            .list_panes(&cfg.session)
            .unwrap()
            .iter()
            .any(|p| p.window_name == "b"),
        Duration::from_secs(5)
    ));

    let (wid, pid) =
        tmux::ensure_window(&tmux, &cfg.session, &cfg.services[1], &cfg.detach_key).unwrap();
    assert!(!wid.is_empty() && !pid.is_empty());
    let panes = tmux.list_panes(&cfg.session).unwrap();
    let pane = panes.iter().find(|p| p.pane_id == pid).unwrap();
    assert_eq!(pane.window_name, "b");
    assert_eq!(tmux.pane_current_path(&pid).unwrap(), sub_str);
}

#[test]
fn ensure_window_creates_missing_session_with_options_and_detach_key() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("ensureses");
    let sub = fs::canonicalize(env.dir.join("svc")).unwrap_or_else(|_| {
        fs::create_dir_all(env.dir.join("svc")).unwrap();
        fs::canonicalize(env.dir.join("svc")).unwrap()
    });
    let sub_str = sub.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"ses\", \"socket\": \"{}\", \"detach_key\": \"M-x\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{sub_str}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    assert!(!tmux.has_session(&cfg.session).unwrap());
    let (wid, pid) =
        tmux::ensure_window(&tmux, &cfg.session, &cfg.services[0], &cfg.detach_key).unwrap();
    assert!(!wid.is_empty() && !pid.is_empty());
    assert!(tmux.has_session(&cfg.session).unwrap());
    let panes = tmux.list_panes(&cfg.session).unwrap();
    let pane = panes.iter().find(|p| p.pane_id == pid).unwrap();
    assert_eq!(pane.window_name, "a");
    assert_eq!(tmux.pane_current_path(&pid).unwrap(), sub_str);

    let binding = tmux.list_keys("root", "M-x").unwrap();
    assert!(binding.contains("detach-client"), "{binding}");
    let opt = |name: &str| -> String {
        let out = Command::new("tmux")
            .args([
                "-L",
                &env.socket,
                "show-options",
                "-t",
                &format!("={}:", cfg.session),
                "-v",
                name,
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "show-options {name}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert_eq!(opt("@tux"), "1");
    assert_eq!(opt("status-right"), "Alt+x: back to tux");
    assert!(
        opt("status-left").contains("tmux attached"),
        "attach chrome missing from status-left"
    );
    assert_eq!(opt("status-left-length"), "60");
}

#[test]
fn reconcile_does_not_warn_for_split_window_panes() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("splitwarn");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"ssplit\", \"socket\": \"{}\", \"services\": [{{\"name\": \"alpha\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let out = Command::new("tmux")
        .args([
            "-L",
            &env.socket,
            "new-session",
            "-d",
            "-s",
            "ssplit",
            "-n",
            "alpha",
            "sleep",
            "30",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = Command::new("tmux")
        .args([
            "-L",
            &env.socket,
            "split-window",
            "-d",
            "-t",
            "ssplit:alpha",
            "sleep",
            "30",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(tmux.list_panes("ssplit").unwrap().len(), 2);

    let rec = tmux::reconcile(&tmux, &cfg).unwrap();
    assert!(rec.warnings.is_empty(), "{:?}", rec.warnings);
    assert!(rec.ids[0].is_some());
    assert!(!rec.created[0]);

    // Two separate windows with the same name still warn.
    let out = Command::new("tmux")
        .args([
            "-L",
            &env.socket,
            "new-window",
            "-d",
            "-t",
            "=ssplit:",
            "-n",
            "alpha",
            "sleep",
            "30",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let rec2 = tmux::reconcile(&tmux, &cfg).unwrap();
    assert!(
        rec2.warnings
            .iter()
            .any(|w| w.contains("multiple windows named \"alpha\"")),
        "{:?}",
        rec2.warnings
    );
}

#[test]
fn reconcile_recreates_all_dead_window() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("deadwarn");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"sdead\", \"socket\": \"{}\", \"services\": [{{\"name\": \"alpha\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let out = Command::new("tmux")
        .args([
            "-L",
            &env.socket,
            "new-session",
            "-d",
            "-s",
            "sdead",
            "-n",
            "alpha",
            "sh",
            "-c",
            "sleep 30",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = Command::new("tmux")
        .args([
            "-L",
            &env.socket,
            "set-option",
            "-t",
            "=sdead:",
            "remain-on-exit",
            "on",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    // Replace the pane's process with an immediately-exiting one.
    let out = Command::new("tmux")
        .args([
            "-L",
            &env.socket,
            "respawn-pane",
            "-k",
            "-t",
            "sdead:alpha",
            "sh",
            "-c",
            "exit 0",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(
        wait_until(
            || tmux.list_panes("sdead").unwrap().iter().all(|p| p.dead),
            Duration::from_secs(5)
        ),
        "pane did not become dead"
    );

    let rec = tmux::reconcile(&tmux, &cfg).unwrap();
    assert!(rec.created[0], "dead-only window must be recreated");
    let (_, pid) = rec.ids[0].clone().unwrap();
    let panes = tmux.list_panes("sdead").unwrap();
    let live = panes.iter().find(|p| p.pane_id == pid).unwrap();
    assert!(!live.dead);
    assert!(panes
        .iter()
        .any(|p| p.pane_id == pid && p.window_name == "alpha"));
}

#[test]
fn window_keys_beyond_service_count_are_unbound() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("keyunbind");
    let out = Command::new("tmux")
        .args([
            "-L",
            &env.socket,
            "new-session",
            "-d",
            "-s",
            "holder",
            "sleep",
            "30",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let tmux = env.tmux();
    let five: Vec<Option<String>> = (1..=5).map(|i| Some(format!("@{i}"))).collect();
    tmux.bind_window_keys(&five, "C-q");
    for i in 1..=5 {
        assert!(
            tmux.list_keys("root", &format!("M-{i}")).is_some(),
            "M-{i} should be bound"
        );
    }
    let two: Vec<Option<String>> = vec![Some("@1".into()), Some("@2".into())];
    tmux.bind_window_keys(&two, "C-q");
    for i in 1..=2 {
        assert!(tmux.list_keys("root", &format!("M-{i}")).is_some());
    }
    for i in 3..=5 {
        assert!(
            tmux.list_keys("root", &format!("M-{i}")).is_none(),
            "M-{i} should be unbound"
        );
    }
}

#[test]
fn ensure_window_conflict_does_not_create_window() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("ensureconflict");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"sec\", \"socket\": \"{}\", \"detach_key\": \"M-x\", \"services\": [{{\"name\": \"alpha\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let out = Command::new("tmux")
        .args([
            "-L",
            &env.socket,
            "new-session",
            "-d",
            "-s",
            "sec",
            "-n",
            "other",
            "sleep",
            "30",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = Command::new("tmux")
        .args([
            "-L",
            &env.socket,
            "bind-key",
            "-T",
            "root",
            "M-x",
            "display-message",
            "custom",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let before = tmux.list_panes("sec").unwrap();
    let err = tmux::ensure_window(&tmux, "sec", &cfg.services[0], "M-x")
        .unwrap_err()
        .to_string();
    assert!(err.contains("already bound"), "{err}");
    let after = tmux.list_panes("sec").unwrap();
    assert_eq!(
        before.len(),
        after.len(),
        "conflict must not create a new window"
    );
    assert!(after.iter().all(|p| p.window_name == "other"));
}

#[test]
fn cli_up_continues_after_autostart_failure() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("upfail");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"s5\", \"socket\": \"{}\", \"services\": [{{\"name\": \"bad\", \"cwd\": \"{dir}\", \"cmd\": \"FAIL_START\", \"autostart\": true}}, {{\"name\": \"good\", \"cwd\": \"{dir}\", \"cmd\": \"sh -c 'echo ok > marker'\", \"autostart\": true}}]}}",
        env.socket
    ));
    let real = Command::new("sh")
        .args(["-c", "command -v tmux"])
        .output()
        .unwrap();
    let real = String::from_utf8_lossy(&real.stdout).trim().to_string();
    let shim = env.dir.join("shim");
    fs::create_dir_all(&shim).unwrap();
    let script = shim.join("tmux");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    \". '/tmp/tux-\"*)\n      path=$(printf '%s' \"$arg\" | cut -d\"'\" -f2)\n      if grep -q FAIL_START \"$path\" 2>/dev/null; then\n        echo 'simulated start failure' >&2\n        exit 1\n      fi\n      ;;\n  esac\ndone\nexec \"{real}\" \"$@\"\n"
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script, perms).unwrap();
    let path = format!(
        "{}:{}",
        shim.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let bin = env!("CARGO_BIN_EXE_tux");
    let out = Command::new(bin)
        .env("PATH", &path)
        .args(["-c", env.dir.join("tux.json").to_str().unwrap(), "up"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("bad: failed"), "{stdout}");
    assert!(stdout.contains("good: started"), "{stdout}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("one or more services failed to start"),
        "{stderr}"
    );
    assert!(
        wait_until(|| env.dir.join("marker").exists(), Duration::from_secs(5)),
        "second autostart service did not run after first failed"
    );
}

#[test]
fn env_file_values_are_injected_into_windows() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("envfile");
    let dir = env.dir.to_string_lossy();
    fs::write(
        env.dir.join(".env"),
        "FOO=from-dotenv\nBAR=\"hello world\"\n",
    )
    .unwrap();
    env.write_cfg(&format!(
        "{{\"session\": \"senv\", \"socket\": \"{}\", \"services\": [{{\"name\": \"alpha\", \"cwd\": \"{dir}\", \"cmd\": \"sh -c 'printf \\\"%s|%s\\\" \\\"$FOO\\\" \\\"$BAR\\\" > alpha-env; sleep 30'\", \"env_file\": \".env\"}}, {{\"name\": \"beta\", \"cwd\": \"{dir}\", \"cmd\": \"sh -c 'printf \\\"%s|%s\\\" \\\"$FOO\\\" \\\"$BAR\\\" > beta-env; sleep 30'\", \"env_file\": \".env\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = tmux::reconcile(&tmux, &cfg).unwrap();
    for (i, marker) in [(0usize, "alpha-env"), (1usize, "beta-env")] {
        let (_, pane) = rec.ids[i].clone().unwrap();
        let svc = &cfg.services[i];
        let cwd = svc.cwd.to_string_lossy();
        tmux::start_service(&tmux, &cwd, &svc.cmd, &pane).unwrap();
        let path = env.dir.join(marker);
        assert!(
            wait_until(|| path.exists(), Duration::from_secs(5)),
            "{marker} not created"
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "from-dotenv|hello world"
        );
    }

    // Existing-session ensure_window branch.
    let beta = &cfg.services[1];
    let beta_wid = rec.ids[1].as_ref().unwrap().0.clone();
    let out = Command::new("tmux")
        .args(["-L", &env.socket, "kill-window", "-t", &beta_wid])
        .output()
        .unwrap();
    assert!(out.status.success());
    fs::remove_file(env.dir.join("beta-env")).unwrap();
    let (_, pane) = tmux::ensure_window(&tmux, &cfg.session, beta, &cfg.detach_key).unwrap();
    let cwd = beta.cwd.to_string_lossy();
    tmux::start_service(&tmux, &cwd, &beta.cmd, &pane).unwrap();
    assert!(wait_until(
        || env.dir.join("beta-env").exists(),
        Duration::from_secs(5)
    ));
    assert_eq!(
        fs::read_to_string(env.dir.join("beta-env")).unwrap(),
        "from-dotenv|hello world"
    );

    // Missing-session ensure_window branch.
    let out = Command::new("tmux")
        .args(["-L", &env.socket, "kill-session", "-t", "=senv"])
        .output()
        .unwrap();
    assert!(out.status.success());
    fs::remove_file(env.dir.join("alpha-env")).unwrap();
    let alpha = &cfg.services[0];
    let (_, pane) = tmux::ensure_window(&tmux, &cfg.session, alpha, &cfg.detach_key).unwrap();
    let cwd = alpha.cwd.to_string_lossy();
    tmux::start_service(&tmux, &cwd, &alpha.cmd, &pane).unwrap();
    assert!(wait_until(
        || env.dir.join("alpha-env").exists(),
        Duration::from_secs(5)
    ));
    assert_eq!(
        fs::read_to_string(env.dir.join("alpha-env")).unwrap(),
        "from-dotenv|hello world"
    );
}

#[test]
fn poller_parses_ansi_capture_and_suppresses_unchanged_frames() {
    if !tmux_available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let env = TestEnv::new("ansicap");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"sansi\", \"socket\": \"{}\", \"services\": [{{\"name\": \"color\", \"cwd\": \"{dir}\", \"cmd\": \"sh -c 'printf \\\"\\\\033[31mred\\\\033[0m\\\\n\\\"; echo poller-ready; sleep 30'\", \"autostart\": true}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = tmux::reconcile(&tmux, &cfg).unwrap();
    let (window_id, pane_id) = rec.ids[0].clone().unwrap();
    let svc = &cfg.services[0];
    let cwd = svc.cwd.to_string_lossy();
    tmux::start_service(&tmux, &cwd, &svc.cmd, &pane_id).unwrap();

    let (tx_cmd, rx_cmd) = mpsc::channel();
    let (tx_msg, rx_msg) = mpsc::channel();
    let handle = poller::spawn(tmux, cfg.session.clone(), 100, rx_cmd, tx_msg);
    tx_cmd
        .send(PollCmd::Select {
            window_id,
            pane_id: pane_id.clone(),
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(6);
    let mut parsed = None;
    while Instant::now() < deadline && parsed.is_none() {
        match rx_msg.recv_timeout(Duration::from_millis(200)) {
            Ok(PollMsg::Capture {
                pane_id: p, text, ..
            }) if p == pane_id => {
                let joined = capture_text(&text);
                if joined.lines().any(|l| l.trim() == "red")
                    && joined.lines().any(|l| l.trim() == "poller-ready")
                {
                    parsed = Some(joined);
                }
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    let parsed = parsed.expect("ANSI capture should contain color text");
    assert!(
        !parsed.contains('\x1b'),
        "escape leaked into preview: {parsed:?}"
    );

    // Drain any trailing frames, then verify unchanged output suppresses Capture.
    let quiet_until = Instant::now() + Duration::from_millis(150);
    while Instant::now() < quiet_until {
        let _ = rx_msg.recv_timeout(Duration::from_millis(50));
    }
    let observe_until = Instant::now() + Duration::from_millis(600);
    while Instant::now() < observe_until {
        if let Ok(PollMsg::Capture { pane_id: p, .. }) =
            rx_msg.recv_timeout(Duration::from_millis(100))
        {
            if p == pane_id {
                panic!("unchanged pane emitted duplicate Capture");
            }
        }
    }

    // New output produces a fresh Capture.
    let tmux = env.tmux();
    tmux.send_key(&pane_id, "C-c").unwrap();
    tmux.send_line(&pane_id, "echo changed-output").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut changed = false;
    while Instant::now() < deadline && !changed {
        match rx_msg.recv_timeout(Duration::from_millis(150)) {
            Ok(PollMsg::Capture {
                pane_id: p, text, ..
            }) if p == pane_id => {
                if capture_text(&text).contains("changed-output") {
                    changed = true;
                }
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(changed, "changed pane output did not emit new Capture");

    tx_cmd.send(PollCmd::Shutdown).unwrap();
    handle.join().unwrap();
}
