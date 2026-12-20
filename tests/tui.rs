use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::style::{Color, Modifier};
use ratatui::text::{Line, Text};
use ratatui::Terminal;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};
use tux::app::{App, Focus, Mode, Preview};
use tux::config::{Config, ServiceCfg};
use tux::poller::{PollCmd, PollMsg};
use tux::state::{max_scroll, Op, ServiceState};
use tux::tmux::{PaneObs, Tmux};
use tux::ui;

enum Ev {
    Key(KeyCode, KeyModifiers),
    Resize(u16, u16),
    Tick,
    Msg(PollMsg),
    Mouse(MouseEventKind, u16, u16),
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
                self.app.handle_mouse(
                    MouseEvent {
                        kind,
                        column,
                        row,
                        modifiers: KeyModifiers::NONE,
                    },
                    self.now,
                );
            }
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
    fn advance(&mut self, d: Duration) {
        self.now += d;
    }

    fn screen(&self) -> String {
        self.term.backend().to_string()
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
        insta::assert_snapshot!(format!("{:02}_{label}", self.cycle), self.screen());
        self
    }
}

fn svc(name: &str) -> ServiceCfg {
    ServiceCfg {
        name: name.into(),
        cwd: PathBuf::from("/tmp"),
        cmd: "npm run dev".into(),
        autostart: false,
        stop_timeout_secs: 2,
        env: Vec::new(),
    }
}

fn fixture_config() -> Config {
    Config {
        path: PathBuf::from("/tmp/demo/tux.yaml"),
        session: "demo".into(),
        socket: Some(format!("tux-unit-{}", std::process::id())),
        detach_key: "C-q".into(),
        stop_timeout_secs: 2,
        preview_lines: 500,
        services: vec![svc("alpha"), svc("beta"), svc("gamma")],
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
    let (tx, rx) = mpsc::channel();
    let mut app = App::new(
        &cfg,
        vec![
            Some(("@0".into(), "%0".into())),
            Some(("@1".into(), "%1".into())),
            None,
        ],
        Tmux::new(cfg.socket.clone()),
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
    h.expect_text("focus services");

    h.key(KeyCode::Tab);
    assert_eq!(h.app.focus, Focus::Preview);
    h.expect_text("focus output");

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
    h.expect_text("Search:").expect_text("Esc closes");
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
    h.expect_text("kill session + services");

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
    assert_eq!(sidebar_border.symbol(), "╔");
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
    assert_eq!(stage_border.symbol(), "╔");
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
    assert_eq!(stage_border.symbol(), "╔");
    assert_eq!(stage_border.style().fg, Some(Color::Yellow));
    assert!(stage_border.style().add_modifier.contains(Modifier::BOLD));
    let console_border = h.term.backend().buffer()[(31, 7)].clone();
    assert_eq!(console_border.symbol(), "╔");
    assert_eq!(console_border.style().fg, Some(Color::Yellow));
    assert!(console_border.style().add_modifier.contains(Modifier::BOLD));
}

#[test]
fn enter_requests_attach_only_when_ids_exist() {
    let (app, rx) = fixture_app();
    let mut h = Harness::new(app, rx, 80, 24);
    h.key(KeyCode::Enter);
    assert_eq!(h.app.attach_request, Some(0));
    assert!(!h.app.interactive);

    h.app.attach_request = None;
    h.key(KeyCode::Char('3'));
    h.key(KeyCode::Enter);
    assert_eq!(h.app.attach_request, None);
    h.expect_text("service is missing: press s to recreate it");
}

#[test]
fn invalid_service_actions_report_without_touching_tmux() {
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
        Tmux::new(cfg.socket.clone()),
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

    h.msg(PollMsg::Error("tmux exploded".into()));
    assert!(h
        .app
        .services
        .iter()
        .all(|s| s.state == ServiceState::Unknown));
    h.expect_text("tmux exploded");
    h.expect_text("Can't reach tmux.");
    h.snap("poll_error");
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
    h.expect_text("focus output")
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
        Tmux::new(cfg.socket.clone()),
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

    h.msg(PollMsg::Error("tmux exploded".into()));
    h.expect_text("tmux exploded").snap("error");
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
    assert_eq!(stage[(0, 1)].symbol(), "╔");
    assert_eq!(stage[(59, 1)].symbol(), "╗");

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
    h.expect_text("enter attach")
        .expect_text("restart")
        .expect_text("enter acts on services");
    h.key(KeyCode::Tab);
    h.expect_text("enter type")
        .expect_text("enter types into output")
        .expect_no_text("enter acts on services");
    h.key(KeyCode::Enter);
    assert!(h.app.interactive);
    h.expect_text("typing")
        .expect_text("alpha ›")
        .expect_text("keys go to pane");
    h.key(KeyCode::Esc);
    h.expect_no_text("keys go to pane");
}

#[test]
fn help_uses_configured_detach_key_label() {
    let (mut app, rx) = fixture_app();
    app.detach_key = "M-x".into();
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('?'));
    for c in "detach".chars() {
        h.key(KeyCode::Char(c));
    }
    h.expect_text("Alt+x").expect_no_text("Ctrl+q");

    let (mut app, rx) = fixture_app();
    app.detach_key = "F5".into();
    let mut h = Harness::new(app, rx, 100, 30);
    h.key(KeyCode::Char('?'));
    for c in "detach".chars() {
        h.key(KeyCode::Char(c));
    }
    h.expect_text("F5").expect_no_text("Ctrl+q");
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
    h.expect_no_text("Can't reach tmux.");

    h.msg(capture("%0", &["old", "recovered"]));
    h.expect_text("recovered");
    assert_eq!(h.app.services[0].preview.lines, 2);
    h.advance(Duration::from_secs(4));
    h.tick();
    h.expect_no_text("preview capture failed: boom");
    h.expect_text("enter attach");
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
    h.msg(PollMsg::Error("tmux gone".into()));
    assert_eq!(h.app.services[0].state, ServiceState::Unknown);
    h.expect_no_text("stopping");
    h.expect_text("unknown");
    h.expect_text("Can't reach tmux.");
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
