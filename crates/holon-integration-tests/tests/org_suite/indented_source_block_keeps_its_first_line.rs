//! A person indents the source blocks of a page in its org file. After
//! Holon's next write to that file each first line still has its indentation.
//!
//! With the Loro store, an SQL copy that lost those spaces does not reach the
//! file, and gets them back from the document at the next start. An edit made
//! outside before that start is taken in, another indentation too.
//!
//! @pbt kind harness
//! @pbt covers source-indent-roundtrip — file -> store -> file keeps the
//!   spaces at the start of a source block, also over a start

use std::sync::Arc;

use holon_api::EntityUri;
use holon_api::QueryLanguage;
use holon_filesystem::FileSystem;
use holon_filesystem::base_sidecar::BaseSidecars;
use holon_integration_tests::TestEnvironment;
use holon_turso::turso::ConnectOpts;
use holon_turso::turso::TursoBackend;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use crate::boot_suite::kept_copies;

const PAGE: &str = "Code.org";
const OTHER: &str = "Other.org";
const OTHER_TEXT: &str = "#+TITLE: Other\n#+ID: sb-other\n#+BEGIN_SRC python :id sb-other-q\nif \
                          x:\n    y\n#+END_SRC\n* Text\n:PROPERTIES:\n:ID: sb-other-h\n:END:\n";

#[derive(Debug, Clone)]
struct Case {
    /// The indentation of each source block after the person's edit.
    indents: Vec<usize>,
    /// The edit of the first source block that is made outside before the last
    /// start.
    edit_while_stopped: Option<Edit>,
}

#[derive(Debug, Clone, Copy)]
enum Edit {
    WordOfFirstLine,
    WordOfLastLine,
    /// Another indentation of the block, and a word.
    Indentation,
}

const EDITS: [Edit; 3] = [
    Edit::WordOfFirstLine,
    Edit::WordOfLastLine,
    Edit::Indentation,
];

fn case() -> impl Strategy<Value = Case> {
    (
        prop::collection::vec(0..5usize, 1..4),
        prop::option::of(prop::sample::select(&EDITS[..])),
    )
        .prop_map(|(indents, edit_while_stopped)| Case {
            indents,
            edit_while_stopped,
        })
}

fn body(indent: usize, word: &str) -> String {
    let pad = " ".repeat(indent);
    format!("{pad}if {word}:\n{pad}    y")
}

fn source_block(i: usize, body: &str) -> String {
    format!("#+BEGIN_SRC python :id sb-q{i}\n{body}\n#+END_SRC\n")
}

fn page(bodies: &[String]) -> String {
    let blocks: String = bodies
        .iter()
        .enumerate()
        .map(|(i, body)| source_block(i, body))
        .collect();
    format!("#+TITLE: Code\n#+ID: sb-page\n{blocks}* Own line\n:PROPERTIES:\n:ID: sb-own\n:END:\n")
}

async fn file(env: &TestEnvironment, name: &str) -> String {
    env.org_fs
        .read_to_string(&env.org_root().join(name))
        .await
        .unwrap_or_else(|e| panic!("read {name}: {e}"))
}

async fn stored(env: &TestEnvironment, i: usize) -> String {
    let rows = env
        .query_sql(&format!(
            "SELECT content FROM block_raw WHERE id = 'block:sb-q{i}'"
        ))
        .await
        .expect("read the row");
    rows[0]["content"].as_string().expect("text").to_string()
}

async fn check_bodies(
    env: &TestEnvironment,
    when: &str,
    bodies: &[String],
) -> Result<(), TestCaseError> {
    let text = file(env, PAGE).await;
    for (i, body) in bodies.iter().enumerate() {
        prop_assert_eq!(&stored(env, i).await, body, "{}: row {}", when, i);
        prop_assert!(
            text.contains(&source_block(i, body)),
            "{when}: the file lost {body:?}:\n{text}"
        );
    }
    Ok(())
}

async fn lose_spaces_in_sql(env: &TestEnvironment, bodies: &[String]) {
    for (i, body) in bodies.iter().enumerate() {
        env.test_ctx()
            .query(
                format!(
                    "UPDATE block_raw SET content = '{}' WHERE id = 'block:sb-q{i}'",
                    body.trim_start()
                ),
                QueryLanguage::HolonSql,
                Default::default(),
            )
            .await
            .expect("the SQL copy loses the spaces");
    }
}

async fn run_case(
    rt: Arc<tokio::runtime::Runtime>,
    case: &Case,
    loro: bool,
) -> Result<(), TestCaseError> {
    let mut env = TestEnvironment::new(rt).expect("the rig");
    env.set_enable_loro(loro);
    let flat: Vec<String> = case.indents.iter().map(|_| body(0, "x")).collect();
    let mut bodies: Vec<String> = case.indents.iter().map(|n| body(*n, "x")).collect();
    env.write_org_file(PAGE, &page(&flat)).await.expect("write");
    env.write_org_file(OTHER, OTHER_TEXT).await.expect("write");
    env.start_app(true).await.expect("start");
    env.settle().await;

    env.write_org_file(PAGE, &page(&bodies))
        .await
        .expect("indent the blocks");
    env.settle().await;
    env.create_block("block:sb-added", "block:sb-own", "Added in Holon")
        .await
        .expect("add a heading in Holon");
    env.settle().await;
    let text = file(&env, PAGE).await;
    prop_assert!(text.contains("Added in Holon"), "no write-back: {text}");
    check_bodies(&env, "after Holon's write", &bodies).await?;
    if !loro {
        return Ok(());
    }

    lose_spaces_in_sql(&env, &bodies).await;
    env.settle().await;
    let text = file(&env, PAGE).await;
    for (i, body) in bodies.iter().enumerate() {
        assert_eq!(stored(&env, i).await, body.trim_start(), "the SQL copy");
        prop_assert!(
            text.contains(&source_block(i, body)),
            "the file followed the damaged SQL copy:\n{text}"
        );
    }
    let other = file(&env, OTHER).await;

    env.stop_app().await.expect("stop");
    if let Some(kind) = case.edit_while_stopped {
        let edit = |text: &str| match kind {
            Edit::WordOfFirstLine => text.replace("if x", "if edited"),
            Edit::WordOfLastLine => text.replace('y', "edited"),
            Edit::Indentation => body(7, "edited"),
        };
        let edited = edit(&bodies[0]);
        let text = text.replacen(&source_block(0, &bodies[0]), &source_block(0, &edited), 1);
        env.write_org_file(PAGE, &text).await.expect("edit outside");
        bodies[0] = edited;
    }
    env.start_app(true).await.expect("start again");
    env.settle().await;
    check_bodies(&env, "after the start", &bodies).await?;
    prop_assert_eq!(file(&env, OTHER).await, other);
    let copies = kept_copies::copies(&env);
    prop_assert!(copies.is_empty(), "nothing was in conflict: {copies:?}");
    Ok(())
}

fn keeps_the_indentation(loro: bool) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("runtime"),
    );
    for edit_while_stopped in std::iter::once(None).chain(EDITS.map(Some)) {
        let case = Case {
            indents: vec![2, 0],
            edit_while_stopped,
        };
        rt.block_on(run_case(rt.clone(), &case, loro))
            .unwrap_or_else(|e| panic!("loro={loro}, {case:?}: {e}"));
    }
    let mut runner = TestRunner::new(Config {
        cases: 4,
        max_shrink_iters: 8,
        failure_persistence: None,
        ..Config::default()
    });
    if let Err(e) = runner.run(&case(), |case| {
        rt.block_on(run_case(rt.clone(), &case, loro))
    }) {
        panic!("loro={loro}: {e}");
    }
}

#[test]
fn an_indented_source_block_keeps_its_first_line_with_loro() {
    keeps_the_indentation(true);
}

#[test]
fn an_indented_source_block_keeps_its_first_line_without_loro() {
    keeps_the_indentation(false);
}

/// What the version before `file_sync` had saved of the last sync of the page.
#[derive(Debug, Clone, Copy)]
enum OldRecord {
    /// The file as it is, so without the spaces.
    FileAsItIs,
    /// The row of the file, and no text.
    NoText,
    Nothing,
}

const OLD_RECORDS: [OldRecord; 3] = [OldRecord::FileAsItIs, OldRecord::NoText, OldRecord::Nothing];

/// Leaves the closed vault as the version before `file_sync` does.
async fn save_as_old_program(env: &TestEnvironment, old: OldRecord) {
    let bases = BaseSidecars::new(env.org_root(), env.org_fs.clone());
    let db = TursoBackend::open_database(env.temp_path().join("test.db")).expect("open the store");
    let store = db.connect(ConnectOpts::new()).expect("connect");
    let run = |sql: String| {
        store
            .execute(&sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:#}"));
    };
    for table in [
        "file_sync",
        "file_slot",
        "file_no_file",
        "file_hidden",
        "file_kept",
        "file_gone_together",
    ] {
        run(format!("DROP TABLE {table}"));
    }
    for name in [PAGE, OTHER] {
        let row = EntityUri::file(name);
        let hash = bases
            .put(&row, &file(env, name).await)
            .await
            .expect("save the text of the last sync");
        run(format!(
            "UPDATE file SET base_hash = '{hash}' WHERE id = '{row}'"
        ));
    }
    let row = EntityUri::file(PAGE);
    match old {
        OldRecord::FileAsItIs => {}
        OldRecord::NoText => run(format!("UPDATE file SET base_hash = '' WHERE id = '{row}'")),
        OldRecord::Nothing => run(format!("DELETE FROM file WHERE id = '{row}'")),
    }
}

/// The version before lost the spaces of the file, and with Loro those of the
/// SQL copy. What a person wrote is in the document, or in the row without
/// Loro.
async fn first_start(
    rt: Arc<tokio::runtime::Runtime>,
    indents: &[usize],
    old: OldRecord,
    loro: bool,
) -> Result<(), TestCaseError> {
    let mut env = TestEnvironment::new(rt).expect("the rig");
    env.set_enable_loro(loro);
    let bodies: Vec<String> = indents.iter().map(|n| body(*n, "x")).collect();
    env.write_org_file(PAGE, &page(&bodies))
        .await
        .expect("write");
    env.write_org_file(OTHER, OTHER_TEXT).await.expect("write");
    env.start_app(true).await.expect("start");
    env.settle().await;
    check_bodies(&env, "before the loss", &bodies).await?;
    if loro {
        lose_spaces_in_sql(&env, &bodies).await;
        env.settle().await;
    }
    env.stop_app().await.expect("stop");

    let mut text = file(&env, PAGE).await;
    for (i, body) in bodies.iter().enumerate() {
        let flat = source_block(i, body.trim_start());
        text = text.replacen(&source_block(i, body), &flat, 1);
        assert!(text.contains(&flat), "the file lost no spaces:\n{text}");
    }
    env.write_org_file(PAGE, &text)
        .await
        .expect("the file loses the spaces");
    let flat_file = text;
    save_as_old_program(&env, old).await;

    env.start_app(true).await.expect("first start of this sync");
    env.settle().await;
    let text = file(&env, PAGE).await;
    let copies = kept_copies::copies(&env);
    let notices = kept_copies::file_sync_notices(&env);
    println!("loro={loro}, {old:?}, {indents:?}: copies {copies:#?}\nnotices {notices:#?}");
    let mut now = Vec::new();
    for i in 0..bodies.len() {
        now.push(stored(&env, i).await);
    }
    let end = format!("stored {now:?}\nfile:\n{text}\ncopies: {copies:?}\nnotices: {notices:?}");
    let in_file = |bodies: &[String]| {
        (bodies.iter().enumerate()).all(|(i, body)| text.contains(&source_block(i, body)))
    };
    if now == bodies {
        prop_assert!(in_file(&bodies), "only the store has the spaces: {end}");
        // The version before saved no time of the file, so its text can be a
        // later save of an older one. Holon keeps it.
        let replaced = matches!(old, OldRecord::FileAsItIs);
        let expected = replaced.then_some(&flat_file);
        prop_assert!(copies.len() <= 1, "{end}");
        for copy in &copies {
            prop_assert_eq!(Some(&copy.text), expected, "nothing else went: {}", end);
            let told = (notices.iter()).filter(|notice| kept_copies::says_kept(notice, &copy.name));
            prop_assert_eq!(told.count(), 1, "notices of the copy: {}", end);
        }
        return Ok(());
    }
    prop_assert!(
        !matches!(old, OldRecord::FileAsItIs),
        "only Holon changed the page since the last sync: {end}"
    );
    let flat = Vec::from_iter(bodies.iter().map(|body| body.trim_start().to_string()));
    prop_assert_eq!(&now, &flat, "{}", end);
    prop_assert!(in_file(&flat), "the file is not what the store has: {end}");
    let [copy] = &copies[..] else {
        return Err(TestCaseError::fail(format!("not one copy: {end}")));
    };
    for (i, body) in bodies.iter().enumerate() {
        let whole = source_block(i, body);
        prop_assert!(copy.text.contains(&whole), "the copy lacks {body:?}: {end}");
    }
    let told = (notices.iter()).filter(|notice| kept_copies::says_kept(notice, &copy.name));
    prop_assert_eq!(told.count(), 1, "notices of the copy: {}", end);
    Ok(())
}

/// Lines that Holon writes in another form than the person did.
const OWN_FORM: &str = "* Two  blanks  here   \n:PROPERTIES:\n:ID: sb-form\n:END:\n\
    A body  with blanks   \n\n\n  an indented line  \n\ta tab\n\
    * TODO [#A]   A task   :tag:  \n:PROPERTIES:\n:ID: sb-task\n:END:\n";

async fn contents(env: &TestEnvironment) -> Vec<String> {
    let sql = "SELECT id || '=' || coalesce(content, '') AS found FROM block_raw ORDER BY id";
    let rows = env.query_sql(sql).await.expect("read the store");
    rows.iter()
        .map(|row| row["found"].as_string().expect("text").to_string())
        .collect()
}

/// The first start of this sync over a page without a record: nobody changed
/// the file or the page.
async fn nothing_changed(
    rt: Arc<tokio::runtime::Runtime>,
    old: OldRecord,
    loro: bool,
) -> Result<(), TestCaseError> {
    let mut env = TestEnvironment::new(rt).expect("the rig");
    env.set_enable_loro(loro);
    let text = format!("{}{OWN_FORM}", page(&[body(2, "x"), body(1, "x")]));
    env.write_org_file(PAGE, &text).await.expect("write");
    env.write_org_file(OTHER, OTHER_TEXT).await.expect("write");
    env.start_app(true).await.expect("start");
    env.settle().await;
    let before = (contents(&env).await, file(&env, PAGE).await);
    env.stop_app().await.expect("stop");
    save_as_old_program(&env, old).await;
    env.start_app(true).await.expect("first start of this sync");
    env.settle().await;
    let copies = kept_copies::copies(&env);
    let notices = kept_copies::file_sync_notices(&env);
    prop_assert!(
        copies.is_empty() && notices.is_empty(),
        "{copies:?}\n{notices:?}"
    );
    prop_assert_eq!((contents(&env).await, file(&env, PAGE).await), before);
    Ok(())
}

fn keeps_the_spaces(loro: bool) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("runtime"),
    );
    let failed: Vec<String> = OLD_RECORDS
        .into_iter()
        .filter_map(|old| {
            let end = rt.block_on(first_start(rt.clone(), &[2, 1], old, loro));
            end.err().map(|e| format!("loro={loro}, {old:?}: {e}"))
        })
        .collect();
    assert!(failed.is_empty(), "{}", failed.join("\n\n"));
    for old in [OldRecord::NoText, OldRecord::Nothing] {
        rt.block_on(nothing_changed(rt.clone(), old, loro))
            .unwrap_or_else(|e| panic!("loro={loro}, {old:?}, nothing changed: {e}"));
    }
    let mut runner = TestRunner::new(Config {
        cases: 3,
        max_shrink_iters: 4,
        failure_persistence: None,
        ..Config::default()
    });
    let drawn = (
        prop::collection::vec(1..5usize, 1..4),
        prop::sample::select(&OLD_RECORDS[..]),
    );
    if let Err(e) = runner.run(&drawn, |(indents, old)| {
        rt.block_on(first_start(rt.clone(), &indents, old, loro))
    }) {
        panic!("loro={loro}: {e}");
    }
}

#[test]
fn a_first_start_keeps_the_spaces_that_the_file_lost_with_loro() {
    keeps_the_spaces(true);
}

#[test]
fn a_first_start_keeps_the_spaces_that_the_file_lost_without_loro() {
    keeps_the_spaces(false);
}
