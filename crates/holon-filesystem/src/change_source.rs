//! `FileChangeSource` port (ADR 0011): "how I learn a file changed".
//!
//! This port gives raw change events. A consumer treats each one as a hint and
//! reads the file: the event says nothing about the text.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::mpsc;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;
use std::time::Instant;

use notify::RecommendedWatcher;
use notify::RecursiveMode;
use notify::Watcher;
use notify::event::ModifyKind;
use notify::event::RenameMode;
use tokio::sync::broadcast;

/// What kind of change a `FileChange` reports.
///
/// `Rename` carries the MOST information: its `FileChange::path` is the NEW
/// (destination) path and `from` is the OLD (source) path — both present in ONE
/// event, so the consumer can re-home a document atomically WITHOUT a
/// delete-then-create window (the window that lets a `mv A.org B.org` be
/// mis-read as "delete A" and cascade-delete the very doc the move re-homed).
/// An unpaired half-rename is unrepresentable at this level: the watcher pairs
/// the two sides BEFORE emitting `Rename`, and when it cannot pair them (a move
/// in/out of the watched root, or a fs backend that never associates the sides)
/// it DISCLOSES and falls back to `Remove` + `Create`.
///
/// Not `Copy`: `Rename` owns a `PathBuf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileChangeKind {
    Modify,
    Create,
    Remove,
    /// Atomic rename. `FileChange::path` is the destination (new) path; `from`
    /// is the source (old) path.
    Rename {
        from: PathBuf,
    },
}

#[derive(Debug, Clone)]
pub struct FileChange {
    pub path: PathBuf,
    pub kind: FileChangeKind,
    /// Monotonic per-source sequence number. Consumers can record the highest
    /// fully-processed seq as a watermark; a producer that knows the seq of
    /// its own write (`InMemoryFileSystem::last_change_seq`) can then await
    /// "my change has been processed" deterministically.
    pub seq: u64,
}

/// The file-change notification seam.
///
/// `arm(root)` starts delivery of events under `root`. It may block for
/// seconds (`notify::watch(_, Recursive)` takes 9+ s on macOS for populated
/// trees) — call it from `spawn_blocking` after signalling readiness.
/// Subscribers created before `arm` receive all events delivered after it.
/// A second call watches the folder that is at `root` now, and ends the first.
pub trait FileChangeSource: Send + Sync {
    fn subscribe(&self) -> broadcast::Receiver<FileChange>;
    fn arm(&self, root: &Path) -> std::io::Result<()>;
}

/// How long a buffered rename-`From` side waits for its `To` partner before the
/// pairing is abandoned and the `From` is disclosed as a plain `Remove`. macOS
/// FSEvents delivers both sides of a `mv` in the same callback batch (adjacent
/// events), so the partner — when there is one — arrives well within this
/// window; a lone side (a move out of the watched root) is told when it ends.
const RENAME_PAIR_WINDOW: Duration = Duration::from_millis(500);

/// Pairs the two sides of a rename that a backend reports separately.
///
/// FSEvents (macOS) explicitly "provides no mechanism to associate the old and
/// new sides of a rename event" — notify emits `Modify(Name(Any))` for EACH
/// side with no tracker. inotify (Linux) emits `From` then `To`. This state
/// machine handles both: it buffers a `From`-side (an `Any` whose path no
/// longer exists, or an explicit `From`) and, when the matching `To`-side
/// arrives within [`RENAME_PAIR_WINDOW`], emits a single atomic
/// `Rename { from }`. `Both` (source+target in one event) needs no buffering.
///
/// The buffer holds AT MOST one pending `From`, and never longer than
/// [`RENAME_PAIR_WINDOW`]: then [`RenamePairing::time_passes`] tells it as a
/// `Remove`.
/// A backend-agnostic raw filesystem signal — ONE per path. `notify::Event`s
/// map to a sequence of these ([`notify_event_to_signals`]); the pairing state
/// machine ([`RenamePairing::classify`]) consumes them. Decoupling from
/// `notify` lets the pairing be exercised deterministically (no fsevents) AND
/// across crates.
///
/// macOS `Any` (which side is unknown) is resolved to `RenameFrom`/`RenameTo`
/// at mapping time via on-disk existence, so `classify` never needs the fs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawFsSignal {
    Create(PathBuf),
    Modify(PathBuf),
    Remove(PathBuf),
    /// Rename source side (the path is now gone).
    RenameFrom(PathBuf),
    /// Rename target side (the path is present).
    RenameTo(PathBuf),
    /// Both sides in one event, in `(from, to)` order.
    RenameBoth {
        from: PathBuf,
        to: PathBuf,
    },
}

/// Map one raw `notify::Event` into zero or more [`RawFsSignal`]s, resolving a
/// macOS ambiguous `Any` side by on-disk existence (`exists`): the source is
/// gone after a `mv`, the target is present.
fn notify_event_to_signals(
    event: &notify::Event,
    exists: &dyn Fn(&Path) -> bool,
) -> Vec<RawFsSignal> {
    use notify::EventKind as EK;
    match &event.kind {
        EK::Modify(ModifyKind::Name(RenameMode::Both)) => {
            if event.paths.len() == 2 {
                vec![RawFsSignal::RenameBoth {
                    from: event.paths[0].clone(),
                    to: event.paths[1].clone(),
                }]
            } else {
                tracing::warn!(
                    paths = ?event.paths,
                    "[NotifyWatcher] RenameMode::Both without exactly two paths — treating each                      as a plain Modify."
                );
                event
                    .paths
                    .iter()
                    .cloned()
                    .map(RawFsSignal::Modify)
                    .collect()
            }
        }
        EK::Modify(ModifyKind::Name(RenameMode::From)) => event
            .paths
            .iter()
            .cloned()
            .map(RawFsSignal::RenameFrom)
            .collect(),
        EK::Modify(ModifyKind::Name(RenameMode::To)) => event
            .paths
            .iter()
            .cloned()
            .map(RawFsSignal::RenameTo)
            .collect(),
        EK::Modify(ModifyKind::Name(RenameMode::Any)) => event
            .paths
            .iter()
            .cloned()
            .map(|p| {
                if exists(&p) {
                    RawFsSignal::RenameTo(p)
                } else {
                    RawFsSignal::RenameFrom(p)
                }
            })
            .collect(),
        EK::Modify(_) => event
            .paths
            .iter()
            .cloned()
            .map(RawFsSignal::Modify)
            .collect(),
        EK::Create(_) => event
            .paths
            .iter()
            .cloned()
            .map(RawFsSignal::Create)
            .collect(),
        EK::Remove(_) => event
            .paths
            .iter()
            .cloned()
            .map(RawFsSignal::Remove)
            .collect(),
        EK::Other if event.need_rescan() => {
            tracing::warn!(
                info = event.info().unwrap_or("no reason given"),
                "[NotifyWatcher] the backend dropped events (Rescan); the poll backstops \
                 repair what was lost"
            );
            Vec::new()
        }
        EK::Access(_) | EK::Any | EK::Other => Vec::new(),
    }
}

/// Pairs the two sides of a rename that a backend reports separately.
///
/// FSEvents (macOS) explicitly "provides no mechanism to associate the old and
/// new sides of a rename event" — `notify` emits `Modify(Name(Any))` for EACH
/// side with no tracker; inotify (Linux) emits `From` then `To`. This state
/// machine handles both: it buffers a `From` side and, when the matching `To`
/// side arrives, emits a single atomic `Rename { from }`. `Both` needs no
/// buffering.
///
/// ## Refutation fix (2026-07-27): a pending `From` is DURABLE
///
/// The pairing runs UPSTREAM of org-relevance filtering (that lives in the
/// `VaultFileWatcher` bridge), so ANY interposing event — an editor lock file,
/// a Dropbox/iCloud/Syncthing daemon write — can land between the two rename
/// halves. Such an interposer must NEVER flush the pending `From`: a flushed
/// `Remove` routes to `on_file_deleted`, whose title-based D3 guard cannot fire
/// before the title has followed, so a LIVE document gets cascade-deleted.
/// Therefore:
///   * **Relevance-gated** — only `.org`-relevant signals touch the buffer; an
///     irrelevant signal passes through WITHOUT disturbing a pending `From`.
///   * **Timeout-only flush** — a pending `From` is flushed as a disclosed
///     `Remove` ONLY once it is older than [`RENAME_PAIR_WINDOW`] (a genuine
///     move-out whose `To` never came). A relevant event interposing WITHIN the
///     window leaves the pending intact — two unrelated org events can
///     legitimately interleave with a rename pair on fsevents.
///   * **Pair at any age** — a `To` always pairs with a `From` that is still
///     pending, also when a loaded machine hands it over late.
///
/// A flushed `Remove` is only a hint: the file sync takes a page away only
/// after a listing that proves its file gone.
///
/// ## Our own atomic write-backs are renames too
///
/// `FileSystem::write` replaces a file by renaming a sibling temp over it, so
/// every write-back reaches this state machine as a `From` half on the temp and
/// a `To` half on the target. Left unrecognized, the temp `From` is filtered as
/// irrelevant while the target `To` claims whatever `From` happens to be
/// pending — turning the most frequent signal in the system into a re-home of
/// an unrelated document. So a temp `From` ARMS a self-replacement instead
/// ([`fs_port::is_atomic_temp`]), and the matching `To` is emitted as the
/// plain write it is, leaving the pending `From` untouched.
#[derive(Debug, Default)]
pub struct RenamePairing {
    pending_from: Option<(PathBuf, Instant)>,
    /// Temp paths of in-flight atomic replacements, armed by their `From`
    /// half. Several can be in flight at once (one per file being written).
    self_replacements: Vec<(PathBuf, Instant)>,
}

impl RenamePairing {
    pub fn new() -> Self {
        Self::default()
    }

    /// Emit a pending `From` as a disclosed `Remove` (its `To` never came).
    fn flush_pending(
        pending: &mut Option<(PathBuf, Instant)>,
        out: &mut Vec<(PathBuf, FileChangeKind)>,
    ) {
        if let Some((from, _)) = pending.take() {
            tracing::warn!(
                from = %from.display(),
                "[NotifyWatcher] rename pairing timed out — no matching `To` side arrived within                  the window; disclosing the orphaned `From` as a Remove (the controller's                  id-based reunification + poll backstop reconcile a genuine move-out)."
            );
            out.push((from, FileChangeKind::Remove));
        }
    }

    /// Flush the pending `From` ONLY if it has aged past the pairing window.
    /// Called when time passes and from plain (non-rename) relevant signals —
    /// never from irrelevant ones, and never for a still-fresh pending.
    fn maybe_timeout_flush(
        pending: &mut Option<(PathBuf, Instant)>,
        now: Instant,
        out: &mut Vec<(PathBuf, FileChangeKind)>,
    ) {
        let stale = pending
            .as_ref()
            .map(|(_, at)| now.duration_since(*at) >= RENAME_PAIR_WINDOW)
            .unwrap_or(false);
        if stale {
            Self::flush_pending(pending, out);
        }
    }

    /// How long the pending `From` still waits for its `To`.
    fn wait(&self, now: Instant) -> Option<Duration> {
        let (_, at) = self.pending_from.as_ref()?;
        Some((*at + RENAME_PAIR_WINDOW).saturating_duration_since(now))
    }

    /// Tells a pending `From` whose window has ended.
    pub fn time_passes(&mut self, now: Instant) -> Vec<(PathBuf, FileChangeKind)> {
        let mut out = Vec::new();
        Self::maybe_timeout_flush(&mut self.pending_from, now, &mut out);
        out
    }

    /// Classify one [`RawFsSignal`] into zero or more `(path, kind)` emissions,
    /// updating the pairing buffer. `now` is the signal's arrival instant
    /// (injected so the timeout is deterministically testable); `is_relevant`
    /// decides whether a path is one the org side tracks (`.org`, not ignored)
    /// — irrelevant signals never disturb a pending rename `From`.
    pub fn classify(
        &mut self,
        signal: &RawFsSignal,
        now: Instant,
        is_relevant: &dyn Fn(&Path) -> bool,
    ) -> Vec<(PathBuf, FileChangeKind)> {
        let mut out: Vec<(PathBuf, FileChangeKind)> = Vec::new();
        let Self {
            pending_from: pending,
            self_replacements,
        } = self;
        self_replacements.retain(|(_, at)| now.duration_since(*at) < RENAME_PAIR_WINDOW);
        match signal {
            RawFsSignal::RenameBoth { from, to } => {
                if crate::fs_port::is_atomic_temp_of(from, to) {
                    // Our own replacement, delivered pre-paired (inotify).
                    out.push((to.clone(), FileChangeKind::Create));
                } else {
                    // Self-contained pair; a concurrent pending is unrelated —
                    // leave it intact (it pairs with its own `To` or times
                    // out).
                    out.push((to.clone(), FileChangeKind::Rename { from: from.clone() }));
                }
            }
            RawFsSignal::RenameFrom(p) => {
                if crate::fs_port::is_atomic_temp(p) {
                    // OUR write-back's source half. It must not become a
                    // pending rename source, and — the whole point — it must
                    // not leave an unrelated pending `From` exposed to its `To`
                    // half below.
                    self_replacements.push((p.clone(), now));
                } else if is_relevant(p) {
                    // A new source side. Supersede any existing pending,
                    // flushing it as a Remove (a distinct file that moved and
                    // never paired). Rare:
                    // one `mv` yields exactly one source side.
                    Self::flush_pending(pending, &mut out);
                    *pending = Some((p.clone(), now));
                    // A real rename is under way: its `To` may land on a file
                    // we just wrote, and pairing that `To` matters more than
                    // recognizing a replacement whose own `To` has already
                    // passed.
                    self_replacements.clear();
                } else {
                    // A folder, for example: told at once, `pending` stays.
                    out.push((p.clone(), FileChangeKind::Remove));
                }
            }
            RawFsSignal::RenameTo(p) => {
                if !is_relevant(p) {
                    out.push((p.clone(), FileChangeKind::Create));
                } else if self_replacements
                    .iter()
                    .any(|(temp, _)| crate::fs_port::is_atomic_temp_of(temp, p))
                {
                    // A write of `p`, not a rename onto it: emit what an
                    // in-place write emitted and leave the pending `From` for
                    // its own `To`. The slot stays armed so the duplicate `To`
                    // fsevents coalescing produces is read the same way.
                    Self::maybe_timeout_flush(pending, now, &mut out);
                    out.push((p.clone(), FileChangeKind::Create));
                } else {
                    match pending.take() {
                        // Pair at ANY age — the window bounds only the unpaired
                        // case, never a real pair whose `To` arrives late.
                        Some((from, _)) => out.push((p.clone(), FileChangeKind::Rename { from })),
                        None => out.push((p.clone(), FileChangeKind::Create)),
                    }
                }
            }
            RawFsSignal::Create(p) => {
                if is_relevant(p) {
                    Self::maybe_timeout_flush(pending, now, &mut out);
                }
                out.push((p.clone(), FileChangeKind::Create));
            }
            RawFsSignal::Modify(p) => {
                if is_relevant(p) {
                    Self::maybe_timeout_flush(pending, now, &mut out);
                }
                out.push((p.clone(), FileChangeKind::Modify));
            }
            RawFsSignal::Remove(p) => {
                if is_relevant(p) {
                    Self::maybe_timeout_flush(pending, now, &mut out);
                }
                out.push((p.clone(), FileChangeKind::Remove));
            }
        }
        out
    }
}

/// Cheap vault-relevance predicate for the pairing buffer: an extension a
/// registered format claims. The full gitignore / VCS-internal filter lives
/// downstream in the `VaultFileWatcher` bridge; here we only need to keep
/// foreign interposers (editor lock files, byte-syncer temp files) from
/// disturbing a pending rename `From`.
fn has_vault_ext(path: &Path, exts: &[String]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| exts.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// Production adapter: wraps `notify::RecommendedWatcher` (fsevents on macOS).
///
/// The OS watcher is built in [`FileChangeSource::arm`], the one step that
/// reads it: an OS that refuses a watcher fails that step, not the
/// construction every subscriber depends on.
pub struct NotifyWatcher {
    extensions: Vec<String>,
    watcher: Mutex<Option<RecommendedWatcher>>,
    tx: broadcast::Sender<FileChange>,
}

static NOTIFY_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl NotifyWatcher {
    /// Watch an org-only vault. The production wiring uses
    /// [`new_unarmed_for_extensions`](Self::new_unarmed_for_extensions) with
    /// the registry's union; this is the single-format convenience the
    /// focused watcher tests drive.
    pub fn new_unarmed() -> Self {
        Self::new_unarmed_for_extensions(vec!["org".to_string()])
    }

    /// Watch a vault whose documents carry `extensions` (lowercase, no leading
    /// dot) — the union of the registered format adapters' claims. Only those
    /// paths may disturb a pending rename half.
    pub fn new_unarmed_for_extensions(extensions: Vec<String>) -> Self {
        let (tx, _) = broadcast::channel(4096);
        Self {
            extensions,
            watcher: Mutex::new(None),
            tx,
        }
    }

    fn build_watcher(&self) -> notify::Result<RecommendedWatcher> {
        let changes = self.tx.clone();
        let extensions = self.extensions.clone();
        let (events_tx, events) = mpsc::channel();
        // The thread ends with the watcher, which owns `events_tx`.
        std::thread::Builder::new()
            .name("vault-watch".into())
            .spawn(move || tell_changes(&events, &changes, &extensions))?;
        notify::recommended_watcher(events_tx)
    }
}

/// Hands on what the OS reports. An event that is here already goes before the
/// end of the pairing window, so a late thread does not split a rename.
fn tell_changes(
    events: &mpsc::Receiver<notify::Result<notify::Event>>,
    changes: &broadcast::Sender<FileChange>,
    extensions: &[String],
) {
    // Cheap extension relevance here; the full gitignore/VCS filter stays in
    // the `VaultFileWatcher` bridge.
    let is_relevant = |p: &Path| has_vault_ext(p, extensions);
    let mut pairing = RenamePairing::new();
    loop {
        // ALLOW(physical_time): `recv_timeout` waits in physical time, and the
        // window goes with it
        let event = match pairing.wait(Instant::now()) {
            Some(wait) => events.recv_timeout(wait),
            None => events.recv().map_err(RecvTimeoutError::from),
        };
        let now = Instant::now();
        let told: Vec<_> = match event {
            Ok(Ok(event)) => notify_event_to_signals(&event, &|p: &Path| p.exists())
                .iter()
                .flat_map(|signal| pairing.classify(signal, now, &is_relevant))
                .collect(),
            Ok(Err(e)) => {
                tracing::error!("[NotifyWatcher] watcher error: {e}");
                continue;
            }
            Err(RecvTimeoutError::Timeout) => pairing.time_passes(now),
            Err(RecvTimeoutError::Disconnected) => return,
        };
        for (path, kind) in told {
            let seq = NOTIFY_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            // send only errors with no subscribers — fine.
            let _ = changes.send(FileChange { path, kind, seq });
        }
    }
}

impl FileChangeSource for NotifyWatcher {
    fn subscribe(&self) -> broadcast::Receiver<FileChange> {
        self.tx.subscribe()
    }

    fn arm(&self, root: &Path) -> std::io::Result<()> {
        let mut slot = self.watcher.lock().expect("NotifyWatcher mutex poisoned");
        *slot = None;
        #[cfg(feature = "crash-injection")]
        if crate::crash_injection::fires("build_watcher") {
            return Err(std::io::Error::other(
                "building the file watcher failed: [crash-injection] the OS refuses a file watcher",
            ));
        }
        let watcher = slot.insert(self.build_watcher().map_err(|e| {
            std::io::Error::other(format!("building the file watcher failed: {e}"))
        })?);
        #[cfg(feature = "crash-injection")]
        if crate::crash_injection::fires("arm_watcher") {
            return Err(std::io::Error::other(
                "[crash-injection] arming the watcher fails",
            ));
        }
        watcher
            .watch(root, RecursiveMode::Recursive)
            .map_err(std::io::Error::other)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use notify::EventKind;
    use notify::event::AccessKind;
    use notify::event::Flag;
    use notify::event::ModifyKind;
    use notify::event::RenameMode;
    use proptest::prelude::*;

    use super::*;

    fn ev(kind: EventKind, paths: &[&str]) -> notify::Event {
        let mut e = notify::Event::new(kind);
        for p in paths {
            e = e.add_path(PathBuf::from(p));
        }
        e
    }

    fn rel(p: &Path) -> bool {
        p.extension().is_some_and(|e| e == "org")
    }

    #[test]
    fn both_side_pairs_into_one_rename() {
        let mut pairing = RenamePairing::new();
        let out = pairing.classify(
            &RawFsSignal::RenameBoth {
                from: PathBuf::from("/vault/a.org"),
                to: PathBuf::from("/vault/b.org"),
            },
            Instant::now(),
            &rel,
        );
        assert_eq!(
            out,
            vec![(
                PathBuf::from("/vault/b.org"),
                FileChangeKind::Rename {
                    from: PathBuf::from("/vault/a.org")
                }
            )]
        );
    }

    #[test]
    fn from_then_to_pairs_into_one_rename() {
        let mut pairing = RenamePairing::new();
        let now = Instant::now();
        let out1 = pairing.classify(&RawFsSignal::RenameFrom("/vault/a.org".into()), now, &rel);
        assert!(out1.is_empty(), "From side is buffered, emits nothing yet");
        let out2 = pairing.classify(&RawFsSignal::RenameTo("/vault/b.org".into()), now, &rel);
        assert_eq!(
            out2,
            vec![(
                PathBuf::from("/vault/b.org"),
                FileChangeKind::Rename {
                    from: PathBuf::from("/vault/a.org")
                }
            )]
        );
    }

    #[test]
    fn notify_any_maps_by_existence_then_pairs() {
        // FSEvents: gone-side then present-side, both `Any`. The mapping
        // resolves each `Any` to From/To via existence; the pairing then
        // unifies them.
        let gone = "/vault/a.org";
        let present = "/vault/b.org";
        let s0 = notify_event_to_signals(
            &ev(
                EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
                &[gone],
            ),
            &|p| p != Path::new(gone),
        );
        assert_eq!(s0, vec![RawFsSignal::RenameFrom(PathBuf::from(gone))]);
        let s1 = notify_event_to_signals(
            &ev(
                EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
                &[present],
            ),
            &|p| p == Path::new(present),
        );
        assert_eq!(s1, vec![RawFsSignal::RenameTo(PathBuf::from(present))]);

        let mut pairing = RenamePairing::new();
        let now = Instant::now();
        assert!(pairing.classify(&s0[0], now, &rel).is_empty());
        assert_eq!(
            pairing.classify(&s1[0], now, &rel),
            vec![(
                PathBuf::from(present),
                FileChangeKind::Rename {
                    from: PathBuf::from(gone)
                }
            )]
        );
    }

    #[derive(Clone, Default)]
    struct CapturedLog(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    proptest! {
        #[test]
        fn an_event_without_a_vault_signal_maps_to_nothing_and_only_a_rescan_warns(
            kind in prop::sample::select(vec![
                EventKind::Any,
                EventKind::Other,
                EventKind::Access(AccessKind::Any),
                EventKind::Access(AccessKind::Read),
            ]),
            rescan in any::<bool>(),
            info in prop::option::of(prop::sample::select(vec![
                "rescan: user dropped",
                "rescan: kernel dropped",
            ])),
            paths in prop::collection::vec("/vault/[a-z]{1,4}\\.org", 0..3),
        ) {
            let mut event = ev(kind, &paths.iter().map(String::as_str).collect::<Vec<_>>());
            if rescan {
                event = event.set_flag(Flag::Rescan);
            }
            if let Some(info) = info {
                event = event.set_info(info);
            }
            let log = CapturedLog::default();
            let writer = log.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .finish();
            let signals = tracing::subscriber::with_default(subscriber, || {
                notify_event_to_signals(&event, &|_| true)
            });
            prop_assert_eq!(signals, Vec::<RawFsSignal>::new());
            let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
            if kind == EventKind::Other && rescan {
                prop_assert!(log.contains("WARN") && log.contains("Rescan"), "{}", log);
                prop_assert!(log.contains(info.unwrap_or("no reason given")), "{}", log);
            } else {
                prop_assert_eq!(log, "");
            }
        }
    }

    proptest! {
        /// Folders beside a page rename: each folder half is told at once, and
        /// what is told about the pages is the same as without the folders.
        #[test]
        fn a_folder_rename_is_told_and_leaves_the_pages_alone(
            signals in prop::collection::vec(
                ("/vault/[ab](\\.org)?", 0..4u8, 0..2 * RENAME_PAIR_WINDOW.as_millis() as u64),
                1..12,
            ),
        ) {
            let start = Instant::now();
            let mut at = start;
            let (mut mixed, mut alone) = (RenamePairing::new(), RenamePairing::new());
            for (path, what, wait) in signals {
                at += Duration::from_millis(wait);
                let path = PathBuf::from(path);
                let signal = match what {
                    0 => RawFsSignal::RenameFrom(path.clone()),
                    1 => RawFsSignal::RenameTo(path.clone()),
                    2 => RawFsSignal::Create(path.clone()),
                    _ => RawFsSignal::Remove(path.clone()),
                };
                let told = mixed.classify(&signal, at, &rel);
                if rel(&path) {
                    prop_assert_eq!(told, alone.classify(&signal, at, &rel));
                } else {
                    let kind = match what {
                        0 | 3 => FileChangeKind::Remove,
                        _ => FileChangeKind::Create,
                    };
                    prop_assert_eq!(told, vec![(path, kind)]);
                }
            }
        }
    }

    #[test]
    fn irrelevant_interposer_must_not_flush_pending() {
        // REFUTATION RED->GREEN (verifier 2026-07-27): a byte-syncer /
        // lock-file write between the two rename halves must NOT flush the
        // pending `From` as a Remove — a flushed Remove cascade-deletes a live
        // doc.
        let mut pairing = RenamePairing::new();
        let now = Instant::now();
        let gone = "/vault/a.org";
        let moved = "/vault/b.org";
        let tmp = "/vault/.syncthing.tmp";
        assert!(
            pairing
                .classify(&RawFsSignal::RenameFrom(gone.into()), now, &rel)
                .is_empty()
        );
        let interposed = pairing.classify(&RawFsSignal::Create(tmp.into()), now, &rel);
        assert!(
            !interposed
                .iter()
                .any(|(p, k)| p == Path::new(gone) && *k == FileChangeKind::Remove),
            "an interposing (byte-syncer) event must NOT flush the pending rename `From`"
        );
        assert_eq!(
            pairing.classify(&RawFsSignal::RenameTo(moved.into()), now, &rel),
            vec![(
                PathBuf::from(moved),
                FileChangeKind::Rename {
                    from: PathBuf::from(gone)
                }
            )],
            "the pair must still complete after the interposer"
        );
    }

    #[test]
    fn relevant_interposer_within_window_does_not_flush() {
        // Two unrelated org events can legitimately interleave with a rename
        // pair on fsevents — a FRESH pending survives a relevant interposer.
        let mut pairing = RenamePairing::new();
        let now = Instant::now();
        pairing.classify(&RawFsSignal::RenameFrom("/vault/a.org".into()), now, &rel);
        let interposed =
            pairing.classify(&RawFsSignal::Create("/vault/other.org".into()), now, &rel);
        assert!(
            !interposed
                .iter()
                .any(|(p, k)| p == Path::new("/vault/a.org") && *k == FileChangeKind::Remove),
            "a relevant interposer WITHIN the window must not flush a fresh pending From"
        );
        assert_eq!(
            pairing.classify(&RawFsSignal::RenameTo("/vault/b.org".into()), now, &rel),
            vec![(
                PathBuf::from("/vault/b.org"),
                FileChangeKind::Rename {
                    from: PathBuf::from("/vault/a.org")
                }
            )]
        );
    }

    #[test]
    fn lone_from_side_flushes_as_remove_on_timeout() {
        // A move OUT of the watched root: source side, no partner. It is
        // flushed as a disclosed Remove ONLY once it ages past the window —
        // triggered by a later RELEVANT event.
        let mut pairing = RenamePairing::new();
        let t0 = Instant::now();
        let gone = "/vault/a.org";
        pairing.classify(&RawFsSignal::RenameFrom(gone.into()), t0, &rel);
        // A relevant event AFTER the window elapses triggers the timeout flush.
        let later = t0 + RENAME_PAIR_WINDOW + Duration::from_millis(1);
        let out = pairing.classify(&RawFsSignal::Create("/vault/c.org".into()), later, &rel);
        assert!(
            out.contains(&(PathBuf::from(gone), FileChangeKind::Remove)),
            "a timed-out pending From is disclosed as a Remove"
        );
        assert!(out.contains(&(PathBuf::from("/vault/c.org"), FileChangeKind::Create)));
    }

    #[test]
    fn irrelevant_event_never_triggers_timeout_flush() {
        // Even a STALE pending must not be flushed by an IRRELEVANT event —
        // relevance-gating protects the buffer end-to-end.
        let mut pairing = RenamePairing::new();
        let t0 = Instant::now();
        pairing.classify(&RawFsSignal::RenameFrom("/vault/a.org".into()), t0, &rel);
        let later = t0 + RENAME_PAIR_WINDOW + Duration::from_millis(1);
        let out = pairing.classify(&RawFsSignal::Create("/vault/.tmp".into()), later, &rel);
        assert!(
            !out.iter().any(|(_, k)| *k == FileChangeKind::Remove),
            "an irrelevant event must never flush the pending From, even when stale"
        );
    }

    #[derive(Debug, Clone)]
    enum Act {
        MoveOut(PathBuf),
        /// The `To` half comes `late` after the `From` half, `noise` between
        /// them.
        Rename {
            from: PathBuf,
            to: PathBuf,
            late: Duration,
            noise: Option<RawFsSignal>,
        },
        Noise(RawFsSignal),
    }

    /// Acts, each with its time after the act before it.
    fn acts() -> impl Strategy<Value = Vec<(Duration, Act)>> {
        let page = || (0..4usize).prop_map(|i| PathBuf::from(format!("/vault/{i}.org")));
        let noise = || {
            prop_oneof![
                page().prop_map(RawFsSignal::Modify),
                Just(RawFsSignal::Create("/vault/.syncthing.tmp".into())),
            ]
        };
        let act = prop_oneof![
            page().prop_map(Act::MoveOut),
            (page(), page(), 0..500u64, prop::option::of(noise())).prop_map(
                |(from, to, late, noise)| Act::Rename {
                    from,
                    to,
                    late: Duration::from_millis(late),
                    noise,
                }
            ),
            noise().prop_map(Act::Noise),
        ];
        let gap = prop_oneof![Just(0u64), 1..500u64, 500..2000u64].prop_map(Duration::from_millis);
        prop::collection::vec((gap, act), 1..12)
    }

    proptest! {
        /// Each page that went is told once and in order: as one `Rename` when
        /// its `To` comes, else as a `Remove` before the window has ended, also
        /// when nothing more happens. The test drives the clock.
        #[test]
        fn a_page_that_went_is_told_within_the_window(acts in acts()) {
            let mut now = Instant::now();
            let (mut signals, mut want) = (Vec::new(), Vec::new());
            for (gap, act) in acts {
                now += gap;
                match act {
                    Act::MoveOut(page) => {
                        signals.push((now, RawFsSignal::RenameFrom(page.clone())));
                        want.push((now, now + RENAME_PAIR_WINDOW, page, FileChangeKind::Remove));
                    }
                    Act::Rename { from, to, late, noise } => {
                        signals.push((now, RawFsSignal::RenameFrom(from.clone())));
                        signals.extend(noise.map(|noise| (now + late / 2, noise)));
                        now += late;
                        signals.push((now, RawFsSignal::RenameTo(to.clone())));
                        want.push((now, now, to, FileChangeKind::Rename { from }));
                    }
                    Act::Noise(noise) => signals.push((now, noise)),
                }
            }

            let mut pairing = RenamePairing::new();
            let mut told = Vec::new();
            let mut clock = signals[0].0;
            for (at, signal) in signals {
                let end = pairing.wait(clock).map(|wait| clock + wait);
                if let Some(end) = end.filter(|end| *end < at) {
                    told.extend(pairing.time_passes(end).into_iter().map(|t| (end, t)));
                }
                told.extend(pairing.classify(&signal, at, &rel).into_iter().map(|t| (at, t)));
                clock = at;
            }
            if let Some(wait) = pairing.wait(clock) {
                let end = clock + wait;
                told.extend(pairing.time_passes(end).into_iter().map(|t| (end, t)));
            }
            told.retain(|(_, (_, kind))| {
                matches!(kind, FileChangeKind::Remove | FileChangeKind::Rename { .. })
            });

            prop_assert_eq!(told.len(), want.len(), "told {:?}, want {:?}", told, want);
            for ((at, (path, kind)), (first, last, page, want)) in told.iter().zip(&want) {
                prop_assert_eq!((path, kind), (page, want));
                prop_assert!(first <= at && at <= last, "{:?} is told too late", page);
            }
        }
    }

    /// The raw-signal sequence the LIVE macOS watcher produces for one atomic
    /// write-back to `page.org`, recorded from `notify_event_to_signals`
    /// (lane-logs/task24-r2-rawsignals.txt). Our replacement announces itself
    /// as a rename: a `From` half on the temp, a `To` half on the target.
    fn atomic_writeback_signals(dir: &Path, target: &str) -> Vec<RawFsSignal> {
        let target = dir.join(target);
        let temp = crate::fs_port::atomic_temp_path(&target).unwrap();
        vec![
            RawFsSignal::Create(temp.clone()),
            RawFsSignal::RenameFrom(temp),
            RawFsSignal::RenameTo(target.clone()),
            RawFsSignal::Create(target),
        ]
    }

    fn drive(
        pairing: &mut RenamePairing,
        signals: &[RawFsSignal],
        now: Instant,
    ) -> Vec<(PathBuf, FileChangeKind)> {
        signals
            .iter()
            .flat_map(|s| pairing.classify(s, now, &rel))
            .collect()
    }

    /// A write-back's `To` half must never be read as the destination of an
    /// unrelated pending rename. Live repro: the user moves `a.org` out of the
    /// vault (its `From` buffers, its `To` is irrelevant), then any write-back
    /// lands — and write-backs are the most frequent relevant signal there is.
    #[test]
    fn a_write_back_never_hijacks_a_pending_rename_from() {
        let dir = Path::new("/vault");
        let mut pairing = RenamePairing::new();
        let now = Instant::now();

        let moved_out = pairing.classify(&RawFsSignal::RenameFrom(dir.join("a.org")), now, &rel);
        assert!(moved_out.is_empty(), "the From side only buffers");

        let out = drive(
            &mut pairing,
            &atomic_writeback_signals(dir, "page.org"),
            now,
        );

        assert!(
            !out.iter()
                .any(|(_, k)| matches!(k, FileChangeKind::Rename { .. })),
            "the write-back was emitted as a document rename: {out:?}"
        );
        assert!(
            out.iter().any(|(p, _)| *p == dir.join("page.org")),
            "the write-back must still reach the target: {out:?}"
        );
    }

    /// The pending `From` is not swallowed either: once it ages out, it still
    /// surfaces as its own `Remove` — exactly what an in-place write produced.
    #[test]
    fn a_stale_pending_from_still_surfaces_across_a_write_back() {
        let dir = Path::new("/vault");
        let mut pairing = RenamePairing::new();
        let t0 = Instant::now();
        pairing.classify(&RawFsSignal::RenameFrom(dir.join("a.org")), t0, &rel);

        let later = t0 + RENAME_PAIR_WINDOW + Duration::from_millis(1);
        let out = drive(
            &mut pairing,
            &atomic_writeback_signals(dir, "page.org"),
            later,
        );

        assert!(
            out.contains(&(dir.join("a.org"), FileChangeKind::Remove)),
            "the moved-out page never got its Remove: {out:?}"
        );
        assert!(
            !out.iter()
                .any(|(_, k)| matches!(k, FileChangeKind::Rename { .. })),
            "{out:?}"
        );
    }

    /// The suppression is scoped to OUR temp: a genuine rename onto the same
    /// target still pairs, even when a write-back to it armed the recognition
    /// moments earlier.
    #[test]
    fn a_genuine_rename_onto_a_written_back_target_still_pairs() {
        let dir = Path::new("/vault");
        let mut pairing = RenamePairing::new();
        let now = Instant::now();

        drive(
            &mut pairing,
            &atomic_writeback_signals(dir, "page.org"),
            now,
        );
        pairing.classify(&RawFsSignal::RenameFrom(dir.join("other.org")), now, &rel);
        let out = pairing.classify(&RawFsSignal::RenameTo(dir.join("page.org")), now, &rel);

        assert_eq!(
            out,
            vec![(
                dir.join("page.org"),
                FileChangeKind::Rename {
                    from: dir.join("other.org")
                }
            )],
            "a real rename onto the target was degraded to a plain write"
        );
    }

    /// Backends that pair both halves themselves (inotify) must read our
    /// replacement the same way: a write, not a re-home.
    #[test]
    fn a_both_sided_rename_from_our_temp_is_not_a_rehome() {
        let dir = Path::new("/vault");
        let target = dir.join("page.org");
        let mut pairing = RenamePairing::new();
        let out = pairing.classify(
            &RawFsSignal::RenameBoth {
                from: crate::fs_port::atomic_temp_path(&target).unwrap(),
                to: target.clone(),
            },
            Instant::now(),
            &rel,
        );
        assert_eq!(out, vec![(target, FileChangeKind::Create)], "{out:?}");
    }

    type Seen = Vec<(String, FileChangeKind)>;

    /// How long a live test waits for FSEvents; a loaded machine delays
    /// delivery by seconds.
    const LIVE_BUDGET: Duration = Duration::from_secs(30);

    /// Collects changes until `done` holds or [`LIVE_BUDGET`] passes. After
    /// each quiet spell longer than [`RENAME_PAIR_WINDOW`] it rewrites
    /// `nudge`. Panics when no nudge came back, so a stalled `fseventsd` is
    /// not reported as a lost event.
    async fn collect_until(
        rx: &mut broadcast::Receiver<FileChange>,
        nudge: &Path,
        done: impl Fn(&Seen) -> bool,
    ) -> Seen {
        let deadline = Instant::now() + LIVE_BUDGET;
        let quiet = RENAME_PAIR_WINDOW + Duration::from_millis(100);
        let mut seen = Seen::new();
        while !done(&seen) && Instant::now() < deadline {
            match tokio::time::timeout(quiet, rx.recv()).await {
                Ok(change) => {
                    let change = change.expect("watcher channel closed");
                    let name = change.path.file_name().unwrap().to_string_lossy();
                    seen.push((name.to_string(), change.kind));
                }
                Err(_) => std::fs::write(nudge, b"* nudge").unwrap(),
            }
        }
        let nudge_name = nudge.file_name().unwrap().to_string_lossy();
        assert!(
            done(&seen) || seen.iter().any(|(n, _)| *n == nudge_name),
            "the watch stalled: no event for {nudge_name} within {LIVE_BUDGET:?}: {seen:?}"
        );
        seen
    }

    /// Arms a watcher on a fresh vault and returns once the watch delivers:
    /// FSEvents drops what happens before the stream starts.
    async fn armed_vault() -> (
        tempfile::TempDir,
        PathBuf,
        NotifyWatcher,
        broadcast::Receiver<FileChange>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let watcher = NotifyWatcher::new_unarmed();
        let mut rx = watcher.subscribe();
        watcher.arm(&root).unwrap();
        let live = root.join("live.org");
        collect_until(&mut rx, &live, |s| s.iter().any(|(n, _)| n == "live.org")).await;
        (dir, root, watcher, rx)
    }

    /// Writes `files`, then waits until FSEvents has delivered all of them:
    /// it delivers in event order, so the `seeded.org` marker comes last.
    async fn seed(rx: &mut broadcast::Receiver<FileChange>, root: &Path, files: &[&str]) {
        for f in files {
            std::fs::write(root.join(f), b"* seed").unwrap();
        }
        let marker = root.join("seeded.org");
        std::fs::write(&marker, b"* seeded").unwrap();
        collect_until(rx, &marker, |s| s.iter().any(|(n, _)| n == "seeded.org")).await;
    }

    /// End-to-end on the PRODUCTION watcher: the scenario as a user runs it.
    #[tokio::test]
    async fn a_live_write_back_after_a_move_out_does_not_rehome_the_moved_page() {
        let outside = tempfile::tempdir().unwrap();
        let (_dir, root, _watcher, mut rx) = armed_vault().await;
        seed(&mut rx, &root, &["page.org", "a.org"]).await;

        std::fs::rename(root.join("a.org"), outside.path().join("moved.txt")).unwrap();
        crate::fs_port::write_atomic_blocking(&root.join("page.org"), b"* new").unwrap();

        let seen = collect_until(&mut rx, &root.join("nudge.org"), |s| {
            s.iter()
                .any(|(_, k)| matches!(k, FileChangeKind::Rename { .. }))
                || (s.contains(&("a.org".to_string(), FileChangeKind::Remove))
                    && s.iter().any(|(n, _)| n == "page.org"))
        })
        .await;
        assert!(
            !seen
                .iter()
                .any(|(_, k)| matches!(k, FileChangeKind::Rename { .. })),
            "the write-back re-homed the moved-out page: {seen:?}"
        );
        assert!(
            seen.contains(&("a.org".to_string(), FileChangeKind::Remove)),
            "the genuine move-out lost its Remove: {seen:?}"
        );
        assert!(
            seen.iter()
                .any(|(n, k)| n == "page.org" && *k != FileChangeKind::Remove),
            "the write-back never reached the target: {seen:?}"
        );
    }

    /// A person moves a page out of the vault and does nothing more there. No
    /// property test: each case waits for the watcher of the OS.
    #[tokio::test]
    async fn a_live_move_out_is_told_without_a_later_event() {
        for was_back in [false, true] {
            let outside = tempfile::tempdir().unwrap();
            let (_dir, root, _watcher, mut rx) = armed_vault().await;
            seed(&mut rx, &root, &["a.org"]).await;
            let (page, aside) = (root.join("a.org"), outside.path().join("a.org"));
            if was_back {
                std::fs::rename(&page, &aside).unwrap();
                std::fs::rename(&aside, &page).unwrap();
                let back = async { while rx.recv().await.unwrap().path != page {} };
                tokio::time::timeout(LIVE_BUDGET, back).await.unwrap();
                tokio::time::sleep(Duration::from_millis(200)).await;
                while rx.try_recv().is_ok() {}
            }
            std::fs::rename(&page, &aside).unwrap();
            let heard = async { while rx.recv().await.unwrap().path != page {} };
            let heard = tokio::time::timeout(LIVE_BUDGET, heard).await;
            assert!(
                heard.is_ok(),
                "nobody hears that a page went, was back: {was_back}"
            );
        }
    }

    /// The same for a folder with pages. The OS tells the folder and no page in
    /// it.
    #[tokio::test]
    async fn a_live_folder_move_out_is_told_without_a_later_event() {
        for was_back in [false, true] {
            let outside = tempfile::tempdir().unwrap();
            let (_dir, root, _watcher, mut rx) = armed_vault().await;
            let (folder, aside) = (root.join("pages"), outside.path().join("pages"));
            std::fs::create_dir(&folder).unwrap();
            seed(&mut rx, &root, &["pages/a.org", "pages/b.org"]).await;
            if was_back {
                std::fs::rename(&folder, &aside).unwrap();
                std::fs::rename(&aside, &folder).unwrap();
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            while rx.try_recv().is_ok() {}
            std::fs::rename(&folder, &aside).unwrap();
            let heard = async { while rx.recv().await.unwrap().path != folder {} };
            let heard = tokio::time::timeout(LIVE_BUDGET, heard).await;
            assert!(
                heard.is_ok(),
                "nobody hears that a folder went, was back: {was_back}"
            );
        }
    }

    /// The other half of the live guarantee: a genuine in-vault rename still
    /// arrives as ONE atomic `Rename`, so the recognition above cannot have
    /// bought its safety by suppressing real renames.
    #[tokio::test]
    async fn a_live_in_vault_rename_still_arrives_as_one_atomic_rename() {
        let (_dir, root, _watcher, mut rx) = armed_vault().await;
        crate::fs_port::write_atomic_blocking(&root.join("page.org"), b"* seed").unwrap();
        seed(&mut rx, &root, &["a.org"]).await;

        std::fs::rename(root.join("a.org"), root.join("b.org")).unwrap();

        let is_pair = |(n, k): &(String, FileChangeKind)| {
            n == "b.org" && matches!(k, FileChangeKind::Rename { from } if from.ends_with("a.org"))
        };
        let seen = collect_until(&mut rx, &root.join("nudge.org"), |s| s.iter().any(is_pair)).await;
        assert!(
            seen.iter().any(is_pair),
            "the in-vault rename lost its pairing: {seen:?}"
        );
    }

    /// An example, because only the OS decides how it reports a folder: one
    /// rename, one move, one move out of the vault and one into it.
    #[tokio::test]
    async fn a_live_folder_rename_or_move_tells_both_paths() {
        let outside = tempfile::tempdir().unwrap();
        let (_dir, root, _watcher, mut rx) = armed_vault().await;
        let away = outside.path().join("away");
        for folder in ["old", "sub"] {
            std::fs::create_dir(root.join(folder)).unwrap();
        }
        seed(&mut rx, &root, &["old/page.org"]).await;

        for (from, to) in [
            (root.join("old"), root.join("new")),
            (root.join("new"), root.join("sub/moved")),
            (root.join("sub/moved"), away.clone()),
            (away, root.join("back")),
        ] {
            std::fs::rename(&from, &to).unwrap();
            let expected: Vec<String> = [&from, &to]
                .into_iter()
                .filter(|path| path.starts_with(&root))
                .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
                .collect();
            let tells = |seen: &Seen, name: &String| {
                seen.iter().any(|(n, kind)| {
                    n == name
                        || matches!(kind, FileChangeKind::Rename { from } if from.ends_with(name))
                })
            };
            let seen = collect_until(&mut rx, &root.join("nudge.org"), |seen| {
                expected.iter().all(|name| tells(seen, name))
            })
            .await;
            for name in &expected {
                assert!(
                    tells(&seen, name),
                    "{from:?} -> {to:?}: {name} was not told: {seen:?}"
                );
            }
        }
    }
}
