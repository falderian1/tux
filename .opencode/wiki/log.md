# Wiki log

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
