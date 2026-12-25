---
title: TUI testing plan (visual + logic)
tags: [testing, tui, visual, logic, insta, tmux]
sourceRefs: [design/tui-testing-plan.md, tests/tui.rs, tests/tui_e2e.rs, tests/pty.rs, tests/integration.rs, src/backend.rs]
lastReviewed: 2026-12-24
---

# TUI testing plan (visual + logic)

Plan lives at `design/tui-testing-plan.md` (implemented Dec 25 2026;
status and dev commands in §10).

## Implementation summary

- **Logic (tests/tui.rs)**: table-driven every-`KEYMAP_ACTIONS` default+remap test,
  scoped/token conflict tests, overlay/mode boundaries, editor/env boundaries,
  persistence/reorder reload errors, mouse split/zoom/header hit tests, recording
  backend seam (`Backend::recording()` / `recorded()`), invariant checker after each
  cycle.
- **Visual (tests/tui.rs + tests/snapshots)**: 73 insta snapshots (9 prior + 64 new
  `viz_*` baselines), geometry render-vs-layout roundtrip across sizes/zoom/split,
  `rail_hit_at` mapping, overlay isolation, source + cell colour-policy tests, theme
  matrix, unicode/tiny-size sweeps.
- **Fuzz**: deterministic 1200-cycle fuzz over keys/mouse/resize/messages/paste with
  `check_app_invariants` every cycle and colour policy every 100 cycles.
- **Real terminal**: `tests/pty.rs` (portable-pty + vt100) PTY smoke tests for
  enter/leave alternate screen, cursor, mouse and bracketed-paste sequences, resize
  recovery; `tests/tui_e2e.rs` live tmux cases for split/zoom resize and bracketed paste.
  `main.rs` enables/disables bracketed paste in terminal setup/teardown/panic hook.

## Dev tiers

- Fast: `INSTA_UPDATE=no cargo test --offline --lib --bin tux --test integration --test tui` (~12 s) + `cargo fmt --check`.
- Snapshot gate: `INSTA_UPDATE=no cargo test --offline --test tui`.
- Full: `cargo test --offline` (adds tmux e2e + PTY smoke).
- Refresh snapshots: `INSTA_UPDATE=always cargo test --offline --test tui visual_`; review `.snap.new` first.

See [[wiki/concepts/ui-ux-roadmap]] and [[wiki/entities/ui-render-pipeline]].
