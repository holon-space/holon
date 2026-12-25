//! @c4 component
//! @c4 layer Testing
//!
//! Planted faults: mutation probes compiled into the test build.
//!
//! [`fault!`] puts a mutant beside an original expression. A process runs the
//! mutant only when `HOLON_PLANTED_FAULT` names that fault and the build has
//! the feature `on`. The first hit in a process appends `<name> <pid>` to the
//! file `HOLON_PLANTED_FAULT_HITS`, so a run that never reaches its fault is
//! told apart from one where the fault survived (`scripts/planted-fault.sh`).

#[cfg(feature = "on")]
use std::env;
use std::fmt;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Write;
use std::io::{self};
use std::path::PathBuf;
use std::process;
#[cfg(feature = "on")]
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

pub const FAULT_VAR: &str = "HOLON_PLANTED_FAULT";
pub const HITS_VAR: &str = "HOLON_PLANTED_FAULT_HITS";

/// `fault!("<crate>::<kebab-name>", original, mutant)`: the mutant when the
/// fault is switched on, else the original. Exactly one of them runs, once.
#[macro_export]
macro_rules! fault {
    ($name:literal, $original:expr, $mutant:expr $(,)?) => {{
        const _: () = assert!(
            $crate::is_fault_name($name),
            concat!("a planted fault name is <crate>::<kebab-name>, got ", $name)
        );
        if $crate::armed($name) {
            $mutant
        } else {
            $original
        }
    }};
}

/// `<crate>::<kebab-name>`: a crate name of `[a-z0-9_-]`, then a name of
/// `[a-z0-9]` words joined by single dashes.
pub const fn is_fault_name(name: &str) -> bool {
    let b = name.as_bytes();
    let mut i = 0;
    while i < b.len()
        && (b[i].is_ascii_lowercase() || b[i].is_ascii_digit() || b[i] == b'-' || b[i] == b'_')
    {
        i += 1;
    }
    if i == 0 || i + 2 >= b.len() || b[i] != b':' || b[i + 1] != b':' {
        return false;
    }
    i += 2;
    let mut after_dash = true;
    while i < b.len() {
        let c = b[i];
        if c == b'-' {
            if after_dash {
                return false;
            }
            after_dash = true;
        } else if c.is_ascii_lowercase() || c.is_ascii_digit() {
            after_dash = false;
        } else {
            return false;
        }
        i += 1;
    }
    !after_dash
}

/// `PLANTED_REACH=<file>`: each thread writes the name of each fault place that it reaches, once.
#[cfg(feature = "on")]
fn note(name: &'static str) {
    static FILE: OnceLock<Option<File>> = OnceLock::new();
    thread_local! {
        static SEEN: std::cell::RefCell<std::collections::HashSet<*const str>> = std::cell::RefCell::default();
    }
    let file = FILE.get_or_init(|| {
        env::var_os("PLANTED_REACH").map(|path| {
            let file = OpenOptions::new().create(true).append(true).open(path);
            file.expect("the file PLANTED_REACH opens")
        })
    });
    if let Some(mut file) = file.as_ref()
        && SEEN
            .try_with(|seen| seen.borrow_mut().insert(std::ptr::from_ref(name)))
            .unwrap_or(true)
    {
        file.write_all(format!("{name}\n").as_bytes())
            .expect("the file PLANTED_REACH takes a line");
    }
}

/// True when this process runs the mutant of fault `name`.
///
/// # Panics
/// On the first call, when the two variables do not parse ([`SwitchError`]).
#[cfg(feature = "on")]
pub fn armed(name: &'static str) -> bool {
    note(name);
    static SWITCH: OnceLock<Switch> = OnceLock::new();
    SWITCH
        .get_or_init(|| {
            Switch::from_env(
                utf8_var(FAULT_VAR),
                env::var_os(HITS_VAR).map(PathBuf::from),
            )
            .unwrap_or_else(|e| panic!("planted-faults: {e}"))
        })
        .armed(name)
}

/// Always false: without `on` the mutant branch folds away.
#[cfg(not(feature = "on"))]
pub const fn armed(_: &'static str) -> bool {
    false
}

#[cfg(feature = "on")]
fn utf8_var(name: &str) -> Option<String> {
    env::var_os(name).map(|v| {
        v.into_string()
            .unwrap_or_else(|v| panic!("planted-faults: {name} is not UTF-8: {v:?}"))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FaultName(String);

impl FaultName {
    pub fn parse(value: String) -> Result<Self, SwitchError> {
        if is_fault_name(&value) {
            Ok(Self(value))
        } else {
            Err(SwitchError::BadName(value))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug)]
pub struct HitsFile {
    path: PathBuf,
    file: File,
}

/// The parsed switch of one process, with its hit counter.
#[derive(Debug)]
pub struct Switch {
    fault: Option<FaultName>,
    hits_file: Option<HitsFile>,
    hits: AtomicU64,
}

#[derive(Debug)]
pub enum SwitchError {
    BuildWithoutOn {
        fault: Option<String>,
        hits: Option<PathBuf>,
    },
    BadName(String),
    HitsUnset(FaultName),
    HitsNotWritable {
        path: PathBuf,
        error: io::Error,
    },
}

impl fmt::Display for SwitchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BuildWithoutOn { fault, hits } => write!(
                f,
                "{FAULT_VAR}={fault:?} {HITS_VAR}={hits:?} is set, but this build has no \
                 planted-faults/on, so no fault can be switched on"
            ),
            Self::BadName(value) => {
                write!(
                    f,
                    "{FAULT_VAR}={value:?} is not of the form <crate>::<kebab-name>"
                )
            }
            Self::HitsUnset(fault) => write!(
                f,
                "{FAULT_VAR}={:?} is set, but {HITS_VAR} is unset, so its hits are not counted",
                fault.0
            ),
            Self::HitsNotWritable { path, error } => write!(
                f,
                "{HITS_VAR}={} cannot be opened for append: {error}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for SwitchError {}

impl Switch {
    /// The switch of this build: [`Switch::parse`] with `on` = the feature
    /// `on`.
    pub fn from_env(fault: Option<String>, hits: Option<PathBuf>) -> Result<Self, SwitchError> {
        Self::parse(cfg!(feature = "on"), fault, hits)
    }

    /// Opens the hits file for append when its variable is set.
    pub fn parse(
        on: bool,
        fault: Option<String>,
        hits: Option<PathBuf>,
    ) -> Result<Self, SwitchError> {
        if !on && (fault.is_some() || hits.is_some()) {
            return Err(SwitchError::BuildWithoutOn { fault, hits });
        }
        let fault = fault.map(FaultName::parse).transpose()?;
        let hits_file = match (&fault, hits) {
            (Some(f), None) => return Err(SwitchError::HitsUnset(f.clone())),
            (_, None) => None,
            (_, Some(path)) => match OpenOptions::new().append(true).create(true).open(&path) {
                Ok(file) => Some(HitsFile { path, file }),
                Err(error) => return Err(SwitchError::HitsNotWritable { path, error }),
            },
        };
        Ok(Self {
            fault,
            hits_file,
            hits: AtomicU64::new(0),
        })
    }

    pub fn fault(&self) -> Option<&FaultName> {
        self.fault.as_ref()
    }

    /// True for the switched-on fault only. Its first hit appends one line to
    /// the hits file; later hits only count up [`Switch::hits`].
    pub fn armed(&self, name: &str) -> bool {
        if self.fault.as_ref().is_none_or(|f| f.0 != name) {
            return false;
        }
        if self.hits.fetch_add(1, Ordering::Relaxed) == 0 {
            let hits = self
                .hits_file
                .as_ref()
                .expect("parse gives a switched-on fault a hits file");
            (&hits.file)
                .write_all(format!("{name} {}\n", process::id()).as_bytes())
                .unwrap_or_else(|e| {
                    panic!("planted-faults: append to {}: {e}", hits.path.display())
                });
        }
        true
    }

    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }
}
