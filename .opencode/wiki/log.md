# Wiki log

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
