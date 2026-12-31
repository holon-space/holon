#![cfg(feature = "pbt")]
//! **Hand-authored keystone regressions — inject a known repro without waiting
//! for the random generator to find it.**
//!
//! The standard proptest regression file
//! (`general_e2e_composed_pbt.proptest-regressions`) persists an RNG **seed**
//! (`cc <hex>`), not the concrete case: on replay proptest reseeds its RNG and
//! re-runs the WHOLE strategy generation. The human-readable `# shrinks to …`
//! comment is informational — it is NOT parsed. So a seed regression is NOT
//! hand-authorable: you would need the inverse of the generator to find a seed
//! that produces the sequence you want.
//!
//! This test provides the missing injection path. It reads a sidecar of
//! hand-authored cases — [`DEFAULT_SIDECAR`], one JSON object per line — where
//! each case is a **serialized `Vec<E2ETransition>`** (the production
//! transition enum derives `serde`) plus an optional
//! [`CapturedInitialState`]. It then drives each case through the EXACT
//! keystone harness (`ComposedSut::<WideE2E>`): the same SUT boot, the same
//! production transition `apply`, and the same composed invariant catalog the
//! random keystone runs. Three things differ from the random keystone: the
//! `(initial_state, transitions)` pair comes from the JSONL instead of a
//! `proptest` draw, only the invariants the case names in `locks` plus
//! `hand_authored::LOCK_FLOOR` run, and they run only just before and after the
//! case's last transition and any it names in `also_check_after`
//! (`hand_authored::replay`). The selection floor, the engagement ledger and
//! the shape reach floor are the random keystone's; the replay only prints the
//! shape reach, which `just keystone-smoke` asserts for its shape case.
//!
//! ## `initial_state` is the drawn wiring; `environment` is the rest
//!
//! `WideE2EMachine::init_state` draws exactly ONE value, a
//! `holon_pbt_core::wiring::Wiring` manifest, and maps it through
//! `wide_e2e_ref_for`. So capturing the manifest captures the whole
//! *generated* half of the starting state — no partial `ReferenceState`
//! serialization (with its `Arc<ShadowInterpreter>`, live Loro peers and
//! runtime handles) is needed or possible.
//!
//! `wide_e2e_ref_for` is NOT a pure function of that manifest, though. It also
//! reads process env: `HOLON_FOLDER_COMPANION_SEED` (via
//! `wide_e2e::folder_companion_enabled`) makes it seed extra blocks. It is in
//! `holon_pbt_core::fixture::CAPTURE_ENV_FLAGS`, and the `Fixture::environment`
//! field records them; the driver compares the recording against the live env
//! and panics on any difference, so a case captured under one flag set can
//! never silently replay as something else.
//!
//! A case that omits `initial_state` replays over [`wide_e2e_ref`] (the
//! `full_headless` wiring, identical to `HOLON_PBT_FORCE_FULL=1`) exactly as
//! before.
//!
//! ## Env seams
//!
//! * `HOLON_HAND_AUTHORED_SIDECAR` — replace the sidecar path (absolute, or
//!   relative to the crate root). Lets a cross-revision A/B probe point two
//!   trees at ONE out-of-tree case file instead of editing each tree's
//!   committed JSONL.
//! * `HOLON_HAND_AUTHORED_CASE` — comma-separated list of case `name`s to run.
//! * `HOLON_HAND_AUTHORED_SKIP` — comma-separated list of case `name`s to
//!   QUARANTINE (skip a known-bad case without editing the committed sidecar,
//!   so un-quarantining can never be forgotten in a code edit). Each skip is
//!   disclosed LOUD on stderr plus a summary count, so a green can never read
//!   as full coverage. An unknown name is a hard error, never a silent no-op.
//!
//! Fail LOUD (parse-don't-validate): an unreadable sidecar, a malformed line,
//! an unknown transition variant, a non-round-tripping `initial_state`, an
//! invalid wiring manifest, or a name filter that matches nothing panics with
//! the offending file:line — never a silent skip. A case that trips a
//! production defect or an invariant fails the test exactly as it would in the
//! random keystone.
//!
//! See `docs/Testing/HandAuthoredRegressions.md` for the authoring procedure
//! and the limits of what a hand-authored regression can express.

use std::collections::BTreeSet;
use std::panic::AssertUnwindSafe;

use holon_integration_tests::pbt::composed::harness::ComposedSut;
use holon_integration_tests::pbt::composed::snapshot_boot;
use holon_integration_tests::pbt::composed::span_metrics::ComposedBudget;
use holon_integration_tests::pbt::composed::span_metrics::ComposedSpanMetrics;
use holon_integration_tests::pbt::composed::span_metrics::SutMetricsLifecycle;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2E;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2EMachine;
use holon_integration_tests::pbt::composed::wide_e2e::wide_e2e_ref;
use holon_integration_tests::pbt::hand_authored::Boot;
use holon_integration_tests::pbt::hand_authored::CheckScope;
use holon_integration_tests::pbt::hand_authored::Checkpoints;
use holon_integration_tests::pbt::hand_authored::HandAuthoredCase;
use holon_integration_tests::pbt::hand_authored::LockedReplay;
use holon_integration_tests::pbt::hand_authored::Locks;
use holon_integration_tests::pbt::hand_authored::ReplayCase;
use holon_integration_tests::pbt::hand_authored::case_reference_state;
use holon_integration_tests::pbt::hand_authored::case_timings;
use holon_integration_tests::pbt::hand_authored::load_replay_cases;
use holon_integration_tests::pbt::hand_authored::parse_case;
use holon_integration_tests::pbt::hand_authored::parse_replay_case;
use holon_integration_tests::pbt::hand_authored::replay;
use holon_integration_tests::pbt::hand_authored::sidecar_path;
use holon_integration_tests::pbt::hand_authored::timing_report;
use holon_integration_tests::pbt::invariants::bodies::shape_sim_matches_authority;
use holon_integration_tests::pbt::reference_state::ReferenceState;
use holon_integration_tests::pbt::transitions::E2ETransition;
use holon_integration_tests::pbt::transitions::UndoLastMutation;
use proptest::test_runner::Config;
use proptest_state_machine::ReferenceStateMachine;
use proptest_state_machine::StateMachineTest;

use crate::hand_authored_fakes::CountingRef;
use crate::hand_authored_fakes::four_transition_case;

/// Replay every hand-authored keystone regression through the production
/// harness. A case that reproduces a live defect (or breaks an invariant) fails
/// here exactly as the random keystone would — and becomes a permanent lock:
/// green once the defect is fixed. A red case does not stop the replay: the
/// test fails after the last case and names every red one.
#[test]
fn hand_authored_keystone_regressions() {
    let cases = load_replay_cases();
    assert!(
        !cases.is_empty(),
        "no hand-authored regression cases found in {:?} — the sidecar must not be empty",
        sidecar_path()
    );

    let mut red = Vec::new();
    for ReplayCase {
        case,
        checkpoints,
        locks,
        known_red,
        boot,
    } in cases
    {
        let name = case.name.clone();
        let known_red = known_red.map_or(String::new(), |row| format!("known red: {row}, "));
        eprintln!(
            "[hand-authored regression] running case {name:?} ({known_red}{} transitions, \
             {checkpoints:?}, {locks:?})",
            case.transitions.len()
        );
        // The panic hook has already printed this case's panic block; catching
        // it lets every later case be judged too.
        match std::panic::catch_unwind(AssertUnwindSafe(|| {
            replay_case(case, &checkpoints, &locks, boot)
        })) {
            Ok(()) => eprintln!("[hand-authored regression] PASSED case {name:?}"),
            Err(_) => {
                eprintln!("[hand-authored regression] RED case {name:?}");
                red.push(name);
            }
        }
    }
    eprint!("{}", timing_report(&case_timings()));
    shape_sim_matches_authority::report_reach();
    assert!(
        red.is_empty(),
        "hand-authored replay: {} red case(s): {red:?}",
        red.len()
    );
}

fn replay_case(case: HandAuthoredCase, checkpoints: &Checkpoints, locks: &Locks, boot: Boot) {
    let initial_state = case_reference_state(&case);
    replay_case_from(case, initial_state, checkpoints, locks, boot);
}

fn replay_case_from(
    case: HandAuthoredCase,
    initial_state: ReferenceState,
    checkpoints: &Checkpoints,
    locks: &Locks,
    boot: Boot,
) {
    // A pinned `initial_state` rebuilds the failing draw's oracle exactly;
    // without one the base is `HOLON_PBT_FORCE_FULL=1`'s `full_headless`
    // wiring, so `init_test` boots the full Turso + frontend SUT.
    let provenance = format!("hand-authored regression case {:?}", case.name);
    // `wide_e2e_ref_for` is NOT pure: `HOLON_FOLDER_COMPANION_SEED` makes it
    // seed extra blocks, so a byte-identical `initial_state` still yields
    // another starting state with the flag set. `environment` is where a
    // capture records it; compare, never assume.
    if let Some(report) = case
        .environment
        .mismatch_report(Some(&initial_state.harness.wiring))
    {
        panic!(
            "{provenance}: recorded capture environment does not match this replay — the \
             starting state differs from the one this case pins:\n{report}"
        );
    }
    let wiring = snapshot_boot::BootKey::of(&initial_state).to_string();
    replay::<ComposedSut<WideE2E>>(
        &case.name,
        &wiring,
        initial_state,
        case.transitions,
        checkpoints,
        locks,
        boot,
    );
}

/// After `AddPeer` the peer edits letters of a block and the primary writes the
/// block's whole text with one letter changed; then the merge. The keystone's
/// shadow must write that text word by word as the store does: a shadow that
/// writes only the changed letter merges the peer's delete in another way.
/// The sidecar case
/// `peer-letter-delete-beside-a-primary-write-of-the-same-block` runs first,
/// then a merge that changes no text, then drawn cases.
#[test]
fn a_whole_text_write_beside_a_peer_letter_edit_merges_as_the_store_does() {
    use holon_api::EntityUri;
    use holon_api::Value;
    use holon_integration_tests::pbt::generators::one_letter_rewritten;
    use holon_integration_tests::pbt::transitions::AddPeer;
    use holon_integration_tests::pbt::transitions::ApplyMutation;
    use holon_integration_tests::pbt::transitions::CreateBlockUnderFocus;
    use holon_integration_tests::pbt::transitions::MergeFromPeer;
    use holon_integration_tests::pbt::transitions::PeerCharEdit;
    use holon_loro_testing::sut_loro::waking_after_silent_merges;
    use holon_pbt_core::capabilities::TextOp;
    use holon_pbt_core::types::Mutation;
    use holon_pbt_core::types::MutationEvent;
    use holon_pbt_core::types::MutationSource;
    use proptest::prelude::*;
    use proptest::test_runner::TestRunner;

    const FIXED: &str = "peer-letter-delete-beside-a-primary-write-of-the-same-block";
    const LOCKS: [&str; 1] = ["inv-blocks-match-ref/block_raw"];
    let silent_merges = |name: &str, transitions: &[E2ETransition]| {
        let line = serde_json::json!({ "name": name, "locks": LOCKS, "transitions": transitions })
            .to_string();
        let case = parse_replay_case(std::path::Path::new("<drawn>"), 1, &line);
        let mut state = case_reference_state(&case.case);
        // Loro sorts two inserts at one spot by peer id. The store's own id is
        // random and the reference's is 1; only a peer above both sorts alike.
        state.loro.peer_ids = vec![u64::MAX - 3, u64::MAX - 2, u64::MAX - 1];
        waking_after_silent_merges(|| {
            replay_case_from(case.case, state, &case.checkpoints, &case.locks, case.boot)
        })
    };

    let sidecar = sidecar_path();
    let raw = std::fs::read_to_string(&sidecar)
        .unwrap_or_else(|e| panic!("read the sidecar {sidecar:?}: {e}"));
    let (lineno, line) = raw
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains(&format!("\"name\": \"{FIXED}\"")))
        .unwrap_or_else(|| panic!("the sidecar {sidecar:?} lacks the case {FIXED:?}"));
    let fixed = parse_replay_case(&sidecar, lineno + 1, line);
    replay_case(fixed.case, &fixed.checkpoints, &fixed.locks, fixed.boot);

    let block = "race0";
    let race_of = move |content: String, edit: PeerCharEdit, written: String| {
        let id = EntityUri::block(block);
        vec![
            E2ETransition::CreateBlockUnderFocus(CreateBlockUnderFocus {
                content,
                id: Some(id.clone()),
            }),
            E2ETransition::AddPeer(AddPeer),
            E2ETransition::PeerCharEdit(edit),
            E2ETransition::ApplyMutation(ApplyMutation {
                event: MutationEvent {
                    source: MutationSource::External,
                    mutation: Mutation::Update {
                        id,
                        fields: [("content".to_string(), Value::String(written))]
                            .into_iter()
                            .collect(),
                    },
                },
            }),
            E2ETransition::MergeFromPeer(MergeFromPeer { peer_idx: 0 }),
        ]
    };

    let silent = silent_merges(
        "a-merge-that-changes-no-text",
        &race_of(
            "luufb rhsiov".to_string(),
            PeerCharEdit {
                peer_idx: 0,
                block_id: block.to_string(),
                op: TextOp::Delete {
                    pos_codepoint: 6,
                    len_codepoint: 6,
                },
            },
            "luufb rhsigv".to_string(),
        ),
    );
    assert_eq!(
        silent, 1,
        "the merge brings a delete of letters that are gone already, so it sends no event"
    );

    silent_merges(
        "a-peer-types-where-the-new-word-starts",
        &race_of(
            "rrriok dxk drti".to_string(),
            PeerCharEdit {
                peer_idx: 0,
                block_id: block.to_string(),
                op: TextOp::Insert {
                    pos_codepoint: 8,
                    text: "  ".to_string(),
                },
            },
            "rrriok dvk drti".to_string(),
        ),
    );

    let race = proptest::collection::vec("[a-z]{2,6}", 2..=4)
        .prop_map(|words| words.join(" "))
        .prop_flat_map(move |content| {
            let len = content.chars().count();
            (
                PeerCharEdit::strategy(0, block.to_string(), len),
                one_letter_rewritten(&content),
                Just(content),
            )
        })
        .prop_map(move |(edit, written, content)| race_of(content, edit, written));
    let (drawn, woken) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
    let mut runner = TestRunner::new(Config {
        cases: 16,
        max_shrink_iters: 0,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&race, |transitions| {
            let silent = silent_merges(
                "drawn-whole-text-write-beside-a-peer-letter-edit",
                &transitions,
            );
            drawn.set(drawn.get() + 1);
            woken.set(woken.get() + silent);
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}\n{runner}"));
    eprintln!(
        "[silent merge] {} of {} drawn cases needed a wake after a merge without an event",
        woken.get(),
        drawn.get()
    );
}

/// A template instance has a child line with bold and italic words; an external
/// editor pastes the instance into a second file. Example-based: the line on
/// disk is spelled here as literal text, which no writer has a hand in.
#[test]
fn a_pasted_copy_keeps_the_marks_of_its_lines() {
    let line = r#"{"name": "a-pasted-copy-keeps-the-marks-of-its-lines", "description": "A template instance has a child line with bold and italic words. An external editor pastes the instance into a second file. Both files hold the child line with its words and its marks.", "locks": ["inv-blocks-match-ref/org", "inv-copies-stay-on-disk"], "initial_state": {"wiring": {"storage_adapters": ["Org", "Turso"], "sync_adapters": [], "actors": ["ActionEngine"]}}, "transitions": [{"InstantiateTemplate": {"parent_id": "block:archive-75", "date": "ntkuon", "mood": "kscddy"}}, {"PasteBlockCopy": {"block_id": "block:9b7cd0fc-d36e-5997-9d5d-62c0b5339d8f", "source_doc": "block:archive", "target_doc": "block:368857d2-b6f5-4a8d-5c03-a6daedd2100f"}}]}"#;
    let case = parse_case(std::path::Path::new("<inline>"), 1, line);
    let mut state = case_reference_state(&case);
    let mut sut = ComposedSut::<WideE2E>::init_test(&state);
    for transition in case.transitions {
        assert!(
            WideE2EMachine::preconditions(&state, &transition),
            "the model rejects {transition:?}"
        );
        state = WideE2EMachine::apply(state, &transition);
        sut = ComposedSut::<WideE2E>::apply(sut, &state, transition);
    }
    ComposedSut::<WideE2E>::check_invariants(&sut, &state);
    for doc in ["archive", "368857d2-b6f5-4a8d-5c03-a6daedd2100f"] {
        let text = sut.file_on_disk(&holon_api::EntityUri::block(doc));
        assert!(
            text.lines()
                .any(|line| line.trim_start_matches('*') == " *see* /ntkuon now/"),
            "{doc}: {text}"
        );
    }
    ComposedSut::<WideE2E>::teardown(sut, state);
}

/// PARKED pin — echo-loop `BlockToPage` embedded-page child render-leak
/// (BugFunnel rows 142 file-authority-echo / 81 echo-loop-blocked).
///
/// Deterministic repro (no RNG): create `origin` + `child` under the boot
/// focus page, `Indent` child under origin, toggle it DOING, then
/// `BlockToPage(origin)`. The origin becomes a `[[P]]` link, a new page P is
/// minted, and `child` re-homes under P — in `block_raw`, the matview, Loro,
/// the org file AND the watch rowset (all block-comparison invariants stay
/// green). The DIVERGENCE is render-only: P renders as a COLLAPSED embedded
/// page in the main panel, yet `child` leaks into the main-panel widget tree,
/// tripping `inv-embedded-page-collapsed-lazy`
/// (`bodies/embedded_page_collapsed_lazy.rs:176`, reading
/// `SutRenderer::widget_tree_snapshot`).
///
/// Why parked, not fixed:
///  * The 2026-07-23 triage's PRIME SUSPECT — the ancestor writeback leaving
///    the moved subtree in its file so a re-ingest DOUBLE-HOMES `child` and
///    reverts its `block_raw` parent — is REFUTED by this keystone: appending
///    `SimulateRestart` (a real FileSyncController re-ingest tick) leaves every
///    block/org/watch invariant green; the ONLY residual failure is still the
///    render leak. Writeback prunes correctly; persistence never reverts.
///  * `inv-embedded-page-collapsed-lazy` is a KNOWN PARKED keystone invariant.
///    Whether the fix belongs in the SUT (the embedded-page main-panel assembly
///    must prune a freshly-converted collapsed page's re-homed children) or in
///    the oracle (a just-converted page may legitimately render its children
///    until the next lazy tick) is a RULING for Martin — it touches the
///    embedded-page render machinery broadly, so it is not a bounded fix.
///
/// One flag-flip from enforcement: delete `#[ignore]` and this goes RED for the
/// right reason (identical signature to the keystone sweep panic
/// `harness.rs:686` on `inv-embedded-page-collapsed-lazy`).
#[test]
fn echo_loop_block_to_page_child_render_leak_parked() {
    // Replayed through the EXACT keystone harness the JSONL cases use — the
    // serde shape is the canonical `Fixture<E2ETransition>`, so this stays a
    // one-line-flip from a live JSONL regression once the ruling lands.
    let line = r#"{"name": "block-to-page-child-render-leak", "description": "echo-loop (BugFunnel 142/81): re-homed child leaks into the collapsed embedded page's main panel", "transitions": [{"CreateBlockUnderFocus": {"content": "origin", "id": "block:echoorigin"}}, {"CreateBlockUnderFocus": {"content": "child", "id": "block:echochild"}}, {"Indent": {"block_id": "block:echochild"}}, {"ToggleState": {"block_id": "block:echochild", "new_state": "DOING"}}, {"BlockToPage": {"origin_id": "block:echoorigin"}}]}"#;
    let case: HandAuthoredCase =
        serde_json::from_str(line).expect("parked echo-loop case must parse");
    let config = Config {
        verbose: 1,
        ..Config::default()
    };
    let initial_state = wide_e2e_ref();
    ComposedSut::<WideE2E>::test_sequential(config, initial_state, case.transitions, None);
}

/// A line without `initial_state` keeps the historical meaning: replay over the
/// fixed `wide_e2e_ref()` base.
#[test]
fn absent_initial_state_parses_as_none() {
    let line = r#"{"name": "n", "transitions": []}"#;
    let case = parse_case(std::path::Path::new("<inline>"), 1, line);
    assert_eq!(case.initial_state, None);
}

/// The capture is lossless: every wiring manifest survives
/// serialize→parse→compare, and the parsed manifest rebuilds a `ReferenceState`
/// carrying exactly that wiring.
#[test]
fn pinned_initial_state_round_trips_and_rebuilds_the_draw() {
    let wiring = holon_pbt_core::wiring_from_exact_spec("Turso;;");
    let line = serde_json::to_string(&serde_json::json!({
        "name": "n",
        "transitions": [],
        "initial_state": {"wiring": wiring},
    }))
    .expect("case serializes");
    let case = parse_case(std::path::Path::new("<inline>"), 1, &line);
    let pinned = case.initial_state.expect("initial_state parsed");
    assert_eq!(pinned.wiring, wiring);
    let rebuilt = pinned.into_reference_state("<inline>");
    assert_eq!(rebuilt.harness.wiring, wiring);
}

/// A case recorded under an env flag that mutates the starting state must not
/// replay silently without it.
#[test]
fn recorded_env_flag_mismatch_is_reported() {
    let mut env = holon_pbt_core::fixture::CaptureEnvironment::default();
    env.env_flags
        .insert("HOLON_FOLDER_COMPANION_SEED".to_string(), "1".to_string());
    let report = env.mismatch_report(None);
    assert!(
        report.is_some_and(|r| r.contains("env flags differ")),
        "a recorded flag absent from the live env must be reported"
    );
}

thread_local! {
    /// Transitions applied when each sweep of [`CountingSut`] ran.
    static SWEPT: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Records every invariant sweep into [`SWEPT`].
struct CountingSut;

impl StateMachineTest for CountingSut {
    type SystemUnderTest = ();
    type Reference = CountingRef;

    fn init_test(_: &usize) {}

    fn apply(sut: (), _: &usize, _: ()) {
        sut
    }

    fn check_invariants(_: &(), applied: &usize) {
        SWEPT.with(|swept| swept.borrow_mut().push(*applied));
    }
}

/// Engages the inline cases' lock at every checkpoint.
impl LockedReplay for CountingSut {
    fn judge_problems(_: &(), _: &usize) -> Result<(), String> {
        Ok(())
    }

    fn check_locked(sut: &(), applied: &usize, _: &CheckScope) -> BTreeSet<&'static str> {
        Self::check_invariants(sut, applied);
        BTreeSet::from(["inv-x"])
    }

    fn teardown_locked(_: (), _: usize, _: &CheckScope) -> BTreeSet<&'static str> {
        BTreeSet::new()
    }
}

fn sweeps_of_replay(line: &str) -> Vec<usize> {
    let ReplayCase {
        case,
        checkpoints,
        locks,
        ..
    } = parse_replay_case(std::path::Path::new("<inline>"), 1, line);
    SWEPT.with(|swept| swept.borrow_mut().clear());
    replay::<CountingSut>(
        &case.name,
        "stub",
        0,
        vec![(); case.transitions.len()],
        &checkpoints,
        &locks,
        Boot::Fresh,
    );
    SWEPT.with(|swept| swept.take())
}

#[test]
fn replay_sweeps_around_the_last_transition_only() {
    assert_eq!(sweeps_of_replay(&four_transition_case("")), vec![3, 4]);
}

#[test]
fn replay_also_sweeps_around_each_named_transition() {
    assert_eq!(
        sweeps_of_replay(&four_transition_case(r#", "also_check_after": [1]"#)),
        vec![0, 1, 3, 4]
    );
}

#[test]
fn replay_of_a_case_without_transitions_sweeps_once_after_boot() {
    assert_eq!(
        sweeps_of_replay(r#"{"name": "n", "locks": ["inv-x"], "transitions": []}"#),
        vec![0]
    );
}

/// The drawn keystone runs `test_sequential`, which sweeps after boot and after
/// every transition.
#[test]
fn drawn_run_sweeps_after_boot_and_every_transition() {
    SWEPT.with(|swept| swept.borrow_mut().clear());
    CountingSut::test_sequential(Config::default(), 0, vec![(); 4], None);
    assert_eq!(SWEPT.with(|swept| swept.take()), vec![0, 1, 2, 3, 4]);
}

thread_local! {
    static STARTED_SWEPT: std::cell::RefCell<Vec<(usize, bool)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Drives the production budget lifecycle and records, per sweep, whether the
/// window `inv-sql-budget` would judge started from a swept state.
struct BudgetWindowSut;

impl StateMachineTest for BudgetWindowSut {
    type SystemUnderTest = ComposedSpanMetrics;
    type Reference = CountingRef;

    fn init_test(_: &usize) -> ComposedSpanMetrics {
        ComposedSpanMetrics::new()
    }

    fn apply(sut: ComposedSpanMetrics, _: &usize, _: ()) -> ComposedSpanMetrics {
        sut.note_transition_start(&E2ETransition::UndoLastMutation(UndoLastMutation));
        sut
    }

    fn check_invariants(sut: &ComposedSpanMetrics, applied: &usize) {
        sut.freeze_for_check(&ReferenceState::new(
            holon_pbt_core::Wiring::full(),
            std::sync::Arc::new(holon_frontend::render_interpreter::RenderInterpreter::new()),
        ));
        STARTED_SWEPT.with(|log| {
            log.borrow_mut()
                .push((*applied, sut.window_started_swept()))
        });
    }
}

impl LockedReplay for BudgetWindowSut {
    fn judge_problems(_: &ComposedSpanMetrics, _: &usize) -> Result<(), String> {
        Ok(())
    }

    fn check_locked(
        sut: &ComposedSpanMetrics,
        applied: &usize,
        _: &CheckScope,
    ) -> BTreeSet<&'static str> {
        Self::check_invariants(sut, applied);
        BTreeSet::from(["inv-x"])
    }

    fn teardown_locked(_: ComposedSpanMetrics, _: usize, _: &CheckScope) -> BTreeSet<&'static str> {
        BTreeSet::new()
    }
}

/// `inv-sql-budget` skips exactly the windows that started unswept, so every
/// judged transition must start swept and only the pre-sweeps may not.
#[test]
fn judged_windows_start_swept_and_only_pre_sweeps_do_not() {
    let line = format!(
        r#"{{"name": "n", "locks": ["inv-x"], "transitions": [{0}, {0}, {0}, {0}, {0}, {0}], "also_check_after": [2]}}"#,
        r#"{"CreateBlockUnderFocus": {"content": "c", "id": "block:c"}}"#
    );
    let ReplayCase {
        checkpoints, locks, ..
    } = parse_replay_case(std::path::Path::new("<inline>"), 1, &line);
    STARTED_SWEPT.with(|log| log.borrow_mut().clear());
    replay::<BudgetWindowSut>(
        "n",
        "stub",
        0,
        vec![(); 6],
        &checkpoints,
        &locks,
        Boot::Fresh,
    );
    assert_eq!(
        STARTED_SWEPT.with(|log| log.take()),
        vec![(1, false), (2, true), (5, false), (6, true)]
    );
}

/// Two replayed cases each report one timing row carrying their wiring label,
/// readable after the SUT reset its own window.
#[test]
fn each_replayed_case_reports_boot_body_check_spans() {
    let line = |name: &str| {
        format!(
            r#"{{"name": "{name}", "locks": ["inv-x"], "transitions": [{{"CreateBlockUnderFocus": {{"content": "c", "id": "block:c"}}}}]}}"#
        )
    };
    let names = ["span-report-case-a", "span-report-case-b"];
    for name in names {
        let ReplayCase {
            case,
            checkpoints,
            locks,
            ..
        } = parse_replay_case(std::path::Path::new("<inline>"), 1, &line(name));
        replay::<CountingSut>(
            &case.name,
            "span-report-wiring",
            0,
            vec![(); case.transitions.len()],
            &checkpoints,
            &locks,
            Boot::Fresh,
        );
    }
    let timings = case_timings();
    for name in names {
        let mine: Vec<_> = timings.iter().filter(|t| t.case == name).collect();
        assert_eq!(mine.len(), 1, "one timing for {name}, got {timings:?}");
        assert_eq!(mine[0].wiring, "span-report-wiring");
    }
}

mod deal {
    use holon_integration_tests::pbt::hand_authored::deal_to_shards;
    use holon_integration_tests::pbt::hand_authored::load_cases;
    use holon_integration_tests::pbt::hand_authored::wiring_key;
    use proptest::prelude::*;

    fn assert_deal(keys: &[u8], shards: usize) {
        let dealt = deal_to_shards(keys, shards);
        assert_eq!(dealt.len(), keys.len(), "every case is dealt exactly once");
        assert!(dealt.iter().all(|k| *k < shards));
        let mut shard_of_key = std::collections::HashMap::new();
        for (key, shard) in keys.iter().zip(&dealt) {
            assert_eq!(
                shard_of_key.entry(key).or_insert(*shard),
                shard,
                "wiring {key} is split over two shards"
            );
        }
        let mut size = vec![0usize; shards];
        for shard in &dealt {
            size[*shard] += 1;
        }
        let largest_group = keys
            .iter()
            .map(|k| keys.iter().filter(|o| *o == k).count())
            .max()
            .unwrap_or(0);
        let spread = size.iter().max().unwrap() - size.iter().min().unwrap();
        assert!(
            spread <= largest_group,
            "shard sizes {size:?} differ by more than the largest wiring group {largest_group}"
        );
    }

    proptest! {
        #[test]
        fn shards_partition_the_cases_by_wiring(
            keys in proptest::collection::vec(0u8..12, 0..80),
            shards in 1usize..=8,
        ) {
            assert_deal(&keys, shards);
        }
    }

    /// The real corpus: every case keeps its wiring in one shard, at every
    /// shard count the recipe may use.
    #[test]
    fn the_keystone_corpus_is_dealt_by_wiring() {
        let keys: Vec<String> = load_cases()
            .iter()
            .map(|c| wiring_key(c).to_string())
            .collect();
        assert!(!keys.is_empty());
        for shards in 1..=8 {
            let dealt = deal_to_shards(&keys, shards);
            let mut seen = std::collections::HashMap::new();
            for (key, shard) in keys.iter().zip(&dealt) {
                assert_eq!(seen.entry(key).or_insert(*shard), shard);
            }
        }
    }
}

proptest::proptest! {
    /// Each replayed case's `hand_authored_case` span has exactly one `boot`
    /// child, one `body` child per transition and at least one `check` child.
    #[test]
    fn every_case_span_holds_its_boot_body_and_check_children(
        transitions in 1usize..6,
        cases in 1usize..4,
    ) {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let create = r#"{"CreateBlockUnderFocus": {"content": "c", "id": "block:c"}}"#;
        let body = vec![create; transitions].join(", ");
        let mut names = Vec::new();
        for _ in 0..cases {
            let name = format!(
                "span-children-{}",
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            );
            let line = format!(r#"{{"name": "{name}", "locks": ["inv-x"], "transitions": [{body}]}}"#);
            let ReplayCase { case, checkpoints, locks, .. } =
                parse_replay_case(std::path::Path::new("<inline>"), 1, &line);
            replay::<CountingSut>(
                &case.name,
                "span-children-wiring",
                0,
                vec![(); case.transitions.len()],
                &checkpoints,
                &locks,
                Boot::Fresh,
            );
            names.push(name);
        }
        let spans = holon_integration_tests::test_tracing::case_spans();
        for name in &names {
            let case_span = spans
                .iter()
                .find(|s| {
                    s.name == "hand_authored_case"
                        && s.attributes.iter().any(|kv| {
                            kv.key.as_str() == "case" && kv.value.to_string() == *name
                        })
                })
                .unwrap_or_else(|| panic!("no case span for {name}"));
            let id = case_span.span_context.span_id();
            let children = |child: &str| {
                spans
                    .iter()
                    .filter(|s| s.name == child && s.parent_span_id == id)
                    .count()
            };
            proptest::prop_assert_eq!(children("boot"), 1, "boot children of {}", name);
            proptest::prop_assert_eq!(children("body"), transitions, "body children of {}", name);
            proptest::prop_assert!(children("check") >= 1, "check children of {}", name);
        }
    }
}

/// One case for each view that draws the lines of a page or of a pin, and each
/// query language: a query block among those lines asks for two siblings.
fn query_block_in_each_view() -> Vec<String> {
    const DAY: &str = "block:368857d2-b6f5-4a8d-5c03-a6daedd2100f";
    let indent = r#"{"Indent": {"block_id": "block:c1"}}, {"Indent": {"block_id": "block:c2"}}"#;
    let day = format!(
        r#"{{"JumpToSearchHit": {{"query": "2026-01-16", "hit": "{DAY}"}}}}, {{"CreateBlockUnderFocus": {{"content": "a line", "id": "block:zz-line"}}}}"#
    );
    let views = [
        ("page", "block:structural-page", "block:structural-page", ""),
        (
            "pin",
            "block:structural-page",
            "block:parent",
            r#", {"PinBlock": {"region": "right_sidebar", "block_id": "block:parent"}}"#,
        ),
        (
            "inner-page",
            "block:structural-page",
            "block:parent",
            r#", {"BlockToPage": {"origin_id": "block:parent"}}, {"ExpandToggle": {"block_id": "block:2e379599-025e-26b5-302d-7f7b109cad4c"}}"#,
        ),
        ("day-page", DAY, DAY, ""),
        (
            "feed-day",
            DAY,
            DAY,
            r#", {"NavigateFocus": {"region": "main", "block_id": "block:journals"}}"#,
        ),
    ];
    let queries = [
        (
            "holon_sql",
            "SELECT * FROM block WHERE id = 'block:c1' OR id = 'block:c2'",
        ),
        (
            "holon_prql",
            "from block\\nfilter id == 'block:c1' || id == 'block:c2'",
        ),
    ];
    let mut cases = Vec::new();
    for (view, doc, parent, open) in views {
        for (language, query) in queries {
            let first = if doc == DAY { &day } else { indent };
            cases.push(format!(
                r#"{{"name": "query-block-{view}-{language}", "description": "a query block among the lines of an open view", "locks": ["inv-drawn-sibling-order"], "transitions": [{first}, {{"BulkExternalAdd": {{"doc_uri": "{doc}", "blocks": [{{"id": "block:order-query", "parent_id": "{parent}", "content": "a query", "content_type": "text", "source_language": null, "source_name": null, "properties": {{}}, "created_at": 0, "updated_at": 0}}, {{"id": "block:order-query::src::0", "parent_id": "block:order-query", "content": "{query}", "content_type": "source", "source_language": "{language}", "source_name": null, "properties": {{}}, "created_at": 0, "updated_at": 0}}]}}}}{open}]}}"#
            ));
        }
    }
    cases
}

/// Assures that the order check accepts a query block in every view that the
/// program draws it in.
#[test]
fn a_query_block_in_each_view_is_judged() {
    let mut red = Vec::new();
    for (i, line) in query_block_in_each_view().iter().enumerate() {
        let ReplayCase {
            case,
            checkpoints,
            locks,
            boot,
            ..
        } = parse_replay_case(
            std::path::Path::new("query_block_in_each_view"),
            i + 1,
            line,
        );
        let name = case.name.clone();
        eprintln!("[query block] running {name}");
        if std::panic::catch_unwind(AssertUnwindSafe(|| {
            replay_case(case, &checkpoints, &locks, boot)
        }))
        .is_err()
        {
            red.push(name);
        }
    }
    assert!(red.is_empty(), "red views: {red:?}");
}

fn v_page_from(content: &str) {
    let line = format!(
        r#"{{"name": "v", "transitions": [{{"CreateBlockUnderFocus": {{"content": "{content}", "id": "block:vorigin"}}}}, {{"BlockToPage": {{"origin_id": "block:vorigin"}}}}]}}"#
    );
    let case: HandAuthoredCase = serde_json::from_str(&line).expect("parses");
    ComposedSut::<WideE2E>::test_sequential(
        Config {
            verbose: 1,
            ..Config::default()
        },
        wide_e2e_ref(),
        case.transitions,
        None,
    );
}
#[test]
fn v_page_plain() {
    v_page_from("readwrite");
}
#[test]
fn v_page_slash() {
    v_page_from("read/write");
}
#[test]
fn v_page_dot() {
    v_page_from("read.write v1.2");
}

/// Turns a block `title` into a page below the structural page and gives the
/// page the other spelling of its title that `RenamePage` offers.
fn respelled_page_is_judged_right(title: &str) {
    let id = holon_api::link_parser::PageId::for_page_under("structural-page", title).unwrap();
    let id = id.as_str();
    let id = if id.starts_with("block:") {
        id.to_string()
    } else {
        format!("block:{id}")
    };
    let other = holon_api::spelling::another_spelling(title);
    let line = format!(
        r#"{{"name": "y", "transitions": [{{"CreateBlockUnderFocus": {{"content": "{title}", "id": "block:pgorigin"}}}}, {{"BlockToPage": {{"origin_id": "block:pgorigin"}}}}, {{"RenamePage": {{"page_id": "{id}", "new_title": "{other}"}}}}]}}"#
    );
    let case: HandAuthoredCase = serde_json::from_str(&line).expect("parses");
    ComposedSut::<WideE2E>::test_sequential(
        Config {
            verbose: 1,
            ..Config::default()
        },
        wide_e2e_ref(),
        case.transitions,
        None,
    );
}
/// Assures that a file that keeps the old spelling of its title is accepted.
#[test]
fn a_page_that_gets_another_spelling_of_its_title_is_no_red() {
    respelled_page_is_judged_right("pagea");
    proptest::test_runner::TestRunner::new(Config {
        cases: 3,
        max_shrink_iters: 0,
        ..Config::default()
    })
    .run(&"[a-z]{3,6}", |title| {
        respelled_page_is_judged_right(&title);
        Ok(())
    })
    .unwrap();
}

/// Assures that each kind of title that `RenamePage` offers is judged right,
/// one rename after the other on one page: the titles of the pool, each with
/// its other spelling, and then a space at the end and two spaces in a row.
#[test]
fn every_title_kind_of_a_rename_is_no_red() {
    use holon_api::spelling::another_spelling;
    use holon_integration_tests::pbt::transitions::TITLE_POOL;
    let mut titles: Vec<String> = TITLE_POOL
        .iter()
        .flat_map(|t| [t.to_string(), another_spelling(t)])
        .collect();
    for _ in 0..2 {
        titles.push(another_spelling(titles.last().unwrap()));
    }
    let id = holon_api::link_parser::PageId::for_page_under("structural-page", "pagea").unwrap();
    let mut steps = vec![
        serde_json::json!({"CreateBlockUnderFocus": {"content": "pagea", "id": "block:pgorigin"}}),
        serde_json::json!({"BlockToPage": {"origin_id": "block:pgorigin"}}),
    ];
    steps.extend(titles.iter().map(
        |title| serde_json::json!({"RenamePage": {"page_id": id.as_str(), "new_title": title}}),
    ));
    let case: HandAuthoredCase =
        serde_json::from_value(serde_json::json!({"name": "title-kinds", "transitions": steps}))
            .expect("parses");
    ComposedSut::<WideE2E>::test_sequential(
        Config {
            verbose: 1,
            ..Config::default()
        },
        wide_e2e_ref(),
        case.transitions,
        None,
    );
}
