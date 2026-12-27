//! Pages, shares and generators shared by the boot tests that restart over a
//! store holding share mounts.

use std::collections::BTreeMap;
use std::collections::HashMap;

use holon_api::EntityUri;
use holon_api::Value;
use holon_filesystem::FileSystem as _;
use holon_integration_tests::TestEnvironment;
use proptest::prelude::*;

pub(crate) fn page_id(n: usize) -> String {
    format!("dk-page-{n}")
}

pub(crate) fn block_id(n: usize) -> String {
    format!("block:dk-block-{n}")
}

pub(crate) fn page_file(n: usize) -> (String, String) {
    (
        format!("Dk{n}.org"),
        format!(
            "#+TITLE: Dk{n}\n#+ID: {}\n* Block {n}\n:PROPERTIES:\n:ID: dk-block-{n}\n:END:\n",
            page_id(n)
        ),
    )
}

pub(crate) fn child_id(n: usize) -> String {
    format!("block:dk-child-{n}")
}

/// [`page_file`] with a child under its block, so the block can be shared as
/// a subtree of its own.
pub(crate) fn nested_page_file(n: usize) -> (String, String) {
    let (file, content) = page_file(n);
    (
        file,
        format!("{content}** Child {n}\n:PROPERTIES:\n:ID: dk-child-{n}\n:END:\n"),
    )
}

/// Where the shared block sits in its page, and what hangs below it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PageShape {
    /// Siblings before and after the shared block; both 0 makes it its
    /// parent's only child.
    pub before: usize,
    pub after: usize,
    /// The shared block's parent is a block, not the page.
    pub under_block: bool,
    /// Levels below the shared block, and children per node. The first child
    /// of the shared block is always [`child_id`].
    pub depth: usize,
    pub fan: usize,
}

impl PageShape {
    /// The shape of [`nested_page_file`].
    pub(crate) fn nested() -> Self {
        Self {
            before: 0,
            after: 0,
            under_block: false,
            depth: 1,
            fan: 1,
        }
    }

    /// `(level, title, bare id)` of every headline of page `n`, in file order.
    pub(crate) fn headlines(&self, n: usize) -> Vec<(usize, String, String)> {
        let mut out = Vec::new();
        let level = if self.under_block {
            out.push((1, format!("Wrap {n}"), format!("dk-wrap-{n}")));
            2
        } else {
            1
        };
        for i in 0..self.before {
            out.push((level, format!("Before {i}"), format!("dk-before-{n}-{i}")));
        }
        out.push((level, format!("Block {n}"), format!("dk-block-{n}")));
        self.subtree(n, level + 1, &mut Vec::new(), &mut out);
        for i in 0..self.after {
            out.push((level, format!("After {i}"), format!("dk-after-{n}-{i}")));
        }
        out
    }

    fn subtree(
        &self,
        n: usize,
        level: usize,
        path: &mut Vec<usize>,
        out: &mut Vec<(usize, String, String)>,
    ) {
        if path.len() == self.depth {
            return;
        }
        for i in 0..self.fan {
            path.push(i);
            let (title, id) = if path.iter().all(|p| *p == 0) && path.len() == 1 {
                (format!("Child {n}"), format!("dk-child-{n}"))
            } else {
                let key: Vec<String> = path.iter().map(usize::to_string).collect();
                (
                    format!("Sub {}", key.join(".")),
                    format!("dk-sub-{n}-{}", key.join("-")),
                )
            };
            out.push((level, title, id));
            self.subtree(n, level + 1, path, out);
            path.pop();
        }
    }

    /// Every block of page `n`, as `block:` ids.
    pub(crate) fn block_ids(&self, n: usize) -> Vec<String> {
        self.headlines(n)
            .into_iter()
            .map(|(_, _, id)| format!("block:{id}"))
            .collect()
    }

    /// The org file of page `n` in this shape, named as [`page_file`] names it.
    pub(crate) fn page_file(&self, n: usize) -> (String, String) {
        let mut content = format!("#+TITLE: Dk{n}\n#+ID: {}\n", page_id(n));
        for (level, title, id) in self.headlines(n) {
            content.push_str(&format!(
                "{} {title}\n:PROPERTIES:\n:ID: {id}\n:END:\n",
                "*".repeat(level)
            ));
        }
        (format!("Dk{n}.org"), content)
    }
}

/// Weighted to the shared block being its parent's only child: siblings hide
/// a lost container write.
pub(crate) fn any_page_shape() -> impl Strategy<Value = PageShape> {
    any_page_shape_of_depth(1..=2)
}

/// [`any_page_shape`] with the subtree depth drawn from `depth`; depth 0
/// shares a leaf, which has no [`child_id`].
pub(crate) fn any_page_shape_of_depth(
    depth: std::ops::RangeInclusive<usize>,
) -> impl Strategy<Value = PageShape> {
    let siblings = || prop_oneof![2 => Just(0usize), 1 => 1..=2usize];
    (siblings(), siblings(), any::<bool>(), depth, 1..=2usize).prop_map(
        |(before, after, under_block, depth, fan)| PageShape {
            before,
            after,
            under_block,
            depth,
            fan,
        },
    )
}

/// Fails unless `text` is a headline or body line of some org file of the
/// vault: a file-equals-render oracle passes when both sides leave the edit
/// out.
pub(crate) async fn text_on_disk(env: &TestEnvironment, text: &str) -> Result<(), String> {
    let root = env.org_file_path("");
    let scanned = env
        .org_fs
        .scan_directory(&root)
        .await
        .map_err(|e| format!("scan {}: {e}", root.display()))?;
    for file in &scanned.files {
        let disk = env
            .org_fs
            .read_to_string(file)
            .await
            .map_err(|e| format!("read {}: {e}", file.display()))?;
        if disk
            .lines()
            .any(|line| line.trim_start_matches('*').trim() == text)
        {
            return Ok(());
        }
    }
    Err(format!(
        "the edited text {text:?} is a line of no org file of the vault: {:?}",
        scanned.files
    ))
}

pub(crate) async fn share(env: &TestEnvironment, page: usize) -> anyhow::Result<()> {
    share_id(env, &format!("block:{}", page_id(page))).await
}

pub(crate) async fn share_id(env: &TestEnvironment, id: &str) -> anyhow::Result<()> {
    let params: HashMap<String, Value> =
        [("id", id.to_string()), ("retention", "none".to_string())]
            .into_iter()
            .map(|(k, v)| (k.to_string(), Value::String(v)))
            .collect();
    env.execute_operation("tree", "share_subtree", params).await
}

/// What a test shares: a whole page, or the block under it (its mount is then
/// a block inside the page).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShareTarget {
    Page,
    Block,
}

/// Weighted to the block share, so a run whose page-share draws hit their
/// known-red row still completes its floor of draws.
pub(crate) fn any_share_target() -> impl Strategy<Value = ShareTarget> {
    prop_oneof![1 => Just(ShareTarget::Page), 3 => Just(ShareTarget::Block)]
}

/// When a boot's held share rehydration is let go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReleasePoint {
    /// As soon as the boot reaches the rehydration.
    AtOnce,
    /// Once the file sync is at rest, or at once when it did not start before
    /// the rehydration.
    AfterFileSyncRests,
}

pub(crate) fn any_release_point() -> impl Strategy<Value = ReleasePoint> {
    prop_oneof![
        Just(ReleasePoint::AtOnce),
        Just(ReleasePoint::AfterFileSyncRests),
    ]
}

/// A user edit after a boot, on the page with this index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PageEdit {
    /// Rewrite the child of the page's block.
    Content { page: usize },
    /// Add a block under the page's block.
    Child { page: usize },
}

pub(crate) fn any_page_edit(pages: usize) -> impl Strategy<Value = PageEdit> {
    (0..pages, any::<bool>()).prop_map(|(page, child)| {
        if child {
            PageEdit::Child { page }
        } else {
            PageEdit::Content { page }
        }
    })
}

/// The text that a file has to have: Holon's own without the mark of the share,
/// which no file shows. A shared text without the mark lost its share.
fn file_text(in_holon: &str, shared: bool) -> Result<String, String> {
    let mark = in_holon
        .split_inclusive('\n')
        .find(|line| line.starts_with(":shared-tree-id: "));
    match (mark, shared) {
        (Some(mark), true) => Ok(in_holon.replace(mark, "")),
        (None, false) => Ok(in_holon.to_string()),
        (None, true) => Err(format!("LOST ITS SHARE in Holon:\n{in_holon}")),
        (Some(_), false) => Err(format!("is in a share that nobody made:\n{in_holon}")),
    }
}

/// Fixed rows: the oracle itself has no input but its text.
#[test]
fn file_text_finds_a_lost_share() {
    let marked = "* a\n:PROPERTIES:\n:ID: a\n:shared-tree-id: s1\n:END:\n";
    let plain = "* a\n:PROPERTIES:\n:ID: a\n:END:\n";
    assert_eq!(file_text(marked, true).as_deref(), Ok(plain));
    assert_eq!(file_text(plain, false).as_deref(), Ok(plain));
    assert!(file_text(plain, true).is_err(), "the share is lost");
    assert!(file_text(marked, false).is_err(), "nobody shared it");
    let of_two = format!("{marked}{}", marked.replace("s1", "s2"));
    let of_two = file_text(&of_two, true).expect("it has a mark");
    assert!(of_two.contains(":shared-tree-id: s2"), "{of_two}");
}

/// Each of `pages` has an org file equal to the write-back render of its
/// document. `shared` names the pages that are shared as a whole.
pub(crate) async fn files_match_store(
    env: &TestEnvironment,
    pages: impl IntoIterator<Item = usize>,
    shared: impl Fn(usize) -> bool,
) -> Result<(), String> {
    let renderer = env
        .injector()
        .expect("a started session has an injector")
        .resolve::<holon_filesystem::WritebackRenderer>();
    for n in pages {
        let (file, _) = page_file(n);
        let path = env.org_file_path(&file);
        let disk = env
            .org_fs
            .read_to_string(&path)
            .await
            .map_err(|e| format!("read {file}: {e}"))?;
        let doc = EntityUri::parse(&format!("block:{}", page_id(n)))
            .map_err(|e| format!("page uri of {file}: {e:#}"))?;
        let rendered = renderer
            .render_document(&doc, &path)
            .await
            .map_err(|e| format!("render {doc}: {e:#}"))?;
        let role = if shared(n) { " (shared)" } else { "" };
        let expected = file_text(&rendered.text, shared(n)).map_err(|e| format!("{file} {e}"))?;
        if expected != disk {
            return Err(format!(
                "{file}{role} differs from the store's render.\n--- disk\n{disk}\n--- store\n{expected}"
            ));
        }
    }
    Ok(())
}

/// Every authored block of `pages` is a headline of exactly one org file,
/// every page file equals the store's render, and the container file
/// `Dk<shared_page>/Shared tree (<stid>).org` of each of `block_shares` equals
/// the store's render of its container. `shape` is the shared page's shape;
/// the other pages are [`PageShape::nested`].
pub(crate) async fn vault_on_disk(
    ctx: &TestEnvironment,
    pages: std::ops::Range<usize>,
    shared_page: usize,
    shape: &PageShape,
    block_shares: &[String],
) -> Result<(), String> {
    let mut problems = Vec::new();
    let root = ctx.org_file_path("");
    let scanned = ctx
        .org_fs
        .scan_directory(&root)
        .await
        .map_err(|e| format!("scan {}: {e}", root.display()))?;

    for shared in block_shares {
        let rows = ctx
            .query_sql(&format!(
                "SELECT c.id, c.content FROM block_raw b JOIN block_raw c ON c.id = b.parent_id \
                 WHERE b.id = '{shared}'"
            ))
            .await
            .map_err(|e| format!("read the container of {shared}: {e:#}"))?;
        let [row] = rows.as_slice() else {
            return Err(format!("{shared} has no single parent row: {rows:?}"));
        };
        let field = |key: &str| {
            row.get(key)
                .and_then(|v| v.as_string())
                .map(str::to_string)
                .ok_or_else(|| format!("the container row of {shared} has no {key}: {row:?}"))
        };
        let container = EntityUri::parse(&field("id")?)
            .map_err(|e| format!("container id of {shared}: {e:#}"))?;
        let title = field("content")?;
        let path = ctx.org_file_path(&format!("Dk{shared_page}/{title}.org"));
        match ctx.org_fs.read_to_string(&path).await {
            Err(e) => problems.push(format!(
                "the container file {} is MISSING ({e}); vault files: {:?}",
                path.display(),
                scanned.files
            )),
            Ok(disk) => {
                let rendered = ctx
                    .injector()
                    .expect("a started session has an injector")
                    .resolve::<holon_filesystem::WritebackRenderer>()
                    .render_document(&container, &path)
                    .await
                    .map_err(|e| format!("render {container}: {e:#}"))?;
                match file_text(&rendered.text, true) {
                    Ok(expected) if expected == disk => {}
                    Ok(expected) => problems.push(format!(
                        "the container file {} differs from the store's render.\n--- disk\n{disk}\n--- store\n{expected}",
                        path.display()
                    )),
                    Err(e) => problems.push(format!("the container file {} {e}", path.display())),
                }
            }
        }
    }

    let mut homes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for file in &scanned.files {
        let raw = ctx
            .org_fs
            .read_to_string(file)
            .await
            .map_err(|e| format!("read {}: {e}", file.display()))?;
        let parsed = holon_orgmode::parse_org_file(file, &raw, &EntityUri::no_parent(), &root)
            .map_err(|e| format!("parse {}: {e:#}", file.display()))?;
        for block in parsed.blocks {
            homes
                .entry(block.id.to_string())
                .or_default()
                .push(file.display().to_string());
        }
    }
    for n in pages.clone() {
        let ids = if n == shared_page {
            shape.block_ids(n)
        } else {
            PageShape::nested().block_ids(n)
        };
        for id in ids {
            match homes.get(&id).map(Vec::as_slice) {
                Some([_]) => {}
                files => problems.push(format!(
                    "{id} is in {} org files, not one: {files:?}",
                    files.map_or(0, <[String]>::len)
                )),
            }
        }
    }

    if let Err(e) =
        files_match_store(ctx, pages, |n| n == shared_page && block_shares.is_empty()).await
    {
        problems.push(e);
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("\n"))
    }
}
