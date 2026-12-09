use std::fmt;
use std::io;
use std::path::Path;
use std::path::PathBuf;

/// A device or file of the backend failed; every variant names its path.
#[derive(Debug)]
pub enum Error {
    Io {
        path: PathBuf,
        action: &'static str,
        source: io::Error,
    },
    Device {
        path: PathBuf,
        problem: String,
    },
}

impl Error {
    pub(crate) fn io(path: &Path, action: &'static str, source: io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            action,
            source,
        }
    }

    /// The last OS error, for a failed libc call on `path`.
    pub(crate) fn os(path: &Path, action: &'static str) -> Self {
        Self::io(path, action, io::Error::last_os_error())
    }

    pub(crate) fn device(path: &Path, problem: impl Into<String>) -> Self {
        Self::Device {
            path: path.to_path_buf(),
            problem: problem.into(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io {
                path,
                action,
                source,
            } => write!(f, "{action} {}: {source}", path.display()),
            Self::Device { path, problem } => write!(f, "{}: {problem}", path.display()),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Device { .. } => None,
        }
    }
}
