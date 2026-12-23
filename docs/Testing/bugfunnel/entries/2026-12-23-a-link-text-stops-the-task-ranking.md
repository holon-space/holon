---
id: 2026-12-23-a-link-text-stops-the-task-ranking
date: 2026-12-23
gap: COVERAGE
secondary: ORACLE
model: none
status: FIXED
summary: >-
  A wiki link whose text equals a generated token id panics the task ranking,
  a task that names one link or one done dependency twice disappears from the
  ranking, and a net with a constant created id panics on its second firing.
---

## Bug

Found by a code review of `crates/holon-petri` and `crates/holon-engine`
(holon-work #1321), not by a test.

1. An open task `a` with `[[completed_block_a]]` panics `rank_tasks` ("token
   already exists").
2. An open task with `[[X]] [[X]]` is missing from the ranking, without a
   message. A `depends_on` that names one done task twice does the same.
3. A create arc with a constant id panics `Engine::rank` and `Engine::fire`
   when the marking already holds that id.

## Root cause

1. The token id of a link was its raw text, and its bind was the text with `/`
   and space replaced. Both shared one name space with the generated names.
2. The net got one input arc for each mention. Two arcs of a transition never
   bind one token, so the second arc found none.
3. `Marking::create_token` asserted that the id is new, and `fire` did not
   check it.

## Missing piece

- "Can the generator reach it?" No: the link generator of `petri_e2e_pbt` drew
  no generated name, no double and no pair with one bind. The engine generator
  drew no constant created id.
- "Would an invariant have gone red?" Not for the missing task: no property
  compared the ranked tasks with the tasks that are ready.

## Remedy

- Link tokens are `link:<target>`, link binds are `link_<index>`, and each
  different link or dependency of a task gets one arc.
- `create_token` returns an error, and `fire` refuses a double id before it
  changes the marking.
- `petri_e2e_pbt` draws the generated names, doubles and colliding pairs, and
  demands that exactly the ready tasks are ranked.
- `pbt::fire_refuses_exactly_a_double_created_id` draws constant created ids.
