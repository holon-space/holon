---
id: 2026-12-24-a-reload-of-a-line-takes-the-focus-back
date: 2026-12-24
gap: ENVIRONMENT
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  When Holon loads the text of a line again, the caret jumps from the line that the person clicked back into the loaded line, and the next letters go into the wrong line.
---

## Bug
A person types into one line and clicks another line. Now and then the caret jumps back, and the next letters go into the first line. The same happens when another writer changes a line that nobody typed into.

A window test of the landing gate went red with it on 2026-12-24 (holon-space/holon-work#2390). On the base 2b209969 it was red in 2 of 31 runs of `windowclick_fixed_case_one`.

## Root cause
`converge_to` (`frontends/gpui/src/views/editor_view.rs`) puts the caret back after it has set the new text. It used `set_cursor_position` of gpui-component, which also takes the window focus. Every line that was loaded again took the focus, also a line that did not have it.

A reload before the clicked line's editor opens does no harm, because that editor takes the focus afterwards. So the click case is red only when the reload comes late.

## Missing piece
- Is there a sequence in the keystone that reaches this state? Yes: a click on another line, and a write from outside to a line.
- Would an invariant go red? No. The keystone runs without a window, so nothing in it has a window focus. The failing call does not exist in its wiring.
- The existing window test finds it only by chance, because it does not force the order of reload and click.
- Model: no `Models:` line names `converge_to`, and `Keystroke.tla` has one mounted editor. A spec does not pay off: after the repair a reload has no access to the focus, in any order.

## Remedy
- `converge_to` uses `set_cursor_offset`, which sets the caret and leaves the focus.
- `frontends/gpui/tests/reload_keeps_focus_windowed_pbt.rs` has two real editors in one window. It draws clicks, letters and changes from outside, and compares window focus, focused block, shown texts, stored texts and carets after each step. Its two fixed cases are red with the old call.
