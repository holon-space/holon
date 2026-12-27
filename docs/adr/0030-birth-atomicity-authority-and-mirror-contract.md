# ADR 0030 — Birth atomicity: transitions fire in the authority; mirrors converge under their own contract

**Superseded in part by [ADR 0038](0038-file-sync-core.md):** the file write-back named here is replaced; a page file is written by an exchange with a slot, not by a rename over it, and the records of the file sync say which file holds a page.

Date: 2026-08-08. Status: accepted (Martin, after senior-review with codebase validation;
amended same day per an independent second review that verified every cited mechanism
against the code — amendments corrected claims of fact and scope, no Decision reversed).
Companion to ADR 0029 (identity minting) and ADR 0031 (the Holon-native transition
catalog, which records the ratified D7 decision — this ADR's contract is designed to
fold into that catalog).
Direction: [Vision-PetriNetCoordination.md](../Architecture/Vision-PetriNetCoordination.md)
(direction, not a decision). A birth is an effectful transition: a change here
should keep it on the dispatcher path, never on the pure fast path.

## Problem

Entities have repeatedly been observable in states that satisfy no writer's intent:
nodes persisted without ids ("half-born", withheld with their subtrees forever), rows
durable but unaddressable (mounts), 15-byte org files crashing readers, a create()
that errs after its node is written. The 2026-08-06 ruling closed *observation*
atomicity within one Loro doc (Layer-2 per-doc RwLock + WriteTxn) but deliberately
did not cover *birth* atomicity: a creation ending half-done across steps, stores
(Loro + SQL + junctions + files), and crashes. Prior analysis framed cross-store
births as needing saga machinery (durable intent + reaper). That framing conflated
two different things.

## Decision

**D1 — A birth is a Petri-net transition, and it fires atomically in exactly one
authority store.** A transition either fires — guard satisfied, output marking
produced — or it does not; there is no half-fired transition. Concretely: the birth
contract (every required facet: id, content, marks, order, tags, …) is the
transition's guard, validated in full BEFORE any write; the firing is one write
transaction in the entity's authority store. Creates are total, or they are refused
with zero side effects. This is one instance of the general rule that user-intent
operations are PN transitions; the enforcement point is the reification machinery of
ADR 0031 (macros generate guard-then-fire, so an author cannot write a partial birth by
accident). The dispatcher evaluates a declared guard before the operation fires
(`enforce_guard`), but `create` declares none, so the create arms carry the contract
manually.

Two qualifications. (i) "Zero side effects" is enforced by the firing transaction's
rollback; any step that writes OUTSIDE that transaction is part of the firing and must
move inside it or be independently harmless. The two known violations are REMEDIATED
(see Enforcement → Order-mint atomicity): the order-mint rebalance no longer writes at
all, and one placement is now one transaction. (ii) Guard evaluation and firing
are atomic only under the one-consolidator-per-vault serialization (Model.md Layer 2);
the guard's reads (sibling scan, holder recognition) are valid at fire time by that
assumption, not by isolation. Deferred-FK validation at commit with rollback is a
blessed guard mechanism — "total or refused" is delivered by the transaction, not by
literal guard-before-write, and that is exactly why pre-transaction writes violate D1.

Scope: D1 binds locally-initiated firings. Sync-delivered markings (iroh/HTTPS) are
trusted verbatim — the guard ran (if at all) at the origin peer; cross-version
contract drift on synced births is an open question of the sharing contract, not of
this ADR.

**D2 — Mirroring is orthogonal to birth.** A creation needs to be observed only in
the authority. Propagation to other representations (SQL projections in Loro mode,
org files, matviews) is the mirroring layer's concern; a mirroring failure is a
mirroring defect, never a violation of the birth transition's contract. There is no
cross-store birth saga: mirrors are (for store-owned facets — see D5) re-derivable
from the authority, so **re-projection is the repair mechanism** — with one scoping
rule and one disclosure. Scoping: for org files, a divergence is by DEFAULT inbound
intent (the Layer-1 replica contract, Model.md — `on_file_changed` 3-way-merges the
diverged file INTO the store), not damage; repair-by-re-derivation applies only where
an ownership proof shows the divergence is not user intent (the store-wins /
`doc_home` proof machinery) or where the mirror is a declared one-way sink.
Disclosure: for SQL, `LoroProjection` compares all Loro blocks with the SQL rows and
writes the difference on the first pass of a session, and again when it cannot use the
list of changed blocks (for example after a failed write); no periodic check looks for
a divergence. For files, the general
divergence-detect-and-re-project loop is UNBUILT today; what exists is forward
propagation (`on_block_changed`), missing-file materialization
(`materialize_page_identity_file`), and single-purpose healers. The
authority remains the durable record of what must exist; no per-birth intent log is
needed.

**D3 — The mirroring contract.** Two guarantees keep half-born states from
re-entering through the mirror door:

1. **Per-authority-commit atomic application.** A mirror may lag; it must never show
   a between-commit state. Turso IVM's per-transaction deltas already give this for
   SQL-fed views. File mirrors have no transactions, so file write-back MUST use
   atomic replacement (write temp, rename) — see Enforcement; an in-place write that
   can tear is a contract violation, and a torn file is worse than a stale one
   because org files are also an ingest source: a torn mirror re-ingested becomes
   authority corruption. This clause covers every non-transactional durable mirror,
   not only org files. Known inventory today: org write-back (`fs_port.rs` —
   satisfied, see Enforcement), the merge bases in `.holon/bases/`
   (`base_sidecar.rs` — satisfied through the same port; torn bases feed the 3-way
   diff exactly as torn org files feed ingest), share snapshots and roster sidecars (audited —
   already tmp+fsync+rename), the content-hash / `doc_home` persistence. Anything writing a durable derived artifact is in scope by
   default; exemptions must be argued, not assumed. (The Loro snapshot writer already
   complies: `LoroDocumentStore::save_all` writes it with `write_durable_blocking`.)
2. **Divergence is disclosed and repaired by re-derivation, never persisted
   silently.** The existing store-wins stance and the file-sync ownership-proof
   machinery are instances of this.

**D4 — Two-authority births order their firings leak-safely.** Where one birth
touches two authorities (identity mint in SQL per ADR 0029, then structure in the
block authority), the crash window between the firings must leak in the harmless
direction: **mint first**. Today the mint executor persists nothing (recognition is
a read plus a pure decision, `IdentityMinting::mint` in `sql_operation_provider.rs`; unique-random is pure
generation), so the window currently leaks nothing at all; the ordering rule exists
so that if minting ever becomes a durable registration, the leak stays a harmless
unused id. Same-title convergence is carried by derived-id determinism plus
recognition (`recognize_derived_id`, called by `SqlOperationProvider::recognize_create`
before the write), NOT by mint-side reservation — the mint arbitrates nothing. A create
whose title differs from the title of the row at its id is refused before the INSERT; a
create with the same title lands through `ON CONFLICT`. The Loro arm settles by CRDT merge. The current create paths already
order this way (`SqlOperationProvider::create_row` mints before its transaction;
`create_page_from_link` and `convert_block_to_page` take their page ids from the
read-only planners `page_chain_plan` and `block_to_page_plan`; template instantiation
pre-mints all node ids, `template_instantiation.rs`); the Loro arm takes only pre-minted ids, enforced by
the ADR 0029 lint rather than code shape. The reverse leak — structure without
minted identity — is a defect, and reordering that way is forbidden.

**D5 — Authority is per (entity type, mode, facet); the declaration is owed, not yet
written.** Not per type alone:
the block authority flips between Loro and SQL by mode, and — decisively — org
files carry facets that the user writes in the file (file-level property
drawers, non-Holon drawer keys, preserved verbatim per
`file_level_property_drawer.rs`). For those facets the FILE is the authority. The
store holds a copy that ingest takes from the file, because write-back renders the
stored page and a drawer without a copy would be deleted. Consequently repair-by-re-derivation (D2/D3.2) is scoped:
it may regenerate only store-owned facets and must preserve file-authoritative
ones. A "mirror" is a mirror only facet-wise; blind full-file regeneration from the
store is a data-loss bug, not a repair. Today the split exists only as
parser/renderer behavior (`file_drawer` and `is_hidden_drawer_key` in
`holon-org-format/src/models.rs` — no registry answers "who
owns this facet"), so repair-by-re-derivation for file mirrors is BLOCKED on reifying
this declaration (target: the ADR 0031 catalog — whether it folds in there is ADR 0031's
deferred-open ruling P4). Until then, no automated file repair beyond the existing
proof-gated paths may land.

## Enforcement

- **Guard-then-fire:** the ADR 0031 macros; while `create` declares no guard, the create arms validate
  the full birth contract before the first write (the marks F3 fix is the
  pattern). Keystone invariant target: no observer ever sees an entity that fails
  its type's birth contract.
- **Fault-injection PBT:** inject failures between mint and create, and between
  authority commit and mirror application; the only observable end states are
  "never existed" and "fully born (mirrors eventually converged)". This is the
  checkable form of "no permanent loss". It additionally requires an ordering
  guarantee D3 does not yet state: a mirror application must not become durable
  before the authority commit it derives from is durable. For the blocks of the global
  and the layout document and for typed entity rows the code keeps it:
  `LoroProjection::apply_ops` and `project_entity_rows` call
  `LoroDocumentStore::save_all` (update log or snapshot) before they write SQL, and org
  write-back renders from the SQL rows. The blocks of a share (`ShareProjection`) have
  no such ordering. Where it does not hold, a crash can yield a third end
  state — the birth reborn from the org mirror via boot ingest, carrying only
  file-representable facets, with store-only facets silently gone — which the PBT
  must either forbid (once the ordering lands) or classify as the disclosed
  file-rescue outcome, never pass silently. Note the saga rejection leans on this:
  the intent log is redundant with the authority only when the authority is the
  first thing to become durable.
- **Atomic file replacement:** SATISFIED for every write through the port.
  `FileSystem::write` now *contracts* atomic replacement and both adapters
  implement it: `RealFileSystem` via `write_atomic_blocking` in `fs_port.rs` (sibling
  temp, target permissions carried over, rename over the target, temp dropped on
  failure), the in-memory double via the same two steps with an injectable
  commit-boundary failure. Every port caller inherits it, among them the merge bases
  (`base_sidecar.rs`) and image materialization. Org write-back and ingest
  normalization (`file_sync_controller.rs`) use the port's conditional forms
  `write_if_unchanged`, `write_new` and `write_swapping`, which also put a whole file
  in place in one step. The temp is invisible to ingest on two independent
  counts (dot-prefixed → the `hidden(true)` walk skips it; non-`.org` → every
  org-relevance filter tests the extension), and a backend that pairs both
  rename sides now reads a from-outside-org-space rename as a `Create`, never as
  a document re-home.
  No `fsync` precedes the rename: on macOS that means `F_FULLFSYNC` on every
  write-back, and surviving power loss with the *newest* mirror bytes is not
  owed for an artifact re-derivable from the authority — what is owed (no reader
  ever sees an interior) comes from the rename alone.
  V5 discharged by inspection while auditing the callers: `SharedSnapshotStore`
  already writes every artifact it owns (snapshot, peers roster, port,
  generation) as tmp → `fsync` → rename. The write-outruns-authority
  ORDERING above is a separate matter — atomic application says nothing about *when* the mirror
  becomes durable relative to its authority commit.
- **Mint ordering:** already satisfied; guarded by the existing identity tests.
- **Order-mint atomicity:** SATISFIED for the SQL block authority. Minting a
  position is now a pure decision — `OrderKeyMinting::new_child_anchor` returns a
  `MintedPosition` (`holon-core/src/block_ordering.rs`): the `sort_key` plus the
  sibling re-keys the key is expressed against. Both halves travel to the write
  that consumes them and the SQL writer lifts the re-keys into the SAME
  transaction as the create, the batch, or the placement
  (`SqlOperationProvider::{create_row, place_row, apply_position}` and the batch
  `BatchOp.position`, `crates/holon/src/core/sql_operation_provider.rs`).
  Placement is one transaction over `parent_id`, `sort_key` and the re-keys, so a
  mid-failure can no longer leave a block re-parented under a key from its old
  parent's sequence.

  **Amendment (2026-08-09, Ruling B — typed re-key channel).** The re-keys
  originally travelled as the `_order_rekeys` *operation-control param*, packed
  into the caller-supplied `StorageEntity` by `MintedPosition::into_params` and
  read back by `SqlOperationProvider::order_rekey_statements`. Because the SQL
  writer INTERPRETED that map key, a peer- or MCP-supplied `_order_rekeys`
  property was a latent "rewrite any row's `sort_key`" primitive, defended only
  by filters at every data→params boundary (MCP, the Loro→SQL projection ×3,
  `BlockWriteField::parse`). Those filters compensated for a channel that should
  never have existed. The re-keys are now a TYPED field: `MintedPosition` travels
  whole (`into_parts`) to `create_row` / `place_row`, and per-op through
  `BatchOp { position: Option<MintedPosition> }`; no map codec exists. A data
  key literally named `_order_rekeys` is now inert — the writer never reads it, so
  it cannot reach the re-key channel (parse-don't-validate: the illegal state is
  unrepresentable). `prove_rekeys_are_siblings` survives as the in-process
  backstop against a MINTING bug and is called on `position.rekeys()` in all
  three typed sinks. The boundary filters and `is_operation_control_param` are
  KEPT unchanged as defense-in-depth (they no longer guard the *sole* protection).
  The Loro→SQL projection builds every `BatchOp` with `position: None` — it never
  mints re-keys — so an untrusted peer's `_order_rekeys` property is structurally
  unable to become a re-key, not merely filtered.

  The type still enforces both-halves-or-neither: `MintedPosition` is not `Clone`
  and its `sort_key` is reachable only by consuming it via `into_parts`, so a
  caller cannot spend the key and drop the re-keys.
  Regression tests (`sql_block_operations.rs`):
  `a_refused_create_leaves_no_sibling_rekey_behind` (red before: the re-keyed
  sibling read back `"7F80"` where the untouched keyspace says `"A0"`) and
  `a_refused_placement_leaves_neither_half_of_the_move_behind` (red before: the
  block sat under the NEW parent after the placement was refused); the typed
  channel is proven inert to a params-map `_order_rekeys` by
  `a_params_map_order_rekeys_key_is_inert_at_the_writer`, and the peer-projection
  path by the consolidator test naming a victim block.

## Consequences

- Non-block entities and table-displayed rows get birth atomicity for free: a SQL
  row born in one INSERT inside one transaction is a tier-complete firing; the rule
  writers must keep is "never split one logical birth across transactions".
- The saga/intent-log family is dropped entirely; crash recovery for mirrors is
  re-projection — which exists today as forward propagation, boot ingest and the
  comparison of Loro with SQL at the start of a session; a divergence-triggered repair
  loop for files is a named residual, not current code. The
  machinery that does exist is already load-bearing.
- The share-mount half-born case reclassifies as authority ambiguity: the on-disk
  marker (a mirror artifact) was treated as authoritative for mount existence while
  the registration was not. Its fix is a D5 declaration (which side owns mount
  existence), not new birth machinery.
- The E-style "born invisible, flip visible" mechanism is not adopted. It returns
  only if a genuinely multi-step birth within one authority ever appears; none is
  known.
- The descendant-withholding exclusion for projection readers stays safe: under D1
  there is nothing half-born to filter. Forward-looking only: vaults that caught the
  pre-lock window can still hold permanently withheld half-born subtrees; the
  authority-routed load-time backstop (1B′) remains unbuilt and is this ADR's named
  legacy residual.

## Open questions

- RESOLVED by ADR 0031: the per-type birth contracts live in the Holon-native
  transition catalog, which also brings the macro enforcement. This ADR is enforced
  manually while `create` declares no guard there.
- Ingest currently records file ownership AFTER accepting a file
  (`FileSyncController::note_doc_home`) and gates on echo-suppression/hash, an
  empty file, a refusal by the format adapter and an id that another file claims
  (`IngestOutcome`, `AdapterRefusal`) — with
  D3.1's atomic writes this is acceptable (nothing torn can come from our writer;
  what remains on disk is user intent by definition), but the ownership-before-
  ingest question stays open alongside the reunification residual (#34).
- Facet-level authority declarations (D5) exist today as code behavior, not as a
  readable registry; whether to reify them into the ADR 0031 catalog is open — carried
  there as ruling P4, deferred.
- Validations owed (from the second review): V1, V2 and V4 — DONE, see the
  validation log below; V3 — DONE, see the validation log below; V5 atomicity
  audit of `SharedSnapshotStore` and roster sidecar writes — DONE, all four
  artifacts already write tmp → `fsync` → rename.

## Validation log

**V1 — is there a full boot-time Loro→SQL re-projection? Answer: YES, for block rows.**

Evidence (`LoroProjection::project_pass` in
`crates/holon-loro/src/loro_sync_controller.rs`). Until `seeded` is set, a pass takes
the full walk: it reads all blocks of the global and the layout document, reads the SQL
rows, and writes the difference. Later passes read only the changed blocks, and fall
back to the full walk when that is not safe (for example an unsettled read or a very
large batch). A failed write clears `seeded`, so the next pass is a full walk again.
`start_gated` fires one wake, and `run_loop` repeats a pass that did not converge a bounded number of times,
then raises a visible condition.

Consequence: a block row that is missing or wrong in SQL is repaired at the next boot.
A surplus row is not always removed: an unsettled read withholds deletes, and until the
projection is armed only rows of blocks that Loro tombstoned are deleted. So a row that
reached SQL and not Loro can stay (the D3 ordering hole). The rows of a loaded share are left to the projection of that share. Typed entity rows are not compared.

**V2 — is the mirror-outruns-authority window real? Answer: not for the blocks of the
global and the layout document and not for typed entity rows; for the blocks of a share
it is.**

Evidence. `LoroProjection::apply_ops` awaits `LoroDocumentStore::save_all` before it
hands the batch to the SQL writer. Org write-back is driven by the `block` matview feed
and renders through `CacheBlockReader`, which reads SQL. `project_entity_rows` reads
the typed entity rows, awaits the same save and then writes them. A share has one worker that saves
its snapshot and another that writes its SQL rows, and neither waits for the other.

Consequence: for the blocks of the global and the layout document, their org files and
typed entity rows, the window is closed by construction. The operation itself does not save: a crash between the Loro commit and the next projection
pass loses the change in the authority and in the mirrors together.

**V3 — crash-injection over the order re-key mid-loop. Answer: MIS-ORDERING, not a
benign later re-key — but only for some keyspaces, which is worse than either horn
of the question.**

Evidence (`crates/holon/src/core/sql_block_operations.rs`, two tests). The writer
applied its per-row `set_field("sort_key")` calls in sibling order, so the durable
residue of a crash is exactly a PREFIX of the plan; both tests replay prefixes
directly.

- `a_partially_applied_rekey_misorders_siblings` — siblings `alpha "7080"`,
  `beta "7080"` (the tie that fires the re-key), `gamma "7180"`. `gen_n_keys`
  spreads its output around the middle of the space, so the new keys land ABOVE
  these. ONE applied re-key (`alpha`) is enough: the parent reads back
  `beta, gamma, alpha`.
- `a_partially_applied_rekey_over_unkeyed_siblings_keeps_the_order` — the common
  shape (`"A0"`/`"A1"`, the unkeyed sentinels, which sort ABOVE every minted key)
  survives every prefix with its order intact.

So the cost is not "eventual re-key fixes it": a crash can leave the vault durably
mis-ordered, and whether it does depends on where the existing keys sit relative to
the generator's output — not on anything the writer controls or can test for. That
is the argument for folding the re-key into the firing transaction rather than
merely making the loop restartable, and it retires "partial application degrades
benignly" as a defence for any future keyspace rewrite.

**V4 — do trust-gate proposal blocks leak into org write-back? Answer: YES, they
did — fixed in increment A0 (commit `d4657d26`).**

Evidence. Proposals are ordinary blocks recorded under `block:proposals`
(`coerce_to_proposal` and `ensure_proposals_root` in
`crates/holon/src/api/operation_engine.rs`). A proposal block is parentless, so it
homed `DocHome::Unresolved` and routed the authoritative bulk re-render: one
proposal write re-rendered the whole vault.

Fix: `route_homed_block` (`crates/holon-orgmode/src/di.rs`) drops
proposal blocks — `is_proposal_block` on the properties, `is_proposals_place` on
the id/parent pair — BEFORE the `DocHome` match can pick `Recover` and arm the
bulk pass. Rung `proposal_writes_do_not_amplify`, red at base (one proposal write
wrote 6 vault files), green after.

A proposal DELETION arms no bulk pass either: its chain reaches the root with no page,
so its home is `DocHome::Untracked`, and `route_remove` routes nothing for that home.

## Alternatives rejected

- **Cross-store birth as an explicit PN subnet** (durable intent place + reaper
  transitions): modeled propagation inside the birth, coupling the PN contract to
  mirroring failures that re-projection already repairs; a full intent log
  duplicates what the authority already durably records. Rejected by Martin
  2026-08-08: creation needs observing only in the authority.
- **Read-side filtering per reader** ("settled reads"): N readers × M types of
  silent withholding; already rejected 2026-08-06 for tree readers.
- **Two-phase visibility as the general mechanism** (E): solves multi-step births
  that D1 makes non-existent; kept only as a future option.
- **Count-on-mirror birth checks** (verify the mirror before declaring born):
  inverts D2 and makes birth latency depend on projection lag.
