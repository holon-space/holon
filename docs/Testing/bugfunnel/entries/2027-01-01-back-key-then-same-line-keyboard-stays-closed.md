---
id: 2027-01-01-back-key-then-same-line-keyboard-stays-closed
date: 2027-01-01
gap: ORACLE
secondary: COVERAGE
model: UNMODELLED
status: FIXED
summary: >-
  On a phone, after the back key closes the soft keyboard, a tap into the line
  that still has the caret does not bring the keyboard back.
---

## Bug

Seen on a real phone (Android 13): after the back key, 0 of 4 taps into the
same line brought the keyboard back; a tap into another line did, 2 of 2. The
person sees the caret but cannot type.

## Root cause

The app asked for the keyboard only at a change of focus, not at the act of
the person:

- `frontends/gpui/src/render/builders/editable_text.rs` raises the keyboard at
  the false-to-true edge of window focus (`EditorView::focus_transition`).
- The back key closes the keyboard inside the system. The app is not told and
  the line keeps the window focus, so the next tap into it makes no edge and
  no request.
- A second request path had the opposite fault: `InputEvent::Focus` in
  `frontends/gpui/src/views/editor_view.rs` raised the keyboard, and gpui also
  sends that event when the window comes back to the front.

## Missing piece

- No test read the show requests per tap: the windowed keyboard test
  `soft_keyboard_survives_spurious_blur` checks only that a first tap asks and
  that a false blur does not hide.
- No windowed test drew the system closing the keyboard followed by a tap into
  the caret line, nor a return of the window with the caret in a line.

## Remedy

- `frontends/gpui/src/soft_keyboard.rs` `input_tapped`: a left press on a text
  input (capture phase) asks for the keyboard. The line editor and the search
  field use it. It claims no generation, so the later blur of the input still
  matches its focus gain.
- `InputEvent::Focus` no longer asks for the keyboard.
- Test: `soft_keyboard_tap_windowed::each_tap_into_a_line_and_nothing_else_asks_for_the_keyboard`
  draws taps, long presses, scrolls, outside edits, system keyboard reports,
  background and return, and hardware letters; each tap must ask, no other act
  may.
- Model: no spec models the keyboard requests. A spec does not pay off: after
  the fix each request follows one act of the person and depends on no order
  of events.
- Emulator (Android, x86_64): the back key, then a tap into the same line,
  opens the keyboard in 39 of 40 rounds with the fix and in 0 of 40 without it.
  In the other round the page moved down by the height of the status bar
  before the tap, so the script made no tap.
