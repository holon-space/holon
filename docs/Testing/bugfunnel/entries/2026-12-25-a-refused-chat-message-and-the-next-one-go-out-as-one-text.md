---
id: 2026-12-25-a-refused-chat-message-and-the-next-one-go-out-as-one-text
date: 2026-12-25
gap: COVERAGE
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  When a chat message is refused or not confirmed, the text that was typed in
  the meantime stands behind it in one text, and the next Enter sends both as
  one message.
---

## Bug
Found by reading the code, not by a person. Card: #2274.

Send `A`, type `B` while the send runs. The provider refuses `A`, or does not
confirm it. The box holds `AB`, and the next Enter sends `AB`. If `A` had
arrived after all, it arrives a second time.

The same box had three more faults:

- A refused text that the person edits goes out with the id of the refused text.
- The answer went to the view that sent. A view that was built again in the
  meantime did not show it.
- An unfinished accent or input-method text was not in the node, so it was gone
  when the view was built again.

The loss of the text after a proven send has its own entry:
`2026-08-03-text-typed-while-send-flight-silently`.

## Root cause
The sent text stayed in the box until the answer. So one place held two things,
the message on its way and the next message, and each answer had to guess which
letters belong to which.

## Missing piece
- Litmus COVERAGE: no window test typed between Enter and the answer. The rig
  freed all answers together, so no test could place a step between them.
- Model: no spec anchors the compose box. The hand-over is inside one node with
  one message on its way, and the window test draws its orders on the real view.
  A spec would repeat the same small state and not see the view.

## Remedy
FIXED. The node has an `Outbox` with two places: one message on its way, and any
number of refused or unconfirmed messages. Only the person takes one out of the
second place, with "Put back" or "Dismiss". The view reads the `Outbox`, so an
answer reaches the view that is there now. A refused text comes back into the box
only when the box is empty.

Test: `typed_text_outlives_every_answer` in
`frontends/gpui/tests/input_box_windowed.rs`. It draws letters, compositions,
deletes, Enter, answers, a view that is built again, "Put back" and "Dismiss",
and compares the box, the strips and the sent messages with a model.

## Known limits
- The texts live in memory. A restart of Holon loses them.
