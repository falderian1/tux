use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::style::{Color, Modifier};
use ratatui::text::{Line, Text};
use ratatui::Terminal;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};
use tux::app::{App, Focus, Mode, Preview};
use tux::backend::{Backend, PaneObs};
use tux::config::{Config, ServiceCfg};
use tux::external_editor::{self, EditOutcome, EditRequest, EditTarget, ValidationContext};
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
        shell: None,
        groups: Vec::new(),
        depends_on: Vec::new(),
        port: None,
        url: None,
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
        theme: Default::default(),
        theme_overrides: Default::default(),
        severity: Vec::new(),
        notify: false,
        profiles: Default::default(),
        keymap: Default::default(),
        active_profile: None,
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

fn app_from_path(cfg_path: &PathBuf) -> (App, Receiver<PollCmd>) {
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
