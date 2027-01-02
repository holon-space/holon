//! The vault of a test: a real folder. Each change that the test makes is told
//! to the app at once, so a settle knows when the app heard of all of them.
//! A program that writes at the same moment, a disk that refuses and a file
//! that nobody can read yet are played in the file port of the product.

use std::collections::BTreeSet;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;

use async_trait::async_trait;
use holon_file_sync::file_port::DiskSeen;
use holon_file_sync::file_port::Failure;
use holon_file_sync::file_port::FileChange as PortChange;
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
use holon_file_sync::types::FileKey;
use holon_file_sync::types::Reason;
use holon_file_sync::types::Stamp;
use holon_file_sync::types::TextHash;
use holon_file_sync::types::WallTime;
use holon_filesystem::FileChange;
use holon_filesystem::FileChangeKind;
use holon_filesystem::FileChangeSource;
use holon_filesystem::FileMeta;
use holon_filesystem::FileStamp;
use holon_filesystem::FileSystem;
use holon_filesystem::RealFileSystem;
use holon_filesystem::ScannedEntries;
use holon_filesystem::StampedRead;
use holon_filesystem::WriteBack;
use holon_filesystem::fs_port::SlotBefore;
use holon_filesystem::fs_port::SlotText;
use holon_filesystem::state_dir::EntryKind;
use tokio::sync::broadcast;
use tokio::sync::watch;

/// More than any test makes between two reads of a subscriber.
const TOLD: usize = 65_536;

#[derive(Default)]
struct State {
    /// The seq of the last change that was told.
    told: u64,
    write_targets: Vec<PathBuf>,
    /// Which of the next writes of the product fail; 0 is the next one.
    failing_writes: Range<usize>,
    read_only: bool,
    churning: BTreeSet<PathBuf>,
    failing: BTreeSet<PathBuf>,
    losing: BTreeSet<PathBuf>,
    /// The files with these endings cannot be read yet.
    held_endings: BTreeSet<String>,
    /// The product asked for them while they were held.
    refused_reads: BTreeSet<PathBuf>,
}

pub struct VaultFiles {
    state: Mutex<State>,
    changes: broadcast::Sender<FileChange>,
    scans_held: watch::Sender<bool>,
    scans_parked: watch::Sender<usize>,
}

impl Default for VaultFiles {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            changes: broadcast::channel(TOLD).0,
            scans_held: watch::Sender::new(false),
            scans_parked: watch::Sender::new(0),
        }
    }
}

impl VaultFiles {
    /// For the same vault in another folder.
    pub fn for_a_copy(&self) -> Self {
        let state = self.lock();
        assert!(
            state.failing_writes.is_empty()
                && !state.read_only
                && state.churning.is_empty()
                && state.failing.is_empty()
                && state.losing.is_empty()
                && state.held_endings.is_empty()
                && !*self.scans_held.borrow(),
            "a copy of a vault while a fault is armed"
        );
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("no user of the vault panics")
    }

    pub fn last_change_seq(&self) -> u64 {
        self.lock().told
    }

    /// Each path that the product or the test wrote to or tried to, in order.
    pub fn write_targets(&self) -> Vec<PathBuf> {
        self.lock().write_targets.clone()
    }

    pub fn fail_next_write_commit(&self) {
        self.fail_write_commits(0..1);
    }

    /// The writes of the product in `which` fail; 0 is the next one.
    pub fn fail_write_commits(&self, which: Range<usize>) {
        self.lock().failing_writes = which;
    }

    /// Ends [`Self::fail_write_commits`]; true when the first of them came.
    pub fn clear_failing_write_commits(&self) -> bool {
        std::mem::take(&mut self.lock().failing_writes).start == 0
    }

    pub fn set_read_only(&self, read_only: bool) {
        self.lock().read_only = read_only;
    }

    /// Each listing of the vault waits until [`Self::release_scans`].
    pub fn hold_scans(&self) {
        self.scans_held.send_replace(true);
    }

    pub fn release_scans(&self) {
        self.scans_held.send_replace(false);
    }

    /// Until a listing waits.
    pub async fn scan_parked(&self) {
        let mut parked = self.scans_parked.subscribe();
        let seen = parked.wait_for(|parked| *parked > 0).await;
        seen.expect("the vault owns the sender");
    }

    async fn wait_while_scans_are_held(&self) {
        let mut held = self.scans_held.subscribe();
        if *held.borrow_and_update() {
            self.scans_parked.send_modify(|parked| *parked += 1);
            let free = held.wait_for(|held| !held).await;
            free.expect("the vault owns the sender");
            self.scans_parked.send_modify(|parked| *parked -= 1);
        }
    }

    /// Some program saves `path` with its own bytes just before each write of
    /// the product to it.
    pub fn arm_write_churn(&self, path: &Path) {
        assert!(path.is_file(), "arm_write_churn: no file {path:?}");
        let new = self.lock().churning.insert(path.to_path_buf());
        assert!(new, "arm_write_churn: {path:?} is already armed");
    }

    pub fn disarm_write_churn(&self, path: &Path) {
        let armed = self.lock().churning.remove(path);
        assert!(armed, "disarm_write_churn: {path:?} is not armed");
    }

    /// The disk refuses each write of the product to `path`.
    pub fn arm_write_failure(&self, path: &Path) {
        assert!(path.is_file(), "arm_write_failure: no file {path:?}");
        let new = self.lock().failing.insert(path.to_path_buf());
        assert!(new, "arm_write_failure: {path:?} is already armed");
    }

    pub fn clear_write_faults(&self, path: &Path) {
        let mut state = self.lock();
        state.churning.remove(path);
        state.failing.remove(path);
    }

    /// The app does not hear of the next change of `path`.
    pub fn lose_next_change(&self, path: &Path) {
        self.lock().losing.insert(path.to_path_buf());
    }

    pub fn hold_reads_with_extension(&self, ending: &str) {
        self.lock().held_endings.insert(ending.to_string());
    }

    pub fn release_reads_with_extension(&self, ending: &str) {
        let mut state = self.lock();
        assert!(state.held_endings.remove(ending), "{ending} is not held");
        let refused = std::mem::take(&mut state.refused_reads);
        drop(state);
        for path in refused {
            self.tell(&path, FileChangeKind::Modify);
        }
    }

    fn held(&self, path: &Path) -> Option<Reason> {
        let mut state = self.lock();
        let ending = path.extension()?.to_str()?;
        if !state.held_endings.contains(ending) {
            return None;
        }
        state.refused_reads.insert(path.to_path_buf());
        Some(Reason("the file cannot be read yet".into()))
    }

    pub fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }

    pub fn mkdir_all(&self, path: &Path) {
        std::fs::create_dir_all(path).unwrap_or_else(|e| panic!("make the folder {path:?}: {e}"));
    }

    /// The same bytes with a new time.
    pub fn touch_file(&self, path: &Path) -> std::io::Result<()> {
        let file = std::fs::File::options().write(true).open(path)?;
        file.set_modified(std::time::SystemTime::now())?;
        self.tell(path, FileChangeKind::Modify);
        Ok(())
    }

    pub fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        std::fs::remove_file(path)?;
        self.moved(path, None);
        self.tell(path, FileChangeKind::Remove);
        Ok(())
    }

    pub fn rename_file(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        std::fs::rename(from, to)?;
        self.moved(from, Some(to));
        let from = from.to_path_buf();
        self.tell(to, FileChangeKind::Rename { from });
        Ok(())
    }

    /// An armed churn or failure goes with the file.
    fn moved(&self, from: &Path, to: Option<&Path>) {
        let mut state = self.lock();
        let State {
            churning, failing, ..
        } = &mut *state;
        for armed in [churning, failing] {
            if armed.remove(from) {
                armed.extend(to.map(Path::to_path_buf));
            }
        }
    }

    fn tell(&self, path: &Path, kind: FileChangeKind) {
        let mut state = self.lock();
        let (path, kind) = if state.losing.remove(path) {
            // A hidden file is no page: only the seq arrives.
            (path.with_file_name(".lost"), FileChangeKind::Modify)
        } else {
            (path.to_path_buf(), kind)
        };
        state.told += 1;
        let seq = state.told;
        // An error means that no app runs.
        let _ = self.changes.send(FileChange { path, kind, seq });
    }

    fn tell_write(&self, path: &Path, was_there: bool) {
        self.tell(
            path,
            if was_there {
                FileChangeKind::Modify
            } else {
                FileChangeKind::Create
            },
        );
    }

    /// Why a write of the product to `path` fails now.
    fn refuses(&self, path: &Path) -> Option<Reason> {
        let mut state = self.lock();
        state.write_targets.push(path.to_path_buf());
        let Range { start, end } = state.failing_writes;
        let this_one = start == 0 && end > 0;
        state.failing_writes = start.saturating_sub(1)..end.saturating_sub(1);
        (this_one || state.read_only || state.failing.contains(path))
            .then(|| Reason("the disk of the test refuses the write".into()))
    }
}

impl FileChangeSource for VaultFiles {
    fn subscribe(&self) -> broadcast::Receiver<FileChange> {
        self.changes.subscribe()
    }

    fn arm(&self, _: &Path) -> std::io::Result<()> {
        if holon_filesystem::crash_injection::fires("arm_watcher") {
            return Err(std::io::Error::other(
                "[crash-injection] arming the watcher fails",
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl FileSystem for VaultFiles {
    async fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
        RealFileSystem.read_to_string(path).await
    }
    async fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        RealFileSystem.read(path).await
    }
    async fn read_stamped(&self, path: &Path) -> std::io::Result<StampedRead> {
        RealFileSystem.read_stamped(path).await
    }
    async fn write_if_unchanged(
        &self,
        path: &Path,
        expected: &FileStamp,
        contents: &[u8],
    ) -> std::io::Result<WriteBack> {
        self.lock().write_targets.push(path.to_path_buf());
        let end = RealFileSystem
            .write_if_unchanged(path, expected, contents)
            .await?;
        self.tell(path, FileChangeKind::Modify);
        Ok(end)
    }
    async fn write_swapping(
        &self,
        path: &Path,
        contents: &[u8],
        slot: SlotBefore,
    ) -> std::io::Result<Option<String>> {
        self.lock().write_targets.push(path.to_path_buf());
        let end = RealFileSystem.write_swapping(path, contents, slot).await?;
        self.tell(path, FileChangeKind::Modify);
        Ok(end)
    }
    async fn write_new(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        self.lock().write_targets.push(path.to_path_buf());
        RealFileSystem.write_new(path, contents).await?;
        self.tell(path, FileChangeKind::Create);
        Ok(())
    }
    async fn write(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        self.lock().write_targets.push(path.to_path_buf());
        let was_there = path.exists();
        RealFileSystem.write(path, contents).await?;
        self.tell_write(path, was_there);
        Ok(())
    }
    async fn remove(&self, path: &Path) -> std::io::Result<()> {
        RealFileSystem.remove(path).await?;
        self.moved(path, None);
        self.tell(path, FileChangeKind::Remove);
        Ok(())
    }
    async fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.rename_file(from, to)
    }
    async fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFileSystem.create_dir_all(path).await
    }
    fn entry_at(&self, path: &Path) -> std::io::Result<Option<EntryKind>> {
        RealFileSystem.entry_at(path)
    }
    fn list_dir(&self, dir: &Path) -> std::io::Result<Vec<PathBuf>> {
        RealFileSystem.list_dir(dir)
    }
    async fn read_own_file(&self, path: &Path) -> std::io::Result<Option<String>> {
        RealFileSystem.read_own_file(path).await
    }
    async fn read_exchange_slot(
        &self,
        page: &Path,
        recorded: Option<u64>,
    ) -> std::io::Result<Option<SlotText>> {
        RealFileSystem.read_exchange_slot(page, recorded).await
    }
    fn create_dir(&self, path: &Path) -> std::io::Result<()> {
        RealFileSystem.create_dir(path)
    }
    async fn scan_directory(&self, root: &Path) -> std::io::Result<ScannedEntries> {
        self.wait_while_scans_are_held().await;
        RealFileSystem.scan_directory(root).await
    }
    async fn metadata(&self, path: &Path) -> std::io::Result<FileMeta> {
        RealFileSystem.metadata(path).await
    }
    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        RealFileSystem.canonicalize(path)
    }
}

/// The file port of the product with the holds and faults of a test.
pub struct VaultPort {
    pub disk: Arc<dyn FilePort>,
    pub vault: Arc<VaultFiles>,
    pub root: PathBuf,
}

impl VaultPort {
    fn at(&self, file: &FileKey) -> PathBuf {
        self.root.join(file.as_str())
    }

    async fn churn(&self, path: &Path) {
        if self.vault.lock().churning.contains(path) {
            let bytes = std::fs::read(path);
            let bytes = bytes.unwrap_or_else(|e| panic!("churn: read {path:?}: {e}"));
            let saved = RealFileSystem.write(path, &bytes).await;
            saved.unwrap_or_else(|e| panic!("churn: save {path:?}: {e}"));
            self.vault.tell(path, FileChangeKind::Modify);
        }
    }
}

#[async_trait]
impl FilePort for VaultPort {
    async fn read(&self, file: &FileKey) -> DiskSeen {
        match self.vault.held(&self.at(file)) {
            Some(why) => DiskSeen::Unreadable(why),
            None => self.disk.read(file).await,
        }
    }

    async fn list(&self, scope: &Scope, known: Option<Known>) -> Result<Listing, ListError> {
        self.vault.wait_while_scans_are_held().await;
        let mut listing = self.disk.list(scope, known).await?;
        for (file, seen) in &mut listing.texts {
            if let Some(why) = self.vault.held(&self.at(file)) {
                *seen = DiskSeen::Unreadable(why);
            }
        }
        Ok(listing)
    }

    async fn change(&self, change: &PortChange, slot: &SlotName) -> FileEnd {
        let path = self.at(change.path());
        holon_filesystem::crash_injection::render_reached(&path).await;
        if let Some(why) = self.vault.refuses(&path) {
            return FileEnd::NotStarted(Failure::Now(why));
        }
        self.churn(&path).await;
        let end = self.disk.change(change, slot).await;
        if let FileEnd::Changed { .. } = end {
            match change {
                PortChange::Remove { .. } => self.vault.moved(&path, None),
                PortChange::Move { to, .. } => {
                    let to = self.at(to);
                    self.vault.moved(&path, Some(&to));
                    self.vault.lock().write_targets.push(to);
                }
                PortChange::New { .. } | PortChange::Exchange { .. } => {}
            }
        }
        end
    }

    async fn free_slot(&self, file: &FileKey) -> Result<SlotName, Failure> {
        self.disk.free_slot(file).await
    }

    async fn look_at_slot(&self, slot: &SlotName) -> SlotSeen {
        self.disk.look_at_slot(slot).await
    }

    async fn read_slot(&self, slot: &SlotName) -> DiskSeen {
        self.disk.read_slot(slot).await
    }

    async fn remove_slot(
        &self,
        slot: &SlotName,
        decided: &(Stamp, TextHash),
        without_answer: WithoutAnswer,
    ) -> SlotEnd {
        self.disk.remove_slot(slot, decided, without_answer).await
    }

    async fn keep(&self, copy: &KeptCopy, at: WallTime) -> Result<FileKey, Reason> {
        let beside = copy.beside.as_ref();
        let near = beside.map_or_else(|| self.root.clone(), |file| self.at(file));
        match self.vault.refuses(&near) {
            Some(why) => Err(why),
            None => self.disk.keep(copy, at).await,
        }
    }
}
