//! The evaluation seam for declared `#[require]` guards (ADR 0031 Increment 3).
//!
//! Ruling G1=A: a declared guard is evaluated against the **current** world and
//! refuses before the op fires. The dispatcher asks a yes/no question through
//! [`GuardWorld`] and never learns whether the answer came from SQL or memory.

use async_trait::async_trait;
use holon_api::pattern::Guard;
use holon_api::pattern::GuardEvalError;
use holon_api::pattern::SchemaAbstraction;
use holon_api::pattern::Subject;
use holon_api::schema::block;
use holon_api::schema::clock;
use holon_core::Result;
use holon_turso::turso::DbHandle;

/// The row a dispatched op's guard must hold for.
///
/// `Block` and `Relation` carry the op's `id` param — the same subject the ADR
/// 0028 boundary seam reads, so the two seams agree on what "the subject" is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardSubject {
    Block(String),
    /// The single `clock` row (`{today}` guards, ADR 0024 P5).
    Clock,
    /// One row of a declared relation, named by the op's `id`.
    Relation {
        relation: String,
        id: String,
    },
}

/// A guard paired with the row it is being asked about. Constructed only by
/// [`GuardQuery::bind`], so a block-driven guard can never be asked about the
/// clock row or vice versa.
pub struct GuardQuery<'a> {
    guard: &'a Guard,
    subject: GuardSubject,
}

impl<'a> GuardQuery<'a> {
    /// Pair `guard` with the subject named by an op's `id` param.
    ///
    /// # Errors
    /// A block-driven guard on an op that names no subject is undispatchable:
    /// there is no row to evaluate it for, and passing it would be fail-open.
    pub fn bind(guard: &'a Guard, op_id: Option<&str>) -> Result<Self> {
        let subject = match &guard.subject {
            Subject::Relation(relation) => {
                let id = op_id.ok_or_else(|| {
                    format!(
                        "declared guard iterates relation {relation:?} but the operation names no \
                         `id` subject; it cannot be evaluated and must not be waved through"
                    )
                })?;
                GuardSubject::Relation {
                    relation: relation.clone(),
                    id: id.to_string(),
                }
            }
            Subject::Block => {
                let id = op_id.ok_or_else(|| {
                    "declared guard is block-driven but the operation names no `id` subject; \
                     it cannot be evaluated and must not be waved through"
                        .to_string()
                })?;
                GuardSubject::Block(id.to_string())
            }
            Subject::Clock => GuardSubject::Clock,
        };
        Ok(Self { guard, subject })
    }

    pub fn guard(&self) -> &Guard {
        self.guard
    }

    pub fn subject(&self) -> &GuardSubject {
        &self.subject
    }
}

/// Answers "does this guard hold for this row, right now".
///
/// # Unification with [`crate::api::net_guard::NetGuard`]
/// The net gate answers the same question — enabledness — for the whole delta
/// an operation would write, where this one answers it for a bound subject
/// against the current world. They unify once the derived net projection
/// exists AND lived experience shows these predicates are expressible as net
/// arcs: this trait generalizes to marking-aware whole-delta evaluation and
/// `NetGuard` folds into it.
#[async_trait]
pub trait GuardWorld: Send + Sync {
    async fn guard_holds(&self, query: &GuardQuery<'_>) -> Result<bool>;
}

/// The production projection's shape, for the guard compiler.
///
/// Two deliberate deviations from the spike's [`holon_api::pattern::
/// CurrentSchema`]: the block relation has no `name` column (a block's name is
/// its `content`), and `clock` holds one row PER GRAIN, so `{today}` must read
/// the day row or a guard would bind three differently-formatted labels.
///
/// The columns named here come from the ONE schema declaration
/// (`holon_api::schema`), which is also the vocabulary `#[reads]`/`#[emits]`
/// parse against — so a rename moves both together.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProjectionSchema;

impl SchemaAbstraction for ProjectionSchema {
    fn block_relation(&self) -> &str {
        crate::storage::BLOCK_READ_TABLE
    }
    fn id_column(&self, alias: &str) -> String {
        format!("{alias}.{}", block::ID)
    }
    fn name_column(&self, alias: &str) -> String {
        format!("{alias}.{}", block::CONTENT)
    }
    fn property_expr(&self, alias: &str, key: &str) -> std::result::Result<String, GuardEvalError> {
        let path = holon_api::pattern::sql_property_path(key)?;
        Ok(format!(
            "json_extract({alias}.{}, {path})",
            block::PROPERTIES
        ))
    }
    fn parent_id_column(&self, alias: &str) -> String {
        format!("{alias}.{}", block::PARENT_ID)
    }
    fn has_tag_exists(&self, alias: &str, tag: &str) -> String {
        format!(
            "EXISTS (SELECT 1 FROM block_tags bt WHERE bt.block_id = {alias}.{} AND bt.tag = {})",
            block::ID,
            holon_api::pattern::sql_string(tag)
        )
    }
    fn clock_relation(&self) -> (&'static str, &'static str) {
        (
            "(SELECT today FROM clock WHERE grain = 'day')",
            clock::TODAY,
        )
    }
}

/// Evaluates guards against the SQL projection (OQ-1 = (a)).
pub struct SqlGuardWorld {
    db: DbHandle,
}

impl SqlGuardWorld {
    pub fn new(db: DbHandle) -> Self {
        Self { db }
    }
}

#[async_trait]
impl GuardWorld for SqlGuardWorld {
    async fn guard_holds(&self, query: &GuardQuery<'_>) -> Result<bool> {
        let guard = query.guard();
        let (sql, params) = match query.subject() {
            GuardSubject::Block(id) => (
                guard.to_sql_bound(&ProjectionSchema),
                vec![turso::Value::Text(id.clone())],
            ),
            GuardSubject::Clock => (guard.to_sql_any(&ProjectionSchema), vec![]),
            GuardSubject::Relation { id, .. } => (
                guard.to_sql_bound(&ProjectionSchema),
                vec![turso::Value::Text(id.clone())],
            ),
        };
        let sql = sql.map_err(|e| format!("guard does not compile to SQL: {e}"))?;
        let rows = self.db.query_positional(&sql, params).await.map_err(|e| {
            format!(
                "guard evaluation failed for:\n{}\n\nerror: {e}",
                holon_turso::turso::redact_sql_for_logs(&sql)
            )
        })?;
        Ok(!rows.is_empty())
    }
}
