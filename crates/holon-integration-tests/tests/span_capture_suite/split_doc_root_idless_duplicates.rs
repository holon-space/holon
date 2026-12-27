//! A file shows a heading with an id that stands on another page, and a line
//! without an id below that heading. Each save of such a file must take the
//! line in once: one block in the store and one line with an id in the file.
//! The fault is a new block for the line at each save, without end.
//!
//! Shape under test:
//! - `Projects/Holon.org` holds an untagged chain `Tasks` -> `Prepare personal
//!   usage` -> `Fix bugs`, so `Fix bugs` is a line of that page.
//! - `Projects/Holon/Prepare personal usage.org` is a page of its own and has
//!   the same `Fix bugs` `:ID:` as its top-level headline.
//! - `Projects/Holon/Prepare personal usage/DeleteMe.org` is a page below it,
//!   so the page has a child that is no line of it.
//!
//! Not a property test: the forms that this split needs are fixed. The copied
//! and pasted headings of the core are drawn in `holon-file-sync`.
//!
//! @pbt kind harness
//! @pbt covers split-doc-root-idless-duplicates — an ID-less headline below a
//! heading with the id of another page is taken in once, at each save (dogfood
//! 2026-07-28, BugFunnel)

use std::sync::Arc;
use std::time::Duration;

use holon_api::QueryLanguage;
use holon_api::TestClock;
use holon_filesystem::FileSystem;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;
use holon_integration_tests::polling::Probe;
use holon_integration_tests::polling::wait_until;

use crate::boot_suite::kept_copies::file_sync_notices;

fn runtime() -> Arc<tokio::runtime::Runtime> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    Arc::new(builder.build().expect("Failed to create runtime"))
}

const HOLON: &str = "11111111-1111-1111-1111-111111111111";
const TASKS: &str = "22222222-2222-2222-2222-222222222222";
/// The UNTAGGED "Prepare personal usage" headline that owns the real content.
const PPU_INLINE: &str = "33333333-3333-3333-3333-333333333333";
/// The headline both files claim; it stays under `PPU_INLINE`.
const FIXBUGS: &str = "44444444-4444-4444-4444-444444444444";
/// The page-file's declared `#+ID:` anchor — a `Page` sibling under `Holon`.
const PPU_PAGE: &str = "55555555-5555-5555-5555-555555555555";
/// The anchor's sole child, itself a page, which empties the CTE read.
const DELME: &str = "66666666-6666-6666-6666-666666666666";
/// A well-formed page whose anchor DOES own its content (the healthy control).
const HEALTHY: &str = "77777777-7777-7777-7777-777777777777";

const PROBE: &str = "Dogfood duplication probe";
const HEALTHY_PROBE: &str = "Healthy control headline";

const CHAIN_PATH: &str = "Projects/Holon.org";
const PAGE_PATH: &str = "Projects/Holon/Prepare personal usage.org";
const DELME_PATH: &str = "Projects/Holon/Prepare personal usage/DeleteMe.org";
const HEALTHY_PATH: &str = "Projects/Healthy.org";

fn chain_org() -> String {
    format!(
        "#+ID: {HOLON}\n#+TITLE: Holon\n\n\
         * Tasks\n:PROPERTIES:\n:ID: {TASKS}\n:END:\n\
         ** Prepare personal usage\n:PROPERTIES:\n:ID: {PPU_INLINE}\n:END:\n\
         *** Fix bugs\n:PROPERTIES:\n:ID: {FIXBUGS}\n:END:\n"
    )
}

fn page_org(extra: &str) -> String {
    format!(
        "#+ID: {PPU_PAGE}\n#+TITLE: Prepare personal usage\n\n\
         * Fix bugs\n:PROPERTIES:\n:ID: {FIXBUGS}\n:END:\n{extra}"
    )
}

fn delme_org() -> String {
    format!("#+ID: {DELME}\n#+TITLE: DeleteMe\n")
}

fn healthy_org() -> String {
    format!("#+ID: {HEALTHY}\n#+TITLE: Healthy\n\n* {HEALTHY_PROBE}\n")
}

/// All store block ids whose `content` equals `content` exactly, sorted.
async fn ids_with_content(env: &TestEnvironment, content: &str) -> Vec<String> {
    let rows = env
        .query(
            &format!("from block | filter content == \"{content}\" | select {{id, content}}"),
            QueryLanguage::HolonPrql,
        )
        .await
        .expect("id query failed");
    let mut ids: Vec<String> = rows
        .iter()
        .filter_map(|r| r.get("id").and_then(|v| v.as_string()).map(str::to_string))
        .collect();
    ids.sort();
    ids
}

/// The `parent_id` of the block with this exact id. Panics if absent.
async fn parent_of_id(env: &TestEnvironment, id: &str) -> String {
    let rows = env
        .query(
            &format!("from block | filter id == \"block:{id}\" | select {{id, parent_id}}"),
            QueryLanguage::HolonPrql,
        )
        .await
        .expect("parent query failed");
    assert_eq!(
        rows.len(),
        1,
        "expected exactly one block {id}, got {rows:?}"
    );
    rows[0]
        .get("parent_id")
        .and_then(|v| v.as_string())
        .map(str::to_string)
        .unwrap_or_else(|| panic!("block {id} has no parent_id: {rows:?}"))
}

async fn page_tagged(env: &TestEnvironment, id: &str) -> bool {
    let rows = env
        .query(
            &format!(
                "from block_tags | filter block_id == \"block:{id}\" | filter tag == \"Page\" | \
                 select {{block_id, tag}}"
            ),
            QueryLanguage::HolonPrql,
        )
        .await
        .expect("tag query failed");
    !rows.is_empty()
}

async fn on_disk(app: &TestEnvironment, path: &str) -> String {
    let path = app.org_file_path(path);
    let text = app.org_fs.read_to_string(&path).await;
    text.unwrap_or_else(|e| panic!("read {path:?}: {e}"))
}

/// The headline stands once in the store, and once in the file with its id.
/// Returns the id.
async fn stands_once(app: &TestEnvironment, headline: &str, path: &str) -> String {
    let ids = ids_with_content(app, headline).await;
    let file = on_disk(app, path).await;
    let [id] = ids.as_slice() else {
        panic!("{headline:?} stands as {ids:?}, not once, for the file:\n{file}");
    };
    let bare = id.strip_prefix("block:").expect("the id of a block");
    assert_eq!(
        file.matches(headline).count(),
        1,
        "{headline:?} stands once in {path}:\n{file}"
    );
    let below = file.split_once(headline).expect("counted").1;
    let own = below.split("\n*").next().expect("a split has a first part");
    assert!(
        own.contains(&format!(":ID: {bare}\n")),
        "{headline:?} has its id {bare} in {path}:\n{file}"
    );
    id.clone()
}

/// A copied line waits this long for the cut of its original. Then `Fix bugs`
/// is still the line of the chain, and the heading in `path` has an id of its
/// own, without a notice.
async fn copied_heading_gets_its_own_id(app: &TestEnvironment, clock: &TestClock, path: &str) {
    clock.jump(Duration::from_secs(30));
    let target = format!("{path} has an id of its own for its heading");
    let file = wait_until(&target, Duration::from_secs(10), || async {
        let file = on_disk(app, path).await;
        if file.contains("* Fix bugs\n:PROPERTIES:\n:ID: ") && !file.contains(FIXBUGS) {
            Probe::Reached(file)
        } else {
            Probe::NotYet(format!("{file}\n{:#?}", file_sync_notices(app)))
        }
    })
    .await
    .unwrap_or_else(|hung| panic!("{hung}"));
    app.settle().await;
    assert_eq!(on_disk(app, path).await, file, "{path} changed once more");
    assert_eq!(
        parent_of_id(app, FIXBUGS).await,
        format!("block:{PPU_INLINE}"),
        "the heading left the page that had it first"
    );
    let chain = on_disk(app, CHAIN_PATH).await;
    assert!(chain.contains(FIXBUGS), "the chain lost its line:\n{chain}");
    let notices = file_sync_notices(app);
    assert!(notices.is_empty(), "nothing is lost here: {notices:#?}");
}

/// Boot the chain, then let the page-file appear, and assert the split root
/// actually formed — so a harness break is distinguishable from the bug.
async fn split_root_env(rt: Arc<tokio::runtime::Runtime>) -> (TestEnvironment, Arc<TestClock>) {
    let clock = Arc::new(TestClock::new(1_785_196_800_000));
    let env = TestEnvironmentBuilder::new()
        .with_clock(clock.clone())
        .without_loro()
        .with_org_file(CHAIN_PATH, chain_org())
        .build(rt)
        .await
        .expect("boot");
    env.settle().await;

    let page_path = env.org_file_path(PAGE_PATH);
    let delme_path = env.org_file_path(DELME_PATH);
    env.org_fs.mkdir_all(
        delme_path
            .parent()
            .expect("DeleteMe.org path has a parent dir"),
    );
    FileSystem::write(env.org_fs.as_ref(), &delme_path, delme_org().as_bytes())
        .await
        .expect("write DeleteMe.org");
    FileSystem::write(env.org_fs.as_ref(), &page_path, page_org("").as_bytes())
        .await
        .expect("write page file");
    env.settle().await;

    assert!(
        page_tagged(&env, PPU_PAGE).await,
        "precondition: the page-file's declared anchor must be Page-tagged"
    );
    assert!(
        page_tagged(&env, DELME).await,
        "precondition: the anchor's sole child must be Page-tagged (it is what \
         empties the CTE read)"
    );
    assert_eq!(
        parent_of_id(&env, DELME).await,
        format!("block:{PPU_PAGE}"),
        "precondition: DeleteMe must be the anchor's child"
    );
    assert_eq!(
        parent_of_id(&env, FIXBUGS).await,
        format!("block:{PPU_INLINE}"),
        "precondition: the content subtree must stay under the untagged chain, \
         disjoint from the declared anchor"
    );
    (env, clock)
}

/// Save the page file with an ID-less headline below `Fix bugs`, as an editor
/// does that does not know the ids that Holon wrote. `label` is the text of
/// `Fix bugs`, so each save is a new text.
async fn save_idless(app: &TestEnvironment, label: &str) {
    let page_path = app.org_file_path(PAGE_PATH);
    let body = page_org(&format!("{label}\n** {PROBE}\n"));
    FileSystem::write(app.org_fs.as_ref(), &page_path, body.as_bytes())
        .await
        .unwrap_or_else(|e| panic!("write page file [{label}]: {e}"));
    app.settle().await;
}

#[test]
fn an_idless_line_below_a_copied_heading_stands_once_after_each_save() {
    let rt = runtime();
    rt.block_on(async {
        let (app, clock) = split_root_env(rt.clone()).await;
        for label in ["save 1", "save 2", "save 3"] {
            save_idless(&app, label).await;
            stands_once(&app, PROBE, PAGE_PATH).await;
            copied_heading_gets_its_own_id(&app, &clock, PAGE_PATH).await;
            stands_once(&app, PROBE, PAGE_PATH).await;
            let file = on_disk(&app, PAGE_PATH).await;
            assert!(
                file.contains(label),
                "the text of [{label}] is gone:\n{file}"
            );
        }
    });
}

/// The third `#+ID:`-declaring file: it claims `Fix bugs` while the store
/// routes that id to the CHAIN's document.
const THIRD_PATH: &str = "Projects/Third.org";
const THIRD_DOC: &str = "88888888-8888-4888-8888-888888888888";
const THIRD_HEADLINE: &str = "Third file own headline";

fn third_org() -> String {
    format!(
        "#+ID: {THIRD_DOC}\n#+TITLE: Third\n\n\
         * {THIRD_HEADLINE}\n:PROPERTIES:\n:ID: third-only\n:END:\n\
         * Fix bugs\n:PROPERTIES:\n:ID: {FIXBUGS}\n:END:\n"
    )
}

/// One more file with the id of `Fix bugs`: its own line is taken in, and the
/// two files that had the heading before stay as they are.
#[test]
fn a_third_file_with_the_id_is_taken_in_and_changes_no_other_file() {
    let rt = runtime();
    rt.block_on(async {
        let (app, clock) = split_root_env(rt.clone()).await;
        save_idless(&app, "contested claim").await;
        copied_heading_gets_its_own_id(&app, &clock, PAGE_PATH).await;
        let before = [
            on_disk(&app, PAGE_PATH).await,
            on_disk(&app, CHAIN_PATH).await,
        ];

        let third_path = app.org_file_path(THIRD_PATH);
        FileSystem::write(app.org_fs.as_ref(), &third_path, third_org().as_bytes())
            .await
            .expect("write Third.org");
        app.settle().await;

        let id = stands_once(&app, THIRD_HEADLINE, THIRD_PATH).await;
        assert_eq!(id, "block:third-only");
        copied_heading_gets_its_own_id(&app, &clock, THIRD_PATH).await;
        let after = [
            on_disk(&app, PAGE_PATH).await,
            on_disk(&app, CHAIN_PATH).await,
        ];
        assert_eq!(after, before, "the third file changed an other file");
    });
}

/// The control: a file whose heading is its own.
#[test]
fn healthy_doc_root_still_mints_once() {
    let rt = runtime();
    rt.block_on(async {
        let app = TestEnvironmentBuilder::new()
            .without_loro()
            .with_org_file(HEALTHY_PATH, healthy_org())
            .build(rt.clone())
            .await
            .expect("boot");
        app.settle().await;

        let first = ids_with_content(&app, HEALTHY_PROBE).await;
        assert_eq!(
            first.len(),
            1,
            "a healthy anchor must mint its ID-less headline exactly once, got {first:?}"
        );

        // Re-write the same pre-mint (still ID-less) text: the reconcile must
        // land on the existing block, not on the guard.
        FileSystem::write(
            app.org_fs.as_ref(),
            &app.org_file_path(HEALTHY_PATH),
            healthy_org().as_bytes(),
        )
        .await
        .expect("re-write healthy file");
        app.settle().await;

        let second = ids_with_content(&app, HEALTHY_PROBE).await;
        assert_eq!(
            second, first,
            "a second save of the same text takes the line in once"
        );
        stands_once(&app, HEALTHY_PROBE, HEALTHY_PATH).await;
    });
}
