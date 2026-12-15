//! While Holon is closed the page's file gets another text without an id line,
//! and other files without an id get the page's name. The recorded path says
//! which of them is the page's: it is read in at once, the others are refused.
//!
//! Runs every case of its input space, so there is nothing to draw.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use holon_conditions::ConditionKind;
use holon_filesystem::FileSystem as _;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;

use super::closed_store::bases;
use super::closed_store::keep_base;

/// The first is the title of the page. The vault is read in the order of the
/// names, so a home is drawn before and after the other files.
const NAMES: [&str; 3] = ["My notes.org", "My  notes.org", "My   notes.org"];
const PAGE_ORG: &str = "#+ID: own-notes\n\
     * First note\n:PROPERTIES:\n:ID: own-note-1\n:END:\n\
     * Last note\n:PROPERTIES:\n:ID: own-note-2\n:END:\n";
const NEW_LINE: &str = "Written while closed";
const EDIT: &str = "Edited in Holon";

/// Whether the page has an edit that its file never got, and why.
#[derive(Clone, Copy, Debug, PartialEq)]
enum OnlyInHolon {
    Nothing,
    TheDiskTookNoWrites,
    HolonEndedAbruptly,
}

#[derive(Clone, Copy, Debug)]
struct Case {
    loro: bool,
    home: &'static str,
    /// Whether the row of the page's file names a merge base. A row of an
    /// older Holon does not, and then nothing tells an edit that only Holon has
    /// from a line that the user took out of the file.
    based: bool,
    only_in_holon: OnlyInHolon,
}

#[derive(Debug)]
struct Seen {
    files: BTreeMap<String, String>,
    copies: Vec<String>,
    copy_notices: usize,
    lines: Vec<String>,
    refused: Vec<(String, String)>,
}

async fn rows(app: &TestEnvironment, sql: &str) -> Vec<String> {
    let rows = app.query_sql(sql).await;
    rows.unwrap_or_else(|e| panic!("{sql}: {e:#}"))
        .iter()
        .map(|row| row["found"].as_string().unwrap_or_default().to_string())
        .collect()
}

async fn seen(app: &TestEnvironment) -> Seen {
    let scanned = app.org_fs.scan_directory(app.org_root()).await;
    let (mut files, mut copies) = (BTreeMap::new(), Vec::new());
    for path in scanned.expect("scan the vault").files {
        let name = path.file_name().expect("a name").to_string_lossy();
        if name.contains("notes") {
            let text = app.org_fs.read_to_string(&path).await.expect("read");
            match holon_core::conflict_copy::is_conflict_copy(&path) {
                true => copies.push(text),
                false => {
                    files.insert(name.to_string(), text);
                }
            }
        }
    }
    let bus = app.injector().expect("injector");
    let bus = bus.resolve::<Arc<holon_conditions::ConditionBus>>();
    let (mut copy_notices, mut refused) = (0, Vec::new());
    for condition in bus.current() {
        match condition.reason {
            ConditionKind::HolonEditOverruled { .. } => copy_notices += 1,
            ConditionKind::VaultIngestFailed(found) => {
                refused.extend(found.examples().iter().map(|file| {
                    let name = file.path.rsplit('/').next().expect("a name");
                    (name.to_string(), file.reason.clone())
                }));
            }
            _ => {}
        }
    }
    let lines = "SELECT content AS found FROM block_raw \
                 WHERE parent_id = 'block:own-notes' ORDER BY content";
    Seen {
        files,
        copies,
        copy_notices,
        lines: rows(app, lines).await,
        refused,
    }
}

async fn start(app: &mut TestEnvironment) {
    app.start_app(true)
        .await
        .unwrap_or_else(|e| panic!("start: {e:#}"));
    app.settle().await;
}

async fn stop(app: &mut TestEnvironment) {
    app.stop_app()
        .await
        .unwrap_or_else(|e| panic!("stop: {e:#}"));
}

/// Returns when the store holds the edit.
async fn edit_in_holon(app: &TestEnvironment) {
    app.update_block_content("own-note-1", EDIT)
        .await
        .expect("edit in Holon");
    let held = "SELECT content AS found FROM block_raw WHERE id = 'block:own-note-1'";
    let stored = async {
        while rows(app, held).await != [EDIT] {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), stored)
        .await
        .expect("the store holds the edit");
}

fn empty_folder(folder: &Path) {
    for entry in std::fs::read_dir(folder).expect("read the folder") {
        let path = entry.expect("an entry").path();
        match path.is_dir() {
            true => std::fs::remove_dir_all(&path),
            false => std::fs::remove_file(&path),
        }
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    }
}

fn copy_folder(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).expect("read the folder") {
        let entry = entry.expect("an entry");
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            std::fs::create_dir_all(&target).expect("make the folder");
            copy_folder(&entry.path(), &target);
        } else if entry.path().extension().is_none_or(|end| end != "tmp") {
            // Holon renames a `.tmp` file onto the stored one at any time.
            std::fs::copy(entry.path(), &target)
                .unwrap_or_else(|e| panic!("{}: {e}", target.display()));
        }
    }
}

async fn run(rt: &Arc<tokio::runtime::Runtime>, case: Case) -> Vec<String> {
    let mut builder = TestEnvironmentBuilder::new().with_org_file(NAMES[0], PAGE_ORG);
    if !case.loro {
        builder = builder.without_loro();
    }
    let mut app = builder.build(rt.clone()).await.expect("first boot");
    app.settle().await;
    stop(&mut app).await;
    if case.home != NAMES[0] {
        let to = app.org_file_path(case.home);
        app.org_fs
            .rename_file(&app.org_file_path(NAMES[0]), &to)
            .expect("rename the page's file");
    }
    // A running session owes the row of a file that it wrote until it stops.
    start(&mut app).await;
    stop(&mut app).await;
    start(&mut app).await;
    let page_file = app.org_file_path(case.home);
    match case.only_in_holon {
        OnlyInHolon::Nothing => stop(&mut app).await,
        OnlyInHolon::TheDiskTookNoWrites => {
            app.org_fs.arm_write_failure(&page_file);
            edit_in_holon(&app).await;
            app.settle().await;
            let told = app.stop_app().await.expect_err("the edit is not written");
            assert!(format!("{told:#}").contains(case.home), "{told:#}");
            app.org_fs.clear_write_faults(&page_file);
        }
        OnlyInHolon::HolonEndedAbruptly => {
            let moment = tempfile::tempdir().expect("a folder for the moment");
            // The vault and the bases are in memory. At rest the base is the
            // text of the file.
            let text = app.org_fs.read_to_string(&page_file).await.expect("read");
            app.org_fs.hold_reads_with_extension("org");
            let last_write = app.org_fs.last_change_seq();
            edit_in_holon(&app).await;
            copy_folder(app.temp_path(), moment.path());
            assert_eq!(app.org_fs.last_change_seq(), last_write, "{case:?}");
            app.org_fs.release_reads_with_extension("org");
            stop(&mut app).await;
            empty_folder(app.temp_path());
            copy_folder(moment.path(), app.temp_path());
            app.write_org_file(case.home, &text).await.expect("write");
            let row = holon_api::EntityUri::file(case.home);
            bases(&app).put(&row, &text).await.expect("store the base");
        }
    }
    keep_base(&app, case.home, case.based).await;

    app.write_org_file(case.home, &format!("* {NEW_LINE}\n"))
        .await
        .expect("write the page's file anew");
    let others: BTreeMap<String, String> = NAMES
        .iter()
        .filter(|name| **name != case.home)
        .map(|name| (name.to_string(), format!("* In {name:?}\n")))
        .collect();
    for (name, text) in &others {
        app.write_org_file(name, text).await.expect("write");
    }

    let mut wrong = Vec::new();
    for moment in ["first start", "second start"] {
        start(&mut app).await;
        let seen = seen(&app).await;
        let mut check = |holds: bool, what: &str| {
            if !holds {
                wrong.push(format!("{moment}: {what}: {seen:#?}"));
            }
        };
        check(
            seen.lines.iter().any(|line| line == NEW_LINE),
            "the new text is not the page's",
        );
        check(
            others
                .iter()
                .all(|(name, text)| seen.files.get(name) == Some(text)),
            "another file changed",
        );
        check(
            others.keys().all(|other| {
                seen.refused
                    .iter()
                    .any(|(name, reason)| name == other && reason.contains(case.home))
            }) && seen.refused.len() == others.len(),
            "not each other file has a notice that names the page's file",
        );
        // The user took these out of the file.
        let taken_out = match case.only_in_holon {
            OnlyInHolon::Nothing => &["First note", "Last note"][..],
            _ => &["Last note"],
        };
        check(
            !seen.lines.iter().any(|line| taken_out.contains(&&**line)),
            "a line that the user took out is in the page",
        );
        let copied = seen.copies.iter().any(|text| text.contains(EDIT));
        if case.only_in_holon != OnlyInHolon::Nothing {
            check(
                copied || seen.lines.iter().any(|line| line == EDIT),
                "the edit is lost",
            );
        }
        let told = usize::from(copied && moment == "first start");
        check(
            (seen.copies.len(), seen.copy_notices) == (usize::from(copied), told),
            "a copy without need, or not the notice of one",
        );
        stop(&mut app).await;
    }
    wrong
}

fn check(loro: bool, based: bool, only_in_holon: OnlyInHolon) {
    check_homes(loro, based, only_in_holon, &NAMES);
}

fn check_homes(loro: bool, based: bool, only_in_holon: OnlyInHolon, homes: &[&'static str]) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let mut broken = Vec::new();
    for &home in homes {
        let case = Case {
            loro,
            home,
            based,
            only_in_holon,
        };
        let wrong = rt.block_on(run(&rt, case));
        println!("[case] {case:?} broken: {}", wrong.len());
        broken.extend(wrong.into_iter().map(|w| format!("{case:?} {w}")));
    }
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}

#[allow(clippy::module_inception)]
mod a_file_on_the_recorded_path_is_the_pages {
    use super::NAMES;
    use super::OnlyInHolon::*;
    use super::check;
    use super::check_homes;

    #[test]
    fn loro_with_a_base() {
        check(true, true, Nothing);
    }

    #[test]
    fn loro_without_a_base() {
        check(true, false, Nothing);
    }

    #[test]
    fn loro_and_an_edit_that_the_disk_did_not_take_1() {
        check_homes(true, true, TheDiskTookNoWrites, &NAMES[0..1]);
    }

    #[test]
    fn loro_and_an_edit_that_the_disk_did_not_take_2() {
        check_homes(true, true, TheDiskTookNoWrites, &NAMES[1..2]);
    }

    #[test]
    fn loro_and_an_edit_that_the_disk_did_not_take_3() {
        check_homes(true, true, TheDiskTookNoWrites, &NAMES[2..3]);
    }

    #[test]
    fn loro_and_an_edit_before_an_abrupt_end() {
        check(true, true, HolonEndedAbruptly);
    }

    #[test]
    fn store_with_a_base() {
        check(false, true, Nothing);
    }

    #[test]
    fn store_without_a_base() {
        check(false, false, Nothing);
    }

    #[test]
    fn store_and_an_edit_that_the_disk_did_not_take_1() {
        check_homes(false, true, TheDiskTookNoWrites, &NAMES[0..1]);
    }

    #[test]
    fn store_and_an_edit_that_the_disk_did_not_take_2() {
        check_homes(false, true, TheDiskTookNoWrites, &NAMES[1..2]);
    }

    #[test]
    fn store_and_an_edit_that_the_disk_did_not_take_3() {
        check_homes(false, true, TheDiskTookNoWrites, &NAMES[2..3]);
    }

    #[test]
    fn store_and_an_edit_before_an_abrupt_end() {
        check(false, true, HolonEndedAbruptly);
    }
}
