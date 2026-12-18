---
id: 2026-12-20-mutation-verdict-counts-a-crash-in-a-repr-message-as-a-catch
date: 2026-12-20
gap: ORACLE
secondary: null
model: none
status: FIXED
summary: >-
  The fault and mutation verdicts of the wait-profile PBT counted a mutant or fault as CAUGHT when the only failure was a
  crash of the script, because the crash traceback reached the assertion message as a one-line repr that the crash match
  did not read.
---

## Bug
The verifier of card #2019 ("Find what the slow test groups wait on") found crash-only mutants and faults counted as
CAUGHT in fix rounds 8 and 9 (finding F1, repeated twice).

## Root cause
The refusal helper of `scripts/test_wait_profile.py` writes the script's stderr into its assertion message as
`err={err!r}`, and a tuple assertion embeds `(rc, err)` the same way. A crash traceback in that stderr becomes one line
with literal `\n`. The crash match of the evidence classifiers (verdict.py and mut9_one.py in the evidence directory) read only real
line starts, so the `ZeroDivisionError` / `TypeError` leaf lines inside the repr were never seen and the failure read as an
own-assertion red.

## Missing piece
No test of the classifier itself: no property drew a crash in each form the stderr can reach a message (raw, `err=` repr,
tuple repr, repr of a repr) and demanded "no catch".

## Remedy
- The new classifier verdict10.py decodes the repr'd stderr before the crash match; kill10_one.py uses it.
- test_verdict10.py is a PBT of the classifier over those forms; a planted classifier fault that drops the decoding
  (classifier10.py) is red on `test_a_crash_in_any_form_of_the_embedded_stderr_is_no_catch`.
- Crash-only mutants and faults are OPEN with a written reason, except a removed guard whose only symptom is that crash
  (ruling CRASHREFUSE2019).
