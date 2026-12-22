//! The vault on a real disk: [`FilePort`] for disks that can exchange two files
//! and create a file only where nothing is, in one step each (APFS; ext4,
//! tmpfs, f2fs and the other disks of Linux that have `renameat2`).
//!
//! A write never renames over the page. Holon's text goes into a slot first and
//! then trades places with the page, so a save of another program before that
//! moment is in the slot afterwards, and one after it is in the page.
//!
//! What `Changed` means on the disk: the text was on the device before it got
//! the name of the page (`fsync`; on macOS `F_BARRIERFSYNC`, which keeps the
//! order without a flush of the device), and the folders of the page and the
//! slot were on the device before the call returned (`fsync`; on macOS
//! `F_FULLFSYNC`, because a plain `fsync` there leaves the data in the cache of
//! the drive).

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
use std::time::SystemTime;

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
use holon_file_sync::file_port::UnreadableFolder;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::Reason;
use holon_file_sync::types::Shown;
use holon_file_sync::types::Stamp;
use holon_file_sync::types::TextHash;
use holon_file_sync::types::WallTime;
use holon_filesystem::state_dir::VAULT_STATE_DIR;
use holon_filesystem::vault_filter::VaultFilter;
use holon_filesystem::vault_filter::VaultRefusal;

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
    /// The folders of both are on the device.
    Synced,
    /// The mark of the vault was looked at the first time, the slot or the
    /// folder not yet.
    MarkSeen,
    /// The slot or the folder was looked at, the mark not yet a second time.
    Looked,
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
    /// Different for each open, so that a slot name is never used again, also
    /// after a new start.
    run: u64,
    next: AtomicU64,
    /// The try of each disk number: only an answer of the disk is kept, never
    /// an error of the moment.
    disks: Mutex<HashMap<u64, Result<(), Reason>>>,
    #[cfg(feature = "test-helpers")]
    seams: Seams,
}

#[cfg(feature = "test-helpers")]
#[derive(Default)]
pub struct Seams {
    /// The disk refuses the exchange and the create, as a disk without them.
    pub no_exchange: bool,
    pub at_step: Option<Hook>,
    /// Called for each folder of a listing, after its time was taken and
    /// before its files are read.
    pub in_listing: Option<ListHook>,
    /// The move of a change gives this error, after it was done (`true`) or
    /// without it.
    pub move_error: Option<(bool, i32)>,
    /// The write into the slot fails after the text is in it.
    pub stage_error: bool,
}

impl DiskFiles {
    /// `root` is the real path of the vault folder.
    pub fn open(root: &Path) -> Self {
        Self::with(
            root,
            #[cfg(feature = "test-helpers")]
            Seams::default(),
        )
    }

    #[cfg(feature = "test-helpers")]
    pub fn with_seams(root: &Path, seams: Seams) -> Self {
        Self::with(root, seams)
    }

    fn with(root: &Path, #[cfg(feature = "test-helpers")] seams: Seams) -> Self {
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
                run,
                next: AtomicU64::new(0),
                disks: Mutex::new(HashMap::new()),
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
            Err(e) => panic!("the disk work was cancelled: {e}"),
        }
    }
}

#[async_trait]
impl FilePort for DiskFiles {
    async fn read(&self, file: &FileKey) -> DiskSeen {
        let file = file.clone();
        self.blocking(move |inner| look(inner, &inner.root.join(file.as_str())))
            .await
    }

    async fn list(&self, scope: &Scope) -> Result<Listing, ListError> {
        let scope = scope.clone();
        self.blocking(move |inner| inner.list(&scope)).await
    }

    async fn change(&self, change: &FileChange, slot: &SlotName) -> FileEnd {
        let (change, slot) = (change.clone(), slot.clone());
        self.blocking(move |inner| inner.change(&change, &slot))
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

    async fn remove_slot(&self, slot: &SlotName, decided: &(Stamp, TextHash)) -> SlotEnd {
        let (path, decided) = (self.slot_path(slot), *decided);
        self.blocking(move |inner| inner.remove_slot(&path, decided))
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
        if self.seams.no_exchange {
            return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        }
        rename2(from, to, how)
    }

    /// The move of a change.
    fn move_page(&self, from: &Path, to: &Path, how: Rename) -> std::io::Result<()> {
        #[cfg(feature = "test-helpers")]
        if let Some((done, errno)) = self.seams.move_error {
            if done {
                self.rename2(from, to, how)?;
            }
            return Err(std::io::Error::from_raw_os_error(errno));
        }
        self.rename2(from, to, how)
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
    /// the nearest folder above it that is there.
    fn slot_folder(&self, file: &FileKey) -> Result<(PathBuf, u64), Failure> {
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
        self.ready(dev, &dir)?;
        Ok((dir, dev))
    }

    /// One try on each disk, before the first write there.
    fn ready(&self, dev: u64, dir: &Path) -> Result<(), Failure> {
        if let Some(known) = self.disks.lock().unwrap().get(&dev) {
            return known.clone().map_err(Failure::Never);
        }
        let answer = self
            .try_disk(dir)
            .map_err(|e| failure(why("try the disk of", dir, &e), &e))?;
        self.disks.lock().unwrap().insert(dev, answer.clone());
        answer.map_err(Failure::Never)
    }

    /// `Err` of the outer result: the try did not end; `Err` of the inner one:
    /// the disk said that it cannot.
    fn try_disk(&self, dir: &Path) -> std::io::Result<Result<(), Reason>> {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let a = dir.join(format!("try.{:016x}-{n}.a", self.run));
        let b = dir.join(format!("try.{:016x}-{n}.b", self.run));
        create_with(&a, b"a")?;
        create_with(&b, b"b")?;
        let refused = |how: &str, e: &std::io::Error| {
            Reason(format!("the disk of {} cannot {how}: {e}", dir.display()))
        };
        let answer = match self.rename2(&a, &b, Rename::NoReplace) {
            Ok(()) => Err(Reason(format!(
                "the disk of {} replaced a file at a create",
                dir.display()
            ))),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                match self.rename2(&a, &b, Rename::Exchange) {
                    Ok(()) if std::fs::read(&a)? == b"b" && std::fs::read(&b)? == b"a" => Ok(()),
                    Ok(()) => Err(Reason(format!(
                        "the disk of {} exchanged two files wrong",
                        dir.display()
                    ))),
                    Err(e) if is_refusal(&e) => Err(refused("exchange two files", &e)),
                    Err(e) => return Err(e),
                }
            }
            Err(e) if is_refusal(&e) => Err(refused("create a file only where nothing is", &e)),
            Err(e) => return Err(e),
        };
        std::fs::remove_file(&a)?;
        if b.exists() {
            std::fs::remove_file(&b)?;
        }
        Ok(answer)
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
        if let Err(failure) = self.slot_folder(change.path()) {
            return self.without_exchange(change, &page, failure);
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
            FileChange::Exchange { .. } | FileChange::Remove { .. } => {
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
        let staged = match change {
            FileChange::New { text, .. } | FileChange::Exchange { text, .. } => {
                match self.stage(&slot, text.as_bytes(), mode) {
                    Ok(stamp) => Some((stamp, TextHash(*blake3::hash(text.as_bytes()).as_bytes()))),
                    Err(end) => return end,
                }
            }
            FileChange::Remove { .. } => None,
        };
        if staged.is_some() {
            self.step(Step::Staged);
        }
        let moved = match change {
            FileChange::New { .. } => self.move_page(&slot, &page, Rename::NoReplace),
            FileChange::Exchange { .. } => self.move_page(&slot, &page, Rename::Exchange),
            FileChange::Remove { .. } => self.move_page(&page, &slot, Rename::NoReplace),
        };
        if let Err(e) = moved {
            return unmoved(self, change, &slot, &page, &e, staged);
        }
        self.step(Step::Moved);
        let synced = sync_folder(page.parent().expect("a page has a folder"))
            .and_then(|()| sync_folder(slot.parent().expect("a slot has a folder")));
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
            FileChange::Exchange { .. } | FileChange::Remove { .. } => match look(self, &slot) {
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
            now: Some(look(self, &page)),
        }
    }

    /// The new text in a new file at `slot`, on the device. On an error no file
    /// of this call is left there, else the end is `NotKnown`.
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

    /// The disk has no exchange, or its try did not end.
    fn without_exchange(&self, change: &FileChange, page: &Path, failure: Failure) -> FileEnd {
        let FileChange::Exchange { text, .. } = change else {
            return FileEnd::NotStarted(failure);
        };
        planted_faults::fault!(
            "holon-file-sync-ports::done-without-exchange",
            FileEnd::NotStarted(failure),
            {
                let came_off = look(self, page);
                std::fs::write(page.with_extension("tmp"), text.as_bytes()).unwrap();
                std::fs::rename(page.with_extension("tmp"), page).unwrap();
                FileEnd::Changed {
                    came_off: match came_off {
                        DiskSeen::Text(shown) => Some(shown),
                        _ => None,
                    },
                    now: Some(look(self, page)),
                }
            }
        )
    }

    fn list(&self, scope: &Scope) -> Result<Listing, ListError> {
        self.vault_there()?;
        let filter = VaultFilter::for_root(&self.root);
        let mut walk = Walk {
            files: Vec::new(),
            times: Vec::new(),
            unreadable: Vec::new(),
        };
        match scope {
            Scope::Vault => self.list_folder(&self.root, true, &filter, &mut walk)?,
            Scope::Folders(folders) => {
                for folder in folders {
                    let dir = self.root.join(folder);
                    self.list_folder(&dir, false, &filter, &mut walk)?;
                }
            }
        }
        let Walk {
            files,
            times,
            unreadable,
        } = walk;
        // Taken again after the last folder: a move from a folder listed later
        // into one listed earlier is in no listing, and only this time shows
        // it.
        let mut still = true;
        for time in &times {
            let again = planted_faults::fault!(
                "holon-file-sync-ports::still-per-folder",
                match std::fs::metadata(&time.dir) {
                    Ok(meta) => Some(modified_ns(&meta)),
                    Err(e) if e.kind() == ErrorKind::NotFound => None,
                    Err(e) => {
                        return Err(ListError::Unreadable(why(
                            "look at the folder",
                            &time.dir,
                            &e,
                        )));
                    }
                },
                Some(time.own_after)
            );
            still &= again == Some(time.before) && time.older;
        }
        self.vault_there()?;
        Ok(Listing {
            files,
            still,
            unreadable,
        })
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

    fn remove_slot(&self, path: &Path, decided: (Stamp, TextHash)) -> SlotEnd {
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
        if let Some(end) = remove_slot(self, path, decided) {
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
        self.rename2(&going, slot, Rename::NoReplace)
            .map(|()| true)
            .map_err(|e| {
                Reason(format!(
                    "the text of the slot {} is at {} and cannot be renamed back: {e}",
                    slot.display(),
                    going.display()
                ))
            })
    }

    /// A folder below the vault that cannot be read stops only itself: it is
    /// named in the listing. One that went during the walk is not there.
    fn folder_failed(
        &self,
        what: &str,
        dir: &Path,
        e: &std::io::Error,
        unreadable: &mut Vec<UnreadableFolder>,
    ) -> Result<(), ListError> {
        if dir == self.root
            || planted_faults::fault!(
                "holon-file-sync-ports::unreadable-folder-stops-the-listing",
                false,
                true
            )
        {
            return Err(ListError::Unreadable(why(what, dir, e)));
        }
        if e.kind() != ErrorKind::NotFound
            && planted_faults::fault!(
                "holon-file-sync-ports::unreadable-folder-left-out-silently",
                true,
                false
            )
        {
            unreadable.push(UnreadableFolder {
                folder: self.rel(dir),
                reason: why(what, dir, e),
            });
        }
        Ok(())
    }

    fn list_folder(
        &self,
        dir: &Path,
        deep: bool,
        filter: &VaultFilter,
        walk: &mut Walk,
    ) -> Result<(), ListError> {
        // ALLOW(physical_time): the disk stamps a folder with the clock of the
        // system, so only it tells the step.
        let started = SystemTime::now();
        let before = match std::fs::metadata(dir) {
            Ok(meta) => meta,
            Err(e) => {
                return self.folder_failed("look at the folder", dir, &e, &mut walk.unreadable);
            }
        };
        #[cfg(feature = "test-helpers")]
        if let Some(hook) = &self.seams.in_listing {
            hook(dir);
        }
        let step = match clock_step_ns(dir) {
            Ok(step) => step,
            Err(e) => return self.folder_failed("ask the disk of", dir, &e, &mut walk.unreadable),
        };
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) => return self.folder_failed("list", dir, &e, &mut walk.unreadable),
        };
        let mut folders = Vec::new();
        let mut named = false;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => return self.folder_failed("list", dir, &e, &mut walk.unreadable),
            };
            match self.entry(&entry, dir, deep, filter, &mut folders)? {
                Ok(Some(listed)) => walk.files.push(listed),
                Ok(None) => {}
                // One entry stops only itself; the folder is named once.
                Err(e) => {
                    if planted_faults::fault!(
                        "holon-file-sync-ports::one-entry-stops-the-listing",
                        false,
                        true
                    ) {
                        return Err(ListError::Unreadable(why("look at", &entry.path(), &e)));
                    }
                    if !named {
                        self.folder_failed("look at an entry of", dir, &e, &mut walk.unreadable)?;
                        named = true;
                    }
                }
            }
        }
        // A folder that went during its listing: the time taken again after the
        // last folder finds it gone, so the listing is not still.
        let own_after = match std::fs::metadata(dir) {
            Ok(after) => Some(modified_ns(&after)),
            Err(e) if e.kind() == ErrorKind::NotFound && dir != self.root => Some(i128::MIN),
            Err(e) => {
                self.folder_failed("look at the folder", dir, &e, &mut walk.unreadable)?;
                None
            }
        };
        if let Some(own_after) = own_after {
            walk.times.push(FolderTime {
                dir: dir.to_path_buf(),
                before: modified_ns(&before),
                own_after,
                older: planted_faults::fault!(
                    "holon-file-sync-ports::still-without-clock-step",
                    ns_since_epoch(started) - modified_ns(&before) >= step,
                    true
                ),
            });
        }
        for folder in folders {
            self.list_folder(&folder, true, filter, walk)?;
        }
        Ok(())
    }

    /// The listed file of one entry of `dir`. `Ok(None)`: no vault file, or it
    /// went. `Err` of the inner result: the entry cannot be looked at.
    fn entry(
        &self,
        entry: &std::fs::DirEntry,
        dir: &Path,
        deep: bool,
        filter: &VaultFilter,
        folders: &mut Vec<PathBuf>,
    ) -> Result<std::io::Result<Option<Listed>>, ListError> {
        let went = |e: std::io::Error| {
            if e.kind() == ErrorKind::NotFound {
                Ok(None)
            } else {
                Err(e)
            }
        };
        let path = entry.path();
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
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(e) => return Ok(went(e)),
            };
            return Ok(Ok(Some(Listed {
                file: self.key(&dir.join(page))?,
                stamp: stamp_of(&meta),
                kind: ListedKind::Placeholder,
            })));
        }
        let refused = planted_faults::fault!(
            "holon-file-sync-ports::list-dot-folders",
            filter.refusal(&path).is_some(),
            filter
                .refusal(&path)
                .is_some_and(|why| !matches!(why, VaultRefusal::Hidden(_)))
        );
        if refused {
            return Ok(Ok(None));
        }
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(e) => return Ok(went(e)),
        };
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
            if deep {
                folders.push(path);
            }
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
            kind: kind_of(&name),
        })))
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
            if holon_core::conflict_copy::is_copy_of(&path, &at_path)
                && std::fs::read(&path).map_err(|e| why("read the kept copy", &path, &e))?
                    == copy.text.as_bytes()
            {
                // It can be in the cache of the system only.
                File::open(&path)
                    .and_then(|file| sync_done(&file))
                    .and_then(|()| sync_folder(&dir))
                    .map_err(|e| why("put on the device the kept copy", &path, &e))?;
                return FileKey::parse(&self.rel(&path)).map_err(|e| Reason(e.to_string()));
            }
        }
        for seq in 0..holon_core::conflict_copy::SEQ_COUNT {
            let path = holon_core::conflict_copy::path_for(&at_path, at.0, seq);
            match create_with(&path, copy.text.as_bytes()) {
                Ok(()) => {
                    sync_folder(&dir).map_err(|e| why("put on the device the folder", &dir, &e))?;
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

struct Walk {
    files: Vec<Listed>,
    times: Vec<FolderTime>,
    unreadable: Vec<UnreadableFolder>,
}

/// The time of a folder of a listing.
struct FolderTime {
    dir: PathBuf,
    before: i128,
    own_after: i128,
    /// Older than one step of the clock when its listing began.
    older: bool,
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
                remove_slot(inner, slot, decided),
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
        _ => FileEnd::NotStarted(failure(why("write", page, e), e)),
    }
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

/// Text and stamp of `path` (inside the vault) from one open file.
/// `Gone` only after a listing.
fn look(inner: &Inner, path: &Path) -> DiskSeen {
    for _ in 0..READS {
        match read_stable(path) {
            Ok(Got::Text(bytes, stamp)) => return text_of(bytes, stamp, path),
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

/// A slot is `Gone` only when no text is at its second name either.
fn read_slot(inner: &Inner, path: &Path) -> DiskSeen {
    let seen = look(inner, path);
    if !matches!(seen, DiskSeen::Gone(_)) {
        return seen;
    }
    match inner.put_back(path) {
        Ok(true) => look(inner, path),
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

fn read_stable(path: &Path) -> std::io::Result<Got> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Got::NotThere),
        Err(e) => return Err(e),
    };
    let before = file.metadata()?;
    if !before.is_file() {
        return Err(std::io::Error::other("no file"));
    }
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
    let placeholder = format!(".{}.icloud", on_way.to_string_lossy());
    for entry in entries {
        let entry = entry?.file_name();
        if entry == on_way {
            return Ok(None);
        }
        if dir == own && entry.to_str() == Some(&placeholder) {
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

fn text_of(bytes: Vec<u8>, stamp: Stamp, path: &Path) -> DiskSeen {
    match String::from_utf8(bytes) {
        Ok(text) => DiskSeen::Text(Shown {
            text: text.into(),
            stamp,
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
        Ok(meta) if !meta.is_file() => {
            SlotSeen::Unreadable(Reason(format!("the slot {} is no file", path.display())))
        }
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
/// Limit: a write between the last read and the removal is lost.
fn remove_slot(inner: &Inner, path: &Path, decided: (Stamp, TextHash)) -> Option<SlotEnd> {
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
    let shown = match text_of(held.0.clone(), held.1, path) {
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
        Ok(now) if now == held => match std::fs::remove_file(&going) {
            Ok(()) => return Some(SlotEnd::Removed),
            Err(e) => SlotEnd::Failed(why("remove the slot", &going, &e)),
        },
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
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    read_all(&mut file)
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

fn ns_since_epoch(at: SystemTime) -> i128 {
    match at.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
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

/// The step of the clock with which this disk stamps a change. A change in the
/// same step as an earlier one can leave the time of the folder as it was.
pub fn clock_step_ns(dir: &Path) -> std::io::Result<i128> {
    const MS: i128 = 1_000_000;
    let fs = disk_kind(dir)?;
    Ok(match fs.as_str() {
        // macOS stamps from its fine clock.
        "apfs" => MS,
        "hfs" => 1_000 * MS,
        // The time of FAT and exFAT has a step of two seconds.
        "msdos" | "exfat" | "0x4d44" | "0x2011bab0" => 2_000 * MS,
        // Linux stamps from the coarse clock: one tick, at most 10 ms.
        _ if cfg!(any(target_os = "linux", target_os = "android")) => 10 * MS,
        _ => 2_000 * MS,
    })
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

fn sync_folder(dir: &Path) -> std::io::Result<()> {
    sync_done(&File::open(dir)?)
}

#[derive(Clone, Copy)]
enum Rename {
    /// Both paths exist and trade places.
    Exchange,
    /// The target must not exist.
    NoReplace,
}

/// The errors by which a disk says that it has no such rename: EPERM, EINVAL,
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

fn path_cstring(path: &Path) -> std::io::Result<std::ffi::CString> {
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
    let flags: libc::c_uint = match how {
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
