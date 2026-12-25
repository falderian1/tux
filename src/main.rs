use anyhow::{Context, Result};
use clap::error::ErrorKind;
use clap::{Parser, Subcommand};
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEventKind, KeyModifiers,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::Terminal;
use std::io::{self, Stdout, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};
use tux::app::App;
use tux::backend::{self, Backend};
use tux::config::{self, Config, Keymap};
use tux::external_editor::{self, EditFailure, EditRequest, ValidationContext};
use tux::poller::{self, PollCmd, PollMsg};
use tux::state::{self, ServiceState};
use tux::ui;
use tux::workspaces::{self, WorkspaceEntry};

type Term = Terminal<CrosstermBackend<Stdout>>;

#[derive(Parser, Debug)]
#[command(name = "tux", version, about = "service manager TUI")]
struct Cli {
    /// Path to tux.json (default: search cwd and parents)
    #[arg(short = 'c', long = "config", global = true)]
    config: Option<PathBuf>,
    /// Pick a registered workspace instead of using the local config
    #[arg(long = "workspaces")]
    workspaces: bool,
    /// Limit services to a named profile from the config
    #[arg(long, global = true)]
    profile: Option<String>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Bootstrap or reconcile and autostart, print summary, exit
    Up,
    /// Kill the session
    Down {
        /// Stop every tux supervisor/session and clear the workspace registry
        #[arg(long)]
        all: bool,
    },
    /// Print service status
    Status {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Follow a service log
    Attach { name: String },
    /// Send the start command to a service
    Start { name: String },
    /// Send Ctrl+C to a service
    Stop { name: String },
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("__supervise") {
        let socket = std::env::args().nth(2).filter(|s| !s.is_empty());
        if let Err(e) = tux::backend::run_supervisor(socket) {
            eprintln!("{e:#}");
            std::process::exit(1);
        }
        return;
    }
    if let Err(e) = run() {
        eprintln!("{e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            let code = match e.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => 0,
                _ => 1,
            };
            std::process::exit(code);
        }
    };
    if matches!(cli.cmd, Some(Cmd::Down { all: true })) {
        return cmd_down_all();
    }
    let cfg_path = match cli.config {
        Some(p) => p,
        None if cli.workspaces => {
            let entries = workspaces::registered_entries();
            if cli.cmd.is_some() {
                if entries.len() == 1 {
                    entries[0].path.clone()
                } else if entries.is_empty() {
                    anyhow::bail!(
                        "no workspaces registered yet; run tux in a project directory or with -c PATH once"
                    );
                } else {
                    anyhow::bail!("multiple workspaces registered; pass -c PATH for this command");
                }
            } else {
                match pick_workspace(&entries)? {
                    Some(path) => path,
                    None => return Ok(()),
                }
            }
        }
        None => {
            let cwd = std::env::current_dir().context("cannot determine current directory")?;
            match config::discover(&cwd) {
                Ok(path) => path,
                Err(err) => {
                    let entries = workspaces::registered_entries();
                    if cli.cmd.is_some() {
                        if entries.len() == 1 {
                            entries[0].path.clone()
                        } else if entries.is_empty() {
                            return Err(err.context(
                                "run tux in a project directory or with -c PATH once to register it",
                            ));
                        } else {
                            anyhow::bail!(
                                "multiple workspaces registered; pass -c PATH for this command"
                            );
                        }
                    } else {
                        match pick_workspace(&entries)? {
                            Some(path) => path,
                            None => return Ok(()),
                        }
                    }
                }
            }
        }
    };
    let mut cfg = config::load(&cfg_path)?;
    if let Some(profile) = cli.profile.as_deref() {
        cfg.apply_profile(profile)?;
    }
    workspaces::register(&cfg_path);
    let backend = Backend::new(cfg.socket.clone());

    match cli.cmd {
        Some(Cmd::Up) => cmd_up(&cfg, &backend),
        Some(Cmd::Down { all: _ }) => cmd_down(&cfg, &backend),
        Some(Cmd::Status { json }) => cmd_status(&cfg, &backend, json),
        Some(Cmd::Attach { name }) => cmd_attach(&cfg, &backend, &name),
        Some(Cmd::Start { name }) => cmd_start(&cfg, &backend, &name),
        Some(Cmd::Stop { name }) => cmd_stop(&cfg, &backend, &name),
        None => run_workspace_tui(cfg, backend),
    }
}

fn run_workspace_tui(mut cfg: Config, mut backend: Backend) -> Result<()> {
    loop {
        let Some(next_path) = cmd_tui(&cfg, backend)? else {
            return Ok(());
        };
        let mut next_cfg = config::load(&next_path)?;
        if let Some(profile) = cfg.active_profile.as_deref() {
            next_cfg.apply_profile(profile)?;
        }
        workspaces::register(&next_path);
        backend = Backend::new(next_cfg.socket.clone());
        cfg = next_cfg;
    }
}

fn cmd_up(cfg: &Config, backend: &Backend) -> Result<()> {
    if let Some(w) = backend.version_warning()? {
        eprintln!("{w}");
    }
    let rec = backend::reconcile(backend, cfg)?;
    for w in &rec.warnings {
        eprintln!("warning: {w}");
    }
    let panes = backend.poll_panes(&cfg.session)?;
    let mut started = vec![false; cfg.services.len()];
    let mut failed = vec![false; cfg.services.len()];
    for (i, svc) in cfg.services.iter().enumerate() {
        if !svc.autostart {
            continue;
        }
        let running = rec.ids[i]
            .as_ref()
            .and_then(|(w, p)| panes.iter().find(|o| &o.window_id == w && &o.pane_id == p))
            .map(|o| matches!(state::classify(Some(o)), ServiceState::Running(_)))
            .unwrap_or(false);
        if !rec.created[i] && running {
            continue;
        }
        if let Some((_, pane)) = &rec.ids[i] {
            let cwd = svc.cwd.to_string_lossy();
            match backend::start_tracked_service(
                backend,
                &cfg.session,
                &svc.name,
                &cwd,
                &svc.cmd,
                pane,
            ) {
                Ok(()) => started[i] = true,
                Err(e) => {
                    failed[i] = true;
                    eprintln!("warning: {}: start failed: {e}", svc.name);
                }
            }
        } else {
            failed[i] = true;
        }
    }
    for (i, svc) in cfg.services.iter().enumerate() {
        let status = if failed[i] {
            "failed"
        } else if started[i] {
            "started"
        } else if rec.created[i] {
            "created"
        } else {
            "existing"
        };
        println!("{}: {}", svc.name, status);
    }
    if failed.iter().any(|f| *f) {
        anyhow::bail!("one or more services failed to start");
    }
    Ok(())
}

fn cmd_down(cfg: &Config, backend: &Backend) -> Result<()> {
    backend.kill_session(&cfg.session)
}

fn cmd_down_all() -> Result<()> {
    let supervisors = Backend::shutdown_all_supervisors();
    workspaces::clear().context("cannot clear workspace registry")?;
    if supervisors == 0 {
        println!("no running tux supervisors; workspace registry cleared");
    } else {
        println!(
            "stopped {supervisors} tux supervisor{}; workspace registry cleared",
            if supervisors == 1 { "" } else { "s" }
        );
    }
    Ok(())
}

fn find_service<'a>(cfg: &'a Config, name: &str) -> Result<&'a tux::config::ServiceCfg> {
    cfg.services
        .iter()
        .find(|s| s.name == name)
        .ok_or_else(|| anyhow::anyhow!("unknown service {name:?}"))
}

fn status_parts(state: &ServiceState) -> (&'static str, Option<String>, Option<i32>) {
    match state {
        ServiceState::Running(cmd) => ("running", Some(cmd.clone()), None),
        ServiceState::Idle => ("idle", None, None),
        ServiceState::Crashed(code) => ("crashed", None, Some(*code)),
        ServiceState::Missing => ("missing", None, None),
        ServiceState::Unknown => ("unknown", None, None),
    }
}

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn cmd_status(cfg: &Config, backend: &Backend, json: bool) -> Result<()> {
    let panes = if backend.has_session(&cfg.session)? {
        Some(backend.poll_panes(&cfg.session)?)
    } else {
        None
    };
    let mut rows = Vec::with_capacity(cfg.services.len());
    for svc in &cfg.services {
        let obs = panes
            .as_ref()
            .and_then(|ps| ps.iter().find(|p| !p.dead && p.window_name == svc.name));
        let mut state = match (&panes, obs) {
            (None, _) => ServiceState::Missing,
            (Some(_), Some(o)) => state::classify(Some(o)),
            (Some(_), None) => ServiceState::Missing,
        };
        if matches!(state, ServiceState::Idle) {
            let path = backend::exit_status_path(backend, &cfg.session, &svc.name);
            if let Some(code) = backend::read_exit_status(&path) {
                state = state::state_from_exit(code);
            }
        }
        rows.push((svc, state, obs));
    }
    if json {
        let mut out = String::from("{");
        out.push_str(&format!("\"session\":{},", json_str(&cfg.session)));
        out.push_str("\"services\":[");
        for (i, (svc, state, obs)) in rows.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let (label, process, exit_code) = status_parts(state);
            out.push('{');
            out.push_str(&format!("\"name\":{},", json_str(&svc.name)));
            out.push_str(&format!("\"state\":{}", json_str(label)));
            if let Some(process) = process {
                out.push_str(&format!(",\"process\":{}", json_str(&process)));
            }
            if let Some(code) = exit_code {
                out.push_str(&format!(",\"exit_code\":{code}"));
            }
            if let Some(o) = obs {
                out.push_str(&format!(",\"pane\":{}", json_str(&o.pane_id)));
            }
            if let Some(log_dir) = &cfg.log_dir {
                let path = backend::service_log_path(log_dir, &cfg.session, &svc.name);
                out.push_str(&format!(",\"log\":{}", json_str(&path.to_string_lossy())));
            }
            out.push('}');
        }
        out.push_str("]}");
        println!("{out}");
    } else {
        for (svc, state, _) in rows {
            let (label, process, exit_code) = status_parts(&state);
            match (process, exit_code) {
                (Some(process), _) => println!("{:<20} {} [{}]", svc.name, label, process),
                (None, Some(code)) => println!("{:<20} {} [exit {}]", svc.name, label, code),
                _ => println!("{:<20} {}", svc.name, label),
            }
        }
    }
    Ok(())
}

fn cmd_attach(cfg: &Config, backend: &Backend, name: &str) -> Result<()> {
    find_service(cfg, name)?;
    let rec = backend::reconcile(backend, cfg)?;
    for w in &rec.warnings {
        eprintln!("warning: {w}");
    }
    let idx = cfg
        .services
        .iter()
        .position(|s| s.name == name)
        .expect("service name validated");
    let (window_id, _) = rec.ids[idx]
        .clone()
        .ok_or_else(|| anyhow::anyhow!("service {name:?} has no window"))?;
    backend.select_window(&window_id)?;
    backend.resize_window_auto(&window_id)?;
    backend.attach(&cfg.session)
}

fn cmd_start(cfg: &Config, backend: &Backend, name: &str) -> Result<()> {
    let svc = find_service(cfg, name)?;
    let rec = backend::reconcile(backend, cfg)?;
    let idx = cfg
        .services
        .iter()
        .position(|s| s.name == name)
        .expect("service name validated");
    let (_, pane) = rec.ids[idx]
        .clone()
        .ok_or_else(|| anyhow::anyhow!("service {name:?} has no window"))?;
    let cwd = svc.cwd.to_string_lossy();
    backend::start_tracked_service(backend, &cfg.session, &svc.name, &cwd, &svc.cmd, &pane)?;
    println!("{}: start sent", svc.name);
    Ok(())
}

fn cmd_stop(cfg: &Config, backend: &Backend, name: &str) -> Result<()> {
    let svc = find_service(cfg, name)?;
    let rec = backend::reconcile(backend, cfg)?;
    for w in &rec.warnings {
        eprintln!("warning: {w}");
    }
    let idx = cfg
        .services
        .iter()
        .position(|s| s.name == name)
        .expect("service name validated");
    let (window_id, pane_id) = rec.ids[idx]
        .clone()
        .ok_or_else(|| anyhow::anyhow!("service {name:?} has no window"))?;
    let panes = backend.poll_panes(&cfg.session)?;
    let obs = panes
        .iter()
        .find(|p| p.window_id == window_id && p.pane_id == pane_id)
        .or_else(|| panes.iter().find(|p| !p.dead && p.window_name == svc.name));
    let observed = state::classify(obs);
    let observed = if matches!(observed, ServiceState::Idle | ServiceState::Missing) {
        let fallback = observed;
        let path = backend::exit_status_path(backend, &cfg.session, &svc.name);
        backend::read_exit_status(&path)
            .map(state::state_from_exit)
            .unwrap_or(fallback)
    } else {
        observed
    };
    match observed {
        ServiceState::Running(_) => {
            backend.send_key(&pane_id, "C-c")?;
            println!("{}: stop sent", svc.name);
        }
        ServiceState::Crashed(code) => println!("{}: already stopped (exit {code})", svc.name),
        ServiceState::Missing => {
            anyhow::bail!("service {name:?} has no live pane after reconcile")
        }
        ServiceState::Idle | ServiceState::Unknown => {
            println!("{}: already idle", svc.name);
        }
    }
    Ok(())
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn local_keymap() -> Keymap {
    let Ok(cwd) = std::env::current_dir() else {
        return Keymap::default();
    };
    let Ok(path) = config::discover(&cwd) else {
        return Keymap::default();
    };
    config::load(&path)
        .map(|cfg| cfg.keymap)
        .unwrap_or_default()
}

fn keymap_for_entry(entry: Option<&WorkspaceEntry>) -> Keymap {
    entry
        .and_then(|e| config::load(&e.path).ok())
        .map(|cfg| cfg.keymap)
        .unwrap_or_else(local_keymap)
}

fn pick_workspace(entries: &[WorkspaceEntry]) -> Result<Option<PathBuf>> {
    install_panic_hook();
    let mut terminal = setup_terminal()?;
    let mut selected = 0usize;
    let mut keymap = keymap_for_entry(entries.first());
    let mut dirty = true;
    let res = (|| -> Result<Option<PathBuf>> {
        loop {
            if dirty {
                terminal.draw(|f| ui::render_workspace_picker(f, entries, selected))?;
                dirty = false;
            }
            if !event::poll(Duration::from_millis(50))? {
                continue;
            }
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                    let alt = key.modifiers.contains(KeyModifiers::ALT);
                    let last = entries.len().saturating_sub(1);
                    let prev_selected = selected;
                    match key.code {
                        KeyCode::Esc => return Ok(None),
                        KeyCode::Char('c') if ctrl && !alt => return Ok(None),
                        KeyCode::Char(c)
                            if !ctrl && !alt && (c == keymap.quit() || c == keymap.workspace()) =>
                        {
                            return Ok(None);
                        }
                        KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt => {
                            selected = selected.saturating_sub(1);
                            dirty = true;
                        }
                        KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt => {
                            selected = (selected + 1).min(last);
                            dirty = true;
                        }
                        KeyCode::PageUp if !ctrl && !alt => {
                            selected = selected.saturating_sub(10);
                            dirty = true;
                        }
                        KeyCode::PageDown if !ctrl && !alt => {
                            selected = (selected + 10).min(last);
                            dirty = true;
                        }
                        KeyCode::Home if !ctrl && !alt => {
                            selected = 0;
                            dirty = true;
                        }
                        KeyCode::End if !ctrl && !alt => {
                            selected = last;
                            dirty = true;
                        }
                        KeyCode::Enter if !ctrl && !alt => {
                            if let Some(entry) = entries.get(selected) {
                                return Ok(Some(entry.path.clone()));
                            }
                        }
                        _ => {}
                    }
                    if selected != prev_selected {
                        keymap = keymap_for_entry(entries.get(selected));
                    }
                }
                Event::Resize(_, _) => dirty = true,
                _ => {}
            }
        }
    })();
    let _ = teardown_terminal(&mut terminal);
    res
}

fn reap_child(mut child: Child) {
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

fn open_url(url: &str) -> Result<()> {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let child = Command::new(program)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("cannot start {program}"))?;
    reap_child(child);
    Ok(())
}

fn spawn_task(task: &config::TaskCfg) -> Result<()> {
    let child = Command::new("sh")
        .arg("-c")
        .arg(&task.cmd)
        .current_dir(&task.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("cannot start task {} in {}", task.name, task.cwd.display()))?;
    reap_child(child);
    Ok(())
}

fn send_notification(title: &str, body: &str) -> Result<()> {
    let child = Command::new("notify-send")
        .args(["-a", "tux", title, body])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match child {
        Ok(child) => {
            reap_child(child);
            Ok(())
        }
        Err(_) => write_osc_notification(title, body),
    }
}

fn sanitize_osc_text(text: &str) -> String {
    text.chars()
        .filter(|c| *c != '\x1b' && *c != '\x07' && !c.is_control())
        .collect()
}

/// OSC 9 (iTerm2/WezTerm/VS Code) or OSC 777 (urxvt/kitty-compatible)
/// notification fallback for terminals without a desktop notifier.
fn osc_notification_sequence(title: &str, body: &str) -> String {
    let program = std::env::var("TERM_PROGRAM").unwrap_or_default();
    let term = std::env::var("TERM").unwrap_or_default();
    osc_sequence_for(&program, &term, title, body)
}

fn osc_sequence_for(program: &str, term: &str, title: &str, body: &str) -> String {
    let t = sanitize_osc_text(title);
    let b = sanitize_osc_text(body);
    let is_osc9 = matches!(program, "iTerm.app" | "WezTerm" | "vscode")
        || term.contains("wezterm")
        || term.contains("iterm");
    if is_osc9 {
        format!("\x1b]9;{t}: {b}\x07")
    } else {
        format!("\x1b]777;notify;{t};{b}\x07")
    }
}

fn write_osc_notification(title: &str, body: &str) -> Result<()> {
    let seq = osc_notification_sequence(title, body);
    let mut out = io::stdout().lock();
    out.write_all(seq.as_bytes())?;
    out.flush()?;
    Ok(())
}

fn write_osc52(text: &str) -> Result<()> {
    let seq = format!("\x1b]52;c;{}\x07", base64_encode(text.as_bytes()));
    let mut out = io::stdout().lock();
    out.write_all(seq.as_bytes())?;
    out.flush()?;
    Ok(())
}

fn setup_terminal() -> Result<Term> {
    enable_raw_mode()?;
    let result = (|| -> Result<Term> {
        let mut out = io::stdout();
        execute!(
            out,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        )?;
        let backend = CrosstermBackend::new(out);
        Terminal::new(backend).context("failed to create terminal")
    })();
    match result {
        Ok(term) => Ok(term),
        Err(e) => {
            let _ = disable_raw_mode();
            let _ = execute!(
                io::stdout(),
                DisableBracketedPaste,
                LeaveAlternateScreen,
                DisableMouseCapture
            );
            Err(e)
        }
    }
}

fn teardown_terminal(terminal: &mut Term) -> Result<()> {
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        DisableBracketedPaste,
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;
    Ok(())
}

fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            LeaveAlternateScreen,
            DisableMouseCapture
        );
        prev(info);
    }));
}

fn cmd_tui(cfg: &Config, backend: Backend) -> Result<Option<PathBuf>> {
    let mut initial_msgs: Vec<String> = Vec::new();
    if let Some(w) = backend.version_warning()? {
        initial_msgs.push(w);
    }
    let rec = backend::reconcile(&backend, cfg)?;
    initial_msgs.extend(rec.warnings.iter().cloned());
    for (i, svc) in cfg.services.iter().enumerate() {
        if rec.created[i] && svc.autostart {
            if let Some((_, pane)) = &rec.ids[i] {
                let cwd = svc.cwd.to_string_lossy();
                if let Err(e) = backend::start_tracked_service(
                    &backend,
                    &cfg.session,
                    &svc.name,
                    &cwd,
                    &svc.cmd,
                    pane,
                ) {
                    initial_msgs.push(format!("autostart {} failed: {e}", svc.name));
                }
            }
        }
    }
    let (tx_cmd, rx_cmd) = mpsc::channel::<PollCmd>();
    let (tx_msg, rx_msg) = mpsc::channel::<PollMsg>();
    let poller_handle = poller::spawn(
        backend.clone(),
        cfg.session.clone(),
        cfg.preview_lines,
        rx_cmd,
        tx_msg,
    );

    install_panic_hook();
    let mut terminal = setup_terminal()?;
    let res = run_tui_loop(
        &mut terminal,
        cfg,
        backend.clone(),
        rec.ids,
        tx_cmd,
        rx_msg,
        initial_msgs,
    );
    let _ = teardown_terminal(&mut terminal);
    poller_handle.join().ok();
    res
}

#[allow(clippy::too_many_arguments)]
fn run_tui_loop(
    terminal: &mut Term,
    cfg: &Config,
    backend: Backend,
    ids: Vec<Option<(String, String)>>,
    tx_cmd: Sender<PollCmd>,
    rx_msg: mpsc::Receiver<PollMsg>,
    initial_msgs: Vec<String>,
) -> Result<Option<PathBuf>> {
    let first_msg = initial_msgs.first().cloned();
    let mut app = App::new(cfg, ids, backend, tx_cmd.clone(), first_msg);
    for msg in initial_msgs.into_iter().skip(1) {
        app.queue_msg(msg);
    }
    let size = terminal.size()?;
    app.set_terminal_size(size.width, size.height);
    app.request_capture_for_selected();
    app.dirty = true;

    loop {
        if event::poll(Duration::from_millis(50))? {
            handle_terminal_event(&mut app, event::read()?, Instant::now());
        }
        let now = Instant::now();
        while let Ok(msg) = rx_msg.try_recv() {
            app.apply(msg, now);
        }
        app.tick(now);
        if let Some(request) = app.edit_request.take() {
            handle_external_edit(terminal, &mut app, &tx_cmd, request)?;
        }
        if let Some(path) = app.workspace_request.take() {
            let _ = tx_cmd.send(PollCmd::Shutdown);
            return Ok(Some(path));
        }
        if app.dirty {
            terminal.draw(|f| ui::render(f, &app))?;
            app.dirty = false;
        }
        if let Some(text) = app.copy_request.take() {
            write_osc52(&text)?;
        }
        if let Some(url) = app.open_request.take() {
            if let Err(e) = open_url(&url) {
                app.set_msg(format!("open failed: {e}"));
                app.dirty = true;
            }
        }
        if let Some(task) = app.task_request.take() {
            match spawn_task(&task) {
                Ok(()) => app.set_msg(format!("task started: {}", task.name)),
                Err(e) => app.set_msg(format!("task {} failed: {e}", task.name)),
            }
            app.dirty = true;
        }
        if let Some((title, body)) = app.notify_request.take() {
            if let Err(e) = send_notification(&title, &body) {
                app.set_msg(format!("notification failed: {e}"));
                app.dirty = true;
            }
        }
        if app.quit {
            let _ = tx_cmd.send(PollCmd::Shutdown);
            break;
        }
    }
    let _ = tx_cmd.send(PollCmd::Shutdown);
    Ok(None)
}

fn handle_external_edit(
    terminal: &mut Term,
    app: &mut App,
    tx_cmd: &Sender<PollCmd>,
    request: EditRequest,
) -> Result<()> {
    let session = match request {
        EditRequest::Open(target) => match external_editor::prepare(target, &app.config_path) {
            Ok(session) => session,
            Err(e) => {
                app.set_msg(format!("edit failed: {e}"));
                app.dirty = true;
                return Ok(());
            }
        },
        EditRequest::Retry(session) => session,
    };
    let (ack_tx, ack_rx) = mpsc::channel();
    let _ = tx_cmd.send(PollCmd::Pause(ack_tx));
    let _ = ack_rx.recv_timeout(Duration::from_millis(500));
    let teardown = teardown_terminal(terminal);
    let edit_result = match teardown {
        Ok(()) => external_editor::run_editor(&session.temp_path),
        Err(e) => Err(e.context("failed to suspend terminal")),
    };
    let restore = setup_terminal().and_then(|new_term| {
        *terminal = new_term;
        let size = terminal.size()?;
        app.set_terminal_size(size.width, size.height);
        Ok(())
    });
    let _ = tx_cmd.send(PollCmd::Resume);
    if let Err(e) = restore {
        drop(session);
        return Err(e).context("failed to restore terminal after editor");
    }
    app.dirty = true;
    match edit_result {
        Ok(()) => {
            let ctx = ValidationContext {
                active_profile: app.active_profile.clone(),
                session: Some(app.session.clone()),
                socket: app.backend.socket.clone(),
            };
            let outcome = external_editor::finish(session, &ctx);
            app.apply_external_edit(outcome);
        }
        Err(e) => {
            let error = e.to_string();
            app.edit_failure = Some(EditFailure {
                session,
                error: error.clone(),
            });
            app.set_msg(format!("editor failed: {error} · e retry · d discard"));
            app.dirty = true;
        }
    }
    Ok(())
}

fn handle_terminal_event(app: &mut App, ev: Event, now: Instant) {
    match ev {
        Event::Key(key) if key.kind == KeyEventKind::Press => app.handle_key(key, now),
        Event::Mouse(m) => app.handle_mouse(m),
        Event::Resize(w, h) => app.set_terminal_size(w, h),
        Event::Paste(text) => app.handle_paste(text),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use std::path::PathBuf;
    use std::process::Command;
    use tux::app::Focus;
    use tux::config::ServiceCfg;

    #[test]
    fn cli_parses_down_all_flag() {
        let cli = Cli::try_parse_from(["tux", "down", "--all"]).unwrap();
        assert!(matches!(cli.cmd, Some(Cmd::Down { all: true })));
        let cli = Cli::try_parse_from(["tux", "down"]).unwrap();
        assert!(matches!(cli.cmd, Some(Cmd::Down { all: false })));
    }

    fn test_app() -> App {
        let svc = |name: &str| ServiceCfg {
            name: name.into(),
            cwd: PathBuf::from("/tmp"),
            cmd: "npm run dev".into(),
            autostart: false,
            stop_timeout_secs: 15,
            env: Vec::new(),
            shell: None,
            groups: Vec::new(),
            depends_on: Vec::new(),
            port: None,
            url: None,
        };
        let cfg = Config {
            path: PathBuf::new(),
            session: "s".into(),
            socket: Some("tux-main-test-no-server".into()),
            detach_key: "C-q".into(),
            stop_timeout_secs: 15,
            preview_lines: 500,
            log_dir: None,
            theme: Default::default(),
            theme_overrides: Default::default(),
            severity: Vec::new(),
            notify: false,
            profiles: Default::default(),
            keymap: Default::default(),
            active_profile: None,
            services: vec![svc("alpha"), svc("beta")],
            tasks: Vec::new(),
        };
        let (tx, _rx) = mpsc::channel();
        App::new(
            &cfg,
            vec![None, None],
            Backend::new(cfg.socket.clone()),
            tx,
            None,
        )
    }

    #[test]
    fn spawn_task_runs_command_in_configured_cwd() {
        let dir = std::env::temp_dir().join(format!("tux-task-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let task = config::TaskCfg {
            name: "marker".into(),
            cmd: "printf ok > marker.txt".into(),
            cwd: dir.clone(),
        };
        spawn_task(&task).unwrap();
        let marker = dir.join("marker.txt");
        let deadline = Instant::now() + Duration::from_secs(3);
        while !marker.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawn_task_reports_missing_cwd() {
        let dir = std::env::temp_dir().join(format!(
            "tux-task-missing-{}-{}",
            std::process::id(),
            "does-not-exist"
        ));
        let task = config::TaskCfg {
            name: "bad".into(),
            cmd: "true".into(),
            cwd: dir,
        };
        assert!(spawn_task(&task).is_err());
    }

    #[test]
    fn osc_notifications_pick_sequence_and_sanitize() {
        assert_eq!(
            osc_sequence_for("WezTerm", "xterm-256color", "tux", "alpha crashed"),
            "\x1b]9;tux: alpha crashed\x07"
        );
        assert_eq!(
            osc_sequence_for("", "xterm-256color", "tux\x07", "line\nnext\x1b"),
            "\x1b]777;notify;tux;linenext\x07"
        );
    }

    #[test]
    fn base64_encodes_clipboard_payloads() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"hello\nworld"), "aGVsbG8Kd29ybGQ=");
    }

    #[test]
    fn json_string_escapes_control_and_quotes() {
        assert_eq!(json_str("a\"b\\c\n"), "\"a\\\"b\\\\c\\n\"");
    }

    #[test]
    fn terminal_event_dispatch_ignores_release_and_repeat_keys() {
        let mut app = test_app();
        let now = Instant::now();
        for kind in [KeyEventKind::Release, KeyEventKind::Repeat] {
            handle_terminal_event(
                &mut app,
                Event::Key(KeyEvent::new_with_kind(
                    KeyCode::Char('j'),
                    KeyModifiers::NONE,
                    kind,
                )),
                now,
            );
            assert_eq!(app.selected, 0, "{kind:?} must not move selection");
        }
        handle_terminal_event(
            &mut app,
            Event::Key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE)),
            now,
        );
        assert_eq!(app.selected, 1);
    }

    #[test]
    fn terminal_event_dispatch_routes_mouse_resize_and_ignores_other_events() {
        let mut app = test_app();
        app.set_terminal_size(80, 24);
        let now = Instant::now();
        handle_terminal_event(
            &mut app,
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 5,
                row: 3,
                modifiers: KeyModifiers::NONE,
            }),
            now,
        );
        assert_eq!(app.selected, 0);
        assert_eq!(app.focus, Focus::Sidebar);

        handle_terminal_event(&mut app, Event::Resize(40, 10), now);
        assert_eq!(app.term_size, (40, 10));

        let before = app.term_size;
        handle_terminal_event(&mut app, Event::FocusGained, now);
        assert_eq!(app.term_size, before);
        assert_eq!(app.selected, 0);
    }

    #[test]
    #[ignore = "run by panic_hook_restores_terminal_in_child_process"]
    fn panic_hook_restores_terminal_child() {
        if std::env::var("TUX_PANIC_HOOK_CHILD").as_deref() != Ok("1") {
            return;
        }
        install_panic_hook();
        panic!("forced child panic");
    }

    #[test]
    fn panic_hook_restores_terminal_in_child_process() {
        let exe = std::env::current_exe().unwrap();
        let out = Command::new(exe)
            .args([
                "--exact",
                "tests::panic_hook_restores_terminal_child",
                "--ignored",
                "--nocapture",
            ])
            .env("TUX_PANIC_HOOK_CHILD", "1")
            .output()
            .unwrap();
        assert!(!out.status.success(), "child test should panic");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let escaped = stdout.escape_debug().to_string();
        assert!(
            stdout.contains("\x1b[?1049l"),
            "panic hook did not leave alternate screen: {escaped}"
        );
        assert!(
            stdout.contains("\x1b[?100") && stdout.contains('l'),
            "panic hook did not disable mouse capture: {escaped}"
        );
    }
}
