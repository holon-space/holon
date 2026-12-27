//! An org ingest under a heading another file holds a copy of orders only
//! blocks that keep a row.
//!
//! `DayPage.org` owns a heading; `Archive.org` holds a copy of it with some of
//! its children. More children are added to the owner after the paste. Then
//! the owner's file drops some child lines.
//!
//! No case takes a row out of the database of a stopped app: no act of a
//! person does that, and the file sync reads it as a deletion in Holon.
//!
//! @pbt kind harness
//! @pbt covers cross-doc-membership(ingest) — the sibling order an ingest
//! writes holds only blocks with a row: a deleted unheld child leaves it, and
//! the file is never refused
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone reaches this
//! only through a long copy sequence

use std::sync::Arc;
use std::time::Duration;

use holon_integration_tests::TestEnvironment;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use crate::boot_suite::kept_copies::file_sync_notices;
use crate::boot_suite::kept_copies::says_refused;

const PARENT: &str = "cp-parent";

/// The copied heading's children in the owner's file order. `held[i]`: the
/// copy holds child `i` (it existed at the paste); the others are added to the
/// owner after the paste. `gone`: the children whose lines the owner's file
/// drops then.
#[derive(Debug, Clone)]
struct CopyCase {
    held: Vec<bool>,
    gone: Vec<usize>,
}

impl CopyCase {
    /// The children that the owner keeps, in file order.
    fn kept(&self) -> Vec<usize> {
        (0..self.held.len())
            .filter(|i| !self.gone.contains(i))
            .collect()
    }

    fn deletes_a_child(&self, held: bool) -> bool {
        self.gone.iter().any(|i| self.held[*i] == held)
    }
}

fn copy_case() -> impl proptest::strategy::Strategy<Value = CopyCase> {
    use proptest::prelude::*;
    (2usize..=6)
        .prop_flat_map(|n| {
            (
                proptest::collection::vec(proptest::bool::weighted(0.5), n),
                proptest::collection::vec(proptest::bool::weighted(0.6), n),
            )
        })
        .prop_filter("a dropped line set is not empty", |(_, mask)| {
            mask.iter().any(|g| *g)
        })
        .prop_map(|(held, mask)| CopyCase {
            gone: (0..held.len()).filter(|i| mask[*i]).collect(),
            held,
        })
}

fn child(i: usize) -> String {
    format!("cp-c{i}")
}

fn heading(stars: &str, title: &str, id: &str) -> String {
    format!("{stars} {title}\n:PROPERTIES:\n:ID: {id}\n:END:\n")
}

/// `DayPage.org` with the copied heading titled `title` over `children`.
fn day_page(title: &str, children: &[usize]) -> String {
    let mut text = String::from("#+TITLE: DayPage\n#+ID: cp-daypage\n");
    text.push_str(&heading("*", title, PARENT));
    for i in children {
        text.push_str(&heading("**", &format!("Child {i}"), &child(*i)));
    }
    text.push_str(&heading("*", "Day keeps this", "cp-day-own"));
    text
}

fn archive(children: &[usize]) -> String {
    let mut text = String::from("#+TITLE: Archive\n#+ID: cp-archive\n");
    text.push_str(&heading("*", "Parent", PARENT));
    for i in children {
        text.push_str(&heading("**", &format!("Child {i}"), &child(*i)));
    }
    text.push_str(&heading("*", "Archive own line", "cp-archive-own"));
    text
}

fn runtime() -> Arc<tokio::runtime::Runtime> {
    Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime"),
    )
}

async fn settle(env: &TestEnvironment) {
    let seq = env.org_fs.last_change_seq();
    env.wait_for_org_change_processed(seq, Duration::from_secs(20))
        .await;
    tokio::time::sleep(Duration::from_millis(800)).await;
}

async fn save_and_settle(env: &TestEnvironment, name: &str, body: &str) {
    env.write_org_file(name, body)
        .await
        .unwrap_or_else(|e| panic!("write {name}: {e:#}"));
    settle(env).await;
}

/// The children of the copied heading in `block_raw`, in `sort_key` order.
async fn stored_children(env: &TestEnvironment) -> Vec<String> {
    env.query_sql(&format!(
        "SELECT id FROM block_raw WHERE parent_id = 'block:{PARENT}' ORDER BY sort_key, id"
    ))
    .await
    .unwrap_or_else(|e| panic!("read the stored children: {e:#}"))
    .into_iter()
    .map(|r| match r.get("id") {
        Some(holon_api::Value::String(s)) => s.clone(),
        other => panic!("id of a block_raw row: {other:?}"),
    })
    .collect()
}

/// The ids of the copied heading's children in `DayPage.org`, in file order.
async fn disk_children(env: &TestEnvironment) -> Vec<String> {
    let path = env.org_root().join("DayPage.org");
    let disk = holon_filesystem::FileSystem::read_to_string(env.org_fs.as_ref(), &path)
        .await
        .unwrap_or_else(|e| panic!("read DayPage.org: {e}"));
    disk.lines()
        .filter_map(|l| l.trim().strip_prefix(":ID: "))
        .filter(|id| id.starts_with("cp-c"))
        .map(|id| format!("block:{id}"))
        .collect()
}

async fn wait_for_rows(env: &TestEnvironment, ids: &[usize]) {
    let mut stored = Vec::new();
    for _ in 0..200 {
        stored = stored_children(env).await;
        if ids
            .iter()
            .all(|i| stored.contains(&format!("block:{}", child(*i))))
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("children {ids:?} never landed: {stored:?}");
}

/// How many lines of Holon have the text of child `i`.
async fn lines_of(env: &TestEnvironment, i: usize) -> usize {
    env.query_sql(&format!(
        "SELECT id FROM block_raw WHERE content = 'Child {i}'"
    ))
    .await
    .unwrap_or_else(|e| panic!("read the lines of child {i}: {e:#}"))
    .len()
}

async fn run_case(rt: Arc<tokio::runtime::Runtime>, case: &CopyCase) -> Result<(), TestCaseError> {
    let n = case.held.len();
    let all: Vec<usize> = (0..n).collect();
    let pasted: Vec<usize> = all.iter().copied().filter(|i| case.held[*i]).collect();

    let env = TestEnvironment::new(rt).expect("TestEnvironment::new");
    env.set_enable_loro(false);
    env.write_org_file("DayPage.org", &day_page("Parent", &pasted))
        .await
        .expect("write DayPage.org");
    env.start_app(true).await.expect("start_app");
    wait_for_rows(&env, &pasted).await;
    settle(&env).await;
    save_and_settle(&env, "Archive.org", &archive(&pasted)).await;
    save_and_settle(&env, "DayPage.org", &day_page("Parent", &all)).await;
    wait_for_rows(&env, &all).await;

    let kept = case.kept();
    save_and_settle(&env, "DayPage.org", &day_page("Parent", &kept)).await;

    let want: Vec<String> = kept
        .iter()
        .map(|i| format!("block:{}", child(*i)))
        .collect();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let (stored, disk) = loop {
        let stored = stored_children(&env).await;
        let disk = disk_children(&env).await;
        if (stored == want && disk == want) || std::time::Instant::now() >= deadline {
            break (stored, disk);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let mut refused = file_sync_notices(&env);
    refused.retain(|n| says_refused(n, "DayPage.org") || says_refused(n, "Archive.org"));
    proptest::prop_assert!(
        refused.is_empty(),
        "no org file is refused: {refused:?} ({case:?})"
    );
    proptest::prop_assert_eq!(
        &stored,
        &want,
        "block_raw holds the kept children in file order"
    );
    proptest::prop_assert_eq!(&disk, &want, "DayPage.org shows the kept children");
    let archive = env.org_root().join("Archive.org");
    let archive = holon_filesystem::FileSystem::read_to_string(env.org_fs.as_ref(), &archive)
        .await
        .unwrap_or_else(|e| panic!("read Archive.org: {e}"));
    for i in &case.gone {
        proptest::prop_assert_eq!(
            (
                archive.contains(&format!("** Child {i}\n")),
                lines_of(&env, *i).await > 0
            ),
            (case.held[*i], case.held[*i]),
            "a dropped child lives in Archive.org and in Holon exactly when the copy holds it: \
             child {} of {:?}\n{}",
            i,
            case,
            archive
        );
    }
    Ok(())
}

#[test]
fn ingest_under_a_copied_heading_orders_only_children_with_a_row() {
    let rt = runtime();
    let drawn = std::cell::Cell::new([0usize; 2]);
    let check = |case: CopyCase| rt.block_on(run_case(rt.clone(), &case));

    // A child added after the paste is deleted from the owner's file.
    check(CopyCase {
        held: vec![true, false],
        gone: vec![1],
    })
    .expect("static example: an unheld child is deleted");
    // The person deletes a child from the owner's file, and the copy holds it.
    check(CopyCase {
        held: vec![true, true, false],
        gone: vec![1],
    })
    .expect("static example: a held child is deleted");

    TestRunner::new(Config {
        cases: 12,
        failure_persistence: None,
        ..Config::default()
    })
    .run(&copy_case(), |case| {
        let mut counts = drawn.get();
        for held in [false, true] {
            counts[usize::from(held)] += usize::from(case.deletes_a_child(held));
        }
        drawn.set(counts);
        check(case)
    })
    .expect("ingest under a copied heading");
    let [unheld, held] = drawn.get();
    assert!(
        unheld > 0 && held > 0,
        "the generator must draw both: {unheld} cases delete an unheld child, {held} a held one"
    );
}
