//! While Holon is closed the page `My notes` loses its file, and several files
//! without an id get its name. None of them is the page's: Holon says so,
//! changes no file, and waits for the user's choice in the same session.
//!
//! Runs every case of its input space, so there is nothing to draw.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use holon_conditions::ConditionKind;
use holon_filesystem::FileSystem as _;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;
use holon_integration_tests::polling::Probe;
use holon_integration_tests::polling::wait_until;

use super::closed_store::keep_base;
use super::closed_store::record_page;

const PAGE_FILE: &str = "My notes.org";
const PAGE_ID_LINE: &str = "#+ID: own-notes";
const PAGE_ORG: &str = "#+ID: own-notes\n\
     * First note\n:PROPERTIES:\n:ID: own-note-1\n:END:\n\
     * Last note\n:PROPERTIES:\n:ID: own-note-2\n:END:\n";
const PAGE_LINES: [&str; 2] = ["First note", "Last note"];
const EDIT: &str = "Edited in Holon";
const HANG: Duration = Duration::from_secs(20);
/// The page's file that the user deletes. A new file at this path would be the
/// page's, because its row says so.
const OLD_HOME: &str = "My    notes.org";
/// The file that the user chooses.
const CHOSEN: &str = "My  notes.org";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Choice {
    RenameTheOthers,
    IdLine,
    DeleteAll,
}

#[derive(Clone, Copy, Debug)]
struct Case {
    loro: bool,
    /// Whether one of the files has the name that Holon gives the page's file.
    title_path: bool,
    choice: Choice,
    /// Whether the user edits the page in Holon, and Holon starts again, before
    /// the choice.
    edited: bool,
}

impl Case {
    fn page_lines(&self) -> [&'static str; 2] {
        match self.edited {
            true => [EDIT, PAGE_LINES[1]],
            false => PAGE_LINES,
        }
    }

    fn names(&self) -> &'static [&'static str] {
        match self.title_path {
            true => &[PAGE_FILE, CHOSEN, "My   notes.org"],
            false => &[CHOSEN, "My   notes.org"],
        }
    }
}

fn line_of(name: &str) -> String {
    format!("A line with {} spaces", name.matches(' ').count())
}

async fn start(app: &mut TestEnvironment) {
    app.start_app(true)
        .await
        .unwrap_or_else(|e| panic!("boot: {e:#}"));
    app.settle().await;
}

async fn stop(app: &mut TestEnvironment) {
    app.stop_app()
        .await
        .unwrap_or_else(|e| panic!("stop: {e:#}"));
}

/// A page whose file is `OLD_HOME`, and Holon is closed.
async fn page_with_a_file(
    rt: &Arc<tokio::runtime::Runtime>,
    loro: bool,
) -> anyhow::Result<TestEnvironment> {
    let mut builder = TestEnvironmentBuilder::new().with_org_file(PAGE_FILE, PAGE_ORG);
    if !loro {
        builder = builder.without_loro();
    }
    let mut app = builder.build(rt.clone()).await?;
    app.settle().await;
    stop(&mut app).await;
    app.org_fs
        .rename_file(&app.org_file_path(PAGE_FILE), &app.org_file_path(OLD_HOME))?;
    // A running session owes the row of a file that it wrote until it stops.
    for _ in 0..2 {
        start(&mut app).await;
        app.settle().await;
        stop(&mut app).await;
    }
    Ok(app)
}

async fn files(app: &TestEnvironment) -> BTreeMap<PathBuf, String> {
    let scanned = app.org_fs.scan_directory(app.org_root()).await;
    let mut files = BTreeMap::new();
    for path in scanned.expect("scan the vault").files {
        let text = app.org_fs.read_to_string(&path).await;
        files.insert(path, text.expect("read a vault file"));
    }
    files
}

/// The parents of the blocks that hold `line`.
async fn parents_of(app: &TestEnvironment, line: &str) -> Vec<String> {
    let sql = format!("SELECT parent_id FROM block_raw WHERE content = '{line}'");
    let rows = app.query_sql(&sql).await;
    rows.unwrap_or_else(|e| panic!("query {line}: {e:#}"))
        .iter()
        .map(|row| row["parent_id"].as_string().expect("a parent").to_string())
        .collect()
}

fn conditions(app: &TestEnvironment) -> Vec<ConditionKind> {
    let injector = app.injector().expect("injector");
    let bus = injector.resolve::<Arc<holon_conditions::ConditionBus>>();
    bus.current().into_iter().map(|c| c.reason).collect()
}

fn refused(app: &TestEnvironment) -> Vec<holon_conditions::RefusedFile> {
    conditions(app)
        .into_iter()
        .filter_map(|reason| match reason {
            ConditionKind::VaultIngestFailed(refused) => Some(refused.examples().to_vec()),
            _ => None,
        })
        .flatten()
        .collect()
}

/// How many notices name a copy of text that only Holon had.
fn overruled(app: &TestEnvironment) -> usize {
    conditions(app)
        .iter()
        .filter(|reason| matches!(reason, ConditionKind::HolonEditOverruled { .. }))
        .count()
}

/// No file is the page's, and the user reads why and what to do.
async fn undecided(
    app: &TestEnvironment,
    case: Case,
    lines: [&str; 2],
    before: &BTreeMap<PathBuf, String>,
) -> Vec<String> {
    let mut broken = Vec::new();
    for line in lines {
        if parents_of(app, line).await != ["block:own-notes"] {
            broken.push(format!("{line:?} left the page"));
        }
    }
    let now = files(app).await;
    if now != *before {
        broken.push(format!("the files changed to {now:#?}"));
    }
    let refused = refused(app);
    for name in case.names() {
        if !parents_of(app, &line_of(name)).await.is_empty() {
            broken.push(format!("{name} was read in"));
        }
        let path = app.org_file_path(name).display().to_string();
        let Some(notice) = refused.iter().find(|file| path.ends_with(&file.path)) else {
            broken.push(format!("no notice for {name}: {refused:?}"));
            continue;
        };
        for said in case
            .names()
            .iter()
            .chain(&["\"My notes\"", PAGE_ID_LINE, "ename the others"])
        {
            if !notice.reason.contains(said) {
                broken.push(format!("{name}: {said:?} is not in {:?}", notice.reason));
            }
        }
    }
    broken
}

async fn check(rt: &Arc<tokio::runtime::Runtime>, case: Case) -> Vec<String> {
    let mut app = page_with_a_file(rt, case.loro)
        .await
        .unwrap_or_else(|e| panic!("{case:?}: {e:#}"));
    app.org_fs
        .remove_file(&app.org_file_path(OLD_HOME))
        .expect("remove the page's file");
    for name in case.names() {
        app.write_org_file(name, &format!("* {}\n", line_of(name)))
            .await
            .unwrap_or_else(|e| panic!("write {name}: {e:#}"));
    }
    let before = files(&app).await;

    let mut broken = Vec::new();
    for boot in ["first start", "second start"] {
        start(&mut app).await;
        let found = undecided(&app, case, PAGE_LINES, &before).await;
        broken.extend(found.into_iter().map(|b| format!("{boot}: {b}")));
        if boot == "first start" {
            stop(&mut app).await;
        }
    }
    if case.edited {
        app.update_block_content("own-note-1", EDIT)
            .await
            .expect("edit in Holon");
        app.settle().await;
        for moment in ["after the edit", "third start"] {
            let found = undecided(&app, case, case.page_lines(), &before).await;
            broken.extend(found.into_iter().map(|b| format!("{moment}: {b}")));
            if moment == "after the edit" {
                stop(&mut app).await;
                start(&mut app).await;
            }
        }
    }

    match case.choice {
        Choice::RenameTheOthers => {
            for (i, name) in case.names().iter().enumerate() {
                if *name != CHOSEN {
                    let to = app.org_file_path(&format!("Elsewhere {i}.org"));
                    app.org_fs
                        .rename_file(&app.org_file_path(name), &to)
                        .unwrap_or_else(|e| panic!("rename {name}: {e}"));
                }
            }
        }
        Choice::IdLine => {
            let text = format!("{PAGE_ID_LINE}\n* {}\n", line_of(CHOSEN));
            app.write_org_file(CHOSEN, &text)
                .await
                .unwrap_or_else(|e| panic!("write {CHOSEN}: {e:#}"));
        }
        Choice::DeleteAll => {
            for name in case.names() {
                app.org_fs
                    .remove_file(&app.org_file_path(name))
                    .unwrap_or_else(|e| panic!("delete {name}: {e}"));
            }
            broken.extend(file_comes_back(&mut app, case).await);
            return broken;
        }
    }
    let line = line_of(CHOSEN);
    let read = wait_until("the chosen file is read in", HANG, || async {
        match parents_of(&app, &line).await {
            parents if parents == ["block:own-notes"] => Probe::Reached(()),
            parents => Probe::NotYet(format!("{parents:?}")),
        }
    });
    if let Err(e) = read.await {
        broken.push(format!("after the choice: {e}"));
    }
    for moment in ["after the choice", "after one more start"] {
        app.settle().await;
        let found = decided(&app, case, &before).await;
        broken.extend(found.into_iter().map(|b| format!("{moment}: {b}")));
        // The notice tells what this session did; the copy stays on disk.
        let told = match moment {
            "after the choice" => 1,
            _ => 0,
        };
        let overruled = overruled(&app);
        if overruled != told {
            broken.push(format!("{moment}: {overruled} notices name the copy"));
        }
        if moment == "after the choice" {
            stop(&mut app).await;
            start(&mut app).await;
        }
    }
    broken
}

/// The page has no file after the user's deletion: Holon writes it one again.
async fn file_comes_back(app: &mut TestEnvironment, case: Case) -> Vec<String> {
    let mut broken = Vec::new();
    let page_file = app.org_file_path(PAGE_FILE);
    let written = wait_until("the page has its file again", HANG, || async {
        match files(app).await.get(&page_file) {
            Some(text) if case.page_lines().iter().all(|line| text.contains(line)) => {
                Probe::Reached(())
            }
            text => Probe::NotYet(format!("{text:?}")),
        }
    });
    if let Err(e) = written.await {
        broken.push(format!("after the deletion: {e}"));
    }
    for moment in ["after the deletion", "after one more start"] {
        for line in case.page_lines() {
            let parents = parents_of(app, line).await;
            if parents != ["block:own-notes"] {
                broken.push(format!("{moment}: {line:?} is under {parents:?}"));
            }
        }
        let notes: Vec<_> = files(app)
            .await
            .into_iter()
            .filter(|(path, _)| path.to_string_lossy().contains("notes"))
            .collect();
        if notes.len() != 1 {
            broken.push(format!("{moment}: the page's files are {notes:#?}"));
        }
        let refused = refused(app);
        if !refused.is_empty() {
            broken.push(format!("{moment}: the notices stay: {refused:?}"));
        }
        if moment == "after the deletion" {
            stop(app).await;
            start(app).await;
        }
    }
    broken
}

/// The chosen file is the page's, and the text that only Holon had is kept
/// aside.
async fn decided(
    app: &TestEnvironment,
    case: Case,
    before: &BTreeMap<PathBuf, String>,
) -> Vec<String> {
    let mut broken = Vec::new();
    let of_page = parents_of(app, &line_of(CHOSEN)).await;
    if of_page != ["block:own-notes"] {
        broken.push(format!("the line of {CHOSEN} is under {of_page:?}"));
    }
    let now = files(app).await;
    let copies: Vec<_> = now
        .iter()
        .filter(|(path, _)| holon_core::conflict_copy::is_conflict_copy(path))
        .collect();
    let kept = copies
        .iter()
        .filter(|(_, text)| case.page_lines().iter().all(|line| text.contains(line)))
        .count();
    if (kept, copies.len()) != (1, 1) {
        broken.push(format!("the copies are {copies:#?}"));
    }
    for name in case.names() {
        let read = !parents_of(app, &line_of(name)).await.is_empty();
        let path = app.org_file_path(name);
        let expected = *name == CHOSEN || case.choice == Choice::RenameTheOthers;
        if read != expected {
            broken.push(format!("the line of {name} stored: {read}"));
        }
        if !expected && now.get(&path) != before.get(&path) {
            broken.push(format!("{name} changed"));
        }
    }
    broken
}

fn check_choices(loro: bool, edited: bool) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let mut broken = Vec::new();
    for title_path in [true, false] {
        for choice in [Choice::RenameTheOthers, Choice::IdLine, Choice::DeleteAll] {
            let case = Case {
                loro,
                title_path,
                choice,
                edited,
            };
            let found = rt.block_on(check(&rt, case));
            println!("[case] {case:?} broken: {found:#?}");
            broken.extend(found.into_iter().map(|b| format!("{case:?}: {b}")));
        }
    }
    assert!(broken.is_empty(), "{broken:#?}");
}

mod several_files_with_one_pages_name_wait_for_the_users_choice {
    use super::check_choices;

    #[test]
    fn loro() {
        check_choices(true, false);
    }

    #[test]
    fn loro_with_an_edit() {
        check_choices(true, true);
    }

    #[test]
    fn store() {
        check_choices(false, false);
    }

    #[test]
    fn store_with_an_edit() {
        check_choices(false, true);
    }
}

/// The user removes the page's file and writes its id line into another file,
/// both while Holon is closed.
#[derive(Clone, Copy, Debug)]
struct ClosedChoice {
    loro: bool,
    /// Whether one of the files has the name that Holon gives the page's file.
    title_path: bool,
    /// Whether the user edits the page in Holon before they write the id line,
    /// when no file is the page's.
    edited: bool,
    /// Whether the row of the old file names a merge base. A row of an older
    /// Holon does not. The chosen file has none in either case.
    based: bool,
}

async fn check_closed_choice(rt: &Arc<tokio::runtime::Runtime>, case: ClosedChoice) -> Vec<String> {
    let mut app = page_with_a_file(rt, case.loro)
        .await
        .unwrap_or_else(|e| panic!("{case:?}: {e:#}"));
    start(&mut app).await;
    stop(&mut app).await;
    keep_base(&app, OLD_HOME, case.based).await;
    app.org_fs
        .remove_file(&app.org_file_path(OLD_HOME))
        .expect("remove the page's file");
    let names: &[&str] = match case.title_path {
        true => &[PAGE_FILE, CHOSEN],
        false => &[CHOSEN, "My   notes.org"],
    };
    for name in names {
        app.write_org_file(name, &format!("* {}\n", line_of(name)))
            .await
            .unwrap_or_else(|e| panic!("write {name}: {e:#}"));
    }
    if case.edited {
        start(&mut app).await;
        app.update_block_content("own-note-1", EDIT)
            .await
            .expect("edit in Holon");
        app.settle().await;
        stop(&mut app).await;
    }
    let text = format!("{PAGE_ID_LINE}\n* {}\n", line_of(CHOSEN));
    app.write_org_file(CHOSEN, &text)
        .await
        .expect("write the id line");

    let page_lines = match case.edited {
        true => [EDIT, PAGE_LINES[1]],
        false => PAGE_LINES,
    };
    let mut broken = Vec::new();
    for moment in ["after the start", "after one more start"] {
        start(&mut app).await;
        let of_page = parents_of(&app, &line_of(CHOSEN)).await;
        if of_page != ["block:own-notes"] {
            broken.push(format!("{moment}: the chosen line is under {of_page:?}"));
        }
        let now = files(&app).await;
        print_notes(&now);
        let copies: Vec<_> = now
            .iter()
            .filter(|(path, _)| holon_core::conflict_copy::is_conflict_copy(path))
            .map(|(_, text)| text)
            .collect();
        // The notice tells what its session did; the copy stays on disk.
        let told = usize::from(moment == "after the start");
        let notices = overruled(&app);
        if (copies.len(), notices) != (1, told) {
            broken.push(format!("{moment}: {notices} notices, copies {copies:?}"));
        }
        for line in page_lines {
            let stored = parents_of(&app, line).await;
            if stored.is_empty() && !copies.iter().any(|text| text.contains(line)) {
                broken.push(format!("{moment}: {line:?} is lost"));
            }
        }
        stop(&mut app).await;
    }
    broken
}

fn check_closed_choices(loro: bool, edited: bool) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let mut broken = Vec::new();
    for title_path in [true, false] {
        for based in [true, false] {
            let case = ClosedChoice {
                loro,
                title_path,
                edited,
                based,
            };
            let found = rt.block_on(check_closed_choice(&rt, case));
            println!("[case] {case:?} broken: {found:?}");
            broken.extend(found.into_iter().map(|b| format!("{case:?}: {b}")));
        }
    }
    assert!(broken.is_empty(), "{broken:#?}");
}

mod an_id_line_written_while_holon_is_closed_loses_no_text_of_holon {
    use super::check_closed_choices;

    #[test]
    fn loro() {
        check_closed_choices(true, false);
    }

    #[test]
    fn loro_with_an_edit() {
        check_closed_choices(true, true);
    }

    #[test]
    fn store() {
        check_closed_choices(false, false);
    }

    #[test]
    fn store_with_an_edit() {
        check_closed_choices(false, true);
    }
}

/// What the user writes into the file that they do not choose, while it waits.
#[derive(Clone, Copy, Debug, PartialEq)]
enum OwnLine {
    Nothing,
    Plain,
    WithId,
}

impl OwnLine {
    fn text(self) -> &'static str {
        match self {
            Self::Nothing => "",
            Self::Plain => "* Only in this file\n",
            Self::WithId => "* Only in this file\n:PROPERTIES:\n:ID: only-here\n:END:\n",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Deletion {
    loro: bool,
    chosen: &'static str,
    own_line: OwnLine,
    /// The user writes the id line while Holon is closed.
    closed: bool,
}

impl Deletion {
    fn other(&self) -> &'static str {
        match self.chosen {
            PAGE_FILE => CHOSEN,
            _ => PAGE_FILE,
        }
    }
}

#[derive(Debug, Default)]
struct Found {
    broken: Vec<String>,
    /// Whether the chosen file's row names a merge base.
    based: bool,
}

/// One text column of the row of the vault file `name`.
async fn file_column(app: &TestEnvironment, name: &str, column: &str) -> String {
    let sql = format!("SELECT {column} AS found FROM file WHERE name = '{name}'");
    let rows = app.query_sql(&sql).await;
    let rows = rows.unwrap_or_else(|e| panic!("{sql}: {e:#}"));
    assert_eq!(rows.len(), 1, "rows of {name}");
    rows[0]["found"].as_string().unwrap_or_default().to_string()
}

fn print_notes(files: &BTreeMap<PathBuf, String>) {
    for (path, text) in files {
        let name = path.file_name().expect("a name").to_string_lossy();
        if name.contains("notes") {
            println!("[file] {name:?}: {text:?}");
        }
    }
}

/// The page has its blocks, the files hold what they must, and a notice names
/// the two files.
async fn chosen(
    app: &TestEnvironment,
    case: Deletion,
    stored: &[(&str, usize)],
    other_text: &str,
) -> Vec<String> {
    let mut broken = Vec::new();
    let now = files(app).await;
    print_notes(&now);
    let chosen_text = &now[&app.org_file_path(case.chosen)];
    for (line, times) in stored {
        let parents = parents_of(app, line).await;
        if parents != vec!["block:own-notes"; *times] {
            broken.push(format!("{line:?} is under {parents:?}, not {times} times"));
        }
        let in_file = chosen_text.matches(&format!("* {line}\n")).count();
        if in_file != *times {
            broken.push(format!("{line:?} is {in_file} times in the chosen file"));
        }
    }
    if !parents_of(app, "Only in this file").await.is_empty() {
        broken.push("the file that was not chosen is read in".to_string());
    }
    let text = &now[&app.org_file_path(case.other())];
    if text != other_text {
        broken.push(format!("{} is now {text:?}", case.other()));
    }
    let refused = refused(app);
    println!("[refused] {refused:?}");
    if !refused.iter().any(|file| {
        [PAGE_FILE, CHOSEN]
            .iter()
            .all(|name| file.reason.contains(name))
    }) {
        broken.push(format!("no notice names the two files: {refused:?}"));
    }
    broken
}

/// Two file rows record the page, as a database of an older Holon holds them.
/// The user deletes a block while the page waits for its file, then puts the id
/// line into one file, which still holds the block.
async fn check_deletion(rt: &Arc<tokio::runtime::Runtime>, case: Deletion) -> Found {
    let deleted = PAGE_LINES[1];
    let mut builder = TestEnvironmentBuilder::new().with_org_file(PAGE_FILE, PAGE_ORG);
    if !case.loro {
        builder = builder.without_loro();
    }
    let mut app = builder
        .build(rt.clone())
        .await
        .unwrap_or_else(|e| panic!("{case:?}: first boot: {e:#}"));
    app.settle().await;
    stop(&mut app).await;
    app.org_fs
        .remove_file(&app.org_file_path(PAGE_FILE))
        .expect("remove the page's file");
    let without_id = PAGE_ORG.replace(&format!("{PAGE_ID_LINE}\n"), "");
    for name in [PAGE_FILE, CHOSEN] {
        app.write_org_file(name, &without_id).await.expect("write");
    }
    let order = if case.loro { "Upstream" } else { "Store" };
    let recorded = holon_filesystem::base_sidecar::BaseSidecars::hash(&format!(
        "{}\0{order}\0{without_id}",
        holon_filesystem::RENDERER_VERSION
    ));
    for name in [PAGE_FILE, CHOSEN] {
        record_page(&app, name, &recorded);
    }
    start(&mut app).await;

    let mut found = Found::default();
    let waiting = refused(&app);
    for name in [PAGE_FILE, CHOSEN] {
        let row = (
            file_column(&app, name, "document_id").await,
            file_column(&app, name, "content_hash").await,
        );
        if row != ("own-notes".to_string(), recorded.clone()) {
            found.broken.push(format!("the row of {name} is {row:?}"));
        }
        if !waiting.iter().any(|file| file.path.ends_with(name)) {
            found
                .broken
                .push(format!("{name} does not wait: {waiting:?}"));
        }
    }
    found.based = !file_column(&app, case.chosen, "base_hash").await.is_empty();

    app.delete_block("own-note-2").await.expect("delete");
    app.settle().await;
    if !parents_of(&app, deleted).await.is_empty() {
        found.broken.push("the block was not deleted".to_string());
    }
    let other_text = format!("{without_id}{}", case.own_line.text());
    if case.own_line != OwnLine::Nothing {
        app.write_org_file(case.other(), &other_text)
            .await
            .expect("write the user's own line");
        app.settle().await;
    }
    let before = files(&app).await;
    print_notes(&before);
    assert_eq!(before[&app.org_file_path(case.other())], other_text);
    if case.closed {
        stop(&mut app).await;
    }
    app.write_org_file(
        case.chosen,
        &format!("{PAGE_ID_LINE}\n{without_id}* After the choice\n"),
    )
    .await
    .expect("write the id line");
    if case.closed {
        start(&mut app).await;
    }
    let read = wait_until("the chosen file is read in", HANG, || async {
        match parents_of(&app, "After the choice").await {
            parents if parents == ["block:own-notes"] => Probe::Reached(()),
            parents => Probe::NotYet(format!("{parents:?}")),
        }
    });
    if let Err(e) = read.await {
        found.broken.push(format!("after the choice: {e}"));
        return found;
    }
    app.settle().await;

    // Only a store with history tells a deletion from a block that the user put
    // back, and only against a merge base.
    let comes_back = usize::from(!(case.loro && found.based));
    let mut stored = vec![
        (PAGE_LINES[0], 1),
        (deleted, comes_back),
        ("After the choice", 1),
    ];
    let broken = chosen(&app, case, &stored, &other_text).await;
    found
        .broken
        .extend(broken.into_iter().map(|b| format!("after the choice: {b}")));

    let path = app.org_file_path(case.chosen);
    let text = app.org_fs.read_to_string(&path).await.expect("read");
    app.write_org_file(case.chosen, &format!("{text}* Edited in the file\n"))
        .await
        .expect("edit the chosen file");
    stored.push(("Edited in the file", 1));
    let read = wait_until("the edit is read in", HANG, || async {
        match parents_of(&app, "Edited in the file").await.len() {
            1 => Probe::Reached(()),
            n => Probe::NotYet(format!("{n} blocks")),
        }
    });
    if let Err(e) = read.await {
        found.broken.push(format!("{e}"));
    }
    app.update_block_content("own-note-1", "Edited in Holon")
        .await
        .expect("edit in Holon");
    stored[0].0 = "Edited in Holon";
    let written = wait_until("the edit is in the chosen file", HANG, || async {
        let text = app.org_fs.read_to_string(&path).await.expect("read");
        match text.contains("Edited in Holon") {
            true => Probe::Reached(()),
            false => Probe::NotYet(text),
        }
    });
    if let Err(e) = written.await {
        found.broken.push(format!("{e}"));
    }
    app.settle().await;
    for moment in ["after the edits", "after one more start"] {
        let broken = chosen(&app, case, &stored, &other_text).await;
        found
            .broken
            .extend(broken.into_iter().map(|b| format!("{moment}: {b}")));
        if moment == "after the edits" {
            stop(&mut app).await;
            start(&mut app).await;
        }
    }
    found
}

/// Only the file with the page's first name keeps the merge base of its row.
fn check_deletions(loro: bool, chosen: &'static str, own_line: OwnLine) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let mut broken = Vec::new();
    for closed in [false, true] {
        let case = Deletion {
            loro,
            chosen,
            own_line,
            closed,
        };
        let found = rt.block_on(check_deletion(&rt, case));
        println!("[case] {case:?} {found:?}");
        assert_eq!(found.based, chosen == PAGE_FILE, "{case:?}");
        println!(
            "[count] the deleted block {}",
            match (loro, found.based) {
                (true, true) => "stays deleted: history and base",
                (true, false) => "comes back once: no base",
                (false, true) => "comes back once: no history",
                (false, false) => "comes back once: no history, no base",
            }
        );
        broken.extend(found.broken.into_iter().map(|b| format!("{case:?}: {b}")));
    }
    assert!(broken.is_empty(), "{broken:#?}");
}

/// One test for each case that has its own name, so that each stays below the
/// time limit of a test when its waits fail.
macro_rules! the_chosen_file_gets_the_page_and_the_other_file_keeps_its_text {
    ($($name:ident: $loro:expr, $chosen:expr, $own_line:ident;)*) => {
        mod the_chosen_file_gets_the_page_and_the_other_file_keeps_its_text {
            use super::*;
            $(#[test]
            fn $name() {
                check_deletions($loro, $chosen, OwnLine::$own_line);
            })*
        }
    };
}

the_chosen_file_gets_the_page_and_the_other_file_keeps_its_text! {
    loro_first_name_unchanged: true, PAGE_FILE, Nothing;
    loro_first_name_own_line: true, PAGE_FILE, Plain;
    loro_first_name_own_line_with_id: true, PAGE_FILE, WithId;
    loro_respelled_unchanged: true, CHOSEN, Nothing;
    loro_respelled_own_line: true, CHOSEN, Plain;
    loro_respelled_own_line_with_id: true, CHOSEN, WithId;
    store_first_name_unchanged: false, PAGE_FILE, Nothing;
    store_first_name_own_line: false, PAGE_FILE, Plain;
    store_first_name_own_line_with_id: false, PAGE_FILE, WithId;
    store_respelled_unchanged: false, CHOSEN, Nothing;
    store_respelled_own_line: false, CHOSEN, Plain;
    store_respelled_own_line_with_id: false, CHOSEN, WithId;
}
