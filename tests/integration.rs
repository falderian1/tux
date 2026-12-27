use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tux::backend::{self, Backend};
use tux::config::{self, Config};
use tux::poller::{self, PollCmd, PollMsg};
use tux::state::{self, Action, Op, ServiceState};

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
        let _ = Backend::new(Some(socket.clone())).shutdown();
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
    fn tmux(&self) -> Backend {
        Backend::new(Some(self.socket.clone()))
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = Backend::new(Some(self.socket.clone())).shutdown();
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
    let env = TestEnv::new("boot");
    let dir = env.dir.to_string_lossy().replace('\'', "''");
    env.write_cfg(&format!(
        "{{\"session\": \"s1\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"echo ran > marker_a\", \"autostart\": true}}, {{\"name\": \"b\", \"cwd\": \"{dir}\", \"cmd\": \"echo ran > marker_b\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = backend::reconcile(&tmux, &cfg).unwrap();
    assert_eq!(rec.created, vec![true, true]);
    assert_eq!(rec.ids.iter().filter(|x| x.is_some()).count(), 2);
    // only autostart service started
    let svc = &cfg.services[0];
    let pane = env_pane(&rec, 0);
    backend::start_service(&tmux, &svc.cwd.to_string_lossy(), &svc.cmd, &pane).unwrap();
    assert!(wait_until(
        || env.dir.join("marker_a").exists(),
        Duration::from_secs(5)
    ));
    assert!(!env.dir.join("marker_b").exists());

    // Reconcile existing: nothing created, nothing restarted
    fs::remove_file(env.dir.join("marker_a")).unwrap();
    let rec2 = backend::reconcile(&tmux, &cfg).unwrap();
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
    let rec3 = backend::reconcile(&tmux, &cfg3).unwrap();
    assert_eq!(rec3.created, vec![false, false, true]);
    assert!(rec3.ids[2].is_some());
    assert!(!env.dir.join("marker_a").exists());
}

fn env_pane(rec: &backend::Reconcile, i: usize) -> String {
    rec.ids[i].as_ref().unwrap().1.clone()
}

#[test]
fn running_stop_idle_restart() {
    let env = TestEnv::new("run");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"s2\", \"socket\": \"{}\", \"services\": [{{\"name\": \"sleeper\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\", \"autostart\": true}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = backend::reconcile(&tmux, &cfg).unwrap();
    let svc = &cfg.services[0];
    let pane = env_pane(&rec, 0);
    let cwd = svc.cwd.to_string_lossy();
    backend::start_service(&tmux, &cwd, &svc.cmd, &pane).unwrap();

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
    backend::start_service(&tmux, &cwd, &svc.cmd, &pane).unwrap();
    assert!(
        wait_until(running, Duration::from_secs(5)),
        "restart did not run command again"
    );
    tmux.send_key(&pane, "C-c").unwrap();
    assert!(wait_until(idle, Duration::from_secs(5)));
}

#[test]
fn service_ignoring_ctrl_c_reaches_slow_stop() {
    let env = TestEnv::new("slow");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"s3\", \"socket\": \"{}\", \"services\": [{{\"name\": \"stubborn\", \"cwd\": \"{dir}\", \"cmd\": \"bash -c 'trap \\\"\\\" INT; echo ready; while true; do sleep 1; done'\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = backend::reconcile(&tmux, &cfg).unwrap();
    let svc = &cfg.services[0];
    let pane = env_pane(&rec, 0);
    let cwd = svc.cwd.to_string_lossy();
    backend::start_service(&tmux, &cwd, &svc.cmd, &pane).unwrap();

    let observe = || -> ServiceState {
        let panes = tmux.poll_panes(&cfg.session).unwrap();
        let obs = panes.iter().find(|p| p.pane_id == pane);
        state::classify(obs)
    };
    assert!(wait_until(
        || matches!(observe(), ServiceState::Running(_)),
        Duration::from_secs(5)
    ));
    assert!(wait_until(
        || tmux
            .capture_pane(&pane, 100)
            .map(|c| String::from_utf8_lossy(&c.bytes).contains("ready"))
            .unwrap_or(false),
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

#[test]
fn cli_plan_and_dependency_orchestration() {
    let env = TestEnv::new("clideps");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\":\"sdep\",\"socket\":\"{}\",\"services\":[{{\"name\":\"app\",\"cwd\":\"{dir}\",\"cmd\":\"sh -c 'echo app > app-marker; sleep 30'\",\"depends_on\":[\"api\"]}},{{\"name\":\"api\",\"cwd\":\"{dir}\",\"cmd\":\"sh -c 'echo api > api-marker; sleep 30'\",\"depends_on\":[\"db\"]}},{{\"name\":\"db\",\"cwd\":\"{dir}\",\"cmd\":\"sh -c 'echo db > db-marker; sleep 30'\"}}]}}",
        env.socket
    ));
    let cfg_arg = env.dir.join("tux.json").to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");

    let plan = Command::new(bin)
        .args(["-c", &cfg_arg, "plan", "app"])
        .output()
        .unwrap();
    assert!(plan.status.success());
    assert_eq!(
        String::from_utf8_lossy(&plan.stdout),
        "1. db\n2. api\n3. app\n"
    );
    let plan_json = Command::new(bin)
        .args(["-c", &cfg_arg, "plan", "app", "--json"])
        .output()
        .unwrap();
    assert!(plan_json.status.success());
    assert_eq!(
        String::from_utf8_lossy(&plan_json.stdout).trim(),
        "{\"service\":\"app\",\"plan\":[\"db\",\"api\",\"app\"]}"
    );

    let up = Command::new(bin)
        .args(["-c", &cfg_arg, "up", "--only", "app"])
        .output()
        .unwrap();
    assert!(
        up.status.success(),
        "up --only failed: {}",
        String::from_utf8_lossy(&up.stderr)
    );
    let stdout = String::from_utf8_lossy(&up.stdout);
    let db_pos = stdout.find("db: started").expect(&stdout);
    let api_pos = stdout.find("api: started").expect(&stdout);
    let app_pos = stdout.find("app: started").expect(&stdout);
    assert!(db_pos < api_pos && api_pos < app_pos, "{stdout}");
    for marker in ["db-marker", "api-marker", "app-marker"] {
        assert!(
            wait_until(|| env.dir.join(marker).exists(), Duration::from_secs(5)),
            "{marker} was not created"
        );
    }

    let stop = Command::new(bin)
        .args(["-c", &cfg_arg, "stop", "db", "--with-dependents"])
        .output()
        .unwrap();
    assert!(
        stop.status.success(),
        "stop failed: {}",
        String::from_utf8_lossy(&stop.stderr)
    );
    let stdout = String::from_utf8_lossy(&stop.stdout);
    let app_pos = stdout.find("app: stop sent").expect(&stdout);
    let api_pos = stdout.find("api: stop sent").expect(&stdout);
    let db_pos = stdout.find("db: stop sent").expect(&stdout);
    assert!(app_pos < api_pos && api_pos < db_pos, "{stdout}");

    assert!(
        wait_until(
            || {
                let out = Command::new(bin)
                    .args(["-c", &cfg_arg, "status", "--json"])
                    .output()
                    .unwrap();
                let text = String::from_utf8_lossy(&out.stdout);
                text.matches("\"state\":\"idle\"").count() == 3
            },
            Duration::from_secs(5)
        ),
        "services did not stop"
    );
    let start = Command::new(bin)
        .args(["-c", &cfg_arg, "start", "app", "--with-deps"])
        .output()
        .unwrap();
    assert!(
        start.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let stdout = String::from_utf8_lossy(&start.stdout);
    let db_pos = stdout.find("db: start sent").expect(&stdout);
    let api_pos = stdout.find("api: start sent").expect(&stdout);
    let app_pos = stdout.find("app: start sent").expect(&stdout);
    assert!(db_pos < api_pos && api_pos < app_pos, "{stdout}");
}

#[test]
fn cli_wait_reports_ready_and_status_metadata() {
    let env = TestEnv::new("cliwait");
    let dir = env.dir.to_string_lossy();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut served = 0;
        while served < 2 && Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let mut buf = [0u8; 512];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    assert!(req.starts_with("GET /ready "), "{req}");
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
                    );
                    served += 1;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return,
            }
        }
    });
    let cfg_path = env.write_cfg(&format!(
        "{{\"session\":\"swait\",\"socket\":\"{}\",\"services\":[{{\"name\":\"healthy\",\"cwd\":\"{dir}\",\"cmd\":\"sleep 30\",\"autostart\":true,\"port\":{port},\"health_path\":\"/ready\",\"health_timeout_ms\":900,\"health_expect\":\"OK\"}},{{\"name\":\"plain\",\"cwd\":\"{dir}\",\"cmd\":\"sleep 30\",\"autostart\":true,\"depends_on\":[\"healthy\"]}},{{\"name\":\"idle\",\"cwd\":\"{dir}\",\"cmd\":\"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");
    let up = Command::new(bin)
        .args(["-c", &cfg_arg, "up"])
        .output()
        .unwrap();
    assert!(
        up.status.success(),
        "up failed: {}",
        String::from_utf8_lossy(&up.stderr)
    );

    let wait = Command::new(bin)
        .args([
            "-c",
            &cfg_arg,
            "wait",
            "healthy",
            "--timeout",
            "5",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        wait.status.success(),
        "wait failed: {}",
        String::from_utf8_lossy(&wait.stderr)
    );
    let stdout = String::from_utf8_lossy(&wait.stdout);
    assert!(stdout.contains("\"service\":\"healthy\""), "{stdout}");
    assert!(stdout.contains("\"ready\":true"), "{stdout}");
    assert!(stdout.contains(&format!("\"port\":{port}")), "{stdout}");
    assert!(stdout.contains("\"health_path\":\"/ready\""), "{stdout}");
    assert!(stdout.contains("\"health_timeout_ms\":900"), "{stdout}");
    assert!(stdout.contains("\"health_expect\":\"OK\""), "{stdout}");

    let plain = Command::new(bin)
        .args(["-c", &cfg_arg, "wait", "plain", "--timeout", "5"])
        .output()
        .unwrap();
    assert!(
        plain.status.success(),
        "wait plain failed: {}",
        String::from_utf8_lossy(&plain.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&plain.stdout), "plain: ready\n");

    let idle = Command::new(bin)
        .args(["-c", &cfg_arg, "wait", "idle", "--timeout", "1"])
        .output()
        .unwrap();
    assert!(!idle.status.success());
    let stderr = String::from_utf8_lossy(&idle.stderr);
    assert!(stderr.contains("not ready within 1s"), "{stderr}");
    assert!(stderr.contains("state idle"), "{stderr}");

    let status = Command::new(bin)
        .args(["-c", &cfg_arg, "status", "--json"])
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(
        status.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        stdout.contains(&format!(
            "\"name\":\"healthy\",\"state\":\"running\",\"ready\":true,\"autostart\":true,\"restart\":\"no\",\"wait_for_ready\":false,\"depends_on\":[],\"port\":{port},\"health_path\":\"/ready\",\"health_timeout_ms\":900,\"health_expect\":\"OK\""
        )),
        "{stdout}"
    );
    assert!(
        stdout.contains("\"name\":\"plain\",\"state\":\"running\",\"ready\":true,\"autostart\":true,\"restart\":\"no\",\"wait_for_ready\":false,\"depends_on\":[\"healthy\"]"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\"name\":\"idle\",\"state\":\"idle\",\"ready\":false,\"autostart\":false"),
        "{stdout}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let healthy = parsed["services"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "healthy")
        .unwrap();
    let started = healthy["started_at_ms"].as_u64().expect("started_at_ms");
    assert!(started > 0, "{parsed}");
    assert!(healthy["uptime_secs"].as_u64().is_some(), "{parsed}");
    let idle = parsed["services"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "idle")
        .unwrap();
    assert!(idle.get("started_at_ms").is_none(), "{parsed}");

    let missing = Command::new(bin)
        .args(["-c", &cfg_arg, "wait", "missing"])
        .output()
        .unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("unknown service"));

    let zero = Command::new(bin)
        .args(["-c", &cfg_arg, "wait", "healthy", "--timeout", "0"])
        .output()
        .unwrap();
    assert!(!zero.status.success());
    assert!(String::from_utf8_lossy(&zero.stderr).contains("at least 1 second"));
}

#[test]
fn cli_env_and_groups_introspection() {
    let env = TestEnv::new("clienv");
    let dir = env.dir.to_string_lossy();
    fs::write(env.dir.join("project.env"), "ZED=last\nALPHA=file\n").unwrap();
    let cfg_path = env.write_cfg(&format!(
        "{{\"session\":\"senv\",\"socket\":\"{}\",\"services\":[{{\"name\":\"api\",\"cwd\":\"{dir}\",\"cmd\":\"sleep 30\",\"env_file\":\"project.env\",\"env\":{{\"ALPHA\":\"inline\",\"MID\":\"2\"}},\"groups\":[\"backend\",\"ops\"]}},{{\"name\":\"worker\",\"cwd\":\"{dir}\",\"cmd\":\"sleep 30\",\"groups\":[\"backend\"]}},{{\"name\":\"plain\",\"cwd\":\"{dir}\",\"cmd\":\"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");

    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "env", "api"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "env failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "ALPHA=inline\nMID=2\nZED=last\n"
    );

    let keys = Command::new(bin)
        .args(["-c", &cfg_arg, "env", "api", "--keys"])
        .output()
        .unwrap();
    assert!(keys.status.success());
    assert_eq!(String::from_utf8_lossy(&keys.stdout), "ALPHA\nMID\nZED\n");

    let json = Command::new(bin)
        .args(["-c", &cfg_arg, "env", "api", "--json"])
        .output()
        .unwrap();
    assert!(json.status.success());
    assert_eq!(
        String::from_utf8_lossy(&json.stdout).trim(),
        "{\"service\":\"api\",\"env\":{\"ALPHA\":\"inline\",\"MID\":\"2\",\"ZED\":\"last\"}}"
    );

    let json_keys = Command::new(bin)
        .args(["-c", &cfg_arg, "env", "api", "--json", "--keys"])
        .output()
        .unwrap();
    assert!(json_keys.status.success());
    assert_eq!(
        String::from_utf8_lossy(&json_keys.stdout).trim(),
        "{\"service\":\"api\",\"keys\":[\"ALPHA\",\"MID\",\"ZED\"]}"
    );

    let plain = Command::new(bin)
        .args(["-c", &cfg_arg, "env", "plain"])
        .output()
        .unwrap();
    assert!(plain.status.success());
    assert_eq!(String::from_utf8_lossy(&plain.stdout), "");

    let missing = Command::new(bin)
        .args(["-c", &cfg_arg, "env", "missing"])
        .output()
        .unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("unknown service"));

    let groups = Command::new(bin)
        .args(["-c", &cfg_arg, "groups"])
        .output()
        .unwrap();
    assert!(
        groups.status.success(),
        "groups failed: {}",
        String::from_utf8_lossy(&groups.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&groups.stdout),
        "backend: api, worker\nops: api\n"
    );
    let groups_json = Command::new(bin)
        .args(["-c", &cfg_arg, "groups", "--json"])
        .output()
        .unwrap();
    assert!(groups_json.status.success());
    assert_eq!(
        String::from_utf8_lossy(&groups_json.stdout).trim(),
        "{\"groups\":[{\"name\":\"backend\",\"services\":[\"api\",\"worker\"]},{\"name\":\"ops\",\"services\":[\"api\"]}]}"
    );

    let empty_cfg = env.dir.join("nogroups.json");
    fs::write(
        &empty_cfg,
        format!(
            "{{\"session\":\"snogroups\",\"socket\":\"{}\",\"services\":[{{\"name\":\"solo\",\"cwd\":\"{dir}\",\"cmd\":\"sleep 30\"}}]}}",
            env.socket
        ),
    )
    .unwrap();
    let empty_arg = empty_cfg.to_string_lossy().into_owned();
    let empty_groups = Command::new(bin)
        .args(["-c", &empty_arg, "groups"])
        .output()
        .unwrap();
    assert!(empty_groups.status.success());
    assert_eq!(
        String::from_utf8_lossy(&empty_groups.stdout),
        "no groups configured\n"
    );
    let empty_json = Command::new(bin)
        .args(["-c", &empty_arg, "groups", "--json"])
        .output()
        .unwrap();
    assert!(empty_json.status.success());
    assert_eq!(
        String::from_utf8_lossy(&empty_json.stdout).trim(),
        "{\"groups\":[]}"
    );
}

#[test]
fn cli_group_up_and_status_filter() {
    let env = TestEnv::new("cligroup");
    let dir = env.dir.to_string_lossy();
    let cfg_path = env.write_cfg(&format!(
        "{{\"session\":\"sgroup\",\"socket\":\"{}\",\"services\":[{{\"name\":\"app\",\"cwd\":\"{dir}\",\"cmd\":\"sh -c 'echo app > app-marker; sleep 30'\",\"autostart\":false,\"depends_on\":[\"db\"],\"groups\":[\"backend\"]}},{{\"name\":\"worker\",\"cwd\":\"{dir}\",\"cmd\":\"sh -c 'echo worker > worker-marker; sleep 30'\",\"autostart\":false,\"groups\":[\"backend\"]}},{{\"name\":\"db\",\"cwd\":\"{dir}\",\"cmd\":\"sh -c 'echo db > db-marker; sleep 30'\",\"autostart\":false}},{{\"name\":\"other\",\"cwd\":\"{dir}\",\"cmd\":\"sh -c 'echo other > other-marker; sleep 30'\",\"autostart\":true,\"groups\":[\"ops\"]}}]}}",
        env.socket
    ));
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");

    let up = Command::new(bin)
        .args(["-c", &cfg_arg, "up", "--group", "backend"])
        .output()
        .unwrap();
    assert!(
        up.status.success(),
        "up --group failed: {}",
        String::from_utf8_lossy(&up.stderr)
    );
    let stdout = String::from_utf8_lossy(&up.stdout);
    let db_pos = stdout.find("db: started").expect(&stdout);
    let app_pos = stdout.find("app: started").expect(&stdout);
    let worker_pos = stdout.find("worker: started").expect(&stdout);
    assert!(db_pos < app_pos && app_pos < worker_pos, "{stdout}");
    assert!(!stdout.contains("other:"), "{stdout}");
    for marker in ["db-marker", "app-marker", "worker-marker"] {
        assert!(
            wait_until(|| env.dir.join(marker).exists(), Duration::from_secs(5)),
            "{marker} was not created"
        );
    }
    assert!(!env.dir.join("other-marker").exists());

    let status = Command::new(bin)
        .args(["-c", &cfg_arg, "status", "--group", "backend", "--json"])
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "status --group failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(stdout.contains("\"name\":\"app\""), "{stdout}");
    assert!(stdout.contains("\"name\":\"worker\""), "{stdout}");
    assert!(!stdout.contains("\"name\":\"db\""), "{stdout}");
    assert!(!stdout.contains("\"name\":\"other\""), "{stdout}");

    let bad_status = Command::new(bin)
        .args(["-c", &cfg_arg, "status", "--group", "nope", "--json"])
        .output()
        .unwrap();
    assert!(!bad_status.status.success());
    assert!(String::from_utf8_lossy(&bad_status.stderr).contains("unknown group"));

    let bad_up = Command::new(bin)
        .args(["-c", &cfg_arg, "up", "--group", "nope"])
        .output()
        .unwrap();
    assert!(!bad_up.status.success());
    assert!(String::from_utf8_lossy(&bad_up.stderr).contains("unknown group"));

    let conflict = Command::new(bin)
        .args(["-c", &cfg_arg, "up", "--only", "app", "--group", "backend"])
        .output()
        .unwrap();
    assert!(!conflict.status.success());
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
    let env = TestEnv::new("poll");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"sp\", \"socket\": \"{}\", \"services\": [{{\"name\": \"sleeper\", \"cwd\": \"{dir}\", \"cmd\": \"sh -c 'echo poller-ready; sleep 30'\", \"autostart\": true}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = backend::reconcile(&tmux, &cfg).unwrap();
    let (window_id, pane_id) = rec.ids[0].clone().unwrap();
    let svc = &cfg.services[0];
    let cwd = svc.cwd.to_string_lossy();
    backend::start_service(&tmux, &cwd, &svc.cmd, &pane_id).unwrap();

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
fn pane_usage_reports_running_process() {
    let env = TestEnv::new("usage");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"suse\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = backend::reconcile(&tmux, &cfg).unwrap();
    let (_, pane) = rec.ids[0].clone().unwrap();
    let cwd = cfg.services[0].cwd.to_string_lossy();
    backend::start_service(&tmux, &cwd, "sleep 30", &pane).unwrap();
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
    let rec = backend::reconcile(&tmux, &cfg).unwrap();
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
    backend::start_service(&tmux, &cwd, &cfg.services[0].cmd, &pane).unwrap();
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
    let env = TestEnv::new("health");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"shealth\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    backend::reconcile(&tmux, &cfg).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx_cmd, rx_cmd) = mpsc::channel();
    let (tx_msg, rx_msg) = mpsc::channel();
    let handle = poller::spawn(tmux, cfg.session.clone(), 100, rx_cmd, tx_msg);
    tx_cmd
        .send(PollCmd::HealthConfig(vec![tux::poller::HealthTarget {
            service: "a".into(),
            port,
            path: None,
            timeout_ms: 300,
            expect: None,
        }]))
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
    let env = TestEnv::new("logtee");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"slog\", \"socket\": \"{}\", \"log_dir\": \"logs\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    assert_eq!(cfg.log_dir, Some(env.dir.join("logs")));
    let tmux = env.tmux();
    let rec = backend::reconcile(&tmux, &cfg).unwrap();
    let (_, pane) = rec.ids[0].clone().unwrap();
    backend::start_tracked_service(
        &tmux,
        &cfg.session,
        "a",
        &dir,
        "printf 'logged-line\\n'; sleep 5",
        &pane,
    )
    .unwrap();
    let log_path = backend::service_log_path(cfg.log_dir.as_ref().unwrap(), &cfg.session, "a");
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
fn log_rotation_keeps_backup_when_service_starts() {
    let env = TestEnv::new("logrotate");
    let dir = env.dir.to_string_lossy();
    let service_dir = env.dir.join("logs").join("slogrot");
    fs::create_dir_all(&service_dir).unwrap();
    let log_path = service_dir.join("a.log");
    let old = "old-log-line\n".repeat(120);
    assert!(old.len() > 1024);
    fs::write(&log_path, &old).unwrap();
    env.write_cfg(&format!(
        "{{\"session\":\"slogrot\",\"socket\":\"{}\",\"log_dir\":\"logs\",\"log_max_bytes\":1024,\"log_max_files\":2,\"services\":[{{\"name\":\"a\",\"cwd\":\"{dir}\",\"cmd\":\"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = backend::reconcile(&tmux, &cfg).unwrap();
    let (_, pane) = rec.ids[0].clone().unwrap();
    backend::start_tracked_service(
        &tmux,
        &cfg.session,
        "a",
        &dir,
        "printf 'fresh-line\\n'; sleep 5",
        &pane,
    )
    .unwrap();
    assert!(
        wait_until(
            || fs::read_to_string(&log_path)
                .map(|s| s.contains("fresh-line"))
                .unwrap_or(false),
            Duration::from_secs(5)
        ),
        "fresh output did not reach rotated log"
    );
    let backup = service_dir.join("a.log.1");
    assert_eq!(fs::read_to_string(&backup).unwrap(), old);
    assert!(!fs::read_to_string(&log_path)
        .unwrap()
        .contains("old-log-line"));
}

#[test]
fn cli_status_start_and_stop_shortcuts() {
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
    let env = TestEnv::new("tracked");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"strack\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = backend::reconcile(&tmux, &cfg).unwrap();
    let (_, pane) = rec.ids[0].clone().unwrap();
    let status = backend::exit_status_path(&tmux, &cfg.session, "a");
    backend::clear_exit_status(&tmux, &cfg.session, "a");

    backend::start_tracked_service(&tmux, &cfg.session, "a", &dir, "sh -c 'exit 7'", &pane)
        .unwrap();
    assert!(
        wait_until(
            || backend::read_exit_status(&status) == Some(7),
            Duration::from_secs(5)
        ),
        "tracked command did not record exit 7"
    );

    backend::start_tracked_service(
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
        || backend::read_exit_status(&status) == Some(0),
        Duration::from_secs(5)
    ));

    backend::clear_exit_status(&tmux, &cfg.session, "a");
    assert!(!status.exists());
}

#[test]
fn start_service_changes_cwd_before_running_command() {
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
    let rec = backend::reconcile(&tmux, &cfg).unwrap();
    let (_, pane) = rec.ids[0].clone().unwrap();

    backend::start_service(&tmux, &sub_str, "pwd > marker", &pane).unwrap();
    let marker = sub.join("marker");
    assert!(
        wait_until(|| marker.exists(), Duration::from_secs(5)),
        "command did not run in configured cwd"
    );
    let printed = fs::canonicalize(fs::read_to_string(&marker).unwrap().trim()).unwrap();
    assert_eq!(printed, sub);
}

#[test]
fn poller_reports_capture_error_while_session_alive() {
    let env = TestEnv::new("caperr");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"scape\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = backend::reconcile(&tmux, &cfg).unwrap();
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
fn poller_resize_is_noop_without_error() {
    let env = TestEnv::new("resizewarn");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"sres\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = backend::reconcile(&tmux, &cfg).unwrap();
    let (_, pane_id) = rec.ids[0].clone().unwrap();
    let (tx_cmd, rx_cmd) = mpsc::channel();
    let (tx_msg, rx_msg) = mpsc::channel();
    let handle = poller::spawn(tmux, cfg.session.clone(), 100, rx_cmd, tx_msg);
    tx_cmd.send(PollCmd::Resize { cols: 80, rows: 24 }).unwrap();
    tx_cmd
        .send(PollCmd::Select {
            window_id: "@999999".into(),
            pane_id: pane_id.clone(),
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut captured = false;
    while Instant::now() < deadline && !captured {
        match rx_msg.recv_timeout(Duration::from_millis(100)) {
            Ok(PollMsg::Capture { pane_id: p, .. }) if p == pane_id => captured = true,
            Ok(PollMsg::Warning(msg)) => panic!("resize should not warn: {msg}"),
            Ok(PollMsg::Error(msg)) => panic!("resize failure escalated to Error: {msg}"),
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(captured, "poller did not capture after no-op resize");
    tx_cmd.send(PollCmd::Shutdown).unwrap();
    handle.join().unwrap();
}

#[test]
fn ensure_window_creates_named_window_in_cwd_in_existing_session() {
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
    backend::reconcile(&tmux, &cfg).unwrap();
    let panes = tmux.list_panes(&cfg.session).unwrap();
    let b_wid = panes
        .iter()
        .find(|p| p.window_name == "b")
        .unwrap()
        .window_id
        .clone();
    tmux.kill_window(&b_wid).unwrap();
    assert!(wait_until(
        || !tmux
            .list_panes(&cfg.session)
            .unwrap()
            .iter()
            .any(|p| p.window_name == "b"),
        Duration::from_secs(5)
    ));

    let (wid, pid) =
        backend::ensure_window(&tmux, &cfg.session, &cfg.services[1], &cfg.detach_key).unwrap();
    assert!(!wid.is_empty() && !pid.is_empty());
    let panes = tmux.list_panes(&cfg.session).unwrap();
    let pane = panes.iter().find(|p| p.pane_id == pid).unwrap();
    assert_eq!(pane.window_name, "b");
    assert_eq!(tmux.pane_current_path(&pid).unwrap(), sub_str);
}

#[test]
fn ensure_window_creates_missing_session_in_cwd() {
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
        backend::ensure_window(&tmux, &cfg.session, &cfg.services[0], &cfg.detach_key).unwrap();
    assert!(!wid.is_empty() && !pid.is_empty());
    assert!(tmux.has_session(&cfg.session).unwrap());
    let panes = tmux.list_panes(&cfg.session).unwrap();
    let pane = panes.iter().find(|p| p.pane_id == pid).unwrap();
    assert_eq!(pane.window_name, "a");
    assert_eq!(tmux.pane_current_path(&pid).unwrap(), sub_str);
}

#[test]
fn reconcile_warns_only_for_duplicate_window_names() {
    let env = TestEnv::new("splitwarn");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"ssplit\", \"socket\": \"{}\", \"services\": [{{\"name\": \"alpha\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();

    let rec = backend::reconcile(&tmux, &cfg).unwrap();
    assert!(rec.warnings.is_empty(), "{:?}", rec.warnings);
    assert!(rec.ids[0].is_some());
    assert!(rec.created[0]);

    let rec2 = backend::reconcile(&tmux, &cfg).unwrap();
    assert!(rec2.warnings.is_empty(), "{:?}", rec2.warnings);
    assert_eq!(rec2.ids, rec.ids);
    assert!(!rec2.created[0]);

    // Two separate windows with the same name still warn.
    tmux.new_window(&cfg.session, "alpha", &dir, &[], None)
        .unwrap();
    let rec3 = backend::reconcile(&tmux, &cfg).unwrap();
    assert!(
        rec3.warnings
            .iter()
            .any(|w| w.contains("multiple windows named \"alpha\"")),
        "{:?}",
        rec3.warnings
    );
    assert_eq!(rec3.ids[0], rec.ids[0]);
}

#[test]
fn reconcile_recreates_killed_window() {
    let env = TestEnv::new("deadwarn");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"sdead\", \"socket\": \"{}\", \"services\": [{{\"name\": \"alpha\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = backend::reconcile(&tmux, &cfg).unwrap();
    assert!(rec.created[0]);
    let (wid, pid) = rec.ids[0].clone().unwrap();
    tmux.kill_window(&wid).unwrap();
    assert!(tmux.list_panes(&cfg.session).unwrap().is_empty());

    let rec2 = backend::reconcile(&tmux, &cfg).unwrap();
    assert!(rec2.created[0], "missing window must be recreated");
    let (_, pid2) = rec2.ids[0].clone().unwrap();
    assert_ne!(pid2, pid);
    let panes = tmux.list_panes(&cfg.session).unwrap();
    let live = panes.iter().find(|p| p.pane_id == pid2).unwrap();
    assert!(!live.dead);
    assert_eq!(live.window_name, "alpha");
}

#[test]
fn ensure_window_adds_window_to_existing_session() {
    let env = TestEnv::new("ensureconflict");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"sec\", \"socket\": \"{}\", \"detach_key\": \"M-x\", \"services\": [{{\"name\": \"alpha\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    tmux.new_session("sec", "other", &dir, 200, 50, &[], None)
        .unwrap();
    let before = tmux.list_panes("sec").unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].window_name, "other");

    let (_, new_pane) = backend::ensure_window(&tmux, "sec", &cfg.services[0], "M-x").unwrap();
    let after = tmux.list_panes("sec").unwrap();
    assert_eq!(after.len(), before.len() + 1);
    assert!(after
        .iter()
        .any(|p| p.window_name == "other" && p.pane_id == before[0].pane_id));
    let added = after.iter().find(|p| p.pane_id == new_pane).unwrap();
    assert_eq!(added.window_name, "alpha");
    assert_eq!(
        tmux.pane_current_path(&new_pane).unwrap(),
        cfg.services[0].cwd.to_string_lossy()
    );
}

#[test]
fn cli_up_continues_after_autostart_failure() {
    let env = TestEnv::new("upfail");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"s5\", \"socket\": \"{}\", \"services\": [{{\"name\": \"bad\", \"cwd\": \"{dir}\", \"cmd\": \"echo bad > bad-marker\", \"shell\": \"/nonexistent/tux-shell\", \"autostart\": true}}, {{\"name\": \"good\", \"cwd\": \"{dir}\", \"cmd\": \"sh -c 'echo ok > marker'\", \"autostart\": true}}]}}",
        env.socket
    ));
    let bin = env!("CARGO_BIN_EXE_tux");
    let out = Command::new(bin)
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
    let rec = backend::reconcile(&tmux, &cfg).unwrap();
    for (i, marker) in [(0usize, "alpha-env"), (1usize, "beta-env")] {
        let (_, pane) = rec.ids[i].clone().unwrap();
        let svc = &cfg.services[i];
        let cwd = svc.cwd.to_string_lossy();
        backend::start_service(&tmux, &cwd, &svc.cmd, &pane).unwrap();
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
    tmux.kill_window(&beta_wid).unwrap();
    assert!(!tmux
        .list_panes(&cfg.session)
        .unwrap()
        .iter()
        .any(|p| p.window_name == "beta"));
    fs::remove_file(env.dir.join("beta-env")).unwrap();
    let (_, pane) = backend::ensure_window(&tmux, &cfg.session, beta, &cfg.detach_key).unwrap();
    let cwd = beta.cwd.to_string_lossy();
    backend::start_service(&tmux, &cwd, &beta.cmd, &pane).unwrap();
    assert!(wait_until(
        || env.dir.join("beta-env").exists(),
        Duration::from_secs(5)
    ));
    assert_eq!(
        fs::read_to_string(env.dir.join("beta-env")).unwrap(),
        "from-dotenv|hello world"
    );

    // Missing-session ensure_window branch.
    let fresh_session = "senv-missing";
    assert!(!tmux.has_session(fresh_session).unwrap());
    fs::remove_file(env.dir.join("alpha-env")).unwrap();
    let alpha = &cfg.services[0];
    let (_, pane) = backend::ensure_window(&tmux, fresh_session, alpha, &cfg.detach_key).unwrap();
    assert!(tmux.has_session(fresh_session).unwrap());
    let cwd = alpha.cwd.to_string_lossy();
    backend::start_service(&tmux, &cwd, &alpha.cmd, &pane).unwrap();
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
    let env = TestEnv::new("ansicap");
    let dir = env.dir.to_string_lossy();
    env.write_cfg(&format!(
        "{{\"session\": \"sansi\", \"socket\": \"{}\", \"services\": [{{\"name\": \"color\", \"cwd\": \"{dir}\", \"cmd\": \"sh -c 'printf \\\"\\\\033[31mred\\\\033[0m\\\\n\\\"; echo poller-ready; sleep 30'\", \"autostart\": true}}]}}",
        env.socket
    ));
    let cfg = env.config();
    let tmux = env.tmux();
    let rec = backend::reconcile(&tmux, &cfg).unwrap();
    let (window_id, pane_id) = rec.ids[0].clone().unwrap();
    let svc = &cfg.services[0];
    let cwd = svc.cwd.to_string_lossy();
    backend::start_service(&tmux, &cwd, &svc.cmd, &pane_id).unwrap();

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
    assert!(
        wait_until(
            || {
                let panes = tmux.poll_panes(&cfg.session).unwrap_or_default();
                let obs = panes.iter().find(|p| p.pane_id == pane_id);
                matches!(state::classify(obs), ServiceState::Idle)
            },
            Duration::from_secs(5)
        ),
        "pane did not become Idle after Ctrl+C"
    );
    backend::start_service(&tmux, &cwd, "echo changed-output; sleep 30", &pane_id).unwrap();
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

#[test]
fn cli_task_list_and_run() {
    let env = TestEnv::new("clitasks");
    let dir = env.dir.to_string_lossy();
    let cfg_path = env.write_cfg(&format!(
        "{{\"session\": \"stask\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}], \"tasks\": [{{\"name\": \"echoer\", \"cmd\": \"echo task-ok > marker && echo streamed\"}}, {{\"name\": \"fail\", \"cmd\": \"exit 7\"}}]}}",
        env.socket
    ));
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");

    let list = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "list"])
        .output()
        .unwrap();
    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    let stdout = String::from_utf8_lossy(&list.stdout);
    assert!(stdout.contains("echoer"), "{stdout}");
    assert!(stdout.contains("fail"), "{stdout}");

    let json = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "list", "--json"])
        .output()
        .unwrap();
    assert!(json.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    let tasks = parsed["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[0]["name"], "echoer");
    assert_eq!(tasks[0]["cmd"], "echo task-ok > marker && echo streamed");

    let run = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "run", "echoer"])
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(stdout.contains("streamed"), "{stdout}");
    assert_eq!(
        fs::read_to_string(env.dir.join("marker")).unwrap(),
        "task-ok\n"
    );

    let fail = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "run", "fail"])
        .output()
        .unwrap();
    assert!(!fail.status.success());
    let stderr = String::from_utf8_lossy(&fail.stderr);
    assert!(
        stderr.contains("task fail failed with exit code 7"),
        "{stderr}"
    );

    let missing = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "run", "missing"])
        .output()
        .unwrap();
    assert!(!missing.status.success());
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("unknown task \"missing\""), "{stderr}");
}

#[test]
fn cli_task_dry_run_prints_plan_without_running() {
    let env = TestEnv::new("taskdry");
    let dir = env.dir.to_string_lossy();
    let cfg_path = env.write_cfg(&format!(
        "{{\"session\": \"sdry\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}], \"tasks\": [{{\"name\": \"base\", \"cmd\": \"echo base > base.marker\"}}, {{\"name\": \"prep\", \"cmd\": \"echo prep > prep.marker\", \"depends_on\": [\"base\"]}}, {{\"name\": \"all\", \"cmd\": \"echo all > all.marker\", \"depends_on\": [\"prep\"]}}]}}",
        env.socket
    ));
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");

    let text = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "run", "all", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        text.status.success(),
        "{}",
        String::from_utf8_lossy(&text.stderr)
    );
    let stdout = String::from_utf8_lossy(&text.stdout);
    let base_pos = stdout.find("1. base:").expect(&stdout);
    let prep_pos = stdout.find("2. prep:").expect(&stdout);
    let all_pos = stdout.find("3. all:").expect(&stdout);
    assert!(base_pos < prep_pos && prep_pos < all_pos, "{stdout}");
    assert!(stdout.contains("deps: base"), "{stdout}");
    assert!(!env.dir.join("base.marker").exists());
    assert!(!env.dir.join("prep.marker").exists());
    assert!(!env.dir.join("all.marker").exists());

    let json = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "run", "all", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(json.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(parsed["task"], "all");
    let steps = parsed["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 3);
    assert_eq!(steps[0]["name"], "base");
    assert_eq!(steps[1]["name"], "prep");
    assert_eq!(steps[2]["name"], "all");
    assert_eq!(steps[2]["depends_on"][0], "prep");
    assert!(!env.dir.join("all.marker").exists());

    let unknown = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "run", "missing", "--dry-run"])
        .output()
        .unwrap();
    assert!(!unknown.status.success());
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("unknown task"));
}

#[test]
fn cli_task_dependencies_run_in_order_and_stop_on_failure() {
    let env = TestEnv::new("taskdeps");
    let dir = env.dir.to_string_lossy();
    let cfg_path = env.write_cfg(&format!(
        "{{\"session\": \"stdeps\", \"socket\": \"{}\", \"services\": [{{\"name\": \"a\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}], \"tasks\": [{{\"name\": \"base\", \"cmd\": \"echo base >> order.log\"}}, {{\"name\": \"prep\", \"cmd\": \"echo prep >> order.log\", \"depends_on\": [\"base\"]}}, {{\"name\": \"all\", \"cmd\": \"echo all >> order.log\", \"depends_on\": [\"prep\"]}}, {{\"name\": \"bad\", \"cmd\": \"exit 5\"}}, {{\"name\": \"blocked\", \"cmd\": \"echo blocked >> order.log\", \"depends_on\": [\"bad\"]}}]}}",
        env.socket
    ));
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");

    let list = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "list", "--json"])
        .output()
        .unwrap();
    assert!(list.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    let all = parsed["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "all")
        .unwrap();
    assert_eq!(all["depends_on"][0], "prep");

    let run = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "run", "all"])
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(
        fs::read_to_string(env.dir.join("order.log")).unwrap(),
        "base\nprep\nall\n"
    );

    let blocked = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "run", "blocked"])
        .output()
        .unwrap();
    assert!(!blocked.status.success());
    let stderr = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        stderr.contains("task bad failed with exit code 5"),
        "{stderr}"
    );
    assert!(
        !env.dir.join("order.log").exists()
            || !fs::read_to_string(env.dir.join("order.log"))
                .unwrap()
                .contains("blocked"),
        "blocked task must not run after failed dependency"
    );
}

#[test]
fn cli_restart_restarts_running_service() {
    let env = TestEnv::new("restartcli");
    let dir = env.dir.to_string_lossy();
    let cfg_path = env.write_cfg(&format!(
        "{{\"session\": \"srestartcli\", \"socket\": \"{}\", \"services\": [{{\"name\": \"worker\", \"cwd\": \"{dir}\", \"cmd\": \"sh -c 'echo boot >> marker; sleep 30'\", \"autostart\": true}}]}}",
        env.socket
    ));
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");
    let up = Command::new(bin)
        .args(["-c", &cfg_arg, "up"])
        .output()
        .unwrap();
    assert!(
        up.status.success(),
        "up failed: {}",
        String::from_utf8_lossy(&up.stderr)
    );
    let marker = env.dir.join("marker");
    assert!(wait_until(
        || fs::read_to_string(&marker)
            .map(|s| s.lines().count() == 1)
            .unwrap_or(false),
        Duration::from_secs(5)
    ));

    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "restart", "worker"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "restart failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("worker: restart sent"));
    assert!(
        wait_until(
            || fs::read_to_string(&marker)
                .map(|s| s.lines().count() >= 2)
                .unwrap_or(false),
            Duration::from_secs(5)
        ),
        "worker was not launched again after restart"
    );
    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "restart", "nope"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown service"));
}

#[test]
fn cli_logs_tails_and_follows_service_log() {
    let env = TestEnv::new("logscli");
    let dir = env.dir.to_string_lossy();
    let log_dir = env.dir.join("logs");
    let service_dir = log_dir.join("slogscli");
    fs::create_dir_all(&service_dir).unwrap();
    let log_path = service_dir.join("api.log");
    fs::write(&log_path, "one\ntwo\nthree\nfour\nfive\n").unwrap();
    fs::write(service_dir.join("api.log.1"), "alpha\nbeta\n").unwrap();
    let cfg_path = env.write_cfg(&format!(
        "{{\"session\": \"slogscli\", \"socket\": \"{}\", \"log_dir\": \"{}\", \"services\": [{{\"name\": \"api\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket, log_dir.display()
    ));
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");
    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "logs", "api", "--lines", "2"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "logs failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "four\nfive\n");

    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "logs", "api", "--lines", "6"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "beta\none\ntwo\nthree\nfour\nfive\n"
    );

    let mut follow = Command::new(bin)
        .args(["-c", &cfg_arg, "logs", "api", "--lines", "1", "--follow"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    fs::write(&log_path, "one\ntwo\nthree\nfour\nfive\nsix\n").unwrap();
    std::thread::sleep(Duration::from_millis(600));
    fs::rename(&log_path, service_dir.join("api.log.1")).unwrap();
    fs::write(&log_path, "seven\n").unwrap();
    std::thread::sleep(Duration::from_millis(600));
    follow.kill().unwrap();
    let out = follow.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("five\n"), "{text}");
    assert!(text.contains("six\n"), "{text}");
    assert!(text.contains("seven\n"), "{text}");
    assert!(!text.contains("four\n"), "{text}");

    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "logs", "nope"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown service"));
}

#[test]
fn cli_doctor_reports_checks_and_fails_on_errors() {
    let env = TestEnv::new("doctorcli");
    let dir = env.dir.to_string_lossy();
    let log_dir = env.dir.join("logs");
    fs::create_dir_all(&log_dir).unwrap();
    let cfg_path = env.write_cfg(&format!(
        "{{\"session\": \"sdoctorcli\", \"socket\": \"{}\", \"log_dir\": \"{}\", \"services\": [{{\"name\": \"api\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\", \"port\": 18080, \"health_path\": \"/healthz\"}}]}}",
        env.socket, log_dir.display()
    ));
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");
    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "doctor", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"ok\":true"), "{stdout}");
    assert!(stdout.contains("\"name\":\"config\""), "{stdout}");
    assert!(stdout.contains("\"name\":\"supervisor\""), "{stdout}");
    assert!(stdout.contains("GET /healthz on port 18080"), "{stdout}");

    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "doctor"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("ok    config"), "{text}");
    assert!(text.contains("warn  supervisor"), "{text}");

    let bad_dir = env.dir.join("not-a-dir");
    fs::write(&bad_dir, "file").unwrap();
    env.write_cfg(&format!(
        "{{\"session\": \"sdoctorcli\", \"socket\": \"{}\", \"log_dir\": \"{}\", \"services\": [{{\"name\": \"api\", \"cwd\": \"{dir}\", \"cmd\": \"sleep 30\"}}]}}",
        env.socket, bad_dir.display()
    ));
    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "doctor", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"ok\":false"), "{stdout}");
    assert!(stdout.contains("is not a directory"), "{stdout}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("doctor found"));
}

#[test]
fn cli_doctor_probes_healthy_endpoint() {
    let env = TestEnv::new("doctorprobe");
    let dir = env.dir.to_string_lossy();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let mut buf = [0u8; 512];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    assert!(req.starts_with("GET /healthz "), "{req}");
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    return;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return,
            }
        }
    });
    let cfg_path = env.write_cfg(&format!(
        "{{\"session\":\"sdoctorprobe\",\"socket\":\"{}\",\"services\":[{{\"name\":\"api\",\"cwd\":\"{dir}\",\"cmd\":\"sleep 30\",\"port\":{port},\"health_path\":\"/healthz\"}}]}}",
        env.socket
    ));
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let out = Command::new(env!("CARGO_BIN_EXE_tux"))
        .args(["-c", &cfg_arg, "doctor", "--json"])
        .output()
        .unwrap();
    server.join().unwrap();
    assert!(
        out.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("\"name\":\"service api.health\",\"status\":\"ok\""),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("GET /healthz on port {port} reachable")),
        "{stdout}"
    );
}

#[test]
fn cli_ports_and_graph_export() {
    let env = TestEnv::new("portsgraph");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let cfg_path = env.write_cfg(&format!(
        "{{\"session\":\"sports\",\"services\":[{{\"name\":\"api\",\"cmd\":\"sleep 30\",\"port\":{port},\"groups\":[\"backend\"],\"depends_on\":[\"db\"]}},{{\"name\":\"worker\",\"cmd\":\"sleep 30\",\"port\":{port}}},{{\"name\":\"db\",\"cmd\":\"sleep 30\"}}]}}"
    ));
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");
    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "ports", "--json"])
        .output()
        .unwrap();
    drop(listener);
    assert!(
        out.status.success(),
        "ports failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!(
            "\"port\":{port},\"services\":[\"api\",\"worker\"],\"duplicate\":true,\"reachable\":true"
        )),
        "{stdout}"
    );
    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "ports"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("duplicate"), "{stdout}");
    assert!(stdout.contains("api, worker"), "{stdout}");

    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "graph", "--format", "dot"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "digraph tux {\n  \"api\" -> \"db\";\n  \"worker\";\n  \"db\";\n}\n"
    );
    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "graph", "--format", "mermaid"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "graph TD\n  api --> db\n  worker\n  db\n"
    );
    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "graph", "--format", "json"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"session\":\"sports\""), "{stdout}");
    assert!(
        stdout.contains(&format!(
            "\"name\":\"api\",\"depends_on\":[\"db\"],\"groups\":[\"backend\"],\"port\":{port}"
        )),
        "{stdout}"
    );
    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "graph", "--format", "nope"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown graph format"));
    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "doctor", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("duplicate port"));
}

#[test]
fn cli_logs_grep_filters_and_output_writes_file() {
    let env = TestEnv::new("logsgrep");
    let log_dir = env.dir.join("logs");
    let cfg_path = env.write_cfg(&format!(
        "{{\"session\":\"slogs\",\"log_dir\":\"{}\",\"services\":[{{\"name\":\"api\",\"cmd\":\"sleep 30\"}}]}}",
        log_dir.display()
    ));
    let path = backend::service_log_path(&log_dir, "slogs", "api");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "boot ok\nwarn disk\nerror boom\ninfo done\n").unwrap();
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");
    let out = Command::new(bin)
        .args([
            "-c", &cfg_arg, "logs", "api", "--lines", "10", "--grep", "err|warn",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "logs failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "warn disk\nerror boom\n"
    );
    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "logs", "api", "--grep", "("])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid grep pattern"));

    let dest = env.dir.join("tail.txt");
    let dest_arg = dest.to_string_lossy().into_owned();
    let out = Command::new(bin)
        .args([
            "-c", &cfg_arg, "logs", "api", "--lines", "2", "--output", &dest_arg,
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        fs::read_to_string(&dest).unwrap(),
        "error boom\ninfo done\n"
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("wrote"));
    let out = Command::new(bin)
        .args([
            "-c", &cfg_arg, "logs", "api", "--grep", "warn", "--output", &dest_arg,
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(fs::read_to_string(&dest).unwrap(), "warn disk\n");
}

#[test]
fn cli_init_and_config_fmt() {
    let env = TestEnv::new("initfmt");
    let bin = env!("CARGO_BIN_EXE_tux");
    let out = Command::new(bin)
        .current_dir(&env.dir)
        .args(["init", "demo.json", "--session", "starter"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let path = env.dir.join("demo.json");
    let cfg = config::load(&path).unwrap();
    assert_eq!(cfg.session, "starter");
    assert_eq!(cfg.services.len(), 1);
    assert!(String::from_utf8_lossy(&out.stdout).contains("created"));
    let out = Command::new(bin)
        .current_dir(&env.dir)
        .args(["init", "demo.json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("already exists"));
    let out = Command::new(bin)
        .current_dir(&env.dir)
        .args(["init", "demo.json", "--force", "--session", "other"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(config::load(&path).unwrap().session, "other");

    let messy = env.dir.join("messy.json");
    fs::write(
        &messy,
        "{\"session\":\"s\",\"services\":[{\"name\":\"a\",\"cmd\":\"x\"}]}",
    )
    .unwrap();
    let messy_arg = messy.to_string_lossy().into_owned();
    let out = Command::new(bin)
        .args(["-c", &messy_arg, "config", "fmt", "--check"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let out = Command::new(bin)
        .args(["-c", &messy_arg, "config", "fmt"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "fmt failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = fs::read_to_string(&messy).unwrap();
    assert!(text.contains("\n  \"services\": ["), "{text}");
    assert!(text.ends_with('\n'));
    let out = Command::new(bin)
        .args(["-c", &messy_arg, "config", "fmt", "--check"])
        .output()
        .unwrap();
    assert!(out.status.success());
    fs::write(&messy, "{bad").unwrap();
    let out = Command::new(bin)
        .args(["-c", &messy_arg, "config", "fmt"])
        .output()
        .unwrap();
    assert!(!out.status.success());
}

#[test]
fn cli_config_validate_reports_ok_and_errors() {
    let env = TestEnv::new("validatecli");
    let cfg_path = env.write_cfg(
        "{\"session\":\"svalidate\",\"profiles\":{\"api\":[\"api\"]},\"services\":[{\"name\":\"api\",\"cmd\":\"sleep 30\"},{\"name\":\"web\",\"cmd\":\"sleep 30\"}]}",
    );
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");
    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "config", "validate"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "validate failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.starts_with("ok "), "{stdout}");
    assert!(stdout.contains("session svalidate"), "{stdout}");
    assert!(stdout.contains("2 services"), "{stdout}");

    let out = Command::new(bin)
        .args([
            "-c",
            &cfg_arg,
            "--profile",
            "api",
            "config",
            "validate",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"ok\":true"), "{stdout}");
    assert!(stdout.contains("\"services\":1"), "{stdout}");
    assert!(stdout.contains("\"profile\":\"api\""), "{stdout}");

    env.write_cfg(
        "{\"session\":\"svalidate\",\"bogus\":true,\"services\":[{\"name\":\"api\",\"cmd\":\"sleep 30\"}]}",
    );
    let out = Command::new(bin)
        .args(["-c", &cfg_arg, "config", "validate", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"ok\":false"), "{stdout}");
    assert!(stdout.contains("bogus"), "{stdout}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown field"));
}

#[test]
fn cli_workspaces_registry_manages_entries() {
    let env = TestEnv::new("wscli");
    let xdg = env.dir.join("xdg");
    let a = env.dir.join("a.json");
    let b = env.dir.join("b.json");
    fs::write(
        &a,
        r#"{"session":"wa","services":[{"name":"a","cmd":"sleep 1"}]}"#,
    )
    .unwrap();
    fs::write(
        &b,
        r#"{"session":"wb","services":[{"name":"b","cmd":"sleep 1"},{"name":"c","cmd":"sleep 1"}]}"#,
    )
    .unwrap();
    let invalid = env.dir.join("bad.json");
    fs::write(&invalid, r#"{"session":"bad","bogus":true}"#).unwrap();
    let bin = env!("CARGO_BIN_EXE_tux");
    let run = |args: &[&str]| {
        Command::new(bin)
            .env("XDG_CONFIG_HOME", &xdg)
            .args(args)
            .output()
            .unwrap()
    };

    let empty = run(&["workspaces", "list"]);
    assert!(empty.status.success());
    assert_eq!(
        String::from_utf8_lossy(&empty.stdout),
        "no workspaces registered\n"
    );

    let a_arg = a.to_string_lossy().into_owned();
    let b_arg = b.to_string_lossy().into_owned();
    let bad_arg = invalid.to_string_lossy().into_owned();
    for path in [&a_arg, &b_arg] {
        let add = run(&["workspaces", "add", path]);
        assert!(
            add.status.success(),
            "add failed: {}",
            String::from_utf8_lossy(&add.stderr)
        );
        assert!(
            String::from_utf8_lossy(&add.stdout).starts_with("registered "),
            "{}",
            String::from_utf8_lossy(&add.stdout)
        );
    }
    let bad = run(&["workspaces", "add", &bad_arg]);
    assert!(!bad.status.success());

    let list = run(&["workspaces", "list", "--json"]);
    assert!(list.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    let workspaces = parsed["workspaces"].as_array().unwrap();
    assert_eq!(workspaces.len(), 2);
    assert_eq!(workspaces[0]["session"], "wa");
    assert_eq!(workspaces[0]["services"], 1);
    assert_eq!(workspaces[1]["session"], "wb");
    assert_eq!(workspaces[1]["services"], 2);
    let text = run(&["workspaces", "list"]);
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(stdout.contains("wa\t1 services\t"), "{stdout}");
    assert!(stdout.contains("wb\t2 services\t"), "{stdout}");

    let remove = run(&["workspaces", "remove", &a_arg]);
    assert!(remove.status.success());
    assert!(String::from_utf8_lossy(&remove.stdout).starts_with("removed "));
    let again = run(&["workspaces", "remove", &a_arg]);
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("workspace not registered"));

    let registry = xdg.join("tux").join("workspaces");
    let b_canon = b.canonicalize().unwrap().to_string_lossy().into_owned();
    let stale = env.dir.join("gone.json").to_string_lossy().into_owned();
    let mut raw = fs::read_to_string(&registry).unwrap();
    raw.push_str(&format!("{stale}\n{b_canon}\n"));
    fs::write(&registry, raw).unwrap();
    let prune = run(&["workspaces", "prune", "--json"]);
    assert!(
        prune.status.success(),
        "prune failed: {}",
        String::from_utf8_lossy(&prune.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&prune.stdout).unwrap();
    let removed = parsed["removed"].as_array().unwrap();
    assert_eq!(removed.len(), 2, "{parsed}");
    assert!(removed.iter().any(|v| v == &stale), "{parsed}");
    assert!(removed.iter().any(|v| v == &b_canon), "{parsed}");
    assert_eq!(parsed["remaining"], 1);
    let prune_again = run(&["workspaces", "prune"]);
    assert!(prune_again.status.success());
    assert_eq!(
        String::from_utf8_lossy(&prune_again.stdout),
        "pruned 0 stale workspace(s)\n"
    );
    let list = run(&["workspaces", "list", "--json"]);
    let parsed: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(parsed["workspaces"].as_array().unwrap().len(), 1);
}

#[test]
fn cli_task_timeout_and_metadata() {
    let env = TestEnv::new("tasktimeout");
    let cfg_path = env.write_cfg(
        r#"{"session":"staskto","services":[{"name":"a","cmd":"sleep 30"}],"tasks":[{"name":"slow","cmd":"sleep 5; echo late > late.txt","timeout_secs":1},{"name":"after","cmd":"echo done > done.txt","depends_on":["slow"]},{"name":"quick","cmd":"echo ok > ok.txt"}]}"#,
    );
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");

    let list = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "list", "--json"])
        .output()
        .unwrap();
    assert!(list.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(parsed["tasks"][0]["name"], "slow");
    assert_eq!(parsed["tasks"][0]["timeout_secs"], 1);
    assert!(parsed["tasks"][2]["timeout_secs"].is_null());
    let list_text = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "list"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&list_text.stdout).contains("timeout: 1s"));

    let dry = Command::new(bin)
        .args([
            "-c",
            &cfg_arg,
            "task",
            "run",
            "after",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(dry.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(parsed["steps"].as_array().unwrap().len(), 2);
    assert_eq!(parsed["steps"][0]["timeout_secs"], 1);
    assert!(parsed["steps"][1]["timeout_secs"].is_null());
    assert!(!env.dir.join("late.txt").exists());
    assert!(!env.dir.join("done.txt").exists());

    let started = Instant::now();
    let run = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "run", "after"])
        .output()
        .unwrap();
    assert!(!run.status.success());
    assert!(
        String::from_utf8_lossy(&run.stderr).contains("task slow timed out after 1s"),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(started.elapsed() < Duration::from_secs(4));
    assert!(!env.dir.join("late.txt").exists());
    assert!(!env.dir.join("done.txt").exists());

    let ok = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "run", "quick"])
        .output()
        .unwrap();
    assert!(ok.status.success());
    assert!(env.dir.join("ok.txt").exists());
}

#[test]
fn cli_dependents_wait_and_status_filters() {
    let env = TestEnv::new("depsfilters");
    let dir = env.dir.to_string_lossy();
    let cfg_path = env.write_cfg(&format!(
        "{{\"session\":\"sfilters\",\"socket\":\"{}\",\"services\":[{{\"name\":\"db\",\"cwd\":\"{dir}\",\"cmd\":\"sleep 30\",\"autostart\":true}},{{\"name\":\"api\",\"cwd\":\"{dir}\",\"cmd\":\"sleep 30\",\"autostart\":true,\"groups\":[\"backend\"],\"depends_on\":[\"db\"]}},{{\"name\":\"worker\",\"cwd\":\"{dir}\",\"cmd\":\"sleep 30\",\"autostart\":true,\"groups\":[\"backend\"],\"depends_on\":[\"api\"]}},{{\"name\":\"dbadmin\",\"cwd\":\"{dir}\",\"cmd\":\"sleep 30\",\"autostart\":true,\"groups\":[\"ops\"],\"depends_on\":[\"db\"]}},{{\"name\":\"stopped\",\"cwd\":\"{dir}\",\"cmd\":\"sleep 30\",\"autostart\":true,\"groups\":[\"backend\"]}}]}}",
        env.socket
    ));
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");
    let up = Command::new(bin)
        .args(["-c", &cfg_arg, "up"])
        .output()
        .unwrap();
    assert!(
        up.status.success(),
        "{}",
        String::from_utf8_lossy(&up.stderr)
    );

    let direct = Command::new(bin)
        .args(["-c", &cfg_arg, "dependents", "db"])
        .output()
        .unwrap();
    assert!(direct.status.success());
    assert_eq!(String::from_utf8_lossy(&direct.stdout), "api\ndbadmin\n");
    let transitive = Command::new(bin)
        .args(["-c", &cfg_arg, "dependents", "db", "--transitive", "--json"])
        .output()
        .unwrap();
    assert!(transitive.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&transitive.stdout).unwrap();
    assert_eq!(parsed["service"], "db");
    assert_eq!(
        parsed["dependents"],
        serde_json::json!(["worker", "api", "dbadmin"])
    );
    let none = Command::new(bin)
        .args(["-c", &cfg_arg, "dependents", "worker"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&none.stdout), "no dependents\n");
    let unknown = Command::new(bin)
        .args(["-c", &cfg_arg, "dependents", "nope"])
        .output()
        .unwrap();
    assert!(!unknown.status.success());
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("unknown service"));

    let wait_all = Command::new(bin)
        .args(["-c", &cfg_arg, "wait", "--all", "--timeout", "5"])
        .output()
        .unwrap();
    assert!(
        wait_all.status.success(),
        "{}",
        String::from_utf8_lossy(&wait_all.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&wait_all.stdout),
        "db: ready\napi: ready\nworker: ready\ndbadmin: ready\nstopped: ready\n"
    );
    let wait_group = Command::new(bin)
        .args([
            "-c",
            &cfg_arg,
            "wait",
            "--group",
            "backend",
            "--timeout",
            "5",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        wait_group.status.success(),
        "{}",
        String::from_utf8_lossy(&wait_group.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&wait_group.stdout).unwrap();
    assert_eq!(parsed["ready"], true);
    let names: Vec<&str> = parsed["services"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["service"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["db", "api", "worker", "stopped"]);
    let wait_none = Command::new(bin)
        .args(["-c", &cfg_arg, "wait"])
        .output()
        .unwrap();
    assert!(!wait_none.status.success());
    assert!(String::from_utf8_lossy(&wait_none.stderr).contains("specify a service"));

    let stop = Command::new(bin)
        .args(["-c", &cfg_arg, "stop", "stopped"])
        .output()
        .unwrap();
    assert!(
        stop.status.success(),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );
    let idle = |want: &str| -> bool {
        let out = Command::new(bin)
            .args(["-c", &cfg_arg, "status", "--json"])
            .output()
            .unwrap();
        if !out.status.success() {
            return false;
        }
        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let stopped = parsed["services"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "stopped")
            .unwrap();
        stopped["state"] == want
    };
    assert!(wait_until(|| idle("idle"), Duration::from_secs(5)));

    let running = Command::new(bin)
        .args(["-c", &cfg_arg, "status", "--state", "running", "--json"])
        .output()
        .unwrap();
    assert!(running.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&running.stdout).unwrap();
    let names: Vec<&str> = parsed["services"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["db", "api", "worker", "dbadmin"]);
    let filtered = Command::new(bin)
        .args([
            "-c", &cfg_arg, "status", "--group", "backend", "--state", "idle", "--json",
        ])
        .output()
        .unwrap();
    assert!(filtered.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&filtered.stdout).unwrap();
    let names: Vec<&str> = parsed["services"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["stopped"]);
    let bad = Command::new(bin)
        .args(["-c", &cfg_arg, "status", "--state", "bogus"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("unknown state"));
}

#[test]
fn cli_logs_list_reports_files_and_backups() {
    let env = TestEnv::new("logslist");
    let log_dir = env.dir.join("logs");
    let cfg_path = env.write_cfg(&format!(
        "{{\"session\":\"slist\",\"log_dir\":\"{}\",\"services\":[{{\"name\":\"api\",\"cmd\":\"sleep 30\"}},{{\"name\":\"worker\",\"cmd\":\"sleep 30\"}}]}}",
        log_dir.display()
    ));
    let path = backend::service_log_path(&log_dir, "slist", "api");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "hello\n").unwrap();
    fs::write(log_backup_path(&path, 1), "older\n").unwrap();
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");

    let text = Command::new(bin)
        .args(["-c", &cfg_arg, "logs", "--list"])
        .output()
        .unwrap();
    assert!(
        text.status.success(),
        "{}",
        String::from_utf8_lossy(&text.stderr)
    );
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(
        stdout.contains("api 6 bytes (+1 backups, 6 bytes)"),
        "{stdout}"
    );
    assert!(stdout.contains("worker missing"), "{stdout}");

    let json = Command::new(bin)
        .args(["-c", &cfg_arg, "logs", "--list", "--json"])
        .output()
        .unwrap();
    assert!(json.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    let logs = parsed["logs"].as_array().unwrap();
    assert_eq!(logs[0]["service"], "api");
    assert_eq!(logs[0]["exists"], true);
    assert_eq!(logs[0]["bytes"], 6);
    assert_eq!(logs[0]["backups"], 1);
    assert_eq!(logs[0]["backup_bytes"], 6);
    assert_eq!(logs[1]["service"], "worker");
    assert_eq!(logs[1]["exists"], false);
    assert_eq!(logs[1]["bytes"], 0);

    env.write_cfg(r#"{"session":"slist","services":[{"name":"api","cmd":"sleep 30"}]}"#);
    let missing = Command::new(bin)
        .args(["-c", &cfg_arg, "logs", "--list"])
        .output()
        .unwrap();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("log_dir is not configured"));
}

fn log_backup_path(path: &Path, n: u32) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".{n}"));
    PathBuf::from(os)
}

#[test]
fn cli_default_profile_applies_and_cli_overrides() {
    let env = TestEnv::new("defaultprofile");
    let dir = env.dir.to_string_lossy();
    let cfg_path = env.write_cfg(&format!(
        "{{\"session\":\"sdprof\",\"socket\":\"{}\",\"profiles\":{{\"dev\":[\"api\"],\"ops\":[\"worker\"]}},\"default_profile\":\"dev\",\"services\":[{{\"name\":\"api\",\"cwd\":\"{dir}\",\"cmd\":\"sleep 30\"}},{{\"name\":\"worker\",\"cwd\":\"{dir}\",\"cmd\":\"sleep 30\"}}]}}",
        env.socket
    ));
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");

    let names_for = |extra: &[&str]| -> Vec<String> {
        let mut args = vec!["-c", cfg_arg.as_str()];
        args.extend_from_slice(extra);
        args.extend_from_slice(&["status", "--json"]);
        let out = Command::new(bin).args(&args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        parsed["services"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(names_for(&[]), vec!["api".to_string()]);
    assert_eq!(names_for(&["--profile", "ops"]), vec!["worker".to_string()]);

    let validate = Command::new(bin)
        .args(["-c", &cfg_arg, "config", "validate", "--json"])
        .output()
        .unwrap();
    assert!(validate.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&validate.stdout).unwrap();
    assert_eq!(parsed["profile"], "dev");
    assert_eq!(parsed["services"], 1);
    let validate_ops = Command::new(bin)
        .args([
            "-c",
            &cfg_arg,
            "--profile",
            "ops",
            "config",
            "validate",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(validate_ops.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&validate_ops.stdout).unwrap();
    assert_eq!(parsed["profile"], "ops");

    env.write_cfg(&format!(
        "{{\"session\":\"sdprof\",\"socket\":\"{}\",\"profiles\":{{\"dev\":[\"api\"]}},\"default_profile\":\"missing\",\"services\":[{{\"name\":\"api\",\"cwd\":\"{dir}\",\"cmd\":\"sleep 30\"}}]}}",
        env.socket
    ));
    let bad = Command::new(bin)
        .args(["-c", &cfg_arg, "config", "validate", "--json"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    let stdout = String::from_utf8_lossy(&bad.stdout);
    assert!(stdout.contains("\"ok\":false"), "{stdout}");
    assert!(stdout.contains("default_profile"), "{stdout}");
}

#[test]
fn cli_task_env_and_retries() {
    let env = TestEnv::new("taskenvretries");
    let dir = env.dir.to_string_lossy();
    let body = serde_json::json!({
        "session": "staskenv",
        "services": [{"name": "a", "cwd": dir, "cmd": "sleep 30"}],
        "tasks": [
            {
                "name": "flaky",
                "cmd": "if [ -f attempt ]; then printf '%s' \"$GREETING\" > done.txt; else touch attempt; exit 3; fi",
                "retries": 2,
                "env": {"GREETING": "hello"},
                "timeout_secs": 5
            },
            {"name": "slow", "cmd": "sleep 5", "retries": 1, "timeout_secs": 1},
            {"name": "once", "cmd": "exit 7", "retries": 0}
        ]
    });
    let cfg_path = env.write_cfg(&body.to_string());
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");

    let list = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "list", "--json"])
        .output()
        .unwrap();
    assert!(list.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(parsed["tasks"][0]["retries"], 2);
    assert_eq!(parsed["tasks"][0]["env"]["GREETING"], "hello");
    assert_eq!(parsed["tasks"][2]["retries"], 0);
    assert_eq!(parsed["tasks"][2]["env"], serde_json::json!({}));

    let dry = Command::new(bin)
        .args([
            "-c",
            &cfg_arg,
            "task",
            "run",
            "flaky",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(dry.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(parsed["steps"][0]["retries"], 2);
    assert_eq!(parsed["steps"][0]["env"]["GREETING"], "hello");
    let dry_text = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "run", "flaky", "--dry-run"])
        .output()
        .unwrap();
    assert!(dry_text.status.success());
    let stdout = String::from_utf8_lossy(&dry_text.stdout);
    assert!(stdout.contains("retries: 2"), "{stdout}");
    assert!(stdout.contains("env: GREETING"), "{stdout}");
    assert!(!stdout.contains("hello"), "{stdout}");

    let run = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "run", "flaky"])
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(
        fs::read_to_string(env.dir.join("done.txt")).unwrap(),
        "hello"
    );
    assert!(
        String::from_utf8_lossy(&run.stderr).contains("attempt 1/3 failed; retrying"),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );

    let slow = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "run", "slow"])
        .output()
        .unwrap();
    assert!(!slow.status.success());
    let stderr = String::from_utf8_lossy(&slow.stderr);
    assert!(stderr.contains("attempt 1/2 failed; retrying"), "{stderr}");
    assert!(stderr.contains("task slow timed out after 1s"), "{stderr}");

    let once = Command::new(bin)
        .args(["-c", &cfg_arg, "task", "run", "once"])
        .output()
        .unwrap();
    assert!(!once.status.success());
    let stderr = String::from_utf8_lossy(&once.stderr);
    assert!(
        stderr.contains("task once failed with exit code 7"),
        "{stderr}"
    );
    assert!(!stderr.contains("retrying"), "{stderr}");
}

#[test]
fn cli_config_show_profiles_and_snapshot() {
    let env = TestEnv::new("showprofiles");
    let dir = env.dir.to_string_lossy();
    let body = serde_json::json!({
        "session": "sshow",
        "profiles": {"dev": ["api"], "ops": ["worker"]},
        "default_profile": "dev",
        "services": [
            {
                "name": "api",
                "cwd": dir,
                "cmd": "sleep 30",
                "groups": ["backend"],
                "env": {"API_TOKEN": "tokval8"}
            },
            {
                "name": "worker",
                "cwd": dir,
                "cmd": "sleep 30",
                "groups": ["ops"]
            }
        ],
        "tasks": [{"name": "migrate", "cmd": "echo hi", "env": {"TASK_TOKEN": "tokval9"}}]
    });
    let cfg_path = env.write_cfg(&body.to_string());
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");

    let profiles = Command::new(bin)
        .args(["-c", &cfg_arg, "profiles", "--json"])
        .output()
        .unwrap();
    assert!(
        profiles.status.success(),
        "{}",
        String::from_utf8_lossy(&profiles.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&profiles.stdout).unwrap();
    assert_eq!(parsed["default_profile"], "dev");
    assert_eq!(parsed["profiles"][0]["name"], "dev");
    assert_eq!(
        parsed["profiles"][0]["services"],
        serde_json::json!(["api"])
    );
    assert_eq!(parsed["profiles"][1]["name"], "ops");
    assert_eq!(
        parsed["profiles"][1]["services"],
        serde_json::json!(["worker"])
    );
    let profiles_text = Command::new(bin)
        .args(["-c", &cfg_arg, "profiles"])
        .output()
        .unwrap();
    assert!(profiles_text.status.success());
    let stdout = String::from_utf8_lossy(&profiles_text.stdout);
    assert!(stdout.contains("default_profile: dev"), "{stdout}");
    assert!(stdout.contains("dev (default):"), "{stdout}");
    assert!(
        stdout.contains("ops: targets worker -> services worker"),
        "{stdout}"
    );

    let show = Command::new(bin)
        .args(["-c", &cfg_arg, "config", "show", "--json"])
        .output()
        .unwrap();
    assert!(
        show.status.success(),
        "{}",
        String::from_utf8_lossy(&show.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(parsed["active_profile"], "dev");
    assert_eq!(parsed["default_profile"], "dev");
    assert_eq!(parsed["services"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["services"][0]["name"], "api");
    assert_eq!(parsed["services"][0]["env"]["API_TOKEN"], "***");
    assert_eq!(parsed["tasks"][0]["env"]["TASK_TOKEN"], "***");
    let show_secrets = Command::new(bin)
        .args(["-c", &cfg_arg, "config", "show", "--json", "--secrets"])
        .output()
        .unwrap();
    assert!(show_secrets.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&show_secrets.stdout).unwrap();
    assert_eq!(parsed["services"][0]["env"]["API_TOKEN"], "tokval8");
    assert_eq!(parsed["tasks"][0]["env"]["TASK_TOKEN"], "tokval9");
    let show_text = Command::new(bin)
        .args(["-c", &cfg_arg, "config", "show"])
        .output()
        .unwrap();
    assert!(show_text.status.success());
    let stdout = String::from_utf8_lossy(&show_text.stdout);
    assert!(stdout.contains("active_profile: dev"), "{stdout}");
    assert!(stdout.contains("API_TOKEN=***"), "{stdout}");
    assert!(!stdout.contains("tokval8"), "{stdout}");
    let show_ops = Command::new(bin)
        .args([
            "-c",
            &cfg_arg,
            "--profile",
            "ops",
            "config",
            "show",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(show_ops.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&show_ops.stdout).unwrap();
    assert_eq!(parsed["active_profile"], "ops");
    assert_eq!(parsed["services"][0]["name"], "worker");

    let snap_path = cfg_path.with_extension("snapshot.json");
    fs::write(
        &snap_path,
        r#"{"workspace":"/tmp/app/tux.json","selected":"api","focus":"preview","search":"err","filter":"backend","theme":"ocean","zoom":true,"split":false,"profile":"dev","wrap":true,"split_neighbor":"worker","overview_filter":2,"overview_sort":1,"task_selected":"migrate","log_filter":"warn","scroll":{"api":4}}"#,
    )
    .unwrap();
    let show_snap = Command::new(bin)
        .args(["-c", &cfg_arg, "snapshot", "show", "--json"])
        .output()
        .unwrap();
    assert!(show_snap.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&show_snap.stdout).unwrap();
    assert_eq!(parsed["snapshot"]["selected"], "api");
    assert_eq!(parsed["snapshot"]["log_filter"], "warn");
    assert_eq!(parsed["snapshot"]["scroll"]["api"], 4);
    let snap_text = Command::new(bin)
        .args(["-c", &cfg_arg, "snapshot", "show"])
        .output()
        .unwrap();
    assert!(snap_text.status.success());
    let stdout = String::from_utf8_lossy(&snap_text.stdout);
    assert!(stdout.contains("selected: api"), "{stdout}");
    assert!(stdout.contains("theme: ocean"), "{stdout}");
    assert!(stdout.contains("scroll.api: 4"), "{stdout}");
    let reset = Command::new(bin)
        .args(["-c", &cfg_arg, "snapshot", "reset"])
        .output()
        .unwrap();
    assert!(reset.status.success());
    assert!(String::from_utf8_lossy(&reset.stdout).contains("removed snapshot"));
    assert!(!snap_path.exists());
    let show_empty = Command::new(bin)
        .args(["-c", &cfg_arg, "snapshot", "show", "--json"])
        .output()
        .unwrap();
    assert!(show_empty.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&show_empty.stdout).unwrap();
    assert!(parsed["snapshot"].is_null());
    let reset_again = Command::new(bin)
        .args(["-c", &cfg_arg, "snapshot", "reset"])
        .output()
        .unwrap();
    assert!(reset_again.status.success());
    assert!(String::from_utf8_lossy(&reset_again.stdout).contains("no snapshot"));
}

fn spawn_ok_health_server() -> (
    u16,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_thread = stop.clone();
    let handle = std::thread::spawn(move || {
        use std::sync::atomic::Ordering;
        while !stop_thread.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut buf = [0u8; 512];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
                    );
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    (port, stop, handle)
}

#[test]
fn cli_wait_flags_and_doctor_strict() {
    let env = TestEnv::new("waitflags");
    let dir = env.dir.to_string_lossy();
    let (port, stop_server, handle) = spawn_ok_health_server();
    let body = serde_json::json!({
        "session": "swaitflags",
        "socket": env.socket,
        "services": [{
            "name": "api",
            "cwd": dir,
            "cmd": "sleep 30",
            "autostart": true,
            "port": port,
            "health_path": "/ready",
            "health_expect": "OK",
            "ready_timeout_secs": 5
        }]
    });
    let cfg_path = env.write_cfg(&body.to_string());
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");

    let up = Command::new(bin)
        .args(["-c", &cfg_arg, "up", "--wait", "--timeout", "5"])
        .output()
        .unwrap();
    assert!(
        up.status.success(),
        "up --wait failed: {}",
        String::from_utf8_lossy(&up.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&up.stdout), "api: started\n");

    let restart = Command::new(bin)
        .args(["-c", &cfg_arg, "restart", "api", "--wait", "--timeout", "5"])
        .output()
        .unwrap();
    assert!(
        restart.status.success(),
        "restart --wait failed: {}",
        String::from_utf8_lossy(&restart.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&restart.stdout),
        "api: restart sent\n"
    );

    let stop = Command::new(bin)
        .args(["-c", &cfg_arg, "stop", "api"])
        .output()
        .unwrap();
    assert!(stop.status.success());
    let idle = || -> bool {
        let out = Command::new(bin)
            .args(["-c", &cfg_arg, "status", "--json"])
            .output()
            .unwrap();
        if !out.status.success() {
            return false;
        }
        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        parsed["services"][0]["state"] == "idle"
    };
    assert!(wait_until(idle, Duration::from_secs(5)));

    let start = Command::new(bin)
        .args(["-c", &cfg_arg, "start", "api", "--wait", "--timeout", "5"])
        .output()
        .unwrap();
    assert!(
        start.status.success(),
        "start --wait failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&start.stdout), "api: start sent\n");

    let doctor = Command::new(bin)
        .args(["-c", &cfg_arg, "doctor", "--json"])
        .output()
        .unwrap();
    assert!(
        doctor.status.success(),
        "{}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert_eq!(parsed["ok"], true);
    assert!(String::from_utf8_lossy(&doctor.stdout).contains("log_dir"));
    let strict = Command::new(bin)
        .args(["-c", &cfg_arg, "doctor", "--json", "--strict"])
        .output()
        .unwrap();
    assert!(!strict.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&strict.stdout).unwrap();
    assert_eq!(parsed["ok"], false);
    assert!(String::from_utf8_lossy(&strict.stderr).contains("doctor --strict found"));

    stop_server.store(true, std::sync::atomic::Ordering::Relaxed);
    handle.join().unwrap();
}

#[test]
fn cli_logs_follow_grep_filters_live_lines() {
    let env = TestEnv::new("followgrep");
    let log_dir = env.dir.join("logs");
    let body = serde_json::json!({
        "session": "sfollowgrep",
        "log_dir": log_dir.to_string_lossy(),
        "services": [{"name": "api", "cmd": "sleep 30"}]
    });
    let cfg_path = env.write_cfg(&body.to_string());
    let path = backend::service_log_path(&log_dir, "sfollowgrep", "api");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "boot ok\n").unwrap();
    let out_path = env.dir.join("follow.out");
    let out_file = fs::File::create(&out_path).unwrap();
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");
    let mut child = Command::new(bin)
        .args([
            "-c", &cfg_arg, "logs", "api", "--lines", "0", "--follow", "--grep", "needle",
        ])
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(250));
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"ignored line\npartial needle").unwrap();
    }
    std::thread::sleep(Duration::from_millis(250));
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b" kept\nother line\nneedle complete\n")
            .unwrap();
    }
    let ok = wait_until(
        || {
            let content = fs::read_to_string(&out_path).unwrap_or_default();
            content.contains("partial needle kept\n") && content.contains("needle complete\n")
        },
        Duration::from_secs(3),
    );
    let _ = child.kill();
    let _ = child.wait();
    let content = fs::read_to_string(&out_path).unwrap();
    assert!(ok, "follow output did not update: {content:?}");
    assert!(!content.contains("ignored"), "{content:?}");
    assert!(!content.contains("other line"), "{content:?}");
}

#[test]
fn cli_descriptions_env_all_and_config_filters() {
    let env = TestEnv::new("descenv");
    let dir = env.dir.to_string_lossy();
    let body = serde_json::json!({
        "session": "sdescenv",
        "socket": env.socket,
        "services": [
            {
                "name": "api",
                "cwd": dir,
                "cmd": "sleep 30",
                "description": "API server",
                "env": {"Z": "last", "A": "1"}
            },
            {
                "name": "worker",
                "cwd": dir,
                "cmd": "sleep 30",
                "env": {"B": "2"}
            }
        ],
        "tasks": [{
            "name": "migrate",
            "cmd": "echo hi",
            "description": "Apply schema",
            "timeout_secs": 30,
            "retries": 1,
            "env": {"MODE": "fast"}
        }]
    });
    let cfg_path = env.write_cfg(&body.to_string());
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");
    let run = |args: &[&str]| {
        Command::new(bin)
            .arg("-c")
            .arg(&cfg_arg)
            .args(args)
            .output()
            .unwrap()
    };

    let env_all = run(&["env", "--all"]);
    assert!(env_all.status.success());
    assert_eq!(
        String::from_utf8_lossy(&env_all.stdout),
        "api:\nA=1\nZ=last\n\nworker:\nB=2\n"
    );
    let env_all_json = run(&["env", "--all", "--json"]);
    assert!(env_all_json.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&env_all_json.stdout).unwrap();
    assert_eq!(parsed["services"].as_array().unwrap().len(), 2);
    assert_eq!(parsed["services"][0]["service"], "api");
    assert_eq!(parsed["services"][0]["env"]["A"], "1");
    assert_eq!(parsed["services"][1]["env"]["B"], "2");
    let env_all_keys = run(&["env", "--all", "--json", "--keys"]);
    assert!(env_all_keys.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&env_all_keys.stdout).unwrap();
    assert_eq!(parsed["services"][0]["keys"], serde_json::json!(["A", "Z"]));
    let conflict = run(&["env", "api", "--all"]);
    assert!(!conflict.status.success());
    let missing_target = run(&["env"]);
    assert!(!missing_target.status.success());
    assert!(
        String::from_utf8_lossy(&missing_target.stderr).contains("specify a service name or --all")
    );

    let show_service = run(&["config", "show", "--json", "--service", "api"]);
    assert!(show_service.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&show_service.stdout).unwrap();
    assert_eq!(parsed["services"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["services"][0]["name"], "api");
    assert_eq!(parsed["services"][0]["description"], "API server");
    assert!(parsed["tasks"].as_array().unwrap().is_empty());
    let show_worker = run(&["config", "show", "--json", "--service", "worker"]);
    assert!(show_worker.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&show_worker.stdout).unwrap();
    assert!(parsed["services"][0].get("description").is_none());
    let show_task = run(&["config", "show", "--json", "--task", "migrate"]);
    assert!(show_task.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&show_task.stdout).unwrap();
    assert!(parsed["services"].as_array().unwrap().is_empty());
    assert_eq!(parsed["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["tasks"][0]["description"], "Apply schema");
    let show_text = run(&["config", "show"]);
    assert!(show_text.status.success());
    let text = String::from_utf8_lossy(&show_text.stdout);
    assert!(text.contains("description: API server"), "{text}");
    assert!(text.contains("description: Apply schema"), "{text}");
    assert!(!run(&["config", "show", "--service", "nope"])
        .status
        .success());
    assert!(!run(&["config", "show", "--task", "nope"]).status.success());
    assert!(
        !run(&["config", "show", "--service", "api", "--task", "migrate"])
            .status
            .success()
    );

    let status_api = run(&["status", "--json", "api"]);
    assert!(status_api.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&status_api.stdout).unwrap();
    assert_eq!(parsed["services"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["services"][0]["name"], "api");
    assert_eq!(parsed["services"][0]["description"], "API server");
    let status_worker = run(&["status", "worker", "--json"]);
    assert!(status_worker.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&status_worker.stdout).unwrap();
    assert!(parsed["services"][0].get("description").is_none());
    let status_text = run(&["status", "api"]);
    assert!(status_text.status.success());
    assert!(String::from_utf8_lossy(&status_text.stdout).contains("API server"));
    assert!(!run(&["status", "nope"]).status.success());

    let task_list = run(&["task", "list", "--json"]);
    assert!(task_list.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&task_list.stdout).unwrap();
    assert_eq!(parsed["tasks"][0]["description"], "Apply schema");
    let task_text = run(&["task", "list"]);
    assert!(String::from_utf8_lossy(&task_text.stdout).contains("description: Apply schema"));
    let dry = run(&["task", "run", "migrate", "--dry-run", "--json"]);
    assert!(dry.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(parsed["steps"][0]["description"], "Apply schema");
}

#[test]
fn cli_stop_and_down_wait_flags_and_doctor_summary() {
    let env = TestEnv::new("waitstop");
    let dir = env.dir.to_string_lossy();
    let body = serde_json::json!({
        "session": "swaitstop",
        "socket": env.socket,
        "services": [{
            "name": "api",
            "cwd": dir,
            "cmd": "sleep 30",
            "description": "API",
            "autostart": true
        }]
    });
    let cfg_path = env.write_cfg(&body.to_string());
    let cfg_arg = cfg_path.to_string_lossy().into_owned();
    let bin = env!("CARGO_BIN_EXE_tux");
    let run = |args: &[&str]| {
        Command::new(bin)
            .arg("-c")
            .arg(&cfg_arg)
            .args(args)
            .output()
            .unwrap()
    };

    let bad_down = run(&["down", "--wait", "--timeout", "0"]);
    assert!(!bad_down.status.success());
    assert!(String::from_utf8_lossy(&bad_down.stderr).contains("at least 1 second"));
    let no_wait = run(&["stop", "api", "--timeout", "5"]);
    assert!(!no_wait.status.success());

    let up = run(&["up"]);
    assert!(
        up.status.success(),
        "{}",
        String::from_utf8_lossy(&up.stderr)
    );
    let status_json = || -> String {
        let out = run(&["status", "--json"]);
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert!(
        wait_until(
            || status_json().contains("\"state\":\"running\""),
            Duration::from_secs(5)
        ),
        "service never started: {}",
        status_json()
    );

    let stop = run(&["stop", "api", "--wait", "--timeout", "5"]);
    assert!(
        stop.status.success(),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_str(&status_json()).unwrap();
    assert_ne!(parsed["services"][0]["state"], "running");

    let bad_stop = run(&["stop", "api", "--wait", "--timeout", "0"]);
    assert!(!bad_stop.status.success());
    assert!(String::from_utf8_lossy(&bad_stop.stderr).contains("at least 1 second"));

    let start = run(&["start", "api"]);
    assert!(start.status.success());
    assert!(
        wait_until(
            || status_json().contains("\"state\":\"running\""),
            Duration::from_secs(5)
        ),
        "service never restarted: {}",
        status_json()
    );
    let down = run(&["down", "--wait", "--timeout", "5"]);
    assert!(
        down.status.success(),
        "{}",
        String::from_utf8_lossy(&down.stderr)
    );
    assert!(!env.tmux().has_session("swaitstop").unwrap());

    let doctor = run(&["doctor", "--json"]);
    assert!(
        doctor.status.success(),
        "{}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let checks = parsed["checks"].as_array().unwrap();
    let summary = &parsed["summary"];
    let ok = summary["ok"].as_u64().unwrap();
    let warn = summary["warn"].as_u64().unwrap();
    let error = summary["error"].as_u64().unwrap();
    assert_eq!(ok + warn + error, checks.len() as u64);
    assert_eq!(
        ok,
        checks.iter().filter(|c| c["status"] == "ok").count() as u64
    );
    assert_eq!(
        warn,
        checks.iter().filter(|c| c["status"] == "warn").count() as u64
    );
}
