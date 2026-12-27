//! A file without an id that carries the name of a page appears in a vault.
//! After the next boot the page still has every block, and it has only its own
//! lines.
//!
//! An example and not a property test: `sync_controller_mutation_pbt` draws the
//! input space on one store, and each case here runs the app in two vaults.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use holon_api::OpOrigin;
use holon_api::StorageEntity;
use holon_api::Value;
use holon_api::repository::CoreOperations as _;
use holon_api::repository::Traversal;
use holon_conditions::ConditionBus;
use holon_filesystem::FileSystem as _;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;
use holon_loro::iroh_sync_adapter::SharedTreeSyncManager;
use holon_loro::loro_backend::LoroBackend;
use holon_loro::loro_share_backend::LoroShareBackend;
use holon_loro::loro_share_backend::SettleScope;
use holon_loro::share_identity::IdentitySlot;
use holon_loro::shared_tree::SharedTreeId;
use holon_loro::shared_tree::SharedTreeStore;

const HANG: Duration = Duration::from_secs(60);

const PAGE: &str = "block:notes-page";
const PAGE_BLOCKS: [&str; 3] = ["block:note-1", "block:note-2", "block:note-3"];
const PAGE_ORG: &str = "#+ID: notes-page\n\
     * First note\n:PROPERTIES:\n:ID: note-1\n:END:\n\
     ** Nested note\n:PROPERTIES:\n:ID: note-2\n:END:\n\
     * Last note\n:PROPERTIES:\n:ID: note-3\n:END:\n";
const PAGE_LINE: &str = "First note";
const NEW_LINE: &str = "A line of another file";

/// What the user did to vault A, and whether Holon ran then.
#[derive(Debug)]
struct Case {
    running: bool,
    page_file: &'static str,
    moved_to: Option<&'static str>,
    /// The user renames the page to this in Holon after `new_file` is there.
    retitled: Option<&'static str>,
    new_file: &'static str,
}

const CASES: [Case; 4] = [
    Case {
        running: true,
        page_file: "Notes.org",
        moved_to: Some("Old/Notes.org"),
        retitled: None,
        new_file: "Notes.org",
    },
    Case {
        running: true,
        page_file: "Page.org",
        moved_to: None,
        retitled: Some("Notes"),
        new_file: "Notes.org",
    },
    Case {
        running: false,
        page_file: "Notes.org",
        moved_to: Some("Page.org"),
        retitled: None,
        new_file: "Notes.org",
    },
    // Two spaces: names that differ only in spacing name one page.
    Case {
        running: false,
        page_file: "My notes.org",
        moved_to: None,
        retitled: None,
        new_file: "My  notes.org",
    },
];

const INBOX: &str = "block:own-inbox";
const INBOX_ORG: &str = "#+TITLE: Inbox\n#+ID: own-inbox-page\n\
     * Received notes\n:PROPERTIES:\n:ID: own-inbox\n:END:\n";

async fn boot(
    rt: &Arc<tokio::runtime::Runtime>,
    file: &str,
    content: &str,
) -> anyhow::Result<TestEnvironment> {
    let env = TestEnvironmentBuilder::new()
        .with_org_file(file, content)
        .build(rt.clone())
        .await?;
    injector(&env)
        .resolve::<Arc<IdentitySlot>>()
        .loaded()
        .await
        .map_err(|e| anyhow::anyhow!("the first boot mints a key: {e}"))?;
    env.settle().await;
    Ok(env)
}

fn injector(env: &TestEnvironment) -> &fluxdi::Injector {
    env.injector().expect("a started session has an injector")
}

async fn shares(env: &TestEnvironment) -> Arc<LoroShareBackend> {
    (*injector(env).resolve_async::<Arc<LoroShareBackend>>().await).clone()
}

/// Run a `tree` operation and parse its JSON response. The response holds a
/// secret, so no failure message prints it.
pub(crate) async fn tree_op(
    env: &TestEnvironment,
    op: &str,
    params: &[(&str, &str)],
) -> serde_json::Value {
    let params: StorageEntity = params
        .iter()
        .map(|(k, v)| ((*k).into(), Value::String((*v).to_string())))
        .collect();
    let outcome = env
        .engine()
        .execute_operation(&"tree".to_string().into(), op, params, OpOrigin::User)
        .await
        .unwrap_or_else(|e| panic!("{op}: {e:#}"));
    let response = outcome.response.as_ref().and_then(Value::as_string);
    serde_json::from_str(response.unwrap_or_else(|| panic!("{op} returned no response")))
        .unwrap_or_else(|e| panic!("{op}'s response is not JSON: {e}"))
}

async fn settle(env: &TestEnvironment) {
    tokio::time::timeout(
        HANG,
        shares(env)
            .await
            .wait_for_workers_idle(SettleScope::IncludingSync),
    )
    .await
    .expect("the workers hang");
    env.settle().await;
}

/// Sync from vault A, which pushes and pulls in one round. Fails when vault B
/// is not reached: the test would then pass because nothing was delivered.
pub(crate) async fn exchange(a: &TestEnvironment, b: &TestEnvironment, tree: &SharedTreeId) {
    settle(a).await;
    let reached = tokio::time::timeout(HANG, shares(a).await.sync_with_peers(tree))
        .await
        .expect("the sync hangs")
        .unwrap_or_else(|e| panic!("the sync: {e:#}"));
    println!("[exchange] synced with {reached}");
    assert!(reached > 0, "the sync reached nothing");
    settle(b).await;
    settle(a).await;
}

async fn loro(env: &TestEnvironment) -> LoroBackend {
    let global = env
        .doc_store()
        .expect("the session runs the Loro store")
        .read()
        .await
        .get_doc(holon_loro::DocScope::Global)
        .await
        .expect("the global doc");
    let trees = (*injector(env).resolve::<Arc<SharedTreeSyncManager>>()).clone();
    LoroBackend::from_document(global, Arc::new(holon_api::SystemClock))
        .with_shared_trees(trees as Arc<dyn SharedTreeStore>)
}

/// The blocks of the page in the Loro authority and in the SQL rows.
async fn page_blocks(env: &TestEnvironment) -> (BTreeSet<&'static str>, BTreeSet<&'static str>) {
    let loro = loro(env).await;
    let mut in_loro = BTreeSet::new();
    let mut in_sql = BTreeSet::new();
    for id in PAGE_BLOCKS {
        match loro.get_block(id).await {
            Ok(_) => {
                in_loro.insert(id);
            }
            Err(holon_api::ApiError::BlockNotFound { .. }) => {}
            Err(e) => panic!("read {id}: {e}"),
        }
        let rows = env
            .query_sql(&format!("SELECT id FROM block_raw WHERE id = '{id}'"))
            .await
            .unwrap_or_else(|e| panic!("query {id}: {e:#}"));
        if !rows.is_empty() {
            in_sql.insert(id);
        }
    }
    (in_loro, in_sql)
}

/// Where `app` holds `text`: the Loro authority, the SQL rows, the vault.
async fn places(app: &TestEnvironment, text: &str) -> Vec<String> {
    let mut held = Vec::new();
    let blocks = loro(app)
        .await
        .get_all_blocks(Traversal::ALL)
        .await
        .unwrap_or_else(|e| panic!("read the Loro blocks: {e}"));
    if blocks.iter().any(|b| b.content.contains(text)) {
        held.push("Loro".to_string());
    }
    let rows = app
        .query_sql(&format!(
            "SELECT id FROM block_raw WHERE content LIKE '%{text}%'"
        ))
        .await
        .unwrap_or_else(|e| panic!("query the rows with {text:?}: {e:#}"));
    if !rows.is_empty() {
        held.push("SQL".to_string());
    }
    let scanned = app
        .org_fs
        .scan_directory(&app.org_file_path(""))
        .await
        .expect("scan the vault");
    for file in scanned.files {
        let bytes = app
            .org_fs
            .read(&file)
            .await
            .unwrap_or_else(|e| panic!("read {}: {e}", file.display()));
        if String::from_utf8_lossy(&bytes).contains(text) {
            held.push("files".to_string());
            break;
        }
    }
    held
}

/// What is wrong when the line of the new file is neither in a page of its
/// own nor told in a notice that names both files.
async fn new_line_is_silent(
    app: &TestEnvironment,
    page_file: &str,
    new_file: &str,
) -> Option<String> {
    let told = notices(app);
    let names_both = |c: &String| c.contains(page_file) && c.contains(new_file);
    let held = places(app, NEW_LINE).await;
    (held != ["Loro", "SQL", "files"] && !told.iter().any(names_both)).then(|| {
        format!("the new file's line is only in {held:?}, and no notice names both files: {told:?}")
    })
}

fn notices(a: &TestEnvironment) -> Vec<String> {
    injector(a)
        .resolve::<Arc<ConditionBus>>()
        .current()
        .into_iter()
        .map(|c| format!("{}: {:?}", c.subject, c.reason))
        .collect()
}

async fn change_vault(a: &TestEnvironment, case: &Case) {
    if let Some(moved_to) = case.moved_to {
        let to = a.org_file_path(moved_to);
        a.org_fs
            .mkdir_all(to.parent().expect("a vault file has a folder"));
        a.org_fs
            .rename(&a.org_file_path(case.page_file), &to)
            .await
            .expect("move the page's file");
        if case.running {
            a.settle().await;
        }
    }
    a.write_org_file(case.new_file, &format!("* {NEW_LINE}\n"))
        .await
        .expect("write the new file");
    if case.running {
        a.settle().await;
    }
    if let Some(title) = case.retitled {
        a.update_block_content(PAGE, title)
            .await
            .expect("rename the page in Holon");
        a.settle().await;
    }
}

/// The broken properties of one case.
async fn check(rt: &Arc<tokio::runtime::Runtime>, case: &Case) -> Vec<String> {
    let whole = BTreeSet::from(PAGE_BLOCKS);
    let mut a = boot(rt, case.page_file, PAGE_ORG)
        .await
        .expect("boot vault A");
    let b = boot(rt, "Inbox.org", INBOX_ORG)
        .await
        .expect("boot vault B");

    let answer = tree_op(&a, "share_subtree", &[("id", PAGE), ("retention", "none")]).await;
    let tree: SharedTreeId =
        serde_json::from_value(answer["shared_tree_id"].clone()).expect("the tree's id");
    let ticket = answer["ticket"].as_str().expect("a ticket");
    tree_op(
        &b,
        "accept_shared_subtree",
        &[("parent_id", INBOX), ("ticket", ticket)],
    )
    .await;
    exchange(&a, &b, &tree).await;
    for (side, app) in [("A", &a), ("B", &b)] {
        assert_eq!(
            page_blocks(app).await,
            (whole.clone(), whole.clone()),
            "{case:?}: precondition: vault {side} holds the page (Loro, SQL)"
        );
    }

    assert_eq!(
        places(&b, PAGE_LINE).await,
        ["Loro", "SQL", "files"],
        "{case:?}: precondition: a line of the page is in every place of vault B"
    );

    if case.running {
        change_vault(&a, case).await;
    }
    a.stop_app().await.expect("stop the app");
    if !case.running {
        change_vault(&a, case).await;
    }
    a.start_app(true).await.expect("restart the app");
    exchange(&a, &b, &tree).await;

    let in_a = page_blocks(&a).await;
    let in_b = page_blocks(&b).await;
    println!("[after restart] vault A (Loro, SQL): {in_a:?}");
    println!("[after restart] vault B (Loro, SQL): {in_b:?}");

    let mut broken = Vec::new();
    let found = places(&b, NEW_LINE).await;
    if !found.is_empty() {
        broken.push(format!(
            "{case:?}: the page has the line of the new file, in {found:?}"
        ));
    }
    let page_file = case.moved_to.unwrap_or(case.page_file);
    if let Some(silent) = new_line_is_silent(&a, page_file, case.new_file).await {
        broken.push(format!("{case:?}: {silent}"));
    }
    for (side, held) in [("B", in_b), ("A", in_a)] {
        if held != (whole.clone(), whole.clone()) {
            broken.push(format!(
                "{case:?}: the page lost blocks in vault {side}, it holds (Loro, SQL) {held:?}"
            ));
        }
    }
    broken
}

#[test]
fn a_file_with_a_pages_name_leaves_the_page_whole() {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let mut broken = Vec::new();
    for case in &CASES {
        println!("[case] {case:?}");
        broken.extend(rt.block_on(check(&rt, case)));
    }
    assert!(broken.is_empty(), "{broken:#?}");
}

/// Stands for the page of the folder of the page's file. Holon mints its id.
const FOLDER: &str = "the page's folder";

const REFUSED_ORG: &str = "#+ID: other-notes\n* Other line\n\
     * [#A] Broken\n:PROPERTIES:\n:priority: B\n:END:\n";

/// The page file that the user replaces in one vault by a file of another page
/// that Holon refuses, while Holon is closed there.
#[derive(Debug)]
struct RefusedCase {
    page_file: &'static str,
    root: &'static str,
    /// The replaced file is the one with this line.
    line: &'static str,
}

const WHOLE_PAGE: RefusedCase = RefusedCase {
    page_file: "My notes.org",
    root: PAGE,
    line: PAGE_LINE,
};
const PAGE_IN_A_PAGE: RefusedCase = RefusedCase {
    page_file: "Notebook/My notes.org",
    root: FOLDER,
    line: PAGE_LINE,
};
/// The file of the root block itself.
const BLOCK: RefusedCase = RefusedCase {
    page_file: "My notes.org",
    root: PAGE_BLOCKS[0],
    line: PAGE_LINE,
};
/// The file of the page around the root block, which has another name in each
/// vault.
const PAGE_AROUND_A_BLOCK: RefusedCase = RefusedCase {
    page_file: "My notes.org",
    root: PAGE_BLOCKS[0],
    line: "Last note",
};
const PAGE_AROUND_A_BLOCK_IN_B: RefusedCase = RefusedCase {
    page_file: "My notes.org",
    root: PAGE_BLOCKS[0],
    line: "Received notes",
};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Replaced {
    InA,
    InB,
}

/// The name of the one vault file that holds `line`.
async fn file_with(app: &TestEnvironment, line: &str) -> String {
    let root = app.org_file_path("");
    let scanned = app.org_fs.scan_directory(&root).await;
    let mut found = Vec::new();
    for file in scanned.expect("scan the vault").files {
        let bytes = app.org_fs.read(&file).await.expect("read a vault file");
        if String::from_utf8_lossy(&bytes).contains(line) {
            let name = file.strip_prefix(&root).expect("below the vault");
            found.push(name.display().to_string());
        }
    }
    assert_eq!(found.len(), 1, "one file holds {line:?}: {found:?}");
    found.remove(0)
}

async fn stores_with(app: &TestEnvironment, line: &str) -> Vec<String> {
    let mut places = places(app, line).await;
    places.retain(|place| place != "files");
    places
}

/// The broken properties of one case. A file without an id whose name names the
/// page comes with the refused file; it must wait, and the page keeps its
/// blocks.
async fn check_refused(
    rt: &Arc<tokio::runtime::Runtime>,
    case: &RefusedCase,
    at: Replaced,
) -> Vec<String> {
    let a = boot(rt, case.page_file, PAGE_ORG)
        .await
        .expect("boot vault A");
    // Without a title line the page has the name of its file, two words.
    let inbox = INBOX_ORG.replacen("#+TITLE: Inbox\n", "", 1);
    let b = boot(rt, "My inbox.org", &inbox)
        .await
        .expect("boot vault B");
    let root = match case.root {
        FOLDER => {
            let sql = format!("SELECT parent_id FROM block_raw WHERE id = '{PAGE}'");
            let rows = a.query_sql(&sql).await.expect("the page's row");
            rows[0]["parent_id"].as_string().expect("an id").to_string()
        }
        root => root.to_string(),
    };
    let answer = tree_op(&a, "share_subtree", &[("id", &root), ("retention", "none")]).await;
    let tree: SharedTreeId =
        serde_json::from_value(answer["shared_tree_id"].clone()).expect("the tree's id");
    let ticket = answer["ticket"].as_str().expect("a ticket");
    tree_op(
        &b,
        "accept_shared_subtree",
        &[("parent_id", INBOX), ("ticket", ticket)],
    )
    .await;
    exchange(&a, &b, &tree).await;

    let (mut app, other) = match at {
        Replaced::InA => (a, b),
        Replaced::InB => (b, a),
    };
    let blocks = (page_blocks(&app).await, page_blocks(&other).await);
    let held = stores_with(&app, case.line).await;
    assert!(
        stores_with(&other, PAGE_LINE).await.len() == 2 && held.len() == 2,
        "{case:?}: precondition: the page is in both vaults"
    );
    let page_file = file_with(&app, case.line).await;
    let name_at = page_file.rfind('/').map_or(0, |slash| slash + 1);
    let (folder, name) = page_file.split_at(name_at);
    let new_file = format!("{folder}{}", name.replacen(' ', "  ", 1));
    assert_ne!(new_file, page_file, "the page's file name has a space");

    app.stop_app().await.expect("stop the app");
    for (file, text) in [
        (&page_file, REFUSED_ORG),
        (&new_file, &format!("* {NEW_LINE}\n")),
    ] {
        let written = app.write_org_file(file, text).await;
        written.unwrap_or_else(|e| panic!("write {file}: {e:#}"));
    }
    app.start_app(true).await.expect("restart the app");
    exchange(&app, &other, &tree).await;

    let mut broken = Vec::new();
    let now = (page_blocks(&app).await, page_blocks(&other).await);
    if now != blocks {
        broken.push(format!(
            "{case:?} {at:?}: the blocks of the page were {blocks:?} and are {now:?}"
        ));
    }
    let now = stores_with(&app, case.line).await;
    if now != held {
        broken.push(format!(
            "{case:?} {at:?}: the line of the page is only in {now:?}"
        ));
    }
    let found = places(&other, NEW_LINE).await;
    if !found.is_empty() {
        broken.push(format!(
            "{case:?} {at:?}: the page has the line of the new file, in {found:?}"
        ));
    }
    if let Some(silent) = new_line_is_silent(&app, &page_file, &new_file).await {
        broken.push(format!("{case:?} {at:?}: {silent}"));
    }
    let refused = app.org_fs.read(&app.org_file_path(&page_file)).await;
    if refused.expect("read the refused file") != REFUSED_ORG.as_bytes() {
        broken.push(format!("{case:?} {at:?}: the refused file changed"));
    }
    broken
}

fn assert_refused_cases(cases: &[RefusedCase], at: Replaced) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let mut broken = Vec::new();
    for case in cases {
        println!("[case] {case:?} {at:?}");
        broken.extend(rt.block_on(check_refused(&rt, case, at)));
    }
    assert!(broken.is_empty(), "{broken:#?}");
}

#[test]
fn a_page_waits_while_a_refused_file_has_its_place_1() {
    let cases = [WHOLE_PAGE, PAGE_IN_A_PAGE, BLOCK, PAGE_AROUND_A_BLOCK];
    assert_refused_cases(&cases, Replaced::InA);
}

#[test]
fn a_page_waits_while_a_refused_file_has_its_place_2() {
    let cases = [WHOLE_PAGE, PAGE_IN_A_PAGE, BLOCK, PAGE_AROUND_A_BLOCK_IN_B];
    assert_refused_cases(&cases, Replaced::InB);
}
