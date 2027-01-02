//! Two devices type in one word of one block, with a sync between the rounds.
//! Every key reaches the store: no typed letter is lost and none is there two
//! times, for a task, for a normal block, and for one that types through a
//! Loro cell.
//!
//! @pbt kind harness
//! @pbt covers two-device-typing-letters — the letters a key writes, against
//! the editor text it was typed in

use std::collections::HashMap;
use std::sync::Arc;
use std::task::Poll;

use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::InlineMark;
use holon_api::MarkSpan;
use holon_api::OpOrigin;
use holon_api::OperationEngine;
use holon_api::SnapshotBlock;
use holon_api::SystemClock;
use holon_api::UndoOutcome;
use holon_api::Value;
use holon_core::cell_registry::EntityCellRegistry;
use holon_core::cell_registry::EntityCellRegistryExt;
use holon_frontend::editor_view_model::EditorViewModel;
use holon_integration_tests::TestEnvironment;
use holon_loro::DocScope;
use holon_loro::LoroBlockOperations;
use holon_loro::LoroDocument;
use holon_loro::LoroDocumentStore;
use holon_loro::WriteOrigin;
use holon_loro::block_cell_registry::BlockCellRegistry;
use holon_loro::snapshot_blocks_from_doc;
use holon_loro_wiring::loro_block_query_source::loro_operation_engine;
use holon_org_format::TaskKeywordVocabulary;
use holon_pbt_core::part_runner::part_runner;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestCaseResult;
use tokio::sync::RwLock;

const PAGE: &str = "block:typing-page";
const TYPED: &str = "block:typing-block";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Task,
    Plain,
    /// A normal block whose editor holds a Loro cell.
    Cell,
    /// A block of source code.
    Source,
}

/// What the editor shows after a sync brought the other device's letters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Editor {
    ShowsPeer,
    /// The row change did not reach the editor: it types on in its own text.
    KeepsOwnText,
}

#[derive(Debug, Clone, Copy)]
enum Key {
    Letter,
    Backspace,
}

#[derive(Debug, Clone)]
struct Case {
    kind: Kind,
    editor: Editor,
    before: &'static str,
    word: String,
    after: &'static str,
    /// Caret of each device, in letters of `word`.
    carets: [usize; 2],
    /// The keys each device types in one round.
    rounds: Vec<[Vec<Key>; 2]>,
}

impl Case {
    fn letters(kind: Kind, editor: Editor, rounds: usize) -> Self {
        Self {
            kind,
            editor,
            before: "say ",
            word: "help".into(),
            after: " now",
            carets: [4, 4],
            rounds: vec![[vec![Key::Letter], vec![Key::Letter]]; rounds],
        }
    }

    fn content(&self) -> String {
        format!("{}{}{}", self.before, self.word, self.after)
    }
}

/// Letters no word of a case holds, so each typed letter can be counted.
fn typed_letter(device: usize, n: usize) -> char {
    let first = [0x0561, 0x10D0][device];
    assert!(n < 33, "a device types at most 33 letters in a case");
    char::from_u32(first + n as u32).expect("a letter")
}

struct Device {
    engine: Arc<dyn OperationEngine>,
    doc: Arc<LoroDocument>,
    documents: Arc<RwLock<LoroDocumentStore>>,
    vm: EditorViewModel,
    kind: Kind,
    /// Byte offset in [`Self::body`].
    caret: usize,
    typed: usize,
    // Holds the documents' files for as long as the device lives.
    _dir: tempfile::TempDir,
}

fn stored(doc: &LoroDocument) -> SnapshotBlock {
    doc.with_read(|d| Ok(snapshot_blocks_from_doc(d)))
        .expect("read the document")
        .remove(TYPED)
        .expect("the typed block is stored")
}

fn task_state(block: &SnapshotBlock) -> Option<String> {
    block
        .block
        .get_property_str("task_state")
        .filter(|state| !state.is_empty())
}

/// A writer whose steps are not in the person's undo history.
fn agent() -> OpOrigin {
    OpOrigin::Agent {
        session_id: "session".into(),
        tool_call_id: "call".into(),
    }
}

async fn run_op(engine: &dyn OperationEngine, op: &str, params: &[(&str, &str)]) {
    let params = params
        .iter()
        .map(|(k, v)| (Arc::from(*k), Value::String(v.to_string())))
        .collect();
    engine
        .execute_operation(&EntityName::new("block"), op, params, agent())
        .await
        .unwrap_or_else(|e| panic!("{op}: {e:#}"));
}

struct Store {
    engine: Arc<dyn OperationEngine>,
    doc: Arc<LoroDocument>,
    documents: Arc<RwLock<LoroDocumentStore>>,
    registry: BlockCellRegistry,
    dir: tempfile::TempDir,
}

async fn open_store() -> Store {
    let dir = tempfile::tempdir().expect("tempdir");
    let documents = LoroDocumentStore::new(dir.path().to_path_buf());
    let doc = documents.get_doc(DocScope::Global).await.expect("global");
    let layout = documents.get_doc(DocScope::Layout).await.expect("layout");
    let registry = BlockCellRegistry::with_loro(
        doc.clone(),
        layout,
        Arc::new(holon_core::NoReadOnlyDocuments),
        Arc::new(SystemClock),
    );
    let documents = Arc::new(RwLock::new(documents));
    let engine = loro_operation_engine(
        LoroBlockOperations::new(documents.clone(), Arc::new(SystemClock)),
        doc.clone(),
        Arc::new(holon_conditions::ConditionBus::new()),
        Arc::new(SystemClock),
    );
    Store {
        engine,
        doc,
        documents,
        registry,
        dir,
    }
}

impl Device {
    /// Focus the block: the editor is seeded from the stored block.
    fn focus(store: Store, kind: Kind) -> Self {
        let context = HashMap::from([("id".to_string(), Value::String(TYPED.into()))]);
        let mut vm = EditorViewModel::new(
            Vec::new(),
            Vec::new(),
            context,
            "content".into(),
            String::new(),
        );
        vm.set_task_vocabulary(TaskKeywordVocabulary::default());
        if kind == Kind::Cell {
            let registry: &dyn EntityCellRegistry = &store.registry;
            // ALLOW(entity_uri_from_raw): test-fixture literal
            let uri = EntityUri::from_raw(TYPED);
            vm.attach_cell(
                registry
                    .editable_field::<String>(&uri, "content")
                    .expect("the block's cell"),
            );
        }
        let mut device = Self {
            engine: store.engine,
            doc: store.doc,
            documents: store.documents,
            vm,
            kind,
            caret: 0,
            typed: 0,
            _dir: store.dir,
        };
        device.show_stored();
        device
    }

    /// The person's text becomes `line`.
    async fn types_line(&mut self, line: &str) {
        let intent = self
            .vm
            .apply_local_edit(line)
            .expect("the editor takes the text");
        if let Some(intent) = intent {
            holon_frontend::execute_gesture(self.engine.as_ref(), intent)
                .await
                .unwrap_or_else(|e| panic!("writing {line:?}: {e:#}"));
        }
    }

    /// The text of the editor without the keyword of a task.
    fn body(&self) -> String {
        let line = self.vm.buffer();
        match self.kind {
            // An emptied task shows no space behind its keyword.
            Kind::Task => line
                .split_once(' ')
                .map_or(String::new(), |(_, body)| body.to_string()),
            _ => line.to_string(),
        }
    }

    /// The person's text behind the keyword becomes `body`.
    async fn types(&mut self, body: &str) {
        let line = match self.kind {
            Kind::Task => {
                let keyword = self.vm.buffer().split(' ').next().expect("a keyword");
                format!("{keyword} {body}")
            }
            _ => body.to_string(),
        };
        self.types_line(&line).await;
    }

    fn stored_seed(&self) -> holon_frontend::editor_source::SurfaceSeed {
        let block = stored(&self.doc);
        let marks = block.block.marks.clone().unwrap_or_default();
        self.vm
            .project_authority(&block.block.content, &marks, task_state(&block).as_deref())
    }

    fn show_stored(&mut self) {
        let (seed, seq) = (self.stored_seed(), self.vm.last_local_seq());
        self.vm.set_buffer_from_authority(&seed, seq);
    }

    /// The editor has drawn only `part` of the stored text.
    fn show_part(&mut self, part: &str) {
        let (mut seed, seq) = (self.stored_seed(), self.vm.last_local_seq());
        seed.text = seed.text.replace(&source(&stored(&self.doc)), part);
        self.vm.set_buffer_from_authority(&seed, seq);
    }

    async fn press(&mut self, key: Key, device: usize) {
        let mut text = self.body();
        match key {
            Key::Letter => {
                let letter = typed_letter(device, self.typed);
                self.typed += 1;
                text.insert(self.caret, letter);
                self.caret += letter.len_utf8();
            }
            Key::Backspace => {
                let gone = text[..self.caret].chars().next_back().expect("a letter");
                self.caret -= gone.len_utf8();
                text.remove(self.caret);
            }
        }
        self.types(&text).await;
    }

    /// The letter of the word left of the caret.
    fn letter_before_caret(&self, word_start: usize) -> Option<char> {
        self.body()[word_start..self.caret].chars().next_back()
    }
}

fn sync(devices: &[Device; 2]) {
    let from_first = devices[0].doc.export_snapshot().expect("snapshot");
    let from_second = devices[1].doc.export_snapshot().expect("snapshot");
    devices[0].doc.apply_update(&from_second).expect("import");
    devices[1].doc.apply_update(&from_first).expect("import");
}

async fn two_devices(kind: Kind, content: &str) -> [Device; 2] {
    let first = open_store().await;
    let no_parent = EntityUri::no_parent().to_string();
    let engine = first.engine.as_ref();
    let page = [
        ("id", Value::String(PAGE.into())),
        ("parent_id", Value::String(no_parent)),
        ("content", Value::String("Page".into())),
        ("tags", Value::Array(vec![Value::String("Page".into())])),
    ]
    .map(|(k, v)| (Arc::from(k), v));
    engine
        .execute_operation(&EntityName::new("block"), "create", page.into(), agent())
        .await
        .unwrap_or_else(|e| panic!("create the page: {e:#}"));
    run_op(
        engine,
        "create",
        &[
            ("id", TYPED),
            ("parent_id", PAGE),
            ("content", content),
            (
                "content_type",
                if kind == Kind::Source {
                    "source"
                } else {
                    "text"
                },
            ),
        ],
    )
    .await;
    if kind == Kind::Task {
        run_op(
            engine,
            "set_field",
            &[("id", TYPED), ("field", "task_state"), ("value", "TODO")],
        )
        .await;
    }
    let second = open_store().await;
    second
        .doc
        .apply_update(&first.doc.export_snapshot().expect("snapshot"))
        .expect("import");
    [Device::focus(first, kind), Device::focus(second, kind)]
}

async fn type_on_two_devices(case: &Case) -> TestCaseResult {
    let mut devices = two_devices(case.kind, &case.content()).await;
    let keyword = if case.kind == Kind::Task { "TODO " } else { "" };
    let word_start = case.before.len();
    let mut left: Vec<char> = case.word.chars().collect();
    for (device, caret) in devices.iter_mut().zip(case.carets) {
        prop_assert_eq!(
            device.vm.buffer(),
            format!("{keyword}{}", case.content()),
            "the editor's seed"
        );
        device.caret = word_start + caret;
    }

    for round in &case.rounds {
        for (n, keys) in round.iter().enumerate() {
            for key in keys {
                let device = &mut devices[n];
                match (key, device.letter_before_caret(word_start)) {
                    (Key::Backspace, Some(gone)) => {
                        device.press(Key::Backspace, n).await;
                        left.retain(|c| *c != gone);
                    }
                    _ => {
                        left.push(typed_letter(n, device.typed));
                        device.press(Key::Letter, n).await;
                    }
                }
            }
        }
        sync(&devices);
        if case.editor == Editor::ShowsPeer {
            for device in &mut devices {
                let left = device.body()[word_start..device.caret].to_string();
                device.show_stored();
                // The caret stays behind the nearest letter to its left that
                // the other device did not erase.
                let body = device.body();
                device.caret = left
                    .chars()
                    .rev()
                    .find_map(|c| body[word_start..].rfind(c).map(|at| at + c.len_utf8()))
                    .map_or(word_start, |at| word_start + at);
            }
        }
    }

    let texts = devices
        .iter()
        .map(|device| stored(&device.doc))
        .collect::<Vec<_>>();
    prop_assert_eq!(
        &texts[0].block.content,
        &texts[1].block.content,
        "the devices differ after the last sync"
    );
    let text = &texts[0].block.content;
    let word = text
        .strip_prefix(case.before)
        .and_then(|rest| rest.strip_suffix(case.after));
    let Some(word) = word else {
        return Err(TestCaseError::fail(format!(
            "the text around the word changed: {text:?}"
        )));
    };
    let mut held: Vec<char> = word.chars().collect();
    let in_order = held.clone();
    held.sort_unstable();
    left.sort_unstable();
    prop_assert_eq!(
        held.iter().collect::<String>(),
        left.iter().collect::<String>(),
        "the letters of the word in {:?}: held, expected",
        text
    );
    for (n, device) in devices.iter().enumerate() {
        let own: Vec<char> = (0..device.typed)
            .map(|i| typed_letter(n, i))
            .filter(|c| in_order.contains(c))
            .collect();
        let shown: Vec<char> = in_order
            .iter()
            .copied()
            .filter(|c| own.contains(c))
            .collect();
        prop_assert_eq!(own, shown, "device {} typed in this order", n);
    }
    let state = (case.kind == Kind::Task).then(|| "TODO".to_string());
    for block in &texts {
        prop_assert_eq!(task_state(block), state.clone(), "the task state");
    }
    Ok(())
}

fn block_on<T>(work: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(work)
}

fn check(case: &Case) -> TestCaseResult {
    block_on(type_on_two_devices(case))
}

/// A cell writes at the positions of the editor's text, so its editor is
/// always up to date here.
const WRITERS: [(Kind, Editor); 5] = [
    (Kind::Task, Editor::ShowsPeer),
    (Kind::Task, Editor::KeepsOwnText),
    (Kind::Plain, Editor::ShowsPeer),
    (Kind::Plain, Editor::KeepsOwnText),
    (Kind::Cell, Editor::ShowsPeer),
];

fn a_key() -> impl Strategy<Value = Key> {
    prop_oneof![3 => Just(Key::Letter), 1 => Just(Key::Backspace)]
}

fn a_case() -> impl Strategy<Value = Case> {
    let letters: Vec<char> = "bcdefghijklmpqrtuvxz".chars().collect();
    let keys = || prop::collection::vec(a_key(), 0..=3);
    (
        prop::sample::select(WRITERS.to_vec()),
        prop::sample::select(vec!["", "say "]),
        prop::sample::subsequence(letters, 1..=6).prop_shuffle(),
        prop::sample::select(vec!["", " now"]),
        any::<[prop::sample::Index; 2]>(),
        prop::collection::vec([keys(), keys()], 1..=10),
    )
        .prop_map(
            |((kind, editor), before, word, after, carets, rounds)| Case {
                kind,
                editor,
                before,
                carets: carets.map(|at| at.index(word.len() + 1)),
                word: word.into_iter().collect(),
                // Space directly behind a keyword belongs to the keyword, so
                // a word erased there takes the space behind it along.
                after: if kind == Kind::Task && before.is_empty() {
                    after.trim_start()
                } else {
                    after
                },
                rounds,
            },
        )
}

#[test]
fn each_letter_typed_on_two_devices_is_stored_once() {
    let failed: Vec<String> = WRITERS
        .into_iter()
        .flat_map(|(kind, editor)| {
            [2, 5, 10].map(|rounds| (rounds, Case::letters(kind, editor, rounds)))
        })
        .filter_map(|(rounds, case)| {
            let result = check(&case);
            println!(
                "[two devices] {:?} {:?} {rounds} rounds: {}",
                case.kind,
                case.editor,
                if result.is_ok() { "green" } else { "red" }
            );
            result
                .err()
                .map(|e| format!("{:?} {:?} {rounds} rounds: {e}", case.kind, case.editor))
        })
        .collect();
    assert!(failed.is_empty(), "fixed cases:\n{}", failed.join("\n"));

    proptest!(ProptestConfig::with_cases(96), |(case in a_case())| {
        check(&case)?;
    });
}

/// One step of a written-out scene. A text is the block's text behind the
/// keyword of a task, in the syntax the editor shows.
#[derive(Debug)]
enum Step {
    /// The person makes the text of the editor this one.
    Types(&'static str),
    /// The same for the whole line of the editor, its keyword too.
    TypesLine(&'static str),
    /// The person at the other device does it, in its stored text.
    PeerTypes(&'static str),
    PeerTypesLine(&'static str),
    /// The other device gives the task this state.
    PeerSetsState(&'static str),
    /// An agent writes the whole text on the person's device.
    AgentWrites(&'static str),
    Sync,
    /// The editor takes over the stored text.
    Shows,
    /// The editor has drawn only this much of the stored text.
    ShowsPart(&'static str),
    Undo(UndoOutcome),
    Redo(UndoOutcome),
    /// The store holds the first text, a part of the undo; the line shows it,
    /// and the person makes it the second text before the rest comes.
    TypesAmidUndo(&'static str, &'static str),
    TypesAmidRedo(&'static str, &'static str),
    /// What the person's device holds now.
    Stored(&'static str),
    State(Option<&'static str>),
}

/// The block's text in the syntax the editor shows.
fn source(block: &SnapshotBlock) -> String {
    holon_org_format::render_inline_marks(
        &block.block.content,
        block.block.marks.as_deref().unwrap_or_default(),
    )
}

async fn play(devices: &mut [Device; 2], steps: &[Step]) -> Result<(), String> {
    use Step::*;
    use UndoOutcome::Applied;
    for (n, step) in steps.iter().enumerate() {
        let mine = &mut devices[0];
        match step {
            Types(body) => mine.types(body).await,
            TypesLine(line) => mine.types_line(line).await,
            PeerTypes(body) => {
                devices[1].show_stored();
                devices[1].types(body).await;
            }
            PeerTypesLine(line) => {
                devices[1].show_stored();
                devices[1].types_line(line).await;
            }
            PeerSetsState(state) => {
                run_op(
                    devices[1].engine.as_ref(),
                    "set_field",
                    &[("id", TYPED), ("field", "task_state"), ("value", state)],
                )
                .await;
            }
            AgentWrites(text) => {
                run_op(
                    mine.engine.as_ref(),
                    "set_field",
                    &[("id", TYPED), ("field", "content"), ("value", text)],
                )
                .await;
            }
            Sync => sync(devices),
            Shows => mine.show_stored(),
            ShowsPart(body) => mine.show_part(body),
            TypesAmidUndo(part, typed) | TypesAmidRedo(part, typed) => {
                let engine = mine.engine.clone();
                let mut replay = match step {
                    TypesAmidUndo(..) => engine.undo(),
                    _ => engine.redo(),
                };
                // Each write of the replay reads the documents, and a waiting
                // writer lets it do so one time only.
                let documents = mine.documents.clone();
                let mut hold = documents.clone().write_owned().await;
                let mut step_on = futures::poll!(replay.as_mut());
                while source(&stored(&mine.doc)) != *part {
                    if let Poll::Ready(outcome) = step_on {
                        return Err(format!("step {n} {step:?}: {outcome:?}, never {part:?}"));
                    }
                    let mut next = Box::pin(documents.clone().write_owned());
                    assert!(futures::poll!(next.as_mut()).is_pending());
                    drop(hold);
                    step_on = futures::poll!(replay.as_mut());
                    hold = next.await;
                }
                assert!(step_on.is_pending(), "the replay has more to write");
                drop(hold);
                mine.show_part(part);
                let mut key = Box::pin(mine.types(typed));
                // The key goes as far as it can before the replay goes on.
                let outcome = match futures::poll!(key.as_mut()) {
                    Poll::Ready(()) => replay.await,
                    Poll::Pending => futures::join!(replay, key.as_mut()).0,
                };
                drop(key);
                mine.show_stored();
                match outcome {
                    Ok(Applied) => {}
                    other => return Err(format!("step {n} {step:?}: {other:?}")),
                }
            }
            Undo(expected) | Redo(expected) => {
                let outcome = match step {
                    Undo(_) => mine.engine.undo().await,
                    _ => mine.engine.redo().await,
                }
                .map_err(|e| format!("step {n} {step:?}: {e:#}"))?;
                // The gesture ends with a new seed of the focused editor.
                mine.show_stored();
                if outcome != *expected {
                    let held = source(&stored(&mine.doc));
                    return Err(format!("step {n} {step:?}: {outcome:?}, stored {held:?}"));
                }
            }
            Stored(expected) => {
                let held = source(&stored(&mine.doc));
                if held != *expected {
                    return Err(format!("step {n}: {held:?} is stored, not {expected:?}"));
                }
            }
            State(expected) => {
                let state = task_state(&stored(&mine.doc));
                if state.as_deref() != *expected {
                    return Err(format!(
                        "step {n}: the state is {state:?}, not {expected:?}"
                    ));
                }
            }
        }
    }
    Ok(())
}

type Scene = (&'static str, &'static [Kind], &'static str, Vec<Step>);

/// Each scene names one order of events between a person's keys, another
/// writer of the same text, and undo or redo.
fn scenes() -> Vec<Scene> {
    use Step::*;
    use UndoOutcome::Applied;
    use UndoOutcome::NoChange;
    const LINES: &[Kind] = &[Kind::Task, Kind::Plain];
    const ALL: &[Kind] = &[Kind::Task, Kind::Plain, Kind::Source];
    const TASK: &[Kind] = &[Kind::Task];
    const HELP: &str = "say help now";
    vec![
        (
            "undo and redo beside the other device's letters",
            ALL,
            HELP,
            vec![
                Types("say helpa now"),
                PeerTypes("say Zhelp now"),
                Sync,
                Stored("say Zhelpa now"),
                Undo(Applied),
                Stored("say Zhelp now"),
                Redo(Applied),
                Stored("say Zhelpa now"),
            ],
        ),
        (
            "a key while half of the redone word is drawn",
            ALL,
            HELP,
            vec![
                Types("say helpone now"),
                Undo(Applied),
                Stored("say help now"),
                Redo(Applied),
                Stored("say helpone now"),
                ShowsPart("say helpo now"),
                Types("say helpox now"),
                Stored("say helpoxne now"),
            ],
        ),
        (
            "a key while half of the redone word is stored",
            ALL,
            HELP,
            vec![
                Types("say helpo now"),
                Types("say helpon now"),
                Types("say helpone now"),
                Undo(Applied),
                Stored("say help now"),
                TypesAmidRedo("say helpo now", "say helpox now"),
                Stored("say helpoxne now"),
                Undo(Applied),
                Stored("say helpone now"),
                Undo(Applied),
                Stored("say help now"),
            ],
        ),
        (
            "a key while half of the undone word is stored",
            ALL,
            HELP,
            vec![
                Types("say helpo now"),
                Types("say helpon now"),
                Types("say helpone now"),
                TypesAmidUndo("say helpo now", "say helpox now"),
                Stored("say helpx now"),
                Undo(Applied),
                Stored("say help now"),
            ],
        ),
        (
            "undo of a letter that the other device erased",
            ALL,
            HELP,
            vec![
                Types("say help no"),
                Types("say helpa no"),
                Sync,
                PeerTypes("say help no"),
                Sync,
                Undo(NoChange),
                Stored("say help no"),
                Undo(Applied),
                Stored("say help now"),
            ],
        ),
        (
            "joined keys, the editor keeps its own text",
            ALL,
            HELP,
            vec![
                Types("say helpa now"),
                PeerTypes("say Zhelp now"),
                Sync,
                Types("say helpab now"),
                Undo(Applied),
                Stored("say Zhelp now"),
                Redo(Applied),
                Stored("say Zhelpab now"),
            ],
        ),
        (
            "joined keys, the editor took over the other device's letters",
            ALL,
            HELP,
            vec![
                Types("say helpa now"),
                PeerTypes("say Zhelp now"),
                Sync,
                Shows,
                Types("say Zhelpab now"),
                Undo(Applied),
                Stored("say Zhelp now"),
                Redo(Applied),
                Stored("say Zhelpab now"),
            ],
        ),
        (
            "an agent replaces the text between two keys, the editor shows it",
            ALL,
            HELP,
            vec![
                Types("say helpa now"),
                AgentWrites("XY"),
                Shows,
                Types("XYb"),
                Undo(Applied),
                Stored("XY"),
            ],
        ),
        (
            "an agent replaces the text between two keys, the editor keeps its own",
            ALL,
            HELP,
            vec![
                Types("say helpa now"),
                AgentWrites("XY"),
                Types("say helpab now"),
                Undo(Applied),
                Stored("XY"),
            ],
        ),
        (
            "a selection is replaced in which the other device typed",
            ALL,
            HELP,
            vec![
                PeerTypes("say heZlp now"),
                Sync,
                Types("say Q now"),
                Undo(Applied),
                Stored("say heZlp now"),
            ],
        ),
        (
            "redo takes the other device's letter that the person had replaced",
            ALL,
            HELP,
            vec![
                Types("say hAelp now"),
                Types("say hABelp now"),
                Sync,
                PeerTypes("say hZABelp now"),
                Sync,
                Shows,
                Types("say hQABelp now"),
                Undo(Applied),
                Stored("say hZABelp now"),
                Undo(Applied),
                Stored("say hZelp now"),
                Redo(Applied),
                Stored("say hZABelp now"),
                Redo(Applied),
                Stored("say hQABelp now"),
            ],
        ),
        (
            "undo after a redo beside a letter that came in between",
            ALL,
            HELP,
            vec![
                Types("say hp now"),
                Undo(Applied),
                Stored("say help now"),
                Sync,
                PeerTypes("say heZlp now"),
                Sync,
                Redo(Applied),
                Stored("say hZp now"),
                Undo(Applied),
                Stored("say heZlp now"),
            ],
        ),
        (
            "undo leaves out a letter that the other device typed and erased",
            ALL,
            HELP,
            vec![
                PeerTypes("say heZlp now"),
                Sync,
                Types("say hp now"),
                Stored("say hZp now"),
                Sync,
                PeerTypes("say hp now"),
                Sync,
                Undo(Applied),
                Stored("say help now"),
            ],
        ),
        (
            "the other device erased the word",
            ALL,
            HELP,
            vec![
                PeerTypes("say now"),
                Sync,
                Types("say helpa now"),
                Undo(Applied),
                Stored("say now"),
            ],
        ),
        (
            "a mark behind the place where the other device typed",
            LINES,
            "say help ~now~",
            vec![
                PeerTypes("Zsay help ~now~"),
                Sync,
                Types("say helpa ~now~"),
                Stored("Zsay helpa ~now~"),
                Undo(Applied),
                Stored("Zsay help ~now~"),
            ],
        ),
        (
            "a key beside a mark that only the other device set",
            LINES,
            HELP,
            vec![
                PeerTypes("say help ~now~"),
                Sync,
                Types("say helpa now"),
                Stored("say helpa ~now~"),
                Undo(Applied),
                Stored("say help ~now~"),
                Redo(Applied),
                Stored("say helpa ~now~"),
            ],
        ),
        (
            "a key in a word that the other device marked",
            LINES,
            HELP,
            vec![
                PeerTypes("say ~help~ now"),
                Sync,
                Types("say heXlp now"),
                Stored("say ~heXlp~ now"),
            ],
        ),
        (
            "the other device sets a mark between a key and its undo",
            LINES,
            HELP,
            vec![
                Types("say helpa now"),
                Sync,
                PeerTypes("say helpa ~now~"),
                Sync,
                Stored("say helpa ~now~"),
                Undo(Applied),
                Stored("say help ~now~"),
                Redo(Applied),
                Stored("say helpa ~now~"),
            ],
        ),
        (
            "each device sets a mark of its own",
            LINES,
            HELP,
            vec![
                PeerTypes("say help ~now~"),
                Sync,
                Types("~say~ help now"),
                Stored("~say~ help ~now~"),
            ],
        ),
        (
            "the person takes a mark away beside a new one",
            LINES,
            "~say~ help now",
            vec![
                PeerTypes("~say~ help ~now~"),
                Sync,
                Types("say help now"),
                Stored("say help ~now~"),
            ],
        ),
        (
            "the other device types in a word that the person marks",
            LINES,
            HELP,
            vec![
                PeerTypes("say heXlp now"),
                Sync,
                Types("say ~helpa~ now"),
                Stored("say ~heXlpa~ now"),
                Undo(Applied),
                Stored("say heXlp now"),
            ],
        ),
        (
            "a key in a marked word that the other device unmarks",
            LINES,
            "say ~help~ now",
            vec![
                PeerTypes("say help now"),
                Sync,
                Types("say ~heXlp~ now"),
                Stored("say heXlp now"),
            ],
        ),
        (
            "both set the same mark, and the person undoes",
            LINES,
            HELP,
            vec![
                PeerTypes("say help ~now~"),
                Sync,
                Types("say helpa ~now~"),
                Undo(Applied),
                Stored("say help ~now~"),
            ],
        ),
        (
            "joined erased letters",
            ALL,
            HELP,
            vec![
                Types("say hlp now"),
                Types("say hp now"),
                Undo(Applied),
                Stored(HELP),
                Redo(Applied),
                Stored("say hp now"),
            ],
        ),
        (
            "a space at the end that the store dropped",
            ALL,
            "say help",
            vec![
                Types("say help "),
                AgentWrites("say help"),
                Types("say help x"),
                Stored("say help x"),
            ],
        ),
        (
            "undo of a changed keyword alone",
            TASK,
            HELP,
            vec![
                TypesLine("DOING say help now"),
                State(Some("DOING")),
                Undo(Applied),
                State(Some("TODO")),
                Stored(HELP),
                Redo(Applied),
                State(Some("DOING")),
            ],
        ),
        (
            "undo of an erased letter in a mark",
            LINES,
            "say ~help~ now",
            vec![
                Types("say ~hel~ now"),
                PeerTypes("Zsay ~help~ now"),
                Sync,
                Stored("Zsay ~hel~ now"),
                Undo(Applied),
                Stored("Zsay ~help~ now"),
            ],
        ),
        (
            "a key in a task that the other device finished",
            TASK,
            HELP,
            vec![
                PeerSetsState("DONE"),
                Sync,
                Types("say helpa now"),
                State(Some("DONE")),
                Stored("say helpa now"),
                Undo(Applied),
                State(Some("DONE")),
                Stored("say help now"),
                Redo(Applied),
                State(Some("DONE")),
                Stored("say helpa now"),
            ],
        ),
        (
            "the other device finishes the task between a key and its undo",
            TASK,
            HELP,
            vec![
                Types("say helpa now"),
                PeerSetsState("DONE"),
                Sync,
                Undo(Applied),
                State(Some("DONE")),
                Stored("say help now"),
            ],
        ),
        (
            "the person changes the keyword that the other device changed too",
            TASK,
            HELP,
            vec![
                PeerSetsState("DONE"),
                Sync,
                TypesLine("DOING say help now"),
                State(Some("DOING")),
                Stored(HELP),
            ],
        ),
        (
            "the person takes the keyword out",
            TASK,
            HELP,
            vec![TypesLine("say help now"), State(None), Stored(HELP)],
        ),
        (
            "a key in a task that the other device made a normal block",
            TASK,
            HELP,
            vec![
                PeerSetsState(""),
                Sync,
                Types("say helpa now"),
                State(None),
                Stored("say helpa now"),
            ],
        ),
        (
            "a key in a normal block that the other device made a task",
            &[Kind::Plain],
            HELP,
            vec![
                PeerSetsState("DONE"),
                Sync,
                Types("say helpa now"),
                State(Some("DONE")),
                Stored("say helpa now"),
                Undo(Applied),
                State(Some("DONE")),
                Stored(HELP),
            ],
        ),
        (
            "the person empties a task that the other device made a question",
            TASK,
            HELP,
            vec![
                PeerTypesLine("? say help now"),
                Sync,
                State(Some("?")),
                Types(""),
                State(Some("TODO")),
                Stored(""),
            ],
        ),
        (
            "two devices spell a keyword together, which gives no state yet",
            &[Kind::Plain],
            "TD help now",
            vec![
                Types("TOD help now"),
                PeerTypes("TDO help now"),
                Sync,
                Stored("TODO help now"),
                State(None),
                Shows,
                Types("TODO helpa now"),
                State(Some("TODO")),
                Stored("helpa now"),
            ],
        ),
        (
            "the word directly behind the keyword is erased, and one is typed",
            TASK,
            HELP,
            vec![
                Types(" help now"),
                Stored("help now"),
                PeerTypes("say help nowZ"),
                Sync,
                Stored("help nowZ"),
                Types("a help now"),
                Stored("a help nowZ"),
                State(Some("TODO")),
            ],
        ),
        (
            "undo of a changed keyword and letter",
            TASK,
            HELP,
            vec![
                TypesLine("DOING say helpa now"),
                State(Some("DOING")),
                Undo(Applied),
                State(Some("TODO")),
                Stored(HELP),
                Redo(Applied),
                State(Some("DOING")),
                Stored("say helpa now"),
            ],
        ),
        (
            "joined keys of a task",
            LINES,
            HELP,
            vec![
                Types("say helpa now"),
                Types("say helpab now"),
                Undo(Applied),
                Stored(HELP),
                Redo(Applied),
                Stored("say helpab now"),
            ],
        ),
    ]
}

/// Example-based: each scene is one order of events that random steps reach
/// too rarely to count on; `undo_takes_back_only_the_persons_letters` draws the
/// orders around them.
#[test]
fn undo_scenes_beside_another_writer() {
    let mut failed = Vec::new();
    for (name, kinds, content, steps) in scenes() {
        for &kind in kinds {
            let result = block_on(async {
                let mut devices = two_devices(kind, content).await;
                play(&mut devices, &steps).await
            });
            let verdict = if result.is_ok() { "green" } else { "red" };
            println!("[scene] {verdict} {kind:?}: {name}");
            if let Err(e) = result {
                failed.push(format!("{kind:?}: {name}: {e}"));
            }
        }
    }
    assert!(failed.is_empty(), "scenes:\n{}", failed.join("\n"));
}

/// The person types `key` in front of the text or behind it.
struct LastKey {
    key: &'static str,
    in_front: bool,
}

/// A text, what both devices do, the key after the undo, and the right text.
type EqualScene = (&'static str, Vec<Step>, Option<LastKey>, &'static str);

/// The person's letter has an equal one beside it that they did not type, and
/// the other device erases one of the two.
fn equal_letter_scenes() -> Vec<EqualScene> {
    use Step::*;
    let front = |key| {
        Some(LastKey {
            key,
            in_front: true,
        })
    };
    let end = |key| {
        Some(LastKey {
            key,
            in_front: false,
        })
    };
    vec![
        (
            "abb",
            vec![Types("abbb"), Sync, PeerTypes("abb"), PeerTypes("bb"), Sync],
            front("a"),
            "abb",
        ),
        (
            "helo",
            vec![
                Types("heolo"),
                Sync,
                PeerTypes("helo"),
                Sync,
                PeerTypes("heo"),
                Sync,
            ],
            front("j"),
            "jheo",
        ),
        (
            "a",
            vec![Types("aa"), Sync, PeerTypes("a"), PeerTypes("ba"), Sync],
            end("b"),
            "bab",
        ),
        (
            "a",
            vec![Types("aa"), Sync, PeerTypes("a"), PeerTypes("aa"), Sync],
            end("b"),
            "aab",
        ),
        (
            "abb",
            vec![
                Types("aabb"),
                PeerTypes("aabb"),
                Sync,
                PeerTypes("aabb"),
                Shows,
                Types("aaabbb"),
                Sync,
            ],
            None,
            "aabb",
        ),
    ]
}

/// Example-based and known red: an undo step finds its letters by their text,
/// so it can take an equal letter that the person did not type. The drawn tests
/// type each letter one time and cannot show it.
#[test]
fn undo_leaves_equal_letters_that_the_person_did_not_type() {
    let mut wrong = Vec::new();
    let mut played = 0;
    for kind in [Kind::Task, Kind::Plain] {
        for (content, steps, last, right) in equal_letter_scenes() {
            let held = block_on(async {
                let mut devices = two_devices(kind, content).await;
                play(&mut devices, &steps)
                    .await
                    .expect("no step expects an outcome");
                let mine = &mut devices[0];
                mine.engine.undo().await.expect("undo");
                mine.show_stored();
                if let Some(LastKey { key, in_front }) = &last {
                    let body = mine.body();
                    let typed = if *in_front {
                        format!("{key}{body}")
                    } else {
                        format!("{body}{key}")
                    };
                    mine.types(&typed).await;
                }
                held(mine)
            });
            played += 1;
            if held != right {
                wrong.push(format!(
                    "{kind:?} {content:?} {steps:?}: {held:?}, not {right:?}"
                ));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "equal letters, wrong after an undo in {} of {played} scenes:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// One drawn step; a place counts letters of the text the writer sees, and
/// goes on at its start.
#[derive(Debug, Clone)]
enum Draw {
    Letter(usize),
    /// Erase one or more letters, and type one letter for them or none.
    Erase(usize, usize, bool),
    PeerLetter(usize),
    PeerErase(usize),
    /// The other device gives a task this state.
    PeerState(&'static str),
    Sync,
    Shows,
    Undo,
    Redo,
}

fn a_draw() -> impl Strategy<Value = Draw> {
    let at = || 0..64usize;
    prop_oneof![
        5 => at().prop_map(Draw::Letter),
        3 => (at(), 1usize..=3, any::<bool>())
            .prop_map(|(at, len, typed)| Draw::Erase(at, len, typed)),
        2 => at().prop_map(Draw::PeerLetter),
        2 => at().prop_map(Draw::PeerErase),
        1 => prop::sample::select(vec!["TODO", "DOING", "DONE"]).prop_map(Draw::PeerState),
        3 => Just(Draw::Sync),
        2 => Just(Draw::Shows),
        3 => Just(Draw::Undo),
        1 => Just(Draw::Redo),
    ]
}

/// Which letters each side typed or erased. Every letter is there one time, so
/// a letter names itself.
#[derive(Default)]
struct Touched {
    typed: Vec<char>,
    erased: Vec<char>,
    peer_typed: usize,
    peer_erased: Vec<char>,
}

fn held(device: &Device) -> String {
    stored(&device.doc).block.content
}

/// One undo or redo: only letters that the person typed or erased move, none
/// is doubled, and the outcome says if the text changed.
async fn step_back(device: &mut Device, touched: &Touched, redo: bool) -> Result<bool, String> {
    let shown = source(&stored(&device.doc));
    let before = held(device);
    let outcome = if redo {
        device.engine.redo().await
    } else {
        device.engine.undo().await
    }
    .map_err(|e| format!("redo {redo}: {e:#}"))?;
    device.show_stored();
    let after = held(device);
    let others = |text: &str| -> String {
        text.chars()
            .filter(|c| !touched.typed.contains(c) && !touched.erased.contains(c))
            .collect()
    };
    if others(&before) != others(&after) {
        return Err(format!(
            "redo {redo}: letters the person never touched changed: {before:?} to {after:?}"
        ));
    }
    let copies = |letter: char| after.chars().filter(|c| *c == letter).count();
    if after.chars().any(|c| c != ' ' && copies(c) > 1) {
        return Err(format!("redo {redo}: a letter is doubled: {after:?}"));
    }
    let expected = if shown == source(&stored(&device.doc)) {
        [UndoOutcome::NoChange, UndoOutcome::Empty]
    } else {
        [UndoOutcome::Applied, UndoOutcome::Applied]
    };
    if !expected.contains(&outcome) {
        return Err(format!(
            "redo {redo}: {outcome:?} for {before:?} to {after:?}"
        ));
    }
    Ok(outcome != UndoOutcome::Empty)
}

/// Undo or redo to the end of the history.
async fn all_back(device: &mut Device, touched: &Touched, redo: bool) -> Result<(), String> {
    for _ in 0..=touched.typed.len() + touched.erased.len() {
        if !step_back(device, touched, redo).await? {
            return Ok(());
        }
    }
    Err(format!("redo {redo}: the history has more steps than keys"))
}

async fn undo_among(kind: Kind, draws: &[Draw]) -> Result<(), String> {
    const WORD: &str = "help";
    let mut devices = two_devices(kind, WORD).await;
    let mut touched = Touched::default();
    // The person never types in the keyword, so only the other device sets it.
    let mut peer_state = (kind == Kind::Task).then(|| "TODO".to_string());
    let mut synced_state = peer_state.clone();
    for draw in draws {
        let [mine, peer] = &mut devices;
        let mut body: Vec<char> = mine.body().chars().collect();
        match draw {
            Draw::Letter(at) => {
                let letter = typed_letter(0, touched.typed.len());
                body.insert(at % (body.len() + 1), letter);
                touched.typed.push(letter);
                mine.types(&String::from_iter(body)).await;
            }
            Draw::Erase(at, len, typed) if !body.is_empty() => {
                let start = at % body.len();
                let end = body.len().min(start + len);
                let letter = typed.then(|| typed_letter(0, touched.typed.len()));
                touched.erased.extend(body.splice(start..end, letter));
                touched.typed.extend(letter);
                mine.types(&String::from_iter(body)).await;
            }
            Draw::PeerLetter(at) => {
                peer.show_stored();
                let mut body: Vec<char> = peer.body().chars().collect();
                body.insert(at % (body.len() + 1), typed_letter(1, touched.peer_typed));
                touched.peer_typed += 1;
                peer.types(&String::from_iter(body)).await;
            }
            Draw::PeerErase(at) => {
                peer.show_stored();
                let mut body: Vec<char> = peer.body().chars().collect();
                if !body.is_empty() {
                    touched.peer_erased.push(body.remove(at % body.len()));
                    peer.types(&String::from_iter(body)).await;
                }
            }
            Draw::PeerState(state) if kind == Kind::Task => {
                peer_state = Some(state.to_string());
                run_op(
                    peer.engine.as_ref(),
                    "set_field",
                    &[("id", TYPED), ("field", "task_state"), ("value", state)],
                )
                .await;
            }
            Draw::Erase(..) | Draw::PeerState(_) => {}
            Draw::Sync => {
                sync(&devices);
                synced_state = peer_state.clone();
            }
            Draw::Shows => mine.show_stored(),
            Draw::Undo => drop(step_back(mine, &touched, false).await?),
            Draw::Redo => drop(step_back(mine, &touched, true).await?),
        }
        let state = task_state(&stored(&devices[0].doc));
        if state != synced_state {
            return Err(format!(
                "{draw:?}: the state is {state:?}, the other device set {synced_state:?}"
            ));
        }
    }
    sync(&devices);

    let mine = &mut devices[0];
    all_back(mine, &touched, true).await?;
    let newest = held(mine);
    // What one round moves shows in the next.
    for _ in 0..2 {
        all_back(mine, &touched, false).await?;
        let oldest = held(mine);
        let peers = (0..touched.peer_typed).map(|n| typed_letter(1, n));
        for letter in WORD.chars().chain(peers) {
            // A letter that both erased can come back or stay away.
            let there = oldest.contains(letter);
            let erased = touched.peer_erased.contains(&letter);
            if there == erased && !(erased && touched.erased.contains(&letter)) {
                return Err(format!("{letter:?} after the last undo: {oldest:?}"));
            }
        }
        if let Some(left) = touched.typed.iter().find(|c| oldest.contains(**c)) {
            return Err(format!("{left:?} is left after the last undo: {oldest:?}"));
        }
        all_back(mine, &touched, true).await?;
        let state = task_state(&stored(&mine.doc));
        if state != peer_state {
            return Err(format!(
                "undone and redone: the state is {state:?}, the other device set {peer_state:?}"
            ));
        }
        let again = held(mine);
        let settled = |text: &str, c: char| -> usize {
            let there = !touched.peer_erased.contains(&c);
            if there { text.matches(c).count() } else { 0 }
        };
        let differs = |c: char| settled(&newest, c) != settled(&again, c);
        if newest.chars().chain(again.chars()).any(differs) {
            return Err(format!("undone and redone: {newest:?} became {again:?}"));
        }
        let alone = touched.peer_typed == 0 && touched.peer_erased.is_empty();
        if alone && (oldest != WORD || newest != again) {
            return Err(format!(
                "one person alone: {newest:?}, undone {oldest:?}, redone {again:?}"
            ));
        }
    }
    Ok(())
}

#[test]
fn undo_takes_back_only_the_persons_letters_fixed() {
    // The person replaces a letter of the other device.
    let left_letter = [
        Draw::Letter(1),
        Draw::Letter(2),
        Draw::Sync,
        Draw::PeerLetter(1),
        Draw::Sync,
        Draw::Shows,
        Draw::Erase(1, 1, true),
    ];
    // The other device erases a letter that the person typed.
    let peer_erased = [
        Draw::Letter(0),
        Draw::Letter(0),
        Draw::Letter(0),
        Draw::Erase(16, 2, true),
        Draw::Erase(0, 1, false),
        Draw::Sync,
        Draw::PeerLetter(2),
        Draw::PeerErase(6),
        Draw::Sync,
        Draw::Letter(6),
        Draw::Shows,
        Draw::Erase(6, 3, false),
    ];
    // The same with another device that only erases.
    let peer_only_erases = [
        Draw::Letter(10),
        Draw::Letter(3),
        Draw::Erase(62, 2, true),
        Draw::Sync,
        Draw::PeerErase(10),
        Draw::PeerErase(12),
        Draw::Sync,
        Draw::Undo,
        Draw::Erase(4, 1, false),
        Draw::Letter(0),
        Draw::PeerState("TODO"),
    ];
    // The person types two letters, the other device one before them, and the
    // person replaces their own two.
    let own_letters_replaced_beside_one = [
        Draw::Letter(1),
        Draw::Letter(2),
        Draw::Sync,
        Draw::PeerLetter(1),
        Draw::Sync,
        Draw::Shows,
        Draw::Erase(2, 2, true),
    ];
    // Letters that only the person typed and erased.
    let own_letter = [
        Draw::PeerErase(34),
        Draw::Letter(58),
        Draw::PeerLetter(51),
        Draw::Erase(10, 1, false),
        Draw::PeerLetter(7),
        Draw::Erase(51, 1, false),
        Draw::Sync,
        Draw::Letter(0),
        Draw::PeerLetter(12),
        Draw::Undo,
        Draw::Erase(43, 1, false),
        Draw::Erase(11, 1, false),
    ];
    // The same with letters typed over a selection.
    let own_letter_replaced = [
        Draw::Letter(56),
        Draw::Shows,
        Draw::PeerErase(20),
        Draw::PeerLetter(29),
        Draw::Letter(32),
        Draw::Letter(53),
        Draw::Erase(53, 3, true),
        Draw::Shows,
        Draw::PeerLetter(2),
        Draw::Erase(34, 1, true),
        Draw::PeerErase(35),
        Draw::Sync,
        Draw::Shows,
        Draw::Letter(8),
        Draw::Erase(16, 3, true),
    ];
    let fixed = [
        &left_letter[..],
        &peer_erased,
        &peer_only_erases,
        &own_letters_replaced_beside_one,
        &own_letter,
        &own_letter_replaced,
    ];
    for kind in [Kind::Task, Kind::Plain, Kind::Source] {
        for draws in fixed {
            block_on(undo_among(kind, draws)).unwrap_or_else(|e| panic!("{kind:?} {draws:?}: {e}"));
        }
    }
}

/// How often each [`Draw`] was drawn for one kind of block, over a fixed list.
fn require_each_draw(kind: Kind, draws: &[Draw]) {
    let names = [
        "Letter",
        "Erase",
        "PeerLetter",
        "PeerErase",
        "PeerState",
        "Sync",
        "Shows",
        "Undo",
        "Redo",
    ];
    // Only a task has a state that the other device can set.
    let of_kind = |name: &&str| kind == Kind::Task || *name != "PeerState";
    for name in names.into_iter().filter(of_kind) {
        let n = draws
            .iter()
            .filter(|draw| format!("{draw:?}").split('(').next() == Some(name))
            .count();
        println!("COUNT {kind:?} {name}: {n}");
        assert!(n > 0, "{kind:?}: no {name} was drawn");
    }
}

fn undo_takes_back_only_the_persons_letters(kind: Kind, part: usize) {
    let drawn = std::cell::RefCell::new(Vec::new());
    let config = ProptestConfig {
        cases: 32,
        source_file: Some(file!()),
        ..ProptestConfig::default()
    };
    let draws = prop::collection::vec(a_draw(), 1..=20);
    let result = part_runner(config, part).run(&draws, |draws| {
        drawn.borrow_mut().extend_from_slice(&draws);
        block_on(undo_among(kind, &draws)).map_err(TestCaseError::fail)?;
        // One writer alone: the whole text comes back, letter by letter.
        let alone: Vec<Draw> = draws
            .into_iter()
            .filter(|draw| !matches!(draw, Draw::PeerLetter(_) | Draw::PeerErase(_)))
            .collect();
        block_on(undo_among(kind, &alone)).map_err(|e| TestCaseError::fail(format!("alone: {e}")))
    });
    if let Err(e) = result {
        panic!("{kind:?}: {e}");
    }
    require_each_draw(kind, &drawn.into_inner());
}

#[test]
fn undo_takes_back_only_the_persons_letters_in_a_task_1() {
    undo_takes_back_only_the_persons_letters(Kind::Task, 0);
}

#[test]
fn undo_takes_back_only_the_persons_letters_in_a_task_2() {
    undo_takes_back_only_the_persons_letters(Kind::Task, 1);
}

#[test]
fn undo_takes_back_only_the_persons_letters_in_a_plain_block_1() {
    undo_takes_back_only_the_persons_letters(Kind::Plain, 2);
}

#[test]
fn undo_takes_back_only_the_persons_letters_in_a_plain_block_2() {
    undo_takes_back_only_the_persons_letters(Kind::Plain, 3);
}

#[test]
fn undo_takes_back_only_the_persons_letters_in_a_source_block_1() {
    undo_takes_back_only_the_persons_letters(Kind::Source, 4);
}

#[test]
fn undo_takes_back_only_the_persons_letters_in_a_source_block_2() {
    undo_takes_back_only_the_persons_letters(Kind::Source, 5);
}

/// The words of the marked text. A letter goes only between the two letters of
/// a word, so a word is marked as a whole or not at all.
const WORDS: [&str; 3] = ["ab", "cd", "ef"];
const MARKS: [InlineMark; 2] = [InlineMark::Bold, InlineMark::Italic];
const WORD_MARKS: [(usize, usize); 6] = [(0, 0), (0, 1), (1, 0), (1, 1), (2, 0), (2, 1)];

/// One drawn step in a marked text; `peer`: the other device does it.
#[derive(Debug, Clone)]
enum MarkDraw {
    /// Set the mark of a word and type a letter in it; when the writer sees the
    /// mark there, take it away.
    Mark {
        peer: bool,
        word: usize,
        mark: usize,
    },
    Letter {
        peer: bool,
        word: usize,
        at: usize,
    },
    Sync,
    Shows,
    Undo,
    Redo,
}

fn a_mark_draw() -> impl Strategy<Value = MarkDraw> {
    let (peer, word) = (any::<bool>, || 0..WORDS.len());
    prop_oneof![
        4 => (peer(), word(), 0..MARKS.len())
            .prop_map(|(peer, word, mark)| MarkDraw::Mark { peer, word, mark }),
        3 => (peer(), word(), 0..8usize)
            .prop_map(|(peer, word, at)| MarkDraw::Letter { peer, word, at }),
        3 => Just(MarkDraw::Sync),
        2 => Just(MarkDraw::Shows),
        3 => Just(MarkDraw::Undo),
        1 => Just(MarkDraw::Redo),
    ]
}

/// The place of a word of [`WORDS`] in `text`, in letters.
fn word_at(text: &str, word: usize) -> std::ops::Range<usize> {
    let place = |letter: char| {
        text.chars()
            .position(|c| c == letter)
            .unwrap_or_else(|| panic!("{letter:?} is gone from {text:?}"))
    };
    let mut ends = WORDS[word].chars().map(place);
    ends.next().expect("two letters")..ends.next().expect("two letters") + 1
}

/// For each mark of each word: is it there? `None`: on a part of the word.
type WordMarks = [[Option<bool>; MARKS.len()]; WORDS.len()];

fn word_marks(device: &Device) -> WordMarks {
    let block = stored(&device.doc).block;
    let spans = block.marks.unwrap_or_default();
    std::array::from_fn(|word| {
        let place = word_at(&block.content, word);
        std::array::from_fn(|mark| {
            let on = |at: usize| {
                spans
                    .iter()
                    .any(|s| s.mark == MARKS[mark] && (s.start..s.end).contains(&at))
            };
            let first = on(place.start);
            place.clone().all(|at| on(at) == first).then_some(first)
        })
    })
}

async fn marks_among(kind: Kind, first: &[usize], draws: &[MarkDraw]) -> Result<(), String> {
    let mut content = WORDS.map(str::to_string);
    for word in first {
        content[*word] = format!("*{}*", content[*word]);
    }
    let mut devices = two_devices(kind, &content.join(" ")).await;
    let at_first = word_marks(&devices[0]);
    let mut touched = Touched::default();
    let mut marked_by = [[[false; MARKS.len()]; WORDS.len()]; 2];
    for draw in draws {
        match draw {
            MarkDraw::Mark { peer, word, .. } | MarkDraw::Letter { peer, word, .. }
                if word_marks(&devices[usize::from(*peer)])[*word].contains(&None) => {}
            MarkDraw::Mark { peer, .. } | MarkDraw::Letter { peer, .. } => {
                let device = &mut devices[usize::from(*peer)];
                if *peer {
                    device.show_stored();
                }
                let before = word_marks(device);
                let (mut text, mut marks) = holon_org_format::extract_block_marks(&device.body());
                let mut wanted = None;
                let (word, at) = match draw {
                    MarkDraw::Mark { word, mark, .. } => {
                        let place = word_at(&text, *word);
                        let span = MarkSpan::new(place.start, place.end, MARKS[*mark].clone());
                        let there = marks.contains(&span);
                        if there {
                            marks.retain(|m| *m != span);
                        } else {
                            marks.push(span);
                        }
                        wanted = Some((*word, *mark, !there));
                        marked_by[usize::from(*peer)][*word][*mark] = true;
                        // An edit that changes a mark alone is no undo step.
                        (*word, 0)
                    }
                    MarkDraw::Letter { word, at, .. } => (*word, *at),
                    _ => unreachable!("an edit"),
                };
                let place = word_at(&text, word);
                let at = place.start + 1 + at % (place.len() - 1);
                let letter = if *peer {
                    touched.peer_typed += 1;
                    typed_letter(1, touched.peer_typed - 1)
                } else {
                    let letter = typed_letter(0, touched.typed.len());
                    touched.typed.push(letter);
                    letter
                };
                let mut letters: Vec<char> = text.chars().collect();
                letters.insert(at, letter);
                text = String::from_iter(letters);
                for span in &mut marks {
                    span.start += usize::from(span.start >= at);
                    span.end += usize::from(span.end > at);
                }
                holon_api::canonicalize_marks(&mut marks);
                let line = holon_org_format::render_inline_marks(&text, &marks);
                device.types(&line).await;
                let mut expected = before;
                if let Some((word, mark, there)) = wanted {
                    expected[word][mark] = Some(there);
                }
                let after = word_marks(device);
                if after != expected {
                    return Err(format!(
                        "{draw:?}: the marks are {after:?}, not {expected:?}"
                    ));
                }
            }
            MarkDraw::Sync => sync(&devices),
            MarkDraw::Shows => devices[0].show_stored(),
            MarkDraw::Undo => drop(step_back(&mut devices[0], &touched, false).await?),
            MarkDraw::Redo => drop(step_back(&mut devices[0], &touched, true).await?),
        }
        // Only where both changed the same mark can it be on a part of a word.
        for (word, mark) in WORD_MARKS {
            if word_marks(&devices[0])[word][mark].is_none()
                && !marked_by.iter().all(|by| by[word][mark])
            {
                return Err(format!(
                    "{draw:?}: {:?} is on a part of {:?}",
                    MARKS[mark], WORDS[word]
                ));
            }
        }
    }
    sync(&devices);

    let of_the_other = word_marks(&devices[1]);
    let mine = &mut devices[0];
    all_back(mine, &touched, true).await?;
    let newest = word_marks(mine);
    let newest_text = held(mine);
    all_back(mine, &touched, false).await?;
    let oldest = word_marks(mine);
    let oldest_text = held(mine);
    all_back(mine, &touched, true).await?;
    let again = word_marks(mine);
    for (word, mark) in WORD_MARKS {
        // Where both changed the same mark, either one may count.
        let (undone, redone) = match marked_by.map(|by| by[word][mark]) {
            [true, true] => continue,
            [true, false] => (at_first[word][mark], newest[word][mark]),
            [false, _] => (of_the_other[word][mark], of_the_other[word][mark]),
        };
        for (step, held, expected) in [("undone", oldest, undone), ("redone", again, redone)] {
            if held[word][mark] != expected {
                return Err(format!(
                    "{step}: {:?} of {:?} is {:?}",
                    MARKS[mark], WORDS[word], held[word][mark]
                ));
            }
        }
    }
    let sorted = |text: &str| {
        let mut letters: Vec<char> = text.chars().collect();
        letters.sort_unstable();
        String::from_iter(letters)
    };
    let peers: String = (0..touched.peer_typed)
        .map(|n| typed_letter(1, n))
        .collect();
    if sorted(&oldest_text) != sorted(&(WORDS.join(" ") + peers.as_str())) {
        return Err(format!("after the last undo: {oldest_text:?}"));
    }
    if sorted(&newest_text) != sorted(&held(mine)) {
        return Err(format!("{newest_text:?} became {:?}", held(mine)));
    }
    Ok(())
}

#[test]
fn marks_of_two_devices_stay_beside_keys_and_undo() {
    proptest!(ProptestConfig::with_cases(192), |(
        kind in prop::sample::select(vec![Kind::Task, Kind::Plain]),
        first in prop::sample::subsequence(vec![0, 1, 2], 0..=3),
        draws in prop::collection::vec(a_mark_draw(), 1..=16),
    )| {
        block_on(marks_among(kind, &first, &draws)).map_err(TestCaseError::fail)?;
    });
}

const TWO_BLOCKS: &str = "\
#+TITLE: Vault
#+ID: typing-page

* say help now
:PROPERTIES:
:ID: typing-block
:END:
* gone soon
:PROPERTIES:
:ID: deleted-block
:END:
";

/// Example-based: one order of events, in the desktop composition, whose undo
/// reads the live row before it replays a step.
#[test]
fn undo_goes_on_past_a_key_in_a_block_that_the_other_device_deleted() {
    const DELETED: &str = "block:deleted-block";
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime"),
    );
    rt.clone().block_on(async {
        let env = TestEnvironment::new(rt).expect("TestEnvironment::new");
        env.write_org_file("vault.org", TWO_BLOCKS)
            .await
            .expect("write vault.org");
        env.start_app(true).await.expect("start_app");
        env.settle().await;
        for (id, before, text) in [
            (TYPED, "say help now", "say helpa now"),
            (DELETED, "gone soon", "goneb soon"),
        ] {
            let mut vm = EditorViewModel::new(
                Vec::new(),
                Vec::new(),
                HashMap::from([("id".to_string(), Value::String(id.into()))]),
                "content".into(),
                String::new(),
            );
            vm.set_task_vocabulary(TaskKeywordVocabulary::default());
            let seed = vm.project_authority(before, &[], None);
            let seq = vm.last_local_seq();
            vm.set_buffer_from_authority(&seed, seq);
            let intent = vm
                .apply_local_edit(text)
                .expect("the key")
                .expect("a write");
            holon_frontend::execute_gesture(env.engine().as_ref(), intent)
                .await
                .expect("write the key");
        }
        env.settle().await;

        let doc = env
            .loro_doc_store()
            .expect("a Loro session")
            .read()
            .await
            .get_doc(DocScope::Global)
            .await
            .expect("global doc");
        let peer = open_store().await;
        peer.doc
            .apply_update(&doc.export_snapshot().expect("snapshot"))
            .expect("import");
        run_op(
            peer.engine.as_ref(),
            "set_field",
            &[
                ("id", TYPED),
                ("field", "content"),
                ("value", "say Zhelpa now"),
            ],
        )
        .await;
        run_op(peer.engine.as_ref(), "delete", &[("id", DELETED)]).await;
        doc.apply_update_with_origin(
            WriteOrigin::SyncImport,
            &peer.doc.export_snapshot().expect("snapshot"),
        )
        .expect("import");
        env.settle().await;

        let first = env.engine().undo().await.expect("undo");
        assert!(
            matches!(first, UndoOutcome::StaleDropped { .. }),
            "the undo of a key in a deleted block says so: {first:?}"
        );
        let second = env.engine().undo().await.expect("undo");
        assert_eq!(second, UndoOutcome::Applied);
        assert_eq!(stored(&doc).block.content, "say Zhelp now");
    });
}
