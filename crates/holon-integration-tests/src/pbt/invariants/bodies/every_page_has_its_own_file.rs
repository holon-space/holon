//! `inv-every-page-has-its-own-file` — every block the reference models as a
//! `Page` doc-root must own EXACTLY ONE file on disk after settle: a `.org`
//! file whose `#+ID:` header equals the page's bare id. Neither zero (a
//! FILELESS page — content lives only in the store and vanishes on
//! store-rebuild-from-disk: the core Fork B bug, BugFunnel row 137) nor more
//! than one (a DOUBLE-HOMED page — the same id `#+ID:`-rooting two files, a
//! duplicate/split-identity hazard) is allowed.
//!
//! The file is the one production derives from the reference's titles: a page
//! that got another title has a renamed file, and its child pages' files lie in
//! the renamed folder. Titles are compared by `PageTitleKey`: a file or folder
//! that keeps another spelling of the same title is accepted.
//!
//! The converse holds too: every file on disk roots a block the reference
//! holds. A deleted page leaves no file behind, neither one that still carries
//! its `#+ID:` nor an emptied one.
//!
//! @pbt oracle correspondence
//! @pbt covers page materialization — every ref `Page` doc-root owns exactly
//!   one `#+ID:`-rooted file (not fileless, not double-homed), and every file
//!   roots a block the ref holds
//! @pbt slips-if-removed a nested page stays store-only (fileless, row 137) and
//!   vanishes on store-rebuild-from-disk, or double-homes across two files and
//!   splits its identity, or a deleted page's file stays in the vault
//!
//! This is the materialization-side twin of
//! `inv-companion-has-no-child-page-headings`: the companion oracle asserts the
//! *inlining* file de-inlines a child page; THIS oracle asserts the child page
//! then lands in its OWN file. Together they pin the whole
//! de-inline↔materialize convergence (Fork B B1 / 07-12 doc §5).
//!
//! ## Page authority (OQ1: `is_page()` is the sole predicate)
//!
//! The page set is taken from the reference via `is_page_block` over
//! `all_non_seed_block_ids` — the same authority the companion twin uses.
//! `all_non_seed_block_ids` already excludes sentinel/`no_parent`-doc'd seed
//! blocks (root shells inserted via direct SQL that own no materialized file by
//! construction), so the oracle checks exactly the pages that SHOULD have a
//! materialized file: rule-created / user-created nested pages (e.g. the
//! journal date pages under `journals`). It is inert (vacuously green) on a ref
//! that models no non-seed page, so it adds no false RED to the default
//! keystone.
//!
//! ## Detection (dependency-free line-scan, like the companion twin)
//!
//! `SutOrgRender::snapshot_org_render_pairs` hands `(path, disk, rendered)`.
//! Each file's own root id is its `#+ID:` header (bare, per ORG_SYNTAX); we
//! index files by that id and, for each ref page, count the files rooted at it.
//! `Needs SutOrgRender` (SUT disk) + `RefBlockTree` (page authority).

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use holon_api::PageTitleKey;
use holon_pbt_core::capabilities::EntityUri;
use holon_pbt_core::capabilities::RefBlockTree;
use holon_pbt_core::capabilities::RefCopies;
use holon_pbt_core::capabilities::SutOrgRender;
use holon_pbt_core::invariant::Invariant;
use holon_pbt_core::invariant::InvariantId;
use holon_pbt_core::invariant::InvariantResult;

use crate::pbt::transitions::block_to_page::page_name_chain;

pub struct InvEveryPageHasItsOwnFile;

impl InvEveryPageHasItsOwnFile {
    pub const ID: InvariantId = InvariantId("inv-every-page-has-its-own-file");
}

#[allow(async_fn_in_trait)]
impl<R, S> Invariant<R, S> for InvEveryPageHasItsOwnFile
where
    R: RefBlockTree + RefCopies,
    S: SutOrgRender,
{
    fn id(&self) -> InvariantId {
        Self::ID
    }

    async fn check(&self, ref_: &R, sut: &S) -> InvariantResult {
        let held = ref_.write_held();
        let vault_root = sut.vault_root().await;
        // Index every on-disk file by its own doc-root `#+ID:` (bare).
        let mut files_by_root: HashMap<String, Vec<String>> = HashMap::new();
        let mut violations: Vec<String> = Vec::new();
        for (path, disk, _rendered) in sut.snapshot_org_render_pairs(&Default::default()).await {
            if held.holds(std::path::Path::new(&path)) {
                continue;
            }
            if disk.trim().is_empty() {
                violations.push(format!(
                    "file `{path}` is empty: a deleted page's file stays in the vault"
                ));
            }
            if let Some(root) = file_root_id(&disk) {
                if ref_.block_content(&EntityUri::block(&root)).is_none() {
                    violations.push(format!(
                        "file `{path}` roots `#+ID: {root}`, a block the reference does not hold \
                         (a deleted page's file stays in the vault)"
                    ));
                }
                files_by_root.entry(root).or_default().push(path);
            }
        }

        for page in ref_.all_non_seed_block_ids() {
            if !ref_.is_page_block(&page) || held.blocks.contains(&page) {
                continue;
            }
            // Ids are bare on disk; `EntityUri::block(bare)` <-> `page` scheme.
            let bare = page.id();
            match files_by_root.get(bare).map(|v| v.as_slice()) {
                None | Some([]) => violations.push(format!(
                    "page `{bare}` owns NO file (fileless — content lives only in the store; \
                     writeback must MATERIALIZE it into `…/{bare}.org`)"
                )),
                Some([file]) => match page_name_chain(ref_, &page) {
                    Some(chain) => {
                        violations.extend(misnamed_page_file(bare, &vault_root, &chain, file))
                    }
                    None => violations.push(format!(
                        "page `{bare}` owns the file `{file}`, but it or a page above it has no \
                         title"
                    )),
                },
                Some(many) => violations.push(format!(
                    "page `{bare}` is DOUBLE-HOMED across {} files {:?} (exactly one `#+ID: \
                     {bare}` file must root it)",
                    many.len(),
                    many,
                )),
            }
        }

        if violations.is_empty() {
            return InvariantResult::Ok;
        }
        InvariantResult::Fail(format!(
            "[inv-every-page-has-its-own-file] {} page(s) or file(s) not homed one to one: {:?}",
            violations.len(),
            violations.iter().take(10).collect::<Vec<_>>(),
        ))
    }
}

/// Whether `file` is the page file of `chain` below `vault_root`, with each
/// title in any spelling that has its [`PageTitleKey`].
/// shortcut: accepts a file that keeps the old spelling, until the product
/// renames a file whose title gets another spelling.
fn spells_titles(vault_root: &Path, chain: &[String], file: &str) -> bool {
    let Some(stem) = Path::new(file)
        .strip_prefix(vault_root)
        .ok()
        .and_then(|below| below.to_str()?.strip_suffix(".org"))
    else {
        return false;
    };
    let key = |part: &Path| PageTitleKey::of(part.to_str().expect("a part of a string"));
    let mut segments = Path::new(stem).components();
    // A title that holds `/` names several segments and is compared as one
    // title.
    chain.iter().all(|title| {
        let title: PathBuf = Path::new(title).components().collect();
        let held: PathBuf = segments.by_ref().take(title.components().count()).collect();
        key(&held) == key(&title)
    }) && segments.next().is_none()
}

/// What is wrong with the path of the file of a page whose titles from the
/// vault root down are `chain`.
pub fn misnamed_page_file(
    bare: &str,
    vault_root: &Path,
    chain: &[String],
    file: &str,
) -> Option<String> {
    let expected = holon_filesystem::VaultPath::page_file_from_name_chain(vault_root, chain)
        .unwrap_or_else(|e| panic!("the titles of page `{bare}` name no file: {e:#}"));
    (!spells_titles(vault_root, chain, file)).then(|| {
        format!(
            "page `{bare}` is in the file `{file}`, but its titles name `{}`",
            expected.as_path().display()
        )
    })
}

/// The file's own doc-root id: the bare value of its `#+ID:` header line, if
/// any.
pub fn file_root_id(disk: &str) -> Option<String> {
    disk.lines()
        .find_map(|l| l.trim().strip_prefix("#+ID:").map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::collections::BTreeSet;

    use holon_pbt_core::capabilities::CapRegion;

    use super::*;

    /// Minimal `RefBlockTree` modeling a fixed page set. Only the methods this
    /// invariant calls (`all_non_seed_block_ids`, `is_page_block`,
    /// `block_content`) are meaningful; the rest are inert.
    struct RefStub {
        /// Id and title.
        pages: BTreeMap<EntityUri, &'static str>,
    }
    impl RefStub {
        fn with(pages: &[(&str, &'static str)]) -> Self {
            Self {
                pages: pages
                    .iter()
                    .map(|(p, t)| (EntityUri::block(p), *t))
                    .collect(),
            }
        }
    }
    impl RefBlockTree for RefStub {
        fn block_content(&self, id: &EntityUri) -> Option<&str> {
            self.pages.get(id).copied()
        }
        fn editor_surface_text(&self, _: &EntityUri) -> String {
            unreachable!("this stub holds no text blocks")
        }
        fn is_text_block(&self, _: &EntityUri) -> bool {
            false
        }
        fn main_editable_descendants(&self) -> Vec<EntityUri> {
            Vec::new()
        }
        fn focus_root_ids(&self, _: CapRegion) -> BTreeSet<EntityUri> {
            BTreeSet::new()
        }
        fn previous_sibling(&self, _: &EntityUri) -> Option<EntityUri> {
            None
        }
        fn next_sibling(&self, _: &EntityUri) -> Option<EntityUri> {
            None
        }
        /// The page `c` lies below the page `p`; all others are at the top.
        fn parent_of(&self, id: &EntityUri) -> Option<EntityUri> {
            (id.id() == "c").then(|| EntityUri::block("p"))
        }
        fn grandparent(&self, _: &EntityUri) -> Option<EntityUri> {
            None
        }
        fn sorted_children(&self, _: &EntityUri) -> Vec<EntityUri> {
            Vec::new()
        }
        fn is_descendant_of_any(&self, _: &EntityUri, _: &BTreeSet<EntityUri>) -> bool {
            false
        }
        fn main_panel_renders(&self, _: &EntityUri) -> bool {
            false
        }
        fn owns_query_source(&self, _: &EntityUri) -> bool {
            false
        }

        fn is_layout_block(&self, _: &EntityUri) -> bool {
            false
        }
        fn is_focusable(&self, _: &EntityUri) -> bool {
            false
        }
        fn is_no_content_update(&self, _: &EntityUri) -> bool {
            false
        }
        fn is_page_block(&self, id: &EntityUri) -> bool {
            self.pages.contains_key(id)
        }
        fn all_non_seed_block_ids(&self) -> BTreeSet<EntityUri> {
            self.pages.keys().cloned().collect()
        }
    }
    impl RefCopies for RefStub {
        fn model_copies(&self) -> Vec<holon_pbt_core::capabilities::ModelCopy> {
            Vec::new()
        }
        fn write_held(&self) -> holon_pbt_core::capabilities::WriteHeld {
            Default::default()
        }
        fn crash_restore_copies(&self) -> std::collections::BTreeMap<String, Vec<Vec<String>>> {
            Default::default()
        }
    }

    struct OrgRenderStub {
        pairs: Vec<(String, String, String)>,
    }
    impl OrgRenderStub {
        fn from(files: &[(&str, &str)]) -> Self {
            Self {
                pairs: files
                    .iter()
                    .map(|(p, d)| (p.to_string(), d.to_string(), String::new()))
                    .collect(),
            }
        }
    }
    #[async_trait::async_trait(?Send)]
    impl SutOrgRender for OrgRenderStub {
        async fn snapshot_org_render_pairs(
            &self,
            _: &holon_pbt_core::capabilities::CopiesByFile,
        ) -> Vec<(String, String, String)> {
            self.pairs.clone()
        }

        async fn vault_root(&self) -> std::path::PathBuf {
            "/v".into()
        }
    }

    async fn check(pages: &[(&str, &'static str)], files: &[(&str, &str)]) -> InvariantResult {
        InvEveryPageHasItsOwnFile
            .check(&RefStub::with(pages), &OrgRenderStub::from(files))
            .await
    }

    #[tokio::test]
    async fn every_page_with_its_own_file_is_ok() {
        let r = check(
            &[("journal-2026-07-10", "2026-07-10")],
            &[("/v/2026-07-10.org", "#+ID: journal-2026-07-10\nbody\n")],
        )
        .await;
        assert!(matches!(r, InvariantResult::Ok), "got {r:?}");
    }

    #[tokio::test]
    async fn a_page_file_that_keeps_the_old_title_fails() {
        let r = check(
            &[("archive", "Archivea"), ("keeper", "Keeper")],
            &[
                ("/v/Archive.org", "#+ID: archive\n"),
                ("/v/Keeper.org", "#+ID: keeper\n"),
            ],
        )
        .await;
        match r {
            InvariantResult::Fail(m) => assert!(
                m.contains("Archive.org") && m.contains("Archivea.org") && !m.contains("Keeper"),
                "message must name only the file with the old title: {m}"
            ),
            other => panic!("a file with the old title must FAIL, got {other:?}"),
        }
    }

    /// The file that the product names for a page is right, also with another
    /// spelling of the page's or the parent's title. The file of `old_title`,
    /// and the one in the folder of `old_parent`, are not.
    fn judged_like_the_product(
        title: &'static str,
        old_title: &str,
        old_parent: &str,
    ) -> Result<(), String> {
        let respelled = holon_api::spelling::another_spelling(title);
        let respelled_parent = holon_api::spelling::another_spelling("Parent");
        let pages = [("p", "Parent"), ("c", title)];
        for (parent, held, right) in [
            ("Parent", title, true),
            ("Parent", &respelled, true),
            (&respelled_parent, title, true),
            ("Parent", old_title, false),
            (old_parent, title, false),
        ] {
            let child = holon_filesystem::VaultPath::page_file_from_name_chain(
                std::path::Path::new("/v"),
                &[parent.to_string(), held.to_string()],
            )
            .expect("the product names a file")
            .as_path()
            .to_string_lossy()
            .to_string();
            let files = [
                ("/v/Parent.org", "#+ID: p\n"),
                (child.as_str(), "#+ID: c\n"),
            ];
            let r = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(check(&pages, &files));
            if matches!(r, InvariantResult::Ok) != right {
                return Err(format!("{title:?} in {child}, right {right}: {r:?}"));
            }
        }
        Ok(())
    }

    #[test]
    fn a_page_file_is_judged_like_the_product_names_it() {
        use proptest::prelude::*;
        let mut wrong: Vec<String> = [
            ("plain", "plane", "Old"),
            ("read/write", "read", "Old"),
            ("read/write", "read /write", "Old"),
            ("read.write v1.2", "read.write v1", "Old"),
            ("MOVED", "MOVE D", "Old"),
            ("Caf\u{e9}", "Cafe", "Old"),
            ("Stra\u{df}e", "Strase", "Old"),
        ]
        .into_iter()
        .filter_map(|(t, old, old_parent)| judged_like_the_product(t, old, old_parent).err())
        .collect();
        let titles = "[a-z]{1,4}(/[a-z]{1,4}){0,2}";
        let drawn = proptest::test_runner::TestRunner::default().run(
            &(titles, titles, "[A-O][a-z]{1,4}"),
            |(title, old_title, old_parent)| {
                prop_assume!(title != old_title);
                judged_like_the_product(title.leak(), &old_title, &old_parent)
                    .map_err(TestCaseError::fail)
            },
        );
        wrong.extend(drawn.err().map(|e| e.to_string()));
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[tokio::test]
    async fn a_fileless_page_fails() {
        // The page exists in the ref but no file roots it (row 137 shape).
        let r = check(
            &[("journal-2026-07-10", "2026-07-10")],
            &[(
                "Journals.org",
                "#+ID: journals\n* 2026-07-10\n:PROPERTIES:\n:ID: journal-2026-07-10\n:END:\n",
            )],
        )
        .await;
        match r {
            InvariantResult::Fail(m) => assert!(
                m.contains("journal-2026-07-10") && m.contains("NO file"),
                "message must name the fileless page: {m}"
            ),
            other => panic!("a fileless page must FAIL, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_double_homed_page_fails() {
        let r = check(
            &[("dup", "dup")],
            &[("a/dup.org", "#+ID: dup\n"), ("b/dup.org", "#+ID: dup\n")],
        )
        .await;
        match r {
            InvariantResult::Fail(m) => assert!(m.contains("DOUBLE-HOMED"), "got {m}"),
            other => panic!("a double-homed page must FAIL, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn no_pages_and_no_files_is_vacuously_ok() {
        let r = check(&[], &[]).await;
        assert!(matches!(r, InvariantResult::Ok), "got {r:?}");
    }

    #[tokio::test]
    async fn a_file_rooting_a_block_the_ref_lacks_fails() {
        let r = check(
            &[("keeper", "Keeper")],
            &[
                ("/v/Keeper.org", "#+ID: keeper\n"),
                ("/v/Origin.org", "#+ID: origin\n"),
            ],
        )
        .await;
        match r {
            InvariantResult::Fail(m) => assert!(
                m.contains("Origin.org") && !m.contains("Keeper.org"),
                "message must name only the orphaned file: {m}"
            ),
            other => panic!("a file of a deleted page must FAIL, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_emptied_file_fails() {
        let r = check(
            &[("keeper", "Keeper")],
            &[("/v/Keeper.org", "#+ID: keeper\n"), ("/v/Origin.org", "")],
        )
        .await;
        match r {
            InvariantResult::Fail(m) => assert!(
                m.contains("Origin.org") && m.contains("empty"),
                "message must name the empty file: {m}"
            ),
            other => panic!("an emptied file must FAIL, got {other:?}"),
        }
    }
}
