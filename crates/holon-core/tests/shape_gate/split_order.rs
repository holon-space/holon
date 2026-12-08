//! Where the shape-gate simulator puts the block `split_block` creates: by the
//! rule of `holon_core::shape_gate::split_rule`, which the write authority's
//! test checks with the same cases.

use holon_core::shape_gate::sim::SimStore;
use holon_core::shape_gate::split_rule::Child;
use holon_core::shape_gate::split_rule::SplitCase;
use holon_core::shape_gate::split_rule::expected_after;
use holon_core::shape_gate::split_rule::first_option_split_at_start;
use holon_core::shape_gate::split_rule::split_case;
use holon_core::traits::BlockOperations;
use holon_core::traits::BlockQueryHelpers;
use proptest::prelude::*;

use super::*;

fn authority(case: &SplitCase) -> MemAuthority {
    let mut a = MemAuthority::default();
    a.add("page", "root", "page", &[]);
    a.tag("page", "Page");
    if case.decision {
        a.add(
            "p",
            "page",
            "Which?",
            &[("task_state", "?"), ("choose", "1")],
        );
        a.tag("p", "decision");
    } else {
        a.add("p", "page", "parent", &[]);
    }
    for i in 0..case.siblings.len() {
        let option = case.child_option(i);
        let props: Vec<(&str, &str)> = option.iter().map(|o| ("option", o.as_str())).collect();
        a.add(&SplitCase::child_id(i), "p", &case.child_content(i), &props);
    }
    a
}

async fn children(sim: &SimStore, known: &[String]) -> Vec<Child> {
    sim.children_ordered(&EntityUri::block("p"))
        .await
        .expect("the parent's children read back")
        .into_iter()
        .map(|b| {
            let id = b.id.id().to_string();
            (known.contains(&id).then_some(id), b.content)
        })
        .collect()
}

async fn split_and_compare(case: &SplitCase) -> (Vec<Child>, Vec<Child>) {
    let sim = SimStore::new(Arc::new(authority(case)));
    let known: Vec<String> = (0..case.siblings.len()).map(SplitCase::child_id).collect();
    let before = children(&sim, &known).await;
    let origin = SplitCase::child_id(case.origin);
    sim.split_block(&EntityUri::block(&origin), case.position() as i64)
        .await
        .expect("the split of an existing child succeeds");
    (
        children(&sim, &known).await,
        expected_after(&before, &origin, case.position()),
    )
}

fn check(case: SplitCase) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a test runtime");
    let (simulated, expected) = runtime.block_on(split_and_compare(&case));
    assert_eq!(
        simulated, expected,
        "children (id, content) in sibling order after the split, the new block as None, for \
         {case:?}"
    );
}

#[test]
fn the_simulated_split_places_the_new_block_by_the_rule() {
    check(first_option_split_at_start());
    proptest!(ProptestConfig::with_cases(256), |(case in split_case())| check(case));
}
