//! Block-tree fragments of the PBT reference model: layout classification and
//! the canonical block map. Extracted from `reference_state.rs`.
//!
//! @pbt kind ref
//! @pbt covers sibling-order-contract — `children_of` is the encoding-free
//!   child-id contract crossing to the SUT (no `sort_key`/`sequence` strings).
//!   FIDELITY: `sorted_children_of` orders by (sequence, id); those sequences
//!   are stamped by `assign_reference_sequences_canonical`, whose ordering is a
//!   hand-mirror of the org re-emission order — see the sibling-order finding.
//! @pbt covers determinism — `BTreeMap` (not `HashMap`) is load-bearing: the
//!   canonicalizer derives sequence numbers from iteration order.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;

use holon_api::ContentType;
use holon_api::block::Block;
use holon_api::entity_uri::EntityUri;

/// Typed classification of layout block IDs in index.org.
///
/// Layout blocks are split into three categories with different mutation rules:
/// - **headline_ids**: The text headline blocks that parent query/render
///   sources. These can have content, task_state, priority, tags mutated.
/// - **query_source_ids**: PRQL/GQL/SQL source blocks. These are truly
///   immutable because changing them would break `initial_widget()`.
/// - **render_source_ids**: Render DSL source blocks. These can have their
///   content changed to any valid render expression.
#[derive(Debug, Clone, Default)]
pub struct LayoutBlockInfo {
    pub headline_ids: HashSet<EntityUri>,
    pub query_source_ids: HashSet<EntityUri>,
    pub render_source_ids: HashSet<EntityUri>,
}

impl LayoutBlockInfo {
    /// Returns true if the block is part of the layout at all.
    pub fn contains(&self, id: &EntityUri) -> bool {
        self.headline_ids.contains(id)
            || self.query_source_ids.contains(id)
            || self.render_source_ids.contains(id)
    }

    /// Returns true if the block must never be mutated (query sources only).
    pub fn is_immutable(&self, id: &EntityUri) -> bool {
        self.query_source_ids.contains(id)
    }

    /// Returns true if the block is focusable — i.e. it has an EditableText
    /// node. Source blocks (query/render) are NOT focusable. Headline
    /// blocks (parents of source blocks) ARE focusable in the current
    /// reference model because the PBT uses them as navigation targets;
    /// marking them non-focusable would break ClickBlock generation
    /// entirely (see note in the editable transition generation).
    pub fn is_focusable(&self, id: &EntityUri) -> bool {
        !self.query_source_ids.contains(id) && !self.render_source_ids.contains(id)
    }

    /// Remove a block from all sets.
    pub fn remove(&mut self, id: &EntityUri) {
        self.headline_ids.remove(id);
        self.query_source_ids.remove(id);
        self.render_source_ids.remove(id);
    }
}

/// Block-related state that is affected by undo/redo operations.
/// Extracted so snapshots can be taken via `.clone()` before UI mutations.
#[derive(Debug, Clone)]
pub struct BlockState {
    /// Canonical block state (using production Block struct).
    ///
    /// `BTreeMap` (not `HashMap`) so iteration order is deterministic across
    /// process instantiations. The PBT canonicalizer (`apply_mutation`,
    /// `recanon_and_rebuild`) builds a `Vec<Block>` from these values and the
    /// resulting sequence numbers depend on iteration order — `HashMap`'s
    /// random seed made the same proptest seed produce different reference
    /// states across runs.
    pub blocks: BTreeMap<EntityUri, Block>,

    /// Mapping of block_id → doc_uri (persists even after blocks are deleted).
    /// `BTreeMap` for the same determinism reason as `blocks`.
    pub block_documents: BTreeMap<EntityUri, EntityUri>,

    /// Blocks re-homed into Holon's own storage: still ORDINARY content the
    /// store holds and every block oracle compares, but no longer written to
    /// any org file.
    ///
    /// This is deliberately NOT the `block_documents[id] = no_parent` seed
    /// spelling. A seed block is subtracted from BOTH sides of every
    /// `blocks-match-ref` arm, so spelling "off disk" that way would stop the
    /// block's existence, content, parent and sort_key being compared at all —
    /// the keystone would stay green if the row were corrupted or dropped.
    /// Three states, and only the middle one is new:
    ///   in `block_documents` under a real doc → on disk, compared
    ///   in `native_homed`                     → off disk, still compared
    ///   `block_documents[id]` = the sentinel  → seed scaffolding, compared by
    ///                                           nothing (pre-existing)
    pub native_homed: std::collections::BTreeSet<EntityUri>,

    /// Blocks without a task state whose typed text passed through a keyword
    /// (`TODO` on the way to `TODOLIST`). The store writes per key or for
    /// several keys at once, so it holds an empty task state there or none.
    pub typed_through_keyword: std::collections::BTreeSet<EntityUri>,

    /// ID counter for generating unique block IDs
    pub next_id: usize,
}

impl BlockState {
    /// A block that ends a transition as a task is one the user can see, so
    /// from here on the loss of its state is compared exactly.
    pub fn settle_typed_through_keyword(&mut self) {
        let blocks = &self.blocks;
        self.typed_through_keyword.retain(|id| {
            blocks
                .get(id)
                .and_then(|b| b.properties.get("task_state"))
                .and_then(|v| v.as_string())
                == Some("")
        });
    }

    /// Whether no org file carries this block.
    ///
    /// DERIVED ANCESTRALLY, because that is how production decides it: a block
    /// is written to a file only if some ancestor is a page that owns one, so
    /// re-homing a block takes its whole subtree off disk with it. Modelling
    /// off-disk-ness as a per-block flag instead would need every create,
    /// split and move to propagate it — and the one that forgot would put a
    /// child back on disk in a file whose tree no longer contains it.
    pub fn is_off_disk(&self, id: &EntityUri) -> bool {
        let mut cursor = id.clone();
        // The block count bounds an acyclic walk; `inv-no-parent-cycles` owns
        // the cyclic case, so stopping is enough here.
        for _ in 0..=self.blocks.len() {
            if self.native_homed.contains(&cursor) {
                return true;
            }
            let Some(block) = self.blocks.get(&cursor) else {
                return false;
            };
            if block.parent_id == cursor {
                return false;
            }
            cursor = block.parent_id.clone();
        }
        false
    }

    /// Return a clone with every block's `id`/`parent_id` and the
    /// `block_documents` keys remapped through `map` (synthetic doc URI →
    /// real SUT UUID). URIs absent from `map` (i.e. all content-block IDs,
    /// which the ref and SUT already share) pass through unchanged.
    ///
    /// Instead of every invariant translating IDs at each comparison point,
    /// the reference model is mapped *once* into the SUT's ID space so
    /// capability-bound invariant bodies can compare directly. Only doc URIs
    /// differ, and only block `id`/`parent_id` + `block_documents` keys carry
    /// them, so this resolves exactly `block.id`, `block.parent_id`, and the
    /// `block_documents` keys.
    pub fn remapped_doc_uris(&self, map: &BTreeMap<EntityUri, EntityUri>) -> BlockState {
        let resolve = |u: &EntityUri| map.get(u).cloned().unwrap_or_else(|| u.clone());
        let blocks = self
            .blocks
            .values()
            .map(|b| {
                let mut b = b.clone();
                b.id = resolve(&b.id);
                b.parent_id = resolve(&b.parent_id);
                // Every edge field of block-id references is remapped too:
                // an edge pointing at a minted (split-reconciled) block would
                // otherwise keep the synthetic id and diverge spuriously in
                // `inv-blocks-match-ref/matview`. `targets_mut` yields exactly
                // the block-referencing fields, so a new one is covered here on
                // the day it is declared.
                for field in holon_api::EdgeField::ALL {
                    if let Some(targets) = field.targets_mut(&mut b) {
                        for t in targets.iter_mut() {
                            *t = resolve(t);
                        }
                    }
                }
                (b.id.clone(), b)
            })
            .collect();
        let block_documents = self
            .block_documents
            .iter()
            .map(|(id, doc)| (resolve(id), doc.clone()))
            .collect();
        BlockState {
            blocks,
            block_documents,
            native_homed: self.native_homed.iter().map(&resolve).collect(),
            typed_through_keyword: self.typed_through_keyword.iter().map(&resolve).collect(),
            next_id: self.next_id,
        }
    }

    /// The top-level page (a vault-root file's document, e.g. "index") at the
    /// position `title` names: its title has `title`'s
    /// [`holon_api::PageTitleKey`], as production's `page_at_position`.
    pub fn doc_uri_by_name(&self, title: &str) -> Option<EntityUri> {
        let key = holon_api::PageTitleKey::of(title);
        let mut hits = self.blocks.values().filter(|b| {
            b.is_page()
                && (b.parent_id.is_no_parent() || b.parent_id.is_sentinel())
                && holon_api::PageTitleKey::of(&b.title()) == key
        });
        let hit = hits.next().map(|b| b.id.clone());
        if let Some(second) = hits.next() {
            panic!(
                "reference holds two top-level pages at the position of {title:?}: {hit:?} and \
                 {} ({:?})",
                second.id,
                second.title()
            );
        }
        hit
    }

    /// Get IDs of text blocks only (not source blocks).
    pub fn text_block_ids(&self) -> Vec<EntityUri> {
        self.blocks
            .iter()
            .filter(|(_, b)| b.content_type == ContentType::Text)
            .map(|(id, _)| id.clone())
            .collect()
    }

    // ── Block hierarchy query helpers ──────────────────────────────────

    /// Children of parent sorted by sequence then ID (matching canonical
    /// ordering).
    pub fn sorted_children_of(&self, parent_id: &EntityUri) -> Vec<&Block> {
        use holon_orgmode::models::OrgBlockExt;
        let mut children: Vec<&Block> = self
            .blocks
            .values()
            .filter(|b| b.parent_id == *parent_id)
            .collect();
        children.sort_by_cached_key(|b| {
            let b: &Block = b;
            (b.sequence(), &b.id)
        });
        children
    }

    /// Predicted ordered child ids of `parent_id`. Mirrors what
    /// `BlockOrdering::children(parent_id)` should return on the live
    /// side. The encoding-free child-id list is the contract — both
    /// sides produce a `Vec<EntityUri>`, no `sort_key` / `sequence`
    /// strings cross the boundary.
    pub fn children_of(&self, parent_id: &EntityUri) -> Vec<EntityUri> {
        self.sorted_children_of(parent_id)
            .into_iter()
            .map(|b| b.id.clone())
            .collect()
    }

    /// Previous sibling of block_id (same parent, immediately before in
    /// sequence order).
    pub fn previous_sibling(&self, block_id: &EntityUri) -> Option<EntityUri> {
        let block = self.blocks.get(block_id)?;
        let children = self.sorted_children_of(&block.parent_id);
        let idx = children.iter().position(|b| b.id == *block_id)?;
        if idx > 0 {
            Some(children[idx - 1].id.clone())
        } else {
            None
        }
    }

    /// Next sibling of block_id (same parent, immediately after in sequence
    /// order).
    pub fn next_sibling(&self, block_id: &EntityUri) -> Option<EntityUri> {
        let block = self.blocks.get(block_id)?;
        let children = self.sorted_children_of(&block.parent_id);
        let idx = children.iter().position(|b| b.id == *block_id)?;
        children.get(idx + 1).map(|b| b.id.clone())
    }

    /// Grandparent of block_id (parent's parent). None if at root level.
    pub fn grandparent(&self, block_id: &EntityUri) -> Option<EntityUri> {
        let block = self.blocks.get(block_id)?;
        let parent = self.blocks.get(&block.parent_id)?;
        if parent.parent_id.is_no_parent() || parent.parent_id.is_sentinel() {
            None
        } else {
            Some(parent.parent_id.clone())
        }
    }

    /// Check if `block_id` is a descendant of any block in `roots` (or is
    /// itself in `roots`).
    pub fn is_descendant_of_any(
        &self,
        block_id: &EntityUri,
        roots: &std::collections::BTreeSet<EntityUri>,
    ) -> bool {
        if roots.contains(block_id) {
            return true;
        }
        // Walk up parent chain
        let mut current = block_id.clone();
        for _ in 0..50 {
            if let Some(block) = self.blocks.get(&current) {
                if roots.contains(&block.parent_id) {
                    return true;
                }
                if block.parent_id.is_no_parent() || block.parent_id.is_sentinel() {
                    return false;
                }
                current = block.parent_id.clone();
            } else {
                return false;
            }
        }
        false
    }

    /// Every parent's children, for a caller that walks many subtrees of one
    /// state: `subtree_ids` scans every block per member.
    pub fn children_index(&self) -> HashMap<&EntityUri, Vec<&EntityUri>> {
        let mut index: HashMap<&EntityUri, Vec<&EntityUri>> = HashMap::new();
        for block in self.blocks.values() {
            index.entry(&block.parent_id).or_default().push(&block.id);
        }
        index
    }

    /// `subtree_ids`, read from a `children_index` of this state.
    pub fn subtree_ids_in(
        index: &HashMap<&EntityUri, Vec<&EntityUri>>,
        id: &EntityUri,
    ) -> Vec<EntityUri> {
        let mut out = vec![id.clone()];
        let mut i = 0;
        while i < out.len() {
            if let Some(children) = index.get(&out[i]) {
                out.extend(children.iter().map(|&child| child.clone()));
            }
            i += 1;
        }
        out
    }

    /// `id` and every block below it.
    pub fn subtree_ids(&self, id: &EntityUri) -> Vec<EntityUri> {
        let mut out = vec![id.clone()];
        let mut i = 0;
        while i < out.len() {
            let parent = out[i].clone();
            out.extend(
                self.blocks
                    .values()
                    .filter(|b| b.parent_id == parent)
                    .map(|b| b.id.clone()),
            );
            i += 1;
        }
        out
    }

    /// Re-parent `id` (with its subtree) under the page `target_doc` at
    /// `placement`, and record the subtree as that document's. A no-op when
    /// this state does not hold `id`, which is how an undo snapshot taken
    /// before the block existed stays untouched.
    pub fn move_subtree_to_document(
        &mut self,
        id: &EntityUri,
        target_doc: &EntityUri,
        placement: &Placement,
    ) {
        use holon_orgmode::models::OrgBlockExt;
        if !self.blocks.contains_key(id) {
            return;
        }
        let siblings: Vec<EntityUri> = self
            .blocks
            .values()
            .filter(|b| b.parent_id == *target_doc && b.id != *id)
            .map(|b| b.id.clone())
            .collect();
        let first = siblings
            .iter()
            .map(|s| self.blocks[s].sequence())
            .min()
            .map_or(0, |s| s - 1);
        let sequence = match placement {
            Placement::First => first,
            Placement::LastInFile(file_members) => {
                let file_tail = siblings
                    .iter()
                    .filter(|s| file_members.contains(*s))
                    .map(|s| self.blocks[s].sequence())
                    .max();
                match file_tail {
                    None => first,
                    Some(tail) => {
                        for s in &siblings {
                            let sibling = self.blocks.get_mut(s).expect("collected above");
                            if sibling.sequence() > tail {
                                sibling.set_sequence(sibling.sequence() + 1);
                            }
                        }
                        tail + 1
                    }
                }
            }
        };
        let block = self.blocks.get_mut(id).expect("presence checked above");
        block.parent_id = target_doc.clone();
        block.set_sequence(sequence);
        for moved in self.subtree_ids(id) {
            self.block_documents.insert(moved, target_doc.clone());
        }
        let mut blocks: Vec<Block> = self.blocks.values().cloned().collect();
        crate::assign_reference_sequences_canonical(&mut blocks);
        self.blocks = blocks.into_iter().map(|b| (b.id.clone(), b)).collect();
    }

    /// Depth-first collection of text-block descendants of `parent_id`, in
    /// canonical child order, recording each visited block's parent (skipping
    /// the synthetic `no_parent` root). Backs `build_reference_navigator`'s
    /// tree/outline navigator construction.
    pub fn collect_dfs_order(
        &self,
        parent_id: &EntityUri,
        dfs_order: &mut Vec<EntityUri>,
        parent_map: &mut std::collections::HashMap<EntityUri, EntityUri>,
    ) {
        let children = self.sorted_children_of(parent_id);
        for child in children {
            if child.content_type != ContentType::Text {
                continue;
            }
            dfs_order.push(child.id.clone());
            if parent_id != &EntityUri::no_parent() {
                parent_map.insert(child.id.clone(), parent_id.clone());
            }
            self.collect_dfs_order(&child.id, dfs_order, parent_map);
        }
    }
}

/// Where a moved subtree lands among its new siblings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Placement {
    First,
    /// After the last of the given children, which the caller derived as
    /// "in the target's own file" (`RefDocuments::file_home_of`), before the
    /// child pages that have files of their own: the ingest places a heading
    /// after its predecessor in the file (`BlockDelta::Upsert::prev`).
    LastInFile(HashSet<EntityUri>),
}
