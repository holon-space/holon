# Petri-Net Engine & Platform

*Part of [Architecture](../Architecture.md)*

## Standalone Petri-Net Engine (`holon-engine`)

The `holon-engine` crate is a standalone CLI binary for Petri-net simulation and WSJF task ranking. It has **no dependency** on the `holon` crate — it operates purely on YAML files.

**Location**: `crates/holon-engine/`

### Core Traits

```rust
pub trait TokenState    { fn id(&self) -> &str; fn token_type(&self) -> &str; fn get(&self, attr: &str) -> Option<&Value>; fn attrs(&self) -> &BTreeMap<String, Value>; }
pub trait TransitionDef { fn id(&self) -> &str; fn inputs(&self) -> &[InputArc]; fn outputs(&self) -> &[OutputArc]; fn creates(&self) -> &[CreateArc]; fn duration_minutes(&self) -> DurationMinutes; }
pub trait NetDef        { type Transition: TransitionDef; fn transitions(&self) -> Box<dyn Iterator<Item = &Self::Transition> + '_>; fn transition(&self, id: &str) -> Option<&Self::Transition>; fn objective_terms(&self) -> &[ObjectiveTerm]; fn constraints(&self) -> &[CompiledExpr]; fn discount_rate(&self) -> f64; }
pub trait Marking: Clone { type Token: TokenState; fn clock(&self) -> DateTime<Utc>; fn set_clock(&mut self, t: DateTime<Utc>); fn tokens(&self) -> Box<dyn Iterator<Item = &Self::Token> + '_>; fn token(&self, id: &str) -> Option<&Self::Token>; fn set_attr(&mut self, token_id: &str, attr: &str, value: Value); fn create_token(&mut self, id: String, token_type: String, attrs: BTreeMap<String, Value>) -> Result<(), String>; fn remove_token(&mut self, id: &str); }
```

(Authoritative source: `crates/holon-engine/src/lib.rs` — regenerate with `ast-outline outline crates/holon-engine/src/lib.rs` if this drifts.)

### Key Components

| Component | File | Purpose |
| ----------- | ------ | --------- |
| `Engine` | `engine.rs` | Core simulation: `enabled()` finds fireable bindings, `fire()` executes a transition, `rank()` produces WSJF-ordered `RankedTransition` list |
| `RhaiEvaluator` | `guard.rs` | Rhai-based guard/precondition evaluation, evaluation of postcondition expressions |
| `DurationMinutes` | `value.rs` | Transition duration: whole minutes from 1 up to `MAX_DURATION_MINUTES`. YAML nets, histories and prototype properties with another value are refused at load |
| `ObjectiveTerm` | `objective.rs` | One summand of the objective: a `Token` with a weight, or a `Formula` that can read each token. `rank()` calculates only the terms of the tokens that a step creates or removes; a net with a `Formula` or with constraints is evaluated on a copy of the marking |
| `ObjectiveResult` | `objective.rs` | Value of all terms and the violated constraints for one marking |
| `YamlNet` | `yaml/net.rs` | YAML-defined net with transitions, arcs, and objective function |
| `YamlMarking` | `yaml/state.rs` | YAML-serialized token state (load/save) |
| `History` | `yaml/history.rs` | Append-only event log; `replay()` refuses an event whose clock step has no representable time |

### Relationship to `crates/holon-petri`

The `holon-petri` crate materializes task blocks into Petri-net structures for WSJF ranking (tokens = entities, transitions = tasks; see its `lib.rs` module doc). It depends on `holon-api`, `holon-core`, `holon-engine` and `holon-expr`, and is re-exported by the fat crate as `holon::petri` (`crates/holon/src/lib.rs`). The standalone `holon-engine` binary allows running Petri-net simulations independently of the full Holon application.

## Ordering with Fractional Indexing

Block ordering uses fractional indexing:

- Sort keys are hex-encoded fractional indices. Without Loro, `SqlBlockOperations` mints them via the `loro_fractional_index` crate (`gen_key_between` in `crates/holon-core/src/fractional_index.rs`; `DEFAULT_SORT_KEY = "A0"` marks a row without a position). With Loro, the document tree owns the index and the projection writes it into `sort_key`, with a suffix when siblings have the same index. The crate dependency is deliberately kept — see the module-doc rationale in that file; do not hand-roll key generation.
- Supports arbitrary insertion without rewriting all keys
- Without Loro, `crates/holon/src/core/sql_block_operations.rs` writes new keys for existing siblings in two cases: an insert among siblings with equal adjacent keys or with a key that no generator minted (`needs_rekey`), and a restated child order, where only the blocks out of place get a new key (`relabel_order`). There is no length-based rebalancing (`MAX_SORT_KEY_LENGTH` is asserted only in `fractional_index.rs` tests)

## Platform Support

### WASM Compatibility

- `MaybeSendSync` is `Send + Sync` on **all** targets (`crates/holon-core/src/traits.rs`) — the historical wasm relaxation was removed because the wasm32 browser demo uses Arc/Mutex-backed types; do not reintroduce the cfg split
- `#[async_trait(?Send)]` survives in two forms: (a) on every target in the capmap macro output (`crates/holon-macros/src/capmap.rs`, the `async_attr` emitted for async cap traits) and the cap-trait impls it patterns in test code (`holon-integration-tests`, `holon-pbt-core`, `holon-loro-testing`, the tests of `frontends/gpui`); (b) wasm32-gated via `#[cfg_attr(all(target_arch = "wasm32", target_os = "unknown"), async_trait(?Send))]` in `crates/holon-core` (`entity_cache.rs`, `operation_wrapper.rs`)
- Conditional compilation for platform-specific features

### Supported Frontends

| Frontend | Status | Notes |
| ---------- | -------- | ------- |
| GPUI | Primary | Desktop. Mobile via `gpui-mobile` optional dep (`frontends/gpui/Cargo.toml`); screen-layout optimization ongoing. Embeds MCP server. |
| TUI | Active | Keyboard-driven terminal UI. |
| blit | Active | Terminal UI built on blit, beside the TUI; a desktop window with the `desktop` feature. The library `frontends/blit/linuxfb` draws blit on Linux framebuffer devices; `holon-blit` does not use it. |
| MCP | Active | Model Context Protocol server (stdio + HTTP modes). |
| dioxus-web | Prototype | Browser frontend over the `holon-worker` Web Worker; core works, not actively tested. Permanently in the workspace `exclude` list (root `Cargo.toml`) because it is wasm32-only; built via `trunk` and compile-checked by `just check-dioxus-web-wasm`. The desktop Dioxus prototype (`frontends/dioxus/`) has been deleted. |
| Flutter | Deprecated | Directory removed; integrating a second language/toolstack was too painful. |
| WaterUI | Excluded from workspace | Upstream compatibility issues. |
| Blinc | — | `blinc` feature flag in `crates/holon-frontend/Cargo.toml`, not a frontend directory. The feature gates theme code only. |

## Consistency Model

### Local Consistency

- Database transactions ensure atomic updates
- CDC delivers changes in commit order
- UI follows committed state. A frontend can show a change before the commit: the text editor shows its own buffer while the user types, and the GPUI tab strip shows a switch or a close at once

### External Consistency

- Eventually consistent. A REST integration polls each synced entity at its `sync.interval`, else at `poll_interval`, else every 5 minutes. An MCP integration polls the entities with a `sync.interval`, and fetches a subscribed resource again a short debounce after a notification. An MCP entity with neither has no automatic refresh after the fetch at connect
- Last-write-wins for concurrent edits: a sync replaces the cached row. A list with `list_sync` in its sidecar is reconciled instead, and each commit names the list version that it is based on (`crates/holon-connections`)
- An entity with a `cursor` in its sidecar stores a sync token after each applied batch and fetches only the later changes. Any other synced entity fetches the full list and writes only the differences
