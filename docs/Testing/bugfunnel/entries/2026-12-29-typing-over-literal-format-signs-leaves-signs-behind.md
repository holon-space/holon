---
id: 2026-12-29-typing-over-literal-format-signs-leaves-signs-behind
date: 2026-12-29
gap: COVERAGE
secondary: null
model: none
status: FIXED
summary: >-
  Typing over or behind a text whose format signs are stored as plain letters
  (a page name, two joined lines, a split line) leaves some of the old signs
  behind the new text.
---

## Bug
- Found by chance on main: `the_same_keystrokes_give_the_same_text_with_and_without_a_tracing_subscriber` typed into the first line that it found. When that was the page `__default__`, the test went red.
- A person meets it with keys alone: join `__in` and `it__` with Backspace, then type over the line. The store then holds `a typed twice__`.
- The same after Enter behind the first letter of `a__init__`, and for a page named `__init__`.
- Typing on behind such a text gives `__init__a typed twice__`.

## Root cause
- A join, a split and a page name from a file name store the letters without a parse, so `__init__` has no marks.
- The dispatcher (`crates/holon/src/api/operation_dispatcher.rs`, the `content_edit` arm) parsed the text that the editor showed before the key: `__init__` became `_init_` with an underline mark.
- `splice_block_text` deletes only letters of the text before. The two `_` that the parse took out looked like letters of another device and stayed.

## Missing piece
- Coverage: the keystone types over lines, but `typing_text_strategy` and `content_strategy` (`crates/holon-integration-tests/src/pbt/generators.rs`) draw no pair of format signs such as `__x__`.
- Oracle: with such a text the comparison of the stored text with the expected text goes red. No check was missing.
- Model: the fault does not depend on the order of events.

## Remedy
- The stored text and marks are the text before when three things hold:
  - the editor showed the stored text written with its stored marks;
  - a parse of that text takes out signs that the store holds as plain letters, and reads each stored mark back at its place;
  - the block is no code block, because the typed code is parsed too.
- Otherwise the text before is the parse of what the editor showed.
- The name line of a page is plain text, so its signs stay as typed; the lines below it, and a name that holds a mark already, are parsed.
- Property test with fixed cases for lines, page names, joined and split lines, with undo and redo: `crates/holon-integration-tests/src/pbt/frontend_slice/typed_over_line.rs`. Red without the repair for page names, joined and split lines.
- The same test types on behind code blocks, page names with signs, pages made of lines, and marks that an operation set inside a word, also in a joined line. These keep their letters and marks.
- The key trace test types into a line of its own document.
- Open: the keystone generators still draw no such pair.
- Open: when another device changes such a line between the last drawing and the key, the parse is used and signs can stay.
- Open: a line with signs stored as plain letters and also a mark that org cannot write uses the parse, so signs can stay.
