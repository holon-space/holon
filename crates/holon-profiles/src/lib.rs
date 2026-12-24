//! @c4 component
//! @c4 layer Core
//! Pattern: Strategy
//! @c4 uses holon-api "shared value & operation types" "Rust"
//! @c4 uses holon-expr "compiled Rhai expressions" "Rust"
//!
//! EntityProfile system: per-entity, per-row render + operation resolution.
//!
//! Each entity (e.g., "block") can have a profile that defines:
//! - Computed fields (Rhai expressions evaluated from row data)
//! - A default render expression + operations
//! - Conditional variants that override rendering based on row data
//!
//! Profile blocks are org blocks with an `entity_profile_for` property.
//! Block content is YAML using the `= ` prefix convention from petri.rs
//! for Rhai expressions.
//!
//! NOTE: Rhai ASTs are !Send+!Sync, so EntityProfile stores source strings
//! and compiles on-demand during resolution. Compilation is fast for small
//! expressions (<1µs each).

mod invariants;
mod profile_computed_override;
mod profile_scope;
mod profile_write_targets;
pub mod trust;
pub mod type_registry;
pub mod vault_profiles;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use futures_signals::signal_map::SignalMapExt;
use holon_api::CompiledExpr;
use holon_api::EntityName;
use holon_api::StorageEntity;
use holon_api::Value;
use holon_api::live_data::LiveData;
use holon_api::predicate::Predicate;
use holon_api::render_types::OperationDescriptor;
use holon_api::render_types::RenderExpr;
use holon_api::render_types::RenderVariant;
use holon_api::row_id;
pub use invariants::ConstantRepair;
pub use invariants::DeclaredInvariant;
pub use invariants::InvariantName;
pub use invariants::OnViolation;
pub use profile_computed_override::TypedComputedFieldOverride;
pub use profile_computed_override::check_profile_computed_overrides;
pub use profile_scope::check_profile_scope;
pub use profile_write_targets::check_profile_write_targets;
use rhai::Engine as RhaiEngine;
pub use trust::OriginClass;
pub use trust::TrustDecision;
pub use trust::TrustPolicy;
pub use trust::TrustPolicyParseError;
pub use trust::TrustRule;
pub use type_registry::TableName;
pub use type_registry::TypeRegistry;
pub use type_registry::VAULT_PROFILE_HOME;
pub use type_registry::VaultProfileAdmission;
pub use type_registry::VaultProfileClaims;
pub use type_registry::create_default_registry;
pub use type_registry::type_profiles_from_registry;

/// Variables that are frontend-local (UI state), not data-dependent.
/// Conditions referencing only these variables are extracted as `Predicate`
/// for instant frontend-side switching without a backend round-trip.
const UI_STATE_VARIABLES: &[&str] = &[
    "is_focused",
    "is_expanded",
    "view_mode",
    // Render-context flag set by tree-builder `rules:` overrides (e.g.
    // `role: "page_title"`); merged into ui_state by `pick_active_variant`.
    // Classifying it as data would drop the variant at resolve time (rows
    // have no `role` column).
    "role",
    // Container-query inputs: refined per subtree during render interpretation.
    "available_width_px",
    "available_height_px",
    "available_width_physical_px",
    "available_height_physical_px",
    // Global viewport: emitted by `UiState::context_for` for a block that no
    // container-query refinement has reached.
    "viewport_width_px",
    "viewport_height_px",
    "viewport_width_physical_px",
    "viewport_height_physical_px",
    "scale_factor",
];

/// Map of entity name → live collection for Rhai lookup functions. Every row
/// has the three columns `id`, `parent_id` and `source_language`.
pub type LiveEntities = HashMap<EntityName, Arc<LiveData<StorageEntity>>>;

/// A live entity backing the bundled `block` profile's lookup-dependent
/// computed fields (`has_query_source`, `is_program`): source blocks of a
/// fixed language set, keyed by `parent_id`.
///
/// The single seat for both storage arms — a Turso session feeds it from a CDC
/// matview over [`sql_predicate`](Self::sql_predicate), a Loro-only session
/// from a block snapshot via
/// [`live_data_from_blocks`](Self::live_data_from_blocks), and the PBT oracle
/// mirrors it the same way — so a language added here reaches every one of
/// them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveEntitySpec {
    /// `query_source(id)` — "does block `id` own a query-source child?"
    QuerySource,
    /// `rule_sibling(parent_id)` — "does that block own a rule-head child?"
    /// The retired `action` language counts: its trigger must stay hidden
    /// while it surfaces its deprecation.
    RuleSibling,
}

impl LiveEntitySpec {
    pub const ALL: &'static [LiveEntitySpec] = &[Self::QuerySource, Self::RuleSibling];

    /// The Rhai lookup function's name.
    pub fn entity_name(self) -> EntityName {
        match self {
            Self::QuerySource => EntityName::new("query_source"),
            Self::RuleSibling => EntityName::new("rule_sibling"),
        }
    }

    /// The source languages whose blocks populate this entity — the one
    /// definition both the SQL predicate and [`matches`](Self::matches) derive
    /// from.
    pub fn languages(self) -> Vec<holon_api::SourceLanguage> {
        use holon_api::SourceLanguage;
        match self {
            Self::QuerySource => holon_api::QueryLanguage::ALL
                .iter()
                .copied()
                .map(SourceLanguage::Query)
                .collect(),
            Self::RuleSibling => vec![SourceLanguage::HolonRule, SourceLanguage::LegacyAction],
        }
    }

    pub fn matches(self, language: &holon_api::SourceLanguage) -> bool {
        self.languages().contains(language)
    }

    /// The `WHERE` clause selecting this entity's rows out of a block table —
    /// a plain filtered read, no self-join and no chained matview.
    pub fn sql_predicate(self) -> String {
        let langs: Vec<String> = self.languages().iter().map(|l| format!("'{l}'")).collect();
        format!(
            "content_type = 'source' AND source_language IN ({})",
            langs.join(", ")
        )
    }

    /// Build this entity's collection from an in-memory block set — the
    /// CDC-free counterpart of the matview, projected to the same three
    /// columns and keyed by `parent_id`.
    pub fn live_data_from_blocks<'a>(
        self,
        blocks: impl IntoIterator<Item = &'a holon_api::block::Block>,
    ) -> Arc<LiveData<StorageEntity>> {
        let rows: Vec<StorageEntity> = blocks
            .into_iter()
            .filter(|b| b.content_type == holon_api::ContentType::Source)
            .filter_map(|b| b.source_language.as_ref().map(|lang| (b, lang)))
            .filter(|(_, lang)| self.matches(lang))
            .map(|(b, lang)| {
                HashMap::from([
                    (Arc::from("id"), Value::String(b.id.as_str().to_string())),
                    (
                        Arc::from("parent_id"),
                        Value::String(b.parent_id.as_str().to_string()),
                    ),
                    (
                        Arc::from("source_language"),
                        Value::String(lang.to_string()),
                    ),
                ])
            })
            .collect();

        LiveData::new(
            rows,
            |row| {
                row.get("parent_id")
                    .and_then(|v| v.as_string())
                    .map(|s| s.to_string())
                    .ok_or_else(|| anyhow::anyhow!("source-block row missing 'parent_id'"))
            },
            |row| Ok(row.clone()),
        )
    }
}

// ---------------------------------------------------------------------------
// Core types live in holon-api and are re-exported here. This crate holds the
// profile sources: YAML/org parsing below and the LiveData-backed
// ProfileResolver.
// ---------------------------------------------------------------------------

pub use holon_api::ComputedTier;
pub use holon_api::entity_profile::CompiledComputedField;
pub use holon_api::entity_profile::EntityProfile;
pub use holon_api::entity_profile::ProfileCache;
pub use holon_api::entity_profile::ProfileResolving;
pub use holon_api::entity_profile::RowVariant;
pub use holon_api::entity_profile::StoredProfile;
pub use holon_api::entity_profile::StoredVariant;
pub use holon_api::entity_profile::VirtualChildConfig;
pub use holon_api::entity_profile::value_to_dynamic;
pub use holon_api::render_types::RenderProfile;

// ---------------------------------------------------------------------------
// YAML parsing
// ---------------------------------------------------------------------------

/// Parse a render expression from text.
///
/// Uses the Rhai-based render DSL parser. Accepts both Rhai syntax and JSON.
pub fn parse_render_text(text: &str) -> Result<RenderExpr> {
    holon_api::render_dsl::parse_render_dsl(text)
}

/// Profile data deserialized from YAML. Also the shared intermediate
/// representation for both bundled YAML and org-embedded profiles — passed
/// to `TypeRegistry::apply_parsed_profile` or converted to `EntityProfile`
/// via `to_entity_profile()`.
///
/// Computed field values have the `= ` prefix stripped and are validated at
/// parse time by `parse_profile_yaml`.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParsedProfile {
    pub entity_name: String,
    #[serde(default)]
    pub computed: BTreeMap<String, ComputedFieldDecl>,
    #[serde(default)]
    pub variants: Vec<holon_api::ProfileVariant>,
    #[serde(default)]
    pub virtual_child: Option<VirtualChildConfig>,
    /// Parsed from `invariants:` by [`parse_profile_yaml`]; never read from
    /// YAML directly.
    #[serde(skip)]
    pub invariants: Vec<DeclaredInvariant>,
    #[serde(default, rename = "invariants")]
    invariants_declared: BTreeMap<String, invariants::InvariantRepr>,
}

/// A computed field as declared in profile YAML. Written either as the bare
/// expression — which takes the default tier — or as a mapping that names the
/// tier explicitly:
///
/// ```yaml
/// computed:
///   is_task: 'task_state != ()'
///   display_name:
///     tier: computed_persisted
///     expr: 'role + " — " + email'
/// ```
#[derive(Debug, Clone)]
pub struct ComputedFieldDecl {
    pub expr: String,
    pub tier: ComputedTier,
}

impl<'de> serde::Deserialize<'de> for ComputedFieldDecl {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Dispatch on the YAML shape, so a malformed mapping names its bad
        // key instead of serde's untagged-enum message.
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Tiered {
            expr: String,
            #[serde(default)]
            tier: ComputedTier,
        }
        struct DeclVisitor;
        impl<'de> serde::de::Visitor<'de> for DeclVisitor {
            type Value = ComputedFieldDecl;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str(
                    "a computed field: an expression string, or `{ expr: <string>, tier: \
                     computed_persisted | computed_live }`",
                )
            }
            fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<ComputedFieldDecl, E> {
                Ok(ComputedFieldDecl {
                    expr: s.to_string(),
                    tier: ComputedTier::default(),
                })
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<ComputedFieldDecl, A::Error> {
                let Tiered { expr, tier } = serde::Deserialize::deserialize(
                    serde::de::value::MapAccessDeserializer::new(map),
                )?;
                Ok(ComputedFieldDecl { expr, tier })
            }
        }
        deserializer.deserialize_any(DeclVisitor)
    }
}

/// Parse a YAML entity profile into a `ParsedProfile`.
///
/// Strips `= ` prefix from computed field expressions and validates they
/// compile. Variant conditions are already compiled at the serde boundary.
pub fn parse_profile_yaml(yaml_content: &str) -> Result<ParsedProfile> {
    let mut profile: ParsedProfile =
        serde_yaml::from_str(yaml_content).context("Invalid YAML in entity profile")?;

    profile.invariants = invariants::parse_invariants(
        &profile.entity_name,
        std::mem::take(&mut profile.invariants_declared),
    )?;

    let engine = RhaiEngine::new();
    for (name, decl) in profile.computed.iter_mut() {
        decl.expr = strip_rhai_prefix(&decl.expr);
        CompiledExpr::compile(&engine, decl.expr.as_str())
            .map_err(|e| anyhow::anyhow!("Failed to compile computed field '{name}': {e}"))?;
    }

    Ok(profile)
}

/// Parse a YAML entity profile block into an EntityProfile.
///
/// Convenience wrapper around `parse_profile_yaml` + conversion to the
/// runtime representation used by `ProfileResolver`.
pub fn parse_entity_profile(yaml_content: &str) -> Result<EntityProfile> {
    let parsed = parse_profile_yaml(yaml_content)?;
    parsed.to_entity_profile()
}

impl ParsedProfile {
    /// Convert to the runtime `EntityProfile` representation.
    pub fn to_entity_profile(self) -> Result<EntityProfile> {
        let engine = RhaiEngine::new();
        let sources: BTreeMap<String, String> = self
            .computed
            .iter()
            .map(|(name, decl)| (name.clone(), decl.expr.clone()))
            .collect();
        let computed_fields = parse_and_sort_computed_fields(&engine, &sources)
            .map_err(|e| anyhow::anyhow!("profile '{}': {e:#}", self.entity_name))?;
        let variants = profile_variants_to_stored(&self.variants)
            .with_context(|| format!("profile '{}'", self.entity_name))?;
        let entity_name =
            EntityName::parse_named(&self.entity_name).context("profile `entity_name`")?;
        Ok(EntityProfile {
            entity_name,
            variants,
            computed_fields,
            virtual_child: self.virtual_child,
            // A YAML/org-source profile parsed standalone has no
            // TypeDefinition, so no declared schema is known here — every
            // missing required column is treated as expected heterogeneity
            // (silent). The block profile's declared columns come from the
            // type-def base it merges into (see `profile_from_type_def` +
            // `build_cache` merge order).
            declared_columns: BTreeSet::new(),
            render_requirements: Default::default(),
        }
        .derive_render_requirements())
    }
}

/// Build a render profile for a VALUE-shaped row — a row that carries no
/// entity-shaped `id`, so there is no entity to resolve a profile by.
///
/// Value rows are a LEGITIMATE display case, not an error and not "degraded":
/// they arise from aggregate queries
/// (`SELECT date('now') AS name`), rule-trigger results, and future table
/// rows. They render as a plain value row — their columns, shown directly —
/// with no warning marker. Loudness is reserved for a genuine CONTRACT
/// violation (a widget that DECLARES it needs entity rows being fed a value
/// row), which is surfaced at the resolver's entity-expecting seam, not here.
fn value_row_profile(row: &HashMap<String, Value>) -> RenderProfile {
    // Present the row's columns plainly, sorted for determinism. Internal
    // matview bookkeeping columns (leading `_`, e.g. `_rowid`) are hidden —
    // they are not user data. If every column is internal, fall back to
    // showing them so the row is never blank.
    let mut visible: Vec<(&String, &Value)> =
        row.iter().filter(|(k, _)| !k.starts_with('_')).collect();
    if visible.is_empty() {
        visible = row.iter().collect();
    }
    visible.sort_by(|a, b| a.0.cmp(b.0));
    let text = visible
        .iter()
        .map(|(k, v)| format!("{k}: {}", value_display(v)))
        .collect::<Vec<_>>()
        .join(", ");
    RenderProfile {
        name: "value-row".to_string(),
        render: RenderExpr::Literal {
            value: Value::String(text),
        },
        operations: vec![],
        variants: vec![],
    }
}

/// Compact one-line display of a cell value in a value row.
fn value_display(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Integer(i) => i.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Boolean(b) => b.to_string(),
        Value::DateTime(s) => s.clone(),
        Value::Json(s) => s.clone(),
        Value::Null => "null".to_string(),
        other => format!("{other:?}"),
    }
}

/// Strip the `= ` prefix convention from a Rhai expression string.
fn strip_rhai_prefix(s: &str) -> String {
    s.strip_prefix('=')
        .map(|s| s.trim())
        .unwrap_or(s.trim())
        .to_string()
}

/// Split a Rhai condition into data-only and UI-only parts.
///
/// Splits on top-level `&&`. Conjuncts that reference ONLY UI state variables
/// are extracted as a `Predicate`; the rest stays as a data-only Rhai string.
///
/// Returns `(data_condition, ui_condition)`.
fn split_condition(source: &str) -> Result<(Option<String>, Predicate)> {
    let conjuncts = top_level_conjuncts(source)?;

    let mut data_parts = Vec::new();
    let mut ui_predicates = Vec::new();

    for conjunct in &conjuncts {
        let refs_only_ui = !conjunct.is_empty()
            && UI_STATE_VARIABLES
                .iter()
                .any(|var| holon_expr::expr_references(conjunct, var))
            && !has_non_ui_references(conjunct)?;

        if refs_only_ui {
            ui_predicates.push(parse_conjunct_to_predicate(conjunct)?);
        } else {
            data_parts.push(*conjunct);
        }
    }

    let data_condition = if data_parts.is_empty() {
        None
    } else {
        Some(data_parts.join(" && "))
    };

    let ui_condition = match ui_predicates.len() {
        0 => Predicate::Always,
        1 => ui_predicates.into_iter().next().unwrap(),
        _ => Predicate::And(ui_predicates),
    };

    Ok((data_condition, ui_condition))
}

/// If a literal or a bracket starts at `i`, the index after it (a bracket:
/// after the bracket itself, with `open` updated); `None` for any other byte.
fn skip_literal_or_nesting(source: &str, i: usize, open: &mut Vec<Open>) -> Result<Option<usize>> {
    let bytes = source.as_bytes();
    Ok(Some(match (bytes[i], bytes.get(i + 1).copied()) {
        (quote @ (b'"' | b'\''), _) => skip_escaped_literal(source, i, quote)?,
        (b'#', Some(b'#' | b'"')) => skip_raw_literal(source, i)?,
        (b'`', _) => scan_backtick_text(source, i + 1, open)?,
        (b'(', _) => {
            open.push(Open::Bracket(b')'));
            i + 1
        }
        (b'[', _) => {
            open.push(Open::Bracket(b']'));
            i + 1
        }
        (b'{', _) => {
            open.push(Open::Bracket(b'}'));
            i + 1
        }
        (closer @ (b')' | b']' | b'}'), _) => match open.pop() {
            Some(Open::Bracket(expected)) if expected == closer => i + 1,
            Some(Open::Interpolation) if closer == b'}' => scan_backtick_text(source, i + 1, open)?,
            _ => anyhow::bail!(
                "malformed condition `{source}`: unbalanced `{}`",
                closer as char
            ),
        },
        _ => return Ok(None),
    }))
}

/// Split a Rhai condition on its TOP-LEVEL `&&` only, following the Rhai
/// 1.26 tokenizer: a `&&` inside a literal or inside `()`, `[]` or `{}` belongs
/// to its conjunct, it is not a boundary. Backtick literals may hold `${…}`
/// interpolations, which are expressions with their own nested literals.
///
/// A condition that cannot be split faithfully is refused naming its source:
/// an unterminated literal, an unbalanced bracket, a comment, or a split beside
/// a top-level `||`, `|`, `^`, `&` or `;` (their precedence would make the
/// split change the meaning).
fn top_level_conjuncts(source: &str) -> Result<Vec<&str>> {
    let bytes = source.as_bytes();
    let mut conjuncts = Vec::new();
    let mut start = 0;
    let mut open = Vec::new();
    let mut loose_operator = None;
    let mut i = 0;
    while i < bytes.len() {
        if let Some(next) = skip_literal_or_nesting(source, i, &mut open)? {
            i = next;
            continue;
        }
        let top_level = open.is_empty();
        match (bytes[i], bytes.get(i + 1).copied()) {
            (b'/', Some(b'/' | b'*')) => anyhow::bail!(
                "malformed condition `{source}`: a comment cannot be split faithfully, remove it"
            ),
            (b'&', Some(b'&')) if top_level => {
                conjuncts.push(source[start..i].trim());
                i += 2;
                start = i;
            }
            (b'|', Some(b'|')) if top_level => {
                loose_operator = Some("||");
                i += 2;
            }
            (b'|', _) if top_level => {
                loose_operator = Some("|");
                i += 1;
            }
            (b'^', _) if top_level => {
                loose_operator = Some("^");
                i += 1;
            }
            (b'&', _) if top_level => {
                loose_operator = Some("&");
                i += 1;
            }
            (b';', _) if top_level => {
                loose_operator = Some(";");
                i += 1;
            }
            _ => i += 1,
        }
    }
    match open.last() {
        None => {}
        Some(Open::Interpolation) => {
            anyhow::bail!("malformed condition `{source}`: unterminated backtick literal")
        }
        Some(Open::Bracket(closer)) => {
            anyhow::bail!(
                "malformed condition `{source}`: unbalanced, `{}` missing",
                *closer as char
            )
        }
    }
    conjuncts.push(source[start..].trim());
    if let Some(operator) = loose_operator {
        anyhow::ensure!(
            conjuncts.len() == 1,
            "condition `{source}` has a top-level `{operator}` beside a top-level `&&`: \
             splitting on the `&&` would change the operator precedence; parenthesise one side"
        );
    }
    Ok(conjuncts)
}

/// An open nesting level of [`top_level_conjuncts`].
enum Open {
    /// `(`, `[` or `{`, holding the byte that closes it.
    Bracket(u8),
    /// A `${` inside a backtick literal; its `}` resumes the literal's text.
    Interpolation,
}

/// Skip a `"` string or `'` char literal starting at `i`; `\` escapes the next
/// byte. Returns the index after the closing quote.
fn skip_escaped_literal(source: &str, i: usize, quote: u8) -> Result<usize> {
    let bytes = source.as_bytes();
    let mut j = i + 1;
    loop {
        anyhow::ensure!(
            j < bytes.len(),
            "malformed condition `{source}`: unterminated {} literal",
            if quote == b'"' {
                "double-quoted"
            } else {
                "single-quoted"
            }
        );
        match bytes[j] {
            b'\\' => j += 2,
            b if b == quote => return Ok(j + 1),
            _ => j += 1,
        }
    }
}

/// Skip a raw string `#"…"#` (any number of `#`) starting at `i`. Returns the
/// index after the closing `#`s.
fn skip_raw_literal(source: &str, i: usize) -> Result<usize> {
    let hashes = source[i..].bytes().take_while(|&b| b == b'#').count();
    let body = i + hashes;
    anyhow::ensure!(
        source.as_bytes().get(body) == Some(&b'"'),
        "malformed condition `{source}`: `{}` opens no raw string",
        &source[i..body]
    );
    let closing = format!("\"{}", "#".repeat(hashes));
    let end = source[body + 1..].find(&closing).ok_or_else(|| {
        anyhow::anyhow!("malformed condition `{source}`: unterminated raw string literal")
    })?;
    Ok(body + 1 + end + closing.len())
}

/// Scan the text of a backtick literal from `i` (inside it). The text is
/// verbatim except that a doubled backtick is an escaped backtick and `${`
/// opens an interpolation (`\${` does not). Returns the index after the
/// closing backtick, or after the `${` with an [`Open::Interpolation`] pushed.
fn scan_backtick_text(source: &str, i: usize, open: &mut Vec<Open>) -> Result<usize> {
    let bytes = source.as_bytes();
    let mut j = i;
    loop {
        anyhow::ensure!(
            j < bytes.len(),
            "malformed condition `{source}`: unterminated backtick literal"
        );
        match (bytes[j], bytes.get(j + 1).copied()) {
            (b'`', Some(b'`')) | (b'\\', Some(b'$')) => j += 2,
            (b'`', _) => return Ok(j + 1),
            (b'$', Some(b'{')) => {
                open.push(Open::Interpolation);
                return Ok(j + 2);
            }
            _ => j += 1,
        }
    }
}

/// Whether a conjunct names any variable that is NOT a UI state variable.
/// Text inside a literal and the letters of a number (`0x100`, `1e3`) are
/// not names.
fn has_non_ui_references(conjunct: &str) -> Result<bool> {
    let ident_chars = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let bytes = conjunct.as_bytes();
    let mut open = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(next) = skip_literal_or_nesting(conjunct, i, &mut open)? {
            i = next;
        } else if bytes[i].is_ascii_digit() {
            while i < bytes.len() && (ident_chars(bytes[i]) || bytes[i] == b'.') {
                i += 1;
            }
        } else if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len() && ident_chars(bytes[i]) {
                i += 1;
            }
            let ident = &conjunct[start..i];
            if matches!(
                ident,
                "true" | "false" | "if" | "else" | "let" | "fn" | "return"
            ) {
                continue;
            }
            if !UI_STATE_VARIABLES.contains(&ident) {
                return Ok(true);
            }
        } else {
            i += 1;
        }
    }
    Ok(false)
}

/// Parse a simple conjunct into a Predicate.
///
/// Supported grammar (anything else is rejected — a silently-false predicate
/// would make the variant never activate with no diagnostic):
/// - `is_focused` → `Var("is_focused")`
/// - `!is_focused` → `Not(Var("is_focused"))`
/// - `view_mode == "table"` → `Eq { field: "view_mode", value: "table" }` (also
///   `!=`, `<`, `<=`, `>`, `>=` against a literal)
fn parse_conjunct_to_predicate(conjunct: &str) -> Result<Predicate> {
    let s = conjunct.trim();

    let is_ident = |s: &str| {
        let mut chars = s.chars();
        matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    };

    if let Some((op, idx)) = find_comparison_operator(s)? {
        let field = s[..idx].trim();
        anyhow::ensure!(
            is_ident(field),
            "unsupported UI condition `{s}`: left side of `{op}` must be a plain variable"
        );
        let field = field.to_string();
        let value = parse_literal_value(s[idx + op.len()..].trim())
            .with_context(|| format!("unsupported UI condition `{s}`"))?;
        return Ok(match op {
            "==" => Predicate::Eq { field, value },
            "!=" => Predicate::Ne { field, value },
            "<=" => Predicate::Lte { field, value },
            ">=" => Predicate::Gte { field, value },
            "<" => Predicate::Lt { field, value },
            ">" => Predicate::Gt { field, value },
            _ => unreachable!("find_comparison_operator returned unknown operator {op}"),
        });
    }

    if let Some(rest) = s.strip_prefix('!') {
        let var = rest.trim();
        anyhow::ensure!(
            is_ident(var),
            "unsupported UI condition `{s}`: `!` must be followed by a plain variable"
        );
        return Ok(Predicate::Not(Box::new(Predicate::Var(var.to_string()))));
    }

    if is_ident(s) {
        return Ok(Predicate::Var(s.to_string()));
    }

    anyhow::bail!(
        "unsupported UI condition `{s}`: expected `var`, `!var`, or `var <op> literal` (rewrite \
         `a || b` as separate variants)"
    )
}

/// Find the first comparison operator outside literals.
/// Returns the operator token and its byte index. Two-char operators win
/// over their one-char prefixes at the same position.
fn find_comparison_operator(s: &str) -> Result<Option<(&'static str, usize)>> {
    let mut open = Vec::new();
    let mut i = 0;
    while i < s.len() {
        if let Some(next) = skip_literal_or_nesting(s, i, &mut open)? {
            i = next;
            continue;
        }
        for op in ["==", "!=", "<=", ">=", "<", ">"] {
            if s[i..].starts_with(op) {
                return Ok(Some((op, i)));
            }
        }
        i += 1;
    }
    Ok(None)
}

/// Parse the right side of a UI comparison: one quoted string, `true`,
/// `false`, `()`/`null`, or a decimal number. Anything else is not a value the
/// frontend can compare against.
fn parse_literal_value(s: &str) -> Result<Value> {
    let s = s.trim();
    if let Some(quote) = s.bytes().next().filter(|b| matches!(b, b'"' | b'\'')) {
        anyhow::ensure!(
            skip_escaped_literal(s, 0, quote)? == s.len(),
            "right side `{s}` is more than one literal"
        );
        let evaluated = RhaiEngine::new()
            .eval_expression::<rhai::Dynamic>(s)
            .map_err(|e| anyhow::anyhow!("literal `{s}` is not a valid string: {e}"))?;
        return match (evaluated.clone().into_string(), evaluated.as_char()) {
            (Ok(text), _) => Ok(Value::String(text)),
            (_, Ok(c)) => Ok(Value::String(c.to_string())),
            _ => anyhow::bail!("literal `{s}` is neither a string nor a character"),
        };
    }
    match s {
        "true" => return Ok(Value::Boolean(true)),
        "false" => return Ok(Value::Boolean(false)),
        "()" | "null" => return Ok(Value::Null),
        _ => {}
    }
    if let Ok(i) = s.parse::<i64>() {
        return Ok(Value::Integer(i));
    }
    if let Ok(f) = s.parse::<f64>() {
        anyhow::ensure!(f.is_finite(), "literal `{s}` is not a finite number");
        return Ok(Value::Float(f));
    }
    anyhow::bail!(
        "right side `{s}` is not a literal (a comparison between two variables or an \
         expression is not supported; write a string, `true`, `false`, `()` or a decimal number)"
    )
}

/// Convert `ProfileVariant`s into `StoredVariant`s.
///
/// `ProfileVariant` conditions are already pre-compiled (CompiledExpr serde).
/// This function splits conditions into data/ui predicates and parses render
/// expressions.
pub fn profile_variants_to_stored(
    profile_variants: &[holon_api::ProfileVariant],
) -> Result<Vec<StoredVariant>> {
    parse_variants(profile_variants).map_err(|refusal| {
        anyhow::anyhow!(
            "in {} of variant '{}': {}",
            refusal.part,
            refusal.variant,
            refusal.reason
        )
    })
}

/// A refused variant, before it is attributed to a type.
struct VariantRefusal {
    variant: String,
    part: holon_api::VariantPart,
    text: String,
    reason: String,
}

fn parse_variants(
    profile_variants: &[holon_api::ProfileVariant],
) -> std::result::Result<Vec<StoredVariant>, VariantRefusal> {
    let mut variants = profile_variants
        .iter()
        .map(parse_variant)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    variants.sort_by_key(|v| std::cmp::Reverse(v.priority));
    Ok(variants)
}

/// Refuse variants of which a row can match none, naming the last one tried.
fn refuse_all_conditional(
    variants: Vec<StoredVariant>,
) -> std::result::Result<Vec<StoredVariant>, VariantRefusal> {
    match variants.last() {
        Some(last) if !has_unconditional(&variants) => Err(VariantRefusal {
            variant: last.name.clone(),
            part: holon_api::VariantPart::Condition,
            text: last.condition_source.clone(),
            reason: "no variant without a condition".to_string(),
        }),
        _ => Ok(variants),
    }
}

fn has_unconditional(variants: &[StoredVariant]) -> bool {
    variants.iter().any(|v| v.condition_source.is_empty())
}

fn parse_variant(
    pv: &holon_api::ProfileVariant,
) -> std::result::Result<StoredVariant, VariantRefusal> {
    let refusal = |part, text: &str, reason: String| VariantRefusal {
        variant: pv.name.clone(),
        part,
        text: text.to_string(),
        reason,
    };
    let (condition_src, condition_required, data_condition, ui_condition) =
        if let Some(ref compiled) = pv.condition {
            let src = compiled.source.clone();
            let (dc, uc) = split_condition(&src)
                .map_err(|e| refusal(holon_api::VariantPart::Condition, &src, format!("{e:#}")))?;
            (src, compiled.required_columns.clone(), dc, uc)
        } else {
            (String::new(), BTreeSet::new(), None, Predicate::Always)
        };

    // The data-only subset is a different string (UI conjuncts stripped), so
    // its required set comes from compiling it here.
    let data_condition_required = match &data_condition {
        Some(dc) => {
            CompiledExpr::compile(&RhaiEngine::new(), dc.as_str())
                .map_err(|e| {
                    refusal(
                        holon_api::VariantPart::Condition,
                        &condition_src,
                        format!("its data part `{dc}` does not compile: {e}"),
                    )
                })?
                .required_columns
        }
        None => BTreeSet::new(),
    };

    let profile = Arc::new(StoredProfile {
        name: pv.name.clone(),
        render: parse_render_text(&pv.render)
            .map_err(|e| refusal(holon_api::VariantPart::Render, &pv.render, format!("{e:#}")))?,
    });

    Ok(StoredVariant {
        name: pv.name.clone(),
        priority: pv.priority,
        condition_source: condition_src,
        condition_required,
        data_condition,
        data_condition_required,
        ui_condition,
        profile,
    })
}

/// Build an EntityProfile from a TypeDefinition's profile_variants: `None` when
/// it has none, a refusal when one of them does not parse or all of them are
/// conditional.
// The refusal carries the four strings that name the offending variant; it is
// built once per malformed profile at load, so boxing it would only add an
// allocation to a cold path.
#[allow(clippy::result_large_err)]
pub fn profile_from_type_def(
    type_def: &holon_api::TypeDefinition,
) -> std::result::Result<Option<EntityProfile>, holon_api::MalformedTypeProfile> {
    if type_def.profile_variants.is_empty() {
        return Ok(None);
    }
    let variants = parse_variants(&type_def.profile_variants).and_then(refuse_all_conditional);
    let variants = variants.map_err(|refusal| holon_api::MalformedTypeProfile {
        entity: type_def.name.clone(),
        origin: type_def.source.clone(),
        variant: refusal.variant,
        part: refusal.part,
        text: refusal.text,
        reason: refusal.reason,
    })?;

    let computed_fields: Vec<CompiledComputedField> = type_def
        .computed_specs()
        .into_iter()
        .map(|(_, spec)| CompiledComputedField::typed(spec))
        .collect();

    // Declared schema = the TypeDefinition's persistent field names. This is
    // the O1 contract for type-aware binding: a required column MISSING from a
    // row is a real projection gap (LOUD) iff it is one of these declared
    // columns; otherwise (an optional property flattened from `properties`, or
    // a UI-state variable) it is expected heterogeneity and stays silent.
    //
    // Only PERSISTENT fields — `persistent_fields()` excludes
    // `Computed`-lifetime entries, which are the profile's OWN computed fields
    // (is_program, is_rule_head, …) registered into the TypeDefinition. Those
    // are NOT columns the projection carries; classifying them as declared
    // would turn every unbound-sibling propagation into a false LOUD.
    //
    // NOTE: `#[edge_field]` columns (e.g. block `tags`/`requires`) are marked
    // skip-serialization by the Entity derive, so they are NOT in `fields` and
    // are classified as optional (silent).
    let declared_columns: BTreeSet<String> = type_def
        .persistent_fields()
        .iter()
        .map(|f| f.name.clone())
        .collect();

    Ok(Some(
        EntityProfile {
            entity_name: holon_api::EntityName::new(&type_def.name),
            variants,
            computed_fields,
            virtual_child: None,
            declared_columns,
            render_requirements: Default::default(),
        }
        .derive_render_requirements(),
    ))
}

// ---------------------------------------------------------------------------
// Computed field parsing + topo-sort
// ---------------------------------------------------------------------------

fn parse_and_sort_computed_fields(
    engine: &RhaiEngine,
    raw: &BTreeMap<String, String>,
) -> Result<Vec<CompiledComputedField>> {
    let mut sources = BTreeMap::new();
    let mut compiled = HashMap::new();
    for (name, value) in raw {
        let source = strip_rhai_prefix(value);
        let expr = CompiledExpr::compile(engine, &source)
            .map_err(|e| anyhow::anyhow!("Failed to compile computed field '{name}': {e}"))?;
        sources.insert(name.as_str(), source);
        compiled.insert(name.as_str(), expr);
    }
    let order =
        computed_dependency_order(&sources.iter().map(|(n, s)| (*n, s.as_str())).collect())?;
    Ok(order
        .into_iter()
        .map(|name| {
            let expr = compiled
                .remove(name.as_str())
                .expect("the order holds exactly the compiled names");
            CompiledComputedField::script(name, expr)
        })
        .collect())
}

/// The names of the computed fields, source by name, ordered so that each comes
/// after every field its source references.
fn computed_dependency_order(sources: &BTreeMap<&str, &str>) -> Result<Vec<String>> {
    holon_expr::dependency_order(&sources.keys().copied().collect(), |name, other| {
        holon_expr::expr_references(sources[name], other)
    })
    .map_err(|cycle| anyhow::anyhow!("computed fields read each other in a circle: {cycle}"))
}

/// Refuse `profile` when a row of its entity can match none of its variants
/// and `type_def`, the entity's registered type, has none for such a row.
fn check_profile_renders_every_row(
    profile: &ParsedProfile,
    type_def: Option<&holon_api::TypeDefinition>,
) -> Result<()> {
    let registered = type_def.map_or(&[][..], |t| &t.profile_variants);
    anyhow::ensure!(
        profile.variants.is_empty()
            || profile
                .variants
                .iter()
                .chain(registered)
                .any(|v| v.condition.is_none()),
        "profile for '{}' has no variant without a condition; add one, so that every row can be \
         drawn",
        profile.entity_name
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Entity lookup registration for Rhai
// ---------------------------------------------------------------------------

/// Build a Rhai engine carrying the entity-lookup functions.
///
/// The single seat: the production [`ProfileResolver`] and the PBT oracle both
/// evaluate the same profile expressions, so both build their engine here.
pub fn build_lookup_engine(live_entities: &LiveEntities) -> RhaiEngine {
    let mut engine = RhaiEngine::new();
    register_entity_lookups(&mut engine, live_entities);
    engine
}

/// Register per-entity lookup functions on a Rhai engine.
///
/// For each entry in `live_entities`, registers a function named after the
/// entity (e.g. `document("block:<uuid>")`) that returns the entity's
/// properties as a Rhai map.
fn register_entity_lookups(engine: &mut RhaiEngine, live_entities: &LiveEntities) {
    for (entity_name, live_data) in live_entities {
        let data = Arc::clone(live_data);
        // Rhai identifiers use underscores; EntityName normalizes to hyphens
        // for URI schemes.
        let name = entity_name.as_str().replace('-', "_");
        engine.register_fn(&name, move |id: String| -> rhai::Dynamic {
            let items = data.read();
            match items.get(&id) {
                Some(entity) => storage_entity_to_rhai_map(entity),
                None => rhai::Dynamic::UNIT,
            }
        });
    }
}

/// Rhai standard-library functions that may appear as a bare (non-method) call
/// in a computed field and must NOT be mistaken for an entity lookup. Two
/// sources feed this: functions a `StandardPackage` engine resolves free-form
/// (`len(x)`, `keys(m)`, `type_of(x)`, `abs(n)`, …) and OPERATORS that Rhai
/// lowers to identifier-named calls (`x in xs` → `contains`).
///
/// This tracks Rhai's `StandardPackage`; the eval engine
/// (`rhai::Engine::new()`) carries exactly it plus the `LiveEntitySpec`
/// lookups. Rhai gates its function enumeration (`gen_fn_signatures`) behind
/// the `metadata` feature, which we do not enable (it embeds signature strings
/// into every binary), so this list is the maintained mirror. It is generous on
/// purpose: over-listing only risks missing an unregistered lookup whose name
/// collides with a stdlib function — implausible for entity lookups
/// (`document`, `rule_sibling`). If a future bundled field uses a stdlib
/// function not listed here, the boot guard fails LOUD (never a silent brick)
/// with a message that names the fix: add it here.
const RHAI_STDLIB_FREE_FNS: &[&str] = &[
    // Language / core
    "is_def_var",
    "is_def_fn",
    "is_shared",
    "type_of",
    "print",
    "debug",
    "eval",
    "call",
    "curry",
    "tag",
    "set_tag",
    "hash",
    // Collections & strings, free form (method form is excluded by the AST
    // walk)
    "len",
    "keys",
    "values",
    "contains",
    "index_of",
    "get",
    "range",
    "chars",
    "split",
    "chop",
    "clear",
    "pop",
    "push",
    "shift",
    "unshift",
    "insert",
    "remove",
    "reverse",
    "truncate",
    "extract",
    "splice",
    "pad",
    "dedup",
    "sort",
    "filter",
    "map",
    "reduce",
    "reduce_rev",
    "some",
    "all",
    "find",
    "find_map",
    "for_each",
    "retain",
    "drain",
    "sub_string",
    "starts_with",
    "ends_with",
    "trim",
    "replace",
    "bytes",
    "append",
    "mixin",
    "fill_with",
    // Numbers & conversion
    "abs",
    "sign",
    "sqrt",
    "exp",
    "ln",
    "log",
    "pow",
    "floor",
    "ceiling",
    "round",
    "int",
    "fraction",
    "min",
    "max",
    "parse_int",
    "parse_float",
    "to_int",
    "to_float",
    "to_decimal",
    "to_string",
    "to_debug",
    "to_char",
    "to_upper",
    "to_lower",
    "is_odd",
    "is_even",
    "is_zero",
    "is_nan",
    "is_finite",
    "is_infinite",
];

/// Prove every entity-lookup function this profile's computed fields call is
/// one the engine will resolve — either a registered `LiveEntitySpec` lookup
/// (wired identically by both storage arms via [`register_entity_lookups`]) or
/// a Rhai standard-library function ([`RHAI_STDLIB_FREE_FNS`]).
///
/// Rhai resolves functions at CALL time, so an unregistered lookup compiles
/// cleanly, then errors at eval and lands as `()` in the scope — a silent
/// per-field degrade at WARN that inverts every condition the field feeds. This
/// makes that unrepresentable past boot: an unresolvable call is a loud error
/// naming the offending field and function, raised while the bundled profiles
/// load, before any row is ever rendered.
pub fn validate_lookups_registered(profile: &ParsedProfile) -> Result<()> {
    let registered: BTreeSet<String> = LiveEntitySpec::ALL
        .iter()
        .map(|spec| spec.entity_name().as_str().replace('-', "_"))
        .collect();
    let engine = holon_api::unoptimized_engine();
    for (field, source) in &profile.computed {
        let compiled = CompiledExpr::compile(&engine, source.expr.as_str())
            .map_err(|e| anyhow::anyhow!("computed field '{field}' failed to compile: {e}"))?;
        for called in holon_api::referenced_functions(&compiled.ast) {
            if RHAI_STDLIB_FREE_FNS.contains(&called.as_str()) || registered.contains(&called) {
                continue;
            }
            anyhow::bail!(
                "profile '{}' computed field '{field}' calls `{called}`, which the eval engine \
                 will not resolve: it is neither a registered entity lookup (registered: \
                 {registered:?}) nor a listed Rhai stdlib function. Rhai resolves calls at eval \
                 time, so it compiles, then errors and silently degrades the field to () at WARN. \
                 If `{called}` is an entity lookup, register it via LiveEntitySpec; if it is a \
                 Rhai stdlib function used free-form, add it to RHAI_STDLIB_FREE_FNS.",
                profile.entity_name,
            );
        }
    }
    Ok(())
}

/// Convert a StorageEntity (HashMap<String, Value>) to a Rhai map of its
/// top-level keys. A live entity row has the columns `id`, `parent_id` and
/// `source_language`; it carries no `properties` object.
fn storage_entity_to_rhai_map(entity: &StorageEntity) -> rhai::Dynamic {
    let mut map = rhai::Map::new();
    for (k, v) in entity {
        map.insert(k.as_ref().into(), value_to_dynamic(v));
    }
    rhai::Dynamic::from(map)
}

// ---------------------------------------------------------------------------
// ProfileResolving trait + ProfileResolver
// ---------------------------------------------------------------------------

/// Concrete profile resolver backed by LiveData (CDC-driven, live-updating).
///
/// Variants are filtered against `UiInfo` — if a variant references widgets
/// the frontend can't render, it's dropped.
///
/// Cache is rebuilt reactively in a background task when LiveData changes.
/// `resolve()` reads the cache via `watch::Receiver<Arc<ProfileCache>>` —
/// just an Arc clone, no RwLock contention on the hot path.
pub struct ProfileResolver {
    #[allow(dead_code)] // keeps the LiveData stream alive while the resolver exists
    source: Arc<holon_api::live_data::LiveData<EntityProfile>>,
    cache_signal: futures_signals::signal::Mutable<Arc<ProfileCache>>,
    /// Entity operations from the OperationDispatcher, keyed by entity name.
    /// Replaced through [`Self::set_entity_operations`] whenever the
    /// dispatcher's catalog changes.
    entity_operations: std::sync::RwLock<Arc<HashMap<EntityName, Vec<OperationDescriptor>>>>,
    live_entities: std::sync::RwLock<LiveEntities>,
    /// Cached Rhai engine with entity lookup functions pre-registered.
    /// Rebuilt only when `live_entities` changes via `set_live_entities()`.
    rhai_engine: std::sync::RwLock<Arc<RhaiEngine>>,
    computed_disclosure: ComputedFieldDisclosure,
    resolved: std::sync::Mutex<Option<ResolvedProfiles>>,
}

/// The render profiles `resolve_with_variants` built, shared by every row that
/// matches the same variants: a profile carries every variant and operation,
/// so building one per row dominates interpreting a large view. Valid for one
/// profile cache and one operation catalog; either replaced drops them all.
struct ResolvedProfiles {
    cache: Arc<ProfileCache>,
    operations: Arc<HashMap<EntityName, Vec<OperationDescriptor>>>,
    /// Keyed by entity scheme and the indices of the matched variants.
    profiles: HashMap<(String, Vec<usize>), Arc<RenderProfile>>,
}

/// Raises [`holon_conditions::ConditionKind::DerivedFieldNotComputed`] for a
/// computed field whose evaluation failed on a row, and clears it on the next
/// success for that row and field.
struct ComputedFieldDisclosure {
    conditions: Arc<holon_conditions::ConditionBus>,
    /// `(block id, field)` of every condition raised here, so a success clears
    /// only what is in effect instead of taking the bus lock per field per row.
    raised: std::sync::Mutex<HashSet<(String, String)>>,
}

impl ComputedFieldDisclosure {
    fn new(conditions: Arc<holon_conditions::ConditionBus>) -> Self {
        Self {
            conditions,
            raised: std::sync::Mutex::new(HashSet::new()),
        }
    }

    fn report(&self, block_id: &str, outcomes: &holon_api::computed::ComputedOutcomes) {
        let mut raised = self.raised.lock().unwrap();
        for (field, outcome) in outcomes {
            let key = (block_id.to_string(), field.clone());
            match outcome {
                Err(reason) => {
                    raised.insert(key);
                    self.conditions
                        .emit(holon_conditions::Condition::derived_field_not_computed(
                            holon_conditions::DerivedFieldSeat::Resolver,
                            block_id,
                            field,
                            reason.clone(),
                        ));
                }
                Ok(()) => {
                    if raised.remove(&key) {
                        self.conditions.clear(
                            &holon_conditions::ConditionKey::derived_field_not_computed(
                                holon_conditions::DerivedFieldSeat::Resolver,
                                block_id,
                                field,
                            ),
                        );
                    }
                }
            }
        }
    }
}

/// The cache snapshot a row's entity profile is read from, held so the
/// profile is borrowed per row, not copied.
struct RowProfile {
    entity_uri: holon_api::EntityUri,
    cache: Arc<ProfileCache>,
}

impl RowProfile {
    fn profile(&self) -> &EntityProfile {
        self.cache
            .get(self.entity_uri.scheme())
            .expect("entity_profile_of only returns a row whose entity has a cached profile")
    }
}

impl ProfileResolver {
    /// Create a ProfileResolver seeded with type-defined profiles.
    ///
    /// Type-defined profiles are seeded first; org-based profiles override
    /// them.
    pub fn with_type_profiles(
        source: Arc<holon_api::live_data::LiveData<EntityProfile>>,
        ui_info: holon_api::UiInfo,
        live_entities: LiveEntities,
        entity_operations: HashMap<EntityName, Vec<OperationDescriptor>>,
        type_profiles: Vec<EntityProfile>,
        vault_profile_claims: VaultProfileClaims,
        conditions: Arc<holon_conditions::ConditionBus>,
    ) -> Self {
        let entity_operations = std::sync::RwLock::new(Arc::new(entity_operations));
        let type_profiles = Arc::new(type_profiles);
        let cache_signal =
            futures_signals::signal::Mutable::new(Arc::new(ProfileCache::new(HashMap::new())));
        Self::apply_source(
            &source,
            &ui_info,
            &type_profiles,
            &vault_profile_claims,
            &cache_signal,
        );

        let bg_source = Arc::clone(&source);
        let bg_type_profiles = Arc::clone(&type_profiles);
        let signal = source.signal_map();
        let bg_signal = cache_signal.clone();
        tokio::spawn(async move {
            signal
                .for_each(move |_diff| {
                    Self::apply_source(
                        &bg_source,
                        &ui_info,
                        &bg_type_profiles,
                        &vault_profile_claims,
                        &bg_signal,
                    );
                    async {}
                })
                .await;
        });

        let rhai_engine = Arc::new(build_lookup_engine(&live_entities));

        ProfileResolver {
            source,
            cache_signal,
            entity_operations,
            rhai_engine: std::sync::RwLock::new(rhai_engine),
            live_entities: std::sync::RwLock::new(live_entities),
            computed_disclosure: ComputedFieldDisclosure::new(conditions),
            resolved: std::sync::Mutex::new(None),
        }
    }

    /// The entity collections the lookups currently read.
    pub fn live_entities(&self) -> LiveEntities {
        self.live_entities.read().unwrap().clone()
    }

    /// Replace the live entities used for Rhai lookup functions.
    ///
    /// Called after `preload_startup_views` to avoid the matviews being
    /// dropped by stale view cleanup during startup.
    pub fn set_live_entities(&self, entities: LiveEntities) {
        tracing::info!(
            "[ProfileResolver] set_live_entities: {} entities registered: {:?}",
            entities.len(),
            entities.keys().map(|k| k.as_str()).collect::<Vec<_>>()
        );
        let new_engine = Arc::new(build_lookup_engine(&entities));
        *self.rhai_engine.write().unwrap() = new_engine;
        *self.live_entities.write().unwrap() = entities;
    }

    /// Replace the operations rows are resolved with, and re-publish the
    /// profile cache so every rendered view re-resolves its rows.
    pub fn set_entity_operations(
        &self,
        entity_operations: HashMap<EntityName, Vec<OperationDescriptor>>,
    ) {
        *self
            .entity_operations
            .write()
            .expect("entity operations poisoned") = Arc::new(entity_operations);
        // Under the signal's own write lock, so a cache the profile actor
        // publishes concurrently is never overwritten by an older one.
        self.cache_signal.replace_with(|cache| Arc::clone(cache));
    }

    /// Look up operations for an entity name. Entity-level (keyed by id
    /// scheme), so this returns exactly the operations the renderer
    /// attaches to a row of that entity (see `materialize`). Exposed via
    /// the `ProfileResolving` trait.
    fn lookup_operations(&self, entity_name: &str) -> Vec<OperationDescriptor> {
        self.entity_operations
            .read()
            .expect("entity operations poisoned")
            .get(&EntityName::new(entity_name))
            .cloned()
            .unwrap_or_default()
    }

    /// The row's entity id and the profile it resolves against, or, when there
    /// is none, the render profile the row gets without variant resolution.
    fn entity_profile_of(
        &self,
        row: &HashMap<String, holon_api::Value>,
    ) -> std::result::Result<RowProfile, Arc<RenderProfile>> {
        // A row without an entity `id` (an aggregate or rule-trigger result)
        // is a legal value row, so it is logged at debug, not warn.
        let entity_uri = match row_id(row) {
            Ok(uri) => uri,
            Err(e) => {
                tracing::debug!(
                    error = %e,
                    "profile resolver: value-shaped row (no entity `id`) — rendering as a \
                     plain value row (aggregate / rule-trigger result); entity resolution \
                     not attempted"
                );
                return Err(Arc::new(value_row_profile(row)));
            }
        };
        let entity_name_str = entity_uri.scheme();
        let cache = self.cache_signal.get_cloned();
        match cache.get(entity_name_str) {
            Some(_) => Ok(RowProfile { entity_uri, cache }),
            None => {
                tracing::trace!(
                    "No profile registered for entity '{entity_name_str}' — using default",
                );
                Err(self.default_profile(entity_name_str))
            }
        }
    }

    /// What a row gets when no variant draws it. It still carries the entity's
    /// operations (`navigation` is dispatched, never drawn), because `ops_of`
    /// and the action bar must see them.
    fn default_profile(&self, entity_name: &str) -> Arc<RenderProfile> {
        Arc::new(RenderProfile {
            name: "default".to_string(),
            render: holon_api::RenderExpr::Literal {
                value: holon_api::Value::String("".to_string()),
            },
            operations: self.lookup_operations(entity_name),
            variants: vec![],
        })
    }

    /// Combine a StoredProfile with entity operations to produce a
    /// RenderProfile.
    ///
    /// Operations are looked up by the ID scheme (e.g. "block" from
    /// "block:xxx"), not by `entity_name` which may be a view/matview alias
    /// like "focus_roots".
    fn materialize(
        &self,
        stored: &StoredProfile,
        row: &HashMap<String, holon_api::Value>,
    ) -> Arc<RenderProfile> {
        let ops = row_id(row)
            .map(|id| self.lookup_operations(id.scheme()))
            .unwrap_or_default();
        Arc::new(RenderProfile {
            name: stored.name.clone(),
            render: stored.render.clone(),
            operations: ops,
            variants: Vec::new(),
        })
    }

    /// Put the source's current vault profiles in effect. The source stays
    /// read-locked until the cache and the claims are swapped, so a later
    /// state of the source can never be overwritten by an earlier one.
    fn apply_source(
        source: &holon_api::live_data::LiveData<EntityProfile>,
        ui_info: &holon_api::UiInfo,
        type_profiles: &[EntityProfile],
        vault_profile_claims: &VaultProfileClaims,
        cache_signal: &futures_signals::signal::Mutable<Arc<ProfileCache>>,
    ) {
        let items = source.read();
        vault_profile_claims.apply(&items, || {
            cache_signal.set(Arc::new(Self::build_cache(&items, ui_info, type_profiles)));
        });
    }

    fn build_cache(
        items: &BTreeMap<String, Arc<EntityProfile>>,
        ui_info: &holon_api::UiInfo,
        type_profiles: &[EntityProfile],
    ) -> ProfileCache {
        let mut profiles = HashMap::new();

        // Seed with the type-defined profiles: the baseline layer.
        for profile in type_profiles {
            let name = profile.entity_name.clone();
            profiles.insert(name, profile.clone());
        }

        // Overlay org-based profiles (org wins via merge — higher priority
        // overrides)
        for profile in items.values() {
            let filtered = Self::filter_profile(profile, ui_info);
            let name = filtered.entity_name.clone();
            if let Some(existing) = profiles.get_mut(&name) {
                Self::merge_profile(existing, &filtered);
            } else {
                profiles.insert(name, filtered);
            }
        }
        for profile in items.values() {
            if !has_unconditional(&profiles[&profile.entity_name].variants) {
                Self::warn_of_undrawable_rows(profile, ui_info);
            }
        }
        ProfileCache::new(profiles)
    }

    /// Name each unconditional variant of `profile` that the frontend cannot
    /// draw: without it, a row that matches no other variant is empty.
    fn warn_of_undrawable_rows(profile: &EntityProfile, ui_info: &holon_api::UiInfo) {
        for variant in &profile.variants {
            if !variant.condition_source.is_empty() {
                continue;
            }
            let mut missing: Vec<String> = holon_api::extract_widget_names(&variant.profile.render)
                .difference(&ui_info.available_widgets)
                .cloned()
                .collect();
            missing.sort();
            tracing::warn!(
                entity = %profile.entity_name,
                variant = %variant.name,
                missing_widgets = %missing.join(", "),
                "the frontend cannot draw the variant for rows that match no condition; these \
                 rows are drawn empty"
            );
        }
    }

    /// Merge a new profile into an existing one with the same entity name.
    /// Variant lists are combined (not replaced) and re-sorted by priority.
    /// Computed fields from the incoming profile are added (incoming wins on
    /// name conflict).
    fn merge_profile(existing: &mut EntityProfile, incoming: &EntityProfile) {
        tracing::info!(
            "[ProfileResolver::merge_profile] entity='{}', existing_variants={}, \
             incoming_variants={}",
            existing.entity_name,
            existing.variants.len(),
            incoming.variants.len(),
        );
        // Combine variant lists — priority handles resolution order
        existing.variants.extend(incoming.variants.iter().cloned());
        existing
            .variants
            .sort_by_key(|v| std::cmp::Reverse(v.priority));

        // Computed fields: incoming overrides existing by name
        for field in &incoming.computed_fields {
            match existing
                .computed_fields
                .iter()
                .position(|f| f.name() == field.name())
            {
                Some(pos) => existing.computed_fields[pos] = field.clone(),
                None => existing.computed_fields.push(field.clone()),
            }
        }
    }

    fn filter_profile(profile: &EntityProfile, ui_info: &holon_api::UiInfo) -> EntityProfile {
        if ui_info.is_permissive() {
            return profile.clone();
        }

        tracing::info!(
            "[filter_profile] entity='{}', available_widgets={:?}",
            profile.entity_name,
            ui_info.available_widgets
        );

        let filtered_variants: Vec<RowVariant> = profile
            .variants
            .iter()
            .filter(|v| {
                let names = holon_api::extract_widget_names(&v.profile.render);
                ui_info.supports_all(&names)
            })
            .cloned()
            .collect();

        EntityProfile {
            entity_name: profile.entity_name.clone(),
            variants: filtered_variants,
            computed_fields: profile.computed_fields.clone(),
            virtual_child: profile.virtual_child.clone(),
            declared_columns: profile.declared_columns.clone(),
            render_requirements: Default::default(),
        }
        .derive_render_requirements()
    }
}

impl ProfileResolving for ProfileResolver {
    fn operations_for(&self, entity_name: &str) -> Vec<OperationDescriptor> {
        self.lookup_operations(entity_name)
    }

    fn resolve(&self, row: &HashMap<String, holon_api::Value>) -> Arc<RenderProfile> {
        self.resolve_with_computed(row).0
    }

    fn resolve_with_computed(
        &self,
        row: &HashMap<String, holon_api::Value>,
    ) -> (Arc<RenderProfile>, HashMap<String, holon_api::Value>) {
        let held = match self.entity_profile_of(row) {
            Ok(found) => found,
            Err(settled) => return (settled, HashMap::new()),
        };
        let (entity_uri, entity_profile) = (&held.entity_uri, held.profile());
        let entity_name_str = entity_uri.scheme();

        let engine = self.rhai_engine.read().unwrap().clone();
        let (stored, computed) = entity_profile.resolve_with_computed(row, &engine);
        self.computed_disclosure
            .report(entity_uri.as_str(), &computed.outcomes);
        let profile = match stored {
            Some(stored) => self.materialize(&stored, row),
            None => self.default_profile(entity_name_str),
        };
        (profile, computed.values)
    }

    fn resolve_computed_only(
        &self,
        row: &HashMap<String, holon_api::Value>,
        binding: &holon_api::render_requirements::RenderRequirements,
    ) -> HashMap<String, holon_api::Value> {
        // Mirror the short-circuits of `resolve_with_computed` (value rows and
        // unregistered entities carry no computed fields) but SKIP variant
        // resolution — the enrichment boundary wants only computed fields, and
        // resolving here evaluated UI-bearing variant conditions against
        // UI-less storage rows (spurious eval errors). See
        // `EntityProfile::compute_fields_only`.
        let entity_uri = match row_id(row) {
            Ok(uri) => uri,
            Err(_) => return HashMap::new(),
        };
        let cache = self.cache_signal.get_cloned();
        let entity_profile = match cache.get(entity_uri.scheme()) {
            Some(profile) => profile,
            None => return HashMap::new(),
        };
        let engine = self.rhai_engine.read().unwrap().clone();
        let computed = entity_profile.compute_fields_only(row, &engine, binding);
        self.computed_disclosure
            .report(entity_uri.as_str(), &computed.outcomes);
        computed.values
    }

    fn resolve_batch(&self, rows: &[HashMap<String, holon_api::Value>]) -> Vec<Arc<RenderProfile>> {
        rows.iter()
            .map(|row| ProfileResolving::resolve(self, row))
            .collect()
    }

    fn resolve_with_variants(
        &self,
        row: &HashMap<String, holon_api::Value>,
    ) -> (Arc<RenderProfile>, HashMap<String, holon_api::Value>) {
        let held = match self.entity_profile_of(row) {
            Ok(found) => found,
            Err(settled) => return (settled, HashMap::new()),
        };
        let (entity_uri, entity_profile) = (&held.entity_uri, held.profile());
        let entity_name_str = entity_uri.scheme();

        let engine = self.rhai_engine.read().unwrap().clone();
        let (candidates, computed) = entity_profile.resolve_candidates(row, &engine);
        self.computed_disclosure
            .report(entity_uri.as_str(), &computed.outcomes);

        if candidates.is_empty() {
            return (self.default_profile(entity_name_str), computed.values);
        }
        let matched: Vec<usize> = candidates
            .iter()
            .map(|(variant, _)| {
                entity_profile
                    .variants
                    .iter()
                    .position(|v| std::ptr::eq(v, *variant))
                    .expect("a candidate is one of the profile's variants")
            })
            .collect();
        let operations = Arc::clone(
            &self
                .entity_operations
                .read()
                .expect("entity operations poisoned"),
        );

        let mut resolved = self.resolved.lock().expect("resolved profiles poisoned");
        let current = resolved.as_ref().is_some_and(|r| {
            Arc::ptr_eq(&r.cache, &held.cache) && Arc::ptr_eq(&r.operations, &operations)
        });
        if !current {
            *resolved = Some(ResolvedProfiles {
                cache: Arc::clone(&held.cache),
                operations: Arc::clone(&operations),
                profiles: HashMap::new(),
            });
        }
        let profile = resolved
            .as_mut()
            .expect("set above")
            .profiles
            .entry((entity_name_str.to_string(), matched))
            .or_insert_with(|| {
                let ops = operations
                    .get(&EntityName::new(entity_name_str))
                    .cloned()
                    .unwrap_or_default();
                let (_, first) = &candidates[0];
                Arc::new(RenderProfile {
                    name: first.name.clone(),
                    render: first.render.clone(),
                    operations: ops.clone(),
                    variants: candidates
                        .iter()
                        .map(|(variant, stored)| RenderVariant {
                            name: stored.name.clone(),
                            render: stored.render.clone(),
                            operations: ops.clone(),
                            condition: variant.ui_condition.clone(),
                        })
                        .collect(),
                })
            })
            .clone();

        (profile, computed.values)
    }

    fn resolve_collection_variants(&self) -> Vec<RenderVariant> {
        self.resolve_collection_variants_named(&EntityName::new("collection"))
            .unwrap_or_default()
    }

    fn resolve_collection_variants_named(&self, name: &EntityName) -> Option<Vec<RenderVariant>> {
        let cache = self.cache_signal.get_cloned();
        let profile = cache.get(name)?;

        Some(
            profile
                .variants
                .iter()
                .map(|v| RenderVariant {
                    name: v.name.clone(),
                    render: v.profile.render.clone(),
                    operations: Vec::new(),
                    condition: v.ui_condition.clone(),
                })
                .collect(),
        )
    }

    fn virtual_child_config(&self, entity_name: &str) -> Option<VirtualChildConfig> {
        let cache = self.cache_signal.get_cloned();
        cache.get(entity_name).and_then(|p| p.virtual_child.clone())
    }

    fn profile_signal(&self) -> futures_signals::signal::Mutable<Arc<ProfileCache>> {
        self.cache_signal.clone()
    }
}

/// Check if a block is an entity profile block (source_language =
/// holon_entity_profile_yaml).
pub fn is_profile_block_by_source_language(source_language: Option<&str>) -> bool {
    source_language == Some("holon_entity_profile_yaml")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computed_field_decl_loads_every_valid_shape() {
        let cases = [
            (
                "'task_state != ()'",
                "task_state != ()",
                ComputedTier::ComputedLive,
            ),
            ("'= a + b'", "= a + b", ComputedTier::ComputedLive),
            ("{ expr: a }", "a", ComputedTier::ComputedLive),
            (
                "{ tier: computed_persisted, expr: a }",
                "a",
                ComputedTier::ComputedPersisted,
            ),
            (
                "{ expr: a, tier: computed_live }",
                "a",
                ComputedTier::ComputedLive,
            ),
        ];
        for (yaml, expr, tier) in cases {
            let decl: ComputedFieldDecl =
                serde_yaml::from_str(yaml).unwrap_or_else(|e| panic!("`{yaml}` must load: {e}"));
            assert_eq!((decl.expr.as_str(), decl.tier), (expr, tier), "`{yaml}`");
        }
    }

    #[test]
    fn computed_field_decl_refuses_every_malformed_shape_by_name() {
        let cases = [
            (
                "{ expr: a, teir: computed_persisted }",
                "unknown field `teir`",
            ),
            (
                "{ expr: a, tier: computed_persisted, extra: 1 }",
                "unknown field `extra`",
            ),
            ("{ exp: a }", "unknown field `exp`"),
            ("{ tier: computed_live }", "missing field `expr`"),
            ("{ expr: a, tier: bogus }", "unknown variant `bogus`"),
            ("{ expr: [a] }", "sequence"),
            ("5", "integer `5`, expected a computed field"),
        ];
        let wrong: Vec<String> = cases
            .into_iter()
            .filter_map(
                |(yaml, needle)| match serde_yaml::from_str::<ComputedFieldDecl>(yaml) {
                    Ok(d) => Some(format!("`{yaml}` loaded as {d:?}")),
                    Err(e) if !e.to_string().contains(needle) => {
                        Some(format!("`{yaml}`: error must contain `{needle}`: {e}"))
                    }
                    Err(_) => None,
                },
            )
            .collect();
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// The block profile is its own renderer on the render seat.
    fn entity_dispatch() -> holon_api::render_requirements::RenderRequirements {
        holon_api::render_requirements::RenderRequirements::entity_dispatch()
    }

    /// Walk a parsed render tree and collect every string-literal value (the
    /// text a `text("…")` / label arg carries), so a test can assert none was
    /// corrupted into mojibake on the parse path.
    fn collect_string_literals(expr: &RenderExpr, out: &mut Vec<String>) {
        use holon_api::Value;
        match expr {
            RenderExpr::Literal { value } => {
                if let Value::String(s) = value {
                    out.push(s.clone());
                }
            }
            RenderExpr::FunctionCall { .. }
            | RenderExpr::BinaryOp { .. }
            | RenderExpr::Not { .. }
            | RenderExpr::If { .. }
            | RenderExpr::Array { .. }
            | RenderExpr::Object { .. } => {
                for child in expr.children() {
                    collect_string_literals(child, out);
                }
            }
            RenderExpr::LiveBlock { .. } | RenderExpr::ColumnRef { .. } => {}
        }
    }

    /// The live GPUI render path shows only the first UTF-8 byte of a
    /// multibyte character (0xE2 of an em-dash renders as `â`), so the real
    /// `rule_card` render must stay ASCII.
    #[test]
    fn rule_card_render_has_no_mojibake_bytes() {
        let profile = parse_entity_profile(BLOCK_PROFILE_YAML).unwrap();
        let rule_card = profile
            .variants
            .iter()
            .find(|v| v.name == "rule_card")
            .expect("block profile defines a rule_card variant");
        let mut lits = Vec::new();
        collect_string_literals(&rule_card.profile.render, &mut lits);
        assert!(
            lits.iter().any(|s| s.contains("last fired")),
            "sanity: rule_card carries the 'last fired' placeholder text node: {lits:?}"
        );
        for s in &lits {
            assert!(
                !s.as_bytes().contains(&0xE2),
                "rule_card text node contains a multibyte char (0xE2 lead byte) that mangles on \
                 the live render path — keep placeholders ASCII: {s:?}"
            );
        }
    }

    #[test]
    fn split_condition_extracts_numeric_ui_lt() {
        // Pure UI-side conjunct.
        let (data, ui) = split_condition("available_width_px < 600").unwrap();
        assert!(data.is_none());
        assert_eq!(
            ui,
            Predicate::Lt {
                field: "available_width_px".into(),
                value: Value::Integer(600),
            }
        );
    }

    #[test]
    fn split_condition_extracts_numeric_ui_gte_lte() {
        let (data, ui) = split_condition("available_height_px >= 800").unwrap();
        assert!(data.is_none());
        assert_eq!(
            ui,
            Predicate::Gte {
                field: "available_height_px".into(),
                value: Value::Integer(800),
            }
        );

        let (data, ui) = split_condition("scale_factor <= 1.5").unwrap();
        assert!(data.is_none());
        assert_eq!(
            ui,
            Predicate::Lte {
                field: "scale_factor".into(),
                value: Value::Float(1.5),
            }
        );
    }

    #[test]
    fn split_condition_mixes_data_and_ui_comparison() {
        // Data-side Eq on a non-UI variable + UI-side Lt → split.
        let (data, ui) =
            split_condition("task_state == \"done\" && available_width_px < 480").unwrap();
        assert_eq!(data.as_deref(), Some("task_state == \"done\""));
        assert_eq!(
            ui,
            Predicate::Lt {
                field: "available_width_px".into(),
                value: Value::Integer(480),
            }
        );
    }

    #[test]
    fn split_condition_combines_ui_var_and_ui_comparison() {
        // Two UI conjuncts → And(Var, Lt).
        let (data, ui) = split_condition("is_focused && available_width_px < 600").unwrap();
        assert!(data.is_none());
        assert_eq!(
            ui,
            Predicate::And(vec![
                Predicate::Var("is_focused".into()),
                Predicate::Lt {
                    field: "available_width_px".into(),
                    value: Value::Integer(600),
                },
            ])
        );
    }

    #[test]
    fn split_condition_extracts_is_expanded_as_ui_predicate() {
        let (data, ui) = split_condition("is_expanded").unwrap();
        assert!(data.is_none());
        assert_eq!(ui, Predicate::Var("is_expanded".into()));
    }

    // -----------------------------------------------------------------------
    // Top-level-only `&&` splitting.
    // -----------------------------------------------------------------------

    #[test]
    fn a_double_quoted_ampersand_pair_is_not_a_conjunct_boundary() {
        let (data, ui) = split_condition(r#"view_mode == "list && table""#).unwrap();
        assert!(data.is_none(), "whole condition is UI-only, got {data:?}");
        assert_eq!(
            ui,
            Predicate::Eq {
                field: "view_mode".into(),
                value: Value::String("list && table".into()),
            }
        );
    }

    #[test]
    fn a_single_quoted_ampersand_pair_is_refused_as_one_literal_not_split() {
        let err = format!(
            "{:#}",
            split_condition("view_mode == 'list && table'").unwrap_err()
        );
        assert!(
            err.contains("literal `'list && table'`"),
            "the whole quoted text is the refused literal: {err}"
        );
    }

    #[test]
    fn an_escaped_quote_does_not_end_the_string_literal() {
        let (data, ui) = split_condition(r#"view_mode == "a\" && b""#).unwrap();
        assert!(data.is_none(), "whole condition is UI-only, got {data:?}");
        assert_eq!(
            ui,
            Predicate::Eq {
                field: "view_mode".into(),
                value: Value::String(r#"a" && b"#.into()),
            }
        );
    }

    #[test]
    fn a_quoted_ampersand_pair_survives_beside_a_real_conjunct() {
        // The quoted `&&` carries NO surrounding spaces, so a splitter that cut
        // it and rejoined with `" && "` would alter the literal.
        let (data, ui) = split_condition(r#"name == "a&&b" && is_focused"#).unwrap();
        assert_eq!(data.as_deref(), Some(r#"name == "a&&b""#));
        assert_eq!(ui, Predicate::Var("is_focused".into()));
    }

    #[test]
    fn a_backtick_literal_may_hold_an_unmatched_double_quote() {
        // Rhai backtick literal strings are verbatim: a `"` inside one does not
        // open a string, so this condition compiles and must still split.
        let (data, ui) = split_condition("x == `a\"b` && is_focused").unwrap();
        assert_eq!(data.as_deref(), Some("x == `a\"b`"));
        assert_eq!(ui, Predicate::Var("is_focused".into()));
    }

    #[test]
    fn a_backtick_literal_may_hold_an_unmatched_single_quote() {
        let (data, ui) = split_condition("x == `it's` && is_focused").unwrap();
        assert_eq!(data.as_deref(), Some("x == `it's`"));
        assert_eq!(ui, Predicate::Var("is_focused".into()));
    }

    #[test]
    fn a_backtick_literal_keeps_an_ampersand_pair_across_a_line_break() {
        // A backtick literal may span lines; the `&&` inside it is content, so
        // the literal must come out byte-identical, newline included.
        let (data, ui) = split_condition("x == `a\n&& b` && is_focused").unwrap();
        assert_eq!(data.as_deref(), Some("x == `a\n&& b`"));
        assert_eq!(ui, Predicate::Var("is_focused".into()));
    }

    #[test]
    fn a_backslash_inside_a_backtick_literal_is_not_an_escape() {
        // Verbatim: the `\` is content, so the NEXT backtick closes the
        // literal.
        let (data, ui) = split_condition("x == `a\\` && is_focused").unwrap();
        assert_eq!(data.as_deref(), Some("x == `a\\`"));
        assert_eq!(ui, Predicate::Var("is_focused".into()));
    }

    #[test]
    fn an_unterminated_backtick_literal_is_refused_naming_the_condition() {
        let outcome = split_condition("x == `a && is_focused");
        assert!(
            matches!(&outcome, Err(e) if format!("{e:#}").contains("x == `a && is_focused")),
            "unterminated backtick must be refused by its text, got {outcome:?}"
        );
    }

    #[test]
    fn a_parenthesised_ampersand_pair_is_not_a_conjunct_boundary() {
        // No TOP-LEVEL `&&` at all: the whole expression is one conjunct, and
        // it references the non-UI `is_task`, so it stays data-side intact.
        let source = "(is_focused && is_expanded) || is_task";
        let (data, ui) = split_condition(source).unwrap();
        assert_eq!(data.as_deref(), Some(source));
        assert_eq!(ui, Predicate::Always);
    }

    #[test]
    fn nested_parentheses_keep_their_inner_ampersand_pairs() {
        let (data, ui) =
            split_condition("((is_focused && is_expanded) || is_task) && available_width_px < 600")
                .unwrap();
        assert_eq!(
            data.as_deref(),
            Some("((is_focused && is_expanded) || is_task)")
        );
        assert_eq!(
            ui,
            Predicate::Lt {
                field: "available_width_px".into(),
                value: Value::Integer(600),
            }
        );
    }

    #[test]
    fn an_unbalanced_parenthesis_is_refused_naming_the_condition() {
        let outcome = split_condition("is_focused && (is_task");
        assert!(
            matches!(&outcome, Err(e) if format!("{e:#}").contains("is_focused && (is_task")),
            "unbalanced `(` must be refused by its text, got {outcome:?}"
        );
        let outcome = split_condition("is_task) && is_focused");
        assert!(
            matches!(&outcome, Err(e) if format!("{e:#}").contains("is_task) && is_focused")),
            "unbalanced `)` must be refused by its text, got {outcome:?}"
        );
    }

    #[test]
    fn an_unterminated_quote_is_refused_naming_the_condition() {
        let outcome = split_condition(r#"view_mode == "list"#);
        assert!(
            matches!(&outcome, Err(e) if format!("{e:#}").contains(r#"view_mode == "list"#)),
            "unterminated quote must be refused by its text, got {outcome:?}"
        );
    }

    fn assert_rhai_compiles(source: &str) {
        CompiledExpr::compile(&RhaiEngine::new(), source)
            .unwrap_or_else(|e| panic!("sanity: Rhai must compile `{source}`: {e}"));
    }

    fn assert_refused_naming(source: &str, reason: &str) {
        let outcome = split_condition(source);
        assert!(
            matches!(&outcome, Err(e) if format!("{e:#}").contains(source)
                && format!("{e:#}").contains(reason)),
            "`{source}` must be refused by its text with `{reason}`, got {outcome:?}"
        );
    }

    #[test]
    fn a_backtick_literal_inside_an_interpolation_keeps_its_ampersand_pair() {
        for (source, data) in [
            ("x == `${ `&&` }` && is_focused", "x == `${ `&&` }`"),
            ("x == `${`a&&b`}` && is_focused", "x == `${`a&&b`}`"),
            ("x == `p${ \"`\" }q` && is_focused", "x == `p${ \"`\" }q`"),
            (
                "x == `a${ #{k: `}`}.k }b` && is_focused",
                "x == `a${ #{k: `}`}.k }b`",
            ),
            ("x == `\\${ ` && is_focused", "x == `\\${ `"),
        ] {
            assert_rhai_compiles(source);
            let (got_data, ui) = split_condition(source).unwrap();
            assert_eq!(got_data.as_deref(), Some(data), "for `{source}`");
            assert_eq!(ui, Predicate::Var("is_focused".into()), "for `{source}`");
        }
    }

    /// Data-side conjuncts, several hiding a `&&` inside a literal or a
    /// bracket.
    const DATA_CONJUNCTS: &[&str] = &[
        "task_state == \"DONE\"",
        "tags != ()",
        "priority > 2",
        "(is_task || is_source)",
        "name == \"a&&b\"",
        "x == 'y'",
        "x == `a && b`",
        "x == `${ `&&` }`",
        "[1, 2].contains(priority)",
        "is_def_var(\"option\") && option != ()",
    ];

    fn ui_conjunct(index: usize) -> (&'static str, Predicate) {
        let var = |name: &str| Predicate::Var(name.into());
        match index {
            0 => ("is_focused", var("is_focused")),
            1 => ("!is_expanded", Predicate::Not(Box::new(var("is_expanded")))),
            2 => (
                "view_mode == \"table\"",
                Predicate::Eq {
                    field: "view_mode".into(),
                    value: Value::String("table".into()),
                },
            ),
            3 => (
                "available_width_px < 600",
                Predicate::Lt {
                    field: "available_width_px".into(),
                    value: Value::Integer(600),
                },
            ),
            4 => (
                "scale_factor >= 1.5",
                Predicate::Gte {
                    field: "scale_factor".into(),
                    value: Value::Float(1.5),
                },
            ),
            _ => unreachable!("ui conjunct {index}"),
        }
    }

    /// A conjunct is either `Ok(data index)` or `Err(ui index)`.
    fn conjunct_mix() -> impl proptest::strategy::Strategy<Value = Vec<Result<usize, usize>>> {
        use proptest::prelude::*;
        proptest::collection::vec(
            prop_oneof![
                (0..DATA_CONJUNCTS.len()).prop_map(Ok),
                (0usize..5).prop_map(Err),
            ],
            1..6,
        )
    }

    /// Joining conjuncts with top-level `&&` splits back into the data
    /// conjuncts (in order, rejoined) and the UI predicates (in order).
    fn assert_splits_back(mix: &[Result<usize, usize>]) {
        let parts: Vec<&str> = mix
            .iter()
            .map(|c| match c {
                Ok(d) => DATA_CONJUNCTS[*d],
                Err(u) => ui_conjunct(*u).0,
            })
            .collect();
        let source = parts.join(" && ");
        assert_rhai_compiles(&source);
        let data: Vec<&str> = mix
            .iter()
            .flat_map(|c| c.iter().map(|d| DATA_CONJUNCTS[*d]))
            .collect();
        let mut ui: Vec<Predicate> = mix
            .iter()
            .filter_map(|c| c.err().map(|u| ui_conjunct(u).1))
            .collect();
        let expected_ui = match ui.len() {
            0 => Predicate::Always,
            1 => ui.remove(0),
            _ => Predicate::And(ui),
        };
        let expected_data = (!data.is_empty()).then(|| data.join(" && "));
        assert_eq!(
            split_condition(&source).unwrap(),
            (expected_data, expected_ui),
            "for `{source}`"
        );
    }

    #[test]
    fn a_conjunction_splits_into_its_data_and_ui_conjuncts() {
        let fixed: [&[Result<usize, usize>]; 3] = [&[Err(0)], &[Ok(4), Err(0)], &[Ok(0), Err(3)]];
        for mix in fixed {
            assert_splits_back(mix);
        }
        proptest::proptest!(|(mix in conjunct_mix())| assert_splits_back(&mix));
    }

    #[test]
    fn a_top_level_or_beside_a_split_ampersand_pair_is_refused() {
        // `a && b || c` is `(a && b) || c`; splitting on the `&&` would give
        // `a && (b || c)`.
        for source in [
            "is_focused && is_task || x",
            "x || is_task && is_focused",
            "is_focused && is_task | x",
            "is_focused && is_task ^ x",
            "is_focused && is_task & x",
        ] {
            assert_rhai_compiles(source);
            assert_refused_naming(source, "precedence");
        }
    }

    #[test]
    fn a_top_level_statement_separator_beside_a_split_is_refused() {
        // `a && b; c` evaluates to `c`; the split `a`, `b; c` would mean `a &&
        // c`.
        assert_refused_naming("is_focused && is_task; x", "precedence");
    }

    #[test]
    fn a_top_level_or_without_a_split_stays_whole() {
        let source = "is_task || is_focused";
        let (data, ui) = split_condition(source).unwrap();
        assert_eq!(data.as_deref(), Some(source));
        assert_eq!(ui, Predicate::Always);
    }

    #[test]
    fn a_comment_in_a_condition_is_refused() {
        for source in [
            "is_task /* && */ && is_focused",
            "is_task // it's\n && is_focused",
        ] {
            assert_rhai_compiles(source);
            assert_refused_naming(source, "comment");
        }
    }

    #[test]
    fn brackets_and_braces_keep_their_inner_ampersand_pairs() {
        for (source, data) in [
            ("[is_focused && x][0] && is_focused", "[is_focused && x][0]"),
            ("#{a: x && y}.a && is_focused", "#{a: x && y}.a"),
        ] {
            assert_rhai_compiles(source);
            let (got_data, ui) = split_condition(source).unwrap();
            assert_eq!(got_data.as_deref(), Some(data), "for `{source}`");
            assert_eq!(ui, Predicate::Var("is_focused".into()), "for `{source}`");
        }
        assert_refused_naming("[is_task) && is_focused", "unbalanced");
    }

    #[test]
    fn a_raw_string_literal_keeps_its_ampersand_pair() {
        let source = r##"x == #"a"&&"# && is_focused"##;
        assert_rhai_compiles(source);
        let (data, ui) = split_condition(source).unwrap();
        assert_eq!(data.as_deref(), Some(r##"x == #"a"&&"#"##));
        assert_eq!(ui, Predicate::Var("is_focused".into()));

        let source = r###"x == ##"x"#&&"## && is_focused"###;
        assert_rhai_compiles(source);
        let (data, ui) = split_condition(source).unwrap();
        assert_eq!(data.as_deref(), Some(r###"x == ##"x"#&&"##"###));
        assert_eq!(ui, Predicate::Var("is_focused".into()));
    }

    #[test]
    fn an_unterminated_raw_string_is_refused_naming_the_condition() {
        // Rhai accepts it, reading to the end of the source; refusing keeps a
        // likely typo from reaching the frontend as a predicate.
        assert_refused_naming(r##"is_focused && x == #"a"##, "unterminated raw string");
    }

    /// A condition that does not split refuses its type's whole profile, so
    /// every shipped profile's conditions must split.
    #[test]
    fn every_shipped_profile_condition_splits() {
        let dir = std::path::PathBuf::from(
            std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR at run time"),
        )
        .join("../../assets/default/types");
        let mut conditions = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let yaml = std::fs::read_to_string(&path).unwrap();
            if !yaml.lines().any(|l| l.starts_with("entity_name:")) {
                continue;
            }
            let parsed = parse_profile_yaml(&yaml).unwrap();
            for variant in &parsed.variants {
                let Some(condition) = &variant.condition else {
                    continue;
                };
                let split = split_condition(&condition.source).unwrap_or_else(|e| {
                    panic!("{} variant '{}': {e:#}", path.display(), variant.name)
                });
                println!(
                    "{} | {} | {} -> {split:?}",
                    path.file_name().unwrap().to_string_lossy(),
                    variant.name,
                    condition.source
                );
                conditions += 1;
            }
        }
        assert!(
            conditions > 0,
            "sanity: found no shipped condition under {dir:?}"
        );
    }

    #[test]
    fn a_ui_condition_literal_beyond_f64_is_refused_naming_it() {
        let outcome = parse_conjunct_to_predicate("zoom > 1e999");
        assert!(
            matches!(&outcome, Err(e) if format!("{e:#}").contains("`1e999`")),
            "a literal beyond f64 must be refused by its text, got {outcome:?}"
        );
    }

    /// `(count, reads)`: the fields `f0..f<count>` and the pairs `(i, j)` for
    /// "field `i` reads field `j`", any pair allowed.
    type DrawnFields = (usize, Vec<(usize, usize)>);

    fn computed_fields() -> impl proptest::strategy::Strategy<Value = DrawnFields> {
        use proptest::prelude::*;
        (0..=8usize).prop_flat_map(|count| {
            let field = 0..count.max(1);
            let most = if count == 0 { 0 } else { 12 };
            (
                Just(count),
                proptest::collection::vec((field.clone(), field), 0..=most),
            )
        })
    }

    /// Sorts the drawn fields and compares with a reachability table over the
    /// drawn edges. Returns the text of the refusal, if there was one.
    fn assert_sorted_or_refused((count, reads): &DrawnFields) -> Option<String> {
        let read_by = |i: usize| reads.iter().filter(move |(from, _)| *from == i);
        let raw: BTreeMap<String, String> = (0..*count)
            .map(|i| {
                let source: String = read_by(i).map(|(_, j)| format!(" + f{j}")).collect();
                (format!("f{i}"), format!("1{source}"))
            })
            .collect();

        let mut reaches = [[false; 8]; 8];
        for &(i, j) in reads.iter().filter(|(i, j)| i != j) {
            reaches[i][j] = true;
        }
        for via in 0..8 {
            for i in 0..8 {
                for j in 0..8 {
                    reaches[i][j] |= reaches[i][via] && reaches[via][j];
                }
            }
        }
        let circular = (0..8).any(|i| reaches[i][i]);

        match parse_and_sort_computed_fields(&RhaiEngine::new(), &raw) {
            Ok(fields) => {
                assert!(!circular, "accepted a cycle: {raw:?}");
                let order: Vec<&str> = fields.iter().map(|f| f.name()).collect();
                let mut names = order.clone();
                names.sort();
                assert_eq!(
                    names,
                    raw.keys().map(String::as_str).collect::<Vec<_>>(),
                    "each field exactly once"
                );
                let position = |i: usize| {
                    let name = format!("f{i}");
                    order.iter().position(|n| *n == name).unwrap()
                };
                for &(i, j) in reads.iter().filter(|(i, j)| i != j) {
                    assert!(
                        position(j) < position(i),
                        "f{j} must precede f{i}: {order:?}"
                    );
                }
                None
            }
            Err(e) => {
                let text = format!("{e:#}");
                assert!(circular, "refused fields without a cycle: {text}");
                let cycle: Vec<usize> = text
                    .rsplit(": ")
                    .next()
                    .unwrap()
                    .split(" -> ")
                    .map(|name| {
                        let index = name.strip_prefix('f').unwrap_or(name);
                        index
                            .parse()
                            .unwrap_or_else(|e| panic!("`{name}` is no field ({e}): {text}"))
                    })
                    .collect();
                assert!(cycle.len() > 2, "a cycle has two fields or more: {text}");
                assert_eq!(cycle.first(), cycle.last(), "the text is a circle: {text}");
                for step in cycle.windows(2) {
                    assert!(
                        reads.contains(&(step[0], step[1])),
                        "f{} does not read f{}: {text}",
                        step[0],
                        step[1]
                    );
                }
                Some(text)
            }
        }
    }

    #[test]
    fn computed_fields_are_sorted_or_refused_with_their_cycle() {
        let accepted: [DrawnFields; 5] = [
            (0, vec![]),
            (1, vec![]),
            (1, vec![(0, 0)]),
            (2, vec![(1, 0)]),
            (2, vec![(0, 1)]),
        ];
        for fields in &accepted {
            assert_eq!(assert_sorted_or_refused(fields), None);
        }
        let refused: [DrawnFields; 3] = [
            (2, vec![(0, 1), (1, 0)]),
            (3, vec![(0, 1), (1, 0), (2, 0)]),
            (3, vec![(0, 1), (1, 2), (2, 1)]),
        ];
        for fields in &refused {
            assert!(assert_sorted_or_refused(fields).is_some(), "{fields:?}");
        }

        let (sorted, circular) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
        proptest::proptest!(|(fields in computed_fields())| {
            let count = match assert_sorted_or_refused(&fields) {
                None => &sorted,
                Some(_) => &circular,
            };
            count.set(count.get() + 1);
        });
        println!("sorted {}, refused {}", sorted.get(), circular.get());
        assert!(sorted.get() > 0 && circular.get() > 0);
    }

    #[test]
    fn a_profile_for_an_unnameable_entity_is_refused() {
        let err = parse_entity_profile("entity_name: a b\n").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("`entity_name`"), "{msg}");
        assert!(msg.contains("is not a valid entity name"), "{msg}");
    }

    #[test]
    fn test_parse_entity_profile_basic() {
        let yaml = r#"
entity_name: block

computed:
  is_task: "= task_state != ()"

variants:
  - name: task
    condition: "= is_task"
    render: 'row(col("content"))'
  - name: default
    render: 'row(col("content"))'
"#;
        let profile = parse_entity_profile(yaml).unwrap();
        assert_eq!(profile.entity_name, "block");
        assert_eq!(profile.computed_fields.len(), 1);
        assert_eq!(profile.computed_fields[0].name(), "is_task");
        assert_eq!(profile.variants.len(), 2);
        assert_eq!(profile.variants[0].name, "task");
    }

    fn make_test_profile(yaml: &str) -> EntityProfile {
        parse_entity_profile(yaml).unwrap()
    }

    #[test]
    fn test_resolve_default() {
        let profile = make_test_profile(
            r#"
entity_name: block
computed: {}
variants:
  - name: task
    condition: "= task_state != ()"
    render: 'row(col("content"))'
  - name: default
    render: 'row(col("content"))'
"#,
        );

        let mut row = HashMap::new();
        row.insert(
            "content".to_string(),
            holon_api::Value::String("hello".to_string()),
        );
        let resolved = profile.resolve(&row, &RhaiEngine::new()).unwrap();
        assert_eq!(resolved.name, "default");
    }

    /// The `bullet_shape` computed field (block_profile.yaml) picks the ringed
    /// `orgmode` glyph for a collapsed block (which always has hidden children)
    /// and the plain `circle` dot otherwise. A missing `collapsed` column
    /// leaves the field unbound, so `icon`'s `"circle"` default takes over
    /// — the dot.
    #[test]
    fn bullet_shape_ring_when_collapsed_else_dot() {
        let profile = make_test_profile(
            r#"
entity_name: block
computed:
  bullet_shape: 'if collapsed != () && collapsed != 0 { "orgmode" } else { "circle" }'
variants:
  - name: default
    render: 'row(col("content"))'
"#,
        );
        let engine = RhaiEngine::new();

        let row = |collapsed: Option<i64>| {
            let mut r = HashMap::new();
            r.insert("id".to_string(), Value::String("block:x".to_string()));
            if let Some(c) = collapsed {
                r.insert("collapsed".to_string(), Value::Integer(c));
            }
            r
        };

        assert_eq!(
            profile
                .compute_fields_only(&row(Some(1)), &engine, &entity_dispatch())
                .get("bullet_shape"),
            Some(&Value::String("orgmode".to_string())),
            "collapsed block → ringed orgmode bullet"
        );
        assert_eq!(
            profile
                .compute_fields_only(&row(Some(0)), &engine, &entity_dispatch())
                .get("bullet_shape"),
            Some(&Value::String("circle".to_string())),
            "expanded/leaf block → plain circle dot"
        );
        // Absent `collapsed`: the field is unbound (not a "orgmode"), so the
        // icon name falls back to its default dot.
        let out = profile.compute_fields_only(&row(None), &engine, &entity_dispatch());
        assert_ne!(
            out.get("bullet_shape"),
            Some(&Value::String("orgmode".to_string())),
            "missing collapsed must never yield the ring"
        );
    }

    #[test]
    fn test_resolve_variant() {
        let profile = make_test_profile(
            r#"
entity_name: block
computed: {}
variants:
  - name: task
    condition: "= task_state != ()"
    render: 'row(col("content"))'
  - name: default
    render: 'row(col("content"))'
"#,
        );

        let mut row = HashMap::new();
        row.insert(
            "content".to_string(),
            holon_api::Value::String("hello".to_string()),
        );
        row.insert(
            "task_state".to_string(),
            holon_api::Value::String("TODO".to_string()),
        );
        let resolved = profile.resolve(&row, &RhaiEngine::new()).unwrap();
        assert_eq!(resolved.name, "task");
    }

    #[test]
    fn test_resolve_variant_from_nested_properties() {
        let profile = make_test_profile(
            r#"
entity_name: block
computed: {}
variants:
  - name: task
    condition: "= task_state != ()"
    render: 'row(col("content"))'
  - name: default
    render: 'row(col("content"))'
"#,
        );

        // task_state nested inside properties (as it comes from `from children`
        // queries)
        let mut props = HashMap::new();
        props.insert(
            "task_state".to_string(),
            holon_api::Value::String("DOING".to_string()),
        );
        let mut row = HashMap::new();
        row.insert(
            "content".to_string(),
            holon_api::Value::String("hello".to_string()),
        );
        row.insert("properties".to_string(), holon_api::Value::Object(props));
        let resolved = profile.resolve(&row, &RhaiEngine::new()).unwrap();
        assert_eq!(resolved.name, "task");
    }

    #[test]
    fn test_resolve_preferred_variant() {
        let profile = make_test_profile(
            r#"
entity_name: block
computed: {}
variants:
  - name: compact
    condition: "= true"
    render: 'row(col("content"))'
  - name: detailed
    condition: "= true"
    render: 'row(col("content"))'
"#,
        );

        let row = HashMap::new();
        let resolved = profile.resolve(&row, &RhaiEngine::new()).unwrap();
        // Both variants have equal priority (default 0).
        // Stable sort preserves YAML order → "compact" wins as first match.
        assert_eq!(resolved.name, "compact");
    }

    #[test]
    fn test_resolve_with_computed_fields() {
        let profile = make_test_profile(
            r#"
entity_name: block
computed:
  is_task: "= task_state != ()"
variants:
  - name: task
    condition: "= is_task"
    render: 'row(col("content"))'
  - name: default
    render: 'row(col("content"))'
"#,
        );

        let mut row = HashMap::new();
        row.insert(
            "task_state".to_string(),
            holon_api::Value::String("TODO".to_string()),
        );
        let resolved = profile.resolve(&row, &RhaiEngine::new()).unwrap();
        assert_eq!(resolved.name, "task");
    }

    #[test]
    fn test_resolve_with_computed_returns_values() {
        let profile = make_test_profile(
            r#"
entity_name: block
computed:
  greeting: '= "hello " + content'
  upper_len: '= len(content)'
variants:
  - name: default
    render: 'row(col("content"))'
"#,
        );

        let mut row = HashMap::new();
        row.insert(
            "content".to_string(),
            holon_api::Value::String("world".to_string()),
        );
        let (profile_result, computed) = profile.resolve_with_computed(&row, &RhaiEngine::new());
        assert_eq!(profile_result.unwrap().name, "default");
        assert_eq!(
            computed.get("greeting"),
            Some(&holon_api::Value::String("hello world".to_string()))
        );
        assert_eq!(
            computed.get("upper_len"),
            Some(&holon_api::Value::Integer(5))
        );
    }

    #[test]
    fn test_entity_profile_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<EntityProfile>();
        assert_send_sync::<ProfileResolver>();
    }

    #[test]
    fn test_extract_widget_names() {
        let expr = parse_render_text(
            r#"row(state_toggle(col("task_state")), spacer(8), editable_text(col("content")))"#,
        )
        .unwrap();
        let names = holon_api::extract_widget_names(&expr);
        assert!(names.contains("row"));
        assert!(names.contains("state_toggle"));
        assert!(names.contains("spacer"));
        assert!(names.contains("editable_text"));
        assert_eq!(names.len(), 4);
    }

    #[test]
    fn test_ui_info_filtering() {
        let profile = make_test_profile(
            r#"
entity_name: block
computed: {}
variants:
  - name: tree_view
    condition: "= true"
    render: 'tree(col("id"))'
"#,
        );

        // With permissive UiInfo, variant is kept
        let permissive = holon_api::UiInfo::permissive();
        let filtered = ProfileResolver::filter_profile(&profile, &permissive);
        assert_eq!(filtered.variants.len(), 1);

        // With UiInfo that only has editable_text, tree variant is dropped
        let mut limited_widgets = std::collections::HashSet::new();
        limited_widgets.insert("editable_text".to_string());
        let limited = holon_api::UiInfo {
            available_widgets: limited_widgets,
            screen_size: None,
        };
        let filtered = ProfileResolver::filter_profile(&profile, &limited);
        assert_eq!(filtered.variants.len(), 0);
    }

    #[test]
    fn test_split_condition_pure_ui() {
        let (data, ui) = split_condition("is_focused").unwrap();
        assert!(data.is_none());
        assert_eq!(ui, Predicate::Var("is_focused".into()));
    }

    #[test]
    fn test_split_condition_pure_data() {
        let (data, ui) = split_condition("is_task").unwrap();
        assert_eq!(data.as_deref(), Some("is_task"));
        assert_eq!(ui, Predicate::Always);
    }

    #[test]
    fn test_split_condition_mixed() {
        let (data, ui) = split_condition("is_source && is_focused").unwrap();
        assert_eq!(data.as_deref(), Some("is_source"));
        assert_eq!(ui, Predicate::Var("is_focused".into()));
    }

    #[test]
    fn test_split_condition_ui_eq() {
        let (data, ui) = split_condition(r#"is_source && view_mode == "table""#).unwrap();
        assert_eq!(data.as_deref(), Some("is_source"));
        assert_eq!(
            ui,
            Predicate::Eq {
                field: "view_mode".into(),
                value: holon_api::Value::String("table".into())
            }
        );
    }

    #[test]
    fn test_split_condition_all_data() {
        let (data, ui) = split_condition("task_state != () && priority > 0").unwrap();
        assert_eq!(data.as_deref(), Some("task_state != () && priority > 0"));
        assert_eq!(ui, Predicate::Always);
    }

    // -----------------------------------------------------------------------
    // Program marking / rule-card render variant. These resolve the REAL
    // block_profile.yaml, so a change to `is_program` or the variant precedence
    // fails here.
    // -----------------------------------------------------------------------

    const BLOCK_PROFILE_YAML: &str =
        include_str!("../../../assets/default/types/block_profile.yaml");
    const PERSON_PROFILE_YAML: &str =
        include_str!("../../../assets/default/types/person_profile.yaml");
    const COLLECTION_PROFILE_YAML: &str =
        include_str!("../../../assets/default/types/collection_profile.yaml");

    /// Every lookup function a SHIPPED computed field calls must be one the
    /// engine registers — otherwise the field errors at eval and silently
    /// degrades to () at WARN. This is the same
    /// check the boot path runs; a red here means a bundled profile references
    /// an unregistered lookup.
    #[test]
    fn bundled_profiles_only_call_registered_lookups() {
        for (name, yaml) in [
            ("block", BLOCK_PROFILE_YAML),
            ("person", PERSON_PROFILE_YAML),
            ("collection", COLLECTION_PROFILE_YAML),
        ] {
            let profile = parse_profile_yaml(yaml).expect("bundled profile parses");
            validate_lookups_registered(&profile).unwrap_or_else(|e| {
                panic!("bundled profile '{name}' has an unregistered lookup: {e:#}")
            });
        }
    }

    /// The check FIRES: a computed field calling a function that is neither a
    /// Rhai builtin nor a registered lookup fails loud, naming both the field
    /// and the function — the boot guard, not a render-time WARN.
    #[test]
    fn validate_flags_an_unregistered_lookup() {
        let profile: ParsedProfile = serde_yaml::from_str(
            "entity_name: block\ncomputed:\n  bad: 'ghost_lookup(id) != ()'\n",
        )
        .unwrap();
        let err = validate_lookups_registered(&profile)
            .expect_err("an unregistered lookup must fail loud");
        let msg = format!("{err:#}");
        assert!(msg.contains("ghost_lookup"), "names the function: {msg}");
        assert!(msg.contains("bad"), "names the field: {msg}");
    }

    /// The registered lookups (`query_source`, `rule_sibling`) and the builtin
    /// `is_def_var` all pass — the check is not over-eager.
    #[test]
    fn validate_accepts_registered_lookups_and_builtins() {
        let profile: ParsedProfile = serde_yaml::from_str(
            "entity_name: block\ncomputed:\n  ok: 'is_def_var(\"x\") && query_source(id) != () && rule_sibling(parent_id) == ()'\n",
        )
        .unwrap();
        validate_lookups_registered(&profile).expect("registered lookups + builtins are accepted");
    }

    /// A computed field using the two most natural Rhai stdlib forms — the
    /// `in` operator, which lowers to a `contains` call, and free-form
    /// `len(tags)` — must NOT be flagged as an unregistered lookup, or boot
    /// refuses the profile.
    #[test]
    fn validate_does_not_flag_rhai_stdlib_free_functions() {
        let profile: ParsedProfile = serde_yaml::from_str(
            "entity_name: block\ncomputed:\n  ok: '(\"x\" in tags) && len(tags) > 0 && type_of(tags) == \"array\"'\n",
        )
        .unwrap();
        // Prove the `in`→contains lowering + free `len`/`type_of` are actually
        // present in the analysed AST (else the test would pass vacuously).
        let compiled = CompiledExpr::compile(
            &holon_api::unoptimized_engine(),
            &profile.computed["ok"].expr,
        )
        .unwrap();
        let called = holon_api::referenced_functions(&compiled.ast);
        assert!(
            called.contains("contains"),
            "`in` lowers to contains: {called:?}"
        );
        assert!(called.contains("len"), "free len present: {called:?}");
        validate_lookups_registered(&profile)
            .expect("Rhai stdlib free functions must never be flagged as unregistered lookups");
    }

    /// Rhai engine with the DB-backed lookups the block profile's computed
    /// fields call. `rule_sibling(parent_id)` returns a non-unit row iff
    /// `parent_id` names a headline that owns a rule head — i.e. the caller
    /// is that rule's trigger sibling. `query_source` is
    /// stubbed empty (no block in these rows has query-source children).
    fn engine_with_rule_parent(rule_parent: &'static str) -> RhaiEngine {
        let mut engine = RhaiEngine::new();
        engine.register_fn("rule_sibling", move |parent_id: String| -> rhai::Dynamic {
            if parent_id == rule_parent {
                rhai::Dynamic::from(rhai::Map::new())
            } else {
                rhai::Dynamic::UNIT
            }
        });
        engine.register_fn("query_source", |_: String| -> rhai::Dynamic {
            rhai::Dynamic::UNIT
        });
        engine
    }

    fn source_row(id: &str, parent: &str, lang: &str) -> HashMap<String, holon_api::Value> {
        use holon_api::Value;
        let mut row = HashMap::new();
        row.insert("id".into(), Value::String(id.into()));
        row.insert("parent_id".into(), Value::String(parent.into()));
        row.insert("content_type".into(), Value::String("source".into()));
        row.insert("source_language".into(), Value::String(lang.into()));
        row.insert("content".into(), Value::String("<source body>".into()));
        row
    }

    fn variant_for(row: &HashMap<String, holon_api::Value>, engine: &RhaiEngine) -> String {
        parse_entity_profile(BLOCK_PROFILE_YAML)
            .unwrap()
            .resolve(row, engine)
            .expect("a variant (or default) must resolve")
            .name
            .clone()
    }

    #[test]
    fn rule_head_renders_rule_card() {
        // A `holon_rule` head is program → routed to the rule card, never a
        // query.
        let engine = engine_with_rule_parent("block:journal-auto-create");
        let row = source_row("block:rule", "block:journal-auto-create", "holon_rule");
        assert_eq!(variant_for(&row, &engine), "rule_card");
    }

    #[test]
    fn trigger_sibling_renders_rule_card_not_query_result() {
        // The `holon_sql` trigger sibling of a rule is program via the
        // discovery join (clause b). Priority 0 wins over the `holon_source`
        // spacer that its language would otherwise match — it renders the card,
        // NOT a query result and NOT a hidden spacer.
        let engine = engine_with_rule_parent("block:journal-auto-create");
        let row = source_row("block:trigger", "block:journal-auto-create", "holon_sql");
        let variant = variant_for(&row, &engine);
        assert_eq!(variant, "rule_card");
        assert_ne!(variant, "source");
    }

    #[test]
    fn normal_holon_query_source_is_not_program() {
        // A holon_prql query source with NO rule sibling stays hidden machinery
        // (the `holon_source` spacer) — it must NOT be diverted to the rule
        // card.
        let engine = engine_with_rule_parent("block:journal-auto-create");
        let row = source_row("block:q", "block:journals", "holon_prql");
        let variant = variant_for(&row, &engine);
        assert_ne!(variant, "rule_card");
        assert_eq!(variant, "holon_source");
    }

    #[test]
    fn plain_source_block_still_renders_query_result() {
        // A non-holon source block (not machinery, not a rule) still renders as
        // a query result — the `source` variant, gated on `!is_program`.
        let engine = engine_with_rule_parent("block:journal-auto-create");
        let row = source_row("block:py", "block:page", "python");
        assert_eq!(variant_for(&row, &engine), "source");
    }

    #[test]
    fn legacy_action_head_surfaces_deprecation_on_card() {
        // A retired `action`-language head is still program (rule card) and the
        // deprecation is surfaced: `is_legacy_rule` is true so the card's
        // `if_col` renders its loud error line.
        let engine = engine_with_rule_parent("block:journal-auto-create");
        let row = source_row("block:legacy", "block:journal-auto-create", "action");
        let (profile, computed) = parse_entity_profile(BLOCK_PROFILE_YAML)
            .unwrap()
            .resolve_with_computed(&row, &engine);
        assert_eq!(profile.expect("variant resolves").name, "rule_card");
        assert_eq!(
            computed.get("is_program"),
            Some(&holon_api::Value::Boolean(true))
        );
        assert_eq!(
            computed.get("is_legacy_rule"),
            Some(&holon_api::Value::Boolean(true))
        );
    }

    /// A rule-trigger / aggregate query row that carries NO entity-shaped
    /// `id` (e.g. `SELECT date('now','localtime') AS name`) renders as a plain
    /// VALUE row (its columns, shown directly) — NOT a "⚠ unresolved"
    /// warning, since a value row is a legitimate display case.
    #[test]
    fn value_row_renders_plainly_instead_of_panicking() {
        let mut row: HashMap<String, Value> = HashMap::new();
        row.insert("_rowid".to_string(), Value::Integer(1));
        row.insert("name".to_string(), Value::String("2026-07-10".to_string()));

        let profile = value_row_profile(&row);
        assert_eq!(profile.name, "value-row");
        let RenderExpr::Literal {
            value: Value::String(text),
        } = &profile.render
        else {
            panic!(
                "value-row profile must render a string literal, got {:?}",
                profile.render
            );
        };
        // The user column is shown plainly, no warning marker, and the internal
        // `_rowid` bookkeeping column is hidden.
        assert!(
            !text.contains("unresolved"),
            "value row must NOT carry a degraded/unresolved marker: {text}"
        );
        assert!(
            text.contains("name: 2026-07-10"),
            "row data missing: {text}"
        );
        assert!(
            !text.contains("_rowid"),
            "internal column must be hidden: {text}"
        );
    }

    /// The CONTRACT seam: a caller that DECLARES it needs an entity row
    /// (`resolve_entity_required`) must FAIL LOUD when handed a value row,
    /// rather than silently rendering it.
    #[test]
    fn entity_required_resolution_fails_loud_on_value_row() {
        use holon_api::ProfileResolving;

        // Minimal resolver exercising the trait's DEFAULT
        // `resolve_entity_required` (the contract seam). Entity rows resolve to
        // a dummy profile; the value branch bails before ever calling
        // `resolve_with_computed`.
        struct MockResolver;
        impl ProfileResolving for MockResolver {
            fn resolve(&self, _: &HashMap<String, Value>) -> Arc<RenderProfile> {
                Arc::new(RenderProfile {
                    name: "mock".to_string(),
                    render: RenderExpr::Literal { value: Value::Null },
                    operations: vec![],
                    variants: vec![],
                })
            }
            fn resolve_with_computed(
                &self,
                row: &HashMap<String, Value>,
            ) -> (Arc<RenderProfile>, HashMap<String, Value>) {
                (self.resolve(row), HashMap::new())
            }
            fn resolve_batch(&self, rows: &[HashMap<String, Value>]) -> Vec<Arc<RenderProfile>> {
                rows.iter().map(|r| self.resolve(r)).collect()
            }
        }

        let resolver = MockResolver;
        let mut value_row: HashMap<String, Value> = HashMap::new();
        value_row.insert("name".to_string(), Value::String("2026-07-10".to_string()));

        let err = resolver
            .resolve_entity_required(&value_row)
            .expect_err("entity-required resolution must reject a value row");
        let msg = err.to_string();
        assert!(
            msg.contains("requires an ENTITY row") && msg.contains("VALUE row"),
            "contract error must name the violation: {msg}"
        );

        // An entity-shaped row passes the contract gate.
        let mut entity_row: HashMap<String, Value> = HashMap::new();
        entity_row.insert("id".to_string(), Value::String("block:abc".to_string()));
        assert!(
            resolver.resolve_entity_required(&entity_row).is_ok(),
            "entity row must satisfy the entity-required contract"
        );
    }

    // -----------------------------------------------------------------------
    // Type-aware binding. These use the REAL block
    // EntityProfile built from the TypeDefinition (so `declared_columns` is
    // populated), exercising the classification that silences the
    // task_state-class flood while surfacing declared-column projection gaps.
    // -----------------------------------------------------------------------

    /// The block `EntityProfile` with `declared_columns` populated (the prod
    /// shape, not the YAML-only `parse_entity_profile` fixture).
    fn block_profile_with_schema() -> EntityProfile {
        let registry = crate::type_registry::create_default_registry().unwrap();
        crate::type_registry::type_profiles_from_registry(
            &registry,
            &holon_conditions::ConditionBus::new(),
        )
        .into_iter()
        .find(|p| p.entity_name.as_str() == "block")
        .expect("block profile must exist in the default registry")
    }

    #[test]
    fn declared_columns_separate_columns_from_optional_properties() {
        let profile = block_profile_with_schema();
        // Declared persistent columns → LOUD when missing.
        for col in ["content_type", "source_language", "content", "parent_id"] {
            assert!(
                profile.declared_columns.contains(col),
                "'{col}' must be a declared block column"
            );
        }
        // task_state is an optional PROPERTY (flattened from `properties`), not
        // a declared column → structurally-absent → silent.
        assert!(
            !profile.declared_columns.contains("task_state"),
            "task_state is a property, must NOT be a declared column (else the \
             dominant boot flood would become loud noise)"
        );
    }

    #[test]
    fn computed_fields_carry_the_required_columns_that_drive_classification() {
        let profile = block_profile_with_schema();
        let required = |name: &str| {
            profile
                .computed_fields
                .iter()
                .find(|f| f.name() == name)
                .map(|f| f.expr().required_columns.clone())
                .unwrap_or_else(|| panic!("computed field '{name}' missing"))
        };
        assert!(required("is_task").contains("task_state"));
        assert!(required("is_page_row").contains("tags"));
        assert!(required("is_legacy_rule").contains("source_language"));
    }

    /// The synthetic creation-slot row is a PROJECTION of the entity like any
    /// other: it must carry the declared schema, or every computed field over a
    /// column the YAML `virtual_child:` block happens not to set reports a
    /// projection gap it cannot possibly have (the row is built in-process).
    #[test]
    fn creation_slot_defaults_cover_every_declared_column() {
        let profile = block_profile_with_schema();
        let declared = profile.declared_columns.clone();
        let config = profile
            .virtual_child
            .expect("block declares a virtual_child creation slot");
        let missing: Vec<&String> = declared
            .iter()
            .filter(|c| !config.defaults.contains_key(*c))
            .collect();
        assert!(
            missing.is_empty(),
            "creation-slot row would omit declared block columns {missing:?}"
        );
    }

    /// The widening must not depend on WHICH source a profile came from.
    /// `build_cache` inserts org-sourced profiles directly (no
    /// type-registry seat on that path), so the guarantee has to hold at the
    /// cache funnel itself.
    #[test]
    fn org_sourced_profile_reaching_the_cache_is_widened() {
        let profile = EntityProfile {
            entity_name: EntityName::new("widget"),
            variants: vec![],
            computed_fields: vec![],
            virtual_child: Some(holon_api::entity_profile::VirtualChildConfig {
                defaults: HashMap::from([(
                    "content".to_string(),
                    holon_api::Value::String(String::new()),
                )]),
            }),
            declared_columns: ["collapsed", "source_language"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            render_requirements: Default::default(),
        };
        let mut row: holon_api::entity::StorageEntity = HashMap::new();
        row.insert(
            "id".into(),
            holon_api::Value::String("block:widget".to_string()),
        );
        let source = LiveData::new(
            vec![row],
            |_| Ok("widget".to_string()),
            move |_| Ok(profile.clone()),
        );

        let cache =
            ProfileResolver::build_cache(&source.read(), &holon_api::UiInfo::permissive(), &[]);
        let defaults = cache
            .get("widget")
            .expect("org-sourced profile is cached")
            .virtual_child
            .as_ref()
            .expect("virtual_child survives caching")
            .defaults
            .clone();
        for col in ["collapsed", "source_language"] {
            assert!(
                defaults.contains_key(col),
                "org-sourced creation slot omits declared column '{col}'"
            );
        }
    }

    #[test]
    fn heterogeneous_plain_block_row_produces_no_error_and_typed_nulls() {
        // A plain block missing task_state AND tags.
        // Type-aware binding must yield is_task=Null / is_page_row=Null WITHOUT
        // any Rhai "Variable not found", and the dependent embedded_page
        // condition must NOT type-error (the Seat-B cascade) — it just resolves
        // to a non-embedded variant.
        let profile = block_profile_with_schema();
        let engine = RhaiEngine::new();
        let mut row: HashMap<String, Value> = HashMap::new();
        row.insert("id".into(), Value::String("block:plain".into()));
        row.insert("parent_id".into(), Value::String("block:root".into()));
        row.insert("content".into(), Value::String("hello".into()));
        row.insert("content_type".into(), Value::String("text".into()));
        row.insert("source_language".into(), Value::Null);

        let (resolved, computed) = profile.resolve_with_computed(&row, &engine);
        // Unbound computed fields surface as Null (row shape preserved), not
        // errors.
        assert_eq!(computed.get("is_task"), Some(&Value::Null));
        assert_eq!(computed.get("is_page_row"), Some(&Value::Null));
        // A variant still resolves (no panic, no cascade abort); embedded_page
        // — which ANDs the unbound is_page_row — is NOT selected.
        let name = resolved.expect("a variant must resolve").name.clone();
        assert_ne!(name, "embedded_page");
        assert_ne!(name, "embedded_page_expanded");
    }

    fn derived_field_conditions(
        bus: &holon_conditions::ConditionBus,
    ) -> Vec<(String, String, String)> {
        bus.current()
            .into_iter()
            .filter_map(|c| match c.reason {
                holon_conditions::ConditionKind::DerivedFieldNotComputed {
                    block_id,
                    field,
                    reason,
                } => Some((block_id, field, reason)),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_refused_computed_field_is_disclosed_until_it_computes_again() {
        type Seat = fn(&ProfileResolver, &HashMap<String, Value>);
        let seats: [(&str, Seat); 3] = [
            ("resolve_computed_only", |r, row| {
                r.resolve_computed_only(row, &entity_dispatch());
            }),
            ("resolve_with_computed", |r, row| {
                r.resolve_with_computed(row);
            }),
            ("resolve_with_variants", |r, row| {
                r.resolve_with_variants(row);
            }),
        ];
        for (seat_name, seat) in seats {
            let bus = Arc::new(holon_conditions::ConditionBus::new());
            let resolver = ProfileResolver::with_type_profiles(
                holon_api::live_data::LiveData::new(
                    Vec::new(),
                    |_| Ok(String::new()),
                    |_| anyhow::bail!("no profile source"),
                ),
                holon_api::UiInfo::default(),
                LiveEntities::new(),
                HashMap::new(),
                vec![make_test_profile(
                    r#"
entity_name: thing
computed:
  ratio: 'base * 10.0'
variants:
  - name: default
    render: 'row(col("content"))'
"#,
                )],
                TypeRegistry::new().vault_profile_claims(),
                bus.clone(),
            );
            let row = |base: f64| {
                HashMap::from([
                    ("id".to_string(), Value::String("thing:one".to_string())),
                    ("base".to_string(), Value::Float(base)),
                ])
            };

            seat(&resolver, &row(1e308));
            let raised = derived_field_conditions(&bus);
            assert_eq!(raised.len(), 1, "{seat_name}: {raised:?}");
            let (block_id, field, reason) = &raised[0];
            assert_eq!((block_id.as_str(), field.as_str()), ("thing:one", "ratio"));
            assert!(
                reason.contains("non-finite float inf from base * 10.0"),
                "{seat_name}: {reason}"
            );

            seat(&resolver, &row(1.0));
            assert_eq!(
                derived_field_conditions(&bus),
                Vec::new(),
                "{seat_name}: a successful evaluation clears the condition"
            );
        }
    }

    #[tokio::test]
    async fn a_sidecar_success_does_not_clear_a_resolver_condition() {
        let bus = Arc::new(holon_conditions::ConditionBus::new());
        let resolver = ProfileResolver::with_type_profiles(
            holon_api::live_data::LiveData::new(
                Vec::new(),
                |_| Ok(String::new()),
                |_| anyhow::bail!("no profile source"),
            ),
            holon_api::UiInfo::default(),
            LiveEntities::new(),
            HashMap::new(),
            vec![make_test_profile(
                r#"
entity_name: thing
computed:
  ratio: 'base * 10.0'
variants:
  - name: default
    render: 'row(col("content"))'
"#,
            )],
            TypeRegistry::new().vault_profile_claims(),
            bus.clone(),
        );
        let row = HashMap::from([
            ("id".to_string(), Value::String("thing:one".to_string())),
            ("base".to_string(), Value::Float(1e308)),
        ]);
        resolver.resolve_with_computed(&row);
        assert_eq!(derived_field_conditions(&bus).len(), 1);

        bus.clear(&holon_conditions::ConditionKey::derived_field_not_computed(
            holon_conditions::DerivedFieldSeat::Sidecar,
            "thing:one",
            "ratio",
        ));
        assert_eq!(
            derived_field_conditions(&bus).len(),
            1,
            "the sidecar's all-clear must leave the resolver's condition in place"
        );
    }

    /// Entity schemes whose profiles match the same variant indices for the
    /// same row data but render differently.
    const RESOLVER_ENTITIES: [&str; 2] = ["thing", "gadget"];

    /// A profile whose renders name its entity and `generation`; odd
    /// generations drop the first variant, so the same row matches other
    /// variant indices.
    fn generation_profile(entity: &str, generation: u8) -> EntityProfile {
        let first = if generation % 2 == 0 {
            format!(
                "  - name: one\n    condition: \"= kind == 1\"\n    render: 'text(\"{entity}-one-{generation}\")'\n"
            )
        } else {
            String::new()
        };
        make_test_profile(&format!(
            "entity_name: {entity}\ncomputed: {{}}\nvariants:\n{first}  - name: some\n    \
             condition: \"= kind >= 1\"\n    render: 'text(\"{entity}-some-{generation}\")'\n  - name: \
             default\n    render: 'text(\"{entity}-default-{generation}\")'\n"
        ))
    }

    fn generation_profiles(generation: u8) -> Vec<EntityProfile> {
        RESOLVER_ENTITIES
            .iter()
            .map(|entity| generation_profile(entity, generation))
            .collect()
    }

    fn resolver_operations(providers: &[u8]) -> HashMap<EntityName, Vec<OperationDescriptor>> {
        RESOLVER_ENTITIES
            .iter()
            .map(|entity| {
                (
                    EntityName::new(*entity),
                    providers
                        .iter()
                        .map(|p| holon_core::generate_sync_operation(&format!("provider{p}")))
                        .collect(),
                )
            })
            .collect()
    }

    fn resolver_at(
        generation: u8,
        operations: HashMap<EntityName, Vec<OperationDescriptor>>,
    ) -> ProfileResolver {
        ProfileResolver::with_type_profiles(
            holon_api::live_data::LiveData::new(
                Vec::new(),
                |_| Ok(String::new()),
                |_| anyhow::bail!("no profile source"),
            ),
            holon_api::UiInfo::default(),
            LiveEntities::new(),
            operations,
            generation_profiles(generation),
            TypeRegistry::new().vault_profile_claims(),
            Arc::new(holon_conditions::ConditionBus::new()),
        )
    }

    fn resolver_row(entity: usize, kind: i64) -> HashMap<String, Value> {
        HashMap::from([
            (
                "id".to_string(),
                Value::String(format!("{}:one", RESOLVER_ENTITIES[entity])),
            ),
            ("kind".to_string(), Value::Integer(kind)),
        ])
    }

    #[derive(Debug, Clone)]
    enum ResolverStep {
        Resolve { entity: usize, kind: i64 },
        ReloadProfiles,
        ReloadOperations(Vec<u8>),
    }

    /// Resolved profiles are shared across rows; a profile reload or a new
    /// operation catalog must reach the next resolve, as a resolver built on
    /// the new inputs resolves it.
    #[tokio::test]
    async fn a_resolve_after_a_reload_returns_the_reloaded_profile() {
        use proptest::prelude::*;
        let resolve = |r: &ProfileResolver, entity, kind| {
            r.resolve_with_variants(&resolver_row(entity, kind)).0
        };
        // A fresh resolver per resolve: these preconditions hold on the inputs,
        // whatever the shared cache does.
        let fresh =
            |entity, kind| resolve(&resolver_at(0, resolver_operations(&[0])), entity, kind);
        for entity in 0..RESOLVER_ENTITIES.len() {
            assert_eq!(
                (0..3)
                    .map(|kind| fresh(entity, kind).variants.len())
                    .collect::<Vec<_>>(),
                vec![1, 3, 2],
                "the drawn kinds match different variant sets"
            );
        }
        for kind in 0..3 {
            assert_ne!(
                format!("{:?}", fresh(0, kind)),
                format!("{:?}", fresh(1, kind)),
                "the entities render differently for the same variant indices"
            );
        }
        let step = prop_oneof![
            4 => (0..RESOLVER_ENTITIES.len(), 0i64..3)
                .prop_map(|(entity, kind)| ResolverStep::Resolve { entity, kind }),
            1 => Just(ResolverStep::ReloadProfiles),
            1 => proptest::collection::vec(0u8..4, 0..3).prop_map(ResolverStep::ReloadOperations),
        ];
        proptest::proptest!(|(steps in proptest::collection::vec(step, 1..24))| {
            let mut generation = 0u8;
            let mut providers = vec![0u8];
            let sut = resolver_at(generation, resolver_operations(&providers));
            for step in steps {
                match step {
                    ResolverStep::Resolve { entity, kind } => {
                        let got = resolve(&sut, entity, kind);
                        let want = resolve(
                            &resolver_at(generation, resolver_operations(&providers)),
                            entity,
                            kind,
                        );
                        prop_assert_eq!(format!("{got:?}"), format!("{want:?}"));
                    }
                    ResolverStep::ReloadProfiles => {
                        generation += 1;
                        sut.profile_signal().set(Arc::new(ProfileCache::new(
                            generation_profiles(generation)
                                .into_iter()
                                .map(|profile| (profile.entity_name.clone(), profile))
                                .collect(),
                        )));
                    }
                    ResolverStep::ReloadOperations(next) => {
                        providers = next;
                        sut.set_entity_operations(resolver_operations(&providers));
                    }
                }
            }
        });
    }
}
