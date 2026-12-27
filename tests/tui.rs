use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::style::{Color, Modifier};
use ratatui::text::{Line, Text};
use ratatui::Terminal;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};
use tux::app::{App, Focus, Mode, Preview};
use tux::backend::{Backend, PaneObs};
use tux::config::{Config, ServiceCfg};
use tux::external_editor::{
    self, EditFailure, EditOutcome, EditRequest, EditSession, EditTarget, ValidationContext,
};
use tux::poller::{PollCmd, PollMsg};
use tux::state::{max_scroll, Op, ServiceState};
use tux::ui;
use tux::workspaces::WorkspaceEntry;

enum Ev {
    Key(KeyCode, KeyModifiers),
    Resize(u16, u16),
    Tick,
    Msg(PollMsg),
    Mouse(MouseEventKind, u16, u16),
    Paste(String),
}

struct Harness {
    app: App,
    rx: Receiver<PollCmd>,
    term: Terminal<TestBackend>,
    cycle: usize,
    now: Instant,
}

impl Harness {
    fn new(app: App, rx: Receiver<PollCmd>, w: u16, h: u16) -> Self {
        let term = Terminal::new(TestBackend::new(w, h)).unwrap();
        let mut me = Self {
            app,
            rx,
            term,
            cycle: 0,
            now: Instant::now(),
        };
        // Production sets the initial size before its first draw.
        me.app.set_terminal_size(w, h);
        while me.rx.try_recv().is_ok() {}
        me.send(Ev::Tick); // cycle 1: first frame
        me
    }

    fn send(&mut self, ev: Ev) -> &mut Self {
        self.cycle += 1;
        match ev {
            Ev::Key(code, mods) => {
                self.app.handle_key(KeyEvent::new(code, mods), self.now);
            }
            Ev::Resize(w, h) => {
                self.term.backend_mut().resize(w, h);
                self.app.set_terminal_size(w, h);
            }
            Ev::Tick => self.app.tick(self.now),
            Ev::Msg(msg) => self.app.apply(msg, self.now),
            Ev::Mouse(kind, column, row) => {
                self.app.handle_mouse(MouseEvent {
                    kind,
                    column,
                    row,
                    modifiers: KeyModifiers::NONE,
                });
            }
            Ev::Paste(text) => self.app.handle_paste(text),
        }
        self.term
            .draw(|f| ui::render_with_now(f, &self.app, self.now))
            .unwrap_or_else(|e| panic!("cycle {}: draw failed: {e}", self.cycle));
        self
    }

    fn key(&mut self, code: KeyCode) -> &mut Self {
        self.send(Ev::Key(code, KeyModifiers::NONE))
    }
    fn ctrl(&mut self, c: char) -> &mut Self {
        self.send(Ev::Key(KeyCode::Char(c), KeyModifiers::CONTROL))
    }
    fn alt(&mut self, c: char) -> &mut Self {
        self.send(Ev::Key(KeyCode::Char(c), KeyModifiers::ALT))
    }
    fn tick(&mut self) -> &mut Self {
        self.send(Ev::Tick)
    }
    fn resize(&mut self, w: u16, h: u16) -> &mut Self {
        self.send(Ev::Resize(w, h))
    }
    fn msg(&mut self, msg: PollMsg) -> &mut Self {
        self.send(Ev::Msg(msg))
    }
    fn mouse(&mut self, kind: MouseEventKind, column: u16, row: u16) -> &mut Self {
        self.send(Ev::Mouse(kind, column, row))
    }
    fn paste(&mut self, text: &str) -> &mut Self {
        self.send(Ev::Paste(text.to_string()))
    }
    fn text(&mut self, text: &str) -> &mut Self {
        for c in text.chars() {
            self.key(KeyCode::Char(c));
        }
        self
    }
    fn advance(&mut self, d: Duration) {
        self.now += d;
    }
    fn tick_after(&mut self, d: Duration) -> &mut Self {
        self.advance(d);
        self.tick()
    }
    fn check_invariants(&self) -> &Self {
        check_app_invariants(&self.app, self.cycle);
        self
    }

    fn screen(&self) -> String {
        self.term.backend().to_string()
    }

    fn cell(&self, x: u16, y: u16) -> &ratatui::buffer::Cell {
        &self.term.backend().buffer()[(x, y)]
    }

    fn expect_text(&self, needle: &str) -> &Self {
        assert!(
            self.screen().contains(needle),
            "cycle {}: expected {needle:?} on screen\n{}",
            self.cycle,
            self.screen()
        );
        self
    }

    fn expect_no_text(&self, needle: &str) -> &Self {
        assert!(
            !self.screen().contains(needle),
            "cycle {}: did not expect {needle:?}\n{}",
            self.cycle,
            self.screen()
        );
        self
    }

    fn snap(&self, label: &str) -> &Self {
        let tmp = std::env::temp_dir().to_string_lossy().into_owned();
        let text = self.screen().replace(tmp.as_str(), "<TMP>");
        insta::assert_snapshot!(format!("{:02}_{label}", self.cycle), text);
        self
    }
}

fn check_app_invariants(app: &App, cycle: usize) {
    assert!(!app.services.is_empty(), "cycle {cycle}: no services");
    assert!(
        app.selected < app.services.len(),
        "cycle {cycle}: selected {} out of {}",
        app.selected,
        app.services.len()
    );
    let vp = app.preview_size.1.max(1) as usize;
    for (i, s) in app.services.iter().enumerate() {
        let max = max_scroll(s.preview.lines, vp);
        assert!(
            s.preview.scroll_from_bottom <= max,
            "cycle {cycle}: service {i} scroll {} > max_scroll({}, {})",
            s.preview.scroll_from_bottom,
            s.preview.lines,
            vp
        );
        if s.preview.follow {
            assert_eq!(
                s.preview.scroll_from_bottom, 0,
                "cycle {cycle}: follow with scroll"
            );
            assert_eq!(
                s.preview.new_lines, 0,
                "cycle {cycle}: follow with new_lines"
            );
        }
        assert!(
            s.preview.new_lines <= s.preview.scroll_from_bottom,
            "cycle {cycle}: new_lines exceeds scroll"
        );
    }
    let (w, h) = app.term_size;
    let (cols, rows) = ui::preview_inner_size_layout(w, h, app.zoom, app.split);
    assert!(
        cols >= 1 && rows >= 1,
        "cycle {cycle}: zero preview geometry"
    );
    if app.split {
        assert!(
            app.services.len() >= 2,
            "cycle {cycle}: split with <2 services"
        );
    }
    if app.mode == Mode::ConfirmBulk {
        assert!(
            app.pending_bulk.is_some(),
            "cycle {cycle}: bulk modal without pending"
        );
    } else {
        assert!(
            app.pending_bulk.is_none(),
            "cycle {cycle}: stale pending_bulk"
        );
    }
    if app.mode == Mode::ConfirmKill {
        assert!(
            !app.palette_open
                && !app.help_open
                && app.service_editor.is_none()
                && app.env_editor.is_none()
                && app.keymap_editor.is_none()
                && !app.messages_open
                && !app.details_open
                && app.theme_picker.is_none()
                && app.global_search.is_none()
                && app.workspace_picker.is_none()
                && app.edit_failure.is_none()
                && app.overview.is_none(),
            "cycle {cycle}: confirm kill overlaps another overlay"
        );
    }
    if let Some(sel) = app.overview {
        assert!(
            sel < app.services.len(),
            "cycle {cycle}: overview index out of range"
        );
    }
    app.keymap
        .validate()
        .unwrap_or_else(|e| panic!("cycle {cycle}: invalid keymap: {e}"));
    for (from, to) in &app.theme_overrides.map {
        assert!(
            tux::config::ANSI_SLOTS.contains(&from.as_str()),
            "cycle {cycle}: unknown override slot {from}"
        );
        assert!(
            tux::config::ANSI_SLOTS.contains(&to.as_str()),
            "cycle {cycle}: non-ANSI override value {to}"
        );
    }
    for rule in &app.severity {
        assert!(
            !rule.pattern.is_empty(),
            "cycle {cycle}: empty severity pattern"
        );
    }
}

fn check_screen_style_policy(h: &Harness) {
    let buf = h.term.backend().buffer();
    let (w, hgt) = (buf.area.width, buf.area.height);
    for y in 0..hgt {
        for x in 0..w {
            if let Some(c) = buf.cell((x, y)).and_then(|c| c.style().fg) {
                assert!(
                    matches!(
                        c,
                        Color::Reset
                            | Color::Black
                            | Color::Red
                            | Color::Green
                            | Color::Yellow
                            | Color::Blue
                            | Color::Magenta
                            | Color::Cyan
                            | Color::Gray
                            | Color::DarkGray
                            | Color::LightRed
                            | Color::LightGreen
                            | Color::LightYellow
                            | Color::LightBlue
                            | Color::LightMagenta
                            | Color::LightCyan
                            | Color::White
                    ),
                    "non-ANSI colour {c:?} at ({x},{y})"
                );
            }
        }
    }
}

fn svc(name: &str) -> ServiceCfg {
    ServiceCfg {
        name: name.into(),
        cwd: PathBuf::from("/tmp"),
        cmd: "npm run dev".into(),
        description: None,
        autostart: false,
        stop_timeout_secs: 2,
        env: Vec::new(),
        shell: None,
        groups: Vec::new(),
        depends_on: Vec::new(),
        port: None,
        url: None,
        restart: tux::config::RestartPolicy::No,
        restart_delay_ms: 1000,
        restart_max: 5,
        restart_reset_secs: 30,
        health_path: None,
        health_timeout_ms: tux::config::DEFAULT_HEALTH_TIMEOUT_MS,
        health_expect: None,
        wait_for_ready: false,
        ready_timeout_secs: 30,
    }
}

fn fixture_config() -> Config {
    Config {
        path: PathBuf::from("/tmp/demo/tux.json"),
        session: "demo".into(),
        socket: Some(format!("tux-unit-{}", std::process::id())),
        detach_key: "C-q".into(),
        stop_timeout_secs: 2,
        preview_lines: 500,
        log_dir: None,
        log_max_bytes: 0,
        log_max_files: 3,
        theme: Default::default(),
        theme_overrides: Default::default(),
        severity: Vec::new(),
        notify: false,
        profiles: Default::default(),
        default_profile: None,
        keymap: Default::default(),
        active_profile: None,
        services: vec![svc("alpha"), svc("beta"), svc("gamma")],
        tasks: Vec::new(),
    }
}

fn preview(lines: usize) -> Preview {
    let text: Vec<Line<'static>> = (1..=lines)
        .map(|i| Line::from(format!("line {i:02}")))
        .collect();
    Preview {
        text: Text::from(text),
        lines,
        scroll_from_bottom: 0,
        follow: true,
        new_lines: 0,
    }
}

fn fixture_app() -> (App, Receiver<PollCmd>) {
    let cfg = fixture_config();
    let _ = std::fs::remove_file(tux::snapshot::path_for(&cfg.path));
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(
        &cfg,
        vec![
            Some(("@0".into(), "%0".into())),
            Some(("@1".into(), "%1".into())),
            None,
        ],
        Backend::new(cfg.socket.clone()),
        tx,
        None,
    );
    app.shell_name = "zsh".into();
    app.services[0].state = ServiceState::Running("node".into());
    app.services[0].last_command = "node".into();
    app.services[0].preview = preview(30);
    app.services[1].state = ServiceState::Idle;
    app.services[1].preview = preview(5);
    app.services[2].state = ServiceState::Missing;
    (app, rx)
}

fn obs(name: &str, wid: &str, pid: &str, shell: bool) -> PaneObs {
    PaneObs {
        pane_id: pid.into(),
        window_id: wid.into(),
        window_name: name.into(),
        pid: 100,
        dead: false,
        command: if shell { "zsh".into() } else { "node".into() },
        shell_in_foreground: Some(shell),
    }
}

fn capture_meta(pane: &str, lines: &[&str], history_delta: usize) -> PollMsg {
    PollMsg::Capture {
        pane_id: pane.into(),
        text: Text::from(
            lines
                .iter()
                .map(|l| Line::from(l.to_string()))
                .collect::<Vec<_>>(),
        ),
        lines: lines.len(),
        history_delta,
        cursor: None,
    }
}

fn capture(pane: &str, lines: &[&str]) -> PollMsg {
    capture_meta(pane, lines, 0)
}

// ---------- Layer 1: per-cycle logic ----------

#[test]
fn j_k_and_arrows_move_selection_one_cycle_at_a_time() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    assert_eq!(h.app.selected, 0);

    h.key(KeyCode::Char('j'));
    assert_eq!(h.app.selected, 1);
    h.key(KeyCode::Down);
    assert_eq!(h.app.selected, 2);
    h.key(KeyCode::Char('j'));
    assert_eq!(h.app.selected, 2, "clamps at last service");
    h.key(KeyCode::Char('k'));
    assert_eq!(h.app.selected, 1);
    h.key(KeyCode::Up);
    assert_eq!(h.app.selected, 0);
    h.key(KeyCode::Char('k'));
    assert_eq!(h.app.selected, 0, "clamps at first service");
    assert!(!h.app.quit);
}

#[test]
fn number_keys_select_and_ignore_out_of_range() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.key(KeyCode::Char('2'));
    assert_eq!(h.app.selected, 1);
    h.key(KeyCode::Char('9'));
    assert_eq!(h.app.selected, 1);
    h.key(KeyCode::Char('3'));
    assert_eq!(h.app.selected, 2);
    h.key(KeyCode::Char('1'));
    assert_eq!(h.app.selected, 0);
}

#[test]
fn tab_toggles_focus_and_esc_returns_to_sidebar() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    assert_eq!(h.app.focus, Focus::Sidebar);
    h.expect_text("tab → output");

    h.key(KeyCode::Tab);
    assert_eq!(h.app.focus, Focus::Preview);
    h.expect_text("tab → services");

    h.key(KeyCode::Tab);
    assert_eq!(h.app.focus, Focus::Sidebar);

    h.key(KeyCode::BackTab);
    assert_eq!(h.app.focus, Focus::Preview);
    h.key(KeyCode::Tab);
    assert_eq!(h.app.focus, Focus::Sidebar);

    h.key(KeyCode::Tab);
    assert_eq!(h.app.focus, Focus::Preview);
    h.key(KeyCode::Esc);
    assert_eq!(h.app.focus, Focus::Sidebar);

    h.key(KeyCode::Esc);
    assert_eq!(h.app.focus, Focus::Sidebar);
}

#[test]
fn ctrl_c_is_ignored_and_status_expires_after_three_seconds() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.ctrl('c');
    assert!(!h.app.quit);
    assert!(h.app.status_msg.is_some());
    h.expect_text("q quits, x stops the selected service");

    h.advance(Duration::from_secs(4));
    h.tick();
    assert!(h.app.status_msg.is_none());
    h.expect_no_text("q quits, x stops");
}

#[test]
fn helix_h_l_switches_panes_directly() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    assert_eq!(h.app.focus, Focus::Sidebar);
    h.app.status_msg = None;

    h.key(KeyCode::Char('l'));
    assert_eq!(h.app.focus, Focus::Preview);
    h.key(KeyCode::Char('h'));
    assert_eq!(h.app.focus, Focus::Sidebar);
    h.key(KeyCode::Char('h'));
    assert_eq!(h.app.focus, Focus::Sidebar);
    h.key(KeyCode::Char('l'));
    assert_eq!(h.app.focus, Focus::Preview);
    h.key(KeyCode::Char('l'));
    assert_eq!(h.app.focus, Focus::Preview);

    // Ctrl+w is no longer a prefix; h/l work directly.
    h.key(KeyCode::Char('h'));
    h.ctrl('w');
    assert_eq!(h.app.focus, Focus::Sidebar);
    assert!(h.app.status_msg.is_none());
    h.key(KeyCode::Char('l'));
    assert_eq!(h.app.focus, Focus::Preview);
}

#[test]
fn helix_scroll_keys_move_half_full_and_single_lines() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    let vp = h.app.preview_size.1.max(1) as usize;
    let max = max_scroll(30, vp);
    let half = (vp / 2).max(1);

    h.ctrl('u');
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, half);
    assert!(!h.app.services[0].preview.follow);
    h.ctrl('y');
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, half + 1);
    h.ctrl('e');
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, half);
    h.ctrl('d');
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, 0);
    assert!(!h.app.services[0].preview.follow);

    h.ctrl('b');
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, vp.min(max));
    h.ctrl('f');
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, 0);

    for _ in 0..3 {
        h.ctrl('b');
    }
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, max);
    h.ctrl('d');
    assert_eq!(
        h.app.services[0].preview.scroll_from_bottom,
        max.saturating_sub(half)
    );
    h.ctrl('e');
    assert_eq!(
        h.app.services[0].preview.scroll_from_bottom,
        max.saturating_sub(half).saturating_sub(1)
    );
    h.ctrl('f');
    assert_eq!(
        h.app.services[0].preview.scroll_from_bottom,
        max.saturating_sub(half)
            .saturating_sub(1)
            .saturating_sub(vp)
    );

    h.key(KeyCode::End);
    assert!(h.app.services[0].preview.follow);
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, 0);
}

#[test]
fn q_sets_quit_and_sends_shutdown() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.key(KeyCode::Char('q'));
    assert!(h.app.quit);
    match h.rx.try_recv() {
        Ok(PollCmd::Shutdown) => {}
        _ => panic!("expected Shutdown"),
    }
}

#[test]
fn help_opens_searches_and_closes_on_esc() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.key(KeyCode::Char('?'));
    assert!(h.app.help_open);
    h.expect_text("Search:").expect_text("Esc close");
    // Popup is compact: UI remains visible around it.
    h.expect_text("? help").expect_text("session demo");

    h.key(KeyCode::Down);
    assert_eq!(h.app.help_scroll, 1);
    h.key(KeyCode::PageDown);
    assert_eq!(h.app.help_scroll, 6);
    h.key(KeyCode::End);
    assert!(h.app.help_scroll > 0);
    h.key(KeyCode::Home);
    assert_eq!(h.app.help_scroll, 0);

    for c in "page".chars() {
        h.key(KeyCode::Char(c));
    }
    assert_eq!(h.app.help_query, "page");
    assert!(h.app.help_open);
    h.expect_text("page down / up");
    h.expect_no_text("kill session + services");
    assert_eq!(h.app.selected, 0, "typing must not affect selection");

    h.key(KeyCode::Backspace);
    assert_eq!(h.app.help_query, "pag");
    h.ctrl('u');
    assert!(h.app.help_query.is_empty());
    h.expect_text("reload config")
        .expect_text("switch workspace");

    h.key(KeyCode::Char('j'));
    assert_eq!(h.app.help_query, "j");
    assert!(h.app.help_open);
    h.expect_text("j/k, ↑/↓");
    assert_eq!(h.app.selected, 0, "j must not move selection in popup");

    h.key(KeyCode::Esc);
    assert!(!h.app.help_open);
    assert!(h.app.help_query.is_empty());
    assert_eq!(h.app.help_scroll, 0);
    h.expect_no_text("Search:");
}

#[test]
fn confirm_kill_cancels_on_non_y() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.key(KeyCode::Char('X'));
    assert_eq!(h.app.mode, Mode::ConfirmKill);
    h.expect_text("Kill session and all services?");
    h.expect_text("Kill everything");
    h.expect_text("Keep services");

    h.key(KeyCode::Char('n'));
    assert_eq!(h.app.mode, Mode::Normal);
    assert!(!h.app.quit);
    h.expect_text("kill cancelled");
    h.expect_no_text("Kill session and all services?");
}

#[test]
fn preview_scroll_keys_step_one_event_at_a_time() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    let vp = h.app.preview_size.1.max(1) as usize;
    let max = max_scroll(30, vp);

    h.key(KeyCode::Tab);
    assert_eq!(h.app.focus, Focus::Preview);
    h.key(KeyCode::Char('k'));
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, 1);
    assert!(!h.app.services[0].preview.follow);
    h.key(KeyCode::Char('j'));
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, 0);
    assert!(!h.app.services[0].preview.follow);
    h.key(KeyCode::End);
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, 0);
    assert!(h.app.services[0].preview.follow);

    h.key(KeyCode::PageUp);
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, vp.min(max));
    h.key(KeyCode::PageUp);
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, max);
    h.key(KeyCode::PageDown);
    assert_eq!(
        h.app.services[0].preview.scroll_from_bottom,
        max.saturating_sub(vp)
    );
    h.key(KeyCode::Home);
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, max);
    assert!(!h.app.services[0].preview.follow);
    h.key(KeyCode::End);
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, 0);
    assert!(h.app.services[0].preview.follow);
}

#[test]
fn interactive_preview_switches_service_and_exits_on_esc() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.key(KeyCode::Tab);
    h.key(KeyCode::Enter);
    assert!(h.app.interactive);
    h.expect_text("interactive preview: keys go to pane, Esc/Ctrl+q exits");
    h.expect_text("typing").expect_text("alpha ›");

    h.alt('2');
    assert_eq!(h.app.selected, 1);
    assert!(h.app.interactive);
    h.expect_text("beta ›");

    h.key(KeyCode::Esc);
    assert!(!h.app.interactive);
    h.expect_text("interactive preview closed");

    h.key(KeyCode::Char('3'));
    h.key(KeyCode::Enter);
    assert!(!h.app.interactive);
    h.expect_text("service is missing: press s to recreate it");
}

#[test]
fn active_pane_highlight_switches_between_sidebar_output_and_interactive() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    // 80x24: sidebar border starts at (0,1); selected row is y=4;
    // output outer border starts at (29,1); padded console starts at (31,7).
    let sidebar_border = h.term.backend().buffer()[(0, 1)].clone();
    assert_eq!(sidebar_border.symbol(), "┌");
    assert_eq!(sidebar_border.style().fg, Some(Color::Cyan));
    assert!(sidebar_border.style().add_modifier.contains(Modifier::BOLD));
    let stage_border = h.term.backend().buffer()[(29, 1)].clone();
    assert_eq!(stage_border.symbol(), "┌");
    assert_eq!(stage_border.style().fg, Some(Color::DarkGray));
    assert!(!stage_border.style().add_modifier.contains(Modifier::BOLD));
    let sidebar_row = h.term.backend().buffer()[(2, 4)].style();
    assert!(sidebar_row.add_modifier.contains(Modifier::REVERSED));
    assert!(sidebar_row.add_modifier.contains(Modifier::BOLD));
    let console_border = h.term.backend().buffer()[(31, 7)].clone();
    assert_eq!(console_border.symbol(), "┌");
    assert_eq!(console_border.style().fg, Some(Color::DarkGray));

    h.key(KeyCode::Tab);
    let sidebar_border = h.term.backend().buffer()[(0, 1)].clone();
    assert_eq!(sidebar_border.symbol(), "┌");
    assert_eq!(sidebar_border.style().fg, Some(Color::DarkGray));
    assert!(!sidebar_border.style().add_modifier.contains(Modifier::BOLD));
    let stage_border = h.term.backend().buffer()[(29, 1)].clone();
    assert_eq!(stage_border.symbol(), "┌");
    assert_eq!(stage_border.style().fg, Some(Color::Cyan));
    assert!(stage_border.style().add_modifier.contains(Modifier::BOLD));
    let row = h.term.backend().buffer()[(2, 4)].style();
    assert!(!row.add_modifier.contains(Modifier::REVERSED));
    let marker = h.term.backend().buffer()[(1, 4)].clone();
    assert_eq!(marker.symbol(), "▌");
    assert_eq!(marker.style().fg, Some(Color::Cyan));
    assert!(marker.style().add_modifier.contains(Modifier::BOLD));
    let console_border = h.term.backend().buffer()[(31, 7)].clone();
    assert_eq!(console_border.symbol(), "┌");
    assert_eq!(console_border.style().fg, Some(Color::DarkGray));

    h.key(KeyCode::Enter);
    let stage_border = h.term.backend().buffer()[(29, 1)].clone();
    assert_eq!(stage_border.symbol(), "┌");
    assert_eq!(stage_border.style().fg, Some(Color::Yellow));
    assert!(stage_border.style().add_modifier.contains(Modifier::BOLD));
    let console_border = h.term.backend().buffer()[(31, 7)].clone();
    assert_eq!(console_border.symbol(), "┌");
    assert_eq!(console_border.style().fg, Some(Color::DarkGray));
    assert!(!console_border.style().add_modifier.contains(Modifier::BOLD));
}

#[test]
fn enter_starts_interactive_output_only_when_ids_exist() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.key(KeyCode::Enter);
    assert!(h.app.interactive);
    assert_eq!(h.app.focus, Focus::Preview);
    assert!(!h.app.quit);

    h.key(KeyCode::Esc);
    assert!(!h.app.interactive);
    h.key(KeyCode::Char('3'));
    h.key(KeyCode::Enter);
    assert!(!h.app.interactive);
    h.expect_text("service is missing: press s to recreate it");
}

#[test]
fn invalid_service_actions_report_without_touching_backend() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    // alpha is running, beta is idle, gamma is missing.
    h.key(KeyCode::Char('s'));
    h.expect_text("already running");
    h.key(KeyCode::Char('j'));
    h.key(KeyCode::Char('x'));
    h.expect_text("not running");
    h.key(KeyCode::Char('j'));
    h.key(KeyCode::Char('x'));
    h.expect_text("not running");
}

#[test]
fn mouse_clicks_change_focus_and_selection() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);

    // 80x24: bordered sidebar list begins at row 4. Row 5 is beta.
    h.mouse(MouseEventKind::Down(MouseButton::Left), 5, 5);
    assert_eq!(h.app.selected, 1);
    assert_eq!(h.app.focus, Focus::Sidebar);

    // Clicking the output pane focuses it without changing selection.
    h.mouse(MouseEventKind::Down(MouseButton::Left), 50, 10);
    assert_eq!(h.app.selected, 1);
    assert_eq!(h.app.focus, Focus::Preview);

    // Title and footer clicks are ignored.
    h.mouse(MouseEventKind::Down(MouseButton::Left), 5, 0);
    assert_eq!(h.app.focus, Focus::Preview);
    h.mouse(MouseEventKind::Down(MouseButton::Left), 5, 23);
    assert_eq!(h.app.focus, Focus::Preview);

    h.mouse(MouseEventKind::Down(MouseButton::Left), 5, 4);
    assert_eq!(h.app.selected, 0);
    assert_eq!(h.app.focus, Focus::Sidebar);

    h.mouse(MouseEventKind::ScrollUp, 50, 10);
    assert_eq!(h.app.focus, Focus::Preview);
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, 3);
    assert!(!h.app.services[0].preview.follow);

    h.mouse(MouseEventKind::ScrollDown, 50, 10);
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, 0);
    assert!(!h.app.services[0].preview.follow);

    h.mouse(MouseEventKind::ScrollUp, 50, 10);
    h.key(KeyCode::Char('?'));
    let before = h.app.services[0].preview.scroll_from_bottom;
    h.mouse(MouseEventKind::ScrollUp, 50, 10);
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, before);
    h.key(KeyCode::Esc);

    // Mouse events over a modal must not click through to the workspace.
    h.app.palette_open = true;
    let selected_before = h.app.selected;
    let focus_before = h.app.focus;
    h.mouse(MouseEventKind::Down(MouseButton::Left), 5, 5);
    assert_eq!(h.app.selected, selected_before);
    assert_eq!(h.app.focus, focus_before);
}

#[test]
fn mouse_hover_swaps_pane_focus_without_changing_selection() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    assert_eq!(h.app.focus, Focus::Sidebar);
    assert_eq!(h.app.selected, 0);

    h.mouse(MouseEventKind::Moved, 50, 10);
    assert_eq!(h.app.focus, Focus::Preview);
    assert_eq!(h.app.selected, 0);

    h.mouse(MouseEventKind::Moved, 5, 10);
    assert_eq!(h.app.focus, Focus::Sidebar);
    assert_eq!(h.app.selected, 0);

    // Title/footer rows do not steal focus.
    h.mouse(MouseEventKind::Moved, 50, 10);
    h.mouse(MouseEventKind::Moved, 5, 0);
    assert_eq!(h.app.focus, Focus::Preview);
    h.mouse(MouseEventKind::Moved, 5, 23);
    assert_eq!(h.app.focus, Focus::Preview);

    // Keyboard selection and interactive typing keep focus stable.
    h.key(KeyCode::Char('v'));
    h.mouse(MouseEventKind::Moved, 5, 10);
    assert_eq!(h.app.focus, Focus::Preview);
    h.key(KeyCode::Esc);
    h.key(KeyCode::Enter);
    assert!(h.app.interactive);
    h.mouse(MouseEventKind::Moved, 5, 10);
    assert_eq!(h.app.focus, Focus::Preview);
    h.key(KeyCode::Esc);

    // Hovering over a modal is ignored too.
    h.app.palette_open = true;
    h.mouse(MouseEventKind::Moved, 5, 10);
    assert_eq!(h.app.focus, Focus::Preview);
}

#[test]
fn mouse_hover_respects_narrow_sidebar_overlay() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 60, 20);
    assert_eq!(h.app.focus, Focus::Sidebar);
    h.mouse(MouseEventKind::Moved, 5, 6);
    assert_eq!(h.app.focus, Focus::Sidebar);
    h.mouse(MouseEventKind::Moved, 50, 10);
    assert_eq!(h.app.focus, Focus::Preview);
    h.mouse(MouseEventKind::Moved, 5, 6);
    assert_eq!(h.app.focus, Focus::Preview);
}

#[test]
fn panes_capture_and_error_messages_apply_one_cycle_at_a_time() {
    let cfg = fixture_config();
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(
        &cfg,
        vec![
            Some(("@0".into(), "%0".into())),
            Some(("@1".into(), "%1".into())),
            None,
        ],
        Backend::new(cfg.socket.clone()),
        tx,
        None,
    );
    app.shell_name = "zsh".into();
    let mut h = Harness::new(app, rx, 80, 24);
    assert!(h
        .app
        .services
        .iter()
        .all(|s| s.state == ServiceState::Unknown));

    h.msg(PollMsg::Panes(vec![
        obs("alpha", "@0", "%0", false),
        obs("beta", "@1", "%1", true),
    ]));
    assert_eq!(
        h.app.services[0].state,
        ServiceState::Running("node".into())
    );
    assert_eq!(h.app.services[1].state, ServiceState::Idle);
    assert_eq!(h.app.services[2].state, ServiceState::Missing);
    assert_eq!(h.app.services[0].ids, Some(("@0".into(), "%0".into())));
    assert_eq!(h.app.services[1].ids, Some(("@1".into(), "%1".into())));

    h.msg(capture("%0", &["READY on :19000", "second line"]));
    assert_eq!(h.app.services[0].preview.lines, 2);
    h.expect_text("READY on :19000");

    h.msg(PollMsg::Error("session exploded".into()));
    assert!(h
        .app
        .services
        .iter()
        .all(|s| s.state == ServiceState::Unknown));
    h.expect_text("session exploded");
    h.expect_text("Can't reach session.");
    h.snap("poll_error");
}

#[test]
fn crashed_service_renders_distinct_status() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);
    h.app.services[0].state = ServiceState::Crashed(7);
    h.tick();
    h.expect_text("▲")
        .expect_text("crashed")
        .expect_text("exit 7");
}

#[test]
fn search_logs_highlights_navigates_and_clears() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    let lines: Vec<Line<'static>> = (0..60)
        .map(|i| {
            if i % 10 == 0 {
                Line::from(format!("error {i}"))
            } else {
                Line::from(format!("line {i}"))
            }
        })
        .collect();
    h.app.services[0].preview = Preview {
        text: Text::from(lines),
        lines: 60,
        scroll_from_bottom: 0,
        follow: true,
        new_lines: 0,
    };
    h.tick();
    h.key(KeyCode::Tab);

    // `/` opens the log search and focuses the output pane.
    h.key(KeyCode::Char('/'));
    assert!(h.app.search_editing);
    assert_eq!(h.app.focus, Focus::Preview);
    h.expect_text("search")
        .expect_text("type to find")
        .expect_text("enter · esc");

    for c in "error".chars() {
        h.key(KeyCode::Char(c));
    }
    assert_eq!(h.app.search_query, "error");
    h.expect_text("6 matches");

    // Enter jumps to the newest match and leaves search active.
    h.key(KeyCode::Enter);
    assert!(!h.app.search_editing);
    assert_eq!(h.app.search_line, Some(50));
    assert!(!h.app.services[0].preview.follow);
    h.expect_text("error 50")
        .expect_text("6 matches")
        .expect_text("n/N");

    // N goes to the previous match; n cycles back.
    h.key(KeyCode::Char('N'));
    assert_eq!(h.app.search_line, Some(40));
    h.expect_text("error 40");
    h.key(KeyCode::Char('n'));
    assert_eq!(h.app.search_line, Some(50));
    h.expect_text("error 50");

    // `/` reopens the active search with its query preserved for editing.
    h.key(KeyCode::Char('/'));
    assert!(h.app.search_editing);
    assert_eq!(h.app.search_query, "error");
    h.expect_text("error");

    // Esc clears an active search first; a second Esc leaves output focus.
    h.key(KeyCode::Esc);
    assert_eq!(h.app.search_query, "");
    assert_eq!(h.app.focus, Focus::Preview);
    h.expect_text("enter type");
    h.key(KeyCode::Esc);
    assert_eq!(h.app.focus, Focus::Sidebar);

    // Typing while editing captures q/? instead of triggering global actions.
    h.key(KeyCode::Tab);
    h.key(KeyCode::Char('/'));
    assert_eq!(h.app.search_query, "");
    h.key(KeyCode::Char('q'));
    h.key(KeyCode::Char('?'));
    assert_eq!(h.app.search_query, "q?");
    assert!(!h.app.quit);
    assert!(!h.app.help_open);
    h.key(KeyCode::Esc);
    assert!(!h.app.search_editing);
    assert_eq!(h.app.search_query, "");

    // No matches reports and stays inspectable.
    h.key(KeyCode::Char('/'));
    for c in "zzz".chars() {
        h.key(KeyCode::Char(c));
    }
    h.key(KeyCode::Enter);
    assert!(h
        .app
        .status_msg
        .as_ref()
        .is_some_and(|(m, _)| m.contains("no matches")));
    h.expect_text("0 matches");
}

#[test]
fn sidebar_filter_fuzzy_jumps_cancels_and_restores() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);

    h.key(KeyCode::Char('/'));
    assert!(h.app.filter_editing);
    assert_eq!(h.app.focus, Focus::Sidebar);
    h.expect_text("/ ")
        .expect_text("3 matches")
        .expect_text("enter choose");

    for c in "ga".chars() {
        h.key(KeyCode::Char(c));
    }
    assert_eq!(h.app.filter_query, "ga");
    assert_eq!(h.app.selected, 2);
    h.expect_text("1 match").expect_text("gamma");
    assert!(
        !h.screen().contains("01 ● alpha"),
        "non-matching service hidden:\n{}",
        h.screen()
    );

    h.key(KeyCode::Enter);
    assert!(!h.app.filter_editing);
    assert_eq!(h.app.selected, 2);
    assert_eq!(h.app.filter_query, "");

    // Esc restores the selection captured when the filter opened.
    h.key(KeyCode::Char('/'));
    h.key(KeyCode::Char('b'));
    assert_eq!(h.app.selected, 1);
    h.key(KeyCode::Esc);
    assert!(!h.app.filter_editing);
    assert_eq!(h.app.selected, 2);

    // No matches keeps the prompt open and doesn't accept.
    h.key(KeyCode::Char('/'));
    for c in "zzz".chars() {
        h.key(KeyCode::Char(c));
    }
    h.expect_text("0 matches")
        .expect_text("no matching services");
    h.key(KeyCode::Enter);
    assert!(h.app.filter_editing);
    h.key(KeyCode::Esc);
    assert!(!h.app.filter_editing);
}

#[test]
fn sidebar_filter_group_and_state_tokens() {
    let (mut app, _rx) = fixture_app();
    app.services[0].cfg.groups = vec!["backend".into()];
    app.services[1].cfg.groups = vec!["frontend".into()];
    app.services[2].cfg.groups = vec!["backend".into(), "ops".into()];
    app.filter_query = "group:backend".into();
    assert_eq!(app.visible_service_indices(), vec![0, 2]);
    app.filter_query = "state:running".into();
    assert_eq!(app.visible_service_indices(), vec![0]);
    app.filter_query = "state:idle".into();
    assert_eq!(app.visible_service_indices(), vec![1]);
    app.filter_query = "group:backend state:missing".into();
    assert_eq!(app.visible_service_indices(), vec![2]);
    app.filter_query = "state:missing ga".into();
    assert_eq!(app.visible_service_indices(), vec![2]);
    app.filter_query = "group:ops".into();
    assert_eq!(app.visible_service_indices(), vec![2]);
    app.filter_query = "group:BACKEND".into();
    assert_eq!(app.visible_service_indices(), vec![0, 2]);
    app.filter_query = "group:frontend state:running".into();
    assert!(app.visible_service_indices().is_empty());
}

fn preview_cell_for(h: &Harness, line: usize, col: usize) -> (u16, u16) {
    let (w, height) = h.app.term_size;
    let svc = &h.app.services[h.app.selected];
    for row in 0..height {
        for x in 0..w {
            if let Some((l, c)) = ui::preview_text_position(
                (w, height),
                svc.preview.lines,
                svc.preview.scroll_from_bottom,
                x,
                row,
            ) {
                if l == line && c == col {
                    return (x, row);
                }
            }
        }
    }
    panic!("no preview cell for line {line} col {col}");
}

#[test]
fn y_requests_clipboard_copy_of_visible_lines() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.key(KeyCode::Char('y'));
    let text = h.app.copy_request.take().expect("copy request");
    assert!(text.starts_with("line 20"), "{text}");
    assert!(text.ends_with("line 30"), "{text}");
    assert_eq!(text.lines().count(), 11);
    h.expect_text("copied 11 lines");
}

#[test]
fn mouse_drag_and_right_click_copy_log_selection() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.app.services[0].preview = Preview {
        text: Text::from(vec![
            Line::from("hello world"),
            Line::from("second line"),
            Line::from("third line"),
        ]),
        lines: 3,
        scroll_from_bottom: 0,
        follow: true,
        new_lines: 0,
    };
    h.tick();

    // Left-drag selects characters inclusively.
    let (x0, y0) = preview_cell_for(&h, 1, 2);
    let (x1, y1) = preview_cell_for(&h, 1, 5);
    h.mouse(MouseEventKind::Down(MouseButton::Left), x0, y0);
    h.mouse(MouseEventKind::Drag(MouseButton::Left), x1, y1);
    h.mouse(MouseEventKind::Up(MouseButton::Left), x1, y1);
    assert!(h.app.selection.is_some());
    h.key(KeyCode::Char('y'));
    assert_eq!(h.app.copy_request.take().as_deref(), Some("cond"));
    assert!(h.app.selection.is_none());

    // Multi-line drag joins line fragments with newlines.
    let (x0, y0) = preview_cell_for(&h, 0, 6);
    let (x1, y1) = preview_cell_for(&h, 2, 4);
    h.mouse(MouseEventKind::Down(MouseButton::Left), x0, y0);
    h.mouse(MouseEventKind::Drag(MouseButton::Left), x1, y1);
    h.mouse(MouseEventKind::Up(MouseButton::Left), x1, y1);
    h.key(KeyCode::Char('y'));
    assert_eq!(
        h.app.copy_request.take().as_deref(),
        Some("world\nsecond line\nthird")
    );

    // Right-click without dragging copies the clicked log line.
    let (x, y) = preview_cell_for(&h, 1, 0);
    h.mouse(MouseEventKind::Down(MouseButton::Right), x, y);
    h.mouse(MouseEventKind::Up(MouseButton::Right), x, y);
    assert_eq!(h.app.copy_request.take().as_deref(), Some("second line"));
    h.expect_text("copied 1 line");
}

#[test]
fn keyboard_visual_selection_extends_and_copies() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.app.services[0].preview = Preview {
        text: Text::from(vec![
            Line::from("hello world"),
            Line::from("second line"),
            Line::from("third line"),
        ]),
        lines: 3,
        scroll_from_bottom: 0,
        follow: true,
        new_lines: 0,
    };
    h.tick();

    h.key(KeyCode::Char('v'));
    assert!(h.app.selection_keyboard);
    assert_eq!(h.app.focus, Focus::Preview);
    h.key(KeyCode::Char('j'));
    assert_eq!(h.app.selection.unwrap().head.line, 1);
    h.key(KeyCode::Char('y'));
    assert_eq!(
        h.app.copy_request.take().as_deref(),
        Some("hello world\nsecond line")
    );
    assert!(h.app.selection.is_none());

    // Space collapses an extended selection to a single line in the middle.
    h.key(KeyCode::Char('v'));
    h.key(KeyCode::Char('j'));
    h.key(KeyCode::Char(' '));
    h.key(KeyCode::Char('y'));
    assert_eq!(h.app.copy_request.take().as_deref(), Some("second line"));
    assert!(h.app.selection.is_none());

    // Collapse on the first target line, then extend for two middle lines.
    h.key(KeyCode::Char('v'));
    h.key(KeyCode::Char('j'));
    h.key(KeyCode::Char(' '));
    h.key(KeyCode::Char('j'));
    h.key(KeyCode::Char('y'));
    assert_eq!(
        h.app.copy_request.take().as_deref(),
        Some("second line\nthird line")
    );
    assert!(h.app.selection.is_none());

    // Esc cancels an active keyboard selection.
    h.key(KeyCode::Char('v'));
    h.key(KeyCode::Esc);
    assert!(h.app.selection.is_none());
    assert_eq!(h.app.focus, Focus::Preview);
}

#[test]
fn keyboard_selection_extends_by_half_and_full_pages() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    let lines: Vec<ratatui::text::Line> = (0..60)
        .map(|i| ratatui::text::Line::from(format!("line {i:02}")))
        .collect();
    h.app.services[0].preview = Preview {
        text: ratatui::text::Text::from(lines),
        lines: 60,
        scroll_from_bottom: 0,
        follow: true,
        new_lines: 0,
    };
    h.tick();
    let vp = h.app.preview_size.1.max(1) as usize;

    h.key(KeyCode::Char('v'));
    h.key(KeyCode::Home);
    assert_eq!(h.app.selection.unwrap().head.line, 0);
    h.key(KeyCode::PageDown);
    assert_eq!(h.app.selection.unwrap().head.line, vp);
    h.key(KeyCode::PageUp);
    assert_eq!(h.app.selection.unwrap().head.line, 0);

    h.ctrl('d');
    assert_eq!(h.app.selection.unwrap().head.line, vp / 2);
    h.ctrl('u');
    assert_eq!(h.app.selection.unwrap().head.line, 0);

    h.ctrl('f');
    assert_eq!(h.app.selection.unwrap().head.line, vp);
    h.ctrl('b');
    assert_eq!(h.app.selection.unwrap().head.line, 0);
}

#[test]
fn interactive_log_cursor_is_rendered_in_preview() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.key(KeyCode::Tab);
    h.key(KeyCode::Enter);
    assert!(h.app.interactive);
    h.msg(PollMsg::Capture {
        pane_id: "%0".into(),
        text: Text::from(vec![Line::from("prompt ❯ ")]),
        lines: 1,
        history_delta: 0,
        cursor: Some((0, 9)),
    });
    assert_eq!(h.app.services[0].cursor, Some((0, 9)));
    let (x, y) = preview_cell_for(&h, 0, 9);
    let cell = h.term.backend().buffer()[(x, y)].clone();
    assert_eq!(cell.style().fg, Some(Color::Cyan));
    assert!(cell.style().add_modifier.contains(Modifier::REVERSED));
}

#[test]
fn palette_filters_runs_actions_and_closes() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);

    h.ctrl('p');
    assert!(h.app.palette_open);
    h.expect_text("command palette")
        .expect_text("start all services")
        .expect_text("cycle theme");

    // Filter to one action; typing q must not quit.
    for c in "theme".chars() {
        h.key(KeyCode::Char(c));
    }
    assert_eq!(h.app.palette_query, "theme");
    h.expect_text("cycle theme")
        .expect_no_text("start all services");
    h.key(KeyCode::Char('q'));
    assert!(!h.app.quit);
    h.key(KeyCode::Backspace);
    assert_eq!(h.app.palette_query, "theme");
    h.key(KeyCode::Enter);
    assert!(!h.app.palette_open);
    assert_eq!(h.app.theme, tux::config::Theme::Dark);
    h.expect_text("theme: dark");
}

#[test]
fn palette_runs_configured_custom_task() {
    let (dir, cfg_path) = temp_road_config("task");
    std::fs::write(
        &cfg_path,
        r#"{"session":"road","tasks":[{"name":"migrate","cmd":"echo migrated > marker","cwd":"."}],"services":[{"name":"alpha","cwd":"/tmp","cmd":"sleep 30"}]}"#,
    )
    .unwrap();
    let (app, rx) = app_from_path(&cfg_path);
    let mut h = Harness::new(app, rx, 110, 30);
    h.ctrl('p');
    for c in "migrate".chars() {
        h.key(KeyCode::Char(c));
    }
    h.expect_text("run task migrate");
    h.key(KeyCode::Enter);
    assert!(!h.app.palette_open);
    let task = h.app.task_request.take().expect("task request queued");
    assert_eq!(task.name, "migrate");
    assert_eq!(task.cmd, "echo migrated > marker");
    assert_eq!(task.cwd, dir.canonicalize().unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn palette_bulk_actions_stop_restart_kill_and_misc() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);

    // Stop all: running alpha enters Stopping; idle beta is ignored.
    h.ctrl('p');
    for c in "stop all".chars() {
        h.key(KeyCode::Char(c));
    }
    h.key(KeyCode::Enter);
    assert_eq!(h.app.mode, Mode::ConfirmBulk);
    h.expect_text("stop all services").expect_text("alpha");
    h.key(KeyCode::Char('y'));
    assert_eq!(h.app.mode, Mode::Normal);
    assert!(matches!(
        h.app.services[0].op,
        Op::Stopping { restart: false, .. }
    ));
    assert_eq!(h.app.services[1].op, Op::None);
    h.expect_text("stop all: 1 service");

    // Restart all sets running services into restarting stop state.
    h.app.services[1].state = ServiceState::Running("node".into());
    h.app.services[0].op = Op::None;
    h.ctrl('p');
    for c in "restart all".chars() {
        h.key(KeyCode::Char(c));
    }
    h.key(KeyCode::Enter);
    h.key(KeyCode::Char('y'));
    assert!(matches!(
        h.app.services[0].op,
        Op::Stopping { restart: true, .. }
    ));
    assert!(matches!(
        h.app.services[1].op,
        Op::Stopping { restart: true, .. }
    ));

    // Kill all opens the confirmation modal.
    h.ctrl('p');
    for c in "kill session".chars() {
        h.key(KeyCode::Char(c));
    }
    h.key(KeyCode::Enter);
    assert_eq!(h.app.mode, Mode::ConfirmKill);
    h.key(KeyCode::Esc);
    assert_eq!(h.app.mode, Mode::Normal);

    // Switch workspace opens the picker.
    h.ctrl('p');
    for c in "switch workspace".chars() {
        h.key(KeyCode::Char(c));
    }
    h.key(KeyCode::Enter);
    assert!(h.app.workspace_picker.is_some());
    h.key(KeyCode::Esc);
    assert!(h.app.workspace_picker.is_none());

    // Search logs opens the search prompt.
    h.ctrl('p');
    for c in "search logs".chars() {
        h.key(KeyCode::Char(c));
    }
    h.key(KeyCode::Enter);
    assert!(h.app.search_editing);
    h.key(KeyCode::Esc);

    // Copy logs copies visible lines.
    h.ctrl('p');
    for c in "copy logs".chars() {
        h.key(KeyCode::Char(c));
    }
    h.key(KeyCode::Enter);
    assert!(h.app.copy_request.is_some());

    // Esc closes the palette.
    h.ctrl('p');
    h.key(KeyCode::Esc);
    assert!(!h.app.palette_open);
}

#[test]
fn theme_remaps_named_colors_and_mono_clears_them() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    let has_fg = |h: &Harness, color: Color| {
        let buf = h.term.backend().buffer();
        (0..80).any(|x| (0..24).any(|y| buf[(x, y)].style().fg == Some(color)))
    };
    assert!(has_fg(&h, Color::Cyan));
    h.app.theme = tux::config::Theme::Mono;
    h.tick();
    let buf = h.term.backend().buffer();
    assert!(
        !(0..80).any(|x| (0..24).any(|y| buf[(x, y)].style().fg == Some(Color::Cyan))),
        "mono theme should remove explicit named colours"
    );
}

#[test]
fn hero_shows_service_usage_telemetry() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    h.app.services[0].usage = Some(tux::backend::PaneUsage {
        cpu_pct: 12.4,
        rss_kb: 86_016,
    });
    h.tick();
    h.expect_text("cpu 12% · rss 84M");
}

#[test]
fn hero_sparkline_tracks_usage_samples_and_clears_when_gone() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    for pct in [10.0, 50.0, 100.0] {
        let mut usage = std::collections::HashMap::new();
        usage.insert(
            "%0".to_string(),
            tux::backend::PaneUsage {
                cpu_pct: pct,
                rss_kb: 100,
            },
        );
        h.msg(PollMsg::Usage(usage));
    }
    assert_eq!(h.app.services[0].cpu_history, vec![10, 50, 100]);
    h.expect_text("cpu 100% ▁▄█ · rss 100K");

    let mut many = std::collections::HashMap::new();
    many.insert(
        "%0".to_string(),
        tux::backend::PaneUsage {
            cpu_pct: 0.0,
            rss_kb: 100,
        },
    );
    for _ in 0..12 {
        h.msg(PollMsg::Usage(many.clone()));
    }
    assert_eq!(h.app.services[0].cpu_history.len(), 10);
    assert!(h.screen().contains("▁▁▁▁▁▁▁▁▁▁"));

    h.msg(PollMsg::Usage(std::collections::HashMap::new()));
    assert!(h.app.services[0].usage.is_none());
    assert!(h.app.services[0].cpu_history.is_empty());
    h.expect_no_text("cpu ");
}

#[test]
fn palette_group_actions_stop_only_group_members() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    h.app.services[0].cfg.groups = vec!["backend".into()];
    h.app.services[1].cfg.groups = vec!["backend".into()];
    h.tick();

    h.ctrl('p');
    for c in "group backend".chars() {
        h.key(KeyCode::Char(c));
    }
    h.expect_text("stop group backend")
        .expect_text("start group backend");
    for _ in 0..20 {
        h.key(KeyCode::Down);
    }
    // Filter directly to the stop action and run it.
    h.key(KeyCode::Esc);
    h.ctrl('p');
    for c in "stop group backend".chars() {
        h.key(KeyCode::Char(c));
    }
    h.key(KeyCode::Enter);
    assert_eq!(h.app.mode, Mode::ConfirmBulk);
    h.expect_text("stop group backend").expect_text("beta");
    h.key(KeyCode::Char('y'));
    assert!(matches!(
        h.app.services[0].op,
        Op::Stopping { restart: false, .. }
    ));
    assert_eq!(h.app.services[1].op, Op::None);
    h.expect_text("stop group backend: 1 service");
}

#[test]
fn remapped_keys_work_and_help_shows_custom_labels() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);
    let mut overrides = BTreeMap::new();
    overrides.insert("quit".to_string(), "Q".to_string());
    overrides.insert("help".to_string(), "H".to_string());
    h.app.keymap = tux::config::Keymap::from_overrides(&overrides).unwrap();

    h.key(KeyCode::Char('?'));
    assert!(!h.app.help_open, "old help key must be ignored");
    h.key(KeyCode::Char('H'));
    assert!(h.app.help_open);
    h.expect_text("H").expect_text("show this help");
    h.key(KeyCode::Esc);

    h.key(KeyCode::Char('q'));
    assert!(!h.app.quit, "old quit key must be ignored");
    h.key(KeyCode::Char('Q'));
    assert!(h.app.quit);
}

#[test]
fn snapshot_save_restore_and_open_url() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    let unique = format!(
        "tux-snap-tui-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let cfg_path = std::env::temp_dir().join(&unique);
    h.app.config_path = cfg_path.clone();
    let snap_path = tux::snapshot::path_for(&cfg_path);
    let _ = std::fs::remove_file(&snap_path);

    h.key(KeyCode::Tab);
    h.key(KeyCode::PageUp);
    h.app.search_query = "line".into();
    let saved_offset = h.app.services[0].preview.scroll_from_bottom;
    assert!(saved_offset > 0);

    h.ctrl('p');
    for c in "save snapshot".chars() {
        h.key(KeyCode::Char(c));
    }
    h.key(KeyCode::Enter);
    h.expect_text("snapshot saved");
    assert!(snap_path.exists());

    h.key(KeyCode::Char('2'));
    h.key(KeyCode::Char('h'));
    h.app.search_query.clear();
    h.app.services[0].preview.scroll_from_bottom = 0;

    h.ctrl('p');
    for c in "restore snapshot".chars() {
        h.key(KeyCode::Char(c));
    }
    h.key(KeyCode::Enter);
    h.expect_text("snapshot restored");
    assert_eq!(h.app.selected, 0);
    assert_eq!(h.app.focus, Focus::Preview);
    assert_eq!(h.app.search_query, "line");
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, saved_offset);
    let _ = std::fs::remove_file(&snap_path);

    // Open URL from configured url, then from port fallback, then error.
    h.app.services[0].cfg.url = Some("http://localhost:1234".into());
    h.key(KeyCode::Char('o'));
    assert_eq!(
        h.app.open_request.take().as_deref(),
        Some("http://localhost:1234")
    );
    h.app.services[0].cfg.url = None;
    h.app.services[0].cfg.port = Some(19000);
    h.key(KeyCode::Char('o'));
    assert_eq!(
        h.app.open_request.take().as_deref(),
        Some("http://localhost:19000")
    );
    h.app.services[0].cfg.port = None;
    h.key(KeyCode::Char('o'));
    h.expect_text("no url or port configured");
}

#[test]
fn snapshot_saves_and_restores_layout_filter_and_zoom() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    let cfg_path = std::env::temp_dir().join(format!(
        "tux-snap-layout-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    h.app.config_path = cfg_path.clone();
    let snap_path = tux::snapshot::path_for(&cfg_path);
    let _ = std::fs::remove_file(&snap_path);

    h.app.search_query = "line".into();
    h.app.filter_query = "ga".into();
    h.app.zoom = true;
    h.app.split = true;
    h.app.focus = Focus::Sidebar;
    h.app.selected = 0;
    h.app.save_snapshot();
    let saved = tux::snapshot::load(&snap_path).expect("snapshot written");
    assert_eq!(saved.filter, "ga");
    assert!(saved.zoom);
    assert!(saved.split);

    h.app.search_query.clear();
    h.app.filter_query.clear();
    h.app.zoom = false;
    h.app.split = false;
    h.app.selected = 0;
    h.app.focus = Focus::Sidebar;
    h.app.restore_snapshot();
    assert_eq!(h.app.search_query, "line");
    assert_eq!(h.app.filter_query, "ga");
    assert!(h.app.zoom);
    assert!(h.app.split);
    assert_eq!(h.app.focus, Focus::Preview);
    assert_eq!(h.app.selected, 2, "hidden selection maps to first visible");
    assert_eq!(
        h.app.preview_size,
        tux::ui::preview_inner_size_layout(120, 30, true, true)
    );
    let _ = std::fs::remove_file(&snap_path);
}

#[test]
fn blocked_dependency_and_port_readiness_are_rendered() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    h.app.services[0].state = ServiceState::Idle;
    h.app.services[1].cfg.depends_on = vec!["alpha".into()];
    h.key(KeyCode::Char('2'));
    h.tick();
    h.expect_text("blocked")
        .expect_text("waiting for dependency alpha");

    h.key(KeyCode::Char('1'));
    h.app.services[0].state = ServiceState::Running("node".into());
    h.app.services[0].cfg.port = Some(19000);
    h.app.services[0].port_ready = Some(true);
    h.tick();
    h.expect_text(":19000 ready");
}

#[test]
fn slow_stop_sets_notification_request_when_enabled() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.app.notify = true;
    h.key(KeyCode::Char('x'));
    h.advance(Duration::from_secs(3));
    h.msg(PollMsg::Panes(vec![obs("alpha", "@0", "%0", false)]));
    let (title, body) = h.app.notify_request.take().expect("notification");
    assert!(title.contains("alpha slow stop"), "{title}");
    assert!(body.contains("3s"), "{body}");
}

#[test]
fn service_editor_edits_cmd_and_saves_config_file() {
    let dir = std::env::temp_dir().join(format!(
        "tux-edit-tui-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("tux.json");
    std::fs::write(
        &cfg_path,
        r#"{"session":"ed","services":[{"name":"alpha","cmd":"sleep 30"}]}"#,
    )
    .unwrap();
    let cfg = tux::config::load(&cfg_path).unwrap();
    let (tx, rx) = mpsc::channel();
    let app = App::new(
        &cfg,
        vec![Some(("@0".into(), "%0".into()))],
        Backend::new(Some("tux-edit-no-server".into())),
        tx,
        None,
    );
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('e'));
    assert!(h.app.service_editor.is_some());
    h.expect_text("edit service: alpha").expect_text("sleep 30");
    h.key(KeyCode::Down); // cmd
    h.key(KeyCode::Enter);
    h.ctrl('u');
    for c in "echo edited; sleep 5".chars() {
        h.key(KeyCode::Char(c));
    }
    h.key(KeyCode::Enter);
    h.expect_text("echo edited; sleep 5");
    h.ctrl('s');
    assert!(h.app.service_editor.is_none());
    let saved = tux::config::load(&cfg_path).unwrap();
    assert_eq!(saved.services[0].cmd, "echo edited; sleep 5");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn service_editor_adds_new_service_with_ctrl_n() {
    let dir = std::env::temp_dir().join(format!(
        "tux-edit-new-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("tux.json");
    std::fs::write(
        &cfg_path,
        r#"{"session":"ed","services":[{"name":"alpha","cmd":"sleep 30"}]}"#,
    )
    .unwrap();
    let cfg = tux::config::load(&cfg_path).unwrap();
    let (tx, rx) = mpsc::channel();
    let app = App::new(
        &cfg,
        vec![Some(("@0".into(), "%0".into()))],
        Backend::new(Some("tux-edit-no-server".into())),
        tx,
        None,
    );
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('e'));
    assert!(h.app.service_editor.is_some());
    h.ctrl('n');
    let ed = h.app.service_editor.as_ref().unwrap();
    assert!(ed.is_new);
    assert_eq!(ed.service_name, "new service");
    h.expect_text("edit service: new service");

    h.key(KeyCode::Enter);
    for c in "beta".chars() {
        h.key(KeyCode::Char(c));
    }
    h.key(KeyCode::Enter);
    h.key(KeyCode::Down);
    h.key(KeyCode::Enter);
    for c in "echo beta".chars() {
        h.key(KeyCode::Char(c));
    }
    h.key(KeyCode::Enter);
    h.ctrl('s');
    assert!(h.app.service_editor.is_none());
    let saved = tux::config::load(&cfg_path).unwrap();
    assert_eq!(saved.services.len(), 2);
    assert_eq!(saved.services[1].name, "beta");
    assert_eq!(saved.services[1].cmd, "echo beta");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn service_env_editor_edits_dotenv_and_saves() {
    let dir = std::env::temp_dir().join(format!(
        "tux-env-tui-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let svc_dir = dir.join("svc");
    std::fs::create_dir_all(&svc_dir).unwrap();
    std::fs::write(svc_dir.join(".env"), "# comment\nFOO=one\n").unwrap();
    let cfg_path = dir.join("tux.json");
    std::fs::write(
        &cfg_path,
        format!(
            "{{\"session\":\"ed\",\"services\":[{{\"name\":\"alpha\",\"cwd\":\"{}\",\"cmd\":\"sleep 30\"}}]}}",
            svc_dir.display()
        ),
    )
    .unwrap();
    let cfg = tux::config::load(&cfg_path).unwrap();
    let (tx, rx) = mpsc::channel();
    let app = App::new(
        &cfg,
        vec![Some(("@0".into(), "%0".into()))],
        Backend::new(Some("tux-edit-no-server".into())),
        tx,
        None,
    );
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('e'));
    h.ctrl('e');
    assert!(h.app.env_editor.is_some());
    h.expect_text("env vars: alpha").expect_text("FOO=one");
    h.key(KeyCode::Enter);
    h.ctrl('u');
    for c in "FOO=\"two words\"".chars() {
        h.key(KeyCode::Char(c));
    }
    h.key(KeyCode::Enter);
    h.key(KeyCode::Char('a'));
    for c in "BAR=two".chars() {
        h.key(KeyCode::Char(c));
    }
    h.key(KeyCode::Enter);
    h.ctrl('s');
    assert!(h.app.env_editor.is_none());
    assert!(h.app.service_editor.is_some());
    let text = std::fs::read_to_string(svc_dir.join(".env")).unwrap();
    assert!(text.contains("# comment"), "{text}");
    assert!(text.contains("FOO=\"two words\""), "{text}");
    assert!(text.contains("BAR=two"), "{text}");
    h.ctrl('s');
    assert!(h.app.service_editor.is_none());
    let saved = tux::config::load(&cfg_path).unwrap();
    assert!(saved.services[0]
        .env
        .contains(&("FOO".into(), "two words".into())));
    assert!(saved.services[0]
        .env
        .contains(&("BAR".into(), "two".into())));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn service_env_editor_toggles_inline_and_saves_tux_json() {
    let dir = std::env::temp_dir().join(format!(
        "tux-env-inline-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("tux.json");
    std::fs::write(
        &cfg_path,
        r#"{"session":"ed","services":[{"name":"alpha","cwd":".","cmd":"sleep 30","env":{"A":"1"}}]}"#,
    )
    .unwrap();
    let cfg = tux::config::load(&cfg_path).unwrap();
    let (tx, rx) = mpsc::channel();
    let app = App::new(
        &cfg,
        vec![Some(("@0".into(), "%0".into()))],
        Backend::new(Some("tux-edit-no-server".into())),
        tx,
        None,
    );
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('e'));
    h.ctrl('e');
    let env = h.app.env_editor.as_ref().unwrap();
    assert_eq!(env.target, tux::editor::EnvTarget::Inline);
    h.expect_text("inline env").expect_text("A=1");
    h.key(KeyCode::Enter);
    h.ctrl('u');
    for c in "A=updated".chars() {
        h.key(KeyCode::Char(c));
    }
    h.key(KeyCode::Enter);
    h.ctrl('s');
    assert!(h.app.env_editor.is_none());
    let saved = tux::config::load(&cfg_path).unwrap();
    assert_eq!(
        saved.services[0].env,
        vec![("A".to_string(), "updated".to_string())]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn external_config_edit_requests_and_failure_overlay() {
    let dir = std::env::temp_dir().join(format!(
        "tux-ext-tui-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("tux.json");
    let original = "{\"session\":\"ed\",\"services\":[{\"name\":\"alpha\",\"cwd\":\".\",\"cmd\":\"sleep 30\"}]}";
    std::fs::write(&cfg_path, original).unwrap();
    let cfg = tux::config::load(&cfg_path).unwrap();
    let (tx, rx) = mpsc::channel();
    let app = App::new(
        &cfg,
        vec![Some(("@0".into(), "%0".into()))],
        Backend::new(Some(format!("tux-ext-tui-{}", std::process::id()))),
        tx,
        None,
    );
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('E'));
    let request = h.app.edit_request.take().expect("E requests external edit");
    assert!(matches!(request, EditRequest::Open(EditTarget::Config)));

    let session = external_editor::prepare(EditTarget::Config, &cfg_path).unwrap();
    std::fs::write(&session.temp_path, "{ broken").unwrap();
    let ctx = ValidationContext {
        active_profile: None,
        session: Some("ed".into()),
        socket: None,
    };
    let outcome = external_editor::finish(session, &ctx);
    let temp_path = match &outcome {
        EditOutcome::Invalid { session, .. } => session.temp_path.clone(),
        _ => panic!("expected invalid outcome"),
    };
    h.app.apply_external_edit(outcome);
    h.tick();
    assert!(h.app.edit_failure.is_some());
    h.expect_text("edit not saved").expect_text("d discard");

    // Invalid edit leaves the live file untouched and reopens the same temp file.
    h.key(KeyCode::Char('e'));
    assert!(h.app.edit_failure.is_none());
    let request = h.app.edit_request.take().expect("retry request");
    let EditRequest::Retry(session) = request else {
        panic!("expected retry request");
    };
    assert_eq!(session.temp_path, temp_path);
    std::fs::write(&session.temp_path, "{ still broken").unwrap();
    let outcome = external_editor::finish(session, &ctx);
    h.app.apply_external_edit(outcome);
    assert!(h.app.edit_failure.is_some());
    h.key(KeyCode::Char('d'));
    assert!(h.app.edit_failure.is_none());
    assert!(!temp_path.exists());
    assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), original);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn external_edit_saved_refreshes_service_and_env_editors() {
    let dir = std::env::temp_dir().join(format!(
        "tux-ext-save-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let svc_dir = dir.join("svc");
    std::fs::create_dir_all(&svc_dir).unwrap();
    std::fs::write(svc_dir.join(".env"), "FOO=one\n").unwrap();
    let cfg_path = dir.join("tux.json");
    let socket = format!("tux-ext-save-{}", std::process::id());
    std::fs::write(
        &cfg_path,
        format!(
            "{{\"session\":\"ed\",\"socket\":\"{socket}\",\"services\":[{{\"name\":\"alpha\",\"cwd\":\"./svc\",\"cmd\":\"sleep 30\",\"env_file\":\".env\"}}]}}"
        ),
    )
    .unwrap();
    let cfg = tux::config::load(&cfg_path).unwrap();
    let (tx, rx) = mpsc::channel();
    let app = App::new(
        &cfg,
        vec![Some(("@0".into(), "%0".into()))],
        Backend::new(Some(socket.clone())),
        tx,
        None,
    );
    let mut h = Harness::new(app, rx, 100, 30);
    let ctx = ValidationContext {
        active_profile: None,
        session: Some("ed".into()),
        socket: Some(socket.clone()),
    };

    // Env editor Ctrl+O opens the resolved .env file.
    h.key(KeyCode::Char('e'));
    h.ctrl('e');
    assert_eq!(
        h.app.env_editor.as_ref().unwrap().target,
        tux::editor::EnvTarget::File
    );
    h.ctrl('o');
    let request = h.app.edit_request.take().expect("env raw request");
    let EditRequest::Open(EditTarget::EnvFile(path)) = request else {
        panic!("expected env file request");
    };
    assert_eq!(
        path.canonicalize().unwrap(),
        svc_dir.join(".env").canonicalize().unwrap()
    );
    let session = external_editor::prepare(EditTarget::EnvFile(path), &cfg_path).unwrap();
    std::fs::write(&session.temp_path, "FOO=two\nBAR=three\n").unwrap();
    let outcome = external_editor::finish(session, &ctx);
    assert!(matches!(outcome, EditOutcome::Saved { .. }));
    h.app.apply_external_edit(outcome);
    let env = h.app.env_editor.as_ref().expect("env editor refreshed");
    assert_eq!(env.entries().len(), 2);
    assert_eq!(env.entries()[0].value, "two");
    assert_eq!(env.entries()[1].key, "BAR");
    assert!(h.app.status_msg.as_ref().unwrap().0.contains("edit saved"));

    // Service editor Ctrl+O opens tux.json and refreshes fields after reload.
    h.key(KeyCode::Esc);
    assert!(h.app.env_editor.is_none());
    assert!(h.app.service_editor.is_some());
    h.ctrl('o');
    let request = h.app.edit_request.take().expect("config raw request");
    assert!(matches!(request, EditRequest::Open(EditTarget::Config)));
    let session = external_editor::prepare(EditTarget::Config, &cfg_path).unwrap();
    let edited = std::fs::read_to_string(&session.temp_path)
        .unwrap()
        .replace("sleep 30", "echo raw");
    std::fs::write(&session.temp_path, edited).unwrap();
    let outcome = external_editor::finish(session, &ctx);
    assert!(matches!(outcome, EditOutcome::Saved { .. }));
    h.app.apply_external_edit(outcome);
    let ed = h
        .app
        .service_editor
        .as_ref()
        .expect("service editor refreshed");
    let cmd = ed
        .fields
        .iter()
        .find(|f| f.label == "cmd")
        .map(|f| f.value.as_str())
        .unwrap();
    assert_eq!(cmd, "echo raw");
    let _ = Backend::new(Some(socket.clone())).shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn palette_requests_external_config_and_env_edits() {
    let dir = std::env::temp_dir().join(format!(
        "tux-ext-pal-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let svc_dir = dir.join("svc");
    std::fs::create_dir_all(&svc_dir).unwrap();
    std::fs::write(svc_dir.join(".env"), "A=1\n").unwrap();
    let cfg_path = dir.join("tux.json");
    std::fs::write(
        &cfg_path,
        "{\"session\":\"ed\",\"services\":[{\"name\":\"alpha\",\"cwd\":\"./svc\",\"cmd\":\"sleep 30\",\"env_file\":\".env\"}]}",
    )
    .unwrap();
    let cfg = tux::config::load(&cfg_path).unwrap();
    let (tx, rx) = mpsc::channel();
    let app = App::new(
        &cfg,
        vec![Some(("@0".into(), "%0".into()))],
        Backend::new(Some(format!("tux-ext-pal-{}", std::process::id()))),
        tx,
        None,
    );
    let mut h = Harness::new(app, rx, 110, 30);
    h.ctrl('p');
    for c in "edit config in".chars() {
        h.key(KeyCode::Char(c));
    }
    h.key(KeyCode::Enter);
    assert!(matches!(
        h.app.edit_request.take(),
        Some(EditRequest::Open(EditTarget::Config))
    ));
    h.ctrl('p');
    for c in "edit env file".chars() {
        h.key(KeyCode::Char(c));
    }
    h.key(KeyCode::Enter);
    let request = h.app.edit_request.take().expect("env palette request");
    let EditRequest::Open(EditTarget::EnvFile(path)) = request else {
        panic!("expected env file request");
    };
    assert_eq!(
        path.canonicalize().unwrap(),
        svc_dir.join(".env").canonicalize().unwrap()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn workspace_picker_popup_selects_and_cancels() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    let entries = vec![
        WorkspaceEntry {
            path: PathBuf::from("/tmp/a/tux.json"),
            session: "alpha".into(),
            services: 2,
        },
        WorkspaceEntry {
            path: PathBuf::from("/tmp/b/tux.json"),
            session: "beta".into(),
            services: 1,
        },
    ];
    h.app.open_workspace_picker(entries);
    h.tick();
    h.expect_text("workspaces")
        .expect_text("alpha")
        .expect_text("beta");
    h.key(KeyCode::Char('j'));
    assert_eq!(h.app.workspace_picker.as_ref().unwrap().selected, 1);
    h.key(KeyCode::Enter);
    assert!(h.app.workspace_picker.is_none());
    assert_eq!(
        h.app.workspace_request,
        Some(PathBuf::from("/tmp/b/tux.json"))
    );

    // Empty registry still opens the popup with guidance; Esc closes it.
    h.app.open_workspace_picker(vec![]);
    h.tick();
    h.expect_text("no workspaces registered yet")
        .expect_text("run tux in a project");
    h.key(KeyCode::Esc);
    assert!(h.app.workspace_picker.is_none());
}

#[test]
fn slow_stop_notice_appears_after_service_timeout() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.key(KeyCode::Char('x'));
    assert!(matches!(
        h.app.services[0].op,
        tux::state::Op::Stopping { restart: false, .. }
    ));

    h.advance(Duration::from_secs(3));
    h.msg(PollMsg::Panes(vec![obs("alpha", "@0", "%0", false)]));
    assert_eq!(
        h.app.services[0].state,
        ServiceState::Running("node".into())
    );
    h.expect_text("alpha: still running after 3s (limit 2s)");
}

// ---------- Layer 2: scenario + render snapshots ----------

#[test]
fn scenario_navigation_help_modal_and_resize() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.expect_text("alpha").expect_text("beta").snap("initial");

    h.key(KeyCode::Char('j'));
    assert_eq!(h.app.selected, 1);
    h.expect_text("02/03").expect_text("idle");

    h.key(KeyCode::Char('?'));
    assert!(h.app.help_open);
    h.expect_text("Search:").snap("help");

    h.key(KeyCode::Esc);
    assert!(!h.app.help_open);
    assert_eq!(h.app.selected, 1);

    h.key(KeyCode::Tab);
    assert_eq!(h.app.focus, Focus::Preview);
    h.key(KeyCode::PageUp);
    h.expect_text("tab → services")
        .expect_text("following")
        .expect_no_text("scrolled")
        .snap("preview_scrolled");

    h.key(KeyCode::End);
    assert!(h.app.services[1].preview.follow);

    h.key(KeyCode::Char('X'));
    assert_eq!(h.app.mode, Mode::ConfirmKill);
    h.expect_text("Kill session and all services?")
        .expect_text("Kill everything")
        .expect_text("Keep services")
        .snap("confirm_kill");

    h.key(KeyCode::Char('n'));
    assert_eq!(h.app.mode, Mode::Normal);
    h.expect_text("kill cancelled");

    h.resize(40, 10);
    assert_eq!(h.app.term_size, (40, 10));
    assert_eq!(h.app.selected, 1);
    h.expect_text("session demo").snap("narrow");

    h.resize(10, 3);
    assert_eq!(h.app.term_size, (10, 3));
    assert_eq!(h.app.selected, 1);
    h.expect_text("tux");

    h.resize(1, 1);
    assert_eq!(h.app.term_size, (1, 1));
    h.resize(0, 0);
    assert_eq!(h.app.term_size, (0, 0));
    assert_eq!(h.app.selected, 1, "resizing must not lose selection");
}

#[test]
fn scenario_polling_updates_preview_and_status() {
    let cfg = fixture_config();
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(
        &cfg,
        vec![
            Some(("@0".into(), "%0".into())),
            Some(("@1".into(), "%1".into())),
            None,
        ],
        Backend::new(cfg.socket.clone()),
        tx,
        None,
    );
    app.shell_name = "zsh".into();
    let mut h = Harness::new(app, rx, 80, 24);
    h.snap("unknown_initial");

    h.msg(PollMsg::Panes(vec![
        obs("alpha", "@0", "%0", false),
        obs("beta", "@1", "%1", true),
    ]));
    h.msg(capture(
        "%0",
        &["booting", "READY listening on :19000", "GET /health 200"],
    ));
    h.expect_text("READY listening on :19000")
        .snap("running_output");

    h.msg(PollMsg::Error("session exploded".into()));
    h.expect_text("session exploded").snap("error");
}

#[test]
fn help_modal_and_resize_do_not_trigger_global_actions() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);

    h.key(KeyCode::Char('?'));
    h.key(KeyCode::Char('q'));
    assert!(!h.app.quit, "q must only search inside help");
    assert!(h.app.help_open);
    assert_eq!(h.app.help_query, "q");
    h.key(KeyCode::Esc);
    assert!(!h.app.help_open);

    h.key(KeyCode::Char('X'));
    h.mouse(MouseEventKind::ScrollUp, 50, 10);
    assert_eq!(h.app.mode, Mode::ConfirmKill);
    h.key(KeyCode::Char('q'));
    assert_eq!(h.app.mode, Mode::Normal);
    assert!(!h.app.quit, "q in kill prompt must cancel, not quit");
    h.expect_text("kill cancelled");

    h.key(KeyCode::Char('?'));
    h.resize(0, 0);
    assert!(h.app.help_open);
    h.resize(120, 40);
    assert!(h.app.help_open);
    h.key(KeyCode::Esc);
    assert!(!h.app.help_open);
}

#[test]
fn narrow_layout_uses_full_width_output_and_focus_overlay() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 60, 20);
    assert_eq!(ui::sidebar_width(60), 0);
    assert_eq!(h.app.preview_size, (52, 7));
    assert_eq!(h.app.focus, Focus::Sidebar);
    h.expect_text("Esc close").expect_text("gamma");
    h.expect_text("tab output").expect_text("q quit");

    h.key(KeyCode::Tab);
    assert_eq!(h.app.focus, Focus::Preview);
    h.expect_no_text("Esc close").expect_no_text("gamma");
    h.expect_text("live output");
    h.expect_text("tab list")
        .expect_text("j/k scroll")
        .expect_text("q quit");
    let stage = h.term.backend().buffer();
    assert_eq!(stage[(0, 1)].symbol(), "┌");
    assert_eq!(stage[(59, 1)].symbol(), "┐");

    h.key(KeyCode::Tab);
    assert_eq!(h.app.focus, Focus::Sidebar);
    h.expect_text("Esc close");
    h.key(KeyCode::Esc);
    assert_eq!(h.app.focus, Focus::Preview);
    h.expect_no_text("Esc close");
}

#[test]
fn narrow_overlay_mouse_selects_and_outside_click_closes() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 60, 20);
    h.mouse(MouseEventKind::Down(MouseButton::Left), 5, 6);
    assert_eq!(h.app.selected, 1);
    assert_eq!(h.app.focus, Focus::Sidebar);
    h.mouse(MouseEventKind::Down(MouseButton::Left), 50, 10);
    assert_eq!(h.app.selected, 1);
    assert_eq!(h.app.focus, Focus::Preview);
}

#[test]
fn capture_preserves_unfollowed_scroll_and_ignores_unknown_pane() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    let vp = h.app.preview_size.1.max(1) as usize;

    h.key(KeyCode::Tab);
    h.key(KeyCode::PageUp);
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, vp);
    assert!(!h.app.services[0].preview.follow);

    let long = vec!["new line"; 40];
    h.msg(capture("%0", &long));
    assert_eq!(h.app.services[0].preview.lines, 40);
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, vp + 10);
    assert_eq!(h.app.services[0].preview.new_lines, 10);
    assert!(!h.app.services[0].preview.follow);
    h.expect_text("10 new ↓");

    let short = vec!["tiny"; 10];
    h.msg(capture("%0", &short));
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, 0);
    assert_eq!(h.app.services[0].preview.new_lines, 0);
    assert!(!h.app.services[0].preview.follow);

    h.key(KeyCode::End);
    assert!(h.app.services[0].preview.follow);
    h.msg(capture("%0", &long));
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, 0);

    let lines_before = h.app.services[0].preview.lines;
    h.msg(capture("%999", &["wrong pane"]));
    assert_eq!(h.app.services[0].preview.lines, lines_before);
    h.expect_no_text("wrong pane");
}

#[test]
fn capped_preview_keeps_scroll_pinned_and_counts_new_lines() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    let vp = h.app.preview_size.1.max(1) as usize;
    let old: Vec<String> = (1..=500).map(|i| format!("line {i:03}")).collect();
    let old_refs: Vec<&str> = old.iter().map(String::as_str).collect();
    h.msg(capture("%0", &old_refs));
    assert_eq!(h.app.services[0].preview.lines, 500);

    h.key(KeyCode::Tab);
    h.key(KeyCode::PageUp);
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, vp);
    let new: Vec<String> = (11..=510).map(|i| format!("line {i:03}")).collect();
    let new_refs: Vec<&str> = new.iter().map(String::as_str).collect();
    h.msg(capture("%0", &new_refs));
    assert_eq!(h.app.services[0].preview.lines, 500);
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, vp + 10);
    assert_eq!(h.app.services[0].preview.new_lines, 10);
    h.expect_text("10 new ↓");
    assert!(
        h.screen().contains("line 479"),
        "pinned viewport should stay on the same lines\n{}",
        h.screen()
    );

    let target = 6usize;
    while h.app.services[0].preview.scroll_from_bottom > target {
        h.key(KeyCode::Char('j'));
    }
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, target);
    assert_eq!(h.app.services[0].preview.new_lines, target);
    h.expect_text("6 new ↓");
    h.key(KeyCode::Char('k'));
    assert_eq!(h.app.services[0].preview.new_lines, target);
    h.expect_text("6 new ↓");

    h.key(KeyCode::End);
    assert!(h.app.services[0].preview.follow);
    assert_eq!(h.app.services[0].preview.new_lines, 0);
    h.expect_text("following");
}

#[test]
fn capped_identical_lines_count_through_history_delta() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    let vp = h.app.preview_size.1.max(1) as usize;
    let same = vec!["same line"; 500];
    h.msg(capture("%0", &same));
    assert_eq!(h.app.services[0].preview.lines, 500);

    h.key(KeyCode::Tab);
    h.key(KeyCode::PageUp);
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, vp);

    h.msg(capture_meta("%0", &same, 10));
    assert_eq!(h.app.services[0].preview.lines, 500);
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, vp + 10);
    assert_eq!(h.app.services[0].preview.new_lines, 10);
    h.expect_text("10 new ↓");

    h.key(KeyCode::End);
    assert!(h.app.services[0].preview.follow);
    assert_eq!(h.app.services[0].preview.new_lines, 0);
}

#[test]
fn scrolling_short_output_does_not_leave_follow() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.key(KeyCode::Char('2'));
    h.key(KeyCode::Tab);
    assert_eq!(h.app.focus, Focus::Preview);
    assert_eq!(h.app.services[1].preview.lines, 5);
    h.expect_text("following");

    h.key(KeyCode::PageUp);
    assert!(h.app.services[1].preview.follow);
    assert_eq!(h.app.services[1].preview.scroll_from_bottom, 0);
    h.expect_text("following").expect_no_text("scrolled");

    h.key(KeyCode::Home);
    assert!(h.app.services[1].preview.follow);
    assert_eq!(h.app.services[1].preview.scroll_from_bottom, 0);
    h.expect_text("following").expect_no_text("scrolled");

    h.ctrl('b');
    assert!(h.app.services[1].preview.follow);
    assert_eq!(h.app.services[1].preview.scroll_from_bottom, 0);
}

#[test]
fn narrow_footer_keeps_critical_hints_with_long_session() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 60, 20);
    h.app.session = "long-session-name".into();
    h.tick();
    h.expect_text("tab output")
        .expect_text("? help")
        .expect_text("q quit");
    h.key(KeyCode::Tab);
    h.expect_text("tab list")
        .expect_text("? help")
        .expect_text("q quit");
}

#[test]
fn alt_q_is_ignored_in_interactive_preview() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.key(KeyCode::Tab);
    h.key(KeyCode::Enter);
    assert!(h.app.interactive);
    h.app.status_msg = None;
    h.alt('q');
    assert!(
        h.app.interactive,
        "fast Esc+q/Alt+q must not close interactive"
    );
    assert!(!h.app.quit, "Alt+q must not quit TUI");
    assert!(
        h.app.status_msg.is_none(),
        "Alt+q must be ignored, not typed into the pane"
    );
}

#[test]
fn q_in_interactive_preview_is_typed_not_quit() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.key(KeyCode::Tab);
    h.key(KeyCode::Enter);
    assert!(h.app.interactive);
    h.key(KeyCode::Char('q'));
    assert!(h.app.interactive, "q must stay inside interactive preview");
    assert!(!h.app.quit, "q must not quit TUI in interactive preview");
}

#[test]
fn interactive_ctrl_q_exits_and_alt_out_of_range_is_ignored() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.key(KeyCode::Tab);
    h.key(KeyCode::Enter);
    assert!(h.app.interactive);

    h.alt('9');
    assert_eq!(h.app.selected, 0);
    assert!(h.app.interactive);

    h.ctrl('q');
    assert!(!h.app.interactive);
    assert!(!h.app.quit);
    h.expect_text("interactive preview closed");
}

#[test]
fn unicode_long_text_and_tiny_resizes_render_without_panic() {
    let (mut app, rx) = fixture_app();
    app.services[0].cfg.name = "very-long-service-name-that-must-truncate".into();
    app.services[0].preview = Preview {
        text: Text::from(vec![
            Line::from("启动 🚀 服务 中文宽字符对齐测试"),
            Line::from("x".repeat(300)),
            Line::from("emoji 👩‍💻 and combining e\u{0301}"),
        ]),
        lines: 3,
        scroll_from_bottom: 0,
        follow: true,
        new_lines: 0,
    };
    let mut h = Harness::new(app, rx, 80, 24);
    for (w, ht) in [(80, 24), (40, 10), (10, 3), (1, 1), (0, 0), (120, 40)] {
        h.resize(w, ht);
        assert_eq!(h.app.selected, 0);
        assert!(h.app.services[0].preview.scroll_from_bottom == 0);
    }
}

#[test]
fn modified_char_keys_do_not_trigger_actions_or_kill() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.app.status_msg = None;
    for key in [
        (KeyCode::Char('q'), KeyModifiers::ALT),
        (KeyCode::Char('q'), KeyModifiers::CONTROL),
        (KeyCode::Char('s'), KeyModifiers::ALT),
        (KeyCode::Char('x'), KeyModifiers::CONTROL),
        (KeyCode::Char('r'), KeyModifiers::ALT),
        (KeyCode::Char('X'), KeyModifiers::CONTROL),
        (KeyCode::Char('1'), KeyModifiers::ALT),
        (KeyCode::Char('?'), KeyModifiers::ALT),
        (
            KeyCode::Char('c'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ),
        (KeyCode::Down, KeyModifiers::ALT),
        (KeyCode::Up, KeyModifiers::CONTROL),
        (KeyCode::PageUp, KeyModifiers::CONTROL),
        (KeyCode::PageDown, KeyModifiers::ALT),
        (KeyCode::Home, KeyModifiers::ALT),
        (KeyCode::End, KeyModifiers::CONTROL),
        (KeyCode::Tab, KeyModifiers::CONTROL),
        (KeyCode::BackTab, KeyModifiers::ALT),
    ] {
        h.send(Ev::Key(key.0, key.1));
        assert!(!h.app.quit, "{key:?} must not quit");
        assert_eq!(
            h.app.mode,
            Mode::Normal,
            "{key:?} must not open kill prompt"
        );
        assert_eq!(h.app.selected, 0, "{key:?} must not change selection");
        assert_eq!(h.app.focus, Focus::Sidebar, "{key:?} must not switch focus");
        assert_eq!(h.app.services[0].op, Op::None, "{key:?} must not act");
        assert_eq!(
            h.app.services[0].preview.scroll_from_bottom, 0,
            "{key:?} must not scroll"
        );
        assert!(h.app.status_msg.is_none(), "{key:?} must be ignored");
    }
    h.key(KeyCode::Tab);
    assert_eq!(h.app.focus, Focus::Preview);
    h.send(Ev::Key(KeyCode::Esc, KeyModifiers::ALT));
    assert_eq!(h.app.focus, Focus::Preview, "Alt+Esc must not leave output");
    h.key(KeyCode::Esc);
    assert_eq!(h.app.focus, Focus::Sidebar);

    h.key(KeyCode::Char('X'));
    assert_eq!(h.app.mode, Mode::ConfirmKill);
    h.alt('y');
    assert_eq!(h.app.mode, Mode::Normal);
    assert!(!h.app.quit, "Alt+y must not kill the session");
    h.expect_text("kill cancelled");
}

#[test]
fn resize_marks_dirty_even_when_preview_size_is_unchanged() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.resize(0, 0);
    assert_eq!(h.app.preview_size, ui::preview_inner_size(0, 0));
    h.app.dirty = false;
    h.resize(1, 1);
    assert_eq!(h.app.term_size, (1, 1));
    assert_eq!(h.app.preview_size, ui::preview_inner_size(1, 1));
    assert!(h.app.dirty, "term_size change must mark UI dirty");
}

#[test]
fn slow_stopping_visuals_follow_injected_clock() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.app.services[0].op = Op::Stopping {
        since: h.now,
        restart: false,
    };
    h.tick();
    h.expect_text("stopping");
    h.expect_no_text("[node] !");

    h.advance(Duration::from_secs(3));
    h.tick();
    h.expect_text("◐");
    h.expect_text("[node] !");
    h.expect_text("slow stop")
        .expect_text("still running after 3s")
        .expect_text("x/r Ctrl+C");
}

#[test]
fn actionline_tracks_focus_and_typing_prompt() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    h.expect_text("enter type")
        .expect_text("restart")
        .expect_text("stop")
        .expect_text("enter types into output");
    // idle service offers start, not stop
    h.key(KeyCode::Char('2'));
    h.expect_text("enter types into output · s start")
        .expect_no_text("r restart · x stop");
    // missing service only offers recreating the window
    h.key(KeyCode::Char('3'));
    h.expect_text("s start")
        .expect_no_text("r restart · x stop");
    h.key(KeyCode::Char('1'));
    h.key(KeyCode::Tab);
    h.expect_text("enter type")
        .expect_text("r restart · x stop")
        .expect_text("enter types into output");
    h.key(KeyCode::Enter);
    assert!(h.app.interactive);
    h.expect_text("typing")
        .expect_text("alpha › ▌")
        .expect_text("keys go to pane");
    h.key(KeyCode::Esc);
    h.expect_no_text("keys go to pane");
}

#[test]
fn interactive_mouse_sidebar_click_exits_and_selects() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.key(KeyCode::Tab);
    h.key(KeyCode::Enter);
    assert!(h.app.interactive);
    assert_eq!(h.app.focus, Focus::Preview);

    h.mouse(MouseEventKind::Down(MouseButton::Left), 5, 5);
    assert!(!h.app.interactive);
    assert_eq!(h.app.focus, Focus::Sidebar);
    assert_eq!(h.app.selected, 1);

    h.key(KeyCode::Enter);
    assert!(h.app.interactive);
    assert_eq!(h.app.focus, Focus::Preview);
    h.expect_text("beta › ▌");
}

#[test]
fn capture_error_renders_footer_without_state_change_and_recovers() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.msg(PollMsg::CaptureError("preview capture failed: boom".into()));
    h.expect_text("preview capture failed: boom");
    assert_eq!(
        h.app.services[0].state,
        ServiceState::Running("node".into())
    );
    assert_eq!(h.app.services[0].ids, Some(("@0".into(), "%0".into())));
    h.expect_no_text("Can't reach session.");

    h.msg(capture("%0", &["old", "recovered"]));
    h.expect_text("recovered");
    assert_eq!(h.app.services[0].preview.lines, 2);
    h.advance(Duration::from_secs(4));
    h.tick();
    h.expect_no_text("preview capture failed: boom");
    h.expect_text("enter type");
}

#[test]
fn poll_error_during_stopping_shows_unknown_not_stopping() {
    let (mut app, rx) = fixture_app();
    app.services[0].op = Op::Stopping {
        since: Instant::now(),
        restart: true,
    };
    let mut h = Harness::new(app, rx, 80, 24);
    h.expect_text("stopping");
    h.msg(PollMsg::Error("session gone".into()));
    assert_eq!(h.app.services[0].state, ServiceState::Unknown);
    h.expect_no_text("stopping");
    h.expect_text("unknown");
    h.expect_text("Can't reach session.");
}

#[test]
fn random_cycles_keep_invariants_and_render() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    let mut seed: u64 = 0x5eed_1234_abcd_ef01;
    let mut next = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 33) as u32
    };
    let keys = [
        KeyCode::Char('j'),
        KeyCode::Char('k'),
        KeyCode::Down,
        KeyCode::Up,
        KeyCode::Tab,
        KeyCode::BackTab,
        KeyCode::Esc,
        KeyCode::Char('?'),
        KeyCode::Char('1'),
        KeyCode::Char('2'),
        KeyCode::Char('3'),
        KeyCode::Char('9'),
        KeyCode::PageUp,
        KeyCode::PageDown,
        KeyCode::Home,
        KeyCode::End,
        KeyCode::Char('X'),
        KeyCode::Char('n'),
        KeyCode::Char('y'),
    ];

    for _ in 0..250 {
        let vp = h.app.preview_size.1.max(1) as usize;
        match next() % 10 {
            0..=4 => {
                let code = keys[(next() as usize) % keys.len()];
                h.key(code);
            }
            5 => {
                let w = (next() % 121) as u16;
                let hi = (next() % 41) as u16;
                h.resize(w, hi);
            }
            6 => {
                let kind = match next() % 3 {
                    0 => MouseEventKind::Down(MouseButton::Left),
                    1 => MouseEventKind::ScrollUp,
                    _ => MouseEventKind::ScrollDown,
                };
                let col = (next() % 100) as u16;
                let row = (next() % 30) as u16;
                h.mouse(kind, col, row);
            }
            7 => {
                if next() % 2 == 0 {
                    h.msg(PollMsg::Panes(vec![
                        obs("alpha", "@0", "%0", next() % 2 == 0),
                        obs("beta", "@1", "%1", next() % 2 == 0),
                    ]));
                } else {
                    h.msg(PollMsg::Panes(vec![]));
                }
            }
            8 => {
                h.msg(capture("%0", &["one", "two", "three"]));
            }
            _ => {
                if next() % 4 == 0 {
                    h.advance(Duration::from_millis(700));
                    h.tick();
                } else {
                    h.msg(PollMsg::Error("boom".into()));
                }
            }
        }
        assert!(h.app.selected < h.app.services.len(), "cycle {}", h.cycle);
        for s in &h.app.services {
            assert!(
                s.preview.scroll_from_bottom <= max_scroll(s.preview.lines, vp),
                "cycle {}: scroll {} > max_scroll({}, {})",
                h.cycle,
                s.preview.scroll_from_bottom,
                s.preview.lines,
                vp
            );
        }
    }
}

fn temp_road_config(tag: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "tux-road-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("tux.json");
    std::fs::write(
        &cfg_path,
        r#"{"session":"road","theme":"auto","services":[{"name":"alpha","cwd":"/tmp","cmd":"sleep 30"},{"name":"beta","cwd":"/tmp","cmd":"sleep 30"}]}"#,
    )
    .unwrap();
    (dir, cfg_path)
}

fn app_from_path(cfg_path: &Path) -> (App, Receiver<PollCmd>) {
    let cfg = tux::config::load(cfg_path).unwrap();
    let (tx, rx) = mpsc::channel();
    let app = App::new(
        &cfg,
        vec![
            Some(("@0".into(), "%0".into())),
            Some(("@1".into(), "%1".into())),
        ],
        Backend::new(Some("tux-road-no-server".into())),
        tx,
        None,
    );
    (app, rx)
}

#[test]
fn details_overlay_profile_badge_and_all_blockers() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    h.app.active_profile = Some("dev".into());
    h.app.services[1].cfg.groups = vec!["backend".into()];
    h.app.services[1].cfg.depends_on = vec!["gamma".into(), "nope".into()];
    h.app.services[1].cfg.url = Some("http://localhost:9999".into());
    h.key(KeyCode::Char('2'));
    h.tick();
    h.expect_text("profile dev")
        .expect_text("▾ backend")
        .expect_text("waiting for gamma, nope");

    h.key(KeyCode::Char('i'));
    assert!(h.app.details_open);
    h.expect_text("service: beta")
        .expect_text("depends_on")
        .expect_text("gamma ○ unmet, nope ○ unmet")
        .expect_text("http://localhost:9999");
    h.key(KeyCode::Esc);
    assert!(!h.app.details_open);
    h.expect_no_text("service: beta");
}

#[test]
fn details_shows_restart_policy_attempts_and_pending() {
    let (mut app, rx) = fixture_app();
    app.services[1].cfg.restart = tux::config::RestartPolicy::OnFailure;
    app.services[1].cfg.restart_delay_ms = 250;
    app.services[1].cfg.restart_reset_secs = 45;
    app.services[1].cfg.restart_max = 3;
    app.services[1].restart_attempts = 2;
    app.services[1].restart_pending =
        Some(std::time::Instant::now() + std::time::Duration::from_secs(5));
    app.services[0].cfg.port = Some(18081);
    app.services[0].port_ready = Some(false);
    app.services[0].running_since =
        Some(std::time::Instant::now() - std::time::Duration::from_secs(65));
    app.services[1].cfg.port = Some(18080);
    app.services[1].cfg.health_path = Some("/ready".into());
    app.services[1].cfg.health_timeout_ms = 1800;
    app.services[1].cfg.health_expect = Some("status=up".into());
    app.services[1].cfg.wait_for_ready = true;
    app.services[1].cfg.ready_timeout_secs = 20;
    app.services[1].cfg.depends_on = vec!["alpha".into()];
    app.pending_starts.push(tux::app::PendingStart {
        service: "beta".into(),
        waiting_on: "alpha".into(),
        deadline: std::time::Instant::now() + std::time::Duration::from_secs(20),
        seen_running: false,
    });
    let mut h = Harness::new(app, rx, 120, 50);
    h.tick();
    h.key(KeyCode::Char('i'));
    h.expect_text("uptime").expect_text("1m 5s");
    h.key(KeyCode::Esc);
    h.key(KeyCode::Char('2'));
    h.tick();
    h.key(KeyCode::Char('i'));
    h.expect_text("on-failure · delay 250ms · reset 45s")
        .expect_text("attempts 2/3")
        .expect_text("pending")
        .expect_text("GET /ready · 1800ms")
        .expect_text("expect \"status=up\"")
        .expect_text("waiting for alpha · timeout 20s");
    h.key(KeyCode::Esc);
}

#[test]
fn messages_overlay_keeps_pinned_errors_until_dismissed() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);
    h.msg(PollMsg::CaptureError("preview capture failed: boom".into()));
    h.advance(Duration::from_secs(5));
    h.tick();
    h.expect_text("preview capture failed: boom");
    assert!(h.app.status_pinned);

    h.key(KeyCode::Char('m'));
    assert!(h.app.messages_open);
    h.expect_text("messages (")
        .expect_text("preview capture failed: boom");
    h.key(KeyCode::Esc);
    assert!(!h.app.messages_open);
    h.key(KeyCode::Esc);
    assert!(h.app.status_msg.is_none());
    assert!(!h.app.status_pinned);

    h.key(KeyCode::Char('y'));
    h.expect_text("copied 17 lines");
    h.advance(Duration::from_secs(4));
    h.tick();
    assert!(h.app.status_msg.is_none());
}

#[test]
fn short_terminal_collapses_hero_and_keeps_console() {
    assert_eq!(ui::hero_height(24), 3);
    assert_eq!(ui::hero_height(14), 1);
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.resize(60, 14);
    h.key(KeyCode::Tab);
    assert_eq!(h.app.focus, Focus::Preview);
    h.expect_text("output")
        .expect_text("line 30")
        .expect_text("alpha")
        .expect_no_text("cmd ");
}

#[test]
fn z_zooms_output_and_restores_rail() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    let normal_cols = h.app.preview_size.0;
    h.expect_text("tab → output");
    h.key(KeyCode::Char('z'));
    assert!(h.app.zoom);
    assert!(h.app.preview_size.0 > normal_cols);
    h.expect_no_text("tab → output");
    h.key(KeyCode::Char('l'));
    let zoomed_cols = h.app.preview_size.0;
    h.key(KeyCode::Char('z'));
    assert!(!h.app.zoom);
    assert!(h.app.preview_size.0 < zoomed_cols);
    h.expect_text("tab → services");
}

#[test]
fn theme_picker_previews_saves_and_cancels() {
    let (dir, cfg_path) = temp_road_config("theme");
    let (app, rx) = app_from_path(&cfg_path);
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('t'));
    assert!(h.app.theme_picker.is_some());
    h.expect_text("theme").expect_text("preview · Enter save");
    let before = h.app.theme;
    h.key(KeyCode::Right);
    assert_ne!(h.app.theme, before);
    h.key(KeyCode::Esc);
    assert_eq!(h.app.theme, before);
    assert!(h.app.theme_picker.is_none());

    h.key(KeyCode::Char('t'));
    h.key(KeyCode::Right);
    let chosen = h.app.theme;
    h.key(KeyCode::Enter);
    assert_eq!(h.app.theme, chosen);
    assert!(h.app.theme_override);
    let snap_path = tux::snapshot::path_for(&cfg_path);
    let snap = tux::snapshot::load(&snap_path).expect("snapshot saved");
    assert_eq!(snap.theme, chosen.label());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn theme_picker_scrolls_to_last_premade_theme_and_saves() {
    let (dir, cfg_path) = temp_road_config("theme-preset");
    let (app, rx) = app_from_path(&cfg_path);
    let mut h = Harness::new(app, rx, 80, 24);
    h.key(KeyCode::Char('t'));
    h.expect_text("auto");
    h.key(KeyCode::Left);
    assert_eq!(h.app.theme, tux::config::Theme::Catppuccin);
    h.expect_text("catppuccin");
    h.key(KeyCode::Enter);
    assert_eq!(h.app.theme, tux::config::Theme::Catppuccin);
    let snap_path = tux::snapshot::path_for(&cfg_path);
    let snap = tux::snapshot::load(&snap_path).expect("snapshot saved");
    assert_eq!(snap.theme, "catppuccin");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn premade_theme_recolors_slots_and_theme_file_wins() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.app.theme = tux::config::Theme::Dracula;
    h.tick();
    let has_fg = |h: &Harness, color: Color| {
        let buf = h.term.backend().buffer();
        (0..80).any(|x| (0..24).any(|y| buf[(x, y)].style().fg == Some(color)))
    };
    assert!(has_fg(&h, Color::LightCyan));
    assert!(!has_fg(&h, Color::Cyan));

    let dir = std::env::temp_dir().join(format!(
        "tux-road-theme-preset-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("theme.json"), r#"{"lightcyan":"magenta"}"#).unwrap();
    let cfg_path = dir.join("tux.json");
    std::fs::write(
        &cfg_path,
        r#"{"session":"tp","theme":"dracula","theme_file":"theme.json","services":[{"name":"alpha","cwd":"/tmp","cmd":"sleep 30"}]}"#,
    )
    .unwrap();
    let (app, rx) = app_from_path(&cfg_path);
    let h = Harness::new(app, rx, 80, 24);
    assert_eq!(h.app.theme, tux::config::Theme::Dracula);
    assert!(has_fg(&h, Color::Magenta));
    assert!(!has_fg(&h, Color::LightCyan));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn global_search_finds_matches_across_services_and_jumps() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);
    h.msg(capture("%1", &["boot", "needle here", "done"]));
    h.key(KeyCode::Char('S'));
    assert!(h.app.global_search.is_some());
    for c in "needle".chars() {
        h.key(KeyCode::Char(c));
    }
    h.expect_text("beta:2").expect_text("needle here");
    h.key(KeyCode::Enter);
    assert!(h.app.global_search.is_none());
    assert_eq!(h.app.selected, 1);
    assert_eq!(h.app.search_query, "needle");
    assert_eq!(h.app.search_line, Some(1));
}

#[test]
fn unseen_activity_marks_rail_and_clears_on_select() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);
    h.msg(capture("%1", &["1", "2", "3", "4", "5", "6"]));
    assert_eq!(h.app.services[1].unseen, 1);
    h.expect_text("•");
    h.key(KeyCode::Char('2'));
    assert_eq!(h.app.services[1].unseen, 0);
}

#[test]
fn keymap_editor_rebinds_and_persists() {
    let (dir, cfg_path) = temp_road_config("keys");
    let (app, rx) = app_from_path(&cfg_path);
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('K'));
    assert!(h.app.keymap_editor.is_some());
    h.expect_text("key bindings").expect_text("quit");
    h.key(KeyCode::Enter);
    h.key(KeyCode::Char('w'));
    assert_eq!(h.app.keymap.quit(), 'w');
    assert!(!h.app.keymap_editor.as_ref().unwrap().capturing);
    let text = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(text.contains("\"quit\": \"w\""), "{text}");

    h.key(KeyCode::Enter);
    h.key(KeyCode::Char('j'));
    assert_eq!(h.app.keymap.quit(), 'w');
    h.expect_text("conflict");
    h.key(KeyCode::Esc);
    h.key(KeyCode::Esc);
    assert!(h.app.keymap_editor.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn paste_is_ignored_outside_typing_and_reports_send_failure_in_typing() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.app.status_msg = None;
    h.app.handle_paste("hello".into());
    assert!(h.app.status_msg.is_none());
    h.key(KeyCode::Enter);
    assert!(h.app.interactive);
    h.app.handle_paste("hello".into());
    let msg = h
        .app
        .status_msg
        .as_ref()
        .map(|(m, _)| m.clone())
        .unwrap_or_default();
    assert!(msg.contains("paste failed"), "{msg}");
}

#[test]
fn service_editor_shows_inline_validation_and_field_help() {
    let (dir, cfg_path) = temp_road_config("editor");
    let (app, rx) = app_from_path(&cfg_path);
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('e'));
    assert!(h.app.service_editor.is_some());
    h.expect_text("name:").expect_text("unique name");
    h.app.service_editor.as_mut().unwrap().fields[0].value = "bad name!".into();
    h.ctrl('s');
    assert!(h.app.service_editor.is_some());
    assert!(h.app.service_editor.as_ref().unwrap().error.is_some());
    h.expect_text("✕");
    h.key(KeyCode::Esc);
    assert!(h.app.service_editor.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bulk_confirmation_can_be_cancelled() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);
    h.ctrl('p');
    for c in "stop all".chars() {
        h.key(KeyCode::Char(c));
    }
    h.key(KeyCode::Enter);
    assert_eq!(h.app.mode, Mode::ConfirmBulk);
    h.expect_text("stop all services").expect_text("esc cancel");
    h.key(KeyCode::Esc);
    assert_eq!(h.app.mode, Mode::Normal);
    assert_eq!(h.app.services[0].op, Op::None);
    h.expect_text("bulk action cancelled");
}

#[test]
fn split_stage_shows_selected_and_next_service() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 140, 30);
    let normal_cols = h.app.preview_size.0;
    h.key(KeyCode::Char('\\'));
    assert!(h.app.split);
    assert!(h.app.preview_size.0 < normal_cols);
    h.expect_text(" beta ").expect_text("live output");
    h.key(KeyCode::Char('\\'));
    assert!(!h.app.split);
    assert_eq!(h.app.preview_size.0, normal_cols);
    h.expect_text("live output");
}

#[test]
fn overview_grid_navigates_and_selects_service() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('g'));
    assert!(h.app.overview.is_some());
    h.expect_text("overview (3 services)")
        .expect_text("alpha")
        .expect_text("beta")
        .expect_text("gamma");
    h.key(KeyCode::Down);
    assert_eq!(h.app.overview, Some(1));
    h.key(KeyCode::Enter);
    assert!(h.app.overview.is_none());
    assert_eq!(h.app.selected, 1);
}

#[test]
fn dependency_graph_overlay_orders_navigates_jumps_and_helps() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);
    h.app.services[0].cfg.depends_on = vec!["gamma".into()];
    h.app.services[1].cfg.depends_on = vec!["alpha".into()];
    h.app.services[2].cfg.groups = vec!["backend".into()];
    h.app.services[2].cfg.port = Some(8080);
    h.app.services[2].port_ready = Some(true);
    h.app.services[2].state = ServiceState::Running("api".into());
    h.app.services[2].last_command = "api".into();
    h.app.services[2].unseen = 2;
    h.tick();
    h.key(KeyCode::Char('G'));
    assert!(h.app.graph_open);
    assert_eq!(h.app.graph_order(), vec![2, 0, 1]);
    assert_eq!(h.app.graph_rows(), vec![(2, 0), (0, 1), (1, 2)]);
    h.expect_text("dependency graph (3 services)")
        .expect_text(":8080 ready")
        .expect_text("groups: backend")
        .expect_text("deps: gamma")
        .expect_text("deps: alpha")
        .expect_text("└─");
    h.snap("viz_dependency_graph");
    assert_eq!(h.app.graph_selected, 1);
    h.key(KeyCode::Char('j'));
    assert_eq!(h.app.graph_selected, 2);
    h.key(KeyCode::Char('k'));
    assert_eq!(h.app.graph_selected, 1);
    h.key(KeyCode::End);
    assert_eq!(h.app.graph_selected, 2);
    h.key(KeyCode::PageUp);
    assert_eq!(h.app.graph_selected, 0);
    h.key(KeyCode::Char('?'));
    assert!(h.app.help_open);
    assert_eq!(h.app.help_context.as_deref(), Some("graph"));
    h.expect_text("This screen: dependency graph");
    h.key(KeyCode::Esc);
    assert!(!h.app.help_open);
    assert!(h.app.graph_open);
    h.key(KeyCode::End);
    h.key(KeyCode::Enter);
    assert!(!h.app.graph_open);
    assert_eq!(h.app.selected, 1);
    h.key(KeyCode::Char('G'));
    assert!(h.app.graph_open);
    h.key(KeyCode::Char('q'));
    assert!(!h.app.graph_open);
}

#[test]
fn dependency_aware_tui_start_and_stop_actions() {
    let (app, rx) = recording_fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);
    for svc in &mut h.app.services {
        svc.state = ServiceState::Idle;
    }
    h.app.services[1].cfg.depends_on = vec!["alpha".into()];
    h.app.services[2].cfg.depends_on = vec!["beta".into()];
    h.app.services[2].ids = Some(("@2".into(), "%2".into()));
    h.app.selected = 2;

    h.key(KeyCode::Char('A'));
    assert_eq!(
        h.app.status_msg.as_ref().map(|(m, _)| m.as_str()),
        Some("start gamma + deps: alpha, beta, gamma")
    );
    let starts = h
        .app
        .backend
        .recorded()
        .iter()
        .filter(|r| r.contains("StartService"))
        .count();
    assert_eq!(starts, 3);
    h.expect_text("start gamma + deps: alpha, beta, gamma");

    for svc in &mut h.app.services {
        svc.state = ServiceState::Running("node".into());
    }
    h.app.selected = 0;
    h.key(KeyCode::Char('D'));
    assert_eq!(
        h.app.status_msg.as_ref().map(|(m, _)| m.as_str()),
        Some("stop alpha + dependents: 3 services (alpha, beta, gamma)")
    );
    let rec = h.app.backend.recorded();
    let gamma = rec
        .iter()
        .position(|r| r.contains("send_key:%2:C-c"))
        .expect("gamma ctrl-c");
    let beta = rec
        .iter()
        .position(|r| r.contains("send_key:%1:C-c"))
        .expect("beta ctrl-c");
    let alpha = rec
        .iter()
        .position(|r| r.contains("send_key:%0:C-c"))
        .expect("alpha ctrl-c");
    assert!(gamma < beta && beta < alpha, "{rec:?}");

    h.key(KeyCode::Char('?'));
    assert!(h.app.help_open);
    assert!(h.app.help_context.is_none());
    h.key(KeyCode::Esc);
    assert!(!h.app.help_open);
}

#[test]
fn group_collapse_hides_rows_and_header_click_expands() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);
    h.app.services[0].cfg.groups = vec!["backend".into()];
    h.app.services[1].cfg.groups = vec!["backend".into()];
    h.app.services[2].cfg.groups = vec!["ops".into()];
    h.tick();
    h.expect_text("▾ backend").expect_text("01 ● alpha");
    h.key(KeyCode::Char('c'));
    assert!(h.app.collapsed_groups.contains("backend"));
    assert_eq!(h.app.selected, 2);
    h.expect_text("▸ backend · 2").expect_no_text("01 ● alpha");
    // list starts at row 4: header backend is row 4, gamma row 5.
    h.mouse(MouseEventKind::Down(MouseButton::Left), 5, 4);
    assert!(!h.app.collapsed_groups.contains("backend"));
    h.expect_text("▾ backend");
}

#[test]
fn severity_rules_tint_lines_and_jump_between_matches() {
    let dir = std::env::temp_dir().join(format!(
        "tux-road-sev-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("tux.json");
    std::fs::write(
        &cfg_path,
        r#"{"session":"sev","severity":[{"level":"error","pattern":"error\\s+\\d+"},{"level":"warn","pattern":"warn"}],"services":[{"name":"alpha","cwd":"/tmp","cmd":"sleep 30"},{"name":"beta","cwd":"/tmp","cmd":"sleep 30"}]}"#,
    )
    .unwrap();
    let (mut app, rx) = app_from_path(&cfg_path);
    app.services[0].state = ServiceState::Running("node".into());
    app.services[0].last_command = "node".into();
    let mut h = Harness::new(app, rx, 100, 30);
    assert_eq!(h.app.severity.len(), 2);
    let mut lines: Vec<String> = (0..40).map(|i| format!("info line {i}")).collect();
    lines[25] = "ERROR 42 broke".into();
    lines[5] = "ERROR 7 broke".into();
    lines[10] = "warn slow".into();
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    h.msg(capture("%0", &refs));
    let (x, y) = preview_cell_for(&h, 25, 0);
    let cell = h.term.backend().buffer()[(x, y)].clone();
    assert_eq!(cell.style().fg, Some(Color::Red));
    assert!(cell.style().add_modifier.contains(Modifier::BOLD));
    assert_eq!(h.app.services[0].preview.scroll_from_bottom, 0);
    h.key(KeyCode::Char('>'));
    assert!(h.app.services[0].preview.scroll_from_bottom > 0);
    h.expect_text("severity match");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn theme_file_overrides_named_ansi_slots() {
    let dir = std::env::temp_dir().join(format!(
        "tux-road-theme-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let theme_path = dir.join("theme.json");
    std::fs::write(&theme_path, r#"{"cyan":"magenta"}"#).unwrap();
    let cfg_path = dir.join("tux.json");
    std::fs::write(
        &cfg_path,
        r#"{"session":"th","theme_file":"theme.json","services":[{"name":"alpha","cwd":"/tmp","cmd":"sleep 30"}]}"#,
    )
    .unwrap();
    let (app, rx) = app_from_path(&cfg_path);
    let h = Harness::new(app, rx, 80, 24);
    assert_eq!(
        h.app.theme_overrides.map.get("cyan").map(String::as_str),
        Some("magenta")
    );
    let buf = h.term.backend().buffer();
    let has =
        |color: Color| (0..80).any(|x| (0..24).any(|y| buf[(x, y)].style().fg == Some(color)));
    assert!(has(Color::Magenta), "cyan should map to magenta");
    assert!(!has(Color::Cyan), "cyan slot should be overridden");

    // Reject a non-ANSI slot name in theme_file.
    std::fs::write(&theme_path, "{\"cyan\":\"rgb\"}").unwrap();
    assert!(tux::config::load(&cfg_path).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rail_reorder_persists_service_order_to_config() {
    let dir = std::env::temp_dir().join(format!(
        "tux-road-order-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("tux.json");
    let base = r#"{"session":"ord","services":[SERVICES]}"#;
    let full = base.replace(
        "SERVICES",
        r#"{"name":"alpha","cwd":"/tmp","cmd":"sleep 30"},{"name":"beta","cwd":"/tmp","cmd":"sleep 30"},{"name":"gamma","cwd":"/tmp","cmd":"sleep 30"}"#,
    );
    std::fs::write(&cfg_path, full).unwrap();
    let cfg = tux::config::load(&cfg_path).unwrap();
    let (tx, rx) = mpsc::channel();
    let app = App::new(
        &cfg,
        vec![
            Some(("@0".into(), "%0".into())),
            Some(("@1".into(), "%1".into())),
            None,
        ],
        Backend::new(Some("tux-road-no-server".into())),
        tx,
        None,
    );
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char(']'));
    assert_eq!(h.app.selected, 1);
    assert_eq!(h.app.services[0].cfg.name, "beta");
    let text = std::fs::read_to_string(&cfg_path).unwrap();
    let beta_at = text.find("\"name\": \"beta\"").unwrap();
    let alpha_at = text.find("\"name\": \"alpha\"").unwrap();
    assert!(
        beta_at < alpha_at,
        "beta must be written before alpha:\n{text}"
    );
    h.expect_text("moved alpha down");
    h.key(KeyCode::Char('['));
    let text = std::fs::read_to_string(&cfg_path).unwrap();
    let beta_at = text.find("\"name\": \"beta\"").unwrap();
    let alpha_at = text.find("\"name\": \"alpha\"").unwrap();
    assert!(alpha_at < beta_at, "alpha restored before beta:\n{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn structural_keys_are_remappable_and_validated() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);
    let mut overrides = BTreeMap::new();
    overrides.insert("edit_service".to_string(), "w".to_string());
    h.app.keymap = tux::config::Keymap::from_overrides(&overrides).unwrap();
    h.key(KeyCode::Char('w'));
    assert!(h.app.service_editor.is_some());
    h.key(KeyCode::Esc);

    // Reserved and conflicting bindings are rejected for new actions too.
    let mut bad = BTreeMap::new();
    bad.insert("next_match".to_string(), "j".to_string());
    assert!(tux::config::Keymap::from_overrides(&bad).is_err());
    let mut bad = BTreeMap::new();
    bad.insert("palette".to_string(), "s".to_string());
    assert!(tux::config::Keymap::from_overrides(&bad).is_err());
}

#[test]
fn named_modifier_and_range_bindings_work() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);
    let mut overrides = BTreeMap::new();
    overrides.insert("palette".to_string(), "C-k".to_string());
    overrides.insert("quit".to_string(), "C-q".to_string());
    overrides.insert("page_up".to_string(), "w".to_string());
    overrides.insert("select_index".to_string(), "!-)".to_string());
    h.app.keymap = tux::config::Keymap::from_overrides(&overrides).unwrap();
    assert_eq!(h.app.keymap.label("palette"), "ctrl+k");

    h.ctrl('p');
    assert!(!h.app.palette_open, "old palette key must be ignored");
    h.ctrl('k');
    assert!(h.app.palette_open);
    h.key(KeyCode::Esc);
    assert!(!h.app.palette_open);

    h.key(KeyCode::Char('1'));
    assert_eq!(h.app.selected, 0, "old digit range must be ignored");
    h.key(KeyCode::Char(')'));
    assert_eq!(h.app.selected, 0, "out-of-range index is ignored");
    h.key(KeyCode::Char('"'));
    assert_eq!(h.app.selected, 1);
    h.key(KeyCode::Char('!'));
    assert_eq!(h.app.selected, 0);

    h.key(KeyCode::Tab);
    assert_eq!(h.app.focus, Focus::Preview);
    h.key(KeyCode::Char('w'));
    assert!(h.app.services[0].preview.scroll_from_bottom > 0);

    let named = tux::config::Keymap::from_overrides(&BTreeMap::from([(
        "back".to_string(),
        "Backspace".to_string(),
    )]))
    .unwrap();
    assert_eq!(named.label("back"), "Backspace");

    let bad = BTreeMap::from([("quit".to_string(), "Bogus".to_string())]);
    assert!(tux::config::Keymap::from_overrides(&bad).is_err());

    h.ctrl('q');
    assert!(h.app.quit);

    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);
    let arrow = tux::config::Keymap::from_overrides(&BTreeMap::from([(
        "up_arrow".to_string(),
        "u".to_string(),
    )]))
    .unwrap();
    assert_eq!(arrow.label("up_arrow"), "u");
    h.app.keymap = arrow;
    h.key(KeyCode::Char('2'));
    assert_eq!(h.app.selected, 1);
    h.key(KeyCode::Up);
    h.tick();
    assert_eq!(h.app.selected, 1, "old arrow key must be ignored");
    h.key(KeyCode::Char('u'));
    assert_eq!(h.app.selected, 0);
}

// ---------- Plan Phase 1: logic gap tests, table-driven keymap + seams ----------

fn recording_fixture_app() -> (App, Receiver<PollCmd>) {
    let cfg = fixture_config();
    let _ = std::fs::remove_file(tux::snapshot::path_for(&cfg.path));
    let (tx, rx) = mpsc::channel();
    let backend = Backend::recording();
    let mut app = App::new(
        &cfg,
        vec![
            Some(("@0".into(), "%0".into())),
            Some(("@1".into(), "%1".into())),
            None,
        ],
        backend,
        tx,
        None,
    );
    app.shell_name = "zsh".into();
    app.services[0].state = ServiceState::Running("node".into());
    app.services[0].last_command = "node".into();
    app.services[0].preview = preview(30);
    app.services[1].state = ServiceState::Idle;
    app.services[1].preview = preview(30);
    app.services[2].state = ServiceState::Missing;
    (app, rx)
}

fn key_code_for_named(name: &str) -> KeyCode {
    match name {
        "Enter" => KeyCode::Enter,
        "Esc" => KeyCode::Esc,
        "Tab" => KeyCode::Tab,
        "S-Tab" => KeyCode::BackTab,
        "Up" => KeyCode::Up,
        "Down" => KeyCode::Down,
        "Left" => KeyCode::Left,
        "Right" => KeyCode::Right,
        "Home" => KeyCode::Home,
        "End" => KeyCode::End,
        "PgUp" => KeyCode::PageUp,
        "PgDn" => KeyCode::PageDown,
        "Backspace" => KeyCode::Backspace,
        "Delete" => KeyCode::Delete,
        other => panic!("unsupported named key {other}"),
    }
}

fn send_binding(h: &mut Harness, binding: &tux::config::KeyBinding) {
    use tux::config::KeyBinding::*;
    match binding {
        Char(c) => {
            h.key(KeyCode::Char(*c));
        }
        Named(name) => {
            h.key(key_code_for_named(name));
        }
        Ctrl(c) => {
            h.ctrl(*c);
        }
        Alt(c) => {
            h.alt(*c);
        }
        Range(a, _) => {
            h.key(KeyCode::Char(*a));
        }
    }
}

fn app_fingerprint(app: &App) -> String {
    let svc = app
        .services
        .iter()
        .map(|s| {
            format!(
                "{}:{:?}:{:?}:{}:{}:{}",
                s.cfg.name,
                s.state,
                s.op,
                s.preview.scroll_from_bottom,
                s.preview.new_lines,
                s.unseen
            )
        })
        .collect::<Vec<_>>()
        .join("|");
    format!(
        "sel={}|focus={:?}|mode={:?}|quit={}|help={}:{}:{}|search={}:{}:{:?}|filter={}:{}|inter={}|palette={}:{}:{}|theme={:?}:{}:{:?}|zoom={}|split={}|ov={:?}|graph={}:{}|collapsed={:?}|details={}:{}|messages={}:{}|gs={:?}|km={:?}|se={}|se_edit={:?}|env={}|env_state={:?}|edit_req={}|edit_fail={}|copy={:?}|open={:?}|notify={:?}|ws={:?}:{}|wreq={}|pending={:?}|status={:?}:{}|hist={}|pin={}|sel_kb={}|selection={:?}|search_line={:?}|services={}|rec={:?}|misc={}|theme_override={}",
        app.selected,
        app.focus,
        app.mode,
        app.quit,
        app.help_open,
        app.help_query,
        app.help_scroll,
        app.search_query,
        app.search_editing,
        app.search_line,
        app.filter_query,
        app.filter_editing,
        app.interactive,
        app.palette_open,
        app.palette_query,
        app.palette_selected,
        app.theme,
        app.theme_override,
        app.theme_picker,
        app.zoom,
        app.split,
        app.overview,
        app.graph_open,
        app.graph_selected,
        app.collapsed_groups,
        app.details_open,
        app.details_scroll,
        app.messages_open,
        app.messages_scroll,
        app.global_search.as_ref().map(|g| (g.query.clone(), g.selected)),
        app.keymap_editor.as_ref().map(|k| (k.selected, k.capturing)),
        app.service_editor.is_some(),
        app.service_editor
            .as_ref()
            .map(|e| (e.service_name.clone(), e.is_new, e.selected, e.editing, e.error.clone())),
        app.env_editor.is_some(),
        app.env_editor.as_ref().map(|e| {
            (
                e.selected,
                e.editing,
                e.adding,
                e.buffer.clone(),
                e.error.clone(),
                e.entries().len(),
                e.target.clone(),
            )
        }),
        app.edit_request.is_some(),
        app.edit_failure.is_some(),
        app.copy_request,
        app.open_request,
        app.notify_request,
        app.workspace_picker.as_ref().map(|p| p.selected),
        app.workspace_picker.as_ref().map(|p| p.entries.len()).unwrap_or(0),
        app.workspace_request.is_some(),
        app.pending_bulk,
        app.status_msg.as_ref().map(|(m, _)| m.clone()),
        app.status_pinned,
        app.msg_history.len(),
        app.status_pinned,
        app.selection_keyboard,
        app.selection,
        app.search_line,
        svc,
        app.backend.recorded(),
        app.theme_overrides.map.len(),
        app.theme_override,
    )
}

fn setup_action_context(action: &str, h: &mut Harness) {
    match action {
        "up" | "up_arrow" => h.app.selected = 1,
        "select_index" => h.app.selected = 1,
        "focus_rail" => h.app.focus = Focus::Preview,
        "focus_preview" => h.app.focus = Focus::Sidebar,
        "focus_next" | "focus_prev" => h.app.focus = Focus::Sidebar,
        "top" | "follow" | "scroll_line_down" | "scroll_line_up" | "scroll_half_down"
        | "scroll_half_up" | "scroll_page_down" | "scroll_page_up" | "page_down" | "page_up" => {
            h.app.focus = Focus::Preview;
            let s = &mut h.app.services[0];
            s.preview.scroll_from_bottom = 10;
            s.preview.follow = false;
        }
        "next_match" | "prev_match" => {
            h.app.focus = Focus::Preview;
            h.app.search_query = "line".into();
            h.app.search_line = None;
        }
        "back" => {
            h.app.focus = Focus::Preview;
            h.app.search_query.clear();
            h.app.clear_selection();
            h.app.status_pinned = false;
        }
        "start" | "start_deps" => h.app.selected = 1,
        "collapse" => h.app.services[0].cfg.groups = vec!["backend".into()],
        "move_up" => h.app.selected = 1,
        "move_down" => h.app.selected = 0,
        "editor_edit" | "editor_cancel" | "editor_env" | "editor_raw" | "editor_new"
        | "editor_save" | "editor_delete" | "editor_duplicate" => h.app.open_service_editor(),
        "env_edit" | "env_cancel" | "env_add" | "env_delete" | "env_source" | "env_save"
        | "env_raw" => {
            h.app.open_service_editor();
            h.app.open_env_editor();
            let env = h.app.env_editor.as_mut().expect("env editor");
            env.inline_available = true;
            let entry = tux::editor::EnvVar {
                key: "A".into(),
                value: "1".into(),
            };
            env.file_entries.push(entry.clone());
            env.inline_entries.push(entry);
            if action == "env_cancel" {
                env.editing = true;
                env.buffer = "A=1".into();
            }
        }
        _ => {}
    }
}

fn candidate_for_action(action: &str) -> tux::config::KeyBinding {
    if action == "select_index" {
        for a in '!'..='~' {
            let Some(b) = char::from_u32(a as u32 + 8) else {
                continue;
            };
            if !b.is_ascii_graphic() {
                continue;
            }
            let token = format!("{a}-{b}");
            let mut km = tux::config::Keymap::default();
            if km.set_token_checked(action, &token).is_ok() {
                return km.binding(action).cloned().expect("binding");
            }
        }
        panic!("no free remap range for select_index");
    }
    let mut used: Vec<String> = Vec::new();
    for (name, token, _) in tux::config::KEYMAP_SPECS {
        if *name != action && tux::config::key_scope(name) == tux::config::key_scope(action) {
            used.extend(parse_simple_token(token));
        }
    }
    let old = tux::config::Keymap::default()
        .binding(action)
        .cloned()
        .expect("default binding");
    let pool = "~@#$%^&*()_+=|;:\",.<>?/wdfmtuvoypbnqezcgihlksrxWERTYUIOPASDFGHJKLZXCVBNM";
    for c in pool.chars() {
        if used.iter().any(|u| u == &format!("char:{c}")) {
            continue;
        }
        let mut km = tux::config::Keymap::default();
        if km.set_token_checked(action, &c.to_string()).is_ok() {
            let binding = km.binding(action).cloned().expect("binding");
            if binding != old {
                return binding;
            }
        }
    }
    panic!("no free remap candidate for {action}");
}

fn parse_simple_token(tok: &str) -> Vec<String> {
    if let Some(c) = tok.strip_prefix("C-") {
        return vec![format!("ctrl:{}", c.to_ascii_lowercase())];
    }
    if let Some(c) = tok.strip_prefix("M-") {
        return vec![format!("alt:{c}")];
    }
    if tok != "S-Tab" {
        if let Some((a, b)) = tok.split_once('-') {
            if a.len() == 1 && b.len() == 1 {
                let start = a.chars().next().unwrap() as u32;
                let end = b.chars().next().unwrap() as u32;
                return (start..=end)
                    .filter_map(char::from_u32)
                    .map(|c| format!("char:{c}"))
                    .collect();
            }
        }
    }
    let named = [
        "Enter", "Esc", "Tab", "S-Tab", "Up", "Down", "Left", "Right", "Home", "End", "PgUp",
        "PgDn",
    ];
    if named.contains(&tok) {
        return vec![format!("named:{tok}")];
    }
    vec![format!("char:{tok}")]
}

#[test]
fn every_keymap_action_has_default_and_remapped_effect() {
    for action in tux::config::KEYMAP_ACTIONS {
        let default_binding = tux::config::Keymap::default()
            .binding(action)
            .cloned()
            .unwrap_or_else(|| panic!("{action}: missing default binding"));

        let (app, rx) = recording_fixture_app();
        let mut h = Harness::new(app, rx, 100, 30);
        setup_action_context(action, &mut h);
        h.check_invariants();
        let before = app_fingerprint(&h.app);
        send_binding(&mut h, &default_binding);
        h.check_invariants();
        let after = app_fingerprint(&h.app);
        assert_ne!(
            before,
            after,
            "action {action}: default {} had no observable effect\n{}",
            default_binding.display(),
            h.screen()
        );

        let remapped = candidate_for_action(action);
        let (app, rx) = recording_fixture_app();
        let mut h = Harness::new(app, rx, 100, 30);
        setup_action_context(action, &mut h);
        let token = remapped.token();
        let mut overrides = BTreeMap::new();
        overrides.insert(action.to_string(), token.clone());
        h.app.keymap = tux::config::Keymap::from_overrides(&overrides)
            .unwrap_or_else(|e| panic!("{action}: remap to {token} failed: {e}"));
        let base = app_fingerprint(&h.app);
        if !matches!(default_binding, tux::config::KeyBinding::Range(_, _)) {
            send_binding(&mut h, &default_binding);
            h.check_invariants();
            assert_eq!(
                app_fingerprint(&h.app),
                base,
                "action {action}: old default {} still fires after remap to {token}",
                default_binding.display()
            );
        } else {
            h.key(KeyCode::Char('1'));
            h.check_invariants();
            assert_eq!(
                app_fingerprint(&h.app),
                base,
                "action {action}: old digit range still fires after remap to {token}"
            );
        }
        send_binding(&mut h, &remapped);
        h.check_invariants();
        assert_ne!(
            app_fingerprint(&h.app),
            base,
            "action {action}: remapped binding {token} had no effect"
        );
    }
}

#[test]
fn keymap_scoped_conflicts_and_token_forms() {
    let dup = BTreeMap::from([("quit".to_string(), "s".to_string())]);
    assert!(tux::config::Keymap::from_overrides(&dup).is_err());
    let scoped = BTreeMap::from([
        ("editor_edit".to_string(), "Tab".to_string()),
        ("focus_next".to_string(), "Tab".to_string()),
    ]);
    let km = tux::config::Keymap::from_overrides(&scoped).unwrap();
    assert_eq!(km.label("editor_edit"), "Tab");
    assert_eq!(km.label("focus_next"), "Tab");
    let scoped = BTreeMap::from([("env_edit".to_string(), "Tab".to_string())]);
    assert!(tux::config::Keymap::from_overrides(&scoped).is_err());
    let range_conflict = BTreeMap::from([
        ("select_index".to_string(), "a-j".to_string()),
        ("start".to_string(), "e".to_string()),
    ]);
    assert!(tux::config::Keymap::from_overrides(&range_conflict).is_err());
    let forms = BTreeMap::from([
        ("palette".to_string(), "C-k".to_string()),
        ("help".to_string(), "F1".to_string()),
    ]);
    assert!(tux::config::Keymap::from_overrides(&forms).is_err());
    let forms = BTreeMap::from([
        ("palette".to_string(), "C-k".to_string()),
        ("copy".to_string(), "M-y".to_string()),
        ("interactive".to_string(), "Space".to_string()),
    ]);
    assert!(tux::config::Keymap::from_overrides(&forms).is_err());
    let forms = BTreeMap::from([
        ("palette".to_string(), "C-k".to_string()),
        ("copy".to_string(), "M-y".to_string()),
        ("interactive".to_string(), "Return".to_string()),
    ]);
    let km = tux::config::Keymap::from_overrides(&forms).unwrap();
    assert_eq!(km.label("palette"), "ctrl+k");
    assert_eq!(km.label("copy"), "alt+y");
    assert_eq!(km.label("interactive"), "Enter");
    tux::config::Keymap::default().validate().unwrap();
}

fn move_keymap_editor_to(h: &mut Harness, target: usize) {
    let cur = h
        .app
        .keymap_editor
        .as_ref()
        .expect("keymap editor")
        .selected;
    if target > cur {
        for _ in cur..target {
            h.key(KeyCode::Char('j'));
        }
    } else if cur > target {
        for _ in target..cur {
            h.key(KeyCode::Char('k'));
        }
    }
    assert_eq!(h.app.keymap_editor.as_ref().unwrap().selected, target);
}

#[test]
fn keymap_editor_captures_named_ctrl_alt_and_range_tokens() {
    let (dir, cfg_path) = temp_road_config("kmcapture");
    let (app, rx) = app_from_path(&cfg_path);
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('K'));
    let palette_idx = tux::config::KEYMAP_ACTIONS
        .iter()
        .position(|a| *a == "palette")
        .unwrap();
    move_keymap_editor_to(&mut h, palette_idx);
    h.key(KeyCode::Enter);
    h.ctrl('k');
    assert_eq!(h.app.keymap.token("palette"), "C-k");
    assert!(!h.app.keymap_editor.as_ref().unwrap().capturing);

    let help_idx = tux::config::KEYMAP_ACTIONS
        .iter()
        .position(|a| *a == "help")
        .unwrap();
    move_keymap_editor_to(&mut h, help_idx);
    h.key(KeyCode::Enter);
    h.key(KeyCode::Delete);
    assert_eq!(h.app.keymap.token("help"), "Delete");

    let idx_idx = tux::config::KEYMAP_ACTIONS
        .iter()
        .position(|a| *a == "select_index")
        .unwrap();
    move_keymap_editor_to(&mut h, idx_idx);
    h.key(KeyCode::Enter);
    h.key(KeyCode::Char('!'));
    assert_eq!(h.app.keymap.token("select_index"), "!-)");

    let copy_idx = tux::config::KEYMAP_ACTIONS
        .iter()
        .position(|a| *a == "copy")
        .unwrap();
    move_keymap_editor_to(&mut h, copy_idx);
    h.key(KeyCode::Enter);
    h.alt('y');
    assert_eq!(h.app.keymap.token("copy"), "M-y");
    h.key(KeyCode::Esc);
    assert!(h.app.keymap_editor.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn backend_recording_seam_captures_app_commands() {
    let (app, rx) = recording_fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('2'));
    h.key(KeyCode::Char('s'));
    {
        let rec = h.app.backend.recorded();
        assert!(
            rec.iter().any(|r| r.contains("StartService")),
            "expected StartService in {rec:?}"
        );
    }
    h.key(KeyCode::Char('1'));
    h.key(KeyCode::Char('x'));
    {
        let rec = h.app.backend.recorded();
        assert!(
            rec.iter().any(|r| r.contains("send_key:%0:C-c")),
            "expected Ctrl+C send_key in {rec:?}"
        );
    }
    h.key(KeyCode::Enter);
    assert!(h.app.interactive);
    h.paste("hello world");
    {
        let rec = h.app.backend.recorded();
        assert!(
            rec.iter()
                .any(|r| r.contains("send_literal:%0:hello world")),
            "expected pasted literal in {rec:?}"
        );
    }
    h.key(KeyCode::Esc);
    h.key(KeyCode::Char('X'));
    h.key(KeyCode::Char('y'));
    {
        let rec = h.app.backend.recorded();
        assert!(
            rec.iter().any(|r| r.contains("KillSession")),
            "expected KillSession in {rec:?}"
        );
    }
    assert!(h.app.quit);
}

#[test]
fn overlay_and_mode_boundaries_are_complete() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);

    h.key(KeyCode::Char('i'));
    assert!(h.app.details_open);
    h.key(KeyCode::Char('k'));
    assert_eq!(h.app.details_scroll, 0);
    h.key(KeyCode::Char('j'));
    assert_eq!(h.app.details_scroll, 1);
    h.key(KeyCode::End);
    h.key(KeyCode::Home);
    assert_eq!(h.app.details_scroll, 0);
    h.key(KeyCode::Char('i'));
    assert!(!h.app.details_open);

    h.key(KeyCode::Char('m'));
    assert!(h.app.messages_open);
    h.expect_text("no messages yet");
    h.key(KeyCode::Char('j'));
    h.key(KeyCode::Char('k'));
    h.key(KeyCode::Char('m'));
    assert!(!h.app.messages_open);

    h.key(KeyCode::Char('S'));
    assert!(h.app.global_search.is_some());
    h.key(KeyCode::Enter);
    assert!(
        h.app.global_search.is_some(),
        "empty query Enter does nothing"
    );
    h.text("zzz");
    h.expect_text("no matches");
    h.key(KeyCode::Enter);
    assert!(
        h.app.global_search.is_some(),
        "no hit Enter keeps search open"
    );
    h.key(KeyCode::Esc);
    assert!(h.app.global_search.is_none());
    h.key(KeyCode::Char('S'));
    assert_eq!(h.app.global_search.as_ref().unwrap().query, "");
    h.key(KeyCode::Esc);
    assert!(h.app.global_search.is_none());

    h.key(KeyCode::Char('g'));
    assert_eq!(h.app.overview, Some(0));
    h.key(KeyCode::Char('k'));
    assert_eq!(h.app.overview, Some(0));
    h.key(KeyCode::Char('j'));
    h.key(KeyCode::End);
    assert_eq!(h.app.overview, Some(2));
    h.key(KeyCode::Char('l'));
    assert_eq!(h.app.overview, Some(2));
    h.key(KeyCode::Home);
    assert_eq!(h.app.overview, Some(0));
    h.key(KeyCode::Esc);
    assert!(h.app.overview.is_none());

    h.app.theme = tux::config::Theme::Auto;
    h.key(KeyCode::Char('t'));
    assert!(h.app.theme_picker.is_some());
    h.key(KeyCode::Right);
    h.key(KeyCode::Esc);
    assert_eq!(h.app.theme, tux::config::Theme::Auto);
    h.key(KeyCode::Char('t'));
    h.key(KeyCode::Left);
    assert_eq!(h.app.theme, tux::config::Theme::Catppuccin);
    h.key(KeyCode::Right);
    h.key(KeyCode::Esc);

    h.key(KeyCode::Char('K'));
    assert!(h.app.keymap_editor.is_some());
    h.key(KeyCode::Char('k'));
    assert_eq!(h.app.keymap_editor.as_ref().unwrap().selected, 0);
    h.key(KeyCode::Enter);
    assert!(h.app.keymap_editor.as_ref().unwrap().capturing);
    h.key(KeyCode::Esc);
    assert!(!h.app.keymap_editor.as_ref().unwrap().capturing);
    h.key(KeyCode::Char('j'));
    assert_eq!(h.app.keymap_editor.as_ref().unwrap().selected, 1);
    h.key(KeyCode::Esc);
    assert!(h.app.keymap_editor.is_none());

    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);
    h.ctrl('p');
    h.text("stop all");
    h.key(KeyCode::Enter);
    assert_eq!(h.app.mode, Mode::ConfirmBulk);
    h.key(KeyCode::Char('n'));
    assert_eq!(h.app.mode, Mode::Normal);
    assert_eq!(h.app.services[0].op, Op::None);
    for s in &mut h.app.services {
        s.state = ServiceState::Idle;
        s.ids = None;
    }
    h.ctrl('p');
    h.text("stop all");
    h.key(KeyCode::Enter);
    assert_eq!(h.app.mode, Mode::Normal);
    h.expect_text("stop all: 0 services");
}

#[test]
fn editor_and_env_editor_boundaries_cover_save_and_cancel_errors() {
    let dir = std::env::temp_dir().join(format!(
        "tux-plan-editor-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("tux.json");
    std::fs::write(
        &cfg_path,
        r#"{"session":"ed","services":[{"name":"alpha","cwd":"/tmp","cmd":"sleep 30","env":{"A":"1"}}]}"#,
    )
    .unwrap();
    let (app, rx) = app_from_path(&cfg_path);
    let mut h = Harness::new(app, rx, 100, 30);

    h.key(KeyCode::Char('e'));
    assert!(h.app.service_editor.is_some());
    h.key(KeyCode::Down);
    assert_eq!(h.app.service_editor.as_ref().unwrap().selected, 1);
    h.key(KeyCode::Up);
    h.key(KeyCode::Enter);
    assert!(h.app.service_editor.as_ref().unwrap().editing);
    h.key(KeyCode::Esc);
    assert!(!h.app.service_editor.as_ref().unwrap().editing);
    h.key(KeyCode::Enter);
    h.app.service_editor.as_mut().unwrap().buffer.clear();
    h.key(KeyCode::Enter);
    h.ctrl('s');
    assert!(h.app.service_editor.is_some());
    assert!(h.app.service_editor.as_ref().unwrap().error.is_some());
    h.key(KeyCode::Enter);
    h.key(KeyCode::Char('x'));
    assert!(h.app.service_editor.as_ref().unwrap().error.is_none());
    h.key(KeyCode::Esc);
    h.key(KeyCode::Esc);
    assert!(h.app.service_editor.is_none());

    h.key(KeyCode::Char('e'));
    h.ctrl('e');
    assert!(h.app.env_editor.is_some());
    assert!(h.app.env_editor.as_ref().unwrap().inline_available);
    assert_eq!(h.app.env_editor.as_ref().unwrap().entries().len(), 1);
    h.key(KeyCode::Char('a'));
    h.text("B=2");
    h.key(KeyCode::Enter);
    assert_eq!(h.app.env_editor.as_ref().unwrap().entries().len(), 2);
    h.key(KeyCode::Tab);
    assert_eq!(
        h.app.env_editor.as_ref().unwrap().target,
        tux::editor::EnvTarget::File
    );
    assert_eq!(h.app.env_editor.as_ref().unwrap().entries().len(), 0);
    h.key(KeyCode::Tab);
    assert_eq!(
        h.app.env_editor.as_ref().unwrap().target,
        tux::editor::EnvTarget::Inline
    );
    assert_eq!(h.app.env_editor.as_ref().unwrap().entries().len(), 2);
    h.key(KeyCode::Char('d'));
    assert_eq!(h.app.env_editor.as_ref().unwrap().entries().len(), 1);
    h.key(KeyCode::Char('d'));
    assert_eq!(h.app.env_editor.as_ref().unwrap().entries().len(), 0);
    h.key(KeyCode::Char('a'));
    h.text("bad key");
    h.key(KeyCode::Enter);
    assert!(h.app.env_editor.as_ref().unwrap().error.is_some());
    h.key(KeyCode::Esc);
    assert!(h.app.env_editor.as_ref().unwrap().error.is_none());
    h.ctrl('s');
    assert!(h.app.env_editor.is_none());
    assert!(h.app.status_msg.as_ref().unwrap().0.contains("env saved"));
    h.key(KeyCode::Esc);
    assert!(h.app.service_editor.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn snapshot_reload_theme_override_and_reorder_failure_paths() {
    let (dir, cfg_path) = temp_road_config("persist");
    let (app, rx) = app_from_path(&cfg_path);
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('t'));
    h.key(KeyCode::Right);
    h.key(KeyCode::Enter);
    assert!(h.app.theme_override);
    let chosen = h.app.theme;
    h.key(KeyCode::Char('R'));
    assert_eq!(h.app.theme, chosen, "reload preserves theme override");
    std::fs::write(&cfg_path, "{not json").unwrap();
    h.key(KeyCode::Char('R'));
    assert_eq!(h.app.services.len(), 2);
    assert!(h
        .app
        .status_msg
        .as_ref()
        .unwrap()
        .0
        .contains("reload failed"));
    let good = r#"{"session":"road","theme":"auto","services":[{"name":"gamma","cwd":"/tmp","cmd":"sleep 30"}]}"#;
    std::fs::write(&cfg_path, good).unwrap();
    let first = h.app.services[0].cfg.name.clone();
    h.key(KeyCode::Char(']'));
    assert_ne!(h.app.services[0].cfg.name, first);
    assert!(h
        .app
        .status_msg
        .as_ref()
        .unwrap()
        .0
        .contains("reorder failed"));
    let disk = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(
        disk.contains("\"name\":\"gamma\"") || disk.contains("\"name\": \"gamma\""),
        "on-disk config unchanged: {disk}"
    );
    let snap_path = tux::snapshot::path_for(&cfg_path);
    let _ = std::fs::remove_file(&snap_path);
    h.app.restore_snapshot();
    assert!(h
        .app
        .status_msg
        .as_ref()
        .unwrap()
        .0
        .contains("no snapshot saved"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reload_disables_split_and_resizes_when_services_drop_below_two() {
    let (dir, cfg_path) = temp_road_config("reload-split");
    let cfg = tux::config::load(&cfg_path).unwrap();
    let (tx, rx) = mpsc::channel();
    let app = App::new(
        &cfg,
        vec![
            Some(("@0".into(), "%0".into())),
            Some(("@1".into(), "%1".into())),
        ],
        Backend::recording(),
        tx,
        None,
    );
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('2'));
    h.key(KeyCode::Char('\\'));
    assert!(h.app.split);
    assert_eq!(
        h.app.preview_size,
        tux::ui::preview_inner_size_layout(100, 30, false, true)
    );
    let one = r#"{"session":"road","theme":"auto","services":[{"name":"gamma","cwd":"/tmp","cmd":"sleep 30"}]}"#;
    std::fs::write(&cfg_path, one).unwrap();
    h.key(KeyCode::Char('R'));
    assert!(h
        .app
        .status_msg
        .as_ref()
        .unwrap()
        .0
        .contains("config reloaded: 1 services"));
    assert_eq!(h.app.services.len(), 1);
    assert_eq!(h.app.selected, 0);
    assert!(!h.app.split);
    assert_eq!(
        h.app.preview_size,
        tux::ui::preview_inner_size_layout(100, 30, false, false)
    );
    h.check_invariants();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mouse_headers_popups_split_zoom_and_wheel() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    h.app.active_profile = Some("dev".into());
    h.app.services[0].cfg.groups = vec!["backend".into()];
    h.app.services[1].cfg.groups = vec!["backend".into()];
    h.app.services[2].cfg.groups = vec!["ops".into()];
    h.tick();
    h.mouse(MouseEventKind::Down(MouseButton::Left), 5, 4);
    assert!(h.app.collapsed_groups.contains("backend"));
    assert_eq!(h.app.selected, 2);
    h.mouse(MouseEventKind::Down(MouseButton::Left), 5, 4);
    assert!(!h.app.collapsed_groups.contains("backend"));
    h.mouse(MouseEventKind::Down(MouseButton::Left), 5, 5);
    assert_eq!(h.app.selected, 0);

    h.key(KeyCode::Char('z'));
    assert!(h.app.zoom);
    h.mouse(MouseEventKind::Down(MouseButton::Left), 2, 5);
    assert_eq!(h.app.focus, Focus::Preview);
    h.mouse(MouseEventKind::ScrollUp, 5, 10);
    assert!(h.app.services[0].preview.scroll_from_bottom > 0);
    h.key(KeyCode::Char('z'));

    h.key(KeyCode::Char('\\'));
    assert!(h.app.split);
    h.key(KeyCode::End);
    let (x, y) = preview_cell_for(&h, 29, 0);
    h.mouse(MouseEventKind::Down(MouseButton::Left), x, y);
    assert_eq!(h.app.focus, Focus::Preview);
    h.key(KeyCode::Esc);
    h.ctrl('p');
    let before = h.app.palette_selected;
    h.mouse(MouseEventKind::Down(MouseButton::Left), 5, 5);
    assert_eq!(h.app.palette_selected, before);
    assert!(h.app.palette_open);
}

#[test]
fn severity_and_theme_matrix_cell_assertions() {
    let dir = std::env::temp_dir().join(format!(
        "tux-plan-theme-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let theme_path = dir.join("theme.json");
    std::fs::write(&theme_path, r#"{"cyan":"magenta","yellow":"lightyellow"}"#).unwrap();
    let cfg_path = dir.join("tux.json");
    std::fs::write(
        &cfg_path,
        r#"{"session":"tm","theme_file":"theme.json","severity":[{"level":"error","pattern":"ERROR"},{"level":"warn","pattern":"warn"},{"level":"info","pattern":"info"}],"services":[{"name":"alpha","cwd":"/tmp","cmd":"sleep 30"}]}"#,
    )
    .unwrap();
    let (app, rx) = app_from_path(&cfg_path);
    let mut h = Harness::new(app, rx, 100, 30);
    h.app.services[0].state = ServiceState::Running("node".into());
    let lines = [
        "info line".to_string(),
        "warn line".to_string(),
        "ERROR line".to_string(),
        "plain line".to_string(),
    ];
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    h.msg(capture("%0", &refs));
    h.check_invariants();
    check_screen_style_policy(&h);
    for theme in [
        tux::config::Theme::Auto,
        tux::config::Theme::Dark,
        tux::config::Theme::Light,
        tux::config::Theme::Mono,
    ] {
        h.app.theme = theme;
        h.tick();
        check_screen_style_policy(&h);
        let buf = h.term.backend().buffer();
        if theme == tux::config::Theme::Mono {
            assert!(
                !(0..100).any(|x| (0..30).any(|y| buf[(x, y)].style().fg == Some(Color::Cyan))),
                "mono must clear colour slots"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------- Plan Phase 2/3: visual snapshot suite, geometry and fuzz ----------

#[test]
fn visual_service_state_matrix_snapshots() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    h.app.services[0].cfg.port = Some(8080);
    h.app.services[0].port_ready = Some(true);
    h.app.services[0].usage = Some(tux::backend::PaneUsage {
        cpu_pct: 12.4,
        rss_kb: 86_016,
    });
    h.app.services[0].cfg.cwd = PathBuf::from("/work/projects/telemed/backend/api");
    h.app.services[0].cfg.cmd =
        "npm run dev -- --watch --port 8080 --verbose --mode development".into();
    h.app.services[0].cfg.url = Some("http://localhost:8080".into());
    h.app.services[1].unseen = 3;
    h.tick();
    h.check_invariants();
    h.snap("viz_running_ready");

    h.app.services[0].port_ready = Some(false);
    h.tick();
    h.snap("viz_running_waiting");

    h.key(KeyCode::Char('2'));
    h.check_invariants();
    h.snap("viz_idle");

    h.key(KeyCode::Char('1'));
    h.app.services[0].op = Op::Stopping {
        since: h.now,
        restart: false,
    };
    h.tick();
    h.snap("viz_stopping");
    h.advance(Duration::from_secs(4));
    h.tick();
    h.snap("viz_stopping_slow");

    h.app.services[0].op = Op::None;
    h.app.services[0].state = ServiceState::Crashed(2);
    h.tick();
    h.snap("viz_crashed");
    h.app.services[0].state = ServiceState::Missing;
    h.tick();
    h.snap("viz_missing");
    h.app.services[0].state = ServiceState::Unknown;
    h.tick();
    h.snap("viz_unknown");
    h.check_invariants();
}

#[test]
fn visual_focus_modes_search_filter_selection_snapshots() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    h.app.services[0].cfg.groups = vec!["backend".into()];
    h.app.services[1].cfg.groups = vec!["backend".into()];
    h.app.services[2].cfg.groups = vec!["ops".into()];
    h.tick();
    h.snap("viz_grouped_rail");
    h.key(KeyCode::Char('c'));
    h.check_invariants();
    h.snap("viz_group_collapsed");
    h.mouse(MouseEventKind::Down(MouseButton::Left), 5, 4);
    assert!(!h.app.collapsed_groups.contains("backend"));
    h.key(KeyCode::Char('1'));
    h.key(KeyCode::Tab);
    h.snap("viz_preview_focus");
    h.key(KeyCode::Enter);
    h.app.services[0].cursor = Some((29, 6));
    h.tick();
    h.check_invariants();
    h.snap("viz_interactive_typing");
    h.key(KeyCode::Esc);
    h.key(KeyCode::Char('/'));
    h.text("line 2");
    h.snap("viz_search_editing");
    h.key(KeyCode::Enter);
    h.snap("viz_search_applied");
    h.key(KeyCode::Esc);
    h.key(KeyCode::Char('/'));
    h.text("zzz");
    h.key(KeyCode::Enter);
    h.snap("viz_search_no_matches");
    h.key(KeyCode::Esc);
    h.key(KeyCode::Char('h'));
    h.key(KeyCode::Char('/'));
    h.text("a");
    h.snap("viz_filter_editing");
    h.key(KeyCode::Esc);
    h.key(KeyCode::Char('v'));
    h.key(KeyCode::Char('j'));
    h.check_invariants();
    h.snap("viz_selection_active");
}

#[test]
fn visual_overlay_snapshots_primary() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    h.app.services[1].cfg.groups = vec!["backend".into()];
    h.app.services[1].cfg.depends_on = vec!["gamma".into(), "nope".into()];
    h.app.services[1].cfg.env = vec![("DATABASE_URL".into(), "postgres://localhost/app".into())];
    h.app.services[1].cfg.port = Some(9000);
    h.app.services[1].cfg.url = Some("http://localhost:9000".into());
    h.key(KeyCode::Char('2'));
    h.key(KeyCode::Char('i'));
    h.check_invariants();
    h.snap("viz_details_full");
    h.key(KeyCode::End);
    h.snap("viz_details_scrolled");
    h.key(KeyCode::Esc);

    h.app.open_workspace_picker(vec![
        WorkspaceEntry {
            path: PathBuf::from("/work/alpha/tux.json"),
            session: "alpha".into(),
            services: 2,
        },
        WorkspaceEntry {
            path: PathBuf::from("/work/beta/tux.json"),
            session: "beta".into(),
            services: 4,
        },
    ]);
    h.tick();
    h.snap("viz_workspace_picker");
    h.key(KeyCode::Esc);

    h.key(KeyCode::Char('X'));
    h.check_invariants();
    h.snap("viz_confirm_kill");
    h.key(KeyCode::Esc);

    h.key(KeyCode::Char('1'));
    h.ctrl('p');
    h.text("stop all");
    h.key(KeyCode::Enter);
    h.check_invariants();
    h.snap("viz_confirm_bulk_stop_all");
    h.key(KeyCode::Esc);

    h.app.services[1].state = ServiceState::Running("node".into());
    h.tick();
    h.ctrl('p');
    h.text("restart group backend");
    h.key(KeyCode::Enter);
    h.check_invariants();
    h.snap("viz_confirm_bulk_restart_group");
    h.key(KeyCode::Esc);

    let mut cfg = fixture_config();
    cfg.services = (1..=12).map(|i| svc(&format!("svc-{i:02}"))).collect();
    let (tx, rx) = mpsc::channel();
    let app = App::new(
        &cfg,
        vec![None; 12],
        Backend::new(Some("tux-plan-overflow-no-server".into())),
        tx,
        None,
    );
    let mut h = Harness::new(app, rx, 120, 30);
    h.ctrl('p');
    h.text("stop all");
    h.key(KeyCode::Enter);
    h.check_invariants();
    h.snap("viz_confirm_bulk_overflow");
}

#[test]
fn visual_overlay_snapshots_secondary() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);

    h.key(KeyCode::Char('?'));
    h.snap("viz_help_empty");
    h.text("page");
    h.snap("viz_help_query");
    h.key(KeyCode::Esc);
    h.key(KeyCode::Char('?'));
    h.key(KeyCode::End);
    h.snap("viz_help_scrolled");
    h.key(KeyCode::Esc);

    h.ctrl('p');
    h.snap("viz_palette_unfiltered");
    h.text("theme");
    h.snap("viz_palette_filtered");
    h.key(KeyCode::Esc);

    h.key(KeyCode::Char('m'));
    h.snap("viz_messages_empty");
    h.key(KeyCode::Esc);
    h.msg(PollMsg::CaptureError("preview capture failed: boom".into()));
    for i in 1..=8 {
        h.app.queue_msg(format!("service-{i}: start sent"));
    }
    h.advance(Duration::from_secs(4));
    h.tick();
    h.key(KeyCode::Char('m'));
    h.snap("viz_messages_many_pinned");
    h.key(KeyCode::Char('j'));
    h.snap("viz_messages_scrolled");
    h.key(KeyCode::Esc);
    h.key(KeyCode::Esc);

    h.key(KeyCode::Char('S'));
    h.snap("viz_global_search_empty");
    h.text("zzz");
    h.snap("viz_global_search_no_hits");
    h.key(KeyCode::Esc);
    h.msg(capture("%0", &["boot", "needle in alpha", "done"]));
    h.msg(capture("%1", &["start", "needle in beta", "end"]));
    h.key(KeyCode::Char('S'));
    h.text("needle");
    h.snap("viz_global_search_hits");
    h.key(KeyCode::Down);
    h.snap("viz_global_search_selected");
    h.key(KeyCode::Esc);

    h.key(KeyCode::Char('t'));
    h.key(KeyCode::Right);
    h.snap("viz_theme_picker");
    h.key(KeyCode::Esc);

    h.key(KeyCode::Char('K'));
    h.snap("viz_keymap_editor_list");
    h.key(KeyCode::Enter);
    h.snap("viz_keymap_editor_capturing");
    h.key(KeyCode::Char('j'));
    h.snap("viz_keymap_editor_conflict");
    h.key(KeyCode::Esc);
    h.key(KeyCode::Esc);
    assert!(h.app.keymap_editor.is_none());
}

#[test]
fn visual_overlay_snapshots_editors_split_overview() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    h.key(KeyCode::Char('e'));
    h.check_invariants();
    h.snap("viz_service_editor_clean");
    h.key(KeyCode::Enter);
    h.snap("viz_service_editor_editing");
    h.ctrl('u');
    h.key(KeyCode::Enter);
    h.ctrl('s');
    h.check_invariants();
    h.snap("viz_service_editor_inline_error");
    h.key(KeyCode::Esc);
    assert!(h.app.service_editor.is_some());
    h.key(KeyCode::Esc);
    assert!(h.app.service_editor.is_none());

    let session = EditSession {
        target: EditTarget::Config,
        live_path: PathBuf::from("/work/app/tux.json"),
        temp_path: PathBuf::from("/work/app/.tux.json.tmp"),
        original: None,
        original_permissions: None,
    };
    h.app.edit_failure = Some(EditFailure {
        session,
        error: "line 3: expected value".into(),
    });
    h.tick();
    h.snap("viz_edit_failure");
    h.key(KeyCode::Char('d'));
    assert!(h.app.edit_failure.is_none());

    h.app.env_editor = Some(tux::editor::EnvEditor {
        service_index: 0,
        service_name: "alpha".into(),
        is_new: false,
        file_path: PathBuf::from("/work/alpha/.env"),
        file_exists: true,
        file_entries: vec![
            tux::editor::EnvVar {
                key: "DATABASE_URL".into(),
                value: "postgres://localhost/app".into(),
            },
            tux::editor::EnvVar {
                key: "RUST_LOG".into(),
                value: "info,tux=debug".into(),
            },
        ],
        file_dirty: false,
        inline_available: true,
        inline_entries: vec![tux::editor::EnvVar {
            key: "API_KEY".into(),
            value: "secret".into(),
        }],
        inline_dirty: false,
        target: tux::editor::EnvTarget::File,
        selected: 0,
        editing: false,
        adding: false,
        buffer: String::new(),
        error: None,
        confirm_discard: false,
    });
    h.tick();
    h.snap("viz_env_editor_file");
    h.key(KeyCode::Tab);
    h.snap("viz_env_editor_inline");
    h.key(KeyCode::Char('a'));
    h.text("bad key");
    h.key(KeyCode::Enter);
    h.check_invariants();
    h.snap("viz_env_editor_error");
    h.key(KeyCode::Esc);
    h.key(KeyCode::Esc);
    assert!(h.app.env_editor.is_none());

    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 140, 30);
    h.key(KeyCode::Char('\\'));
    h.check_invariants();
    h.snap("viz_split_stage_wide");

    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);
    h.app.services[0].cfg.port = Some(8080);
    h.app.services[0].port_ready = Some(true);
    h.app.services[1].unseen = 2;
    h.app.services[2].state = ServiceState::Crashed(3);
    h.key(KeyCode::Char('g'));
    h.check_invariants();
    h.snap("viz_overview_one_column");

    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 160, 30);
    h.app.services[0].cfg.port = Some(8080);
    h.app.services[0].port_ready = Some(true);
    h.app.services[1].unseen = 2;
    h.app.services[2].state = ServiceState::Crashed(3);
    h.key(KeyCode::Char('g'));
    h.key(KeyCode::Right);
    h.check_invariants();
    h.snap("viz_overview_two_columns");
}

#[test]
fn visual_narrow_and_short_size_snapshots() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 60, 20);
    h.check_invariants();
    h.snap("viz_narrow_60x20_overlay");
    h.key(KeyCode::Tab);
    h.snap("viz_narrow_60x20_preview");
    h.resize(40, 10);
    h.check_invariants();
    h.snap("viz_narrow_40x10_preview");
    h.resize(30, 8);
    h.check_invariants();
    h.key(KeyCode::Tab);
    h.snap("viz_narrow_30x8_overlay");

    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.resize(80, 14);
    h.key(KeyCode::Tab);
    h.check_invariants();
    h.snap("viz_short_80x14_preview");
    h.resize(80, 10);
    h.check_invariants();
    h.snap("viz_short_80x10_preview");
    h.resize(80, 16);
    h.snap("viz_short_80x16_preview");
}

#[test]
fn visual_severity_theme_and_status_snapshots() {
    let dir = std::env::temp_dir().join("tux-plan-viz-theme");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("theme.json"), r#"{"cyan":"magenta"}"#).unwrap();
    let cfg_path = dir.join("tux.json");
    std::fs::write(
        &cfg_path,
        r#"{"session":"viz","theme_file":"theme.json","severity":[{"level":"error","pattern":"ERROR"},{"level":"warn","pattern":"warn"},{"level":"info","pattern":"info"}],"services":[{"name":"alpha","cwd":"/tmp","cmd":"sleep 30"}]}"#,
    )
    .unwrap();
    let cfg = tux::config::load(&cfg_path).unwrap();
    let (tx, rx) = mpsc::channel();
    let app = App::new(
        &cfg,
        vec![Some(("@0".into(), "%0".into()))],
        Backend::recording(),
        tx,
        None,
    );
    let mut h = Harness::new(app, rx, 100, 30);
    h.app.services[0].state = ServiceState::Running("node".into());
    let lines = [
        "info ready".to_string(),
        "warn slow request".to_string(),
        "ERROR 500 failed".to_string(),
        "plain output".to_string(),
    ];
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    h.msg(capture("%0", &refs));
    h.tick_after(Duration::from_secs(4));
    h.check_invariants();
    h.snap("viz_severity_theme_file");
    h.app.set_msg("preview capture failed: boom");
    h.app.queue_msg("alpha: start sent");
    h.tick();
    h.snap("viz_pinned_status");
    h.key(KeyCode::Esc);
    h.tick();
    h.snap("viz_status_dismissed");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn color_policy_and_theme_style_cell_matrix() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    h.app.services[1].unseen = 1;
    h.app.services[0].cfg.port = Some(8080);
    h.app.services[0].port_ready = Some(true);
    h.tick();
    check_screen_style_policy(&h);

    h.app.theme = tux::config::Theme::Auto;
    h.tick();
    assert_eq!(h.cell(0, 1).style().fg, Some(Color::Cyan));
    h.key(KeyCode::Tab);
    assert_eq!(h.cell(0, 1).style().fg, Some(Color::DarkGray));
    assert_eq!(
        h.cell(ui::sidebar_width(120).saturating_add(1), 1)
            .style()
            .fg,
        Some(Color::Cyan)
    );
    h.key(KeyCode::Enter);
    assert_eq!(
        h.cell(ui::sidebar_width(120).saturating_add(1), 1)
            .style()
            .fg,
        Some(Color::Yellow)
    );
    h.key(KeyCode::Esc);

    let has_yellow = (0..120).any(|x| {
        (0..30).any(|y| h.term.backend().buffer()[(x, y)].style().fg == Some(Color::Yellow))
    });
    assert!(has_yellow, "unseen marker should tint a rail cell yellow");

    h.app.theme = tux::config::Theme::Dark;
    h.tick();
    check_screen_style_policy(&h);
    let has_lightcyan = (0..120).any(|x| {
        (0..30).any(|y| h.term.backend().buffer()[(x, y)].style().fg == Some(Color::LightCyan))
    });
    assert!(has_lightcyan, "dark theme maps cyan to lightcyan");
    h.app.theme = tux::config::Theme::Light;
    h.tick();
    check_screen_style_policy(&h);
    let has_blue = (0..120).any(|x| {
        (0..30).any(|y| h.term.backend().buffer()[(x, y)].style().fg == Some(Color::Blue))
    });
    assert!(has_blue, "light theme maps cyan to blue");
    h.app.theme = tux::config::Theme::Mono;
    h.tick();
    check_screen_style_policy(&h);
    let any_named = (0..120).any(|x| {
        (0..30).any(|y| {
            let fg = h.term.backend().buffer()[(x, y)].style().fg;
            fg.is_some_and(|c| c != Color::Reset)
        })
    });
    assert!(!any_named, "mono theme collapses every fg to Reset");
}

#[test]
fn visual_extra_edge_state_snapshots() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    h.key(KeyCode::Char('/'));
    h.text("zzz");
    h.key(KeyCode::Enter);
    h.snap("viz_filter_no_matches");
    h.key(KeyCode::Esc);

    h.key(KeyCode::Char('e'));
    {
        let ed = h.app.service_editor.as_mut().unwrap();
        ed.fields[0].value = "very-long-service-name-for-visual-truncation-check".into();
        ed.fields[1].value =
            "npm run dev -- --watch --port 8080 --verbose --mode development --inspect".into();
        ed.fields[2].value = "/work/projects/telemed/backend/api/service".into();
    }
    h.tick();
    h.snap("viz_service_editor_long_values");
    h.key(KeyCode::Esc);

    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 60, 20);
    h.key(KeyCode::Char('X'));
    h.check_invariants();
    h.snap("viz_confirm_kill_narrow");
    h.key(KeyCode::Esc);

    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.key(KeyCode::Char('/'));
    h.text("a");
    h.key(KeyCode::Enter);
    h.snap("viz_filter_applied");
}

#[test]
fn geometry_roundtrip_layout_matches_rendered_cells() {
    let sizes = [
        (140, 30),
        (120, 30),
        (80, 24),
        (60, 20),
        (40, 10),
        (20, 6),
        (10, 3),
    ];
    for (w, hgt) in sizes {
        for zoom in [false, true] {
            for split in [false, true] {
                let (app, rx) = fixture_app();
                let mut h = Harness::new(app, rx, w, hgt);
                h.app.services[0].preview = Preview {
                    text: Text::from(
                        (0..40)
                            .map(|i| {
                                let ch = char::from_digit((i % 10) as u32, 10).unwrap();
                                Line::from(format!("{i:02}-{}", ch.to_string().repeat(80)))
                            })
                            .collect::<Vec<_>>(),
                    ),
                    lines: 40,
                    scroll_from_bottom: 0,
                    follow: true,
                    new_lines: 0,
                };
                h.app.zoom = zoom;
                h.app.split = split;
                h.app.focus = Focus::Preview;
                h.app.set_terminal_size(w, hgt);
                h.tick();
                let lines = h.app.services[0].preview.lines;
                let scroll = h.app.services[0].preview.scroll_from_bottom;
                for y in 0..hgt {
                    for x in 0..w {
                        if let Some((line, col)) = ui::preview_text_position_layout(
                            (w, hgt),
                            lines,
                            scroll,
                            x,
                            y,
                            zoom,
                            split,
                        ) {
                            let expect = format!(
                                "{line:02}-{}",
                                char::from_digit((line % 10) as u32, 10)
                                    .unwrap()
                                    .to_string()
                                    .repeat(80)
                            );
                            let symbol = h.term.backend().buffer()[(x, y)].symbol();
                            if col < 3 + 80 {
                                let ch = expect.chars().nth(col).unwrap();
                                assert_eq!(
                                    symbol,
                                    ch.to_string(),
                                    "size {w}x{hgt} zoom={zoom} split={split} cell ({x},{y}) should show line {line} col {col}"
                                );
                            } else {
                                assert_eq!(
                                    symbol, " ",
                                    "size {w}x{hgt} zoom={zoom} split={split} past text end ({x},{y})"
                                );
                            }
                        }
                    }
                }
                h.check_invariants();
            }
        }
    }
}

#[test]
fn rail_hit_at_matches_rendered_rows_and_overlay_isolation() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    h.app.services[0].cfg.groups = vec!["backend".into()];
    h.app.services[1].cfg.groups = vec!["backend".into()];
    h.app.services[2].cfg.groups = vec!["ops".into()];
    h.tick();
    let (w, hgt) = (120, 30);
    let mut saw_header = false;
    let mut saw_service = false;
    for row in 0..hgt {
        for col in [0, 5, ui::sidebar_width(w).saturating_sub(1)] {
            match ui::rail_hit_at((w, hgt), col, row, &h.app) {
                Some(ui::RailHit::Group(g)) => {
                    saw_header = true;
                    let line: String = (0..w)
                        .map(|x| h.term.backend().buffer()[(x, row)].symbol())
                        .collect();
                    assert!(line.contains(&g), "{line}");
                }
                Some(ui::RailHit::Service(idx)) => {
                    saw_service = true;
                    let line: String = (0..w)
                        .map(|x| h.term.backend().buffer()[(x, row)].symbol())
                        .collect();
                    assert!(
                        line.contains(&h.app.services[idx].cfg.name),
                        "row {row} maps to {}: {line}",
                        h.app.services[idx].cfg.name
                    );
                }
                _ => {}
            }
        }
    }
    assert!(saw_header && saw_service);
    h.app.zoom = true;
    assert_eq!(ui::rail_hit_at((w, hgt), 5, 5, &h.app), None);
    h.app.zoom = false;

    let baseline = h.screen();
    for open in [
        KeyCode::Char('?'),
        KeyCode::Char('i'),
        KeyCode::Char('m'),
        KeyCode::Char('S'),
        KeyCode::Char('g'),
        KeyCode::Char('t'),
        KeyCode::Char('K'),
    ] {
        h.key(open);
        assert_ne!(
            h.screen(),
            baseline,
            "overlay {open:?} should change the screen"
        );
        h.key(KeyCode::Esc);
        assert_eq!(h.screen(), baseline, "overlay {open:?} left stale cells");
    }
    h.ctrl('p');
    assert!(h.app.palette_open);
    h.key(KeyCode::Esc);
    assert_eq!(h.screen(), baseline, "palette left stale cells");
}

#[test]
fn size_matrix_renders_all_overlays_without_panic() {
    let sizes = [
        (80, 24),
        (120, 30),
        (160, 40),
        (71, 24),
        (72, 24),
        (59, 20),
        (60, 20),
        (80, 14),
        (80, 16),
        (80, 10),
        (40, 10),
        (30, 8),
        (20, 6),
        (10, 3),
        (1, 1),
        (0, 0),
    ];
    for (w, hgt) in sizes {
        let (app, rx) = fixture_app();
        let mut h = Harness::new(app, rx, w, hgt);
        h.check_invariants();
        for key in [
            KeyCode::Char('?'),
            KeyCode::Esc,
            KeyCode::Char('i'),
            KeyCode::Esc,
            KeyCode::Char('m'),
            KeyCode::Esc,
            KeyCode::Char('S'),
            KeyCode::Esc,
            KeyCode::Char('g'),
            KeyCode::Esc,
            KeyCode::Char('t'),
            KeyCode::Esc,
            KeyCode::Char('K'),
            KeyCode::Esc,
            KeyCode::Char('e'),
            KeyCode::Esc,
            KeyCode::Char('X'),
            KeyCode::Esc,
        ] {
            h.key(key);
            h.check_invariants();
            check_screen_style_policy(&h);
        }
        h.key(KeyCode::Char('i'));
        h.resize(w / 2, hgt / 2);
        h.check_invariants();
        h.key(KeyCode::Esc);
        h.ctrl('p');
        h.resize(w.saturating_sub(1), hgt.saturating_sub(1));
        h.check_invariants();
        h.key(KeyCode::Esc);
    }
}

#[test]
fn unicode_truncation_and_tiny_layout_invariants() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.app.services[0].cfg.name = "сервис-日本語-🚀-very-long-name".into();
    h.app.services[0].cfg.cmd =
        "echo 日本語🚀 combining e\u{0301} and a very long command tail".into();
    h.app.services[0].cfg.cwd = PathBuf::from("/work/日本語/проект/service");
    h.app.services[0].preview = Preview {
        text: Text::from(vec![
            Line::from("日本語のログ行 🚀 combining e\u{0301} end"),
            Line::from("plain ascii line"),
            Line::from("emoji 👨‍👩‍👧‍👦 family"),
        ]),
        lines: 3,
        scroll_from_bottom: 0,
        follow: true,
        new_lines: 0,
    };
    for (w, hgt) in [(80, 24), (60, 20), (30, 8), (10, 3), (1, 1)] {
        h.resize(w, hgt);
        h.check_invariants();
        h.key(KeyCode::Char('i'));
        h.check_invariants();
        h.key(KeyCode::Esc);
        h.key(KeyCode::Char('g'));
        h.check_invariants();
        h.key(KeyCode::Esc);
    }
}

#[test]
fn deterministic_fuzz_1000_cycles_keeps_invariants() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    let fuzz_cfg = std::env::temp_dir().join(format!(
        "tux-fuzz-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    h.app.config_path = fuzz_cfg.clone();
    let mut seed: u64 = 0xfeed_beef_cafe_1234;
    let mut next = || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) as u32
    };
    let all_bindings: Vec<KeyCode> = [
        "q", "s", "x", "r", "X", "R", "W", "?", "/", "y", "v", "o", "i", "m", "z", "t", "S", "K",
        "c", "e", "E", "n", "N", "\\", "g", "[", "]", ">", "<", "j", "k", "h", "l", "1", "2", "3",
        "9",
    ]
    .iter()
    .map(|s| KeyCode::Char(s.chars().next().unwrap()))
    .chain([
        KeyCode::Tab,
        KeyCode::BackTab,
        KeyCode::Enter,
        KeyCode::Esc,
        KeyCode::Up,
        KeyCode::Down,
        KeyCode::PageUp,
        KeyCode::PageDown,
        KeyCode::Home,
        KeyCode::End,
        KeyCode::Backspace,
    ])
    .collect();
    for cycle in 0..1200 {
        match next() % 12 {
            0..=5 => {
                let code = all_bindings[(next() as usize) % all_bindings.len()];
                let mods = match next() % 8 {
                    0 => KeyModifiers::CONTROL,
                    1 => KeyModifiers::ALT,
                    _ => KeyModifiers::NONE,
                };
                h.send(Ev::Key(code, mods));
            }
            6 => {
                let w = (next() % 200) as u16;
                let hi = (next() % 60) as u16;
                h.resize(w, hi);
            }
            7 => {
                let kind = match next() % 6 {
                    0 => MouseEventKind::Down(MouseButton::Left),
                    1 => MouseEventKind::Down(MouseButton::Right),
                    2 => MouseEventKind::ScrollUp,
                    3 => MouseEventKind::ScrollDown,
                    4 => MouseEventKind::Moved,
                    _ => MouseEventKind::Drag(MouseButton::Left),
                };
                h.mouse(kind, (next() % 100) as u16, (next() % 40) as u16);
            }
            8 => {
                let lines: Vec<String> = (0..((next() % 12) + 1))
                    .map(|i| {
                        format!(
                            "line {i} ERROR warn info {}",
                            "x".repeat((next() % 30) as usize)
                        )
                    })
                    .collect();
                let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
                let pane = if next() % 2 == 0 { "%0" } else { "%1" };
                h.msg(capture(pane, &refs));
            }
            9 => {
                if next() % 2 == 0 {
                    h.msg(PollMsg::Panes(vec![
                        obs("alpha", "@0", "%0", next() % 2 == 0),
                        obs("beta", "@1", "%1", next() % 2 == 0),
                    ]));
                } else {
                    h.msg(PollMsg::Panes(vec![]));
                }
            }
            10 => {
                h.paste("paste 日本語\nsecond line");
            }
            _ => {
                h.advance(Duration::from_millis(750));
                h.tick();
            }
        }
        h.check_invariants();
        if cycle % 100 == 0 {
            check_screen_style_policy(&h);
        }
    }
    let _ = std::fs::remove_file(tux::snapshot::path_for(&fuzz_cfg));
}

fn temp_config_json(tag: &str, json: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "tux-new-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("tux.json");
    std::fs::write(&cfg_path, json).unwrap();
    (dir, cfg_path)
}

#[test]
fn service_editor_guards_delete_and_duplicate() {
    let (dir, cfg_path) = temp_road_config("svc-ops");
    let (app, rx) = app_from_path(&cfg_path);
    let mut h = Harness::new(app, rx, 100, 30);

    h.key(KeyCode::Char('e'));
    assert!(h.app.service_editor.is_some());
    h.key(KeyCode::Enter);
    h.key(KeyCode::Char('x'));
    h.key(KeyCode::Enter);
    h.key(KeyCode::Esc);
    assert!(h.app.service_editor.is_some());
    h.expect_text("Unsaved changes");
    h.key(KeyCode::Esc);
    assert!(h.app.service_editor.is_none());

    h.key(KeyCode::Char('e'));
    h.ctrl('d');
    assert!(h.app.service_editor.is_none());
    let saved = tux::config::load(&cfg_path).unwrap();
    let names: Vec<String> = saved.services.iter().map(|s| s.name.clone()).collect();
    assert_eq!(names, vec!["alpha", "beta", "alpha-copy"]);
    assert!(h
        .app
        .status_msg
        .as_ref()
        .is_some_and(|(m, _)| m.contains("duplicated service as alpha-copy")));

    let (app, rx) = app_from_path(&cfg_path);
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('3'));
    h.key(KeyCode::Char('e'));
    h.key(KeyCode::Delete);
    assert!(h.app.service_editor.as_ref().unwrap().confirm_delete);
    h.key(KeyCode::Delete);
    assert!(h.app.service_editor.is_none());
    assert!(h
        .app
        .status_msg
        .as_ref()
        .is_some_and(|(m, _)| m.contains("service deleted: alpha-copy")));
    let saved = tux::config::load(&cfg_path).unwrap();
    let names: Vec<String> = saved.services.iter().map(|s| s.name.clone()).collect();
    assert_eq!(names, vec!["alpha", "beta"]);

    h.key(KeyCode::Char('2'));
    h.key(KeyCode::Char('e'));
    h.key(KeyCode::Delete);
    h.key(KeyCode::Delete);
    let saved = tux::config::load(&cfg_path).unwrap();
    assert_eq!(saved.services.len(), 1);
    assert_eq!(saved.services[0].name, "alpha");

    let saved_path = cfg_path.clone();
    let (app, rx) = app_from_path(&saved_path);
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('e'));
    h.key(KeyCode::Delete);
    h.key(KeyCode::Delete);
    assert_eq!(tux::config::load(&cfg_path).unwrap().services.len(), 1);
    assert!(h
        .app
        .service_editor
        .as_ref()
        .unwrap()
        .error
        .as_deref()
        .is_some_and(|e| e.contains("last service")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn env_editor_guards_unsaved_changes() {
    let (dir, cfg_path) = temp_config_json(
        "env-guard",
        r#"{"session":"ed","services":[{"name":"alpha","cwd":".","cmd":"sleep 30","env":{"A":"1"}}]}"#,
    );
    let cfg = tux::config::load(&cfg_path).unwrap();
    let (tx, rx) = mpsc::channel();
    let app = App::new(
        &cfg,
        vec![Some(("@0".into(), "%0".into()))],
        Backend::new(Some("tux-edit-no-server".into())),
        tx,
        None,
    );
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('e'));
    h.ctrl('e');
    assert!(h.app.env_editor.is_some());
    h.key(KeyCode::Char('a'));
    h.text("B=2");
    h.key(KeyCode::Enter);
    assert!(h.app.env_editor.as_ref().unwrap().is_dirty());
    h.key(KeyCode::Esc);
    assert!(h.app.env_editor.is_some());
    h.expect_text("Unsaved changes");
    h.key(KeyCode::Esc);
    assert!(h.app.env_editor.is_none());
    let saved = tux::config::load(&cfg_path).unwrap();
    assert_eq!(saved.services[0].env, vec![("A".into(), "1".into())]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn profile_picker_filters_services_and_settings_edits_config() {
    let (dir, cfg_path) = temp_config_json(
        "profile-settings",
        r#"{"session":"road","theme":"auto","profiles":{"backend":["beta"]},"services":[{"name":"alpha","cwd":"/tmp","cmd":"sleep 30"},{"name":"beta","cwd":"/tmp","cmd":"sleep 30"}]}"#,
    );
    let (app, rx) = app_from_path(&cfg_path);
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('P'));
    assert!(h.app.profile_picker.is_some());
    h.expect_text("profile")
        .expect_text("all services")
        .expect_text("backend");
    h.key(KeyCode::Char('j'));
    h.key(KeyCode::Enter);
    assert!(h.app.profile_picker.is_none());
    assert_eq!(h.app.active_profile.as_deref(), Some("backend"));
    assert_eq!(h.app.visible_service_indices(), vec![1]);
    assert!(!h.app.profile_matches(0));
    assert!(h.app.profile_matches(1));
    assert_eq!(h.app.selected, 1);

    h.key(KeyCode::Char('P'));
    h.key(KeyCode::Char('k'));
    h.key(KeyCode::Enter);
    assert!(h.app.active_profile.is_none());
    assert_eq!(h.app.visible_service_indices(), vec![0, 1]);

    h.key(KeyCode::Char(','));
    assert!(h.app.settings_editor.is_some());
    h.expect_text("settings")
        .expect_text("preview_lines")
        .expect_text("log_max_bytes")
        .expect_text("log_max_files");
    h.key(KeyCode::Char('j'));
    h.key(KeyCode::Char('j'));
    h.key(KeyCode::Enter);
    h.ctrl('u');
    h.text("777");
    h.key(KeyCode::Enter);
    assert!(h.app.settings_editor.as_ref().unwrap().dirty);
    h.key(KeyCode::Esc);
    assert!(h.app.settings_editor.is_some());
    h.expect_text("Unsaved settings");
    h.key(KeyCode::Esc);
    assert!(h.app.settings_editor.is_none());
    assert_eq!(tux::config::load(&cfg_path).unwrap().preview_lines, 500);

    h.key(KeyCode::Char(','));
    h.key(KeyCode::Char('j'));
    h.key(KeyCode::Char('j'));
    h.key(KeyCode::Enter);
    h.ctrl('u');
    h.text("321");
    h.key(KeyCode::Enter);
    h.ctrl('s');
    assert!(h.app.settings_editor.is_none());
    assert_eq!(tux::config::load(&cfg_path).unwrap().preview_lines, 321);

    h.key(KeyCode::Char(','));
    for _ in 0..8 {
        h.key(KeyCode::Char('j'));
    }
    h.key(KeyCode::Enter);
    h.ctrl('u');
    h.text("backend");
    h.key(KeyCode::Enter);
    h.ctrl('s');
    assert!(h.app.settings_editor.is_none());
    assert_eq!(
        tux::config::load(&cfg_path)
            .unwrap()
            .default_profile
            .as_deref(),
        Some("backend")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn palette_copies_service_name_command_and_cwd() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    for (query, expected) in [
        ("copy service name", "alpha"),
        ("copy service command", "npm run dev"),
        ("copy service cwd", "/tmp"),
    ] {
        h.ctrl('p');
        for c in query.chars() {
            h.key(KeyCode::Char(c));
        }
        h.key(KeyCode::Enter);
        assert_eq!(h.app.copy_request.take().as_deref(), Some(expected));
    }
}

#[test]
fn descriptions_and_task_metadata_show_in_details_and_task_manager() {
    let (dir, cfg_path) = temp_config_json(
        "desc-tui",
        r#"{"session":"road","services":[{"name":"alpha","cwd":"/tmp","cmd":"sleep 30","description":"Backend API"}],"tasks":[{"name":"migrate","cmd":"echo hi","description":"Apply schema","timeout_secs":30,"retries":2,"env":{"MODE":"fast"}}]}"#,
    );
    let (app, rx) = app_from_path(&cfg_path);
    let mut h = Harness::new(app, rx, 120, 40);
    h.key(KeyCode::Char('i'));
    h.expect_text("description").expect_text("Backend API");
    h.key(KeyCode::Esc);
    h.key(KeyCode::Char('T'));
    h.expect_text("Apply schema")
        .expect_text("timeout: 30s")
        .expect_text("retries: 2")
        .expect_text("env: MODE");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn task_manager_edits_runs_cancels_and_confirms_delete() {
    let (dir, cfg_path) = temp_config_json(
        "tasks",
        r#"{"session":"road","services":[{"name":"alpha","cwd":"/tmp","cmd":"sleep 30"},{"name":"beta","cwd":"/tmp","cmd":"sleep 30"}],"tasks":[{"name":"hello","cmd":"echo hi"}]}"#,
    );
    let (app, rx) = app_from_path(&cfg_path);
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('T'));
    assert!(h.app.task_manager_open);
    h.expect_text("tasks").expect_text("hello");

    h.key(KeyCode::Char('n'));
    assert!(h.app.task_editor.is_some());
    h.expect_text("new task");
    h.key(KeyCode::Enter);
    h.text("dirty");
    h.key(KeyCode::Enter);
    h.key(KeyCode::Esc);
    assert!(h.app.task_editor.is_some());
    h.expect_text("Unsaved task");
    h.key(KeyCode::Esc);
    assert!(h.app.task_editor.is_none());

    h.key(KeyCode::Char('n'));
    h.key(KeyCode::Enter);
    h.text("build");
    h.key(KeyCode::Enter);
    h.key(KeyCode::Char('j'));
    h.key(KeyCode::Enter);
    h.text("echo built");
    h.key(KeyCode::Enter);
    h.ctrl('s');
    assert!(h.app.task_editor.is_none());
    let saved = tux::config::load(&cfg_path).unwrap();
    assert_eq!(saved.tasks.len(), 2);
    assert_eq!(saved.tasks[1].name, "build");
    assert_eq!(h.app.task_manager_selected, 0);

    h.key(KeyCode::Enter);
    let task = h.app.task_request.take().expect("task queued");
    assert_eq!(task.name, "hello");
    h.app.task_started(&task);
    h.app.task_output("hello", "first output".into());
    h.tick();
    h.expect_text("● running").expect_text("first output");

    h.key(KeyCode::Enter);
    assert!(h.app.task_request.is_none());
    assert!(h
        .app
        .status_msg
        .as_ref()
        .is_some_and(|(m, _)| m.contains("already running")));
    h.key(KeyCode::Char('x'));
    assert_eq!(h.app.task_cancel_request.take().as_deref(), Some("hello"));
    h.app.task_finished("hello", 0, true);
    h.tick();
    h.expect_text("◐ cancelled");

    h.app.task_started(&task);
    h.app.task_finished("hello", 7, false);
    h.tick();
    h.expect_text("exit 7");

    h.app.task_started(&task);
    h.app.task_timed_out("hello", 3);
    h.tick();
    h.expect_text("timed out after 3s").expect_text("exit 124");

    h.app.notify = true;
    h.app.notify_request = None;
    h.app.task_started(&task);
    h.app.task_finished("hello", 0, false);
    let (title, body) = h
        .app
        .notify_request
        .take()
        .expect("completion notification");
    assert_eq!(title, "task hello completed");
    assert_eq!(body, "exit code 0");
    h.app.task_started(&task);
    h.app.task_finished("hello", 9, false);
    let (title, body) = h.app.notify_request.take().expect("failure notification");
    assert_eq!(title, "task hello failed");
    assert_eq!(body, "exit code 9");
    h.app.task_started(&task);
    h.app.task_timed_out("hello", 3);
    let (title, body) = h.app.notify_request.take().expect("timeout notification");
    assert_eq!(title, "task hello timed out");
    assert_eq!(body, "after 3s");
    h.app.task_failed(&task, "spawn broke".into());
    let (title, body) = h
        .app
        .notify_request
        .take()
        .expect("startup failure notification");
    assert_eq!(title, "task hello failed");
    assert_eq!(body, "spawn broke");
    h.app.task_started(&task);
    h.app.notify_request = None;
    h.app.task_finished("hello", 0, true);
    assert!(
        h.app.notify_request.is_none(),
        "cancelled tasks stay silent"
    );

    h.key(KeyCode::Char('d'));
    assert_eq!(h.app.task_delete_confirm.as_deref(), Some("hello"));
    h.key(KeyCode::Esc);
    assert!(h.app.task_delete_confirm.is_none());
    assert!(h.app.task_manager_open, "Esc cancels delete, not manager");
    h.key(KeyCode::Char('d'));
    h.key(KeyCode::Char('d'));
    let saved = tux::config::load(&cfg_path).unwrap();
    assert_eq!(saved.tasks.len(), 1);
    assert_eq!(saved.tasks[0].name, "build");
    h.key(KeyCode::Esc);
    assert!(!h.app.task_manager_open);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn output_wrap_pan_filter_and_split_focus_work() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    let long = "0123456789".repeat(20);
    h.msg(capture("%0", &[long.as_str()]));
    h.key(KeyCode::Char('}'));
    assert!(h.app.hscroll > 0);
    h.key(KeyCode::Char('{'));
    assert_eq!(h.app.hscroll, 0);
    h.key(KeyCode::Char('~'));
    assert!(h.app.wrap_logs);
    h.key(KeyCode::Char('}'));
    assert_eq!(h.app.hscroll, 0);
    h.expect_text("line wrap is on");
    h.key(KeyCode::Char('~'));
    assert!(!h.app.wrap_logs);

    h.key(KeyCode::Char('f'));
    assert!(h.app.log_filter_editing);
    h.text("2345");
    h.key(KeyCode::Enter);
    assert_eq!(h.app.log_filter_query, "2345");
    assert!(!h.app.log_filter_editing);
    h.key(KeyCode::Esc);
    assert!(h.app.log_filter_query.is_empty());

    h.key(KeyCode::Char('\\'));
    assert!(h.app.split);
    h.key(KeyCode::Char('|'));
    assert_eq!(h.app.split_neighbor, Some(2));
    assert_eq!(h.app.active_preview_index(), 0);
    h.key(KeyCode::Tab);
    assert!(h.app.split_focus_right);
    assert_eq!(h.app.active_preview_index(), 2);
    h.key(KeyCode::Char('|'));
    assert_eq!(h.app.split_neighbor, Some(1));
    h.key(KeyCode::Tab);
    assert!(!h.app.split_focus_right);
    assert_eq!(h.app.active_preview_index(), 0);
}

#[test]
fn overview_filters_sorts_uses_grid_and_opens_details() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 120, 30);
    assert_eq!(ui::overview_columns(120), 1);
    assert_eq!(ui::overview_columns(166), 2);
    h.key(KeyCode::Char('g'));
    assert_eq!(h.app.overview, Some(0));
    h.key(KeyCode::Down);
    assert_eq!(h.app.overview, Some(1));

    h.resize(166, 30);
    h.key(KeyCode::Esc);
    h.key(KeyCode::Char('g'));
    assert_eq!(h.app.overview, Some(0));
    h.key(KeyCode::Down);
    assert_eq!(h.app.overview, Some(2), "two-column grid moves two rows");

    h.key(KeyCode::Char('f'));
    assert_eq!(h.app.overview_filter, 1);
    assert_eq!(h.app.overview_indices(), vec![0]);
    assert_eq!(h.app.overview, Some(0));
    h.key(KeyCode::Char('f'));
    assert_eq!(h.app.overview_indices(), vec![2]);
    assert_eq!(h.app.overview, Some(2));
    h.key(KeyCode::Char('f'));
    assert_eq!(h.app.overview_indices(), vec![1]);
    h.key(KeyCode::Char('f'));
    assert_eq!(h.app.overview_filter, 0);

    h.key(KeyCode::Char('o'));
    assert_eq!(h.app.overview_sort, 1);
    assert_eq!(h.app.overview_indices(), vec![0, 1, 2]);
    h.key(KeyCode::Char('o'));
    assert_eq!(h.app.overview_sort, 2);
    assert_eq!(h.app.overview_indices(), vec![0, 2, 1]);
    h.key(KeyCode::Char('i'));
    assert!(h.app.details_open);
    assert!(h.app.overview.is_none());
    assert_eq!(h.app.selected, 0);
    h.key(KeyCode::Char('?'));
    assert!(h.app.help_open);
    assert_eq!(h.app.help_context.as_deref(), Some("details"));
    h.expect_text("This screen: service details");
    h.key(KeyCode::Esc);
    assert!(!h.app.help_open);
    assert!(h.app.details_open, "context help closes back to details");
    h.key(KeyCode::Esc);
    assert!(!h.app.details_open);
}

#[test]
fn workspace_picker_filters_with_letters_and_delete_removes() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);
    let entries = vec![
        WorkspaceEntry {
            path: PathBuf::from("/tmp/ws/delta/tux.json"),
            session: "delta".into(),
            services: 2,
        },
        WorkspaceEntry {
            path: PathBuf::from("/tmp/ws/zeta/tux.json"),
            session: "zeta".into(),
            services: 1,
        },
    ];
    h.app.open_workspace_picker(entries);
    h.tick();
    h.key(KeyCode::Char('d'));
    assert_eq!(h.app.workspace_picker.as_ref().unwrap().query, "d");
    assert_eq!(h.app.workspace_picker.as_ref().unwrap().entries.len(), 2);
    assert_eq!(
        h.app.workspace_picker.as_ref().unwrap().visible_indices(),
        vec![0]
    );
    h.ctrl('u');
    assert_eq!(h.app.workspace_picker.as_ref().unwrap().entries.len(), 2);
    h.key(KeyCode::Char('j'));
    h.key(KeyCode::Delete);
    let picker = h.app.workspace_picker.as_ref().unwrap();
    assert_eq!(picker.entries.len(), 1);
    assert_eq!(picker.entries[0].session, "delta");
    assert!(h
        .app
        .status_msg
        .as_ref()
        .is_some_and(|(m, _)| m.contains("removed workspace")));
    h.key(KeyCode::Char('d'));
    h.key(KeyCode::Esc);
    assert_eq!(h.app.workspace_picker.as_ref().unwrap().query, "");
    h.key(KeyCode::Esc);
    assert!(h.app.workspace_picker.is_none());
}

#[test]
fn keymap_editor_filters_by_action_and_scope() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('K'));
    assert!(h.app.keymap_editor.is_some());
    h.key(KeyCode::Char('/'));
    h.text("editor");
    let ed = h.app.keymap_editor.as_ref().unwrap();
    assert_eq!(ed.query, "editor");
    let visible = ed.visible_actions();
    assert!(!visible.is_empty());
    assert!(visible.iter().all(|&i| {
        let action = tux::config::KEYMAP_ACTIONS[i];
        action.contains("editor") || tux::config::key_scope(action) == tux::config::KeyScope::Editor
    }));
    h.key(KeyCode::Enter);
    assert!(!h.app.keymap_editor.as_ref().unwrap().filter_editing);
    h.expect_text("SERVICE EDITOR");
    h.key(KeyCode::Esc);
    assert!(h.app.keymap_editor.is_none());
}

#[test]
fn message_history_shows_metadata_filters_copies_and_clears() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 100, 30);
    h.app.set_msg("alpha: started ok");
    h.advance(Duration::from_secs(2));
    h.app.set_msg("beta: crashed boom");
    h.key(KeyCode::Char('m'));
    assert!(h.app.messages_open);
    h.expect_text("alpha")
        .expect_text("beta")
        .expect_text("tux");
    h.key(KeyCode::Char('/'));
    h.text("alpha");
    h.key(KeyCode::Enter);
    h.expect_text("1 match");
    h.key(KeyCode::Char('y'));
    let copied = h.app.copy_request.take().expect("copied messages");
    assert!(copied.contains("started ok"), "{copied}");
    assert!(!copied.contains("crashed boom"), "{copied}");
    h.key(KeyCode::Char('c'));
    assert!(h.app.msg_history.is_empty());
    h.expect_text("no messages yet");
    h.key(KeyCode::Esc);
    assert!(!h.app.messages_open);
}

#[test]
fn overlay_mouse_scrolls_and_clicks_profile_rows() {
    let (dir, cfg_path) = temp_config_json(
        "mouse-profile",
        r#"{"session":"road","profiles":{"backend":["beta"]},"services":[{"name":"alpha","cwd":"/tmp","cmd":"sleep 30"},{"name":"beta","cwd":"/tmp","cmd":"sleep 30"}]}"#,
    );
    let (app, rx) = app_from_path(&cfg_path);
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('?'));
    assert!(h.app.help_open);
    h.mouse(MouseEventKind::ScrollDown, 10, 10);
    assert_eq!(h.app.help_scroll, 3);
    h.mouse(MouseEventKind::ScrollUp, 10, 10);
    assert_eq!(h.app.help_scroll, 0);
    // Help popup scrollbar sits at column 78, rows 8..24; lower half pages down.
    h.mouse(MouseEventKind::Down(MouseButton::Left), 78, 16);
    assert_eq!(h.app.help_scroll, 24, "scrollbar click pages by 8 steps");
    h.key(KeyCode::Esc);
    assert!(!h.app.help_open);

    h.key(KeyCode::Char('P'));
    assert!(h.app.profile_picker.is_some());
    let row = h
        .screen()
        .lines()
        .position(|line| line.contains("backend"))
        .expect("backend row visible") as u16;
    h.mouse(MouseEventKind::Down(MouseButton::Left), 30, row);
    assert_eq!(h.app.profile_picker.as_ref().unwrap().selected, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn task_dependencies_render_in_editor_and_manager_and_form_plan() {
    let (dir, cfg_path) = temp_config_json(
        "task-deps",
        r#"{"session":"road","services":[{"name":"alpha","cwd":"/tmp","cmd":"sleep 30"},{"name":"beta","cwd":"/tmp","cmd":"sleep 30"}],"tasks":[{"name":"base","cmd":"echo base"},{"name":"target","cmd":"echo target","depends_on":["base"]}]}"#,
    );
    let (app, rx) = app_from_path(&cfg_path);
    let mut h = Harness::new(app, rx, 100, 30);
    let plan: Vec<String> = h
        .app
        .task_run_plan("target")
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(plan, vec!["base", "target"]);
    h.key(KeyCode::Char('T'));
    h.key(KeyCode::Char('j'));
    h.tick();
    h.expect_text("deps: base");
    h.key(KeyCode::Char('e'));
    assert!(h.app.task_editor.is_some());
    h.expect_text("depends_on").expect_text("base");
    h.key(KeyCode::Esc);
    h.key(KeyCode::Esc);
    assert!(h.app.task_editor.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unicode_width_helpers_account_for_wide_chars() {
    assert_eq!(ui::display_width("abc"), 3);
    assert_eq!(ui::display_width("日本語"), 6);
    assert_eq!(ui::display_width("a日b"), 4);
}

#[test]
fn snapshot_persists_profile_wrap_filter_and_task_selection() {
    let (dir, cfg_path) = temp_config_json(
        "snapshot-phase",
        r#"{"session":"road","profiles":{"backend":["beta"]},"services":[{"name":"alpha","cwd":"/tmp","cmd":"sleep 30"},{"name":"beta","cwd":"/tmp","cmd":"sleep 30"}],"tasks":[{"name":"hello","cmd":"echo hi"},{"name":"build","cmd":"echo build"}]}"#,
    );
    let (app, rx) = app_from_path(&cfg_path);
    let mut h = Harness::new(app, rx, 120, 30);
    h.key(KeyCode::Char('P'));
    h.key(KeyCode::Char('j'));
    h.key(KeyCode::Enter);
    assert_eq!(h.app.active_profile.as_deref(), Some("backend"));
    h.key(KeyCode::Char('~'));
    assert!(h.app.wrap_logs);
    h.key(KeyCode::Char('\\'));
    assert!(h.app.split);
    h.key(KeyCode::Char('|'));
    assert_eq!(h.app.split_neighbor, Some(0));
    h.app.services[1].state = ServiceState::Running("node".into());
    h.key(KeyCode::Char('g'));
    h.key(KeyCode::Char('f'));
    h.key(KeyCode::Char('o'));
    h.key(KeyCode::Esc);
    h.key(KeyCode::Char('f'));
    h.text("line");
    h.key(KeyCode::Enter);
    assert_eq!(h.app.log_filter_query, "line");
    h.key(KeyCode::Char('T'));
    h.key(KeyCode::Char('j'));
    h.key(KeyCode::Esc);
    assert_eq!(h.app.task_manager_selected, 1);
    h.app.save_snapshot();

    let snap_path = tux::snapshot::path_for(&cfg_path);
    let saved = tux::snapshot::load(&snap_path).expect("snapshot written");
    assert_eq!(saved.profile, "backend");
    assert!(saved.wrap);
    assert_eq!(saved.split_neighbor, "alpha");
    assert_eq!(saved.overview_filter, 1);
    assert_eq!(saved.overview_sort, 1);
    assert_eq!(saved.task_selected, "build");
    assert_eq!(saved.log_filter, "line");

    h.app.active_profile = None;
    h.app.wrap_logs = false;
    h.app.split = false;
    h.app.split_neighbor = None;
    h.app.overview_filter = 0;
    h.app.overview_sort = 0;
    h.app.task_manager_selected = 0;
    h.app.log_filter_query.clear();
    h.app.selected = 0;
    h.app.restore_snapshot();
    assert_eq!(h.app.active_profile.as_deref(), Some("backend"));
    assert_eq!(h.app.selected, 1);
    assert!(h.app.wrap_logs);
    assert!(h.app.split);
    assert_eq!(h.app.split_neighbor, Some(0));
    assert_eq!(h.app.overview_filter, 1);
    assert_eq!(h.app.overview_sort, 1);
    assert_eq!(h.app.task_manager_selected, 1);
    assert_eq!(h.app.log_filter_query, "line");
    h.check_invariants();
    let _ = std::fs::remove_dir_all(&dir);
}
