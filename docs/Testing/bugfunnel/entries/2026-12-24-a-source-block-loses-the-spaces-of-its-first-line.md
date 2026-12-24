---
id: 2026-12-24-a-source-block-loses-the-spaces-of-its-first-line
date: 2026-12-24
gap: COVERAGE
model: none
status: FIXED
summary: >-
  With the Loro store, the first line of a source block loses the spaces at its
  start when a person indents the block in the org file and Holon writes the
  file again.
---

## Bug
A person indents a source block in its org file. After the next change in Holon
the first line stands at the left again, and the other lines keep their spaces.
In Python code that changes the meaning. The person gets no notice. Found by an
agent that drew indented blocks (#2368).

## Root cause
An update of the text alone names no kind of block. `partition_params`
(`crates/holon/src/core/sql_operation_provider.rs`) then took the block for a
text block and removed the spaces at the start of the first line. The write to
the file starts from that SQL copy.

## Missing piece
- Coverage: no test changed the start of a source block's first line after the
  block was made. A block that is new carries its kind, so it was stored right.

## Remedy
- `prepare_update` reads the kind of the block when the update names none. An
  update that changes the kind carries the text with it.
- `each_text_is_stored_by_its_kind` draws updates of the text, the kind and both.
  `an_indented_source_block_keeps_its_first_line` takes an indented block from
  the file through the store and back.
- A store that already lost the spaces gets them back from the Loro document at
  its next start. A word that was changed in the file while Holon was closed is
  merged. Where that edit gave the block another indentation, Holon's text stays
  and the file is kept as a conflict copy with a notice.
