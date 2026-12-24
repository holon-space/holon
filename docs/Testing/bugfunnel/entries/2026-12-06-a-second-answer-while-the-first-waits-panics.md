---
id: 2026-12-06-a-second-answer-while-the-first-waits-panics
date: 2026-12-06
gap: COVERAGE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  A second answer to a question whose first answer still ran panicked in
  `Asks::answer` instead of returning a typed error.
---

## Bug
Found by a random draw of `no_sequence_of_caller_calls_panics` in a landing
gate (#1735). The smallest case:
- `T0` takes the token of `P0` and runs an effect.
- The binding of `Answer.W0` counts the free tokens of `P0`.
- The caller answers `W0` for `s`, then answers it again.

No production caller reaches it today: no frontend has an answer port over an
executor yet.

## Root cause
- `Executor::record` holds the first answer until the take of `T0` ends. The
  held firing keeps its `Answer.W0.Running` token.
- The second answer is `NotEnabled` with `WhyNot::InFlight`.
- `Asks::answer` (`crates/holon-net/src/uft/answer.rs`) listed that refusal in
  an `unreachable!` arm, on the claim that a pure transition never runs across
  two calls. The reference model made the same claim.

## Missing piece
- No fixed case and no small net in which an answer waits for a take. Only a
  rare draw of the wide net generator reached it, so main was red at random.

## Remedy
- `UftError::AnswerInFlight` names the question; the refused call
  leaves every token as it was.
- Fixed case `a_second_answer_while_the_first_waits_on_a_take` in
  `crates/holon-net/tests/caller_inputs.rs`; every drawn answer there also
  checks the refusal and the unchanged state.
- `an_answer_while_an_earlier_one_runs_is_refused_by_name` in
  `crates/holon-net/tests/exec_answer.rs` compares the executor with the model
  on a net whose answers wait often.

## Litmus
- COVERAGE, "Is there a sequence that reaches this state?": yes, but drawn too
  seldom to be found before landing.
- ORACLE, "Would an invariant have gone red?": yes, the panic itself.
- Model: no `Models:` line names `Asks::answer`. The specs of the reader
  isolation have one answer firing and no second caller. A spec does not pay
  off, because the refusal is one state mapped to one error.
