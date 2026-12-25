use crate::backend::PaneObs;
use ratatui::style::Style;
use ratatui::text::{Line, Span, Text};
use std::time::{Duration, Instant};

/// Number of CPU samples kept per service for the hero sparkline.
pub const CPU_HISTORY_LEN: usize = 10;

#[derive(Debug, Clone, PartialEq)]
pub enum ServiceState {
    Missing,
    Idle,
    Running(String),
    Crashed(i32),
    Unknown,
}

/// Map a command's recorded exit code to the state shown while its shell is
/// back at the prompt. Ctrl+C (130) is an intentional stop, not a crash.
pub fn state_from_exit(code: i32) -> ServiceState {
    match code {
        0 | 130 => ServiceState::Idle,
        code => ServiceState::Crashed(code),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Op {
    None,
    Stopping { since: Instant, restart: bool },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Start,
    SendCtrlC,
    SlowNotice { secs: u64 },
}

pub fn is_shell_name(cmd: &str, shell_env: Option<&str>) -> bool {
    let base = basename(cmd);
    const SHELLS: &[&str] = &[
        "sh", "bash", "zsh", "fish", "nu", "dash", "ksh", "tcsh", "csh", "pwsh", "xonsh",
    ];
    if SHELLS.contains(&base) {
        return true;
    }
    if let Some(sh) = shell_env {
        if basename(sh) == base && !base.is_empty() {
            return true;
        }
    }
    false
}

pub fn basename(cmd: &str) -> &str {
    let stripped = cmd.strip_prefix('-').unwrap_or(cmd);
    stripped.rsplit('/').next().unwrap_or(stripped)
}

pub fn classify_with(obs: Option<&PaneObs>, shell_env: Option<&str>) -> ServiceState {
    let Some(o) = obs else {
        return ServiceState::Missing;
    };
    if o.dead {
        return ServiceState::Missing;
    }
    match o.shell_in_foreground {
        Some(true) => ServiceState::Idle,
        Some(false) => ServiceState::Running(basename(&o.command).to_string()),
        None => {
            if is_shell_name(&o.command, shell_env) {
                ServiceState::Idle
            } else {
                ServiceState::Running(basename(&o.command).to_string())
            }
        }
    }
}

pub fn classify(obs: Option<&PaneObs>) -> ServiceState {
    let shell_env = std::env::var("SHELL").ok();
    classify_with(obs, shell_env.as_deref())
}

/// Pure status/restart transition. Called for each fresh observation.
/// `observed` is the state newly classified from the pane list.
pub fn advance(
    _state: ServiceState,
    op: Op,
    observed: ServiceState,
    now: Instant,
    timeout: Duration,
) -> (ServiceState, Op, Vec<Action>) {
    if matches!(observed, ServiceState::Missing) {
        return (ServiceState::Missing, Op::None, vec![]);
    }
    if matches!(observed, ServiceState::Unknown) {
        return (ServiceState::Unknown, op, vec![]);
    }
    match op {
        Op::None => (observed, Op::None, vec![]),
        Op::Stopping { since, restart } => match observed {
            ServiceState::Idle | ServiceState::Crashed(_) => {
                if restart {
                    (ServiceState::Idle, Op::None, vec![Action::Start])
                } else {
                    (ServiceState::Idle, Op::None, vec![])
                }
            }
            ServiceState::Running(cmd) => {
                let st = ServiceState::Running(cmd);
                let elapsed = now.saturating_duration_since(since);
                if elapsed > timeout {
                    (
                        st,
                        op,
                        vec![Action::SlowNotice {
                            secs: elapsed.as_secs(),
                        }],
                    )
                } else {
                    (st, op, vec![])
                }
            }
            other => (other, op, vec![]),
        },
    }
}

/// Key `r` (restart) plan. Returns new op and actions to execute.
pub fn restart_key(state: &ServiceState, _op: Op, now: Instant) -> (Op, Vec<Action>) {
    match state {
        ServiceState::Running(_) => (
            Op::Stopping {
                since: now,
                restart: true,
            },
            vec![Action::SendCtrlC],
        ),
        ServiceState::Idle | ServiceState::Missing | ServiceState::Crashed(_) => {
            (Op::None, vec![Action::Start])
        }
        ServiceState::Unknown => (_op, vec![]),
    }
}

/// Key `x` plan. Returns error message when not applicable.
pub fn stop_key(state: &ServiceState, op: Op, now: Instant) -> Result<(Op, Vec<Action>), String> {
    match state {
        ServiceState::Running(_) => {
            let restart = matches!(op, Op::Stopping { restart: true, .. });
            Ok((
                Op::Stopping {
                    since: now,
                    restart,
                },
                vec![Action::SendCtrlC],
            ))
        }
        ServiceState::Idle | ServiceState::Missing | ServiceState::Crashed(_) => {
            Err("not running".into())
        }
        ServiceState::Unknown => Err("session unreachable".into()),
    }
}

/// Key `s` plan.
pub fn start_key(state: &ServiceState) -> Result<Vec<Action>, String> {
    match state {
        ServiceState::Running(_) => Err("already running".into()),
        ServiceState::Idle | ServiceState::Missing | ServiceState::Crashed(_) => {
            Ok(vec![Action::Start])
        }
        ServiceState::Unknown => Err("session unreachable".into()),
    }
}

// ---- scroll math ----

pub fn max_scroll(total: usize, viewport: usize) -> usize {
    total.saturating_sub(viewport)
}

pub fn clamp_scroll(offset: usize, total: usize, viewport: usize) -> usize {
    offset.min(max_scroll(total, viewport))
}

/// Visible line range [start, end) for given scroll_from_bottom.
pub fn visible_range(total: usize, viewport: usize, offset: usize) -> (usize, usize) {
    let off = clamp_scroll(offset, total, viewport);
    let end = total.saturating_sub(off);
    let start = end.saturating_sub(viewport);
    (start, end)
}

pub fn scroll_up(offset: usize, total: usize, viewport: usize, step: usize) -> usize {
    clamp_scroll(offset.saturating_add(step), total, viewport)
}

pub fn scroll_down(offset: usize, total: usize, viewport: usize, step: usize) -> usize {
    clamp_scroll(offset.saturating_sub(step), total, viewport)
}

pub fn scroll_home(total: usize, viewport: usize) -> usize {
    max_scroll(total, viewport)
}

fn capture_line_eq(a: &Line<'_>, b: &Line<'_>) -> bool {
    a.spans
        .iter()
        .flat_map(|s| s.content.chars())
        .eq(b.spans.iter().flat_map(|s| s.content.chars()))
}

fn capture_slice_eq(a: &[Line<'_>], b: &[Line<'_>]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| capture_line_eq(x, y))
}

/// Count lines appended to a capture since the previous one. When the capture
/// window is capped the oldest lines drop off, so match the old suffix against
/// the new prefix instead of relying on line-count deltas alone.
pub fn appended_lines(old: &Text<'_>, new: &Text<'_>) -> usize {
    let old_lines = &old.lines;
    let new_lines = &new.lines;
    let old_n = old_lines.len();
    let new_n = new_lines.len();
    if old_n == 0 {
        return new_n;
    }
    if new_n == 0 {
        return 0;
    }
    for overlap in (1..=old_n.min(new_n)).rev() {
        if capture_slice_eq(&old_lines[old_n - overlap..], &new_lines[..overlap]) {
            return new_n - overlap;
        }
    }
    new_n.saturating_sub(old_n)
}

/// Case-insensitive ASCII subsequence score. Higher is better; None = no match.
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let needle: Vec<char> = query.chars().map(|c| c.to_ascii_lowercase()).collect();
    let hay: Vec<char> = candidate.chars().map(|c| c.to_ascii_lowercase()).collect();
    let mut qi = 0usize;
    let mut score = 0i32;
    let mut last: Option<usize> = None;
    for (ci, &ch) in hay.iter().enumerate() {
        if ch != needle[qi] {
            continue;
        }
        score += 10;
        if last.is_some_and(|l| l + 1 == ci) {
            score += 20;
        }
        if ci == 0 && qi == 0 {
            score += 8;
        }
        last = Some(ci);
        qi += 1;
        if qi == needle.len() {
            return Some(score - (ci as i32) / 2);
        }
    }
    None
}

/// Case-insensitive (ASCII) substring byte ranges within a single plain line.
pub fn match_ranges(plain: &str, query: &str) -> Vec<(usize, usize)> {
    if query.is_empty() {
        return Vec::new();
    }
    let hay = plain.to_ascii_lowercase();
    let needle = query.to_ascii_lowercase();
    hay.match_indices(&needle)
        .map(|(start, matched)| (start, start + matched.len()))
        .collect()
}

/// Indices of lines in `text` containing at least one match for `query`.
pub fn matching_lines(text: &Text<'_>, query: &str) -> Vec<usize> {
    if query.is_empty() {
        return Vec::new();
    }
    text.lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| {
            let plain: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            (!match_ranges(&plain, query).is_empty()).then_some(idx)
        })
        .collect()
}

// ---- ANSI / text helpers ----

pub fn strip_ansi(bytes: &[u8]) -> String {
    let s = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some('(') | Some(')') | Some('*') | Some('+') => {
                    // Character-set designators: ESC ( B, ESC ) 0, etc.
                    chars.next();
                    chars.next();
                }
                Some('[') => {
                    chars.next();
                    while let Some(&n) = chars.peek() {
                        chars.next();
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(n) = chars.next() {
                        if n == '\x07' {
                            break;
                        }
                        if n == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c != '\r' {
            out.push(c);
        }
    }
    out
}

pub fn plain_text_to_text(s: &str) -> Text<'static> {
    let lines: Vec<Line<'static>> = s
        .split('\n')
        .map(|l| Line::from(Span::styled(l.to_string(), Style::default())))
        .collect();
    Text::from(lines)
}

pub fn line_is_blank(line: &Line) -> bool {
    line.spans.iter().all(|s| s.content.trim().is_empty())
}

/// Trim trailing blank lines from a Text in place and return its line count.
pub fn trim_trailing_blanks(text: &mut Text<'static>) -> usize {
    while text.lines.len() > 1 && text.lines.last().map(|l| line_is_blank(l)).unwrap_or(false) {
        text.lines.pop();
    }
    if text.lines.len() == 1 && line_is_blank(&text.lines[0]) {
        text.lines[0] = Line::from("");
    }
    text.lines.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(cmd: &str, fg: Option<bool>, dead: bool) -> PaneObs {
        PaneObs {
            pane_id: "%1".into(),
            window_id: "@1".into(),
            window_name: "w".into(),
            pid: 10,
            dead,
            command: cmd.into(),
            shell_in_foreground: fg,
        }
    }

    #[test]
    fn classify_paths() {
        assert_eq!(classify_with(None, None), ServiceState::Missing);
        assert_eq!(
            classify_with(Some(&obs("node", Some(false), false)), None),
            ServiceState::Running("node".into())
        );
        assert_eq!(
            classify_with(Some(&obs("node", Some(true), false)), None),
            ServiceState::Idle
        );
        assert_eq!(
            classify_with(Some(&obs("node", None, false)), None),
            ServiceState::Running("node".into())
        );
        assert_eq!(
            classify_with(Some(&obs("bash", None, false)), None),
            ServiceState::Idle
        );
        assert_eq!(
            classify_with(Some(&obs("-zsh", None, false)), None),
            ServiceState::Idle
        );
        assert_eq!(
            classify_with(Some(&obs("/usr/bin/nu", None, false)), None),
            ServiceState::Idle
        );
        assert_eq!(
            classify_with(Some(&obs("mysh", None, false)), Some("/bin/mysh")),
            ServiceState::Idle
        );
        assert_eq!(
            classify_with(Some(&obs("/opt/x/start.sh", None, false)), Some("/bin/zsh")),
            ServiceState::Running("start.sh".into())
        );
        assert_eq!(
            classify_with(Some(&obs("bash", None, true)), None),
            ServiceState::Missing
        );
    }

    #[test]
    fn classifies_fish_and_nushell_login_shells() {
        for cmd in [
            "fish",
            "-fish",
            "/usr/bin/fish",
            "/opt/homebrew/bin/fish",
            "nu",
            "-nu",
            "/usr/bin/nu",
            "/usr/local/bin/nu",
        ] {
            assert_eq!(
                classify_with(Some(&obs(cmd, None, false)), None),
                ServiceState::Idle,
                "{cmd}"
            );
        }
        assert_eq!(
            classify_with(
                Some(&obs("/opt/custom/myshell", None, false)),
                Some("/opt/custom/myshell")
            ),
            ServiceState::Idle
        );
        assert_eq!(
            classify_with(Some(&obs("node", None, false)), Some("/usr/bin/nu")),
            ServiceState::Running("node".into())
        );
        assert_eq!(
            classify_with(Some(&obs("fish", Some(false), false)), None),
            ServiceState::Running("fish".into())
        );
    }

    fn r(cmd: &str) -> ServiceState {
        ServiceState::Running(cmd.into())
    }

    #[test]
    fn restart_key_table() {
        let now = Instant::now();
        // Running -> stopping + C-c
        let (op, acts) = restart_key(&r("node"), Op::None, now);
        assert!(matches!(op, Op::Stopping { restart: true, .. }));
        assert_eq!(acts, vec![Action::SendCtrlC]);
        // Idle -> start
        let (_, acts) = restart_key(&ServiceState::Idle, Op::None, now);
        assert_eq!(acts, vec![Action::Start]);
        // Missing -> start (recreate handled by app)
        let (_, acts) = restart_key(&ServiceState::Missing, Op::None, now);
        assert_eq!(acts, vec![Action::Start]);
        // Stopping -> C-c again, reset timer, keep restart
        let since = now - Duration::from_secs(5);
        let (op, acts) = restart_key(
            &r("node"),
            Op::Stopping {
                since,
                restart: true,
            },
            now,
        );
        assert_eq!(acts, vec![Action::SendCtrlC]);
        match op {
            Op::Stopping { since: s, restart } => {
                assert!(s >= since);
                assert!(restart);
            }
            _ => panic!("expected stopping"),
        }
    }

    #[test]
    fn stop_key_rules() {
        let now = Instant::now();
        let (op, acts) = stop_key(&r("node"), Op::None, now).unwrap();
        assert!(matches!(op, Op::Stopping { restart: false, .. }));
        assert_eq!(acts, vec![Action::SendCtrlC]);
        assert!(stop_key(&ServiceState::Idle, Op::None, now).is_err());
        // Stopping keeps counting, resets timer
        let old = now - Duration::from_secs(3);
        let (op, _) = stop_key(
            &r("node"),
            Op::Stopping {
                since: old,
                restart: true,
            },
            now,
        )
        .unwrap();
        match op {
            Op::Stopping { since, restart } => {
                assert_eq!(since, now);
                assert!(restart);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn crash_state_and_exit_codes() {
        assert_eq!(state_from_exit(0), ServiceState::Idle);
        assert_eq!(state_from_exit(130), ServiceState::Idle);
        assert_eq!(state_from_exit(1), ServiceState::Crashed(1));
        assert_eq!(state_from_exit(127), ServiceState::Crashed(127));

        let now = Instant::now();
        let crashed = ServiceState::Crashed(7);
        let (_, acts) = restart_key(&crashed, Op::None, now);
        assert_eq!(acts, vec![Action::Start]);
        assert_eq!(start_key(&crashed), Ok(vec![Action::Start]));
        assert!(stop_key(&crashed, Op::None, now).is_err());

        let timeout = Duration::from_secs(15);
        let (st, op, acts) = advance(crashed.clone(), Op::None, crashed.clone(), now, timeout);
        assert_eq!(st, crashed);
        assert_eq!(op, Op::None);
        assert!(acts.is_empty());

        let (st, op, acts) = advance(
            r("node"),
            Op::Stopping {
                since: now,
                restart: false,
            },
            crashed,
            now,
            timeout,
        );
        assert_eq!(st, ServiceState::Idle);
        assert_eq!(op, Op::None);
        assert!(acts.is_empty());
    }

    #[test]
    fn advance_state_machine() {
        let now = Instant::now();
        let timeout = Duration::from_secs(15);
        // Stopping restart:true + Idle -> Start, op cleared
        let since = now - Duration::from_secs(1);
        let (st, op, acts) = advance(
            r("node"),
            Op::Stopping {
                since,
                restart: true,
            },
            ServiceState::Idle,
            now,
            timeout,
        );
        assert_eq!(st, ServiceState::Idle);
        assert_eq!(op, Op::None);
        assert_eq!(acts, vec![Action::Start]);
        // Stopping restart:false + Idle -> just clear
        let (_, op, acts) = advance(
            r("node"),
            Op::Stopping {
                since,
                restart: false,
            },
            ServiceState::Idle,
            now,
            timeout,
        );
        assert_eq!(op, Op::None);
        assert!(acts.is_empty());
        // Still running, within timeout
        let (_, op, acts) = advance(
            r("node"),
            Op::Stopping {
                since,
                restart: false,
            },
            r("node"),
            now,
            timeout,
        );
        assert!(matches!(op, Op::Stopping { .. }));
        assert!(acts.is_empty());
        // Slow stop past timeout
        let old = now - Duration::from_secs(20);
        let (_, op, acts) = advance(
            r("node"),
            Op::Stopping {
                since: old,
                restart: false,
            },
            r("node"),
            now,
            timeout,
        );
        assert!(matches!(op, Op::Stopping { .. }));
        assert_eq!(acts, vec![Action::SlowNotice { secs: 20 }]);
        // Pane vanished -> Missing, op cleared
        let (st, op, _) = advance(
            r("node"),
            Op::Stopping {
                since,
                restart: true,
            },
            ServiceState::Missing,
            now,
            timeout,
        );
        assert_eq!(st, ServiceState::Missing);
        assert_eq!(op, Op::None);
        // Unknown keeps op
        let (st, op, _) = advance(
            r("node"),
            Op::Stopping {
                since,
                restart: true,
            },
            ServiceState::Unknown,
            now,
            timeout,
        );
        assert_eq!(st, ServiceState::Unknown);
        assert!(matches!(op, Op::Stopping { .. }));
    }

    #[test]
    fn scroll_math() {
        assert_eq!(clamp_scroll(999, 100, 20), 80);
        assert_eq!(visible_range(100, 20, 0), (80, 100));
        assert_eq!(visible_range(100, 20, 80), (0, 20));
        assert_eq!(visible_range(10, 20, 0), (0, 10));
        assert_eq!(scroll_up(0, 100, 20, 20), 20);
        assert_eq!(scroll_down(20, 100, 20, 20), 0);
        assert_eq!(scroll_home(100, 20), 80);
        assert_eq!(scroll_home(10, 20), 0);
    }

    #[test]
    fn appended_lines_detects_growth_and_capped_shift() {
        fn text(items: &[&str]) -> Text<'static> {
            Text::from(
                items
                    .iter()
                    .map(|s| Line::from((*s).to_string()))
                    .collect::<Vec<_>>(),
            )
        }
        let old = text(&["a", "b", "c", "d", "e"]);
        let grown = text(&["a", "b", "c", "d", "e", "f"]);
        let shifted = text(&["c", "d", "e", "f", "g"]);
        assert_eq!(appended_lines(&old, &grown), 1);
        assert_eq!(appended_lines(&old, &shifted), 2);
        assert_eq!(appended_lines(&old, &old), 0);
        assert_eq!(
            appended_lines(&old, &text(&["x", "y", "z", "w", "v", "u"])),
            1
        );
    }

    #[test]
    fn fuzzy_scores_subsequences() {
        assert_eq!(fuzzy_score("", "anything"), Some(0));
        assert!(fuzzy_score("db", "messages-db").is_some());
        assert!(fuzzy_score("al", "alpha").is_some());
        assert!(fuzzy_score("al", "beta").is_none());
        assert!(fuzzy_score("zz", "messages-db").is_none());
        assert!(fuzzy_score("mdb", "messages-db").is_some());
    }

    #[test]
    fn search_finds_case_insensitive_ranges_and_lines() {
        assert!(match_ranges("abc", "").is_empty());
        assert_eq!(
            match_ranges("Error error ERROR", "error"),
            vec![(0, 5), (6, 11), (12, 17)]
        );
        assert_eq!(match_ranges("foobar", "oba"), vec![(2, 5)]);
        let text = Text::from(vec![
            Line::from("ok"),
            Line::from("an Error here"),
            Line::from("nothing"),
            Line::from("error again"),
        ]);
        assert_eq!(matching_lines(&text, "ERROR"), vec![1, 3]);
        assert!(matching_lines(&text, "").is_empty());
    }

    #[test]
    fn strips_ansi_fallback() {
        let s = strip_ansi(b"\x1b[31mred\x1b[0m plain\r\n");
        assert_eq!(s, "red plain\n");
        let s = strip_ansi(b"\x1b(Bred\x1b)0\x1b[0m\n");
        assert_eq!(s, "red\n");
    }

    #[test]
    fn trims_trailing_blank_lines() {
        let mut t = plain_text_to_text("a\nb\n   \n\x00\n");
        let mut t2 = Text::from(vec![
            Line::from("a"),
            Line::from("b"),
            Line::from(Span::raw("   ")),
            Line::from(""),
        ]);
        let n = trim_trailing_blanks(&mut t2);
        assert_eq!(n, 2);
        assert_eq!(t2.lines[1].spans[0].content, "b");
        let n = trim_trailing_blanks(&mut t);
        assert!(n >= 1);
    }
}
