---
id: 2026-12-31-signs-in-code-are-read-as-marks-and-keywords
date: 2026-12-31
gap: COVERAGE
secondary: ORACLE
model: none
status: PARTIAL
summary: >-
  Code written into a code block loses its brackets and format signs, or its
  first word when that is a task keyword; a picture path loses them too.
---

## Bug
- Found by reading the code during the work on typed text, then shown by a test on main.
- SQL store: `[[ -f file ]]` is stored without its brackets, with a link mark.
- Loro store: the write is refused, but the changed letters stay and undo has no step for them. Letters typed one by one land at wrong places without an error.
- Both stores: `TODO x` becomes `x` with a task state.
- An agent reaches it with `set_field` and `create`. The default layout shows code without an editor, so a person who types does not reach it there.
- A picture path such as `pics/ _x_ .png` or `TODO x.png` has the same fault.

## Root cause
- The dispatcher (`crates/holon/src/api/operation_dispatcher.rs`, the edit and the create arm) read marks out of each text without a look at the kind of the block.
- The engine (`crates/holon/src/api/operation_engine.rs`, `keyword_convergence` and `plan_source_write`) read a task keyword the same way.

## Missing piece
- Coverage: no test wrote code with format signs or a keyword through the operations; the keystone types into text blocks only.
- Oracle: the test that typed on behind code expected the text as the parser reads it.
- Model: the fault does not depend on the order of events.

## Remedy
- One decision, `text_has_markup`: the kind that the write names, else the kind of the stored block. Only text has marks and keywords.
- Exception: a picture path that no page file can hold (a square bracket, a line break, no picture ending) is still read like a line. Kept whole, it would keep its page from being written (#2782).
- Code that has a stored task state keeps the keyword that its editor shows before the text.
- Property test with fixed cases: `crates/holon-integration-tests/src/pbt/frontend_slice/code_as_typed.rs`, both stores, person and agent, with undo and redo, the page file and the next session.
- Open: a typed text with marks for a code block writes its letters into the Loro store before the marks are refused. The repair and its test are card #2813.
