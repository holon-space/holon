//! A task that waits for something nobody can do has a notice, from the org
//! text to the condition bus, as long as it is so.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::Value;
use holon_api::streaming::Change as RowUpdate;
use holon_conditions::Condition;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionChange;
use holon_conditions::ConditionKind;
use holon_conditions::ConditionPlacement;
use holon_conditions::FileSyncKind;
use holon_core::storage::types::StorageEntity;
use holon_file_sync::file_port::DiskSeen;
use holon_file_sync::file_port::Failure;
use holon_file_sync::file_port::FileChange;
use holon_file_sync::file_port::FileEnd;
use holon_file_sync::file_port::FilePort;
use holon_file_sync::file_port::KeptCopy;
use holon_file_sync::file_port::ListError;
use holon_file_sync::file_port::Listing;
use holon_file_sync::file_port::Scope;
use holon_file_sync::file_port::SlotEnd;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::file_port::SlotSeen;
use holon_file_sync::file_port::WithoutAnswer;
use holon_file_sync::listing::Known;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::Reason;
use holon_file_sync::types::Stamp;
use holon_file_sync::types::TextHash;
use holon_file_sync::types::WallTime;
use holon_file_sync_ports::disk::DiskFiles;
use holon_frontend::config::CrdtPreferences;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use holon_orgmode::di::OrgModeConfig;
use proptest::prelude::*;
use tokio_stream::StreamExt;

use crate::first_start_shows_home::JOURNALS;
use crate::first_start_shows_home::LATE_TEXT;
use crate::first_start_shows_home::main_shows;
use crate::first_start_shows_home::start;

const DEADLINE: Duration = Duration::from_secs(20);
/// Long enough for a watch that does not wait for the import to raise a notice.
const HOLD: Duration = Duration::from_millis(500);
const FILES: usize = 2;
const TASKS_PER_FILE: usize = 3;
const TASKS: usize = FILES * TASKS_PER_FILE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    NoTask,
    Todo,
    Done,
    Question,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Task {
    state: State,
    /// The text starts with `>`: it waits for the task before it.
    after_sibling: bool,
    requires: BTreeSet<usize>,
}

/// The headlines of one file, in order.
type File = Vec<(usize, Task)>;

#[derive(Debug, Clone)]
enum Change {
    /// Puts task `slot` of the file at `position`, also when it is there.
    Put {
        slot: usize,
        position: usize,
        task: Task,
    },
    Remove {
        slot: usize,
    },
}

/// One write of one file.
#[derive(Debug, Clone)]
struct Write {
    file: usize,
    changes: Vec<Change>,
}

#[derive(Debug, Clone)]
struct Case {
    /// In the vault before Holon starts.
    before: Vec<Write>,
    writes: Vec<Write>,
    /// One more file is read only after that many of `writes`; 0: no such file.
    held_writes: usize,
}

/// The vault and the store at the start of a case.
#[derive(Debug, Clone, Copy)]
struct Start {
    crdt: bool,
    title_file: TitleFile,
}

/// Since when [`TITLE_FILE`] stands beside [`OLD_TEXT`], which shows the lines.
#[derive(Debug, Clone, Copy, PartialEq)]
enum TitleFile {
    None,
    /// Holon ran before and has all other files of the vault.
    Restart,
    /// The database is new. The files are read in the order of their names.
    FirstStart {
        title_first: bool,
    },
}

impl TitleFile {
    fn old_file(self) -> &'static str {
        match self {
            Self::FirstStart { title_first: true } => "Z old.org",
            _ => "A old.org",
        }
    }
}

const FRESH: Start = Start {
    crdt: true,
    title_file: TitleFile::None,
};

const OLD_TEXT: &str = "#+ID: old\n* Part 1\n:PROPERTIES:\n:ID: part-1\n:END:\n\
                        ** word\n:PROPERTIES:\n:ID: part-word\n:END:\n";
const TITLE_FILE: (&str, &str) = ("Part 1.org", "#+ID: part-1\n#+TITLE: Part 1\n");

fn write_to(files: &mut [File], write: &Write) {
    let list = &mut files[write.file];
    for change in &write.changes {
        let (Change::Put { slot, .. } | Change::Remove { slot }) = change;
        let id = write.file * TASKS_PER_FILE + slot;
        list.retain(|(other, _)| *other != id);
        if let Change::Put { position, task, .. } = change {
            list.insert((*position).min(list.len()), (id, task.clone()));
        }
    }
}

/// The rule of the drawn cases: a line that comes back has each value that it
/// had last, or one that it never had. With an older value, its last one stands
/// for as long as Holon keeps the text that had it (`SLOT_KEPT_MS`).
fn no_older_value_comes_back<'a>(writes: impl IntoIterator<Item = &'a mut Write>) {
    let mut had: BTreeMap<usize, Vec<Task>> = BTreeMap::new();
    let mut gone = BTreeSet::new();
    for write in writes {
        for change in &mut write.changes {
            let (Change::Put { slot, .. } | Change::Remove { slot }) = change;
            let id = write.file * TASKS_PER_FILE + *slot;
            let had = had.entry(id).or_default();
            let Change::Put { task, .. } = change else {
                gone.insert(id);
                continue;
            };
            if let (true, Some(last)) = (gone.remove(&id), had.last()) {
                if had.iter().any(|old| old.state == task.state) {
                    task.state = last.state;
                }
                if had
                    .iter()
                    .any(|old| old.after_sibling == task.after_sibling)
                {
                    task.after_sibling = last.after_sibling;
                }
                if had.iter().any(|old| old.requires == task.requires) {
                    task.requires.clone_from(&last.requires);
                }
            }
            had.push(task.clone());
        }
    }
}

fn block_id(task: usize) -> String {
    format!("block:wait-{task}")
}

fn org(file: usize, list: &File, version: usize) -> String {
    let mut text = String::new();
    for (id, task) in list {
        let keyword = match task.state {
            State::NoTask => "",
            State::Todo => "TODO ",
            State::Done => "DONE ",
            State::Question => "? ",
        };
        let arrow = if task.after_sibling { "> " } else { "" };
        text += &format!("* {keyword}{arrow}item {id}\n:PROPERTIES:\n:ID: wait-{id}\n");
        if !task.requires.is_empty() {
            let ids: Vec<String> = task
                .requires
                .iter()
                .map(|id| format!("wait-{id}"))
                .collect();
            text += &format!(":REQUIRES: {}\n", ids.join(" "));
        }
        text += ":END:\n";
    }
    text += &format!("* version {version}\n:PROPERTIES:\n:ID: version-{file}\n:END:\n");
    text
}

/// Subject and kind, with the blocks that the notice names.
type Notices = BTreeMap<(String, &'static str), Vec<String>>;

fn expected(files: &[File]) -> Notices {
    let tasks: BTreeMap<usize, &Task> = files
        .iter()
        .flatten()
        .map(|(id, task)| (*id, task))
        .collect();
    let is_open = |id: usize| tasks.get(&id).is_some_and(|task| task.state == State::Todo);
    let mut targets: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    for list in files {
        let mut before = None;
        for (id, task) in list {
            let mut all = task.requires.clone();
            all.extend(before.filter(|_| task.after_sibling));
            if is_open(*id) {
                targets.insert(*id, all);
            }
            if task.state != State::NoTask {
                before = Some(*id);
            }
        }
    }
    let mut awaits = targets.clone();
    for _ in 0..TASKS {
        for id in 0..TASKS {
            let further: Vec<usize> = awaits
                .get(&id)
                .into_iter()
                .flatten()
                .filter_map(|target| awaits.get(target))
                .flatten()
                .copied()
                .collect();
            awaits.entry(id).or_default().extend(further);
        }
    }
    let mut notices = Notices::new();
    for (id, targets) in &targets {
        let mut add = |kind, named: Vec<usize>| {
            if !named.is_empty() {
                let named = named.into_iter().map(block_id).collect();
                notices.insert((block_id(*id), kind), named);
            }
        };
        let of = |wanted: &dyn Fn(usize) -> bool| -> Vec<usize> {
            targets
                .iter()
                .copied()
                .filter(|target| wanted(*target))
                .collect()
        };
        add(
            ConditionKind::REQUIRED_TARGET_MISSING,
            of(&|target| !tasks.contains_key(&target)),
        );
        add(
            ConditionKind::REQUIRED_TARGET_WITHOUT_STATE,
            of(&|target| {
                tasks
                    .get(&target)
                    .is_some_and(|task| task.state == State::NoTask)
            }),
        );
        let members = (0..TASKS)
            .filter(|other| awaits[id].contains(other) && awaits[other].contains(id))
            .collect();
        add(ConditionKind::REQUIREMENT_CIRCLE, members);
    }
    notices
}

/// `None` for a condition that is not shown on a row.
fn notice(condition: &Condition) -> Option<((String, &'static str), Vec<String>)> {
    let named = match &condition.reason {
        ConditionKind::RequiredTargetMissing { targets }
        | ConditionKind::RequiredTargetWithoutState { targets } => targets,
        ConditionKind::RequirementCircle { members } => members,
        other => {
            assert_ne!(other.profile().placement(), ConditionPlacement::Row);
            return None;
        }
    };
    let key = condition.condition_key();
    Some(((key.subject, key.kind), named.clone()))
}

fn shown(bus: &ConditionBus) -> Notices {
    bus.current().iter().filter_map(notice).collect()
}

/// Each raised notice is true in one of `states`, and one that is the same in
/// all of them stays.
fn assert_true_notices(
    changes: &mut tokio::sync::broadcast::Receiver<ConditionChange>,
    states: &[Notices],
) {
    use tokio::sync::broadcast::error::TryRecvError;
    loop {
        match changes.try_recv() {
            Ok(ConditionChange::Raised(condition)) => {
                if let Some((key, named)) = notice(&condition) {
                    assert!(
                        states
                            .iter()
                            .any(|notices| notices.get(&key) == Some(&named)),
                        "raised {key:?} {named:?}, the states are {states:?}"
                    );
                }
            }
            Ok(ConditionChange::Cleared(key)) => {
                let key = (key.subject, key.kind);
                assert!(
                    states.iter().any(|state| state.get(&key).is_none())
                        || states
                            .iter()
                            .any(|state| state.get(&key) != states[0].get(&key)),
                    "cleared {key:?}, which stays, the states are {states:?}"
                );
            }
            Err(TryRecvError::Empty) => return,
            Err(error) => panic!("the bus lost a change: {error}"),
        }
    }
}

const BLOCKS: &str = "SELECT id, parent_id, sort_key, content, \
                      json_extract(properties, '$.task_state') AS task_state, requires FROM block";

/// The commits of the store: the import of one file can make more than one, a
/// new headline first stands behind the old ones.
struct Commits {
    stream: holon_turso::turso::RowChangeStream,
    blocks: BTreeMap<String, StorageEntity>,
}

impl Commits {
    async fn of(engine: &holon::api::BackendEngine) -> Self {
        let watch = engine.matview_manager().watch(BLOCKS).await.unwrap();
        let blocks = watch.initial_rows.into_iter();
        Self {
            stream: watch.stream,
            blocks: blocks.map(|row| (string(&row, "id"), row)).collect(),
        }
    }

    /// The notices of each commit until the store holds `files`.
    async fn until(&mut self, files: &[File]) -> Vec<Notices> {
        let wanted = by_order(files.iter().cloned());
        let mut states = vec![expected(&files_of(self.blocks.values()))];
        while by_order(files_of(self.blocks.values())) != wanted {
            let batch = tokio::time::timeout(DEADLINE, self.stream.next()).await;
            let batch = batch
                .unwrap_or_else(|_| {
                    let held = files_of(self.blocks.values());
                    panic!("the store holds {held:?}, not {files:?}")
                })
                .expect("the watch ended");
            for change in batch.inner.items {
                match change.into() {
                    RowUpdate::Created { data, .. } | RowUpdate::Updated { data, .. } => {
                        self.blocks.insert(string(&data, "id"), data);
                    }
                    RowUpdate::Deleted { id, .. } => {
                        self.blocks.remove(&id);
                    }
                    RowUpdate::FieldsChanged { .. } => panic!("a watch sent changed fields"),
                }
            }
            states.push(expected(&files_of(self.blocks.values())));
        }
        states
    }
}

fn files_of<'a>(blocks: impl IntoIterator<Item = &'a StorageEntity>) -> Vec<File> {
    let mut files: BTreeMap<String, Vec<(String, usize, Task)>> = BTreeMap::new();
    for row in blocks {
        let id = string(row, "id");
        let Some(id) = id.strip_prefix("block:wait-") else {
            continue;
        };
        let state = match row.get("task_state").unwrap() {
            Value::Null => State::NoTask,
            Value::String(keyword) if keyword == "TODO" => State::Todo,
            Value::String(keyword) if keyword == "DONE" => State::Done,
            Value::String(keyword) if keyword == "?" => State::Question,
            other => panic!("unexpected state {other:?}"),
        };
        let requires: Vec<String> = match row.get("requires").unwrap() {
            Value::Array(ids) => ids
                .iter()
                .map(|id| id.as_string().unwrap().into())
                .collect(),
            Value::String(text) | Value::Json(text) => serde_json::from_str(text).unwrap(),
            other => panic!("unexpected requirements {other:?}"),
        };
        let number = |id: &String| id.strip_prefix("block:wait-").unwrap().parse().unwrap();
        let task = Task {
            state,
            after_sibling: string(row, "content").starts_with("> "),
            requires: requires.iter().map(number).collect(),
        };
        files.entry(string(row, "parent_id")).or_default().push((
            string(row, "sort_key"),
            id.parse().unwrap(),
            task,
        ));
    }
    files
        .into_values()
        .map(|mut file| {
            file.sort_by(|a, b| a.0.cmp(&b.0));
            file.into_iter().map(|(_, id, task)| (id, task)).collect()
        })
        .collect()
}

async fn stored_files(engine: &holon::api::BackendEngine) -> Vec<File> {
    let rows = engine.db_handle().query(BLOCKS, HashMap::new()).await;
    files_of(&rows.unwrap())
}

/// The files that have a task, in a fixed order.
fn by_order(files: impl IntoIterator<Item = File>) -> BTreeMap<usize, File> {
    files
        .into_iter()
        .filter_map(|file| Some((file.first()?.0 / TASKS_PER_FILE, file)))
        .collect()
}

fn string(row: &StorageEntity, column: &str) -> String {
    row.get(column).unwrap().as_string().unwrap().to_string()
}

async fn stored_version(engine: &holon::api::BackendEngine, file: usize) -> Option<String> {
    let rows = engine
        .db_handle()
        .query(
            &format!("SELECT content FROM block WHERE id = 'block:version-{file}'"),
            HashMap::new(),
        )
        .await
        .unwrap();
    let content = rows.first()?.get("content").unwrap();
    Some(content.as_string().unwrap().to_string())
}

fn file_name(file: usize) -> String {
    format!("list{file}.org")
}

/// The line of Holon at the top of a file, and the text of the user below it.
fn parts(text: &str) -> (&str, &str) {
    let end = match text.starts_with("#+ID: ") {
        true => text.find('\n').unwrap() + 1,
        false => 0,
    };
    text.split_at(end)
}

fn on_disk(root: &Path, file: usize) -> String {
    std::fs::read_to_string(root.join(file_name(file))).unwrap()
}

/// Saves as an editor does: the line of Holon stays. Answers if there was one.
fn save_over(path: &Path, text: &str) -> bool {
    let old = std::fs::read_to_string(path).unwrap();
    let line = parts(&old).0;
    std::fs::write(path, format!("{line}{text}")).unwrap();
    !line.is_empty()
}

/// The user sees `seen` in the file and changes it to `text`.
async fn save(root: &Path, file: usize, seen: &str, text: &str) -> bool {
    let start = Instant::now();
    while parts(&on_disk(root, file)).1 != seen {
        assert!(
            start.elapsed() < DEADLINE,
            "list{file} holds\n{}\nnot\n{seen}",
            on_disk(root, file)
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    save_over(&root.join(file_name(file)), text)
}

/// The saves that came between Holon's read of a file and its own write.
#[derive(Default)]
struct Crossings {
    /// The user saves this text just before the next write of the file.
    next: Mutex<Option<(String, String)>>,
    /// File and text of each save that came off with a write.
    seen: Mutex<Vec<(String, String)>>,
}

impl Crossings {
    fn before_write(&self, root: &Path, path: &FileKey) {
        let mut next = self.next.lock().unwrap();
        if next.as_ref().is_some_and(|(file, _)| file == path.as_str()) {
            let (file, text) = next.take().unwrap();
            save_over(&root.join(file), &text);
        }
    }

    fn has(&self, file: usize, text: &str) -> bool {
        let seen = self.seen.lock().unwrap();
        seen.iter()
            .any(|(path, off)| *path == file_name(file) && parts(off).1 == text)
    }
}

/// The lines of the file after a save without `stay` crossed a write of Holon:
/// the save, and `stay` at the places that Holon gave them.
async fn with_lines_that_stay(
    root: &Path,
    file: usize,
    saved: &File,
    stay: &File,
    version: usize,
) -> File {
    let start = Instant::now();
    let tasks: BTreeMap<usize, &Task> = saved
        .iter()
        .chain(stay)
        .map(|(id, task)| (*id, task))
        .collect();
    let ids = loop {
        let text = on_disk(root, file);
        let ids: Vec<usize> = text
            .lines()
            .filter_map(|line| line.strip_prefix(":ID: wait-"))
            .map(|id| id.parse().unwrap())
            .collect();
        if text.contains(&format!("* version {version}\n")) && ids.len() == tasks.len() {
            break ids;
        }
        assert!(
            start.elapsed() < DEADLINE,
            "the save and {stay:?} are not in the file:\n{text}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let kept: Vec<usize> = ids
        .iter()
        .copied()
        .filter(|id| stay.iter().all(|(other, _)| other != id))
        .collect();
    let order: Vec<usize> = saved.iter().map(|(id, _)| *id).collect();
    assert_eq!(kept, order, "the order of the save");
    ids.into_iter().map(|id| (id, tasks[&id].clone())).collect()
}

fn file_notices(bus: &ConditionBus) -> Vec<(FileSyncKind, String)> {
    bus.current()
        .into_iter()
        .filter_map(|condition| match condition.reason {
            ConditionKind::FileSync(notice) => Some((notice.kind, format!("{:?}", notice.detail))),
            _ => None,
        })
        .collect()
}

async fn has_notice_of_lines_that_stay(bus: &ConditionBus, file: usize, stay: &File) {
    let start = Instant::now();
    loop {
        let shown = file_notices(bus);
        if shown.iter().any(|(kind, detail)| {
            *kind == FileSyncKind::LinesStay
                && detail.contains(&format!("list{file}"))
                && detail.contains(&format!("{} line", stay.len()))
        }) {
            return;
        }
        assert!(
            start.elapsed() < DEADLINE,
            "no notice that {stay:?} of list{file} stay: {shown:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub(crate) const HELD: &str = "held.org";

/// The real files; the read of [`HELD`] ends when `released` says so.
pub(crate) struct HeldFiles {
    files: DiskFiles,
    root: PathBuf,
    crossings: Arc<Crossings>,
    released: tokio::sync::watch::Receiver<bool>,
}

impl HeldFiles {
    pub(crate) fn new(root: &Path, released: tokio::sync::watch::Receiver<bool>) -> Self {
        Self {
            files: DiskFiles::open(root, ["org"]),
            root: root.to_path_buf(),
            crossings: Arc::default(),
            released,
        }
    }
}

#[async_trait::async_trait]
impl FilePort for HeldFiles {
    async fn read(&self, file: &FileKey) -> DiskSeen {
        if file.as_str() == HELD {
            let mut released = self.released.clone();
            released.wait_for(|released| *released).await.unwrap();
        }
        self.files.read(file).await
    }

    async fn list(&self, scope: &Scope, known: Option<Known>) -> Result<Listing, ListError> {
        self.files.list(scope, known).await
    }

    async fn change(&self, change: &FileChange, slot: &SlotName) -> FileEnd {
        let FileChange::Exchange { path, expect, .. } = change else {
            return self.files.change(change, slot).await;
        };
        self.crossings.before_write(&self.root, path);
        let end = self.files.change(change, slot).await;
        if let FileEnd::Changed {
            came_off: Some(off),
            ..
        } = &end
        {
            if off.text != expect.text {
                let seen = (path.as_str().to_string(), off.text.to_string());
                self.crossings.seen.lock().unwrap().push(seen);
            }
        }
        end
    }

    async fn free_slot(&self, file: &FileKey) -> Result<SlotName, Failure> {
        self.files.free_slot(file).await
    }

    async fn look_at_slot(&self, slot: &SlotName) -> SlotSeen {
        self.files.look_at_slot(slot).await
    }

    async fn read_slot(&self, slot: &SlotName) -> DiskSeen {
        self.files.read_slot(slot).await
    }

    async fn remove_slot(
        &self,
        slot: &SlotName,
        decided: &(Stamp, TextHash),
        without_answer: WithoutAnswer,
    ) -> SlotEnd {
        self.files.remove_slot(slot, decided, without_answer).await
    }

    async fn keep(&self, copy: &KeptCopy, at: WallTime) -> Result<FileKey, Reason> {
        self.files.keep(copy, at).await
    }
}

async fn boot(
    root: &Path,
    start: Start,
    bus: &Arc<ConditionBus>,
    crossings: &Arc<Crossings>,
    released: &tokio::sync::watch::Receiver<bool>,
) -> (
    Arc<holon_frontend::FrontendSession>,
    Arc<holon::api::BackendEngine>,
    fluxdi::Injector,
) {
    let port_crossings = Arc::clone(crossings);
    let released = released.clone();
    let session_config = SessionConfig::new(
        holon_api::UiInfo::permissive(),
        Arc::new(holon_api::SystemClock),
    );
    crate::isolated_boot::new_from_config_with_di(
        HolonConfig {
            db_path: Some(root.join("waiting-notices.db")),
            vault: VaultConfig {
                root: Some(root.to_path_buf()),
            },
            crdt: CrdtPreferences {
                enabled: Some(start.crdt),
                ..Default::default()
            },
            ..Default::default()
        },
        match start.title_file {
            TitleFile::None => session_config,
            // As in the shipped app: the check says what does not come.
            TitleFile::Restart | TitleFile::FirstStart { .. } => session_config.without_wait(),
        },
        root.to_path_buf(),
        HashSet::new(),
        Arc::clone(bus),
        move |injector| {
            injector.override_provider::<dyn FilePort>(fluxdi::Provider::root(move |r| {
                let root = &r.resolve::<OrgModeConfig>().root_directory;
                Arc::new(HeldFiles {
                    files: DiskFiles::open(root, ["org"]),
                    root: root.clone(),
                    crossings: Arc::clone(&port_crossings),
                    released: released.clone(),
                }) as Arc<dyn FilePort>
            }));
            Ok(())
        },
        |injector| injector.clone(),
    )
    .await
    .expect("session boots")
}

/// The save of the write `crossed` comes just before a write of Holon into the
/// same file. Answers how many saves kept the line of Holon.
async fn check(case: &Case, start: Start, crossed: Option<usize>) -> usize {
    let dir = tempfile::tempdir().unwrap();
    let mut files = vec![File::new(); FILES];
    for write in &case.before {
        write_to(&mut files, write);
    }
    for (file, list) in files.iter().enumerate() {
        std::fs::write(dir.path().join(file_name(file)), org(file, list, 0)).unwrap();
    }
    let bus = Arc::new(ConditionBus::new());
    let mut changes = bus.subscribe().changes;
    let held_writes = case.held_writes;
    let (release, released) = tokio::sync::watch::channel(false);
    let crossings = Arc::new(Crossings::default());
    if start.title_file != TitleFile::None {
        std::fs::write(dir.path().join(start.title_file.old_file()), OLD_TEXT).unwrap();
    }
    if start.title_file == TitleFile::Restart {
        let first = Start {
            title_file: TitleFile::None,
            ..start
        };
        let bus = Arc::new(ConditionBus::new());
        let (_session, _, injector) = boot(dir.path(), first, &bus, &crossings, &released).await;
        let sync = injector
            .resolve_async::<holon_app::file_sync::FileSyncStarted>()
            .await;
        tokio::time::timeout(DEADLINE, sync.handle.wait_at_rest())
            .await
            .expect("the first session comes to rest")
            .unwrap();
        holon_app::shutdown_session(&injector).await.unwrap();
    }
    if start.title_file != TitleFile::None {
        std::fs::write(dir.path().join(TITLE_FILE.0), TITLE_FILE.1).unwrap();
    }
    if held_writes > 0 {
        std::fs::write(dir.path().join(HELD), "* Held\n").unwrap();
    }
    let (_session, engine, injector) = boot(dir.path(), start, &bus, &crossings, &released).await;
    let sync = injector
        .resolve_async::<holon_app::file_sync::FileSyncStarted>()
        .await;

    let mut commits: Option<Commits> = None;
    let mut old = Notices::new();
    let mut texts: Vec<String> = files
        .iter()
        .enumerate()
        .map(|(n, f)| org(n, f, 0))
        .collect();
    let mut kept_lines = 0;
    let mut steps = vec![None];
    steps.extend(case.writes.iter().map(Some));
    for (version, write) in steps.into_iter().enumerate() {
        let before = files.clone();
        let mut saved_text = String::new();
        let written = match write {
            None => 0..FILES,
            Some(write) => {
                write_to(&mut files, write);
                saved_text = org(write.file, &files[write.file], version);
                let text = saved_text.clone();
                if crossed.map(|index| index + 1) == Some(version) {
                    *crossings.next.lock().unwrap() = Some((file_name(write.file), text));
                    let first = &mut files[write.file][0];
                    edit_in_holon(&engine, first.0).await;
                    first.1.after_sibling = true;
                } else {
                    let kept = save(dir.path(), write.file, &texts[write.file], &text).await;
                    kept_lines += usize::from(kept);
                }
                write.file..write.file + 1
            }
        };
        let start = Instant::now();
        for file in written {
            while stored_version(&engine, file).await != Some(format!("version {version}")) {
                assert!(
                    start.elapsed() < DEADLINE,
                    "file {file} was not read: {write:?}"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        if let Some(Write { file, .. }) = write {
            let saved = &files[*file];
            let mut stay = before[*file].clone();
            stay.retain(|(id, _)| saved.iter().all(|(other, _)| other != id));
            if !stay.is_empty() && crossings.has(*file, &saved_text) {
                files[*file] = with_lines_that_stay(dir.path(), *file, saved, &stay, version).await;
                has_notice_of_lines_that_stay(&bus, *file, &stay).await;
            }
            texts[*file] = org(*file, &files[*file], version);
        }
        let new = expected(&files);
        if version < held_writes {
            tokio::time::sleep(HOLD).await;
            assert_true_notices(&mut changes, &[Notices::new()]);
            continue;
        }
        if held_writes > 0 && version == held_writes {
            Commits::of(&engine).await.until(&files).await;
            assert_true_notices(&mut changes, &[Notices::new()]);
            release.send_replace(true);
        }
        let home = Some(Value::String(JOURNALS.into()));
        while shown(&bus) != new
            || main_shows(&engine).await != home
            || by_order(stored_files(&engine).await) != by_order(files.iter().cloned())
            || !(0..FILES).all(|file| parts(&on_disk(dir.path(), file)).1 == texts[file])
        {
            assert!(
                start.elapsed() < DEADLINE,
                "after {write:?} Main shows {:?}, the notices are {:?}, not {new:?}\nthe store holds {:?}, not \
                 {files:?}\n{:?}\n{:?}\n{}",
                main_shows(&engine).await,
                shown(&bus),
                stored_files(&engine).await,
                sync.handle.state().borrow(),
                file_notices(&bus),
                (0..FILES)
                    .map(|file| on_disk(dir.path(), file))
                    .collect::<String>()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let states = match &mut commits {
            Some(commits) => commits.until(&files).await,
            // The notices start after the import.
            None => vec![old, new.clone()],
        };
        assert_true_notices(&mut changes, &states);
        if commits.is_none() {
            commits = Some(Commits::of(&engine).await);
        }
        old = new;
    }
    tokio::time::timeout(DEADLINE, sync.handle.wait_at_rest())
        .await
        .expect("the file sync comes to rest")
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(shown(&bus), old, "after the last write");
    assert_eq!(
        by_order(stored_files(&engine).await),
        by_order(files.iter().cloned()),
        "the store after the last write, {:?}",
        file_notices(&bus)
    );
    for (file, text) in texts.iter().enumerate() {
        let on_disk = on_disk(dir.path(), file);
        assert_eq!(parts(&on_disk).1, text, "{:?}", file_notices(&bus));
    }
    assert_true_notices(&mut changes, &[old]);
    if start.title_file != TitleFile::None {
        holon_app::shutdown_session(&injector).await.unwrap();
        for (file, text) in [(start.title_file.old_file(), OLD_TEXT), TITLE_FILE] {
            let on_disk = std::fs::read_to_string(dir.path().join(file)).unwrap();
            assert_eq!(on_disk, text, "{file} is not as it was");
        }
    }
    assert!(
        crossings.next.lock().unwrap().is_none(),
        "Holon wrote nothing that the save could cross"
    );
    kept_lines
}

async fn edit_in_holon(engine: &holon::api::BackendEngine, task: usize) {
    let params = [
        ("id", block_id(task)),
        ("field", "content".to_string()),
        ("value", format!("> item {task}")),
    ];
    let params = params
        .into_iter()
        .map(|(name, value)| (name.into(), Value::String(value)))
        .collect();
    engine
        .execute_operation(
            &EntityName::new("block"),
            "set_field",
            params,
            OpOrigin::User,
        )
        .await
        .unwrap();
}

fn run(case: &Case) -> usize {
    run_with(case, FRESH, None)
}

fn run_with(case: &Case, start: Start, crossed: Option<usize>) -> usize {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(check(case, start, crossed))
}

fn put(slot: usize, state: State, requires: &[usize]) -> Change {
    Change::Put {
        slot,
        position: slot,
        task: Task {
            state,
            after_sibling: false,
            requires: requires.iter().copied().collect(),
        },
    }
}

fn write(file: usize, changes: Vec<Change>) -> Write {
    Write { file, changes }
}

#[test]
fn a_missing_target_has_a_notice_until_it_comes() {
    run(&Case {
        before: vec![write(0, vec![put(0, State::Todo, &[3])])],
        writes: vec![
            write(1, vec![put(0, State::Todo, &[])]),
            write(1, vec![Change::Remove { slot: 0 }]),
            write(1, vec![put(0, State::Todo, &[])]),
            write(1, vec![Change::Remove { slot: 0 }]),
            write(0, vec![put(0, State::Done, &[3])]),
        ],
        held_writes: 0,
    });
}

/// A line that the slot of a write lacks is no deletion: it stays, with a
/// notice, and goes with the next save without it.
#[test]
fn a_save_without_a_line_crosses_a_write_of_holon() {
    let case = Case {
        before: vec![
            write(0, vec![put(0, State::Todo, &[4])]),
            write(1, vec![put(0, State::Todo, &[]), put(1, State::Todo, &[])]),
        ],
        writes: vec![
            write(1, vec![Change::Remove { slot: 1 }]),
            write(1, vec![Change::Remove { slot: 1 }]),
        ],
        held_writes: 0,
    };
    run_with(&case, FRESH, Some(0));
}

/// Another task already waits for the target, so it is known as missing when
/// the write comes.
#[test]
fn a_task_and_its_target_in_one_write() {
    let both = |target| write(1, vec![put(0, target, &[]), put(1, State::Todo, &[3])]);
    let neither = || {
        let gone = [0, 1].map(|slot| Change::Remove { slot });
        write(1, gone.to_vec())
    };
    for target in [State::Todo, State::NoTask] {
        let kept_lines = run(&Case {
            before: vec![write(0, vec![put(0, State::Todo, &[3])])],
            writes: std::iter::repeat_n([both(target), neither()], 5)
                .flatten()
                .collect(),
            held_writes: 0,
        });
        assert!(kept_lines > 0, "no save kept the line of Holon");
    }
}

#[test]
fn a_task_and_its_target_in_two_writes() {
    let task = || write(0, vec![put(0, State::Todo, &[3])]);
    let target = || write(1, vec![put(0, State::Todo, &[])]);
    let no_task = || write(0, vec![Change::Remove { slot: 0 }]);
    let no_target = || write(1, vec![Change::Remove { slot: 0 }]);
    run(&Case {
        before: vec![],
        writes: vec![task(), target(), no_target(), no_task(), target(), task()],
        held_writes: 0,
    });
}

#[test]
fn a_target_without_a_state_has_a_notice_until_it_is_a_task() {
    run(&Case {
        before: vec![],
        writes: vec![
            write(1, vec![put(0, State::NoTask, &[])]),
            write(0, vec![put(0, State::Todo, &[3])]),
            write(1, vec![put(0, State::Todo, &[])]),
        ],
        held_writes: 0,
    });
}

#[test]
fn a_circle_has_a_notice_on_each_member_until_it_opens() {
    let after = Change::Put {
        slot: 1,
        position: 1,
        task: Task {
            state: State::Todo,
            after_sibling: true,
            requires: BTreeSet::new(),
        },
    };
    run(&Case {
        before: vec![write(0, vec![put(0, State::Todo, &[1]), after])],
        writes: vec![
            write(0, vec![put(0, State::Todo, &[3]), put(1, State::Todo, &[])]),
            write(1, vec![put(0, State::Todo, &[0])]),
            write(1, vec![put(0, State::Done, &[0])]),
        ],
        held_writes: 0,
    });
}

/// A note between does not open the circle, a question does.
#[test]
fn an_open_question_between_opens_a_circle_through_the_sibling() {
    let after = Change::Put {
        slot: 2,
        position: 2,
        task: Task {
            state: State::Todo,
            after_sibling: true,
            requires: BTreeSet::new(),
        },
    };
    let between = |state| write(0, vec![put(1, state, &[])]);
    run(&Case {
        before: vec![write(0, vec![put(0, State::Todo, &[2]), after])],
        writes: vec![
            between(State::NoTask),
            between(State::Question),
            write(0, vec![Change::Remove { slot: 1 }]),
            between(State::Question),
        ],
        held_writes: 0,
    });
}

#[test]
fn an_open_target_and_an_open_question_have_no_notice() {
    run(&Case {
        before: vec![write(0, vec![put(0, State::Todo, &[1, 2])])],
        writes: vec![write(
            0,
            vec![put(1, State::Todo, &[]), put(2, State::Question, &[])],
        )],
        held_writes: 0,
    });
}

/// Behind its waiter, the new `>` task would wait for it: a circle.
#[test]
fn a_target_comes_in_front_of_its_waiter() {
    let target = Change::Put {
        slot: 2,
        position: 0,
        task: Task {
            state: State::Todo,
            after_sibling: true,
            requires: BTreeSet::new(),
        },
    };
    run(&Case {
        before: vec![write(0, vec![put(0, State::Todo, &[2])])],
        writes: vec![write(0, vec![target])],
        held_writes: 0,
    });
}

#[test]
fn a_notice_names_only_the_targets_that_are_missing_now() {
    run(&Case {
        before: vec![write(0, vec![put(0, State::Todo, &[3, 4])])],
        writes: vec![
            write(1, vec![put(0, State::Todo, &[])]),
            write(1, vec![Change::Remove { slot: 0 }]),
        ],
        held_writes: 0,
    });
}

#[test]
fn a_target_in_a_file_that_is_imported_later_has_no_notice() {
    run(&Case {
        before: vec![write(0, vec![put(0, State::Todo, &[3])])],
        writes: vec![write(1, vec![put(0, State::Todo, &[])])],
        held_writes: 1,
    });
}

/// The three kinds of notices before the start, and one more after it.
fn notices_beside_a_waiting_title_file(crdt: bool, title_file: TitleFile) {
    let case = Case {
        before: vec![
            write(
                0,
                vec![
                    put(0, State::Todo, &[3]),
                    put(1, State::Todo, &[2]),
                    put(2, State::NoTask, &[]),
                ],
            ),
            write(
                1,
                vec![put(1, State::Todo, &[5]), put(2, State::Todo, &[4])],
            ),
        ],
        writes: vec![
            write(0, vec![put(2, State::Todo, &[3])]),
            write(1, vec![put(0, State::Todo, &[]), put(1, State::Todo, &[])]),
        ],
        held_writes: 0,
    };
    run_with(&case, Start { crdt, title_file }, None);
}

#[test]
fn a_waiting_title_file_holds_no_notice_back_after_a_restart_loro() {
    notices_beside_a_waiting_title_file(true, TitleFile::Restart);
}

#[test]
fn a_waiting_title_file_holds_no_notice_back_after_a_restart_sql() {
    notices_beside_a_waiting_title_file(false, TitleFile::Restart);
}

#[test]
fn a_title_file_before_its_old_file_holds_no_first_start_back_loro() {
    notices_beside_a_waiting_title_file(true, TitleFile::FirstStart { title_first: true });
}

#[test]
fn a_title_file_before_its_old_file_holds_no_first_start_back_sql() {
    notices_beside_a_waiting_title_file(false, TitleFile::FirstStart { title_first: true });
}

#[test]
fn a_title_file_after_its_old_file_holds_no_first_start_back_loro() {
    notices_beside_a_waiting_title_file(true, TitleFile::FirstStart { title_first: false });
}

#[test]
fn a_title_file_after_its_old_file_holds_no_first_start_back_sql() {
    notices_beside_a_waiting_title_file(false, TitleFile::FirstStart { title_first: false });
}

/// The database has the task and its target, and each later pass from the
/// documents fails. An example, not a PBT: the input is one state.
#[tokio::test(flavor = "multi_thread")]
async fn a_task_has_its_notice_when_the_database_refuses_another_line() {
    let ground = tempfile::tempdir().unwrap();
    let vault = ground.path().join("vault");
    holon_app::vault_lock::ensure_vault_dir(&vault).unwrap();
    let mut files = vec![File::new(); FILES];
    let changes = vec![put(0, State::Todo, &[1]), put(1, State::NoTask, &[])];
    write_to(&mut files, &write(0, changes));
    std::fs::write(vault.join(file_name(0)), org(0, &files[0], 0)).unwrap();
    let kind = ConditionKind::REQUIRED_TARGET_WITHOUT_STATE;

    let app = start(&vault, ground.path(), true, false).await;
    app.until_told(kind).await;
    app.refuse_late().await;
    app.stop().await;

    std::fs::write(vault.join("late.org"), LATE_TEXT).unwrap();
    let app = start(&vault, ground.path(), true, false).await;
    app.until_told(ConditionKind::SQL_PROJECTION_FAILED).await;
    app.until_told(kind).await;
    assert_eq!(shown(&app.conditions), expected(&files));
    app.stop_after_refusal().await;
}

fn task() -> impl Strategy<Value = Task> {
    (
        prop_oneof![
            4 => Just(State::Todo),
            1 => Just(State::NoTask),
            1 => Just(State::Done),
            1 => Just(State::Question),
        ],
        prop::bool::weighted(0.3),
        prop::collection::btree_set(0..TASKS, 0..3),
    )
        .prop_map(|(state, after_sibling, requires)| Task {
            state,
            after_sibling,
            requires,
        })
}

fn change() -> impl Strategy<Value = Change> {
    prop_oneof![
        4 => (0..TASKS_PER_FILE, 0..TASKS_PER_FILE, task())
            .prop_map(|(slot, position, task)| Change::Put { slot, position, task }),
        1 => (0..TASKS_PER_FILE).prop_map(|slot| Change::Remove { slot }),
    ]
}

fn a_write() -> impl Strategy<Value = Write> {
    (0..FILES, prop::collection::vec(change(), 1..4))
        .prop_map(|(file, changes)| Write { file, changes })
}

/// `WAITING_NOTICES_CASES` draws more.
fn cases() -> u32 {
    std::env::var("WAITING_NOTICES_CASES").map_or(8, |cases| cases.parse().unwrap())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: cases(), failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn the_notices_follow_the_org_text(
        (before, writes) in (
            prop::collection::vec(a_write(), 0..4),
            prop::collection::vec(a_write(), 1..6),
        )
            .prop_map(|(mut before, mut writes)| {
                no_older_value_comes_back(before.iter_mut().chain(&mut writes));
                (before, writes)
            }),
        held in prop::bool::weighted(0.3),
        crdt in any::<bool>(),
        title_file in prop_oneof![
            Just(TitleFile::None),
            Just(TitleFile::Restart),
            any::<bool>().prop_map(|title_first| TitleFile::FirstStart { title_first }),
        ],
    ) {
        let case = Case { before, writes, held_writes: held.into() };
        run_with(&case, Start { crdt, title_file }, None);
    }
}
