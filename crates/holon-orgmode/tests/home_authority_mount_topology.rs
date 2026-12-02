//! The write-back authority answers ONE tree: the rows' tree.
//!
//! `home_by` pairs `locate(x).parent` with `children_of(parent)`, so the two
//! must agree: `x` is listed under `P` exactly when its row names `P`. The
//! ordering seam answers a block-share mount in its own tree (the shared root
//! sits in the mount's place, the mount lists the root's children), while the
//! rows hang the root under the mount row. This PBT draws block shares of every
//! page shape and checks the authority's answers against the rows.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use holon_api::block::Block;
use holon_api::entity_uri::EntityUri;
use holon_api::live_data::home_by::HomeAuthority;
use holon_api::share_props::SHARE_ROLE_MOUNT;
use holon_api::share_props::SHARE_ROLE_PROPERTY;
use holon_api::share_props::SHARED_TREE_ID_PROPERTY;
use holon_core::block_ordering::BlockOrdering;
use holon_core::traits::Result as OrderingResult;
use holon_filesystem::BlockReader;
use holon_orgmode::home_authority::BlockHomeAuthority;
use holon_orgmode::home_authority::HomeBurstMemo;
use proptest::prelude::*;

const STID: &str = "stid-1";

#[derive(Clone, Debug)]
struct Case {
    /// Siblings of the shared root before and after it.
    before: usize,
    after: usize,
    /// The shared root hangs under a block of the page, not the page.
    under_block: bool,
    /// The root is shared (a block share); else the same tree unshared.
    shared: bool,
    /// Levels below the shared root; 0 shares a leaf.
    depth: usize,
    fan: usize,
}

fn any_case() -> impl Strategy<Value = Case> {
    (
        0..=2usize,
        0..=2usize,
        any::<bool>(),
        any::<bool>(),
        0..=2usize,
        1..=2usize,
    )
        .prop_map(|(before, after, under_block, shared, depth, fan)| Case {
            before,
            after,
            under_block,
            shared,
            depth,
            fan,
        })
}

fn static_cases() -> Vec<Case> {
    let spike = Case {
        before: 0,
        after: 0,
        under_block: false,
        shared: true,
        depth: 1,
        fan: 2,
    };
    let leaf = Case {
        depth: 0,
        ..spike.clone()
    };
    vec![spike, leaf]
}

/// The two trees a store holds after a block share: the rows (SQL) and the
/// ordering seam's (Loro).
struct Vault {
    rows: BTreeMap<EntityUri, Block>,
    /// Every parent's children as the rows name them, in document order.
    row_children: BTreeMap<EntityUri, Vec<EntityUri>>,
    loro_children: BTreeMap<EntityUri, Vec<EntityUri>>,
    page: EntityUri,
    root: EntityUri,
}

impl Vault {
    fn build(case: &Case) -> Self {
        let sentinel = EntityUri::no_parent();
        let page = EntityUri::block("page");
        let root = EntityUri::block("root");
        let mount = EntityUri::block("mount");
        let mut v = Vault {
            rows: BTreeMap::new(),
            row_children: BTreeMap::new(),
            loro_children: BTreeMap::new(),
            page: page.clone(),
            root: root.clone(),
        };
        v.rows.insert(
            sentinel.clone(),
            Block::new_text(sentinel.clone(), sentinel.clone(), ""),
        );
        let mut page_row = Block::new_text(page.clone(), sentinel.clone(), "page");
        page_row.set_page(true);
        v.put(page_row, true);

        let anchor = if case.under_block {
            let anchor = EntityUri::block("anchor");
            v.put(
                Block::new_text(anchor.clone(), page.clone(), "anchor"),
                true,
            );
            anchor
        } else {
            page.clone()
        };
        for i in 0..case.before {
            let id = EntityUri::block(&format!("before-{i}"));
            v.put(Block::new_text(id, anchor.clone(), "before"), true);
        }
        if case.shared {
            let mut m = Block::new_text(mount.clone(), anchor.clone(), "Shared tree");
            m.set_page(true);
            m.set_property(SHARE_ROLE_PROPERTY, SHARE_ROLE_MOUNT);
            m.set_property(SHARED_TREE_ID_PROPERTY, STID);
            v.put(m, false);
            v.put(Block::new_text(root.clone(), mount.clone(), "root"), false);
            v.loro_children
                .entry(anchor.clone())
                .or_default()
                .push(root.clone());
        } else {
            v.put(Block::new_text(root.clone(), anchor.clone(), "root"), true);
        }
        for i in 0..case.after {
            let id = EntityUri::block(&format!("after-{i}"));
            v.put(Block::new_text(id, anchor.clone(), "after"), true);
        }
        let mut frontier = vec![root.clone()];
        for level in 0..case.depth {
            let mut next = Vec::new();
            for parent in frontier {
                for f in 0..case.fan {
                    let id = EntityUri::block(&format!("{}-{level}-{f}", parent.id()));
                    v.put(Block::new_text(id.clone(), parent.clone(), "kid"), true);
                    next.push(id);
                }
            }
            frontier = next;
        }
        if case.shared {
            let kids = v.loro_children.get(&root).cloned().unwrap_or_default();
            v.loro_children.insert(mount, kids);
        }
        v
    }

    /// Store `block` as a row; `in_loro` also lists it under its parent in the
    /// ordering seam's tree.
    fn put(&mut self, block: Block, in_loro: bool) {
        let (id, parent) = (block.id.clone(), block.parent_id.clone());
        self.row_children
            .entry(parent.clone())
            .or_default()
            .push(id.clone());
        if in_loro {
            self.loro_children
                .entry(parent)
                .or_default()
                .push(id.clone());
        }
        self.rows.insert(id, block);
    }
}

struct Reader(Arc<Vault>);

#[async_trait]
impl BlockReader for Reader {
    async fn get_blocks(&self, _: &EntityUri) -> anyhow::Result<Vec<Block>> {
        unimplemented!("not read by the authority")
    }

    async fn doc_block_topology(
        &self,
        _: &EntityUri,
    ) -> anyhow::Result<Vec<(EntityUri, EntityUri)>> {
        unimplemented!("not read by the authority")
    }

    async fn get_block_authoritative(&self, id: &EntityUri) -> anyhow::Result<Option<Block>> {
        Ok(self.0.rows.get(id).cloned())
    }

    async fn iter_documents_with_blocks(&self) -> anyhow::Result<Vec<(EntityUri, Vec<Block>)>> {
        unimplemented!("not read by the authority")
    }
}

/// The ordering seam over the Loro tree; `unloaded` answers the mount like a
/// share whose document is not loaded.
struct Ordering {
    vault: Arc<Vault>,
    unloaded: bool,
}

#[async_trait]
impl BlockOrdering for Ordering {
    async fn place(
        &self,
        _: &EntityUri,
        _: &EntityUri,
        _: Option<&EntityUri>,
    ) -> OrderingResult<()> {
        unimplemented!("the fold writes nothing")
    }

    async fn prev_sibling(&self, _: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        unimplemented!("the authority derives prev from children")
    }

    async fn next_sibling(&self, _: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        unimplemented!("not exercised")
    }

    async fn first_child(&self, _: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        unimplemented!("not exercised")
    }

    async fn last_child(&self, _: &EntityUri) -> OrderingResult<Option<EntityUri>> {
        unimplemented!("not exercised")
    }

    async fn children(&self, parent_id: &EntityUri) -> OrderingResult<Vec<EntityUri>> {
        if self.unloaded && parent_id.id() == "mount" {
            return Err(format!("shared tree {STID} is not loaded").into());
        }
        Ok(self
            .vault
            .loro_children
            .get(parent_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn update_in_tree(&self, _: holon_api::StorageEntity) -> OrderingResult<()> {
        unimplemented!("the fold writes nothing")
    }

    async fn delete_in_tree(&self, _: holon_api::StorageEntity) -> OrderingResult<()> {
        unimplemented!("the fold writes nothing")
    }
}

fn authority(vault: &Arc<Vault>, unloaded: bool) -> BlockHomeAuthority {
    BlockHomeAuthority::new(
        Arc::new(Reader(vault.clone())),
        Arc::new(Ordering {
            vault: vault.clone(),
            unloaded,
        }),
    )
}

async fn run(case: &Case) -> Result<(), String> {
    let vault = Arc::new(Vault::build(case));
    let auth = authority(&vault, false);
    let mut memo = HomeBurstMemo::default();

    for (id, row) in &vault.rows {
        if id.is_no_parent() {
            continue;
        }
        let want = vault.row_children.get(id).cloned().unwrap_or_default();
        let got = auth
            .children_of(Some(id.as_str()), &mut memo)
            .await
            .map_err(|e| format!("children_of({id}): {e:#}"))?;
        let want: Vec<String> = want.iter().map(|u| u.as_str().to_string()).collect();
        if got != want {
            return Err(format!(
                "children_of({id}) = {got:?}, the rows name {want:?}"
            ));
        }
        let placed = auth
            .locate(id.as_str(), &mut memo)
            .await
            .map_err(|e| format!("locate({id}): {e:#}"))?
            .ok_or_else(|| format!("locate({id}): no placement"))?;
        if placed.parent.as_deref() != Some(row.parent_id.as_str()) && !row.parent_id.is_no_parent()
        {
            return Err(format!("locate({id}).parent = {:?}", placed.parent));
        }
    }

    let mut subtree = auth
        .subtree_of(vault.page.as_str(), &mut memo)
        .await
        .map_err(|e| format!("subtree_of(page): {e:#}"))?;
    subtree.sort();
    let mut rows: Vec<String> = vault
        .rows
        .keys()
        .filter(|k| !k.is_no_parent() && **k != vault.page)
        .map(|k| k.as_str().to_string())
        .collect();
    rows.sort();
    if subtree != rows {
        return Err(format!("subtree_of(page) = {subtree:?}, rows {rows:?}"));
    }

    let prev = auth
        .prev_sibling(vault.root.as_str(), &mut memo)
        .await
        .map_err(|e| format!("prev_sibling(root): {e:#}"))?;
    let want_prev = if case.shared || case.before == 0 {
        None
    } else {
        Some(format!("block:before-{}", case.before - 1))
    };
    if prev != want_prev {
        return Err(format!("prev_sibling(root) = {prev:?}, want {want_prev:?}"));
    }
    Ok(())
}

fn check(case: &Case) -> Result<(), String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(run(case))
        .map_err(|e| format!("{case:?}: {e}"))
}

#[test]
fn home_authority_answers_the_rows_tree_at_mounts() {
    let failed: Vec<String> = static_cases()
        .iter()
        .filter_map(|c| check(c).err())
        .collect();
    assert!(
        failed.is_empty(),
        "static cases failed:\n{}",
        failed.join("\n")
    );
    proptest!(ProptestConfig::with_cases(64), |(case in any_case())| {
        check(&case).map_err(TestCaseError::fail)?;
    });
}

/// Example-based: one error path with one input (a mount whose share is not
/// loaded); the message must name the mount and its file.
#[test]
fn an_unloaded_share_names_the_mount_and_its_file() {
    let vault = Arc::new(Vault::build(&static_cases()[0]));
    let auth = authority(&vault, true);
    let err = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime")
        .block_on(auth.children_of(Some("block:mount"), &mut HomeBurstMemo::default()))
        .expect_err("an unloaded share must fail loud");
    let msg = format!("{err:#}");
    assert!(msg.contains("block:mount"), "{msg}");
    assert!(msg.contains(&format!("Shared tree ({STID}).org")), "{msg}");
}
