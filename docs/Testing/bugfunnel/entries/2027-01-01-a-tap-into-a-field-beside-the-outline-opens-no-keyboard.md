---
id: 2027-01-01-a-tap-into-a-field-beside-the-outline-opens-no-keyboard
date: 2027-01-01
gap: COVERAGE
secondary: ORACLE
model: none
status: FIXED
summary: >-
  On a phone, a tap into a text field that is not a line of the outline or the
  search (the chat box, the answer to a question, the text of an operation,
  the invite in Settings) opens no soft keyboard, so a person cannot type
  there.
---

## Bug

Found by a code audit in the lane that made each tap into a line ask for the
keyboard: its search for every field that takes text (`rg -n "Input::new\("
frontends/gpui/src`) gave six fields, and only two of them asked for the
keyboard. On a phone a person sees the caret in the other four fields but has
no keyboard.

## Root cause

The keyboard was asked for in each field by its own code, and only two fields
had that code:

- The line editor (`frontends/gpui/src/views/editor_view.rs:1990`) and the
  search field (`frontends/gpui/src/search_ui.rs:619`, `:182`) called
  `soft_keyboard::input_tapped` and `editor_focus_gained`.
- The chat box (`render/builders/input_box.rs:407`), the answer form
  (`render/builders/answer_form.rs:162`), the text of an operation
  (`render/builders/op_button.rs:520`) and the invite field
  (`pairing_ui.rs:465`) drew a bare `Input::new` with no request.
- Nothing forced a new field to join: any code could call `InputState::new`
  and `Input::new`.

Evidence: the new window tests on the base code give "act 0 Field(Compose): a
tap into the field must ask for the keyboard and hide nothing: 0 shows, 0
hides" and "a tap into the text of an ask asked for no keyboard".

## Missing piece

- Coverage (litmus: can the test reach the state?): no. The windowed keyboard
  test `soft_keyboard_tap_windowed` tapped only lines, the search and the page
  title. Its rig had no chat box, no operation with a text parameter, and it
  never opened Settings.
- Oracle (litmus: would an invariant go red if a case reached it?): no. The
  test said "no act other than a tap into a line or the search asks". A tap
  into the chat box would have counted as such an act, so the missing request
  was the expected result.
- The keystone `general_e2e_composed_pbt` is headless and reads no keyboard
  requests, so it cannot see this.

## Remedy

- One shared part, `frontends/gpui/src/text_field.rs` `TextField`, makes and
  draws every field that takes text. A tap into it and a focus that arrives in
  it ask for the keyboard; a blur or a draw without the focus checks after a
  short grace and hides when no field has the focus.
- clippy.toml forbids `InputState::new` and `Input::new` outside that part.
- Test: `soft_keyboard_tap_windowed::each_tap_into_a_line_and_nothing_else_asks_for_the_keyboard`
  has an act for each field kind (`TextFieldKind::ALL`): open its home, tap
  into it, open the keyboard, check that the field ends above it, leave it.
  The fixed cases of the fields and of the layers stand in two tests of their
  own beside it. The rig gains a chat box and an operation with a text parameter. The answer
  form has no render expression in the app, so its tap is tested in
  `answer_form_windowed::a_tap_into_the_text_of_an_ask_asks_for_the_keyboard`.
- Model: `none`. The defect is a request that no code made; no order of the
  same events could make it go away.
- On the Android emulator each field was tapped once per round, a letter typed
  through the opened keyboard and read in the field: `field-line`,
  `field-search`, `field-compose`, `field-operation`, `field-invite` and
  `line-to-compose` in `scripts/android/window_lifecycle.py`. The answer form
  has no place in the app where it could be tapped.
- Not part of this: a field low in Settings is not scrolled above the keyboard
  by itself (holon-space/holon-work#2855).
