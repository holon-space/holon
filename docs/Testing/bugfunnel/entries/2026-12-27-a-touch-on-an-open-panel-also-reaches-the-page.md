---
id: 2026-12-27-a-touch-on-an-open-panel-also-reaches-the-page
date: 2026-12-27
gap: COVERAGE
secondary: ORACLE
model: none
status: FIXED
summary: >-
  A touch, click or swipe on Settings, search, a share window, a menu or the
  sidebar of a phone also reaches the page behind it: it moves the cursor,
  scrolls or opens a row menu.
---

## Bug
On an Android emulator with Settings open, a tap on a label of the panel put
the cursor into the line of the page behind it, and a long press opened that
line's menu over the panel. Found by an agent that tried the pairing by the
screen.

## Root cause
gpui gives a mouse event to every element under the pointer, unless one of them
claims its area (`occlude`). Each layer over the page
(`frontends/gpui/src/lib.rs` `modal_overlay`, `share_ui.rs` `overlay_backdrop`,
`search_ui.rs`, `tab_strip.rs` `list_backdrop`) painted its background and
claimed nothing. The sidebar of a phone (`render/builders/columns.rs`) claimed
nothing either; the dimmed area beside it stopped only a left press.

The cursor stayed in its line while a share window or a menu was open. The gear
moved the focus into Settings, and closing Settings did not give it back.

## Missing piece
- Is there a sequence in the catalogue that reaches it? No: the windowed tests
  open a layer and press its own controls; none touches a layer where a row of
  the page lies behind it. The headless keystone has no places on a screen.
- Would an invariant have gone red? Only one that compares the page before and
  after an act on a layer. There was none.

## Remedy
- One function (`over_page`) puts every layer over the page and claims its area,
  and one (`keep_cursor_behind`) takes the cursor out of its line and gives it
  back.
- The sidebar over the page and the dimmed area beside it claim their area in
  `columns.rs`.
- `frontends/gpui/tests/layers_keep_the_page_windowed.rs`: drawn page, layer,
  gesture and point; the page, its scroll place and the cursor stay the same.
