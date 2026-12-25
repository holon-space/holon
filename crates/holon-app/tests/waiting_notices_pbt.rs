//! A task that waits for something nobody can do has a notice, from the org
//! text to the condition bus, as long as it is so.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use holon_api::Value;
use holon_api::streaming::Change as RowUpdate;
use holon_conditions::Condition;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionChange;
use holon_conditions::ConditionKind;
use holon_conditions::ConditionPlacement;
use holon_core::storage::types::StorageEntity;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use holon_orgmode::VaultBacklogDrained;
use proptest::prelude::*;
use tokio_stream::StreamExt;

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
    /// The import ends after that many of `writes`; 0: when it really ends.
    held_writes: usize,
}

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

/// The commits of the store: the import of one file can make more than one, a
/// new headline first stands behind the old ones.
struct Commits {
    stream: holon_turso::turso::RowChangeStream,
    blocks: BTreeMap<String, StorageEntity>,
}

impl Commits {
    async fn of(engine: &holon::api::BackendEngine) -> Self {
        let sql = "SELECT id, parent_id, sort_key, content, json_extract(properties, \
                   '$.task_state') AS task_state, requires FROM block";
        let watch = engine.matview_manager().watch(sql).await.unwrap();
        let blocks = watch.initial_rows.into_iter();
        Self {
            stream: watch.stream,
            blocks: blocks.map(|row| (string(&row, "id"), row)).collect(),
        }
    }

    /// The notices of each commit until the store holds `files`.
    async fn until(&mut self, files: &[File]) -> Vec<Notices> {
        let wanted = by_order(files.iter().cloned());
        let mut states = vec![expected(&self.files())];
        while by_order(self.files()) != wanted {
            let batch = tokio::time::timeout(DEADLINE, self.stream.next()).await;
            let batch = batch
                .unwrap_or_else(|_| panic!("the store holds {:?}, not {files:?}", self.files()))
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
            states.push(expected(&self.files()));
        }
        states
    }

    fn files(&self) -> Vec<File> {
        let mut files: BTreeMap<String, Vec<(String, usize, Task)>> = BTreeMap::new();
        for (id, row) in &self.blocks {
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

fn save(root: &Path, file: usize, list: &File, version: usize) {
    std::fs::write(
        root.join(format!("list{file}.org")),
        org(file, list, version),
    )
    .unwrap();
}

async fn check(case: &Case) {
    let dir = tempfile::tempdir().unwrap();
    let mut files = vec![File::new(); FILES];
    for write in &case.before {
        write_to(&mut files, write);
    }
    for (file, list) in files.iter().enumerate() {
        save(dir.path(), file, list, 0);
    }
    let bus = Arc::new(ConditionBus::new());
    let mut changes = bus.subscribe().changes;
    let (import_ends, import) = VaultBacklogDrained::new();
    let mut import_ends = Some(import_ends);
    let held_writes = case.held_writes;
    let (_session, engine, ()) = crate::isolated_boot::new_from_config_with_di(
        HolonConfig {
            db_path: Some(dir.path().join("waiting-notices.db")),
            vault: VaultConfig {
                root: Some(dir.path().to_path_buf()),
            },
            ..Default::default()
        },
        SessionConfig::new(
            holon_api::UiInfo::permissive(),
            Arc::new(holon_api::SystemClock),
        ),
        dir.path().to_path_buf(),
        HashSet::new(),
        Arc::clone(&bus),
        move |injector| {
            if held_writes > 0 {
                injector.override_provider::<VaultBacklogDrained>(fluxdi::Provider::root(
                    move |_| Arc::new(import.clone()),
                ));
            }
            Ok(())
        },
        |_| (),
    )
    .await
    .expect("session boots");

    let mut commits: Option<Commits> = None;
    let mut old = Notices::new();
    let mut steps = vec![None];
    steps.extend(case.writes.iter().map(Some));
    for (version, write) in steps.into_iter().enumerate() {
        let written = match write {
            None => 0..FILES,
            Some(write) => {
                write_to(&mut files, write);
                save(dir.path(), write.file, &files[write.file], version);
                write.file..write.file + 1
            }
        };
        let new = expected(&files);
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
        if version < held_writes {
            tokio::time::sleep(HOLD).await;
            assert_true_notices(&mut changes, &[Notices::new()]);
            continue;
        }
        if held_writes > 0 && version == held_writes {
            Commits::of(&engine).await.until(&files).await;
            assert_true_notices(&mut changes, &[Notices::new()]);
            import_ends.take().unwrap().signal_ready();
        }
        while shown(&bus) != new {
            assert!(
                start.elapsed() < DEADLINE,
                "after {write:?} the notices are {:?}, not {new:?}",
                shown(&bus)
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
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(shown(&bus), old, "after the last write");
    assert_true_notices(&mut changes, &[old]);
}

fn run(case: &Case) {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(check(case));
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

/// Another task already waits for the target, so it is known as missing when
/// the write comes.
#[test]
fn a_task_and_its_target_in_one_write() {
    let both = |target| write(1, vec![put(0, target, &[]), put(1, State::Todo, &[3])]);
    let neither = || {
        let gone = [0, 1].map(|slot| Change::Remove { slot });
        write(1, gone.to_vec())
    };
    let round = [both(State::Todo), neither(), both(State::NoTask), neither()];
    run(&Case {
        before: vec![write(0, vec![put(0, State::Todo, &[3])])],
        writes: std::iter::repeat_n(round, 5).flatten().collect(),
        held_writes: 0,
    });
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
        before in prop::collection::vec(a_write(), 0..4),
        writes in prop::collection::vec(a_write(), 1..6),
        held in prop::bool::weighted(0.3),
    ) {
        run(&Case { before, writes, held_writes: held.into() });
    }
}
