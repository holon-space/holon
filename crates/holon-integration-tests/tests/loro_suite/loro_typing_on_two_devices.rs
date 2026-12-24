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

use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::OpOrigin;
use holon_api::OperationEngine;
use holon_api::SnapshotBlock;
use holon_api::SystemClock;
use holon_api::Value;
use holon_core::cell_registry::EntityCellRegistry;
use holon_core::cell_registry::EntityCellRegistryExt;
use holon_frontend::editor_view_model::EditorViewModel;
use holon_loro::DocScope;
use holon_loro::LoroBlockOperations;
use holon_loro::LoroDocument;
use holon_loro::LoroDocumentStore;
use holon_loro::block_cell_registry::BlockCellRegistry;
use holon_loro::snapshot_blocks_from_doc;
use holon_loro_wiring::loro_block_query_source::loro_operation_engine;
use holon_org_format::TaskKeywordVocabulary;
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
    vm: EditorViewModel,
    /// Byte offset in the editor's text.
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

async fn run_op(engine: &dyn OperationEngine, op: &str, params: &[(&str, &str)]) {
    let params = params
        .iter()
        .map(|(k, v)| (Arc::from(*k), Value::String(v.to_string())))
        .collect();
    engine
        .execute_operation(&EntityName::new("block"), op, params, OpOrigin::User)
        .await
        .unwrap_or_else(|e| panic!("{op}: {e:#}"));
}

struct Store {
    engine: Arc<dyn OperationEngine>,
    doc: Arc<LoroDocument>,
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
    let engine = loro_operation_engine(
        LoroBlockOperations::new(Arc::new(RwLock::new(documents)), Arc::new(SystemClock)),
        doc.clone(),
        Arc::new(holon_conditions::ConditionBus::new()),
        Arc::new(SystemClock),
    );
    Store {
        engine,
        doc,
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
            vm,
            caret: 0,
            typed: 0,
            _dir: store.dir,
        };
        device.show_stored();
        device
    }

    fn show_stored(&mut self) {
        let block = stored(&self.doc);
        let marks = block.block.marks.clone().unwrap_or_default();
        let text =
            self.vm
                .project_authority(&block.block.content, &marks, task_state(&block).as_deref());
        let seq = self.vm.last_local_seq();
        self.vm.set_buffer_from_authority(&text, seq);
    }

    async fn press(&mut self, key: Key, device: usize) {
        let mut text = self.vm.buffer().to_string();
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
        let intent = self
            .vm
            .apply_local_edit(&text)
            .expect("the editor takes the key");
        if let Some(intent) = intent {
            holon_frontend::execute_gesture(self.engine.as_ref(), intent)
                .await
                .unwrap_or_else(|e| panic!("writing {text:?}: {e:#}"));
        }
    }

    /// The letter of the word left of the caret.
    fn letter_before_caret(&self, word_start: usize) -> Option<char> {
        self.vm.buffer()[word_start..self.caret].chars().next_back()
    }
}

fn sync(devices: &[Device; 2]) {
    let from_first = devices[0].doc.export_snapshot().expect("snapshot");
    let from_second = devices[1].doc.export_snapshot().expect("snapshot");
    devices[0].doc.apply_update(&from_second).expect("import");
    devices[1].doc.apply_update(&from_first).expect("import");
}

async fn two_devices(case: &Case) -> [Device; 2] {
    let first = open_store().await;
    let no_parent = EntityUri::no_parent().to_string();
    let engine = first.engine.as_ref();
    run_op(
        engine,
        "create",
        &[("id", PAGE), ("parent_id", &no_parent), ("content", "Page")],
    )
    .await;
    run_op(engine, "add_tag", &[("id", PAGE), ("tag", "Page")]).await;
    run_op(
        engine,
        "create",
        &[
            ("id", TYPED),
            ("parent_id", PAGE),
            ("content", &case.content()),
        ],
    )
    .await;
    if case.kind == Kind::Task {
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
    [
        Device::focus(first, case.kind),
        Device::focus(second, case.kind),
    ]
}

async fn type_on_two_devices(case: &Case) -> TestCaseResult {
    let mut devices = two_devices(case).await;
    let keyword = if case.kind == Kind::Task { "TODO " } else { "" };
    let word_start = keyword.len() + case.before.len();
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
                let anchor = device.letter_before_caret(word_start);
                device.show_stored();
                // The caret stays behind the letter it stood behind; when the
                // other device erased that letter, at the start of the word.
                device.caret = anchor
                    .and_then(|c| device.vm.buffer()[word_start..].rfind(c).map(|at| (c, at)))
                    .map_or(word_start, |(c, at)| word_start + at + c.len_utf8());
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

fn check(case: &Case) -> TestCaseResult {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(type_on_two_devices(case))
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
                // An emptied task shows no space behind its keyword, so the
                // word would have no fixed start there.
                before: if kind == Kind::Task { "say " } else { before },
                carets: carets.map(|at| at.index(word.len() + 1)),
                word: word.into_iter().collect(),
                after,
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
