//! [`StorePort`] over the SQL block tables, for the mode without Loro: one
//! document, and nothing in it is ever "not loaded".

mod fields;
mod plan;
mod reads;
mod view;

use std::sync::Arc;
use std::sync::Mutex;

use anyhow::Context;
use async_trait::async_trait;
use holon_api::Clock;
use holon_api::StorageEntity;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::DecideUnderLock;
use holon_file_sync::store_port::EndNotKnown;
use holon_file_sync::store_port::MovedFrom;
use holon_file_sync::store_port::OldLine;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StorePort;
use holon_file_sync::store_port::StoreView;
use holon_file_sync::store_port::Wants;
use holon_file_sync::types::ChangeNo;
use holon_file_sync::types::Reason;
use holon_turso::turso::DbHandle;
use holon_turso::turso::TxNext;
use plan::Stop;
use reads::Known;
use reads::Read;

type Stmt = (String, Vec<turso::Value>);

/// A page has its own file; the content of a page below a block is no part of
/// that block.
fn is_page(b: &holon_api::block::Block) -> bool {
    b.tags.contains("Page")
}

pub struct SqlStore {
    db: DbHandle,
    clock: Arc<dyn Clock>,
    /// Names the life of the block table: a table made again (a rebuild, a new
    /// file) has another one, so a base of the old life never reads `Deleted`.
    version: String,
    #[cfg(feature = "test-helpers")]
    seams: Arc<seams::Seams>,
}

impl SqlStore {
    /// The row `sentinel:no_parent` is made with the block table and goes with
    /// it; its `created_at` stamps the life of the table at the first open.
    pub async fn open(db: DbHandle, clock: Arc<dyn Clock>) -> anyhow::Result<Self> {
        // ALLOW(physical_time): it only names this life of the table; no time
        // is compared
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis();
        db.execute(
            // ALLOW(sole_block_writer): stamps only the sentinel row, never a
            // block.
            "UPDATE block_raw SET created_at = ?1 \
             WHERE id = 'sentinel:no_parent' AND created_at = 0",
            vec![turso::Value::Integer(i64::try_from(now)?)],
        )
        .await
        .context("stamp the life of the block table")?;
        let rows = db
            .query_positional(
                "SELECT created_at FROM block_raw WHERE id = 'sentinel:no_parent'",
                Vec::new(),
            )
            .await
            .context("read the life of the block table")?;
        let life = match rows.as_slice() {
            [row] => match row.get("created_at") {
                Some(holon_api::Value::Integer(n)) if *n != 0 => *n,
                other => anyhow::bail!("the sentinel row has created_at {other:?}"),
            },
            rows => anyhow::bail!("{} rows are the sentinel of the block table", rows.len()),
        };
        let version = planted_faults::fault!(
            "holon-file-sync-ports::sql-version-is-a-constant",
            format!("sql:{life}"),
            "sql:one-database".to_string()
        );
        Ok(Self {
            db,
            clock,
            version,
            #[cfg(feature = "test-helpers")]
            seams: Default::default(),
        })
    }

    /// Reads, decides and writes in one transaction: no other writer comes
    /// between.
    async fn run(&self, stage: Stage) -> Result<(End, ChangeNo), EndNotKnown> {
        let before = self.db.cdc_emitted_watermark();
        let mut deciding = Deciding {
            db: self.db.clone(),
            clock: self.clock.clone(),
            before,
            version: self.version.clone(),
            origin: origin(),
            known: Known::default(),
            asked: stage.missing(&Known::default()),
            stage: Some(stage),
        };
        let first = deciding.statements();
        let slot = Arc::new(Mutex::new(None));
        let out = slot.clone();
        #[cfg(feature = "test-helpers")]
        let seams = self.seams.clone();
        let committed = self
            .db
            .transaction_decided(
                first,
                Box::new(move |rows| {
                    #[cfg(feature = "test-helpers")]
                    seams.count_reads(&rows);
                    let (end, next) = match deciding.next(rows) {
                        Ok(Next::Read(reads)) => return TxNext::Read(reads),
                        Ok(Next::End(end)) => (end, TxNext::Nothing),
                        Ok(Next::Write(mut statements)) => {
                            #[cfg(feature = "test-helpers")]
                            seams.before_write(&mut statements);
                            if planted_faults::fault!(
                                "holon-file-sync-ports::sql-batch-not-one-transaction",
                                false,
                                true
                            ) && statements.len() > 1
                            {
                                let alone = |sql: &str| (sql.to_string(), Vec::new());
                                statements.splice(1..1, [alone("COMMIT"), alone("BEGIN")]);
                            }
                            if planted_faults::fault!(
                                "holon-file-sync-ports::sql-done-without-a-commit",
                                false,
                                true
                            ) {
                                statements.extend([
                                    ("ROLLBACK".to_string(), Vec::new()),
                                    ("BEGIN".to_string(), Vec::new()),
                                ]);
                            }
                            (End::Planned, TxNext::Write(statements))
                        }
                        Err(stop) => (End::Stopped(stop), TxNext::Nothing),
                    };
                    // The caller holds `out` until the actor answers, and no
                    // one else locks it.
                    if let Ok(mut slot) = out.lock() {
                        *slot = Some(end);
                    }
                    next
                }),
            )
            .await
            .map_err(end)?;
        let ended = slot
            .lock()
            .expect("the actor never panics while it holds the slot")
            .take()
            .expect("the closure ran on the actor");
        assert_eq!(
            committed.is_some(),
            matches!(ended, End::Planned),
            "the actor answered {committed:?} to a decision it did not get"
        );
        Ok((ended, self.change_no(before)))
    }

    /// The number of the last change that the commit, now ended, can have.
    fn change_no(&self, before: u64) -> ChangeNo {
        ChangeNo(planted_faults::fault!(
            "holon-file-sync-ports::sql-change-no-too-low",
            self.db.cdc_emitted_watermark(),
            before
        ))
    }
}

/// The span of the caller, as the block writer of the app stamps it. The actor
/// runs in another span.
fn origin() -> String {
    holon_api::ChangeOrigin::local_with_current_span().to_json()
}

fn end(e: impl std::fmt::Display) -> EndNotKnown {
    EndNotKnown(format!("{e:#}"))
}

fn stopped(stop: Stop) -> Result<Applied, EndNotKnown> {
    match stop {
        Stop::Answer(a) => Ok(*a),
        Stop::Wrong(e) => Err(end(e)),
        Stop::Contract(why) => panic!("the store port was called against its contract: {why}"),
    }
}

/// What the closure of [`SqlStore::run`] hands out of the actor.
#[derive(Debug)]
enum End {
    Seen(StoreView),
    NoChange,
    Stopped(Stop),
    Planned,
}

#[async_trait]
impl StorePort for SqlStore {
    async fn view(&self, wants: &Wants) -> Result<StoreView, EndNotKnown> {
        match self.run(Stage::Look(wants.clone(), None)).await? {
            (End::Seen(view), _) => Ok(view),
            (End::Stopped(Stop::Wrong(e)), _) => Err(end(e)),
            (other, _) => unreachable!("a view ended as {other:?}"),
        }
    }

    async fn apply(&self, change: StoreChange) -> Result<Applied, EndNotKnown> {
        if let Err(stop) = plan::contract_of(&change) {
            return stopped(stop);
        }
        match self.run(Stage::Plan(change)).await? {
            (End::Planned, no) => Ok(Applied::Done(no)),
            (End::Stopped(stop), _) => stopped(stop),
            (other, _) => unreachable!("a change ended as {other:?}"),
        }
    }

    async fn apply_decided(
        &self,
        wants: &Wants,
        decide: DecideUnderLock,
    ) -> Result<Option<Applied>, EndNotKnown> {
        match self.run(Stage::Look(wants.clone(), Some(decide))).await? {
            (End::Planned, no) => Ok(Some(Applied::Done(no))),
            (End::Stopped(stop), _) => stopped(stop).map(Some),
            (End::NoChange, _) => Ok(None),
            (other, _) => unreachable!("a decision ended as {other:?}"),
        }
    }

    async fn save(&self, doc: &StoreDoc) -> Result<ChangeNo, Reason> {
        if *doc != StoreDoc::Global {
            return Err(Reason(format!("the SQL store holds no document {doc:?}")));
        }
        // A commit waits for the sync of the log (synchronous mode FULL), so
        // every ended change is on the disk already.
        Ok(ChangeNo(self.db.cdc_emitted_watermark()))
    }

    async fn old_lines(&self, moved: &[MovedFrom]) -> Result<Vec<OldLine>, EndNotKnown> {
        if moved.is_empty() {
            return Ok(Vec::new());
        }
        Err(EndNotKnown(
            "the SQL store has one document: no line moved between documents".to_string(),
        ))
    }
}

/// One call on the actor. It never panics: each end is handed out as an
/// [`End`].
struct Deciding {
    db: DbHandle,
    clock: Arc<dyn Clock>,
    /// The counter before the transaction.
    before: u64,
    version: String,
    origin: String,
    /// The reads whose rows come next.
    asked: Vec<Read>,
    known: Known,
    stage: Option<Stage>,
}

enum Stage {
    /// Without a function that decides, the view itself is the end.
    Look(Wants, Option<DecideUnderLock>),
    Plan(StoreChange),
}

impl Stage {
    fn missing(&self, known: &Known) -> Vec<Read> {
        match self {
            Stage::Look(wants, _) => view::missing_for(wants, known),
            Stage::Plan(change) => reads::missing(&plan::asks_of(change), known),
        }
    }
}

enum Next {
    Read(Vec<Stmt>),
    Write(Vec<Stmt>),
    End(End),
}

impl Deciding {
    fn statements(&self) -> Vec<Stmt> {
        self.asked.iter().map(Read::sql).collect()
    }

    fn next(&mut self, rows: Vec<Vec<StorageEntity>>) -> Result<Next, Stop> {
        self.known.add(&self.asked, rows)?;
        let mut stage = self
            .stage
            .take()
            .context("rows came after the change was planned")?;
        loop {
            self.asked = stage.missing(&self.known);
            if !self.asked.is_empty() {
                self.stage = Some(stage);
                return Ok(Next::Read(self.statements()));
            }
            stage = match stage {
                Stage::Look(wants, decide) => {
                    let view = view::view_of(
                        &self.known,
                        &wants,
                        &self.version,
                        ChangeNo(planted_faults::fault!(
                            "holon-file-sync-ports::sql-holds-read-before-the-piece",
                            self.db.cdc_emitted_watermark(),
                            self.before
                        )),
                    )?;
                    let Some(decide) = decide else {
                        return Ok(Next::End(End::Seen(view)));
                    };
                    let Some(change) = decide(&view) else {
                        return Ok(Next::End(End::NoChange));
                    };
                    plan::contract_of(&change)?;
                    Stage::Plan(change)
                }
                Stage::Plan(change) => {
                    let known = std::mem::take(&mut self.known);
                    let now = self.clock.now_millis();
                    return plan::plan(known, &change, &self.origin, now).map(Next::Write);
                }
            };
        }
    }
}

#[cfg(feature = "test-helpers")]
mod seams {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use super::Stmt;
    use super::StorageEntity;

    type Hook = Box<dyn FnOnce() + Send>;

    #[derive(Default)]
    pub(super) struct Seams {
        before_commit: Mutex<Option<Hook>>,
        break_at: Mutex<Option<usize>>,
        rows_read: AtomicUsize,
        statements: AtomicUsize,
    }

    /// A statement that fails when it runs: the table is not there.
    fn failing() -> Stmt {
        (
            "INSERT INTO a_table_that_is_not_there (x) VALUES (1)".to_string(),
            Vec::new(),
        )
    }

    impl Seams {
        pub(super) fn count_reads(&self, rows: &[Vec<StorageEntity>]) {
            self.statements.fetch_add(rows.len(), Ordering::Relaxed);
            self.rows_read
                .fetch_add(rows.iter().map(Vec::len).sum(), Ordering::Relaxed);
        }

        pub(super) fn before_write(&self, statements: &mut Vec<Stmt>) {
            let hook = self.before_commit.lock().expect("seam").take();
            if let Some(hook) = hook {
                hook();
            }
            self.statements
                .fetch_add(statements.len(), Ordering::Relaxed);
            let at = self.break_at.lock().expect("seam").take();
            if let Some(at) = at
                && at < statements.len()
            {
                statements.insert(at, failing());
            }
        }
    }

    impl super::SqlStore {
        /// Runs `hook` on the actor, inside the next transaction that writes,
        /// after its reads and before its first write.
        pub fn before_next_commit(&self, hook: impl FnOnce() + Send + 'static) {
            *self.seams.before_commit.lock().expect("seam") = Some(Box::new(hook));
        }

        /// The rows that the reads of the port gave since the last call.
        pub fn take_rows_read(&self) -> usize {
            self.seams.rows_read.swap(0, Ordering::Relaxed)
        }

        /// The reads and writes that the port sent to the database since the
        /// last call.
        pub fn take_statements(&self) -> usize {
            self.seams.statements.swap(0, Ordering::Relaxed)
        }

        /// The next commit with more than `at` statements fails at statement
        /// `at`, after the ones before it ran.
        pub fn break_next_write_at(&self, at: usize) {
            *self.seams.break_at.lock().expect("seam") = Some(at);
        }
    }
}
