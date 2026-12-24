//! @c4 component
//! @c4 layer Engine
//! Pattern: Adapter
//! @c4 uses holon-api "shared value & operation types" "Rust"
//! @c4 uses holon-core "core datasource traits" "Rust"
//! @c4 uses holon-engine "Petri-net engine" "Rust"
//! @c4 uses holon-expr "compiled Rhai expressions" "Rust"
//!
//! Materialization layer: Holon task blocks → Petri Net for WSJF ranking.
//!
//! Reads task blocks from the database and constructs a Petri Net where:
//! - Tokens represent entities (the user, referenced people/documents)
//! - Transitions represent tasks (with dependency ordering via completion
//!   tokens)
//! - The objective function scores tasks via prototypal inheritance with `=`
//!   computed properties
//!
//! Prototype blocks define both literal defaults and `=`-prefixed Rhai computed
//! attributes. Instance (task) blocks inherit from and override prototype
//! properties.
//!
//! Content prefix parsing order (each strips its marker):
//! 1. `>` — sequential dependency on previous sibling
//! 2. `@[[Person]]:` — delegation to another person
//! 3. `?` — question producing a knowledge token
//!
//! The engine then ranks enabled transitions by WSJF (Δobj / duration).

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;

use chrono::DateTime;
use chrono::Utc;
use holon_api::CompiledExpr;
use holon_api::EntityUri;
use holon_api::block::Block;
use holon_api::computation::Computation;
use holon_api::expr_parser::ExprParseErrorKind;
use holon_api::types::DependsOn;
use holon_api::types::Priority;
use holon_api::types::Timestamp;
use holon_engine::Marking;
use holon_engine::NetDef;
use holon_engine::ObjectiveTerm;
use holon_engine::PostcondExpr;
use holon_engine::PrecondSpec;
use holon_engine::TokenState;
use holon_engine::TransitionDef;
use holon_engine::arc::AttrInit;
use holon_engine::arc::CreateArc;
use holon_engine::arc::InputArc;
use holon_engine::arc::OutputArc;
pub use holon_engine::engine::Engine;
pub use holon_engine::engine::RankedTransition;
use holon_engine::engine::transitions_by_id;
use holon_engine::value::DurationMinutes;
use holon_engine::value::MAX_DURATION_MINUTES;
use holon_engine::value::Value;
use rhai::Engine as RhaiEngine;

mod parser;
pub use parser::DEFAULT_VERB_DICT;
pub use parser::Executor;
pub use parser::ParsedTask;
pub use parser::Verb;
pub use parser::VerbDict;
pub use parser::VerbOp;
pub use parser::VerbOpParseError;
pub use parser::ViaRoute;

mod waiting;
pub use waiting::OpenTarget;
pub use waiting::WaitGraph;
pub use waiting::WaitNode;
pub use waiting::WaitReason;
pub use waiting::WaitTask;
pub use waiting::WaitingTask;
use waiting::stored_task_state;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Failures materializing task blocks into a Petri net. These arise from
/// *external* stored data (org drawer properties, block content, prototype
/// blocks) reached via the live `rank_tasks` MCP tool, so they are returned as
/// errors — never `panic!` — so the tool surfaces them instead of aborting the
/// process (fail-loud, not fail-by-crash).
#[derive(Debug, thiserror::Error)]
pub enum PetriError {
    #[error("stored property '{name}' on block {block_id} is not numeric: {detail}")]
    NonNumericProperty {
        block_id: String,
        name: String,
        detail: String,
    },
    #[error("stored property '{name}' = {value} on block {block_id} is not an integer")]
    NonIntegerProperty {
        block_id: String,
        name: String,
        value: f64,
    },
    #[error("stored '{field}' on block {block_id} has unexpected type: {detail}")]
    UnexpectedPropertyType {
        block_id: String,
        field: String,
        detail: String,
    },
    #[error("invalid prototype property '{name}' on block {block_id}: {detail}")]
    InvalidPrototypeProperty {
        block_id: String,
        name: String,
        detail: String,
    },
    #[error("stored priority {value} on block {block_id} is invalid: {detail}")]
    InvalidPriority {
        block_id: String,
        value: i64,
        detail: String,
    },
    #[error("stored deadline {value:?} on block {block_id} is not a valid timestamp: {detail}")]
    InvalidDeadline {
        block_id: String,
        value: String,
        detail: String,
    },
    #[error("Rhai eval error for computed property '{name}': {detail}\n  expr: {expr}")]
    ComputedEval {
        name: String,
        detail: String,
        expr: String,
    },
    #[error("prototype literal '{name}' is the non-finite float {value}")]
    NonFiniteLiteral { name: String, value: f64 },
    #[error("context property '{name}' is the non-finite float {value}")]
    NonFiniteContextProperty { name: String, value: f64 },
    #[error("Rhai computed property '{name}' returned no finite number: {detail}")]
    ComputedNonNumeric { name: String, detail: String },
    #[error("block ids {a:?} and {b:?} both sanitize to Rhai identifier fragment {frag:?}")]
    FragmentCollision { a: String, b: String, frag: String },
    #[error(
        "no task is ranked, because the formulas of these tasks do not end: {}\n\
         the last of them: {last}",
        .tasks.join(", ")
    )]
    FormulasWithoutEnd {
        tasks: Vec<String>,
        last: Box<PetriError>,
    },
    #[error(
        "stored duration {value} minutes on block {block_id} is out of range (expected 1..={max} \
         — ~10 years)"
    )]
    DurationOutOfRange {
        block_id: String,
        value: i64,
        max: i64,
    },
    #[error("the ranking engine failed: {0}")]
    Engine(String),
}

// ---------------------------------------------------------------------------
// Token
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct TaskToken {
    pub id: String,
    pub token_type: String,
    pub attributes: BTreeMap<String, Value>,
}

impl TokenState for TaskToken {
    fn id(&self) -> &str {
        &self.id
    }
    fn token_type(&self) -> &str {
        &self.token_type
    }
    fn get(&self, attr: &str) -> Option<&Value> {
        self.attributes.get(attr)
    }
    fn attrs(&self) -> &BTreeMap<String, Value> {
        &self.attributes
    }
}

// ---------------------------------------------------------------------------
// Transition
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct TaskTransition {
    pub id: String,
    /// The block id of the task this transition materializes. For delegated
    /// tasks the `{id}_delegate` sub-transition shares its parent task's block
    /// id — engine identity lives in `id`, API-facing block identity here.
    pub source_block_id: String,
    pub label: String,
    pub inputs: Vec<InputArc>,
    pub outputs: Vec<OutputArc>,
    pub creates: Vec<CreateArc>,
    pub duration: DurationMinutes,
}

impl TransitionDef for TaskTransition {
    fn id(&self) -> &str {
        &self.id
    }
    fn inputs(&self) -> &[InputArc] {
        &self.inputs
    }
    fn outputs(&self) -> &[OutputArc] {
        &self.outputs
    }
    fn creates(&self) -> &[CreateArc] {
        &self.creates
    }
    fn duration_minutes(&self) -> DurationMinutes {
        self.duration
    }
}

// ---------------------------------------------------------------------------
// Net
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct TaskNet {
    pub transitions: Vec<TaskTransition>,
    /// The weight of each task, for its completion token.
    pub objective_terms: Vec<ObjectiveTerm>,
    /// Open tasks without a transition.
    pub refused: Vec<RefusedTask>,
}

impl NetDef for TaskNet {
    type Transition = TaskTransition;

    fn transitions(&self) -> Box<dyn Iterator<Item = &TaskTransition> + '_> {
        Box::new(self.transitions.iter())
    }

    fn transition(&self, id: &str) -> Option<&TaskTransition> {
        self.transitions.iter().find(|t| t.id == id)
    }

    fn objective_terms(&self) -> &[ObjectiveTerm] {
        &self.objective_terms
    }

    // The task adapter has no economic constraints and does not discount:
    // no term of its objective references `discount`, so a discount rate
    // would be inert. Both dimensions stay available on the generic `NetDef`
    // trait for YAML nets that do use them.
    fn constraints(&self) -> &[CompiledExpr] {
        &[]
    }

    fn discount_rate(&self) -> f64 {
        0.0
    }
}

// ---------------------------------------------------------------------------
// Marking
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct TaskMarking {
    pub clock: DateTime<Utc>,
    pub tokens: Vec<TaskToken>,
}

impl Marking for TaskMarking {
    type Token = TaskToken;

    fn clock(&self) -> DateTime<Utc> {
        self.clock
    }

    fn set_clock(&mut self, t: DateTime<Utc>) {
        self.clock = t;
    }

    fn tokens(&self) -> Box<dyn Iterator<Item = &TaskToken> + '_> {
        Box::new(self.tokens.iter())
    }

    fn token(&self, id: &str) -> Option<&TaskToken> {
        self.tokens.iter().find(|t| t.id == id)
    }

    fn set_attr(&mut self, token_id: &str, attr: &str, value: Value) {
        let token = self
            .tokens
            .iter_mut()
            .find(|t| t.id == token_id)
            .unwrap_or_else(|| panic!("token '{token_id}' not found"));
        token.attributes.insert(attr.to_string(), value);
    }

    fn create_token(
        &mut self,
        id: String,
        token_type: String,
        attrs: BTreeMap<String, Value>,
    ) -> Result<(), String> {
        if self.token(&id).is_some() {
            return Err(format!("token '{id}' already exists"));
        }
        self.tokens.push(TaskToken {
            id,
            token_type,
            attributes: attrs,
        });
        Ok(())
    }

    fn remove_token(&mut self, id: &str) {
        let len_before = self.tokens.len();
        self.tokens.retain(|t| t.id != id);
        assert!(
            self.tokens.len() < len_before,
            "token '{id}' not found for removal"
        );
    }
}

// ---------------------------------------------------------------------------
// Prototype system
// ---------------------------------------------------------------------------

/// A prototype property value: either a literal number or a derived
/// [`Computation`]. The computation is typed (SQL-plantable) when the `=`
/// expression is in the typed subset, otherwise a [`Computation::Script`].
#[derive(Clone, Debug)]
pub enum PrototypeValue {
    Literal(f64),
    Computed(Computation),
}

impl PartialEq for PrototypeValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (PrototypeValue::Literal(a), PrototypeValue::Literal(b)) => {
                (a - b).abs() < f64::EPSILON
            }
            (PrototypeValue::Computed(a), PrototypeValue::Computed(b)) => a == b,
            _ => false,
        }
    }
}

impl PrototypeValue {
    /// Parse a raw string into a PrototypeValue. `=`-prefixed strings become
    /// Computed (compiled immediately), otherwise the string must parse as
    /// f64.
    pub fn parse(engine: &RhaiEngine, raw: &str) -> Result<Self, String> {
        if let Some(expr) = raw.strip_prefix('=') {
            match holon_api::expr_parser::parse(expr) {
                Ok(comp) => Ok(PrototypeValue::Computed(comp)),
                Err(e) if e.kind == ExprParseErrorKind::NonFiniteLiteral => {
                    Err(format!("expression '{expr}': {e}"))
                }
                Err(subset_err) => {
                    // `DerivedFieldPlan::plan` discloses the Script routing.
                    let compiled = CompiledExpr::compile(engine, expr).map_err(|rhai_err| {
                        format!(
                            "expression '{expr}' is neither A2-subset-parseable ({subset_err}) \
                             nor valid Rhai ({rhai_err})"
                        )
                    })?;
                    Ok(PrototypeValue::Computed(Computation::Script(compiled)))
                }
            }
        } else {
            parse_finite(raw).map(PrototypeValue::Literal).map_err(|e| {
                format!(
                    "prototype value '{raw}' is neither a number nor a '='-prefixed Rhai \
                     expression: {e}"
                )
            })
        }
    }

    /// Returns the literal f64 if this is a Literal, None if Computed.
    pub fn as_literal(&self) -> Option<f64> {
        match self {
            PrototypeValue::Literal(f) => Some(*f),
            PrototypeValue::Computed(_) => None,
        }
    }
}

/// Default task prototype. Literal values are inherited defaults.
pub const DEFAULT_TASK_PROTOTYPE: &[(&str, f64)] = &[
    ("default_duration_minutes", 60.0),
    ("delegate_duration_minutes", 5.0),
    ("deadline_buffer_days", 3.0),
    ("deadline_penalty", 200.0),
];

fn default_computed_props(engine: &RhaiEngine) -> Vec<(&'static str, PrototypeValue)> {
    // Parsed like user-declared props, so defaults and overrides share one
    // path.
    let prop =
        |src: &str| PrototypeValue::parse(engine, src).expect("default computed prop must parse");
    vec![
        (
            "priority_weight",
            prop("=switch priority { 1.0 => 100.0, 2.0 => 40.0, 3.0 => 15.0, _ => 1.0 }"),
        ),
        (
            "urgency_weight",
            prop(
                "=if has_deadline == 0.0 { 0.0 } else if days_to_deadline > \
                 deadline_buffer_days { 0.0 } else if days_to_deadline <= 0.0 { \
                 deadline_penalty } else { deadline_penalty * (1.0 - days_to_deadline / \
                 deadline_buffer_days) }",
            ),
        ),
        (
            "position_weight",
            prop("=0.001 * (max_position - position)"),
        ),
        (
            "task_weight",
            prop("=priority_weight * (1.0 + urgency_weight) + position_weight"),
        ),
    ]
}

/// Resolve prototypal inheritance: prototype → instance → context, then
/// evaluate Computed expressions.
///
/// Returns all final attribute values as f64s.
pub fn resolve_prototype(
    prototype_props: &BTreeMap<String, PrototypeValue>,
    instance_props: &BTreeMap<String, PrototypeValue>,
    context_props: &BTreeMap<String, f64>,
) -> Result<BTreeMap<String, f64>, PetriError> {
    let mut merged: BTreeMap<String, PrototypeValue> = prototype_props.clone();
    for (k, v) in instance_props {
        merged.insert(k.clone(), v.clone());
    }

    let mut literals: BTreeMap<String, f64> = BTreeMap::new();
    let mut computed: BTreeMap<String, &Computation> = BTreeMap::new();

    for (k, v) in &merged {
        match v {
            PrototypeValue::Literal(f) => {
                if !f.is_finite() {
                    return Err(PetriError::NonFiniteLiteral {
                        name: k.clone(),
                        value: *f,
                    });
                }
                literals.insert(k.clone(), *f);
            }
            PrototypeValue::Computed(comp) => {
                computed.insert(k.clone(), comp);
            }
        }
    }

    for (k, v) in context_props {
        if !v.is_finite() {
            return Err(PetriError::NonFiniteContextProperty {
                name: k.clone(),
                value: *v,
            });
        }
        literals.insert(k.clone(), *v);
    }

    let sorted = topo_sort_computed(&computed);

    // The shared `Computation` evaluator keeps ranking and the derived-field
    // pipeline on one engine, so a field cannot score differently in each.
    let mut ctx: holon_api::computation::Context = literals
        .iter()
        .map(|(k, v)| (k.clone(), holon_api::Value::Float(*v)))
        .collect();

    for name in &sorted {
        let comp = computed[name.as_str()];
        let value = comp.eval(&ctx).map_err(|e| PetriError::ComputedEval {
            name: name.clone(),
            detail: e.to_string(),
            expr: computation_source(comp),
        })?;
        let val = value
            .as_f64()
            .ok_or_else(|| PetriError::ComputedNonNumeric {
                name: name.clone(),
                detail: format!("{value:?}"),
            })?;
        ctx.insert(name.clone(), holon_api::Value::Float(val));
        literals.insert(name.clone(), val);
    }

    Ok(literals)
}

/// A human-readable source for a computed [`Computation`], for error messages.
/// `Script` carries its original Rhai text; typed shapes have no source string,
/// so a structural debug rendering stands in.
fn computation_source(comp: &Computation) -> String {
    match comp {
        Computation::Script(expr) => expr.source.clone(),
        other => format!("{other:?}"),
    }
}

/// Does `comp` reference the field `other`? `Script` is opaque to structural
/// walking, so its Rhai source is scanned; typed shapes report their exact
/// referenced fields.
fn computation_references(comp: &Computation, other: &str) -> bool {
    match comp {
        Computation::Script(expr) => holon_core::util::expr_references(&expr.source, other),
        typed => typed.referenced_fields().contains(other),
    }
}

/// Topological sort of computed properties by dependency.
/// Scans each expression for references to other computed property names.
fn topo_sort_computed(computed: &BTreeMap<String, &Computation>) -> Vec<String> {
    let computed_names: HashSet<&str> = computed.keys().map(|s| s.as_str()).collect();
    let mut deps: HashMap<&str, Vec<&str>> = HashMap::new();

    for (name, comp) in computed {
        let mut name_deps = Vec::new();
        for other in &computed_names {
            if *other != name.as_str() && computation_references(comp, other) {
                name_deps.push(*other);
            }
        }
        deps.insert(name.as_str(), name_deps);
    }

    holon_core::util::topo_sort_kahn(&computed_names, &deps)
}

/// Build prototype properties from a block's properties, parsed at the
/// boundary.
pub fn block_to_prototype_props(
    engine: &RhaiEngine,
    block: &Block,
) -> Result<BTreeMap<String, PrototypeValue>, PetriError> {
    use holon_api::Value as HValue;
    let mut props = BTreeMap::new();
    for (k, v) in &block.properties {
        if k == "prototype_for" {
            continue;
        }
        let pv = match v {
            HValue::Float(f) if !f.is_finite() => {
                return Err(PetriError::InvalidPrototypeProperty {
                    block_id: block.id.to_string(),
                    name: k.clone(),
                    detail: format!("{f} is not a finite number"),
                });
            }
            HValue::Float(f) => PrototypeValue::Literal(*f),
            HValue::Integer(i) => PrototypeValue::Literal(*i as f64),
            HValue::String(s) => PrototypeValue::parse(engine, s).map_err(|detail| {
                PetriError::InvalidPrototypeProperty {
                    block_id: block.id.to_string(),
                    name: k.clone(),
                    detail,
                }
            })?,
            HValue::Boolean(b) => PrototypeValue::Literal(if *b { 1.0 } else { 0.0 }),
            _ => continue,
        };
        props.insert(k.clone(), pv);
    }
    // A computed duration is known only per task.
    for name in ["default_duration_minutes", "delegate_duration_minutes"] {
        if let Some(PrototypeValue::Literal(minutes)) = props.get(name) {
            prototype_minutes(name, *minutes, block.id.as_str())?;
        }
    }
    Ok(props)
}

/// Build context properties for a task during materialization. `position` is
/// its index among the open tasks of its parent.
fn build_context_props(
    task: &TaskInfo,
    position: usize,
    now: DateTime<Utc>,
    max_position: usize,
) -> BTreeMap<String, f64> {
    let mut ctx = BTreeMap::new();

    let priority = task.priority.map(|p| p.rank() as f64).unwrap_or(0.0);
    ctx.insert("priority".to_string(), priority);

    ctx.insert("position".to_string(), position as f64);
    ctx.insert("max_position".to_string(), max_position as f64);

    let has_deadline = if task.deadline.is_some() { 1.0 } else { 0.0 };
    ctx.insert("has_deadline".to_string(), has_deadline);
    if let Some(deadline) = &task.deadline {
        let days = (deadline.date() - now.date_naive()).num_days();
        ctx.insert("days_to_deadline".to_string(), days as f64);
    }

    ctx
}

/// Build the full default prototype: const literal defaults + compiled computed
/// expressions.
pub fn default_prototype_props(engine: &RhaiEngine) -> BTreeMap<String, PrototypeValue> {
    let mut props: BTreeMap<String, PrototypeValue> = DEFAULT_TASK_PROTOTYPE
        .iter()
        .map(|(k, v)| (k.to_string(), PrototypeValue::Literal(*v)))
        .collect();
    for (k, v) in default_computed_props(engine) {
        props.insert(k.to_string(), v);
    }
    props
}

/// Describes the "self" person — from a persistent Person block or defaults.
///
/// A self block is identified by having an `is_self` property set to `true`.
#[derive(Debug)]
pub struct SelfDescriptor {
    pub mental_slots_capacity: i64,
}

const DEFAULT_MENTAL_SLOTS_CAPACITY: i64 = 7;

/// Parse a numeric property value. Org drawer properties arrive as strings,
/// so `String` is parsed; any other non-numeric type is an error.
fn numeric_prop(block_id: &EntityUri, name: &str, v: &holon_api::Value) -> Result<f64, PetriError> {
    use holon_api::Value as HValue;
    match v {
        HValue::Float(f) => Ok(*f),
        HValue::Integer(i) => Ok(*i as f64),
        HValue::String(s) => parse_finite(s).map_err(|detail| PetriError::NonNumericProperty {
            block_id: block_id.to_string(),
            name: name.to_string(),
            detail,
        }),
        other => Err(PetriError::NonNumericProperty {
            block_id: block_id.to_string(),
            name: name.to_string(),
            detail: format!("non-numeric type {other:?}"),
        }),
    }
}

/// Rust's `f64` parser also takes `inf`, `NaN` and out-of-range text such as
/// `1e400`; none of them is a number a property can hold.
fn parse_finite(raw: &str) -> Result<f64, String> {
    let f: f64 = raw.parse().map_err(|e| format!("{raw:?}: {e}"))?;
    if f.is_finite() {
        Ok(f)
    } else {
        Err(format!("{raw:?} is not a finite number"))
    }
}

/// Parse an integer property value; fails loud on fractional or non-numeric
/// values.
fn integer_prop(block_id: &EntityUri, name: &str, v: &holon_api::Value) -> Result<i64, PetriError> {
    let f = numeric_prop(block_id, name, v)?;
    if f.fract() != 0.0 {
        return Err(PetriError::NonIntegerProperty {
            block_id: block_id.to_string(),
            name: name.to_string(),
            value: f,
        });
    }
    Ok(f as i64)
}

impl SelfDescriptor {
    pub fn from_block(block: &Block) -> Result<Self, PetriError> {
        let props = &block.properties;

        let mental_slots_capacity = match props.get("mental_slots_capacity") {
            Some(v) => integer_prop(&block.id, "mental_slots_capacity", v)?,
            None => DEFAULT_MENTAL_SLOTS_CAPACITY,
        };

        Ok(Self {
            mental_slots_capacity,
        })
    }

    pub fn defaults() -> Self {
        Self {
            mental_slots_capacity: DEFAULT_MENTAL_SLOTS_CAPACITY,
        }
    }

    /// Returns true if `block` is a self block (has `is_self` property set to
    /// true).
    pub fn is_self_block(block: &Block) -> bool {
        block
            .properties
            .get("is_self")
            .map(|v| matches!(v, holon_api::Value::Boolean(true)))
            .unwrap_or(false)
    }
}

/// Returns true if `block` is a prototype block (has `prototype_for` property).
pub fn is_prototype_block(block: &Block) -> bool {
    block.properties.contains_key("prototype_for")
}

/// Returns true if `block` is a verb-dictionary block — one that extends the
/// task-syntax verb dictionary at runtime. The marker is the presence of a
/// `verb_op` property (its companion `verb_surface` names the lemma to match).
pub fn is_verb_dict_block(block: &Block) -> bool {
    block.properties.contains_key("verb_op")
}

/// Parse one verb-dictionary block into a `(surface, VerbOp)` entry.
///
/// Disclosed skip semantics (fail-loud, never silent): an unknown `verb_op`
/// keyword, or a missing / empty / non-string `verb_surface`, yields a
/// `tracing::warn!` naming the block id and the defect and returns `None`. It
/// never panics and never silently drops a malformed block.
fn verb_entry_from_block(block: &Block) -> Option<(String, VerbOp)> {
    use holon_api::Value as HValue;

    let op = match block.properties.get("verb_op") {
        Some(HValue::String(kw)) => match VerbOp::from_keyword(kw) {
            Ok(op) => op,
            Err(e) => {
                tracing::warn!(block_id = %block.id, error = %e, "skipping verb-dict block: {e}");
                return None;
            }
        },
        Some(other) => {
            tracing::warn!(
                block_id = %block.id,
                "skipping verb-dict block: 'verb_op' is not a string ({other:?})"
            );
            return None;
        }
        None => return None,
    };

    let surface = match block.properties.get("verb_surface") {
        Some(HValue::String(s)) if !s.trim().is_empty() => s.clone(),
        Some(HValue::String(_)) => {
            tracing::warn!(
                block_id = %block.id,
                "skipping verb-dict block: 'verb_surface' is empty"
            );
            return None;
        }
        Some(other) => {
            tracing::warn!(
                block_id = %block.id,
                "skipping verb-dict block: 'verb_surface' is not a string ({other:?})"
            );
            return None;
        }
        None => {
            tracing::warn!(
                block_id = %block.id,
                "skipping verb-dict block: missing 'verb_surface'"
            );
            return None;
        }
    };

    Some((surface, op))
}

/// Resolve the runtime verb dictionary from a slice of blocks: the built-in
/// baseline overlaid with every well-formed verb-dictionary block (marked by
/// [`is_verb_dict_block`]). This is the ONLY way to obtain a runtime
/// [`VerbDict`] — the live "dictionary-as-blocks" extension seam. Malformed
/// entries are skipped with a disclosed warning (see
/// [`verb_entry_from_block`]); well-formed siblings and the built-ins are
/// unaffected.
pub fn resolve_verb_dict(blocks: &[Block]) -> VerbDict {
    let user_entries = blocks
        .iter()
        .filter(|b| is_verb_dict_block(b))
        .filter_map(verb_entry_from_block);
    VerbDict::resolve(user_entries)
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// Parse content prefixes in order: `>`, `@[[Person]]:`, `?`.
/// Returns (cleaned_content, has_sequential_dep, executor, is_question).
///
/// This is the narrow, materialization-facing slice of the richer boundary
/// parser in [`mod@parser`] ([`ParsedTask`]): it detects the leading prefixes
/// and executor while preserving the full (possibly multi-line) content body
/// verbatim for `wiki_links` extraction. `materialize` does not consume
/// [`ParsedTask`] yet.
pub fn parse_content_prefixes(raw: &str) -> (String, bool, Executor, bool) {
    let mut content = raw.trim().to_string();
    let mut has_sequential_dep = false;
    let mut executor = Executor::SelfExec;
    let mut is_question = false;

    if content.starts_with('>') {
        has_sequential_dep = true;
        content = content[1..].trim_start().to_string();
    }

    if content.starts_with("@[[")
        && let Some(bracket_end) = content.find("]]")
    {
        let person = content[3..bracket_end].to_string();
        let after_bracket = &content[bracket_end + 2..];
        if let Some(rest) = after_bracket.strip_prefix(':') {
            executor = Executor::Delegated { person };
            content = rest.trim_start().to_string();
        }
    }

    if content.starts_with('?') {
        is_question = true;
        content = content[1..].trim_start().to_string();
    }

    (content, has_sequential_dep, executor, is_question)
}

/// The different values of `items`, in the order of their first occurrence.
fn distinct(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(item.clone()))
        .collect()
}

/// Extract `[[wiki links]]` from text content. Handles `[[target][display]]`
/// syntax.
pub fn extract_wiki_links(content: &str) -> Vec<String> {
    let mut links = Vec::new();
    let mut remaining = content;
    while let Some(start) = remaining.find("[[") {
        remaining = &remaining[start + 2..];
        if let Some(end) = remaining.find("]]") {
            let link = remaining[..end].to_string();
            let target = link.split("][").next().unwrap_or(&link).to_string();
            if !target.is_empty() {
                links.push(target);
            }
            remaining = &remaining[end + 2..];
        } else {
            break;
        }
    }
    links
}

// ---------------------------------------------------------------------------
// TaskInfo
// ---------------------------------------------------------------------------

struct TaskInfo {
    block_id: String,
    parent_id: String,
    content: String,
    priority: Option<Priority>,
    deadline: Option<Timestamp>,
    depends_on: DependsOn,
    duration_minutes: Option<DurationMinutes>,
    is_completed: bool,
    executor: Executor,
    is_question: bool,
}

impl TaskInfo {
    fn from_block(block: &Block, graph: &WaitGraph<usize>) -> Result<Option<Self>, PetriError> {
        use holon_api::Value as HValue;
        let props = &block.properties;

        // Not a task (no task_state) — not an error, just skipped.
        let Some(task_state) = stored_task_state(block)? else {
            return Ok(None);
        };
        // Left out of the net, an open question also keeps every task that
        // depends on it blocked until it is answered.
        if task_state.is_open_question() {
            return Ok(None);
        }

        let priority = match props.get("priority") {
            Some(v) => {
                let i = integer_prop(&block.id, "priority", v)?;
                Some(
                    Priority::from_rank(i as i32).map_err(|e| PetriError::InvalidPriority {
                        block_id: block.id.to_string(),
                        value: i,
                        detail: e.to_string(),
                    })?,
                )
            }
            None => None,
        };

        let deadline = match props.get("deadline") {
            Some(HValue::String(s)) => {
                Some(
                    Timestamp::parse(s).map_err(|e| PetriError::InvalidDeadline {
                        block_id: block.id.to_string(),
                        value: s.clone(),
                        detail: e.to_string(),
                    })?,
                )
            }
            Some(other) => {
                return Err(PetriError::UnexpectedPropertyType {
                    block_id: block.id.to_string(),
                    field: "deadline".to_string(),
                    detail: format!("{other:?}"),
                });
            }
            None => None,
        };

        let depends_on = DependsOn::from(graph.targets(block.id.as_str()));

        let duration_minutes = match props.get("duration") {
            Some(v) => {
                let d = integer_prop(&block.id, "duration", v)?;
                let duration =
                    DurationMinutes::try_from(d).map_err(|_| PetriError::DurationOutOfRange {
                        block_id: block.id.to_string(),
                        value: d,
                        max: MAX_DURATION_MINUTES,
                    })?;
                Some(duration)
            }
            None => None,
        };

        let is_completed = task_state.is_done();

        let (content, _, executor, is_question) = parse_content_prefixes(&block.content);

        Ok(Some(TaskInfo {
            block_id: block.id.to_string(),
            parent_id: block.parent_id.to_string(),
            content,
            priority,
            deadline,
            depends_on,
            duration_minutes,
            is_completed,
            executor,
            is_question,
        }))
    }

    fn label(&self) -> String {
        self.content.lines().next().unwrap_or_default().to_string()
    }

    /// The different link targets, in the order of the text.
    fn wiki_links(&self) -> Vec<String> {
        distinct(extract_wiki_links(&self.content))
    }
}

// ---------------------------------------------------------------------------
// Materialization
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct MentalSlotsInfo {
    pub occupied: usize,
    pub capacity: usize,
}

#[derive(Debug)]
pub struct RankResult {
    pub ranked: Vec<RankedTask>,
    /// Each open task that a target keeps waiting.
    pub waiting: Vec<WaitingTask>,
    /// Each open task whose formula failed; it can be in `waiting` too.
    pub refused: Vec<RefusedTask>,
    pub mental_slots: MentalSlotsInfo,
}

/// An open task without a rank, because a formula of the prototype fails for
/// it.
#[derive(Clone, Debug, PartialEq)]
pub struct RefusedTask {
    pub block_id: String,
    pub label: String,
    pub error: String,
}

#[derive(Debug)]
pub struct RankedTask {
    pub block_id: String,
    pub label: String,
    pub delta_obj: f64,
    pub delta_per_minute: f64,
    pub duration_minutes: f64,
}

/// `blocks` are in block order.
fn wait_graph(blocks: &[Block]) -> Result<WaitGraph<usize>, PetriError> {
    let mut graph = WaitGraph::default();
    for (order, block) in blocks.iter().enumerate() {
        graph.set(block.id.as_str(), Some(WaitNode::of(block, order)?));
    }
    Ok(graph)
}

/// Materialize a list of blocks into a Petri Net and initial marking.
pub fn materialize(
    blocks: &[Block],
    self_desc: &SelfDescriptor,
    prototype_props: &BTreeMap<String, PrototypeValue>,
) -> Result<(TaskNet, TaskMarking), PetriError> {
    materialize_at(
        blocks,
        self_desc,
        prototype_props,
        DateTime::from_timestamp_millis(holon_api::clock::now_millis()).expect("now within range"),
    )
}

/// Like `materialize` but with an explicit `now` for testability.
pub fn materialize_at(
    blocks: &[Block],
    self_desc: &SelfDescriptor,
    prototype_props: &BTreeMap<String, PrototypeValue>,
    now: DateTime<Utc>,
) -> Result<(TaskNet, TaskMarking), PetriError> {
    let graph = wait_graph(blocks)?;
    let mut tasks: Vec<TaskInfo> = Vec::new();
    for b in blocks {
        if let Some(t) = TaskInfo::from_block(b, &graph)? {
            tasks.push(t);
        }
    }

    let mut frag_to_id: BTreeMap<String, &str> = BTreeMap::new();
    for task in &tasks {
        let frag = rhai_ident_fragment(&task.block_id);
        if let Some(prev) = frag_to_id.insert(frag.clone(), &task.block_id)
            && prev != task.block_id
        {
            return Err(PetriError::FragmentCollision {
                a: prev.to_string(),
                b: task.block_id.clone(),
                frag,
            });
        }
    }

    let active: Vec<&TaskInfo> = tasks.iter().filter(|t| !t.is_completed).collect();
    let completed: Vec<&TaskInfo> = tasks.iter().filter(|t| t.is_completed).collect();

    let mut tokens = vec![build_self_token(self_desc)];
    tokens.extend(build_completion_tokens(&completed));
    tokens.extend(build_entity_tokens(&active));
    tokens.extend(build_delegate_tokens(&active));

    let max_position = active.len();

    let mut open_in_list: HashMap<&str, usize> = HashMap::new();
    // One for all tasks: a new engine costs more than the rest of a task.
    let rhai_engine = RhaiEngine::new();
    let mut objective_terms = Vec::with_capacity(active.len());
    let mut refused = Vec::new();
    let mut without_end = Vec::new();
    let mut transitions: Vec<TaskTransition> = Vec::new();
    for task in &active {
        let next_position = open_in_list.entry(&task.parent_id).or_default();
        let position = *next_position;
        *next_position += 1;
        let instance_props = task_to_instance_props_from_info(task);
        let context = build_context_props(task, position, now, max_position);
        let steps =
            resolve_prototype(prototype_props, &instance_props, &context).and_then(|resolved| {
                Ok((
                    build_task_transitions(&rhai_engine, task, &resolved)?,
                    resolved,
                ))
            });
        match steps {
            Ok((steps, resolved)) => {
                transitions.extend(steps);
                objective_terms.push(ObjectiveTerm::Token {
                    token: completion_token_id(&task.block_id),
                    weight: objective_weight(prototype_value(&resolved, "task_weight")),
                });
            }
            Err(error) => {
                if is_operation_limit(&error) {
                    without_end.push(format!("'{}' ({})", task.label(), task.block_id));
                    if without_end.len() == MAX_FORMULAS_WITHOUT_END {
                        return Err(PetriError::FormulasWithoutEnd {
                            tasks: without_end,
                            last: Box::new(error),
                        });
                    }
                }
                refused.push(RefusedTask {
                    block_id: task.block_id.clone(),
                    label: task.label(),
                    error: error.to_string(),
                });
            }
        }
    }

    let net = TaskNet {
        transitions,
        objective_terms,
        refused,
    };
    let marking = TaskMarking { clock: now, tokens };

    Ok((net, marking))
}

/// Each such formula costs all operations of the limit, so a vault of any size
/// must stop early.
const MAX_FORMULAS_WITHOUT_END: usize = 10;

fn is_operation_limit(error: &PetriError) -> bool {
    let limit = rhai::EvalAltResult::ErrorTooManyOperations(rhai::Position::NONE).to_string();
    matches!(error, PetriError::ComputedEval { detail, .. } if detail.contains(&limit))
}

/// Weights are worth six decimals: smaller differences do not order tasks.
fn objective_weight(weight: f64) -> f64 {
    format!("{weight:.6}")
        .parse()
        .expect("a formatted f64 is a number")
}

/// A value that the built-in prototype defines, so each task has it.
fn prototype_value(resolved: &BTreeMap<String, f64>, name: &str) -> f64 {
    *resolved
        .get(name)
        .unwrap_or_else(|| panic!("the prototype has no `{name}`: it must extend the built-in one"))
}

fn prototype_minutes(
    name: &str,
    minutes: f64,
    block_id: &str,
) -> Result<DurationMinutes, PetriError> {
    DurationMinutes::try_from(minutes).map_err(|detail| PetriError::InvalidPrototypeProperty {
        block_id: block_id.to_string(),
        name: name.to_string(),
        detail,
    })
}

fn task_to_instance_props_from_info(task: &TaskInfo) -> BTreeMap<String, PrototypeValue> {
    let mut props = BTreeMap::new();
    if let Some(p) = task.priority {
        props.insert(
            "priority".to_string(),
            PrototypeValue::Literal(p.rank() as f64),
        );
    }
    if let Some(dur) = task.duration_minutes {
        props.insert("duration".to_string(), PrototypeValue::Literal(dur.into()));
    }
    props
}

// ALLOW(unused_param): self-token attributes are fixed today
fn build_self_token(_self_desc: &SelfDescriptor) -> TaskToken {
    TaskToken {
        id: "self".to_string(),
        token_type: "person".to_string(),
        attributes: {
            let mut a = BTreeMap::new();
            a.insert("status".to_string(), Value::String("active".to_string()));
            a
        },
    }
}

/// Deterministically map a block id to a valid Rhai identifier fragment.
///
/// Real block ids are EntityUris like `block:9f8e-…`; the ids of the tokens
/// that a step creates are Rhai source, so nothing in them may need an escape.
/// `materialize_at` asserts the mapping stays injective.
pub fn rhai_ident_fragment(id: &str) -> String {
    id.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// `id` holds only characters of [`rhai_ident_fragment`].
fn token_id_expr(engine: &RhaiEngine, id: &str) -> PostcondExpr {
    let literal = CompiledExpr::compile(engine, format!("\"{id}\""));
    PostcondExpr::Expr(literal.expect("a Rhai string literal compiles"))
}

fn completion_token_id(block_id: &str) -> String {
    format!("completed_{}", rhai_ident_fragment(block_id))
}

fn build_completion_tokens(completed: &[&TaskInfo]) -> Vec<TaskToken> {
    completed
        .iter()
        .map(|t| TaskToken {
            id: completion_token_id(&t.block_id),
            token_type: "completion".to_string(),
            attributes: {
                let mut a = BTreeMap::new();
                a.insert("source_task".to_string(), Value::String(t.block_id.clone()));
                a
            },
        })
        .collect()
}

fn build_entity_tokens(active: &[&TaskInfo]) -> Vec<TaskToken> {
    let mut seen = HashSet::new();
    let mut tokens = Vec::new();
    for task in active {
        for link in task.wiki_links() {
            if seen.insert(link.clone()) {
                let entity_type = if link.starts_with("People/") {
                    "person"
                } else {
                    "document"
                };
                tokens.push(TaskToken {
                    id: format!("link:{link}"),
                    token_type: entity_type.to_string(),
                    attributes: {
                        let mut a = BTreeMap::new();
                        a.insert("status".to_string(), Value::String("active".to_string()));
                        a
                    },
                });
            }
        }
    }
    tokens
}

fn build_delegate_tokens(active: &[&TaskInfo]) -> Vec<TaskToken> {
    let mut seen = HashSet::new();
    let mut tokens = Vec::new();
    for task in active {
        if let Executor::Delegated { ref person } = task.executor
            && seen.insert(person.clone())
        {
            tokens.push(TaskToken {
                id: format!("person_{person}"),
                token_type: "person".to_string(),
                attributes: {
                    let mut a = BTreeMap::new();
                    a.insert("status".to_string(), Value::String("active".to_string()));
                    a.insert("name".to_string(), Value::String(person.clone()));
                    a
                },
            });
        }
    }
    tokens
}

/// One arc on a completion token for each dependency of `task`.
fn dependency_arcs(task: &TaskInfo) -> (Vec<InputArc>, Vec<OutputArc>) {
    let arcs = task.depends_on.iter().enumerate().map(|(i, dep_id)| {
        let bind = format!("dep_{i}");
        let source_task = PrecondSpec::Exact(dep_id.clone());
        let input = InputArc {
            bind: bind.clone(),
            token_type: "completion".to_string(),
            precond: BTreeMap::from([("source_task".to_string(), source_task)]),
            consume: false,
        };
        let output = OutputArc {
            from: bind,
            postcond: BTreeMap::new(),
        };
        (input, output)
    });
    arcs.unzip()
}

/// Build transitions for a single task. Returns 1 transition for self-executed
/// tasks, 2 for delegated tasks (delegate sub-transition + main transition).
/// `resolved` holds the prototype's values for this task.
fn build_task_transitions(
    engine: &RhaiEngine,
    task: &TaskInfo,
    resolved: &BTreeMap<String, f64>,
) -> Result<Vec<TaskTransition>, PetriError> {
    let default_minutes =
        |name: &str| prototype_minutes(name, prototype_value(resolved, name), &task.block_id);
    let mut transitions = Vec::new();
    let fragment = rhai_ident_fragment(&task.block_id);
    let mut creates = Vec::new();
    // Arcs with an exact condition come first: when one of them has no token,
    // the search ends before it tries tokens for the arcs that take any.
    let (mut inputs, mut outputs) = dependency_arcs(task);

    match &task.executor {
        // `@agent:` async firing is not yet wired; until then an agent-executed
        // task borrows Self exactly like a self transition (PetriNet.md defers
        // the async agent sub-net). It never crashes — the task still
        // materializes.
        Executor::SelfExec | Executor::Agent { .. } => {
            inputs.push(InputArc {
                bind: "self".to_string(),
                token_type: "person".to_string(),
                precond: BTreeMap::new(),
                consume: false,
            });
            outputs.push(OutputArc {
                from: "self".to_string(),
                postcond: BTreeMap::new(),
            });
        }
        Executor::Delegated { person } => {
            let mut delegate_inputs = inputs.clone();
            delegate_inputs.push(InputArc {
                bind: "self".to_string(),
                token_type: "person".to_string(),
                precond: BTreeMap::new(),
                consume: false,
            });
            let mut delegate_outputs = outputs.clone();
            delegate_outputs.push(OutputArc {
                from: "self".to_string(),
                postcond: BTreeMap::new(),
            });
            transitions.push(TaskTransition {
                id: format!("{}_delegate", task.block_id),
                source_block_id: task.block_id.clone(),
                label: format!("Delegate to {person}"),
                inputs: delegate_inputs,
                outputs: delegate_outputs,
                creates: vec![CreateArc {
                    id_expr: token_id_expr(engine, &format!("waiting_for_{fragment}")),
                    token_type: "waiting".to_string(),
                    attrs: {
                        let mut a = BTreeMap::new();
                        a.insert(
                            "source_task".to_string(),
                            AttrInit::Literal(Value::String(task.block_id.clone())),
                        );
                        a.insert(
                            "delegate".to_string(),
                            AttrInit::Literal(Value::String(person.clone())),
                        );
                        a
                    },
                }],
                duration: default_minutes("delegate_duration_minutes")?,
            });

            let person_bind = format!("delegate_{}", person.replace(' ', "_"));
            let mut pcond = BTreeMap::new();
            pcond.insert("name".to_string(), PrecondSpec::Exact(person.clone()));
            inputs.push(InputArc {
                bind: person_bind.clone(),
                token_type: "person".to_string(),
                precond: pcond,
                consume: false,
            });
            outputs.push(OutputArc {
                from: person_bind,
                postcond: BTreeMap::new(),
            });

            let wait_bind = format!("wait_{}", task.block_id);
            let mut wcond = BTreeMap::new();
            wcond.insert(
                "source_task".to_string(),
                PrecondSpec::Exact(task.block_id.clone()),
            );
            inputs.push(InputArc {
                bind: wait_bind,
                token_type: "waiting".to_string(),
                precond: wcond,
                consume: true,
            });
        }
    }

    for (i, link) in task.wiki_links().iter().enumerate() {
        let entity_type = if link.starts_with("People/") {
            "person"
        } else {
            "document"
        };
        let bind_name = format!("link_{i}");
        inputs.push(InputArc {
            bind: bind_name.clone(),
            token_type: entity_type.to_string(),
            precond: BTreeMap::new(),
            consume: false,
        });
        outputs.push(OutputArc {
            from: bind_name,
            postcond: BTreeMap::new(),
        });
    }

    creates.push(CreateArc {
        id_expr: token_id_expr(engine, &completion_token_id(&task.block_id)),
        token_type: "completion".to_string(),
        attrs: {
            let mut a = BTreeMap::new();
            a.insert(
                "source_task".to_string(),
                AttrInit::Literal(Value::String(task.block_id.clone())),
            );
            a.insert(
                "task_weight".to_string(),
                AttrInit::Literal(Value::Float(prototype_value(resolved, "task_weight"))),
            );
            a
        },
    });

    if task.is_question {
        creates.push(CreateArc {
            id_expr: token_id_expr(engine, &format!("knowledge_{fragment}")),
            token_type: "knowledge".to_string(),
            attrs: {
                let mut a = BTreeMap::new();
                a.insert(
                    "source_task".to_string(),
                    AttrInit::Literal(Value::String(task.block_id.clone())),
                );
                a.insert(
                    "confidence".to_string(),
                    AttrInit::Literal(Value::Float(0.8)),
                );
                a
            },
        });
    }

    let duration = match task.duration_minutes {
        Some(minutes) => minutes,
        None => default_minutes("default_duration_minutes")?,
    };

    transitions.push(TaskTransition {
        id: task.block_id.clone(),
        source_block_id: task.block_id.clone(),
        label: task.label(),
        inputs,
        outputs,
        creates,
        duration,
    });

    Ok(transitions)
}

// ---------------------------------------------------------------------------
// Ranking
// ---------------------------------------------------------------------------

/// Rank tasks using the engine's WSJF algorithm.
///
/// Scans `blocks` for special blocks:
/// - A block with `prototype_for` → used as prototype properties
/// - A block with `is_self: true` → used as the self token source
/// - All other blocks with `task_state` → treated as tasks
pub fn rank_tasks(blocks: &[Block]) -> Result<RankResult, PetriError> {
    let rhai_engine = holon_expr::bounded_engine();

    let prototype_block = blocks.iter().find(|b| is_prototype_block(b));
    let self_block = blocks.iter().find(|b| SelfDescriptor::is_self_block(b));

    let mut prototype_props = default_prototype_props(&rhai_engine);
    if let Some(pb) = prototype_block {
        let overrides = block_to_prototype_props(&rhai_engine, pb)?;
        for (k, v) in overrides {
            prototype_props.insert(k, v);
        }
    }

    let self_desc = match self_block {
        Some(b) => SelfDescriptor::from_block(b)?,
        None => SelfDescriptor::defaults(),
    };

    let (net, marking) = materialize(blocks, &self_desc, &prototype_props)?;

    let engine = Engine::new();
    let enabled = engine.enabled(&net, &marking).map_err(PetriError::Engine)?;
    let ranked = engine
        .rank(&net, &marking, &enabled)
        .map_err(PetriError::Engine)?;

    let transitions = transitions_by_id(&net);
    let ranked_tasks = ranked
        .into_iter()
        .map(|rt| {
            let transition = transitions[rt.binding.transition_id.as_str()];
            RankedTask {
                block_id: transition.source_block_id.clone(),
                label: transition.label.clone(),
                delta_obj: rt.delta_obj,
                delta_per_minute: rt.delta_per_minute,
                duration_minutes: transition.duration.into(),
            }
        })
        .collect();

    let mut open_targets = wait_graph(blocks)?.waiting();
    let mut waiting = Vec::new();
    let mut occupied = 0;
    for block in blocks {
        if let Some(state) = stored_task_state(block)?
            && state.is_doing()
            && state.is_active()
        {
            occupied += 1;
        }
        if let Some(open_targets) = open_targets.remove(block.id.as_str()) {
            let (content, ..) = parse_content_prefixes(&block.content);
            waiting.push(WaitingTask {
                block_id: block.id.to_string(),
                label: content.lines().next().unwrap_or_default().to_string(),
                open_targets,
            });
        }
    }

    Ok(RankResult {
        ranked: ranked_tasks,
        waiting,
        refused: net.refused,
        mental_slots: MentalSlotsInfo {
            occupied,
            capacity: self_desc.mental_slots_capacity as usize,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task_block(id: &EntityUri, content: &str, state: &str) -> Block {
        let mut b = Block::new_text(id.clone(), EntityUri::block("parent-1"), content);
        b.set_property("task_state", holon_api::Value::String(state.to_string()));
        b
    }

    /// Dependent computed fields resolve in topological order.
    #[test]
    fn resolve_prototype_evaluates_through_computation_and_chains() {
        let engine = holon_expr::bounded_engine();
        let computed = |src: &str| PrototypeValue::parse(&engine, &format!("={src}")).unwrap();

        let mut prototype: BTreeMap<String, PrototypeValue> = BTreeMap::new();
        prototype.insert(
            "priority_weight".to_string(),
            computed("switch priority { 1.0 => 100.0, 2.0 => 40.0, _ => 1.0 }"),
        );
        prototype.insert("task_weight".to_string(), computed("priority_weight * 2.0"));

        let mut context: BTreeMap<String, f64> = BTreeMap::new();
        context.insert("priority".to_string(), 1.0);

        let resolved = resolve_prototype(&prototype, &BTreeMap::new(), &context)
            .expect("resolve_prototype must succeed");

        assert_eq!(resolved.get("priority_weight").copied(), Some(100.0));
        assert_eq!(
            resolved.get("task_weight").copied(),
            Some(200.0),
            "task_weight must chain off the freshly-computed priority_weight"
        );
    }

    #[test]
    fn resolve_prototype_is_fail_loud_on_non_numeric() {
        let engine = holon_expr::bounded_engine();
        let mut prototype: BTreeMap<String, PrototypeValue> = BTreeMap::new();
        // A string literal is outside the A2 subset, so this falls back to a
        // Rhai Script that yields a non-numeric value -> fail-loud.
        prototype.insert(
            "bad".to_string(),
            PrototypeValue::parse(&engine, "=\"not a number\"").unwrap(),
        );

        let err = resolve_prototype(&prototype, &BTreeMap::new(), &BTreeMap::new())
            .expect_err("non-numeric computed value must fail loud");
        assert!(
            matches!(err, PetriError::ComputedNonNumeric { .. }),
            "expected ComputedNonNumeric, got {err:?}"
        );
    }

    /// An example, not a property: the order itself is covered where it is
    /// computed; this assures that its refusal arrives as an error.
    #[test]
    fn a_prototype_whose_properties_read_each_other_is_refused_with_the_cycle() {
        let engine = holon_expr::bounded_engine();
        let prototype = BTreeMap::from([
            (
                "a".to_string(),
                PrototypeValue::parse(&engine, "=b + 1").unwrap(),
            ),
            (
                "b".to_string(),
                PrototypeValue::parse(&engine, "=a + 1").unwrap(),
            ),
        ]);
        let err = resolve_prototype(&prototype, &BTreeMap::new(), &BTreeMap::new())
            .expect_err("a cycle has no value");
        assert!(err.to_string().contains("a -> b -> a"), "{err}");
    }

    #[test]
    fn a_non_finite_computed_value_is_refused() {
        let engine = holon_expr::bounded_engine();
        for (expr, shown) in [("=1.0 / 0.0", "inf"), ("=0.0 / 0.0", "NaN")] {
            let mut prototype: BTreeMap<String, PrototypeValue> = BTreeMap::new();
            prototype.insert(
                "ratio".to_string(),
                PrototypeValue::parse(&engine, expr).unwrap(),
            );

            let outcome = resolve_prototype(&prototype, &BTreeMap::new(), &BTreeMap::new());
            assert!(
                matches!(&outcome, Err(PetriError::ComputedEval { name, detail, .. })
                    if name == "ratio" && detail.contains(&format!("non-finite float {shown}"))),
                "{expr} must be refused as non-finite, got {outcome:?}"
            );
        }
    }

    #[test]
    fn a_rust_built_non_finite_literal_is_refused_by_name() {
        for value in [f64::INFINITY, f64::NAN] {
            let mut prototype: BTreeMap<String, PrototypeValue> = BTreeMap::new();
            prototype.insert("ratio".to_string(), PrototypeValue::Literal(value));

            let outcome = resolve_prototype(&prototype, &BTreeMap::new(), &BTreeMap::new());
            assert!(
                matches!(&outcome, Err(PetriError::NonFiniteLiteral { name, .. }) if name == "ratio"),
                "{value} literal must be refused by name, got {outcome:?}"
            );
        }
    }

    #[test]
    fn a_non_finite_literal_expression_is_refused() {
        let engine = holon_expr::bounded_engine();
        for expr in ["=1e999", "=9e999"] {
            let mut prototype: BTreeMap<String, PrototypeValue> = BTreeMap::new();
            let outcome = PrototypeValue::parse(&engine, expr).map(|pv| {
                prototype.insert("ratio".to_string(), pv);
                resolve_prototype(&prototype, &BTreeMap::new(), &BTreeMap::new())
            });
            assert!(
                matches!(&outcome, Err(detail) if detail.contains(&expr[1..])),
                "{expr} must be refused where it is parsed, naming its text, got {outcome:?}"
            );
        }
    }

    #[test]
    fn a_non_finite_context_property_is_refused_by_name() {
        let mut context: BTreeMap<String, f64> = BTreeMap::new();
        context.insert("priority".to_string(), 1.0);
        context.insert("seed".to_string(), f64::INFINITY);

        let outcome = resolve_prototype(&BTreeMap::new(), &BTreeMap::new(), &context);
        assert!(
            matches!(&outcome, Err(PetriError::NonFiniteContextProperty { name, .. }) if name == "seed"),
            "an infinite context property must be refused by name, got {outcome:?}"
        );
    }

    #[test]
    fn a_non_finite_stored_prototype_float_is_refused_by_name() {
        let engine = holon_expr::bounded_engine();
        let mut block = Block::new_text(EntityUri::block_random(), EntityUri::block("p"), "Proto");
        block
            .properties
            .insert("weight".to_string(), holon_api::Value::Float(f64::NAN));

        let outcome = block_to_prototype_props(&engine, &block);
        assert!(
            matches!(&outcome, Err(PetriError::InvalidPrototypeProperty { name, detail, .. })
                if name == "weight" && detail.contains("NaN")),
            "a NaN prototype property must be refused by name, got {outcome:?}"
        );
    }

    /// Real block ids are EntityUris (`block:<uuid>`) whose `:`/`-` are invalid
    /// in Rhai identifiers — rank_tasks must still compile the objective and
    /// return real block ids, never delegate sub-transition ids.
    #[test]
    fn rank_tasks_with_real_entity_uri_ids() {
        let self_task = EntityUri::block_random();
        let delegated_task = EntityUri::block_random();
        let done_task = EntityUri::block_random();

        let blocks = vec![
            task_block(&self_task, "Write the report", "TODO"),
            task_block(&delegated_task, "@[[Alice]]: review doc", "TODO"),
            task_block(&done_task, "Old chore", "DONE"),
        ];

        let result = rank_tasks(&blocks).expect("rank_tasks must succeed on real ids");

        assert!(!result.ranked.is_empty(), "active tasks must be ranked");
        let real_ids = [self_task.to_string(), delegated_task.to_string()];
        for rt in &result.ranked {
            assert!(
                real_ids.contains(&rt.block_id),
                "ranked block_id {:?} is not a real block id",
                rt.block_id
            );
        }
        assert!(
            result.ranked.iter().any(|rt| rt.block_id == real_ids[1]),
            "delegated task must surface under its own block id"
        );
    }

    /// Pins the exact WSJF `rank()` output so the load-time compilation of
    /// postconditions / create-arc id-exprs (`PostcondExpr`) cannot silently
    /// change ranking semantics. Two self-executed TODO tasks, distinct
    /// priorities, no deadline: higher priority must rank first and each
    /// Δobjective must equal its completion-token weight
    /// (`priority_weight * (1 + urgency=0) + position_weight`), with
    /// Δper-minute = Δobjective / 60m default duration.
    #[test]
    fn rank_output_is_pinned_for_priority_ordering() {
        let high = EntityUri::block_random();
        let low = EntityUri::block_random();

        let mut hb = task_block(&high, "High priority task", "TODO");
        hb.set_property("priority", holon_api::Value::Integer(1));
        let mut lb = task_block(&low, "Low priority task", "TODO");
        lb.set_property("priority", holon_api::Value::Integer(3));

        let result = rank_tasks(&[hb, lb]).expect("rank_tasks must succeed");

        assert_eq!(result.ranked.len(), 2, "both active tasks must be ranked");
        assert_eq!(
            result.ranked[0].block_id,
            high.to_string(),
            "priority 1 (`[#A]`) must rank first"
        );
        assert_eq!(
            result.ranked[1].block_id,
            low.to_string(),
            "priority 3 (`[#C]`) must rank second"
        );

        // max_position = 2 active tasks; positions are block indices 0 and 1.
        let expect_high = 100.0 + 0.001 * (2.0 - 0.0);
        let expect_low = 15.0 + 0.001 * (2.0 - 1.0);
        let eps = 1e-6;
        assert!(
            (result.ranked[0].delta_obj - expect_high).abs() < eps,
            "high Δobj = {}, want {expect_high}",
            result.ranked[0].delta_obj
        );
        assert!(
            (result.ranked[1].delta_obj - expect_low).abs() < eps,
            "low Δobj = {}, want {expect_low}",
            result.ranked[1].delta_obj
        );
        assert!(
            (result.ranked[0].delta_per_minute - expect_high / 60.0).abs() < eps,
            "high Δ/min = {}",
            result.ranked[0].delta_per_minute
        );
        assert!(
            (result.ranked[1].delta_per_minute - expect_low / 60.0).abs() < eps,
            "low Δ/min = {}",
            result.ranked[1].delta_per_minute
        );
    }

    /// Org drawer properties arrive as strings — they must be parsed, and
    /// garbage must fail loud rather than silently defaulting.
    #[test]
    fn self_descriptor_parses_string_properties() {
        let mut b = Block::new_text(EntityUri::block_random(), EntityUri::block("p"), "Self");
        b.set_property("is_self", holon_api::Value::Boolean(true));
        b.set_property(
            "mental_slots_capacity",
            holon_api::Value::String("5".to_string()),
        );

        let desc = SelfDescriptor::from_block(&b).expect("valid self block parses");
        assert_eq!(desc.mental_slots_capacity, 5);
    }

    #[test]
    fn self_descriptor_errors_on_garbage_mental_slots_capacity() {
        let mut b = Block::new_text(EntityUri::block_random(), EntityUri::block("p"), "Self");
        b.set_property(
            "mental_slots_capacity",
            holon_api::Value::String("lots".to_string()),
        );
        let err = SelfDescriptor::from_block(&b)
            .expect_err("garbage mental_slots_capacity must fail loud, not silently default");
        assert!(
            err.to_string().contains("is not numeric"),
            "error must name the failure, got: {err}"
        );
    }

    #[test]
    fn non_finite_number_text_is_refused_where_it_is_parsed() {
        let engine = holon_expr::bounded_engine();
        for raw in ["inf", "-infinity", "NaN", "1e400"] {
            let mut b = Block::new_text(EntityUri::block_random(), EntityUri::block("p"), "Self");
            b.set_property(
                "mental_slots_capacity",
                holon_api::Value::String(raw.to_string()),
            );
            let err = SelfDescriptor::from_block(&b).expect_err("a non-finite number must fail");
            assert!(
                matches!(err, PetriError::NonNumericProperty { .. })
                    && err.to_string().contains("not a finite number"),
                "{raw}: {err}"
            );

            let err = PrototypeValue::parse(&engine, raw)
                .expect_err("a non-finite prototype literal must fail");
            assert!(err.contains("not a finite number"), "{raw}: {err}");
        }
    }

    /// A delegate name with `"` and `\\` is token data, never Rhai source.
    #[test]
    fn rank_tasks_tolerates_quotes_and_backslashes_in_names() {
        let self_task = EntityUri::block_random();
        let delegated = EntityUri::block_random();
        let blocks = vec![
            task_block(&self_task, "Write the report", "TODO"),
            task_block(&delegated, "@[[Al\"ice\\Bob]]: review doc", "TODO"),
        ];
        let result =
            rank_tasks(&blocks).expect("names with quotes/backslashes must not break ranking");
        assert!(!result.ranked.is_empty(), "active tasks must be ranked");
    }

    /// A duration past chrono's range is refused at the parse boundary.
    #[test]
    fn rank_tasks_errors_on_overflowing_duration() {
        let t = EntityUri::block_random();
        let mut b = task_block(&t, "Huge task", "TODO");
        b.set_property("duration", holon_api::Value::Integer(200_000_000_000_000));
        let err = rank_tasks(&[b]).expect_err("overflowing duration must be an Err, not a panic");
        assert!(
            err.to_string().contains("out of range"),
            "error must name the range violation, got: {err}"
        );
    }

    /// A formula without end is an error of its task, and an error of the
    /// whole ranking when it takes the time of many tasks.
    #[test]
    fn a_formula_without_end_is_stopped() {
        let mut proto = Block::new_text(
            EntityUri::block_random(),
            EntityUri::block("p"),
            "Prototype",
        );
        proto.set_property(
            "prototype_for",
            holon_api::Value::String("task".to_string()),
        );
        proto.set_property(
            "task_weight",
            holon_api::Value::String("= while true {}".to_string()),
        );
        let vault = |tasks: usize| {
            let mut blocks = vec![proto.clone()];
            blocks.extend(
                (0..tasks).map(|_| task_block(&EntityUri::block_random(), "Normal task", "TODO")),
            );
            blocks
        };

        let result = rank_tasks(&vault(MAX_FORMULAS_WITHOUT_END - 1)).unwrap();
        assert!(result.ranked.is_empty());
        assert_eq!(result.refused.len(), MAX_FORMULAS_WITHOUT_END - 1);
        for task in &result.refused {
            assert!(task.error.contains("operations"), "{}", task.error);
        }

        let blocks = vault(MAX_FORMULAS_WITHOUT_END);
        let err = rank_tasks(&blocks).unwrap_err().to_string();
        assert!(err.contains("do not end"), "{err}");
        for task in &blocks[1..] {
            let named = format!("'Normal task' ({})", task.id);
            assert!(err.contains(&named), "{named} is not in: {err}");
        }
    }

    fn verb_dict_block(id: &EntityUri, verb_op: &str, verb_surface: &str) -> Block {
        let mut b = Block::new_text(id.clone(), EntityUri::block("dict-parent"), "verb entry");
        b.set_property("verb_op", holon_api::Value::String(verb_op.to_string()));
        b.set_property(
            "verb_surface",
            holon_api::Value::String(verb_surface.to_string()),
        );
        b
    }

    #[test]
    fn is_verb_dict_block_marker() {
        let dict = verb_dict_block(&EntityUri::block_random(), "research", "recensire");
        assert!(is_verb_dict_block(&dict));

        let task = task_block(&EntityUri::block_random(), "a task", "TODO");
        assert!(!is_verb_dict_block(&task));
    }

    #[test]
    fn resolve_verb_dict_from_blocks() {
        let blocks = vec![
            verb_dict_block(&EntityUri::block_random(), "research", "recensire"),
            // Re-point a built-in surface: "prüfen" is Check by default.
            verb_dict_block(&EntityUri::block_random(), "research", "prüfen"),
        ];
        let dict = resolve_verb_dict(&blocks);

        let novel = ParsedTask::parse_with_dict("recensire [[Report]]", &dict);
        assert_eq!(novel.verb.map(|v| v.op), Some(VerbOp::Research));

        let repointed = ParsedTask::parse_with_dict("prüfen [[Report]]", &dict);
        assert_eq!(repointed.verb.map(|v| v.op), Some(VerbOp::Research));

        // Built-ins that no block touched survive.
        let builtin = ParsedTask::parse_with_dict("check [[Report]]", &dict);
        assert_eq!(builtin.verb.map(|v| v.op), Some(VerbOp::Check));
    }

    #[test]
    fn malformed_verb_block_is_skipped_disclosed() {
        // Unknown verb_op keyword — skipped, so its unique surface never lands.
        let bad_keyword = verb_dict_block(&EntityUri::block_random(), "frobnicate", "brokenverb");

        // Missing verb_surface (marker present so it is still discovered) —
        // skipped.
        let mut missing_surface = Block::new_text(
            EntityUri::block_random(),
            EntityUri::block("dict-parent"),
            "verb entry",
        );
        missing_surface.set_property("verb_op", holon_api::Value::String("order".to_string()));

        let good = verb_dict_block(&EntityUri::block_random(), "research", "recensire");

        let dict = resolve_verb_dict(&[bad_keyword, missing_surface, good]);

        // The good sibling still lands.
        assert_eq!(
            ParsedTask::parse_with_dict("recensire [[X]]", &dict)
                .verb
                .map(|v| v.op),
            Some(VerbOp::Research)
        );
        // Built-ins remain intact.
        assert_eq!(
            ParsedTask::parse_with_dict("check [[X]]", &dict)
                .verb
                .map(|v| v.op),
            Some(VerbOp::Check)
        );
        // The bad-keyword block's unique surface was NOT added.
        assert!(
            ParsedTask::parse_with_dict("brokenverb [[X]]", &dict)
                .verb
                .is_none(),
            "a block with an unknown verb_op keyword must not register its surface"
        );
    }

    #[test]
    fn user_surface_is_lowercased_at_insert() {
        let blocks = vec![verb_dict_block(
            &EntityUri::block_random(),
            "research",
            "ReCeNsIrE",
        )];
        let dict = resolve_verb_dict(&blocks);
        let parsed = ParsedTask::parse_with_dict("recensire [[Report]]", &dict);
        assert_eq!(parsed.verb.map(|v| v.op), Some(VerbOp::Research));
    }

    /// Every combination of the leading markers round-trips through both
    /// prefix parsers. Exhaustive over a small grammar instead of random: the
    /// crate has no proptest dependency. `@agent:` is left out because
    /// `parse_content_prefixes` does not detect it.
    #[test]
    fn leading_markers_round_trip_through_both_prefix_parsers() {
        let labels = [
            "clarify scope",
            "Überlegen was ich [[Kat]] schenke",
            "fix [[Doc][d]] now",
            "@[[Kat]] mention only",
        ];
        for seq in [false, true] {
            for person in [None, Some("Kat"), Some("Al\"ice Bob")] {
                for question in [false, true] {
                    for sep in ["", " "] {
                        for label in labels {
                            if question && label.starts_with('@') {
                                continue;
                            }
                            let mut raw = String::new();
                            if seq {
                                raw.push_str(&format!(">{sep}"));
                            }
                            if let Some(p) = person {
                                raw.push_str(&format!("@[[{p}]]:{sep}"));
                            }
                            if question {
                                raw.push_str(&format!("?{sep}"));
                            }
                            raw.push_str(label);
                            let executor =
                                person.map_or(Executor::SelfExec, |p| Executor::Delegated {
                                    person: p.to_string(),
                                });
                            let want = (seq, executor, question, label.to_string());

                            let parsed = ParsedTask::parse(&raw);
                            let got = (
                                parsed.has_sequential_dep,
                                parsed.executor,
                                parsed.is_question,
                                parsed.label,
                            );
                            assert_eq!(got, want, "ParsedTask on {raw:?}");

                            let (content, s, e, q) = parse_content_prefixes(&raw);
                            assert_eq!((s, e, q, content), want, "prefixes on {raw:?}");
                        }
                    }
                }
            }
        }
    }

    /// Verb-dictionary blocks arrive in the `rank_tasks` slice but are not
    /// tasks.
    #[test]
    fn verb_dict_block_is_not_ranked_as_task() {
        let task_id = EntityUri::block_random();
        let task = task_block(&task_id, "a real task", "TODO");
        let dict = verb_dict_block(&EntityUri::block_random(), "research", "recensire");

        let result = rank_tasks(&[task, dict]).expect("rank_tasks must succeed");

        assert_eq!(
            result.ranked.len(),
            1,
            "only the task_state block is ranked; the verb-dict block is excluded"
        );
        assert_eq!(result.ranked[0].block_id, task_id.to_string());
    }

    #[test]
    fn open_question_is_not_ranked_and_still_blocks_its_dependents() {
        let question_id = EntityUri::block_random();
        let dependent_id = EntityUri::block_random();
        let mut dependent = task_block(&dependent_id, "migrate the store", "TODO");
        dependent.requires = vec![question_id.clone()];

        let open = task_block(&question_id, "pick a storage engine", "?");
        let result = rank_tasks(&[open, dependent.clone()]).expect("rank_tasks must succeed");
        assert!(
            result.ranked.is_empty(),
            "an open `?` block is not work, and its dependent waits for the answer; ranked: {:?}",
            result.ranked
        );

        let answered = task_block(&question_id, "pick a storage engine", "DONE");
        let result = rank_tasks(&[answered, dependent]).expect("rank_tasks must succeed");
        let ranked: Vec<&String> = result.ranked.iter().map(|r| &r.block_id).collect();
        assert_eq!(ranked, vec![&dependent_id.to_string()]);
    }
}
