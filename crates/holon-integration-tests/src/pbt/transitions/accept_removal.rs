//! Transition: the user accepts that an emptied file removes its document's
//! blocks.
//!
//! @pbt rung production
//!   dispatches `writeback.accept_removal` through the production operation
//!   dispatcher, asserts it is taken exactly when the question is the one that
//!   the user read, and awaits its outcome.
//! @pbt covers write-back-state-machine — an accepted removal deletes the
//!   blocks only when the store did not change after the user read the
//!   question; otherwise the blocks and the question stay. A block edited in
//!   Holon since the emptying stays, its file has it again, and
//!   a notice tells it
//!
//! Generated only for a document whose emptied file Holon refused.

use std::collections::BTreeSet;

use holon_api::EntityUri;
use holon_pbt_core::TransitionFactory;
use holon_pbt_core::TransitionRef;
use holon_pbt_core::capabilities::RefApplyMutationMut;
use holon_pbt_core::capabilities::SutWriteFaults;
use holon_pbt_core::types::Mutation;
use holon_pbt_core::validation::Reason;
use holon_pbt_core::validation::check;
use proptest::prelude::*;
use proptest::strategy::BoxedStrategy;
use validated::Validated;

use crate::pbt::reference_state::ReferenceState;
#[cfg(feature = "otel-testing")]
use crate::pbt::transition_budgets::ExpectedSql;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, holon_macros::StepVocabulary)]
#[step_template("the user accepts that the emptied file of document {doc} removes its blocks")]
pub struct AcceptRemoval {
    pub doc: EntityUri,
}

pub(super) fn refused_docs(state: &ReferenceState) -> Vec<EntityUri> {
    state.files.refused_docs().cloned().collect()
}

/// Whether the last accepted removal left a line that was edited in Holon.
pub trait RefKeptEdit {
    fn kept_an_edit(&self) -> bool;
}

impl RefKeptEdit for ReferenceState {
    fn kept_an_edit(&self) -> bool {
        self.files.answer_met_an_edit
    }
}

impl TransitionFactory<ReferenceState> for AcceptRemoval {
    fn required_caps() -> Vec<holon_pbt_core::composition::CapId> {
        Self::declared_caps()
    }

    type Reason = Reason;

    fn weighted_generator(state: &ReferenceState) -> Validated<(u32, BoxedStrategy<Self>), Reason> {
        let docs = refused_docs(state);
        check(
            state.action.app_started && !docs.is_empty(),
            Reason::NoDocumentsAvailable,
        )
        .map(|_| {
            (
                3,
                prop::sample::select(docs)
                    .prop_map(|doc| AcceptRemoval { doc })
                    .boxed(),
            )
        })
    }
}

impl TransitionRef<ReferenceState> for AcceptRemoval {
    type Reason = Reason;

    fn preconditions(&self, state: &ReferenceState) -> Validated<(), Reason> {
        check(
            state.action.app_started && refused_docs(state).contains(&self.doc),
            Reason::NoDocumentsAvailable,
        )
    }

    fn apply_to_ref(&self, state: &mut ReferenceState) {
        let Some(edited) = state.answer_emptied_file(&self.doc) else {
            return;
        };
        if !edited.is_empty() {
            let put_back = holon_conditions::FileSyncKind::PutBack;
            state.files.told_by_right.insert(put_back);
        }
        // An edit in Holon wins over the deletion, so its line stays below the
        // lines above it.
        let mut stay = BTreeSet::from([self.doc.clone()]);
        for id in edited {
            let mut at = id;
            while stay.insert(at.clone()) {
                at = state.domain.block_state.blocks[&at].parent_id.clone();
            }
        }
        let gone: Vec<EntityUri> = state
            .domain
            .block_state
            .blocks
            .values()
            .filter(|b| !b.is_page() && stay.contains(&b.parent_id) && !stay.contains(&b.id))
            .map(|b| b.id.clone())
            .collect();
        for id in gone {
            state.apply_content_mutation(&Mutation::Delete { id: id.clone() }, true);
            state.clear_focus_if_deleted(&id);
        }
    }
}

crate::cap_transition! {
    AcceptRemoval: SutWriteFaults,
    where R: [ RefKeptEdit ],
    |me, state, sut| {
        sut.accept_removal(&me.doc, state.kept_an_edit()).await;
    }
}

#[cfg(feature = "otel-testing")]
impl crate::pbt::transition_budgets::SqlBudget for AcceptRemoval {
    fn expected_sql<R: holon_pbt_core::capabilities::RefSqlCardinality>(
        &self,
        state: &R,
    ) -> ExpectedSql {
        ExpectedSql {
            reads: holon_pbt_core::budget::cdc_drain_floor(state.document_count()),
            writes: 0,
            ddl: 0,
            tolerance: 200,
        }
    }
}
