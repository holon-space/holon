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
//! @pbt kind harness
//! @pbt covers share-mount-row-tree — a live share of a page or of a block in a
//! drawn page shape (siblings, nesting under a block, subtree depth 0..=2 and
//! fan): parent and children of every node from the write authority and the
//! ordering seam equal the rows; then move_up / move_down / indent / outdent
//! of a block-share mount equal the same op on the rows' tree

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use holon_api::EntityUri;
use holon_core::WriteAuthorityReads;
use holon_core::block_ordering::BlockOrdering;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;
use holon_loro::share_identity::IdentitySlot;
use proptest::prelude::*;

use super::share_boot_fixtures::PageShape;
use super::share_boot_fixtures::ShareTarget;
use super::share_boot_fixtures::any_page_shape_of_depth;
use super::share_boot_fixtures::any_share_target;
use super::share_boot_fixtures::block_id;
use super::share_boot_fixtures::page_id;
use super::share_boot_fixtures::share_id;

const PAGE: usize = 0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MountOp {
    MoveUp,
    MoveDown,
    Indent,
    Outdent,
}

impl MountOp {
    fn name(self) -> &'static str {
        match self {
            MountOp::MoveUp => "move_up",
            MountOp::MoveDown => "move_down",
            MountOp::Indent => "indent",
            MountOp::Outdent => "outdent",
        }
    }
}

#[derive(Clone, Debug)]
struct Case {
    shape: PageShape,
    target: ShareTarget,
    /// A sibling op on the mount; drawn for block shares only.
    op: Option<MountOp>,
}

fn any_case() -> impl Strategy<Value = Case> {
    let op = prop_oneof![
        Just(MountOp::MoveUp),
        Just(MountOp::MoveDown),
        Just(MountOp::Indent),
        Just(MountOp::Outdent),
    ];
    (any_page_shape_of_depth(0..=2), any_share_target(), op).prop_map(|(shape, target, op)| Case {
        shape,
        target,
        op: (target == ShareTarget::Block).then_some(op),
    })
}

/// Page [Before, Root(A, B), After], Root shared: the case where move_up and
/// indent of the mount were refused with "no previous sibling".
fn static_cases() -> Vec<Case> {
    let shape = PageShape {
        before: 1,
        after: 1,
        under_block: false,
        depth: 1,
        fan: 2,
    };
    [MountOp::MoveUp, MountOp::Indent]
        .into_iter()
        .map(|op| Case {
            shape: shape.clone(),
            target: ShareTarget::Block,
            op: Some(op),
        })
        .collect()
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

fn uri(id: &str) -> Result<EntityUri, String> {
    EntityUri::parse(id).map_err(|e| format!("{id} is not a uri: {e}"))
}

fn ids(uris: Vec<EntityUri>) -> BTreeSet<String> {
    uris.into_iter().map(|u| u.as_str().to_string()).collect()
}

/// Parent and children of every block of the shared page, read from the write
/// authority and the ordering seam, equal the rows.
async fn reads_answer_the_rows(
    env: &TestEnvironment,
    authority: &dyn WriteAuthorityReads,
    ordering: &dyn BlockOrdering,
    page: &str,
) -> Result<(), String> {
    let rows = Rows::read(env).await?;
    let mut mismatches = Vec::new();
    for id in rows.subtree(page) {
        let u = uri(&id)?;
        let want_parent = rows.parent_of(&id)?;
        let got_parent = authority
            .block(&u)
            .await
            .map_err(|e| format!("authority.block({id}): {e:#}"))?
            .ok_or_else(|| format!("the authority holds no {id}"))?
            .parent_id;
        if got_parent.as_str() != want_parent {
            mismatches.push(format!(
                "authority.block({id}).parent = {got_parent}, the rows name {want_parent}"
            ));
        }
        let want: BTreeSet<String> = rows.kids(&id).into_iter().collect();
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
    }
    match mismatches.is_empty() {
        true => Ok(()),
        false => Err(mismatches.join("\n")),
    }
}

/// The same op on the rows' tree: `None` when it is refused, else every
/// changed parent with its children afterwards.
fn reference(
    rows: &Rows,
    op: MountOp,
    mount: &str,
    page: &str,
) -> Result<Option<BTreeMap<String, Vec<String>>>, String> {
    let parent = rows.parent_of(mount)?.to_string();
    let mut siblings = rows.kids(&parent);
    let at = siblings
        .iter()
        .position(|s| s == mount)
        .ok_or_else(|| format!("{mount} is not among the rows' children of {parent}"))?;
    let mut after = BTreeMap::new();
    match op {
        MountOp::MoveUp | MountOp::MoveDown => {
            let to = match op {
                MountOp::MoveUp => at.checked_sub(1),
                _ => Some(at + 1).filter(|i| *i < siblings.len()),
            };
            let Some(to) = to else { return Ok(None) };
            siblings.swap(at, to);
            after.insert(parent, siblings);
        }
        MountOp::Indent => {
            let Some(prev) = at.checked_sub(1).map(|i| siblings[i].clone()) else {
                return Ok(None);
            };
            siblings.remove(at);
            let mut under = rows.kids(&prev);
            under.push(mount.to_string());
            after.insert(parent, siblings);
            after.insert(prev, under);
        }
        MountOp::Outdent => {
            if parent == page {
                return Ok(None);
            }
            let grand = rows.parent_of(&parent)?.to_string();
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
    Ok(Some(after))
}

async fn run(rt: Arc<tokio::runtime::Runtime>, case: &Case) -> Result<(), String> {
    let (file, content) = case.shape.page_file(PAGE);
    let env = TestEnvironmentBuilder::new()
        .with_org_file(file, content)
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
    share_id(&env, &shared)
        .await
        .map_err(|e| format!("share {shared}: {e:#}"))?;
    env.settle().await;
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
        &shared,
        &page,
    )
    .await;
    match (shared_reads, op_result) {
        (Ok(()), r) | (r, Ok(())) => r,
        (Err(a), Err(b)) => Err(format!("{a}\n{b}")),
    }
}

/// Runs `op` on the mount of `shared`: accepted exactly when the same op on
/// the rows' tree is, leaving the rows the reference leaves.
async fn run_op(
    env: &TestEnvironment,
    authority: &dyn WriteAuthorityReads,
    ordering: &dyn BlockOrdering,
    op: MountOp,
    shared: &str,
    page: &str,
) -> Result<(), String> {
    let rows = Rows::read(env).await?;
    let mount = rows.parent_of(shared)?.to_string();
    let want = reference(&rows, op, &mount, page)?;
    let got = env
        .execute_operation(
            "block",
            op.name(),
            [("id".to_string(), holon_api::Value::String(mount.clone()))]
                .into_iter()
                .collect(),
        )
        .await;
    env.settle().await;
    let name = op.name();
    match (got, want) {
        (Err(e), Some(_)) => {
            return Err(format!(
                "{name}({mount}) refused, the rows' tree accepts it: {e:#}"
            ));
        }
        (Ok(()), None) => {
            return Err(format!(
                "{name}({mount}) accepted, the rows' tree refuses it"
            ));
        }
        (Err(_), None) => {}
        (Ok(()), Some(want)) => {
            let rows = Rows::read(env).await?;
            for (parent, kids) in want {
                let got = rows.kids(&parent);
                if got != kids {
                    return Err(format!(
                        "after {name}({mount}): rows' children of {parent} = {got:?}, the \
                         reference op leaves {kids:?}"
                    ));
                }
            }
        }
    }
    reads_answer_the_rows(env, authority, ordering, page)
        .await
        .map_err(|e| format!("after {name}({mount}):\n{e}"))
}

fn check(case: &Case) -> Result<(), String> {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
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
            cases: 8,
            failure_persistence: None,
            ..ProptestConfig::default()
        },
        |(case in any_case())| {
            check(&case).map_err(TestCaseError::fail)?;
        }
    );
}
