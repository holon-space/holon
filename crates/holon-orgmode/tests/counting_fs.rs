//! A [`FileSystem`] that counts every call of the port by kind, over the
//! in-memory file system.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use holon_filesystem::FileSystem;
use holon_filesystem::InMemoryFileSystem;
use holon_filesystem::fs_port::FileMeta;
use holon_filesystem::fs_port::FileStamp;
use holon_filesystem::fs_port::ScannedEntries;
use holon_filesystem::fs_port::SlotBefore;
use holon_filesystem::fs_port::SlotText;
use holon_filesystem::fs_port::StampedRead;
use holon_filesystem::fs_port::WriteBack;
use holon_filesystem::state_dir::EntryKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Stat,
    Read,
    Walk,
    /// The entries the walks returned: a walk is one call for any vault size.
    WalkedEntries,
    Write,
}

impl Kind {
    pub(crate) const ALL: [Kind; 5] = [
        Kind::Stat,
        Kind::Read,
        Kind::Walk,
        Kind::WalkedEntries,
        Kind::Write,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Kind::Stat => "stat",
            Kind::Read => "read",
            Kind::Walk => "walk",
            Kind::WalkedEntries => "walked entries",
            Kind::Write => "write",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Counts([u64; 5]);

impl Counts {
    pub(crate) fn of(&self, kind: Kind) -> u64 {
        self.0[kind as usize]
    }

    pub(crate) fn since(&self, earlier: &Counts) -> Counts {
        Counts(std::array::from_fn(|i| self.0[i] - earlier.0[i]))
    }
}

impl std::fmt::Display for Counts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let parts: Vec<String> = Kind::ALL
            .iter()
            .map(|k| format!("{} {}", k.name(), self.of(*k)))
            .collect();
        write!(f, "{}", parts.join(", "))
    }
}

pub(crate) struct CountingFs {
    inner: Arc<InMemoryFileSystem>,
    counts: Mutex<Counts>,
    calls_on: Mutex<HashMap<(Kind, PathBuf), u64>>,
    faults: Mutex<HashSet<(Kind, PathBuf)>>,
}

impl CountingFs {
    pub(crate) fn new(inner: Arc<InMemoryFileSystem>) -> Self {
        Self {
            inner,
            counts: Mutex::default(),
            calls_on: Mutex::default(),
            faults: Mutex::default(),
        }
    }

    pub(crate) fn counts(&self) -> Counts {
        *self.counts.lock().unwrap()
    }

    pub(crate) fn reads_of(&self, path: &Path) -> u64 {
        self.calls_on(Kind::Read, path)
    }

    /// The calls of `kind` on `path`.
    pub(crate) fn calls_on(&self, kind: Kind, path: &Path) -> u64 {
        self.calls_on
            .lock()
            .unwrap()
            .get(&(kind, path.to_path_buf()))
            .copied()
            .unwrap_or(0)
    }

    /// The calls of each kind on each path.
    pub(crate) fn calls_by_path(&self) -> HashMap<(Kind, PathBuf), u64> {
        self.calls_on.lock().unwrap().clone()
    }

    /// Each call of `kind` on `path` or below it fails until `heal`.
    pub(crate) fn fail(&self, kind: Kind, path: &Path) {
        assert!(
            matches!(kind, Kind::Stat | Kind::Read | Kind::Write),
            "no fault of {kind:?}"
        );
        assert!(
            self.faults
                .lock()
                .unwrap()
                .insert((kind, path.to_path_buf())),
            "{} fails already",
            path.display()
        );
    }

    pub(crate) fn heal(&self, kind: Kind, path: &Path) {
        assert!(
            self.faults
                .lock()
                .unwrap()
                .remove(&(kind, path.to_path_buf())),
            "{} does not fail",
            path.display()
        );
    }

    fn count(&self, kind: Kind, n: u64) {
        self.counts.lock().unwrap().0[kind as usize] += n;
    }

    /// Counts one call of `kind` on `path`, and fails it when a fault covers
    /// it.
    fn call(&self, kind: Kind, path: &Path) -> std::io::Result<()> {
        self.count(kind, 1);
        self.on_path(kind, path)
    }

    fn on_path(&self, kind: Kind, path: &Path) -> std::io::Result<()> {
        *self
            .calls_on
            .lock()
            .unwrap()
            .entry((kind, path.to_path_buf()))
            .or_insert(0) += 1;
        match self
            .faults
            .lock()
            .unwrap()
            .iter()
            .any(|(k, p)| *k == kind && path.starts_with(p))
        {
            true => Err(planted(kind.name(), path)),
            false => Ok(()),
        }
    }
}

fn planted(op: &str, path: &Path) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        format!(
            "[counting fs] the test makes the {op} of {} fail",
            path.display()
        ),
    )
}

#[async_trait]
impl FileSystem for CountingFs {
    async fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
        self.call(Kind::Read, path)?;
        self.inner.read_to_string(path).await
    }
    async fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        self.call(Kind::Read, path)?;
        self.inner.read(path).await
    }
    async fn read_lines_until(
        &self,
        path: &Path,
        stop: for<'s> fn(&'s str) -> bool,
    ) -> std::io::Result<String> {
        self.call(Kind::Read, path)?;
        self.inner.read_lines_until(path, stop).await
    }
    async fn read_stamped(&self, path: &Path) -> std::io::Result<StampedRead> {
        self.call(Kind::Read, path)?;
        self.inner.read_stamped(path).await
    }
    async fn write_if_unchanged(
        &self,
        path: &Path,
        expected: &FileStamp,
        contents: &[u8],
    ) -> std::io::Result<WriteBack> {
        self.call(Kind::Write, path)?;
        self.inner
            .write_if_unchanged(path, expected, contents)
            .await
    }
    async fn write_swapping(
        &self,
        path: &Path,
        contents: &[u8],
        slot: SlotBefore,
    ) -> std::io::Result<Option<String>> {
        self.call(Kind::Write, path)?;
        self.inner.write_swapping(path, contents, slot).await
    }
    async fn write_new(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        self.call(Kind::Write, path)?;
        self.inner.write_new(path, contents).await
    }
    async fn write(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        self.call(Kind::Write, path)?;
        self.inner.write(path, contents).await
    }
    async fn remove(&self, path: &Path) -> std::io::Result<()> {
        self.call(Kind::Write, path)?;
        self.inner.remove(path).await
    }
    async fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.call(Kind::Write, from)?;
        self.on_path(Kind::Write, to)?;
        self.inner.rename(from, to).await
    }
    async fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.call(Kind::Write, path)?;
        self.inner.create_dir_all(path).await
    }
    fn entry_at(&self, path: &Path) -> std::io::Result<Option<EntryKind>> {
        self.call(Kind::Stat, path)?;
        self.inner.entry_at(path)
    }
    fn list_dir(&self, dir: &Path) -> std::io::Result<Vec<PathBuf>> {
        self.count(Kind::Walk, 1);
        let entries = self.inner.list_dir(dir)?;
        self.count(Kind::WalkedEntries, entries.len() as u64);
        Ok(entries)
    }
    async fn read_own_file(&self, path: &Path) -> std::io::Result<Option<String>> {
        self.call(Kind::Read, path)?;
        self.inner.read_own_file(path).await
    }
    async fn read_exchange_slot(
        &self,
        page: &Path,
        recorded: Option<u64>,
    ) -> std::io::Result<Option<SlotText>> {
        self.call(Kind::Read, page)?;
        self.inner.read_exchange_slot(page, recorded).await
    }
    fn create_dir(&self, path: &Path) -> std::io::Result<()> {
        self.call(Kind::Write, path)?;
        self.inner.create_dir(path)
    }
    async fn scan_directory(&self, root: &Path) -> std::io::Result<ScannedEntries> {
        self.count(Kind::Walk, 1);
        let scanned = self.inner.scan_directory(root).await?;
        self.count(Kind::WalkedEntries, scanned.files.len() as u64);
        Ok(scanned)
    }
    async fn metadata(&self, path: &Path) -> std::io::Result<FileMeta> {
        self.call(Kind::Stat, path)?;
        self.inner.metadata(path).await
    }
    fn exists(&self, path: &Path) -> bool {
        self.call(Kind::Stat, path).is_ok() && self.inner.exists(path)
    }
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        self.call(Kind::Stat, path)?;
        self.inner.canonicalize(path)
    }
}

/// Each method of the port, called once, adds one to the count of its kind.
#[tokio::test]
async fn each_port_method_is_counted_in_its_kind() {
    let root = Path::new("/holon-virtual/counting");
    let mem = Arc::new(InMemoryFileSystem::new());
    mem.mkdir_all(root);
    let file = root.join("a.org");
    let fs = CountingFs::new(mem.clone());
    let expected = |stat, read, walk, walked, write| Counts([stat, read, walk, walked, write]);

    fs.write(&file, b"* a\n").await.unwrap();
    fs.write_new(&root.join("new.org"), b"* n\n").await.unwrap();
    fs.write_swapping(&file, b"* b\n", SlotBefore::Empty)
        .await
        .unwrap();
    let stamped = fs.read_stamped(&file).await.unwrap();
    let written = fs.write_if_unchanged(&file, &stamped.stamp, b"* c\n").await;
    assert_eq!(written.unwrap(), WriteBack::Written);
    fs.read_to_string(&file).await.unwrap();
    fs.read(&file).await.unwrap();
    fs.read_lines_until(&file, |_| false).await.unwrap();
    fs.read_own_file(&file).await.unwrap();
    fs.read_exchange_slot(&file, None).await.unwrap();
    fs.metadata(&file).await.unwrap();
    fs.exists(&file);
    fs.entry_at(&file).unwrap();
    fs.canonicalize(&file).unwrap();
    fs.create_dir_all(&root.join("d/e")).await.unwrap();
    fs.create_dir(&root.join("f")).unwrap();
    let walked = fs.scan_directory(root).await.unwrap().files.len() as u64;
    let listed = fs.list_dir(root).unwrap().len() as u64;
    fs.rename(&file, &root.join("b.org")).await.unwrap();
    fs.remove(&root.join("b.org")).await.unwrap();

    assert!(walked > 0 && listed > 0, "the walks found no entry");
    assert_eq!(fs.counts(), expected(4, 6, 2, walked + listed, 8));
    assert_eq!(fs.reads_of(&file), 6);
}
