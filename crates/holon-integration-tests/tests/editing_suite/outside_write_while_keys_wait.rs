//! A writer outside the session (an agent tool, a rule) writes a block's whole
//! text while the first typed key is on its way to the store. The outside text
//! stays, and each letter that the person types after the first key. Without
//! Loro that is a known red: each write brings its whole text, so only
//! one of the two texts stays.
//!
//! Every order of a few keys around the one outside write is checked, for both
//! stores and for a plain block and a task. The set is small enough to list,
//! so no case is drawn.
//!
//! @pbt kind harness
//! @pbt covers outside-write-while-keys-wait — whose letters the store holds
//! after an outside write between typed keys

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::OpOrigin;
use holon_api::Value;
use holon_core::WriteAuthorityReads;
use holon_frontend::editor_view_model::EditorViewModel;
use holon_frontend::editor_view_model::dispatch_text_change;
use holon_frontend::reactive::ReactiveEngine;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;
use holon_org_format::TaskKeywordVocabulary;

const PAGE: &str = "#+TITLE: Typing\n#+ID: typing-page\n";
const START: &str = "alfa";
/// What the outside writer makes of [`START`].
const OUTSIDE: &str = "alfa outside";
const LETTERS: [char; 5] = ['1', '2', '3', '4', '5'];
const LIMIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy)]
struct Case {
    task: bool,
    /// Keys before the outside write. The first of them is on its way.
    before: usize,
    after: usize,
}

fn cases() -> impl Iterator<Item = Case> {
    [false, true].into_iter().flat_map(|task| {
        (1..=3).flat_map(move |before| {
            (0..=2).map(move |after| Case {
                task,
                before,
                after,
            })
        })
    })
}

async fn until(what: &str, mut holds: impl FnMut() -> bool) {
    let started = tokio::time::Instant::now();
    while !holds() {
        assert!(started.elapsed() < LIMIT, "{what} not within {LIMIT:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The stored text after the case, without the keyword of a task.
async fn run(
    env: &TestEnvironment,
    reactive: &ReactiveEngine,
    authority: &dyn WriteAuthorityReads,
    n: usize,
    case: Case,
) -> String {
    let id = format!("block:typing-{n}");
    env.create_block(&id, "block:typing-page", START)
        .await
        .expect("create the block");
    let set_field = |field: &str, value: &str| {
        let params = [("id", id.as_str()), ("field", field), ("value", value)]
            .into_iter()
            .map(|(k, v)| (Arc::from(k), Value::String(v.to_string())))
            .collect();
        let agent = OpOrigin::Agent {
            session_id: "session".into(),
            tool_call_id: "call".into(),
        };
        env.engine()
            .execute_operation(&EntityName::new("block"), "set_field", params, agent)
    };
    if case.task {
        set_field("task_state", "TODO")
            .await
            .expect("make it a task");
    }

    let context = HashMap::from([("id".to_string(), Value::String(id.clone()))]);
    let mut editor = EditorViewModel::new(
        Vec::new(),
        Vec::new(),
        context,
        "content".into(),
        String::new(),
    );
    editor.set_task_vocabulary(TaskKeywordVocabulary::default());
    let seed = editor.project_authority(START, &[], case.task.then_some("TODO"));
    editor.set_buffer_from_authority(&seed, 0);
    let mut shown = seed.text;
    let mut keys = LETTERS.iter();
    let mut press = |times: usize| {
        for letter in keys.by_ref().take(times) {
            shown.push(*letter);
            dispatch_text_change(&mut editor, reactive, &shown)
                .expect("the editor takes the key")
                .expect("a key sends a write");
        }
    };

    let hold = env.engine().dispatch_hold();
    hold.hold_next("block", "set_field");
    // A keystroke in a task passes no hold point on its way, so a write to
    // another field of the block holds the block in its place.
    let holder = tokio::spawn(set_field("note", "held"));
    until("the block held", || hold.parked() == 1).await;
    press(case.before);
    let outside = tokio::spawn(set_field("content", OUTSIDE));
    press(case.after);
    hold.release(1, LIMIT).await.expect("release the block");
    holder
        .await
        .expect("the holding write runs")
        .expect("the holding write lands");
    outside
        .await
        .expect("the outside write runs")
        .expect("the outside write lands");
    let journal = reactive.ui_state().dispatch_journal();
    until("every key answered", || {
        journal.pending().is_empty() && journal.open_chains() == 0
    })
    .await;

    authority
        // ALLOW(entity_uri_from_raw): test-fixture literal
        .block(&EntityUri::from_raw(&id))
        .await
        .expect("read the block")
        .expect("the block is stored")
        .content
}

fn check(loro: bool) {
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    runtime.clone().block_on(async move {
        let builder = TestEnvironmentBuilder::new().with_org_file("Typing.org", PAGE);
        let builder = if loro {
            builder
        } else {
            builder.without_loro()
        };
        let env = builder.build(runtime).await.expect("boot the vault");
        env.settle().await;
        let authority = env
            .injector()
            .expect("a running app")
            .resolve::<dyn WriteAuthorityReads>();
        let reactive = env.reactive_engine.get().expect("a running user interface");
        let mut lost = Vec::new();
        for (n, case) in cases().enumerate() {
            let stored = run(&env, reactive, authority.as_ref(), n, case).await;
            let kept = |c: &char| stored.matches(*c).count() == 1;
            let typed = &LETTERS[..case.before + case.after];
            let outside = stored.contains("outside");
            // The outside writer saw no typed letter, so its whole text can
            // take away the one that the store held then.
            let holds =
                outside && typed[1..].iter().all(kept) && stored.matches(LETTERS[0]).count() <= 1;
            if !holds {
                lost.push(format!("{case:?}: {stored:?}"));
            }
        }
        assert!(
            lost.is_empty(),
            "loro={loro}, lost or doubled in {} of {} cases:\n{}",
            lost.len(),
            cases().count(),
            lost.join("\n")
        );
    });
}

#[test]
fn an_outside_write_between_typed_keys_stays_without_loro() {
    check(false);
}

#[test]
fn an_outside_write_between_typed_keys_stays_with_loro() {
    check(true);
}
