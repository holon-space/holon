---
id: 2026-12-21-org-file-sync-polls-every-file-while-idle
date: 2026-12-21
gap: COVERAGE
secondary: null
model: none
status: OPEN
summary: >-
  While nothing changes, org file sync stats every tracked file every 5 s and walks the whole vault every 2 s, so its
  idle cost grows with the vault size; no test counted file-system calls.
---

## Bug
A perf investigation found idle CPU and IO that grow with the vault. Card #2074.

## Root cause
`crates/holon-orgmode/src/di.rs:2175` (per-file poll, 5 s) and `:2177` (discovery walk, 2 s). The intervals were tuned
on a vault of 38 files. A file whose first ingest failed also gets 2 stat calls per walk, for ever.

## Missing piece
No test counted file-system calls while idle. Small test vaults hide a cost that grows with the file count.

## Remedy
- Experiment #2072, case 3: a counting file-system wrapper with a paused clock is red on this fault in under 1 s.
- The fix shape waits on the file-sync decisions in #2071.
