---
title: Org-Mode Bidirectional Sync
type: concept
tags: [orgmode, sync, bidirectional]
created: 2026-04-13
updated: 2026-12-26
related_files:
  - crates/holon-file-sync/src/lib.rs
  - crates/holon-file-sync-ports/src/lib.rs
  - crates/holon-app/src/file_sync/mod.rs
  - crates/holon-org-format/src/parser.rs
  - crates/holon-org-format/src/org_renderer.rs
  - docs/Architecture/Sync.md
  - docs/Reference/ORG_SYNTAX.md
---

# Org-Mode Bidirectional Sync

Holon maintains live bidirectional sync with org-mode files:
- Edits to `.org` files on disk appear in Holon
- Edits in Holon are written back to `.org` files

File sync compares the file and the store with the text of the last sync, so it knows an outside edit from its own write without a time window. [Sync.md, File sync](../../docs/Architecture/Sync.md#file-sync) has the full description.

`OrgRenderer` is the only code that makes the org text of a page.

## Org File Format Conventions

From `docs/Reference/ORG_SYNTAX.md`:

**Bare ID convention**: Org files store IDs WITHOUT scheme prefixes.
- `#+PROPERTIES:ID: abc123` — not `block:abc123`
- Parser adds `block:` scheme via `EntityUri::block(id)` at the boundary
- Renderer strips scheme: writes `block.id.id()` (path part) not `block.id.as_str()`

**Source block render order**: Source blocks render BEFORE text children in the org file. Org format associates source blocks with the nearest preceding heading, so they must appear before any text children.

**Custom properties**: Hyphenated custom properties like `collapse-to`, `column-order`, `ideal-width` survive the full round-trip.

### Supported Org Features

| Feature | Org Syntax |
|---------|-----------|
| Task states | `* TODO`, `* DONE`, `* IN-PROGRESS` |
| Priority | `* [#A] Headline` |
| Tags | `* Headline :tag1:tag2:` |
| Scheduled | `SCHEDULED: <2026-04-13>` |
| Deadline | `DEADLINE: <2026-04-13>` |
| Properties | `:PROPERTIES:...:END:` |
| Source blocks | `#+BEGIN_SRC lang\n...\n#+END_SRC` |
| Queries | `#+BEGIN_SRC holon_prql\n...\n#+END_SRC` |
| Render | `#+BEGIN_SRC render\n...\n#+END_SRC` |

## Document Identity

A page is a block with the tag `Page`. Its URI is `block:{uuid}`, like the URI of every other block. While a file is parsed, it has a transient URI from its path: `file:file.org`.

## Related Pages

- [[entities/holon-orgmode]] — implementation details
- [[entities/holon-crate]] — DI lifecycle starts file sync
- [[concepts/loro-crdt]] — the store of the blocks when Loro is on
