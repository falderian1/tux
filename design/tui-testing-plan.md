# tux — full TUI testing plan (visual + logic)

Status: implemented · Dec 25 2026 · baseline: commit `a329b3e`
Scope: the whole TUI surface (ratatui rendering, key/mouse input, overlays, config/IO
round-trips, live tmux/PTY behaviour). Two axes in parallel: **logic** (state after
each event) and **visual** (what the screen actually shows).

## 1. Current baseline (do not rebuild)

| Layer | Where | Count | What it already covers |
| --- | --- | --- | --- |
| Unit | `src/*` | 69 lib + 6 bin | state machine, classify, scroll math, fuzzy, config validation, keymap tokens, editor save/validate, snapshot, poller parse, OSC |
| Integration | `tests/integration.rs` | 27 | backend/supervisor socket, poller, CLI |
| Cycle TUI | `tests/tui.rs` | 85 | `Harness` (TestBackend, `Ev` enum Key/Resize/Tick/Msg/Mouse, injected `now`, `snap()`), per-cycle logic, some cell-style checks, `random_cycles_keep_invariants_and_render` |
| Snapshots | `tests/snapshots/` | 9 | initial, unknown, help, running output, error, poll error, scrolled, kill confirm, narrow |
| Live e2e | `tests/tui_e2e.rs` | 15 | real binary in tmux, tmux backend, palette, resize, relink, editor handoff, external session, palette bulk |
| PTY helper | `tests/pty_plain_attach.py` | — | plain attach path |

### Gaps this plan closes

- Only 9 snapshots; new overlays/states have no visual baseline: details, messages,
  global search, theme picker, overview, split stage, keymap editor, workspace picker,
  service editor + inline error, env editor, edit-failure popup, confirm-bulk, confirm-kill
  with errors, grouped/collapsed rail, severity tinted lines, theme overrides, unseen marks.
- Visual coverage is mostly `expect_text`; only a few cells assert colours/modifiers.
- No systematic breakpoint/size matrix (only one 60×20 narrow case, a few tiny resizes).
- No geometry property tests tying left/right console rects to hit testing in split/zoom.
- No table-driven coverage of every keymap action (default + remapped + scoped conflict).
- Logic tests cover most modules, but later features (global search navigation, bulk
  confirm cancel, keymap editor named capture, rail reorder failures, severity wrap,
  collapse edge cases, mouse on header/split, paste failure paths, reload preserving
  theme override) are thinner than the core state machine.
- No dedicated `INSTA_UPDATE=no` CI gate, no snapshot redaction policy, no test tiering.

## 2. Test architecture (three committed layers + live pass)

Keep the app as-is: `handle_key`/`handle_mouse` are the update step, `render_with_now`
is the draw step, `Harness::send(ev)` already runs one event then one draw. Do not add a
second architecture just for tests.

### Layer A — Logic cycle tests (`tests/tui.rs`, ms)

One event -> one draw -> assert state (and optionally side-effect requests).
Use `Harness::rx` (`PollCmd`) to observe what would hit the backend; use temp configs
for file writes. Every event is its own cycle, and a failure prints the cycle number.

### Layer B — Visual scenario tests (`tests/tui.rs` + `tests/snapshots/`, ms)

Same harness, `TestBackend` + `insta`:
- **Full-screen snapshots** for canonical states (`h.snap("label")` -> `NN_label.snap`).
- **Targeted cell assertions** when colour/modifier matters (not visible in snapshot
  text): `buffer[(x,y)].style().fg / add_modifier`, reverse selection, scrollbar thumb,
  severity red/yellow/cyan, focus border Cyan vs DarkGray vs Yellow typing, theme remap.
- **Geometry invariants** in `src/ui.rs` tests: `preview_inner_size_layout`,
  `preview_text_position_layout`, `rail_hit_at`, `service_at_position`, narrow overlay
  all agree with rendered rects for any `(w,h,zoom,split,scroll,lines)`.

### Layer C — Real-terminal tests

- Keep `tests/tui_e2e.rs` (tmux) for real tmux backend + process lifecycle.
- Add a small PTY smoke test using `portable-pty` + `vt100` (or extend the Python
  helper) only for terminal-level guarantees: raw mode enter/exit, alternate screen
  restore, panic hook restore, SIGWINCH resize, bracketed paste on stdin, exit status.
  Keep it to ~5 smoke tests; do not move render/logic tests here.

### Layer D — Live pass before touching behaviour

Skill protocol (`rust-tui-test`): drive the real binary once via `tui-drive.sh`
(`tmux`, or `foot` if requested) step by step and record the cycle list before writing
new tests. A bug found live gets a Layer A/B regression test first, then a fix.

## 3. Visual test matrix

### 3.1 Sizes (snapshot + invariant at each)

| Class | Sizes | Expected |
| --- | --- | --- |
| Canonical | 80×24, 120×30, 160×40 | full layout, snapshot each major state at 80×24 and 120×30 |
| Breakpoint | 71×24, 72×24, 59×20, 60×20 | rail overlay vs wide rail flips exactly at 72; side-by-side split flips at content width 60 |
| Short | 80×14, 80×16, 80×10 | hero collapses to 1 line before console disappears; actionline intact |
| Narrow | 40×10, 30×8 | footer critical hints survive, sidebar overlay usable |
| Tiny / degenerate | 20×6, 10×3, 1×1, 0×0 | no panic, saturating maths, no garbage, `preview_text_position` None |
| Zoom/split | 140×30 split on/off, zoom on/off | left/right console widths match hit testing and resize cols |

Assertion per size: `unwrap()` no panic on `Harness::new` + draw; snapshot only the
canonical/representative ones (don't snapshot every combination).

### 3.2 State matrix for snapshots

For each state, snapshot at 80×24 (wide) and 60×20 (narrow) where layout differs:

- **Service states**: Running(proc), Idle, Stopping normal, Stopping slow (`!`/slow
  actionline), Crashed(exit code), Missing, Unknown; each with no port/port ready/port
  waiting, cpu/rss present, cwd long, cmd long, unseen `•`.
- **Focus & modes**: Sidebar focus, Preview focus, interactive typing (yellow border +
  cursor), selection active, search editing/applied with matches/no matches, filter
  editing/matches/no matches, collapsed group (`▸ group · N`), grouped headers.
- **Overlays** (open, scroll, selected item): help (empty query, query matching, scrolled),
  palette (unfiltered, filtered, selected), service editor (clean, editing a field,
  inline validation error + red field, long values), env editor (file/inline, error),
  workspace picker, edit-failure, confirm kill (wide/narrow), confirm bulk (stop all,
  restart group, list overflow), details (full record, long deps), messages (empty,
  many with pinned error), global search (empty, hits, no hits, selected), overview
  (1/2 columns, selected, crashed/port/unseen), theme picker, keymap editor (list,
  capturing, conflict error), split stage (wide, right console).
- **Themes**: Auto, Dark, Light, Mono, custom `theme_file` (`cyan -> magenta`), severity
  rules (error/warn/info), mono + overrides (still Reset). Snapshot text is identical
  across themes; assert colours by cell (never RGB; only named ANSI/Reset).
- **Pinned status vs transient**: footer hint legend, status message, pinned error
  after tick, queued message rotation.

Snapshot hygiene:
- Use fixtures from `fixture_app()` (deterministic session `demo`, service names,
  `/tmp` cwd, injected `now`). Set time-dependent fields explicitly; never snapshot
  absolute paths from temp dirs — either inject a stable path or use
  `insta::with_settings!` filters for temp dir prefixes.
- Snapshot names follow `tui__NN_label.snap` (harness already prefixes cycle number).
  Keep one snapshot per file; no inline snapshots for full screens.
- Review every diff visually (`cargo insta review` if installed, otherwise inspect
  `.snap.new` diff). CI runs `INSTA_UPDATE=no cargo test`; never auto-accept in CI.

### 3.3 Visual invariants beyond snapshots

- **Colour policy**: grep/test that all `Color::` literals in `src/ui.rs` are named ANSI
  or `Reset`, `apply_theme` is the only place remapping occurs, and theme overrides only
  map named slots to named slots. Cell test for each state's key focus cue.
- **Geometry consistency**: for every size in the matrix, for every visible preview line
  and a sample of columns, `preview_text_position_layout(...) == Some((line, col))`
  must round-trip with where `render_console_pane` placed that text. Run the same for
  split and zoom, and assert `rail_hit_at` maps row -> same service row index rendered.
- **Overlay isolation**: after opening and closing each overlay, the underlying screen
  equals the pre-open snapshot (no stale cells; `Clear` used).
- **Truncation/unicode**: long service names, long cmd, CJK/emoji lines, combining marks;
  no line exceeds width, no panic, layout intact.
- **No stale state after resize**: resize while overlay open -> layout recalculated,
  popup still fits, content not clipped to previous size.

## 4. Logic test matrix

### 4.1 Keymap & input (table-driven)

- Every action in `KEYMAP_ACTIONS`: default key triggers its state change; a remapped
  token triggers it and the old default is ignored (for printable, named, Ctrl, Alt,
  range tokens). Cover scoped actions: global, service editor, env editor.
- Conflict validation: duplicate token in same scope rejected; same token across
  scopes accepted; range expansion conflicts; unknown action; invalid token; reserved
  legacy behavior documented; keymap editor capture of `Enter`, `Tab`, `S-Tab`, arrows,
  `C-*`, `M-*`, range, plus `d` reset and persistence to temp `tux.json`.
- Key event filtering: `KeyEventKind::Press` only (main), Ctrl/Alt combinations don't
  leak into text input, shifted chars, Alt+digit in typing mode.

### 4.2 Modes, overlays, state machine

Table per mode/overlay: open -> navigate -> boundary -> activate -> cancel -> reopen.
Cover:
- `Mode::Normal`, `ConfirmKill` (y/n/Esc), `ConfirmBulk` (y/n/Esc, immediate path when
  nothing running, cancel leaves ops untouched; group stop/restart).
- Help search/scroll, palette filter/run/close, workspace picker open/select/cancel.
- Service editor: field nav, edit/commit/cancel, Ctrl+N/E/O/S, inline error clears on
  edit/nav, save failure keeps editor open, successful save reloads/restarts.
- Env editor: file vs inline, add/delete/toggle target, commit error, save error.
- Details/messages/global search/overview/theme picker/keymap editor: scroll bounds,
  selection wrap/clamp, Enter apply/jump, Esc close, underlying state untouched.
- Typing mode: Esc/Ctrl+Q exit, keys sent via backend, `send_literal` on paste, paste
  ignored outside typing, missing pane exits with message.
- Selection/search/filter: visual selection anchors/space/copy, search match jumps,
  n/N wrap, no-match message, filter ranking/restore selection.
- Service state transitions: `state::classify/advance/stop/restart/topo_order` exhaustive
  table incl slow stop, unknown deps, cycles, crashed exit code, exit-status discard;
  app-level apply ordering (Usage/Health/Panes/Capture/Errors/SessionLost) including
  stale polls, relink once, unseen counting for non-selected captures only, cleared on
  select.
- Settings persistence: snapshot save/restore (workspace mismatch, missing file, scroll,
  search, focus, theme), reload config keeps theme override, invalid reload keeps old
  model, rail reorder persists/rejects mismatched on-disk services, config save errors
  leave files untouched.
- Notifications/ready state: notify request only when enabled, one per crash/slow event,
  OSC fallback selection by TERM/TERM_PROGRAM, sanitized text.
- Mouse: click row/hit header collapse, wheel, drag selection, right-click copy, hover
  focus, narrow overlay click-outside, split/zoom hit-test consistency, popup mouse
  swallowed.
- Geometry pure functions: all edge values 0/1/2/boundaries; scroll math; `hero_height`;
  `service_window`; `preview_text_position` unseen/scroll combinations.

### 4.3 Backend seam

Before adding command-heavy tests, introduce/extend a recording seam on the existing
`Backend` (or wrap calls behind a small trait / injectable command channel) so tests can
assert *what would be sent*: start/stop/restart/kill session, `send_key`/`send_literal`,
`capture`, `resize_window`, `bind_window_keys`, `open_url`, clipboard `copy_request`,
notify request, external editor request, workspace request. No tmux needed for logic
tests. Keep a handful of real backend tests in `tests/integration.rs`.

### 4.4 Invariants + fuzz

Extend `random_cycles_keep_invariants_and_render` into a reusable invariant checker run
after **every** random cycle:
- `selected < services.len()`, selected's group expanded/visible.
- scroll offset <= `max_scroll(lines, vp)`; follow implies scroll == 0 and new_lines == 0.
- split true requires services.len() > 1 and valid preview geometry; zoom/split geometry
  never underflows.
- overlays mutually exclusive where expected; `mode == ConfirmBulk` implies
  `pending_bulk.is_some()`; `ConfirmKill` not simultaneous with editors.
- keymap bindings unique per scope; `theme_overrides` only valid ANSI names.
- No panic for random sizes 0..200 × 0..60 and random events (keys, mouse, resize,
  ticks, poll messages, paste).
- Use proptest optionally (add dev-dependency) once deterministic fuzz finds a real
  bug; shrink to a named scenario test. Keep the existing deterministic RNG test fast
  in default CI.

## 5. Real-terminal / e2e plan

Keep `tests/tui_e2e.rs` as the integration proof for things mocks cannot catch:
- start/attach/detach lifecycle, session lost/relink once, stop/start/restart/kill,
  palette bulk confirm flow, theme cycle, external editor save/rollback/failure,
  workspace switch, config/keymap/env persistence round-trip, mouse enable/disable.
- Add e2e case for **new terminal features** only where real output matters: bracketed
  paste into interactive pane (if terminal supports), OSC notification fallback bytes
  in a PTY, SIGWINCH resize with split/zoom, recovery after panic hook.
- PTY smoke (`portable-pty` + `vt100`, or extend `pty_plain_attach.py`): start binary,
  wait for screen, one key, resize, exit; assert alternate-screen leave sequence and
  exit status; kill in Drop guard; poll with deadline, never blind sleep.
- Every e2e test must be deterministic: fixed `TERM`, fixed geometry, temp config dirs,
  explicit waits (`wait_for`), cleanup of tmux server/session and temp dirs on drop.

## 6. Test tiers, tooling, CI

- **Fast tier** (default PR): `cargo test --lib --bin tux --test integration --test tui`
  plus `cargo fmt --check`; target < 15 s.
- **Snapshot gate**: `INSTA_UPDATE=no cargo test --test tui`; review diffs.
- **Full tier / nightly**: add `cargo test --test tui_e2e` (needs tmux), Linux; optional
  clippy `-D warnings` once clean.
- Test dependencies: existing `insta`; add only if needed `proptest` (invariants) and
  `portable-pty` + `vt100` (PTY smoke). No new runtime deps.
- Determinism checklist for CI: `TERM=xterm-256color`, `LANG=C.UTF-8`, fixed TZ,
  temp dirs under `std::env::temp_dir()`, no wall-clock in snapshots (use injected
  `now`/tick), `BTreeMap` ordering, redact temp paths in snapshot settings.

## 7. Implementation phases (order of work)

### Phase 0 — harness hygiene (S)
- Move/extend `Harness` helpers: `text(&str)` one cycle per char, `paste`, `mouse`,
  `tick_after(duration)`, deterministic snapshot settings/filters for temp paths.
- Add a single `check_invariants()` helper and call it in every scenario/fuzz cycle.
- Verify `cargo test` baseline + `INSTA_UPDATE=no`.

### Phase 1 — logic gap tests (M)
- Table-driven keymap default/remap/scope/conflict suite.
- Overlay/mode boundary suite (details, messages, global search, overview, theme picker,
  keymap editor, confirm bulk, editor validation, env editor, split/zoom/collapse).
- State/persistence suite (snapshot, reload, reorder, config/keymap/theme file errors).
- Backend recording seam + command assertion tests.

### Phase 2 — visual snapshot suite (M)
- Generate ~40–60 canonical snapshots (matrix in §3.2) at 80×24 and 120×30, plus narrow
  snapshots for the states where layout differs; reference cells for colour/style.
- Geometry property tests + hit-test/render round-trip for zoom/split/narrow/overlays.
- Theme/style matrix tests (Auto/Dark/Light/Mono/custom; severity; focus borders;
  unseen markers; selection/scrollbar).
- Tiny-size/unicode fuzz rendering tests.

### Phase 3 — invariants/fuzz hardening (S–M)
- Extend random-cycle generator to all new actions/overlays/mouse/resizes; run 1000+
  cycles in a deterministic test; keep invariants after each cycle; add proptest if
  useful.

### Phase 4 — e2e/PTY/CI (S–M)
- Add 3–5 live/PTY cases for terminal-level behaviour; wire fast/full tiers and
  `INSTA_UPDATE=no` snapshot gate; document dev commands in `AGENTS`/README or this doc.

## 8. Definition of done (exit criteria)

- Every action in `KEYMAP_ACTIONS` has at least one logic test (default + remap path).
- Every overlay/state in §3.2 has a committed snapshot or a documented reason not to
  (e.g., terminal-size-specific states covered by geometry tests only).
- All geometry helpers have property/round-trip tests across the §3.1 size matrix.
- `check_invariants` runs after every random cycle; fuzz suite covers keys/mouse/resize/
  ticks/poll messages/paste without panic for 1000 cycles.
- `INSTA_UPDATE=no cargo test --lib --bin tux --test integration --test tui --test tui_e2e`
  passes; `cargo fmt --check` clean; fast tier < 15 s.
- Each new feature/fix gets: live cycle list (Layer D), a logic test, and a snapshot or
  cell assertion before merge.

## 9. Risks / gotchas to avoid

- Snapshotting temp paths or durations leaks machine/time noise; use fixtures/redaction.
- Do not batch events in a scenario; one event -> one draw -> assertion (cycle number in
  every failure message).
- Tests that mutate env vars (`TERM`, `TERM_PROGRAM`, `INSTA_UPDATE`) must be isolated
  or serialized; prefer pure helper tests where possible.
- Real tmux e2e can leak sessions/windows on failure: always Drop-clean; never rely on
  fixed sleeps; use `wait_for` deadlines.
- `apply_theme`/`Color::` checks must stay named ANSI; a visual test with RGB would
  violate the project's colour policy.
- Don't accept `.snap.new` blindly; review layout diffs, especially box-drawing width
  and CJK/emoji alignment.

## 10. Status — implemented (Dec 25 2026)

- **Phase 0 (harness)** ✅ `Harness::{text, paste, tick_after, cell, check_invariants}`,
  temp-path redaction in `Harness::snap`, `check_app_invariants`,
  `check_screen_style_policy`, fixture apps unlink stale fixture snapshots, fuzz writes
  snapshots to a unique temp path.
- **Phase 1 (logic gaps)** ✅ Table-driven `every_keymap_action_has_default_and_remapped_effect`
  covers every `KEYMAP_ACTIONS` entry (default + remap + old default ignored) across
  global/editor/env scopes; scoped-conflict/token-form suite; keymap editor captures
  named/Delete, Ctrl, Alt and range tokens (fixed `select_index` range capture and removed
  the hardcoded Tab fallback in `handle_key`); overlay/mode boundary suite; editor/env
  editor boundaries; persistence/reload/reorder failure paths; `Backend::recording()`
  recording seam with typed synthetic responses (StartService/send_key/send_literal/
  KillSession and friends) plus `Backend::recorded()`; existing unit/integration suites
  cover state machine, notifications/OSC, poller and backend.
- **Phase 2 (visual)** ✅ 73 snapshots total (9 original + 64 new at canonical, narrow,
  short, overlay, theme/severity, error and grid states); new visual tests cover service
  states, focus/modes/search/filter/selection, primary/secondary overlays, editors,
  split stage, overview 1/2 columns, severity/theme/pinned status, extra edge states;
  geometry render-vs-layout roundtrip across sizes × zoom × split; `rail_hit_at` row
  mapping and overlay isolation; source colour-policy test + per-theme cell matrix;
  unicode/truncation and full size-matrix render sweeps.
- **Phase 3 (fuzz)** ✅ `deterministic_fuzz_1000_cycles_keeps_invariants` runs 1200
  cycles (all key actions, modifier combos, mouse kinds, resize 0..200 × 0..60, poll
  captures/panes, paste, ticks) and checks `check_app_invariants` after every cycle plus
  colour policy every 100 cycles in ~2 s. Proptest skipped intentionally: deterministic
  RNG already gives shrinking-free repeatability and no extra dependency.
- **Phase 4 (real terminal/CI)** ✅ `tests/pty.rs` (portable-pty + vt100) 2 PTY smoke
  tests: start/help/resize/quit with alternate-screen, cursor, mouse and bracketed-paste
  enable/disable byte assertions, plus tiny-terminal recovery; `tests/tui_e2e.rs` +2 live
  cases (`live_tui_split_zoom_and_resize_geometry`, `live_tui_interactive_bracketed_paste`);
  `main.rs` now enables/disables bracketed paste during setup/teardown/panic; 17 e2e
  tests total. Existing Python PTY helper retained.
- **Exit criteria** ✅ all keymap actions covered; every overlay/state in §3.2 has a
  snapshot or geometry/size coverage; geometry helpers property/round-trip tested;
  invariants after every random cycle; full suite green; `cargo fmt --check` clean; fast
  tier ≈12 s.

### Dev commands

```bash
# fast tier (~12 s) + format gate
INSTA_UPDATE=no cargo test --offline --lib --bin tux --test integration --test tui
cargo fmt --check

# snapshot gate (never auto-update in CI)
INSTA_UPDATE=no cargo test --offline --test tui

# full tier (needs tmux for e2e + supervisor; PTY smoke runs standalone too)
cargo test --offline

# PTY smoke only
cargo test --offline --test pty -- --test-threads=1

# deliberate snapshot refresh (review diffs / .snap.new before accepting)
INSTA_UPDATE=always cargo test --offline --test tui visual_
```

Determinism checklist for CI: `TERM=xterm-256color`, `LANG=C.UTF-8`, fixed TZ, temp
dirs under `std::env::temp_dir()`, injected `now` in the harness, `BTreeMap` ordering,
and `<TMP>` redaction in `Harness::snap`.
