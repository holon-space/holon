//! Pages with their files, of which Holon turns some into lines of another
//! page while the old file stays on the disk, edits of these pages in Holon,
//! and an editor that saves readable and unreadable texts in the files. After
//! each step a change in Holon of ANOTHER page is in its file and a file of
//! another page is read in. Holon writes nothing over the old file of a line;
//! each new text the user saved there stands in a file; the user has a notice.
//! The file of a page has the text that Holon has, or a notice names the file,
//! also when an edit waited while the page was a line. At the end Holon reads
//! no file again that nobody changed.
//!
//! @pbt kind harness
//! @pbt covers one-page-never-stops-the-sync — a page that cannot go on holds
//! back no other page, also over a restart

use std::collections::HashMap;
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

use async_trait::async_trait;
use holon_api::block::Block;
use holon_api::entity_uri::EntityUri;
use holon_filesystem::BlockDelta;
use holon_filesystem::fs_port::FileMeta;
use holon_filesystem::fs_port::FileStamp;
use holon_filesystem::fs_port::FileSystem;
use holon_filesystem::fs_port::RealFileSystem;
use holon_filesystem::fs_port::ScannedEntries;
use holon_filesystem::fs_port::SlotBefore;
use holon_filesystem::fs_port::SlotText;
use holon_filesystem::fs_port::StampedRead;
use holon_filesystem::fs_port::WriteBack;
use holon_filesystem::fs_port::walk_directory;
use holon_filesystem::state_dir::EntryKind;
use holon_filesystem::writeback_net::CATCH_UP_BACKOFF;
use org_vault_double::DOC_ID;
use org_vault_double::Vault;
use org_vault_double::vault;
use proptest::prelude::*;

use crate::org_vault_double;

const PAGES: usize = 2;
const WITNESS_LINE: &str = "20260908T090001";
const SECOND_LINE: &str = "20260908T090002";
const USUAL: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug)]
enum Text {
    /// A `WIDGET_ONLY` value the org format refuses.
    Unreadable,
    /// The words of the page's line.
    Line(u8),
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Save(usize, Text),
    /// Holon turns the page into a line of the page `Notes`.
    MakeLine(usize),
    /// Holon turns that line into a page again, as an undo does.
    MakePage(usize),
    /// The same while the old file of the line does not answer.
    MakePageUnanswered(usize, Answer),
    /// The same after a save of `Notes` that no watcher has reported.
    MakePageBesideSave(usize, UserLine),
    /// The user saves the text of each of two pages in the file of the other.
    SwapTexts,
    /// The user deletes the file of a line.
    Lose(usize),
    /// The user gives the file its other name, `New` or `Old`, and saves the
    /// words of the page's line in it.
    SaveUnderNewName(usize, u8, OldName),
    /// The user saves a text that no watcher reports, and the file system does
    /// not `answer` for the file until some polls are over.
    SaveUnanswered(usize, Text, Answer, Reported),
    /// The same while Holon is closed; it starts while the file does not
    /// answer.
    SavedWhileClosed(usize, Text, Answer, Reported),
    /// Holon starts while the file of the page does not answer. Then it
    /// answers, and the watcher reports that the user saves these words in it.
    SavedAfterStart(usize, u8, Answer),
    /// Holon changes the line of the page and one of another page, and only the
    /// pass over all files writes them. The file of the page does not answer.
    /// With a second answer Holon starts again before the file answers. Then
    /// the disk is full for some polls.
    EditUnanswered(usize, Answer, Option<Answer>, Reported),
    /// Holon changes the line of the page while the file does not answer, and
    /// the user saves a new line in the file.
    EditBesideSave(usize, Answer, Beside, Reported),
    /// The user makes three files that no watcher reports; the second does not
    /// answer at first.
    NewFiles(Answer),
    /// Holon has three pages without a file; the path of the second does not
    /// answer at first.
    NewPages(Answer),
    /// Holon gives three pages new names while their files are refused. Then
    /// the files read again, and the new path of the second does not answer at
    /// first.
    NewNames(Answer, Again),
    /// The user copies a line from the file `Other` into the file of the page,
    /// in this form of [`COPIES`], and then cuts it from `Other`.
    TakeLine(usize, usize),
    /// Holon writes a page whose file the user has just saved, and the user
    /// deletes a line of the page in Holon before that write is done.
    DeleteDuringWrite(usize, Told),
    /// Holon makes a page whose name is the one of the file `Other`.
    TakeName,
    /// The user saves the text of the line `of`, which has no file of its own,
    /// in the file of the page `into`.
    SaveOther {
        into: usize,
        of: usize,
        words: u8,
    },
    /// The user changes the line of the page in Holon.
    Edit(usize, u8),
    /// The pass that looks for changes the watcher did not report.
    Poll,
    Restart,
}

/// How the user may write a line; Holon has a form of its own.
const COPIES: [&str; 6] = [
    "* a line\nDRAWER",
    "* a line   \nDRAWER",
    "* a line\nDRAWER\n\n\n",
    "*   a line\nDRAWER",
    "\n\n* a line\nDRAWER",
    "* other words  \nDRAWER",
];

/// When the write-back hears of a line that is gone from Holon.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Told {
    /// Before it writes the page.
    First,
    /// Right after the write that found the line gone.
    Next,
    /// After a poll and a pass over all files.
    Late,
}

const TOLD: [Told; 3] = [Told::First, Told::Next, Told::Late];

/// What fails for a file.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Answer {
    NoRead,
    NoStat,
}

/// How Holon hears that a file answers again.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Reported {
    Poll,
    Watcher,
}

/// When Holon starts in [`Step::EditBesideSave`].
#[derive(Clone, Copy, Debug, PartialEq)]
enum Beside {
    NoStart,
    StartThenSave,
    SaveThenStart,
    /// The file answers at this start.
    SaveThenGoodStart,
}

const BESIDE: [Beside; 4] = [
    Beside::NoStart,
    Beside::StartThenSave,
    Beside::SaveThenStart,
    Beside::SaveThenGoodStart,
];

/// What the user changes in `Notes` while a line there becomes a page.
#[derive(Clone, Copy, Debug)]
enum UserLine {
    New,
    /// The line that becomes a page.
    Changed,
}

/// How the files of [`Step::NewNames`] read again.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Again {
    /// The user saves one after the other.
    Saved,
    /// As `Saved`, but at first no new path answers.
    SavedAllFail,
    /// The user saves them while Holon is closed.
    WhileClosed,
}

const AGAIN: [Again; 3] = [Again::Saved, Again::SavedAllFail, Again::WhileClosed];

/// More polls than the write-back tries again by itself.
const POLLS: usize = 4;

/// The reads one step may take; a pass that repeats itself takes more.
const MOST_READS: usize = 500;

type AtRead = Box<dyn Fn(&Path) + Send>;

/// The real files, with a count of the page texts Holon read.
#[derive(Default)]
pub(crate) struct CountedReads {
    pub(crate) power: org_vault_double::Power,
    /// No file can be removed.
    pub(crate) keeps_files: AtomicBool,
    reads: AtomicUsize,
    /// The count when the present step began.
    before: AtomicUsize,
    starts: AtomicUsize,
    fails: Mutex<HashMap<PathBuf, Answer>>,
    /// The file that the disk takes no write of.
    disk_full: Mutex<Option<PathBuf>>,
    /// The writes that the full disk did not take.
    refused_writes: AtomicUsize,
    /// Runs before each read of a file.
    at_read: Mutex<Option<AtRead>>,
}

impl CountedReads {
    fn count(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    /// How often Holon started again.
    fn starts(&self) -> usize {
        self.starts.load(Ordering::SeqCst)
    }

    fn begin_step(&self) {
        self.before.store(self.count(), Ordering::SeqCst);
    }

    fn write_of(&self, path: &Path) -> std::io::Result<()> {
        if self.disk_full.lock().unwrap().as_deref() != Some(path) {
            return Ok(());
        }
        self.refused_writes.fetch_add(1, Ordering::SeqCst);
        Err(std::io::ErrorKind::StorageFull.into())
    }

    fn read_of(&self, path: &Path) -> std::io::Result<()> {
        let read = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
        let read = read - self.before.load(Ordering::SeqCst);
        assert!(read <= MOST_READS, "the sync stands still: {read} reads");
        if let Some(run) = &*self.at_read.lock().unwrap() {
            run(path);
        }
        self.answer(path, Answer::NoRead)
    }

    fn answer(&self, path: &Path, of: Answer) -> std::io::Result<()> {
        match self.fails.lock().unwrap().get(path) == Some(&of) {
            true => Err(std::io::Error::other("the file system does not answer")),
            false => Ok(()),
        }
    }
}

#[async_trait]
impl FileSystem for CountedReads {
    async fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
        self.read_of(path)?;
        RealFileSystem.read_to_string(path).await
    }
    async fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        self.read_of(path)?;
        RealFileSystem.read(path).await
    }
    async fn read_stamped(&self, path: &Path) -> std::io::Result<StampedRead> {
        self.read_of(path)?;
        RealFileSystem.read_stamped(path).await
    }
    async fn write_if_unchanged(
        &self,
        path: &Path,
        expected: &FileStamp,
        contents: &[u8],
    ) -> std::io::Result<WriteBack> {
        self.power.take()?;
        self.write_of(path)?;
        RealFileSystem
            .write_if_unchanged(path, expected, contents)
            .await
    }
    async fn write_swapping(
        &self,
        path: &Path,
        contents: &[u8],
        slot: SlotBefore,
    ) -> std::io::Result<Option<String>> {
        self.power.take()?;
        self.write_of(path)?;
        RealFileSystem.write_swapping(path, contents, slot).await
    }
    async fn write_new(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        self.power.take()?;
        RealFileSystem.write_new(path, contents).await
    }
    async fn write(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        self.power.take()?;
        RealFileSystem.write(path, contents).await
    }
    async fn remove(&self, path: &Path) -> std::io::Result<()> {
        if self.keeps_files.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("[double] the file is not removed"));
        }
        self.power.take()?;
        RealFileSystem.remove(path).await
    }
    async fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.power.take()?;
        RealFileSystem.rename(from, to).await
    }
    async fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.power.take()?;
        RealFileSystem.create_dir_all(path).await
    }
    fn entry_at(&self, path: &Path) -> std::io::Result<Option<EntryKind>> {
        RealFileSystem.entry_at(path)
    }
    fn list_dir(&self, dir: &Path) -> std::io::Result<Vec<PathBuf>> {
        RealFileSystem.list_dir(dir)
    }
    async fn read_own_file(&self, path: &Path) -> std::io::Result<Option<String>> {
        RealFileSystem.read_own_file(path).await
    }
    async fn read_exchange_slot(
        &self,
        page: &Path,
        recorded: Option<u64>,
    ) -> std::io::Result<Option<SlotText>> {
        RealFileSystem.read_exchange_slot(page, recorded).await
    }
    fn create_dir(&self, path: &Path) -> std::io::Result<()> {
        RealFileSystem.create_dir(path)
    }
    async fn scan_directory(&self, root: &Path) -> std::io::Result<ScannedEntries> {
        RealFileSystem.scan_directory(root).await
    }
    async fn metadata(&self, path: &Path) -> std::io::Result<FileMeta> {
        self.answer(path, Answer::NoStat)?;
        RealFileSystem.metadata(path).await
    }
    fn exists(&self, path: &Path) -> bool {
        RealFileSystem.exists(path)
    }
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        RealFileSystem.canonicalize(path)
    }
}

impl Step {
    fn saves_file_of(&self, page: usize) -> bool {
        match *self {
            Step::Save(p, _)
            | Step::SaveUnderNewName(p, ..)
            | Step::SaveUnanswered(p, ..)
            | Step::SavedWhileClosed(p, ..)
            | Step::SavedAfterStart(p, ..)
            | Step::EditBesideSave(p, ..)
            | Step::DeleteDuringWrite(p, _)
            | Step::TakeLine(p, _) => p == page,
            Step::SaveOther { into, .. } => into == page,
            Step::SwapTexts => true,
            _ => false,
        }
    }
}

/// What the watcher reports of the old name when a file gets a new one.
#[derive(Clone, Copy, Debug, PartialEq)]
enum OldName {
    /// One event with both names, then the new text.
    Moved,
    /// That the old file is gone, then as `Moved`: macOS.
    GoneThenMoved,
    /// The new file, then that the old one is gone.
    Removed,
}

const OLD_NAMES: [OldName; 3] = [OldName::Moved, OldName::GoneThenMoved, OldName::Removed];

/// What the test knows about one page and its file.
struct Page {
    id: EntityUri,
    fs: Arc<CountedReads>,
    path: PathBuf,
    /// The names the file had before.
    old_paths: Vec<PathBuf>,
    on_disk: String,
    is_line: bool,
    /// Holon refused the text that is in the file.
    refused: bool,
    /// The file holds the text of another page.
    foreign: bool,
    /// The start of Holon in which the file got that text.
    foreign_since: usize,
    /// The page was a line when its old file got that text.
    foreign_as_line: bool,
    /// Holon has a change of the page that is not in its file.
    owes: bool,
    /// The page became a line since the last start, while Holon had a change of
    /// it that was not in the file with the text of another page.
    owed_as_line: bool,
    /// Holon took no text since it refused one, so it has not compared its
    /// text of the page with the file.
    unconfirmed: bool,
    /// The words of the page's line in Holon.
    words: String,
    /// The words Holon and the file had when they last were the same.
    base: String,
    /// The start of Holon in which an edit made the words that a conflict copy
    /// already had.
    repeats_copy_in: Option<usize>,
    /// The page as Holon had it before it became a line.
    undo: Block,
    /// The readable texts the user saved since the page is a line.
    saved_as_line: Vec<String>,
    /// The last new name of the file was reported as [`OldName::Removed`].
    old_name_removed: bool,
    /// The start of Holon in which such a new name came with a text that has
    /// fewer lines than the old file had.
    cut_in: Option<usize>,
}

fn page_id(n: usize) -> String {
    format!("2026122{n}T120000")
}

fn text(n: usize, text: Text) -> String {
    let id = page_id(n);
    let (words, extra) = match text {
        Text::Unreadable => ("refused".to_string(), ":WIDGET_ONLY: no\n"),
        Text::Line(w) => (words(w), ""),
    };
    format!(
        ":PROPERTIES:\n:ID: {id}\n:END:\n#+TITLE: Old{n}\n* {words}\n:PROPERTIES:\n:ID: \
         {id}c\n{extra}:END:\n"
    )
}

fn words(w: u8) -> String {
    format!("words {w}")
}

/// Fails when `work` does not end in the usual time.
async fn usual<T>(what: &str, work: impl Future<Output = T>) -> T {
    tokio::time::timeout(USUAL, work)
        .await
        .unwrap_or_else(|_| panic!("{what}: the sync stands still"))
}

async fn boot(v: &mut Vault, fs: &Arc<CountedReads>) {
    fs.starts.fetch_add(1, Ordering::SeqCst);
    v.disclosures.end_with_the_process();
    v.controller = v.restart_over(fs.clone());
    v.controller.initialize().await.expect("initialize");
    v.controller.begin_initial_scan();
    let formats = holon_orgmode::file_sync_controller::org_only_format_registry();
    let root = v.path.parent().unwrap().to_path_buf();
    for path in walk_directory(&root)
        .files
        .into_iter()
        .filter(|p| formats.handles(p))
    {
        let answers = !fs.fails.lock().unwrap().contains_key(&path);
        match v.controller.on_file_changed(&path).await {
            Err(e) if answers && !e.is::<holon_filesystem::AdapterRefusal>() => {
                panic!("{}: {e:#}", path.display())
            }
            _ => {}
        }
    }
    v.controller
        .finish_initial_scan(30_000)
        .await
        .expect("finish the scan");
    v.controller.materialize_missing_page_files().await.unwrap();
    v.controller
        .re_render_all_tracked(&HashSet::new())
        .await
        .unwrap();
}

/// The file changed; false when Holon refused its text.
async fn read(v: &mut Vault, path: &Path) -> bool {
    match v.controller.on_file_changed(path).await {
        Ok(_) => true,
        Err(e) if e.is::<holon_filesystem::AdapterRefusal>() => false,
        Err(e) => panic!("{}: {e:#}", path.display()),
    }
}

/// A change of a block in Holon reaches the write-back of the page `doc`.
async fn changed(v: &mut Vault, doc: &EntityUri, delta: BlockDelta) {
    v.controller.seed_holder_from_authority(doc).await.unwrap();
    v.controller
        .on_block_changed(doc, &delta)
        .await
        .unwrap_or_else(|e| panic!("{delta:?} in {doc}: {e:#}"));
    v.controller.drive_writeback_net().await.unwrap();
}

/// A change in Holon of the page `Notes` is in its file, and the files the user
/// saves for the pages `Notes` and `Other` are read in.
async fn other_pages_go_on(v: &mut Vault, n: usize) {
    let notes = EntityUri::block(DOC_ID);
    let in_holon = format!("in Holon {n}");
    let mut line = v.store.lock().unwrap()[&EntityUri::block(WITNESS_LINE)].clone();
    line.content = in_holon.clone();
    v.store
        .lock()
        .unwrap()
        .insert(line.id.clone(), line.clone());
    changed(
        v,
        &notes,
        BlockDelta::Upsert {
            block: line,
            prev: None,
        },
    )
    .await;
    let file = std::fs::read_to_string(&v.path).unwrap();
    assert!(
        file.contains(&in_holon),
        "{in_holon:?} is not in the file of its page: {file}"
    );

    let saved = format!("saved in Notes {n}");
    std::fs::write(&v.path, file.replace(&in_holon, &saved)).unwrap();
    let path = v.path.clone();
    assert!(read(v, &path).await, "the file Notes is refused");
    assert_eq!(
        v.store.lock().unwrap()[&EntityUri::block(WITNESS_LINE)].content,
        saved,
        "a save of Notes is not read in"
    );

    let in_file = format!("in the file {n}");
    let other = write_other(v, &in_file);
    assert!(read(v, &other).await, "the file of another page is refused");
    assert_eq!(
        other_in_holon(v),
        in_file,
        "the file of another page is not read in"
    );
}

/// The user saves the file of the page `Other`.
fn write_other(v: &Vault, words: &str) -> PathBuf {
    let other = v.path.with_file_name("Other.org");
    std::fs::write(
        &other,
        format!(
            ":PROPERTIES:\n:ID: 20261225T120000\n:END:\n#+TITLE: Other\n* \
             {words}\n:PROPERTIES:\n:ID: 20261225T120000c\n:END:\n"
        ),
    )
    .unwrap();
    other
}

fn other_in_holon(v: &Vault) -> String {
    v.store.lock().unwrap()[&EntityUri::block("20261225T120000c")]
        .content
        .clone()
}

/// The file `Other` keeps its text, and the user has a notice.
async fn take_name(v: &mut Vault) {
    let other = v.path.with_file_name("Other.org");
    let before = std::fs::read_to_string(&other).unwrap();
    let page = EntityUri::block("20261229T120000");
    let mut row = Block::new_text(page.clone(), EntityUri::no_parent(), "Other");
    row.set_page(true);
    v.put(row);
    let line = Block::new_text(
        EntityUri::block("20261229T120000c"),
        page.clone(),
        "without a file",
    );
    v.put(line.clone());
    let notices = v.disclosures.calls().len();
    let block = BlockDelta::Upsert {
        block: line,
        prev: None,
    };
    changed(v, &page, block).await;
    assert_eq!(std::fs::read_to_string(&other).unwrap(), before);
    let notices = v.disclosures.calls().split_off(notices);
    println!("a taken name: {notices:?}");
    assert!(!notices.is_empty(), "no notice for a page without a file");
}

/// The first words of the [`Disclosures`] that tell of a loss or a wait. The
/// page or line they are about comes next.
const TELLS: [&str; 11] = [
    "",
    "stalled ",
    "refused ",
    "emptied ",
    "swap refused ",
    "held ",
    "container title refused ",
    "copy kept ",
    "lossy ",
    "put back ",
    "overruled ",
];

/// Whether `notice` is about the path or the id `who`, not only lists it.
fn is_about(notice: &str, who: &str) -> bool {
    TELLS.iter().any(|told| {
        let rest = notice.strip_prefix(told).and_then(|n| n.strip_prefix(who));
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with([':', ' ']))
    })
}

/// A closed list of the forms of a notice, so not a PBT.
#[test]
fn a_notice_counts_only_for_the_page_it_is_about() {
    let (a, b) = ("/v/Old0.org", "/v/Old1.org");
    let id = "block:20261229T120000";
    for told in TELLS {
        assert!(is_about(&format!("{told}{a}"), a), "{told}");
        assert!(is_about(&format!("{told}{a}: {b} waits"), a), "{told}");
        assert!(!is_about(&format!("{told}{a}: {b} waits"), b), "{told}");
        assert!(!is_about(&format!("{told}{id}c"), id), "{told}");
    }
    let overrules = format!("{a} overrules [\"{id}\"], kept in {b}");
    assert!(is_about(&overrules, a));
    assert!(!is_about(&overrules, b) && !is_about(&overrules, id));
    assert!(!is_about(&format!("resumed {a}"), a));
}

/// Each page gets the file that has its text. An edit in Holon that was in no
/// file is in a copy then.
async fn start_with_swapped_texts(v: &mut Vault, fs: &Arc<CountedReads>, pages: &mut [Page]) {
    let before = v.disclosures.calls().len();
    boot(v, fs).await;
    let notices = v.disclosures.calls().split_off(before);
    let (a, b) = pages.split_at_mut(1);
    std::mem::swap(&mut a[0].path, &mut b[0].path);
    for page in pages {
        page.refused = false;
        let edited = (page.words != page.base).then(|| page.words.clone());
        page.on_disk = std::fs::read_to_string(&page.path).unwrap();
        page.settled(v, &notices);
        if let Some(edit) = edited {
            let copies = page.copies().concat();
            assert!(copies.contains(&edit), "{edit:?} is in no copy: {copies}");
            let notice = format!("{} overrules", page.path.display());
            assert!(
                notices
                    .iter()
                    .any(|n| n.starts_with(&notice) && n.contains("kept in")),
                "no notice names the copy: {notices:?}"
            );
        }
    }
}

/// Each file has the text of the other page: Holon takes neither, both stay as
/// the user saved them, each with a notice.
async fn swap_texts(v: &mut Vault, pages: &mut [Page]) {
    let (a, b) = pages.split_at_mut(1);
    std::mem::swap(&mut a[0].on_disk, &mut b[0].on_disk);
    for page in pages.iter_mut() {
        std::fs::write(&page.path, &page.on_disk).unwrap();
        page.refused = true;
    }
    for page in pages {
        read(v, &page.path).await;
    }
}

impl Page {
    /// `text` of page `n` with the title that its file has now.
    fn titled(&self, n: usize, text: String) -> String {
        let new = format!("New{n}");
        match self.path.ends_with(format!("{new}.org")) {
            true => text.replace(&format!("Old{n}"), &new),
            false => text,
        }
    }

    async fn save(&mut self, v: &mut Vault, n: usize, saved: Text) {
        let text = self.titled(n, text(n, saved));
        let known = std::mem::replace(&mut self.on_disk, text);
        std::fs::write(&self.path, &self.on_disk).unwrap();
        let before = v.disclosures.calls().len();
        let readable = read(v, &self.path).await;
        // Holon does not read the same text a second time.
        if known != self.on_disk {
            assert_eq!(readable, matches!(saved, Text::Line(_)), "{saved:?}");
            self.saved(v, saved, before);
        }
    }

    /// Holon has read the text `saved` of the user; `before` is the number of
    /// notices before that.
    fn saved(&mut self, v: &Vault, saved: Text, before: usize) {
        self.refused = matches!(saved, Text::Unreadable);
        self.foreign = false;
        let Text::Line(w) = saved else {
            return;
        };
        if self.is_line {
            // The text Holon holds of the page is no news for the user, nor is
            // the text the file had before.
            if ![&self.words, &self.base].contains(&&words(w)) {
                let notices = v.disclosures.calls().split_off(before);
                assert!(
                    notices.contains(&format!("overruled {}", self.id)),
                    "no notice for the old file of a line: {notices:?}"
                );
                self.saved_as_line.push(self.on_disk.clone());
            }
            return;
        }
        let in_holon = v.store.lock().unwrap()[&self.child()].content.clone();
        if self.words == self.base {
            self.words = words(w);
        } else {
            let copies = self.copies().concat();
            for text in [&words(w), &self.words] {
                assert!(
                    in_holon == *text || *text == self.base || copies.contains(text.as_str()),
                    "{text:?} is lost: Holon has {in_holon:?}, the copies {copies:?}"
                );
            }
            self.on_disk = std::fs::read_to_string(&self.path).unwrap();
            self.words = in_holon;
        }
        self.base = self.words.clone();
        self.unconfirmed = false;
        self.owes = false;
    }

    async fn save_under_new_name(&mut self, v: &mut Vault, n: usize, w: u8, how: OldName) {
        let old = format!("Old{n}");
        let new = format!("New{n}");
        let name = match self.path.ends_with(format!("{new}.org")) {
            true => old.clone(),
            false => new,
        };
        let lines = self.on_disk.matches("\n* ").count();
        self.on_disk = text(n, Text::Line(w)).replace(&old, &name);
        self.old_name_removed = how == OldName::Removed;
        let cut = self.old_name_removed && lines > self.on_disk.matches("\n* ").count();
        if cut {
            self.cut_in = Some(self.fs.starts());
        }
        let old = std::mem::replace(&mut self.path, v.path.with_file_name(format!("{name}.org")));
        std::fs::remove_file(&old).unwrap();
        std::fs::write(&self.path, &self.on_disk).unwrap();
        let before = v.disclosures.calls().len();
        if how == OldName::GoneThenMoved {
            assert!(read(v, &old).await, "the old name is refused");
        }
        if how != OldName::Removed {
            let moved = v.controller.on_file_renamed(&old, &self.path).await;
            moved.expect("the new name is refused");
        }
        assert!(read(v, &self.path).await, "the new name is refused");
        if how == OldName::Removed {
            assert!(read(v, &old).await, "the old name is refused");
        }
        self.old_paths.push(old);
        self.saved(v, Text::Line(w), before);
    }

    /// Holon writes a page that was a line to the file its title names. A file
    /// that the user gave another name in the meantime stays as it is.
    fn follow_title(&mut self, v: &Vault) {
        let named = v.path.with_file_name(format!("{}.org", self.undo.content));
        if named == self.path || !named.exists() {
            return;
        }
        let left = std::mem::replace(&mut self.path, named);
        if left.exists() {
            let file = std::fs::read_to_string(&left).unwrap();
            assert_eq!(file, self.on_disk, "Holon wrote over the user's text");
            assert!(
                !self.refused || open_refusal(v, &left).is_some(),
                "no notice for the refused text in {left:?}"
            );
            self.refused = false;
        }
        self.old_paths.push(left);
    }

    /// The other pages go on while the file of this page gives no answer, and
    /// Holon takes the text when it does.
    #[allow(clippy::too_many_arguments)]
    async fn save_unanswered(
        &mut self,
        v: &mut Vault,
        fs: &Arc<CountedReads>,
        n: usize,
        saved: Text,
        fails: Answer,
        while_closed: bool,
        reported: Reported,
    ) {
        let text = self.titled(n, text(n, saved));
        let known = std::mem::replace(&mut self.on_disk, text);
        std::fs::write(&self.path, &self.on_disk).unwrap();
        fs.fails.lock().unwrap().insert(self.path.clone(), fails);
        let before = v.disclosures.calls().len();
        if while_closed {
            boot(v, fs).await;
        }
        let words = format!("unreported {before}");
        write_other(v, &words);
        for _ in 0..POLLS {
            poll(v).await;
        }
        assert_eq!(
            other_in_holon(v),
            words,
            "the poll stops at the file of another page"
        );
        if fails == Answer::NoRead {
            assert!(
                open_stall(v, &self.path).is_some() || open_refusal(v, &self.path).is_some(),
                "no notice for a file that gives no answer"
            );
        }
        self.answers_again(v, reported).await;
        if while_closed && self.follow_left_file(v) {
            return;
        }
        if known != self.on_disk {
            self.saved(v, saved, before);
        }
    }

    /// The page may have two files, see [`follow_title`](Self::follow_title). A
    /// start at which its own file gives no answer takes the other one; the
    /// text of the page is in a copy, and a notice names the file it had.
    fn follow_left_file(&mut self, v: &Vault) -> bool {
        let in_holon = v.store.lock().unwrap()[&self.child()].content.clone();
        let line = format!("* {in_holon}\n");
        let mut others = self.old_paths.iter().filter(|path| **path != self.path);
        let left = others.find_map(|path| {
            let text = std::fs::read_to_string(path).ok()?;
            text.contains(&line).then(|| (path.clone(), text))
        });
        let Some((left, text)) = left.filter(|_| in_holon != self.words) else {
            return false;
        };
        let copies = self.copies().concat();
        assert!(
            copies.contains(&self.words),
            "{:?} is lost: the copies {copies:?}",
            self.words
        );
        let own = std::mem::replace(&mut self.path, left);
        let notices = v.disclosures.calls();
        assert!(
            notices.iter().any(|n| is_about(n, own.to_str().unwrap())),
            "no notice for the file {own:?}: {notices:?}"
        );
        let file = std::fs::read_to_string(&own).unwrap();
        assert_eq!(file, self.on_disk, "Holon wrote over the user's text");
        self.old_paths.push(own);
        self.on_disk = text;
        self.words = in_holon;
        self.base = self.words.clone();
        self.refused = false;
        self.unconfirmed = false;
        self.owes = false;
        true
    }

    /// The page and its file have one text now: the one of Holon or the one
    /// the user saved. An edit in Holon goes only with a notice.
    fn settled(&mut self, v: &Vault, notices: &[String]) {
        let in_holon = v.store.lock().unwrap()[&self.child()].content.clone();
        if in_holon != self.words {
            assert!(
                self.on_disk.contains(&format!("* {in_holon}\n")),
                "{in_holon:?} in Holon comes from no file"
            );
            assert!(
                self.words == self.base || notices.iter().any(|n| self.is_named_in(n)),
                "the edit {:?} in Holon is gone without a notice: {notices:?}",
                self.words
            );
            self.words = in_holon;
        }
        self.on_disk = std::fs::read_to_string(&self.path).unwrap();
        self.base = self.words.clone();
        self.unconfirmed = false;
        self.owes = false;
    }

    fn is_named_in(&self, notice: &str) -> bool {
        [
            self.path.to_str().unwrap(),
            self.id.as_str(),
            self.child().as_str(),
        ]
        .iter()
        .any(|who| is_about(notice, who))
    }

    /// The pass over all files writes a change of another page while this file
    /// gives no answer, and the change of this page when it does.
    async fn edit_unanswered(
        &mut self,
        v: &mut Vault,
        fs: &Arc<CountedReads>,
        n: usize,
        fails: Answer,
        at_start: Option<Answer>,
        reported: Reported,
    ) {
        self.words = format!("in all files {n}");
        let notes = format!("of the pass {n}");
        for (line, words) in [
            (self.child(), &self.words),
            (EntityUri::block(WITNESS_LINE), &notes),
        ] {
            v.store.lock().unwrap().get_mut(&line).unwrap().content = words.clone();
        }
        fs.fails.lock().unwrap().insert(self.path.clone(), fails);
        v.controller
            .re_render_all_tracked(&HashSet::new())
            .await
            .unwrap();
        let file = std::fs::read_to_string(&v.path).unwrap();
        assert!(
            file.contains(&notes),
            "the pass stops at the file of another page: {file}"
        );
        if let Some(at_start) = at_start {
            fs.fails.lock().unwrap().insert(self.path.clone(), at_start);
            boot(v, fs).await;
        }
        for _ in 0..POLLS {
            poll(v).await;
        }
        if at_start.unwrap_or(fails) == Answer::NoRead {
            open_stall(v, &self.path).expect("no notice for a file that gives no answer");
        }
        *fs.disk_full.lock().unwrap() = Some(self.path.clone());
        fs.refused_writes.store(0, Ordering::SeqCst);
        self.answers_again(v, reported).await;
        for _ in 0..POLLS {
            poll(v).await;
        }
        let file = std::fs::read_to_string(&self.path).unwrap();
        assert!(
            file.contains(&self.words) || open_stall(v, &self.path).is_some(),
            "no notice for an edit that is not in the file"
        );
        let tries = fs.refused_writes.load(Ordering::SeqCst);
        assert!(
            tries <= 1 + POLLS + 2,
            "Holon writes to a full disk without a pause: {tries} tries"
        );
        *fs.disk_full.lock().unwrap() = None;
        poll(v).await;
        self.on_disk = std::fs::read_to_string(&self.path).unwrap();
        assert!(self.on_disk.contains(&self.words), "{}", self.on_disk);
        self.base = self.words.clone();
    }

    async fn answers_again(&self, v: &mut Vault, reported: Reported) {
        self.fs.fails.lock().unwrap().clear();
        if reported == Reported::Watcher {
            read(v, &self.path).await;
        }
        poll(v).await;
    }

    /// The edit in Holon and the line of the user stand in Holon and in the
    /// file.
    async fn edit_beside_save(
        &mut self,
        v: &mut Vault,
        fs: &Arc<CountedReads>,
        n: usize,
        fails: Answer,
        beside: Beside,
        reported: Reported,
    ) {
        let line = EntityUri::block(&format!("20261225T13{n:04}u"));
        let of_user = format!("of the user {n}");
        self.words = format!("beside a save {n}");
        let mut child = v.store.lock().unwrap()[&self.child()].clone();
        child.content = self.words.clone();
        v.store
            .lock()
            .unwrap()
            .insert(child.id.clone(), child.clone());
        fs.fails.lock().unwrap().insert(self.path.clone(), fails);
        let edit = BlockDelta::Upsert {
            block: child,
            prev: None,
        };
        if let Err(e) = v.controller.on_block_changed(&self.id, &edit).await {
            assert!(format!("{e:#}").contains("not landed"), "{e:#}");
        }
        if beside == Beside::StartThenSave {
            boot(v, fs).await;
        }
        let in_file = std::fs::read_to_string(&self.path).unwrap();
        let drawer = format!(":PROPERTIES:\n:ID: {}\n:END:\n", line.id());
        let saved = format!("{in_file}* {of_user}\n{drawer}");
        std::fs::write(&self.path, saved).unwrap();
        if beside == Beside::SaveThenGoodStart {
            fs.fails.lock().unwrap().clear();
        }
        if matches!(beside, Beside::SaveThenStart | Beside::SaveThenGoodStart) {
            boot(v, fs).await;
        }
        self.answers_again(v, reported).await;
        poll(v).await;
        self.on_disk = std::fs::read_to_string(&self.path).unwrap();
        for (line, words) in [(self.child(), &self.words), (line, &of_user)] {
            let in_holon = v.store.lock().unwrap().get(&line).cloned();
            assert_eq!(in_holon.map(|b| b.content).as_ref(), Some(words));
            assert!(
                self.on_disk.contains(&format!("* {words}\n")),
                "{words:?} is not in the file: {}",
                self.on_disk
            );
        }
        self.base = self.words.clone();
    }

    /// Holon has nothing to write while both files hold the line. After the cut
    /// the page takes the line, and its file gets Holon's own form of it.
    async fn take_line(&mut self, v: &mut Vault, n: usize, copy: &str) {
        let line = EntityUri::block(&format!("20261225T12{n:04}l"));
        let drawer = format!(":PROPERTIES:\n:ID: {}\n:END:\n", line.id());
        let other = write_other(v, "with a line");
        let without = std::fs::read_to_string(&other).unwrap();
        std::fs::write(&other, format!("{without}* a line\n{drawer}")).unwrap();
        assert!(read(v, &other).await, "the line is refused");
        let own = std::mem::take(&mut self.on_disk);
        let copied = format!("{own}{}", copy.replace("DRAWER", &drawer));
        std::fs::write(&self.path, &copied).unwrap();
        assert!(read(v, &self.path).await, "the copy is refused");
        let child = v.store.lock().unwrap()[&self.child()].clone();
        let render = BlockDelta::Upsert {
            block: child,
            prev: None,
        };
        changed(v, &self.id, render).await;
        std::fs::write(&other, without).unwrap();
        assert!(read(v, &other).await, "the cut is refused");
        let taken = v.store.lock().unwrap()[&line].clone();
        assert_eq!(taken.parent_id, self.id, "the page did not take the line");
        assert_eq!(open_stall(v, &self.path), None, "{copy:?}");
        self.on_disk = std::fs::read_to_string(&self.path).unwrap();
        assert_eq!(
            self.on_disk,
            format!("{own}* {}\n{drawer}", taken.content),
            "{copy:?}"
        );
    }

    /// The write that finds the line gone does not take it out of the file,
    /// because nobody has told that the user deleted it. The file gets the text
    /// that Holon has when the deletion is told.
    async fn delete_during_write(
        &mut self,
        v: &mut Vault,
        fs: &CountedReads,
        n: usize,
        told: Told,
    ) {
        let [gone, added] =
            ["g", "a"].map(|kind| EntityUri::block(&format!("20261225T13{n:04}{kind}")));
        let line = format!("* to delete\n:PROPERTIES:\n:ID: {}\n:END:\n", gone.id());
        self.on_disk.push_str(&line);
        std::fs::write(&self.path, &self.on_disk).unwrap();
        assert!(read(v, &self.path).await, "the line is refused");
        self.on_disk.truncate(self.on_disk.len() - line.len());
        v.controller
            .seed_holder_from_authority(&self.id)
            .await
            .unwrap();

        let saved = format!("saved beside {n}");
        let with_line = format!("{}{line}", self.on_disk.replace(&self.words, &saved));
        std::fs::write(&self.path, with_line).unwrap();
        let removed = BlockDelta::Remove(gone.clone());
        if told == Told::First {
            v.forget(&gone);
            v.controller
                .on_block_changed(&self.id, &removed)
                .await
                .unwrap();
        } else {
            let (path, child, saved) = (self.path.clone(), self.child(), saved.clone());
            let (store, children) = (v.store.clone(), v.children.clone());
            let page = self.id.clone();
            *fs.at_read.lock().unwrap() = Some(Box::new(move |read| {
                let mut store = store.lock().unwrap();
                if read == path && store[&child].content == saved {
                    store.remove(&gone);
                    let mut children = children.lock().unwrap();
                    children.get_mut(&page).unwrap().retain(|c| *c != gone);
                }
            }));
        }
        let line = Block::new_text(added.clone(), self.id.clone(), format!("added {n}"));
        v.put(line.clone());
        let line = BlockDelta::Upsert {
            block: line,
            prev: Some(self.child()),
        };
        let written = v.controller.on_block_changed(&self.id, &line).await;
        *fs.at_read.lock().unwrap() = None;
        if told == Told::Late {
            poll(v).await;
            v.controller
                .re_render_all_tracked(&HashSet::new())
                .await
                .unwrap();
        }
        if told != Told::First {
            assert_says_why(&refused_write(v, &self.path), &self.path);
            reads_nothing_again(v, fs).await;
        }
        let child = v.store.lock().unwrap()[&self.child()].clone();
        assert_eq!(child.content, saved, "the save is not read in");
        let ingested = BlockDelta::Upsert {
            block: child,
            prev: None,
        };
        for delta in [Some(ingested), (told != Told::First).then_some(removed)] {
            let Some(delta) = delta else { continue };
            v.controller
                .on_block_changed(&self.id, &delta)
                .await
                .unwrap();
        }
        let own = self.on_disk.replace(&self.words, &saved);
        self.on_disk = std::fs::read_to_string(&self.path).unwrap();
        let id = added.id();
        assert_eq!(
            self.on_disk,
            format!("{own}* added {n}\n:PROPERTIES:\n:ID: {id}\n:END:\n"),
            "the file has not the text that Holon has"
        );
        assert_eq!(
            written.is_err(),
            told != Told::First,
            "the write that found the line gone: {written:?}"
        );
        self.words = saved;
        self.base = self.words.clone();
    }

    async fn make_line(&mut self, v: &mut Vault) {
        let notes = EntityUri::block(DOC_ID);
        self.undo = v.docs.by_id.lock().unwrap()[&self.id].clone();
        let line = Block::new_text(self.id.clone(), notes.clone(), "a line now");
        v.put(line.clone());
        self.is_line = true;
        self.owed_as_line = self.foreign && self.owes;
        changed(
            v,
            &notes,
            BlockDelta::Upsert {
                block: line,
                prev: None,
            },
        )
        .await;
    }

    async fn make_page(&mut self, v: &mut Vault) {
        let before = v.disclosures.calls().len();
        self.turn_into_page(v).await;
        let notes = std::fs::read_to_string(&v.path).unwrap();
        assert!(
            !notes.contains(self.id.id()),
            "the page stands in the file that held its line: {notes}"
        );
        self.is_page_again(v, before);
    }

    /// The write of `Notes` needs no answer of the old file. The page itself
    /// waits for its file, with a notice.
    async fn make_page_unanswered(&mut self, v: &mut Vault, fs: &CountedReads, fails: Answer) {
        let before = v.disclosures.calls().len();
        fs.fails.lock().unwrap().insert(self.path.clone(), fails);
        self.leave_notes(v).await;
        let notes = std::fs::read_to_string(&v.path).unwrap();
        assert!(
            !notes.contains(self.id.id()),
            "the page stands in the file that held its line: {notes}"
        );
        if let Err(e) = self.begin_page(v).await {
            assert!(format!("{e:#}").contains("Holon tries again"), "{e:#}");
        }
        v.controller
            .drive_writeback_net()
            .await
            .expect("the file of one page stops the write-back");
        for _ in 0..POLLS {
            poll(v).await;
        }
        // Nothing waits for a file that has the text of the page.
        let waits = self.refused || !self.has_words_of_holon();
        if fails == Answer::NoRead && waits {
            open_stall(v, &self.path).expect("no notice for a file that gives no answer");
        }
        fs.fails.lock().unwrap().clear();
        poll(v).await;
        self.is_page_again(v, before);
    }

    /// Each line the user wrote in `Notes` is in Holon, or stands in a file
    /// that a notice names.
    async fn make_page_beside_save(&mut self, v: &mut Vault, n: usize, line: UserLine) {
        let before = v.disclosures.calls().len();
        let notes = std::fs::read_to_string(&v.path).unwrap();
        let words = format!("a line of the user {n}");
        let saved = match line {
            UserLine::New => format!("{notes}* {words}\n"),
            UserLine::Changed => notes.replace("* a line now\n", &format!("* {words}\n")),
        };
        assert_ne!(saved, notes, "no line in {notes}");
        std::fs::write(&v.path, saved).unwrap();
        self.turn_into_page(v).await;
        let path = v.path.clone();
        read(v, &path).await;
        let notes = std::fs::read_to_string(&v.path).unwrap();
        let notices = v.disclosures.calls().split_off(before);
        let in_files: Vec<(PathBuf, String)> = std::fs::read_dir(v.path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|p| p.is_file())
            .map(|p| (p.clone(), std::fs::read_to_string(p).unwrap()))
            .collect();
        println!("beside a save: {notices:#?}\n{in_files:#?}");
        let in_holon = v.store.lock().unwrap().values().any(|b| b.content == words);
        let named = in_files.iter().any(|(path, text)| {
            let path = path.to_str().unwrap();
            let kept = format!("kept in {path}");
            text.contains(&words)
                && notices
                    .iter()
                    .any(|n| is_about(n, path) || n.ends_with(&kept))
        });
        assert!(in_holon || named, "{words:?} is lost: {notes}");
        self.is_page_again(v, before);
    }

    async fn turn_into_page(&mut self, v: &mut Vault) {
        self.leave_notes(v).await;
        self.begin_page(v).await.unwrap();
        v.controller.drive_writeback_net().await.unwrap();
    }

    async fn leave_notes(&mut self, v: &mut Vault) {
        v.put(self.undo.clone());
        self.is_line = false;
        let line = BlockDelta::Remove(self.id.clone());
        changed(v, &EntityUri::block(DOC_ID), line).await;
    }

    async fn begin_page(&mut self, v: &mut Vault) -> anyhow::Result<()> {
        v.controller.seed_holder_from_authority(&self.id).await?;
        let page = BlockDelta::Upsert {
            block: self.undo.clone(),
            prev: None,
        };
        v.controller.on_block_changed(&self.id, &page).await?;
        Ok(())
    }

    fn is_page_again(&mut self, v: &Vault, before: usize) {
        self.follow_title(v);
        // Nothing of the page is in a file with the text of another page.
        if self.refused || self.foreign {
            self.owes = true;
            return;
        }
        let notices = v.disclosures.calls().split_off(before);
        self.settled(v, &notices);
    }

    fn lose(&mut self) {
        std::fs::remove_file(&self.path).unwrap();
        self.on_disk.clear();
        self.refused = false;
        self.foreign = false;
    }

    async fn save_other(&mut self, v: &mut Vault, of: usize, w: u8) {
        self.on_disk = text(of, Text::Line(w));
        std::fs::write(&self.path, &self.on_disk).unwrap();
        assert!(
            read(v, &self.path).await,
            "Holon refused {:?}",
            self.on_disk
        );
        // A page that became a line has no file of its own, so nothing waits.
        self.unconfirmed = self.refused && !self.is_line;
        self.refused = false;
        self.foreign = true;
        self.foreign_since = self.fs.starts();
        self.foreign_as_line = self.is_line;
    }

    /// The words of a line are in the file of `Notes`, so after a start nothing
    /// of the line waits for its old file.
    fn waits_in_no_file(&mut self, v: &Vault) {
        let notes = std::fs::read_to_string(&v.path).unwrap();
        assert!(notes.contains(&self.words), "{:?}: {notes}", self.words);
        self.owes = false;
    }

    /// The change is in the file, or the user has a notice that it is not.
    async fn edit(&mut self, v: &mut Vault, w: u8) {
        let mut line = v.store.lock().unwrap()[&self.child()].clone();
        line.content = format!("holon {w}");
        self.words = line.content.clone();
        let copies = self.copies().concat();
        self.repeats_copy_in = copies
            .contains(&format!("* {}\n", self.words))
            .then(|| self.fs.starts());
        // `put` would move the line behind its siblings.
        v.store
            .lock()
            .unwrap()
            .insert(line.id.clone(), line.clone());
        let block = BlockDelta::Upsert {
            block: line,
            prev: None,
        };
        if self.is_line {
            changed(v, &EntityUri::block(DOC_ID), block).await;
            let notes = std::fs::read_to_string(&v.path).unwrap();
            assert!(notes.contains(&self.words), "{notes}");
            return;
        }
        if self.has_text_of_another_page() {
            v.controller
                .seed_holder_from_authority(&self.id)
                .await
                .unwrap();
            let e = v
                .controller
                .on_block_changed(&self.id, &block)
                .await
                .expect_err("Holon wrote a page over the text of another page");
            assert!(format!("{e:#}").contains("was not ingested"), "{e:#}");
            v.controller.drive_writeback_net().await.unwrap();
        } else {
            changed(v, &self.id, block).await;
        }
        self.owes = self.foreign || self.refused;
        if !self.owes {
            self.settled(v, &[]);
        }
    }

    fn has_words_of_holon(&self) -> bool {
        self.on_disk.contains(&format!("* {}\n", self.words))
    }

    fn has_words_of_base(&self) -> bool {
        self.on_disk.contains(self.id.id()) && self.on_disk.contains(&format!("* {}\n", self.base))
    }

    fn first_edit_after_a_start(&self) -> bool {
        self.foreign && !self.owes && self.foreign_since < self.fs.starts()
    }

    fn a_page_again_after_a_start(&self) -> Option<&'static str> {
        let card = if self.foreign_as_line {
            "#2467"
        } else {
            "#2440"
        };
        self.first_edit_after_a_start().then_some(card)
    }

    fn has_text_of_another_page(&self) -> bool {
        self.refused && !self.on_disk.contains(self.id.id())
    }

    fn child(&self) -> EntityUri {
        EntityUri::block(&format!("{}c", self.id.id()))
    }

    /// The texts of the conflict copies of the file, under each of its names.
    fn copies(&self) -> Vec<String> {
        std::fs::read_dir(self.path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|p| {
                std::iter::once(&self.path)
                    .chain(&self.old_paths)
                    .any(|path| holon_core::conflict_copy::is_copy_of(p, path))
            })
            .map(|p| std::fs::read_to_string(p).unwrap())
            .collect()
    }

    /// Nothing the user or Holon wrote is lost.
    fn check(&self, v: &Vault) {
        let store = v.store.lock().unwrap();
        let row = &store[&self.id];
        assert_eq!(row.is_page(), !self.is_line, "{row:?}");
        let child = &store[&self.child()];
        assert_eq!(child.content, self.words, "the line of the page in Holon");
        let file = if self.on_disk.is_empty() {
            assert!(!self.path.exists(), "Holon wrote the file of a line");
            String::new()
        } else {
            std::fs::read_to_string(&self.path).unwrap_or_else(|e| {
                let dir = std::fs::read_dir(v.path.parent().unwrap()).unwrap();
                let files: Vec<_> = dir.map(|f| f.unwrap().file_name()).collect();
                panic!("{}: {e}, the files are {files:?}", self.path.display())
            })
        };
        assert_eq!(file, self.on_disk, "Holon wrote over the user's text");
        let notice = open_stall(v, &self.path);
        if self.foreign && (self.owes || self.unconfirmed) {
            let notice = notice.expect("no notice for a page that waits");
            let holon = if self.unconfirmed {
                "changes in Holon may not be in the file"
            } else {
                "a change in Holon is not in the file"
            };
            for part in ["the text of the file is not in Holon", holon] {
                assert!(notice.contains(part), "{part:?} is not in {notice:?}");
            }
        } else {
            assert_eq!(notice, None, "a notice for a page that does not wait");
        }
        if !self.is_line {
            assert!(
                self.has_words_of_holon()
                    || self.foreign
                    || (self.refused && v.disclosures.calls().iter().any(|n| self.is_named_in(n))),
                "Holon has {:?}, the file of the page has {}",
                self.words,
                self.on_disk
            );
        }
        let refusal = open_refusal(v, &self.path);
        assert_eq!(
            refusal.is_some(),
            self.refused,
            "the notice of a refused text: {refusal:?}"
        );
        let copies = self.copies();
        for saved in &self.saved_as_line {
            assert!(
                copies.contains(saved),
                "a saved text stands in no copy: {saved:?}, copies {copies:?}"
            );
        }
    }
}

/// The notice that says why the file at `path` and Holon do not agree.
fn open_stall(v: &Vault, path: &Path) -> Option<String> {
    open_notice(v, path, "stalled", "resumed")
}

/// The notice that Holon could not take the text of the file at `path`.
fn open_refusal(v: &Vault, path: &Path) -> Option<String> {
    open_notice(v, path, "refused", "recovered")
}

fn refused_write(v: &Vault, path: &Path) -> String {
    open_stall(v, path).expect("no notice for a write that is refused")
}

/// The person reads which file, that nothing is lost, and what to do, before
/// the text for the developer.
fn assert_says_why(notice: &str, path: &Path) {
    let (words, cause) = notice.split_once(" Cause: ").expect("no cause");
    for part in [
        &format!("Holon did not write {}: ", path.display()),
        "Nothing is lost",
        "Holon tries again when you change the file or the page",
    ] {
        assert!(words.contains(part), "{part:?} is not in {words:?}");
    }
    assert!(!words.contains("ADR"), "{words}");
    assert!(cause.contains("UNGROUNDED WRITE-BACK REMOVAL"), "{cause}");
}

fn open_notice(v: &Vault, path: &Path, begin: &str, end: &str) -> Option<String> {
    let begin = format!("{begin} {}: ", path.display());
    let end = format!("{end} {}", path.display());
    let calls = v.disclosures.calls_since_the_start();
    let last = calls
        .iter()
        .rfind(|c| c.starts_with(&begin) || **c == end)?;
    (*last != end).then(|| last.clone())
}

async fn poll(v: &mut Vault) {
    tokio::time::sleep(CATCH_UP_BACKOFF).await;
    v.controller.poll_external_changes().await.unwrap();
}

/// The ids and paths of three new pages.
fn three(v: &Vault, kind: &str, n: usize) -> [(EntityUri, PathBuf); 3] {
    ["a", "b", "c"].map(|k| {
        let title = format!("{kind}{n}{k}");
        (
            EntityUri::block(&title),
            v.path.with_file_name(format!("{title}.org")),
        )
    })
}

async fn new_files(v: &mut Vault, fs: &CountedReads, n: usize, fails: Answer) {
    let files = three(v, "File", n);
    for (id, path) in &files {
        let id = id.id();
        let text = format!(
            ":PROPERTIES:\n:ID: {id}\n:END:\n#+TITLE: {id}\n* new\n:PROPERTIES:\n:ID: \
             {id}l\n:END:\n"
        );
        std::fs::write(path, text).unwrap();
    }
    let in_holon = |v: &Vault| {
        let store = v.store.lock().unwrap();
        files.each_ref().map(|(id, _)| store.contains_key(id))
    };
    fs.fails.lock().unwrap().insert(files[1].1.clone(), fails);
    for _ in 0..POLLS {
        poll(v).await;
    }
    let read = in_holon(v);
    assert!(read[0] && read[2], "the walk stops at a file: {read:?}");
    if !read[1] {
        open_stall(v, &files[1].1).expect("no notice for a new file that gives no answer");
    }
    fs.fails.lock().unwrap().clear();
    poll(v).await;
    assert_eq!(in_holon(v), [true; 3], "a file that answers again");
    assert_eq!(open_stall(v, &files[1].1), None);
}

async fn new_pages(v: &mut Vault, fs: &CountedReads, n: usize, fails: Answer) {
    let pages = three(v, "Page", n);
    for (id, _) in &pages {
        let mut row = Block::new_text(id.clone(), EntityUri::no_parent(), id.id());
        row.set_page(true);
        v.put(row);
        let line = EntityUri::block(&format!("{}l", id.id()));
        v.put(Block::new_text(line, id.clone(), "new"));
    }
    let on_disk = || pages.each_ref().map(|(_, path)| path.exists());
    fs.fails.lock().unwrap().insert(pages[1].1.clone(), fails);
    v.controller.materialize_missing_page_files().await.unwrap();
    let written = on_disk();
    assert!(
        written[0] && written[2],
        "the pass stops at a page: {written:?}"
    );
    for _ in 0..POLLS {
        poll(v).await;
    }
    if !on_disk()[1] {
        open_stall(v, &pages[1].1).expect("no notice for a page without its file");
    }
    fs.fails.lock().unwrap().clear();
    poll(v).await;
    assert_eq!(on_disk(), [true; 3], "a path that answers again");
    assert_eq!(open_stall(v, &pages[1].1), None);
}

/// Each page gets the file of its new name and keeps its line; the old files
/// are gone.
async fn new_names(v: &mut Vault, fs: &Arc<CountedReads>, n: usize, fails: Answer, again: Again) {
    let old = three(v, "Before", n);
    let new = three(v, "After", n);
    let save = |extra: &str| {
        for (id, path) in &old {
            let id = id.id();
            let text = format!(
                ":PROPERTIES:\n:ID: {id}\n:END:\n#+TITLE: {id}\n* named\n:PROPERTIES:\n:ID: \
                 {id}l\n{extra}:END:\n"
            );
            std::fs::write(path, text).unwrap();
        }
    };
    save("");
    for (_, path) in &old {
        assert!(read(v, path).await, "a new file is refused");
    }
    save(":WIDGET_ONLY: no\n");
    for (_, path) in &old {
        assert!(!read(v, path).await, "the text is not refused");
    }
    for ((id, _), (title, _)) in old.iter().zip(&new) {
        let mut row = Block::new_text(id.clone(), EntityUri::no_parent(), title.id());
        row.set_page(true);
        v.put(row.clone());
        let block = BlockDelta::Upsert {
            block: row,
            prev: None,
        };
        changed(v, id, block).await;
    }
    let moved = || {
        let at = |i: usize| new[i].1.exists() && !old[i].1.exists();
        [at(0), at(1), at(2)]
    };
    assert_eq!(moved(), [false; 3], "a refused file moved");
    if again == Again::SavedAllFail {
        for (_, path) in &new {
            fs.fails.lock().unwrap().insert(path.clone(), fails);
        }
    } else {
        fs.fails.lock().unwrap().insert(new[1].1.clone(), fails);
    }
    save("");
    if again == Again::WhileClosed {
        boot(v, fs).await;
    } else {
        for (_, path) in &old {
            assert!(read(v, path).await, "the good text is refused");
        }
    }
    if again == Again::SavedAllFail {
        println!("{fails:?}, no path answers: {:?}", moved());
        fs.fails.lock().unwrap().retain(|path, _| *path == new[1].1);
    }
    poll(v).await;
    let first = moved();
    println!("{fails:?}, {again:?}, the second does not answer: {first:?}");
    assert!(first[0] && first[2], "the pass stops at a page: {first:?}");
    fs.fails.lock().unwrap().clear();
    poll(v).await;
    assert_eq!(moved(), [true; 3], "a path that answers again");
    for (_, path) in &new {
        let file = std::fs::read_to_string(path).unwrap();
        assert!(file.contains("* named\n"), "{file}");
    }
}

fn page_row(n: usize) -> Block {
    let id = EntityUri::block(&page_id(n));
    let mut row = Block::new_text(id, EntityUri::no_parent(), format!("Old{n}"));
    row.set_page(true);
    row
}

/// Nobody changes a file and Holon has no change: Holon reads no file.
async fn reads_nothing_again(v: &mut Vault, fs: &CountedReads) {
    v.controller.drive_writeback_net().await.unwrap();
    let known = fs.count();
    for _ in 0..3 {
        tokio::time::sleep(CATCH_UP_BACKOFF).await;
        v.controller.drive_writeback_net().await.unwrap();
    }
    assert_eq!(fs.count(), known, "Holon reads an unchanged file again");
}

/// `leave_out_known_loss`: no step that [`known_red`] names, and none of the
/// condition of
/// `a_line_copied_before_the_new_name_comes_again_is_kept` or of
/// `a_start_makes_no_second_file_for_a_page`.
async fn run(steps: &[Step], leave_out_known_loss: bool) -> Vec<Page> {
    let mut v = vault();
    let fs = Arc::new(CountedReads::default());
    v.controller = v.restart_over(fs.clone());
    let notes = v.path.clone();
    read(&mut v, &notes).await;
    let mut pages = Vec::new();
    for n in 0..PAGES {
        let row = page_row(n);
        v.put(row.clone());
        let mut page = Page {
            id: row.id.clone(),
            fs: fs.clone(),
            path: v.path.with_file_name(format!("Old{n}.org")),
            old_paths: Vec::new(),
            on_disk: String::new(),
            is_line: false,
            refused: false,
            foreign: false,
            foreign_since: 0,
            foreign_as_line: false,
            owes: false,
            owed_as_line: false,
            unconfirmed: false,
            words: String::new(),
            base: String::new(),
            repeats_copy_in: None,
            undo: row,
            saved_as_line: Vec::new(),
            old_name_removed: false,
            cut_in: None,
        };
        page.save(&mut v, n, Text::Line(0)).await;
        pages.push(page);
    }
    let mut name_taken = false;
    write_other(&v, "at the start");
    let other = v.path.with_file_name("Other.org");
    read(&mut v, &other).await;
    for (n, step) in steps.iter().enumerate() {
        let what = format!("step {n}, {step:?}");
        println!("{what}");
        fs.begin_step();
        let starts = fs.starts();
        let known = leave_out_known_loss
            .then(|| known_red(&v, &fs, &pages, &steps[..=n]))
            .flatten();
        usual(&what, async {
            match *step {
                _ if known.is_some() => println!("left out: {}", known.unwrap()),
                Step::Save(p, text) => pages[p].save(&mut v, p, text).await,
                Step::MakeLine(p) if pages[p].is_line => {}
                Step::MakeLine(p) => pages[p].make_line(&mut v).await,
                Step::MakePage(p) if !pages[p].is_line => {}
                Step::MakePage(p) => pages[p].make_page(&mut v).await,
                Step::MakePageUnanswered(p, _) if !pages[p].is_line => {}
                Step::MakePageUnanswered(p, fails) => {
                    pages[p].make_page_unanswered(&mut v, &fs, fails).await
                }
                Step::MakePageBesideSave(p, _) if !pages[p].is_line => {}
                Step::MakePageBesideSave(p, line) => {
                    pages[p].make_page_beside_save(&mut v, n, line).await
                }
                Step::SwapTexts => swap_texts(&mut v, &mut pages).await,
                Step::Lose(p) if !pages[p].is_line || pages[p].on_disk.is_empty() => {}
                Step::Lose(p) => {
                    pages[p].lose();
                    read(&mut v, &pages[p].path).await;
                }
                Step::SaveUnderNewName(p, ..)
                    if pages[p].on_disk.is_empty() || pages[p].foreign => {}
                Step::SaveUnderNewName(p, w, old) => {
                    pages[p].save_under_new_name(&mut v, p, w, old).await
                }
                Step::SaveUnanswered(p, text, fails, by) => {
                    let page = &mut pages[p];
                    page.save_unanswered(&mut v, &fs, p, text, fails, false, by)
                        .await
                }
                Step::SavedWhileClosed(p, text, fails, by) => {
                    let page = &mut pages[p];
                    page.save_unanswered(&mut v, &fs, p, text, fails, true, by)
                        .await
                }
                Step::SavedAfterStart(p, ..)
                    if pages[p].is_line || pages[p].refused || pages[p].foreign => {}
                Step::SavedAfterStart(p, w, fails) => {
                    fs.fails
                        .lock()
                        .unwrap()
                        .insert(pages[p].path.clone(), fails);
                    boot(&mut v, &fs).await;
                    fs.fails.lock().unwrap().clear();
                    pages[p].save(&mut v, p, Text::Line(w)).await;
                    // The try that ends the notice comes one backoff later.
                    poll(&mut v).await
                }
                Step::EditUnanswered(p, ..)
                    if pages[p].is_line || pages[p].refused || pages[p].foreign => {}
                Step::EditUnanswered(p, fails, at_start, by) => {
                    let page = &mut pages[p];
                    page.edit_unanswered(&mut v, &fs, n, fails, at_start, by)
                        .await
                }
                Step::EditBesideSave(p, ..)
                    if pages[p].is_line || pages[p].refused || pages[p].foreign => {}
                Step::EditBesideSave(p, fails, beside, by) => {
                    let page = &mut pages[p];
                    page.edit_beside_save(&mut v, &fs, n, fails, beside, by)
                        .await
                }
                Step::NewFiles(fails) => new_files(&mut v, &fs, n, fails).await,
                Step::NewPages(fails) => new_pages(&mut v, &fs, n, fails).await,
                Step::NewNames(fails, again) => new_names(&mut v, &fs, n, fails, again).await,
                Step::TakeLine(p, _)
                    if pages[p].is_line || pages[p].refused || pages[p].foreign => {}
                Step::TakeLine(p, form) => pages[p].take_line(&mut v, n, COPIES[form]).await,
                Step::DeleteDuringWrite(p, _)
                    if pages[p].is_line || pages[p].refused || pages[p].foreign => {}
                Step::DeleteDuringWrite(p, told) => {
                    pages[p].delete_during_write(&mut v, &fs, n, told).await
                }
                Step::TakeName if name_taken => {}
                Step::TakeName => {
                    take_name(&mut v).await;
                    name_taken = true;
                }
                Step::SaveOther { into, of, .. }
                    if into == of || !pages[of].is_line || !pages[of].on_disk.is_empty() => {}
                Step::SaveOther { into, of, words } => {
                    pages[into].save_other(&mut v, of, words).await;
                }
                Step::Edit(p, w) => pages[p].edit(&mut v, w).await,
                Step::Poll => poll(&mut v).await,
                Step::Restart if pages.iter().all(Page::has_text_of_another_page) => {
                    start_with_swapped_texts(&mut v, &fs, &mut pages).await
                }
                Step::Restart => boot(&mut v, &fs).await,
            }
        })
        .await;
        usual(
            &format!("the other pages after {what}"),
            other_pages_go_on(&mut v, n),
        )
        .await;
        if fs.starts() != starts {
            for page in &mut pages {
                page.owed_as_line = false;
                // A start compares its render of the page with the Base.
                page.unconfirmed = false;
                if page.is_line && page.foreign {
                    page.waits_in_no_file(&v);
                }
            }
        }
        for page in &mut pages {
            page.check(&v);
        }
    }
    reads_nothing_again(&mut v, &fs).await;
    pages
}

/// The card of the last of `steps`, when it is a known red. For #2430 the steps
/// of the page decide. Three are a step of a page whose file holds or held the
/// text of another page:
/// - #2440: Holon started since the file got that text, and has no edit of the
///   page yet.
/// - #2467: the same, and the page was a line when its old file got that text.
/// - #2439: the page became a line while its edit waited, and the user saved
///   the words that the file had before.
///
/// #2405: the page has an edit that waits, and the watcher says that its old
/// file is gone before it reports the new name.
///
/// #2459: the page is a line, and the last edit of it, made before the last
/// start, has the words of a conflict copy.
///
/// The others are a start at which one file gives no answer, in one of four
/// states:
/// - #2442: the file of the other page holds the text of this page.
/// - #2422: the title of the page in Holon does not follow the new name of its
///   file, whose old name was reported as removed.
/// - #2427: a new name reported like that cut a line out of the file of the
///   other page since the last start.
/// - #2435: the page got a new file name while it was a line, and an undo wrote
///   its file under the old name too. When the words of the two files differ,
///   only a save or an edit after the start is red.
fn known_red(v: &Vault, fs: &CountedReads, pages: &[Page], steps: &[Step]) -> Option<&'static str> {
    let (p, readable, fails) = match *steps.last().unwrap() {
        Step::Edit(p, _) if !pages[p].is_line => {
            return pages[p].first_edit_after_a_start().then_some("#2440");
        }
        Step::MakePage(p) if pages[p].is_line => {
            return if loses_the_edit_of_a_line(steps, p) {
                Some("#2430")
            } else if let Some(card) = pages[p].a_page_again_after_a_start() {
                Some(card)
            } else if pages[p].owed_as_line && pages[p].has_words_of_base() {
                Some("#2439")
            } else if pages[p].words != pages[p].base
                && pages[p].repeats_copy_in.is_some_and(|s| s < fs.starts())
            {
                Some("#2459")
            } else {
                None
            };
        }
        Step::MakePageUnanswered(p, _) | Step::MakePageBesideSave(p, _) if pages[p].is_line => {
            return pages[p].a_page_again_after_a_start();
        }
        Step::SaveUnderNewName(p, _, OldName::GoneThenMoved) => {
            let page = &pages[p];
            let edit_waits = page.owes && !page.is_line;
            let has_step = !page.foreign && !page.on_disk.is_empty();
            return (edit_waits && has_step).then_some("#2405");
        }
        Step::SavedWhileClosed(p, text, fails, _) => (p, matches!(text, Text::Line(_)), fails),
        Step::SavedAfterStart(p, _, fails) => (p, true, fails),
        Step::EditUnanswered(p, _, Some(fails), _) => (p, true, fails),
        Step::EditBesideSave(p, fails, Beside::StartThenSave | Beside::SaveThenStart, _) => {
            (p, true, fails)
        }
        _ => return None,
    };
    if !pages[p].is_line && pages[1 - p].foreign {
        return Some("#2442");
    }
    let title = v.store.lock().unwrap()[&pages[p].id].content.clone();
    let has_old_title = !pages[p].is_line
        && pages[p].old_name_removed
        && !pages[p].path.ends_with(format!("{title}.org"));
    let of_the_page = match steps.last() {
        Some(Step::SavedWhileClosed(..)) => format!("* {}\n", pages[p].base),
        _ => format!(":ID: {}\n", pages[p].id.id()),
    };
    let has_two_files = !pages[p].is_line
        && pages[p].on_disk.contains(&of_the_page)
        && pages[p].old_paths.iter().any(|old| {
            *old != pages[p].path
                && std::fs::read_to_string(old).is_ok_and(|text| text.contains(&of_the_page))
        });
    let other = &pages[1 - p];
    let reads_no_cut = fails == Answer::NoRead && !other.is_line;
    if readable && has_old_title {
        Some("#2422")
    } else if readable && has_two_files {
        Some("#2435")
    } else if reads_no_cut && other.cut_in == Some(fs.starts()) {
        Some("#2427")
    } else {
        None
    }
}

/// The state of `a_line_edited_beside_a_file_that_came_back_keeps_the_edit`:
/// the line `p` has an edit from after the loss of its file, the file came back
/// refused before the last start, and the user saved a good text since.
fn loses_the_edit_of_a_line(steps: &[Step], p: usize) -> bool {
    #[derive(Clone, Copy, Default)]
    struct Line {
        lost: bool,
        edited: bool,
        refused: bool,
        started: bool,
        saved: bool,
    }
    let mut line = None;
    for &step in &steps[..steps.len() - 1] {
        let Some(at) = &mut line else {
            line = matches!(step, Step::MakeLine(q) if q == p).then(Line::default);
            continue;
        };
        match step {
            Step::Lose(q) if q == p => {
                *at = Line {
                    lost: true,
                    edited: at.edited,
                    ..Line::default()
                }
            }
            Step::Edit(q, _) if q == p => at.edited |= at.lost,
            Step::Save(q, Text::Unreadable) if q == p => {
                at.refused = at.lost;
                at.saved = false;
            }
            Step::Save(q, Text::Line(_)) if q == p => {
                at.saved = at.started;
                at.refused &= at.started;
            }
            Step::MakePage(q) if q == p => line = None,
            Step::Restart
            | Step::SavedWhileClosed(..)
            | Step::SavedAfterStart(..)
            | Step::EditUnanswered(_, _, Some(_), _) => {
                at.started = at.refused;
                at.saved = false;
            }
            _ => {}
        }
    }
    line.is_some_and(|at| at.edited && at.saved)
}

fn check(steps: &[Step]) -> Vec<Page> {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run(steps, false))
}

fn step() -> impl Strategy<Value = Step> {
    let text = prop_oneof![Just(Text::Unreadable), (0u8..3).prop_map(Text::Line),];
    let fails = prop_oneof![Just(Answer::NoRead), Just(Answer::NoStat)];
    let by = prop_oneof![Just(Reported::Poll), Just(Reported::Watcher)];
    prop_oneof![
        5 => (0..PAGES, text.clone()).prop_map(|(p, t)| Step::Save(p, t)),
        3 => (0..PAGES).prop_map(Step::MakeLine),
        2 => (0..PAGES).prop_map(Step::MakePage),
        1 => (0..PAGES, fails.clone()).prop_map(|(p, f)| Step::MakePageUnanswered(p, f)),
        1 => (0..PAGES).prop_map(|p| Step::MakePageBesideSave(p, UserLine::New)),
        3 => (0..PAGES, 0u8..3).prop_map(|(p, w)| Step::Edit(p, w)),
        3 => (0..PAGES).prop_map(Step::Lose),
        2 => (0..PAGES, 0u8..3, prop::sample::select(&OLD_NAMES[..]))
            .prop_map(|(p, w, old)| Step::SaveUnderNewName(p, w, old)),
        3 => (0..PAGES, 0..PAGES, 0u8..3)
            .prop_map(|(into, of, words)| Step::SaveOther { into, of, words }),
        1 => (0..PAGES, text.clone(), fails.clone(), by.clone())
            .prop_map(|(p, t, f, by)| Step::SaveUnanswered(p, t, f, by)),
        1 => (0..PAGES, text, fails.clone(), by.clone())
            .prop_map(|(p, t, f, by)| Step::SavedWhileClosed(p, t, f, by)),
        1 => (0..PAGES, 0u8..3, fails.clone()).prop_map(|(p, w, f)| Step::SavedAfterStart(p, w, f)),
        1 => (fails.clone(), prop::sample::select(&AGAIN[..]))
            .prop_map(|(f, again)| Step::NewNames(f, again)),
        2 => (0..PAGES, fails.clone(), prop::option::of(fails.clone()), by.clone())
            .prop_map(|(p, f, start, by)| Step::EditUnanswered(p, f, start, by)),
        2 => (0..PAGES, fails.clone(), prop::sample::select(&BESIDE[..]), by)
            .prop_map(|(p, f, beside, by)| Step::EditBesideSave(p, f, beside, by)),
        1 => fails.clone().prop_map(Step::NewFiles),
        1 => fails.prop_map(Step::NewPages),
        2 => (0..PAGES, 0..COPIES.len()).prop_map(|(p, form)| Step::TakeLine(p, form)),
        2 => (0..PAGES, prop::sample::select(&TOLD[..]))
            .prop_map(|(p, told)| Step::DeleteDuringWrite(p, told)),
        1 => Just(Step::TakeName),
        1 => Just(Step::Poll),
        1 => Just(Step::Restart),
    ]
}

/// The user edits a page in Holon, perhaps while its file is refused, turns it
/// into a line, saves its old file and undoes the line. Single steps give this
/// order in less than one of a hundred cases.
fn undone_line() -> impl Strategy<Value = Vec<Step>> {
    let restart = || prop::option::of(Just(Step::Restart));
    (0..PAGES, any::<bool>(), restart(), 0u8..3, restart()).prop_map(
        |(p, refused, before, saved, after)| {
            let refusal = refused.then_some(Step::Save(p, Text::Unreadable));
            let save = Some(Step::Save(p, Text::Line(saved)));
            [
                refusal,
                Some(Step::Edit(p, 7)),
                Some(Step::MakeLine(p)),
                before,
                save,
                after,
                Some(Step::MakePage(p)),
            ]
            .into_iter()
            .flatten()
            .collect()
        },
    )
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let part = prop_oneof![9 => step().prop_map(|s| vec![s]), 1 => undone_line()];
    prop::collection::vec(part, 1..10).prop_map(|parts| without_known_red(&parts.concat()))
}

/// `steps` with a restart before the first save, move or refused write of a
/// file with a new name, when the old name was reported as removed (#2387):
/// Holon still compares the file with its text under the old name.
fn without_known_red(steps: &[Step]) -> Vec<Step> {
    let mut named = [false; PAGES];
    let mut out = Vec::new();
    for &step in steps {
        let removed = matches!(step, Step::SaveUnderNewName(.., OldName::Removed));
        let compares = |p| {
            step.saves_file_of(p) || matches!(step, Step::EditUnanswered(q, _, None, _) if q == p)
        };
        if !removed && (0..PAGES).any(|p| named[p] && compares(p)) {
            out.push(Step::Restart);
            named = [false; PAGES];
        }
        for p in (0..PAGES).filter(|p| step.saves_file_of(*p)) {
            named[p] = removed;
        }
        if matches!(step, Step::Restart) {
            named = [false; PAGES];
        }
        out.push(step);
    }
    out
}

#[test]
fn an_old_page_file_that_reads_again_stops_no_other_page() {
    check(&[
        Step::MakeLine(0),
        Step::Save(0, Text::Unreadable),
        Step::Save(0, Text::Line(1)),
    ]);
}

#[test]
fn an_old_page_file_that_reads_again_after_a_restart_stops_no_other_page() {
    check(&[
        Step::MakeLine(0),
        Step::Save(0, Text::Unreadable),
        Step::Restart,
        Step::Save(0, Text::Line(1)),
        Step::Restart,
    ]);
}

#[test]
fn an_old_page_file_that_reads_again_after_a_restart_is_read_once() {
    let steps = [
        Step::MakeLine(0),
        Step::Save(0, Text::Unreadable),
        Step::Restart,
        Step::Save(0, Text::Line(1)),
        Step::Save(0, Text::Unreadable),
    ];
    check(&steps[..4]);
    check(&steps);
}

#[test]
fn a_line_that_is_a_page_again_keeps_the_text_of_its_old_file() {
    let line_then_page = |between: &[Step]| {
        let steps = [&[Step::MakeLine(0)], between, &[Step::MakePage(0)]].concat();
        check(&steps);
    };
    let unreadable = Step::Save(0, Text::Unreadable);
    let changed = Step::Save(0, Text::Line(1));
    line_then_page(&[changed]);
    line_then_page(&[unreadable, changed]);
    line_then_page(&[unreadable, Step::Restart, changed]);
    line_then_page(&[unreadable, changed, Step::Restart]);
}

#[test]
fn an_edit_that_waited_is_in_the_file_when_the_line_is_a_page_again() {
    let waits = [
        Step::Save(0, Text::Unreadable),
        Step::Edit(0, 7),
        Step::MakeLine(0),
        Step::Save(0, Text::Line(0)),
    ];
    let undo = Step::MakePage(0);
    check(&[&waits[..], &[undo]].concat());
    check(&[&waits[..], &[undo, Step::Restart]].concat());
    check(&[&waits[..], &[Step::Restart, undo]].concat());
}

/// The user makes the edit again that the text of the file replaced, before
/// Holon has rendered that text.
#[test]
fn the_same_edit_after_a_save_is_in_the_file() {
    let edit = Step::Edit(1, 7);
    let save = Step::Save(1, Text::Line(0));
    check(&[edit, save, edit]);
    check(&[Step::Save(1, Text::Unreadable), edit, save, edit]);
    let line = [edit, Step::MakeLine(1), save, Step::MakePage(1)];
    check(&[line, line].concat());
}

/// Holon reads a file with a new name before the write-back net owns it.
#[test]
fn the_same_edit_after_a_save_under_a_new_name_is_in_the_file() {
    let edit = Step::Edit(1, 7);
    for old in OLD_NAMES {
        let renamed = Step::SaveUnderNewName(1, 0, old);
        check(&[edit, renamed, Step::Poll, edit]);
        check(&[edit, renamed, Step::Poll, renamed, Step::Poll, edit]);
    }
}

#[test]
fn a_page_with_a_new_name_keeps_it_and_its_text() {
    let refused = Step::Save(0, Text::Unreadable);
    let late = Step::SaveUnanswered(0, Text::Unreadable, Answer::NoRead, Reported::Poll);
    let edit = Step::Edit(0, 7);
    let line = Step::MakeLine(0);
    let save = Step::Save(0, Text::Line(0));
    let page = Step::MakePage(0);
    for old in OLD_NAMES {
        let named = |w| Step::SaveUnderNewName(0, w, old);
        let start = [named(0), Step::Restart];
        let closed = |w| Step::SavedWhileClosed(0, Text::Line(w), Answer::NoRead, Reported::Poll);
        check(&[named(0), edit, line, save, page]);
        check(&[named(0), edit, line, save, Step::Restart, page]);
        check(&[&start[..], &[edit, line, save, Step::Restart, page]].concat());
        check(&[&start[..], &[closed(0)]].concat());
        check(&[&start[..], &[closed(2)]].concat());
        check(&[&start[..], &[refused, edit, line, save, page]].concat());
        check(&[&start[..], &[late, edit, line, save, page]].concat());
        check(&[named(1), named(0)]);
        check(&[named(1), named(2)]);
    }
}

#[test]
fn a_file_moved_after_a_refused_save_keeps_its_new_name() {
    let pages = check(&[
        Step::Save(0, Text::Unreadable),
        Step::SaveUnderNewName(0, 0, OldName::Moved),
    ]);
    assert!(pages[0].path.ends_with("New0.org"), "{:?}", pages[0].path);
}

/// The stat of the refused file fails too, so Holon has no record of the
/// refusal.
#[test]
fn a_file_removed_after_an_unrecorded_refusal_keeps_its_new_name() {
    for fails in [Answer::NoRead, Answer::NoStat] {
        let pages = check(&[
            Step::SaveUnanswered(0, Text::Unreadable, fails, Reported::Poll),
            Step::SaveUnderNewName(0, 0, OldName::Removed),
        ]);
        assert!(pages[0].path.ends_with("New0.org"), "{:?}", pages[0].path);
    }
}

/// The words are kept when Holon undoes the new name.
#[test]
fn a_file_moved_after_a_refused_save_keeps_its_text() {
    let refused = Step::Save(0, Text::Unreadable);
    for w in [0, 2] {
        let moved = Step::SaveUnderNewName(0, w, OldName::Moved);
        check(&[refused, moved, Step::Poll, Step::Restart]);
        for page in 0..PAGES {
            let all_files = Step::EditUnanswered(page, Answer::NoRead, None, Reported::Poll);
            check(&[refused, moved, all_files, Step::Restart]);
            check(&[refused, moved, all_files, Step::Save(0, Text::Line(1))]);
        }
        check(&[
            refused,
            moved,
            Step::Edit(0, 7),
            Step::Save(0, Text::Line(1)),
            Step::Restart,
        ]);
        check(&[refused, moved, refused, moved]);
        check(&[
            refused,
            moved,
            Step::Edit(0, 7),
            Step::MakeLine(0),
            Step::Save(0, Text::Line(0)),
            Step::MakePage(0),
            Step::Restart,
        ]);
    }
}

#[test]
fn a_line_deleted_after_a_file_was_moved_is_not_in_the_file() {
    for told in [Told::First, Told::Late] {
        check(&[
            Step::Save(0, Text::Unreadable),
            Step::SaveUnderNewName(0, 0, OldName::Moved),
            Step::DeleteDuringWrite(0, told),
        ]);
    }
}

#[test]
fn a_line_copied_before_the_new_name_comes_again_is_kept() {
    check(&[
        Step::Save(0, Text::Unreadable),
        Step::SaveUnderNewName(0, 0, OldName::Moved),
        Step::TakeLine(0, 0),
    ]);
}

/// A line is gone from Holon and no deletion is known, so a write is refused.
/// The user changes the file, as the notice says.
#[tokio::test]
async fn a_refused_write_is_tried_again_when_the_user_changes_the_file() {
    let mut v = vault();
    let (path, notes) = (v.path.clone(), EntityUri::block(DOC_ID));
    read(&mut v, &path).await;
    let whole = std::fs::read_to_string(&path).unwrap();
    v.forget(&EntityUri::block(SECOND_LINE));
    v.controller
        .seed_holder_from_authority(&notes)
        .await
        .unwrap();
    let line = Block::new_text(EntityUri::block("20261225T140001a"), notes.clone(), "added");
    v.put(line.clone());
    let line = BlockDelta::Upsert {
        block: line,
        prev: Some(EntityUri::block(WITNESS_LINE)),
    };
    v.controller
        .on_block_changed(&notes, &line)
        .await
        .expect_err("the write deletes a line of the file");
    assert_says_why(&refused_write(&v, &path), &path);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), whole);

    std::fs::write(&path, whole.replace("Buy milk", "Buy bread")).unwrap();
    assert!(read(&mut v, &path).await, "the save is refused");
    poll(&mut v).await;
    let file = std::fs::read_to_string(&path).unwrap();
    assert!(
        file.contains("* Buy bread\n") && file.contains("* added\n"),
        "a change is not in the file: {file}, {:?}",
        v.disclosures.calls()
    );
    assert_eq!(open_stall(&v, &path), None);
}

/// What the user did in the file, and what is back in Holon after the read.
#[derive(Clone, Copy, Debug)]
enum Back {
    /// Holon deleted one line and the user the other one.
    BothLines,
    DeletedLine,
    OldWords,
}

/// A line comes back in Holon after a read. `told`: the write-back hears of the
/// read before that.
#[tokio::test]
async fn a_line_that_is_back_in_holon_after_a_read_is_in_the_file() {
    let mut reds = Vec::new();
    for back in [Back::BothLines, Back::DeletedLine, Back::OldWords] {
        for told in [false, true] {
            let mut v = vault();
            let (path, notes) = (v.path.clone(), EntityUri::block(DOC_ID));
            let [first, second] = [WITNESS_LINE, SECOND_LINE].map(EntityUri::block);
            read(&mut v, &path).await;
            let row = |v: &Vault, id: &EntityUri, prev| BlockDelta::Upsert {
                block: v.store.lock().unwrap()[id].clone(),
                prev,
            };
            v.store.lock().unwrap().get_mut(&second).unwrap().content = "Call now".into();
            let edit = row(&v, &second, Some(first.clone()));
            changed(&mut v, &notes, edit).await;
            let whole = std::fs::read_to_string(&path).unwrap();
            assert!(whole.contains("* Call now\n"), "RIG: {whole}");
            let store = v.store.lock().unwrap().clone();
            let children = v.children.lock().unwrap().clone();

            let mut late = Vec::new();
            if let Back::BothLines = back {
                v.forget(&second);
                late.push(BlockDelta::Remove(second.clone()));
            }
            let saved = match back {
                Back::OldWords => whole.replace("Buy milk", "Buy bread"),
                Back::BothLines | Back::DeletedLine => {
                    let from = whole.find("* Buy milk").unwrap();
                    let to = whole.find("* Call now").unwrap();
                    format!("{}{}", &whole[..from], &whole[to..])
                }
            };
            std::fs::write(&path, saved).unwrap();
            assert!(read(&mut v, &path).await, "the save is refused");
            late.push(match back {
                Back::OldWords => row(&v, &first, None),
                Back::BothLines | Back::DeletedLine => BlockDelta::Remove(first.clone()),
            });
            if told {
                tell(&mut v, &notes, std::mem::take(&mut late)).await;
            }
            *v.store.lock().unwrap() = store;
            *v.children.lock().unwrap() = children;
            late.push(row(&v, &first, None));
            if let Back::BothLines = back {
                late.push(row(&v, &second, Some(first)));
            }
            tell(&mut v, &notes, late).await;
            read(&mut v, &path).await;
            poll(&mut v).await;
            let file = std::fs::read_to_string(&path).unwrap();
            if file != whole {
                reds.push(format!("{back:?}, told {told}: {file}"));
            }
        }
    }
    assert!(reds.is_empty(), "the file is old: {reds:#?}");
}

async fn tell(v: &mut Vault, doc: &EntityUri, changes: Vec<BlockDelta>) {
    let changes: Vec<_> = changes.into_iter().map(|d| (doc.clone(), d)).collect();
    for (_, told) in v.controller.on_block_changed_coalesced(&changes).await {
        told.unwrap();
    }
    v.controller.drive_writeback_net().await.unwrap();
}

/// The user copies a line into the file of a page, gives the page a new name in
/// Holon, and then cuts the line from the first file.
#[tokio::test]
#[ignore = "known red: #2420"]
async fn a_page_with_a_new_name_keeps_the_line_copied_into_its_file() {
    let mut v = vault();
    let notes = v.path.clone();
    read(&mut v, &notes).await;
    let line = "* a line\n:PROPERTIES:\n:ID: 20261225T120001l\n:END:\n";
    let other = write_other(&v, "without the line");
    let cut = std::fs::read_to_string(&other).unwrap();
    std::fs::write(&other, format!("{cut}{line}")).unwrap();
    assert!(read(&mut v, &other).await, "the line is refused");
    let own = std::fs::read_to_string(&notes).unwrap();
    std::fs::write(&notes, format!("{own}{line}")).unwrap();
    assert!(read(&mut v, &notes).await, "the copy is refused");

    let id = EntityUri::block(DOC_ID);
    let mut row = Block::new_text(id.clone(), EntityUri::no_parent(), "Renamed");
    row.set_page(true);
    v.put(row.clone());
    let block = BlockDelta::Upsert {
        block: row,
        prev: None,
    };
    changed(&mut v, &id, block).await;
    let renamed = notes.with_file_name("Renamed.org");
    assert!(renamed.exists() && !notes.exists(), "RIG: no new name");
    std::fs::write(&other, cut).unwrap();
    assert!(read(&mut v, &other).await, "the cut is refused");

    let file = std::fs::read_to_string(&renamed).unwrap();
    assert!(file.contains("* a line\n"), "the line is lost: {file}");
}

#[test]
#[ignore = "known red: #2387"]
fn a_save_after_a_save_under_a_new_name_is_in_holon() {
    for words in [0, 2] {
        for save in [
            Step::Save(1, Text::Line(words)),
            Step::SaveUnderNewName(1, words, OldName::Moved),
        ] {
            check(&[Step::SaveUnderNewName(1, 1, OldName::Removed), save]);
        }
    }
}

/// The full disk refuses the write of an edit. When the disk has room again,
/// the edit does not come into the file before the next save or start.
#[test]
#[ignore = "known red: #2387"]
fn an_edit_on_a_full_disk_after_a_new_name_is_in_the_file() {
    check(&[
        Step::SaveUnderNewName(1, 0, OldName::Removed),
        Step::EditUnanswered(1, Answer::NoRead, None, Reported::Poll),
    ]);
}

/// Holon started since it refused a text of the file, and the title of the page
/// does not follow the new name. The next start makes a second file when the
/// file gives no answer.
#[test]
#[ignore = "known red: #2422"]
fn a_save_after_a_start_and_a_new_name_is_in_holon() {
    for fails in [Answer::NoStat, Answer::NoRead] {
        check(&[
            Step::Save(1, Text::Unreadable),
            Step::Restart,
            Step::SaveUnderNewName(1, 0, OldName::Removed),
            Step::SavedWhileClosed(1, Text::Line(2), fails, Reported::Poll),
        ]);
    }
}

/// An undo of a line whose file got a new name leaves two files of the page,
/// here with different words. The start takes the words of the wrong one.
#[test]
#[ignore = "known red: #2435"]
fn a_save_or_an_edit_after_a_start_with_two_files_of_the_page_is_in_holon() {
    let two_files = [
        Step::MakeLine(1),
        Step::SaveUnderNewName(1, 1, OldName::Moved),
        Step::MakePage(1),
    ];
    let fails = Answer::NoRead;
    for step in [
        Step::SavedAfterStart(1, 0, fails),
        Step::EditUnanswered(1, fails, Some(fails), Reported::Poll),
        Step::EditBesideSave(1, fails, Beside::SaveThenStart, Reported::Poll),
    ] {
        check(&[&two_files[..], &[step]].concat());
    }
}

/// The file gets its new name while the page is a line, so the undo leaves the
/// page with two files.
#[test]
#[ignore = "known red: #2435"]
fn a_save_after_the_undo_of_a_line_with_a_new_file_name_is_in_holon() {
    for old in OLD_NAMES {
        check(&[
            Step::MakeLine(1),
            Step::SaveUnderNewName(1, 0, old),
            Step::MakePage(1),
            Step::SavedWhileClosed(1, Text::Line(2), Answer::NoStat, Reported::Poll),
        ]);
    }
}

/// The second edit has the same words as the first, which stands in a copy.
#[test]
#[ignore = "known red: #2459"]
fn an_edit_with_the_words_of_an_earlier_copy_is_kept_over_a_start() {
    check(&[
        Step::Save(0, Text::Unreadable),
        Step::Edit(0, 7),
        Step::Save(0, Text::Line(0)),
        Step::SaveUnderNewName(0, 0, OldName::Removed),
        Step::MakeLine(0),
        Step::Edit(0, 7),
        Step::Restart,
        Step::MakePage(0),
    ]);
}

/// The user deletes the old file of a line, and the file comes back. Holon
/// starts after an edit of the line, and an undo makes the line a page again.
#[test]
#[ignore = "known red: #2430"]
fn a_line_edited_beside_a_file_that_came_back_keeps_the_edit() {
    for words in [0, 1] {
        check(&[
            Step::MakeLine(1),
            Step::Lose(1),
            Step::Save(1, Text::Unreadable),
            Step::Edit(1, 7),
            Step::Restart,
            Step::Save(1, Text::Line(words)),
            Step::MakePage(1),
        ]);
    }
}

/// The new name of a page file cuts a line out of it, and at the next start
/// the file of the other page gives no answer.
#[test]
#[ignore = "known red: #2427"]
fn a_file_with_a_new_name_is_read_at_a_start_without_the_file_of_another_page() {
    for save in [Text::Unreadable, Text::Line(0)] {
        check(&[
            Step::TakeLine(1, 0),
            Step::SaveUnderNewName(1, 0, OldName::Removed),
            Step::SavedWhileClosed(0, save, Answer::NoRead, Reported::Poll),
        ]);
    }
}

/// The page was a line since the start, and its file was saved.
#[test]
fn a_file_moved_after_a_save_a_line_and_a_page_keeps_its_line() {
    for (saved, fails) in [(1, Answer::NoRead), (2, Answer::NoStat)] {
        for edit in [None, Some(Step::Edit(0, 7))] {
            let first = Step::SavedWhileClosed(0, Text::Line(saved), fails, Reported::Poll);
            let rest = [
                Step::MakeLine(0),
                Step::Save(0, Text::Line(0)),
                Step::MakePage(0),
                Step::SaveUnderNewName(0, 0, OldName::GoneThenMoved),
            ];
            let steps: Vec<Step> = [first].into_iter().chain(edit).chain(rest).collect();
            check(&steps);
        }
    }
}

/// Holon took no text of the page since its start when the watcher says that
/// the old file is gone, then reports the move.
#[test]
fn a_file_moved_after_a_restart_keeps_its_line() {
    for words in [0, 2] {
        check(&[
            Step::Restart,
            Step::SaveUnderNewName(0, words, OldName::GoneThenMoved),
        ]);
    }
}

/// Holon has an edit that it cannot write while the file is refused, and the
/// watcher says that the old file is gone, then reports the move.
#[test]
#[ignore = "known red: #2405"]
fn a_file_moved_while_an_edit_waits_keeps_the_edit() {
    for words in [0, 2] {
        check(&[
            Step::Save(0, Text::Unreadable),
            Step::Edit(0, 0),
            Step::SaveUnderNewName(0, words, OldName::GoneThenMoved),
        ]);
    }
}

/// The same when Holon took a text since its start, and the file has the text
/// of the start again.
#[test]
fn a_file_moved_with_the_text_of_the_start_keeps_its_line() {
    check(&[
        Step::Restart,
        Step::Save(0, Text::Line(1)),
        Step::Save(0, Text::Line(0)),
        Step::SaveUnderNewName(0, 0, OldName::GoneThenMoved),
    ]);
}

/// The same when the page was a line since the start, and its file was saved.
#[test]
fn a_file_moved_after_a_restart_and_a_line_keeps_its_line() {
    for words in [0, 2] {
        check(&[
            Step::Restart,
            Step::MakeLine(0),
            Step::Save(0, Text::Line(words)),
            Step::MakePage(0),
            Step::SaveUnderNewName(0, 0, OldName::GoneThenMoved),
        ]);
    }
}

/// The file of a page again has the text of the page already, so no notice says
/// that the page waits for it. With an edit in Holon there is one.
#[test]
fn a_page_again_whose_file_gives_no_answer_waits_only_with_an_edit() {
    for edit in [None, Some(Step::Edit(0, 1))] {
        let steps = [
            Some(Step::EditUnanswered(
                0,
                Answer::NoStat,
                None,
                Reported::Poll,
            )),
            Some(Step::MakeLine(0)),
            edit,
            Some(Step::MakePageUnanswered(0, Answer::NoRead)),
        ];
        check(&steps.into_iter().flatten().collect::<Vec<_>>());
    }
}

/// An edit waits for a file that gives no answer when Holon stops, and the file
/// gives none at the next start either.
#[test]
fn an_edit_that_waits_over_a_start_is_in_the_file() {
    for fails in [Answer::NoRead, Answer::NoStat] {
        for at_start in [Answer::NoRead, Answer::NoStat] {
            let edit = Step::EditUnanswered(0, fails, Some(at_start), Reported::Poll);
            check(&[edit]);
            check(&[Step::Edit(0, 0), edit]);
        }
    }
}

/// The poll disclosed that a new file gives no answer. The notice of the next
/// failed read of the same file stays open.
#[test]
fn a_file_that_gives_no_answer_twice_has_a_notice_twice() {
    for text in [Text::Unreadable, Text::Line(1)] {
        for at_start in [Answer::NoRead, Answer::NoStat] {
            check(&[
                Step::SavedWhileClosed(0, Text::Line(0), at_start, Reported::Poll),
                Step::SaveUnanswered(0, text, Answer::NoRead, Reported::Poll),
            ]);
        }
    }
}

/// The old file of a line is read after the start, and Holon writes nothing in
/// it.
#[test]
fn a_line_whose_old_file_is_read_late_writes_nothing_in_it() {
    for at_start in [Answer::NoRead, Answer::NoStat] {
        let saved = Step::SavedWhileClosed(0, Text::Line(0), at_start, Reported::Poll);
        check(&[Step::MakeLine(0), saved]);
    }
}

/// The text that Holon owed the file before the save is not written over it.
#[test]
fn a_save_after_a_start_at_which_the_file_gave_no_answer_stays_in_the_file() {
    for fails in [Answer::NoRead, Answer::NoStat] {
        let saved = Step::SavedAfterStart(0, 1, fails);
        check(&[saved]);
        check(&[Step::Edit(0, 7), saved, Step::Restart]);
        check(&[Step::Save(0, Text::Line(2)), saved, Step::Edit(0, 7)]);
    }
}

#[test]
fn an_edit_beside_a_save_of_an_unanswered_file_keeps_both() {
    for fails in [Answer::NoRead, Answer::NoStat] {
        for beside in BESIDE {
            for by in [Reported::Poll, Reported::Watcher] {
                check(&[Step::EditBesideSave(0, fails, beside, by)]);
            }
        }
    }
}

/// Holon took the new name of the file back but kept it as the title, and the
/// file gives no answer at the next start.
#[test]
fn a_start_makes_no_second_file_for_a_page() {
    for fails in [Answer::NoRead, Answer::NoStat] {
        check(&[
            Step::Save(1, Text::Unreadable),
            Step::SaveUnderNewName(1, 0, OldName::Moved),
            Step::SavedWhileClosed(1, Text::Unreadable, fails, Reported::Poll),
        ]);
    }
}

/// A page has two files, and its own gives no answer at a start: Holon takes
/// the text of the other one, and the text it had is in a copy.
#[test]
fn a_start_without_the_file_of_a_page_takes_its_other_file() {
    for saved in [Text::Unreadable, Text::Line(2)] {
        check(&[
            Step::MakeLine(1),
            Step::SaveUnderNewName(1, 1, OldName::Moved),
            Step::MakePageUnanswered(1, Answer::NoStat),
            Step::SavedWhileClosed(1, saved, Answer::NoStat, Reported::Poll),
        ]);
    }
}

/// The user gives the file of a line another name, then the line is a page
/// again.
#[test]
fn a_line_with_a_renamed_file_that_is_a_page_again_keeps_both_texts() {
    let line = Step::MakeLine(0);
    let page = Step::MakePage(0);
    for old in OLD_NAMES {
        for w in [0, 2] {
            let named = Step::SaveUnderNewName(0, w, old);
            let edit = Step::Edit(0, 7);
            let save = Step::Save(0, Text::Line(0));
            let refused = Step::Save(0, Text::Unreadable);
            let unanswered = Step::MakePageUnanswered(0, Answer::NoRead);
            check(&[line, named, page, Step::Restart]);
            check(&[line, named, unanswered, Step::Restart]);
            check(&[line, named, edit, page, Step::Restart]);
            check(&[line, named, Step::Restart, edit, save, page, Step::Restart]);
            check(&[line, named, refused, page, Step::Restart]);
        }
    }
}

#[test]
fn a_save_after_an_edit_is_in_holon_when_the_line_is_a_page_again() {
    check(&[
        Step::Edit(0, 7),
        Step::MakeLine(0),
        Step::Save(0, Text::Line(1)),
        Step::MakePage(0),
    ]);
}

#[test]
fn a_refused_page_that_becomes_a_line_stops_no_other_page() {
    check(&[
        Step::Save(0, Text::Unreadable),
        Step::MakeLine(0),
        Step::Save(0, Text::Line(1)),
    ]);
}

/// A read of the file of page 1 takes nothing: its text is of page 0, which is
/// a line now.
fn page_1_gets_the_text_of_a_line(before: &[Step], after: &[Step]) {
    let line = [Step::MakeLine(0), Step::Lose(0)];
    let other = Step::SaveOther {
        into: 1,
        of: 0,
        words: 1,
    };
    check(&[&line, before, &[other], after, &[Step::Poll]].concat());
}

#[test]
fn a_page_whose_file_holds_the_text_of_a_line_stops_no_other_page() {
    page_1_gets_the_text_of_a_line(&[], &[]);
    page_1_gets_the_text_of_a_line(&[], &[Step::Edit(1, 7)]);
}

#[test]
fn a_refused_page_whose_file_holds_the_text_of_a_line_stops_no_other_page() {
    let refused = [Step::Save(1, Text::Unreadable)];
    page_1_gets_the_text_of_a_line(&refused, &[]);
    page_1_gets_the_text_of_a_line(&refused, &[Step::Edit(1, 7)]);
}

#[test]
fn a_page_that_takes_a_line_of_another_page_is_not_set_aside() {
    for form in 0..COPIES.len() {
        check(&[Step::TakeLine(0, form)]);
    }
}

fn a_line_goes_during_a_write(told: Told) {
    let step = Step::DeleteDuringWrite(0, told);
    check(&[step, Step::Restart, step]);
}

#[test]
fn a_refused_write_is_made_when_the_deletion_is_told() {
    a_line_goes_during_a_write(Told::Next);
}

#[test]
fn a_refused_write_is_made_when_the_deletion_is_told_after_a_pass_over_all_files() {
    a_line_goes_during_a_write(Told::Late);
}

#[test]
fn a_file_that_gives_no_answer_stops_no_other_page() {
    for fails in [Answer::NoRead, Answer::NoStat] {
        // The poll takes the files in the order of a hash map.
        for _ in 0..8 {
            check(&[Step::SaveUnanswered(
                0,
                Text::Line(1),
                fails,
                Reported::Poll,
            )]);
        }
    }
}

#[test]
fn the_pass_over_all_files_goes_past_a_file_that_gives_no_answer() {
    for fails in [Answer::NoRead, Answer::NoStat] {
        // The pass takes the files in the order of a hash map.
        for _ in 0..8 {
            check(&[Step::EditUnanswered(0, fails, None, Reported::Poll)]);
        }
    }
}

#[test]
fn a_new_file_that_gives_no_answer_stops_no_other_file() {
    check(&[Step::NewFiles(Answer::NoRead)]);
    check(&[Step::NewFiles(Answer::NoStat)]);
}

#[test]
fn a_new_page_whose_path_gives_no_answer_stops_no_other_page() {
    check(&[Step::NewPages(Answer::NoRead)]);
    check(&[Step::NewPages(Answer::NoStat)]);
}

#[test]
fn a_file_that_gives_no_answer_at_the_start_stops_no_other_page() {
    for fails in [Answer::NoRead, Answer::NoStat] {
        check(&[Step::SavedWhileClosed(
            0,
            Text::Line(1),
            fails,
            Reported::Poll,
        )]);
        // The start after a crash finds an edit of Holon whose file has no
        // recorded hash.
        for edited in 0..PAGES {
            let start = Step::SavedWhileClosed(0, Text::Line(1), fails, Reported::Poll);
            check(&[Step::Edit(edited, 7), start, Step::Restart]);
        }
        for text in [Text::Line(0), Text::Line(1), Text::Unreadable] {
            check(&[
                Step::MakeLine(0),
                Step::SavedWhileClosed(0, text, fails, Reported::Poll),
            ]);
        }
    }
}

#[test]
fn a_new_name_whose_path_gives_no_answer_stops_no_other_page() {
    for fails in [Answer::NoRead, Answer::NoStat] {
        for again in AGAIN {
            check(&[Step::NewNames(fails, again)]);
        }
    }
}

/// The user knows of the save that Holon has not read, also when Holon makes no
/// more tries, and the next save is read.
#[tokio::test]
async fn a_file_that_gave_no_answer_to_the_last_try_keeps_its_notice() {
    let mut v = vault();
    let fs = Arc::new(CountedReads::default());
    v.controller = v.restart_over(fs.clone());
    v.controller.try_at_most(3);
    let path = v.path.clone();
    read(&mut v, &path).await;
    let other = write_other(&v, "at the start");
    read(&mut v, &other).await;

    write_other(&v, "not read");
    fs.fails
        .lock()
        .unwrap()
        .insert(other.clone(), Answer::NoRead);
    poll(&mut v).await;
    let notice = open_stall(&v, &other).expect("no notice after the first try");
    assert!(notice.contains("Holon tries again"), "{notice}");
    for _ in 0..10 {
        poll(&mut v).await;
    }
    let reads = fs.count();
    poll(&mut v).await;
    poll(&mut v).await;
    assert_eq!(fs.count(), reads, "Holon makes more tries than its last");
    let notice = open_stall(&v, &other).expect("no notice at rest");
    let next = format!(
        "Holon does not try again by itself: the text comes at the next save of {} or the next \
         start of Holon",
        other.display()
    );
    assert!(notice.contains("Cannot read"), "{notice}");
    assert!(notice.contains(&next), "{notice}");
    assert!(!notice.contains("Holon tries again"), "{notice}");
    assert_eq!(other_in_holon(&v), "at the start");

    fs.fails.lock().unwrap().clear();
    for _ in 0..3 {
        poll(&mut v).await;
    }
    let taken = other_in_holon(&v) == "not read";
    assert_eq!(taken, open_stall(&v, &other).is_none());

    write_other(&v, "saved again");
    poll(&mut v).await;
    assert_eq!(other_in_holon(&v), "saved again");
    assert_eq!(open_stall(&v, &other), None);
}

/// The write of the page that held the line needs no text of the refused file.
#[test]
fn a_line_that_is_a_page_again_leaves_its_page_while_its_old_file_is_refused() {
    let unreadable = Step::Save(0, Text::Unreadable);
    let steps = [Step::MakeLine(0), unreadable, Step::MakePage(0)];
    check(&steps);
    check(&[&steps[..], &[Step::Save(0, Text::Line(1))]].concat());
    check(&[&steps[..], &[Step::Restart, Step::Save(0, Text::Line(1))]].concat());
}

#[test]
fn a_line_that_is_a_page_again_leaves_its_page_while_its_old_file_gives_no_answer() {
    for fails in [Answer::NoRead, Answer::NoStat] {
        check(&[Step::MakeLine(0), Step::MakePageUnanswered(0, fails)]);
    }
}

/// The steps for a save of `Notes` beside a line that is a page again, with a
/// readable and with a refused old file.
fn beside_a_save(line: UserLine) -> [Vec<Step>; 2] {
    let page = Step::MakePageBesideSave(0, line);
    [
        vec![Step::MakeLine(0), page],
        vec![Step::MakeLine(0), Step::Save(0, Text::Unreadable), page],
    ]
}

#[test]
fn a_new_line_beside_a_line_that_is_a_page_again_is_not_lost() {
    for steps in beside_a_save(UserLine::New) {
        check(&steps);
    }
}

#[test]
#[ignore = "known red: #2376"]
fn a_changed_line_that_is_a_page_again_is_not_lost() {
    for steps in beside_a_save(UserLine::Changed) {
        check(&steps);
    }
}

#[test]
fn two_pages_with_the_text_of_each_other_stop_no_other_page() {
    check(&[Step::SwapTexts, Step::Poll]);
    let back = [Step::Save(0, Text::Line(1)), Step::Save(1, Text::Line(2))];
    check(&[&[Step::SwapTexts], &back[..]].concat());
}

/// The write-back of the edit ends with an error for the caller. The edit stays
/// in Holon, and a restart that takes the text of the file keeps it in a copy.
#[test]
fn an_edit_of_a_page_whose_file_has_the_text_of_another_page_is_not_lost() {
    let edit = [Step::SwapTexts, Step::Edit(0, 7)];
    check(&[&edit[..], &[Step::Poll, Step::Restart, Step::Poll]].concat());
    let back = [Step::Save(0, Text::Line(1)), Step::Save(1, Text::Line(2))];
    for after in [&[][..], &[Step::Restart]] {
        let pages = check(&[&edit[..], &back[..], after].concat());
        assert_eq!(pages[0].words, "holon 7");
        assert!(pages[0].on_disk.contains("* holon 7\n"));
    }
}

#[test]
fn a_page_whose_name_is_taken_stops_no_other_page() {
    check(&[Step::TakeName, Step::Poll, Step::Restart]);
}

#[test]
fn a_page_that_is_set_aside_waits_again_after_a_restart() {
    let start = [Step::Edit(1, 7), Step::Restart];
    page_1_gets_the_text_of_a_line(&[], &start);
    for next in [
        Step::Restart,
        Step::Edit(1, 1),
        Step::Save(1, Text::Line(1)),
    ] {
        page_1_gets_the_text_of_a_line(&[], &[&start[..], &[next]].concat());
    }
}

/// The page is a line while its file holds the text of another page: its words
/// are in `Notes`. A page again, it waits for its file.
#[test]
fn a_line_whose_old_file_holds_another_text_waits_as_a_page_again() {
    let [line, page] = [Step::MakeLine(1), Step::MakePage(1)];
    let edit = Step::Edit(1, 7);
    for steps in [
        &[line, page][..],
        &[edit, line, page],
        &[line, edit, page],
        &[edit, Step::Restart, line, page],
        &[edit, line, Step::Restart],
        &[
            edit,
            line,
            Step::Restart,
            Step::Save(1, Text::Line(0)),
            page,
        ],
        &[edit, line, Step::Save(1, Text::Line(2)), page],
    ] {
        page_1_gets_the_text_of_a_line(&[], steps);
    }
}

#[test]
#[ignore = "known red: #2439"]
fn an_edit_that_waited_when_the_page_became_a_line_is_in_the_file_of_the_page() {
    page_1_gets_the_text_of_a_line(
        &[],
        &[
            Step::Edit(1, 7),
            Step::MakeLine(1),
            Step::Save(1, Text::Line(0)),
            Step::MakePage(1),
        ],
    );
}

#[test]
#[ignore = "known red: #2440"]
fn an_edit_after_a_start_over_the_text_of_another_page_waits_with_a_notice() {
    page_1_gets_the_text_of_a_line(&[], &[Step::Restart, Step::Edit(1, 7)]);
}

#[test]
#[ignore = "known red: #2440"]
fn a_line_that_is_a_page_again_after_a_start_over_the_text_of_another_page_is_not_refused() {
    let steps = [Step::Restart, Step::MakeLine(1), Step::MakePage(1)];
    page_1_gets_the_text_of_a_line(&[], &steps);
}

#[test]
#[ignore = "known red: #2467"]
fn a_line_whose_old_file_got_another_text_before_a_start_is_a_page_again() {
    check(&[
        Step::MakeLine(0),
        Step::Lose(0),
        Step::MakeLine(1),
        Step::SaveOther {
            into: 1,
            of: 0,
            words: 0,
        },
        Step::Restart,
        Step::MakePage(1),
    ]);
}

/// An edit waits for a file that gives no answer, at the next start neither,
/// and that start has no merge base. The step Restart keeps the bases.
#[tokio::test]
#[ignore = "known red: #1935"]
async fn an_edit_that_waits_over_a_start_without_a_merge_base_is_kept() {
    for saved in [None, Some("saved")] {
        let mut v = vault();
        let fs = Arc::new(CountedReads::default());
        v.controller = v.restart_over(fs.clone());
        let (path, notes) = (v.path.clone(), EntityUri::block(DOC_ID));
        read(&mut v, &path).await;
        let mut line = v.store.lock().unwrap()[&EntityUri::block(WITNESS_LINE)].clone();
        let before = std::mem::replace(&mut line.content, "edited".to_string());
        v.put(line.clone());
        fs.fails
            .lock()
            .unwrap()
            .insert(path.clone(), Answer::NoRead);
        let edit = BlockDelta::Upsert {
            block: line.clone(),
            prev: None,
        };
        if let Err(e) = v.controller.on_block_changed(&notes, &edit).await {
            assert!(format!("{e:#}").contains("not landed"), "{e:#}");
        }
        let root = path.parent().unwrap().to_path_buf();
        std::fs::remove_dir_all(root.join(".holon/bases")).expect("Holon stores merge bases");
        boot(&mut v, &fs).await;
        if let Some(words) = saved {
            let file = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, file.replace(&before, words)).unwrap();
        }
        fs.fails.lock().unwrap().clear();
        for _ in 0..POLLS {
            poll(&mut v).await;
        }
        let holon = v.store.lock().unwrap()[&line.id].content.clone();
        let in_a_file = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|p| p.is_file())
            .any(|p| std::fs::read_to_string(p).unwrap().contains("edited"));
        assert!(
            holon == "edited" || in_a_file,
            "the edit is in no file and not in Holon ({saved:?}): {holon:?}, {:?}",
            v.disclosures.calls()
        );
    }
}

/// The file of the other page has older words of this page.
#[test]
#[ignore = "known red: #2442"]
fn a_start_without_the_file_of_a_page_does_not_read_the_file_of_another_page_for_it() {
    for fails in [Answer::NoRead, Answer::NoStat] {
        check(&[
            Step::MakeLine(0),
            Step::Lose(0),
            Step::SaveOther {
                into: 1,
                of: 0,
                words: 0,
            },
            Step::Save(0, Text::Line(1)),
            Step::MakePage(0),
            Step::SavedWhileClosed(0, Text::Unreadable, fails, Reported::Poll),
        ]);
    }
}

#[test]
fn a_page_that_is_set_aside_goes_on_after_a_good_save() {
    page_1_gets_the_text_of_a_line(&[], &[Step::Edit(1, 7), Step::Save(1, Text::Line(2))]);
}

#[test]
fn no_page_stops_the_sync_of_the_others() {
    // A line whose old file was refused gets the text of another line there.
    check(&[
        Step::Save(1, Text::Unreadable),
        Step::MakeLine(0),
        Step::MakeLine(1),
        Step::Lose(0),
        Step::SaveOther {
            into: 1,
            of: 0,
            words: 0,
        },
    ]);
    // The drawn cases seldom reach a page that waits beside the text of a line.
    check(&[
        Step::Save(1, Text::Unreadable),
        Step::MakeLine(0),
        Step::Lose(0),
        Step::SaveOther {
            into: 1,
            of: 0,
            words: 0,
        },
    ]);
    proptest!(ProptestConfig {
        cases: 48,
        failure_persistence: None,
        max_shrink_time: 30_000,
        ..ProptestConfig::default()
    }, |(steps in steps())| {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(run(&steps, true));
    });
}

#[tokio::test]
async fn a_new_file_that_holon_refuses_is_read_once() {
    let mut v = vault();
    let fs = Arc::new(CountedReads::default());
    boot(&mut v, &fs).await;
    std::fs::write(v.path.with_file_name("Old0.org"), text(0, Text::Unreadable)).unwrap();
    let before = fs.count();
    poll(&mut v).await;
    let known = fs.count();
    assert!(known > before, "no poll has read the new file");
    for _ in 0..3 {
        poll(&mut v).await;
    }
    assert_eq!(fs.count(), known, "Holon reads the refused file again");
}

/// A save that the watcher tells after a start at which the file gave no
/// answer stands in Holon and in its file.
async fn a_save_told_after_a_start(before: bool, fails: Answer, polls: usize) {
    let mut v = vault();
    let fs = Arc::new(CountedReads::default());
    v.controller = v.restart_over(fs.clone());
    let notes = v.path.clone();
    read(&mut v, &notes).await;
    let page = page_row(0);
    v.put(page.clone());
    let path = v.path.with_file_name("Old0.org");
    std::fs::write(&path, text(0, Text::Line(0))).unwrap();
    assert!(read(&mut v, &path).await);

    let saved = text(0, Text::Line(1));
    if before {
        std::fs::write(&path, &saved).unwrap();
    }
    fs.fails.lock().unwrap().insert(path.clone(), fails);
    boot(&mut v, &fs).await;
    for _ in 0..polls {
        poll(&mut v).await;
    }
    fs.fails.lock().unwrap().clear();
    std::fs::write(&path, &saved).unwrap();
    assert!(read(&mut v, &path).await);
    poll(&mut v).await;
    let line = EntityUri::block(&format!("{}c", page.id.id()));
    assert_eq!(v.store.lock().unwrap()[&line].content, words(1));
    let file = std::fs::read_to_string(&path).unwrap();
    assert_eq!(file, saved, "Holon wrote over the user's text");
}

fn told_after_a_start(before: bool, fails: Answer, polls: usize) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(a_save_told_after_a_start(before, fails, polls));
}

fn save_told_after_a_start() -> impl Strategy<Value = (bool, Answer, usize)> {
    let fails = prop::sample::select(&[Answer::NoRead, Answer::NoStat][..]);
    (any::<bool>(), fails, 0..=2 * POLLS)
}

#[test]
fn a_save_told_after_a_start_without_an_answer_stays_in_its_file() {
    told_after_a_start(false, Answer::NoRead, 0);
    proptest!(ProptestConfig::with_cases(24), |((before, fails, polls) in save_told_after_a_start())| {
        told_after_a_start(before, fails, polls);
    });
}
