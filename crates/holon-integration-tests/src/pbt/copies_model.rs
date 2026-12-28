//! The reference model of a heading that an external editor pasted, with its
//! `:ID:`, into a second file.
//!
//! A pasted heading whose original stays where it is becomes a heading of its
//! own: Holon writes a new id for each of its lines into the file, and says
//! nothing. From then on the two are separate; the model keeps the pairs only
//! to draw steps that change one of them while the other stands.
//!
//! @pbt kind ref
//! @pbt covers move-block-between-files — which line is the copy of which

use std::collections::BTreeSet;

use holon_api::EntityUri;
use holon_api::block::Block;
use holon_pbt_core::capabilities::DrawnHome;
use holon_pbt_core::capabilities::ModelCopy;
use holon_pbt_core::capabilities::RefApplyMutationMut;
use holon_pbt_core::capabilities::RefBlockTree;
use holon_pbt_core::capabilities::RefDocuments;
use holon_pbt_core::types::Mutation;

use crate::pbt::block_state::Placement;
use crate::pbt::file_adapter_state::EmptiedFile;
use crate::pbt::file_adapter_state::edited_since;
use crate::pbt::reference_state::ReferenceState;
use crate::pbt::transitions::move_block_between_files::can_be_cut;
use crate::pbt::types::apply_org_headline_tag_split;
use crate::pbt::types::drop_marks_across_title_and_body;

/// No step raises one of these: a line in two files is two lines. The model
/// governs them in every state, so one that comes is red.
pub const KINDS_OF_A_LINE_IN_TWO_FILES: [&str; 5] = [
    holon_conditions::ConditionKind::BLOCK_IN_TWO_FILES,
    holon_conditions::ConditionKind::BLOCK_EDITED_IN_TWO_FILES,
    holon_conditions::ConditionKind::DELETED_BLOCK_KEPT_IN_FILE,
    holon_conditions::ConditionKind::DELETION_UNDONE_BLOCK_IN_OTHER_FILE,
    holon_conditions::ConditionKind::DELETION_ENDED_BY_EDIT,
];

/// The start of each id that the model gives a pasted line.
const PASTED: &str = ":paste-";

/// Whether the model made `id` for a line of a pasted copy.
pub fn is_pasted_line(id: &EntityUri) -> bool {
    id.id().starts_with(PASTED)
}

/// The file name the model knows `doc` by, as a condition names it.
pub fn file_name_of(state: &ReferenceState, doc: &EntityUri) -> String {
    let name = state
        .files
        .documents
        .get(doc)
        .unwrap_or_else(|| panic!("{doc} has no file in the model"));
    std::path::Path::new(name)
        .file_name()
        .unwrap_or_else(|| panic!("{name} has no file name"))
        .to_string_lossy()
        .into_owned()
}

/// A copy that an editor can cut out of the file it was pasted into.
pub struct StandingCopy {
    pub original: EntityUri,
    /// The file an editor can cut the original out of, while there is one.
    pub source_doc: Option<EntityUri>,
    pub copy: EntityUri,
    pub copy_doc: EntityUri,
}

impl ReferenceState {
    /// The document whose file holds `id`, when a file does.
    pub fn owner_doc_of(&self, id: &EntityUri) -> Option<EntityUri> {
        match self.file_home_of(id) {
            DrawnHome::File(doc) => Some(doc),
            DrawnHome::Storeless | DrawnHome::Unmodelled => None,
        }
    }

    /// Whether an editor can cut `id` out of `doc`'s file, which then has the
    /// store's text.
    fn can_be_cut_from(&self, id: &EntityUri, doc: &EntityUri) -> bool {
        !self.files.has_write_fault(doc)
            && !self.files.refused.contains_key(doc)
            && !self.domain.block_state.is_off_disk(id)
            && can_be_cut(self, id, doc)
    }

    pub fn standing_copies(&self) -> Vec<StandingCopy> {
        let mut out = Vec::new();
        for (original, copies) in &self.files.copies {
            for (copy_doc, copy) in copies {
                if !self.can_be_cut_from(copy, copy_doc) {
                    continue;
                }
                let blocks = &self.domain.block_state.blocks;
                let source_doc = blocks
                    .contains_key(original)
                    .then(|| self.owner_doc_of(original))
                    .flatten()
                    .filter(|doc| self.can_be_cut_from(original, doc));
                out.push(StandingCopy {
                    original: original.clone(),
                    source_doc,
                    copy: copy.clone(),
                    copy_doc: copy_doc.clone(),
                });
            }
        }
        out
    }

    pub fn model_copies(&self) -> Vec<ModelCopy> {
        self.standing_copies()
            .into_iter()
            .map(|pair| ModelCopy {
                block_bare: pair.original.id().to_string(),
                source: pair.source_doc.map(|doc| {
                    let line = self.line_in_org(&pair.original);
                    (file_name_of(self, &doc), doc, line)
                }),
                copy_bare: pair.copy.id().to_string(),
                copy_line: self.line_in_org(&pair.copy),
                copy_file: file_name_of(self, &pair.copy_doc),
                copy_doc: pair.copy_doc,
            })
            .collect()
    }

    /// `id` as an org file can hold it, also when the line was there at the
    /// boot, which `org_blocks` leaves out.
    fn line_in_org(&self, id: &EntityUri) -> Block {
        let mut line = self.domain.block_state.blocks[id].clone();
        drop_marks_across_title_and_body(&mut line);
        apply_org_headline_tag_split(&mut line);
        line
    }

    /// `id` and every block below it, as a file lists them.
    fn subtree_in_file_order(&self, id: &EntityUri) -> Vec<Block> {
        let mut out = vec![self.domain.block_state.blocks[id].clone()];
        for child in self.sorted_children(id) {
            out.extend(self.subtree_in_file_order(&child));
        }
        out
    }

    /// The external editor pastes `id`'s subtree as the first heading of
    /// `target_doc`'s file, and the original stays: every pasted line gets an
    /// id of its own.
    pub fn paste_copy(&mut self, id: &EntityUri, target_doc: &EntityUri) {
        let mut pasted = self.subtree_in_file_order(id);
        let originals: Vec<EntityUri> = pasted.iter().map(|b| b.id.clone()).collect();
        // The zeros keep the order of the ids equal to the order of the lines
        // in the file, by which the harness pairs them with the real ids.
        let new_ids: Vec<EntityUri> = originals
            .iter()
            .map(|_| {
                let state = &mut self.domain.block_state;
                state.next_id += 1;
                EntityUri::block(&format!("{PASTED}{:06}", state.next_id))
            })
            .collect();
        for (at, block) in pasted.iter_mut().enumerate() {
            block.id = new_ids[at].clone();
            if at > 0 {
                let parent = originals
                    .iter()
                    .position(|original| *original == block.parent_id)
                    .expect("a line below the heading has its parent in the subtree");
                block.parent_id = new_ids[parent].clone();
            }
        }
        for (original, copy) in originals.into_iter().zip(&new_ids) {
            self.files
                .copies
                .entry(original)
                .or_default()
                .insert(target_doc.clone(), copy.clone());
        }
        self.ingest_external_write(&new_ids, |state| {
            for block in pasted {
                state
                    .domain
                    .block_state
                    .block_documents
                    .insert(block.id.clone(), target_doc.clone());
                state.files.ingest_origin_blocks.insert(block.id.clone());
                state
                    .domain
                    .block_state
                    .blocks
                    .insert(block.id.clone(), block);
            }
            state.domain.block_state.move_subtree_to_document(
                &new_ids[0],
                target_doc,
                &Placement::First,
            );
            state.rebuild_profile_tracking();
        });
    }

    /// The file of `doc` has no line left: Holon takes nothing away and asks.
    pub fn refuse_emptied_file(&mut self, doc: &EntityUri) {
        let rows = self.file_blocks(doc);
        let emptied = EmptiedFile {
            at_emptying: rows.clone(),
            read: rows,
        };
        self.files.refused.insert(doc.clone(), emptied);
        let name = file_name_of(self, doc);
        self.conditions
            .raise(name, holon_conditions::FileSyncKind::Refused.name());
    }

    /// The user answers the question about the emptied file of `doc` as they
    /// read it. Returns the blocks edited in Holon since the emptying. `None`:
    /// the store changed since the user read the question, so Holon refuses the
    /// answer, and the user reads the new question.
    pub fn answer_emptied_file(&mut self, doc: &EntityUri) -> Option<BTreeSet<EntityUri>> {
        let now = self.file_blocks(doc);
        let emptied = self
            .files
            .refused
            .get_mut(doc)
            .expect("precondition: the document is refused");
        if emptied.read != now {
            emptied.read = now;
            self.files.answer_met_an_edit = false;
            return None;
        }
        let at_emptying = std::mem::take(&mut emptied.at_emptying);
        self.files.refused.remove(doc);
        self.files.answer_met_an_edit = at_emptying.iter().any(|was| {
            now.iter()
                .any(|is| !is.is_page() && is.id == was.id && is.content != was.content)
        });
        let name = file_name_of(self, doc);
        self.conditions
            .clear(&name, holon_conditions::FileSyncKind::Refused.name());
        self.files
            .told_by_right
            .insert(holon_conditions::FileSyncKind::KeptCopy);
        Some(edited_since(at_emptying, now))
    }

    /// The external editor deletes `id`, with all below it, from its file.
    pub fn delete_section_from_file(&mut self, id: &EntityUri) {
        let section = self.domain.block_state.subtree_ids(id);
        if let Some(doc) = self.owner_doc_of(id)
            && self
                .doc_rows(&doc)
                .iter()
                .all(|row| row.is_page() || section.contains(&row.id))
        {
            self.refuse_emptied_file(&doc);
            return;
        }
        self.apply_content_mutation(&Mutation::Delete { id: id.clone() }, true);
        for line in &section {
            self.clear_focus_if_deleted(line);
        }
    }
}

fn copies_in<'a>(
    path: &std::path::Path,
    copies: &'a holon_pbt_core::capabilities::CopiesByFile,
) -> Option<&'a std::collections::BTreeSet<String>> {
    let name = path.file_name()?.to_string_lossy();
    copies.get(name.as_ref())
}

/// The org text `disk` of the file `path` without the subtrees of the copies
/// `copies` names for it. A named copy that is not there is left to
/// `inv-copies-stay-on-disk`.
pub fn without_copy_sections(
    path: &std::path::Path,
    disk: &str,
    copies: &holon_pbt_core::capabilities::CopiesByFile,
) -> String {
    let mut text = disk.to_string();
    for bare in copies_in(path, copies).into_iter().flatten() {
        if let Some((rest, _)) = holon_orgmode::subtree::cut_subtree(&text, bare) {
            text = rest;
        }
    }
    text
}

/// `blocks`, parsed from the file `path` in document order, without the
/// subtrees of the copies `copies` names for it.
pub fn without_copy_blocks(
    path: &std::path::Path,
    blocks: Vec<Block>,
    copies: &holon_pbt_core::capabilities::CopiesByFile,
) -> Vec<Block> {
    let Some(named) = copies_in(path, copies) else {
        return blocks;
    };
    let mut skipped: std::collections::HashSet<EntityUri> = std::collections::HashSet::new();
    blocks
        .into_iter()
        .filter(|block| {
            if named.contains(block.id.id()) || skipped.contains(&block.parent_id) {
                skipped.insert(block.id.clone());
                false
            } else {
                true
            }
        })
        .collect()
}
