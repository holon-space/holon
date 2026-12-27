//! No reader ever sees half a store change. The port holds a change open
//! between two of its writes, and one of the readers of the shared document
//! looks then: the save of the share, a second device that syncs over the real
//! sync adapter (it dials in, or the store dials it), or the SQL projection.
//! Each state a reader sees must be a whole state, before or after a change.
//!
//! The change opens before the look, or inside it after a drawn release of a
//! read guard of the shared document. So a reader that reads the document in
//! several steps meets the open change at each step, also after a step that
//! takes the lock.
//!
//! What no other test assures: the move test sees only states between two
//! `apply` calls. This one forces a reader into the middle of one.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use holon_api::BlockWriteField;
use holon_api::Secret;
use holon_api::Value;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::EndNotKnown;
use holon_file_sync::store_port::Expect;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StorePort;
use holon_file_sync_ports::loro_store::LoroStore;
use holon_loro::loro_share_backend::SettleScope;
use holon_loro::loro_share_backend::SubtreeShareOperations;
use holon_loro::shared_tree::SharedTreeId;
use loro::LoroDoc;
use proptest::prelude::*;
use proptest::sample::Index;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;
use tempfile::TempDir;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use super::setup::Device;
use super::setup::RecordingSql;
use super::setup::Rows;
use super::setup::Seen;
use super::setup::count;
use super::setup::counts;
use super::setup::open;
use super::setup::runtime;
use super::setup::seed;
use super::setup::uri;
use super::setup::word;

const HANG_GUARD: Duration = Duration::from_secs(60);
const HOME: &str = "home";
const PAGE: &str = "page";
const OTHER: &str = "other";
const START: &str = "start";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reader {
    Save,
    /// The second device dials in; the store answers as the acceptor.
    PeerDialsIn,
    /// The store dials the second device as the initiator.
    StoreDialsOut,
    Projection,
}

const READERS: [Reader; 4] = [
    Reader::Save,
    Reader::PeerDialsIn,
    Reader::StoreDialsOut,
    Reader::Projection,
];

#[derive(Clone, Debug)]
struct Draw {
    reader: Reader,
    lines: usize,
    /// The lines each change sets, in the order of its writes.
    changes: Vec<Vec<usize>>,
    /// The change held open, and after how many of its writes.
    held: (usize, usize),
    /// The read release of the look after which the held change opens; 0 is
    /// before the look. Wraps after the releases of a look without a writer.
    opens_at: usize,
}

/// All readers, or the one that the variable `HALF_READER` names, so that a
/// red run can be shown for each reader apart.
fn readers() -> Vec<Reader> {
    let Ok(name) = std::env::var("HALF_READER") else {
        return READERS.to_vec();
    };
    let reader = match name.as_str() {
        "save" => Reader::Save,
        "peer-dials-in" => Reader::PeerDialsIn,
        "store-dials-out" => Reader::StoreDialsOut,
        "projection" => Reader::Projection,
        other => panic!("HALF_READER names no reader: {other}"),
    };
    vec![reader]
}

/// The read releases of the look with the most of them.
const MOST_RELEASES: usize = 2;

/// One class of cases; the lines and the changes are drawn.
fn draws(reader: Reader, opens_at: usize) -> impl Strategy<Value = Draw> {
    (2usize..=5)
        .prop_flat_map(|lines| {
            let change = proptest::sample::subsequence((0..lines).collect::<Vec<_>>(), 2..=lines)
                .prop_shuffle();
            (
                Just(lines),
                proptest::collection::vec(change, 1..=3),
                any::<Index>(),
                any::<Index>(),
            )
        })
        .prop_map(move |(lines, changes, change, after)| {
            let change = change.index(changes.len());
            let after = 1 + after.index(changes[change].len() - 1);
            Draw {
                reader,
                lines,
                changes,
                held: (change, after),
                opens_at,
            }
        })
}

fn line(i: usize) -> String {
    format!("l{i}")
}

/// The text of each line of the page.
type Lines = BTreeMap<String, String>;

fn lines_of(doc: &LoroDoc, lines: usize) -> Lines {
    let blocks: BTreeMap<String, String> = holon_loro::snapshot_blocks_from_doc(doc)
        .into_values()
        .map(|s| (s.block.id.to_string(), s.block.content))
        .collect();
    (0..lines)
        .map(|i| {
            let id = uri(&line(i)).to_string();
            let text = blocks
                .get(&id)
                .unwrap_or_else(|| panic!("the document holds {id}"));
            (line(i), text.clone())
        })
        .collect()
}

async fn guard<F: std::future::Future>(what: &str, f: F) -> F::Output {
    tokio::time::timeout(HANG_GUARD, f)
        .await
        .unwrap_or_else(|_| panic!("hang guard: {what}"))
}

/// Holds the change open after the armed write until it is released: when
/// the look is done, or when a step of the look parks on the lock. A sync
/// also imports into the document, so it parks there after its export.
struct Gate {
    armed: Mutex<Option<usize>>,
    holding: Mutex<bool>,
    /// How the last hold ended.
    ended: Mutex<Option<End>>,
    /// `Err`: the change ended before its hold, with its end.
    opened: std::sync::mpsc::Sender<Result<(), String>>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
    release_tx: std::sync::mpsc::Sender<()>,
}

impl Gate {
    fn hold(&self, written: usize) {
        let mut armed = self.armed.lock().unwrap();
        if *armed != Some(written) {
            return;
        }
        *armed = None;
        drop(armed);
        *self.holding.lock().unwrap() = true;
        self.opened.send(Ok(())).unwrap();
        self.release
            .lock()
            .unwrap()
            .recv_timeout(HANG_GUARD)
            .expect("hang guard: the reader looks while the change is open");
    }

    /// Ends the hold, once; nothing when no change is held.
    fn release(&self, why: End) {
        let mut holding = self.holding.lock().unwrap();
        if *holding {
            *holding = false;
            *self.ended.lock().unwrap() = Some(why);
            self.release_tx.send(()).unwrap();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Parked,
    LookDone,
}

impl Gate {
    fn ended(&self) -> End {
        self.ended.lock().unwrap().take().expect("the hold ended")
    }
}

/// Starts the writer of a change on a thread of the blocking pool.
struct Opener {
    handle: Handle,
    store: Arc<LoroStore>,
    gate: Arc<Gate>,
    opened: Mutex<std::sync::mpsc::Receiver<Result<(), String>>>,
    /// The held change, and the write after which it holds.
    armed: Mutex<Option<(StoreChange, usize)>>,
    writer: Mutex<Option<JoinHandle<Result<Applied, EndNotKnown>>>>,
}

impl Opener {
    fn start(&self, change: StoreChange) {
        let store = self.store.clone();
        let handle = self.handle.clone();
        let gate = self.gate.clone();
        let writer = self.handle.spawn_blocking(move || {
            // ALLOW(block_on): on a thread of the blocking pool, so the hold
            // may block it.
            let end = handle.block_on(store.apply(change));
            if gate.armed.lock().unwrap().take().is_some() {
                gate.opened.send(Err(format!("{end:?}"))).unwrap();
            }
            end
        });
        *self.writer.lock().unwrap() = Some(writer);
    }

    /// Starts the armed change and returns when it is open.
    fn open(&self) {
        let (change, after) = self
            .armed
            .lock()
            .unwrap()
            .take()
            .expect("a change is armed");
        *self.gate.armed.lock().unwrap() = Some(after);
        self.start(change);
        self.opened
            .lock()
            .unwrap()
            .recv_timeout(HANG_GUARD)
            .expect("hang guard: the change opens")
            .expect("the change reaches its hold");
    }

    async fn end(&self) -> Applied {
        let writer = self.writer.lock().unwrap().take().expect("a writer runs");
        guard("the change ends", writer).await.unwrap().unwrap()
    }
}

/// The after-read hook of the shared document: counts the releases of its
/// read guards, and opens the armed change at the drawn one.
struct Releases {
    count: AtomicUsize,
    open_at: Mutex<Option<usize>>,
    opener: Arc<Opener>,
}

impl Releases {
    fn released(&self) {
        let n = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        let mut at = self.open_at.lock().unwrap();
        if *at != Some(n) {
            return;
        }
        *at = None;
        drop(at);
        self.opener.open();
    }

    /// Counts from zero; the armed change opens at release `n`.
    fn start(&self, n: Option<usize>) {
        self.count.store(0, Ordering::SeqCst);
        *self.open_at.lock().unwrap() = n;
    }

    /// The releases since `start`, and whether the drawn one came.
    fn stop(&self) -> (usize, bool) {
        let missed = self.open_at.lock().unwrap().take().is_some();
        (self.count.load(Ordering::SeqCst), !missed)
    }
}

struct Case {
    _dirs: Vec<TempDir>,
    sql: Arc<RecordingSql>,
    device: Device<Arc<LoroStore>>,
    /// The second device, for a reader that syncs.
    second: Option<Device<()>>,
    shared_tree_id: String,
    lines: usize,
    opener: Arc<Opener>,
    releases: Arc<Releases>,
    /// Whether the page stands first in `home`.
    page_first: Mutex<bool>,
}

impl Case {
    async fn set_up(draw: &Draw) -> Self {
        let dir = TempDir::new().unwrap();
        let sql = Arc::new(RecordingSql::default());
        let (opened_tx, opened) = std::sync::mpsc::channel();
        let (release_tx, release) = std::sync::mpsc::channel();
        let gate = Gate {
            armed: Mutex::new(None),
            holding: Mutex::new(false),
            ended: Mutex::new(None),
            opened: opened_tx,
            release: Mutex::new(release),
            release_tx,
        };
        let gate = Arc::new(gate);
        let held = gate.clone();
        let device = open(
            dir.path(),
            &sql,
            &mut Seen::default(),
            |documents, backend, rows| {
                Arc::new(
                    LoroStore::new(
                        documents.clone(),
                        backend.clone(),
                        rows,
                        Arc::new(holon_api::SystemClock),
                    )
                    .with_hold(Arc::new(move |n| held.hold(n))),
                )
            },
        );
        let opener = Arc::new(Opener {
            handle: Handle::current(),
            store: device.store.clone(),
            gate,
            opened: Mutex::new(opened),
            armed: Mutex::new(None),
            writer: Mutex::new(None),
        });
        let mut nodes = vec![
            (HOME.to_string(), None, word(HOME), true),
            (OTHER.to_string(), Some(HOME.to_string()), word(OTHER), true),
            (PAGE.to_string(), Some(HOME.to_string()), word(PAGE), true),
        ];
        for i in 0..draw.lines {
            nodes.push((line(i), Some(PAGE.to_string()), START.to_string(), false));
        }
        seed(&*device.global().await, &nodes);
        let (shared_tree_id, ticket) = device.share_page(PAGE).await;
        device.settle().await;

        let releases = Arc::new(Releases {
            count: AtomicUsize::new(0),
            open_at: Mutex::new(None),
            opener: opener.clone(),
        });
        let parked = opener.gate.clone();
        device
            .share(&shared_tree_id)
            .set_before_park_hook(Some(
                Arc::new(move || parked.release(End::Parked)) as Arc<dyn Fn() + Send + Sync>
            ));
        let hook = releases.clone();
        device.share(&shared_tree_id).set_after_read_hook(Some(
            Arc::new(move || hook.released()) as Arc<dyn Fn() + Send + Sync>
        ));

        let mut dirs = vec![dir];
        let second = match draw.reader {
            Reader::Save | Reader::Projection => None,
            Reader::PeerDialsIn | Reader::StoreDialsOut => {
                let dir = TempDir::new().unwrap();
                let sql = Arc::new(RecordingSql::default());
                let second = open(dir.path(), &sql, &mut Seen::default(), |_, _, _| ());
                let home = "home-b".to_string();
                seed(
                    &*second.global().await,
                    &[(home.clone(), None, word(&home), true)],
                );
                second
                    .backend
                    .accept_shared_subtree(&uri(&home).to_string(), Secret::new(ticket))
                    .await
                    .unwrap();
                // The admission remembers the second device in a task of its
                // own; the store can dial it only after that.
                guard("the store learns the second device", async {
                    while device
                        .backend
                        .known_peers_for_test(&shared_tree_id)
                        .await
                        .is_empty()
                    {
                        tokio::task::yield_now().await;
                    }
                })
                .await;
                dirs.push(dir);
                Some(second)
            }
        };
        Self {
            _dirs: dirs,
            sql,
            device,
            second,
            shared_tree_id,
            lines: draw.lines,
            opener,
            releases,
            page_first: Mutex::new(false),
        }
    }

    fn second(&self) -> &Device<()> {
        self.second
            .as_ref()
            .expect("a syncing reader has a second device")
    }

    async fn second_device_lines(&self) -> Lines {
        self.second()
            .share(&self.shared_tree_id)
            .with_read(|d| Ok(lines_of(d, self.lines)))
            .unwrap()
    }

    /// Each state that `reader` sees of the page now, the last one at the end.
    async fn look(&self, reader: Reader) -> Vec<Lines> {
        let id = SharedTreeId::try_from(self.shared_tree_id.clone()).unwrap();
        let seen = match reader {
            Reader::Save => {
                self.device.backend.flush_all().await;
                let saved = self.device.backend.snapshot_store().load(&id).unwrap();
                lines_of(&saved, self.lines)
            }
            Reader::PeerDialsIn => {
                let synced = self.second().backend.sync_with_peers(&id).await.unwrap();
                assert_eq!(synced, 1, "the second device synced with the store");
                self.second_device_lines().await
            }
            Reader::StoreDialsOut => {
                let synced = self.device.backend.sync_with_peers(&id).await.unwrap();
                assert_eq!(synced, 1, "the store synced with the second device");
                self.second_device_lines().await
            }
            Reader::Projection => {
                // A move of the page in the global document makes the
                // projection read the share again. A later pass repairs what
                // an earlier one saw in half, so the rows count after each
                // batch.
                self.sql.record_batches();
                self.move_the_page().await;
                self.device.settle().await;
                let mut states = self.sql.recorded_batches();
                states.push(self.sql.contents());
                return states.iter().map(|rows| self.lines_of_rows(rows)).collect();
            }
        };
        vec![seen]
    }

    fn lines_of_rows(&self, rows: &Rows) -> Lines {
        (0..self.lines)
            .map(|i| {
                let id = uri(&line(i)).to_string();
                let (_, text) = rows.get(&id).unwrap_or_else(|| panic!("SQL holds {id}"));
                (line(i), text.clone())
            })
            .collect()
    }

    /// Moves the page before or after `other`, through the port.
    async fn move_the_page(&self) {
        let first = *self.page_first.lock().unwrap();
        let place = |first: bool| Place {
            parent: uri(HOME),
            after: (!first).then(|| uri(OTHER)),
        };
        let applied = self
            .device
            .store
            .apply(StoreChange {
                doc: StoreDoc::Global,
                expects: vec![(
                    StoreDoc::Global,
                    Expect::Place {
                        block: uri(PAGE),
                        place: place(first),
                    },
                )],
                writes: vec![BlockWrite::Move {
                    block: uri(PAGE),
                    place: place(!first),
                }],
            })
            .await
            .unwrap();
        assert!(
            matches!(applied, Applied::Done(_)),
            "the page moves: {applied:?}"
        );
        *self.page_first.lock().unwrap() = !first;
    }

    /// No worker of either device reads the document after this until a new
    /// commit, so only the look reads it.
    async fn settle(&self) {
        for backend in
            std::iter::once(&self.device.backend).chain(self.second.as_ref().map(|s| &s.backend))
        {
            guard(
                "the workers settle",
                backend.wait_for_workers_idle(SettleScope::IncludingSync),
            )
            .await;
        }
    }

    async fn close(&self) {
        self.device
            .share(&self.shared_tree_id)
            .set_after_read_hook(None);
        self.device
            .share(&self.shared_tree_id)
            .set_before_park_hook(None);
        self.device.close_shares().await;
        if let Some(second) = &self.second {
            second.close_shares().await;
        }
    }
}

/// Sets the word of change `k` in each line of `touched`.
fn change(case: &Case, now: &Lines, k: usize, touched: &[usize]) -> StoreChange {
    let doc = StoreDoc::Share(case.shared_tree_id.clone());
    let text = |s: &str| Some(Value::String(s.to_string()));
    StoreChange {
        doc: doc.clone(),
        expects: touched
            .iter()
            .map(|&i| {
                (
                    doc.clone(),
                    Expect::Field {
                        block: uri(&line(i)),
                        field: BlockWriteField::Content,
                        value: text(&now[&line(i)]),
                    },
                )
            })
            .collect(),
        writes: touched
            .iter()
            .map(|&i| BlockWrite::SetField {
                block: uri(&line(i)),
                field: BlockWriteField::Content,
                value: text(&format!("v{k}")),
            })
            .collect(),
    }
}

fn whole(states: &[Lines], seen: &[Lines], reader: Reader, open: bool) {
    for seen in seen {
        count(format!("{reader:?}: states seen"));
        assert!(
            states.contains(seen),
            "each state a reader sees is a whole state: {reader:?} (change open: {open}) saw \
             {seen:?}; the whole states are {states:?}"
        );
    }
}

async fn one_case(draw: Draw) {
    let reader = draw.reader;
    let case = Case::set_up(&draw).await;
    let mut states: Vec<Lines> = vec![(0..draw.lines).map(|i| (line(i), START.into())).collect()];
    case.settle().await;
    case.releases.start(None);
    let seen = case.look(reader).await;
    let (releases_in_a_look, _) = case.releases.stop();
    assert!(
        releases_in_a_look <= MOST_RELEASES,
        "{reader:?} releases {releases_in_a_look} times: draw each of them"
    );
    count(format!(
        "{reader:?}: read releases in a look without a writer: {releases_in_a_look}"
    ));
    whole(&states, &seen, reader, false);

    for (k, touched) in draw.changes.iter().enumerate() {
        let now = states.last().unwrap().clone();
        let next = change(&case, &now, k + 1, touched);
        let open_seen = if draw.held.0 == k {
            let n = draw.opens_at % (releases_in_a_look + 1);
            case.settle().await;
            *case.opener.armed.lock().unwrap() = Some((next, draw.held.1));
            if n == 0 {
                let opener = case.opener.clone();
                guard(
                    "the change opens",
                    tokio::task::spawn_blocking(move || opener.open()),
                )
                .await
                .unwrap();
            }
            case.releases.start((n > 0).then_some(n));
            let seen = case.look(reader).await;
            let (_, reached) = case.releases.stop();
            if reached {
                count(format!("{reader:?}: states seen while a change was open"));
                count(format!("{reader:?}: change open from read release {n}"));
            } else {
                count(format!("{reader:?}: read release {n} not reached"));
                let opener = case.opener.clone();
                guard(
                    "the change opens",
                    tokio::task::spawn_blocking(move || opener.open()),
                )
                .await
                .unwrap();
            }
            case.opener.gate.release(End::LookDone);
            if reached {
                count(format!(
                    "{reader:?}: the hold ended: {:?}",
                    case.opener.gate.ended()
                ));
            } else {
                case.opener.gate.ended();
            }
            reached.then_some(seen)
        } else {
            case.opener.start(next);
            None
        };
        let end = case.opener.end().await;
        assert!(
            matches!(end, Applied::Done(_)),
            "nobody else writes the page: {end:?}"
        );
        let mut after = now;
        for &i in touched {
            after.insert(line(i), format!("v{}", k + 1));
        }
        states.push(after);
        if let Some(seen) = open_seen {
            whole(&states, &seen, reader, true);
        }
        case.releases.start(None);
        let seen = case.look(reader).await;
        case.releases.stop();
        whole(&states, &seen, reader, false);
    }
    case.close().await;
}

#[test]
fn a_change_is_never_seen_in_half() {
    let mut result = Ok(());
    for reader in readers() {
        for opens_at in 0..=MOST_RELEASES {
            let mut runner = TestRunner::new(Config {
                cases: 2,
                failure_persistence: None,
                ..Config::default()
            });
            result = result.and_then(|()| {
                runner.run(&draws(reader, opens_at), |draw| {
                    runtime().block_on(one_case(draw));
                    Ok(())
                })
            });
        }
    }
    let counts = counts().lock().unwrap().clone();
    for (key, n) in &counts {
        println!("COUNT {key}: {n}");
    }
    if let Err(e) = result {
        panic!("{e}");
    }
    for reader in readers() {
        for what in [
            "states seen",
            "states seen while a change was open",
            "the hold ended: Parked",
        ] {
            let key = format!("{reader:?}: {what}");
            assert!(
                counts.get(&key).copied().unwrap_or(0) > 0,
                "{key} is 0: the test shows nothing for this reader"
            );
        }
    }
}
