---
id: 2026-12-01-go-home-shows-an-empty-main-panel
date: 2026-12-01
gap: ORACLE
secondary: null
model: none
status: FIXED
summary: >-
  "Go Home" empties the main panel and shows no text, while a cold start
  shows today's journal.
---

## Bug

Found by lead-android in the #1603 device step on the Android dev app
(holon-work #1603; card holon-work #1649). A tap on the action bar's
"Go Home" button leaves a blank main panel with no text. The phone MCP
`describe_navigation` shows `live_block block:default-main-panel` with one
`empty` child.

## Root cause

`go_home` is `focus(region, None)`: it closes the open rows of the region,
so the main panel has no focus root to render
(`crates/holon-integration-tests/src/pbt/ref_caps/nav.rs:190-224`).
docs/Architecture/Model.md:475-476 calls this a "blank view" but does not
say what the user sees.

## Missing piece

ORACLE. Litmus (ORACLE): the reference model encodes the blank result as
correct, so no invariant goes red. Litmus (COVERAGE): the keystone
generates `go_home` (ref_caps/nav.rs:190), so the interaction is reachable.

## Remedy

FIXED (holon-work #1649, rulings HOME1649c and READY1649). A `:home:`
property on a root-layout child names the Home page; the default layout sets
it to Journals. First launch, Go Home and a new tab focus that page through
a real history row. A missing or dangling setting raises the
`home-not-set` condition and focuses nothing; there is no fallback page.

Locked by the keystone invariant `inv-main-panel-shows-home` with the
static examples `go-home-from-a-page-shows-the-home-page`,
`go-home-after-changing-the-home-setting-shows-the-new-page`,
`go-home-with-a-dangling-home-setting-raises-home-not-set` and
`go-home-without-a-home-setting-raises-home-not-set`
(`crates/holon-integration-tests/src/pbt/composed/static_examples.rs`), and
by the windowed check `go_home_paints_the_home_page`
(`frontends/gpui/tests/gpui_composed_windowed_loop.rs`). Red:
`docs/Testing/red-logs/2026-12-03-go-home-empty-main-panel-RED.txt`.
