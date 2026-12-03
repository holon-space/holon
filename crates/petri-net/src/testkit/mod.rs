//! Shared generators and laws, for this crate's tests and for stores in other
//! crates (behind the `testkit` feature).

mod agenda_laws;
mod laws;
mod nets;
mod plan_laws;
mod store_laws;

pub use agenda_laws::check_agenda_matches_full_scan;
pub use agenda_laws::check_write_cost;
pub use laws::Recording;
pub use laws::check_atomicity;
pub use laws::check_by_head_refusal;
pub use laws::check_footprint;
pub use laws::check_restore_order;
pub use laws::check_settle_laws;
pub use laws::check_waiter_order;
pub use laws::take_fifo_moves_into_non_empty;
pub use nets::ArcS;
pub use nets::BindSpec;
pub use nets::ByHeadCase;
pub use nets::Call;
pub use nets::Guard;
pub use nets::NetCase;
pub use nets::NetSpec;
pub use nets::OutS;
pub use nets::PlanCase;
pub use nets::RestoreOp;
pub use nets::SETTLE_BOUND;
pub use nets::TSpec;
pub use nets::WaiterOp;
pub use nets::WriteCostCase;
pub use nets::arb_by_head_case;
pub use nets::arb_capped_need_case;
pub use nets::arb_net_case;
pub use nets::arb_net_spec;
pub use nets::arb_plan_case;
pub use nets::arb_restore_ops;
pub use nets::arb_waiter_ops;
pub use nets::arb_write_cost_case;
pub use plan_laws::check_plan_case;
pub use plan_laws::check_plan_laws;
pub use plan_laws::take_completeness_hits;
use proptest::prelude::*;
pub use store_laws::StoreOp;
pub use store_laws::arb_store_case;
pub use store_laws::check_store_laws;
pub use store_laws::check_store_laws_on;

use crate::Discipline;
use crate::Kinds;
use crate::RowView;
use crate::Store;

/// The kinds every testkit net and store case uses. Tokens are `u32` so a
/// generator can make each written token unique. A token's arrival rank is
/// its value: a case that relies on `KeyOrder::ByHead` writes ascending values.
#[derive(Clone, Copy, Debug)]
pub struct TestKinds;

impl Kinds for TestKinds {
    type Place = u8;
    type Key = u8;
    type Token = u32;
    type Binding = u32;

    fn arrival(token: &u32) -> u64 {
        u64::from(*token)
    }
}

pub const KEYS: u8 = 3;

pub fn arb_discipline() -> impl Strategy<Value = Discipline> {
    prop_oneof![
        Just(Discipline::Single),
        Just(Discipline::Register),
        Just(Discipline::Fifo),
        (1u32..=3).prop_map(|size| Discipline::Counted { size }),
    ]
}

/// Places `0..n` with drawn disciplines.
pub fn arb_places(max: usize) -> impl Strategy<Value = Vec<(u8, Discipline)>> {
    prop::collection::vec(arb_discipline(), 1..=max).prop_map(|ds| {
        ds.into_iter()
            .enumerate()
            .map(|(i, d)| (i as u8, d))
            .collect()
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Content {
    Tokens(Vec<u32>),
    Count(u32),
}

pub(crate) fn content<S: Store<TestKinds>>(store: &S, (p, k): (u8, u8)) -> Content {
    match store.row(&p, &k) {
        RowView::Tokens(t) => Content::Tokens(t.into_iter().copied().collect()),
        RowView::Count(n) => Content::Count(n),
    }
}
