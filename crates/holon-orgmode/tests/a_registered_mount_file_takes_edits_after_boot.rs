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
//! @pbt covers state-folder-kept-copy-refused — the kinds of `.holon/kept`
//! during a save over Holon's text: a refused copy names the path, and each
//! save of the user is still on disk
//! @pbt overlaps boot_suite::share_mount_boot_writeback — kept: that test runs
//! one instance and cannot draw the receiver; this layer does not know the role
//! @pbt gate nextest (holon-orgmode, test binary `main`)

use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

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
use holon_filesystem::fs_port::FileMeta;
use holon_filesystem::fs_port::FileStamp;
use holon_filesystem::fs_port::FileSystem;
use holon_filesystem::fs_port::ScannedEntries;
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

/// The real file system, with the things a test cannot make it do on
/// demand: refuse the atomic exchange, take a user's save in the instant
/// between Holon's read and its write of the file, and take another save
/// over Holon's text before Holon swaps the first save back.
#[derive(Default)]
struct HarnessFs {
    refuses_exchange: AtomicBool,
    save_before_write: Mutex<Option<Save>>,
    save_after_exchange: Mutex<Option<Save>>,
    /// Where the next write of the vault file dies, as a crash would.
    crash: Mutex<Option<CrashAt>>,
    wrote_file: AtomicBool,
    /// The atomic exchanges of the vault file that went through.
    exchanges: Arc<AtomicUsize>,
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

    fn save_now(&self) {
        if let Some(save) = self.save_before_write.lock().unwrap().take() {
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

    /// The write of the vault file, with the crash points around it.
    async fn file_write<T>(
        &self,
        write: impl std::future::Future<Output = std::io::Result<T>>,
    ) -> std::io::Result<T> {
        if self.dies(CrashAt::BeforeWrite, true) {
            return Err(died());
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
                | CrashAt::BeforeSwapBack,
            ) => {
                *crash = None;
                Err(died())
            }
            _ => Ok(written),
        }
    }
}

fn died() -> std::io::Error {
    std::io::Error::other("[harness] Holon dies here")
}

fn is_intent(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "intent")
}

#[async_trait]
impl FileSystem for HarnessFs {
    async fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
        RealFileSystem.read_to_string(path).await
    }
    async fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        RealFileSystem.read(path).await
    }
    async fn read_stamped(&self, path: &Path) -> std::io::Result<StampedRead> {
        RealFileSystem.read_stamped(path).await
    }
    async fn write(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        RealFileSystem.write(path, contents).await?;
        let wrote = self.wrote_file.load(Ordering::SeqCst);
        let base = path.components().any(|c| c.as_os_str() == "bases") && !is_intent(path);
        match self.dies(CrashAt::AfterBaseSaved, wrote && base) {
            true => Err(died()),
            false => Ok(()),
        }
    }
    async fn write_if_unchanged(
        &self,
        path: &Path,
        expected: &FileStamp,
        contents: &[u8],
    ) -> std::io::Result<WriteBack> {
        self.save_now();
        self.file_write(RealFileSystem.write_if_unchanged(path, expected, contents))
            .await
    }
    async fn write_swapping(
        &self,
        path: &Path,
        contents: &[u8],
    ) -> std::io::Result<Option<String>> {
        if self.refuses_exchange.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!("no atomic exchange for {}", path.display()),
            ));
        }
        let swapped_before = self.wrote_file.load(Ordering::SeqCst);
        if self.dies(CrashAt::BeforeSwapBack, swapped_before) {
            self.record(|t| t.env("SwapWrite"));
            return Err(died());
        }
        self.save_now();
        if self.dies(CrashAt::BeforeWrite, true) {
            // The port stages the render at the temp path before the
            // exchange; Holon dies between the two.
            std::fs::write(holon_filesystem::fs_port::swap_temp_path(path)?, contents)?;
            return Err(died());
        }
        let out = RealFileSystem.write_swapping(path, contents).await?;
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
                Err(died())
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
        self.save_now();
        self.file_write(RealFileSystem.write_new(path, contents))
            .await
    }
    async fn remove(&self, path: &Path) -> std::io::Result<()> {
        let wrote = self.wrote_file.load(Ordering::SeqCst);
        if self.dies(CrashAt::BeforeIntentDropped, wrote && is_intent(path)) {
            // Base and row are committed, the temp file is gone.
            self.record(|t| t.env("Commit"));
            return Err(died());
        }
        RealFileSystem.remove(path).await
    }
    async fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFileSystem.create_dir_all(path).await
    }
    async fn scan_directory(&self, root: &Path) -> std::io::Result<ScannedEntries> {
        RealFileSystem.scan_directory(root).await
    }
    async fn metadata(&self, path: &Path) -> std::io::Result<FileMeta> {
        RealFileSystem.metadata(path).await
    }
    fn exists(&self, path: &Path) -> bool {
        RealFileSystem.exists(path)
    }
    async fn read_own_file(&self, path: &std::path::Path) -> std::io::Result<Option<String>> {
        RealFileSystem.read_own_file(path).await
    }
    fn entry_at(
        &self,
        path: &Path,
    ) -> std::io::Result<Option<holon_filesystem::state_dir::EntryKind>> {
        RealFileSystem.entry_at(path)
    }
    fn create_dir(&self, path: &Path) -> std::io::Result<()> {
        RealFileSystem.create_dir(path)
    }
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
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
    /// The written bytes are the base file; the row still names the old base.
    AfterBaseSaved,
    /// Base and row are committed; the Intent is still there.
    BeforeIntentDropped,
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
}

/// What the condition of a held cut says it costs to publish it here.
const BROKEN_LINKS: &str = "links to the old block break";

/// The user's way out of a pasted foreign id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Exit {
    /// The user takes the paste out of the file again.
    TakeOut,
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

/// Where the page is when the case starts.
#[derive(Clone, Copy, Debug)]
enum Start {
    FileOnDisk,
    /// Only the store holds the page, as on a receiver: Holon's first write
    /// creates the mount file.
    StoreOnly,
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
    let crash_at = prop_oneof![
        Just(CrashAt::BeforeWrite),
        Just(CrashAt::AfterWrite),
        Just(CrashAt::AfterExchange),
        Just(CrashAt::AfterExchangeOfASave),
        Just(CrashAt::BeforeSwapBack),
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
                    Just(Exit::PublishCopy),
                    Just(Exit::PublishCut),
                    Just(Exit::PublishAfterCutSeen),
                    Just(Exit::Discard),
                    Just(Exit::Keep),
                ])
                    .prop_map(|(at_boot, exit)| Step::Foreign { at_boot, exit }),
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
                .flat_map(|at| {
                    [
                        vec![Step::HolonCrashed {
                            edit: Edit::Content { pick: 0 },
                            at,
                        }],
                        vec![
                            Step::HolonCrashed {
                                edit: Edit::NewHeadline,
                                at,
                            },
                            outside(O::Delete { pick: 2 }, Seen::Late),
                            Step::Crash,
                        ],
                    ]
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

/// The boot's scan of the one vault file, as the file-sync task runs it.
async fn boot_scan(controller: &mut FileSyncController, v: &Vault) -> Result<(), String> {
    controller
        .initialize()
        .await
        .map_err(|e| format!("initialize: {e:#}"))?;
    controller.begin_initial_scan();
    if v.path.exists() {
        let outcome = controller
            .on_file_changed(&v.path)
            .await
            .map_err(|e| format!("scan {}: {e:#}", v.path.display()))?;
        if outcome != IngestOutcome::Ingested {
            return Err(format!("scan {}: {outcome:?}", v.path.display()));
        }
    }
    controller
        .finish_initial_scan(30_000)
        .await
        .map_err(|e| format!("finish the scan: {e:#}"))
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

/// What the store must hold once the controller has seen an outside edit.
#[derive(Clone, Debug)]
enum Expect {
    Content {
        id: EntityUri,
        text: String,
    },
    Exists {
        text: String,
    },
    Gone {
        id: EntityUri,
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
    /// line) and the refusal is disclosed. The file holds `line` again once
    /// an exchange ran after the edit (`exchanges` passed `at`): a refusal
    /// blocks every write.
    TitleKept {
        line: Option<String>,
        at: usize,
        exchanges: Arc<AtomicUsize>,
    },
}

impl Expect {
    fn block(&self) -> Option<&EntityUri> {
        match self {
            Expect::Content { id, .. } | Expect::Gone { id } | Expect::After { id, .. } => Some(id),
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
    let disk = std::fs::read_to_string(path).map_err(|e| format!("read: {e}"))?;
    let (head, mut chunks) = headline_chunks(&disk);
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
            std::fs::write(path, format!("{head}{}", chunks.concat()))
                .map_err(|e| format!("write the outside edit: {e}"))?;
            return Ok(Expect::Title { text });
        }
        OutsideEdit::Content { pick } if !with_id.is_empty() => {
            let c = with_id[pick % with_id.len()];
            let chunk = &chunks[c];
            let first = chunk.find('\n').map_or(chunk.len(), |n| n + 1);
            let id = chunk_id(chunk).expect("picked among headlines with an id");
            chunks[c] = format!("* {text}\n{}", &chunk[first..]);
            Expect::Content { id, text }
        }
        OutsideEdit::Delete { pick } if !with_id.is_empty() => {
            let c = with_id[pick % with_id.len()];
            let id = chunk_id(&chunks[c]).expect("picked among headlines with an id");
            chunks.remove(c);
            Expect::Gone { id }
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
    std::fs::write(path, format!("{head}{}", chunks.concat()))
        .map_err(|e| format!("write the outside edit: {e}"))?;
    Ok(expect)
}

fn holds(v: &Vault, expect: &Expect) -> Result<(), String> {
    let children = doc_children(v);
    let ok = match expect {
        Expect::Content { id, text } => children.iter().any(|b| b.id == *id && b.content == *text),
        Expect::Exists { text } => children.iter().any(|b| b.content == *text),
        Expect::Gone { id } => !v.store.lock().unwrap().contains_key(id),
        Expect::After { id, prev } => {
            let at = |want: &EntityUri| children.iter().position(|b| b.id == *want);
            matches!((at(prev), at(id)), (Some(p), Some(i)) if p < i)
        }
        Expect::Title { text } => title_line(&render(v)?) == Some(format!("#+TITLE: {text}")),
        Expect::TitleKept {
            line,
            at,
            exchanges,
        } => {
            let disk = std::fs::read_to_string(&v.path).map_err(|e| format!("read: {e}"))?;
            let refused = format!(
                "container title refused {} {}",
                v.path.display(),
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
    let net = holon_net_shell::Shell::new(holon_filesystem::writeback_net::net())
        .expect("the write-back net loads");
    let controller = v
        .restart_over(fs.clone())
        .with_mount_registry(mount.clone())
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
    /// A refused exchange left the mount file without a write the ordinary
    /// file got, so a later outside edit picks a headline of a different
    /// text; or a discard or keep exit took an unseen edit the ordinary file
    /// ingests: the two stores are no longer compared, each run's own oracle
    /// stays.
    diverged: bool,
    /// Blocks of a Holon write that died before it reached the file: the
    /// store holds them, the file does not yet.
    owed: HashSet<String>,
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
        trace: Option<Sink>,
    ) -> Result<Run, String> {
        let v = vault();
        let mount = PageMount::new(kind);
        let fs = Arc::new(HarnessFs {
            trace: trace.clone(),
            ..HarnessFs::default()
        });
        if let Start::StoreOnly = start {
            return Self::start_store_only(v, mount, fs, registered, is_mount, trace).await;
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
            diverged: false,
            owed: HashSet::new(),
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

    /// Attaches the component's state to the trace's last step.
    fn observe(&self) {
        if let Some(trace) = &self.trace {
            let state = crate::share_file_base_trace::observe(
                self.v.path.parent().expect("the vault root"),
                &self.v.path,
                self.controller.is_held(&self.v.path),
            );
            trace.lock().unwrap().observed(state);
        }
    }

    /// A Holon edit: a peer's operation reaches the shared document.
    async fn apply(&mut self, i: usize, edit: &Edit) -> Result<(EntityUri, String), String> {
        self.record(|t| t.peer_op());
        apply(&mut self.controller, &self.v, i, edit).await
    }

    /// The store holds the shared page and no file exists; Holon's first
    /// write creates it.
    async fn start_store_only(
        v: Vault,
        mount: Arc<PageMount>,
        fs: Arc<HarnessFs>,
        registered: Registered,
        is_mount: bool,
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
        let (mut controller, net) = controller(&v, &fs, &mount);
        boot_scan(&mut controller, &v).await?;
        mount.registered.store(is_mount, Ordering::SeqCst);
        let mut run = Run {
            v,
            mount,
            fs,
            controller,
            net,
            is_mount,
            unseen: Vec::new(),
            swap_refused_at: None,
            stalls_from: 0,
            diverged: false,
            owed: HashSet::new(),
            trace,
        };
        run.boot_unless_booted();
        run.holon(FIRST_WRITE, &Edit::NewHeadline)
            .await
            .map_err(|e| format!("the first write: {e}"))?;
        Ok(run)
    }

    async fn restart(&mut self, clean: bool) -> Result<(), String> {
        if clean {
            self.controller
                .stamp_written_hashes()
                .await
                .map_err(|e| format!("record the written hashes at the stop: {e:#}"))?;
        }
        self.record(|t| t.env("Crash"));
        (self.controller, self.net) = controller(&self.v, &self.fs, &self.mount);
        boot_scan(&mut self.controller, &self.v).await
    }

    async fn watch(&mut self) -> Result<(), String> {
        self.controller
            .on_file_changed(&self.v.path)
            .await
            .map(|_| ())
            .map_err(|e| format!("watcher event: {e:#}"))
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
        let (id, text) = self.apply(i, edit).await?;
        // Holon's edit of a block the user changed unseen is a race; the
        // 3-way rule of org files decides it, which the comparison with the
        // ordinary file judges. The harness wires no text merger, so the
        // rule there is whole-value LWW: the file wins.
        let raced = self.unseen.iter().any(|e| e.block() == Some(&id));
        self.unseen.retain(|e| e.block() != Some(&id));
        self.stalls()?;
        self.seen_all()?;
        file_matches_store(&self.v)?;
        if let Some(at) = self.swap_refused_at.take() {
            let lifted = format!("cleared {} mount-swap-refused", self.v.path.display());
            if !self.v.disclosures.calls()[at..].contains(&lifted) {
                return Err(format!(
                    "the write lifted no refused exchange: {:?}",
                    self.v.disclosures.calls()
                ));
            }
        }
        match raced {
            true => Ok(()),
            false => text_is_a_headline_on_disk(&self.v, &text),
        }
    }

    /// The mount file keeps its bytes, the refusal is disclosed, and the
    /// store holds the edit.
    async fn holon_refused(&mut self, i: usize, edit: &Edit) -> Result<(), String> {
        let before = std::fs::read_to_string(&self.v.path).map_err(|e| format!("read: {e}"))?;
        let calls = self.v.disclosures.calls().len();
        self.fs.refuses_exchange.store(true, Ordering::SeqCst);
        let applied = self.apply(i, edit).await;
        self.fs.refuses_exchange.store(false, Ordering::SeqCst);
        let (id, text) = applied?;
        let raced = self.unseen.iter().any(|e| e.block() == Some(&id));
        self.unseen.retain(|e| e.block() != Some(&id));
        self.stalls()?;
        self.seen_all()?;
        let after = std::fs::read_to_string(&self.v.path).map_err(|e| format!("read: {e}"))?;
        if after != before {
            return Err(format!(
                "Holon wrote the mount file without an exchange.\n--- before\n{before}\n--- after\n{after}"
            ));
        }
        // A raced edit the file wins (3-way rule) leaves no write to refuse.
        if file_matches_store(&self.v).is_ok() {
            return match raced {
                true => Ok(()),
                false => Err("the edit left the file equal to the store's render".to_string()),
            };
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
        match raced || doc_children(&self.v).iter().any(|b| b.content == text) {
            true => Ok(()),
            false => Err(format!("the store lost the edit {text:?}")),
        }
    }

    /// The user's save survives Holon's write and reaches the store; Holon's
    /// edit stays unless the save raced it on the same block. A newer save
    /// over Holon's text (`again`, only a mount file is exchanged) is kept in
    /// a copy that is disclosed as the user's latest save.
    async fn holon_raced(
        &mut self,
        i: usize,
        edit: &Edit,
        save: &OutsideEdit,
        again: Option<&OutsideEdit>,
    ) -> Result<(), String> {
        let saved = Arc::new(Mutex::new(None));
        let (path, save, slot) = (self.v.path.clone(), save.clone(), saved.clone());
        let trace = self.trace.clone();
        *self.fs.save_before_write.lock().unwrap() = Some(Box::new(move || {
            *slot.lock().unwrap() = Some(edit_outside(&path, i, &save));
            user_save(&trace, &path);
        }));
        let newer = Arc::new(Mutex::new(None));
        if let Some(again) = again {
            let (path, again, slot) = (self.v.path.clone(), again.clone(), newer.clone());
            let trace = self.trace.clone();
            *self.fs.save_after_exchange.lock().unwrap() = Some(Box::new(move || {
                // Its own text: the older save's text may be on this block.
                let text = edit_outside(&path, i + 100, &again)
                    .and_then(|_| std::fs::read_to_string(&path).map_err(|e| format!("read: {e}")));
                if let Some(trace) = &trace {
                    trace
                        .lock()
                        .unwrap()
                        .user_save_in_exchange(path.parent().expect("the vault root"), &path);
                }
                *slot.lock().unwrap() = Some(text);
            }));
        }
        let calls = self.v.disclosures.calls().len();
        let applied = self.apply(i, edit).await;
        self.fs.save_before_write.lock().unwrap().take();
        self.fs.save_after_exchange.lock().unwrap().take();
        let (id, text) = applied?;
        let unseen_raced = self.unseen.iter().any(|e| e.block() == Some(&id));
        let Some(expect) = saved.lock().unwrap().take() else {
            // A raced edit the file wins (3-way rule) leaves no write to race.
            self.unseen.retain(|e| e.block() != Some(&id));
            self.stalls()?;
            self.seen_all()?;
            return match unseen_raced && file_matches_store(&self.v).is_ok() {
                true => Ok(()),
                false => Err("Holon wrote no file, so the user's save never landed".to_string()),
            };
        };
        let expect = expect?;
        let raced = unseen_raced || expect.mentions(&id);
        self.unseen.retain(|e| e.block() != Some(&id));
        if let Some(block) = expect.block() {
            self.unseen.retain(|e| !e.mentions(block));
        }
        self.unseen.push(expect);
        self.stalls()?;
        self.watch().await?;
        self.seen_all()?;
        if let Some(newer) = newer.lock().unwrap().take() {
            self.kept_latest_save(&newer?, calls)?;
        }
        match raced || doc_children(&self.v).iter().any(|b| b.content == text) {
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

    /// The crash loses nothing: the store keeps the peer's change of the
    /// block Holon wrote (the boot never reads Holon's own write in as an
    /// outside edit), and every outside edit made before.
    async fn holon_crashed(&mut self, i: usize, edit: &Edit, at: CrashAt) -> Result<(), String> {
        self.fs.wrote_file.store(false, Ordering::SeqCst);
        *self.fs.crash.lock().unwrap() = Some(at);
        let children = doc_children(&self.v);
        let target = match edit {
            Edit::Content { pick } if !children.is_empty() => {
                Some(children[pick % children.len()].id.clone())
            }
            _ => None,
        };
        let saved = Arc::new(Mutex::new(None));
        let saves = matches!(at, CrashAt::AfterExchangeOfASave | CrashAt::BeforeSwapBack);
        if saves {
            let (path, slot) = (self.v.path.clone(), saved.clone());
            let trace = self.trace.clone();
            *self.fs.save_before_write.lock().unwrap() = Some(Box::new(move || {
                *slot.lock().unwrap() = Some(edit_outside(&path, i, &OutsideEdit::IdlessHeadline));
                user_save(&trace, &path);
            }));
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
            // The file wins an edit of a block the user changed unseen, so
            // there may be nothing to write: the 3-way rule decides, as in
            // `holon`.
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
                    // The file wins Holon's edit of a block the user changed
                    // unseen, and the write that dies is still owed for another
                    // part of the file: the store holds the user's edit of it.
                    Some(id) if self.unseen.iter().any(|e| e.block() == Some(&id)) => {
                        let (won, rest) = std::mem::take(&mut self.unseen)
                            .into_iter()
                            .partition::<Vec<_>, _>(|e| e.block() == Some(&id));
                        self.unseen = rest;
                        won.iter().try_for_each(|e| holds(&self.v, e))?;
                        self.stalls_from = self.v.disclosures.calls().len();
                        self.restart(false).await?;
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
        self.restart(false).await?;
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
                let expect = match edit_outside(&self.v.path, i, edit)? {
                    Expect::Title { .. }
                        if self.is_mount && self.mount.kind == MountKind::BlockShare =>
                    {
                        Expect::TitleKept {
                            line: title_line(&render(&self.v)?),
                            at: self.fs.exchanges.load(Ordering::SeqCst),
                            exchanges: self.fs.exchanges.clone(),
                        }
                    }
                    expect => expect,
                };
                let path = &self.v.path;
                self.record(|t| {
                    t.user_save(path.parent().expect("the vault root"), path);
                });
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
            Step::Foreign { at_boot, exit } => self.foreign(i, *at_boot, *exit).await,
        }
    }

    /// A mount file is held: nothing of it is read in, the
    /// hold names the foreign id and is disclosed, and the foreign block
    /// stays in its page. An ordinary file reads the paste in as a move. Then
    /// the user takes `exit`.
    async fn foreign(&mut self, i: usize, at_boot: bool, exit: Exit) -> Result<(), String> {
        let page = EntityUri::block(OTHER_PAGE);
        let foreign = foreign_id(i);
        if !self.v.store.lock().unwrap().contains_key(&page) {
            let mut other = Block::new_text(page.clone(), EntityUri::no_parent(), "Other");
            other.set_page(true);
            self.v.put(other);
        }
        self.v
            .put(Block::new_text(foreign.clone(), page.clone(), "foreign"));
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
        let calls = self.v.disclosures.calls().len();
        let pasted = format!(
            "{before}* pasted {i}\n:PROPERTIES:\n:ID: {}\n:END:\n",
            foreign.id()
        );
        std::fs::write(&self.v.path, &pasted).map_err(|e| format!("paste: {e}"))?;
        self.record(|t| t.paste(&token));
        let seen = match at_boot {
            false => self.controller.on_file_changed(&self.v.path).await,
            true => {
                self.controller
                    .stamp_written_hashes()
                    .await
                    .map_err(|e| format!("record the written hashes at the stop: {e:#}"))?;
                self.record(|t| t.env("Crash"));
                (self.controller, self.net) = controller(&self.v, &self.fs, &self.mount);
                self.controller
                    .initialize()
                    .await
                    .map_err(|e| format!("initialize: {e:#}"))?;
                self.controller.begin_initial_scan();
                let seen = self.controller.on_file_changed(&self.v.path).await;
                self.controller
                    .finish_initial_scan(30_000)
                    .await
                    .map_err(|e| format!("finish the scan: {e:#}"))?;
                seen
            }
        };
        if self.is_mount {
            let err = match seen {
                Ok(outcome) => return Err(format!("the foreign id was not held: {outcome:?}")),
                Err(e) => e,
            };
            let held = err
                .downcast_ref::<holon_filesystem::AdapterRefusal>()
                .and_then(|r| r.reason.downcast_ref::<holon_filesystem::ShareFileHeld>())
                .ok_or_else(|| format!("not a hold: {err:#}"))?;
            if !matches!(&held.cause, holon_filesystem::HeldCause::ForeignId { ids, .. } if *ids == [foreign.clone()])
            {
                return Err(format!("the hold names {:?}", held.cause));
            }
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
            let disclosed = format!("held {} ForeignId", self.v.path.display());
            if !self.v.disclosures.calls()[calls..]
                .iter()
                .any(|c| c.starts_with(&disclosed) && c.contains(BROKEN_LINKS) == cut)
            {
                return Err(format!(
                    "the hold is not disclosed (cut {cut}: names {BROKEN_LINKS:?}): {:?}",
                    &self.v.disclosures.calls()[calls..]
                ));
            }
        } else {
            let _ = seen.map_err(|e| format!("the paste: {e:#}"))?;
        }
        // An ordinary file keeps a pasted foreign id as a block in two files
        // (lead decision): holds are for share mount files only.
        if exit == Exit::TakeOut || !self.is_mount {
            std::fs::write(&self.v.path, &before).map_err(|e| format!("unpaste: {e}"))?;
            self.record(|t| t.take_out(&token));
            self.watch().await?;
            return self.seen_all();
        }
        if let Exit::Discard | Exit::Keep = exit {
            return self.write_over_held(i, exit, &store, &pasted).await;
        }
        if exit == Exit::PublishAfterCutSeen {
            self.see_other_page().await?;
            self.record(|t| t.source_read(&token));
        }
        self.fire_exit(i, holon_filesystem::writeback_net::PUBLISH_HERE)
            .await?;
        self.diverged = true;
        if exit == Exit::PublishCut {
            self.see_other_page().await?;
            self.record(|t| t.source_read(&token));
        }
        self.published(i, &foreign, exit)
    }

    /// "Discard" or "keep a copy" of the held `pasted` file: the store stays
    /// `store`, the file holds the render, and only "keep" leaves one copy,
    /// of the paste, under `.holon/kept/`.
    async fn write_over_held(
        &mut self,
        i: usize,
        exit: Exit,
        store: &[(String, String)],
        pasted: &str,
    ) -> Result<(), String> {
        let kept_dir = self.v.path.parent().unwrap().join(".holon").join("kept");
        let kept_before = kept_files(&kept_dir);
        let transition = match exit {
            Exit::Discard => holon_filesystem::writeback_net::DISCARD_FILE_EDIT,
            _ => holon_filesystem::writeback_net::KEEP_FILE_COPY,
        };
        self.fire_exit(i, transition).await?;
        if blocks(&self.v) != store {
            return Err(format!("{exit:?} changed the store: {:?}", blocks(&self.v)));
        }
        file_matches_store(&self.v).map_err(|e| format!("{exit:?}: {e}"))?;
        let kept: Vec<String> = kept_files(&kept_dir)
            .into_iter()
            .filter(|k| !kept_before.contains(k))
            .map(|k| std::fs::read_to_string(&k).map_err(|e| format!("read {k:?}: {e}")))
            .collect::<Result<_, _>>()?;
        match (exit, kept.as_slice()) {
            (Exit::Discard, []) => {}
            (Exit::Keep, [copy]) if copy == pasted => {}
            (exit, kept) => return Err(format!("{exit:?} kept {kept:?}")),
        }
        // The exit takes the unseen file edits with it, as the spec's
        // `discarded` and `kept` do; the ordinary file, never held, keeps them.
        if !std::mem::take(&mut self.unseen).is_empty() {
            self.diverged = true;
        }
        Ok(())
    }

    /// The user fires `transition`, a remedy of the hold; the hold is lifted.
    async fn fire_exit(&mut self, i: usize, transition: &str) -> Result<(), String> {
        let calls = self.v.disclosures.calls().len();
        self.controller
            .drive_writeback_net()
            .await
            .map_err(|e| format!("drive the net before the publish: {e:#}"))?;
        self.net
            .fire(
                transition,
                EntityUri::block(DOC_ID).as_str(),
                holon_net::exec::OccurrenceId::caller(&format!("{transition} {i}")),
            )
            .map_err(|e| format!("the {transition} remedy does not fire: {e}"))?;
        self.controller
            .drive_writeback_net()
            .await
            .map_err(|e| format!("drive the {transition}: {e:#}"))?;
        let cleared = format!(
            "cleared {} {}",
            self.v.path.display(),
            holon_conditions::ConditionKind::SHARE_FILE_HELD
        );
        let after = &self.v.disclosures.calls()[calls..];
        match after.contains(&cleared) && !after.iter().any(|c| c.contains(" failed")) {
            true => Ok(()),
            false => Err(format!("{transition} did not lift the hold: {after:?}")),
        }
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

/// The block of another page that step `i` pastes.
fn foreign_id(i: usize) -> EntityUri {
    EntityUri::block(&format!("20260908T0951{i:02}"))
}

/// The document's blocks in order, with the ids the store draws for id-less
/// headlines masked: they differ between two vaults.
fn blocks(v: &Vault) -> Vec<(String, String)> {
    doc_children(v)
        .into_iter()
        .map(|b| (masked(&b.id), b.content))
        .collect()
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
    let disk = std::fs::read_to_string(&v.path).map_err(|e| format!("read: {e}"))?;
    Ok(headline_chunks(&disk)
        .1
        .iter()
        .map(|chunk| {
            let id = chunk_id(chunk).map_or("no id".to_string(), |id| masked(&id));
            (id, chunk.lines().next().unwrap_or_default().to_string())
        })
        .collect())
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

/// Whether `step` is a user's save made on two files whose headlines differ:
/// two different edits, so the two stores are not compared after it.
fn saved_apart(step: &Step, runs: &[Run; 2]) -> Result<bool, String> {
    let saves = matches!(
        step,
        Step::Outside { .. }
            | Step::HolonRaced { .. }
            | Step::HolonCrashed {
                at: CrashAt::AfterExchangeOfASave | CrashAt::BeforeSwapBack,
                ..
            }
    );
    Ok(saves && headlines_on_disk(&runs[0].v)? != headlines_on_disk(&runs[1].v)?)
}

/// Once both runs have seen every outside edit: the two stores agree, or,
/// after a save on two different files, each store keeps its own file's
/// order.
fn compare(runs: &[Run; 2], apart: bool, i: usize, step: &Step) -> Result<(), String> {
    let [mount, ordinary] = runs;
    if !mount.unseen.is_empty() || !ordinary.unseen.is_empty() || mount.diverged {
        return Ok(());
    }
    if apart {
        return runs.iter().try_for_each(store_keeps_disk_order);
    }
    let (m, o) = (blocks(&mount.v), blocks(&ordinary.v));
    match m == o {
        true => Ok(()),
        false => Err(format!(
            "after step {i} {step:?}: the mount's store differs from the ordinary \
             file's.\n--- mount\n{m:?}\n--- ordinary file\n{o:?}"
        )),
    }
}

async fn run(case: &Case, trace: &Sink) -> Result<(), String> {
    let mut runs = [
        Run::start(
            case.kind,
            case.registered,
            case.start,
            true,
            Some(trace.clone()),
        )
        .await?,
        Run::start(case.kind, case.registered, case.start, false, None).await?,
    ];
    runs[0].observe();
    let mut apart = false;
    for (i, step) in case.steps.iter().enumerate() {
        apart |= saved_apart(step, &runs)?;
        // Both runs step before a failure ends the case, so a red names
        // whether the ordinary file fails too.
        let mut failed = Vec::new();
        for r in runs.iter_mut() {
            if let Err(e) = r.step(i, step).await {
                failed.push(format!("{}: after step {i} {step:?}: {e}", r.name()));
            }
            r.observe();
        }
        if !failed.is_empty() {
            return Err(failed.join("\n"));
        }
        for r in runs.iter_mut() {
            let disk = ids_on_disk(&r.v)?;
            r.owed.retain(|id| !disk.contains(id));
        }
        compare(&runs, apart, i, step)?;
    }
    for r in runs.iter_mut() {
        r.watch().await?;
        r.seen_all()
            .map_err(|e| format!("{}: after the final watcher event: {e}", r.name()))?;
        r.observe();
    }
    Ok(())
}

/// Runs `case`, then replays the mount run's trace against ShareFileBase.tla.
fn check(case: &Case) -> Result<(), String> {
    let trace = Sink::default();
    let ran = {
        let _capture = crate::share_file_base_trace::capture(trace.clone());
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime")
            .block_on(run(case, &trace))
    };
    ran.map_err(|e| format!("{case:?}: {e}"))?;
    let trace = trace.lock().unwrap();
    SpecModel::share_file_base()
        .conforms(&trace)
        .map_err(|e| format!("{case:?}: the mount run is no behaviour of the spec: {e}"))?;
    crate::share_file_base_trace::count(&trace);
    Ok(())
}

/// The spec value of a save a file system hook makes, in a mount run.
fn user_save(trace: &Option<Sink>, path: &Path) {
    if let Some(trace) = trace {
        trace
            .lock()
            .unwrap()
            .user_save(path.parent().expect("the vault root"), path);
    }
}

#[test]
fn a_registered_mount_file_takes_edits_after_boot() {
    let failed: Vec<String> = static_cases()
        .iter()
        .filter_map(|c| check(c).err())
        .collect();
    assert!(
        failed.is_empty(),
        "static cases failed:\n{}",
        failed.join("\n")
    );
    proptest!(ProptestConfig::with_cases(16), |(case in any_case())| {
        check(&case).map_err(TestCaseError::fail)?;
    });
    // Disabled in the trace cfg: Compare and Rename are the compare-then-rename
    // write, which `WriteDesign = "swap"` turns off; Done is the stutter step
    // no run emits.
    let not_traced = ["Compare", "Rename", "Done"];
    let counts = crate::share_file_base_trace::ACTION_COUNTS.lock().unwrap();
    let table: Vec<(String, u64)> = SpecModel::share_file_base()
        .actions()
        .into_iter()
        .map(|a| {
            let n = counts.get(&a).copied().unwrap_or(0);
            (a, n)
        })
        .collect();
    println!("ACTION_COUNTS {table:?}");
    let unreached: Vec<&String> = table
        .iter()
        .filter(|(a, n)| *n == 0 && !not_traced.contains(&a.as_str()))
        .map(|(a, _)| a)
        .collect();
    assert!(
        unreached.is_empty(),
        "spec actions no replayed trace took: {unreached:?}"
    );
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
                    None,
                )
            };
            let mut runs = [start(true).await?, start(false).await?];
            let apart = saved_apart(&step, &runs)?;
            assert!(!apart, "the two files differ before the save");
            for r in runs.iter_mut() {
                r.step(0, &step).await?;
            }
            compare(&runs, apart, 0, &step)?;
            let doc = EntityUri::block(DOC_ID);
            runs[0]
                .v
                .children
                .lock()
                .unwrap()
                .get_mut(&doc)
                .expect("the page has children")
                .reverse();
            match compare(&runs, apart, 0, &step) {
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
                    holon_net::exec::OccurrenceId::caller(&format!("{exit:?}")),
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
/// `kind`: a real file there is read as the save a crashed exchange left; any
/// other entry refuses the exit, naming the slot and the step that resolves
/// it. No kept copy holds a text read through the slot, and no file but
/// Holon's own changes.
#[cfg(unix)]
async fn a_hold_exit_reads_only_its_own_slot(
    kind: crate::state_folder_support::Kind,
    exit: HoldExit,
) -> Result<(), String> {
    use crate::state_folder_support::Entry;
    use crate::state_folder_support::Ground;
    use crate::state_folder_support::Kind;
    const LEFT: &str = "* the save a crashed exchange left\n";
    let v = vault();
    std::fs::write(&v.path, shared_page_file()).map_err(|e| format!("write: {e}"))?;
    let mount = PageMount::new(MountKind::PageShare);
    let mut controller = v.restart().with_mount_registry(mount.clone());
    boot_scan(&mut controller, &v).await?;
    v.rows.lock().unwrap().clear();
    let root = v.path.parent().expect("the vault root");
    let bases = root.join(".holon").join("bases");
    if bases.exists() {
        std::fs::remove_dir_all(&bases).map_err(|e| format!("remove bases: {e}"))?;
    }
    mount.registered.store(true, Ordering::SeqCst);
    edit_outside(&v.path, 0, &OutsideEdit::Content { pick: 0 })?;
    let net = holon_net_shell::Shell::new(holon_filesystem::writeback_net::net())
        .map_err(|e| format!("the write-back net loads: {e}"))?;
    let mut controller = v
        .restart()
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
    let outside = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
    let ground = Ground::lay(root, &outside.path().join("outside"));
    let slot = holon_filesystem::fs_port::swap_temp_path(&v.path).map_err(|e| format!("{e}"))?;
    ground.plant(&slot, kind, false, LEFT);
    let not_own = [
        ground.outside.join("notes.txt"),
        ground.vault.join("inner/keep.txt"),
    ]
    .map(|p| std::fs::read_to_string(p).expect("a planted target"));
    let holon = ground.state();
    let own = |path: &Path, _: &Entry| {
        path.starts_with(&holon) || *path == v.path || (kind == Kind::Real && *path == slot)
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
        holon_net::exec::OccurrenceId::caller(&format!("{exit:?}")),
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
    if let Some(copy) = kept.iter().find(|k| not_own.iter().any(|t| k.contains(t))) {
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
    if kind.is_real_or_absent() {
        if !after.contains(&cleared) {
            return Err(format!("the exit did not lift the hold: {after:?}"));
        }
        if kind == Kind::Real && exit == HoldExit::KeepCopy && !kept.iter().any(|k| k == LEFT) {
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
    const EXITS: [HoldExit; 2] = [HoldExit::KeepCopy, HoldExit::DiscardFileEdit];
    crate::state_folder_support::check_each_of(
        &FILE_KINDS,
        &["slot"],
        EXITS
            .into_iter()
            .flat_map(|exit| FILE_KINDS.map(|kind| (kind, exit)))
            .collect(),
        (
            crate::state_folder_support::any_file_kind(),
            proptest::sample::select(EXITS.to_vec()),
        ),
        16,
        |&(kind, _): &(Kind, HoldExit)| vec![("slot", kind)],
        |(kind, exit)| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime")
                .block_on(a_hold_exit_reads_only_its_own_slot(kind, exit))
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
                diverged: false,
                owed: HashSet::new(),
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
/// write nor the base. The boot of an ordinary file takes the base per block
///: Holon's own landed or unlanded change is never read in over
/// the peer's; a block the user edited after Holon changed it is read in, and
/// a visible condition names the file and the block. A mount holds.
async fn ambiguous_boot(case: &OpenIntent, is_mount: bool) -> Result<(), String> {
    let mut r = Run::start(
        MountKind::PageShare,
        Registered::BeforeBoot,
        Start::FileOnDisk,
        is_mount,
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
    let calls = r.v.disclosures.calls().len();
    let restarted = r.restart(false).await;
    let content = |want: &EntityUri| {
        doc_children(&r.v)
            .into_iter()
            .find(|b| b.id == *want)
            .map(|b| b.content)
    };
    if is_mount {
        let refused = format!("held {}", r.v.path.display());
        return match r.v.disclosures.calls()[calls..]
            .iter()
            .any(|c| c.starts_with(&refused))
        {
            true => Ok(()),
            false => Err(format!(
                "the mount took no hold: {restarted:?} {:?}",
                r.v.disclosures.calls()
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
/// deletes the block in the file. The deletion is of the
/// text that the file had: the changed text stays in exactly one copy, which a
/// notice names. Without a change the block goes and no copy is made.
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
    if run.v.store.lock().unwrap().contains_key(&id) {
        return Err(format!("{id} is still stored"));
    }
    let root = run.v.path.parent().expect("the vault root");
    let copies: Vec<PathBuf> = std::fs::read_dir(root)
        .expect("read the vault")
        .map(|entry| entry.expect("an entry").path())
        .filter(|path| holon_core::conflict_copy::is_conflict_copy(path))
        .collect();
    let mut notices = run.v.disclosures.calls().split_off(calls);
    // Each read of a file that succeeds is reported too.
    notices.retain(|notice| !notice.starts_with("recovered "));
    match (changed, copies.as_slice()) {
        (false, []) if notices.is_empty() => Ok(()),
        (true, [copy])
            if std::fs::read_to_string(copy)
                .expect("read the copy")
                .contains(CHANGE)
                && notices.len() == 1
                && notices[0].contains(&copy.display().to_string()) =>
        {
            Ok(())
        }
        _ => Err(format!("copies {copies:?}, notices {notices:?}")),
    }
}
