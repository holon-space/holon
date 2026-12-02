use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::Path;

use holon_api::computation::FieldIdent;
use holon_api::entity::ColumnValueKind;
use holon_api::entity::FieldSchema;
use holon_api::entity::TypeDefinition;
use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct McpSidecar {
    /// Prefix prepended to all entity names for table names, ID schemes, etc.
    /// E.g. `entity_prefix: "cc_"` turns entity `session` into table
    /// `cc_session` with ID scheme `cc_session:`.
    #[serde(default)]
    pub entity_prefix: Option<String>,
    /// Absent for a connection that mirrors nothing — a `utcp:` peer whose
    /// rows arrive through a `response` mapping declares no cache-table entity
    /// at all, and an empty block would be boilerplate teaching the next
    /// author it is required.
    #[serde(default, deserialize_with = "unique_entities")]
    pub entities: HashMap<String, EntityConfig>,
    /// Master write switch (leases/read-write ruling). Absent = `disabled` =
    /// today's fail-loud behaviour: every non-`read` tool is denied at
    /// dispatch. `enabled` lets `idempotent`/`keyed` tools through;
    /// `once_only` tools stay blocked until a writer/lease is configured
    /// (increment 4).
    #[serde(default)]
    pub writes: WritesPolicy,
    /// Writer designation for this connector's `once_only` effects (leases/
    /// read-write ruling, increment 4). Absent = `confirm_manually` = the safe
    /// default: once_only becomes usable but every such write pauses for
    /// explicit human confirmation and never fires unattended. `always_run`
    /// means this device holds write authority and dispatches immediately.
    #[serde(default)]
    pub once_only: OnceOnlyAuthorization,
    #[serde(default, deserialize_with = "unique_tools")]
    pub tools: HashMap<String, ToolConfig>,
    /// Sidecar-declared derived views, created as Turso materialized views at
    /// integration startup (after the cache tables exist). Names get
    /// `entity_prefix` applied like entities do.
    ///
    /// The SQL must stay within the Turso-IVM-supported dialect:
    /// - single-level `GROUP BY` aggregates, including the arg-max concat idiom
    ///   `substr(MAX(ts || '|' || col), N)`
    /// - NO correlated subqueries, NO self-joins back to the aggregated table,
    ///   NO non-equijoin LEFT JOINs — these fail at CREATE.
    ///
    /// A view that fails to create is a hard, loud config error at connect.
    #[serde(default)]
    pub views: Vec<ViewConfig>,
    /// User-facing transitions (#167), loaded into the HL-IR by
    /// [`McpSidecar::transition_descriptors`].
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        deserialize_with = "crate::transition_sidecar::unique_transitions"
    )]
    pub transitions: BTreeMap<String, crate::transition_sidecar::TransitionSpec>,
}

pub(crate) fn unique_entities<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<HashMap<String, EntityConfig>, D::Error> {
    crate::transition_sidecar::unique_keys(deserializer, "entity")
}

pub(crate) fn unique_tools<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<HashMap<String, ToolConfig>, D::Error> {
    crate::transition_sidecar::unique_keys(deserializer, "tool")
}

fn unique_list_params<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<HashMap<String, serde_json::Value>, D::Error> {
    crate::transition_sidecar::unique_json_map(deserializer, "sync.list_params")
}

fn unique_projections<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<HashMap<String, crate::mcp_sync_strategy::Projection>, D::Error> {
    crate::transition_sidecar::unique_keys(deserializer, "sync.project")
}

fn unique_uri_params<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<HashMap<String, String>, D::Error> {
    crate::transition_sidecar::unique_keys(deserializer, "sync.uri_params")
}

fn unique_param_overrides<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<HashMap<String, ParamOverride>>, D::Error> {
    crate::transition_sidecar::unique_keys_opt(deserializer, "tools.param_overrides")
}

/// A sidecar-declared derived view: `CREATE MATERIALIZED VIEW {prefix}{name} AS
/// {sql}`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ViewConfig {
    /// View name; `entity_prefix` is applied (e.g. `session_status` ->
    /// `cc_session_status`).
    pub name: String,
    /// The SELECT statement (IVM-supported dialect, see [`McpSidecar::views`]).
    pub sql: String,
    /// The `clock` grain the SQL reads the current time from (ADR 0024 P5).
    /// A materialized view cannot call `'now'`; it joins the grain's `clock`
    /// row instead, and the integration keeps that grain ticking while it
    /// runs.
    #[serde(default)]
    pub clock: Option<holon_api::clock::Grain>,
}

/// The columns one entity mirrors.
///
/// [`MirrorSchema::parse`] is the only producer, so every schema that reaches a
/// [`TypeDefinition`] has a home for the engine's `_provenance` stamp — the
/// write-authority derivation panics at boot on a type that has none.
///
/// Deserialization is the wire form: [`McpSidecar::from_yaml`] parses every
/// entity it read.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub struct MirrorSchema(Vec<FieldSchema>);

impl std::ops::Deref for MirrorSchema {
    type Target = [FieldSchema];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl MirrorSchema {
    /// Parse `fields` as the mirror columns of `owner`, which names the
    /// declaration a refusal sends the reader to: a sidecar entity for an
    /// authored schema, a server and resource template for a discovered one.
    ///
    /// `id_column` is the column carrying row identity. Both write legs store
    /// it scheme-prefixed (`mcp_sync_engine::prefixed_id`, and the vtable
    /// writeback), so the value that reaches SQL is a string whatever the
    /// source held — a declaration of any other type is refused here rather
    /// than failing every sync batch with `datatype mismatch` later.
    pub fn parse(owner: &str, fields: Vec<FieldSchema>, id_column: &str) -> anyhow::Result<Self> {
        if let Some(id) = fields.iter().find(|f| f.name == id_column)
            && !id.sql_type.trim().eq_ignore_ascii_case("TEXT")
        {
            anyhow::bail!(
                "{owner} declares its identity column `{id_column}` as `{}`. Mirrored rows carry \
                 a scheme-prefixed id (`{{entity}}:{{source id}}`), so the value stored in that \
                 column is always a string — declare it `sql_type: TEXT`. Source ids that are \
                 numbers are fine; only the declared column type has to match what is stored.",
                id.sql_type
            );
        }
        let bag = FieldSchema::OVERFLOW_PROPERTIES;
        let kinds = FieldSchema::OVERFLOW_PROPERTY_KINDS;
        let declared = |name: &str| fields.iter().find(|f| f.name == name);
        for (name, required) in [
            (bag, ColumnValueKind::OverflowProperties),
            (kinds, ColumnValueKind::OverflowPropertyKinds),
        ] {
            let Some(field) = declared(name) else {
                continue;
            };
            if field.value_kind != required {
                let spelling = serde_yaml::to_string(&required)?;
                anyhow::bail!(
                    "{owner} declares a column `{name}`, which is the engine's own overflow \
                     column — every cell of it carries the `_provenance` stamp the engine writes. \
                     Declare it `value_kind: {}` or give the column a different name.",
                    spelling.trim()
                );
            }
        }
        if declared(bag).is_some() != declared(kinds).is_some() {
            anyhow::bail!(
                "{owner} declares one of `{bag}` and `{kinds}` without the other. They are one \
                 unit — the bag holds the values, the kind map keeps them readable at the kind \
                 they were stored at — so declare both or neither."
            );
        }
        Ok(Self(fields))
    }

    /// The columns as declared, completed with whichever of the overflow pair
    /// the declaration left out.
    ///
    /// Appending only the absent names is what keeps it total: every field it
    /// returns becomes a column of the mirror table's `CREATE TABLE`, and a
    /// name appearing twice makes that DDL invalid.
    fn overflow_completed(&self) -> Vec<FieldSchema> {
        let mut fields = self.0.clone();
        fields.extend(
            FieldSchema::overflow_pair()
                .into_iter()
                .filter(|pair| !self.0.iter().any(|f| f.name == pair.name)),
        );
        fields
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct EntityConfig {
    /// Short display name. Defaults to the entity key name if omitted.
    #[serde(default)]
    pub short_name: Option<String>,
    /// The entity name as reported by the MCP server's resource templates.
    /// Used to match auto-discovered schemas when the YAML key differs from
    /// the server's entity name (e.g. YAML key `cc-session` ↔ server
    /// `session`).
    #[serde(default)]
    pub source_name: Option<String>,
    /// Primary key column. Defaults to "id" if omitted.
    #[serde(default)]
    pub id_column: Option<FieldIdent>,
    /// Schema fields for cache table DDL generation. If present, the entity
    /// can use `QueryableCache::<DynamicEntity>` with a runtime schema.
    #[serde(default)]
    pub schema: MirrorSchema,
    /// Sync configuration for pulling data from the MCP server (cache table
    /// mode).
    pub sync: Option<SyncConfig>,
    /// Virtual table configuration for on-demand querying (foreign table mode).
    /// When set, a Turso foreign table is registered that translates SQL WHERE
    /// constraints into MCP tool parameters.
    #[serde(default)]
    pub vtable: Option<crate::mcp_vtable::VtableConfig>,
    /// Render variants for this entity (presentation layer).
    /// Passed through to `TypeDefinition.profile_variants`.
    #[serde(default)]
    pub profile_variants: Vec<holon_api::ProfileVariant>,
}

impl EntityConfig {
    /// Resolve short_name with fallback to entity key name. // ALLOW(fallback):
    /// describes default-branch path, not error swallowing
    pub fn short_name_or(&self, entity_name: &str) -> String {
        self.short_name
            .clone()
            .unwrap_or_else(|| entity_name.to_string())
    }

    /// Resolve id_column with fallback to "id". // ALLOW(fallback): describes
    /// default-branch path, not error swallowing
    pub fn id_column_or_default(&self) -> String {
        self.primary_key().to_string()
    }

    fn primary_key(&self) -> FieldIdent {
        self.id_column
            .clone()
            .unwrap_or_else(|| FieldIdent::parse("id").expect("`id` is an identifier"))
    }

    /// The columns carrying this entity's row identity, most authoritative
    /// declaration first: schema columns marked `primary_key`, else an
    /// explicitly declared `id_column`, else a column literally named `id`.
    ///
    /// Empty means the entity declares no identity at all — distinct from
    /// [`Self::id_column_or_default`], whose `"id"` is an answer to a question
    /// the entity never asked and therefore cannot be read as a declaration.
    pub fn identity_columns(&self) -> Vec<String> {
        let primary_keys: Vec<String> = self
            .schema
            .iter()
            .filter(|f| f.primary_key)
            .map(|f| f.name.clone())
            .collect();
        if !primary_keys.is_empty() {
            return primary_keys;
        }
        if let Some(ref col) = self.id_column {
            return vec![col.to_string()];
        }
        self.schema
            .iter()
            .filter(|f| f.name == "id")
            .map(|f| f.name.clone())
            .collect()
    }
}

/// Declarative sync recipe: either tool-based or resource-based.
///
/// Field presence determines strategy:
/// - `list_tool` present → ToolSync (call tool, extract via `extract_path`)
/// - `list_resource` present → ResourceSync (read resource URI)
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SyncConfig {
    /// MCP tool name to call for listing records (e.g. "list_emails").
    /// Required for tool-based sync.
    pub list_tool: Option<String>,
    /// JSON key in the tool response containing the records array.
    /// Required when `list_tool` is set.
    pub extract_path: Option<String>,
    /// Static parameters passed to the list tool.
    #[serde(default, deserialize_with = "unique_list_params")]
    pub list_params: HashMap<String, serde_json::Value>,
    /// Optional resumable incremental sync token (tool sync only). For paging
    /// through one result set use `paginate` — see [`CursorConfig`].
    pub cursor: Option<CursorConfig>,
    /// Optional pagination for the list tool (tool sync only): followed to
    /// exhaustion inside one fetch, never persisted.
    pub paginate: Option<PaginationConfig>,
    /// Optional per-column field projection (tool sync only): lifts nested JSON
    /// scalars into flat columns (e.g. Google Calendar's `start.dateTime` →
    /// `start`, `start.date` presence → `all_day`). See
    /// [`crate::mcp_sync_strategy::Projection`].
    #[serde(default, deserialize_with = "unique_projections")]
    pub project: HashMap<String, crate::mcp_sync_strategy::Projection>,
    /// MCP resource URI (or URI template) to read for listing records.
    /// Required for resource-based sync.
    pub list_resource: Option<String>,
    /// Parameters to expand in the resource URI template (e.g. `{project_id}`).
    #[serde(default, deserialize_with = "unique_uri_params")]
    pub uri_params: HashMap<String, String>,
    /// Optional polling interval. When set, the integration emits a poll tick
    /// for this entity on this cadence (serialized with notification resyncs).
    /// This is the freshness mechanism for servers without
    /// `resources.subscribe`, and an explicit belt-and-braces cadence for
    /// servers that have it. Accepts an integer (seconds) or a humantime-style
    /// string (`"30s"`, `"5m"`, `"1h"`).
    #[serde(default)]
    pub interval: Option<SyncInterval>,
}

/// A polling interval parsed from YAML: integer seconds or
/// `"30s"`/`"5m"`/`"1h"`.
///
/// Parse-don't-validate: an unparseable interval fails YAML deserialization
/// loudly instead of becoming a silently-ignored setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncInterval(std::time::Duration);

impl SyncInterval {
    pub fn duration(&self) -> std::time::Duration {
        self.0
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim();
        let (digits, unit) = match s.find(|c: char| !c.is_ascii_digit()) {
            Some(idx) => s.split_at(idx),
            None => (s, ""),
        };
        if digits.is_empty() {
            return Err(format!(
                "invalid sync interval '{s}': expected <number>[s|m|h|d] or plain seconds"
            ));
        }
        let n: u64 = digits
            .parse()
            .map_err(|e| format!("invalid sync interval '{s}': {e}"))?;
        let secs = match unit.trim() {
            "" | "s" | "sec" | "secs" | "second" | "seconds" => n,
            "m" | "min" | "mins" | "minute" | "minutes" => n * 60,
            "h" | "hr" | "hour" | "hours" => n * 3600,
            // Days are the unit a calendar-window bound is expressed in; the
            // vocabulary stays one, so a sidecar never carries a second one.
            "d" | "day" | "days" => n * 86_400,
            other => {
                return Err(format!(
                    "invalid sync interval '{s}': unknown unit '{other}' (use s, m, h, or d)"
                ));
            }
        };
        if secs == 0 {
            return Err(format!("invalid sync interval '{s}': must be > 0"));
        }
        Ok(Self(std::time::Duration::from_secs(secs)))
    }
}

impl std::fmt::Display for SyncInterval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}s", self.0.as_secs())
    }
}

impl Serialize for SyncInterval {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(self.0.as_secs())
    }
}

impl<'de> Deserialize<'de> for SyncInterval {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Read as a raw value so every other shape gets a named error, not
        // serde's untagged-enum message.
        let raw = serde_json::Value::deserialize(deserializer)?;
        match (&raw, raw.as_u64()) {
            (_, Some(0)) => Err(serde::de::Error::custom(
                "invalid sync interval: must be > 0 seconds",
            )),
            (_, Some(secs)) => Ok(Self(std::time::Duration::from_secs(secs))),
            (serde_json::Value::String(s), _) => Self::parse(s).map_err(serde::de::Error::custom),
            (other, _) => Err(serde::de::Error::custom(format!(
                "invalid sync interval `{other}`: write seconds (`30`) or a number with a unit \
                 (`30s`, `5m`, `1h`, `1d`)"
            ))),
        }
    }
}

impl SyncConfig {
    /// Build a `SyncStrategy` from this config.
    ///
    /// Panics if neither `list_tool` nor `list_resource` is set.
    pub fn into_strategy(&self) -> anyhow::Result<Box<dyn crate::mcp_sync_strategy::SyncStrategy>> {
        use crate::mcp_sync_strategy::ResourceSync;
        use crate::mcp_sync_strategy::ToolSync;
        use crate::mcp_sync_strategy::expand_uri_template;

        if let Some(ref list_tool) = self.list_tool {
            let extract_path = self
                .extract_path
                .clone()
                .ok_or_else(|| anyhow::anyhow!("list_tool requires extract_path"))?;
            // The two carry opposite lifetimes for the same-shaped YAML, so a
            // config that declares both has not decided which it means.
            if self.cursor.is_some() && self.paginate.is_some() {
                anyhow::bail!(
                    "sync for '{list_tool}' declares both `cursor` (a resumable sync token) and \
                     `paginate` (a within-fetch page cursor); they mean opposite things — declare \
                     exactly one"
                );
            }
            Ok(Box::new(ToolSync {
                list_tool: list_tool.clone(),
                extract_path,
                list_params: self.list_params.clone(),
                cursor: self.cursor.clone(),
                paginate: self.paginate.clone(),
                project: self.project.clone(),
            }))
        } else if let Some(ref list_resource) = self.list_resource {
            // `ResourceSync` reads one URI and cannot honour any of these.
            // Accepting them silently would drop a declared intent — for
            // `paginate` that means a truncated replica, which is the whole
            // reason this key exists.
            let tool_only: Vec<&str> = [
                self.paginate.is_some().then_some("paginate"),
                self.cursor.is_some().then_some("cursor"),
                (!self.list_params.is_empty()).then_some("list_params"),
                (!self.project.is_empty()).then_some("project"),
            ]
            .into_iter()
            .flatten()
            .collect();
            if !tool_only.is_empty() {
                anyhow::bail!(
                    "sync for resource '{list_resource}' declares {}, which only a `list_tool` \
                     sync can honour; a resource sync reads the URI whole",
                    tool_only.join(", ")
                );
            }
            let uri = expand_uri_template(list_resource, &self.uri_params)?;
            Ok(Box::new(ResourceSync { uri }))
        } else {
            anyhow::bail!("SyncConfig must have either list_tool or list_resource");
        }
    }
}

/// A RESUMABLE incremental sync token: the provider's "what has changed since"
/// marker, persisted across syncs through the `SyncTokenStore`.
///
/// NOT pagination — that is [`PaginationConfig`]. The two look identical in
/// YAML and mean opposite things: a sync token must outlive its fetch, a page
/// cursor must not. Declaring a page cursor here makes the next sync resume
/// mid-result-set, and the last page (which carries no cursor) then reaches
/// the full-sync diff as if it were the entire table.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CursorConfig {
    /// Field in the tool response containing the new sync token
    pub response_field: String,
    /// Parameter name to pass the sync token back to the list tool
    pub request_param: String,
}

/// Pagination for a list tool: how to ask for the next page of ONE result set.
///
/// The engine follows this within a single fetch until the provider stops
/// offering a cursor, then applies the complete set. A page cursor is never
/// persisted, because it is meaningless outside the fetch that produced it.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PaginationConfig {
    /// Field in the tool response carrying the next page's cursor. Absent from
    /// a response ⇒ that was the last page.
    pub response_field: String,
    /// Parameter name the cursor is passed back to the list tool as.
    pub request_param: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ToolConfig {
    pub entity: Option<String>,
    pub display_name: Option<String>,
    pub affected_fields: Option<Vec<String>>,
    /// No longer accepted: the context fills a parameter by its role, never
    /// by name. Read only so the load refuses it.
    #[serde(default, skip_serializing)]
    triggered_by: Option<serde_yaml::Value>,
    pub precondition: Option<RhaiPrecondition>,
    #[serde(default, deserialize_with = "unique_param_overrides")]
    pub param_overrides: Option<HashMap<String, ParamOverride>>,
    pub undo: Option<UndoConfig>,
    /// Write-effect classification (leases/read-write ruling). Governs whether
    /// the dispatch chokepoint lets this tool through under the connector's
    /// `writes` policy. A write-shaped tool (has `affected_fields` or `undo`)
    /// MUST declare this — an absent `effect` on such a tool is a loud config
    /// error at load. Absent on a non-write-shaped tool means
    /// [`ToolEffect::Read`].
    #[serde(default)]
    pub effect: Option<ToolEffect>,
    /// For `effect: keyed` tools, names the tool argument that carries the
    /// minted idempotency key. Required when `effect` is `keyed`; a loud config
    /// error otherwise.
    #[serde(default)]
    pub key_param: Option<String>,
    /// How this tool's *successful* response reports whether the effect
    /// provably landed. Absent means a transport-level ack is itself the proof
    /// — correct only for providers that never ack an unproven effect.
    #[serde(default)]
    pub outcome: Option<OutcomeConfig>,
}

/// Which response field carries the provider's own delivery verdict, and which
/// of its values PROVE the effect landed.
///
/// Some providers deliberately ack an effect they cannot prove happened (the
/// claude-history server returns `{"outcome":"unconfirmed"}` as a success
/// whenever it cannot confirm a message reached the session). Without this
/// declaration such an ack is indistinguishable from proof of delivery, and the
/// UI claims a message landed that may never have.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OutcomeConfig {
    /// Response field holding the verdict, e.g. `outcome`.
    pub field: String,
    /// Values that PROVE the effect landed.
    pub proven: Vec<String>,
    /// Values that explicitly state the effect is NOT proven to have landed.
    #[serde(default)]
    pub unproven: Vec<String>,
}

/// What a successful response says about whether the effect landed. Parsed
/// from the provider's payload at the dispatch chokepoint, never re-decided
/// downstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AckVerdict {
    /// The provider vouched for delivery.
    Proven,
    /// The call succeeded but delivery is not proven; `detail` is the
    /// provider's own wording, for verbatim disclosure.
    Unproven { detail: String },
}

impl OutcomeConfig {
    /// Classify a successful tool response. A field that is missing, non-string
    /// or carries a word this declaration does not know is UNPROVEN with a
    /// detail naming exactly what was seen: the one thing we may never do is
    /// assume delivery from a payload we could not read.
    pub fn classify(&self, tool: &str, response: &holon_api::Value) -> AckVerdict {
        let holon_api::Value::Object(map) = response else {
            return AckVerdict::Unproven {
                detail: format!(
                    "'{tool}' declares `outcome.field: {}` but its response is not an object: \
                     {response:?}",
                    self.field
                ),
            };
        };
        let Some(holon_api::Value::String(verdict)) = map.get(self.field.as_str()) else {
            return AckVerdict::Unproven {
                detail: format!(
                    "'{tool}' response carries no string `{}` field, so delivery is unproven: \
                     {response:?}",
                    self.field
                ),
            };
        };
        if self.proven.iter().any(|p| p == verdict) {
            return AckVerdict::Proven;
        }
        if self.unproven.iter().any(|u| u == verdict) {
            return AckVerdict::Unproven {
                detail: format!(
                    "'{tool}' acked `{}: {verdict}` — dispatched, but delivery is NOT proven",
                    self.field
                ),
            };
        }
        AckVerdict::Unproven {
            detail: format!(
                "'{tool}' acked `{}: {verdict}`, which the sidecar classifies as neither proven \
                 nor unproven — treating it as unproven",
                self.field
            ),
        }
    }
}

/// Connector-wide write policy (leases/read-write ruling).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WritesPolicy {
    /// No external writes: every non-`read` tool is denied loud at dispatch.
    #[default]
    Disabled,
    /// `idempotent`/`keyed` tools may execute; `once_only` stays gated on a
    /// writer/lease (increment 4).
    Enabled,
}

/// Per-connector writer designation for `once_only` effects (leases/read-write
/// ruling, increment 4; Martin 2026-07-19). Parse-don't-validate: a fixed set
/// of legal values parsed at sidecar load, mapped to a
/// [`crate::write_authorization::WriteAuthorizationPolicy`] impl. Future
/// designations (vault-block role, TTL lease) add variants here without
/// touching the dispatch chokepoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OnceOnlyAuthorization {
    /// Safe default: pause every once_only write for explicit human
    /// confirmation; never fire unattended.
    #[default]
    ConfirmManually,
    /// This device holds write authority: dispatch once_only writes
    /// immediately.
    AlwaysRun,
}

/// Per-tool write-effect classification (ADR 0024 P4 taxonomy). Parse-don't-
/// validate: a fixed set of legal values, parsed at sidecar load, so the
/// dispatch chokepoint matches on an enum instead of re-deciding from strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolEffect {
    /// No mutation; always allowed regardless of `writes` policy.
    Read,
    /// Convergent by construction — re-applying yields the same state (e.g.
    /// set-field, complete). Allowed when `writes: enabled`.
    Idempotent,
    /// Non-idempotent but dedupable via a minted idempotency key (increment 3).
    /// Allowed when `writes: enabled`.
    Keyed,
    /// Once-only external effect (send, create-without-key). Needs a writer/
    /// lease asymmetry (increment 4); blocked until then even when enabled.
    OnceOnly,
}

impl ToolEffect {
    /// The YAML spelling, for diagnostics.
    pub fn as_str(&self) -> &'static str {
        match self {
            ToolEffect::Read => "read",
            ToolEffect::Idempotent => "idempotent",
            ToolEffect::Keyed => "keyed",
            ToolEffect::OnceOnly => "once_only",
        }
    }
}

impl ToolConfig {
    /// A tool is write-shaped if it declares mutation metadata. Such a tool
    /// MUST carry an explicit `effect` — see [`McpSidecar::from_yaml`]
    /// validation.
    fn is_write_shaped(&self) -> bool {
        self.affected_fields.is_some() || self.undo.is_some()
    }

    /// Whether this tool mutates the provider's system of record. An absent
    /// `effect` means [`ToolEffect::Read`] — the parse-time validation refuses
    /// a write-shaped tool that omits it, so absence here is a real read.
    pub fn mutates(&self) -> bool {
        !matches!(self.effect, None | Some(ToolEffect::Read))
    }
}

/// The entity identity a connector's `entity_prefix` and entity key produce.
///
/// The single place the two are combined, so the config loader and the sidecar
/// itself cannot canonicalize differently.
pub fn canonical_entity_name(
    entity_prefix: Option<&str>,
    entity_key: &str,
) -> holon_api::EntityName {
    holon_api::EntityName::new(raw_entity_name(entity_prefix, entity_key))
}

/// [`canonical_entity_name`] for data that has not been through
/// [`McpSidecar::from_yaml`] yet: the refusal belongs to the load, so every
/// later caller reads the infallible form.
pub fn parse_entity_name(
    entity_prefix: Option<&str>,
    entity_key: &str,
) -> Result<holon_api::EntityName, holon_api::InvalidEntityName> {
    holon_api::EntityName::parse_named(&raw_entity_name(entity_prefix, entity_key))
}

fn raw_entity_name(entity_prefix: Option<&str>, entity_key: &str) -> String {
    match entity_prefix {
        Some(prefix) => format!("{prefix}{entity_key}"),
        None => entity_key.to_string(),
    }
}

/// Whether a connector serves an entity's writes, or the entity is a local
/// mirror of a feed the connector only reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOwnership {
    Connector,
    LocalMirror,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum UndoConfig {
    Irreversible { reversible: bool },
    Mirror { tool: String, capture: Vec<String> },
}

impl<'de> Deserialize<'de> for UndoConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // One struct of every key, so a mixed or partial shape gets a named
        // error instead of loading as whichever variant matched first.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            reversible: Option<bool>,
            tool: Option<String>,
            capture: Option<Vec<String>>,
        }
        let expected = "`undo` takes `{ reversible: <bool> }` or `{ tool: <name>, capture: \
                        [<field>, ...] }`";
        let raw = Raw::deserialize(deserializer)
            .map_err(|e| serde::de::Error::custom(format!("{expected}: {e}")))?;
        match raw {
            Raw {
                reversible: Some(reversible),
                tool: None,
                capture: None,
            } => Ok(Self::Irreversible { reversible }),
            Raw {
                reversible: None,
                tool: Some(tool),
                capture: Some(capture),
            } => Ok(Self::Mirror { tool, capture }),
            _ => Err(serde::de::Error::custom(expected)),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ParamOverride {
    /// e.g. "entity_id:project" → TypeHint::EntityId { entity_name:
    /// "todoist_projects" }
    pub type_hint: Option<String>,
}

/// A Rhai expression validated at parse time. Guarantees the expression
/// compiles.
///
/// **DEPRECATED and IGNORED.** Parsing it keeps a malformed expression a loud
/// load-time failure, and nothing else consumes it. It cannot become a
/// descriptor guard: it is parameter-shaped, and ADR 0031 P6=A makes guards
/// relational predicates over the state an op touches. Add no new
/// `precondition:` keys — use a relational `#[require("…")]`, or the
/// parameter's own `TypeHint`.
#[derive(Debug, Clone)]
pub struct RhaiPrecondition(String);

impl RhaiPrecondition {
    pub fn parse(expr: &str) -> Result<Self, String> {
        let engine = rhai::Engine::new();
        engine
            .compile_expression(expr)
            .map_err(|e| format!("invalid Rhai precondition '{expr}': {e}"))?;
        Ok(Self(expr.to_string()))
    }
}

impl Serialize for RhaiPrecondition {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for RhaiPrecondition {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        RhaiPrecondition::parse(&s).map_err(serde::de::Error::custom)
    }
}

impl EntityConfig {
    /// Convert the YAML-declared schema fields into a `TypeDefinition`.
    ///
    /// Sets `graph_label` (PascalCase of table name) and `primary_key` so
    /// `GraphSchemaRegistry` can build GQL schema directly from the result.
    /// Returns `None` if no schema fields are declared.
    ///
    /// `td.primary_key` is a SCALAR — the entity's GQL node key — and is not
    /// the table's primary key when the schema declares a composite one (see
    /// `claude-history` `agent`, keyed on `(id, project_id)`). The table's real
    /// key is carried by the fields' `primary_key` flags, which the DDL
    /// generator reads; [`Self::identity_columns`] is the authority for row
    /// identity. Do not read this scalar as the table key.
    /// `provider` names the connector whose sidecar declared this entity, and
    /// `writes` says whether that connector serves the entity's writes.
    ///
    /// The two are separate on purpose. Origin is always the connector; write
    /// authority is the connector's ONLY when it offers tools that mutate the
    /// system of record. A consumer that cannot tell those apart either derives
    /// local write machinery over a remotely-owned mirror (colliding with the
    /// connector's authority) or withholds it from a read-only mirror that has
    /// no other writer.
    ///
    /// The returned type declares the overflow pair whether or not the sidecar
    /// spelled it out, because a mirror row with nowhere to put the engine's
    /// `_provenance` stamp is refused at the write boundary.
    pub fn to_type_definition(
        &self,
        table_name: &str,
        provider: &str,
        writes: WriteOwnership,
    ) -> Option<TypeDefinition> {
        if self.schema.is_empty() {
            return None;
        }
        let mut td = TypeDefinition::new(table_name, self.schema.overflow_completed());
        td.graph_label = Some(pascal_case(table_name));
        td.primary_key = self.primary_key();
        td.profile_variants = self.profile_variants.clone();
        td.source = holon_api::TypeSource::McpProvider(provider.to_string());
        td.write_authority = match writes {
            WriteOwnership::Connector => {
                holon_api::WriteAuthority::Integration(provider.to_string())
            }
            WriteOwnership::LocalMirror => holon_api::WriteAuthority::Local,
        };
        Some(td)
    }
}

/// Convert a snake_case or kebab-case name to PascalCase.
fn pascal_case(s: &str) -> String {
    s.split(['_', '-'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                None => String::new(),
                Some(first) => {
                    let mut out = first.to_uppercase().to_string();
                    out.extend(chars);
                    out
                }
            }
        })
        .collect()
}

impl McpSidecar {
    /// Return the primary key column name for an entity (defaults to "id").
    pub fn id_column(&self, entity_name: &str) -> String {
        self.entities
            .get(entity_name)
            .map(|c| c.id_column_or_default())
            .unwrap_or_else(|| "id".to_string())
    }

    /// Return the prefixed `EntityName` for an entity.
    ///
    /// E.g. prefix `"cc_"` + entity `"session"` → `EntityName("cc-session")`.
    /// Use `.as_str()` for URI schemes, `.table_name()` for SQL identifiers.
    pub fn prefixed_name(&self, entity_name: &str) -> holon_api::EntityName {
        canonical_entity_name(self.entity_prefix.as_deref(), entity_name)
    }

    /// The entity key `entity` refers to — the inverse of
    /// [`Self::prefixed_name`].
    ///
    /// An entity has two spellings: the key this file is written in, and the
    /// canonical [`holon_api::EntityName`] the rest of the system routes and
    /// stores by (prefix applied, `_` folded to `-`). Everything reached from a
    /// dispatch arrives in the canonical spelling and every map here is keyed
    /// by the raw one, so the conversion belongs at that boundary —
    /// indexing a map with the wrong spelling silently misses and takes a
    /// default branch.
    pub fn entity_key_of(&self, entity: &holon_api::EntityName) -> anyhow::Result<&str> {
        if entity.is_wildcard() {
            anyhow::bail!("the wildcard entity names no sidecar entity");
        }
        let unfolded = entity.table_name();
        let stripped = match &self.entity_prefix {
            Some(prefix) => unfolded.strip_prefix(prefix.as_str()).ok_or_else(|| {
                anyhow::anyhow!(
                    "entity '{}' does not carry this sidecar's `entity_prefix: {prefix}` — it \
                     names no entity here",
                    entity.as_str()
                )
            })?,
            None => unfolded.as_str(),
        };
        self.entities
            .get_key_value(stripped)
            .map(|(key, _)| key.as_str())
            .ok_or_else(|| {
                let mut known: Vec<&str> = self.entities.keys().map(String::as_str).collect();
                known.sort_unstable();
                anyhow::anyhow!(
                    "entity '{}' resolves to key '{stripped}', which this sidecar does not \
                     declare; it declares {known:?}",
                    entity.as_str()
                )
            })
    }

    /// Find a YAML entity key that maps to the given MCP server entity name.
    ///
    /// Checks (in order):
    /// 1. Direct key match (entity key == source name)
    /// 2. Per-entity `source_name` override
    pub fn find_key_by_source_name(&self, source: &str) -> Option<&str> {
        self.entities
            .iter()
            .find(|(_, config)| config.source_name.as_deref() == Some(source))
            .map(|(k, _)| k.as_str())
    }

    pub fn load(path: &Path) -> anyhow::Result<Self> {
        use anyhow::Context;
        let content = std::fs::read_to_string(path)?;
        Self::from_yaml(&content).with_context(|| format!("sidecar '{}'", path.display()))
    }

    pub fn from_yaml(yaml: &str) -> anyhow::Result<Self> {
        let mut sidecar: McpSidecar = serde_yaml::from_str(yaml)?;
        if let Some(tool) = sidecar
            .tools
            .iter()
            .find_map(|(name, tool)| tool.triggered_by.is_some().then_some(name))
        {
            anyhow::bail!(
                "tool '{tool}' declares `triggered_by`, which is no longer accepted: the \
                 context fills a parameter by its role (subject, placement), never by name. \
                 Remove the field."
            );
        }
        sidecar.validate_entity_names()?;
        sidecar.validate_write_policy()?;
        sidecar.parse_entity_schemas()?;
        sidecar.validate_view_clocks()?;
        sidecar.transition_descriptors()?;
        Ok(sidecar)
    }

    /// The `transitions:` section as HL-IR, in name order.
    pub fn transition_descriptors(
        &self,
    ) -> anyhow::Result<Vec<holon_transition_contract::TransitionDescriptor>> {
        crate::transition_sidecar::load_transitions(self)
    }

    /// The clock grains the views read, each once.
    pub fn clock_grains(&self) -> Vec<holon_api::clock::Grain> {
        let mut grains: Vec<_> = self.views.iter().filter_map(|v| v.clock).collect();
        grains.sort_by_key(|g| g.as_str());
        grains.dedup();
        grains
    }

    /// A view that reads `clock` must name its grain, and a named grain must
    /// be the one the SQL reads: otherwise the grain's row never ticks and the
    /// view silently holds nothing.
    fn validate_view_clocks(&self) -> anyhow::Result<()> {
        for view in &self.views {
            let reads_clock = view
                .sql
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|word| word.eq_ignore_ascii_case("clock"));
            match (reads_clock, view.clock) {
                (false, None) => {}
                (true, None) => anyhow::bail!(
                    "sidecar view '{}' reads `clock` but declares no `clock:` grain",
                    view.name
                ),
                (false, Some(grain)) => anyhow::bail!(
                    "sidecar view '{}' declares `clock: {}` but its SQL does not read `clock`",
                    view.name,
                    grain.as_str()
                ),
                (true, Some(grain)) => {
                    // IVM joins on column equality, so the grain name may be a
                    // literal column of a view this one reads.
                    let literal = format!("'{}'", grain.as_str());
                    anyhow::ensure!(
                        self.views.iter().any(|v| v.sql.contains(&literal)),
                        "sidecar view '{}' declares `clock: {}` but no view of the sidecar \
                         names the clock row {literal}",
                        view.name,
                        grain.as_str()
                    );
                }
            }
        }
        Ok(())
    }

    /// Parse what deserialization read, entity by entity, so a refusal names
    /// the entity key the file spelled the offending column under.
    fn parse_entity_schemas(&mut self) -> anyhow::Result<()> {
        for (entity, config) in &mut self.entities {
            let id_column = config.id_column_or_default();
            let fields = std::mem::take(&mut config.schema).0;
            config.schema =
                MirrorSchema::parse(&format!("sidecar entity '{entity}'"), fields, &id_column)?;
        }
        Ok(())
    }

    /// Every entity key and view name, with `entity_prefix` applied, must be
    /// a name the system can route and store under. This runs before every
    /// other check: those canonicalize the names, and canonicalization of an
    /// unnameable one panics.
    fn validate_entity_names(&self) -> anyhow::Result<()> {
        let applied = match &self.entity_prefix {
            Some(prefix) => format!(" with `entity_prefix: {prefix}` applied"),
            None => String::new(),
        };
        let keys = self.entities.keys().map(|key| ("`entities` key", key));
        let views = self.views.iter().map(|view| ("`views` name", &view.name));
        for (field, name) in keys.chain(views) {
            parse_entity_name(self.entity_prefix.as_deref(), name).map_err(|why| {
                anyhow::anyhow!(
                    "sidecar {field} `{name}`: {why}{applied} — an entity name must start with a \
                     letter and hold only letters, digits, `+`, `-` or `.`"
                )
            })?;
        }
        Ok(())
    }

    /// Fail loud at load if the write policy is under-specified — the same
    /// discipline as a failing `views:` reconcile. A write-shaped tool with no
    /// `effect`, or a `keyed` tool with no `key_param`, is a config error, not
    /// a silently-defaulted setting (parse, don't validate).
    fn validate_write_policy(&self) -> anyhow::Result<()> {
        // Two keys that canonicalize to one name are indistinguishable to
        // everything downstream: `EntityName` folds `_` to `-`, so `x_y` and
        // `x-y` become the same entity and a write aimed at one would resolve
        // to whichever the map happened to answer with.
        let mut canonical: HashMap<String, &str> = HashMap::new();
        for key in self.entities.keys() {
            let name = self.prefixed_name(key).as_str().to_string();
            if let Some(first) = canonical.insert(name.clone(), key) {
                let (a, b) = if first < key.as_str() {
                    (first, key.as_str())
                } else {
                    (key.as_str(), first)
                };
                anyhow::bail!(
                    "sidecar entities '{a}' and '{b}' are the same entity once canonicalized \
                     ('{name}') — `_` and `-` do not distinguish two entities. Rename one."
                );
            }
        }

        for (name, tool) in &self.tools {
            match tool.effect {
                None if tool.is_write_shaped() => anyhow::bail!(
                    "sidecar tool '{name}' declares write metadata (affected_fields/undo) but no \
                     `effect:` — classify it as read|idempotent|keyed|once_only"
                ),
                // Silence cannot mean `read`. Whether a tool mutates the
                // provider's system of record decides who holds the entity's
                // write authority, and a tool that mutates but says nothing
                // would hand that authority to a local table the provider
                // never sees.
                None => anyhow::bail!(
                    "sidecar tool '{name}' declares no `effect:` — every tool must classify \
                     itself as read|idempotent|keyed|once_only. A tool left unclassified is \
                     read by default, and if it in fact writes, the entity gets a LOCAL write \
                     authority and those writes land in the mirror table instead of reaching \
                     the provider."
                ),
                Some(ToolEffect::Read) if tool.is_write_shaped() => anyhow::bail!(
                    "sidecar tool '{name}' is `effect: read` but declares write metadata \
                     (affected_fields/undo) — one of the two is wrong"
                ),
                Some(ToolEffect::Keyed) if tool.key_param.is_none() => anyhow::bail!(
                    "sidecar tool '{name}' is `effect: keyed` but declares no `key_param:` — name \
                     the tool argument that carries the idempotency key"
                ),
                _ => {}
            }
            if let Some(outcome) = &tool.outcome {
                if outcome.proven.is_empty() {
                    anyhow::bail!(
                        "sidecar tool '{name}' declares `outcome:` with no `proven:` values — \
                         nothing could ever count as delivery"
                    );
                }
                if let Some(clash) = outcome.proven.iter().find(|p| outcome.unproven.contains(p)) {
                    anyhow::bail!(
                        "sidecar tool '{name}' lists outcome value '{clash}' as BOTH proven and \
                         unproven"
                    );
                }
            }
        }
        Ok(())
    }

    /// Who serves writes for `entity_key`: the connector when it declares a
    /// mutating tool against that entity, otherwise the local mirror table.
    ///
    /// Tool→entity resolution mirrors `McpOperationProvider`'s: an explicit
    /// `entity:` on the tool, else the sidecar's default entity.
    pub fn write_ownership(&self, entity_key: &str) -> WriteOwnership {
        let claimed = self.tools.values().any(|tool| {
            let target = tool
                .entity
                .as_deref()
                .unwrap_or_else(|| self.default_entity());
            target == entity_key && tool.mutates()
        });
        if claimed {
            WriteOwnership::Connector
        } else {
            WriteOwnership::LocalMirror
        }
    }

    pub fn default_entity(&self) -> &str {
        self.entities
            .keys()
            .next()
            .map(|s| s.as_str())
            .expect("sidecar must have at least one entity")
    }

    /// Whether this sidecar declares any tool that mutates the provider's
    /// system of record.
    ///
    /// A connection with none has no dispatchable operation: everything it can
    /// do is on its read path, so a provider built for it carries no
    /// descriptors and refuses every dispatch
    /// (`McpOperationProvider::read_only`).
    pub fn declares_a_write(&self) -> bool {
        self.tools.values().any(|tool| tool.mutates())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome_sidecar(extra: &str) -> anyhow::Result<McpSidecar> {
        McpSidecar::from_yaml(&format!(
            r#"
entities:
  session:
    id_column: id
tools:
  send_message:
    entity: session
    effect: once_only
    undo:
      reversible: false
    outcome:
      field: outcome
{extra}
"#
        ))
    }

    fn verdict(response: serde_json::Value) -> AckVerdict {
        let sidecar = outcome_sidecar("      proven: [delivered]\n      unproven: [unconfirmed]")
            .expect("valid outcome declaration");
        sidecar.tools["send_message"]
            .outcome
            .as_ref()
            .expect("declared")
            .classify("send_message", &holon_api::Value::from(response))
    }

    #[test]
    fn a_proven_outcome_value_is_proof_of_delivery() {
        assert_eq!(
            verdict(serde_json::json!({"outcome": "delivered"})),
            AckVerdict::Proven
        );
    }

    /// The headline: a SUCCESSFUL response the provider labels unproven must
    /// not be read as delivery, and the disclosure must quote its word.
    #[test]
    fn a_declared_unproven_outcome_is_not_proof_of_delivery() {
        let AckVerdict::Unproven { detail } =
            verdict(serde_json::json!({"outcome": "unconfirmed"}))
        else {
            panic!("`unconfirmed` must not classify as proven")
        };
        assert!(detail.contains("unconfirmed"), "got: {detail}");
    }

    /// An outcome word the declaration does not know is disclosed as unproven,
    /// never silently defaulted into success.
    #[test]
    fn an_unknown_outcome_value_is_not_proof_of_delivery() {
        let AckVerdict::Unproven { detail } = verdict(serde_json::json!({"outcome": "who_knows"}))
        else {
            panic!("an unknown outcome word must not classify as proven")
        };
        assert!(detail.contains("who_knows"), "got: {detail}");
    }

    /// A response missing the declared field means the sidecar and the provider
    /// disagree — that is a reason to doubt delivery, not to assume it.
    #[test]
    fn a_missing_outcome_field_is_not_proof_of_delivery() {
        let AckVerdict::Unproven { detail } = verdict(serde_json::json!({"ok": true})) else {
            panic!("a missing outcome field must not classify as proven")
        };
        assert!(detail.contains("outcome"), "got: {detail}");
    }

    #[test]
    fn an_outcome_declaration_with_no_proven_values_is_a_loud_config_error() {
        let err = outcome_sidecar("      proven: []").unwrap_err().to_string();
        assert!(err.contains("no `proven:` values"), "got: {err}");
    }

    #[test]
    fn an_outcome_value_that_is_both_proven_and_unproven_is_a_loud_config_error() {
        let err = outcome_sidecar("      proven: [delivered]\n      unproven: [delivered]")
            .unwrap_err()
            .to_string();
        assert!(err.contains("BOTH proven and unproven"), "got: {err}");
    }

    #[test]
    fn parse_valid_precondition() {
        let p = RhaiPrecondition::parse("completed == false").unwrap();
        assert_eq!(p.0, "completed == false");
    }

    #[test]
    fn parse_invalid_precondition() {
        let err = RhaiPrecondition::parse("if {{{").unwrap_err();
        assert!(err.contains("invalid Rhai precondition"));
    }

    #[test]
    fn deserialize_sidecar_yaml() {
        let yaml = r#"
entities:
  todoist_tasks:
    short_name: task
    id_column: id

tools:
  complete-tasks:
    entity: todoist_tasks
    affected_fields: [completed]
    precondition: "completed == false"
  update-tasks:
    entity: todoist_tasks
    affected_fields: [content, description]
"#;
        let sidecar: McpSidecar = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(sidecar.entities.len(), 1);
        assert_eq!(sidecar.tools.len(), 2);
        assert!(sidecar.tools["complete-tasks"].precondition.is_some());
    }

    /// A by-name context fill is not accepted: a sidecar that still declares
    /// one fails the load, naming the field and the file.
    #[test]
    fn a_sidecar_declaring_triggered_by_fails_the_load() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            file.path(),
            r#"
entities:
  todoist_tasks:
    short_name: task
tools:
  complete-tasks:
    entity: todoist_tasks
    triggered_by:
      - { from: completed, provides: [ids] }
"#,
        )
        .unwrap();
        let err = format!("{:#}", McpSidecar::load(file.path()).unwrap_err());
        assert!(err.contains("`triggered_by`"), "{err}");
        assert!(err.contains(&file.path().display().to_string()), "{err}");
    }

    #[test]
    fn deserialize_undo_config() {
        let yaml = r#"
entities:
  todoist_tasks:
    short_name: task
    id_column: id

tools:
  update-tasks:
    entity: todoist_tasks
    affected_fields: [content, description]
    undo:
      tool: update-tasks
      capture: [content, description]
  complete-tasks:
    entity: todoist_tasks
    undo:
      reversible: false
  find-tasks:
    entity: todoist_tasks
"#;
        let sidecar: McpSidecar = serde_yaml::from_str(yaml).unwrap();

        let update = &sidecar.tools["update-tasks"];
        match update.undo.as_ref().unwrap() {
            UndoConfig::Mirror { tool, capture } => {
                assert_eq!(tool, "update-tasks");
                assert_eq!(capture, &["content", "description"]);
            }
            other => panic!("expected Mirror, got {:?}", other),
        }

        let complete = &sidecar.tools["complete-tasks"];
        match complete.undo.as_ref().unwrap() {
            UndoConfig::Irreversible { reversible } => assert!(!reversible),
            other => panic!("expected Irreversible, got {:?}", other),
        }

        assert!(sidecar.tools["find-tasks"].undo.is_none());
    }

    #[test]
    fn invalid_precondition_fails_deserialization() {
        let yaml = r#"
entities:
  todoist_tasks:
    short_name: task
    id_column: id
tools:
  bad-op:
    precondition: "if {{{"
"#;
        let result: Result<McpSidecar, _> = serde_yaml::from_str(yaml);
        assert!(result.is_err());
    }

    #[test]
    fn deserialize_resource_sync_config() {
        let yaml = r#"
entities:
  session:
    short_name: session
    id_column: id
    sync:
      list_resource: "claude-history://projects/{project_id}/sessions"
      uri_params:
        project_id: "-Users-martin-Workspaces-pkm-holon"
"#;
        let sidecar: McpSidecar = serde_yaml::from_str(yaml).unwrap();
        let sync = sidecar.entities["session"].sync.as_ref().unwrap();
        assert!(sync.list_tool.is_none());
        assert_eq!(
            sync.list_resource.as_deref(),
            Some("claude-history://projects/{project_id}/sessions")
        );
        assert_eq!(
            sync.uri_params["project_id"],
            "-Users-martin-Workspaces-pkm-holon"
        );

        let strategy = sync.into_strategy().unwrap();
        assert_eq!(
            strategy.subscribe_uri(),
            Some("claude-history://projects/-Users-martin-Workspaces-pkm-holon/sessions")
        );
    }

    #[test]
    fn deserialize_tool_sync_config() {
        let yaml = r#"
entities:
  task:
    short_name: task
    id_column: id
    sync:
      list_tool: get-tasks
      extract_path: tasks
      list_params:
        project_id: "123"
"#;
        let sidecar: McpSidecar = serde_yaml::from_str(yaml).unwrap();
        let sync = sidecar.entities["task"].sync.as_ref().unwrap();
        assert_eq!(sync.list_tool.as_deref(), Some("get-tasks"));
        assert_eq!(sync.extract_path.as_deref(), Some("tasks"));
        assert!(sync.list_resource.is_none());

        let strategy = sync.into_strategy().unwrap();
        assert!(strategy.subscribe_uri().is_none());
    }

    #[test]
    fn sync_config_neither_tool_nor_resource_fails() {
        let yaml = r#"
entities:
  bad:
    short_name: bad
    id_column: id
    sync:
      list_params: {}
"#;
        let sidecar: McpSidecar = serde_yaml::from_str(yaml).unwrap();
        let sync = sidecar.entities["bad"].sync.as_ref().unwrap();
        let result = sync.into_strategy();
        assert!(result.is_err());
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("list_tool or list_resource")
        );
    }

    #[test]
    fn minimal_sidecar_entry_defaults() {
        let yaml = r#"
entities:
  session:
    sync:
      list_resource: "history://sessions"
"#;
        let sidecar: McpSidecar = serde_yaml::from_str(yaml).unwrap();
        let entity = &sidecar.entities["session"];
        assert_eq!(entity.short_name_or("session"), "session");
        assert_eq!(entity.id_column_or_default(), "id");
        assert!(entity.schema.is_empty());
        assert!(entity.sync.is_some());
    }

    #[test]
    fn parse_sync_interval_forms() {
        let yaml = r#"
entities:
  session:
    sync:
      list_resource: "history://sessions"
      interval: 60
  message:
    sync:
      list_resource: "history://messages"
      interval: "5m"
"#;
        let sidecar: McpSidecar = serde_yaml::from_str(yaml).unwrap();
        let session = sidecar.entities["session"].sync.as_ref().unwrap();
        assert_eq!(
            session.interval.unwrap().duration(),
            std::time::Duration::from_secs(60)
        );
        let message = sidecar.entities["message"].sync.as_ref().unwrap();
        assert_eq!(
            message.interval.unwrap().duration(),
            std::time::Duration::from_secs(300)
        );
    }

    #[test]
    fn parse_sync_interval_absent_is_none() {
        let yaml = r#"
entities:
  session:
    sync:
      list_resource: "history://sessions"
"#;
        let sidecar: McpSidecar = serde_yaml::from_str(yaml).unwrap();
        assert!(
            sidecar.entities["session"]
                .sync
                .as_ref()
                .unwrap()
                .interval
                .is_none()
        );
    }

    #[test]
    fn invalid_sync_interval_fails_deserialization() {
        for bad in ["\"5 fortnights\"", "\"abc\"", "0", "\"0s\""] {
            let yaml = format!(
                r#"
entities:
  session:
    sync:
      list_resource: "history://sessions"
      interval: {bad}
"#
            );
            let result: Result<McpSidecar, _> = serde_yaml::from_str(&yaml);
            assert!(result.is_err(), "interval {bad} should fail to parse");
        }
    }

    #[test]
    fn parse_views_section() {
        let yaml = r#"
entity_prefix: "cc_"
entities:
  session:
    sync:
      list_resource: "history://sessions"
views:
  - name: session_status
    sql: "SELECT session_id, MAX(ts) AS last_ts FROM cc_message GROUP BY session_id"
"#;
        let sidecar: McpSidecar = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(sidecar.views.len(), 1);
        assert_eq!(sidecar.views[0].name, "session_status");
        assert!(sidecar.views[0].sql.starts_with("SELECT session_id"));
        // entity_prefix applies to view names the same way it does to tables
        assert_eq!(
            sidecar.prefixed_name(&sidecar.views[0].name).table_name(),
            "cc_session_status"
        );
    }

    fn sidecar_with_view(view: &str) -> anyhow::Result<McpSidecar> {
        McpSidecar::from_yaml(&format!(
            "entity_prefix: \"cc_\"\nentities:\n  session:\n    sync:\n      list_resource: \
             \"history://sessions\"\nviews:\n{view}"
        ))
    }

    #[test]
    fn a_view_that_reads_the_clock_names_its_grain() {
        let sidecar = sidecar_with_view(
            "  - name: recent\n    clock: minute\n    sql: \"SELECT m.id FROM cc_session m JOIN \
             clock c ON c.grain = 'minute'\"\n",
        )
        .unwrap();
        assert_eq!(
            sidecar.clock_grains(),
            vec![holon_api::clock::Grain::Minute]
        );

        let err = sidecar_with_view(
            "  - name: recent\n    sql: \"SELECT m.id FROM cc_session m JOIN clock c ON c.grain \
             = 'minute'\"\n",
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("declares no `clock:` grain"),
            "{err:#}"
        );

        let err = sidecar_with_view(
            "  - name: recent\n    clock: hour\n    sql: \"SELECT m.id FROM cc_session m JOIN \
             clock c ON c.grain = 'minute'\"\n",
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("names the clock row 'hour'"),
            "{err:#}"
        );

        let err = sidecar_with_view(
            "  - name: plain\n    clock: hour\n    sql: \"SELECT id FROM cc_session\"\n",
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("does not read `clock`"),
            "{err:#}"
        );
    }

    #[test]
    fn views_absent_is_empty() {
        let yaml = r#"
entities:
  session:
    sync:
      list_resource: "history://sessions"
"#;
        let sidecar: McpSidecar = serde_yaml::from_str(yaml).unwrap();
        assert!(sidecar.views.is_empty());
    }

    #[test]
    fn pascal_case_conversion() {
        assert_eq!(super::pascal_case("todoist_task"), "TodoistTask");
        assert_eq!(super::pascal_case("my-entity"), "MyEntity");
        assert_eq!(super::pascal_case("simple"), "Simple");
        assert_eq!(super::pascal_case("a_b_c"), "ABC");
    }

    #[test]
    fn to_type_definition_sets_graph_label_and_primary_key() {
        let yaml = r#"
entities:
  email:
    short_name: mail
    id_column: msg_id
    schema:
      - name: msg_id
        sql_type: TEXT
        primary_key: true
        indexed: true
      - name: subject
        sql_type: TEXT
      - name: read
        sql_type: INTEGER
        nullable: true
"#;
        let sidecar: McpSidecar = serde_yaml::from_str(yaml).unwrap();
        let td = sidecar.entities["email"]
            .to_type_definition("email", "test-provider", WriteOwnership::Connector)
            .expect("should produce TypeDefinition");
        assert_eq!(td.name, "email");
        assert_eq!(td.primary_key.as_str(), "msg_id");
        assert_eq!(td.graph_label.as_deref(), Some("Email"));
        assert_eq!(
            td.fields
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
            ["msg_id", "subject", "read", "properties", "property_kinds"],
            "the authored columns keep their order, and the engine's `_provenance` stamp gains a \
             home the sidecar never has to spell"
        );
        assert_eq!(td.fields[0].name, "msg_id");
        assert!(!td.fields[0].nullable);
        assert!(td.fields[2].nullable);

        // The connector is named ON the definition: consumers decide whether a
        // type's writes are theirs to serve from this, and a type that lost the
        // name reads as locally owned.
        assert_eq!(td.owning_integration(), Some("test-provider"));
    }

    /// The overflow pair is one unit, so half of it is a config error rather
    /// than something to complete: the missing half would be appended beside
    /// the declared one and the table would carry two columns of one name.
    #[test]
    fn a_schema_declaring_half_the_overflow_pair_is_refused_at_load() {
        let yaml = r#"
entities:
  thing:
    schema:
      - name: id
        sql_type: TEXT
        primary_key: true
      - name: property_kinds
        sql_type: TEXT
        value_kind: overflow_property_kinds
"#;
        let err =
            McpSidecar::from_yaml(yaml).expect_err("half an overflow pair must not load silently");
        let msg = err.to_string();
        assert!(
            msg.contains("thing") && msg.contains("properties") && msg.contains("property_kinds"),
            "the refusal must name the entity and both columns of the pair, got: {msg}"
        );
    }

    /// A column named like the overflow bag must BE the overflow bag. Left
    /// alone it parses as an ordinary column, which the engine's stamp then has
    /// to share, and the boot-time write-authority derivation refuses the type
    /// by panicking — a whole-app crash for a sidecar author who never touched
    /// Holon internals.
    #[test]
    fn a_plain_column_named_like_the_overflow_bag_is_refused_at_load() {
        let yaml = r#"
entities:
  thing:
    schema:
      - name: id
        sql_type: TEXT
        primary_key: true
      - name: properties
        sql_type: TEXT
"#;
        let err = McpSidecar::from_yaml(yaml)
            .expect_err("a plain column named `properties` must not load silently");
        let msg = err.to_string();
        assert!(
            msg.contains("thing")
                && msg.contains("properties")
                && msg.contains("overflow_properties"),
            "the refusal must name the entity, the column and the kind it must declare, got: \
             {msg}"
        );
    }

    /// A sidecar that spells the pair out itself keeps exactly what it
    /// authored.
    #[test]
    fn a_sidecar_declared_overflow_pair_is_left_as_authored() {
        let yaml = r#"
entities:
  thing:
    schema:
      - name: id
        sql_type: TEXT
        primary_key: true
      - name: properties
        sql_type: TEXT
        value_kind: overflow_properties
      - name: property_kinds
        sql_type: TEXT
        value_kind: overflow_property_kinds
"#;
        let sidecar = McpSidecar::from_yaml(yaml).expect("a fully declared pair loads");
        let td = sidecar.entities["thing"]
            .to_type_definition("thing", "test-provider", WriteOwnership::Connector)
            .expect("should produce TypeDefinition");
        assert_eq!(
            td.fields
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
            ["id", "properties", "property_kinds"],
            "an authored pair is neither duplicated nor reordered"
        );
    }

    /// `to_type_definition` is total: whatever an `EntityConfig` reaches it
    /// with, the fields it returns name distinct columns, because each one
    /// becomes a column of the mirror table's `CREATE TABLE`.
    #[test]
    fn to_type_definition_never_repeats_a_column_name() {
        let config: EntityConfig = serde_yaml::from_str(
            "schema:\n  - name: id\n    sql_type: TEXT\n    primary_key: true\n  - name: \
             property_kinds\n    sql_type: TEXT\n    value_kind: overflow_property_kinds\n",
        )
        .expect("an entity config parses on its own");
        let td = config
            .to_type_definition("thing", "test-provider", WriteOwnership::Connector)
            .expect("should produce TypeDefinition");
        let mut names: Vec<&str> = td.fields.iter().map(|f| f.name.as_str()).collect();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(
            names.len(),
            total,
            "a repeated column name makes the mirror table's CREATE TABLE invalid; got {:?}",
            td.fields
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>()
        );
    }

    /// The classification decides who holds the entity's write authority, so an
    /// undeclared tool cannot be quietly read: a tool that in fact writes would
    /// leave the entity with a LOCAL authority and send its writes to the
    /// mirror table.
    #[test]
    fn a_tool_without_an_effect_declaration_is_refused_at_load() {
        let yaml = "entities:\n  x:\n    short_name: x\ntools:\n  do-something:\n    entity: x\n";
        let err = McpSidecar::from_yaml(yaml)
            .expect_err("a tool that classifies nothing must not load silently");
        let msg = err.to_string();
        assert!(
            msg.contains("do-something") && msg.contains("read|idempotent|keyed|once_only"),
            "the refusal must name the tool and the vocabulary, got: {msg}"
        );
    }

    #[test]
    fn a_read_tool_carrying_write_metadata_is_refused_at_load() {
        let yaml = "entities:\n  x:\n    short_name: x\ntools:\n  do-something:\n    entity: x\n    \
                    effect: read\n    affected_fields: [a]\n";
        let err = McpSidecar::from_yaml(yaml)
            .expect_err("`effect: read` and write metadata contradict each other");
        assert!(
            err.to_string().contains("do-something"),
            "the refusal must name the tool, got: {err}"
        );
    }

    /// Every sidecar the app bundles must survive its own validation — a
    /// shipped file that cannot load is an integration that silently never
    /// connects.
    #[test]
    fn every_bundled_sidecar_loads() {
        for bundled in crate::BUNDLED_SIDECARS {
            McpSidecar::from_yaml(bundled.yaml).unwrap_or_else(|e| {
                panic!(
                    "bundled sidecar '{}' does not load: {e:#}",
                    bundled.provider
                )
            });
        }
    }

    /// Every entity of every shipped sidecar must survive the round trip
    /// through its canonical name. A key containing `_`, or a sidecar carrying
    /// an `entity_prefix`, is exactly where the two spellings diverge — and the
    /// consumer that cannot get back reads a default instead of failing.
    #[test]
    fn every_bundled_entity_round_trips_through_its_canonical_name() {
        for bundled in crate::BUNDLED_SIDECARS {
            let sidecar = McpSidecar::from_yaml(bundled.yaml)
                .unwrap_or_else(|e| panic!("bundled sidecar '{}': {e:#}", bundled.provider));
            for key in sidecar.entities.keys() {
                let canonical = sidecar.prefixed_name(key);
                let back = sidecar.entity_key_of(&canonical).unwrap_or_else(|e| {
                    panic!(
                        "'{}' entity '{key}' → '{}' does not resolve back: {e:#}",
                        bundled.provider,
                        canonical.as_str()
                    )
                });
                assert_eq!(back, key, "'{}' entity '{key}'", bundled.provider);
            }
        }
    }

    /// `_` and `-` are the same character to `EntityName`, so two keys that
    /// differ only there are one entity — and `entity_key_of` would answer with
    /// whichever the map happened to hold.
    #[test]
    fn two_entity_keys_that_canonicalize_alike_are_refused_at_load() {
        let err = McpSidecar::from_yaml(
            "entities:\n  pending_question:\n    short_name: a\n  pending-question:\n    \
             short_name: b\n",
        )
        .expect_err("two keys folding to one canonical name must not load");
        let msg = err.to_string();
        // The canonical name is `pending-question`, so a message that only
        // interpolated THAT would satisfy a `contains` for either spelling.
        // Assert the pair phrase, which only naming both raw keys produces.
        assert!(
            msg.contains("'pending-question' and 'pending_question'"),
            "the refusal must name both raw keys as the colliding pair, got: {msg}"
        );
        assert!(
            msg.contains("canonicalized ('pending-question')"),
            "the refusal must name the canonical form they share, got: {msg}"
        );
    }

    #[test]
    fn a_canonical_name_from_another_sidecar_is_refused() {
        let sidecar = McpSidecar::from_yaml(
            "entity_prefix: cc_\nentities:\n  live_session:\n    short_name: s\n",
        )
        .expect("yaml parses");
        let foreign = holon_api::EntityName::new("gmail_message");
        let err = sidecar
            .entity_key_of(&foreign)
            .expect_err("a name carrying another connector's prefix names nothing here");
        assert!(
            err.to_string().contains("gmail-message"),
            "the refusal must name the entity it was given, got: {err}"
        );
    }

    #[test]
    fn writes_policy_defaults_to_disabled() {
        let yaml = "entities:\n  x:\n    short_name: x\n";
        let sidecar = McpSidecar::from_yaml(yaml).unwrap();
        assert_eq!(sidecar.writes, WritesPolicy::Disabled);
    }

    #[test]
    fn parses_writes_and_effect() {
        let yaml = r#"
writes: enabled
entities:
  x:
    short_name: x
tools:
  set-thing:
    entity: x
    effect: idempotent
    affected_fields: [thing]
  send-thing:
    entity: x
    effect: keyed
    key_param: idempotency_key
"#;
        let sidecar = McpSidecar::from_yaml(yaml).unwrap();
        assert_eq!(sidecar.writes, WritesPolicy::Enabled);
        assert_eq!(
            sidecar.tools["set-thing"].effect,
            Some(ToolEffect::Idempotent)
        );
        assert_eq!(sidecar.tools["send-thing"].effect, Some(ToolEffect::Keyed));
    }

    #[test]
    fn write_shaped_tool_without_effect_fails_loud() {
        let yaml = r#"
entities:
  x:
    short_name: x
tools:
  set-thing:
    entity: x
    affected_fields: [thing]
"#;
        let err = McpSidecar::from_yaml(yaml).unwrap_err().to_string();
        assert!(
            err.contains("set-thing") && err.contains("effect"),
            "config error must name the tool and demand an effect, got: {err}"
        );
    }

    #[test]
    fn keyed_tool_without_key_param_fails_loud() {
        let yaml = r#"
entities:
  x:
    short_name: x
tools:
  send-thing:
    entity: x
    effect: keyed
"#;
        let err = McpSidecar::from_yaml(yaml).unwrap_err().to_string();
        assert!(
            err.contains("send-thing") && err.contains("key_param"),
            "config error must demand a key_param, got: {err}"
        );
    }

    fn strategy_error(sync_yaml: &str) -> String {
        let yaml = format!(
            r#"
entities:
  x:
    id_column: id
    schema:
      - {{ name: id, sql_type: TEXT, primary_key: true }}
    sync:
{sync_yaml}
tools: {{}}
"#
        );
        let sidecar = McpSidecar::from_yaml(&yaml).expect("sidecar parses");
        sidecar.entities["x"]
            .sync
            .as_ref()
            .expect("sync present")
            .into_strategy()
            .err()
            .map(|e| e.to_string())
            .expect("this sync config must be refused")
    }

    /// A page cursor and a sync token have opposite lifetimes, so a config
    /// declaring both has not decided which it means.
    #[test]
    fn paginate_and_cursor_together_fail_loud() {
        let err = strategy_error(
            "      list_tool: t\n      extract_path: rows\n      paginate: { request_param: c, \
             response_field: n }\n      cursor: { request_param: c, response_field: n }",
        );
        assert!(
            err.contains("paginate") && err.contains("cursor"),
            "the refusal must name both keys, got: {err}"
        );
    }

    /// A resource sync reads one URI whole; silently dropping a declared
    /// `paginate` would truncate the replica with no error.
    #[test]
    fn tool_only_keys_on_a_resource_sync_fail_loud() {
        let err = strategy_error(
            "      list_resource: \"x://all\"\n      paginate: { request_param: c, \
             response_field: n }",
        );
        assert!(
            err.contains("paginate") && err.contains("x://all"),
            "the refusal must name the dropped key and the resource, got: {err}"
        );
    }
}
