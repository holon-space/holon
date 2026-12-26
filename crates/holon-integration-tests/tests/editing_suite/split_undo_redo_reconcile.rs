#![cfg(feature = "pbt")]
//! The redo of a split gives the same line back: `[SplitBlock(c1, 0),
//! UndoLastMutation, Redo]` over the composed SUT. The reference keeps its
//! label for the new line across undo and redo, and the per-tick reconcile
//! (`composed/harness.rs`) refuses a redo that brings the line back under
//! another id: links, pins and the page file name the line by its id.

use holon_integration_tests::pbt::composed::harness::ComposedSut;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2E;
use holon_integration_tests::pbt::composed::wide_e2e::wide_e2e_ref;
use holon_integration_tests::pbt::transitions::E2ETransition;
use holon_pbt_core::fixture::Fixture;
use proptest::test_runner::Config;
use proptest_state_machine::StateMachineTest;

fn replay(line: &str) {
    let case: Fixture<E2ETransition> =
        serde_json::from_str(line).expect("reproducer case must parse");
    let config = Config {
        verbose: 1,
        ..Config::default()
    };
    let initial_state = wide_e2e_ref();
    ComposedSut::<WideE2E>::test_sequential(config, initial_state, case.transitions, None);
}

#[test]
fn split_undo_redo_reconciles() {
    let line = r#"{"name": "split-undo-redo-reconcile", "description": "redo gives the split tail back under its old id", "transitions": [{"SplitBlock": {"block_id": "block:c1", "position": 0}}, {"UndoLastMutation": null}, {"Redo": null}]}"#;
    replay(line);
}
