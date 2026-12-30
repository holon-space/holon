//! The editor sends each typed text as a write and waits for its answer.
//! Once the last write of a typing pause has its answer, a read of the line
//! from the store gives the text of that last write, on both stores, with no
//! settle between the answer and the read.

use std::collections::HashMap;

use holon_api::EntityUri;
use holon_api::Value;
use holon_frontend::editor_source::vocabulary_for_block;
use holon_frontend::editor_view_model::EditorViewModel;
use holon_frontend::reactive::BuilderServices;
use holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID;
use holon_integration_tests::pbt::window_slice::seed::graft_displayed_text_tree;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;

use crate::pbt_harness::window::boot;

const START: &str = "start";
const KEYWORD: &str = "TODO ";

#[derive(Clone, Debug)]
enum Key {
    Letter(char),
    Backspace,
    /// The task keyword typed before the text, or taken away.
    Keyword,
}

/// The keys of one typing pause: each key is a write of its own.
type Pause = Vec<Key>;

fn arb_pauses() -> impl Strategy<Value = Vec<Pause>> {
    let key = prop_oneof![
        6 => prop::sample::select(vec!['a', 'b', 'c']).prop_map(Key::Letter),
        1 => Just(Key::Backspace),
        1 => Just(Key::Keyword),
    ];
    prop::collection::vec(prop::collection::vec(key, 1..8), 1..6)
}

fn fixed_pauses() -> Vec<Vec<Pause>> {
    use Key::*;
    vec![
        vec![vec![Letter('a')]],
        vec![vec![Letter('a'), Letter('b'), Backspace]],
        vec![vec![Keyword, Letter('a')], vec![Keyword]],
        vec![
            vec![Letter('a')],
            vec![Letter('b'), Letter('c')],
            vec![Backspace],
        ],
    ]
}

fn typed(text: &str, key: &Key) -> String {
    match key {
        Key::Letter(c) => format!("{text}{c}"),
        Key::Backspace if text.len() > 1 => text[..text.len() - 1].to_string(),
        Key::Backspace => format!("{text}a"),
        Key::Keyword => match text.strip_prefix(KEYWORD) {
            Some(rest) => rest.to_string(),
            None => format!("{KEYWORD}{text}"),
        },
    }
}

fn run(title: &'static str, loro: bool) {
    let booted = boot(title, loro);
    let (runtime, env) = (booted.runtime.clone(), &booted.env);
    let engine = env.reactive_engine.get().expect("reactive engine").clone();
    runtime
        .block_on(graft_displayed_text_tree(&env))
        .expect("graft the main-panel tree");
    let query = engine.query_engine().expect("a session with SQL");
    let next = std::cell::Cell::new(0u32);
    let reads = std::cell::Cell::new(0u32);
    let check = |pauses: &Vec<Pause>| -> Result<(), TestCaseError> {
        next.set(next.get() + 1);
        let id = EntityUri::block(&format!("read-after-answer-{}", next.get()));
        runtime
            .block_on(env.create_block(id.as_str(), GRAFT_PAGE_ID, START))
            .map_err(|e| TestCaseError::fail(format!("create {id}: {e:#}")))?;
        let mut vm = EditorViewModel::new(
            Vec::new(),
            Vec::new(),
            HashMap::from([("id".to_string(), Value::String(id.to_string()))]),
            "content".into(),
            String::new(),
        );
        let vocabulary = runtime
            .block_on(vocabulary_for_block(engine.as_ref(), &id))
            .expect("read the task keywords")
            .expect("a session with SQL");
        vm.set_task_vocabulary(vocabulary);
        let seed = vm.project_authority(START, &[], None);
        vm.set_buffer_from_authority(&seed, 0);
        let mut text = START.to_string();
        for (p, pause) in pauses.iter().enumerate() {
            let mut answers = Vec::new();
            for key in pause {
                text = typed(&text, key);
                let intent = vm
                    .apply_local_edit(&text)
                    .expect("the editor takes the key")
                    .expect("a key sends a write");
                answers.push(engine.dispatch_intent_awaitable(intent));
            }
            for answer in runtime.block_on(futures::future::join_all(answers)) {
                answer.map_err(|e| TestCaseError::fail(format!("a write is refused: {e:#}")))?;
            }
            let read = runtime
                .block_on(query.block_editor_source_of_authority(&id))
                .map_err(|e| TestCaseError::fail(format!("read {id}: {e:#}")))?
                .ok_or_else(|| TestCaseError::fail(format!("{id} is not in the store")))?;
            reads.set(reads.get() + 1);
            let shown = vm
                .project_authority(
                    read.content.as_deref().unwrap_or_default(),
                    &read.marks,
                    read.task_state.as_deref(),
                )
                .text;
            prop_assert_eq!(
                &shown,
                &text,
                "pause {}: the read after the last answer is not the last write (store {:?}, \
                 task {:?})",
                p,
                read.content,
                read.task_state
            );
        }
        Ok(())
    };
    let part = if loro { "with Loro" } else { "without Loro" };
    let mut reds = Vec::new();
    for (i, example) in fixed_pauses().iter().enumerate() {
        if let Err(e) = check(example) {
            eprintln!("[red] {part}: static example {i} {example:?}: {e}");
            reds.push(format!("static example {i}: {e}"));
        }
    }
    let mut runner = TestRunner::new(Config {
        cases: 128,
        failure_persistence: None,
        ..Config::default()
    });
    if let Err(e) = runner.run(&arb_pauses(), |p| check(&p)) {
        eprintln!("[red] {part}: drawn: {e}");
        reds.push(format!("drawn: {e}"));
    }
    eprintln!("[reads] {part}: {} reads after a last answer", reads.get());
    assert!(reads.get() > 0, "vacuity: {part}: no read");
    booted.shutdown();
    assert!(reds.is_empty(), "{part}: {}", reds.join("\n"));
}

#[test]
fn a_read_after_the_last_answer_sees_the_last_write_with_loro() {
    run("Holon-Read-After-Answer-Loro", true);
}

#[test]
fn a_read_after_the_last_answer_sees_the_last_write_without_loro() {
    run("Holon-Read-After-Answer-Sql", false);
}
/// Pieces of a line whose stored form differs from the typed one: marks,
/// blanks at the end, line breaks and the task keyword.
fn arb_line() -> impl Strategy<Value = String> {
    let piece = prop::sample::select(vec!["ab", " ", "\n", "*b*", "/i/", "[[start]]", "c  "]);
    (any::<bool>(), prop::collection::vec(piece, 1..6)).prop_map(|(task, pieces)| {
        let text: String = pieces.concat();
        if task {
            format!("{KEYWORD}{text}")
        } else {
            text
        }
    })
}

/// At rest, the line read from the Loro document is the line its row brings:
/// a row after the read must look like the editor's own text.
#[test]
fn the_document_gives_the_line_in_the_form_of_its_row() {
    let booted = boot("Holon-Read-Form-Loro", true);
    let (runtime, env) = (booted.runtime.clone(), &booted.env);
    let engine = env.reactive_engine.get().expect("reactive engine").clone();
    runtime
        .block_on(graft_displayed_text_tree(&env))
        .expect("graft the main-panel tree");
    let query = engine.query_engine().expect("a session with SQL");
    let next = std::cell::Cell::new(0u32);
    let compared = std::cell::Cell::new(0u32);
    let mut runner = TestRunner::new(Config {
        cases: 64,
        failure_persistence: None,
        ..Config::default()
    });
    let result = runner.run(&arb_line(), |line| {
        next.set(next.get() + 1);
        let id = EntityUri::block(&format!("read-form-{}", next.get()));
        runtime
            .block_on(env.create_block(id.as_str(), GRAFT_PAGE_ID, START))
            .map_err(|e| TestCaseError::fail(format!("create {id}: {e:#}")))?;
        let mut vm = EditorViewModel::new(
            Vec::new(),
            Vec::new(),
            HashMap::from([("id".to_string(), Value::String(id.to_string()))]),
            "content".into(),
            String::new(),
        );
        let vocabulary = runtime
            .block_on(vocabulary_for_block(engine.as_ref(), &id))
            .expect("read the task keywords")
            .expect("a session with SQL");
        vm.set_task_vocabulary(vocabulary);
        let seed = vm.project_authority(START, &[], None);
        vm.set_buffer_from_authority(&seed, 0);
        let intent = vm
            .apply_local_edit(&line)
            .expect("the editor takes the line")
            .expect("a changed line sends a write");
        runtime
            .block_on(engine.dispatch_intent_awaitable(intent))
            .map_err(|e| TestCaseError::fail(format!("the write is refused: {e:#}")))?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let read = runtime
                .block_on(query.block_editor_source_of_authority(&id))
                .map_err(|e| TestCaseError::fail(format!("read {id}: {e:#}")))?
                .expect("the line is in the document");
            let mut row = runtime
                .block_on(query.block_editor_source_by_id(&id))
                .map_err(|e| TestCaseError::fail(format!("row {id}: {e:#}")))?
                .expect("the line has a row");
            row.write_seq = None;
            if read == row {
                compared.set(compared.get() + 1);
                return Ok(());
            }
            prop_assert!(
                std::time::Instant::now() < deadline,
                "typed {:?}: the document gives {:?}, the row at rest {:?}",
                line,
                read,
                row
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    });
    eprintln!("[form] {} lines compared", compared.get());
    booted.shutdown();
    if let Err(e) = result {
        panic!("{e}");
    }
    assert!(compared.get() > 0, "vacuity: no line compared");
}
