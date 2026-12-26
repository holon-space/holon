---
id: 2026-12-26-a-link-from-the-menu-leaves-a-bracket-behind-an-umlaut
date: 2026-12-26
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  A link that you took from the menu of pages left one bracket too many in the line for each letter of two bytes in front of it.
---

## Bug
You type `ü [[qq` and take an entry of the menu of pages. The line then holds
`ü [[[qq]]`. Found by reading, in the list of all places that read a caret place
for holon-space/holon-work#2503, and then shown in the window test.

## Root cause
`apply_popup_action` in `frontends/gpui/src/views/editor_view.rs`, the branch
that inserts a link: the start of the line was the caret in bytes less its
column in letters. A letter of two bytes in front of the caret moved that start
one byte to the right, and the text to replace began one byte too late. The
other branches of the same function look for the last line break in the text.

## Missing piece
No test took an entry of the menu of pages in a window. The test
`frontends/gpui/tests/layout_editor.rs` looks at the action that the menu
returns, not at the text that the editor then holds.

## Litmus answers
- Is there a transition sequence in the catalog that reaches this state? No: no
  transition opens the menu of pages.
- If a case had hit this state, would an invariant have gone red? Yes: the
  stored text differs from the reference.

## Remedy
- The branch takes the start of the line from `line_bounds`, as the others do.
- `a_step_acts_at_the_letter_the_caret_stands_at_with_loro` and `_without_loro`
  type an umlaut, open the menu of pages and take its last entry.
