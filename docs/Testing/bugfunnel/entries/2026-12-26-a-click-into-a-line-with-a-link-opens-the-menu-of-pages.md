---
id: 2026-12-26-a-click-into-a-line-with-a-link-opens-the-menu-of-pages
date: 2026-12-26
gap: ENVIRONMENT
secondary: COVERAGE
model: none
status: FIXED
summary: >-
  A click behind a short line with a link opened the menu of pages without a sign that you typed, and Enter then replaced a part of the line and its link by an entry of the menu.
---

## Bug
A line `ab cd two` has a link on `cd`. You click behind its text, move the caret
three letters to the left and press Enter. No new line comes. The menu of pages
was open, Enter took its first entry, and the store held `ab t-witwo`: a part of
the text and the link were lost. A probe of holon-space/holon-work#2282 found it
on main, with and without Loro. The same happens with a bold word and a `/` in
front of a later word, and in an open line when another device makes the word at
the caret a link.

## Root cause
A closed line shows `cd`, an open one shows `[[t-widget:aa][cd]]`. The editor
sets that text into the input, and the input reports each change of its text,
also one that no key made. The change handler in
`frontends/gpui/src/views/editor_view.rs` asked `check_triggers` for each
report. It looks at the text in front of the caret, and there an open `[[` was
found. The keys that move the caret do not close the menu.

## Missing piece
- ENVIRONMENT: the headless editor of the keystone opens a menu only for typed
  text, so it cannot show this fault.
- COVERAGE: the window property clicked only on the first letter of a line, and
  no `[[` stands in front of the caret there.

## Litmus answers
- Is there a transition sequence in the catalog that reaches this state? Yes: a
  click on a line with a link, caret keys, Enter. The code that fails does not
  run there.
- If a case had hit this state, would an invariant have gone red? Yes: the
  stored lines differ from the reference.

## Remedy
- The handler asks for a menu only when the text differs from the buffer, so
  only for the person's own edit. A text from a row is in the buffer before the
  input gets it. It may still move or close an open menu.
- A line that the editor writes itself opens no menu: an entry of a menu, a line
  without its command (`EditorViewModel::line_written`).
- An open menu closes when the caret leaves the word that was typed for it
  (`EditorView::close_left_menu`). Inside that word the menu stays, and an entry
  replaces the whole word, not only the letters in front of the caret, except
  after an edit inside the word, holon-space/holon-work#2286.
- `enter_cuts_the_line_when_nobody_types_for_a_menu_with_loro` and
  `_without_loro` click behind lines with marks and leave an open menu by the
  arrow keys, Home, End and a click. Enter then makes the two lines.
- `a_step_acts_at_the_letter_the_caret_stands_at_with_loro` and `_without_loro`
  draw a link and a `/` that come from outside.
