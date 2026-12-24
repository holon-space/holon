# ADR 0012: The reference-model capability contract

**Status:** Accepted (2026-06-11; documents architecture that is implemented and load-bearing)
**Deciders:** Martin
**Context:** The PBT reference model is the executable behavioral spec of Holon —
caret conventions, commit-point semantics, sibling-order authority, focus
observability. Until now its contract surface (the capability traits in
`crates/holon-pbt-core/src/capabilities.rs`) was documented only in doc-comments
and session memory ("folklore"), despite being the layer ADR 0007 and ADR 0009
build on.
**Relates to:** ADR 0007 (Wiring manifest), ADR 0009 (component-subset PBTs and
bisection), ADR 0010 (in-memory focus authority), ADR 0005 (children as ordered
list). How-to companion: `docs/Testing/PbtSlicing.md`.

## Problem

Holon runs one reference model against many systems-under-test: the wide
headless E2E SUT (Turso + Loro + Org + reactive ViewModel), the SqlOnly
variant, the windowed GPUI runner, the TUI runner, and narrow component slices
(pure in-memory editor, Loro-backend-only, org-ordering-only). Three forces
collide:

1. **One model, many wirings.** A transition like `SplitBlock` must apply to a
   pure in-memory slice (microseconds) and to a real GPUI window (click, `home`,
   N×`right`, `Enter`) without duplicating its reference-side logic. An
   invariant like `inv-blocks-match-ref/loro` must run when Loro is wired and
   *visibly skip* — not silently pass — when it is not.

2. **Monolithic traits don't scale.** The pre-capability design was one
   `ReferenceState` and one `Sut` god-object. Every narrow slice either
   duplicated the scaffolding or joined the monolith and paid seconds per case.
   Gating by trait bounds on one giant SUT type "scales poorly past a handful
   of capabilities" (ADR 0007's own diagnosis).

3. **The contracts are the bugs.** Multi-day debugging sessions in this repo
   repeatedly bottomed out not in product code but in an *unstated convention
   of the reference model*: where the caret sits after a split, whether a blur
   commits pending editor text, whether sibling order is compared against
   `sort_key` or insertion sequence, whether "no focus" means "no engine".
   Each of these is now encoded in a specific trait method with a specific
   doc-comment — but nothing above the code level says so.

ADR 0007 defined *which adapters a run wires*; ADR 0009 defined *how subsets
form a bisection lattice*. Neither defined the layer both stand on: the typed
contract between the reference model, the transitions, the invariants, and the
concrete SUTs. This ADR documents that layer.

## Decision

### 1. Capability traits are the contract surface

`crates/holon-pbt-core/src/capabilities.rs` defines the traits and
their supporting value types. The tables below name the core traits, not every
trait of the file. They split along two axes:

- **Side**: `Ref*` traits are queries/mutations of the *reference model*
  (pure, synchronous); `Sut*` traits are observations/drives of the *system
  under test* (mostly `async fn`; `#[capmap_adapter]` boxes the futures so that a
  `CapMap` can host the trait).
- **Access mode**: read traits (`RefBlockTree`, `RefEditorMirror`, `RefFocus`,
  …) are separated from write traits (`RefBlockTreeMut: RefBlockTree`, …), so
  invariants — which only read — never carry write bounds.

The reference side (capabilities.rs):

| Cluster | Traits | Owns |
|---|---|---|
| Block tree | `RefBlockTree`, `RefBlockTreeMut` | structure, content, sibling order, layout/seed/page predicates |
| Editor mirror | `RefEditorMirror`, `RefEditorMirrorMut` | active editor text + caret |
| Focus | `RefFocus`, `RefFocusMut`, `RefFocusRoots`, `RefGlobalFocus` | per-region nav focus, focus roots, engine-global focus |
| Lifecycle | `RefLifecycle` | `app_started`, `enable_loro`, `renders_block_interactively`, Markov history |
| Peers | `RefPeers`, `RefPeersMut` | modeled peer-Loro replicas |
| Layout/render | `RefLayout`, `RefViewSelection` | layout-block sets, render-expr metadata, visible columns |
| Watches / tasks / backend | `RefWatch`, `RefTaskState`, `RefBackend` | expected watch rows, task states, typed `Block` snapshots |

The SUT side mirrors it per *observable component*, not per invariant
(`docs/Testing/PbtSlicing.md` §2's load-bearing rule: "caps correspond to
abstracted system COMPONENTS, never to individual invariants"):

| Cluster | Traits | Component observed/driven |
|---|---|---|
| Tree/editor/focus writes | `SutBlockTreeWrite`, `SutEditorMirrorWrite`, `SutFocusWrite` | the structural, editing and focus transitions |
| Editor reads | `SutEditorMirrorRead` | live editor text (headless: the buffer of `HeadlessEditorMirror`) + tracked caret |
| Quiescence | `SutQuiesce` | wait until the app is quiet (`LiveMcp`; the composed runner settles outside the capability, §5.2) |
| Storage projections | `SutSqlProjection`, `SutBackend`, `SutLoroLog`, `SutLoroTaskState`, `SutOrgRender`, `SutOrgRead` | Turso matview/base table, CDC `LiveData` mirrors, Loro tree, org files on disk |
| Loro peers | `SutLoro` | real LoroDoc import/export peers |
| ViewModel / renderer / geometry | `SutViewSelection`, `SutRenderer`, `SutLayout` | ReactiveEngine VM, widget tree (`WidgetSnapshot`), window geometry (`RenderedElement`) |
| Driver / lifecycle / misc | `SutDriver`, `SutAppLifecycle`, `SutErrorLog`, `SutWatch` | input synthesis, app start/restart, error logs, watch rows |

Two mechanisms keep dispatch ergonomic without re-monolithizing:

- The transition enum (`transition_dispatch.rs`) is generic over a concrete `S`
  (no `dyn`), bound on the union of the variants' capabilities. This lets each
  transition's impl narrow to fine-grained capability bounds while the enum still
  dispatches uniformly.
- The composed runner hosts the SUT capabilities on one `CapMap`
  (`crates/holon-pbt-core/src/composition.rs`, ADR 0019), so there is no wide SUT
  type.

`SutTransitionTarget: SutBlockTreeWrite + SutEditorMirrorWrite + SutFocusWrite +
SutQuiesce`, with a blanket impl, bundles the three write capabilities and `SutQuiesce`;
no transition binds on it.

### 2. Transitions and invariants *declare required* capabilities

The binding points live in `crates/holon-pbt-core/src/lib.rs`:

- `TransitionFactory<Ref>` — generator: `weighted_generator(&Ref)`
  returns `Validated<(weight, strategy), Reason>` (a rejected variant reports
  *why*), plus `required_wiring() -> RequiredWiring` (default
  `Any`) for the structural manifest gate.
- `TransitionRef<Ref>` — `preconditions` + `apply_to_ref`, generic over
  `Ref` only and **independent of any SUT type**, so S-less contexts (the
  proptest state-machine driver, generators) can run reference logic alone.
- `TransitionImpl<Ref, Sut: ?Sized>` — `apply_to_sut`. The `Sut` bound
  is *where a transition declares which SUT capabilities it needs*.

Example (`crates/holon-integration-tests/src/pbt/transitions/split_block.rs`):
`SplitBlock` implements `TransitionFactory<R>` for any
`R: RefBlockTree + RefEditorMirror + RefLifecycle + RefReadOnlyHomes`,
`TransitionRef<R>` for any `R: RefBlockTree + RefBlockTreeMut + RefFocusMut +
RefEditorMirrorMut + RefFocus + RefLifecycle + RefReadOnlyHomes`, and, through
`cap_transition!`, `TransitionImpl<R, S>` for any `S: SutBlockTreeWrite`. The same
macro feeds `required_caps()`, so the bound and the alphabet gate name one
capability. The *physical* path (focus the editor → `home` + N×`right` → `Enter`)
is one provider of that capability, `KeystrokeBlockTreeWriter` (`op_write_cap.rs`).

Invariants do the same. `Invariant<R, S>`
(`crates/holon-pbt-core/src/invariant.rs`) is deliberately bare —
`id()` + `async check(&R, &S) -> InvariantResult` — and **capability bounds go
on each impl block**, not on the trait, so one registry holds heterogeneous
requirements. E.g. `InvLiveChildrenMatchRef` is
`impl<R: RefBlockTree, S: SutSqlProjection + SutLoroLog> Invariant<R, S>`
(`invariants/bodies/live_children_match_ref.rs`).

### 3. Concrete models *provide* capabilities via blanket forwarding impls

- `crates/holon-integration-tests/src/pbt/ref_caps/` — the impls of the `Ref*`
  traits on the wide `ReferenceState`. They are adapters: "every method delegates to
  an existing `ReferenceState` field or method" (module header).
- The SUT side is a set of components (for example `HeadlessFrontendComponent`,
  `LoroBackendComponent`, `GpuiWindowComponent`). Each component inserts the
  capabilities that it provides into the `CapMap`. Access to a capability that is
  not in the map *panics loud* (`CapMap::expect`); the gates of §4 keep such
  transitions and invariants out of the run first.
- Pure slices implement only the traits they have state for; defaults encode
  the degenerate answer (`is_source_block` → `false`,
  `open_active_editor` → no-op for editor-less refs). The `Sut` of such a slice is
  a plain product struct of capability impls (`PbtSlicing.md` §4).

Capability methods deliberately do **not** take `ref_state`: the SUT keeps any
ref→SUT translation (e.g. synthetic-doc-URI → real UUID `doc_uri_map`) in
interior state (capabilities.rs, `SutDriver::resolve_ref_block_id`).

### 4. Eligibility = compiler × manifest × registry; bisection derives from the lattice

Three independent gates, each visible:

1. **Compile-time**: a transition or invariant simply cannot be instantiated
   against a slice missing its capability bounds. The compiler computes the
   slice's alphabet. A `CapMap` implements every hosted capability trait, so for
   a composed SUT the same requirement is checked at run time:
   `TransitionFactory::required_caps` against the capabilities in the map.
2. **Manifest (ADR 0007)**: `Wiring` (`wiring.rs`) declares provided
   storage/sync/actor adapters; `RequiredWiring` (`wiring.rs`, with
   disjunction via `AnyStorageOf`/`AnyOf`) declares needs. *Necessary, not
   sufficient* — `weighted_generator` still gates dynamically.
   `Wiring::validate()` (`wiring.rs`) enforces the validity
   rules; `blessed_manifests()` pins the four CI sets.
3. **Registry**: the composed catalog
   (`crates/holon-integration-tests/src/pbt/composed/catalog.rs`) lists the
   invariants. Each one carries a `RunMode` and declares `Needs`: the capabilities
   that must be present on the reference, and present or absent on the SUT.
   `run_selected` (`composition.rs`) dispatches the invariants whose `Needs` hold
   and lists the others as deselected.

`ComponentSet` (`component_set.rs`) = `Wiring` + toggleable observable
projections (`ViewModel`, `EditorState`). Its `valid_children()` /
`valid_parents_within()` define the bisection lattice;
`bisect_downward` / `bisect_upward` / `bisect` (`bisect.rs`) walk it and
report `DownwardMinimal` / `UpwardMinimal` / `NotReproduced` honestly
(absent-component bugs invert the direction — ADR 0009 §3). The `Stepper` seam
(`stepper.rs`) plus `ReplayMode::SkipGated` (`stepper.rs`) make a
recorded concrete sequence replayable across lattice nodes, with gated-out
transitions becoming `StepOutcome::SkippedByGating` instead of desyncs.

`CachingProxy<'a, S>` (`caching_proxy.rs`) is a per-tick read view: it
implements read-side `Sut*` traits over a borrowed SUT and memoizes the
expensive component snapshots (`rendered_elements`, `live_block_snapshot`,
`frontend_root_vm`, `all_block_ids`, …) so that the invariant bodies of one
tick share one observation instead of re-querying. It drains the ViewModel
emissions once, at construction (`cached_with_drain`): draining inside a tick would
let two invariants see different generations. The composed runner does not
build it: `run_selected` passes the `CapMap` to the bodies directly.

### 5. The key behavioral contracts (formerly folklore)

These are the contracts whose violation has historically cost multi-day
debugging sessions. They are now *part of the capability surface* — each is a
trait method (or shared helper) with the convention in its doc-comment. This
section makes them citable.

#### 5.1 Editor-mirror caret conventions

- **After split: focus and active editor move to the LOWER block, which holds
  the tail text, at content offset 0.** For a position above 0 this is the new
  block. At position 0 the split block keeps its id and its text, and the new
  block is the empty one above it.
  `RefFocusMut::open_active_editor` (capabilities.rs): "`split_block`
  returns the freshly-created block as the focus target at position 0 (op
  response, applied in-process)" per ADR 0010 — so a *subsequent* Enter splits
  the lower block, not the prior `FocusEditableText` target. The ref-side apply
  (`split_block.rs::split_block_apply_to_ref`) sets both
  `set_focus(..)` and `open_active_editor(focus_target, new_content, caret)`, where
  `caret` is the surface length minus the content length (the task keyword, for a
  block without markup); leaving
  `active_editor` stale was the root of the settled-consistent
  `inv-blocks-match-ref` content-divergence family.
- **After join: caret sits at the join boundary.**
  `RefBlockTreeMut::join_block` returns "the cursor position of the join point
  in the merged block's content" (capabilities.rs). The prod mirror
  adopts the same seed, which the focus change of the operation armed ("split → 0, join → boundary",
  `crates/holon-frontend/src/headless_editor_mirror.rs`).
- **Click seeds the caret to end-of-text — unless that block has
  global focus or its editor is already active, in which case the click is a no-op
  on the caret.**
  `model_chord_click_focus`
  (`crates/holon-integration-tests/src/pbt/transitions/mod.rs`): early
  return when the block has global focus or its editor is active; otherwise
  `set_focus`, then `open_active_editor(id, content, content.len())`, where
  `content` is the editor surface text. It commits nothing (§5.2). Production
  equivalent:
  `HeadlessEditorMirror::seed_for_click`
  (`headless_editor_mirror.rs`) — a click *overrides* any armed
  op-followup seed, "just like a real mouse click re-places a GPUI caret".
- **Split positions are byte offsets and MUST sit on a char boundary.** Prod
  positions come from an editor caret (always boundary-aligned); the
  generator enumerates `char_indices`, and a mid-codepoint byte (possible only
  via hand-edited captures) must *reject in preconditions*, not panic
  (`split_block.rs`).
- **Caret/live-text are observable-or-disclosed.** `SutEditorMirrorRead`
  (capabilities.rs) distinguishes `Err(reason)` = "caret unobservable
  in this SUT/driver medium" (invariant reports a disclosed Skip) from
  `Ok(None)` = "observable medium, no caret tracked yet". No silent green.

#### 5.2 Commit-point and settle semantics

- **Every keystroke is its own commit point.** Prod writes each keystroke —
  `TypeChars`, `DeleteBackward`, and a mid-line `PressKey(Backspace)` alike —
  to the authority at once, through the text cell (`MutableText` → Loro → SQL,
  `EditorLeg::Cell`) or as a `set_field` intent (`EditorLeg::Dispatch`), so the block's content column has already
  moved by the time the next transition reads it. Each keystroke transition's
  `apply_to_ref` therefore ends in `commit_active_editor_if_changed`
  (`type_chars.rs`, `delete_backward.rs`, `press_key.rs`'s `cursor > 0`
  Backspace arm). Structural ops stay commit points too (UI.md, "Field authority and intent capture": pending
  editor state flushes *before* the op executes), but after the keystroke
  commits there is nothing left for them to flush — `PressKey(Enter)` maps the
  caret across the surface→content seam, commits, and then
  `split_block_apply_to_ref` splits the content column. Canonical violation it
  prevents: "`Split position 8 exceeds content length 3`".
- **There is no pending-editor state at a transition boundary.** The model
  therefore carries no dirty flag: `RefEditorMirror::active_editor_dirty` and
  the gated `commit_active_editor_if_dirty` wrapper are **removed**, and
  `commit_active_editor_if_changed` (capabilities.rs) is the one commit helper.
  A buffer that still diverges from the stored surface is prod's own
  trailing-whitespace echo, which prod deliberately keeps
  (`refresh_clean_active_editor`), and which must NOT be committed — so blur
  and the authority-move sites commit nothing. An unconditional commit at those
  sites produced the Full/Loro divergence of 2026-06-11; dropping the call
  instead of ungating it is what keeps that fixed.
- **Blur is a flush *hint*, not the commit mechanism** (UI.md, "Field authority and
  intent capture").
- **Invariants read only quiesced state.** `SutQuiesce::quiesce`
  (capabilities.rs) is the barrier as a capability: `LiveMcp` waits there until
  the app is quiet. The composed runner does not use it. All of
  `SutSqlProjection` reflects Turso "AFTER CDC quiescence — invariants must
  call `quiesce()` first" (capabilities.rs). The composed runner
  settles after each apply (`settle_within`, `composed/wide_e2e.rs`): it
  drains the dispatched intents, because some prod writes detach from the request
  path, then `converge_signals` (`convergence.rs`)
  waits until Loro is synced, each CDC batch up to the emitted watermark is
  applied, and org ingest and write-back have caught up. Settled means two
  consecutive reads with nothing owed and nothing moved. When the wait gives
  up, the run fails and names the stages that are short.
- **Eventual-consistency downgrades are classified, not assumed.** A divergence
  is attributed to CDC delivery lag *only when the side that the mirror is fed from
  already matches the reference* — otherwise it fails as a real bug.
  `inv-focus-roots` returns `Skipped` when only the `LiveData` mirror lags the
  `focus_roots` matview; `SutFocus::nav_history_open_rows` separates a matview
  drift from a close-path bug. `inv-watch-rows-match-ref` has no such downgrade:
  the settle covers it, so a divergence fails.

#### 5.3 Ordering: what `RefBlockTree` promises vs Loro/SQL authority

- **Canonical sibling order has exactly one owner per wiring.**
  `Wiring::ordering_authority()` (`wiring.rs`): fixed priority
  `Loro > Org > Markdown > Turso` (`ORDERING_PRIORITY`, `wiring.rs`) —
  "Turso never decides sibling order on its own"; the org re-ingest place-loop
  has the SQL owner *adopt* org line order. This resolves ADR 0007 open
  question #3 and implements ADR 0005's authority rule.
- **The SQL projection orders by `sort_key`; the reference orders by
  `(sequence, id)`.** `SutSqlProjection::sorted_children`
  (capabilities.rs) returns children "ordered by `sort_key` (the
  authoritative fractional index)"; `inv-live-children-match-ref` compares it
  against `RefBlockTree::sorted_children` (capabilities.rs, "sorted by
  sort_key" on the ref's own bookkeeping).
- **Source and image children are not order-exempt.** `compare_sibling_order`
  (`sibling_order.rs`) compares the order exactly. The reference reproduces the
  sibling order of a file round trip (`parse_order_rank`:
  `Source < Image < Text`).
- **Seed blocks are outside the comparison universe.**
  `RefBlockTree::all_non_seed_block_ids` (capabilities.rs) leaves out each block
  whose document is the sentinel or no-parent, for example the page that the
  harness seeds. The stores can hold such a block.
  `RefBackend::seed_block_ids` filters them out of the SUT-side block
  snapshots; `RefBackend::org_blocks` additionally drops page
  blocks (org files hold none) and blocks that live only in Holon's storage.

#### 5.4 Focus observability

- **"No engine" ≠ "no focus".** `EngineFocus`
  (capabilities.rs) is a three-state enum
  (`NoEngine`/`Unfocused`/`Focused(id)`) precisely because conflating the two
  in an `Option` "made the focus steal-back bug family read as green: a lost
  focus looked identical to SqlOnly mode and was skipped instead of failed."
- **Engine focus moves synchronously; window focus follows asynchronously.**
  `RenderedElement::focused` (capabilities.rs): "the divergence
  window is exactly the steal-back/zombie-editor bug family." Input-bearing
  transitions must gate on `SutLayout::wait_for_window_focused_editor`
  — keystrokes dispatched before window focus lands are consumed
  by the previously-focused editor. The code differs today: only
  `apply_split_block_input_pipeline_to_sut` (`split_block.rs`) waits there, and
  nothing calls that function. Post-click, a wait for the engine focus is the
  explicit barrier (`poll_engine_focus` in `DriverInputComponent::click_block`,
  also behind `SutDriver::wait_for_engine_focus`), because GPUI clicks go through
  fire-and-forget `dispatch_intent`.

### 6. Relationship to ADR 0007 and ADR 0009

The three ADRs are one stack:

- **ADR 0012 (this): the contract layer.** Capability traits define *what
  behaviors exist* and what each promises (caret, commit, ordering, focus,
  quiescence). Transitions/invariants consume them; reference model and SUTs
  provide them.
- **ADR 0007: the provisioning layer.** `Wiring` declares which providers a
  run has; `RequiredWiring` is the value-level shadow of a transition's
  capability needs, used where the type system can't reach (alphabet
  selection, replay gating).
- **ADR 0009: the lattice layer.** `ComponentSet` extends `Wiring` with
  toggleable projections; subset replay + bidirectional bisection localize a
  failure to the smallest component set where reference and projections
  disagree. Bisection is only sound because §5's contracts make the reference
  apply wiring-independently and make gated-out steps deterministic skips.

ADR 0007's enums and validity rules, including the previously-open
`ordering_authority` (#3) and blessed-vs-valid `is_blessed` guard (#4), are
implemented in `wiring.rs`; ADR 0009's `ComponentSet`/`Localization` in
`component_set.rs`/`bisect.rs`. Its production-DI alignment ("production
binaries also accept a `Wiring` at startup") remains unrealized — `Wiring` is
consumed only by the PBT stack today.

## Consequences

### Payoff

- **One reference model, every runner.** `apply_to_ref` is written once per
  transition against `Ref*` bounds and runs unchanged under the proptest
  headless engine, the GPUI windowed runner, the TUI runner, fixture replay,
  and every bisection node (`run_sequence` over the `Stepper` seam,
  `stepper.rs`).
- **Slice-based localization with/without Turso/Loro/Org.** A capture from a
  full run replays down the lattice; the failing frontier names the component.
  The cross-layer verdict (`first_divergent_verdict`,
  `composed/first_divergent.rs`) names the most upstream layer that diverged and
  the layers below it without evidence, for single-run triage; bisection isolates by
  actually removing components.
- **No silent coverage loss.** Skips are disclosed (`InvariantResult::Skipped`
  with reason; `Err(reason)` observability results), `run_selected` lists each
  deselected invariant, a run fails when a required invariant was not selected
  (`required_invariants`, `composed/harness.rs`), and rejected
  generator variants report `Reason`s instead of vanishing.
- **The behavioral spec is executable and cited.** Every §5 convention is a
  trait method; a convention change is a compile-visible diff plus a failing
  invariant, not a wiki edit.

### Cost

- **Capability sprawl.** All capability traits sit in one large module, plus
  the forwarding impls in `ref_caps/` that are mostly boilerplate. Each new
  observable component adds a trait, a forward, a catalog entry. Accepted: the
  forwarding is mechanical, and the alternative (god-traits) is what this
  design replaced. The discipline that keeps sprawl bounded is the
  "caps = components, never invariants" rule.
- **Doc-comments are load-bearing spec.** The §5 contracts live in
  doc-comments; nothing machine-checks that e.g. `seed_for_click`'s prod
  behavior and `model_chord_click_focus`'s model stay in sync beyond the PBT
  runs themselves. (That is the point of a PBT — but the *first* divergence
  presents as a confusing model-vs-prod fight, as the 2026-06 caret sessions
  showed.)
- **Where-clause weight.** Transition impls carry 4–6 trait bounds; adding a
  capability to a shared helper ripples through every caller's bounds.
  Mitigated on the SUT side by `cap_transition!`, which binds one capability per
  transition; the union bound stays at the dispatch boundary only.
- **Partial implementations exist.** `SutLoro::apply_create_stale_peer` is
  declared but `unimplemented!()` on `LoroSut` — the trait surface runs ahead of
  providers by design, but each such gap is a latent panic-on-first-use.

## Known weaknesses / open questions

1. **Stale module header.** The header of capabilities.rs places the reference
   impls in `reference_capabilities.rs`; they are in
   `crates/holon-integration-tests/src/pbt/ref_caps/`. It does not point here.
2. **`Localization::Combination` never landed.** ADR 0009 §3 specifies a
   `Combination{a, b}` verdict; `bisect.rs` has only `NotReproduced` /
   `DownwardMinimal` / `UpwardMinimal`. Combination bugs currently surface as
   a `DownwardMinimal` two-element set, which is adequate but unlabeled.
3. **`CapCursor` is structurally line/column but conventionally byte-offset.**
   `CapCursor` (capabilities.rs) carries `line`+`column` "to mirror
   GPUI", yet the caret contracts in §5.1 are byte-based and
   `open_active_editor` takes a separate `cursor_byte`. Call sites mostly pass
   `CapCursor::default()`. Candidate for collapse to a byte newtype.
4. **`RequiredWiring` duplicates what trait bounds already say.** A
   transition's capability bounds and its `required_wiring()` are kept
   consistent by hand (the no-Loro editor-gating asymmetry in ADR 0009
   §"Asymmetries" was exactly such a drift). Deriving one from the other is
   open.

## References

- `crates/holon-pbt-core/src/capabilities.rs` — the contract surface.
- `crates/holon-pbt-core/src/{lib.rs, wiring.rs, component_set.rs, bisect.rs, invariant.rs, composition.rs, caching_proxy.rs}`.
- `crates/holon-integration-tests/src/pbt/{ref_caps/, transition_dispatch.rs, composed/catalog.rs, composed/harness.rs, convergence.rs, stepper.rs}`.
- `docs/Testing/PbtSlicing.md` — the how-to companion (slice construction, anti-patterns).
- `docs/Architecture/UI.md` §"Field authority and intent capture" — the production contract §5.2 models.
- ADR 0005 (children as ordered list), ADR 0007 (Wiring manifest), ADR 0009 (component subsets + bisection), ADR 0010 (in-memory focus authority).
