//! Transition: the external editor deletes one of the two headings of an
//! earlier paste from its file: the original, or the copy.
//!
//! @pbt rung external
//!   rewrites one page file through the in-memory vault and lets the
//!   production FileSyncController ingest it.
//! @pbt covers move-block-between-files — the original and its copy are
//!   separate: the deletion of one leaves the other as it is

use holon_api::EntityUri;
use holon_pbt_core::TransitionFactory;
use holon_pbt_core::TransitionRef;
use holon_pbt_core::capabilities::RefBlockTree;
use holon_pbt_core::capabilities::RefDocuments;
use holon_pbt_core::capabilities::RefLifecycle;
use holon_pbt_core::capabilities::SutSeamMutate;
use holon_pbt_core::types::CutPasteFinish;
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

/// The deletion of the original or of the copy, when both are on disk.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, holon_macros::StepVocabulary)]
#[step_template(
    "the cut of block {block_id} from document {source_doc} to document {target_doc} ends: \
     {finish}"
)]
pub struct FinishCutPaste {
    pub block_id: EntityUri,
    /// The document whose file holds the original.
    pub source_doc: EntityUri,
    /// The document whose file holds the copy.
    pub target_doc: EntityUri,
    pub finish: CutPasteFinish,
}

/// Every copy whose original still stands, as `(original, its document, copy
/// document)`.
fn standing(state: &ReferenceState) -> Vec<(EntityUri, EntityUri, EntityUri)> {
    state
        .standing_copies()
        .into_iter()
        .filter_map(|pair| Some((pair.original, pair.source_doc?, pair.copy_doc)))
        .collect()
}

impl TransitionFactory<ReferenceState> for FinishCutPaste {
    fn required_caps() -> Vec<holon_pbt_core::composition::CapId> {
        Self::declared_caps()
    }

    type Reason = Reason;

    fn weighted_generator(state: &ReferenceState) -> Validated<(u32, BoxedStrategy<Self>), Reason> {
        let standing = standing(state);
        if standing.is_empty() {
            return Validated::fail(Reason::NoCopyStands);
        }
        let strat = (
            prop::sample::select(standing),
            prop::sample::select(CutPasteFinish::ALL.to_vec()),
        )
            .prop_map(
                |((block_id, source_doc, target_doc), finish)| FinishCutPaste {
                    block_id,
                    source_doc,
                    target_doc,
                    finish,
                },
            )
            .boxed();
        Validated::Good((12, strat))
    }
}

impl TransitionRef<ReferenceState> for FinishCutPaste {
    type Reason = Reason;

    fn preconditions(&self, state: &ReferenceState) -> Validated<(), Reason> {
        let stands = state.standing_copies().iter().any(|pair| {
            pair.original == self.block_id
                && pair.copy_doc == self.target_doc
                && (self.finish == CutPasteFinish::CopyDeletedFromTarget
                    || pair.source_doc.as_ref() == Some(&self.source_doc))
        });
        check(stands, Reason::NoCopyStands)
    }

    fn apply_to_ref(&self, state: &mut ReferenceState) {
        let line = match self.finish {
            CutPasteFinish::SourceSaved => self.block_id.clone(),
            CutPasteFinish::CopyDeletedFromTarget => {
                state.line_in_file(&self.block_id, &self.target_doc)
            }
        };
        state.delete_section_from_file(&line);
    }
}

crate::cap_transition! {
    FinishCutPaste: SutSeamMutate,
    where R: [ RefLifecycle + RefBlockTree + RefDocuments ],
    |me, state, sut| {
        match me.finish {
            CutPasteFinish::SourceSaved => {
                sut.delete_line_from_file(&me.block_id, &me.source_doc).await
            }
            CutPasteFinish::CopyDeletedFromTarget => {
                let copy = state.line_in_file(&me.block_id, &me.target_doc);
                sut.delete_line_from_file(&copy, &me.target_doc).await
            }
        }
    }
    sql_budget: |_me, state| {
        let blocks = state.block_count();
        let docs = state.document_count();
        ExpectedSql {
            reads: 2 * (holon_pbt_core::budget::cdc_drain_floor(docs) + 22) + 30,
            writes: 8,
            ddl: 0,
            tolerance: cdc_tolerance(blocks, docs) + 32,
        }
    }
}
