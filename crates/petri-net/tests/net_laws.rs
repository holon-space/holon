use petri_net::MemStore;
use petri_net::testkit::RestoreOp;
use petri_net::testkit::TestKinds;
use petri_net::testkit::WaiterOp;
use petri_net::testkit::arb_by_head_case;
use petri_net::testkit::arb_net_case;
use petri_net::testkit::arb_restore_ops;
use petri_net::testkit::arb_waiter_ops;
use petri_net::testkit::check_atomicity;
use petri_net::testkit::check_by_head_refusal;
use petri_net::testkit::check_footprint;
use petri_net::testkit::check_restore_order;
use petri_net::testkit::check_settle_laws;
use petri_net::testkit::check_waiter_order;
use petri_net::testkit::take_fifo_moves_into_non_empty;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestRng;
use proptest::test_runner::TestRunner;

fn mem(places: &[(u8, petri_net::Discipline)]) -> MemStore<TestKinds> {
    MemStore::new(places.iter().copied(), 11)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn a_net_orders_by_head_only_of_an_own_key_token_consume(case in arb_by_head_case()) {
        check_by_head_refusal(&case)?;
    }

    #[test]
    fn a_firing_applies_all_outputs_or_none(case in arb_net_case()) {
        check_atomicity(mem, &case)?;
    }

    #[test]
    fn the_footprint_holds_every_row_an_evaluation_touched(case in arb_net_case()) {
        check_footprint(mem, &case)?;
    }

    #[test]
    fn settle_is_level_dead_crash_safe_and_deterministic(case in arb_net_case()) {
        check_settle_laws(mem, &case)?;
    }

    #[test]
    fn failed_takes_from_one_fifo_row_restore_in_write_order(ops in arb_restore_ops()) {
        for fixed in restore_examples() {
            check_restore_order(mem, &fixed)?;
        }
        check_restore_order(mem, &ops)?;
    }

    #[test]
    fn a_freed_pool_unit_goes_to_the_oldest_waiter(ops in arb_waiter_ops()) {
        for fixed in waiter_examples() {
            check_waiter_order(mem, &fixed)?;
        }
        check_waiter_order(mem, &ops)?;
    }
}

/// The older waiter holds the higher key; then a newer waiter arrives
/// between two frees.
fn waiter_examples() -> [Vec<WaiterOp>; 2] {
    use WaiterOp::*;
    [
        vec![Arrive(2), Arrive(0), Free],
        vec![Arrive(2), Arrive(1), Free, Arrive(0), Free, Free],
    ]
}

/// Two takes from one row fail older first, then a newer write lands between
/// two takes' fails.
fn restore_examples() -> [Vec<RestoreOp>; 2] {
    use RestoreOp::*;
    [
        vec![Write, Write, Take, Take, Fail(0), Fail(0)],
        vec![Write, Write, Take, Take, Fail(1), Write, Fail(0)],
    ]
}

/// The atomicity law proves little for index moves unless drawn nets move
/// tokens into Fifo rows that already hold tokens, both by index and to the
/// back.
#[test]
fn the_generator_moves_into_non_empty_fifo_rows() {
    let config = Config {
        cases: 512,
        failure_persistence: None,
        ..Config::default()
    };
    // A fixed seed: the count must not depend on the draw of the day.
    let rng = TestRng::deterministic_rng(config.rng_algorithm);
    let mut runner = TestRunner::new_with_rng(config, rng);
    take_fifo_moves_into_non_empty();
    runner
        .run(&arb_net_case(), |case| check_atomicity(mem, &case))
        .unwrap();
    let (index, back) = take_fifo_moves_into_non_empty();
    eprintln!("moves into non-empty Fifo rows: index {index}, back {back}");
    assert!(index > 0 && back > 0, "index {index}, back {back}");
}
