//! Pages, shares and generators shared by the boot tests that restart over a
//! store holding share mounts.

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
    /// Once the org-writeback stream has given up, or at once when the boot
    /// reaches the rehydration before the stream was spawned.
    AfterWritebackOutcome,
}

pub(crate) fn any_release_point() -> impl Strategy<Value = ReleasePoint> {
    prop_oneof![
        Just(ReleasePoint::AtOnce),
        Just(ReleasePoint::AfterWritebackOutcome),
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

/// Each of `pages` has an org file equal to the write-back render of its
/// document; `shared` labels the shared pages in the failure.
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
        if rendered.text != disk {
            return Err(format!(
                "{file}{role} differs from the store's render.\n--- disk\n{disk}\n--- store\n{}",
                rendered.text
            ));
        }
    }
    Ok(())
}
