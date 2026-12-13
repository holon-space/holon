//! Transition: one side deletes a shared page with its subtree, offline.
//!
//! @pbt kind transition
//! @pbt covers two-instance-delete-during-edit — a page deleted on one side in
//!   the same offline window as a write under it on the other side.
//!
//! ## What the model records
//! The delete and what the deleting side had received of the other side's
//! writes. The block tree keeps the page: which of the raced writes the store
//! should keep is the open delete rule, so no model can predict it yet.

use holon_api::EntityUri;
use holon_pbt_core::TransitionFactory;
use holon_pbt_core::TransitionRef;
use holon_pbt_core::capabilities::RefBlockTree;
use holon_pbt_core::capabilities::RefSharedView;
use holon_pbt_core::validation::Reason;
use holon_pbt_core::validation::check;
use proptest::prelude::*;
use proptest::strategy::BoxedStrategy;
use validated::Validated;

use crate::pbt::composed::two_instance::SutPairSides;
use crate::pbt::reference_state::ReferenceState;
use crate::pbt::sharing_state::PageDelete;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, holon_macros::StepVocabulary)]
#[step_template("Offline, on the owner side {owner}, I delete page {page} with its subtree")]
pub struct DeletePage {
    pub owner: bool,
    pub page: EntityUri,
}

/// Pages both sides hold that no side has deleted yet. Seed pages are left out:
/// each side boots its own, so they are not one shared page.
pub fn deletable_pages(state: &ReferenceState) -> Vec<EntityUri> {
    let journals = crate::pbt::journals_asset::page_id();
    state
        .blocks_delivered_to_receiver()
        .into_iter()
        .filter(|p| {
            state.is_page_block(p)
                && *p != journals
                && state.parent_of(p).as_ref() != Some(&journals)
                && !state.sharing.page_deletes.iter().any(|d| &d.page == p)
        })
        .collect()
}

impl TransitionFactory<ReferenceState> for DeletePage {
    fn required_caps() -> Vec<holon_pbt_core::composition::CapId> {
        vec![holon_pbt_core::composition::CapId::of::<dyn SutPairSides>()]
    }

    type Reason = Reason;

    fn weighted_generator(state: &ReferenceState) -> Validated<(u32, BoxedStrategy<Self>), Reason> {
        let pages = deletable_pages(state);
        check(
            state.is_shared() && !pages.is_empty(),
            Reason::PreconditionFailed,
        )
        .map(|()| {
            (
                5,
                (any::<bool>(), proptest::sample::select(pages))
                    .prop_map(|(owner, page)| DeletePage { owner, page })
                    .boxed(),
            )
        })
    }
}

impl TransitionRef<ReferenceState> for DeletePage {
    type Reason = Reason;

    fn preconditions(&self, state: &ReferenceState) -> Validated<(), Reason> {
        check(
            state.is_shared() && deletable_pages(state).contains(&self.page),
            Reason::PreconditionFailed,
        )
    }

    fn apply_to_ref(&self, state: &mut ReferenceState) {
        let seen = if self.owner {
            state.peer_writes_delivered().into_keys().collect()
        } else {
            state.blocks_delivered_to_receiver()
        };
        state.sharing.page_deletes.push(PageDelete {
            page: self.page.clone(),
            by_owner: self.owner,
            seen,
        });
    }
}

#[allow(async_fn_in_trait)]
impl<R, S: SutPairSides> holon_pbt_core::TransitionImpl<R, S> for DeletePage {
    async fn apply_to_sut(&self, _: &R, sut: &mut S) {
        sut.delete_subtree_on(self.owner, &self.page).await;
    }
}

// The delete may land in the receiver's engine, which the owner-side span
// collector does not trace.
#[cfg(feature = "otel-testing")]
impl holon_pbt_core::budget::SqlBudget for DeletePage {
    fn expected_sql<R2: holon_pbt_core::capabilities::RefSqlCardinality>(
        &self,
        _: &R2,
    ) -> holon_pbt_core::budget::ExpectedSql {
        holon_pbt_core::budget::ExpectedSql {
            reads: 0,
            writes: 0,
            ddl: 0,
            tolerance: 16,
        }
    }
}
