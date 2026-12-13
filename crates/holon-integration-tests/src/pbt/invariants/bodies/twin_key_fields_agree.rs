//! `inv-twin-key-fields-agree` — the own content of a fixed-id key reads the
//! same through the Loro-direct read and the side's SQL row.
//!
//! @pbt oracle differential — the carrier the Loro-direct read picks vs. the
//!   row the projection built from all carriers.
//! @pbt covers two-instance-fixed-id-twins — twin carriers whose own fields
//!   differ; a reader of one carrier and a reader of the row disagree.
//! @pbt slips-if-removed the editor (Loro-direct) and the page list (SQL) show
//!   two different titles for one key, and nothing names it.

use holon_pbt_core::invariant::Invariant;
use holon_pbt_core::invariant::InvariantId;
use holon_pbt_core::invariant::InvariantResult;

use crate::pbt::composed::two_instance::SutPairSides;
use crate::pbt::transitions::create_fixed_id_offline::twin_key_ids;

pub struct InvTwinKeyFieldsAgree;

impl InvTwinKeyFieldsAgree {
    pub const ID: InvariantId = InvariantId("inv-twin-key-fields-agree");
}

#[allow(async_fn_in_trait)]
impl<R, S: SutPairSides> Invariant<R, S> for InvTwinKeyFieldsAgree {
    fn id(&self) -> InvariantId {
        Self::ID
    }

    async fn check(&self, _: &R, sut: &S) -> InvariantResult {
        let mut judged = 0;
        let mut wrong = Vec::new();
        for owner in [true, false] {
            let side = if owner { "owner" } else { "receiver" };
            let rows = sut.side_block_raw(owner).await;
            for key in twin_key_ids() {
                if sut.carrier_children(owner, &key).await.is_empty() {
                    continue;
                }
                judged += 1;
                let loro = sut.loro_direct_block(owner, &key).await.content;
                let sql = rows.iter().find(|b| b.id == key).map(|b| &b.content);
                if sql != Some(&loro) {
                    wrong.push(format!(
                        "{side}: {key} reads {loro:?} Loro-direct and {sql:?} in block_raw"
                    ));
                }
            }
        }
        if judged == 0 {
            return InvariantResult::Skipped("neither side holds a fixed-id key".into());
        }
        if wrong.is_empty() {
            InvariantResult::Ok
        } else {
            InvariantResult::Fail(format!(
                "[inv-twin-key-fields-agree] the own content of a fixed-id key differs between \
                 the Loro-direct read and the SQL row: {}",
                wrong.join("; ")
            ))
        }
    }
}
