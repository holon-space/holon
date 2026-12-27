//! While Holon is closed the page `My notes` loses its file, and several files
//! without an id get nearly its name. Each of them is a page of its own, and
//! the text of the old page is in a copy that a notice names.
//!
//! Runs every case of its input space, so there is nothing to draw.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use holon_filesystem::FileSystem as _;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;
use holon_integration_tests::polling::Probe;
use holon_integration_tests::polling::wait_until;

use super::closed_store::keep_base;
use super::closed_store::record_page;
use super::kept_copies;
use super::kept_copies::page_id;

/// A row that a Holon before the new file sync wrote has the hash of this
/// version of its renderer and the text.
const OLD_RENDERER_VERSION: &str = "2";

const PAGE_FILE: &str = "My notes.org";
const PAGE_ID_LINE: &str = "#+ID: own-notes";
const PAGE_ORG: &str = "#+ID: own-notes\n\
     * First note\n:PROPERTIES:\n:ID: own-note-1\n:END:\n\
     * Last note\n:PROPERTIES:\n:ID: own-note-2\n:END:\n";
const PAGE_LINES: [&str; 2] = ["First note", "Last note"];
const EDIT: &str = "Edited in Holon";
/// Holon waits 30 seconds for the cut of a copied line before the copy gets
/// its own id.
const OWN_IDS: Duration = Duration::from_secs(60);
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
    /// Whether the user edits the page in Holon before its file goes.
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

/// Each of `files` with its line is a page of its own. Returns their ids.
async fn own_pages(
    app: &TestEnvironment,
    of: &BTreeMap<String, String>,
    broken: &mut Vec<String>,
) -> BTreeMap<String, String> {
    let now = files(app).await;
    // The file of this page became the file of another one.
    let without_file = kept_copies::file_sync_notices(app)
        .iter()
        .any(|notice| kept_copies::says_no_file(notice, "My  notes"));
    let mut ids = BTreeMap::new();
    for (name, line) in of {
        let Some(text) = now.get(&app.org_file_path(name)) else {
            broken.push(format!("{name} is gone"));
            continue;
        };
        let Some(id) = page_id(text) else {
            broken.push(format!("{name} has no page id: {text:?}"));
            continue;
        };
        let parents = parents_of(app, line).await;
        let own = format!("block:{id}");
        let elsewhere = parents.iter().filter(|page| **page != own).count();
        if !text.contains(line.as_str())
            || parents.len() != elsewhere + 1
            || elsewhere > usize::from(name == CHOSEN && without_file)
        {
            broken.push(format!("{name}: {line:?} is under {parents:?}: {text:?}"));
        }
        ids.insert(line.clone(), id.to_string());
    }
    if ids.values().collect::<BTreeSet<_>>().len() != of.len() {
        broken.push(format!("not each file has a page of its own: {ids:?}"));
    }
    ids
}

/// One copy has the text of the old page, and a notice names each copy in the
/// session that made it. `known` has the copies of the sessions before.
fn old_text(app: &TestEnvironment, case: Case, known: &mut BTreeSet<String>) -> Vec<String> {
    let mut broken = Vec::new();
    let copies = kept_copies::copies(app);
    println!(
        "[copies] {copies:?} {:?}",
        kept_copies::file_sync_notices(app)
    );
    let has_old = |copy: &&kept_copies::Copy| {
        let lines = case.page_lines();
        lines.iter().all(|line| copy.text.contains(line))
    };
    if copies.iter().filter(has_old).count() != 1 {
        broken.push(format!("not one copy has the old page: {copies:#?}"));
    }
    for copy in &copies {
        if !copy.told && !known.contains(&copy.name) {
            broken.push(format!("no notice names the copy {copy:?}"));
        }
    }
    known.extend(copies.into_iter().map(|copy| copy.name));
    broken
}

async fn check(rt: &Arc<tokio::runtime::Runtime>, case: Case) -> Vec<String> {
    let mut app = page_with_a_file(rt, case.loro)
        .await
        .unwrap_or_else(|e| panic!("{case:?}: {e:#}"));
    if case.edited {
        start(&mut app).await;
        app.update_block_content("own-note-1", EDIT)
            .await
            .expect("edit in Holon");
        app.settle().await;
        stop(&mut app).await;
    }
    app.org_fs
        .remove_file(&app.org_file_path(OLD_HOME))
        .expect("remove the page's file");
    let mut of = BTreeMap::new();
    for name in case.names() {
        app.write_org_file(name, &format!("* {}\n", line_of(name)))
            .await
            .unwrap_or_else(|e| panic!("write {name}: {e:#}"));
        of.insert(name.to_string(), line_of(name));
    }

    let mut broken = Vec::new();
    let mut known = BTreeSet::new();
    let mut ids = BTreeMap::new();
    for boot in ["first start", "second start"] {
        start(&mut app).await;
        let mut found = Vec::new();
        let now = own_pages(&app, &of, &mut found).await;
        if now.values().any(|id| id == "own-notes") {
            found.push(format!("a new file got the old page: {now:?}"));
        }
        if boot == "second start" && now != ids {
            found.push(format!("the pages were {ids:?}, now {now:?}"));
        }
        ids = now;
        found.extend(old_text(&app, case, &mut known));
        broken.extend(found.into_iter().map(|b| format!("{boot}: {b}")));
        if boot == "first start" {
            stop(&mut app).await;
        }
    }

    match case.choice {
        Choice::RenameTheOthers => {
            for (i, name) in case.names().iter().enumerate() {
                if *name != CHOSEN {
                    let to = format!("Elsewhere {i}.org");
                    app.org_fs
                        .rename_file(&app.org_file_path(name), &app.org_file_path(&to))
                        .unwrap_or_else(|e| panic!("rename {name}: {e}"));
                    let line = of.remove(*name).expect("a line of each file");
                    of.insert(to, line);
                }
            }
        }
        Choice::IdLine => {
            let line = line_of(CHOSEN);
            app.write_org_file(CHOSEN, &format!("{PAGE_ID_LINE}\n* {line}\n"))
                .await
                .unwrap_or_else(|e| panic!("write {CHOSEN}: {e:#}"));
            let read = wait_until("the chosen file is read in", HANG, || async {
                match parents_of(&app, &line).await {
                    parents if parents.iter().any(|page| page == "block:own-notes") => {
                        Probe::Reached(())
                    }
                    parents => Probe::NotYet(format!("{parents:?}")),
                }
            });
            if let Err(e) = read.await {
                broken.push(format!("after the choice: {e}"));
            }
            ids.insert(line, "own-notes".to_string());
        }
        Choice::DeleteAll => {
            for name in case.names() {
                app.org_fs
                    .remove_file(&app.org_file_path(name))
                    .unwrap_or_else(|e| panic!("delete {name}: {e}"));
            }
            of.clear();
            ids.clear();
        }
    }
    app.settle().await;
    for moment in ["after the choice", "after one more start"] {
        let mut found = Vec::new();
        let now = own_pages(&app, &of, &mut found).await;
        if now != ids {
            found.push(format!("the pages were {ids:?}, now {now:?}"));
        }
        let notes: Vec<_> = files(&app).await.into_iter().collect();
        for name in case.names() {
            let path = app.org_file_path(name);
            if !of.contains_key(*name) && notes.iter().any(|(at, _)| *at == path) {
                found.push(format!("{name} is there again: {notes:#?}"));
            }
            let parents = parents_of(&app, &line_of(name)).await;
            if case.choice == Choice::DeleteAll && !parents.is_empty() {
                found.push(format!("the deleted {name} is under {parents:?}"));
            }
        }
        found.extend(old_text(&app, case, &mut known));
        broken.extend(found.into_iter().map(|b| format!("{moment}: {b}")));
        if moment == "after the choice" {
            stop(&mut app).await;
            start(&mut app).await;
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

mod each_new_file_is_a_page_of_its_own {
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

/// What the user edits in Holon while the page still has its file.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Edit {
    Nothing,
    InTheFile,
    /// The disk refuses each write of it, so only Holon's store has it.
    NeverInTheFile,
}

/// The user removes the page's file and writes its id line into another file,
/// both while Holon is closed.
#[derive(Clone, Copy, Debug)]
struct ClosedChoice {
    loro: bool,
    /// Whether one of the files has the name that Holon gives the page's file.
    title_path: bool,
    edit: Edit,
    /// Whether the row of the old file names a merge base. A row of an older
    /// Holon does not. The chosen file has none in either case.
    based: bool,
}

/// Where one line of the user is.
#[derive(Debug)]
struct Place {
    line: String,
    in_store: bool,
    in_file: bool,
}

/// A text that is not both in the store and in the page's file is in a copy,
/// and only then is there a copy. `copies` has the text of each with the number
/// of the notices that name it.
fn judge_places(places: &[Place], copies: &[(String, usize)], notices: usize) -> Vec<String> {
    let missing: Vec<&Place> = places
        .iter()
        .filter(|place| !(place.in_store && place.in_file))
        .collect();
    let mut broken: Vec<String> = missing
        .iter()
        .filter(|place| !copies.iter().any(|(text, _)| text.contains(&place.line)))
        .map(|place| format!("in no copy: {place:?}"))
        .collect();
    if missing.is_empty() && !copies.is_empty() {
        broken.push(format!("a copy that nobody needs: {copies:?}"));
    }
    for (text, named) in copies {
        if *named != notices {
            broken.push(format!("{named} notices, not {notices}, name {text:?}"));
        }
    }
    broken
}

async fn check_closed_choice(rt: &Arc<tokio::runtime::Runtime>, case: ClosedChoice) -> Vec<String> {
    let mut app = page_with_a_file(rt, case.loro)
        .await
        .unwrap_or_else(|e| panic!("{case:?}: {e:#}"));
    start(&mut app).await;
    let old_home = app.org_file_path(OLD_HOME);
    if case.edit == Edit::NeverInTheFile {
        app.org_fs.arm_write_failure(&old_home);
    }
    if case.edit != Edit::Nothing {
        app.update_block_content("own-note-1", EDIT)
            .await
            .expect("edit in Holon");
        app.settle().await;
    }
    if case.edit == Edit::NeverInTheFile {
        let told = app.stop_app().await.expect_err("the edit is not written");
        let told = format!("{told:#}");
        assert!(told.contains(OLD_HOME), "{case:?}: {told}");
    } else {
        stop(&mut app).await;
    }
    let on_disk = std::fs::read_to_string(&old_home).expect("read the page's file");
    assert_eq!(on_disk.contains(EDIT), case.edit == Edit::InTheFile);
    app.org_fs.clear_write_faults(&old_home);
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
    let text = format!("{PAGE_ID_LINE}\n* {}\n", line_of(CHOSEN));
    app.write_org_file(CHOSEN, &text)
        .await
        .expect("write the id line");

    let page_lines = match case.edit {
        Edit::Nothing => PAGE_LINES,
        Edit::InTheFile | Edit::NeverInTheFile => [EDIT, PAGE_LINES[1]],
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
        let copies = kept_copies::copies(&app);
        println!("[copies] {moment}: {copies:?}");
        let told = kept_copies::file_sync_notices(&app);
        let copies: Vec<(String, usize)> = copies
            .into_iter()
            .map(|copy| {
                let named = told
                    .iter()
                    .filter(|n| kept_copies::says_kept(n, &copy.name));
                (copy.text, named.count())
            })
            .collect();
        let page_file = &now[&app.org_file_path(CHOSEN)];
        let mut places = Vec::new();
        for line in [page_lines[0], page_lines[1], line_of(CHOSEN).as_str()] {
            let stored = parents_of(&app, line).await;
            println!("[store] {moment}: {line:?} is under {stored:?}");
            places.push(Place {
                line: line.to_string(),
                in_store: !stored.is_empty(),
                in_file: page_file.contains(line),
            });
        }
        // The notice stays until the user closes it.
        let found = judge_places(&places, &copies, 1);
        broken.extend(found.into_iter().map(|found| format!("{moment}: {found}")));
        if !copies.is_empty() {
            let without = judge_places(&places, &[], 1);
            println!("[judge] {moment}, the copy taken away: {without:?}");
            assert!(
                !without.is_empty(),
                "{case:?}: the judge misses a lost copy"
            );
        }
        stop(&mut app).await;
    }
    broken
}

fn check_closed_choices(loro: bool, edit: Edit) {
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
                edit,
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
    use super::Edit;
    use super::check_closed_choices;

    #[test]
    fn loro() {
        check_closed_choices(true, Edit::Nothing);
    }

    #[test]
    fn loro_with_an_edit() {
        check_closed_choices(true, Edit::InTheFile);
    }

    #[test]
    fn loro_with_an_edit_that_the_disk_refused() {
        check_closed_choices(true, Edit::NeverInTheFile);
    }

    #[test]
    fn store() {
        check_closed_choices(false, Edit::Nothing);
    }

    #[test]
    fn store_with_an_edit() {
        check_closed_choices(false, Edit::InTheFile);
    }

    #[test]
    fn store_with_an_edit_that_the_disk_refused() {
        check_closed_choices(false, Edit::NeverInTheFile);
    }
}

/// What the user writes into the file that does not get the id line.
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

fn print_notes(files: &BTreeMap<PathBuf, String>) {
    for (path, text) in files {
        let name = path.file_name().expect("a name").to_string_lossy();
        if name.contains("notes") {
            println!("[file] {name:?}: {text:?}");
        }
    }
}

/// The ids that both files have, when no notice names the two files.
async fn shared_untold(app: &TestEnvironment) -> Vec<String> {
    let notices = kept_copies::file_sync_notices(app);
    if kept_copies::names_all(&notices, &[PAGE_FILE, CHOSEN]) {
        return Vec::new();
    }
    let now = files(app).await;
    let ids = [PAGE_FILE, CHOSEN].map(|name| {
        now[&app.org_file_path(name)]
            .lines()
            .filter(|line| line.starts_with("#+ID: ") || line.starts_with(":ID: "))
            .map(str::to_string)
            .collect::<BTreeSet<_>>()
    });
    ids[0].intersection(&ids[1]).cloned().collect()
}

/// The first file is the page's, the other one is not, and each of `words` is
/// where the user finds it.
async fn both_files(app: &TestEnvironment, words: &[&str]) -> Vec<String> {
    let mut broken = Vec::new();
    let now = files(app).await;
    print_notes(&now);
    let notices = kept_copies::file_sync_notices(app);
    let copies = kept_copies::copies(app);
    let refused = kept_copies::refused_files(app);
    println!("[notices] {notices:?}\n[copies] {copies:?}");
    let texts = [PAGE_FILE, CHOSEN].map(|name| (name, now[&app.org_file_path(name)].as_str()));
    if page_id(texts[0].1) != Some("own-notes") {
        broken.push(format!("{PAGE_FILE} is not the page's: {:?}", texts[0].1));
    }
    for word in words {
        let parents = parents_of(app, word).await;
        let of_page = parents.iter().filter(|p| *p == "block:own-notes").count();
        if of_page > 1 {
            broken.push(format!("{word:?} is {of_page} times in the page"));
        }
        let shown = texts.iter().any(|(name, text)| {
            let page = page_id(text).map(|id| format!("block:{id}"));
            let read = page.is_some_and(|page| parents.contains(&page));
            let told = refused
                .iter()
                .any(|file| file.path == app.org_file_path(name).display().to_string());
            text.contains(&format!("* {word}\n")) && (read || told)
        });
        if !shown && !copies.iter().any(|c| c.told && c.text.contains(word)) {
            broken.push(format!(
                "{word:?} is under {parents:?}, in no file of that page and in no told copy"
            ));
        }
    }
    broken
}

/// Two file rows record the page, as a database of an older Holon holds them.
/// The user deletes a block, then writes the page's id line into one file with
/// a text that still holds the block.
async fn check_deletion(rt: &Arc<tokio::runtime::Runtime>, case: Deletion) -> Vec<String> {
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
        OLD_RENDERER_VERSION
    ));
    for name in [PAGE_FILE, CHOSEN] {
        record_page(&app, name, &recorded);
    }
    start(&mut app).await;

    let mut broken = Vec::new();
    let mut add = |moment: &str, found: Vec<String>| {
        broken.extend(found.into_iter().map(|b| format!("{moment}: {b}")));
    };
    add("first start", both_files(&app, &PAGE_LINES).await);

    app.delete_block("own-note-2").await.expect("delete");
    app.settle().await;
    let parents = parents_of(&app, deleted).await;
    if parents.iter().any(|page| page == "block:own-notes") {
        add("after the deletion", vec![format!("{deleted:?} stays")]);
    }
    let mut words = vec![PAGE_LINES[0], deleted, "After the choice"];
    if case.own_line != OwnLine::Nothing {
        let text = format!("{without_id}{}", case.own_line.text());
        app.write_org_file(case.other(), &text)
            .await
            .expect("write the user's own line");
        app.settle().await;
        words.push("Only in this file");
    }
    if case.closed {
        stop(&mut app).await;
    }
    let text = format!("{PAGE_ID_LINE}\n{without_id}* After the choice\n");
    app.write_org_file(case.chosen, &text)
        .await
        .expect("write the id line");
    if case.closed {
        start(&mut app).await;
    }
    let taken = wait_until("Holon takes the text or says why not", HANG, || async {
        let read = parents_of(&app, "After the choice").await == ["block:own-notes"];
        let refused = kept_copies::refused_files(&app);
        match read || !refused.is_empty() {
            true => Probe::Reached(()),
            false => Probe::NotYet(format!("{:?}", kept_copies::file_sync_notices(&app))),
        }
    });
    if let Err(e) = taken.await {
        add("after the choice", vec![e.to_string()]);
        return broken;
    }
    app.settle().await;
    add("after the choice", both_files(&app, &words).await);

    let path = app.org_file_path(case.chosen);
    let text = app.org_fs.read_to_string(&path).await.expect("read");
    app.write_org_file(case.chosen, &format!("{text}* Edited in the file\n"))
        .await
        .expect("edit the chosen file");
    words.push("Edited in the file");
    app.settle().await;
    app.update_block_content("own-note-1", EDIT)
        .await
        .expect("edit in Holon");
    words[0] = EDIT;
    let page_file = app.org_file_path(PAGE_FILE);
    let written = wait_until("the edit is in the page's file", HANG, || async {
        let text = app.org_fs.read_to_string(&page_file).await.expect("read");
        match text.contains(EDIT) {
            true => Probe::Reached(()),
            false => Probe::NotYet(text),
        }
    });
    if let Err(e) = written.await {
        add("after the edits", vec![e.to_string()]);
    }
    app.settle().await;
    for moment in ["after the edits", "after one more start"] {
        add(moment, both_files(&app, &words).await);
        if moment == "after the edits" {
            stop(&mut app).await;
            start(&mut app).await;
        }
    }
    let own_ids = wait_until("each file has its own ids", OWN_IDS, || async {
        match shared_untold(&app).await {
            shared if shared.is_empty() => Probe::Reached(()),
            shared => Probe::NotYet(format!("{shared:?}")),
        }
    });
    if let Err(e) = own_ids.await {
        add("at rest", vec![e.to_string()]);
    }
    app.settle().await;
    add("at rest", both_files(&app, &words).await);
    broken
}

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
        println!("[case] {case:?} broken: {found:#?}");
        broken.extend(found.into_iter().map(|b| format!("{case:?}: {b}")));
    }
    assert!(broken.is_empty(), "{broken:#?}");
}

/// One test for each case that has its own name, so that each stays below the
/// time limit of a test when its waits fail.
macro_rules! the_first_file_keeps_the_page_and_no_text_goes {
    ($($name:ident: $loro:expr, $chosen:expr, $own_line:ident;)*) => {
        mod the_first_file_keeps_the_page_and_no_text_goes {
            use super::*;
            $(#[test]
            fn $name() {
                check_deletions($loro, $chosen, OwnLine::$own_line);
            })*
        }
    };
}

the_first_file_keeps_the_page_and_no_text_goes! {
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
