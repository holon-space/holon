---
id: 2026-12-07-twin-own-red-echo-eats-dash-names
date: 2026-12-07
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  scripts/twin-own-red.sh printed name lists with `echo "$var"`, which takes a
  list that is the single word `-e`, `-n` or `-E` as its own option and prints
  nothing; the check then missed a wrong name.
---

## Bug
`SEED=337922626 scripts/python311 scripts/test-twin-own-red.py` failed at draw 22:
`(b) unknown names [], want ['-e']`. It reddened the cargo-free check
`twin-own-red-names` at random.

## Root cause
`comm` inputs and the FAIL lines in scripts/twin-own-red.sh used `echo "$lowering"`,
`echo "$listed"`, `echo "$known"`, `echo "$missing"` and `echo "$unknown"`.
A name is data; a name that is `-e` was read as an option.

## Missing piece
- Litmus COVERAGE: the self-test generator drew names over `[a-z0-9_-]`, so the
  case was reachable, but no fixed example held a name that starts with `-`.
  The test found the defect only when a seed drew it.

## Remedy
Fixed: every printed or piped name variable uses `printf '%s\n'`. The self-test
holds the explicit tables of draw 22 and the `-e`, `-n`, `-E` cases as examples.
Other `echo "$var"` and `echo $(...)` hits under scripts/*.sh print paths,
`file:line` pairs, hashes, URLs or compiler lines, none of which starts with `-`.
