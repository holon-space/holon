//! `FileSystem` port (ADR 0011): all org/markdown SerDe disk access goes
//! through this trait so tests can substitute an in-memory adapter.
//!
//! Canonicalization is the adapter's responsibility — call sites pass paths
//! as-is and adapters normalise (real fs: `std::fs::canonicalize`, incl.
//! macOS `/var → /private/var` symlink resolution).

use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use async_trait::async_trait;

use crate::state_dir::EntryKind;

/// Filesystem entries found by scanning a directory.
///
/// `files` contains *all* files (not filtered by extension) — format-specific
/// filters (`.org`, `.md`) belong to the caller.
#[derive(Debug, Default, Clone)]
pub struct ScannedEntries {
    pub files: Vec<PathBuf>,
}

/// Subset of `std::fs::Metadata` the sync path needs (dirty-check signatures).
#[derive(Debug, Clone, Copy)]
pub struct FileMeta {
    pub modified: SystemTime,
    pub len: u64,
}

/// What a file was when Holon read it: the basis a write-back over it is
/// checked against. Only an adapter mints one, from the read itself, so a
/// write-back cannot name a basis it never read.
///
/// The file is identified by inode (where the platform has one), size and
/// mtime: an atomic replacement changes the inode, an in-place edit the mtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStamp(Basis);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Basis {
    Absent,
    Present {
        inode: Option<u64>,
        len: u64,
        modified: SystemTime,
    },
}

impl FileStamp {
    pub(crate) fn absent() -> Self {
        Self(Basis::Absent)
    }

    pub(crate) fn present(inode: Option<u64>, len: u64, modified: SystemTime) -> Self {
        Self(Basis::Present {
            inode,
            len,
            modified,
        })
    }

    fn of_metadata(meta: &std::fs::Metadata) -> std::io::Result<Self> {
        Ok(Self::present(inode_of(meta), meta.len(), meta.modified()?))
    }

    /// The inode of the file that was read, where the platform has one.
    pub(crate) fn inode(&self) -> Option<u64> {
        match self.0 {
            Basis::Absent => None,
            Basis::Present { inode, .. } => inode,
        }
    }

    /// The stamp of whatever `path` is now.
    fn current_blocking(path: &Path) -> std::io::Result<Self> {
        match std::fs::metadata(path) {
            Ok(meta) => Self::of_metadata(&meta),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::absent()),
            Err(e) => Err(e),
        }
    }
}

fn inode_of(meta: &std::fs::Metadata) -> Option<u64> {
    #[cfg(unix)]
    return Some(std::os::unix::fs::MetadataExt::ino(meta));
    #[cfg(not(unix))]
    return None;
}

/// A file's text and the stamp of the file it came from. `content` is `None`
/// exactly when the file was absent.
#[derive(Debug, Clone)]
pub struct StampedRead {
    pub content: Option<String>,
    pub stamp: FileStamp,
}

/// Outcome of [`FileSystem::write_if_unchanged`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum WriteBack {
    Written,
    /// The file no longer matched the stamp; nothing was written.
    Changed,
}

/// What [`FileSystem::read_exchange_slot`] found.
#[derive(Debug, Clone)]
pub struct SlotText {
    pub text: String,
    /// Whether it is the file that the exchange took off the page, not a save
    /// by rename or a file of another program.
    pub is_recorded: bool,
}

/// What the caller of [`FileSystem::write_swapping`] knows to be at
/// [`swap_temp_path`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotBefore {
    /// Nothing. A file that is there after all stays, and nothing is written:
    /// the error has `ErrorKind::AlreadyExists`.
    Empty,
    /// The save that this exchange puts back.
    Save,
}

/// "Where the bytes live" — see ADR 0011.
///
/// `write` is whole-buffer by design: there is no streaming / file-handle
/// API, so the end of a `write` call is the close boundary an in-memory
/// adapter can hook change notifications onto (no partial-write window).
#[async_trait]
pub trait FileSystem: Send + Sync {
    async fn read_to_string(&self, path: &Path) -> std::io::Result<String>;
    async fn read(&self, path: &Path) -> std::io::Result<Vec<u8>>;
    /// The lines of `path` before the first line `stop` accepts, each with its
    /// line ending. Reads no further than that line, so a caller that needs
    /// only a file's header does not pay for its body.
    async fn read_lines_until(
        &self,
        path: &Path,
        stop: for<'s> fn(&'s str) -> bool,
    ) -> std::io::Result<String> {
        let content = self.read_to_string(path).await?;
        Ok(lines_before(content.split_inclusive('\n'), stop))
    }
    /// Read `path` as text together with the [`FileStamp`] of the file the
    /// text came from. An absent file is not an error.
    async fn read_stamped(&self, path: &Path) -> std::io::Result<StampedRead>;
    /// [`FileSystem::write`] that writes only while `path` still matches
    /// `expected`: the target is re-checked after the new bytes are staged,
    /// immediately before they replace it. A user edit or delete that lands
    /// between the read and the write is therefore never overwritten or
    /// recreated, except inside the window between that check and the rename.
    ///
    /// Every write-back of a file Holon read goes through here.
    async fn write_if_unchanged(
        &self,
        path: &Path,
        expected: &FileStamp,
        contents: &[u8],
    ) -> std::io::Result<WriteBack>;
    /// Put `contents` at `path` in ONE atomic exchange and give the text the
    /// file held at that instant: a save that lands at any moment before the
    /// exchange comes back here, never written over. `None`: the file is
    /// absent and nothing was written.
    ///
    /// The returned text stays at [`swap_temp_path`] until the caller removes
    /// it, so a crash before the caller acts on it loses no save. `slot` says
    /// what the caller knows to be there now: no file that it does not know of
    /// is replaced, and a save stays there when the exchange fails.
    ///
    /// The text comes only from the file the exchange took off `path`, or from
    /// a file with one name. Any other file there is an error
    /// ([`is_slot_refused`]): `path` holds `contents`, and the file stays.
    ///
    /// Errs with `ErrorKind::Unsupported` where the OS or the file system has
    /// no exchange; the caller then does not write the file at all.
    async fn write_swapping(
        &self,
        path: &Path,
        _: &[u8],
        _: SlotBefore,
    ) -> std::io::Result<Option<String>> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!(
                "this file system adapter has no atomic exchange for {}",
                path.display()
            ),
        ))
    }
    /// Put `contents` at `path`, where no file was, in ONE atomic step that
    /// never replaces a file: errs with `ErrorKind::AlreadyExists` when a file
    /// appeared there meanwhile, and writes nothing.
    ///
    /// Errs with `ErrorKind::Unsupported` where the OS or the file system has
    /// no such step.
    async fn write_new(&self, path: &Path, _: &[u8]) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!(
                "this file system adapter has no atomic create for {}",
                path.display()
            ),
        ))
    }
    /// Replace `path`'s contents ATOMICALLY: a reader (our own ingest
    /// included) sees either the complete previous file or the complete new
    /// one, never an interior — ADR 0030 D3.1, whose motivation is that a torn
    /// org mirror is re-ingestable as authority corruption. Adapters implement
    /// this by writing a sibling temp and renaming over the target
    /// ([`write_atomic_blocking`]); an in-place write is a contract violation.
    async fn write(&self, path: &Path, contents: &[u8]) -> std::io::Result<()>;
    /// Remove a file. Errors if absent (like `std::fs::remove_file`). Adapters
    /// with a change-notification surface emit a `Remove` event, mirroring what
    /// the real `notify` watcher delivers for an on-disk deletion.
    async fn remove(&self, path: &Path) -> std::io::Result<()>;
    /// Atomically move `from` to `to`. Adapters with a change-notification
    /// surface emit ONE `Rename { from }` event on `to` — the atomic port that
    /// lets a consumer re-home a document without a delete-then-create window.
    ///
    /// The default is a non-atomic read→write→remove (kept so
    /// minimal test doubles need not implement it); the real and in-memory
    /// adapters override it with a genuine atomic move + paired event.
    async fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        let bytes = self.read(from).await?;
        self.write(to, &bytes).await?;
        self.remove(from).await
    }
    async fn create_dir_all(&self, path: &Path) -> std::io::Result<()>;
    /// What `path` is, a link not followed; `None` when nothing is there.
    fn entry_at(&self, path: &Path) -> std::io::Result<Option<EntryKind>>;
    /// The paths of the entries of the folder `dir`, in no order.
    fn list_dir(&self, dir: &Path) -> std::io::Result<Vec<PathBuf>>;
    /// The text of the file Holon left at `path`, `None` when nothing is
    /// there; see [`read_own_file_blocking`].
    async fn read_own_file(&self, path: &Path) -> std::io::Result<Option<String>>;
    /// The text a [`write_swapping`](Self::write_swapping) of `page` left at
    /// [`swap_temp_path`], `None` when nothing is there. Read as
    /// [`read_own_file`](Self::read_own_file) reads, but a file with a second
    /// name is read too when its inode is `recorded`, that of the page before
    /// the exchange: the page of a user may have a second name.
    async fn read_exchange_slot(
        &self,
        page: &Path,
        recorded: Option<u64>,
    ) -> std::io::Result<Option<SlotText>>;
    /// Make the one folder `path` in a parent that exists. Anything already
    /// at `path`, a link too, is an `AlreadyExists` error and is not followed.
    fn create_dir(&self, path: &Path) -> std::io::Result<()>;
    /// Recursive walk respecting `.gitignore`, skipping hidden entries
    /// (`.git`, `.jj`, …). A missing `root` yields empty entries, not an
    /// error (matches the historical `scan_directory` contract).
    async fn scan_directory(&self, root: &Path) -> std::io::Result<ScannedEntries>;
    async fn metadata(&self, path: &Path) -> std::io::Result<FileMeta>;
    fn exists(&self, path: &Path) -> bool;
    /// Resolve symlinks / normalise. Errors on non-existent paths exactly
    /// like `std::fs::canonicalize` — callers rely on that error to resolve
    /// not-yet-created files via their nearest existing parent.
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf>;
}

/// Production adapter: thin passthrough to `tokio::fs` / `std::fs`.
pub struct RealFileSystem;

/// Name the path in an io error.
///
/// A bare `No such file or directory (os error 2)` travelling up through an
/// operation dispatch says nothing about WHICH file was missing, and the
/// operation error that wraps it can only add the operation and the entity —
/// it never knew the path. Naming it here, at the syscall, is the only place
/// the information exists. Also says whether the parent directory is there,
/// which separates "the vault went away" from "this document's folder was
/// never created".
fn lines_before<'a>(lines: impl Iterator<Item = &'a str>, stop: fn(&str) -> bool) -> String {
    lines.take_while(|line| !stop(line)).collect()
}

fn read_lines_until_blocking(path: &Path, stop: fn(&str) -> bool) -> std::io::Result<String> {
    use std::io::BufRead;
    let mut reader = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut out = String::new();
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? > 0 {
        let text = std::str::from_utf8(&line)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if stop(text) {
            break;
        }
        out.push_str(text);
        line.clear();
    }
    Ok(out)
}

fn at_path(op: &str, path: &Path, e: std::io::Error) -> std::io::Error {
    let parent = path.parent();
    std::io::Error::new(
        e.kind(),
        format!(
            "{e} while {op} {} (parent {}: {})",
            path.display(),
            parent.map_or_else(|| "<none>".to_string(), |p| p.display().to_string()),
            match parent {
                Some(p) if p.is_dir() => "exists",
                Some(_) => "MISSING",
                None => "n/a",
            }
        ),
    )
}

#[async_trait]
impl FileSystem for RealFileSystem {
    async fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
        tokio::fs::read_to_string(path)
            .await
            .map_err(|e| at_path("reading", path, e))
    }

    async fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        tokio::fs::read(path)
            .await
            .map_err(|e| at_path("reading", path, e))
    }

    async fn read_lines_until(
        &self,
        path: &Path,
        stop: for<'s> fn(&'s str) -> bool,
    ) -> std::io::Result<String> {
        let owned = path.to_path_buf();
        tokio::task::spawn_blocking(move || read_lines_until_blocking(&owned, stop))
            .await
            .map_err(|e| std::io::Error::other(format!("read join error: {e}")))?
            .map_err(|e| at_path("reading", path, e))
    }

    async fn read_stamped(&self, path: &Path) -> std::io::Result<StampedRead> {
        let owned = path.to_path_buf();
        tokio::task::spawn_blocking(move || read_stamped_blocking(&owned))
            .await
            .map_err(|e| std::io::Error::other(format!("read join error: {e}")))?
            .map_err(|e| at_path("reading", path, e))
    }

    async fn write_if_unchanged(
        &self,
        path: &Path,
        expected: &FileStamp,
        contents: &[u8],
    ) -> std::io::Result<WriteBack> {
        let path = path.to_path_buf();
        let expected = expected.clone();
        let contents = contents.to_vec();
        tokio::task::spawn_blocking(move || {
            replace_via_temp(&path, &contents, Barrier::None, Some(&expected))
        })
        .await
        .map_err(|e| std::io::Error::other(format!("write join error: {e}")))?
    }

    async fn write_swapping(
        &self,
        path: &Path,
        contents: &[u8],
        slot: SlotBefore,
    ) -> std::io::Result<Option<String>> {
        let path = path.to_path_buf();
        let contents = contents.to_vec();
        tokio::task::spawn_blocking(move || swap_via_temp(&path, &contents, slot))
            .await
            .map_err(|e| std::io::Error::other(format!("write join error: {e}")))?
    }

    async fn write_new(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        let path = path.to_path_buf();
        let contents = contents.to_vec();
        tokio::task::spawn_blocking(move || create_via_temp(&path, &contents))
            .await
            .map_err(|e| std::io::Error::other(format!("write join error: {e}")))?
    }

    async fn write(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        let path = path.to_path_buf();
        let contents = contents.to_vec();
        tokio::task::spawn_blocking(move || write_atomic_blocking(&path, &contents))
            .await
            .map_err(|e| std::io::Error::other(format!("write join error: {e}")))?
    }

    async fn remove(&self, path: &Path) -> std::io::Result<()> {
        tokio::fs::remove_file(path)
            .await
            .map_err(|e| std::io::Error::new(e.kind(), format!("remove {}: {e}", path.display())))
    }

    async fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        tokio::fs::rename(from, to).await.map_err(|e| {
            std::io::Error::new(
                e.kind(),
                format!("rename {} -> {}: {e}", from.display(), to.display()),
            )
        })
    }

    async fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        tokio::fs::create_dir_all(path).await
    }

    async fn scan_directory(&self, root: &Path) -> std::io::Result<ScannedEntries> {
        let root = root.to_path_buf();
        // `ignore::WalkBuilder` is blocking (gitignore regex DFAs + readdir).
        tokio::task::spawn_blocking(move || walk_directory(&root))
            .await
            .map_err(|e| std::io::Error::other(format!("scan_directory join error: {e}")))
    }

    async fn metadata(&self, path: &Path) -> std::io::Result<FileMeta> {
        let meta = tokio::fs::metadata(path).await?;
        Ok(FileMeta {
            modified: meta.modified()?,
            len: meta.len(),
        })
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn create_dir(&self, path: &Path) -> std::io::Result<()> {
        std::fs::create_dir(path)
    }

    async fn read_own_file(&self, path: &Path) -> std::io::Result<Option<String>> {
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || read_own_file_blocking(&path))
            .await
            .map_err(|e| std::io::Error::other(format!("read join error: {e}")))?
    }

    async fn read_exchange_slot(
        &self,
        page: &Path,
        recorded: Option<u64>,
    ) -> std::io::Result<Option<SlotText>> {
        let slot = swap_temp_path(page)?;
        tokio::task::spawn_blocking(move || {
            let mut is_recorded = false;
            let text = read_entry(&slot, |meta| {
                is_recorded = recorded.is_some() && inode_of(meta) == recorded;
                is_recorded
            })?;
            Ok(text.map(|text| SlotText { text, is_recorded }))
        })
        .await
        .map_err(|e| std::io::Error::other(format!("read join error: {e}")))?
    }

    fn entry_at(&self, path: &Path) -> std::io::Result<Option<EntryKind>> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => Ok(Some(EntryKind::of(meta.file_type()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(at_path("looking at", path, e)),
        }
    }

    fn list_dir(&self, dir: &Path) -> std::io::Result<Vec<PathBuf>> {
        std::fs::read_dir(dir)?.map(|e| Ok(e?.path())).collect()
    }

    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        std::fs::canonicalize(path)
    }
}

/// Whether the file system at the folder of `path` takes a name as long as that
/// of `path`. Linux file systems count 255 bytes, APFS 255 UTF-16 units, and a
/// disk of the one kind can be mounted on the other host, so between the two
/// counts the folder itself is asked.
fn takes_name_of(path: &Path) -> bool {
    const LIMIT: usize = 255;
    let name = path.file_name().expect("a temp path has a file name");
    name.len() <= LIMIT
        || name.to_string_lossy().encode_utf16().count() <= LIMIT
            && path.parent().is_some_and(Path::is_dir)
            && !std::fs::symlink_metadata(path)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::InvalidFilename)
}

/// Marks a name as the temp half of an in-flight atomic replacement. The ONE
/// place the convention is written down: [`atomic_temp_path`] builds with it,
/// [`carried_name`] reads it back.
const ATOMIC_TEMP_INFIX: &str = ".holon-tmp-";

/// Sibling temp path for an atomic replacement of `path`.
///
/// Invisible to ingest on two independent counts: it is dot-prefixed (the
/// gitignore-aware walk runs with `hidden(true)`, so [`walk_directory`] never
/// yields it) and its extension is not `.org` (every org-relevance filter —
/// `file_watcher::scan_directory`, `is_org_relevant`, the rename pairing's
/// `is_org_ext` — tests the extension). Same directory as the target so the
/// rename stays within one filesystem. The number is a keyed hash of a
/// counter, so another device that writes the vault cannot name it ahead.
pub fn atomic_temp_path(path: &Path) -> std::io::Result<PathBuf> {
    use std::hash::BuildHasher;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static KEY: std::sync::OnceLock<std::hash::RandomState> = std::sync::OnceLock::new();
    let unique = KEY
        .get_or_init(std::hash::RandomState::new)
        .hash_one(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    temp_path(path, &format!("{}-{unique}", std::process::id()))
}

/// The temp path of the exchange that writes `path`. One per file, so the boot
/// finds what a crash left there: the controller writes a file once at a
/// time. Its pid field is 0, which no user process has. Anyone may put a file
/// there, so it is read only with [`FileSystem::read_exchange_slot`].
pub fn swap_temp_path(path: &Path) -> std::io::Result<PathBuf> {
    temp_path(path, "0-0")
}

/// The temp path beside `path` that carries its name, or [`hashed_name`] when
/// the whole would be too long for a file name. [`name_key`] decides that, so
/// all spellings of one file agree.
fn temp_path(path: &Path, unique: &str) -> std::io::Result<PathBuf> {
    let name = path.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("write target has no file name: {}", path.display()),
        )
    })?;
    let carrying = |carried: &std::ffi::OsStr| {
        let mut temp = std::ffi::OsString::from(".");
        temp.push(carried);
        temp.push(format!("{ATOMIC_TEMP_INFIX}{unique}"));
        path.with_file_name(temp)
    };
    let shared = carrying(&name_key(name));
    if !takes_name_of(&shared) {
        return Ok(carrying(hashed_name(name).as_ref()));
    }
    let full = carrying(name);
    // A few rare letters (U+2F804) are longer than their key.
    Ok(if takes_name_of(&full) { full } else { shared })
}

/// Whether the file systems of this host name one file by all spellings of a
/// name that differ in letter case and Unicode normalization.
const ONE_FILE_BY_ALL_SPELLINGS: bool = cfg!(any(target_vendor = "apple", windows));

/// Stands for a file name that is too long to be carried. No page file has
/// such a name, as it has no extension.
fn hashed_name(name: &std::ffi::OsStr) -> String {
    use sha2::Digest;
    format!(
        "~{}",
        hex::encode(sha2::Sha256::digest(name_key(name).as_encoded_bytes()))
    )
}

/// What the names that reach one file share: the start may read a page's name
/// in another spelling than the write used.
fn name_key(name: &std::ffi::OsStr) -> std::ffi::OsString {
    match ONE_FILE_BY_ALL_SPELLINGS {
        true => holon_api::caseless_fold(&name.to_string_lossy()).into(),
        false => name.to_owned(),
    }
}

/// The part of the name of `temp` that stands for its target, or `None` when
/// `temp` is not the temp half of one of our atomic replacements.
fn carried_name(temp: &Path) -> Option<&str> {
    let name = temp.file_name()?.to_str()?;
    let stem = name.strip_prefix('.')?;
    let (carried, unique) = stem.rsplit_once(ATOMIC_TEMP_INFIX)?;
    let (pid, counter) = unique.split_once('-')?;
    let minted = !carried.is_empty()
        && !pid.is_empty()
        && !counter.is_empty()
        && pid.bytes().all(|b| b.is_ascii_digit())
        && counter.bytes().all(|b| b.is_ascii_digit());
    minted.then_some(carried)
}

/// Whether `temp` is the temp half of one of our atomic replacements.
///
/// The filesystem watcher needs this: our replacement reaches it as a rename,
/// and without recognizing the source half it reads the write as a document
/// being re-homed (see `RenamePairing`).
pub fn is_atomic_temp(temp: &Path) -> bool {
    carried_name(temp).is_some()
}

/// Whether `temp` is the temp half of an atomic replacement of `target`.
pub fn is_atomic_temp_of(temp: &Path, target: &Path) -> bool {
    let (Some(carried), Some(name)) = (carried_name(temp), target.file_name()) else {
        return false;
    };
    temp.parent() == target.parent()
        && (name_key(carried.as_ref()) == name_key(name) || carried == hashed_name(name))
}

/// The target whose name `temp` carries in full, or `None` when `temp` is no
/// temp half of ours or its target's name was too long to carry; ask
/// [`is_atomic_temp_of`] about a known target.
pub fn atomic_temp_target(temp: &Path) -> Option<PathBuf> {
    let carried = carried_name(temp)?;
    let is_hash = carried
        .strip_prefix('~')
        .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()));
    (!is_hash).then(|| temp.with_file_name(carried))
}

/// A file-replacement step that bears on durability, as seen by
/// [`DurabilityRecorder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DurabilityEvent {
    /// The file's bytes reached the device (`sync_all`).
    FileSynced(PathBuf),
    /// A temp file was renamed over this path.
    Replaced(PathBuf),
    /// The directory entry changes in this directory reached the device.
    DirSynced(PathBuf),
}

thread_local! {
    static RECORDED: std::cell::RefCell<Option<Vec<DurabilityEvent>>> =
        const { std::cell::RefCell::new(None) };
}

fn record_durability_event(event: DurabilityEvent) {
    RECORDED.with(|recorded| {
        if let Some(events) = recorded.borrow_mut().as_mut() {
            events.push(event);
        }
    });
}

/// Records the durability steps this thread's file writes take until
/// [`DurabilityRecorder::finish`].
pub struct DurabilityRecorder(());

impl DurabilityRecorder {
    pub fn start() -> Self {
        RECORDED.with(|recorded| {
            let previous = recorded.borrow_mut().replace(Vec::new());
            assert!(
                previous.is_none(),
                "a DurabilityRecorder is already recording on this thread"
            );
        });
        Self(())
    }

    pub fn finish(self) -> Vec<DurabilityEvent> {
        RECORDED
            .with(|recorded| recorded.borrow_mut().take())
            .expect("the recorder started on this thread")
    }
}

/// Write `contents` to a sibling temp and rename it over `path` — the atomic
/// replacement [`FileSystem::write`] promises (ADR 0030 D3.1).
///
/// No `fsync` before the rename: on macOS a durable barrier means
/// `F_FULLFSYNC` (a full device flush, tens of ms) on every write-back, and
/// what it would buy — the newest bytes surviving a power loss — is not owed
/// for a mirror that is re-derivable from the authority. Rename ordering alone
/// delivers what IS owed: no reader ever sees an interior. A file that IS the
/// authority uses [`write_durable_blocking`].
///
/// A symlink at `path` is REPLACED, not followed, so the bytes land exactly
/// where the caller's containment proof says they do.
pub fn write_atomic_blocking(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let written = replace_via_temp(path, contents, Barrier::None, None)?;
    assert_eq!(written, WriteBack::Written, "an unconditional write writes");
    Ok(())
}

/// [`write_atomic_blocking`] that also survives a power loss once it returns:
/// the temp's bytes reach the device before the rename, and the rename
/// reaches it before this returns.
pub fn write_durable_blocking(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let written = replace_via_temp(path, contents, Barrier::Durable, None)?;
    assert_eq!(written, WriteBack::Written, "an unconditional write writes");
    Ok(())
}

/// The stamp comes from the open handle, so it describes the file the text
/// was read from even when the path is replaced during the read.
fn read_stamped_blocking(path: &Path) -> std::io::Result<StampedRead> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(StampedRead {
                content: None,
                stamp: FileStamp::absent(),
            });
        }
        Err(e) => return Err(e),
    };
    let stamp = FileStamp::of_metadata(&file.metadata()?)?;
    let mut content = String::new();
    std::io::Read::read_to_string(&mut file, &mut content)?;
    Ok(StampedRead {
        content: Some(content),
        stamp,
    })
}

/// Make `file`'s data, open at `path`, survive a power loss.
pub fn sync_data_blocking(file: &std::fs::File, path: &Path) -> std::io::Result<()> {
    file.sync_data()?;
    record_durability_event(DurabilityEvent::FileSynced(path.to_path_buf()));
    Ok(())
}

/// Make the directory entries created or renamed in `dir` survive a power
/// loss.
pub fn sync_dir_blocking(dir: &Path) -> std::io::Result<()> {
    std::fs::File::open(dir)?.sync_all()?;
    record_durability_event(DurabilityEvent::DirSynced(dir.to_path_buf()));
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Barrier {
    None,
    Durable,
}

fn replace_via_temp(
    path: &Path,
    contents: &[u8],
    barrier: Barrier,
    expected: Option<&FileStamp>,
) -> std::io::Result<WriteBack> {
    let (temp, file) = create_staged(path).map_err(|e| at_path("atomically writing", path, e))?;
    let replace = |mut file: std::fs::File| -> std::io::Result<WriteBack> {
        std::io::Write::write_all(&mut file, contents)?;
        // A replacement must not silently reset a file's mode; the target's
        // permissions are the user's, not ours.
        if let Ok(meta) = std::fs::metadata(path) {
            file.set_permissions(meta.permissions())?;
        }
        if barrier == Barrier::Durable {
            file.sync_all()?;
            record_durability_event(DurabilityEvent::FileSynced(temp.clone()));
        }
        drop(file);
        if let Some(expected) = expected {
            if FileStamp::current_blocking(path)? != *expected {
                std::fs::remove_file(&temp)?;
                return Ok(WriteBack::Changed);
            }
        }
        std::fs::rename(&temp, path)?;
        record_durability_event(DurabilityEvent::Replaced(path.to_path_buf()));
        if barrier == Barrier::Durable {
            let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
            sync_dir_blocking(parent.unwrap_or(Path::new(".")))?;
        }
        Ok(WriteBack::Written)
    };
    replace(file)
        .map_err(|e| drop_staged(&temp, e))
        // A bare `No such file or directory (os error 2)` names neither the
        // file nor the missing parent, so a write-back failure reaches the
        // caller — and the operation error a user or a gate sees — with no way
        // to tell WHICH path was absent. Say which, and whether the parent
        // exists: that distinguishes "the vault directory went away" from "the
        // document's folder was never created".
        .map_err(|e| at_path("atomically writing", path, e))
}

/// [`FileSystem::write_swapping`] on the real file system. Once the exchange
/// happened the temp path holds the user's text, which stays there for the
/// caller. A swap back replaces the save at the temp path in one rename, and a
/// failed exchange keeps it.
///
/// `page` stays open to the end, so no new file can get its inode; it only
/// names the file. The text comes from the temp path, as a save in place may
/// land up to the exchange.
fn swap_via_temp(
    path: &Path,
    contents: &[u8],
    slot: SlotBefore,
) -> std::io::Result<Option<String>> {
    let temp = swap_temp_path(path)?;
    let page = open_entry(path)?;
    if let Opened::Other(found @ (EntryKind::Folder | EntryKind::Special)) = page {
        return Err(std::io::Error::other(format!(
            "Holon did not write {}: it is no file but a {found:?}",
            path.display()
        )));
    }
    let (staged, file) =
        create_staged(path).map_err(|e| at_path("staging the exchange for", path, e))?;
    let stage = |mut file: std::fs::File| -> std::io::Result<()> {
        std::io::Write::write_all(&mut file, contents)?;
        if let Ok(meta) = std::fs::metadata(path) {
            file.set_permissions(meta.permissions())?;
        }
        drop(file);
        match slot {
            SlotBefore::Save => std::fs::rename(&staged, &temp),
            SlotBefore::Empty => rename2(&staged, &temp, Rename::NoReplace)
                .map_err(|e| at_path("putting the text to write at", &temp, e)),
        }
    };
    stage(file).map_err(|e| drop_staged(&staged, at_path("staging the exchange for", path, e)))?;
    #[cfg(feature = "crash-injection")]
    crate::crash_injection::exchange_reached(
        crate::crash_injection::ExchangeMoment::BeforeTheExchange,
        path,
    );
    let exchanged = rename2(&temp, path, Rename::Exchange)
        .map_err(|e| refused_or_at(e, "an atomic exchange", "atomically exchanging", path));
    if let Err(e) = exchanged {
        let e = match slot {
            SlotBefore::Save => std::io::Error::new(
                e.kind(),
                format!(
                    "{e}; the text Holon was putting back stays at {}",
                    temp.display()
                ),
            ),
            // The temp file holds only our own render.
            SlotBefore::Empty => drop_staged(&temp, e),
        };
        return match e.kind() {
            std::io::ErrorKind::NotFound if !path.exists() => Ok(None),
            _ => Err(e),
        };
    }
    record_durability_event(DurabilityEvent::Replaced(path.to_path_buf()));
    #[cfg(feature = "crash-injection")]
    crate::crash_injection::exchange_reached(
        crate::crash_injection::ExchangeMoment::BeforeTheRead,
        path,
    );
    let swapped_out = match &page {
        // shortcut: a page that is a link is read through it, until a shared
        // page must be a real file.
        Opened::Other(_) => std::fs::read_to_string(&temp).map(Some),
        Opened::File(_, page) => read_entry(&temp, |slot| is_same_file(page, slot)),
        Opened::Nothing => read_entry(&temp, |_| false),
    };
    let refused = |why: std::io::Error| {
        std::io::Error::other(SlotRefused {
            page: path.to_path_buf(),
            slot: temp.clone(),
            why,
        })
    };
    match swapped_out {
        Ok(Some(text)) => Ok(Some(text)),
        Ok(None) => Err(refused(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "nothing is there",
        ))),
        Err(e) => Err(refused(e)),
    }
}

/// The exchange put Holon's text at `page`, and Holon takes no text from what
/// is at `slot` now.
#[derive(Debug)]
struct SlotRefused {
    page: PathBuf,
    slot: PathBuf,
    why: std::io::Error,
}

impl std::fmt::Display for SlotRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} was replaced, and the text it held is kept at {}, which Holon cannot read: {}",
            self.page.display(),
            self.slot.display(),
            self.why
        )
    }
}

impl std::error::Error for SlotRefused {}

/// Whether `e` is of a [`FileSystem::write_swapping`] that put its text at the
/// path and then could not take the old text from the temp path.
pub fn is_slot_refused(e: &std::io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<SlotRefused>())
}

/// [`FileSystem::write_new`] on the real file system.
fn create_via_temp(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let (temp, mut file) =
        create_staged(path).map_err(|e| at_path("staging the new file", path, e))?;
    std::io::Write::write_all(&mut file, contents)
        .map_err(|e| at_path("staging the new file", path, e))
        .map(|()| drop(file))
        .and_then(|()| match rename2(&temp, path, Rename::NoReplace) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!(
                    "a file appeared at {} while Holon created it: {e}",
                    path.display()
                ),
            )),
            Err(e) => Err(refused_or_at(
                e,
                "an atomic create",
                "atomically creating",
                path,
            )),
            Ok(()) => Ok(()),
        })
        .map_err(|e| drop_staged(&temp, e))?;
    record_durability_event(DurabilityEvent::Replaced(path.to_path_buf()));
    Ok(())
}

/// A new file at an [`atomic_temp_path`] of `path`, made only where nothing
/// is, so a name another device took is passed over and never written
/// through.
fn create_staged(path: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    const TRIES: usize = 8;
    for _ in 0..TRIES {
        let temp = atomic_temp_path(path)?;
        #[cfg(feature = "crash-injection")]
        crate::crash_injection::staging_name(&temp);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(file) => return Ok((temp, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!(
            "{TRIES} staging names beside {} were taken by files Holon did not make",
            path.display()
        ),
    ))
}

/// What [`open_entry`] found.
enum Opened {
    Nothing,
    File(std::fs::File, std::fs::Metadata),
    Other(EntryKind),
}

/// Open what is at `path`, following no link and waiting on no FIFO.
fn open_entry(path: &Path) -> std::io::Result<Opened> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(
        &mut options,
        0x0020_0000, // FILE_FLAG_OPEN_REPARSE_POINT
    );
    let file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Opened::Nothing),
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Ok(Opened::Other(EntryKind::Link));
        }
        Err(e) => return Err(at_path("opening", path, e)),
    };
    let meta = file
        .metadata()
        .map_err(|e| at_path("looking at", path, e))?;
    Ok(match EntryKind::of(meta.file_type()) {
        EntryKind::File => Opened::File(file, meta),
        found => Opened::Other(found),
    })
}

/// The text of the file Holon left at `path`, `None` when nothing is there:
/// [`read_entry`] with no other file that may have a second name.
pub fn read_own_file_blocking(path: &Path) -> std::io::Result<Option<String>> {
    read_entry(path, |_| false)
}

/// The text of the file at `path`, `None` when nothing is there. What
/// [`open_entry`] opened is read only when it is a regular file that has no
/// second name or is `known`, else the error names `path`. The check is on
/// the opened file, as a check by path before the read would race.
fn read_entry(
    path: &Path,
    known: impl FnOnce(&std::fs::Metadata) -> bool,
) -> std::io::Result<Option<String>> {
    let (mut file, meta) = match open_entry(path)? {
        Opened::Nothing => return Ok(None),
        Opened::File(file, meta) => (file, meta),
        Opened::Other(found) => {
            return Err(crate::state_dir::not_real(path, found, EntryKind::File));
        }
    };
    if !known(&meta) && has_second_name(&meta) {
        return Err(crate::state_dir::not_real(
            path,
            EntryKind::HardLink,
            EntryKind::File,
        ));
    }
    let mut text = String::new();
    std::io::Read::read_to_string(&mut file, &mut text).map_err(|e| at_path("reading", path, e))?;
    Ok(Some(text))
}

#[cfg(unix)]
fn has_second_name(meta: &std::fs::Metadata) -> bool {
    std::os::unix::fs::MetadataExt::nlink(meta) != 1
}
#[cfg(not(unix))]
fn has_second_name(_: &std::fs::Metadata) -> bool {
    false
}

#[cfg(unix)]
fn is_same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}
#[cfg(not(unix))]
fn is_same_file(_: &std::fs::Metadata, _: &std::fs::Metadata) -> bool {
    false
}

/// `e` of a failed write, with the removal of its staged temp file: the temp
/// holds only Holon's own bytes, and a removal that fails is named in `e`.
fn drop_staged(temp: &Path, e: std::io::Error) -> std::io::Error {
    match std::fs::remove_file(temp) {
        Err(rm) if rm.kind() != std::io::ErrorKind::NotFound => std::io::Error::new(
            e.kind(),
            format!(
                "{e}; and the temp file {} was not removed: {rm}",
                temp.display()
            ),
        ),
        _ => e,
    }
}

/// A refusal of `step` by the OS or the file system becomes
/// `ErrorKind::Unsupported`; any other error names `path`.
fn refused_or_at(e: std::io::Error, step: &str, op: &str, path: &Path) -> std::io::Error {
    match e.kind() == std::io::ErrorKind::Unsupported
        || e.raw_os_error()
            .is_some_and(|n| RENAME2_REFUSED.contains(&n))
    {
        true => std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!("the file system refuses {step} for {}: {e}", path.display()),
        ),
        false => at_path(op, path, e),
    }
}

#[derive(Clone, Copy)]
enum Rename {
    /// Both paths exist and trade places.
    Exchange,
    /// The target must not exist.
    NoReplace,
}

/// The errnos by which the OS or the file system refuses a [`Rename`]: EPERM,
/// EINVAL, ENOTSUP and ENOSYS.
#[cfg(target_os = "macos")]
const RENAME2_REFUSED: [i32; 4] = [1, 22, 45, 78];
/// EPERM, EINVAL, ENOSYS and EOPNOTSUPP.
#[cfg(any(target_os = "linux", target_os = "android"))]
const RENAME2_REFUSED: [i32; 4] = [1, 22, 38, 95];
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android")))]
const RENAME2_REFUSED: [i32; 0] = [];

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "android"))]
fn path_cstring(path: &Path) -> std::io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} holds a NUL byte: {e}", path.display()),
        )
    })
}

#[cfg(target_os = "macos")]
fn rename2(a: &Path, b: &Path, how: Rename) -> std::io::Result<()> {
    use std::ffi::c_char;
    use std::ffi::c_int;
    use std::ffi::c_uint;
    extern "C" {
        fn renamex_np(from: *const c_char, to: *const c_char, flags: c_uint) -> c_int;
    }
    let flags: c_uint = match how {
        Rename::Exchange => 0x2,
        Rename::NoReplace => 0x4,
    };
    let (a, b) = (path_cstring(a)?, path_cstring(b)?);
    // SAFETY: both pointers are NUL-terminated strings that outlive the call.
    match unsafe { renamex_np(a.as_ptr(), b.as_ptr(), flags) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

#[cfg(target_os = "linux")]
fn rename2(a: &Path, b: &Path, how: Rename) -> std::io::Result<()> {
    use std::ffi::c_char;
    use std::ffi::c_int;
    use std::ffi::c_uint;
    extern "C" {
        fn renameat2(
            olddirfd: c_int,
            oldpath: *const c_char,
            newdirfd: c_int,
            newpath: *const c_char,
            flags: c_uint,
        ) -> c_int;
    }
    const AT_FDCWD: c_int = -100;
    let flags: c_uint = match how {
        Rename::Exchange => 1 << 1,
        Rename::NoReplace => 1,
    };
    let (a, b) = (path_cstring(a)?, path_cstring(b)?);
    // SAFETY: both pointers are NUL-terminated strings that outlive the call.
    match unsafe { renameat2(AT_FDCWD, a.as_ptr(), AT_FDCWD, b.as_ptr(), flags) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// Bionic has a `renameat2` wrapper only from API level 30, so the raw
/// syscall: one binary for every Android version.
#[cfg(target_os = "android")]
fn rename2(a: &Path, b: &Path, how: Rename) -> std::io::Result<()> {
    use std::ffi::c_long;
    extern "C" {
        fn syscall(number: c_long, ...) -> c_long;
    }
    #[cfg(target_arch = "aarch64")]
    const SYS_RENAMEAT2: c_long = 276;
    #[cfg(target_arch = "x86_64")]
    const SYS_RENAMEAT2: c_long = 316;
    #[cfg(target_arch = "arm")]
    const SYS_RENAMEAT2: c_long = 382;
    #[cfg(target_arch = "x86")]
    const SYS_RENAMEAT2: c_long = 353;
    const AT_FDCWD: c_long = -100;
    let flags: c_long = match how {
        Rename::Exchange => 1 << 1,
        Rename::NoReplace => 1,
    };
    let (a, b) = (path_cstring(a)?, path_cstring(b)?);
    // SAFETY: both pointers are NUL-terminated strings that outlive the call.
    match unsafe {
        syscall(
            SYS_RENAMEAT2,
            AT_FDCWD,
            a.as_ptr(),
            AT_FDCWD,
            b.as_ptr(),
            flags,
        )
    } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android")))]
fn rename2(_: &Path, b: &Path, _: Rename) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        format!(
            "this OS has no atomic rename with flags for {}",
            b.display()
        ),
    ))
}

/// Synchronous gitignore-aware recursive walk — the single source of truth
/// for directory walking (moved here from `holon-orgmode::file_watcher`).
#[tracing::instrument(name = "scan_directory", fields(root = %root.display()))]
pub fn walk_directory(root: &Path) -> ScannedEntries {
    let mut files = Vec::new();

    if !root.exists() {
        return ScannedEntries { files };
    }

    for entry in ignore::WalkBuilder::new(root)
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .build()
        .flatten()
    {
        let path = entry.into_path();
        if path == root {
            continue;
        }
        if !path.is_dir() {
            files.push(path);
        }
    }

    ScannedEntries { files }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;

    /// ADR 0030 D3.1: a file mirror must never be observable between two
    /// authority commits. An in-place write mutates the SAME inode — every
    /// reader (including our own ingest) sees the interior of the write.
    /// Replacement makes the interior unreachable: the visible path holds the
    /// complete old bytes until the instant it holds the complete new ones.
    #[tokio::test]
    async fn write_replaces_the_target_instead_of_mutating_it_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let fs = RealFileSystem;
        let file = dir.path().join("page.org");
        fs.write(&file, b"* Old complete\n").await.unwrap();

        let before = std::fs::metadata(&file).unwrap().ino();
        // A reader that opened the file before the write is the observable
        // stand-in for "a crash left the interior visible": it keeps reading
        // the inode it opened.
        let held = std::fs::File::open(&file).unwrap();

        fs.write(&file, b"* New complete content\n").await.unwrap();

        let after = std::fs::metadata(&file).unwrap().ino();
        assert_ne!(
            before, after,
            "write mutated the visible inode in place — the tearing window ADR 0030 D3.1 forbids"
        );
        let mut old = String::new();
        {
            use std::io::Read;
            let mut held = held;
            held.read_to_string(&mut old).unwrap();
        }
        assert_eq!(
            old, "* Old complete\n",
            "an open reader saw the write's interior instead of the complete old file"
        );
        assert_eq!(
            fs.read_to_string(&file).await.unwrap(),
            "* New complete content\n"
        );
    }

    /// The same clause stated the way ingest experiences it: a reader polling
    /// the path while write-back runs only ever sees one whole version — never
    /// the truncate-and-refill interior of an in-place write.
    #[tokio::test]
    async fn concurrent_reader_never_observes_a_partial_file() {
        const LEN: usize = 512 * 1024;
        const ROUNDS: usize = 200;
        let dir = tempfile::tempdir().unwrap();
        let fs = RealFileSystem;
        let file = dir.path().join("big.org");
        let versions = [vec![b'a'; LEN], vec![b'b'; LEN]];
        fs.write(&file, &versions[0]).await.unwrap();

        let probe = file.clone();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader_done = done.clone();
        let reader = tokio::task::spawn_blocking(move || {
            let mut torn: Option<(usize, u8)> = None;
            let mut reads = 0usize;
            while !reader_done.load(std::sync::atomic::Ordering::Relaxed) && torn.is_none() {
                let Ok(bytes) = std::fs::read(&probe) else {
                    continue;
                };
                reads += 1;
                let whole = bytes.len() == LEN
                    && (bytes.iter().all(|b| *b == b'a') || bytes.iter().all(|b| *b == b'b'));
                if !whole {
                    torn = Some((bytes.len(), bytes.first().copied().unwrap_or(0)));
                }
            }
            (torn, reads)
        });

        for round in 0..ROUNDS {
            fs.write(&file, &versions[round % 2]).await.unwrap();
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        let (torn, reads) = reader.await.unwrap();
        assert!(reads > 0, "probe never read the file — test is vacuous");
        assert!(
            torn.is_none(),
            "a concurrent reader observed a partial file (len, first byte = {:?}) — write is not \
             atomic",
            torn.unwrap()
        );
    }

    /// The temp side of the replacement must be invisible to ingest. Both
    /// independent reasons are asserted: hidden (the walk skips it) and
    /// non-`.org` (every relevance filter tests the extension).
    #[test]
    fn atomic_temp_name_is_invisible_to_the_ingest_walk() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("Some Page.org");
        let temp = atomic_temp_path(&target).unwrap();

        assert_eq!(temp.parent(), target.parent());
        let name = temp.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with('.'), "temp name is not hidden: {name}");
        assert_ne!(
            temp.extension().and_then(|e| e.to_str()),
            Some("org"),
            "temp name still looks like an org file: {name}"
        );

        std::fs::write(&temp, b"* partial").unwrap();
        std::fs::write(&target, b"* whole").unwrap();
        let scanned = walk_directory(dir.path());
        assert_eq!(scanned.files, vec![target]);
    }

    /// The watcher recognizes our in-flight replacements by name, so the two
    /// halves of the convention must agree — the pairing reads back exactly
    /// what the writer minted.
    #[test]
    fn an_atomic_temp_name_reads_back_as_its_target() {
        for target in ["page.org", "Some Page.org", "a.b.c.org", "image.png"] {
            let target = Path::new("/vault/sub").join(target);
            let temp = atomic_temp_path(&target).unwrap();
            assert_eq!(atomic_temp_target(&temp).as_deref(), Some(target.as_path()));
        }
    }

    #[test]
    fn a_foreign_name_is_not_mistaken_for_an_atomic_temp() {
        for foreign in [
            "page.org",
            ".hidden.org",
            ".page.org.holon-tmp-",
            ".page.org.holon-tmp-abc-1",
            ".page.org.holon-tmp-12",
            ".holon-tmp-1-2",
        ] {
            let path = Path::new("/vault").join(foreign);
            assert_eq!(atomic_temp_target(&path), None, "{foreign}");
        }
    }

    /// The replacement lands where the caller's containment proof says it does:
    /// the link is replaced, and whatever it pointed at is untouched.
    #[test]
    fn a_symlink_target_is_replaced_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let far = dir.path().join("far.org");
        std::fs::write(&far, b"* far original\n").unwrap();
        let link = dir.path().join("link.org");
        std::os::unix::fs::symlink(&far, &link).unwrap();

        write_atomic_blocking(&link, b"* new\n").unwrap();

        assert!(!link.is_symlink(), "the link survived as a link");
        assert_eq!(std::fs::read(&link).unwrap(), b"* new\n");
        assert_eq!(std::fs::read(&far).unwrap(), b"* far original\n");
    }

    #[test]
    fn a_replacement_keeps_the_targets_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("private.org");
        std::fs::write(&file, b"* old\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();

        write_atomic_blocking(&file, b"* new\n").unwrap();

        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the replacement reset the file's mode");
    }

    #[test]
    fn atomic_temp_names_are_unique_per_call() {
        let target = Path::new("/vault/page.org");
        assert_ne!(
            atomic_temp_path(target).unwrap(),
            atomic_temp_path(target).unwrap()
        );
    }

    /// A failed replacement leaves the target on its previous complete bytes
    /// and drops the temp — the vault gains no debris from a failed write.
    #[test]
    fn a_failed_rename_leaves_the_target_and_no_debris() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("page.org");
        std::fs::write(&target, b"* Old complete\n").unwrap();
        // A non-empty directory at the target is a rename the kernel refuses
        // AFTER the temp is on disk.
        let blocked = dir.path().join("blocked.org");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::write(blocked.join("inner"), b"x").unwrap();

        let err = write_atomic_blocking(&blocked, b"* New\n").unwrap_err();
        assert!(blocked.is_dir(), "target replaced despite the error: {err}");
        assert_eq!(std::fs::read(&target).unwrap(), b"* Old complete\n");
        assert_eq!(walk_directory(dir.path()).files.len(), 2);
    }

    proptest::proptest! {
        /// The create of a file never replaces one: over an absent path it
        /// writes the bytes; over a present one it errs with AlreadyExists and
        /// keeps the file's bytes. Neither leaves a temp file.
        /// Gate: nextest (holon-filesystem lib).
        #[test]
        fn a_create_never_replaces_a_file(
            there in proptest::option::of(".{0,12}"),
            ours in ".{0,12}",
        ) {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("page.org");
            if let Some(there) = &there {
                std::fs::write(&target, there).unwrap();
            }
            let created = create_via_temp(&target, ours.as_bytes());
            let disk = std::fs::read_to_string(&target).unwrap();
            match &there {
                None => {
                    proptest::prop_assert!(created.is_ok(), "{created:?}");
                    proptest::prop_assert_eq!(&disk, &ours);
                }
                Some(there) => {
                    let kind = created.as_ref().map_err(std::io::Error::kind);
                    proptest::prop_assert_eq!(kind, Err(std::io::ErrorKind::AlreadyExists));
                    proptest::prop_assert_eq!(&disk, there);
                }
            }
            let left: Vec<_> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .filter(|n| n.to_string_lossy().contains(".holon-tmp-"))
                .collect();
            proptest::prop_assert!(left.is_empty(), "staged files left: {left:?}");
        }
    }

    proptest::proptest! {
        /// The exchange gives the text the file held and leaves it at the
        /// temp path for the caller; a swap back over that temp puts it back
        /// and leaves Holon's text there. An absent file is not created.
        /// Gate: nextest (holon-filesystem lib).
        #[test]
        fn an_exchange_leaves_the_swapped_out_text_at_the_temp_path(
            there in proptest::option::of(".{0,12}"),
            ours in ".{0,12}",
        ) {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("page.org");
            let temp = swap_temp_path(&target).unwrap();
            if let Some(there) = &there {
                std::fs::write(&target, there).unwrap();
            }
            let out = swap_via_temp(&target, ours.as_bytes(), SlotBefore::Empty).unwrap();
            proptest::prop_assert_eq!(&out, &there);
            let Some(there) = there else {
                proptest::prop_assert!(!target.exists() && !temp.exists());
                return Ok(());
            };
            proptest::prop_assert_eq!(std::fs::read_to_string(&target).unwrap(), ours.clone());
            proptest::prop_assert_eq!(std::fs::read_to_string(&temp).unwrap(), there.clone());
            let back = swap_via_temp(&target, there.as_bytes(), SlotBefore::Save).unwrap();
            proptest::prop_assert_eq!(back, Some(ours.clone()));
            proptest::prop_assert_eq!(std::fs::read_to_string(&target).unwrap(), there);
            proptest::prop_assert_eq!(std::fs::read_to_string(&temp).unwrap(), ours);
            proptest::prop_assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        }
    }

    #[tokio::test]
    async fn real_fs_roundtrip_and_scan() {
        let dir = tempfile::tempdir().unwrap();
        let fs = RealFileSystem;
        let file = dir.path().join("a.org");
        fs.write(&file, b"* Hello").await.unwrap();
        assert_eq!(fs.read_to_string(&file).await.unwrap(), "* Hello");
        assert!(fs.exists(&file));
        let meta = fs.metadata(&file).await.unwrap();
        assert_eq!(meta.len, 7);

        fs.write(&dir.path().join("b.txt"), b"x").await.unwrap();
        let scanned = fs.scan_directory(dir.path()).await.unwrap();
        assert_eq!(scanned.files.len(), 2);

        let missing = fs.scan_directory(&dir.path().join("nope")).await.unwrap();
        assert!(missing.files.is_empty());
    }

    /// What the user does between Holon's read and its write-back.
    fn interfere(path: &Path, how: &str) {
        match how {
            "untouched" => {}
            "edited in place" => std::fs::write(path, b"* User edit, longer\n").unwrap(),
            "replaced" => write_atomic_blocking(path, b"* Same len\n").unwrap(),
            "deleted" => std::fs::remove_file(path).unwrap(),
            "created" => std::fs::write(path, b"* User file\n").unwrap(),
            other => unreachable!("{other}"),
        }
    }

    #[tokio::test]
    async fn a_write_back_lands_only_on_the_file_it_read() {
        let fs = RealFileSystem;
        for (start, how, expected) in [
            (Some("* Same len\n"), "untouched", WriteBack::Written),
            (Some("* Same len\n"), "edited in place", WriteBack::Changed),
            (Some("* Same len\n"), "replaced", WriteBack::Changed),
            (Some("* Same len\n"), "deleted", WriteBack::Changed),
            (None, "untouched", WriteBack::Written),
            (None, "created", WriteBack::Changed),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("page.org");
            if let Some(start) = start {
                std::fs::write(&file, start).unwrap();
            }
            let read = fs.read_stamped(&file).await.unwrap();
            assert_eq!(read.content.as_deref(), start);
            interfere(&file, how);
            let before = std::fs::read(&file).ok(); // ALLOW(ok): a deleted file is None

            let outcome = fs
                .write_if_unchanged(&file, &read.stamp, b"* Holon\n")
                .await
                .unwrap();

            assert_eq!(outcome, expected, "file {how} after the read");
            let after = std::fs::read(&file).ok(); // ALLOW(ok): a deleted file is None
            match outcome {
                WriteBack::Written => assert_eq!(after.as_deref(), Some(&b"* Holon\n"[..])),
                WriteBack::Changed => assert_eq!(after, before, "a dropped write touched {how}"),
            }
            let debris: Vec<_> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .filter(|n| n != "page.org")
                .collect();
            assert!(debris.is_empty(), "temp left behind: {debris:?}");
        }
    }

    #[tokio::test]
    async fn the_header_read_stops_before_the_first_stop_line() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("page.org");
        let header = "#+ID: page\r\n:PROPERTIES:\n:END:\n";
        std::fs::write(&file, format!("{header}* Heading\nbody\n")).unwrap();
        let headline: fn(&str) -> bool = |line| line.starts_with("* ");

        assert_eq!(
            RealFileSystem
                .read_lines_until(&file, headline)
                .await
                .unwrap(),
            header
        );
        let whole = std::fs::read_to_string(&file).unwrap();
        assert_eq!(lines_before(whole.split_inclusive('\n'), headline), header);
        std::fs::write(&file, "#+ID: page").unwrap();
        assert_eq!(
            RealFileSystem
                .read_lines_until(&file, headline)
                .await
                .unwrap(),
            "#+ID: page"
        );
    }
}
