//! The file watcher of the product, whose news a test can hold back.

use std::path::Path;
use std::sync::Arc;

use holon_filesystem::FileChange;
use holon_filesystem::FileChangeSource;
use holon_filesystem::NotifyWatcher;
use tokio::sync::Mutex;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;

/// Who holds the lock holds back every change that the watcher has not told.
pub type WatchGate = Arc<Mutex<()>>;

pub(crate) struct HeldWatcher {
    inner: NotifyWatcher,
    gate: WatchGate,
    told: broadcast::Sender<FileChange>,
}

impl HeldWatcher {
    pub(crate) fn new(inner: NotifyWatcher, gate: WatchGate) -> Self {
        let (told, _) = broadcast::channel(4096);
        Self { inner, gate, told }
    }
}

impl FileChangeSource for HeldWatcher {
    fn subscribe(&self) -> broadcast::Receiver<FileChange> {
        self.told.subscribe()
    }

    fn arm(&self, root: &Path) -> std::io::Result<()> {
        let mut changes = self.inner.subscribe();
        let (gate, told) = (self.gate.clone(), self.told.clone());
        // The thread ends with the watcher, which owns the other end.
        std::thread::Builder::new()
            .name("held-watch".into())
            .spawn(move || {
                loop {
                    let change = match changes.blocking_recv() {
                        Ok(change) => change,
                        Err(RecvError::Closed) => return,
                        Err(RecvError::Lagged(missed)) => panic!("{missed} changes missed"),
                    };
                    drop(gate.blocking_lock());
                    // Errs only without a subscriber.
                    let _ = told.send(change);
                }
            })?;
        self.inner.arm(root)
    }
}
