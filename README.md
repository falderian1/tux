# tux

`tux` is a terminal UI service manager for local development workflows. It starts,
stops, restarts and follows long-running commands in a tiled TUI, keeps their output
in scrollable previews, and runs them through a small local supervisor process over a
Unix socket and PTYs (no external tmux dependency).

Requires Linux (`/proc` telemetry and libc PTY support).

## Features

- Sidebar of services with live state, groups, dependencies, ports and crash status
- Streaming output preview with search, severity rules, line selection and copy
- Interactive typing mode (`Enter`), bracketed paste and detach-key forwarding
- Details, message history, global log search, overview grid and split stage
- Dependency graph overlay (`G`) in topological order with state, readiness,
  ports, groups and dependencies; remappable as the `graph` keymap action
- Zoom, group collapse, rail reordering and workspace snapshots
- Session snapshots save layout, filters, scroll, selection, theme, zoom/split,
  profile, wrap, split neighbour, overview view, task selection and output filter
- CLI task runner (`tux task list`, `tux task run NAME`) with dependency ordering,
  `--dry-run [--json]` plans, retries, per-task env/timeouts/descriptions,
  streaming output and process-tree cancellation; task completion/failure/timeout
  notifications when `notify` is enabled
- Service readiness gates (`wait_for_ready` + HTTP/TCP health probes) and restart
  policies with capped exponential backoff and configurable stability window
- Rotating persistent service logs (`log_max_bytes`, `log_max_files`) with
  regex filtering and file export; `tux logs --grep RE --output FILE` and live
  `--follow --grep RE` streaming filters
- Service dependency plans (`tux plan NAME`, `tux up --only NAME`, graph exports
  in text/dot/mermaid/json) and dependency-aware start/stop orchestration
  (CLI `--with-deps`/`--with-dependents`, TUI `A`/`D`)
- Environment, group, port and workspace inspection (`tux env [NAME | --all]`,
  `tux groups`, `tux ports`, `tux workspaces list|add|remove|prune`) plus
  group-scoped `tux up --group` and `tux status --group`
- CLI operations: `tux restart NAME`, `tux logs NAME` (tail/follow including
  rotated backups, `--grep`/`--output` and `--list` inventory), `tux wait`
  (single service, `--all` or `--group` readiness), `tux dependents`,
  `tux stop --wait [--timeout N]`, `tux down --wait [--timeout N]`,
  `tux doctor` (live health, duplicate-port checks, `--strict` fails warnings,
  JSON summary counts), `tux profiles`, `tux snapshot show|reset`, `tux init`,
  `tux config validate`, `tux config show [--json] [--secrets]` with
  `--service NAME` / `--task NAME` filters, `tux config fmt`, plus rich
  `status [NAME] --json` metadata (readiness, restart policy, health probe
  options, start/uptime, optional description) and `--group`/`--state` filters
- Readiness-aware orchestration: `tux up --wait`, `start --wait` and
  `restart --wait` accept `--timeout N` to wait for health checks in order
- Task execution timeouts (`timeout_secs`), configurable health probe timeouts
  and response expectations (`health_timeout_ms`, `health_expect`), and
  `default_profile` with CLI `--profile` override
- Sidebar token filters (`group:NAME`, `state:STATE`) alongside fuzzy matching,
  and details uptime/health metadata
- 14 built-in ANSI themes plus optional `theme_file` slot overrides
- CPU/RSS telemetry per running service with a tiny inline CPU sparkline
- Configurable keymap (in-app `K` editor or `keymap` in config), profiles,
  desktop notifications, custom palette tasks and external `$EDITOR` editing
- Optional service and task `description` fields (max 160 chars, no control
  characters) shown in details, status, config show and task manager metadata
- Palette copy actions for selected service name, command and cwd; task manager
  details show description, timeout, retries and env keys
- In-app service/env/settings/task editors (including `description` and
  `default_profile`) with dirty guards, scoped keymap editor, profile picker,
  task runner output/cancel/history, searchable context help, overlay
  mouse/scrollbars and Unicode-aware truncation

## Build and install

```bash
cargo build --release
sudo install -m755 target/release/tux /usr/bin/tux
```

`scripts/check.sh` runs the project quality gates: `fast` (default) checks
formatting, clippy and logic/TUI tests; `full` adds PTY and tmux end-to-end tests.

## CLI

```text
tux [OPTIONS] [COMMAND]

Options:
  -c, --config PATH   Path to tux.json (default: search cwd and parents)
      --profile NAME  Limit services to a named profile from the config
      --workspaces    Pick a registered workspace instead of local config

Commands:
  (none)              Open the TUI
  init [PATH]         Write starter tux.json (`--force`, `--session NAME`)
  up [--only NAME | --group GROUP] [--wait [--timeout N]]
                      Bootstrap/reconcile and autostart, print summary, exit;
                      --only starts NAME + deps; --group starts group members
                      and their deps (repeatable); --wait waits for readiness
  down [--all]        Stop the workspace session (`--wait [--timeout N]` waits
                      for shutdown); --all stops every supervisor and clears
                      the workspace registry
  status [NAME]       Print service status (JSON includes readiness/config/
                      started_at_ms/uptime_secs and optional description; filter
                      by NAME or with `--group GROUP` and `--state STATE`
                      repeatable running|idle|crashed|missing)
  env [NAME | --all]  Show resolved service environment (`--json`, `--keys`);
                      `--all` prints every configured service
  groups [--json]     List service groups and their members
  ports [--json]      List configured ports, live reachability and conflicts
  graph [--format F]  Export dependency graph (text, dot, mermaid or json)
  plan NAME [--json]  Show dependency-ordered start plan for a service
  dependents NAME     List direct (`--transitive` for all) dependent services
                      (`--json`)
  attach NAME         Follow a service log
  start NAME          Send the start command to a service (`--with-deps`,
                      `--wait [--timeout N]`)
  stop NAME           Send Ctrl+C to a service (`--with-dependents`,
                      `--wait [--timeout N]` waits for stop)
  wait [NAME]         Wait until a service is running and healthy (`--timeout N`,
                      `--json`); use `--all` or repeatable `--group GROUP`
  restart NAME        Stop a running service and start it again
                      (`--wait [--timeout N]` waits for readiness)
  logs [NAME]         Tail a service log (`--lines N`, `--follow`), filter lines
                      (`--grep RE`, including live with `--follow`), export a tail
                      (`--output FILE`) or list log files/backups with
                      `--list [--json]`
  doctor [--json]     Audit config, supervisor, logs, cwd, ports and health probes
                      (`--strict` also fails on warnings; JSON includes summary
                      counts for ok/warn/error checks)
  profiles [--json]   List profiles, targets and resolved services
  snapshot show|reset Show (`--json`) or delete the saved workspace snapshot
  config validate     Validate tux.json without starting services (`--json`)
  config show         Print resolved config, active profile and masked env
                      (`--json`, `--secrets` reveals values, `--profile` overrides,
                      `--service NAME` or `--task NAME` filters output)
  config fmt [--check] Format tux.json canonically, or check without writing
  task list [--json]  List custom tasks from tux.json
  task run NAME       Run a task in its configured cwd and stream its output
                      (`--dry-run [--json]` prints the ordered plan only)
  workspaces list     Print registered workspaces (`--json`)
  workspaces add PATH Register a config path as a workspace
  workspaces remove PATH  Remove a config path from the registry
  workspaces prune [--json]  Drop missing, invalid and duplicate entries
```

Workspace registry lives at `~/.config/tux/workspaces` (or
`$XDG_CONFIG_HOME/tux/workspaces`). The TUI discovers the nearest `tux.json` upward
from the current directory. `tux workspaces` commands work without a local config;
`tux env` prints resolved values (including inline overrides), so use `--keys` to
inspect names without exposing values; `tux env --all` prints each service under
`NAME:` headings (JSON groups entries under `services`). `tux config show`
masks env values unless `--secrets` is passed; `--service NAME` or `--task NAME`
focuses output on one entry. `tux logs --output` cannot combine with `--follow`;
`--grep` works for both tail and live follow. `tux task run --dry-run` never
spawns commands. `tux logs --list` reports configured log files and rotated
backup sizes. `tux status --json` includes `health_timeout_ms`/`health_expect`
when configured for a port and `description` when set. `tux stop --wait` and
`tux down --wait` default to the service/global stop timeout (clamped 1-30s);
`--timeout N` overrides it. `tux doctor --json` includes `summary` counts
(`ok`, `warn`, `error`). `--profile` always overrides `default_profile`.

## Configuration

`tux.json` uses strict JSON (`deny_unknown_fields`). `session` and `services` are
required.

```json
{
  "session": "myapp",
  "theme": "nord",
  "stop_timeout_secs": 15,
  "preview_lines": 500,
  "log_max_bytes": 10485760,
  "log_max_files": 3,
  "services": [
    {
      "name": "api",
      "cwd": ".",
      "cmd": "cargo run",
      "autostart": true,
      "restart": "on-failure",
      "restart_delay_ms": 500,
      "restart_max": 5,
      "restart_reset_secs": 30,
      "port": 8080,
      "health_path": "/healthz",
      "health_timeout_ms": 300,
      "health_expect": "\"status\":\"ok\"",
      "groups": ["backend"],
      "env_file": ".env",
      "env": {"RUST_LOG": "info"}
    },
    {
      "name": "worker",
      "cmd": "cargo run --bin worker",
      "depends_on": ["api"],
      "wait_for_ready": true,
      "ready_timeout_secs": 30
    }
  ],
  "tasks": [
    {"name": "migrate", "cmd": "cargo run --bin migrate", "cwd": "."},
    {"name": "seed", "cmd": "cargo run --bin seed", "depends_on": ["migrate"],
     "timeout_secs": 120}
  ]
}
```

### Top-level fields

- `session` (required): supervisor/session name.
- `services` (required): list of service definitions.
- `socket`: optional supervisor socket namespace.
- `detach_key`: key forwarded to leave interactive mode (default `C-q`).
- `stop_timeout_secs`: graceful stop timeout (default `15`).
- `preview_lines`: captured output lines per service (default `500`).
- `log_dir`: optional directory for persistent service logs.
- `log_max_bytes`: rotate a service log at this size in bytes when it reaches
  the threshold before the next start (default `0` = disabled; otherwise
  `1024`-`1000000000`). `log_max_files`: number of backups to retain
  (`1`-`20`, default `3`). Backups are named `<name>.log.1` ... `.N`;
  `tux logs --lines` reads them oldest-to-newest, and `--follow` resumes after
  rotation or truncation.
- `theme`: `auto`, `dark`, `light`, `mono`, or one of `ocean`, `forest`,
  `sunset`, `rose`, `nord`, `dracula`, `gruvbox`, `solarized`, `monokai`,
  `catppuccin` (default `auto`).
- `theme_file`: optional JSON object mapping named ANSI slots to named ANSI slots,
  e.g. `{"lightcyan": "magenta"}`; relative to the config directory.
- `severity`: list of `{ "level": "error"|"warn"|"info", "pattern": "regex" }`
  rules used to tint and jump between output lines.
- `notify`: enable desktop/terminal notifications (default `false`).
- `profiles`: map of profile name to list of service or group names.
- `default_profile`: optional profile applied by default; CLI `--profile` wins;
  editable in the in-app settings editor.
- `keymap`: map of action name to key token (see below).
- `tasks`: custom palette commands `{ "name", "cmd", "cwd"?, "depends_on"?,
  "timeout_secs"?, "retries"?, "env"?, "description"? }`. `name` is 1-32 chars
  `[A-Za-z0-9._-]`, unique; `description` is optional text up to 160 chars with
  no control characters; `cwd` defaults to `.` relative to config;
  `depends_on` lists task names that must succeed first (acyclic, deduplicated,
  run in order by `task run` and the TUI task manager); `timeout_secs`
  (`1-86400`) kills the task process tree and fails the run when exceeded;
  `retries` (`0-10`, default `0`) retries failed or timed-out attempts;
  `env` maps variable names to values overriding the inherited environment.

### Service fields

- `name` (required), `cmd` (required, single line), `cwd` (default `.`, relative
  to config directory; must exist), `description` (optional; max 160 chars, no
  control characters; shown in details/status/config show and JSON when set).
- `autostart` (default `false`), `stop_timeout_secs` (per-service override).
- `restart`: automatic restart policy `no` (default), `on-failure`, or `always`.
- `restart_delay_ms`: initial backoff in ms (default `1000`, max `60000`; doubles
  per attempt, capped at 60000). `restart_max`: max attempts per run (default `5`,
  range `1-100`); `restart_reset_secs` (`1-3600`, default `30`) resets attempts
  after that many seconds of stable running, and a manual start also resets them.
  Manual stop (`x`) and `Ctrl+C` suppress pending automatic restarts.
- `env_file` (relative to service `cwd`; if omitted, `.env` in `cwd` is loaded
  when present), `env` (inline map; overrides `env_file`).
- `shell`: optional single executable token used to run `cmd`.
- `groups`: sidebar grouping labels; `depends_on`: service names that block start.
- `port`: optional TCP port readiness probe; `health_path`: optional HTTP path
  (`/healthz`) probed on `port` (2xx/3xx means ready; requires `port`).
- `health_timeout_ms` (`50-30000`, default `300`) bounds probe connect/read/write;
  `health_expect` (max 120 chars, requires `health_path`) makes readiness require
  that substring in the probe response body.
- `wait_for_ready` (default `false`) / `ready_timeout_secs` (default `30`, range
  `1-600`): delay starting this service until every dependency is running and
  its port/HTTP health probe is ready; timeout reports the waiting dependency.
  A pending start is cancelled early if its waiting dependency crashes/misses or
  stops after running, unless that dependency has a pending restart/start.
- `url`: optional URL opened with `o`.

### Keymap tokens

Actions are remappable in config or with the in-app `K` editor. Tokens support a
single printable character, named keys (`Up`, `Down`, `Left`, `Right`, `Home`,
`End`, `PgUp`, `PgDn`, `Tab`, `S-Tab`, `Backspace`, `Delete`), `C-x`, `M-x`, and
ranges for `select_index` (e.g. `1-9`). Conflicts are rejected per scope
(global, service editor, env editor).

## Default keybindings

- Navigation: `j`/`k` or arrows, `h`/`l` or `Tab` focus, `1`-`9` select,
  `g` overview, `G` dependency graph, `\` split stage, `|` next split neighbour,
  `z` zoom output, `c` collapse group, `P` profile picker.
- Actions: `s` start, `A` start selected + transitive dependencies, `x` stop,
  `D` stop selected + transitive dependents, `r` restart, `X` kill, `R` reload
  config, `Enter` interactive/type, `T` task manager, `,` settings editor,
  `Esc` back/cancel.
- Info: `i` details (includes uptime, health timeout/expectation and restart
  reset window), `m` messages, `?` searchable context help, `t` theme
  picker, `W` workspace picker, `C-p` command palette.
- Sidebar filter (`/`): fuzzy name tokens plus `group:NAME` and `state:STATE`
  tokens (multiple tokens are ANDed).
- Output: `/` search, `f` filter lines, `~` wrap long lines, `{`/`}` pan,
  `S` global search, `n`/`N` matches, `>`/`<` severity jumps, `v` selection,
  `y` copy, `o` open URL, `e` edit service, `E` edit config.
- Scrolling: `C-d`/`C-u` half page, `C-f`/`C-b` page, `C-e`/`C-y` line,
  `Home`/`End`, `End` follows live output.
- Editor: `Enter` edit, `Tab` complete groups/dependencies, `C-s` save,
  `C-o` external editor, `C-n` new service, `C-e` env, `C-d` duplicate,
  `Delete` delete, `Esc` close/discard guard.

## Architecture

- `src/backend.rs`: supervisor process over a Unix socket; spawns service
  processes in PTYs, captures output, reports state/exit codes and `/proc` usage.
- `src/poller.rs`: background poll thread (`Select`/`Resize`/usage/capture),
  sending `PollMsg` back to the app.
- `src/app.rs`: application state, event handling, palette/actions and modes.
- `src/ui.rs`: ratatui rendering, layouts, themes, overlays and geometry helpers.
- `src/config.rs`, `src/editor.rs`, `src/external_editor.rs`: schema/validation,
  in-app service/env editors and external `$EDITOR` integration.
- `src/snapshot.rs`, `src/workspaces.rs`, `src/state.rs`: snapshots, registry,
  service-state transitions and pure helpers.

Design notes and roadmaps are in `design/`; the testing plan is
`design/tui-testing-plan.md`.
