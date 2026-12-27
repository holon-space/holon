//! While Holon refuses a saved file, no step of Holon changes its bytes and
//! the notice stays. After the user corrects the file, the store and the file
//! hold the text of both sides.
//!
//! @pbt kind stateful
//! @pbt covers refused-file-keeps-its-text — a file the adapter refuses is
//! neither written nor called clean until it is read or gone, whatever is
//! edited in Holon and over restarts
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone has no step
//! that saves a file the adapter refuses

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use holon_api::Value;
use holon_filesystem::FileSystem as _;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

const PAGE: &str = "My notes.org";
const NESTED: &str = "Folder/My notes.org";
const RENAMED: &str = "My  notes.org";
const OTHER: &str = "Other notes.org";
const PAGE_ID: &str = "own-notes";
const OTHER_ID: &str = "other-notes";
const NOTES: usize = 4;

fn note_id(note: usize) -> String {
    format!("own-note-{note}")
}

fn page(titles: &[(String, String)]) -> String {
    titles
        .iter()
        .fold(format!("#+ID: {PAGE_ID}\n"), |text, (id, title)| {
            format!("{text}* {title}\n:PROPERTIES:\n:ID: {id}\n:END:\n")
        })
}

fn first_notes() -> Vec<(String, String)> {
    (0..NOTES)
        .map(|n| (note_id(n), format!("Note {n}")))
        .collect()
}

const GUEST: &str = "* Guest\n:PROPERTIES:\n:ID: guest\n:END:\n";

/// The user's line as Holon renders it.
const FILE_LINE: &str = "* File line\n:PROPERTIES:\n:ID: file-line\n:END:\n";

/// The other page's file after the user took the note out of it.
fn without_guest() -> String {
    format!("#+ID: {OTHER_ID}\n* Host\n:PROPERTIES:\n:ID: host\n:END:\n")
}

fn other_page() -> String {
    format!("#+ID: {OTHER_ID}\n{GUEST}")
}

#[derive(Debug, Clone, Copy)]
enum Refusal {
    PriorityTwice,
    DrawerTaskState,
    WidgetOnlyValue,
    TwoPageIds,
}

impl Refusal {
    fn apply(self, good: &str) -> String {
        let headline = |cookie: &str, drawer: &str| {
            format!("{good}* {cookie}File line\n:PROPERTIES:\n{drawer}\n:END:\n")
        };
        match self {
            Self::PriorityTwice => headline("[#A] ", ":priority: B"),
            Self::DrawerTaskState => headline("", ":task_state: TODO"),
            Self::WidgetOnlyValue => headline("", ":WIDGET_ONLY: perhaps"),
            Self::TwoPageIds => {
                format!(":PROPERTIES:\n:ID: somebody-else\n:END:\n{good}* File line\n")
            }
        }
    }
}

#[derive(Debug, Clone)]
enum Step {
    Retitle(usize),
    NewBlock,
    Delete(usize),
    MoveOut(usize),
    MoveIn,
    DeleteGuest,
    RenamePage,
    /// Only a page in a folder has a parent page.
    RenameParent,
    Rest,
    Restart,
}

/// What the user does with the refused file at the end.
#[derive(Debug, Clone, Copy)]
enum End {
    Correct,
    /// The corrected file is byte-equal to its own render, so its ingest owes
    /// no write.
    CorrectAsRendered,
    /// The correction also changes the title of note 0.
    CorrectAndRetitle(ByHand),
    /// Holon gets no event of the correction, and reads the file because the
    /// other page's note that this file holds a copy of changes.
    CorrectUnseen {
        as_rendered: bool,
        change: OfTheNote,
    },
    PutBack,
    Remove,
    Wait,
}

/// The title of note 0 in the corrected file. Holon's retitle writes into
/// both words of "Note 0".
#[derive(Debug, Clone, Copy)]
enum ByHand {
    /// Writes into a word that Holon's retitle wrote into too.
    Appended,
    /// Only deletes, so no word holds both edits.
    Cut,
}

impl ByHand {
    fn title(self) -> &'static str {
        match self {
            ByHand::Appended => "Note 0 by hand",
            ByHand::Cut => "Note",
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum OfTheNote {
    MoveToThePage,
    Delete,
    DeleteFromItsFile,
    /// The file that lost the note is the first that the next start reads.
    DeleteFromItsFileWhileClosed,
}

/// What happens to a note that was moved out of the page and that the
/// corrected file still holds.
#[derive(Debug, Clone, Copy)]
enum Then {
    EditInHolon,
    EditTheCopy,
    Restart,
}

#[derive(Debug, Clone)]
struct Case {
    loro: bool,
    /// The page is the child of another page, its file in that page's folder.
    in_folder: bool,
    /// Holon wrote the file once before the user saved the refused text.
    written_before: bool,
    /// The page's file also holds a copy of the other page's note.
    holds_guest: bool,
    /// The user renames the file on the disk, saves the refused text into it
    /// and edits a note in Holon, with no wait between.
    renamed_on_disk: bool,
    refusal: Refusal,
    /// Holon has read and refused the file before the first step.
    noticed: bool,
    steps: Vec<Step>,
    end: End,
    then: Then,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        3 => (0..NOTES).prop_map(Step::Retitle),
        1 => Just(Step::NewBlock),
        1 => (0..NOTES).prop_map(Step::Delete),
        1 => (0..NOTES).prop_map(Step::MoveOut),
        1 => Just(Step::MoveIn),
        1 => Just(Step::RenamePage),
        1 => Just(Step::RenameParent),
        3 => Just(Step::Rest),
        1 => Just(Step::Restart),
    ]
}

fn case(loro: bool) -> impl Strategy<Value = Case> {
    (
        any::<(bool, bool)>(),
        prop_oneof![
            Just(Refusal::PriorityTwice),
            Just(Refusal::DrawerTaskState),
            Just(Refusal::WidgetOnlyValue),
            Just(Refusal::TwoPageIds),
        ],
        any::<bool>(),
        prop::collection::vec(step(), 0..6),
        prop_oneof![
            1 => Just(End::Correct),
            1 => Just(End::CorrectAsRendered),
            1 => prop_oneof![Just(ByHand::Appended), Just(ByHand::Cut)]
                .prop_map(End::CorrectAndRetitle),
            2 => (any::<bool>(), prop_oneof![
                Just(OfTheNote::MoveToThePage),
                Just(OfTheNote::Delete),
                Just(OfTheNote::DeleteFromItsFile),
                Just(OfTheNote::DeleteFromItsFileWhileClosed),
            ])
                .prop_map(|(as_rendered, change)| End::CorrectUnseen { as_rendered, change }),
            1 => Just(End::PutBack),
            1 => Just(End::Remove),
            1 => Just(End::Wait),
        ],
        prop_oneof![
            Just(Then::EditInHolon),
            Just(Then::EditTheCopy),
            Just(Then::Restart),
        ],
    )
        .prop_map(
            move |((in_folder, written_before), refusal, noticed, mut steps, end, then)| {
                // Only this end needs the copy, and only while the note is the
                // other page's and the session that loses the event runs on.
                let holds_guest = matches!(end, End::CorrectUnseen { .. });
                if holds_guest {
                    steps.retain(|step| {
                        matches!(
                            step,
                            Step::Retitle(_) | Step::NewBlock | Step::Delete(_) | Step::Rest
                        )
                    });
                }
                Case {
                    loro,
                    in_folder,
                    written_before,
                    holds_guest,
                    renamed_on_disk: false,
                    refusal,
                    noticed: noticed || holds_guest,
                    steps,
                    end,
                    then,
                }
            },
        )
}

fn fixed_cases(loro: bool) -> Vec<Case> {
    let case = |refusal, noticed, steps, end| Case {
        loro,
        in_folder: false,
        written_before: false,
        holds_guest: false,
        renamed_on_disk: false,
        refusal,
        noticed,
        steps,
        end,
        then: Then::EditInHolon,
    };
    let with_guest = |steps, end| Case {
        holds_guest: true,
        ..case(Refusal::PriorityTwice, true, steps, end)
    };
    let unseen = |steps, as_rendered, change| {
        with_guest(
            steps,
            End::CorrectUnseen {
                as_rendered,
                change,
            },
        )
    };
    let renamed = |steps, end| case(Refusal::PriorityTwice, true, steps, end);
    let moved_out = |then| Case {
        then,
        ..case(
            Refusal::PriorityTwice,
            true,
            vec![Step::MoveOut(2)],
            End::Correct,
        )
    };
    vec![
        unseen(vec![], false, OfTheNote::MoveToThePage),
        unseen(vec![Step::Retitle(0)], false, OfTheNote::MoveToThePage),
        unseen(vec![], false, OfTheNote::Delete),
        unseen(vec![Step::Retitle(0)], false, OfTheNote::Delete),
        unseen(vec![], true, OfTheNote::Delete),
        unseen(vec![], true, OfTheNote::DeleteFromItsFile),
        unseen(vec![], true, OfTheNote::DeleteFromItsFileWhileClosed),
        with_guest(vec![Step::MoveIn], End::Correct),
        with_guest(vec![Step::DeleteGuest], End::Correct),
        Case {
            renamed_on_disk: true,
            ..case(Refusal::PriorityTwice, false, vec![], End::Correct)
        },
        renamed(vec![Step::RenamePage], End::Wait),
        renamed(vec![Step::RenamePage], End::Correct),
        renamed(vec![Step::RenamePage], End::PutBack),
        renamed(
            vec![Step::RenamePage, Step::Rest, Step::Retitle(0)],
            End::CorrectAsRendered,
        ),
        renamed(vec![Step::RenamePage, Step::Restart], End::Correct),
        renamed(vec![Step::Restart, Step::RenamePage], End::Correct),
        Case {
            written_before: true,
            ..renamed(
                vec![Step::Restart, Step::RenamePage, Step::Retitle(0)],
                End::Correct,
            )
        },
        Case {
            in_folder: true,
            ..renamed(vec![Step::RenameParent, Step::Retitle(0)], End::Correct)
        },
        Case {
            in_folder: true,
            ..renamed(
                vec![Step::Restart, Step::RenameParent, Step::Retitle(0)],
                End::Correct,
            )
        },
        case(
            Refusal::TwoPageIds,
            false,
            vec![Step::RenamePage, Step::Restart],
            End::Correct,
        ),
        Case {
            in_folder: true,
            ..case(
                Refusal::TwoPageIds,
                true,
                vec![Step::Restart, Step::RenameParent],
                End::Correct,
            )
        },
        case(
            Refusal::TwoPageIds,
            true,
            vec![Step::RenamePage, Step::Rest],
            End::Correct,
        ),
        case(
            Refusal::TwoPageIds,
            true,
            vec![Step::Retitle(0), Step::Restart],
            End::PutBack,
        ),
        // The correction changes another note than Holon did, then the same:
        // in one word, and in none.
        case(
            Refusal::TwoPageIds,
            true,
            vec![Step::Retitle(1), Step::Restart],
            End::CorrectAndRetitle(ByHand::Appended),
        ),
        case(
            Refusal::TwoPageIds,
            true,
            vec![Step::Retitle(0), Step::Restart],
            End::CorrectAndRetitle(ByHand::Appended),
        ),
        case(
            Refusal::TwoPageIds,
            true,
            vec![Step::Retitle(0), Step::Restart],
            End::CorrectAndRetitle(ByHand::Cut),
        ),
        // The correction changes a note that Holon deleted.
        case(
            Refusal::TwoPageIds,
            true,
            vec![Step::Delete(0)],
            End::CorrectAndRetitle(ByHand::Appended),
        ),
        moved_out(Then::EditTheCopy),
        moved_out(Then::Restart),
        case(
            Refusal::PriorityTwice,
            true,
            vec![Step::Retitle(0)],
            End::Wait,
        ),
        case(Refusal::PriorityTwice, true, vec![], End::Wait),
        case(Refusal::PriorityTwice, true, vec![], End::Correct),
        case(Refusal::PriorityTwice, true, vec![], End::CorrectAsRendered),
        case(Refusal::PriorityTwice, true, vec![], End::PutBack),
        case(
            Refusal::PriorityTwice,
            true,
            vec![Step::Restart],
            End::CorrectAsRendered,
        ),
        case(
            Refusal::PriorityTwice,
            true,
            vec![Step::Restart],
            End::PutBack,
        ),
        case(
            Refusal::PriorityTwice,
            false,
            vec![Step::Retitle(0)],
            End::Correct,
        ),
        case(
            Refusal::DrawerTaskState,
            true,
            vec![Step::Retitle(0), Step::Rest, Step::Retitle(1)],
            End::PutBack,
        ),
        case(
            Refusal::WidgetOnlyValue,
            true,
            vec![
                Step::Retitle(0),
                Step::Restart,
                Step::Delete(1),
                Step::Rest,
                Step::NewBlock,
            ],
            End::Correct,
        ),
        case(
            Refusal::TwoPageIds,
            true,
            vec![Step::MoveOut(2), Step::Rest, Step::MoveIn],
            End::CorrectAndRetitle(ByHand::Appended),
        ),
        case(
            Refusal::PriorityTwice,
            true,
            vec![Step::Retitle(0), Step::Rest],
            End::Remove,
        ),
        case(
            Refusal::PriorityTwice,
            true,
            vec![Step::Retitle(0), Step::Restart],
            End::Correct,
        ),
        case(
            Refusal::PriorityTwice,
            true,
            vec![Step::Retitle(0), Step::Restart, Step::Retitle(1)],
            End::CorrectAsRendered,
        ),
        case(
            Refusal::PriorityTwice,
            true,
            vec![Step::Delete(1)],
            End::Correct,
        ),
        case(
            Refusal::PriorityTwice,
            true,
            vec![Step::Delete(1), Step::Restart],
            End::Correct,
        ),
        case(
            Refusal::PriorityTwice,
            true,
            vec![Step::Restart, Step::Delete(1)],
            End::Correct,
        ),
        case(
            Refusal::PriorityTwice,
            true,
            vec![Step::MoveOut(2)],
            End::Correct,
        ),
        case(
            Refusal::PriorityTwice,
            true,
            vec![Step::MoveOut(0)],
            End::CorrectAndRetitle(ByHand::Appended),
        ),
    ]
}

/// How often a case ended in a state that the checks permit and that is not
/// the wanted one.
static COPIES: AtomicUsize = AtomicUsize::new(0);
static DELETED_NOTES_BACK: AtomicUsize = AtomicUsize::new(0);
static DELETES_THAT_STOOD: AtomicUsize = AtomicUsize::new(0);
static PAGES_LEFT: AtomicUsize = AtomicUsize::new(0);
static SECOND_FILES: AtomicUsize = AtomicUsize::new(0);

struct Run {
    env: TestEnvironment,
    loro: bool,
    /// The page's file, as the user knows it when the refused text is saved.
    file: String,
    /// The page's name in Holon, once the user changed it.
    name: Option<String>,
    /// The titles the notes have in the user's corrected file.
    saved: BTreeMap<String, String>,
    deleted: Vec<String>,
    restarted: bool,
    /// Holon gave the page's file another path, which waits for the refusal.
    renamed: bool,
    /// Block id to title, of the blocks the store holds on the page.
    store: BTreeMap<String, String>,
    /// The notes moved to the other page, with their titles.
    moved_out: BTreeMap<String, String>,
    bad: String,
    minted: usize,
    /// The refused file holds the only copy of the other page's note.
    guest_waits: bool,
    /// The conflict copies of the page that a case made.
    page_copies: usize,
    /// The last file change the running session did not see: its watermark
    /// starts at zero.
    booted_at: u64,
}

impl Run {
    fn new(env: TestEnvironment, loro: bool, file: &'static str) -> Self {
        Self {
            env,
            loro,
            file: file.to_string(),
            name: None,
            saved: BTreeMap::new(),
            deleted: Vec::new(),
            restarted: false,
            renamed: false,
            store: BTreeMap::new(),
            moved_out: BTreeMap::new(),
            bad: String::new(),
            minted: 0,
            guest_waits: false,
            booted_at: 0,
            page_copies: 0,
        }
    }

    /// The one file that holds the page: its path in the vault and its text.
    /// A conflict copy carries the page's id too, and is not the page's file.
    async fn page_file(&self) -> (String, String) {
        let (copies, mut files): (Vec<_>, Vec<_>) = self
            .files()
            .await
            .into_iter()
            .filter(|(_, text)| text.contains(&format!("#+ID: {PAGE_ID}\n")))
            .partition(|(name, _)| holon_core::conflict_copy::is_conflict_copy(name.as_ref()));
        assert_eq!(
            copies.len(),
            self.page_copies,
            "the conflict copies of the page: {copies:#?}"
        );
        assert_eq!(files.len(), 1, "the files of the page: {files:#?}");
        files.remove(0)
    }

    async fn files(&self) -> Vec<(String, String)> {
        let root = self.env.org_root();
        let mut files = Vec::new();
        for path in self
            .env
            .org_fs
            .scan_directory(root)
            .await
            .expect("list the vault")
            .files
        {
            if path.extension().is_some_and(|ext| ext == "org") {
                let name = path.strip_prefix(root).expect("a file of the vault");
                let text = self.env.org_fs.read_to_string(&path).await;
                files.push((name.display().to_string(), text.expect("read a file")));
            }
        }
        files
    }

    async fn store_titles(&self, page_id: &str) -> Vec<String> {
        let mut titles: Vec<String> = self
            .env
            .query_sql(&format!(
                "SELECT content FROM block_raw WHERE parent_id='block:{page_id}'"
            ))
            .await
            .expect("read the page's blocks")
            .iter()
            .map(|row| {
                row.get("content")
                    .and_then(|v| v.as_string())
                    .expect("a block has content")
                    .to_string()
            })
            .collect();
        titles.sort();
        titles
    }

    /// The refused files of the vault, by the notices the user sees.
    fn refused(&self) -> Vec<String> {
        super::kept_copies::refused_files(&self.env)
            .iter()
            .map(|f| f.path.to_string())
            .collect()
    }

    /// The refused file holds what the user saved and is the one file of the
    /// page.
    async fn check_untouched(&self, at: &str) -> Result<(), TestCaseError> {
        let (file, text) = self.page_file().await;
        prop_assert_eq!(&file, &self.file, "{}: the refused file moved", at);
        prop_assert_eq!(&text, &self.bad, "{}: the refused file changed", at);
        Ok(())
    }

    /// After a restart, Holon does not know which page a refused file with two
    /// page ids holds, and writes a renamed page to a second file. True when
    /// it did: the user's file keeps its text and its notice all the same.
    async fn has_second_file(&self) -> Result<bool, TestCaseError> {
        self.rest().await;
        let mut files = self.files().await;
        files.retain(|(_, text)| text.contains(&format!("#+ID: {PAGE_ID}\n")));
        if files.len() == 1 {
            return Ok(false);
        }
        SECOND_FILES.fetch_add(1, Ordering::Relaxed);
        prop_assert_eq!(files.len(), 2, "the files of the page: {:#?}", files);
        prop_assert!(
            files.contains(&(self.file.clone(), self.bad.clone())),
            "the refused file changed: {:#?}",
            files
        );
        prop_assert_eq!(
            self.refused(),
            vec![self.env.org_file_path(&self.file).display().to_string()],
            "the notice beside a second file"
        );
        Ok(true)
    }

    async fn title_of(&self, id: &str) -> String {
        let rows = self
            .env
            .query_sql(&format!(
                "SELECT content FROM block_raw WHERE id='block:{id}'"
            ))
            .await
            .expect("read a block");
        rows[0]
            .get("content")
            .and_then(|v| v.as_string())
            .expect("a block has content")
            .to_string()
    }

    async fn rest(&self) {
        let seq = self.env.org_fs.last_change_seq();
        if seq > self.booted_at {
            self.env
                .wait_for_org_change_processed(seq, std::time::Duration::from_secs(10))
                .await;
        }
        self.env.settle().await;
    }

    fn mint(&mut self) -> String {
        self.minted += 1;
        format!("Edit {} in Holon", self.minted)
    }

    async fn relocate(&self, id: &str, parent: &str) {
        self.env
            .execute_operation(
                "block",
                "move_block",
                HashMap::from([
                    ("id".to_string(), Value::String(format!("block:{id}"))),
                    (
                        "parent_id".to_string(),
                        Value::String(format!("block:{parent}")),
                    ),
                ]),
            )
            .await
            .unwrap_or_else(|e| panic!("move {id} under {parent}: {e:#}"));
    }

    async fn apply(&mut self, step: &Step) -> Result<(), TestCaseError> {
        match step {
            Step::Retitle(note) => {
                let id = note_id(*note);
                if self.store.contains_key(&id) {
                    let title = self.mint();
                    self.env
                        .update_block_content(&id, &title)
                        .await
                        .expect("retitle a note");
                    self.store.insert(id, title);
                }
            }
            Step::NewBlock => {
                let title = self.mint();
                let id = format!("minted-{}", self.minted);
                self.env
                    .create_block(&format!("block:{id}"), &format!("block:{PAGE_ID}"), &title)
                    .await
                    .expect("create a block");
                self.store.insert(id, title);
            }
            Step::Delete(note) => {
                let id = note_id(*note);
                if self.store.remove(&id).is_some() {
                    self.env.delete_block(&id).await.expect("delete a note");
                    self.deleted.push(id);
                }
            }
            Step::MoveOut(note) => {
                let id = note_id(*note);
                if let Some(title) = self.store.remove(&id) {
                    self.relocate(&id, OTHER_ID).await;
                    self.moved_out.insert(id, title);
                }
            }
            Step::MoveIn => {
                if !self.store.contains_key("guest") {
                    self.relocate("guest", PAGE_ID).await;
                    self.guest_is_on_the_page();
                }
            }
            Step::DeleteGuest => {
                self.env
                    .delete_block("guest")
                    .await
                    .expect("delete the other page's note");
                // The page's file holds the last copy, and brings the note
                // back once it reads again.
                self.moved_out.remove("guest");
                self.guest_waits = true;
            }
            Step::RenamePage => {
                // A rename waits for a refusal, and Holon has none before it
                // has read the file.
                self.rest().await;
                let name = format!("Page {}", self.mint());
                self.env
                    .update_block_content(PAGE_ID, &name)
                    .await
                    .expect("rename the page");
                self.name = Some(name);
                self.renamed = true;
            }
            Step::RenameParent => {
                if self.file.contains('/') {
                    self.rest().await;
                    let name = format!("Folder {}", self.mint());
                    self.env
                        .update_block_content("folder-notes", &name)
                        .await
                        .expect("rename the parent page");
                    self.renamed = true;
                    self.goes_with_its_folder(&name).await?;
                }
            }
            Step::Rest => self.rest().await,
            Step::Restart => {
                self.stop().await?;
                self.check_untouched("after the stop").await?;
                self.boot().await;
                self.restarted = true;
            }
        }
        Ok(())
    }

    /// The refused file moves with the folder of its renamed parent page.
    async fn goes_with_its_folder(&mut self, folder: &str) -> Result<(), TestCaseError> {
        self.file = format!("{folder}/My notes.org");
        let moved = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            // Only the names: a listed file can move before a read.
            let root = self.env.org_root();
            let at = root.join(&self.file);
            loop {
                let listed = self.env.org_fs.scan_directory(root).await;
                if listed.expect("list the vault").files.contains(&at) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await;
        prop_assert!(
            moved.is_ok(),
            "the refused file is not at {:?}: {:#?}",
            self.file,
            self.files().await
        );
        Ok(())
    }

    fn guest_is_on_the_page(&mut self) {
        self.moved_out.remove("guest");
        self.store.insert("guest".into(), "Guest".into());
    }

    async fn boot(&mut self) {
        self.env.start_app(true).await.expect("boot the app again");
        self.env.settle().await;
        self.booted_at = self.env.org_fs.last_change_seq();
    }

    async fn stop(&mut self) -> Result<(), TestCaseError> {
        // A stop that waited for a write until its time was over is an error.
        let stopped = self.env.stop_app().await;
        prop_assert!(stopped.is_ok(), "the stop failed: {stopped:?}");
        Ok(())
    }

    async fn save(&self, text: &str) {
        self.save_to(&self.file, text).await;
    }

    async fn save_to(&self, file: &str, text: &str) {
        self.env
            .write_org_file(file, text)
            .await
            .expect("save the page");
    }

    /// The file and the store hold the model's titles plus `added`, now, after
    /// one more edit in Holon, and after `then`.
    async fn check_converged(&mut self, added: &[&str], then: Then) -> Result<(), TestCaseError> {
        let copies = self.check_titles(added).await?;
        self.apply(&Step::NewBlock).await?;
        prop_assert_eq!(
            &self.check_titles(added).await?,
            &copies,
            "after a later edit"
        );
        let Some(id) = copies.keys().next().cloned() else {
            return Ok(());
        };
        let mut expected = copies.clone();
        match then {
            Then::EditInHolon => {
                let title = self.mint();
                self.env
                    .update_block_content(&id, &title)
                    .await
                    .expect("retitle the moved note");
                self.moved_out.insert(id, title);
            }
            Then::EditTheCopy => {
                let (file, text) = self.page_file().await;
                let edited = text.replacen(&format!("* {}\n", copies[&id]), "* By hand\n", 1);
                self.save_to(&file, &edited).await;
                expected.insert(id, "By hand".into());
            }
            Then::Restart => {
                self.stop().await?;
                self.boot().await;
            }
        }
        prop_assert_eq!(&self.check_titles(added).await?, &expected, "{:?}", then);
        Ok(())
    }

    /// Returns the moved-out notes that the page's file still holds, by id,
    /// with the title they have there.
    async fn check_titles(
        &mut self,
        added: &[&str],
    ) -> Result<BTreeMap<String, String>, TestCaseError> {
        self.rest().await;
        let in_store = self.store_titles(PAGE_ID).await;
        let mut expected: Vec<String> = self.store.values().cloned().collect();
        expected.extend(added.iter().map(|t| t.to_string()));
        // Without Loro, a delete that waits for a refused file does not
        // outlive a restart: the corrected file brings the note back.
        if !self.loro && self.restarted {
            for title in self.deleted.iter().map(|id| &self.saved[id]) {
                if in_store.contains(title) {
                    DELETED_NOTES_BACK.fetch_add(1, Ordering::Relaxed);
                    println!("the deleted note is back: {title}");
                    expected.push(title.clone());
                }
            }
        }
        expected.sort();
        prop_assert_eq!(&in_store, &expected, "the store");

        let (file, disk) = self.page_file().await;
        let mut copies = BTreeMap::new();
        let mut in_file = Vec::new();
        for headline in disk.split("\n* ").skip(1) {
            let title = headline.lines().next().expect("a headline").to_string();
            let moved = self
                .moved_out
                .keys()
                .find(|id| headline.contains(&format!("\n:ID: {id}\n")));
            match moved {
                // The corrected file still holds the note that Holon moved
                // away while the file was refused.
                Some(id) => {
                    COPIES.fetch_add(1, Ordering::Relaxed);
                    println!("copy of a moved-out note in {file}: {title}");
                    prop_assert!(
                        copies.insert(id.clone(), title).is_none(),
                        "two copies in one file:\n{}",
                        disk
                    );
                }
                None => in_file.push(title),
            }
        }
        in_file.sort();
        prop_assert_eq!(&in_file, &expected, "the file:\n{}", disk);

        let other = self.store_titles(OTHER_ID).await;
        for (id, title) in &self.moved_out {
            prop_assert!(other.contains(title), "{} left: {:?}", title, other);
            let mut holders: Vec<String> = self
                .files()
                .await
                .into_iter()
                .filter(|(_, text)| text.contains(&format!("\n:ID: {id}\n")))
                .map(|(name, _)| name)
                .collect();
            holders.sort();
            let mut permitted = vec![OTHER.to_string()];
            permitted.extend(copies.contains_key(id).then(|| file.clone()));
            permitted.sort();
            prop_assert_eq!(&holders, &permitted, "the files that hold {}", id);
        }
        prop_assert_eq!(
            !copies.is_empty(),
            self.in_two_files(),
            "the notice about a note in two files"
        );

        if let Some(name) = &self.name {
            prop_assert_eq!(&self.title_of(PAGE_ID).await, name, "the page's name");
            let stem = std::path::Path::new(&file).file_stem().expect("a name");
            prop_assert_eq!(stem.to_str(), Some(name.as_str()), "the file's name");
        }
        prop_assert!(
            self.refused().is_empty(),
            "a notice stays after a clean read: {:?}",
            self.refused()
        );
        Ok(copies)
    }

    /// Holon took the rename on the disk for a deleted page: the refused file
    /// is the only holder of the notes, and gives them back once corrected.
    async fn check_page_left(&self, good: &str) -> Result<(), TestCaseError> {
        PAGES_LEFT.fetch_add(1, Ordering::Relaxed);
        self.check_untouched("after the page left the store")
            .await?;
        prop_assert!(!self.refused().is_empty(), "no notice of the refused file");
        self.save(&format!("{good}* File line\n")).await;
        self.rest().await;
        let store = self.store_titles(PAGE_ID).await;
        let (_, disk) = self.page_file().await;
        for title in self.saved.values().map(String::as_str).chain(["File line"]) {
            prop_assert!(store.contains(&title.to_string()), "{title}: {store:?}");
            prop_assert!(disk.contains(&format!("* {title}\n")), "{title}:\n{disk}");
        }
        prop_assert!(self.refused().is_empty(), "the notice stays");
        Ok(())
    }

    fn notices(&self) -> String {
        format!(
            "{:?}",
            self.env
                .injector()
                .expect("a booted app has an injector")
                .resolve::<Arc<holon_conditions::ConditionBus>>()
                .current()
        )
    }

    /// `version` is in exactly one conflict copy, and a notice names it.
    async fn check_disclosed_once(&self, version: &str) -> Result<(), TestCaseError> {
        self.rest().await;
        let notices = self.notices();
        let copies: Vec<String> = self
            .files()
            .await
            .into_iter()
            .filter(|(name, text)| {
                holon_core::conflict_copy::is_conflict_copy(name.as_ref())
                    && text.contains(&format!("* {version}\n"))
            })
            .map(|(name, _)| name)
            .collect();
        let store = self.store_titles(PAGE_ID).await;
        let files = self.files().await;
        prop_assert!(
            matches!(copies.as_slice(), [copy] if notices.contains(copy.as_str())),
            "{version:?} must be in one conflict copy that a notice names; the copies \
             {copies:?}, the notices {notices}; the store {store:?}, the files {files:#?}"
        );
        Ok(())
    }

    /// Each version of a note is in the file of a page and on that page in the
    /// store, or in a conflict copy that a notice names.
    async fn check_versions(&self, versions: &[&String]) -> Result<(), TestCaseError> {
        let files = self.files().await;
        let notices = self.notices();
        for version in versions {
            let mut stores = Vec::new();
            let mut kept = false;
            for (name, text) in &files {
                if !text.contains(&format!("* {version}\n")) {
                    continue;
                }
                if holon_core::conflict_copy::is_conflict_copy(name.as_ref()) {
                    kept |= notices.contains(name.as_str());
                    continue;
                }
                let page = text
                    .lines()
                    .find_map(|line| line.strip_prefix("#+ID: "))
                    .expect("the file of a page names its page");
                let titles = self.store_titles(page).await;
                kept |= titles.contains(version);
                stores.push((page, titles));
            }
            let own = self.store_titles(PAGE_ID).await;
            prop_assert!(
                kept,
                "{version:?} is lost; the store holds {own:?}, and on the pages whose file has \
                 the line {stores:?}; the files {files:#?}, the notices {notices}"
            );
        }
        Ok(())
    }

    fn in_two_files(&self) -> bool {
        self.env
            .injector()
            .expect("a booted app has an injector")
            .resolve::<Arc<holon_conditions::ConditionBus>>()
            .current()
            .iter()
            .any(|c| {
                matches!(
                    c.reason,
                    holon_conditions::ConditionKind::BlockInTwoFiles { .. }
                )
            })
    }
}

/// `title` holds the words that each side added, in the order of that side, and
/// beside them only words that neither side took out.
fn holds_both_edits(title: &str, base: &str, by_hand: &str, in_holon: &str) -> bool {
    let words = |text: &str| -> Vec<String> { text.split(' ').map(str::to_string).collect() };
    let (title, base) = (words(title), words(base));
    let (by_hand, in_holon) = (words(by_hand), words(in_holon));
    let holds_added = |side: &[String]| {
        let mut rest = title.iter();
        side.iter()
            .filter(|word| !base.contains(word))
            .all(|word| rest.any(|w| w == word))
    };
    holds_added(&by_hand)
        && holds_added(&in_holon)
        && title.iter().all(|word| {
            let (hand, holon) = (by_hand.contains(word), in_holon.contains(word));
            if base.contains(word) {
                hand && holon
            } else {
                hand || holon
            }
        })
}

fn runtime() -> Arc<tokio::runtime::Runtime> {
    Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build a runtime"),
    )
}

/// `edited` counts the cases where an edit changed the store while the file
/// was refused.
fn check(case: &Case, edited: &AtomicUsize) -> Result<(), TestCaseError> {
    let rt = runtime();
    rt.clone().block_on(async {
        let mut notes = first_notes();
        let file = if case.in_folder { NESTED } else { PAGE };
        let mut builder = TestEnvironmentBuilder::new()
            .with_org_file(file, page(&notes))
            .with_org_file(OTHER, other_page());
        if case.in_folder {
            builder = builder.with_org_file("Folder.org", "#+ID: folder-notes\n* Folder line\n");
        }
        if !case.loro {
            builder = builder.without_loro();
        }
        let env = builder.build(rt.clone()).await.expect("boot the vault");
        let mut run = Run::new(env, case.loro, file);
        run.rest().await;
        if case.written_before {
            notes[3].1 = "Written by Holon".into();
            run.env
                .update_block_content(&notes[3].0, &notes[3].1)
                .await
                .expect("retitle a note");
            run.rest().await;
        }
        let mut good = page(&notes);
        if case.holds_guest {
            good.push_str(GUEST);
            run.save(&good).await;
            run.rest().await;
            run.moved_out.insert("guest".into(), "Guest".into());
        }
        prop_assert_eq!(
            run.page_file().await,
            (file.to_string(), good.clone()),
            "premise: the page is stable"
        );
        run.store = notes.iter().cloned().collect();
        run.saved = run.store.clone();
        run.bad = case.refusal.apply(&good);

        if case.renamed_on_disk {
            run.env
                .org_fs
                .rename_file(
                    &run.env.org_file_path(PAGE),
                    &run.env.org_file_path(RENAMED),
                )
                .expect("rename the page's file");
            run.file = RENAMED.to_string();
            run.save(&run.bad).await;
            let title = run.mint();
            let edit = run.env.update_block_content(&notes[0].0, &title).await;
            run.rest().await;
            if run.store_titles(PAGE_ID).await.is_empty() {
                return run.check_page_left(&good).await;
            }
            edit.expect("retitle a note");
            run.store.insert(notes[0].0.clone(), title);
        } else {
            run.save(&run.bad).await;
        }
        if case.noticed {
            run.rest().await;
            prop_assert!(!run.refused().is_empty(), "premise: the file is refused");
        }
        let titles_before = run.store_titles(PAGE_ID).await;
        for step in case.steps.iter().chain([&Step::Rest]) {
            run.apply(step).await?;
            if matches!(case.refusal, Refusal::TwoPageIds)
                && run.restarted
                && run.renamed
                && run.has_second_file().await?
            {
                return Ok(());
            }
            run.check_untouched(&format!("after {step:?}")).await?;
        }
        prop_assert_eq!(
            run.refused(),
            vec![run.env.org_file_path(&run.file).display().to_string()],
            "the notice while the file waits"
        );
        let mut expected: Vec<String> = run.store.values().cloned().collect();
        expected.sort();
        let titles = run.store_titles(PAGE_ID).await;
        prop_assert_eq!(&titles, &expected, "the store while the file waits");
        if titles != titles_before {
            edited.fetch_add(1, Ordering::Relaxed);
        }

        match case.end {
            End::Wait => {
                run.stop().await?;
                run.check_untouched("after the stop").await
            }
            End::Correct => {
                run.save(&format!("{good}* File line\n")).await;
                if run.guest_waits {
                    run.guest_is_on_the_page();
                }
                run.check_converged(&["File line"], case.then).await
            }
            End::CorrectAsRendered => {
                run.save(&format!("{good}{FILE_LINE}")).await;
                run.check_converged(&["File line"], case.then).await
            }
            End::CorrectUnseen {
                as_rendered,
                change,
            } => {
                let closed = matches!(change, OfTheNote::DeleteFromItsFileWhileClosed);
                if closed {
                    run.stop().await?;
                } else {
                    run.env
                        .org_fs
                        .lose_next_change(&run.env.org_file_path(&run.file));
                }
                run.save(&if as_rendered {
                    format!("{good}{FILE_LINE}")
                } else {
                    format!("{good}* File line\n")
                })
                .await;
                match change {
                    OfTheNote::MoveToThePage => run.relocate("guest", PAGE_ID).await,
                    // The copy brings the note back, on the page that holds it.
                    OfTheNote::Delete => {
                        run.env
                            .delete_block("guest")
                            .await
                            .expect("delete the other page's note");
                    }
                    OfTheNote::DeleteFromItsFile => run.save_to(OTHER, &without_guest()).await,
                    OfTheNote::DeleteFromItsFileWhileClosed => {
                        run.env
                            .org_fs
                            .rename_file(
                                &run.env.org_file_path(OTHER),
                                &run.env.org_file_path("A notes.org"),
                            )
                            .expect("rename the other page's file");
                        run.save_to("A notes.org", &without_guest()).await;
                        run.boot().await;
                        run.restarted = true;
                    }
                }
                run.rest().await;
                // With Loro, a file read between the delete and the search for
                // copies takes the delete over: the copy goes too.
                if run.loro
                    && matches!(change, OfTheNote::Delete)
                    && !run
                        .store_titles(PAGE_ID)
                        .await
                        .contains(&"Guest".to_string())
                {
                    DELETES_THAT_STOOD.fetch_add(1, Ordering::Relaxed);
                    println!("the delete took the copy too");
                    run.moved_out.remove("guest");
                } else {
                    run.guest_is_on_the_page();
                }
                run.check_converged(&["File line"], case.then).await
            }
            End::CorrectAndRetitle(by_hand) => {
                let mut corrected = notes.clone();
                corrected[0].1 = by_hand.title().into();
                run.save(&format!("{}* File line\n", page(&corrected)))
                    .await;
                let by_hand = &corrected[0].1;
                let Some(in_holon) = run.store.get(&notes[0].0).cloned() else {
                    run.rest().await;
                    let store = run.store_titles(PAGE_ID).await;
                    prop_assert!(store.contains(&"File line".to_string()), "{store:?}");
                    prop_assert!(run.refused().is_empty(), "the notice stays");
                    return run.check_versions(&[by_hand]).await;
                };
                let title = if in_holon == notes[0].1 {
                    by_hand.clone()
                } else {
                    run.rest().await;
                    let title = run.title_of(&notes[0].0).await;
                    if holds_both_edits(&title, &notes[0].1, by_hand, &in_holon) {
                        println!("[title] {by_hand:?} and {in_holon:?}: merged {title:?}");
                        title
                    } else {
                        println!("[title] {by_hand:?} and {in_holon:?}: conflict, {title:?}");
                        run.check_disclosed_once(by_hand).await?;
                        run.page_copies = 1;
                        in_holon
                    }
                };
                run.store.insert(notes[0].0.clone(), title);
                run.check_converged(&["File line"], case.then).await
            }
            End::PutBack => {
                run.save(&good).await;
                run.check_converged(&[], case.then).await
            }
            End::Remove => {
                run.env
                    .org_fs
                    .remove(&run.env.org_file_path(&run.file))
                    .await
                    .expect("delete the page's file");
                run.rest().await;
                prop_assert!(run.refused().is_empty(), "the notice outlives the file");
                Ok(())
            }
        }
    })
}

/// Every third fixed case, from case `part` on: all of them in one test take a
/// loaded machine close to the time limit of a test.
fn check_fixed(loro: bool, part: usize) {
    let edited = AtomicUsize::new(0);
    let failures: Vec<String> = fixed_cases(loro)
        .iter()
        .skip(part)
        .step_by(3)
        .filter_map(|case| check(case, &edited).err().map(|e| format!("{case:?}: {e}")))
        .collect();
    print_permitted();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(
        edited.into_inner() > 0,
        "no case changed the store while the file was refused"
    );
}

fn print_permitted() {
    println!(
        "permitted: {} checks saw the copy of a moved-out note, {} a deleted note that is back; \
         {} deletes of a note took its copy too; \
         {} renames on the disk took the page out of the store; {} renames in Holon gave a file \
         with two page ids a second file",
        COPIES.load(Ordering::Relaxed),
        DELETED_NOTES_BACK.load(Ordering::Relaxed),
        DELETES_THAT_STOOD.load(Ordering::Relaxed),
        PAGES_LEFT.load(Ordering::Relaxed),
        SECOND_FILES.load(Ordering::Relaxed),
    );
}

fn check_generated(loro: bool) {
    let edited = AtomicUsize::new(0);
    proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: 8,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&case(loro), |case| check(&case, &edited))
    .unwrap_or_else(|e| panic!("{e}"));
    print_permitted();
    println!(
        "{} cases changed the store while refused",
        edited.into_inner()
    );
}

#[test]
fn a_refused_file_keeps_its_text_with_loro_fixed_cases_1() {
    check_fixed(true, 0);
}

#[test]
fn a_refused_file_keeps_its_text_with_loro_fixed_cases_2() {
    check_fixed(true, 1);
}

#[test]
fn a_refused_file_keeps_its_text_with_loro_fixed_cases_3() {
    check_fixed(true, 2);
}

#[test]
fn a_refused_file_keeps_its_text_without_loro_fixed_cases_1() {
    check_fixed(false, 0);
}

#[test]
fn a_refused_file_keeps_its_text_without_loro_fixed_cases_2() {
    check_fixed(false, 1);
}

#[test]
fn a_refused_file_keeps_its_text_without_loro_fixed_cases_3() {
    check_fixed(false, 2);
}

#[test]
fn a_refused_file_keeps_its_text_with_loro() {
    check_generated(true);
}

#[test]
fn a_refused_file_keeps_its_text_without_loro() {
    check_generated(false);
}

/// A vault of the page and, in `other`, the other page.
async fn two_pages(rt: &Arc<tokio::runtime::Runtime>, loro: bool, other: &str) -> (Run, String) {
    let good = page(&first_notes());
    let mut builder = TestEnvironmentBuilder::new()
        .with_org_file(PAGE, &good)
        .with_org_file(other, other_page());
    if !loro {
        builder = builder.without_loro();
    }
    let env = builder.build(rt.clone()).await.expect("boot the vault");
    let run = Run::new(env, loro, PAGE);
    run.rest().await;
    (run, good)
}

impl Run {
    async fn restart(&mut self) {
        self.stop().await.expect("stop the app");
        self.boot().await;
        self.rest().await;
    }

    async fn retitle(&self, id: &str, title: &str) {
        self.env
            .update_block_content(id, title)
            .await
            .expect("retitle a block");
        self.rest().await;
    }

    async fn text_of(&self, file: &str) -> String {
        self.env
            .org_fs
            .read_to_string(&self.env.org_file_path(file))
            .await
            .unwrap_or_else(|e| panic!("read {file}: {e:#}"))
    }

    /// Each title is in a file or in the store, and Holon names the one
    /// refused file.
    async fn check_nothing_lost(&self, at: &str, titles: &[&str], refused: &str) {
        let files = self.files().await;
        let store = self.store_titles(PAGE_ID).await;
        for title in titles {
            assert!(
                store.iter().any(|t| t == title)
                    || files
                        .iter()
                        .any(|(_, text)| text.contains(&format!("* {title}\n"))),
                "{at}: {title:?} is lost; the store holds {store:?}, the files {files:#?}"
            );
        }
        assert_eq!(
            self.refused(),
            vec![self.env.org_file_path(refused).display().to_string()],
            "{at}: the notice"
        );
    }
}

/// The user copies the page's file in the vault while Holon runs and writes a
/// line into each of the two. Not a random draw: the two modes are the whole
/// input space of this sequence, and the choice between two files of one page
/// has its own property.
fn check_copied_file(loro: bool) {
    const COPY: &str = "A copy.org";
    let rt = runtime();
    rt.clone().block_on(async {
        let (mut run, good) = two_pages(&rt, loro, OTHER).await;
        run.save_to(COPY, &format!("{good}* Copy line\n")).await;
        run.save(&format!("{good}* Own line\n")).await;
        run.rest().await;
        let mut titles = vec!["Copy line", "Own line"];
        run.check_nothing_lost("two files", &titles, COPY).await;
        run.retitle(&note_id(0), "Holon A").await;
        titles.push("Holon A");
        run.check_nothing_lost("an edit", &titles, COPY).await;
        let copy = run.text_of(COPY).await;

        run.restart().await;
        run.check_nothing_lost("a restart", &titles, COPY).await;
        assert_eq!(run.text_of(COPY).await, copy, "the refused file changed");
        run.retitle(&note_id(1), "Holon B").await;
        titles.push("Holon B");
        run.check_nothing_lost("a later edit", &titles, COPY).await;
        assert_eq!(run.text_of(COPY).await, copy, "the refused file changed");
        let own = run.text_of(PAGE).await;
        assert!(own.contains("* Holon B\n"), "the page's file:\n{own}");

        run.restart().await;
        run.check_nothing_lost("one more restart", &titles, COPY)
            .await;
        assert_eq!(run.text_of(COPY).await, copy, "the refused file changed");
    });
}

#[test]
fn a_refused_file_keeps_its_text_beside_a_copy() {
    for loro in [true, false] {
        println!("loro {loro}");
        check_copied_file(loro);
    }
}

/// `check_versions` takes a line that stands on another page, and refuses a
/// line that stands nowhere or only in a file. Not a random draw: these are the
/// three places that the judge tells apart.
#[test]
fn the_judge_of_a_kept_line_sees_a_loss() {
    let rt = runtime();
    rt.clone().block_on(async {
        let (run, _) = two_pages(&rt, true, OTHER).await;
        run.check_versions(&[&"Guest".to_string()])
            .await
            .expect("a line of the other page is kept");
        let line = "Only in the file".to_string();
        run.check_versions(&[&line])
            .await
            .expect_err("a line that stands nowhere is lost");
        run.env
            .org_fs
            .lose_next_change(&run.env.org_file_path(OTHER));
        run.save_to(OTHER, &format!("{}* {line}\n", other_page()))
            .await;
        run.check_versions(&[&line])
            .await
            .expect_err("a line that the store does not have is lost");
    });
}

/// The refused file names a second page that has its own file. That page keeps
/// its file over a restart. Not a random draw: the scan order of the two files
/// and the two modes are the whole input space of this sequence.
fn check_second_id_of_a_real_page(loro: bool) {
    for other in ["A notes.org", OTHER] {
        println!("the other page in {other}");
        let rt = runtime();
        rt.clone().block_on(async {
            let (mut run, good) = two_pages(&rt, loro, other).await;
            let bad = format!(":PROPERTIES:\n:ID: {OTHER_ID}\n:END:\n{good}* File line\n");
            run.save(&bad).await;
            run.rest().await;
            run.restart().await;
            run.check_nothing_lost("a restart", &["File line", "Note 0"], PAGE)
                .await;

            run.retitle("guest", "Holon G").await;
            let text = run.text_of(other).await;
            assert!(text.contains("* Holon G\n"), "{other}:\n{text}");
            run.retitle(OTHER_ID, "New name").await;
            run.retitle("guest", "Holon H").await;
            let text = run.text_of("New name.org").await;
            assert!(text.contains("* Holon H\n"), "New name.org:\n{text}");
            run.retitle(&note_id(0), "Holon A").await;
            assert_eq!(run.text_of(PAGE).await, bad, "the refused file changed");
            run.check_nothing_lost("edits", &["File line", "Holon A"], PAGE)
                .await;

            run.save(&format!("{good}* File line\n")).await;
            run.rest().await;
            let text = run.text_of(PAGE).await;
            for title in ["Holon A", "File line"] {
                assert!(text.contains(&format!("* {title}\n")), "{PAGE}:\n{text}");
            }
            assert!(run.refused().is_empty(), "the notice stays");
        });
    }
}

#[test]
fn a_refused_file_with_the_id_of_another_page_with_loro() {
    check_second_id_of_a_real_page(true);
}

#[test]
fn a_refused_file_with_the_id_of_another_page_without_loro() {
    check_second_id_of_a_real_page(false);
}

/// The page had a second file that is gone. Its row gives the page no other
/// home, so a rename of the page still waits for the refused file.
fn check_row_of_a_file_that_is_gone(loro: bool) {
    const COPY: &str = "A copy.org";
    let rt = runtime();
    rt.clone().block_on(async {
        let (mut run, good) = two_pages(&rt, loro, OTHER).await;
        run.save_to(COPY, &good).await;
        run.rest().await;
        run.restart().await;
        run.stop().await.expect("stop the app");
        run.env
            .org_fs
            .remove(&run.env.org_file_path(COPY))
            .await
            .expect("delete the copy");
        run.bad = Refusal::PriorityTwice.apply(&good);
        run.save(&run.bad).await;
        run.boot().await;
        run.rest().await;
        run.check_nothing_lost("a restart", &["Note 0"], PAGE).await;
        let store = run.store_titles(PAGE_ID).await;
        assert!(store.contains(&"Note 0".to_string()), "{store:?}");
        run.retitle(PAGE_ID, "New name").await;
        run.check_untouched("after the rename")
            .await
            .expect("the refused file");
    });
}

#[test]
fn a_refused_file_after_its_copy_is_gone_with_loro() {
    check_row_of_a_file_that_is_gone(true);
}

#[test]
fn a_refused_file_after_its_copy_is_gone_without_loro() {
    check_row_of_a_file_that_is_gone(false);
}
