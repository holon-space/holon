//! `inv-copies-stay-on-disk` — a heading and its pasted copy both stay on disk.
//!
//! @pbt oracle model-equivalence — for every pair the model has, the file of
//!   the original holds it with the model's text, and the file of the copy
//!   holds the copy under its own id with the model's text and not the id of
//!   the original
//! @pbt covers move-block-between-files — both headings of a paste, with later
//!   edits and deletions of either
//! @pbt slips-if-removed an id that stands in two files, or a copy that a
//!   later write-back drops

use holon_pbt_core::capabilities::RefBlockTree;
use holon_pbt_core::capabilities::RefCopies;
use holon_pbt_core::capabilities::SutEditorSaves;
use holon_pbt_core::invariant::Invariant;
use holon_pbt_core::invariant::InvariantId;
use holon_pbt_core::invariant::InvariantResult;

pub struct InvCopiesStayOnDisk;

impl InvCopiesStayOnDisk {
    pub const ID: InvariantId = InvariantId("inv-copies-stay-on-disk");
}

#[allow(async_fn_in_trait)]
impl<R, S> Invariant<R, S> for InvCopiesStayOnDisk
where
    R: RefCopies + RefBlockTree,
    S: SutEditorSaves,
{
    fn id(&self) -> InvariantId {
        Self::ID
    }

    async fn check(&self, reference: &R, sut: &S) -> InvariantResult {
        use holon_orgmode::subtree::cut_subtree;

        let mut failures = Vec::new();
        for pair in reference.model_copies() {
            let target = sut.on_disk(&pair.copy_doc).await.unwrap_or_default();
            let mut lines = vec![(&pair.copy_file, target.clone(), &pair.copy_bare)];
            if let Some((file, doc)) = &pair.source {
                let source = sut.on_disk(doc).await.unwrap_or_default();
                lines.push((file, source, &pair.block_bare));
            }
            for (file, disk, bare) in lines {
                let content = reference
                    .block_content(&holon_api::EntityUri::block(bare))
                    .unwrap_or_else(|| panic!("the model's block {bare} has no content"))
                    .to_string();
                match cut_subtree(&disk, bare) {
                    Some((_, section))
                        if section.contains(content.lines().next().unwrap_or("")) => {}
                    found => failures.push(format!(
                        "{file} does not hold {bare} with the text {content:?}: {found:?}"
                    )),
                }
            }
            let original_is_there = pair
                .source
                .as_ref()
                .is_some_and(|(_, doc)| *doc == pair.copy_doc);
            if !original_is_there && cut_subtree(&target, &pair.block_bare).is_some() {
                failures.push(format!(
                    "{} still has the id {} of the original",
                    pair.copy_file, pair.block_bare
                ));
            }
        }
        if failures.is_empty() {
            InvariantResult::Ok
        } else {
            InvariantResult::Fail(failures.join("\n"))
        }
    }
}
