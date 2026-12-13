//! `inv-twin-key-one-sql-row` — a fixed-id key with several live carriers is
//! ONE row in the side's SQL projection, and its SQL children are the union of
//! the carriers' children.
//!
//! @pbt oracle differential — the side's `block_raw` vs. its own Loro tree.
//! @pbt covers two-instance-fixed-id-twins — twin carriers of one key project
//!   to one row that joins both child sets.
//! @pbt slips-if-removed a projection that keeps a second key row, or drops
//!   the children of one carrier, shows the user a split or a partial page.

use std::collections::BTreeSet;

use holon_pbt_core::invariant::Invariant;
use holon_pbt_core::invariant::InvariantId;
use holon_pbt_core::invariant::InvariantResult;

use crate::pbt::composed::two_instance::SutPairSides;
use crate::pbt::transitions::create_fixed_id_offline::twin_key_ids;

pub struct InvTwinKeyOneSqlRow;

impl InvTwinKeyOneSqlRow {
    pub const ID: InvariantId = InvariantId("inv-twin-key-one-sql-row");
}

#[allow(async_fn_in_trait)]
impl<R, S: SutPairSides> Invariant<R, S> for InvTwinKeyOneSqlRow {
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
                let carriers = sut.carrier_children(owner, &key).await;
                if carriers.is_empty() {
                    continue;
                }
                judged += 1;
                let union: BTreeSet<String> = carriers.into_iter().flatten().collect();
                let key_rows = rows.iter().filter(|b| b.id == key).count();
                let sql: BTreeSet<String> = rows
                    .iter()
                    .filter(|b| b.parent_id == key)
                    .map(|b| b.id.to_string())
                    .collect();
                if key_rows != 1 || sql != union {
                    wrong.push(format!(
                        "{side}: block_raw holds {key_rows} row(s) for {key}; its SQL children \
                         miss {:?} and add {:?}",
                        union.difference(&sql).collect::<Vec<_>>(),
                        sql.difference(&union).collect::<Vec<_>>()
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
                "[inv-twin-key-one-sql-row] the SQL projection of a fixed-id key is not one row \
                 with the union of its carriers' children: {}",
                wrong.join("; ")
            ))
        }
    }
}
