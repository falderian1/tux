# tux: Rust tmux Service Manager TUI

Specification v1. Revised from the original draft; the last section lists what changed and why.

> **Status:** kept for architecture history. The shipped UI went beyond v1: §4
> non-goals (crash exit codes, log search, dependency ordering, TUI config
> editing) are implemented, and §7 keybindings are superseded by the in-app `?`
> sheet. See `design/ui-ux-roadmap.md` for the current inventory.

## 1. Overview

tux is a fast, single-binary Rust TUI that manages local microservices as windows of a real tmux session. Every service runs inside an interactive shell in its own tmux window, so Ctrl+C stops the service and leaves a live prompt for ad-hoc commands. tux adds a status sidebar, a live colored preview of the selected service, and one-key start, stop, restart and attach.

**Goals**

- A real PTY per service, provided by tmux, with full interactivity on attach.
- Services outlive the TUI. Quitting or crashing tux never stops them.
- Small and fast: one binary, no async runtime, about 5 MB RAM.
- Idempotent: launching tux against an existing session reconciles it and never double-starts anything.

**Non-goals (v1)**

- Exit codes, crash history, log search or log persistence (these need a PTY-owning design).
- Windows (use WSL), remote hosts, dependency ordering between services, editing config from the TUI.

**Platform.** Linux and macOS, tmux 3.2 or newer, and `ps` on PATH. tux warns at startup if tmux is older.

**Trust model.** tux.yaml is executable: each `cmd` is typed into your shell as if you typed it. Only run tux against configs you trust.

## 2. Tech stack

| Crate | Version | Notes |
| --- | --- | --- |
| ratatui | 0.29 | UI. Use `ratatui::crossterm`; do not add a separate crossterm dependency, so versions cannot drift. |
| ansi-to-tui | 7.0 | Converts ANSI bytes to `ratatui::text::Text`. Must track ratatui’s version. |
| serde | 1 (derive) | Config structs. |
| serde\_yaml\_ng | 0.10 | Maintained replacement for the deprecated serde\_yaml 0.9. |
| clap | 4.5 (derive) | CLI. |
| anyhow | 1 | Error context. |

Versions are as of this spec; check crates.io at build time, and bump ansi-to-tui whenever ratatui is bumped. Release profile: `lto = true`, `codegen-units = 1`, `strip = true`. Concurrency uses `std::thread` and `std::sync::mpsc` only, because each tmux call takes about 2 to 5 ms.

## 3. CLI

| Command | Behavior |
| --- | --- |
| `tux [-c FILE]` | Bootstrap or reconcile the session, then open the TUI. |
| `tux up [-c FILE]` | Bootstrap or reconcile and autostart, print a per-service summary, exit without opening the TUI. |
| `tux down [-c FILE]` | Kill the session. Exit 0 if it does not exist. |

Without `-c`, tux searches the current directory and then each parent for `tux.yaml` or `tux.yml`. Exit code is 0 on success and 1 on any error, with the message on stderr.

## 4. Configuration

```yaml
session: telemed

# optional settings, defaults shown
socket: null            # tmux socket name (tmux -L); null uses the default server
detach_key: C-q         # key that returns from an attached service to tux
stop_timeout_secs: 15   # after this, a pending stop is reported as slow
preview_lines: 500      # scrollback lines captured for the preview

services:
  - name: infra
    cwd: .
    cmd: docker compose -f docker-compose.local.yml up core-postgres messages-postgres rabbitmq mongo
    autostart: true
    stop_timeout_secs: 60   # per-service override

  - name: user-info
    cwd: ./user-info-service
    cmd: npm run dev
    autostart: true

  - name: nsi-refbook
    cwd: ./nsi-refbook-service
    cmd: npm run dev
    autostart: false
```

**Validation** (all errors are reported with the file path and, where the parser provides it, the line):

- Unknown fields are errors.
- `session`: 1 to 64 characters from `A-Z a-z 0-9 _ -`. tmux rewrites `.` and `:` in session names, so they are rejected.
- `services`: non-empty. `name` is unique, 1 to 32 characters from `A-Z a-z 0-9 . _ -`. `cmd` is non-empty and single-line.
- `cwd` must exist and be a directory. It must not contain single quotes or control characters, because tux single-quotes it when typing `cd`.
- `detach_key` must be a valid tmux key name.
- Defaults: `cwd: .`, `autostart: false`.

**Path resolution.** Relative `cwd` values resolve against the directory containing the config file, not the process’s working directory, and are canonicalized.

## 5. Architecture

Two threads and two channels.

- **Main thread** owns the terminal, input events, app state, and user-triggered tmux calls (start, stop, attach, and so on). These are short blocking calls.
- **Poller thread** owns the periodic work: status polling every 500 ms, preview capture of the selected service every 200 ms, and ANSI parsing.
- **poller to main:** `PollMsg`. **main to poller:** `PollCmd`.

```rust
enum PollMsg {
    Panes(Vec<PaneObs>),                                  // one observation per pane in the session
    Capture { pane_id: String, text: Text<'static>, lines: usize },
    Error(String),                                        // tmux unreachable, session gone, etc.
}

enum PollCmd {
    Select { window_id: String, pane_id: String },        // triggers an immediate capture
    Resize { cols: u16, rows: u16 },                      // preview inner size
    Pause, Resume, Shutdown,                              // Pause/Resume bracket an attach
}

struct PaneObs {
    pane_id: String, window_id: String, window_name: String,
    pid: u32, dead: bool, command: String,
    shell_in_foreground: Option<bool>,                    // from ps; None if unavailable
}
```

**Data model**

```rust
enum ServiceState { Missing, Idle, Running(String), Unknown }
enum Op { None, Stopping { since: Instant, restart: bool } }

struct Service {
    cfg: ServiceCfg,                 // absolute cwd, cmd, autostart, stop timeout
    ids: Option<(String, String)>,   // tmux window id (@N) and pane id (%N)
    state: ServiceState,
    op: Op,
    preview: Preview,                // Text, line count, scroll_from_bottom, follow
}

struct App {
    services: Vec<Service>,
    selected: usize,
    mode: Mode,                      // Normal | ConfirmKill
    status_msg: Option<(String, Instant)>,
    preview_size: (u16, u16),
    dirty: bool,
    quit: bool,
}
```

**Main loop**

```text
loop {
    if event::poll(50ms) { handle key / mouse / resize }
    while let Ok(msg) = rx.try_recv() { app.apply(msg) }
    app.tick(now)                    // restart state machine, message expiry
    if app.dirty { terminal.draw(...) }
    if app.quit { break }
}
```

Input stays on the main thread. There is no dedicated input thread, so nothing can steal keystrokes from tmux during an attach.

## 6. tmux backend (src/tmux.rs)

### 6.1 Conventions

- Every call is `std::process::Command::new("tmux")` with an argv array. No shell is involved.
- A `Tmux` struct holds the optional socket and prepends `-L <socket>` to every call. This is the single place that knows about sockets.
- Failures return an error containing the command and tmux’s stderr.
- Session targets use the exact-match form `=SESSION` everywhere, so prefix matching can never pick the wrong session.

### 6.2 Identifiers

Never target by `session:name`. Names with dots or colons, numeric names and prefix matches can resolve to the wrong window. tux stores the tmux window id (`@N`) and pane id (`%N`) returned at creation and targets only by those. Window names are used once, when reconciling an existing session.

Creating a window with `-n` turns off tmux’s automatic-rename for it, so the name stays stable.

### 6.3 Bootstrap and reconcile

1. Run `tmux -V`; warn if older than 3.2.
2. Run `tmux has-session -t =SESSION`.
3. **Session missing:** create it with the first service, detached and at a sane initial size, printing the ids:

   ```text
   new-session -d -s SESSION -n FIRST -c CWD -x 200 -y 50 -P -F '#{window_id}|#{pane_id}'
   ```
4. For every other service without a window, create one. `-d` keeps the current window unchanged, and the trailing colon targets the next free index:

   ```text
   new-window -d -t =SESSION: -n NAME -c CWD -P -F '#{window_id}|#{pane_id}'
   ```
5. **Session exists:** list its panes (see 6.8), match configured services to windows by name, and create only the windows that are missing. Windows not in the config are left alone and ignored. If two windows share a service name, use the first and warn.
6. Mark the session and install the status hint (both idempotent):

   ```text
   set-option -t =SESSION @tux 1
   set-option -t =SESSION status-right 'Ctrl+q: back to tux'
   ```
7. Install the detach binding (6.4).
8. **Autostart only for windows created in this run.** Pre-existing windows are never auto-started, so relaunching tux cannot double-start a service.

The shell is always the window’s root process. tux never passes `cmd` to `new-window`, which is what keeps Ctrl+C returning to a live prompt.

### 6.4 Detach key

The binding goes in the root key table, which is server-wide. To make that safe:

```text
bind-key -T root C-q if-shell -F '#{@tux}' detach-client 'send-keys C-q'
```

- The condition is the session option `@tux` set in 6.3, so the binding is identical for every tux-managed session. Two projects with different session names cannot overwrite each other’s binding, and re-binding is idempotent.
- Sessions without `@tux` fall through to `send-keys`, so the key keeps working normally outside tux.
- `C-q` is the default; `detach_key` changes it. Before binding, run `list-keys -T root KEY`. If a binding exists that does not contain `@tux`, abort with a message telling the user to pick another `detach_key`, rather than silently overwriting their own binding.
- The binding persists after tux exits. It is harmless without a session that carries `@tux`.
- Verify on target tmux versions that `#{@tux}` resolves from the attached client’s session. If it does not, fall back to a condition on `#{session_name}`.

### 6.5 Start

Precondition: the service is Idle. If Missing, recreate its window first (6.3, step 4) and update the stored ids.

1. Read the pane’s current directory: `display-message -p -t %PANE '#{pane_current_path}'`. Compare it with the service’s canonical `cwd`.
2. If it differs (the user has `cd`’d in that shell), type a `cd` line first:

   ```text
   send-keys -t %PANE -l -- "cd '/abs/cwd'"
   send-keys -t %PANE Enter
   ```
3. Type the command:

   ```text
   send-keys -t %PANE -l -- "<cmd>"
   send-keys -t %PANE Enter
   ```

- `-l` sends the text literally, and `--` protects a command that starts with a dash.
- tmux treats an argument ending in a semicolon as a command separator even without a shell. If `cmd` ends in `;`, replace that last character with a backslash followed by a semicolon. This must have a unit test.
- Typing `cd` as a separate line avoids `&&`, which nushell does not support.

### 6.6 Stop

`send-keys -t %PANE C-c`, then set `op = Stopping { since: now, restart: false }`. The state returns to Idle when the shell regains the foreground (6.8). Pressing `x` again while stopping sends another Ctrl+C and resets the timer.

### 6.7 Restart

There are no sleeps and no background threads. Restart is a small state machine driven by status polls (about 500 ms granularity):

| Current state | Key `r` does |
| --- | --- |
| Running | Send C-c, set `op = Stopping { restart: true }` |
| Idle | Start immediately |
| Missing | Recreate the window, then start |
| Stopping | Send C-c again, reset `since`, keep `restart: true` |

On each status update:

- `Stopping { restart: true }` and the service is now Idle: run Start, clear `op`.
- `Stopping { restart: false }` and the service is now Idle: clear `op`.
- `Stopping` for longer than the stop timeout and still Running: show “still running after Ns, press x or r to send Ctrl+C again”. The state stays Stopping, and the sidebar shows it as slow.
- Pane vanished: set Missing and clear `op`.

This matters for services like `docker compose up`, which can take many seconds to shut down. Typing the new command into a still-running process would be a bug.

Implement the transition as a pure function from (state, op, observation, now) to (new state, new op, actions), so it can be unit-tested without tmux.

### 6.8 Status polling and idle detection

One call per poll for all services:

```text
list-panes -s -t =SESSION -F '#{pane_id}|#{window_id}|#{window_name}|#{pane_pid}|#{pane_dead}|#{pane_current_command}'
```

The command comes last and the line is split with a bounded split, so a stray separator in it cannot shift fields.

Name matching alone is unreliable. A service started through `./start.sh` with a bash shebang reports `bash`, and login shells can report `-zsh`. tux therefore asks whether the shell itself still owns the terminal:

```text
ps -o pid=,pgid=,tpgid= -p PID1,PID2,PID3
```

The shell is in the foreground when `tpgid == pgid`, which means it is sitting at its prompt. This is one `ps` call for all panes, works on Linux and macOS, and has no transient false positives from prompt helpers.

**Classification**

- `pane_dead` or pane id absent from the list: **Missing**.
- `shell_in_foreground == Some(true)`: **Idle**.
- `shell_in_foreground == Some(false)`: **Running(basename of pane\_current\_command)**.
- `None` (ps failed or tpgid unusable): fall back to names. Strip a leading `-`, take the basename, and treat it as a shell if it is one of `sh bash zsh fish nu dash ksh tcsh csh pwsh xonsh` or the basename of `$SHELL`.
- Poller error: **Unknown** for all services until the next successful poll.

If the user types `exit` in an attached shell, the window closes and the service becomes Missing. Pressing `s` recreates it.

### 6.9 Preview capture and sizing

```text
capture-pane -p -e -t %PANE -S -N      # N = preview_lines
```

- Output bytes go through `ansi_to_tui::IntoText::into_text()`. On a parse error, strip escape sequences and fall back to plain text.
- Re-parse only when the captured bytes changed since the last capture.
- Trim trailing blank lines. A line counts as blank if it is empty after removing SGR sequences and whitespace. Without this, auto-scroll shows empty space, because the capture includes the full screen height.
- **Width.** A detached session is 80x24 by default, which would hard-wrap output at 80 columns whatever the preview width. The window must be resized to the preview’s inner size: `resize-window -t @WINDOW -x COLS -y ROWS`, applied to the selected service only, when the selection changes, when the preview area changes, and after returning from an attach. Because the window width equals the preview width, do not use `capture-pane -J`; tmux’s own wrapping already matches what the preview shows.
- Do not use `Paragraph` wrapping. Slice the visible lines out of the stored text and render them unwrapped, which keeps scroll math exact.
- **Scroll model.** The state is `scroll_from_bottom`, clamped to `total_lines - viewport_height`, and a `follow` flag. While `follow` is set the offset is 0. PageUp, Home and mouse wheel up clear `follow`; End sets it again.
- During an attach the poller is paused, so tux does not resize a window the user is working in. Before attaching, run `resize-window -A -t @WINDOW` so tmux returns the window to automatic sizing. Verify on the target tmux versions that the attached view is not letterboxed.

### 6.10 Attach flow (Enter)

1. Send `PollCmd::Pause`.
2. `select-window -t @WINDOW`, so the session’s current window is the chosen service. (Window targets given directly to `attach-session` are less reliable.)
3. Leave the TUI: disable mouse capture, leave the alternate screen, disable raw mode.
4. Run and wait for:

   ```text
   tmux [-L socket] attach-session -t =SESSION     (with the TMUX env var removed)
   ```

   Removing `TMUX` from the child’s environment is what allows attaching when tux itself runs inside a tmux pane, where tmux otherwise refuses with a nesting error. This is a nested client on the same server. The detach binding in 6.4 detaches only the inner client, because the key reaches it through the outer pane’s fall-through branch.
5. The user works freely and presses the detach key to return.
6. If the attach exited non-zero, print the error and wait for Enter, since the TUI would otherwise clear it before it can be read.
7. Re-enter: raw mode, alternate screen, mouse capture, `terminal.clear()`. Drain any pending input events, mark the preview size dirty, and send `PollCmd::Resume`.

### 6.11 Kill session

`kill-session -t =SESSION`. Used by `tux down` and by `X` in the TUI.

## 7. UI (src/ui.rs)

**Layout**

- **Sidebar:** fixed `min(28, width / 3)` columns, a `List`. Row format: glyph, name, then `[command]`. Long names are truncated with an ellipsis.
- **Preview:** all remaining width. A bordered block whose title is the service name and state, plus a “scrolled, End to follow” marker when `follow` is off. Inside it, the unwrapped visible lines.
- **Footer:** one line. Left: key legend, replaced for 3 seconds by any status message. Right: the tmux session name.

**Sidebar glyphs**

| State | Glyph | Color | Label |
| --- | --- | --- | --- |
| Running | ● | green | `[node]` |
| Idle | ○ | gray | `[zsh]` |
| Stopping | ◐ | yellow | `[node]`, with a trailing `!` when past the timeout |
| Missing | ✕ | red | `[gone]` |
| Unknown | ? | dim | blank |

**Keybindings**

| Key | Action | Behavior |
| --- | --- | --- |
| `j` / `k` / Down / Up | Select | Moves the selection and immediately refreshes the preview. |
| Enter | Interactive typing | Sends keys into the pane; Esc or Ctrl+q exits. (v1 attached the tmux client; the TUI now types into the preview.) |
| `s` | Start | Idle: start. Missing: recreate and start. Running: message “already running”. |
| `x` | Stop | Running or Stopping: send Ctrl+C. Idle: message “not running”. |
| `r` | Restart | Section 6.7. |
| PageUp / PageDown | Scroll preview | By one viewport. PageUp disables follow. |
| Home / End | Top / bottom | End re-enables follow. |
| Mouse wheel | Scroll preview | 3 lines per notch, same rules as PageUp and PageDown. |
| `X` | Kill session | Asks “Kill session and all services? (y/N)”. `y` confirms and quits; anything else cancels. |
| `q` | Quit | Leaves the tux UI; all services keep running in tmux. |
| Ctrl+C | (ignored) | Shows “q quits, x stops the selected service”, to avoid confusion with stopping a service. |

## 8. Terminal lifecycle

- Setup: raw mode, alternate screen, mouse capture. Teardown reverses it, including on error returns.
- Install a panic hook that restores the terminal before delegating to the previous hook, so a panic never leaves the user’s terminal in raw mode.
- Handle resize events by recomputing the preview size and sending `PollCmd::Resize`.
- The attach flow (6.10) uses the same setup and teardown functions, so there is one code path.

## 9. Error handling

- tmux missing from PATH: exit 1 with an install hint.
- Config errors: exit 1 before touching tmux, with file and line.
- tmux errors during the TUI never panic and never exit. They appear as a footer message, and the poller reports Unknown until it recovers.
- Session killed externally: all services show Missing. `s` on a service recreates the session and the window.
- The detach-key conflict in 6.4 aborts startup with a clear message.

## 10. Project structure

```text
tux/
├── Cargo.toml
├── tux.yaml
└── src/
    ├── main.rs      # clap CLI, config discovery, main loop, terminal setup and teardown
    ├── config.rs    # serde structs, validation, path resolution
    ├── tmux.rs      # all tmux and ps Command wrappers, escaping, output parsing
    ├── state.rs     # pure logic: classification, restart state machine, scroll math
    ├── poller.rs    # poller thread: list-panes, ps, capture, ANSI parsing
    ├── app.rs       # App state, applying PollMsg, key handling, actions
    └── ui.rs        # ratatui rendering
```

## 11. Testing

**Unit tests (no tmux needed)**

- Config: validation errors, defaults, path resolution, unknown fields.
- Semicolon escaping, `cd` quoting, `-l --` argument construction.
- Parsing `list-panes` and `ps` output, including a command containing a separator.
- Idle classification: tpgid path, name fallback, leading dash, `$SHELL` basename, shebang script reporting `bash`.
- Restart state machine: every row of the 6.7 table, timeout, pane vanishing.
- Scroll math and trailing-blank trimming.

**Integration tests (real tmux, skipped if absent).** Use a throwaway socket (`-L tux-test-<pid>`) and kill the server afterwards.

- Bootstrap creates all windows; autostart runs only for newly created windows.
- Reconciling an existing session creates only added services and starts nothing.
- A `sleep 30` service reports Running; Stop returns it to Idle; Restart runs the command again.
- A service that ignores the first Ctrl+C reaches the slow-stop state.

**Manual checklist**

- Attach and detach from a plain terminal, and from inside a tmux pane.
- Resize the terminal, then check preview wrapping and the attached view.
- Restart `docker compose up`, which takes seconds to stop.
- Service started by a bash-shebang script; fish and nushell as login shells.
- `exit` typed in an attached shell, then `s`.
- Quit tux with `q`, relaunch, and confirm nothing is double-started.

## 12. Milestones

1. **Backend and CLI:** config, tmux wrappers, bootstrap and reconcile, `up` and `down`, integration tests.
2. **Read-only TUI:** poller, classification, sidebar, preview with scroll and follow, correct sizing.
3. **Actions:** start, stop, restart state machine, attach and detach, kill with confirmation.
4. **Polish:** panic hook, error messages, slow-stop display, manual checklist, release profile.

## 13. Future

- Exit codes and crash detection, for example by wrapping the typed command or using tmux hooks.
- Per-service `env`, `depends_on`, groups, and a start-all or stop-all key.
- `pipe-pane` to tee service output to log files.
- Config reload, `tux status --json`, `tux attach NAME`, mouse selection in the sidebar, force kill.

## 14. Changes from the original draft

| Draft | v1 | Why |
| --- | --- | --- |
| Attach with `attach-session -t session:service` | Remove `TMUX`, `select-window` by id, attach to `=SESSION` | Works from inside tmux; window targets on attach are unreliable. |
| Restart: C-c, sleep 300 ms, send cmd | Poll-driven state machine, no sleep, timeout and retry | Slow shutdowns would otherwise receive the new command as typed input. |
| Idle if `pane_current_command` is a shell name | Foreground process group check via `ps`, name matching as fallback | Shebang scripts and `-zsh` gave false Idle. |
| Send `cmd` directly | Type `cd` first if the pane left the service directory | The user may have changed directory in that shell. |
| Target by `session:name` | Target by window and pane ids, `=SESSION` exact match | Dots, colons, numeric names and prefix matches resolve wrongly. |
| Existing session unspecified | Reconcile, autostart only newly created windows | Relaunching must not double-start services. |
| Root-table bind keyed on session name | Keyed on the `@tux` session option, configurable key, conflict check | One binding serves all projects and never clobbers the user’s own. |
| Preview wraps at 80 columns | `resize-window` to the preview size, no `-J`, trimmed trailing blanks | Output matches the pane and auto-scroll shows real content. |
| serde\_yaml 0.9, separate crossterm | serde\_yaml\_ng, `ratatui::crossterm` | Deprecated crate; avoids version drift. |
| Relative `cwd` unspecified | Resolved against the config file’s directory, canonicalized | Same result regardless of where tux is launched. |
