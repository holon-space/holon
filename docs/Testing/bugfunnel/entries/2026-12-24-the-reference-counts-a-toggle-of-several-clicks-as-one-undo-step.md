---
id: 2026-12-24-the-reference-counts-a-toggle-of-several-clicks-as-one-undo-step
date: 2026-12-24
gap: FALSE-ALARM
secondary: null
model: none
status: FIXED
summary: >-
  The keystone expects CLOSED after an undo of a toggle that clicked three
  times; the product takes back one click and shows DOING, which is right.
---

## Bug
- Keystone seed 7323492051464269209 with 40 cases: reference CLOSED, database, page and state button DOING
- No product defect: one undo takes back the last click

## Root cause
- `ToggleState` clicks several times to reach its target keyword, and each click is an operation with its own undo step
- `apply_toggle_state` (`ref_caps/toggle.rs`) stored one snapshot for all clicks

## Missing piece
- No fixed case had an undo after a toggle of more than one click

## Remedy
- The reference stores one snapshot for each click
- Keystone entry `undo-after-a-toggle-of-several-clicks-takes-back-one-click`
