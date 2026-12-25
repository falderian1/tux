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
