use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;

use serde::Deserialize;
use serde::Serialize;

use crate::Value;
use crate::arcs::TransitionArcs;
use crate::marking::MarkingDelta;
use crate::pattern::OpGuard;
use crate::predicate::Predicate;
use crate::types::EntityName;

/// Specification for a named view in multi-view rendering.
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewSpec {
    /// Filter predicate to select rows for this view (evaluated client-side)
    pub filter: Option<Predicate>,
    /// The collection render expression (list, tree, table, etc.)
    pub structure: RenderExpr,
}

/// A render variant candidate — one way to render an entity, with a condition
/// that the frontend evaluates to pick the active variant.
///
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderVariant {
    pub name: String,
    pub render: RenderExpr,
    pub operations: Vec<OperationDescriptor>,
    /// Frontend-evaluated condition (UI state: focus, view mode, etc.)
    pub condition: Predicate,
}

/// One per-row override rule on a builder (today: `tree`).
///
/// Schema in DSL:
/// ```text
/// rules: [#{
///   when: #{eq: #{field: "level", value: 0}},
///   override: #{role: "page_title", show_bullet: false}
/// }]
/// ```
///
/// All rules whose `when` matches a row contribute their `overrides` map.
/// Later rules' keys override earlier rules' keys per key (all-matches-merge).
/// Builders consume the merged map for both render-context flags (e.g. `role`
/// is read by `pick_active_variant`) and chrome props (`show_bullet`,
/// `show_chevron` on tree_item).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleSpec {
    pub when: Predicate,
    /// `override` is a Rust keyword; field renamed to `overrides`. Serde keeps
    /// the user-facing DSL field name `override` via `rename`.
    #[serde(rename = "override")]
    pub overrides: std::collections::HashMap<String, Value>,
}

/// Per-row UI template for heterogeneous data rendering.
///
/// When a PRQL query uses `derive { ui = (render ...) }` after a
/// `from <table>`, the compiler extracts the render expression and assigns it
/// an index. The SQL output will have `<index> as ui` for that table's rows.
/// At render time, Flutter looks up `row['ui']` to find the right template.
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RowTemplate {
    /// Index used in the `ui` column to identify this template
    pub index: usize,
    /// Source entity name (e.g., "todoist_task", "todoist_project")
    /// Used for wiring operations to the correct entity
    pub entity_name: EntityName,
    /// Short name for entity-typed params (e.g., "task", "project")
    /// Used for generating drop target params like "task_id", "project_id"
    pub entity_short_name: String,
    /// The render expression for this entity
    pub expr: RenderExpr,
}

/// Resolved per-row profile from EntityProfile system.
///
/// Unlike RowTemplate (which is compile-time from PRQL UNION queries),
/// RenderProfile is resolved at runtime based on row data and Rhai conditions.
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderProfile {
    /// Profile name (first variant name for backward compat)
    pub name: String,
    /// The render expression (first variant render for backward compat)
    pub render: RenderExpr,
    /// Operations available for rows matching this profile
    pub operations: Vec<OperationDescriptor>,
    /// All matching variants (frontend picks based on local UI state)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<RenderVariant>,
}

// ALLOW(compatibility): RowProfile is a deprecated alias still used by
// serialized fixtures
/// Deprecated alias retained for serialized fixtures.
pub type RowProfile = RenderProfile;

/// Modifier keys held during a mouse click.
///
/// Carried inside `Trigger::Click` so the same widget can route different
/// modifier combinations to different operations (e.g. plain click =
/// `navigation.focus`, shift+click = `navigation.focus_pin`). Adding a new
/// modifier just sets another field — no new `Trigger` variant required.
///
/// `ClickModifiers::none()` denotes a primary click; the named constructors
/// (`shift()`, `alt()`, `cmd()`, `ctrl()`) cover the single-modifier cases
/// that have actually shipped. For combined modifiers, construct directly
/// (e.g. `ClickModifiers { shift: true, alt: true, ..Default::default() }`).
///
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ClickModifiers {
    pub shift: bool,
    pub alt: bool,
    pub cmd: bool,
    pub ctrl: bool,
}

impl ClickModifiers {
    pub const fn none() -> Self {
        Self {
            shift: false,
            alt: false,
            cmd: false,
            ctrl: false,
        }
    }

    pub const fn shift() -> Self {
        Self {
            shift: true,
            alt: false,
            cmd: false,
            ctrl: false,
        }
    }

    pub const fn alt() -> Self {
        Self {
            shift: false,
            alt: true,
            cmd: false,
            ctrl: false,
        }
    }

    pub const fn cmd() -> Self {
        Self {
            shift: false,
            alt: false,
            cmd: true,
            ctrl: false,
        }
    }

    pub const fn ctrl() -> Self {
        Self {
            shift: false,
            alt: false,
            cmd: false,
            ctrl: true,
        }
    }

    pub const fn is_none(&self) -> bool {
        !self.shift && !self.alt && !self.cmd && !self.ctrl
    }
}

/// Input that invokes an operation when bound to a widget.
///
/// `OperationWiring` carries one of these on its descriptor; the input
/// pipeline matches incoming events against the trigger to pick which op to
/// dispatch. `None` means the op is dispatched programmatically only (no
/// widget binding).
///
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Trigger {
    /// A keyboard chord (e.g. Cmd+Enter).
    KeyChord { chord: crate::input_types::KeyChord },
    /// A mouse click with the given modifier keys held. `modifiers ==
    /// ClickModifiers::none()` is a primary click; non-empty modifiers (e.g.
    /// `ClickModifiers::shift()` for "open in side panel" / "pin" gestures)
    /// route to a different op. Frontends `stop_propagation` on any
    /// modifier-click path so the row-level click handler doesn't also fire.
    Click { modifiers: ClickModifiers },
}

/// Where an operation surfaces in the UI — declared AT the descriptor so a new
/// op cannot ship without deciding its discoverability. This is the
/// parse-don't-validate replacement for the implicit "any op in the profile is
/// a menu candidate" rule: the correspondence test asserts the rendered slash
/// menu == exactly the `Listed` ops resolvable in context, so a regression like
/// "the menu silently collapsed to one entry" (GPUI dogfood 2026-07-20, bug b)
/// fails a compile-checked oracle instead of shipping.
///
/// `OperationDescriptor` deliberately has NO `Default`, so every construction
/// site MUST classify explicitly — a forgotten classification is a compile
/// error, not a silent default.
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MenuExposure {
    /// Appears in the slash command menu whenever its params resolve from the
    /// editor context (indent, outdent, move_up, move_down, delete, convert…).
    ///
    /// Carries a `SurfaceSet` so ONE exposure axis drives both the slash menu
    /// and the (future) mobile action bar — single source of truth, no parallel
    /// enum. Today every `Listed` op is `slash_menu: true, action_bar: false`,
    /// preserving exact current behaviour (slash-only, invisible to the
    /// not-yet-existent action bar).
    Listed { surfaces: SurfaceSet },
    /// Not a bare menu op — surfaced only through a dedicated picker whose
    /// entries are data-driven (e.g. per-template rows for
    /// `instantiate_template`).
    PickerBacked { picker: PickerKind },
    /// Deliberately absent from the slash menu: reachable via another surface
    /// only (keyboard/pointer gesture, navigation, sync, or an internal
    /// read-only planner step).
    NotListed { surface: NonMenuSurface },
}

/// Which UI surfaces a `Listed` op is reachable from. One exposure axis drives
/// both the slash menu and the (future) mobile action bar, so an op's
/// discoverability lives in a single place instead of two parallel enums.
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceSet {
    /// Surfaces in the slash command menu.
    pub slash_menu: bool,
    /// Surfaces in the mobile action bar (not yet rendered).
    pub action_bar: bool,
}

/// How narrowly an operation targets — the sort key for the future action bar.
///
/// Derive order is narrowness order: `Block < Page < Global`. `Block`-acting
/// ops (cycle-state, indent/outdent, move, delete, embed, convert-to-page) act
/// on a single block; `Page`-level ops (share, rename-page, page settings) act
/// on a page; app/global ops act on the whole app.
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetScope {
    Block,
    Page,
    Global,
}

/// A dedicated picker that surfaces an op outside the flat command list.
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PickerKind {
    /// The template-instantiation picker (per-template `Template: <name>`
    /// rows).
    Template,
}

/// The non-menu surface an op is reachable from when it is `NotListed`.
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NonMenuSurface {
    /// Keyboard chord / typed-text editing gesture (split_block, type_chars…).
    KeyboardGesture,
    /// Pointer gesture (drag/drop, click-to-focus, expand/collapse toggle).
    PointerGesture,
    /// Navigation / view switching.
    Navigation,
    /// External sync, data ingest, or system/harness op.
    External,
    /// A read-only planner or internal compound step — not a user-facing op
    /// (e.g. `block_to_page_plan`, the read half of `convert_block_to_page`).
    Internal,
    /// A provider CRUD op not surfaced in the block slash menu — the default
    /// for macro-generated provider ops (todoist, etc.) that do not opt in via
    /// `#[menu_exposure(...)]`. Fail-closed: invisible until deliberately
    /// Listed.
    ProviderDefault,
    /// A test-only synthetic descriptor.
    Test,
}

/// How a structural operation interacts with sharing/audience boundaries
/// (ADR 0028). Declared AT the descriptor — a sibling to [`MenuExposure`] — so
/// a new structural op cannot ship without deciding whether it can cross a
/// container boundary, widen an audience, mutate the sharing policy overlay, or
/// change a block's identity binding.
///
/// Parse-don't-validate: the boundary machinery (H2 crossing log, D1 confirm,
/// H3 directional alignment) reads this typed classification instead of
/// re-deriving per-op behaviour from op-name matches scattered across call
/// sites.
///
/// There is deliberately **no `Default`**. The `#[operations_trait]` macro
/// emits [`BoundaryBehavior::Unclassified`] when `#[boundary_behavior(...)]` is
/// absent; the exhaustiveness correspondence-lock
/// (`crates/holon-app/tests/boundary_behavior_correspondence.rs`) then
/// guarantees no *structural* op ships with it. `Unclassified`'s RUNTIME
/// meaning is fail-closed: the op works in purely private contexts, but the
/// moment it would touch a shared container or generate a crossing it is
/// REJECTED loudly with the op name in the message (silently defaulting to
/// `PrivateOnly` would be fail-open in disguise — a genuinely-crossing op
/// mishandled as non-crossing). flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BoundaryBehavior {
    /// Never crosses a container/audience boundary — a within-container content
    /// or structural mutation (set_field, create, delete, cycle_task_state, tag
    /// edits, sibling reorder).
    PrivateOnly,
    /// A reparent that can move a block across container boundaries — modelled
    /// as a delete-in-source + create-in-target pair that enters the H2
    /// crossing log. `widens_audience` is the conservative static upper
    /// bound: `true` marks the op as *potentially* broadening the audience
    /// so the D1 explicit-confirm path gates it. Marking a widening op
    /// `false` would be the leak (H3 — never over-approximate the
    /// audience).
    Crossing { widens_audience: bool },
    /// Forbidden at a page boundary (ADR 0028 D1): e.g. outdenting a page-child
    /// past its owning page. Rejected loudly at the boundary rather than
    /// silently re-homed into a different audience.
    ForbiddenAtPageBoundary,
    /// Mutates the sharing policy overlay itself (grant / revoke / lease).
    /// Enters the H2 log alongside crossings under one arbitration rule
    /// (review A1).
    PolicyEdit,
    /// Changes a block's identity binding (rename / alias / merge). Review
    /// C3/H6: identity ops can silently move content between audiences via
    /// selector rebinding, so they are classified and tracked, not treated as
    /// inert content edits.
    IdentityOp,
    /// Fail-closed default, emitted by the macro when
    /// `#[boundary_behavior(...)]` is absent. Runtime meaning: any boundary
    /// interaction is REJECTED loudly (op name in the message). The
    /// exhaustiveness lock guarantees no structural op ships with this — it
    /// is the backstop for ops added outside the lock's set.
    Unclassified,
}

/// Complete metadata for an operation
///
/// Generated by `#[operations_trait]` macro.
/// flutter_rust_bridge:non_opaque
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
/// @c4 code
pub struct OperationDescriptor {
    // Entity and table identification
    pub entity_name: EntityName, // "todoist_task", "block"
    /// Short name for entity-typed params (e.g., "task" for task_id, "project"
    /// for project_id)
    pub entity_short_name: String,
    pub id_column: String, // "id"

    // Operation metadata
    pub name: String,         // "set_state", "indent", "create"
    pub display_name: String, // "Mark as complete", "Indent"
    pub description: String,  // Human-readable description for UI
    pub required_params: Vec<OperationParam>,
    /// Params the op reads when the caller supplies them. Declared like
    /// [`Self::required_params`], so the operation boundary and admission
    /// parse an optional entity reference exactly as a required one.
    /// Hand-written descriptors list only the entity references;
    /// macro-generated ones list every `Option` param.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional_params: Vec<OperationParam>,
    /// Fields that this operation affects (for pie menu auto-attachment)
    pub affected_fields: Vec<String>, // ["is_collapsed"], ["parent_id", "depth", "sort_key"], etc.

    /// Where this op surfaces in the UI. Non-defaultable (no `Default` on the
    /// struct) so every construction site classifies explicitly — the
    /// registry↔menu correspondence oracle reads this instead of assuming
    /// "every profile op is a menu candidate".
    pub menu_exposure: MenuExposure,

    /// How this op interacts with sharing/audience boundaries (ADR 0028).
    /// Non-defaultable (no `Default` on the struct) so every construction site
    /// classifies explicitly — the boundary correspondence-lock reads this.
    /// Absent `#[boundary_behavior(...)]` on a macro op yields the fail-closed
    /// `Unclassified`, which the exhaustiveness test rejects for structural
    /// ops.
    pub boundary_behavior: BoundaryBehavior,

    /// How narrowly this op targets (block / page / global). Non-defaultable
    /// (no `Default` on the struct) so every construction site classifies
    /// explicitly — a forgotten scope is a compile error, not a silent default.
    /// The future action bar sorts its ops by this narrowness key.
    pub target_scope: TargetScope,

    /// Input that invokes this operation when bound to a widget.
    ///
    /// `KeyChord` is populated at ViewModel construction time from the
    /// reactive keybinding registry. `Click` is set explicitly by widgets
    /// that bind a click action via the render DSL (e.g. `selectable`'s
    /// `action:` arg). `None` means the op is dispatched programmatically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<Trigger>,

    /// Pre-resolved param values bound from DSL args at interpret time.
    ///
    /// Example: a selectable's
    /// `action: navigation_focus(#{region: "main", block_id: col("id")})`
    /// resolves the arg expressions against the row's data and stores the
    /// concrete `Value`s here. Merged into the runtime intent at dispatch
    /// time alongside the entity id and any auto-derived params.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub bound_params: HashMap<String, Value>,

    /// The op's declared precondition (ADR 0031). Non-defaultable: an op that
    /// declares nothing carries [`OpGuard::None`], which is a stated fact, not
    /// an absence.
    ///
    /// Ordinary serializable data — the ADR's HARD dual-consumer requirement
    /// ("loadable by BOTH the in-memory engine and the real dispatcher"), which
    /// a closure could never satisfy. The certificate is
    /// `crates/holon-api/tests/descriptor_guard_roundtrip.rs`.
    pub guard: OpGuard,

    /// What this op READS and what it EMITS (ADR 0031 Increment 2).
    /// Non-defaultable: an op that declares nothing carries
    /// [`TransitionArcs::Undeclared`], whose runtime meaning is "not
    /// simulatable — refuse", never "writes nothing".
    ///
    /// Ordinary serializable data for the same dual-consumer reason as
    /// [`OperationDescriptor::guard`]. The certificate is
    /// `crates/holon-api/tests/descriptor_arcs_roundtrip.rs`.
    pub arcs: TransitionArcs,

    /// What this op does to each aspect's tokens, per entity kind
    /// (ADR 0032 §4). Non-defaultable: an op that declares nothing carries
    /// [`MarkingDelta::Undeclared`], whose runtime meaning is "cannot say",
    /// never "changes nothing".
    ///
    /// Ordinary serializable data for the same dual-consumer reason as
    /// [`OperationDescriptor::arcs`]. The certificate is
    /// `crates/holon-api/tests/descriptor_marking_delta_roundtrip.rs`; the
    /// truthfulness oracle is `marking_delta_oracle` in
    /// `crates/holon-core/src/block_operations_tests.rs`.
    pub marking_delta: MarkingDelta,
}

// NOTE: `OperationDescriptor` intentionally has NO `Default`. `menu_exposure`
// is non-defaultable — every construction site must classify its UI surface, so
// a forgotten classification is a compile error rather than an op that silently
// vanishes from (or leaks into) the slash menu.

impl OperationDescriptor {
    /// Replace the value of every [`OperationParam::secret`] parameter present
    /// in `params` with [`crate::REDACTED`].
    pub fn redact_secrets(&self, params: &mut HashMap<String, Value>) {
        let secret = self.required_params.iter().chain(&self.optional_params);
        for param in secret.filter(|p| p.secret) {
            if let Some(value) = params.get_mut(&param.name) {
                *value = Value::String(crate::REDACTED.to_string());
            }
        }
    }

    pub fn has_secret_params(&self) -> bool {
        self.required_params
            .iter()
            .chain(&self.optional_params)
            .any(|p| p.secret)
    }

    /// Convert to an OperationWiring with default widget type.
    pub fn to_default_wiring(self) -> OperationWiring {
        OperationWiring {
            modified_param: String::new(),
            descriptor: self,
        }
    }

    /// Returns the bound key chord, if this op is invoked by one.
    pub fn key_chord(&self) -> Option<&crate::input_types::KeyChord> {
        match &self.trigger {
            Some(Trigger::KeyChord { chord }) => Some(chord),
            _ => None,
        }
    }

    /// Returns the click modifiers if this op is click-triggered, else `None`.
    /// Mirrors `key_chord()` for the keyboard case. Use this when matching a
    /// runtime modifier set against bound operations.
    pub fn click_modifiers(&self) -> Option<ClickModifiers> {
        match &self.trigger {
            Some(Trigger::Click { modifiers }) => Some(*modifiers),
            _ => None,
        }
    }

    /// Returns true if this op is invoked by a primary click (no modifiers).
    pub fn is_click_triggered(&self) -> bool {
        self.click_modifiers().is_some_and(|m| m.is_none())
    }

    /// Returns true if this op is invoked by shift+click on the bound widget.
    pub fn is_shift_click_triggered(&self) -> bool {
        self.click_modifiers() == Some(ClickModifiers::shift())
    }
}

/// An executable operation with all parameters
///
/// Operations can be executed through the OperationProvider trait,
/// and each operation can return its inverse operation for undo support.
/// flutter_rust_bridge:non_opaque
#[derive(Clone, Debug, Serialize, Deserialize)]
/// @c4 code
/// @c4 uses OperationDescriptor "describes the op" "call"
pub struct Operation {
    /// Entity name (e.g., "todoist_task", "block")
    pub entity_name: EntityName,
    /// Operation name (e.g., "move_block", "set_state")
    pub op_name: String,
    /// Human-readable display name for UI (e.g., "Move block", "Complete task")
    pub display_name: String,
    /// Operation parameters as key-value pairs
    pub params: HashMap<String, Value>,
}

impl Operation {
    /// Create a new operation
    pub fn new(
        entity_name: impl Into<EntityName>,
        op_name: impl Into<String>,
        display_name: impl Into<String>,
        params: HashMap<String, Value>,
    ) -> Self {
        Self {
            entity_name: entity_name.into(),
            op_name: op_name.into(),
            display_name: display_name.into(),
            params,
        }
    }

    /// Create an operation from a hashmap (convenience method)
    pub fn from_params(
        entity_name: impl Into<EntityName>,
        op_name: impl Into<String>,
        display_name: impl Into<String>,
        params: impl IntoIterator<Item = (String, Value)>,
    ) -> Self {
        Self {
            entity_name: entity_name.into(),
            op_name: op_name.into(),
            display_name: display_name.into(),
            params: params.into_iter().collect(),
        }
    }

    /// Set the entity name (useful when entity_name is not known at
    /// construction time)
    pub fn with_entity_name(mut self, entity_name: impl Into<EntityName>) -> Self {
        self.entity_name = entity_name.into();
        self
    }
}

/// Type hints for operation parameters
///
/// Encodes whether a parameter is a primitive value or an entity reference.
/// Entity references enable the test infrastructure to track dependencies.
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TypeHint {
    /// Boolean value
    Bool,
    /// String value
    String,
    /// Numeric value (integer)
    Number,
    /// Reference to an entity ID
    ///
    /// Example: `EntityId { entity_name: "project" }` means this parameter
    /// must be the ID of a "project" entity.
    EntityId { entity_name: EntityName },
    /// An entity reference in a position where the ROOT is a legal answer:
    /// `parent_id` on a top-level block, a move destination that is the tree
    /// root. The root is the stored sentinel `EntityUri::no_parent`, never
    /// NULL, so it is a value the boundary must let through — and it is a value
    /// no OTHER reference position may carry, because as the subject of a write
    /// it names no row.
    ///
    /// Stated per parameter rather than inferred from its name: whether the
    /// root is meaningful is a property of the position, and a name like
    /// `parent_id` says where the value goes, not what may be in it.
    EntityIdOrRoot { entity_name: EntityName },
    /// A value whose type is that of the field the `field_param` param names:
    /// `set_field`'s `value` is a reference when it writes a reference field
    /// and text when it writes a text field. `fields` lists every field whose
    /// value is not text.
    FieldValue {
        field_param: String,
        fields: Vec<OperationParam>,
    },
    /// A key in the provider's OWN table rather than a reference to an entity:
    /// the identity registry's canonical row id, a proposal row id. It names a
    /// row, forms no [`EntityUri`](crate::EntityUri), and the operation
    /// boundary passes it through unparsed.
    ///
    /// The distinction is STATED here because a parameter cannot be told apart
    /// from an entity reference by its name — both are spelled `id` /
    /// `<role>_id`, and registration refuses a reference-named parameter that
    /// declares neither this nor [`TypeHint::EntityId`].
    RowKey,
    /// Nested object with sub-fields.
    ///
    /// Produced from JSON Schema `"type": "object"` with `"properties"`.
    /// Flutter UI rendering is a follow-up task; for now this enables schema
    /// introspection.
    Object { fields: Vec<OperationParam> },
    /// Unevaluated expression (lazy computation / template).
    /// Used by widget builders for args that should remain as RenderExpr
    /// rather than being evaluated to a Value (e.g., item_template, sort_key).
    Expr,
    /// Items from per-row expansion.
    /// Indicates this parameter represents a collection of items that
    /// should be lazily expanded from data rows using a template.
    Collection,
    /// A closed set of labelled choices (E2): a Rust enum's variants, a JSON
    /// Schema `enum`, a task's states. The answer is one label; `type_name`
    /// names the set in a refusal.
    Enum {
        type_name: String,
        variants: Vec<String>,
    },
    /// A newtype parsed from text by its registered parser; a refusal names
    /// the type and the input (E4).
    Newtype { type_name: String },
    /// The subject of a token in `place`: a picker over that place (E3).
    PlaceId { place: crate::types::PlaceName },
}

/// A Rust type a user answer is parsed into: it names ITSELF.
///
/// A producer of [`TypeHint::Enum`] or [`TypeHint::Newtype`] reads the name
/// from here instead of guessing it from the parameter it fills, so a refusal
/// says `TaskState`, never `state`.
pub trait InputType {
    /// The name a refusal uses: an enum's own ident, a newtype's parser name.
    const TYPE_NAME: &'static str;
}

/// The [`InputType::TYPE_NAME`] of a slice's element type.
///
/// A `#[enum_from]` resolver learns its variants at runtime and never sees the
/// element type as syntax; handing it the resolved values infers that type.
pub fn input_type_name_of<T: InputType>(_: &[T]) -> &'static str {
    T::TYPE_NAME
}

/// Parameter descriptor for operation metadata
///
/// Describes a required parameter for an operation.
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperationParam {
    pub name: String, // "completed", "new_parent_id"
    pub type_hint: TypeHint,
    pub description: String, // "Whether task is completed"
    pub entry: ParamEntryKind,
    pub role: ParamRole,
    /// Set from the parameter's Rust type ([`crate::Secret`]), never by hand:
    /// the operation log stores [`crate::REDACTED`] in place of its value.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub secret: bool,
}

impl OperationParam {
    /// A parameter of a descriptor built at runtime (a connector tool schema, a
    /// hand-built descriptor), which has no Rust type: the entry kind follows
    /// the parsed hint.
    pub fn from_hint(
        name: impl Into<String>,
        type_hint: TypeHint,
        description: impl Into<String>,
    ) -> Self {
        let name = name.into();
        Self {
            entry: ParamEntryKind::of_hint(&type_hint),
            role: ParamRole::by_name(&name, ParamRole::Ask),
            name,
            type_hint,
            description: description.into(),
            secret: false,
        }
    }

    /// A parameter of a macro-derived descriptor, of Rust type `T`.
    /// `declared` is the reference hint an attribute or the reference name
    /// rule states; a text-typed parameter whose declared hint is a reference
    /// or a row key is entered as that hint says.
    pub fn of_type<T: ParamEntry + ?Sized>(
        name: &str,
        entity_name: &str,
        declared: Option<TypeHint>,
    ) -> Self {
        let entry = match (T::entry(), &declared) {
            (ParamEntryKind::Text, Some(hint)) => ParamEntryKind::of_hint(hint),
            (entry, _) => entry,
        };
        Self {
            name: name.to_string(),
            type_hint: declared.unwrap_or_else(|| T::type_hint(entity_name)),
            description: String::new(),
            entry,
            role: ParamRole::by_name(name, T::role()),
            secret: T::secret(),
        }
    }
}

/// How a person enters a parameter's value (OPERATION_SURFACES.md section 3).
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ParamEntryKind {
    BlockPicker,
    Choice {
        type_name: String,
        variants: Vec<String>,
    },
    Text,
    Number,
    PlacementPicker,
    /// Only the system gives the value; no surface asks for it.
    SystemOnly,
}

impl ParamEntryKind {
    pub fn of_hint(hint: &TypeHint) -> Self {
        match hint {
            TypeHint::Bool => Self::bool_choice(),
            TypeHint::String | TypeHint::Newtype { .. } | TypeHint::FieldValue { .. } => Self::Text,
            TypeHint::Number => Self::Number,
            // A place token is picked from the entities of its place.
            TypeHint::EntityId { .. }
            | TypeHint::EntityIdOrRoot { .. }
            | TypeHint::PlaceId { .. } => Self::BlockPicker,
            TypeHint::Enum {
                type_name,
                variants,
            } => Self::Choice {
                type_name: type_name.clone(),
                variants: variants.clone(),
            },
            TypeHint::RowKey | TypeHint::Object { .. } | TypeHint::Expr | TypeHint::Collection => {
                Self::SystemOnly
            }
        }
    }

    fn bool_choice() -> Self {
        Self::Choice {
            type_name: "bool".to_string(),
            variants: vec!["true".to_string(), "false".to_string()],
        }
    }
}

/// Where a parameter's value comes from (OPERATION_SURFACES.md section 4).
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamRole {
    /// The operation's entity: the focused block, the selected row.
    Subject,
    /// A [`Placement`]'s parent (the required parameter) or anchor (the
    /// optional one), filled from a drop.
    Placement,
    /// Asked for; the context may prefill the ask but never binds it.
    Ask,
}

impl ParamRole {
    /// The subject is the `id` parameter; every other parameter has its
    /// type's role.
    fn by_name(name: &str, of_type: ParamRole) -> Self {
        if name == "id" { Self::Subject } else { of_type }
    }
}

/// Every type an operation parameter may have says how it is entered and where
/// its value comes from. A parameter type without an impl does not compile.
pub trait ParamEntry {
    fn entry() -> ParamEntryKind;
    fn role() -> ParamRole;
    /// The hint of a parameter of this type in a descriptor of `entity_name`.
    fn type_hint(entity_name: &str) -> TypeHint;
    /// Whether a value of this type is a credential the operation log must
    /// not store.
    fn secret() -> bool {
        false
    }
}

/// A parameter type the operation boundary parses from its wire value.
pub trait FromParam: Sized {
    /// The error names the parameter and the refused value.
    fn from_param(name: &str, value: &Value) -> Result<Self, String>;
}

macro_rules! param_entry {
    ($entry:expr, $hint:expr; $($ty:ty),+) => {$(
        impl ParamEntry for $ty {
            fn entry() -> ParamEntryKind { $entry }
            fn role() -> ParamRole { ParamRole::Ask }
            fn type_hint(_: &str) -> TypeHint { $hint }
        }
    )+};
}

param_entry!(ParamEntryKind::Text, TypeHint::String; str, String, Value, chrono::DateTime<chrono::Utc>);
param_entry!(ParamEntryKind::Number, TypeHint::Number; i64);
param_entry!(ParamEntryKind::bool_choice(), TypeHint::Bool; bool);
param_entry!(ParamEntryKind::SystemOnly, TypeHint::String; crate::StorageEntity);

impl ParamEntry for crate::EntityUri {
    fn entry() -> ParamEntryKind {
        ParamEntryKind::BlockPicker
    }
    fn role() -> ParamRole {
        ParamRole::Ask
    }
    fn type_hint(entity_name: &str) -> TypeHint {
        TypeHint::EntityId {
            entity_name: EntityName::new(entity_name),
        }
    }
}

/// Where a moved or created block goes: under `parent`, after `after` (first
/// when `None`). On the wire it is two flat parameters whose names the
/// operation chooses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    pub parent: crate::EntityUri,
    pub after: Option<crate::EntityUri>,
}

impl Placement {
    pub fn new(parent: crate::EntityUri, after: Option<crate::EntityUri>) -> Self {
        Self { parent, after }
    }

    pub fn from_params(
        params: &crate::StorageEntity,
        parent_key: &str,
        after_key: &str,
    ) -> Result<Self, String> {
        let parent = match params.get(parent_key) {
            Some(Value::String(raw)) => crate::EntityUri::try_from_raw_param(parent_key, raw)?,
            Some(other) => {
                return Err(format!(
                    "parameter '{parent_key}': value {other:?} is not an entity reference"
                ));
            }
            None => return Err(format!("missing parameter '{parent_key}'")),
        };
        let after = match params.get(after_key) {
            None | Some(Value::Null) => None,
            Some(Value::String(raw)) => Some(crate::EntityUri::try_from_raw_param(after_key, raw)?),
            Some(other) => {
                return Err(format!(
                    "parameter '{after_key}': value {other:?} is not an entity reference"
                ));
            }
        };
        Ok(Self { parent, after })
    }

    pub fn to_params(&self, parent_key: &str, after_key: &str) -> [(String, Value); 2] {
        [
            (
                parent_key.to_string(),
                Value::String(self.parent.as_str().to_string()),
            ),
            (
                after_key.to_string(),
                self.after
                    .as_ref()
                    .map(|a| Value::String(a.as_str().to_string()))
                    .unwrap_or(Value::Null),
            ),
        ]
    }
}

impl ParamEntry for Placement {
    fn entry() -> ParamEntryKind {
        ParamEntryKind::PlacementPicker
    }
    fn role() -> ParamRole {
        ParamRole::Placement
    }
    fn type_hint(entity_name: &str) -> TypeHint {
        crate::EntityUri::type_hint(entity_name)
    }
}

/// Connects lineage analysis results to operation metadata
///
/// Embedded in FunctionCall nodes in RenderSpec and sent to Flutter frontend.
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperationWiring {
    pub modified_param: String,

    // Complete operation metadata (no duplication!)
    pub descriptor: OperationDescriptor,
}

/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
//#[serde(tag = "type", rename_all = "snake_case")]
pub enum RenderExpr {
    FunctionCall {
        name: String,
        args: Vec<Arg>,
    },
    /// Reference to another block — frontend calls render_entity(block_id) to
    /// get its WidgetSpec
    LiveBlock {
        block_id: String,
    },
    ColumnRef {
        name: String,
    },
    Literal {
        value: Value,
    },
    BinaryOp {
        op: BinaryOperator,
        left: Box<RenderExpr>,
        right: Box<RenderExpr>,
    },
    Not {
        operand: Box<RenderExpr>,
    },
    /// Chooses `then` or `otherwise` for each row; a missing condition
    /// chooses `otherwise`.
    If {
        condition: Box<RenderExpr>,
        then: Box<RenderExpr>,
        otherwise: Box<RenderExpr>,
    },
    Array {
        items: Vec<RenderExpr>,
    },
    Object {
        fields: BTreeMap<String, RenderExpr>,
    },
}

impl RenderExpr {
    /// Serialize back to Rhai DSL syntax.
    ///
    /// Enables round-trip: `RenderExpr → to_rhai() → parse → RenderExpr`.
    /// Used by PBT to generate render source block content from typed
    /// expressions.
    ///
    /// flutter_rust_bridge:ignore
    pub fn to_rhai(&self) -> String {
        match self {
            RenderExpr::FunctionCall { name, args, .. } => {
                let name = crate::render_dsl::rhai_call_name(name);
                if args.is_empty() {
                    format!("{name}()")
                } else {
                    let positional: Vec<&Arg> = args.iter().filter(|a| a.name.is_none()).collect();
                    let named: Vec<&Arg> = args.iter().filter(|a| a.name.is_some()).collect();

                    let mut parts = Vec::new();
                    for a in &positional {
                        parts.push(a.value.to_rhai());
                    }
                    if !named.is_empty() {
                        let named_str = named
                            .iter()
                            .map(|a| {
                                format!(
                                    "{}: {}",
                                    rhai_key(a.name.as_ref().unwrap()),
                                    a.value.to_rhai()
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(", ");
                        parts.push(format!("#{{{named_str}}}"));
                    }
                    format!("{name}({})", parts.join(", "))
                }
            }
            RenderExpr::LiveBlock { block_id } => {
                format!("live_block(\"{}\")", escape_rhai_string(block_id))
            }
            RenderExpr::ColumnRef { name } => format!("col(\"{}\")", escape_rhai_string(name)),
            RenderExpr::Literal { value } => value_to_rhai(value),
            RenderExpr::BinaryOp {
                op: BinaryOperator::Concat,
                left,
                right,
            } => format!("`${{{}}}${{{}}}`", left.to_rhai(), right.to_rhai()),
            RenderExpr::BinaryOp { op, left, right } => {
                format!("({} {} {})", left.to_rhai(), op.to_rhai(), right.to_rhai())
            }
            RenderExpr::Not { operand } => format!("!({})", operand.to_rhai()),
            RenderExpr::If {
                condition,
                then,
                otherwise,
            } => format!(
                "if {} {{ {} }} else {{ {} }}",
                condition.to_rhai(),
                then.to_rhai(),
                otherwise.to_rhai()
            ),
            RenderExpr::Array { items } => {
                let inner = items
                    .iter()
                    .map(|i| i.to_rhai())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("[{inner}]")
            }
            RenderExpr::Object { fields } => {
                let inner = fields
                    .iter()
                    .map(|(k, v)| format!("{}: {}", rhai_key(k), v.to_rhai()))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("#{{{inner}}}")
            }
        }
    }

    /// The direct sub-expressions.
    ///
    /// flutter_rust_bridge:ignore
    pub fn children(&self) -> Vec<&RenderExpr> {
        match self {
            RenderExpr::FunctionCall { args, .. } => args.iter().map(|a| &a.value).collect(),
            RenderExpr::BinaryOp { left, right, .. } => vec![left, right],
            RenderExpr::Not { operand } => vec![operand],
            RenderExpr::If {
                condition,
                then,
                otherwise,
            } => vec![condition, then, otherwise],
            RenderExpr::Array { items } => items.iter().collect(),
            RenderExpr::Object { fields } => fields.values().collect(),
            RenderExpr::LiveBlock { .. }
            | RenderExpr::ColumnRef { .. }
            | RenderExpr::Literal { .. } => Vec::new(),
        }
    }

    /// This expression with `f` applied to each direct sub-expression.
    ///
    /// flutter_rust_bridge:ignore
    pub fn map_children(self, mut f: impl FnMut(RenderExpr) -> RenderExpr) -> RenderExpr {
        let mut boxed = |e: Box<RenderExpr>| Box::new(f(*e));
        match self {
            RenderExpr::FunctionCall { name, args } => RenderExpr::FunctionCall {
                name,
                args: args
                    .into_iter()
                    .map(|a| Arg {
                        name: a.name,
                        value: f(a.value),
                    })
                    .collect(),
            },
            RenderExpr::BinaryOp { op, left, right } => RenderExpr::BinaryOp {
                op,
                left: boxed(left),
                right: boxed(right),
            },
            RenderExpr::Not { operand } => RenderExpr::Not {
                operand: boxed(operand),
            },
            RenderExpr::If {
                condition,
                then,
                otherwise,
            } => RenderExpr::If {
                condition: boxed(condition),
                then: boxed(then),
                otherwise: boxed(otherwise),
            },
            RenderExpr::Array { items } => RenderExpr::Array {
                items: items.into_iter().map(f).collect(),
            },
            RenderExpr::Object { fields } => RenderExpr::Object {
                fields: fields.into_iter().map(|(k, v)| (k, f(v))).collect(),
            },
            leaf @ (RenderExpr::LiveBlock { .. }
            | RenderExpr::ColumnRef { .. }
            | RenderExpr::Literal { .. }) => leaf,
        }
    }

    /// Every leaf this expression reads when it is evaluated, depth-first.
    ///
    /// flutter_rust_bridge:ignore
    pub fn referenced_leaves(&self) -> Vec<Leaf<'_>> {
        let mut out = Vec::new();
        self.collect_leaves(&mut out);
        out
    }

    fn collect_leaves<'a>(&'a self, out: &mut Vec<Leaf<'a>>) {
        if let RenderExpr::ColumnRef { name } = self {
            out.push(Leaf::Column(name));
        }
        for child in self.children() {
            child.collect_leaves(out);
        }
    }

    /// The names of the columns this expression reads.
    ///
    /// Used to determine which data columns a render template makes visible,
    /// so assertions can filter expected data to only comparable columns.
    ///
    /// flutter_rust_bridge:ignore
    pub fn visible_columns(&self) -> Vec<String> {
        self.referenced_leaves()
            .into_iter()
            .map(|leaf| match leaf {
                Leaf::Column(name) => name.to_string(),
            })
            .collect()
    }

    /// Recursively collect every `LiveBlock` target block_id referenced by this
    /// expression. Used by the PBT to determine which panel blocks (and thus
    /// regions) the active root layout actually renders.
    ///
    /// flutter_rust_bridge:ignore
    pub fn live_block_targets(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.collect_live_block_targets(&mut out);
        out
    }

    fn collect_live_block_targets(&self, out: &mut Vec<String>) {
        if let RenderExpr::LiveBlock { block_id } = self {
            out.push(block_id.clone());
        }
        for child in self.children() {
            child.collect_live_block_targets(out);
        }
    }
}

/// A leaf of a [`RenderExpr`] whose value comes from outside the expression.
///
/// flutter_rust_bridge:ignore
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leaf<'a> {
    Column(&'a str),
}

/// A map key as Rhai source: bare when it is a plain identifier and no keyword,
/// a string literal otherwise.
fn rhai_key(key: &str) -> String {
    if rhai::is_valid_function_name(key) {
        key.to_string()
    } else {
        format!("\"{}\"", escape_rhai_string(key))
    }
}

fn escape_rhai_string(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

fn value_to_rhai(value: &Value) -> String {
    match value {
        Value::String(s) => format!("\"{}\"", escape_rhai_string(s)),
        Value::Quantity(cell) => format!("\"{}\"", escape_rhai_string(cell.original())),
        Value::Integer(n) => n.to_string(),
        Value::Float(f) => format!("{f:?}"),
        Value::Boolean(b) => b.to_string(),
        Value::Null => "()".to_string(),
        Value::Array(items) => {
            let inner = items
                .iter()
                .map(value_to_rhai)
                .collect::<Vec<_>>()
                .join(", ");
            format!("[{inner}]")
        }
        Value::Object(map) => {
            let inner = map
                .iter()
                .map(|(k, v)| format!("{k}: {}", value_to_rhai(v)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("#{{{inner}}}")
        }
        Value::DateTime(s) => format!("\"{s}\""),
        Value::Json(s) => format!("\"{s}\""),
        Value::Removed(_) => {
            panic!("value_to_rhai: Value::REMOVED is a write-leg sentinel and has no Rhai literal")
        }
    }
}

impl BinaryOperator {
    pub(crate) fn to_rhai(&self) -> &'static str {
        match self {
            BinaryOperator::Eq => "==",
            BinaryOperator::Neq => "!=",
            BinaryOperator::Gt => ">",
            BinaryOperator::Lt => "<",
            BinaryOperator::Gte => ">=",
            BinaryOperator::Lte => "<=",
            BinaryOperator::Add => "+",
            BinaryOperator::Sub => "-",
            BinaryOperator::Mul => "*",
            BinaryOperator::Div => "/",
            BinaryOperator::Concat => "+",
            BinaryOperator::And => "&&",
            BinaryOperator::Or => "||",
        }
    }
}

/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Arg {
    pub name: Option<String>,
    pub value: RenderExpr,
}

/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BinaryOperator {
    Eq,
    Neq,
    Gt,
    Lt,
    Gte,
    Lte,
    Add,
    Sub,
    Mul,
    Div,
    /// Text concatenation (`+` with a text operand, or a template string).
    Concat,
    And,
    Or,
}

/// A unified object combining row data and template.
///
/// flutter_rust_bridge:non_opaque
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderableItem {
    pub row_data: HashMap<String, Value>,
    pub template: RowTemplate,
}

impl RenderableItem {
    /// flutter_rust_bridge:ignore
    pub fn new(row_data: HashMap<String, Value>, template: RowTemplate) -> Self {
        Self { row_data, template }
    }
}

/// Recursively collect all widget (FunctionCall) names from a RenderExpr.
///
/// Used by ProfileResolver to check whether a frontend supports all widgets
/// referenced by a profile variant's render expression.
pub fn extract_widget_names(expr: &RenderExpr) -> HashSet<String> {
    let mut names = HashSet::new();
    collect_widget_names(expr, &mut names);
    names
}

fn collect_widget_names(expr: &RenderExpr, out: &mut HashSet<String>) {
    if let RenderExpr::FunctionCall { name, .. } = expr {
        out.insert(name.clone());
    }
    for child in expr.children() {
        collect_widget_names(child, out);
    }
}

#[cfg(test)]
mod tests;
