//! **The two-instance composed PBT** — the keystone's alphabet, catalog, and
//! kernel driven over TWO real Holon instances with a relay between them.
//!
//! Own binary (not a case of the keystone) because every case boots two full
//! sessions: bounded case count, short sequences, and a failure here localizes
//! to sharing rather than to the keystone's whole surface.
//!
//! @pbt kind slice
//! @pbt covers two-instance-share, two-instance-sync — one-way share and
//!   convergence over `SyncTransport` between two `compose_sut(full_headless)`
//!   sessions.
//!
//! ## The two red gates this file owns
//! - `two_instances_boot_with_distinct_peer_ids` (Inc0): the peer-id injection
//!   seam. Before it, both sessions read the process-global
//!   `HOLON_LORO_PEER_ID`, authored under the SAME peer id, and their CRDT
//!   histories could not converge. It also asserts the NEGATIVE: an unshared
//!   vault transports nothing — beside an executed-witness proving `sync_once`
//!   RAN and walked the replication set, so "nothing crossed" is a decision,
//!   not an absence of attempt.
//! - `one_way_share_converges_on_the_receiver` (Inc1): after a share and one
//!   round, every owner-exclusive block is in the receiver's store AND its org
//!   files, and both invariants RAN (they are in `report.ran`) rather than
//!   silently deselecting.
//! - `post_boot_create_reaches_the_receiver_on_the_next_round`: the layered
//!   localizer. It asserts at the owner's Loro tree, the receiver's Loro tree,
//!   and the receiver's SQL store, so a convergence regression names the side
//!   that lost the block instead of only reporting that it is gone.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::EntityUri;
use holon_integration_tests::pbt::composed::harness::ComposedSut;
use holon_integration_tests::pbt::composed::two_instance::TwoInstanceE2E;
use holon_integration_tests::pbt::composed::two_instance::boot_two_instances;
use holon_integration_tests::pbt::composed::two_instance::boot_two_instances_on;
use holon_integration_tests::pbt::composed::two_instance_transport::TransportChoice;
use holon_integration_tests::pbt::composed::wide_e2e::wide_e2e_ref;
use holon_integration_tests::pbt::op_write_cap::IdResolver;
use holon_org_format::OrgBlockExt;
use holon_pbt_core::capabilities::SutReceiverBackend;
use holon_pbt_core::capabilities::SutTwoInstance;
use holon_pbt_core::capabilities::SyncRoundWitness;
use holon_pbt_core::capabilities::SyncTransportKind;
use proptest_state_machine::StateMachineTest;

/// The property, after its static examples. Not `prop_state_machine!`: the
/// static examples run first through the same properties, and the run
/// discloses how often the draw reached an outside edit of a shared page.
/// Gate: nextest (holon-integration-tests, test binary `integration`).
#[test]
fn two_instance_composed_pbt() {
    use proptest::test_runner::Config;
    use proptest::test_runner::TestRunner;

    // Bounded: each case boots TWO full_headless sessions.
    let cases = holon_integration_tests::pbt::composed::case_budget::composed_cases(
        "two_instance_composed_pbt",
        "PROPTEST_CASES",
        3,
        8,
    );
    let mut config = proptest::test_runner::contextualize_config(Config {
        cases,
        max_shrink_iters: 50,
        failure_persistence: None,
        ..Config::default()
    });
    config.test_name = Some(concat!(module_path!(), "::two_instance_composed_pbt"));
    config.source_file = Some(file!());

    for (name, initial_state, transitions) in two_instance_static_examples() {
        eprintln!("[static example] running {name}");
        Sut::test_sequential(config.clone(), initial_state, transitions, None);
    }

    let reach = std::sync::atomic::AtomicUsize::new(0);
    let ends = std::sync::Mutex::new(BTreeMap::from(SHARE_END_STATES.map(|state| (state, 0))));
    let drawn = std::sync::atomic::AtomicUsize::new(0);
    let strategy = Machine::sequential_strategy(1..8);
    let mut runner = TestRunner::new(config.clone());
    let result = runner.run(&strategy, |(initial_state, transitions, seen_counter)| {
        reach.fetch_add(
            outside_edits_of_a_shared_page(&initial_state, &transitions),
            std::sync::atomic::Ordering::Relaxed,
        );
        for t in &transitions {
            if let E2ETransition::UnsharePage(end) = t {
                *ends
                    .lock()
                    .expect("no holder of the tally panics")
                    .get_mut(share_end_state(&end.file))
                    .expect("SHARE_END_STATES names every state") += 1;
            }
        }
        let case = drawn.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        eprintln!("[drawn case] {case} running, {} steps", transitions.len());
        Sut::test_sequential(config.clone(), initial_state, transitions, seen_counter);
        eprintln!("[drawn case] {case} green");
        Ok(())
    });
    eprintln!(
        "[reach] ExternalLineEdit on a shared page: {} drawn step(s) over {cases} case(s)",
        reach.into_inner()
    );
    eprintln!(
        "[reach] UnsharePage by state of the page's file: {:?} over {cases} case(s)",
        ends.into_inner().expect("no holder of the tally panics")
    );
    if let Err(e) = result {
        panic!("{e}\n{runner}");
    }
}

const SHARE_END_STATES: [&str; 6] = [
    "in step",
    "edited, seen",
    "edited, unseen",
    "not readable",
    "edited during the end",
    "pasted",
];

fn share_end_state(file: &FileAtShareEnd) -> &'static str {
    match file {
        FileAtShareEnd::InStep => SHARE_END_STATES[0],
        FileAtShareEnd::Edited { when, .. } => match when {
            EditAtShareEnd::Seen => SHARE_END_STATES[1],
            EditAtShareEnd::Unseen => SHARE_END_STATES[2],
            EditAtShareEnd::Unreadable => SHARE_END_STATES[3],
            EditAtShareEnd::DuringEnd => SHARE_END_STATES[4],
        },
        FileAtShareEnd::Pasted { .. } => SHARE_END_STATES[5],
    }
}

/// Drawn `ExternalLineEdit` steps whose document is a page the model shares
/// at that step.
fn outside_edits_of_a_shared_page(
    initial: &ReferenceState,
    transitions: &[E2ETransition],
) -> usize {
    let mut state = initial.clone();
    let mut count = 0;
    for t in transitions {
        if let E2ETransition::ExternalLineEdit(edit) = t
            && state
                .page_shares()
                .get(&edit.doc)
                .is_some_and(|share| share.ended.is_none())
        {
            count += 1;
        }
        state = Machine::apply(state, t);
    }
    count
}

/// Fixed cases the property runs before its random draws.
fn two_instance_static_examples() -> Vec<(&'static str, ReferenceState, Vec<E2ETransition>)> {
    vec![
        outside_edit_of_a_shared_page_reaches_the_receiver(),
        a_shared_container_is_equal_after_a_round(),
        outside_edits_in_a_row_are_shown_at_the_first_look(),
    ]
}

/// The owner shares the whole vault and one round runs: a type without an
/// entity must not make the two documents differ.
fn a_shared_container_is_equal_after_a_round() -> (&'static str, ReferenceState, Vec<E2ETransition>)
{
    (
        "a-shared-container-is-equal-after-a-round",
        wide_e2e_ref(),
        vec![
            E2ETransition::ShareContainer(ShareContainer {
                selector: ROOT_SELECTOR.to_string(),
                principal: RECEIVER_PRINCIPAL.to_string(),
            }),
            E2ETransition::SyncNow(SyncNow {
                owner_to_receiver: true,
            }),
        ],
    )
}

/// The owner shares a page, an outside editor adds a headline to that page's
/// file, a round runs, the editor changes the headline's text, and a second
/// round runs: after each round the receiver must read the model's text.
fn outside_edit_of_a_shared_page_reaches_the_receiver()
-> (&'static str, ReferenceState, Vec<E2ETransition>) {
    let initial = wide_e2e_ref();
    let page = initial
        .shareable_pages()
        .into_iter()
        .next()
        .expect("the booted owner holds a user page to share");
    let round = || {
        E2ETransition::SyncNow(SyncNow {
            owner_to_receiver: true,
        })
    };
    let [add, edit] = outside_line_then_its_edit(&initial, &page);
    (
        "outside-edit-of-a-shared-page-reaches-the-receiver",
        initial,
        vec![
            E2ETransition::SharePage(SharePage { page }),
            add,
            round(),
            edit,
            round(),
        ],
    )
}

/// The same two edits with nothing shared and no round between them: the view
/// of each step is judged right after its edit.
fn outside_edits_in_a_row_are_shown_at_the_first_look()
-> (&'static str, ReferenceState, Vec<E2ETransition>) {
    let initial = wide_e2e_ref();
    let edits =
        outside_line_then_its_edit(&initial, &holon_api::EntityUri::block("structural-page"));
    (
        "outside-edits-in-a-row-are-shown-at-the-first-look",
        initial,
        edits.into(),
    )
}

/// The view is read after the last clear before an edit, and the edit arrives
/// behind that read: the next check still judges the new text. Example-based,
/// because the harness clears before each step it drives, so no drawn sequence
/// has this order.
#[test]
fn a_check_judges_the_new_text_when_the_view_was_read_before_the_edit_arrived() {
    use holon_pbt_core::capabilities::SutWriteFaults;

    let mut ref_state = wide_e2e_ref();
    let [add, edit] =
        outside_line_then_its_edit(&ref_state, &holon_api::EntityUri::block("structural-page"));
    let sut = <Sut as StateMachineTest>::init_test(&ref_state);
    let sut = page_share_step(sut, &mut ref_state, add);
    <Sut as StateMachineTest>::check_invariants(&sut, &ref_state);

    ref_state = Machine::apply(ref_state, &edit);
    let E2ETransition::ExternalLineEdit(edit) = edit else {
        unreachable!("the second step is a line edit")
    };
    let owner = sut.handle().owner().frontend().expect("the owner renders");
    sut.runtime()
        .block_on(owner.external_file_edit(&edit.doc, &edit.edit));
    sut.settle_projections();
    <Sut as StateMachineTest>::check_invariants(&sut, &ref_state);
}

/// A check clears the receiver's view too. Example-based, because no invariant
/// reads that view.
#[test]
fn a_check_clears_the_view_of_the_receiver() {
    use holon_pbt_core::capabilities::SutRenderer;

    let ref_state = wide_e2e_ref();
    let sut = <Sut as StateMachineTest>::init_test(&ref_state);
    let receiver = sut
        .handle()
        .receiver()
        .frontend()
        .expect("the receiver renders");
    let before = sut.runtime().block_on(async {
        let before = receiver.widget_tree_snapshot().await;
        receiver
            .apply_navigate_focus(
                CapRegion::Main,
                &holon_api::EntityUri::block("receiver-root"),
            )
            .await;
        before
    });
    sut.settle_projections();
    <Sut as StateMachineTest>::check_invariants(&sut, &ref_state);
    let (after, fresh) = sut.runtime().block_on(async {
        (
            receiver.widget_tree_snapshot().await,
            receiver.widget_tree_snapshot_fresh().await,
        )
    });
    assert_ne!(before, fresh, "the receiver shows another page");
    assert_eq!(after, fresh, "the check kept the receiver's old view");
}

/// An outside editor adds the headline `outside` to the file of `page`, then
/// changes its text.
fn outside_line_then_its_edit(
    initial: &ReferenceState,
    page: &holon_api::EntityUri,
) -> [E2ETransition; 2] {
    use holon_integration_tests::pbt::transitions::ExternalLineEdit;
    use holon_pbt_core::TransitionRef;
    use holon_pbt_core::types::ExternalFileEdit;

    let add = outside_line_added(page);
    let state = Machine::apply(initial.clone(), &add);
    let block = outside_line(&state, page);
    let edit = ExternalLineEdit {
        doc: page.clone(),
        edit: ExternalFileEdit::EditLine {
            block,
            text: "outside edited".to_string(),
            disk_text: "outside".to_string(),
        },
    };
    assert!(
        edit.preconditions(&state).is_good(),
        "the added headline is a line the outside editor can edit: {edit:?}"
    );
    [add, E2ETransition::ExternalLineEdit(edit)]
}

/// An outside editor appends the headline `outside` to the file of `page`.
fn outside_line_added(page: &EntityUri) -> E2ETransition {
    E2ETransition::ExternalLineEdit(
        holon_integration_tests::pbt::transitions::ExternalLineEdit {
            doc: page.clone(),
            edit: holon_pbt_core::types::ExternalFileEdit::AddIdlessHeadline {
                title: "outside".to_string(),
            },
        },
    )
}

/// A page the owner can share that is not `page`.
fn page_beside(state: &ReferenceState, page: &EntityUri) -> EntityUri {
    state
        .shareable_pages()
        .into_iter()
        .find(|other| other != page)
        .expect("the booted owner holds two user pages")
}

/// The line [`outside_line_added`] put into `page`, in the model.
fn outside_line(state: &ReferenceState, page: &EntityUri) -> EntityUri {
    let blocks = &state.domain.block_state;
    let [line] = blocks
        .block_documents
        .iter()
        .filter(|(id, doc)| *doc == page && blocks.blocks[*id].content == "outside")
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>()
        .try_into()
        .expect("the model holds exactly one `outside` headline in the page");
    line
}

/// The executed-witness, in the vocabulary of whichever wire ran. Every
/// negative assertion in this file stands next to a call of this: "nothing
/// crossed" only means something beside proof the transport was consulted.
///
/// The two wires prove it differently and MUST NOT be conflated. The relay is
/// a store-and-forward log, so its evidence is consultations and the envelopes
/// it holds. A direct iroh link stores nothing, so its evidence is the QUIC
/// connections opened and the bytes they carried.
/// `expected` MUST be a literal kind (or one derived from the `TransportChoice`
/// the test asked for) — never `handle.transport_kind()`, which reads the kind
/// off the very transport under test and so compares the witness against
/// itself. A `build()` that returned a relay for `TransportChoice::Iroh` passed
/// that version of this assertion.
fn assert_transport_ran(w: &SyncRoundWitness, expected: SyncTransportKind) {
    assert_eq!(
        w.transport,
        expected,
        "the round ran on the {} wire, not the {} one this assertion is about",
        w.transport.as_str(),
        expected.as_str()
    );
    assert!(
        w.containers_visited > 0,
        "the round ran but walked ZERO containers — it never reached the replication set, so any \
         result below proves nothing"
    );
    assert!(
        w.transport_consultations > 0,
        "the {} transport was never consulted; the result is an absence of attempt, not a \
         decision",
        expected.as_str()
    );
    if expected == SyncTransportKind::Iroh {
        assert!(
            w.connections_opened > 0,
            "the iroh leg opened ZERO connections — `replicate_all` advertised nothing dialable, \
             so nothing about production was exercised"
        );
        // Bytes are read off the connection iroh hands back, which only a
        // dial that PASSED the enrollment gate produces. A refused round is
        // witnessed by the connection count and the refusal itself.
        if w.imported > 0 {
            assert!(
                w.bytes_on_wire > 0,
                "the iroh leg imported {} container(s) while moving ZERO bytes — the counters \
                 disagree with the wire",
                w.imported
            );
        }
    }
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("multi-thread runtime for two booted sessions")
}

/// Inc0 gate. Two halves, both of which must hold:
/// 1. the two instances mint DISTINCT Loro peer ids (the injection seam);
/// 2. an UNSHARED vault transports nothing — asserted beside the executed
///    witness, so it cannot pass because nothing was attempted.
#[test]
fn two_instances_boot_with_distinct_peer_ids_and_transport_nothing_unshared() {
    let rt = rt();
    // `wide_e2e_ref` extracts the cap set by booting its OWN runtime, so it
    // must be built outside `block_on` — nested runtimes panic.
    let ref_state = wide_e2e_ref();
    rt.block_on(async {
        let resolver = IdResolver::default();
        let (caps, _handle, _) = boot_two_instances(&resolver, &ref_state).await;

        let two = caps.expect::<dyn SutTwoInstance>();
        let (owner_peer, receiver_peer) = two.instance_peer_ids().await;
        assert_ne!(
            owner_peer, receiver_peer,
            "the two instances booted under the SAME Loro peer id — their CRDT histories cannot \
             converge, and every sharing result below would be meaningless"
        );
        let (owner_doc_peer, receiver_doc_peer) = two.live_doc_peer_ids().await;
        assert_eq!(
            (owner_doc_peer, receiver_doc_peer),
            (owner_peer, receiver_peer),
            "the claimed peer ids must be the ids the LIVE documents actually carry — otherwise \
             the injection seam is reporting an intention it never applied"
        );

        // Drive rounds over an UNSHARED vault.
        for _ in 0..3 {
            two.sync_now(true).await;
        }
        let witness = two.sync_witness().await;

        // Executed witness FIRST: without it the assertions below are vacuous.
        assert_eq!(witness.rounds_run, 3, "the slice must have driven 3 rounds");
        assert_transport_ran(&witness, TransportChoice::from_env().kind());
        assert!(
            !witness.unauthorized.is_empty(),
            "an unshared round must report every container as UNAUTHORIZED (no membership proof \
             on the relay, no provable capability on iroh); none were reported, so authorization \
             was never evaluated"
        );
        assert_eq!(
            witness.pushed, 0,
            "an unshared vault published {} container(s) — state left the device under no \
             membership proof",
            witness.pushed
        );
        if TransportChoice::from_env().kind() == SyncTransportKind::Relay {
            assert_eq!(
                witness.transport_envelopes, 0,
                "the relay holds {} envelope(s) from an UNSHARED vault",
                witness.transport_envelopes
            );
        }
        assert_eq!(
            witness.imported, 0,
            "the receiver imported {} envelope(s) from an UNSHARED vault",
            witness.imported
        );

        let recv = caps.expect::<dyn SutReceiverBackend>();
        let owner = recv.owner_block_ids().await;
        let boot = recv.receiver_boot_block_ids().await;
        let receiver = recv.receiver_block_ids().await;
        let exclusive: BTreeSet<_> = owner.difference(&boot).cloned().collect();
        assert!(
            !exclusive.is_empty(),
            "the owner holds no block the receiver lacked at boot, so this test could not detect a \
             leak — the two seeds are not disjoint enough"
        );
        let leaked: Vec<_> = exclusive.intersection(&receiver).collect();
        assert!(
            leaked.is_empty(),
            "owner-exclusive blocks {leaked:?} reached the receiver with NO share in force"
        );
    });
}

/// Inc1 gate over the ENV-SELECTED wire: share the whole vault, run one round,
/// and require the receiver to converge — store AND org — with both sharing
/// invariants proven to have RUN.
#[test]
fn one_way_share_converges_on_the_receiver() {
    one_way_share_converges_over(TransportChoice::from_env());
}

/// The SAME property pinned to PRODUCTION (D71.b): `replicate_all` over live
/// iroh endpoints. Pinned rather than env-selected so the landing gate covers
/// the shipping transport without anyone remembering to set a variable — the
/// whole point of parameterising the slice is that prod cannot drift out of
/// test coverage.
#[test]
fn one_way_share_converges_on_the_receiver_over_iroh() {
    one_way_share_converges_over(TransportChoice::Iroh);
}

fn one_way_share_converges_over(transport: TransportChoice) {
    let rt = rt();
    // `wide_e2e_ref` extracts the cap set by booting its OWN runtime, so it
    // must be built outside `block_on` — nested runtimes panic.
    let ref_state = wide_e2e_ref();
    rt.block_on(async {
        let resolver = IdResolver::default();
        let (caps, handle, _) = boot_two_instances_on(&resolver, &ref_state, transport).await;

        let two = caps.expect::<dyn SutTwoInstance>();
        let recv = caps.expect::<dyn SutReceiverBackend>();

        two.share_container("holon_tree", "receiver").await;
        let witness = two.sync_now(true).await;
        assert_transport_ran(&witness, transport.kind());
        assert!(
            witness.pushed > 0,
            "a shared vault with content pushed NOTHING (refusals: {:?})",
            witness.refusals
        );
        assert!(
            witness.imported > 0,
            "the receiver admitted NOTHING from an authorized push; acceptor refusals: {:?}",
            witness.refusals
        );

        // Let the receiver's CDC + org writeback drain before reading them.
        holon_integration_tests::pbt::composed::wide_e2e::converge_handle(
            handle.receiver(),
            std::time::Duration::from_secs(10),
        )
        .await;

        let owner = recv.owner_block_ids().await;
        let boot = recv.receiver_boot_block_ids().await;
        let receiver = recv.receiver_block_ids().await;
        let exclusive: BTreeSet<_> = owner.difference(&boot).cloned().collect();
        let missing: Vec<_> = exclusive.difference(&receiver).collect();
        assert!(
            missing.is_empty(),
            "after one authorized round the receiver's store is missing {} of {} owner-exclusive \
             block(s): {missing:?}",
            missing.len(),
            exclusive.len()
        );

        let owner_org = recv.owner_org_block_ids().await;
        let receiver_org = recv.receiver_org_block_ids().await;
        let expected_org: BTreeSet<_> = owner_org.intersection(&exclusive).cloned().collect();
        assert!(
            !expected_org.is_empty(),
            "the owner's own org files carry NONE of the shared blocks, so the receiver-side \
             writeback half of convergence would be vacuous"
        );
        let missing_org: Vec<_> = expected_org.difference(&receiver_org).collect();
        assert!(
            missing_org.is_empty(),
            "the receiver's store converged but its ORG files are missing {missing_org:?} — \
             received state that never reaches disk is lost on restart"
        );

        assert_eq!(
            recv.crdt_converged().await,
            Some(true),
            "the two instances' Loro documents do not reach a common state under a pairwise \
             fork-and-sync fixed point"
        );
    });
}

/// Non-vacuity guard for the slice: the sharing invariants and the per-side
/// pair invariants must actually be SELECTED and RUN by the composed catalog
/// against a two-instance CapMap. A silently deselected invariant would let
/// every case above pass while checking nothing.
#[test]
fn the_slice_invariants_are_selected_and_run() {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    let (caps, handle, scaffold, resolver) = rt.block_on(async {
        let resolver = IdResolver::default();
        let (caps, handle, scaffold) = boot_two_instances(&resolver, &ref_state).await;
        (caps, handle, scaffold, resolver)
    });

    let report = rt.block_on(
        <TwoInstanceE2E as holon_integration_tests::pbt::composed::harness::ComposedSlice>::run_report(
            <TwoInstanceE2E as holon_integration_tests::pbt::composed::harness::ComposedSlice>::owed_probe(&handle),
            &caps,
            &resolver,
            &Default::default(),
            &Default::default(),
            0,
            &scaffold,
            &ref_state,
        ),
    );
    let ran = report.ran_ids();
    for id in [
        "inv-two-instance-convergence",
        "inv-boundary-respected",
        "inv-pair-settle-writes-nothing",
        "inv-receiver-org-render-fixed-point",
    ] {
        assert!(
            ran.contains(&id),
            "`{id}` did not run against a two-instance CapMap — it deselected, so the slice \
             proves nothing. Ran: {ran:?}, deselected: {:?}",
            report.deselected
        );
    }
    assert!(
        report.failures().is_empty(),
        "two-instance catalog run failed: {:?}",
        report.failures()
    );
}

/// A block created on the owner AFTER the share must reach the receiver on the
/// NEXT round — through the Loro tree AND the SQL projection. Asserts at both
/// layers so a future regression localizes itself: absent from the receiver's
/// Loro tree means the owner's incremental export since the last round dropped
/// it; present there but absent from `block_raw` means the receiver's Loro→SQL
/// projection did not materialize an IMPORTED node.
#[test]
fn post_boot_create_reaches_the_receiver_on_the_next_round() {
    post_boot_create_reaches_the_receiver_over(TransportChoice::from_env());
}

/// The same layered localizer pinned to PRODUCTION (D71.b).
#[test]
fn post_boot_create_reaches_the_receiver_over_iroh() {
    post_boot_create_reaches_the_receiver_over(TransportChoice::Iroh);
}

fn post_boot_create_reaches_the_receiver_over(transport: TransportChoice) {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    rt.block_on(async {
        let resolver = IdResolver::default();
        let (caps, handle, _) = boot_two_instances_on(&resolver, &ref_state, transport).await;
        let two = caps.expect::<dyn SutTwoInstance>();
        let recv = caps.expect::<dyn SutReceiverBackend>();

        two.share_container("holon_tree", "receiver").await;
        two.sync_now(true).await;
        // Settle BOTH sides before the baseline snapshot. The production wire's
        // version-vector exchange is BIDIRECTIONAL — one round also carries the
        // receiver's own blocks back into the owner, and the owner's projection
        // materializes them a beat later. The relay's one-way `push_once` never
        // does, so a baseline taken mid-drain is stable there and stale here.
        holon_integration_tests::pbt::composed::wide_e2e::converge_handle(
            handle.owner(),
            std::time::Duration::from_secs(15),
        )
        .await;
        holon_integration_tests::pbt::composed::wide_e2e::converge_handle(
            handle.receiver(),
            std::time::Duration::from_secs(15),
        )
        .await;

        // Post-boot create on the OWNER, through the production create path.
        let before = recv.owner_block_ids().await;
        let parent = before
            .iter()
            .find(|id| id.as_str().contains("structural-page"))
            .cloned()
            .expect("owner seed carries the structural page root");
        caps.expect::<dyn holon_pbt_core::capabilities::SutBlockCreate>()
            .apply_create_under_focus(&parent, "post-boot content", None)
            .await;

        holon_integration_tests::pbt::composed::wide_e2e::converge_handle(
            handle.owner(),
            std::time::Duration::from_secs(15),
        )
        .await;
        let after = recv.owner_block_ids().await;
        let created: Vec<_> = after.difference(&before).cloned().collect();
        assert_eq!(
            created.len(),
            1,
            "expected exactly one new owner block, got {created:?}"
        );
        let created = created[0].clone();

        assert!(
            handle.loro_tree_ids(true).await.contains(created.as_str()),
            "the owner's own Loro tree does not carry {created} — the create never reached the \
             CRDT, so nothing downstream could have carried it"
        );

        let w = two.sync_now(true).await;
        assert_transport_ran(&w, transport.kind());
        holon_integration_tests::pbt::composed::wide_e2e::converge_handle(
            handle.receiver(),
            std::time::Duration::from_secs(15),
        )
        .await;

        assert!(
            handle.loro_tree_ids(false).await.contains(created.as_str()),
            "{created} did not reach the receiver's LORO TREE (round: pushed={} imported={} \
             refusals={:?}) — the owner's incremental export since the last round dropped it",
            w.pushed,
            w.imported,
            w.refusals
        );
        assert!(
            recv.receiver_block_ids().await.contains(&created),
            "{created} reached the receiver's Loro tree but NOT its SQL store — the receiver's \
             Loro→SQL projection did not materialize an IMPORTED node (a locally-authored write \
             would have projected)"
        );
    });
}

// ---------------------------------------------------------------------------
// Inc 0 — two-writer convergence under concurrent structure + text.
// ---------------------------------------------------------------------------
//
// ## The model
// Two peers over ONE replicated container (`holon_tree`). Each peer applies a
// script of production write ops to its own instance; sync rounds are
// interleaved at generated points, so some ops are authored while the peers are
// divergent. After the script the pair is driven to a sync fixed point.
//
// **Oracle (convergence law):** at the fixed point both peers' live Loro block
// trees are EQUAL — same ids, same parents, same sibling order, same text
// — and neither session panicked or poisoned. That is the only oracle available
// here: with two concurrent writers there is no single-writer reference state
// to reconcile against, and inventing one would mean re-implementing RGA
// tiebreaks in the model.
//
// **What is subtracted:** `receiver_boot_ids`. Both instances mint
// `block:root-layout`, `block:__default__` and the journals roots under the
// SAME fixed ids at boot, so they collide by construction on merge. That defect
// is Inc 1's; leaving it in would red every case for a reason this increment
// does not own.
//
// **Why this is not the composed slice's alphabet.** `TwoInstanceMachine`
// judges the OWNER against a `ReferenceState` that models one writer, and the
// composed harness treats EVERY invariant failure as hard. A receiver-authored
// block flowing back into the owner would red the owner-vs-oracle invariants
// for a reason unrelated to sharing. So the two-writer question gets its own
// oracle here, over the SAME production caps the keystone transitions drive.

use holon_integration_tests::pbt::composed::two_instance::boot_two_instances_with_receiver_caps;
use holon_integration_tests::pbt::invariants::bodies::every_page_has_its_own_file::file_root_id;
use holon_integration_tests::pbt::invariants::bodies::every_page_has_its_own_file::misnamed_page_file;
use holon_pbt_core::capabilities::CapRegion;
use holon_pbt_core::capabilities::SutBlockCreate;
use holon_pbt_core::capabilities::SutBlockTreeWrite;
use holon_pbt_core::capabilities::SutEditorMirrorRead;
use holon_pbt_core::capabilities::SutEditorMirrorWrite;
use holon_pbt_core::capabilities::SutFocusWrite;
use holon_pbt_core::capabilities::SutMutate;
use holon_pbt_core::capabilities::SutOrgRead;
use holon_pbt_core::capabilities::SutOrgRender;
use holon_pbt_core::composition::CapMap;
use holon_pbt_core::types::CycleTarget;
use proptest::prelude::*;
use proptest::test_runner::RngSeed;

/// One production write, applied to whichever peer the step names. The
/// structural arms are exactly the ops D70 reports as fatal on a shallow share
/// when merged against a concurrent op; `Type` is the text op they must be
/// interleaved with.
#[derive(Debug, Clone)]
enum PairOp {
    Create,
    Type(String),
    Indent,
    Outdent,
    Join,
}

// `move_up` / `move_down` are deliberately ABSENT. Their driver asserts the
// Alt+Up / Alt+Down chord actually dispatched, which it does not when the
// target has no sibling in that direction — a driver precondition the keystone
// enforces in its reference model. This slice picks targets by observation, not
// by model, so a reorder arm would red on driver preconditions instead of on
// convergence. `Indent` already reparents, which is the tree-move shape D70
// reports as fatal.

#[derive(Debug, Clone)]
enum PairStep {
    /// `on_owner` picks the peer; `pick` selects a target block from that
    /// peer's own live id set (modulo). A step whose op has no applicable
    /// target is skipped rather than forced.
    Write {
        on_owner: bool,
        pick: usize,
        op: PairOp,
    },
    /// A sync round in one direction. Interleaved so writes land while the
    /// peers are divergent.
    Sync { owner_to_receiver: bool },
    /// Both peers open one block and type in it, with a sync after each round.
    /// Neither editor is settled after a sync, so its next key starts from the
    /// text from before that sync.
    TypeTogether {
        pick: usize,
        task: bool,
        /// Characters between the caret and the end of the text, for the owner
        /// and the receiver.
        carets: (usize, usize),
        /// Keys of the owner and of the receiver in each round.
        rounds: Vec<(usize, usize)>,
        ending: Ending,
    },
}

/// What the owner does after the rounds, when the receiver's letters are in the
/// store and the owner's open editor still shows the text from before them.
#[derive(Debug, Clone, Copy)]
enum Ending {
    TypeOn,
    Leave,
    OpenAgain,
}

const MAX_ROUNDS: usize = 5;
const MAX_KEYS_PER_ROUND: usize = 2;
/// One letter for each key that a peer can type in one step.
const OWNER_LETTERS: &str = "ABCDEFGHIJ";
const RECEIVER_LETTERS: &str = "QRSTUVWXYZ";

fn pair_op() -> impl Strategy<Value = PairOp> {
    prop_oneof![
        3 => Just(PairOp::Create),
        3 => "[a-z]{1,6}".prop_map(PairOp::Type),
        3 => Just(PairOp::Indent),
        2 => Just(PairOp::Outdent),
        1 => Just(PairOp::Join),
    ]
}

fn pair_step() -> impl Strategy<Value = PairStep> {
    prop_oneof![
        4 => (any::<bool>(), 0usize..64, pair_op())
            .prop_map(|(on_owner, pick, op)| PairStep::Write { on_owner, pick, op }),
        1 => any::<bool>().prop_map(|owner_to_receiver| PairStep::Sync { owner_to_receiver }),
        1 => (
            0usize..64,
            any::<bool>(),
            (0usize..8, 0usize..8),
            proptest::collection::vec(
                (0..=MAX_KEYS_PER_ROUND, 0..=MAX_KEYS_PER_ROUND),
                1..=MAX_ROUNDS,
            ),
        )
            .prop_map(|(pick, task, carets, rounds)| PairStep::TypeTogether {
                pick,
                task,
                carets,
                rounds,
                ending: Ending::OpenAgain,
            }),
    ]
}

/// Blocks a write op may target on one peer: everything the peer's live Loro
/// tree holds MINUS the ids the oracle subtracts. Writing to a subtracted block
/// would produce a write the oracle cannot see, so the non-vacuity count would
/// over-claim.
///
/// The candidate set is narrowed per op to the targets whose PRECONDITION
/// holds. `indent` and `join_block` both fold a block into its previous
/// sibling and the production op refuses when there is none; the keystone
/// enforces that in its reference model, and this slice — which picks by
/// observation, not by model — has to enforce it here or it reds on driver
/// preconditions instead of on convergence.
fn candidates(
    state: &TreeState,
    tier: &dyn holon_core::WriteTierAuthority,
    op: &PairOp,
) -> Vec<holon_api::EntityUri> {
    if matches!(op, PairOp::Create) {
        return creation_pages(state, tier);
    }
    // A page ROOT has no parent block: `outdent` refuses it outright, and
    // `indent`/`join_block` refuse it even when other page roots sit beside it
    // under the tree sentinel.
    let needs_parent_block = matches!(op, PairOp::Indent | PairOp::Outdent | PairOp::Join);
    let needs_previous_sibling = matches!(op, PairOp::Indent | PairOp::Join);
    state
        .values()
        .filter(|b| {
            if needs_parent_block && !state.contains_key(b.block.parent_id.as_str()) {
                return false;
            }
            if !needs_previous_sibling {
                return true;
            }
            state.values().any(|other| {
                other.block.parent_id == b.block.parent_id
                    && other.block.id != b.block.id
                    && other.sort_key < b.sort_key
            })
        })
        .map(|b| b.block.id.clone())
        .collect()
}

/// Page roots whose main-panel view renders a creation slot: the slot's parent
/// is resolved from the page's rendered rows, so an empty page has none, and
/// the write tier withholds it under a refused home.
fn creation_pages(
    state: &TreeState,
    tier: &dyn holon_core::WriteTierAuthority,
) -> Vec<holon_api::EntityUri> {
    state
        .values()
        .filter(|b| !state.contains_key(b.block.parent_id.as_str()))
        .filter(|b| state.values().any(|c| c.block.parent_id == b.block.id))
        .filter(|b| {
            tier.refusal_for(b.block.id.as_str())
                .unwrap_or_else(|e| panic!("write-tier lookup of {}: {e}", b.block.id))
                .is_none()
        })
        .map(|b| b.block.id.clone())
        .collect()
}

fn page_root(state: &TreeState, id: &holon_api::EntityUri) -> holon_api::EntityUri {
    let mut current = &state[id.as_str()].block;
    while let Some(parent) = state.get(current.parent_id.as_str()) {
        current = &parent.block;
    }
    current.id.clone()
}

/// Apply one production write to one peer through its OWN cap map.
///
/// Returns `false` when no target satisfies the op's precondition, so the
/// caller does not count a write that never happened.
async fn apply_pair_op(
    caps: &CapMap,
    state: &TreeState,
    tier: &dyn holon_core::WriteTierAuthority,
    op: &PairOp,
    pick: usize,
) -> bool {
    let mut targets = candidates(state, tier, op);
    targets.sort();
    if targets.is_empty() {
        return false;
    }
    let target = targets[pick % targets.len()].clone();
    match op {
        PairOp::Create => {
            // The slot gesture creates under whatever page the main panel
            // shows.
            caps.expect::<dyn SutFocusWrite>()
                .apply_navigate_focus(CapRegion::Main, &target)
                .await;
            caps.expect::<dyn SutBlockCreate>()
                .apply_create_under_focus(&target, "pair", None)
                .await;
        }
        PairOp::Type(text) => {
            open_editor(caps, state, &target).await;
            caps.expect::<dyn SutEditorMirrorWrite>()
                .apply_type_chars(text)
                .await;
        }
        PairOp::Indent => {
            caps.expect::<dyn SutBlockTreeWrite>()
                .apply_indent(&target)
                .await
        }
        PairOp::Outdent => {
            caps.expect::<dyn SutBlockTreeWrite>()
                .apply_outdent(&target)
                .await
        }
        PairOp::Join => {
            caps.expect::<dyn SutBlockTreeWrite>()
                .apply_join_block(&target)
                .await
        }
    }
    true
}

/// The click hits only what the main panel renders, so the target's page is
/// opened first, as a user would.
async fn open_editor(caps: &CapMap, state: &TreeState, target: &holon_api::EntityUri) {
    let focus = caps.expect::<dyn SutFocusWrite>();
    focus
        .apply_navigate_focus(CapRegion::Main, &page_root(state, target))
        .await;
    focus.apply_focus_editable_text(target).await;
}

/// Runs one [`PairStep::TypeTogether`] and judges it: each typed letter is in
/// the block one time, on both peers. Returns `false` when the pair holds no
/// block to type in.
async fn type_together(
    two: &std::sync::Arc<dyn SutTwoInstance>,
    handle: &std::sync::Arc<
        holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle,
    >,
    [owner, receiver]: [&CapMap; 2],
    exclude: &BTreeSet<holon_api::EntityUri>,
    tier: &dyn holon_core::WriteTierAuthority,
    step: &PairStep,
) -> bool {
    let PairStep::TypeTogether {
        pick,
        task,
        carets,
        rounds,
        ending,
    } = step
    else {
        unreachable!("not a step of two typing peers: {step:?}")
    };
    // Letters are judged only where no earlier write is still on its way.
    drive_to_sync_fixpoint(two, handle).await;
    let state = handle.loro_tree_state(true, exclude).await;
    // The targets of `Outdent` are the blocks that are no page.
    let mut targets = candidates(&state, tier, &PairOp::Outdent);
    targets.retain(|id| {
        state[id.as_str()].block.content_type == holon_api::ContentType::Text
            && tier
                .refusal_for(id.as_str())
                .expect("the vault decides if a block can be edited")
                .is_none()
    });
    targets.sort();
    if targets.is_empty() {
        return false;
    }
    let target = targets[pick % targets.len()].clone();
    let is_todo = state[target.as_str()]
        .block
        .task_state()
        .is_some_and(|s| s.keyword == CycleTarget::Todo.keyword());
    if *task && !is_todo {
        open_editor(owner, &state, &target).await;
        owner
            .expect::<dyn SutMutate>()
            .toggle_state(&target, CycleTarget::Todo)
            .await;
        drive_to_sync_fixpoint(two, handle).await;
    }
    let before = state[target.as_str()].block.content.clone();
    for (caps, from_end) in [(owner, carets.0), (receiver, carets.1)] {
        open_editor(caps, &state, &target).await;
        let surface = caps
            .expect::<dyn SutEditorMirrorRead>()
            .editor_live_text(&target)
            .expect("the opened editor shows its text");
        let behind: usize = before
            .chars()
            .rev()
            .take(from_end)
            .map(char::len_utf8)
            .sum();
        caps.expect::<dyn SutEditorMirrorWrite>()
            .apply_move_cursor(surface.len() - behind)
            .await;
    }

    let mut typed = String::new();
    let mut owner_letters = OWNER_LETTERS;
    let mut receiver_letters = RECEIVER_LETTERS;
    for (owner_keys, receiver_keys) in rounds {
        for (caps, letters, keys) in [
            (owner, &mut owner_letters, *owner_keys),
            (receiver, &mut receiver_letters, *receiver_keys),
        ] {
            let (now, later) = letters.split_at(keys);
            if !now.is_empty() {
                caps.expect::<dyn SutEditorMirrorWrite>()
                    .apply_type_chars(now)
                    .await;
            }
            typed.push_str(now);
            *letters = later;
        }
        two.sync_now(true).await;
        two.sync_now(false).await;
    }

    drive_to_sync_fixpoint(two, handle).await;
    let peers = [("owner", owner, true), ("receiver", receiver, false)];
    judge_typed(handle, peers, exclude, &target, &before, &typed, step).await;

    match ending {
        Ending::TypeOn => {
            let next = &owner_letters[..1];
            owner
                .expect::<dyn SutEditorMirrorWrite>()
                .apply_type_chars(next)
                .await;
            typed.push_str(next);
        }
        Ending::Leave => {
            let page = page_root(&state, &target);
            let other = targets
                .iter()
                .find(|id| **id != target && page_root(&state, id) == page)
                .expect("the page has a second block to click");
            owner
                .expect::<dyn SutFocusWrite>()
                .apply_focus_editable_text(other)
                .await;
        }
        Ending::OpenAgain => open_editor(owner, &state, &target).await,
    }
    drive_to_sync_fixpoint(two, handle).await;
    judge_typed(handle, peers, exclude, &target, &before, &typed, step).await;

    // An open editor does not show the other peer's letters, so it is
    // opened again before the next step acts on the text that a person sees.
    for (caps, on_owner) in [(owner, true), (receiver, false)] {
        let state = handle.loro_tree_state(on_owner, exclude).await;
        open_editor(caps, &state, &target).await;
        let shown = caps
            .expect::<dyn SutEditorMirrorRead>()
            .editor_live_text(&target)
            .expect("the opened editor shows its text");
        assert!(
            typed.chars().all(|c| shown.contains(c)),
            "the opened editor does not show {typed:?}: {shown:?}"
        );
    }
    true
}

/// Each typed letter is in the block one time more than before, in the store
/// and in the org file of both peers.
async fn judge_typed(
    handle: &holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle,
    peers: [(&str, &CapMap, bool); 2],
    exclude: &BTreeSet<holon_api::EntityUri>,
    target: &holon_api::EntityUri,
    before: &str,
    typed: &str,
    step: &PairStep,
) {
    let mut wrong = Vec::new();
    for (side, caps, on_owner) in peers {
        let shown = caps
            .expect::<dyn SutEditorMirrorRead>()
            .editor_live_text(target);
        let stored = handle.loro_tree_state(on_owner, exclude).await[target.as_str()]
            .block
            .content
            .clone();
        let on_disk = caps
            .expect::<dyn SutOrgRead>()
            .org_block_snapshot(&Default::default(), &Default::default())
            .await
            .into_iter()
            .find(|b| b.id == *target)
            .unwrap_or_else(|| panic!("{side}: {target} is in no org file"))
            .content;
        eprintln!(
            "TYPED {side}: typed {typed:?}, editor {shown:?}, store {stored:?}, file {on_disk:?}"
        );
        for (place, text) in [("store", stored), ("file", on_disk)] {
            let letters: String = typed
                .chars()
                .filter(|c| text.matches(*c).count() != before.matches(*c).count() + 1)
                .collect();
            if !letters.is_empty() {
                wrong.push(format!("{side} {place}: {letters:?} in {text:?}"));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "letters lost or doubled, text before {before:?}, typed {typed:?}: {wrong:#?} in {step:?}"
    );
}

/// The file of each page has the path that the titles of the page and of the
/// pages above it name, each in any spelling.
async fn judge_page_file_names(side: &str, caps: &CapMap, state: &TreeState) {
    let sut = caps.expect::<dyn SutOrgRender>();
    let files = sut.snapshot_org_render_pairs(&Default::default()).await;
    let vault_root = sut.vault_root().await;
    let misnamed: Vec<String> = files
        .iter()
        .filter_map(|(path, disk, _)| {
            let page = file_root_id(disk)?;
            let own = state.get(&format!("block:{page}"))?;
            let mut chain: Vec<String> =
                std::iter::successors(Some(own), |b| state.get(b.block.parent_id.as_str()))
                    .map(|b| b.block.title())
                    .collect();
            chain.reverse();
            misnamed_page_file(&page, &vault_root, &chain, path)
        })
        .collect();
    assert!(misnamed.is_empty(), "{side}: {misnamed:#?}");
}

const PAIR_SETTLE: std::time::Duration = std::time::Duration::from_secs(15);

fn two_of(
    handle: &std::sync::Arc<
        holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle,
    >,
) -> std::sync::Arc<dyn SutTwoInstance> {
    handle.clone()
}

/// Drive rounds until neither side imports anything new — the sync fixed point
/// the oracle is stated at. Bounded: a pair that will not quiesce is a defect,
/// not a reason to loop forever.
async fn drive_to_sync_fixpoint(
    two: &std::sync::Arc<dyn SutTwoInstance>,
    handle: &std::sync::Arc<
        holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle,
    >,
) {
    // Stop when neither side's oplog version vector moved over one full
    // two-way round. The witnesses' pushed/imported counts cannot be the stop
    // rule: the relay hands the same envelope over every round. Pending
    // (dependency-blocked) imports are not exposed to the harness, so a stable
    // but stuck pair is judged by the convergence assert that follows.
    const ROUNDS: usize = 6;
    let mut per_round = Vec::new();
    for round in 1..=ROUNDS {
        let before = (handle.oplog_vvs(true).await, handle.oplog_vvs(false).await);
        let a = two.sync_now(true).await;
        holon_integration_tests::pbt::composed::wide_e2e::converge_handle(
            handle.receiver(),
            PAIR_SETTLE,
        )
        .await;
        let b = two.sync_now(false).await;
        holon_integration_tests::pbt::composed::wide_e2e::converge_handle(
            handle.owner(),
            PAIR_SETTLE,
        )
        .await;
        let after = (handle.oplog_vvs(true).await, handle.oplog_vvs(false).await);
        per_round.push(format!(
            "round {round}: owner->receiver pushed {} imported {}; receiver->owner pushed {} imported {}; vv moved: {}",
            a.pushed, a.imported, b.pushed, b.imported, before != after
        ));
        if before == after {
            return;
        }
    }
    panic!(
        "FIXPOINT-NOT-REACHED: version vectors still moved in round {ROUNDS} (write-back churn).\n  {}\n  owner vv:    {}\n  receiver vv: {}",
        per_round.join("\n  "),
        handle.oplog_vvs(true).await,
        handle.oplog_vvs(false).await,
    );
}

/// Run one generated script and return the two peers' final tree states.
///
/// `ref_state` is built by the CALLER, outside any runtime: `wide_e2e_ref`
/// boots its own runtime to extract the cap set, and a nested one panics.
type TreeState = std::collections::BTreeMap<String, holon_loro::loro_backend::SnapshotBlock>;

async fn run_pair_script(
    ref_state: &holon_integration_tests::pbt::reference_state::ReferenceState,
    script: &[PairStep],
) -> (TreeState, TreeState, usize, Vec<String>, String) {
    let resolver = IdResolver::default();
    let (owner_caps, receiver_caps, handle, _) =
        boot_two_instances_with_receiver_caps(&resolver, ref_state).await;
    let two = caps_two(&owner_caps);
    let recv = owner_caps.expect::<dyn SutReceiverBackend>();

    // One pairing gesture, read-write, then a first round so the receiver holds
    // the owner's tree — every later concurrent op is authored against a SHARED
    // ancestor, which is the merge shape the design turns on.
    two.share_container("holon_tree", "receiver").await;
    two.sync_now(true).await;
    holon_integration_tests::pbt::composed::wide_e2e::converge_handle(
        handle.receiver(),
        PAIR_SETTLE,
    )
    .await;

    // The oracle's subtraction, resolved BEFORE the script so writes and the
    // comparison agree on what is observable.
    let exclude = recv.receiver_boot_block_ids().await;
    let owner_tier = write_tier_of(&handle, true).await;
    let receiver_tier = write_tier_of(&handle, false).await;

    let mut writes = 0usize;
    for step in script {
        match step {
            PairStep::TypeTogether { .. } => {
                let caps = [&owner_caps, &receiver_caps];
                if type_together(&two, &handle, caps, &exclude, &*owner_tier, step).await {
                    writes += 1;
                }
            }
            PairStep::Write { on_owner, pick, op } => {
                let (caps, tier) = if *on_owner {
                    (&owner_caps, &owner_tier)
                } else {
                    (&receiver_caps, &receiver_tier)
                };
                let state = handle.loro_tree_state(*on_owner, &exclude).await;
                if !apply_pair_op(caps, &state, &**tier, op, *pick).await {
                    continue;
                }
                let side = if *on_owner {
                    handle.owner()
                } else {
                    handle.receiver()
                };
                holon_integration_tests::pbt::composed::wide_e2e::converge_handle(
                    side,
                    PAIR_SETTLE,
                )
                .await;
                writes += 1;
            }
            PairStep::Sync { owner_to_receiver } => {
                two.sync_now(*owner_to_receiver).await;
                let side = if *owner_to_receiver {
                    handle.receiver()
                } else {
                    handle.owner()
                };
                holon_integration_tests::pbt::composed::wide_e2e::converge_handle(
                    side,
                    PAIR_SETTLE,
                )
                .await;
            }
        }
    }

    drive_to_sync_fixpoint(&two, &handle).await;
    for (side, caps, on_owner) in [
        ("owner", &owner_caps, true),
        ("receiver", &receiver_caps, false),
    ] {
        judge_page_file_names(
            side,
            caps,
            &handle.loro_tree_state(on_owner, &exclude).await,
        )
        .await;
    }

    let vvs = format!(
        "owner vv: {}; receiver vv: {}",
        handle.oplog_vvs(true).await,
        handle.oplog_vvs(false).await
    );
    let mut projection_lag = handle.sql_projection_lag(true, &exclude).await;
    projection_lag.extend(handle.sql_projection_lag(false, &exclude).await);
    let owner_state = handle.loro_tree_state(true, &exclude).await;
    let receiver_state = handle.loro_tree_state(false, &exclude).await;
    if owner_state != receiver_state {
        let ids: Vec<String> = owner_state
            .keys()
            .chain(receiver_state.keys())
            .filter(|id| owner_state.get(*id) != receiver_state.get(*id))
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        eprintln!("DIVERGENCE-EVIDENCE ids: {ids:?}");
        eprintln!(
            "DIVERGENCE-EVIDENCE owner vv: {}",
            handle.oplog_vvs(true).await
        );
        eprintln!(
            "DIVERGENCE-EVIDENCE receiver vv: {}",
            handle.oplog_vvs(false).await
        );
        for owner in [true, false] {
            let side = if owner { "owner" } else { "receiver" };
            let nodes = handle.live_node_counts(owner).await;
            for id in &ids {
                eprintln!(
                    "DIVERGENCE-EVIDENCE {side} live Loro nodes for {id}: {:?}",
                    nodes.get(id)
                );
            }
            for line in handle
                .authorship_dump(owner)
                .await
                .iter()
                .filter(|l| ids.iter().any(|i| l.starts_with(i.as_str())))
            {
                eprintln!("DIVERGENCE-EVIDENCE {side} authorship: {line}");
            }
            for line in handle.block_raw_rows(owner, &ids).await {
                eprintln!("DIVERGENCE-EVIDENCE {side} {line}");
            }
        }
        let a = two.sync_now(true).await;
        let b = two.sync_now(false).await;
        eprintln!(
            "DIVERGENCE-EVIDENCE extra round witnesses: owner->receiver {a:?}; receiver->owner {b:?}"
        );
        let again_owner = handle.loro_tree_state(true, &exclude).await;
        let again_receiver = handle.loro_tree_state(false, &exclude).await;
        eprintln!(
            "DIVERGENCE-EVIDENCE after one extra round each way the trees {}",
            if again_owner == again_receiver {
                "AGREE (late)"
            } else {
                "still DIFFER (missing)"
            }
        );
    }
    (owner_state, receiver_state, writes, projection_lag, vvs)
}

fn caps_two(caps: &holon_pbt_core::composition::CapMap) -> std::sync::Arc<dyn SutTwoInstance> {
    caps.expect::<dyn SutTwoInstance>()
}

fn assert_converged(
    owner: &TreeState,
    receiver: &TreeState,
    writes: usize,
    projection_lag: &[String],
    vvs: &str,
    label: &str,
) {
    // Peer-to-peer agreement is only half the claim. Both peers can hold the
    // same Loro tree while a projection pass rolled its batch back or withheld
    // an op, leaving SQL — everything the UI reads — behind. Judge that FIRST,
    // and before the `writes == 0` return below: boot alone drives dozens of
    // projection passes, so a script whose every precondition was unsatisfiable
    // still has a real SQL projection to judge. Skipping it there would let a
    // vacuous draw hide a lagging projection.
    assert!(
        projection_lag.is_empty(),
        "{label}: the peers' Loro trees may agree, but a side's SQL projection is BEHIND its \
         Loro tree after {writes} write(s) and a sync fixed point. {} divergence(s):\n{}",
        projection_lag.len(),
        projection_lag.join("\n")
    );
    if writes == 0 {
        // Every generated step's precondition was unsatisfiable. Nothing was
        // exercised, so there is nothing more to judge — and calling the
        // CONVERGENCE claim green would be a vacuous pass.
        return;
    }
    if owner == receiver {
        return;
    }
    let ids: BTreeSet<&String> = owner.keys().chain(receiver.keys()).collect();
    let divergent: Vec<String> = ids
        .into_iter()
        .filter(|id| owner.get(*id) != receiver.get(*id))
        .map(|id| {
            format!(
                "{id}\n  owner:    {:?}\n  receiver: {:?}",
                owner.get(id),
                receiver.get(id)
            )
        })
        .collect();
    panic!(
        "{label}: the two peers did NOT converge after {writes} write(s) and a sync fixed point. \
         Oplog version vectors: {vvs}. {} block(s) differ:\n{}",
        divergent.len(),
        divergent.join("\n")
    );
}

/// The lag claim is judged even when the draw exercised nothing: booting the
/// pair drove dozens of projection passes, so there is a real SQL projection to
/// judge, and returning on `writes == 0` first would report such a draw green
/// over a projection that is behind.
#[test]
#[should_panic(expected = "SQL projection is BEHIND")]
fn a_draw_that_exercised_nothing_still_judges_the_projection_lag() {
    let empty = TreeState::new();
    assert_converged(
        &empty,
        &empty,
        0,
        &["receiver block:c2: held in Loro, ABSENT from block_raw".to_string()],
        "",
        "every precondition unsatisfiable",
    );
}

proptest! {
    #![proptest_config(proptest::test_runner::Config {
        cases: holon_integration_tests::pbt::composed::case_budget::composed_cases("concurrent_two_writer_pair_converges", "PAIR_CASES", 8, 24),
        max_shrink_iters: 20,
        failure_persistence: None,
        .. proptest::test_runner::Config::default()
    })]

    /// **Inc 0 keystone.** Both peers author concurrently — structure and text
    /// — over a read-write pairing, and the pair converges.
    ///
    /// It drew the receiver-projection stall in roughly one run of five until
    /// the projection grounded an UPDATE's `parent_id` and the run loop
    /// re-drove a failed pass. Case count is `PAIR_CASES`, else the case budget.
    #[test]
    fn concurrent_two_writer_pair_converges(
        script in proptest::collection::vec(pair_step(), 1..7)
    ) {
        let rt = rt();
        let ref_state = wide_e2e_ref();
        let (owner, receiver, writes, lag, vvs) = rt.block_on(run_pair_script(&ref_state, &script));
        assert_converged(&owner, &receiver, writes, &lag, &vvs, &format!("script {script:?}"));
    }
}

/// The owner types a letter into the title of a page, so Holon renames its
/// file on both peers.
#[test]
fn a_letter_in_a_page_title_renames_the_file_on_both_peers() {
    let script = [PairStep::Write {
        on_owner: true,
        pick: 3,
        op: PairOp::Type("a".to_string()),
    }];
    let rt = rt();
    let ref_state = wide_e2e_ref();
    let (owner, receiver, writes, lag, vvs) = rt.block_on(run_pair_script(&ref_state, &script));
    assert_eq!(receiver["block:archive"].block.title(), "Archivea");
    assert_converged(&owner, &receiver, writes, &lag, &vvs, "a page title");
}

/// Both peers type at the end of one text for some rounds, the step that the
/// property above draws rarely.
fn letters_typed_on_both_peers_stay(task: bool) {
    let script = [PairStep::TypeTogether {
        pick: 0,
        task,
        carets: (0, 0),
        rounds: vec![(1, 1), (2, 1), (1, 2)],
        ending: Ending::OpenAgain,
    }];
    let rt = rt();
    let ref_state = wide_e2e_ref();
    let (owner, receiver, writes, lag, vvs) = rt.block_on(run_pair_script(&ref_state, &script));
    assert_eq!(writes, script.len(), "the step finds a block to type in");
    assert_converged(&owner, &receiver, writes, &lag, &vvs, "typing together");
}

#[test]
fn letters_typed_on_both_peers_in_a_normal_block_are_kept() {
    letters_typed_on_both_peers_stay(false);
}

#[test]
fn letters_typed_on_both_peers_in_a_task_are_kept() {
    letters_typed_on_both_peers_stay(true);
}

/// The second step finds a block that the first one made a task.
#[test]
fn letters_typed_twice_in_one_task_are_kept() {
    let step = PairStep::TypeTogether {
        pick: 33,
        task: true,
        carets: (0, 0),
        rounds: vec![(1, 1)],
        ending: Ending::OpenAgain,
    };
    let script = [step.clone(), step];
    let rt = rt();
    let ref_state = wide_e2e_ref();
    let (owner, receiver, writes, lag, vvs) = rt.block_on(run_pair_script(&ref_state, &script));
    assert_eq!(writes, script.len(), "each step finds the block");
    assert_converged(&owner, &receiver, writes, &lag, &vvs, "one task twice");
}

/// The owner's open editor does not show the letters that the receiver typed.
/// `pick` 30 has a second block on its page.
fn letters_beside_an_open_editor_stay(ending: Ending, task: bool) {
    let script = [PairStep::TypeTogether {
        pick: 30,
        task,
        carets: (0, 0),
        rounds: vec![(1, 2)],
        ending,
    }];
    let rt = rt();
    let ref_state = wide_e2e_ref();
    let (owner, receiver, writes, lag, vvs) = rt.block_on(run_pair_script(&ref_state, &script));
    assert_eq!(writes, script.len(), "the step finds a block to type in");
    assert_converged(&owner, &receiver, writes, &lag, &vvs, "an open editor");
}

#[test]
fn typing_on_in_an_open_editor_keeps_the_other_peers_letters() {
    letters_beside_an_open_editor_stay(Ending::TypeOn, false);
}

#[test]
fn typing_on_in_an_open_task_keeps_the_other_peers_letters() {
    letters_beside_an_open_editor_stay(Ending::TypeOn, true);
}

#[test]
fn leaving_an_open_editor_keeps_the_other_peers_letters() {
    letters_beside_an_open_editor_stay(Ending::Leave, false);
}

#[test]
fn leaving_an_open_task_keeps_the_other_peers_letters() {
    letters_beside_an_open_editor_stay(Ending::Leave, true);
}

#[test]
fn opening_the_editor_again_keeps_the_other_peers_letters() {
    letters_beside_an_open_editor_stay(Ending::OpenAgain, false);
}

#[test]
fn opening_the_task_again_keeps_the_other_peers_letters() {
    letters_beside_an_open_editor_stay(Ending::OpenAgain, true);
}

/// The owner joins the next block to the one that both peers typed in.
#[test]
fn a_join_after_both_peers_typed_converges() {
    let script = [
        PairStep::TypeTogether {
            pick: 30,
            task: false,
            carets: (0, 0),
            rounds: vec![(1, 2)],
            ending: Ending::OpenAgain,
        },
        PairStep::Write {
            on_owner: true,
            pick: 31,
            op: PairOp::Join,
        },
    ];
    let rt = rt();
    let ref_state = wide_e2e_ref();
    let (owner, receiver, writes, lag, vvs) = rt.block_on(run_pair_script(&ref_state, &script));
    assert_eq!(writes, script.len(), "each step finds its block");
    assert_converged(&owner, &receiver, writes, &lag, &vvs, "join after typing");
}

/// The worst shape, pinned deterministically: a text edit on the RECEIVER
/// concurrent with a structural create on the OWNER, then sync both ways. This
/// is the exact merge D70 reports as fatal on a shallow share
/// (`tree_state.rs:1198`); the replicate-all path exports full op lineage
/// (`ExportMode::updates_owned`), and this test is what says whether that
/// difference matters.
#[test]
fn edit_on_receiver_concurrent_with_create_on_owner_converges() {
    let script = vec![
        PairStep::Write {
            on_owner: false,
            pick: 1,
            op: PairOp::Type("phone".to_string()),
        },
        PairStep::Write {
            on_owner: true,
            pick: 1,
            op: PairOp::Create,
        },
        PairStep::Sync {
            owner_to_receiver: true,
        },
        PairStep::Sync {
            owner_to_receiver: false,
        },
    ];
    let rt = rt();
    let ref_state = wide_e2e_ref();
    let (owner, receiver, writes, lag, vvs) = rt.block_on(run_pair_script(&ref_state, &script));
    assert!(writes == 2, "worst shape: expected 2 writes, got {writes}");
    assert_converged(&owner, &receiver, writes, &lag, &vvs, "worst shape");

    // Teeth: convergence on two peers that both lost the receiver's edit would
    // also be "equal". Require the phone-side text to be present on BOTH.
    for (side, state) in [("owner", &owner), ("receiver", &receiver)] {
        assert!(
            state.values().any(|b| b.block.content.contains("phone")),
            "{side} converged WITHOUT the receiver-authored text — the reverse leg carried \
             nothing, so this case proves only that two identical trees are identical"
        );
    }

    // Teeth: and the owner's concurrent create must have survived the merge.
    for (side, state) in [("owner", &owner), ("receiver", &receiver)] {
        assert!(
            state.values().any(|b| b.block.content == "pair"),
            "{side} converged WITHOUT the owner's concurrent create"
        );
    }
}

/// The structural half of the same shape: concurrent tree MOVES on both peers.
/// A move-move merge is the arm that reparents a node on both sides at once —
/// the loro tree state's hardest case.
#[test]
fn concurrent_structural_moves_on_both_peers_converge() {
    let script = vec![
        PairStep::Write {
            on_owner: true,
            pick: 2,
            op: PairOp::Create,
        },
        PairStep::Write {
            on_owner: false,
            pick: 2,
            op: PairOp::Create,
        },
        PairStep::Write {
            on_owner: true,
            pick: 3,
            op: PairOp::Indent,
        },
        PairStep::Write {
            on_owner: false,
            pick: 3,
            op: PairOp::Outdent,
        },
        PairStep::Sync {
            owner_to_receiver: true,
        },
        PairStep::Sync {
            owner_to_receiver: false,
        },
    ];
    let rt = rt();
    let ref_state = wide_e2e_ref();
    let (owner, receiver, writes, lag, vvs) = rt.block_on(run_pair_script(&ref_state, &script));
    assert!(
        writes == 4,
        "concurrent moves: expected 4 writes, got {writes}"
    );
    assert_converged(&owner, &receiver, writes, &lag, &vvs, "concurrent moves");
}

/// **Regression pin — the cross-peer indent+join CLASS.**
///
/// An `indent` and a `join_block` applied across the two peers used to stall
/// the RECEIVER's Loro→SQL projection permanently. The CRDT layer was never at
/// fault — the trees merge and the peers agree. The projection emitted
///
/// ```text
/// update:block:fe-target<-block:fe-blocked
/// ```
///
/// re-parenting onto the block the `join` had just deleted from `block_raw`, so
/// the deferred `parent_id` self-FK failed at COMMIT and rolled the whole batch
/// back. `LoroSyncController::run_loop` is wake-driven, so with nothing to
/// re-drive the failed batch that ONE failure was permanent and
/// `converge_projections` never reached its fixed point.
///
/// Fixed in two halves: the projection grounds an UPDATE's `parent_id` the same
/// way it already grounded a CREATE's, and the run loop re-drives a failed or
/// incomplete pass a bounded number of times before raising a degraded banner.
///
/// Two shapes are pinned because the defect is a CLASS, not one interleaving:
/// this one puts the `indent` on the receiver, its sibling below puts four of
/// five writes on the owner.
#[test]
fn cross_peer_indent_then_join_stalls_the_receiver_projection() {
    let script = vec![
        PairStep::Write {
            on_owner: false,
            pick: 3,
            op: PairOp::Indent,
        },
        PairStep::Write {
            on_owner: true,
            pick: 2,
            op: PairOp::Join,
        },
    ];
    let rt = rt();
    let ref_state = wide_e2e_ref();
    let (owner, receiver, writes, lag, vvs) = rt.block_on(run_pair_script(&ref_state, &script));
    assert_eq!(writes, 2);
    assert_converged(&owner, &receiver, writes, &lag, &vvs, "indent+join");
}

/// The same class, owner-heavy: the shrunk counterexample the lane's verifier
/// reached independently, with four of its five writes on the OWNER. Pinned
/// beside its sibling so a fix that only handles a receiver-side `indent`
/// cannot look complete.
/// It is also the reproducer for the batch delete-cascade loss recorded as
/// `docs/Testing/bugfunnel/entries/
/// 2026-09-02-receiver-sql-loses-a-block-its-loro-tree-still-holds.md`: the
/// `join` batch carries `update:block:c2` (reparenting it off `block:c1`) ahead
/// of `delete:block:c1`, and the delete's descendant walk — which reads the
/// database as it stood BEFORE the batch — cascaded onto `block:c2` anyway.
#[test]
fn owner_heavy_indent_then_join_stalls_the_receiver_projection() {
    let script = vec![
        PairStep::Write {
            on_owner: true,
            pick: 1,
            op: PairOp::Indent,
        },
        PairStep::Write {
            on_owner: false,
            pick: 1,
            op: PairOp::Indent,
        },
        PairStep::Write {
            on_owner: true,
            pick: 2,
            op: PairOp::Indent,
        },
        PairStep::Write {
            on_owner: true,
            pick: 3,
            op: PairOp::Indent,
        },
        PairStep::Write {
            on_owner: true,
            pick: 2,
            op: PairOp::Join,
        },
    ];
    let rt = rt();
    let ref_state = wide_e2e_ref();
    let (owner, receiver, writes, lag, vvs) = rt.block_on(run_pair_script(&ref_state, &script));
    assert_eq!(writes, 5);
    assert_converged(
        &owner,
        &receiver,
        writes,
        &lag,
        &vvs,
        "owner-heavy indent+join",
    );
}

/// The REVERSE leg, which the generator never draws (`SyncNow` always draws
/// `owner_to_receiver: true`) and which therefore has no property coverage.
///
/// It pins the per-direction audience end to end: a receiver→owner round is
/// addressed to the OWNER, and the owner admits it against its OWN identity. A
/// harness that reuses one constant audience for both legs makes the owner
/// refuse every envelope and import nothing.
#[test]
fn the_reverse_leg_reaches_the_owner_under_the_owners_own_audience() {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    rt.block_on(async {
        let resolver = IdResolver::default();
        let (caps, handle, _) = boot_two_instances(&resolver, &ref_state).await;
        let two = caps.expect::<dyn SutTwoInstance>();
        let recv = caps.expect::<dyn SutReceiverBackend>();

        two.share_container("holon_tree", "receiver").await;
        two.sync_now(true).await;

        let before = recv.owner_block_ids().await;
        let witness = two.sync_now(false).await;
        holon_integration_tests::pbt::composed::wide_e2e::converge_handle(
            handle.owner(),
            std::time::Duration::from_secs(15),
        )
        .await;

        assert!(
            witness.imported >= 1,
            "the receiver→owner round imported nothing (pushed={} refusals={:?}) — with a \
             read-write pairing cert the owner must admit the receiver's delta",
            witness.pushed,
            witness.refusals
        );
        assert!(
            !witness
                .refusals
                .iter()
                .any(|r| r.contains("RefuseCapability")),
            "the pairing cert must confer Write, but the owner refused on capability: {:?}",
            witness.refusals
        );
        let after = recv.owner_block_ids().await;
        assert!(
            after.len() > before.len(),
            "the owner's store did not grow across the reverse round ({} -> {}) — the \
             receiver-authored state never landed",
            before.len(),
            after.len()
        );
    });
}

// ---------------------------------------------------------------------------
// The two-writer reference model, driven deterministically (D76.b).
// ---------------------------------------------------------------------------

use holon_integration_tests::pbt::composed::harness::ComposedSlice;
use holon_integration_tests::pbt::known_reds::KnownReds;
use holon_integration_tests::pbt::known_reds::draw_sample;
use holon_integration_tests::pbt::reference_state::ReferenceState;
use holon_integration_tests::pbt::sharing_state::RECEIVER_PRINCIPAL;
use holon_integration_tests::pbt::transitions::E2ETransition;
use holon_integration_tests::pbt::transitions::ReceiverCreateBlock;
use holon_integration_tests::pbt::transitions::ShareContainer;
use holon_integration_tests::pbt::transitions::SyncNow;
use holon_integration_tests::pbt::transitions::share_container::ROOT_SELECTOR;
use holon_pbt_core::TransitionFactory;
use holon_pbt_core::capabilities::RefSharedView;
use holon_pbt_core::composition::RunReport;
use holon_pbt_core::invariant::InvariantResult;
use proptest_state_machine::ReferenceStateMachine;

type Sut = ComposedSut<TwoInstanceE2E>;
type Machine = <TwoInstanceE2E as ComposedSlice>::Machine;

/// The two-writer chain: share, one forward round, a block authored on the
/// RECEIVER under an owner-authored parent, one reverse round.
///
/// Driven through `StateMachineTest::apply`, so the harness's per-tick
/// synthetic↔real reconcile judges every step exactly as it does inside the
/// property — that reconcile is the seam the authorship scoping exists for, and
/// without it step 4 panics on the 1:1 `synthetic`/`real_new` guard.
fn drive_two_writer_chain() -> (Sut, ReferenceState) {
    let mut ref_state = wide_e2e_ref();
    let mut sut = <Sut as StateMachineTest>::init_test(&ref_state);

    let step = |sut: Sut, ref_state: &mut ReferenceState, t: E2ETransition| -> Sut {
        assert!(
            Machine::preconditions(ref_state, &t),
            "two-writer chain: {t:?} violates its precondition against the booted oracle — the \
             chain is malformed, which is a finding about the model, not a reason to skip a step"
        );
        *ref_state = Machine::apply(ref_state.clone(), &t);
        let sut = <Sut as StateMachineTest>::apply(sut, ref_state, t);
        // A second settle window. The receiver's org write-back can outlast one
        // `CONVERGE_BUDGET` on a loaded host — the load-sensitive red
        // `pair-inc0` recorded on pristine `main` — and this chain would then
        // red on that instead of on the two-writer question. Same production
        // settle, one more budget; a write-back that is stalled rather than
        // slow still reds.
        sut.settle_projections();
        sut
    };

    sut = step(
        sut,
        &mut ref_state,
        E2ETransition::ShareContainer(ShareContainer {
            selector: ROOT_SELECTOR.to_string(),
            principal: RECEIVER_PRINCIPAL.to_string(),
        }),
    );
    sut = step(
        sut,
        &mut ref_state,
        E2ETransition::SyncNow(SyncNow {
            owner_to_receiver: true,
        }),
    );

    // The parent the receiver writes under: an owner-authored block the model
    // knows the forward round carried. Picked from the MODEL, not by observing
    // the receiver — a parent chosen by observation would make the oracle's
    // parent claim a restatement of what it read.
    let parent = ref_state
        .blocks_delivered_to_receiver()
        .into_iter()
        .next()
        .expect(
            "one owner→receiver round must leave the model holding at least one delivered block; \
             with none, a peer write has nothing to parent under and this chain proves nothing",
        );
    sut = step(
        sut,
        &mut ref_state,
        E2ETransition::ReceiverCreateBlock(ReceiverCreateBlock {
            parent,
            content: "phone".to_string(),
            id: holon_api::EntityUri::block("pair-0"),
        }),
    );
    sut = step(
        sut,
        &mut ref_state,
        E2ETransition::SyncNow(SyncNow {
            owner_to_receiver: false,
        }),
    );
    (sut, ref_state)
}

/// The two-writer oracle's verdict, demanded rather than read.
///
/// Fails on absence (the peer-authored partition would be scoped out of the
/// owner's comparison and judged NOWHERE) and on `Skipped` (the oracle declined
/// to look at the only thing the chain exists to check). This is the assertion
/// the first version of these tests could never reach: it sat after a full
/// `check_invariants`, which panics on the fixed-id boot collision — a defect
/// this model does not own — so the guard was unreachable code.
fn assert_two_writer_oracle_engaged(report: &RunReport, ref_state: &ReferenceState) {
    assert!(
        !ref_state.peer_writes_delivered().is_empty(),
        "the model records no delivered peer write, so this assertion would judge nothing — the \
         chain did not reach the state it exists to create"
    );
    let verdict = report
        .ran
        .iter()
        .find(|(id, _)| id.0 == "inv-two-writer-peer-writes-land")
        .map(|(_, r)| r.clone())
        .unwrap_or_else(|| {
            panic!(
                "`inv-two-writer-peer-writes-land` did not run against a two-instance CapMap — \
                 the peer-authored partition of the owner's store is scoped out of the \
                 owner-vs-oracle comparison and judged NOWHERE. Ran: {:?}, deselected: {:?}",
                report.ran_ids(),
                report.deselected
            )
        });
    match verdict {
        InvariantResult::Ok => {}
        InvariantResult::Skipped(reason) => panic!(
            "the two-writer oracle SKIPPED after a receiver-authored block and a reverse round \
             ({reason}) — it declined to look at the only thing this chain exists to check"
        ),
        other => panic!("the two-writer oracle failed: {other:?}"),
    }
}

/// **The two-writer model, asserted.** Runs the chain and demands the
/// two-writer oracle ENGAGE and pass — nothing else.
///
/// Not `#[ignore]`d, and deliberately narrower than its sibling below: it runs
/// the harness reconcile over a second writer and judges the peer-authored
/// partition, without also demanding the whole catalog be green over a merged
/// pair of independently-seeded vaults (which the fixed-id boot collision makes
/// impossible until the layout-container increment lands). Without this test
/// the two-writer oracle engages in NO runnable test and could sit at `Skipped`
/// forever.
#[test]
fn a_receiver_authored_block_reaches_the_owner_and_the_two_writer_oracle_engages() {
    let (sut, ref_state) = drive_two_writer_chain();
    // Authorship of every id in the owner's tree: a red is then triaged against
    // provenance rather than presence — an id listing BOTH peers is one both
    // instances minted, not one that crossed.
    for line in sut.runtime().block_on(sut.handle().authorship_dump(true)) {
        eprintln!("[authorship owner] {line}");
    }
    assert_two_writer_oracle_engaged(&sut.run_report_now(&ref_state), &ref_state);
}

/// The SAME chain, judged by the WHOLE catalog — the state the property will be
/// in once the two-writer alphabet is drawable by default.
///
/// ## OPEN, and why it is `#[ignore]`d
/// It reds on the FIXED-ID BOOT COLLISION, not on the two-writer model. Once a
/// receiver→owner round runs, the owner's tree holds two nodes for every id
/// both instances seed independently:
///
/// ```text
/// [inv-blocks-match-ref/loro] actual holds DUPLICATE ids
///   ["block:368857d2-…", "block:journals", "block:journals::action::0",
///    "block:journals::auto-create"]
/// [inv-birth-contract-satisfied] 4 of 42 visible block(s) hold no minted
///   position … block:structural-page … block:receiver-root
/// [inv-viewmodel-entity-ids-subset-of-data] phantom entity … block:receiver-root
/// ```
///
/// The `[authorship owner]` dump names the cause of the first: those ids list
/// `peers {1, 2}` while `block:pair-0` and `block:receiver-root` list
/// `peers {2}` and `block:parent` lists `peers {1}`. Both instances minted
/// them; nothing crossed that should not have. That is the layout-container
/// increment's defect, and subtracting the receiver's boot ids to make it pass
/// is exactly the subtraction that increment exists to remove.
///
/// The other two are a SECOND, separate gap: `inv-birth-contract-satisfied` and
/// `inv-viewmodel-entity-ids-subset-of-data` read the store directly and never
/// consult the seed / unmodeled set, so they judge `block:receiver-root` — a
/// pure `peers {2}` foreign block — as if the owner's model should account for
/// it. The scoping hook cannot reach them. Over-strict, never a false green,
/// and it needs those two bodies to respect the partition.
///
/// The two-writer oracle is asserted FIRST here too, so this test can only ever
/// fail for a reason its sibling above has already cleared.
#[test]
#[ignore = "OPEN (D78): reds on the journals half of the fixed-id boot collision (duplicate block:journals* nodes after a reverse round); the layout half is closed by the device-local layout doc"]
fn the_two_writer_chain_is_green_across_the_whole_catalog() {
    let (sut, ref_state) = drive_two_writer_chain();
    assert_two_writer_oracle_engaged(&sut.run_report_now(&ref_state), &ref_state);
    <Sut as StateMachineTest>::check_invariants(&sut, &ref_state);
}

// ─── The fixed-id boot collision (plan v3 Inc 3) ───────────────────────

/// Boot a pair, pair it read-write, and drive both directions to a sync fixed
/// point. NO writes: the collision is a property of booting and syncing alone.
///
/// Returns each side's live-node counts plus the owner's tree, which is what
/// names the `block:__default__` subtree.
async fn pair_and_settle(
    ref_state: &holon_integration_tests::pbt::reference_state::ReferenceState,
) -> (
    std::collections::BTreeMap<String, usize>,
    std::collections::BTreeMap<String, usize>,
    TreeState,
) {
    let resolver = IdResolver::default();
    let (owner_caps, _receiver_caps, handle, _) =
        boot_two_instances_with_receiver_caps(&resolver, ref_state).await;
    let two = caps_two(&owner_caps);
    two.share_container("holon_tree", "receiver").await;
    drive_to_sync_fixpoint(&two, &handle).await;
    (
        handle.live_node_counts(true).await,
        handle.live_node_counts(false).await,
        handle.loro_tree_state(true, &BTreeSet::new()).await,
    )
}

/// Each block of `owner` that `receiver` lacks or holds otherwise, with both
/// forms, so that a red names the field.
fn blocks_that_differ(owner: &TreeState, receiver: &TreeState) -> Vec<String> {
    owner
        .iter()
        .filter(|(id, block)| receiver.get(*id) != Some(*block))
        .map(|(id, block)| {
            format!(
                "{id}\n   owner: {block:?}\nreceiver: {:?}",
                receiver.get(id)
            )
        })
        .collect()
}

/// The `block:__default__` subtree — every block the bundled `index.org` layout
/// contributes, closed over `parent_id`. This is the set D68.b rules
/// DEVICE-LOCAL, so it is the set the layout container has to carry.
fn layout_subtree(owner_tree: &TreeState) -> BTreeSet<String> {
    let mut closure: BTreeSet<String> = BTreeSet::new();
    closure.insert(holon_api::DEFAULT_DOC_BLOCK_ID.to_string());
    // The tree map is in id order, not parent order, so grow to a fixed point
    // rather than assuming a single pass reaches the leaves.
    loop {
        let before = closure.len();
        for (id, snap) in owner_tree {
            if closure.contains(snap.block.parent_id.as_str()) {
                closure.insert(id.clone());
            }
        }
        if closure.len() == before {
            return closure;
        }
    }
}

/// Ids carried by MORE than one live tree node, optionally restricted to a set.
fn duplicate_ids(
    counts: &std::collections::BTreeMap<String, usize>,
    restrict: Option<&BTreeSet<String>>,
) -> Vec<String> {
    counts
        .iter()
        .filter(|(id, n)| **n > 1 && restrict.is_none_or(|r| r.contains(*id)))
        .map(|(id, n)| format!("{id} ×{n}"))
        .collect()
}

/// **The layout half of the fixed-id boot collision.**
///
/// Both devices seed the bundled `index.org` layout under the SAME fixed ids
/// (`block:root-layout`, `block:__default__`, the sidebars), so once a round
/// carries the receiver's state to the owner every one of those ids names TWO
/// live tree nodes. Every other oracle in this file keys by stable id and so
/// cannot see it — `live_node_counts` counts nodes.
///
/// D68.b rules the layout DEVICE-LOCAL, so the fix is structural: the layout
/// lives in its own `LoroDoc` that never enters the replication set, and this
/// assertion is that increment's green criterion. Deterministic in ~10 s; 25
/// duplicated ids at the time of writing.
#[test]
fn the_device_local_layout_ids_resolve_to_one_live_node_after_a_round() {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    let (owner, receiver, owner_tree) = rt.block_on(pair_and_settle(&ref_state));

    let layout = layout_subtree(&owner_tree);
    assert!(
        layout.len() > 1,
        "the owner's tree holds no `{}` subtree, so this test asserts nothing — the layout seed \
         did not run",
        holon_api::DEFAULT_DOC_BLOCK_ID
    );

    for (side, counts) in [("owner", &owner), ("receiver", &receiver)] {
        let dups = duplicate_ids(counts, Some(&layout));
        assert!(
            dups.is_empty(),
            "{side}: {} device-local layout id(s) resolve to MORE than one live Loro node after a \
             round — both devices minted the bundled layout independently and replication carried \
             both mintings:\n  {}",
            dups.len(),
            dups.join("\n  ")
        );
    }
}

/// **The whole fixed-id boot collision, layout and replicated alike.**
///
/// The strict statement of the same law over EVERY id: after a whole-vault
/// round, no block id may name two live tree nodes on either side. It is
/// strictly stronger than the layout test above, and it stays red on the
/// families a device-local layout container cannot reach — `block:journals`
/// and its machinery, and the rule-minted journal day block, all of which are
/// replicated content that both devices mint independently at boot.
///
/// Those families need a boot-ORDER answer, not a container answer: the seed
/// is already idempotent against a node the tree holds
/// (`BlockCellRegistry::create_entity` skips the create when
/// `resolve_to_tree_id` resolves), so a receiver that bootstrapped from the
/// owner's snapshot BEFORE its first seed would never mint the second node.
/// Un-ignore once that order is ruled and wired.
#[test]
#[ignore = "OPEN (D78): the replicated fixed-id roots — block:journals + its machinery and the \
            rule-minted journal day block — are minted independently on both devices before the \
            first sync; they need a boot-ORDER answer, not a container answer"]
fn every_fixed_boot_id_resolves_to_one_live_node_after_a_round() {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    let (owner, receiver, _) = rt.block_on(pair_and_settle(&ref_state));

    for (side, counts) in [("owner", &owner), ("receiver", &receiver)] {
        let dups = duplicate_ids(counts, None);
        assert!(
            dups.is_empty(),
            "{side}: {} block id(s) resolve to MORE than one live Loro node after a round:\n  {}",
            dups.len(),
            dups.join("\n  ")
        );
    }
}

// ─── Production whole-store pairing ─────────────────────────────────────────

/// The entity and operation names the receiver-side pairing operation is
/// dispatched under. Named here so the test drives the SHIPPING path — a
/// pairing that only the harness can start proves nothing about a device.
const PAIRING_ENTITY: &str = "device";
const PAIR_OFFER_OP: &str = "pair_offer";
const PAIR_ACCEPT_OP: &str = "pair_with_owner";

/// Dispatch one operation on one side's production engine. The `Err` is
/// returned rather than raised so a caller can put a missing operation INTO
/// the oracle's failure message instead of masking the oracle with a panic.
async fn dispatch_pairing_op(
    handle: &holon_integration_tests::pbt::composed::wide_e2e::WideHandle,
    side: &str,
    op: &str,
    params: holon_api::StorageEntity,
) -> anyhow::Result<holon_api::OpOutcome> {
    let engine = handle.engine().unwrap_or_else(|| {
        panic!("the {side} instance has no backend engine; pairing dispatches through it")
    });
    let entity: holon_api::EntityName = PAIRING_ENTITY.to_string().into();
    engine
        .execute_operation(&entity, op, params, holon_api::OpOrigin::User)
        .await
}

/// Read the invite out of `pair_offer`'s response — a JSON object carried as a
/// string, the shape `share_subtree` returns its ticket in. `Err` carries the
/// diagnostic for a response that holds no invite, kept separate so an oracle
/// can quote it without quoting a live invite.
fn invite_from_response(v: &holon_api::Value) -> Result<String, String> {
    let Some(text) = v.as_string() else {
        return Err(format!(
            "`{PAIR_OFFER_OP}` returned a non-string response: {v:?}"
        ));
    };
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(json) => json["invite"].as_str().map(str::to_string).ok_or_else(|| {
            format!("`{PAIR_OFFER_OP}` returned a response with no `invite` field: {text}")
        }),
        Err(e) => Err(format!(
            "`{PAIR_OFFER_OP}` returned a response that is not JSON ({e}): {text}"
        )),
    }
}

/// What a failing pairing oracle may print about the offer. An invite is a
/// bearer credential over every container for its whole TTL, so the fingerprint
/// — never the invite — is what reaches the log.
fn describe_offer(offer: &Result<String, String>) -> String {
    match offer {
        Ok(invite) => holon_loro::device_pairing_op::invite_fingerprint(invite),
        Err(diagnostic) => diagnostic.clone(),
    }
}

/// Run the production pairing: the owner mints an invite, the receiver consumes
/// it and, when its copy is ready, starts again, because the start finishes the
/// join. Returns the two dispatch results verbatim — including their errors,
/// which the oracles quote.
async fn run_production_pairing(
    caps: holon_pbt_core::composition::CapMap,
    handle: std::sync::Arc<holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle>,
) -> (
    std::sync::Arc<holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle>,
    Result<String, String>,
    Result<(), String>,
) {
    let offer = mint_pairing_invite(&handle, "write").await;
    let invite = match offer {
        Ok(invite) => invite,
        Err(diagnostic) => {
            // The offer's error is returned on BOTH legs: a test that only
            // reads the accept result must still see why the pair never
            // started.
            return (handle, Err(diagnostic.clone()), Err(diagnostic));
        }
    };
    let accepted = consume_pairing_invite(&handle, &invite).await;
    let handle = if accepted.is_ok() {
        handle.restart_receiver(caps).await
    } else {
        handle
    };
    assert_no_machine_keychain_access().await;
    (handle, Ok(invite), accepted)
}

/// Judge this process's keychain custody with the catalog's own invariant, at
/// the one seam in this file that drives the PRODUCTION pairing op.
///
/// The catalog entry runs on every composed case but can never fail: no
/// drawable transition mints a share secret — `ShareContainer` grants a
/// membership cert inside the slice's sharing runtime and never reaches
/// `share_subtree`. The production pairing op does, so THIS call, not the
/// catalog entry, is what turns a leak red.
async fn assert_no_machine_keychain_access() {
    use holon_integration_tests::pbt::invariants::bodies::no_machine_keychain_access::InvNoMachineKeychainAccess;
    use holon_pbt_core::invariant::Invariant;
    use holon_pbt_core::invariant::InvariantResult;

    if let InvariantResult::Fail(why) =
        Invariant::<(), ()>::check(&InvNoMachineKeychainAccess, &(), &()).await
    {
        panic!("{why}");
    }
}

/// Mint one invite on the owner. `Err` carries why no invite exists.
async fn mint_pairing_invite(
    handle: &std::sync::Arc<
        holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle,
    >,
    capability: &str,
) -> Result<String, String> {
    let mut params = holon_api::StorageEntity::new();
    params.insert(
        "capability".into(),
        holon_api::Value::String(capability.into()),
    );
    match dispatch_pairing_op(handle.owner(), "owner", PAIR_OFFER_OP, params).await {
        Ok(outcome) => match outcome.response {
            Some(v) => invite_from_response(&v),
            None => Err(format!("`{PAIR_OFFER_OP}` returned no response payload")),
        },
        Err(e) => Err(format!("`{PAIR_OFFER_OP}` failed: {e:#}")),
    }
}

async fn consume_pairing_invite(
    handle: &std::sync::Arc<
        holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle,
    >,
    invite: &str,
) -> Result<(), String> {
    let session = handle.receiver().frontend().map(|f| f.session());
    let session = session.unwrap_or_else(|| panic!("the receiver has no session"));
    let end = session.join_device(invite.to_string()).await;
    handle
        .assert_no_logged_operation_holds(invite, "pairing invite")
        .await;
    let end = end.map_err(|e| format!("`{PAIR_ACCEPT_OP}` failed: {e:#}"))?;
    let holon_api::JoinEnd::Ready = end else {
        return Err(format!("`{PAIR_ACCEPT_OP}` failed: {end:?}"));
    };
    Ok(())
}

/// **D68.b + D71.b.** The production pairing operation replicates the WHOLE
/// store: after one pairing and a sync fixed point, every container the owner
/// advertises is converged on the receiver.
///
/// This is deliberately not `pair_and_settle`, which mints the membership cert
/// inside the harness. Here the cert, the advertiser and the dial all come from
/// the operation under test, so a production path that stops granting — or
/// stops replicating past the root container — fails here.
#[test]
fn production_pairing_replicates_the_whole_store() {
    production_pairing_replicates_over(TransportChoice::from_env());
}

/// The same property pinned to the SHIPPING wire, so the landing gate covers
/// iroh whether or not anyone sets the environment variable.
#[test]
fn production_pairing_replicates_the_whole_store_over_iroh() {
    production_pairing_replicates_over(TransportChoice::Iroh);
}

fn production_pairing_replicates_over(transport: TransportChoice) {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    rt.block_on(async {
        let resolver = IdResolver::default();
        let (caps, handle, _) = holon_integration_tests::pbt::composed::two_instance::boot_two_instances_with_an_empty_receiver_on(&resolver, &ref_state, transport).await;

        let (handle, invite, accepted) = run_production_pairing(caps, handle).await;
        drive_to_sync_fixpoint(&two_of(&handle), &handle).await;

        let owner_tree = handle.loro_tree_state(true, &BTreeSet::new()).await;
        let device_local: BTreeSet<holon_api::EntityUri> = layout_subtree(&owner_tree)
            .iter()
            .map(|id| {
                holon_api::EntityUri::parse(id)
                    .unwrap_or_else(|e| panic!("the layout subtree holds a non-URI id {id:?}: {e}"))
            })
            .collect();
        let owner = handle.loro_tree_state(true, &device_local).await;
        let receiver = handle.loro_tree_state(false, &device_local).await;

        assert!(
            !owner.is_empty(),
            "the owner's replicated tree is empty outside the device-local layout, so convergence \
             here would be vacuous"
        );
        let missing = blocks_that_differ(&owner, &receiver);
        assert!(
            missing.is_empty(),
            "after `{PAIRING_ENTITY}.{PAIR_OFFER_OP}` + `{PAIRING_ENTITY}.{PAIR_ACCEPT_OP}` and a \
             sync fixed point on the {} wire, {} of {} replicated block(s) have not converged on \
             the receiver: {missing:?}\n  offer: {}\n  accept: {accepted:?}",
            transport.kind().as_str(),
            missing.len(),
            owner.len(),
            describe_offer(&invite),
        );
    });
}

/// A store whose update is longer than 10 MiB pairs like a small one: the
/// receiver ends with each of the owner's texts. One fixed case, because each
/// one boots two whole instances; the sizes are drawn on the exchange itself,
/// in `holon-loro`'s `exchange_pbt`.
#[test]
fn production_pairing_replicates_a_store_longer_than_ten_mebibytes_over_iroh() {
    const BLOCK: usize = 32 * 1024;
    const BLOCKS: usize = 14 * 1024 * 1024 / BLOCK;

    let rt = rt();
    let ref_state = wide_e2e_ref();
    rt.block_on(async {
        let resolver = IdResolver::default();
        let (caps, handle, _) = holon_integration_tests::pbt::composed::two_instance::boot_two_instances_with_an_empty_receiver_on(&resolver, &ref_state, TransportChoice::Iroh).await;
        let page = day_block(&handle, true).await;
        // Letters that do not compress, from a linear congruential generator.
        let mut state = 1u64;
        let notes: Vec<_> = (0..BLOCKS)
            .map(|n| {
                let text = (0..BLOCK)
                    .map(|_| {
                        state = state
                            .wrapping_mul(6364136223846793005)
                            .wrapping_add(1442695040888963407);
                        char::from(b'a' + (state >> 32) as u8 % 26)
                    })
                    .collect();
                (page.clone(), format!("block:long-{n}"), text)
            })
            .collect();
        seed_notes(handle.owner(), notes.clone()).await;

        let (handle, _, accepted) = run_production_pairing(caps, handle).await;
        accepted.unwrap_or_else(|e| panic!("pairing with a long store failed: {e}"));

        let receiver = handle.loro_tree_state(false, &BTreeSet::new()).await;
        let missing: Vec<&String> = notes
            .iter()
            .filter(|(_, id, text)| {
                receiver.get(id).map(|b| b.block.content.as_str()) != Some(text.as_str())
            })
            .map(|(_, id, _)| id)
            .collect();
        assert!(
            missing.is_empty(),
            "{} of {BLOCKS} long blocks are not on the receiver: {missing:?}",
            missing.len()
        );
    });
}

/// **D93.a.** The pairing disclosure hands the user both halves: how many of
/// this device's blocks kept a conflict copy, and a query that finds them. A
/// count with no way to reach the blocks is a number nobody can act on.
#[test]
fn production_pairing_discloses_conflict_copies_and_how_to_find_them() {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    rt.block_on(async {
        let resolver = IdResolver::default();
        let (caps, handle, _) =
            holon_integration_tests::pbt::composed::two_instance::boot_two_instances_with_a_diverging_receiver_on(&resolver, &ref_state, TransportChoice::Relay).await;

        let (handle, _, accepted) = run_production_pairing(caps, handle).await;
        accepted.unwrap_or_else(|e| panic!("the pair must be accepted before it can disclose: {e}"));

        let told = handle
            .receiver()
            .frontend()
            .and_then(|f| f.degraded_bus())
            .expect("the receiver's session has a condition bus")
            .current();
        let counts: Vec<usize> = told
            .iter()
            .filter_map(|c| match &c.reason {
                holon_conditions::ConditionKind::PairingReimportedLocalContent {
                    conflict_copies,
                    ..
                } => Some(*conflict_copies),
                _ => None,
            })
            .collect();
        assert_eq!(
            counts,
            [1],
            "the receiver diverged on exactly one id, so the start must count exactly one \
             conflict copy — a count that cannot move names nothing; got {told:?}"
        );
        let query = holon_loro::device_pairing_op::conflict_copies_query();
        assert!(
            query.contains(holon_loro::device_pairing_op::CONFLICT_OF_PROPERTY),
            "the disclosed query must select on the property the copies actually carry, so it \
             keeps finding them when the id derivation changes; got {query:?}"
        );
    });
}

/// **D73.a.** A receiver that already holds a per-subtree MOUNT must be refused
/// — loudly, naming each mount — rather than pairing into a store whose mounts
/// the owner's snapshot knows nothing about.
#[test]
fn production_pairing_refuses_a_receiver_that_holds_mounts() {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    rt.block_on(async {
        let resolver = IdResolver::default();
        let (caps, handle, _) =
            holon_integration_tests::pbt::composed::two_instance::boot_two_instances_with_an_empty_receiver_on(&resolver, &ref_state, TransportChoice::Relay).await;

        let mount = mount_the_owners_subtree_on_the_receiver(&handle).await;
        let (_handle, _, accepted) = run_production_pairing(caps, handle).await;

        let refusal = accepted.expect_err(
            "pairing a receiver that holds a mount SUCCEEDED; the mount's shared doc is outside \
             the owner's replication set, so the pair silently drops it",
        );
        assert!(
            refusal.contains(&mount),
            "the refusal must name the share that caused it, by the id the user can unshare it \
             by; got: {refusal}"
        );
    });
}

/// **D72.a.** A receiver paired under a READ-only grant cannot write back: the
/// owner's acceptor refuses the reverse leg, naming the missing capability.
/// The capability decision must be the acceptor's — a receiver that merely
/// declines to push would pass a weaker version of this.
///
/// The read/write rule lives in `holon_sharing::acceptor::admit`, which the
/// production iroh leg never reaches: that leg authorizes in
/// `share_enrollment::acceptor_enroll`, which proves possession of a
/// `CapabilitySecret` and has no Read/Write dimension at all. So
/// `Capability::Read` is unenforceable over the shipping wire, and closing that
/// is an architecture decision, not a fix this test can drive.
#[test]
#[ignore = "OPEN (D86): `pair_offer` refuses a read grant outright, because the production iroh \
            leg authorizes via CapabilitySecret enrollment and carries no Read/Write dimension — \
            `acceptor::admit`, where the rule lives, has no caller on that path. Un-ignore \
            together with that refusal once D86 lands the enforcing gate"]
fn a_read_only_pairing_cannot_write_back_to_the_owner() {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    rt.block_on(async {
        let resolver = IdResolver::default();
        let (caps, handle, _) =
            holon_integration_tests::pbt::composed::two_instance::boot_two_instances_with_an_empty_receiver_on(&resolver, &ref_state, TransportChoice::Relay).await;

        let invite = mint_pairing_invite(&handle, "read")
            .await
            .expect("a read-only pair offer must be mintable");
        consume_pairing_invite(&handle, &invite).await.expect(
            "accepting a read-only invite must succeed — the grant is valid, it is the write \
             that is not",
        );
        let handle = handle.restart_receiver(caps).await;
        let two = two_of(&handle);
        drive_to_sync_fixpoint(&two, &handle).await;

        let reverse = two.sync_now(false).await;
        assert!(
            !reverse.unauthorized.is_empty(),
            "the owner ADMITTED a read-only peer's write-back. Refusals: {:?}",
            reverse.refusals
        );
    });
}

/// **D86.** A read grant nothing downstream enforces is refused at the offer,
/// not minted and reported as granted.
#[test]
fn a_read_only_pair_offer_is_refused_until_the_wire_can_enforce_it() {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    rt.block_on(async {
        let resolver = IdResolver::default();
        let (_caps, handle, _) =
            holon_integration_tests::pbt::composed::two_instance::boot_two_instances_with_an_empty_receiver_on(&resolver, &ref_state, TransportChoice::Relay).await;

        let offer = mint_pairing_invite(&handle, "read").await;
        let Err(refusal) = offer else {
            panic!("a read-only pair offer was MINTED, and the iroh leg grants write");
        };
        assert!(
            refusal.contains("D86"),
            "the refusal must name the open decision so the user can find out when read pairing \
             arrives; got: {refusal}"
        );
    });
}

/// A second offer while one is live is refused: minting again would strand the
/// live offer's advertisements, which no invite then names and `pair_cancel`
/// can no longer reach.
#[test]
fn a_second_pair_offer_while_one_is_live_is_refused() {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    rt.block_on(async {
        let resolver = IdResolver::default();
        let (_caps, handle, _) =
            holon_integration_tests::pbt::composed::two_instance::boot_two_instances_with_an_empty_receiver_on(&resolver, &ref_state, TransportChoice::Relay).await;

        mint_pairing_invite(&handle, "write")
            .await
            .expect("the first offer mints");
        let second = mint_pairing_invite(&handle, "write").await;
        let Err(refusal) = second else {
            panic!("a second offer was minted while the first was still advertising");
        };
        assert!(
            refusal.contains("pair_cancel"),
            "the refusal must name the way out; got: {refusal}"
        );
    });
}

/// `pair_cancel` withdraws the offer: the invite it minted no longer pairs, and
/// the containers it advertised can be offered again.
#[test]
fn pairing_after_pair_cancel_is_refused() {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    rt.block_on(async {
        let resolver = IdResolver::default();
        let (_caps, handle, _) =
            holon_integration_tests::pbt::composed::two_instance::boot_two_instances_with_an_empty_receiver_on(&resolver, &ref_state, TransportChoice::Relay).await;

        let invite = mint_pairing_invite(&handle, "write")
            .await
            .expect("the offer mints");
        dispatch_pairing_op(
            handle.owner(),
            "owner",
            "pair_cancel",
            holon_api::StorageEntity::new(),
        )
        .await
        .expect("pair_cancel withdraws the live offer");

        let accepted = consume_pairing_invite(&handle, &invite).await;
        assert!(
            accepted.is_err(),
            "a cancelled invite still paired; cancellation is the only revocation this offer has"
        );
        mint_pairing_invite(&handle, "write")
            .await
            .expect("after a cancel the containers are free to be offered again");
    });
}

/// The receiver's journal day block — the one its own auto-create rule minted
/// at boot, and the only child of `block:journals` that is not machinery.
async fn receiver_day_block(
    handle: &std::sync::Arc<
        holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle,
    >,
) -> holon_api::EntityUri {
    day_block(handle, false).await
}

async fn day_block(
    handle: &std::sync::Arc<
        holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle,
    >,
    owner: bool,
) -> holon_api::EntityUri {
    const JOURNALS: &str = "block:journals";
    let tree = handle.loro_tree_state(owner, &BTreeSet::new()).await;
    let days: Vec<&String> = tree
        .iter()
        .filter(|(id, snap)| {
            snap.block.parent_id.as_str() == JOURNALS && !id.starts_with("block:journals::")
        })
        .map(|(id, _)| id)
        .collect();
    assert_eq!(
        days.len(),
        1,
        "the instance must hold exactly the one day block its auto-create rule mints; got {days:?}"
    );
    holon_api::EntityUri::parse(days[0])
        .unwrap_or_else(|e| panic!("the day block id {:?} is not a URI: {e}", days[0]))
}

/// Give the receiver a mount by accepting a share of one of the owner's
/// subtrees — the state D73.a refuses to pair over. Returns the share's handle:
/// the id the user knows it by, which `unshare` takes.
async fn mount_the_owners_subtree_on_the_receiver(
    handle: &std::sync::Arc<
        holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle,
    >,
) -> String {
    // A block the receiver does not hold: a share keeps its root's id on every
    // peer, so a root the receiver already has (the date-minted journal day
    // page both devices seed) is refused as a shadowing collision.
    let owner_tree = handle.loro_tree_state(true, &BTreeSet::new()).await;
    let receiver_tree = handle.loro_tree_state(false, &BTreeSet::new()).await;
    let shareable = owner_tree
        .keys()
        .find(|id| {
            id.as_str() != holon_api::DEFAULT_DOC_BLOCK_ID && !receiver_tree.contains_key(*id)
        })
        .expect("the owner's seeded tree holds a block the receiver does not")
        .clone();

    let mut share = holon_api::StorageEntity::new();
    share.insert("id".into(), holon_api::Value::String(shareable));
    share.insert("retention".into(), holon_api::Value::String("none".into()));
    let shared = dispatch_tree_op(handle.owner(), "owner", "share_subtree", share).await;
    // Judged BEFORE the result is unwrapped: `share_subtree` files the share's
    // capability secret, so this is the one seam in the keystone family that
    // can move the counter, and the invariant has to win the race against the
    // op's own error for its verdict to be the one the reader sees.
    assert_no_machine_keychain_access().await;
    let shared = shared
        .expect("share_subtree")
        .response
        .and_then(|v| v.as_string().map(str::to_string))
        .expect("share_subtree returns a response");
    let ticket = serde_json::from_str::<serde_json::Value>(&shared)
        .expect("share_subtree's response is JSON")["ticket"]
        .as_str()
        .expect("share_subtree's response carries a ticket")
        .to_string();

    // The mount hangs under the receiver's journal day block, not under the
    // layout root: the layout lives in the DEVICE-LOCAL document (D77.b) and
    // has no row in the block store `accept_shared_subtree` resolves parents
    // against, so a layout parent fails the accept before pairing is reached.
    let mut accept = holon_api::StorageEntity::new();
    accept.insert(
        "parent_id".into(),
        holon_api::Value::String(receiver_day_block(handle).await.to_string()),
    );
    accept.insert("ticket".into(), holon_api::Value::String(ticket.clone()));
    let accepted = dispatch_tree_op(
        handle.receiver(),
        "receiver",
        "accept_shared_subtree",
        accept,
    )
    .await;
    handle
        .assert_no_logged_operation_holds(&ticket, "share ticket")
        .await;
    accepted
        .expect("accept_shared_subtree")
        .response
        .and_then(|v| v.as_string().map(str::to_string))
        .map(|json| {
            serde_json::from_str::<serde_json::Value>(&json)
                .expect("accept_shared_subtree's response is JSON")["handle"]
                .as_str()
                .expect("accept_shared_subtree's response carries the share's handle")
                .to_string()
        })
        .expect("accept_shared_subtree returns the share's handle")
}

async fn dispatch_tree_op(
    handle: &holon_integration_tests::pbt::composed::wide_e2e::WideHandle,
    side: &str,
    op: &str,
    params: holon_api::StorageEntity,
) -> anyhow::Result<holon_api::OpOutcome> {
    let engine = handle
        .engine()
        .unwrap_or_else(|| panic!("the {side} instance has no backend engine"));
    let entity: holon_api::EntityName = "tree".to_string().into();
    engine
        .execute_operation(&entity, op, params, holon_api::OpOrigin::User)
        .await
}
// ─── D78.d: pairing a phone that was already used STANDALONE ────────────────

/// Ids the receiver authors while standalone. Fixed, so a red names the same
/// block every run and two runs' failure messages are comparable.
const SOLO_NOTE: &str = "block:solo-note";
const SOLO_CHILD: &str = "block:solo-child";
const SOLO_GRANDCHILD: &str = "block:solo-grandchild";

/// What a week of standalone phone use leaves behind: a note under the day
/// block this device's OWN auto-create rule minted, and two levels under it.
///
/// The day block is the load-bearing part. Its id is a pure function of the
/// date, so the owner minted the SAME id for the same day — which is exactly
/// the collision pairing must resolve by re-parenting rather than by merging
/// two independently-minted nodes.
async fn write_solo_content(
    handle: &std::sync::Arc<
        holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle,
    >,
) -> holon_api::EntityUri {
    let day = receiver_day_block(handle).await;
    for (parent, content, id) in [
        (day.as_str(), "bought milk", SOLO_NOTE),
        (SOLO_NOTE, "two litres", SOLO_CHILD),
        (SOLO_CHILD, "the blue carton", SOLO_GRANDCHILD),
    ] {
        handle
            .receiver_create_block(
                &holon_api::EntityUri::parse(parent).expect("a well-formed solo parent uri"),
                content,
                &holon_api::EntityUri::parse(id).expect("a well-formed solo block uri"),
            )
            .await;
    }
    day
}

/// Boot with an empty receiver, let the RECEIVER write standalone, then run the
/// PRODUCTION pairing and settle. The writes land before any pairing, which is
/// the whole scenario: the phone minted its own journals family at boot and
/// hung content off it, so pairing meets a store whose fixed ids already
/// collide with the owner's.
async fn solo_then_pair(
    ref_state: &holon_integration_tests::pbt::reference_state::ReferenceState,
) -> (
    holon_api::EntityUri,
    Result<(), String>,
    std::sync::Arc<holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle>,
) {
    let resolver = IdResolver::default();
    let (caps, handle, _) = holon_integration_tests::pbt::composed::two_instance::boot_two_instances_with_an_empty_receiver_on(&resolver, ref_state, TransportChoice::Relay).await;

    let day = write_solo_content(&handle).await;
    let (handle, _, accepted) = run_production_pairing(caps, handle).await;

    // The harness's own grant, so the RELAY wire carries the receiver→owner
    // leg. Pairing has already done its work by here (archive, bootstrap,
    // re-import); this is the transport scaffolding every other test in this
    // file uses, and without it the union oracle could only ever read one side.
    let two = two_of(&handle);
    two.share_container("holon_tree", "receiver").await;
    drive_to_sync_fixpoint(&two, &handle).await;
    (day, accepted, handle)
}

/// The recipe step the receiver's OWN `.cook` file ingests as, and the block
/// this device hung under it before it was ever paired. `CookFormatAdapter`
/// derives the step id from the file path, so the owner minted the same one.
const RECEIVER_RECIPE_STEP: &str = "block:Gr%C3%BCne%20Keystone-So%C3%9Fe.cook::b::0";
const SOLO_RECIPE_NOTE: &str = "block:solo-recipe-note";
/// The negative control's block: same device, same pre-pair seeding route,
/// same re-import — only the parent's home differs.
const SOLO_ORDINARY_NOTE: &str = "block:solo-ordinary-note";

/// The production write-tier authority of ONE side — the object that device's
/// own dispatcher, content cell and pairing re-import all consult. Asking the
/// receiver for its verdict is the point: a re-import that skipped the
/// authority leaves this answering `None`.
async fn write_tier_of(
    handle: &std::sync::Arc<
        holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle,
    >,
    owner: bool,
) -> std::sync::Arc<dyn holon_core::WriteTierAuthority> {
    let side = if owner {
        handle.owner()
    } else {
        handle.receiver()
    };
    side.frontend()
        .expect("both instances boot the full_headless frontend")
        .write_tier_authority()
        .await
        .expect("a vault-rooted composition registers the write-tier authority")
}

/// Put TWO blocks in the receiver's Loro tree directly: one under the
/// read-only-homed recipe step, one under an ordinary parent.
///
/// Directly, because the production dispatcher REFUSES a user create under the
/// recipe — correctly, and that refusal is already pinned. What this models is
/// the block being present before the pair for any other reason (an earlier
/// sync, a file that was writable when it was written), which is all the
/// re-import needs to meet.
///
/// The second block is the negative control, and it is seeded by the SAME
/// route through the SAME re-import so that the parent's home is the only
/// thing that differs between them. Without it, both oracles below would also
/// pass against an authority that refused every block in the store.
async fn seed_the_receivers_pre_pair_notes(
    handle: &std::sync::Arc<
        holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle,
    >,
    ordinary_parent: &holon_api::EntityUri,
) {
    let recipe_step =
        holon_api::EntityUri::parse(RECEIVER_RECIPE_STEP).expect("a literal recipe-step uri");
    seed_notes(
        handle.receiver(),
        vec![
            (
                recipe_step,
                SOLO_RECIPE_NOTE.to_string(),
                "use duck eggs next time".to_string(),
            ),
            (
                ordinary_parent.clone(),
                SOLO_ORDINARY_NOTE.to_string(),
                "bought milk".to_string(),
            ),
        ],
    )
    .await;
}

/// Create text blocks, each `(parent, id, text)`, in the Loro tree of one
/// instance directly.
async fn seed_notes(
    side: &holon_integration_tests::pbt::composed::wide_e2e::WideHandle,
    notes: Vec<(holon_api::EntityUri, String, String)>,
) {
    let store = side
        .frontend()
        .expect("both instances boot the full_headless frontend")
        .loro_doc_store()
        .expect("both instances boot with Loro as the block authority");
    let doc = store
        .get_doc(holon_loro::DocScope::Global)
        .await
        .expect("the global document");
    let blocks = notes
        .into_iter()
        .map(
            |(parent_id, id, text)| holon_loro::loro_backend::NewBlockWithProperties {
                parent_id,
                id: holon_api::EntityUri::parse(&id).expect("a note uri"),
                content: holon_api::BlockContent::text(text),
                properties: std::collections::HashMap::new(),
                edges: holon_api::BlockEdges::default(),
            },
        )
        .collect();
    holon_loro::loro_backend::LoroBackend::from_document(
        doc,
        std::sync::Arc::new(holon_api::SystemClock),
    )
    .create_blocks_with_properties(blocks)
    .await
    .expect("seeding the notes");
}

/// The block `id` as the receiver holds it after the pair, with the parent the
/// re-import gave it — or a failure naming which of the two went missing, so
/// an oracle below can never read as satisfied because its subject is absent.
fn reimported<'a>(
    tree: &'a std::collections::BTreeMap<String, holon_api::SnapshotBlock>,
    id: &str,
    expected_parent: &str,
) -> &'a holon_api::SnapshotBlock {
    let block = tree.get(id).unwrap_or_else(|| {
        panic!(
            "`{id}` is absent after the pair, so the tier oracle over it would be vacuous — the \
             re-import did not carry it into the adopted store"
        )
    });
    assert_eq!(
        block.block.parent_id.as_str(),
        expected_parent,
        "`{id}` was re-imported under {:?}, not under `{expected_parent}`, so this run measures a \
         different placement than the one under test",
        block.block.parent_id.as_str()
    );
    block
}

/// Whether the receiver refuses the note under the recipe, and how a user edit
/// of it ends there.
async fn recipe_note_verdict(
    handle: &std::sync::Arc<
        holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle,
    >,
    text: &str,
) -> (Option<String>, Result<(), String>) {
    use holon_pbt_core::capabilities::SutReadOnlyEditAttempt;

    let refusal = write_tier_of(handle, false)
        .await
        .refusal_for(SOLO_RECIPE_NOTE)
        .expect("the receiver's authority answers")
        .map(|refusal| format!("{refusal:?}"));
    let edit = handle
        .receiver()
        .frontend()
        .expect("the receiver boots the full_headless frontend")
        .attempt_read_only_edit(SOLO_RECIPE_NOTE, text)
        .await;
    (refusal, edit)
}

/// **The third write-tier seam, in the composed two-instance slice (D118.a).**
///
/// The whole-store pairing re-import writes through `BlockOrdering`, never the
/// operation dispatcher, so nothing it does is judged by the dispatcher's
/// write-tier gate. The re-import runs at the start, so a block it places under
/// a document homed in a `WriteTier::ReadOnly` file must get the verdict that
/// the same block has after any other restart, never a weaker one.
///
/// Driven through the shipping path: `device.pair_offer` on the owner and
/// `device.pair_with_owner` on the receiver, both dispatched on their own
/// production engines, and the verdict read off the RECEIVER's own authority.
///
/// The receiver restarts once before the pair, which gives the expected values:
/// (a) the verdict on the re-imported block is the one from that restart;
/// (b) a user edit aimed at it through the receiver's production engine ends as
///     it did after that restart;
/// (c) a second block, re-imported the same way under an ORDINARY parent, is
///     NOT refused and DOES take a user edit, while the recipe's own step stays
///     refused.
#[test]
fn a_pairing_reimport_under_a_read_only_home_is_refused_as_after_any_restart() {
    use holon_pbt_core::capabilities::SutReadOnlyEditAttempt;

    let rt = rt();
    let ref_state = wide_e2e_ref();
    rt.block_on(async {
        let resolver = IdResolver::default();
        let (caps, handle, _) = holon_integration_tests::pbt::composed::two_instance::boot_two_instances_with_a_read_only_homed_receiver_on(&resolver, &ref_state, TransportChoice::Relay).await;

        // The premise: this run armed the seam. Without it (b) could pass
        // because nothing on this device is read-only-homed at all.
        let receiver_tier = write_tier_of(&handle, false).await;
        assert!(
            receiver_tier
                .refusal_for(RECEIVER_RECIPE_STEP)
                .expect("the receiver's authority answers")
                .is_some(),
            "the receiver's boot did not record `{RECEIVER_RECIPE_STEP}` as read-only-homed, so \
             this run never armed the pairing seam under test"
        );

        let day = receiver_day_block(&handle).await;
        seed_the_receivers_pre_pair_notes(&handle, &day).await;
        drop(receiver_tier);
        let handle = handle.restart_receiver(caps).await;
        let after_restart = recipe_note_verdict(&handle, "rewritten once").await;
        let (handle, _, accepted) =
            run_production_pairing(holon_pbt_core::composition::CapMap::new(), handle).await;
        accepted.unwrap_or_else(|e| {
            panic!("pairing a receiver that holds its own content was REFUSED: {e}")
        });

        let receiver_tree = handle.loro_tree_state(false, &BTreeSet::new()).await;
        reimported(&receiver_tree, SOLO_RECIPE_NOTE, RECEIVER_RECIPE_STEP);
        reimported(&receiver_tree, SOLO_ORDINARY_NOTE, day.as_str());
        let receiver_tier = write_tier_of(&handle, false).await;

        // (a) and (b)
        assert_eq!(
            recipe_note_verdict(&handle, "rewritten twice").await,
            after_restart,
            "`{SOLO_RECIPE_NOTE}` is judged in another way after the join than after a plain \
             restart (the refusal, the end of an edit)"
        );
        assert!(
            receiver_tier
                .refusal_for(RECEIVER_RECIPE_STEP)
                .expect("the receiver's authority answers")
                .is_some(),
            "the join took the refusal from `{RECEIVER_RECIPE_STEP}`, a block of the recipe file"
        );

        // (c) the control. Same device, same seeding route, same re-import,
        // ordinary parent — so a `Some` here would mean the authority refuses
        // by something other than the home.
        assert_eq!(
            receiver_tier
                .refusal_for(SOLO_ORDINARY_NOTE)
                .expect("the receiver's authority answers"),
            None,
            "`{SOLO_ORDINARY_NOTE}` hangs under an ordinary parent, yet the receiver's authority \
             refuses it too — the tier verdict is not reading the home"
        );
        handle
            .receiver()
            .frontend()
            .expect("the receiver boots the full_headless frontend")
            .attempt_read_only_edit(SOLO_ORDINARY_NOTE, "two litres")
            .await
            .expect(
                "a user edit to an ordinary re-imported block was REFUSED; the write-tier gate is \
                 refusing beyond the read-only home, which makes the refusal above meaningless",
            );
    });
}

/// **Pairing a phone that was already used standalone (D78.d).**
///
/// The ruling: pairing a non-empty receiver does NOT merge two CRDT histories.
/// The receiver archives its documents, bootstraps from the owner's snapshot,
/// and re-imports its own content as ordinary new operations — a node whose id
/// the owner also holds is not re-created, its children are appended under the
/// owner's node of that id.
///
/// Four oracles, one per clause:
/// (a) content union — every receiver-authored block is live on BOTH sides
///     under its own uuid, with its content;
/// (b) one live node per fixed id, the device-local layout family excluded;
/// (c) the archive directory holds the pre-pair documents;
/// (d) no user block was lost or twinned.
#[test]
fn pairing_a_receiver_that_was_used_standalone_keeps_its_content_and_one_node_per_fixed_id() {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    rt.block_on(async {
        let (day, accepted, handle) = solo_then_pair(&ref_state).await;
        accepted.unwrap_or_else(|e| {
            panic!(
                "pairing a receiver that holds standalone content was REFUSED; D78.d replaces the \
                 refusal with archive + bootstrap + re-import: {e}"
            )
        });

        let owner_tree = handle.loro_tree_state(true, &BTreeSet::new()).await;
        let receiver_tree = handle.loro_tree_state(false, &BTreeSet::new()).await;
        let solo = [
            (SOLO_NOTE, "bought milk", day.as_str()),
            (SOLO_CHILD, "two litres", SOLO_NOTE),
            (SOLO_GRANDCHILD, "the blue carton", SOLO_CHILD),
        ];

        // (a) content union, with the phone's uuids and its parent links kept.
        for (side, tree) in [("owner", &owner_tree), ("receiver", &receiver_tree)] {
            for (id, content, parent) in solo {
                let block = tree.get(id).unwrap_or_else(|| {
                    panic!(
                        "{side}: `{id}`, written on the phone BEFORE it was paired, is absent — \
                         pairing lost content the phone had already stored"
                    )
                });
                assert!(
                    block.block.content.contains(content),
                    "{side}: `{id}` reads {:?}, not the {content:?} the phone wrote",
                    block.block.content
                );
                assert_eq!(
                    block.block.parent_id.as_str(),
                    parent,
                    "{side}: `{id}` was re-imported under {:?}, not under `{parent}` — the \
                     re-parent table put the phone's content somewhere else",
                    block.block.parent_id.as_str()
                );
            }
        }

        // (b) one live node per fixed id, the device-local layout excluded.
        let layout = layout_subtree(&owner_tree);
        let owner_counts = handle.live_node_counts(true).await;
        let receiver_counts = handle.live_node_counts(false).await;
        for (side, counts) in [("owner", &owner_counts), ("receiver", &receiver_counts)] {
            let dups: Vec<String> = duplicate_ids(counts, None)
                .into_iter()
                .filter(|line| {
                    let id = line.split(" ×").next().expect("an `id ×n` duplicate line");
                    !layout.contains(id)
                })
                .collect();
            assert!(
                dups.is_empty(),
                "{side}: {} non-layout block id(s) resolve to MORE than one live node after \
                 pairing a standalone-used receiver — both devices minted them and pairing merged \
                 both mintings instead of re-importing under the owner's node:\n  {}",
                dups.len(),
                dups.join("\n  ")
            );
            for id in ["block:journals", day.as_str()] {
                assert_eq!(
                    counts.get(id).copied().unwrap_or(0),
                    1,
                    "{side}: the fixed id `{id}` names {:?} live node(s), not exactly one",
                    counts.get(id).copied().unwrap_or(0)
                );
            }
        }

        // (c) the archive holds the pre-pair documents.
        let archive = handle.store_dir(false).join("archive");
        let archived: Vec<std::path::PathBuf> = std::fs::read_dir(&archive)
            .unwrap_or_else(|e| {
                panic!(
                    "the receiver kept no `{}` directory after pairing ({e}) — the ruling requires \
                     the pre-pair store to be moved aside, never deleted, so the step is \
                     reversible",
                    archive.display()
                )
            })
            .flat_map(|stamp| {
                std::fs::read_dir(stamp.expect("a readable archive entry").path())
                    .expect("a readable archive timestamp directory")
            })
            .map(|f| f.expect("a readable archived file").path())
            .filter(|p| p.extension().is_some_and(|e| e == "loro"))
            .collect();
        assert!(
            !archived.is_empty(),
            "`{}` holds no `*.loro` file — the receiver's pre-pair documents were not archived",
            archive.display()
        );

        // (d) no user block lost, none twinned.
        for (side, counts) in [("owner", &owner_counts), ("receiver", &receiver_counts)] {
            for (id, _, _) in solo {
                assert_eq!(
                    counts.get(id).copied().unwrap_or(0),
                    1,
                    "{side}: `{id}` names {:?} live node(s), not exactly one — pairing either \
                     dropped a block the phone wrote or left two copies of it",
                    counts.get(id).copied().unwrap_or(0)
                );
            }
        }
    });
}

/// Everything a pair that never completed must NOT have left behind on the
/// receiver: no archive, no in-progress marker, no pairing record.
fn assert_store_untouched(
    handle: &std::sync::Arc<
        holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle,
    >,
    after: &str,
) {
    let dir = handle.store_dir(false);
    for (name, path) in [
        ("archive", dir.join("archive")),
        (
            "in-progress marker",
            dir.join(holon_loro::pairing_swap::MARKER_NAME),
        ),
        (
            "pairing record",
            dir.join(holon_loro::pairing_swap::RECORD_NAME),
        ),
    ] {
        assert!(
            !path.exists(),
            "{after}: the receiver's {name} at {} exists, so a refused pair moved this device's \
             documents anyway",
            path.display()
        );
    }
}

/// Every block the receiver wrote before pairing is still live on it.
async fn assert_solo_content_live(
    handle: &std::sync::Arc<
        holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle,
    >,
    after: &str,
) {
    let tree = handle.loro_tree_state(false, &BTreeSet::new()).await;
    for id in [SOLO_NOTE, SOLO_CHILD, SOLO_GRANDCHILD] {
        assert!(
            tree.contains_key(id),
            "{after}: `{id}`, written on this device before pairing, is gone"
        );
    }
}

/// An invite whose container this device has no document for — a stale invite,
/// or one minted against another vault. It must be refused with the store still
/// intact, because a pair that has already archived cannot un-archive.
#[test]
fn an_invite_for_a_container_this_device_lacks_is_refused_before_anything_moves() {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    rt.block_on(async {
        let resolver = IdResolver::default();
        let (_caps, handle, _) = holon_integration_tests::pbt::composed::two_instance::boot_two_instances_with_an_empty_receiver_on(&resolver, &ref_state, TransportChoice::Relay).await;
        write_solo_content(&handle).await;

        let invite = mint_pairing_invite(&handle, "write")
            .await
            .expect("the offer mints");
        let mut foreign = holon_loro::device_pairing_op::PairingInvite::decode(&invite)
            .expect("the minted invite decodes");
        for ticket in &mut foreign.containers {
            ticket.shared_tree_id = holon_loro::shared_tree::SharedTreeId::try_from(format!(
                "{}-from-another-vault",
                ticket.shared_tree_id
            ))
            .expect("a suffixed valid id stays valid");
        }
        let foreign = foreign.encode().expect("the tampered invite encodes");

        let refusal = consume_pairing_invite(&handle, &foreign)
            .await
            .expect_err("an invite for a container this device lacks must be refused");
        assert!(
            refusal.contains("from-another-vault") && refusal.contains("no document for"),
            "the refusal must name the container it could not find, and must come from the \
             pre-dial check rather than from a dial that already put the invite on the wire; \
             got: {refusal}"
        );
        assert_solo_content_live(&handle, "after a foreign invite was refused").await;
        assert_store_untouched(&handle, "after a foreign invite was refused");
    });
}

/// An owner that cannot be reached destroys nothing: the dial happens into the
/// staging store, so a failure there leaves the live one as it was.
#[test]
fn an_owner_that_cannot_be_reached_leaves_this_devices_store_intact() {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    rt.block_on(async {
        let resolver = IdResolver::default();
        let (_caps, handle, _) = holon_integration_tests::pbt::composed::two_instance::boot_two_instances_with_an_empty_receiver_on(&resolver, &ref_state, TransportChoice::Relay).await;
        write_solo_content(&handle).await;

        let invite = mint_pairing_invite(&handle, "write")
            .await
            .expect("the offer mints");
        dispatch_pairing_op(
            handle.owner(),
            "owner",
            "pair_cancel",
            holon_api::StorageEntity::new(),
        )
        .await
        .expect("pair_cancel withdraws the live offer");

        consume_pairing_invite(&handle, &invite)
            .await
            .expect_err("a withdrawn offer cannot be dialed");
        assert_solo_content_live(&handle, "after the dial failed").await;
        assert_store_untouched(&handle, "after the dial failed");
    });
}

/// A device belongs to one owner. Pairing it again would capture the FIRST
/// owner's vault as "this device's own content" and re-import it into the
/// second owner's store, which replicates it there.
#[test]
fn pairing_a_device_that_is_already_paired_is_refused() {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    rt.block_on(async {
        let (_day, accepted, handle) = solo_then_pair(&ref_state).await;
        accepted.expect("the first pair succeeds");

        dispatch_pairing_op(
            handle.owner(),
            "owner",
            "pair_cancel",
            holon_api::StorageEntity::new(),
        )
        .await
        .expect("pair_cancel withdraws the first offer");
        let second = mint_pairing_invite(&handle, "write")
            .await
            .expect("a second offer mints on the owner");

        let refusal = consume_pairing_invite(&handle, &second)
            .await
            .expect_err("a device that is already paired must refuse a second pair");
        assert!(
            refusal.contains("already paired"),
            "the refusal must say the device is already paired; got: {refusal}"
        );
        assert_solo_content_live(&handle, "after a second pair was refused").await;
    });
}

/// The re-import is what the user SEES, so it must reach the block store the UI
/// reads, not only the Loro tree. Pinned separately because a re-import that
/// writes past the dispatcher would satisfy every tree oracle above and still
/// leave the phone's notes invisible.
#[test]
fn re_imported_content_reaches_the_receivers_block_store() {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    rt.block_on(async {
        let (_day, accepted, handle) = solo_then_pair(&ref_state).await;
        accepted.expect("pairing a standalone-used receiver succeeds");

        let lag = handle.sql_projection_lag(false, &BTreeSet::new()).await;
        assert!(
            lag.is_empty(),
            "{} block(s) are in the receiver's Loro tree but not (or not with the same parent) in \
             the block store the UI reads:\n  {}",
            lag.len(),
            lag.join("\n  ")
        );
    });
}

/// A page created under the layout root is the user's, and pairing must keep
/// it. It lives in the DEVICE-LOCAL layout document, which is outside the
/// replication set a pair adopts — so what this pins is the swap's scope: it
/// moves the global document and nothing else.
#[test]
fn pairing_keeps_a_page_created_under_the_device_local_layout_root() {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    rt.block_on(async {
        let resolver = IdResolver::default();
        let (caps, handle, _) = holon_integration_tests::pbt::composed::two_instance::boot_two_instances_with_an_empty_receiver_on(&resolver, &ref_state, TransportChoice::Relay).await;

        let layout_root = holon_api::EntityUri::parse(holon_api::ROOT_LAYOUT_BLOCK_ID)
            .expect("the layout root id is a URI");
        let page = holon_api::EntityUri::block("receiver-layout-page");
        handle
            .receiver_create_block(&layout_root, "my notes", &page)
            .await;

        let (handle, _, accepted) = run_production_pairing(caps, handle).await;
        accepted.expect("pairing a receiver that holds a page under the layout root succeeds");
        drive_to_sync_fixpoint(&two_of(&handle), &handle).await;

        let tree = handle.loro_tree_state(false, &BTreeSet::new()).await;
        let block = tree.get(page.as_str()).unwrap_or_else(|| {
            panic!("`{page}`, created under the layout root before pairing, did not survive it")
        });
        assert_eq!(
            block.block.parent_id.as_str(),
            layout_root.as_str(),
            "`{page}` was re-imported under {:?}, not under the layout root it was created in",
            block.block.parent_id.as_str()
        );
        assert_eq!(
            handle
                .live_node_counts(false)
                .await
                .get(page.as_str())
                .copied()
                .unwrap_or(0),
            1,
            "`{page}` names more than one live node after pairing"
        );
    });
}

// ─── The Overlay proposal, increment 1: page-share placement (D198.a) ──────

use holon_integration_tests::pbt::transitions::DeletePlacedRoot;
use holon_integration_tests::pbt::transitions::DeletePlacementParent;
use holon_integration_tests::pbt::transitions::DeletePlacementRecord;
use holon_integration_tests::pbt::transitions::JoinPlacedRoot;
use holon_integration_tests::pbt::transitions::MovePlacedRoot;
use holon_integration_tests::pbt::transitions::SharePage;
use holon_integration_tests::pbt::transitions::UnsharePage;
use holon_pbt_core::types::EditAtShareEnd;
use holon_pbt_core::types::FileAtShareEnd;

/// One invariant's verdict, demanded: absent or `Skipped` is a failure, because
/// the chain exists to put the store in exactly the state it judges.
fn assert_engaged_and_ok(report: &RunReport, id: &str) {
    let verdict = report
        .ran
        .iter()
        .find(|(ran, _)| ran.0 == id)
        .map(|(_, r)| r.clone())
        .unwrap_or_else(|| {
            panic!(
                "`{id}` did not run against a two-instance CapMap. Ran: {:?}, deselected: {:?}",
                report.ran_ids(),
                report.deselected
            )
        });
    match verdict {
        InvariantResult::Ok => {}
        other => panic!("`{id}` did not pass after the page-share chain: {other:?}"),
    }
}

/// **Page-share placement, asserted deterministically.** The owner shares a
/// page, the receiver accepts it, then moves it to its other page and back.
/// Driven through `StateMachineTest::apply`, so the harness's per-tick
/// owner-vs-oracle reconcile judges every step as the property does, and
/// finished with the WHOLE catalog.
///
/// The property draws `SharePage` only in the draws that do not open with a
/// `ShareContainer`, and `MovePlacedRoot` only after it, so a short random run
/// can miss both; this chain is what guarantees they engage in the gate.
/// One step of a deterministic page-share chain, judged by the harness's
/// per-tick reconcile exactly as a property draw is.
fn page_share_step(sut: Sut, ref_state: &mut ReferenceState, t: E2ETransition) -> Sut {
    assert!(
        Machine::preconditions(ref_state, &t),
        "page-share chain: {t:?} violates its precondition against the booted oracle"
    );
    *ref_state = Machine::apply(ref_state.clone(), &t);
    let sut = <Sut as StateMachineTest>::apply(sut, ref_state, t);
    sut.settle_projections();
    sut
}

#[test]
fn a_shared_page_keeps_its_identity_and_the_receiver_places_it_locally() {
    let mut ref_state = wide_e2e_ref();
    let mut sut = <Sut as StateMachineTest>::init_test(&ref_state);
    let step = page_share_step;

    let page = ref_state
        .shareable_pages()
        .into_iter()
        .next()
        .expect("the booted owner holds a user page to share");
    let [accepted_under, shelf] = ref_state
        .receiver_pages()
        .try_into()
        .expect("the model names exactly two receiver pages");

    sut = step(
        sut,
        &mut ref_state,
        E2ETransition::SharePage(SharePage { page: page.clone() }),
    );
    let report = sut.run_report_now(&ref_state);
    assert_engaged_and_ok(&report, "inv-share-mount-carries-page-identity");

    for new_parent in [shelf, accepted_under] {
        sut = step(
            sut,
            &mut ref_state,
            E2ETransition::MovePlacedRoot(MovePlacedRoot {
                page: page.clone(),
                new_parent,
            }),
        );
        let report = sut.run_report_now(&ref_state);
        assert_engaged_and_ok(&report, "inv-share-mount-carries-page-identity");
        assert_engaged_and_ok(&report, "inv-overlay-placement-local");
    }
    <Sut as StateMachineTest>::check_invariants(&sut, &ref_state);
}

/// **A recipient delete of a shared page leaves the share, and only there.**
/// The owner shares a page, the receiver accepts it and then deletes it. The
/// receiver must hold nothing of the page afterwards, and the owner's page
/// must be exactly where it was.
#[test]
fn a_recipient_delete_of_a_shared_page_leaves_the_share_and_keeps_the_owners_page() {
    for subtree in [false, true] {
        recipient_delete_chain(subtree);
    }
}

fn recipient_delete_chain(subtree: bool) {
    let mut ref_state = wide_e2e_ref();
    let mut sut = <Sut as StateMachineTest>::init_test(&ref_state);
    let page = ref_state
        .shareable_pages()
        .into_iter()
        .next()
        .expect("the booted owner holds a user page to share");

    sut = page_share_step(
        sut,
        &mut ref_state,
        E2ETransition::SharePage(SharePage { page: page.clone() }),
    );
    sut = page_share_step(
        sut,
        &mut ref_state,
        E2ETransition::DeletePlacedRoot(DeletePlacedRoot { page, subtree }),
    );
    let report = sut.run_report_now(&ref_state);
    assert_engaged_and_ok(&report, "inv-overlay-placement-local");
    <Sut as StateMachineTest>::check_invariants(&sut, &ref_state);
}

/// **The end of a share leaves the page with its owner and a copy with the
/// receiver.** One chain for each state of the page's file at the end. Tests of
/// their own, because each chain boots two sessions.
#[test]
fn an_ended_share_leaves_the_owner_its_page_and_the_receiver_its_copy() {
    share_end_chain(|_, _| FileAtShareEnd::InStep);
    share_end_chain(|line, _| edited(line, EditAtShareEnd::Seen));
    share_end_chain(|line, _| edited(line, EditAtShareEnd::Unseen));
}

#[test]
fn an_edit_in_a_file_that_holon_cannot_read_outlives_the_end_of_the_share() {
    share_end_chain(|line, _| edited(line, EditAtShareEnd::Unreadable));
}

#[test]
fn an_edit_during_the_end_of_a_share_stays_with_the_owner() {
    share_end_chain(|line, _| edited(line, EditAtShareEnd::DuringEnd));
}

#[test]
fn a_line_copied_into_a_page_before_the_end_of_its_share_is_there_once() {
    share_end_chain(|_, foreign| FileAtShareEnd::Pasted {
        foreign,
        cut: false,
    });
}

#[test]
fn a_line_cut_into_a_page_before_the_end_of_its_share_is_in_holon_once() {
    share_end_chain(|_, foreign| FileAtShareEnd::Pasted { foreign, cut: true });
}

fn edited(line: EntityUri, when: EditAtShareEnd) -> FileAtShareEnd {
    FileAtShareEnd::Edited {
        block: line,
        disk_text: "outside".to_string(),
        text: "outside edited".to_string(),
        when,
    }
}

const LATER: &str = "written after the end";

/// Share a page, add the line `outside` to it and to another page, end the
/// share with the file in the state `file` makes of the two lines. Then the
/// owner's page gets one more line, which must not reach the receiver.
fn share_end_chain(file: impl Fn(EntityUri, EntityUri) -> FileAtShareEnd) {
    let mut ref_state = wide_e2e_ref();
    let mut sut = <Sut as StateMachineTest>::init_test(&ref_state);
    let page = ref_state
        .shareable_pages()
        .into_iter()
        .next()
        .expect("the booted owner holds a user page to share");

    sut = page_share_step(
        sut,
        &mut ref_state,
        E2ETransition::SharePage(SharePage { page: page.clone() }),
    );
    let other = page_beside(&ref_state, &page);
    sut = page_share_step(sut, &mut ref_state, outside_line_added(&page));
    sut = page_share_step(sut, &mut ref_state, outside_line_added(&other));
    let file = file(
        outside_line(&ref_state, &page),
        outside_line(&ref_state, &other),
    );
    sut = page_share_step(
        sut,
        &mut ref_state,
        E2ETransition::UnsharePage(UnsharePage {
            page: page.clone(),
            file,
        }),
    );
    let later = holon_integration_tests::pbt::transitions::ExternalLineEdit {
        doc: page,
        edit: holon_pbt_core::types::ExternalFileEdit::AddIdlessHeadline {
            title: LATER.to_string(),
        },
    };
    sut = page_share_step(sut, &mut ref_state, E2ETransition::ExternalLineEdit(later));
    let receiver = sut.runtime().block_on(async {
        // Longer than a change of a shared page needs to cross.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        sut.handle().receiver_block_raw_snapshot().await
    });
    let crossed: Vec<_> = receiver.iter().filter(|b| b.content == LATER).collect();
    assert!(
        crossed.is_empty(),
        "a line written after the share ended reached the receiver: {crossed:?}"
    );
    let report = sut.run_report_now(&ref_state);
    assert_engaged_and_ok(&report, "inv-overlay-placement-local");
    assert_engaged_and_ok(&report, "inv-share-mount-carries-page-identity");
    <Sut as StateMachineTest>::check_invariants(&sut, &ref_state);
}

/// **Drawn: whatever both devices did before, the end of a share leaves the
/// owner its page.** The composed property seldom draws an end, so these start
/// with the share: a drawn page, drawn steps, the end with the file in the
/// named state, drawn steps. Two tests of one case for each state, because each
/// case boots two sessions.
#[test]
fn a_drawn_share_ends_with_its_file_in_step() {
    drawn_share_end(SHARE_END_STATES[0], 0);
}

#[test]
fn a_drawn_share_ends_with_its_file_in_step_part_2() {
    drawn_share_end(SHARE_END_STATES[0], 1);
}

#[test]
fn a_drawn_share_ends_with_an_edit_the_watcher_saw() {
    drawn_share_end(SHARE_END_STATES[1], 0);
}

#[test]
fn a_drawn_share_ends_with_an_edit_the_watcher_saw_part_2() {
    drawn_share_end(SHARE_END_STATES[1], 1);
}

#[test]
fn a_drawn_share_ends_with_an_edit_no_watcher_saw() {
    drawn_share_end(SHARE_END_STATES[2], 0);
}

#[test]
fn a_drawn_share_ends_with_an_edit_no_watcher_saw_part_2() {
    drawn_share_end(SHARE_END_STATES[2], 1);
}

#[test]
fn a_drawn_share_ends_with_a_file_that_holon_cannot_read() {
    drawn_share_end(SHARE_END_STATES[3], 0);
}

#[test]
fn a_drawn_share_ends_with_an_edit_during_the_end() {
    drawn_share_end(SHARE_END_STATES[4], 0);
}

#[test]
fn a_drawn_share_ends_with_a_pasted_line() {
    drawn_share_end(SHARE_END_STATES[5], 0);
}

/// Part `part` of the drawn ends with the file in `file_state`: with a fixed
/// seed too, each part draws cases of its own.
fn drawn_share_end(file_state: &'static str, part: u64) {
    let cases = holon_integration_tests::pbt::composed::case_budget::composed_cases(
        "drawn_share_end",
        "PROPTEST_CASES",
        1,
        1,
    );
    let defaults = ProptestConfig::default();
    let config = ProptestConfig {
        cases,
        max_shrink_iters: 20,
        failure_persistence: None,
        rng_seed: match defaults.rng_seed {
            RngSeed::Fixed(seed) => RngSeed::Fixed(seed.wrapping_add(part)),
            RngSeed::Random => RngSeed::Random,
        },
        ..defaults
    };
    let known_reds = KnownReds::load().expect("the known-reds registry compiles");
    let ends = std::cell::Cell::new(0);
    let steps = std::cell::RefCell::new(BTreeMap::<&'static str, usize>::new());
    let sample = draw_sample(
        config.clone(),
        &share_to_end(file_state),
        &known_reds,
        |(initial, transitions)| {
            let names: Vec<_> = transitions.iter().map(|t| t.variant_name()).collect();
            eprintln!("[draw] file {file_state}, part {part}: {names:?}");
            Sut::test_sequential(config.clone(), initial, transitions, None);
            ends.set(ends.get() + 1);
            for name in names {
                *steps.borrow_mut().entry(name).or_default() += 1;
            }
        },
    );
    eprintln!(
        "[reach] UnsharePage with its file {file_state}: {} completed end(s); steps of the \
         completed cases: {:?}",
        ends.get(),
        steps.borrow()
    );
    eprint!("{}", sample.tally.disclose(cases));
    if let Err(e) = sample.result {
        panic!("{} of {cases} ends completed: {e}", ends.get());
    }
    if let Err(breach) = sample.tally.check_floor(cases) {
        panic!("{breach}");
    }
    assert!(ends.get() > 0, "no drawn end of a share completed");
}

/// A share of a drawn page, an outside line in it (and in another page if the
/// file is to get that line pasted), up to three steps, the end of the share
/// with its file in `file_state`, up to three steps.
fn share_to_end(
    file_state: &'static str,
) -> impl Strategy<Value = (ReferenceState, Vec<E2ETransition>)> {
    let initial = wide_e2e_ref();
    let start = initial.clone();
    prop::sample::select(initial.shareable_pages())
        .prop_flat_map(move |page| {
            let mut first = vec![
                E2ETransition::SharePage(SharePage { page: page.clone() }),
                outside_line_added(&page),
            ];
            if file_state == SHARE_END_STATES[5] {
                first.push(outside_line_added(&page_beside(&start, &page)));
            }
            let state = first.iter().fold(start.clone(), Machine::apply);
            (0..4usize).prop_flat_map(move |n| drawn_steps(state.clone(), first.clone(), n))
        })
        .prop_flat_map(move |(state, steps)| {
            <UnsharePage as TransitionFactory<ReferenceState>>::weighted_generator(&state)
                .expect("the page is shared until the drawn end")
                .1
                .prop_filter("another state of the file", move |end| {
                    share_end_state(&end.file) == file_state
                })
                .prop_map(move |end| {
                    let end = E2ETransition::UnsharePage(end);
                    let mut steps = steps.clone();
                    let state = Machine::apply(state.clone(), &end);
                    steps.push(end);
                    (state, steps)
                })
        })
        .prop_flat_map(|(state, steps)| {
            (0..4usize).prop_flat_map(move |n| drawn_steps(state.clone(), steps.clone(), n))
        })
        .prop_map(move |(_, steps)| (initial.clone(), steps))
}

/// `n` more steps of the slice's own alphabet after `steps`, which led to
/// `state`; the end of a share is not one of them.
fn drawn_steps(
    state: ReferenceState,
    steps: Vec<E2ETransition>,
    n: usize,
) -> BoxedStrategy<(ReferenceState, Vec<E2ETransition>)> {
    if n == 0 {
        return Just((state, steps)).boxed();
    }
    let before = state.clone();
    Machine::transitions(&state)
        .prop_filter("a step the state permits, not an end", move |t| {
            !matches!(t, E2ETransition::UnsharePage(_)) && Machine::preconditions(&before, t)
        })
        .prop_flat_map(move |t| {
            let mut steps = steps.clone();
            let next = Machine::apply(state.clone(), &t);
            steps.push(t);
            drawn_steps(next, steps, n - 1)
        })
        .boxed()
}

/// **Deleting the block a received page hangs under leaves the page's share.**
/// The receiver files the page under a new page of its own and deletes that
/// page's subtree. The receiver must hold nothing of the shared page
/// afterwards, and the owner's page must be exactly where it was.
#[test]
fn deleting_the_block_a_received_page_hangs_under_leaves_its_share() {
    let mut ref_state = wide_e2e_ref();
    let mut sut = <Sut as StateMachineTest>::init_test(&ref_state);
    let page = ref_state
        .shareable_pages()
        .into_iter()
        .next()
        .expect("the booted owner holds a user page to share");

    sut = page_share_step(
        sut,
        &mut ref_state,
        E2ETransition::SharePage(SharePage { page: page.clone() }),
    );
    let receiver_parent = ref_state.page_shares()[&page].receiver_parent.clone();
    sut = page_share_step(
        sut,
        &mut ref_state,
        E2ETransition::DeletePlacementParent(DeletePlacementParent {
            page,
            receiver_parent,
        }),
    );
    let report = sut.run_report_now(&ref_state);
    assert_engaged_and_ok(&report, "inv-overlay-placement-local");
    <Sut as StateMachineTest>::check_invariants(&sut, &ref_state);
}

/// **Deleting a received page's placement record leaves the page's share.**
/// The receiver deletes the mount that places the page, by the mount's own
/// id. The receiver must hold nothing of the shared page afterwards, and the
/// owner's page must be exactly where it was.
#[test]
fn deleting_a_received_pages_placement_record_leaves_its_share() {
    let mut ref_state = wide_e2e_ref();
    let mut sut = <Sut as StateMachineTest>::init_test(&ref_state);
    let page = ref_state
        .shareable_pages()
        .into_iter()
        .next()
        .expect("the booted owner holds a user page to share");

    sut = page_share_step(
        sut,
        &mut ref_state,
        E2ETransition::SharePage(SharePage { page: page.clone() }),
    );
    sut = page_share_step(
        sut,
        &mut ref_state,
        E2ETransition::DeletePlacementRecord(DeletePlacementRecord { page }),
    );
    let report = sut.run_report_now(&ref_state);
    assert_engaged_and_ok(&report, "inv-overlay-placement-local");
    <Sut as StateMachineTest>::check_invariants(&sut, &ref_state);
}

/// **Only a delete takes a received page off the receiver.** The receiver
/// presses Backspace at the start of a placed page that has a block above it,
/// then undoes. The join would remove the page without leaving its share and
/// its undo would bring it back as a local block carrying the owner's id, so
/// the join is refused and the receiver keeps the page exactly where it was.
/// Only the refusal message pins `join_block`'s own refusal: without it the
/// authority's `delete_block` still refuses the page, so it stays placed.
#[test]
fn joining_a_received_page_away_is_refused_and_leaves_it_placed() {
    let mut ref_state = wide_e2e_ref();
    let mut sut = <Sut as StateMachineTest>::init_test(&ref_state);
    // A fresh, childless page: a page with children would be refused anyway,
    // by the cross-boundary move of its first child.
    let before = ref_state.shareable_pages();
    let file_name = format!(
        "doc_{}.org",
        holon_pbt_core::capabilities::RefLifecycle::next_doc_id(&ref_state)
    );
    sut = page_share_step(
        sut,
        &mut ref_state,
        E2ETransition::CreateDocument(holon_integration_tests::pbt::transitions::CreateDocument {
            file_name,
        }),
    );
    let page = ref_state
        .shareable_pages()
        .into_iter()
        .find(|p| !before.contains(p))
        .expect("the new document is a shareable page");
    assert_eq!(
        ref_state.page_share_subtree(&page).len(),
        1,
        "the new document is childless"
    );

    sut = page_share_step(
        sut,
        &mut ref_state,
        E2ETransition::SharePage(SharePage { page: page.clone() }),
    );
    sut = page_share_step(
        sut,
        &mut ref_state,
        E2ETransition::JoinPlacedRoot(JoinPlacedRoot { page }),
    );
    let report = sut.run_report_now(&ref_state);
    assert_engaged_and_ok(&report, "inv-share-mount-carries-page-identity");
    assert_engaged_and_ok(&report, "inv-overlay-placement-local");
    <Sut as StateMachineTest>::check_invariants(&sut, &ref_state);
}

// ─── A receiver whose Loro store was rebuilt from its org files ─────────────

/// One owner vault file, as a device that lost its Loro store finds it in its
/// own vault: absent, as the owner has it, or edited while the device was
/// alone.
#[derive(Debug, Clone, Copy)]
enum RebuiltFile {
    Absent,
    Same,
    Edited,
}

/// A device that rebuilt its Loro store from its org files. `kept_record` is a
/// store whose snapshot was undecodable: only the snapshot and its log were
/// replaced, so the pairing record beside them survived. `drawer_ids`: before
/// the pair, a sync write puts each edited headline's drawer, its org id
/// included, into the `org_properties` carrier as well. `lost_bases`: the
/// merge bases of the vault files are gone at the start that joins.
#[derive(Debug, Clone)]
struct RebuiltReceiver {
    files: Vec<RebuiltFile>,
    kept_record: bool,
    drawer_ids: bool,
    lost_bases: bool,
}

fn rebuilt_receiver() -> impl Strategy<Value = RebuiltReceiver> {
    (
        proptest::collection::vec(
            prop_oneof![
                Just(RebuiltFile::Absent),
                Just(RebuiltFile::Same),
                Just(RebuiltFile::Edited)
            ],
            8,
        ),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(files, kept_record, drawer_ids, lost_bases)| RebuiltReceiver {
                files,
                kept_record,
                drawer_ids,
                lost_bases,
            },
        )
}

/// Takes the merge bases of the receiver's vault away.
fn lose_merge_bases(
    handle: &holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle,
) {
    use holon_filesystem::FileSystem;
    let frontend = handle
        .receiver()
        .frontend()
        .expect("the receiver's session");
    let bases = frontend.org_root().join(".holon").join("bases");
    let fs = frontend.org_fs();
    let mut there = fs.write_targets();
    there.retain(|path| path.parent() == Some(&bases) && fs.exists(path));
    there.sort();
    there.dedup();
    assert!(!there.is_empty(), "the receiver's vault has no merge base");
    for base in there {
        fs.remove_file(&base).expect("removing a merge base");
    }
}

/// `body` with its first headline's text changed: a block the owner holds under
/// the same id with other text. A file without a headline (a recipe, a journal
/// index) comes back unchanged: its text lines are page metadata, and the
/// re-import diverges every format through the same per-id compare.
fn edited_org(body: &str) -> String {
    match body.find("\n* ") {
        Some(i) => format!("{}rebuilt alone {}", &body[..i + 3], &body[i + 3..]),
        None => body.to_string(),
    }
}

/// The `:PROPERTIES:` drawer of `body`'s first headline, if it has one.
fn first_headline_drawer(body: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    let rest = &body[body.find("\n* ")? + 1..];
    let mut lines = rest.lines().skip(1);
    if lines.next()? != ":PROPERTIES:" {
        return None;
    }
    Some(
        lines
            .take_while(|l| *l != ":END:")
            .map(|l| {
                let (key, value) = l[1..]
                    .split_once(": ")
                    .unwrap_or_else(|| panic!("a drawer line is `:key: value`: {l:?}"));
                (
                    key.to_string(),
                    serde_json::Value::String(value.to_string()),
                )
            })
            .collect(),
    )
}

/// Writes `drawer` into the `org_properties` carrier of the receiver's block it
/// names, as a write that arrives by sync.
async fn name_org_id_in_drawer(
    handle: &holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle,
    drawer: serde_json::Map<String, serde_json::Value>,
) {
    let org_id = drawer["ID"]
        .as_str()
        .expect("the drawer names an ID")
        .to_string();
    let mut params = holon_api::StorageEntity::new();
    params.insert(
        "id".into(),
        holon_api::Value::String(holon_api::EntityUri::block(&org_id).to_string()),
    );
    params.insert(
        "field".into(),
        holon_api::Value::String("org_properties".into()),
    );
    params.insert(
        "value".into(),
        holon_api::Value::String(serde_json::Value::Object(drawer).to_string()),
    );
    handle
        .receiver()
        .engine()
        .expect("the receiver instance has a backend engine")
        .get_dispatcher()
        .execute_operation_with_provenance(
            &"block".to_string().into(),
            "set_field",
            params,
            holon::api::operation_dispatcher::AuthoredInput::Verbatim,
            holon_api::OpOrigin::Sync,
        )
        .await
        .unwrap_or_else(|e| panic!("the receiver refused the drawer carrier of {org_id}: {e:#}"));
}

/// Every id that names more than one live Loro node on one side.
async fn duplicated_nodes(
    handle: &holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle,
    owner: bool,
) -> Vec<String> {
    duplicate_ids(&handle.live_node_counts(owner).await, None)
}

async fn check_rebuilt_receiver(
    ref_state: &holon_integration_tests::pbt::reference_state::ReferenceState,
    case: &RebuiltReceiver,
) {
    let owner_files = holon_integration_tests::pbt::composed::wide_e2e::wide_seed_files(
        ref_state,
        holon_integration_tests::pbt::composed::wide_e2e::JournalsSeed::File,
    );
    assert!(
        owner_files.len() <= case.files.len(),
        "the generator draws {} files, the owner vault has {}",
        case.files.len(),
        owner_files.len()
    );
    let seed: Vec<(&str, String)> = owner_files
        .iter()
        .zip(&case.files)
        .filter_map(|(&(name, body), file)| match file {
            RebuiltFile::Absent => None,
            RebuiltFile::Same => Some((name, body.to_string())),
            RebuiltFile::Edited => Some((name, edited_org(body))),
        })
        .collect();
    let seed: Vec<(&str, &str)> = seed.iter().map(|(n, b)| (*n, b.as_str())).collect();

    let resolver = IdResolver::default();
    let (owner_caps, _, mut handle, _) =
        holon_integration_tests::pbt::composed::two_instance::boot_two_instances_seeded_on(
            &resolver,
            ref_state,
            TransportChoice::Relay,
            &seed,
        )
        .await;
    if case.drawer_ids {
        for (&(_, body), file) in owner_files.iter().zip(&case.files) {
            if let (RebuiltFile::Edited, Some(drawer)) = (file, first_headline_drawer(body)) {
                name_org_id_in_drawer(&handle, drawer).await;
            }
        }
    }
    let owner_before = handle.loro_tree_state(true, &BTreeSet::new()).await;
    if case.kept_record {
        holon_loro::pairing_swap::write_record(
            &handle.store_dir(false),
            &holon_loro::pairing_swap::PairingRecord {
                owner: "the owner this device paired with before its snapshot broke".into(),
                paired_at: "20261101T000000.000Z".into(),
                containers: vec![holon_loro::loro_document_store::GLOBAL_DOC_ID.into()],
                archive: handle.store_dir(false).join("archive"),
            },
        )
        .expect("writing the surviving pairing record");
    }

    let invite = mint_pairing_invite(&handle, "write")
        .await
        .expect("a write pair offer must be mintable");
    let accepted = consume_pairing_invite(&handle, &invite).await;
    if !case.kept_record {
        accepted
            .clone()
            .unwrap_or_else(|e| panic!("the pair of a rebuilt receiver must be accepted: {e}"));
        if case.lost_bases {
            lose_merge_bases(&handle);
        }
        handle = handle.restart_receiver(owner_caps).await;
        drive_to_sync_fixpoint(&two_of(&handle), &handle).await;
    }

    for owner in [true, false] {
        let dups = duplicated_nodes(&handle, owner).await;
        assert!(
            dups.is_empty(),
            "{}: after a pair with a rebuilt receiver ({case:?}, accept: {accepted:?}), {} id(s) \
             name more than one live Loro node:\n  {}",
            if owner { "owner" } else { "receiver" },
            dups.len(),
            dups.join("\n  ")
        );
    }

    if case.kept_record {
        let refusal =
            accepted.expect_err("a device that is already paired must refuse a second pair");
        assert!(
            refusal.contains("already paired"),
            "the refusal must say the device is already paired; got {refusal}"
        );
        assert_eq!(
            handle.loro_tree_state(true, &BTreeSet::new()).await,
            owner_before,
            "a refused pair must leave the owner's tree as it was"
        );
        return;
    }
    let device_local: BTreeSet<holon_api::EntityUri> = layout_subtree(&owner_before)
        .iter()
        .map(|id| holon_api::EntityUri::parse(id).expect("a layout id is a URI"))
        .collect();
    let owner = handle.loro_tree_state(true, &device_local).await;
    let receiver = handle.loro_tree_state(false, &device_local).await;
    let text_of = |tree: &TreeState, id: &str| tree.get(id).map(|b| b.block.content.clone());
    let changed: Vec<String> = owner_before
        .keys()
        .filter(|id| {
            !device_local
                .iter()
                .any(|local| local.as_str() == id.as_str())
        })
        .map(|id| (id, text_of(&owner_before, id), text_of(&owner, id)))
        .filter(|(_, before, now)| before != now)
        .map(|(id, before, now)| format!("{id}: {before:?} -> {now:?}"))
        .collect();
    assert!(
        changed.is_empty(),
        "the join changed the owner's own text ({case:?}):\n  {}",
        changed.join("\n  ")
    );
    let differ = blocks_that_differ(&owner, &receiver);
    assert!(
        differ.is_empty(),
        "{} of {} owner block(s) differ on the rebuilt receiver after the pair ({case:?}): \
         {differ:?}",
        differ.len(),
        owner.len()
    );
    assert_receiver_writes_back(&handle, case).await;
}

/// Every block the receiver's store holds reaches its org files, except the
/// blocks the owner itself keeps off disk. A refused write-back leaves the
/// file's pre-pair text on disk, so the blocks the pair added are missing
/// there.
async fn assert_receiver_writes_back(
    recv: &holon_integration_tests::pbt::composed::two_instance::TwoInstanceHandle,
    case: &RebuiltReceiver,
) {
    holon_integration_tests::pbt::composed::wide_e2e::converge_handle(
        recv.receiver(),
        std::time::Duration::from_secs(10),
    )
    .await;
    let owner_org = recv.owner_org_block_ids().await;
    let off_disk: BTreeSet<_> = recv
        .owner_block_ids()
        .await
        .difference(&owner_org)
        .cloned()
        .collect();
    let receiver_org = recv.receiver_org_block_ids().await;
    let missing: Vec<String> = recv
        .receiver_block_ids()
        .await
        .into_iter()
        .filter(|id| !off_disk.contains(id) && !receiver_org.contains(id))
        .map(|id| id.to_string())
        .collect();
    assert!(
        missing.is_empty(),
        "after a pair with a rebuilt receiver ({case:?}), {} block(s) of the receiver's store \
         never reach its org files, so a write-back was refused:\n  {}",
        missing.len(),
        missing.join("\n  ")
    );
}

/// The fixed cases run first: the whole vault rebuilt after the snapshot broke
/// (the pairing record survived), after the whole store was deleted, and with
/// every file edited while the device was alone, so each first headline is
/// kept as a conflict copy, once with its org id also in the drawer carrier and
/// once with no merge base left.
#[test]
fn a_rebuilt_receiver_pairs_without_a_second_node_per_id_fixed_cases() {
    let rt = rt();
    let ref_state = wide_e2e_ref();
    for (file, kept_record, drawer_ids, lost_bases) in [
        (RebuiltFile::Same, true, false, false),
        (RebuiltFile::Same, false, false, false),
        (RebuiltFile::Edited, false, false, false),
        (RebuiltFile::Edited, false, true, false),
        (RebuiltFile::Edited, false, false, true),
    ] {
        let case = RebuiltReceiver {
            files: vec![file; 8],
            kept_record,
            drawer_ids,
            lost_bases,
        };
        rt.block_on(check_rebuilt_receiver(&ref_state, &case));
    }
}

proptest! {
    #![proptest_config(proptest::test_runner::Config {
        cases: holon_integration_tests::pbt::composed::case_budget::composed_cases("a_rebuilt_receiver_pairs_without_a_second_node_per_id", "REBUILT_CASES", 6, 6),
        max_shrink_iters: 20,
        failure_persistence: None,
        .. proptest::test_runner::Config::default()
    })]

    /// A device whose Loro store was rebuilt from its org files pairs with the
    /// owner, and no id names two live nodes on either side.
    #[test]
    fn a_rebuilt_receiver_pairs_without_a_second_node_per_id(case in rebuilt_receiver()) {
        let rt = rt();
        let ref_state = wide_e2e_ref();
        rt.block_on(check_rebuilt_receiver(&ref_state, &case));
    }
}

/// The property's own steps and checks over the explicit case it shrank to: a
/// page share, then a create under focus, from the booted oracle.
#[test]
fn a_share_then_a_create_settles_without_a_write() {
    use holon_integration_tests::pbt::transitions::CreateBlockUnderFocus;
    use holon_integration_tests::pbt::transitions::SharePage;

    let mut ref_state = wide_e2e_ref();
    let mut sut = <Sut as StateMachineTest>::init_test(&ref_state);
    for t in [
        E2ETransition::SharePage(SharePage {
            page: holon_api::EntityUri::block("decision-page"),
        }),
        E2ETransition::CreateBlockUnderFocus(CreateBlockUnderFocus {
            content: "hkewh".to_string(),
            id: Some(holon_api::EntityUri::block("gen-0")),
        }),
    ] {
        assert!(
            Machine::preconditions(&ref_state, &t),
            "{t:?} violates its precondition against the booted oracle"
        );
        ref_state = Machine::apply(ref_state, &t);
        sut = <Sut as StateMachineTest>::apply(sut, &ref_state, t);
        <Sut as StateMachineTest>::check_invariants(&sut, &ref_state);
    }
}

/// One write of a drawn settle: what it is meant to be, keyed by its own org
/// file.
#[derive(Debug, Clone, Copy)]
enum SettleWrite {
    Org,
    RightBase,
    WrongBytes,
    UnknownBase,
    RepeatedBase,
    LoneFolder,
}

fn settle_write() -> impl Strategy<Value = SettleWrite> {
    prop_oneof![
        Just(SettleWrite::Org),
        Just(SettleWrite::RightBase),
        Just(SettleWrite::WrongBytes),
        Just(SettleWrite::UnknownBase),
        Just(SettleWrite::RepeatedBase),
        Just(SettleWrite::LoneFolder),
    ]
}

/// The settle's write targets and the disk after it, built the way the base
/// sidecar names and fills a base (folder write, then base write).
fn settle_vault(
    writes: &[(SettleWrite, String)],
) -> (
    Vec<std::path::PathBuf>,
    std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>,
) {
    use holon_filesystem::base_sidecar::BaseSidecars;
    let root = std::path::PathBuf::from("/vault");
    let folder = root.join(".holon").join("bases");
    let base_of = |rel: &str| {
        folder.join(BaseSidecars::hash(
            &holon_api::EntityUri::file(rel).to_string(),
        ))
    };
    let mut targets = Vec::new();
    let mut disk = std::collections::BTreeMap::new();
    for (j, (kind, text)) in writes.iter().enumerate() {
        let rel = format!("f{j}.org");
        disk.insert(root.join(&rel), text.clone().into_bytes());
        match kind {
            SettleWrite::Org => targets.push(root.join(&rel)),
            SettleWrite::RightBase | SettleWrite::WrongBytes | SettleWrite::RepeatedBase => {
                let base = base_of(&rel);
                let bytes = match kind {
                    SettleWrite::WrongBytes => format!("{text}x"),
                    _ => text.clone(),
                };
                disk.insert(base.clone(), bytes.into_bytes());
                let times = if matches!(kind, SettleWrite::RepeatedBase) {
                    2
                } else {
                    1
                };
                for _ in 0..times {
                    targets.push(folder.clone());
                    targets.push(base.clone());
                }
            }
            SettleWrite::UnknownBase => {
                let base = base_of(&format!("gone-{j}.org"));
                disk.insert(base.clone(), text.clone().into_bytes());
                targets.push(folder.clone());
                targets.push(base);
            }
            SettleWrite::LoneFolder => targets.push(folder.clone()),
        }
    }
    (targets, disk)
}

fn assert_settle_writes_judged(writes: &[(SettleWrite, String)]) {
    use holon_integration_tests::pbt::invariants::bodies::pair_settle_writes_nothing::BYTES_DIFFER;
    use holon_integration_tests::pbt::invariants::bodies::pair_settle_writes_nothing::NOT_THE_BASE_OF_AN_ORG_FILE;
    use holon_integration_tests::pbt::invariants::bodies::pair_settle_writes_nothing::VaultWrite;
    use holon_integration_tests::pbt::invariants::bodies::pair_settle_writes_nothing::WRITTEN_MORE_THAN_ONCE;
    use holon_integration_tests::pbt::invariants::bodies::pair_settle_writes_nothing::judge_settle_writes;

    let (targets, disk) = settle_vault(writes);
    let judged = judge_settle_writes(&targets, &disk);
    let count = |k: SettleWrite| {
        writes
            .iter()
            .filter(|(w, _)| std::mem::discriminant(w) == std::mem::discriminant(&k))
            .count()
    };
    let judged_as = |v: &VaultWrite| judged.iter().filter(|(_, k)| k == v).count();
    let right = count(SettleWrite::RightBase);
    let folders = targets
        .iter()
        .filter(|t| t.ends_with(".holon/bases"))
        .count();
    let expected = [
        (VaultWrite::OrgFile, count(SettleWrite::Org)),
        (VaultWrite::BaseStamp, right),
        (VaultWrite::BaseFolder, right),
        (VaultWrite::BaseFolderRefused, folders - right),
        (
            VaultWrite::BaseStampRefused(NOT_THE_BASE_OF_AN_ORG_FILE),
            count(SettleWrite::UnknownBase),
        ),
        (
            VaultWrite::BaseStampRefused(BYTES_DIFFER),
            count(SettleWrite::WrongBytes),
        ),
        (
            VaultWrite::BaseStampRefused(WRITTEN_MORE_THAN_ONCE),
            2 * count(SettleWrite::RepeatedBase),
        ),
    ];
    for (kind, n) in expected {
        assert_eq!(judged_as(&kind), n, "{kind:?} in {judged:?} for {writes:?}");
    }
    assert_eq!(
        judged.iter().all(|(_, k)| k.accepted()),
        writes
            .iter()
            .all(|(w, _)| matches!(w, SettleWrite::RightBase)),
        "accept-all verdict for {writes:?}: {judged:?}"
    );
}

proptest! {
    #![proptest_config(proptest::test_runner::Config {
        failure_persistence: None,
        .. proptest::test_runner::Config::default()
    })]

    /// The idle base stamp the settle oracle accepts: exactly the base of an
    /// org file on disk, with that file's bytes, written once, with its folder.
    #[test]
    fn the_settle_oracle_accepts_only_a_matching_base_stamp(
        writes in proptest::collection::vec((settle_write(), "[a-z* \\n]{0,12}"), 0..6)
    ) {
        for fixed in [
            vec![(SettleWrite::RightBase, "* a\n".to_string()), (SettleWrite::RightBase, "* b\n".to_string())],
            vec![(SettleWrite::RightBase, String::new())],
            vec![(SettleWrite::UnknownBase, String::new())],
        ] {
            assert_settle_writes_judged(&fixed);
        }
        assert_settle_writes_judged(&writes);
    }
}

/// What follows a base folder write that the oracle's first read cut off.
#[derive(Debug, Clone, Copy)]
enum AfterCut {
    MatchingBase,
    OtherBytes,
    Intent,
    Nothing,
}

/// Runs the oracle's list reads on a settle whose first read ends on a base
/// folder (`reads_before` more reads before the rest is called) and judges it.
fn assert_cut_settle_judged(
    writes: &[(SettleWrite, String)],
    after: AfterCut,
    reads_before: usize,
) {
    use holon_filesystem::base_sidecar::BaseSidecars;
    use holon_integration_tests::pbt::invariants::bodies::pair_settle_writes_nothing::WRITE_NOT_FINISHED;
    use holon_integration_tests::pbt::invariants::bodies::pair_settle_writes_nothing::finished_writes;
    use holon_integration_tests::pbt::invariants::bodies::pair_settle_writes_nothing::judge_settle_writes;

    let (mut cut, mut disk) = settle_vault(writes);
    let root = std::path::PathBuf::from("/vault");
    let folder = root.join(".holon").join("bases");
    let rel = "cut.org";
    let text = b"* cut\n".to_vec();
    disk.insert(root.join(rel), text.clone());
    let hash = BaseSidecars::hash(&holon_api::EntityUri::file(rel).to_string());
    cut.push(folder.clone());
    let mut full = cut.clone();
    match after {
        AfterCut::MatchingBase | AfterCut::OtherBytes => {
            let base = folder.join(&hash);
            let bytes = match after {
                AfterCut::OtherBytes => b"* other\n".to_vec(),
                _ => text,
            };
            disk.insert(base.clone(), bytes);
            full.push(base);
        }
        AfterCut::Intent => {
            let intent = folder.join(format!("{hash}.intent"));
            disk.insert(intent.clone(), text);
            full.push(intent);
        }
        AfterCut::Nothing => {}
    }
    let mut reads = 0;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("a current-thread runtime builds");
    let finished = runtime.block_on(finished_writes(
        std::time::Duration::from_millis(50),
        || {
            reads += 1;
            let list = if reads > reads_before {
                full.clone()
            } else {
                cut.clone()
            };
            async move { list }
        },
    ));
    let accepted = match finished {
        Ok(targets) => judge_settle_writes(&targets, &disk)
            .iter()
            .all(|(_, kind)| kind.accepted()),
        Err(unfinished) => {
            assert!(
                matches!(after, AfterCut::Nothing) && unfinished.starts_with(WRITE_NOT_FINISHED),
                "{after:?} after {reads_before} read(s): {unfinished}"
            );
            false
        }
    };
    assert_eq!(
        accepted,
        matches!(after, AfterCut::MatchingBase)
            && writes
                .iter()
                .all(|(w, _)| matches!(w, SettleWrite::RightBase)),
        "accept verdict for {writes:?} cut before {after:?} after {reads_before} read(s)"
    );
}

proptest! {
    #![proptest_config(proptest::test_runner::Config {
        failure_persistence: None,
        .. proptest::test_runner::Config::default()
    })]

    /// A base write the oracle's first read cuts after its folder is read to
    /// its end: only a matching base passes, and a write that never ends fails
    /// as unfinished.
    #[test]
    fn the_settle_oracle_reads_a_cut_base_write_to_its_end(
        writes in proptest::collection::vec((settle_write(), "[a-z* \\n]{0,12}"), 0..4),
        after in prop_oneof![
            Just(AfterCut::MatchingBase),
            Just(AfterCut::OtherBytes),
            Just(AfterCut::Intent),
            Just(AfterCut::Nothing),
        ],
        reads_before in 1..4usize,
    ) {
        for (after, reads_before) in [(AfterCut::MatchingBase, 1), (AfterCut::Nothing, 1)] {
            assert_cut_settle_judged(&[], after, reads_before);
        }
        assert_cut_settle_judged(&writes, after, reads_before);
    }
}

mod vault_replication;

fn v_title(text: &str) {
    let script = [PairStep::Write {
        on_owner: true,
        pick: 3,
        op: PairOp::Type(text.to_string()),
    }];
    let rt = rt();
    let ref_state = wide_e2e_ref();
    let (owner, receiver, writes, lag, vvs) = rt.block_on(run_pair_script(&ref_state, &script));
    eprintln!("V TITLE {:?}", receiver["block:archive"].block.title());
    assert_converged(&owner, &receiver, writes, &lag, &vvs, "v title");
}
#[test]
#[ignore = "known red: Write a page whose title has a slash into the folder of its title"]
fn v_title_slash() {
    v_title("/b");
}
#[test]
fn v_title_plain() {
    v_title("b");
}
