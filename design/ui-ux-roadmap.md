# tux — UI/UX roadmap

Draft · 2026-12-24 · baseline: working tree on top of `5a70cf0`
Status · implemented 2026-12-24 (Horizon 0.2, 0.3 and Explore items 15–20)

Reads: `src/ui.rs`, `src/app.rs`, `src/config.rs`, `src/editor.rs`, `src/snapshot.rs`,
`src/state.rs`, `design/*.html`, `design/roadmap.svg`, the v1 spec.
This is the UI/UX follow-up to the product roadmap (already marked DONE). Not commitments.

## North star (do not break)

- **Terminal-native palette.** Named ANSI slots only, no RGB/hex; themes are buffer remaps
  (`apply_theme`, ui.rs:1195-1233). Module doc: ui.rs:1-12.
- **Calm single screen, overlays on demand.** Top bar + rail + stage (hero / console /
  actionline) + footer; everything else is a centered double-bordered popup
  (`render_with_now`, ui.rs:766-811). Pane borders are plain; overlays are double.
- **Keyboard-first, mouse optional.** Every action has a key; footer hints drop by
  priority (`fit_legend`, ui.rs:492-541); labels are terse lower-case.
- **Non-destructive by default.** `q` leaves services running; only `X` asks to kill.
- **tmux owns the PTY.** Tux observes and types; no log persistence, no daemon.

## What exists today (do not re-propose)

- Layout: top bar with session + state-count summary (ui.rs:1235-1294); rail 26% wide,
  clamped 28–42 cols, overlay below 72 cols (`is_narrow`, `sidebar_width`,
  ui.rs:200-214); stage with 3-line hero (ui.rs:2027-2129), console with scrollbar and
  status titles (ui.rs:2240-2342), contextual actionline (ui.rs:1688-1818); footer
  legend or 3-second status message (ui.rs:2423-2475; `tick`, app.rs:1850-1862).
- States: Running, Idle, Stopping (slow marker), Crashed(exit code), Missing, Unknown
  (state.rs:7-13) plus cpu/rss and port readiness in the hero.
- Views/modes: search with highlight (`/`, cases n/N), service filter (`/` on rail),
  keyboard line selection + copy (`v`, `y`), mouse click/wheel/drag/right-click copy,
  interactive typing into the pane (`Enter`), palette (`Ctrl+P`), searchable help (`?`),
  service editor (`e`), env editor (`Ctrl+E`), `$EDITOR` handoff (`E`, `Ctrl+O`),
  workspace picker (`W`), config reload (`R`), open URL (`o`), theme cycle, snapshot
  save/restore, kill confirm, desktop notifications, groups, depends_on, profiles.
- Persistence: snapshot holds workspace, selected, focus, search, filter, scroll,
  theme, zoom and split (`src/snapshot.rs`).

## Horizon 0.2 — tune the daily screen (S, no backend work) — DONE

### 1. Settle the focus cue ✅
Settled on Option 2 (single cyan line, ghost inactive) — it matches the existing
plain-border code (`render_stage` / `render_sidebar`); `design/focus-border-options.html`
now states Option 2 is the implemented cue. Typing mode keeps the yellow border.

### 2. Put the palette on the main screen ✅
`ctrl+p commands` added to `SIDEBAR_HINTS`, `PREVIEW_HINTS`, `NARROW_SIDEBAR_HINTS`
and `NARROW_PREVIEW_HINTS` (prio 1, dropped by `fit_legend` after nicer hints but
before help/quit).

### 3. Show a service's full identity in one place ✅
`i` (and palette "service details") opens a scrollable overlay with state, command,
cwd, shell, autostart, timeout, groups, port readiness, url, env file, inline env
variables and every dependency with up/unmet state. The actionline now lists all
unmet dependencies (singular wording kept for one blocker).

### 4. Keep messages readable ✅
`msg_history` ring buffer (100 entries, consecutive duplicates collapsed) backs an
`m` overlay with newest-first messages and j/k scroll. Error-like messages
(`failed`, `error`, `cannot`, `blocked`, `lost`, `disconnected`, `invalid`) pin
the footer until Esc, the next normal message, or a successful poll/capture.

### 5. Degrade gracefully on short terminals ✅
`ui::hero_height` collapses the 3-line hero to 1 line when the console would drop
below 5 rows, before the console ever disappears; the compact hero keeps the
service name inline. `preview_inner_size` / `preview_text_position` / `render_stage`
all share the helper; tested at 60×14.

### 6. Zoom the output ✅
`z` hides the rail (`ui::sidebar_width_with` / `preview_inner_size_with` /
`preview_text_position_with`), moves focus to the preview, resizes the backend pane
and restores on the second `z`. Mouse hit-testing respects zoom.

### 7. Make theme choice stick and previewable ✅
`t` opens a theme picker (`←/→` or `h/l` live preview, Enter saves, Esc reverts).
The chosen theme is stored in the snapshot (`theme` field), restored on startup,
and `theme_override` stops `reload_config` from resetting a user choice; the palette
"cycle theme" also marks the override. Built-in themes: `auto`, `dark`, `light`,
`mono`, plus ten premade ANSI palettes — `ocean`, `forest`, `sunset`, `rose`, `nord`,
`dracula`, `gruvbox`, `solarized`, `monokai`, `catppuccin`; the picker scrolls to keep
the selection visible and `theme_file` overrides still apply after the palette remap.

## Horizon 0.3 — flow between services (M) — DONE

### 8. Global log search ✅
`S` (and palette "search all logs") searches the captured previews of every service,
lists `service:line  text` hits, Enter selects the service and jumps the preview
search to that line. Background preview capture keeps all services current.

### 9. Grouped rail and profile context ✅
The active profile is shown in the top bar (`│ profile NAME`). The wide rail inserts
group headers when services declare `groups` and no filter is active; hit testing uses
`ui::rail_hit_at`. `c` (keymap `collapse`) folds/unfolds the selected service's group,
clicking a header toggles it too, collapsed headers show `▸ group · N`, and selecting a
service auto-expands its group so the last visible group cannot be collapsed.

### 10. Bulk operations show a plan first ✅
Stop/restart all and stop/restart group open a `Mode::ConfirmBulk` modal listing the
affected services (`y confirm · esc cancel`) whenever a running/stopping target would
be interrupted; otherwise they run immediately. Kill-all still uses its own modal.

### 11. Unseen activity for off-screen services ✅
`PollCmd::Watch` round-robins background captures for the other services; `Capture`
deltas mark `Service.unseen`, the rail row gets a yellow `•` marker, and selecting
the service clears it.

### 12. Complete the keymap surface ✅
Every action named in the `?` sheet (plus the service/env editor and typing exit
keys) is remappable through `tux.json` `keymap` and the `K` binding editor.
`Keymap` stores typed tokens: a printable character, a named key (`Enter`, `Esc`,
`Tab`, `S-Tab`, `Up`/`Down`, `Left`/`Right`, `Home`, `End`, `PgUp`, `PgDn`,
`Backspace`, `Delete`), a modifier combo (`C-<letter>`, `M-<char>`), or a
nine-key range for `select_index` (default `1-9`, overrideable as e.g. `!-)`).
Editor and env-editor keys have their own validation scopes, so context-specific
defaults such as `C-e` (scroll one line globally vs edit env inside the service
editor) never collide; conflicts inside a scope are rejected. `K` captures any
key token (Enter rebind, `d` reset to default, persists to `tux.json`, shows
conflict errors inline). Arrow navigation is represented by separate `up_arrow` /
`down_arrow` actions (default `Up`/`Down`), so every non-typing key is remappable.

### 13. Editor validation tells you where ✅
`ServiceEditor.error` surfaces `save_fields` failures inline (red `✕` line) while the
editor stays open; the offending field label turns red, and a per-field help line
(`editor::field_help`) sits above the hint. Errors clear as soon as the field is
edited or selection moves.

### 14. Typing mode affordances ✅
`Event::Paste` routes to `App::handle_paste`: in typing mode the text is sent as a
literal to the pane (no early Enter) and a capture is requested; outside typing it is
ignored. The pane cursor remains visible in the console.

## Explore — bigger bets (L, design first) — DONE

15. **Split stage ✅** `\` (keymap `split`, palette "toggle split stage") renders the
    selected service and the next service side by side when the stage is at least 60
    columns wide. Layout math is shared via `ui::preview_inner_size_layout` and
    `preview_text_position_layout`; the right console is read-only and titled with the
    neighbour's name. Narrow terminals and single-service configs fall back to one pane.
16. **Overview grid ✅** `g` (keymap `overview`, palette "overview grid") opens a
    two-column dashboard (one column under 76 inner cols) with glyph, state word, exit
    code, port readiness, unseen count and selection cursor. Arrows/`hjkl` move, Enter
    jumps to the service, Esc closes.
17. **Severity decoration ✅** `tux.json` accepts
    `"severity": [{"level":"error"|"warn"|"info","pattern":"<regex>"}]` (case-insensitive
    `regex` crate, validated at load). Matching lines tint through `decorate_log_line`
    (error red bold, warn yellow, info cyan) without changing stored previews; `<`/`>`
    (keymap `prev_severity`/`next_severity`) jump between matching lines. Display-only —
    no log persistence.
18. **Reorder services from the rail ✅** `[` / `]` (palette "move service up/down")
    swap the selected service and persist the new `services` array order to tux.json
    through `editor::save_service_order` (validated before replace). Refresh window keys
    after reorder; failures keep the in-memory order only with an error message.
19. **Theme files / custom accent ✅** `tux.json` accepts `"theme_file": "theme.json"`,
    a JSON object mapping named ANSI slots to named ANSI slots (e.g.
    `{"cyan":"magenta"}`). Paths resolve relative to tux.json, only the 16 named slots
    (plus `reset`) are accepted, everything else is rejected. `apply_theme` applies the
    map after the built-in theme; `Mono` still forces Reset.
20. **Terminal-native notifications ✅** `send_notification` still prefers
    `notify-send`; when it cannot start, `tux` writes OSC 9 (iTerm2/WezTerm/VS Code) or
    OSC 777 (urxvt/other) with sanitized title/body instead of dropping the notification.

## Phase 2 — workflow & continuity (S–M) — DONE

21. **CLI task runner ✅** `tux task list [--json]` and `tux task run NAME` expose
    configured `tasks` outside the TUI. Runs use the task's resolved cwd, inherit
    stdout/stderr for live streaming, propagate the shell exit status, and report
    unknown tasks before spawning.
22. **Reliable task cancellation ✅** TUI task captures now spawn in their own process
    group; cancelling kills the whole tree, so grandchildren cannot hold output pipes
    open or leave the task stuck in Running. Captured stdout/stderr drain before the
    final exit/cancel status is reported.
23. **Extended session continuity ✅** snapshots persist active profile, line wrap,
    split neighbour, overview filter/sort, task-manager selection and output filter in
    addition to layout/filters/scroll/theme; older snapshots keep defaults.

## Phase 3 — task orchestration (S–M) — DONE

24. **Task dependency graph ✅** `tasks[].depends_on` references other tasks with
    validation for unknown names, self-deps and cycles. `config::task_plan` resolves
    transitive dependencies in stable order with shared deps deduplicated.
    `tux task run NAME` executes the plan sequentially and stops on first failure;
    `task list --json` reports `depends_on`.
25. **TUI task plans ✅** the task editor exposes `depends_on`, the task manager detail
    line shows `deps: ...`, and the TUI loop schedules captured plans dependency-first.
    A failed/cancelled dependency stops the remaining plan and records a Failed run on
    the requested target; active plan conflicts report clearly.

## Phase 4 — supervision & recovery (S–M) — DONE

26. **Service restart policies ✅** `tux.json` services accept `restart`
    (`no`/`on-failure`/`always`), `restart_delay_ms` (0-60000, default 1000) and
    `restart_max` (1-100, default 5). Crashes (and clean exits under `always`)
    schedule an automatic restart with exponential backoff capped at 60s, shown in
    the footer and details overlay with attempt count and pending state.
27. **Restart safety ✅** manual stop/Ctrl+C suppresses pending restarts; reaching
    `restart_max` reports the limit and stops retrying; 30s of stable running or a
    manual start resets attempts; config policy edits reset supervision state.
    The service editor exposes the three fields with validation and help text.

## Phase 5 — readiness & health probes (S–M) — DONE

28. **Dependency readiness gates ✅** services can set `wait_for_ready` and
    `ready_timeout_secs`; starts wait for dependencies to run and pass their port
    probe before launching, report the waiting dependency in the status/details,
    and time out cleanly. Dependencies without a port are ready once running.
29. **HTTP health paths ✅** `port` probes can include `health_path` (validated
    leading `/`, no whitespace). Poller probes send a bounded `HTTP/1.0 GET` and
    accept only 2xx/3xx responses; the service editor and details expose the
    health target and readiness state.

## Phase 6 — CLI operations & diagnostics (S–M) — DONE

30. **Service restart & logs CLI ✅** `tux restart NAME` gracefully stops a
    running service (respecting stop timeout) then starts it tracked; `tux logs
    NAME` tails `log_dir/<session>/<name>.log` with `--lines N` and `--follow`
    (handles appends and truncation), with clear errors for missing log_dir/logs.
31. **Doctor diagnostics ✅** `tux doctor [--json]` audits config, supervisor
    presence, version warning, log_dir accessibility, workspace registry,
    service cwd/health probes and task dependency plans. Errors make the command
    exit non-zero; warnings remain informational.

## Phase 7 — logs & retention (S–M) — DONE

32. **Log rotation ✅** top-level `log_max_bytes` (`0` disabled, default) and
    `log_max_files` (`1`-`20`, default `3`), validated and exposed in the
    settings editor. Before launching a service, the supervisor rotates
    `<name>.log` to `.1`..`.N` when the current file reaches the threshold.
33. **Rotation-aware logs CLI ✅** `tux logs --lines N` tails across `.1`..`.N`
    backups oldest-to-newest; `--follow` tracks file identity and length so
    rotation or truncation resumes from the new current log without duplicates.

## Phase 8 — diagnostics & validation (S–M) — DONE

34. **Live doctor probes ✅** `tux doctor` performs the configured bounded TCP or
    HTTP health probe per service, reporting reachable as `ok` and unreachable
    as `warn` (warnings do not fail the command). Probe status line reading is
    robust to partial TCP reads.
35. **Config validation CLI ✅** `tux config validate [--json]` parses, validates
    and optionally applies `--profile` without touching the supervisor or
    workspace registry; invalid configs report JSON errors and exit non-zero.

## Phase 9 — dependency plans & CLI orchestration (S–M) — DONE

36. **Service dependency plans ✅** `config::service_plan` resolves transitive
    dependencies deps-first with unknown/cycle errors, `service_topological_order`
    orders all services stably, `service_shutdown_plan` returns target plus
    dependents in stop order and `direct_dependents` feeds the details overlay.
    `tux plan NAME [--json]` exposes the launch plan; `tux up --only NAME` starts
    the service and its dependencies in plan order.
37. **Dependency-aware start/stop ✅** `tux start NAME --with-deps` starts each
    planned service that is not already running, in dependency order; `tux stop
    NAME --with-dependents` gracefully stops dependents before their dependency
    (reverse topological order) with existing stop-timeout semantics.

## Phase 10 — runtime readiness & status metadata (S–M) — DONE

38. **`tux wait NAME` readiness command ✅** waits until a service is running and,
    when it declares a port, its TCP/HTTP health probe succeeds. Uses
    `--timeout N` or the service `ready_timeout_secs`, prints `NAME: ready`, and
    supports `--json` (`{"service":...,"ready":true,"state":"running",...}`);
    timeouts and unknown services return nonzero with clear errors.
39. **Rich status metadata ✅** `tux status --json` now reports readiness
    (`ready`), `autostart`, effective `restart` policy label, `wait_for_ready`,
    `depends_on`, and optional `port`, `health_path` and `url` alongside process,
    exit-code, pane and log fields.

## Phase 11 — dependency graph overlay (S–M) — DONE

40. **Graph view ✅** `G` opens a dependency graph overlay (palette
    "dependency graph", remappable `graph` keymap action) in dependency-first
    topological order with indentation by depth, state glyph/word, port readiness,
    groups and direct dependencies. `j`/`k`/arrows, `PgUp`/`PgDn` and
    `Home`/`End` navigate; `Enter` jumps to the selected service; `?` shows
    contextual graph help and `Esc`/`q` closes. Covered by unit and snapshot tests.

## Phase 12 — env introspection & group orchestration (S–M) — DONE

41. **Environment introspection ✅** `tux env NAME [--json] [--keys]` prints the
    resolved service environment (including env-file values and inline overrides)
    sorted by key, or only key names/JSON for safer inspection. Unknown services
    fail cleanly; `--keys` avoids exposing secret values.
42. **Group commands ✅** `tux groups [--json]` lists configured groups and their
    members; `tux up --group GROUP` (repeatable, conflicts with `--only`) starts
    group members and transitive dependencies in plan order; `tux status --group
    GROUP` filters human and JSON status output and rejects unknown groups.

## Phase 13 — port map & conflict detection (S–M) — DONE

43. **Port inspection ✅** `tux ports [--json]` lists configured ports with their
    service members, duplicate flag and live reachability (TCP/HTTP probe using
    the first service health path). Text output calls out duplicates explicitly.
    `tux doctor` reports duplicate port assignments as an error check.

## Phase 14 — dependency graph exports (S–M) — DONE

44. **Graph export formats ✅** `tux graph [--format text|dot|mermaid|json]`
    exports the configured service dependency graph for docs/tooling. Text
    lists edges, Graphviz DOT and Mermaid render dependency chains, and JSON
    includes session, services, dependencies, groups and optional ports. Unknown
    formats fail clearly.

## Phase 15 — scaffolding & canonical formatting (S–M) — DONE

45. **Starter config & formatter ✅** `tux init [PATH] [--force] [--session NAME]`
    writes and validates a starter config, refusing overwrite without `--force`.
    `tux config fmt [--check]` normalizes tux.json indentation/newline and
    `--check` exits non-zero when formatting differs without modifying the file.
    Both work before config discovery.

## Phase 16 — log filtering & export (S–M) — DONE

46. **Logs grep/export ✅** `tux logs NAME --grep RE` filters the selected tail
    lines by regex and `--output FILE` writes the resulting bytes to disk; both
    conflict with `--follow`. Invalid patterns fail before output and byte counts
    are reported when writing files.

## Phase 17 — task dry-run planning (S–M) — DONE

47. **Task plan preview ✅** `tux task run NAME --dry-run [--json]` resolves and
    prints the ordered task plan (name, command, cwd, dependencies) without
    spawning any commands. `--json` requires `--dry-run`; unknown tasks and
    dependency errors fail during planning.

## Phase 18 — dependency failure propagation (S–M) — DONE

48. **Pending start cancellation ✅** pending readiness starts now fail fast with
    a clear status message when their waiting dependency crashes, goes missing or
    stops after having run; pending starts remain queued while that dependency is
    itself starting or has a pending automatic restart. Timeout and timeout
    cleanup behavior is preserved.

## Phase 19 — dependency-aware TUI actions (S–M) — DONE

49. **Start with deps / stop with dependents in TUI ✅** new remappable keymap
    actions `start_deps` (`A`) and `stop_dependents` (`D`), palette entries and
    service help rows start the selected service plus transitive dependencies in
    dependency order or stop dependents before their dependency, reporting a
    concise status summary. Covered by TUI tests including remapping.

## Phase 20 — start/uptime metadata (S–M) — DONE

50. **Uptime and start timestamps ✅** the supervisor records epoch-ms start time
    for running services and clears it on stop/reap; `tux status --json` emits
    `started_at_ms` and `uptime_secs` for running services (omitted when not
    running). Window info remains backward compatible with serde defaults.

## Phase 21 — configurable restart stability window (S–M) — DONE

51. **Restart reset window ✅** `restart_reset_secs` (`1-3600`, default `30`) is
    validated in config, exposed in the service editor with help text, shown in
    details/restart output, and controls how long a service must run before
    automatic restart attempts reset. Existing backoff/limit semantics stay.

## Phase 22 — workspace registry CLI (S–M) — DONE

52. **Workspace management commands ✅** `tux workspaces list [--json]` shows
    registered configs; `add PATH` validates and registers a config; `remove
    PATH` errors when absent; `prune [--json]` drops missing, invalid and
    duplicate registry entries and reports removed entries plus remaining count.
    Commands run before config discovery and work with `XDG_CONFIG_HOME`.

## Phase 23 — task execution timeouts (S–M) — DONE

53. **Task timeouts ✅** tasks accept `timeout_secs` (`1-86400`, editor field and
    help). CLI `tux task run` kills the task process tree and exits with a
    timeout error; the TUI task runner kills the tree, records status
    `timed out after Ns` with exit 124 and reports it in plan failure messages.
    `task list` and `task run --dry-run` include timeout metadata.

## Phase 24 — configurable health probe timeout (S–M) — DONE

54. **Health probe timeout ✅** services accept `health_timeout_ms` (`50-30000`,
    default `300`) validated in config and the service editor, shown in details
    and status JSON, and used for probe connect/read/write timeouts.

## Phase 25 — health response expectations (S–M) — DONE

55. **Health response expectations ✅** services accept `health_expect` (max 120
    chars, requires `health_path`) validated/edited with help, shown in
    details/status JSON, and required in the HTTP probe response body after a
    2xx/3xx status.

## Phase 26 — dependents CLI (S–M) — DONE

56. **Dependents inspection ✅** `tux dependents NAME [--transitive] [--json]`
    lists direct dependents or all transitive dependents in shutdown order, with
    clear errors for unknown services and JSON support.

## Phase 27 — multi-target wait (S–M) — DONE

57. **Multi-target readiness waits ✅** `tux wait` accepts a service name,
    `--all`, or repeatable `--group GROUP` (mutually exclusive). Group targets
    include transitive dependencies and are waited in dependency order; JSON
    emits per-service results and failure metadata. Single-service output stays
    compatible.

## Phase 28 — status state filtering (S–M) — DONE

58. **Status state filters ✅** `tux status --state STATE` (repeatable;
    running, idle, crashed, missing) filters both human and JSON output and
    composes with `--group`; invalid states and unknown groups fail clearly.

## Phase 29 — log inventory (S–M) — DONE

59. **Log file inventory ✅** `tux logs --list [--json]` lists configured service
    log files, existence, current size, backup count and backup bytes without
    requiring a running supervisor; list conflicts with service name/follow/
    grep/output, and `--json` requires `--list`.

## Phase 30 — sidebar token filters (S–M) — DONE

60. **Sidebar token filters ✅** the `/` filter understands `group:NAME` and
    `state:STATE` tokens in addition to fuzzy name terms; multiple tokens are
    combined with AND, state tokens match running/idle/crashed/missing/unknown,
    and the help hint documents the syntax.

## Phase 31 — default profile (S–M) — DONE

61. **Default profile ✅** `default_profile` is validated against `profiles` and
    applied by the TUI, CLI commands and `tux config validate` when `--profile`
    is omitted; an explicit CLI `--profile` always overrides it.

## Phase 32 — details uptime and health metadata (S–M) — DONE

62. **Details metadata ✅** the service details overlay shows running uptime
    (`Xs`/`Xm Ys`/`Xh Ym` from `running_since`) and surfaces health timeout and
    response expectation alongside the probe target, with tests/snapshots.

## Phase 33 — task environment variables (S–M) — DONE

63. **Task env maps ✅** task entries accept `env` maps validated for variable
    names/NUL and applied to CLI and TUI task children; the task editor edits
    comma-separated `KEY=VALUE` pairs with validation; task list, dry-run JSON
    expose env values while dry-run text lists only keys.

## Phase 34 — resolved config inspection (S–M) — DONE

64. **`tux config show` ✅** prints resolved config after effective profile
    selection (default or CLI `--profile`) in text or JSON, includes services,
    tasks, severity and keymap bindings, and masks service/task env values as
    `***` unless `--secrets` is given.

## Phase 35 — profile introspection (S–M) — DONE

65. **`tux profiles [--json]` ✅** lists configured profiles, their targets and
    resolved service names, plus the default profile, before profile filtering;
    JSON and text output include default markers and clear empty states.

## Phase 36 — readiness-aware up (S–M) — DONE

66. **`tux up --wait` ✅** starts services in plan order and waits for each
    launched (or already running) service's readiness gate before continuing;
    `--timeout N` (requires `--wait`) overrides `ready_timeout_secs` per service
    and failures stop the command with the usual wait error.

## Phase 37 — readiness-aware start/restart (S–M) — DONE

67. **`start`/`restart --wait` ✅** both commands accept `--wait [--timeout N]`
    and wait for readiness after sending the start/restart command; with
    `--with-deps`, `start --wait` waits on each dependency in plan order.

## Phase 38 — task retries (S–M) — DONE

68. **Task retries ✅** tasks accept `retries` (`0-10`, default `0`) validated in
    config and editor; CLI runs retry failed/timed-out attempts with progress
    notices, and the TUI runner retries in-place before failing a plan step.
    Task metadata surfaces retry counts in list/dry-run output.

## Phase 39 — snapshot CLI (S–M) — DONE

69. **`tux snapshot show|reset` ✅** inspects the saved workspace snapshot as
    text or JSON (including scroll positions) and removes it idempotently with
    clear missing-snapshot messages, using the same path resolution as the TUI.

## Phase 40 — task notifications (S–M) — DONE

70. **Task notifications ✅** when `notify` is enabled, task completion, failure,
    timeout and startup failures emit desktop/terminal notifications; cancelled
    tasks stay silent and existing crash/slow-stop notifications are unchanged.

## Phase 41 — strict doctor (S–M) — DONE

71. **`tux doctor --strict` ✅** treats warnings as failures in exit status and
    JSON `ok`, reporting error/warning counts when strict mode fails; normal
    doctor behavior keeps warnings informational.

## Phase 42 — live filtered log follow (S–M) — DONE

72. **Live grep during follow ✅** `tux logs --follow --grep RE` filters newly
    appended lines with buffered partial-line handling across chunks and log
    rotation/truncation; `--output` still conflicts with `--follow`.

## Phase 43 — service & task descriptions (S–M) — DONE

73. **Optional descriptions ✅** services and tasks accept optional `description`
    text (trimmed, max 160 chars, no control characters) validated in config and
    both editors; empty values normalize to absent. Details overlays, task manager
    metadata, `status`, `task list`/dry-run and `config show` include descriptions,
    and JSON outputs emit `description` only when set.

## Phase 44 — all-service environment introspection (S–M) — DONE

74. **`tux env --all` ✅** lists resolved environments for every configured
    service under `NAME:` headings, with `--json` (`{"services":[...]}`) and
    `--keys` variants; single-service text and JSON formats stay unchanged and
    combining `--all` with a name is rejected.

## Phase 45 — waited service stop (S–M) — DONE

75. **`tux stop --wait` ✅** accepts `--wait [--timeout N]` (including with
    `--with-dependents`), polls until each service leaves the running state and
    fails on timeout. Default timeout is the service stop timeout clamped to
    1-30s; `--timeout 0` and `--timeout` without `--wait` are rejected.

## Phase 46 — waited session shutdown (S–M) — DONE

76. **`tux down --wait` ✅** accepts `--wait [--timeout N]` and waits until the
    supervisor session is gone, defaulting to global `stop_timeout_secs` clamped
    to 1-30s and failing on timeout; `--timeout` requires `--wait`.

## Phase 47 — status name filter & descriptions (S–M) — DONE

77. **`tux status NAME` ✅** accepts an optional positional service name filter
    (unknown names error), preserves `--group`/`--state` filters and includes the
    optional description in text and JSON output.

## Phase 48 — config show filters & descriptions (S–M) — DONE

78. **`tux config show --service|--task` ✅** focuses output on one service or
    task, validates unknown names, rejects combining both flags and includes
    descriptions in text and JSON (omitted from JSON when unset).

## Phase 49 — default profile in settings editor (S–M) — DONE

79. **Settings `default_profile` ✅** the in-app settings editor lists and edits
    `default_profile`, with help text and validation through config reload so an
    undefined profile is rejected without touching the file.

## Phase 50 — palette copy actions (S–M) — DONE

80. **Copy service fields ✅** palette actions copy the selected service name,
    command and working directory to the clipboard with status feedback.

## Phase 51 — task manager metadata (S–M) — DONE

81. **Task manager details ✅** selected task details show the optional
    description alongside command, cwd, dependencies, timeout, retries and env
    keys.

## Phase 52 — doctor JSON summary counts (S–M) — DONE

82. **Doctor summary ✅** `tux doctor --json` includes a `summary` object with
    `ok`, `warn` and `error` check counts alongside the existing checks array.

## Docs debt to clear alongside — ✅ done
- Spec v1 now carries a status note at the top and its §7 `Enter` row is corrected
  (the spec is kept for architecture history).
- `design/focus-border-options.html` states the implemented cue (Option 2); the other
  prototypes remain as historical theme studies.

## Definition of done for each UI item
- `insta` snapshot in `tests/snapshots/` for the state (see `tui__01_initial`,
  `tui__10_narrow`) and `tests/tui.rs` unit coverage for geometry changes.
- `tests/tui_e2e.rs` coverage for anything that sends keys or talks to the backend.
- No new colour literals outside `apply_theme`; no blocking call added to the main loop.

Implemented tests in `tests/tui.rs`: `details_overlay_profile_badge_and_all_blockers`,
`messages_overlay_keeps_pinned_errors_until_dismissed`,
`short_terminal_collapses_hero_and_keeps_console`, `z_zooms_output_and_restores_rail`,
`theme_picker_previews_saves_and_cancels`,
`global_search_finds_matches_across_services_and_jumps`,
`unseen_activity_marks_rail_and_clears_on_select`,
`keymap_editor_rebinds_and_persists`,
`paste_is_ignored_outside_typing_and_reports_send_failure_in_typing`,
`service_editor_shows_inline_validation_and_field_help`,
`bulk_confirmation_can_be_cancelled`, `split_stage_shows_selected_and_next_service`,
`overview_grid_navigates_and_selects_service`,
`group_collapse_hides_rows_and_header_click_expands`,
`severity_rules_tint_lines_and_jump_between_matches`,
`theme_file_overrides_named_ansi_slots`,
`rail_reorder_persists_service_order_to_config`,
`structural_keys_are_remappable_and_validated`,
`named_modifier_and_range_bindings_work`; plus existing snapshots refreshed and
the e2e palette test updated for the bulk confirmation modal.
