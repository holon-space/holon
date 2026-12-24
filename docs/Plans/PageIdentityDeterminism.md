# Page Identity Determinism — Options for Ruling (2026-07-18)

**Status: ACCEPTED / IMPLEMENTED (2026-07-18).** Ruling: the §4 recommendation —
**Option 2 (path-hash id for new writes) + a bounded slice of Option 3
((name,parent) repair)**. The guard PBT is un-`#[ignore]`d and green. See
"Ruling & implementation notes" at the end for what shipped and the local
decisions taken where this memo left detail open.

Original framing (kept for the record) —
A RED guard PBT is landed (`#[ignore]`d) —
`crates/holon/tests/create_page_from_link.rs::inv_page_name_unique_converges_across_peers`.

Question: the user's screenshot shows **two pages named "Areas" coexisting in
the sidebar**. Why can duplicate same-named pages exist, and what is the correct
page-identity scheme that makes them converge?

Grounding: every claim carries a file:line citation from the current worktree.

---

## 1. Root cause — page identity is not a function of the name

A page is a `Page`-tagged `block_raw` row. Its identity is its block id, which is
the CRDT (Loro) merge key. There is **no uniqueness constraint** on
`(name, parent)`. Duplicates therefore survive whenever two page-creating events
mint **different ids for the same logical page** — because the merge is a union
by id, both rows persist.

The reproduction (RED PBT, shrinks to `name = "a"`): two independent peers each
run the production lazy-page-creation op `create_page_from_link("a")`; each mints
a **random** id; the merged vault holds two `Page` blocks named "a".

### Divergence table — id scheme per creation path for a page named "Areas"

| Path | Site | Id scheme | Deterministic? |
|---|---|---|---|
| Link target computation (`[[Areas]]` parse) | `crates/holon-api/src/link_parser.rs:157-158` | `deterministic_entity_id("block", normalize_for_hash("Areas"))` — blake3→UUID | **Yes** (but only computes the *target* id; not used to create the page) |
| Lazy page creation (click / link-create) | `crates/holon/src/core/sql_operation_provider.rs:2030` | `format!("block:{}", uuid::Uuid::new_v4())` | **No — random per call** |
| Org-file ingest (file/heading page) | `crates/holon-org-format/src/parser.rs:50` `generate_file_id` → `file:<rel-path>`, resolved to `block:<uuid>` by FileSyncController (`parser.rs:42-44`) | file-path id, then a per-peer `block:<uuid>` | **No** |
| Within-store dedup (papers over, per store) | `sql_operation_provider.rs:1046-1076` `resolve_page_name` → name lookup, `ORDER BY b.id LIMIT 1` | name→id lookup, arbitrary pick on tie | n/a — cannot see an unmerged peer's page |
| Link→page resolution at write | `sql_operation_provider.rs:1021-1035` `block_link_statements` | resolves by **name** (`resolve_page_name`), **ignoring** the deterministic `target_id` the parser already computed | n/a |

Three independent id schemes for the same page name, none agreeing. The parser
computes a deterministic id and then **nobody creates the page with it**; both
the click-create op and org-ingest mint fresh ids; the only thing keeping a
single store consistent is a name lookup that structurally cannot see another
peer. That is why offline peers, or an org-ingested page plus a link-created
page, produce duplicates.

---

## 2. Why this is a ruling, not a one-line fix

The obvious patch — make `create_page_from_link` call `deterministic_entity_id`
instead of `Uuid::new_v4()` — forces a choice on **what the id hashes**, and that
choice locks in page-hierarchy semantics that are explicitly unruled:

- **row-25 dedupe fork**: is a page keyed by `name`, by full `path`, or by
  `(name, parent)`? `link_parser` today hashes the **full path string**
  (`normalize_for_hash(target)`, so "Areas" ≠ "Life/Areas"), but the links-ruling
  says *path is a typing/resolution hint only; ambiguity is represented state* —
  which argues against path being identity.
- **vault-compat O1-O5**: org-ingested pages carry **file-path** identity by
  design (`generate_file_id`). Making them adopt name-hash identity is the O1-O5
  fork; if they *don't*, an org page + a link page for the same name still
  diverge — so fixing `create_page_from_link` alone does **not** close the bug.
- **page-hierarchy PARKED** (interim: no pages under non-pages). Name-global
  identity forecloses nested same-name pages permanently.
- **pre-existing duplicates**: the user already has two "Areas". No id scheme
  retro-merges them; that needs a migration/merge-time dedup decision.

---

## 3. Options (pick the identity key; §3.4 is orthogonal repair)

### Option 1 — Global name identity: `id = hash(normalized leaf name)`
All paths mint `deterministic_entity_id("block", normalize_for_hash(leaf))`.
- **For**: simplest; literally enforces "no two pages share a name"; matches the
  flat interim model (no pages under non-pages).
- **Decisive tradeoff**: permanently forecloses two legitimately-distinct pages
  named "Areas" under different parents. If nested same-name pages ever become a
  product goal, this is a data-migration to undo.

### Option 2 — Path identity: `id = hash(normalized full path)` (reuse the parser's scheme)
Align `create_page_from_link` (and org-ingest page resolution) to the id
`link_parser.rs:158` **already computes**, keyed on the accumulated path.
- **For**: zero new scheme — the link layer's `target_id` and the created page's
  id finally coincide, so links resolve by **id** (robust) instead of the fragile
  name lookup; distinct parents keep distinct pages.
- **Decisive tradeoff**: path is a *hint*, not identity (links-ruling), so two
  peers reaching the same page via different typed paths ("Areas" vs
  "Life/Areas") still diverge — and org-ingest's file path is yet another path
  string that won't equal a typed link path unless O1-O5 unifies them.

### Option 3 — Keep ids opaque; enforce a `(normalized name, parent_id)` unique merge
Add a uniqueness guard on `(name, parent)` with a deterministic survivor rule
(e.g. lowest id wins) that rewrites references at merge/write time.
- **For**: the **only** option that also repairs already-duplicated vaults (the
  user's current state) and unifies *all* creation paths — link, org-ingest, MCP
  — without each having to adopt the same hash.
- **Decisive tradeoff**: heaviest; needs a CRDT-aware dedup + reference-rewrite
  pass and a survivor rule that is itself deterministic across peers; it is the
  reconciliation-semantics fork the reseed workstream already touches.

### 3.4 — Orthogonal, needed regardless
Add a `UNIQUE(content, parent_id) WHERE tag='Page'`-style guard (or a projection
assertion) so a future regression fails **loud** at write, and delete
`resolve_page_name`'s `LIMIT 1` arbitrary-pick once identity converges.

---

## 4. Recommendation

**Option 2 for new writes + a bounded slice of Option 3 for the existing vault.**

- Forward-fix: route `create_page_from_link` and the FileSyncController
  `file:→block:` resolution through the **same** `deterministic_entity_id`
  the parser already uses, so the id a link points at *is* the id the page gets.
  This removes the largest source (random `Uuid::new_v4()`) and makes link
  resolution id-based.
- Repair slice: a one-shot `(name, parent)` dedup with lowest-id-survivor to
  collapse the user's existing duplicate "Areas".

**What the recommendation rests on** — and why it still needs your ruling: it
assumes the identity key is **path/parent-scoped, not global name** (Option 2
over Option 1), and it assumes org-ingested pages **should** adopt name/path-hash
identity (the O1-O5 fork). Both are exactly the calls the links-ruling and O1-O5
left open. If nested same-name pages are a non-goal forever, Option 1 is simpler
and strictly closes the invariant; if the org file must remain the identity
authority for its pages, Option 2 cannot converge an org page with a link page
and Option 3 becomes mandatory.

The RED guard PBT stays `#[ignore]`d until this is ruled; removing the attribute
replays the stored regression as the green gate.

---

## 5. Ruling & implementation notes (2026-07-18, ACCEPTED / IMPLEMENTED)

**Ruling: §4 recommendation.** Path-hash identity for all NEW page writes, plus
a bounded `(name, parent)` repair for the already-duplicated vault.

### 5.1 The single constructor (parse-don't-validate)

A new `PageId` newtype in `crates/holon-api/src/link_parser.rs` is the ONE
sanctioned way to mint a new page id:

```rust
PageId::for_path(path) == deterministic_entity_id("block", &normalize_for_hash(path))
```

- **Hash input** = the page's full `/`-joined path, root→leaf (`"Life/Areas"`),
  **segment-trimmed** (split on `/`, trim each segment, rejoin) and then run
  through `normalize_for_hash` (lowercase, collapse internal whitespace). Segment
  trimming is the single canonicalization site, so `"Areas / Sub"` and
  `"Areas/Sub"` mint the SAME id — the link parser's optimistic id can never
  drift from the writer's (H2). `for_path` is **fail-loud**: an empty segment
  (leading/trailing or doubled `/`) is a malformed path and returns `Err`,
  never a silent `a//b`→`a/b` collapse.
- Pages are always `block`-scheme, so scheme is NOT a caller parameter — that
  structurally closes the `EntityName::named` scheme-bypass class (memory note).
  A non-page scheme (`person:`) is simply not a `PageId`.
- `EntityUri`, not a bare `String`, is threaded out (`into_entity_uri` /
  `as_entity_uri` / `as_str`).

### 5.2 The three write paths, unified

1. **Link parser** (`classify_link`, `link_parser.rs`): the block-scheme
   `target_id` now routes through `PageId::for_path`, so a `[[Areas]]` link's
   target id is *exactly* the id the page will be created with — link
   resolution is id-aligned by construction, not just name-lookup luck. (Non-
   block schemes keep the generic `deterministic_entity_id`.)
2. **Click / lazy link-create** (`create_page_from_link`,
   `sql_operation_provider.rs`): replaced `format!("block:{}", Uuid::new_v4())`
   with `PageId::for_path(&seg_path)`, where `seg_path` is the accumulated
   root→segment path. This was the largest divergence source (random UUID).
3. **Org-file ingest** (`resolve_dir_page_chain`, `file_sync_controller.rs`):
   replaced `EntityUri::block_random()` with
   `PageId::for_path(&accumulated_name_chain)`. This is the FileSyncController
   `file:→block:` resolution the memo named: a file-page and a link-created
   page for the same path now converge on one id. `#+ID:`-carrying files keep
   their authoritative id (respected, unchanged).

### 5.3 Rename semantics (local decision)

Identity is assigned **once, at creation**, from the then-current path, and
stored on the CRDT. A later **rename is an ordinary edit to the existing
entity** — the id does NOT re-mint, so history/links survive. A *new* page
created later under the new name gets a new id; that is correct (it is a
different logical page). Convergence is over independent *creation* of the same
page (the PBT), not over post-hoc renames.

**One title rule.** Two page titles name one page when their
`holon_api::PageTitleKey`s are equal. The key is the title (the first line of
a page's `content`; the body below it never counts), trimmed, with whitespace
runs collapsed, under `holon_api::caseless_fold`: Unicode canonical caseless
matching, `NFD(casefold(NFD(s)))` with full case folding
(crates/holon-api/src/caseless.rs). That is the fold under which APFS, the
macOS default, names one file by two spellings: `café` composed and
decomposed, `Straße`/`Strasse`, `σ`/`ς`, `My Notes`/`my notes`. A page
position (parent, key) holds at most one page, and the first spelling stays
the stored title. Every page-position comparison uses the key:
`find_by_parent_and_name` (every `DocumentManager` answers through
`holon_filesystem::page_at_position`; two matches are an error naming both),
`page_slot`, `create_forcing_id` of both `LiveDocumentManager` and
`LoroDocumentManager`, and `SqlOperationProvider::page_at`. So `[[my notes]]`
after `[[My Notes]]` opens the existing page. Without this, the two pages
would share one file on a Mac, and the second write-back would overwrite the
first
(docs/Testing/bugfunnel/entries/2026-10-09-two-spellings-of-a-page-title-share-one-file.md).

The key folds more than the id. `PageId::for_path` hashes `normalize_for_hash`
(simple lowercase, no Unicode normalization), which stays as it is so no
existing page id changes. Two titles with one key can therefore derive two
ids (`café` composed and decomposed, `Straße`/`Strasse`). Every lookup by
title compares positions BEFORE it derives an id (`find_by_parent_and_name`
before `page_slot` on ingest, `page_at` before `page_slot` on a link click),
so a page is found by any spelling of its key whatever id it holds.

**The file boundary.** Write-back refuses, independently of titles, to give a
document a file another document homes under the same
`holon_filesystem::PathCollisionKey` (every path component under
`caseless_fold`): `refuse_contested_path` in
crates/holon-filesystem/src/file_sync_controller.rs refuses with
`AMBIGUOUS PAGE-FILE PATH`. It compares keys, not spellings, so it refuses
also where the deriving file system keeps two files (a case-sensitive Linux
volume whose vault later syncs to a Mac, or the test file system) and before
the second spelling's file exists. On APFS `CanonicalPath` already resolves an
existing file to its stored spelling. `InMemoryFileSystem` with
`PathCase::Insensitive`, the keystone's file system, folds with the same
function. A file without an `#+ID` whose name spells an existing page's title
differently (a doubled space: two files on APFS) becomes that page's home
with a `warn!`; a second file of that page is refused as a second home, and
its content is NOT ingested. The refusal names why the two files name one page
(`holon_api::SpellingDifference`: case, Unicode normalization, spacing, or the
extension a name chain drops). Spacing is the one difference APFS keeps apart:
page identity trims a title and collapses whitespace runs, as a page id does,
so `My Notes.org` and `My  Notes.org` are two files and one page.

Link resolution is a different rule. `SqlOperationProvider::resolve_page_name`
(block_links rows and the first lookup of a link click) matches the leaf title
EXACTLY under ANY parent, and prefers a parent whose title is the preceding
segment. A `[[my notes]]` link to page `My Notes` therefore stays dangling in
`block_links` when it is written. A click on it reaches the page through the
position lookup, and that click heals the link: its `block_links` row then
resolves to the page. A link click reads the position on every segment, also
when `resolve_page_name` found a page, so two pages at one position are an
error on that path too.

A new page whose path was vacated by a rename (or a move) still finds
`PageId::for_path(path)` held by the renamed page. Every page-creating path
that did not find its page takes its id from one function,
`holon_api::page_slot(path, parent, title, holder)`
(crates/holon-api/src/identity_recognition.rs): org-file ingest
(`DocumentManager::page_slot`, through `resolve_dir_page_chain`, after
`find_by_parent_and_name`), a dangling-link click and the destination segments
of `convert_block_to_page` (`SqlOperationProvider::resolve_destination_chain`,
after `resolve_page_name` and `page_at`). The trait default
`get_or_create_by_name_chain` uses it too but has no production caller. It
walks `PageId::for_path(path)`, then `PageId::for_path_beside(path,
previous_id)`. It stops at the first id that is unheld, or held under `parent`
by an untitled placeholder (create there; the create completes the
placeholder with the title) or by a page with this title's key (adopt it). A
holder under another parent is always passed. Each passed id and each adopted
page is disclosed with a `warn!`: either means the caller's lookup and the id
disagree. The new page never upserts onto another, and ingest's write-back
stores the minted id as the file's `#+ID`. `create_forcing_id` (the companion
`#+ID` leg, in both `DocumentManager`s) returns an existing row at the forced
id only when it is this page (same parent, same key), completes an untitled
placeholder under the same parent, and errors on a row of another page there.

Three paths still refuse a held id. The leaf page of `convert_block_to_page`
is looked up by position (`page_at`) before its id is derived. The command
refuses before its first write when the holder has another title
(`IdentityCollision`), stands under another parent, is linked from the line
already, or has content: text below the title, a tag, a property or a block. It
completes an empty page in place
(`BlockToPagePlan::page_write`, crates/holon/src/core/block_to_page_plan.rs).
The journal rule (`holon_rule_watcher`) skips
the day whose derived id a renamed journal page holds. And the generic `create`
op refuses to write over a row of another title (`IdentityCollision`, pinned by
crates/holon/tests/create_id_collision_semantics.rs); this last one is the
backstop that turns any id choice that misses a holder into an error instead
of an overwrite.

On one peer the two `page_slot` callers read holders from different sets.
Ingest reads the page LiveData (`LiveDocumentManager::get_by_id`, the
`Page`-tagged rows of `block_raw` plus pages it just wrote), the link click
reads any `block_raw` row (`SqlOperationProvider::page_holder`). A row that
holds a path's id without the `Page` tag is passed by a link click but is
invisible to ingest, whose page create then goes to the same identity gate as
the `create` backstop; a page ingest just wrote is visible to ingest before
`block_raw` has it. Reasoned from the code, not measured; tracked
as docs/Testing/bugfunnel/entries/2026-10-09-page-slot-holder-sets-differ-between-ingest-and-link-click.md.

The id depends on the path and on the titles each peer's store holds at the
candidate ids when it mints. Two peers mint the same id when their stores agree
at those ids — in practice, when both have seen the same renames of that path.
A peer that mints before a rename reaches it does not create a new page: it
finds the not-yet-renamed page by name and binds to it. So two peers can bind
the same new file to two ids (one to the beside id, one to the renamed page's id)
until the CRDT delivers the rename and the `#+ID` write-back of one of them
reaches the other; the file then carries whichever `#+ID` was written last, and
no step discloses the disagreement. This was reasoned from the code, not
measured: the two-instance harness relays CRDT state only, and cannot deliver a
file to a peer ahead of the rename.

### 5.4 Bounded repair — `SqlOperationProvider::dedup_pages`

One-shot, fail-loud collapse of existing `(content, parent_id)` duplicate
`Page` groups:

- **Survivor rule**: lexicographically-lowest block id in the group.
  Deterministic and peer-stable (every merged peer sees the same id set →
  same survivor, no coordination).
- **Rewrite**: re-home losers' children (`block_raw.parent_id`) and inbound
  links (`block_links.resolved_id`) onto the survivor, delete the losers'
  OUTBOUND `block_links` rows (redundant with the survivor's; would otherwise
  orphan on the row delete), then delete loser rows + tags — all in one
  transaction (no partial apply).
- **Bounds (all fail loud, never a silent mass-rewrite)**:
  `MAX_DUPES_PER_GROUP = 16`, `MAX_DUP_GROUPS = 64`, and an ancestor-cycle walk
  bounded at `MAX_ANCESTOR_DEPTH = 512` that errors if a loser is an ancestor
  of its survivor or the walk fails to terminate.
- Scope: this is the SqlOnly-store repair (the mode the guard PBT and the
  user's vault run in). It is a callable maintenance op, not an automatic
  merge-time hook — deliberately, so it stays observable and one-shot.

### 5.5 Deliberately OUT of scope (open, unchanged)

- **Heading pages inside a file** (`extract_or_generate_id`, `parser.rs:655`)
  still mint a UUID then write it back as `:ID:` — the org-file-as-authority
  model (vault-compat O1-O5). They reach per-file determinism via write-back;
  giving them path-hash identity needs the heading's ancestor-title chain and
  risks cross-file same-name collisions. Left as the O1-O5 fork intended.
- **`resolve_page_name`'s `ORDER BY … LIMIT 1`** arbitrary tie-break is left in
  place as a within-store safety net; with convergent ids it should rarely see
  a tie. §3.4's hard `UNIQUE(content,parent)` DB constraint was deliberately
  NOT added — under CRDT union-by-id it could reject a legitimate merge; the
  green invariant PBT is the regression gate instead.
- **Loro-mode (Full-store) dedup** beyond the SQL projection is not addressed
  here.
