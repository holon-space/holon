//! Experiment: a page kept without a stored view of its own, from the change
//! events of the view `block`. Each planted fault must turn the property red.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use holon::di::test_helpers::create_test_engine;
use holon_core::storage::StorageEntity;
use holon_turso::commit_event::CommitChange;
use holon_turso::turso::DbHandle;
use proptest::prelude::*;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TryRecvError;

const PAGE: &str = "block:page";
const OTHER_PAGE: &str = "block:other-page";
const ALL: &str = "SELECT * FROM block";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    None,
    /// (a) The first read comes before the listener.
    ReadBeforeListen,
    /// (b) An update does not take the row off the page it leaves.
    ForgetsMoveOut,
    /// (b) A block that comes in brings no children.
    ForgetsChildren,
    /// (c) A full channel drops the commit and says nothing.
    SilentWhenFull,
}

type Rows = BTreeMap<String, Row>;

#[derive(Clone, Debug, PartialEq)]
struct Row {
    parent: String,
    drawn: String,
}

fn keyed(row: &StorageEntity) -> (String, Row) {
    let text = |key: &str| {
        row.get(key)
            .and_then(|v| v.as_string())
            .unwrap_or_else(|| panic!("a block row without {key}: {row:?}"))
            .to_string()
    };
    let drawn: BTreeMap<String, String> = row
        .iter()
        .filter(|(k, _)| k.to_string() != "_rowid")
        .map(|(k, v)| (k.to_string(), format!("{v:?}")))
        .collect();
    let row = Row {
        parent: text("parent_id"),
        drawn: format!("{drawn:?}"),
    };
    (text("id"), row)
}

/// `root` and everything below it.
fn subtree_sql(root: &str) -> String {
    format!(
        "WITH RECURSIVE below(id) AS (SELECT id FROM block WHERE id = '{root}' UNION SELECT b.id \
         FROM block b JOIN below ON b.parent_id = below.id) SELECT b.* FROM block b JOIN below ON \
         b.id = below.id"
    )
}

async fn read(db: &DbHandle, sql: &str) -> Rows {
    let rows = db.query(sql, HashMap::new()).await.expect("read blocks");
    rows.iter().map(keyed).collect()
}

/// The changes one commit made to `block`.
type Commit = Vec<CommitChange>;

/// The rows as of now, and each later commit. The stream ends when the reader
/// is `capacity` commits behind.
async fn listen(
    db: &DbHandle,
    sql: &str,
    capacity: usize,
    fault: Fault,
) -> (Rows, mpsc::Receiver<Commit>, turso::CallbackId) {
    let (tx, rx) = mpsc::channel(capacity);
    let state = Mutex::new((Some(tx), Commit::new()));
    let early = match fault {
        Fault::ReadBeforeListen => {
            let rows = read(db, sql).await;
            tokio::time::sleep(Duration::from_millis(5)).await;
            Some(rows)
        }
        _ => None,
    };
    let (rows_tx, rows_rx) = std::sync::mpsc::channel();
    let id = db
        .listen_from_snapshot(
            sql,
            move |event| {
                let mut state = state.lock().expect("no panic under the lock");
                if event.relation() == "block" {
                    let changes = event.changes().expect("a block row decodes");
                    state.1.extend(changes);
                }
                let at = event.envelope();
                if at.index + 1 < at.len {
                    return;
                }
                let commit = std::mem::take(&mut state.1);
                if commit.is_empty() {
                    return;
                }
                let full = state
                    .0
                    .as_ref()
                    .is_some_and(|tx| tx.try_send(commit).is_err());
                if full && fault != Fault::SilentWhenFull {
                    state.0 = None;
                }
            },
            move |rows| rows_tx.send(rows).expect("the reader waits"),
        )
        .await
        .expect("listen from a snapshot");
    let rows = rows_rx.recv().expect("the snapshot was read");
    let rows = early.unwrap_or_else(|| rows.iter().map(keyed).collect());
    (rows, rx, id)
}

#[derive(Default, Debug)]
struct Counts {
    commits: usize,
    fresh_reads: usize,
    subtree_reads: usize,
}

struct PageReader {
    db: DbHandle,
    capacity: usize,
    fault: Fault,
    rows: Rows,
    commits: mpsc::Receiver<Commit>,
    listener: turso::CallbackId,
    counts: Counts,
}

impl PageReader {
    async fn open(db: DbHandle, capacity: usize, fault: Fault) -> Self {
        let (rows, commits, listener) = listen(&db, &subtree_sql(PAGE), capacity, fault).await;
        Self {
            db,
            capacity,
            fault,
            rows,
            commits,
            listener,
            counts: Counts::default(),
        }
    }

    /// Applies every commit made so far.
    async fn catch_up(&mut self) {
        loop {
            match self.commits.try_recv() {
                Ok(commit) => self.apply(commit).await,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    self.counts.fresh_reads += 1;
                    self.db
                        .stop_listening(self.listener)
                        .await
                        .expect("stop the ended listener");
                    (self.rows, self.commits, self.listener) =
                        listen(&self.db, &subtree_sql(PAGE), self.capacity, self.fault).await;
                }
            }
        }
    }

    async fn apply(&mut self, commit: Commit) {
        self.counts.commits += 1;
        let before: BTreeSet<String> = self.rows.keys().cloned().collect();
        let mut upserts = Rows::new();
        for change in &commit {
            match change {
                CommitChange::Delete(row) if self.fault != Fault::ForgetsMoveOut => {
                    self.rows.remove(&keyed(row).0);
                }
                CommitChange::Delete(_) => {}
                CommitChange::Upsert(row) => {
                    let (id, row) = keyed(row);
                    upserts.insert(id, row);
                }
            }
        }
        // A row may be named before its parent.
        loop {
            let reached: Vec<String> = upserts
                .iter()
                .filter(|(id, row)| *id == PAGE || self.rows.contains_key(&row.parent))
                .map(|(id, _)| id.clone())
                .collect();
            if reached.is_empty() {
                break;
            }
            for id in reached {
                let row = upserts.remove(&id).expect("just listed");
                self.rows.insert(id.clone(), row);
                if !before.contains(&id) && self.fault != Fault::ForgetsChildren {
                    self.counts.subtree_reads += 1;
                    self.rows.extend(read(&self.db, &subtree_sql(&id)).await);
                }
            }
        }
        self.drop_unreachable();
    }

    fn drop_unreachable(&mut self) {
        loop {
            let gone: Vec<String> = self
                .rows
                .iter()
                .filter(|(id, row)| *id != PAGE && !self.rows.contains_key(&row.parent))
                .map(|(id, _)| id.clone())
                .collect();
            if gone.is_empty() {
                return;
            }
            for id in gone {
                self.rows.remove(&id);
            }
        }
    }
}

/// Indexes are taken modulo the blocks that exist.
#[derive(Clone, Debug)]
enum Write {
    Text(usize, String),
    Tag(usize, bool),
    Create(usize),
    Delete(usize),
    Move(usize, usize),
}

fn write() -> impl Strategy<Value = Write> {
    let i = any::<usize>;
    prop_oneof![
        3 => (i(), "[a-z]{0,6}").prop_map(|(b, text)| Write::Text(b, text)),
        1 => (i(), any::<bool>()).prop_map(|(b, on)| Write::Tag(b, on)),
        2 => i().prop_map(Write::Create),
        1 => i().prop_map(Write::Delete),
        3 => (i(), i()).prop_map(|(b, to)| Write::Move(b, to)),
    ]
}

/// The tree the writes make; the two pages are never moved or deleted.
struct Tree {
    parents: BTreeMap<String, String>,
    created: usize,
}

impl Tree {
    fn insert(&mut self, parent: String) -> String {
        self.created += 1;
        let id = format!("block:b{}", self.created);
        let sql = format!(
            "INSERT INTO block_raw (id, parent_id, content) VALUES ('{id}', '{parent}', 'new')"
        );
        self.parents.insert(id, parent);
        sql
    }

    fn below(&self, id: &str, root: &str) -> bool {
        let mut at = Some(id);
        while let Some(id) = at {
            if id == root {
                return true;
            }
            at = self.parents.get(id).map(String::as_str);
        }
        false
    }

    /// `None` when there is no block to write to, or a move would make a loop.
    fn sql(&mut self, write: &Write) -> Option<String> {
        let block = |i: &usize| {
            let n = self.parents.len();
            (n > 0).then(|| self.parents.keys().nth(i % n).expect("in range").clone())
        };
        let place = |i: &usize| match i % (self.parents.len() + 2) {
            0 => PAGE.to_string(),
            1 => OTHER_PAGE.to_string(),
            n => self.parents.keys().nth(n - 2).expect("in range").clone(),
        };
        match write {
            Write::Text(b, text) => Some(format!(
                "UPDATE block_raw SET content = '{text}' WHERE id = '{}'",
                block(b)?
            )),
            Write::Tag(b, true) => Some(format!(
                "INSERT OR IGNORE INTO block_tags (block_id, tag) VALUES ('{}', 'drawn')",
                block(b)?
            )),
            Write::Tag(b, false) => Some(format!(
                "DELETE FROM block_tags WHERE block_id = '{}'",
                block(b)?
            )),
            Write::Create(parent) => {
                let parent = place(parent);
                Some(self.insert(parent))
            }
            Write::Delete(b) => {
                let id = block(b)?;
                if self.parents.values().any(|parent| *parent == id) {
                    return None;
                }
                self.parents.remove(&id);
                Some(format!("DELETE FROM block_raw WHERE id = '{id}'"))
            }
            Write::Move(b, to) => {
                let (id, to) = (block(b)?, place(to));
                if self.below(&to, &id) {
                    return None;
                }
                let sql = format!("UPDATE block_raw SET parent_id = '{to}' WHERE id = '{id}'");
                self.parents.insert(id, to);
                Some(sql)
            }
        }
    }

    fn transaction(&mut self, writes: &[Write]) -> Vec<(String, Vec<turso::Value>)> {
        writes
            .iter()
            .filter_map(|w| self.sql(w))
            .map(|sql| (sql, Vec::new()))
            .collect()
    }
}

async fn vault(
    blocks: usize,
) -> (
    std::sync::Arc<holon::api::backend_engine::BackendEngine>,
    Tree,
) {
    let engine = create_test_engine().await.expect("boot an engine");
    let mut tree = Tree {
        parents: BTreeMap::new(),
        created: 0,
    };
    let mut statements: Vec<_> = [PAGE, OTHER_PAGE]
        .iter()
        .map(|id| {
            format!(
                "INSERT INTO block_raw (id, parent_id, content) VALUES ('{id}', \
                 'sentinel:no_parent', 'a page')"
            )
        })
        .collect();
    statements.extend((0..blocks).map(|_| tree.insert(PAGE.to_string())));
    let statements = statements
        .into_iter()
        .map(|sql| (sql, Vec::new()))
        .collect();
    engine
        .db_handle()
        .transaction(statements)
        .await
        .expect("fill the vault");
    (engine, tree)
}

#[derive(Clone, Debug)]
struct Case {
    blocks: usize,
    /// One transaction each.
    writes: Vec<Vec<Write>>,
    capacity: usize,
    /// The reader catches up after each write whose turn is `true`.
    awake: Vec<bool>,
}

fn case() -> impl Strategy<Value = Case> {
    let writes = proptest::collection::vec(proptest::collection::vec(write(), 1..4), 1..25);
    (
        0..6usize,
        writes,
        prop_oneof![1..4usize, Just(1000)],
        proptest::collection::vec(any::<bool>(), 25),
    )
        .prop_map(|(blocks, writes, capacity, awake)| Case {
            blocks,
            writes,
            capacity,
            awake,
        })
}

fn run<F: Future>(test: F) -> F::Output {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(test)
}

/// The kept page is the page of a fresh read, also when it opens in the
/// middle of the writes.
async fn page_is_that_of_a_fresh_read(case: Case, fault: Fault) -> Result<Counts, TestCaseError> {
    let (engine, mut tree) = vault(case.blocks).await;
    let db = engine.db_handle();
    let transactions: Vec<_> = case.writes.iter().map(|w| tree.transaction(w)).collect();
    let half = transactions.len() / 2;
    let (while_opening, after) = transactions.split_at(half);
    let writer = async {
        for statements in while_opening.iter().filter(|s| !s.is_empty()) {
            db.transaction(statements.clone()).await.expect("write");
        }
    };
    let (mut page, ()) = tokio::join!(PageReader::open(db.clone(), case.capacity, fault), writer);
    for (statements, awake) in after.iter().zip(&case.awake) {
        if !statements.is_empty() {
            db.transaction(statements.clone()).await.expect("write");
        }
        if *awake {
            page.catch_up().await;
            prop_assert_eq!(&page.rows, &read(&db, &subtree_sql(PAGE)).await);
        }
    }
    page.catch_up().await;
    prop_assert_eq!(&page.rows, &read(&db, &subtree_sql(PAGE)).await);
    Ok(page.counts)
}

fn runner(cases: u32) -> proptest::test_runner::TestRunner {
    proptest::test_runner::TestRunner::new(ProptestConfig {
        cases,
        failure_persistence: None,
        max_shrink_iters: 30,
        ..ProptestConfig::default()
    })
}

#[test]
fn a_page_kept_from_the_stream_is_that_of_a_fresh_read() {
    let total = std::cell::RefCell::new(Counts::default());
    runner(100)
        .run(&case(), |case| {
            let counts = run(page_is_that_of_a_fresh_read(case, Fault::None))?;
            let mut total = total.borrow_mut();
            total.commits += counts.commits;
            total.fresh_reads += counts.fresh_reads;
            total.subtree_reads += counts.subtree_reads;
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
    let total = total.into_inner();
    println!("[stream]\tcounts\t{total:?}");
    assert!(
        total.commits > 0 && total.fresh_reads > 0 && total.subtree_reads > 0,
        "the cases must reach every way of the reader: {total:?}"
    );
}

fn is_found(fault: Fault) {
    let result = runner(100).run(&case(), |case| {
        run(page_is_that_of_a_fresh_read(case, fault)).map(|_| ())
    });
    println!("[stream]\tfault\t{fault:?}\tfound {}", result.is_err());
    assert!(result.is_err(), "{fault:?} is not found");
}

#[test]
fn fault_read_before_listen_is_found() {
    is_found(Fault::ReadBeforeListen);
}

#[test]
fn fault_forgets_move_out_is_found() {
    is_found(Fault::ForgetsMoveOut);
}

#[test]
fn fault_forgets_children_is_found() {
    is_found(Fault::ForgetsChildren);
}

#[test]
fn fault_silent_when_full_is_found() {
    is_found(Fault::SilentWhenFull);
}

/// (d) The k-th commit that arrives leads to the state after the k-th
/// transaction that changed a block: none is split, joined or out of order.
#[test]
fn the_changes_of_a_transaction_come_together() {
    let writes = proptest::collection::vec(proptest::collection::vec(write(), 1..6), 1..20);
    runner(80)
        .run(&(0..6usize, writes), |(blocks, writes)| {
            run(async {
                let (engine, mut tree) = vault(blocks).await;
                let db = engine.db_handle();
                let (mut rows, mut commits, _) = listen(&db, ALL, 1000, Fault::None).await;
                let mut state = rows.clone();
                for writes in &writes {
                    let statements = tree.transaction(writes);
                    if !statements.is_empty() {
                        db.transaction(statements).await.expect("write");
                    }
                    let next = read(&db, ALL).await;
                    if next == state {
                        prop_assert!(commits.try_recv().is_err(), "a commit without a change");
                        continue;
                    }
                    let commit = commits.try_recv();
                    prop_assert!(commit.is_ok(), "no commit for {:?}", writes);
                    let (deletes, upserts): (Vec<_>, Vec<_>) = commit
                        .expect("checked")
                        .into_iter()
                        .partition(|change| matches!(change, CommitChange::Delete(_)));
                    for change in deletes.iter().chain(&upserts) {
                        match change {
                            CommitChange::Delete(row) => {
                                rows.remove(&keyed(row).0);
                            }
                            CommitChange::Upsert(row) => {
                                rows.extend([keyed(row)]);
                            }
                        }
                    }
                    prop_assert_eq!(&rows, &next);
                    prop_assert!(commits.try_recv().is_err(), "a second commit for one write");
                    state = next;
                }
                Ok(())
            })
        })
        .unwrap_or_else(|e| panic!("{e}"));
}

/// Row changes for one letter, and what listeners cost the writer.
#[test]
fn a_letter_costs_its_own_line() {
    run(async {
        for lines in [10, 1000] {
            let (engine, _) = vault(lines).await;
            let db = engine.db_handle();
            let mut readers = Vec::new();
            for open in [0, 1, 10, 100] {
                while readers.len() < open {
                    readers.push(PageReader::open(db.clone(), 1000, Fault::None).await);
                }
                let mut times: Vec<_> = Vec::new();
                for i in 0..21 {
                    let sql = format!(
                        "UPDATE block_raw SET content = 'typed {open} {i}' WHERE id = 'block:b1'"
                    );
                    let started = Instant::now();
                    db.transaction(vec![(sql, Vec::new())])
                        .await
                        .expect("write");
                    times.push(started.elapsed());
                }
                times.sort();
                println!(
                    "[stream]\tletter\tlines {lines}\treaders {open}\twrite us {}",
                    times[10].as_micros()
                );
                for page in &mut readers {
                    let mut commits = 0;
                    while let Ok(commit) = page.commits.try_recv() {
                        commits += 1;
                        assert_eq!(commit.len(), 2, "one line, its old and its new image");
                        page.apply(commit).await;
                    }
                    assert_eq!(commits, 21, "each reader hears each letter once");
                    assert_eq!(page.counts.subtree_reads, 0, "a letter reads nothing");
                }
            }
        }
    });
}
