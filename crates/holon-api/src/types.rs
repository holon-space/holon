use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use serde::Deserialize;
use serde::Serialize;

use crate::Value;

// =============================================================================
// EntityName
// =============================================================================

/// Typed entity name — the canonical name for a domain entity (e.g., "block",
/// "document").
///
/// Two variants:
/// - `Named`: stores a **URI-scheme-safe** form (underscores replaced with
///   hyphens). Use `as_str()` for URI schemes / profile lookup / operation
///   dispatch. Use `table_name()` for SQL identifiers (converts hyphens back to
///   underscores).
/// - `Wildcard`: the `*` sentinel used by `OperationDispatcher` for broadcast
///   operations. `as_str()` returns `"*"`. `table_name()` panics — wildcards
///   have no SQL table.
///
/// Serializes as a plain string over FFI (Flutter sees `String`).
///
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, PartialEq, Eq)]
/// @c4 code
pub enum EntityName {
    Named(String),
    Wildcard,
}

impl std::hash::Hash for EntityName {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl EntityName {
    pub fn new(s: impl Into<String>) -> Self {
        let raw = s.into();
        if raw == "*" {
            return Self::Wildcard;
        }
        let normalized = raw.replace('_', "-");
        debug_assert!(
            is_valid_uri_scheme(&normalized),
            "Invalid entity name after normalization: {normalized}"
        );
        Self::Named(normalized)
    }

    /// The canonical name, valid as a URI scheme. Returns `"*"` for Wildcard.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Named(s) => s,
            Self::Wildcard => "*",
        }
    }

    /// SQL-safe table name: converts hyphens back to underscores.
    /// Panics on Wildcard — wildcards have no SQL table.
    pub fn table_name(&self) -> String {
        match self {
            Self::Named(s) => s.replace('-', "_"),
            Self::Wildcard => panic!("Wildcard entity has no table name"),
        }
    }

    pub fn is_wildcard(&self) -> bool {
        matches!(self, Self::Wildcard)
    }
}

impl Serialize for EntityName {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for EntityName {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// Check if a string is a valid URI scheme per RFC 3986:
/// `scheme = ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )`
fn is_valid_uri_scheme(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

impl fmt::Display for EntityName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// An untrusted entity name: the `*` wildcard, or a name `parse_named` accepts.
impl FromStr for EntityName {
    type Err = InvalidEntityName;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s == "*" {
            return Ok(Self::Wildcard);
        }
        Self::parse_named(s)
    }
}

impl AsRef<str> for EntityName {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::borrow::Borrow<str> for EntityName {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq<str> for EntityName {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for EntityName {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl From<&str> for EntityName {
    fn from(s: &str) -> Self {
        Self::new(s)
    }
}

impl From<String> for EntityName {
    fn from(s: String) -> Self {
        Self::new(s)
    }
}

impl EntityName {
    /// Parse a stored entity name: a valid URI scheme after normalization,
    /// never the wildcard.
    pub fn parse_named(raw: &str) -> Result<Self, InvalidEntityName> {
        let normalized = raw.replace('_', "-");
        if !is_valid_uri_scheme(&normalized) {
            return Err(InvalidEntityName {
                raw: raw.to_string(),
            });
        }
        Ok(Self::Named(normalized))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{raw:?} is not a valid entity name")]
pub struct InvalidEntityName {
    pub raw: String,
}

impl From<EntityName> for Value {
    fn from(name: EntityName) -> Self {
        Value::String(name.as_str().to_string())
    }
}

impl TryFrom<Value> for EntityName {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        match value {
            Value::String(s) => Ok(Self::parse_named(&s)?),
            other => Err(format!("an entity name must be a string, got {other:?}").into()),
        }
    }
}

// =============================================================================
// ContentType
// =============================================================================

/// Block content type discriminator.
///
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContentType {
    Text,
    Source,
    Image,
}

impl ContentType {
    /// Sibling-ordering group for the canonical child list (ADR 0005).
    ///
    /// Non-heading "section content" (`Source`/`Image`) sorts **before**
    /// heading content (`Text`). This is not an aesthetic preference — it
    /// is a structural requirement of outline formats (org-mode, Markdown):
    /// a heading captures everything after it until the next heading, so
    /// any non-heading child must precede the parent's child headings or it
    /// would re-parent under the first heading on the next read. The domain
    /// therefore *defines* the ordered child list as "section content
    /// first, then headings", insertion/`after` order preserved within each
    /// group. Every renderer and the reference oracle order
    /// siblings through this one rule.
    pub fn sibling_order_group(self) -> u8 {
        u8::from(self.is_heading())
    }

    /// Outline formats write this kind as a heading (an org headline); the
    /// other kinds are section content of their parent's heading.
    pub fn is_heading(self) -> bool {
        match self {
            ContentType::Text => true,
            ContentType::Source | ContentType::Image => false,
        }
    }

    /// Finer sibling-ordering rank that the render→parse round trip actually
    /// realises. The renderer hoists section content (`Source`/`Image`) ahead
    /// of headings (`Text`) via [`Self::sibling_order_group`], but the org
    /// parser additionally re-emits **all `Source` blocks before all `Image`
    /// blocks** (the source loop precedes the image loop in
    /// `process_headlines`). So the post-round-trip kind order is `Source <
    /// Image < Text`.
    ///
    /// This is DISTINCT from [`Self::sibling_order_group`] on purpose: the
    /// renderer relies on the coarse grouping (both section-content kinds share
    /// group 0, insertion order preserved within the group), while a reference
    /// model that must reproduce the *stored* order after a round trip needs
    /// this finer rank as its primary sort key.
    pub fn parse_order_rank(self) -> u8 {
        match self {
            ContentType::Source => 0,
            ContentType::Image => 1,
            ContentType::Text => 2,
        }
    }
}

impl fmt::Display for ContentType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ContentType::Text => write!(f, "text"),
            ContentType::Source => write!(f, "source"),
            ContentType::Image => write!(f, "image"),
        }
    }
}

impl FromStr for ContentType {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "text" => Ok(ContentType::Text),
            "source" => Ok(ContentType::Source),
            "image" => Ok(ContentType::Image),
            other => {
                anyhow::bail!(
                    "Invalid content type: {other:?} (expected \"text\", \"source\", or \"image\")"
                )
            }
        }
    }
}

impl From<ContentType> for Value {
    fn from(ct: ContentType) -> Self {
        Value::String(ct.to_string())
    }
}

impl TryFrom<Value> for ContentType {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        match value {
            Value::String(s) => ContentType::from_str(&s)
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.to_string().into() }),
            _ => Err("ContentType requires a string Value".into()),
        }
    }
}

// =============================================================================
// QueryLanguage
// =============================================================================

/// Query languages with special dispatch in the engine.
///
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum QueryLanguage {
    #[serde(rename = "holon_prql")]
    HolonPrql,
    #[serde(rename = "holon_gql")]
    HolonGql,
    #[serde(rename = "holon_sql")]
    HolonSql,
}

impl QueryLanguage {
    pub const ALL: &[QueryLanguage] = &[
        QueryLanguage::HolonPrql,
        QueryLanguage::HolonGql,
        QueryLanguage::HolonSql,
    ];

    /// Returns a SQL `IN (...)` list of all query language string values, for
    /// use in SQL queries.
    pub fn sql_in_list() -> String {
        let items: Vec<_> = Self::ALL.iter().map(|q| format!("'{q}'")).collect();
        format!("({})", items.join(", "))
    }
}

impl fmt::Display for QueryLanguage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            QueryLanguage::HolonPrql => write!(f, "holon_prql"),
            QueryLanguage::HolonGql => write!(f, "holon_gql"),
            QueryLanguage::HolonSql => write!(f, "holon_sql"),
        }
    }
}

impl FromStr for QueryLanguage {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "holon_prql" => Ok(QueryLanguage::HolonPrql),
            "holon_gql" => Ok(QueryLanguage::HolonGql),
            "holon_sql" => Ok(QueryLanguage::HolonSql),
            other => anyhow::bail!("Not a query language: {other:?}"),
        }
    }
}

// =============================================================================
// NavigationOp
// =============================================================================

/// Operations understood by the `navigation` entity provider. Single source of
/// truth for the navigation op-name vocabulary: backend dispatch
/// (`NavigationProvider` / `InMemoryNavigationProvider`) and the frontend
/// focus-mirror both parse `OperationIntent.op_name` into this enum, so adding
/// a navigation op becomes a compile error until every consumer handles it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NavigationOp {
    /// Move focus to a block (or clear it when no `block_id` is supplied).
    Focus,
    /// Focus a block and pin it into navigation history.
    FocusPin,
    /// Soft-close a `navigation_history` row by id (sidebar X button).
    Close,
    /// Step backward in navigation history.
    GoBack,
    /// Step forward in navigation history.
    GoForward,
    /// Return to the navigation root (clears focus).
    GoHome,
    /// Set a region's cursor to an already-open `navigation_history` row
    /// (tab switch). Unlike `Focus` it inserts no row, closes no row, and does
    /// not reorder the open set — it moves ONLY the cursor, so the open tabs
    /// keep their stable insertion order and per-tab scroll survives.
    Activate,
    /// Open a block as an ADDITIONAL open tab in a region (modifier-click).
    /// Unlike `Focus` (replace-on-focus) it does NOT close the region's other
    /// open rows; if the block is already open it just activates that tab
    /// (no duplicate). The sole multi-open producer (ADR-0026 tab model, Q2).
    OpenTab,
    /// Open one more BLANK tab in a region and move the cursor to it. Names no
    /// target, so it records a NULL `block_id` (the shape `GoHome` writes) and
    /// has nothing to dedup against — pressed twice, it opens two tabs.
    NewTab,
}

impl NavigationOp {
    pub const ALL: &[NavigationOp] = &[
        NavigationOp::Focus,
        NavigationOp::FocusPin,
        NavigationOp::Close,
        NavigationOp::GoBack,
        NavigationOp::GoForward,
        NavigationOp::GoHome,
        NavigationOp::Activate,
        NavigationOp::OpenTab,
        NavigationOp::NewTab,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            NavigationOp::Focus => "focus",
            NavigationOp::FocusPin => "focus_pin",
            NavigationOp::Close => "close",
            NavigationOp::GoBack => "go_back",
            NavigationOp::GoForward => "go_forward",
            NavigationOp::GoHome => "go_home",
            NavigationOp::Activate => "activate",
            NavigationOp::OpenTab => "open_tab",
            NavigationOp::NewTab => "new_tab",
        }
    }
}

impl fmt::Display for NavigationOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for NavigationOp {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "focus" => Ok(NavigationOp::Focus),
            "focus_pin" => Ok(NavigationOp::FocusPin),
            "close" => Ok(NavigationOp::Close),
            "go_back" => Ok(NavigationOp::GoBack),
            "go_forward" => Ok(NavigationOp::GoForward),
            "go_home" => Ok(NavigationOp::GoHome),
            "activate" => Ok(NavigationOp::Activate),
            "open_tab" => Ok(NavigationOp::OpenTab),
            "new_tab" => Ok(NavigationOp::NewTab),
            other => anyhow::bail!("Not a navigation op: {other:?}"),
        }
    }
}

// =============================================================================
// SourceLanguage
// =============================================================================

/// Source block languages. Query languages + render + arbitrary others.
///
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SourceLanguage {
    Query(QueryLanguage),
    Render,
    /// A reactive rule block (ADR 0024). Its content is a program (the effect
    /// DSL), never display content — the renderer routes it to the rule card.
    HolonRule,
    /// The retired `action` language. Parses to a *typed* deprecation sentinel
    /// (never folded into `Other`) so a legacy `action` block fails loud on the
    /// rule card — "legacy 'action' language; rename to holon_rule" — instead
    /// of silently becoming an inert unknown source. See ADR 0024 WP3.
    LegacyAction,
    /// A bookmarkable filter (FLT-1.b). Its body is a predicate in the render
    /// DSL predicate grammar (`eq`/`and`/`not`/`is_not_null`/…) and its
    /// containing headline names it. Typed so a malformed predicate body fails
    /// loud at the boundary instead of degrading into an inert `Other` source.
    HolonFilter,
    Other(String),
}

impl SourceLanguage {
    pub fn as_query(&self) -> Option<QueryLanguage> {
        match self {
            SourceLanguage::Query(q) => Some(*q),
            _ => None,
        }
    }

    pub fn is_prql(&self) -> bool {
        matches!(self, SourceLanguage::Query(QueryLanguage::HolonPrql))
    }

    /// True for a rule head — the current `holon_rule` language or the retired
    /// `action` language. Both mark a block as program (routed to the rule
    /// card).
    pub fn is_rule(&self) -> bool {
        matches!(
            self,
            SourceLanguage::HolonRule | SourceLanguage::LegacyAction
        )
    }

    /// True only for the retired `action` language — a rule that must surface a
    /// loud deprecation status rather than execute silently.
    pub fn is_legacy(&self) -> bool {
        matches!(self, SourceLanguage::LegacyAction)
    }
}

impl fmt::Display for SourceLanguage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SourceLanguage::Query(q) => write!(f, "{q}"),
            SourceLanguage::Render => write!(f, "render"),
            SourceLanguage::HolonRule => write!(f, "holon_rule"),
            SourceLanguage::LegacyAction => write!(f, "action"),
            SourceLanguage::HolonFilter => write!(f, "holon_filter"),
            SourceLanguage::Other(s) => write!(f, "{s}"),
        }
    }
}

impl FromStr for SourceLanguage {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.eq_ignore_ascii_case("render") {
            return Ok(SourceLanguage::Render);
        }
        if s.eq_ignore_ascii_case("holon_rule") {
            return Ok(SourceLanguage::HolonRule);
        }
        if s.eq_ignore_ascii_case("action") {
            return Ok(SourceLanguage::LegacyAction);
        }
        if s.eq_ignore_ascii_case("holon_filter") {
            return Ok(SourceLanguage::HolonFilter);
        }
        match QueryLanguage::from_str(s) {
            Ok(q) => Ok(SourceLanguage::Query(q)),
            Err(_) => Ok(SourceLanguage::Other(s.to_string())),
        }
    }
}

impl serde::Serialize for SourceLanguage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> serde::Deserialize<'de> for SourceLanguage {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        SourceLanguage::from_str(&s).map_err(serde::de::Error::custom)
    }
}

impl From<SourceLanguage> for Value {
    fn from(sl: SourceLanguage) -> Self {
        Value::String(sl.to_string())
    }
}

impl TryFrom<Value> for SourceLanguage {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        match value {
            Value::String(s) => SourceLanguage::from_str(&s)
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.to_string().into() }),
            _ => Err("SourceLanguage requires a string Value".into()),
        }
    }
}

// =============================================================================
// TaskState
// =============================================================================

/// Whether a task keyword represents an active or done state.
///
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum StateCategory {
    Active,
    Done,
}

impl StateCategory {
    /// Canonical stored spelling of the `task_state_category` sidecar
    /// property ("active" / "done"). One source of truth for every writer
    /// (org parse boundary, Loro `set_state`, SQL `cycle_task_state`) so the
    /// stored strings can never drift apart.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Done => "done",
        }
    }

    /// The category a stored `task_state_category` sidecar spells.
    pub fn parse(stored: &str) -> Option<Self> {
        match stored {
            "active" => Some(Self::Active),
            "done" => Some(Self::Done),
            _ => None,
        }
    }
}

/// What a `set_field("task_state")` write carries to a storage boundary: the
/// keyword with the category its document's `#+TODO:` ring gives it, or a
/// clear. The engine classifies the keyword; a storage boundary writes the
/// pair as given and never derives the category itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskStateWrite {
    Set(TaskState),
    Clear,
}

impl TaskStateWrite {
    /// The write of `state`; the empty keyword is no state, so it clears.
    pub fn of(state: TaskState) -> Self {
        if state.keyword.is_empty() {
            Self::Clear
        } else {
            Self::Set(state)
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            Self::Clear => Value::REMOVED,
            Self::Set(state) => Value::Object(std::collections::HashMap::from([
                ("keyword".to_string(), Value::String(state.keyword.clone())),
                (
                    "category".to_string(),
                    Value::String(state.category.as_str().to_string()),
                ),
            ])),
        }
    }

    pub fn parse(value: &Value) -> Result<Self, String> {
        match value {
            Value::Removed(_) => Ok(Self::Clear),
            Value::Object(pair) => {
                let text = |key: &str| {
                    pair.get(key)
                        .and_then(Value::as_string)
                        .ok_or_else(|| format!("a task_state write has no text `{key}`: {value:?}"))
                };
                let category = StateCategory::parse(text("category")?).ok_or_else(|| {
                    format!("a task_state write has an unknown category: {value:?}")
                })?;
                Ok(Self::Set(TaskState::new(text("keyword")?, category)))
            }
            other => Err(format!(
                "a task_state write carries its keyword with the category the document's ring \
                 gives it ({{keyword, category}}), got {other:?}: only the engine classifies a \
                 keyword"
            )),
        }
    }
}

/// Active keywords of a document that declares no `#+TODO:` config.
///
/// Includes the LogSeq dialect keywords `LATER` (TODO-family, not started)
/// and `NOW` (DOING-family, in progress) so foreign LogSeq vaults — which
/// carry no `#+TODO:` header — parse their headline keywords as task states
/// rather than title text (ForeignVaultCompat §4).
pub const DEFAULT_ACTIVE_KEYWORDS: &[&str] = &["TODO", "DOING", "LATER", "NOW", "?"];

/// Done keywords of a document that declares no `#+TODO:` config (everything
/// after `|` in org `#+TODO:` config).
pub const DEFAULT_DONE_KEYWORDS: &[&str] = &["DONE", "CANCELLED", "CLOSED"];

/// Task lifecycle state: a keyword (e.g. "TODO", "DOING", "DONE") paired with
/// its category (Active or Done). The category is determined at the parse
/// boundary — from org `#+TODO:` config, provider mapping, or default lists.
///
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TaskState {
    pub keyword: String,
    pub category: StateCategory,
}

impl TaskState {
    pub fn new(keyword: impl Into<String>, category: StateCategory) -> Self {
        Self {
            keyword: keyword.into(),
            category,
        }
    }

    pub fn active(keyword: impl Into<String>) -> Self {
        Self::new(keyword, StateCategory::Active)
    }

    pub fn done(keyword: impl Into<String>) -> Self {
        Self::new(keyword, StateCategory::Done)
    }

    /// Categorize a keyword using the default done-keyword list.
    /// Unknown keywords default to Active.
    pub fn from_keyword(keyword: &str) -> Self {
        let category = if DEFAULT_DONE_KEYWORDS.contains(&keyword) {
            StateCategory::Done
        } else {
            StateCategory::Active
        };
        Self::new(keyword, category)
    }

    /// The state that a block stores. `category` is what the vocabulary of its
    /// document gave the keyword; a block without one follows the defaults.
    pub fn from_stored(keyword: &str, category: Option<&Value>) -> Result<Self, String> {
        let Some(category) = category else {
            return Ok(Self::from_keyword(keyword));
        };
        category
            .as_string()
            .and_then(StateCategory::parse)
            .map(|category| Self::new(keyword, category))
            .ok_or_else(|| format!("{category:?} (expected \"active\" or \"done\")"))
    }

    /// SQL for "the `block` row `alias` is a done task", the rule of
    /// [`from_stored`](Self::from_stored). Never NULL, also when a LEFT JOIN
    /// found no row.
    pub fn is_done_sql(alias: &str) -> String {
        let keyword = format!("json_extract({alias}.properties, '$.task_state')");
        let category = format!("json_extract({alias}.properties, '$.task_state_category')");
        let done_keywords = DEFAULT_DONE_KEYWORDS.join("', '");
        let done = StateCategory::Done.as_str();
        let active = StateCategory::Active.as_str();
        format!(
            "({keyword} IS NOT NULL AND COALESCE({category}, iif({keyword} IN \
             ('{done_keywords}'), '{done}', '{active}')) = '{done}')"
        )
    }

    /// Categorize a keyword using a caller-supplied list of done keywords
    /// (from org `#+TODO:` config or provider mapping).
    pub fn from_keyword_with_done_list(keyword: &str, done_keywords: &[String]) -> Self {
        let category = if done_keywords.iter().any(|dk| dk == keyword) {
            StateCategory::Done
        } else {
            StateCategory::Active
        };
        Self::new(keyword, category)
    }

    pub fn is_done(&self) -> bool {
        self.category == StateCategory::Done
    }

    pub fn is_active(&self) -> bool {
        !self.is_done()
    }

    /// The `?` keyword in an active category: an open question waiting for
    /// an answer, not work. A document that declares `?` done closes it.
    pub fn is_open_question(&self) -> bool {
        self.keyword == "?" && self.is_active()
    }

    /// Whether this state is in the DOING (in-progress) family. Drives the
    /// half-filled progress glyph. `NOW` is LogSeq's in-progress keyword
    /// (its flow is LATER -> NOW -> DONE), so it maps to the same family as
    /// the native `DOING` (ForeignVaultCompat §4). The source keyword is
    /// preserved on `self.keyword`, so this family check never loses the
    /// original spelling on write-back.
    pub fn is_doing(&self) -> bool {
        matches!(self.keyword.as_str(), "DOING" | "NOW")
    }
}

impl fmt::Display for TaskState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.keyword)
    }
}

impl FromStr for TaskState {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::from_keyword(s))
    }
}

impl From<TaskState> for Value {
    fn from(ts: TaskState) -> Self {
        Value::String(ts.to_string())
    }
}

impl TryFrom<Value> for TaskState {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        match value {
            Value::String(s) => Ok(TaskState::from_str(&s).unwrap()),
            _ => Err("TaskState requires a string Value".into()),
        }
    }
}

// =============================================================================
// Priority
// =============================================================================

/// An org priority cookie — the letter the author wrote, as authored.
///
/// Stored as a RANK: `A` = 1, `B` = 2, … `Z` = 26, so `ORDER BY priority ASC`
/// sorts by importance and needs no `CASE` expression (ruling D101.a).
///
/// Every letter is data, not a defect: org's accepted range is configurable
/// (`org-highest-priority` / `org-lowest-priority`) and a vault may
/// legitimately use more than A/B/C. Anything that is not a letter has no rank
/// at all and is refused at the parse boundary.
///
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Priority(u8);

impl Priority {
    pub const A: Priority = Priority(b'A');
    pub const B: Priority = Priority(b'B');
    pub const C: Priority = Priority(b'C');

    /// 1 for `A`, 26 for `Z`. This is the stored form.
    pub fn rank(self) -> i32 {
        (self.0 - b'A') as i32 + 1
    }

    pub fn from_rank(n: i32) -> anyhow::Result<Self> {
        if !(1..=26).contains(&n) {
            anyhow::bail!("invalid priority rank: {n} (expected 1..=26, where 1 is `A`)");
        }
        Ok(Priority(b'A' + (n - 1) as u8))
    }

    pub fn letter(self) -> char {
        self.0 as char
    }

    pub fn from_letter(c: char) -> anyhow::Result<Self> {
        if !c.is_ascii_uppercase() {
            anyhow::bail!(
                "invalid priority {c:?}: an org priority is a single uppercase letter A-Z"
            );
        }
        Ok(Priority(c as u8))
    }
}

impl fmt::Display for Priority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.letter())
    }
}

impl FromStr for Priority {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        let mut chars = trimmed.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => Priority::from_letter(c),
            _ => anyhow::bail!(
                "invalid priority {trimmed:?}: an org priority is a single uppercase letter A-Z"
            ),
        }
    }
}

/// Serialized as the authored LETTER, so a serialized priority stays readable
/// and stays valid across any future change to the rank arithmetic.
impl Serialize for Priority {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.letter().to_string())
    }
}

impl<'de> Deserialize<'de> for Priority {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

impl From<Priority> for Value {
    fn from(p: Priority) -> Self {
        Value::Integer(p.rank() as i64)
    }
}

impl TryFrom<Value> for Priority {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        match value {
            Value::Integer(i) => Priority::from_rank(i as i32)
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.to_string().into() }),
            Value::String(s) => s.parse().map_err(
                |e: anyhow::Error| -> Box<dyn std::error::Error + Send + Sync> {
                    e.to_string().into()
                },
            ),
            _ => Err("Priority requires an integer rank or a letter string".into()),
        }
    }
}

// =============================================================================
// Region
// =============================================================================

/// Navigation region — a named UI area that can hold focus state.
///
/// Currently: Main, LeftSidebar, RightSidebar. Closed enum — adding a new
/// region requires a code change (schema init, matview, CDC plumbing).
///
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Region {
    Main,
    LeftSidebar,
    RightSidebar,
}

impl Region {
    pub const ALL: &[Region] = &[Region::Main, Region::LeftSidebar, Region::RightSidebar];

    pub fn as_str(&self) -> &'static str {
        match self {
            Region::Main => "main",
            Region::LeftSidebar => "left_sidebar",
            Region::RightSidebar => "right_sidebar",
        }
    }
}

impl fmt::Display for Region {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl FromStr for Region {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "main" => Ok(Region::Main),
            "left_sidebar" => Ok(Region::LeftSidebar),
            "right_sidebar" => Ok(Region::RightSidebar),
            other => anyhow::bail!(
                "Invalid region: {other:?} (expected \"main\", \"left_sidebar\", or \
                 \"right_sidebar\")"
            ),
        }
    }
}

impl From<Region> for Value {
    fn from(r: Region) -> Self {
        Value::String(r.as_str().to_string())
    }
}

impl TryFrom<Value> for Region {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        match value {
            Value::String(s) => Region::from_str(&s)
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.to_string().into() }),
            _ => Err("Region requires a string Value".into()),
        }
    }
}

// =============================================================================
// Timestamp
// =============================================================================

/// Parsed timestamp with org-mode angle-bracket format: `<2026-02-21 Fri>` or
/// `<2026-02-21 Fri 10:00>`.
///
/// Named generically — org is just the first SerDe format, not a core concept.
///
/// flutter_rust_bridge:ignore
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timestamp {
    raw: String,
    date: chrono::NaiveDate,
}

impl Timestamp {
    /// Parse an org-mode timestamp string like `<2026-02-21 Fri>` or just
    /// `2026-02-21`.
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let stripped = raw.trim().trim_start_matches('<').trim_end_matches('>');
        // Take only the date part (first 10 chars or up to first space)
        let date_str = stripped.split_whitespace().next().unwrap_or(stripped);
        let date = chrono::NaiveDate::parse_from_str(date_str, "%Y-%m-%d")
            .map_err(|e| anyhow::anyhow!("Failed to parse timestamp {raw:?}: {e}"))?;
        Ok(Timestamp {
            raw: raw.trim().to_string(),
            date,
        })
    }

    pub fn date(&self) -> chrono::NaiveDate {
        self.date
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.raw)
    }
}

impl FromStr for Timestamp {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Timestamp::parse(s)
    }
}

// =============================================================================
// Tags
// =============================================================================

/// Parsed tag set. Tags are an unordered, duplicate-free set: the order they
/// appear in is semantically irrelevant. Backed by a `BTreeSet` so order-
/// independence and de-duplication hold *by construction* — every consumer
/// (diffing, comparison, rendering) gets canonical behaviour for free instead
/// of having to remember to normalize. Iteration yields a deterministic
/// (lexicographically sorted) order. Stored as comma-separated string in SQL,
/// displayed as `:tag1:tag2:` in org-mode. Parsed eagerly at entry boundaries.
///
/// flutter_rust_bridge:ignore
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Tags(std::collections::BTreeSet<String>);

impl Tags {
    /// Parse from a comma-separated string (the SQL/properties storage format).
    pub fn from_csv(s: &str) -> Self {
        s.split(',').map(|t| t.to_string()).collect()
    }

    /// Build from an iterator of individual tag strings (e.g. from orgize).
    pub fn from_tag_iter(iter: impl IntoIterator<Item = String>) -> Self {
        iter.into_iter().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn contains(&self, tag: &str) -> bool {
        self.0.contains(tag)
    }

    /// Insert a tag (trimmed; empty is ignored). Returns whether it was new.
    pub fn insert(&mut self, tag: impl Into<String>) -> bool {
        let tag = tag.into().trim().to_string();
        if tag.is_empty() {
            return false;
        }
        self.0.insert(tag)
    }

    /// Remove a tag. Returns whether it was present.
    pub fn remove(&mut self, tag: &str) -> bool {
        self.0.remove(tag)
    }

    pub fn iter(&self) -> impl Iterator<Item = &String> {
        self.0.iter()
    }

    /// Owned `Vec` in canonical (sorted) order — for the few APIs that still
    /// require a `Vec` (e.g. `Value::Array` construction).
    pub fn to_vec(&self) -> Vec<String> {
        self.0.iter().cloned().collect()
    }

    /// Comma-separated string for SQL/properties storage.
    pub fn to_csv(&self) -> String {
        self.0.iter().cloned().collect::<Vec<_>>().join(",")
    }

    /// The first character in `tag` that no tag serialization can represent,
    /// if any.
    ///
    /// A tag is stored comma-separated in SQL/properties ([`Tags::to_csv`]) and
    /// rendered as an org tag group `:a:b:` ([`Tags::to_org`]) — and org "has
    /// no escape for it" (`split_headline_tags`,
    /// crates/holon-org-format/src/parser.rs:556-559). Every listed character
    /// therefore corrupts a write→disk→re-ingest round trip, but NOT all in the
    /// same way, and each claim below is pinned by a test in this module:
    ///
    /// * `,` — outside the org tag grammar, so the whole trailing group stops
    ///   parsing as tags and the block loses EVERY tag, not just this one
    ///   (measured end-to-end across a reboot; bugfunnel
    ///   `2026-08-30-tag-with-separator-char-loses-whole-set-on-reboot`). It is
    ///   also the CSV storage separator, which splits it independently.
    /// * `:` — the org tag-group separator itself, so the tag SPLITS into extra
    ///   tags on re-parse (`:a:b:proj:` reads back as three tags, not two).
    ///   Different failure from `,`, equally silent.
    /// * whitespace — terminates the trailing tag group in org headline syntax.
    ///
    /// Only characters with a demonstrated failure are listed. The org tag spec
    /// is narrower still (`[[:alnum:]_@#%]`), but tags such as `some-tag` do
    /// round-trip today, so rejecting the full spec here would refuse writes
    /// that currently work.
    pub fn unrepresentable_char(tag: &str) -> Option<char> {
        tag.chars()
            .find(|c| *c == ',' || *c == ':' || c.is_whitespace())
    }

    /// Split org headline text into its title and its tags, the way the org
    /// parser reads them: the title is the text before the tag group
    /// ([`Tags::org_tag_group_start`]), without its surrounding spaces and
    /// tabs. An empty tag (`:a::`) is not kept.
    pub fn split_org_headline(text: &str) -> (String, Vec<String>) {
        let text = text.trim_end_matches([' ', '\t']);
        let start = Self::org_tag_group_start(text).unwrap_or(text.len());
        let tags = text[start..]
            .split(':')
            .filter(|tag| !tag.is_empty())
            .map(str::to_string)
            .collect();
        (text[..start].trim_matches([' ', '\t']).to_string(), tags)
    }

    /// Where the tag group of headline `text` starts, if org reads one.
    /// `org-element--headline-parse-title` (org 9.7.11) takes the first match
    /// of `\(:[[:alnum:]_@#%:]+:\)[ \t]*$`: the run of tag characters and
    /// colons that ends the line, from its first colon on, when that is at
    /// least three characters and ends in a colon. No blank is needed before
    /// it.
    pub fn org_tag_group_start(text: &str) -> Option<usize> {
        let text = text.trim_end_matches([' ', '\t']);
        let run = text
            .char_indices()
            .rev()
            .take_while(|&(_, c)| c == ':' || Self::is_org_tag_char(c))
            .last()?
            .0;
        let start = run + text[run..].find(':')?;
        let group = &text[start..];
        (group.len() >= 3 && group.ends_with(':')).then_some(start)
    }

    /// A character an org headline tag holds: alphanumeric, `_@#%`, and `-`.
    pub fn is_org_tag_char(c: char) -> bool {
        c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '%' | '-')
    }

    /// Org-mode tag format: `:tag1:tag2:`
    pub fn to_org(&self) -> String {
        if self.0.is_empty() {
            return String::new();
        }
        format!(":{}:", self.0.iter().cloned().collect::<Vec<_>>().join(":"))
    }

    /// The underlying `BTreeSet` (clone) for order-independent comparison.
    pub fn to_set(&self) -> std::collections::BTreeSet<String> {
        self.0.clone()
    }
}

impl fmt::Display for Tags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_csv())
    }
}

impl FromStr for Tags {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Tags::from_csv(s))
    }
}

impl From<Tags> for Value {
    fn from(tags: Tags) -> Self {
        Value::String(tags.to_csv())
    }
}

impl From<Vec<String>> for Tags {
    fn from(v: Vec<String>) -> Self {
        v.into_iter().collect()
    }
}

/// Normalizing collector: trims each tag and drops empties, so a `Tags` can
/// never hold an untrimmed or empty tag (parse-don't-validate invariant).
impl FromIterator<String> for Tags {
    fn from_iter<I: IntoIterator<Item = String>>(iter: I) -> Self {
        Tags(
            iter.into_iter()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect(),
        )
    }
}

impl IntoIterator for Tags {
    type Item = String;
    type IntoIter = std::collections::btree_set::IntoIter<String>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a> IntoIterator for &'a Tags {
    type Item = &'a String;
    type IntoIter = std::collections::btree_set::Iter<'a, String>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

// =============================================================================
// DependsOn
// =============================================================================

/// Parsed dependency list. Stored as comma-separated string in SQL/properties,
/// parsed eagerly at entry boundaries into a typed Vec.
///
/// No `Option` wrapper — empty is the zero value (like `Tags`).
///
/// flutter_rust_bridge:ignore
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DependsOn(Vec<String>);

impl DependsOn {
    /// Parse from a comma-separated string (the storage format).
    pub fn from_csv(s: &str) -> Self {
        let ids: Vec<String> = s
            .split(',')
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        DependsOn(ids)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn as_slice(&self) -> &[String] {
        &self.0
    }

    pub fn contains(&self, id: &str) -> bool {
        self.0.iter().any(|s| s == id)
    }

    pub fn push(&mut self, id: String) {
        self.0.push(id);
    }

    pub fn iter(&self) -> std::slice::Iter<'_, String> {
        self.0.iter()
    }

    /// Comma-separated string for storage.
    pub fn to_csv(&self) -> String {
        self.0.join(",")
    }
}

impl fmt::Display for DependsOn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_csv())
    }
}

impl FromStr for DependsOn {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(DependsOn::from_csv(s))
    }
}

impl From<DependsOn> for Value {
    fn from(d: DependsOn) -> Self {
        Value::String(d.to_csv())
    }
}

impl From<Vec<String>> for DependsOn {
    fn from(v: Vec<String>) -> Self {
        DependsOn(v)
    }
}

// =============================================================================
// UiInfo
// =============================================================================

/// Frontend capability descriptor — tells the backend what the frontend can
/// render.
///
/// Profiles are filtered against this: variants referencing widgets not in
/// `available_widgets` are dropped, so a TUI never receives `tree()` specs.
///
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone)]
pub struct UiInfo {
    pub available_widgets: HashSet<String>,
    pub screen_size: Option<(u32, u32)>,
}

impl UiInfo {
    /// A UiInfo that accepts all widgets (no filtering).
    pub fn permissive() -> Self {
        Self {
            available_widgets: HashSet::new(),
            screen_size: None,
        }
    }

    /// Returns true if this UiInfo performs no filtering (empty
    /// available_widgets = all allowed).
    pub fn is_permissive(&self) -> bool {
        self.available_widgets.is_empty()
    }

    /// Check whether all widget names in `names` are supported.
    /// An empty `available_widgets` set means "all widgets allowed".
    pub fn supports_all(&self, names: &HashSet<String>) -> bool {
        if self.available_widgets.is_empty() {
            return true;
        }
        names.is_subset(&self.available_widgets)
    }
}

impl Default for UiInfo {
    fn default() -> Self {
        Self::permissive()
    }
}

// =============================================================================
// PlaceName
// =============================================================================

/// The name of a Petri-net place, unique in its net. A [`TypeHint`] names one
/// for a picker over the subjects of its tokens.
///
/// [`TypeHint`]: crate::render_types::TypeHint
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PlaceName(pub String);

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests;
