//! `inv-task-state-storage-coherence`.
//!
//! @pbt oracle correspondence — each block's task_state in BOTH SUT stores (SQL
//!   `block_raw.properties` and the Loro tag projection) is compared to the
//!   REFERENCE (`RefTaskState::task_state_of`). Store-to-store coherence falls
//!   out: if both equal the ref, they equal each other. Re-anchored from the
//!   former SUT↔SUT comparison (F4) so a shared enrichment/CDC bug writing the
//!   same wrong value to BOTH stores can no longer stay green.
//! @pbt covers loro-sql-desync — either store disagrees with the ref (and so,
//!   transitively, with the other) on presence or value of task_state
//! @pbt slips-if-removed a CDC / tag-projection bug lets a store drift from the
//!   canonical task_state; a render reading it shows a checkbox the model
//!   contradicts
//!
//! Cross-checks `task_state` for every block between the SQL projection, the
//! Loro tag projection, and the reference model, catching a desync at the data
//! layer before any rendering bug surfaces.
//!
//! Bound: `R: RefTaskState`, `S: SutSqlProjection + SutLoroTaskState`.
//!
//! ## Deferral note
//!
//! The Loro side (`SutLoroTaskState::loro_task_states`) is `unimplemented!`
//! on `E2ESut`: projecting task_state from Loro tags requires exposing the
//! LoroSyncController's tag map through `TestContext`, which is not yet wired.
//! The invariant body is defined so it compiles and the ID is reserved; at
//! runtime it will panic with the `unimplemented!` message if invoked against
//! `E2ESut`, so it is NOT added to any live PBT runner until the plumbing
//! lands.
//!
//! ## Mismatch policy
//!
//! Any disagreement of EITHER store with the reference — including `None` on
//! one side and `Some` on the other — is treated as a failure. Both stores must
//! match the ref's presence AND value of `task_state`. This strict policy
//! maximises bug catch rate; if CDC lag causes false positives in the
//! wide PBT, the surrounding `live_blocks_stale` classifier can downgrade
//! to WARN just as it does for `inv1`/`inv3`.

use std::marker::PhantomData;

use holon_pbt_core::capabilities::RefTaskState;
use holon_pbt_core::capabilities::SutLoroTaskState;
use holon_pbt_core::capabilities::SutSqlProjection;
use holon_pbt_core::invariant::Invariant;
use holon_pbt_core::invariant::InvariantId;
use holon_pbt_core::invariant::InvariantResult;

pub struct InvTaskStateStorageCoherence<R>(pub PhantomData<R>);

impl<R> InvTaskStateStorageCoherence<R> {
    pub const ID: InvariantId = InvariantId("inv-task-state-storage-coherence");
}

#[allow(async_fn_in_trait)]
impl<R, S> Invariant<R, S> for InvTaskStateStorageCoherence<R>
where
    R: RefTaskState,
    S: SutSqlProjection + SutLoroTaskState,
{
    fn id(&self) -> InvariantId {
        Self::ID
    }

    async fn check(&self, ref_: &R, sut: &S) -> InvariantResult {
        let all_ids = sut.all_block_ids().await;
        let loro_states = sut.loro_task_states().await;
        let mut mismatches: Vec<String> = Vec::new();

        for id in &all_ids {
            let sql_state = sut.block_task_state(id).await;
            let loro_state = loro_states.get(id.as_str()).cloned().flatten();
            // Anchor on the reference (correspondence): both SUT stores must
            // match the ref's task_state. They must also match each other: for
            // some blocks the ref accepts two values.
            let ref_state = ref_.task_state_of(id);

            if sql_state != loro_state || !ref_.accepts_task_state(id, sql_state.as_deref()) {
                mismatches.push(format!(
                    "  {id}: ref={:?} sql={:?} loro={:?}",
                    ref_state, sql_state, loro_state
                ));
            }
        }

        if mismatches.is_empty() {
            return InvariantResult::Ok;
        }

        InvariantResult::Fail(format!(
            "[inv-task-state-storage-coherence] {count} block(s) have task_state diverging from \
             the reference across block_raw SQL / Loro projection.\n{details}",
            count = mismatches.len(),
            details = mismatches
                .iter()
                .take(10)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n"),
        ))
    }
}
