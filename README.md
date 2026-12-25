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
- Zoom, group collapse, rail reordering and workspace snapshots
- Session snapshots save layout, filters, scroll, selection, theme and zoom/split
- 14 built-in ANSI themes plus optional `theme_file` slot overrides
- CPU/RSS telemetry per running service with a tiny inline CPU sparkline
- Configurable keymap (in-app `K` editor or `keymap` in config), profiles,
  desktop notifications, custom palette tasks and external `$EDITOR` editing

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
  up                  Bootstrap/reconcile and autostart services, print summary, exit
  down [--all]        Stop the workspace session; --all stops every supervisor and
                      clears the workspace registry
  status [--json]     Print service status
  attach NAME         Follow a service log
  start NAME          Send the start command to a service
  stop NAME           Send Ctrl+C to a service
```

Workspace registry lives at `~/.config/tux/workspaces` (or
`$XDG_CONFIG_HOME/tux/workspaces`). The TUI discovers the nearest `tux.json` upward
from the current directory.

## Configuration

`tux.json` uses strict JSON (`deny_unknown_fields`). `session` and `services` are
required.

```json
{
  "session": "myapp",
  "theme": "nord",
  "stop_timeout_secs": 15,
  "preview_lines": 500,
  "services": [
    {
      "name": "api",
      "cwd": ".",
      "cmd": "cargo run",
      "autostart": true,
      "port": 8080,
      "groups": ["backend"],
      "env_file": ".env",
      "env": {"RUST_LOG": "info"}
    },
    {
      "name": "worker",
      "cmd": "cargo run --bin worker",
      "depends_on": ["api"]
    }
  ],
  "tasks": [
    {"name": "migrate", "cmd": "cargo run --bin migrate", "cwd": "."}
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
- `theme`: `auto`, `dark`, `light`, `mono`, or one of `ocean`, `forest`,
  `sunset`, `rose`, `nord`, `dracula`, `gruvbox`, `solarized`, `monokai`,
  `catppuccin` (default `auto`).
- `theme_file`: optional JSON object mapping named ANSI slots to named ANSI slots,
  e.g. `{"lightcyan": "magenta"}`; relative to the config directory.
- `severity`: list of `{ "level": "error"|"warn"|"info", "pattern": "regex" }`
  rules used to tint and jump between output lines.
- `notify`: enable desktop/terminal notifications (default `false`).
- `profiles`: map of profile name to list of service or group names.
- `keymap`: map of action name to key token (see below).
- `tasks`: custom palette commands `{ "name", "cmd", "cwd"? }`. `name` is 1-32
  chars `[A-Za-z0-9._-]`, unique; `cwd` defaults to `.` relative to config.

### Service fields

- `name` (required), `cmd` (required, single line), `cwd` (default `.`, relative
  to config directory; must exist).
- `autostart` (default `false`), `stop_timeout_secs` (per-service override).
- `env_file` (relative to service `cwd`; if omitted, `.env` in `cwd` is loaded
  when present), `env` (inline map; overrides `env_file`).
- `shell`: optional single executable token used to run `cmd`.
- `groups`: sidebar grouping labels; `depends_on`: service names that block start.
- `port`: optional TCP port readiness probe; `url`: optional URL opened with `o`.

### Keymap tokens

Actions are remappable in config or with the in-app `K` editor. Tokens support a
single printable character, named keys (`Up`, `Down`, `Left`, `Right`, `Home`,
`End`, `PgUp`, `PgDn`, `Tab`, `S-Tab`, `Backspace`, `Delete`), `C-x`, `M-x`, and
ranges for `select_index` (e.g. `1-9`). Conflicts are rejected per scope
(global, service editor, env editor).

## Default keybindings

- Navigation: `j`/`k` or arrows, `h`/`l` or `Tab` focus, `1`-`9` select,
  `g` overview, `\` split stage, `z` zoom output, `c` collapse group.
- Actions: `s` start, `x` stop, `r` restart, `X` kill, `R` reload config,
  `Enter` interactive/type, `Esc` back/cancel.
- Info: `i` details, `m` messages, `?` searchable help, `t` theme picker,
  `W` workspace picker, `C-p` command palette.
- Output: `/` search, `S` global search, `n`/`N` matches, `>`/`<` severity jumps,
  `v` selection, `y` copy, `o` open URL, `e` edit service, `E` edit config.
- Scrolling: `C-d`/`C-u` half page, `C-f`/`C-b` page, `C-e`/`C-y` line,
  `Home`/`End`, `End` follows live output.
- Editor: `Enter` edit, `C-s` save, `C-o` external editor, `C-n` new service,
  `C-e` env, `Esc` close.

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
