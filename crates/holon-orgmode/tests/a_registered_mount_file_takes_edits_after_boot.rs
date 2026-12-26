//! A registered share-mount file acts like any other org file for the user:
//! Holon's edits of the page reach the file, and an outside edit of the file
//! reaches the shared document. It holds whether the mount was
//! registered before the boot scan (a restart over a store that holds the
//! share) or after it (a live share), and whether the outside edit reaches the
//! controller by a watcher event, by Holon's next write or by the next boot.
//!
//! The registry answers by document id only, as `is_registered_mount` does for
//! a page share on the sharing and on the receiving device alike, so one draw
//! covers both roles.
//!
//! Oracle: each case runs twice, over the mount and over the same file
//! unregistered (an ordinary org file). At each point where the controller has
//! seen an outside edit, the outside edit is in the store (the same edit made
//! in the app), and the two stores hold the same blocks.
//!
//! @pbt kind harness
//! @pbt covers registered-mount-boot-writeback — boot scan over a registered
//! page-mount file, then content edits and new headlines: the file equals the
//! render of the store
//! @pbt covers share-mount-outside-edit — an outside edit of a registered
//! page-mount file (content, id-less headline, delete, move; seen by a watcher
//! event, by Holon's next write, by a restart or by the boot after a crash)
//! reaches the store as on an ordinary file
//! @pbt covers share-mount-first-write — a page only the store holds: Holon's
//! first write creates the mount file without replacing one
//! @pbt covers share-mount-second-name — a page file with a second name, saves
//! by rename, a stopped hold exit and another program's file at the exchange
//! slot: the page reads and writes as with one name, and no save is lost
//! @pbt covers share-mount-hold-exit-home — a held page that a peer gave a new
//! title, with and without another file at that title's name: the exit and
//! every later write go to the held file only, and a save after the exit read
//! the file stays
//! @pbt covers state-folder-kept-copy-refused — the kinds of `.holon/kept`
//! during a save over Holon's text: a refused copy names the path, and each
//! save of the user is still on disk
//! @pbt overlaps boot_suite::share_mount_boot_writeback — kept: that test runs
//! one instance and cannot draw the receiver; this layer does not know the role
//! @pbt gate nextest (holon-orgmode, test binary `main`)

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use async_trait::async_trait;
use holon_api::block::Block;
use holon_api::entity_uri::EntityUri;
use holon_core::FileFormatAdapter;
use holon_filesystem::BlockDelta;
use holon_filesystem::FileSyncController;
use holon_filesystem::HoldExit;
use holon_filesystem::IngestOutcome;
use holon_filesystem::MountKind;
use holon_filesystem::MountRegistry;
use holon_filesystem::RealFileSystem;
use holon_filesystem::crash_injection::ExchangeMoment;
use holon_filesystem::crash_injection::act_in_exchanges_of;
use holon_filesystem::crash_injection::plant_at_staging_names;
use holon_filesystem::crash_injection::stop_acting_in_exchanges_of;
use holon_filesystem::crash_injection::stop_planting_at_staging_names;
use holon_filesystem::fs_port::FileMeta;
use holon_filesystem::fs_port::FileStamp;
use holon_filesystem::fs_port::FileSystem;
use holon_filesystem::fs_port::ScannedEntries;
use holon_filesystem::fs_port::SlotBefore;
use holon_filesystem::fs_port::StampedRead;
use holon_filesystem::fs_port::WriteBack;
use holon_orgmode::file_format::OrgFormatAdapter;
use org_vault_double::DOC_ID;
use org_vault_double::Vault;
use org_vault_double::vault;
use proptest::prelude::*;

use crate::org_vault_double;
use crate::share_file_base_trace::Sink;
use crate::share_file_base_trace::SpecModel;
use crate::share_file_base_trace::Trace;
use crate::share_file_base_trace::base_text;
use crate::share_file_base_trace::names;
use crate::state_folder_support::Entry;
use crate::state_folder_support::Kind;
use crate::state_folder_support::entry_of;
use crate::state_folder_support::metadata_of;

const HEADLINES: [&str; 2] = ["20260908T090001", "20260908T090002"];
/// Another page, whose blocks a user pastes into the file.
const OTHER_PAGE: &str = "20260908T095000";
/// The step index of the write that creates a store-only page's file; drawn
/// steps take the indices below it.
const FIRST_WRITE: usize = 7;

/// Registers the page `DOC_ID` as a mount of `kind` once `registered` is set.
struct PageMount {
    registered: AtomicBool,
    kind: MountKind,
}

impl PageMount {
    fn new(kind: MountKind) -> Arc<Self> {
        Arc::new(PageMount {
            registered: AtomicBool::new(false),
            kind,
        })
    }
}

#[async_trait]
impl MountRegistry for PageMount {
    async fn registered_mount(&self, block_id: &EntityUri) -> anyhow::Result<Option<MountKind>> {
        Ok(
            (self.registered.load(Ordering::SeqCst) && *block_id == EntityUri::block(DOC_ID))
                .then_some(self.kind),
        )
    }
}

type Save = Box<dyn FnOnce() + Send>;

/// How often a page file with two names went through an exchange, and how
/// often a boot found one at the slot, over every case.
static EXCHANGED_WITH_TWO_NAMES: AtomicUsize = AtomicUsize::new(0);
static BOOTED_WITH_TWO_NAMES: AtomicUsize = AtomicUsize::new(0);
/// Cases with a save beside an owed block, and steps compared without the
/// order.
static REORDERED_CASES: AtomicUsize = AtomicUsize::new(0);
static REORDERED_STEPS: AtomicUsize = AtomicUsize::new(0);
/// Restarts, and those that load a hash of the page from the `file` rows.
static RESTARTS: AtomicUsize = AtomicUsize::new(0);
static RESTARTS_WITH_A_HASH: AtomicUsize = AtomicUsize::new(0);
/// Renders after a start that found a "held" notice without its exit, or an
/// exit without its notice.
static NOTICES_ENDED_BY_A_RENDER: AtomicUsize = AtomicUsize::new(0);
/// Checks that met a "held" notice without an exit that only the next write of
/// the page ends, because the volume refused the last one.
static NOTICES_AFTER_A_REFUSED_WRITE: AtomicUsize = AtomicUsize::new(0);
/// Starts that held a page for the blocks that the user and the write of a cut
/// exit both changed.
static STARTS_HELD_FOR_EDITS_OF_BOTH: AtomicUsize = AtomicUsize::new(0);
/// A step of the last run began while the render of a start was due.
static STARTED_BEFORE_A_LATER_STEP: AtomicBool = AtomicBool::new(false);
/// The time of the fixed cases as written, and of their runs again with the
/// render right after each start.
static FIXED_CASES_TIME: Mutex<[Duration; 2]> = Mutex::new([Duration::ZERO; 2]);

/// The other name of the page file, as a backup or a clone tool makes one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecondName {
    InTheVault,
    OutsideTheVault,
}

/// How the user's editor saves the page file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SaveBy {
    #[default]
    InPlace,
    /// A new file goes over the page, which then has one name.
    Rename,
}

impl SaveBy {
    pub fn write(self, page: &Path, text: &[u8]) -> std::io::Result<()> {
        match self {
            SaveBy::InPlace => std::fs::write(page, text),
            SaveBy::Rename => {
                let new = page.with_file_name("the editor's new file");
                std::fs::write(&new, text)?;
                std::fs::rename(&new, page)
            }
        }
    }
}

/// What the user does with the page file over a whole case, the title a peer
/// gives the page, and when a start of Holon renders.
#[derive(Clone, Copy, Debug, Default)]
struct Habits {
    second_name: Option<SecondName>,
    save_by: SaveBy,
    retitled: Option<Retitled>,
    render: RenderAfter,
}

/// How many steps come between a start of Holon and its render of all pages: a
/// user can be faster than Holon's block feed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RenderAfter {
    NoStep,
    OneStep,
    TwoSteps,
    /// Fixed cases only: the state a case is there for stays until its end.
    /// Random cases do not draw it, as a notice without an exit before the
    /// render would fail them.
    #[default]
    TheLastStep,
}

impl RenderAfter {
    fn steps(self) -> Option<usize> {
        match self {
            RenderAfter::NoStep => Some(0),
            RenderAfter::OneStep => Some(1),
            RenderAfter::TwoSteps => Some(2),
            RenderAfter::TheLastStep => None,
        }
    }
}

/// A peer gives the page a new title while its file is held for the first
/// time, so the page's file has no longer the name its title gives.
#[derive(Clone, Copy, Debug)]
struct Retitled {
    /// The file at the new title's name.
    at_the_name: AtTheName,
    /// A boot reads the file at the new title's name before the page's.
    sorts_first: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AtTheName {
    Nothing,
    /// A file of the user without a page id.
    AFile,
    /// A file of the user that declares the id of the page.
    AFileWithThePagesId,
}

/// The new titles a peer can give the page: one sorts before the old title,
/// one after it.
const NEW_TITLES: [&str; 2] = ["Letters", "Renamed"];

impl Retitled {
    fn title(self) -> &'static str {
        NEW_TITLES[usize::from(!self.sorts_first)]
    }

    /// The text of the user's file at the new title's name.
    fn file(self) -> Option<String> {
        let own = "* a file of the user\n";
        match self.at_the_name {
            AtTheName::Nothing => None,
            AtTheName::AFile => Some(own.to_string()),
            AtTheName::AFileWithThePagesId => Some(format!(
                ":PROPERTIES:\n:ID: {DOC_ID}\n:END:\n#+TITLE: {}\n{own}",
                self.title()
            )),
        }
    }
}

/// The page's new title is given.
struct Renamed {
    /// The path the new title gives.
    path: PathBuf,
    /// The user's file there.
    file: Option<String>,
    /// The number of disclosures when the user's file was seen.
    calls: usize,
    /// Holon's last write before the hold was refused.
    after_a_refusal: bool,
}

/// The last line of the red of a page whose write was refused before its hold:
/// its file keeps the old name.
const STAYS_AFTER_A_REFUSAL: &str =
    "known red: Holon's write before the hold was refused, and no file is at the new name";

/// The checks of a file's new name at the end of a hold after a refused write,
/// and those that found [`STAYS_AFTER_A_REFUSAL`].
static MOVES_AFTER_A_REFUSAL: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];

/// The hold ended with the texts `old` and `new` at the two names of the page.
fn took_the_new_name(
    after_a_refusal: bool,
    old: Option<&str>,
    new: Option<&str>,
) -> Result<(), String> {
    if old.is_none() && new.is_some() {
        return Ok(());
    }
    let known = match after_a_refusal && old.is_some() && new.is_none() {
        true => format!("\n{STAYS_AFTER_A_REFUSAL}"),
        false => String::new(),
    };
    Err(format!(
        "the page's file did not move when its hold ended.\n--- old name\n{old:?}\n\
         --- new name\n{new:?}{known}"
    ))
}

/// Whether `red`, the red of a whole case, is only [`STAYS_AFTER_A_REFUSAL`]:
/// a red of the ordinary file comes after that line.
fn only_stays_after_a_refusal(red: &str) -> bool {
    red.ends_with(STAYS_AFTER_A_REFUSAL)
}

/// The second name of the page file: before each step the user gives it to
/// the file at the page when that has one name.
struct SecondFile {
    path: PathBuf,
    /// The text the user last put into the file with this name.
    holds: Mutex<String>,
    _outside: tempfile::TempDir,
}

/// The user of one vault, outside Holon.
#[derive(Clone)]
struct User {
    page: PathBuf,
    save_by: SaveBy,
    second: Option<Arc<SecondFile>>,
}

impl User {
    fn new(v: &Vault, habits: Habits) -> User {
        let second = habits.second_name.map(|at| {
            let outside = tempfile::tempdir().expect("a folder outside the vault");
            Arc::new(SecondFile {
                path: match at {
                    SecondName::InTheVault => v.path.with_file_name("second-name.bak"),
                    SecondName::OutsideTheVault => outside.path().join("second-name.bak"),
                },
                holds: Mutex::default(),
                _outside: outside,
            })
        });
        User {
            page: v.path.clone(),
            save_by: habits.save_by,
            second,
        }
    }

    fn write(&self, text: &str) -> Result<(), String> {
        self.write_by(self.save_by, text)
    }

    fn write_by(&self, save_by: SaveBy, text: &str) -> Result<(), String> {
        let shares_the_file = save_by == SaveBy::InPlace && names(&self.page) > 1;
        save_by
            .write(&self.page, text.as_bytes())
            .map_err(|e| format!("the user's save: {e}"))?;
        if let (Some(second), true) = (&self.second, shares_the_file) {
            *second.holds.lock().unwrap() = text.to_string();
        }
        Ok(())
    }

    fn edit(&self, i: usize, edit: &OutsideEdit) -> Result<Expect, String> {
        let disk = read_page(&self.page)?;
        let (expect, text) = edited(&disk, i, edit);
        self.write(&text)?;
        Ok(expect)
    }

    /// Gives the page file its second name; `false` when it has one. With a
    /// file at the slot the old name stays: it may name that file.
    fn name_again(&self) -> Result<bool, String> {
        let Some(second) = &self.second else {
            return Ok(false);
        };
        let slot = slot_of(&self.page);
        if names(&self.page) > 1 || names(&slot) > 0 {
            return Ok(false);
        }
        if names(&second.path) > 0 {
            std::fs::remove_file(&second.path).map_err(|e| format!("the old name: {e}"))?;
        }
        std::fs::hard_link(&self.page, &second.path).map_err(|e| format!("second name: {e}"))?;
        assert_eq!(names(&self.page), 2, "the page file has two names");
        *second.holds.lock().unwrap() = read_page(&self.page)?;
        Ok(true)
    }

    /// The file with the second name holds what the user put there.
    fn second_name_is_the_users(&self) -> Result<(), String> {
        let Some(second) = &self.second else {
            return Ok(());
        };
        let holds = second.holds.lock().unwrap();
        let disk = read_page(&second.path)?;
        match disk == *holds {
            true => Ok(()),
            false => Err(format!(
                "Holon changed the file with the second name.\n--- the user's\n{holds}\n--- \
                 disk\n{disk}"
            )),
        }
    }
}

fn slot_of(page: &Path) -> PathBuf {
    holon_filesystem::fs_port::swap_temp_path(page).expect("a swap temp path")
}

/// Puts a new file with `text` at `path`, in place of the file that is there.
fn put_another_file_at(path: &Path, text: &[u8]) -> std::io::Result<()> {
    let aside = path.with_extension("aside");
    std::fs::write(&aside, text)?;
    std::fs::rename(&aside, path)
}

fn inode(path: &Path) -> Result<u64, String> {
    std::fs::metadata(path)
        .map(|meta| std::os::unix::fs::MetadataExt::ino(&meta))
        .map_err(|e| format!("look at {}: {e}", path.display()))
}

fn read_page(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))
}

/// The real file system, with the things a test cannot make it do on
/// demand: refuse the atomic exchange, take a user's save in the instant
/// between Holon's read and its write of the file, and take another save
/// over Holon's text before Holon swaps the first save back.
#[derive(Default)]
struct HarnessFs {
    refuses_exchange: AtomicBool,
    save_before_write: Mutex<Option<Save>>,
    save_after_exchange: Mutex<Option<Save>>,
    /// The user's save right after the next read of the page at the path.
    save_after_read: Mutex<Option<(PathBuf, Save)>>,
    /// Why no exchange ends once a write of the page landed, and how many
    /// steps of Holon failed for it.
    open_fault: Mutex<Option<OpenFault>>,
    fault_tries: AtomicUsize,
    /// Where the next write of the vault file dies, as a crash would.
    crash: Mutex<Option<CrashAt>>,
    /// Holon died: the stopped process changes nothing more.
    dead: AtomicBool,
    wrote_file: AtomicBool,
    /// The atomic exchanges of the vault file that went through.
    exchanges: Arc<AtomicUsize>,
    /// The `file` rows of the vault.
    rows: std::sync::OnceLock<org_vault_double::Rows>,
    /// The steps of Holon that left a row which reads as an open publish.
    false_publishes: Mutex<Vec<String>>,
    /// The spec trace of a mount run: the component steps that die inside
    /// this port are recorded here.
    trace: Option<Sink>,
}

impl HarnessFs {
    fn record(&self, f: impl FnOnce(&mut Trace)) {
        if let Some(trace) = &self.trace {
            f(&mut trace.lock().unwrap());
        }
    }

    /// The armed fault, when it is one of `at` and a write of the page landed:
    /// the calling step fails.
    fn open_fault(&self, at: impl Fn(OpenFault) -> bool) -> Option<OpenFault> {
        let armed = *self.open_fault.lock().unwrap();
        let fault = armed.filter(|f| self.wrote_file.load(Ordering::SeqCst) && at(*f))?;
        self.fault_tries.fetch_add(1, Ordering::SeqCst);
        Some(fault)
    }

    fn save_now(&self) {
        if let Some(save) = self.save_before_write.lock().unwrap().take() {
            save();
        }
    }

    fn was_read(&self, path: &Path) {
        let mut armed = self.save_after_read.lock().unwrap();
        if armed.as_ref().is_some_and(|(page, _)| page == path) {
            let (_, save) = armed.take().expect("armed");
            save();
        }
    }

    /// Whether the armed crash is `at` and `reached`; firing disarms it.
    fn dies(&self, at: CrashAt, reached: bool) -> bool {
        let mut crash = self.crash.lock().unwrap();
        let fires = reached && *crash == Some(at);
        if fires {
            *crash = None;
        }
        fires
    }

    fn die(&self) -> std::io::Error {
        self.record(Trace::died);
        self.dead.store(true, Ordering::SeqCst);
        died()
    }

    fn alive(&self) -> std::io::Result<()> {
        match self.dead.load(Ordering::SeqCst) {
            true => Err(died()),
            false => Ok(()),
        }
    }

    /// The write of the vault file, with the crash points around it.
    async fn file_write<T>(
        &self,
        write: impl std::future::Future<Output = std::io::Result<T>>,
    ) -> std::io::Result<T> {
        if self.dies(CrashAt::BeforeWrite, true) {
            return Err(self.die());
        }
        let written = write.await?;
        self.wrote_file.store(true, Ordering::SeqCst);
        let mut crash = self.crash.lock().unwrap();
        // An ordinary file's write leaves no exchange temp file.
        match *crash {
            Some(
                CrashAt::AfterWrite
                | CrashAt::AfterExchange
                | CrashAt::AfterExchangeOfASave
                | CrashAt::BeforeSwapBack
                | CrashAt::AfterSlotEmptied,
            ) => {
                *crash = None;
                Err(self.die())
            }
            _ => Ok(written),
        }
    }
}

impl HarnessFs {
    /// A row with a record and without an Intent is the mark of an open
    /// publish: a stop here would leave it after an ordinary write.
    fn intent_is_absent(&self, step: &str) {
        let rows = self.rows.get().expect("the rows of the vault");
        if let Some((file, _)) = rows
            .lock()
            .unwrap()
            .iter()
            .find(|(_, row)| row.exchange_inode.is_some())
        {
            let mut seen = self.false_publishes.lock().unwrap();
            seen.push(format!("{step} while the row of {file} has a record"));
        }
    }
}

fn died() -> std::io::Error {
    std::io::Error::other("[harness] Holon dies here")
}

fn no_step(step: &str, path: &Path) -> std::io::Error {
    std::io::Error::other(format!("[harness] no {step} {}", path.display()))
}

fn is_intent(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "intent")
}

fn is_slot(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "holon-tmp-0-0")
}

#[async_trait]
impl FileSystem for HarnessFs {
    async fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
        self.alive()?;
        let read = RealFileSystem.read_to_string(path).await;
        self.was_read(path);
        read
    }
    async fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        self.alive()?;
        RealFileSystem.read(path).await
    }
    async fn read_stamped(&self, path: &Path) -> std::io::Result<StampedRead> {
        self.alive()?;
        let read = RealFileSystem.read_stamped(path).await;
        self.was_read(path);
        read
    }
    async fn write(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        self.alive()?;
        let kept = path.components().any(|c| c.as_os_str() == "kept");
        let no_copy = |f| matches!(f, OpenFault::Copy | OpenFault::SwapBackAndCopy(_));
        if kept && self.open_fault(no_copy).is_some() {
            return Err(no_step("copy to", path));
        }
        if is_intent(path) && !path.exists() {
            self.intent_is_absent("the Intent is stored");
        }
        RealFileSystem.write(path, contents).await?;
        if self.dies(CrashAt::AfterTheCopy, kept) {
            return Err(self.die());
        }
        let wrote = self.wrote_file.load(Ordering::SeqCst);
        let base = path.components().any(|c| c.as_os_str() == "bases") && !is_intent(path);
        match self.dies(CrashAt::AfterBaseSaved, wrote && base) {
            true => Err(self.die()),
            false => Ok(()),
        }
    }
    async fn write_if_unchanged(
        &self,
        path: &Path,
        expected: &FileStamp,
        contents: &[u8],
    ) -> std::io::Result<WriteBack> {
        self.alive()?;
        self.save_now();
        self.file_write(RealFileSystem.write_if_unchanged(path, expected, contents))
            .await
    }
    async fn write_swapping(
        &self,
        path: &Path,
        contents: &[u8],
        slot: SlotBefore,
    ) -> std::io::Result<Option<String>> {
        self.alive()?;
        if self.refuses_exchange.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!("no atomic exchange for {}", path.display()),
            ));
        }
        let swapped_before = self.wrote_file.load(Ordering::SeqCst);
        if self.dies(CrashAt::BeforeSwapBack, swapped_before) {
            self.record(|t| t.env("SwapWrite"));
            return Err(self.die());
        }
        if let Some(OpenFault::SwapBack(fault) | OpenFault::SwapBackAndCopy(fault)) =
            self.open_fault(OpenFault::keeps_holons_text)
        {
            return Err(fault.fail(path, contents)?);
        }
        self.save_now();
        if self.dies(CrashAt::StagedInTheSwapBackOfTheBoot, true) {
            put_another_file_at(&holon_filesystem::fs_port::swap_temp_path(path)?, contents)?;
            return Err(self.die());
        }
        if self.dies(CrashAt::BeforeWrite, true) {
            // The port stages the render at the temp path before the
            // exchange; Holon dies between the two.
            std::fs::write(holon_filesystem::fs_port::swap_temp_path(path)?, contents)?;
            self.record(|t| t.env("OpenPage"));
            return Err(self.die());
        }
        if names(path) > 1 {
            EXCHANGED_WITH_TWO_NAMES.fetch_add(1, Ordering::SeqCst);
        }
        let out = RealFileSystem.write_swapping(path, contents, slot).await?;
        self.wrote_file.store(true, Ordering::SeqCst);
        self.exchanges.fetch_add(1, Ordering::SeqCst);
        if let Some(save) = self.save_after_exchange.lock().unwrap().take() {
            save();
        }
        let at = *self.crash.lock().unwrap();
        match at {
            Some(CrashAt::AfterExchange | CrashAt::AfterExchangeOfASave | CrashAt::AfterWrite) => {
                *self.crash.lock().unwrap() = None;
                self.record(|t| t.env("SwapWrite"));
                Err(self.die())
            }
            Some(CrashAt::InTheSwapBackOfTheBoot) => {
                *self.crash.lock().unwrap() = None;
                Err(self.die())
            }
            _ => Ok(out),
        }
    }
    async fn write_new(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        if self.refuses_exchange.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!("no atomic create for {}", path.display()),
            ));
        }
        self.alive()?;
        self.save_now();
        self.file_write(RealFileSystem.write_new(path, contents))
            .await
    }
    async fn remove(&self, path: &Path) -> std::io::Result<()> {
        self.alive()?;
        if is_slot(path) && self.open_fault(OpenFault::keeps_the_slot).is_some() {
            return Err(no_step("removal of", path));
        }
        if is_intent(path) {
            self.intent_is_absent("the Intent is dropped");
        }
        let wrote = self.wrote_file.load(Ordering::SeqCst);
        if self.dies(CrashAt::BeforeIntentDropped, wrote && is_intent(path)) {
            // Base and row are committed, the temp file is gone.
            self.record(|t| t.env("CommitLeavesIntent"));
            return Err(self.die());
        }
        RealFileSystem.remove(path).await?;
        match self.dies(CrashAt::AfterSlotEmptied, wrote && is_slot(path)) {
            true => {
                self.record(|t| t.env("EmptySlot"));
                Err(self.die())
            }
            false => Ok(()),
        }
    }
    async fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.alive()?;
        RealFileSystem.create_dir_all(path).await
    }
    async fn scan_directory(&self, root: &Path) -> std::io::Result<ScannedEntries> {
        self.alive()?;
        RealFileSystem.scan_directory(root).await
    }
    async fn metadata(&self, path: &Path) -> std::io::Result<FileMeta> {
        self.alive()?;
        RealFileSystem.metadata(path).await
    }
    fn exists(&self, path: &Path) -> bool {
        RealFileSystem.exists(path)
    }
    async fn read_own_file(&self, path: &std::path::Path) -> std::io::Result<Option<String>> {
        self.alive()?;
        RealFileSystem.read_own_file(path).await
    }
    async fn read_exchange_slot(
        &self,
        page: &std::path::Path,
        recorded: Option<u64>,
    ) -> std::io::Result<Option<holon_filesystem::fs_port::SlotText>> {
        self.alive()?;
        RealFileSystem.read_exchange_slot(page, recorded).await
    }
    fn list_dir(&self, dir: &Path) -> std::io::Result<Vec<std::path::PathBuf>> {
        self.alive()?;
        RealFileSystem.list_dir(dir)
    }
    fn entry_at(
        &self,
        path: &Path,
    ) -> std::io::Result<Option<holon_filesystem::state_dir::EntryKind>> {
        self.alive()?;
        RealFileSystem.entry_at(path)
    }
    fn create_dir(&self, path: &Path) -> std::io::Result<()> {
        self.alive()?;
        RealFileSystem.create_dir(path)
    }
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        self.alive()?;
        RealFileSystem.canonicalize(path)
    }
}

/// The page file as the write-back renders it after a share: every headline
/// carries the share's tree id.
fn shared_page_file() -> String {
    let mut text = format!(":PROPERTIES:\n:ID: {DOC_ID}\n:END:\n#+TITLE: Notes\n");
    for (i, id) in HEADLINES.iter().enumerate() {
        text.push_str(&format!(
            "* Headline {i}\n:PROPERTIES:\n:ID: {id}\n:shared-tree-id: stid-1625\n:END:\n"
        ));
    }
    text
}

#[derive(Clone, Copy, Debug)]
enum Registered {
    /// Before the boot scan: a restart over a store that holds the share.
    BeforeBoot,
    /// After the scan: the share happens while the process runs.
    Live,
}

/// A Holon edit. `pick` indexes the document's stored children.
#[derive(Clone, Debug)]
enum Edit {
    Content { pick: usize },
    NewHeadline,
}

/// An edit of the file outside Holon. `pick` indexes the file's headlines that
/// carry an id.
#[derive(Clone, Debug)]
enum OutsideEdit {
    Content {
        pick: usize,
    },
    IdlessHeadline,
    Delete {
        pick: usize,
    },
    /// The picked headline goes to the end of the file.
    Move {
        pick: usize,
    },
    /// The page's title line. A block share's container title is refused;
    /// a page share's title is shared content.
    Title,
}

/// How the controller first learns of an outside edit.
#[derive(Clone, Copy, Debug)]
enum Seen {
    /// A watcher event right after the save.
    Watch,
    /// No event now: Holon's next write, the next boot or the final watcher
    /// event finds it.
    Late,
}

/// Where a Holon write dies, in the order the write takes these steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CrashAt {
    /// The Intent is stored, the file not written.
    BeforeWrite,
    /// The file holds Holon's write; nothing records it yet.
    AfterWrite,
    /// A mount: the exchange happened, its temp file still holds the text
    /// the file held. An ordinary file: `AfterWrite`.
    AfterExchange,
    /// As `AfterExchange`, and the user saved between Holon's read and its
    /// write, so the temp file holds that save.
    AfterExchangeOfASave,
    /// The user saved between Holon's read and its write; the exchange gave
    /// that save to Holon, which dies before it swaps the save back. An
    /// ordinary file: `AfterExchangeOfASave`.
    BeforeSwapBack,
    /// A mount: the slot is empty, the Base is still the old text. An
    /// ordinary file: `AfterWrite`.
    AfterSlotEmptied,
    /// The written bytes are the base file; the row still names the old base.
    AfterBaseSaved,
    /// Base and row are committed; the Intent is still there.
    BeforeIntentDropped,
    /// The next boot puts the save of `AfterExchangeOfASave` back on the page
    /// and dies before it empties the slot.
    InTheSwapBackOfTheBoot,
    /// As `InTheSwapBackOfTheBoot`, but the exchange did not happen: the save
    /// is staged at the slot again, in a new file.
    StagedInTheSwapBackOfTheBoot,
    /// A text of the user or of Holon has its kept copy, and nothing else
    /// happened to it.
    AfterTheCopy,
}

/// How the exchange that would put a user's save back on the page fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SwapBackFault {
    /// The save cannot be staged at the slot: the slot keeps the file that was
    /// the page.
    Staging,
    /// The staged save is at the slot and the file system has no exchange.
    NoExchange,
    /// As `NoExchange`, and the file system is read-only now.
    ReadOnly,
}

impl SwapBackFault {
    const ALL: [SwapBackFault; 3] = [
        SwapBackFault::Staging,
        SwapBackFault::NoExchange,
        SwapBackFault::ReadOnly,
    ];

    /// Leaves the slot as the port does; the error the port gives.
    fn fail(self, page: &Path, save: &[u8]) -> std::io::Result<std::io::Error> {
        let kind = match self {
            SwapBackFault::Staging => std::io::ErrorKind::Other,
            SwapBackFault::NoExchange => std::io::ErrorKind::Unsupported,
            SwapBackFault::ReadOnly => std::io::ErrorKind::ReadOnlyFilesystem,
        };
        if self != SwapBackFault::Staging {
            let slot = slot_of(page);
            let staged = slot.with_extension("staged");
            std::fs::write(&staged, save)?;
            std::fs::rename(&staged, &slot)?;
        }
        Ok(std::io::Error::new(
            kind,
            format!("[harness] no swap back onto {}", page.display()),
        ))
    }
}

/// Which step fails that would end the exchange of a landed write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenFault {
    /// The user saved before the exchange and that save cannot go back on the
    /// page: the page has Holon's text.
    SwapBack(SwapBackFault),
    /// As `SwapBack`, and no copy of that save can be made either.
    SwapBackAndCopy(SwapBackFault),
    /// That save is back on the page. The user saved again over Holon's text,
    /// and the copy of this second save fails.
    Copy,
    /// The first save is back on the page and Holon's text stays at the slot.
    Slot,
    /// As `Copy`, but the copy is there and the second save stays at the slot.
    SlotOfCopy,
    /// The user saved nothing: the old text of the page stays at the slot.
    SlotAfterWrite,
}

impl OpenFault {
    const EACH: [OpenFault; 5] = [
        OpenFault::SwapBack(SwapBackFault::NoExchange),
        OpenFault::Copy,
        OpenFault::Slot,
        OpenFault::SlotOfCopy,
        OpenFault::SlotAfterWrite,
    ];
    const ALL: [OpenFault; 7] = [
        OpenFault::SwapBack(SwapBackFault::NoExchange),
        OpenFault::SwapBack(SwapBackFault::Staging),
        OpenFault::SwapBack(SwapBackFault::ReadOnly),
        OpenFault::Copy,
        OpenFault::Slot,
        OpenFault::SlotOfCopy,
        OpenFault::SlotAfterWrite,
    ];

    fn keeps_the_slot(self) -> bool {
        matches!(
            self,
            OpenFault::Slot | OpenFault::SlotOfCopy | OpenFault::SlotAfterWrite
        )
    }

    /// The user saves before the exchange of the write.
    fn raced(self) -> bool {
        self != OpenFault::SlotAfterWrite
    }

    /// The user also saves over Holon's text before the swap back.
    fn saved_twice(self) -> bool {
        matches!(self, OpenFault::Copy | OpenFault::SlotOfCopy)
    }

    /// While the exchange is open the page has the user's first save, not
    /// Holon's text.
    fn save_is_on_the_page(self) -> bool {
        self.raced() && !self.keeps_holons_text()
    }

    /// No swap back goes through: the page keeps Holon's text.
    fn keeps_holons_text(self) -> bool {
        matches!(self, OpenFault::SwapBack(_) | OpenFault::SwapBackAndCopy(_))
    }
}

/// What the user changes on the page while the exchange is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditedNow {
    Nothing,
    AnotherBlock,
    /// The block that Holon's write changed.
    SameBlock,
}

impl EditedNow {
    const ALL: [EditedNow; 3] = [
        EditedNow::Nothing,
        EditedNow::AnotherBlock,
        EditedNow::SameBlock,
    ];
}

/// What ends an exchange that stayed open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AfterFault {
    Read,
    /// The read that ends the exchange fails in the store, then Holon dies: the
    /// next boot reads the page against the base that the end stored.
    ReadFailsThenCrash,
    Write,
    Stop,
    Crash,
    /// The boot after a crash meets the fault too; a later read does not.
    CrashStillFailing,
}

impl AfterFault {
    const ALL: [AfterFault; 6] = [
        AfterFault::Read,
        AfterFault::ReadFailsThenCrash,
        AfterFault::Write,
        AfterFault::Stop,
        AfterFault::Crash,
        AfterFault::CrashStillFailing,
    ];

    fn boots(self) -> bool {
        !matches!(
            self,
            AfterFault::Read | AfterFault::ReadFailsThenCrash | AfterFault::Write
        )
    }
}

/// How the file at the page changes while a crash after an exchange left
/// Holon's write open.
#[derive(Clone, Debug)]
enum Closed {
    /// The user edits Holon's text.
    Edited(OutsideEdit),
    /// `Edited`, and Holon died when it had emptied the slot.
    EditedBesideNoSlot(OutsideEdit),
    /// The user puts the text back that the page held before Holon's write.
    PutBack,
    /// The user saved before the exchange; the next boot puts that save back
    /// and dies in it.
    SwapBackDied,
}

/// How the first write of a hold exit ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExitWrite {
    Lands,
    /// Holon dies after the exchange of the write.
    Dies,
    /// The user saves before the exchange of the write.
    Raced,
    RacedThenDies,
    /// The user saves right after the exit read the file.
    SavedAfterTheRead,
    /// `Raced`, and Holon starts again while the page is held.
    RacedThenRestarts,
    /// `Raced`, and Holon cannot put the save back at first.
    SwapBackFails(SwapBackFault),
    /// `SwapBackFails`, and Holon stops before it can.
    SwapBackFailsThenStops(SwapBackFault),
}

impl ExitWrite {
    /// The ways a write does not end.
    const CUT: [ExitWrite; 7] = [
        ExitWrite::Dies,
        ExitWrite::Raced,
        ExitWrite::RacedThenDies,
        ExitWrite::SavedAfterTheRead,
        ExitWrite::RacedThenRestarts,
        ExitWrite::SwapBackFails(SwapBackFault::NoExchange),
        ExitWrite::SwapBackFailsThenStops(SwapBackFault::Staging),
    ];

    fn raced(self) -> bool {
        !matches!(self, ExitWrite::Lands | ExitWrite::Dies)
    }

    fn dies(self) -> bool {
        matches!(self, ExitWrite::Dies | ExitWrite::RacedThenDies)
    }

    /// The next boot finds the write open.
    fn stops(self) -> bool {
        self.dies() || matches!(self, ExitWrite::SwapBackFailsThenStops(_))
    }
}

/// What is at the slot when Holon reads the exchanged text there.
#[derive(Clone, Copy, Debug)]
enum AtSlot {
    /// Another program's file that has a second name.
    AnotherFile,
    /// The user's save before the exchange, in an encoding Holon does not
    /// read.
    UnreadableSave,
}

#[derive(Clone, Debug)]
enum Step {
    Holon(Edit),
    Outside {
        edit: OutsideEdit,
        seen: Seen,
    },
    /// Holon stops and starts again: the stop records the written hashes.
    Restart,
    /// Holon stops without recording the written hashes, then starts again.
    Crash,
    /// A Holon edit whose write finds no atomic exchange.
    HolonRefused(Edit),
    /// A Holon edit; the user saves `save` between Holon's read of the file
    /// and its write, and `again` over Holon's text before the swap back.
    HolonRaced {
        edit: Edit,
        save: OutsideEdit,
        again: Option<OutsideEdit>,
    },
    /// A Holon edit whose write dies at `at`; while Holon is closed a peer
    /// changes the edited block; then Holon starts again.
    HolonCrashed {
        edit: Edit,
        at: CrashAt,
    },
    /// The user pastes a headline that carries the id of a block of another
    /// page, seen by a watcher event or, `at_boot`, by the next boot; then
    /// takes `exit`.
    Foreign {
        at_boot: bool,
        exit: Exit,
    },
    /// `Foreign`, and the first write of the exit `Discard` or `Keep` ends as
    /// `write`: the file is held again and the user takes the exit again.
    ForeignExitCut {
        at_boot: bool,
        exit: Exit,
        write: ExitWrite,
    },
    /// A Holon write that adds a block dies after its exchange and the page
    /// changes while Holon is closed. When the change is an edit of that block
    /// the next boot, or the next two, hold the file and the user takes `exit`,
    /// `Discard` or `Keep`; else the boots read the page in.
    HeldAfterCrash {
        closed: Closed,
        twice: bool,
        exit: Exit,
        write: ExitWrite,
    },
    /// Holon cannot read the slot after an exchange. With `blocked` it has
    /// another write while the slot is full. The user then moves the file
    /// away, and the next write `dies` before its exchange or lands.
    SlotRefused {
        at_slot: AtSlot,
        blocked: bool,
        dies: bool,
    },
    /// The exchange of a Holon write does not end for `fault`; the next write
    /// and two reads of the page cannot end it either. The user changes
    /// `edited` on the page, then `then` ends the exchange.
    ExchangeStaysOpen {
        fault: OpenFault,
        edited: EditedNow,
        then: AfterFault,
    },
}

/// What the condition of a held cut says it costs to publish it here.
const BROKEN_LINKS: &str = "links to the old block break";

/// The user's way out of a pasted foreign id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Exit {
    /// The user takes the paste out of the file again.
    TakeOut,
    /// As `TakeOut`, while Holon is closed.
    TakeOutWhileClosed,
    /// "Publish it here" while the source page's file still declares the
    /// block: a copy.
    PublishCopy,
    /// The user cut the block from the source page's file; Holon publishes
    /// it as a new block before it reads that file in.
    PublishCut,
    /// The user cut the block from the source page's file and Holon read that
    /// cut in before the publish: the id belongs to no document.
    PublishAfterCutSeen,
    /// "Discard my file edit": the render goes over the file.
    Discard,
    /// "Keep a copy": the file's text goes to `.holon/kept/`, then the render
    /// over the file.
    Keep,
}

impl Exit {
    /// The remedy that a hold's condition offers.
    fn transition(self) -> &'static str {
        match self {
            Exit::Discard => holon_filesystem::writeback_net::DISCARD_FILE_EDIT,
            Exit::Keep => holon_filesystem::writeback_net::KEEP_FILE_COPY,
            Exit::PublishCopy | Exit::PublishCut | Exit::PublishAfterCutSeen => {
                holon_filesystem::writeback_net::PUBLISH_HERE
            }
            Exit::TakeOut | Exit::TakeOutWhileClosed => {
                unreachable!("the user's own edit is no remedy")
            }
        }
    }
}

/// Where the page is when the case starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Start {
    FileOnDisk,
    /// Only the store holds the page, as on a receiver: Holon's first write
    /// creates the mount file.
    StoreOnly,
    /// As `StoreOnly`, before that first write.
    NotWritten,
}

#[derive(Clone, Debug)]
struct Case {
    kind: MountKind,
    registered: Registered,
    start: Start,
    steps: Vec<Step>,
}

fn any_case() -> impl Strategy<Value = Case> {
    let pick = 0..4usize;
    let seen = prop_oneof![Just(Seen::Watch), Just(Seen::Late)];
    let outside = prop_oneof![
        pick.clone().prop_map(|pick| OutsideEdit::Content { pick }),
        Just(OutsideEdit::IdlessHeadline),
        pick.clone().prop_map(|pick| OutsideEdit::Delete { pick }),
        pick.clone().prop_map(|pick| OutsideEdit::Move { pick }),
    ];
    let outside_or_title = prop_oneof![4 => outside.clone(), 1 => Just(OutsideEdit::Title)];
    let held_exit = || prop_oneof![Just(Exit::Discard), Just(Exit::Keep)];
    let exit_write = || prop::sample::select(ExitWrite::CUT.to_vec());
    let closed = prop_oneof![
        outside.clone().prop_map(Closed::Edited),
        outside.clone().prop_map(Closed::EditedBesideNoSlot),
        Just(Closed::PutBack),
        Just(Closed::SwapBackDied),
    ];
    let at_slot = prop_oneof![Just(AtSlot::AnotherFile), Just(AtSlot::UnreadableSave)];
    let crash_at = prop_oneof![
        Just(CrashAt::BeforeWrite),
        Just(CrashAt::AfterWrite),
        Just(CrashAt::AfterExchange),
        Just(CrashAt::AfterExchangeOfASave),
        Just(CrashAt::BeforeSwapBack),
        Just(CrashAt::AfterSlotEmptied),
        Just(CrashAt::AfterBaseSaved),
        Just(CrashAt::BeforeIntentDropped),
    ];
    let holon = prop_oneof![
        pick.clone().prop_map(|pick| Edit::Content { pick }),
        Just(Edit::NewHeadline),
    ];
    (
        prop_oneof![Just(MountKind::PageShare), Just(MountKind::BlockShare)],
        prop_oneof![Just(Registered::BeforeBoot), Just(Registered::Live)],
        prop_oneof![3 => Just(Start::FileOnDisk), 1 => Just(Start::StoreOnly)],
        prop::collection::vec(
            prop_oneof![
                2 => holon.clone().prop_map(Step::Holon),
                3 => (outside_or_title, seen).prop_map(|(edit, seen)| Step::Outside { edit, seen }),
                1 => prop_oneof![Just(Step::Restart), Just(Step::Crash)],
                1 => holon.clone().prop_map(Step::HolonRefused),
                1 => (holon.clone(), outside.clone(), prop::option::of(outside))
                    .prop_map(|(edit, save, again)| Step::HolonRaced { edit, save, again }),
                1 => (holon, crash_at).prop_map(|(edit, at)| Step::HolonCrashed { edit, at }),
                1 => (any::<bool>(), prop_oneof![
                    Just(Exit::TakeOut),
                    Just(Exit::TakeOutWhileClosed),
                    Just(Exit::PublishCopy),
                    Just(Exit::PublishCut),
                    Just(Exit::PublishAfterCutSeen),
                    Just(Exit::Discard),
                    Just(Exit::Keep),
                ])
                    .prop_map(|(at_boot, exit)| Step::Foreign { at_boot, exit }),
                1 => (any::<bool>(), held_exit(), exit_write())
                    .prop_map(|(at_boot, exit, write)| Step::ForeignExitCut { at_boot, exit, write }),
                1 => (
                    closed,
                    any::<bool>(),
                    held_exit(),
                    prop_oneof![Just(ExitWrite::Lands), exit_write()],
                )
                    .prop_map(|(closed, twice, exit, write)| Step::HeldAfterCrash {
                        closed,
                        twice,
                        exit,
                        write,
                    }),
                1 => (at_slot, any::<bool>(), any::<bool>())
                    .prop_map(|(at_slot, blocked, dies)| Step::SlotRefused { at_slot, blocked, dies }),
                1 => (
                    prop::sample::select(OpenFault::ALL.to_vec()),
                    prop::sample::select(EditedNow::ALL.to_vec()),
                    prop::sample::select(AfterFault::ALL.to_vec()),
                )
                    .prop_map(|(fault, edited, then)| Step::ExchangeStaysOpen {
                        fault,
                        edited,
                        then,
                    }),
            ],
            1..6,
        ),
    )
        .prop_map(|(kind, registered, start, steps)| Case {
            kind,
            registered,
            start,
            steps,
        })
}

fn any_habits() -> impl Strategy<Value = Habits> {
    (
        prop_oneof![
            Just(None),
            Just(Some(SecondName::InTheVault)),
            Just(Some(SecondName::OutsideTheVault)),
        ],
        prop_oneof![Just(SaveBy::InPlace), Just(SaveBy::Rename)],
        prop::option::of(any_retitled()),
        prop_oneof![
            Just(RenderAfter::NoStep),
            Just(RenderAfter::OneStep),
            Just(RenderAfter::TwoSteps),
        ],
    )
        .prop_map(|(second_name, save_by, retitled, render)| Habits {
            second_name,
            save_by,
            retitled,
            render,
        })
}

fn any_retitled() -> impl Strategy<Value = Retitled> {
    (
        prop_oneof![
            Just(AtTheName::Nothing),
            Just(AtTheName::AFile),
            Just(AtTheName::AFileWithThePagesId),
        ],
        any::<bool>(),
    )
        // A boot gives the page to a file of the user that it reads before the
        // page's own (holon-work#1928), and the steps can draw a boot.
        .prop_map(|(at_the_name, sorts_first)| Retitled {
            at_the_name,
            sorts_first: sorts_first && at_the_name == AtTheName::Nothing,
        })
}

fn page_share(steps: Vec<Step>) -> Case {
    Case {
        kind: MountKind::PageShare,
        registered: Registered::BeforeBoot,
        start: Start::FileOnDisk,
        steps,
    }
}

fn named(at: SecondName, save_by: SaveBy) -> Habits {
    Habits {
        second_name: Some(at),
        save_by,
        ..Habits::default()
    }
}

/// Each of `steps` on a page file with one name and with two.
fn with_one_and_two_names(steps: Vec<Vec<Step>>) -> Vec<(Case, Habits)> {
    let two = named(SecondName::InTheVault, SaveBy::InPlace);
    steps
        .into_iter()
        .flat_map(|s| [Habits::default(), two].map(|h| (page_share(s.clone()), h)))
        .collect()
}

/// Each crash point of a write of a page file with a second name.
fn crashes_with_a_second_name() -> Vec<(Case, Habits)> {
    let habits = [
        named(SecondName::InTheVault, SaveBy::InPlace),
        named(SecondName::OutsideTheVault, SaveBy::InPlace),
        named(SecondName::OutsideTheVault, SaveBy::Rename),
    ];
    [
        CrashAt::BeforeWrite,
        CrashAt::AfterWrite,
        CrashAt::AfterExchange,
        CrashAt::AfterExchangeOfASave,
        CrashAt::BeforeSwapBack,
        CrashAt::AfterSlotEmptied,
        CrashAt::AfterBaseSaved,
        CrashAt::BeforeIntentDropped,
    ]
    .into_iter()
    .flat_map(|at| {
        habits.map(|h| {
            let crashed = Step::HolonCrashed {
                edit: Edit::Content { pick: 0 },
                at,
            };
            let steps = vec![crashed, Step::Holon(Edit::Content { pick: 1 })];
            (page_share(steps), h)
        })
    })
    .collect()
}

/// Each way the write of `exit` ends, for each state a file is held in.
fn hold_exits(exit: Exit) -> Vec<(Case, Habits)> {
    let cut = ExitWrite::CUT;
    let mut steps: Vec<Vec<Step>> = cut
        .map(|write| {
            vec![Step::ForeignExitCut {
                at_boot: false,
                exit,
                write,
            }]
        })
        .into();
    // Pick 2 is the new block of Holon's cut write. Only an edit of it holds
    // the file, so only there the ways of the exit differ.
    let held = [
        Closed::Edited(OutsideEdit::Content { pick: 2 }),
        Closed::EditedBesideNoSlot(OutsideEdit::Content { pick: 2 }),
    ];
    let read_in = [
        Closed::Edited(OutsideEdit::Content { pick: 0 }),
        Closed::EditedBesideNoSlot(OutsideEdit::Content { pick: 0 }),
        Closed::Edited(OutsideEdit::Delete { pick: 2 }),
        Closed::EditedBesideNoSlot(OutsideEdit::Delete { pick: 2 }),
        Closed::PutBack,
        Closed::SwapBackDied,
    ];
    let writes = || [ExitWrite::Lands].into_iter().chain(cut);
    let held = held
        .into_iter()
        .flat_map(|closed| writes().map(move |write| (closed.clone(), write)));
    let read_in = read_in.map(|closed| (closed, ExitWrite::Lands));
    steps.extend(held.chain(read_in).map(|(closed, write)| {
        vec![
            Step::HeldAfterCrash {
                closed,
                twice: exit == Exit::Keep,
                exit,
                write,
            },
            Step::Holon(Edit::Content { pick: 1 }),
        ]
    }));
    with_one_and_two_names(steps)
}

/// `exit` of a file held while Holon runs and of one held by a boot, for each
/// file at the name of the page's new title; then a peer's edit, a boot and
/// another edit. No boot comes after the new title when it would read a file
/// of the user before the page's own (holon-work#1928).
fn hold_exits_of_a_retitled_page(exit: Exit) -> Vec<(Case, Habits)> {
    let holds = [
        Step::Foreign {
            at_boot: false,
            exit,
        },
        Step::HeldAfterCrash {
            closed: Closed::Edited(OutsideEdit::Content { pick: 2 }),
            twice: false,
            exit,
            write: ExitWrite::Lands,
        },
        Step::ForeignExitCut {
            at_boot: true,
            exit,
            write: ExitWrite::SavedAfterTheRead,
        },
        Step::HeldAfterCrash {
            closed: Closed::Edited(OutsideEdit::Content { pick: 2 }),
            twice: true,
            exit,
            write: ExitWrite::Lands,
        },
        Step::HeldAfterCrash {
            closed: Closed::Edited(OutsideEdit::Content { pick: 2 }),
            twice: false,
            exit,
            write: ExitWrite::Dies,
        },
        Step::ForeignExitCut {
            at_boot: false,
            exit,
            write: ExitWrite::Dies,
        },
    ];
    let mut cases = Vec::new();
    for at_the_name in [
        AtTheName::Nothing,
        AtTheName::AFile,
        AtTheName::AFileWithThePagesId,
    ] {
        for (sorts_first, hold) in [false, true]
            .into_iter()
            .flat_map(|first| holds.iter().map(move |hold| (first, hold.clone())))
        {
            let edit = || Step::Holon(Edit::Content { pick: 1 });
            let boots = !sorts_first || at_the_name == AtTheName::Nothing;
            if !boots && boots_in_the_hold(&hold) {
                continue;
            }
            let mut steps = vec![hold, edit()];
            if boots {
                steps.extend([Step::Crash, edit()]);
            }
            cases.push((
                page_share(steps),
                Habits {
                    retitled: Some(Retitled {
                        at_the_name,
                        sorts_first,
                    }),
                    ..Habits::default()
                },
            ));
        }
    }
    cases
}

/// Whether Holon boots between the new title and the end of the hold.
fn boots_in_the_hold(hold: &Step) -> bool {
    let boots = |write: &ExitWrite| write.stops() || *write == ExitWrite::RacedThenRestarts;
    match hold {
        Step::HeldAfterCrash { twice, write, .. } => *twice || boots(write),
        Step::ForeignExitCut { write, .. } => boots(write),
        _ => false,
    }
}

/// The hold ends because the user takes the paste out, or publishes it: the
/// file is read in, and the page has a new title.
fn reads_of_a_retitled_page() -> Vec<(Case, Habits)> {
    let mut cases = Vec::new();
    for exit in [Exit::TakeOut, Exit::TakeOutWhileClosed, Exit::PublishCopy] {
        for at_boot in [false, true] {
            for at_the_name in [AtTheName::Nothing, AtTheName::AFile] {
                let edit = || Step::Holon(Edit::Content { pick: 1 });
                cases.push((
                    page_share(vec![
                        Step::Foreign { at_boot, exit },
                        edit(),
                        Step::Crash,
                        edit(),
                        Step::Foreign { at_boot, exit },
                    ]),
                    Habits {
                        retitled: Some(Retitled {
                            at_the_name,
                            sorts_first: false,
                        }),
                        ..Habits::default()
                    },
                ));
            }
        }
    }
    cases
}

/// Each slot read that Holon refuses in a write.
fn refused_slots() -> Vec<(Case, Habits)> {
    let mut steps: Vec<Vec<Step>> = Vec::new();
    for at_slot in [AtSlot::AnotherFile, AtSlot::UnreadableSave] {
        for (blocked, dies) in [(true, false), (false, true)] {
            steps.push(vec![
                Step::SlotRefused {
                    at_slot,
                    blocked,
                    dies,
                },
                Step::Holon(Edit::Content { pick: 1 }),
            ]);
        }
    }
    with_one_and_two_names(steps)
}

/// Found by the generator: the store has an edit that is not in the file, and
/// the user pastes a foreign id and takes it out again. The next Holon edit
/// brings both edits to the file.
fn taken_out_after(no_write: Step, render: RenderAfter) -> (Case, Habits) {
    let taken_out = Step::Foreign {
        at_boot: false,
        exit: Exit::TakeOut,
    };
    (
        page_share(vec![
            no_write,
            taken_out,
            Step::Holon(Edit::Content { pick: 1 }),
        ]),
        Habits {
            render,
            ..Habits::default()
        },
    )
}

/// Runs the cases of [`taken_out_after`]; each reaches its notice without an
/// exit.
fn check_notices_without_an_exit() {
    let edit = Edit::Content { pick: 0 };
    let died = [
        Step::SlotRefused {
            at_slot: AtSlot::AnotherFile,
            blocked: false,
            dies: true,
        },
        Step::HolonCrashed {
            edit: edit.clone(),
            at: CrashAt::BeforeWrite,
        },
    ];
    let first = |died| taken_out_after(died, RenderAfter::NoStep);
    check_all(died.clone().map(first).into());
    let reaches = died
        .map(|died| (died, &NOTICES_ENDED_BY_A_RENDER))
        .into_iter()
        .chain([(Step::HolonRefused(edit), &NOTICES_AFTER_A_REFUSED_WRITE)]);
    for (no_write, count) in reaches {
        check_reaches(taken_out_after(no_write, RenderAfter::OneStep), count);
    }
}

/// Found by the generator: the cut exit wrote a peer's change of the block that
/// the user had deleted. An earlier render reads the deletion in.
fn check_starts_held_for_edits_of_both() {
    for registered in [Registered::BeforeBoot, Registered::Live] {
        let case = Case {
            registered,
            ..page_share(vec![
                Step::HolonCrashed {
                    edit: Edit::Content { pick: 1 },
                    at: CrashAt::AfterSlotEmptied,
                },
                Step::Outside {
                    edit: OutsideEdit::Delete { pick: 1 },
                    seen: Seen::Late,
                },
                Step::ForeignExitCut {
                    at_boot: false,
                    exit: Exit::Discard,
                    write: ExitWrite::RacedThenDies,
                },
            ])
        };
        check_reaches((case, Habits::default()), &STARTS_HELD_FOR_EDITS_OF_BOTH);
    }
}

/// Fixed cases that are there for an outside edit that a start of Holon has not
/// read yet, with the spec actions that show this state.
fn unseen_at_a_start() -> Vec<(Case, &'static [&'static str])> {
    let crashed = |edit, at| Step::HolonCrashed { edit, at };
    let late = |edit| Step::Outside {
        edit,
        seen: Seen::Late,
    };
    // Found by the generator: the user takes a paste out of a file that got
    // Holon's owed write after the paste.
    let taken_out: (_, &'static [&'static str]) = (
        vec![
            crashed(Edit::Content { pick: 0 }, CrashAt::BeforeWrite),
            late(OutsideEdit::IdlessHeadline),
            Step::Foreign {
                at_boot: false,
                exit: Exit::TakeOut,
            },
        ],
        &["Boot", "UserEdit", "UserEdit", "Watcher", "UserTakeOut"],
    );
    // The user deletes the new headline of a stopped write, and the next start
    // reads the delete.
    let deleted = [
        CrashAt::BeforeWrite,
        CrashAt::AfterWrite,
        CrashAt::AfterExchange,
        CrashAt::AfterExchangeOfASave,
        CrashAt::BeforeSwapBack,
        CrashAt::AfterBaseSaved,
        CrashAt::BeforeIntentDropped,
    ]
    .map(|at| -> (_, &'static [&'static str]) {
        (
            vec![
                crashed(Edit::NewHeadline, at),
                late(OutsideEdit::Delete { pick: 2 }),
                Step::Crash,
            ],
            &["UserEdit", "Crash", "Boot"],
        )
    });
    [Registered::BeforeBoot, Registered::Live]
        .into_iter()
        .flat_map(|registered| {
            [taken_out.clone()]
                .into_iter()
                .chain(deleted.clone())
                .map(move |(steps, shows)| {
                    let case = Case {
                        registered,
                        ..page_share(steps)
                    };
                    (case, shows)
                })
        })
        .collect()
}

fn check_unseen_at_a_start() {
    for (case, shows) in unseen_at_a_start() {
        let actions = check_fixed(&case, Habits::default(), None).unwrap_or_else(|e| panic!("{e}"));
        assert!(
            actions.windows(shows.len()).any(|w| w == shows),
            "{case:?} did not reach its state: no {shows:?} in {actions:?}"
        );
    }
    print_fixed_cases_time();
}

/// Runs `case`, which is there for the state that `count` counts.
fn check_reaches((case, habits): (Case, Habits), count: &AtomicUsize) {
    check_fixed(&case, habits, Some(count)).unwrap_or_else(|e| panic!("{e}"));
}

fn stays_open_then_edit(fault: OpenFault, edited: EditedNow, then: AfterFault) -> Vec<Step> {
    vec![
        Step::ExchangeStaysOpen {
            fault,
            edited,
            then,
        },
        Step::Holon(Edit::Content { pick: 1 }),
    ]
}

/// Each way an exchange stays open, with each end of it.
fn open_exchanges() -> Vec<(Case, Habits)> {
    let mut unedited: Vec<Vec<Step>> = Vec::new();
    for fault in OpenFault::ALL {
        for then in AfterFault::ALL {
            // Without an edit this read has nothing that the store can refuse.
            if then != AfterFault::ReadFailsThenCrash {
                unedited.push(stays_open_then_edit(fault, EditedNow::Nothing, then));
            }
        }
    }
    with_one_and_two_names(unedited)
}

/// As [`open_exchanges`], with a newer save of the user on the page. The second
/// name plays no part in it.
fn open_exchanges_under_an_edit() -> Vec<(Case, Habits)> {
    let mut cases = Vec::new();
    for fault in OpenFault::EACH {
        for edited in [EditedNow::AnotherBlock, EditedNow::SameBlock] {
            for then in AfterFault::ALL {
                let steps = stays_open_then_edit(fault, edited, then);
                cases.push((page_share(steps), Habits::default()));
            }
        }
    }
    // The second save is on a page that lacks the block Holon still owes.
    let owes = Step::HolonCrashed {
        edit: Edit::NewHeadline,
        at: CrashAt::BeforeWrite,
    };
    for then in AfterFault::ALL {
        let mut steps = stays_open_then_edit(OpenFault::Copy, EditedNow::AnotherBlock, then);
        steps.insert(0, owes.clone());
        cases.push((page_share(steps), Habits::default()));
    }
    cases
}

fn static_cases() -> Vec<Case> {
    use OutsideEdit as O;
    let outside = |edit, seen| Step::Outside { edit, seen };
    [Registered::BeforeBoot, Registered::Live]
        .into_iter()
        .flat_map(|registered| {
            [
                vec![Step::Holon(Edit::Content { pick: 0 })],
                vec![Step::Holon(Edit::NewHeadline)],
                // The card's red-first case: an outside edit, its watcher
                // event, then a Holon edit of another block.
                vec![
                    outside(O::Content { pick: 0 }, Seen::Watch),
                    Step::Holon(Edit::Content { pick: 1 }),
                ],
                // Holon's next write is the first to see the outside edit.
                vec![
                    outside(O::Content { pick: 0 }, Seen::Late),
                    Step::Holon(Edit::Content { pick: 1 }),
                ],
                // An edit made while Holon is closed.
                vec![outside(O::Content { pick: 0 }, Seen::Late), Step::Restart],
                // A foreign id holds the mount file, at runtime
                // and at boot, also with an unseen edit before it.
                vec![
                    Step::Foreign {
                        at_boot: false,
                        exit: Exit::TakeOut,
                    },
                    Step::Holon(Edit::Content { pick: 0 }),
                ],
                vec![
                    outside(O::Content { pick: 1 }, Seen::Late),
                    Step::Foreign {
                        at_boot: true,
                        exit: Exit::TakeOut,
                    },
                ],
                // Each publish of a paste, held at run time and
                // at boot, then edited by Holon; the cut read in before the
                // publish is the order the lead fixed.
                vec![
                    Step::Foreign {
                        at_boot: false,
                        exit: Exit::PublishCopy,
                    },
                    Step::Holon(Edit::Content { pick: 2 }),
                ],
                vec![
                    Step::Foreign {
                        at_boot: true,
                        exit: Exit::PublishCopy,
                    },
                    Step::Holon(Edit::Content { pick: 2 }),
                ],
                vec![
                    Step::Foreign {
                        at_boot: false,
                        exit: Exit::PublishCut,
                    },
                    Step::Holon(Edit::Content { pick: 2 }),
                ],
                vec![
                    Step::Foreign {
                        at_boot: true,
                        exit: Exit::PublishCut,
                    },
                    Step::Holon(Edit::Content { pick: 2 }),
                ],
                vec![
                    Step::Foreign {
                        at_boot: false,
                        exit: Exit::PublishAfterCutSeen,
                    },
                    Step::Holon(Edit::Content { pick: 2 }),
                ],
                vec![
                    Step::Foreign {
                        at_boot: true,
                        exit: Exit::PublishAfterCutSeen,
                    },
                    Step::Holon(Edit::Content { pick: 2 }),
                ],
                // Each exit that writes the render over the held file, at run
                // time and at boot.
                // Found by the generator: the exit also takes an unseen
                // outside edit of the held file.
                vec![
                    outside(O::Content { pick: 0 }, Seen::Late),
                    Step::Foreign {
                        at_boot: false,
                        exit: Exit::Discard,
                    },
                ],
                vec![
                    Step::Foreign {
                        at_boot: false,
                        exit: Exit::Discard,
                    },
                    Step::Holon(Edit::Content { pick: 2 }),
                ],
                vec![
                    Step::Foreign {
                        at_boot: true,
                        exit: Exit::Discard,
                    },
                    Step::Holon(Edit::Content { pick: 2 }),
                ],
                vec![
                    Step::Foreign {
                        at_boot: false,
                        exit: Exit::Keep,
                    },
                    Step::Holon(Edit::Content { pick: 2 }),
                ],
                vec![
                    Step::Foreign {
                        at_boot: true,
                        exit: Exit::Keep,
                    },
                    Step::Holon(Edit::Content { pick: 2 }),
                ],
                // Found by the generator: a second paste whose source page's
                // file a first paste wrote is a copy, not a cut.
                vec![
                    Step::Foreign {
                        at_boot: false,
                        exit: Exit::PublishCopy,
                    },
                    Step::Foreign {
                        at_boot: false,
                        exit: Exit::TakeOut,
                    },
                ],
                // Found by the generator: a publish reads an unseen headline in
                // and gives it an id, so the user's next edit can name it.
                vec![
                    outside(O::IdlessHeadline, Seen::Late),
                    Step::Foreign {
                        at_boot: false,
                        exit: Exit::PublishCopy,
                    },
                    outside(O::Delete { pick: 2 }, Seen::Watch),
                ],
                vec![
                    outside(O::IdlessHeadline, Seen::Late),
                    Step::Foreign {
                        at_boot: false,
                        exit: Exit::PublishCopy,
                    },
                    outside(O::Content { pick: 2 }, Seen::Watch),
                ],
                // Found by the generator: an unseen outside edit and a Holon
                // edit of the same block after a restart race by the 3-way
                // rule, as on an ordinary file.
                vec![
                    outside(O::Content { pick: 0 }, Seen::Late),
                    Step::Holon(Edit::Content { pick: 0 }),
                ],
                vec![outside(O::IdlessHeadline, Seen::Watch)],
                vec![
                    outside(O::Delete { pick: 1 }, Seen::Watch),
                    Step::Holon(Edit::NewHeadline),
                ],
                vec![
                    outside(O::Move { pick: 0 }, Seen::Watch),
                    Step::Holon(Edit::Content { pick: 1 }),
                ],
                // Edits made while Holon is closed, seen by the boot after a
                // crash that recorded no hashes.
                vec![
                    Step::Holon(Edit::NewHeadline),
                    outside(O::Move { pick: 0 }, Seen::Late),
                    outside(O::IdlessHeadline, Seen::Late),
                    Step::Crash,
                ],
                vec![
                    outside(O::Delete { pick: 0 }, Seen::Late),
                    Step::Restart,
                    Step::Holon(Edit::Content { pick: 0 }),
                ],
                // The file system refuses the exchange: the file keeps its
                // bytes, the refusal shows, and the next write lifts it.
                vec![
                    Step::HolonRefused(Edit::Content { pick: 0 }),
                    Step::Holon(Edit::Content { pick: 1 }),
                ],
                vec![
                    Step::HolonRefused(Edit::NewHeadline),
                    outside(O::Content { pick: 1 }, Seen::Watch),
                    Step::Restart,
                ],
                // The user saves while Holon's write is open: the save goes
                // back on disk and is read in.
                vec![Step::HolonRaced {
                    edit: Edit::Content { pick: 0 },
                    save: O::Content { pick: 1 },
                    again: None,
                }],
                // The save changes the headline that Holon writes.
                vec![Step::HolonRaced {
                    edit: Edit::Content { pick: 0 },
                    save: O::Content { pick: 0 },
                    again: None,
                }],
                // A TLC trace: the user saves before the exchange and again
                // over Holon's text before the swap back. The older save is
                // read in, the newer one is kept in a copy.
                vec![Step::HolonRaced {
                    edit: Edit::Content { pick: 0 },
                    save: O::Content { pick: 1 },
                    again: Some(O::Content { pick: 2 }),
                }],
                vec![
                    Step::HolonRaced {
                        edit: Edit::NewHeadline,
                        save: O::Delete { pick: 0 },
                        again: None,
                    },
                    Step::Holon(Edit::Content { pick: 1 }),
                ],
                // Found by the generator: the user deletes the headline that
                // the cut write added.
                vec![
                    Step::HolonRaced {
                        edit: Edit::NewHeadline,
                        save: O::Move { pick: 0 },
                        again: None,
                    },
                    Step::HeldAfterCrash {
                        closed: Closed::Edited(O::Delete { pick: 3 }),
                        twice: false,
                        exit: Exit::Discard,
                        write: ExitWrite::Lands,
                    },
                ],
                // Found by the generator: the user deletes the headline that
                // an earlier refused write owes and the cut write added.
                vec![
                    Step::Holon(Edit::NewHeadline),
                    Step::HolonRefused(Edit::NewHeadline),
                    Step::HeldAfterCrash {
                        closed: Closed::EditedBesideNoSlot(O::Delete { pick: 3 }),
                        twice: false,
                        exit: Exit::Discard,
                        write: ExitWrite::Lands,
                    },
                ],
                // The user deletes the headline whose owed text the cut write
                // wrote.
                vec![
                    Step::HolonRefused(Edit::Content { pick: 0 }),
                    Step::HeldAfterCrash {
                        closed: Closed::Edited(O::Delete { pick: 0 }),
                        twice: false,
                        exit: Exit::Keep,
                        write: ExitWrite::Lands,
                    },
                ],
                // Found by the generator: a move after a refused exchange
                // moves the headline in a file that lacks Holon's edit.
                vec![
                    Step::HolonRefused(Edit::NewHeadline),
                    outside(O::Move { pick: 0 }, Seen::Watch),
                ],
                // Found by the generator: the file wins Holon's edit of a block
                // the user deleted unseen, so the crash finds no write.
                vec![
                    outside(O::Delete { pick: 0 }, Seen::Late),
                    Step::HolonCrashed {
                        edit: Edit::Content { pick: 2 },
                        at: CrashAt::BeforeWrite,
                    },
                ],
                // Found by the generator: with every headline deleted, Holon's
                // content edit makes a new headline.
                vec![
                    outside(O::Delete { pick: 0 }, Seen::Watch),
                    outside(O::Delete { pick: 0 }, Seen::Watch),
                    Step::HolonCrashed {
                        edit: Edit::Content { pick: 0 },
                        at: CrashAt::BeforeWrite,
                    },
                ],
                // Found by the generator: after a refused exchange the save's
                // pick names another headline in each file.
                vec![
                    Step::HolonRefused(Edit::NewHeadline),
                    Step::HolonRaced {
                        edit: Edit::Content { pick: 0 },
                        save: O::Delete { pick: 2 },
                        again: None,
                    },
                ],
                // Found by the generator: the file wins a raced edit, so
                // there is no write to refuse.
                vec![
                    outside(O::Content { pick: 1 }, Seen::Late),
                    Step::HolonRefused(Edit::Content { pick: 1 }),
                ],
                // Found by the generator: the file wins a raced edit, so
                // there is no write for the user's save to race.
                vec![
                    outside(O::Content { pick: 2 }, Seen::Late),
                    Step::HolonRaced {
                        edit: Edit::Content { pick: 0 },
                        save: O::Content { pick: 0 },
                        again: None,
                    },
                ],
                // Found by the generator:
                // the file wins Holon's edit of the block the user changed
                // unseen, and the user's id-less headline still owes a write,
                // so the crash fires after the store took the file's text.
                vec![
                    outside(O::Delete { pick: 0 }, Seen::Watch),
                    outside(O::Content { pick: 0 }, Seen::Late),
                    outside(O::Move { pick: 0 }, Seen::Late),
                    Step::HolonCrashed {
                        edit: Edit::Content { pick: 0 },
                        at: CrashAt::BeforeWrite,
                    },
                ],
                // Found by the generator: the user deletes Holon's new
                // headline, then Holon crashes. The written bytes must be the
                // base the boot diffs the file against.
                vec![
                    Step::Holon(Edit::NewHeadline),
                    outside(O::Delete { pick: 2 }, Seen::Late),
                    Step::Crash,
                ],
                // Found by the generator: the second move undoes the first
                // unseen one, so the file is back at its Base bytes.
                vec![
                    outside(O::Move { pick: 0 }, Seen::Late),
                    outside(O::Move { pick: 0 }, Seen::Watch),
                ],
                // Found by the generator: the save inside the exchange
                // deletes Holon's new headline, so the file is back at its
                // Base bytes between the exchange and the swap back.
                vec![Step::HolonRaced {
                    edit: Edit::NewHeadline,
                    save: O::Content { pick: 0 },
                    again: Some(O::Delete { pick: 2 }),
                }],
            ]
            .into_iter()
            .chain(
                [
                    CrashAt::BeforeWrite,
                    CrashAt::AfterWrite,
                    CrashAt::AfterExchange,
                    CrashAt::AfterExchangeOfASave,
                    CrashAt::BeforeSwapBack,
                    CrashAt::AfterBaseSaved,
                    CrashAt::BeforeIntentDropped,
                ]
                .into_iter()
                .map(|at| {
                    vec![Step::HolonCrashed {
                        edit: Edit::Content { pick: 0 },
                        at,
                    }]
                }),
            )
            .map(move |steps| Case {
                kind: MountKind::PageShare,
                registered,
                start: Start::FileOnDisk,
                steps,
            })
            .chain([
                Case {
                    kind: MountKind::PageShare,
                    registered,
                    start: Start::StoreOnly,
                    steps: vec![],
                },
                Case {
                    kind: MountKind::PageShare,
                    registered,
                    start: Start::StoreOnly,
                    steps: vec![
                        outside(O::Content { pick: 0 }, Seen::Watch),
                        Step::Holon(Edit::Content { pick: 1 }),
                    ],
                },
                Case {
                    kind: MountKind::PageShare,
                    registered,
                    start: Start::StoreOnly,
                    steps: vec![Step::HeldAfterCrash {
                        closed: Closed::SwapBackDied,
                        twice: false,
                        exit: Exit::Discard,
                        write: ExitWrite::Lands,
                    }],
                },
                // Holon dies in the exit's write to a page that it created
                // itself (found by the generator).
                Case {
                    kind: MountKind::PageShare,
                    registered,
                    start: Start::StoreOnly,
                    steps: vec![Step::ForeignExitCut {
                        at_boot: false,
                        exit: Exit::Discard,
                        write: ExitWrite::Dies,
                    }],
                },
            ])
            // A title edit seen by its watcher event, then one Holon's next
            // write finds: refused for a block share's container, read
            // in for a page share.
            .chain(
                [MountKind::PageShare, MountKind::BlockShare].map(|kind| Case {
                    kind,
                    registered,
                    start: Start::FileOnDisk,
                    steps: vec![
                        outside(O::Title, Seen::Watch),
                        outside(O::Title, Seen::Late),
                        Step::Holon(Edit::Content { pick: 1 }),
                    ],
                }),
            )
            // A second cut: its source file held the block before the cut
            // (found by the generator).
            .chain([Case {
                kind: MountKind::PageShare,
                registered,
                start: Start::FileOnDisk,
                steps: vec![
                    Step::Foreign {
                        at_boot: false,
                        exit: Exit::PublishCut,
                    },
                    Step::Foreign {
                        at_boot: false,
                        exit: Exit::PublishCut,
                    },
                ],
            }])
            // One read meets a title edit and a content edit: the title is
            // refused, the content read in (a refused title never holds
            // the whole file).
            .chain(
                [MountKind::PageShare, MountKind::BlockShare].map(|kind| Case {
                    kind,
                    registered,
                    start: Start::FileOnDisk,
                    steps: vec![
                        outside(O::Title, Seen::Late),
                        outside(O::Content { pick: 0 }, Seen::Watch),
                    ],
                }),
            )
            // Found by the generator: a refused exchange meets an unseen
            // container title edit, so the file keeps the user's title.
            .chain([Case {
                kind: MountKind::BlockShare,
                registered,
                start: Start::FileOnDisk,
                steps: vec![
                    outside(O::Title, Seen::Late),
                    Step::HolonRefused(Edit::Content { pick: 0 }),
                ],
            }])
            // Found by the generator: the mount's boot writes the render
            // over a refused title, the ordinary file still owes its write,
            // so the user appends a headline to two different files.
            .chain([Case {
                kind: MountKind::BlockShare,
                registered,
                start: Start::FileOnDisk,
                steps: vec![
                    outside(O::Title, Seen::Late),
                    Step::HolonCrashed {
                        edit: Edit::NewHeadline,
                        at: CrashAt::BeforeWrite,
                    },
                    Step::HolonRaced {
                        edit: Edit::Content { pick: 0 },
                        save: O::IdlessHeadline,
                        again: None,
                    },
                ],
            }])
            // After a save on two different files, a crash leaves a write
            // owed: the store holds a block its file does not yet.
            .chain([Case {
                kind: MountKind::BlockShare,
                registered,
                start: Start::FileOnDisk,
                steps: vec![
                    outside(O::Title, Seen::Late),
                    Step::HolonCrashed {
                        edit: Edit::NewHeadline,
                        at: CrashAt::BeforeWrite,
                    },
                    Step::HolonRaced {
                        edit: Edit::Content { pick: 0 },
                        save: O::IdlessHeadline,
                        again: None,
                    },
                    Step::HolonCrashed {
                        edit: Edit::NewHeadline,
                        at: CrashAt::BeforeWrite,
                    },
                ],
            }])
        })
        .collect()
}

/// The boot's scan of the page's file, and of the user's file at the name of a
/// new title, as the file-sync task runs it; what the scan made of the page's
/// file, when it exists.
async fn scan(
    controller: &mut FileSyncController,
    v: &Vault,
) -> Result<Option<anyhow::Result<IngestOutcome>>, String> {
    controller
        .initialize()
        .await
        .map_err(|e| format!("initialize: {e:#}"))?;
    controller.begin_initial_scan();
    // The page's own file has that name once it moved there.
    let [first, last] = NEW_TITLES.map(|title| {
        let file = v.path.with_file_name(format!("{title}.org"));
        (file != v.path && file.exists()).then_some(file)
    });
    if let Some(first) = first {
        // The page's own file is the oracle: what this one gives is judged by
        // `the_held_file_stays_the_home`.
        let _ = controller.on_file_changed(&first).await;
    }
    let mut seen = match v.path.exists() {
        true => Some(controller.on_file_changed(&v.path).await),
        false => None,
    };
    if let Some(last) = last {
        let _ = controller.on_file_changed(&last).await;
    }
    for file in controller.take_waiting_files() {
        let read = controller.on_file_changed(&file).await;
        if file == v.path {
            seen = Some(read);
        }
    }
    controller
        .finish_initial_scan(30_000)
        .await
        .map_err(|e| format!("finish the scan: {e:#}"))?;
    controller
        .materialize_missing_page_files()
        .await
        .map_err(|e| format!("the boot's sweep of pages without a file: {e:#}"))?;
    Ok(seen)
}

/// A boot that reads the file in.
async fn boot_scan(controller: &mut FileSyncController, v: &Vault) -> Result<(), String> {
    match scan(controller, v).await? {
        None | Some(Ok(IngestOutcome::Ingested)) => Ok(()),
        Some(Ok(outcome)) => Err(format!("scan {}: {outcome:?}", v.path.display())),
        Some(Err(e)) => Err(format!("scan {}: {e:#}", v.path.display())),
    }
}

/// Why the controller holds the file it saw.
fn held_cause(seen: anyhow::Result<IngestOutcome>) -> Result<holon_filesystem::HeldCause, String> {
    let err = match seen {
        Ok(outcome) => return Err(format!("the file was not held: {outcome:?}")),
        Err(e) => e,
    };
    err.downcast_ref::<holon_filesystem::AdapterRefusal>()
        .and_then(|r| r.reason.downcast_ref::<holon_filesystem::ShareFileHeld>())
        .map(|held| held.cause.clone())
        .ok_or_else(|| format!("not a hold: {err:#}"))
}

/// The file is held because the user edited `block` after a write of Holon that
/// a crash cut.
fn ambiguous_for(seen: anyhow::Result<IngestOutcome>, block: &EntityUri) -> Result<(), String> {
    let cause = format!("{:?}", held_cause(seen)?);
    match cause.starts_with("CrashWriteAmbiguous") && cause.contains(block.as_str()) {
        true => Ok(()),
        false => Err(format!("the hold names {cause}, not {block}")),
    }
}

/// The controller read the file in.
fn ingested(seen: anyhow::Result<IngestOutcome>, what: &str) -> Result<(), String> {
    match seen.map_err(|e| format!("{what}: {e:#}"))? {
        IngestOutcome::Ingested => Ok(()),
        outcome => Err(format!("{what}: {outcome:?}")),
    }
}

fn doc_children(v: &Vault) -> Vec<Block> {
    let doc = EntityUri::block(DOC_ID);
    let ids = v
        .children
        .lock()
        .unwrap()
        .get(&doc)
        .cloned()
        .unwrap_or_default();
    let store = v.store.lock().unwrap();
    ids.iter()
        .map(|id| {
            store
                .get(id)
                .unwrap_or_else(|| panic!("child {id} of {doc} is not stored"))
                .clone()
        })
        .collect()
}

fn holon_headline_id(i: usize) -> EntityUri {
    EntityUri::block(&format!("20260908T0901{i:02}"))
}

/// A Holon edit: the store takes it, then write-back gets its block change.
/// Gives the edited block and its text. A content edit of a document without
/// blocks has no target: it adds a headline instead.
async fn apply(
    controller: &mut FileSyncController,
    v: &Vault,
    i: usize,
    edit: &Edit,
) -> Result<(EntityUri, String), String> {
    let doc = EntityUri::block(DOC_ID);
    let siblings = doc_children(v);
    let (block, prev) = match edit {
        Edit::Content { pick } if !siblings.is_empty() => {
            let at = pick % siblings.len();
            let mut block = siblings[at].clone();
            block.content = format!("edit {i}");
            v.store
                .lock()
                .unwrap()
                .insert(block.id.clone(), block.clone());
            (block, at.checked_sub(1).map(|p| siblings[p].id.clone()))
        }
        Edit::Content { .. } | Edit::NewHeadline => {
            let mut block = Block::new_text(holon_headline_id(i), doc.clone(), format!("new {i}"));
            block.set_property("shared-tree-id", "stid-1625");
            v.put(block.clone());
            (block, siblings.last().map(|b| b.id.clone()))
        }
    };
    let edited = (block.id.clone(), block.content.clone());
    controller
        .seed_holder_from_authority(&doc)
        .await
        .map_err(|e| format!("seed the holder: {e:#}"))?;
    controller
        .on_block_changed(&doc, &BlockDelta::Upsert { block, prev })
        .await
        .map_err(|e| format!("edit {i} {edit:?}: {e:#}"))?;
    Ok(edited)
}

/// The file's text split at its headlines: the text before the first one, and
/// one chunk per headline.
fn headline_chunks(text: &str) -> (String, Vec<String>) {
    let mut head = String::new();
    let mut chunks: Vec<String> = Vec::new();
    for line in text.split_inclusive('\n') {
        if line.starts_with("* ") {
            chunks.push(String::new());
        }
        match chunks.last_mut() {
            Some(chunk) => chunk.push_str(line),
            None => head.push_str(line),
        }
    }
    (head, chunks)
}

fn chunk_id(chunk: &str) -> Option<EntityUri> {
    chunk
        .lines()
        .find_map(|l| l.trim().strip_prefix(":ID:"))
        .map(|id| EntityUri::block(id.trim()))
}

/// The headline `id` of `text`, without the blank lines after it.
fn chunk_of(text: &str, id: &EntityUri) -> Option<String> {
    let chunks = headline_chunks(text).1;
    let chunk = chunks.iter().find(|c| chunk_id(c).as_ref() == Some(id))?;
    Some(chunk.trim_end().to_string())
}

fn headline_text(chunk: &str) -> String {
    let line = chunk.lines().next().expect("a chunk starts at a headline");
    line.trim_start_matches("* ").to_string()
}

/// What the store must hold once the controller has seen an outside edit.
/// `was` is the headline the edit replaced or removed: a block Holon changed
/// to another text stays, and a condition names it.
#[derive(Clone, Debug)]
enum Expect {
    Content {
        id: EntityUri,
        text: String,
        was: String,
    },
    Exists {
        text: String,
    },
    Gone {
        id: EntityUri,
        was: String,
    },
    /// `id` comes after `prev` among the document's blocks.
    After {
        id: EntityUri,
        prev: EntityUri,
    },
    /// The page's title is `text`.
    Title {
        text: String,
    },
    /// A block share's container title stays `line` (the render's title
    /// line) and the refusal is disclosed for `path`, the file the user
    /// edited: a new title can move it later. The file holds `line` again once
    /// an exchange ran after the edit (`exchanges` passed `at`): a refusal
    /// blocks every write.
    TitleKept {
        line: Option<String>,
        path: PathBuf,
        at: usize,
        exchanges: Arc<AtomicUsize>,
    },
}

impl Expect {
    fn block(&self) -> Option<&EntityUri> {
        match self {
            Expect::Content { id, .. } | Expect::Gone { id, .. } | Expect::After { id, .. } => {
                Some(id)
            }
            Expect::Exists { .. } | Expect::Title { .. } | Expect::TitleKept { .. } => None,
        }
    }

    fn mentions(&self, block: &EntityUri) -> bool {
        self.block() == Some(block) || matches!(self, Expect::After { prev, .. } if prev == block)
    }

    fn is_title(&self) -> bool {
        matches!(self, Expect::Title { .. } | Expect::TitleKept { .. })
    }
}

/// A user's save of the file outside Holon, as an editor writes it. Gives
/// what the store must hold once the controller has seen it.
fn edit_outside(path: &Path, i: usize, edit: &OutsideEdit) -> Result<Expect, String> {
    let (expect, text) = edited(&read_page(path)?, i, edit);
    std::fs::write(path, text).map_err(|e| format!("write the outside edit: {e}"))?;
    Ok(expect)
}

/// `disk` with `edit` in it, and what the store must hold once the controller
/// has seen it.
fn edited(disk: &str, i: usize, edit: &OutsideEdit) -> (Expect, String) {
    let (head, mut chunks) = headline_chunks(disk);
    let with_id: Vec<usize> = (0..chunks.len())
        .filter(|&c| chunk_id(&chunks[c]).is_some())
        .collect();
    let text = format!("outside {i}");
    let expect = match edit {
        OutsideEdit::Title => {
            let line = format!("#+TITLE: {text}\n");
            let mut lines: Vec<&str> = head.split_inclusive('\n').collect();
            match lines.iter().position(|l| l.starts_with("#+TITLE:")) {
                Some(at) => lines[at] = &line,
                None => lines.push(&line),
            }
            let head = lines.concat();
            return (Expect::Title { text }, format!("{head}{}", chunks.concat()));
        }
        OutsideEdit::Content { pick } if !with_id.is_empty() => {
            let c = with_id[pick % with_id.len()];
            let chunk = &chunks[c];
            let first = chunk.find('\n').map_or(chunk.len(), |n| n + 1);
            let id = chunk_id(chunk).expect("picked among headlines with an id");
            let was = headline_text(chunk);
            chunks[c] = format!("* {text}\n{}", &chunk[first..]);
            Expect::Content { id, text, was }
        }
        OutsideEdit::Delete { pick } if !with_id.is_empty() => {
            let c = with_id[pick % with_id.len()];
            let id = chunk_id(&chunks[c]).expect("picked among headlines with an id");
            let was = headline_text(&chunks.remove(c));
            Expect::Gone { id, was }
        }
        // A move needs another identified headline to land after.
        OutsideEdit::Move { pick } if with_id.len() >= 2 => {
            let c = with_id[pick % (with_id.len() - 1)];
            let moved = chunks.remove(c);
            let id = chunk_id(&moved).expect("picked among headlines with an id");
            let prev = chunks
                .iter()
                .rev()
                .find_map(|chunk| chunk_id(chunk))
                .expect("another headline with an id stays");
            chunks.push(moved);
            Expect::After { id, prev }
        }
        // A file without enough identified headlines has no target for a
        // content edit, a delete or a move: the user adds a headline instead.
        OutsideEdit::Content { .. }
        | OutsideEdit::Delete { .. }
        | OutsideEdit::Move { .. }
        | OutsideEdit::IdlessHeadline => {
            chunks.push(format!("* {text}\n"));
            Expect::Exists { text }
        }
    };
    (expect, format!("{head}{}", chunks.concat()))
}

/// Holon changed `block` from `was`, the text on disk, and the `notice` for
/// `block` says so. The harness wires no text merger, so two changes of one
/// text are a conflict here.
fn holon_change_stands(v: &Vault, block: &Block, was: &str, notice: &str) -> bool {
    let by_holon = ["edit ", "peer "]
        .iter()
        .any(|p| block.content.starts_with(p));
    by_holon
        && block.content != was
        && v.disclosures
            .calls()
            .contains(&format!("{notice} {}", block.id))
}

fn holds(v: &Vault, expect: &Expect) -> Result<(), String> {
    let children = doc_children(v);
    let ok = match expect {
        Expect::Content { id, text, was } => children.iter().any(|b| {
            b.id == *id && (b.content == *text || holon_change_stands(v, b, was, "overruled"))
        }),
        Expect::Exists { text } => children.iter().any(|b| b.content == *text),
        Expect::Gone { id, was } => match v.store.lock().unwrap().get(id) {
            Some(b) => holon_change_stands(v, b, was, "put back"),
            None => true,
        },
        Expect::After { id, prev } => {
            let at = |want: &EntityUri| children.iter().position(|b| b.id == *want);
            matches!((at(prev), at(id)), (Some(p), Some(i)) if p < i)
        }
        Expect::Title { text } => title_line(&render(v)?) == Some(format!("#+TITLE: {text}")),
        Expect::TitleKept {
            line,
            path,
            at,
            exchanges,
        } => {
            let disk = std::fs::read_to_string(&v.path).map_err(|e| format!("read: {e}"))?;
            let refused = format!(
                "container title refused {} {}",
                path.display(),
                EntityUri::block(DOC_ID)
            );
            let exchanged = exchanges.load(Ordering::SeqCst) > *at;
            title_line(&render(v)?) == *line
                && (!exchanged || title_line(&disk) == *line)
                && v.disclosures.calls().contains(&refused)
        }
    };
    if ok {
        return Ok(());
    }
    let store: Vec<(String, String)> = children
        .iter()
        .map(|b| (b.id.as_str().to_string(), b.content.clone()))
        .collect();
    let disk = std::fs::read_to_string(&v.path).unwrap_or_else(|e| format!("<unreadable: {e}>"));
    let render = render(v).unwrap_or_else(|e| format!("<no render: {e}>"));
    Err(format!(
        "the outside edit {expect:?} is not in the store.\n--- store\n{store:?}\n--- render\n\
         {render}\n--- disk\n{disk}\n--- disclosures\n{:?}",
        v.disclosures.calls()
    ))
}

fn title_line(text: &str) -> Option<String> {
    text.lines()
        .find(|l| l.starts_with("#+TITLE:"))
        .map(str::to_string)
}

/// The render can drop a block as the disk does, so the file must also hold
/// the edited text itself.
fn text_is_a_headline_on_disk(v: &Vault, text: &str) -> Result<(), String> {
    let disk = std::fs::read_to_string(&v.path).map_err(|e| format!("read: {e}"))?;
    match disk
        .lines()
        .any(|l| l.trim_start_matches('*').trim() == text)
    {
        true => Ok(()),
        false => Err(format!(
            "the edited text {text:?} is no line of the mount file:\n{disk}"
        )),
    }
}

/// The files under `dir` and its subdirectories; none when `dir` is absent.
fn kept_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    if !dir.exists() {
        return Vec::new();
    }
    let mut files = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for entry in std::fs::read_dir(&d).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files
}

/// The store's render of the page.
fn render(v: &Vault) -> Result<String, String> {
    let doc = EntityUri::block(DOC_ID);
    let page = v
        .docs
        .by_id
        .lock()
        .unwrap()
        .get(&doc)
        .cloned()
        .ok_or("the page is not registered")?;
    Ok(OrgFormatAdapter::new()
        .render_document(&page, &doc_children(v), &v.path, &doc)
        .map_err(|e| format!("render {doc}: {e:#}"))?
        .text)
}

fn file_matches_store(v: &Vault) -> Result<(), String> {
    let rendered = render(v)?;
    let disk = std::fs::read_to_string(&v.path).map_err(|e| format!("read: {e}"))?;
    if disk != rendered {
        return Err(format!(
            "the mount file differs from the store's render.\n--- disk\n{disk}\n--- store\n{rendered}"
        ));
    }
    Ok(())
}

/// A controller over the files and store of `v`, as after a restart, with
/// its write-back net.
fn controller(
    v: &Vault,
    fs: &Arc<HarnessFs>,
    mount: &Arc<PageMount>,
) -> (FileSyncController, holon_net_shell::Shell) {
    fs.dead.store(false, Ordering::SeqCst);
    *fs.open_fault.lock().unwrap() = None;
    // Production keeps the aliases in memory, and has a registrar wherever it
    // has a mount registry.
    let aliases = Arc::new(org_vault_double::MapAliasRegistrar::default());
    let net = holon_net_shell::Shell::new(holon_filesystem::writeback_net::net())
        .expect("the write-back net loads");
    let controller = v
        .restart_over(fs.clone())
        .with_mount_registry(mount.clone())
        .with_alias_registrar(aliases)
        .with_writeback_net(net.clone());
    (controller, net)
}

/// One vault of a case: over the mount, or over the same file unregistered.
struct Run {
    v: Vault,
    mount: Arc<PageMount>,
    fs: Arc<HarnessFs>,
    controller: FileSyncController,
    /// The write-back net of `controller`, where the user's exit of a hold
    /// fires.
    net: holon_net_shell::Shell,
    is_mount: bool,
    /// Outside edits the controller has not seen yet.
    unseen: Vec<Expect>,
    /// The number of disclosures before an exchange was refused, until a
    /// later write lifts the refusal.
    swap_refused_at: Option<usize>,
    /// Disclosures before this index belong to a write that died on purpose.
    stalls_from: usize,
    /// Disclosures before this index belong to an earlier start of Holon: a
    /// notice does not outlive its process.
    opened_at: usize,
    /// A refused exchange left the mount file without a write the ordinary
    /// file got, so a later outside edit picks a headline of a different
    /// text; or a discard or keep exit took an unseen edit the ordinary file
    /// ingests: the two stores are no longer compared, each run's own oracle
    /// stays.
    diverged: bool,
    /// Blocks of a Holon write that died before it reached the file: the
    /// store holds them, the file does not yet.
    owed: HashSet<String>,
    /// The twins' stores have their blocks in two orders, so a pick counts
    /// them by id and text: both runs edit the same block.
    reordered: bool,
    user: User,
    /// A new title the first hold of a mount run brings.
    retitled: Option<Retitled>,
    renamed: Option<Renamed>,
    /// The steps that ended since a start of Holon whose render of all pages
    /// did not come yet, with the step of the start.
    render_due: Option<usize>,
    /// The spec trace of a mount run.
    trace: Option<Sink>,
}

impl Run {
    fn name(&self) -> &'static str {
        if self.is_mount {
            "mount"
        } else {
            "ordinary file"
        }
    }

    async fn start(
        kind: MountKind,
        registered: Registered,
        start: Start,
        is_mount: bool,
        habits: Habits,
        trace: Option<Sink>,
    ) -> Result<Run, String> {
        let v = vault();
        let user = User::new(&v, habits);
        let mount = PageMount::new(kind);
        let fs = Arc::new(HarnessFs {
            trace: trace.clone(),
            rows: v.rows.clone().into(),
            ..HarnessFs::default()
        });
        if start != Start::FileOnDisk {
            let mut run =
                Self::start_store_only(v, mount, fs, registered, is_mount, user, habits, trace)
                    .await?;
            if start == Start::StoreOnly {
                run.holon(FIRST_WRITE, &Edit::NewHeadline)
                    .await
                    .map_err(|e| format!("the first write: {e}"))?;
            }
            return Ok(run);
        }
        std::fs::write(&v.path, shared_page_file()).map_err(|e| format!("write: {e}"))?;
        // The life before the share: the file is an ordinary file.
        let (mut controller, mut net) = controller(&v, &fs, &mount);
        boot_scan(&mut controller, &v).await?;
        mount.registered.store(is_mount, Ordering::SeqCst);
        if let Registered::BeforeBoot = registered {
            (controller, net) = self::controller(&v, &fs, &mount);
            boot_scan(&mut controller, &v).await?;
        }
        let run = Run {
            v,
            mount,
            fs,
            controller,
            net,
            is_mount,
            unseen: Vec::new(),
            swap_refused_at: None,
            stalls_from: 0,
            opened_at: 0,
            diverged: false,
            owed: HashSet::new(),
            reordered: false,
            user,
            retitled: habits.retitled.filter(|_| is_mount),
            renamed: None,
            render_due: None,
            trace,
        };
        run.boot_unless_booted();
        Ok(run)
    }

    fn record(&self, f: impl FnOnce(&mut Trace)) {
        if let Some(trace) = &self.trace {
            f(&mut trace.lock().unwrap());
        }
    }

    /// A live registration, or a mount without a file, has no boot of the
    /// mount in the component: the spec's start is its boot.
    fn boot_unless_booted(&self) {
        self.record(|t| {
            if t.is_empty() {
                t.env("Boot");
            }
        });
    }

    /// A peer gives the held page a new title, and the user has a file at the
    /// name this gives.
    async fn retitle_the_held_page(&mut self) -> Result<(), String> {
        let Some(new) = self.retitled.take() else {
            return Ok(());
        };
        let doc = EntityUri::block(DOC_ID);
        let mut page = self.v.docs.by_id.lock().unwrap()[&doc].clone();
        page.content = new.title().to_string();
        self.v
            .docs
            .by_id
            .lock()
            .unwrap()
            .insert(doc.clone(), page.clone());
        self.v.store.lock().unwrap().insert(doc, page);
        let path = self.v.path.with_file_name(format!("{}.org", new.title()));
        let calls = self.v.disclosures.calls().len();
        let file = new.file();
        if let Some(text) = &file {
            std::fs::write(&path, text).map_err(|e| format!("write the user's file: {e}"))?;
            let seen = self.controller.on_file_changed(&path).await;
            let refused = format!("refused {}: ", path.display());
            if !self.v.disclosures.calls()[calls..]
                .iter()
                .any(|c| c.starts_with(&refused))
            {
                return Err(format!(
                    "a second file for the page is not disclosed: {seen:?} {:?}",
                    &self.v.disclosures.calls()[calls..]
                ));
            }
        }
        self.renamed = Some(Renamed {
            path,
            file,
            calls,
            after_a_refusal: self.swap_refused_at.is_some(),
        });
        self.record(|t| t.peer_op());
        self.the_page_changes_nothing_on_disk("while its file is held")
            .await?;
        match self.controller.is_held(&self.v.path) {
            true => Ok(()),
            false => Err("the new title ended the hold".to_string()),
        }
    }

    /// The event of the page's new title reaches Holon `when` it must move no
    /// file.
    async fn the_page_changes_nothing_on_disk(&mut self, when: &str) -> Result<(), String> {
        let doc = EntityUri::block(DOC_ID);
        let block = self.v.store.lock().unwrap()[&doc].clone();
        let page = std::fs::read_to_string(&self.v.path).ok();
        self.controller
            .on_block_changed(&doc, &BlockDelta::Upsert { block, prev: None })
            .await
            .map_err(|e| format!("the new title's event: {e:#}"))?;
        let now = std::fs::read_to_string(&self.v.path).ok();
        if now != page {
            return Err(format!(
                "the page's new title {when} changed its file.\n--- before\n{page:?}\n--- \
                 after\n{now:?}"
            ));
        }
        self.the_held_file_stays_the_home()
    }

    /// The hold ended: the page's file took the name of the new title, when
    /// that was free, and moves once. A file of the user at that name stays,
    /// and the page stays in the file that was held.
    async fn the_hold_ended(&mut self) -> Result<(), String> {
        let Some(new) = &self.renamed else {
            return Ok(());
        };
        if new.file.is_none() {
            let after_a_refusal = new.after_a_refusal;
            let [old, new] = [&self.v.path, &new.path].map(|p| std::fs::read_to_string(p).ok());
            let moved = took_the_new_name(after_a_refusal, old.as_deref(), new.as_deref());
            let known = moved.as_ref().is_err_and(|e| only_stays_after_a_refusal(e));
            for (count, add) in MOVES_AFTER_A_REFUSAL.iter().zip([after_a_refusal, known]) {
                count.fetch_add(usize::from(add), Ordering::SeqCst);
            }
            moved?;
            let moved = self.renamed.take().expect("a new title").path;
            self.v.path.clone_from(&moved);
            self.user.page = moved;
        }
        self.the_page_changes_nothing_on_disk("after its hold")
            .await
    }

    /// Once the page has a new title its file is still the one that was held:
    /// no write of Holon makes, changes or settles the file at the name of
    /// the title.
    fn the_held_file_stays_the_home(&self) -> Result<(), String> {
        let Some(new) = &self.renamed else {
            return Ok(());
        };
        let disk = std::fs::read_to_string(&new.path).ok();
        if disk != new.file {
            return Err(format!(
                "Holon changed {}.\n--- the user's\n{:?}\n--- disk\n{disk:?}\n--- disclosures\n\
                 {:?}",
                new.path.display(),
                new.file,
                &self.v.disclosures.calls()[new.calls..]
            ));
        }
        let path = new.path.display().to_string();
        let settled = [format!("cleared {path} "), format!("recovered {path}")];
        match self.v.disclosures.calls()[new.calls..]
            .iter()
            .find(|c| settled.iter().any(|s| c.starts_with(s)))
        {
            None => Ok(()),
            Some(c) => Err(format!("{c:?}, and two files still claim the page")),
        }
    }

    /// The notice "held" shows for a file if and only if the user can fire an
    /// exit of its hold: the net has the token that an exit consumes, and the
    /// controller still holds the file.
    fn a_held_notice_has_its_exit(&self) -> Result<(), String> {
        let calls = &self.v.disclosures.calls()[self.opened_at..];
        let mut shown = BTreeSet::new();
        for call in calls {
            let mut words = call.split(' ');
            match (words.next(), words.next(), words.next()) {
                (Some("held"), Some(path), _) => shown.insert(path.to_string()),
                (
                    Some("cleared"),
                    Some(path),
                    Some(holon_conditions::ConditionKind::SHARE_FILE_HELD),
                ) => shown.remove(path),
                _ => continue,
            };
        }
        let token = self.net.read(|exec| {
            exec.tokens()
                .token(
                    holon_filesystem::writeback_net::HELD,
                    EntityUri::block(DOC_ID).as_str(),
                )
                .is_some()
        });
        let held = self.controller.is_held(&self.v.path);
        let expected: BTreeSet<String> = token
            .then(|| self.v.path.display().to_string())
            .into_iter()
            .collect();
        let page = BTreeSet::from([self.v.path.display().to_string()]);
        let waits_for_a_write = self.swap_refused_at.is_some()
            && held
            && !token
            && shown == page
            && file_matches_store(&self.v).is_err();
        if waits_for_a_write {
            NOTICES_AFTER_A_REFUSED_WRITE.fetch_add(1, Ordering::SeqCst);
            return Ok(());
        }
        match shown == expected && held == token {
            true => Ok(()),
            false => Err(format!(
                "the notice \"held\" shows for {shown:?}, an exit is enabled: {token}, the file \
                 is held: {held}\n{calls:?}"
            )),
        }
    }

    /// The file row names the page of an open write only: a record left after
    /// it would let the old page file, under its second name, pass at the slot.
    /// Another file's row takes the page, as a write of that row does, while
    /// Holon is closed and the page's exchange is open.
    fn take_the_page_from_its_row(&self) -> Result<(), String> {
        let mut rows = self.v.rows.lock().unwrap();
        let page = Some(EntityUri::block(DOC_ID));
        let taker = rows
            .values()
            .find(|row| row.document_id == page && row.exchange_inode.is_some())
            .cloned()
            .ok_or("premise: no row records the page and its open exchange")?;
        taker.take_page_from(rows.values_mut());
        match rows.values().any(|row| row.document_id == page) {
            true => Err("premise: a row still records the page".to_string()),
            false => Ok(()),
        }
    }

    fn a_landed_write_leaves_no_record(&self) -> Result<(), String> {
        let rows = self.v.rows.lock().unwrap();
        match rows.values().find_map(|row| row.exchange_inode) {
            None => Ok(()),
            Some(inode) => Err(format!("the write landed and its record {inode} stays")),
        }
    }

    fn no_step_reads_as_a_publish(&self) -> Result<(), String> {
        let seen = std::mem::take(&mut *self.fs.false_publishes.lock().unwrap());
        match seen.is_empty() {
            true => Ok(()),
            false => Err(format!("{seen:?}")),
        }
    }

    /// Attaches the component's state to the trace's last step.
    fn observe(&self) -> Result<(), String> {
        if let Some(trace) = &self.trace {
            let mut trace = trace.lock().unwrap();
            let state = crate::share_file_base_trace::observe(
                self.v.path.parent().expect("the vault root"),
                &self.v.path,
                self.controller.is_held(&self.v.path) && !trace.waits_for_the_boot(),
            );
            trace.observed(state)?;
        }
        Ok(())
    }

    /// A Holon edit: a peer's operation reaches the shared document.
    async fn apply(&mut self, i: usize, edit: &Edit) -> Result<(EntityUri, String), String> {
        self.record(|t| t.peer_op());
        let edit = match edit {
            Edit::Content { pick } => Edit::Content {
                pick: self.place_of(*pick),
            },
            Edit::NewHeadline => Edit::NewHeadline,
        };
        apply(&mut self.controller, &self.v, i, &edit).await
    }

    /// The place in this run's store of the block `pick` names in both runs.
    fn place_of(&self, pick: usize) -> usize {
        let blocks = blocks(&self.v);
        if !self.reordered || blocks.is_empty() {
            return pick;
        }
        let mut places: Vec<usize> = (0..blocks.len()).collect();
        places.sort_by_key(|at| &blocks[*at]);
        places[pick % places.len()]
    }

    /// The store holds the shared page and no file exists.
    #[allow(clippy::too_many_arguments)]
    async fn start_store_only(
        v: Vault,
        mount: Arc<PageMount>,
        fs: Arc<HarnessFs>,
        registered: Registered,
        is_mount: bool,
        user: User,
        habits: Habits,
        trace: Option<Sink>,
    ) -> Result<Run, String> {
        std::fs::remove_file(&v.path).map_err(|e| format!("remove: {e}"))?;
        let doc = EntityUri::block(DOC_ID);
        for (i, id) in HEADLINES.iter().enumerate() {
            let mut block =
                Block::new_text(EntityUri::block(id), doc.clone(), format!("Headline {i}"));
            block.set_property("shared-tree-id", "stid-1625");
            v.put(block);
        }
        if let Registered::BeforeBoot = registered {
            mount.registered.store(is_mount, Ordering::SeqCst);
        }
        // The page arrives after the boot, which would write its file.
        let page = v.store.lock().unwrap().remove(&doc);
        let (mut controller, net) = controller(&v, &fs, &mount);
        boot_scan(&mut controller, &v).await?;
        v.store.lock().unwrap().extend(page.map(|page| (doc, page)));
        mount.registered.store(is_mount, Ordering::SeqCst);
        let run = Run {
            v,
            mount,
            fs,
            controller,
            net,
            is_mount,
            unseen: Vec::new(),
            swap_refused_at: None,
            stalls_from: 0,
            opened_at: 0,
            diverged: false,
            owed: HashSet::new(),
            reordered: false,
            user,
            retitled: habits.retitled.filter(|_| is_mount),
            renamed: None,
            render_due: None,
            trace,
        };
        run.boot_unless_booted();
        Ok(run)
    }

    async fn restart(&mut self, clean: bool) -> Result<(), String> {
        self.reopen(clean).await?;
        boot_scan(&mut self.controller, &self.v).await
    }

    /// Holon stops, with the written hashes recorded when `clean`; a new
    /// controller is over the same files and rows.
    async fn reopen(&mut self, clean: bool) -> Result<(), String> {
        if clean {
            self.controller
                .stamp_written_hashes()
                .await
                .map_err(|e| format!("record the written hashes at the stop: {e:#}"))?;
        }
        {
            let rows = self.v.rows.lock().unwrap();
            if rows.is_empty() {
                return Err("the `file` rows are gone at the restart".to_string());
            }
            RESTARTS.fetch_add(1, Ordering::SeqCst);
            if rows.values().any(|row| !row.content_hash.is_empty()) {
                RESTARTS_WITH_A_HASH.fetch_add(1, Ordering::SeqCst);
            }
        }
        self.record(|t| t.env("Crash"));
        self.opened_at = self.v.disclosures.calls().len();
        self.render_due.get_or_insert(0);
        (self.controller, self.net) = controller(&self.v, &self.fs, &self.mount);
        if names(&slot_of(&self.v.path)) > 1 {
            BOOTED_WITH_TWO_NAMES.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    /// What the block feed does after each start: it fills the holder again
    /// and renders all pages.
    async fn render_after_the_start(&mut self) -> Result<(), String> {
        self.render_due = None;
        if self.a_held_notice_has_its_exit().is_err() {
            NOTICES_ENDED_BY_A_RENDER.fetch_add(1, Ordering::SeqCst);
        }
        self.controller.reset_holder();
        self.controller
            .seed_holder_from_authority(&EntityUri::block(DOC_ID))
            .await
            .map_err(|e| format!("seed the holder after the start: {e:#}"))?;
        self.controller
            .re_render_all_tracked(&Default::default())
            .await
            .map_err(|e| format!("the render after the start: {e:#}"))
    }

    /// The checks of a step that also hold while the render of a start is due.
    fn the_step_kept_the_text(&mut self) -> Result<(), String> {
        self.the_held_file_stays_the_home()?;
        self.user.second_name_is_the_users()?;
        self.observe()
    }

    async fn watch(&mut self) -> Result<(), String> {
        self.controller
            .on_file_changed(&self.v.path)
            .await
            .map(|_| ())
            .map_err(|e| format!("watcher event: {e:#}"))
    }

    /// The write that a full slot stopped is owed: a read after its backoff
    /// puts it on the page. The notice of the slot ends with the first read
    /// that finds it empty.
    async fn the_stopped_write_lands(&mut self) -> Result<(), String> {
        let limit = Duration::from_secs(30);
        let start = Instant::now();
        loop {
            self.watch().await?;
            if self.slot_text()?.is_none() && self.a_stall_shows() {
                return Err("the slot is empty and its notice still shows".to_string());
            }
            let Err(differs) = file_matches_store(&self.v) else {
                return Ok(());
            };
            if start.elapsed() > limit {
                return Err(format!(
                    "the stopped write is not on the page after {limit:?}: {differs}"
                ));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The controller has seen every outside edit: each is in the store.
    fn seen_all(&mut self) -> Result<(), String> {
        std::mem::take(&mut self.unseen)
            .iter()
            .try_for_each(|e| holds(&self.v, e))
    }

    fn stalls(&self) -> Result<(), String> {
        let stalls: Vec<String> = self
            .v
            .disclosures
            .calls()
            .into_iter()
            .skip(self.stalls_from)
            .filter(|c| c.starts_with("stalled "))
            .collect();
        match stalls.is_empty() {
            true => Ok(()),
            false => Err(format!("the write-back stalled: {stalls:?}")),
        }
    }

    async fn holon(&mut self, i: usize, edit: &Edit) -> Result<(), String> {
        let (_, text) = self.apply(i, edit).await?;
        self.stalls()?;
        self.seen_all()?;
        file_matches_store(&self.v)?;
        self.a_landed_write_leaves_no_record()?;
        if let Some(at) = self.swap_refused_at.take() {
            let lifted = format!("cleared {} mount-swap-refused", self.v.path.display());
            if !self.v.disclosures.calls()[at..].contains(&lifted) {
                return Err(format!(
                    "the write lifted no refused exchange: {:?}",
                    self.v.disclosures.calls()
                ));
            }
        }
        text_is_a_headline_on_disk(&self.v, &text)
    }

    /// The mount file keeps its bytes, the refusal is disclosed, and the
    /// store holds the edit.
    async fn holon_refused(&mut self, i: usize, edit: &Edit) -> Result<(), String> {
        let before = std::fs::read_to_string(&self.v.path).map_err(|e| format!("read: {e}"))?;
        let calls = self.v.disclosures.calls().len();
        self.fs.refuses_exchange.store(true, Ordering::SeqCst);
        let applied = self.apply(i, edit).await;
        self.fs.refuses_exchange.store(false, Ordering::SeqCst);
        let (_, text) = applied?;
        self.stalls()?;
        self.seen_all()?;
        let after = std::fs::read_to_string(&self.v.path).map_err(|e| format!("read: {e}"))?;
        if after != before {
            return Err(format!(
                "Holon wrote the mount file without an exchange.\n--- before\n{before}\n--- after\n{after}"
            ));
        }
        if file_matches_store(&self.v).is_ok() {
            return Err("the edit left the file equal to the store's render".to_string());
        }
        let refused = format!("swap refused {}", self.v.path.display());
        if !self.v.disclosures.calls()[calls..]
            .iter()
            .any(|c| c.starts_with(&refused))
        {
            return Err(format!(
                "the refused exchange is not disclosed: {:?}",
                self.v.disclosures.calls()
            ));
        }
        self.swap_refused_at = Some(calls);
        self.diverged = true;
        match doc_children(&self.v).iter().any(|b| b.content == text) {
            true => Ok(()),
            false => Err(format!("the store lost the edit {text:?}")),
        }
    }

    /// The user's save survives Holon's write and reaches the store, or a
    /// conflict copy when Holon's edit has the same headline; Holon's edit
    /// stays. A newer save over Holon's text (`again`, only a mount file is
    /// exchanged) is kept in a copy that is disclosed as the user's latest
    /// save.
    async fn holon_raced(
        &mut self,
        i: usize,
        edit: &Edit,
        save: &OutsideEdit,
        again: Option<&OutsideEdit>,
    ) -> Result<(), String> {
        let saved = Arc::new(Mutex::new(None));
        let (user, save, slot) = (self.user.clone(), save.clone(), saved.clone());
        let trace = self.trace.clone();
        *self.fs.save_before_write.lock().unwrap() = Some(Box::new(move || {
            *slot.lock().unwrap() = Some(user.edit(i, &save));
            user_save(&trace, &user);
        }));
        let newer = TextSavedInAWrite::default();
        if let Some(again) = again {
            self.save_over_holons_text(i + 100, again, &newer);
        }
        let calls = self.v.disclosures.calls().len();
        let applied = self.apply(i, edit).await;
        self.fs.save_before_write.lock().unwrap().take();
        self.fs.save_after_exchange.lock().unwrap().take();
        let (_, text) = applied?;
        let expect = saved
            .lock()
            .unwrap()
            .take()
            .ok_or("Holon wrote no file, so the user's save never landed")??;
        if let Some(block) = expect.block() {
            self.unseen.retain(|e| !e.mentions(block));
        }
        self.unseen.push(expect.clone());
        self.stalls()?;
        self.watch().await?;
        self.seen_all()?;
        if let Expect::Content { id, text, .. } = &expect {
            in_the_line_or_a_conflict_copy(self, id, text)?;
        }
        if let Some(newer) = newer.lock().unwrap().take() {
            self.kept_latest_save(&newer?, calls)?;
        }
        match doc_children(&self.v).iter().any(|b| b.content == text) {
            true => Ok(()),
            false => Err(format!("the user's save took Holon's edit {text:?} away")),
        }
    }

    /// A copy under `.holon/kept` holds `newer`, and a disclosure after
    /// `calls` names the file and that copy as the user's latest save.
    fn kept_latest_save(&self, newer: &str, calls: usize) -> Result<(), String> {
        let disclosed = format!("copy kept {} LatestSave: ", self.v.path.display());
        let kept: Vec<String> = self.v.disclosures.calls()[calls..]
            .iter()
            .filter(|c| c.starts_with(&disclosed))
            .cloned()
            .collect();
        let holds = |c: &String| {
            let copies = c[disclosed.len()..].trim_matches(|ch| ch == '[' || ch == ']');
            copies.split(", ").any(|copy| {
                std::fs::read_to_string(copy.trim_matches('"')).is_ok_and(|t| t == newer)
            })
        };
        match kept.iter().any(holds) {
            true => Ok(()),
            false => Err(format!(
                "no copy of the user's latest save is kept and disclosed.\n--- latest save\n\
                 {newer}\n--- disclosures\n{:?}",
                self.v.disclosures.calls()
            )),
        }
    }

    /// A save that went to the slot in another file than the `recorded` one
    /// comes back on the page, and only then Holon's text has a kept copy.
    async fn restart_after_a_cut_write(&mut self, recorded: Option<u64>) -> Result<(), String> {
        let (copies, calls) = (self.kept_copies()?, self.v.disclosures.calls().len());
        let replaced = match recorded {
            Some(recorded) if inode(&slot_of(&self.v.path))? != recorded => {
                Some(read_page(&self.v.path)?)
            }
            _ => None,
        };
        self.restart(false).await?;
        match self.is_mount {
            true => self.has_new_copy(&copies, calls, replaced),
            false => Ok(()),
        }
    }

    /// The crash loses nothing: the store keeps the peer's change of the
    /// block Holon wrote (the boot never reads Holon's own write in as an
    /// outside edit), and every outside edit made before.
    async fn holon_crashed(&mut self, i: usize, edit: &Edit, at: CrashAt) -> Result<(), String> {
        self.fs.wrote_file.store(false, Ordering::SeqCst);
        *self.fs.crash.lock().unwrap() = Some(at);
        let children = doc_children(&self.v);
        let target = match edit {
            Edit::Content { pick } if !children.is_empty() => {
                Some(children[self.place_of(*pick) % children.len()].id.clone())
            }
            _ => None,
        };
        let saved = SavedInAWrite::default();
        let saves = matches!(at, CrashAt::AfterExchangeOfASave | CrashAt::BeforeSwapBack);
        let recorded = match self.is_mount && saves {
            true => Some(inode(&self.v.path)?),
            false => None,
        };
        if saves {
            self.save_in_the_write(i, &saved);
        }
        let applied = self.apply(i, edit).await;
        self.fs.save_before_write.lock().unwrap().take();
        if let Some(expect) = saved.lock().unwrap().take() {
            self.unseen.push(expect?);
        }
        // An ordinary file's write finds the save and does not happen.
        let saved_on_ordinary = !self.is_mount && saves;
        let unwritten = self.fs.crash.lock().unwrap().take();
        if let (Some(at), Ok((id, _))) = (unwritten, &applied) {
            // The 3-way rule decides an edit of a block the user changed
            // unseen, so there may be nothing to write, as in `holon`.
            if self.unseen.iter().any(|e| e.block() == Some(id)) {
                self.unseen.retain(|e| e.block() != Some(id));
                self.stalls()?;
                self.seen_all()?;
                return file_matches_store(&self.v);
            }
            if !saved_on_ordinary {
                return Err(format!("the write never reached {at:?}: {applied:?}"));
            }
        }
        let id =
            match applied {
                Ok((id, _)) if saved_on_ordinary => id,
                Ok(_) => return Err("the write went on after Holon died".to_string()),
                Err(e) if e.contains("[harness] Holon dies here") => match target {
                    // The 3-way rule decided Holon's edit of a block the user
                    // changed unseen before the write that dies: the store
                    // holds its result.
                    Some(id) if self.unseen.iter().any(|e| e.block() == Some(&id)) => {
                        let (won, rest) = std::mem::take(&mut self.unseen)
                            .into_iter()
                            .partition::<Vec<_>, _>(|e| e.block() == Some(&id));
                        self.unseen = rest;
                        won.iter().try_for_each(|e| holds(&self.v, e))?;
                        self.stalls_from = self.v.disclosures.calls().len();
                        self.restart_after_a_cut_write(recorded).await?;
                        return self.seen_all();
                    }
                    Some(id) => doc_children(&self.v)
                        .into_iter()
                        .find(|b| b.id == id && b.content == format!("edit {i}"))
                        .ok_or_else(|| {
                            format!(
                                "the store lost Holon's edit; store {:?}; unseen {:?}; disk {:?}",
                                blocks(&self.v),
                                self.unseen,
                                std::fs::read_to_string(&self.v.path)
                            )
                        })?
                        .id,
                    None => holon_headline_id(i),
                },
                Err(e) => return Err(e),
            };
        if at == CrashAt::BeforeWrite {
            self.owed.insert(id.as_str().to_string());
        }
        self.stalls_from = self.v.disclosures.calls().len();
        let raced = self.unseen.iter().any(|e| e.block() == Some(&id));
        self.unseen.retain(|e| e.block() != Some(&id));
        let peer = format!("peer {i}");
        self.record(|t| t.peer_op());
        {
            let mut store = self.v.store.lock().unwrap();
            let block = store.get_mut(&id).ok_or("the edited block is not stored")?;
            block.content = peer.clone();
        }
        self.restart_after_a_cut_write(recorded).await?;
        self.seen_all()?;
        match raced
            || doc_children(&self.v)
                .iter()
                .any(|b| b.id == id && b.content == peer)
        {
            true => Ok(()),
            false => Err(format!(
                "the boot read Holon's own write in over the peer's {peer:?}: {:?}",
                doc_children(&self.v)
            )),
        }
    }

    async fn step(&mut self, i: usize, step: &Step) -> Result<(), String> {
        match step {
            Step::HolonCrashed { edit, at } => self.holon_crashed(i, edit, *at).await,
            Step::Holon(edit) => self.holon(i, edit).await,
            Step::HolonRefused(edit) if self.is_mount => self.holon_refused(i, edit).await,
            Step::HolonRefused(edit) => self.holon(i, edit).await,
            Step::HolonRaced { edit, save, again } => {
                self.holon_raced(i, edit, save, again.as_ref()).await
            }
            Step::Outside { edit, seen } => {
                let expect = match self.user.edit(i, edit)? {
                    Expect::Title { .. }
                        if self.is_mount && self.mount.kind == MountKind::BlockShare =>
                    {
                        Expect::TitleKept {
                            line: title_line(&render(&self.v)?),
                            path: self.v.path.clone(),
                            at: self.fs.exchanges.load(Ordering::SeqCst),
                            exchanges: self.fs.exchanges.clone(),
                        }
                    }
                    expect => expect,
                };
                user_save(&self.trace, &self.user);
                if let Some(id) = expect.block() {
                    self.unseen.retain(|e| !e.mentions(id));
                }
                if expect.is_title() {
                    self.unseen.retain(|e| !e.is_title());
                }
                self.unseen.push(expect);
                match seen {
                    Seen::Watch => {
                        self.watch().await?;
                        self.seen_all()
                    }
                    Seen::Late => Ok(()),
                }
            }
            Step::Restart | Step::Crash => {
                self.restart(matches!(step, Step::Restart)).await?;
                self.seen_all()
            }
            Step::Foreign { at_boot, exit } => {
                self.foreign(i, *at_boot, *exit, ExitWrite::Lands).await
            }
            Step::ForeignExitCut {
                at_boot,
                exit,
                write,
            } => self.foreign(i, *at_boot, *exit, *write).await,
            Step::HeldAfterCrash {
                closed,
                twice,
                exit,
                write,
            } => {
                self.held_after_crash(i, closed, *twice, *exit, *write)
                    .await
            }
            Step::SlotRefused {
                at_slot,
                blocked,
                dies,
            } => self.slot_refused(i, *at_slot, *blocked, *dies).await,
            Step::ExchangeStaysOpen {
                fault,
                edited,
                then,
            } => self.exchange_stays_open(i, *fault, *edited, *then).await,
        }
    }

    /// The next write of the file meets a save of the user before its
    /// exchange.
    fn save_in_the_write(&self, i: usize, saved: &SavedInAWrite) {
        *self.fs.save_before_write.lock().unwrap() = Some(self.a_save(i, saved, Trace::user_save));
    }

    /// The user saves right after the next exchange of the page; `newer` gets
    /// the text.
    fn save_over_holons_text(&self, i: usize, save: &OutsideEdit, newer: &TextSavedInAWrite) {
        let (user, save, slot) = (self.user.clone(), save.clone(), newer.clone());
        let trace = self.trace.clone();
        *self.fs.save_after_exchange.lock().unwrap() = Some(Box::new(move || {
            // Its own text: the older save's text may be on this block.
            let text = user.edit(i, &save).and_then(|_| read_page(&user.page));
            if let Some(trace) = &trace {
                trace.lock().unwrap().user_save_in_exchange(
                    user.page.parent().expect("the vault root"),
                    &user.page,
                    user.save_by == SaveBy::Rename,
                );
            }
            *slot.lock().unwrap() = Some(text);
        }));
    }

    fn a_save(
        &self,
        i: usize,
        saved: &SavedInAWrite,
        record: fn(&mut Trace, &Path, &Path, bool),
    ) -> Save {
        let (user, slot, trace) = (self.user.clone(), saved.clone(), self.trace.clone());
        Box::new(move || {
            *slot.lock().unwrap() = Some(user.edit(i, &OutsideEdit::IdlessHeadline));
            record_save(&trace, &user, record);
        })
    }

    /// The controller has read every edit in, as a step that judges one open
    /// write by itself needs.
    async fn settle(&mut self) -> Result<(), String> {
        self.watch().await?;
        self.seen_all()?;
        self.swap_refused_at = None;
        Ok(())
    }

    fn slot_text(&self) -> Result<Option<String>, String> {
        let slot = slot_of(&self.v.path);
        match names(&slot) {
            0 => Ok(None),
            _ => read_page(&slot).map(Some),
        }
    }

    /// A write that a crash cut after its exchange, over a page that changed
    /// while Holon was closed: the boot reads the change in and empties the
    /// slot. A mount is held when the user edited the block that the write
    /// added: the hold names that block, changes neither the store nor a text
    /// of the user, and stands on a second boot.
    async fn held_after_crash(
        &mut self,
        i: usize,
        closed: &Closed,
        twice: bool,
        exit: Exit,
        write: ExitWrite,
    ) -> Result<(), String> {
        self.settle().await?;
        let before = read_page(&self.v.path)?;
        let swap_back = matches!(closed, Closed::SwapBackDied) && self.is_mount;
        let saved = SavedInAWrite::default();
        if swap_back {
            self.save_in_the_write(i, &saved);
        }
        self.fs.wrote_file.store(false, Ordering::SeqCst);
        let emptied = matches!(closed, Closed::EditedBesideNoSlot(_));
        *self.fs.crash.lock().unwrap() = Some(match emptied {
            true => CrashAt::AfterSlotEmptied,
            false => CrashAt::AfterExchange,
        });
        match self.apply(i, &Edit::NewHeadline).await {
            Err(e) if e.contains("[harness] Holon dies here") => {}
            applied => return Err(format!("the write went on: {applied:?}")),
        }
        self.stalls_from = self.v.disclosures.calls().len();
        let added = holon_headline_id(i);
        let written = read_page(&self.v.path)?;
        let mut ambiguous = None;
        // ADR 0037, "A crash picks the base per block": without a block that
        // the write added, the page is for that block as if the write did not
        // land, so Holon writes it again.
        let mut comes_back = None;
        match closed {
            Closed::Edited(edit) | Closed::EditedBesideNoSlot(edit) => {
                let expect = self.user.edit(i, edit)?;
                user_save(&self.trace, &self.user);
                let now = read_page(&self.v.path)?;
                if let Some(id) = expect.block() {
                    let [before, written, now] = [&before, &written, &now].map(|t| chunk_of(t, id));
                    if written != before && now == before {
                        comes_back = Some(id.clone());
                    } else if self.is_mount && written != before && now != written {
                        ambiguous = Some(id.clone());
                    }
                }
                if comes_back.is_none() {
                    self.unseen.push(expect);
                }
            }
            Closed::PutBack => {
                self.user.write(&before)?;
                user_save(&self.trace, &self.user);
                comes_back = Some(added.clone());
            }
            Closed::SwapBackDied if self.is_mount => {
                let expect = saved.lock().unwrap().take();
                self.unseen
                    .push(expect.ok_or("the user's save never happened")??);
                self.owed.insert(holon_headline_id(i).as_str().to_string());
                self.reopen(false).await?;
                *self.fs.crash.lock().unwrap() = Some(CrashAt::InTheSwapBackOfTheBoot);
                let scanned = scan(&mut self.controller, &self.v).await;
                if !self.fs.dead.load(Ordering::SeqCst) {
                    return Err(format!("the swap back went on: {scanned:?}"));
                }
                self.record(|t| t.swap_back_died());
            }
            // The mount's user saved on the page as it was before the write.
            Closed::SwapBackDied => {
                self.user.write(&before)?;
                let expect = self.user.edit(i, &OutsideEdit::IdlessHeadline)?;
                self.unseen.push(expect);
                self.owed.insert(added.as_str().to_string());
            }
        }
        let Some(edited) = ambiguous else {
            for _ in 0..=usize::from(twice) {
                self.restart(false).await?;
            }
            self.seen_all()?;
            if let Some(left) = self.slot_text()? {
                return Err(format!("the boot left a file at the slot: {left:?}"));
            }
            return match comes_back {
                Some(id) => self.the_block_stays_deleted(i, &id).await,
                None => Ok(()),
            };
        };
        let (store, page) = (blocks(&self.v), read_page(&self.v.path)?);
        let calls = self.v.disclosures.calls().len();
        for boot in 0..=usize::from(twice) {
            if boot == 1 {
                self.retitle_the_held_page().await?;
            }
            self.reopen(false).await?;
            let seen = scan(&mut self.controller, &self.v)
                .await?
                .ok_or("the page file is gone")?;
            ambiguous_for(seen, &edited)?;
            let slot = self.slot_text()?;
            self.record(Trace::boot_holds);
            if (blocks(&self.v), read_page(&self.v.path)?, &slot)
                != (store.clone(), page.clone(), &None)
            {
                return Err(format!(
                    "the hold changed the store, the page or the slot.\n--- store\n{:?}\n--- \
                     page\n{}\n--- slot\n{slot:?}",
                    blocks(&self.v),
                    read_page(&self.v.path)?
                ));
            }
            self.the_held_file_stays_the_home()?;
        }
        let held = format!("held {} OpenWrite: ", self.v.path.display());
        if !self.v.disclosures.calls()[calls..]
            .iter()
            .any(|c| c.starts_with(&held) && c.contains(edited.as_str()))
        {
            return Err(format!(
                "the hold is not disclosed: {:?}",
                &self.v.disclosures.calls()[calls..]
            ));
        }
        self.retitle_the_held_page().await?;
        if write == ExitWrite::Lands {
            return self.write_over_held(i, exit, &store, &page).await;
        }
        let calls = self.v.disclosures.calls().len();
        let expect = self.exit_cut_short(i, exit, write).await?;
        if !write.stops() {
            self.is_held_again(calls, &held)?;
        }
        let page = with_the_save(page, expect);
        if write.stops() || write == ExitWrite::RacedThenRestarts {
            self.reopen(false).await?;
            let seen = scan(&mut self.controller, &self.v)
                .await?
                .ok_or("the page file is gone")?;
            ambiguous_for(seen, &edited)?;
            self.record(Trace::boot_holds);
        }
        self.still_holds(exit, &page)?;
        self.write_over_held(i, exit, &store, &page).await
    }

    /// The block that Holon wrote again after a cut write: the user deletes it
    /// once more, and it stays away, also after a boot.
    async fn the_block_stays_deleted(&mut self, i: usize, id: &EntityUri) -> Result<(), String> {
        let written = |run: &Run| Ok::<_, String>(ids_on_disk(&run.v)?.contains(&id.to_string()));
        self.apply(i + 70, &Edit::Content { pick: 0 }).await?;
        if !written(self)? {
            return Err(format!("Holon did not write {id} again"));
        }
        let pick = pick_of(&self.v.path, id)?;
        let gone = self.user.edit(i, &OutsideEdit::Delete { pick })?;
        user_save(&self.trace, &self.user);
        self.watch().await?;
        holds(&self.v, &gone)?;
        self.restart(false).await?;
        holds(&self.v, &gone)?;
        match written(self)? {
            true => Err(format!("{id} is on the page again after its delete")),
            false => Ok(()),
        }
    }

    /// The exit that did not end raised the hold again: a notice that begins
    /// with `hold` follows the one of the failure.
    fn is_held_again(&self, calls: usize, hold: &str) -> Result<(), String> {
        let calls = &self.v.disclosures.calls()[calls..];
        let held_again = calls
            .iter()
            .skip_while(|c| !c.contains(" failed"))
            .skip(1)
            .any(|c| c.starts_with(hold) && c.contains("drops the text that is in the file"));
        match held_again && self.controller.is_held(&self.v.path) {
            true => Ok(()),
            false => Err(format!("the file is not held again: {calls:?}")),
        }
    }

    /// The cut `exit` left the user's text, `held`, in the page's file.
    fn still_holds(&self, exit: Exit, held: &str) -> Result<(), String> {
        let disk = read_page(&self.v.path)?;
        match disk == held {
            true => Ok(()),
            false => Err(format!(
                "the cut {exit:?} lost a text of the user.\n--- held\n{held}\n--- page\n{disk}"
            )),
        }
    }

    /// The first write of `exit` does not end: gives what the store must hold
    /// when the user's save raced it.
    async fn exit_cut_short(
        &mut self,
        i: usize,
        exit: Exit,
        write: ExitWrite,
    ) -> Result<Option<Expect>, String> {
        let saved = SavedInAWrite::default();
        if write == ExitWrite::SavedAfterTheRead {
            // Only the exit is left to read the page.
            self.drive().await?;
            *self.fs.save_after_read.lock().unwrap() = Some((
                self.v.path.clone(),
                self.a_save(i + 50, &saved, Trace::user_save_after_exit_read),
            ));
        } else if write.raced() {
            self.save_in_the_write(i + 50, &saved);
        }
        self.fs.wrote_file.store(false, Ordering::SeqCst);
        *self.fs.crash.lock().unwrap() = write.dies().then_some(CrashAt::AfterExchange);
        if let ExitWrite::SwapBackFails(fault) | ExitWrite::SwapBackFailsThenStops(fault) = write {
            *self.fs.open_fault.lock().unwrap() = Some(OpenFault::SwapBack(fault));
        }
        let fired = self.fire(&format!("{i} cut"), exit.transition()).await;
        self.fs.save_before_write.lock().unwrap().take();
        self.stalls_from = self.v.disclosures.calls().len();
        if let Some(Ok(Expect::Exists { text })) = &*saved.lock().unwrap() {
            self.has_not_lost(text)
                .map_err(|e| format!("{exit:?} with a save in it: {e}"))?;
        }
        if self.fs.crash.lock().unwrap().take().is_some() {
            return Err(format!("the write of {exit:?} never happened: {fired:?}"));
        }
        if !write.dies() {
            let calls = fired?;
            if !calls.iter().any(|c| c.contains(" failed")) {
                return Err(format!("the cut {exit:?} is not disclosed: {calls:?}"));
            }
        }
        if let ExitWrite::SwapBackFails(_) | ExitWrite::SwapBackFailsThenStops(_) = write {
            self.holds_beside_the_slot().await?;
        }
        if let ExitWrite::SwapBackFails(_) = write {
            *self.fs.open_fault.lock().unwrap() = None;
            // A read of a held file is an error.
            let _ = self.watch().await;
            if let Some(left) = self.slot_text()? {
                return Err(format!("the save is still at the slot: {left:?}"));
            }
        }
        let expect = saved.lock().unwrap().take().transpose()?;
        match expect.is_some() == write.raced() {
            true => Ok(expect),
            false => Err(format!("the user's save in {exit:?} never happened")),
        }
    }

    /// The user's text is at the slot and Holon's on the page: the page is
    /// held, its notice names the slot, and a read that cannot end the exchange
    /// changes nothing.
    async fn holds_beside_the_slot(&mut self) -> Result<(), String> {
        let slot = slot_of(&self.v.path).display().to_string();
        let held = format!("held {} ", self.v.path.display());
        let calls = self.v.disclosures.calls();
        let notice = calls.iter().rfind(|c| c.starts_with(&held));
        let before = (blocks(&self.v), read_page(&self.v.path)?, self.slot_text()?);
        let seen = self.watch().await;
        let after = (blocks(&self.v), read_page(&self.v.path)?, self.slot_text()?);
        if before != after || before.2.is_none() || !self.controller.is_held(&self.v.path) {
            return Err(format!(
                "a read beside the save at the slot ({seen:?}) changed {before:?} to {after:?}"
            ));
        }
        match notice.is_some_and(|c| c.contains(&slot)) {
            true => Ok(()),
            false => Err(format!("no hold names the slot: {notice:?}")),
        }
    }

    /// The text the user saved is in the page's file, at its slot, in the
    /// store, or in a kept copy that a notice names.
    fn has_not_lost(&self, text: &str) -> Result<(), String> {
        let root = self.v.path.parent().expect("the vault root");
        let calls = self.v.disclosures.calls();
        let named = kept_files(&root.join(".holon").join("kept"))
            .into_iter()
            .filter(|copy| {
                let copy = copy.display().to_string();
                calls.iter().any(|c| c.contains(&copy))
            });
        let in_a_file = [self.v.path.clone(), slot_of(&self.v.path)]
            .into_iter()
            .chain(named)
            .any(|f| std::fs::read_to_string(f).is_ok_and(|t| t.contains(text)));
        match in_a_file || blocks(&self.v).iter().any(|(_, content)| content == text) {
            true => Ok(()),
            false => Err(format!(
                "the user's {text:?} is in no file, no named copy and not in the store: {calls:?}"
            )),
        }
    }

    /// Holon cannot take the exchanged text from the slot: it says so and
    /// names the slot, reads nothing of the file there and leaves it alone,
    /// also in its next write. Edits of the page still reach the store. Once
    /// the user moves the file away the writes go on, and a crash of the next
    /// one leaves no hold.
    async fn slot_refused(
        &mut self,
        i: usize,
        at_slot: AtSlot,
        blocked: bool,
        dies: bool,
    ) -> Result<(), String> {
        self.settle().await?;
        // The step edits a block of the page: two outside deletes can leave
        // none.
        if doc_children(&self.v).is_empty() {
            self.holon(i + 30, &Edit::NewHeadline).await?;
        }
        let slot = slot_of(&self.v.path);
        let outside = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
        let bytes: &'static [u8] = match at_slot {
            AtSlot::AnotherFile => PLANTED,
            AtSlot::UnreadableSave => b"* unreadable \xff\n",
        };
        let calls = self.v.disclosures.calls().len();
        if self.is_mount {
            match at_slot {
                AtSlot::AnotherFile => {
                    plant_after_the_exchange(&self.v.path, outside.path())?;
                }
                AtSlot::UnreadableSave => {
                    let page = self.v.path.clone();
                    // By rename: the second name keeps its text.
                    *self.fs.save_before_write.lock().unwrap() = Some(Box::new(move || {
                        SaveBy::Rename
                            .write(&page, bytes)
                            .expect("the unreadable save");
                    }));
                }
            }
            self.record(|t| t.plant_in_exchange());
        }
        // Each Holon edit here is of one block, so a read of Holon's own
        // refused write shows as an older text of it.
        let edit = Edit::Content { pick: 0 };
        let applied = self.apply(i, &edit).await;
        stop_acting_in_exchanges_of(&self.v.path);
        if !self.is_mount {
            applied?;
        } else {
            self.refused_slot_is_left(bytes, calls)?;
            file_matches_store(&self.v)?;
        }
        if blocked {
            let page = read_page(&self.v.path)?;
            let calls = self.v.disclosures.calls().len();
            let applied = self.apply(i + 10, &edit).await;
            self.store_has(i + 10)?;
            if !self.is_mount {
                applied?;
            } else {
                self.refused_slot_is_left(bytes, calls)?;
                if read_page(&self.v.path)? != page {
                    return Err("Holon wrote the page past the file at its slot".to_string());
                }
            }
        }
        if !dies {
            let expect = self.user.edit(i, &OutsideEdit::IdlessHeadline)?;
            user_save(&self.trace, &self.user);
            self.unseen.push(expect);
            let watched = self.watch().await;
            if !self.is_mount {
                watched?;
            }
            self.seen_all()?;
            self.store_has(i + if blocked { 10 } else { 0 })?;
            let read_once = blocks(&self.v);
            let watched = self.watch().await;
            if !self.is_mount {
                watched?;
            }
            if blocks(&self.v) != read_once {
                return Err(format!(
                    "the second read of the page changed the store.\n--- before\n{read_once:?}\n\
                     --- after\n{:?}",
                    blocks(&self.v)
                ));
            }
        }
        if self.is_mount {
            std::fs::remove_file(&slot).map_err(|e| format!("move the file away: {e}"))?;
            self.record(|t| t.env("MoveAway"));
        }
        if blocked && !dies {
            self.the_stopped_write_lands().await?;
            if self.a_stall_shows() {
                return Err("the slot is empty and its notice still shows".to_string());
            }
        }
        self.stalls_from = self.v.disclosures.calls().len();
        if dies {
            *self.fs.crash.lock().unwrap() = Some(CrashAt::BeforeWrite);
        }
        let applied = self.apply(i + 20, &edit).await;
        self.store_has(i + 20)?;
        match applied {
            Err(e) if dies && e.contains("[harness] Holon dies here") => {
                self.stalls_from = self.v.disclosures.calls().len();
                self.restart(false).await?;
            }
            Ok(_) if !dies => {
                self.stalls()?;
                file_matches_store(&self.v)?;
            }
            applied => return Err(format!("the write after the move: {applied:?}")),
        }
        self.store_has(i + 20)
    }

    /// The exchange of Holon's edit `i` does not end for `fault`: a notice
    /// names the slot until it is empty, and no read takes Holon's own text in.
    /// `then` ends it: a save that no file would keep goes back on the page, or
    /// beside a newer text of the user to one kept copy. Only a boot does not
    /// know whether the write landed, so only a boot holds the page, when the
    /// user edited the block of the write.
    async fn exchange_stays_open(
        &mut self,
        i: usize,
        fault: OpenFault,
        edited: EditedNow,
        then: AfterFault,
    ) -> Result<(), String> {
        self.settle().await?;
        // The step edits a block of the page: two outside deletes can leave
        // none.
        if doc_children(&self.v).is_empty() {
            self.holon(i + 30, &Edit::NewHeadline).await?;
        }
        // Each Holon edit here is of one block, so a read of Holon's own text
        // shows as an older text of it.
        let edit = Edit::Content { pick: 0 };
        let id = doc_children(&self.v)
            .get(self.place_of(0))
            .map(|b| b.id.clone())
            .ok_or("the page has no block")?;
        let (saved, newer) = (SavedInAWrite::default(), TextSavedInAWrite::default());
        let (copies, calls) = (self.kept_copies()?, self.v.disclosures.calls().len());
        let recorded = inode(&self.v.path)?;
        if fault.raced() {
            self.save_in_the_write(i, &saved);
        }
        if self.is_mount {
            if fault.saved_twice() {
                self.save_over_holons_text(i + 40, &OutsideEdit::IdlessHeadline, &newer);
            }
            self.fs.wrote_file.store(false, Ordering::SeqCst);
            self.fs.fault_tries.store(0, Ordering::SeqCst);
            *self.fs.open_fault.lock().unwrap() = Some(fault);
        }
        let applied = self.apply(i, &edit).await;
        self.fs.save_before_write.lock().unwrap().take();
        self.fs.save_after_exchange.lock().unwrap().take();
        let expect = saved.lock().unwrap().take().transpose()?;
        let newer = newer.lock().unwrap().take().transpose()?;
        if expect.is_some() != fault.raced()
            || newer.is_some() != (self.is_mount && fault.saved_twice())
        {
            return Err(format!("a save of the user never happened: {applied:?}"));
        }
        self.store_has(i)?;
        let mut left = String::new();
        if self.is_mount {
            left = self
                .stays_open(i, fault, expect.as_ref(), calls)
                .await
                .map_err(|e| format!("while the exchange is open: {e}"))?;
            if newer.is_some_and(|newer| newer != left) {
                return Err(format!("the newer save is not at the slot: {left}"));
            }
        } else {
            applied?;
            self.watch().await?;
            if let Some(expect) = &expect {
                holds(&self.v, expect)?;
            }
            self.apply(i + 10, &edit).await?;
            self.store_has(i + 10)?;
        }
        let changed = edited != EditedNow::Nothing;
        let save_at_slot = fault.keeps_holons_text();
        // The page has a newer text of the user, so the copy can be made.
        let fails_again = then == AfterFault::CrashStillFailing && !(save_at_slot && changed);
        self.stalls_from = self.v.disclosures.calls().len();
        *self.fs.open_fault.lock().unwrap() = None;
        let same =
            edited == EditedNow::SameBlock && ids_on_disk(&self.v)?.contains(&id.to_string());
        if changed {
            let save = match same {
                true => OutsideEdit::Content {
                    pick: pick_of(&self.v.path, &id)?,
                },
                false => OutsideEdit::IdlessHeadline,
            };
            let expect = self.user.edit(i + 50, &save)?;
            user_save(&self.trace, &self.user);
            self.unseen.push(expect);
        }
        if save_at_slot && changed {
            // The ordinary file has both saves.
            self.diverged = true;
        } else {
            self.unseen.extend(expect);
        }
        let mut held = None;
        // A start does not know that the file at the slot is of Holon.
        let replaced = match self.is_mount && save_at_slot && !changed && then.boots() {
            true => (inode(&slot_of(&self.v.path))? != recorded)
                .then(|| read_page(&self.v.path))
                .transpose()?,
            false => None,
        };
        match then {
            AfterFault::Read => self.the_stopped_write_lands().await?,
            AfterFault::ReadFailsThenCrash => {
                // The write that the full slot stopped is due at this read.
                tokio::time::sleep(holon_filesystem::writeback_net::CATCH_UP_BACKOFF).await;
                self.v.refuses_ingests.store(true, Ordering::SeqCst);
                let read = self.watch().await;
                self.v.refuses_ingests.store(false, Ordering::SeqCst);
                if changed && read.is_ok() {
                    return Err("the store took the edit in".to_string());
                }
                self.restart(false).await?;
            }
            AfterFault::Write => {
                self.apply(i + 20, &edit).await?;
            }
            _ if !self.is_mount => self.restart(then == AfterFault::Stop).await?,
            _ => {
                let before = (blocks(&self.v), read_page(&self.v.path)?);
                self.reopen(then == AfterFault::Stop).await?;
                if fails_again {
                    *self.fs.open_fault.lock().unwrap() = Some(fault);
                }
                let mut seen = scan(&mut self.controller, &self.v)
                    .await?
                    .ok_or("the page file is gone")?;
                if fails_again {
                    self.holds_beside_the_slot().await?;
                    *self.fs.open_fault.lock().unwrap() = None;
                    seen = self.controller.on_file_changed(&self.v.path).await;
                }
                if same {
                    ambiguous_for(seen, &id)?;
                    self.record(Trace::boot_holds);
                    let now = (blocks(&self.v), read_page(&self.v.path)?);
                    if now != before {
                        return Err(format!("the boot that holds changed {before:?} to {now:?}"));
                    }
                    held = Some(before);
                } else {
                    ingested(seen, "the read of the boot")?;
                }
            }
        }
        if let Some(left) = self.slot_text()? {
            return Err(format!("a file is still at the slot: {left:?}"));
        }
        if self.a_stall_shows() {
            return Err("the slot is empty and its notice still shows".to_string());
        }
        self.stalls()?;
        if self.is_mount {
            let copy = match fault {
                OpenFault::SwapBack(_) | OpenFault::SwapBackAndCopy(_) => {
                    changed.then_some(left).or(replaced)
                }
                OpenFault::Copy | OpenFault::SlotOfCopy => Some(left),
                OpenFault::Slot | OpenFault::SlotAfterWrite => None,
            };
            self.has_new_copy(&copies, calls, copy)?;
        }
        if let Some((store, page)) = held {
            return self.write_over_held(i, Exit::Keep, &store, &page).await;
        }
        self.seen_all()?;
        // The file wins an edit of one block.
        match then {
            _ if same => {}
            AfterFault::Write => self.store_has(i + 20)?,
            _ => self.store_has(i + 10)?,
        }
        // A boot writes no file that is at its Base: the next edit of the page
        // does.
        if then != AfterFault::Write {
            self.apply(i + 20, &edit).await?;
            self.store_has(i + 20)?;
        }
        file_matches_store(&self.v)
    }

    /// After Holon's edit `i`, whose exchange `fault` keeps open: a second
    /// write and two reads do not end it either, and change neither the page
    /// nor the slot. The save on the page reaches the store. Gives the text at
    /// the slot.
    async fn stays_open(
        &mut self,
        i: usize,
        fault: OpenFault,
        raced: Option<&Expect>,
        calls: usize,
    ) -> Result<String, String> {
        let page = read_page(&self.v.path)?;
        let at_slot = self.slot_text()?.ok_or("no file at the slot")?;
        if !fault.save_is_on_the_page() {
            file_matches_store(&self.v)?;
        }
        if let Some(raced) = raced {
            let Expect::Exists { text } = raced else {
                panic!("the save in a write adds a headline, not {raced:?}")
            };
            let place = match fault.save_is_on_the_page() {
                true => &page,
                false => &at_slot,
            };
            if !place.contains(text.as_str()) {
                return Err(format!(
                    "the user's {text:?} is not where {fault:?} leaves it.\n--- page\n{page}\n\
                     --- slot\n{at_slot}"
                ));
            }
        }
        let slot = slot_of(&self.v.path).display().to_string();
        let first = self.v.disclosures.calls().split_off(calls);
        // Its result is the stall of a write past a full slot.
        let _ = self.apply(i + 10, &Edit::Content { pick: 0 }).await;
        self.store_has(i + 10)?;
        for _ in 0..2 {
            let calls = self.v.disclosures.calls().len();
            let seen = self.watch().await;
            self.store_has(i + 10)
                .map_err(|e| format!("a read beside the full slot ({seen:?}): {e}"))?;
            let now = (read_page(&self.v.path)?, self.slot_text()?);
            if now != (page.clone(), Some(at_slot.clone())) {
                return Err(format!(
                    "the read ({seen:?}) changed the page or the slot: {now:?}"
                ));
            }
            let since = self.v.disclosures.calls().split_off(calls);
            if !since.is_empty() || !self.a_stall_shows() {
                return Err(format!("the notice of the slot changed: {since:?}"));
            }
            if let Some(raced) = raced.filter(|_| fault.save_is_on_the_page()) {
                holds(&self.v, raced)?;
            }
        }
        if !first
            .iter()
            .any(|c| c.starts_with("stalled ") && c.contains(&slot))
            || first.iter().any(|c| c.starts_with("swap refused "))
        {
            return Err(format!("no stall names the slot: {first:?}"));
        }
        match self.fs.fault_tries.load(Ordering::SeqCst) {
            0 | 1 => Err("Holon did not try again to end the exchange".to_string()),
            _ => Ok(at_slot),
        }
    }

    /// Since `calls` one notice names one new copy, which holds the `expected`
    /// text; without one there is neither. Holon does not say whose text it is.
    fn has_new_copy(
        &self,
        before: &BTreeMap<PathBuf, String>,
        calls: usize,
        expected: Option<String>,
    ) -> Result<(), String> {
        let new: Vec<(PathBuf, String)> = self
            .kept_copies()?
            .into_iter()
            .filter(|(copy, _)| !before.contains_key(copy))
            .collect();
        let prefix = format!("copy kept {} ", self.v.path.display());
        let notices: Vec<String> = self.v.disclosures.calls()[calls..]
            .iter()
            .filter_map(|c| c.strip_prefix(&prefix).map(str::to_string))
            .collect();
        let as_expected = match (&expected, new.as_slice(), notices.as_slice()) {
            (None, [], []) => true,
            (Some(text), [(copy, kept)], [notice]) => {
                kept == text
                    && notice.contains(&copy.display().to_string())
                    && notice.starts_with("OfAnOpenWrite: ")
            }
            _ => false,
        };
        match as_expected {
            true => Ok(()),
            false => Err(format!(
                "the copy to keep is {expected:?}; the new copies are {new:?}, their notices \
                 {notices:?}"
            )),
        }
    }

    fn a_stall_shows(&self) -> bool {
        let path = self.v.path.display();
        let (stalled, resumed) = (format!("stalled {path}: "), format!("resumed {path}"));
        self.v.disclosures.calls()[self.opened_at..]
            .iter()
            .rfind(|c| c.starts_with(&stalled) || **c == resumed)
            .is_some_and(|c| c.starts_with(&stalled))
    }

    /// The store still has the text of Holon's edit `i`.
    fn store_has(&self, i: usize) -> Result<(), String> {
        let (text, store) = (format!("edit {i}"), blocks(&self.v));
        match store.iter().any(|(_, content)| *content == text) {
            true => Ok(()),
            false => Err(format!("the store lost Holon's {text:?}: {store:?}")),
        }
    }

    /// The file at the slot still holds `bytes`, the store has none of it, and
    /// a stall after `calls` names the slot.
    fn refused_slot_is_left(&self, bytes: &[u8], calls: usize) -> Result<(), String> {
        self.slot_and_store_are_untouched(bytes)?;
        let slot = slot_of(&self.v.path);
        let calls = &self.v.disclosures.calls()[calls..];
        match calls
            .iter()
            .any(|c| c.starts_with("stalled ") && c.contains(&slot.display().to_string()))
        {
            true => Ok(()),
            false => Err(format!("no stall names the slot: {calls:?}")),
        }
    }

    /// As `refused_slot_is_left`, for a start: it holds a page whose file is
    /// there and stalls one whose file is gone, so one notice of either kind
    /// stands for the slot.
    fn the_start_leaves_the_slot(&self, slot: &Entry, calls: usize) -> Result<(), String> {
        let left = entry_of(&slot_of(&self.v.path));
        if left.as_ref() != Some(slot) {
            return Err(format!("Holon changed the slot from {slot:?} to {left:?}"));
        }
        self.store_has_none_of(PLANTED)?;
        let notices = &self.v.disclosures.calls()[calls..];
        let names = [&slot_of(&self.v.path), &self.v.path].map(|file| file.display().to_string());
        let mut of_the_slot: Vec<&String> =
            notices.iter().filter(|c| c.contains(&names[0])).collect();
        // A start reads a held page again; the same notice replaces itself.
        of_the_slot.dedup();
        let stands = !notices.iter().any(|c| c.starts_with("cleared "));
        match of_the_slot.as_slice() {
            [one]
                if stands
                    && one.contains(&names[1])
                    && (one.starts_with("stalled ") || one.starts_with("held ")) =>
            {
                Ok(())
            }
            _ => Err(format!(
                "not one notice that stands names the slot: {notices:?}"
            )),
        }
    }

    fn slot_and_store_are_untouched(&self, bytes: &[u8]) -> Result<(), String> {
        let slot = slot_of(&self.v.path);
        let left = std::fs::read(&slot).map_err(|e| format!("read {}: {e}", slot.display()))?;
        if left != bytes {
            return Err(format!(
                "Holon took the file at the slot away; it now holds {:?}",
                String::from_utf8_lossy(&left)
            ));
        }
        self.store_has_none_of(bytes)
    }

    fn store_has_none_of(&self, bytes: &[u8]) -> Result<(), String> {
        let text = String::from_utf8_lossy(bytes);
        let line = text.trim_start_matches("* ").trim_end();
        match blocks(&self.v).iter().any(|(_, content)| content == line) {
            true => Err(format!("the store took {line:?} from the slot")),
            false => Ok(()),
        }
    }

    /// A mount file is held: nothing of it is read in, the
    /// hold names the foreign id and is disclosed, and the foreign block
    /// stays in its page. An ordinary file reads the paste in as a move. Then
    /// the user takes `exit`.
    async fn foreign(
        &mut self,
        i: usize,
        at_boot: bool,
        exit: Exit,
        write: ExitWrite,
    ) -> Result<(), String> {
        let page = EntityUri::block(OTHER_PAGE);
        let foreign = self.block_of_the_other_page(i);
        let cut = matches!(exit, Exit::PublishCut | Exit::PublishAfterCutSeen);
        let mut token = String::new();
        self.record(|t| token = t.foreign_value());
        // The source file holds the block before the user cuts it, as
        // Holon's write-back leaves it: a cut is a delete against its Base.
        self.write_other_page(None)?;
        self.see_other_page().await?;
        if cut {
            self.write_other_page(Some(&foreign))?;
            self.record(|t| t.source_cut(&token));
        }
        let before = std::fs::read_to_string(&self.v.path).map_err(|e| format!("read: {e}"))?;
        let store = blocks(&self.v);
        let hold = format!("held {} ForeignId", self.v.path.display());
        let calls = self.v.disclosures.calls().len();
        let mut pasted = with_a_paste(&before, i);
        self.user.write(&pasted)?;
        let by_rename = self.user.save_by == SaveBy::Rename;
        self.record(|t| t.paste(&token, by_rename));
        let seen = match at_boot {
            false => self.controller.on_file_changed(&self.v.path).await,
            true => {
                self.reopen(true).await?;
                scan(&mut self.controller, &self.v)
                    .await?
                    .ok_or("the page file is gone")?
            }
        };
        if self.is_mount {
            self.holds_the_foreign_id(seen, &foreign)?;
            if blocks(&self.v) != store {
                return Err(format!(
                    "the held file reached the store:\n{:?}\n{store:?}",
                    blocks(&self.v)
                ));
            }
            let home = self.v.store.lock().unwrap()[&foreign].parent_id.clone();
            if home != page {
                return Err(format!("the foreign block left its page for {home}"));
            }
            // A cut publishes as a new block, so the condition
            // names the links that break; a copy breaks none.
            if !self.v.disclosures.calls()[calls..]
                .iter()
                .any(|c| c.starts_with(&hold) && c.contains(BROKEN_LINKS) == cut)
            {
                return Err(format!(
                    "the hold is not disclosed (cut {cut}: names {BROKEN_LINKS:?}): {:?}",
                    &self.v.disclosures.calls()[calls..]
                ));
            }
        } else {
            let _ = seen.map_err(|e| format!("the paste: {e:#}"))?;
        }
        self.retitle_the_held_page().await?;
        // An ordinary file keeps a pasted foreign id as a block in two files
        // (lead decision): holds are for share mount files only.
        let closed = exit == Exit::TakeOutWhileClosed;
        if closed || exit == Exit::TakeOut || !self.is_mount {
            if closed {
                self.reopen(false).await?;
            }
            let now = read_page(&self.v.path)?;
            self.user
                .write_by(SaveBy::InPlace, &without_the_paste(&now, i)?)?;
            self.record(|t| t.take_out(&token));
            match closed {
                true => boot_scan(&mut self.controller, &self.v).await?,
                false => self.watch().await?,
            }
            self.the_hold_ended().await?;
            if cut && self.is_mount {
                self.see_other_page().await?;
                self.record(|t| t.source_read(&token));
            }
            return self.seen_all();
        }
        if write != ExitWrite::Lands {
            // The exit did not end: the page gets its held text back, with
            // the user's save in it, and is held again: by the exit itself, or
            // by the next boot.
            let calls = self.v.disclosures.calls().len();
            let expect = self.exit_cut_short(i, exit, write).await?;
            if !matches!(exit, Exit::Discard | Exit::Keep) {
                self.unseen.extend(expect.clone());
            }
            pasted = with_the_save(pasted, expect);
            if !write.stops() {
                self.is_held_again(calls, &hold)?;
            }
            if write.stops() || write == ExitWrite::RacedThenRestarts {
                self.reopen(false).await?;
                let seen = scan(&mut self.controller, &self.v)
                    .await?
                    .ok_or("the page file is gone")?;
                let both = match write.stops() {
                    true => self.edited_by_both(),
                    false => Vec::new(),
                };
                match both.is_empty() {
                    true => self.holds_the_foreign_id(seen, &foreign)?,
                    false => match held_cause(seen)? {
                        holon_filesystem::HeldCause::CrashWriteAmbiguous { ids } if ids == both => {
                            STARTS_HELD_FOR_EDITS_OF_BOTH.fetch_add(1, Ordering::SeqCst);
                            self.record(Trace::boot_holds);
                        }
                        cause => return Err(format!("the hold names {cause:?}, not {both:?}")),
                    },
                }
            }
            self.still_holds(exit, &pasted)?;
        }
        if let Exit::Discard | Exit::Keep = exit {
            return self.write_over_held(i, exit, &store, &pasted).await;
        }
        if exit == Exit::PublishAfterCutSeen {
            self.see_other_page().await?;
            self.record(|t| t.source_read(&token));
        }
        self.fire_exit(i, exit.transition()).await?;
        self.the_hold_ended().await?;
        self.seen_all()
            .map_err(|e| format!("directly after {exit:?}: {e}"))?;
        self.diverged = true;
        if exit == Exit::PublishCut {
            self.see_other_page().await?;
            self.record(|t| t.source_read(&token));
        }
        self.published(i, &foreign, exit)
    }

    /// The blocks that Holon's write of the store changes against the Base,
    /// and that the user changed or deleted on the page too.
    fn edited_by_both(&self) -> Vec<EntityUri> {
        let root = self.v.path.parent().expect("the vault root");
        let Some(base) = base_text(root, &self.v.path) else {
            return Vec::new();
        };
        let store = self.v.store.lock().unwrap();
        let mut both: Vec<EntityUri> = self
            .unseen
            .iter()
            .filter_map(|e| match e {
                Expect::Content { id, .. } | Expect::Gone { id, .. } => Some(id),
                _ => None,
            })
            .filter(|id| {
                let before = chunk_of(&base, id);
                let before = before.as_ref().and_then(|c| c.lines().next());
                let written = store.get(*id).map(|b| format!("* {}", b.content));
                before != written.as_deref()
            })
            .cloned()
            .collect();
        both.sort();
        both
    }

    /// The other page gets the block that step `i` pastes.
    fn block_of_the_other_page(&self, i: usize) -> EntityUri {
        let page = EntityUri::block(OTHER_PAGE);
        if !self.v.store.lock().unwrap().contains_key(&page) {
            let mut other = Block::new_text(page.clone(), EntityUri::no_parent(), "Other");
            other.set_page(true);
            self.v.put(other);
        }
        let foreign = foreign_id(i);
        self.v
            .put(Block::new_text(foreign.clone(), page, "foreign"));
        foreign
    }

    fn holds_the_foreign_id(
        &self,
        seen: anyhow::Result<IngestOutcome>,
        foreign: &EntityUri,
    ) -> Result<(), String> {
        match held_cause(seen)? {
            holon_filesystem::HeldCause::ForeignId { ids, .. } if ids == [foreign.clone()] => {
                Ok(())
            }
            cause => Err(format!("the hold names {cause:?}")),
        }
    }

    /// "Discard" or "keep a copy" of the held `pasted` file: the store stays
    /// `store`, the file holds the render, and `.holon/kept/` has one copy of a
    /// different text at the slot, which the user never saw, and for "keep" one
    /// of the paste. The exit names each, also one that a cut exit made.
    async fn write_over_held(
        &mut self,
        i: usize,
        exit: Exit,
        store: &[(String, String)],
        pasted: &str,
    ) -> Result<(), String> {
        let before = self.kept_copies()?;
        let calls = self.v.disclosures.calls().len();
        let left = self.slot_text()?.filter(|left| left != pasted);
        self.fire_exit(i, exit.transition()).await?;
        self.the_hold_ended().await?;
        if blocks(&self.v) != store {
            return Err(format!("{exit:?} changed the store: {:?}", blocks(&self.v)));
        }
        file_matches_store(&self.v).map_err(|e| format!("{exit:?}: {e}"))?;
        let expected: BTreeSet<String> = (exit == Exit::Keep)
            .then(|| pasted.to_string())
            .into_iter()
            .chain(left)
            .collect();
        self.kept_once(&before, calls, &expected)
            .map_err(|e| format!("{exit:?}: {e}"))?;
        // The exit takes the unseen file edits with it, as the spec's
        // `discarded` and `kept` do; the ordinary file, never held, keeps them.
        if !std::mem::take(&mut self.unseen).is_empty() {
            self.diverged = true;
        }
        Ok(())
    }

    /// Each kept copy of the vault with its text.
    fn kept_copies(&self) -> Result<BTreeMap<PathBuf, String>, String> {
        let root = self.v.path.parent().expect("the vault root");
        kept_files(&root.join(".holon").join("kept"))
            .into_iter()
            .map(|copy| read_page(&copy).map(|text| (copy, text)))
            .collect()
    }

    /// The copies `before` an exit are still there, no text has two, the new
    /// ones hold only `expected` texts, and a notice since `calls` names a copy
    /// of each of these.
    fn kept_once(
        &self,
        before: &BTreeMap<PathBuf, String>,
        calls: usize,
        expected: &BTreeSet<String>,
    ) -> Result<(), String> {
        let now = self.kept_copies()?;
        if let Some((copy, _)) = before
            .iter()
            .find(|(copy, text)| now.get(*copy) != Some(text))
        {
            return Err(format!("the kept copy {} changed", copy.display()));
        }
        let texts: BTreeSet<&String> = now.values().collect();
        if texts.len() != now.len() {
            return Err(format!("one text has two kept copies: {now:?}"));
        }
        let calls = &self.v.disclosures.calls()[calls..];
        let named: BTreeSet<String> = now
            .iter()
            .filter(|(copy, _)| {
                let copy = copy.display().to_string();
                calls
                    .iter()
                    .any(|c| c.starts_with("copy kept ") && c.contains(&copy))
            })
            .map(|(_, text)| text.clone())
            .collect();
        let unasked: Vec<_> = now
            .iter()
            .filter(|(copy, text)| !before.contains_key(*copy) && !expected.contains(*text))
            .collect();
        match named == *expected && unasked.is_empty() {
            true => Ok(()),
            false => Err(format!(
                "a notice names copies of {named:?}, not of {expected:?}; copies of no such text: \
                 {unasked:?}; {calls:?}"
            )),
        }
    }

    fn died<T: std::fmt::Debug>(&self, done: &T) -> Result<(), String> {
        match self.fs.dead.load(Ordering::SeqCst) {
            true => Ok(()),
            false => Err(format!("Holon did not die: {done:?}")),
        }
    }

    /// Each text that the page, the store and the slot had is on the page,
    /// still the text of the store, or in one kept copy that a notice names.
    fn texts_are_kept(
        &self,
        page: &Option<String>,
        store: &String,
        slot: &String,
        calls: usize,
    ) -> Result<(), String> {
        let page_now = std::fs::read_to_string(&self.v.path).ok();
        let store_now = render(&self.v)?;
        let expected = page
            .iter()
            .chain([slot])
            .chain((*store != store_now).then_some(store))
            .filter(|text| Some(*text) != page_now.as_ref())
            .cloned()
            .collect();
        self.kept_once(&BTreeMap::new(), calls, &expected)
    }

    /// The file at the slot deletes `changed`, a block Holon changed: the
    /// store and the page hold the slot's blocks and `changed` put back, one
    /// notice names the put-back, and each other text is in one named copy.
    fn put_back_beside_the_slot(
        &self,
        page: &Option<String>,
        store: &String,
        slot: &String,
        changed: &Block,
        calls: usize,
    ) -> Result<(), String> {
        let expected: BTreeSet<(String, String)> = [
            (
                masked(&EntityUri::block(PLANTED_BLOCK)),
                "planted".to_string(),
            ),
            (masked(&changed.id), changed.content.clone()),
        ]
        .into();
        let now: BTreeSet<(String, String)> = blocks(&self.v).into_iter().collect();
        if now != expected {
            return Err(format!("the store holds {now:?}, not {expected:?}"));
        }
        file_matches_store(&self.v)?;
        let put_back: Vec<String> = self.v.disclosures.calls()[calls..]
            .iter()
            .filter(|c| c.starts_with("put back "))
            .cloned()
            .collect();
        if put_back != [format!("put back {}", changed.id)] {
            return Err(format!(
                "not one notice names the put-back of {}: {put_back:?}",
                changed.id
            ));
        }
        let page_now = std::fs::read_to_string(&self.v.path).ok();
        let store_now = render(&self.v)?;
        let kept = page
            .iter()
            .chain((*store != store_now).then_some(store))
            .filter(|text| Some(*text) != page_now.as_ref() && *text != slot)
            .cloned()
            .collect();
        self.kept_once(&BTreeMap::new(), calls, &kept)
    }

    /// The user fires `transition`, a remedy of the hold; the hold is lifted.
    async fn fire_exit(&mut self, i: usize, transition: &str) -> Result<(), String> {
        let after = self.fire(&i.to_string(), transition).await?;
        let cleared = format!(
            "cleared {} {}",
            self.v.path.display(),
            holon_conditions::ConditionKind::SHARE_FILE_HELD
        );
        match after.contains(&cleared) && !after.iter().any(|c| c.contains(" failed")) {
            true => Ok(()),
            false => Err(format!("{transition} did not lift the hold: {after:?}")),
        }
    }

    /// The user fires `transition`, a remedy of the hold: the disclosures that
    /// follow.
    async fn fire(&mut self, occurrence: &str, transition: &str) -> Result<Vec<String>, String> {
        let calls = self.v.disclosures.calls().len();
        self.drive().await?;
        self.net
            .fire(
                transition,
                EntityUri::block(DOC_ID).as_str(),
                holon_net::exec::CallerId::new(&format!("{transition} {occurrence}")),
            )
            .map_err(|e| format!("the {transition} remedy does not fire: {e}"))?;
        self.drive().await?;
        Ok(self.v.disclosures.calls()[calls..].to_vec())
    }

    /// The page of the held file is not in the store, so the file has the only
    /// copy of its text: a discard leaves the file as it is and names the other
    /// exit.
    async fn discard_is_refused(&mut self, held: &str) -> Result<(), String> {
        let after = self.fire("refused", Exit::Discard.transition()).await?;
        let disk = std::fs::read_to_string(&self.v.path).ok();
        if disk.as_deref() != Some(held) || !self.controller.is_held(&self.v.path) {
            return Err(format!(
                "the discard took the only copy (held {}).\n--- held\n{held}\n--- disk\n{disk:?}\n{after:?}",
                self.controller.is_held(&self.v.path),
            ));
        }
        let notice = format!("held {} ", self.v.path.display());
        // A later notice of the hold replaces an earlier one.
        match after.iter().rfind(|c| c.starts_with(&notice)) {
            Some(last) if last.contains("Keep a copy of my file") => Ok(()),
            _ => Err(format!("no notice names the other exit: {after:?}")),
        }
    }

    /// A peer deletes the page with its blocks, and Holon gets the events.
    async fn delete_the_page(&mut self) -> Result<(), String> {
        self.empty_the_page().await?;
        self.delete(vec![EntityUri::block(DOC_ID)]).await
    }

    /// A peer deletes the blocks of the page, and Holon gets the events.
    async fn empty_the_page(&mut self) -> Result<(), String> {
        let blocks = doc_children(&self.v).into_iter().map(|b| b.id).collect();
        self.delete(blocks).await
    }

    async fn delete(&mut self, gone: Vec<EntityUri>) -> Result<(), String> {
        let doc = EntityUri::block(DOC_ID);
        gone.iter().for_each(|id| self.v.forget(id));
        let mut handled = true;
        for id in gone {
            handled &= self
                .controller
                .on_block_changed(&doc, &BlockDelta::Remove(id))
                .await
                .map_err(|e| format!("the delete's event: {e:#}"))?;
        }
        if !handled {
            self.controller
                .re_render_all_tracked(&Default::default())
                .await
                .map_err(|e| format!("the bulk pass after the delete: {e:#}"))?;
        }
        Ok(())
    }

    async fn drive(&mut self) -> Result<(), String> {
        self.controller
            .drive_writeback_net()
            .await
            .map_err(|e| format!("drive the write-back net: {e:#}"))
    }

    /// The paste is a block of the shared page. A mount publishes a foreign
    /// block as a new block under a fresh id, which the file declares; the
    /// source keeps a copied block and loses a cut one once its file is read
    ///. A cut read in first leaves no foreign id: the paste
    /// keeps its id.
    fn published(&self, i: usize, foreign: &EntityUri, exit: Exit) -> Result<(), String> {
        let pasted = format!("pasted {i}");
        let store = self.v.store.lock().unwrap().clone();
        let here = doc_children(&self.v)
            .into_iter()
            .find(|b| b.content == pasted)
            .ok_or_else(|| {
                format!(
                    "the shared page lacks {pasted:?}: {:?}; {foreign} is {:?}; disclosed {:?}",
                    blocks(&self.v),
                    store.get(foreign).map(|b| (&b.parent_id, &b.content)),
                    self.v.disclosures.calls()
                )
            })?;
        if exit == Exit::PublishAfterCutSeen {
            return match here.id == *foreign {
                true => Ok(()),
                false => Err(format!("the paste is {} here, not {foreign}", here.id)),
            };
        }
        let source = store
            .get(foreign)
            .map(|b| (b.parent_id.as_str().to_string(), b.content.clone()));
        let kept = (
            EntityUri::block(OTHER_PAGE).as_str().to_string(),
            "foreign".to_string(),
        );
        match (exit, source) {
            (Exit::PublishCopy, Some(s)) if s == kept => {}
            (Exit::PublishCut, None) => {}
            (exit, source) => return Err(format!("{exit:?}: the source holds {source:?}")),
        }
        let disk = std::fs::read_to_string(&self.v.path).map_err(|e| format!("read: {e}"))?;
        match here.id != *foreign && disk.contains(&format!(":ID: {}\n", here.id.id())) {
            true => Ok(()),
            false => Err(format!(
                "the copy {} is no fresh id the file declares:\n{disk}",
                here.id
            )),
        }
    }

    /// The paste of `foreign` is one block of the page, whose exchange ended.
    fn is_published_once(&self, foreign: &EntityUri) -> Result<(), String> {
        if let Some(left) = self.slot_text()? {
            return Err(format!("a file is still at the slot: {left:?}"));
        }
        let store = blocks(&self.v);
        let published = store.iter().filter(|(_, c)| c == "pasted 0").count();
        if published != 1 {
            return Err(format!("{published} blocks of the paste: {store:?}"));
        }
        self.published(0, foreign, Exit::PublishCopy)?;
        self.a_landed_write_leaves_no_record()?;
        self.a_held_notice_has_its_exit()
    }

    /// The source page's file declares the page's blocks, except `cut`.
    fn write_other_page(&self, cut: Option<&EntityUri>) -> Result<(), String> {
        let page = EntityUri::block(OTHER_PAGE);
        let mut text = format!(":PROPERTIES:\n:ID: {OTHER_PAGE}\n:END:\n#+TITLE: Other\n");
        let store = self.v.store.lock().unwrap().clone();
        for id in self
            .v
            .children
            .lock()
            .unwrap()
            .get(&page)
            .cloned()
            .unwrap_or_default()
        {
            if Some(&id) != cut {
                text.push_str(&format!(
                    "* {}\n:PROPERTIES:\n:ID: {}\n:END:\n",
                    store[&id].content,
                    id.id()
                ));
            }
        }
        std::fs::write(self.other_page_path(), text).map_err(|e| format!("write Other.org: {e}"))
    }

    fn other_page_path(&self) -> PathBuf {
        self.v.path.with_file_name("Other.org")
    }

    async fn see_other_page(&mut self) -> Result<(), String> {
        let path = self.other_page_path();
        self.controller
            .on_file_changed(&path)
            .await
            .map(|_| ())
            .map_err(|e| format!("watcher event of {}: {e:#}", path.display()))
    }
}

const PLANTED: &[u8] = b"* planted\n";

/// Another program replaces the file that the next exchanges of `page` leave at
/// the slot by a second name of its own file in `outside`.
fn plant_after_the_exchange(page: &Path, outside: &Path) -> Result<(), String> {
    let (other, slot) = (outside.join("other"), slot_of(page));
    std::fs::write(&other, PLANTED).map_err(|e| format!("other: {e}"))?;
    act_in_exchanges_of(
        page.to_path_buf(),
        ExchangeMoment::BeforeTheRead,
        Arc::new(move |_: &Path| {
            std::fs::remove_file(&slot).expect("the exchange left a file");
            std::fs::hard_link(&other, &slot).expect("plant at the slot");
        }),
    );
    Ok(())
}

/// What the store must hold of a save the user makes inside a Holon write.
type SavedInAWrite = Arc<Mutex<Option<Result<Expect, String>>>>;

/// The whole text of such a save.
type TextSavedInAWrite = Arc<Mutex<Option<Result<String, String>>>>;

/// The block of another page that step `i` pastes.
fn foreign_id(i: usize) -> EntityUri {
    EntityUri::block(&format!("20260908T0951{i:02}"))
}

/// The page's text `before` with the block of `foreign_id(i)` pasted in.
fn with_a_paste(before: &str, i: usize) -> String {
    format!("{before}{}", the_paste(i))
}

/// The page's text `now` without the block that `with_a_paste` put in. The
/// rest stays: Holon can have written an ordinary file since the paste.
fn without_the_paste(now: &str, i: usize) -> Result<String, String> {
    let (before, after) = now
        .split_once(&the_paste(i))
        .ok_or_else(|| format!("the paste of step {i} is not in {now:?}"))?;
    Ok(format!("{before}{after}"))
}

fn the_paste(i: usize) -> String {
    format!(
        "* pasted {i}\n:PROPERTIES:\n:ID: {}\n:END:\n",
        foreign_id(i).id()
    )
}

/// The text `held` after the save that a cut exit met.
fn with_the_save(held: String, saved: Option<Expect>) -> String {
    match saved {
        None => held,
        Some(Expect::Exists { text }) => format!("{held}* {text}\n"),
        Some(saved) => panic!("the save in an exit adds a headline, not {saved:?}"),
    }
}

/// The document's blocks in order, with the ids the store draws for id-less
/// headlines masked: they differ between two vaults.
fn blocks(v: &Vault) -> Vec<(String, String)> {
    doc_children(v)
        .into_iter()
        .map(|b| (masked(&b.id), b.content))
        .collect()
}

/// The document's blocks without their order: id, text and parent of each.
fn blocks_unordered(v: &Vault) -> Vec<(String, String, String)> {
    let mut blocks: Vec<_> = doc_children(v)
        .into_iter()
        .map(|b| (masked(&b.id), b.content, b.parent_id.to_string()))
        .collect();
    blocks.sort();
    blocks
}

fn masked(id: &EntityUri) -> String {
    let known = HEADLINES
        .iter()
        .map(|id| EntityUri::block(id))
        .chain((0..8).map(holon_headline_id))
        .any(|k| k == *id);
    match known {
        true => id.as_str().to_string(),
        false => "<drawn>".to_string(),
    }
}

/// The file's headlines in order, with the ids the store draws masked as in
/// `blocks`, so two runs' files compare; the title line is left out.
fn headlines_on_disk(v: &Vault) -> Result<Vec<(String, String)>, String> {
    Ok(headlines(&read_page(&v.path)?))
}

fn headlines(text: &str) -> Vec<(String, String)> {
    headline_chunks(text)
        .1
        .iter()
        .map(|chunk| {
            let id = chunk_id(chunk).map_or("no id".to_string(), |id| masked(&id));
            (id, chunk.lines().next().unwrap_or_default().to_string())
        })
        .collect()
}

/// What the user sees of a run after a step. The ids the store draws, the
/// folder of the vault and the names of kept copies differ between two runs.
#[derive(Debug, PartialEq)]
struct Shown {
    store: Vec<(String, String)>,
    page: Vec<(String, String)>,
    kept: Vec<Vec<(String, String)>>,
    disclosures: Vec<String>,
}

impl Shown {
    fn of(v: &Vault) -> Result<Shown, String> {
        let root = v.path.parent().expect("the vault root");
        let mut kept = kept_files(&root.join(".holon").join("kept"))
            .iter()
            .map(|copy| read_page(copy).map(|text| headlines(&text)))
            .collect::<Result<Vec<_>, _>>()?;
        kept.sort();
        let root = root.display().to_string();
        let page = doc_children(v);
        let mut gone = Vec::new();
        let disclosures = v
            .disclosures
            .calls()
            .iter()
            .map(|c| {
                let c = match c.starts_with("copy kept ") {
                    true => c.split(": ").next().unwrap_or_default(),
                    false => c,
                };
                let c = with_named_blocks(c, &page, &mut gone);
                without_copy_times(&c.replace(&root, "<vault>"))
            })
            .collect();
        Ok(Shown {
            store: blocks(v),
            page: headlines_on_disk(v)?,
            kept,
            disclosures,
        })
    }
}

/// `text` with each block id that the store draws replaced by what two runs
/// share: the number and the text of the block in `page`, or the number of its
/// first mention among the blocks that are `gone` from it.
fn with_named_blocks(text: &str, page: &[Block], gone: &mut Vec<String>) -> String {
    let mut parts = text.split("block:");
    let first = parts.next().unwrap_or_default().to_string();
    parts.fold(first, |done, part| {
        let end = part
            .find(|c: char| !c.is_ascii_hexdigit() && c != '-')
            .unwrap_or(part.len());
        let (id, after) = part.split_at(end);
        if uuid::Uuid::parse_str(id).is_err() {
            return format!("{done}block:{part}");
        }
        let block = EntityUri::block(id);
        if let Some(at) = page.iter().position(|b| b.id == block) {
            return format!("{done}<block {at} {:?}>{after}", page[at].content);
        }
        let at = gone.iter().position(|g| g == id).unwrap_or_else(|| {
            gone.push(id.to_string());
            gone.len() - 1
        });
        format!("{done}<gone block {at}>{after}")
    })
}

/// `text` with the time in the name of each kept copy masked, and the number
/// that keeps copies of one second apart.
fn without_copy_times(text: &str) -> String {
    let mut parts = text.split(".conflict-");
    let first = parts.next().unwrap_or_default().to_string();
    parts.fold(first, |done, part| {
        let after = part.find(".org").expect("a copy is an org file");
        format!("{done}.conflict-<time>{}", &part[after..])
    })
}

/// The file's headlines in order, by id; a headline without one by its line.
fn ids_on_disk(v: &Vault) -> Result<Vec<String>, String> {
    let disk = std::fs::read_to_string(&v.path).map_err(|e| format!("read: {e}"))?;
    Ok(headline_chunks(&disk)
        .1
        .iter()
        .map(|chunk| match chunk_id(chunk) {
            Some(id) => id.as_str().to_string(),
            None => format!("no id: {}", chunk.lines().next().unwrap_or_default()),
        })
        .collect())
}

/// The store holds its own file's blocks in the file's order, and besides
/// them only blocks of a write Holon still owes.
fn store_keeps_disk_order(r: &Run) -> Result<(), String> {
    let disk = ids_on_disk(&r.v)?;
    let store: Vec<String> = doc_children(&r.v)
        .into_iter()
        .map(|b| b.id.as_str().to_string())
        .filter(|id| !(r.owed.contains(id) && !disk.contains(id)))
        .collect();
    match store == disk {
        true => Ok(()),
        false => Err(format!(
            "{}: the store differs from its file.\n--- store\n{store:?}\n--- file\n{disk:?}\n\
             --- owed\n{:?}",
            r.name(),
            r.owed
        )),
    }
}

/// How far the two stores are compared after a step. A later step of the case
/// compares no more than an earlier one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Parity {
    Equal,
    /// The user saved while only the ordinary file had a block Holon owed the
    /// mount's file: the block comes before the save in one and after it in
    /// the other.
    ExceptOrder,
    /// The user saved two files whose headlines differ: two different edits.
    PerFile,
}

fn parity_after(step: &Step, runs: &[Run; 2]) -> Result<Parity, String> {
    let saves = matches!(
        step,
        Step::Outside { .. }
            | Step::HolonRaced { .. }
            | Step::SlotRefused { dies: false, .. }
            | Step::ExchangeStaysOpen { .. }
            | Step::HeldAfterCrash { .. }
            | Step::HolonCrashed {
                at: CrashAt::AfterExchangeOfASave | CrashAt::BeforeSwapBack,
                ..
            }
    );
    if saves && headlines_on_disk(&runs[0].v)? != headlines_on_disk(&runs[1].v)? {
        return Ok(Parity::PerFile);
    }
    let edits_while_open = matches!(
        step,
        Step::ExchangeStaysOpen { edited, .. } if *edited != EditedNow::Nothing
    );
    Ok(match edits_while_open && !runs[0].owed.is_empty() {
        true => Parity::ExceptOrder,
        false => Parity::Equal,
    })
}

/// Once both runs have seen every outside edit: the two stores agree as far as
/// `parity` says, and where it leaves the order out, each store keeps its own
/// file's order.
fn compare(runs: &[Run; 2], parity: Parity, i: usize, step: &Step) -> Result<(), String> {
    let [mount, ordinary] = runs;
    if !mount.unseen.is_empty() || !ordinary.unseen.is_empty() || mount.diverged {
        return Ok(());
    }
    if parity != Parity::Equal {
        runs.iter().try_for_each(store_keeps_disk_order)?;
    }
    let same = match parity {
        Parity::Equal => blocks(&mount.v) == blocks(&ordinary.v),
        Parity::ExceptOrder => {
            REORDERED_STEPS.fetch_add(1, Ordering::SeqCst);
            blocks_unordered(&mount.v) == blocks_unordered(&ordinary.v)
        }
        Parity::PerFile => true,
    };
    match same {
        true => Ok(()),
        false => Err(format!(
            "after step {i} {step:?}: the mount's store differs from the ordinary \
             file's ({parity:?}).\n--- mount\n{:?}\n--- ordinary file\n{:?}",
            blocks_unordered(&mount.v),
            blocks_unordered(&ordinary.v)
        )),
    }
}

/// Runs `case`; what the mount shows after each step.
async fn run(case: &Case, habits: Habits, trace: Option<Sink>) -> Result<Vec<Shown>, String> {
    let mut shown = Vec::new();
    let mut runs = [
        Run::start(case.kind, case.registered, case.start, true, habits, trace).await?,
        Run::start(case.kind, case.registered, case.start, false, habits, None).await?,
    ];
    runs[0].observe()?;
    let mut parity = Parity::Equal;
    for (i, step) in case.steps.iter().enumerate() {
        let before = parity;
        parity = parity.max(parity_after(step, &runs)?);
        if before < Parity::ExceptOrder && parity == Parity::ExceptOrder {
            REORDERED_CASES.fetch_add(1, Ordering::SeqCst);
        }
        // Both runs step before a failure ends the case, so a red names
        // whether the ordinary file fails too.
        let mut failed = Vec::new();
        if runs[0].render_due.is_some() {
            STARTED_BEFORE_A_LATER_STEP.store(true, Ordering::SeqCst);
        }
        for r in runs.iter_mut() {
            if r.user.name_again()? {
                r.record(|t| t.env("SecondName"));
            }
            let stepped = r.step(i, step).await;
            if let Err(e) = stepped.and_then(|()| r.the_step_kept_the_text()) {
                failed.push(format!("{}: after step {i} {step:?}: {e}", r.name()));
            }
        }
        if !failed.is_empty() {
            return Err(failed.join("\n"));
        }
        for r in runs.iter_mut() {
            let disk = ids_on_disk(&r.v)?;
            r.owed.retain(|id| !disk.contains(id));
        }
        compare(&runs, parity, i, step)?;
        for r in runs.iter_mut() {
            match r.render_due {
                Some(steps) if habits.render.steps().is_some_and(|n| steps >= n) => {
                    r.render_after_the_start().await?;
                    // The render reads each file that changed since the start.
                    r.seen_all().map_err(|e| {
                        format!("{}: after the render after the start: {e}", r.name())
                    })?
                }
                Some(steps) => r.render_due = Some(steps + 1),
                None => {}
            }
            // The late render counts and ends a notice without an exit.
            let late = habits.render == RenderAfter::TwoSteps
                && r.render_due.is_some_and(|steps| steps > 1);
            r.the_step_kept_the_text()
                .and_then(|()| match late {
                    true => Ok(()),
                    false => r.a_held_notice_has_its_exit(),
                })
                .map_err(|e| {
                    format!("{}: after step {i} {step:?} and its render: {e}", r.name())
                })?;
        }
        compare(&runs, parity, i, step)?;
        for r in runs.iter_mut() {
            r.reordered = parity == Parity::ExceptOrder;
        }
        shown.push(Shown::of(&runs[0].v)?);
    }
    for r in runs.iter_mut() {
        if r.render_due.is_some() {
            r.render_after_the_start().await?;
        }
        r.watch().await?;
        r.seen_all()
            .map_err(|e| format!("{}: after the final watcher event: {e}", r.name()))?;
        r.the_held_file_stays_the_home()?;
        r.a_held_notice_has_its_exit()?;
        r.user.second_name_is_the_users()?;
        r.observe()?;
        r.no_step_reads_as_a_publish()?;
    }
    shown.push(Shown::of(&runs[0].v)?);
    Ok(shown)
}

/// Runs `case`, then replays the mount run's trace against ShareFileBase.tla;
/// what the mount shows after each step, and the spec actions of its trace.
fn replayed(case: &Case, habits: Habits) -> Result<(Vec<Shown>, Vec<String>), String> {
    let trace = Sink::default();
    let ran = {
        let _capture = crate::share_file_base_trace::capture(trace.clone());
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime")
            .block_on(run(case, habits, Some(trace.clone())))
    };
    let shown = ran.map_err(|e| format!("{case:?} {habits:?}: {e}"))?;
    let trace = trace.lock().unwrap();
    SpecModel::share_file_base().conforms(&trace).map_err(|e| {
        format!("{case:?} {habits:?}: the mount run is no behaviour of the spec: {e}")
    })?;
    crate::share_file_base_trace::count(&trace);
    Ok((shown, trace.action_names()))
}

/// `case` is a behaviour of the spec, and a second name of the page file
/// changes nothing the user sees; the spec actions of its trace.
fn check(case: &Case, habits: Habits) -> Result<Vec<String>, String> {
    let (shown, actions) = replayed(case, habits)?;
    if habits.second_name.is_none() {
        return Ok(actions);
    }
    let (one_name, _) = replayed(
        case,
        Habits {
            second_name: None,
            ..habits
        },
    )?;
    match shown
        .iter()
        .zip(&one_name)
        .position(|(two, one)| two != one)
    {
        None => Ok(actions),
        Some(i) => Err(format!(
            "{case:?} {habits:?}: after step {i} the second name shows.\n--- two names\n{:?}\n--- \
             one name\n{:?}",
            shown[i], one_name[i]
        )),
    }
}

/// The spec value of the user's save, in a mount run.
fn user_save(trace: &Option<Sink>, user: &User) {
    record_save(trace, user, Trace::user_save);
}

fn record_save(trace: &Option<Sink>, user: &User, record: fn(&mut Trace, &Path, &Path, bool)) {
    if let Some(trace) = trace {
        record(
            &mut trace.lock().unwrap(),
            user.page.parent().expect("the vault root"),
            &user.page,
            user.save_by == SaveBy::Rename,
        );
    }
}

/// Runs a fixed case. One with a start of Holon before a later step runs again
/// with the render right after each start, which can end the case's state.
/// `reach` counts the state the case is there for: the run as written must
/// raise it, as the run again with the render after each start may not.
fn check_fixed(
    case: &Case,
    habits: Habits,
    reach: Option<&AtomicUsize>,
) -> Result<Vec<String>, String> {
    let started = Instant::now();
    STARTED_BEFORE_A_LATER_STEP.store(false, Ordering::SeqCst);
    let before = reach.map(|count| count.load(Ordering::SeqCst));
    let actions = check(case, habits)?;
    if let (Some(count), Some(before)) = (reach, before) {
        if count.load(Ordering::SeqCst) == before {
            return Err(format!("{case:?} {habits:?} did not reach its state"));
        }
    }
    let as_written = started.elapsed();
    if habits.render == RenderAfter::TheLastStep
        && STARTED_BEFORE_A_LATER_STEP.load(Ordering::SeqCst)
    {
        let first = Habits {
            render: RenderAfter::NoStep,
            ..habits
        };
        check(case, first).map_err(|e| format!("with the render right after each start: {e}"))?;
    }
    let mut time = FIXED_CASES_TIME.lock().unwrap();
    time[0] += as_written;
    time[1] += started.elapsed() - as_written;
    Ok(actions)
}

fn print_fixed_cases_time() {
    println!(
        "FIXED CASES TIME [as written, again with the render right after each start]: {:?}",
        FIXED_CASES_TIME.lock().unwrap()
    );
}

fn check_all(cases: Vec<(Case, Habits)>) {
    let failed: Vec<String> = cases
        .iter()
        .filter_map(|(case, habits)| check_fixed(case, *habits, None).err())
        .collect();
    print_fixed_cases_time();
    assert!(
        failed.is_empty(),
        "{} static cases failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

/// The spec actions only the cases of a second name or a refused slot take.
const SLOT_FILE_ACTIONS: [&str; 8] = [
    "SecondName",
    "Plant",
    "TakeRefused",
    "MoveAway",
    "SwapBackFails",
    "SwapBackLeavesSlot",
    "EndExchange",
    "CloseExchange",
];

/// Fails for an action of ShareFileBase.tla among `expected` that no replayed
/// trace of this process took.
fn took_each(expected: impl Fn(&str) -> bool) {
    let counts = crate::share_file_base_trace::ACTION_COUNTS.lock().unwrap();
    println!("ACTION_COUNTS {counts:?}");
    let reordered = [&REORDERED_CASES, &REORDERED_STEPS].map(|n| n.load(Ordering::SeqCst));
    println!("REORDERED [cases, steps] {reordered:?}");
    let restarts = [&RESTARTS, &RESTARTS_WITH_A_HASH].map(|n| n.load(Ordering::SeqCst));
    println!("RESTARTS [all, with a loaded hash] {restarts:?}");
    let unreached: Vec<String> = SpecModel::share_file_base()
        .actions()
        .into_iter()
        .filter(|a| expected(a) && !counts.contains_key(a))
        .collect();
    assert!(
        unreached.is_empty(),
        "spec actions no replayed trace took: {unreached:?}"
    );
}

#[test]
fn a_registered_mount_file_takes_edits_after_boot() {
    check_all(
        static_cases()
            .into_iter()
            .map(|case| (case, Habits::default()))
            // Found by the generator: with its cut read in, the publish of a
            // paste writes no file, so the page keeps its second name.
            .chain([
                (
                    page_share(vec![Step::Foreign {
                        at_boot: false,
                        exit: Exit::PublishAfterCutSeen,
                    }]),
                    named(SecondName::InTheVault, SaveBy::InPlace),
                ),
                // Found by the generator: the render after the start reads the
                // outside edit in, then Holon edits that block.
                (
                    page_share(vec![
                        Step::ExchangeStaysOpen {
                            fault: OpenFault::SwapBack(SwapBackFault::NoExchange),
                            edited: EditedNow::SameBlock,
                            then: AfterFault::ReadFailsThenCrash,
                        },
                        Step::Outside {
                            edit: OutsideEdit::Content { pick: 2 },
                            seen: Seen::Late,
                        },
                        Step::HolonCrashed {
                            edit: Edit::Content { pick: 2 },
                            at: CrashAt::BeforeWrite,
                        },
                    ]),
                    Habits {
                        render: RenderAfter::OneStep,
                        ..Habits::default()
                    },
                ),
                // Found by the generator: two outside deletes leave the page
                // without blocks before an exchange of Holon's edit.
                (
                    page_share(vec![
                        Step::Outside {
                            edit: OutsideEdit::Delete { pick: 0 },
                            seen: Seen::Watch,
                        },
                        Step::Outside {
                            edit: OutsideEdit::Delete { pick: 0 },
                            seen: Seen::Watch,
                        },
                        Step::ExchangeStaysOpen {
                            fault: OpenFault::SwapBack(SwapBackFault::NoExchange),
                            edited: EditedNow::Nothing,
                            then: AfterFault::Read,
                        },
                    ]),
                    Habits {
                        render: RenderAfter::NoStep,
                        ..Habits::default()
                    },
                ),
                // Found by the generator: the new title of a held page moves
                // its file after the refusal of a title edit in it.
                (
                    Case {
                        kind: MountKind::BlockShare,
                        registered: Registered::BeforeBoot,
                        start: Start::FileOnDisk,
                        steps: vec![
                            Step::Outside {
                                edit: OutsideEdit::Title,
                                seen: Seen::Late,
                            },
                            Step::Foreign {
                                at_boot: false,
                                exit: Exit::TakeOut,
                            },
                        ],
                    },
                    Habits {
                        retitled: Some(Retitled {
                            at_the_name: AtTheName::Nothing,
                            sorts_first: false,
                        }),
                        render: RenderAfter::NoStep,
                        ..Habits::default()
                    },
                ),
                // Found by the generator: a notice names a block whose id the
                // store drew.
                (
                    page_share(vec![
                        Step::HolonRaced {
                            edit: Edit::Content { pick: 0 },
                            save: OutsideEdit::IdlessHeadline,
                            again: None,
                        },
                        Step::HolonRaced {
                            edit: Edit::Content { pick: 2 },
                            save: OutsideEdit::Delete { pick: 2 },
                            again: None,
                        },
                    ]),
                    Habits {
                        second_name: Some(SecondName::InTheVault),
                        render: RenderAfter::NoStep,
                        ..Habits::default()
                    },
                ),
            ])
            .collect(),
    );
    check_notices_without_an_exit();
    check_starts_held_for_edits_of_both();
    check_unseen_at_a_start();
    let reached = || {
        [
            &NOTICES_ENDED_BY_A_RENDER,
            &NOTICES_AFTER_A_REFUSED_WRITE,
            &STARTS_HELD_FOR_EDITS_OF_BOTH,
        ]
        .map(|n| n.load(Ordering::SeqCst))
    };
    let fixed = reached();
    let after_a_refusal = || {
        MOVES_AFTER_A_REFUSAL
            .each_ref()
            .map(|n| n.load(Ordering::SeqCst))
    };
    let fixed_after_a_refusal = after_a_refusal();
    proptest!(ProptestConfig::with_cases(16), |(case in any_case(), habits in any_habits())| {
        match check(&case, habits) {
            Err(red) if only_stays_after_a_refusal(&red) => println!("{red}"),
            checked => {
                checked.map_err(TestCaseError::fail)?;
            }
        }
    });
    let all_after_a_refusal = after_a_refusal();
    println!(
        "MOVES AT THE END OF A HOLD AFTER A REFUSED WRITE [drawn, file at the old name]: \
         random cases {:?}",
        [0, 1].map(|i| all_after_a_refusal[i] - fixed_after_a_refusal[i])
    );
    let all = reached();
    println!(
        "NOTICES WITHOUT AN EXIT [ended by a render, after a refused write] and STARTS HELD FOR \
         EDITS OF BOTH: fixed cases {fixed:?}, random cases {:?}",
        [0, 1, 2].map(|i| all[i] - fixed[i])
    );
    // Disabled in the trace cfg: Compare and Rename are the compare-then-rename
    // write, which `WriteDesign = "swap"` turns off; Done is the stutter step
    // no run emits.
    let not_traced = ["Compare", "Rename", "Done"];
    took_each(|a| !not_traced.contains(&a) && !SLOT_FILE_ACTIONS.contains(&a));
    assert!(
        RESTARTS_WITH_A_HASH.load(Ordering::SeqCst) > 0,
        "no restart loads a hash from the `file` rows"
    );
}

/// A file that keeps its old name is the known red only after a refused write
/// and with nothing at the new name. An example table: each row breaks one
/// condition of the first.
#[test]
fn a_file_stays_after_a_refusal_only_with_nothing_at_the_new_name() {
    let known = |after_a_refusal, old, new| {
        let red = took_the_new_name(after_a_refusal, old, new).expect_err("the file did not move");
        only_stays_after_a_refusal(&red)
    };
    let page = Some("* a page");
    assert!(known(true, page, None));
    assert!(
        !known(false, page, None),
        "no refused write before the hold"
    );
    assert!(!known(true, page, page), "a file is at the new name");
    assert!(!known(true, None, None), "the page's file is gone");
    assert_eq!(took_the_new_name(true, None, page), Ok(()));
    let mount = took_the_new_name(true, page, None).unwrap_err();
    assert!(
        !only_stays_after_a_refusal(&format!("{mount}\nordinary file: the store lost the edit")),
        "the ordinary file is red too"
    );
}

/// The write of Holon's edit is refused, then the held page gets a new title:
/// its file takes the name of the title when the hold ends, as in each case of
/// [`a_registered_mount_file_takes_edits_after_boot`]. An own test, because the
/// known-red row covers only this case of that property.
#[test]
fn a_page_retitled_in_its_hold_after_a_refused_write_moves_its_file() {
    let case = page_share(vec![
        Step::HolonRefused(Edit::Content { pick: 0 }),
        Step::Foreign {
            at_boot: false,
            exit: Exit::TakeOut,
        },
    ]);
    let habits = Habits {
        retitled: Some(Retitled {
            at_the_name: AtTheName::Nothing,
            sorts_first: false,
        }),
        render: RenderAfter::NoStep,
        ..Habits::default()
    };
    check(&case, habits).unwrap_or_else(|e| panic!("{e}"));
}

// The static cases of the same property for a page file with a second name and
// for a refused slot: own tests, as one test with all cases takes more than the
// time limit of a test.

#[test]
fn a_page_file_with_two_names_or_a_refused_slot_takes_edits_after_boot() {
    check_all([crashes_with_a_second_name(), refused_slots()].concat());
    took_each(|a| SLOT_FILE_ACTIONS.contains(&a) && !a.contains("SwapBack"));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(a_page_replaced_by_an_equal_file_between_two_writes())
        .unwrap_or_else(|e| panic!("{e}"));
    let reached =
        [&EXCHANGED_WITH_TWO_NAMES, &BOOTED_WITH_TWO_NAMES].map(|n| n.load(Ordering::SeqCst));
    assert!(
        !reached.contains(&0),
        "no exchange or no boot met a page file with two names: {reached:?}"
    );
}

/// A save without a change puts another file at the page between a write that
/// did not land and one that dies in its exchange. No trace: the spec has no
/// save of an equal text.
async fn a_page_replaced_by_an_equal_file_between_two_writes() -> Result<(), String> {
    let habits = named(SecondName::OutsideTheVault, SaveBy::Rename);
    let (registered, start) = (Registered::BeforeBoot, Start::FileOnDisk);
    let mut run = Run::start(MountKind::PageShare, registered, start, true, habits, None).await?;
    run.step(0, &Step::HolonRefused(Edit::Content { pick: 0 }))
        .await?;
    run.user.write(&read_page(&run.v.path)?)?;
    run.user.name_again()?;
    let crashed = Step::HolonCrashed {
        edit: Edit::Content { pick: 1 },
        at: CrashAt::AfterExchange,
    };
    run.step(1, &crashed).await?;
    run.user.second_name_is_the_users()
}

#[test]
fn a_page_whose_save_waits_at_the_slot_gets_it_back() {
    check_all(open_exchanges());
    took_each(|a| {
        SLOT_FILE_ACTIONS.contains(&a) && (a.contains("SwapBack") || a.contains("Exchange"))
    });
}

#[test]
fn a_newer_save_beside_an_open_exchange_is_read_in() {
    check_all(open_exchanges_under_an_edit());
    took_each(|a| a == "EndExchange" || a == "CloseExchange");
}

/// What keeps a "Publish it here" from its end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PublishCut {
    Open(OpenFault),
    /// The file at the slot is another program's, until the user moves it.
    ForeignSlot,
    Dies(CrashAt),
}

/// A shared page with its file, held because the user pasted the block of
/// another page: the run, that block and the held text.
async fn held_for_a_paste() -> Result<(Run, EntityUri, String), String> {
    let mut run = shared_page_on_disk().await?;
    let foreign = run.block_of_the_other_page(0);
    run.write_other_page(None)?;
    run.see_other_page().await?;
    let pasted = with_a_paste(&read_page(&run.v.path)?, 0);
    run.user.write(&pasted)?;
    let seen = run.controller.on_file_changed(&run.v.path).await;
    run.holds_the_foreign_id(seen, &foreign)?;
    Ok((run, foreign, pasted))
}

/// No trace: the spec has no publish that a save races, no store error and no
/// peer that deletes.
async fn shared_page_on_disk() -> Result<Run, String> {
    shared_page(Start::FileOnDisk).await
}

async fn shared_page(start: Start) -> Result<Run, String> {
    let registered = Registered::BeforeBoot;
    let habits = Habits::default();
    Run::start(MountKind::PageShare, registered, start, true, habits, None).await
}

/// Runs `case` over each of `cases`, of which there are few enough that nothing
/// is drawn.
fn each_case<C: std::fmt::Debug + Copy, F: Future<Output = Result<(), String>>>(
    cases: impl IntoIterator<Item = C>,
    case: impl Fn(C) -> F,
) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let failed: Vec<String> = cases
        .into_iter()
        .filter_map(|c| {
            let ran = runtime.block_on(case(c));
            ran.err().map(|e| format!("{c:?}: {e}"))
        })
        .collect();
    assert!(
        failed.is_empty(),
        "{} cases failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

/// "Publish it here" whose exchange does not end adds the paste to the store
/// one time, also when the user publishes again, and leaves each text that it
/// took off the page in one kept copy.
#[test]
fn a_publish_whose_exchange_does_not_end_adds_the_paste_once() {
    let crashes = [
        CrashAt::BeforeWrite,
        CrashAt::AfterExchange,
        CrashAt::BeforeSwapBack,
        CrashAt::AfterSlotEmptied,
    ];
    let cases = OpenFault::ALL
        .into_iter()
        .chain(SwapBackFault::ALL.map(OpenFault::SwapBackAndCopy))
        .map(PublishCut::Open)
        .chain([PublishCut::ForeignSlot])
        .flat_map(|cut| [(cut, false), (cut, true)])
        .chain(crashes.map(|at| (PublishCut::Dies(at), true)));
    each_case(cases, |(cut, restart)| a_publish_does_not_end(cut, restart));
}

async fn a_publish_does_not_end(cut: PublishCut, restart: bool) -> Result<(), String> {
    let (mut run, foreign, pasted) = held_for_a_paste().await?;
    let store = blocks(&run.v);
    let (copies, calls) = (run.kept_copies()?, run.v.disclosures.calls().len());
    let outside = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
    let (saved, newer) = (SavedInAWrite::default(), TextSavedInAWrite::default());
    run.fs.wrote_file.store(false, Ordering::SeqCst);
    let raced = match cut {
        PublishCut::Open(fault) => fault.raced(),
        PublishCut::ForeignSlot => false,
        PublishCut::Dies(at) => at == CrashAt::BeforeSwapBack,
    };
    if raced {
        run.save_in_the_write(50, &saved);
    }
    match cut {
        PublishCut::Open(fault) => {
            if fault.saved_twice() {
                run.save_over_holons_text(60, &OutsideEdit::IdlessHeadline, &newer);
            }
            *run.fs.open_fault.lock().unwrap() = Some(fault);
        }
        PublishCut::ForeignSlot => plant_after_the_exchange(&run.v.path, outside.path())?,
        PublishCut::Dies(at) => *run.fs.crash.lock().unwrap() = Some(at),
    }
    let publish = Exit::PublishCopy.transition();
    let fired = run.fire("cut", publish).await;
    stop_acting_in_exchanges_of(&run.v.path);
    run.fs.save_before_write.lock().unwrap().take();
    run.fs.save_after_exchange.lock().unwrap().take();
    if run.fs.crash.lock().unwrap().take().is_some() {
        return Err(format!("the publish never reached its cut: {fired:?}"));
    }
    // The read after the failed exit puts the save into a copy.
    let ends_at_once = matches!(cut, PublishCut::Open(OpenFault::SwapBack(_)));
    if (blocks(&run.v) != store) != ends_at_once {
        return Err(format!(
            "the store after the cut publish: {:?}",
            blocks(&run.v)
        ));
    }
    let expect = saved.lock().unwrap().take().transpose()?;
    let (page, at_slot) = (read_page(&run.v.path)?, slot_of(&run.v.path));
    let left = match cut {
        PublishCut::ForeignSlot => None,
        _ if ends_at_once => {
            let Some(Expect::Exists { text }) = &expect else {
                return Err(format!("the save in the publish is {expect:?}"));
            };
            let kept = run.kept_copies()?.into_values();
            Some(
                kept.into_iter()
                    .find(|kept| kept.contains(text.as_str()))
                    .ok_or("the save is in no copy")?,
            )
        }
        _ => run.slot_text()?,
    };
    if matches!(cut, PublishCut::Open(_)) && !ends_at_once {
        run.holds_beside_the_slot().await?;
    }
    if !matches!(cut, PublishCut::Dies(_)) {
        if !fired?.iter().any(|c| c.contains(" failed")) {
            return Err("the cut publish is not disclosed".to_string());
        }
        run.a_held_notice_has_its_exit()?;
    }
    *run.fs.open_fault.lock().unwrap() = None;
    if cut == PublishCut::ForeignSlot {
        run.holds_beside_the_slot().await?;
        std::fs::remove_file(&at_slot).map_err(|e| format!("move the file away: {e}"))?;
    }
    let seen = match restart {
        true => {
            run.reopen(false).await?;
            let seen = scan(&mut run.controller, &run.v).await?;
            seen.ok_or("the page file is gone")?
        }
        false => run.controller.on_file_changed(&run.v.path).await,
    };
    let unpublished = match cut {
        PublishCut::Open(fault) => fault.save_is_on_the_page(),
        PublishCut::ForeignSlot => false,
        PublishCut::Dies(at) => at == CrashAt::BeforeWrite,
    };
    if unpublished {
        run.holds_the_foreign_id(seen, &foreign)?;
        run.unseen.extend(expect.clone());
        run.still_holds(Exit::PublishCopy, &with_the_save(pasted, expect))?;
        run.fire_exit(0, publish).await?;
    } else {
        ingested(seen, "the read of Holon's text")?;
        run.still_holds(Exit::PublishCopy, &page)?;
    }
    run.seen_all()?;
    for boot in [false, true] {
        if boot {
            run.restart(false).await?;
        }
        run.is_published_once(&foreign)?;
        run.has_new_copy(&copies, calls, left.clone())?;
    }
    Ok(())
}

/// The publish stays open beside a save at the slot that no copy can take; the
/// user moves that save away.
async fn a_publish_with_its_slot_emptied_by_the_user() -> Result<(Run, EntityUri), String> {
    let (mut run, foreign, _) = held_for_a_paste().await?;
    let saved = SavedInAWrite::default();
    run.fs.wrote_file.store(false, Ordering::SeqCst);
    run.save_in_the_write(50, &saved);
    *run.fs.open_fault.lock().unwrap() =
        Some(OpenFault::SwapBackAndCopy(SwapBackFault::NoExchange));
    run.fire("cut", Exit::PublishCopy.transition()).await?;
    run.holds_beside_the_slot().await?;
    *run.fs.open_fault.lock().unwrap() = None;
    std::fs::remove_file(slot_of(&run.v.path)).map_err(|e| format!("move the save away: {e}"))?;
    Ok((run, foreign))
}

/// A peer deletes a block of the page after a publish that the user ended, with
/// a read in between or not. The text of the page is the known one once it was
/// read in, so the next start reads nothing a second time.
#[test]
fn a_block_deleted_after_an_open_publish_stays_deleted() {
    each_case(
        [(false, false), (false, true), (true, false), (true, true)],
        |(read, clean)| async move {
            let (mut run, foreign) = a_publish_with_its_slot_emptied_by_the_user().await?;
            if read {
                run.watch().await?;
            }
            let gone = EntityUri::block(HEADLINES[0]);
            run.v.forget(&gone);
            let pasted = doc_children(&run.v)
                .into_iter()
                .find(|b| b.content == "pasted 0")
                .map(|b| b.id);
            if let Some(pasted) = &pasted {
                run.v.forget(pasted);
            }
            run.restart(clean).await?;
            let store = doc_children(&run.v);
            if let Some(back) = store
                .iter()
                .find(|b| b.id == gone || Some(&b.id) == pasted.as_ref())
            {
                return Err(format!("{} is back after its delete", back.id));
            }
            match read {
                true => Ok(()),
                false => run.is_published_once(&foreign),
            }
        },
    );
}

/// The store refuses the read of a page whose publish is open. The text is
/// unknown to Holon until a read went through, so the next read takes the
/// user's edit in: in the same session, or after a start.
#[test]
fn an_edit_whose_read_beside_an_open_publish_fails_is_read_later() {
    // A line without an id is new at each read, so only the edit of a block
    // that has one shows a known text that moved too early.
    let edits = [false, true].map(|with_id| [None, Some(false), Some(true)].map(|r| (with_id, r)));
    each_case(
        edits
            .into_iter()
            .flatten()
            .flat_map(|(with_id, r)| [false, true].map(|takes_page| (with_id, r, takes_page))),
        |(with_id, restart, takes_page)| async move {
            let (mut run, foreign) = a_publish_with_its_slot_emptied_by_the_user().await?;
            let edit = match with_id {
                true => OutsideEdit::Content { pick: 0 },
                false => OutsideEdit::IdlessHeadline,
            };
            let expect = run.user.edit(70, &edit)?;
            let refuses = match takes_page {
                true => run.v.refuses_after_the_page.clone(),
                false => run.v.refuses_ingests.clone(),
            };
            refuses.store(true, Ordering::SeqCst);
            let seen = run.watch().await;
            refuses.store(false, Ordering::SeqCst);
            if seen.is_ok() || holds(&run.v, &expect).is_ok() {
                return Err(format!("the store took the edit in: {seen:?}"));
            }
            match restart {
                Some(clean) => run.restart(clean).await?,
                // A failed read is tried again after its backoff.
                None => {
                    tokio::time::sleep(holon_filesystem::writeback_net::CATCH_UP_BACKOFF).await;
                    run.watch().await?
                }
            }
            holds(&run.v, &expect)?;
            run.is_published_once(&foreign)
        },
    );
}

/// How a publish ends that does not land.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PublishFails {
    /// The file system refuses the exchange.
    Refused,
    /// The user saves before the exchange.
    Raced,
}

/// A stop cut Holon's write of a new block, a peer deleted the block, and the
/// user pasted a block of another page while Holon was closed. The boot holds
/// the page for the paste and leaves the cut write undecided; the deleted block
/// stays deleted after the publish, also after one that did not land.
#[test]
fn a_block_of_a_cut_write_stays_deleted_after_a_publish() {
    let failures = [PublishFails::Refused, PublishFails::Raced];
    each_case(
        [(None, false)].into_iter().chain(
            failures
                .into_iter()
                .flat_map(|fails| [(Some(fails), false), (Some(fails), true)]),
        ),
        |(fails, restart)| a_publish_over_a_cut_write(fails, restart),
    );
}

async fn a_publish_over_a_cut_write(
    fails: Option<PublishFails>,
    restart: bool,
) -> Result<(), String> {
    let mut run = shared_page_on_disk().await?;
    let foreign = run.block_of_the_other_page(0);
    run.write_other_page(None)?;
    run.see_other_page().await?;
    run.fs.wrote_file.store(false, Ordering::SeqCst);
    *run.fs.crash.lock().unwrap() = Some(CrashAt::AfterExchange);
    let cut = run.apply(2, &Edit::NewHeadline).await;
    let added = holon_headline_id(2);
    if cut.is_ok() || !ids_on_disk(&run.v)?.contains(&added.to_string()) {
        return Err(format!("the write was not cut after its exchange: {cut:?}"));
    }
    run.v.forget(&added);
    run.user.write(&with_a_paste(&read_page(&run.v.path)?, 0))?;
    run.reopen(false).await?;
    let seen = scan(&mut run.controller, &run.v).await?;
    run.holds_the_foreign_id(seen.ok_or("the page file is gone")?, &foreign)?;
    let saved = SavedInAWrite::default();
    if let Some(fails) = fails {
        match fails {
            PublishFails::Refused => run.fs.refuses_exchange.store(true, Ordering::SeqCst),
            PublishFails::Raced => run.save_in_the_write(50, &saved),
        }
        run.fire("cut", Exit::PublishCopy.transition()).await?;
        run.fs.refuses_exchange.store(false, Ordering::SeqCst);
        if !run.controller.is_held(&run.v.path) {
            return Err("the publish that did not land ended the hold".to_string());
        }
        if restart {
            run.reopen(false).await?;
            let seen = scan(&mut run.controller, &run.v).await?;
            run.holds_the_foreign_id(seen.ok_or("the page file is gone")?, &foreign)?;
        }
    }
    let saved = saved.lock().unwrap().take().transpose()?;
    if saved.is_some() != (fails == Some(PublishFails::Raced)) {
        return Err(format!("the save in the publish is {saved:?}"));
    }
    run.fire_exit(0, Exit::PublishCopy.transition()).await?;
    for boot in [false, true] {
        if boot {
            run.restart(false).await?;
        }
        run.is_published_once(&foreign)?;
        if doc_children(&run.v).iter().any(|b| b.id == added) {
            return Err(format!("{added} is back after its delete (boot {boot})"));
        }
        if let Some(saved) = &saved {
            holds(&run.v, saved)?;
        }
    }
    Ok(())
}

/// The notice that names a save at the slot shows as long as the save is there,
/// also after a read that brings the page and the store in step.
#[test]
fn the_notice_of_a_full_slot_outlives_a_read_of_the_page() {
    each_case(SwapBackFault::ALL, |fault| async move {
        let mut run = shared_page_on_disk().await?;
        let (copies, calls) = (run.kept_copies()?, run.v.disclosures.calls().len());
        let saved = SavedInAWrite::default();
        run.fs.wrote_file.store(false, Ordering::SeqCst);
        run.save_in_the_write(50, &saved);
        *run.fs.open_fault.lock().unwrap() = Some(OpenFault::SwapBackAndCopy(fault));
        let written = run.apply(1, &Edit::Content { pick: 0 }).await;
        let at_slot = run.slot_text()?;
        if at_slot.is_none() || !run.a_stall_shows() {
            return Err(format!("no notice of a save at the slot: {written:?}"));
        }
        let expect = run.user.edit(60, &OutsideEdit::Content { pick: 1 })?;
        run.watch().await?;
        holds(&run.v, &expect)?;
        file_matches_store(&run.v)?;
        if run.slot_text()? != at_slot || !run.a_stall_shows() {
            return Err(format!(
                "the read ended the notice of the slot, which holds {:?}",
                run.slot_text()?
            ));
        }
        *run.fs.open_fault.lock().unwrap() = None;
        run.watch().await?;
        if run.a_stall_shows() {
            return Err("the notice outlives the save at the slot".to_string());
        }
        run.a_landed_write_leaves_no_record()?;
        run.has_new_copy(&copies, calls, at_slot)
    });
}

/// When another program puts a file at the slot that no exchange left there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AtTheEmptySlot {
    BeforeTheWrite,
    /// Holon found the slot empty and did not put its own text there yet.
    AfterTheCheck,
}

/// What Holon writes while that file is at the slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriteOfThePage {
    Edit,
    Publish,
    /// The page has no file yet, so the write exchanges nothing.
    Create,
}

/// A write replaces and removes no file at the slot that no exchange left
/// there: that file keeps its bytes and is named, the page keeps its text, and
/// after the user moved the file the write lands.
#[test]
fn a_file_at_the_slot_outlives_a_write_and_a_publish() {
    let cases = [
        AtTheEmptySlot::BeforeTheWrite,
        AtTheEmptySlot::AfterTheCheck,
    ];
    let writes = [
        WriteOfThePage::Edit,
        WriteOfThePage::Publish,
        WriteOfThePage::Create,
    ];
    each_case(
        cases
            .into_iter()
            .flat_map(|at| writes.map(|write| (at, write))),
        |(at, write)| a_file_is_at_the_empty_slot(at, write),
    );
}

async fn a_file_is_at_the_empty_slot(
    at: AtTheEmptySlot,
    write: WriteOfThePage,
) -> Result<(), String> {
    const PLANTED: &str = "* planted\n";
    let (mut run, foreign) = match write {
        WriteOfThePage::Edit => (shared_page_on_disk().await?, None),
        WriteOfThePage::Create => (shared_page(Start::NotWritten).await?, None),
        WriteOfThePage::Publish => {
            let (run, foreign, _) = held_for_a_paste().await?;
            (run, Some(foreign))
        }
    };
    let slot = slot_of(&run.v.path);
    let mut page = std::fs::read_to_string(&run.v.path).ok();
    let (dir, store) = (run.v.path.parent().expect("the vault root"), blocks(&run.v));
    let dir = dir.to_path_buf();
    match at {
        AtTheEmptySlot::BeforeTheWrite => {
            std::fs::write(&slot, PLANTED).map_err(|e| format!("plant: {e}"))?
        }
        AtTheEmptySlot::AfterTheCheck => {
            let (beside, of, slot) = (dir.clone(), run.v.path.clone(), slot.clone());
            let name = format!(".{}", of.file_name().unwrap().to_string_lossy());
            let plant = move |staged: &Path| {
                let staged_name = staged.file_name().unwrap().to_string_lossy();
                if staged.parent() == Some(&beside) && staged_name.starts_with(&name) {
                    std::fs::write(&slot, PLANTED).expect("plant at the slot");
                }
            };
            plant_at_staging_names(dir.clone(), Arc::new(plant));
        }
    }
    let calls = run.v.disclosures.calls().len();
    let edit = Edit::Content { pick: 0 };
    let mut written = match write {
        WriteOfThePage::Publish => run
            .fire("refused", Exit::PublishCopy.transition())
            .await
            .map(|_| ()),
        _ => run.apply(1, &edit).await.map(|_| ()),
    };
    stop_planting_at_staging_names(&dir);
    let created = write == WriteOfThePage::Create && at == AtTheEmptySlot::AfterTheCheck;
    if created {
        file_matches_store(&run.v)?;
        page = std::fs::read_to_string(&run.v.path).ok();
        if read_page(&slot)? != PLANTED {
            return Err("the new page file changed the file at the slot".to_string());
        }
        // The write needed no slot; the next one does.
        written = run.apply(3, &edit).await.map(|_| ());
    }
    let now = (std::fs::read_to_string(&run.v.path).ok(), read_page(&slot));
    if now != (page.clone(), Ok(PLANTED.to_string())) {
        return Err(format!(
            "the write ({written:?}) changed the page or the file at the slot: {now:?}"
        ));
    }
    let notices = run.v.disclosures.calls().split_off(calls);
    let at_slot = slot.display().to_string();
    if !notices.iter().any(|c| c.contains(&at_slot)) {
        return Err(format!("no notice names the slot: {notices:?}"));
    }
    std::fs::remove_file(&slot).map_err(|e| format!("move the file away: {e}"))?;
    if let Some(foreign) = foreign {
        if blocks(&run.v) != store || !run.controller.is_held(&run.v.path) {
            return Err(format!(
                "the refused publish did not leave the page held: {:?}",
                blocks(&run.v)
            ));
        }
        run.fire_exit(0, Exit::PublishCopy.transition()).await?;
        return run.is_published_once(&foreign);
    }
    run.apply(2, &edit).await?;
    run.store_has(2)?;
    file_matches_store(&run.v)?;
    run.a_landed_write_leaves_no_record()
}

/// What follows the stop of a write, while another program's file is at the
/// slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AfterTheStop {
    Start,
    /// No start: only that one step of the write failed, and Holon reads the
    /// page next.
    Read,
    /// The next start stops too.
    StopAgain(CrashAt),
    /// The next start cannot make a kept copy.
    NoCopy,
}

/// The text of a page that another program put at the slot: it has none of the
/// blocks of the page.
fn planted_page() -> String {
    format!(
        ":PROPERTIES:\n:ID: {DOC_ID}\n:END:\n#+TITLE: Notes\n* planted\n:PROPERTIES:\n:ID: \
         {PLANTED_BLOCK}\n:END:\n"
    )
}

/// The one block of [`planted_page`].
const PLANTED_BLOCK: &str = "20260908T096000";

/// A write stops, and another program puts a file with one name at the slot.
/// No text is lost silently: each text that was on the page, in the store or at
/// the slot is on the page, unchanged in the store, or in exactly one kept copy
/// that a notice names. The file at the slot gets on the page only when the
/// stopped write had made an exchange.
///
/// Every case of the input space runs, so there is nothing to draw.
#[test]
fn a_file_at_the_slot_after_a_stopped_write_replaces_no_text_silently() {
    let creates = [
        CrashAt::BeforeWrite,
        CrashAt::AfterWrite,
        CrashAt::AfterBaseSaved,
        CrashAt::BeforeIntentDropped,
    ]
    .map(|at| (WriteOfThePage::Create, at));
    let edits = [
        CrashAt::BeforeWrite,
        CrashAt::AfterExchange,
        CrashAt::AfterSlotEmptied,
        CrashAt::AfterBaseSaved,
        CrashAt::BeforeIntentDropped,
    ]
    .map(|at| (WriteOfThePage::Edit, at));
    each_case(
        [
            Kind::HardLinkToFile,
            Kind::LinkToFile,
            Kind::Dangling,
            Kind::Fifo,
        ]
        .map(|kind| (true, kind))
        .into_iter()
        .chain([(false, Kind::HardLinkToFile)]),
        another_file_at_the_slot_stops_only_its_page,
    );
    each_case(
        creates.into_iter().chain(edits).flat_map(|(write, at)| {
            let put_back = [
                CrashAt::StagedInTheSwapBackOfTheBoot,
                CrashAt::InTheSwapBackOfTheBoot,
            ]
            .into_iter()
            .filter(move |_| exchange_is_recorded(write, at));
            [
                AfterTheStop::Start,
                AfterTheStop::Read,
                AfterTheStop::StopAgain(CrashAt::AfterTheCopy),
                AfterTheStop::NoCopy,
            ]
            .into_iter()
            .chain(put_back.map(AfterTheStop::StopAgain))
            .map(move |then| (write, at, then))
        }),
        |(write, at, then)| a_file_comes_to_the_slot_after_a_stop(write, at, then),
    );
    each_case(SwapBackFault::ALL, a_file_replaces_the_save_at_the_slot);
    each_case([false, true], a_file_comes_after_the_record_stays);
    each_case([false, true], a_page_taken_from_its_row_keeps_holons_text);
    each_case([false, true], a_page_taken_from_its_row_ends_its_exchange);
}

/// The store fails to clear the record of an exchange whose slot is empty: in
/// the write itself, or at the start after a stop (`at_the_start`). The
/// exchange stays a recorded one for this run of Holon and for the next.
async fn a_file_comes_after_the_record_stays(at_the_start: bool) -> Result<(), String> {
    let mut run = shared_page_on_disk().await?;
    run.fs.wrote_file.store(false, Ordering::SeqCst);
    if at_the_start {
        *run.fs.crash.lock().unwrap() = Some(CrashAt::AfterExchange);
        let written = run.apply(1, &Edit::Content { pick: 0 }).await;
        run.died(&written)?;
        run.reopen(false).await?;
    }
    run.v.keeps_records.store(true, Ordering::SeqCst);
    let done = match at_the_start {
        true => format!("{:?}", scan(&mut run.controller, &run.v).await?),
        false => format!("{:?}", run.apply(1, &Edit::Content { pick: 0 }).await),
    };
    run.v.keeps_records.store(false, Ordering::SeqCst);
    if run.a_landed_write_leaves_no_record().is_ok() || run.slot_text()?.is_some() {
        return Err(format!("the slot is not empty beside its record: {done}"));
    }
    let (slot, planted) = (slot_of(&run.v.path), planted_page());
    put_another_file_at(&slot, planted.as_bytes()).map_err(|e| format!("plant: {e}"))?;
    let (page, store) = (Some(read_page(&run.v.path)?), render(&run.v)?);
    let calls = run.v.disclosures.calls().len();
    for restart in [false, true] {
        // The planted file is read in or held.
        if restart {
            run.reopen(false).await?;
            let _ = scan(&mut run.controller, &run.v).await?;
        } else {
            let _ = run.watch().await;
        }
        run.texts_are_kept(&page, &store, &planted, calls)?;
        let now = (read_page(&run.v.path)?, run.slot_text()?);
        if now != (planted.clone(), None) {
            return Err(format!(
                "the file did not go from the slot to the page (restart {restart}): {now:?}"
            ));
        }
    }
    run.a_landed_write_leaves_no_record()
}

/// Another row takes the page from the row of the page file while the exchange
/// of a stopped write is open. The start and a later read of the page keep
/// Holon's text, at once or after a stop (`restart`) between them.
async fn a_page_taken_from_its_row_keeps_holons_text(restart: bool) -> Result<(), String> {
    let mut run = shared_page_on_disk().await?;
    run.fs.wrote_file.store(false, Ordering::SeqCst);
    *run.fs.crash.lock().unwrap() = Some(CrashAt::AfterExchange);
    let written = run.apply(1, &Edit::Content { pick: 0 }).await;
    run.died(&written)?;
    run.take_the_page_from_its_row()?;
    run.reopen(false).await?;
    let started = scan(&mut run.controller, &run.v).await?;
    if restart {
        run.reopen(false).await?;
        let _ = scan(&mut run.controller, &run.v).await?;
    }
    let read = run.watch().await;
    run.store_has(1)
        .map_err(|e| format!("{e} (start: {started:?}, read: {read:?})"))?;
    file_matches_store(&run.v)?;
    match run.slot_text()? {
        None => run.a_landed_write_leaves_no_record(),
        Some(left) => Err(format!("the exchange did not end; the slot holds {left:?}")),
    }
}

/// Another row takes the page from the row of a page file with a second name
/// while the exchange of a stopped write is open. The kept record of the
/// exchange lets the start take the file at the slot, and only that file: with
/// `planted`, a second name of another program's file is there instead.
async fn a_page_taken_from_its_row_ends_its_exchange(planted: bool) -> Result<(), String> {
    let habits = named(SecondName::OutsideTheVault, SaveBy::InPlace);
    let (registered, start) = (Registered::BeforeBoot, Start::FileOnDisk);
    let mut run = Run::start(MountKind::PageShare, registered, start, true, habits, None).await?;
    run.user.name_again()?;
    run.fs.wrote_file.store(false, Ordering::SeqCst);
    *run.fs.crash.lock().unwrap() = Some(CrashAt::AfterExchange);
    let written = run.apply(1, &Edit::Content { pick: 0 }).await;
    run.died(&written)?;
    run.take_the_page_from_its_row()?;
    let outside = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
    let calls = run.v.disclosures.calls().len();
    let slot = slot_of(&run.v.path);
    if planted {
        let other = outside.path().join("other");
        std::fs::write(&other, PLANTED).map_err(|e| format!("other: {e}"))?;
        std::fs::remove_file(&slot).map_err(|e| format!("empty the slot: {e}"))?;
        std::fs::hard_link(&other, &slot).map_err(|e| format!("plant at the slot: {e}"))?;
    }
    run.reopen(false).await?;
    let started = scan(&mut run.controller, &run.v).await?;
    if planted {
        run.the_start_leaves_the_slot(&Entry::File(PLANTED.to_vec()), calls)?;
        std::fs::remove_file(&slot).map_err(|e| format!("move the file away: {e}"))?;
        run.watch().await?;
    }
    if let Some(left) = run.slot_text()? {
        return Err(format!(
            "the exchange did not end ({started:?}); the slot holds {left:?}"
        ));
    }
    run.a_landed_write_leaves_no_record()?;
    run.store_has(1)?;
    run.user.second_name_is_the_users()?;
    file_matches_store(&run.v)
}

/// The last run stopped in a write, and another program put an entry of its
/// own at the slot: a second name of its file, a link to it or to nothing, or a
/// fifo. The start goes on for the other pages; one notice names the slot until
/// the entry is gone: a hold while the page file is there (`page_on_disk`),
/// else a stall. The hold's discard, a later net pass and a later read leave
/// the entry and its target as they are.
async fn another_file_at_the_slot_stops_only_its_page(
    (page_on_disk, entry): (bool, Kind),
) -> Result<(), String> {
    let (registered, start) = (Registered::BeforeBoot, Start::FileOnDisk);
    let kind = MountKind::PageShare;
    let mut run = Run::start(kind, registered, start, true, Habits::default(), None).await?;
    run.write_other_page(None)?;
    run.see_other_page().await?;
    run.fs.wrote_file.store(false, Ordering::SeqCst);
    *run.fs.crash.lock().unwrap() = Some(CrashAt::AfterExchange);
    let written = run.apply(1, &Edit::Content { pick: 0 }).await;
    run.died(&written)?;
    let outside = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
    let (slot, other) = (slot_of(&run.v.path), outside.path().join("other"));
    let missing = outside.path().join("missing");
    std::fs::write(&other, PLANTED).map_err(|e| format!("other: {e}"))?;
    std::fs::remove_file(&slot).map_err(|e| format!("empty the slot: {e}"))?;
    let planted = match entry {
        Kind::HardLinkToFile => std::fs::hard_link(&other, &slot),
        Kind::LinkToFile => std::os::unix::fs::symlink(&other, &slot),
        Kind::Dangling => std::os::unix::fs::symlink(&missing, &slot),
        Kind::Fifo => std::process::Command::new("mkfifo")
            .arg(&slot)
            .status()
            .and_then(|made| match made.success() {
                true => Ok(()),
                false => Err(std::io::Error::other(format!("mkfifo: {made}"))),
            }),
        other => panic!("no slot case for {other:?}"),
    };
    planted.map_err(|e| format!("plant a {entry:?} at the slot: {e}"))?;
    let foreign = || {
        let entries: BTreeMap<PathBuf, Entry> = [&slot, &other, &missing]
            .into_iter()
            .filter_map(|path| Some((path.clone(), entry_of(path)?)))
            .collect();
        let metadata = metadata_of(&entries);
        (entries, metadata)
    };
    let before = foreign();
    let unchanged = |when: &str| match foreign() {
        now if now == before => Ok(()),
        now => Err(format!(
            "{when} changed what is not Holon's: {before:?} -> {now:?}"
        )),
    };
    if !page_on_disk {
        std::fs::remove_file(&run.v.path).map_err(|e| format!("remove the page: {e}"))?;
    }
    let calls = run.v.disclosures.calls().len();
    run.reopen(false).await?;
    let started = scan(&mut run.controller, &run.v).await;
    // The boot's sweep cannot write the page file past the slot; a real start
    // goes on after it.
    let sweep = "the boot's sweep of pages without a file: ";
    match (page_on_disk, started) {
        (true, Ok(_)) => {}
        (false, Err(e)) if e.starts_with(sweep) && e.contains("is in the way") => {}
        (_, other) => return Err(format!("premise: the start gives {other:?}")),
    }
    run.the_start_leaves_the_slot(&before.0[&slot], calls)?;
    let edit = format!(":PROPERTIES:\n:ID: {OTHER_PAGE}\n:END:\n#+TITLE: Other\n* other edit\n");
    std::fs::write(run.other_page_path(), edit).map_err(|e| format!("write Other.org: {e}"))?;
    run.see_other_page().await?;
    if !run
        .v
        .store
        .lock()
        .unwrap()
        .values()
        .any(|b| b.content == "other edit")
    {
        return Err("the other page was not read after the start".to_string());
    }
    let calls = run.v.disclosures.calls().len();
    if page_on_disk {
        let discarded = run.fire("0", Exit::Discard.transition()).await?;
        unchanged(&format!("the discard {discarded:?}"))?;
        run.controller
            .drive_writeback_net()
            .await
            .map_err(|e| format!("drive the net: {e:#}"))?;
        run.watch().await?;
        unchanged("a net pass and a read after the discard")?;
    }
    if entry_of(&slot).is_some() {
        std::fs::remove_file(&slot).map_err(|e| format!("move the file away: {e}"))?;
    }
    match page_on_disk {
        true => run.watch().await?,
        false => run
            .controller
            .drive_writeback_net()
            .await
            .map_err(|e| format!("drive the net: {e:#}"))?,
    }
    let page = run.v.path.display().to_string();
    let after = &run.v.disclosures.calls()[calls..];
    let lifted = match page_on_disk {
        true => after
            .iter()
            .any(|c| c.starts_with(&format!("cleared {page} "))),
        false => after.contains(&format!("resumed {page}")),
    };
    if !lifted || run.controller.is_held(&run.v.path) {
        return Err(format!(
            "the notice stays after the file at the slot is gone: {after:?}"
        ));
    }
    run.store_has(1)
}

/// No stop: the swap back of a write failed, and another program puts its file
/// over the save at the slot.
async fn a_file_replaces_the_save_at_the_slot(fault: SwapBackFault) -> Result<(), String> {
    let mut run = shared_page_on_disk().await?;
    run.fs.wrote_file.store(false, Ordering::SeqCst);
    run.save_in_the_write(50, &SavedInAWrite::default());
    *run.fs.open_fault.lock().unwrap() = Some(OpenFault::SwapBack(fault));
    let _ = run.apply(1, &Edit::Content { pick: 0 }).await;
    *run.fs.open_fault.lock().unwrap() = None;
    // The planted file deletes the block Holon changed; the read puts it back.
    let changed = doc_children(&run.v)
        .into_iter()
        .find(|b| b.id == EntityUri::block(HEADLINES[0]))
        .ok_or("the store lost the block Holon changed")?;
    let (slot, planted) = (slot_of(&run.v.path), planted_page());
    put_another_file_at(&slot, planted.as_bytes()).map_err(|e| format!("plant: {e}"))?;
    let (page, store) = (Some(read_page(&run.v.path)?), render(&run.v)?);
    let calls = run.v.disclosures.calls().len();
    run.watch().await?;
    run.put_back_beside_the_slot(&page, &store, &planted, &changed, calls)?;
    match run.slot_text()? {
        None => Ok(()),
        now => Err(format!(
            "the file did not go from the slot to the page: {now:?}"
        )),
    }
}

/// The user moves the other page's file onto the shared page's file while the
/// user's save waits at the slot. The end of the exchange, at once or after a
/// stop, records the moved page at the path, and no page has two homes.
///
/// Two fixed states: the ruling names them, and a draw adds no other.
#[test]
fn a_file_moved_onto_a_page_whose_save_waits_has_one_home() {
    each_case([false, true], |restart| async move {
        let mut run = shared_page_on_disk().await?;
        run.write_other_page(None)?;
        run.see_other_page().await?;
        let saved = SavedInAWrite::default();
        run.fs.wrote_file.store(false, Ordering::SeqCst);
        run.save_in_the_write(50, &saved);
        *run.fs.open_fault.lock().unwrap() =
            Some(OpenFault::SwapBackAndCopy(SwapBackFault::NoExchange));
        let _ = run.apply(1, &Edit::Content { pick: 0 }).await;
        run.fs.save_before_write.lock().unwrap().take();
        let Some(Expect::Exists { text: waits }) = saved.lock().unwrap().take().transpose()? else {
            return Err("premise: the save in the write is no text".to_string());
        };
        if run.slot_text()?.is_none() {
            return Err("premise: no save waits at the slot".to_string());
        }
        let from = run.other_page_path();
        let moved = read_page(&from)?;
        std::fs::rename(&from, &run.v.path).map_err(|e| format!("move: {e}"))?;
        let renamed = run.controller.on_file_renamed(&from, &run.v.path).await;
        *run.fs.open_fault.lock().unwrap() = None;
        match restart {
            true => {
                run.reopen(false).await?;
                let _ = scan(&mut run.controller, &run.v).await?;
            }
            false => run.watch().await?,
        }
        let at = EntityUri::file(
            &run.v
                .path
                .file_name()
                .expect("a page file")
                .to_string_lossy(),
        );
        let homes = |page: &str| -> Vec<EntityUri> {
            let rows = run.v.rows.lock().unwrap();
            let page = Some(EntityUri::block(page));
            rows.iter()
                .filter(|(_, row)| row.document_id == page)
                .map(|(file, _)| file.clone())
                .collect()
        };
        let (other, shared) = (homes(OTHER_PAGE), homes(DOC_ID));
        if other != [at.clone()] || shared.contains(&at) {
            return Err(format!(
                "the moved page is at {other:?}, the shared page at {shared:?} (move: \
                 {renamed:?}, slot: {:?}, held: {})",
                run.slot_text()?,
                run.controller.is_held(&run.v.path)
            ));
        }
        if read_page(&run.v.path)? != moved || run.slot_text()?.is_some() {
            return Err(format!(
                "the page is not the moved file or the slot is full: {:?}",
                run.slot_text()?
            ));
        }
        run.has_not_lost(&waits)
    });
}

/// The exchange of the stopped write went through and its record is not
/// cleared.
fn exchange_is_recorded(write: WriteOfThePage, at: CrashAt) -> bool {
    write == WriteOfThePage::Edit
        && !matches!(at, CrashAt::BeforeWrite | CrashAt::BeforeIntentDropped)
}

async fn a_file_comes_to_the_slot_after_a_stop(
    write: WriteOfThePage,
    at: CrashAt,
    then: AfterTheStop,
) -> Result<(), String> {
    let mut run = match write {
        WriteOfThePage::Create => shared_page(Start::NotWritten).await?,
        _ => shared_page_on_disk().await?,
    };
    run.fs.wrote_file.store(false, Ordering::SeqCst);
    *run.fs.crash.lock().unwrap() = Some(at);
    let written = run.apply(1, &Edit::Content { pick: 0 }).await;
    run.died(&written)?;
    // The planted file deletes the block Holon changed; a read puts it back.
    let put_back = (then == AfterTheStop::Read
        && write == WriteOfThePage::Edit
        && matches!(at, CrashAt::AfterExchange | CrashAt::AfterSlotEmptied))
    .then(|| {
        doc_children(&run.v)
            .into_iter()
            .find(|b| b.id == EntityUri::block(HEADLINES[0]))
            .ok_or("the store lost the block Holon changed")
    })
    .transpose()?;
    let (slot, planted) = (slot_of(&run.v.path), planted_page());
    put_another_file_at(&slot, planted.as_bytes()).map_err(|e| format!("plant: {e}"))?;
    let (mut page, store) = (std::fs::read_to_string(&run.v.path).ok(), render(&run.v)?);
    let calls = run.v.disclosures.calls().len();
    match then {
        AfterTheStop::Start => {}
        AfterTheStop::Read => {
            run.fs.dead.store(false, Ordering::SeqCst);
            tokio::time::sleep(holon_filesystem::writeback_net::CATCH_UP_BACKOFF).await;
            let _ = run.watch().await;
            if at == CrashAt::BeforeWrite {
                // The page had no text of a user, and the write is still owed.
                page = Some(store.clone());
            }
            match &put_back {
                Some(changed) => {
                    run.put_back_beside_the_slot(&page, &store, &planted, changed, calls)?
                }
                None => run.texts_are_kept(&page, &store, &planted, calls)?,
            }
        }
        AfterTheStop::StopAgain(at) => {
            run.reopen(false).await?;
            *run.fs.crash.lock().unwrap() = Some(at);
            let started = scan(&mut run.controller, &run.v).await;
            run.died(&started)?;
        }
        AfterTheStop::NoCopy => {
            run.reopen(false).await?;
            run.fs.wrote_file.store(true, Ordering::SeqCst);
            *run.fs.open_fault.lock().unwrap() = Some(OpenFault::Copy);
            let started = scan(&mut run.controller, &run.v).await;
            let now = std::fs::read_to_string(&run.v.path).ok();
            if now != page || run.slot_text()?.as_ref() != Some(&planted) {
                return Err(format!(
                    "a start without a kept copy ({started:?}) changed the page or the slot: \
                     {now:?}, {:?}",
                    run.slot_text()?
                ));
            }
            let notices = run.v.disclosures.calls().split_off(calls);
            let names = [&slot, &run.v.path].map(|file| file.display().to_string());
            let mut of_the_slot: Vec<&String> =
                notices.iter().filter(|c| c.contains(&names[0])).collect();
            if page.is_some() {
                // A start reads a held page again; the same notice replaces
                // itself.
                of_the_slot.dedup();
            }
            let stands = !notices.iter().any(|c| c.starts_with("cleared "));
            if !stands || of_the_slot.len() != 1 || !of_the_slot[0].contains(&names[1]) {
                return Err(format!(
                    "not one notice that stands names the page and the slot: {notices:?}"
                ));
            }
            if (write, at) == (WriteOfThePage::Edit, CrashAt::BeforeWrite) {
                // The next start ends the refusal and then the owed write.
                let root = run.v.path.parent().expect("the vault root");
                if page != base_text(root, &run.v.path) {
                    return Err(format!("the page has a text that is not Holon's: {page:?}"));
                }
                page = Some(store.clone());
            }
        }
    }
    if (write, at) == (WriteOfThePage::Create, CrashAt::BeforeWrite) {
        // A start writes the missing file of a page that the store holds.
        page = Some(store.clone());
    }
    let on_page = match exchange_is_recorded(write, at) {
        true => Some(&planted),
        false => page.as_ref(),
    };
    let mut held = false;
    for clean in [false, true] {
        run.reopen(clean).await?;
        held = match scan(&mut run.controller, &run.v).await? {
            Some(Err(e)) => held_cause(Err(e)).map(|_| true)?,
            _ => false,
        };
        let now = std::fs::read_to_string(&run.v.path).ok();
        let on_page = match &put_back {
            Some(changed) => {
                run.put_back_beside_the_slot(&page, &store, &planted, changed, calls)?;
                now.as_ref()
            }
            None => {
                run.texts_are_kept(&page, &store, &planted, calls)?;
                on_page
            }
        };
        if on_page != now.as_ref() || run.slot_text()?.is_some() {
            return Err(format!(
                "the page is {now:?}, not {on_page:?}; at the slot is {:?}",
                run.slot_text()?
            ));
        }
    }
    if held {
        run.fire_exit(0, Exit::Discard.transition()).await?;
    }
    run.a_landed_write_leaves_no_record()?;
    run.apply(2, &Edit::Content { pick: 0 }).await?;
    run.store_has(2)?;
    file_matches_store(&run.v)
}

/// Why Holon cannot create the page file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoCreate {
    /// The file system has no rename that refuses an existing target.
    NoAtomicCreate,
    /// Another program made the page file after Holon found none.
    PageAppears,
}

/// Holon creates a page file in one step that replaces nothing. Without that
/// step it writes nothing and says so, and it writes the page when it can.
#[test]
fn a_page_file_that_cannot_be_created_is_left_and_named() {
    each_case([NoCreate::NoAtomicCreate, NoCreate::PageAppears], |why| {
        a_create_is_refused(why)
    });
}

async fn a_create_is_refused(why: NoCreate) -> Result<(), String> {
    let mut run = shared_page(Start::NotWritten).await?;
    let path = run.v.path.clone();
    let others = format!("#+ID: {DOC_ID}\n* of another program\n");
    match why {
        NoCreate::NoAtomicCreate => run.fs.refuses_exchange.store(true, Ordering::SeqCst),
        NoCreate::PageAppears => {
            let (path, others) = (path.clone(), others.clone());
            let save = move || std::fs::write(&path, others).expect("make the page file");
            *run.fs.save_before_write.lock().unwrap() = Some(Box::new(save));
        }
    }
    let calls = run.v.disclosures.calls().len();
    let written = run.apply(1, &Edit::Content { pick: 0 }).await;
    run.fs.refuses_exchange.store(false, Ordering::SeqCst);
    let expect = (why == NoCreate::PageAppears).then_some(others);
    let now = std::fs::read_to_string(&path).ok();
    if now != expect {
        return Err(format!("the refused create ({written:?}) left {now:?}"));
    }
    let refused = format!("swap refused {}", path.display());
    let notices = run.v.disclosures.calls().split_off(calls);
    if !notices.iter().any(|c| c.starts_with(&refused)) {
        return Err(format!("no notice names the page file: {notices:?}"));
    }
    run.store_has(1)?;
    if why == NoCreate::NoAtomicCreate {
        run.apply(2, &Edit::Content { pick: 0 }).await?;
        file_matches_store(&run.v)?;
    }
    run.a_landed_write_leaves_no_record()
}

/// A boot that meets three versions of one block: the Base, the write that a
/// crash cut, which a hold kept on the page, and a peer's later one. A cut exit
/// stands between them, with a second stop after its swap back or not. Holon
/// cannot know which of them the user saw last, so the page is held for that
/// block too, and the next exit ends it.
#[test]
fn three_versions_of_one_block_hold_the_page() {
    each_case(
        [
            (Exit::Discard, false),
            (Exit::Discard, true),
            (Exit::Keep, false),
            (Exit::Keep, true),
        ],
        |(exit, stops_again)| three_versions_of_one_block(exit, stops_again),
    );
}

async fn three_versions_of_one_block(exit: Exit, stops_again: bool) -> Result<(), String> {
    let dies = |done: Result<(), String>| match done {
        Err(e) if e.contains("[harness] Holon dies here") => Ok(()),
        done => Err(format!("Holon did not die: {done:?}")),
    };
    let mut run = shared_page_on_disk().await?;
    let changed = doc_children(&run.v)[0].id.clone();
    // The change waits for an exchange, so the next write has it and a block.
    run.fs.refuses_exchange.store(true, Ordering::SeqCst);
    let _ = run.apply(1, &Edit::Content { pick: 0 }).await;
    run.fs.refuses_exchange.store(false, Ordering::SeqCst);
    run.fs.wrote_file.store(false, Ordering::SeqCst);
    *run.fs.crash.lock().unwrap() = Some(CrashAt::AfterExchange);
    dies(run.apply(2, &Edit::NewHeadline).await.map(|_| ()))?;
    if let Some(block) = run.v.store.lock().unwrap().get_mut(&changed) {
        block.content = "edit 3".to_string();
    }
    let added = holon_headline_id(2);
    let pick = pick_of(&run.v.path, &added)?;
    run.user.edit(4, &OutsideEdit::Content { pick })?;
    let (store, page) = (blocks(&run.v), read_page(&run.v.path)?);
    run.reopen(false).await?;
    let seen = scan(&mut run.controller, &run.v).await?;
    ambiguous_for(seen.ok_or("the page file is gone")?, &added)?;
    run.fs.wrote_file.store(false, Ordering::SeqCst);
    *run.fs.crash.lock().unwrap() = Some(CrashAt::AfterExchange);
    let _ = run.fire("cut", exit.transition()).await;
    if run.fs.crash.lock().unwrap().take().is_some() {
        return Err(format!("the write of {exit:?} never happened"));
    }
    run.reopen(false).await?;
    if stops_again {
        *run.fs.crash.lock().unwrap() = Some(CrashAt::InTheSwapBackOfTheBoot);
        dies(scan(&mut run.controller, &run.v).await.map(|_| ()))?;
        run.reopen(false).await?;
    }
    let seen = scan(&mut run.controller, &run.v).await?;
    let cause = format!("{:?}", held_cause(seen.ok_or("the page file is gone")?)?);
    let names_both = [&changed, &added]
        .iter()
        .all(|id| cause.contains(id.as_str()));
    if !cause.starts_with("CrashWriteAmbiguous") || !names_both {
        return Err(format!("the hold names {cause}, not {changed} and {added}"));
    }
    if (blocks(&run.v), read_page(&run.v.path)?, run.slot_text()?)
        != (store.clone(), page.clone(), None)
    {
        return Err(format!(
            "the cut exit changed the store, the page or the slot: {:?}, {:?}, {:?}",
            blocks(&run.v),
            read_page(&run.v.path)?,
            run.slot_text()?
        ));
    }
    run.write_over_held(5, exit, &store, &page).await
}

#[test]
fn a_held_file_whose_discard_is_cut_takes_edits_after_boot() {
    check_all(hold_exits(Exit::Discard));
}

#[test]
fn a_held_file_whose_kept_copy_is_cut_takes_edits_after_boot() {
    check_all(hold_exits(Exit::Keep));
}

#[test]
fn a_held_file_whose_page_has_a_new_title_stays_its_home() {
    check_all(
        [Exit::Discard, Exit::Keep]
            .into_iter()
            .flat_map(hold_exits_of_a_retitled_page)
            .chain(reads_of_a_retitled_page())
            .collect(),
    );
}

/// When a peer's delete of the page reaches Holon.
#[derive(Clone, Copy, Debug)]
enum Deleted {
    InTheHold,
    /// The user's save that will be held is on disk and not read yet, so the
    /// hold starts while the removal of the file is owed.
    BeforeTheHold,
    /// The save comes in the write of a peer's edit, which starts the hold.
    AfterAWriteThatMetTheSave,
}

/// No removal reaches a held file: the delete of the page by a peer leaves its
/// bytes and its hold, also when the user discards it. "Keep a copy" then has
/// the user's text and removes the file, as a deleted page has none.
///
/// Every case of the input space runs, so there is nothing to draw. The spec
/// has no delete of a page: no trace.
#[test]
fn a_held_file_stays_when_its_page_is_deleted() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let mut failed = Vec::new();
    for kind in [MountKind::PageShare, MountKind::BlockShare] {
        for when in [
            Deleted::InTheHold,
            Deleted::BeforeTheHold,
            Deleted::AfterAWriteThatMetTheSave,
        ] {
            for exit in [Exit::Discard, Exit::Keep] {
                for second_name in [None, Some(SecondName::InTheVault)] {
                    let habits = Habits {
                        second_name,
                        ..Habits::default()
                    };
                    if let Err(e) =
                        runtime.block_on(a_held_page_is_deleted(kind, when, exit, habits))
                    {
                        failed.push(format!("{kind:?} {when:?} {exit:?} {second_name:?}: {e}"));
                    }
                }
            }
        }
    }
    assert!(
        failed.is_empty(),
        "{} cases failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

async fn a_held_page_is_deleted(
    kind: MountKind,
    when: Deleted,
    exit: Exit,
    habits: Habits,
) -> Result<(), String> {
    let start = (Registered::BeforeBoot, Start::FileOnDisk);
    let mut run = Run::start(kind, start.0, start.1, true, habits, None).await?;
    run.user.name_again()?;
    run.block_of_the_other_page(0);
    let held = with_a_paste(&read_page(&run.v.path)?, 0);
    match when {
        Deleted::InTheHold => {
            run.user.write(&held)?;
            let _ = run.controller.on_file_changed(&run.v.path).await;
        }
        Deleted::BeforeTheHold => run.user.write(&held)?,
        Deleted::AfterAWriteThatMetTheSave => {
            let (user, text) = (run.user.clone(), held.clone());
            *run.fs.save_before_write.lock().unwrap() = Some(Box::new(move || {
                user.write(&text).expect("the user's save")
            }));
            let _ = run.apply(0, &Edit::NewHeadline).await;
            if run.fs.save_before_write.lock().unwrap().take().is_some() {
                return Err("the write never happened".to_string());
            }
        }
    }
    let starts_the_hold = matches!(when, Deleted::BeforeTheHold);
    if run.controller.is_held(&run.v.path) == starts_the_hold {
        return Err(format!("held before the delete: {}", !starts_the_hold));
    }
    run.delete_the_page().await?;
    let disk = std::fs::read_to_string(&run.v.path).ok();
    if disk.as_ref() != Some(&held) || !run.controller.is_held(&run.v.path) {
        return Err(format!(
            "the delete reached the held file (held {}).\n--- held\n{held}\n--- disk\n{disk:?}\n{:?}",
            run.controller.is_held(&run.v.path),
            run.v.disclosures.calls()
        ));
    }
    run.a_held_notice_has_its_exit()?;
    run.user.second_name_is_the_users()?;
    if exit == Exit::Discard {
        run.discard_is_refused(&held).await?;
    }
    let (before, calls) = (run.kept_copies()?, run.v.disclosures.calls().len());
    run.fire_exit(0, Exit::Keep.transition()).await?;
    run.kept_once(&before, calls, &BTreeSet::from([held]))?;
    run.user.second_name_is_the_users()?;
    match std::fs::read_to_string(&run.v.path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        left => Err(format!("the deleted page still has a file: {left:?}")),
    }
}

/// The user renames a held file, and Holon reads the new name before the
/// removal of the old one, which takes the page out of the store. The file then
/// has the only copy of its text: no discard takes it, and "keep a copy" has
/// all of it.
///
/// Every case of the input space runs, so there is nothing to draw. The spec
/// has no rename of a held file: no trace.
#[test]
fn a_renamed_held_file_keeps_the_only_copy_of_its_text() {
    let kinds = [MountKind::PageShare, MountKind::BlockShare];
    each_case(
        kinds
            .into_iter()
            .flat_map(|kind| [false, true].map(|restarts| (kind, restarts))),
        |(kind, restarts)| async move {
            let mut run = held_mount(kind).await?;
            let old = run.v.path.clone();
            run.v.path = old.with_file_name("Moved.org");
            std::fs::rename(&old, &run.v.path).map_err(|e| format!("rename: {e}"))?;
            let held = read_page(&run.v.path)?;
            for path in [run.v.path.clone(), old] {
                let _ = run.controller.on_file_changed(&path).await;
            }
            if restarts {
                run.reopen(false).await?;
                let _ = scan(&mut run.controller, &run.v).await?;
            }
            let page = EntityUri::block(DOC_ID);
            if run.v.store.lock().unwrap().contains_key(&page) {
                return Err("the page is still in the store".to_string());
            }
            run.discard_is_refused(&held).await?;
            let (before, calls) = (run.kept_copies()?, run.v.disclosures.calls().len());
            run.fire_exit(0, Exit::Keep.transition()).await?;
            run.kept_once(&before, calls, &BTreeSet::from([held]))
        },
    );
}

/// A page without blocks is still a page: the user can discard the text of its
/// held file.
///
/// One state for each kind of mount, so there is nothing to draw.
#[test]
fn a_discard_empties_the_held_file_of_an_empty_page() {
    each_case(
        [MountKind::PageShare, MountKind::BlockShare],
        |kind| async move {
            let mut run = held_mount(kind).await?;
            run.empty_the_page().await?;
            run.fire_exit(0, Exit::Discard.transition()).await?;
            let text = read_page(&run.v.path)?;
            match headlines(&text).is_empty() {
                true => Ok(()),
                false => Err(format!("the file still has text: {text:?}")),
            }
        },
    );
}

/// Only a page without text goes with its row: as long as the store has the
/// page's blocks, "keep a copy" leaves them in the file.
///
/// One state for each kind of mount, so there is nothing to draw.
#[test]
fn keep_a_copy_leaves_the_blocks_of_a_page_without_a_row() {
    each_case(
        [MountKind::PageShare, MountKind::BlockShare],
        |kind| async move {
            let mut run = held_mount(kind).await?;
            let held = read_page(&run.v.path)?;
            let page = EntityUri::block(DOC_ID);
            run.v.store.lock().unwrap().remove(&page);
            let (before, calls) = (run.kept_copies()?, run.v.disclosures.calls().len());
            assert!(!run.v.store.lock().unwrap().contains_key(&page));
            assert!(!doc_children(&run.v).is_empty());
            run.fire_exit(0, Exit::Keep.transition()).await?;
            run.kept_once(&before, calls, &BTreeSet::from([held]))?;
            file_matches_store(&run.v)
        },
    );
}

/// A file that is held because Holon has no Base for it: the user changed its
/// first line.
async fn held_without_a_base() -> Result<Run, String> {
    let (registered, start) = (Registered::BeforeBoot, Start::FileOnDisk);
    let kind = MountKind::PageShare;
    let mut run = Run::start(kind, registered, start, true, Habits::default(), None).await?;
    edit_outside(&run.v.path, 0, &OutsideEdit::Content { pick: 0 })?;
    let bases = run.v.path.parent().unwrap().join(".holon").join("bases");
    std::fs::remove_dir_all(&bases).map_err(|e| format!("remove the Bases: {e}"))?;
    (run.controller, run.net) = controller(&run.v, &run.fs, &run.mount);
    let seen = scan(&mut run.controller, &run.v).await?.ok_or("no file")?;
    match held_cause(seen)? {
        holon_filesystem::HeldCause::NoBase => Ok(run),
        cause => Err(format!("the hold names {cause:?}")),
    }
}

/// While the file is held, the end of the share reads which hold stands. After
/// each exit it reads none, and a guest's line outlives the end, a restart and
/// a new save.
///
/// Every case of the input space runs, so there is nothing to draw.
#[test]
fn the_end_of_a_share_waits_for_an_exit_of_the_hold() {
    use holon_filesystem::writeback_net::DISCARD_FILE_EDIT;
    use holon_filesystem::writeback_net::KEEP_FILE_COPY;
    use holon_filesystem::writeback_net::PUBLISH_HERE;
    // `None`: the user writes the page's own text into the file.
    let cases = [
        (true, Some(PUBLISH_HERE)),
        (true, Some(DISCARD_FILE_EDIT)),
        (true, Some(KEEP_FILE_COPY)),
        (true, None),
        (false, Some(DISCARD_FILE_EDIT)),
        (false, Some(KEEP_FILE_COPY)),
        (false, None),
    ];
    each_case(cases, |(foreign, exit)| async move {
        let page = EntityUri::block(DOC_ID);
        let mut run = match foreign {
            true => held_mount(MountKind::PageShare).await?,
            false => held_without_a_base().await?,
        };
        let guest = EntityUri::block(HEADLINES[1]);
        run.v.store.lock().unwrap().get_mut(&guest).unwrap().content = "from the guest".into();
        let hold = run.controller.hold_of(&page).ok_or("no hold is named")?;
        let cause = match foreign {
            true => "declares blocks of another document",
            false => "holds no Base for it",
        };
        if !hold.contains(cause) || !hold.contains(page.as_str()) {
            return Err(format!("the hold reads {hold:?}"));
        }
        if let Some(other) = run.controller.hold_of(&EntityUri::block(OTHER_PAGE)) {
            return Err(format!("the page beside it is held: {other}"));
        }
        match exit {
            Some(exit) => run.fire_exit(0, exit).await?,
            None => {
                let text = render(&run.v)?;
                run.user.write(&text)?;
                run.watch().await?;
            }
        }
        if let Some(hold) = run.controller.hold_of(&page) {
            return Err(format!("after the exit the file is held: {hold}"));
        }

        run.mount.registered.store(false, Ordering::SeqCst);
        run.reopen(true).await?;
        boot_scan(&mut run.controller, &run.v).await?;
        let text = read_page(&run.v.path)?;
        run.user.write(&format!("{text}* saved again\n"))?;
        run.watch().await?;
        let now = run.v.store.lock().unwrap()[&guest].content.clone();
        match now.as_str() {
            "from the guest" => Ok(()),
            _ => Err(format!("the guest's line reads {now:?}")),
        }
    });
}

/// What reaches the file first after the end of the share.
#[derive(Clone, Copy, Debug)]
enum AfterTheEnd {
    /// The write-back of the page, which has lost its mark.
    Render,
    Watcher,
    Restart,
    /// The user saves the file once more, with a new headline.
    Save,
}

/// The file is held for a block of another page when the share ends. The
/// file keeps its unread text, the block stays in its page, and a notice
/// stands: the hold, or "two files" once the file is read as an ordinary one.
///
/// Every case of the input space runs, so there is nothing to draw.
#[test]
fn the_unread_text_of_a_held_file_outlives_the_end_of_the_share() {
    let cases = [
        AfterTheEnd::Render,
        AfterTheEnd::Watcher,
        AfterTheEnd::Restart,
        AfterTheEnd::Save,
    ];
    each_case(cases, |then| async move {
        let mut run = held_mount(MountKind::PageShare).await?;
        let store = blocks(&run.v);
        let mut calls = run.v.disclosures.calls().len();
        run.mount.registered.store(false, Ordering::SeqCst);
        match then {
            AfterTheEnd::Render => {}
            AfterTheEnd::Watcher => run.watch().await?,
            AfterTheEnd::Restart => {
                run.reopen(true).await?;
                calls = run.opened_at;
                boot_scan(&mut run.controller, &run.v).await?;
            }
            AfterTheEnd::Save => {
                let text = read_page(&run.v.path)?;
                run.user.write(&format!("{text}* saved again\n"))?;
                run.watch().await?;
            }
        }
        let doc = EntityUri::block(DOC_ID);
        let block = run.v.store.lock().unwrap()[&doc].clone();
        run.controller
            .on_block_changed(&doc, &BlockDelta::Upsert { block, prev: None })
            .await
            .map_err(|e| format!("the write-back: {e:#}"))?;

        let file = read_page(&run.v.path)?;
        if !file.contains(&the_paste(0)) {
            return Err(format!("the unread text left the file:\n{file}"));
        }
        let home = run.v.store.lock().unwrap()[&foreign_id(0)]
            .parent_id
            .clone();
        if home != EntityUri::block(OTHER_PAGE) {
            return Err(format!("the foreign block left its page for {home}"));
        }
        let mut now = blocks(&run.v);
        if matches!(then, AfterTheEnd::Save) {
            let saved = now.pop().map(|(_, text)| text);
            if saved.as_deref() != Some("saved again") {
                return Err(format!("the save is not in the page: {saved:?}"));
            }
        }
        if now != store {
            return Err(format!("the page changed:\n{store:?}\n{now:?}"));
        }
        let two_files = format!("two files {}", foreign_id(0));
        let notices = &run.v.disclosures.calls()[calls..];
        if !run.controller.is_held(&run.v.path)
            && !notices.iter().any(|c| c.starts_with(&two_files))
        {
            return Err(format!("no notice names the unread text: {notices:?}"));
        }
        Ok(())
    });
}

/// The user takes the paste out while Holon is closed, and the page has a new
/// title. The move of its file fails at the start and is made by the next
/// drive.
///
/// One example, not a PBT: the retry has one place, after the start.
#[cfg(unix)]
#[test]
fn a_move_that_fails_at_the_start_is_made_later() {
    use std::os::unix::fs::PermissionsExt;
    each_case([MountKind::PageShare], |kind| async move {
        let mut run = held_mount(kind).await?;
        run.retitled = Some(Retitled {
            at_the_name: AtTheName::Nothing,
            sorts_first: false,
        });
        run.retitle_the_held_page().await?;
        run.reopen(false).await?;
        run.user
            .write(&without_the_paste(&read_page(&run.v.path)?, 0)?)?;
        let root = run.v.path.parent().expect("the vault root").to_path_buf();
        let mode = |mode| {
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(mode))
                .map_err(|e| format!("chmod {mode:o}: {e}"))
        };
        mode(0o500)?;
        let started = boot_scan(&mut run.controller, &run.v).await;
        mode(0o755)?;
        // The sweep's own write fails in the same folder; a real start goes on
        // after it.
        let sweep = "the boot's sweep of pages without a file: ";
        match started {
            Err(e)
                if e.starts_with(sweep) && e.contains("/Other.org failed: Permission denied") => {}
            other => return Err(format!("premise: {other:?}")),
        }
        if !run.v.path.exists() {
            return Err("premise: the first move went through".to_string());
        }
        let driven = run.controller.drive_writeback_net().await;
        driven.map_err(|e| format!("drive: {e:#}"))?;
        run.the_hold_ended().await
    });
}

/// A mount file of `kind` that Holon holds because of a paste.
async fn held_mount(kind: MountKind) -> Result<Run, String> {
    let (registered, start) = (Registered::BeforeBoot, Start::FileOnDisk);
    let mut run = Run::start(kind, registered, start, true, Habits::default(), None).await?;
    run.block_of_the_other_page(0);
    let held = with_a_paste(&read_page(&run.v.path)?, 0);
    run.user.write(&held)?;
    let seen = run.controller.on_file_changed(&run.v.path).await;
    run.holds_the_foreign_id(seen, &foreign_id(0))?;
    Ok(run)
}

/// A held file that the user deletes takes its hold along, and a new file at
/// its name is held only when Holon holds that one.
///
/// Every case of the input space runs, so there is nothing to draw. The spec
/// has no file that the user deletes: no trace.
#[test]
fn a_held_file_that_is_deleted_leaves_no_notice() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let mut failed = Vec::new();
    for kind in [MountKind::PageShare, MountKind::BlockShare] {
        for pasted_again in [false, true] {
            if let Err(e) = runtime.block_on(a_held_file_is_deleted(kind, pasted_again)) {
                failed.push(format!("{kind:?} pasted again {pasted_again}: {e}"));
            }
        }
    }
    assert!(
        failed.is_empty(),
        "{} cases failed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

async fn a_held_file_is_deleted(kind: MountKind, pasted_again: bool) -> Result<(), String> {
    let mut run = held_mount(kind).await?;
    let held = read_page(&run.v.path)?;
    let read_in = without_the_paste(&held, 0)?;
    run.a_held_notice_has_its_exit()?;
    std::fs::remove_file(&run.v.path).map_err(|e| format!("the user's delete: {e}"))?;
    run.watch().await?;
    run.a_held_notice_has_its_exit()
        .map_err(|e| format!("after the delete: {e}"))?;
    run.user
        .write(if pasted_again { &held } else { &read_in })?;
    let _ = run.controller.on_file_changed(&run.v.path).await;
    run.a_held_notice_has_its_exit()
        .map_err(|e| format!("after the next file: {e}"))?;
    match run.controller.is_held(&run.v.path) == pasted_again {
        true => Ok(()),
        false => Err(format!("the next file is held: {}", !pasted_again)),
    }
}

/// The parity check still sees a wrong sibling order on the mount when the
/// user's save was made on two equal files; the per-file check sees a block
/// lost from the store.
///
/// Example-based: it checks the oracle itself on one fixed state, which a
/// drawn case cannot set up.
#[test]
fn a_save_on_two_equal_files_keeps_the_parity_check() {
    let step = Step::HolonRaced {
        edit: Edit::Content { pick: 0 },
        save: OutsideEdit::IdlessHeadline,
        again: None,
    };
    let checked: Result<(), String> = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(async {
            let start = |is_mount| {
                Run::start(
                    MountKind::BlockShare,
                    Registered::BeforeBoot,
                    Start::FileOnDisk,
                    is_mount,
                    Habits::default(),
                    None,
                )
            };
            let mut runs = [start(true).await?, start(false).await?];
            let parity = parity_after(&step, &runs)?;
            assert_eq!(
                parity,
                Parity::Equal,
                "the two files differ before the save"
            );
            for r in runs.iter_mut() {
                r.step(0, &step).await?;
            }
            compare(&runs, parity, 0, &step)?;
            let doc = EntityUri::block(DOC_ID);
            runs[0]
                .v
                .children
                .lock()
                .unwrap()
                .get_mut(&doc)
                .expect("the page has children")
                .reverse();
            match compare(&runs, parity, 0, &step) {
                Err(e) if e.contains("the mount's store differs") => {}
                other => {
                    return Err(format!(
                        "a reversed mount store passed the parity check: {other:?}"
                    ));
                }
            }
            // The check after a save on two different files: a block lost
            // from the store, with no write owed, is a failure.
            store_keeps_disk_order(&runs[1])?;
            runs[1]
                .v
                .children
                .lock()
                .unwrap()
                .get_mut(&doc)
                .expect("the page has children")
                .pop();
            match store_keeps_disk_order(&runs[1]) {
                Err(e) if e.contains("the store differs from its file") => Ok(()),
                other => Err(format!("a lost block passed the per-file check: {other:?}")),
            }
        });
    checked.unwrap();
}

/// A vault from before persisted Bases: the mount file has no `file` row and no
/// persisted Base. Its boot adopts a file that equals the render as the Base
/// and holds any other file: nothing of it is ingested, the
/// hold is disclosed, and Holon does not write over it. Each exit of the
/// hold writes the render over the file and lifts the hold;
/// "keep a copy" first keeps the file's text outside the vault.
///
/// Example-based: the input is one stored-format fixture (a vault the base
/// version left), not an input space; the PBT above draws every edit once a
/// Base exists.
/// Gate: nextest (holon-orgmode, test binary `main`).
#[test]
fn a_mount_file_without_a_base_is_adopted_when_equal_and_held_when_not() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(async {
            for exit in [
                None,
                Some(HoldExit::DiscardFileEdit),
                Some(HoldExit::KeepCopy),
            ] {
                let edited = exit.is_some();
                let v = vault();
                std::fs::write(&v.path, shared_page_file()).unwrap();
                let mount = PageMount::new(MountKind::PageShare);
                let mut controller = v.restart().with_mount_registry(mount.clone());
                boot_scan(&mut controller, &v).await.unwrap();
                // The base version persisted no Base for a mount file.
                v.rows.lock().unwrap().clear();
                let bases = v.path.parent().unwrap().join(".holon").join("bases");
                if bases.exists() {
                    std::fs::remove_dir_all(&bases).unwrap();
                }
                mount.registered.store(true, Ordering::SeqCst);
                if edited {
                    edit_outside(&v.path, 0, &OutsideEdit::Content { pick: 0 }).unwrap();
                }
                let before = blocks(&v);
                let disk = std::fs::read_to_string(&v.path).unwrap();
                let net = holon_net_shell::Shell::new(holon_filesystem::writeback_net::net())
                    .expect("the write-back net loads");
                let mut controller = v
                    .restart()
                    .with_mount_registry(mount.clone())
                    .with_writeback_net(net.clone());
                controller.initialize().await.unwrap();
                controller.begin_initial_scan();
                let scanned = controller.on_file_changed(&v.path).await;
                controller.finish_initial_scan(30_000).await.unwrap();
                assert_eq!(
                    blocks(&v),
                    before,
                    "edited={edited}: the boot changed the store"
                );
                if !edited {
                    assert_eq!(scanned.unwrap(), IngestOutcome::Ingested);
                    assert!(
                        !v.disclosures.calls().iter().any(|c| c.starts_with("held ")),
                        "an equal file is adopted without a hold: {:?}",
                        v.disclosures.calls()
                    );
                    // The adopted Base takes the next outside edit.
                    let expect =
                        edit_outside(&v.path, 1, &OutsideEdit::Content { pick: 1 }).unwrap();
                    let _ = controller.on_file_changed(&v.path).await.unwrap();
                    holds(&v, &expect).unwrap();
                    continue;
                }
                let err = scanned.expect_err("a file that differs from the render is held");
                let held = err
                    .downcast_ref::<holon_filesystem::AdapterRefusal>()
                    .and_then(|r| r.reason.downcast_ref::<holon_filesystem::ShareFileHeld>())
                    .unwrap_or_else(|| panic!("not a hold: {err:#}"));
                assert_eq!(held.cause, holon_filesystem::HeldCause::NoBase);
                assert!(
                    v.disclosures
                        .calls()
                        .iter()
                        .any(|c| c.starts_with(&format!("held {}", v.path.display()))),
                    "the hold is disclosed: {:?}",
                    v.disclosures.calls()
                );
                let exit = exit.expect("an edited file is held");
                // "Keep a copy" fires straight after the boot hold; "discard"
                // after a Holon edit, which does not write over the held file.
                if exit == HoldExit::DiscardFileEdit {
                    apply(&mut controller, &v, 2, &Edit::Content { pick: 1 })
                        .await
                        .unwrap();
                    assert_eq!(
                        std::fs::read_to_string(&v.path).unwrap(),
                        disk,
                        "Holon wrote over the held file"
                    );
                }
                let store = blocks(&v);
                let kept_dir = v.path.parent().unwrap().join(".holon").join("kept");
                let kept_before = kept_files(&kept_dir);
                // The remedy of the hold condition fires this transition.
                let transition = match exit {
                    HoldExit::DiscardFileEdit => holon_filesystem::writeback_net::DISCARD_FILE_EDIT,
                    HoldExit::KeepCopy => holon_filesystem::writeback_net::KEEP_FILE_COPY,
                    HoldExit::PublishHere => unreachable!("not drawn for a hold without a Base"),
                };
                net.fire(
                    transition,
                    EntityUri::block(DOC_ID).as_str(),
                    holon_net::exec::CallerId::new(&format!("{exit:?}")),
                )
                .unwrap_or_else(|e| panic!("{exit:?}: the hold remedy does not fire: {e}"));
                controller
                    .drive_writeback_net()
                    .await
                    .unwrap_or_else(|e| panic!("{exit:?}: {e:#}"));
                let kept: Vec<_> = kept_files(&kept_dir)
                    .into_iter()
                    .filter(|k| !kept_before.contains(k))
                    .collect();
                assert_eq!(blocks(&v), store, "{exit:?} changed the store");
                file_matches_store(&v).unwrap_or_else(|e| panic!("{exit:?}: {e}"));
                match exit {
                    HoldExit::PublishHere => unreachable!("not drawn for a hold without a Base"),
                    HoldExit::DiscardFileEdit => assert!(kept.is_empty(), "{kept:?}"),
                    HoldExit::KeepCopy => {
                        assert_eq!(kept.len(), 1, "{kept:?}");
                        assert!(kept[0].starts_with(&kept_dir), "{kept:?}");
                        assert_eq!(std::fs::read_to_string(&kept[0]).unwrap(), disk);
                        assert!(
                            v.disclosures.calls().iter().any(|c| c
                                .starts_with(&format!("copy kept {}", v.path.display()))
                                && c.contains(&kept[0].display().to_string())),
                            "the kept copy is disclosed: {:?}",
                            v.disclosures.calls()
                        );
                    }
                }
                assert!(
                    v.disclosures.calls().iter().any(|c| *c
                        == format!(
                            "cleared {} {}",
                            v.path.display(),
                            holon_conditions::ConditionKind::SHARE_FILE_HELD
                        )),
                    "{exit:?} lifts the hold condition: {:?}",
                    v.disclosures.calls()
                );
                // The file has a Base again: the next outside edit is read in.
                let expect = edit_outside(&v.path, 3, &OutsideEdit::Content { pick: 2 }).unwrap();
                let _ = controller.on_file_changed(&v.path).await.unwrap();
                holds(&v, &expect).unwrap_or_else(|e| panic!("{exit:?}: {e}"));
            }
        });
}

/// A hold exit reads the exchange slot, where another device may have left
/// `kind`: a real file there, or the `recorded` file under a second name, is
/// read as the save a crashed exchange left; any other entry refuses the exit,
/// naming the slot and the step that resolves it. No kept copy holds a text
/// read through the slot, and no file but Holon's own changes.
#[cfg(unix)]
async fn a_hold_exit_reads_only_its_own_slot(
    kind: crate::state_folder_support::Kind,
    recorded: crate::state_folder_support::Recorded,
    exit: HoldExit,
) -> Result<(), String> {
    use crate::state_folder_support::Entry;
    use crate::state_folder_support::Ground;
    use crate::state_folder_support::Kind;
    use crate::state_folder_support::Recorded;
    const LEFT: &str = "* the save a crashed exchange left\n";
    let v = vault();
    std::fs::write(&v.path, shared_page_file()).map_err(|e| format!("write: {e}"))?;
    let mount = PageMount::new(MountKind::PageShare);
    let mut controller = v.restart().with_mount_registry(mount.clone());
    boot_scan(&mut controller, &v).await?;
    let root = v.path.parent().expect("the vault root");
    let bases = root.join(".holon").join("bases");
    let outside = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
    let ground = Ground::lay(root, &outside.path().join("outside"));
    if recorded == Recorded::Nothing {
        v.rows.lock().unwrap().clear();
        if bases.exists() {
            std::fs::remove_dir_all(&bases).map_err(|e| format!("remove bases: {e}"))?;
        }
    } else {
        // Only a write that a crash cut leaves a record.
        let mut rows = v.rows.lock().unwrap();
        let (id, row) = rows.iter_mut().next().ok_or("the boot records the file")?;
        // Each write empties the hash of its row first.
        row.content_hash.clear();
        row.exchange_inode = recorded.inode(&ground, &v.path);
        let intent = bases
            .join(holon_filesystem::base_sidecar::BaseSidecars::hash(
                &id.to_string(),
            ))
            .with_extension("intent");
        std::fs::write(intent, "* the write a crash cut\n").map_err(|e| format!("intent: {e}"))?;
    }
    mount.registered.store(true, Ordering::SeqCst);
    edit_outside(&v.path, 0, &OutsideEdit::Content { pick: 0 })?;
    let net = holon_net_shell::Shell::new(holon_filesystem::writeback_net::net())
        .map_err(|e| format!("the write-back net loads: {e}"))?;
    let slot = holon_filesystem::fs_port::swap_temp_path(&v.path).map_err(|e| format!("{e}"))?;
    let second_name = recorded.is_at_the_slot_as(kind);
    // The boot ends the exchange of the recorded file, so an exit meets it only
    // when the copy of its text failed.
    let fs = Arc::new(HarnessFs {
        rows: v.rows.clone().into(),
        ..HarnessFs::default()
    });
    if second_name {
        ground.plant(&slot, kind, false, LEFT);
        fs.wrote_file.store(true, Ordering::SeqCst);
        *fs.open_fault.lock().unwrap() = Some(OpenFault::Copy);
    }
    let mut controller = v
        .restart_over(fs.clone())
        .with_mount_registry(mount.clone())
        .with_writeback_net(net.clone());
    controller
        .initialize()
        .await
        .map_err(|e| format!("initialize: {e:#}"))?;
    controller.begin_initial_scan();
    let scanned = controller.on_file_changed(&v.path).await;
    controller
        .finish_initial_scan(30_000)
        .await
        .map_err(|e| format!("finish the scan: {e:#}"))?;
    if scanned.is_ok() {
        return Err("a file that differs from the render is not held".to_string());
    }
    *fs.open_fault.lock().unwrap() = None;
    if !second_name {
        ground.plant(&slot, kind, false, LEFT);
    }
    let accepted = kind.is_real_or_absent() || second_name;
    let left = match second_name {
        true => std::fs::read_to_string(&slot).map_err(|e| format!("read the slot: {e}"))?,
        false => LEFT.to_string(),
    };
    let not_own = [
        ground.outside.join("notes.txt"),
        ground.vault.join("inner/keep.txt"),
    ]
    .map(|p| std::fs::read_to_string(p).expect("a planted target"));
    let holon = ground.state();
    let own = |path: &Path, _: &Entry| {
        path.starts_with(&holon)
            || *path == v.path
            || (accepted && kind != Kind::Absent && *path == slot)
    };
    let before = ground.others(own);
    let kept_dir = holon.join("kept");
    let kept_before = kept_files(&kept_dir);
    let calls = v.disclosures.calls().len();
    let transition = match exit {
        HoldExit::DiscardFileEdit => holon_filesystem::writeback_net::DISCARD_FILE_EDIT,
        HoldExit::KeepCopy => holon_filesystem::writeback_net::KEEP_FILE_COPY,
        HoldExit::PublishHere => unreachable!("not drawn for a hold without a Base"),
    };
    net.fire(
        transition,
        EntityUri::block(DOC_ID).as_str(),
        holon_net::exec::CallerId::new(&format!("{exit:?}")),
    )
    .map_err(|e| format!("the hold remedy does not fire: {e}"))?;
    controller
        .drive_writeback_net()
        .await
        .map_err(|e| format!("drive the exit: {e:#}"))?;
    let kept: Vec<String> = kept_files(&kept_dir)
        .into_iter()
        .filter(|k| !kept_before.contains(k))
        .map(|k| std::fs::read_to_string(&k).map_err(|e| format!("read {k:?}: {e}")))
        .collect::<Result<_, _>>()?;
    if let Some(copy) = kept.iter().find(|k| {
        not_own
            .iter()
            .any(|t| k.contains(t) && !(second_name && **k == left))
    }) {
        return Err(format!(
            "the exit kept a text it read through the slot: {copy:?}"
        ));
    }
    if ground.others(own) != before {
        return Err("the exit changed a file that is not Holon's own".to_string());
    }
    let after = &v.disclosures.calls()[calls..];
    let cleared = format!(
        "cleared {} {}",
        v.path.display(),
        holon_conditions::ConditionKind::SHARE_FILE_HELD
    );
    if accepted {
        if !after.contains(&cleared) {
            return Err(format!("the exit did not lift the hold: {after:?}"));
        }
        if kind != Kind::Absent && exit == HoldExit::KeepCopy && !kept.contains(&left) {
            return Err(format!("the save at the slot was not kept: {kept:?}"));
        }
        if crate::state_folder_support::entry_of(&slot).is_some() {
            return Err("the exit left the slot behind".to_string());
        }
        return Ok(());
    }
    let held = format!("held {} ", v.path.display());
    let refusal = after
        .iter()
        .find(|c| c.starts_with(&held) && c.contains(&format!("{exit:?} failed: ")))
        .ok_or_else(|| format!("the exit was not refused: {after:?}"))?;
    crate::state_folder_support::names_a_bad_path(refusal, std::slice::from_ref(&slot))
        .map_err(|e| e.to_string())?;
    if !refusal.contains("move it away") {
        return Err(format!(
            "the refusal names no step that resolves it: {refusal}"
        ));
    }
    if after.contains(&cleared) {
        return Err(format!("a refused exit lifted the hold: {after:?}"));
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_hold_exit_reads_the_exchange_slot_only_as_its_own_file() {
    use crate::state_folder_support::FILE_KINDS;
    use crate::state_folder_support::Kind;
    use crate::state_folder_support::Recorded;
    const EXITS: [HoldExit; 2] = [HoldExit::KeepCopy, HoldExit::DiscardFileEdit];
    crate::state_folder_support::check_each_of(
        &FILE_KINDS,
        &["slot"],
        EXITS
            .into_iter()
            .flat_map(|exit| {
                crate::state_folder_support::each_slot()
                    .into_iter()
                    .map(move |s| (s, exit))
            })
            .collect(),
        (
            crate::state_folder_support::any_slot(),
            proptest::sample::select(EXITS.to_vec()),
        ),
        16,
        |&((kind, _), _): &((Kind, Recorded), HoldExit)| vec![("slot", kind)],
        |((kind, recorded), exit)| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime")
                .block_on(a_hold_exit_reads_only_its_own_slot(kind, recorded, exit))
                .map_err(TestCaseError::fail)
        },
    );
}

/// "Publish it here", fired as the remedy of
/// the hold, for a source page that has no file: the store is the source and
/// still holds the block, so the paste is published as a copy under a fresh
/// id, and the hold is lifted.
///
/// Example-based: the harness PBT above draws the exits with a source file
/// (`Step::Foreign`); this test covers the source without one.
/// Gate: nextest (holon-orgmode, test binary `main`).
#[test]
fn publish_here_copies_a_block_whose_source_has_no_file() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(async {
            let v = vault();
            std::fs::write(&v.path, shared_page_file()).unwrap();
            let mount = PageMount::new(MountKind::PageShare);
            let fs = Arc::new(HarnessFs::default());
            let (mut controller, _) = controller(&v, &fs, &mount);
            boot_scan(&mut controller, &v).await.unwrap();
            mount.registered.store(true, Ordering::SeqCst);
            controller.stamp_written_hashes().await.unwrap();
            let (controller, net) = self::controller(&v, &fs, &mount);
            let user = User::new(&v, Habits::default());
            let mut run = Run {
                v,
                mount,
                fs,
                controller,
                net,
                is_mount: true,
                unseen: Vec::new(),
                swap_refused_at: None,
                stalls_from: 0,
                opened_at: 0,
                diverged: false,
                owed: HashSet::new(),
                reordered: false,
                user,
                retitled: None,
                renamed: None,
                render_due: None,
                trace: None,
            };
            boot_scan(&mut run.controller, &run.v).await.unwrap();
            let page = EntityUri::block(OTHER_PAGE);
            let foreign = foreign_id(0);
            let mut other = Block::new_text(page.clone(), EntityUri::no_parent(), "Other");
            other.set_page(true);
            run.v.put(other);
            run.v.put(Block::new_text(foreign.clone(), page, "foreign"));
            let disk = std::fs::read_to_string(&run.v.path).unwrap();
            std::fs::write(
                &run.v.path,
                format!(
                    "{disk}* pasted 0\n:PROPERTIES:\n:ID: {}\n:END:\n",
                    foreign.id()
                ),
            )
            .unwrap();
            run.controller
                .on_file_changed(&run.v.path)
                .await
                .expect_err("a foreign id is held");
            run.fire_exit(0, holon_filesystem::writeback_net::PUBLISH_HERE)
                .await
                .unwrap();
            run.published(0, &foreign, Exit::PublishCopy).unwrap();
            // The copy now belongs here: the next outside edit is read in.
            let expect = edit_outside(&run.v.path, 3, &OutsideEdit::Content { pick: 2 }).unwrap();
            run.watch().await.unwrap();
            holds(&run.v, &expect).unwrap();
        });
}

/// What became of the block of a Holon write that a crash left open, while
/// Holon was closed.
#[derive(Clone, Copy, Debug)]
enum History {
    /// The write landed; the user then edited another block.
    Landed,
    /// The write never landed; the user then edited another block.
    NotLanded,
    /// The write landed and the user then edited its block.
    LandedThenEdited,
}

#[derive(Clone, Debug)]
struct OpenIntent {
    edit: Edit,
    history: History,
}

fn any_open_intent() -> impl Strategy<Value = OpenIntent> {
    (
        prop_oneof![
            (0..4usize).prop_map(|pick| Edit::Content { pick }),
            Just(Edit::NewHeadline),
        ],
        prop_oneof![
            Just(History::Landed),
            Just(History::NotLanded),
            Just(History::LandedThenEdited),
        ],
    )
        .prop_map(|(edit, history)| OpenIntent { edit, history })
}

/// The pick of [`edit_outside`] that names the headline `id` on disk.
fn pick_of(path: &Path, id: &EntityUri) -> Result<usize, String> {
    let disk = std::fs::read_to_string(path).map_err(|e| format!("read: {e}"))?;
    headline_chunks(&disk)
        .1
        .iter()
        .filter_map(|c| chunk_id(c))
        .position(|c| c == *id)
        .ok_or_else(|| format!("{id} is no headline on disk:\n{disk}"))
}

/// A crash leaves Holon's write open; while Holon is closed a peer changes the
/// written block and the user edits the file, so the file holds neither the
/// write nor the base. The boot takes the base per block: Holon's own landed or
/// unlanded change is never read in over the peer's. A block the user edited
/// after Holon changed it is read in from an ordinary file, and a visible
/// condition names the file and the block; a mount is held for that block, as
/// its edits go to every peer.
async fn ambiguous_boot(case: &OpenIntent, is_mount: bool) -> Result<(), String> {
    let mut r = Run::start(
        MountKind::PageShare,
        Registered::BeforeBoot,
        Start::FileOnDisk,
        is_mount,
        Habits::default(),
        None,
    )
    .await?;
    let at = match case.history {
        History::NotLanded => CrashAt::BeforeWrite,
        History::Landed | History::LandedThenEdited => CrashAt::AfterWrite,
    };
    *r.fs.crash.lock().unwrap() = Some(at);
    let died = apply(&mut r.controller, &r.v, 0, &case.edit).await;
    match &died {
        Err(e) if e.contains("[harness] Holon dies here") => {}
        _ => return Err(format!("the write did not die at {at:?}: {died:?}")),
    }
    let id = match doc_children(&r.v)
        .into_iter()
        .find(|b| b.content == "edit 0")
    {
        Some(b) => b.id,
        None => holon_headline_id(0),
    };
    let peer = "peer 0".to_string();
    r.v.store
        .lock()
        .unwrap()
        .get_mut(&id)
        .ok_or("the written block is not stored")?
        .content = peer.clone();
    let user = match case.history {
        History::LandedThenEdited => id.clone(),
        History::Landed | History::NotLanded => HEADLINES
            .iter()
            .map(|h| EntityUri::block(h))
            .find(|h| *h != id)
            .expect("two headlines"),
    };
    let pick = pick_of(&r.v.path, &user)?;
    let expect = edit_outside(&r.v.path, 1, &OutsideEdit::Content { pick })?;
    let page = read_page(&r.v.path)?;
    let calls = r.v.disclosures.calls().len();
    let restarted = r.restart(false).await;
    let content = |want: &EntityUri| {
        doc_children(&r.v)
            .into_iter()
            .find(|b| b.id == *want)
            .map(|b| b.content)
    };
    if is_mount && matches!(case.history, History::LandedThenEdited) {
        let held = format!("held {} OpenWrite: ", r.v.path.display());
        let calls = &r.v.disclosures.calls()[calls..];
        let named = calls
            .iter()
            .any(|c| c.starts_with(&held) && c.contains(id.as_str()));
        let left = (content(&id), read_page(&r.v.path)?);
        return match named && left == (Some(peer), page) {
            true => Ok(()),
            false => Err(format!(
                "no hold names {id}, or it changed the block or the file: {restarted:?} {calls:?} \
                 {left:?}"
            )),
        };
    }
    restarted?;
    holds(&r.v, &expect)?;
    let named =
        r.v.disclosures.ambiguous().iter().any(|d| {
            d.starts_with(&format!("{}: ", r.v.path.display())) && d.contains(id.as_str())
        });
    match case.history {
        History::LandedThenEdited if named => Ok(()),
        History::LandedThenEdited => Err(format!(
            "no condition names {} and the block {id}: {:?}",
            r.v.path.display(),
            r.v.disclosures.ambiguous()
        )),
        _ if content(&id) != Some(peer.clone()) => Err(format!(
            "the boot read Holon's own write of {id} in over the peer's {peer:?}: {:?}",
            content(&id)
        )),
        _ if named => Err(format!(
            "a block Holon's write resolves is disclosed as ambiguous: {:?}",
            r.v.disclosures.ambiguous()
        )),
        _ => Ok(()),
    }
}

fn check_open_intent(case: &OpenIntent) -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    [false, true]
        .into_iter()
        .try_for_each(|is_mount| rt.block_on(ambiguous_boot(case, is_mount)))
        .map_err(|e| format!("{case:?}: {e}"))
}

/// Gate: nextest (holon-orgmode, test binary `main`).
#[test]
fn an_ambiguous_boot_takes_the_base_per_block() {
    let failed: Vec<String> = [
        History::Landed,
        History::NotLanded,
        History::LandedThenEdited,
    ]
    .into_iter()
    .map(|history| OpenIntent {
        edit: Edit::Content { pick: 0 },
        history,
    })
    // A red the generator once found, cause not traced.
    .chain(std::iter::once(OpenIntent {
        edit: Edit::NewHeadline,
        history: History::Landed,
    }))
    .filter_map(|c| check_open_intent(&c).err())
    .collect();
    assert!(
        failed.is_empty(),
        "static cases failed:\n{}",
        failed.join("\n")
    );
    proptest!(ProptestConfig::with_cases(16), |(case in any_open_intent())| {
        check_open_intent(&case).map_err(TestCaseError::fail)?;
    });
}

/// A user save of the text from before Holon's exchange lands after the
/// exchange and before the read-back: Holon's change and the user's headline
/// both stay in the store and the file, or a disclosed copy keeps the change.
/// When the save changes Holon's headline, Holon's text stays and a conflict
/// copy with a notice keeps the user's.
/// Fixed cases, not a PBT: one instant and two saves.
#[tokio::test]
async fn a_save_of_older_text_after_the_exchange_keeps_holons_change() -> Result<(), String> {
    let (mut lost, mut ends) = (Vec::new(), Vec::new());
    for save in [
        OutsideEdit::IdlessHeadline,
        OutsideEdit::Content { pick: 0 },
    ] {
        let (texts, end) = a_save_of_older_text_after_the_exchange(&save).await?;
        if !texts.is_empty() {
            lost.push(format!("{save:?}: {}", texts.join(", ")));
            ends.push(format!("--- save {save:?}\n{end}"));
        }
    }
    // The known-red row matches the first line only.
    assert!(
        lost.is_empty(),
        "a change is lost. {}\n{}",
        lost.join("; "),
        ends.join("\n")
    );
    Ok(())
}

/// The texts that are lost, and what the store, the file and the disclosures
/// hold.
async fn a_save_of_older_text_after_the_exchange(
    save: &OutsideEdit,
) -> Result<(Vec<&'static str>, String), String> {
    let mut run = Run::start(
        MountKind::PageShare,
        Registered::BeforeBoot,
        Start::FileOnDisk,
        true,
        Habits::default(),
        None,
    )
    .await?;
    let path = run.v.path.clone();
    let (expect, older) = edited(&read_page(&path)?, 1, save);
    let calls = run.v.disclosures.calls().len();
    let saved = Arc::new(AtomicBool::new(false));
    let (to, done) = (path.clone(), saved.clone());
    *run.fs.save_after_exchange.lock().unwrap() = Some(Box::new(move || {
        std::fs::write(&to, older).expect("the user's save");
        done.store(true, Ordering::SeqCst);
    }));
    let (line, _) = run.apply(0, &Edit::Content { pick: 0 }).await?;
    assert!(saved.load(Ordering::SeqCst), "the save landed");
    for _ in 0..3 {
        run.watch().await?;
    }
    let page = read_page(&path)?;
    let store = blocks(&run.v);
    let both = |text: &str| {
        store.iter().any(|(_, content)| content == text) && page.contains(&format!("* {text}\n"))
    };
    let calls = &run.v.disclosures.calls()[calls..];
    let copied = calls
        .iter()
        .filter(|c| c.starts_with("copy kept "))
        .any(|c| {
            c.split('"')
                .filter_map(|name| std::fs::read_to_string(name).ok())
                .any(|copy| copy.contains("* edit 0\n"))
        });
    let checks = match &expect {
        Expect::Content { id, text, .. } => {
            assert_eq!(*id, line, "both sides change one headline");
            in_the_line_or_a_conflict_copy(&run, id, text)?;
            let told = calls.contains(&format!("overruled {id}"));
            // Without Holon's text there is nothing to tell the user about.
            let holons = both("edit 0");
            [
                (holons, "Holon's \"edit 0\""),
                (told || !holons, "the notice of the user's save"),
            ]
        }
        _ => [
            (both("edit 0") || copied, "Holon's \"edit 0\""),
            (both("outside 1"), "the user's \"outside 1\""),
        ],
    };
    let lost = checks
        .iter()
        .filter_map(|(kept, text)| (!kept).then_some(*text))
        .collect();
    let end = format!("--- store\n{store:?}\n--- file\n{page}\n--- disclosures\n{calls:?}");
    Ok((lost, end))
}

/// The user saves before Holon's exchange and again over Holon's text, while
/// `.holon/kept` is of `kept`, which another device may have put there. A
/// real or absent `kept` takes the latest save in a disclosed copy; any other
/// kind refuses the copy naming the path, after the earlier save is back in
/// the file and while the latest save is in the exchange temp file, so each
/// text of the user is still on disk and nothing outside the vault changed.
#[cfg(unix)]
async fn a_refused_kept_copy_keeps_each_save(
    kept: crate::state_folder_support::Kind,
) -> Result<(), String> {
    use crate::state_folder_support::Ground;
    let mut run = Run::start(
        MountKind::PageShare,
        Registered::BeforeBoot,
        Start::FileOnDisk,
        true,
        Habits::default(),
        None,
    )
    .await?;
    let outside = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
    let ground = Ground::lay(
        run.v.path.parent().expect("the vault root"),
        &outside.path().join("outside"),
    );
    std::fs::create_dir_all(ground.state()).map_err(|e| format!("create .holon: {e}"))?;
    let kept_dir = ground.state().join("kept");
    assert!(
        std::fs::symlink_metadata(&kept_dir).is_err(),
        "no copy was kept before the race"
    );
    ground.plant(&kept_dir, kept, true, "");
    let bad = match kept.is_real_or_absent() {
        true => Vec::new(),
        false => vec![kept_dir.clone()],
    };
    let outside_before = crate::state_folder_support::entries_under(&ground.outside);
    let inner_before = crate::state_folder_support::entries_under(&ground.vault.join("inner"));
    let earlier = Arc::new(Mutex::new(None));
    let (path, slot) = (run.v.path.clone(), earlier.clone());
    *run.fs.save_before_write.lock().unwrap() = Some(Box::new(move || {
        let text = edit_outside(&path, 0, &OutsideEdit::Content { pick: 1 })
            .and_then(|_| std::fs::read_to_string(&path).map_err(|e| format!("read: {e}")));
        *slot.lock().unwrap() = Some(text);
    }));
    let newer = Arc::new(Mutex::new(None));
    let (path, slot) = (run.v.path.clone(), newer.clone());
    *run.fs.save_after_exchange.lock().unwrap() = Some(Box::new(move || {
        let text = edit_outside(&path, 100, &OutsideEdit::Content { pick: 2 })
            .and_then(|_| std::fs::read_to_string(&path).map_err(|e| format!("read: {e}")));
        *slot.lock().unwrap() = Some(text);
    }));
    let calls = run.v.disclosures.calls().len();
    let applied = run.apply(0, &Edit::Content { pick: 0 }).await;
    run.fs.save_before_write.lock().unwrap().take();
    run.fs.save_after_exchange.lock().unwrap().take();
    let earlier = earlier
        .lock()
        .unwrap()
        .take()
        .ok_or("the user's first save never happened")??;
    let newer = newer
        .lock()
        .unwrap()
        .take()
        .ok_or("the user's save over Holon's text never happened")??;
    if crate::state_folder_support::entries_under(&ground.outside) != outside_before
        || crate::state_folder_support::entries_under(&ground.vault.join("inner")) != inner_before
    {
        return Err("a kept copy changed a file outside its real folder".to_string());
    }
    match applied {
        Ok(_) if bad.is_empty() => run.kept_latest_save(&newer, calls),
        Ok(_) => Err(format!("the copy was kept past {bad:?}")),
        Err(e) if bad.is_empty() => Err(e),
        Err(e) => {
            crate::state_folder_support::names_a_bad_path(&e, &bad).map_err(|e| e.to_string())?;
            let temp = holon_filesystem::fs_port::swap_temp_path(&run.v.path)
                .map_err(|e| format!("{e}"))?;
            let on_disk: Vec<String> = [run.v.path.clone(), temp]
                .iter()
                .filter_map(|p| std::fs::read_to_string(p).ok())
                .collect();
            match [&earlier, &newer].into_iter().all(|t| on_disk.contains(t)) {
                true => Ok(()),
                false => Err(format!(
                    "a save of the user is gone after the refused copy: {e}\n--- earlier\n\
                     {earlier}\n--- latest\n{newer}\n--- on disk\n{on_disk:?}"
                )),
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn a_refused_kept_copy_keeps_each_save_of_the_user() {
    use crate::state_folder_support::Kind;
    crate::state_folder_support::check_each(
        &["kept"],
        crate::state_folder_support::KINDS_LINKS_FIRST.to_vec(),
        crate::state_folder_support::any_kind(),
        16,
        |kind: &Kind| vec![("kept", *kind)],
        |kind| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime")
                .block_on(a_refused_kept_copy_keeps_each_save(kind))
                .map_err(TestCaseError::fail)
        },
    );
}

/// A block changes in Holon, and before the file has the change the user
/// deletes the block in the file. The deletion is of the text that the file
/// had: the block stays with the change, goes back into the file, and a notice
/// names it, with no conflict copy. Without a change the block goes, with no
/// copy and no notice.
///
/// Runs every case of its input space, so there is nothing to draw.
#[test]
fn a_block_deleted_in_the_file_keeps_the_change_the_file_never_had() {
    let mut broken = Vec::new();
    for kind in [
        None,
        Some(MountKind::PageShare),
        Some(MountKind::BlockShare),
    ] {
        for closed in [false, true] {
            for changed in [false, true] {
                for pick in 0..HEADLINES.len() {
                    let case = format!(
                        "file {kind:?}, deleted while Holon is closed {closed}, \
                         changed {changed}, block {pick}"
                    );
                    let found = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("tokio runtime")
                        .block_on(delete_beside_a_change(kind, closed, changed, pick));
                    println!("[case] {case}: {found:?}");
                    broken.extend(found.err().map(|e| format!("{case}: {e}")));
                }
            }
        }
    }
    assert!(broken.is_empty(), "{}", broken.join("\n"));
}

async fn delete_beside_a_change(
    kind: Option<MountKind>,
    closed: bool,
    changed: bool,
    pick: usize,
) -> Result<(), String> {
    const CHANGE: &str = "changed in Holon";
    let mut run = Run::start(
        kind.unwrap_or(MountKind::PageShare),
        Registered::BeforeBoot,
        Start::FileOnDisk,
        kind.is_some(),
        Habits::default(),
        None,
    )
    .await?;
    // Holon's write gives the file a merge base.
    run.apply(0, &Edit::Content { pick: 0 }).await?;
    let (_, chunks) = headline_chunks(&render(&run.v)?);
    let id = chunk_id(&chunks[pick]).expect("each headline has an id");
    if changed {
        let mut store = run.v.store.lock().unwrap();
        store.get_mut(&id).expect("a stored block").content = CHANGE.to_string();
    }
    let calls = run.v.disclosures.calls().len();
    let pick = pick_of(&run.v.path, &id)?;
    edit_outside(&run.v.path, 1, &OutsideEdit::Delete { pick })?;
    match closed {
        true => run.restart(true).await?,
        false => run.watch().await?,
    }
    let stored = run
        .v
        .store
        .lock()
        .unwrap()
        .get(&id)
        .map(|b| b.content.clone());
    let disk = std::fs::read_to_string(&run.v.path).map_err(|e| format!("read: {e}"))?;
    let root = run.v.path.parent().expect("the vault root");
    let copies: Vec<PathBuf> = std::fs::read_dir(root)
        .expect("read the vault")
        .map(|entry| entry.expect("an entry").path())
        .filter(|path| holon_core::conflict_copy::is_conflict_copy(path))
        .collect();
    let mut notices = run.v.disclosures.calls().split_off(calls);
    // Each read of a file that succeeds is reported too.
    notices.retain(|notice| !notice.starts_with("recovered "));
    // The put-back is a write, and a landed write of a mount clears its refused
    // exchange.
    let put_back = [format!("put back {id}")]
        .into_iter()
        .chain(kind.map(|_| format!("cleared {} mount-swap-refused", run.v.path.display())))
        .collect::<Vec<_>>();
    match (changed, stored, copies.as_slice()) {
        (false, None, []) if notices.is_empty() => Ok(()),
        (true, Some(text), [])
            if text == CHANGE && disk.contains(&format!("* {CHANGE}\n")) && notices == put_back =>
        {
            Ok(())
        }
        (_, stored, _) => Err(format!(
            "stored {stored:?}, copies {copies:?}, notices {notices:?}, the file:\n{disk}"
        )),
    }
}

/// Why Holon's edit of the shared page has not reached its file.
#[derive(Clone, Copy, Debug)]
enum Unwritten {
    /// The file system has no atomic exchange for the file.
    Refused,
    /// The file declares a block of another page.
    Held,
}

/// The user's save over "Headline 0", where Holon wrote "edit 0": one of the
/// same word, and one of the other word.
const SAVES: [&str; 2] = ["Saved 0", "Headline 9"];

/// Holon's edit of a headline is in no file, then the user saves `save` over
/// the same headline. Without a text merger the file's version goes to a
/// conflict copy, and a notice names the block, also when the two edits are of
/// different words.
async fn save_over_an_unwritten_edit(
    why: Unwritten,
    restarts: bool,
    save: &str,
) -> Result<(), String> {
    let mut r = Run::start(
        MountKind::PageShare,
        Registered::BeforeBoot,
        Start::FileOnDisk,
        true,
        Habits::default(),
        None,
    )
    .await?;
    let disk = |r: &Run| std::fs::read_to_string(&r.v.path).map_err(|e| format!("read: {e}"));
    let show = |r: &Run, step: &str, others: &[&str]| {
        let base = base_on_disk(r, others)?;
        let store: Vec<String> = doc_children(&r.v).into_iter().map(|b| b.content).collect();
        println!(
            "{why:?} restarts={restarts} {save:?} | {step} | Base {:?} | file {:?} | store {store:?}",
            headlines_of(&base),
            headlines_of(&disk(r)?)
        );
        Ok::<_, String>(base)
    };
    let first = show(&r, "shared", &[])?;
    match why {
        Unwritten::Refused => r.holon_refused(0, &Edit::Content { pick: 0 }).await?,
        Unwritten::Held => {
            let page = EntityUri::block(OTHER_PAGE);
            let mut other = Block::new_text(page.clone(), EntityUri::no_parent(), "Other");
            other.set_page(true);
            r.v.put(other);
            r.v.put(Block::new_text(foreign_id(1), page, "foreign"));
            let pasted = format!(
                "{}* pasted\n:PROPERTIES:\n:ID: {}\n:END:\n",
                disk(&r)?,
                foreign_id(1).id()
            );
            std::fs::write(&r.v.path, pasted).map_err(|e| format!("write: {e}"))?;
            let refused = r.watch().await;
            if refused.is_ok() || !r.controller.is_held(&r.v.path) {
                return Err(format!(
                    "the pasted block does not hold the file: {refused:?}"
                ));
            }
            r.apply(0, &Edit::Content { pick: 0 }).await?;
        }
    }
    if show(&r, "Holon's edit", &[])? != first {
        return Err("the Base is not the last text that Holon and the file agreed on".into());
    }
    let saved = shared_page_file().replace("* Headline 0\n", &format!("* {save}\n"));
    std::fs::write(&r.v.path, &saved).map_err(|e| format!("write: {e}"))?;
    show(&r, "the user's save", &[])?;
    let calls = r.v.disclosures.calls().len();
    match restarts {
        true => r.restart(false).await?,
        false => r.watch().await?,
    }
    // A boot gives the page of the pasted block, which the store holds, its own
    // file.
    let others: &[&str] = match (why, restarts) {
        (Unwritten::Held, true) => &["Other.org"],
        _ => &[],
    };
    show(&r, "the save is read", others)?;
    let copies = conflict_copies_of(&r)?;
    let told = r.v.disclosures.calls();
    println!(
        "{why:?} restarts={restarts} {save:?} | copies {:?} | notices {:?}",
        copies.iter().map(|c| headlines_of(c)).collect::<Vec<_>>(),
        &told[calls..]
    );

    let block = EntityUri::block(HEADLINES[0]);
    let stored = doc_children(&r.v)
        .into_iter()
        .find(|b| b.id == block)
        .ok_or("the store lost the headline")?
        .content;
    if stored != "edit 0" {
        return Err(format!("the store holds {stored:?}, not Holon's edit"));
    }
    file_matches_store(&r.v)?;
    if copies != [saved] {
        return Err(format!(
            "the user's save is not in one conflict copy: {copies:?}"
        ));
    }
    if !told[calls..].contains(&format!("overruled {block}")) {
        return Err(format!("no notice names {block}: {told:?}"));
    }
    Ok(())
}

fn headlines_of(text: &str) -> Vec<&str> {
    text.lines().filter_map(|l| l.strip_prefix("* ")).collect()
}

/// The Base of the shared file. The Bases are exactly those of the shared file
/// and of the vault files `others`.
fn base_on_disk(r: &Run, others: &[&str]) -> Result<String, String> {
    let root = r.v.path.parent().expect("the vault root");
    let dir = root.join(".holon/bases");
    let name_of = |rel: &str| {
        holon_filesystem::base_sidecar::BaseSidecars::hash(&EntityUri::file(rel).to_string())
    };
    let shared = name_of(
        &r.v.path
            .strip_prefix(root)
            .expect("the shared file is in the vault")
            .to_string_lossy(),
    );
    let expected: BTreeSet<String> = others
        .iter()
        .map(|rel| name_of(rel))
        .chain([shared.clone()])
        .collect();
    let mut bases = BTreeMap::new();
    for entry in std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let path = entry.map_err(|e| format!("{}: {e}", dir.display()))?.path();
        if !is_intent(&path) {
            let name = path
                .file_name()
                .expect("a Base has a name")
                .to_string_lossy()
                .to_string();
            bases.insert(
                name,
                std::fs::read_to_string(&path).map_err(|e| format!("read: {e}"))?,
            );
        }
    }
    if bases.keys().cloned().collect::<BTreeSet<_>>() != expected {
        return Err(format!(
            "the Bases are {bases:?}, not those of the shared file {shared} and of {others:?}"
        ));
    }
    Ok(bases
        .remove(&shared)
        .expect("the shared file's Base is expected"))
}

fn conflict_copies_of(r: &Run) -> Result<Vec<String>, String> {
    let dir = r.v.path.parent().expect("the vault root");
    let mut copies = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let path = entry.map_err(|e| format!("{}: {e}", dir.display()))?.path();
        if holon_core::conflict_copy::is_conflict_copy(&path) {
            copies.push(std::fs::read_to_string(&path).map_err(|e| format!("read: {e}"))?);
        }
    }
    Ok(copies)
}

/// `text` is in the line `id`, or in a conflict copy.
fn in_the_line_or_a_conflict_copy(r: &Run, id: &EntityUri, text: &str) -> Result<(), String> {
    let line = doc_children(&r.v).into_iter().find(|b| b.id == *id);
    let copies = conflict_copies_of(r)?;
    let in_a_copy = copies.iter().any(|c| headlines_of(c).contains(&text));
    match line.as_ref().is_some_and(|b| b.content == text) || in_a_copy {
        true => Ok(()),
        false => Err(format!(
            "the user's {text:?} is nowhere: the line is {line:?}, the conflict copies {copies:?}"
        )),
    }
}

/// Fixed cases, no draw: the hand-over has four orders, all four run here with
/// each save.
#[test]
fn a_save_over_an_edit_that_no_file_holds_keeps_both_texts() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut wrong = Vec::new();
    for why in [Unwritten::Refused, Unwritten::Held] {
        for restarts in [false, true] {
            for save in SAVES {
                if let Err(e) = rt.block_on(save_over_an_unwritten_edit(why, restarts, save)) {
                    wrong.push(format!("{why:?} restarts={restarts} {save:?}: {e}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
