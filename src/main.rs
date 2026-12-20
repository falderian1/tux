use anyhow::{Context, Result};
use clap::error::ErrorKind;
use clap::{Parser, Subcommand};
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::Terminal;
use std::io::{self, Stdout};
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};
use tux::app::App;
use tux::config::{self, Config};
use tux::poller::{self, PollCmd, PollMsg};
use tux::tmux::{self, Tmux};
use tux::ui;

type Term = Terminal<CrosstermBackend<Stdout>>;

#[derive(Parser, Debug)]
#[command(name = "tux", version, about = "tmux service manager TUI")]
struct Cli {
    /// Path to tux.yaml (default: search cwd and parents)
    #[arg(short = 'c', long = "config", global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Bootstrap or reconcile and autostart, print summary, exit
    Up,
    /// Kill the session
    Down,
}

fn main() {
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
    let cfg_path = match cli.config {
        Some(p) => p,
        None => {
            let cwd = std::env::current_dir().context("cannot determine current directory")?;
            config::discover(&cwd)?
        }
    };
    let cfg = config::load(&cfg_path)?;
    let tmux = Tmux::new(cfg.socket.clone());

    match cli.cmd {
        Some(Cmd::Up) => cmd_up(&cfg, &tmux),
        Some(Cmd::Down) => cmd_down(&cfg, &tmux),
        None => cmd_tui(&cfg, tmux),
    }
}

fn cmd_up(cfg: &Config, tmux: &Tmux) -> Result<()> {
    if let Some(w) = tmux.version_warning()? {
        eprintln!("{w}");
    }
    let rec = tmux::reconcile(tmux, cfg)?;
    for w in &rec.warnings {
        eprintln!("warning: {w}");
    }
    let mut started = vec![false; cfg.services.len()];
    let mut failed = vec![false; cfg.services.len()];
    for (i, svc) in cfg.services.iter().enumerate() {
        if rec.created[i] && svc.autostart {
            if let Some((_, pane)) = &rec.ids[i] {
                let cwd = svc.cwd.to_string_lossy();
                match tmux::start_service(tmux, &cwd, &svc.cmd, pane) {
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

fn cmd_down(cfg: &Config, tmux: &Tmux) -> Result<()> {
    tmux.kill_session(&cfg.session)
}

fn setup_terminal() -> Result<Term> {
    enable_raw_mode()?;
    let result = (|| -> Result<Term> {
        let mut out = io::stdout();
        execute!(out, EnterAlternateScreen, EnableMouseCapture)?;
        let backend = CrosstermBackend::new(out);
        Terminal::new(backend).context("failed to create terminal")
    })();
    match result {
        Ok(term) => Ok(term),
        Err(e) => {
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), LeaveAlternateScreen, DisableMouseCapture);
            Err(e)
        }
    }
}

fn teardown_terminal(terminal: &mut Term) -> Result<()> {
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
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
        let _ = execute!(io::stdout(), LeaveAlternateScreen, DisableMouseCapture);
        prev(info);
    }));
}

fn cmd_tui(cfg: &Config, tmux: Tmux) -> Result<()> {
    let mut initial_msgs: Vec<String> = Vec::new();
    if let Some(w) = tmux.version_warning()? {
        initial_msgs.push(w);
    }
    let rec = tmux::reconcile(&tmux, cfg)?;
    initial_msgs.extend(rec.warnings.iter().cloned());
    for (i, svc) in cfg.services.iter().enumerate() {
        if rec.created[i] && svc.autostart {
            if let Some((_, pane)) = &rec.ids[i] {
                let cwd = svc.cwd.to_string_lossy();
                if let Err(e) = tmux::start_service(&tmux, &cwd, &svc.cmd, pane) {
                    initial_msgs.push(format!("autostart {} failed: {e}", svc.name));
                }
            }
        }
    }
    let initial_msg = if initial_msgs.is_empty() {
        None
    } else {
        Some(initial_msgs.join("; "))
    };

    let (tx_cmd, rx_cmd) = mpsc::channel::<PollCmd>();
    let (tx_msg, rx_msg) = mpsc::channel::<PollMsg>();
    let poller_handle = poller::spawn(
        tmux.clone(),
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
        tmux.clone(),
        rec.ids,
        tx_cmd,
        rx_msg,
        initial_msg,
    );
    let _ = teardown_terminal(&mut terminal);
    poller_handle.join().ok();
    res
}

#[allow(clippy::too_many_arguments)]
fn run_tui_loop(
    terminal: &mut Term,
    cfg: &Config,
    tmux: Tmux,
    ids: Vec<Option<(String, String)>>,
    tx_cmd: Sender<PollCmd>,
    rx_msg: mpsc::Receiver<PollMsg>,
    initial_msg: Option<String>,
) -> Result<()> {
    let mut app = App::new(cfg, ids, tmux.clone(), tx_cmd.clone(), initial_msg);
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
        if app.attach_request.is_some() {
            do_attach(terminal, &mut app, &tmux, &tx_cmd)?;
        }
        if app.dirty {
            terminal.draw(|f| ui::render(f, &app))?;
            app.dirty = false;
        }
        if app.quit {
            let _ = tx_cmd.send(PollCmd::Shutdown);
            break;
        }
    }
    let _ = tx_cmd.send(PollCmd::Shutdown);
    Ok(())
}

fn handle_terminal_event(app: &mut App, ev: Event, now: Instant) {
    match ev {
        Event::Key(key) if key.kind == KeyEventKind::Press => app.handle_key(key, now),
        Event::Mouse(m) => app.handle_mouse(m, now),
        Event::Resize(w, h) => app.set_terminal_size(w, h),
        _ => {}
    }
}

fn do_attach(
    terminal: &mut Term,
    app: &mut App,
    tmux: &Tmux,
    tx_cmd: &Sender<PollCmd>,
) -> Result<()> {
    let idx = match app.attach_request.take() {
        Some(i) => i,
        None => return Ok(()),
    };
    let Some((window_id, _)) = app.services[idx].ids.clone() else {
        return Ok(());
    };
    let (tx_pause, rx_pause) = mpsc::channel();
    let _ = tx_cmd.send(PollCmd::Pause(tx_pause));
    // Wait until the poller has processed all earlier resize/select commands
    // and is actually paused, otherwise a late resize can shrink the attached view.
    let _ = rx_pause.recv_timeout(Duration::from_secs(1));
    app.refresh_window_keys();
    if let Err(e) = tmux.select_window(&window_id) {
        app.set_msg(format!("{e}"));
        let _ = tx_cmd.send(PollCmd::Resume);
        return Ok(());
    }
    for svc in &app.services {
        if let Some((window_id, _)) = &svc.ids {
            let _ = tmux.resize_window_auto(window_id);
        }
    }
    teardown_terminal(terminal)?;
    let attach_res = tmux.attach(&app.session);
    if let Err(e) = &attach_res {
        eprintln!("{e}");
        eprintln!("Press Enter to return to tux...");
        let mut s = String::new();
        let _ = io::stdin().read_line(&mut s);
    }
    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture)?;
    *terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    terminal.clear()?;
    while event::poll(Duration::from_millis(0))? {
        let _ = event::read()?;
    }
    let size = terminal.size()?;
    app.set_terminal_size(size.width, size.height);
    app.dirty = true;
    if let Some((win, pane)) = app.services[app.selected].ids.clone() {
        let _ = tx_cmd.send(PollCmd::Select {
            window_id: win,
            pane_id: pane,
        });
    }
    let _ = tx_cmd.send(PollCmd::Resume);
    app.dirty = true;
    Ok(())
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

    fn test_app() -> App {
        let svc = |name: &str| ServiceCfg {
            name: name.into(),
            cwd: PathBuf::from("/tmp"),
            cmd: "npm run dev".into(),
            autostart: false,
            stop_timeout_secs: 15,
            env: Vec::new(),
        };
        let cfg = Config {
            path: PathBuf::new(),
            session: "s".into(),
            socket: Some("tux-main-test-no-server".into()),
            detach_key: "C-q".into(),
            stop_timeout_secs: 15,
            preview_lines: 500,
            services: vec![svc("alpha"), svc("beta")],
        };
        let (tx, _rx) = mpsc::channel();
        App::new(
            &cfg,
            vec![None, None],
            Tmux::new(cfg.socket.clone()),
            tx,
            None,
        )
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
