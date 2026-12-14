//! Holon's state folder `<vault>/.holon` lies inside a vault that other
//! devices write, so any name in it may be a link, a file or a FIFO that
//! Holon did not make. A [`StateDir`] is a folder below the vault whose every
//! part from `.holon` down was a real folder when it was checked; Holon
//! writes its own files only through one.

use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use crate::fs_port::FileSystem;

/// Per-vault Holon state, relative to the vault root.
pub const VAULT_STATE_DIR: &str = ".holon";

/// What a name is, its links not followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Folder,
    Link,
    /// A FIFO, a socket or a device.
    Special,
    /// A file with a second name, which may lie outside the vault. Only a
    /// read through an open handle sees it.
    HardLink,
}

impl EntryKind {
    pub fn of(kind: std::fs::FileType) -> Self {
        if kind.is_symlink() {
            Self::Link
        } else if kind.is_dir() {
            Self::Folder
        } else if kind.is_file() {
            Self::File
        } else {
            Self::Special
        }
    }

    fn named(self) -> &'static str {
        match self {
            Self::File => "a file",
            Self::Folder => "a folder",
            Self::Link => "a link",
            Self::Special => "a special file (FIFO, socket or device)",
            Self::HardLink => "a file with a second name (a hard link)",
        }
    }
}

/// A name in the state folder that is not the real file or folder Holon
/// keeps there.
#[derive(Debug)]
pub struct NotReal {
    pub path: PathBuf,
    pub found: EntryKind,
    pub wanted: EntryKind,
}

impl std::fmt::Display for NotReal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Without the old content the consolidator marker is gone and the
        // next start counts as a first start.
        let remedy = match (self.found, self.wanted) {
            (EntryKind::Link, EntryKind::Folder) => {
                "put a real folder in place of the link, with the content of the folder it \
                 points to"
            }
            _ => "move it away",
        };
        write!(
            f,
            "{} is {}, not {} of Holon's own: Holon changes only its own files in its state \
             folder; {remedy}",
            self.path.display(),
            self.found.named(),
            self.wanted.named()
        )
    }
}

impl std::error::Error for NotReal {}

pub fn not_real(path: &Path, found: EntryKind, wanted: EntryKind) -> std::io::Error {
    std::io::Error::other(NotReal {
        path: path.to_path_buf(),
        found,
        wanted,
    })
}

pub fn is_not_real(e: &std::io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<NotReal>())
}

/// A real folder `<vault>/.holon/<below>`.
#[derive(Debug, Clone)]
pub struct StateDir(PathBuf);

impl StateDir {
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The folder when each part from `.holon` down is a real folder; `None`
    /// when a part is absent; an error naming the first part that is
    /// anything else.
    pub fn find(
        fs: &dyn FileSystem,
        vault_root: &Path,
        below: &Path,
    ) -> std::io::Result<Option<Self>> {
        Self::walk(fs, vault_root, below, false)
    }

    /// [`StateDir::find`], making each absent part. Each part is checked
    /// before it is made and made alone, so a link that appears at a part
    /// is refused, never followed; only a swap of a checked part before the
    /// next part is made stays open.
    pub fn ensure(fs: &dyn FileSystem, vault_root: &Path, below: &Path) -> std::io::Result<Self> {
        Ok(Self::walk(fs, vault_root, below, true)?.expect("ensure makes each absent part"))
    }

    fn walk(
        fs: &dyn FileSystem,
        vault_root: &Path,
        below: &Path,
        make: bool,
    ) -> std::io::Result<Option<Self>> {
        let mut path = vault_root.join(VAULT_STATE_DIR);
        let parts = below.components().map(|part| match part {
            Component::Normal(name) => name,
            other => panic!(
                "{} has the part {other:?} below the state folder",
                below.display()
            ),
        });
        for next in std::iter::once(None).chain(parts.map(Some)) {
            if let Some(name) = next {
                path.push(name);
            }
            let mut found = fs.entry_at(&path)?;
            if found.is_none() && make {
                match fs.create_dir(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => {
                        return Err(std::io::Error::new(
                            e.kind(),
                            format!("create {}: {e}", path.display()),
                        ));
                    }
                }
                found = fs.entry_at(&path)?;
            }
            match found {
                Some(EntryKind::Folder) => {}
                None if !make => return Ok(None),
                None => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("{} is gone right after Holon made it", path.display()),
                    ));
                }
                Some(found) => return Err(not_real(&path, found, EntryKind::Folder)),
            }
        }
        Ok(Some(Self(path)))
    }
}
