//! Turso implementation of the query capability, plus the Turso-private
//! raw-SQL extension trait.
//!
//! The storage-agnostic core trait lives in [`holon_api::query_engine`]
//! (storage de-leak Stage 10); this module implements it for the concrete
//! Turso [`BackendEngine`] and adds [`SqlQueryEngine`] for the callers that
//! legitimately speak SQL: MCP debug tools, integration tests, and
//! holon-internal code. holon-frontend must never see this extension trait.

use std::collections::HashMap;

use anyhow::Context;
use anyhow::Result;
use async_trait::async_trait;
use holon_api::EmptySearchText;
use holon_api::EnrichedChangeStream;
use holon_api::EntityUri;
use holon_api::LinkCandidate;
use holon_api::QueryContext;
use holon_api::QueryLanguage;
use holon_api::SearchQuery;
use holon_api::SearchText;
use holon_api::Value;
pub use holon_api::query_engine::QueryEngine;

use crate::api::BackendEngine;
use crate::api::entity_search::PAGE_GROUP;
use crate::storage::turso::RowChangeStream;

/// Raw-SQL extension of [`QueryEngine`] — Turso-typed (`RowChangeStream`) and
/// SQL-string-typed. Implemented by [`BackendEngine`] only; deliberately NOT
/// part of holon-api so the storage-agnostic layers cannot reach it.
#[async_trait]
pub trait SqlQueryEngine: QueryEngine {
    /// Compile a query in any supported language (PRQL/GQL/SQL) to final SQL.
    fn compile_to_sql(&self, query: &str, language: QueryLanguage) -> Result<String>;

    /// Execute a SQL query, set up CDC streaming, and return a stream whose
    /// first batch is the initial results, followed by CDC deltas.
    async fn query_and_watch(
        &self,
        sql: String,
        params: HashMap<String, Value>,
        context: Option<QueryContext>,
    ) -> Result<RowChangeStream>;

    /// Execute a SQL query once and return all rows.
    async fn execute_query(
        &self,
        sql: String,
        params: HashMap<String, Value>,
        context: Option<QueryContext>,
    ) -> Result<Vec<holon_api::StorageEntity>>;
}

#[async_trait]
impl QueryEngine for BackendEngine {
    async fn lookup_block_path(&self, block_id: &EntityUri) -> Result<String> {
        self.blocks().lookup_block_path(block_id).await
    }

    async fn watch_query(
        &self,
        query: &str,
        language: QueryLanguage,
        params: HashMap<String, Value>,
        context: Option<QueryContext>,
        renderer: holon_api::render_requirements::RenderRequirements,
    ) -> Result<EnrichedChangeStream> {
        let sql = BackendEngine::compile_to_sql(self, query, language)?;
        let raw = BackendEngine::query_and_watch(self, sql, params, context).await?;
        Ok(crate::api::ui_watcher::enrich_stream(
            raw,
            self.profile_resolver().clone(),
            renderer,
        ))
    }

    fn ordering_spec(&self, query: &str, language: QueryLanguage) -> Result<Option<String>> {
        BackendEngine::query_ordering_spec(self, query, language)
    }

    async fn search_link_candidates(&self, filter: &str) -> Result<Vec<LinkCandidate>> {
        let hits = self
            .search()
            .search(SearchQuery {
                text: SearchText::new(filter)?,
                linkable_only: true,
                limit: 15,
                group_limits: &[(PAGE_GROUP, 5)],
            })
            .await?;
        Ok(hits
            .into_iter()
            .map(|hit| LinkCandidate {
                id: hit.id,
                label: hit.label,
            })
            .collect())
    }

    async fn quick_open_search(&self, filter: &str) -> Result<holon_api::QuickOpenResults> {
        let text = match SearchText::new(filter.trim()) {
            Ok(text) => text,
            Err(EmptySearchText) => return Ok(holon_api::QuickOpenResults::default()),
        };
        let hits = self
            .search()
            .search(SearchQuery {
                text,
                linkable_only: false,
                limit: 30,
                group_limits: &[(PAGE_GROUP, 20)],
            })
            .await?;
        let (pages, content) = hits
            .into_iter()
            .partition(|hit| hit.group.as_deref() == Some(PAGE_GROUP));
        Ok(holon_api::QuickOpenResults { pages, content })
    }

    async fn region_view_root(&self, region: holon_api::Region) -> Result<Option<EntityUri>> {
        let sql = format!(
            "SELECT fr.root_id AS root_id FROM focus_roots fr JOIN navigation_cursor nc ON \
             nc.history_id = fr.history_id WHERE fr.region = '{}' AND nc.region = '{}'",
            region.as_str(),
            region.as_str(),
        );
        let rows = BackendEngine::execute_query(self, sql, HashMap::new(), None).await?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let raw = row
            .get("root_id")
            .and_then(|v| v.as_string())
            .ok_or_else(|| {
                anyhow::anyhow!("region_view_root: focus_roots.root_id is not a string")
            })?;
        EntityUri::parse(raw).map(Some).map_err(|e| {
            anyhow::anyhow!("region_view_root: root_id {raw:?} is not a block URI: {e}")
        })
    }

    /// Deliberately structural. Which variant that first child renders through
    /// is `block_profile.yaml`'s decision, and re-deciding it here in SQL
    /// would put the variant precedence in two languages.
    async fn first_caret_target(&self, root: &EntityUri) -> Result<Option<EntityUri>> {
        let sql = "SELECT id FROM block WHERE parent_id = :parent ORDER BY sort_key LIMIT 1";
        let params = HashMap::from([(
            "parent".to_string(),
            holon_api::Value::String(root.as_str().to_string()),
        )]);
        let rows = BackendEngine::execute_query(self, sql.to_string(), params, None).await?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let raw = row
            .get("id")
            .and_then(|v| v.as_string())
            .ok_or_else(|| anyhow::anyhow!("first_caret_target: block.id is not a string"))?;
        EntityUri::parse(raw).map(Some).map_err(|e| {
            anyhow::anyhow!("first_caret_target: child id {raw:?} is not a block URI: {e}")
        })
    }

    async fn region_open_tabs(&self, region: holon_api::Region) -> Result<holon_api::RegionTabs> {
        // Open `navigation_history` rows, NOT `focus_roots`: that matview drops
        // NULL-block rows, which is exactly what a blank tab is. LEFT JOIN
        // because a blank tab has no block to take a caption from.
        let tabs_sql = format!(
            "SELECT nh.id AS history_id, nh.block_id AS block_id, substr(b.content, 1, \
             instr(b.content || char(10), char(10)) - 1) AS caption FROM navigation_history nh \
             LEFT JOIN block b ON b.id = nh.block_id WHERE nh.region = '{}' AND nh.closed_at IS \
             NULL ORDER BY nh.id",
            region.as_str(),
        );
        let rows = BackendEngine::execute_query(self, tabs_sql, HashMap::new(), None).await?;

        let mut tabs = Vec::with_capacity(rows.len());
        for row in &rows {
            let history_id = row
                .get("history_id")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| {
                    anyhow::anyhow!("region_open_tabs: navigation_history.id is not an integer")
                })?;
            let block_id = match row.get("block_id").and_then(|v| v.as_string()) {
                Some(raw) => Some(EntityUri::parse(raw).map_err(|e| {
                    anyhow::anyhow!("region_open_tabs: block_id {raw:?} is not a block URI: {e}")
                })?),
                None => None,
            };
            let caption = row
                .get("caption")
                .and_then(|v| v.as_string())
                .map(str::to_string);
            tabs.push(holon_api::OpenTab {
                history_id,
                block_id,
                caption,
            });
        }

        let cursor_sql = format!(
            "SELECT history_id FROM navigation_cursor WHERE region = '{}'",
            region.as_str(),
        );
        let cursor_rows =
            BackendEngine::execute_query(self, cursor_sql, HashMap::new(), None).await?;
        let active_history_id = cursor_rows
            .first()
            .and_then(|row| row.get("history_id"))
            .and_then(|v| v.as_i64());

        Ok(holon_api::RegionTabs {
            tabs,
            active_history_id,
        })
    }

    async fn breadcrumb_trail(&self, block_id: &EntityUri) -> Result<Vec<LinkCandidate>> {
        use crate::storage::BLOCK_READ_TABLE;
        let escaped_id = block_id.to_string().replace('\'', "''");

        // 1. Ancestor path from the matview (`/rootId/childId/.../blockId`).
        let path_sql =
            format!("SELECT path FROM block_with_path WHERE id = '{escaped_id}' LIMIT 1");
        let path_rows = BackendEngine::execute_query(self, path_sql, HashMap::new(), None).await?;
        let path = path_rows
            .first()
            .and_then(|r| r.get("path"))
            .and_then(|v| v.as_string())
            .ok_or_else(|| {
                anyhow::anyhow!("breadcrumb: block {block_id} has no path in block_with_path")
            })?
            .to_string();

        // Ordered ancestor ids, root → target.
        let ordered_ids: Vec<String> = path
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if ordered_ids.is_empty() {
            anyhow::bail!("breadcrumb: empty ancestor path {path:?} for {block_id}");
        }

        // 2. Titles for the `Page`-tagged ancestors among those ids.
        let in_list = ordered_ids
            .iter()
            .map(|id| format!("'{}'", id.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(", ");
        let titles_sql = format!(
            "SELECT b.id AS id, substr(b.content, 1, instr(b.content || char(10), char(10)) - 1) \
             AS label FROM {BLOCK_READ_TABLE} b WHERE b.id IN (SELECT block_id FROM block_tags \
             WHERE tag = 'Page') AND b.id IN ({in_list})"
        );
        let title_rows =
            BackendEngine::execute_query(self, titles_sql, HashMap::new(), None).await?;
        let page_titles: std::collections::HashMap<String, String> = title_rows
            .into_iter()
            .filter_map(|row| {
                let id = row.get("id").and_then(|v| v.as_string())?.to_string();
                let label = row
                    .get("label")
                    .and_then(|v| v.as_string())
                    .unwrap_or("(untitled)")
                    .to_string();
                Some((id, label))
            })
            .collect();

        // 3. Emit page ancestors in path order (root → current).
        let mut trail = Vec::new();
        for raw_id in &ordered_ids {
            if let Some(label) = page_titles.get(raw_id) {
                let id = EntityUri::parse(raw_id).map_err(|e| {
                    anyhow::anyhow!("breadcrumb: path id {raw_id:?} is not a valid EntityUri: {e}")
                })?;
                trail.push(LinkCandidate {
                    id,
                    label: label.clone(),
                });
            }
        }
        if trail.is_empty() {
            anyhow::bail!(
                "breadcrumb: no Page-tagged ancestors resolved for {block_id} (path {path:?})"
            );
        }
        Ok(trail)
    }

    /// One-shot compile + execute (the advice weave's canonical read, ADR
    /// 0022): no matview, no CDC — delegates to the inherent
    /// `execute_query` retry path and re-keys `StorageEntity` (`Arc<str>`
    /// keys) into `DataRow` (`String`).
    async fn execute_query(
        &self,
        query: &str,
        language: QueryLanguage,
        params: HashMap<String, Value>,
        context: Option<QueryContext>,
    ) -> Result<Vec<holon_api::widget_spec::DataRow>> {
        let sql = BackendEngine::compile_to_sql(self, query, language)?;
        let rows = BackendEngine::execute_query(self, sql, params, context).await?;
        Ok(rows
            .into_iter()
            .map(|row| row.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
            .collect())
    }

    async fn block_content_by_id(&self, id: &EntityUri) -> Result<Option<String>> {
        use crate::storage::BLOCK_WRITE_TABLE;
        let escaped = id.to_string().replace('\'', "''");
        let sql = format!("SELECT content FROM {BLOCK_WRITE_TABLE} WHERE id = '{escaped}'");
        let rows = BackendEngine::execute_query(self, sql, HashMap::new(), None).await?;
        Ok(rows.into_iter().next().and_then(|r| {
            r.get("content")
                .and_then(|v| v.as_string())
                .map(str::to_string)
        }))
    }

    async fn block_task_state_by_id(&self, id: &EntityUri) -> Result<Option<String>> {
        use crate::storage::BLOCK_WRITE_TABLE;
        let escaped = id.to_string().replace('\'', "''");
        let sql = format!(
            "SELECT json_extract(properties, '$.task_state') AS task_state FROM \
             {BLOCK_WRITE_TABLE} WHERE id = '{escaped}'"
        );
        let rows = BackendEngine::execute_query(self, sql, HashMap::new(), None).await?;
        Ok(rows.into_iter().next().and_then(|r| {
            r.get("task_state")
                .and_then(|v| v.as_string())
                .map(str::to_string)
        }))
    }

    fn advice_rule(&self) -> tokio::sync::watch::Receiver<holon_api::AdviceRuleState> {
        match &self.advice_reconciler {
            Some(reconciler) => reconciler.rule.clone(),
            None => tokio::sync::watch::channel(holon_api::AdviceRuleState::Building).1,
        }
    }

    async fn block_editor_source_of_authority(
        &self,
        id: &EntityUri,
    ) -> Result<Option<holon_api::query_engine::EditorSource>> {
        let Some(block) = self.block_write_authority.block(id).await.map_err(|e| {
            anyhow::anyhow!("editor-source read of {id} from the write authority: {e}")
        })?
        else {
            return Ok(None);
        };
        Ok(Some(holon_api::query_engine::EditorSource {
            content: Some(holon_api::content_canonical::canonicalize_stored_content(
                &block.content,
                block.content_type == holon_api::ContentType::Source,
            )),
            marks: block.marks.unwrap_or_default(),
            task_state: block
                .properties
                .get("task_state")
                .and_then(|v| v.as_string())
                .map(str::to_string),
            write_seq: None,
        }))
    }

    async fn block_editor_source_by_id(
        &self,
        id: &EntityUri,
    ) -> Result<Option<holon_api::query_engine::EditorSource>> {
        use crate::storage::BLOCK_WRITE_TABLE;
        let escaped = id.to_string().replace('\'', "''");
        let sql = format!(
            "SELECT content, marks, json_extract(properties, '$.task_state') AS task_state, \
             write_seq FROM {BLOCK_WRITE_TABLE} WHERE id = '{escaped}'"
        );
        let rows = BackendEngine::execute_query(self, sql, HashMap::new(), None).await?;
        let Some(row) = rows.into_iter().next() else {
            return Ok(None);
        };
        let field = |key: &str| row.get(key).and_then(|v| v.as_string()).map(str::to_string);
        // Parse at the boundary: a `marks` column this editor cannot read is an
        // Err naming the row, never an empty span set — that would seed the
        // surface with markup-free text and look exactly like a block that has
        // no marks.
        let marks = match field("marks").filter(|m| !m.is_empty() && m != "[]") {
            Some(raw) => holon_api::marks_from_json(&raw)
                .map_err(anyhow::Error::from)
                .with_context(|| {
                    format!(
                        "editor-source read for {id}: block row carries unreadable marks {raw:?}"
                    )
                })?,
            None => Vec::new(),
        };
        Ok(Some(holon_api::query_engine::EditorSource {
            content: field("content"),
            marks,
            task_state: field("task_state"),
            write_seq: row.get("write_seq").and_then(|v| v.as_i64()),
        }))
    }

    async fn block_todo_keywords(
        &self,
        id: &EntityUri,
    ) -> Result<Option<Vec<holon_api::TaskState>>> {
        crate::api::task_vocabulary_source::SqlTaskVocabularySource::new(
            self.db_handle().clone(),
            crate::storage::BLOCK_WRITE_TABLE,
        )
        .declared_keywords(id.as_str())
        .await
    }

    fn routed_through(&self) -> Result<u64> {
        Ok(self.matview_manager().delivery_ledger().routed_through().0)
    }

    fn emitted_through(&self) -> Result<u64> {
        Ok(self.db_handle().cdc_emitted_watermark())
    }

    fn operations_in_flight(&self) -> usize {
        let census = self.admission().census();
        census.released + census.waiting
    }

    fn progress(&self) -> holon_api::query_engine::EngineProgress {
        self.db_handle().progress()
    }

    async fn delivery_owed(&self) -> Result<Vec<holon_api::delivery_ledger::Owed>> {
        let mut ledger = self.matview_manager().delivery_ledger();
        ledger.watch_releases_began(self.watch_releases_in_flight());
        ledger.watch_registrations_began(self.watch_registrations_in_flight());
        Ok(ledger.owed())
    }
}

#[async_trait]
impl SqlQueryEngine for BackendEngine {
    fn compile_to_sql(&self, query: &str, language: QueryLanguage) -> Result<String> {
        BackendEngine::compile_to_sql(self, query, language)
    }

    async fn query_and_watch(
        &self,
        sql: String,
        params: HashMap<String, Value>,
        context: Option<QueryContext>,
    ) -> Result<RowChangeStream> {
        BackendEngine::query_and_watch(self, sql, params, context).await
    }

    async fn execute_query(
        &self,
        sql: String,
        params: HashMap<String, Value>,
        context: Option<QueryContext>,
    ) -> Result<Vec<holon_api::StorageEntity>> {
        BackendEngine::execute_query(self, sql, params, context).await
    }
}
