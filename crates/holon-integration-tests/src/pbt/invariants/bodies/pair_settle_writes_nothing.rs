//! `inv-pair-settle-writes-nothing` — once the slice has settled both sides, a
//! further settle writes no org file and no op on either side.
//!
//! @pbt oracle fixed-point — org file writes and oplog version vectors across
//!   one more settle of an already settled pair.
//! @pbt covers two-instance-org-projection — the phone side (writer only) and
//!   the Mac side (writer and ingest) after a sync round.
//! @pbt slips-if-removed an echo between the org projection and ingest (or a
//!   sync round re-exported as new ops) keeps writing on a quiet pair.

use holon_pbt_core::invariant::Invariant;
use holon_pbt_core::invariant::InvariantId;
use holon_pbt_core::invariant::InvariantResult;

use crate::pbt::composed::two_instance::SutPairSides;

pub struct InvPairSettleWritesNothing;

impl InvPairSettleWritesNothing {
    pub const ID: InvariantId = InvariantId("inv-pair-settle-writes-nothing");
}

#[allow(async_fn_in_trait)]
impl<R, S: SutPairSides> Invariant<R, S> for InvPairSettleWritesNothing {
    fn id(&self) -> InvariantId {
        Self::ID
    }

    async fn check(&self, _: &R, sut: &S) -> InvariantResult {
        let mut before = Vec::new();
        for owner in [true, false] {
            before.push((sut.org_write_count(owner).await, sut.oplog_vv(owner).await));
        }
        sut.settle_both().await;
        let mut wrote = Vec::new();
        for (owner, (writes, vv)) in [true, false].into_iter().zip(before) {
            let side = if owner { "owner" } else { "receiver" };
            let writes_now = sut.org_write_count(owner).await;
            let vv_now = sut.oplog_vv(owner).await;
            if writes_now != writes || vv_now != vv {
                wrote.push(format!(
                    "{side}: {} org file write(s); version vectors {vv} -> {vv_now}",
                    writes_now - writes
                ));
            }
        }
        if wrote.is_empty() {
            InvariantResult::Ok
        } else {
            InvariantResult::Fail(format!(
                "[inv-pair-settle-writes-nothing] a settle of a settled pair wrote: {}",
                wrote.join("; ")
            ))
        }
    }
}
