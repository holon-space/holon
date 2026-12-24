//! A block's text is stored in the form of the kind that the block has after
//! the update, whether the update names the kind or not, and whether the
//! block's write authority is the Loro document or the SQL table.
//!
//! @pbt kind harness
//! @pbt covers stored-form-by-kind — a text stored in the form of another
//!   kind than the one its block has after the update

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use holon::api::backend_engine::BackendEngine;
use holon::core::sql_operation_provider::SqlOperationProvider;
use holon::di::test_helpers::create_test_engine_with_providers;
use holon::storage::BLOCK_WRITE_TABLE;
use holon::storage::TursoSinkReader;
use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::StorageEntity;
use holon_api::Value;
use holon_api::content_canonical::canonicalize_stored_content;
use holon_core::DataSource;
use holon_core::OperationProvider;
use holon_loro::LoroBlockOperations;
use holon_loro::LoroDocumentStore;
use holon_loro::LoroProjection;
use holon_turso::schema_module::SchemaModule;
use holon_turso::schema_modules::BlockSchemaModule;
use loro::Frontiers;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;
use tokio::sync::RwLock;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    Loro,
    SqlOnly,
}

struct LoroSide {
    ops: Arc<LoroBlockOperations>,
    projection: LoroProjection,
    _dir: tempfile::TempDir,
}

struct Rig {
    engine: Arc<BackendEngine>,
    sql: Arc<SqlOperationProvider>,
    loro: Option<LoroSide>,
    blocks: AtomicUsize,
}

fn sql_provider(handle: holon::storage::turso::DbHandle) -> SqlOperationProvider {
    SqlOperationProvider::with_edge_fields(
        handle,
        BLOCK_WRITE_TABLE.to_string(),
        "block".to_string(),
        "block".to_string(),
        BlockSchemaModule.edge_fields(),
        Arc::new(holon_api::SystemClock),
    )
}

fn block() -> EntityName {
    EntityName::new("block")
}

fn params(pairs: &[(&str, &str)]) -> StorageEntity {
    pairs
        .iter()
        .map(|(k, v)| ((*k).into(), Value::String(v.to_string())))
        .collect()
}

impl Rig {
    async fn boot(mode: Mode) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(RwLock::new(LoroDocumentStore::new(
            dir.path().to_path_buf(),
        )));
        let ops = Arc::new(LoroBlockOperations::new(
            store.clone(),
            Arc::new(holon_api::SystemClock),
        ));
        let authority = ops.clone();
        let engine = create_test_engine_with_providers(":memory:".into(), move |module| {
            module.with_operation_provider_factory(move |backend| match mode {
                Mode::Loro => authority.clone() as Arc<dyn OperationProvider>,
                Mode::SqlOnly => Arc::new(sql_provider(tokio::task::block_in_place(|| {
                    backend.blocking_read().handle().clone()
                }))),
            })
        })
        .await
        .expect("engine");
        let sql = Arc::new(sql_provider(engine.db_handle().clone()));
        let loro = match mode {
            Mode::SqlOnly => None,
            Mode::Loro => {
                let (clock, views) =
                    holon_integration_tests::pbt::engine_views::start_views_engine();
                let projection = LoroProjection::new(
                    store,
                    Frontiers::default(),
                    sql.clone(),
                    Arc::new(TursoSinkReader::new(engine.db_handle().clone())),
                    dir.path().join("sidecar").join("sc.sync"),
                    holon_api::block_read_model::BlockReadModel::new(),
                    Arc::new(holon_conditions::ConditionBus::new()),
                    clock,
                    views,
                );
                projection
                    .install_doc_subscriptions()
                    .await
                    .expect("subscriptions");
                projection.arm();
                Some(LoroSide {
                    ops,
                    projection,
                    _dir: dir,
                })
            }
        };
        Self {
            engine,
            sql,
            loro,
            blocks: AtomicUsize::new(0),
        }
    }

    async fn project(&self) {
        if let Some(loro) = &self.loro {
            loro.projection.project().await.expect("projection pass");
        }
    }

    /// A write of the text alone.
    async fn write_text(&self, id: &str, text: &str) {
        let write = params(&[("id", id), ("field", "content"), ("value", text)]);
        match &self.loro {
            Some(loro) => {
                loro.ops
                    .execute_operation(&block(), "set_field", write)
                    .await
            }
            None => {
                self.sql
                    .execute_operation(&block(), "set_field", write)
                    .await
            }
        }
        .unwrap_or_else(|e| panic!("write {text:?}: {e}"));
        self.project().await;
    }

    async fn stored(&self, id: &str) -> String {
        self.column(id, "content").await
    }

    async fn stored_kind(&self, id: &str) -> String {
        self.column(id, "content_type").await
    }

    async fn column(&self, id: &str, name: &str) -> String {
        let rows = self
            .engine
            .db_handle()
            .query(
                &format!("SELECT {name} FROM {BLOCK_WRITE_TABLE} WHERE id = '{id}'"),
                Default::default(),
            )
            .await
            .expect("read the row");
        rows[0][name].as_string().expect("text").to_string()
    }

    async fn held(&self, id: &str) -> String {
        match &self.loro {
            Some(loro) => {
                loro.ops
                    .get_by_id(id)
                    .await
                    .expect("read the document")
                    .expect("the block")
                    .content
            }
            None => self.stored(id).await,
        }
    }

    async fn new_block(&self, kind: &str, base: &str) -> String {
        let id = format!("block:kind-{}", self.blocks.fetch_add(1, Ordering::Relaxed));
        self.engine
            .execute_operation(
                &block(),
                "create",
                params(&[
                    ("id", &id),
                    ("parent_id", "sentinel:no_parent"),
                    ("content", base),
                    ("content_type", kind),
                ]),
                OpOrigin::User,
            )
            .await
            .unwrap_or_else(|e| panic!("create: {e:#}"));
        self.project().await;
        id
    }
}

/// One update of a block: a new kind, a new text, or both.
#[derive(Debug, Clone)]
struct Update {
    kind_changes: bool,
    text: Option<String>,
}

#[derive(Debug, Clone)]
struct UpdateCase {
    source: bool,
    base: String,
    updates: Vec<Update>,
}

fn block_text() -> impl Strategy<Value = String> {
    prop::collection::vec("[ \t]{0,2}[a-d]{0,2} ?", 1..4).prop_map(|lines| lines.join("\n"))
}

fn update_case() -> impl Strategy<Value = UpdateCase> {
    let update = prop_oneof![Just((true, false)), Just((false, true)), Just((true, true)),]
        .prop_flat_map(|(kind_changes, text_changes)| {
            block_text().prop_map(move |text| Update {
                kind_changes,
                text: text_changes.then_some(text),
            })
        });
    (
        any::<bool>(),
        block_text(),
        prop::collection::vec(update, 1..6),
    )
        .prop_map(|(source, base, updates)| UpdateCase {
            source,
            base,
            updates,
        })
}

fn fixed_update_cases() -> Vec<UpdateCase> {
    let one = |source, base: &str, kind_changes, text: Option<&str>| UpdateCase {
        source,
        base: base.to_string(),
        updates: vec![Update {
            kind_changes,
            text: text.map(str::to_string),
        }],
    };
    vec![
        one(true, "if x:\n    y", false, Some("  if x:\n      y")),
        one(false, "ab", false, Some("  ab")),
        one(false, "  ab", true, None),
        one(true, "  ab", true, None),
        one(false, "ab", true, Some("  cd")),
        one(true, "ab", true, Some("  cd")),
    ]
}

impl Rig {
    async fn update(&self, id: &str, fields: &[(&str, &str)]) {
        let mut write = params(fields);
        write.insert("id".into(), Value::String(id.to_string()));
        if self.loro.is_some() {
            write.insert(
                "parent_id".into(),
                Value::String("sentinel:no_parent".into()),
            );
        }
        let authority: &dyn OperationProvider = match &self.loro {
            Some(loro) => loro.ops.as_ref(),
            None => self.sql.as_ref(),
        };
        authority
            .execute_operation(&block(), "update", write)
            .await
            .unwrap_or_else(|e| panic!("update {fields:?}: {e}"));
        self.project().await;
    }

    async fn check_updates(
        &self,
        case: &UpdateCase,
        counts: &[AtomicUsize; 3],
    ) -> Result<(), TestCaseError> {
        let kind = |source| if source { "source" } else { "text" };
        let id = self.new_block(kind(case.source), &case.base).await;
        let mut source = case.source;
        let mut held = case.base.clone();
        for (n, update) in case.updates.iter().enumerate() {
            source ^= update.kind_changes;
            if let Some(text) = &update.text {
                held = text.clone();
            }
            if update.kind_changes {
                self.update(&id, &[("content_type", kind(source)), ("content", &held)])
                    .await;
            } else if self.loro.is_some() {
                // The authority's "update" writes the whole block, so a text
                // alone goes through its `set_field`.
                self.write_text(&id, &held).await;
            } else {
                self.update(&id, &[("content", &held)]).await;
            }
            let form = canonicalize_stored_content(&held, source);
            if self.loro.is_none() {
                held = form.clone();
            }
            prop_assert_eq!(&self.held(&id).await, &held, "update {}, held", n);
            prop_assert_eq!(self.stored(&id).await, form, "update {}, stored", n);
            prop_assert_eq!(
                self.stored_kind(&id).await,
                kind(source),
                "update {}, kind",
                n
            );
            let which = match (update.kind_changes, &update.text) {
                (true, None) => 0,
                (false, _) => 1,
                (true, Some(_)) => 2,
            };
            counts[which].fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }
}

fn each_text_is_stored_by_its_kind(mode: Mode) {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let rig = rt.block_on(Rig::boot(mode));
    let counts = [const { AtomicUsize::new(0) }; 3];
    let failed: Vec<String> = fixed_update_cases()
        .iter()
        .filter_map(|case| {
            let failure = rt.block_on(rig.check_updates(case, &counts)).err()?;
            Some(format!("{case:?}\n    {failure}"))
        })
        .collect();
    assert!(
        failed.is_empty(),
        "{mode:?}: {} fixed cases are red:\n{}",
        failed.len(),
        failed.join("\n")
    );
    let mut runner = TestRunner::new(Config {
        cases: 64,
        failure_persistence: None,
        ..Config::default()
    });
    if let Err(e) = runner.run(&update_case(), |case| {
        rt.block_on(rig.check_updates(&case, &counts))
    }) {
        panic!("{mode:?}: {e}");
    }
    for (name, counter) in ["kind only", "text only", "kind and text"]
        .iter()
        .zip(&counts)
    {
        let n = counter.load(Ordering::Relaxed);
        println!("COUNT {mode:?} updates of {name}: {n}");
        assert!(n > 0, "{mode:?}: no update of {name} was drawn");
    }
}

#[test]
fn each_text_is_stored_by_its_kind_with_loro() {
    each_text_is_stored_by_its_kind(Mode::Loro);
}

#[test]
fn each_text_is_stored_by_its_kind_without_loro() {
    each_text_is_stored_by_its_kind(Mode::SqlOnly);
}
