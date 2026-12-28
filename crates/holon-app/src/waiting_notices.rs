//! Raises a condition on each task that waits for what nobody can do, and
//! clears it when that ends.
//!
//! One watch feeds the [`WaitGraph`]: each batch of it goes from one commit of
//! the store to a later one, so no notice comes from a state between them.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use holon::petri::OpenTarget;
use holon::petri::WaitGraph;
use holon::petri::WaitNode;
use holon::petri::WaitReason;
use holon::sync::MatviewManager;
use holon_api::EntityUri;
use holon_api::block::Block;
use holon_api::lifecycle::SessionShutdown;
use holon_api::requires_sql::TASKS_WITH_TARGETS_SQL;
use holon_api::streaming::Change;
use holon_conditions::Condition;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionKey;
use holon_conditions::ConditionKind;
use holon_core::resolve_if_bound_async;
use holon_core::storage::types::StorageEntity;
use tokio_stream::StreamExt;

use crate::file_sync::FileSyncHandle;
use crate::file_sync::FileSyncStarted;

type KindOf = fn(Vec<String>) -> ConditionKind;

const KINDS: [(&str, KindOf); 3] = [
    (ConditionKind::REQUIRED_TARGET_MISSING, |targets| {
        ConditionKind::RequiredTargetMissing { targets }
    }),
    (ConditionKind::REQUIRED_TARGET_WITHOUT_STATE, |targets| {
        ConditionKind::RequiredTargetWithoutState { targets }
    }),
    (ConditionKind::REQUIREMENT_CIRCLE, |members| {
        ConditionKind::RequirementCircle { members }
    }),
];

/// The blocks that each of [`KINDS`] names for one task; none = no condition.
type Named = [Vec<String>; 3];

/// Starts the notices of a session, for as long as it runs.
pub(crate) fn follow_requirements(injector: &fluxdi::Injector) {
    let shutdown = injector.resolve::<SessionShutdown>();
    let views = injector.resolve::<MatviewManager>();
    let conditions = (*injector.resolve::<Arc<ConditionBus>>()).clone();
    let injector = injector.clone();
    let cancelled = shutdown.cancelled();
    shutdown.spawn("waiting-notices", async move {
        tokio::select! {
            () = cancelled => {}
            end = async {
                // Absent without a vault.
                let sync = resolve_if_bound_async::<FileSyncStarted>(
                    &injector,
                    "[waiting-notices] file sync",
                )
                .await
                .map(|started| started.handle.clone());
                // It must not keep the database open.
                drop(injector);
                follow(&views, conditions, sync).await
            } => {
                let Err(error) = end;
                panic!("the notices of waiting tasks stopped: {error:#}");
            }
        }
    });
}

async fn follow(
    views: &MatviewManager,
    conditions: Arc<ConditionBus>,
    sync: Option<FileSyncHandle>,
) -> Result<std::convert::Infallible> {
    // Before that, a target can be in a file whose blocks are not stored yet.
    if let Some(sync) = sync {
        if let Err(error) = sync.wait_for(|state| state.no_more_comes()).await {
            tracing::warn!("[waiting-notices] not every file is taken in: {error:#}");
        }
    }
    let mut notices = Notices::new(conditions);
    let mut tasks = views.watch(TASKS_WITH_TARGETS_SQL).await?;
    for row in &tasks.initial_rows {
        notices.set(row)?;
    }
    notices.start()?;
    loop {
        let batch = tasks.stream.next().await;
        let batch = batch.context("the watch of the tasks ended")?;
        notices.batch(batch.inner.items.into_iter().map(Into::into))?;
    }
}

/// What the store says about the target of a requirement.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Missing,
    WithoutState,
    Task,
}

struct Task {
    parent: Option<String>,
    sort_key: String,
    content: String,
    state: String,
    category: Option<String>,
    /// What each row of the watch says it requires.
    required: BTreeMap<String, Option<String>>,
}

impl Task {
    fn node(&self, id: &str) -> Result<WaitNode<String>> {
        let parent = match &self.parent {
            Some(parent) => EntityUri::parse(parent)?,
            None => EntityUri::no_parent(),
        };
        let mut block = Block::new_text(EntityUri::parse(id)?, parent, &self.content);
        block.set_property("task_state", self.state.clone());
        if let Some(category) = &self.category {
            block.set_property("task_state_category", category.clone());
        }
        for required in self.required.values().flatten() {
            block.requires.push(EntityUri::parse(required)?);
        }
        Ok(WaitNode::of(&block, self.sort_key.clone())?)
    }
}

struct Notices {
    graph: WaitGraph<String>,
    tasks: HashMap<String, Task>,
    /// The task of each row of the watch.
    rows: HashMap<String, String>,
    /// By required block, then by row id. All rows of one block agree after a
    /// batch.
    targets: HashMap<String, BTreeMap<String, Target>>,
    raised: HashMap<String, Named>,
    conditions: Arc<ConditionBus>,
}

impl Notices {
    fn new(conditions: Arc<ConditionBus>) -> Self {
        Self {
            graph: WaitGraph::default(),
            tasks: HashMap::new(),
            rows: HashMap::new(),
            targets: HashMap::new(),
            raised: HashMap::new(),
            conditions,
        }
    }

    fn start(&mut self) -> Result<()> {
        let blocks = self.tasks.keys().chain(self.targets.keys());
        let ids: BTreeSet<String> = blocks.cloned().collect();
        for id in ids {
            self.graph.set(&id, self.node(&id)?);
        }
        self.publish(self.graph.waiting());
        Ok(())
    }

    fn batch(&mut self, changes: impl Iterator<Item = Change<StorageEntity>>) -> Result<()> {
        let mut changed = BTreeSet::new();
        for change in changes {
            match change {
                Change::Created { data, .. } | Change::Updated { data, .. } => {
                    changed.extend(self.set(&data)?);
                }
                Change::Deleted { id, .. } => changed.extend(self.remove(&id)),
                Change::FieldsChanged { .. } => anyhow::bail!("a watch sent changed fields"),
            }
        }
        self.changed(changed)
    }

    /// The blocks that the row is about, before and after.
    fn set(&mut self, row: &StorageEntity) -> Result<BTreeSet<String>> {
        let row_id = row_id(row)?;
        let not_null = |column| text(row, column)?.with_context(|| format!("{column} is NULL"));
        let id = not_null("task_id")?;
        let required = text(row, "required_id")?;
        let mut changed = self.remove(&row_id);
        let mut rows = self
            .tasks
            .remove(&id)
            .map_or_else(BTreeMap::new, |task| task.required);
        rows.insert(row_id.clone(), required.clone());
        let task = Task {
            parent: text(row, "parent_id")?,
            sort_key: not_null("sort_key")?,
            content: not_null("content")?,
            state: not_null("task_state")?,
            category: text(row, "task_state_category")?,
            required: rows,
        };
        self.tasks.insert(id.clone(), task);
        if let Some(required) = &required {
            let target = match (text(row, "target_id")?, text(row, "target_state")?) {
                (None, _) => Target::Missing,
                (Some(_), None) => Target::WithoutState,
                (Some(_), Some(_)) => Target::Task,
            };
            self.targets
                .entry(required.clone())
                .or_default()
                .insert(row_id.clone(), target);
        }
        self.rows.insert(row_id, id.clone());
        changed.extend([id].into_iter().chain(required));
        Ok(changed)
    }

    fn remove(&mut self, row_id: &str) -> BTreeSet<String> {
        let Some(id) = self.rows.remove(row_id) else {
            return BTreeSet::new();
        };
        let task = self.tasks.get_mut(&id).unwrap();
        let required = task.required.remove(row_id).unwrap();
        if task.required.is_empty() {
            self.tasks.remove(&id);
        }
        if let Some(required) = &required {
            let targets = self.targets.get_mut(required).unwrap();
            targets.remove(row_id);
            if targets.is_empty() {
                self.targets.remove(required);
            }
        }
        [id].into_iter().chain(required).collect()
    }

    fn node(&self, id: &str) -> Result<Option<WaitNode<String>>> {
        if let Some(task) = self.tasks.get(id) {
            return task.node(id).map(Some);
        }
        Ok(
            match self.targets.get(id).and_then(|rows| rows.values().next()) {
                // `None`: no task requires it.
                Some(Target::Missing) | None => None,
                Some(Target::WithoutState) => Some(WaitNode::WithoutState),
                Some(Target::Task) => {
                    unreachable!("{id} has a task state, but no row of the watch")
                }
            },
        )
    }

    fn changed(&mut self, changed: BTreeSet<String>) -> Result<()> {
        let mut waiting = BTreeMap::new();
        for id in changed {
            waiting.extend(self.graph.change(&id, self.node(&id)?));
        }
        self.publish(waiting);
        Ok(())
    }

    fn publish(&mut self, waiting: BTreeMap<String, Vec<OpenTarget>>) {
        for (task, targets) in waiting {
            let new = named(targets);
            let old = self.raised.remove(&task).unwrap_or_default();
            for ((kind, condition), (new, old)) in KINDS.iter().zip(new.iter().zip(&old)) {
                if new == old {
                    continue;
                }
                let subject = task.clone();
                if new.is_empty() {
                    self.conditions.clear(&ConditionKey { subject, kind });
                } else {
                    let reason = condition(new.clone());
                    self.conditions.emit(Condition { subject, reason });
                }
            }
            if new.iter().any(|blocks| !blocks.is_empty()) {
                self.raised.insert(task, new);
            }
        }
    }
}

fn named(targets: Vec<OpenTarget>) -> Named {
    let [mut missing, mut without_state, mut circle] = Named::default();
    for OpenTarget { block_id, reason } in targets {
        match reason {
            WaitReason::OpenTask => {}
            WaitReason::TargetMissing => missing.push(block_id),
            WaitReason::TargetWithoutState => without_state.push(block_id),
            WaitReason::Circle { members } => circle = members,
        }
    }
    missing.sort();
    without_state.sort();
    [missing, without_state, circle]
}

/// The first rows hold it as a number, a change holds it as text.
fn row_id(row: &StorageEntity) -> Result<String> {
    match row.get("_rowid") {
        Some(holon_api::Value::String(id)) => Ok(id.clone()),
        Some(holon_api::Value::Integer(id)) => Ok(id.to_string()),
        other => anyhow::bail!("the row id of a watched row is {other:?}"),
    }
}

/// `None` for NULL.
fn text(row: &StorageEntity, column: &str) -> Result<Option<String>> {
    match row.get(column) {
        Some(holon_api::Value::String(text)) => Ok(Some(text.clone())),
        Some(holon_api::Value::Null) => Ok(None),
        other => anyhow::bail!("column {column} of a watched row holds {other:?}"),
    }
}
