//! The write authority and the ordering seam answer the rows' tree at a share
//! mount, and structural ops on a block-share mount decide on that tree.
//!
//! After a share, every block of the page is read three ways: the SQL rows,
//! `WriteAuthorityReads` (the shape gate's and the sibling ops' reads) and
//! `BlockOrdering::children` (the org write-back fold's read). At every node,
//! mount and shared root included, the parent and the children agree with the
//! rows. Then one sibling op on the mount runs through the dispatcher and is
//! accepted exactly when the same op on the rows' tree is, leaving the rows
//! the reference op leaves.
//!
//! The ops run in the integration harness: a mock authority cannot show the
//! Loro answer.
//!
//! @pbt kind harness
//! @pbt covers share-mount-row-tree — a live share of a page or of a block in a
//! drawn page shape (siblings, nesting under a block, subtree depth 0..=2 and
//! fan): parent and children of every node from the write authority and the
//! ordering seam equal the rows; then move_up / move_down / indent / outdent
//! of a block-share mount (its previous sibling a plain block or a mount)
//! equal the same op on the rows' tree; an indent / outdent's undo restores
//! the rows, a reorder's undo does what it does on a plain block; neither
//! changes a shared document, and after each the vault on disk equals the
//! store; a delete of the mount's parent leaves no row of its subtree or is
//! refused naming the mount, and unpaging that parent is refused

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use holon_api::Block;
use holon_api::EntityUri;
use holon_api::share_props::SHARE_ROLE_PROPERTY;
use holon_api::share_props::SHARED_TREE_ID_PROPERTY;
use holon_core::BlockOperations as _;
use holon_core::BlockQueryHelpers as _;
use holon_core::CrudOperations as _;
use holon_core::OperationProvider as _;
use holon_core::WriteAuthorityReads;
use holon_core::block_ordering::BlockOrdering;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;
use holon_loro::LoroBlockOperations;
use holon_loro::iroh_sync_adapter::SharedTreeSyncManager;
use holon_loro::share_identity::IdentitySlot;
use holon_loro::shared_tree::SharedTreeStore as _;
use proptest::prelude::*;

use super::share_boot_fixtures::PageShape;
use super::share_boot_fixtures::ShareTarget;
use super::share_boot_fixtures::any_page_shape_of_depth;
use super::share_boot_fixtures::any_share_target;
use super::share_boot_fixtures::block_id;
use super::share_boot_fixtures::page_id;
use super::share_boot_fixtures::share_id;
use super::share_boot_fixtures::vault_on_disk;

const PAGE: usize = 0;

/// A page of plain blocks with no share: the control a reorder of the mount is
/// compared with.
const CONTROL: usize = 1;

fn control_shape() -> PageShape {
    PageShape {
        before: 1,
        after: 1,
        under_block: false,
        depth: 0,
        fan: 1,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MountOp {
    MoveUp,
    MoveDown,
    Indent,
    Outdent,
    /// Delete the subtree of the mount's parent, the shared block included.
    DeleteParent,
    /// Remove the Page tag of the mount's parent page.
    UnpageParent,
}

impl MountOp {
    fn name(self) -> &'static str {
        match self {
            MountOp::MoveUp => "move_up",
            MountOp::MoveDown => "move_down",
            MountOp::Indent => "indent",
            MountOp::Outdent => "outdent",
            MountOp::DeleteParent => "delete_subtree",
            MountOp::UnpageParent => "remove_tag",
        }
    }
}

#[derive(Clone, Debug)]
struct Case {
    shape: PageShape,
    target: ShareTarget,
    /// A sibling op on the mount; drawn for block shares only.
    op: Option<MountOp>,
    /// The block before the shared one is block-shared first, so the mount's
    /// previous sibling is a mount; drawn for block shares with a sibling
    /// before.
    share_prev: bool,
}

fn any_case() -> impl Strategy<Value = Case> {
    let op = prop_oneof![
        Just(MountOp::MoveUp),
        Just(MountOp::MoveDown),
        Just(MountOp::Indent),
        Just(MountOp::Outdent),
        Just(MountOp::DeleteParent),
        Just(MountOp::UnpageParent),
    ];
    (
        any_page_shape_of_depth(0..=2),
        any_share_target(),
        op,
        any::<bool>(),
    )
        .prop_map(|(shape, target, op, share_prev)| {
            let block = target == ShareTarget::Block;
            Case {
                share_prev: block && share_prev && shape.before > 0,
                shape,
                target,
                op: block.then_some(op),
            }
        })
}

/// Page [Before, Root(A, B), After], Root shared, which puts the mount last:
/// move_up, move_down and indent of the mount, and the delete and the
/// unpaging of the page above the mount.
fn static_cases() -> Vec<Case> {
    let shape = PageShape {
        before: 1,
        after: 1,
        under_block: false,
        depth: 1,
        fan: 2,
    };
    let mut cases: Vec<Case> = [
        MountOp::MoveUp,
        MountOp::MoveDown,
        MountOp::Indent,
        MountOp::DeleteParent,
        MountOp::UnpageParent,
    ]
    .into_iter()
    .map(|op| Case {
        shape: shape.clone(),
        target: ShareTarget::Block,
        op: Some(op),
        share_prev: false,
    })
    .collect();
    // Before shared too: the indent's new parent is a mount, whose children
    // live in another document.
    cases.push(Case {
        shape,
        target: ShareTarget::Block,
        op: Some(MountOp::Indent),
        share_prev: true,
    });
    cases
}

/// The rows' tree: every row's parent, and every parent's children in
/// sort-key order.
struct Rows {
    parent: BTreeMap<String, String>,
    children: BTreeMap<String, Vec<String>>,
}

impl Rows {
    async fn read(env: &TestEnvironment) -> Result<Self, String> {
        let rows = env
            .query_sql("SELECT id, parent_id FROM block ORDER BY parent_id, sort_key")
            .await
            .map_err(|e| format!("read the rows: {e:#}"))?;
        let mut out = Rows {
            parent: BTreeMap::new(),
            children: BTreeMap::new(),
        };
        for row in &rows {
            let field = |k: &str| {
                row.get(k)
                    .and_then(|v| v.as_string())
                    .map(str::to_string)
                    .ok_or_else(|| format!("row without {k}: {row:?}"))
            };
            let (id, parent) = (field("id")?, field("parent_id")?);
            out.children
                .entry(parent.clone())
                .or_default()
                .push(id.clone());
            out.parent.insert(id, parent);
        }
        Ok(out)
    }

    fn kids(&self, id: &str) -> Vec<String> {
        self.children.get(id).cloned().unwrap_or_default()
    }

    /// `root` and every row below it.
    fn subtree(&self, root: &str) -> Vec<String> {
        let mut out = vec![root.to_string()];
        let mut i = 0;
        while i < out.len() {
            out.extend(self.kids(&out[i]));
            i += 1;
        }
        out
    }

    fn parent_of(&self, id: &str) -> Result<&str, String> {
        self.parent
            .get(id)
            .map(String::as_str)
            .ok_or_else(|| format!("no row for {id}"))
    }
}

/// The fields of a row beyond its place in the tree.
#[derive(Debug, PartialEq, Eq)]
struct RowFields {
    content: String,
    tags: BTreeSet<String>,
    share_role: Option<String>,
    shared_tree_id: Option<String>,
}

impl RowFields {
    async fn read(ctx: &TestEnvironment) -> Result<BTreeMap<String, Self>, String> {
        let rows = ctx
            .query_sql(&format!(
                "SELECT id, content, tags, json_extract(properties, '$.\"{SHARE_ROLE_PROPERTY}\"') \
                 AS role, json_extract(properties, '$.\"{SHARED_TREE_ID_PROPERTY}\"') AS stid \
                 FROM block"
            ))
            .await
            .map_err(|e| format!("read the row fields: {e:#}"))?;
        let mut out = BTreeMap::new();
        for row in &rows {
            let text = |k: &str| row.get(k).and_then(|v| v.as_string()).map(str::to_string);
            let id = text("id").ok_or_else(|| format!("row without id: {row:?}"))?;
            let tags = match row.get("tags") {
                Some(holon_api::Value::String(json)) => serde_json::from_str(json)
                    .map_err(|e| format!("{id}: tags column {json:?}: {e}"))?,
                Some(holon_api::Value::Null) | None => BTreeSet::new(),
                Some(other) => return Err(format!("{id}: tags column is {other:?}")),
            };
            let fields = RowFields {
                content: text("content").unwrap_or_default(),
                tags,
                share_role: text("role"),
                shared_tree_id: text("stid"),
            };
            out.insert(id, fields);
        }
        Ok(out)
    }

    fn of(block: &Block) -> Self {
        let prop = |k: &str| {
            block
                .properties
                .get(k)
                .and_then(|v| v.as_string())
                .map(str::to_string)
        };
        RowFields {
            content: block.content.clone(),
            tags: block.tags.iter().cloned().collect(),
            share_role: prop(SHARE_ROLE_PROPERTY),
            shared_tree_id: prop(SHARED_TREE_ID_PROPERTY),
        }
    }
}

fn uri(id: &str) -> Result<EntityUri, String> {
    EntityUri::parse(id).map_err(|e| format!("{id} is not a uri: {e}"))
}

fn ids(uris: Vec<EntityUri>) -> Vec<String> {
    uris.into_iter().map(|u| u.as_str().to_string()).collect()
}

/// Parent and children of every block of the shared page, read from the write
/// authority and the ordering seam, equal the rows; so do the authority's
/// content, tags and share properties, a block-share mount's included.
async fn reads_answer_the_rows(
    env: &TestEnvironment,
    authority: &dyn WriteAuthorityReads,
    ordering: &dyn BlockOrdering,
    page: &str,
) -> Result<(), String> {
    let rows = Rows::read(env).await?;
    let fields = RowFields::read(env).await?;
    let ops = env
        .injector()
        .expect("a started session has an injector")
        .resolve::<LoroBlockOperations>();
    let mut mismatches = Vec::new();
    for id in rows.subtree(page) {
        let u = uri(&id)?;
        let want_parent = rows.parent_of(&id)?;
        let block = authority
            .block(&u)
            .await
            .map_err(|e| format!("authority.block({id}): {e:#}"))?
            .ok_or_else(|| format!("the authority holds no {id}"))?;
        let want_fields = fields
            .get(&id)
            .ok_or_else(|| format!("{id} is in the tree but has no row fields"))?;
        let got_fields = RowFields::of(&block);
        if got_fields != *want_fields {
            mismatches.push(format!(
                "authority.block({id}) fields = {got_fields:?}, the row has {want_fields:?}"
            ));
        }
        let got_parent = block.parent_id;
        if got_parent.as_str() != want_parent {
            mismatches.push(format!(
                "authority.block({id}).parent = {got_parent}, the rows name {want_parent}"
            ));
        }
        let want = rows.kids(&id);
        let got = authority
            .children(&u)
            .await
            .map(ids)
            .map_err(|e| format!("authority.children({id}): {e:#}"))?;
        if got != want {
            mismatches.push(format!(
                "authority.children({id}) = {got:?}, the rows name {want:?}"
            ));
        }
        let got = ordering
            .children(&u)
            .await
            .map(ids)
            .map_err(|e| format!("ordering.children({id}): {e:#}"))?;
        if got != want {
            mismatches.push(format!(
                "ordering.children({id}) = {got:?}, the rows name {want:?}"
            ));
        }
        sibling_reads(&ops, &rows, &id, page, &mut mismatches).await?;
        let batch = ops
            .children_ordered(&u)
            .await
            .map_err(|e| format!("children_ordered({id}): {e}"))?;
        let got: Vec<String> = batch.iter().map(|b| b.id.as_str().to_string()).collect();
        if got != want {
            mismatches.push(format!(
                "children_ordered({id}) = {got:?}, the rows name {want:?}"
            ));
        }
        for child in &batch {
            let cid = child.id.as_str();
            if child.parent_id.as_str() != id {
                mismatches.push(format!(
                    "children_ordered({id}) gives {cid} the parent {}, the rows name {id}",
                    child.parent_id
                ));
            }
            let got_fields = RowFields::of(child);
            match fields.get(cid) {
                Some(want_fields) if got_fields == *want_fields => {}
                want_fields => mismatches.push(format!(
                    "children_ordered({id}) gives {cid} the fields {got_fields:?}, the row has \
                     {want_fields:?}"
                )),
            }
        }
    }
    match mismatches.is_empty() {
        true => Ok(()),
        false => Err(mismatches.join("\n")),
    }
}

/// The `BlockQueryHelpers` sibling reads of `id` equal the rows: first and
/// last child, and, below the page, its siblings and its neighbours.
async fn sibling_reads(
    ops: &LoroBlockOperations,
    rows: &Rows,
    id: &str,
    page: &str,
    mismatches: &mut Vec<String>,
) -> Result<(), String> {
    let u = uri(id)?;
    let one = |b: Option<Block>| b.map(|b| b.id.as_str().to_string());
    let kids = rows.kids(id);
    let got = one(ops
        .get_first_child(Some(&u))
        .await
        .map_err(|e| format!("get_first_child({id}): {e}"))?);
    if got.as_ref() != kids.first() {
        mismatches.push(format!(
            "get_first_child({id}) = {got:?}, the rows name {:?}",
            kids.first()
        ));
    }
    let got = one(ops
        .get_last_child(Some(&u))
        .await
        .map_err(|e| format!("get_last_child({id}): {e}"))?);
    if got.as_ref() != kids.last() {
        mismatches.push(format!(
            "get_last_child({id}) = {got:?}, the rows name {:?}",
            kids.last()
        ));
    }
    if id == page {
        return Ok(());
    }
    let siblings = rows.kids(rows.parent_of(id)?);
    let at = siblings
        .iter()
        .position(|s| s == id)
        .ok_or_else(|| format!("{id} is not among its parent's rows"))?;
    let want_prev = at.checked_sub(1).map(|i| siblings[i].clone());
    let got = one(ops
        .get_prev_sibling(&u)
        .await
        .map_err(|e| format!("get_prev_sibling({id}): {e}"))?);
    if got != want_prev {
        mismatches.push(format!(
            "get_prev_sibling({id}) = {got:?}, the rows name {want_prev:?}"
        ));
    }
    let want_next = siblings.get(at + 1).cloned();
    let got = one(ops
        .get_next_sibling(&u)
        .await
        .map_err(|e| format!("get_next_sibling({id}): {e}"))?);
    if got != want_next {
        mismatches.push(format!(
            "get_next_sibling({id}) = {got:?}, the rows name {want_next:?}"
        ));
    }
    let want: Vec<String> = siblings.into_iter().filter(|s| s != id).collect();
    let got: Vec<String> = ops
        .get_siblings(&u)
        .await
        .map_err(|e| format!("get_siblings({id}): {e}"))?
        .into_iter()
        .map(|b| b.id.as_str().to_string())
        .collect();
    if got != want {
        mismatches.push(format!(
            "get_siblings({id}) = {got:?}, the rows name {want:?}"
        ));
    }
    Ok(())
}

/// What the same op does on the rows' tree.
enum Expect {
    /// Every changed parent with its children afterwards.
    Accept(BTreeMap<String, Vec<String>>),
    /// Refused; the refusal names this cause.
    Refuse(&'static str),
    /// A delete of the mount's parent: either every row of `gone` is gone,
    /// or the refusal names the mount.
    Delete { parent: String, gone: Vec<String> },
}

/// The cause a move under a mount is refused with: the mount's children live
/// in its shared document.
const CROSS_DOC: &str = "cross-boundary move";

/// The cause an unpaging is refused with: the block-share mount below is a
/// page, which may not sit under a non-page.
const PAGE_CHILD: &str = "refusing to remove the Page tag";

/// The cause a move of a page under a non-page is refused with; a block-share
/// mount's row is a page.
const PAGE_UNDER_BLOCK: &str = "refusing to reparent page block";

/// The same op on the rows' tree. A move under one of `mounts` would cross
/// into its shared document and is refused, and so is a move of the mount,
/// a page, under a block that is not one of `pages`.
fn reference(
    rows: &Rows,
    op: MountOp,
    mount: &str,
    page: &str,
    mounts: &BTreeSet<String>,
    pages: &BTreeSet<String>,
) -> Result<Expect, String> {
    let parent = rows.parent_of(mount)?.to_string();
    let mut siblings = rows.kids(&parent);
    let at = siblings
        .iter()
        .position(|s| s == mount)
        .ok_or_else(|| format!("{mount} is not among the rows' children of {parent}"))?;
    let mut after = BTreeMap::new();
    match op {
        MountOp::DeleteParent => {
            return Ok(Expect::Delete {
                gone: rows.subtree(&parent),
                parent,
            });
        }
        MountOp::UnpageParent => return Ok(Expect::Refuse(PAGE_CHILD)),
        MountOp::MoveUp | MountOp::MoveDown => {
            let to = match op {
                MountOp::MoveUp => at.checked_sub(1),
                _ => Some(at + 1).filter(|i| *i < siblings.len()),
            };
            let Some(to) = to else {
                return Ok(Expect::Refuse(match op {
                    MountOp::MoveUp => "no previous sibling",
                    _ => "no next sibling",
                }));
            };
            siblings.swap(at, to);
            after.insert(parent, siblings);
        }
        MountOp::Indent => {
            let Some(prev) = at.checked_sub(1).map(|i| siblings[i].clone()) else {
                return Ok(Expect::Refuse("no previous sibling"));
            };
            if !pages.contains(&prev) {
                return Ok(Expect::Refuse(PAGE_UNDER_BLOCK));
            }
            if mounts.contains(&prev) {
                return Ok(Expect::Refuse(CROSS_DOC));
            }
            siblings.remove(at);
            let mut under = rows.kids(&prev);
            under.push(mount.to_string());
            after.insert(parent, siblings);
            after.insert(prev, under);
        }
        MountOp::Outdent => {
            if parent == page {
                return Ok(Expect::Refuse("ADR 0028 D1"));
            }
            let grand = rows.parent_of(&parent)?.to_string();
            if !pages.contains(&grand) {
                return Ok(Expect::Refuse(PAGE_UNDER_BLOCK));
            }
            let mut outer = rows.kids(&grand);
            let p = outer
                .iter()
                .position(|s| *s == parent)
                .ok_or_else(|| format!("{parent} is not among the rows' children of {grand}"))?;
            outer.insert(p + 1, mount.to_string());
            siblings.remove(at);
            after.insert(parent, siblings);
            after.insert(grand, outer);
        }
    }
    Ok(Expect::Accept(after))
}

async fn run(rt: Arc<tokio::runtime::Runtime>, case: &Case) -> Result<(), String> {
    let (file, content) = case.shape.page_file(PAGE);
    let (control_file, control_content) = control_shape().page_file(CONTROL);
    let env = TestEnvironmentBuilder::new()
        .with_org_file(file, content)
        .with_org_file(control_file, control_content)
        .build(rt)
        .await
        .map_err(|e| format!("boot: {e:#}"))?;
    let injector = env.injector().expect("a started session has an injector");
    injector
        .resolve::<Arc<IdentitySlot>>()
        .loaded()
        .await
        .map_err(|e| format!("the boot mints a key: {e}"))?;
    env.settle().await;
    let page = format!("block:{}", page_id(PAGE));
    let shared = match case.target {
        ShareTarget::Page => page.clone(),
        ShareTarget::Block => block_id(PAGE),
    };
    let mut shared_roots = vec![shared];
    if case.share_prev {
        shared_roots.insert(
            0,
            format!("block:dk-before-{PAGE}-{}", case.shape.before - 1),
        );
    }
    for root in &shared_roots {
        share_id(&env, root)
            .await
            .map_err(|e| format!("share {root}: {e:#}"))?;
        env.settle().await;
    }
    let block_shares = match case.target {
        ShareTarget::Block => shared_roots.clone(),
        ShareTarget::Page => Vec::new(),
    };
    vault_on_disk(&env, PAGE..PAGE + 1, PAGE, &case.shape, &block_shares)
        .await
        .map_err(|e| format!("after the share, on disk:\n{e}"))?;
    let authority = injector.resolve::<dyn WriteAuthorityReads>();
    let ordering = injector.resolve_async::<dyn BlockOrdering>().await;
    let shared_reads = reads_answer_the_rows(&env, authority.as_ref(), ordering.as_ref(), &page)
        .await
        .map_err(|e| format!("after the share:\n{e}"));
    let Some(op) = case.op else {
        return shared_reads;
    };
    // A read mismatch does not stop the op: both reds show in one run.
    let op_result = run_op(
        &env,
        authority.as_ref(),
        ordering.as_ref(),
        op,
        &shared_roots,
        &page,
        &case.shape,
    )
    .await;
    match (shared_reads, op_result) {
        (Ok(()), r) | (r, Ok(())) => r,
        (Err(a), Err(b)) => Err(format!("{a}\n{b}")),
    }
}

/// Runs `op` on the mount of the last of `shared_roots`: accepted exactly
/// when the same op on the rows' tree is, leaving the rows the reference
/// leaves; a refusal leaves the rows as they were. An accepted move is then
/// undone, which restores the rows. Neither changes a shared document, and
/// after each the vault on disk equals the store.
async fn run_op(
    env: &TestEnvironment,
    authority: &dyn WriteAuthorityReads,
    ordering: &dyn BlockOrdering,
    op: MountOp,
    shared_roots: &[String],
    page: &str,
    shape: &PageShape,
) -> Result<(), String> {
    let before = Rows::read(env).await?;
    let mounts = shared_roots
        .iter()
        .map(|root| before.parent_of(root).map(str::to_string))
        .collect::<Result<BTreeSet<_>, _>>()?;
    let shared = shared_roots.last().expect("a drawn op has a shared root");
    let mount = before.parent_of(shared)?.to_string();
    let pages = RowFields::read(env)
        .await?
        .into_iter()
        .filter(|(_, row)| row.tags.contains(holon_api::block::PAGE_TAG))
        .map(|(id, _)| id)
        .collect();
    let want = reference(&before, op, &mount, page, &mounts, &pages)?;
    let docs_before = shared_doc_versions(env);
    let target = match (&want, op) {
        (Expect::Delete { parent, .. }, _) => parent.clone(),
        (_, MountOp::UnpageParent) => before.parent_of(&mount)?.to_string(),
        _ => mount.clone(),
    };
    let got = user_op(env, op, &target).await;
    env.settle().await;
    let name = op.name();
    let verdict = match &want {
        Expect::Accept(_) => "accept",
        Expect::Refuse(cause) => cause,
        Expect::Delete { .. } => "delete",
    };
    eprintln!("[row-tree op] {name}: the rows' tree says {verdict}");
    let touched: Vec<String> = match (got, want) {
        (got, Expect::Delete { parent, gone }) => {
            let got = got.map_err(|e| format!("{e:#}"));
            return delete_outcome(env, &before, got, &parent, &gone, &mount).await;
        }
        (Err(e), Expect::Accept(_)) => {
            return Err(format!(
                "{name}({mount}) refused, the rows' tree accepts it: {e:#}"
            ));
        }
        (Ok(()), Expect::Refuse(cause)) => {
            return Err(format!(
                "{name}({mount}) accepted, the rows' tree refuses it ({cause})"
            ));
        }
        (Err(e), Expect::Refuse(cause)) => {
            let what = format!("refused {name}({mount}): {e:#}");
            refusal_names(&what, cause, &mount)?;
            let parent = before.parent_of(&mount)?.to_string();
            rows_equal(env, &before, std::slice::from_ref(&parent), &what).await?;
            if cause == CROSS_DOC {
                direct_move_refuses(env, &before, &mount, &parent).await?;
            }
            if cause == PAGE_CHILD {
                direct_op_refuses(env, &before, op, &target, cause).await?;
            }
            Vec::new()
        }
        (Ok(()), Expect::Accept(want)) => {
            let rows = Rows::read(env).await?;
            for (parent, kids) in &want {
                let got = rows.kids(parent);
                if got != *kids {
                    return Err(format!(
                        "after {name}({mount}): rows' children of {parent} = {got:?}, the \
                         reference op leaves {kids:?}"
                    ));
                }
            }
            want.into_keys().collect()
        }
    };
    let docs_after = shared_doc_versions(env);
    if docs_after != docs_before {
        return Err(format!(
            "{name}({mount}) changed a shared document: {docs_before:?} -> {docs_after:?}"
        ));
    }
    reads_answer_the_rows(env, authority, ordering, page)
        .await
        .map_err(|e| format!("after {name}({mount}):\n{e}"))?;
    vault_on_disk(env, PAGE..PAGE + 1, PAGE, shape, shared_roots)
        .await
        .map_err(|e| format!("after {name}({mount}), on disk:\n{e}"))?;
    if touched.is_empty() {
        return Ok(());
    }
    let undone = env
        .engine()
        .undo()
        .await
        .map_err(|e| format!("undo of {name}({mount}): {e:#}"))?;
    env.settle().await;
    let reads = reads_answer_the_rows(env, authority, ordering, page)
        .await
        .map_err(|e| format!("after undo of {name}({mount}):\n{e}"));
    let restored = rows_equal(env, &before, &touched, &format!("undo of {name}({mount})")).await;
    let restored = match op {
        // The undo of a same-parent reorder is not journaled for any block,
        // so the mount is held to the plain block's outcome.
        MountOp::MoveUp | MountOp::MoveDown => {
            let (control, control_restored) = control_reorder(env, op).await?;
            if std::mem::discriminant(&undone) != std::mem::discriminant(&control)
                || restored.is_ok() != control_restored
            {
                return Err(format!(
                    "undo of {name}({mount}): {undone:?}, rows restored: {restored:?}; the same \
                     on a plain block: {control:?}, rows restored: {control_restored}"
                ));
            }
            Ok(())
        }
        _ if !matches!(undone, holon_api::UndoOutcome::Applied) => Err(format!(
            "undo of {name}({mount}) was not applied: {undone:?}"
        )),
        _ => restored,
    };
    match (restored, reads) {
        (Ok(()), Ok(())) => {}
        (Ok(()), Err(e)) | (Err(e), Ok(())) => return Err(e),
        (Err(a), Err(b)) => return Err(format!("{a}\n{b}")),
    }
    if shared_doc_versions(env) != docs_before {
        return Err(format!("undo of {name}({mount}) changed a shared document"));
    }
    vault_on_disk(env, PAGE..PAGE + 1, PAGE, shape, shared_roots)
        .await
        .map_err(|e| format!("after undo of {name}({mount}), on disk:\n{e}"))
}

/// `op` on `target` as a user gesture, so the engine records it for undo.
async fn user_op(env: &TestEnvironment, op: MountOp, target: &str) -> Result<(), String> {
    env.engine()
        .execute_operation(
            &holon_api::EntityName::new("block"),
            op.name(),
            op_params(op, target)
                .into_iter()
                .map(|(k, v)| (k.into(), v))
                .collect(),
            holon_api::OpOrigin::User,
        )
        .await
        .map(|_| ())
        .map_err(|e| format!("{e:#}"))
}

/// The reorder `op` on a plain block of the control page, then its undo: the
/// undo outcome, and whether the control page's rows came back.
async fn control_reorder(
    env: &TestEnvironment,
    op: MountOp,
) -> Result<(holon_api::UndoOutcome, bool), String> {
    let page = format!("block:{}", page_id(CONTROL));
    let before = Rows::read(env).await?.kids(&page);
    let target = match op {
        MountOp::MoveUp => before.last(),
        MountOp::MoveDown => before.first(),
        other => return Err(format!("{other:?} is not a reorder")),
    }
    .ok_or_else(|| format!("the control page {page} has no rows"))?
    .clone();
    user_op(env, op, &target)
        .await
        .map_err(|e| format!("control {}({target}): {e}", op.name()))?;
    env.settle().await;
    if Rows::read(env).await?.kids(&page) == before {
        return Err(format!("control {}({target}) moved nothing", op.name()));
    }
    let undone = env
        .engine()
        .undo()
        .await
        .map_err(|e| format!("undo of control {}({target}): {e:#}", op.name()))?;
    env.settle().await;
    Ok((undone, Rows::read(env).await?.kids(&page) == before))
}

/// A `delete_subtree` of `parent`, above `mount`: accepted, it leaves no row of
/// `gone`; refused, the refusal names the mount, the rows stay, and the Loro
/// delete itself, past the shape gate, refuses naming the mount too.
async fn delete_outcome(
    env: &TestEnvironment,
    before: &Rows,
    got: Result<(), String>,
    parent: &str,
    gone: &[String],
    mount: &str,
) -> Result<(), String> {
    let bare = mount.trim_start_matches("block:");
    match got {
        Ok(()) => {
            let rows = Rows::read(env).await?;
            let left: Vec<&String> = gone
                .iter()
                .filter(|id| rows.parent.contains_key(*id))
                .collect();
            if left.is_empty() {
                Ok(())
            } else {
                Err(format!(
                    "delete_subtree({parent}) accepted, rows still held: {left:?}"
                ))
            }
        }
        Err(e) => {
            let what = format!("refused delete_subtree({parent}): {e}");
            if !what.contains(bare) {
                return Err(format!(
                    "{what}: the refusal does not name the mount {mount}"
                ));
            }
            let grand = before.parent_of(parent)?.to_string();
            rows_equal(env, before, &[grand.clone(), parent.to_string()], &what).await?;
            let ops = env
                .injector()
                .expect("a started session has an injector")
                .resolve::<LoroBlockOperations>();
            let direct = match ops.delete_subtree(&uri(parent)?).await {
                Ok(_) => return Err(format!("{what}; the Loro delete itself was accepted")),
                Err(e) => format!("the Loro delete of {parent}: {e}"),
            };
            if !direct.contains(bare) {
                return Err(format!("{what}; {direct}: does not name the mount {mount}"));
            }
            env.settle().await;
            rows_equal(env, before, &[grand, parent.to_string()], &direct).await
        }
    }
}

fn op_params(op: MountOp, target: &str) -> std::collections::HashMap<String, holon_api::Value> {
    let mut params: std::collections::HashMap<String, holon_api::Value> = [(
        "id".to_string(),
        holon_api::Value::String(target.to_string()),
    )]
    .into();
    if op == MountOp::UnpageParent {
        params.insert(
            "tag".to_string(),
            holon_api::Value::String(holon_api::block::PAGE_TAG.to_string()),
        );
    }
    params
}

/// The Loro op itself, past the shape gate, refuses `op` on `target` with
/// `cause` and leaves the rows.
async fn direct_op_refuses(
    env: &TestEnvironment,
    before: &Rows,
    op: MountOp,
    target: &str,
    cause: &str,
) -> Result<(), String> {
    let ops = env
        .injector()
        .expect("a started session has an injector")
        .resolve::<LoroBlockOperations>();
    let what = match ops
        .execute_operation(
            &holon_api::EntityName::new("block"),
            op.name(),
            op_params(op, target)
                .into_iter()
                .map(|(k, v)| (k.into(), v))
                .collect(),
        )
        .await
    {
        Ok(_) => return Err(format!("the Loro {}({target}) was accepted", op.name())),
        Err(e) => format!("the Loro {}({target}): {e}", op.name()),
    };
    if !what.contains(cause) {
        return Err(format!("{what}: does not name `{cause}`"));
    }
    env.settle().await;
    let parent = before.parent_of(target)?.to_string();
    rows_equal(env, before, &[parent, target.to_string()], &what).await
}

/// A refusal names `cause`; a cross-document refusal also names the mount.
fn refusal_names(what: &str, cause: &str, mount: &str) -> Result<(), String> {
    let bare = mount.trim_start_matches("block:");
    if !what.contains(cause) || (cause == CROSS_DOC && !what.contains(bare)) {
        return Err(format!(
            "{what}: the refusal does not name `{cause}` and the mount"
        ));
    }
    Ok(())
}

/// The Loro move itself, past the shape gate, refuses the same move under
/// the mount before it with the same cause, and leaves the rows.
async fn direct_move_refuses(
    env: &TestEnvironment,
    before: &Rows,
    mount: &str,
    parent: &str,
) -> Result<(), String> {
    let siblings = before.kids(parent);
    let at = siblings
        .iter()
        .position(|s| s == mount)
        .ok_or_else(|| format!("{mount} is not among the rows' children of {parent}"))?;
    let prev = &siblings[at
        .checked_sub(1)
        .ok_or("a cross-document refusal has a sibling before")?];
    let ops = env
        .injector()
        .expect("a started session has an injector")
        .resolve::<LoroBlockOperations>();
    let what = match ops
        .set_field(mount, "parent_id", holon_api::Value::String(prev.clone()))
        .await
    {
        Ok(_) => {
            return Err(format!(
                "the Loro move of {mount} under {prev} was accepted"
            ));
        }
        Err(e) => format!("the Loro move of {mount} under {prev}: {e}"),
    };
    refusal_names(&what, CROSS_DOC, mount)?;
    env.settle().await;
    rows_equal(env, before, &[parent.to_string()], &what).await
}

/// The rows' children of each of `parents` equal those in `before`.
async fn rows_equal(
    env: &TestEnvironment,
    before: &Rows,
    parents: &[String],
    what: &str,
) -> Result<(), String> {
    let rows = Rows::read(env).await?;
    for parent in parents {
        let (got, want) = (rows.kids(parent), before.kids(parent));
        if got != want {
            let keys = env
                .query_sql(&format!(
                    "SELECT id, sort_key FROM block WHERE parent_id = '{parent}' ORDER BY sort_key"
                ))
                .await
                .map_err(|e| format!("read the sort keys under {parent}: {e:#}"))?;
            let keys: Vec<String> = keys
                .iter()
                .map(|row| format!("{:?}", (row.get("id"), row.get("sort_key"))))
                .collect();
            return Err(format!(
                "after {what}: rows' children of {parent} = {got:?}, before {want:?}; sort \
                 keys {keys:?}"
            ));
        }
    }
    Ok(())
}

/// Every loaded shared document's oplog version, by shared tree id.
fn shared_doc_versions(env: &TestEnvironment) -> BTreeMap<String, String> {
    let manager = env
        .injector()
        .expect("a started session has an injector")
        .resolve::<Arc<SharedTreeSyncManager>>();
    manager
        .shared_tree_ids()
        .into_iter()
        .map(|id| {
            let doc = manager
                .get_shared_doc(&id)
                .unwrap_or_else(|| panic!("shared tree {id} is listed but has no document"));
            (id, format!("{:?}", doc.oplog_vv()))
        })
        .collect()
}

fn check(case: &Case) -> Result<(), String> {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    eprintln!("[row-tree case] {case:?}");
    rt.clone()
        .block_on(run(rt, case))
        .map_err(|e| format!("{case:?}: {e}"))
}

#[test]
fn share_mount_reads_and_sibling_ops_follow_the_rows_tree() {
    // Every static case runs, so one red names all the shapes it hits.
    let failed: Vec<String> = static_cases()
        .iter()
        .filter_map(|case| check(case).err())
        .collect();
    assert!(failed.is_empty(), "{}", failed.join("\n"));
    proptest!(
        ProptestConfig {
            cases: 24,
            failure_persistence: None,
            ..ProptestConfig::default()
        },
        |(case in any_case())| {
            check(&case).map_err(TestCaseError::fail)?;
        }
    );
}
