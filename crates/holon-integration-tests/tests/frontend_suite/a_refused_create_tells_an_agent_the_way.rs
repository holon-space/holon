//! An agent that creates a line below nothing gets words that it can follow:
//! each way they name works through the same tool. Fixed cases, because the
//! words name exactly these two ways.

use std::sync::Arc;

use holon_core::traits::WriteAuthorityReads;
use holon_integration_tests::TestEnvironment;
use holon_loro::LoroBlockOperations;
use serde_json::json;

use super::integration_connect_stall_blocks_boot::call_mcp_tool;

#[test]
fn a_create_below_nothing_works_in_each_way_that_its_refusal_names() {
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    runtime.clone().block_on(async {
        let app = TestEnvironment::new(runtime.clone()).expect("environment");
        app.start_app(true).await.expect("start_app");
        let create = async |way: serde_json::Value| {
            let mut params = json!({ "id": "block:new", "content": "new" });
            let way = way.as_object().expect("params").clone();
            params.as_object_mut().expect("params").extend(way);
            let call = json!({ "entity_name": "block", "operation": "create", "params": params });
            call_mcp_tool(&app, "execute_operation", call).await
        };
        let store = app.loro_doc_store().expect("a Loro session").clone();
        let blocks = LoroBlockOperations::new(store, Arc::new(holon_api::SystemClock));
        let id = holon_api::EntityUri::parse("block:new").expect("an id");
        let stored = async || {
            let block = blocks.block(&id).await.expect("read the block");
            block.map(|block| (block.parent_id.to_string(), block.is_page()))
        };

        for no_parent in [json!({}), json!({ "parent_id": "sentinel:no_parent" })] {
            let refusal = create(no_parent).await.expect_err("no file would hold it");
            let words = "would stand below nothing, where no file holds it: give a parent in \
                         `parent_id`, or put the page mark into this same create (`tags`: \
                         [\"Page\"]).";
            assert!(refusal.to_string().contains(words), "{refusal}");
            assert_eq!(stored().await, None);
        }

        for (way, place) in [
            (
                json!({ "parent_id": "block:journals" }),
                ("block:journals", false),
            ),
            (json!({ "tags": ["Page"] }), ("sentinel:no_parent", true)),
            (
                json!({ "parent_id": null, "tags": ["Page"] }),
                ("sentinel:no_parent", true),
            ),
        ] {
            create(way).await.expect("a way that the refusal names");
            assert_eq!(stored().await, Some((place.0.to_string(), place.1)));
            let delete = json!({
                "entity_name": "block", "operation": "delete", "params": { "id": "block:new" }
            });
            call_mcp_tool(&app, "execute_operation", delete)
                .await
                .expect("delete");
        }
    });
}
