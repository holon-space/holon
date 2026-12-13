//! Whole-vault replication between two devices of one owner, on the real
//! stack: twin carriers of a fixed id minted offline on both devices, a page
//! deleted while the peer writes in it, and the org projection with ingest on
//! the owner side only.
//!
//! Each test runs its static examples first, then random cases, through the
//! same properties. A property that fails names the ids it lost.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use holon_api::EntityUri;
use holon_api::Region;
use holon_integration_tests::pbt::composed::harness::ComposedSut;
use holon_integration_tests::pbt::composed::two_instance::SutPairSides;
use holon_integration_tests::pbt::composed::two_instance::TwoInstanceE2E;
use holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle;
use holon_integration_tests::pbt::composed::two_instance::TwoInstanceMachine;
use holon_integration_tests::pbt::composed::two_instance::boot_two_instances_with_receiver_caps;
use holon_integration_tests::pbt::composed::wide_e2e::WideHandle;
use holon_integration_tests::pbt::composed::wide_e2e::converge_handle;
use holon_integration_tests::pbt::composed::wide_e2e::wide_e2e_ref;
use holon_integration_tests::pbt::op_write_cap::IdResolver;
use holon_integration_tests::pbt::reference_state::ReferenceState;
use holon_integration_tests::pbt::sharing_state::RECEIVER_PRINCIPAL;
use holon_integration_tests::pbt::transitions::BlockToPage;
use holon_integration_tests::pbt::transitions::CreateBlockUnderFocus;
use holon_integration_tests::pbt::transitions::CreateFixedIdOffline;
use holon_integration_tests::pbt::transitions::DeletePage;
use holon_integration_tests::pbt::transitions::E2ETransition;
use holon_integration_tests::pbt::transitions::Indent;
use holon_integration_tests::pbt::transitions::NavigateFocus;
use holon_integration_tests::pbt::transitions::ReceiverCreateBlock;
use holon_integration_tests::pbt::transitions::ShareContainer;
use holon_integration_tests::pbt::transitions::SyncNow;
use holon_integration_tests::pbt::transitions::UndoLastMutation;
use holon_integration_tests::pbt::transitions::create_fixed_id_offline::TWIN_KEYS;
use holon_integration_tests::pbt::transitions::create_fixed_id_offline::twin_key_id;
use holon_integration_tests::pbt::transitions::create_fixed_id_offline::twin_key_ids;
use holon_integration_tests::pbt::transitions::delete_page::deletable_pages;
use holon_integration_tests::pbt::transitions::share_container::ROOT_SELECTOR;
use holon_pbt_core::capabilities::CapRegion;
use holon_pbt_core::capabilities::RefBlockTree;
use holon_pbt_core::capabilities::RefSharedView;
use holon_pbt_core::capabilities::SutBlockCreate;
use holon_pbt_core::capabilities::SutEditorMirrorWrite;
use holon_pbt_core::capabilities::SutFocusWrite;
use holon_pbt_core::capabilities::SutOrgRender;
use holon_pbt_core::capabilities::SutTwoInstance;
use holon_pbt_core::composition::CapMap;
use holon_pbt_core::invariant::InvariantResult;
use proptest::prelude::*;
use proptest::strategy::BoxedStrategy;
use proptest::test_runner::TestRunner;
use proptest_state_machine::ReferenceStateMachine;
use proptest_state_machine::StateMachineTest;

use super::TreeState;
use super::creation_pages;
use super::drive_to_sync_fixpoint;
use super::rt;
use super::write_tier_of;

const SETTLE: Duration = Duration::from_secs(15);

fn cases_budget(name: &str, env: &str, default: u32, max: u32) -> u32 {
    holon_integration_tests::pbt::composed::case_budget::composed_cases(name, env, default, max)
}

/// The two booted, paired instances with both cap maps, after the first
/// owner→receiver round.
struct Pair {
    owner_caps: CapMap,
    receiver_caps: CapMap,
    handle: Arc<TwoInstanceHandle>,
    two: Arc<dyn SutTwoInstance>,
    exclude: BTreeSet<EntityUri>,
}

impl Pair {
    async fn boot(ref_state: &ReferenceState) -> Self {
        let resolver = IdResolver::default();
        let (owner_caps, receiver_caps, handle, _) =
            boot_two_instances_with_receiver_caps(&resolver, ref_state).await;
        let two = owner_caps.expect::<dyn SutTwoInstance>();
        two.share_container("holon_tree", "receiver").await;
        drive_to_sync_fixpoint(&two, &handle).await;
        let exclude = owner_caps
            .expect::<dyn holon_pbt_core::capabilities::SutReceiverBackend>()
            .receiver_boot_block_ids()
            .await;
        Self {
            owner_caps,
            receiver_caps,
            handle,
            two,
            exclude,
        }
    }

    fn side(&self, owner: bool) -> &WideHandle {
        if owner {
            self.handle.owner()
        } else {
            self.handle.receiver()
        }
    }

    fn caps(&self, owner: bool) -> &CapMap {
        if owner {
            &self.owner_caps
        } else {
            &self.receiver_caps
        }
    }

    async fn state(&self, owner: bool) -> TreeState {
        self.handle.loro_tree_state(owner, &self.exclude).await
    }

    /// Page roots both sides hold, that both write tiers accept and that have
    /// a child, sorted.
    async fn shared_pages(&self) -> Vec<EntityUri> {
        let owner_state = self.state(true).await;
        let receiver_state = self.state(false).await;
        let owner_tier = write_tier_of(&self.handle, true).await;
        let receiver_tier = write_tier_of(&self.handle, false).await;
        let on_receiver: BTreeSet<EntityUri> = creation_pages(&receiver_state, &*receiver_tier)
            .into_iter()
            .collect();
        let mut pages: Vec<EntityUri> = creation_pages(&owner_state, &*owner_tier)
            .into_iter()
            .filter(|p| on_receiver.contains(p))
            .collect();
        pages.sort();
        assert!(
            pages.len() >= 2,
            "the paired seed must give at least two pages both sides can write under; got {pages:?}"
        );
        pages
    }

    /// A create through the side's own production create path, offline.
    async fn create(&self, owner: bool, parent: &EntityUri, content: &str, id: &EntityUri) {
        self.caps(owner)
            .expect::<dyn SutBlockCreate>()
            .apply_create_under_focus(parent, content, Some(id))
            .await;
        converge_handle(self.side(owner), SETTLE).await;
    }

    async fn sync(&self) {
        drive_to_sync_fixpoint(&self.two, &self.handle).await;
    }
}

fn side_name(owner: bool) -> &'static str {
    if owner { "owner" } else { "receiver" }
}

// ─── Part 1: twin carriers of a fixed id ───────────────────────────────────
//
// Drawn by the slice's own machine plus the twin arm and the reverse round,
// which the slice gates off while a reverse round reds the open fixed-id boot
// collision. That collision also reds the whole catalog, so each case demands
// the verdicts of the twin invariants rather than a green catalog.

type Sut = ComposedSut<TwoInstanceE2E>;

const TWIN_INVARIANTS: [&str; 3] = [
    "inv-twin-key-one-sql-row",
    "inv-twin-key-fields-agree",
    "inv-twin-children-reachable",
];

/// The share and the first forward round every case starts from.
fn paired_prefix() -> [E2ETransition; 2] {
    [
        E2ETransition::ShareContainer(ShareContainer {
            selector: ROOT_SELECTOR.to_string(),
            principal: RECEIVER_PRINCIPAL.to_string(),
        }),
        E2ETransition::SyncNow(SyncNow {
            owner_to_receiver: true,
        }),
    ]
}

/// Both rounds, so each side holds the other's carriers.
fn closing_rounds() -> [E2ETransition; 2] {
    [false, true].map(|owner_to_receiver| E2ETransition::SyncNow(SyncNow { owner_to_receiver }))
}

/// The slice's machine, started paired, with the reverse round added.
struct PairedMachine;

fn paired_arms(state: &ReferenceState) -> Vec<(u32, BoxedStrategy<E2ETransition>)> {
    vec![
        (6, TwoInstanceMachine::transitions(state)),
        (
            2,
            Just(E2ETransition::SyncNow(SyncNow {
                owner_to_receiver: false,
            }))
            .boxed(),
        ),
    ]
}

impl ReferenceStateMachine for PairedMachine {
    type State = ReferenceState;
    type Transition = E2ETransition;

    fn init_state() -> BoxedStrategy<ReferenceState> {
        Just(
            paired_prefix()
                .iter()
                .fold(wide_e2e_ref(), TwoInstanceMachine::apply),
        )
        .boxed()
    }

    fn transitions(state: &ReferenceState) -> BoxedStrategy<E2ETransition> {
        proptest::strategy::Union::new_weighted(paired_arms(state)).boxed()
    }

    fn preconditions(state: &ReferenceState, transition: &E2ETransition) -> bool {
        TwoInstanceMachine::preconditions(state, transition)
    }

    fn apply(state: ReferenceState, transition: &E2ETransition) -> ReferenceState {
        TwoInstanceMachine::apply(state, transition)
    }
}

/// [`PairedMachine`] with the twin arm added.
struct TwinMachine;

impl ReferenceStateMachine for TwinMachine {
    type State = ReferenceState;
    type Transition = E2ETransition;

    fn init_state() -> BoxedStrategy<ReferenceState> {
        PairedMachine::init_state()
    }

    fn transitions(state: &ReferenceState) -> BoxedStrategy<E2ETransition> {
        let mut arms = paired_arms(state);
        if let validated::Validated::Good(Some(arm)) = holon_pbt_core::weighted_arm::<
            _,
            CreateFixedIdOffline,
            E2ETransition,
        >(state, 1, E2ETransition::from)
        {
            arms.push((10, arm.1));
        }
        proptest::strategy::Union::new_weighted(arms).boxed()
    }

    fn preconditions(state: &ReferenceState, transition: &E2ETransition) -> bool {
        TwoInstanceMachine::preconditions(state, transition)
    }

    fn apply(state: ReferenceState, transition: &E2ETransition) -> ReferenceState {
        TwoInstanceMachine::apply(state, transition)
    }
}

/// One write of `entry` under `key` on one side, offline; `mint` makes the
/// side's own carrier of `key` first.
fn twin_write(
    state: &ReferenceState,
    owner: bool,
    key: usize,
    entry: &str,
    mint: bool,
) -> E2ETransition {
    let (path, title) = TWIN_KEYS[key];
    let parent = state
        .blocks_delivered_to_receiver()
        .into_iter()
        .find(|b| !twin_key_ids().contains(b))
        .expect("the forward round delivers at least one block to mint the key under");
    E2ETransition::CreateFixedIdOffline(CreateFixedIdOffline {
        owner,
        key: twin_key_id(path),
        key_title: title.to_string(),
        key_parent: parent,
        mint,
        entry: EntityUri::block(entry),
        entry_content: format!("written on the {}", side_name(owner)),
    })
}

/// One explicit case: both sides mint `key` under the same parent in one
/// offline window and write `entries` children each.
fn both_mint(state: &ReferenceState, key: usize, entries: [&[&str]; 2]) -> Vec<E2ETransition> {
    let mut steps = Vec::new();
    for (side, ids) in [true, false].into_iter().zip(entries) {
        for (n, id) in ids.iter().enumerate() {
            steps.push(twin_write(state, side, key, id, n == 0));
        }
    }
    steps
}

fn sync_now(owner_to_receiver: bool) -> E2ETransition {
    E2ETransition::SyncNow(SyncNow { owner_to_receiver })
}

/// The drain arm's static examples beyond [`twin_examples`]. The owner's peer
/// id is the smaller, so its carrier is canonical: (ii) the receiver writes
/// under its own carrier, the loser, after the owner drained; (iii) the
/// receiver rejoins after the owner drained and wrote on; (iv) the receiver's
/// carrier holds two entries when the owner's carrier, minted later and
/// smaller, reaches it.
fn drain_examples() -> Vec<fn(&ReferenceState) -> Vec<E2ETransition>> {
    vec![
        |s| {
            let mut steps = both_mint(s, 1, [&["drain-ii-a"], &["drain-ii-b", "drain-ii-c"]]);
            steps.push(sync_now(false));
            steps.push(twin_write(s, false, 1, "drain-ii-d", false));
            steps
        },
        |s| {
            let mut steps = both_mint(s, 0, [&["drain-iii-a"], &["drain-iii-b"]]);
            steps.push(sync_now(false));
            steps.push(twin_write(s, true, 0, "drain-iii-c", false));
            steps
        },
        |s| {
            vec![
                twin_write(s, false, 0, "drain-iv-a", true),
                twin_write(s, false, 0, "drain-iv-b", false),
                twin_write(s, true, 0, "drain-iv-c", true),
                sync_now(true),
            ]
        },
    ]
}

/// The static examples: (i) both sides write one entry under the same day;
/// three entries split over the twins of a page key.
fn twin_examples() -> Vec<fn(&ReferenceState) -> Vec<E2ETransition>> {
    vec![
        |s| both_mint(s, 0, [&["twin-entry-a"], &["twin-entry-b"]]),
        |s| both_mint(s, 1, [&["twin-entry-c", "twin-entry-d"], &["twin-entry-e"]]),
    ]
}

/// Drive the prefix, `steps` and the closing rounds through the harness. After
/// every step it demands the verdicts of all three twin invariants: a P1b or
/// P1d red panics at once, P1a's reds are collected so they never end the case.
/// With `drain`, both sides drain and re-assert after every step, and a P1a
/// red panics too.
fn run_twin_case(
    steps: &dyn Fn(&ReferenceState) -> Vec<E2ETransition>,
    drain: bool,
) -> TwinVerdicts {
    let mut ref_state = wide_e2e_ref();
    let mut sut = <Sut as StateMachineTest>::init_test(&ref_state);
    let apply = |sut: Sut, ref_state: &mut ReferenceState, t: E2ETransition| -> Sut {
        assert!(
            TwoInstanceMachine::preconditions(ref_state, &t),
            "{t:?} violates its precondition against the model"
        );
        *ref_state = TwoInstanceMachine::apply(ref_state.clone(), &t);
        <Sut as StateMachineTest>::apply(sut, ref_state, t)
    };
    for t in paired_prefix() {
        sut = apply(sut, &mut ref_state, t);
    }
    sut.runtime().block_on(async {
        for owner in [true, false] {
            for key in twin_key_ids() {
                let carriers = sut.handle().carrier_children(owner, &key).await;
                assert!(
                    carriers.is_empty(),
                    "twin key {key} is already held after the paired prefix (owner: {owner}): \
                     it collides with a boot-seeded id, so its reds would mix with the boot collision"
                );
            }
        }
    });
    let drawn = steps(&ref_state);
    let mut p1a_reds = Vec::new();
    let mut drained = 0;
    for (i, t) in drawn.iter().cloned().chain(closing_rounds()).enumerate() {
        sut = apply(sut, &mut ref_state, t);
        if drain {
            drained += sut
                .runtime()
                .block_on(drain_and_reassert(sut.handle(), i, &drawn));
        }
        let report = sut.run_report_now(&ref_state);
        let verdicts = TWIN_INVARIANTS.map(|id| {
            report
                .ran
                .iter()
                .find(|(ran, _)| ran.0 == id)
                .map(|(_, r)| r.clone())
                .unwrap_or_else(|| {
                    panic!(
                        "{id} did not run against the two-instance CapMap; deselected: {:?}",
                        report.deselected
                    )
                })
        });
        for (id, verdict) in TWIN_INVARIANTS[..2].iter().zip(&verdicts) {
            assert!(
                !matches!(verdict, InvariantResult::Fail(_)),
                "{id} after step {i}: {verdict:?}\nsteps: {drawn:?}"
            );
        }
        if let InvariantResult::Fail(msg) = &verdicts[2] {
            assert!(
                !drain,
                "{} under the drain, after step {i}: {msg}\nsteps: {drawn:?}",
                TWIN_INVARIANTS[2]
            );
            let keys: Vec<&str> = TWIN_KEYS
                .iter()
                .map(|(path, _)| *path)
                .filter(|path| msg.contains(twin_key_id(path).as_str()))
                .collect();
            p1a_reds.push(format!(
                "drawn twin key {}, after step {i}: {msg}",
                keys.join(" ")
            ));
        }
    }
    let owner_rows = sut.runtime().block_on(sut.handle().side_block_raw(true));
    let twins = sut.runtime().block_on(async {
        let mut twins = 0;
        for owner in [true, false] {
            for key in twin_key_ids() {
                if sut.handle().carrier_children(owner, &key).await.len() > 1 {
                    twins += 1;
                }
            }
        }
        twins
    });
    TwinVerdicts {
        drawn,
        twins,
        drained,
        owner_rows,
        p1a_reds,
    }
}

struct TwinVerdicts {
    drawn: Vec<E2ETransition>,
    twins: usize,
    drained: usize,
    owner_rows: Vec<holon_api::Block>,
    p1a_reds: Vec<String>,
}

/// Both sides drain, then re-assert, then settle. A drain never lowers a key's
/// carrier count, and a second drain right after writes nothing. Returns the
/// drain moves.
async fn drain_and_reassert(
    handle: &TwoInstanceHandle,
    step: usize,
    drawn: &[E2ETransition],
) -> usize {
    let mut moved = 0;
    for owner in [true, false] {
        let side = side_name(owner);
        let mut before = Vec::new();
        for key in twin_key_ids() {
            before.push(handle.carrier_children(owner, &key).await.len());
        }
        moved += handle.drain_twins(owner).await;
        assert_eq!(
            handle.drain_twins(owner).await,
            0,
            "a second {side} drain after step {step} wrote ops\nsteps: {drawn:?}"
        );
        for (key, before) in twin_key_ids().into_iter().zip(before) {
            let after = handle.carrier_children(owner, &key).await.len();
            assert!(
                after >= before,
                "the {side} drain after step {step} took {key} from {before} to {after} carriers\nsteps: {drawn:?}"
            );
        }
        handle.reassert_unseen(owner).await;
    }
    handle.settle_both().await;
    moved
}

/// Part 1, "today" arm (no drain). P1b (`inv-twin-key-one-sql-row`) and P1d
/// (`inv-twin-key-fields-agree`) must hold in every case. P1a
/// (`inv-twin-children-reachable`) is judged in every case too, and its reds
/// are reported together at the end, naming the children out of reach.
#[test]
fn fixed_id_twins_keep_every_child_reachable_without_a_drain() {
    let mut cases: Vec<TwinVerdicts> = twin_examples()
        .into_iter()
        .map(|example| run_twin_case(&example, false))
        .collect();
    let examples = cases.len();
    let mut runner = TestRunner::new(proptest::test_runner::Config {
        cases: cases_budget("fixed_id_twins", "TWIN_CASES", 2, 8),
        failure_persistence: None,
        ..proptest::test_runner::Config::default()
    });
    let drawn = std::cell::RefCell::new(Vec::new());
    runner
        .run(&TwinMachine::sequential_strategy(1..8), |(_, steps, _)| {
            drawn
                .borrow_mut()
                .push(run_twin_case(&|_| steps.clone(), false));
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
    cases.extend(drawn.into_inner());

    let random_twins = cases[examples..].iter().filter(|c| c.twins > 0).count();
    eprintln!(
        "[twins] {} case(s), {} random case(s) made a twin",
        cases.len(),
        random_twins
    );
    for case in &cases[..examples] {
        assert!(
            case.twins > 0,
            "a static example made no twin, so it judged nothing: {:?}",
            case.drawn
        );
    }
    let lost: Vec<String> = cases
        .iter()
        .filter(|c| !c.p1a_reds.is_empty())
        .map(|c| format!("{}\nsteps: {:?}", c.p1a_reds.join("\n"), c.drawn))
        .collect();
    assert!(lost.is_empty(), "{}", lost.join("\n"));
}

/// Part 1, drain arm (P1c). Both sides drain twin carriers and re-assert after
/// every step: P1a, P1b and P1d hold at every step, no carrier goes, a second
/// drain writes nothing, and an undo after a drain takes back the user's own
/// last entry, never the drain move.
#[test]
fn fixed_id_twins_keep_every_child_reachable_under_the_drain() {
    let mut cases: Vec<TwinVerdicts> = twin_examples()
        .into_iter()
        .chain(drain_examples())
        .map(|example| run_twin_case(&example, true))
        .collect();
    let undo = run_twin_case(
        &|s| {
            let mut steps = both_mint(s, 1, [&["drain-undo-a"], &["drain-undo-b"]]);
            steps.push(sync_now(false));
            steps.push(E2ETransition::UndoLastMutation(UndoLastMutation));
            steps
        },
        true,
    );
    let parent_of = |id: &str| {
        undo.owner_rows
            .iter()
            .find(|b| b.id == EntityUri::block(id))
            .map(|b| b.parent_id.clone())
    };
    assert_eq!(
        (parent_of("drain-undo-a"), parent_of("drain-undo-b")),
        (None, Some(twin_key_id(TWIN_KEYS[1].0))),
        "the owner's undo after its drain must take back its own last entry and keep the drained one"
    );
    cases.push(undo);
    for case in &cases {
        assert!(
            case.drained > 0,
            "a static example drained nothing, so it judged no drain: {:?}",
            case.drawn
        );
    }
    let examples = cases.len();
    let mut runner = TestRunner::new(proptest::test_runner::Config {
        cases: cases_budget("fixed_id_twins_drain", "TWIN_CASES", 2, 8),
        failure_persistence: None,
        ..proptest::test_runner::Config::default()
    });
    let drawn = std::cell::RefCell::new(Vec::new());
    runner
        .run(&TwinMachine::sequential_strategy(1..8), |(_, steps, _)| {
            drawn
                .borrow_mut()
                .push(run_twin_case(&|_| steps.clone(), true));
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
    cases.extend(drawn.into_inner());
    eprintln!(
        "[drain] {} case(s), {} random case(s) drained",
        cases.len(),
        cases[examples..].iter().filter(|c| c.drained > 0).count()
    );
}

/// One P1e case: an entry under the non-canonical twin carrier. While
/// offline, side `user_on_owner` drains, then deletes the entry or moves it
/// under the key's parent; the other side moves another entry away and back
/// until its lamport is `bump` past the user side's (none for 0), then drains.
#[derive(Debug, Clone)]
struct RaceWithDrain {
    user_on_owner: bool,
    delete: bool,
    bump: usize,
}

/// P1e: after both rounds, the drain and the re-assert, the entry is where the
/// user's op put it, on both sides. Returns the violations and the re-asserts.
fn run_race_with_drain(case: &RaceWithDrain) -> (Vec<String>, usize) {
    let mut ref_state = wide_e2e_ref();
    let mut sut = <Sut as StateMachineTest>::init_test(&ref_state);
    let apply = |sut: Sut, ref_state: &mut ReferenceState, t: E2ETransition| -> Sut {
        assert!(
            TwoInstanceMachine::preconditions(ref_state, &t),
            "{t:?} violates its precondition against the model"
        );
        *ref_state = TwoInstanceMachine::apply(ref_state.clone(), &t);
        <Sut as StateMachineTest>::apply(sut, ref_state, t)
    };
    for t in paired_prefix() {
        sut = apply(sut, &mut ref_state, t);
    }
    let mint = both_mint(&ref_state, 0, [&["race-entry-o"], &["race-entry-r"]]);
    let E2ETransition::CreateFixedIdOffline(first) = &mint[0] else {
        unreachable!("both_mint yields fixed-id creates")
    };
    let (key, page) = (first.key.clone(), first.key_parent.clone());
    for t in mint.into_iter().chain(closing_rounds()) {
        sut = apply(sut, &mut ref_state, t);
    }
    let user = case.user_on_owner;
    let entry = sut.runtime().block_on(async {
        let handle = sut.handle();
        let carriers = handle.carrier_children(user, &key).await;
        assert_eq!(
            carriers.len(),
            2,
            "both rounds made the twin of {key}: {carriers:?}"
        );
        let entry = carriers[1]
            .iter()
            .next()
            .unwrap_or_else(|| panic!("the extra carrier of {key} holds no entry: {carriers:?}"));
        let entry = EntityUri::parse(entry).expect("a stable id parses");
        let other = EntityUri::parse(
            carriers[0]
                .iter()
                .next()
                .expect("the canonical carrier holds an entry"),
        )
        .expect("a stable id parses");
        // Each side drains on receipt of the twin; the user acts after its own
        // drain and before it receives the other side's.
        handle.drain_twins(user).await;
        if case.delete {
            handle.delete_subtree_on(user, &entry).await;
        } else {
            handle.move_on(user, &entry, &page).await;
        }
        if case.bump > 0 {
            let target = handle.lamport_height(user).await + case.bump as u32;
            for round in 0.. {
                assert!(
                    round < 100,
                    "100 move pairs did not lift the lamport to {target}"
                );
                if handle.lamport_height(!user).await > target {
                    break;
                }
                handle.move_on(!user, &other, &page).await;
                handle.move_on(!user, &other, &key).await;
            }
        }
        assert!(
            handle.drain_twins(!user).await > 0,
            "the {} drain moved nothing",
            side_name(!user)
        );
        handle.settle_both().await;
        entry
    });
    for t in closing_rounds() {
        sut = apply(sut, &mut ref_state, t);
    }
    let reasserts = sut.runtime().block_on(async {
        let mut issued = 0;
        for owner in [true, false] {
            issued += sut.handle().reassert_unseen(owner).await;
        }
        sut.handle().settle_both().await;
        issued
    });
    for t in closing_rounds() {
        sut = apply(sut, &mut ref_state, t);
    }
    sut.runtime().block_on(async {
        let handle = sut.handle();
        let mut out = Vec::new();
        for owner in [true, false] {
            let side = side_name(owner);
            let owed = handle.reassert_unseen(owner).await;
            if owed > 0 {
                out.push(format!(
                    "{side}: {owed} re-assert(s) still owed after both rounds"
                ));
            }
            let row = handle
                .side_block_raw(owner)
                .await
                .into_iter()
                .find(|b| b.id == entry);
            match (case.delete, row) {
                (true, Some(row)) => out.push(format!(
                    "{side}: {entry}, deleted by the {} user, is back under {}",
                    side_name(user),
                    row.parent_id
                )),
                (false, None) => out.push(format!(
                    "{side}: {entry}, moved by the {} user under {page}, is gone",
                    side_name(user)
                )),
                (false, Some(row)) if row.parent_id != page => out.push(format!(
                    "{side}: {entry}, moved by the {} user under {page}, sits under {}",
                    side_name(user),
                    row.parent_id
                )),
                _ => {}
            }
        }
        (out, reasserts)
    })
}

fn race_with_drain() -> impl Strategy<Value = RaceWithDrain> {
    (any::<bool>(), any::<bool>(), 0..5usize).prop_map(|(user_on_owner, delete, bump)| {
        RaceWithDrain {
            user_on_owner,
            delete,
            bump,
        }
    })
}

/// P1e: a user's move or delete that a drain on the other side did not see
/// survives both rounds: the newest user op places the entry.
#[test]
fn a_users_move_or_delete_survives_a_drain_it_raced() {
    let examples = [
        RaceWithDrain {
            user_on_owner: true,
            delete: true,
            bump: 3,
        },
        RaceWithDrain {
            user_on_owner: false,
            delete: false,
            bump: 3,
        },
        RaceWithDrain {
            user_on_owner: true,
            delete: false,
            bump: 0,
        },
    ];
    let mut lost: Vec<String> = Vec::new();
    for case in &examples {
        let (violations, reasserts) = run_race_with_drain(case);
        eprintln!("[race] {case:?}: {reasserts} re-assert(s)");
        lost.extend(violations.into_iter().map(|v| format!("{v} ({case:?})")));
        // The bump lifts the drain's lamport past the user's op, so only the
        // re-assert can keep that op.
        if case.bump > 0 {
            assert!(
                reasserts > 0,
                "{case:?} issued no re-assert, so it judged no re-assert"
            );
        }
    }
    let mut runner = TestRunner::new(proptest::test_runner::Config {
        cases: cases_budget("race_with_drain", "RACE_CASES", 2, 8),
        failure_persistence: None,
        ..proptest::test_runner::Config::default()
    });
    let drawn = std::cell::RefCell::new(Vec::new());
    runner
        .run(&race_with_drain(), |case| {
            let (violations, reasserts) = run_race_with_drain(&case);
            eprintln!("[race] {case:?}: {reasserts} re-assert(s)");
            drawn
                .borrow_mut()
                .extend(violations.into_iter().map(|v| format!("{v} ({case:?})")));
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
    lost.extend(drawn.into_inner());
    assert!(lost.is_empty(), "{}", lost.join("\n"));
}

// ─── Part 2: a page deleted while the other side writes under it ──────────
//
// Each case is a drawn slice prefix, then one offline window: the other side
// writes under a shared page (some of it received by the deleting side first),
// the deleting side deletes that page before or after the raced writes, then
// both rounds. A structured draw: a free interleaving would make P2 vacuous.

/// The window of one case: who deletes, which page (an index into the
/// deletable pages at that point), how many entries the other side writes and
/// the deleting side receives before its delete (`seen`), how many it writes
/// without that receive (`raced`), and whether the delete precedes the raced
/// writes.
#[derive(Debug, Clone)]
struct DeleteWindow {
    deleter_is_owner: bool,
    page_pick: usize,
    seen: usize,
    raced: usize,
    delete_first: bool,
}

/// Steps that make a non-seed page with one child and carry it to the
/// receiver: the first host page under which the machine accepts them.
fn fresh_page(state: &ReferenceState, tag: &str) -> Vec<E2ETransition> {
    let origin = EntityUri::block(&format!("racepage-{tag}"));
    let child = EntityUri::block(&format!("racepage-child-{tag}"));
    state
        .predicted_sidebar_navigation_targets()
        .into_iter()
        .map(|host| {
            vec![
                E2ETransition::NavigateFocus(NavigateFocus {
                    region: Region::Main,
                    block_id: host,
                }),
                E2ETransition::CreateBlockUnderFocus(CreateBlockUnderFocus {
                    content: format!("Raced page {tag}"),
                    id: Some(origin.clone()),
                }),
                E2ETransition::CreateBlockUnderFocus(CreateBlockUnderFocus {
                    content: "under the raced page".into(),
                    id: Some(child.clone()),
                }),
                E2ETransition::Indent(Indent {
                    block_id: child.clone(),
                }),
                E2ETransition::BlockToPage(BlockToPage {
                    origin_id: origin.clone(),
                }),
                E2ETransition::SyncNow(SyncNow {
                    owner_to_receiver: true,
                }),
            ]
        })
        .find(|steps| fold_machine(state, steps).is_some())
        .expect("no sidebar page accepts a new child page")
}

/// `state` after `steps`, or `None` when a step violates its precondition.
fn fold_machine(state: &ReferenceState, steps: &[E2ETransition]) -> Option<ReferenceState> {
    steps.iter().try_fold(state.clone(), |s, t| {
        TwoInstanceMachine::preconditions(&s, t).then(|| TwoInstanceMachine::apply(s, t))
    })
}

fn delete_window(state: &ReferenceState, w: &DeleteWindow, tag: &str) -> Vec<E2ETransition> {
    let mut steps = Vec::new();
    let mut state = state.clone();
    if deletable_pages(&state).is_empty() {
        steps = fresh_page(&state, tag);
        state = fold_machine(&state, &steps).expect("fresh_page checked its steps");
    }
    let pages = deletable_pages(&state);
    assert!(
        !pages.is_empty(),
        "the fresh page did not become deletable: {steps:?}"
    );
    let page = pages[w.page_pick % pages.len()].clone();
    let write = |name: String| {
        let id = EntityUri::block(&format!("{name}-{tag}"));
        let content = format!("written offline {name}");
        if w.deleter_is_owner {
            E2ETransition::ReceiverCreateBlock(ReceiverCreateBlock {
                parent: page.clone(),
                content,
                id,
            })
        } else {
            E2ETransition::CreateBlockUnderFocus(CreateBlockUnderFocus {
                content,
                id: Some(id),
            })
        }
    };
    if !w.deleter_is_owner {
        steps.push(E2ETransition::NavigateFocus(NavigateFocus {
            region: Region::Main,
            block_id: page.clone(),
        }));
    }
    if w.seen > 0 {
        steps.extend((0..w.seen).map(|n| write(format!("seen-{n}"))));
        steps.push(E2ETransition::SyncNow(SyncNow {
            owner_to_receiver: !w.deleter_is_owner,
        }));
    }
    let delete = E2ETransition::DeletePage(DeletePage {
        owner: w.deleter_is_owner,
        page: page.clone(),
    });
    if w.delete_first {
        steps.push(delete.clone());
    }
    steps.extend((0..w.raced).map(|n| write(format!("raced-{n}"))));
    if !w.delete_first {
        steps.push(delete);
    }
    steps
}

/// The other side's writes under a deleted page that the deleting side had not
/// received when it deleted: `(entry, page, deleter)`.
fn raced_writes(state: &ReferenceState) -> Vec<(EntityUri, EntityUri, &'static str)> {
    let mut out = Vec::new();
    for d in &state.sharing.page_deletes {
        let mut under: BTreeSet<EntityUri> = BTreeSet::new();
        let mut frontier = vec![d.page.clone()];
        while let Some(b) = frontier.pop() {
            for child in state.sorted_children(&b) {
                if under.insert(child.clone()) {
                    frontier.push(child);
                }
            }
        }
        let writes = state
            .peer_writes_pending()
            .into_iter()
            .chain(state.peer_writes_delivered());
        let other_side: Vec<EntityUri> = if d.by_owner {
            let mut peer: Vec<(EntityUri, EntityUri)> =
                writes.map(|(id, w)| (id, w.parent)).collect();
            let mut found = Vec::new();
            loop {
                let before = found.len();
                peer.retain(|(id, parent)| {
                    let hit = parent == &d.page || under.contains(parent);
                    if hit {
                        under.insert(id.clone());
                        found.push(id.clone());
                    }
                    !hit
                });
                if found.len() == before {
                    break found;
                }
            }
        } else {
            under.into_iter().collect()
        };
        let deleter = if d.by_owner { "owner" } else { "receiver" };
        out.extend(
            other_side
                .into_iter()
                .filter(|id| !d.seen.contains(id))
                .map(|id| (id, d.page.clone(), deleter)),
        );
    }
    out
}

struct DeleteVerdict {
    drawn: Vec<E2ETransition>,
    raced: usize,
    lost: Vec<String>,
}

/// P2: every raced write is in each side's store, or a condition on that side
/// names it.
fn run_delete_case(
    prefix: &[E2ETransition],
    window: &dyn Fn(&ReferenceState) -> Vec<E2ETransition>,
) -> DeleteVerdict {
    let mut ref_state = wide_e2e_ref();
    let mut sut = <Sut as StateMachineTest>::init_test(&ref_state);
    let apply = |sut: Sut, ref_state: &mut ReferenceState, t: E2ETransition| -> Sut {
        assert!(
            TwoInstanceMachine::preconditions(ref_state, &t),
            "{t:?} violates its precondition against the model"
        );
        *ref_state = TwoInstanceMachine::apply(ref_state.clone(), &t);
        <Sut as StateMachineTest>::apply(sut, ref_state, t)
    };
    for t in paired_prefix().into_iter().chain(prefix.iter().cloned()) {
        sut = apply(sut, &mut ref_state, t);
    }
    let mut drawn = prefix.to_vec();
    let steps = window(&ref_state);
    drawn.extend(steps.iter().cloned());
    for t in steps.into_iter().chain(closing_rounds()) {
        sut = apply(sut, &mut ref_state, t);
    }
    let raced = raced_writes(&ref_state);
    let lost = sut.runtime().block_on(async {
        let mut lost = Vec::new();
        for owner in [true, false] {
            let side = side_name(owner);
            let rows = sut.handle().side_block_raw(owner).await;
            let conditions = sut.handle().conditions(owner).await;
            for (id, page, deleter) in &raced {
                let live = rows.iter().any(|b| &b.id == id);
                let named = conditions.iter().any(|c| c.contains(id.as_str()));
                if !live && !named {
                    lost.push(format!(
                        "{side}: {id}, written under {page} while the {deleter} deleted it, is \
                         gone and no condition names it; conditions: {conditions:?}"
                    ));
                }
            }
        }
        lost
    });
    DeleteVerdict {
        drawn,
        raced: raced.len(),
        lost,
    }
}

/// Part 2 (P2): after both rounds, every entry a side wrote under a page the
/// other side deleted in the same offline window is in the store or named by
/// a visible condition, on both sides. Expected red until the delete rule.
#[test]
fn an_entry_written_under_a_page_the_peer_deleted_is_kept_or_disclosed() {
    let examples = [
        DeleteWindow {
            deleter_is_owner: true,
            page_pick: 0,
            seen: 0,
            raced: 1,
            delete_first: false,
        },
        DeleteWindow {
            deleter_is_owner: false,
            page_pick: 0,
            seen: 1,
            raced: 2,
            delete_first: true,
        },
    ];
    let mut cases: Vec<DeleteVerdict> = examples
        .iter()
        .enumerate()
        .map(|(n, w)| run_delete_case(&[], &|s| delete_window(s, w, &format!("x{n}"))))
        .collect();
    let mut runner = TestRunner::new(proptest::test_runner::Config {
        cases: cases_budget("delete_during_edit", "DELETE_EDIT_CASES", 2, 8),
        failure_persistence: None,
        ..proptest::test_runner::Config::default()
    });
    let drawn = std::cell::RefCell::new(Vec::new());
    let window = (
        any::<bool>(),
        any::<usize>(),
        0usize..2,
        1usize..3,
        any::<bool>(),
    )
        .prop_map(
            |(deleter_is_owner, page_pick, seen, raced, delete_first)| DeleteWindow {
                deleter_is_owner,
                page_pick,
                seen,
                raced,
                delete_first,
            },
        );
    runner
        .run(
            &(PairedMachine::sequential_strategy(1..4), window),
            |((_, prefix, _), w)| {
                let n = drawn.borrow().len();
                drawn.borrow_mut().push(run_delete_case(&prefix, &|s| {
                    delete_window(s, &w, &format!("r{n}"))
                }));
                Ok(())
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
    cases.extend(drawn.into_inner());
    for case in &cases {
        assert!(
            case.raced > 0,
            "a case raced no write with the delete, so P2 judged nothing: {:?}",
            case.drawn
        );
    }
    let lost: Vec<String> = cases
        .iter()
        .filter(|c| !c.lost.is_empty())
        .map(|c| format!("{}\nsteps: {:?}", c.lost.join("\n"), c.drawn))
        .collect();
    assert!(lost.is_empty(), "[P2] {}", lost.join("\n"));
}

// ─── Part 3: the org projection ────────────────────────────────────────────
//
// P3a and P3b are slice invariants (`inv-pair-settle-writes-nothing`,
// `inv-receiver-org-render-fixed-point`). The stale-buffer case is a static
// example on its own: an editor save from an old base is no slice transition.

/// The receiver types into `id` through its editor, as a user would.
async fn type_on_receiver(pair: &Pair, id: &EntityUri, text: &str) {
    let state = pair.state(false).await;
    let focus = pair.receiver_caps.expect::<dyn SutFocusWrite>();
    focus
        .apply_navigate_focus(CapRegion::Main, &super::page_root(&state, id))
        .await;
    focus.apply_focus_editable_text(id).await;
    pair.receiver_caps
        .expect::<dyn SutEditorMirrorWrite>()
        .apply_type_chars(text)
        .await;
    converge_handle(pair.side(false), SETTLE).await;
}

fn content_of(state: &TreeState, id: &EntityUri) -> Option<String> {
    state.get(id.as_str()).map(|b| b.block.content.clone())
}

/// The stale-buffer example: the owner's editor saves a file from a base
/// older than the receiver's edit that already synced in. The receiver's edit
/// must survive, and the editor's own change must land.
#[test]
fn a_stale_editor_buffer_on_the_owner_keeps_the_receivers_synced_edit() {
    let ref_state = wide_e2e_ref();
    let violations = rt().block_on(async {
        let pair = Pair::boot(&ref_state).await;
        let page = pair.shared_pages().await[0].clone();
        let target = EntityUri::block("stale-buffer-target");
        pair.create(true, &page, "edited on the phone", &target).await;
        pair.sync().await;

        let frontend = pair.handle.owner().frontend().expect("owner frontend");
        let pairs = frontend.snapshot_org_render_pairs(&Default::default()).await;
        let holding: Vec<&(String, String, String)> = pairs
            .iter()
            .filter(|(_, disk, _)| disk.contains("edited on the phone"))
            .collect();
        assert_eq!(
            holding.len(),
            1,
            "exactly one owner org file must hold the target's text; got {:?}",
            holding.iter().map(|(p, _, _)| p).collect::<Vec<_>>()
        );
        let (path, base, _) = holding[0].clone();

        type_on_receiver(&pair, &target, " now").await;
        let phone_text = content_of(&pair.state(false).await, &target)
            .expect("the receiver holds the target after its edit");
        pair.sync().await;

        let stale = format!("{base}\n* written in a stale editor buffer\n");
        holon_filesystem::FileSystem::write(
            frontend.org_fs().as_ref(),
            std::path::Path::new(&path),
            stale.as_bytes(),
        )
        .await
        .unwrap_or_else(|e| panic!("the owner's editor save of {path}: {e}"));
        converge_handle(pair.side(true), SETTLE).await;
        pair.sync().await;

        let mut out = Vec::new();
        for owner in [true, false] {
            let side = side_name(owner);
            let state = pair.state(owner).await;
            let now = content_of(&state, &target);
            if now.as_deref() != Some(phone_text.as_str()) {
                out.push(format!(
                    "stale buffer {side}: {target} reads {now:?}, the receiver's synced edit was {phone_text:?}"
                ));
            }
            if !state
                .values()
                .any(|b| b.block.content == "written in a stale editor buffer")
            {
                out.push(format!(
                    "stale buffer {side}: the editor's new headline did not land"
                ));
            }
        }
        out
    });
    assert!(violations.is_empty(), "{}", violations.join("\n"));
}
