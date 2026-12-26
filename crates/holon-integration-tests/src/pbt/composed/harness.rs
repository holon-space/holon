//! **F2 E3 — the generic composed-SUT `StateMachineTest` harness (increment
//! 3).**
//!
//! Every composed slice's `StateMachineTest` had a near-identical skeleton: a
//! `CapMap` + a shared `IdResolver` + a runtime; an `apply` that snapshots the
//! SUT id-set before/after the transition and reconciles the one minted id; a
//! `check_invariants` that runs the shared catalog and asserts no failures + a
//! non-vacuity floor. This module owns the skeleton; a slice provides only the
//! axes that genuinely differ via [`ComposedSlice`].
//!
//! ## The axes a slice varies
//! - **alphabet** — `Transition`/`Machine` + the per-tick `apply_transition`
//!   `match`.
//! - **seed** — `build` boots the component(s) and returns the cap map (+
//!   scaffold ids).
//! - **runtime/settle** — `MULTI_THREAD` + `SETTLE` (≈0 for a synchronous
//!   backend).
//! - **id alignment** — [`ComposedSlice::align_ids`]. Default = nothing (the
//!   harness's generic per-tick reconcile maps a uuid-minting backend's real
//!   ids onto the oracle's synthetic ones). A counter-sync backend
//!   (`MemoryBackend`) overrides it to push the oracle's `next_id` into its
//!   split-id hint so the next mint *is* the oracle's id — the reconcile then
//!   sees an identity pair.
//! - **check scope** — [`ComposedSlice::run_report`]. Default = full catalog
//!   over the scaffold-seeded, reconcile-resolved oracle. A focus-only slice
//!   (nav) overrides it to a `RefFocus`-only `run_selected` over the raw
//!   oracle.
//!
//! The reconcile + scaffold-injection + check are the composed-SUT *execution
//! kernel* — the same logic the eventual wide-PBT-over-`compose_sut` path
//! needs, so this is not slice-only scaffolding.
//!
//! @pbt kind infra
//! @pbt covers composed-harness — generic ComposedSut StateMachineTest:
//! per-tick reconcile + catalog check + non-vacuity floor
//!
//! ## No sanctioned baseline RED (the keystone is fully green)
//! HISTORY (resolved 2026-07-22, BugFunnel row 28): the shipped keystone
//! carried ONE accepted baseline RED for months — the journals
//! "ingest-data-loss" (`inv-blocks-match-ref/org` missing
//! `block:journals::action::0`, the `daily_journal` `holon_rule` action). It
//! was NOT a store bug (`/block_raw`, `/matview`, `/loro` were always green)
//! but a REAL org ROUND-TRIP data loss:
//! `convert_block_to_page(journals::auto-create)` moves the `holon_rule` child
//! into the new page's file as a TOP-LEVEL `#+BEGIN_SRC` (no enclosing `*
//! headline`), and the parser (`holon_org_format::parser::parse_org_file`) only
//! walked `doc.headlines()` — silently dropping every pre-first-headline source
//! block on read-back. Fixed at TWO layers: (1) the parser now extracts the
//! document's top-level section sources as direct doc children
//! (`emit_section_children` shared with the headline path); (2)
//! `extract_org_snapshot` filters the SUT org blocks by `seed_block_ids` — the
//! symmetric twin of turso-testing's `extract_block_raw` — since the fix newly
//! surfaces the seed display sources (`journals::src::0` / `render::0`) the ref
//! already excludes. So there is NO sanctioned red to whitelist; ANY red is a
//! real regression.
// KNOWN PRE-EXISTING RED (2026-07-22, verifier-discovered while de-sanctioning
// row-28): a fresh-seed draw can hit the unremapped synthetic `block:ref-doc-0`
// peer-doc — inv-viewmodel-entity-ids-subset-of-data 'phantom entity' +
// inv-blocks-match-ref/org field divergence; shrink involves
// AddPeer/CreateDoc/PeerEdit/UndoLastMutation. Parser-independent (reproduced
// with the row-28 fix reverted). Ledgered in BugFunnel 2026-07-22 (ref-doc-0
// remap row); fix = the reference-doc id remap in reference_state.rs:798 /
// action_actor_state.rs:52 must survive that op sequence. Until fixed, a red
// with EXACTLY this signature is that bug; any OTHER red is a regression.
//!
//! CAUTION (still true): proptest reports and shrinks to the FIRST failing
//! case, and the shrunk minimal input can be a locally-rejected transition when
//! the real fault is at the tick-0 seed comparison — read the panic's
//! `only_in_ref`/`only_in_actual` block diff, not the shrunk transition, to
//! localize. A newly-un-blinded render invariant and the per-sequence
//! engagement floor in `teardown` are only exercised on a REACHED full_headless
//! case; force one with `PROPTEST_CASES=1 HOLON_PBT_FORCE_FULL=1` when
//! validating a new invariant.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use holon_api::EntityUri;
use holon_api::latency_slo::fault_injection::DeliveryDelay;
use holon_loro_testing::LoroSut;
use holon_loro_testing::ref_ext::ClockFeedLease;
use holon_pbt_core::capabilities::SutBackend;
use holon_pbt_core::capabilities::SutLayout;
use holon_pbt_core::capabilities::SutLoroLog;
use holon_pbt_core::capabilities::SutTwoInstance;
use holon_pbt_core::composition::CapInvariant;
use holon_pbt_core::composition::CapMap;
use holon_pbt_core::composition::InvariantId;
use holon_pbt_core::composition::RunReport;
use holon_pbt_core::invariant::InvariantResult;
use proptest_state_machine::ReferenceStateMachine;
use proptest_state_machine::StateMachineTest;

use crate::pbt::composed::composed_invariant_catalog;
use crate::pbt::composed::subsystem_seed::run_with_seeded_ref;
use crate::pbt::copies_model::is_pasted_line;
use crate::pbt::hand_authored::CheckScope;
use crate::pbt::invariants::fixed_point::OwedProbe;
use crate::pbt::invariants::fixed_point::with_owed_probe;
use crate::pbt::is_synthetic_ref_id;
use crate::pbt::op_write_cap::IdResolver;
use crate::pbt::reference_state::ReferenceState;
use crate::pbt::reference_state::Resolved;

/// Synthetic ref ids the COMPOSED per-tick reconcile maps to freshly-minted SUT
/// ids: split tails (`block::split-N`, via the global predicate) PLUS
/// CreateDocument-minted doc pages (`block:ref-doc-N`, from
/// `ReferenceState::next_synthetic_doc_uri`). Composed-local on purpose — the
/// global [`is_synthetic_ref_id`] stays split-only so E2ESut's mapping is
/// unaffected. Action-kind label for a transition, derived from its `Debug`
/// head token (`Indent { .. }` -> "Indent"). Generic over the slice
/// `Transition` enum (only `Debug` is available at the harness layer), used
/// solely for the `target="holon_latency"` per-action summary — never for
/// control flow.
fn action_label<T: std::fmt::Debug>(t: &T) -> String {
    let dbg = format!("{t:?}");
    dbg.split([' ', '(', '{', '\n'])
        .next()
        .unwrap_or("<transition>")
        .to_string()
}

fn is_composed_minted_synthetic_id(id: &EntityUri) -> bool {
    is_synthetic_ref_id(id)
        || id.as_str().starts_with("block:ref-doc-")
        // `CreateBlockUnderFocus` mints `block::create-N` in the oracle; the SUT's
        // creation-slot `block.create` op materializes a fresh uuid the per-tick
        // reconcile pairs 1:1 with it. Composed-local (not the global split-only
        // `is_synthetic_ref_id`) for the same reason `ref-doc-` is.
        || id.as_str().starts_with("block::create-")
        // The lines of a pasted copy: Holon writes a new id for each.
        || is_pasted_line(id)
        // An image line holds no id in the file, so Holon gives it one.
        || id.as_str().contains("::img::")
        // `CreateBlockUnderFocus`'s born-equal arm mints `block:gen-N` directly on
        // both oracle and SUT (identity, no uuid). Treated like `ref-doc-` born-equal
        // doc pages so the born-equal self-map loop retains it in the reconcile map
        // (hence in `history_ever_created`), keeping the append-only SUT create row
        // covered after a later delete/join — otherwise it looks like a false phantom.
        || id.as_str().starts_with("block:gen-")
        // `BulkExternalAdd` writes each block into the org file WITH its oracle id
        // in the `:ID:` drawer, so the SUT re-ingests the SAME `block:bulk-N-M` id.
        // Born-equal exactly like `block:gen-`, and retained in the reconcile map
        // for the same reason: `history_ever_created` is derived from that map, so
        // without it a bulk block that a UI op touched (recording a real
        // `block_history` row) and that a later `DeleteDocument` removed reads as a
        // false phantom.
        || id.as_str().starts_with("block:bulk-")
}

/// Ids of peer-created blocks (`block:peer-HHHH-LLLL-IIII-SSSS`, minted by
/// `transitions::deterministic_peer_block_id`). These are STABLE and IDENTICAL
/// on both the oracle (`merge_peer_blocks_into_primary`) and the SUT
/// (peer-create uses the raw stable id) — no UUID is minted, so they need NO
/// synthetic→real mapping. They must be excluded from `real_new` in the
/// reconcile: a `MergeFromPeer` surfaces a fresh `block:peer-…` row in the SUT
/// `block_raw`, but there is no matching synthetic id, so the 1:1 `synthetic.
/// len() == real_new.len()` guard would otherwise panic. The identity-resolved
/// peer id already lines up with the oracle, so dropping it here is
/// correct, not a fudge.
fn is_peer_scheme_id(id: &EntityUri) -> bool {
    id.as_str().starts_with("block:peer-")
}

/// The SUT `block_raw` id-set (via the `SutBackend` cap) — the reconcile loop's
/// before/after snapshot.
pub(crate) async fn sut_ids(caps: &CapMap) -> BTreeSet<EntityUri> {
    caps.expect::<dyn SutBackend>()
        .block_raw_snapshot()
        .await
        .into_iter()
        .map(|b| b.id.clone())
        .collect()
}

/// Waits for the boot-fired journal day-block: the rule fires off the clock
/// CDC, after the boot settle may have returned.
#[cfg(test)]
pub(crate) async fn await_boot_journal(
    caps: &CapMap,
    engine: &holon::api::backend_engine::BackendEngine,
    tag: &str,
) {
    use holon_api::QueryEngine as _;
    let journal_id = crate::pbt::frontend_slice::components::keystone_boot_journal_id();
    crate::polling::wait_woken(
        &format!("[{tag}] boot journal {journal_id} in block_raw"),
        Duration::from_secs(10),
        crate::polling::engine_wake(engine.progress()),
        || async {
            let ids = sut_ids(caps).await;
            if ids.contains(&journal_id) {
                crate::polling::Probe::Reached(())
            } else {
                crate::polling::Probe::NotYet(format!("{} blocks, no journal", ids.len()))
            }
        },
    )
    .await
    .unwrap_or_else(|hung| panic!("{hung}"));
}

/// E-solid clock side-channel: write the SUT primary's Lamport height and the
/// ref blocks it lacks into the oracle's shared `clock_feed` cell. Called
/// after boot and after every apply+settle, so the value the NEXT ref
/// transition pads the shadow primary to is exactly the height that
/// transition's SUT write will land at (proptest-state-machine interleaves
/// ref-apply N → sut-apply N). These two are the ONLY observables that flow
/// SUT→oracle. Keeps the last-known clock when the cap is absent or the doc is
/// not live yet. The lease opens on the first feed and clears the cell when
/// the SUT drops, so a ref-only replay never pads to a height of a SUT that is
/// gone.
async fn feed_sut_clock(
    caps: &CapMap,
    lease: &mut Option<ClockFeedLease>,
    ref_state: &ReferenceState,
) {
    let Some(height) = sut_lamport_height(caps).await else {
        return;
    };
    // Only `LoroSut` forks peers, so without it no pad site ever runs.
    let Some(loro) = caps.get::<LoroSut>() else {
        return;
    };
    let (primary_height, held) = loro.primary_clock().await;
    assert_eq!(
        primary_height, height,
        "the SUT Loro log's height and the primary doc's height come from different docs"
    );
    let unheld = ref_state
        .domain
        .block_state
        .blocks
        .keys()
        .map(|id| id.id().to_string())
        .filter(|id| {
            !loro
                .sut_stable_id(id)
                .is_some_and(|sut_id| held.contains(&sut_id))
        })
        .collect();
    lease
        .get_or_insert_with(|| ref_state.loro.lease_clock_feed())
        .feed(height, unheld);
}

/// The SUT primary doc's Lamport height. `None` when the drawn wiring exposes
/// no Loro log (SqlOnly) or the doc is not live yet.
async fn sut_lamport_height(caps: &CapMap) -> Option<u32> {
    caps.get::<dyn SutLoroLog>()?.loro_lamport_height().await
}

/// The SUT takes its forked peers' ids from the ref's per-case draw, starting
/// at the ref's next unforked peer, so a SUT peer and its shadow share one id.
fn hand_over_peer_ids(caps: &CapMap, ref_state: &ReferenceState) {
    if let Some(loro) = caps.get::<LoroSut>() {
        loro.set_peer_ids(ref_state.loro.peer_ids[ref_state.loro.peers.len()..].to_vec());
    }
}

/// The forked peers that authored ops on the SUT primary are exactly the
/// model's. Every boot gives the SUT primary a fresh random peer id, so the
/// ids seen at the boots are the primary's own and are left out, as are the
/// two instances' ids when a second instance syncs in.
async fn assert_sut_peers(
    caps: &CapMap,
    ref_state: &ReferenceState,
    primary_ids: &mut BTreeSet<u64>,
    after: &str,
) {
    let Some(loro) = caps.get::<LoroSut>() else {
        return;
    };
    let (own, authors) = loro.primary_authors().await;
    if after == BOOT {
        primary_ids.insert(own);
    }
    assert!(
        primary_ids.contains(&own),
        "[clock-peers] after '{after}' the SUT primary writes as peer {own}, not as one of its \
         boot ids {primary_ids:?}"
    );
    let mut own_ids = primary_ids.clone();
    if let Some(two) = caps.get::<dyn SutTwoInstance>() {
        let (owner, receiver) = two.instance_peer_ids().await;
        own_ids.extend([owner, receiver]);
    }
    let sut: BTreeSet<u64> = authors.difference(&own_ids).copied().collect();
    let model = ref_state.loro.expected_forked_authors();
    assert_eq!(
        sut, model,
        "[clock-peers] after '{after}' the SUT primary holds ops of forked peers {sut:?}, the \
         model's are {model:?}"
    );
}

/// The `after` label of the peer-set check that runs right after a boot.
const BOOT: &str = "boot";

/// Inject `scaffold_ids` into the oracle as `block_documents[id]=no_parent` so
/// they join `seed_block_ids()` and filter out of the SUT-side block
/// comparison.
pub(crate) fn inject_scaffold_seed(
    oracle: &mut Resolved<ReferenceState>,
    scaffold_ids: &BTreeSet<EntityUri>,
) {
    let oracle = oracle.inner_mut();
    for id in scaffold_ids {
        oracle
            .domain
            .block_state
            .block_documents
            .insert(id.clone(), EntityUri::no_parent());
    }
}

/// What a composed slice contributes to the generic harness — the six axes that
/// differ between slices. Everything else (reconcile, check, runtime) is the
/// harness's.
#[allow(async_fn_in_trait)]
pub trait ComposedSlice: 'static {
    /// The slice's transition alphabet enum.
    type Transition: Clone + std::fmt::Debug;
    /// The reference machine that generates/applies those transitions over a
    /// [`ReferenceState`].
    type Machine: ReferenceStateMachine<State = ReferenceState, Transition = Self::Transition>;
    /// The transition that ends the write churn on document `doc`.
    fn disarm_write_churn(doc: EntityUri) -> Self::Transition {
        panic!("this slice armed a write churn on {doc} that its alphabet cannot end")
    }
    /// A slice-owned handle stored beside the caps — e.g. a backend component a
    /// counter-sync slice pushes `next_id` into. `()` when the cap map is
    /// enough (the caps already keep their component alive).
    type Handle;

    /// Invariants that MUST run each tick — the non-vacuity floor so "green"
    /// means "ran over real data", not "deselected everything".
    const REQUIRED_INVARIANTS: &'static [&'static str];
    /// CDC settle window after a write (≈0 for synchronous stores, ~150ms for a
    /// booted `FrontendSession`).
    const SETTLE: Duration;
    /// Whether the SUT needs a multi-thread runtime (a booted session does).
    const MULTI_THREAD: bool = false;

    /// The non-vacuity floor for THIS draw. Default: the full static
    /// [`REQUIRED_INVARIANTS`](Self::REQUIRED_INVARIANTS) (correct for a
    /// fixed-wiring slice). A wiring-parameterized slice (`WideE2E`)
    /// overrides this to intersect the static floor with the invariants its
    /// drawn `ref_state.wiring` can actually select — so a Loro-only draw
    /// is not required to run the SQL/ViewModel/focus invariants it has
    /// no caps for (which would false-RED the floor). Returns parsed
    /// [`InvariantId`]s, not raw strings, so the floor is compared against
    /// the report's typed ids directly.
    fn required_invariants(_: &ReferenceState) -> Vec<InvariantId> {
        Self::REQUIRED_INVARIANTS
            .iter()
            .copied()
            .map(InvariantId)
            .collect()
    }

    /// Boot + seed the SUT, returning the cap map, the slice handle, and the
    /// booted scaffold ids to seed-inject into the oracle. `resolver` is
    /// shared with the reconcile loop so a uuid-minting backend's writer
    /// resolves synthetic→real ids; `ref_state` is the initial oracle (a
    /// counter-sync slice seeds its `next_id`).
    async fn build(
        resolver: &IdResolver,
        ref_state: &ReferenceState,
    ) -> (CapMap, Self::Handle, BTreeSet<EntityUri>);

    /// Whether this transition restarts the app. The harness must then REPLACE
    /// the caps and the handle, which
    /// [`apply_transition`](Self::apply_transition) cannot do — it only
    /// borrows `&mut CapMap` and never sees the handle.
    fn is_reboot(_: &Self::Transition) -> bool {
        false
    }

    /// Restart the SUT over its RETAINED store and rebuild the cap map + handle
    /// around the new boot. `None` (the default) means the slice has no reboot
    /// seam, so it must narrow the reboot transition out of its alphabet; the
    /// harness fails loud rather than applying one as a no-op.
    ///
    /// Rebuilding is the contract, not swapping handles: caps captured the
    /// previous boot's engine/driver handles and `CapMap` is insert-only, so a
    /// partial swap would leave a "reboot" no assertion can catch.
    ///
    /// The old handle and cap map arrive BY VALUE so the impl can release every
    /// clone of the dead boot before the replacement starts. Keeping them
    /// borrowed is what let the previous boot's engine/session/watcher tasks
    /// run against a shut-down storage actor for the whole second boot.
    async fn reboot(
        _: Self::Handle,
        _: CapMap,
        _: &IdResolver,
        _: &ReferenceState,
        _: &Self::Transition,
    ) -> Option<(CapMap, Self::Handle)> {
        None
    }

    /// Open the per-tick measurement window (span metrics, reseed attribution)
    /// for a transition the HARNESS applies itself, so it never reaches
    /// [`apply_transition`](Self::apply_transition) where every other
    /// transition opens its own. Today that is only the reboot.
    ///
    /// Default no-op: a slice with no measurement caps has no window to open.
    async fn note_tick_start(_: &Self::Transition, _: &CapMap) {}

    /// Dispatch one transition onto the SUT caps (the per-alphabet `match`).
    async fn apply_transition(
        transition: &Self::Transition,
        ref_state: &ReferenceState,
        caps: &mut CapMap,
    );

    /// The transition's KIND — the string the interleaving mask
    /// (`HOLON_PBT_SCHED_KINDS`) keys on. Default: the `Debug` head token,
    /// which is what the latency summary already labels a transition with. A
    /// slice whose alphabet has an exact name for a kind overrides this so the
    /// mask's alphabet is that name-set rather than a derived string
    /// (`WideE2E` returns `E2ETransition::variant_name`).
    fn transition_kind(t: &Self::Transition) -> String {
        action_label(t)
    }

    /// The exact Lamport advance `t` leaves on the SUT primary doc, read off
    /// the ref state after `t` and the SUT before its apply; `None` leaves the
    /// kind unchecked.
    async fn lamport_delta(
        _: &Self::Transition,
        _: &ReferenceState,
        _: &Self::Handle,
        _: &CapMap,
    ) -> Option<u32> {
        None
    }

    /// Apply one transition through the FIRE-AND-FORGET dispatch door — the
    /// door production GPUI click/keystroke handlers use (`dispatch_intent`),
    /// where [`apply_transition`](Self::apply_transition) drives the awaiting
    /// one (`dispatch_intent_sync`). Called ONLY for a masked kind; the
    /// difference is what lets two intents of one transition be in flight
    /// together.
    ///
    /// Default: delegate, so a slice with no fire-and-forget door is
    /// unaffected and correct by construction (it simply never overlaps, which
    /// the harness's overlap probe then reports honestly).
    async fn apply_transition_detached(
        transition: &Self::Transition,
        ref_state: &ReferenceState,
        caps: &mut CapMap,
        _: &Self::Handle,
    ) {
        Self::apply_transition(transition, ref_state, caps).await;
    }

    /// Wait — bounded by `deadline` — for the completion boundary `boundary`
    /// names, measured against the dispatch window `window` opened before the
    /// transition dispatched.
    ///
    /// Default: [`BoundaryOutcome::Unobservable`], because a slice with no
    /// completion observables cannot report having crossed one. A slice that
    /// CAN observe the boundary must never take this arm — a degrade that can
    /// stand in for a wedge would hide the wedge.
    async fn await_boundary(
        _: &Self::Handle,
        _: super::boundary::Boundary,
        _: super::boundary::BoundaryWindow,
        _: std::time::Duration,
    ) -> super::boundary::BoundaryOutcome {
        super::boundary::BoundaryOutcome::Unobservable(
            "slice exposes no completion observables".to_string(),
        )
    }

    /// The dispatch journal of the slice's booted frontend, when it has one —
    /// the harness's overlap probe. `None` (the default) means the slice cannot
    /// observe in-flight intents, so an armed run over it reports "unobserved"
    /// rather than claiming an overlap it never measured.
    fn dispatch_journal(
        _: &Self::Handle,
    ) -> Option<Arc<holon_frontend::dispatch_journal::DispatchJournal>> {
        None
    }

    /// The owed work every invariant body's fixed point waits for.
    fn owed_probe(handle: &Self::Handle) -> OwedProbe;

    /// Settle after a transition's write before reading the projections: a
    /// slice whose SUT projects asynchronously waits for its projections over
    /// the slice's [`Handle`](Self::Handle); a synchronous store does nothing.
    async fn settle_after_apply(handle: &Self::Handle, caps: &CapMap);

    /// Clear every render memo the SUT holds. Called before each mutation and
    /// at the start of each check, so the snapshot-reading invariants of one
    /// check share one recompute and none reads a view older than the check.
    /// No default: a slice whose memo is never cleared judges old views.
    fn invalidate_render_caches(handle: &Self::Handle);

    /// Align SUT-minted ids with the oracle. Called once after `build` (the
    /// initial seed) and after every apply. Default: nothing — the
    /// harness's generic per-tick reconcile already maps a uuid-minting
    /// backend's real ids onto the oracle's synthetic ones. A counter-sync
    /// backend overrides this to push `ref_state.domain.block_state.
    /// next_id` into its split-id hint.
    fn align_ids(_: &Self::Handle, _: &ReferenceState) {}

    /// Ids currently in the SUT store that a writer OTHER than the one the
    /// reference model models authored. Default: none — a single-writer slice
    /// has no second author by construction.
    ///
    /// The harness uses them to SCOPE the owner-vs-oracle comparison to the
    /// modeled writer's partition of the store, in two places: they never enter
    /// the per-tick synthetic→real reconcile (they were minted by nobody the
    /// oracle drove), and they join `scaffold_ids`, which both sides of the
    /// `inv-blocks-match-ref/*` family already subtract. Nothing is softened —
    /// every invariant keeps full strength over the modeled writer's blocks.
    ///
    /// A slice that returns ids here owes a side-scoped oracle that judges
    /// them; excusing a block from the owner's oracle without judging it
    /// anywhere would be a hole, not a scope.
    async fn foreign_ids(_: &Self::Handle) -> BTreeSet<EntityUri> {
        BTreeSet::new()
    }

    /// Invariants for which "selected every tick, `Skipped` every tick" is a
    /// bug rather than legitimate not-applicable. Default: the shared
    /// [`ENGAGEMENT_FLOOR`]. A slice adds an id here when its OWN alphabet is
    /// what makes that invariant reachable — the selection floor only proves
    /// the invariant is wired, and an invariant that is wired but never looks
    /// at anything proves nothing.
    fn engagement_floor() -> Vec<&'static str> {
        ENGAGEMENT_FLOOR.to_vec()
    }

    /// Produce the catalog run report for a check. Default: resolve the
    /// oracle's doc-uris through the reconcile map, seed-inject the booted
    /// scaffold, and run the full catalog via `run_with_seeded_ref`. A
    /// focus-only slice (nav) overrides this to a `RefFocus`-only
    /// `run_selected` over the raw oracle (no minting, no scaffold).
    #[allow(clippy::too_many_arguments)]
    async fn run_report(
        owed: OwedProbe,
        caps: &CapMap,
        resolver: &IdResolver,
        burned: &BurnedPairs,
        redo_burned: &BTreeSet<EntityUri>,
        unheld_history: usize,
        scaffold_ids: &BTreeSet<EntityUri>,
        ref_state: &ReferenceState,
    ) -> RunReport {
        catalog_report(
            owed,
            &composed_invariant_catalog(),
            caps,
            resolver,
            burned,
            redo_burned,
            unheld_history,
            scaffold_ids,
            ref_state,
            true,
        )
        .await
    }
}

/// [`ComposedSlice::run_report`]'s default over any part of the catalog.
#[allow(clippy::too_many_arguments)]
async fn catalog_report(
    owed: OwedProbe,
    catalog: &[Box<dyn CapInvariant>],
    caps: &CapMap,
    resolver: &IdResolver,
    burned: &BurnedPairs,
    redo_burned: &BTreeSet<EntityUri>,
    unheld_history: usize,
    scaffold_ids: &BTreeSet<EntityUri>,
    ref_state: &ReferenceState,
    freeze_budget_window: bool,
) -> RunReport {
    let map = resolver.lock().expect("resolver lock").clone();
    let mut resolved = ref_state.with_resolved_doc_uris(&map);
    inject_scaffold_seed(&mut resolved, scaffold_ids);
    // C2 provenance oracle: stash the id-reconcile map's expectation into the
    // resolved ref so `RefHistoryExpectation` can surface it. `ever_created`
    // = every real id the oracle minted (phantom-history anchor).
    // `min_op_groups` = the UI creates the current database holds (see
    // `ui_create_count` and `UnheldHistory`).
    {
        let inner = resolved.inner_mut();
        inner.history_ever_created = map
            .values()
            .chain(burned.iter().map(|(_, real)| real))
            .cloned()
            .collect();
        inner.history_min_op_groups = ui_create_count(&map, burned) - unheld_history;
        // Undo→redo round-trip oracle: the real ids a `Redo` re-minted away
        // from — the REDO-GATED set, not the cumulative existence-divergence
        // one. `inv-undo-redo-reference-heal` asserts no SUT reference site
        // still points at one.
        inner.undo_redo_burned_ids = redo_burned.clone();
    }
    // Freeze the budget window for `inv-sql-budget` (if a span-metrics provider
    // is wired): everything up to this check is the transition's cost; the
    // invariant bodies below must not count against it. Hands the host the
    // post-transition oracle its `expected_sql` inspects. Mirrors the native
    // runner's `freeze_at_check_start`. No-op when no `SutMetricsLifecycle` is
    // present.
    #[cfg(feature = "otel-testing")]
    if freeze_budget_window
        && let Some(m) = caps.get::<dyn crate::pbt::composed::span_metrics::SutMetricsLifecycle>()
    {
        m.freeze_for_check(resolved.get());
    }
    with_owed_probe(owed, run_with_seeded_ref(catalog, caps, resolved)).await
}

/// Drive one MASKED transition through the fire-and-forget door and prove the
/// overlap it exists to create actually happened.
///
/// A pump that drains every intent before the next one is dispatched is a no-op
/// dressed as a feature, so this samples the slice's dispatch journal while the
/// detached apply runs and reports the peak in-flight count. The report is
/// GATED, per senior-review amendment A2: because the settle still runs before
/// the tick's oracle, overlap can only happen BETWEEN THE INTENTS OF ONE
/// TRANSITION. A kind that dispatches a single intent (`DeleteBackward` is one
/// chord) can never show more than one in flight, so it is measured and logged
/// but never asserted on — only a transition that actually emitted ≥ 2 intents
/// must show an overlap.
async fn interleave_armed_apply<S: ComposedSlice>(
    transition: &S::Transition,
    ref_state: &ReferenceState,
    caps: &mut CapMap,
    handle: &S::Handle,
    kind: &str,
    plan: super::interleave::InterleavePlan,
) -> Option<super::schedule_signature::Recording> {
    let journal = S::dispatch_journal(handle);
    let mark = journal.as_ref().map(|j| j.mark());
    let window = super::boundary::BoundaryWindow::open(journal.as_deref());
    let wedge = crate::pbt::invariants::bodies::settle_budget::wedge_deadline();
    let mut peak = 0usize;
    let mut recording = journal
        .as_ref()
        .map(|j| super::schedule_signature::Recording::start(j, kind));

    let (requests, mut inbox) = tokio::sync::mpsc::unbounded_channel();
    let scheduler = super::schedule_point::Scheduler::new(plan, requests);

    {
        let armed = super::schedule_point::with_scheduler(std::rc::Rc::clone(&scheduler), async {
            S::apply_transition_detached(transition, ref_state, caps, handle).await;
        });
        tokio::pin!(armed);
        loop {
            tokio::select! {
                // The apply is polled first every iteration, so the sampler
                // observes it rather than starving it.
                biased;
                () = &mut armed => break,
                // A schedule point is waiting: the driver cannot dispatch again
                // until this boundary is answered, which is what makes the
                // seeded schedule causal rather than advisory.
                Some(request) = inbox.recv() => {
                    // Sample either side of the wait: the yield arm cannot run
                    // while this one is awaiting, so without these two the
                    // dispatch before the boundary and the completion after it
                    // would collapse into one later sample and an interleaved
                    // schedule would be recorded as a burst.
                    if let Some(j) = journal.as_ref() {
                        recording.as_mut().expect("journal implies a recording").sample(j);
                    }
                    let outcome = S::await_boundary(handle, request.boundary, window, wedge).await;
                    if let (Some(j), Some(m)) = (journal.as_ref(), mark) {
                        peak = peak.max(pending_since(j, m, kind));
                        recording.as_mut().expect("journal implies a recording").sample(j);
                    }
                    if let super::boundary::BoundaryOutcome::TimedOutWithPendingWork {
                        pending, waited,
                    } = outcome {
                        panic!(
                            "[inv-settle-budget] WEDGED at a schedule point: '{kind}' {}",
                            super::boundary::BoundaryOutcome::wedge_report(
                                request.boundary, pending, waited,
                            ),
                        );
                    }
                    request.reply.send(outcome).unwrap_or_else(|_| {
                        panic!("[schedule-point] '{kind}' abandoned its wait before the answer")
                    });
                }
                () = tokio::task::yield_now() => {
                    if let (Some(j), Some(m)) = (journal.as_ref(), mark) {
                        peak = peak.max(pending_since(j, m, kind));
                        recording.as_mut().expect("journal implies a recording").sample(j);
                    }
                }
            }
        }
    }

    let (emitted, still_pending) = match (journal.as_ref(), mark) {
        (Some(j), Some(m)) => {
            let entries = j.since(m).unwrap_or_else(|e| {
                panic!("[interleave] dispatch journal readback for {kind}: {e:#}")
            });
            let pending = entries.iter().filter(|e| e.outcome.is_pending()).count();
            (Some(entries.len()), pending)
        }
        _ => (None, 0),
    };
    peak = peak.max(still_pending);

    // Printed, not `tracing::info!`d: an armed run is opt-in and this line IS
    // its result, so it must not depend on `RUST_LOG`. Unarmed runs never reach
    // here, so the keystone's output is unchanged.
    let records = scheduler.records();
    let checked = super::schedule_point::assert_conformance(kind, plan.seed, &records);
    let waits = records
        .iter()
        .filter(|r| matches!(r.resume, super::boundary::Resume::Wait(_)))
        .count();
    match emitted {
        Some(n) => eprintln!(
            "[interleave] {kind}: seed={} shape={:?} intents={n} peak_in_flight={peak} \
             slots={} waits={waits} conformed={checked}",
            plan.seed,
            plan.shape,
            scheduler.reached(),
        ),
        None => eprintln!(
            "[interleave] {kind}: seed={} shape={:?} UNOBSERVED (this draw booted no frontend, so \
             it has no dispatch journal and no fire-and-forget door)",
            plan.seed, plan.shape,
        ),
    }

    // A transition whose driver never reaches a schedule point ran its whole
    // schedule as one burst. Green over that proves nothing about the schedule
    // the seed drew, so it is reported rather than passed off.
    if let Some(n) = emitted {
        assert!(
            n < 2 || scheduler.reached() > 0,
            "[schedule-point] '{kind}' (seed {seed}) dispatched {n} intents through the \
             fire-and-forget door but reached NO schedule point — its driver does not call \
             `schedule_point()`, so the seeded schedule was never applied and a green run over it \
             proves nothing about interleaving.",
            seed = plan.seed,
        );
    }

    // Coverage is judged only over runs whose schedules actually asked to wait
    // (AM-P1): a burst-only run reaching one shape is the compatibility arm
    // behaving correctly, not a finding.
    if waits > 0 && emitted.is_some_and(|n| n >= 2) {
        super::schedule_signature::note_schedule_exercised();
    }

    // Overlap is owed only by a schedule that never asked to wait: those
    // dispatches go out back to back, so two of them MUST be in flight
    // together. A schedule with waits drained on purpose, and its proof is the
    // conformance oracle above, not the peak.
    if let (Some(emitted), 0) = (emitted, waits) {
        assert!(
            emitted < 2 || peak > 1,
            "[interleave] '{kind}' (seed {seed}) dispatched {emitted} intents through the \
             fire-and-forget door with no wait between them, yet never had more than {peak} in \
             flight — the door swap did not take effect for this kind, so a green run over it \
             proves nothing.",
            seed = plan.seed,
        );
    }
    recording
}

/// Intents dispatched since `mark` that have not settled — the in-flight count.
fn pending_since(
    journal: &holon_frontend::dispatch_journal::DispatchJournal,
    mark: u64,
    kind: &str,
) -> usize {
    journal
        .since(mark)
        .unwrap_or_else(|e| panic!("[interleave] dispatch journal readback for {kind}: {e:#}"))
        .iter()
        .filter(|e| e.outcome.is_pending())
        .count()
}

/// A per-check window-settle hook. The §Round-5 windowed harness
/// ([`ComposedSut::from_parts`]) injects a closure that pumps the gpui window
/// to a fixed point before invariants read its geometry; the headless proptest
/// path ([`StateMachineTest::init_test`]) leaves it a no-op. `Send` (not
/// `Sync`) — the windowed closure carries a `*const TestApp` behind a `Send`
/// newtype (same single-thread contract as `SimUserDriver`); it is only ever
/// called on the gpui thread that owns the window.
pub type SettleHook = Box<dyn Fn() + Send>;

/// Runs a frontend executor that only runs when its owner pumps it, on the
/// thread an invariant check blocks; a no-op where the UI runs on its own.
pub type UiPump = std::rc::Rc<dyn Fn()>;

/// Synthetic→real pairs the reconcile map once held and the SUT has since
/// destroyed (`UndoLastMutation` deletes the real block; a later `Redo`
/// re-creates it under a FRESH uuid — prod burns block ids). The live resolver
/// must re-point the synthetic at the new uuid, but the burned uuid still owns
/// its `block_history` rows, so it stays here as the append-only half of the
/// C2 provenance oracle (`history_ever_created` / `history_min_op_groups`).
pub type BurnedPairs = BTreeSet<(EntityUri, EntityUri)>;

/// The UI creates the run drove so far: the synthetic→real reconciled pairs.
/// Born-equal external/peer ids (key == value) and pasted lines are excluded,
/// as their org-ingest / Loro path records no engine history.
fn ui_create_count(map: &BTreeMap<EntityUri, EntityUri>, burned: &BurnedPairs) -> usize {
    let by_ui = |syn: &EntityUri, real: &EntityUri| syn != real && !is_pasted_line(syn);
    map.iter().filter(|(syn, real)| by_ui(syn, real)).count()
        + burned.iter().filter(|(syn, real)| by_ui(syn, real)).count()
}

/// How many UI creates the `block_history` of the database the SUT runs on
/// does not hold. Every boot while another process holds the file runs on a
/// fresh empty in-memory database; the restart after the release finds the
/// file without any creates made since the hold began.
#[derive(Default)]
struct UnheldHistory {
    by_current_database: usize,
    hold: Option<HoldStart>,
}

struct HoldStart {
    unheld_by_file: usize,
    ui_creates: usize,
}

impl UnheldHistory {
    /// `held_now`: the boot runs on memory while another process holds the
    /// file. `ui_creates`: the [`ui_create_count`] at the boot.
    fn note_boot(&mut self, held_now: bool, ui_creates: usize) {
        // Ruling: "block_history is DB-file-only state like nav history and
        // pins; the floor counts per DB epoch".
        match (self.hold.take(), held_now) {
            (None, true) => {
                self.hold = Some(HoldStart {
                    unheld_by_file: self.by_current_database,
                    ui_creates,
                });
                self.by_current_database = ui_creates;
            }
            (Some(hold), true) => {
                self.hold = Some(hold);
                self.by_current_database = ui_creates;
            }
            (Some(hold), false) => {
                self.by_current_database = hold.unheld_by_file + (ui_creates - hold.ui_creates);
            }
            (None, false) => {}
        }
    }
}

/// The SUT's tokio runtime. Dropped during a panic, it shuts down in the
/// background: a worker spinning inside a wedged store never yields, so a
/// blocking shutdown would turn the failing case into a hang.
struct SutRuntime(Option<tokio::runtime::Runtime>);

impl std::ops::Deref for SutRuntime {
    type Target = tokio::runtime::Runtime;

    fn deref(&self) -> &tokio::runtime::Runtime {
        self.0.as_ref().expect("the runtime is taken only by drop")
    }
}

impl Drop for SutRuntime {
    fn drop(&mut self) {
        let rt = self.0.take().expect("the runtime is taken only by drop");
        if std::thread::panicking() {
            rt.shutdown_background();
        }
    }
}

/// The generic composed SUT: a `CapMap` driven through a slice's alphabet, with
/// the per-tick `IdResolver` reconcile and the shared-catalog check.
pub struct ComposedSut<S: ComposedSlice> {
    caps: CapMap,
    handle: S::Handle,
    resolver: IdResolver,
    burned: BurnedPairs,
    /// The REDO-GATED subset of [`Self::burned`]: real ids retired by the
    /// reconcile on a tick whose transition was a `Redo`. `burned` itself uses
    /// an EXISTENCE-DIVERGENCE predicate (SUT lost the real id while the oracle
    /// holds the synthetic), which a redo satisfies but is not exclusive to —
    /// `pop_undo_to_redo` → `rematerialize_file_ingested_docs` can re-add a
    /// doc-root page on a BARE undo and satisfy it too. Gating on the
    /// transition makes "a completed undo→redo round trip" the literal
    /// population rule for `inv-undo-redo-reference-heal`, instead of something
    /// inferred from a set difference.
    redo_burned: BTreeSet<EntityUri>,
    scaffold_ids: BTreeSet<EntityUri>,
    /// Ids in the SUT store authored by a writer the reference model does not
    /// model — see [`ComposedSlice::foreign_ids`]. Accumulated (never
    /// retracted): a foreign block the peer later deletes stays excused, which
    /// is correct because the oracle never held it in the first place.
    foreign_ids: BTreeSet<EntityUri>,
    /// Synthetic ids of creates the dispatch hold failed: the SUT never mints
    /// them, so they leave the 1:1 pairing for the rest of the run.
    failed_create_synthetics: BTreeSet<EntityUri>,
    unheld_history: UnheldHistory,
    rt: SutRuntime,
    /// Bound to every thread of `rt`; `None` when the backend runs on a
    /// runtime the harness did not build.
    delivery_delay: Option<DeliveryDelay>,
    /// Pumps an attached gpui window to a fixed point before each
    /// `check_invariants` read; a no-op for the headless path. See
    /// [`SettleHook`].
    settle: SettleHook,
    /// Pumped before every owed-work read of a check, so the UI applies its
    /// hand-offs while the check waits for them.
    ui_pump: UiPump,
    /// Engagement ledger (F2 + vacuity-dashboard sweep): a per-invariant tally
    /// of how many ticks produced a NON-`Skipped` (gate-passed) verdict vs a
    /// `Skipped` one, over THIS sequence, for EVERY invariant that ran (not
    /// just the floor set). Populated in `check_invariants` (interior
    /// mutability — the trait method borrows `&Self`); the floor set is
    /// derived (engaged > 0) and asserted in `teardown`, which also emits
    /// an observe-only summary line. Distinguishes "selected + ran" (the
    /// per-tick floor) from "exercised with teeth": an invariant that
    /// early-returns `Skipped` on every tick is selected but never proves
    /// anything, and must fail the engagement floor (for floor-set ids)
    /// rather than pass vacuously. The full per-invariant tally is the
    /// vacuity dashboard primitive: it surfaces always-`Skipped` invariants
    /// (engaged=0) even outside the floor set.
    engaged: std::cell::RefCell<std::collections::BTreeMap<&'static str, EngageTally>>,
    /// Per-case telemetry accumulator (weights-spike step 0). Populated in
    /// `apply` (behind interior mutability, like `engaged`) only when
    /// `HOLON_PBT_TELEMETRY=1`; `teardown` emits one machine-parseable line
    /// from it + the engagement ledger + the drawn wiring. Empty and unread on
    /// the default (flag-off) path, so runs stay byte-identical.
    telemetry: std::cell::RefCell<super::telemetry::CaseTelemetry>,
    /// This case's transition counter — the interleaving axis's tick, so two
    /// occurrences of one masked kind draw two different pump budgets from the
    /// same seed. Bumped once per `apply`, read nowhere else.
    tick: std::cell::Cell<u64>,
    /// The invariants the last checked tick selected, and whether a `Reboot`
    /// ran since: a reboot rebuilds the cap map, and an invariant it
    /// deselects must fail the run, not vanish from it.
    last_selected: std::cell::RefCell<Option<BTreeSet<&'static str>>>,
    reboot_pending: std::cell::Cell<bool>,
    /// Keeps the oracle's clock feed live while this SUT exists.
    clock_feed: Option<ClockFeedLease>,
    /// The SUT primary's peer id of every boot so far.
    primary_peer_ids: BTreeSet<u64>,
    _slice: PhantomData<S>,
}

/// Per-invariant engagement tally for the observe-only vacuity dashboard: how
/// many ticks this sequence saw the invariant produce a gate-passed
/// (non-`Skipped`) verdict vs a `Skipped` one. `engaged == 0 && skipped > 0`
/// is the always-Skipped (potentially-vacuous) signal.
#[derive(Default, Clone, Copy)]
pub(crate) struct EngageTally {
    pub engaged: u32,
    pub skipped: u32,
}

pub(crate) type SettleFuture<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>>;

impl<S: ComposedSlice> ComposedSut<S> {
    /// [`StateMachineTest::init_test`] with `build` in place of
    /// [`ComposedSlice::build`]. `boot_peer_ids` are the primary's peer ids of
    /// the boots before this one over the same store.
    pub fn init_built_by<F>(
        ref_state: &ReferenceState,
        boot_peer_ids: BTreeSet<u64>,
        build: impl FnOnce(IdResolver) -> F,
    ) -> Self
    where
        F: std::future::Future<Output = (CapMap, S::Handle, BTreeSet<EntityUri>)>,
    {
        // Per-case observability isolation: this thread's panics are loud (they
        // unwind into proptest), so exclude them from swallowed-panic capture,
        // and clear any problems left over from a previous case/shrink
        // iteration so `inv-no-observed-errors` only ever sees THIS case's
        // window. Both halves guard against the shrink-time feedback loop
        // where the harness's own divergence panic re-entered the next
        // iteration's failure message (exponential escape blowup, 2026-07-11).
        let scope = crate::test_tracing::begin_test_scope();
        crate::test_tracing::SpanCollector::global().reset();
        let mut builder = if S::MULTI_THREAD {
            tokio::runtime::Builder::new_multi_thread()
        } else {
            tokio::runtime::Builder::new_current_thread()
        };
        builder.enable_all();
        // Bind the SUT runtime's worker threads to THIS case's scope so a
        // swallowed panic / `error!` on a worker is attributed here — the
        // cross-thread capture `inv-no-observed-errors` exists for.
        let delivery_delay = DeliveryDelay::default();
        let bound = delivery_delay.clone();
        builder.on_thread_start(move || {
            crate::test_tracing::register_worker_thread(scope);
            bound.bind_to_this_thread();
        });
        builder.on_thread_stop(crate::test_tracing::unregister_worker_thread);
        let rt = builder.build().expect("build SUT runtime");
        let resolver: IdResolver = Arc::new(Mutex::new(BTreeMap::new()));
        let (caps, handle, scaffold_ids) = rt.block_on(build(resolver.clone()));
        S::align_ids(&handle, ref_state);
        hand_over_peer_ids(&caps, ref_state);
        let mut clock_feed = None;
        let mut primary_peer_ids = boot_peer_ids;
        rt.block_on(async {
            feed_sut_clock(&caps, &mut clock_feed, ref_state).await;
            assert_sut_peers(&caps, ref_state, &mut primary_peer_ids, BOOT).await;
        });
        Self {
            caps,
            handle,
            resolver,
            burned: BurnedPairs::new(),
            redo_burned: BTreeSet::new(),
            scaffold_ids,
            foreign_ids: BTreeSet::new(),
            failed_create_synthetics: BTreeSet::new(),
            unheld_history: UnheldHistory::default(),
            rt: SutRuntime(Some(rt)),
            delivery_delay: Some(delivery_delay),
            settle: Box::new(|| {}),
            ui_pump: std::rc::Rc::new(|| {}),
            engaged: std::cell::RefCell::new(std::collections::BTreeMap::new()),
            telemetry: std::cell::RefCell::new(super::telemetry::new_case()),
            tick: std::cell::Cell::new(0),
            last_selected: std::cell::RefCell::new(None),
            reboot_pending: std::cell::Cell::new(false),
            clock_feed,
            primary_peer_ids,
            _slice: PhantomData,
        }
    }

    pub fn primary_peer_ids(&self) -> &BTreeSet<u64> {
        &self.primary_peer_ids
    }

    /// Ends the case by handing its handle to `finish` on the SUT runtime,
    /// after the caps are dropped.
    pub fn finish_with<T, F>(self, finish: impl FnOnce(S::Handle) -> F) -> T
    where
        F: std::future::Future<Output = T>,
    {
        let Self {
            caps, handle, rt, ..
        } = self;
        drop(caps);
        rt.0.as_ref()
            .expect("the runtime lives until drop")
            .block_on(finish(handle))
    }

    /// [`StateMachineTest::apply`] with `settle` in place of the slice's
    /// post-apply settle, and `wedge` bounding apply + settle.
    pub(crate) fn apply_then_settle(
        mut sut: Self,
        ref_state: &ReferenceState,
        transition: S::Transition,
        wedge: std::time::Duration,
        settle: impl for<'a> FnOnce(&'a S::Handle, &'a CapMap) -> SettleFuture<'a>,
    ) -> Self {
        // Before a reboot's shutdown, so what the shutdown and the boot log is
        // this transition's own.
        crate::test_tracing::SpanCollector::global().open_problem_window();
        if S::is_reboot(&transition) {
            return sut.rebooted(ref_state, &transition);
        }
        let action = action_label(&transition);
        // Kept for the post-apply redo gate below (`action` itself is moved
        // into the timed async block's tracing field).
        let is_redo = action == "Redo";
        // Weights-spike telemetry: pre-clone the kind label (the async block
        // moves `action`), record after the timed apply. No-op when the flag is
        // off — `record_label` stays `None`.
        let record_label = super::telemetry::telemetry_enabled().then(|| action.clone());
        // Interleaving axis (Increment 2): the kind the mask keys on, and this
        // transition's position in the sequence — together they seed the pump
        // so two ticks of one kind explore two schedules. `plan` is `None` for
        // every kind on an unarmed run.
        let kind = S::transition_kind(&transition);
        let tick = sut.tick.get();
        sut.tick.set(tick + 1);
        let plan = super::interleave::plan_for(&kind, tick);
        if sut.primary_peer_ids.is_empty() {
            // A SUT from `from_parts` booted outside this harness.
            hand_over_peer_ids(&sut.caps, ref_state);
            let (caps, clock_feed, ids) =
                (&sut.caps, &mut sut.clock_feed, &mut sut.primary_peer_ids);
            sut.rt.block_on(async {
                feed_sut_clock(caps, clock_feed, ref_state).await;
                assert_sut_peers(caps, ref_state, ids, BOOT).await;
            });
        }
        let (before, after, action_us) = {
            // Split the borrow: `settle_after_apply` reads `&sut.handle` while
            // the apply writes `&mut sut.caps` — disjoint fields, so borrow
            // each separately before the `block_on` (both are captured by the
            // `async move`).
            let caps = &mut sut.caps;
            let handle = &sut.handle;
            let primary_peer_ids = &mut sut.primary_peer_ids;
            sut.rt.block_on(async move {
                let before = sut_ids(caps).await;
                // Drop the SUT's per-tick render memo BEFORE mutating, so the
                // snapshot the invariants read this tick is recomputed against
                // the post-transition settled state (never a stale pre-mutation
                // frame). No-op for slices without a render memo.
                S::invalidate_render_caches(handle);
                let opened = std::time::SystemTime::now();
                let t_action = std::time::Instant::now();
                // Bounded wait (`inv-settle-budget`): a WEDGED transition — the
                // 2026-07-28 turso IVM regime held one navigation write for 23
                // minutes — must become a red, not a hung suite. Slow-but-
                // progressing transitions stay well inside this and are
                // reported with their real measured duration by the invariant
                // below.
                let height_before = sut_lamport_height(caps).await;
                let predicted = S::lamport_delta(&transition, ref_state, handle, caps).await;
                let progressed = tokio::time::timeout(wedge, async {
                    match plan {
                        // UNMASKED — the same two statements, in the same
                        // order, this harness has always run. `plan_for`
                        // returns `None` for every kind unless
                        // `HOLON_PBT_SCHED_KINDS` is set, so this is the whole
                        // behaviour of an unarmed run.
                        None => {
                            S::apply_transition(&transition, ref_state, caps).await;
                            settle(handle, caps).await;
                        }
                        // MASKED — the fire-and-forget door plus a seeded pump
                        // closes the overlap window instead of the settle. The
                        // settle still runs before any invariant reads state,
                        // so the per-tick oracle stays exactly as strict as it
                        // is unarmed; what changes is the ORDER the writes
                        // reached the store in.
                        Some(p) => {
                            let recording = interleave_armed_apply::<S>(
                                &transition,
                                ref_state,
                                caps,
                                handle,
                                &kind,
                                p,
                            )
                            .await;
                            settle(handle, caps).await;
                            // Most intents settle during the settle, not during
                            // the detached apply, so the signature is only
                            // whole once the settle has run.
                            if let (Some(rec), Some(j)) = (recording, S::dispatch_journal(handle)) {
                                eprintln!(
                                    "[schedule-signature] {kind}: seed={} {}",
                                    p.seed,
                                    rec.finish(&j),
                                );
                            }
                        }
                    }
                })
                .await;
                assert!(
                    progressed.is_ok(),
                    "[inv-settle-budget] WEDGED: '{action}' made no projection visible within \
                     {wedge:?} (HOLON_PBT_LATENCY_WEDGE_MS). The dispatch or the 3-projection \
                     settle is not progressing — abandoning the wait, because a transition that \
                     never completes cannot be measured and must not hang the suite."
                );
                let action_us = t_action.elapsed().as_micros() as u64;
                if let Some(l) =
                    caps.get::<dyn crate::pbt::composed::settle_latency::SettleLatencyLifecycle>()
                {
                    l.note_settle(&action, opened, std::time::Duration::from_micros(action_us));
                }
                // Latency (end-to-end, action->visible rows): dispatch through
                // the real pipeline plus the CDC settle — everything except
                // final GPU paint (headless harness). Greppable via
                // target="holon_latency".
                tracing::info!(
                    target: "holon_latency",
                    stage = "action_total",
                    action = %action,
                    total_ms = t_action.elapsed().as_millis() as u64,
                    "holon_latency",
                );
                let height_after = sut_lamport_height(caps).await;
                if holon_loro_testing::atom_counts::enabled() {
                    let delta = height_before
                        .zip(height_after)
                        .map(|(b, a)| a.saturating_sub(b));
                    holon_loro_testing::atom_counts::note_tick(&kind, delta);
                }
                super::lamport_delta::assert_delta(&kind, predicted, height_before, height_after);
                assert_sut_peers(caps, ref_state, primary_peer_ids, &kind).await;
                let after = sut_ids(caps).await;
                (before, after, action_us)
            })
        };
        let mut sut = Self::post_apply(
            sut,
            ref_state,
            is_redo,
            before,
            after,
            action_us,
            record_label,
        );
        // After the reconcile: it pairs the ids this tick minted with the
        // SUT's.
        let (caps, clock_feed) = (&sut.caps, &mut sut.clock_feed);
        sut.rt.block_on(feed_sut_clock(caps, clock_feed, ref_state));
        sut
    }

    /// Everything a tick does AFTER its measured apply+settle window:
    /// authorship scoping, weights telemetry, the synthetic→real id reconcile
    /// and `align_ids`. Shared by [`Self::apply`] and [`Self::rebooted`] so a
    /// reboot tick is bookkept identically to every other tick.
    #[allow(clippy::too_many_arguments)]
    fn post_apply(
        mut sut: Self,
        ref_state: &ReferenceState,
        is_redo: bool,
        before: BTreeSet<EntityUri>,
        after: BTreeSet<EntityUri>,
        action_us: u64,
        record_label: Option<String>,
    ) -> Self {
        // Authorship scoping, read AFTER the settle so a block a peer authored
        // and this tick's sync round carried is already classified when the
        // reconcile below runs. Accumulated, never retracted.
        {
            let handle = &sut.handle;
            let foreign = sut.rt.block_on(S::foreign_ids(handle));
            sut.foreign_ids.extend(foreign);
        }
        // Weights-spike telemetry: record this transition's kind + wall micros
        // (flag-off => `record_label` is `None`, so no accumulation happens).
        if let Some(label) = record_label {
            sut.telemetry.borrow_mut().record(label, action_us);
        }
        // Per-tick reconciliation: a single transition mints at most one block,
        // so the one unmapped synthetic id (oracle, post-apply) pairs 1:1 with
        // the one new real id (SUT). Accumulate into the shared resolver. (For
        // a counter-sync backend the real id *is* the synthetic id, so this
        // maps it to itself — the `align_ids` hook below kept the next mint in
        // lockstep.)
        //
        // The synthetic schemes the harness reconciles: `block::split-N` (split
        // tails) AND `block:ref-doc-N` (CreateDocument-minted doc pages — the
        // doc-uri-minting generalization of the seam's `block_tree_post_action`
        // CreateDocument arm). Both are placeholders the oracle allocates that
        // the SUT backend materializes as fresh ids. This is a COMPOSED-LOCAL
        // predicate, deliberately NOT the global `is_synthetic_ref_id` (which
        // E2ESut keys its split-only mapping off — widening it there would make
        // E2ESut mis-treat doc-uris as splits).
        let mut map = sut.resolver.lock().expect("resolver lock");
        // Resolver staleness across undo→redo. `UndoLastMutation` DELETES the
        // real block a synthetic maps to; `Redo` then re-creates it under a
        // FRESH uuid (prod burns block ids across undo — see
        // `ReferenceState::pop_undo_to_redo`) while the oracle's redo snapshot
        // restores the SAME synthetic label. Retire exactly the pairs that are
        // BOTH live on the oracle side (the synthetic is a block the oracle
        // currently holds) and dead on the SUT side (its uuid is gone) — those
        // must re-pair below. A pair whose synthetic the oracle no longer holds
        // is NOT retired: a deleted block's mapping is still needed to
        // resolve oracle references that outlive it (e.g.
        // `navigation_history`). The retired pair moves to `burned`, which
        // still feeds the C2 provenance oracle — the dead uuid owns real
        // `block_history` rows. Observed counterexample: [SplitBlock(c1,0),
        // UndoLastMutation, Redo] — `tests/split_undo_redo_reconcile.rs`.
        let retired: Vec<(EntityUri, EntityUri)> = map
            .iter()
            .filter(|(syn, real)| {
                !after.contains(*real) && ref_state.domain.block_state.blocks.contains_key(*syn)
            })
            .map(|(syn, real)| (syn.clone(), real.clone()))
            .collect();
        for (syn, _) in &retired {
            map.remove(syn);
        }
        // `action` is the transition's Debug head (`Redo(Redo)` -> "Redo"), the
        // discriminator the redo gate needs without constraining
        // `S::Transition`.
        if is_redo {
            sut.redo_burned
                .extend(retired.iter().map(|(_, real)| real.clone()));
        }
        sut.burned.extend(retired.clone());
        // Born-equal doc pages: `WriteOrgFile` pins the oracle's
        // `block:ref-doc-N` into the file via `#+ID:`, so the SUT ingests the
        // SAME id — synthetic in scheme, but with no fresh real partner.
        // Self-map those (identity), like the counter-sync case above; only
        // synthetics the SUT does NOT already hold (CreateDocument's empty file
        // → fresh uuid) enter the 1:1 pairing.
        let unmapped: Vec<EntityUri> = ref_state
            .domain
            .block_state
            .blocks
            .keys()
            .filter(|id| is_composed_minted_synthetic_id(id) && !map.contains_key(id))
            .cloned()
            .collect();
        let (born_equal, synthetic): (Vec<EntityUri>, Vec<EntityUri>) =
            unmapped.into_iter().partition(|id| after.contains(id));
        for id in born_equal {
            map.insert(id.clone(), id);
        }
        // Born-equal DETERMINISTIC ids minted THIS tick (in the SUT's new set
        // AND already held by the oracle) — e.g. `InstantiateTemplate`'s
        // instance blocks, whose production deterministic instance id
        // (`plan_instantiation`) the oracle reproduces exactly. Self-map them
        // (identity) so `history_ever_created` (derived from this map) knows
        // every real id the oracle minted; without it a
        // later `UndoLastMutation` leaves the append-only `block_history`
        // create row looking like a phantom (`inv-history-no-phantom-rows`).
        // Restricted to this tick's `after \ before` so seeds/layout are
        // untouched; `k == v` self-maps never count toward
        // `history_min_op_groups`.
        for id in after.difference(&before) {
            if ref_state.domain.block_state.blocks.contains_key(id)
                && !is_peer_scheme_id(id)
                && !sut.foreign_ids.contains(id)
                && !is_composed_minted_synthetic_id(id)
                && !map.contains_key(id)
            {
                map.insert(id.clone(), id.clone());
            }
        }
        // Peer-merged blocks (`block:peer-…`) surface in the SUT `block_raw`
        // with a stable id already shared with the oracle — they need no
        // synthetic→real mapping, so exclude them from `real_new` to keep the
        // 1:1 split/doc guard intact (a `MergeFromPeer` would otherwise make
        // `real_new` outrun `synthetic` and panic). Born-equal ids (External
        // `ApplyMutation::Create` and `BulkExternalAdd` write the block WITH
        // its oracle id in the `:ID:` drawer, so `resolve_mutation_ids` leaves
        // a Create's NEW id as-is) surface in the SUT with the SAME id the
        // oracle already holds. Like peer-merged blocks they are shared, need
        // no synthetic→real mapping, and would otherwise make `real_new` outrun
        // `synthetic` (which only counts synthetic-scheme oracle ids) and
        // panic. `resolve_id` passes unmapped ids through as identity, so
        // dropping them here is correct.
        // Blocks a SECOND writer authored (`ComposedSlice::foreign_ids`) are
        // excluded for the same reason as peer-scheme ids: the oracle never
        // minted a synthetic for them, so counting them here would make
        // `real_new` outrun `synthetic` and panic on a block the model is not
        // responsible for. Their own side-scoped oracle judges them.
        // A real id that is paired already is a line an undo or a redo gave
        // back.
        let paired: BTreeSet<&EntityUri> = map.values().collect();
        let mut real_new: Vec<EntityUri> = after
            .difference(&before)
            .filter(|id| !paired.contains(id))
            .filter(|id| !is_peer_scheme_id(id))
            .filter(|id| !sut.foreign_ids.contains(*id))
            .filter(|id| !ref_state.domain.block_state.blocks.contains_key(*id))
            .cloned()
            .collect();
        // A pasted copy brings many new lines in one tick. The model numbers
        // them in the order of the file.
        if let Some(seam) = sut
            .caps
            .get::<dyn holon_pbt_core::capabilities::SutSeamMutate>()
        {
            let pasted = sut.rt.block_on(seam.ids_of_pasted_lines());
            real_new.sort_by_key(|id| pasted.iter().position(|line| line == id));
        }
        let vanished: Vec<&EntityUri> = before.difference(&after).collect();
        let (parked, parked_other, newly_failed) = sut
            .caps
            .get::<dyn holon_pbt_core::capabilities::SutDispatchHold>()
            .map_or((0, 0, 0), |hold| {
                let parked = hold.parked_dispatches("block", "create");
                (
                    parked,
                    hold.parked_dispatch_names().len() - parked,
                    hold.take_failed_dispatches("block", "create"),
                )
            });
        // Pairing safety for the R2 StaleExternalRewrite CHURN (multiple mints
        // in one tick, unlike the usual one-mint transitions this zip was
        // written for): the churn re-mints only NON-UNIQUE / empty content
        // (unique content remaps via `tiered_match`, keeping its id — never
        // appears here), so every element of `synthetic`/`real_new` this tick
        // shares the same (parent, content). The zip is therefore
        // order-insensitive: (1) `inv-blocks-match-ref` normalizes on
        // {id, parent, content, tags, …} with NO sort_key / position field, so
        // identical-(parent, content) blocks are interchangeable, and (2) no
        // cross-content mispair is possible because all churn mints carry the
        // same content. The oracle predicts the identical churn in
        // `StaleExternalRewrite:: apply_to_ref` (shared `tiered_match`), so the
        // two lengths match here.
        let held = HeldCreates {
            parked,
            parked_other,
            newly_failed,
        };
        let pairs = pair_synthetic_creates(
            synthetic,
            real_new,
            held,
            &mut sut.failed_create_synthetics,
            || {
                format!(
                    "this tick RETIRED {retired:?} and the SUT LOST {vanished:?} from block_raw"
                )
            },
        );
        for (syn, real) in pairs {
            map.insert(syn, real);
        }
        drop(map);
        S::align_ids(&sut.handle, ref_state);
        sut
    }

    /// Restart the app and return the SUT rebuilt around the new boot, carrying
    /// this case's harness-side accumulators across.
    ///
    /// What crosses the reboot is everything that describes the RUN rather than
    /// the boot: the `IdResolver` and the burned pairs (the oracle's synthetic
    /// ids still name the same persisted blocks), `foreign_ids`, the engagement
    /// and telemetry ledgers, the tick counter, and the runtime. What does not
    /// is the cap map and the slice handle — both are rebuilt, so no cap can
    /// serve a read from the dead boot.
    ///
    /// `scaffold_ids` deliberately stay the BOOT's set. Re-snapshotting them
    /// after a reboot would sweep every block the run has created into the
    /// seed-excused set and silently disarm the `inv-blocks-match-ref` family
    /// for the rest of the case.
    ///
    /// Measured, wedge-bounded and telemetered exactly like every other
    /// transition: a reboot is the most expensive tick the alphabet can draw,
    /// so hiding it from the latency recorders would leave the one transition
    /// most likely to wedge as the only one nothing times.
    ///
    /// Destructured rather than field-assigned because `S::reboot` takes the
    /// old handle and cap map BY VALUE — they must be dropped before the second
    /// boot starts, and a `&mut self` swap can only drop them after it returns.
    fn rebooted(self, ref_state: &ReferenceState, transition: &S::Transition) -> Self {
        let Self {
            caps,
            handle,
            resolver,
            burned,
            redo_burned,
            scaffold_ids,
            foreign_ids,
            failed_create_synthetics,
            mut unheld_history,
            rt,
            delivery_delay,
            settle,
            ui_pump,
            engaged,
            telemetry,
            tick,
            last_selected,
            reboot_pending,
            mut clock_feed,
            mut primary_peer_ids,
            _slice,
        } = self;
        reboot_pending.set(true);
        unheld_history.note_boot(
            ref_state.ui.rows_of_held_database.is_some(),
            ui_create_count(&resolver.lock().expect("resolver lock"), &burned),
        );
        let action = action_label(transition);
        let record_label = super::telemetry::telemetry_enabled().then(|| action.clone());
        tick.set(tick.get() + 1);
        let wedge = crate::pbt::invariants::bodies::settle_budget::wedge_deadline();
        let resolver_ref = &resolver;
        let (before, after, caps, handle, action_us, clock_feed, primary_peer_ids) =
            rt.block_on(async move {
                let before = sut_ids(&caps).await;
                S::invalidate_render_caches(&handle);
                let t_action = std::time::Instant::now();
                let rebuilt = tokio::time::timeout(
                    wedge,
                    S::reboot(handle, caps, resolver_ref, ref_state, transition),
                )
                .await;
                let (caps, handle) = rebuilt
                    .unwrap_or_else(|_| {
                        panic!(
                            "[inv-settle-budget] WEDGED: 'Reboot' did not finish shutting down and \
                         booting again within {wedge:?} (HOLON_PBT_LATENCY_WEDGE_MS)"
                        )
                    })
                    .expect(
                        "a reboot transition reached a slice with no reboot seam \
                     (`ComposedSlice::reboot` returned None) — the slice must narrow the \
                     transition out of its alphabet instead of applying it as a no-op",
                    );
                let action_us = t_action.elapsed().as_micros() as u64;
                if let Some(l) =
                    caps.get::<dyn crate::pbt::composed::settle_latency::SettleLatencyLifecycle>()
                {
                    l.note_boot(&action, std::time::Duration::from_micros(action_us));
                }
                tracing::info!(
                    target: "holon_latency",
                    stage = "action_total",
                    action = %action,
                    total_ms = t_action.elapsed().as_millis() as u64,
                    "holon_latency",
                );
                hand_over_peer_ids(&caps, ref_state);
                feed_sut_clock(&caps, &mut clock_feed, ref_state).await;
                assert_sut_peers(&caps, ref_state, &mut primary_peer_ids, BOOT).await;
                let after = sut_ids(&caps).await;
                // Open the measurement window LAST. It must be opened (the
                // window the previous transition left open would otherwise bill
                // this boot's `ensure_schema` DDL and re-projection reads to
                // that transition — measured as NavigateFocus.sql_ddl=76), and
                // opened here rather than before the restart because a boot's
                // cost is not an interaction's cost: the FIRST boot is outside
                // every budget window for the same reason.
                S::note_tick_start(transition, &caps).await;
                (
                    before,
                    after,
                    caps,
                    handle,
                    action_us,
                    clock_feed,
                    primary_peer_ids,
                )
            });
        let sut = Self {
            caps,
            handle,
            resolver,
            burned,
            redo_burned,
            scaffold_ids,
            foreign_ids,
            failed_create_synthetics,
            unheld_history,
            rt,
            delivery_delay,
            settle,
            ui_pump,
            engaged,
            telemetry,
            tick,
            last_selected,
            reboot_pending,
            clock_feed,
            primary_peer_ids,
            _slice,
        };
        // The same post-apply path every transition takes. The id reconcile is
        // a no-op by construction (a reboot re-opens the store, so `before ==
        // after` — asserted inside the seam), but running it keeps ONE
        // bookkeeping path: a future reboot that did move ids would be
        // reconciled, not silently unmodeled.
        Self::post_apply(
            sut,
            ref_state,
            false,
            before,
            after,
            action_us,
            record_label,
        )
    }

    /// Construct a `ComposedSut` around ALREADY-BOOTED caps instead of
    /// tokio-booting via [`ComposedSlice::build`] (the §Round-5 windowed
    /// repoint: the gpui-thread harness boots a `compose_sut` session,
    /// attaches a window as a pure renderer over its `reactive`, and
    /// overlays the window's gesture caps — so the SUT is assembled outside
    /// this crate). `rt` drives the apply/check futures (leaf-polls; the booted
    /// backend runs on its own session runtime); `settle` pumps the attached
    /// window to a fixed point before each `check_invariants` read
    /// (headless callers use [`StateMachineTest::init_test`], whose
    /// `settle` is a no-op).
    pub fn from_parts(
        caps: CapMap,
        handle: S::Handle,
        resolver: IdResolver,
        scaffold_ids: BTreeSet<EntityUri>,
        rt: tokio::runtime::Runtime,
        settle: SettleHook,
    ) -> Self {
        // Same per-case observability isolation as `init_test` (the windowed
        // harness constructs the SUT through this entry point instead).
        crate::test_tracing::begin_test_scope();
        crate::test_tracing::SpanCollector::global().reset();
        let clock_feed = None;
        let primary_peer_ids = BTreeSet::new();
        Self {
            caps,
            handle,
            resolver,
            burned: BurnedPairs::new(),
            redo_burned: BTreeSet::new(),
            scaffold_ids,
            foreign_ids: BTreeSet::new(),
            failed_create_synthetics: BTreeSet::new(),
            unheld_history: UnheldHistory::default(),
            rt: SutRuntime(Some(rt)),
            delivery_delay: None,
            settle,
            ui_pump: std::rc::Rc::new(|| {}),
            engaged: std::cell::RefCell::new(std::collections::BTreeMap::new()),
            telemetry: std::cell::RefCell::new(super::telemetry::new_case()),
            tick: std::cell::Cell::new(0),
            last_selected: std::cell::RefCell::new(None),
            reboot_pending: std::cell::Cell::new(false),
            clock_feed,
            primary_peer_ids,
            _slice: PhantomData,
        }
    }

    /// The SUT's shared runtime — the windowed harness drives the initial
    /// focus-align on it before the first check (mirrors
    /// `boot_and_seed_wide`'s headless focus drive).
    pub fn runtime(&self) -> &tokio::runtime::Runtime {
        &self.rt
    }

    /// The CDC delivery delay of this SUT alone.
    pub fn delivery_delay(&self) -> &DeliveryDelay {
        self.delivery_delay
            .as_ref()
            .expect("this SUT's backend runs on a runtime the harness did not build")
    }

    /// The slice handle — a deterministic test needs it to reach the booted
    /// stores (e.g. `WideHandle::engine` for a production op dispatch).
    pub fn handle(&self) -> &S::Handle {
        &self.handle
    }

    /// Settle the slice's async projections now — the SAME post-apply settle
    /// [`StateMachineTest::apply`] runs. For deterministic tests that dispatch
    /// a write outside the transition alphabet (e.g. a production operation)
    /// and must not read invariants against a half-projected sink.
    pub fn settle_projections(&self) {
        let caps = &self.caps;
        let handle = &self.handle;
        self.rt.block_on(S::settle_after_apply(handle, caps));
    }

    /// The ids the oracle must not be compared against: the booted scaffold
    /// plus everything a second writer authored. Both are seed-injected the
    /// same way, because the reason is the same — the oracle never modeled
    /// them.
    fn unmodeled_ids(&self) -> BTreeSet<EntityUri> {
        self.scaffold_ids
            .union(&self.foreign_ids)
            .cloned()
            .collect()
    }

    /// Pumps `pump` before each owed-work read of a check.
    pub fn with_ui_pump(mut self, pump: UiPump) -> Self {
        self.ui_pump = pump;
        self
    }

    fn owed_probe(&self) -> OwedProbe {
        crate::pbt::invariants::fixed_point::pumped(
            self.ui_pump.clone(),
            S::owed_probe(&self.handle),
        )
    }

    /// Produce the catalog run report over the current SUT/oracle state — the
    /// SAME report [`StateMachineTest::check_invariants`] asserts over. Lets a
    /// deterministic test prove an invariant actually RAN (present in
    /// `report.ran`), not merely that nothing failed — a silently deselected
    /// invariant must fail such a test, not pass it vacuously.
    pub fn run_report_now(&self, ref_state: &ReferenceState) -> RunReport {
        (self.settle)();
        S::invalidate_render_caches(&self.handle);
        let unmodeled = self.unmodeled_ids();
        self.rt.block_on(S::run_report(
            self.owed_probe(),
            &self.caps,
            &self.resolver,
            &self.burned,
            &self.redo_burned,
            self.unheld_history.by_current_database,
            &unmodeled,
            ref_state,
        ))
    }

    /// The number of blocks the SUT store currently holds (the same
    /// `sut_ids` set the per-tick reconcile and the block invariants read).
    /// The soak reseed-reproduction rung uses it to prove the vault booted to
    /// scale before it starts measuring reseeds — a post-boot count far below
    /// the requested `HOLON_SOAK_SEED_BLOCKS` is itself a finding (boot ended
    /// unsettled / under-seeded), not a silent pass.
    pub fn sut_block_count(&self) -> usize {
        self.rt.block_on(sut_ids(&self.caps)).len()
    }

    /// The text of `doc`'s file as it is on disk now.
    pub fn file_on_disk(&self, doc: &EntityUri) -> String {
        use holon_pbt_core::capabilities::SutEditorSaves;
        self.rt
            .block_on(self.caps.on_disk(doc))
            .unwrap_or_else(|| panic!("{doc} has no file"))
    }

    /// The live cap set this SUT's `CapMap` actually provides. The windowed
    /// harness feeds this into the oracle (`wide_e2e_windowed_ref`) so
    /// `aggregate_transitions` narrows the generated alphabet to exactly
    /// what THIS SUT can drive — the overlaid window caps
    /// (`SutLayout`/`SutDriver`/…) included, with no hand-maintained list.
    pub fn cap_set(&self) -> holon_pbt_core::composition::CapSet {
        self.caps.cap_set()
    }

    /// One tick's verdict over the invariants `report_of` runs: panics on a
    /// hard divergence, and is `None` while a parked run defers the store
    /// check to its release.
    fn judge(
        sut: &Self,
        ref_state: &ReferenceState,
        report_of: impl Fn(&Self, &BTreeSet<EntityUri>) -> RunReport,
    ) -> Option<RunReport> {
        // Pump an attached gpui window to a fixed point so the
        // geometry/text/focus caps read the post-transition frame (no-op
        // headlessly — see `SettleHook`). Mirrors the sim windowed per-tick
        // hook's `settle_to_fixed_point` before its check.
        (sut.settle)();
        S::invalidate_render_caches(&sut.handle);
        // A parked run is a write the reference already applied but the test
        // holds out of the store, so the tick's store state is judged at the
        // release instead.
        let parked = sut
            .caps
            .get::<dyn holon_pbt_core::capabilities::SutDispatchHold>()
            .map_or(0, |hold| hold.parked_dispatch_names().len());
        // Swallowed errors are still judged on this tick.
        if parked > 0 {
            let problems: Vec<String> = crate::test_tracing::SpanCollector::global()
                .captured_problems()
                .iter()
                .map(|p| p.to_string())
                .collect();
            assert!(
                problems.is_empty(),
                "reconciled composed sequence diverged from the oracle: \
                 [(\"inv-no-observed-errors\", \"{} swallowed problem(s) while {parked} run(s) \
                 parked: {}\")]",
                problems.len(),
                problems.join(" | ")
            );
            // The editor never waits for a write, so what the user typed must
            // stay on screen while the write is held.
            const EDITOR_INVARIANTS: [&str; 2] =
                ["inv-editor-text/mirror", "inv-editor-caret/mirror"];
            let report = report_of(sut, &sut.unmodeled_ids());
            let editor: Vec<(&str, &str)> = report
                .failures()
                .into_iter()
                .filter(|(id, _)| EDITOR_INVARIANTS.contains(id))
                .collect();
            assert!(
                editor.is_empty(),
                "reconciled composed sequence diverged from the oracle: {editor:?} \
                 (while {parked} run(s) parked)"
            );
            let engaged: Vec<&str> = report
                .ran
                .iter()
                .filter(|(id, result)| {
                    EDITOR_INVARIANTS.contains(&id.0)
                        && !matches!(result, InvariantResult::Skipped(_))
                })
                .map(|(id, _)| id.0)
                .collect();
            eprintln!(
                "[dispatch hold] {parked} run(s) parked: editor judged by {engaged:?}, store \
                 state check deferred to the release"
            );
            return None;
        }
        let unmodeled = sut.unmodeled_ids();
        let report = report_of(sut, &unmodeled);
        let selected: BTreeSet<&'static str> = report.ran_ids().into_iter().collect();
        if sut.reboot_pending.replace(false)
            && let Some(before) = sut.last_selected.borrow().as_ref()
        {
            // A scoped check reports only its own ids, so only an id this check
            // deselects is lost; one it does not judge is not.
            let deselected: BTreeSet<&'static str> =
                report.deselected.iter().map(|id| id.0).collect();
            let lost: Vec<&&'static str> = before.intersection(&deselected).collect();
            assert!(
                lost.is_empty(),
                "[reboot] the Reboot deselected {lost:?}: every invariant selected before a \
                 reboot must stay selected after it (the rebuilt cap map lost its caps)"
            );
        }
        *sut.last_selected.borrow_mut() = Some(selected);
        // `HOLON_PBT_INVARIANTS` disclosed softening: a matched `warn`/`skip`
        // failure is logged loudly and made non-fatal (a DISCLOSED degraded
        // run, not a clean pass); unmatched failures stay fatal. The composed
        // home of the knob relocated from the deleted native runner core. The
        // panic prefix is unchanged so `bisect_driver`'s
        // `reproduction_signature()` still recognizes a composed divergence.
        use crate::pbt::invariant_mode_override::ModeOverride;
        use crate::pbt::invariant_mode_override::invariant_mode_override;
        // Softened ids are RETAINED (not dropped) — their layer ran and went
        // red, so the coverage verdict must never call it green.
        let mut softened_out: Vec<&'static str> = Vec::new();
        let hard: Vec<(&str, &str)> = report
            .failures()
            .into_iter()
            .filter(|(id, msg)| match invariant_mode_override(id) {
                Some(ModeOverride::Warn | ModeOverride::Skip) => {
                    eprintln!(
                        "[HOLON_PBT_INVARIANTS] softened (DISCLOSED degraded run) {id}: {msg}"
                    );
                    softened_out.push(*id);
                    false
                }
                _ => true,
            })
            .collect();
        // Env-gated failure-tick DB dump (`HOLON_PBT_DUMP_DB=1`): on a hard
        // divergence, dump the `block` matview vs `block_raw` base per-id
        // row-counts so the Turso IVM over-count signature (a matview id with
        // more rows than the PK-unique base) is captured BEFORE teardown drops
        // the DB. Off by default — the run stays byte-identical.
        if !hard.is_empty() && std::env::var_os("HOLON_PBT_DUMP_DB").is_some() {
            dump_matview_vs_base(sut);
        }
        // FIRST-DIVERGENT-LAYER verdict: several invariants across the stack
        // usually red at once (a store divergence re-projects into the matview,
        // re-derives into the viewmodel, re-renders…), so name the EARLIEST
        // (most upstream) layer + its wiring source to start triage at the
        // root. Kept AFTER the unchanged `reconciled composed sequence diverged
        // from the oracle` prefix so `bisect_driver::reproduction_signature()`
        // still matches (substring). Every id arrives attributed by its wiring,
        // so no layer is ever guessed.
        // Built ONLY on the failure path — a green tick pays nothing (the walk
        // is inside `inv-sql-budget`'s wall window).
        if !hard.is_empty() {
            let coverage = crate::pbt::composed::first_divergent::RunCoverage::from_report(
                &report,
                softened_out,
            );
            let verdict =
                crate::pbt::composed::first_divergent::first_divergent_verdict(&hard, &coverage);
            // Disclose the RESOLVED execution-authority routing (who actually
            // executes runtime block writes for this draw), single-sourced from
            // the same `set_for_wiring` resolution the SUT boots with — so a
            // reader is not misled by the wiring line into thinking Turso
            // executes the writes when `EditorState` ⇒ Loro is the block-CRUD
            // authority. Prefix kept verbatim so `bisect_driver`'s
            // `reproduction_signature()` still matches (substring).
            let authority = crate::pbt::composed::wide_e2e::authority_routing_disclosure(
                &ref_state.harness.wiring,
            );
            divergence_panic(Some(format!(
                "reconciled composed sequence diverged from the oracle: {hard:?}\n{authority}\n{verdict}"
            )));
        }
        Some(report)
    }

    /// The end of a case shared by every check scope: no run may stay parked,
    /// an armed churn ends so `check` judges its file once more, and what the
    /// SUT logged after the last check is judged.
    fn end_case(
        sut: Self,
        ref_state: ReferenceState,
        check: impl Fn(&Self, &ReferenceState),
    ) -> (Self, ReferenceState) {
        // A parked run defers the state check, so a case may not end on one.
        if let Some(hold) = sut
            .caps
            .get::<dyn holon_pbt_core::capabilities::SutDispatchHold>()
        {
            let parked = hold.parked_dispatch_names();
            assert!(
                parked.is_empty(),
                "[dispatch hold] the case ended with parked run(s) {parked:?}: their state was \
                 never checked; end the case with ReleaseHeld"
            );
        }
        // A churn still armed holds its file out of the org oracles, so it
        // ends here and the oracles judge that file once more.
        let disarms: Vec<S::Transition> = ref_state
            .files
            .faulted_docs()
            .map(|doc| S::disarm_write_churn(doc.clone()))
            .collect();
        let (sut, ref_state) =
            disarms
                .into_iter()
                .fold((sut, ref_state), |(sut, ref_state), transition| {
                    eprintln!("\nEnding the case's churn: {transition:?}");
                    let ref_state = S::Machine::apply(ref_state, &transition);
                    let sut = Self::apply(sut, &ref_state, transition);
                    check(&sut, &ref_state);
                    (sut, ref_state)
                });
        super::schedule_signature::assert_coverage();
        sut.judge_after_last_check(&ref_state);
        (sut, ref_state)
    }

    /// Fails on a problem the SUT's work logged after the case's last check
    /// and before the SUT drained once more, so the next case's start clears
    /// only what was judged. What the SUT's shutdown itself logs is not judged.
    fn judge_after_last_check(&self, ref_state: &ReferenceState) {
        let Some(observed) = self
            .caps
            .get::<dyn super::observed_errors::ObservedProblems>()
        else {
            return;
        };
        self.rt
            .block_on(S::settle_after_apply(&self.handle, &self.caps));
        crate::test_tracing::SpanCollector::global().open_problem_window();
        let held = holon_pbt_core::capabilities::RefCopies::write_held(ref_state).files;
        let refused = ref_state.action.history_step_refused;
        if let InvariantResult::Fail(text) =
            super::observed_errors::InvNoObservedErrors::judge(&*observed, &held, refused)
        {
            panic!("after the case's last check: {text}");
        }
    }
}

impl ComposedSut<super::wide_e2e::WideE2E> {
    /// Judges only the catalog invariants named in `scope`, through the default
    /// [`ComposedSlice::run_report`] path `WideE2E` keeps. Returns the judged
    /// ids that produced a non-`Skipped` verdict.
    pub fn check_scoped(
        &self,
        ref_state: &ReferenceState,
        scope: &CheckScope,
    ) -> BTreeSet<&'static str> {
        let judged = &scope.judged;
        let catalog: Vec<Box<dyn CapInvariant>> = composed_invariant_catalog()
            .into_iter()
            .filter(|inv| scope.runs_whole_catalog || judged.contains(inv.id().0))
            .collect();
        let found: BTreeSet<&str> = catalog.iter().map(|inv| inv.id().0).collect();
        let unknown: Vec<&String> = judged
            .iter()
            .filter(|id| !found.contains(id.as_str()))
            .collect();
        assert!(
            unknown.is_empty(),
            "the check scope names {unknown:?}, absent from the composed invariant catalog"
        );
        let Some(report) = Self::judge(self, ref_state, |sut, unmodeled| {
            let mut report = sut.rt.block_on(catalog_report(
                sut.owed_probe(),
                &catalog,
                &sut.caps,
                &sut.resolver,
                &sut.burned,
                &sut.redo_burned,
                sut.unheld_history.by_current_database,
                unmodeled,
                ref_state,
                true,
            ));
            report.ran.retain(|(id, _)| judged.contains(id.0));
            report.deselected.retain(|id| judged.contains(id.0));
            report
        }) else {
            return BTreeSet::new();
        };
        let deselected: Vec<&str> = report.deselected.iter().map(|id| id.0).collect();
        assert!(
            deselected.is_empty(),
            "this wiring deselects {deselected:?} from the check scope, so the case cannot \
             judge them"
        );
        report
            .ran
            .iter()
            .filter(|(_, result)| !matches!(result, InvariantResult::Skipped(_)))
            .map(|(id, _)| id.0)
            .collect()
    }

    /// Judges only `inv-no-observed-errors`: whether the transition just
    /// applied logged an error or swallowed a panic. Renders nothing, so it
    /// leaves the SQL budget windows of the checks around it alone.
    pub fn judge_problems(&self, ref_state: &ReferenceState) -> Result<(), String> {
        let catalog = vec![super::invariants::observed_errors::wire()];
        let report = self.rt.block_on(catalog_report(
            self.owed_probe(),
            &catalog,
            &self.caps,
            &self.resolver,
            &self.burned,
            &self.redo_burned,
            self.unheld_history.by_current_database,
            &self.unmodeled_ids(),
            ref_state,
            false,
        ));
        let id = super::observed_errors::InvNoObservedErrors::ID.0;
        assert!(
            report.ran_ids().contains(&id),
            "this wiring does not select {id}, so it cannot judge a transition's problems"
        );
        match report.failures().as_slice() {
            [] => Ok(()),
            failures => Err(format!("{failures:?}")),
        }
    }

    /// [`StateMachineTest::teardown`] with [`Self::check_scoped`] as the check.
    pub fn teardown_scoped(
        self,
        ref_state: ReferenceState,
        scope: &CheckScope,
    ) -> BTreeSet<&'static str> {
        let engaged = std::cell::RefCell::new(BTreeSet::new());
        Self::end_case(self, ref_state, |sut, ref_state| {
            engaged
                .borrow_mut()
                .extend(sut.check_scoped(ref_state, scope))
        });
        engaged.into_inner()
    }
}

/// Invariants for which "selected every tick but `Skipped` every tick" is a
/// permanent-vacuity bug rather than legitimate not-applicable-this-sequence.
/// Engages at ANY settled render (the seeded 3-column layout is present in
/// every full_headless sequence, including at tick 0), so a per-sequence
/// engagement requirement is sound — and is exactly the F1 regression guard: it
/// was silently vacuous behind a `has_root_render_expr()` gate the wide
/// 3-column layout keeps permanently false, so it early-returned `Ok` and
/// satisfied the old "appears in `ran`" floor while checking nothing.
/// Empirically PROVEN to engage+pass over reached full-render cases (mask
/// bypassed).
///
/// NOTE — `inv-viewmodel-root-matches-render-expr` is DELIBERATELY NOT here.
/// Its `has_root_render_expr()` gate was un-blinded the same way (vacuous `Ok`
/// → honest `Skipped`), but its 3-column path drills the main panel and never
/// reaches a rendered content-kind verdict in the wide seed — it `Skipped` on
/// EVERY tick of every full-render case (this engagement floor CAUGHT that).
/// Making it engage needs a layout/generator change (a static main-panel render
/// expr whose rendered widget kind is assertable), i.e. a FORK — flagged,
/// deferred. Its restructure (honest `Skipped`, never a fake `Ok`) still lands
/// as a strict improvement.
const ENGAGEMENT_FLOOR: &[&str] = &[
    "inv-viewmodel-entity-ids-subset-of-data",
    // Every Loro draw seeds the page root, a ref-known block.
    "inv-loro-ui-rows-match-ref",
];

/// The shared floor, for a slice that ADDS to it rather than replacing it.
pub fn default_engagement_floor() -> Vec<&'static str> {
    ENGAGEMENT_FLOOR.to_vec()
}

/// The engagement floor's pure decision, unit-testable without booting a full
/// slice. Returns the
/// [`ENGAGEMENT_FLOOR`] ids that this draw SELECTED (`required`) but that never
/// produced a non-`Skipped` verdict (`engaged`) — i.e. selected-but-vacuous.
fn engagement_floor_violations(
    floor: &[&'static str],
    engaged: &std::collections::BTreeSet<&str>,
    required: &std::collections::BTreeSet<&str>,
) -> Vec<&'static str> {
    floor
        .iter()
        .copied()
        .filter(|id| required.contains(id))
        .filter(|id| !engaged.contains(id))
        .collect()
}

impl<S: ComposedSlice> StateMachineTest for ComposedSut<S> {
    type SystemUnderTest = Self;
    type Reference = S::Machine;

    fn init_test(ref_state: &ReferenceState) -> Self {
        Self::init_built_by(ref_state, BTreeSet::new(), |resolver| async move {
            S::build(&resolver, ref_state).await
        })
    }

    fn apply(sut: Self, ref_state: &ReferenceState, transition: S::Transition) -> Self {
        Self::apply_then_settle(
            sut,
            ref_state,
            transition,
            crate::pbt::invariants::bodies::settle_budget::wedge_deadline(),
            |handle, caps| Box::pin(S::settle_after_apply(handle, caps)),
        )
    }

    fn check_invariants(sut: &Self, ref_state: &ReferenceState) {
        let Some(report) = Self::judge(sut, ref_state, |sut, unmodeled| {
            sut.rt.block_on(S::run_report(
                sut.owed_probe(),
                &sut.caps,
                &sut.resolver,
                &sut.burned,
                &sut.redo_burned,
                sut.unheld_history.by_current_database,
                unmodeled,
                ref_state,
            ))
        }) else {
            return;
        };
        // Per-tick SELECTION floor: every required invariant must be selected
        // (present in `report.ran`) at every tick — a silent deselect fails
        // loud HERE. Selection alone, however, is not proof of exercise: a body
        // may appear in `ran` with a `Skipped` verdict on every tick and still
        // observe nothing (F2). So, in addition, record engagement — an id that
        // produced a NON-`Skipped` verdict this tick — into the per-sequence
        // ledger; `teardown` asserts each required id engaged at least once.
        for id in S::required_invariants(ref_state) {
            assert!(
                report.ran.iter().any(|(ran_id, _)| *ran_id == id),
                "non-vacuity (selection): {} must be selected + run over real data (ran: {:?})",
                id.0,
                report.ran_ids()
            );
        }
        {
            let mut ledger = sut.engaged.borrow_mut();
            for (id, result) in &report.ran {
                let tally = ledger.entry(id.0).or_default();
                if matches!(result, InvariantResult::Skipped(_)) {
                    tally.skipped += 1;
                } else {
                    tally.engaged += 1;
                }
            }
        }
        // Windowed non-vacuity floor: when this SUT hosts a window (a
        // `SutLayout` cap is present — true only on the §Round-5 windowed
        // path), the windowed geometry family MUST have selected + run. Keyed
        // off the ACTUAL caps (not the ref cap_set, which stays headless), so a
        // silent deselect that turns the windowed families into "ran nothing"
        // fails HERE instead of passing vacuously — the same guard
        // `run_windowed_composed_check` enforces, now inside the unified
        // StateMachineTest.
        if sut.caps.get::<dyn SutLayout>().is_some() {
            // Disclose the windowed ran set (C-5: lets the windowed harness log
            // prove the `SutFrontendEngine` / `SutFrontendEmissions` invariants
            // SELECT + RUN with real teeth — grep `[windowed ran]` for their
            // ids).
            eprintln!("[windowed ran] {:?}", report.ran_ids());
            assert!(
                report.ran_ids().contains(&"inv-frontend-bounds-rendered"),
                "windowed non-vacuity: inv-frontend-bounds-rendered must run when a window is \
                 attached (ran: {:?}, deselected: {:?})",
                report.ran_ids(),
                report.deselected.iter().map(|d| d.0).collect::<Vec<_>>(),
            );
        }
    }

    /// Per-sequence ENGAGEMENT floor (F2): a required invariant that was
    /// selected every tick but `Skipped` on every tick observed nothing — it is
    /// selected, not exercised. Assert each id in [`ENGAGEMENT_FLOOR`] that
    /// this draw actually selected produced at least one NON-`Skipped`
    /// (gate-passed) verdict somewhere across the sequence. This is the
    /// "selected ≠ exercised with teeth" gate: without it a body that
    /// early-returns before its assertion (the old vacuous `Ok`, now
    /// `Skipped`) satisfies the floor while proving nothing.
    ///
    /// SCOPE: the floor covers only invariants that engage at ANY settled
    /// render (so every full_headless sequence, even a zero-transition one,
    /// exercises them). A blanket "every required invariant must engage per
    /// sequence" is UNSOUND — invariants gated on state a short sequence
    /// never reaches (editor mirror with no edit, toggle with no toggle, …)
    /// legitimately Skip across a whole sequence and would false-red.
    /// Sweeping the floor to those needs a process-global (cross-sequence)
    /// accumulator, deferred (see the audit's "validate on the two F1
    /// invariants first, then sweep").
    fn teardown(sut: Self, ref_state: ReferenceState) {
        let (sut, ref_state) = Self::end_case(sut, ref_state, Self::check_invariants);
        let ledger = sut.engaged.borrow();
        // Weights-spike telemetry: one machine-parseable per-case line
        // (`[pbt-telemetry] {json}`) from the accumulated transitions + this
        // ledger + the drawn wiring. Flag-gated, so a default run emits
        // nothing.
        if super::telemetry::telemetry_enabled() {
            let tele = sut.telemetry.borrow();
            let line = super::telemetry::build_line(
                tele.case_index,
                &ref_state.harness.wiring,
                &tele.kinds,
                &tele.micros,
                &ledger,
            );
            super::telemetry::emit(&line);
        }
        // Observe-only vacuity dashboard (telemetry sweep): one line per
        // sequence, `<id>=<engaged>/<total>` for EVERY invariant that ran this
        // sequence. `engaged=0` (i.e. `0/N`) flags an always-`Skipped`
        // invariant — a vacuity candidate — even for ids outside the scoped
        // engagement floor. Greppable via `[engagement summary]`.
        //
        // Catalogued-but-never-selected ids are listed too, as `=deselected`.
        // The ledger is fed from `report.ran`, so a `Needs`-gated invariant
        // this draw never selected leaves NO trace in it — and an id simply
        // missing from the line is indistinguishable from one nobody wired. A
        // draw that never selects an invariant is legitimate; a reader
        // concluding the run covered it is not.
        let selected: std::collections::BTreeSet<&str> = ledger.keys().copied().collect();
        let deselected: Vec<String> = super::catalog::composed_invariant_catalog()
            .iter()
            .map(|inv| inv.id().0)
            .filter(|id| !selected.contains(id))
            .map(|id| format!("{id}=deselected"))
            .collect();
        eprintln!(
            "[engagement summary] {}",
            ledger
                .iter()
                .map(|(id, t)| format!("{id}={}/{}", t.engaged, t.engaged + t.skipped))
                .chain(deselected)
                .collect::<Vec<_>>()
                .join(" ")
        );
        // The engaged SET (ids with ≥1 non-`Skipped` verdict) drives the floor.
        let engaged: std::collections::BTreeSet<&'static str> = ledger
            .iter()
            .filter(|(_, t)| t.engaged > 0)
            .map(|(id, _)| *id)
            .collect();
        // Only draws that actually SELECT the invariant owe engagement — a
        // Loro-only draw with no renderer never selects the viewmodel ones.
        let required: std::collections::BTreeSet<&'static str> = S::required_invariants(&ref_state)
            .into_iter()
            .map(|id| id.0)
            .collect();
        let unengaged = engagement_floor_violations(&S::engagement_floor(), &engaged, &required);
        assert!(
            unengaged.is_empty(),
            "non-vacuity (engagement): invariant(s) were selected but never produced a \
             non-Skipped (gate-passed) verdict across the whole sequence — selected, never \
             exercised with teeth: {unengaged:?} (engaged: {:?})",
            engaged.iter().collect::<Vec<_>>(),
        );
    }
}

/// Env-gated (`HOLON_PBT_DUMP_DB`) failure-tick diagnostic. On a hard invariant
/// divergence, dump the live `block` matview snapshot vs the `block_raw` base
/// snapshot and report every id whose matview row-count differs from its base
/// row-count — the signature of the Turso IVM over-count (the matview carries a
/// duplicate/extra row the PK-unique `block_raw` cannot). Turso keeps its IVM
/// operator state in internal btrees (not SQL-exposed), so matview-vs-base row
/// divergence is the observable evidence. In-tree debugging affordance; the
/// call site is env-gated so default runs are byte-identical.
fn dump_matview_vs_base<S: ComposedSlice>(sut: &ComposedSut<S>) {
    let (matview, base) = sut.rt.block_on(async {
        (
            sut.caps.live_block_snapshot().await,
            sut.caps.block_raw_snapshot().await,
        )
    });
    let mut mv_counts: BTreeMap<EntityUri, usize> = BTreeMap::new();
    for b in &matview {
        *mv_counts.entry(b.id.clone()).or_default() += 1;
    }
    let mut base_counts: BTreeMap<EntityUri, usize> = BTreeMap::new();
    for b in &base {
        *base_counts.entry(b.id.clone()).or_default() += 1;
    }
    eprintln!(
        "[HOLON_PBT_DUMP_DB] block matview rows={} block_raw rows={}",
        matview.len(),
        base.len()
    );
    let mut ids: BTreeSet<&EntityUri> = BTreeSet::new();
    ids.extend(mv_counts.keys());
    ids.extend(base_counts.keys());
    let mut any = false;
    for id in ids {
        let mv = mv_counts.get(id).copied().unwrap_or(0);
        let bc = base_counts.get(id).copied().unwrap_or(0);
        if mv != bc {
            any = true;
            let base_parent = base
                .iter()
                .find(|b| &b.id == id)
                .map(|b| b.parent_id.to_string())
                .unwrap_or_else(|| "<absent-in-base>".into());
            eprintln!(
                "[HOLON_PBT_DUMP_DB] DIVERGENT id={id} matview_rows={mv} base_rows={bc} \
                 base_parent_id={base_parent}"
            );
            for (i, b) in matview.iter().filter(|b| &b.id == id).enumerate() {
                eprintln!(
                    "[HOLON_PBT_DUMP_DB]   matview[{i}] parent_id={} content={:?}",
                    b.parent_id, b.content
                );
            }
        }
    }
    if !any {
        eprintln!(
            "[HOLON_PBT_DUMP_DB] no per-id matview/base row-count divergence in this \
             snapshot pair (over-count may be field-level or org-store only)"
        );
    }
    // Field-level (parent_id) divergence: a matview row whose parent_id differs
    // from the PK-unique base row for the same id localizes a PROJECTION bug
    // (matview mis-maintained a re-parent delta); agreement instead points the
    // wrong-parent UPSTREAM (write authority / org-writeback), NOT the matview.
    // Also list every id parented under `block:journals` — the phantom target.
    let base_parent: BTreeMap<&EntityUri, &EntityUri> =
        base.iter().map(|b| (&b.id, &b.parent_id)).collect();
    for b in &matview {
        if let Some(bp) = base_parent.get(&b.id)
            && *bp != &b.parent_id
        {
            eprintln!(
                "[HOLON_PBT_DUMP_DB] PARENT-DIVERGE id={} matview_parent={} base_parent={} \
                     (projection mis-maintained the re-parent)",
                b.id, b.parent_id, bp
            );
        }
    }
    for b in &base {
        if b.parent_id.as_str() == "block:journals" {
            eprintln!(
                "[HOLON_PBT_DUMP_DB] JOURNALS-PARENTED (base) id={} content={:?} — write \
                 authority itself has this under journals",
                b.id, b.content
            );
        }
    }
}

/// Gherkin `Then`-assertion bridge: a `ComposedSut` evaluates the assert
/// vocabulary (`widget contains`, `focus is on`) against its composed cap
/// surface via
/// [`evaluate_assertion_caps`](crate::pbt::fixtures::assert::evaluate_assertion_caps),
/// reusing the same `rt`/`caps`/`resolver` the PBT path drives. This is what
/// lets the deterministic `.feature` replays run over the composed SUT instead
/// of `E2ESut` — so gherkin becomes one more way to steer the ONE PBT, with the
/// full composed catalog still checked every tick (`replay_steps` calls
/// `check_invariants`).
impl<S: ComposedSlice> crate::pbt::fixtures::FixtureAssertable for ComposedSut<S> {
    fn evaluate_assert(
        &self,
        assertion: &crate::pbt::fixtures::assert::Assertion,
        ref_state: &ReferenceState,
    ) -> Result<(), String> {
        self.rt
            .block_on(crate::pbt::fixtures::assert::evaluate_assertion_caps(
                assertion,
                ref_state,
                &self.caps,
                &self.resolver,
            ))
    }
}

/// Creates the dispatch hold kept from landing, as one tick's reconcile sees
/// them.
#[derive(Debug, Clone, Copy)]
struct HeldCreates {
    parked: usize,
    /// Parked runs of any other op. A create queued behind one (a split behind
    /// the held write it follows) mints nothing until the release.
    parked_other: usize,
    /// Failed since the previous tick.
    newly_failed: usize,
}

/// Pair this tick's unmapped synthetic creates 1:1 with the real ids the SUT
/// minted. A parked create stays unpaired until a later tick lands it; a
/// failed one never lands, so its synthetic moves into `failed_synthetics`.
fn pair_synthetic_creates(
    synthetic: Vec<EntityUri>,
    real_new: Vec<EntityUri>,
    held: HeldCreates,
    failed_synthetics: &mut BTreeSet<EntityUri>,
    context: impl FnOnce() -> String,
) -> Vec<(EntityUri, EntityUri)> {
    let synthetic: Vec<EntityUri> = synthetic
        .into_iter()
        .filter(|id| !failed_synthetics.contains(id))
        .collect();
    let withheld = held.parked + held.newly_failed;
    if held.parked_other > 0 && withheld == 0 && real_new.is_empty() {
        return Vec::new();
    }
    assert!(
        withheld == 0 || real_new.is_empty(),
        "per-tick reconcile: {held:?} create(s) and new real ids {real_new:?} in one tick \
         cannot be paired with syn={synthetic:?}"
    );
    assert_eq!(
        synthetic.len(),
        real_new.len() + withheld,
        "per-tick reconcile: one synthetic per minted real id (syn={synthetic:?}, \
         real={real_new:?}, {held:?}); {}",
        context()
    );
    if held.newly_failed == 0 {
        return synthetic.into_iter().zip(real_new).collect();
    }
    assert_eq!(
        held.parked, 0,
        "per-tick reconcile: a parked and a failed create in one tick cannot be told apart \
         (syn={synthetic:?})"
    );
    failed_synthetics.extend(synthetic);
    Vec::new()
}

/// Where a check panics on a divergence. The process's panic hook records that
/// panic as a crash, so a run that catches it and goes on models it there.
pub fn divergence_site() -> String {
    divergence_panic(None)
}

fn divergence_panic(message: Option<String>) -> String {
    divergence_panic_site(message)
}

/// `#[track_caller]`, so its panic and its `Location::caller` both report the
/// one call in [`divergence_panic`].
#[track_caller]
fn divergence_panic_site(message: Option<String>) -> String {
    if let Some(message) = message {
        panic!("{message}");
    }
    let site = std::panic::Location::caller();
    format!("{}:{}:{}", site.file(), site.line(), site.column())
}

#[cfg(test)]
mod pairing_tests {
    use std::collections::BTreeSet;

    use holon_api::EntityUri;

    use super::HeldCreates;
    use super::pair_synthetic_creates;

    fn uri(s: &str) -> EntityUri {
        EntityUri::parse(s).unwrap()
    }

    #[test]
    fn a_failed_create_does_not_block_a_later_tick_pairing() {
        let mut failed = BTreeSet::new();
        let s1 = uri("block:syn-1");
        let s2 = uri("block:syn-2");
        let r2 = uri("block:real-2");

        let tick1 = pair_synthetic_creates(
            vec![s1.clone()],
            vec![],
            HeldCreates {
                parked: 0,
                parked_other: 0,
                newly_failed: 1,
            },
            &mut failed,
            String::new,
        );
        assert!(tick1.is_empty());

        let tick2 = pair_synthetic_creates(
            vec![s1, s2.clone()],
            vec![r2.clone()],
            HeldCreates {
                parked: 0,
                parked_other: 0,
                newly_failed: 0,
            },
            &mut failed,
            String::new,
        );
        assert_eq!(tick2, vec![(s2, r2)]);
    }

    #[test]
    fn a_create_queued_behind_a_parked_run_pairs_at_the_release() {
        let mut failed = BTreeSet::new();
        let s1 = uri("block:syn-1");
        let r1 = uri("block:real-1");

        let held = pair_synthetic_creates(
            vec![s1.clone()],
            vec![],
            HeldCreates {
                parked: 0,
                parked_other: 1,
                newly_failed: 0,
            },
            &mut failed,
            String::new,
        );
        assert!(held.is_empty());

        let released = pair_synthetic_creates(
            vec![s1.clone()],
            vec![r1.clone()],
            HeldCreates {
                parked: 0,
                parked_other: 0,
                newly_failed: 0,
            },
            &mut failed,
            String::new,
        );
        assert_eq!(released, vec![(s1, r1)]);
    }
}

#[cfg(test)]
mod unheld_history_tests {
    use proptest::prelude::*;

    use super::UnheldHistory;

    #[derive(Clone, Copy, Debug)]
    enum Step {
        Create,
        Reboot,
        HeldReboot,
        Release,
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            3 => Just(Step::Create),
            1 => Just(Step::Reboot),
            1 => Just(Step::HeldReboot),
            1 => Just(Step::Release),
        ]
    }

    proptest! {
        /// The floor `ui_creates - unheld` equals the creates the database the
        /// app runs on holds: the file keeps its own, every boot under the hold
        /// starts an empty memory database, and the release drops them all.
        #[test]
        fn the_floor_counts_the_creates_of_the_current_database(
            steps in prop::collection::vec(step(), 0..40),
        ) {
            let mut unheld = UnheldHistory::default();
            let (mut ui_creates, mut in_file, mut in_memory) = (0, 0, None::<usize>);
            for step in steps {
                match (step, in_memory) {
                    (Step::Create, None) => { ui_creates += 1; in_file += 1; }
                    (Step::Create, Some(n)) => { ui_creates += 1; in_memory = Some(n + 1); }
                    (Step::Reboot, None) => unheld.note_boot(false, ui_creates),
                    (Step::Reboot, Some(_)) | (Step::HeldReboot, None) => {
                        in_memory = Some(0);
                        unheld.note_boot(true, ui_creates);
                    }
                    (Step::Release, Some(_)) => {
                        in_memory = None;
                        unheld.note_boot(false, ui_creates);
                    }
                    // The SUT and the reference assert against a second hold and a release without one.
                    (Step::HeldReboot, Some(_)) | (Step::Release, None) => continue,
                }
                let held = in_memory.unwrap_or(in_file);
                prop_assert_eq!(ui_creates - unheld.by_current_database, held);
            }
        }
    }
}

#[cfg(test)]
mod engagement_floor_tests {
    use std::collections::BTreeSet;

    use super::ENGAGEMENT_FLOOR;
    use super::engagement_floor_violations;

    /// The exact "selected ≠ exercised" case the shipped keystone gate MASKS:
    /// an `ENGAGEMENT_FLOOR` invariant that this draw SELECTED (present in
    /// `required`) but that only ever returned `Skipped` (absent from
    /// `engaged`) MUST violate the floor. Without this, the un-blinded F1
    /// invariants could early-return `Skipped` on every tick and still pass —
    /// the vacuity the floor exists to catch.
    #[test]
    fn floor_fails_when_selected_but_never_engaged() {
        let id = ENGAGEMENT_FLOOR[0];
        let required: BTreeSet<&str> = [id].into_iter().collect();
        let engaged: BTreeSet<&str> = BTreeSet::new();
        assert_eq!(
            engagement_floor_violations(ENGAGEMENT_FLOOR, &engaged, &required),
            vec![id]
        );
    }

    /// A single non-`Skipped` verdict somewhere in the sequence satisfies it.
    #[test]
    fn floor_passes_when_engaged() {
        let id = ENGAGEMENT_FLOOR[0];
        let required: BTreeSet<&str> = [id].into_iter().collect();
        let engaged: BTreeSet<&str> = [id].into_iter().collect();
        assert!(engagement_floor_violations(ENGAGEMENT_FLOOR, &engaged, &required).is_empty());
    }

    /// A draw that never SELECTED the invariant (a Loro-only draw with no
    /// renderer) owes no engagement — the floor must not false-red there.
    #[test]
    fn floor_ignores_unselected_invariants() {
        let required: BTreeSet<&str> = BTreeSet::new();
        let engaged: BTreeSet<&str> = BTreeSet::new();
        assert!(engagement_floor_violations(ENGAGEMENT_FLOOR, &engaged, &required).is_empty());
    }

    /// A slice-contributed floor id behaves like a shared one. The two-instance
    /// slice adds `inv-two-writer-peer-writes-land` when its two-writer
    /// alphabet is drawable: that invariant sits in the SELECTION floor
    /// permanently, so without an engagement entry a whole run could select it
    /// on every tick, `Skipped` it on every tick, and still pass.
    #[test]
    fn a_slice_contributed_floor_id_is_enforced_like_a_shared_one() {
        let id = "inv-two-writer-peer-writes-land";
        let floor: Vec<&'static str> = [ENGAGEMENT_FLOOR, &[id]].concat();
        let required: BTreeSet<&str> = [id].into_iter().collect();
        let engaged: BTreeSet<&str> = BTreeSet::new();
        assert_eq!(
            engagement_floor_violations(&floor, &engaged, &required),
            vec![id]
        );
    }
}
