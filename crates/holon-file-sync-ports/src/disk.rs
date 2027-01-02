//! The vault on a real disk: [`FilePort`] for disks that can exchange two files
//! and create a file only where nothing is, in one step each (APFS; ext4,
//! tmpfs, f2fs and the other disks of Linux that have `renameat2`).
//!
//! A write never renames over the page. Holon's text goes into a slot first and
//! then trades places with the page, so a save of another program before that
//! moment is in the slot afterwards, and one after it is in the page.
//!
//! A disk without the exchange (sdcardfs of Android, many network disks) gets
//! the same end in steps, see [`Method::InSteps`].
//!
//! What `Changed` means on the disk: the text was on the device before it got
//! the name of the page (`fsync`; on macOS `F_BARRIERFSYNC`, which keeps the
//! order without a flush of the device), and the folders of the page and the
//! slot were on the device before the call returned (`fsync`; on macOS
//! `F_FULLFSYNC`, because a plain `fsync` there leaves the data in the cache of
//! the drive).

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use holon_file_sync::file_port::DiskSeen;
use holon_file_sync::file_port::Failure;
use holon_file_sync::file_port::FileChange;
use holon_file_sync::file_port::FileEnd;
use holon_file_sync::file_port::FilePort;
use holon_file_sync::file_port::GoneProof;
use holon_file_sync::file_port::KeptCopy;
use holon_file_sync::file_port::ListError;
use holon_file_sync::file_port::Listed;
use holon_file_sync::file_port::ListedKind;
use holon_file_sync::file_port::Listing;
use holon_file_sync::file_port::Scope;
use holon_file_sync::file_port::SlotEnd;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::file_port::SlotSeen;
use holon_file_sync::file_port::WithoutAnswer;
use holon_file_sync::listing;
use holon_file_sync::listing::FolderLook;
use holon_file_sync::listing::FolderSeen;
use holon_file_sync::listing::Known;
use holon_file_sync::listing::Walk;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::Reason;
use holon_file_sync::types::Shown;
use holon_file_sync::types::Stamp;
use holon_file_sync::types::TextHash;
use holon_file_sync::types::WallTime;
use holon_filesystem::state_dir::VAULT_STATE_DIR;
use holon_filesystem::vault_filter::VaultFilter;
use holon_filesystem::vault_filter::VaultRefusal;

use crate::open_files::OpenFiles;
use crate::open_files::Writers;

/// The folder of the slots of a page on another disk than the vault, in the
/// folder of the page.
pub const OTHER_DISK_SLOTS: &str = ".holon-slots";
/// How often a read starts again when the file changed while it was read.
const READS: usize = 5;
/// The ending of the second name of a slot, see [`second_name`].
const GOING: &str = "going";

/// The steps of a change, in their order, then those of a look that can find
/// nothing. A test can end the process or change the disk at each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Step {
    /// The new text is in the slot, on the device. The page is as it was.
    Staged,
    /// The slot and the page traded places, or the slot got the name of the
    /// page.
    Moved,
    /// Without the exchange: a spare file with the new text is in the slot. The
    /// page is as it was.
    Spare,
    /// Without the exchange: the page is in the slot, nothing has its name.
    Off,
    /// Without the exchange: a new, empty file has the name.
    Created,
    /// Without the exchange: the new file holds the text, on the device.
    Written,
    /// The folders of both are on the device.
    Synced,
    /// The mark of the vault was looked at the first time, the slot or the
    /// folder not yet.
    MarkSeen,
    /// The slot or the folder was looked at, the mark not yet a second time.
    Looked,
    /// The slot is there. Nobody was asked yet if a program has it open.
    Asks,
    /// The slot that is removed has its second name.
    Aside,
}

#[cfg(feature = "test-helpers")]
type Hook = Box<dyn Fn(Step) + Send + Sync>;
#[cfg(feature = "test-helpers")]
type ListHook = Box<dyn Fn(&Path) + Send + Sync>;

pub struct DiskFiles {
    inner: Arc<Inner>,
}

struct Inner {
    root: PathBuf,
    /// The endings of the files that a format handles, in small letters. No
    /// other file is in a listing.
    extensions: BTreeSet<String>,
    /// Different for each open, so that a slot name is never used again, also
    /// after a new start.
    run: u64,
    next: AtomicU64,
    /// The try of each disk number: only an answer of the disk is kept, never
    /// an error of the moment.
    disks: Mutex<HashMap<u64, Result<Method, Reason>>>,
    clock: Mutex<Clock>,
    open_files: OpenFiles,
    #[cfg(feature = "test-helpers")]
    seams: Seams,
}

/// How a page gets a new text on a disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    /// The slot with the new text and the page trade places.
    Exchange,
    /// The page goes into the slot, then a new file is made only where nothing
    /// is, and its text is added at the end. A program that saves between two
    /// steps keeps its text: it is in the page or in the slot.
    InSteps,
}

/// Why [`Inner::put_new`] made no whole file.
enum NotMade {
    /// Nothing was made. [`ErrorKind::AlreadyExists`]: another file is there.
    Nothing(std::io::Error),
    /// A file is there, perhaps with a part of the text.
    Part(std::io::Error),
}

/// What the disk of the vault said about its clock.
#[derive(Debug, Clone, Copy)]
struct Clock {
    /// The last time that it gave. An earlier time only makes a text young.
    last_ns: i128,
    step_ns: Option<i128>,
}

#[cfg(feature = "test-helpers")]
#[derive(Default)]
pub struct Seams {
    /// The disk refuses the exchange and the rename that never replaces.
    pub no_exchange: bool,
    /// The disk refuses each rename of a page.
    pub no_rename: bool,
    /// The sync of a folder gives this error.
    pub folder_sync_error: Option<i32>,
    /// An open file and its path do not have the same number.
    pub other_number: bool,
    pub at_step: Option<Hook>,
    /// Called at each look of a listing at a folder, after its time was taken
    /// and before its names are read.
    pub in_listing: Option<ListHook>,
    /// The move of a change gives this error, after it was done (`true`) or
    /// without it.
    pub move_error: Option<(bool, i32)>,
    /// The disk has no space: a new file cannot hold the text.
    pub stage_error: bool,
    /// The disk has no space from the moment when the spare file went.
    pub full_later: bool,
    /// The system does not say if a program can write into a slot.
    pub no_answer: bool,
}

impl DiskFiles {
    /// `root` is the real path of the vault folder. `extensions`: those of
    /// [`holon_core::FormatRegistry::extensions`].
    pub fn open<'a>(root: &Path, extensions: impl IntoIterator<Item = &'a str>) -> Self {
        Self::with(
            root,
            extensions,
            #[cfg(feature = "test-helpers")]
            Seams::default(),
        )
    }

    #[cfg(feature = "test-helpers")]
    pub fn with_seams<'a>(
        root: &Path,
        extensions: impl IntoIterator<Item = &'a str>,
        seams: Seams,
    ) -> Self {
        Self::with(root, extensions, seams)
    }

    fn with<'a>(
        root: &Path,
        extensions: impl IntoIterator<Item = &'a str>,
        #[cfg(feature = "test-helpers")] seams: Seams,
    ) -> Self {
        let run = planted_faults::fault!(
            "holon-file-sync-ports::slot-name-again",
            // ALLOW(identity_minting): a number of this open for the names of
            // slots, no entity id.
            uuid::Uuid::new_v4().as_u64_pair().0,
            0
        );
        Self {
            inner: Arc::new(Inner {
                root: root.to_path_buf(),
                extensions: extensions.into_iter().map(str::to_string).collect(),
                run,
                next: AtomicU64::new(0),
                disks: Mutex::new(HashMap::new()),
                clock: Mutex::new(Clock {
                    last_ns: i128::MIN,
                    step_ns: None,
                }),
                open_files: OpenFiles::default(),
                #[cfg(feature = "test-helpers")]
                seams,
            }),
        }
    }

    /// The real path of a slot. Its name is the path from the vault, also for
    /// the exchange files of the version before (`.<name>.holon-tmp-<a>-<b>`).
    pub fn slot_path(&self, slot: &SlotName) -> PathBuf {
        planted_faults::fault!(
            "holon-file-sync-ports::slot-only-in-slot-folder",
            self.inner.root.join(&slot.0),
            self.inner
                .root
                .join(VAULT_STATE_DIR)
                .join("slots")
                .join(Path::new(&slot.0).file_name().expect("a slot has a name"))
        )
    }

    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Inner) -> T + Send + 'static,
    ) -> T {
        let inner = self.inner.clone();
        match tokio::task::spawn_blocking(move || work(&inner)).await {
            Ok(out) => out,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            // Only the end of the runtime cancels it, and it ends the caller
            // too.
            Err(_) => {
                tracing::warn!("the runtime ended before this disk work began");
                std::future::pending().await
            }
        }
    }
}

#[async_trait]
impl FilePort for DiskFiles {
    async fn read(&self, file: &FileKey) -> DiskSeen {
        let file = file.clone();
        self.blocking(move |inner| look(inner, &inner.root.join(file.as_str()), open_page))
            .await
    }

    async fn list(&self, scope: &Scope, known: Option<Known>) -> Result<Listing, ListError> {
        let scope = scope.clone();
        self.blocking(move |inner| inner.list(&scope, known)).await
    }

    async fn change(&self, change: &FileChange, slot: &SlotName) -> FileEnd {
        let (change, slot) = (change.clone(), slot.clone());
        self.blocking(move |inner| {
            let end = inner.change(&change, &slot);
            inner.open_files.file_came_off();
            end
        })
        .await
    }

    async fn free_slot(&self, file: &FileKey) -> Result<SlotName, Failure> {
        let file = file.clone();
        self.blocking(move |inner| inner.free_slot(&file)).await
    }

    async fn look_at_slot(&self, slot: &SlotName) -> SlotSeen {
        let path = self.slot_path(slot);
        self.blocking(move |inner| look_at_slot(inner, &path)).await
    }

    async fn read_slot(&self, slot: &SlotName) -> DiskSeen {
        let path = self.slot_path(slot);
        self.blocking(move |inner| read_slot(inner, &path)).await
    }

    async fn remove_slot(
        &self,
        slot: &SlotName,
        decided: &(Stamp, TextHash),
        without_answer: WithoutAnswer,
    ) -> SlotEnd {
        let (path, decided) = (self.slot_path(slot), *decided);
        self.blocking(move |inner| inner.remove_slot(&path, decided, without_answer))
            .await
    }

    async fn keep(&self, copy: &KeptCopy, at: WallTime) -> Result<FileKey, Reason> {
        let copy = copy.clone();
        self.blocking(move |inner| inner.keep(&copy, at)).await
    }
}

impl Inner {
    fn step(&self, #[allow(unused)] step: Step) {
        #[cfg(feature = "test-helpers")]
        if let Some(hook) = &self.seams.at_step {
            hook(step);
        }
    }

    fn rename2(&self, from: &Path, to: &Path, how: Rename) -> std::io::Result<()> {
        #[cfg(feature = "test-helpers")]
        if self.seams.no_exchange || self.seams.no_rename {
            return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        }
        rename2(from, to, how)
    }

    /// Replaces a file at `to`: only for a name that is free or the own one.
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        #[cfg(feature = "test-helpers")]
        if self.seams.no_rename {
            return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        }
        std::fs::rename(from, to)
    }

    /// To a free name that only Holon gives, or to that of a folder: there the
    /// look before a plain rename is enough on a disk that has no better one.
    fn rename_new(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        match self.rename2(from, to, Rename::NoReplace) {
            Err(e) if is_refusal(&e) => match is_there(to)? {
                true => Err(ErrorKind::AlreadyExists.into()),
                false => self.rename(from, to),
            },
            other => other,
        }
    }

    /// The rename of a change that moves the page.
    fn move_page(&self, rename: impl FnOnce() -> std::io::Result<()>) -> std::io::Result<()> {
        #[cfg(feature = "test-helpers")]
        if let Some((done, errno)) = self.seams.move_error {
            if done {
                rename()?;
            }
            return Err(std::io::Error::from_raw_os_error(errno));
        }
        rename()
    }

    fn rel(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or_else(|_| {
                panic!(
                    "{} is outside the vault {}",
                    path.display(),
                    self.root.display()
                )
            })
            .to_str()
            .unwrap_or_else(|| panic!("{} is no text", path.display()))
            .to_string()
    }

    /// The folder of the slots of `file`: on the same disk as its page, or as
    /// the nearest folder above it that is there. With the method of that disk.
    fn slot_folder(&self, file: &FileKey) -> Result<(PathBuf, Method), Failure> {
        match marked(&self.root) {
            Ok(true) => {}
            Ok(false) => {
                return Err(Failure::Now(no_vault(&self.root)));
            }
            Err(e) => return Err(failure(why("look at the mark of", &self.root, &e), &e)),
        }
        let mut folder = self.root.join(file.folder());
        let dev = loop {
            match std::fs::metadata(&folder) {
                Ok(meta) => break meta.dev(),
                Err(e) if e.kind() == ErrorKind::NotFound && folder != self.root => {
                    folder.pop();
                }
                Err(e) => return Err(failure(why("look at the folder", &folder, &e), &e)),
            }
        };
        let root_dev = std::fs::metadata(&self.root)
            .map_err(|e| failure(why("look at the vault folder", &self.root, &e), &e))?
            .dev();
        let in_vault = planted_faults::fault!(
            "holon-file-sync-ports::slots-in-vault-folder",
            dev == root_dev,
            true
        );
        let dir = if in_vault {
            self.below_mark(Path::new("slots"))
                .map_err(|e| failure(why("make the folder of the slots in", &self.root, &e), &e))?
        } else {
            real_folder(&folder.join(OTHER_DISK_SLOTS))
                .map_err(|e| failure(why("make the folder of the slots in", &folder, &e), &e))?
        };
        let method = self.ready(dev, &dir)?;
        Ok((dir, method))
    }

    /// One try on each disk, before the first write there.
    fn ready(&self, dev: u64, dir: &Path) -> Result<Method, Failure> {
        if let Some(known) = self.disks.lock().unwrap().get(&dev) {
            return known.clone().map_err(Failure::Never);
        }
        let answer = self
            .try_disk(dir)
            .map_err(|e| failure(why("try the disk of", dir, &e), &e))?;
        tracing::info!("the disk of {} writes a page so: {answer:?}", dir.display());
        self.disks.lock().unwrap().insert(dev, answer.clone());
        answer.map_err(Failure::Never)
    }

    /// `Err` of the outer result: the try did not end; `Err` of the inner one:
    /// the disk said that it cannot.
    fn try_disk(&self, dir: &Path) -> std::io::Result<Result<Method, Reason>> {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let a = dir.join(format!("try.{:016x}-{n}.a", self.run));
        let b = dir.join(format!("try.{:016x}-{n}.b", self.run));
        let answer =
            (|| {
                create_with(&a, b"a")?;
                create_with(&b, b"b")?;
                Ok(match self.try_exchange(&a, &b)? {
                    None => Ok(Method::Exchange),
                    Some(no_exchange) => (self.try_steps(&a, &b)?)
                        .map(|()| Method::InSteps)
                        .map_err(|no_steps| {
                            Reason(format!(
                                "the disk of {} {no_exchange}, and it {no_steps}",
                                dir.display()
                            ))
                        }),
                })
            })();
        for tried in [&a, &b] {
            if is_there(tried)? {
                std::fs::remove_file(tried)?;
            }
        }
        answer
    }

    /// `Some`: what the disk does instead.
    fn try_exchange(&self, a: &Path, b: &Path) -> std::io::Result<Option<String>> {
        match self.rename2(a, b, Rename::NoReplace) {
            Ok(()) => return Ok(Some("replaced a file at a create".into())),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) if is_refusal(&e) => {
                return Ok(Some(format!(
                    "cannot create a file only where nothing is: {e}"
                )));
            }
            Err(e) => return Err(e),
        }
        match self.rename2(a, b, Rename::Exchange) {
            Ok(()) if std::fs::read(a)? == b"b" && std::fs::read(b)? == b"a" => Ok(None),
            Ok(()) => Ok(Some("exchanged two files wrong".into())),
            Err(e) if is_refusal(&e) => Ok(Some(format!("cannot exchange two files: {e}"))),
            Err(e) => Err(e),
        }
    }

    /// The steps of [`Method::InSteps`]. The inner `Err`: what the disk cannot.
    fn try_steps(&self, a: &Path, b: &Path) -> std::io::Result<Result<(), String>> {
        if is_there(a)? {
            std::fs::remove_file(a)?;
        }
        match self.rename(b, a) {
            Ok(()) => {}
            Err(e) if is_refusal(&e) => return Ok(Err(format!("cannot rename a file: {e}"))),
            Err(e) => return Err(e),
        }
        // A disk that fails here would leave each write without an end.
        self.sync_folder(a.parent().expect("a slot has a folder"))?;
        match create_with(a, b"") {
            Ok(()) => return Ok(Err("makes a new file over another one".into())),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        // [`Self::put_new`] would leave each page empty.
        let file = OpenOptions::new().append(true).create_new(true).open(b)?;
        let is_same = planted_faults::fault!(
            "holon-file-sync-ports::the-try-does-not-look-at-the-number-of-a-file",
            self.is_at(&file.metadata()?, b)?,
            true
        );
        Ok(match is_same {
            true => Ok(()),
            false => Err("gives an open file and its path two numbers".into()),
        })
    }

    /// `own`, of an open file, is the file at `path`.
    fn is_at(&self, own: &std::fs::Metadata, path: &Path) -> std::io::Result<bool> {
        #[cfg(feature = "test-helpers")]
        if self.seams.other_number {
            return Ok(false);
        }
        match std::fs::symlink_metadata(path) {
            Ok(there) => Ok((there.dev(), there.ino()) == (own.dev(), own.ino())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// A disk that has no such call keeps the change all the same when Holon
    /// stops; only a power cut can undo it.
    fn sync_folder(&self, dir: &Path) -> std::io::Result<()> {
        static TOLD: std::sync::Once = std::sync::Once::new();
        match self.folder_on_device(dir) {
            Err(e)
                if planted_faults::fault!(
                    "holon-file-sync-ports::a-refused-sync-of-a-folder-is-an-error",
                    is_refusal(&e),
                    false
                ) =>
            {
                TOLD.call_once(|| {
                    tracing::warn!("{}", why("put on the device the folder", dir, &e).0)
                });
                Ok(())
            }
            other => other,
        }
    }

    fn folder_on_device(&self, dir: &Path) -> std::io::Result<()> {
        #[cfg(feature = "test-helpers")]
        if let Some(errno) = self.seams.folder_sync_error {
            return Err(std::io::Error::from_raw_os_error(errno));
        }
        sync_done(&File::open(dir)?)
    }

    fn free_slot(&self, file: &FileKey) -> Result<SlotName, Failure> {
        let (dir, _) = self.slot_folder(file)?;
        let key = blake3::hash(file.as_str().as_bytes()).to_hex();
        loop {
            let n = self.next.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("{key}.{:016x}-{n}", self.run));
            match std::fs::symlink_metadata(&path) {
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(SlotName(self.rel(&path))),
                Err(e) => return Err(failure(why("look at the slot", &path, &e), &e)),
                Ok(_) => continue,
            }
        }
    }

    fn change(&self, change: &FileChange, slot: &SlotName) -> FileEnd {
        let page = self.root.join(change.path().as_str());
        let slot = self.root.join(&slot.0);
        let method = match self.slot_folder(change.path()) {
            Ok((_, method)) => method,
            Err(failure) => return FileEnd::NotStarted(failure),
        };
        let new_name = match change {
            FileChange::New { .. } => Some(page.clone()),
            FileChange::Move { to, .. } => Some(self.root.join(to.as_str())),
            FileChange::Exchange { .. } | FileChange::Remove { .. } => None,
        };
        if let Some(name) = new_name {
            match is_there(&placeholder_path(&name)) {
                Ok(false) => {}
                Ok(true) => return FileEnd::NotNew,
                Err(e) => return FileEnd::NotStarted(failure(why("look at", &name, &e), &e)),
            }
        }
        let mode = match change {
            FileChange::New { .. } => {
                let folders = planted_faults::fault!(
                    "holon-file-sync-ports::new-without-folders",
                    std::fs::create_dir_all(page.parent().expect("a page has a folder")),
                    Ok(())
                );
                if let Err(e) = folders {
                    return FileEnd::NotStarted(failure(why("make the folders of", &page, &e), &e));
                }
                None
            }
            FileChange::Exchange { .. } | FileChange::Remove { .. } | FileChange::Move { .. } => {
                match std::fs::symlink_metadata(&page) {
                    Ok(meta)
                        if meta.file_type().is_symlink()
                            && planted_faults::fault!(
                                "holon-file-sync-ports::link-page-exchanged",
                                true,
                                false
                            ) =>
                    {
                        return FileEnd::NotStarted(Failure::Never(Reason(format!(
                            "{} is a link: replace it by a file, or edit the file behind it",
                            page.display()
                        ))));
                    }
                    Ok(meta) if !(meta.is_file() || meta.file_type().is_symlink()) => {
                        return FileEnd::NotStarted(Failure::Never(Reason(format!(
                            "{} is no file",
                            page.display()
                        ))));
                    }
                    Ok(meta) => Some(meta.permissions()),
                    // The move finds that nothing is there.
                    Err(e) if e.kind() == ErrorKind::NotFound => None,
                    Err(e) => return FileEnd::NotStarted(failure(why("look at", &page, &e), &e)),
                }
            }
        };
        if let FileChange::Move { to, .. } = change {
            let to = self.root.join(to.as_str());
            return self.give_name(&page, &to, &slot, method, mode);
        }
        let done = match method {
            Method::Exchange => self.write_by_exchange(change, &page, &slot, mode),
            Method::InSteps => self.write_in_steps(change, &page, &slot, mode),
        };
        if let Err(end) = done {
            return end;
        }
        let synced = self
            .sync_folder(page.parent().expect("a page has a folder"))
            .and_then(|()| self.sync_folder(slot.parent().expect("a slot has a folder")));
        if let Err(e) = synced {
            return FileEnd::NotKnown(why(
                "put the folders on the device after the write of",
                &page,
                &e,
            ));
        }
        self.step(Step::Synced);
        let came_off = match change {
            FileChange::New { .. } => None,
            _ => match look(self, &slot, open_slot) {
                DiskSeen::Text(shown) => Some(shown),
                other => {
                    return FileEnd::NotKnown(Reason(format!(
                        "the text that came off {} into {} cannot be read: {other:?}",
                        page.display(),
                        slot.display()
                    )));
                }
            },
        };
        FileEnd::Changed {
            came_off,
            now: Some(look(self, &page, open_page)),
        }
    }

    #[expect(clippy::result_large_err, reason = "built once for each write")]
    fn write_by_exchange(
        &self,
        change: &FileChange,
        page: &Path,
        slot: &Path,
        mode: Option<std::fs::Permissions>,
    ) -> Result<(), FileEnd> {
        let staged = match change {
            FileChange::New { text, .. } | FileChange::Exchange { text, .. } => {
                let stamp = self.stage(slot, text.as_bytes(), mode)?;
                self.step(Step::Staged);
                Some((stamp, TextHash(*blake3::hash(text.as_bytes()).as_bytes())))
            }
            FileChange::Remove { .. } => None,
            FileChange::Move { .. } => unreachable!("a move stages no text"),
        };
        self.move_page(|| match change {
            FileChange::New { .. } => self.rename2(slot, page, Rename::NoReplace),
            FileChange::Exchange { .. } => self.rename2(slot, page, Rename::Exchange),
            FileChange::Remove { .. } => self.rename2(page, slot, Rename::NoReplace),
            FileChange::Move { .. } => unreachable!("a move uses no slot"),
        })
        .map_err(|e| unmoved(self, change, slot, page, &e, staged))?;
        self.step(Step::Moved);
        Ok(())
    }

    /// See [`Method::InSteps`]. After the first step an error is never undone:
    /// the next look at the page and the slot tells what is there.
    #[expect(clippy::result_large_err, reason = "built once for each write")]
    fn write_in_steps(
        &self,
        change: &FileChange,
        page: &Path,
        slot: &Path,
        mode: Option<std::fs::Permissions>,
    ) -> Result<(), FileEnd> {
        let not_started =
            |e: &std::io::Error| FileEnd::NotStarted(failure(why("write", page, e), e));
        let name = match change {
            FileChange::Exchange { .. } => shown_name(page).map_err(|e| match e.kind() {
                ErrorKind::NotFound => FileEnd::NotNew,
                _ => not_started(&e),
            })?,
            _ => page.to_path_buf(),
        };
        let comes_off = !matches!(change, FileChange::New { .. });
        if comes_off && is_there(slot).map_err(|e| not_started(&e))? {
            return Err(FileEnd::NotStarted(Failure::Now(Reason(format!(
                "a file is at the slot {} already",
                slot.display()
            )))));
        }
        if let FileChange::New { text, .. } | FileChange::Exchange { text, .. } = change {
            self.try_space(slot, text.as_bytes())?;
        }
        if comes_off {
            self.move_page(|| self.rename_new(page, slot))
                .map_err(|e| unmoved(self, change, slot, page, &e, None))?;
            self.step(Step::Off);
        }
        let (FileChange::New { text, .. } | FileChange::Exchange { text, .. }) = change else {
            return Ok(());
        };
        let made = planted_faults::fault!(
            "holon-file-sync-ports::plain-rename-over-the-page",
            self.put_new(&name, text.as_bytes(), mode),
            {
                let staged = slot.with_extension("staged");
                create_with(&staged, text.as_bytes())
                    .and_then(|()| std::fs::rename(&staged, &name))
                    .map_err(NotMade::Part)
            }
        );
        match made {
            Ok(()) => Ok(()),
            // The save of another program: the look at the page shows it.
            Err(NotMade::Nothing(e)) if e.kind() == ErrorKind::AlreadyExists => match comes_off {
                true => Ok(()),
                false => Err(FileEnd::NotNew),
            },
            Err(NotMade::Nothing(e)) if !comes_off => Err(not_started(&e)),
            Err(NotMade::Nothing(e) | NotMade::Part(e)) => {
                Err(FileEnd::NotKnown(why("write the new text of", page, &e)))
            }
        }
    }

    /// The disk has space for `text`: a spare file with it was on the device.
    /// It has the name of the slot, so the next start finds one that a stop
    /// left.
    #[expect(clippy::result_large_err, reason = "built once for each write")]
    fn try_space(&self, slot: &Path, text: &[u8]) -> Result<(), FileEnd> {
        if planted_faults::fault!("holon-file-sync-ports::no-spare-file", false, true) {
            return Ok(());
        }
        self.stage(slot, text, None)?;
        self.step(Step::Spare);
        std::fs::remove_file(slot)
            .map_err(|e| FileEnd::NotKnown(why("take away the spare file", slot, &e)))
    }

    /// A new file with `text` at `path`, only where nothing is, on the device.
    fn put_new(
        &self,
        path: &Path,
        text: &[u8],
        mode: Option<std::fs::Permissions>,
    ) -> Result<(), NotMade> {
        let mut file = OpenOptions::new()
            .append(true)
            .create_new(true)
            .open(path)
            .map_err(NotMade::Nothing)?;
        self.step(Step::Created);
        (|| {
            if let Some(mode) = mode
                && mode != file.metadata()?.permissions()
                && let Err(e) = file.set_permissions(mode)
            {
                match is_refusal(&e) {
                    true => tracing::warn!("{}", why("keep the rights of", path, &e).0),
                    false => return Err(e),
                }
            }
            // Limit: a program that writes into the file after this look has
            // its text and Holon's in the page. The read of the page shows
            // both.
            let own = file.metadata()?;
            if own.len() == 0 && self.is_at(&own, path)? {
                file.write_all(text)?;
            }
            #[cfg(feature = "test-helpers")]
            if self.seams.stage_error || self.seams.full_later {
                return Err(std::io::Error::from_raw_os_error(libc::ENOSPC));
            }
            sync_in_order(&file)
        })()
        .map_err(NotMade::Part)?;
        self.step(Step::Written);
        Ok(())
    }

    /// [`FileChange::Move`]: one step for the folder of the pages below, one for
    /// the file. [`Method::InSteps`]: the new file is there whole before the
    /// old one goes into the slot.
    #[expect(clippy::result_large_err, reason = "built once for each write")]
    fn give_name(
        &self,
        page: &Path,
        to: &Path,
        slot: &Path,
        method: Method,
        mode: Option<std::fs::Permissions>,
    ) -> FileEnd {
        let not_started =
            |e: &std::io::Error| FileEnd::NotStarted(failure(why("rename", page, e), e));
        let not_known = |what: String| FileEnd::NotKnown(Reason(what));
        let to_folder = to.parent().expect("a page has a folder");
        match is_there(page) {
            Ok(true) => {}
            Ok(false) => return FileEnd::NotNew,
            Err(e) => return not_started(&e),
        }
        let is_respelled = match is_there(to) {
            Ok(true) => match is_same_entry(page, to) {
                Ok(true) => true,
                Ok(false) => return FileEnd::NotNew,
                Err(e) => return not_started(&e),
            },
            Ok(false) => false,
            Err(e) => return not_started(&e),
        };
        let by_slot = method == Method::InSteps && !is_respelled;
        let text = || read_slot_file(page).map_err(|e| not_started(&e));
        if by_slot && let Err(end) = text().and_then(|(text, _)| self.try_space(slot, &text)) {
            return end;
        }
        if let Err(e) = std::fs::create_dir_all(to_folder) {
            return not_started(&e);
        }
        let (below, below_to) = (page.with_extension(""), to.with_extension(""));
        let below_moves = below.symlink_metadata().is_ok_and(|meta| meta.is_dir())
            && planted_faults::fault!(
                "holon-file-sync-ports::the-pages-below-stay-at-a-rename",
                true,
                false
            );
        let below_moved = below_moves
            && match self.rename_free(&below, &below_to, self.rename_new(&below, &below_to)) {
                Ok(()) => true,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => false,
                Err(e) => return not_started(&e),
            };
        let moved = if by_slot {
            let copied = read_slot_file(page)
                .map_err(NotMade::Nothing)
                .and_then(|(text, _)| self.put_new(to, &text, mode).map(|()| text));
            match copied {
                Ok(text) => match read_slot_file(to) {
                    Ok((now, _)) if now == text => Ok(()),
                    Ok(_) => {
                        return not_known(format!(
                            "{} changed while {} got this name; both files are there",
                            to.display(),
                            page.display()
                        ));
                    }
                    Err(e) => return not_known(why("read the new file", to, &e).0),
                },
                Err(NotMade::Part(e)) => return not_known(why("write the new file", to, &e).0),
                Err(NotMade::Nothing(e)) => Err(e),
            }
        } else {
            let renamed = self.move_page(|| match method {
                Method::Exchange => self.rename2(page, to, Rename::NoReplace),
                Method::InSteps => self.rename(page, to),
            });
            self.rename_free(page, to, renamed)
        };
        if let Err(e) = moved {
            // A network disk can have done it all the same.
            match is_there(page) {
                Ok(true) => {}
                Ok(false) => {
                    return not_known(format!("{}; no file is there now", why("rename", page, &e)));
                }
                Err(look) => return not_known(why("look at", page, &look).0),
            }
            if below_moved && let Err(back) = self.rename_new(&below_to, &below) {
                return not_known(format!(
                    "{}; and the folder {} cannot get its name back: {back}",
                    why("rename", page, &e),
                    below.display()
                ));
            }
            return match e.kind() {
                ErrorKind::AlreadyExists => FileEnd::NotNew,
                _ => not_started(&e),
            };
        }
        if by_slot {
            if let Err(e) = self.move_page(|| self.rename_new(page, slot)) {
                return not_known(why("take off the old file", page, &e).0);
            }
            self.step(Step::Off);
        } else {
            self.step(Step::Moved);
        }
        let synced = self
            .sync_folder(to_folder)
            .and_then(|()| self.sync_folder(page.parent().expect("a page has a folder")))
            .and_then(|()| match by_slot {
                true => self.sync_folder(slot.parent().expect("a slot has a folder")),
                false => Ok(()),
            });
        if let Err(e) = synced {
            return not_known(
                why(
                    "put the folders on the device after the rename of",
                    page,
                    &e,
                )
                .0,
            );
        }
        self.step(Step::Synced);
        let came_off = match by_slot.then(|| look(self, slot, open_slot)) {
            None => None,
            Some(DiskSeen::Text(shown)) => Some(shown),
            Some(other) => {
                return not_known(format!(
                    "the old file {} is at {} and cannot be read: {other:?}",
                    page.display(),
                    slot.display()
                ));
            }
        };
        FileEnd::Changed {
            came_off,
            now: Some(look(self, to, open_page)),
        }
    }

    /// `renamed`: the end of a rename that replaces nothing. A disk that folds
    /// names calls another spelling of the own name taken; a plain rename then
    /// meets only the file itself.
    fn rename_free(
        &self,
        from: &Path,
        to: &Path,
        renamed: std::io::Result<()>,
    ) -> std::io::Result<()> {
        match renamed {
            Err(e) if e.kind() == ErrorKind::AlreadyExists && is_same_entry(from, to)? => {
                std::fs::rename(from, to)
            }
            other => other,
        }
    }

    /// The new text in a new file at `slot`, on the device. On an error no file
    /// of this call is left there, else the end is `NotKnown`.
    #[expect(clippy::result_large_err, reason = "built once for each write")]
    fn stage(
        &self,
        slot: &Path,
        text: &[u8],
        mode: Option<std::fs::Permissions>,
    ) -> Result<Stamp, FileEnd> {
        let not_started = |e: &std::io::Error| {
            FileEnd::NotStarted(failure(why("put the new text into", slot, e), e))
        };
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(slot)
            .map_err(|e| not_started(&e))?;
        let written = (|| {
            file.write_all(text)?;
            #[cfg(feature = "test-helpers")]
            if self.seams.stage_error {
                return Err(std::io::Error::from_raw_os_error(libc::ENOSPC));
            }
            if let Some(mode) = mode {
                file.set_permissions(mode)?;
            }
            sync_in_order(&file)?;
            Ok(stamp_of(&file.metadata()?))
        })();
        let e = match written {
            Ok(stamp) => return Ok(stamp),
            Err(e) => e,
        };
        let removed = planted_faults::fault!(
            "holon-file-sync-ports::stage-leaves-part",
            std::fs::remove_file(slot),
            Ok(())
        );
        Err(match removed {
            Ok(()) => not_started(&e),
            Err(rm) => FileEnd::NotKnown(Reason(format!(
                "{}; and a part of Holon's text stays at {}: {rm}",
                why("put the new text into", slot, &e),
                slot.display()
            ))),
        })
    }

    fn list(&self, scope: &Scope, known: Option<Known>) -> Result<Listing, ListError> {
        self.vault_there()?;
        let filter = VaultFilter::for_root(&self.root);
        let mut walk = Walk::new(scope, known);
        let listing = loop {
            match walk.next() {
                listing::Step::Look(folder) => {
                    let seen = self.look_at_folder(&folder, &filter)?;
                    walk.looked(seen);
                }
                listing::Step::Read(file) => {
                    walk.was_read(look(self, &self.root.join(file.as_str()), open_page));
                }
                listing::Step::End(listing) => break listing,
            }
        };
        self.vault_there()?;
        Ok(listing)
    }

    /// The time that a change on the disk of the vault gets now.
    fn disk_now(&self) -> std::io::Result<i128> {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let path = (self.root.join(VAULT_STATE_DIR)).join(format!("clock.{:016x}-{n}", self.run));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        let now = file.metadata().map(|meta| modified_ns(&meta));
        std::fs::remove_file(&path)?;
        let now = now?;
        self.clock.lock().unwrap().last_ns = now;
        Ok(now)
    }

    /// The smallest difference that two times of this disk have.
    fn clock_step(&self) -> std::io::Result<i128> {
        if let Some(step) = self.clock.lock().unwrap().step_ns {
            return Ok(step);
        }
        let first = self.disk_now()?;
        let step = loop {
            let step = (self.disk_now()? - first).abs();
            if step > 0 {
                break step;
            }
            // A clock can have steps of two seconds.
            // ALLOW(physical_time): waits for the clock of the disk, which no
            // test clock moves
            std::thread::sleep(Duration::from_micros(100));
        };
        self.clock.lock().unwrap().step_ns = Some(step);
        Ok(step)
    }

    /// The folder of the vault is there with its mark `.holon/`.
    fn vault_there(&self) -> Result<(), ListError> {
        match planted_faults::fault!(
            "holon-file-sync-ports::gone-without-vault-mark",
            marked(&self.root),
            Ok(true)
        ) {
            Ok(true) => Ok(()),
            Ok(false) => Err(ListError::FolderNotPresent),
            Err(e) => Err(ListError::Unreadable(why(
                "look at the mark of",
                &self.root,
                &e,
            ))),
        }
    }

    fn writers(&self, path: &Path) -> std::io::Result<Writers> {
        #[cfg(feature = "test-helpers")]
        if self.seams.no_answer {
            return Ok(Writers::NotKnown);
        }
        self.open_files.writers(path)
    }

    /// `Some`: the slot stays, as a program can still write into it or nobody
    /// knows.
    fn stays_open(&self, path: &Path, without_answer: WithoutAnswer) -> Option<SlotEnd> {
        let asks = planted_faults::fault!(
            "holon-file-sync-ports::a-removal-at-a-limit-asks-nobody",
            true,
            without_answer == WithoutAnswer::Stays
        );
        if !asks {
            return None;
        }
        self.step(Step::Asks);
        match self.writers(path) {
            Ok(Writers::Nobody) => None,
            Ok(Writers::Programs(names)) => Some(SlotEnd::InUse(names)),
            Ok(Writers::NotKnown) => {
                let stays = planted_faults::fault!(
                    "holon-file-sync-ports::no-answer-counts-as-nobody",
                    without_answer == WithoutAnswer::Stays,
                    false
                );
                stays.then_some(SlotEnd::NoAnswer)
            }
            // The read says what it means.
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => Some(SlotEnd::Failed(why("ask who has open", path, &e))),
        }
    }

    fn remove_slot(
        &self,
        path: &Path,
        decided: (Stamp, TextHash),
        without_answer: WithoutAnswer,
    ) -> SlotEnd {
        match planted_faults::fault!(
            "holon-file-sync-ports::remove-slot-without-the-vault",
            marked(&self.root),
            Ok(true)
        ) {
            Ok(true) => {}
            Ok(false) => return SlotEnd::Failed(no_vault(&self.root)),
            Err(e) => return SlotEnd::Failed(why("look at the mark of", &self.root, &e)),
        }
        self.step(Step::MarkSeen);
        if let Some(end) = remove_slot(self, path, decided, Some(without_answer)) {
            return end;
        }
        let vault_there = planted_faults::fault!(
            "holon-file-sync-ports::remove-slot-not-found-without-the-vault",
            marked(&self.root),
            Ok(true)
        );
        match vault_there {
            Ok(true) => planted_faults::fault!(
                "holon-file-sync-ports::remove-slot-not-found-fails",
                SlotEnd::Removed,
                SlotEnd::Failed(Reason(format!("no slot is at {}", path.display())))
            ),
            Ok(false) => SlotEnd::Failed(no_vault(&self.root)),
            Err(e) => SlotEnd::Failed(why("look at the mark of", &self.root, &e)),
        }
    }

    /// A removal that did not end left the text at the second name of the
    /// slot: it gets its name back. `false`: no text is there.
    fn put_back(&self, slot: &Path) -> Result<bool, Reason> {
        let going = second_name(slot);
        let there = planted_faults::fault!(
            "holon-file-sync-ports::second-name-of-a-slot-not-looked-for",
            std::fs::symlink_metadata(&going).map(|_| ()),
            Err(ErrorKind::NotFound.into())
        );
        match there {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(why("look at", &going, &e)),
        }
        self.rename_new(&going, slot).map(|()| true).map_err(|e| {
            Reason(format!(
                "the text of the slot {} is at {} and cannot be renamed back: {e}",
                slot.display(),
                going.display()
            ))
        })
    }

    /// A folder below the vault that cannot be read stops only itself.
    fn look_at_folder(&self, folder: &str, filter: &VaultFilter) -> Result<FolderLook, ListError> {
        let dir = match folder {
            "" => self.root.clone(),
            folder => self.root.join(folder),
        };
        let failed = |what: &str, e: &std::io::Error| {
            if dir == self.root
                || planted_faults::fault!(
                    "holon-file-sync-ports::unreadable-folder-stops-the-listing",
                    false,
                    true
                )
            {
                Err(ListError::Unreadable(why(what, &dir, e)))
            } else if e.kind() == ErrorKind::NotFound
                || planted_faults::fault!(
                    "holon-file-sync-ports::unreadable-folder-left-out-silently",
                    false,
                    true
                )
            {
                Ok(FolderLook::Gone)
            } else {
                Ok(FolderLook::Unreadable(why(what, &dir, e)))
            }
        };
        let switch_runs = lock_of_a_switch(&self.root).map(|lock| lock.display().to_string());
        let clock = self
            .clock_step()
            .and_then(|step| Ok((self.disk_now()?, step)));
        let time_ns = match std::fs::metadata(&dir) {
            Ok(meta) => modified_ns(&meta),
            Err(e) => return failed("look at the folder", &e),
        };
        let (now_ns, clock_step_ns) = clock.unwrap_or_else(|e| {
            tracing::warn!(
                "{}: no listing of {} proves a file gone",
                why("ask for the clock of the disk of", &self.root, &e),
                dir.display()
            );
            (time_ns, i128::MAX)
        });
        #[cfg(feature = "test-helpers")]
        if let Some(hook) = &self.seams.in_listing {
            hook(&dir);
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => return failed("list", &e),
        };
        let (mut files, mut folders) = (Vec::new(), Vec::new());
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => return failed("list", &e),
            };
            match self.entry(&entry, &dir, filter, &mut folders)? {
                Ok(listed) => files.extend(listed),
                Err(e) => return failed("look at an entry of", &e),
            }
        }
        // One that is not there ends as a folder that went.
        if planted_faults::fault!(
            "holon-file-sync-ports::the-kept-copies-are-not-listed",
            folder.is_empty(),
            false
        ) {
            folders.push(self.rel(&self.kept_folder()));
        }
        folders.sort();
        Ok(FolderLook::Seen(FolderSeen {
            time_ns,
            now_ns,
            clock_step_ns,
            files,
            folders,
            switch_runs,
        }))
    }

    /// A format handles files with this name.
    fn is_handled(&self, name: &str) -> bool {
        let ending = Path::new(name)
            .extension()
            .and_then(|ending| ending.to_str());
        planted_faults::fault!(
            "holon-file-sync-ports::each-file-is-a-page",
            ending.is_some_and(|ending| self.extensions.contains(&ending.to_ascii_lowercase())),
            true
        )
    }

    /// The listed file of one entry of `dir`. `Ok(None)`: no file of a format,
    /// or it went. `Err` of the inner result: the entry cannot be looked at.
    fn entry(
        &self,
        entry: &std::fs::DirEntry,
        dir: &Path,
        filter: &VaultFilter,
        folders: &mut Vec<String>,
    ) -> Result<std::io::Result<Option<Listed>>, ListError> {
        let went = |e: std::io::Error| {
            if e.kind() == ErrorKind::NotFound {
                Ok(None)
            } else {
                Err(e)
            }
        };
        let path = entry.path();
        let is_kept = path.starts_with(self.kept_folder());
        let Ok(name) = entry.file_name().into_string() else {
            planted_faults::fault!(
                "holon-file-sync-ports::name-no-text-stops-listing",
                (),
                return Err(ListError::Unreadable(Reason(format!(
                    "{} holds a name that is no text",
                    dir.display()
                ))))
            );
            // No file key can name it, so its absence proves nothing gone.
            tracing::warn!(
                "{} holds a name that is no text: {:?}; it is in no listing",
                dir.display(),
                entry.file_name()
            );
            return Ok(Ok(None));
        };
        if let Some(page) = placeholder_of(&name) {
            if !self.is_handled(page) {
                return Ok(Ok(None));
            }
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(e) => return Ok(went(e)),
            };
            return Ok(Ok(Some(Listed {
                file: self.key(&dir.join(page))?,
                stamp: stamp_of(&meta),
                kind: if is_kept {
                    ListedKind::KeptCopy
                } else {
                    ListedKind::Placeholder
                },
            })));
        }
        let refused = planted_faults::fault!(
            "holon-file-sync-ports::list-dot-folders",
            filter.refusal(&path).is_some(),
            filter
                .refusal(&path)
                .is_some_and(|why| !matches!(why, VaultRefusal::Hidden(_)))
        );
        if refused && !is_kept {
            return Ok(Ok(None));
        }
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(e) => return Ok(went(e)),
        };
        if !kind.is_dir() && !self.is_handled(&name) {
            return Ok(Ok(None));
        }
        let meta = if kind.is_symlink() {
            // A link whose target cannot be looked at is listed with its own
            // stamp: it is there, and its read says why it has no text.
            match std::fs::metadata(&path) {
                Ok(meta) if meta.is_dir() => return Ok(Ok(None)),
                Ok(meta) => meta,
                Err(e)
                    if e.kind() != ErrorKind::NotFound
                        && planted_faults::fault!(
                            "holon-file-sync-ports::one-entry-stops-the-listing",
                            false,
                            true
                        ) =>
                {
                    return Ok(Err(e));
                }
                Err(_) => match std::fs::symlink_metadata(&path) {
                    Ok(meta) => meta,
                    Err(e) => return Ok(went(e)),
                },
            }
        } else if kind.is_dir() {
            folders.push(self.rel(&path));
            return Ok(Ok(None));
        } else if kind.is_file() {
            match entry.metadata() {
                Ok(meta) => meta,
                Err(e) => return Ok(went(e)),
            }
        } else {
            return Ok(Ok(None));
        };
        Ok(Ok(Some(Listed {
            file: self.key(&path)?,
            stamp: stamp_of(&meta),
            // Also a file that a person put there is never a page.
            kind: if is_kept {
                ListedKind::KeptCopy
            } else {
                kind_of(&name)
            },
        })))
    }

    fn kept_folder(&self) -> PathBuf {
        self.root.join(VAULT_STATE_DIR).join("kept")
    }

    fn key(&self, path: &Path) -> Result<FileKey, ListError> {
        FileKey::parse(&self.rel(path)).map_err(|e| ListError::Unreadable(Reason(e.to_string())))
    }

    fn keep(&self, copy: &KeptCopy, at: WallTime) -> Result<FileKey, Reason> {
        let like = match &copy.beside {
            Some(file) => PathBuf::from(file.as_str()),
            None => PathBuf::from(format!(
                "pages/{}.org",
                blake3::hash(copy.page.to_string().as_bytes()).to_hex()
            )),
        };
        let folder = Path::new("kept").join(like.parent().expect("a path has a folder"));
        let dir = self.below_mark(&folder).map_err(|e| {
            why(
                "make the folder of the kept copies",
                &self.root.join(VAULT_STATE_DIR).join(&folder),
                &e,
            )
        })?;
        let at_path = dir.join(like.file_name().expect("a page file has a name"));
        let there = std::fs::read_dir(&dir).map_err(|e| why("list", &dir, &e))?;
        for entry in there {
            let entry = entry.map_err(|e| why("list", &dir, &e))?;
            let path = entry.path();
            if !holon_core::conflict_copy::is_copy_of(&path, &at_path) {
                continue;
            }
            let unread = |e: std::io::Error| why("read the kept copy", &path, &e);
            let own = planted_faults::fault!(
                "holon-file-sync-ports::a-kept-copy-is-any-entry",
                open_kept(&entry),
                open_page(&path).map(Some)
            );
            let Some(mut file) = own.map_err(unread)? else {
                tracing::warn!(
                    "{} is no regular file with one name; it is not taken as a kept copy",
                    path.display()
                );
                continue;
            };
            if read_all(&mut file).map_err(unread)?.0 == copy.text.as_bytes() {
                // It can be in the cache of the system only.
                sync_done(&file)
                    .and_then(|()| self.sync_folder(&dir))
                    .map_err(|e| why("put on the device the kept copy", &path, &e))?;
                return FileKey::parse(&self.rel(&path)).map_err(|e| Reason(e.to_string()));
            }
        }
        for seq in 0..holon_core::conflict_copy::SEQ_COUNT {
            let path = holon_core::conflict_copy::path_for(&at_path, at.0, seq);
            match create_with(&path, copy.text.as_bytes()) {
                Ok(()) => {
                    self.sync_folder(&dir)
                        .map_err(|e| why("put on the device the folder", &dir, &e))?;
                    return FileKey::parse(&self.rel(&path)).map_err(|e| Reason(e.to_string()));
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(why("keep a copy at", &path, &e)),
            }
        }
        Err(Reason(format!(
            "every name of a kept copy of {} in this second is taken",
            at_path.display()
        )))
    }

    /// `<vault>/.holon/<below>`, each part made when it is not there; `.holon`
    /// itself never, as it is the mark of the vault.
    fn below_mark(&self, below: &Path) -> std::io::Result<PathBuf> {
        if !marked(&self.root)? {
            return Err(std::io::Error::new(
                ErrorKind::NotFound,
                format!("{} has no folder {VAULT_STATE_DIR}", self.root.display()),
            ));
        }
        let mut path = self.root.join(VAULT_STATE_DIR);
        for part in below.components() {
            path.push(part);
            real_folder(&path)?;
        }
        Ok(path)
    }
}

/// The vault folder holds its mark, the real folder `.holon/`. Without it the
/// folder can be the mount point of a drive that is not there.
fn marked(root: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(root.join(VAULT_STATE_DIR)) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(false),
        Err(e) => Err(e),
    }
}

fn no_vault(root: &Path) -> Reason {
    Reason(format!(
        "the folder of the vault {}, or {VAULT_STATE_DIR} in it, is not there",
        root.display()
    ))
}

/// The move gave an error. It can be done all the same (a network disk), so
/// only what is in the slot now tells: the staged text, untouched, goes; else
/// the end is not known.
fn unmoved(
    inner: &Inner,
    change: &FileChange,
    slot: &Path,
    page: &Path,
    e: &std::io::Error,
    staged: Option<(Stamp, TextHash)>,
) -> FileEnd {
    let not_known =
        |what: String| FileEnd::NotKnown(Reason(format!("{}; {what}", why("write", page, e))));
    match staged {
        Some(decided) => {
            let end = planted_faults::fault!(
                "holon-file-sync-ports::unmoved-without-look",
                // No program ever saw the staged text.
                remove_slot(inner, slot, decided, None),
                match std::fs::remove_file(slot) {
                    Ok(()) => Some(SlotEnd::Removed),
                    Err(rm) => Some(SlotEnd::Failed(why("remove", slot, &rm))),
                }
            );
            match end {
                Some(SlotEnd::Removed) => {}
                None => return not_known(format!("no file is at the slot {} now", slot.display())),
                Some(SlotEnd::Changed(_)) => {
                    return not_known(format!(
                        "the slot {} holds another text now",
                        slot.display()
                    ));
                }
                Some(SlotEnd::Failed(reason)) => return not_known(reason.0),
                Some(SlotEnd::InUse(_) | SlotEnd::NoAnswer) => {
                    unreachable!("the removal of a staged text asks nobody")
                }
            }
        }
        None => match std::fs::symlink_metadata(slot) {
            Err(look) if look.kind() == ErrorKind::NotFound => {}
            Ok(_) => return not_known(format!("a file is at the slot {} now", slot.display())),
            Err(look) => return not_known(why("look at the slot", slot, &look).0),
        },
    }
    match change {
        FileChange::New { .. } if e.kind() == ErrorKind::AlreadyExists => FileEnd::NotNew,
        FileChange::Exchange { .. } if e.kind() == ErrorKind::NotFound => FileEnd::NotNew,
        _ => FileEnd::NotStarted(failure(why("write", page, e), e)),
    }
}

fn is_there(path: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// `to` is another spelling of the name of `from`, which is there: the disk
/// finds the same file, and the folder shows no name `to`.
fn is_same_entry(from: &Path, to: &Path) -> std::io::Result<bool> {
    let (one, other) = (
        std::fs::symlink_metadata(from)?,
        std::fs::symlink_metadata(to)?,
    );
    let is_one_file = (one.dev(), one.ino()) == (other.dev(), other.ino());
    Ok(is_one_file && !shows_name(to)?)
}

/// `path`, which is there, with its last name as the folder shows it: a disk
/// can find a file by another spelling.
fn shown_name(path: &Path) -> std::io::Result<PathBuf> {
    if shows_name(path)? {
        return Ok(path.to_path_buf());
    }
    let own = std::fs::symlink_metadata(path)?;
    for entry in std::fs::read_dir(path.parent().expect("a path has a folder"))? {
        let entry = entry?;
        let there = entry.metadata()?;
        if (there.dev(), there.ino()) == (own.dev(), own.ino()) {
            return Ok(entry.path());
        }
    }
    Err(ErrorKind::NotFound.into())
}

/// The listing of the folder of `path` has its last name in this spelling.
fn shows_name(path: &Path) -> std::io::Result<bool> {
    let name = path.file_name().expect("a path has a name");
    for entry in std::fs::read_dir(path.parent().expect("a path has a folder"))? {
        if entry?.file_name() == name {
            return Ok(true);
        }
    }
    Ok(false)
}

fn create_with(path: &Path, text: &[u8]) -> std::io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(text)?;
    sync_done(&file)
}

/// A real folder at `path`, made when nothing is there. A link is refused.
fn real_folder(path: &Path) -> std::io::Result<PathBuf> {
    match std::fs::create_dir(path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Err(std::io::Error::other(format!(
            "{} is no folder",
            path.display()
        )));
    }
    Ok(path.to_path_buf())
}

/// [`open_page`] or [`open_slot`].
type Open = fn(&Path) -> std::io::Result<File>;

/// Text and stamp of `path` (inside the vault) from one open file.
/// `Gone` only after a listing.
fn look(inner: &Inner, path: &Path, open: Open) -> DiskSeen {
    let clock = *inner.clock.lock().unwrap();
    let seen = look_after(inner, path, open, clock.last_ns, clock.step_ns);
    match &seen {
        DiskSeen::Text(shown) | DiskSeen::CutInLetter(shown) if shown.young => {}
        _ => return seen,
    }
    // Without the clock the text stays young: nothing proves the stamp.
    let Ok((step, now)) = (inner.clock_step()).and_then(|step| Ok((step, inner.disk_now()?)))
    else {
        return seen;
    };
    look_after(inner, path, open, now, Some(step))
}

/// `now_ns`: a time of the disk from before this look.
fn look_after(
    inner: &Inner,
    path: &Path,
    open: Open,
    now_ns: i128,
    step_ns: Option<i128>,
) -> DiskSeen {
    let is_old = |stamp: &Stamp| {
        step_ns.is_some_and(|step| now_ns.saturating_sub(stamp.modified_ns) >= step)
    };
    for _ in 0..READS {
        match read_stable(path, open) {
            Ok(Got::Text(bytes, stamp)) => {
                return match other_spelling(inner, path) {
                    Ok(None) => {
                        let young = planted_faults::fault!(
                            "holon-file-sync-ports::no-text-is-young",
                            !is_old(&stamp),
                            false
                        );
                        text_of(bytes, stamp, young, path)
                    }
                    Ok(Some(folder)) => DiskSeen::Gone(GoneProof { folder }),
                    Err(e) => DiskSeen::Unreadable(why("list the folders of", path, &e)),
                };
            }
            Ok(Got::Changed) => continue,
            Ok(Got::NotThere) => match gone_proof(inner, path) {
                Ok(Some(seen)) => return seen,
                Ok(None) => continue,
                Err(e) => return DiskSeen::Unreadable(why("list the folder of", path, &e)),
            },
            Err(e) => return DiskSeen::Unreadable(why("read", path, &e)),
        }
    }
    DiskSeen::Unreadable(Reason(format!(
        "{} changed during each of {READS} reads, or a link there leads nowhere",
        path.display()
    )))
}

/// `path` was read. `Some`: a listing on the way to it does not show its name
/// in this spelling; that folder.
fn other_spelling(inner: &Inner, path: &Path) -> std::io::Result<Option<String>> {
    if planted_faults::fault!(
        "holon-file-sync-ports::each-spelling-of-a-name-is-there",
        is_real_name(path)?,
        true
    ) {
        return Ok(None);
    }
    let mut on_way: Vec<&Path> = (path.ancestors())
        .take_while(|part| *part != inner.root)
        .collect();
    on_way.reverse();
    for part in on_way {
        if !shows_name(part)? {
            return Ok(Some(inner.rel(part.parent().expect("a path has a folder"))));
        }
    }
    Ok(None)
}

/// `true`: the disk has the file under exactly this path. `false`: the listings
/// decide.
#[cfg(target_os = "macos")]
fn is_real_name(path: &Path) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let mut name = [0u8; libc::PATH_MAX as usize];
    // SAFETY: an open descriptor and a buffer of PATH_MAX bytes.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, name.as_mut_ptr()) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    let name = std::ffi::CStr::from_bytes_until_nul(&name).expect("the kernel ends the path");
    Ok(name.to_bytes() == path.as_os_str().as_encoded_bytes())
}

/// `true`: the disk has the file under exactly this path. `false`: the listings
/// decide.
#[cfg(not(target_os = "macos"))]
fn is_real_name(path: &Path) -> std::io::Result<bool> {
    let name = path.to_str().expect("a file key is text");
    let swapped: String = (name.chars())
        .map(|c| match c {
            c if c.is_ascii_lowercase() => c.to_ascii_uppercase(),
            c => c.to_ascii_lowercase(),
        })
        .collect();
    let file = path.file_name().expect("a file has a name").len();
    // Only a disk that folds names finds the other case.
    let other = format!(
        "{}{}",
        &name[..name.len() - file],
        &swapped[name.len() - file..]
    );
    Ok(!is_there(Path::new(&other))?)
}

/// A slot is `Gone` only when no text is at its second name either.
fn read_slot(inner: &Inner, path: &Path) -> DiskSeen {
    let seen = look(inner, path, open_slot);
    if !matches!(seen, DiskSeen::Gone(_)) {
        return seen;
    }
    match inner.put_back(path) {
        Ok(true) => look(inner, path, open_slot),
        Ok(false) => seen,
        Err(reason) => DiskSeen::Unreadable(reason),
    }
}

enum Got {
    Text(Vec<u8>, Stamp),
    /// The stamp of the open file was another one after the read.
    Changed,
    NotThere,
}

fn no_file() -> std::io::Error {
    std::io::Error::other("no file")
}

/// A page can be a link.
fn open_page(path: &Path) -> std::io::Result<File> {
    open_file(path, 0)
}

/// Holon puts only regular files into its slots; anything else is refused.
pub(crate) fn open_slot(path: &Path) -> std::io::Result<File> {
    let flags = planted_faults::fault!(
        "holon-file-sync-ports::a-slot-is-opened-as-a-page",
        libc::O_NOFOLLOW,
        0
    );
    open_file(path, flags).map_err(|e| match e.raw_os_error() {
        Some(libc::ELOOP) => no_file(),
        _ => e,
    })
}

/// `None`: no regular file, or a file with a second name.
fn open_kept(entry: &std::fs::DirEntry) -> std::io::Result<Option<File>> {
    if !entry.file_type()?.is_file() {
        return Ok(None);
    }
    let file = open_slot(&entry.path())?;
    Ok((file.metadata()?.nlink() == 1).then_some(file))
}

/// The check is on the opened file, as the entry at `path` can change; the open
/// waits for no pipe.
fn open_file(path: &Path, flags: libc::c_int) -> std::io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | flags)
        .open(path)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(no_file())
    }
}

fn read_stable(path: &Path, open: Open) -> std::io::Result<Got> {
    let mut file = match open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Got::NotThere),
        Err(e) => return Err(e),
    };
    let before = file.metadata()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let after = stamp_of(&file.metadata()?);
    Ok(
        if stamp_of(&before) == after && after.size == bytes.len() as u64 {
            Got::Text(bytes, after)
        } else {
            Got::Changed
        },
    )
}

/// `Some`: the nearest folder above `path` that is there has no entry on the
/// way to it, or the vault is not there. `None`: that entry is there now, so
/// the read starts again.
///
/// Limit: a vault that goes away after the first look at its mark and is back
/// before the second one is not noticed.
fn gone_proof(inner: &Inner, path: &Path) -> std::io::Result<Option<DiskSeen>> {
    let root = inner.root.as_path();
    let marked_before = planted_faults::fault!(
        "holon-file-sync-ports::proof-without-the-first-mark",
        marked(root)?,
        true
    );
    inner.step(Step::MarkSeen);
    let own = path.parent().expect("a file has a folder");
    let (mut dir, mut on_way) = (own, path.file_name().expect("a file has a name"));
    let entries = loop {
        match std::fs::read_dir(dir) {
            Ok(entries) => break entries,
            Err(e)
                if e.kind() == ErrorKind::NotFound
                    && planted_faults::fault!(
                        "holon-file-sync-ports::gone-only-in-own-folder",
                        dir != root,
                        false
                    ) =>
            {
                on_way = dir
                    .file_name()
                    .expect("a folder below the vault has a name");
                dir = dir.parent().expect("a folder below the vault has a folder");
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Ok(Some(DiskSeen::FolderNotPresent));
            }
            Err(e) => return Err(e),
        }
    };
    let placeholder = placeholder_path(Path::new(on_way));
    for entry in entries {
        let entry = entry?.file_name();
        if entry == on_way {
            return Ok(None);
        }
        if dir == own && entry == *placeholder {
            return Ok(Some(DiskSeen::Unreadable(Reason(format!(
                "{} is not on this disk now",
                path.display()
            )))));
        }
    }
    inner.step(Step::Looked);
    let marked_after = planted_faults::fault!(
        "holon-file-sync-ports::proof-without-the-second-mark",
        marked(root)?,
        true
    );
    let marked = planted_faults::fault!(
        "holon-file-sync-ports::gone-without-vault-mark",
        marked_before && marked_after,
        true
    );
    if !marked {
        return Ok(Some(DiskSeen::FolderNotPresent));
    }
    let folder = dir
        .strip_prefix(root)
        .expect("the walk stays in the vault")
        .to_str()
        .expect("a folder of a file key is text");
    Ok(Some(DiskSeen::Gone(GoneProof {
        folder: folder.to_string(),
    })))
}

fn text_of(bytes: Vec<u8>, stamp: Stamp, young: bool, path: &Path) -> DiskSeen {
    match String::from_utf8(bytes) {
        Ok(text) => DiskSeen::Text(Shown {
            text: text.into(),
            stamp,
            young,
        }),
        Err(e) if e.utf8_error().error_len().is_none() => {
            let whole = e.utf8_error().valid_up_to();
            let mut bytes = e.into_bytes();
            bytes.truncate(whole);
            DiskSeen::CutInLetter(Shown {
                text: String::from_utf8(bytes)
                    .expect("cut at the last whole letter")
                    .into(),
                stamp,
                young,
            })
        }
        Err(e) => DiskSeen::Unreadable(Reason(format!("{} is no text: {e}", path.display()))),
    }
}

/// `Empty` only when the vault was there before and after the look.
///
/// Limit: a vault that goes away after the first look at its mark and is back
/// before the second one is not noticed.
fn look_at_slot(inner: &Inner, path: &Path) -> SlotSeen {
    let root = inner.root.as_path();
    let marked_before = planted_faults::fault!(
        "holon-file-sync-ports::empty-without-the-first-mark",
        marked(root),
        Ok(true)
    );
    inner.step(Step::MarkSeen);
    if let Err(reason) = inner.put_back(path) {
        return SlotSeen::Unreadable(reason);
    }
    let looked = std::fs::symlink_metadata(path);
    inner.step(Step::Looked);
    match looked {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let marked_after = planted_faults::fault!(
                "holon-file-sync-ports::empty-without-the-second-mark",
                marked(root),
                Ok(true)
            );
            let there = planted_faults::fault!(
                "holon-file-sync-ports::empty-without-the-vault",
                marked_before.and_then(|before| Ok(before && marked_after?)),
                Ok(true)
            );
            match there {
                Ok(true) => SlotSeen::Empty,
                Ok(false) => SlotSeen::Unreadable(no_vault(root)),
                Err(e) => SlotSeen::Unreadable(why("look at the mark of", root, &e)),
            }
        }
        Err(e) => SlotSeen::Unreadable(why("look at the slot", path, &e)),
        Ok(meta) if !meta.is_file() => SlotSeen::Unreadable(why("read", path, &no_file())),
        Ok(meta) if meta.nlink() > 1 => SlotSeen::SecondName(stamp_of(&meta)),
        Ok(meta) => SlotSeen::Stamp(stamp_of(&meta)),
    }
}

/// The second name of a slot while it is removed. A text that lies there is
/// still the text of the slot.
fn second_name(slot: &Path) -> PathBuf {
    let mut name = slot.as_os_str().to_owned();
    name.push(".");
    name.push(GOING);
    name.into()
}

/// `None`: no file is at the slot. The slot goes to its second name before the
/// last read, so a program that still writes into it reaches the file that
/// comes back.
///
/// `without_answer`: a program can have the slot open. The question comes
/// before the last read: a program can write and close between the two, and
/// after the answer "nobody" none can open the slot anew.
fn remove_slot(
    inner: &Inner,
    path: &Path,
    decided: (Stamp, TextHash),
    without_answer: Option<WithoutAnswer>,
) -> Option<SlotEnd> {
    let failed = |what: &str, e: &std::io::Error| Some(SlotEnd::Failed(why(what, path, e)));
    let read_again = planted_faults::fault!(
        "holon-file-sync-ports::remove-slot-without-read",
        true,
        false
    );
    if !read_again {
        return match std::fs::remove_file(path) {
            Ok(()) => Some(SlotEnd::Removed),
            Err(e) => failed("remove the slot", &e),
        };
    }
    if let Err(reason) = inner.put_back(path) {
        return Some(SlotEnd::Failed(reason));
    }
    let asks_first = planted_faults::fault!(
        "holon-file-sync-ports::a-slot-is-read-before-the-question",
        true,
        false
    );
    let stays_open = |at: &Path| without_answer.and_then(|w| inner.stays_open(at, w));
    if asks_first && let Some(end) = stays_open(path) {
        return Some(end);
    }
    let held = match read_slot_file(path) {
        Ok(held) => held,
        Err(e) if e.kind() == ErrorKind::NotFound => return None,
        Err(e) => return failed("read the slot", &e),
    };
    let text_counts = planted_faults::fault!(
        "holon-file-sync-ports::remove-slot-compares-stamp-only",
        true,
        false
    );
    let shown = match text_of(held.0.clone(), held.1, true, path) {
        DiskSeen::Text(shown) | DiskSeen::CutInLetter(shown) => shown,
        _ => return Some(SlotEnd::Changed(held.1)),
    };
    let hash = planted_faults::fault!(
        "holon-file-sync-ports::remove-slot-hashes-the-bytes",
        TextHash::of(&shown.text),
        TextHash(*blake3::hash(&held.0).as_bytes())
    );
    if shown.stamp != decided.0 || (text_counts && hash != decided.1) {
        return Some(SlotEnd::Changed(held.1));
    }
    let going = second_name(path);
    match std::fs::rename(path, &going) {
        Ok(()) => inner.step(Step::Aside),
        Err(e) if e.kind() == ErrorKind::NotFound => return None,
        Err(e) => return failed("give a second name to the slot", &e),
    }
    let stays = match read_slot_file(&going) {
        Ok(now) if now == held => {
            if !asks_first && let Some(end) = stays_open(&going) {
                end
            } else {
                match std::fs::remove_file(&going) {
                    Ok(()) => return Some(SlotEnd::Removed),
                    Err(e) => SlotEnd::Failed(why("remove the slot", &going, &e)),
                }
            }
        }
        Ok(now) => SlotEnd::Changed(now.1),
        Err(e) => SlotEnd::Failed(why("read the slot again at", &going, &e)),
    };
    let back = planted_faults::fault!(
        "holon-file-sync-ports::remove-slot-puts-back-a-new-file",
        inner.put_back(path),
        std::fs::read(&going)
            .and_then(|text| create_with(path, &text))
            .and_then(|()| std::fs::remove_file(&going))
            .map(|()| true)
            .map_err(|e| why("write the slot again", path, &e))
    );
    match back {
        Ok(true) => Some(stays),
        Ok(false) => None,
        Err(reason) => Some(SlotEnd::Failed(reason)),
    }
}

fn read_slot_file(path: &Path) -> std::io::Result<(Vec<u8>, Stamp)> {
    read_all(&mut open_slot(path)?)
}

fn read_all(file: &mut File) -> std::io::Result<(Vec<u8>, Stamp)> {
    use std::io::Seek;
    for _ in 0..READS {
        file.rewind()?;
        let before = stamp_of(&file.metadata()?);
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        if stamp_of(&file.metadata()?) == before && before.size == bytes.len() as u64 {
            return Ok((bytes, before));
        }
    }
    Err(std::io::Error::other(format!(
        "it changed during each of {READS} reads"
    )))
}

/// The name of the vault file that a placeholder of iCloud stands for.
fn placeholder_of(name: &str) -> Option<&str> {
    name.strip_prefix('.')?
        .strip_suffix(".icloud")
        .filter(|page| !page.is_empty())
}

/// The path of the placeholder of the file at `path`.
fn placeholder_path(path: &Path) -> PathBuf {
    let name = path.file_name().expect("a file has a name");
    path.with_file_name(format!(".{}.icloud", name.to_string_lossy()))
}

/// The lock file of a git or jj operation that runs in the folder of the vault,
/// see [`FolderSeen::switch_runs`].
fn lock_of_a_switch(root: &Path) -> Option<PathBuf> {
    let nearest = |name: &str| {
        (root.ancestors())
            .map(|dir| dir.join(name))
            .find(|at| at.exists())
    };
    let git = nearest(".git").and_then(|at| {
        if at.is_dir() {
            return Some(at.join("index.lock"));
        }
        match std::fs::read_to_string(&at) {
            Ok(text) => {
                let dir = text.trim().strip_prefix("gitdir:")?.trim();
                Some(at.with_file_name(dir).join("index.lock"))
            }
            Err(e) => {
                tracing::warn!("{}: git operations are not noticed", why("read", &at, &e));
                None
            }
        }
    });
    let jj = nearest(".jj").map(|at| at.join("working_copy/working_copy.lock"));
    (git.into_iter().chain(jj)).find(|lock| lock.exists())
}

fn kind_of(name: &str) -> ListedKind {
    if holon_core::conflict_copy::is_conflict_copy(Path::new(name)) {
        ListedKind::KeptCopy
    } else if holon_filesystem::sync_conflict::is_sync_conflict_artifact(Path::new(name)) {
        ListedKind::SyncConflict
    } else {
        ListedKind::Page
    }
}

fn stamp_of(meta: &std::fs::Metadata) -> Stamp {
    Stamp {
        modified_ns: modified_ns(meta),
        size: meta.size(),
        inode: meta.ino(),
    }
}

fn modified_ns(meta: &std::fs::Metadata) -> i128 {
    i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec())
}

fn why(what: &str, path: &Path, e: &std::io::Error) -> Reason {
    Reason(format!("Holon could not {what} {}: {e}", path.display()))
}

/// `Never` for the errors that stay until the user changes something: a
/// read-only path, a name that is too long, a disk without the call.
fn failure(reason: Reason, e: &std::io::Error) -> Failure {
    let never = planted_faults::fault!(
        "holon-file-sync-ports::never-as-now",
        is_refusal(e)
            || e.raw_os_error().is_some_and(|n| {
                [
                    libc::EACCES,
                    libc::EROFS,
                    libc::ENAMETOOLONG,
                    libc::ENOTDIR,
                    libc::EISDIR,
                ]
                .contains(&n)
            }),
        false
    );
    if never {
        Failure::Never(reason)
    } else {
        Failure::Now(reason)
    }
}

/// The name of the file system (macOS), or its number (Linux).
pub fn disk_kind(dir: &Path) -> std::io::Result<String> {
    let path = path_cstring(dir)?;
    let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: a NUL-terminated path and a struct of the right type.
    if unsafe { libc::statfs(path.as_ptr(), &mut fs) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: the kernel fills a NUL-terminated name.
        let name = unsafe { std::ffi::CStr::from_ptr(fs.f_fstypename.as_ptr()) };
        Ok(name.to_string_lossy().into_owned())
    }
    #[cfg(not(target_os = "macos"))]
    Ok(format!("{:#x}", fs.f_type))
}

/// Data and size on the device before the file gets a name that others see.
fn sync_in_order(file: &File) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: an open descriptor.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) } == -1 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    file.sync_all()
}

/// On the device, not in a cache, when it returns.
fn sync_done(file: &File) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: an open descriptor.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) } == -1 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    file.sync_all()
}

#[derive(Clone, Copy)]
enum Rename {
    /// Both paths exist and trade places.
    Exchange,
    /// The target must not exist.
    NoReplace,
}

/// The errors by which a disk says that it has no such call: EPERM, EINVAL,
/// ENOTSUP, ENOSYS, and EXDEV for a slot on another disk than its page.
fn is_refusal(e: &std::io::Error) -> bool {
    e.raw_os_error().is_some_and(|n| {
        [
            libc::EPERM,
            libc::EINVAL,
            libc::ENOTSUP,
            libc::EOPNOTSUPP,
            libc::ENOSYS,
            libc::EXDEV,
        ]
        .contains(&n)
    })
}

pub(crate) fn path_cstring(path: &Path) -> std::io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|e| {
        std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("{} holds a NUL byte: {e}", path.display()),
        )
    })
}

#[cfg(target_os = "macos")]
fn rename2(from: &Path, to: &Path, how: Rename) -> std::io::Result<()> {
    let flags = match how {
        Rename::Exchange => libc::RENAME_SWAP,
        Rename::NoReplace => libc::RENAME_EXCL,
    };
    let (from, to) = (path_cstring(from)?, path_cstring(to)?);
    // SAFETY: two NUL-terminated paths that live longer than the call.
    match unsafe {
        libc::renameatx_np(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            flags,
        )
    } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// The raw call: the `renameat2` of the C library is missing on older ones.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn rename2(from: &Path, to: &Path, how: Rename) -> std::io::Result<()> {
    let flags = match how {
        Rename::Exchange => libc::RENAME_EXCHANGE,
        Rename::NoReplace => libc::RENAME_NOREPLACE,
    };
    let (from, to) = (path_cstring(from)?, path_cstring(to)?);
    // SAFETY: two NUL-terminated paths that live longer than the call.
    match unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            flags,
        )
    } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}
