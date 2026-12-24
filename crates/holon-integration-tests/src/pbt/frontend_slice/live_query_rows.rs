//! The rows of each drawn `live_query`, over the streaming path a window uses.
//!
//! `EngineResolver` of `describe_ui` runs a query once and keeps the row order
//! of the SQL result, so it hides an order fault of the streaming driver.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;

use holon_api::QueryLanguage;
use holon_frontend::QueryContext;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::LiveBlock;
use holon_frontend::reactive::ReactiveEngine;
use holon_frontend::render_interpreter::render_spec_block_uri;
use holon_frontend::view_model::ViewModel;
use holon_mcp::describe_ui_expand::DeferredPolicy;
use holon_mcp::describe_ui_expand::DeferredResolver;
use holon_mcp::describe_ui_expand::LiveQuerySpec;
use holon_mcp::describe_ui_expand::resolve_deferred;

type QueryKey = (String, String, Option<String>);

/// The live queries of the last drawn tree. A query stays open while the tree
/// still draws it, so later reads see its row updates and not a first paint.
pub(crate) struct LiveQueryRows {
    engine: Arc<ReactiveEngine>,
    open: Mutex<BTreeMap<QueryKey, LiveBlock>>,
    drawn: Mutex<BTreeSet<QueryKey>>,
}

impl LiveQueryRows {
    pub(crate) fn new(engine: Arc<ReactiveEngine>) -> Self {
        Self {
            engine,
            open: Mutex::default(),
            drawn: Mutex::default(),
        }
    }

    /// Releases the open queries. The session's shutdown takes the watchers
    /// away, so a query that is released after it finds none.
    pub(crate) fn close(&self) {
        self.open.lock().expect("open poisoned").clear();
    }

    /// The root layout with the rows of each `live_query` in place.
    pub(crate) async fn root_view_model(&self) -> ViewModel {
        self.drawn.lock().expect("drawn poisoned").clear();
        let mut vm = self.engine.snapshot(&holon_api::root_layout_block_uri());
        resolve_deferred(&mut vm, DeferredPolicy::Expand(self)).await;
        let drawn = self.drawn.lock().expect("drawn poisoned");
        self.open
            .lock()
            .expect("open poisoned")
            .retain(|key, _| drawn.contains(key));
        vm
    }
}

impl LiveQueryRows {
    /// The rows of `live`, with the block of each `live_block` among them in
    /// place, as `ReactiveEngine::snapshot` puts it into the root layout.
    fn rows_of(&self, live: &LiveBlock) -> ViewModel {
        live.tree.snapshot_resolved(&|id| self.engine.snapshot(id))
    }
}

impl DeferredResolver for LiveQueryRows {
    fn expand_live_query<'a>(
        &'a self,
        spec: LiveQuerySpec<'a>,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<ViewModel>> + Send + 'a>> {
        Box::pin(async move {
            let key: QueryKey = (
                spec.query_lang.to_string(),
                spec.query.to_string(),
                spec.query_context_id.map(str::to_string),
            );
            self.drawn
                .lock()
                .expect("drawn poisoned")
                .insert(key.clone());
            if let Some(live) = self.open.lock().expect("open poisoned").get(&key) {
                return Ok(self.rows_of(live));
            }

            let language: QueryLanguage = spec
                .query_lang
                .parse()
                .map_err(|e| anyhow::anyhow!("query_lang '{}': {e}", spec.query_lang))?;
            let context = match spec.query_context_id {
                Some(id) => {
                    let uri =
                        render_spec_block_uri("context_id", id).map_err(anyhow::Error::msg)?;
                    let query_engine = self
                        .engine
                        .query_engine()
                        .ok_or_else(|| anyhow::anyhow!("no query engine"))?;
                    let path = query_engine.lookup_block_path(&uri).await?;
                    Some(QueryContext::for_block_with_path(
                        &uri,
                        Some(uri.clone()),
                        path,
                    ))
                }
                None => None,
            };
            let services: Arc<dyn BuilderServices> = self.engine.clone();
            let (_, live) = self.engine.watch_query_live(
                spec.query.to_string(),
                language,
                spec.render_expr.clone(),
                context,
                services,
            );
            let vm = self.rows_of(&live);
            self.open.lock().expect("open poisoned").insert(key, live);
            Ok(vm)
        })
    }
}
