---
id: 2027-01-01-words-written-into-a-replaced-file-after-ten-minutes-are-lost
date: 2027-01-01
gap: COVERAGE
secondary: ORACLE
model: CONFORMANCE
spec: docs/Testing/ModelChecking/FileSlot.tla
status: FIXED
summary: >-
  A program that keeps a page file open, and writes into it more than ten
  minutes after Holon replaced that file, lost its words without a notice.
---

## Bug
- A program opens a page file and keeps it open. Holon writes the page, which puts a new file at the path and the old one aside
- The program writes into its open file more than ten minutes later: the words are in no file and not in Holon, and nobody is told
- Nobody has to type in Holon: it replaces a file already to add its line ids
- Found by a trial with real programs on a real disk, outside the test suite

## Root cause
- Holon removed an old file ten minutes after its last change. It did not ask if a program still had the file open

## Missing piece
- Could a test generate it: no, each late write of a test came while the old file was still there
- Would an oracle go red: no, the words of a write into a removed file were not counted
- Model: `FileSlot.tla` has the rule W8, "a slot goes only when no program has it open any more", and took it as given. The code only waited ten minutes, and no conformance test compared the two

## Remedy
- The removal asks first which programs can still write into the file, then reads its text for the last time, then removes it. A file that is held stays without a limit, and the person is told once after a day
- `FileSlotGone.tla` models the question, the last read and the removal one by one; each of its rules is red when it is off
- `files_a_program_that_has_the_old_file_open_loses_no_text` and the drawn parts beside it write, close, stop, sleep and move in any order on a simulated disk; `an_old_file_stays_while_a_program_can_write_into_it` does it with other processes on a real one
