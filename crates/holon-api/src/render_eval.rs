use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;

use futures_signals::signal_vec::VecDiff;

use crate::Value;
use crate::computation::ArithOp;
use crate::computation::CmpOp;
use crate::computation::ComputeError;
use crate::computation::arith_apply;
use crate::computation::as_bool;
use crate::computation::concat_apply;
use crate::entity_profile::ProfileCache;
use crate::interp_value::InterpValue;
use crate::interp_value::ReactiveRowProvider;
use crate::render_types::Arg;
use crate::render_types::BinaryOperator;
use crate::render_types::RenderExpr;
use crate::theme_token::ThemeToken;
use crate::types::TaskState;
use crate::widget_spec::DataRow;

// =========================================================================
// Shared builder utilities
// =========================================================================

pub fn column_ref_name(expr: &RenderExpr) -> Option<&str> {
    match expr {
        RenderExpr::ColumnRef { name } => Some(name.as_str()),
        _ => None,
    }
}

/// The `sort_key` of a row that stands after all stored rows, in either
/// direction: the creation slot and placed rows. It is the first character;
/// what follows orders such rows among each other. No minted key holds it.
pub const AFTER_ALL_ROWS: char = '\u{10FFFF}';

/// The column a view sorts by. Authored as `sortkey: col("name")`,
/// `sortkey: "name"`, or with a leading `-` for descending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortKey {
    pub column: String,
    pub descending: bool,
}

impl SortKey {
    /// The order in which the store holds siblings.
    pub fn store_order() -> Self {
        Self {
            column: "sort_key".to_string(),
            descending: false,
        }
    }

    pub fn parse(spec: &str) -> Result<Self, String> {
        let (column, descending) = match spec.strip_prefix('-') {
            Some(rest) => (rest, true),
            None => (spec, false),
        };
        if column.is_empty() {
            return Err(format!("the sort key {spec:?} names no column"));
        }
        Ok(Self {
            column: column.to_string(),
            descending,
        })
    }

    /// `None` when the view declares no sort key.
    pub fn from_args(args: &ResolvedArgs) -> Result<Option<Self>, String> {
        match args
            .get_template("sortkey")
            .or_else(|| args.get_template("sort_key"))
        {
            None => Ok(None),
            Some(RenderExpr::ColumnRef { name }) => Self::parse(name).map(Some),
            Some(RenderExpr::Literal {
                value: Value::String(spec),
            }) => Self::parse(spec).map(Some),
            Some(other) => Err(format!(
                "sortkey takes col(\"name\"), \"name\" or \"-name\", not {other:?}"
            )),
        }
    }

    /// The place of `row` among the rows of one view. Equal ranks are ordered
    /// by the row id.
    pub fn rank(&self, row: &DataRow) -> SortRank {
        let place = row.get("sort_key").and_then(SortValue::of);
        if let Some(SortValue::Text(key)) = &place {
            if key.starts_with(AFTER_ALL_ROWS) {
                return SortRank::AfterAll(key.clone());
            }
        }
        match row.get(&self.column).and_then(SortValue::of) {
            Some(value) if self.descending => SortRank::Descending(Reverse(value)),
            Some(value) => SortRank::Ascending(value),
            None => SortRank::NoValue {
                unplaced: place.is_none(),
                place,
            },
        }
    }
}

/// Whether the query of `row` left out a column that every row of its type
/// has. A null column is in the row, so a missing key was not queried.
pub fn omits_declared_column(column: &str, row: &DataRow, profiles: &ProfileCache) -> bool {
    !row.contains_key(column)
        && crate::widget_spec::data_row_entity_uri(row).is_some_and(|uri| {
            // `sort_key` is a column of every block outside `Block` (ADR 0005).
            (uri.is_block() && column == "sort_key")
                || profiles
                    .get(uri.scheme())
                    .is_some_and(|profile| profile.declared_columns.contains(column))
        })
}

/// What the rows of a view say about a column it sorts by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortColumn {
    Usable,
    /// The type of a row declares it, and the query left it out.
    LeftOut,
    /// No row has it, and the type of no row declares it.
    Unknown,
}

/// The rows of a view, counted by what they say about its sort columns, so
/// that a verdict costs nothing per row that did not change.
pub struct SortColumns {
    counts: BTreeMap<String, SortColumnCount>,
    rows: Vec<Arc<DataRow>>,
    /// What `counts` was counted with.
    profiles: Arc<ProfileCache>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SortColumnCount {
    left_out: usize,
    present: usize,
}

impl SortColumns {
    pub fn new(
        columns: impl IntoIterator<Item = String>,
        rows: Vec<Arc<DataRow>>,
        profiles: Arc<ProfileCache>,
    ) -> Self {
        let mut this = Self {
            counts: columns
                .into_iter()
                .map(|column| (column, SortColumnCount::default()))
                .collect(),
            rows,
            profiles,
        };
        this.recount();
        this
    }

    pub fn apply(&mut self, diff: VecDiff<Arc<DataRow>>) {
        match &diff {
            VecDiff::Replace { .. } | VecDiff::Clear {} => {
                diff.apply_to_vec(&mut self.rows);
                self.recount();
                return;
            }
            VecDiff::UpdateAt { index, .. } | VecDiff::RemoveAt { index } => {
                let row = self.rows[*index].clone();
                self.count(&row, |n| *n -= 1);
            }
            VecDiff::Pop {} => {
                let row = self.rows.last().expect("a row to pop").clone();
                self.count(&row, |n| *n -= 1);
            }
            VecDiff::InsertAt { .. } | VecDiff::Push { .. } | VecDiff::Move { .. } => {}
        }
        if let VecDiff::InsertAt { value, .. }
        | VecDiff::UpdateAt { value, .. }
        | VecDiff::Push { value } = &diff
        {
            self.count(value, |n| *n += 1);
        }
        diff.apply_to_vec(&mut self.rows);
    }

    pub fn set_profiles(&mut self, profiles: Arc<ProfileCache>) {
        if !Arc::ptr_eq(&self.profiles, &profiles) {
            self.profiles = profiles;
            self.recount();
        }
    }

    /// Without rows nothing has an order, so nothing is wrong with a column.
    pub fn verdicts(&self) -> impl Iterator<Item = (&str, SortColumn)> {
        self.counts.iter().map(|(column, count)| {
            let verdict = if count.left_out > 0 {
                SortColumn::LeftOut
            } else if self.rows.is_empty() || count.present > 0 {
                SortColumn::Usable
            } else {
                SortColumn::Unknown
            };
            (column.as_str(), verdict)
        })
    }

    fn recount(&mut self) {
        self.counts
            .values_mut()
            .for_each(|count| *count = SortColumnCount::default());
        for row in std::mem::take(&mut self.rows) {
            self.count(&row, |n| *n += 1);
            self.rows.push(row);
        }
    }

    fn count(&mut self, row: &DataRow, step: impl Fn(&mut usize)) {
        for (column, count) in &mut self.counts {
            if row.contains_key(column) {
                step(&mut count.present);
            } else if omits_declared_column(column, row, &self.profiles) {
                step(&mut count.left_out);
            }
        }
    }
}

/// See [`SortKey::rank`]. The order of the variants is the order of the rows:
/// rows without a value stand after the others in both directions, among
/// themselves in the order of the store.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum SortRank {
    Ascending(SortValue),
    Descending(Reverse<SortValue>),
    NoValue {
        unplaced: bool,
        place: Option<SortValue>,
    },
    AfterAll(String),
}

/// A cell as a sort key. Integers and floats share one order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum SortValue {
    Boolean(bool),
    Number(SortNumber),
    Text(String),
    /// Lists and maps have no order; the row id decides.
    Unordered,
}

impl SortValue {
    /// `None` for null: the row does not have the property.
    fn of(value: &Value) -> Option<Self> {
        Some(match value {
            Value::Null => return None,
            Value::Boolean(b) => Self::Boolean(*b),
            Value::Integer(i) => Self::Number(SortNumber {
                rounded: *i as f64,
                whole: i128::from(*i),
            }),
            Value::Float(f) => Self::Number(SortNumber {
                // -0.0 and 0.0 are one number.
                rounded: *f + 0.0,
                whole: *f as i128,
            }),
            Value::String(s) | Value::DateTime(s) | Value::Json(s) => Self::Text(s.clone()),
            Value::Quantity(cell) => Self::Text(cell.original().to_string()),
            Value::Array(_) | Value::Object(_) | Value::Removed(_) => Self::Unordered,
        })
    }
}

/// `whole` separates integers that round to the same float.
#[derive(Debug, Clone, Copy)]
pub struct SortNumber {
    rounded: f64,
    whole: i128,
}

impl Ord for SortNumber {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.rounded
            .total_cmp(&other.rounded)
            .then(self.whole.cmp(&other.whole))
    }
}

impl PartialOrd for SortNumber {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for SortNumber {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for SortNumber {}

/// `rows` in the order of `sort_key`; as given when the view declares none.
pub fn sorted_rows(rows: &[Arc<DataRow>], sort_key: Option<&SortKey>) -> Vec<Arc<DataRow>> {
    let mut sorted = rows.to_vec();
    if let Some(sort_key) = sort_key {
        sorted.sort_by_cached_key(|row| {
            // ALLOW(raw_row_id_column): key — sort tie-break; the id orders
            // rows and resolves nothing
            let id = row.get("id").and_then(|v| v.as_string());
            (sort_key.rank(row), id.map(str::to_string))
        });
    }
    sorted
}

/// The state cycle a `states:` arg names. A `Null` (a document without
/// `#+TODO:`) or an empty list takes the builtin cycle; any other value that is
/// not a list of keywords is refused.
pub fn resolve_states<K: RowKey>(
    args: &ResolvedArgs,
    row: &HashMap<K, Value>,
    fns: &dyn ValueFnLookup,
) -> Result<Vec<String>, ComputeError> {
    let builtin = || {
        vec![
            String::new(),
            "TODO".to_string(),
            "DOING".to_string(),
            "DONE".to_string(),
        ]
    };
    let Some(states_expr) = args.get_template("states") else {
        return Ok(builtin());
    };
    let not_keywords = |value: Value| ComputeError::WrongType {
        context: "states".to_string(),
        expected: "a list of state keywords",
        value,
    };
    let states = match eval_to_interp(states_expr, &EvalEnv::of_row(row), fns)
        .map_err(|e| e.placed_in(|| "arg `states`".to_string()))?
    {
        InterpValue::Value(v) => v,
        InterpValue::Rows(_) => {
            return Err(ComputeError::WrongType {
                context: "states".to_string(),
                expected: "a list of state keywords, not a row set",
                value: Value::Null,
            });
        }
    };
    match states {
        Value::Null => Ok(builtin()),
        Value::Array(items) if items.is_empty() => Ok(builtin()),
        Value::Array(items) => items
            .iter()
            .map(|v| {
                v.as_string()
                    .map(str::to_string)
                    .ok_or_else(|| not_keywords(Value::Array(items.clone())))
            })
            .collect(),
        other => Err(not_keywords(other)),
    }
}

pub fn cycle_state(current: &str, states: &[String]) -> String {
    if states.is_empty() {
        return String::new();
    }
    // LogSeq dialect flow (ForeignVaultCompat §4): a block already in a
    // LogSeq keyword stays in the LogSeq ring — LATER -> NOW -> DONE — rather
    // than snapping into the native TODO/DOING/DONE ring (which the default
    // `states` list carries and which does not contain LATER/NOW). This keeps
    // an imported LogSeq task's keyword faithful across a cycle. Once it
    // reaches DONE it re-enters the native ring (DONE -> "" -> TODO).
    match current {
        "LATER" => return "NOW".to_string(),
        "NOW" => return "DONE".to_string(),
        _ => {}
    }
    let idx = states.iter().position(|s| s == current).unwrap_or(0);
    let next = (idx + 1) % states.len();
    states[next].clone()
}

/// Font size (px) for a semantic text `style` keyword (`text(.., #{style:
/// "h1"})`).
///
/// Single source of truth for the heading type scale, shared by every frontend
/// (the value flows through the `text` widget's `size` prop, so gpui/dioxus
/// render identically and the PBT widget-tree snapshot can assert on it).
/// Returns `None` for an unrecognized keyword so the caller can fail loud
/// instead of silently rendering a heading at body size — the exact silent
/// drop that let the page-title-not-a-heading regression ship.
pub fn text_style_font_size(style: &str) -> Option<f32> {
    match style {
        "h1" => Some(28.0),
        "h2" => Some(22.0),
        "h3" => Some(18.0),
        "body" => Some(15.0),
        _ => None,
    }
}

/// Everything a `style` keyword does to a `text()` render: the type scale and
/// the weight.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextStyleTreatment {
    pub size: f32,
    pub bold: bool,
}

/// Resolve a semantic text `style` keyword into its full treatment.
///
/// Every frontend calls THIS, not `text_style_font_size`, so size and weight
/// cannot drift apart per platform: a keyword the scale does not know yields
/// `None` and changes nothing at all, rather than one frontend bolding an
/// unrecognized `h7` that another leaves at body weight.
pub fn text_style_treatment(style: &str) -> Option<TextStyleTreatment> {
    Some(TextStyleTreatment {
        size: text_style_font_size(style)?,
        bold: style.starts_with('h'),
    })
}

/// Resolve what a `text(..)` widget shows: the real `content`, or a disclosed
/// placeholder when `content` is empty. `empty_placeholder` is the `#{empty:
/// ..}` named arg (`text(col("content"), #{empty: "(untitled)"})`). Returns the
/// string to display plus whether it is the placeholder, so a caller can style
/// the placeholder as degraded (muted/italic) — a genuinely empty value must
/// never render as a blank row (fail-loud, never fake). Single source shared by
/// every frontend, so the "no blank row" guarantee has one implementation.
pub fn text_display<'a>(content: &'a str, empty_placeholder: Option<&'a str>) -> (&'a str, bool) {
    match empty_placeholder {
        Some(p) if content.is_empty() => (p, true),
        _ => (content, false),
    }
}

pub fn state_icon(state: &str) -> &'static str {
    if state.is_empty() {
        ""
    } else if state == "CANCELLED" {
        "✗"
    } else {
        let ts = TaskState::from_keyword(state);
        if ts.is_doing() {
            "◑"
        } else if ts.is_done() {
            "✓"
        } else {
            "○"
        }
    }
}

/// The glyph and the theme colour a task state is drawn with.
///
/// The colour is a [`ThemeToken`], not a name, so it is total by construction:
/// a caller cannot receive a colour string that no resolver knows, which is how
/// `CANCELLED` and every keyword outside the built-in list came to be drawn in
/// body foreground after the vocabulary gave them `error` and `primary`.
///
/// A keyword outside the list takes `Primary`, which is this vocabulary's
/// declared default for a state it does not recognise. That is a decision, not
/// an absence: a foreign vault's own keyword is a state, and drawing it as one
/// says more than drawing it as unremarkable text.
pub fn state_display(state: &str) -> (&str, ThemeToken) {
    match state {
        "" => ("", ThemeToken::Muted),
        "TODO" => ("TODO", ThemeToken::Muted),
        "DOING" => ("DOING", ThemeToken::Warning),
        "DONE" => ("[x]", ThemeToken::Success),
        "CANCELLED" => ("CANCELLED", ThemeToken::Error),
        // LogSeq dialect (ForeignVaultCompat §4): LATER is TODO-family
        // (not started), NOW is DOING-family (in progress). Rendered with
        // the same colours as their native counterparts; the label keeps
        // the source keyword for round-trip fidelity.
        "LATER" => ("LATER", ThemeToken::Muted),
        "NOW" => ("NOW", ThemeToken::Warning),
        _ => (state, ThemeToken::Primary),
    }
}

// =========================================================================
// Outline tree data structure
// =========================================================================

pub struct OutlineTree {
    pub roots: Vec<usize>,
    pub children_of: HashMap<String, Vec<usize>>,
    pub sorted_rows: Vec<Arc<DataRow>>,
}

impl OutlineTree {
    /// Bucket the rows under their parents. A row is a child iff its
    /// `parent_id_col` names a present `id`. Every bucket is in the order of
    /// `sort_key`; the roots are in the order of `root_sort_key` when the view
    /// declares one, and roots of equal rank keep the order of `sort_key`.
    pub fn from_rows(
        rows: &[Arc<DataRow>],
        parent_id_col: &str,
        sort_key: &SortKey,
        root_sort_key: Option<&SortKey>,
    ) -> Self {
        let sorted_rows = sorted_rows(rows, Some(sort_key));

        let mut roots: Vec<usize> = Vec::new();
        let mut children_of: HashMap<String, Vec<usize>> = HashMap::new();

        let ids: std::collections::HashSet<&str> = sorted_rows
            .iter()
            // ALLOW(raw_row_id_column): key — membership set for the parent/child join; compared as
            // text, never converted
            .filter_map(|r| r.get("id").and_then(|v| v.as_string()))
            .collect();

        for (i, row) in sorted_rows.iter().enumerate() {
            let pid = row
                .get(parent_id_col)
                .and_then(|v| v.as_string())
                .unwrap_or("");

            let parent_exists = ids.contains(pid);

            if !parent_exists {
                roots.push(i);
            } else {
                children_of.entry(pid.to_string()).or_default().push(i);
            }
        }

        if let Some(root_sort_key) = root_sort_key {
            roots.sort_by_cached_key(|&i| root_sort_key.rank(&sorted_rows[i]));
        }

        Self {
            roots,
            children_of,
            sorted_rows,
        }
    }

    pub fn walk_depth_first<F, W>(&self, mut render_item: F) -> Vec<W>
    where
        F: FnMut(&Arc<DataRow>, usize) -> W,
    {
        let mut result = Vec::new();
        self.walk_level(&self.roots, 0, &mut render_item, &mut result);
        result
    }

    fn walk_level<F, W>(
        &self,
        indices: &[usize],
        depth: usize,
        render_item: &mut F,
        result: &mut Vec<W>,
    ) where
        F: FnMut(&Arc<DataRow>, usize) -> W,
    {
        for &i in indices {
            let row = &self.sorted_rows[i];
            result.push(render_item(row, depth));

            // ALLOW(raw_row_id_column): key — index key into `children_of`;
            // compared as text, never converted
            if let Some(own_id) = row.get("id").and_then(|v| v.as_string()) {
                if let Some(child_indices) = self.children_of.get(own_id) {
                    self.walk_level(child_indices, depth + 1, render_item, result);
                }
            }
        }
    }
}

// =========================================================================
// Screen layout partitioning
// =========================================================================

#[derive(Debug, PartialEq)]
pub struct CollapsibleRegion<W> {
    pub block_id: Option<String>,
    pub widget: W,
}

pub struct MainRegion<W> {
    pub block_id: Option<String>,
    pub widget: W,
}

pub struct ScreenLayoutPartition<W> {
    pub left_sidebar: Option<CollapsibleRegion<W>>,
    pub main: Vec<MainRegion<W>>,
    pub right_sidebar: Option<CollapsibleRegion<W>>,
}

/// Check whether any rows have `collapse_to = "drawer"` (case-insensitive).
pub fn has_drawer_rows(rows: &[Arc<DataRow>]) -> bool {
    rows.iter().any(|row| {
        row.get("collapse_to")
            .or(row.get("collapse-to"))
            .and_then(|v| v.as_string())
            .is_some_and(|s| s.eq_ignore_ascii_case("drawer"))
    })
}

pub fn partition_screen_columns<W, F>(
    rows: &[Arc<DataRow>],
    mut render_row: F,
) -> ScreenLayoutPartition<W>
where
    F: FnMut(&DataRow) -> W,
{
    struct Spec<W> {
        is_drawer: bool,
        block_id: Option<String>,
        widget: W,
    }

    let specs: Vec<Spec<W>> = rows
        .iter()
        .map(|row| {
            let collapse_to = row
                .get("collapse_to")
                .or(row.get("collapse-to"))
                .and_then(|v| v.as_string());
            let is_drawer = collapse_to.is_some_and(|s| s.eq_ignore_ascii_case("drawer"));
            let block_id = row
                // ALLOW(raw_row_id_column): label — the partition region's id; its one
                // production consumer (waterui `columns`) reads only the widget
                .get("id")
                .and_then(|v| v.as_string())
                .map(|s| s.to_string());
            Spec {
                is_drawer,
                block_id,
                widget: render_row(row),
            }
        })
        .collect();

    let mut first_drawer_idx = None;
    let mut last_drawer_idx = None;
    for (i, spec) in specs.iter().enumerate() {
        if spec.is_drawer {
            if first_drawer_idx.is_none() {
                first_drawer_idx = Some(i);
            }
            last_drawer_idx = Some(i);
        }
    }

    let mut left_sidebar = None;
    let mut right_sidebar = None;
    let mut main = Vec::new();

    for (i, spec) in specs.into_iter().enumerate() {
        if Some(i) == first_drawer_idx {
            left_sidebar = Some(CollapsibleRegion {
                block_id: spec.block_id,
                widget: spec.widget,
            });
        } else if Some(i) == last_drawer_idx && first_drawer_idx != last_drawer_idx {
            right_sidebar = Some(CollapsibleRegion {
                block_id: spec.block_id,
                widget: spec.widget,
            });
        } else {
            main.push(MainRegion {
                block_id: spec.block_id,
                widget: spec.widget,
            });
        }
    }

    ScreenLayoutPartition {
        left_sidebar,
        main,
        right_sidebar,
    }
}

pub struct ResolvedArgs {
    pub positional: Vec<Value>,
    pub positional_exprs: Vec<RenderExpr>,
    pub named: HashMap<String, Value>,
    /// Reactive row-set args populated by `resolve_args_with` when a
    /// value-function returns `InterpValue::Rows`. Read by streaming
    /// Collection-param widgets (e.g. `list(#{collection: focus_chain()})`).
    ///
    /// Kept as a separate field (rather than folding into `named`) so
    /// existing scalar accessors and builders stay byte-compatible.
    pub rows: HashMap<String, Arc<dyn ReactiveRowProvider>>,
    pub templates: HashMap<String, RenderExpr>,
    /// The widget these args were resolved for, when the caller knew it.
    /// Its declared params answer "is this arg a template?" per-widget;
    /// `None` (value functions, synthetic arg bags) falls back to the
    /// global `is_template_arg` allowlist.
    pub widget: Option<&'static crate::WidgetMeta>,
}

impl ResolvedArgs {
    pub fn from_positional_value(value: Value) -> Self {
        Self {
            positional: vec![value],
            positional_exprs: Vec::new(),
            named: HashMap::new(),
            rows: HashMap::new(),
            templates: HashMap::new(),
            widget: None,
        }
    }

    pub fn from_positional_exprs(exprs: Vec<RenderExpr>) -> Self {
        Self {
            positional: Vec::new(),
            positional_exprs: exprs,
            named: HashMap::new(),
            rows: HashMap::new(),
            templates: HashMap::new(),
            widget: None,
        }
    }

    pub fn get_string(&self, name: &str) -> Option<&str> {
        self.named.get(name).and_then(|v| v.as_string())
    }

    pub fn get_string_or(&self, name: &str, default: &str) -> String {
        self.get_string(name)
            .map(|s| s.to_string())
            .unwrap_or_else(|| default.to_string())
    }

    pub fn get_f64(&self, name: &str) -> Option<f64> {
        self.named.get(name).and_then(value_to_f64)
    }

    pub fn get_positional_f64(&self, index: usize) -> Option<f64> {
        self.positional.get(index).and_then(value_to_f64)
    }

    pub fn get_bool(&self, name: &str) -> Option<bool> {
        self.named.get(name).and_then(|v| match v {
            Value::Boolean(b) => Some(*b),
            _ => None,
        })
    }

    /// Read a named bool arg, failing loud when it is present with a
    /// non-boolean value. `Ok(None)` = absent, `Ok(Some(b))` = a real boolean,
    /// `Err` = present but not a boolean literal (a config bug the caller must
    /// surface, never silently coerce).
    pub fn get_bool_strict(&self, name: &str) -> Result<Option<bool>, String> {
        match self.named.get(name) {
            None => Ok(None),
            Some(Value::Boolean(b)) => Ok(Some(*b)),
            Some(other) => Err(format!("arg `{name}` must be a boolean, got {other:?}")),
        }
    }

    /// Read a named numeric arg, failing loud when it is present with a
    /// non-numeric value. `Ok(None)` = absent, `Ok(Some(f))` = a real number,
    /// `Err` = present but not numeric (a config bug the caller must surface,
    /// never silently coerce to a default). Mirrors [`Self::get_bool_strict`].
    pub fn get_f64_strict(&self, name: &str) -> Result<Option<f64>, String> {
        match self.named.get(name) {
            None => Ok(None),
            Some(v) => match value_to_f64(v) {
                Some(f) => Ok(Some(f)),
                None => Err(format!("arg `{name}` must be a number, got {v:?}")),
            },
        }
    }

    /// The value a typed param was given: positional slot `slot` when it holds
    /// one, else the named arg. `Null` (a nested widget call, a missing
    /// column) counts as not given.
    fn param_value(&self, slot: Option<usize>, name: &str) -> Option<&Value> {
        slot.and_then(|i| self.positional.get(i))
            .filter(|v| !v.is_null())
            .or_else(|| self.named.get(name).filter(|v| !v.is_null()))
    }

    /// A typed `String` param. A scalar is drawn as its text; a value with no
    /// text form is refused, never replaced by the default.
    pub fn param_string(&self, slot: Option<usize>, name: &str) -> Result<Option<String>, String> {
        self.param_value(slot, name)
            .map(|v| match v {
                Value::String(s) | Value::DateTime(s) | Value::Json(s) => Ok(s.clone()),
                Value::Integer(i) => Ok(i.to_string()),
                Value::Float(f) => Ok(f.to_string()),
                Value::Boolean(b) => Ok(b.to_string()),
                other => Err(format!("arg `{name}` must be text, got {other:?}")),
            })
            .transpose()
    }

    /// A typed number param; anything but a number is refused.
    pub fn param_f64(&self, slot: Option<usize>, name: &str) -> Result<Option<f64>, String> {
        self.param_value(slot, name)
            .map(|v| {
                value_to_f64(v).ok_or_else(|| format!("arg `{name}` must be a number, got {v:?}"))
            })
            .transpose()
    }

    /// A typed bool param; anything but a boolean is refused.
    pub fn param_bool(&self, name: &str) -> Result<Option<bool>, String> {
        self.param_value(None, name)
            .map(|v| match v {
                Value::Boolean(b) => Ok(*b),
                other => Err(format!("arg `{name}` must be a boolean, got {other:?}")),
            })
            .transpose()
    }

    /// Get positional arg as string, coercing non-string values.
    pub fn get_positional_string(&self, index: usize) -> Option<String> {
        self.positional.get(index).and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Integer(i) => Some(i.to_string()),
            Value::Float(f) => Some(f.to_string()),
            Value::Boolean(b) => Some(b.to_string()),
            Value::Null => None,
            other => Some(format!("{other:?}")),
        })
    }

    /// If positional arg at `index` was a `col("foo")` reference, return "foo".
    pub fn get_positional_column_name(&self, index: usize) -> Option<&str> {
        match self.positional_exprs.get(index) {
            Some(RenderExpr::ColumnRef { name }) => Some(name.as_str()),
            _ => None,
        }
    }

    /// The unevaluated expression passed under `name`, or `None` when the arg
    /// was absent.
    ///
    /// Asking for a name that this widget does not classify as a template is a
    /// programming error, not an absent arg: such an arg was already evaluated
    /// to a scalar during resolution, so the lookup could never succeed and the
    /// feature behind it would be silently dead. Declare the param as `Expr` /
    /// `Collection` on the widget (or, for `raw fn` widgets, add it to
    /// `is_template_arg`).
    pub fn get_template(&self, name: &str) -> Option<&RenderExpr> {
        assert!(
            is_template_arg_for(self.widget, name),
            "widget `{}`: get_template({name:?}) but `{name}` is not a \
             declared Expr/Collection param and is not on the \
             is_template_arg allowlist — it was resolved as a scalar",
            self.widget.map_or("<unknown>", |m| m.name),
        );
        self.templates.get(name)
    }

    /// Reactive row-set named arg (e.g. `collection:` on a streaming
    /// list). Returns `None` if the arg was a scalar `Value` or absent.
    pub fn get_rows(&self, name: &str) -> Option<Arc<dyn ReactiveRowProvider>> {
        self.rows.get(name).cloned()
    }
}

fn value_to_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Float(f) => Some(*f),
        Value::Integer(i) => Some(*i as f64),
        _ => None,
    }
}

/// Dispatcher for named render-DSL functions that return `InterpValue`.
///
/// Implementations are provided by the render interpreter (widget +
/// value-function registry). A call to a name of neither kind fails the
/// enclosing evaluation, as does a value function refusing its arguments.
pub trait ValueFnLookup {
    /// `None` for a name this lookup cannot call.
    fn call_kind(&self, name: &str) -> Option<CallKind>;

    /// Answers `Some` for every name whose `call_kind` is `ValueFn`.
    fn invoke(&self, name: &str, args: &ResolvedArgs) -> Option<Result<InterpValue, ComputeError>>;

    /// The error for `call`, whose `name` has no `call_kind`.
    fn unknown_function(&self, name: &str, call: String) -> ComputeError;
}

/// What a called name in the render DSL refers to.
#[derive(Debug, Clone, Copy)]
pub enum CallKind {
    ValueFn,
    /// Its arguments are evaluated where the widget is built, not where the
    /// call is passed as an argument. The meta is `None` for a widget that
    /// declares no params.
    Widget(Option<&'static crate::WidgetMeta>),
}

/// The value functions every evaluation can call, a render's or not.
pub const CORE_VALUE_FN_NAMES: &[&str] = &["concat"];

/// The core value function named `name`. A render's lookup chains through
/// this beneath its registered value functions.
pub fn core_value_fn(name: &str) -> Option<fn(&ResolvedArgs) -> Value> {
    match name {
        "concat" => Some(concat_invoke),
        _ => None,
    }
}

/// The names a value evaluated outside any render can call: the core value
/// functions, and no widget.
struct PlainValueFns;

impl ValueFnLookup for PlainValueFns {
    fn call_kind(&self, name: &str) -> Option<CallKind> {
        core_value_fn(name).map(|_| CallKind::ValueFn)
    }

    fn invoke(&self, name: &str, args: &ResolvedArgs) -> Option<Result<InterpValue, ComputeError>> {
        core_value_fn(name).map(|f| Ok(InterpValue::Value(f(args))))
    }

    fn unknown_function(&self, name: &str, call: String) -> ComputeError {
        ComputeError::NotAPlainValueFunction {
            name: name.to_string(),
            call,
        }
    }
}

/// `concat(a, b, c, ...)` — joins the display-string forms of every
/// positional arg. Promoted from `legacy_concat` in Task #12 so the
/// DSL has no magic-name special cases.
fn concat_invoke(resolved: &ResolvedArgs) -> Value {
    let parts: Vec<String> = resolved
        .positional
        .iter()
        .map(|v| v.to_display_string())
        .collect();
    Value::String(parts.join(""))
}

/// Key bound for row maps accepted by the eval entry points: both the
/// `Arc<str>`-keyed `StorageEntity` (engine side) and the String-keyed
/// `DataRow` (frontend/FRB side) qualify.
pub trait RowKey: std::borrow::Borrow<str> + std::hash::Hash + Eq {}
impl<T: std::borrow::Borrow<str> + std::hash::Hash + Eq> RowKey for T {}

/// Everything a render expression's leaves can read while it is evaluated.
pub struct EvalEnv<'a, K: RowKey> {
    pub row: &'a HashMap<K, Value>,
}

impl<'a, K: RowKey> EvalEnv<'a, K> {
    pub fn of_row(row: &'a HashMap<K, Value>) -> Self {
        EvalEnv { row }
    }
}

/// Resolve the arguments of a call that is no widget — a value function's,
/// an operation's: every arg needs a value.
///
/// Scalar-valued results are placed in `positional` / `named`; row-set
/// results end up in `rows` under their named-arg key; a positional row set
/// is a `WrongType` error.
pub fn resolve_args_with<K: RowKey>(
    args: &[Arg],
    env: &EvalEnv<'_, K>,
    fns: &dyn ValueFnLookup,
) -> Result<ResolvedArgs, ComputeError> {
    resolve_args(args, env, fns, None, &|_| true)
}

/// Resolve the arguments of a call to `widget`. Its declared params decide
/// templateness, so a migrated widget needs no entry in `is_template_arg`;
/// a positional arg no param binds to is a child slot, where a widget call
/// stays `Null` for the builder to interpret from `positional_exprs`.
pub fn resolve_widget_args<K: RowKey>(
    args: &[Arg],
    env: &EvalEnv<'_, K>,
    fns: &dyn ValueFnLookup,
    widget: Option<&'static crate::WidgetMeta>,
) -> Result<ResolvedArgs, ComputeError> {
    resolve_args(args, env, fns, widget, &|index| {
        widget.is_some_and(|meta| meta.is_value_slot(index))
    })
}

fn resolve_args<K: RowKey>(
    args: &[Arg],
    env: &EvalEnv<'_, K>,
    fns: &dyn ValueFnLookup,
    widget: Option<&'static crate::WidgetMeta>,
    is_value_slot: &dyn Fn(usize) -> bool,
) -> Result<ResolvedArgs, ComputeError> {
    let mut positional = Vec::new();
    let mut positional_exprs = Vec::new();
    let mut named = HashMap::new();
    let mut rows = HashMap::new();
    let mut templates = HashMap::new();

    for arg in args {
        match &arg.name {
            Some(name) if is_template_arg_for(widget, name) => {
                templates.insert(name.clone(), arg.value.clone());
            }
            Some(name) => match eval_at(&arg.value, env, fns, Slot::Value)
                .map_err(|e| e.placed_in(|| format!("arg `{name}`")))?
            {
                InterpValue::Value(v) => {
                    named.insert(name.clone(), v);
                }
                InterpValue::Rows(p) => {
                    rows.insert(name.clone(), p);
                }
            },
            None => {
                let index = positional_exprs.len();
                let slot = if is_value_slot(index) {
                    Slot::Value
                } else {
                    Slot::Child
                };
                positional_exprs.push(arg.value.clone());
                match eval_at(&arg.value, env, fns, slot)
                    .map_err(|e| e.placed_in(|| format!("positional arg {index}")))?
                {
                    InterpValue::Value(v) => positional.push(v),
                    InterpValue::Rows(_) => {
                        return Err(ComputeError::WrongType {
                            context: format!("positional arg {index} `{}`", arg.value.to_rhai()),
                            expected: "a scalar value or a widget, not a row set; pass a row set \
                                       as a named arg such as `collection:`",
                            value: Value::Null,
                        });
                    }
                }
            }
        }
    }

    Ok(ResolvedArgs {
        positional,
        positional_exprs,
        named,
        rows,
        templates,
        widget,
    })
}

/// Per-widget answer to "must this named arg stay an unevaluated template?".
///
/// A widget that declares the param decides for itself; everything else —
/// `raw fn` widgets with no declared params, value functions, undeclared args
/// — is judged by the global allowlist below. Migrating a widget to typed
/// params is therefore what retires its allowlist entries.
pub fn is_template_arg_for(widget: Option<&crate::WidgetMeta>, name: &str) -> bool {
    match widget.and_then(|m| m.classifies_as_template(name)) {
        Some(declared) => declared,
        None => is_template_arg(name),
    }
}

/// Global allowlist for widgets that have not been migrated to typed
/// params. Templateness is really per-widget, so every name here is a widget's
/// question answered for the whole DSL — shrink this list, don't grow it.
pub fn is_template_arg(name: &str) -> bool {
    matches!(
        name,
        "item_template"
            | "item"
            | "header"
            | "header_template"
            | "child_template"
            | "action"
            | "shift_action"
            | "cmd_action"
            | "ctrl_action"
            | "alt_action"
            | "parent_id"
            | "sortkey"
            | "sort_key"
            | "context"
            | "states"
            | "columns"
    ) || name.starts_with("mode_")
}

/// Evaluate a value outside any render — a rule action's param, a filter
/// predicate: only the core value functions can be called. Crate-private, so
/// a render evaluates through the lookup its `BuilderServices` hands out.
pub(crate) fn eval_plain_value<K: RowKey>(
    expr: &RenderExpr,
    row: &HashMap<K, Value>,
) -> Result<Value, ComputeError> {
    match eval_to_interp(expr, &EvalEnv::of_row(row), &PlainValueFns)? {
        InterpValue::Value(v) => Ok(v),
        InterpValue::Rows(_) => unreachable!("a core value function returned rows"),
    }
}

/// Evaluate a `RenderExpr` that needs a value into an `InterpValue`.
///
/// Dispatches `FunctionCall`s through `fns`; a call to a widget or to a name
/// `fns` does not know is an error.
pub fn eval_to_interp<K: RowKey>(
    expr: &RenderExpr,
    env: &EvalEnv<'_, K>,
    fns: &dyn ValueFnLookup,
) -> Result<InterpValue, ComputeError> {
    eval_at(expr, env, fns, Slot::Value)
}

/// Where an expression is evaluated. A widget call in a child slot is the
/// child, which the builder interprets itself; anywhere else it is refused.
#[derive(Debug, Clone, Copy)]
enum Slot {
    Child,
    Value,
}

fn eval_at<K: RowKey>(
    expr: &RenderExpr,
    env: &EvalEnv<'_, K>,
    fns: &dyn ValueFnLookup,
    slot: Slot,
) -> Result<InterpValue, ComputeError> {
    use InterpValue::*;
    Ok(match expr {
        RenderExpr::Literal { value } => Value(value.clone()),
        RenderExpr::ColumnRef { name } => Value(
            env.row
                .get(name.as_str())
                .cloned()
                .unwrap_or(crate::Value::Null),
        ),
        RenderExpr::BinaryOp {
            op: op @ (BinaryOperator::And | BinaryOperator::Or),
            left,
            right,
        } => {
            let context = format!("`{}` left operand", op.to_rhai());
            let l = as_bool(&eval_operand(left, env, fns)?, &context)?;
            if l == (*op == BinaryOperator::Or) {
                return Ok(Value(crate::Value::Boolean(l)));
            }
            let r = eval_operand(right, env, fns)?;
            Value(eval_binary_op(op, &crate::Value::Boolean(l), &r)?)
        }
        RenderExpr::BinaryOp { op, left, right } => {
            let l = eval_operand(left, env, fns)?;
            let r = eval_operand(right, env, fns)?;
            Value(eval_binary_op(op, &l, &r)?)
        }
        RenderExpr::Not { operand } => Value(crate::Value::Boolean(!as_bool(
            &eval_operand(operand, env, fns)?,
            "`!` operand",
        )?)),
        RenderExpr::If {
            condition,
            then,
            otherwise,
        } => {
            let condition = eval_operand(condition, env, fns)?;
            return eval_at(choose_branch(&condition, then, otherwise)?, env, fns, slot);
        }
        RenderExpr::FunctionCall { name, args } => match fns.call_kind(name) {
            Some(CallKind::Widget(_)) => match slot {
                Slot::Child => Value(crate::Value::Null),
                Slot::Value => {
                    return Err(ComputeError::WidgetInValuePosition {
                        widget: name.clone(),
                        call: expr.to_rhai(),
                        place: None,
                    });
                }
            },
            Some(CallKind::ValueFn) => {
                let resolved = resolve_args_with(args, env, fns)?;
                fns.invoke(name, &resolved).unwrap_or_else(|| {
                    panic!("`{name}` is a value fn by `call_kind`, but `invoke` does not know it")
                })?
            }
            None => return Err(fns.unknown_function(name, expr.to_rhai())),
        },
        RenderExpr::Array { items } => Value(crate::Value::Array(
            items
                .iter()
                .map(|i| eval_scalar(i, env, fns, slot))
                .collect::<Result<_, _>>()?,
        )),
        RenderExpr::Object { fields } => Value(crate::Value::Object(
            fields
                .iter()
                .map(|(k, v)| Ok((k.clone(), eval_scalar(v, env, fns, slot)?)))
                .collect::<Result<_, ComputeError>>()?,
        )),
        RenderExpr::LiveBlock { block_id } => {
            Value(crate::Value::String(format!("[LiveBlock: {}]", block_id)))
        }
    })
}

/// One operator over two evaluated operands, with the semantics of the typed
/// computations ([`crate::computation`]): a missing arithmetic or text operand
/// gives a missing result, a wrongly typed one is an error. `&&` and `||` see
/// both operands here; [`eval_to_interp`] short-circuits them before this.
pub fn eval_binary_op(
    op: &BinaryOperator,
    left: &Value,
    right: &Value,
) -> Result<Value, ComputeError> {
    let arith = |op| arith_apply(op, left, right);
    let cmp = |op: CmpOp| Ok(Value::Boolean(op.apply(left, right)?));
    match op {
        BinaryOperator::Add => arith(ArithOp::Add),
        BinaryOperator::Sub => arith(ArithOp::Sub),
        BinaryOperator::Mul => arith(ArithOp::Mul),
        BinaryOperator::Div => arith(ArithOp::Div),
        BinaryOperator::Concat => concat_apply(left, right),
        BinaryOperator::Eq => cmp(CmpOp::Eq),
        BinaryOperator::Neq => cmp(CmpOp::Ne),
        BinaryOperator::Gt => cmp(CmpOp::Gt),
        BinaryOperator::Lt => cmp(CmpOp::Lt),
        BinaryOperator::Gte => cmp(CmpOp::Ge),
        BinaryOperator::Lte => cmp(CmpOp::Le),
        BinaryOperator::And => Ok(Value::Boolean(
            as_bool(left, "`&&` left operand")? && as_bool(right, "`&&` right operand")?,
        )),
        BinaryOperator::Or => Ok(Value::Boolean(
            as_bool(left, "`||` left operand")? || as_bool(right, "`||` right operand")?,
        )),
    }
}

/// The branch an `if` takes for an evaluated condition. A missing condition
/// is not true, so it takes `otherwise`.
pub fn choose_branch<'a>(
    condition: &Value,
    then: &'a RenderExpr,
    otherwise: &'a RenderExpr,
) -> Result<&'a RenderExpr, ComputeError> {
    let taken = match condition {
        Value::Null => false,
        other => as_bool(other, "`if` condition")?,
    };
    Ok(if taken { then } else { otherwise })
}

/// An operand of an operator, `!` or `if`: a scalar, never a row set.
fn eval_operand<K: RowKey>(
    expr: &RenderExpr,
    env: &EvalEnv<'_, K>,
    fns: &dyn ValueFnLookup,
) -> Result<Value, ComputeError> {
    eval_scalar(expr, env, fns, Slot::Value)
}

fn eval_scalar<K: RowKey>(
    expr: &RenderExpr,
    env: &EvalEnv<'_, K>,
    fns: &dyn ValueFnLookup,
    slot: Slot,
) -> Result<Value, ComputeError> {
    match eval_at(expr, env, fns, slot)? {
        InterpValue::Value(v) => Ok(v),
        InterpValue::Rows(_) => Err(ComputeError::WrongType {
            context: format!("the operand `{}`", expr.to_rhai()),
            expected: "a scalar value, not a row set",
            value: Value::Null,
        }),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod mutation_gap_tests;

#[cfg(test)]
mod sort_key_tests;
