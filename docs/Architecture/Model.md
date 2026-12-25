# The Holon Model (read this first)

*Part of [Architecture](../Architecture.md). This is the one-page mental model of
the whole system — the map agents and humans should load before touching sync,
storage, or UI code. Details live in [Replication](Replication.md),
[Sync](Sync.md), [Storage](Storage.md), [Operations](Operations.md),
[UI](UI.md); if this page and a detail doc disagree, this page states the
intent and the detail doc may be stale — flag it, don't silently pick one.*

*Reconciled with code on 2026-09-03.*

## One sentence

Holon is one logical block tree, replicated across heterogeneous partial
replicas (org files, the Loro store, external APIs, the UI editor),
kept convergent by a single per-vault **consolidator** doing 3-way merges
against per-replica **bases**, and projected one-way into an incremental query
pipeline.

The read path is **one incremental computation**:
`Loro → (base diff) → Turso → (IVM matviews) → CDC → cells/LiveData → UI`.

## Five layers, one rule each

| # | Layer | Members | The rule |
|---|-------|---------|----------|
| 1 | **Replicas** | org files, Loro store, external APIs, UI editor | Every replica has a base; inbound intent = `diff(base, current)`. No replica writes another replica. |
| 2 | **Consolidator** | one per vault, epoch-pinned: Loro, in every wiring ([ADR 0036](../adr/0036-loro-is-the-only-block-write-authority.md); SqlOnly runs Turso-LWW until M5 lands) | The only merger and the only block write authority. Monopolist of order: it mints every fractional index. Text merges via the CRDT merge *function*; structure via the tree CRDT (store present) or AST 3-way (absent). |
| 3 | **Projection** | Turso | The Loro→SQL projection is the only writer of the block tables; verbatim and total; never re-merges; ephemeral by contract. It lags the authority, so no op decides on it (invariant 18). What does not follow this yet is under NOT YET in invariants 4 and 18. |
| 4 | **Reactive pipeline** | matviews → CDC → `LiveData<Block>` / cells | Convergent state, not an event log; recovery is resync (`Replace`), not acks. Every derived holder = live recompute at quiescence — the derived-data contract, [Reactivity.md](Reactivity.md). |
| 5 | **UI** | ViewModel `Mutable`s + `Cell`s | Displays fields and captures intent; owns no entity values. Structural ops are commit points. |

A replica at layer 1 is attached by **data, not Rust**: a format plugin or a
declarative connection sidecar emits typed rows as JSON Lines, which reach layer
3 only through the one dispatcher —
[ADR 0034](../adr/0034-low-code-connections-formats-and-systems-as-sidecars.md).

## Four orthogonal mode axes

"SqlOnly" is a *point in this grid*, not a different architecture. The
`HOLON_CRDT_ENABLED` switch currently flips several axes at once — keep the
concepts separate even where the config isn't:

| Axis | Values |
|------|--------|
| Storage backend | Loro store on / off |
| File adapter | org (`OrgFormatAdapter`) plus the bundled wasm format plugins (`PluginFormatAdapter::bundled`; today the cooklang plugin for `.cook`) — the entries of the vault `FormatRegistry` built in `crates/holon-app/src/wiring.rs`. `crates/holon-markdown` is a workspace member carrying two read-only adapters, LogSeq (`LogseqMarkdownAdapter`) and Obsidian (`ObsidianMarkdownAdapter`); neither is in the registry because both claim `md` and the registry refuses that at construction until a vault-flavor discriminator picks between them (ruling D56.a, comment at the registry construction in `wiring.rs`) |
| Merge fidelity (per field) | op-CRDT ≻ base-3-way ≻ LWW |
| Transport | Iroh P2P on / off, always without a relay. Target: a relay setting off / n0 / own URL, default off ([DeviceSyncReach.md](DeviceSyncReach.md)) |

Every native platform ships with the CRDT layer ON (`crdt.enabled` defaults to
`true`, ruling D69.a 2026-09-02): sharing and offline merge live behind it, and
a desktop booting without it cannot share with a phone at all. SqlOnly remains a
first-class point in the grid, reached by an explicit `crdt.enabled = false`; the
browser worker always runs it.

The storage-backend axis is durability only (ruling D-write-path.a,
[ADR 0036](../adr/0036-loro-is-the-only-block-write-authority.md)): every
wiring writes blocks through the same in-memory Loro authority. Full persists
a Loro snapshot; SqlOnly persists only the SQL projection and rebuilds the
in-memory Loro document from it at boot. NOT YET (M5): SqlOnly still runs the
Turso-LWW authority (`SqlOperationProvider` block CRUD, `SqlBlockOperations`).

## Loro is three capabilities, not one

1. **Merge algebra** — RGA text merge, tree move semantics; a pure function
   library, always linked.
2. **Store** — durable replica with op history and frontiers.
3. **Transport substrate** — delta export/import for P2P.

In a Loro mode the store also holds every free-standing typed entity: a root
map `entity:<type>` in `holon_tree`, one child map per entity. The projector
writes each changed entity to its type's Turso table; integration mirrors keep
their connector as write authority.

The value of using the CRDT *without* the store equals the quality of your
state→ops inference, because without history you must reconstruct ops from
states:

- **Text**: character diff against a base is faithful → a *transient*
  `LoroText` gives real op-level merge from states alone
  (`TransientTextMergeProvider`). Worth it.
- **Trees**: reconstructing move-ops from two tree states *is* the hard problem
  itself — a transient tree CRDT would just consume an AST 3-way diff's output.
  Pointless. Tree-CRDT semantics are only real when the store holds actual
  history.

This asymmetry *derives* the rule "structural merge exists only when Loro is
the store" (Replication §2) rather than asserting it. The degradation ladder
for any field is: op-fidelity (store) → base-limited 3-way (transient) → LWW.
LWW on a field's VALUE keeps the field. LWW on the map KEY of a lazily created
container discards the whole container. So for a container-valued field the
worst case is not "LWW per field": create the container with its node
(Replication §9, invariant 8; pin: `crates/holon-loro/tests/slot_loro_mechanics.rs`, step 0 (e)).

## Invariants

(1)–(7) are [Replication §9](Replication.md); the rest extend them.

1. One base per replica, diffed against — never against the cache.
2. One consolidator per sibling-set owns order; sinks store its fi verbatim.
3. Intent carries `after_sibling`, never an order key — enforced at the
   intent boundary by the closed `BlockWriteField` vocabulary
   (`holon-api::block_write_field`): a block `set_field` over
   `after_block_id` is a loud `Err` in `OperationDispatcher` and in
   `LoroBlockOperations::execute_operation`, in both modes, and `sort_key`
   is refused there as a private field (invariant 16); the frontend intent
   constructor (`OperationIntent::set_field`) returns the same `Err`. Reorders
   dispatch `move_block { id, parent_id, after_block_id }`.
   The same vocabulary refuses a whole-bag `set_field("properties")`:
   the bag carries its values as ONE serialized string, so no per-property
   kind travels with it and the write could only replace the bag while
   leaving `property_kinds` describing values it no longer holds. Properties
   are written one key at a time (ruling D126.a).
4. Exactly one writer per store; the projection is total. For the block
   tables (`block_raw` and its junctions) that writer is the Loro→SQL
   projection, in every wiring; `SqlOperationProvider` block CRUD is its sink
   and nothing else (ADR 0036 D2). NOT YET (M5, "SQL writers"): SqlOnly's
   SQL authority, ingest's SQL leg, `place_all`, the link-resolution
   rewrites (`heal_page_links`, `rewrite_link_resolution`) and the default
   ops' no-cell fallback (`crates/holon-core/src/traits.rs`) still write
   block SQL directly.
5. Sinks never re-merge.
6. Causality is inherited (scalar base now; Loro/git DAG if P2P topology ever
   demands it), never hand-rolled.
7. Loro-the-store and text-merge are decoupled capabilities.
8. **Structural ops are commit points** — pending editor state flushes through
   the merge path before the op executes, in one ordered dispatch
   ([UI](UI.md)).
9. **Tombstones outlive every base** — a tombstone may not be GC'd until every
   registered replica's base has advanced past it; otherwise a stale replica
   resurrects the deleted block on its next diff.
10. **Consolidator handover is an epoch, not a runtime lookup** — bases are
    only meaningful against one consolidator's linear history. Toggling
    Loro on/off without re-seeding every base from the new consolidator's
    state produces phantom diffs (spurious rewrites, fake conflicts LWW'd on
    incomparable timestamps) and mixes fi keyspaces (`gen_key_between` vs
    Loro-fi in one `sort_key` column). Handover = explicit migration: seed the
    new consolidator from the old consolidated state, rewrite all bases.
    **Today that migration is unbuilt** (spec 0008 Phase 4.1): the startup
    guard (`guard_consolidator_epoch` in
    `crates/holon-app/src/consolidator_epoch.rs`) refuses a mode flip, and
    acknowledging it with `HOLON_CONSOLIDATOR_MIGRATE=1` is an INTERIM
    wipe-and-reseed — it deletes every component's durable state, destroying
    anything not re-derivable from surviving replicas (Loro op history,
    SQL-only fields).
11. **One consolidator per file replica** — cross-device convergence travels
    through Loro/P2P, never through a byte-level file syncer
    (Syncthing/iCloud/Dropbox on the vault is out of contract). A foreign
    file write is indistinguishable from a user edit to the base diff, so each
    device re-ingests the other's projections as fresh intent: duplicated ops
    with wrong attribution, order oscillation, and `.sync-conflict` files
    ingested as duplicate-ID documents.

    **Shared/mounted subtrees (share write-back):** the subtree lives in its
    OWN shared `LoroDoc` that converges across devices over iroh (the
    sanctioned P2P channel); convergence never travels through the file. The
    org file of a writable shared page is a replica like any other org file:
    it takes outside edits, and the org-file component reads them into the
    shared doc through the normal operation path, so they reach every peer.
    The rules ([ADR 0037](../adr/0037-shared-page-file-takes-outside-edits.md),
    spec `docs/Testing/ModelChecking/ShareFileBase.tla`):
    - **Base per file.** The component persists the bytes it last wrote as the
      file's Base in `<vault>/.holon/bases/` (device-local, never synced), and
      the bytes it is about to write as the file's Intent beside it.
    - **Write by swap.** The component writes the file by exchanging a temp
      file with it in one step (`renamex_np` `RENAME_SWAP` on macOS,
      `renameat2` `RENAME_EXCHANGE` on Linux and Android). Where the OS or
      the file system refuses the exchange, it raises the visible
      `mount-swap-refused` condition and does not write the file. No
      compare-then-rename path exists for a mount file. The swapped-out text
      comes only from a regular file that has one name or is the page file
      the component read; the `file` row keeps that file's identity until the
      write ends, so a boot after a stop uses the same rule.
    - **Swap back.** When the swapped-out text is not the text the render
      read, the user saved in between: the component swaps the user's text
      back, keeps the old Base, and ingests the save against it. A second save
      during the swap back goes to a kept copy in `<vault>/.holon/kept/` with
      a visible condition. A write whose swap back, copy or removal of the
      temp file fails stays open: a notice names the temp file, no new write
      starts, and one rule ends the write at the next write, read or boot.
      With no recorded exchange the text of the temp file never goes on the
      page. A temp file that is not the recorded page file replaces Holon's
      text only after that text is in a kept copy.
    - **Ingest = Base vs disk.** An outside edit is the delta Base → disk text,
      applied as id-keyed block operations. A watcher event while an Intent is
      open waits for the commit, then diffs against the new Base.
    - **Holds.** The file is held (nothing ingested, nothing written, a
      `share-file-held` condition with exits) only when it has no Base, when
      the boot finds that the user edited a block that an open write changed,
      when the file declares a block of another document, or when an open write
      does not end and Holon has no Base of this session for the file. A file
      with no Base whose bytes equal the render is adopted as its Base instead. The
      exits: discard my file edit, keep a copy in `<vault>/.holon/kept/`, and
      for a foreign id publish it here as a new block. Discard is refused when
      the page is no longer in Holon. An exit writes only the
      held file, over the text that it read once; a later save stops
      it. Nothing else writes, moves or removes a held file: a new title moves
      it after the hold.
    - **No file here.** When the file of a page that is or holds a share goes,
      nothing is deleted and the share goes on: the component keeps the Base,
      raises `shared-page-file-gone`, and does not write the file again. When
      the file is back it is read against that Base, then one write brings in
      the edits made meanwhile. Only an act in Holon deletes the page or ends
      the share.
    - **Block share container.** The title of the container page of a block
      share is not shared content: an edit of it is refused with a warning and
      the title is rendered again; the rest of the save is ingested.
    - **Crash.** A boot that finds an open Intent picks the base per block:
      a block equal to its Intent text landed, a block equal to its Base text
      did not; a block Holon changed and the user then edited is read against
      the old Base with a `crash-write-ambiguous` condition. A mount file in
      that state is held: an edit of a shared page goes to all peers, so Holon
      does not guess.

    Read-only shares are outside these rules (card #1703).

    **Own-device pairing is the other sanctioned P2P shape, and it is not a
    share:** it replicates the WHOLE store, keeps the UI layout in a second
    device-local Loro document outside `ContainerRegistry`, and refuses to run
    while any per-subtree mount exists. Proposed, not built: the pair offer also refuses while the offering device holds a share in either role, `share_subtree` and `accept_shared_subtree` refuse on a paired device, and after the pair both devices keep syncing, each writing the whole vault into its own org folder from its own store —
    [ADR 0033](../adr/0033-own-device-pairing-whole-store-replication.md) §5 and §8.
    Pairing admits only a device that the owner-signed device list holds —
    [ADR 0033](../adr/0033-own-device-pairing-whole-store-replication.md) §9.

    The mount node is a **placement record**, never a block (Overlay
    proposal, [docs/Proposals/Overlay-2026-09-23.md](../Proposals/Overlay-2026-09-23.md)
    §2, D198.a): it decides where the shared subtree hangs on THIS device and
    nothing else, and the global projection never emits it. When a PAGE `P` is
    shared, `P` keeps its identity on every peer — ONE SQL row with `id = P`,
    `parent_id`/`sort_key` from the mount, every other field from `P` in the
    shared doc; `P`'s children keep `P` as their parent, and `P` owns its own
    file. A move of `P` writes the mount, never the shared doc, so where a peer
    places a shared page is that peer's own data. When a plain BLOCK is shared
    the share projection writes the mount as a synthetic container page the
    block hangs under. A
    mount never sits under a non-page (Amendment A: it bubbles to the nearest
    page ancestor), and a device holds at most one mount per share (a second
    accept is refused). Shares never nest: `share_subtree` refuses a subtree
    that holds a mount or sits inside a share (ADR 0028 A7).
    `owning_page` follows this FILE model — a block in a block share answers
    its mount page in both write authorities; a block in a page share answers
    `P` in both. Loro's `children` follow its write model (the host lists the
    shared root, not the mount), so code needing a block's page calls
    `owning_page` and never walks parents (D197.a).
12. **Every field write resolves a cell backing** — content and scalars do so
    in both modes: `LoroTextCellBacking`/`LoroMetaCellBacking<T>` in Full,
    `LwwTextCellBacking`/`LwwScalarBacking<T>` in SqlOnly (via
    `SqlOnlyCellRegistry::wired`). The disclosed exceptions: the
    tree-position fields (`parent_id`/`sort_key`, pending Cells plan
    Phase 2.3 — `set_field("sort_key")` is a hard error, order is minted by
    the consolidator only), the derived/control fields
    (`id`/`depth`/`content_type`/`source_name`, `_expected_*` watermarks —
    routed to SQL). A field write to a block that the Loro tree does not hold
    is refused with `BlockNotInWriteAuthority`. The GPUI editor types through no
    cell, also with Loro on (D113.a): it commits text as dispatched writes.
    `TuiModule`, which boots the TUI and blit, installs the editor's cell registry
    (`install_block_cell_registry`). Per-backing status lives in [Storage §Cells](Storage.md).
13. **One minting authority per derivation class owns entity identity**
    ([ADR 0029](../adr/0029-entity-identity-single-minting-authority.md)):
    the single sanctioned constructor for a class — unique-random
    (`EntityUri::block_random`), convergent-by-path (`PageId::for_path`),
    deterministic-by-typed-inputs (`effect_id.rs`) — mints, once, at the
    boundary where a thing first enters the system; every other site
    resolves-before-minting or is excluded debt
    (`archlint/smells/identity_minting.toml`). A frontend never mints, a
    `Default` impl never mints, and a hand-formatted `format!("block:{…}")`
    never substitutes for the constructor — each reintroduces the
    duplicate-identity bug class the ADR measured (34% of the live vault as
    duplicate rows from re-minting on re-parse). NOT YET: some
    frontend sites still mint, for example the creation-slot birth and the GPUI
    image paste (the debt list in that file).
14. **A read-only home is a write boundary** — a block whose document is homed
    in a `WriteTier::ReadOnly` file (cooklang today) is a projection of input
    Holon ships no writer for, so no store-origin write may name it. The
    decision is made once, at the writers, against one authority
    (`WriteTierAuthority`, `crates/holon-core/src/write_tier_gate.rs`): the
    operation dispatcher (invariant 4's one writer), the editor's text cell where
    one is installed (`ReadOnlyTextCellBacking`, which writes the `LoroText` container directly
    and so bypasses the dispatcher), the cell registry's `create_entity_sync`,
    and the creation-slot birth (`birth_creation_affordance`, which asks before
    it mints an id, on both legs) all consult it and refuse with the typed
    `EditRefused`. A create names its parent, so a create under a read-only
    block is refused. Only store-origin writes are judged. `OpOrigin::Ingest`
    is exempt: it is the file telling the store what it says. A peer's merged
    history does not pass the dispatcher: the share projection or the pairing
    re-import lands it, and a block that arrives under a read-only document
    becomes read-only too (`adopt_sync_import`).
    Refusing either would break the replica it came from.
    A refusal is always DISCLOSED (`EDIT_REFUSED_READ_ONLY_FORMAT` on the
    condition bus, below): an edit that silently lands only in the store is the failure
    mode this project ranks last. Pinned by
    `inv-read-only-home-refuses-writes` in the composed keystone, whose fixture
    seeds a `.cook` document, and end-to-end by
    `crates/holon-integration-tests/tests/cook_vault_ingest.rs`.
    Ruled, not yet built, and not yet pinned (FOLD-scope.a,
    [Overlay §5a](../Proposals/Overlay-2026-09-23.md)): an overlay-able field
    (never content or title) declares an ordered layer list in its type's
    profile YAML (`collapsed: [base, device]`); a write to it whose base has no
    slot goes, disclosed, to the next layer with a slot, and only a write with
    no slot in any layer refuses.
    The authority answers from a block→home MEMBERSHIP the file-sync controller
    records at ingest and persists beside `file.content_hash`, not from a walk
    up each block's parents: every editable row asks on every draw, so a walk
    made one read-only file in a vault cost a store read per row per frame. The
    membership needs no invalidation — a block enters or leaves a read-only
    document only through a write naming its root or one of its blocks, which
    is exactly what this invariant refuses — and a boot that skips a file's
    ingest loads it from that row rather than rebuilding it.
15. **A dispatched operation targets an existing subject; the write authority
    enforces it — for every ROW-backed field, with edge fields the open
    exception.** The authority is the only party that knows, at write time,
    whether the subject is there, so both enforce it: Loro resolves the block
    (`find_doc_for_block`/`get_block`, `crates/holon-loro/src/loro_block_operations.rs`)
    and SQL asserts the UPDATE's changed-row count
    (`SqlOperationProvider::assert_row_matched` for a single op,
    `assert_updated_rows_exist` for a batch) — an UPDATE matching zero rows is
    a refusal, because SQL grants it silently. An EDGE field is not yet
    covered: it writes junction rows and never touches the entity row, so there
    is no changed-row count to read and a ghost subject leaves an orphan edge
    (`2026-09-20-set-field-on-an-edge-field-of-a-missing-block-writes-an-orphan-junction-row`,
    OPEN). Any existence check upstream — a UI affordance, an MCP planner's
    alias resolution — reads a projection and is therefore advisory: it can be
    stale by the time the write runs, so it narrows what gets offered but never
    licenses skipping the assert (invariant 18). Telling the UI which transitions are
    *enabled* is a separate seam (D149), not this one. Pinned by
    `set_field_missing_subject_test.rs`.
16. **A private field changes only through its owner.** A field whose
    invariant spans many rows is declared `FieldIntent::Private` in
    `holon_pattern::schema::BLOCK`, with the op to use; today these are
    `parent_id` and `sort_key` (no parent cycle, ordered sibling keys), owned
    by `move_block` and the placement authority. The owning ops declare the
    field in their `#[emits]`; `set_field` declares it excluded
    (`crates/holon-core/tests/private_field_owners.rs`). A generic write is
    refused at the intent boundary with `BlockWriteFieldError::Private`,
    naming the field and the route: `set_field` by the `BlockWriteField`
    parse (dispatcher and Loro), a block `update` by the dispatcher. The
    store layer does not refuse yet: internal callers of
    `SqlOperationProvider` (ingest, the Loro→SQL projection,
    `place_all`) still write the columns directly
    (`2026-10-02-stored-parent-cycle-spins-turso-ivm-commit-forever`).
    Under invariant 4 only the projection keeps that access, and it writes
    what the owner already decided.
17. **A tagged shape is a write boundary** — a tag may register a
    `ShapeValidator` (`crates/holon-core/src/shape_gate.rs`; `decision` is
    the first). The operation dispatcher (invariant 4's one writer) admits a
    Holon-side write only when every tagged block it touches, with its direct
    children, still passes its validator AFTER the write. The post-write state
    is SIMULATED over the write authority's reads — the structural ops run
    their own default `BlockOperations` code on an overlay store — so a
    refused write stores nothing, and the refusal names the shape's rule
    (`DC2`, `B4`, ...). A refused gesture of the user is also disclosed
    (`EDIT_REFUSED_BY_SHAPE`); an agent or a rule gets the error alone. A plan
    that provably touches no tagged block and no tagged block's direct child
    is admitted without simulation: per write the authority answers one
    read of the blocks the plan names, their parents and grandparents, and
    which of them are tagged (`WriteAuthorityReads::tagged_neighbourhood`,
    no stored index), so its cost does not grow with the number of tagged
    blocks. A lone indent also reads its block's previous sibling, one index
    seek that does not grow with the sibling count. An op
    that read cannot place — no id, an unknown op, an indent or outdent
    inside a longer plan — is simulated, and an authority without that read
    (Loro) simulates every plan that is not text-only. The unit is the PLAN,
    not the op: a compound, an undo entry, a template instantiation, a
    block→page conversion, a merge and an MCP `dense_patch` batch are each
    judged once as a whole (`OperationDispatcher::execute_judged`), so a
    state legal only as a whole lands. A plan that fails part way keeps the
    ops it ran unless its writer rolls them back (a `dense_patch` over Loro
    does; undo/redo and the SqlOnly authority do not). The dispatcher then
    judges what is STORED for every block the plan touched, and a broken
    shape is named in the plan's error (its tag, block and rule) and
    disclosed like a refusal. So a failed plan can leave a broken shape, but
    never a silent one. An op the simulator cannot apply is an `Err`, never
    an admission. Three writers are not judged, each for a reason: `Ingest`
    and `Sync` origins are foreign input (never refused), and the editor's
    keystroke channel lands every keystroke. NOT YET (Inc 10 part B): nothing
    discloses a broken shape these three writers leave — no reader reads a
    stored decision, so it stays broken with no signal until the read
    model's `error` column exists. The
    exemption is the CHANNEL, not a field: only
    `OperationEngine::commit_keystroke` takes it, and it has no operation
    name, so every write dispatched by name — an MCP `set_field` or
    `dense_patch`, a rule — is judged. In the frontend only the
    editor marks an `OperationIntent` as a keystroke. A driver that types
    into a live editor acts as the user, so its typing IS keystrokes and
    lands unjudged: MCP `type_text` and `insert_text` into a window, a test's
    user driver. Its structural gestures (Enter, Tab) are ordinary intents
    and are judged. The same source line written as
    `set_field("source_text")` by anyone is judged as the content and keyword
    writes it stands for. The web editor writes a block's `content`, never
    its source line (`OperationIntent::content_edit`), so its typing is
    text-only and is never refused. The one keystroke that can break a
    decision is an edit of the decision block's own task keyword in its title
    (a demotion, or a keyword its ruling keys do not match); it lands
    undisclosed (NOT YET disclosed: Inc 10 part B). Tagging a block
    `decision` by hand is refused unless the block already has the whole
    shape: a decision is made in one step (ruling D231.a), and the refusal
    names the route — one `dense_patch` batch that creates the question and
    its options (the `ask` command of Inc 9 becomes the route later). A plan
    is judged as the run dispatches it, its task-state writes classified.
    A judged write CLAIMS what its judgement shapes — each tagged root and
    that root's direct children, but no block the write itself creates — and
    is judged again under that claim, so a write with a disjoint admission
    claim cannot change the same decision between the judgement and the
    write (`RunningWrite`, `ClaimRef::nest`). Order then holds per footprint
    at nest time: a later write that does not overlap may run first and is
    judged against what it finds. A nest that would close a wait cycle is
    refused; a write that has run nothing is admitted again, at most three
    times, then fails by name and writes nothing. A write whose follow-up
    writes are known only after it ran — the category re-derivation of a
    move, the keyword repair of a split or join — claims the tagged blocks
    around its target and in its moved subtree BEFORE it runs, and a child
    of a root the write holds counts as held, so no follow-up needs a claim
    that could be refused after part of the write landed. Pinned by
    `crates/holon/tests/decision_shape_claims.rs`. A composition whose gate lacks a
    registered tag's validator fails its install guard. Pinned by
    `inv-shape-gate-refuses-illegal-writes` and, for the simulator itself,
    `inv-shape-sim-matches-authority` in the composed keystone, whose
    end-of-run reach floor fails a run of 8 or more cases, passing or not, in
    which a case carried a decision and the gate admitted no decision edit or the simulator was compared on
    none; a case that carries a decision draws a legal edit of it within its
    first steps.
18. **An op that decides reads the write authority, never the projection**
    (ADR 0036 D3). Guards, structural ops, planners and read-backs decide on
    what the authority holds: the `WriteAuthorityReads` seam
    (`crates/holon-core/src/traits.rs`) and the `*_authoritative` reads of
    `BlockDataSourceHelpers`. The projection lags the authority, so an op
    that reads it decides on an old tree: it refuses a legal write or admits
    an illegal one. A read that waits for the projection to catch up is not a
    substitute: it turns lag into a timeout. A block the authority does not
    hold is refused with the typed `BlockNotInWriteAuthority`. The
    structural ops, the `move_block` guard and the task-keyword read comply;
    pinned by `just projector-lag-lock`. NOT YET: the `SqlOperationProvider`
    planners (`block_to_page_plan`, `merge_blocks_plan`, `page_chain_plan`),
    the `OperationEngine` reads through `SqlUndoStateReader` (undo staleness,
    identity collision, task-keyword prior state, proposals) and the MCP
    `dense_patch` read-back still decide on the projection. The M5 plan
    lists each one and moves it before SqlOnly moves onto Loro.
19. **A delete is a record; deadness is derived** (ruling DELREC1650,
    [OPERATION_SURFACES.md](../Proposals/OPERATION_SURFACES.md) section 5).
    A delete writes a record: the root, the blocks visible under the root
    when the person decided, the actor. A block is dead only while a record
    covers it and it is still under that root; a block that arrives later
    stays alive, kept under the deleted root. Undo removes only its own
    record; block ids stay. The same rule holds on Loro, Turso and Org
    files. Ruled, not built.

## Conditions: how a degradation reaches the user (ADR 0035)

Every abnormal state a user must know about is a **condition**, and there is one
vocabulary for all of them
([`holon-conditions::condition_bus`](../../crates/holon-conditions/src/condition_bus.rs),
[`condition_profile`](../../crates/holon-conditions/src/condition_profile.rs)).

- **A condition is always local.** It describes this process, now. It is not a
  replica, so it has no base, never syncs, and is never persisted. Nothing
  re-raises it at boot; whatever is still true raises itself again.
- **Every condition is sticky, and names the moment it ends.** It is raised, it
  stays in effect, and a named all-clear removes it. There is no transient
  class: a transient emit is lost whenever it wins the race against the
  subscriber, and the emitters that race hardest (boot DI, the detached vault
  scan) are the ones whose failures matter most. A late subscriber is replayed
  the conditions already in effect.
- **The moment is typed, not prose.** `AllClear` names it: for example the
  next success of a `ClearingEvent`, a clean ingest, a remedy applied, an
  elapsed duration, or `UntilRestart`. The last is legal and disclosed: a
  condition true for the whole session should say so rather than vanish and look
  resolved.
- **How a condition is drawn is declared per kind, never per frontend.**
  `ConditionKind::profile()` is a total match giving severity, label, placement
  and the legal remedies, so a second frontend inherits them instead of
  re-deriving them. A frontend with no surface for the declared placement falls
  back to a toast and logs the substitution; it never drops the disclosure.
- **A remedy is an operation.** `RemedySlot::Retry` carries an `OpId` from a
  closed vocabulary, resolves to an `OperationIntent`, and travels the one
  dispatch path (ADR 0024) — which is also what lets the keystone drive a remedy
  with the existing driver.
- **Two combinations are unrepresentable,** enforced at compile time because
  every profile is a `const`: `Elapsed` on anything but `ConditionSeverity::Info`,
  and `Dismiss` where the all-clear is neither `RemedyApplied` nor `Elapsed`.
  Both hide a degradation that is still true, which invariant 14 already calls
  the failure mode this project ranks last.

`holon-conditions` carries this vocabulary on top of `holon-api`, and neither
crate may import a storage backend or a frontend toolkit — the
`api-storage-backend` and `api-frontend-dep` arch-lint rules. That is what keeps conditions usable in a configuration with
no Turso.

## Page identity: name-chains derive only through page ancestors

A page's identity — and the on-disk file it materializes to — is its
**name-chain**: the titles of its page ancestors walked to the vault root
(`Projects > Optimize RAG` → `Projects/Optimize RAG.org`). The chain is built
by walking parent links and taking each ancestor's title as a path segment.

**A name is a guess about identity, an id is a statement.** A file without
`#+ID:` takes the page that its name-chain names only when no other file on
disk claims that page: as its home in this session, by its `#+ID:`, or by its
recorded `file` row. Else it is refused (SHARED PAGE NAME). At boot such a file
waits until every other file is read, so the read order decides nothing. The
file on the page's recorded path is the page's file, also without its id line,
unless another file declares the page.

**One page has one recorded home.** The write that records a page for a file
takes the page away from each other `file` row, in one transaction. When a boot
still finds two such rows, the page is the one file that holds the bytes of its
own row. When no file or more than one does, or when files without any record
share the name, Holon reads none of them, writes the page to no file, and keeps
the page in the store. The notice names all these files. The user ends this with
the page's `#+ID:` line in the right file, with other names for the others, or
by deleting all of them. Then Holon writes the page to its own file again.

**Holon writes a page to its recorded home.** The title decides the path only
for a page that has no home yet or whose name-chain changes in Holon, so a page
whose file has another name than its title never gets a second file. A refused
file stays the home of its page, so the page waits and gets no second file. One
exception, for a page that has no home yet in this session: the refused file
declares another page, and the page that its row records is not shared. Then the
refused file is not the home of that page. Holon writes the page to the path of its
title when that path is free, and a file without an id can get the page.

**No file takes away a text that only Holon has.** Two reads can do that. When a
file other than the recorded one becomes the page's text and lacks a text of the
page, Holon writes the page as it has it to a conflict copy first, with a notice.
The store changes only when the copy is on disk. If that write fails, the file waits and the notice names the
write. When a file lost a block that was changed in Holon since the file's Base,
the block and its ancestors stay, the write-back puts them back in the file, and
a notice names the block. No conflict copy is made. A second delete without a
new change in Holon stands.

**Pages nest only under pages. A `:Page:`-tagged heading under a non-page
(plain) heading is refused at ingest** — a non-page ancestor contributes no
name-chain segment, so the page's identity and file path cannot be derived
through it. The refusal is topology-first and loud (it names the offending
non-page ancestor and tells the author to either tag that ancestor `:Page:` or
unnest the page), never a silent coercion to a plausible-but-colliding path and
never a fake data-loss message.

**This is a deliberate contract, not a limitation to be "fixed"** (Martin ruled
Option A, 2026-08-09; keep-the-refusal, for identity-model simplicity — the
earlier interim ruling 2026-07-13 in
`docs/Proposals/PageHierarchy-2026-07-13.md` is now ratified). A future change
must not silently legalize the topology; the refusal is pinned by
`non_page_ancestor_fails_loud` (`crates/holon-filesystem/src/sync_ports.rs`) and
by the controller-level `name_chain_error_propagation.rs`
(`crates/holon-orgmode/tests/`).

Refusal code sites: `DocumentManager::name_chain` and
`FileSyncController::authoritative_name_chain` (both in
`crates/holon-filesystem/src/`).

## Cell vs Mutable (the UI state cut)

- `Cell<T>`, keyed `(uri, field, type)` (the registry cache key is
  `(EntityUri, String, TypeId)`, `crates/holon-core/src/cell_registry.rs`):
  entity field state — has identity, an authority behind it, cross-consumer
  coherence. Coherence is guaranteed by the shared backing, not by
  cell-object identity — two consumers at different `T` get distinct `Cell`
  instances. `current()` reflects the
  *local authority replica* including uncommitted local ops; cross-device
  confirmation is invisible by design (CRDT).
- `Mutable<T>` on the ViewModel node: per-render-slot widget state (expanded,
  scroll, hover). Two same-id rows in different panes need independent state —
  never collapse these into a `(uri, field)` registry (FU-1 lesson).

## Navigation root vs caret (D97.a)

Two notions, deliberately separate:

- The **navigation root** is what a region shows. It lives in SQL
  (`navigation_history` → the `focus_roots` matview, read back through
  `QueryEngine::region_view_root`), survives a restart, and is what the
  breadcrumb, the focus chain and the positional `eq("level", 0)` →
  `page_title` render rule all read.
- The **caret** is `UiState::focused_block` — in-memory, per-window, the row
  that gets `is_focused = true` and therefore mounts the editor.

Every `navigation.focus`/`open_tab` into region `main` SEATS the caret inside
the new root — its first child by `sort_key`, or, for a childless root, that
root's `block:__virtual:<id>` creation affordance, which the first keystroke
births. It is never seated on the root itself, which renders through the
editor-less `page_title` variant and would leave the keyboard dead. Seating
applies to EVERY such navigation, not only the quick-open path, with one
exception: a childless read-only root offers no affordance and seats nothing.
`go_home` / `new_tab` land on the Home page (the `:home:` property of a root-layout child;
without one the `home-not-set` condition says why, with no fallback page) and
clear the caret, the cursor-only ops
(`back`/`forward`/`activate`/`close`/`focus_pin`) seat nothing, and a non-`main`
region seats nothing — a right-sidebar pin must not steal the caret out of the
page the user is typing in.

Because the caret is pre-seated, "the focused id changed" is no longer a proxy
for "the user moved the caret": clicking the row the seat already chose changes
nothing. Readers that need the user's own intent take
[`CaretPlacement::UserPlacement`] and its counter instead.

## Offline (future) — where it plugs in

Command sourcing is *intentional early design*, not dead code. When offline
lands, the upstream intent channel (Replication §7) **becomes** the durable
command log; `id_mappings` is the `OwnForeign(map)` ID capability of
Replication §2. What we keep warm today are the hard-to-retrofit invariants:
serializable ops with provenance, inverse ops, anchored (not offset) positions.
One more is needed and not built: client-minted operation IDs.
A delete record (invariant 19) makes the result independent of merge order,
so a delete made offline needs no replay check; `based_on` (an Observation,
BASEDON1650) is the early ask while the person is present.
