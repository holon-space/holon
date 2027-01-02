//! The loop of the file sync with the real ports: a folder on the disk, its
//! watcher, the SQL store and its view. What a person writes on one side comes
//! to the other one, it comes to rest, and a stop loses nothing.
//!
//! @pbt kind harness
//! @pbt covers file-sync-loop — edits of files and of blocks, also while the
//! app does not run, arrive on the other side through the shipped shell, with
//! SQL and with Loro as the store

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs::Permissions;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Barrier;
use std::sync::LazyLock;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use async_trait::async_trait;
use fluxdi::Injector;
use fluxdi::Provider;
use holon::core::SqlOperationProvider;
use holon::core::sql_write_authority::SqlWriteAuthority;
use holon::storage::BLOCK_WRITE_TABLE;
use holon::storage::TursoSinkReader;
use holon::storage::schema_module::SchemaModule;
use holon::storage::turso::DbHandle;
use holon::storage::turso::TursoBackend;
use holon::sync::MatviewManager;
use holon::sync::WatchResult;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::StorageEntity;
use holon_api::SystemClock;
use holon_api::Value;
use holon_api::block::Block;
use holon_api::block_read_model::BlockReadModel;
use holon_api::clock::Clock;
use holon_api::commit_clock::CommitClock;
use holon_api::delivery_ledger::SettleVerdict;
use holon_api::delivery_ledger::settle_verdict;
use holon_api::lifecycle::SessionShutdown;
use holon_api::live_data::DeliveryCursor;
use holon_api::repository::CoreOperations;
use holon_api::streaming::Batch;
use holon_api::streaming::BatchMetadata;
use holon_api::streaming::BatchWithMetadata;
use holon_app::file_sync::DocNumbers;
use holon_app::file_sync::FileSyncHandle;
use holon_app::file_sync::FileSyncShell;
use holon_app::file_sync::FileSyncState;
use holon_app::file_sync::LoroNumbers;
use holon_app::file_sync::NotWritten;
use holon_app::file_sync::Ports;
use holon_app::file_sync::SqlNumbers;
use holon_app::file_sync::Stage;
use holon_app::file_sync::StopError;
use holon_app::session::WRITEBACK_SETTLE_BUDGET;
use holon_app::writeback_remedy::FileSyncNotices;
use holon_app::writeback_remedy::WritebackRemedyProvider;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionKind;
use holon_conditions::FileSyncChoice;
use holon_conditions::FileSyncKind;
use holon_core::FormatRegistry;
use holon_core::OperationProvider;
use holon_core::ProjectionPass;
use holon_core::WriteAuthorityReads;
use holon_core::file_format::TypedRowSet;
use holon_core::file_format::TypedRowSink;
use holon_core::fractional_index::gen_key_between;
use holon_file_sync::file_port::DiskSeen;
use holon_file_sync::file_port::Failure;
use holon_file_sync::file_port::FileChange;
use holon_file_sync::file_port::FileEnd;
use holon_file_sync::file_port::FilePort;
use holon_file_sync::file_port::KeptCopy;
use holon_file_sync::file_port::ListError;
use holon_file_sync::file_port::Listing;
use holon_file_sync::file_port::Scope;
use holon_file_sync::file_port::SlotEnd;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::file_port::SlotSeen;
use holon_file_sync::file_port::WithoutAnswer;
use holon_file_sync::listing::Known;
use holon_file_sync::record::Loaded;
use holon_file_sync::record::RecordChange;
use holon_file_sync::record::RecordError;
use holon_file_sync::record::RecordPort;
use holon_file_sync::store_port::StorePort;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::Reason;
use holon_file_sync::types::Stamp;
use holon_file_sync::types::TextHash;
use holon_file_sync::types::WallTime;
use holon_file_sync_ports::adapters::follow::Follow;
use holon_file_sync_ports::adapters::merge::TextMerge;
use holon_file_sync_ports::adapters::org::OrgFormat;
use holon_file_sync_ports::adapters::vault_format::VaultFormat;
use holon_file_sync_ports::disk::DiskFiles;
use holon_file_sync_ports::loro_store::DocNow;
use holon_file_sync_ports::loro_store::LoroStore;
use holon_file_sync_ports::record_store::RecordStore;
use holon_file_sync_ports::sql_store::SqlStore;
use holon_filesystem::RealFileSystem;
use holon_filesystem::change_source::NotifyWatcher;
use holon_loro::DocScope;
use holon_loro::LoroBackend;
use holon_loro::LoroBlockOperations;
use holon_loro::LoroDocumentStore;
use holon_loro::LoroProjection;
use holon_loro::block_to_params;
use holon_loro::device_key_custody::testing::stable_test_key;
use holon_loro::iroh_sync_adapter::SharedTreeSyncManager;
use holon_loro::loro_share_backend::LoroShareBackend;
use holon_loro::share_credentials::ShareCredentials;
use holon_loro::share_identity::IdentitySlot;
use holon_loro::share_identity::ShareIdentity;
use holon_loro::shared_snapshot_store::SharedSnapshotStore;
use holon_orgmode::OrgFormatAdapter;
use holon_turso::schema_modules::BlockMatviewSchemaModule;
use holon_turso::schema_modules::BlockSchemaModule;
use holon_turso::schema_modules::CoreSchemaModule;
use holon_turso::schema_modules::HistorySchemaModule;
use holon_turso::schema_modules::LinkSchemaModule;
use holon_views::engine::ViewEngine;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;
use tokio::sync::RwLock;
use tokio::sync::Semaphore;
use tokio_stream::StreamExt;
use tracing_subscriber::layer::SubscriberExt;

mod a_closed_folder;
mod a_line_comes_and_goes;
mod a_pasted_section_stays_whole;
mod a_quit_leaves_its_memory;
mod a_quit_while_old_versions_are_due;
mod a_shared_page_loses_its_file;
mod page_and_file_both_go;
mod proposals;
mod the_first_take_in_ends;

use page_and_file_both_go::Gate;

static FORMATS: LazyLock<Arc<FormatRegistry>> = LazyLock::new(|| {
    let formats = FormatRegistry::new(vec![Arc::new(OrgFormatAdapter::new())]);
    Arc::new(formats.expect("one format"))
});
static FORMAT: LazyLock<VaultFormat> =
    LazyLock::new(|| VaultFormat::new(OrgFormat::default(), FORMATS.clone()));
static MERGE: LazyLock<TextMerge> = LazyLock::new(TextMerge::default);

const NO_RECORD: &str = "the test lets no record be saved";
const BUDGET: Duration = Duration::from_secs(20);
/// Of a quit whose disk refuses or does not answer.
const SHORT: Duration = Duration::from_secs(3);
const ARRIVES: Duration = Duration::from_secs(60);
/// A stop that does not wait for the router ends long before.
const HELD: Duration = Duration::from_secs(1);

/// Each edit but a move adds one new word, so a word that is lost or doubled
/// shows. The numbers choose a page or a line of those that are there.
#[derive(Debug, Clone)]
enum Edit {
    NewPage,
    NewLine(usize),
    /// A new line below this one.
    Below(usize, usize),
    Word(usize, usize),
    /// The line, with those below it, to the end of the page of the last
    /// number.
    Move(usize, usize, usize),
    /// Only in the store: an agent proposes a new text for this line. No file
    /// may show it.
    Propose(usize, usize),
    /// Only in the store: an agent takes the page mark of this page away. It
    /// writes the whole tag list (`true`) or removes the one tag. The block
    /// stands below nothing, so its file stays its own.
    Unmark(usize, bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Files,
    Store,
}

#[derive(Debug, Clone, Default)]
struct Round {
    /// Before the edits, the file of this page goes and comes back: at once,
    /// or (`true`) when its page is gone from the store. With the only file
    /// that Holon knows no page goes.
    away: Option<(usize, bool)>,
    /// Written in the files first, each at once, then in the store.
    file: Vec<Edit>,
    store: Vec<Edit>,
    /// `Some`: a stop directly after the edits, then these edits of files, then
    /// a start. `None`: the round waits for rest.
    stop: Option<Vec<Edit>>,
    /// With a stop after no edit of a file: then the file of this page goes
    /// too. The last file that Holon knew comes back after the start, because
    /// its page stays; it goes only when nothing in it waits for Holon.
    gone: Option<usize>,
    /// With a stop and no edit of a file: nobody can write into the folder from
    /// the edits of the store until the app is down.
    locked: bool,
    /// The notices of a locked folder are there before the stop.
    told: bool,
    /// The files are saved as a new file that takes the name of the old one.
    by_rename: bool,
    /// A line that moves to another file is there before it leaves the old one.
    paste_first: bool,
    /// Without a stop and with an edit that writes a word: no record can be
    /// saved until the user was told and a second try failed too.
    unsaved: bool,
    /// With a stop and nothing left to carry: the next round edits directly
    /// after the start.
    early: bool,
    /// The loop hears none of the edits: it falls so far behind that its feed
    /// is closed.
    feed_ends: bool,
    /// Without a stop, a move or `unsaved`: a program saves one file again
    /// after each look at it, until the user was told.
    busy: bool,
    /// With a stop and no lock: the edits of the store are answered, but the
    /// router passes none on until the app is down, for at most [`HELD`].
    late: bool,
}

#[derive(Debug, Clone, Copy)]
enum StoreKind {
    Sql,
    Loro,
}

const NOT_DRAWN: &str = "NOT DRAWN: a page that loses its mark, because it is an open fault: a line that then moves to or from this page can stay on the old page or in its file too";

fn edit() -> impl Strategy<Value = Edit> {
    let n = || 0..60usize;
    prop_oneof![
        1 => Just(Edit::NewPage),
        2 => n().prop_map(Edit::NewLine),
        2 => (n(), n()).prop_map(|(page, line)| Edit::Below(page, line)),
        3 => (n(), n()).prop_map(|(page, line)| Edit::Word(page, line)),
        2 => (n(), n(), n()).prop_map(|(page, line, to)| Edit::Move(page, line, to)),
    ]
}

fn store_edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        4 => edit(),
        1 => (0..60usize, 0..60usize).prop_map(|(page, line)| Edit::Propose(page, line)),
    ]
}

fn round() -> impl Strategy<Value = Round> {
    let edits = || prop::collection::vec(edit(), 0..3);
    let store = prop::collection::vec(store_edit(), 0..3);
    let away = prop::option::weighted(0.3, (0..60usize, any::<bool>()));
    let stop = prop::option::of(edits());
    let locked = prop::bool::weighted(0.3);
    let unsaved = prop::bool::weighted(0.1);
    let early = (any::<bool>(), prop::bool::weighted(0.2));
    let feed_ends = (prop::bool::weighted(0.3), prop::bool::weighted(0.2));
    let locked = (locked, any::<bool>());
    let flags = (locked, any::<bool>(), any::<bool>(), unsaved, early);
    let gone = prop::option::weighted(0.3, 0..60usize);
    (away, edits(), store, stop, gone, flags, feed_ends).prop_map(
        |(
            away,
            file,
            store,
            stop,
            gone,
            ((locked, told), by_rename, paste_first, unsaved, (early, busy)),
            (feed_ends, late),
        )| {
            Round {
                away,
                file,
                store,
                stop,
                gone,
                locked,
                told,
                by_rename,
                paste_first,
                unsaved,
                early,
                feed_ends,
                busy,
                late,
            }
        },
    )
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Line {
    words: Vec<String>,
    /// The first word of the line above it, empty at the top of the page.
    under: String,
}

/// The lines of each page, in the order of one side. The first word of a line
/// names it on both sides.
type Pages = BTreeMap<String, Vec<Line>>;

/// A second order of the same lines is no loss.
fn sorted(pages: &Pages) -> Pages {
    let mut pages = pages.clone();
    for lines in pages.values_mut() {
        for line in lines.iter_mut() {
            line.words.sort();
        }
        lines.sort();
    }
    pages
}

fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_string).collect()
}

fn has_line(pages: &Pages, line: &str) -> bool {
    pages.values().flatten().any(|l| l.words[0] == line)
}

/// Takes the line and all below it off its page.
fn take_section(pages: &mut Pages, line: &str) -> Vec<Line> {
    let has = |lines: &&mut Vec<Line>| lines.iter().any(|l| l.words[0] == line);
    let lines = pages.values_mut().find(has).expect("each line is expected");
    let mut taken = BTreeSet::from([line.to_string()]);
    loop {
        let below = lines.iter().filter(|l| taken.contains(&l.under));
        let below: Vec<String> = below.map(|l| l.words[0].clone()).collect();
        let before = taken.len();
        taken.extend(below);
        if taken.len() == before {
            break;
        }
    }
    let (section, stay) = std::mem::take(lines)
        .into_iter()
        .partition(|l| taken.contains(&l.words[0]));
    *lines = stay;
    section
}

/// `expected`, with the `unread` lines that `store` has at their old place, and
/// the names of these.
fn with_unread<'a>(
    expected: &Pages,
    unread: &'a BTreeMap<String, (String, String)>,
    store: &Pages,
) -> (Pages, Vec<&'a String>) {
    let mut expected = expected.clone();
    let mut stay = Vec::new();
    for (line, (page, above)) in unread {
        let is_it = |l: &Line| l.words[0] == *line && l.under == *above;
        if store.get(page).is_some_and(|lines| lines.iter().any(is_it)) {
            let mut lines = take_section(&mut expected, line);
            let top = lines.iter_mut().find(|l| l.words[0] == *line);
            top.expect("the line itself").under.clone_from(above);
            let old = expected.get_mut(page).expect("each page is expected");
            old.extend(lines);
            stay.push(line);
        }
    }
    (expected, stay)
}

/// Holon moved `line` away, and the file of `page` still shows it: the line
/// above it that is still at home there, or none.
fn left_behind(expected: &Pages, page: &str, file: &[Line], line: &str) -> Option<String> {
    let at_home = |line: &str| expected[page].iter().any(|l| l.words[0] == line);
    let mut above = line.to_string();
    while !above.is_empty() && !at_home(&above) {
        let shown = file.iter().find(|l| l.words[0] == above);
        above = shown.expect("the file shows it").under.clone();
    }
    (above != line).then_some(above)
}

/// How deep the headline stands, and its title.
fn headline(text: &str) -> Option<(usize, &str)> {
    let title = text.trim_start_matches('*');
    let depth = text.len() - title.len();
    title
        .strip_prefix(' ')
        .filter(|_| depth > 0)
        .map(|t| (depth, t))
}

/// The text of the line and of all below it.
fn section(text: &[String], line: &str) -> std::ops::Range<usize> {
    let named = |t: &String| headline(t).is_some_and(|(_, title)| words(title)[0] == line);
    let start = text
        .iter()
        .position(named)
        .expect("the line is in the file");
    let (depth, _) = headline(&text[start]).expect("a headline");
    let next = |t: &String| headline(t).is_some_and(|(other, _)| other <= depth);
    let end = text[start + 1..].iter().position(next);
    start..end.map_or(text.len(), |n| start + 1 + n)
}

/// An edit with the names of what it changes.
enum Plan {
    NewPage {
        page: String,
        word: String,
    },
    NewLine {
        page: String,
        word: String,
    },
    Below {
        page: String,
        line: String,
        word: String,
    },
    Word {
        page: String,
        line: String,
        word: String,
    },
    Move {
        page: String,
        line: String,
        to: String,
    },
}

struct NoRows;

#[async_trait]
impl TypedRowSink for NoRows {
    async fn replace_typed_rows(&self, sets: &[TypedRowSet]) -> anyhow::Result<()> {
        assert!(sets.is_empty(), "an org file has no typed rows");
        Ok(())
    }
}

#[derive(Default)]
struct Saves {
    refuse_loads: AtomicBool,
    loads_hang: AtomicBool,
    refuse: AtomicBool,
    refused: AtomicUsize,
    asked: AtomicUsize,
    /// Who has it holds each save, and with it the write that must wait for it.
    hold: tokio::sync::Mutex<()>,
    /// Who has it holds each look at a file or a folder.
    looks: tokio::sync::Mutex<()>,
    state: std::sync::Mutex<Option<tokio::sync::watch::Receiver<FileSyncState>>>,
    reads: Gate,
    /// This read of the file, counted down, waits at `hung`.
    reads_until_hang: std::sync::Mutex<BTreeMap<String, usize>>,
    hung: Gate,
    lists: Gate,
    changes: Gate,
    slot_looks: AtomicUsize,
    removals: Removals,
    /// Each text that a write had, also of a write that waits.
    texts: std::sync::Mutex<Vec<Arc<str>>>,
    /// The files that Holon knows: those of the last listing that still found
    /// one of them. The file of a new page is none before that.
    known: std::sync::Mutex<BTreeSet<String>>,
    /// A program saves this file again after each read of it. Who has it holds
    /// each write of Holon, so no save of the program goes over one.
    busy: tokio::sync::Mutex<Option<PathBuf>>,
    /// After each change of a file by Holon, a file of this vault shows each of
    /// these lines.
    shown: std::sync::Mutex<Option<(PathBuf, BTreeSet<String>)>>,
    /// The changes after which one of them was in no file.
    not_shown: std::sync::Mutex<Vec<String>>,
    program_failed: std::sync::Mutex<Option<String>>,
}

#[derive(Clone, Copy)]
enum Turn {
    Removal,
    Write,
}

/// Each removal of a slot takes a turn.
struct Removals {
    turns: Semaphore,
    /// The writes too: Holon does one of them after the other.
    ended: std::sync::Mutex<Vec<Turn>>,
}

impl Default for Removals {
    fn default() -> Self {
        Self {
            turns: Semaphore::new(Semaphore::MAX_PERMITS),
            ended: std::sync::Mutex::default(),
        }
    }
}

impl Saves {
    fn hangs_now(&self, file: &FileKey) -> bool {
        let mut left = self.reads_until_hang.lock().unwrap();
        left.get_mut(file.as_str()).is_some_and(|reads| {
            *reads = reads.wrapping_sub(1);
            *reads == 0
        })
    }

    /// Only the empty line at the end comes and goes.
    async fn program_saves(&self, read: &FileKey) {
        let busy = self.busy.lock().await;
        let Some(path) = busy.as_ref().filter(|path| path.ends_with(read.as_str())) else {
            return;
        };
        let save = || {
            let text = std::fs::read_to_string(path)?;
            let new = match text.strip_suffix("\n\n") {
                Some(short) => format!("{short}\n"),
                None => format!("{text}\n"),
            };
            let beside = path.with_extension("tmp");
            std::fs::write(&beside, new)?;
            std::fs::rename(&beside, path)
        };
        if let Err(error) = save() {
            let why = format!("the busy program at {}: {error}", path.display());
            *self.program_failed.lock().expect("no panic holds it") = Some(why);
        }
    }
}

struct HeldFiles {
    inner: Arc<DiskFiles>,
    saves: Arc<Saves>,
}

#[async_trait]
impl FilePort for HeldFiles {
    async fn read(&self, file: &FileKey) -> DiskSeen {
        drop(self.saves.looks.lock().await);
        self.saves.reads.pass().await;
        if self.saves.hangs_now(file) {
            self.saves.hung.pass().await;
        }
        let seen = self.inner.read(file).await;
        self.saves.program_saves(file).await;
        seen
    }

    async fn list(&self, scope: &Scope, known: Option<Known>) -> Result<Listing, ListError> {
        drop(self.saves.looks.lock().await);
        self.saves.lists.pass().await;
        let listing = self.inner.list(scope, known).await?;
        if matches!(scope, Scope::Vault) {
            let found = listing.files.iter().map(|l| l.file.as_str().to_string());
            let found = found.collect::<BTreeSet<_>>();
            let mut known = self.saves.known.lock().unwrap();
            if known.is_empty() || !known.is_disjoint(&found) {
                *known = found;
            }
        }
        Ok(listing)
    }

    async fn change(&self, change: &FileChange, slot: &SlotName) -> FileEnd {
        if let FileChange::New { text, .. } | FileChange::Exchange { text, .. } = change {
            self.saves.texts.lock().unwrap().push(text.clone());
        }
        self.saves.changes.pass().await;
        let _no_save = self.saves.busy.lock().await;
        let end = self.inner.change(change, slot).await;
        if let Some((root, lines)) = &*self.saves.shown.lock().unwrap() {
            let shows = shown_in(root);
            let gone = lines.iter().filter(|line| !shows.contains_key(*line));
            let gone: Vec<String> = gone.cloned().collect();
            if !gone.is_empty() {
                let what = format!("{gone:?} after {change:?}");
                self.saves.not_shown.lock().unwrap().push(what);
            }
        }
        let mut ended = self.saves.removals.ended.lock().unwrap();
        ended.push(Turn::Write);
        end
    }

    async fn free_slot(&self, file: &FileKey) -> Result<SlotName, Failure> {
        self.inner.free_slot(file).await
    }

    async fn look_at_slot(&self, slot: &SlotName) -> SlotSeen {
        let seen = self.inner.look_at_slot(slot).await;
        self.saves.slot_looks.fetch_add(1, Ordering::SeqCst);
        seen
    }

    async fn read_slot(&self, slot: &SlotName) -> DiskSeen {
        let seen = self.inner.read_slot(slot).await;
        self.saves.slot_looks.fetch_add(1, Ordering::SeqCst);
        seen
    }

    async fn remove_slot(
        &self,
        slot: &SlotName,
        decided: &(Stamp, TextHash),
        without_answer: WithoutAnswer,
    ) -> SlotEnd {
        let turn = self.saves.removals.turns.acquire().await;
        turn.expect("nobody closes it").forget();
        let end = self.inner.remove_slot(slot, decided, without_answer).await;
        let mut ended = self.saves.removals.ended.lock().unwrap();
        ended.push(Turn::Removal);
        end
    }

    async fn keep(&self, copy: &KeptCopy, at: WallTime) -> Result<FileKey, Reason> {
        self.inner.keep(copy, at).await
    }
}

struct Records {
    inner: RecordStore,
    saves: Arc<Saves>,
}

#[async_trait]
impl RecordPort for Records {
    async fn load(&self) -> Result<Loaded, RecordError> {
        if self.saves.loads_hang.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if self.saves.refuse_loads.load(Ordering::SeqCst) {
            return Err(RecordError(Reason("the test refuses it".into())));
        }
        self.inner.load().await
    }

    async fn save(&self, changes: &[RecordChange]) -> Result<(), RecordError> {
        if self.saves.refuse.load(Ordering::SeqCst) {
            self.saves.refused.fetch_add(1, Ordering::SeqCst);
            return Err(RecordError(Reason(NO_RECORD.into())));
        }
        self.saves.asked.fetch_add(1, Ordering::SeqCst);
        let _may_save = self.saves.hold.lock().await;
        self.inner.save(changes).await
    }
}

struct App {
    handle: FileSyncHandle,
    shutdown: SessionShutdown,
    heard: Arc<DeliveryCursor>,
    told: Arc<ConditionBus>,
    views: Arc<MatviewManager>,
    /// Takes the answers of the user.
    answers: WritebackRemedyProvider,
}

/// The store of the session. It lives on over the stops, as the database does.
struct Stored {
    port: Arc<dyn StorePort>,
    numbers: Arc<dyn DocNumbers>,
    /// What the user edits with.
    edits: Arc<dyn OperationProvider>,
    /// The state that such an edit starts from.
    authority: Arc<dyn WriteAuthorityReads>,
    /// Moves a line, when the documents keep the order.
    tree: Option<LoroBackend>,
    /// Carries the Loro documents into the database.
    projection: Option<Arc<LoroProjection>>,
    shares: Option<Arc<LoroShareBackend>>,
    _folder: Option<tempfile::TempDir>,
    saves: Arc<Saves>,
    /// Of the file sync.
    clock: Arc<dyn Clock>,
    /// Who writes it holds the loop at its next batch.
    gate: Arc<RwLock<()>>,
    /// Who has it holds each pass of the projection.
    passes: Arc<tokio::sync::Mutex<()>>,
}

/// `MatviewManager` closes a listener that is 1024 batches behind.
const TOO_MANY: usize = 1100;

/// `watch` came after the loop and read nothing, so the loop is closed too.
async fn is_closed(mut watch: WatchResult) {
    let ends = async { while watch.stream.next().await.is_some() {} };
    let ended = tokio::time::timeout(ARRIVES, ends).await;
    ended.expect("the feed is closed");
}

struct GatedNumbers {
    inner: Arc<dyn DocNumbers>,
    gate: Arc<RwLock<()>>,
}

#[async_trait]
impl DocNumbers for GatedNumbers {
    async fn now(&self, batch: u64) -> anyhow::Result<Vec<DocNow>> {
        let _open = self.gate.read().await;
        self.inner.now(batch).await
    }

    async fn settled(&self) -> anyhow::Result<Vec<DocNow>> {
        self.inner.settled().await
    }
}

impl Stored {
    async fn sql(db: &DbHandle, blocks: Arc<SqlOperationProvider>) -> Self {
        Self {
            port: Arc::new(
                SqlStore::open(db.clone(), Arc::new(SystemClock))
                    .await
                    .expect("the store"),
            ),
            numbers: Arc::new(SqlNumbers),
            edits: blocks,
            authority: Arc::new(SqlWriteAuthority::new(db.clone())),
            tree: None,
            projection: None,
            shares: None,
            _folder: None,
            saves: Arc::default(),
            clock: Arc::new(SystemClock),
            gate: Arc::default(),
            passes: Arc::default(),
        }
    }

    async fn loro(db: &DbHandle, blocks: Arc<SqlOperationProvider>) -> Self {
        let folder = tempfile::tempdir().expect("a folder");
        let dir = folder.path();
        let documents = Arc::new(RwLock::new(LoroDocumentStore::new(dir.to_path_buf())));
        let bus = Arc::new(ConditionBus::new());
        let commits = Arc::new(CommitClock::new());
        let views = ViewEngine::start(commits.clone(), |e| panic!("the view engine: {e}"));
        let projection = LoroProjection::from_storage(
            documents.clone(),
            blocks.clone(),
            Arc::new(TursoSinkReader::new(db.clone())),
            dir,
            BlockReadModel::new(),
            bus.clone(),
            commits,
            Arc::new(views),
        );
        let projection = Arc::new(projection.expect("the projection"));
        let subscribed = projection.install_doc_subscriptions().await;
        subscribed.expect("listen to the documents");
        projection.arm();
        let shares = LoroShareBackend::new_with_sql(
            documents.clone(),
            Arc::new(SharedSnapshotStore::new(dir.to_path_buf(), bus.clone())),
            Arc::new(SharedTreeSyncManager::new()),
            IdentitySlot::with_identity(ShareIdentity::new(stable_test_key(dir), bus.clone())),
            bus,
            Arc::new(ShareCredentials::in_memory(&dir.display().to_string())),
            Some(blocks),
            Some(projection.clone()),
            None,
            None,
        );
        let doc = documents.read().await.get_doc(DocScope::Global).await;
        let tree = LoroBackend::from_document(doc.expect("the document"), Arc::new(SystemClock));
        let rows = Arc::new(db.clone());
        let store = Arc::new(LoroStore::new(
            documents.clone(),
            shares.clone(),
            rows,
            Arc::new(SystemClock),
        ));
        let passes: Arc<tokio::sync::Mutex<()>> = Arc::default();
        let (hold, projects) = (passes.clone(), projection.clone());
        tokio::spawn(async move {
            let wake = projects.wake_handle();
            loop {
                let turn = hold.lock().await;
                let pass = projects.project().await;
                drop(turn);
                let pass = pass.expect("project the documents");
                if pass == ProjectionPass::Converged {
                    wake.notified().await;
                } else {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        });
        let edits = Arc::new(LoroBlockOperations::new(documents, Arc::new(SystemClock)));
        Self {
            port: store.clone(),
            numbers: Arc::new(LoroNumbers(store, projection.clone())),
            edits: edits.clone(),
            authority: edits,
            tree: Some(tree),
            projection: Some(projection),
            shares: Some(shares),
            _folder: Some(folder),
            saves: Arc::default(),
            clock: Arc::new(SystemClock),
            gate: Arc::default(),
            passes,
        }
    }

    /// Each edit of the store is in the database.
    async fn settled(&self) -> anyhow::Result<()> {
        match &self.projection {
            Some(projection) => tokio::time::timeout(ARRIVES, projection.wait_settled()).await?,
            None => Ok(()),
        }
    }
}

struct World {
    folder: tempfile::TempDir,
    /// Where the file of a page is while it is away.
    aside: tempfile::TempDir,
    db: DbHandle,
    _backend: TursoBackend,
    stored: Stored,
    app: App,
    expected: Pages,
    next: usize,
    /// The side that moves lines in this round: two moves of one line have no
    /// result that a test can name.
    mover: Option<Side>,
    /// New lines of a file that the store did not have when the line above them
    /// was moved in Holon, or that came later into the old file, which still
    /// showed the moved line. Each may stay on the page of that file, below the
    /// line that the moved one stood under.
    unread: BTreeMap<String, (String, String)>,
    /// How many of them stayed there.
    stayed: usize,
    /// Those of them that came after the move.
    came_later: BTreeSet<String>,
    /// How many of these stayed on the old page.
    stayed_later: usize,
    /// The pages that the store had at the last start: a file of them counts as
    /// known before a listing found it.
    stood: BTreeSet<String>,
    /// The feed opened again since: each page of that moment counts too.
    feed_ended: bool,
    /// The pages at the top that lost their mark: each still has its file.
    unmarked: BTreeSet<EntityUri>,
}

async fn start_app(root: &Path, db: &DbHandle, stored: &Stored) -> App {
    let clock = stored.clock.clone();
    let fs = Arc::new(RealFileSystem);
    let store = stored.port.clone();
    let formats = FORMATS.clone();
    let files = Arc::new(DiskFiles::open(root, formats.extensions()));
    let records = RecordStore::open(db.clone(), root, fs.clone(), files.clone(), clock.clone());
    let heard = Arc::new(DeliveryCursor::default());
    let shutdown = SessionShutdown::new();
    let (events, answers) = tokio::sync::mpsc::unbounded_channel();
    let told = Arc::new(ConditionBus::new());
    let records = Records {
        inner: records.await.expect("the records"),
        saves: stored.saves.clone(),
    };
    let shell = FileSyncShell {
        root: root.to_path_buf(),
        ports: Ports {
            files: Arc::new(HeldFiles {
                inner: files,
                saves: stored.saves.clone(),
            }),
            store: store.clone(),
            records: Arc::new(records),
            follow: Arc::new(Follow {
                root: root.to_path_buf(),
                fs,
                store,
                format: &*FORMAT,
                formats: formats.clone(),
                rows: Arc::new(NoRows),
                images: None,
            }),
            format: &*FORMAT,
            merge: &*MERGE,
        },
        formats,
        watcher: Arc::new(NotifyWatcher::new_unarmed()),
        views: Arc::new(MatviewManager::new(
            db.clone(),
            Arc::new(tokio::sync::Mutex::new(())),
        )),
        heard: heard.clone(),
        numbers: Arc::new(GatedNumbers {
            inner: stored.numbers.clone(),
            gate: stored.gate.clone(),
        }),
        notices: Arc::new(FileSyncNotices::new(told.clone(), events)),
        answers,
        clock,
    };
    let injector = Injector::root();
    let views = shell.views.clone();
    let notices = shell.notices.clone();
    injector.provide::<FileSyncNotices>(Provider::root(move |_| notices.clone()));
    let answers = WritebackRemedyProvider::new(&injector);
    let handle = holon_app::file_sync::start(shell, &shutdown);
    *stored.saves.state.lock().unwrap() = Some(handle.state());
    App {
        handle,
        shutdown,
        heard,
        told,
        views,
        answers,
    }
}

impl World {
    async fn new(kind: StoreKind) -> Self {
        let folder = tempfile::tempdir().expect("a folder");
        let (backend, db) = TursoBackend::new_in_memory().await.expect("a database");
        let modules: [&dyn SchemaModule; 5] = [
            &CoreSchemaModule,
            &BlockSchemaModule,
            &LinkSchemaModule,
            &BlockMatviewSchemaModule,
            &HistorySchemaModule,
        ];
        for module in modules {
            let name = module.name();
            let made = module.ensure_schema(&db).await;
            made.unwrap_or_else(|e| panic!("the schema {name}: {e}"));
        }
        let blocks = Arc::new(SqlOperationProvider::with_edge_fields(
            db.clone(),
            BLOCK_WRITE_TABLE.to_string(),
            "block".to_string(),
            "block".to_string(),
            BlockSchemaModule.edge_fields(),
            Arc::new(SystemClock),
        ));
        let stored = match kind {
            StoreKind::Sql => Stored::sql(&db, blocks).await,
            StoreKind::Loro => Stored::loro(&db, blocks).await,
        };
        let root = folder.path().canonicalize().expect("a real path");
        let app = start_app(&root, &db, &stored).await;
        Self {
            folder,
            aside: tempfile::tempdir().expect("a folder"),
            db,
            _backend: backend,
            stored,
            app,
            expected: Pages::new(),
            next: 0,
            mover: None,
            unread: BTreeMap::new(),
            stayed: 0,
            came_later: BTreeSet::new(),
            stayed_later: 0,
            stood: BTreeSet::new(),
            feed_ended: false,
            unmarked: BTreeSet::new(),
        }
    }

    fn has_a_file(&self, row: &Row) -> bool {
        row.is_page || self.unmarked.contains(&row.id)
    }

    fn root(&self) -> PathBuf {
        self.folder.path().canonicalize().expect("a real path")
    }

    fn name(&mut self, kind: char) -> String {
        self.next += 1;
        format!("{kind}{}", self.next)
    }

    fn page_of(&self, line: &str) -> String {
        let has = |lines: &Vec<Line>| lines.iter().any(|l| l.words[0] == line);
        let page = self.expected.iter().find(|(_, lines)| has(lines));
        page.expect("each line is expected").0.clone()
    }

    /// `expected`, with the unread lines where Holon put them, and their names.
    fn expected_with(&self, store: &Pages) -> (Pages, Vec<&String>) {
        with_unread(&self.expected, &self.unread, store)
    }

    /// From now on the lines that Holon has read must be where they are.
    fn settle_unread(&mut self, store: &Pages) {
        let (expected, stay) = self.expected_with(store);
        if !stay.is_empty() {
            eprintln!("NEW LINES STAY ON THE OLD PAGE: {stay:?}");
        }
        let later = stay.iter().filter(|line| self.came_later.contains(**line));
        let (all, later) = (stay.len(), later.count());
        self.stayed += all;
        self.stayed_later += later;
        assert!(
            self.stayed_later <= 1,
            "more than one new line below a line that was gone"
        );
        self.expected = expected;
        self.unread.retain(|line, _| !has_line(store, line));
    }

    /// The edit with names, on what this side shows. An edit that has no page
    /// or line to change makes a new one.
    fn plan(&mut self, side: Side, edit: &Edit, there: &Pages) -> Plan {
        let page = |n: usize| there.keys().nth(n % there.len().max(1)).cloned();
        let line = |n: usize, line: usize| {
            let page = page(n)?;
            let lines = &there[&page];
            let line = lines.get(line % lines.len().max(1))?.words[0].clone();
            Some((page, line))
        };
        let moving = match edit {
            Edit::Move(from, at, to) => line(*from, *at).zip(page(*to)),
            _ => None,
        };
        let moving = moving.filter(|_| *self.mover.get_or_insert(side) == side);
        if let Some(((page, line), to)) = moving {
            let from = self.page_of(&line);
            let mut moved = take_section(&mut self.expected, &line);
            let top = moved.iter_mut().find(|l| l.words[0] == line);
            let above = std::mem::take(&mut top.expect("the line itself").under);
            if side == Side::Store && from != to {
                let first_unread =
                    |l: &&Line| has_line(there, &l.under) && !has_line(there, &l.words[0]);
                for new in moved.iter().filter(first_unread) {
                    let place = (from.clone(), above.clone());
                    self.unread.entry(new.words[0].clone()).or_insert(place);
                }
            }
            let target = self.expected.get_mut(&to).expect("each page is expected");
            target.extend(moved);
            return Plan::Move { page, line, to };
        }
        let word = self.name('w');
        let new = |under: &str| Line {
            words: vec![word.clone()],
            under: under.to_string(),
        };
        let (n, at) = match edit {
            Edit::NewPage => {
                let page = self.name('P');
                self.expected.insert(page.clone(), vec![new("")]);
                return Plan::NewPage { page, word };
            }
            Edit::NewLine(n) => (*n, None),
            Edit::Propose(..) => unreachable!("a proposal is no edit of a page"),
            Edit::Unmark(..) => unreachable!("the page mark is in no file"),
            Edit::Below(n, at) | Edit::Word(n, at) | Edit::Move(n, at, _) => (*n, line(*n, *at)),
        };
        match (edit, at, page(n)) {
            (Edit::Below(..), Some((page, line)), _) => {
                if side == Side::Files {
                    let above = left_behind(&self.expected, &page, &there[&page], &line);
                    if let Some(above) = above {
                        self.unread.insert(word.clone(), (page.clone(), above));
                        self.came_later.insert(word.clone());
                    }
                }
                let lines = self.expected.get_mut(&self.page_of(&line)).expect("a page");
                lines.push(new(&line));
                Plan::Below { page, line, word }
            }
            (Edit::Word(..), Some((page, line)), _) => {
                let lines = self.expected.get_mut(&self.page_of(&line)).expect("a page");
                let expected = lines.iter_mut().find(|l| l.words[0] == line);
                expected.expect("the line").words.push(word.clone());
                Plan::Word { page, line, word }
            }
            (_, _, Some(page)) => {
                let lines = self.expected.get_mut(&page).expect("each page is expected");
                lines.push(new(""));
                Plan::NewLine { page, word }
            }
            (_, _, None) => self.plan(side, &Edit::NewPage, there),
        }
    }

    fn file(&self, page: &str) -> PathBuf {
        self.root().join(format!("{page}.org"))
    }

    fn save(&self, page: &str, text: &[String], by_rename: bool) {
        let text: String = text.iter().map(|line| format!("{line}\n")).collect();
        let path = self.file(page);
        if by_rename {
            let aside = self.root().join(format!("{page}.org.new"));
            std::fs::write(&aside, text).expect("write aside");
            std::fs::rename(&aside, &path).expect("save by rename");
        } else {
            std::fs::write(&path, text).expect("save");
        }
    }

    fn edit_files(&mut self, edits: &[Edit], round: &Round) {
        let by_rename = round.by_rename;
        for edit in edits {
            let there = self.on_disk();
            let plan = self.plan(Side::Files, edit, &there);
            let read = |page: &str| -> Vec<String> {
                let path = self.file(page);
                let text = std::fs::read_to_string(&path);
                let text = text.unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
                text.lines().map(str::to_string).collect()
            };
            match plan {
                Plan::NewPage { page, word } => {
                    self.save(&page, &[format!("* {word}")], by_rename);
                }
                Plan::NewLine { page, word } => {
                    let mut text = read(&page);
                    text.push(format!("* {word}"));
                    self.save(&page, &text, by_rename);
                }
                Plan::Below { page, line, word } => {
                    let mut text = read(&page);
                    let at = section(&text, &line);
                    let (depth, _) = headline(&text[at.start]).expect("a headline");
                    text.insert(at.end, format!("{} {word}", "*".repeat(depth + 1)));
                    self.save(&page, &text, by_rename);
                }
                Plan::Word { page, line, word } => {
                    let mut text = read(&page);
                    let at = section(&text, &line).start;
                    text[at] = format!("{} {word}", text[at]);
                    self.save(&page, &text, by_rename);
                }
                Plan::Move { page, line, to } => {
                    let mut text = read(&page);
                    let cut: Vec<String> = text.drain(section(&text, &line)).collect();
                    let (depth, _) = headline(&cut[0]).expect("a headline");
                    let moved = cut.iter().map(|text| match headline(text) {
                        Some(_) => text[depth - 1..].to_string(),
                        None => text.clone(),
                    });
                    if page == to {
                        text.extend(moved);
                        self.save(&page, &text, by_rename);
                        continue;
                    }
                    let mut target = read(&to);
                    target.extend(moved);
                    let saves = [(&to, &target), (&page, &text)];
                    let order = if round.paste_first { [0, 1] } else { [1, 0] };
                    for n in order {
                        self.save(saves[n].0, saves[n].1, by_rename);
                    }
                }
            }
        }
    }

    async fn edit_store(&mut self, edits: &[Edit]) {
        for edit in edits {
            if let Edit::Propose(page, line) = edit {
                self.propose(*page, *line).await;
                continue;
            }
            self.stored
                .settled()
                .await
                .expect("the edit before is in the database");
            let there = self.in_store().await;
            self.settle_unread(&there);
            let rows = self.rows().await;
            if let Edit::Unmark(n, list) = edit {
                let page = there.keys().nth(n % there.len().max(1));
                if let Some(page) = page {
                    let row = (rows.iter())
                        .find(|row| self.has_a_file(row) && row.text == *page)
                        .expect("the page is in the store");
                    self.unmark(row, *list).await;
                    self.unmarked.insert(row.id.clone());
                }
                continue;
            }
            let plan = self.plan(Side::Store, edit, &there);
            let page_row = |page: &str| {
                let row = (rows.iter()).find(|row| self.has_a_file(row) && row.text == page);
                row.expect("the page is in the store").id.clone()
            };
            let line_row = |line: &str| {
                let row = rows
                    .iter()
                    .find(|row| !row.is_page && words(&row.text)[0] == line);
                row.expect("the line is in the store")
            };
            let last = |parent: &EntityUri| {
                let below = rows.iter().filter(|row| row.parent == *parent);
                below.max_by(|a, b| a.sort_key.cmp(&b.sort_key))
            };
            let new = |word: &str, parent: EntityUri| {
                Block::new_text(EntityUri::block(&format!("id-{word}")), parent, word)
            };
            match plan {
                Plan::NewPage { page, word } => {
                    let mut block = new(&page, EntityUri::no_parent());
                    block.set_page(true);
                    let id = block.id.clone();
                    self.create(block, None).await;
                    self.create(new(&word, id), None).await;
                }
                Plan::NewLine { page, word } => {
                    let parent = page_row(&page);
                    let after = last(&parent);
                    self.create(new(&word, parent), after).await;
                }
                Plan::Below { line, word, .. } => {
                    let parent = line_row(&line).id.clone();
                    let after = last(&parent);
                    self.create(new(&word, parent), after).await;
                }
                Plan::Word { line, word, .. } => {
                    let row = line_row(&line);
                    self.type_word(row, &word).await;
                }
                Plan::Move { line, to, .. } => {
                    let row = line_row(&line);
                    let parent = page_row(&to);
                    if let Some(after) = last(&parent).filter(|after| after.id != row.id) {
                        self.place(row, &parent, Some(after)).await;
                    } else if row.parent != parent {
                        self.place(row, &parent, None).await;
                    }
                }
            }
        }
    }

    async fn unmark(&self, page: &Row, list: bool) {
        eprintln!("UNMARK {}, it had the mark: {}", page.text, page.is_page);
        let id = ("id".into(), page.id.to_string().into());
        if list {
            let tags = [("field".into(), "tags".to_string().into())];
            let none = ("value".into(), Value::Array(vec![]));
            let params = tags.into_iter().chain([id, none]).collect();
            self.write("set_field", params).await;
        } else {
            let tag = ("tag".into(), "Page".to_string().into());
            self.write("remove_tag", StorageEntity::from([id, tag]))
                .await;
        }
    }

    async fn type_word(&self, row: &Row, word: &str) {
        if self.stored.projection.is_none() {
            self.add_word(&row.id, word).await;
            return;
        }
        let end = i64::try_from(row.text.chars().count()).expect("a short line");
        let at_end = StorageEntity::from([
            ("id".into(), row.id.to_string().into()),
            ("pos".into(), end.into()),
            ("text".into(), format!(" {word}").into()),
        ]);
        self.write("insert_text", at_end).await;
    }

    /// The line goes behind `after`, the last line of `parent`.
    /// `set_field` writes a whole line, so a word that a take-in brings after
    /// the read would go. No person makes this edit.
    async fn add_word(&self, id: &EntityUri, word: &str) {
        let sql =
            format!("UPDATE {BLOCK_WRITE_TABLE} SET content = ? WHERE id = ? AND content = ?");
        loop {
            let rows = self.rows().await;
            let row = rows.into_iter().find(|row| row.id == *id);
            let text = row.expect("the line is in the store").text;
            let values = [format!("{text} {word}"), id.to_string(), text];
            let written = self.db.execute_values(&sql, values.map(Value::from).into());
            if written.await.expect("write the line") == 1 {
                return;
            }
        }
    }

    async fn place(&self, row: &Row, parent: &EntityUri, after: Option<&Row>) {
        if let Some(tree) = &self.stored.tree {
            let after = after.map(|row| row.id.id());
            let placed = tree.update_block_position(row.id.id(), parent.as_str(), after);
            return placed
                .await
                .unwrap_or_else(|e| panic!("move {}: {e}", row.id));
        }
        let to = StorageEntity::from([
            ("id".into(), row.id.to_string().into()),
            ("parent_id".into(), parent.to_string().into()),
            ("sort_key".into(), key_after(after).into()),
        ]);
        self.write("place", to).await;
    }

    async fn create(&self, block: Block, after: Option<&Row>) {
        let sort_key = key_after(after);
        let mut new = block_to_params(&holon::api::SnapshotBlock { block, sort_key });
        if self.stored.projection.is_some() {
            // Loro mints the key of a place itself, and a new line goes last.
            new.remove("sort_key");
        }
        self.write("create", new).await;
    }

    async fn write(&self, op: &str, params: StorageEntity) {
        let entity: EntityName = "block".to_string().into();
        let done = self
            .stored
            .edits
            .execute_operation(&entity, op, params)
            .await;
        done.unwrap_or_else(|e| panic!("{op}: {e}"));
    }

    fn on_disk(&self) -> Pages {
        self.in_folder(&self.root())
    }

    fn in_folder(&self, folder: &Path) -> Pages {
        let mut pages = Pages::new();
        for entry in std::fs::read_dir(folder).expect("read the folder") {
            let path = entry.expect("an entry").path();
            if path.extension().is_none_or(|ext| ext != "org") {
                continue;
            }
            // An exchange can take the name away for a moment.
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let name = path.file_stem().expect("a name").to_str().expect("a text");
            let mut above: Vec<(usize, String)> = Vec::new();
            let mut lines = Vec::new();
            for (depth, title) in text.lines().filter_map(headline) {
                above.retain(|(other, _)| *other < depth);
                let under = above.last().map_or(String::new(), |(_, line)| line.clone());
                let words = words(title);
                above.push((depth, words[0].clone()));
                lines.push(Line { words, under });
            }
            pages.insert(name.to_string(), lines);
        }
        pages
    }

    async fn rows(&self) -> Vec<Row> {
        let sql = "SELECT id, parent_id, content, tags, sort_key FROM block";
        let rows = self.db.query_positional(sql, Vec::new()).await;
        let rows = rows.expect("read the store").into_iter();
        let text = |row: &StorageEntity, name: &str| match row.get(name) {
            Some(Value::String(text) | Value::Json(text)) => text.clone(),
            Some(Value::Null) | None => String::new(),
            other => panic!("{name} is {other:?}"),
        };
        rows.filter(|row| text(row, "id").starts_with("block:"))
            .map(|row| Row {
                id: EntityUri::parse(&text(&row, "id")).expect("an id"),
                parent: EntityUri::parse(&text(&row, "parent_id")).expect("a parent"),
                text: text(&row, "content"),
                is_page: match row.get("tags") {
                    Some(Value::Array(tags)) => !tags.is_empty(),
                    _ => text(&row, "tags").contains("\"Page\""),
                },
                sort_key: text(&row, "sort_key"),
            })
            .collect()
    }

    async fn in_store(&self) -> Pages {
        let mut rows = self.rows().await;
        rows.sort_by(|a, b| a.sort_key.cmp(&b.sort_key));
        let pages = rows.iter().filter(|row| self.has_a_file(row));
        pages
            .map(|page| {
                let mut lines = Vec::new();
                lines_below(&rows, &page.id, "", &mut lines);
                (page.text.clone(), lines)
            })
            .collect()
    }

    fn tells(&self, kind: FileSyncKind) -> bool {
        let told = self.app.told.current();
        told.iter()
            .any(|c| matches!(&c.reason, ConditionKind::FileSync(notice) if notice.kind == kind))
    }

    /// The kept copies that not exactly one notice names.
    fn copies_not_told(&self) -> Vec<String> {
        let told = self.app.told.current();
        let names = |name: &str| {
            let of = told.iter().filter(|c| match &c.reason {
                ConditionKind::FileSync(notice) => {
                    let text = std::iter::once(&notice.detail.headline).chain(&notice.detail.body);
                    matches!(
                        notice.kind,
                        FileSyncKind::KeptCopy | FileSyncKind::GoneAtStart
                    ) && { text }.any(|line| line.contains(name))
                }
                _ => false,
            });
            of.count()
        };
        let root = self.root();
        let mut folders = vec![root.join(".holon/kept")];
        let mut not_told = Vec::new();
        while let Some(folder) = folders.pop().filter(|folder| folder.exists()) {
            for entry in std::fs::read_dir(&folder).expect("list the kept copies") {
                let path = entry.expect("an entry").path();
                if path.is_dir() {
                    folders.push(path);
                    continue;
                }
                let name = path.strip_prefix(&root).expect("in the vault");
                let name = name.to_str().expect("a text");
                if names(name) != 1 {
                    not_told.push(format!("{name}: {} notices", names(name)));
                }
            }
        }
        not_told
    }

    async fn arrives(&mut self) -> Result<(), TestCaseError> {
        self.comes_to(None).await
    }

    /// `went`: the page whose file was the last one that Holon knew. The page
    /// stays, and the user is told.
    async fn comes_to(&mut self, went: Option<&str>) -> Result<(), TestCaseError> {
        let end = Instant::now() + ARRIVES;
        loop {
            let state = self.app.handle.state().borrow().clone();
            let (disk, store) = (self.on_disk(), self.in_store().await);
            let mut with_a_file = store.clone();
            if let Some(page) = went {
                with_a_file.remove(page);
            }
            let equal = disk == with_a_file
                && sorted(&store) == sorted(&self.expected_with(&store).0)
                && self.tells(FileSyncKind::GoneTogether) == went.is_some()
                && !self.tells(FileSyncKind::RecordNotSaved)
                && self.copies_not_told().is_empty();
            if equal && self.app.handle.wait_at_rest().now_or_never_ok() {
                self.settle_unread(&store);
                return Ok(());
            }
            if Instant::now() > end {
                return Err(TestCaseError::fail(format!(
                    "it does not arrive, the last known file went: {went:?}.\nexpected {:?}\nunread at a move {:?}\ndisk     {disk:?}\nstore    {store:?}\n\
                     {state:?}\ncopies without one notice {:?}\ntold {:?}",
                    self.expected,
                    self.unread,
                    self.copies_not_told(),
                    self.app.told.current()
                )));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn listener(&self) -> WatchResult {
        let watch = self.app.views.watch("SELECT * FROM block").await;
        watch.expect("listen as the loop does")
    }

    /// While the loop is held: more batches than a listener can be behind.
    async fn feed_overflows(&self) {
        self.loaded().await;
        let watch = self.listener().await;
        // Registered last, so what it reads has reached the others.
        let mut last = self.listener().await;
        let batch = BatchWithMetadata {
            inner: Batch { items: Vec::new() },
            metadata: BatchMetadata {
                relation_name: watch.view_name.clone(),
                seq: self.db.cdc_emitted_watermark(),
                ..BatchMetadata::default()
            },
        };
        for _ in 0..TOO_MANY {
            let sent = self.db.cdc_broadcast().send(batch.clone());
            sent.expect("someone listens");
            while !last
                .stream
                .next()
                .await
                .expect("it keeps up")
                .inner
                .items
                .is_empty()
            {}
        }
        is_closed(watch).await;
    }

    /// As the session stops: no file is taken in any more, and the changes of
    /// the store are heard.
    async fn stop(&mut self) -> Result<(), TestCaseError> {
        match self.try_stop(BUDGET).await? {
            Ok(()) => Ok(()),
            Err(e) => Err(TestCaseError::fail(format!("{e:#}"))),
        }
    }

    /// The loop heard each change that the store holds now, as the quit of the
    /// app waits for it.
    async fn hear(&self) -> Result<(), TestCaseError> {
        let emitted = Some(self.db.cdc_emitted_watermark());
        let routed = || self.app.views.delivery_ledger().routed_through();
        let end = Instant::now() + ARRIVES;
        while settle_verdict(&self.app.heard, emitted, routed, || true) != SettleVerdict::Settled {
            prop_assert!(Instant::now() < end, "the feed is not heard");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok(())
    }

    /// The router passes nothing on until the result is dropped, or for
    /// [`HELD`]: it waits for a lock after its next batch, which is for nobody.
    async fn hold_router(&self) -> Result<std::sync::mpsc::Sender<()>, TestCaseError> {
        self.hear().await?;
        let delivered = self.app.views.delivery_changed();
        let (release, released) = std::sync::mpsc::channel();
        let (locks, locked) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _lock = delivered.borrow();
            locks.send(()).expect("the test waits");
            let _ended = released.recv_timeout(HELD);
        });
        locked.recv().expect("the lock");
        let batch = BatchWithMetadata {
            inner: Batch { items: Vec::new() },
            metadata: BatchMetadata {
                relation_name: "nobody".to_string(),
                seq: self.db.cdc_emitted_watermark(),
                ..BatchMetadata::default()
            },
        };
        let sent = self.db.cdc_broadcast().send(batch);
        sent.expect("the router listens");
        Ok(release)
    }

    async fn try_stop(&mut self, budget: Duration) -> Result<Result<(), StopError>, TestCaseError> {
        self.app.handle.seal();
        let settled = self.stored.settled().await;
        settled.map_err(|e| TestCaseError::fail(format!("{e:#}")))?;
        self.hear().await?;
        let begin = Instant::now();
        let stopped = self.app.handle.stop(budget).await;
        let took = begin.elapsed();
        prop_assert!(took < budget + SHORT, "a quit of {budget:?} took {took:?}");
        let joined = self.app.shutdown.shutdown(BUDGET).await;
        joined.map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        Ok(stopped)
    }

    async fn loaded(&self) {
        let mut state = self.app.handle.state();
        let loaded = state.wait_for(|s| !matches!(s.stage, Stage::Loading));
        loaded.await.expect("the loop runs");
    }

    fn set_locked(&self, locked: bool) {
        let mode = if locked { 0o555 } else { 0o755 };
        std::fs::set_permissions(self.root(), Permissions::from_mode(mode)).expect("set the mode");
        let probe = self.root().join("probe");
        let refused = std::fs::write(&probe, "").is_err();
        assert_eq!(
            refused, locked,
            "the lock does nothing, for example for root"
        );
        if !refused {
            std::fs::remove_file(probe).expect("remove the probe");
        }
    }

    /// The pages whose text in Holon is not on the disk.
    fn lacking(&self) -> BTreeSet<String> {
        let (disk, expected) = (sorted(&self.on_disk()), sorted(&self.expected));
        let lacks = |page: &&String| disk.get(*page) != expected.get(*page);
        expected.keys().filter(lacks).cloned().collect()
    }

    /// The lacking pages that nobody is told about. A line that moves stays in
    /// its old file until the new one has it: the old page needs no word of its
    /// own when it lacks nothing else and the new one is told.
    fn lacking_untold(&self, told: &BTreeSet<String>) -> BTreeSet<String> {
        let (disk, expected) = (self.on_disk(), sorted(&self.expected));
        let mut untold = self.lacking();
        untold.retain(|page| {
            let only_moves = disk.get(page).is_some_and(|lines| {
                let stays = |l: &&Line| !told.contains(&self.page_of(&l.words[0]));
                let stay = lines.iter().filter(stays).cloned().collect();
                sorted(&Pages::from([(page.clone(), stay)])).get(page) == expected.get(page)
            });
            !told.contains(page) && !only_moves
        });
        untold
    }

    async fn each_lacking_page_is_told(&self) -> Result<(), TestCaseError> {
        let end = Instant::now() + ARRIVES;
        loop {
            let told = pages_of(&self.app.handle.state().borrow().not_written);
            let untold = self.lacking_untold(&told);
            if untold.is_empty() {
                return Ok(());
            }
            prop_assert!(Instant::now() < end, "told {told:?}, {:?}", self.lacking());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// A stop that names pages names only those whose text is not on the disk.
    /// The next start brings the text of all.
    async fn stop_while_locked(&mut self, told: bool) -> Result<(), TestCaseError> {
        if told {
            self.each_lacking_page_is_told().await?;
        }
        let stopped = self.try_stop(SHORT).await?;
        self.set_locked(false);
        if let Err(StopError::NotWritten { files }) = stopped {
            let (named, owed) = (pages_of(&files), self.lacking());
            prop_assert!(named.is_subset(&owed), "named {named:?}, owed {owed:?}");
        }
        Ok(())
    }

    /// The user knows that no record can be saved: a notice for the vault, or
    /// one that names a file of `pages`, alone or in the list of all that wait.
    /// Each must give the reason.
    fn tells_no_record(&self, pages: &BTreeSet<String>) -> bool {
        self.app.told.current().iter().any(|c| {
            let ConditionKind::FileSync(notice) = &c.reason else {
                return false;
            };
            let (headline, body) = (&notice.detail.headline, &notice.detail.body);
            match notice.kind {
                FileSyncKind::RecordNotSaved => *body == [NO_RECORD],
                FileSyncKind::WriteWaits => pages.iter().any(|page| {
                    let alone = headline.contains(&format!(" {page}.org ")) && *body == [NO_RECORD];
                    alone || body.contains(&format!("{page}.org: {NO_RECORD}"))
                }),
                _ => false,
            }
        })
    }

    async fn saves_fail_until_told(&self, pages: &BTreeSet<String>) -> Result<(), TestCaseError> {
        let saves = &self.stored.saves;
        let end = Instant::now() + ARRIVES;
        while saves.refused.load(Ordering::SeqCst) < 2 || !self.tells_no_record(pages) {
            let refused = saves.refused.load(Ordering::SeqCst);
            let told = self.app.told.current();
            prop_assert!(
                Instant::now() < end,
                "{refused} saves failed, edited {pages:?}, told {told:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        saves.refuse.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// A program saves the first page all the time while Holon has a new word
    /// for it. The word reaches the file, or one notice names the file; `edits`
    /// reach the other files.
    async fn busy_until_written_or_told(&mut self, edits: &[Edit]) -> Result<(), TestCaseError> {
        self.arrives().await?;
        let there = self.on_disk();
        let Some(page) = there.keys().next() else {
            return Ok(());
        };
        let file = self.file(page);
        *self.stored.saves.busy.lock().await = Some(file.clone());
        self.edit_store(&[Edit::Word(0, 0)]).await;
        self.edit_store(edits).await;
        let named = format!(" {page}.org ");
        let end = Instant::now() + ARRIVES;
        let ended = loop {
            let told = self.app.told.current();
            let is_told = told.iter().any(|c| {
                let ConditionKind::FileSync(notice) = &c.reason else {
                    return false;
                };
                notice.kind == FileSyncKind::WriteWaits
                    && notice.detail.headline.contains(&named)
                    && notice.detail.body == ["the file changes all the time"]
            });
            let lacking = self.lacking();
            if lacking.is_empty() || is_told && lacking.iter().eq([page]) {
                eprintln!("{page}.org is busy, told {is_told}, not written {lacking:?}");
                break Ok(());
            }
            if Instant::now() > end {
                break Err(format!(
                    "{page}.org is busy, not written {lacking:?}, told {told:?}"
                ));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        *self.stored.saves.busy.lock().await = None;
        let failed = (self.stored.saves.program_failed.lock())
            .expect("no panic holds it")
            .take();
        prop_assert!(failed.is_none(), "{failed:?}");
        ended.map_err(TestCaseError::fail)?;
        self.arrives().await?;
        let told = self.app.told.current();
        let waits = |c: &holon_conditions::Condition| {
            matches!(&c.reason,
            ConditionKind::FileSync(n) if n.kind == FileSyncKind::WriteWaits)
        };
        prop_assert!(!told.iter().any(waits), "still told: {told:?}");
        Ok(())
    }

    /// `true`: the page whose file went stays, and the user is told.
    async fn is_told_or_goes(&self, page: &str) -> Result<bool, TestCaseError> {
        let end = Instant::now() + ARRIVES;
        loop {
            if self.tells(FileSyncKind::GoneTogether) {
                return Ok(true);
            }
            if !self.in_store().await.contains_key(page) {
                return Ok(false);
            }
            if Instant::now() > end {
                let why = format!("{page} stays and nobody is told");
                return Err(TestCaseError::fail(why));
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn goes_and_comes_back(&mut self, n: usize, late: bool) -> Result<(), TestCaseError> {
        let there = self.on_disk();
        let Some(page) = there.keys().nth(n % there.len().max(1)) else {
            return Ok(());
        };
        let (path, aside) = (self.file(page), self.aside.path().join("away.org"));
        let known = self.stored.saves.known.lock().unwrap().clone();
        let knows = |page: &String| known.contains(&format!("{page}.org"));
        let only_known = knows(page) && !there.keys().any(|p| p != page && knows(p));
        std::fs::rename(&path, &aside).expect("the file goes");
        let by_a_start = |p: &String| self.feed_ended || self.stood.contains(p);
        let either = only_known && there.keys().any(|p| p != page && by_a_start(p));
        let mut stays = there.len() == 1 || only_known;
        if late && either {
            stays = self.is_told_or_goes(page).await?;
            eprintln!("A NEWER FILE CAN COUNT AS KNOWN, the page stays: {stays}");
        }
        if late && stays {
            self.comes_to(Some(page)).await?;
            eprintln!("THE ONLY KNOWN FILE WENT, {} new", there.len() - 1);
        } else if late {
            let lines = self.expected.remove(page).expect("each page is expected");
            self.arrives().await?;
            self.expected.insert(page.clone(), lines);
        }
        std::fs::rename(&aside, &path).expect("the file comes back");
        self.arrives().await
    }

    /// After a quit: the feed of the loop ended, the store changed, and the
    /// quit came before the feed opened again. The quit does not wait for this
    /// edit.
    fn feed_missed_an_edit(&self) -> bool {
        self.feed_ended && self.app.heard.applied() < self.db.cdc_emitted_watermark()
    }

    async fn the_next_start_writes_it(&mut self) -> Result<(), TestCaseError> {
        eprintln!("NOT IN THE FILE AT THE QUIT, the feed had ended");
        self.app = start_app(&self.root(), &self.db, &self.stored).await;
        self.arrives().await?;
        self.stop().await
    }

    async fn run(&mut self, rounds: &[Round]) -> Result<(), TestCaseError> {
        let mut early = true;
        for (n, round) in rounds.iter().enumerate() {
            self.mover = None;
            if early && round.away.is_some() {
                self.arrives().await?;
                early = false;
            }
            if let Some((page, late)) = round.away {
                self.goes_and_comes_back(page, late).await?;
            }
            let mut edits = round.file.iter().chain(&round.store);
            let writes = edits
                .any(|edit| !matches!(edit, Edit::Move(..) | Edit::Propose(..) | Edit::Unmark(..)));
            let unsaved = round.unsaved && round.stop.is_none() && writes;
            self.stored.saves.refuse.store(unsaved, Ordering::SeqCst);
            let before = sorted(&self.expected);
            self.edit_files(&round.file, round);
            let locked = round.locked && round.file.is_empty() && round.stop.is_some();
            if locked {
                // Else the first start of all can fail to make its own folder.
                self.loaded().await;
                self.set_locked(true);
            }
            let mut held = None;
            if round.late && round.stop.is_some() && !locked && !round.feed_ends {
                self.loaded().await;
                held = Some(self.hold_router().await?);
            }
            let moves = |edit: &Edit| matches!(edit, Edit::Move(..));
            let moves = round.file.iter().chain(&round.store).any(moves);
            // Until the first load ends, its feed can still tell a page that
            // Holon makes now as one of the start.
            let loading = matches!(self.app.handle.state().borrow().stage, Stage::Loading);
            let in_files: BTreeSet<_> = self.expected.keys().cloned().collect();
            if round.feed_ends {
                let gate = self.stored.gate.clone();
                let held = gate.write().await;
                self.edit_store(&round.store).await;
                self.feed_overflows().await;
                self.feed_ended = true;
                drop(held);
            } else if round.busy && !unsaved && !moves && round.stop.is_none() {
                self.busy_until_written_or_told(&round.store).await?;
            } else {
                self.edit_store(&round.store).await;
            }
            if n == 0 && loading {
                let made = self.expected.keys().filter(|p| !in_files.contains(*p));
                self.stood = made.cloned().collect();
            }
            if unsaved {
                let after = sorted(&self.expected);
                let changed = after
                    .iter()
                    .filter(|(page, text)| before.get(*page) != Some(*text));
                let edited = changed.map(|(page, _)| page.clone()).collect();
                self.saves_fail_until_told(&edited).await?;
            }
            let Some(while_stopped) = &round.stop else {
                self.arrives().await?;
                early = false;
                continue;
            };
            if locked {
                self.stop_while_locked(round.told).await?;
            } else {
                self.stop().await?;
            }
            drop(held);
            // A file text that nobody read yet waits for the next start, and
            // the write of its page with it.
            // The same for a stop before the first looks ended.
            if round.file.is_empty() && !locked && !early {
                if self.feed_missed_an_edit() && sorted(&self.on_disk()) != sorted(&self.expected) {
                    self.the_next_start_writes_it().await?;
                }
                prop_assert_eq!(sorted(&self.on_disk()), sorted(&self.expected));
            }
            let known = self.on_disk();
            let all_written = sorted(&known) == sorted(&self.expected);
            self.edit_files(while_stopped, round);
            let there = self.on_disk();
            let gone = round.gone.filter(|_| round.file.is_empty() && !locked);
            let gone = gone.and_then(|n| there.keys().nth(n % there.len().max(1)));
            let aside = self.aside.path().join("gone.org");
            let mut last_known = None;
            if let Some(page) = gone {
                if known.keys().ne([page]) {
                    std::fs::remove_file(self.file(page)).expect("the file goes");
                    self.expected.remove(page);
                } else if all_written && known[page] == there[page] {
                    std::fs::rename(self.file(page), &aside).expect("the file goes");
                    last_known = Some(page);
                }
            }
            let (disk, store) = (sorted(&self.on_disk()), sorted(&self.in_store().await));
            early = round.early && disk == store;
            if early {
                self.settle_unread(&store);
            }
            *self.stored.saves.known.lock().unwrap() =
                known.keys().map(|page| format!("{page}.org")).collect();
            (self.stood, self.feed_ended) = (store.keys().cloned().collect(), false);
            self.app = start_app(&self.root(), &self.db, &self.stored).await;
            if let Some(page) = last_known {
                self.comes_to(Some(page)).await?;
                eprintln!("THE LAST KNOWN FILE WENT, {} new", there.len() - 1);
                std::fs::rename(&aside, self.file(page)).expect("the file comes back");
            }
            if !early {
                self.arrives().await?;
            }
        }
        self.stop().await?;
        if early {
            // The last round compared the disk with the store only.
            self.app = start_app(&self.root(), &self.db, &self.stored).await;
            self.arrives().await?;
            self.stop().await?;
        }
        let shown = self.files_with_a_proposal();
        prop_assert!(shown.is_empty(), "a proposal is in a file: {shown:#?}");
        eprintln!(
            "new lines that stayed on the old page: {}, {} of them came after the move",
            self.stayed, self.stayed_later
        );
        Ok(())
    }
}

fn key_after(last: Option<&Row>) -> String {
    let last = last.map(|row| row.sort_key.as_str());
    gen_key_between(last, None).expect("a key after the last")
}

/// `rows` stand in the order of their keys.
fn lines_below(rows: &[Row], parent: &EntityUri, under: &str, lines: &mut Vec<Line>) {
    for row in rows
        .iter()
        .filter(|row| !row.is_page && row.parent == *parent)
    {
        let words = words(&row.text);
        let name = words[0].clone();
        lines.push(Line {
            words,
            under: under.to_string(),
        });
        lines_below(rows, &row.id, &name, lines);
    }
}

struct Row {
    id: EntityUri,
    parent: EntityUri,
    text: String,
    is_page: bool,
    sort_key: String,
}

trait NowOk {
    fn now_or_never_ok(self) -> bool;
}

impl<F: Future<Output = anyhow::Result<()>>> NowOk for F {
    fn now_or_never_ok(self) -> bool {
        let mut at = std::pin::pin!(self);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        matches!(at.as_mut().poll(&mut cx), std::task::Poll::Ready(Ok(())))
    }
}

/// Every kind of edit on both sides, one at a time and both at once, and a
/// stop directly after an edit in the store.
fn each_kind() -> Vec<Round> {
    let round = |file: Vec<Edit>, store: Vec<Edit>, stop: Option<Vec<Edit>>| Round {
        away: None,
        file,
        store,
        stop,
        gone: None,
        locked: false,
        told: false,
        by_rename: false,
        paste_first: false,
        unsaved: false,
        early: false,
        feed_ends: false,
        busy: false,
        late: false,
    };
    let word = |line| Edit::Word(0, line);
    vec![
        round(vec![Edit::NewPage], vec![], Some(vec![])),
        round(vec![], vec![Edit::NewPage, Edit::Propose(0, 0)], None),
        round(vec![Edit::NewLine(0)], vec![Edit::Propose(1, 0)], None),
        round(vec![], vec![Edit::Propose(0, 0)], Some(vec![])),
        round(vec![], vec![Edit::NewLine(0)], None),
        round(vec![word(0)], vec![word(1)], None),
        Round {
            busy: true,
            ..round(vec![], vec![Edit::NewPage, Edit::NewLine(1)], None)
        },
        Round {
            unsaved: true,
            ..round(vec![word(0)], vec![Edit::NewLine(1)], None)
        },
        Round {
            by_rename: true,
            ..round(vec![word(0)], vec![], None)
        },
        round(vec![Edit::Below(0, 0)], vec![Edit::Below(0, 1)], None),
        Round {
            away: Some((0, false)),
            ..round(vec![], vec![], None)
        },
        Round {
            away: Some((0, true)),
            ..round(vec![], vec![], None)
        },
        // The first line of page 0, with the one below it, goes to page 1.
        round(vec![Edit::Move(0, 0, 1)], vec![], None),
        round(vec![], vec![Edit::Move(1, 0, 0)], None),
        round(vec![], vec![word(0)], Some(vec![word(1)])),
        Round {
            late: true,
            ..round(vec![], vec![word(0)], Some(vec![word(1)]))
        },
        Round {
            locked: true,
            ..round(vec![], vec![word(0), Edit::NewPage], Some(vec![]))
        },
        Round {
            locked: true,
            told: true,
            ..round(vec![], vec![word(0), Edit::NewPage], Some(vec![]))
        },
        round(
            vec![word(1)],
            vec![Edit::NewPage],
            Some(vec![Edit::NewPage]),
        ),
        // The new file makes a whole listing while the app runs.
        Round {
            gone: Some(0),
            ..round(vec![], vec![], Some(vec![]))
        },
        round(vec![Edit::NewPage], vec![], None),
        Round {
            feed_ends: true,
            ..round(vec![word(0)], vec![word(1), Edit::NewPage], None)
        },
        Round {
            feed_ends: true,
            ..round(vec![], vec![word(0)], Some(vec![]))
        },
        round(vec![], vec![], Some(vec![])),
    ]
}

fn pages_of(files: &[NotWritten]) -> BTreeSet<String> {
    let page = |file: &NotWritten| file.file.trim_end_matches(".org").to_string();
    files.iter().map(page).collect()
}

/// The stop comes before the first look at the file of the edited page.
fn edit_and_stop_directly_after_the_start() -> Vec<Round> {
    let round = |store: Vec<Edit>, stop: Option<Vec<Edit>>, early| Round {
        away: None,
        file: vec![],
        store,
        stop,
        gone: None,
        locked: false,
        told: false,
        by_rename: false,
        paste_first: false,
        unsaved: false,
        early,
        feed_ends: false,
        busy: false,
        late: false,
    };
    vec![
        round(vec![Edit::NewPage, Edit::NewLine(0)], None, false),
        round(vec![], Some(vec![]), true),
        round(vec![Edit::Word(0, 0)], Some(vec![]), false),
    ]
}

/// A new page directly after the start, then the stop at once.
fn first_page(locked: bool) -> Vec<Round> {
    vec![Round {
        away: None,
        file: vec![],
        store: vec![Edit::NewPage],
        stop: Some(vec![]),
        gone: None,
        locked,
        told: false,
        by_rename: false,
        paste_first: false,
        unsaved: false,
        early: false,
        feed_ends: false,
        busy: false,
        late: false,
    }]
}

/// The number of files is the whole input. The first case has too many to wait
/// until each has its ids. The test does not judge how long the stop takes.
#[test]
fn a_stop_beside_unread_files_ends_within_the_time_of_a_quit() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    for (count, all_arrive) in [(300, false), (75, true)] {
        rt.block_on(async {
            let mut world = World::new(StoreKind::Sql).await;
            world.stop().await.expect("the first loop stops");
            for _ in 0..count {
                let (page, word) = (world.name('p'), world.name('w'));
                std::fs::write(world.file(&page), format!("* {word}\n")).expect("save");
            }
            let files = world.on_disk();
            world.expected = files.clone();
            world.app = start_app(&world.root(), &world.db, &world.stored).await;
            world.edit_store(&[Edit::NewPage]).await;
            let begin = Instant::now();
            let stopped = world.try_stop(WRITEBACK_SETTLE_BUDGET).await;
            stopped.expect("the feed is heard").expect("the stop ends");
            eprintln!("== {count} unread files: quit {:?}", begin.elapsed());
            world.app = start_app(&world.root(), &world.db, &world.stored).await;
            let store = world.in_store().await;
            for (page, lines) in &world.expected {
                if !files.contains_key(page) {
                    assert_eq!(store.get(page), Some(lines), "the new page {page}");
                }
            }
            if all_arrive {
                world.arrives().await.expect("the new page has its file");
            }
            world.stop().await.expect("the last loop stops");
        });
    }
}

/// The state that is published when the loop starts to write a file.
#[derive(Default)]
struct Writes {
    saves: OnceLock<Arc<Saves>>,
    said_rest: std::sync::Mutex<Vec<bool>>,
}

struct WriteLayer(Arc<Writes>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for WriteLayer {
    /// The loop itself opens this span, before the write runs.
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        _: &tracing::span::Id,
        _: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if attrs.metadata().name() != "file_sync.write_out" {
            return;
        }
        let Some(saves) = self.0.saves.get() else {
            return;
        };
        let state = saves.state.lock().unwrap();
        let state = state.as_ref().expect("the loop started").borrow();
        let rests = state.stage == Stage::Ready && state.not_at_rest.is_empty();
        self.0.said_rest.lock().unwrap().push(rests);
    }
}

/// Gives the number of writes whose state it saw.
fn run(kind: StoreKind, rounds: &[Round]) -> Result<usize, TestCaseError> {
    let writes = Arc::new(Writes::default());
    let dispatch = tracing::Dispatch::new(
        tracing_subscriber::registry()
            .with(tracing_subscriber::filter::LevelFilter::INFO)
            .with(WriteLayer(writes.clone())),
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .on_thread_start(move || std::mem::forget(tracing::dispatcher::set_default(&dispatch)))
        .enable_all()
        .build()
        .expect("a runtime");
    let begin = Instant::now();
    let done = rt.block_on(async {
        let mut world = World::new(kind).await;
        assert!(writes.saves.set(world.stored.saves.clone()).is_ok());
        world.run(rounds).await?;
        let said_rest = writes.said_rest.lock().unwrap().clone();
        prop_assert!(!said_rest.contains(&true), "FALSE REST: {said_rest:?}");
        Ok(said_rest.len())
    });
    let took = begin.elapsed();
    match &done {
        Ok(seen) => eprintln!(
            "{kind:?}: {} rounds, {seen} writes in {took:?}",
            rounds.len()
        ),
        Err(e) => eprintln!("{kind:?} after {took:?}: {e}\n{rounds:#?}"),
    }
    done
}

#[test]
fn each_kind_of_edit_arrives_with_sql() {
    let seen = run(StoreKind::Sql, &each_kind()).expect("each kind of edit");
    assert!(seen > 0, "no write was seen");
    for locked in [false, true] {
        run(StoreKind::Sql, &first_page(locked)).expect("a page and a stop at once");
    }
    run(StoreKind::Sql, &edit_and_stop_directly_after_the_start()).expect("a stop at once");
}

#[test]
fn each_kind_of_edit_arrives_with_loro() {
    let seen = run(StoreKind::Loro, &each_kind()).expect("each kind of edit");
    assert!(seen > 0, "no write was seen");
    for locked in [false, true] {
        run(StoreKind::Loro, &first_page(locked)).expect("a page and a stop at once");
    }
    run(StoreKind::Loro, &edit_and_stop_directly_after_the_start()).expect("a stop at once");
}

/// Holds the loop inside its first poll of a batch, so that the database can go
/// under it.
struct HeldNumbers {
    gate: Arc<Barrier>,
    held: AtomicBool,
}

#[async_trait]
impl DocNumbers for HeldNumbers {
    async fn now(&self, batch: u64) -> anyhow::Result<Vec<DocNow>> {
        if !self.held.swap(true, Ordering::SeqCst) {
            self.gate.wait();
            self.gate.wait();
        }
        SqlNumbers.now(batch).await
    }
}

async fn meet(gate: &Arc<Barrier>) {
    let gate = gate.clone();
    let met = tokio::task::spawn_blocking(move || gate.wait());
    met.await.expect("the loop comes");
}

async fn the_database_goes(quits: bool) {
    let mut world = World::new(StoreKind::Sql).await;
    let stopped = world.app.shutdown.shutdown(BUDGET).await;
    stopped.expect("the first loop ends");
    let gate = Arc::new(Barrier::new(2));
    world.stored.numbers = Arc::new(HeldNumbers {
        gate: gate.clone(),
        held: AtomicBool::new(false),
    });
    world.app = start_app(&world.root(), &world.db, &world.stored).await;
    let rests = world.app.handle.wait_at_rest().await;
    rests.expect("it starts");
    world.edit_store(&[Edit::NewPage]).await;
    meet(&gate).await;
    if quits {
        let stopped = world.app.shutdown.shutdown(Duration::from_millis(50)).await;
        stopped.expect_err("the loop is held");
    }
    world.db.shutdown().await.expect("the database closes");
    meet(&gate).await;
    let mut state = world.app.handle.state();
    let broken = state.wait_for(|s| matches!(s.stage, Stage::Broken(_)));
    let broken = tokio::time::timeout(ARRIVES, broken).await;
    broken.expect("in time").expect("the loop ends by a fault");
    assert_eq!(world.tells(FileSyncKind::Stopped), !quits, "quits: {quits}");
}

/// One forced order of two threads, so there is nothing to draw but the quit.
#[test]
fn a_loop_that_ends_by_a_fault_is_told_but_not_in_a_quit() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    for quits in [false, true] {
        rt.block_on(the_database_goes(quits));
    }
}

async fn the_records_cannot_be_loaded(stops: bool) {
    let mut world = World::new(StoreKind::Sql).await;
    world.stop().await.expect("the first loop stops");
    let refuse = |on| world.stored.saves.refuse_loads.store(on, Ordering::SeqCst);
    refuse(true);
    world.app = start_app(&world.root(), &world.db, &world.stored).await;
    let mut state = world.app.handle.state();
    let fails = state.wait_for(|s| matches!(s.stage, Stage::CannotLoad(_)));
    let fails = tokio::time::timeout(ARRIVES, fails).await;
    fails.expect("in time").expect("the loop runs");
    assert!(world.tells(FileSyncKind::CannotStart));
    if stops {
        let stopped = world.app.handle.stop(BUDGET).await;
        assert!(
            matches!(stopped, Err(StopError::NotWritten { .. })),
            "{stopped:?}"
        );
        return;
    }
    refuse(false);
    let rests = world.app.handle.wait_at_rest().await;
    rests.expect("it tries again");
    assert!(!world.tells(FileSyncKind::CannotStart));
    world.stop().await.expect("the loop stops");
}

async fn the_first_start_of_all_meets_a_locked_folder(kind: StoreKind) {
    let mut world = World::new(kind).await;
    world.stop().await.expect("the first loop stops");
    for entry in std::fs::read_dir(world.root()).expect("list the vault") {
        let own = entry.expect("an entry").path();
        std::fs::remove_dir_all(own).expect("remove Holon's own folder");
    }
    world.set_locked(true);
    world.app = start_app(&world.root(), &world.db, &world.stored).await;
    world.edit_store(&[Edit::NewPage]).await;
    let mut state = world.app.handle.state();
    let fails = state.wait_for(|s| matches!(s.stage, Stage::CannotLoad(_)));
    let fails = tokio::time::timeout(ARRIVES, fails).await;
    fails.expect("in time").expect("the loop runs");
    let stopped = world.try_stop(BUDGET).await.expect("the feed is heard");
    world.set_locked(false);
    let Err(StopError::NotWritten { files }) = stopped else {
        panic!("{stopped:?}");
    };
    let named: Vec<&str> = files.iter().map(|file| file.file.as_str()).collect();
    assert_eq!(named, ["the vault"]);
    assert!(!files[0].why.is_empty());
    world.app = start_app(&world.root(), &world.db, &world.stored).await;
    world.arrives().await.expect("the page gets its file");
    world.stop().await.expect("the loop stops");
}

/// Nothing to draw: the vault has no folder of Holon, and none can be made.
#[test]
fn a_page_of_a_first_start_in_a_locked_folder_gets_its_file_later() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    for kind in [StoreKind::Sql, StoreKind::Loro] {
        rt.block_on(the_first_start_of_all_meets_a_locked_folder(kind));
    }
}

/// Nothing to draw: the load fails, and then it works or the stop comes.
#[test]
fn records_that_cannot_be_loaded_are_told() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    for stops in [false, true] {
        rt.block_on(the_records_cannot_be_loaded(stops));
    }
}

/// Nothing to draw: the bundled pages, for which the load waits, never come.
#[test]
fn a_quit_ends_a_start_whose_load_never_ends() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    rt.block_on(async {
        let mut world = World::new(StoreKind::Sql).await;
        world.stop().await.expect("the first loop stops");
        world.stored.saves.loads_hang.store(true, Ordering::SeqCst);
        world.app = start_app(&world.root(), &world.db, &world.stored).await;
        let stopped = world.app.handle.stop(SHORT).await;
        assert!(
            matches!(stopped, Err(StopError::NotEnded(_))),
            "{stopped:?}"
        );
        let ended = world.app.shutdown.shutdown(BUDGET).await;
        ended.expect("the quit ends the loop");
    });
}

impl World {
    /// While the app is down, both sides change the second word of the line.
    async fn both_change(&self, path: &Path, old: &str, file: &str, store: &str) {
        let text = std::fs::read_to_string(path).expect("read");
        assert!(text.contains(old), "{text}");
        std::fs::write(path, text.replace(old, file)).expect("save");
        let rows = self.rows().await;
        let row = rows.iter().find(|row| row.text == old);
        let id = row.expect("the line is in the store").id.to_string();
        let params = [("id", id.as_str()), ("field", "content"), ("value", store)];
        let params = params.map(|(k, v)| (k.into(), Value::from(v.to_string())));
        self.write("set_field", StorageEntity::from(params)).await;
        self.stored
            .settled()
            .await
            .expect("the edit is in the store");
    }

    fn kept(&self) -> BTreeSet<String> {
        let folder = self.root().join(".holon/kept");
        let entries = std::fs::read_dir(folder).into_iter().flatten();
        let names = entries.map(|e| e.expect("an entry").file_name());
        names.map(|n| n.into_string().expect("a text")).collect()
    }

    /// The app starts, and is told to stop as soon as `n` copies are on the
    /// disk.
    async fn starts_until_kept(&mut self, n: usize) {
        self.app = start_app(&self.root(), &self.db, &self.stored).await;
        let end = Instant::now() + ARRIVES;
        while self.kept().len() < n {
            assert!(Instant::now() < end, "{n} copies: {:?}", self.kept());
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        self.app.handle.stop(BUDGET).await.expect("a stop");
        self.app.shutdown.shutdown(BUDGET).await.expect("a quit");
    }

    /// The subject, the token and the text of the one notice of the kept copies
    /// after a start.
    async fn told_after_a_start(&mut self) -> Option<(String, String, String)> {
        self.app = start_app(&self.root(), &self.db, &self.stored).await;
        let rest = tokio::time::timeout(ARRIVES, self.app.handle.wait_at_rest());
        rest.await.expect("a rest in time").expect("a rest");
        let mut told = self.app.told.current().into_iter().filter_map(|c| {
            let ConditionKind::FileSync(notice) = &c.reason else {
                return None;
            };
            (notice.kind == FileSyncKind::KeptCopy).then(|| {
                let saw = notice
                    .question
                    .as_ref()
                    .expect("it can be closed")
                    .saw
                    .clone();
                (c.subject.to_string(), saw, format!("{:?}", notice.detail))
            })
        });
        let first = told.next();
        assert!(told.next().is_none(), "one notice names all copies");
        first
    }
}

/// Example: the steps are few and in one order, and the drawn closes are in the
/// tests of the core. A quit directly after a copy, a start, a close, a start,
/// a new copy, a start.
#[test]
fn a_kept_copy_is_told_at_each_start_until_the_user_closes_it() {
    for kind in [StoreKind::Sql, StoreKind::Loro] {
        let rt = tokio::runtime::Runtime::new().expect("a runtime");
        rt.block_on(async {
            let mut w = World::new(kind).await;
            let path = w.file("P");
            std::fs::write(&path, "* one two three\n").expect("write");
            w.expected = w.on_disk();
            w.arrives().await.expect("the page is in the store");
            w.stop().await.expect("a stop");

            w.both_change(
                &path,
                "one two three",
                "one fileA three",
                "one holonA three",
            )
            .await;
            w.starts_until_kept(1).await;
            let old = w.kept().pop_first().expect("a copy");
            let (subject, saw, text) = w.told_after_a_start().await.expect("a notice");
            assert_eq!(text.matches(&old).count(), 1, "{text}");
            assert!(text.contains("the page shows Holon's line"), "{text}");
            let shown = std::fs::read_to_string(&path).expect("read");
            let copy = std::fs::read_to_string(w.root().join(".holon/kept").join(&old));
            assert!(shown.contains("one holonA three"), "{shown}");
            assert!(copy.expect("read").contains("one fileA three"));

            let params = [("subject", subject), ("saw", saw)];
            let params = params.map(|(k, v)| (k.into(), Value::from(v)));
            let close = FileSyncChoice::Close.op();
            let entity = EntityName::new(close.entity());
            let answers = &w.app.answers;
            let done = answers.execute_operation(&entity, close.op(), StorageEntity::from(params));
            done.await.expect("a close");
            w.stop().await.expect("a stop");
            assert_eq!(w.told_after_a_start().await, None, "after the close");
            w.stop().await.expect("a stop");
            assert_eq!(
                w.kept(),
                BTreeSet::from([old.clone()]),
                "a close deletes no copy"
            );

            w.both_change(
                &path,
                "one holonA three",
                "one fileB three",
                "one holonB three",
            )
            .await;
            w.starts_until_kept(2).await;
            let (_, _, text) = w.told_after_a_start().await.expect("a notice");
            let new = w
                .kept()
                .into_iter()
                .find(|name| *name != old)
                .expect("a copy");
            assert_eq!(
                [&old, &new].map(|n| text.matches(n.as_str()).count()),
                [0, 1],
                "{text}"
            );
            w.stop().await.expect("a stop");
        });
    }
}

/// The property closes the feed with empty batches. Here real edits do it; they
/// take too long for each drawn case.
#[test]
fn a_loop_that_missed_many_edits_goes_on() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    rt.block_on(async {
        let mut world = World::new(StoreKind::Sql).await;
        world.edit_store(&[Edit::NewPage, Edit::NewLine(0)]).await;
        world.arrives().await.expect("the page has its file");
        let gate = world.stored.gate.clone();
        let held = gate.write().await;
        let watch = world.listener().await;
        world.edit_store(&vec![Edit::Word(0, 0); TOO_MANY]).await;
        world.edit_files(&[Edit::Word(0, 1)], &each_kind()[0]);
        is_closed(watch).await;
        drop(held);
        world.arrives().await.expect("both sides go on");
        world.stop().await.expect("the loop stops");
    });
}

/// A program saves a new line below a line that Holon moves to another page
/// before it reads the save: the least case, and a drawn one with stops.
fn a_line_saved_while_the_line_above_it_moves() -> [Vec<Round>; 2] {
    use Edit::*;
    let plain = Round::default();
    let least = vec![
        Round {
            file: vec![NewPage, NewPage],
            ..plain.clone()
        },
        Round {
            file: vec![Below(0, 0)],
            store: vec![Move(0, 0, 1)],
            ..plain.clone()
        },
    ];
    let drawn = vec![
        Round {
            file: vec![Below(47, 54)],
            store: vec![Word(46, 30)],
            feed_ends: true,
            by_rename: true,
            early: true,
            ..plain.clone()
        },
        Round {
            file: vec![NewLine(41)],
            store: vec![Propose(37, 53)],
            stop: Some(vec![Below(21, 8)]),
            gone: Some(45),
            paste_first: true,
            early: true,
            busy: true,
            ..plain.clone()
        },
        Round {
            away: Some((1, false)),
            file: vec![Below(4, 21), Word(28, 18)],
            store: vec![Word(57, 38), Move(10, 5, 3)],
            stop: Some(vec![]),
            gone: Some(52),
            told: true,
            paste_first: true,
            early: true,
            feed_ends: true,
            busy: true,
            ..plain.clone()
        },
        Round {
            file: vec![Below(24, 34)],
            store: vec![Move(6, 22, 26)],
            stop: Some(vec![]),
            locked: true,
            by_rename: true,
            paste_first: true,
            early: true,
            feed_ends: true,
            ..plain
        },
    ];
    [least, drawn]
}

/// While Holon is off, the only file that it knew goes and a new one comes: the
/// least case, and a drawn one.
fn the_last_known_file_goes_beside_a_new_one() -> [Vec<Round>; 2] {
    use Edit::*;
    let plain = Round::default();
    let least = vec![
        Round {
            file: vec![NewPage],
            ..plain.clone()
        },
        Round {
            stop: Some(vec![NewPage]),
            gone: Some(0),
            ..plain.clone()
        },
    ];
    let drawn = vec![
        Round {
            away: Some((58, true)),
            file: vec![Word(45, 24), Below(1, 25)],
            gone: Some(1),
            by_rename: true,
            feed_ends: true,
            ..plain.clone()
        },
        Round {
            store: vec![NewLine(6), Propose(41, 11)],
            locked: true,
            by_rename: true,
            unsaved: true,
            feed_ends: true,
            ..plain.clone()
        },
        Round {
            away: Some((39, false)),
            file: vec![Move(41, 52, 52), NewLine(51)],
            store: vec![Propose(2, 6)],
            stop: Some(vec![]),
            told: true,
            feed_ends: true,
            late: true,
            ..plain.clone()
        },
        Round {
            away: Some((15, true)),
            store: vec![Move(35, 33, 47)],
            stop: Some(vec![NewPage]),
            gone: Some(47),
            told: true,
            by_rename: true,
            paste_first: true,
            ..plain
        },
    ];
    [least, drawn]
}

/// No record can be saved, and the files of two pages wait for one: one notice
/// names both.
fn two_files_wait_for_a_record() -> Vec<Round> {
    use Edit::*;
    vec![
        Round {
            file: vec![Below(4, 10), Word(48, 15)],
            store: vec![Word(11, 4)],
            stop: Some(vec![NewLine(7)]),
            paste_first: true,
            early: true,
            ..Round::default()
        },
        Round {
            away: Some((40, true)),
            file: vec![Below(30, 56), NewLine(7)],
            store: vec![Propose(20, 7)],
            gone: Some(17),
            unsaved: true,
            early: true,
            ..Round::default()
        },
    ]
}

/// Drawn: Holon makes a page while it starts, and then the file that a person
/// made goes.
fn a_page_comes_while_holon_starts() -> Vec<Round> {
    use Edit::*;
    vec![
        Round {
            file: vec![Word(54, 57), NewLine(39)],
            store: vec![NewPage, Word(9, 49)],
            paste_first: true,
            ..Round::default()
        },
        Round {
            away: Some((46, true)),
            stop: Some(vec![Below(47, 49)]),
            told: true,
            paste_first: true,
            busy: true,
            ..Round::default()
        },
    ]
}

/// Drawn: Holon quits directly after an edit that the loop did not hear,
/// because its feed had ended.
fn a_quit_comes_before_the_feed_opens_again() -> Vec<Round> {
    use Edit::*;
    let ends = Round {
        told: true,
        paste_first: true,
        early: true,
        feed_ends: true,
        ..Round::default()
    };
    vec![
        Round {
            away: Some((0, false)),
            ..ends.clone()
        },
        Round {
            store: vec![Word(34, 21)],
            stop: Some(vec![]),
            gone: Some(28),
            paste_first: false,
            ..ends
        },
    ]
}

/// In a locked folder a line moves to the page of the other file. The old page
/// lacks only that, or a new line of its own too.
fn a_line_moves_in_a_locked_folder() -> [Vec<Round>; 2] {
    use Edit::*;
    [57, 26].map(|page| {
        vec![
            Round {
                file: vec![Move(6, 31, 29)],
                store: vec![Word(50, 10)],
                stop: Some(vec![]),
                paste_first: true,
                ..Round::default()
            },
            Round {
                store: vec![Move(26, 44, 13), NewLine(page)],
                stop: Some(vec![Below(59, 10), Below(48, 27)]),
                locked: true,
                told: true,
                by_rename: true,
                ..Round::default()
            },
        ]
    })
}

/// A table, because it checks the oracle of the property below. Holon moved w2
/// from P3 to P6, P3.org still shows w2, and a person writes w9 below it there.
#[test]
fn a_new_line_below_a_moved_one_stands_once_on_one_of_two_pages() {
    let line = |word: &str, under: &str| Line {
        words: vec![word.into()],
        under: under.into(),
    };
    let pages = |p3: &[Line], p6: &[Line], p7: &[Line]| {
        let pages = [("P3", p3), ("P6", p6), ("P7", p7)];
        Pages::from(pages.map(|(page, lines)| (page.to_string(), lines.to_vec())))
    };
    let (w2, w4, w9) = (line("w2", ""), line("w4", ""), line("w9", ""));
    let under_w2 = line("w9", "w2");
    let file = [w4.clone(), w2.clone()];
    let p3 = [w4.clone()];
    let p6 = [w2.clone(), under_w2.clone()];
    let expected = pages(&p3, &p6, &[]);
    let above = left_behind(&expected, "P3", &file, "w2").expect("w2 moved away");
    let unread = BTreeMap::from([("w9".to_string(), ("P3".to_string(), above))]);
    let is_right = |unread: &BTreeMap<_, _>, store: &Pages| {
        sorted(store) == sorted(&with_unread(&expected, unread, store).0)
    };
    let stays = pages(&[w4.clone(), w9.clone()], std::slice::from_ref(&w2), &[]);
    let cut = Line {
        words: vec!["w".into()],
        ..w9.clone()
    };
    for (store, right, what) in [
        (stays.clone(), true, "on the old page"),
        (expected.clone(), true, "below the moved line"),
        (pages(&p3, std::slice::from_ref(&w2), &[]), false, "missing"),
        (pages(&[w4.clone(), w9.clone()], &p6, &[]), false, "twice"),
        (
            pages(&p3, std::slice::from_ref(&w2), std::slice::from_ref(&w9)),
            false,
            "a third page",
        ),
        (
            pages(&[w4.clone(), cut], std::slice::from_ref(&w2), &[]),
            false,
            "cut",
        ),
        (
            pages(&[w4.clone(), line("w9", "w4")], &[w2], &[]),
            false,
            "below another",
        ),
    ] {
        assert_eq!(is_right(&unread, &store), right, "{what}");
    }
    assert_eq!(
        left_behind(&expected, "P3", &file, "w4"),
        None,
        "w4 never moved"
    );
    assert!(
        !is_right(&BTreeMap::new(), &stays),
        "nothing above it moved"
    );
}

#[test]
fn what_is_written_on_one_side_arrives_on_the_other() {
    eprintln!("{NOT_DRAWN}");
    for rounds in a_line_moves_in_a_locked_folder() {
        for kind in [StoreKind::Sql, StoreKind::Loro] {
            run(kind, &rounds).expect("each change that waits is told");
        }
    }
    for kind in [StoreKind::Sql, StoreKind::Loro] {
        run(kind, &two_files_wait_for_a_record()).expect("the user is told");
        run(kind, &a_page_comes_while_holon_starts()).expect("the edits arrive");
        run(kind, &a_quit_comes_before_the_feed_opens_again()).expect("the next start writes it");
    }
    for rounds in the_last_known_file_goes_beside_a_new_one() {
        for kind in [StoreKind::Sql, StoreKind::Loro] {
            run(kind, &rounds).expect("the last known file goes beside a new one");
        }
    }
    for rounds in a_line_saved_while_the_line_above_it_moves() {
        for kind in [StoreKind::Sql, StoreKind::Loro] {
            run(kind, &rounds).expect("a new line below a line that moves");
        }
    }
    let config = Config {
        cases: 8,
        // A case waits for the real clock.
        max_shrink_iters: 12,
        failure_persistence: None,
        ..Config::default()
    };
    let kind = prop_oneof![Just(StoreKind::Sql), Just(StoreKind::Loro)];
    TestRunner::new(config)
        .run(
            &(kind, prop::collection::vec(round(), 1..5)),
            |(kind, rounds)| run(kind, &rounds).map(drop),
        )
        .expect("drawn edits");
}

/// Drawn by the test above: an edit in a file directly after a stop and a
/// start, while no record can be saved.
fn no_record_can_be_saved_after_a_start() -> Vec<Round> {
    let round = |file, stop: Option<Vec<Edit>>, paste_first, unsaved| Round {
        away: None,
        file,
        store: vec![],
        stop,
        gone: None,
        locked: false,
        told: false,
        by_rename: true,
        paste_first,
        unsaved,
        early: false,
        feed_ends: false,
        busy: false,
        late: false,
    };
    vec![
        round(vec![Edit::Word(48, 38)], Some(vec![]), true, false),
        round(vec![Edit::Word(46, 19)], None, false, true),
        round(vec![], Some(vec![]), false, false),
    ]
}

#[test]
fn a_refused_record_after_a_start_is_told() {
    for kind in [StoreKind::Sql, StoreKind::Loro] {
        run(kind, &no_record_can_be_saved_after_a_start()).expect("the user is told");
    }
}

/// Example: the ends of the merge are few, and the property for one merge is in
/// the crate of the ports. Both sides change one word while the app is down.
#[test]
fn both_sides_change_one_word_and_the_text_of_the_file_is_told() {
    for (kind, file, store) in [
        (StoreKind::Sql, "one twoAA three", "one twoBB three"),
        (StoreKind::Sql, "one tXo three", "one three"),
        (StoreKind::Sql, "one three", "one tXo three"),
        (StoreKind::Sql, "one three", "one six three"),
        (StoreKind::Loro, "one tXo three", "one three"),
    ] {
        let rt = tokio::runtime::Runtime::new().expect("a runtime");
        rt.block_on(async {
            let (w, path) = both_change_one_line(kind, file, store, false).await;

            let end = Instant::now() + ARRIVES;
            loop {
                let told = format!("{:?}", w.app.told.current());
                let in_store = (w.rows().await).iter().any(|row| row.text == store);
                let shows = |path: &Path, line: &str| {
                    std::fs::read_to_string(path)
                        .is_ok_and(|text| text.lines().any(|l| l == format!("* {line}")))
                };
                let files = kept_files(&w);
                let copy = files.iter().find(|other| shows(other, file));
                let named = copy.is_some_and(|copy| {
                    let name = copy.file_name().and_then(|name| name.to_str());
                    told.contains("KeptCopy") && told.contains(name.expect("a name"))
                });
                if in_store && shows(&path, store) && named {
                    break;
                }
                assert!(
                    Instant::now() < end,
                    "file {file:?}, store {store:?}: in the store {in_store}, page {:?}, copy \
                     {copy:?} of {files:?}, told {told}",
                    std::fs::read_to_string(&path)
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
    }
}

fn files_below(folder: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(folder).expect("read the folder");
    let paths = entries.map(|entry| entry.expect("an entry").path());
    paths
        .flat_map(|path| {
            if path.is_dir() {
                files_below(&path)
            } else {
                vec![path]
            }
        })
        .collect()
}

/// The line "one two three" becomes `file` on the disk and `store` in Holon.
/// `runs`: Holon wants to write its text when the file changes. If not, both
/// changes come while the app is down.
async fn both_change_one_line(
    kind: StoreKind,
    file: &str,
    store: &str,
    runs: bool,
) -> (World, PathBuf) {
    let mut w = World::new(kind).await;
    let path = w.file("P");
    std::fs::write(&path, "* one two three\n").expect("write");
    w.expected = w.on_disk();
    w.arrives().await.expect("the page is in the store");
    if !runs {
        w.stop().await.expect("a stop");
    }
    let saves = w.stored.saves.clone();
    let hold = saves.hold.lock().await;
    let asked = saves.asked.load(Ordering::SeqCst);
    let rows = w.rows().await;
    let row = rows.iter().find(|row| row.text == "one two three");
    let id = row.expect("the line is in the store").id.to_string();
    let params = [("id", id.as_str()), ("field", "content"), ("value", store)];
    let params = params.map(|(k, v)| (k.into(), Value::from(v.to_string())));
    w.write("set_field", StorageEntity::from(params)).await;
    w.stored.settled().await.expect("the edit is in the store");
    let end = Instant::now() + ARRIVES;
    while runs && saves.asked.load(Ordering::SeqCst) == asked {
        assert!(Instant::now() < end, "Holon does not want to write");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let text = std::fs::read_to_string(&path).expect("read");
    assert!(text.contains("one two three"), "the write did not wait");
    std::fs::write(&path, text.replace("one two three", file)).expect("save");
    drop(hold);
    if !runs {
        w.app = start_app(&w.root(), &w.db, &w.stored).await;
    }
    (w, path)
}

impl World {
    /// The text that a person sees: the row of a Loro document has no blank at
    /// its ends.
    async fn typed_line(&self) -> Row {
        let rows = self.rows().await;
        let mut line = rows.into_iter().find(|row| !row.is_page).expect("one line");
        if let Some(tree) = &self.stored.tree {
            let block = tree.get_block(line.id.as_str()).await;
            line.text = block.expect("the line is in the document").content;
        }
        line
    }

    /// The operation of the SQL store cuts the blanks at the ends, so there the
    /// text goes into the row.
    async fn has_text(&self, line: &Row, text: &str) {
        if self.stored.projection.is_none() {
            let sql = format!("UPDATE {BLOCK_WRITE_TABLE} SET content = ? WHERE id = ?");
            let values = [text.to_string(), line.id.to_string()];
            let written = self.db.execute_values(&sql, values.map(Value::from).into());
            assert_eq!(written.await.expect("write the line"), 1);
            return;
        }
        let id = line.id.to_string();
        let params = [("id", id.as_str()), ("field", "content"), ("value", text)];
        let params = params.map(|(k, v)| (k.into(), Value::from(v.to_string())));
        self.write("set_field", StorageEntity::from(params)).await;
    }

    /// One org file, no kept copy and no notice of the file sync.
    fn has_only(&self, page: &str) -> Result<(), String> {
        let mut files = files_below(&self.root());
        files.retain(|file| {
            let kept = file
                .parent()
                .is_some_and(|dir| dir.ends_with(".holon/kept"));
            kept || file.extension().is_some_and(|ext| ext == "org")
        });
        let told = self.app.told.current();
        let told = told.iter().map(|c| &c.reason);
        let told = Vec::from_iter(told.filter(|c| matches!(c, ConditionKind::FileSync(_))));
        (files == [self.file(page)] && told.is_empty())
            .then_some(())
            .ok_or_else(|| format!("files {files:?}, notices {told:?}"))
    }

    async fn type_at_end(&self, typed: &str) {
        let line = self.typed_line().await;
        if self.stored.projection.is_none() {
            let text = format!("{}{typed}", line.text);
            return self.has_text(&line, &text).await;
        }
        let end = i64::try_from(line.text.chars().count()).expect("a short line");
        let at_end = StorageEntity::from([
            ("id".into(), line.id.to_string().into()),
            ("pos".into(), end.into()),
            ("text".into(), typed.into()),
        ]);
        self.write("insert_text", at_end).await;
    }

    /// The one file has the words with the blanks between them, the page has
    /// what was typed, nobody is told, and no second write follows.
    async fn pauses(&mut self, typed: &str) -> Result<(), TestCaseError> {
        self.stored
            .settled()
            .await
            .expect("the text is in the database");
        self.arrives().await?;
        let (page, _) = self.expected.first_key_value().expect("one page");
        let saved = |world: &Self| {
            let file = std::fs::metadata(world.file(page)).expect("the file is there");
            file.modified().expect("a time")
        };
        let before = saved(self);
        tokio::time::sleep(Duration::from_secs(2)).await;
        let line = self.typed_line().await;
        prop_assert_eq!(&line.text, typed);
        prop_assert_eq!(saved(self), before, "a write at rest after {:?}", typed);
        let text = std::fs::read_to_string(self.file(page)).expect("read");
        let written = Vec::from_iter(text.lines().filter(|line| line.starts_with('*')));
        prop_assert_eq!(written, [format!("* {}", typed.trim())]);
        let only = self.has_only(page);
        prop_assert!(only.is_ok(), "after {:?}: {:?}", typed, only);
        Ok(())
    }

    async fn types_word_by_word(&mut self) -> Result<(), TestCaseError> {
        self.edit_store(&[Edit::NewPage]).await;
        self.arrives().await?;
        let mut typed = self.expected.values().next().expect("one page")[0].words[0].clone();
        for blank in [" ", "\t", "  "] {
            self.type_at_end(blank).await;
            typed.push_str(blank);
            self.pauses(&typed).await?;
            let word = self.name('w');
            self.type_at_end(&word).await;
            typed.push_str(&word);
            let lines = self.expected.values_mut().next().expect("one page");
            lines[0].words.push(word);
            self.pauses(&typed).await?;
        }
        self.type_at_end(" ").await;
        typed.push(' ');
        self.pauses(&typed).await?;
        self.stop().await?;
        self.app = start_app(&self.root(), &self.db, &self.stored).await;
        self.pauses(&typed).await?;
        self.stop().await
    }
}

/// No drawn case: which texts are a loss is drawn at the format, and each pause
/// here waits for the real clock.
fn types_word_by_word(kind: StoreKind) {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    rt.block_on(async { World::new(kind).await.types_word_by_word().await })
        .expect("ordinary typing");
}

#[test]
fn a_pause_after_a_space_is_told_to_nobody_with_sql() {
    types_word_by_word(StoreKind::Sql);
}

#[test]
fn a_pause_after_a_space_is_told_to_nobody_with_loro() {
    types_word_by_word(StoreKind::Loro);
}

/// The text stays in Holon over a restart, and another program then changes
/// its first word in the file.
async fn blanks_stay(kind: StoreKind, text: &str) -> Result<(), String> {
    let mut w = World::new(kind).await;
    let path = w.file("P");
    std::fs::write(&path, "* old\n").expect("write");
    w.expected = w.on_disk();
    w.arrives().await.expect("the page is in the store");
    let line = w.typed_line().await;
    w.has_text(&line, text).await;
    let word = text.split_whitespace().next().expect("a word");
    let has_word = |word: &str| {
        let file = std::fs::read_to_string(&path).expect("read");
        file.lines()
            .any(|line| line.starts_with(&format!("* {word}")))
    };
    let end = Instant::now() + ARRIVES;
    while !has_word(word) {
        if Instant::now() > end {
            return Err(format!("not written: {:?}", w.has_only("P")));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for at in ["at rest", "after a restart"] {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let file = std::fs::read_to_string(&path).expect("read");
        let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
        let all = lines.all(|line| file.lines().any(|l| l.trim_start_matches("* ") == line));
        let holon = w.typed_line().await.text;
        if holon != text || !all {
            return Err(format!("{at}: Holon has {holon:?}, the file {file:?}"));
        }
        w.has_only("P").map_err(|e| format!("{at}: {e}"))?;
        if at == "at rest" {
            w.stop().await.expect("a stop");
            w.app = start_app(&w.root(), &w.db, &w.stored).await;
        }
    }
    let file = std::fs::read_to_string(&path).expect("read");
    let edited = format!("{word}X");
    std::fs::write(&path, file.replacen(word, &edited, 1)).expect("save");
    tokio::time::sleep(Duration::from_secs(5)).await;
    let holon = w.typed_line().await.text;
    let meant = text.replacen(word, &edited, 1);
    if !holon.split_whitespace().eq(meant.split_whitespace()) || !has_word(&edited) {
        return Err(format!("after the edit of the file: Holon has {holon:?}"));
    }
    (w.has_only("P")).map_err(|e| format!("after the edit of the file, {holon:?}: {e}"))?;
    w.stop().await.expect("a stop");
    Ok(())
}

/// No drawn case, as in [`types_word_by_word`].
#[test]
fn a_text_with_blanks_at_its_ends_stays_over_a_restart_and_an_edit_of_the_file() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    let mut wrong = Vec::new();
    for kind in [StoreKind::Sql, StoreKind::Loro] {
        let texts = [
            "no blank",
            "trailing space ",
            "  leading spaces",
            "\ttab first",
            "Shopping\n\ntrailing blank line",
            "Shopping\nlast line\n",
        ];
        let ends = texts.map(|text| async move { (text, blanks_stay(kind, text).await) });
        for (text, end) in rt.block_on(futures::future::join_all(ends)) {
            if let Err(e) = end {
                wrong.push(format!("{kind:?} {text:?}: {e}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Example: the opposite end of the merge above. Each side changes another
/// word, so both changes stay. A start cannot know that its record is the last
/// one, so it can keep the text of the file; a running Holon keeps nothing.
fn different_words_both_stay(kind: StoreKind, runs: bool) {
    let (file, store, both) = ("oneA two three", "one two threeB", "oneA two threeB");
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    rt.block_on(async {
        let (w, path) = both_change_one_line(kind, file, store, runs).await;
        let rests = tokio::time::timeout(ARRIVES, w.app.handle.wait_at_rest()).await;
        rests.expect("it comes to rest").expect("the loop runs");
        let rows = w.rows().await.into_iter().filter(|row| !row.is_page);
        let in_store = Vec::from_iter(rows.map(|row| row.text));
        let text = std::fs::read_to_string(&path).expect("read");
        let on_page = Vec::from_iter(text.lines().filter_map(|line| line.strip_prefix("* ")));
        let copies = kept_files(&w);
        let kept = kept(&w);
        let told = w.app.told.current();
        let all = format!(
            "{kind:?}, runs {runs}: store {in_store:?}, page {on_page:?}, kept {kept:?}, told {told:?}"
        );
        assert!(in_store == [both] && on_page == [both], "{all}");
        assert!(!runs || kept.is_empty(), "{all}");
        assert_eq!(told.len(), copies.len(), "{all}");
        for copy in &copies {
            let name = copy.file_name().and_then(|name| name.to_str());
            assert!(format!("{told:?}").contains(name.expect("a name")), "{all}");
        }
    });
}

#[test]
fn both_sides_change_different_words_while_closed_sql() {
    different_words_both_stay(StoreKind::Sql, false);
}

#[test]
fn both_sides_change_different_words_while_closed_loro() {
    different_words_both_stay(StoreKind::Loro, false);
}

#[test]
fn both_sides_change_different_words_while_holon_runs_sql() {
    different_words_both_stay(StoreKind::Sql, true);
}

#[test]
fn both_sides_change_different_words_while_holon_runs_loro() {
    different_words_both_stay(StoreKind::Loro, true);
}

fn kept_files(world: &World) -> Vec<PathBuf> {
    let kept = world.root().join(".holon/kept");
    let mut copies = files_below(&world.root());
    copies.retain(|file| file.starts_with(&kept));
    copies
}

fn kept(world: &World) -> Vec<String> {
    let copies = kept_files(world);
    let texts = copies
        .iter()
        .map(|copy| std::fs::read_to_string(copy).expect("read"));
    texts.collect()
}

/// Two pages with files; page 0 has two lines.
async fn two_pages(kind: StoreKind) -> World {
    let mut world = World::new(kind).await;
    let edits = [Edit::NewPage, Edit::NewPage, Edit::NewLine(0)];
    world.edit_store(&edits).await;
    world.arrives().await.expect("the pages get their files");
    world
}

#[derive(Debug, Clone, Copy)]
enum Act {
    Word,
    NewLine,
    NewPage,
    Rename,
}

impl World {
    async fn acts(&mut self, act: Act) {
        match act {
            Act::Word => self.edit_store(&[Edit::Word(0, 0)]).await,
            Act::NewLine => self.edit_store(&[Edit::NewLine(0)]).await,
            Act::NewPage => self.edit_store(&[Edit::NewPage]).await,
            Act::Rename => {
                let (page, new) = (self.expected.keys().next().cloned(), self.name('P'));
                let page = page.expect("a page");
                let rows = self.rows().await;
                let row = rows.iter().find(|row| row.is_page && row.text == page);
                let id = row.expect("the page is in the store").id.to_string();
                let params = [("id", id.as_str()), ("field", "content"), ("value", &new)];
                let params = params.map(|(k, v)| (k.into(), Value::from(v.to_string())));
                self.write("set_field", StorageEntity::from(params)).await;
                let lines = self.expected.remove(&page).expect("the page");
                self.expected.insert(new, lines);
            }
        }
    }
}

/// All cases: each act of a person and a quit at once.
#[test]
fn an_act_and_a_quit_at_once_lose_nothing() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    for kind in [StoreKind::Sql, StoreKind::Loro] {
        for act in [Act::NewPage, Act::NewLine, Act::Word, Act::Rename] {
            rt.block_on(async {
                let mut world = two_pages(kind).await;
                world.acts(act).await;
                let begin = Instant::now();
                world.stop().await.expect("a quit");
                let took = begin.elapsed();
                let there = sorted(&world.on_disk()) == sorted(&world.expected);
                eprintln!("== {kind:?} {act:?}: quit {took:?}, in the file at once: {there}");
                assert!(took < BUDGET / 4, "{kind:?} {act:?}: {took:?}");
                world.app = start_app(&world.root(), &world.db, &world.stored).await;
                let came = world.arrives().await;
                came.unwrap_or_else(|e| panic!("{kind:?} {act:?}: {e}"));
                assert_eq!(kept(&world), Vec::<String>::new(), "{kind:?} {act:?}");
                world.stop().await.expect("the last loop stops");
            });
        }
    }
}

/// Only the time of a quit, so there is nothing to draw. The second quit comes
/// after a start in the folder that is still locked.
#[test]
fn a_locked_folder_does_not_hold_a_quit() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    for kind in [StoreKind::Sql, StoreKind::Loro] {
        rt.block_on(async {
            let mut world = two_pages(kind).await;
            world.set_locked(true);
            world.acts(Act::Word).await;
            let mut slow = Vec::new();
            for quit in ["at once", "after a start"] {
                if quit == "after a start" {
                    world.app = start_app(&world.root(), &world.db, &world.stored).await;
                    world
                        .each_lacking_page_is_told()
                        .await
                        .expect("the user is told");
                }
                let begin = Instant::now();
                let stopped = world.try_stop(BUDGET).await.expect("the feed is heard");
                let took = begin.elapsed();
                eprintln!("== {kind:?}, locked, quit {quit}: {took:?}, {stopped:?}");
                if took > BUDGET / 4 {
                    slow.push((quit, took));
                }
            }
            world.set_locked(false);
            assert!(slow.is_empty(), "{kind:?}: {slow:?}");
            world.app = start_app(&world.root(), &world.db, &world.stored).await;
            world.arrives().await.expect("the text is in the file");
            world.stop().await.expect("the last loop stops");
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    /// The disk does not answer until the quit ended.
    Quit,
    /// The disk answers again when the quit has begun.
    QuitThenLooks,
    /// The loop goes away without a quit.
    Kill,
}

/// `closed`: page 0 also changed in its file while Holon was closed.
async fn ends_before_the_first_look(kind: StoreKind, act: Act, closed: bool, end: End) {
    let case = format!("{kind:?}, {act:?}, closed {closed}, {end:?}");
    let mut world = two_pages(kind).await;
    world.stop().await.expect("the first loop stops");
    if closed {
        world.edit_files(&[Edit::Word(0, 1)], &first_page(false)[0]);
    }
    let before = world.on_disk();
    let saves = world.stored.saves.clone();
    let looks = saves.looks.lock().await;
    world.app = start_app(&world.root(), &world.db, &world.stored).await;
    world.acts(act).await;
    world.stored.settled().await.expect("the edit is stored");
    let app = &world.app;
    let quit = match end {
        End::Quit => {
            let begin = Instant::now();
            let quit = app.handle.stop(SHORT).await;
            let took = begin.elapsed();
            assert!(took < SHORT * 2, "{case}: the disk hangs, and {took:?}");
            app.shutdown.shutdown(BUDGET).await.expect("it ends");
            drop(looks);
            Some(quit)
        }
        End::QuitThenLooks => {
            let quit = app.handle.stop(BUDGET);
            let answers = async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                drop(looks);
            };
            let (quit, ()) = tokio::join!(quit, answers);
            app.shutdown.shutdown(BUDGET).await.expect("it ends");
            Some(quit)
        }
        End::Kill => {
            app.shutdown.shutdown(BUDGET).await.expect("it ends");
            drop(looks);
            None
        }
    };
    let next_start_writes = world.on_disk() == before;
    assert!(
        next_start_writes || end == End::QuitThenLooks,
        "{case}: {quit:?}"
    );
    world.app = start_app(&world.root(), &world.db, &world.stored).await;
    let came = world.arrives().await;
    came.unwrap_or_else(|e| panic!("{case}: {e}\nkept {:?}", kept(&world)));
    if !closed {
        assert_eq!(kept(&world), Vec::<String>::new(), "{case}");
    }
    world.stop().await.expect("the last loop stops");
}

fn each_end_before_the_first_look(kind: StoreKind) {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    for end in [End::Quit, End::QuitThenLooks, End::Kill] {
        for (act, closed) in [
            (Act::Word, false),
            (Act::Word, true),
            (Act::NewPage, false),
            (Act::NewLine, false),
            (Act::Rename, false),
        ] {
            rt.block_on(ends_before_the_first_look(kind, act, closed, end));
        }
    }
}

/// Forced orders of the loop and the disk, so there is nothing to draw.
#[test]
fn an_edit_before_the_first_look_arrives_after_the_next_start_sql() {
    each_end_before_the_first_look(StoreKind::Sql);
}

#[test]
fn an_edit_before_the_first_look_arrives_after_the_next_start_loro() {
    each_end_before_the_first_look(StoreKind::Loro);
}

/// `more`: Holon holds a word that the file did not get yet.
async fn a_file_goes(kind: StoreKind, more: bool) {
    let mut world = two_pages(kind).await;
    let page = world.on_disk().keys().next().expect("a page").clone();
    let word = format!("w{}", world.next + 1);
    let saves = world.stored.saves.clone();
    let hold = saves.hold.lock().await;
    if more {
        let asked = saves.asked.load(Ordering::SeqCst);
        world.edit_store(&[Edit::Word(0, 0)]).await;
        let end = Instant::now() + ARRIVES;
        while saves.asked.load(Ordering::SeqCst) == asked {
            assert!(Instant::now() < end, "Holon does not want to write");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    std::fs::remove_file(world.file(&page)).expect("the file goes");
    drop(hold);
    if !more {
        world.expected.remove(&page);
        world.arrives().await.expect("the page goes too");
        let told = world.app.told.current();
        assert!(kept(&world).is_empty() && told.is_empty(), "{told:?}");
        return;
    }
    let end = Instant::now() + ARRIVES;
    loop {
        let (disk, store) = (world.on_disk(), world.in_store().await);
        let (copies, told) = (kept(&world), world.app.told.current());
        let lines = store.get(&page);
        let holds = lines.is_some_and(|l| l.iter().any(|line| line.words.contains(&word)));
        if holds && !disk.contains_key(&page) && world.tells(FileSyncKind::NoFile) {
            assert!(copies.is_empty(), "{copies:?}");
            return;
        }
        assert!(
            Instant::now() < end,
            "{kind:?}, {word:?}: disk {disk:?}, store {store:?}, kept {copies:?}, told {told:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The file of a page is moved out of the vault so long after the start, and
/// nothing else happens. `was_back`: it went once before and came back.
async fn a_file_is_moved_out(quiet: Duration, was_back: bool) -> Result<(), String> {
    let mut world = two_pages(StoreKind::Sql).await;
    let page = world.on_disk().keys().next().expect("a page").clone();
    let (path, aside) = (world.file(&page), world.aside.path().join("away.org"));
    tokio::time::sleep(quiet).await;
    if was_back {
        std::fs::rename(&path, &aside).expect("the file goes");
        std::fs::rename(&aside, &path).expect("the file comes back");
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    std::fs::rename(&path, &aside).expect("the file goes");
    world.expected.remove(&page);
    let told = tokio::time::timeout(Duration::from_secs(20), world.arrives()).await;
    let arrived = matches!(told, Ok(Ok(())));
    if arrived {
        Ok(())
    } else {
        Err(format!("a file went after {quiet:?}, was back: {was_back}"))
    }
}

/// No property test: the time after the start is the only input.
#[test]
fn a_file_moved_out_of_the_vault_takes_its_page_along() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    let cases = [0, 2, 10, 30]
        .map(|quiet| [(quiet, false), (quiet, true)])
        .concat();
    let untold: Vec<_> =
        rt.block_on(futures::future::join_all(cases.into_iter().map(
            |(quiet, was_back)| a_file_is_moved_out(Duration::from_secs(quiet), was_back),
        )));
    let untold: Vec<_> = untold.into_iter().filter_map(Result::err).collect();
    assert!(untold.is_empty(), "nobody was told: {untold:#?}");
}

/// Waits until Holon has all of `texts`, or none of them. `Err`: those it has
/// after 20 s.
async fn holon_has(world: &World, texts: &[&str], all: bool) -> Result<(), Vec<String>> {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let rows = world.rows().await.into_iter().map(|row| row.text);
        let has: BTreeSet<String> = rows.filter(|text| texts.contains(&text.as_str())).collect();
        let reached = has.len() == if all { texts.len() } else { 0 };
        if reached && world.app.handle.wait_at_rest().now_or_never_ok() {
            return Ok(());
        }
        if Instant::now() > end {
            return Err(has.into_iter().collect());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// As [`a_file_is_moved_out`], with a folder of two pages. Two other pages stay
/// in the vault.
async fn a_folder_is_moved_out(quiet: Duration, was_back: bool) -> Result<(), String> {
    let texts = ["Inner1", "Inner2", "inside1", "inside2"];
    let world = two_pages(StoreKind::Sql).await;
    let (folder, aside) = (world.root().join("Pages"), world.aside.path().join("Pages"));
    std::fs::create_dir(&aside).expect("make the folder");
    std::fs::write(aside.join("Inner1.org"), "* inside1\n").expect("write a page");
    std::fs::write(aside.join("Inner2.org"), "* inside2\n").expect("write a page");
    std::fs::rename(&aside, &folder).expect("the folder comes");
    let came = holon_has(&world, &texts, true).await;
    came.map_err(|has| format!("the folder came, and Holon has only {has:?}"))?;
    tokio::time::sleep(quiet).await;
    if was_back {
        std::fs::rename(&folder, &aside).expect("the folder goes");
        std::fs::rename(&aside, &folder).expect("the folder comes back");
        tokio::time::sleep(Duration::from_secs(2)).await;
        let back = holon_has(&world, &texts, true).await;
        back.map_err(|has| format!("the folder is back, and Holon has only {has:?}"))?;
    }
    std::fs::rename(&folder, &aside).expect("the folder goes");
    let gone = holon_has(&world, &texts, false).await;
    gone.map_err(|has| {
        let told = world.app.told.current();
        format!(
            "a folder went after {quiet:?}, was back: {was_back}, Holon has {has:?}, told {told:?}"
        )
    })
}

/// No property test: the time after the start is the only input.
#[test]
fn a_folder_moved_out_of_the_vault_takes_its_pages_along() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    let cases = [0, 2, 10, 30]
        .map(|quiet| [(quiet, false), (quiet, true)])
        .concat();
    let untold: Vec<_> =
        rt.block_on(futures::future::join_all(cases.into_iter().map(
            |(quiet, was_back)| a_folder_is_moved_out(Duration::from_secs(quiet), was_back),
        )));
    let untold: Vec<_> = untold.into_iter().filter_map(Result::err).collect();
    assert!(untold.is_empty(), "{untold:#?}");
}

/// The save is held so that Holon holds more than the file for sure.
#[test]
fn a_deleted_file_is_asked_about_only_when_holon_held_more() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    for kind in [StoreKind::Sql, StoreKind::Loro] {
        for more in [false, true] {
            rt.block_on(a_file_goes(kind, more));
        }
    }
}

/// Two pages, and the first loses its mark. Then lines are written on each
/// side, one after the other, also while Holon is closed. At the end its file
/// is deleted while Holon runs, comes back, and is deleted while it is closed.
fn a_top_page_loses_its_mark(list: bool) -> Vec<Round> {
    let round = |file, store| Round {
        file,
        store,
        ..Round::default()
    };
    let unmark = || round(vec![], vec![Edit::Unmark(0, list)]);
    vec![
        round(vec![], vec![Edit::NewPage, Edit::NewPage, Edit::NewLine(0)]),
        unmark(),
        round(vec![], vec![Edit::Word(0, 0), Edit::NewLine(0)]),
        round(vec![Edit::NewLine(0)], vec![]),
        unmark(),
        Round {
            stop: Some(vec![Edit::Word(0, 0)]),
            ..round(vec![], vec![Edit::Word(0, 1)])
        },
        unmark(),
        Round {
            away: Some((0, true)),
            ..round(vec![], vec![])
        },
        unmark(),
        Round {
            stop: Some(vec![]),
            gone: Some(0),
            ..round(vec![], vec![])
        },
    ]
}

/// Assures that a page at the top still syncs with its own file after its page
/// mark went.
fn a_page_without_its_mark_keeps_its_file(kind: StoreKind) {
    eprintln!("{NOT_DRAWN}");
    for list in [true, false] {
        run(kind, &a_top_page_loses_its_mark(list)).expect("the file is still its own");
    }
}

#[test]
fn a_page_without_its_mark_keeps_its_file_sql() {
    a_page_without_its_mark_keeps_its_file(StoreKind::Sql);
}

#[test]
fn a_page_without_its_mark_keeps_its_file_loro() {
    a_page_without_its_mark_keeps_its_file(StoreKind::Loro);
}

/// The first word of each headline of the vault, with the files that show it.
fn shown_in(root: &Path) -> BTreeMap<String, Vec<String>> {
    let mut shown: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for path in files_below(root) {
        let name = path.strip_prefix(root).expect("in the vault");
        if name.starts_with(".holon") || path.extension().is_none_or(|ext| ext != "org") {
            continue;
        }
        // An exchange can take the name away for a moment.
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for (_, title) in text.lines().filter_map(headline) {
            let files = shown.entry(words(title)[0].clone()).or_default();
            files.push(name.display().to_string());
        }
    }
    shown
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum TopMove {
    /// A page that lost its mark goes below the other page.
    Down,
    /// As `Down`, and then it goes back to the top.
    DownAndUp,
    /// A line, with the one below it, goes from its page to the top.
    Up,
    /// As `Up`, and then it goes back to its page.
    UpAndDown,
    /// An agent makes a line at the top.
    New,
}

#[derive(Debug, Clone, Copy)]
struct TopCase {
    /// As in [`Edit::Unmark`].
    list: bool,
    /// Holon comes to rest after each edit, not only after the last one.
    rests: bool,
    /// The last edit is directly followed by a stop and a start.
    stop: bool,
    /// The page that loses its mark has a page below it, and `list` holds:
    /// `remove_tag` can refuse such a page.
    sub: bool,
}

fn top_case() -> impl Strategy<Value = TopCase> {
    any::<(bool, bool, bool)>().prop_map(|(list, rests, stop)| TopCase {
        list,
        rests,
        stop,
        sub: false,
    })
}

/// The loop stays at rest, and not only between two of its steps.
async fn stays_at_rest(world: &World) -> Result<(), TestCaseError> {
    let settled = world.stored.settled().await;
    settled.expect("the edits are in the database");
    world.hear().await?;
    let end = Instant::now() + ARRIVES;
    let mut since = Instant::now();
    while since.elapsed() < HELD {
        if !world.app.handle.wait_at_rest().now_or_never_ok() {
            since = Instant::now();
        }
        let state = world.app.handle.state().borrow().clone();
        prop_assert!(Instant::now() < end, "no rest: {state:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

async fn held_row(world: &World, name: &str) -> Row {
    let settled = world.stored.settled().await;
    settled.expect("the edit before is in the database");
    let rows = world.rows().await;
    let row = rows.into_iter().find(|row| words(&row.text)[0] == name);
    row.expect("Holon has it")
}

/// Below `page` comes the page "sub" with the line "deep".
async fn page_below(world: &World, page: &str) -> Result<(), TestCaseError> {
    let above = held_row(world, page).await.id;
    let mut sub = Block::new_text(EntityUri::block("sub"), above, "sub");
    sub.set_page(true);
    let below = Block::new_text(EntityUri::block("deep"), sub.id.clone(), "deep");
    world.create(sub, None).await;
    world.create(below, None).await;
    stays_at_rest(world).await
}

async fn top_moves(kind: StoreKind, how: TopMove, case: TopCase) -> Result<(), TestCaseError> {
    let mut world = two_pages(kind).await;
    world.edit_store(&[Edit::Below(0, 0)]).await;
    world.arrives().await?;
    let there = world.on_disk();
    let mut names = there.keys().cloned();
    let (page, other) = (names.next().expect("a page"), names.next().expect("two"));
    let section = there[&page][0].words[0].clone();
    let below = there[&page].iter().find(|line| line.under == section);
    let below = below.expect("a line below it").words[0].clone();
    let mut lines: BTreeSet<String> = (there.values().flatten())
        .map(|line| line.words[0].clone())
        .collect();
    if case.sub {
        page_below(&world, &page).await?;
        lines.insert("deep".into());
    }
    let goes_out = |line: &String| *line == section || *line == below;
    let stay: BTreeSet<String> = match how {
        TopMove::Up | TopMove::UpAndDown => {
            lines.iter().filter(|l| !goes_out(l)).cloned().collect()
        }
        _ => lines.clone(),
    };
    *world.stored.saves.shown.lock().unwrap() = Some((world.root(), stay.clone()));
    let top = EntityUri::no_parent();
    let first = |name: &str| Block::new_text(EntityUri::block(name), top.clone(), name);
    let mut moves: Vec<(&String, EntityUri)> = Vec::new();
    let (page_id, other_id) = (
        held_row(&world, &page).await.id,
        held_row(&world, &other).await.id,
    );
    match how {
        TopMove::Down => moves.push((&page, other_id)),
        TopMove::DownAndUp => moves.extend([(&page, other_id), (&page, top.clone())]),
        TopMove::Up => moves.push((&section, top.clone())),
        TopMove::UpAndDown => moves.extend([(&section, top.clone()), (&section, page_id)]),
        TopMove::New => {
            world.create(first("top"), None).await;
            let id = held_row(&world, "top").await.id;
            let child = Block::new_text(EntityUri::block("child"), id, "child");
            world.create(child, None).await;
            world
                .type_word(&held_row(&world, "child").await, "more")
                .await;
        }
    }
    if matches!(how, TopMove::Down | TopMove::DownAndUp) {
        world
            .unmark(&held_row(&world, &page).await, case.list)
            .await;
    }
    for (name, parent) in &moves {
        if case.rests {
            stays_at_rest(&world).await?;
        }
        world
            .place(&held_row(&world, name).await, parent, None)
            .await;
    }
    let settled = world.stored.settled().await;
    settled.expect("the moves are in the database");
    if case.stop {
        world.stop().await?;
        world.app = start_app(&world.root(), &world.db, &world.stored).await;
    }
    stays_at_rest(&world).await?;
    let mut wrong = top_faults(&world, how, &lines, &stay, (&page, &other), "moved").await;

    let line = held_row(&world, &there[&other][0].words[0]).await;
    world.type_word(&line, "typed").await;
    stays_at_rest(&world).await?;
    let file = world.file(&other);
    let text = std::fs::read_to_string(&file).expect("the file of the other page");
    if !text.contains(" typed") {
        wrong.push("the typed word is not in the file".into());
    }
    std::fs::write(&file, format!("{text}* saved\n")).expect("a program writes");
    let end = Instant::now() + ARRIVES;
    while !world.rows().await.iter().any(|row| row.text == "saved") {
        prop_assert!(Instant::now() < end, "the saved line does not come");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    stays_at_rest(&world).await?;
    world.stop().await?;
    world.app = start_app(&world.root(), &world.db, &world.stored).await;
    stays_at_rest(&world).await?;
    wrong.extend(top_faults(&world, how, &lines, &stay, (&page, &other), "end").await);
    let not_shown = world.stored.saves.not_shown.lock().unwrap().clone();
    wrong.extend(not_shown.iter().map(|what| format!("in no file: {what}")));
    world.stop().await?;
    prop_assert!(wrong.is_empty(), "{kind:?} {how:?} {case:?}: {wrong:#?}");
    Ok(())
}

/// What is not as wanted. `stay`: the lines that a file must show.
async fn top_faults(
    world: &World,
    how: TopMove,
    lines: &BTreeSet<String>,
    stay: &BTreeSet<String>,
    (page, other): (&String, &String),
    stage: &str,
) -> Vec<String> {
    let rows = world.rows().await;
    let shown = shown_in(&world.root());
    let files: BTreeSet<String> = (files_below(&world.root()).iter())
        .map(|path| path.strip_prefix(world.root()).expect("in the vault"))
        .filter(|name| !name.starts_with(".holon"))
        .map(|name| name.display().to_string())
        .filter(|name| name != "sub.org" && !name.ends_with("/sub.org"))
        .collect();
    let told = world.app.told.current();
    eprintln!("TOP {how:?} {stage}: files {files:?}, shown {shown:?}, told {told:?}");
    let mut wrong = Vec::new();
    for line in lines {
        let of = rows.iter().filter(|row| words(&row.text)[0] == *line);
        let (held, files) = (of.count(), shown.get(line).map_or(0, Vec::len));
        let least = usize::from(stay.contains(line) && how != TopMove::DownAndUp);
        let back = usize::from(how == TopMove::UpAndDown);
        if held != 1 || files > 1 || files < least.max(back) {
            wrong.push(format!(
                "{stage}: {line} is {held} times in Holon, in the files {:?}",
                shown.get(line)
            ));
        }
    }
    let own = |page: &str| format!("{page}.org");
    let wanted: &[BTreeSet<String>] = &match how {
        TopMove::Down => vec![BTreeSet::from([own(other)])],
        TopMove::DownAndUp => vec![
            BTreeSet::from([own(other)]),
            BTreeSet::from([own(page), own(other)]),
        ],
        _ => vec![BTreeSet::from([own(page), own(other)])],
    };
    if !wanted.contains(&files) {
        wrong.push(format!("{stage}: the vault has the files {files:?}"));
    }
    let new = |name: &str| shown.contains_key(name);
    if how == TopMove::New && (new("top") || new("child")) {
        wrong.push(format!("{stage}: the line at the top is in a file"));
    }
    wrong
}

/// Assures that lines which go to the top or leave it stand once, and that no
/// file goes before another one shows its lines.
fn a_top_move(kind: StoreKind, how: TopMove) {
    let run = |case| {
        let rt = tokio::runtime::Runtime::new().expect("a runtime");
        rt.block_on(top_moves(kind, how, case))
    };
    let slowly = TopCase {
        list: true,
        rests: true,
        stop: false,
        sub: false,
    };
    run(slowly).expect("a move with a rest after each edit");
    if matches!(how, TopMove::Down | TopMove::DownAndUp) {
        run(TopCase {
            sub: true,
            ..slowly
        })
        .expect("a move with a page below it");
    }
    let config = Config {
        cases: 1,
        max_shrink_iters: 0,
        failure_persistence: None,
        ..Config::default()
    };
    TestRunner::new(config)
        .run(&top_case(), run)
        .expect("a drawn move");
}

macro_rules! top_moves {
    ($($name:ident $how:ident),* $(,)?) => {
        mod top_moves_sql {
            $(#[test] fn $name() { super::a_top_move(super::StoreKind::Sql, super::TopMove::$how); })*
        }
        mod top_moves_loro {
            $(#[test] fn $name() { super::a_top_move(super::StoreKind::Loro, super::TopMove::$how); })*
        }
    };
}

top_moves! {
    a_page_without_its_mark_goes_below_another_page Down,
    a_page_without_its_mark_goes_down_and_up DownAndUp,
    a_section_goes_to_the_top Up,
    a_section_goes_to_the_top_and_back UpAndDown,
    a_new_line_at_the_top_gets_no_file New,
}

/// The files of the vault with their texts, and what the user is told.
fn print_vault(world: &World, stage: &str) {
    for path in files_below(&world.root()) {
        let name = path.strip_prefix(world.root()).expect("in the vault");
        if !name.starts_with(".holon/bases") && path.extension().is_some_and(|ext| ext == "org") {
            let text = std::fs::read_to_string(&path).expect("a text");
            eprintln!("BOTH {stage}: {} {text:?}", name.display());
        }
    }
    eprintln!("BOTH {stage}: told {:?}", world.app.told.current());
}

/// A page and the page below it both lose their marks, and a line of the lower
/// one is typed. Then an editor saves the file of the upper one from a text
/// that never showed the lower one.
async fn both_lose_their_marks(
    kind: StoreKind,
    upper_first: bool,
    (list, rests): (bool, bool),
) -> Result<(), TestCaseError> {
    let mut world = two_pages(kind).await;
    let page = world.on_disk().keys().next().expect("a page").clone();
    page_below(&world, &page).await?;
    let order = if upper_first {
        [page.as_str(), "sub"]
    } else {
        ["sub", page.as_str()]
    };
    for name in order {
        // `remove_tag` can refuse a page that has a page below it.
        let whole = list || upper_first && name == page;
        world.unmark(&held_row(&world, name).await, whole).await;
        if rests {
            stays_at_rest(&world).await?;
        }
    }
    let line = held_row(&world, "deep").await;
    world.type_word(&line, "typed").await;
    stays_at_rest(&world).await?;
    print_vault(&world, "typed");
    let mut wrong = Vec::new();
    let mut judge = |world: &World, rows: &[Row], stage: &str| {
        let held = rows.iter().filter(|row| row.text == "deep typed").count();
        let files = shown_in(&world.root()).remove("deep").unwrap_or_default();
        let told = world.app.told.current().len();
        eprintln!("BOTH {stage}: deep is {held} times in Holon, in {files:?}, {told} notices");
        if stage != "typed" && !upper_first {
            // The lower one is a line of the page above it, so the save deletes
            // it.
            if held != files.len() || rests && held != 0 {
                wrong.push(format!("{stage}: Holon and the files do not agree"));
            }
            return;
        }
        if held != 1 && told == 0 {
            wrong.push(format!(
                "{stage}: the line went from Holon without a notice"
            ));
        }
        if held == 1 && files.is_empty() {
            wrong.push(format!("{stage}: no file shows the line"));
        }
    };
    judge(&world, &world.rows().await, "typed");

    let file = world.file(&page);
    let text = std::fs::read_to_string(&file).expect("the file of the page");
    let mut text: Vec<String> = text.lines().map(str::to_string).collect();
    if text
        .iter()
        .filter_map(|l| headline(l))
        .any(|(_, title)| title == "sub")
    {
        text.drain(section(&text, "sub"));
    }
    text.push("* saved".into());
    world.save(&page, &text, false);
    let end = Instant::now() + ARRIVES;
    while !world.rows().await.iter().any(|row| row.text == "saved") {
        prop_assert!(Instant::now() < end, "the saved line does not come");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    stays_at_rest(&world).await?;
    print_vault(&world, "saved");
    judge(&world, &world.rows().await, "saved");
    world.stop().await?;
    world.app = start_app(&world.root(), &world.db, &world.stored).await;
    stays_at_rest(&world).await?;
    print_vault(&world, "started again");
    judge(&world, &world.rows().await, "started again");
    world.stop().await?;
    prop_assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// Assures that no line of two pages without marks, one below the other, goes
/// without a notice, but for a line that the save of its own file deletes.
fn each_both_lose_their_marks(kind: StoreKind, upper_first: bool) {
    let config = Config {
        cases: 1,
        max_shrink_iters: 0,
        failure_persistence: None,
        ..Config::default()
    };
    let run = |how| {
        eprintln!("BOTH {kind:?}, the upper one first: {upper_first}, (list, rests) {how:?}");
        let rt = tokio::runtime::Runtime::new().expect("a runtime");
        rt.block_on(both_lose_their_marks(kind, upper_first, how))
    };
    run((true, true)).expect("a rest after each mark");
    TestRunner::new(config)
        .run(&any::<(bool, bool)>(), run)
        .expect("a drawn case");
}

#[test]
fn both_marks_go_the_upper_one_first_sql() {
    each_both_lose_their_marks(StoreKind::Sql, true);
}

#[test]
fn both_marks_go_the_upper_one_first_loro() {
    each_both_lose_their_marks(StoreKind::Loro, true);
}

#[test]
fn both_marks_go_the_lower_one_first_sql() {
    each_both_lose_their_marks(StoreKind::Sql, false);
}

#[test]
fn both_marks_go_the_lower_one_first_loro() {
    each_both_lose_their_marks(StoreKind::Loro, false);
}
