//! @c4 component
//! @c4 layer Core
//! Pattern: Code Generation
//! @c4 uses holon-pattern "guard AST & parser" "Rust"
//!
//! Procedural macros: `#[operations_trait]`, `#[affects(...)]`, and entity
//! derives.

use proc_macro::TokenStream;
use syn::DeriveInput;
use syn::ItemFn;
use syn::ItemTrait;
use syn::parse_macro_input;

pub(crate) mod attr_parser;
mod builder_registry;
mod capability_pair;
mod capmap;
mod entity;
mod operations_trait;
mod step_vocabulary;
mod transition;
mod widget_builder;

/// Derive the Gherkin step vocabulary of an annotated struct from one
/// `#[step_template("…")]` phrasing. Placeholder names are checked against the
/// real fields at compile time; a field the template does not name must carry
/// `#[step_default]` / `#[step_default(expr)]`.
#[proc_macro_derive(StepVocabulary, attributes(step_template, step_default))]
pub fn derive_step_vocabulary(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match step_vocabulary::expand(input) {
        Ok(tokens) => TokenStream::from(tokens),
        Err(e) => TokenStream::from(e.to_compile_error()),
    }
}

#[proc_macro_derive(
    Entity,
    attributes(
        entity,
        primary_key,
        indexed,
        reference,
        lens,
        jsonb,
        edge_field,
        value_kind
    )
)]
pub fn derive_entity(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    TokenStream::from(entity::derive_entity_impl(input))
}

/// Generate operation descriptors for all async methods in a trait
///
/// This macro generates:
/// - One function `fn OPERATION_NAME_OP() -> OperationDescriptor` per async
///   method
/// - One function `fn TRAIT_NAME_operations() -> Vec<OperationDescriptor>`
///   returning all operations
/// - A module `__operations_trait_name` (snake_case) containing all operations
///
/// Usage:
/// ```rust
/// #[operations_trait]
/// #[async_trait]
/// pub trait CrudOperations<T>: Send + Sync {
///     /// Set single field
///     async fn set_field(&self, id: &str, field: &str, value: Value) -> Result<()>;
/// }
/// ```
///
/// The generated operations can be accessed via:
/// ```rust
/// use crate::core::datasource::mutable_data_source_operations;
/// let ops = mutable_data_source_operations();
/// ```
#[proc_macro_attribute]
pub fn operations_trait(attr: TokenStream, item: TokenStream) -> TokenStream {
    let trait_def = parse_macro_input!(item as ItemTrait);
    let attr_str = attr.to_string();

    // Delegate to the module implementation which has full support for:
    // - enum_from annotations
    // - OperationResult return type
    // - _with_resolver function generation
    TokenStream::from(operations_trait::operations_trait_impl(
        &attr_str, trait_def,
    ))
}

/// Make a SUT read-cap trait usable in `holon_pbt_core::composition::CapMap`:
/// emits the trait (object-safe via `#[async_trait(?Send)]`), its `CapName`
/// registration, and a forwarding `impl Trait for CapMap`. See `capmap.rs`.
#[proc_macro_attribute]
pub fn capmap_adapter(_: TokenStream, item: TokenStream) -> TokenStream {
    let trait_def = parse_macro_input!(item as ItemTrait);
    TokenStream::from(capmap::capmap_adapter_impl(trait_def))
}

/// Single-source the Sut*/Ref* capability duality: one trait declaration emits
/// BOTH a SUT read trait (async, owned returns) and a reference read trait
/// (sync, verbatim), hosts each on `CapMap`, and auto-derives a
/// `BridgedInvariant` equality constructor for every `#[compare]` method.
/// See `capability_pair.rs`.
#[proc_macro]
pub fn capability_pair(item: TokenStream) -> TokenStream {
    let decl = parse_macro_input!(item as ItemTrait);
    TokenStream::from(capability_pair::capability_pair_impl(decl))
}

/// Pass-through attribute for #[affects(...)] - allows Rust to accept the
/// attribute The actual parsing is done by extract_affected_fields() in the
/// operations_trait macro.
#[proc_macro_attribute]
pub fn affects(_: TokenStream, item: TokenStream) -> TokenStream {
    // Pass through unchanged - this just allows Rust to accept the attribute
    item
}

/// Pass-through attribute for #[enum_from(...)] - allows Rust to accept the
/// attribute The actual parsing is done by the operations_trait macro.
///
/// This attribute declares that a parameter's valid values come from calling
/// another method on the datasource (e.g., completion_states_with_progress).
///
/// Usage:
/// ```rust
/// #[enum_from(method = "completion_states_with_progress", param = "task_state")]
/// async fn set_state(&self, id: &str, task_state: String) -> Result<OperationResult>
/// ```
#[proc_macro_attribute]
pub fn enum_from(_: TokenStream, item: TokenStream) -> TokenStream {
    // Pass through unchanged - this just allows Rust to accept the attribute
    item
}

/// Pass-through attribute for `#[menu_exposure(...)]` — declares where a
/// macro-generated operation surfaces in the UI. Parsed by
/// `extract_menu_exposure()` in the operations_trait macro to fill the
/// non-defaultable `OperationDescriptor::menu_exposure` field.
///
/// Accepted forms (absent ⇒ `NotListed { ProviderDefault }`, fail-closed):
/// `#[menu_exposure(listed)]`, `#[menu_exposure(keyboard_gesture)]`,
/// `#[menu_exposure(pointer_gesture)]`, `#[menu_exposure(navigation)]`,
/// `#[menu_exposure(external)]`, `#[menu_exposure(internal)]`.
#[proc_macro_attribute]
pub fn menu_exposure(_: TokenStream, item: TokenStream) -> TokenStream {
    // Pass through unchanged - this just allows Rust to accept the attribute
    item
}

/// Pass-through attribute for `#[boundary_behavior(...)]` — declares how a
/// macro-generated structural operation interacts with sharing/audience
/// boundaries (ADR 0028). Parsed by `extract_boundary_behavior()` in the
/// operations_trait macro to fill the non-defaultable
/// `OperationDescriptor::boundary_behavior` field.
///
/// Accepted forms (absent ⇒ fail-closed `Unclassified` — any boundary
/// interaction rejected loudly): `#[boundary_behavior(private_only)]`,
/// `#[boundary_behavior(crossing_widens)]`,
/// `#[boundary_behavior(crossing_same_audience)]`,
/// `#[boundary_behavior(forbidden_at_page_boundary)]`,
/// `#[boundary_behavior(policy_edit)]`, `#[boundary_behavior(identity_op)]`.
#[proc_macro_attribute]
pub fn boundary_behavior(_: TokenStream, item: TokenStream) -> TokenStream {
    // Pass through unchanged - this just allows Rust to accept the attribute
    item
}

/// No-op proc macro for `#[require("<guard>")]`, so Rust's parser accepts the
/// attribute. `operations_trait` does the real work: it parses the guard string
/// with the Pattern parser at expansion time (ADR 0031 P2).
#[proc_macro_attribute]
pub fn require(_: TokenStream, item: TokenStream) -> TokenStream {
    // Just return the item unchanged - the operations_trait macro will process
    // the require attributes This is a no-op macro that just passes through the
    // item We clone the token stream to ensure proper span preservation for
    // rust-analyzer
    item
}

/// No-op proc macro for `#[reads("relation.field", …)]`, so Rust's parser
/// accepts the attribute. `operations_trait` parses the place literals at
/// expansion time into `TransitionArcs` (ADR 0031 Increment 2).
#[proc_macro_attribute]
pub fn reads(_: TokenStream, item: TokenStream) -> TokenStream {
    item
}

/// No-op proc macro for `#[emits("relation.field", …)]` and
/// `#[emits(excluded("relation.field", "why"))]`, so Rust's parser accepts the
/// attribute. `operations_trait` does the real work.
#[proc_macro_attribute]
pub fn emits(_: TokenStream, item: TokenStream) -> TokenStream {
    item
}

/// No-op proc macro for
/// `#[marking_delta(block(structural = …, text = …, existence = …))]`, so
/// Rust's parser accepts the attribute. `operations_trait` parses the aspect
/// flows at expansion time into `MarkingDelta` (ADR 0032 §4).
#[proc_macro_attribute]
pub fn marking_delta(_: TokenStream, item: TokenStream) -> TokenStream {
    item
}

/// Auto-discover builder modules and generate registration function.
///
/// Scans a directory for `.rs` files, emits `mod` declarations for each,
/// and generates a `register_all()` function that registers each module's
/// `build` function with a `RenderInterpreter`.
///
/// Usage:
/// ```ignore
/// builder_registry!("src/render/builders", skip: [prelude, operation_helpers]);
/// ```
#[proc_macro]
pub fn builder_registry(input: TokenStream) -> TokenStream {
    builder_registry::builder_registry_impl(input)
}

/// Attribute macro for shadow widget builders.
///
/// Generates arg extraction code, a `WIDGET_META` constant, and optionally
/// the entire `build` function body.
///
/// # Modes
///
/// **Auto-body** — no body provided, macro generates everything:
/// ```ignore
/// #[widget_builder]
/// fn badge(label: String);
/// ```
///
/// **Custom body** — extraction is generated, body is user-provided:
/// ```ignore
/// #[widget_builder]
/// fn section(title: String, children: Collection) {
///     let mut result = vec![ViewModel::leaf("text", Value::String(title.clone()))];
///     result.extend(children);
///     ViewModel::layout("section", result)
/// }
/// ```
///
/// **Raw** — no extraction, just adds `WIDGET_META`:
/// ```ignore
/// #[widget_builder(raw)]
/// fn tree(ba: BA<'_>) -> ViewModel {
///     // fully custom
/// }
/// ```
///
/// # Param types
///
/// | Type | Extraction |
/// |---|---|
/// | `String`, `Option<String>` | `param_string(slot, name)` |
/// | `bool` | `param_bool(name)` |
/// | `f64`, `f32` | `param_f64(slot, name)` |
/// | `Value` | `positional[slot]` / `named[name]` |
/// | `Collection` | template expansion over `data_rows`, else the positional children |
/// | `Expr` | `get_template(name)` |
///
/// `slot` is the param's positional index among the non-`bool` scalars. A
/// widget with a `Collection` param gives its scalars no slot: every
/// positional arg there is a child.
#[proc_macro]
pub fn widget_builder(input: TokenStream) -> TokenStream {
    widget_builder::widget_builder_impl(input)
}

/// Declares a user-facing transition (#167) as a plain function. Each
/// parameter names its arc: `#[take]` consumes, `#[read]` reads, `#[input]`
/// is the one user input. `Result<O, Cause>` gives the outputs (a tuple puts
/// several). The function stays as written; a module of the same name holds
/// `descriptor()` (the HL IR), `bind`, `body`, `preview` and `native_parts()`.
///
/// Keys: `manual` | `auto`, `irreversible`, `preview = <fn>`, `persist`,
/// `inhibit = <Place>` (repeatable), `occurrence` (the occurrence id is the
/// last parameter), and the timers `retry(after_ms = N, max_attempts = M)`,
/// `run(after_ms = N)`, `abandon(after_ms = N)`, `delay(after_ms = N)`.
/// The preview takes the `#[take]`/`#[read]` tokens by reference and returns
/// `String`; the compiler checks it against that signature. The function must
/// be a module-level item: the generated module reaches it through `super`.
///
/// Example 1, a value-less manual transition:
/// ```
/// use holon_macros::{place, transition};
/// use holon_net::exec::Cause;
///
/// #[place] pub struct Refused { pub path: String }
/// #[place] pub struct Base { pub text: String }
/// #[place] pub struct OnDisk { pub text: String }
///
/// fn accept_removal_preview(refused: &Refused, _: &Base, _: &OnDisk) -> String {
///     format!("remove {}", refused.path)
/// }
///
/// #[transition(manual, irreversible, preview = accept_removal_preview)]
/// fn accept_removal(#[take] refused: Refused, #[take] base: Base, #[read] on_disk: OnDisk)
///     -> Result<Base, Cause> {
///     let _ = (refused, base);
///     Ok(Base { text: on_disk.text })
/// }
///
/// fn main() {
///     let d = accept_removal::descriptor();
///     assert!(d.irreversible && d.manual());
///     assert_eq!(d.arcs.len(), 4);
/// }
/// ```
///
/// Example 2, a typed input:
/// ```
/// use holon_macros::{input_type, place, transition};
/// use holon_api::TypeHint;
/// use holon_net::exec::Cause;
///
/// #[place] pub struct Conflict { pub ours: String, pub theirs: String }
/// #[place] pub struct Merged { pub text: String }
/// #[input_type] pub enum Pick { Ours, Theirs, Both }
///
/// #[transition(manual)]
/// fn resolve_conflict(#[take] c: Conflict, #[input] pick: Pick) -> Result<Merged, Cause> {
///     Ok(Merged { text: match pick {
///         Pick::Ours => c.ours,
///         Pick::Theirs => c.theirs,
///         Pick::Both => format!("{}{}", c.ours, c.theirs),
///     } })
/// }
///
/// fn main() {
///     let ask = resolve_conflict::descriptor().ask.expect("manual");
///     assert!(matches!(ask.input, Some(TypeHint::Enum { ref variants, .. }) if variants.len() == 3));
/// }
/// ```
#[proc_macro_attribute]
pub fn transition(attr: TokenStream, item: TokenStream) -> TokenStream {
    let item = parse_macro_input!(item as ItemFn);
    transition::expand(attr.into(), item)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Marks a struct (named fields or unit) as the token type of the place of
/// the same name, for `#[transition]` parameters and outputs.
#[proc_macro_attribute]
pub fn place(_: TokenStream, item: TokenStream) -> TokenStream {
    transition::expand_place(parse_macro_input!(item as DeriveInput))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Marks an enum of unit variants as a `#[transition]` user input: a choice
/// among its labels (`TypeHint::Enum`).
#[proc_macro_attribute]
pub fn input_type(_: TokenStream, item: TokenStream) -> TokenStream {
    transition::expand_input_type(parse_macro_input!(item as DeriveInput))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}
