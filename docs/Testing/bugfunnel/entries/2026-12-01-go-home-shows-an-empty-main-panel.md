---
id: 2026-12-01-go-home-shows-an-empty-main-panel
date: 2026-12-01
gap: ORACLE
secondary: null
model: none
status: OPEN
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

OPEN (holon-work #1649): waits on Martin's ruling HOME1649 on what Home
shows; main recommends the view a cold start shows.
