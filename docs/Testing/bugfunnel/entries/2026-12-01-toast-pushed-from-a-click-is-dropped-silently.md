---
id: 2026-12-01-toast-pushed-from-a-click-is-dropped-silently
date: 2026-12-01
gap: ENVIRONMENT
secondary: none
model: none
status: FIXED
summary: >-
  Every toast pushed through DegradedToastSink from a click handler was
  dropped without a trace: the sink updated the window that gpui had leased
  for the click, the update failed and `let _ =` discarded the error.
---

## Bug

Found by the #1584 breadcrumb tap test (holon-work #1584). A tap on the
breadcrumb error, with the tap landing on the error line, opened no toast
(red: `c1603.red4.20261201T085057Z`, "toast lines: []"). The same loss hit
every push from a click handler: "Copy block ID" (views/editor_view.rs:219),
the Settings preference toasts (render/builders/pref_field.rs:53, callers
:328, :459) and the new Copy controls. Pushes from `cx.spawn` / `cx.defer`
worked.

## Missing piece

ENVIRONMENT: the sink closure (frontends/gpui/src/lib.rs) did
`let _ = window_handle.update(..)`. gpui leases a window out of the app
while it dispatches that window's event, so an update of the same window
returns "window not found" (gpui app.rs `update_window_id`). The windowed
tests that check a toast from an event (input_box_windowed.rs:573, :928)
install their own stub sink, so no test ran the production sink from a
click.

## Remedy

FIXED. The sink updates the share_ui entity directly and does not touch the
window; the entity's notify repaints the window. Main accepted the lib.rs
edit as forced (the cause of a silent toast loss).

Locked by `a_tap_on_the_breadcrumb_error_opens_a_toast_with_the_full_text`
(frontends/gpui/tests/breadcrumb_resolves_from_view_root_windowed.rs), which
runs the production sink from a real click. The 11 other
`let _ = .*\.update\(` sites in frontends/gpui/src run in spawn tasks or the
launch path (no lease) and still swallow a closed-window error; main files
the class card.
