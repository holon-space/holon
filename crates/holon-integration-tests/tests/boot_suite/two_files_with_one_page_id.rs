//! A database and a vault of an earlier Holon: two files declare the page
//! `My notes` and have a file row each. Starts without Loro, and what the
//! notice tells the user to do after them, lose no text of the user.
//!
//! Runs every case of its input space, so there is nothing to draw.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use holon_conditions::ConditionKind;
use holon_conditions::RefusedFile;
use holon_filesystem::FileSystem as _;
use holon_filesystem::base_sidecar::BaseSidecars;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;
use holon_integration_tests::polling::Probe;
use holon_integration_tests::polling::wait_until;

/// A row that a Holon before the new file sync wrote has the hash of this
/// version of its renderer and the text.
const OLD_RENDERER_VERSION: &str = "2";
const TITLE_FILE: &str = "My notes.org";
const OTHER_FILE: &str = "My  notes.org";
const PAGE_ID_LINE: &str = "#+ID: own-notes\n";
const PAGE_ORG: &str = "#+ID: own-notes\n\
     * First note\n:PROPERTIES:\n:ID: own-note-1\n:END:\n\
     * Last note\n:PROPERTIES:\n:ID: own-note-2\n:END:\n";
const EDIT: &str = "Edited in Holon";
const ADDED: &str = "Added to the old file";
const LATER: &str = "Added to the refused file";
const HANG: Duration = Duration::from_secs(20);
/// Holon waits 30 seconds for the cut of a copied line before the copy becomes
/// a line of its own.
const OWN_LINES: Duration = Duration::from_secs(60);

/// The text of the file that Holon did not write last.
#[derive(Clone, Copy, Debug, PartialEq)]
enum OldText {
    /// The page before its last edit.
    Older,
    /// As `Older`, with a line that the user added while Holon was closed.
    OlderWithLine,
    /// The text of the newer file.
    Same,
}

/// What the row of that file records.
#[derive(Clone, Copy, Debug, PartialEq)]
enum OldRow {
    Own,
    WithoutBase,
    /// The hash and the merge base of the newer file's text.
    OfNewer,
}

/// What the user does with the refused file.
#[derive(Clone, Copy, Debug, PartialEq)]
enum WayOut {
    /// What the notice says: delete a copy, give another file ids of its own.
    AsTold,
    /// A new page id only: the blocks still carry the ids of the page's blocks.
    PageIdOnly,
}

#[derive(Clone, Copy, Debug)]
struct Case {
    /// The file that holds the last edit of the page.
    newer: &'static str,
    text: OldText,
    row: OldRow,
    way_out: WayOut,
}

impl Case {
    fn older(&self) -> &'static str {
        match self.newer {
            TITLE_FILE => OTHER_FILE,
            _ => TITLE_FILE,
        }
    }
}

async fn start(app: &mut TestEnvironment) {
    app.start_app(true)
        .await
        .unwrap_or_else(|e| panic!("start: {e:#}"));
    app.settle().await;
}

async fn stop(app: &mut TestEnvironment) {
    let Err(e) = app.stop_app().await else {
        return;
    };
    // The page keeps "My  notes.org" while the second file has its title's
    // name.
    let said = format!("{e:#}");
    assert_eq!(
        said,
        "stop_app: shutdown: the text of Holon is not in My  notes.org \
         (the page My notes has its file name)"
    );
    let home = &texts(app).await[OTHER_FILE];
    assert!(
        home.contains(EDIT),
        "{said}, and the edit is not there: {home}"
    );
}

async fn texts(app: &TestEnvironment) -> BTreeMap<String, String> {
    let scanned = app.org_fs.scan_directory(app.org_root()).await;
    let mut texts = BTreeMap::new();
    for path in scanned.expect("scan the vault").files {
        let text = app.org_fs.read_to_string(&path).await.expect("read");
        let name = path.file_name().expect("a name").to_string_lossy();
        if text.contains("note") {
            texts.insert(name.to_string(), text);
        }
    }
    texts
}

async fn column(app: &TestEnvironment, sql: &str) -> Vec<String> {
    let rows = app.query_sql(sql).await;
    rows.unwrap_or_else(|e| panic!("{sql}: {e:#}"))
        .iter()
        .map(|row| row["found"].as_string().unwrap_or_default().to_string())
        .collect()
}

async fn rows(app: &TestEnvironment) -> Vec<String> {
    let sql = "SELECT name || ': document ' || coalesce(document_id, '') || ' hash ' || \
               substr(coalesce(content_hash, ''), 1, 8) || ' base ' || \
               substr(coalesce(base_hash, ''), 1, 8) AS found \
               FROM file WHERE name LIKE '%notes%' ORDER BY name";
    column(app, sql).await
}

/// The refused file of the two and its notice.
fn refused(app: &TestEnvironment) -> Option<RefusedFile> {
    refusals(app).into_iter().find(|file| {
        [TITLE_FILE, OTHER_FILE]
            .iter()
            .all(|name| file.reason.contains(name))
    })
}

/// The notices about a block that `name` and another file have.
fn shared_blocks(app: &TestEnvironment, name: &str) -> Vec<String> {
    reasons(app)
        .filter(|reason| matches!(reason, ConditionKind::BlockInTwoFiles { .. }))
        .map(|reason| format!("{reason:?}"))
        .filter(|notice| notice.contains(name))
        .collect()
}

fn reasons(app: &TestEnvironment) -> impl Iterator<Item = ConditionKind> {
    let bus = app
        .injector()
        .expect("injector")
        .resolve::<Arc<holon_conditions::ConditionBus>>();
    bus.current().into_iter().map(|c| c.reason)
}

fn refusals(app: &TestEnvironment) -> Vec<RefusedFile> {
    super::kept_copies::refused_files(app)
}

/// `None`: the notice does not say which of the two it is.
fn calls_it_a_copy(notice: &str) -> Option<bool> {
    let copy = notice.contains("the same text");
    (copy != notice.contains("Compare the two before")).then_some(copy)
}

/// Write the row and the merge base of one file as Holon records them after
/// it wrote `text`.
async fn record(app: &TestEnvironment, name: &str, text: &str, based: bool) {
    let row = holon_api::EntityUri::file(name);
    let base = match based {
        true => BaseSidecars::new(app.org_root(), app.org_fs.clone())
            .put(&row, text)
            .await
            .expect("store the merge base"),
        false => String::new(),
    };
    let hash = BaseSidecars::hash(&format!("{}\0Store\0{text}", OLD_RENDERER_VERSION));
    let sql = format!(
        "INSERT OR REPLACE INTO file \
         (id, name, parent_id, document_id, content_hash, base_hash) \
         VALUES ('{row}', '{name}', '.', 'own-notes', '{hash}', '{base}')"
    );
    app.query_sql(&sql)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e:#}"));
}

/// Each of `lines` that is in no block and in no file.
async fn lost<'a>(app: &TestEnvironment, lines: &[&'a str]) -> Vec<&'a str> {
    let stored = column(app, "SELECT content AS found FROM block_raw").await;
    let files = texts(app).await;
    let mut lines = lines.to_vec();
    lines.retain(|line| {
        !stored.iter().any(|content| content == line)
            && !files.values().any(|text| text.contains(line))
    });
    lines
}

async fn told(app: &TestEnvironment, copy: bool) -> Result<(), String> {
    let told = wait_until("the notice follows the text", HANG, || async {
        match refused(app) {
            Some(file) if calls_it_a_copy(&file.reason) == Some(copy) => Probe::Reached(()),
            file => Probe::NotYet(format!("{file:?}")),
        }
    });
    told.await
        .map_err(|e| format!("the notice calls the file a copy is not {copy}: {e}"))
}

async fn resolve(
    app: &mut TestEnvironment,
    refused: &'static str,
    copy: bool,
    way_out: WayOut,
) -> Vec<String> {
    let mut broken = Vec::new();
    let text = texts(app).await[refused].clone();
    let page = "SELECT content AS found FROM block_raw \
                WHERE parent_id = 'block:own-notes' ORDER BY sort_key";
    let before = column(app, page).await;
    if copy {
        for (text, copy) in [(format!("{text}* {LATER}\n"), false), (text.clone(), true)] {
            app.write_org_file(refused, &text).await.expect("write");
            if let Err(e) = told(app, copy).await {
                broken.push(e);
                return broken;
            }
        }
        app.org_fs
            .remove_file(&app.org_file_path(refused))
            .expect("delete the copy");
    } else {
        let mut own = text.replace(PAGE_ID_LINE, "#+ID: own-copy\n");
        assert_ne!(own, text, "the file names the page");
        if way_out == WayOut::AsTold {
            for id in ["own-note-1", "own-note-2"] {
                own = own.replace(&format!(":PROPERTIES:\n:ID: {id}\n:END:\n"), "");
            }
            assert!(!own.contains("own-note"), "{own}");
        }
        app.write_org_file(refused, &own).await.expect("write");
    }
    app.settle().await;
    if way_out == WayOut::PageIdOnly && !copy {
        let own = "SELECT content AS found FROM block_raw WHERE parent_id = 'block:own-copy'";
        let app: &TestEnvironment = app;
        let shown = wait_until(
            "the copied lines are in the own page",
            OWN_LINES,
            || async {
                let own = column(app, own).await;
                let mut lines = text.lines().filter_map(|line| line.strip_prefix("* "));
                match lines.all(|line| own.iter().any(|content| content == line)) {
                    true => Probe::Reached(()),
                    false => Probe::NotYet(format!("{own:?}")),
                }
            },
        );
        if let Err(e) = shown.await {
            broken.push(format!("{e}"));
        }
        app.settle().await;
    }
    for moment in ["after the user's change", "after one more start"] {
        println!(
            "[{moment}] {:#?} {:?} {:?}",
            texts(app).await,
            rows(app).await,
            column(
                app,
                "SELECT parent_id || ': ' || content AS found FROM block_raw \
                 WHERE parent_id LIKE '%own-%'"
            )
            .await
        );
        let now = column(app, page).await;
        if now != before {
            broken.push(format!("{moment}: the page has {now:?}, not {before:?}"));
        }
        if !copy {
            let own = "SELECT content AS found FROM block_raw WHERE parent_id = 'block:own-copy'";
            let own = column(app, own).await;
            let lines = text.lines().filter_map(|line| line.strip_prefix("* "));
            let missing: Vec<&str> = lines
                .filter(|line| !own.iter().any(|content| content == line))
                .collect();
            let file = texts(app).await[refused].clone();
            let notices = shared_blocks(app, refused);
            println!("[{moment}] not in Holon: {missing:?}, notices: {notices:?}");
            if missing.iter().any(|line| !file.contains(line)) {
                broken.push(format!(
                    "{moment}: the file lost one of {missing:?}: {file}"
                ));
            }
            let told = match way_out {
                WayOut::AsTold => 0,
                WayOut::PageIdOnly => notices.len(),
            };
            if missing.len() > told {
                broken.push(format!(
                    "{moment}: {missing:?} is not in the own page {own:?}, notices: {notices:?}"
                ));
            }
        }
        if moment == "after the user's change" {
            stop(app).await;
            start(app).await;
        }
    }
    broken
}

async fn check(rt: &Arc<tokio::runtime::Runtime>, case: Case) -> Vec<String> {
    let mut app = TestEnvironmentBuilder::new()
        .with_org_file(TITLE_FILE, PAGE_ORG)
        .without_loro()
        .build(rt.clone())
        .await
        .unwrap_or_else(|e| panic!("{case:?}: first boot: {e:#}"));
    app.settle().await;
    let before_edit = texts(&app).await[TITLE_FILE].clone();
    app.update_block_content("own-note-1", EDIT)
        .await
        .expect("edit in Holon");
    app.settle().await;
    let new = texts(&app).await[TITLE_FILE].clone();
    assert!(new.contains(EDIT), "the edit is in the file: {new}");
    let old = match case.text {
        OldText::Same => new.clone(),
        OldText::Older | OldText::OlderWithLine => before_edit,
    };
    // A running session owes the row of a file that it wrote until it stops.
    stop(&mut app).await;
    start(&mut app).await;
    record(&app, case.newer, &new, true).await;
    let recorded = match case.row {
        OldRow::Own | OldRow::WithoutBase => &old,
        OldRow::OfNewer => &new,
    };
    record(
        &app,
        case.older(),
        recorded,
        case.row != OldRow::WithoutBase,
    )
    .await;
    println!("[state] {:?}", rows(&app).await);
    stop(&mut app).await;
    let added = match case.text {
        OldText::OlderWithLine => format!("* {ADDED}\n"),
        OldText::Older | OldText::Same => String::new(),
    };
    app.write_org_file(case.newer, &new).await.expect("write");
    app.write_org_file(case.older(), &format!("{old}{added}"))
        .await
        .expect("write");
    let mut lines = vec![EDIT, "Last note"];
    if case.text == OldText::OlderWithLine {
        lines.push(ADDED);
    }

    let mut broken = Vec::new();
    // The refused file, when its notice is right.
    let mut waiting = None;
    for moment in ["first start", "second start"] {
        start(&mut app).await;
        let files = texts(&app).await;
        let copy = files[TITLE_FILE] == files[OTHER_FILE];
        let file = refused(&app);
        println!(
            "[{moment}] {:#?} {:?} {file:?}",
            texts(&app).await,
            rows(&app).await
        );
        let lost = lost(&app, &lines).await;
        if !lost.is_empty() {
            broken.push(format!("{moment}: {lost:?} is lost"));
        }
        waiting = None;
        match file {
            None => broken.push(format!("{moment}: no notice names the two files")),
            Some(file) => {
                if calls_it_a_copy(&file.reason) != Some(copy) {
                    broken.push(format!("{moment}: the same text {copy}, not said"));
                }
                let name = [TITLE_FILE, OTHER_FILE]
                    .into_iter()
                    .find(|name| file.path.ends_with(name));
                waiting = Some((name.expect("one of the two files"), copy));
            }
        }
        if moment == "first start" {
            stop(&mut app).await;
        }
    }
    if let Some((name, copy)) = waiting {
        broken.extend(resolve(&mut app, name, copy, case.way_out).await);
        let lost = lost(&app, &lines).await;
        if !lost.is_empty() {
            broken.push(format!("after the user's change: {lost:?} is lost"));
        }
    }
    stop(&mut app).await;
    broken
}

fn check_all(row: OldRow, files: &[&'static str], way_out: WayOut) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let mut broken = Vec::new();
    for &newer in files {
        for text in [OldText::Older, OldText::OlderWithLine, OldText::Same] {
            if text == OldText::Same && way_out == WayOut::PageIdOnly {
                continue;
            }
            let case = Case {
                newer,
                text,
                row,
                way_out,
            };
            let found = rt.block_on(check(&rt, case));
            println!("[case] {case:?} broken: {found:?}");
            broken.extend(found.into_iter().map(|b| format!("{case:?}: {b}")));
        }
    }
    assert!(broken.is_empty(), "{broken:#?}");
}

#[test]
fn two_files_with_one_page_id_lose_no_text() {
    check_all(OldRow::Own, &[TITLE_FILE, OTHER_FILE], WayOut::AsTold);
}

#[test]
fn two_files_with_one_page_id_and_a_new_page_id_lose_no_text_title_newer() {
    check_all(OldRow::Own, &[TITLE_FILE], WayOut::PageIdOnly);
}

#[test]
fn two_files_with_one_page_id_and_a_new_page_id_lose_no_text_other_newer() {
    check_all(OldRow::Own, &[OTHER_FILE], WayOut::PageIdOnly);
}

#[test]
fn two_files_with_one_page_id_and_one_base_lose_no_text() {
    check_all(
        OldRow::WithoutBase,
        &[TITLE_FILE, OTHER_FILE],
        WayOut::AsTold,
    );
}

#[test]
fn two_files_with_one_page_id_and_one_base_and_a_new_page_id_lose_no_text_title_newer() {
    check_all(OldRow::WithoutBase, &[TITLE_FILE], WayOut::PageIdOnly);
}

#[test]
fn two_files_with_one_page_id_and_one_base_and_a_new_page_id_lose_no_text_other_newer() {
    check_all(OldRow::WithoutBase, &[OTHER_FILE], WayOut::PageIdOnly);
}

#[test]
fn two_files_with_one_page_id_and_one_text_recorded_lose_no_text() {
    check_all(OldRow::OfNewer, &[TITLE_FILE, OTHER_FILE], WayOut::AsTold);
}

#[test]
fn two_files_with_one_page_id_and_one_text_recorded_and_a_new_page_id_lose_no_text_title_newer() {
    check_all(OldRow::OfNewer, &[TITLE_FILE], WayOut::PageIdOnly);
}

#[test]
fn two_files_with_one_page_id_and_one_text_recorded_and_a_new_page_id_lose_no_text_other_newer() {
    check_all(OldRow::OfNewer, &[OTHER_FILE], WayOut::PageIdOnly);
}
