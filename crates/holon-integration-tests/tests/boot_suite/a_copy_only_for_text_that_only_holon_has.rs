//! At a start a page gets its text from a file without a merge base. Holon
//! keeps the stored version in a conflict copy when the file lacks a text of
//! the user, and only then, but for two cases: see `Change::may_be_needless`.
//!
//! Runs every case of its input space, so there is nothing to draw.

use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use holon_conditions::FileSyncKind;
use holon_filesystem::FileSystem as _;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;

use super::closed_store::keep_base;
use super::kept_copies;

const PAGE_FILE: &str = "My notes.org";
const FOLDER_FILE: &str = "Folder/My notes.org";
const LAYOUT_FILE: &str = "Journals.org";
const ID_LINE: &str = "#+ID: own-notes\n";
const PAGE_ORG: &str = "#+ID: own-notes\n\
     * First note\n:PROPERTIES:\n:ID: own-note-1\n:END:\n\
     * Last note\n:PROPERTIES:\n:ID: own-note-2\n:END:\n";
const IN_FILE: &str = "Changed in the file";
const IN_HOLON: &str = "Changed in Holon";
const WHILE_WAITING: &str = "Changed while the file waits";
/// The tries come 5, 15 and 35 s after the first failure.
const NEXT_TRY: Duration = Duration::from_secs(60);
const AFTERWARDS: &str = "Changed after the file was read in";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    /// The file gets this name and keeps its text.
    Moved(&'static str),
    MovedAndEdited(&'static str),
    /// As `MovedAndEdited`, and a start that stopped before the store changed
    /// left the copy.
    CopyIsThere,
    /// The page has no blocks, and its moved file has the first ones.
    MovedEmptyPage,
    /// The file keeps its name, and its row of an older Holon names no merge
    /// base.
    EditedWithoutABase,
    /// A new database. The store has the layout that Holon ships, the vault
    /// the version that the user changed.
    ChangedLayout,
    /// The user moved the file of a page that Holon ships, and changed it.
    MovedChangedLayout,
    /// As `MovedChangedLayout`, and before that the user changed the same line
    /// in Holon.
    LayoutEditedInHolon,
}

impl Change {
    fn copies(self) -> usize {
        match self {
            Self::MovedAndEdited(_) | Self::CopyIsThere | Self::LayoutEditedInHolon => 1,
            _ => 0,
        }
    }

    /// A copy that nobody needs is permitted here, with its notice: Holon
    /// cannot tell its own older text from a text of the user.
    fn may_be_needless(self) -> bool {
        matches!(self, Self::EditedWithoutABase | Self::MovedChangedLayout)
    }

    /// The text that only Holon has.
    fn only_in_holon(self) -> &'static str {
        match self {
            Self::LayoutEditedInHolon => IN_HOLON,
            Self::MovedChangedLayout => "Journal Auto-Create",
            _ => "First note",
        }
    }
}

async fn contents(app: &TestEnvironment) -> Vec<String> {
    let sql = "SELECT coalesce(content, '') AS found FROM block_raw ORDER BY id";
    let rows = app.query_sql(sql).await;
    rows.unwrap_or_else(|e| panic!("{sql}: {e:#}"))
        .iter()
        .map(|row| row["found"].as_string().expect("text").to_string())
        .collect()
}

fn copies(app: &TestEnvironment) -> Vec<String> {
    let copies = kept_copies::copies(app).into_iter();
    copies.map(|copy| copy.text).collect()
}

/// How many copies a notice names.
fn copy_notices(app: &TestEnvironment) -> usize {
    let copies = kept_copies::copies(app);
    copies.iter().filter(|copy| copy.told).count()
}

fn layout() -> String {
    let assets = holon_frontend::DEFAULT_ASSETS;
    let journals = assets.iter().find(|a| a.filename == LAYOUT_FILE);
    journals.expect("Holon ships it").content.to_string()
}

fn changed_layout() -> String {
    let shipped = layout();
    let changed = shipped.replace("* Journal Auto-Create", &format!("* {IN_FILE}"));
    assert_ne!(changed, shipped);
    changed
}

async fn run(rt: &Arc<tokio::runtime::Runtime>, loro: bool, change: Change) -> Vec<String> {
    let (name, text) = match change {
        Change::ChangedLayout => (LAYOUT_FILE, changed_layout()),
        Change::MovedChangedLayout | Change::LayoutEditedInHolon => (LAYOUT_FILE, layout()),
        Change::MovedEmptyPage => (PAGE_FILE, ID_LINE.to_string()),
        _ => (PAGE_FILE, PAGE_ORG.to_string()),
    };
    let mut builder = TestEnvironmentBuilder::new().with_org_file(name, text);
    if !loro {
        builder = builder.without_loro();
    }
    let mut app = builder.build(rt.clone()).await.expect("first boot");
    app.settle().await;

    if change == Change::LayoutEditedInHolon {
        app.update_block_content("journals::auto-create", IN_HOLON)
            .await
            .expect("edit in Holon");
        app.settle().await;
        let stored = contents(&app).await;
        assert!(stored.iter().any(|line| line == IN_HOLON), "{stored:?}");
    }

    let mut wrong = Vec::new();
    let edited = PAGE_ORG.replace("First note", IN_FILE);
    if change != Change::ChangedLayout {
        app.stop_app().await.expect("stop");
        if change == Change::EditedWithoutABase {
            keep_base(&app, PAGE_FILE, false).await;
        }
        let (to, text) = match change {
            Change::Moved(to) => (to, PAGE_ORG.to_string()),
            Change::MovedEmptyPage => (FOLDER_FILE, format!("{ID_LINE}* {IN_FILE}\n")),
            Change::MovedAndEdited(to) => (to, edited),
            Change::CopyIsThere => (FOLDER_FILE, edited),
            Change::EditedWithoutABase => (PAGE_FILE, edited),
            Change::MovedChangedLayout | Change::LayoutEditedInHolon => {
                ("Folder/Journals.org", changed_layout())
            }
            Change::ChangedLayout => unreachable!("its vault is there at the first start"),
        };
        app.org_fs
            .remove_file(&app.org_file_path(name))
            .expect("take the old file away");
        app.write_org_file(to, &text).await.expect("write");
        if change == Change::CopyIsThere {
            let millis = chrono::Utc::now().timestamp_millis() - 60_000;
            let like = app.org_file_path(kept_copies::KEPT).join(FOLDER_FILE);
            let copy = holon_core::conflict_copy::path_for(&like, millis, 0);
            std::fs::create_dir_all(copy.parent().expect("a folder")).expect("make the folder");
            std::fs::write(&copy, PAGE_ORG).expect("write the copy");
        }
        app.start_app(true).await.expect("start");
        app.settle().await;
    }

    for moment in ["read in", "started again"] {
        let (stored, copies) = (contents(&app).await, copies(&app));
        let expected = match change.may_be_needless() {
            true => copies.len().min(1),
            false => change.copies(),
        };
        // The notice of a copy stands until the user closes it.
        let notices = copy_notices(&app);
        if (copies.len(), notices) != (expected, expected) {
            wrong.push(format!("{moment}: {notices} notices, copies {copies:#?}"));
        }
        if !copies
            .iter()
            .all(|text| text.contains(change.only_in_holon()))
        {
            wrong.push(format!("{moment}: the copy is {copies:?}"));
        }
        let line = match change {
            Change::Moved(_) => "First note",
            _ => IN_FILE,
        };
        if !stored.iter().any(|stored| stored == line) {
            wrong.push(format!("{moment}: {line:?} is not stored: {stored:?}"));
        }
        if moment == "read in" {
            app.stop_app().await.expect("stop");
            app.start_app(true).await.expect("start");
            app.settle().await;
        }
    }
    app.stop_app().await.expect("stop");
    wrong
}

/// Which writes fail after the page's file was moved and edited while Holon
/// was closed.
#[derive(Clone, Copy, Debug)]
enum Fault {
    /// Only this one; 0 is the first write of the start.
    Once(usize),
    /// This one and all later ones, until the next start.
    UntilTheStart(usize),
    /// This one and all later ones, until the user saves the file again while
    /// Holon runs.
    UntilTheNextRead(usize),
    /// All, on a read-only file system, which is writable again before the
    /// user starts Holon again or saves the file again.
    ReadOnly { saved: bool },
}

impl Fault {
    fn arm(self, app: &TestEnvironment) {
        match self {
            Self::Once(nth) => app.org_fs.fail_write_commits(nth..nth + 1),
            Self::UntilTheStart(nth) | Self::UntilTheNextRead(nth) => {
                app.org_fs.fail_write_commits(nth..usize::MAX);
            }
            Self::ReadOnly { .. } => app.org_fs.set_read_only(true),
        }
    }

    /// Whether a write met the fault.
    fn disarm(self, app: &TestEnvironment) -> bool {
        match self {
            Self::ReadOnly { .. } => {
                app.org_fs.set_read_only(false);
                true
            }
            _ => app.org_fs.clear_failing_write_commits(),
        }
    }
}

/// The notices that Holon did not take or write the moved file.
fn refused(app: &TestEnvironment) -> Vec<String> {
    let notices = kept_copies::file_sync_notices(app).into_iter();
    notices
        .filter(|notice| {
            matches!(
                notice.kind,
                FileSyncKind::Refused
                    | FileSyncKind::SecondFile
                    | FileSyncKind::CannotRead
                    | FileSyncKind::WriteWaits
            )
        })
        .map(|notice| format!("{:?} {:?}", notice.kind, notice.detail))
        .collect()
}

/// Holon keeps the page as it was, once. When the user edited the page while
/// its file waited, it may also keep the text of the file, once.
fn only_the_two_sides(copies: &[String], file_texts: &[&str]) -> bool {
    let (page, rest): (Vec<&String>, Vec<&String>) =
        copies.iter().partition(|text| text.contains("First note"));
    page.len() == 1
        && rest.len() <= 1
        && rest.iter().all(|text| file_texts.contains(&text.as_str()))
}

fn says_that_the_file_waits(app: &TestEnvironment) -> bool {
    refused(app).iter().any(|told| told.contains(FOLDER_FILE))
}

/// A settle also ends beside a file that waits with a notice.
async fn wait_for_the_next_try(app: &TestEnvironment) {
    let began = Instant::now();
    while says_that_the_file_waits(app) {
        assert!(
            began.elapsed() < NEXT_TRY,
            "the disk writes again since {NEXT_TRY:?}, and the file still waits: {:?}",
            refused(app)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// `edit_meanwhile`: the user edits the page in Holon while its file waits.
/// `None` when the start makes fewer writes than the fault waits for.
async fn run_fault(
    rt: &Arc<tokio::runtime::Runtime>,
    loro: bool,
    fault: Fault,
    edit_meanwhile: bool,
) -> Option<(bool, Vec<String>)> {
    let mut builder = TestEnvironmentBuilder::new().with_org_file(PAGE_FILE, PAGE_ORG);
    if !loro {
        builder = builder.without_loro();
    }
    let mut app = builder.build(rt.clone()).await.expect("first boot");
    app.settle().await;
    app.stop_app().await.expect("stop");
    app.org_fs
        .remove_file(&app.org_file_path(PAGE_FILE))
        .expect("take the old file away");
    let edited = PAGE_ORG.replace("First note", IN_FILE);
    app.write_org_file(FOLDER_FILE, &edited)
        .await
        .expect("write");

    fault.arm(&app);
    app.start_app(true).await.expect("start");
    app.settle().await;
    let mut wrong = Vec::new();
    let in_a_copy = |copies: &[String]| copies.iter().any(|text| text.contains("First note"));
    let (stored, made) = (contents(&app).await, copies(&app));
    let waits = made.is_empty();
    if !in_a_copy(&made) && !stored.iter().any(|line| line == "First note") {
        wrong.push(format!("a text is in no copy and not stored: {stored:?}"));
    }
    if waits && !says_that_the_file_waits(&app) {
        wrong.push(format!(
            "no notice names the file and the copy: {:?}",
            refused(&app)
        ));
    }
    if copy_notices(&app) != made.len() {
        wrong.push(format!("{} notices of {made:?}", copy_notices(&app)));
    }
    // The edit meets a read-only file system, and a disk that writes again.
    let read_only = matches!(fault, Fault::ReadOnly { .. });
    if !read_only && !fault.disarm(&app) {
        return None;
    }
    let edit = edit_meanwhile && waits;
    if edit {
        app.update_block_content("own-note-2", WHILE_WAITING)
            .await
            .expect("edit in Holon");
        if !read_only {
            wait_for_the_next_try(&app).await;
        }
        app.settle().await;
        let path = app.org_file_path(FOLDER_FILE);
        let file = app.org_fs.read_to_string(&path).await;
        let file = file.expect("read the waiting file");
        let has_both = file.contains(IN_FILE) && file.contains(WHILE_WAITING);
        if file != edited && (read_only || !has_both) {
            wrong.push(format!("Holon changed the waiting file: {file:?}"));
        }
        let (stored, made) = (contents(&app).await, copies(&app));
        let told = refused(&app);
        println!(
            "[count] loro {loro} {fault:?} after the edit: stored {stored:?}, copies {made:?}, \
             copy notices {}, files told {told:?}",
            copy_notices(&app)
        );
        if read_only {
            if !stored.iter().any(|line| line == WHILE_WAITING) {
                wrong.push(format!(
                    "the edit is not stored while the file waits: {stored:?}"
                ));
            }
            if !says_that_the_file_waits(&app) {
                wrong.push(format!("the edit ended the notice: {told:?}"));
            }
        } else {
            // The try that the edit starts takes the file in, or a later one by
            // the clock.
            for text in ["First note", WHILE_WAITING] {
                if !stored.iter().any(|line| line == text) && !made.iter().any(|c| c.contains(text))
                {
                    wrong.push(format!("{text:?} is in {stored:?} and {made:?}"));
                }
            }
            if !only_the_two_sides(&made, &[&edited]) || copy_notices(&app) != made.len() {
                wrong.push(format!(
                    "{} notices of the copies {made:?}",
                    copy_notices(&app)
                ));
            }
        }
    }
    if read_only {
        fault.disarm(&app);
    }

    // The program of the user shows what the file has now.
    let path = app.org_file_path(FOLDER_FILE);
    let now = app.org_fs.read_to_string(&path).await.expect("read");
    let saved = format!("{now}* Saved again\n");
    if let Fault::UntilTheNextRead(_) | Fault::ReadOnly { saved: true } = fault {
        app.write_org_file(FOLDER_FILE, &saved)
            .await
            .expect("save the file again");
    } else {
        // A quit takes no file in, so it names one that still waits.
        let quit = app.stop_app().await.map_err(|e| format!("{e:#}"));
        println!("[quit] loro {loro} {fault:?} edit {edit_meanwhile}: {quit:?}");
        let still_waits = waits && (read_only || !edit);
        let right = match &quit {
            Ok(()) => !still_waits || app.org_file_path(kept_copies::KEPT).exists(),
            Err(why) => still_waits && why.contains(FOLDER_FILE),
        };
        if !right {
            wrong.push(format!("the file waits {still_waits}, the quit: {quit:?}"));
        }
        app.start_app(true).await.expect("start");
    }
    app.settle().await;
    for moment in ["read in", "started again"] {
        let (stored, made) = (contents(&app).await, copies(&app));
        let kept_right = match edit {
            true => only_the_two_sides(&made, &[&edited, &saved]),
            false => made.len() == 1 && in_a_copy(&made),
        };
        if !kept_right {
            wrong.push(format!("{moment}: the copies are {made:?}"));
        }
        let line = match moment {
            "read in" => IN_FILE,
            _ => AFTERWARDS,
        };
        if !stored.iter().any(|stored| stored == line) {
            wrong.push(format!("{moment}: {line:?} is not stored: {stored:?}"));
        }
        let edit_is_there = stored.iter().any(|line| line == WHILE_WAITING)
            || made.iter().any(|text| text.contains(WHILE_WAITING));
        if edit {
            println!(
                "[count] loro {loro} {fault:?} {moment}: the edit is in the page {}, in {} of {} \
                 copies, copy notices {}",
                stored.iter().any(|line| line == WHILE_WAITING),
                made.iter().filter(|c| c.contains(WHILE_WAITING)).count(),
                made.len(),
                copy_notices(&app)
            );
        }
        if edit && !edit_is_there {
            wrong.push(format!("{moment}: the edit is in {stored:?} and {made:?}"));
        }
        if !refused(&app).is_empty() {
            wrong.push(format!("{moment}: still told {:?}", refused(&app)));
        }
        if moment == "read in" {
            app.update_block_content("own-note-1", AFTERWARDS)
                .await
                .expect("edit in Holon");
            app.settle().await;
            let path = app.org_file_path(FOLDER_FILE);
            let file = app.org_fs.read_to_string(&path).await.expect("read");
            if !file.contains(AFTERWARDS) {
                wrong.push(format!(
                    "an edit in Holon does not reach the file: {file:?}"
                ));
            }
            app.stop_app().await.expect("stop");
            app.start_app(true).await.expect("start");
            app.settle().await;
        }
    }
    app.stop_app().await.expect("stop");
    Some((waits, wrong))
}

/// The user types and quits, and the first save of the edit fails.
fn check_a_quit_after_a_failed_save(loro: bool) {
    let rt = runtime();
    rt.block_on(async {
        let mut builder = TestEnvironmentBuilder::new().with_org_file(PAGE_FILE, PAGE_ORG);
        if !loro {
            builder = builder.without_loro();
        }
        let mut app = builder.build(rt.clone()).await.expect("first boot");
        app.settle().await;
        let before = app.org_fs.write_targets().len();
        app.org_fs.fail_write_commits(0..1);
        app.update_block_content("own-note-1", AFTERWARDS)
            .await
            .expect("edit in Holon");
        app.stop_app().await.expect("the second try works");
        let path = app.org_file_path(PAGE_FILE);
        let targets = app.org_fs.write_targets().split_off(before);
        let saves = targets.iter().filter(|file| **file == path).count();
        assert!(
            saves > 1,
            "the first save fails and the next one works: {targets:?}"
        );
        let file = app.org_fs.read_to_string(&path).await.expect("read");
        assert!(
            file.contains(AFTERWARDS),
            "the quit lost the edit: {file:?}"
        );
    });
}

fn check_faults(loro: bool, fault: fn(usize) -> Fault, edit_meanwhile: bool) {
    let rt = runtime();
    let (mut waited, mut broken) = (0, Vec::new());
    for nth in 0.. {
        let fault = fault(nth);
        let Some((waits, wrong)) = rt.block_on(run_fault(&rt, loro, fault, edit_meanwhile)) else {
            println!("[count] loro {loro}: the start makes {nth} writes, {waited} waited");
            break;
        };
        println!(
            "[case] loro {loro} {fault:?} edit {edit_meanwhile} waits {waits} broken: {wrong:?}"
        );
        waited += usize::from(waits);
        broken.extend(wrong.into_iter().map(|w| format!("{fault:?} {w}")));
    }
    assert!(broken.is_empty(), "{}", broken.join("\n"));
    // A single failed write is tried again before the start is at rest.
    let lasts = !matches!(fault(0), Fault::Once(_));
    assert!(!lasts || waited > 0, "no fault stopped the copy");
}

fn check_read_only(loro: bool) {
    let rt = runtime();
    let mut broken = Vec::new();
    for (saved, edit) in [(false, false), (false, true), (true, false), (true, true)] {
        let fault = Fault::ReadOnly { saved };
        let (waits, mut wrong) = rt
            .block_on(run_fault(&rt, loro, fault, edit))
            .expect("every write meets a read-only file system");
        if !waits {
            wrong.push("the file does not wait".to_string());
        }
        println!("[case] loro {loro} {fault:?} edit {edit} broken: {wrong:?}");
        broken.extend(
            wrong
                .into_iter()
                .map(|w| format!("{fault:?} edit {edit} {w}")),
        );
    }
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}

fn runtime() -> Arc<tokio::runtime::Runtime> {
    Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime"),
    )
}

fn check(loro: bool) {
    let rt = runtime();
    let mut broken = Vec::new();
    for change in [
        Change::Moved("My  notes.org"),
        Change::Moved("Z notes.org"),
        Change::Moved(FOLDER_FILE),
        Change::MovedAndEdited("My  notes.org"),
        Change::MovedAndEdited("Z notes.org"),
        Change::MovedAndEdited(FOLDER_FILE),
        Change::CopyIsThere,
        Change::MovedEmptyPage,
        Change::EditedWithoutABase,
        Change::ChangedLayout,
        Change::MovedChangedLayout,
        Change::LayoutEditedInHolon,
    ] {
        let wrong = rt.block_on(run(&rt, loro, change));
        println!("[case] loro {loro} {change:?} broken: {wrong:?}");
        broken.extend(wrong.into_iter().map(|w| format!("{change:?} {w}")));
    }
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}

#[allow(clippy::module_inception)]
mod a_copy_only_for_text_that_only_holon_has {
    use super::Fault;
    use super::check;
    use super::check_a_quit_after_a_failed_save;
    use super::check_faults;
    use super::check_read_only;

    #[test]
    fn loro() {
        check(true);
    }

    #[test]
    fn store() {
        check(false);
    }

    #[test]
    fn loro_a_quit_after_a_failed_save() {
        check_a_quit_after_a_failed_save(true);
    }

    #[test]
    fn store_a_quit_after_a_failed_save() {
        check_a_quit_after_a_failed_save(false);
    }

    #[test]
    fn loro_one_failed_write() {
        check_faults(true, Fault::Once, false);
    }

    #[test]
    fn loro_writes_fail_until_the_start() {
        check_faults(true, Fault::UntilTheStart, false);
    }

    #[test]
    fn loro_writes_fail_until_the_start_with_an_edit() {
        check_faults(true, Fault::UntilTheStart, true);
    }

    #[test]
    fn loro_writes_fail_until_the_next_read() {
        check_faults(true, Fault::UntilTheNextRead, false);
    }

    #[test]
    fn loro_writes_fail_until_the_next_read_with_an_edit() {
        check_faults(true, Fault::UntilTheNextRead, true);
    }

    #[test]
    fn loro_read_only() {
        check_read_only(true);
    }

    #[test]
    fn store_read_only() {
        check_read_only(false);
    }

    #[test]
    fn store_one_failed_write() {
        check_faults(false, Fault::Once, false);
    }

    #[test]
    fn store_writes_fail_until_the_start() {
        check_faults(false, Fault::UntilTheStart, false);
    }

    #[test]
    fn store_writes_fail_until_the_start_with_an_edit() {
        check_faults(false, Fault::UntilTheStart, true);
    }

    #[test]
    fn store_writes_fail_until_the_next_read() {
        check_faults(false, Fault::UntilTheNextRead, false);
    }

    #[test]
    fn store_writes_fail_until_the_next_read_with_an_edit() {
        check_faults(false, Fault::UntilTheNextRead, true);
    }
}
