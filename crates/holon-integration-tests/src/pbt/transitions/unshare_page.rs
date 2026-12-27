//! Transition: the owner ends its share of a page.
//!
//! @pbt kind transition
//! @pbt covers two-instance-page-share — `unshare` on the owner: the page, its
//!   lines and its org file stay the owner's, the mark goes, and the receiver
//!   keeps the copy it has. The file is in step at the end, or carries an
//!   outside edit or a pasted line Holon has not read, or cannot be read, or is
//!   saved while the share ends. None of these refuses the end.
//!
//! The model applies the outside edit before the end, as `ExternalLineEdit`
//! does: whichever of the two production does first, the owner keeps the edit.
//! An edit that Holon can read only after the lines left the share does not
//! reach the receiver.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::EntityUri;
use holon_pbt_core::TransitionFactory;
use holon_pbt_core::TransitionRef;
use holon_pbt_core::capabilities::RefBlockTree;
use holon_pbt_core::capabilities::RefSharedView;
use holon_pbt_core::capabilities::RefSharedViewMut;
use holon_pbt_core::capabilities::SutTwoInstance;
use holon_pbt_core::types::EditAtShareEnd;
use holon_pbt_core::types::ExternalFileEdit;
use holon_pbt_core::types::FileAtShareEnd;
use holon_pbt_core::validation::Reason;
use holon_pbt_core::validation::check;
use proptest::prelude::*;
use proptest::strategy::BoxedStrategy;
use validated::Validated;

use super::external_line_edit::ExternalLineEdit;
use super::external_line_edit::line_candidates;
use super::external_line_edit::open_docs;
use super::move_block_between_files::can_be_cut;
use super::move_block_between_files::move_in_ref;
use crate::pbt::block_state::Placement;
use crate::pbt::reference_state::ReferenceState;
#[cfg(feature = "otel-testing")]
use crate::pbt::transition_budgets::ExpectedSql;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, holon_macros::StepVocabulary)]
#[step_template("I end the share of page {page} on the owner, with its file {file}")]
pub struct UnsharePage {
    pub page: EntityUri,
    pub file: FileAtShareEnd,
}

/// Pages the owner still shares, except one whose emptied file Holon refused.
fn shared_pages(state: &ReferenceState) -> Vec<EntityUri> {
    let open = open_docs(state);
    state
        .page_shares()
        .into_iter()
        .filter(|(page, share)| share.ended.is_none() && open.contains(page))
        .map(|(page, _)| page)
        .collect()
}

/// The end of the share of `page` in each state its file can have: in step,
/// with an edit of each line an outside editor can retitle, at each moment, and
/// with each line of an unshared page pasted, copied or cut.
fn ends_of(state: &ReferenceState, page: EntityUri) -> BoxedStrategy<UnsharePage> {
    let lines: Vec<(EntityUri, String)> = line_candidates(state)
        .into_iter()
        .filter(|(doc, _, _)| *doc == page)
        .map(|(_, block, disk_text)| (block, disk_text))
        .collect();
    let foreign = pastes(state, &page);
    let mut files = vec![(1, Just(FileAtShareEnd::InStep).boxed())];
    if !lines.is_empty() {
        let moments = vec![
            EditAtShareEnd::Seen,
            EditAtShareEnd::Unseen,
            EditAtShareEnd::Unreadable,
            EditAtShareEnd::DuringEnd,
        ];
        let edited = (
            prop::sample::select(lines),
            "[a-z]{3,8}",
            prop::sample::select(moments),
        )
            .prop_map(|((block, disk_text), word, when)| FileAtShareEnd::Edited {
                block,
                text: format!("{disk_text} {word}"),
                disk_text,
                when,
            })
            .boxed();
        files.push((4, edited));
    }
    if !foreign.is_empty() {
        let pasted = prop::sample::select(foreign)
            .prop_map(|(foreign, cut)| FileAtShareEnd::Pasted { foreign, cut })
            .boxed();
        files.push((2, pasted));
    }
    prop::strategy::Union::new_weighted(files)
        .prop_map(move |file| UnsharePage {
            page: page.clone(),
            file,
        })
        .boxed()
}

/// The lines of unshared pages that an editor can paste into `page`, and
/// whether it cuts them. The last line of a page is not cut: that empties its
/// file.
fn pastes(state: &ReferenceState, page: &EntityUri) -> Vec<(EntityUri, bool)> {
    line_candidates(state)
        .into_iter()
        .filter(|(doc, line, _)| doc != page && can_be_cut(state, line, doc))
        .flat_map(|(doc, line, _)| {
            let lines = state.doc_rows(&doc).iter().filter(|b| !b.is_page()).count();
            let cuts = if lines > 1 {
                vec![false, true]
            } else {
                vec![false]
            };
            cuts.into_iter().map(move |cut| (line.clone(), cut))
        })
        .collect()
}

fn copy_of(state: &ReferenceState, page: &EntityUri) -> BTreeMap<EntityUri, BTreeSet<String>> {
    state
        .page_share_subtree(page)
        .into_iter()
        .map(|id| {
            let text = state
                .block_content(&id)
                .unwrap_or_else(|| panic!("the model puts {id} in {page} but holds no such block"))
                .to_string();
            (id, BTreeSet::from([text]))
        })
        .collect()
}

impl TransitionFactory<ReferenceState> for UnsharePage {
    fn required_caps() -> Vec<::holon_pbt_core::composition::CapId> {
        Self::declared_caps()
    }

    type Reason = Reason;

    fn weighted_generator(state: &ReferenceState) -> Validated<(u32, BoxedStrategy<Self>), Reason> {
        let pages = shared_pages(state);
        check(!pages.is_empty(), Reason::PreconditionFailed).map(|()| {
            let ends = pages.into_iter().map(|page| ends_of(state, page));
            // Light, as `DeletePlacedRoot` is: the end stops every later sync
            // of the page.
            (5, prop::strategy::Union::new(ends).boxed())
        })
    }
}

impl TransitionRef<ReferenceState> for UnsharePage {
    type Reason = Reason;

    fn preconditions(&self, state: &ReferenceState) -> Validated<(), Reason> {
        let file_ok = match &self.file {
            FileAtShareEnd::InStep => true,
            FileAtShareEnd::Edited { block, .. } => line_candidates(state)
                .iter()
                .any(|(doc, line, _)| *doc == self.page && line == block),
            FileAtShareEnd::Pasted { foreign, cut } => {
                pastes(state, &self.page).contains(&(foreign.clone(), *cut))
            }
        };
        check(
            shared_pages(state).contains(&self.page) && file_ok,
            Reason::PreconditionFailed,
        )
    }

    fn apply_to_ref(&self, state: &mut ReferenceState) {
        let mut copy = copy_of(state, &self.page);
        match &self.file {
            FileAtShareEnd::InStep => {}
            FileAtShareEnd::Edited {
                block,
                disk_text,
                text,
                when,
            } => {
                ExternalLineEdit {
                    doc: self.page.clone(),
                    edit: ExternalFileEdit::EditLine {
                        block: block.clone(),
                        disk_text: disk_text.clone(),
                        text: text.clone(),
                    },
                }
                .apply_to_ref(state);
                if matches!(when, EditAtShareEnd::Seen | EditAtShareEnd::Unseen) {
                    for (id, texts) in copy_of(state, &self.page) {
                        copy.entry(id).or_default().extend(texts);
                    }
                }
            }
            FileAtShareEnd::Pasted { foreign, cut: true } => {
                move_in_ref(state, foreign, &self.page, &Placement::First);
            }
            FileAtShareEnd::Pasted {
                foreign,
                cut: false,
            } => state.paste_copy(foreign, &self.page),
        }
        state.note_share_ended(&self.page, copy);
    }
}

crate::cap_transition! {
    UnsharePage: SutTwoInstance,
    |me, _state, sut| {
        sut.unshare_on_owner(&me.page, &me.file).await;
    }
}

#[cfg(feature = "otel-testing")]
impl crate::pbt::transition_budgets::SqlBudget for UnsharePage {
    fn expected_sql<R: holon_pbt_core::capabilities::RefSqlCardinality>(
        &self,
        state: &R,
    ) -> ExpectedSql {
        // The end re-projects the page into the owner's SQL, as `SharePage`
        // does.
        ExpectedSql {
            reads: holon_pbt_core::budget::cdc_drain_floor(state.document_count()) + 60,
            writes: 6,
            ddl: 0,
            tolerance: 64,
        }
    }
}
