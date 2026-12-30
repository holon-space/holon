//! Two devices share a page, each with its own vault and its own loop. The file
//! of the page goes on one of them: this device leaves the share, and the other
//! one keeps each letter.
//!
//! What no other test assures: the way from a file that a person takes away, or
//! that a git switch takes away and brings back, to what the other person has.

use std::panic::AssertUnwindSafe;

use futures::FutureExt;
use holon_api::Secret;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::DecideUnderLock;
use holon_file_sync::store_port::EndNotKnown;
use holon_file_sync::store_port::MovedFrom;
use holon_file_sync::store_port::OldLine;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StoreView;
use holon_file_sync::store_port::Wants;
use holon_file_sync::types::ChangeNo;
use holon_loro::loro_share_backend::Retention;
use holon_loro::loro_share_backend::SubtreeShareOperations;
use holon_loro::shared_tree::SharedTreeId;
use proptest::strategy::ValueTree;

use super::page_and_file_both_go::until;
use super::*;

/// Longer than the wait before the first new try of a refused job.
const NO_NEW_TRY: Duration = Duration::from_secs(7);
pub(super) const QUIET: Duration = Duration::from_secs(2);
/// The jobs of the pages below get this long before the page above goes.
const HEAD_START: Duration = Duration::from_secs(3);

/// Tells which page of the share cannot go, and holds the exit from the share.
struct HeldStore {
    inner: Arc<dyn StorePort>,
    top: OnceLock<EntityUri>,
    exit: Gate,
    refused: std::sync::Mutex<Vec<EntityUri>>,
}

fn deleted(change: &StoreChange) -> Vec<EntityUri> {
    let deleted = change.writes.iter().filter_map(|write| match write {
        BlockWrite::Delete(block) => Some(block.clone()),
        _ => None,
    });
    deleted.collect()
}

fn told_end(blocks: &[EntityUri], end: &impl std::fmt::Debug) {
    if !blocks.is_empty() {
        eprintln!("DELETE {:?} {blocks:?}: {end:?}", chrono::Utc::now());
    }
}

impl HeldStore {
    fn note(&self, blocks: Vec<EntityUri>, applied: Option<&Applied>) {
        if let Some(Applied::Never(_)) = applied {
            self.refused.lock().unwrap().extend(blocks);
        }
    }

    fn refused(&self) -> Vec<EntityUri> {
        self.refused.lock().unwrap().clone()
    }
}

#[async_trait]
impl StorePort for HeldStore {
    async fn view(&self, wants: &Wants) -> Result<StoreView, EndNotKnown> {
        self.inner.view(wants).await
    }

    async fn apply(&self, change: StoreChange) -> Result<Applied, EndNotKnown> {
        let blocks = deleted(&change);
        if self.top.get().is_some_and(|top| blocks.contains(top)) {
            self.exit.pass().await;
        }
        let applied = self.inner.apply(change).await;
        told_end(&blocks, &applied);
        let applied = applied?;
        self.note(blocks, Some(&applied));
        Ok(applied)
    }

    async fn apply_decided(
        &self,
        wants: &Wants,
        decide: DecideUnderLock,
    ) -> Result<Option<Applied>, EndNotKnown> {
        let blocks = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = blocks.clone();
        let decide: DecideUnderLock = Box::new(move |view| {
            let change = decide(view);
            *seen.lock().unwrap() = change.as_ref().map(deleted).unwrap_or_default();
            change
        });
        let applied = self.inner.apply_decided(wants, decide).await;
        let blocks = std::mem::take(&mut *blocks.lock().unwrap());
        told_end(&blocks, &applied);
        let applied = applied?;
        self.note(blocks, applied.as_ref());
        Ok(applied)
    }

    async fn save(&self, doc: &StoreDoc) -> Result<ChangeNo, Reason> {
        self.inner.save(doc).await
    }

    async fn old_lines(&self, moved: &[MovedFrom]) -> Result<Vec<OldLine>, EndNotKnown> {
        self.inner.old_lines(moved).await
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Act {
    Deleted,
    MovedOut,
    /// The files go and come back with a new identity, and no empty folder
    /// stays.
    GitSwitch,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Goes {
    Top,
    /// The page and all pages below it.
    All,
    /// One page below, and the shared page stays.
    Below,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Case {
    /// The device whose file goes made the share.
    pub(super) own: bool,
    pub(super) act: Act,
    pub(super) goes: Goes,
    pub(super) lines: usize,
    pub(super) below: usize,
    /// The page above has no file and no other page.
    pub(super) folder: bool,
    /// The pages below are decided first.
    pub(super) below_first: bool,
    /// The app is killed before the device left the share.
    pub(super) killed: bool,
    pub(super) comes_back: bool,
}

pub(super) struct Device {
    pub(super) world: World,
    store: Arc<HeldStore>,
}

/// The text of each block, and each file.
type Whole = (
    BTreeSet<(String, String, String)>,
    BTreeMap<PathBuf, String>,
);

impl Device {
    /// The app starts with these files.
    async fn new(files: &[(String, String)]) -> Self {
        let mut world = World::new(StoreKind::Loro).await;
        world.loaded().await;
        world.stop().await.expect("a stop");
        let store = Arc::new(HeldStore {
            inner: world.stored.port.clone(),
            top: OnceLock::new(),
            exit: Gate::default(),
            refused: std::sync::Mutex::default(),
        });
        world.stored.port = store.clone();
        for (path, text) in files {
            put(&world.root().join(path), text);
        }
        let mut device = Self { world, store };
        device.start().await;
        device
    }

    async fn start(&mut self) {
        let world = &mut self.world;
        world.app = start_app(&world.root(), &world.db, &world.stored).await;
    }

    async fn has(&self, texts: &[String], all: bool) {
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        let has = holon_has(&self.world, &texts, all).await;
        has.unwrap_or_else(|has| {
            let told = self.world.app.told.current();
            panic!("of {texts:?} Holon has {has:?}, told {told:?}")
        });
    }

    fn shares(&self) -> &Arc<LoroShareBackend> {
        self.world.stored.shares.as_ref().expect("a Loro store")
    }

    async fn page(&self, title: &str) -> EntityUri {
        let rows = self.world.rows().await;
        let row = rows.into_iter().find(|r| r.is_page && r.text == title);
        row.unwrap_or_else(|| panic!("no page {title}")).id
    }

    fn files(&self) -> BTreeMap<PathBuf, String> {
        let root = self.world.root();
        let mut files = BTreeMap::new();
        for path in files_below(&root) {
            let name = path.strip_prefix(&root).expect("in the vault");
            if name.extension().is_some_and(|ext| ext == "org") && !name.starts_with(".holon") {
                // An exchange can take the name away for a moment.
                if let Ok(text) = std::fs::read_to_string(&path) {
                    files.insert(name.to_path_buf(), text);
                }
            }
        }
        files
    }

    async fn whole(&self) -> Whole {
        let rows = self.world.rows().await.into_iter();
        let rows = rows.map(|r| (r.id.to_string(), r.parent.to_string(), r.text));
        (rows.collect(), self.files())
    }

    /// The headlines of the files with the name of this page.
    pub(super) fn files_of(&self, title: &str) -> Vec<Vec<String>> {
        let files = self.files().into_iter();
        let files = files.filter(|(path, _)| path.file_stem().is_some_and(|stem| stem == title));
        files
            .map(|(_, text)| {
                let lines = text.lines().filter_map(headline);
                lines.map(|(_, title)| title.to_string()).collect()
            })
            .collect()
    }

    fn notices(&self) -> Vec<String> {
        let told = self.world.app.told.current();
        let told = told.iter().filter_map(|c| match &c.reason {
            ConditionKind::FileSync(notice) => {
                Some(format!("{:?}: {:?}", notice.kind, notice.detail))
            }
            _ => None,
        });
        told.collect()
    }

    /// The names of the copies that Holon kept. Only after a kill it does not
    /// know who removed a file, so only then it keeps the text of a shared
    /// page.
    fn copies(&self, case: &Case, pages: &[(String, Vec<String>)]) -> BTreeSet<String> {
        let root = self.world.root();
        let mut copies = files_below(&root);
        copies.retain(|file| file.starts_with(root.join(".holon/kept")));
        for copy in &copies {
            assert!(case.killed, "{case:?}: a copy {copy:?}");
            let name = copy.file_name().unwrap().to_str().unwrap();
            let title = name.split_once(".conflict-").expect("the name of a copy").0;
            let page = pages.iter().find(|(page, _)| page == title);
            let (_, lines) = page.unwrap_or_else(|| panic!("{case:?}: a copy {copy:?}"));
            let text = std::fs::read_to_string(copy).expect("read a copy");
            let has: Vec<_> = text.lines().filter_map(headline).map(|h| h.1).collect();
            assert_eq!(has, *lines, "{case:?}: the copy {copy:?}");
        }
        let names = copies.iter().map(|copy| {
            let name = copy.strip_prefix(&root).expect("in the vault");
            name.to_str().unwrap().to_string()
        });
        names.collect()
    }

    /// The copies that the notices name.
    fn told_copies(&self) -> BTreeSet<String> {
        let mut copies = BTreeSet::new();
        for condition in self.world.app.told.current() {
            let ConditionKind::FileSync(notice) = &condition.reason else {
                continue;
            };
            if let FileSyncKind::KeptCopy | FileSyncKind::GoneAtStart = notice.kind {
                assert!(!notice.detail.body.is_empty(), "no copy: {notice:?}");
                copies.extend(notice.detail.body.iter().cloned());
            }
        }
        copies
    }

    /// Nothing changed for so long. Gives what was told on the way.
    pub(super) async fn at_rest(&self, quiet: Duration) -> BTreeSet<String> {
        let mut told = BTreeMap::<String, [Duration; 2]>::new();
        let start = Instant::now();
        let end = start + ARRIVES;
        let mut seen = (self.whole().await, self.store.refused().len());
        let mut since = Instant::now();
        loop {
            for notice in self.notices() {
                told.entry(notice).or_insert([start.elapsed(); 2])[1] = start.elapsed();
            }
            let now = (self.whole().await, self.store.refused().len());
            let rests = self.world.app.handle.wait_at_rest().now_or_never_ok();
            if now != seen || !rests {
                (seen, since) = (now, Instant::now());
            } else if since.elapsed() > quiet {
                for (notice, [first, last]) in &told {
                    let (now, rest) = (chrono::Utc::now(), start.elapsed());
                    eprintln!("TOLD {now:?} {first:?} to {last:?} of {rest:?}: {notice}");
                }
                return told.into_keys().collect();
            }
            let state = self.world.app.handle.state().borrow().clone();
            assert!(Instant::now() < end, "no rest: {state:?}, told {told:?}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    pub(super) async fn restart(&mut self) {
        self.world.stop().await.expect("a stop");
        self.start().await;
    }

    /// What this device still holds for the others reaches them.
    pub(super) async fn send(&self, share: &str) {
        if self.shares().shared_doc(share).is_some() {
            let id = SharedTreeId::try_from(share.to_string()).expect("the id of a share");
            let sent = self.shares().sync_with_peers(&id).await;
            sent.expect("the other device answers");
        }
    }

    pub(super) async fn close(mut self) {
        self.world.stop().await.expect("a stop");
        let closed = self.shares().advertiser_for_test().close_all().await;
        closed.expect("the shares end");
    }
}

fn put(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("a folder")).expect("make the folder");
    std::fs::write(path, text).expect("write a file");
}

/// The titles of the shared pages, the top page first, each with its lines.
pub(super) fn shared_pages(case: &Case) -> Vec<(String, Vec<String>)> {
    let lines = (0..case.lines).map(|i| format!("top{i} Grüße an alle"));
    let mut pages = vec![("Top".to_string(), lines.collect())];
    pages.extend((0..case.below).map(|i| (format!("Below{i}"), vec![format!("below{i} text")])));
    pages
}

/// The titles and the lines.
fn texts(pages: &[(String, Vec<String>)]) -> Vec<String> {
    let texts = pages
        .iter()
        .flat_map(|(title, lines)| std::iter::once(title).chain(lines));
    texts.cloned().collect()
}

/// Holon's own files, and the shared ones for the device that makes the share.
fn first_files(name: char, case: &Case, shares: bool) -> Vec<(String, String)> {
    let mut files = vec![(format!("Stays{name}.org"), "* stays\n".to_string())];
    files.push(if case.folder {
        (
            format!("Home{name}/Other{name}.org"),
            "* other\n".to_string(),
        )
    } else {
        (format!("Home{name}.org"), "* home\n".to_string())
    });
    for (title, lines) in shared_pages(case).into_iter().filter(|_| shares) {
        let path = match title.as_str() {
            "Top" => format!("Home{name}/Top.org"),
            below => format!("Home{name}/Top/{below}.org"),
        };
        files.push((
            path,
            lines.iter().map(|line| format!("* {line}\n")).collect(),
        ));
    }
    files
}

/// The owner, the guest and the id of the share.
pub(super) async fn share(case: &Case) -> (Device, Device, String) {
    let owner = Device::new(&first_files('A', case, true)).await;
    let guest = Device::new(&first_files('B', case, false)).await;
    let texts = texts(&shared_pages(case));
    owner.has(&texts, true).await;
    guest.has(&["HomeB".to_string()], true).await;
    let top = owner.page("Top").await;
    let shared = owner
        .shares()
        .share_subtree(&top.to_string(), Retention::None)
        .await;
    let Some(Value::String(json)) = shared.expect("a share").response else {
        panic!("a share answers with a text");
    };
    let answer: serde_json::Value = serde_json::from_str(&json).expect("the answer is JSON");
    let field = |name: &str| answer[name].as_str().expect("a text").to_string();
    let (id, ticket) = (field("shared_tree_id"), field("ticket"));
    let home = guest.page("HomeB").await.to_string();
    let accepted = guest
        .shares()
        .accept_shared_subtree(&home, Secret::new(ticket))
        .await;
    accepted.expect("the guest gets the share");
    guest.has(&texts, true).await;
    let end = Instant::now() + ARRIVES;
    while owner.shares().known_peers_for_test(&id).await.is_empty() {
        assert!(Instant::now() < end, "the owner does not know the guest");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    for (device, name) in [(&owner, 'A'), (&guest, 'B')] {
        let top = device.page("Top").await;
        assert!(device.store.top.set(top).is_ok(), "one share");
        if case.folder {
            let other = format!("Home{name}/Other{name}.org");
            std::fs::remove_file(device.world.root().join(other)).expect("the file goes");
            device.has(&[format!("Other{name}")], false).await;
        }
    }
    owner.at_rest(QUIET).await;
    guest.at_rest(QUIET).await;
    (owner, guest, id)
}

/// The files that went, with their texts.
pub(super) fn files_go(device: &Device, case: &Case, titles: &[String]) -> Vec<(PathBuf, String)> {
    let world = &device.world;
    let mut gone: Vec<_> = device.files().into_iter().collect();
    gone.retain(|(path, _)| {
        titles
            .iter()
            .any(|t| path.file_stem().is_some_and(|s| s == &**t))
    });
    assert_eq!(gone.len(), titles.len(), "{case:?}: each page has a file");
    for (path, _) in &gone {
        let (path, aside) = (world.root().join(path), world.aside.path().join(path));
        match case.act {
            Act::Deleted => std::fs::remove_file(&path).expect("the file goes"),
            Act::MovedOut => {
                std::fs::create_dir_all(aside.parent().expect("a folder")).expect("a folder");
                std::fs::rename(&path, aside).expect("the file goes");
            }
            Act::GitSwitch => std::fs::remove_file(&path).expect("the file goes"),
        }
    }
    if case.act == Act::GitSwitch {
        for (path, _) in gone.iter().rev() {
            for folder in [
                path.with_extension(""),
                path.parent().unwrap().to_path_buf(),
            ] {
                let folder = world.root().join(folder);
                if folder.exists() && std::fs::read_dir(&folder).unwrap().next().is_none() {
                    std::fs::remove_dir(&folder).expect("the folder goes");
                }
            }
        }
    }
    gone
}

pub(super) fn files_come_back(device: &Device, act: Act, gone: &[(PathBuf, String)]) {
    let world = &device.world;
    for (name, text) in gone {
        let path = world.root().join(name);
        if act == Act::MovedOut {
            std::fs::create_dir_all(path.parent().expect("a folder")).expect("a folder");
            std::fs::rename(world.aside.path().join(name), path).expect("the file comes back");
        } else {
            put(&path, text);
        }
    }
}

async fn is_away(device: &Device, case: &Case, pages: &[(String, Vec<String>)], home: &str) {
    let rows = device.world.rows().await;
    for (title, lines) in pages {
        let left: Vec<_> = rows
            .iter()
            .filter(|r| r.text == *title || lines.contains(&r.text))
            .map(|r| &r.text)
            .collect();
        assert!(left.is_empty(), "{case:?}: Holon still has {left:?}");
        let files = device.files_of(title);
        assert!(files.is_empty(), "{case:?}: a file of {title}: {files:?}");
    }
    let above = rows.iter().find(|r| r.is_page && r.text == home);
    if !case.folder {
        assert!(above.is_some(), "{case:?}: the page above");
    } else if let Some(above) = above {
        // Known gap (card 58): the page of the folder stays, and it is empty.
        let left = rows.iter().filter(|r| r.parent == above.id);
        let left: Vec<_> = left.map(|r| &r.text).collect();
        assert!(left.is_empty(), "{case:?}: below the page above: {left:?}");
        let lines = device.files_of(home).concat();
        assert!(lines.is_empty(), "{case:?}: in the file above: {lines:?}");
        eprintln!("KNOWN GAP, an empty page stays: {case:?}");
    }
}

async fn is_there_once(device: &Device, case: &Case, pages: &[(String, Vec<String>)]) {
    let rows = device.world.rows().await;
    for (title, lines) in pages {
        let page: Vec<_> = rows
            .iter()
            .filter(|r| r.is_page && r.text == *title)
            .collect();
        assert_eq!(page.len(), 1, "{case:?}: pages with the name {title}");
        for line in lines {
            let has: Vec<_> = rows.iter().filter(|r| r.text == *line).collect();
            assert_eq!(has.len(), 1, "{case:?}: lines {line}");
            assert_eq!(has[0].parent, page[0].id, "{case:?}: {line} below {title}");
        }
        assert_eq!(
            device.files_of(title),
            std::slice::from_ref(lines),
            "{case:?}: files of {title}"
        );
    }
}

/// While the share leaves, a page below its top page can be told as waiting.
fn is_of_a_page_that_waits(notice: &str, pages: &[(String, Vec<String>)]) -> bool {
    notice.starts_with("NoFile: ")
        && notice.contains("could not leave Holon yet")
        && pages
            .iter()
            .any(|(title, _)| notice.contains(&format!("/{title}.org was deleted")))
}

/// Away from this device, and no notice about it stands.
pub(super) async fn has_left(device: &Device, case: &Case, pages: &[(String, Vec<String>)], home: &str) {
    is_away(device, case, pages, home).await;
    let mut now = device.notices();
    now.retain(|notice| !is_of_a_folder(notice) && !is_of_a_copy(notice));
    assert_eq!(now, Vec::<String>::new(), "{case:?}");
}

/// A folder that loses its last page file is told for each page, shared or not.
fn is_of_a_folder(notice: &str) -> bool {
    notice.starts_with("FolderEmptied: ")
}

fn is_of_a_copy(notice: &str) -> bool {
    notice.starts_with("KeptCopy: ") || notice.starts_with("GoneAtStart: ")
}

/// Gives what the user was told on the way, without the notices of folders.
async fn page_goes(case: Case) -> BTreeSet<String> {
    let (owner, guest, share) = share(&case).await;
    let (mut loses, mut keeps, home) = if case.own {
        (owner, guest, "HomeA")
    } else {
        (guest, owner, "HomeB")
    };
    let pages = shared_pages(&case);
    let before = keeps.whole().await;
    let here = loses.whole().await;
    let going = match case.goes {
        Goes::Top => &pages[..1],
        Goes::All => &pages[..],
        Goes::Below => &pages[1..2],
    };
    let titles: Vec<String> = going.iter().map(|(title, _)| title.clone()).collect();

    let store = loses.store.clone();
    let hold = store.exit.hold.lock().await;
    let gone = files_go(&loses, &case, &titles);
    if case.goes == Goes::Below {
        let refused = || !store.refused().is_empty();
        until(&loses.world, "at the refusal", refused).await;
    } else {
        until(&loses.world, "at the exit", || store.exit.came() > 0).await;
        if case.below_first {
            tokio::time::sleep(HEAD_START).await;
            loses.send(&share).await;
            assert_eq!(keeps.whole().await, before, "{case:?}: before the exit");
        }
        if case.killed {
            let ended = loses.world.app.shutdown.shutdown(BUDGET).await;
            ended.expect("the loop goes away without a quit");
        }
    }
    drop(hold);
    if case.killed {
        loses.start().await;
    }
    let mut told = loses.at_rest(NO_NEW_TRY).await;
    told.retain(|notice| !is_of_a_page_that_waits(notice, &pages[1..]));
    loses.send(&share).await;
    keeps.at_rest(QUIET).await;
    assert_eq!(keeps.whole().await, before, "{case:?}: after the exit");

    if case.goes == Goes::Below {
        assert_eq!(
            loses.whole().await,
            here,
            "{case:?}: the file is there again"
        );
        let now = loses.notices();
        assert!(
            now.len() == 1 && now[0].contains("shared"),
            "{case:?}: {now:?}"
        );
    } else {
        has_left(&loses, &case, &pages, home).await;
        let copies = loses.copies(&case, &pages);
        assert_eq!(loses.told_copies(), copies, "{case:?}: the copies");
    }
    let refused = store.refused();
    loses.restart().await;
    told.extend(loses.at_rest(NO_NEW_TRY).await);
    assert_eq!(
        store.refused(),
        refused,
        "{case:?}: tried again after the start"
    );
    if case.goes == Goes::Below {
        assert_eq!(loses.whole().await, here, "{case:?}: after the restart");
        assert_eq!(refused.len(), 1, "{case:?}: tried again: {refused:?}");
    } else {
        has_left(&loses, &case, &pages, home).await;
        if case.comes_back {
            files_come_back(&loses, case.act, &gone);
            loses.has(&texts(going), true).await;
            loses.at_rest(QUIET).await;
            is_there_once(&loses, &case, going).await;
            loses.restart().await;
            loses.at_rest(QUIET).await;
            is_there_once(&loses, &case, going).await;
        }
    }
    loses.copies(&case, &pages);
    loses.send(&share).await;
    keeps.at_rest(QUIET).await;
    assert_eq!(keeps.whole().await, before, "{case:?}: the other device");
    keeps.restart().await;
    keeps.at_rest(QUIET).await;
    assert_eq!(
        keeps.whole().await,
        before,
        "{case:?}: the other device, restarted"
    );
    loses.close().await;
    keeps.close().await;
    told.retain(|notice| !is_of_a_folder(notice));
    told
}

fn case() -> impl Strategy<Value = Case> {
    (
        any::<bool>(),
        prop_oneof![
            Just(Act::Deleted),
            Just(Act::MovedOut),
            Just(Act::GitSwitch)
        ],
        prop_oneof![Just(Goes::Top), Just(Goes::All)],
        1..4usize,
        0..3usize,
        any::<[bool; 4]>(),
    )
        .prop_map(
            |(own, act, goes, lines, below, [folder, below_first, killed, comes_back])| Case {
                own,
                act,
                goes,
                lines,
                below,
                folder,
                below_first,
                killed,
                comes_back,
            },
        )
}

/// A folder with a shared page and two pages below it goes, and the pages below
/// are decided first.
pub(super) const FOLDER: Case = Case {
    own: false,
    act: Act::GitSwitch,
    goes: Goes::All,
    lines: 2,
    below: 2,
    folder: true,
    below_first: true,
    killed: false,
    comes_back: true,
};

/// The cases wait most of their time, so many run at once. A red one does not
/// end the others.
async fn each(cases: Vec<Case>) -> Vec<BTreeSet<String>> {
    let all = cases.len();
    let cases = cases.into_iter().map(|case| async move {
        let end = AssertUnwindSafe(page_goes(case)).catch_unwind().await;
        eprintln!("{} {case:?}", if end.is_ok() { "GREEN" } else { "RED" });
        end.ok()
    });
    let cases = futures::stream::iter(cases);
    let told: Vec<_> = futures::StreamExt::collect(futures::StreamExt::buffered(cases, 8)).await;
    let told: Vec<_> = told.into_iter().flatten().collect();
    assert_eq!(told.len(), all, "green cases of all");
    told
}

fn run(cases: Vec<Case>) -> Vec<BTreeSet<String>> {
    eprintln!("{cases:#?}");
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    rt.block_on(each(cases))
}

#[test]
fn a_shared_page_whose_file_goes_stays_whole_on_the_other_device() {
    let mut cases = Vec::new();
    for own in [false, true] {
        cases.extend([
            Case { own, ..FOLDER },
            Case {
                own,
                killed: true,
                ..FOLDER
            },
            Case {
                own,
                act: Act::Deleted,
                goes: Goes::Top,
                below: 0,
                folder: false,
                ..FOLDER
            },
            Case {
                own,
                act: Act::MovedOut,
                goes: Goes::Top,
                killed: true,
                ..FOLDER
            },
            Case {
                own,
                below: 0,
                ..FOLDER
            },
            Case {
                own,
                below: 0,
                killed: true,
                ..FOLDER
            },
        ]);
    }
    run(cases);
}

/// The same for drawn cases. They do not shrink: one takes half a minute, and
/// is small.
#[test]
fn a_drawn_shared_page_whose_file_goes_stays_whole_on_the_other_device() {
    let mut runner = TestRunner::new(Config::default());
    let cases = (0..6).map(|_| case().new_tree(&mut runner).expect("a case").current());
    run(cases.collect());
}

/// All cases. The share stays, so the page below stays for everybody.
#[test]
fn a_page_below_a_shared_page_gets_its_file_again() {
    let mut cases = Vec::new();
    for own in [false, true] {
        for act in [Act::Deleted, Act::MovedOut, Act::GitSwitch] {
            cases.push(Case {
                own,
                act,
                goes: Goes::Below,
                folder: false,
                ..FOLDER
            });
        }
    }
    run(cases);
}

/// All orders of the jobs that a git switch can give.
#[test]
fn nobody_is_told_about_pages_that_go_with_their_share() {
    let told = run([false, true]
        .map(|below_first| Case {
            below_first,
            ..FOLDER
        })
        .to_vec());
    assert_eq!(told, [BTreeSet::new(), BTreeSet::new()]);
}
