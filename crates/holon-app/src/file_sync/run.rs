use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use futures::FutureExt;
use futures::future::OptionFuture;
use holon::sync::MatviewManager;
use holon_api::BatchTraceContext;
use holon_api::Clock;
use holon_api::ClockExt;
use holon_api::Mono;
use holon_core::FormatRegistry;
use holon_core::file_format::WriteTier;
use holon_file_sync::Effect;
use holon_file_sync::Event;
use holon_file_sync::FileSync;
use holon_file_sync::Notice;
use holon_file_sync::Now;
use holon_file_sync::carry_out;
use holon_file_sync::decide::Job;
use holon_file_sync::net::Work;
use holon_file_sync::notice::About;
use holon_file_sync::notice::What;
use holon_file_sync::record::Cause;
use holon_file_sync::record::Loaded;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::PageId;
use holon_file_sync::types::WallTime;
use holon_file_sync_ports::loro_store::DocNow;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::sync::watch as watch_channel;
use tokio::task::JoinSet;
use tracing::Instrument;

use super::DocNumbers;
use super::FileSyncShell;
use super::FileSyncState;
use super::NotWritten;
use super::Ports;
use super::Stage;
use super::feed::Batch;
use super::feed::Feed;
use super::reports::Reports;
use super::watch;
use crate::writeback_remedy::FileSyncNotices;
use crate::writeback_remedy::Titles;

/// The folder of the vault can be away for a while.
const LOAD_AGAIN: Duration = Duration::from_secs(5);
/// So many inputs that are ready go into one published state.
const TOGETHER: usize = 256;
/// A removal of an old version that comes due in a stop waits so long: the stop
/// ends before, or a write needs the turn that the removal has.
const REMOVAL_WAITS: Duration = Duration::from_secs(3);

pub(super) enum Input {
    Core(Event),
    Rows(Batch),
    FeedEnded,
    /// A write-out looked at its page after these documents.
    Ended(Event, Option<(PageId, Vec<DocNow>)>),
    Settled(Option<Event>),
    /// Each change of a file up to this number was passed on before.
    FileChangesHeard(u64),
    /// Ends an `Unwatched`.
    Watched,
    Unwatched(String),
    Seal,
    Stop {
        tries_until: Mono,
    },
}

/// The edits that a write-out of the page serves. A second try serves the same.
#[derive(Default)]
struct Edits {
    by: Vec<BatchTraceContext>,
    tried: bool,
}

struct Loop<'a> {
    tell: &'a watch_channel::Sender<FileSyncState>,
    reports: Reports,
    core: FileSync,
    ports: Arc<Ports>,
    feed: Feed,
    views: Arc<MatviewManager>,
    numbers: Arc<dyn DocNumbers>,
    /// The last answer of `numbers`.
    docs: Vec<DocNow>,
    notices: Arc<FileSyncNotices>,
    root: PathBuf,
    formats: Arc<FormatRegistry>,
    shown: Vec<Notice>,
    answers: mpsc::UnboundedReceiver<Event>,
    clock: Arc<dyn Clock>,
    inputs: mpsc::UnboundedReceiver<Input>,
    /// The effects that run, and the watcher.
    tasks: JoinSet<Input>,
    edits: HashMap<PageId, Edits>,
    unwatched: Option<String>,
    unwatched_shown: bool,
    /// Tells the watcher of each listing.
    listing: Arc<Notify>,
    file_changes_heard: u64,
    /// The last batch of the feed that the published state does not hold yet.
    heard: Option<u64>,
    ready: bool,
    /// Until when a stop tries a refused write again.
    stopping: Option<Mono>,
    /// Until when such a removal does not begin.
    removal_at: Option<Mono>,
    /// The documents before the last look at each page. The look can have seen
    /// an edit that is undone before the database has it: no batch tells that.
    looked: HashMap<PageId, Vec<DocNow>>,
    settling: bool,
}

pub(super) async fn run(
    shell: FileSyncShell,
    inbox: mpsc::UnboundedSender<Input>,
    mut inputs: mpsc::UnboundedReceiver<Input>,
    tell: &watch_channel::Sender<FileSyncState>,
) {
    // Before the first listing, so that no change falls between the two.
    let changes = shell.watcher.subscribe();
    let (loaded, feed) = match load(&shell, &mut inputs, tell).await {
        Ok(done) => done,
        Err(why) => {
            let file = "the vault".to_string();
            tell.send_modify(|state| {
                state.not_written = vec![NotWritten { file, why }];
                state.stage = Stage::Stopped;
            });
            return;
        }
    };
    let (core, effects) = FileSync::start(loaded, shell.ports.format, now(&*shell.clock));
    let mut this = Loop {
        tell,
        reports: Reports::new(shell.clock.now()),
        core,
        ports: Arc::new(shell.ports),
        feed,
        views: shell.views,
        numbers: shell.numbers,
        docs: Vec::new(),
        notices: shell.notices,
        root: shell.root.clone(),
        formats: shell.formats.clone(),
        shown: Vec::new(),
        answers: shell.answers,
        clock: shell.clock,
        inputs,
        tasks: JoinSet::new(),
        edits: HashMap::new(),
        unwatched: None,
        unwatched_shown: false,
        listing: Arc::default(),
        file_changes_heard: 0,
        heard: None,
        ready: false,
        stopping: None,
        removal_at: None,
        looked: HashMap::new(),
        settling: false,
    };
    this.spawn(effects);
    let pages = this.feed.pages();
    this.step(Event::FeedRestarted { pages });
    this.tasks.spawn(watch::watch(
        shell.root,
        shell.watcher,
        changes,
        shell.formats.extensions().map(str::to_string).collect(),
        inbox,
        this.clock.clone(),
        this.listing.clone(),
    ));
    loop {
        this.check_looks();
        this.report();
        if this
            .stopping
            .is_some_and(|tries_until| this.is_done() || this.gives_up(tries_until))
        {
            // Nothing of the loop may use the store after this.
            this.tasks.shutdown().await;
            if this.reports.due().is_some() {
                // Who stops reads what is not written.
                this.publish();
            }
            tell.send_modify(|state| state.stage = Stage::Stopped);
            // The session cancels and joins this task now. It must not wait
            // here, nor for the freeing: that takes seconds for memory in the
            // swap.
            let plain = (this.core, this.feed.into_index());
            std::thread::spawn(move || drop(plain));
            return;
        }
        let first = this.next().await;
        this.take(first).await;
        for _ in 1..TOGETHER {
            if this.reports.is_late(this.clock.now()) {
                break;
            }
            let Some(input) = this.next().now_or_never() else {
                break;
            };
            this.take(input).await;
        }
    }
}

fn now(clock: &dyn Clock) -> Now {
    Now {
        awake: clock.now().since_origin(),
        wall: WallTime(clock.now_millis()),
    }
}

/// `Err`: a stop came while it could not load, for this reason. A stop during a
/// load stays in `inputs`: the store can hold text that no file has.
async fn load(
    shell: &FileSyncShell,
    inputs: &mut mpsc::UnboundedReceiver<Input>,
    tell: &watch_channel::Sender<FileSyncState>,
) -> Result<(Loaded, Feed), String> {
    loop {
        let why = match load_once(shell).await {
            Ok(done) => {
                shell.notices.show(Vec::new(), None, &Titles::default());
                return Ok(done);
            }
            Err(e) => format!("{e:#}"),
        };
        tracing::error!("the file sync cannot start yet: {why}");
        shell.notices.cannot_start(why.clone());
        tell.send_modify(|state| state.stage = Stage::CannotLoad(why.clone()));
        tokio::select! {
            () = shell.clock.sleep(LOAD_AGAIN) => {}
            input = inputs.recv() => match input.expect("the loop holds a sender") {
                Input::Seal | Input::Stop { .. } => return Err(why),
                Input::Core(_)
                | Input::Rows(_)
                | Input::FeedEnded
                | Input::Ended(..)
                | Input::Settled(..)
                | Input::FileChangesHeard(_)
                | Input::Watched
                | Input::Unwatched(_) => {
                    unreachable!("the feed and the watcher start after the load")
                }
            }
        }
    }
}

async fn load_once(shell: &FileSyncShell) -> anyhow::Result<(Loaded, Feed)> {
    let loaded = shell
        .ports
        .records
        .load()
        .await
        .map_err(|e| anyhow::anyhow!("load the records: {e:?}"))?;
    let feed = Feed::open(&shell.views, shell.heard.clone())
        .await
        .context("listen to the store")?;
    Ok((loaded, feed))
}

impl Loop<'_> {
    async fn next(&mut self) -> Input {
        let clock = &*self.clock;
        let now = clock.now();
        let due = (self.core.next_due().map(Mono::from_origin))
            .into_iter()
            .chain(self.stopping.filter(|until| *until > now))
            .chain(self.reports.due())
            .min();
        let timer = async move {
            match due {
                Some(at) => clock.sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            Some(ended) = self.tasks.join_next() => match ended {
                Ok(input) => input,
                // Only the end of the runtime cancels a task, and it ends this
                // loop too.
                Err(e) if e.is_cancelled() => std::future::pending().await,
                Err(e) => std::panic::resume_unwind(e.into_panic()),
            },
            // Nobody holds a sender when the watcher and the handle are gone.
            Some(input) = self.inputs.recv() => input,
            Some(answer) = self.answers.recv() => Input::Core(answer),
            batch = self.feed.next() => batch.map_or(Input::FeedEnded, Input::Rows),
            () = timer => Input::Core(Event::Due),
        }
    }

    async fn take(&mut self, input: Input) {
        match input {
            Input::Core(event) => self.step(event),
            Input::Rows(batch) => {
                let seq = batch.metadata.seq;
                let by = batch.metadata.trace_context.iter();
                let by: Vec<_> = by.chain(&batch.metadata.linked_contexts).cloned().collect();
                let pages: Vec<_> = self.feed.apply(batch).into_iter().collect();
                for page in &pages {
                    let edits = self.edits.entry(page.clone()).or_default();
                    if std::mem::take(&mut edits.tried) {
                        edits.by.clear();
                    }
                    edits.by.extend_from_slice(&by);
                }
                self.store_changed(seq, pages).await;
            }
            Input::FeedEnded => self.open_feed_again().await,
            Input::Ended(ended, looked) => {
                self.step(ended);
                self.looked.extend(looked);
            }
            Input::Settled(looks) => {
                self.settling = false;
                looks.into_iter().for_each(|event| self.step(event));
            }
            Input::FileChangesHeard(seq) => self.file_changes_heard = seq,
            Input::Watched => {
                self.unwatched = None;
                self.step(Event::Watching(true));
            }
            Input::Unwatched(why) => {
                tracing::error!("the vault is not watched: {why}");
                self.unwatched = Some(why);
                self.step(Event::Watching(false));
            }
            Input::Seal => {
                if planted_faults::fault!("holon-app::the-loop-ends-at-the-seal", false, true) {
                    self.stopping = Some(self.clock.now());
                }
                let event = planted_faults::fault!("holon-app::no-seal", Event::Stop, Event::Due);
                self.step(event);
            }
            Input::Stop { tries_until } => {
                self.stopping = Some(tries_until);
                self.step(Event::Stop);
            }
        }
    }

    fn check_looks(&mut self) {
        if self.settling || self.looked.is_empty() || self.stopping.is_some() || !self.is_idle() {
            return;
        }
        self.settling = true;
        let (numbers, mut looked) = (self.numbers.clone(), std::mem::take(&mut self.looked));
        self.tasks.spawn(async move {
            let docs = numbers.settled().await.expect("the database follows");
            looked.retain(|_, before| {
                planted_faults::fault!(
                    "holon-app::a-look-ahead-of-the-database-is-the-last-one",
                    *before != docs,
                    false
                )
            });
            Input::Settled((!looked.is_empty()).then(|| Event::StoreChanged {
                doc: docs[0].doc.clone(),
                no: docs[0].no,
                pages: looked.into_keys().collect(),
                from_device: true, // An edit of this device tells itself by its rows.
            }))
        });
    }

    async fn open_feed_again(&mut self) {
        let told = self.feed.told();
        self.feed = Feed::open(&self.views, self.feed.cursor())
            .await
            .unwrap_or_else(|e| panic!("cannot listen to the store again: {e:#}"));
        self.docs.clear();
        let pages = self.feed.pages();
        self.step(Event::FeedRestarted { pages });
        // The core can wait for the number of a missed change.
        self.store_changed(told, Vec::new()).await;
    }

    async fn store_changed(&mut self, seq: u64, mut pages: Vec<PageId>) {
        let docs = self.numbers.now(seq).await;
        let docs = docs.unwrap_or_else(|e| panic!("the store does not say how far it is: {e:#}"));
        let before = std::mem::replace(&mut self.docs, docs.clone());
        let of_before = |now: &DocNow| before.iter().find(|old| old.doc == now.doc);
        let mut moved: Vec<&DocNow> = docs
            .iter()
            .filter(|now| of_before(now).is_none_or(|old| old.no != now.no))
            .collect();
        let from_device = !moved.is_empty()
            && moved
                .iter()
                .all(|now| of_before(now).is_some_and(|old| old.own == now.own));
        if moved.is_empty() && !pages.is_empty() {
            // The numbers of an earlier batch covered this one already.
            moved.push(docs.first().expect("a store has a document"));
        }
        for now in moved {
            self.step(Event::StoreChanged {
                doc: now.doc.clone(),
                no: now.no,
                pages: std::mem::take(&mut pages),
                from_device,
            });
        }
        self.heard = Some(seq);
    }

    fn step(&mut self, event: Event) {
        let effects = self.core.step(event, now(&*self.clock));
        // Who reads "at rest" must not do so while a job of this step runs.
        if !effects.is_empty() && self.says_rest() {
            if let Some(owed) = self.core.not_at_rest() {
                self.tell
                    .send_modify(|state| state.not_at_rest = vec![owed]);
            }
        }
        self.spawn(effects);
    }

    fn says_rest(&self) -> bool {
        let state = self.tell.borrow();
        planted_faults::fault!(
            "holon-app::work-starts-while-the-file-sync-says-rest",
            state.stage == Stage::Ready && state.no_more_comes(),
            false
        )
    }

    fn removal_waits(&self) -> bool {
        self.removal_at.is_some_and(|at| self.clock.now() < at)
    }

    /// The next start does a removal that waits.
    fn is_done(&self) -> bool {
        self.core.things_not_at_rest(2).len() == usize::from(self.removal_waits())
    }

    /// No effect runs, so only a new input or the time changes the state.
    fn is_idle(&self) -> bool {
        // The watcher.
        self.tasks.len() == 1 + usize::from(self.removal_waits()) + usize::from(self.settling)
    }

    fn report(&mut self) {
        let began = self.clock.now();
        let must = self.is_idle() || self.says_rest();
        if self.reports.wants(began, must) {
            self.publish();
            self.reports.made(began, self.clock.now());
        }
    }

    fn spawn(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            if let Work::Scan { .. } = &effect.work {
                self.listing.notify_one();
            }
            let ports = self.ports.clone();
            let (span, page) = match &effect.work {
                Work::Job(Job::WriteOut(page)) => (self.write_out_span(page), Some(page.clone())),
                Work::Job(Job::TakeIn(_)) => (tracing::info_span!("file_sync.take_in"), None),
                _ => (tracing::Span::none(), None),
            };
            let numbers = self.numbers.clone();
            let removal = matches!(effect.work, Work::RemoveSlot(..));
            let at = (removal && self.stopping.is_some()).then(|| self.clock.now() + REMOVAL_WAITS);
            self.removal_at = at.or(self.removal_at);
            let wait = OptionFuture::from(at.map(|at| self.clock.sleep_until(at)));
            let run = async move {
                wait.await;
                let before = OptionFuture::from(page.as_ref().map(|_| numbers.now(0))).await;
                let before = before.transpose().expect("the store says how far it is");
                let id = effect.id;
                let ports = holon_file_sync::Ports {
                    files: &*ports.files,
                    store: &*ports.store,
                    records: &*ports.records,
                    follow: &*ports.follow,
                    format: ports.format,
                    merge: ports.merge,
                };
                let ended = Event::Ended(id, carry_out(effect, ports).await);
                // Equal: the look was not ahead of the database.
                let docs = || numbers.settled().now_or_never()?.ok(); // ALLOW(ok): told by the check
                Input::Ended(ended, page.filter(|_| docs() != before).zip(before))
            };
            self.tasks.spawn(run.instrument(span));
        }
    }

    fn write_out_span(&mut self, page: &PageId) -> tracing::Span {
        const NAME: &str = "file_sync.write_out";
        let edits = self.edits.get_mut(page);
        let contexts = edits.map_or_else(Vec::new, |edits| {
            edits.tried = true;
            BatchTraceContext::resolve_all(&edits.by)
        });
        if contexts.is_empty() {
            return tracing::info_span!(NAME, %page);
        }
        let span = tracing::info_span!(parent: None, NAME, %page);
        BatchTraceContext::attribute(&span, &contexts, NAME);
        span
    }

    fn show_notices(&mut self) {
        let notices = self.core.notices();
        let unwatched_shown =
            std::mem::replace(&mut self.unwatched_shown, self.unwatched.is_some());
        if self.feed.take_retitled()
            || notices != self.shown
            || unwatched_shown != self.unwatched_shown
        {
            let titles = if notices.is_empty() {
                Titles::default()
            } else {
                self.feed.titles()
            };
            self.notices
                .list_refused(&notices, &titles, &self.root, &self.formats);
            self.notices
                .show(notices.clone(), self.unwatched.as_deref(), &titles);
            self.shown = notices;
        }
    }

    /// A refused write can fail as long as the session stops: the store has its
    /// text, and the next start writes it. While an effect runs, a file can
    /// still change.
    fn gives_up(&self, tries_until: Mono) -> bool {
        self.clock.now() >= tries_until && self.is_idle() && !self.not_written().is_empty()
    }

    /// A refusal of what the user wrote into a file does not count: Holon owes
    /// that file no text before the user answers.
    fn not_written(&self) -> Vec<NotWritten> {
        let title = |page: &PageId| match self.feed.title(page) {
            Some(title) => title.clone(),
            None => page.to_string(),
        };
        let shown = self.shown.iter().filter_map(|notice| {
            let why = match &notice.what {
                What::WriteWaits(reason)
                | What::Refused(
                    Cause::CannotWrite(reason) | Cause::NoPath(reason) | Cause::DiskRefuses(reason),
                ) => reason.to_string(),
                What::Refused(Cause::PathTaken { by }) => {
                    format!("the page {} has its file name", title(by))
                }
                What::Refused(Cause::WouldLose { line }) => {
                    format!("the new text would lack the line {line}")
                }
                _ => return None,
            };
            let file = match &notice.about {
                About::Vault => "the vault".to_string(),
                About::File(file) => file.as_str().to_string(),
                About::Page(id) | About::Line(id) => title(id),
            };
            Some(NotWritten { file, why })
        });
        shown.collect()
    }

    fn refused_files(&self) -> impl Iterator<Item = FileKey> + '_ {
        self.shown
            .iter()
            .filter_map(|notice| match (&notice.about, &notice.what) {
                (About::File(file), What::Refused(_)) => Some(file.clone()),
                _ => None,
            })
    }

    /// A file with a notice can wait for the user, and one that Holon only
    /// reads can wait for a long backlog: neither holds the end back.
    fn first_take_in_ended(&self) -> bool {
        let holds_back = |file: &FileKey| {
            let format = self.formats.adapter_for(Path::new(file.as_str()));
            format.is_some_and(|format| format.write_tier() == WriteTier::ReadWrite)
                && !(self.shown.iter())
                    .any(|notice| matches!(&notice.about, About::File(told) if told == file))
        };
        self.core.first_looks_done() && !self.core.texts_waiting().any(holds_back)
    }

    fn publish(&mut self) {
        self.show_notices();
        let first_take_in_ended = planted_faults::fault!(
            "holon-app::the-default-layout-comes-before-the-first-take-in-ends",
            self.first_take_in_ended(),
            self.core.first_looks_done()
        );
        if !self.ready && first_take_in_ended {
            self.ready = true;
            tracing::info!("[file sync] the first take-in of the vault ended");
        }
        let behind = self.stopping.is_none() && (self.settling || !self.looked.is_empty());
        let behind = behind.then(|| super::BEHIND.to_string());
        let owed = self.core.things_not_at_rest(super::MOST_NAMED).into_iter();
        let state = FileSyncState {
            stage: if self.ready {
                Stage::Ready
            } else {
                Stage::FirstLooks
            },
            not_at_rest: owed.chain(behind).take(super::MOST_NAMED).collect(),
            unwatched: self.unwatched.clone(),
            not_written: self.not_written(),
            texts_waiting: self
                .core
                .texts_waiting()
                .cloned()
                .chain(self.refused_files())
                .collect(),
            file_changes_heard: self.file_changes_heard,
        };
        if state.not_at_rest.is_empty() {
            self.edits.clear();
        }
        self.tell.send_if_modified(|old| {
            let changed = *old != state;
            *old = state;
            changed
        });
        // Who waits for the feed reads the state next.
        if let Some(seq) = self.heard.take() {
            self.feed.heard(seq);
        }
    }
}
