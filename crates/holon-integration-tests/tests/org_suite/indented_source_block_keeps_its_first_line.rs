//! A person indents the source blocks of a page in its org file. After
//! Holon's next write to that file each first line still has its indentation.
//!
//! With the Loro store, a store whose SQL copy (and so its file) lost those
//! spaces gets them back from the document at the next start. An edit made
//! outside before that start is merged; where it gave the block another
//! indentation, the file with the edit is kept as a conflict copy.
//!
//! @pbt kind harness
//! @pbt covers source-indent-roundtrip — file -> store -> file keeps the
//!   spaces at the start of a source block, also over a start

use std::sync::Arc;

use holon_api::QueryLanguage;
use holon_filesystem::FileSystem;
use holon_integration_tests::TestEnvironment;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use super::conflict_copy_on_adoption::conditions;
use super::conflict_copy_on_adoption::conflict_copies;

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
    env.settle().await;
    let text = file(&env, PAGE).await;
    for (i, body) in bodies.iter().enumerate() {
        assert!(
            text.contains(&source_block(i, body.trim_start())),
            "the file did not follow the SQL copy:\n{text}"
        );
    }
    let other = file(&env, OTHER).await;

    env.stop_app().await.expect("stop");
    let mut overruled = None;
    if let Some(kind) = case.edit_while_stopped {
        let on_disk = bodies[0].trim_start().to_string();
        let edit = |text: &str| match kind {
            Edit::WordOfFirstLine => text.replace("if x", "if edited"),
            Edit::WordOfLastLine => text.replace('y', "edited"),
            Edit::Indentation => body(7, "edited"),
        };
        let edited = source_block(0, &edit(&on_disk));
        let text = text.replacen(&source_block(0, &on_disk), &edited, 1);
        env.write_org_file(PAGE, &text).await.expect("edit outside");
        if matches!(kind, Edit::Indentation) && on_disk != bodies[0] {
            overruled = Some(edited);
        } else {
            bodies[0] = edit(&bodies[0]);
        }
    }
    env.start_app(true).await.expect("start again");
    env.settle().await;
    check_bodies(&env, "after the start", &bodies).await?;
    prop_assert_eq!(file(&env, OTHER).await, other);
    let copies = conflict_copies(&env).await;
    match overruled {
        Some(edited) => {
            prop_assert!(
                matches!(&copies[..], [(_, text)] if text.contains(&edited)),
                "the outside edit is in no conflict copy: {copies:?}"
            );
            let copy = copies[0].0.display().to_string();
            let named = conditions(&env);
            prop_assert!(
                named
                    .iter()
                    .any(|c| c.contains("FileEditOverruled") && c.contains(&copy)),
                "no notice names the conflict copy {copy}: {named:?}"
            );
        }
        None => prop_assert!(copies.is_empty(), "nothing was in conflict: {copies:?}"),
    }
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
