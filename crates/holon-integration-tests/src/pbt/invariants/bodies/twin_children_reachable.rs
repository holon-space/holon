//! `inv-twin-children-reachable` — every child of every live carrier of a
//! fixed-id key is reachable through the Loro-direct child read, on each side.
//!
//! @pbt oracle differential — the union of the children of all carriers of one
//!   stable id vs. the read that resolves that id to ONE carrier.
//! @pbt covers two-instance-fixed-id-twins — both sides mint one key offline;
//!   after a round the loser carrier's children are out of reach.
//! @pbt slips-if-removed a child written under the losing twin carrier is
//!   lost to every Loro-direct reader and no other invariant names it.
//!
//! Per side and model-free, so it holds after any transition: the tree a side
//! holds is judged against itself.

use std::collections::BTreeSet;

use holon_pbt_core::invariant::Invariant;
use holon_pbt_core::invariant::InvariantId;
use holon_pbt_core::invariant::InvariantResult;

use crate::pbt::composed::two_instance::SutPairSides;
use crate::pbt::transitions::create_fixed_id_offline::twin_key_ids;

pub struct InvTwinChildrenReachable;

impl InvTwinChildrenReachable {
    pub const ID: InvariantId = InvariantId("inv-twin-children-reachable");
}

#[allow(async_fn_in_trait)]
impl<R, S: SutPairSides> Invariant<R, S> for InvTwinChildrenReachable {
    fn id(&self) -> InvariantId {
        Self::ID
    }

    async fn check(&self, _: &R, sut: &S) -> InvariantResult {
        let mut judged = 0;
        let mut lost = Vec::new();
        for owner in [true, false] {
            let side = if owner { "owner" } else { "receiver" };
            for key in twin_key_ids() {
                let carriers = sut.carrier_children(owner, &key).await;
                if carriers.is_empty() {
                    continue;
                }
                judged += 1;
                let union: BTreeSet<String> = carriers.iter().flatten().cloned().collect();
                let direct = sut.loro_direct_children(owner, &key).await;
                let missing: Vec<&String> = union.difference(&direct).collect();
                if !missing.is_empty() {
                    lost.push(format!(
                        "{side}: {key} has {} live carrier(s); the Loro-direct child read misses \
                         {missing:?}",
                        carriers.len()
                    ));
                }
            }
        }
        if judged == 0 {
            return InvariantResult::Skipped("neither side holds a fixed-id key".into());
        }
        if lost.is_empty() {
            InvariantResult::Ok
        } else {
            InvariantResult::Fail(format!(
                "[inv-twin-children-reachable] children of a fixed-id key are out of reach: {}",
                lost.join("; ")
            ))
        }
    }
}
