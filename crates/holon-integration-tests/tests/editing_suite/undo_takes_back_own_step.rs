//! The person's undo over the Loro block store: `holon::testing::person_undo`.
//!
//! The block is read from the Loro document, so no step waits for the SQL
//! projection that the undo's own check reads.

use std::sync::Arc;

use holon::testing::person_undo::*;
use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::Value;
use holon_api::repository::CoreOperations;
use holon_integration_tests::test_environment::TestEnvironment;
use holon_loro::DocScope;
use holon_loro::loro_backend::LoroBackend;
use proptest::prelude::*;

async fn stored(app: &TestEnvironment) -> Doc {
    let store = app.loro_doc_store().expect("a Loro session");
    let doc = store
        .read()
        .await
        .get_doc(DocScope::Global)
        .await
        .expect("global doc");
    let block = LoroBackend::from_document(doc, Arc::new(holon_api::SystemClock))
        .get_block(BLOCK)
        .await
        .expect("the block stands in the Loro document");
    Doc {
        state: block.get_property_str("task_state"),
        content: Some(block.content),
    }
}

fn run(steps: &[Step]) -> Result<(), TestCaseError> {
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    runtime.clone().block_on(async {
        let app = TestEnvironment::new(runtime.clone()).expect("environment");
        app.start_app(true).await.expect("start_app");
        let params = [
            ("id", BLOCK),
            ("parent_id", "block:journals"),
            ("content", FIRST_TEXT),
        ]
        .map(|(key, value)| (key.into(), Value::String(value.into())));
        app.engine()
            .execute_operation(
                &EntityName::new("block"),
                "create",
                params.into(),
                OpOrigin::Sync,
            )
            .await
            .expect("create the block");
        undo_takes_back_own_steps(app.engine(), async || stored(&app).await, steps).await
    })
}

#[test]
fn one_undo_takes_back_the_last_step_of_the_person_with_loro() {
    let red: Vec<String> = examples()
        .iter()
        .filter_map(|(name, steps)| Some(format!("{name}: {}", run(steps).err()?)))
        .collect();
    assert!(red.is_empty(), "{}", red.join("\n"));
    let config = ProptestConfig {
        cases: 8,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    proptest!(config, |(steps in steps())| {
        run(&steps)?;
    });
}
