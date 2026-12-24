# Query & Render Pipeline

*Part of [Architecture](../Architecture.md)*



## Query Compilation by Language

```
PRQL string ──→ prqlc compile → SQL (pure data query, no render directives)
GQL string  ──→ gql_parser::parse → AST → gql_transform::transform(&query, &GraphSchema) → SQL → gql_params_to_dollar (`:param` → `$param`)
SQL string  ──→ (used as written)
all three   ──→ apply_sql_transforms → SQL
```

All three paths produce pure SQL. Rendering is **decoupled** from query compilation — it is handled by the EntityProfile system at runtime (see [EntityProfile System](#entityprofile-system-render-architecture)).

### Graph Schema

GQL queries operate on the ORDINARY typed tables and their foreign-key
relations — there is no separate graph store. The mechanism is the
`GraphSchema` passed to `gql_transform::transform` (cached in
`BackendEngine::graph_schema_cache`): each type in the registry that declares a
`graph_label` contributes a `MappedNodeResolver` over its own table, and each
field carrying an `edge_name` + `reference_target` contributes a
`ForeignKeyEdgeResolver` (`crates/holon-turso/src/graph_schema.rs`). Schema
modules contribute further nodes and edges, and an edge field with a junction
table gives a `JoinTableEdgeResolver`. After
transform, `gql_params_to_dollar` normalizes GQL `:param` placeholders to
`$param` — anyone debugging GQL parameters will hit this.

### EntityProfile System (Render Architecture)

Render specifications are resolved **at runtime per-row** via the EntityProfile system.

**Location**: data model + `ProfileResolving` trait in
`crates/holon-api/src/entity_profile.rs` (storage de-leak Stage 10);
`ProfileResolver` and profile parsing live in the `holon-profiles` crate
(`crates/holon-profiles/src/lib.rs`, re-exported as `holon::entity_profile`).

#### Overview

```
PRQL / GQL / SQL → SQL → Turso → Vec<DataRow>
                                       ↓
                       EntityProfile.resolve(row, context)
                                       ↓
                       RowProfile { render, operations } per row
                                       ↓
                   ReactiveViewModel tree (holon-frontend)
                                       ↓
                         Frontend-specific View layer
```

**Render source blocks** use Rhai syntax in org blocks with `source_language: render`:
```org
#+BEGIN_SRC render :id my-block::render::0
list(#{item_template: render_entity()})
#+END_SRC
```

#### Widget registry seam

Adding a new widget (kanban, calendar, parametric-style, …) does **not** touch the `RenderExpr` enum or the Rhai parser. The seam:

1. **Parse-time** (`crates/holon-api/src/render_dsl.rs`): the source is compiled by Rhai but never evaluated. `RenderAst` maps the syntax tree onto `RenderExpr`: any `name(...)` call is a `FunctionCall`, `col("x")` a `ColumnRef`, and operators (`+ - * / == != < <= > >= && || !`), `${..}` templates and `if`/`else` become `BinaryOp` / `Not` / `If` nodes that the frontend evaluates per row (`render_eval::eval_to_interp`, with the typed computations' semantics: a missing operand gives a missing result, a wrongly typed one is an error). The grammar is closed: a form with no node (variables, method calls, indexing, `??`, `let`, loops, `%`, ...) is refused at load with its name and position; the profile loader adds the profile and variant name. An operator or `if` over literals only is folded at load.
2. **Interpret-time** (`crates/holon-frontend/src/shadow_builders/`): the auto-generated `builder_registry!` macro picks up any new builder file and exposes it via `builder_names()`. The widget name resolves to the new builder at render time.

A new widget therefore starts as one new file under `shadow_builders/`. Each frontend that draws it needs its own builder (GPUI shows `[unsupported: <name>]` without one), and the serialized `ViewModel` snapshot needs a `ViewKind` variant: a widget without one becomes `ViewKind::Empty`. See `docs/Plans/0006-pre-velocity-refactors.md` Phase 2.

**CDC stream forwarding** (`ui_watcher.rs`):
`watch_ui(block_id)` returns a `WatchHandle` carrying a `Stream<UiEvent>`. `merge_triggers` merges the inputs of `render_entity` — structural CDC, focus-root membership, the block's advice-rule error, the layout seed (root layout only), `SetVariant` commands, and profile cache changes — into a single `RenderTrigger` stream. This drives a `switch_map` that replaces the previous data forwarder with a new one on each trigger. Each CDC Created/Updated event is enriched with the profile's computed fields before forwarding.

**Computed fields** are evaluated per row inside those data forwarders (`ui_watcher.rs`: `enrich_batch` / `enrich_row`, via `ProfileResolving::resolve_computed_only`). **Profile resolution** happens per row in the frontend, when the interpreter binds a row to its template (`row_pipeline.rs`) or builds `render_entity` (`FrontendSession::resolve_row_profile` → `resolve_with_variants`):
```
For each row:
  - Look up EntityProfile by row's entity scheme in the `id` column
  - Evaluate the data part of the variant conditions against row data
  - Return the RenderProfile (render expr + operations + matching variants)
```

**Reactive layer** (`holon-frontend`):
Query results flow into `ReactiveView` (a self-managing reactive collection backed by futures-signals `MutableVec`). Each row is wrapped in a `ReactiveViewModel` — a persistent node that owns its `RenderExpr` as a `Mutable<_>` and its `DataRow` as a `ReadOnlyMutable<_>` (sole writer: `ReactiveRowSet::apply_change`). When a row changes, the collection's driver interprets that row again and replaces its node, because a new value can select another variant (a sorted or grouped list interprets all its rows again); leaves such as `state_toggle` and `editable_text` also subscribe to the row and update their `props` in place. `ReactiveRowSet::apply_change` (`holon-frontend/src/reactive.rs`) converts `Change<EnrichedRow>` into the keyed collection.

#### Core Types

<a id="resolved-operations"></a>
A stored profile holds no operations. Operations are injected at resolve time from the entity's registered operations and appear only on the resolved `RenderProfile`.

```rust
// Location: crates/holon-api/src/entity_profile.rs (abbreviated)
pub struct EntityProfile {
    pub entity_name: EntityName,            // "block", "todoist-task"
    /// All variants, INCLUDING the conditionless "default". Sorted by
    /// priority descending at parse time — highest priority checked first.
    pub variants: Vec<StoredVariant>,
    /// Pre-compiled computed fields, topologically sorted.
    pub computed_fields: Vec<CompiledComputedField>,  // name, CompiledExpr, Computation
    /// Editable placeholder appended to collections of this entity type.
    pub virtual_child: Option<VirtualChildConfig>,
}

pub struct StoredVariant {                  // alias: RowVariant
    pub name: String,
    pub priority: i32,                      // Higher = checked first (seeded defaults: -1)
    pub condition_source: String,           // Full Rhai condition (empty = always matches)
    pub data_condition: Option<String>,     // Data-only part (Rhai, backend-evaluated)
    pub ui_condition: Predicate,            // UI-state part (frontend-evaluated, no round-trip)
    pub profile: Arc<StoredProfile>,
}

pub struct StoredProfile {                  // stored spec: render only, no operations
    pub name: String,
    pub render: RenderExpr,                 // e.g. tree(...), list(...), row(...)
}

// Location: crates/holon-api/src/render_types.rs — the RESOLVED output.
// Operations are injected at resolve time from the entity's registered
// operations, never stored in profile YAML.
pub struct RenderProfile {                  // deprecated alias: RowProfile
    pub name: String,
    pub render: RenderExpr,
    pub operations: Vec<OperationDescriptor>,
    pub variants: Vec<RenderVariant>,       // all matching candidates (multi-variant mode)
}
```

**Resolution algorithm**: conditions are split at parse time into a *data*
part (Rhai, evaluated against row + computed fields) and a *UI* part
(`Predicate` over `is_focused`/`view_mode`/viewport variables, evaluated
frontend-side with no backend round-trip).

1. Look the entity's profile up in the `ProfileCache` by URI scheme; if none
   is registered, return a default `RenderProfile` with an empty render
   expression and the entity's registered operations. A row without an entity
   `id` gets a plain value-row profile
2. Single-variant path (`EntityProfile::resolve`): walk variants in priority
   order (descending); first variant whose full `condition_source` is empty
   or Rhai-evaluates to `true` wins
3. Multi-variant path (`resolve_candidates`, used by
   `ProfileResolving::resolve_with_variants`): collect ALL variants whose
   `data_condition` matches; each carries its `ui_condition` so the frontend
   picks the active one from local UI state and can switch instantly
4. Computed fields are evaluated once per resolution, in topological order,
   with `properties` flattened into the Rhai scope
5. When no variant matches, the row gets the same default empty `RenderProfile`
   as in step 1, with its computed values. A profile with only conditional
   variants is refused at load, unless the registered type has an unconditional
   one. So this happens for a profile without variants, and when the frontend
   does not have the widgets of the unconditional variant (logged at WARN)

Computed fields that read each other in a circle have no order: the profile or
type is refused, and the message names the circle.

#### ProfileResolving Trait

```rust
// Location: crates/holon-api/src/entity_profile.rs (abbreviated)
pub trait ProfileResolving: Send + Sync {
    fn resolve(&self, row: &HashMap<String, Value>) -> Arc<RenderProfile>;
    fn resolve_with_computed(&self, row) -> (Arc<RenderProfile>, HashMap<String, Value>);
    fn resolve_batch(&self, rows: &[HashMap<String, Value>]) -> Vec<Arc<RenderProfile>>;
    // Defaulted methods:
    fn resolve_with_variants(&self, row) -> (Arc<RenderProfile>, HashMap<String, Value>);
    fn virtual_child_config(&self, entity_name: &str) -> Option<VirtualChildConfig>;
    fn operations_for(&self, entity_name: &str) -> Vec<OperationDescriptor>;
    fn resolve_collection_variants(&self) -> Vec<RenderVariant>;  // tree/table/board view modes
    fn profile_signal(&self) -> Mutable<Arc<ProfileCache>>;       // push-based change signal
}
```

`ProfileResolver` (`crates/holon-profiles/src/lib.rs`, re-exported as `holon::entity_profile`) loads profiles from
org blocks with the `entity_profile_for` property, layered over type-defined
profiles from the `TypeRegistry`. Profiles are backed by CDC-driven
`LiveData<EntityProfile>` — edits to profile blocks rebuild the cache in a
background task and swap a fresh `Arc<ProfileCache>` into `profile_signal()`,
so consumers `.signal_cloned()` it and react immediately (no polling).

#### MVVM Pattern: ReactiveViewModel Tree

The render pipeline follows Model-View-ViewModel (MVVM). The three layers are:

| Layer | Holon Component | Responsibility |
|-------|-----------------|----------------|
| **Model** | Loro (authority for blocks) + Turso (projection / matview / CDC) | Domain data, persistence, CDC streams; cells (`Cell<T>`) are the in-memory reactive read primitive |
| **ViewModel** | `ReactiveViewModel` tree (`holon-frontend`) | Platform-agnostic reactive presentation tree — persistent nodes that self-update via futures-signals; per-instance widget state lives here |
| **View** | GPUI elements, blit widgets, Dioxus components, TUI cells | Platform-specific UI — mechanical mapping from `ReactiveViewModel` to native widgets |

`ReactiveViewModel` (`crates/holon-frontend/src/reactive_view_model.rs`) is the boundary between shared render logic and platform-specific frontends. It holds **per-instance widget state** as `Mutable<T>` fields (the FU-1 pattern); **entity field state** does not belong to the VM: a node reads it from its row `data`, and a TUI or blit editor resolves its text through a cell by `(uri, field)`:

```rust
// abbreviated
pub struct ReactiveViewModel {
    pub expr: Mutable<RenderExpr>,           // Render expression this node was built from
    pub data: ReadOnlyMutable<Arc<DataRow>>, // The data row this node is interpreting (from `ReactiveRowSet`)
    pub children: Vec<Arc<ReactiveViewModel>>,  // Static layout children
    pub collection: Option<Arc<ReactiveView>>,  // Reactive collection (MutableVec)
    pub slot: Option<ReactiveSlot>,          // Deferred content (live_block, live_query)
    pub lazy_slot: Option<LazyReactiveSlot>, // Gated lazy content (expand_toggle), interpreted on first open
    pub expanded: Option<Mutable<bool>>,     // Per-instance expand/collapse state (NOT a cell — see UI.md FU-1)
    pub operations: Vec<OperationWiring>,
    pub triggers: Vec<InputTrigger>,
    pub layout_hint: LayoutHint,
    pub props: Mutable<HashMap<String, Value>>, // Typed props extracted during interpretation
    pub render_ctx: Option<RenderContext>,   // Captured context for deferred re-interpretation
    pub interpret_fn: Option<InterpretFn>,   // Self-interpretation closure (stored; no caller today)
    pub subscriptions: Vec<DropTask>,        // Node-owned tasks, aborted on drop
}
```

`data` is `ReadOnlyMutable` by design: the only writable handle to a row lives inside `ReactiveRowSet` and `apply_change` is the sole writer, so a leaf `.set()`-ing row data is a compile error — the type-system enforcement of the one-writer rule (FU-1 lineage).

One of the extra fields matters for anyone writing shadow builders: `subscriptions` holds `DropTask`s (abort-on-drop task handles) so signal-watching tasks spawned by leaf builders are tied to node lifetime — when the collection driver removes a row, its background work is aborted, not leaked.

See [UI](UI.md) for the cells-vs-`Mutable<T>` cut.

`ReactiveView` (`crates/holon-frontend/src/reactive_view.rs`) is a self-managing reactive collection that owns its data pipeline. The driver is spawned internally and stopped on Drop.

**Data flow:**

```
Vec<DataRow> + CDC stream (from watch_ui)
        │
        ▼
  ReactiveEngine (holon-frontend)
  interprets RenderExpr → ReactiveViewModel tree
  with ReactiveView collections (MutableVec)
        │
        ▼
  Frontend subscribes to Mutable/MutableVec signals
        │
        ▼
  Frontend-specific View (GPUI / TUI / blit)
```

GPUI subscribes to the `Mutable` and `MutableVec` signals on `ReactiveViewModel` nodes and re-renders only what changed. The TUI and blit frontends draw whole frames from the current tree. The frontend contains no layout or business logic.

#### Three-Tier Event Model (View → ViewModel Input)

The ReactiveViewModel also declares what input events it cares about via `InputTrigger`s. This keeps shared interaction logic (command menu, hotkeys, mode transitions) in the ViewModel layer without routing every keystroke through Rust.

**Tier 1 — Native (no round-trip):** Text input, cursor movement, selection, IME composition, scrolling. Handled entirely by the platform's text input stack. Fighting platform text editing causes IME bugs, latency, and accessibility issues — so we don't.

**Tier 2 — Trigger (local check, round-trip on match):** The ViewModel declares triggers on nodes. On each text change the View calls `EditorViewModel::on_text_changed`, which checks the current line against the triggers — O(number of triggers on that node). A match becomes a semantic event that the `ViewEventHandler` processes.

**Tier 3 — Sync (async):** In the GPUI editor each text change dispatches a `set_field` at once (`dispatch_text_change`), also with Loro on: the GPUI app installs no editor cell registry, because a write through the cell has no undo. The TUI and blit editors write through the Loro cell. Blur and structural chords flush text that this path did not see, as a `ViewEvent::TextSync { value }`.

```rust
pub enum InputTrigger {
    // The only variant. `at_line_start: true` restricts the match to column 0
    // (e.g. a line-start `/`); `false` matches anywhere (e.g. `[[`, `@`).
    // `word_boundary: true` also requires line start or whitespace before the prefix.
    TextPrefix { prefix: String, action: String, at_line_start: bool, word_boundary: bool },
}
```

There are no `KeyChord` / `TextChanged` variants: key chords route through `UserDriver::send_key_chord` + platform keymaps (not text triggers), and the Tier-3 flush is a `ViewEvent::TextSync`, not a trigger. `check_triggers` matches a `TextPrefix` against the current line and emits `ViewEvent::TriggerFired { action, filter_text, prefix_start, prefix_len }`.

**Example: `/` command menu flow:**

1. User types `/` in an editable-text node. The default `/` trigger is `TextPrefix { prefix: "/", action: "command_menu", at_line_start: false, word_boundary: true }` — mid-line after whitespace, matching LogSeq — and is only present when the node has operations (`default_triggers_for_operations`).
2. View calls `on_text_changed` with the current line; `check_triggers` finds that the `/` prefix before the cursor matches.
3. `ViewEventHandler` gets `ViewEvent::TriggerFired { action: "command_menu", filter_text, prefix_start, prefix_len }` (the text between the last `/` and the cursor is `filter_text`).
4. The handler activates its popup with a `CommandProvider`, and the View gets `EditorAction::PopupActivated` with the signal of the menu items
5. View draws the popup from that signal; each further keystroke updates the popup's filter and is also written as normal text
6. On selection, the View strips the `/…` text and dispatches the chosen operation. A command that still needs a target block first hides the `/…` text and searches for the target in the same popup

**Performance characteristics:**

| Event type | Frequency | Backend round-trip | Cost |
|---|---|---|---|
| Normal keystroke (drawing only) | ~5/sec | No | 0 |
| Trigger check | ~5/sec | No (local match) | ~100ns |
| Trigger fire | ~1/min | Yes | ~1ms |
| Text sync | each text change | Yes (async `set_field`) | ~1ms |

**What stays in the View:** cursor position, text selection, IME composition, scroll position, focus rings, animations.

**What the ViewModel owns:** mode transitions, semantic actions (submit, delete, toggle), and any state that produces new UI (command menu items, autocomplete suggestions).

#### Key Files

| Path | Description |
|------|-------------|
| `crates/holon-frontend/src/reactive_view_model.rs` | `ReactiveViewModel`, `ReactiveSlot` — persistent reactive ViewModel nodes |
| `crates/holon-frontend/src/reactive_view.rs` | `ReactiveView` — self-managing reactive collection (MutableVec + driver) |
| `crates/holon-frontend/src/reactive.rs` | `ReactiveEngine`, `ReactiveRenderedRows`, `ReactiveRowSet`, `UiState`, `BuilderServices` |
| `crates/holon-api/src/entity_profile.rs` | `EntityProfile`, `ProfileCache`, `StoredProfile`/`StoredVariant`, `ProfileResolving` trait |
| `crates/holon-profiles/src/lib.rs` | `ProfileResolver` (LiveData-backed), `parse_entity_profile`; re-exported as `holon::entity_profile` |
| `crates/holon-api/src/widget_spec.rs` | `DataRow` type alias |
| `crates/holon-api/src/render_types.rs` | `RenderExpr`, `OperationDescriptor`, `OperationWiring` |
| `crates/holon/src/api/backend_engine.rs` | `compile_to_sql()` / `compile_gql()`, `graph_schema_cache`, `profile_resolver()` accessor |
| `crates/holon/src/api/ui_watcher.rs` | `watch_ui()` — `Stream<UiEvent>` with `merge_triggers` + `switch_map` |

