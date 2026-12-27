//! The setup that the tests of the Loro port share: a device in a temp dir
//! with a real share backend, and a recording double of the SQL table.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::OperationDescriptor;
use holon_api::StorageEntity;
use holon_api::Value;
use holon_api::share_props::SHARED_TREE_ID_PROPERTY;
use holon_conditions::Condition;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionKind;
use holon_conditions::ConditionSubscription;
use holon_core::BatchOp;
use holon_core::EventOrigin;
use holon_core::OperationProvider;
use holon_core::OperationResult;
use holon_core::OriginTaggedWrites;
use holon_file_sync_ports::loro_store::ProjectedRows;
use holon_loro::CONTENT_RAW;
use holon_loro::DocScope;
use holon_loro::LoroDocument;
use holon_loro::LoroDocumentStore;
use holon_loro::TREE_NAME;
use holon_loro::WriteOrigin;
use holon_loro::iroh_sync_adapter::SharedTreeSyncManager;
use holon_loro::loro_share_backend::LoadedShare;
use holon_loro::loro_share_backend::LoroShareBackend;
use holon_loro::loro_share_backend::Retention;
use holon_loro::loro_share_backend::SettleScope;
use holon_loro::loro_share_backend::SubtreeShareOperations;
use holon_loro::loro_share_backend::rehydrate_shared_trees;
use holon_loro::mergeable_child::ensure_text;
use holon_loro::share_credentials::ShareCredentials;
use holon_loro::share_identity::IdentitySlot;
use holon_loro::share_identity::ShareIdentity;
use holon_loro::shared_snapshot_store::SharedSnapshotStore;
use loro::TreeID;
use tokio::sync::RwLock;
use tokio::sync::broadcast::error::TryRecvError;

pub fn counts() -> &'static Mutex<BTreeMap<String, usize>> {
    static COUNTS: OnceLock<Mutex<BTreeMap<String, usize>>> = OnceLock::new();
    COUNTS.get_or_init(Default::default)
}

pub fn count(key: String) {
    *counts().lock().unwrap().entry(key).or_default() += 1;
}

pub fn word(id: &str) -> String {
    format!("w{id}")
}

pub fn uri(id: &str) -> EntityUri {
    EntityUri::block(id)
}

// ---- the SQL double ----

/// The `block` table as the projection writes it: create is an upsert, an
/// update merges its columns.
#[derive(Default)]
pub struct RecordingSql {
    rows: Mutex<HashMap<String, StorageEntity>>,
    /// The rows after each batch, while a test records them.
    after_batches: Mutex<Option<Vec<Rows>>>,
    /// Every batch fails.
    pub broken: AtomicBool,
}

/// Parent and text of each row.
pub type Rows = BTreeMap<String, (String, String)>;

impl RecordingSql {
    fn apply(&self, op: &str, params: StorageEntity) {
        let id = params
            .get("id")
            .and_then(|v| v.as_string())
            .expect("a projected op names its block")
            .to_string();
        let mut rows = self.rows.lock().unwrap();
        match op {
            "delete" => {
                rows.remove(&id);
            }
            "create" | "update" => rows.entry(id).or_default().extend(params),
            other => panic!("the projection sent an unknown op {other}"),
        }
    }

    pub fn record_batches(&self) {
        *self.after_batches.lock().unwrap() = Some(vec![]);
    }

    /// The rows after each batch since `record_batches`.
    pub fn recorded_batches(&self) -> Vec<Rows> {
        self.after_batches
            .lock()
            .unwrap()
            .take()
            .expect("the batches are recorded")
    }

    pub fn contents(&self) -> Rows {
        let column = |id: &str, row: &StorageEntity, name: &str| {
            row.get(name)
                .and_then(|v| v.as_string())
                .unwrap_or_else(|| panic!("row {id} has no {name}"))
                .to_string()
        };
        self.rows
            .lock()
            .unwrap()
            .iter()
            .map(|(id, row)| {
                (
                    id.clone(),
                    (column(id, row, "parent_id"), column(id, row, "content")),
                )
            })
            .collect()
    }
}

#[async_trait]
impl ProjectedRows for RecordingSql {
    async fn of_shares(&self, ids: &[EntityUri]) -> anyhow::Result<HashSet<EntityUri>> {
        let rows = self.rows.lock().unwrap();
        let has = |id: &&EntityUri| {
            (rows.get(id.as_str())).is_some_and(|row| row.contains_key(SHARED_TREE_ID_PROPERTY))
        };
        Ok(ids.iter().filter(has).cloned().collect())
    }
}

#[async_trait]
impl OperationProvider for RecordingSql {
    fn operations(&self) -> Vec<OperationDescriptor> {
        vec![]
    }

    async fn execute_operation(
        &self,
        _: &EntityName,
        op_name: &str,
        params: StorageEntity,
    ) -> holon_core::traits::Result<OperationResult> {
        self.apply(op_name, params);
        Ok(OperationResult::irreversible(vec![]))
    }
}

#[async_trait]
impl OriginTaggedWrites for RecordingSql {
    async fn execute_operation_with_origin(
        &self,
        _: &EntityName,
        op_name: &str,
        params: StorageEntity,
        _: EventOrigin,
    ) -> holon_core::traits::Result<OperationResult> {
        self.apply(op_name, params);
        Ok(OperationResult::irreversible(vec![]))
    }

    async fn execute_batch_with_origin(
        &self,
        _: &EntityName,
        operations: Vec<BatchOp>,
        _: EventOrigin,
    ) -> holon_core::traits::Result<Vec<OperationResult>> {
        if self.broken.load(Ordering::SeqCst) {
            return Err("the projection is broken".into());
        }
        let results = operations
            .into_iter()
            .map(|op| {
                self.apply(&op.op_name, op.params);
                OperationResult::irreversible(vec![])
            })
            .collect();
        if let Some(states) = self.after_batches.lock().unwrap().as_mut() {
            states.push(self.contents());
        }
        Ok(results)
    }
}

/// The condition buses of the case, over restarts.
#[derive(Default)]
pub struct Seen {
    buses: Vec<ConditionSubscription>,
}

impl Seen {
    pub fn watch(&mut self, bus: &ConditionBus) {
        self.buses.push(bus.subscribe());
    }

    /// Every projection fault that any bus raised until now, also a cleared
    /// one.
    pub fn projection_faults(&mut self) -> Vec<Condition> {
        for bus in &mut self.buses {
            loop {
                match bus.changes.try_recv() {
                    Ok(change) => bus.current.extend(change.raised()),
                    Err(TryRecvError::Empty | TryRecvError::Closed) => break,
                    Err(TryRecvError::Lagged(n)) => panic!("{n} conditions were lost"),
                }
            }
        }
        self.buses
            .iter()
            .flat_map(|bus| &bus.current)
            .filter(|c| {
                matches!(
                    c.reason,
                    ConditionKind::ForeignIdCollision(_) | ConditionKind::SqlProjectionFailed(_)
                )
            })
            .cloned()
            .collect()
    }
}

// ---- one device: the store in a temp dir ----

pub struct Device<S> {
    pub documents: Arc<RwLock<LoroDocumentStore>>,
    pub backend: Arc<LoroShareBackend>,
    pub store: S,
}

/// Opens the store of `dir`; `store` makes the port over it.
pub fn open<S>(
    dir: &Path,
    sql: &Arc<RecordingSql>,
    seen: &mut Seen,
    store: impl FnOnce(
        &Arc<RwLock<LoroDocumentStore>>,
        &Arc<LoroShareBackend>,
        Arc<dyn ProjectedRows>,
    ) -> S,
) -> Device<S> {
    let documents = Arc::new(RwLock::new(LoroDocumentStore::new(dir.to_path_buf())));
    let bus = Arc::new(ConditionBus::new());
    seen.watch(&bus);
    let key = holon_loro::device_key_custody::testing::stable_test_key(dir);
    let backend = LoroShareBackend::new_with_sql(
        documents.clone(),
        Arc::new(SharedSnapshotStore::new(dir.to_path_buf(), bus.clone())),
        Arc::new(SharedTreeSyncManager::new()),
        IdentitySlot::with_identity(ShareIdentity::new(key, bus.clone())),
        bus,
        Arc::new(ShareCredentials::in_memory(&dir.display().to_string())),
        Some(sql.clone() as Arc<dyn OriginTaggedWrites>),
        None,
        None,
        None,
    );
    let store = store(&documents, &backend, sql.clone());
    Device {
        documents,
        backend,
        store,
    }
}

impl<S> Device<S> {
    pub async fn global(&self) -> Arc<LoroDocument> {
        self.documents
            .read()
            .await
            .get_doc(DocScope::Global)
            .await
            .unwrap()
    }

    pub fn share(&self, shared_tree_id: &str) -> LoroDocument {
        let doc = self
            .backend
            .shared_doc(shared_tree_id)
            .expect("the share is loaded");
        LoroDocument::from_existing(doc, shared_tree_id)
    }

    /// Loads the shares of the disk, as a start of the app does.
    pub async fn rehydrate(&self) -> Vec<LoadedShare> {
        // ALLOW(loro_doc_escape): rehydrate is async, so it cannot run inside
        // a scoped read of the document.
        let raw = self.global().await.doc();
        rehydrate_shared_trees(&self.backend, &raw).await.unwrap()
    }

    pub async fn close_shares(&self) {
        let closed = self.backend.advertiser_for_test().close_all().await;
        closed.expect("every share of the device ends");
    }

    pub async fn settle(&self) {
        tokio::time::timeout(
            Duration::from_secs(60),
            self.backend.wait_for_workers_idle(SettleScope::LocalWrites),
        )
        .await
        .expect("hang guard: the workers of the share settle");
    }

    pub async fn frontiers(&self, shared_tree_id: &str) -> (loro::Frontiers, loro::Frontiers) {
        let global = self
            .global()
            .await
            .with_read(|d| Ok(d.oplog_frontiers()))
            .unwrap();
        let share = self
            .share(shared_tree_id)
            .with_read(|d| Ok(d.oplog_frontiers()))
            .unwrap();
        (global, share)
    }

    /// Shares `page` by the real `share_subtree`; its id and its ticket.
    pub async fn share_page(&self, page: &str) -> (String, String) {
        let response = self
            .backend
            .share_subtree(&uri(page).to_string(), Retention::None)
            .await
            .unwrap()
            .response
            .expect("a share answers with its ticket");
        let Value::String(json) = response else {
            panic!("the answer of a share is no string: {response:?}");
        };
        let answer: serde_json::Value = serde_json::from_str(&json).unwrap();
        let field = |name: &str| {
            answer[name]
                .as_str()
                .unwrap_or_else(|| panic!("the answer of a share has no {name}: {answer}"))
                .to_string()
        };
        (field("shared_tree_id"), field("ticket"))
    }
}

/// Raw seed writes into the global document, in one batch: id, parent, text
/// and whether the node is a page.
pub fn seed(global: &LoroDocument, nodes: &[(String, Option<String>, String, bool)]) {
    global
        .with_write(WriteOrigin::BlockOps, |txn| {
            let doc = txn.doc();
            let tree = doc.get_tree(TREE_NAME);
            let mut at: HashMap<String, TreeID> = HashMap::new();
            for (id, parent, text, page) in nodes {
                let node = tree.create(parent.as_ref().map(|p| at[p]))?;
                holon_loro::write_stable_id(doc, node, id)?;
                let meta = tree.get_meta(node)?;
                ensure_text(&meta, CONTENT_RAW)?.insert(0, text)?;
                if *page {
                    meta.insert("tags", "[\"Page\"]")?;
                }
                at.insert(id.clone(), node);
            }
            Ok(())
        })
        .unwrap();
}

pub fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
}
