//! Every block operation, run, undone and redone on blocks whose parent is the
//! ROOT. Their inverses name that parent, and the root is the stored sentinel,
//! so each position an inverse writes it into must declare that it admits the
//! root — the operation boundary refuses it everywhere else.

use std::collections::BTreeSet;
use std::sync::Arc;

use holon::api::backend_engine::BackendEngine;
use holon::core::queryable_cache::QueryableCache;
use holon::core::sql_block_operations::SqlBlockOperations;
use holon::core::sql_operation_provider::SqlOperationProvider;
use holon::di::test_helpers::create_test_engine_with_providers;
use holon::storage::BLOCK_WRITE_TABLE;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::OpOrigin;
use holon_api::PAGE_TAG;
use holon_api::UndoOutcome;
use holon_api::Value;
use holon_api::block::Block;
use holon_core::OperationProvider;
use holon_core::line_value;
use holon_core::rich_content_value;
use holon_core::storage::types::StorageEntity;
use holon_turso::schema_module::SchemaModule;
use holon_turso::schema_modules::BlockSchemaModule;

const ROOT: &str = "sentinel:no_parent";
const PAGES: [&str; 2] = ["block:p", "block:r"];

/// The SqlOnly block wiring: the CRUD authority plus the structural provider.
async fn block_engine() -> Arc<BackendEngine> {
    create_test_engine_with_providers(":memory:".into(), |module| {
        module
            .with_operation_provider_factory(|backend| {
                let db_handle =
                    tokio::task::block_in_place(|| backend.blocking_read().handle().clone());
                Arc::new(SqlOperationProvider::with_edge_fields(
                    db_handle,
                    BLOCK_WRITE_TABLE.to_string(),
                    "block".to_string(),
                    "block".to_string(),
                    BlockSchemaModule.edge_fields(),
                    std::sync::Arc::new(holon_api::SystemClock),
                )) as Arc<dyn OperationProvider>
            })
            .with_operation_provider_factory(|backend| {
                let db_handle =
                    tokio::task::block_in_place(|| backend.blocking_read().handle().clone());
                let sql_ops = Arc::new(SqlOperationProvider::with_edge_fields(
                    db_handle.clone(),
                    BLOCK_WRITE_TABLE.to_string(),
                    "block".to_string(),
                    "block".to_string(),
                    BlockSchemaModule.edge_fields(),
                    std::sync::Arc::new(holon_api::SystemClock),
                ));
                let mut block_raw_type_def = Block::type_definition();
                block_raw_type_def.name = BLOCK_WRITE_TABLE.to_string();
                let cache = tokio::task::block_in_place(|| {
                    // ALLOW(block_on): sync provider-factory closure on a
                    // multi_thread runtime.
                    tokio::runtime::Handle::current()
                        .block_on(QueryableCache::<Block>::new(db_handle, block_raw_type_def))
                })
                .expect("block_raw cache");
                Arc::new(SqlBlockOperations::new(sql_ops, Arc::new(cache)))
                    as Arc<dyn OperationProvider>
            })
    })
    .await
    .expect("test engine with the SqlOnly block providers")
}

fn params(pairs: &[(&str, Value)]) -> StorageEntity {
    pairs
        .iter()
        .map(|(k, v)| ((*k).into(), v.clone()))
        .collect()
}

fn id(value: &str) -> Value {
    Value::String(value.to_string())
}

/// Three top-level lines `a`, `b`, `c` and the page `p` in that order, the line
/// `d` under `c`, and the page `r` under `p`.
async fn seed(engine: &BackendEngine) {
    let mut after: Option<&str> = None;
    for (block, parent) in [
        ("block:a", ROOT),
        ("block:b", ROOT),
        ("block:c", ROOT),
        ("block:d", "block:c"),
        ("block:p", ROOT),
        ("block:r", "block:p"),
    ] {
        let mut fields = params(&[
            ("id", id(block)),
            ("parent_id", id(parent)),
            ("content", id(&block[6..].repeat(2))),
        ]);
        if PAGES.contains(&block) {
            fields.insert("tags".into(), Value::Array(vec![PAGE_TAG.into()]));
        }
        if parent == ROOT
            && let Some(prev) = after
        {
            fields.insert("after_block_id".into(), id(prev));
        }
        engine
            .execute_operation(&EntityName::new("block"), "create", fields, OpOrigin::Sync)
            .await
            .unwrap_or_else(|e| panic!("seed {block}: {e:#}"));
        if parent == ROOT {
            after = Some(block);
        }
    }
}

/// What an operation on a top-level block does.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Expect {
    /// Runs, undoes and redoes.
    RoundTrip,
    /// Runs, and declares that nothing undoes it.
    Irreversible,
    /// Refuses the top-level subject in its own words.
    Refused(&'static str),
}

/// The top-level blocks in their order.
async fn top_level(engine: &BackendEngine) -> Vec<String> {
    let sql = format!(
        "SELECT id FROM {BLOCK_WRITE_TABLE} WHERE parent_id = '{ROOT}' AND id <> '{ROOT}' \
         ORDER BY sort_key"
    );
    let rows = engine.db_handle().query(&sql, Default::default()).await;
    rows.expect("read the top level")
        .iter()
        .map(|row| row["id"].as_string_owned().expect("an id"))
        .collect()
}

/// What `op` did on a fresh seeded engine. A move to the top level must put its
/// block there, directly after the anchor it names.
async fn observe(op: &str, pairs: &[(&str, Value)]) -> Result<Expect, String> {
    let engine = block_engine().await;
    seed(&engine).await;
    if let Err(e) = engine
        .execute_operation(&EntityName::new("block"), op, params(pairs), OpOrigin::User)
        .await
    {
        return Err(format!("{e:#}"));
    }
    let named = params(pairs);
    if named.get("parent_id") == Some(&id(ROOT)) {
        let now = top_level(&engine).await;
        let place = |block: &Value| now.iter().position(|stored| id(stored) == *block);
        let at = place(&named["id"]);
        let after = named
            .get("after_block_id")
            .map(|anchor| place(anchor).map(|at| at + 1));
        if at.is_none() || after.is_some_and(|after| after != at) {
            return Err(format!("the top level after the move: {now:?}"));
        }
    }
    match engine.undo().await {
        Ok(UndoOutcome::Applied) => {}
        Ok(UndoOutcome::Empty) => return Ok(Expect::Irreversible),
        other => return Err(format!("undo: {other:?}")),
    }
    match engine.redo().await {
        Ok(UndoOutcome::Applied) => Ok(Expect::RoundTrip),
        other => Err(format!("redo: {other:?}")),
    }
}

/// One case: the operation's name, the params it takes, and what it must do.
type Case = (&'static str, Vec<(&'static str, Value)>, Expect);

/// Both moves of each line and each page to each place at the top level. Fixed
/// cases, because these are all of them.
fn moves_to_the_top_level() -> Vec<Case> {
    let line = Expect::Refused("would stand below nothing");
    let page_by_move_block = Expect::Refused("pages under non-pages are prohibited");
    let mut cases = Vec::new();
    for block in ["block:b", "block:d", "block:p", "block:r"] {
        for after in [None, Some("block:a"), Some("block:c")] {
            for (op, page) in [
                ("move_block", page_by_move_block),
                ("move_to_position", Expect::Irreversible),
            ] {
                let mut pairs = vec![("id", id(block)), ("parent_id", id(ROOT))];
                pairs.extend(after.map(|after| ("after_block_id", id(after))));
                let expected = if PAGES.contains(&block) { page } else { line };
                cases.push((op, pairs, expected));
            }
        }
    }
    cases
}

#[tokio::test(flavor = "multi_thread")]
async fn every_block_operation_undoes_and_redoes_at_the_top_level() {
    let mut cases: Vec<Case> = vec![
        (
            "indent",
            vec![("id", id("block:b"))],
            Expect::Refused("Cannot indent root block"),
        ),
        (
            "outdent",
            vec![("id", id("block:d"))],
            Expect::Refused("parent is already at root level"),
        ),
        (
            "move_up",
            vec![("id", id("block:b"))],
            Expect::Refused("Cannot move root block"),
        ),
        (
            "move_down",
            vec![("id", id("block:b"))],
            Expect::Refused("Cannot move root block"),
        ),
        (
            "move_block",
            vec![("id", id("block:b")), ("parent_id", id("block:c"))],
            Expect::RoundTrip,
        ),
        (
            "split_block",
            vec![("id", id("block:b")), ("position", Value::Integer(1))],
            Expect::RoundTrip,
        ),
        (
            "join_block",
            vec![("id", id("block:b")), ("position", Value::Integer(0))],
            Expect::Refused("no previous sibling and no parent"),
        ),
        // What the undo of a top-level join dispatches.
        (
            "restore_split",
            vec![
                ("target_id", id("block:a")),
                ("target_text", rich_content_value("aa", &[])),
                ("block_id", id("block:x")),
                (
                    "line",
                    line_value(&Block::new_text(
                        EntityUri::parse("block:x").expect("a block id"),
                        EntityUri::parse(ROOT).expect("the root"),
                        "xx",
                    )),
                ),
                ("block_parent", id(ROOT)),
                ("after_id", id("block:a")),
            ],
            Expect::RoundTrip,
        ),
        (
            "restore_join",
            vec![
                ("target_id", id("block:a")),
                ("target_text", rich_content_value("aabb", &[])),
                ("deleted_id", id("block:b")),
            ],
            Expect::RoundTrip,
        ),
        (
            "delete_subtree",
            vec![("id", id("block:c"))],
            Expect::Irreversible,
        ),
        (
            "delete_keep_children",
            vec![("id", id("block:c"))],
            Expect::Refused("Cannot delete_keep_children on a root block"),
        ),
        (
            "embed_entity",
            vec![("id", id("block:b")), ("target_uri", id("block:a"))],
            Expect::RoundTrip,
        ),
    ];
    cases.extend(moves_to_the_top_level());

    let covered: BTreeSet<&str> = cases.iter().map(|(op, _, _)| *op).collect();
    let declared: Vec<String> = holon_core::__operations_block_operations::block_operations(
        "block", "block", "block", "id",
    )
    .into_iter()
    .map(|descriptor| descriptor.name)
    .collect();
    let declared: BTreeSet<&str> = declared.iter().map(String::as_str).collect();
    assert_eq!(
        covered, declared,
        "every BlockOperations op needs a top-level case here"
    );

    let mut runs = tokio::task::JoinSet::new();
    for (op, pairs, expected) in cases {
        runs.spawn(async move {
            let observed = observe(op, &pairs).await;
            (op, pairs, expected, observed)
        });
    }
    let mut wrong = Vec::new();
    while let Some(joined) = runs.join_next().await {
        let (op, pairs, expected, observed) = joined.expect("case task panicked");
        let as_expected = match (&observed, expected) {
            (Ok(got), want) => got == &want,
            (Err(e), Expect::Refused(said)) => {
                e.contains(said) && !e.contains("operation boundary")
            }
            (Err(_), _) => false,
        };
        if !as_expected {
            wrong.push(format!(
                "{op} {pairs:?}: expected {expected:?}, got {observed:?}"
            ));
        }
    }
    wrong.sort();
    assert!(wrong.is_empty(), "at the top level:\n{}", wrong.join("\n"));
}
