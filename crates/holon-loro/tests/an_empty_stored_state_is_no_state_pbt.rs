//! Older versions, also on a paired device, stored the empty `task_state` for
//! no state. Both store entries read such a line as a line without a state, and
//! leave every other stored state as it is, also one that no ring declares. The
//! read writes nothing, so neither device writes the state of the other again.

use std::collections::HashMap;
use std::sync::Arc;

use holon_api::Block;
use holon_api::BlockContent;
use holon_api::BlockEdges;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::repository::CoreOperations;
use holon_loro::LoroDocument;
use holon_loro::loro_backend::LoroBackend;
use proptest::prelude::*;

const KEYS: [&str; 3] = ["task_state", "task_state_category", "Probe"];

fn stored() -> impl Strategy<Value = HashMap<String, Value>> {
    let text = |values: &'static [&'static str]| {
        proptest::option::of(proptest::sample::select(values).prop_map(Value::from))
    };
    (
        text(&["", "TODO", "DONE", "WAITING"]),
        text(&["active", "done"]),
        text(&["", "x"]),
    )
        .prop_map(|values| {
            let values = [values.0, values.1, values.2];
            (KEYS.into_iter().zip(values))
                .filter_map(|(key, value)| Some((key.to_string(), value?)))
                .collect()
        })
}

fn expected(stored: &HashMap<String, Value>) -> HashMap<String, Value> {
    let mut read = stored.clone();
    if stored.get("task_state") == Some(&Value::from("")) {
        read.remove("task_state");
        read.remove("task_state_category");
    }
    read
}

fn drawn_keys(block: &Block) -> HashMap<String, Value> {
    (block.properties.iter())
        .filter(|(key, _)| KEYS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// What a device of this version reads of a line that an older device wrote,
/// and the stored state of both devices after each took in the other.
async fn read_through_loro(stored: &HashMap<String, Value>) -> (Block, [Option<Value>; 2]) {
    let device = |name: &str, peer| {
        let doc = Arc::new(LoroDocument::new_with_peer_id(name.to_string(), Some(peer)).unwrap());
        let backend = LoroBackend::from_document(doc.clone(), Arc::new(holon_api::SystemClock));
        (doc, backend)
    };
    let (old_doc, old) = device("old", 3);
    old.create_block_with_properties(
        EntityUri::no_parent(),
        BlockContent::text("water"),
        Some(EntityUri::block("line")),
        stored,
        &BlockEdges::default(),
    )
    .await
    .expect("the older version's write");
    let (new_doc, new) = device("new", 4);
    let snapshot = |doc: &Arc<LoroDocument>| doc.export_snapshot().expect("a snapshot");
    new_doc.apply_update(&snapshot(&old_doc)).expect("take in");
    let read = new.get_block("block:line").await.expect("the line");
    old_doc
        .apply_update(&snapshot(&new_doc))
        .expect("take back");
    (read, [stored_state(&old).await, stored_state(&new).await])
}

async fn stored_state(backend: &LoroBackend) -> Option<Value> {
    (backend.stored_property("block:line", "task_state").await).expect("the stored state")
}

fn read_through_sql(stored: &HashMap<String, Value>) -> Block {
    let mut written = Block::new_text(EntityUri::block("line"), EntityUri::no_parent(), "water");
    written.properties = stored.clone();
    Block::try_from(written.to_storage_row()).expect("the row")
}

#[test]
fn a_stored_empty_state_reads_as_no_state_at_both_entries() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let config = ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    proptest!(config, |(stored in stored())| {
        let want = expected(&stored);
        let (loro, states) = runtime.block_on(read_through_loro(&stored));
        prop_assert_eq!(drawn_keys(&loro), want.clone(), "the Loro entry read {:?}", stored);
        let written = stored.get("task_state").cloned();
        prop_assert_eq!(states, [written.clone(), written], "a read wrote the state");
        let sql = read_through_sql(&stored);
        prop_assert_eq!(drawn_keys(&sql), want, "the SQL entry read {:?}", stored);
    });
}
