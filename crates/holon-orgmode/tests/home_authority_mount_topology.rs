//! The write-back authority answers ONE tree: the rows' tree.
//!
//! `home_by` pairs `locate(x).parent` with `children_of(parent)`, so the two
//! must agree: `x` is listed under `P` exactly when its row names `P`. The
//! ordering seam answers the rows' tree, a block-share mount included (the
//! Loro side of that contract is checked by the boot suite's
//! share_mount_row_tree). This PBT draws block shares of every page shape and
//! checks the authority's answers against the rows.
//!
//! One burst asks for the same row and the same sibling group many times. A
//! read that goes below the burst memo is paid once per sibling, so the PBT
//! also checks that no row and no order is read twice.
//!
//! A move re-homes the whole subtree, so what it reads must grow only with the
//! subtree: one row and one order for each block in it and above it. A page is
//! the document of the blocks below it wherever it stands, so the move of a
//! page reads nothing below it. Nor does an event that moves nothing.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use futures::FutureExt as _;
use futures::StreamExt as _;
use holon_api::block::Block;
use holon_api::entity_uri::EntityUri;
use holon_api::live_data::LiveData;
use holon_api::live_data::home_by::HomeAuthority;
use holon_api::live_data::home_by::Stated;
use holon_api::share_props::SHARE_ROLE_MOUNT;
use holon_api::share_props::SHARE_ROLE_PROPERTY;
use holon_api::share_props::SHARED_TREE_ID_PROPERTY;
use holon_core::block_ordering::BlockOrdering;
use holon_core::traits::Result as OrderingResult;
use holon_filesystem::BlockReader;
use holon_filesystem::MemoSeam;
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
        0..=4usize,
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

/// The rows a store holds after a block share.
struct Vault {
    rows: BTreeMap<EntityUri, Block>,
    /// Every parent's children as the rows name them, in document order.
    row_children: BTreeMap<EntityUri, Vec<EntityUri>>,
    page: EntityUri,
    /// Every read of the two seams, in order.
    reads: Mutex<Vec<String>>,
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
            page: page.clone(),
            reads: Mutex::default(),
        };
        v.rows.insert(
            sentinel.clone(),
            Block::new_text(sentinel.clone(), sentinel.clone(), ""),
        );
        let mut page_row = Block::new_text(page.clone(), sentinel.clone(), "page");
        page_row.set_page(true);
        v.put(page_row);

        let anchor = if case.under_block {
            let anchor = EntityUri::block("anchor");
            v.put(Block::new_text(anchor.clone(), page.clone(), "anchor"));
            anchor
        } else {
            page.clone()
        };
        for i in 0..case.before {
            let id = EntityUri::block(&format!("before-{i}"));
            v.put(Block::new_text(id, anchor.clone(), "before"));
        }
        if case.shared {
            let mut m = Block::new_text(mount.clone(), anchor.clone(), "Shared tree");
            m.set_page(true);
            m.set_property(SHARE_ROLE_PROPERTY, SHARE_ROLE_MOUNT);
            m.set_property(SHARED_TREE_ID_PROPERTY, STID);
            v.put(m);
            v.put(Block::new_text(root.clone(), mount.clone(), "root"));
        } else {
            v.put(Block::new_text(root.clone(), anchor.clone(), "root"));
        }
        for i in 0..case.after {
            let id = EntityUri::block(&format!("after-{i}"));
            v.put(Block::new_text(id, anchor.clone(), "after"));
        }
        let mut frontier = vec![root.clone()];
        for level in 0..case.depth {
            let mut next = Vec::new();
            for parent in frontier {
                for f in 0..case.fan {
                    let id = EntityUri::block(&format!("{}-{level}-{f}", parent.id()));
                    v.put(Block::new_text(id.clone(), parent.clone(), "kid"));
                    next.push(id);
                }
            }
            frontier = next;
        }
        v
    }

    fn put(&mut self, block: Block) {
        let (id, parent) = (block.id.clone(), block.parent_id.clone());
        self.row_children
            .entry(parent)
            .or_default()
            .push(id.clone());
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
        self.0.reads.lock().unwrap().push(format!("row of {id}"));
        Ok(self.0.rows.get(id).cloned())
    }

    async fn iter_documents_with_blocks(&self) -> anyhow::Result<Vec<(EntityUri, Vec<Block>)>> {
        unimplemented!("not read by the authority")
    }
}

/// The ordering seam: it answers the rows' tree; `unloaded` refuses the
/// mount like a share whose document is not loaded.
struct Ordering {
    vault: Arc<Vault>,
    unloaded: bool,
    /// A write turned the order of this parent's children around.
    turned: Arc<Mutex<Option<EntityUri>>>,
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
        unimplemented!("not read by the authority")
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
            return Err(format!(
                "block {parent_id} mounts shared tree {STID}, whose document is not loaded"
            )
            .into());
        }
        let order = format!("order below {parent_id}");
        self.vault.reads.lock().unwrap().push(order);
        let mut children = self
            .vault
            .row_children
            .get(parent_id)
            .cloned()
            .unwrap_or_default();
        if self.turned.lock().unwrap().as_ref() == Some(parent_id) {
            children.reverse();
        }
        Ok(children)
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
            turned: Arc::default(),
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
            .children_of(id.as_str(), &mut memo)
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

    let mut reads = vault.reads.lock().unwrap().clone();
    reads.sort();
    if let Some(twice) = reads.windows(2).find(|two| two[0] == two[1]) {
        return Err(format!("one burst read the {} twice", twice[0]));
    }
    if let Some(placed) = auth
        .locate("block:unknown", &mut memo)
        .await
        .map_err(|e| format!("locate(unknown): {e:#}"))?
    {
        return Err(format!("a block without a row is placed at {placed:?}"));
    }
    stale_order_is_an_error(&vault).await?;
    an_event_reads_only_what_it_moves(&vault)
}

fn an_event_reads_only_what_it_moves(vault: &Arc<Vault>) -> Result<(), String> {
    let feed = LiveData::<Block>::new(vec![], |_| unreachable!(), |_| unreachable!());
    let mut homed = Box::pin(
        feed.home_by(Arc::new(authority(vault, false)), |block: &Block| Stated {
            parent: Some(block.parent_id.to_string()),
            is_page: block.is_page(),
        }),
    );
    let mut reads_of = |id: &EntityUri, value: &Block| -> Result<BTreeSet<String>, String> {
        vault.reads.lock().unwrap().clear();
        feed.insert(id.to_string(), Arc::new(value.clone()));
        while let Some(Some(diff)) = homed.next().now_or_never() {
            diff.map_err(|e| format!("{id}: {e:#}"))?;
        }
        let read = std::mem::take(&mut *vault.reads.lock().unwrap());
        let once: BTreeSet<String> = read.iter().cloned().collect();
        if once.len() != read.len() {
            return Err(format!("the event of {id} read twice: {read:?}"));
        }
        Ok(once)
    };
    let blocks = || vault.rows.iter().filter(|(id, _)| !id.is_no_parent());
    for (id, row) in blocks() {
        reads_of(id, row)?;
    }
    for (id, row) in blocks() {
        let mut above = vec![id.clone()];
        while !above.last().expect("starts with the block").is_no_parent() {
            above.push(vault.rows[above.last().unwrap()].parent_id.clone());
        }
        let mut below = vec![id.clone()];
        let mut next = 0;
        while let Some(parent) = below.get(next).cloned() {
            below.extend(
                vault
                    .row_children
                    .get(&parent)
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
            next += 1;
        }
        let both = |ids: &[EntityUri]| -> BTreeSet<String> {
            ids.iter()
                .flat_map(|id| [format!("row of {id}"), format!("order below {id}")])
                .collect()
        };

        let mut edited = row.clone();
        edited.content = "edited".into();
        let rest = reads_of(id, &edited)?;
        if !rest.is_subset(&both(&above)) {
            return Err(format!(
                "an edit of {id} read outside its ancestors: {rest:?}"
            ));
        }

        let mut elsewhere = row.clone();
        elsewhere.parent_id = EntityUri::block("elsewhere");
        let moved = reads_of(id, &elsewhere)?;
        let allowed = &both(&above) | &both(&below);
        if !moved.is_subset(&allowed) {
            return Err(format!(
                "a move of {id} read outside its subtree: {moved:?}"
            ));
        }
        if row.is_page() {
            let mut under = both(&below);
            under.remove(&format!("row of {id}"));
            if !moved.is_disjoint(&under) {
                return Err(format!("a move of the page {id} read below it: {moved:?}"));
            }
        } else if !both(&below[1..]).is_subset(&moved) {
            return Err(format!(
                "a move of {id} left blocks below it unread: {moved:?}"
            ));
        }
        reads_of(id, row)?;
    }
    Ok(())
}

/// A write between two reads of one burst is not permitted. The dual read is
/// the one independent check of a sibling list, so it must find it.
async fn stale_order_is_an_error(vault: &Arc<Vault>) -> Result<(), String> {
    for (parent, children) in &vault.row_children {
        let turned = Arc::new(Mutex::new(None));
        let auth = BlockHomeAuthority::new(
            Arc::new(Reader(vault.clone())),
            Arc::new(Ordering {
                vault: vault.clone(),
                unloaded: false,
                turned: turned.clone(),
            }),
        );
        let mut memo = HomeBurstMemo::with_seam(MemoSeam::auditing());
        for _ in 0..2 {
            auth.children_of(parent.as_str(), &mut memo)
                .await
                .map_err(|e| format!("{parent} did not move: {e:#}"))?;
        }
        *turned.lock().unwrap() = Some(parent.clone());
        match auth.children_of(parent.as_str(), &mut memo).await {
            Ok(_) if children.len() < 2 => {}
            Ok(old) => return Err(format!("the old order {old:?} of {parent} was served")),
            Err(e) => {
                let text = format!("{e:#}");
                if !text.contains("stale") || !text.contains(parent.as_str()) {
                    return Err(format!("the error does not name {parent}: {text}"));
                }
            }
        }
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
/// loaded); the message must name the mount and its container file.
#[test]
fn an_unloaded_share_names_the_mount_and_its_file() {
    let vault = Arc::new(Vault::build(&static_cases()[0]));
    let auth = authority(&vault, true);
    let err = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("tokio runtime")
        .block_on(auth.children_of("block:mount", &mut HomeBurstMemo::default()))
        .expect_err("an unloaded share must fail loud");
    let msg = format!("{err:#}");
    assert!(msg.contains("block:mount"), "{msg}");
    assert!(msg.contains(&format!("Shared tree ({STID}).org")), "{msg}");
}
