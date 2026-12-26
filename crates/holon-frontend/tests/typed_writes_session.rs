//! Letters typed into real editors, on their way through the reactive engine
//! and its session into a store that refuses, fails half way, panics or
//! answers late. At rest the store holds every typed letter once, or the
//! person was told which text is missing.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Result;
use futures::FutureExt;
use futures::future::BoxFuture;
use holon_api::BEFORE_TEXT_PARAM;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::OpOrigin;
use holon_api::OpOutcome;
use holon_api::SourceKeystroke;
use holon_api::UndoOutcome;
use holon_api::Value;
use holon_api::entity_profile::ProfileResolving;
use holon_api::render_types::OperationWiring;
use holon_core::storage::BlockQuerySource;
use holon_core::storage::BlockSnapshot;
use holon_frontend::editor_view_model::EditorViewModel;
use holon_frontend::editor_view_model::dispatch_structural_key;
use holon_frontend::editor_view_model::dispatch_text_change;
use holon_frontend::operations::OperationIntent;
use holon_frontend::platform::BootDisclosure;
use holon_frontend::platform::BootStep;
use holon_frontend::platform::PlatformCapabilities;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveEngine;
use holon_frontend::typed_writes::KEEP_ACCEPTED;
use holon_frontend::typed_writes::UnsavedText;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;
use tokio::sync::oneshot;

/// The second block is a task, so its keys commit its whole source line.
const BLOCKS: [&str; 2] = ["block:above", "block:below"];
const START: [&str; 2] = ["", "TODO "];
const BELOW: usize = 1;
/// Longer than the session waits before it says that the store is silent.
const LATE: Duration = Duration::from_secs(11);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Answer {
    Accept,
    /// Nothing was written.
    Refuse,
    /// An error of a writer that had started and wrote nothing.
    FailBefore,
    /// An error that came after the text was written.
    FailAfter,
    /// A panic before the text was written.
    Panic,
    PanicAfter,
}

const ANSWERS: [Answer; 6] = [
    Answer::Accept,
    Answer::Refuse,
    Answer::FailBefore,
    Answer::FailAfter,
    Answer::Panic,
    Answer::PanicAfter,
];

#[derive(Debug, Clone, Copy, PartialEq)]
enum Op {
    Indent(usize),
    /// The text of the block below goes to the end of the block above.
    Join,
    Undo,
}

impl Op {
    fn touches(self, block: usize) -> bool {
        match self {
            Op::Indent(b) => b == block,
            Op::Join | Op::Undo => true,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Event {
    Insert {
        block: usize,
        at: usize,
    },
    Delete {
        block: usize,
        at: usize,
    },
    Op(Op),
    /// The store answers its oldest call on this block.
    Answer {
        block: usize,
        answer: Answer,
    },
    /// The caret leaves both blocks.
    Leave,
    /// The store stays silent past the limit.
    Late,
    /// Another device types into the stored text.
    Remote {
        block: usize,
        at: usize,
    },
    /// The editor takes over the stored text.
    Adopt {
        block: usize,
    },
}

fn event() -> impl Strategy<Value = Event> {
    let block = || 0..BLOCKS.len();
    let answer = prop_oneof![
        6 => Just(Answer::Accept),
        3 => Just(Answer::Refuse),
        1 => Just(Answer::FailBefore),
        1 => Just(Answer::FailAfter),
        1 => Just(Answer::Panic),
        1 => Just(Answer::PanicAfter),
    ];
    let op = prop_oneof![
        3 => block().prop_map(Op::Indent),
        1 => Just(Op::Join),
        1 => Just(Op::Undo),
    ];
    prop_oneof![
        8 => (block(), 0..6usize).prop_map(|(block, at)| Event::Insert { block, at }),
        3 => (block(), 0..6usize).prop_map(|(block, at)| Event::Delete { block, at }),
        2 => op.prop_map(Event::Op),
        8 => (block(), answer).prop_map(|(block, answer)| Event::Answer { block, answer }),
        1 => Just(Event::Leave),
        1 => Just(Event::Late),
        1 => (block(), 0..6usize).prop_map(|(block, at)| Event::Remote { block, at }),
        1 => block().prop_map(|block| Event::Adopt { block }),
    ]
}

#[derive(Debug, Clone)]
enum Call {
    Text {
        block: usize,
        before: String,
        value: String,
    },
    /// The position of the operation in [`World::ops`].
    Op(usize, Op),
}

impl Call {
    fn touches(&self, block: usize) -> bool {
        match self {
            Call::Text { block: b, .. } => *b == block,
            Call::Op(_, op) => op.touches(block),
        }
    }
}

#[derive(Default)]
struct Store {
    /// Calls without an answer, in the order in which the engine admitted
    /// them.
    waiting: Vec<(Call, oneshot::Sender<Answer>)>,
    started: Vec<usize>,
    /// The operations that carry no number, in the order of their gestures.
    undos: Vec<usize>,
}

struct StoreEngine(Arc<Mutex<Store>>);

impl StoreEngine {
    fn call(&self, call: Call) -> BoxFuture<'static, Result<OpOutcome>> {
        let (answer, answered) = oneshot::channel();
        let mut store = self.0.lock().unwrap();
        if let Call::Op(n, _) = call {
            store.started.push(n);
        }
        store.waiting.push((call, answer));
        async move {
            match answered.await.expect("the test answers every call") {
                Answer::Accept => Ok(OpOutcome::proven(None)),
                Answer::Refuse => Err(anyhow::anyhow!("the store refuses")),
                Answer::FailBefore | Answer::FailAfter => {
                    Err(may_be_written(anyhow::anyhow!("the store fails")))
                }
                Answer::Panic | Answer::PanicAfter => panic!("the store panics"),
            }
        }
        .boxed()
    }
}

fn may_be_written(error: anyhow::Error) -> anyhow::Error {
    error.context(holon_api::MayBeWritten)
}

fn index(block: &str) -> usize {
    BLOCKS.iter().position(|b| *b == block).unwrap()
}

#[async_trait::async_trait]
impl holon_api::OperationEngine for StoreEngine {
    fn admit(
        &self,
        request: holon_api::admission::OpRequest,
    ) -> Result<holon_api::admission::Ticket> {
        unreachable!("the session runs what it admits: {}", request.op_name)
    }

    fn run(&self, _: holon_api::admission::Ticket) -> BoxFuture<'static, Result<OpOutcome>> {
        unreachable!("no ticket was given out")
    }

    fn execute_operation(
        &self,
        _: &EntityName,
        op_name: &str,
        params: holon_api::StorageEntity,
        _: OpOrigin,
    ) -> BoxFuture<'static, Result<OpOutcome>> {
        let text = |key: &str| params[key].as_string().unwrap().to_string();
        let block = index(&text("id"));
        let number = || params["n"].as_i64().unwrap() as usize;
        self.call(match op_name {
            "set_field" => Call::Text {
                block,
                before: text(BEFORE_TEXT_PARAM),
                value: text("value"),
            },
            "indent" => Call::Op(number(), Op::Indent(block)),
            "join_block" => Call::Op(number(), Op::Join),
            other => unreachable!("the test sends no {other}"),
        })
    }

    fn commit_keystroke(&self, key: SourceKeystroke) -> BoxFuture<'static, Result<OpOutcome>> {
        self.call(Call::Text {
            block: index(&key.id),
            before: key.before,
            value: key.source,
        })
    }

    async fn available_operations(
        &self,
        _: &str,
    ) -> Vec<holon_api::render_types::OperationDescriptor> {
        Vec::new()
    }

    async fn has_operation(&self, _: &str, _: &str) -> bool {
        false
    }

    async fn undo(&self) -> Result<UndoOutcome> {
        let n = self.0.lock().unwrap().undos.remove(0);
        self.call(Call::Op(n, Op::Undo)).await?;
        Ok(UndoOutcome::Applied)
    }

    async fn redo(&self) -> Result<UndoOutcome> {
        unreachable!("the test does not redo")
    }

    async fn can_undo(&self) -> bool {
        true
    }

    async fn can_redo(&self) -> bool {
        false
    }
}

struct NoBlocks;

#[async_trait::async_trait]
impl BlockQuerySource for NoBlocks {
    async fn snapshot(
        &self,
    ) -> std::result::Result<BlockSnapshot, Box<dyn std::error::Error + Send + Sync>> {
        Ok(BlockSnapshot::from_ordered(
            Vec::new(),
            std::iter::empty::<holon_core::storage::FocusRoot>(),
        ))
    }
}

struct NoUi;

#[async_trait::async_trait]
impl holon_api::UiWatcher for NoUi {
    async fn watch_ui(self: Arc<Self>, _: EntityUri) -> Result<holon_api::WatchHandle> {
        anyhow::bail!("NoUi watches no UI")
    }
}

struct NoProfiles;

impl ProfileResolving for NoProfiles {
    fn resolve(&self, _: &HashMap<String, Value>) -> Arc<holon_api::RenderProfile> {
        unreachable!("a key resolves no profile")
    }

    fn resolve_with_computed(
        &self,
        _: &HashMap<String, Value>,
    ) -> (Arc<holon_api::RenderProfile>, HashMap<String, Value>) {
        unreachable!("a key resolves no profile")
    }

    fn resolve_batch(&self, _: &[HashMap<String, Value>]) -> Vec<Arc<holon_api::RenderProfile>> {
        unreachable!("a key resolves no profile")
    }
}

fn build_engine(store: &Arc<Mutex<Store>>) -> Arc<ReactiveEngine> {
    build_engine_with(store, |_| {})
}

fn build_engine_with(
    store: &Arc<Mutex<Store>>,
    change: impl FnOnce(&mut holon_frontend::SessionParts),
) -> Arc<ReactiveEngine> {
    let disclosure = BootDisclosure::new(PlatformCapabilities::current());
    disclosure.performed(BootStep::ThemeAndPreferences);
    disclosure.performed(BootStep::PublishErrorTracker);
    let mut parts = holon_frontend::SessionParts::with_capabilities(
        None,
        Arc::new(NoBlocks),
        Some(Arc::new(StoreEngine(store.clone()))),
        Arc::new(NoUi),
        Arc::new(NoProfiles),
        holon_api::link_parser::LinkTargetClassifier::default(),
        disclosure.finish(),
    );
    change(&mut parts);
    Arc::new(ReactiveEngine::new(
        Arc::new(holon_frontend::FrontendSession::from_parts(parts)),
        tokio::runtime::Handle::current(),
        Arc::new(holon_frontend::shadow_builders::build_shadow_interpreter()),
        |_, _| unreachable!("a key interprets nothing"),
        Arc::new(OnceLock::new()),
        Arc::new(holon_core::NoReadOnlyDocuments),
    ))
}

fn set_field_wiring() -> OperationWiring {
    let param = |name: &str| {
        holon_api::render_types::OperationParam::from_hint(
            name,
            holon_api::render_types::TypeHint::String,
            String::new(),
        )
    };
    OperationWiring {
        modified_param: String::new(),
        descriptor: holon_api::render_types::OperationDescriptor {
            entity_name: EntityName::new("block"),
            entity_short_name: "block".into(),
            name: "set_field".into(),
            display_name: "set_field".into(),
            required_params: vec![param("id"), param("field"), param("value")],
            optional_params: vec![],
            affected_fields: vec!["content".into()],
            id_column: "id".to_string(),
            description: String::new(),
            target_scope: holon_api::TargetScope::Block,
            boundary_behavior: holon_api::BoundaryBehavior::Unclassified,
            menu_exposure: holon_api::MenuExposure::NotListed {
                surface: holon_api::NonMenuSurface::Test,
            },
            trigger: None,
            bound_params: Default::default(),
            marking_delta: holon_api::marking::MarkingDelta::Undeclared,
            guard: holon_api::pattern::OpGuard::None,
            arcs: holon_api::arcs::TransitionArcs::Undeclared,
        },
    }
}

fn editor(block: usize) -> Mutex<EditorViewModel> {
    let context = HashMap::from([("id".to_string(), Value::String(BLOCKS[block].into()))]);
    let mut vm = EditorViewModel::new(
        vec![set_field_wiring()],
        Vec::new(),
        context,
        "content".into(),
        String::new(),
    );
    vm.set_task_vocabulary(holon_org_format::TaskKeywordVocabulary::default());
    let surface = vm.project_authority("", &[], (block == BELOW).then_some("TODO"));
    assert_eq!(surface, START[block].trim_end());
    vm.set_buffer_from_authority(START[block], 0);
    Mutex::new(vm)
}

fn is_letter(c: char) -> bool {
    !c.is_ascii()
}

/// The letters that `value` adds to `before` go in, the letters that it lacks
/// go out, others stay.
fn splice(stored: &str, before: &str, value: &str) -> String {
    let mut out: Vec<char> = stored
        .chars()
        .filter(|c| !before.contains(*c) || value.contains(*c))
        .collect();
    let mut previous = None;
    for c in value.chars() {
        if !before.contains(c) {
            let at = previous
                .and_then(|p| out.iter().rposition(|o| *o == p))
                .map_or(0, |i| i + 1);
            out.insert(at, c);
        }
        previous = Some(c);
    }
    out.into_iter().collect()
}

/// One letter that a key put in or took out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Change {
    block: usize,
    letter: char,
    typed: bool,
}

struct OpSeen {
    op: Op,
    /// The person's last word on each letter of the blocks it touches.
    letters: Vec<Change>,
}

struct World {
    engine: Arc<ReactiveEngine>,
    store: Arc<Mutex<Store>>,
    notices: Arc<Mutex<Vec<String>>>,
    editors: [Mutex<EditorViewModel>; 2],
    stored: [String; 2],
    ops: Vec<OpSeen>,
    changes: BTreeMap<char, Change>,
    remote: BTreeSet<char>,
    /// A join takes the caret out of the block below until it has an answer.
    joining: Option<usize>,
    adopted: bool,
    next_letter: u32,
}

/// Returns when every task waits for the store.
async fn idle() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

impl World {
    fn new() -> Self {
        let store = Arc::new(Mutex::new(Store::default()));
        let engine = build_engine(&store);
        let notices = Arc::new(Mutex::new(Vec::new()));
        let shown = notices.clone();
        engine
            .ui_state()
            .set_op_failure_sink(Arc::new(move |text| shown.lock().unwrap().push(text)));
        Self {
            engine,
            store,
            notices,
            editors: [editor(0), editor(1)],
            stored: START.map(str::to_string),
            ops: Vec::new(),
            changes: BTreeMap::new(),
            remote: BTreeSet::new(),
            joining: None,
            adopted: false,
            next_letter: 0,
        }
    }

    fn letter(&mut self) -> char {
        self.next_letter += 1;
        char::from_u32(0x4e00 + self.next_letter).unwrap()
    }

    fn buffer(&self, block: usize) -> String {
        self.editors[block].lock().unwrap().buffer().to_string()
    }

    fn notices(&self, starts: &str) -> Vec<String> {
        let shown = self.notices.lock().unwrap();
        shown
            .iter()
            .filter(|n| n.contains(starts))
            .cloned()
            .collect()
    }

    fn is_in(&self, change: &Change) -> bool {
        self.stored.iter().any(|text| text.contains(change.letter)) == change.typed
    }

    /// Whether a notice about text that is not in the store shows the change.
    fn is_told(&self, change: &Change) -> bool {
        self.notices("was not saved. Copy it")
            .iter()
            .chain(&self.notices("may not be saved"))
            .any(|notice| notice.contains(change.letter) == change.typed)
    }

    fn type_text(&mut self, change: Change, letters: Vec<char>) -> Result<(), String> {
        self.changes.insert(change.letter, change);
        let text: String = START[change.block].chars().chain(letters).collect();
        self.focus(Some(change.block));
        dispatch_text_change(
            &mut self.editors[change.block].lock().unwrap(),
            self.engine.as_ref(),
            &text,
        )
        .map_err(|e| format!("the key is refused: {e:#}"))?
        .ok_or("a changed text sends nothing")?;
        Ok(())
    }

    fn focus(&self, block: Option<usize>) {
        let uri = block.map(|b| EntityUri::parse(BLOCKS[b]).unwrap());
        if BuilderServices::focused_block(self.engine.as_ref()) != uri {
            BuilderServices::set_focus(self.engine.as_ref(), uri);
        }
    }

    fn letters(&self, block: usize) -> Vec<char> {
        self.buffer(block)
            .chars()
            .filter(|c| is_letter(*c))
            .collect()
    }

    fn adopt(&mut self, block: usize) {
        self.adopted = true;
        let mut editor = self.editors[block].lock().unwrap();
        let seq = editor.last_local_seq();
        editor.set_buffer_from_authority(&self.stored[block], seq);
    }

    async fn act(&mut self, event: Event) -> Result<(), String> {
        let caret_is_gone = |block: usize| self.joining.is_some() && block == BELOW;
        match event {
            Event::Insert { block, at } if !caret_is_gone(block) => {
                let letter = self.letter();
                let mut letters = self.letters(block);
                letters.insert(at % (letters.len() + 1), letter);
                let typed = true;
                self.type_text(
                    Change {
                        block,
                        letter,
                        typed,
                    },
                    letters,
                )
            }
            Event::Delete { block, at } if !caret_is_gone(block) => {
                let mut letters = self.letters(block);
                if letters.is_empty() {
                    return Ok(());
                }
                let letter = letters.remove(at % letters.len());
                let typed = false;
                self.type_text(
                    Change {
                        block,
                        letter,
                        typed,
                    },
                    letters,
                )
            }
            Event::Op(op) if self.joining.is_none() => {
                self.gesture(op).await;
                Ok(())
            }
            Event::Insert { .. } | Event::Delete { .. } | Event::Op(_) => Ok(()),
            Event::Answer { block, answer } => self.answer(block, answer).await,
            Event::Leave => {
                self.focus(None);
                idle().await;
                Ok(())
            }
            Event::Late => {
                idle().await;
                let silent: Vec<String> = {
                    let store = self.store.lock().unwrap();
                    let texts = store.waiting.iter().filter_map(|(call, _)| match call {
                        Call::Text { value, .. } => Some(value.clone()),
                        Call::Op(..) => None,
                    });
                    texts.collect()
                };
                tokio::time::sleep(LATE).await;
                let told = self.notices("does not answer");
                match silent.iter().find(|t| !told.iter().any(|n| n.contains(*t))) {
                    Some(text) => Err(format!("nobody is told that {text:?} has no answer")),
                    None => Ok(()),
                }
            }
            Event::Remote { block, at } => {
                let letter = self.letter();
                self.remote.insert(letter);
                let mut text: Vec<char> = self.stored[block].chars().collect();
                let start = START[block].len();
                text.insert(start + at % (text.len() - start + 1), letter);
                self.stored[block] = text.into_iter().collect();
                Ok(())
            }
            Event::Adopt { block } => {
                self.adopt(block);
                Ok(())
            }
        }
    }

    async fn gesture(&mut self, op: Op) {
        let n = self.ops.len();
        let letters = self.changes.values().filter(|c| op.touches(c.block));
        self.ops.push(OpSeen {
            op,
            letters: letters.copied().collect(),
        });
        let (name, block) = match op {
            Op::Indent(block) => ("indent", block),
            Op::Join => ("join_block", BELOW),
            Op::Undo => {
                self.store.lock().unwrap().undos.push(n);
                let session = self.engine.session().clone();
                let notices = self.notices.clone();
                let store = self.store.clone();
                tokio::spawn(async move {
                    if let Err(e) = session.undo().await {
                        store.lock().unwrap().undos.retain(|undo| *undo != n);
                        notices.lock().unwrap().push(format!("{e:#}"));
                    }
                });
                // An undo takes its place when it is first polled.
                idle().await;
                return;
            }
        };
        if op == Op::Join {
            self.joining = Some(n);
        }
        self.focus(Some(block));
        let services: Arc<dyn BuilderServices> = self.engine.clone();
        let params = HashMap::from([
            ("id".to_string(), Value::String(BLOCKS[block].into())),
            ("n".to_string(), Value::Integer(n as i64)),
        ]);
        dispatch_structural_key(
            &self.editors[block],
            &services,
            &self.buffer(block),
            OperationIntent::new("block".into(), name.into(), params),
        );
    }

    /// The oldest call on `block`, if no older call on its other block waits.
    async fn answer(&mut self, block: usize, answer: Answer) -> Result<(), String> {
        let (call, sender) = {
            let mut store = self.store.lock().unwrap();
            let Some(at) = store.waiting.iter().position(|(c, _)| c.touches(block)) else {
                return Ok(());
            };
            let shares = |other: &Call| {
                (0..BLOCKS.len()).any(|b| other.touches(b) && store.waiting[at].0.touches(b))
            };
            if store.waiting[..at].iter().any(|(c, _)| shares(c)) {
                return Ok(());
            }
            store.waiting.remove(at)
        };
        let written = matches!(
            answer,
            Answer::Accept | Answer::FailAfter | Answer::PanicAfter
        );
        match call {
            Call::Text {
                block,
                before,
                value,
            } if written => self.stored[block] = splice(&self.stored[block], &before, &value),
            Call::Op(n, op) => {
                for change in &self.ops[n].letters {
                    if !self.is_in(change) && !self.is_told(change) {
                        return Err(format!("{op:?} runs without {change:?}"));
                    }
                }
                if op == Op::Join {
                    if written {
                        let moved: String = self.stored[BELOW]
                            .chars()
                            .filter(|c| is_letter(*c))
                            .collect();
                        self.stored[0].push_str(&moved);
                        self.stored[BELOW] = START[BELOW].to_string();
                        self.changes.values_mut().for_each(|c| c.block = 0);
                    }
                    self.joining = None;
                    self.adopt(0);
                    self.adopt(BELOW);
                }
            }
            Call::Text { .. } => {}
        }
        sender.send(answer).expect("the engine waits for the store");
        idle().await;
        let resolved = self.notices("not done, because").len() + self.started();
        if resolved == self.ops.len() {
            let store = self.store.lock().unwrap();
            self.joining = self.joining.filter(|n| store.started.contains(n));
        }
        Ok(())
    }

    fn started(&self) -> usize {
        self.store.lock().unwrap().started.len()
    }

    /// The caret leaves, and the store answers all, first with `answers`.
    async fn finish(&mut self, answers: &[Answer]) -> Result<(), String> {
        self.focus(None);
        idle().await;
        let mut answers = answers.iter().copied();
        for _ in 0..1000 {
            if self.store.lock().unwrap().waiting.is_empty() {
                return Ok(());
            }
            let answer = answers.next().unwrap_or(Answer::Accept);
            for block in 0..BLOCKS.len() {
                self.answer(block, answer).await?;
            }
        }
        Err("the session sends without end".into())
    }

    fn check_at_rest(&self) -> Result<(), String> {
        for change in self.changes.values() {
            let stored = self.stored.concat();
            let copies = stored.matches(change.letter).count();
            if copies > 1 {
                return Err(format!("{copies} copies of {change:?} in {stored:?}"));
            }
            if !self.is_in(change) && !self.is_told(change) {
                return Err(format!("{change:?} is lost without a word"));
            }
        }
        let started = self.store.lock().unwrap().started.clone();
        if !started.is_sorted() {
            return Err(format!("operations overtake: {started:?}"));
        }
        let failed = self.notices("not done, because").len();
        if started.len() + failed != self.ops.len() {
            let ops: Vec<Op> = self.ops.iter().map(|o| o.op).collect();
            return Err(format!(
                "of {ops:?} only {started:?} started and {failed} failed"
            ));
        }
        let missing = self.notices("saved. Copy").len() + self.notices("may not be saved").len();
        if missing == 0 && !self.adopted {
            for block in 0..BLOCKS.len() {
                let mut stored = self.stored[block].clone();
                stored.retain(|c| !self.remote.contains(&c));
                let shown = self.buffer(block);
                if stored != shown {
                    return Err(format!(
                        "block {block}: the store holds {stored:?}, the editor {shown:?}"
                    ));
                }
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Seen {
    lost: bool,
    op_failed: bool,
    joined: bool,
    silent: bool,
    compared: bool,
}

fn run(events: &[Event], at_the_end: &[Answer]) -> Result<Seen, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("a current-thread runtime builds");
    runtime.block_on(async {
        let mut world = World::new();
        for event in events {
            world.act(*event).await?;
        }
        world.finish(at_the_end).await?;
        world.check_at_rest()?;
        let lost = !world.notices("saved. Copy").is_empty();
        Ok(Seen {
            lost,
            op_failed: !world.notices("not done, because").is_empty(),
            joined: world.ops.iter().any(|o| o.op == Op::Join),
            silent: !world.notices("does not answer").is_empty(),
            compared: !lost && !world.adopted,
        })
    })
}

/// Each case reaches a state that the random events can miss.
fn fixed_cases() -> Vec<(String, Vec<Event>, Vec<Answer>)> {
    use Answer::*;
    let key = |block| Event::Insert {
        block,
        at: usize::MAX,
    };
    let say = |block, answer| Event::Answer { block, answer };
    let mut cases = Vec::new();
    let mut case = |name: String, events: &[Event], end: &[Answer]| {
        cases.push((name, events.to_vec(), end.to_vec()))
    };
    case(
        "a key waits behind an undo".into(),
        &[
            key(0),
            key(1),
            Event::Op(Op::Undo),
            Event::Delete { block: 0, at: 0 },
        ],
        &[],
    );
    for b in 0..BLOCKS.len() {
        for first in ANSWERS {
            for (name, events) in [
                ("then a key", vec![key(b), say(b, first), key(b)]),
                ("with a key behind it", vec![key(b), key(b), say(b, first)]),
                ("then the caret leaves", vec![key(b), say(b, first)]),
                (
                    "with an indent behind it",
                    vec![key(b), Event::Op(Op::Indent(b)), say(b, first)],
                ),
                (
                    "with an undo behind it",
                    vec![key(b), Event::Op(Op::Undo), say(b, first)],
                ),
                (
                    "with a join behind it",
                    vec![key(b), key(b), Event::Op(Op::Join), say(b, first)],
                ),
                (
                    "after the limit",
                    vec![key(b), Event::Late, key(b), say(b, first)],
                ),
            ] {
                case(format!("block {b}: {first:?} {name}"), &events, &[]);
            }
        }
        case(
            format!("block {b}: refused two times"),
            &[key(b)],
            &[Refuse, Refuse],
        );
        case(
            format!("block {b}: refused two times before an indent"),
            &[key(b), Event::Op(Op::Indent(b))],
            &[Refuse, Refuse],
        );
        case(
            format!("block {b}: the stored text replaces refused letters"),
            &[
                key(b),
                say(b, Refuse),
                Event::Remote { block: b, at: 0 },
                Event::Adopt { block: b },
                key(b),
            ],
            &[],
        );
        case(
            format!("block {b}: a refused deletion"),
            &[
                key(b),
                say(b, Accept),
                Event::Delete { block: b, at: 0 },
                say(b, Refuse),
                Event::Leave,
            ],
            &[],
        );
    }
    cases
}

#[test]
fn typed_letters_reach_the_store_once_or_the_person_is_told() {
    let cases = fixed_cases();
    let red: Vec<String> = cases
        .iter()
        .filter_map(|(name, events, end)| {
            let e = run(events, end).err()?;
            Some(format!("{name}: {e}"))
        })
        .collect();
    assert!(
        red.is_empty(),
        "{} of {} fixed cases:\n{}",
        red.len(),
        cases.len(),
        red.join("\n")
    );
    let seen = std::cell::RefCell::new([0usize; 5]);
    let mut runner = TestRunner::new(Config {
        cases: 1024,
        failure_persistence: None,
        ..Config::default()
    });
    let answers = prop::collection::vec(prop::sample::select(ANSWERS.to_vec()), 0..4);
    runner
        .run(
            &(prop::collection::vec(event(), 1..50), answers),
            |(events, answers)| {
                let case = run(&events, &answers).map_err(TestCaseError::fail)?;
                let kinds = [
                    case.lost,
                    case.op_failed,
                    case.joined,
                    case.silent,
                    case.compared,
                ];
                for (count, kind) in seen.borrow_mut().iter_mut().zip(kinds) {
                    *count += usize::from(kind);
                }
                Ok(())
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
    let seen = seen.into_inner();
    println!("lost, operation failed, joined, silent, compared with the editor: {seen:?}");
    assert!(
        seen.iter().all(|n| *n > 20),
        "too few cases of a kind: {seen:?}"
    );
}

/// Not a PBT: these are all cases. What the person sees and the file has after
/// one key, for each failure of the store, broken or not, with a file that can
/// be written or not.
#[tokio::test(start_paused = true)]
async fn text_for_a_broken_store_is_in_the_file_and_the_notice_says_so() {
    let failures = [
        Answer::Refuse,
        Answer::FailBefore,
        Answer::FailAfter,
        Answer::Panic,
        Answer::PanicAfter,
    ];
    for (answer, broken, blocked) in failures.into_iter().flat_map(|answer| {
        [(false, false), (false, true), (true, false), (true, true)]
            .map(|(broken, blocked)| (answer, broken, blocked))
    }) {
        let case = format!("{answer:?} broken={broken} blocked={blocked}");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("holon.unsaved-text.jsonl");
        if blocked {
            std::fs::create_dir(&file).unwrap();
        }
        let store = Arc::new(Mutex::new(Store::default()));
        let engine = build_engine_with(&store, |parts| {
            parts.config_dir = dir.path().to_path_buf();
            parts.store_broken = Arc::new(move || std::future::ready(broken).boxed());
        });
        let notices: Arc<Mutex<Vec<String>>> = Arc::default();
        let shown = notices.clone();
        engine
            .ui_state()
            .set_op_failure_sink(Arc::new(move |text| shown.lock().unwrap().push(text)));
        dispatch_text_change(
            &mut editor(0).lock().unwrap(),
            engine.as_ref(),
            "typed text",
        )
        .unwrap();
        idle().await;
        let (_, waiting) = store.lock().unwrap().waiting.remove(0);
        assert!(waiting.send(answer).is_ok(), "{case}: the store was asked");
        idle().await;

        let notices = notices.lock().unwrap().clone();
        let about_file: Vec<&String> = notices
            .iter()
            .filter(|n| n.contains("typed text") && n.contains(&file.display().to_string()))
            .collect();
        assert_eq!(about_file.len(), usize::from(broken), "{case}: {notices:?}");
        if let [notice] = about_file[..] {
            assert_eq!(
                notice.contains("Copy this text"),
                blocked,
                "{case}: {notice}"
            );
        }
        let kept = file
            .is_file()
            .then(|| std::fs::read_to_string(&file).unwrap());
        assert_eq!(
            kept.is_some_and(|kept| kept.contains("typed text")),
            broken && !blocked,
            "{case}"
        );
    }
}

/// Not a PBT: these are all cases. The store breaks after it accepted a text
/// and no key follows: the text is in the file while the session runs, unless
/// it is older than the limit, and a text refused later stands behind it.
#[tokio::test(start_paused = true)]
async fn accepted_text_is_in_the_file_once_the_store_breaks() {
    let old = KEEP_ACCEPTED + Duration::from_secs(1);
    let young = KEEP_ACCEPTED - Duration::from_secs(1);
    for (age, blocked) in [
        (Duration::ZERO, false),
        (Duration::ZERO, true),
        (young, false),
        (old, false),
    ] {
        let case = format!("{age:?} blocked={blocked}");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("holon.unsaved-text.jsonl");
        if blocked {
            std::fs::create_dir(&file).unwrap();
        }
        let broken = Arc::new(AtomicBool::new(false));
        let asked = broken.clone();
        let store = Arc::new(Mutex::new(Store::default()));
        let engine = build_engine_with(&store, |parts| {
            parts.config_dir = dir.path().to_path_buf();
            parts.store_broken =
                Arc::new(move || std::future::ready(asked.load(Ordering::SeqCst)).boxed());
        });
        let notices: Arc<Mutex<Vec<String>>> = Arc::default();
        let shown = notices.clone();
        engine
            .ui_state()
            .set_op_failure_sink(Arc::new(move |text| shown.lock().unwrap().push(text)));
        let editor = editor(0);
        for (text, answer) in [
            ("older text", Answer::Accept),
            ("accepted text", Answer::Accept),
            ("refused text", Answer::Refuse),
        ] {
            if answer == Answer::Refuse {
                tokio::time::sleep(age).await;
                assert!(!file.is_file(), "{case}: the store is not broken");
                broken.store(true, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(1)).await;
                let about: Vec<String> = notices.lock().unwrap().clone();
                assert_eq!(about.len(), usize::from(age != old), "{case}: {about:?}");
                for notice in about {
                    assert!(
                        notice.contains("accepted text")
                            && notice.contains("the last minutes")
                            && notice.contains(&file.display().to_string())
                            && notice.contains("Copy this text") == blocked,
                        "{case}: {notice}"
                    );
                }
            }
            dispatch_text_change(&mut editor.lock().unwrap(), engine.as_ref(), text).unwrap();
            idle().await;
            let (_, waiting) = store.lock().unwrap().waiting.remove(0);
            assert!(waiting.send(answer).is_ok(), "{case}: the store was asked");
            idle().await;
        }
        if blocked {
            std::fs::remove_dir(&file).unwrap();
            dispatch_text_change(&mut editor.lock().unwrap(), engine.as_ref(), "last text")
                .unwrap();
            idle().await;
            let (_, waiting) = store.lock().unwrap().waiting.remove(0);
            assert!(waiting.send(Answer::Refuse).is_ok(), "{case}");
            idle().await;
        }
        let kept: Vec<String> = std::fs::read_to_string(&file)
            .unwrap()
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_str::<UnsavedText>(line).unwrap().value)
            .collect();
        let expected: &[&str] = match (age == old, blocked) {
            (true, _) => &["refused text"],
            (false, false) => &["accepted text", "refused text"],
            (false, true) => &["accepted text", "refused text", "last text"],
        };
        assert_eq!(kept, expected, "{case}");
    }
}
