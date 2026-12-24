---
id: 2026-12-23-empty-sub-or-superscript-braces-vanish-on-read
date: 2026-12-23
gap: COVERAGE
secondary: null
model: none
spec: null
status: FIXED
summary: >-
  The bytes `_{}` and `^{}` that a person writes in an org line are gone after
  Holon reads the file and writes it back, without a notice.
---

## Bug
A line `a_{} b` reads as `a b` with a mark over no character. The store holds
no such mark, so the next write of the line has neither the mark nor the
braces. Found by a review of the store port of the file sync, not by a test.

## Root cause
- `inline_mark_kind` in `crates/holon-org-format/src/inline_marks.rs` named each
  subscript and superscript node a mark, also one with nothing between its
  braces. The delimiters were cut off and the text between them was empty.
- The unit test `sub_empty_braces_strip_to_empty_inner` asserted this.

## Missing piece
- Litmus COVERAGE (can a test generate it?): no. The generator of the byte
  round trip in `render_marks_fixed_point_pbt.rs` drew emphasis only, and the
  other generators leave out the sub and super forms.
- Litmus ORACLE (would an invariant find it?): yes. The round trip compares the
  bytes.

## Remedy
- `_{}` and `^{}` are text and no mark, for the reader and for the quoting on
  write.
- `nested_emphasis_text_round_trips_byte_identically` draws both, and has them
  as fixed cases. The unit test that asserted the fault is gone.
