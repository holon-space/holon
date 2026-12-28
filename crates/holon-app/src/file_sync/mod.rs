//! The shell around `holon-file-sync`: one task owns the core, passes it what
//! happened on the disk and in the store, and carries out what it asks for. It
//! decides nothing about a page or a file.

mod feed;
mod layers;
mod post_write_command;
mod reports;
mod run;
mod watch;
mod wiring;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use anyhow::anyhow;
use anyhow::bail;
use async_trait::async_trait;
use holon::sync::MatviewManager;
use holon_api::Clock;
use holon_api::ClockExt;
use holon_api::lifecycle::SessionShutdown;
use holon_api::live_data::DeliveryCursor;
use holon_core::FormatRegistry;
use holon_file_sync::Event;
use holon_file_sync::file_port::FilePort;
use holon_file_sync::format::Format;
use holon_file_sync::format::Merge;
use holon_file_sync::record::FollowPort;
use holon_file_sync::record::RecordPort;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StorePort;
use holon_file_sync::types::ChangeNo;
use holon_file_sync::types::FileKey;
use holon_file_sync_ports::loro_store::DocNow;
use holon_file_sync_ports::loro_store::LoroStore;
use holon_filesystem::FileChangeSource;
use holon_loro::loro_sync_controller::LoroProjection;
use tokio::sync::mpsc;
use tokio::sync::watch as watch_channel;

pub use self::wiring::FileSyncStarted;
pub(crate) use self::wiring::register;
use crate::writeback_remedy::FileSyncNotices;

pub struct Ports {
    pub files: Arc<dyn FilePort>,
    pub store: Arc<dyn StorePort>,
    pub records: Arc<dyn RecordPort>,
    pub follow: Arc<dyn FollowPort>,
    pub format: &'static dyn Format,
    pub merge: &'static dyn Merge,
}

/// How far each document of the store is.
#[async_trait]
pub trait DocNumbers: Send + Sync {
    /// Never empty, and at least as new as the batch of this number.
    async fn now(&self, batch: u64) -> anyhow::Result<Vec<DocNow>>;

    /// The documents, when the database has each change of them.
    async fn settled(&self) -> anyhow::Result<Vec<DocNow>> {
        self.now(0).await
    }
}

/// The SQL store is one document, and each batch of its view is one change.
pub struct SqlNumbers;

#[async_trait]
impl DocNumbers for SqlNumbers {
    async fn now(&self, batch: u64) -> anyhow::Result<Vec<DocNow>> {
        Ok(vec![DocNow {
            doc: StoreDoc::Global,
            no: ChangeNo(batch),
            own: ChangeNo(batch),
        }])
    }
}

pub struct LoroNumbers(pub Arc<LoroStore>, pub Arc<LoroProjection>);

/// A batch comes out of the documents, so they are at least as new.
#[async_trait]
impl DocNumbers for LoroNumbers {
    async fn now(&self, _: u64) -> anyhow::Result<Vec<DocNow>> {
        self.0.docs_now().await
    }

    /// A shared page has a projection of its own, which this does not wait for.
    async fn settled(&self) -> anyhow::Result<Vec<DocNow>> {
        self.1.wait_settled().await?;
        self.now(0).await
    }
}

pub struct FileSyncShell {
    /// The real path of the vault folder.
    pub root: PathBuf,
    pub ports: Ports,
    /// Their endings are those of a page file.
    pub formats: Arc<FormatRegistry>,
    pub watcher: Arc<dyn FileChangeSource>,
    pub views: Arc<MatviewManager>,
    /// Says how far the loop heard the changes of the store.
    pub heard: Arc<DeliveryCursor>,
    pub numbers: Arc<dyn DocNumbers>,
    pub notices: Arc<FileSyncNotices>,
    /// What the user answers to `notices`.
    pub answers: mpsc::UnboundedReceiver<Event>,
    pub clock: Arc<dyn Clock>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage {
    Loading,
    /// The records or the store could not be read. The loop tries again.
    CannotLoad(String),
    /// Some file did not have its first look yet, or its text is not in the
    /// store yet.
    FirstLooks,
    Ready,
    Stopped,
    /// The loop ended by a fault: nothing syncs until the next start.
    Broken(String),
}

/// A state names no more things that are not done: it is made anew after each
/// few inputs.
pub const MOST_NAMED: usize = 100;

#[derive(Debug, Clone, PartialEq)]
pub struct FileSyncState {
    pub stage: Stage,
    /// The things that are not done yet, no more than [`MOST_NAMED`].
    pub not_at_rest: Vec<String>,
    /// Why the folder is not watched. Changes of files are then found only by
    /// the listings.
    pub unwatched: Option<String>,
    /// The highest [`FileChange::seq`](holon_filesystem::FileChange::seq) that
    /// the core heard of.
    pub file_changes_heard: u64,
    /// These do not get what Holon has for them before the user changes
    /// something. Each has its own notice.
    pub not_written: Vec<NotWritten>,
    /// Read, but not in the store: it waits for its take-in or is refused.
    pub texts_waiting: BTreeSet<FileKey>,
}

/// The file can have an edit that the database does not have.
const BEHIND: &str = "the database is behind a page";

impl FileSyncState {
    /// Each file is in the store, or the sync does not run any more.
    pub fn no_more_comes(&self) -> bool {
        match self.stage {
            Stage::Ready => self.not_at_rest.iter().all(|owed| owed == BEHIND),
            Stage::Stopped | Stage::Broken(_) => true,
            Stage::Loading | Stage::CannotLoad(_) | Stage::FirstLooks => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotWritten {
    /// Its path in the vault, or the title of a page that has no file.
    pub file: String,
    pub why: String,
}

#[derive(Debug, thiserror::Error)]
pub enum StopError {
    /// The loop ended, and nothing of it runs any more.
    #[error("the text of Holon is not in {}", listed(.files))]
    NotWritten { files: Vec<NotWritten> },
    /// Something can still run, also a write: the vault stays locked until the
    /// process ends.
    #[error(transparent)]
    NotEnded(#[from] anyhow::Error),
}

fn listed(files: &[NotWritten]) -> String {
    let files = files.iter().map(|f| format!("{} ({})", f.file, f.why));
    files.collect::<Vec<_>>().join(", ")
}

#[derive(Clone)]
pub struct FileSyncHandle {
    inbox: mpsc::UnboundedSender<run::Input>,
    state: watch_channel::Receiver<FileSyncState>,
    clock: Arc<dyn Clock>,
}

pub fn start(shell: FileSyncShell, shutdown: &SessionShutdown) -> FileSyncHandle {
    let (inbox, inputs) = mpsc::unbounded_channel();
    let (tell, state) = watch_channel::channel(FileSyncState {
        stage: Stage::Loading,
        not_at_rest: Vec::new(),
        unwatched: None,
        file_changes_heard: 0,
        not_written: Vec::new(),
        texts_waiting: BTreeSet::new(),
    });
    let handle = FileSyncHandle {
        inbox: inbox.clone(),
        state,
        clock: shell.clock.clone(),
    };
    let tell = Arc::new(tell);
    let broken = tell.clone();
    let notices = shell.notices.clone();
    let quits = shutdown.token();
    let cancelled = shutdown.cancelled();
    shutdown.spawn_disclosing_panic(
        "file-sync",
        async move {
            tokio::select! {
                () = cancelled => {}
                () = run::run(shell, inbox, inputs, &tell) => {}
            }
        },
        move |why| {
            tracing::error!("the file sync ended by a fault: {why}");
            // A quit closes the database, also under a loop that hangs.
            if !quits.is_cancelled() {
                notices.stopped(why.to_string());
            }
            broken.send_modify(|state| state.stage = Stage::Broken(why.to_string()));
        },
    );
    handle
}

impl FileSyncHandle {
    pub fn state(&self) -> watch_channel::Receiver<FileSyncState> {
        self.state.clone()
    }

    /// Until each file had its first look and nothing is owed. It knows only
    /// what the loop heard: wait for the feed first after a change in the
    /// store.
    pub async fn wait_at_rest(&self) -> anyhow::Result<()> {
        let rests = |s: &FileSyncState| s.stage != Stage::Ready || s.not_at_rest.is_empty();
        self.wait_for(|s| s.no_more_comes() && rests(s)).await
    }

    pub async fn wait_for(&self, ends: impl Fn(&FileSyncState) -> bool) -> anyhow::Result<()> {
        let mut state = self.state.clone();
        let seen = state
            .wait_for(ends)
            .await
            .context("the file sync was cancelled")?;
        match &seen.stage {
            Stage::Ready => Ok(()),
            other => bail!("the file sync does not run: {other:?}"),
        }
    }

    /// No file that waits is taken in any more: the next start does it.
    pub fn seal(&self) {
        // A loop that ended takes nothing in.
        let _ = self.inbox.send(run::Input::Seal);
    }

    /// Writes what is owed to the files and ends the loop. A second call gives
    /// the same answer. A write that fails is tried again for most of `budget`.
    pub async fn stop(&self, budget: Duration) -> Result<(), StopError> {
        // A loop that ended does not hear it, and its last state says how it
        // ended.
        let _ = self.inbox.send(run::Input::Stop {
            tries_until: self.clock.now() + budget * 3 / 4,
        });
        let mut state = self.state.clone();
        let ended = state.wait_for(|s| matches!(s.stage, Stage::Stopped | Stage::Broken(_)));
        let end = self
            .clock
            .timeout(budget, ended)
            .await
            .map(|seen| seen.map(|s| s.clone()));
        let not_ended = match end {
            Ok(Ok(state)) => match (state.stage, state.not_written) {
                (Stage::Stopped, files) if files.is_empty() => return Ok(()),
                (Stage::Stopped, files) => return Err(StopError::NotWritten { files }),
                (other, _) => anyhow!("the file sync did not stop: {other:?}"),
            },
            Ok(Err(_)) => anyhow!("the file sync was cancelled before it stopped"),
            Err(_) => {
                let now = self.state.borrow().clone();
                anyhow!(
                    "the file sync is not at rest after {budget:?}: {} ({:?})",
                    now.not_at_rest
                        .first()
                        .map_or("it does not answer", String::as_str),
                    now.stage
                )
            }
        };
        Err(StopError::NotEnded(not_ended))
    }
}
