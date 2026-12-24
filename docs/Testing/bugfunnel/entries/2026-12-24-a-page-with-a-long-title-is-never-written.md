---
id: 2026-12-24-a-page-with-a-long-title-is-never-written
date: 2026-12-24
gap: COVERAGE
secondary: ENVIRONMENT
model: none
status: FIXED
summary: >-
  A page whose file name is accepted by the file system but is longer than
  about 217 bytes was never written to its file: the name of the temporary
  file beside it was past the limit, so the text stayed only in the store.
---

## Bug
Found by a code audit, task #1184. Each write of such a page failed with
"File name too long", and each later edit failed again.

## Root cause
`atomic_temp_path` and `swap_temp_path`
(`crates/holon-filesystem/src/fs_port.rs`) put the whole name of the page into
the name of the temporary file and add up to 38 bytes. Nothing asked whether
the sum fits. A name from 241 bytes on failed in the exchange always, one from
about 218 bytes on failed in the replacement when the drawn number was long.

## Missing piece
Litmus COVERAGE: no test drew a title near the limit of a file name. Litmus
ENVIRONMENT: `InMemoryFileSystem` took names of any length, so a drawn long
title would have been green there.

Model: no order of the same events makes the write succeed, so no spec is
concerned. `ShareFileBase.tla` models the exchange and names no file.

## Remedy
A temporary name that would be too long holds a hash of the page's file name
instead of the name. The file watcher asks whether a temporary name belongs to
a given page and does not read the page out of it. `InMemoryFileSystem` refuses
the names that a real folder of the host refuses.

`crates/holon-filesystem/tests/a_long_title_is_written.rs` draws names up to
the limit, with letters of one to four bytes. A kill inside an open exchange of
a long page is in `crates/holon-app/tests/real_new_start_reads_the_open_write.rs`.

On a Mac all spellings of one title share the temporary name: the length of the
folded title decides whether the name is a hash.
