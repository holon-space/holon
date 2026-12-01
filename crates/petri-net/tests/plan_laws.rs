//! Laws of `Bound::plan` over drawn nets, and the named cases of the pull
//! concept run through the same laws.

use std::sync::Arc;

use petri_net::ArcSpec;
use petri_net::Discipline;
use petri_net::KeySel;
use petri_net::Kinds;
use petri_net::MemStore;
use petri_net::Net;
use petri_net::NetBuilder;
use petri_net::Out;
use petri_net::Plan;
use petri_net::PlanResult;
use petri_net::Store;
use petri_net::Transition;
use petri_net::TransitionId;
use petri_net::Trigger;
use petri_net::Unfillable;
use petri_net::testkit::arb_plan_case;
use petri_net::testkit::check_plan_case;
use petri_net::testkit::check_plan_laws;
use petri_net::testkit::take_completeness_hits;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestRng;
use proptest::test_runner::TestRunner;

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn a_plan_is_pure_sound_accurate_and_complete_up_to_the_named_gaps(case in arb_plan_case()) {
        check_plan_case(&case)?;
    }
}

/// Completeness proves little unless drawn contention-free cases need real
/// plans, not only already-enabled goals.
#[test]
fn the_generator_draws_goals_that_need_steps() {
    let config = Config {
        cases: 512,
        failure_persistence: None,
        ..Config::default()
    };
    let rng = TestRng::deterministic_rng(config.rng_algorithm);
    let mut runner = TestRunner::new_with_rng(config, rng);
    take_completeness_hits();
    runner
        .run(&arb_plan_case(), |case| check_plan_case(&case))
        .unwrap();
    let hits = take_completeness_hits();
    eprintln!("contention-free goals planned with steps: {hits}");
    assert!(hits > 0);
}

#[derive(Clone, Debug)]
struct K;

impl Kinds for K {
    type Place = &'static str;
    type Key = &'static str;
    type Token = u32;
    type Binding = u32;
}

fn own(place: &'static str) -> ArcSpec<K> {
    ArcSpec {
        place,
        key: KeySel::Own,
    }
}

fn t(
    name: &str,
    trigger: Trigger,
    consumes: Vec<ArcSpec<K>>,
    produces: &[&'static str],
) -> Transition<K> {
    Transition {
        name: name.into(),
        trigger,
        priority: 0,
        consumes,
        reads: vec![],
        same_key_reads: vec![],
        inhibits: vec![],
        produces: produces.to_vec(),
        bind: Arc::new(|_, _, _| None),
    }
}

fn put(store: &mut MemStore<K>, place: &'static str, key: &'static str, out: Out<K>) {
    store.apply(petri_net::Applied {
        consumes: vec![],
        outputs: vec![(place, key, out)],
    });
}

fn planned(
    net: &Net<K>,
    store: &mut MemStore<K>,
    goal: TransitionId,
    key: &'static str,
    keys: &[&'static str],
) -> PlanResult<K> {
    check_plan_laws(net, store, (goal, key), keys).unwrap()
}

/// Vision §2.4: thawing needs frozen chicken (environment, empty); buying is
/// an intent and lands on the frontier.
fn teriyaki(shop_open: bool) -> (PlanResult<K>, [TransitionId; 3]) {
    let mut b = NetBuilder::default();
    for p in ["chicken", "frozen", "cooked"] {
        b.place(p, Discipline::Fifo);
    }
    for p in ["soy", "mirin", "rice", "time"] {
        b.place(p, Discipline::Counted { size: 3 });
    }
    b.place("shop_open", Discipline::Single);
    let needs = ["chicken", "soy", "mirin", "rice", "time"]
        .map(own)
        .to_vec();
    let cook = b.transition(t("cook", Trigger::External, needs, &["cooked"]));
    let thaw = b.transition(t("thaw", Trigger::Auto, vec![own("frozen")], &["chicken"]));
    let mut buy = t("buy", Trigger::External, vec![], &["chicken"]);
    buy.same_key_reads = vec!["shop_open"];
    let buy = b.transition(buy);
    let net = b.build().unwrap();
    let mut s = MemStore::new(net.places(), 1);
    for p in ["soy", "mirin", "rice", "time"] {
        put(&mut s, p, "tonight", Out::Unit);
    }
    if shop_open {
        put(&mut s, "shop_open", "tonight", Out::New(1));
    }
    (
        planned(&net, &mut s, cook, "tonight", &["tonight"]),
        [cook, thaw, buy],
    )
}

#[test]
fn teriyaki_buys_chicken_on_the_frontier() {
    let (result, [_, _, buy]) = teriyaki(true);
    let steps = vec![(buy, "tonight")];
    assert_eq!(
        result,
        Ok(Plan {
            steps: steps.clone(),
            frontier: steps
        })
    );
}

#[test]
fn teriyaki_with_the_shop_closed_names_both_environment_places() {
    let (result, [_, thaw, buy]) = teriyaki(false);
    let chicken = ("chicken", "tonight");
    let leaf = |p| Unfillable::NoProducer {
        row: (p, "tonight"),
        path: vec![chicken, (p, "tonight")],
    };
    assert_eq!(
        result,
        Err(Unfillable::AllFailed {
            row: chicken,
            path: vec![chicken],
            failures: vec![(thaw, leaf("frozen")), (buy, leaf("shop_open"))],
        })
    );
}

/// One token of A and two consumers of it: the goal and the producer of B.
/// A memo that marks A solved for both would plan an unsound sequence, and so
/// would a fired producer that leaves its consumed token counted.
#[test]
fn two_consumers_of_one_token_plan_a_second_token() {
    for goal_takes_a_first in [true, false] {
        let mut b = NetBuilder::default();
        for p in ["A", "B", "G"] {
            b.place(p, Discipline::Fifo);
        }
        let needs = if goal_takes_a_first {
            vec![own("A"), own("B")]
        } else {
            vec![own("B"), own("A")]
        };
        let goal = b.transition(t("goal", Trigger::External, needs, &["G"]));
        let make_b = b.transition(t("make_b", Trigger::Auto, vec![own("A")], &["B"]));
        let write_a = b.transition(t("write_a", Trigger::External, vec![], &["A"]));
        let net = b.build().unwrap();
        let mut s = MemStore::new(net.places(), 1);
        put(&mut s, "A", "s", Out::New(1));
        let steps = if goal_takes_a_first {
            vec![(write_a, "s"), (make_b, "s")]
        } else {
            vec![(make_b, "s"), (write_a, "s")]
        };
        assert_eq!(
            planned(&net, &mut s, goal, "s", &["s"]),
            Ok(Plan {
                steps,
                frontier: vec![(write_a, "s")],
            })
        );
    }
}

/// The first producer of X solves A with a step, then fails on B; the plan
/// holds only the second producer, not the failed producer's steps.
#[test]
fn a_failed_producer_leaves_no_steps() {
    let mut b = NetBuilder::default();
    for p in ["A", "B", "X", "G"] {
        b.place(p, Discipline::Fifo);
    }
    let goal = b.transition(t("goal", Trigger::External, vec![own("X")], &["G"]));
    b.transition(t(
        "x_from_ab",
        Trigger::Auto,
        vec![own("A"), own("B")],
        &["X"],
    ));
    let x_alone = b.transition(t("x_alone", Trigger::External, vec![], &["X"]));
    b.transition(t("write_a", Trigger::External, vec![], &["A"]));
    let net = b.build().unwrap();
    let mut s = MemStore::new(net.places(), 1);
    let steps = vec![(x_alone, "s")];
    assert_eq!(
        planned(&net, &mut s, goal, "s", &["s"]),
        Ok(Plan {
            steps: steps.clone(),
            frontier: steps,
        })
    );
}

#[test]
fn a_cycle_is_reported_with_its_path() {
    let mut b = NetBuilder::default();
    for p in ["A", "B", "G"] {
        b.place(p, Discipline::Fifo);
    }
    let goal = b.transition(t("goal", Trigger::External, vec![own("A")], &["G"]));
    let a_from_b = b.transition(t("a_from_b", Trigger::Auto, vec![own("B")], &["A"]));
    let b_from_a = b.transition(t("b_from_a", Trigger::Auto, vec![own("A")], &["B"]));
    let net = b.build().unwrap();
    let mut s = MemStore::new(net.places(), 1);
    let (a, b_row) = (("A", "s"), ("B", "s"));
    assert_eq!(
        planned(&net, &mut s, goal, "s", &["s"]),
        Err(Unfillable::AllFailed {
            row: a,
            path: vec![a],
            failures: vec![(
                a_from_b,
                Unfillable::AllFailed {
                    row: b_row,
                    path: vec![a, b_row],
                    failures: vec![(
                        b_from_a,
                        Unfillable::Cycle {
                            path: vec![a, b_row, a]
                        }
                    )],
                }
            )],
        })
    );
}

/// The goal takes a unit from the shared `pool` row: the producer fires at
/// the arc's fixed key, not at the goal's key.
#[test]
fn a_fixed_key_consume_is_planned_at_its_fixed_key() {
    let mut b = NetBuilder::default();
    b.place("Pool", Discipline::Counted { size: 2 })
        .place("G", Discipline::Fifo);
    let pool = ArcSpec {
        place: "Pool",
        key: KeySel::Fixed("pool"),
    };
    let goal = b.transition(t("goal", Trigger::External, vec![pool], &["G"]));
    let fill = b.transition(t("fill", Trigger::External, vec![], &["Pool"]));
    let net = b.build().unwrap();
    let mut s = MemStore::new(net.places(), 1);
    let steps = vec![(fill, "pool")];
    assert_eq!(
        planned(&net, &mut s, goal, "job", &["job", "pool"]),
        Ok(Plan {
            steps: steps.clone(),
            frontier: steps
        })
    );
}

#[test]
fn a_marked_inhibitor_of_the_goal_is_reported() {
    let mut b = NetBuilder::default();
    b.place("Busy", Discipline::Single)
        .place("G", Discipline::Fifo);
    let mut goal = t("goal", Trigger::External, vec![], &["G"]);
    goal.inhibits = vec![own("Busy")];
    let goal = b.transition(goal);
    let net = b.build().unwrap();
    let mut s = MemStore::new(net.places(), 1);
    put(&mut s, "Busy", "s", Out::New(1));
    assert_eq!(
        planned(&net, &mut s, goal, "s", &["s"]),
        Err(Unfillable::Inhibited {
            transition: goal,
            key: "s",
            row: ("Busy", "s"),
            path: vec![],
        })
    );
}
