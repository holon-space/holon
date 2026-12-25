//! A device whose file sync can stand still between two deletions of lines.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use fluxdi::Provider;
use holon::core::queryable_cache::QueryableCache;
use holon::core::sql_block_operations::SqlBlockOperations;
use holon::core::sql_operation_provider::SqlOperationProvider;
use holon::di::DbHandleProvider;
use holon::storage::BLOCK_WRITE_TABLE;
use holon::storage::schema_module::SchemaModule as _;
use holon_api::BlockContent;
use holon_api::EntityUri;
use holon_api::StorageEntity;
use holon_api::block::Block;
use holon_api::capability::Consolidator;
use holon_api::capability::SessionCapabilities;
use holon_core::WriteAuthorityReads;
use holon_core::block_ordering::BlockCreateRequest;
use holon_core::block_ordering::BlockOrdering;
use holon_core::cell_registry::ContentMerge;
use holon_core::cell_registry::EntityCellRegistry;
use holon_core::consolidator::Seen;
use holon_core::traits::Result;
use holon_loro::LoroBlockOperations;
use holon_loro::block_cell_registry::BlockCellRegistry;
use tokio::sync::Notify;

/// Once armed, the next line that the file sync deletes is deleted, and the
/// file sync waits there for the release.
#[derive(Default)]
pub struct Hold {
    armed: AtomicBool,
    reached: Notify,
    release: Notify,
}

impl Hold {
    pub fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }
    pub async fn reached(&self) {
        self.reached.notified().await
    }
    pub fn release(&self) {
        self.release.notify_one();
    }
}

pub struct HoldingOrdering {
    app: SqlBlockOperations,
    hold: Arc<Hold>,
}

impl HoldingOrdering {
    /// Puts `hold` around the block ordering that `EventInfraModule` builds for
    /// an app with Loro.
    pub fn wrap_in(injector: &fluxdi::Injector, hold: Arc<Hold>) -> anyhow::Result<()> {
        injector.override_provider::<dyn BlockOrdering>(Provider::root_async(move |r| {
            let hold = hold.clone();
            async move {
                let cache = r.resolve_async::<QueryableCache<Block>>().await;
                let sql = Arc::new(SqlOperationProvider::with_edge_fields(
                    r.resolve::<dyn DbHandleProvider>().handle(),
                    BLOCK_WRITE_TABLE.to_string(),
                    "block".to_string(),
                    "block".to_string(),
                    holon_turso::schema_modules::BlockSchemaModule.edge_fields(),
                    r.resolve::<holon_api::InjectedClock>().0.clone(),
                ));
                let cells = r.resolve_async::<BlockCellRegistry>().await;
                let authority = r.resolve_async::<LoroBlockOperations>().await;
                let caps = SessionCapabilities::detect_and_pin(cells.has_loro_backing());
                let app = SqlBlockOperations::new(sql, cache)
                    .with_cell_registry(cells as Arc<dyn EntityCellRegistry>)
                    .with_capabilities(caps)
                    .with_write_authority(authority as Arc<dyn WriteAuthorityReads>);
                Arc::new(HoldingOrdering { app, hold }) as Arc<dyn BlockOrdering>
            }
        }));
        Ok(())
    }
}

#[async_trait]
impl BlockOrdering for HoldingOrdering {
    async fn delete_in_tree(&self, params: StorageEntity) -> Result<()> {
        self.app.delete_in_tree(params).await?;
        if self.hold.armed.swap(false, Ordering::SeqCst) {
            self.hold.reached.notify_one();
            self.hold.release.notified().await;
        }
        Ok(())
    }

    async fn place(
        &self,
        uri: &EntityUri,
        parent: &EntityUri,
        after: Option<&EntityUri>,
    ) -> Result<()> {
        self.app.place(uri, parent, after).await
    }
    async fn place_all(&self, parent: &EntityUri, ids: &[EntityUri]) -> Result<()> {
        self.app.place_all(parent, ids).await
    }
    async fn prev_sibling(&self, id: &EntityUri) -> Result<Option<EntityUri>> {
        self.app.prev_sibling(id).await
    }
    async fn next_sibling(&self, id: &EntityUri) -> Result<Option<EntityUri>> {
        self.app.next_sibling(id).await
    }
    async fn first_child(&self, parent: &EntityUri) -> Result<Option<EntityUri>> {
        self.app.first_child(parent).await
    }
    async fn last_child(&self, parent: &EntityUri) -> Result<Option<EntityUri>> {
        self.app.last_child(parent).await
    }
    async fn create_in_tree(
        &self,
        parent: &EntityUri,
        after: Option<&EntityUri>,
        id: &EntityUri,
        content: BlockContent,
        properties: &HashMap<String, holon_api::Value>,
        edges: &holon_api::BlockEdges,
    ) -> Result<bool> {
        self.app
            .create_in_tree(parent, after, id, content, properties, edges)
            .await
    }
    async fn create_in_tree_batch(&self, requests: &[BlockCreateRequest]) -> Result<Vec<bool>> {
        self.app.create_in_tree_batch(requests).await
    }
    async fn ever_seen(&self, id: &EntityUri) -> Result<Seen> {
        self.app.ever_seen(id).await
    }
    fn has_upstream_consolidator(&self) -> bool {
        self.app.has_upstream_consolidator()
    }
    fn consolidator(&self) -> Consolidator {
        self.app.consolidator()
    }
    async fn update_in_tree(&self, params: StorageEntity) -> Result<()> {
        self.app.update_in_tree(params).await
    }
    async fn merge_content(&self, id: &EntityUri, merge: &mut ContentMerge<'_>) -> Result<()> {
        self.app.merge_content(id, merge).await
    }
    async fn reseed_content(&self, blocks: &[(EntityUri, String)]) -> Result<usize> {
        self.app.reseed_content(blocks).await
    }
    async fn apply_ingest_batch(&self, ops: Vec<(String, StorageEntity)>) -> Result<()> {
        self.app.apply_ingest_batch(ops).await
    }
    async fn children(&self, parent: &EntityUri) -> Result<Vec<EntityUri>> {
        self.app.children(parent).await
    }
}
