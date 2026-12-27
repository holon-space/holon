//! `RefConditions` — what the model expects the app to be disclosing.

use std::collections::BTreeSet;

use holon_api::EntityUri;
use holon_pbt_core::capabilities::ExpectedDisclosure;
use holon_pbt_core::capabilities::RefConditions;

use crate::pbt::reference_state::ReferenceState;

impl RefConditions for ReferenceState {
    fn history_step_refused(&self) -> bool {
        self.action.history_step_refused
    }

    fn expected_conditions(&self) -> Vec<ExpectedDisclosure> {
        self.conditions
            .expected()
            .iter()
            .map(|c| ExpectedDisclosure {
                subject_name: c.subject_name.clone(),
                kind: c.kind,
                files: c.files.clone(),
                count: c.count,
                message: c.message.clone(),
            })
            .collect()
    }

    /// A stalled write-back is disclosed while its churn lasts and must be
    /// gone once no file churns: the model judges the kind only then, and
    /// expects none of it.
    fn governed_condition_kinds(&self) -> BTreeSet<&'static str> {
        let mut governed = self.conditions.governed().clone();
        governed.extend(crate::pbt::copies_model::KINDS_OF_A_LINE_IN_TWO_FILES);
        // A pasted copy is told in no notice; another step's own notice may
        // stand.
        if !self.files.copies.is_empty() {
            governed.extend(
                holon_conditions::FileSyncKind::ALL
                    .iter()
                    .filter(|kind| !self.files.told_by_right.contains(*kind))
                    .map(|kind| kind.name()),
            );
        }
        if self.files.write_fault_ran && !self.files.write_fault_armed() {
            governed.insert(holon_conditions::ConditionKind::WRITEBACK_DEGRADED);
        }
        governed
    }
}

impl holon_pbt_core::capabilities::RefCopies for ReferenceState {
    fn model_copies(&self) -> Vec<holon_pbt_core::capabilities::ModelCopy> {
        ReferenceState::model_copies(self)
    }

    fn write_held(&self) -> holon_pbt_core::capabilities::WriteHeld {
        let docs: BTreeSet<&EntityUri> = self
            .files
            .held_docs()
            .chain(self.files.refused_docs())
            .collect();
        holon_pbt_core::capabilities::WriteHeld {
            files: docs
                .iter()
                .map(|doc| crate::pbt::copies_model::file_name_of(self, doc))
                .collect(),
            blocks: self
                .domain
                .block_state
                .blocks
                .keys()
                .filter(|id| self.homed_in(id, &docs))
                .cloned()
                .collect(),
        }
    }

    fn crash_restore_copies(&self) -> std::collections::BTreeMap<String, Vec<Vec<String>>> {
        self.files.crash_restore_copies.clone()
    }
}

impl ReferenceState {
    /// The blocks the file of `doc` homes, its page included.
    pub fn doc_rows(&self, doc: &EntityUri) -> Vec<holon_api::block::Block> {
        let docs = BTreeSet::from([doc]);
        self.domain
            .block_state
            .blocks
            .values()
            .filter(|b| self.homed_in(&b.id, &docs))
            .cloned()
            .collect()
    }

    /// Whether block `id` lives in the file of one of `docs`. A page has a
    /// file of its own.
    pub fn homed_in(&self, id: &EntityUri, docs: &BTreeSet<&EntityUri>) -> bool {
        let mut at = id;
        loop {
            if docs.contains(at) {
                return true;
            }
            match self.domain.block_state.blocks.get(at) {
                Some(block) if !block.is_page() => at = &block.parent_id,
                _ => return false,
            }
        }
    }
}

impl holon_pbt_core::capabilities::RefCrashHistory for ReferenceState {
    fn expected_crash_history(&self) -> Vec<holon_pbt_core::capabilities::ShownCrash> {
        self.conditions
            .crash_history()
            .into_iter()
            .map(|(kept, panic)| holon_pbt_core::capabilities::ShownCrash {
                kept: kept.label().to_string(),
                location: panic.location,
                message: panic.message,
            })
            .collect()
    }
}
