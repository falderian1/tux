---
title: UI/UX roadmap
tags: [roadmap, ui, ux, design]
sourceRefs: [src/ui.rs, src/app.rs, design/ui-ux-roadmap.md]
lastReviewed: 2026-12-24
---

# UI/UX roadmap

UI/UX roadmap for tux, drafted 2026-12-24 and implemented the same day
(Horizon 0.2 + 0.3). Full document: `design/ui-ux-roadmap.md`.

## Shape of the plan

Three horizons, each item anchored to code locations:

- **Horizon 0.2 (S) — done** — settle the focus cue, expose `Ctrl+P` in footer hints,
  `i` service-details overlay, message history + pinned errors, short-terminal
  breakpoint, `z` zoom output, persisted theme picker (`t`).
- **Horizon 0.3 (M) — done (partials noted)** — global log search (`S`), grouped rail +
  profile badge, bulk-action confirmation modal, unseen activity markers (`Watch` poller
  + `•` rail marker), keymap coverage + `K` rebinding editor, inline editor validation +
  field help, typing-mode paste.
- **Explore (L) — done** — split stage (`\`), overview grid (`g`), regex severity
  rules in tux.json + `<`/`>` jumps, rail reorder persisted (`[`/`]`), theme file ANSI
  slot overrides, OSC 9/777 notification fallback.

## Constraints that drive it

- Named ANSI colours only; every colour change goes through `apply_theme`
  (see [[wiki/entities/ui-render-pipeline]]).
- Single screen + double-bordered overlays; plain borders for panes.
- Enter types into the pane (interactive mode); `q` never stops services.
- Definition of done per item: insta snapshot, `tests/tui.rs`, `tests/tui_e2e.rs`,
  no blocking calls in the main loop.

## Known docs debt

Spec v1 §4 calls TUI config editing a non-goal (shipped anyway); §7 says Enter attaches
(superseded by the `?` sheet). Design HTML prototypes predate plain borders.
