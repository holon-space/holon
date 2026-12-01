---
id: 2026-11-30-banner-and-error-text-run-past-the-phone-screen-edge
date: 2026-11-30
gap: PERCEPTION
secondary: COVERAGE
model: none
status: FIXED
summary: >-
  On a phone the banner text (device key, deferred re-import, oracle), the
  Settings secret-store note and the breadcrumb error ran past the right
  screen edge, so the user could not read the disclosure or copy it.
---

## Bug

Martin's Android report (holon-work #1584): the device-key banner, the
Settings note about an unreadable secret store and the breadcrumb error are
cut at the right edge of the phone screen. A disclosure the user cannot read
did not arrive. On the host at 360 px the banner headline and the note are
laid out past the window (red: `c1603.red2.20261201T083520Z`).

## Missing piece

PERCEPTION: every banner, the note and the breadcrumb error rendered their
text as a plain child of a `justify_between` row, with no `min_w_0` on the
text column. The windowed tests asserted the text string
(`displayed_text`), not where it was painted, so a cut text passed.

COVERAGE: no test drew a long disclosure text at phone width, and no test
read back a "Copy" of a disclosure.

## Remedy

FIXED.
- Banner text columns are `flex_1` + `min_w_0`; the button groups are
  `flex_none` (share_ui.rs, oracles_ui.rs). The Settings note wraps beside a
  "Copy" control (pref_field.rs).
- The deferred-reimport and device-key banners sit in one column capped at
  40 % of the window height that scrolls, so a tall banner does not push
  another banner's text or "Copy" out of a phone window.
- Each banner, each multi-line toast and the Settings note get "Copy"
  (`share_ui::copy_button`). On Android it is a stub until holon-work #11.
- A tap on the one-line breadcrumb error opens a toast with the full text.
- The toast that tap opens needed a separate fix: entry
  2026-12-01-toast-pushed-from-a-click-is-dropped-silently.

Locked by `every_banner_line_is_inside_a_phone_window`
(pairing_toast_fits_the_window_windowed.rs, over `disclosure_text()`),
`settings_paint_and_disclose_a_secret_store_that_cannot_be_read` and
`a_tap_on_the_breadcrumb_error_opens_a_toast_with_the_full_text`, which read
the laid-out box (`clip.layout`) and the host clipboard. The shared check is
`pbt_harness::text_fit::assert_text_inside_window`.
