//! An agent writes a line into the journal file of today while Holon is open,
//! and the day rule makes the page of the same day. The line stays, it stands
//! once, and there is one page. All cases are run, so there is nothing to draw.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use holon_api::TestClock;
use holon_filesystem::FileSystem;
use holon_integration_tests::TestEnvironment;

const LINE: &str = "a line of an agent";
const OLD: &str = "an older line";
const DAY: &str = "2026-06-15";
const FILE: &str = "Journals/2026-06-15.org";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Moment {
    /// The file comes some seconds before the day rule runs.
    SecondsBeforeTheRule,
    /// The day rule runs directly after the write.
    JustBeforeTheRule,
    /// The clock row has the new day; the page can be on its way.
    JustAfterTheClock,
    /// The page and its file are there; the id line stays.
    Appended,
    /// The whole file is new, without the id line, by a rename over the old.
    ReplacedByRename,
    /// As before, but written in place.
    ReplacedInPlace,
    /// As before, and the lines have no ids either.
    ReplacedWithoutAnyId,
    /// The writer comes as soon as the page is in the database.
    PageJustMade,
    /// Holon could not write the file of the page yet.
    PageWithoutAFile,
    /// The writer empties the file and then writes its line.
    EmptiedFirst,
}

use Moment::*;

fn millis(day: u32, hour: u32, minute: u32) -> i64 {
    let date = chrono::NaiveDate::from_ymd_opt(2026, 6, day).expect("a day");
    let time = date.and_hms_opt(hour, minute, 0).expect("a time");
    time.and_utc().timestamp_millis()
}

async fn count(app: &TestEnvironment, sql: &str) -> usize {
    app.query_sql(sql).await.expect("the query runs").len()
}

async fn pages_of(app: &TestEnvironment, day: &str) -> usize {
    let sql = format!(
        "SELECT b.id FROM block_raw b JOIN block_tags t ON t.block_id = b.id AND t.tag = 'Page' \
         WHERE b.content = '{day}'"
    );
    count(app, &sql).await
}

async fn page_comes(app: &TestEnvironment, day: &str, case: &str) {
    let begin = std::time::Instant::now();
    while pages_of(app, day).await == 0 {
        assert!(
            begin.elapsed() < Duration::from_secs(30),
            "{case}: the day rule made no page {day}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// How many live blocks of the global document hold the line.
async fn in_loro(app: &TestEnvironment, line: &str) -> usize {
    let store = app.loro_doc_store().expect("a session with Loro").clone();
    let doc = store
        .read()
        .await
        .get_doc(holon_loro::DocScope::Global)
        .await
        .expect("the global document");
    doc.with_read(|doc| {
        let tree = doc.get_tree(holon_loro::TREE_NAME);
        let holds = |node: &loro::TreeID| {
            let meta = tree.get_meta(*node).expect("the values of a block");
            format!("{:?}", meta.get_deep_value()).contains(line)
        };
        let nodes = tree.nodes().into_iter();
        Ok(nodes
            .filter(|node| !tree.is_node_deleted(node).expect("a node of the tree"))
            .filter(holds)
            .count())
    })
    .expect("read the document")
}

/// Each file of the vault that holds the line, once for each time.
async fn in_files(app: &TestEnvironment, line: &str) -> Vec<String> {
    let mut found = Vec::new();
    let listing = app.org_fs.scan_directory(app.org_root()).await;
    for path in listing.expect("list the vault").files {
        let text = app.org_fs.read_to_string(&path).await.expect("read a file");
        let name = path.strip_prefix(app.org_root()).expect("in the vault");
        for _ in text.matches(line) {
            found.push(name.display().to_string());
        }
    }
    found
}

async fn text_of_today(app: &TestEnvironment) -> String {
    let path = app.org_root().join(FILE);
    let text = app.org_fs.read_to_string(&path).await;
    text.expect("the file of today")
}

async fn rest(app: &TestEnvironment) {
    app.settle().await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    app.settle().await;
}

fn bus(app: &TestEnvironment) -> Arc<holon_conditions::ConditionBus> {
    let injector = app.injector().expect("a session");
    let bus = injector.resolve::<Arc<holon_conditions::ConditionBus>>();
    (*bus).clone()
}

fn told(bus: &holon_conditions::ConditionBus) -> Vec<String> {
    let all = bus.current().into_iter();
    all.map(|c| format!("{}: {:?}", c.subject, c.reason))
        .collect()
}

/// Each notice that stands for some milliseconds or more, until the end.
fn listen(
    bus: Arc<holon_conditions::ConditionBus>,
) -> (Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    let heard = Arc::new(Mutex::new(Vec::new()));
    let into = heard.clone();
    let task = tokio::spawn(async move {
        loop {
            for notice in told(&bus) {
                let mut heard = into.lock().expect("the notices");
                if !heard.contains(&notice) {
                    heard.push(notice);
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    (heard, task)
}

/// Prints what is there, then says what is wrong.
async fn look(app: &TestEnvironment, case: &str, lines: &[&str], before: &[String]) -> Vec<String> {
    let mut wrong = Vec::new();
    let pages = pages_of(app, DAY).await;
    if pages != 1 {
        wrong.push(format!("{case}: {pages} PAGES OF TODAY"));
    }
    let mut seen = String::new();
    for line in lines {
        let files = in_files(app, line).await;
        let sql = format!("SELECT id FROM block_raw WHERE content = '{line}'");
        let database = count(app, &sql).await;
        let document = match app.loro_doc_store() {
            Some(_) => Some(in_loro(app, line).await),
            None => None,
        };
        seen.push_str(&format!(
            "; {line:?}: files {files:?}, database {database}, Loro {document:?}"
        ));
        if files != [FILE] {
            wrong.push(format!("{case}: {line:?} IN THE FILES {files:?}"));
        }
        if database != 1 {
            wrong.push(format!("{case}: {line:?} IN THE DATABASE {database}"));
        }
        if document.is_some_and(|n| n != 1) {
            wrong.push(format!("{case}: {line:?} IN LORO {document:?}"));
        }
    }
    let mut stands = told(&bus(app));
    stands.retain(|notice| !before.contains(notice));
    eprintln!("== {case}: {pages} pages of today{seen}; notices that stand {stands:?}");
    if !stands.is_empty() {
        wrong.push(format!("{case}: NOTICES {stands:?}"));
    }
    let text = text_of_today(app).await;
    eprintln!("== {case}: the file of today {text:?}");
    wrong
}

async fn write(app: &TestEnvironment, text: &str) {
    app.write_org_file(FILE, text).await.expect("the write");
}

/// The text without its id line and, when `all`, without the ids of its lines.
fn without_ids(text: &str, all: bool) -> String {
    assert!(text.contains("#+ID:"), "no id line to leave out: {text:?}");
    let mut kept = String::new();
    let mut in_drawer = false;
    for line in text.lines() {
        in_drawer |= all && line.trim() == ":PROPERTIES:";
        if !in_drawer && !line.starts_with("#+ID:") {
            kept.push_str(line);
            kept.push('\n');
        }
        in_drawer &= line.trim() != ":END:";
    }
    kept
}

async fn write_at(app: &TestEnvironment, clock: &TestClock, moment: Moment, case: &str) {
    let only_the_line = format!("* {LINE}\n");
    let day_begins = async || {
        clock.set(millis(15, 0, 1));
        let engine = app.engine();
        holon::sync::clock_scheduler::reconcile_clock(engine.db_handle(), clock)
            .await
            .expect("the clock row of the new day");
    };
    match moment {
        SecondsBeforeTheRule => {
            write(app, &only_the_line).await;
            rest(app).await;
            day_begins().await;
        }
        JustBeforeTheRule => {
            write(app, &only_the_line).await;
            day_begins().await;
        }
        JustAfterTheClock => {
            day_begins().await;
            write(app, &only_the_line).await;
        }
        Appended => {
            day_begins().await;
            page_comes(app, DAY, case).await;
            rest(app).await;
            let text = text_of_today(app).await;
            write(app, &format!("{text}* {LINE}\n")).await;
        }
        ReplacedByRename | ReplacedInPlace | ReplacedWithoutAnyId => {
            day_begins().await;
            page_comes(app, DAY, case).await;
            rest(app).await;
            let text = text_of_today(app).await;
            write(app, &format!("{text}* {OLD}\n")).await;
            rest(app).await;
            let old = text_of_today(app).await;
            let new = without_ids(&old, moment == ReplacedWithoutAnyId);
            let new = format!("{new}* {LINE}\n");
            eprintln!("== {case}: {old:?} becomes {new:?}");
            if moment == ReplacedByRename {
                let beside = app.org_root().join("Journals/.2026-06-15.org.tmp");
                app.org_fs
                    .write(&beside, new.as_bytes())
                    .await
                    .expect("the new file");
                app.org_fs
                    .rename_file(&beside, &app.org_root().join(FILE))
                    .expect("the rename over the old file");
            } else {
                write(app, &new).await;
            }
        }
        PageJustMade => {
            day_begins().await;
            page_comes(app, DAY, case).await;
            let there = app.org_fs.read_to_string(&app.org_root().join(FILE)).await;
            eprintln!("== {case}: the file before the write {:?}", there.ok());
            write(app, &only_the_line).await;
        }
        PageWithoutAFile => {
            app.org_fs.fail_write_commits(0..usize::MAX);
            day_begins().await;
            page_comes(app, DAY, case).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            let there = app.org_fs.read_to_string(&app.org_root().join(FILE)).await;
            assert!(there.is_err(), "{case}: there is a file: {there:?}");
            app.org_fs.clear_failing_write_commits();
            write(app, &only_the_line).await;
        }
        EmptiedFirst => {
            day_begins().await;
            page_comes(app, DAY, case).await;
            rest(app).await;
            write(app, "").await;
            write(app, &only_the_line).await;
        }
    }
}

fn check(loro: bool, moment: Moment) {
    let case = format!("loro {loro}, {moment:?}");
    let rt = Arc::new(tokio::runtime::Runtime::new().expect("a runtime"));
    rt.clone().block_on(async {
        let mut app = TestEnvironment::new(rt.clone()).expect("the environment");
        app.set_enable_loro(loro);
        let clock = Arc::new(TestClock::with_utc_offset(millis(14, 23, 59), 0));
        app.boot_clock = clock.clone();
        app.start_app(true).await.expect("the start");
        // Without this page the day rule does not run, and a case says nothing.
        page_comes(&app, "2026-06-14", &case).await;
        rest(&app).await;
        assert_eq!(pages_of(&app, DAY).await, 0, "{case}: a page of tomorrow");
        let before = told(&bus(&app));

        let (heard, listener) = listen(bus(&app));
        write_at(&app, &clock, moment, &case).await;
        page_comes(&app, DAY, &case).await;
        rest(&app).await;

        let replaced = [ReplacedByRename, ReplacedInPlace, ReplacedWithoutAnyId];
        let lines: &[&str] = if replaced.contains(&moment) {
            &[OLD, LINE]
        } else {
            &[LINE]
        };
        let mut wrong = look(&app, &case, lines, &before).await;
        listener.abort();
        let mut heard = heard.lock().expect("the notices").clone();
        heard.retain(|notice| !before.contains(notice));
        eprintln!("== {case}: all notices {heard:?}");

        if let Err(e) = app.stop_app().await {
            wrong.push(format!("{case}: THE QUIT {e:#}"));
        }
        app.start_app(true).await.expect("the second start");
        rest(&app).await;
        let again = format!("{case}, after a new start");
        wrong.extend(look(&app, &again, lines, &before).await);
        if let Err(e) = app.stop_app().await {
            wrong.push(format!("{again}: THE QUIT {e:#}"));
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    });
}

macro_rules! cases {
    ($($name:ident: $moment:expr;)*) => {
        mod without_loro { $(#[test] fn $name() { super::check(false, $moment); })* }
        mod with_loro { $(#[test] fn $name() { super::check(true, $moment); })* }
    };
}

cases! {
    seconds_before_the_rule: super::SecondsBeforeTheRule;
    just_before_the_rule: super::JustBeforeTheRule;
    just_after_the_clock: super::JustAfterTheClock;
    appended: super::Appended;
    replaced_by_rename: super::ReplacedByRename;
    replaced_in_place: super::ReplacedInPlace;
    replaced_without_any_id: super::ReplacedWithoutAnyId;
    page_just_made: super::PageJustMade;
    page_without_a_file: super::PageWithoutAFile;
    emptied_first: super::EmptiedFirst;
}
