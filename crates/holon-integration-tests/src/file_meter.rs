//! Layers around the file system port and around the two ports of the file
//! sync that keep every call, and a clock whose awake time a test moves.

use std::fmt::Display;
use std::io::Result;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use holon_api::Clock;
use holon_api::Mono;
use holon_api::SystemClock;
use holon_api::TestClock;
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
use holon_file_sync::types::FileKey;
use holon_file_sync::types::Reason;
use holon_file_sync::types::Stamp;
use holon_file_sync::types::TextHash;
use holon_file_sync::types::WallTime;
use holon_filesystem::FileMeta;
use holon_filesystem::FileStamp;
use holon_filesystem::FileSystem;
use holon_filesystem::ScannedEntries;
use holon_filesystem::StampedRead;
use holon_filesystem::WriteBack;
use holon_filesystem::fs_port::SlotBefore;
use holon_filesystem::fs_port::SlotText;
use holon_filesystem::state_dir::EntryKind;

/// The calls since the last [`take`](Self::take), in their order.
#[derive(Default)]
pub struct FileCalls {
    made: Mutex<Vec<String>>,
    running: AtomicUsize,
}

struct Runs<'a>(&'a AtomicUsize);

impl Drop for Runs<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl FileCalls {
    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.made.lock().expect("no call panics"))
    }

    /// How many calls at the ports of the file sync have no end yet.
    pub fn running(&self) -> usize {
        self.running.load(Ordering::SeqCst)
    }

    fn start(&self) -> Runs<'_> {
        self.running.fetch_add(1, Ordering::SeqCst);
        Runs(&self.running)
    }

    fn add(&self, call: &str, on: impl Display) {
        self.made
            .lock()
            .expect("no call panics")
            .push(format!("{call} {on}"));
    }
}

pub struct MeteredFiles<F: ?Sized> {
    pub calls: Arc<FileCalls>,
    pub inner: Arc<F>,
}

#[async_trait]
impl FileSystem for MeteredFiles<dyn FileSystem> {
    async fn read_to_string(&self, path: &Path) -> Result<String> {
        self.calls.add("read_to_string", path.display());
        self.inner.read_to_string(path).await
    }
    async fn read(&self, path: &Path) -> Result<Vec<u8>> {
        self.calls.add("read", path.display());
        self.inner.read(path).await
    }
    async fn read_lines_until(
        &self,
        path: &Path,
        stop: for<'s> fn(&'s str) -> bool,
    ) -> Result<String> {
        self.calls.add("read_lines_until", path.display());
        self.inner.read_lines_until(path, stop).await
    }
    async fn read_stamped(&self, path: &Path) -> Result<StampedRead> {
        self.calls.add("read_stamped", path.display());
        self.inner.read_stamped(path).await
    }
    async fn write_if_unchanged(
        &self,
        path: &Path,
        expected: &FileStamp,
        contents: &[u8],
    ) -> Result<WriteBack> {
        self.calls.add("write_if_unchanged", path.display());
        self.inner
            .write_if_unchanged(path, expected, contents)
            .await
    }
    async fn write_swapping(
        &self,
        path: &Path,
        contents: &[u8],
        slot: SlotBefore,
    ) -> Result<Option<String>> {
        self.calls.add("write_swapping", path.display());
        self.inner.write_swapping(path, contents, slot).await
    }
    async fn write_new(&self, path: &Path, contents: &[u8]) -> Result<()> {
        self.calls.add("write_new", path.display());
        self.inner.write_new(path, contents).await
    }
    async fn write(&self, path: &Path, contents: &[u8]) -> Result<()> {
        self.calls.add("write", path.display());
        self.inner.write(path, contents).await
    }
    async fn remove(&self, path: &Path) -> Result<()> {
        self.calls.add("remove", path.display());
        self.inner.remove(path).await
    }
    async fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        self.calls.add("rename", from.display());
        self.inner.rename(from, to).await
    }
    async fn create_dir_all(&self, path: &Path) -> Result<()> {
        self.calls.add("create_dir_all", path.display());
        self.inner.create_dir_all(path).await
    }
    fn entry_at(&self, path: &Path) -> Result<Option<EntryKind>> {
        self.calls.add("entry_at", path.display());
        self.inner.entry_at(path)
    }
    fn list_dir(&self, dir: &Path) -> Result<Vec<PathBuf>> {
        self.calls.add("list_dir", dir.display());
        self.inner.list_dir(dir)
    }
    async fn read_own_file(&self, path: &Path) -> Result<Option<String>> {
        self.calls.add("read_own_file", path.display());
        self.inner.read_own_file(path).await
    }
    async fn read_exchange_slot(
        &self,
        page: &Path,
        recorded: Option<u64>,
    ) -> Result<Option<SlotText>> {
        self.calls.add("read_exchange_slot", page.display());
        self.inner.read_exchange_slot(page, recorded).await
    }
    fn create_dir(&self, path: &Path) -> Result<()> {
        self.calls.add("create_dir", path.display());
        self.inner.create_dir(path)
    }
    async fn scan_directory(&self, root: &Path) -> Result<ScannedEntries> {
        self.calls.add("scan_directory", root.display());
        self.inner.scan_directory(root).await
    }
    async fn metadata(&self, path: &Path) -> Result<FileMeta> {
        self.calls.add("metadata", path.display());
        self.inner.metadata(path).await
    }
    fn exists(&self, path: &Path) -> bool {
        self.calls.add("exists", path.display());
        self.inner.exists(path)
    }
    fn canonicalize(&self, path: &Path) -> Result<PathBuf> {
        self.calls.add("canonicalize", path.display());
        self.inner.canonicalize(path)
    }
}

/// A port of the file sync, each call kept.
pub struct MeteredPort<P: ?Sized> {
    pub calls: Arc<FileCalls>,
    pub inner: Arc<P>,
}

#[async_trait]
impl FilePort for MeteredPort<dyn FilePort> {
    async fn read(&self, file: &FileKey) -> DiskSeen {
        let _runs = self.calls.start();
        self.calls.add("read", file.as_str());
        self.inner.read(file).await
    }
    async fn list(
        &self,
        scope: &Scope,
        known: Option<Known>,
    ) -> std::result::Result<Listing, ListError> {
        let _runs = self.calls.start();
        let end = self.inner.list(scope, known).await;
        let read = end.as_ref().map_or(0, |l| l.texts.len() + l.went.len());
        self.calls.add("list", format!("{scope:?}, {read} read"));
        end
    }
    async fn change(&self, change: &FileChange, slot: &SlotName) -> FileEnd {
        let _runs = self.calls.start();
        self.calls.add("change", change.path().as_str());
        self.inner.change(change, slot).await
    }
    async fn free_slot(&self, file: &FileKey) -> std::result::Result<SlotName, Failure> {
        let _runs = self.calls.start();
        self.calls.add("free_slot", file.as_str());
        self.inner.free_slot(file).await
    }
    async fn look_at_slot(&self, slot: &SlotName) -> SlotSeen {
        let _runs = self.calls.start();
        self.calls.add("look_at_slot", &slot.0);
        self.inner.look_at_slot(slot).await
    }
    async fn read_slot(&self, slot: &SlotName) -> DiskSeen {
        let _runs = self.calls.start();
        self.calls.add("read_slot", &slot.0);
        self.inner.read_slot(slot).await
    }
    async fn remove_slot(
        &self,
        slot: &SlotName,
        decided: &(Stamp, TextHash),
        without_answer: WithoutAnswer,
    ) -> SlotEnd {
        let _runs = self.calls.start();
        self.calls.add("remove_slot", &slot.0);
        self.inner.remove_slot(slot, decided, without_answer).await
    }
    async fn keep(&self, copy: &KeptCopy, at: WallTime) -> std::result::Result<FileKey, Reason> {
        let _runs = self.calls.start();
        self.calls.add("keep", "a copy");
        self.inner.keep(copy, at).await
    }
}

#[async_trait]
impl StorePort for MeteredPort<dyn StorePort> {
    async fn view(&self, wants: &Wants) -> std::result::Result<StoreView, EndNotKnown> {
        let _runs = self.calls.start();
        self.calls.add("view", "the store");
        self.inner.view(wants).await
    }
    async fn apply(&self, change: StoreChange) -> std::result::Result<Applied, EndNotKnown> {
        let _runs = self.calls.start();
        self.calls.add("apply", "the store");
        self.inner.apply(change).await
    }
    async fn apply_decided(
        &self,
        wants: &Wants,
        decide: DecideUnderLock,
    ) -> std::result::Result<Option<Applied>, EndNotKnown> {
        let _runs = self.calls.start();
        self.calls.add("apply_decided", "the store");
        self.inner.apply_decided(wants, decide).await
    }
    async fn save(&self, doc: &StoreDoc) -> std::result::Result<ChangeNo, Reason> {
        let _runs = self.calls.start();
        self.calls.add("save", "the store");
        self.inner.save(doc).await
    }
    async fn old_lines(
        &self,
        moved: &[MovedFrom],
    ) -> std::result::Result<Vec<OldLine>, EndNotKnown> {
        let _runs = self.calls.start();
        self.calls.add("old_lines", "the store");
        self.inner.old_lines(moved).await
    }
}

/// The wall time of the system, which the product compares with the times of
/// real files, in a zone in which it is noon now: no day ends during a test.
/// The awake time also moves by [`TestClock::jump`], and each question for it
/// is counted: in an app at rest only the loop of the file sync asks.
#[derive(Debug)]
pub struct JumpClock {
    /// Its wall time is how far this clock is ahead of the system.
    pub awake: TestClock,
    asked: AtomicUsize,
}

impl Default for JumpClock {
    fn default() -> Self {
        let second_of_day = SystemClock.now_millis() / 1000 % 86_400;
        let to_noon = 43_200 - i32::try_from(second_of_day).expect("a second of a day");
        Self {
            awake: TestClock::with_utc_offset(0, to_noon),
            asked: AtomicUsize::new(0),
        }
    }
}

impl JumpClock {
    /// How often the awake time was asked for since the last call.
    pub fn take_asked(&self) -> usize {
        self.asked.swap(0, Ordering::SeqCst)
    }
}

impl Clock for JumpClock {
    fn now_millis(&self) -> i64 {
        SystemClock.now_millis() + self.awake.now_millis()
    }
    fn now(&self) -> Mono {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.awake.now()
    }
    fn sleep_until(&self, deadline: Mono) -> BoxFuture<'static, ()> {
        self.awake.sleep_until(deadline)
    }
    fn sleep_blocking(&self, d: Duration) {
        self.awake.sleep_blocking(d)
    }
    fn utc_offset_seconds_at(&self, millis: i64) -> i32 {
        self.awake.utc_offset_seconds_at(millis)
    }
}
