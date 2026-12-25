---
title: UI render pipeline
tags: [ui, ratatui, layout, theming]
sourceRefs: [src/ui.rs, src/state.rs, src/config.rs]
lastReviewed: 2026-12-24
---

# UI render pipeline

`src/ui.rs` (~98KB) owns every frame. Pure render functions take `&App` and a `Frame`;
all state mutation lives in `src/app.rs`.

## Frame anatomy (`render_with_now`, ui.rs:766-811)

- **Top bar** (`render_top_bar`, 1235-1294): app name, session name, state-count summary.
- **Sidebar rail** (`render_sidebar`, 1512-1582): 26% width clamped to 28..42 cols;
  below `NARROW_BREAKPOINT = 72` it becomes an overlay (`render_sidebar_overlay`).
- **Stage** (`render_stage`, 1584-1666): 3-line hero (`render_hero`, 2027-2129) +
  console (`render_console`, 2240-2342) + 1-line actionline (`render_actionline`,
  1688-1818). Console is skipped when `console_h < 3`.
- **Footer** (`render_footer`, 2423-2475): priority-ranked key hints
  (`SIDEBAR_HINTS` / `PREVIEW_HINTS` / `NARROW_*` / `INTERACTIVE_HINTS`, ui.rs:44-98,
  remapped through `Keymap`) or the 3-second `status_msg`.
- **Overlays**: help (searchable), palette (`Ctrl+P`), service editor, env editor,
  workspace picker, edit-failure modal, kill confirm — all `BorderType::Double`,
  panes `BorderType::Plain`.

## Theming

`apply_theme` (1195-1233) post-processes the finished buffer: `Auto` is a no-op, `Dark`
dims/remaps light colours, `Light` maps cyan→blue, yellow→magenta, darkgray→gray, `Mono`
collapses to Reset. Only named ANSI slots, DIM/BOLD, Reset — see
[[wiki/concepts/ui-ux-roadmap]].

## Services state

`src/state.rs:7-13` defines `ServiceState { Missing, Idle, Running(String), Crashed(i32),
Unknown }` plus `Op::Stopping { since, restart }`; hero and rail both derive their glyphs
from `classify` (58-81). Fuzzy filter uses `fuzzy_score` (240-267); preview search uses
`matching_lines` (282-294).
