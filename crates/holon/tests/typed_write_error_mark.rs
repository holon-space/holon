//! An error of a typed write tells whether the text may be in the store
//! ([`MayBeWritten`]). The editor sends unmarked text again, so an unmarked
//! error over a changed store doubles letters.
//!
//! The inputs are few, so the test runs all of them instead of drawing some.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use holon::api::backend_engine::BackendEngine;
use holon::core::sql_operation_provider::SqlOperationProvider;
use holon::di::test_helpers::create_test_engine_with_providers;
use holon::storage::BLOCK_WRITE_TABLE;
use holon_api::BEFORE_TEXT_PARAM;
use holon_api::EntityName;
use holon_api::MayBeWritten;
use holon_api::OpOrigin;
use holon_api::OperationDescriptor;
use holon_api::SourceKeystroke;
use holon_api::Value;
use holon_core::OperationProvider;
use holon_core::OperationResult;
use holon_core::storage::types::StorageEntity;
use holon_turso::schema_module::SchemaModule;
use holon_turso::schema_modules::BlockSchemaModule;

const BLOCK: &str = "block:typed";
const BEFORE: &str = "old";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Channel {
    SetField,
    SourceLine,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Fault {
    None,
    BeforeAnyWriter,
    /// The n-th call of the write into the provider fails, before or after the
    /// provider wrote.
    Provider {
        call: usize,
        wrote: bool,
    },
    Journal,
    History,
}

const FAULTS: [Fault; 8] = [
    Fault::None,
    Fault::BeforeAnyWriter,
    Fault::Provider {
        call: 1,
        wrote: false,
    },
    Fault::Provider {
        call: 1,
        wrote: true,
    },
    Fault::Provider {
        call: 2,
        wrote: false,
    },
    Fault::Provider {
        call: 2,
        wrote: true,
    },
    Fault::Journal,
    Fault::History,
];

/// Plain text, text with a keyword, text with a mark: one or two provider
/// calls, depending on the channel. Each changes the text too: a write that
/// leaves it as it was is not journaled.
const TEXTS: [&str; 3] = ["old text", "TODO old text", "old [[block:typed][link]]"];

#[derive(Default)]
struct Calls {
    seen: usize,
    fail: Option<(usize, bool)>,
}

struct FailingProvider {
    inner: SqlOperationProvider,
    calls: Arc<Mutex<Calls>>,
}

#[async_trait]
impl OperationProvider for FailingProvider {
    fn operations(&self) -> Vec<OperationDescriptor> {
        self.inner.operations()
    }

    async fn execute_operation(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: StorageEntity,
    ) -> holon_core::Result<OperationResult> {
        let fails = {
            let mut calls = self.calls.lock().unwrap();
            calls.seen += 1;
            let seen = calls.seen;
            calls.fail.filter(|(call, _)| *call == seen)
        };
        if let Some((_, false)) = fails {
            return Err("the store fails before it writes".into());
        }
        let result = self
            .inner
            .execute_operation(entity_name, op_name, params)
            .await?;
        match fails {
            Some(_) => Err("the store fails after it wrote".into()),
            None => Ok(result),
        }
    }

    fn get_last_created_id(&self) -> Option<String> {
        self.inner.get_last_created_id()
    }

    fn identity_minter(&self) -> Option<&dyn holon_api::identity_minting::IdentityMinting> {
        self.inner.identity_minter()
    }

    fn batch_rollback(&self) -> Option<&dyn holon_core::batch_rollback::BatchRollback> {
        self.inner.batch_rollback()
    }

    async fn read_block_content_marks(
        &self,
        id: &str,
    ) -> holon_core::Result<Option<(String, Value)>> {
        self.inner.read_block_content_marks(id).await
    }
}

async fn engine_with(calls: Arc<Mutex<Calls>>) -> Arc<BackendEngine> {
    create_test_engine_with_providers(":memory:".into(), move |module| {
        module.with_operation_provider_factory(move |backend| {
            let db_handle =
                tokio::task::block_in_place(|| backend.blocking_read().handle().clone());
            Arc::new(FailingProvider {
                inner: SqlOperationProvider::with_edge_fields(
                    db_handle,
                    BLOCK_WRITE_TABLE.to_string(),
                    "block".to_string(),
                    "block".to_string(),
                    BlockSchemaModule.edge_fields(),
                    Arc::new(holon_api::SystemClock),
                ),
                calls: calls.clone(),
            }) as Arc<dyn OperationProvider>
        })
    })
    .await
    .expect("test engine")
}

fn params(pairs: &[(&str, &str)]) -> StorageEntity {
    pairs
        .iter()
        .map(|(k, v)| ((*k).into(), Value::String((*v).to_string())))
        .collect()
}

/// Text, marks and properties of the block in the store.
async fn stored(engine: &BackendEngine) -> StorageEntity {
    let mut rows = engine
        .db_handle()
        .query(
            &format!(
                "SELECT content, marks, properties FROM {BLOCK_WRITE_TABLE} WHERE id = '{BLOCK}'"
            ),
            HashMap::new(),
        )
        .await
        .expect("read the block");
    rows.remove(0)
}

struct Seen {
    provider_calls: usize,
    failed: bool,
    marked: bool,
    before: StorageEntity,
    after: StorageEntity,
}

async fn type_text(channel: Channel, text: &str, fault: Fault) -> Seen {
    let calls = Arc::new(Mutex::new(Calls::default()));
    let engine = engine_with(calls.clone()).await;
    engine
        .execute_operation(
            &EntityName::new("block"),
            "create",
            params(&[
                ("id", BLOCK),
                ("parent_id", "sentinel:no_parent"),
                ("content", BEFORE),
            ]),
            OpOrigin::Sync,
        )
        .await
        .expect("seed the block");
    *calls.lock().unwrap() = Calls::default();

    let mut id = BLOCK;
    match (fault, channel) {
        (Fault::None, _) => {}
        (Fault::BeforeAnyWriter, Channel::SetField) => {
            engine.dispatch_hold().fail_next("block", "set_field")
        }
        // This channel reads the block before it writes.
        (Fault::BeforeAnyWriter, Channel::SourceLine) => id = "block:absent",
        (Fault::Provider { call, wrote }, _) => {
            calls.lock().unwrap().fail = Some((call, wrote));
        }
        (Fault::Journal, _) => drop_relation(&engine, "TABLE undo_log").await,
        (Fault::History, _) => {
            drop_relation(&engine, "VIEW automations_journal").await;
            drop_relation(&engine, "TABLE block_history").await;
        }
    }

    let before = stored(&engine).await;
    let answer = match channel {
        Channel::SetField => {
            engine
                .execute_operation(
                    &EntityName::new("block"),
                    "set_field",
                    params(&[
                        ("id", id),
                        ("field", "content"),
                        ("value", text),
                        (BEFORE_TEXT_PARAM, BEFORE),
                    ]),
                    OpOrigin::User,
                )
                .await
        }
        Channel::SourceLine => {
            engine
                .commit_keystroke(SourceKeystroke {
                    id: id.into(),
                    source: text.into(),
                    before: BEFORE.into(),
                    write_seq: None,
                })
                .await
        }
    };
    let provider_calls = calls.lock().unwrap().seen;
    Seen {
        provider_calls,
        failed: answer.is_err(),
        marked: answer.is_err_and(|e| e.downcast_ref::<MayBeWritten>().is_some()),
        after: stored(&engine).await,
        before,
    }
}

async fn drop_relation(engine: &BackendEngine, relation: &str) {
    engine
        .db_handle()
        .execute_ddl(&format!("DROP {relation}"))
        .await
        .unwrap_or_else(|e| panic!("drop {relation}: {e:#}"));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_error_of_a_typed_write_is_marked_when_a_writer_ran() {
    let mut half_written = 0;
    for channel in [Channel::SetField, Channel::SourceLine] {
        for text in TEXTS {
            for fault in FAULTS {
                let case = format!("{channel:?} {text:?} {fault:?}");
                let seen = type_text(channel, text, fault).await;
                let changed = seen.before != seen.after;
                let fault_reached = match fault {
                    Fault::None => false,
                    Fault::Provider { call, .. } => seen.provider_calls >= call,
                    _ => true,
                };
                assert_eq!(seen.failed, fault_reached, "{case}: fails");
                assert_eq!(
                    seen.marked,
                    seen.failed && seen.provider_calls > 0,
                    "{case}: the mark, after {} provider call(s)",
                    seen.provider_calls
                );
                assert!(
                    !seen.failed || seen.marked || !changed,
                    "{case}: the error says that nothing was written, but {:?} became {:?}",
                    seen.before,
                    seen.after
                );
                assert!(seen.failed || changed, "{case}: nothing was written");
                let second = Fault::Provider {
                    call: 2,
                    wrote: false,
                };
                half_written += usize::from(fault == second && seen.failed && changed);
            }
        }
    }
    assert!(
        half_written > 0,
        "no case failed between two provider calls"
    );
}
