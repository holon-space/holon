---
id: 2026-12-31-the-last-unread-mails-stay-when-the-inbox-is-empty
date: 2026-12-31
gap: ORACLE
secondary: COVERAGE
model: none
status: FIXED
summary: >-
  When the last unread mail was read in Gmail, Holon kept showing it: Gmail
  answers "nothing" without the list, and the read took that as an error.
---

## Bug

After the last unread mail of the inbox was read, the Gmail rows in Holon did
not go, and each read of the connection failed.

## Root cause

- Gmail answers `{"resultSizeEstimate":0}` for no match, with no `threads` or
  `messages` key.
- `fetch_paginated` in `crates/holon-mcp-client/src/rest_transport.rs` takes a
  page without the list as an error. That is right for an answer it does not
  understand, but it also refused the one way Gmail says "nothing".

## Missing piece

Would the keystone have made the case? No: it has no Gmail connection. The
mock tests served only pages with a list, so no test drew "nothing" in the
shape the service sends it.

## Remedy

- A paged call can declare `empty_when: { field, equals }`. A page without the
  list is empty only with this proof and no next-page token. Every other page
  without the list, and a list that is not an array, is still an error, so an
  error object with status 200 never deletes rows.
- `gmail.yaml` declares `resultSizeEstimate` = 0 for both calls.
- The property test `an_empty_answer_empties_the_rows_only_when_the_service_says_nothing`
  in `crates/holon-mcp-client/tests/rest_transport_mock.rs` draws mail sets,
  page sizes and broken answers against the shipped `gmail.yaml`.
- Not known: whether Gmail gives the proof on a later page when the number of
  mails is a multiple of the page size. If not, that read is a loud error and
  the rows stay old. One real read with an empty inbox is still open.
