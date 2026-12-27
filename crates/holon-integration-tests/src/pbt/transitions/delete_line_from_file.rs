//! Transition: the external editor deletes the line of a copied heading's
//! child from one file while a copy of the heading stands.
//!
//! @pbt rung external
//!   cuts the child's section out of the page file through the in-memory
//!   vault and lets the production FileSyncController ingest it.
//! @pbt covers move-block-between-files — a child deleted from its own file
//!   is put back while a copy holds it, and the put-back is disclosed; the
//!   same deletion in the copy lets it stand (D229.b)

use holon_api::EntityUri;
use holon_pbt_core::TransitionFactory;
use holon_pbt_core::TransitionRef;
use holon_pbt_core::capabilities::RefBlockTree;
use holon_pbt_core::capabilities::RefDocuments;
use holon_pbt_core::capabilities::RefLifecycle;
use holon_pbt_core::capabilities::SutSeamMutate;
use holon_pbt_core::validation::Reason;
use holon_pbt_core::validation::check;
use proptest::prelude::*;
use proptest::strategy::BoxedStrategy;
use validated::Validated;

use crate::pbt::reference_state::ReferenceState;
#[cfg(feature = "otel-testing")]
use crate::pbt::transition_budgets::ExpectedSql;
#[cfg(feature = "otel-testing")]
use crate::pbt::transition_budgets::cdc_tolerance;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, holon_macros::StepVocabulary)]
#[step_template(
    "an external editor deletes block {block_id}, under the copied block {root}, from the file \
     of document {doc} and saves it"
)]
pub struct DeleteLineFromFile {
    pub block_id: EntityUri,
    pub root: EntityUri,
    pub doc: EntityUri,
}

/// The childless lines below a copied heading: in the file of the original by
/// their own id, in the file of the copy by the id of their original.
fn candidates(state: &ReferenceState) -> Vec<DeleteLineFromFile> {
    let tree = &state.domain.block_state;
    let childless = |id: &EntityUri| !tree.blocks.values().any(|b| b.parent_id == *id);
    let mut out = Vec::new();
    for pair in state.standing_copies() {
        if let Some(source_doc) = &pair.source_doc {
            for member in tree.subtree_ids(&pair.original).into_iter().skip(1) {
                if childless(&member) && state.line_in_file(&member, source_doc) == member {
                    out.push(DeleteLineFromFile {
                        block_id: member,
                        root: pair.original.clone(),
                        doc: source_doc.clone(),
                    });
                }
            }
        }
        let below_copy = tree.subtree_ids(&pair.copy);
        for (member, copies) in &state.files.copies {
            if copies.get(&pair.copy_doc).is_some_and(|copy| {
                *copy != pair.copy && below_copy.contains(copy) && childless(copy)
            }) {
                out.push(DeleteLineFromFile {
                    block_id: member.clone(),
                    root: pair.original.clone(),
                    doc: pair.copy_doc.clone(),
                });
            }
        }
    }
    out
}

impl TransitionFactory<ReferenceState> for DeleteLineFromFile {
    fn required_caps() -> Vec<holon_pbt_core::composition::CapId> {
        Self::declared_caps()
    }

    type Reason = Reason;

    fn weighted_generator(state: &ReferenceState) -> Validated<(u32, BoxedStrategy<Self>), Reason> {
        let candidates = candidates(state);
        if candidates.is_empty() {
            return Validated::fail(Reason::NoCopyStands);
        }
        Validated::Good((600, prop::sample::select(candidates).boxed()))
    }
}

impl TransitionRef<ReferenceState> for DeleteLineFromFile {
    type Reason = Reason;

    fn preconditions(&self, state: &ReferenceState) -> Validated<(), Reason> {
        check(
            candidates(state)
                .iter()
                .any(|c| c.block_id == self.block_id && c.root == self.root && c.doc == self.doc),
            Reason::NoCopyStands,
        )
    }

    fn apply_to_ref(&self, state: &mut ReferenceState) {
        state.delete_section_from_file(&state.line_in_file(&self.block_id, &self.doc));
    }
}

crate::cap_transition! {
    DeleteLineFromFile: SutSeamMutate,
    where R: [ RefLifecycle + RefBlockTree + RefDocuments ],
    |me, state, sut| {
        let line = state.line_in_file(&me.block_id, &me.doc);
        sut.delete_line_from_file(&line, &me.doc).await;
    }
    sql_budget: |_me, state| {
        let blocks = state.block_count();
        let docs = state.document_count();
        ExpectedSql {
            reads: holon_pbt_core::budget::cdc_drain_floor(docs) + 60,
            writes: 6,
            ddl: 0,
            tolerance: cdc_tolerance(blocks, docs) + 24,
        }
    }
}
