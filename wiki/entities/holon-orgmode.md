---
title: holon-orgmode crate (org-mode file format)
type: entity
tags: [crate, orgmode, parser, renderer]
created: 2026-04-13
updated: 2026-12-26
related_files:
  - crates/holon-orgmode/src/lib.rs
  - crates/holon-orgmode/src/file_format.rs
  - crates/holon-orgmode/src/di.rs
  - crates/holon-org-format/src/parser.rs
  - crates/holon-org-format/src/org_renderer.rs
  - crates/holon-org-format/src/models.rs
---

# holon-orgmode crate

The org file format for Holon: `OrgFormatAdapter`, the seed of the default pages and the DI configuration (`OrgModeConfig`). It re-exports the parser and the renderer of `holon-org-format`.

The sync between the files and the store is not in this crate. See [Sync.md, File sync](../../docs/Architecture/Sync.md#file-sync).

## Parser

`crates/holon-org-format/src/parser.rs` — parses org-mode files into `Block` trees.

Key behavior: **bare ID convention**. Org files store IDs without scheme prefixes. The parser adds `block:` scheme via `EntityUri::block(id)` for source blocks. `#+PROPERTIES:ID: abc123` → `EntityUri::block("abc123")`.

`generate_file_id(path)` — deterministic ID from file path for document entity.

`parse_org_file(content)` → `Vec<Block>` with proper `parent_id` chains.

## OrgRenderer

`crates/holon-org-format/src/org_renderer.rs` — **THE ONLY path** for producing org text from blocks. No other component writes org files.

Renders: headings (with depth-appropriate `*` count), source blocks (`#+BEGIN_SRC lang\n...\n#+END_SRC`), task states (`TODO`, `DONE`, etc.), priorities `[#A]`, scheduled/deadline timestamps, properties drawers, tags.

Source blocks render **before** text children (org format associates source blocks with the preceding heading).

## Org File Conventions

From `docs/Reference/ORG_SYNTAX.md`:
- IDs stored **without** a `block:` scheme prefix
- Source blocks get `EntityUri::block()` prefix at parse time
- Renderer strips scheme: writes `block.id.id()` not `block.id.as_str()`
- Custom properties (hyphenated like `collapse-to`, `column-order`) survive full round-trip

## Related Pages

- [[concepts/org-sync]] — file sync and the org conventions
- [[entities/holon-crate]] — file sync starts in the DI lifecycle
- [[concepts/loro-crdt]] — the store of the blocks when Loro is on
