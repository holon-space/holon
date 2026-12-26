//! **Every fire-and-forget dispatch is visible while in flight and loud when
//! it fails.**
//!
//! The keystone drains the dispatch journal before it reads the store, so an
//! un-journaled spawn races the oracle, and a chain failure that skips the
//! op-failure surface reads as success to the user.
//!
//! @pbt kind harness
//! @pbt covers dispatch-journal — rule spawns and intent chains

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use holon::testing::person_undo_page;
use holon::testing::person_undo_page::Kind;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::Value;
use holon_frontend::dispatch_journal::DispatchOutcome;
use holon_frontend::editor_view_model::EditorKey;
use holon_frontend::editor_view_model::StructuralCaret;
use holon_frontend::editor_view_model::structural_block_action;
use holon_frontend::operations::OperationIntent;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveEngine;
use holon_frontend::reactive::dispatch_intent_chain;
use holon_integration_tests::TestEnvironment;

use crate::editing_suite::undo_takes_back_own_step::page;

fn runtime() -> Arc<tokio::runtime::Runtime> {
    Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap(),
    )
}

async fn running_engine(
    rt: Arc<tokio::runtime::Runtime>,
) -> (TestEnvironment, Arc<ReactiveEngine>) {
    let env = TestEnvironment::new_running(rt)
        .await
        .expect("start a running Turso environment");
    let engine = env
        .reactive_engine
        .get()
        .expect("start_app must resolve a ReactiveEngine")
        .clone();
    (env, engine)
}

#[test]
fn a_dangling_link_follow_is_journaled_before_it_runs() {
    let rt = runtime();
    rt.clone().block_on(async move {
        let (_env, engine) = running_engine(rt.clone()).await;
        let journal = engine.ui_state().dispatch_journal();
        let mark = journal.mark();

        let services: &dyn BuilderServices = engine.as_ref();
        services.follow_dangling_link("Journal Probe Page".to_string(), "main".to_string());

        let recorded = journal
            .since(mark)
            .expect("mark is inside the retained window");
        assert!(
            recorded
                .iter()
                .any(|d| d.entity_name == "block" && d.op_name == "create_page_from_link"),
            "follow_dangling_link returned with nothing in the dispatch journal: a drain that \
             reads the journal now sees no work in flight while the create runs. Journal: \
             {recorded:?}"
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let entry = journal
                .since(mark)
                .unwrap()
                .into_iter()
                .find(|d| d.op_name == "create_page_from_link")
                .unwrap();
            match entry.outcome {
                DispatchOutcome::Succeeded => break,
                DispatchOutcome::Failed(e) => panic!("create_page_from_link failed: {e}"),
                DispatchOutcome::Pending => {
                    assert!(
                        Instant::now() < deadline,
                        "create_page_from_link never settled"
                    );
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
    });
}

#[test]
fn a_failed_chain_intent_reaches_the_op_failure_surface() {
    let rt = runtime();
    rt.clone().block_on(async move {
        let (_env, engine) = running_engine(rt.clone()).await;
        let messages: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink_messages = messages.clone();
        engine
            .ui_state()
            .set_op_failure_sink(Arc::new(move |m| sink_messages.lock().unwrap().push(m)));
        let errors_before = engine.session().error_tracker().errors();
        let journal = engine.ui_state().dispatch_journal();

        let services: Arc<dyn BuilderServices> = engine.clone();
        dispatch_intent_chain(
            &services,
            vec![OperationIntent::new(
                EntityName::new("block"),
                "join_block".to_string(),
                [(
                    "id".to_string(),
                    Value::String("block:no-such-block-for-join".to_string()),
                )]
                .into_iter()
                .collect(),
            )],
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        while journal.open_chains() > 0 {
            assert!(Instant::now() < deadline, "the chain never finished");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        assert_eq!(
            messages.lock().unwrap().len(),
            1,
            "the op-failure sink did not receive the failed chain intent"
        );
        assert_eq!(
            engine.session().error_tracker().errors(),
            errors_before + 1,
            "the error tracker did not count the failed chain intent"
        );
    });
}

/// Not a drawn test: the message depends on the kind of the refusing line
/// only, and the fixed cases have each kind above and below a line of text.
#[test]
fn a_refused_backspace_tells_the_person_why() {
    let rt = runtime();
    rt.clone().block_on(async move {
        let (env, engine) = running_engine(rt.clone()).await;
        let messages: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink_messages = messages.clone();
        engine
            .ui_state()
            .set_op_failure_sink(Arc::new(move |m| sink_messages.lock().unwrap().push(m)));
        let journal = engine.ui_state().dispatch_journal();
        let services: Arc<dyn BuilderServices> = engine.clone();
        let read = async |root: &EntityUri| page(&env, root).await;

        for (number, case) in person_undo_page::examples(Kind::RefusedJoin)
            .iter()
            .enumerate()
        {
            let root = EntityUri::block(&format!("notice{number}"));
            let lines = &case.lines;
            let before =
                person_undo_page::write_page(env.engine(), "block:journals", &root, lines, &read)
                    .await;
            let errors_before = engine.session().error_tracker().errors();
            let backspace = structural_block_action(
                EditorKey::Backspace,
                before[0][2].id.as_str(),
                StructuralCaret::on_plain_text(0),
            )
            .expect("Backspace at the start of a line is a join");
            dispatch_intent_chain(&services, vec![backspace]);

            let deadline = Instant::now() + Duration::from_secs(10);
            while journal.open_chains() > 0 {
                assert!(Instant::now() < deadline, "the join never finished");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            let shown = std::mem::take(&mut *messages.lock().unwrap());
            let (kind, _) = case.name.rsplit_once(' ').expect("a kind and a place");
            assert!(
                matches!(&shown[..], [message] if message.ends_with(&format!(" is {kind}"))),
                "{}: the person reads {shown:?}",
                case.name
            );
            assert_eq!(
                engine.session().error_tracker().errors(),
                errors_before,
                "{}: a refusal is no error of the app",
                case.name
            );
        }
    });
}
