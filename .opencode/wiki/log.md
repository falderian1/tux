# Wiki log

## [2026-12-27] update | descriptions, env --all, wait flags, filters, palette copies & doctor summary
- Added optional `description` fields for services and tasks (trimmed, max 160
  chars, no control chars) with config/editor validation, details/task manager
  display and conditional JSON/text output across status/config/task commands.
- Added `tux env --all` (text, JSON, keys), `tux stop --wait [--timeout]`,
  `tux down --wait [--timeout]`, `tux status NAME`, `tux config show`
  `--service`/`--task` filters, and settings-editor `default_profile`.
- Added palette copy actions for service name/command/cwd, task manager metadata
  (timeout/retries/env), and `tux doctor --json` summary counts.
- Updated README/roadmap and added config/editor/integration/TUI coverage, with
  refreshed service editor snapshots.

## 2026-12-26 update | task env/retries, config/profile/snapshot CLI, wait flags, notifications & live grep
- Added task `env` maps and `retries` (`0-10`) with config/editor validation,
  CLI/TUI retry handling, env propagation and dry-run/list metadata.
- Added `tux config show [--json] [--secrets]`, `tux profiles [--json]`, and
  `tux snapshot show|reset`, plus `doctor --strict` warning failures.
- Added `--wait [--timeout]` on `up`, `start`, and `restart`; live
  `logs --follow --grep RE` filtering; task completion/failure/timeout
  notifications when enabled.
- Updated README/roadmap and added config, editor, parser, integration, and TUI
  coverage for the new behavior.

## [2026-12-26] update | task timeouts, probe options, filters, multi-wait & profiles
- Added task `timeout_secs` validation/editor/CLI/TUI process-tree timeouts and
  dry-run/list metadata; health probe `health_timeout_ms` and `health_expect`
  validation/editor/details/status and expectation/timeout-aware probing.
- Added `tux dependents`, multi-target `tux wait --all/--group`, `status --state`
  filtering, `logs --list [--json]`, sidebar `group:`/`state:` token filters,
  `default_profile` with CLI override, and details uptime/health metadata.
- Updated README/roadmap and added unit, editor, poller, parser, integration and
  TUI tests/snapshots.

## [2026-12-26] update | ports, exports, scaffolding, dry-run, TUI deps, metadata & workspaces
- Added `tux ports` live reachability/duplicate reporting and doctor duplicate-port checks;
  `tux graph` text/dot/mermaid/json exports; `tux init` and `tux config fmt [--check]`.
- Added `tux logs --grep/--output` (conflicting with `--follow`), `tux task run --dry-run [--json]`,
  `restart_reset_secs` validation/editor/details/runtime, and supervisor `started_at_ms`
  with `status --json` `started_at_ms`/`uptime_secs`.
- Pending readiness starts now cancel early on dependency crash/missing/stopped unless
  dependency is restarting/pending; added TUI `A`/`D` dependency actions, palette/help/keymap
  entries; added `tux workspaces list|add|remove|prune` registry CLI.
- Updated README/roadmap and added unit, parser, integration, TUI and workspace coverage.

## [2026-12-26] update | dependency graph & environment/group CLI phases
- Added the `G` dependency graph overlay with topological indentation, state,
  readiness, ports, groups/deps, navigation/jump, contextual help, palette entry
  and remappable `graph` keymap action, plus unit/snapshot coverage.
- Added `tux env NAME [--json] [--keys]` and `tux groups [--json]`, amplified
  `tux up --group`/`tux status --group` filtering and validation, and parser and
  integration coverage.
- Updated README and roadmap for Phases 11 and 12.

## [2026-12-26] update | dependency orchestration & readiness status phases
- Added dependency planning helpers (`service_plan`, topological/shutdown plans,
  direct dependents) and CLI `plan`, `up --only`, `start --with-deps`, `stop
  --with-dependents`; details overlay lists dependents.
- Added `tux wait NAME [--timeout N] [--json]` using live TCP/HTTP probes, plus
  richer `tux status --json` metadata (ready, autostart, restart, deps, port,
  health_path, url).
- Updated README/roadmap and added config, parser, integration and snapshot
  coverage for Phases 9 and 10.

## [2026-12-26] update | log retention, diagnostics & validation phases
- Added top-level `log_max_bytes`/`log_max_files` validation and settings editor
  fields; supervisor rotates `<name>.log` to numbered backups before service start.
- `tux logs --lines` now tails across rotated backups; `--follow` tracks inode and
  length to survive rotation/truncation, and health probe parsing handles partial
  reads.
- `tux doctor` runs live bounded TCP/HTTP probes (warn when unreachable); added
  `tux config validate [--json]` with profile support and nonzero error exit.
- Added unit/integration coverage and updated README/roadmap.

## [2026-12-25] update | readiness probes & CLI operations phases
- Added `health_path`, `wait_for_ready`, `ready_timeout_secs` config fields,
  validation, service editor fields and details readout.
- Poller health probes now support bounded HTTP `GET` path checks with TCP
  fallback; app starts queue on dependencies until running + healthy, with
  timeout/cancel cleanup and tests.
- Added `tux restart NAME`, `tux logs NAME` (tail/follow) and `tux doctor`
  (text/JSON checks, nonzero on errors), plus unit/integration coverage.
- README/roadmap updated for Phase 5 and Phase 6.

## [Dec 26 2026] update | supervision & recovery phase
- Added service `restart` policy (`no`/`on-failure`/`always`), `restart_delay_ms`
  and `restart_max` config validation/defaults plus service editor fields.
- App supervisor schedules auto-restart with capped exponential backoff, attempt
  limits, manual-stop suppression, 30s stable-running reset and config-change reset;
  details overlay shows policy, delay, attempts and pending state.
- Tests: config parse/validation edges, editor roundtrip, app scheduling modes,
  backoff cap, limit, tick firing, stable reset, reload reset, details readout;
  snapshots updated.

## [2026-12-25] update | task orchestration phase
- Added `tasks[].depends_on` validation (known targets, no self/cycle), stable
  `config::task_plan` resolution with shared-dependency dedupe.
- `tux task run NAME` runs dependency plan in order and stops on first failure;
  task list JSON includes `depends_on`.
- TUI task editor exposes `depends_on` (comma-separated), task manager shows deps,
  and the run loop chains captured task plans with cancellation/failure propagation.
- Tests: config task validation/plan order, CLI dependency ordering/failure stop,
  TUI dependency rendering/editor/plan.

## [2026-12-25] update | workflow & continuity phase
- Added `tux task list [--json]` and `tux task run NAME`: config tasks run in their
  resolved cwd with streamed output and exit-code propagation.
- Hardened TUI task cancellation with a dedicated process group per captured task;
  `kill_task_tree` kills children so stdout/stderr readers finish and task status settles.
- Expanded snapshots with profile, wrap, split neighbour, overview filter/sort,
  task-manager selection and output filter; old snapshots deserialize with defaults.
- Tests: CLI task list/run integration, process-tree cancel/output capture, snapshot
  defaults/roundtrip and TUI snapshot continuity.

## [2026-12-24] update | finish and polish
- Added CPU history per service and `cpu_sparkline` in the hero; poller samples
  usage for all panes instead of only the selected pane.
- Snapshots now persist filter, zoom and split layout in addition to workspace,
  selection, focus, search, scroll and theme; old snapshots deserialize with defaults.
- Updated palette copy for 14 themes and filter/layout snapshot wording; refreshed
  palette snapshots; added README with CLI, config schema, keybindings and architecture.
- Config reload now disables split when fewer than two services remain, clamps any
  open overview index and recalculates preview geometry; added a regression test.

## [2026-12-24] update | custom palette tasks
- Added `tasks` to `tux.json` (`[{"name","cmd","cwd"?}]`) with validation and
  cwd resolution relative to config; tasks appear as `run task <name>` in the
  command palette.
- Palette queues `App.task_request`; main loop spawns `sh -c <cmd>` detached in
  the task cwd, reports `task started` / failure status, and reaps the child.
- Tests: config validation cases, palette request queue, shell spawn in cwd and
  missing-cwd error.

## [2026-12-24] update | TUI testing plan restored
- Restored the testing-plan implementation after reset loss, merged with `down --all`
  and premade themes: 73 insta snapshots, 110 tui tests, PTY smoke tests, extra tmux
  e2e cases, bracketed paste, backend recording seam, harness invariants/fuzz.
- Refreshed the theme picker snapshot for the 14-theme list and updated the theme
  boundary test to expect `catppuccin` as the last entry.

## [2026-12-24] update | premade themes
- Extended `Theme` with ten ANSI-only premade palettes (`ocean`, `forest`, `sunset`,
  `rose`, `nord`, `dracula`, `gruvbox`, `solarized`, `monokai`, `catppuccin`);
  parser, labels, cycling and snapshot restore cover all 14 themes.
- `apply_theme` remaps named slots per preset and still applies `theme_file`
  overrides afterward; `Mono` remains Reset. Theme picker scrolls when the list
  exceeds popup height. Added config/theme picker/remap tests.

## [2026-12-25] update | tux down --all
- Added `tux down --all`: sends supervisor Shutdown to every `tux-*.sock` in the temp
  directory (stopping all sessions/services and exiting supervisors, pruning stale
  sockets/state dirs) and clears the workspace registry. Works without a local config.
  Added CLI parse, registry-clear, and socket-shutdown tests.

## [2026-12-24] update | keymap fully tokenized
- Closed the last roadmap caveat: `Keymap` stores typed key tokens (char, named key,
  Ctrl/Alt combo, nine-key range); Tab, arrows, PgUp/PgDn, Home/End, Ctrl+letter scroll
  keys, digit range, editor/env-edit keys all remappable with scoped conflict validation;
  `K` captures named/modifier keys. Added `named_modifier_and_range_bindings_work`.

## [2026-12-24] update | roadmap Explore implemented
- Implemented Explore 15–20: split stage (`\`), overview grid (`g`), regex severity
  rules + `<`/`>` jumps, rail reorder persisted to tux.json (`[`/`]`), theme_file ANSI
  slot overrides, OSC 9/777 notification fallback.
- Closed partials: group collapse (`c`/header click), structural printable keys
  remapped (`e`,`E`,Ctrl+`p`,`n`,`N`, plus new actions).
- Tests: 84 tui + 6 bin tests; added 9 explore tests; `regex` dependency added
  (offline cache).

## [2026-12-24] update | roadmap implemented
- Implemented UI/UX roadmap Horizon 0.2 (1–7) and Horizon 0.3 (8–14; 9 collapse and
  structural keymap actions partial). Added overlays/messages/theme picker/global search/
  keymap editor, zoom, short-terminal hero collapse, watch-based unseen markers, bulk
  confirmation modal, inline editor validation, paste handling.
- Tests: added 11 tests in tests/tui.rs, updated palette bulk tests + e2e modal flow,
  refreshed insta snapshots. Explore 15–20 remain future work.

## [2026-12-24] ingest | UI/UX roadmap
- Drafted `design/ui-ux-roadmap.md` from UI/UX audit of working tree (Horizon 0.2/0.3 + Explore).
- Seeded wiki: entities/ui-render-pipeline, concepts/ui-ux-roadmap.
