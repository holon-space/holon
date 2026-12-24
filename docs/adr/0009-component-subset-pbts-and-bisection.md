> **⚠️ SUPERSEDED / PARTIALLY STALE (2026-07-05).** This document predates the completion
> of the γ-composition PBT endgame. The `E2ESut` monolith, the `declare_pbt_slice!` /
> `component_pbt!` macros, the standalone slice binaries, and the deleted `Sut*` capability
> twins referenced below were REMOVED on the `w1-pbt-endgame` branch. The live mechanism is
> the ONE composed keystone
> [`crates/holon-integration-tests/tests/general_e2e_composed_pbt.rs`](../../crates/holon-integration-tests/tests/general_e2e_composed_pbt.rs)
> plus the cfg(test) lib slice tests (`just pbt-lib-slices`). For the current architecture see
> [`docs/Architecture/Model.md`](../Architecture/Model.md). Kept for historical context.

---

# ADR 0009: Component-subset PBTs and component bisection

**Status:** Partially superseded by the composed keystone (see the banner); the status notes in the text say what is built
**Deciders:** Martin
**Context:** PBT feedback-cycle speed, GPUI↔headless unification, bug localization
**Supersedes/extends:** ADR 0007 (Wiring manifest for PBT subsets)

## Problem

Without this decision, two goals are under-served:

1. **Fast, scoped feedback.** When working on functionality that touches a specific
   pair of components (e.g. Loro + ReactiveViewModel), there is no cheap PBT that
   exercises *only* those components. The blessed slices are either large
   (`general_e2e_pbt_full`) or backend-shaped (`loro_backend_pbt`), and the
   expensive UI path (`gpui_ui_pbt`) is a separate harness entirely. The desired
   workflow — *iterate fast on a small component set, then widen to bigger sets to
   confirm nothing broke under more realistic wiring* — has no first-class support.

2. **Bug localization from a GPUI observation.** When a bug is observed in the
   GPUI app, the path from "I see it" to "the PBT reproduces it, in component X,
   at line Y" is manual. The cross-layer verdict (`composed/first_divergent.rs`)
   helps, but it *infers* a frontier from a single run
   rather than *isolating* by toggling components in and out.

ADR 0007 introduced the `Wiring` manifest and got us most of the conceptual way
there: transitions declare `RequiredWiring`, and a manifest selects the active
alphabet + reference fragments. Without this decision, three things diverge from
that vision in practice, and they block both goals:

- **Invariants are gated by a *separate* axis (`Subsystem` / `min_sut`), not by
  `Wiring`.** `Subsystem` (`BlockTree`, `Loro`, `TursoProjection`, `Cdc`,
  `ViewModel`, `Renderer`, `EditorState`, `FrontendBounds`, `Driver`,
  `invariants/registry.rs`) and `Wiring` (storage/sync/actor adapters) are two
  independent knobs kept consistent by hand.
- **UI is not in the wiring at all.** Whether the UI component is checked is
  inferred at *runtime* from `frontend_geometry.is_some()`, and whether the UI is
  *driven* is a runner choice (proptest-macro headless vs. a phased GPUI loop). The
  component set is therefore implicit and split across three mechanisms.
- **There is no way to hold a *sequence* fixed and vary the component set.** That
  operation is precisely what bug localization (goal 2) and "widen the set"
  (goal 1) both need — and, crucially, it is **not** what replaying a proptest RNG
  seed does (see §4).

The alternative to fixing this — keep minimizing per-combination boilerplate but
accept a combinatorial set of hand-written harnesses — does not scale and does not
deliver component bisection.

## Decision

Make a single **`ComponentSet`** the source of truth for a PBT run, and derive
*everything* from it: the transition alphabet, the invariant selection, the
reference fragments, **and** the runner. `ComponentSet` is `Wiring` (ADR 0007)
extended to include the UI as a first-class component, paired with the rule that
the invariant `Subsystem` selection is *derived from* the component set rather than
chosen independently.

We keep **one parametrized engine** plus **thin, named per-combo entry points** —
not a single fully-runtime-parametrized test, and not N hand-written harnesses.

Bisection and cross-runner replay operate on **recorded concrete transition
sequences**, never on proptest RNG seeds (§4). This is the single most important
correction relative to the first draft of this ADR.

### 0. `ComponentSet` is a precisely-typed thing (not a heterogeneous bag)

A `ComponentSet` is `Wiring` plus an explicit set of *observable subsystems that
can be toggled as bisection nodes*. Concretely it is a struct, and its constructors
take a closed enum — not a mixed `[Loro, ViewModel, UI]` literal of three different
types:

```rust
/// A component that can be present/absent in a run and toggled during bisection.
/// Storage/sync/actor map onto ADR 0007 Wiring; the rest are observable projections.
enum Component {
    Storage(StorageAdapter),   // Loro | Turso | Org | Markdown   (ADR 0007)
    Sync(SyncAdapter),
    Actor(Actor),              // UI | MCPServer | ActionEngine    (ADR 0007)
    ViewModel,                 // the ReactiveEngine projection — a real, droppable node
    EditorState,               // InputState + active-editor mirror
}

struct ComponentSet { wiring: Wiring, projections: BTreeSet<Projection> }
//                                    ^ ViewModel, EditorState — the toggleable observers
```

`ComponentSet::of([..])` lowers a literal into `{wiring, projections}`. The point
of naming the member type is the project's own *parse-don't-validate* rule: a
`ComponentSet` is parsed once and never re-validated as a loose tuple of strings or
mixed enums downstream.

### 1. `Subsystem` selection is derived from `ComponentSet`, and the mapping is total

UI becomes a component, not a runner-level runtime sniff. `Actor::UI` in the set is
what turns on the `FrontendBounds` subsystem and selects the GPUI runner —
replacing the `frontend_geometry.is_some()` inference. **The mapping is total over
all 9 `Subsystem` variants** (the first draft omitted four — `BlockTree`, `Cdc`,
`Renderer`, `Driver` — which would have silently *stopped* checking them):

```rust
impl ComponentSet {
    /// Invariant subsystems to check. Total over the Subsystem enum; derived, never
    /// chosen by hand. Must reproduce today's headless_wide() / all() selections
    /// exactly (acceptance test: per-slice selected-invariant diff, Task 1a).
    fn subsystems(&self) -> BTreeSet<Subsystem> {
        let mut s = BTreeSet::new();
        // Always-on observers (present in every headless run today):
        s.extend([Subsystem::BlockTree, Subsystem::Driver]);
        if self.has(Projection::ViewModel) {
            s.extend([Subsystem::ViewModel, Subsystem::Renderer]);
        }
        if self.has(Projection::EditorState) { s.insert(Subsystem::EditorState); }
        if self.has_storage(Turso) { s.extend([Subsystem::TursoProjection, Subsystem::Cdc]); }
        if self.has_storage(Loro)  { s.insert(Subsystem::Loro); }
        if self.has_actor(UI)      { s.insert(Subsystem::FrontendBounds); }
        s
    }
}
```

> Today there is no `subsystems()`. An invariant declares `Needs` over capabilities,
> and `run_selected` compares them with the `CapMap` of the run (ADR 0012 §4).
> `Subsystem` only seeds the reference (`composed/subsystem_seed.rs`).

> Note vs first draft: `ViewModel` and `EditorState` are **gated by membership**, not
> hardcoded always-on. This resolves the contradiction where the flagship bisection
> example (§3) drops `ViewModel` while §1 asserted it was always present. The exact
> always-on set (`BlockTree`, `Driver`, possibly `Renderer`) is pinned by Task 1a,
> not by assertion in this doc.

The reference model is always present and is the **oracle by convention, not by
proof** (see §6 — in this codebase the ref has repeatedly been the buggy party).
Every *enabled* component is checked against the ref; disabling a component drops it
as a *target* of cross-component invariants (e.g. `inv-blocks-match-ref` checks the
ref against whichever of {Loro, Turso, ViewModel, UI} are on), never weakening the
checks on the components that remain. This is what makes "arbitrary valid subset"
well-defined: a subset is "check the ref against the projections that are on."

### 2. One engine, thin named entry points (chosen naming model)

The engine is a single parametrized runner:

```rust
fn run_component_pbt(set: ComponentSet, src: SeedSource) -> TestOutcome
```

`SeedSource` is an explicit enum, because the first draft left it undefined exactly
where the design's correctness lives. It builds on the **JSON fixture/replay system
that already exists** (`Fixture`/`replay_steps`, `fixtures/mod.rs`; concrete
`serde`-tagged `Vec<E2ETransition>`, `transition_dispatch.rs`):

```rust
enum SeedSource {
    Generate { cases: u32 },          // proptest TestRunner; headless only; shrinks
    ReplayCapture(Fixture),           // EXISTING concrete Vec<E2ETransition> JSON — portable across sets (§4)
    ReplayRegressionFile(PathBuf),    // proptest RNG seeds; ONLY valid for the SAME set
}
```

Blessed combinations are declared in **one line each** — enough to give CI a named
`#[test]` and (for headless sets) a *per-set* regression file:

```rust
component_pbt!(loro_vm_fast   = ComponentSet::of([Loro, ViewModel]));        // fast inner loop
component_pbt!(full_headless  = ComponentSet::all_headless());               // wide, cheap
component_pbt!(full_gpui      = ComponentSet::all());                        // wide + real UI
```

This is **not** combinatorial in source: the per-combo declaration is one line, and
we only *name* the combos worth blessing — not all 2ⁿ. Arbitrary unblessed subsets
remain runnable at runtime for ad-hoc work, without a `#[test]` each.

Today `run_component_pbt`, `SeedSource` and `component_pbt!` do not exist. The
composed keystone (`general_e2e_composed_pbt.rs`) draws its wiring per case from
`any_valid_wiring()`, and the presets (`ComponentSet::full_gpui`, `full_headless`,
`loro_vm_fast`, `sql_only`) name the ceilings of a bisection.

> **Caveat (per-set regression files):** only `SeedSource::Generate` sets own a
> `.proptest-regressions` file. The reproducibility of a UI set comes from the
> replay of a recorded sequence, not from a seed file. The declaration macro must
> not promise a regression file for UI sets.
>
> Today no runner writes one: the keystone sets `failure_persistence: None`, and the
> windowed loop gives proptest no source file.

### 3. Component bisection (the headline new capability)

Given a failing **recorded sequence** (an existing `tests/.captures/*.captured.json`
fixture, or a fresh capture from the GPUI runner — *not* a raw RNG seed), **replay
the same sequence across a lattice of component sets** and report the *smallest* set
that still reproduces the failure:

```
full_gpui          fails   →  drop UI
full_headless      fails   →  drop Turso
{Loro, ViewModel}  fails   →  drop ViewModel
{Loro}             passes        ⇒  bug enters at the ViewModel projection of Loro
```

This is more *isolating* than the single-run cross-layer report, because it removes
the component rather than inferring a frontier. **But its output must be framed
honestly:** bisection reports *"the smallest set where the reference and the enabled
projections disagree"* — it does **not** assert which side is correct. In this
codebase the divergence has frequently been a reference-model fidelity gap, not a
prod bug (see §6). The bisector localizes *where* the disagreement enters; deciding
*who is wrong* remains a human step.

The bisection driver walks a **downward-closed lattice of valid subsets** of the
failing set (validity per §"Migration" step 6: `UI ⟹ ≥1 storage + ViewModel`),
reusing the engine per node. Because validity prunes the powerset, the minimal
*valid* reproducing set may be coarser than the true minimal cause; the report says
so.

**Bidirectional bisection (absent-component bugs).** Standard delta-debug assumes
downward closure: "if S reproduces, some subset does too." A large and *recurring*
class of bugs in this project violates that — they manifest only when a component is
*absent* (missing-fallback / not-driven bugs: click-to-focus, drawer-closed render).
For these the minimal reproducer is at the *small* end and naive "shrink until it
passes" mis-localizes. The bisector therefore probes **both directions** and labels
the result:

- `DownwardMinimal{set}` — failure present in `set`, absent in all valid children
  (the classic "bug enters when component X is added").
- `UpwardMinimal{set}` — failure present in `set`, absent in all valid *parents*
  (a missing-fallback bug: "bug enters when component X is removed").
- `Combination{a, b}` — present iff both present; minimal reproducer `{a, b}`.

Today only the storage adapters decide what the SUT of a node contains.
`set_for_wiring` (`composed/wide_e2e.rs`) removes `Actor::UI`, adds Loro when Turso is
absent, and derives the projections from the storage: `ViewModel` from Turso,
`EditorState` from Loro. So a walk cannot isolate `UI` or `ViewModel`, although its
result names a set with or without them.

### 4. Concrete-sequence portability is the load-bearing invariant (NOT seed portability)

For bisection and cross-runner replay to be meaningful, **a recorded concrete
sequence generated under a superset must be deterministically replayable against a
subset** — a transition the subset gates out becomes a deterministic skip/no-op on
replay, never a desync that produces a *different* failure.

This must be built on **the existing JSON capture system, not proptest RNG seeds** —
and the existing system already gives us most of it. What it does *not* give us by
itself is cross-set skip semantics; that is the actual net-new work.

**What exists:**

- `E2ETransition` derives `serde::Serialize/Deserialize`; the JSON is
  variant-name-tagged, capturing **concrete values** (block IDs, text, URIs), not an
  RNG seed (`transition_dispatch.rs`).
- `replay_steps()` re-applies that concrete sequence step-by-step, **independent of
  proptest's RNG** (`fixtures/mod.rs`): ref `apply` → SUT `apply` → invariants.
- Transition gating is *structural* — a gated variant is simply absent from the
  alphabet, and variant identity is **not renumbered** (`transition_dispatch.rs`).
- The reference model applies the same delta regardless of components (`apply` is
  pure/wiring-independent, `state_machine.rs`).

> Why **not** proptest RNG seeds (the trap the first draft fell into): a
> `.proptest-regressions` entry is an **RNG seed**, and proptest regenerates the
> sequence by replaying RNG draws against the *current alphabet*. Change the
> `ComponentSet`, change the alphabet, and the same seed picks **different
> transitions** — a different run, not the same run with skips. Use the JSON
> capture, never the regression seed, for anything cross-set.

**What is net-new for bisection:**

1. **Cross-set skip semantics.** `replay_steps()` is **strict**: a transition
   inapplicable under the replay's wiring is a **hard panic** ("the fixture encodes
   a stale assumption"). That is correct for same-set fixture
   regression testing, but **wrong for bisection** — replaying a superset capture
   against a subset *must* turn a gated-out transition into a deterministic
   `SkippedByGating`, recorded per step, not a panic. The replay mode
   (`ReplayMode::SkipGated` vs `ReplayMode::Strict`, `stepper::run_sequence`)
   distinguishes a gating-skip from a genuine divergence. **This is the core of
   step 3.**
2. **The wiring of the capture does not bind the replay.** The bisector supplies the
   wiring per lattice node and replays the same capture against each. A fixture can
   record the wiring of its run (`environment.wiring`); the bisector takes only its
   default ceiling from it.
3. **Capture on failure.** Each runner must write a capture when it fails, so
   that a UI-observed failure becomes a JSON file the headless lattice can
   replay. Today no runner writes one: a capture is supplied by hand.
- proptest RNG seeds remain useful **only for replay against the identical set**
  (`SeedSource::ReplayRegressionFile`) — never across the lattice.

### 5. Runner selection is derived, not chosen

`ComponentSet::needs_real_window()` (≡ `has_actor(UI)`) selects the runner:

- **No UI** → the proptest `state_machine!` runner: shrinking, `cases: N`,
  `.proptest-regressions` replay. Cheap, CI-default, the fast inner loop.
- **UI** → the phased GPUI loop (window on the main thread, driver on a background
  thread). Expensive, **display-bound** (may not be a CI default), no proptest
  shrinker. It **replays headless-found failures as `ReplayCapture(Fixture)`** so
  every headless bug is re-checked on a real window, and it **writes its own
  captures** on failure (§4, net-new item 3). It does *not* replay headless *RNG
  seeds* (§4).

Today no runner reads `needs_real_window()`; the test that you start is the choice.
The UI runner is the proptest loop `general_e2e_composed_pbt_windowed`
(`frontends/gpui/tests/gpui_composed_windowed_loop.rs`), with a fresh window per case.
The replay of a headless capture on a window is a separate opt-in test
(`gpui_capture_replay.rs`, `HOLON_CAPTURE`).

Both runner backends sit behind the one engine signature — and the unification can
go **deeper than signature**, because `proptest-state-machine` has no thread
affinity. Its `test_sequential` is a plain synchronous
`for`-loop (`init_test` → for each transition: `ref.apply`, `sut.apply`,
`check_invariants` → `teardown`); the crate spawns nothing and runs nothing in
parallel. The main-thread constraint is **entirely GPUI's** (macOS window event
loop), not proptest's. Therefore:

- **The loop body is shared for the headless runner and for all replay.** Extract
  `test_sequential`'s body into `run_sequence(.., stepper, mode)` parametrized over a
  `Stepper` seam. Headless generation routes through it, as does
  every replay/bisection run on either runner. **The live GPUI *generator* is a
  deliberate exception**: mid-sequence window launch, seed-reproducible incremental
  generation (a pre-built `Vec` would change the seed→sequence mapping), and per-step
  gesture/screenshot/`catch_unwind` wrappers keep its loop shell hand-rolled. It still
  shares the per-step *primitives* with the engine. GPUI *replay* has none of these
  obstacles: it uses a `Stepper` that borrows the live SUT + driver. No main-thread
  bridge is needed, because the driver inside the SUT already owns the window
  round-trip.
  - Today the shared part is the step: the keystone, the GPUI loop and the TUI runner
    all apply and check through `ComposedSut::<WideE2E>` (`composed/harness.rs`).
    `run_sequence` (`stepper.rs`) serves the bisection, with `BisectionStepper`. There
    is no GPUI `Stepper`: the GPUI replay drives `replay_steps` over the same
    `ComposedSut`. The GPUI loop shell (`drive_windowed_case`) stays hand-rolled, but
    it opens the window before the sequence and gets the whole sequence from proptest.
- **The only genuine divergence is the shrinker, and the cause is SUT
  re-instantiation cost, not threading.** proptest shrinks by re-running
  `test_sequential` (hence `init_test`) many times; for GPUI `init_test` builds a
  fresh window/`Application`, which is expensive and effectively process-singleton on
  macOS. UI sets therefore forgo the proptest shrinker and rely on
  component/sequence bisection plus replayed headless captures — already the plan.
  - Today this does not hold for the GPUI path: `general_e2e_composed_pbt_windowed`
    runs a real proptest `TestRunner` that shrinks the failing sequence. It opens a
    fresh window per candidate, so `max_shrink_iters` is low. The **TUI** runner
    (`frontends/tui/tests/common/pbt_main.rs`) draws one sequence and does not
    shrink.
- **Generation can move to the GPUI driver thread too.** Strategy sampling
  (`transitions(ref_state)`) is pure CPU with no main-thread need, so `full_gpui` can
  *generate* fresh sequences (not only replay) on its background driver, writing a
  JSON capture on failure (§4). Today the windowed loop generates its sequences on
  the test thread and writes no capture.

## Consequences

- **Goal 1 (fast scoped feedback)** is met: `component_pbt!(x = of([Loro, ViewModel]))`
  is a one-line, fast, shrinking, headless test. Widening = changing the set (or
  replaying the recorded shrunk sequence up the lattice).
- **Goal 2 (localization)** is met by bisection over **recorded sequences**: observed
  GPUI bug → capture sequence → reproduce in `full_gpui` → bisect down/up → smallest
  reproducing set names where ref/projection disagreement enters.
- The GPUI/headless **superset relationship becomes explicit and derived** rather
  than a runtime `frontend_geometry.is_some()` branch. `full_gpui`'s subsystems ⊇
  `full_headless`'s by construction (the change-detector test generalizes to
  "subsystems(set) is monotonic in set").
- `Subsystem` stops being an independently-chosen knob; it is a *projection* of
  `ComponentSet`. One source of truth, no hand-kept consistency — once Task 1a
  proves the derivation reproduces today's selection.
- ADR 0007 open question #4 (combinatorial test surface) is answered: bounded by the
  blessed list for CI, with the *valid* tail reachable on demand.

Today a scoped run is the keystone with `HOLON_PBT_WIRING_AXES="storage;sync;actors"`,
which limits the components that it draws. Goal 2 is met in part: a capture is
supplied by hand (§4), and a bisection separates only the storage adapters (§3).

## Asymmetries to resolve as part of this work

These would corrupt bisection/portability if left:

1. **No-Loro editor-transition gating.** A gate of `HasStorage(Loro)` filters the
   atomic-editor transitions out of the alphabet under `sql_only` wiring, before
   their editor precondition can apply. Then only raw driver keystrokes exercise the
   on-blur `set_field` path. Decision: "edit content" requires
   `AnyStorageOf({Loro, Turso})` (ADR 0007 §disjunction), which makes the editor path
   bisectable across the storage axis. Today `TypeChars` and `PressKey` have this gate
   (`type_chars.rs`, `press_key.rs`).

2. **Which `ReactiveEngine` the shared invariants observe.** When `Actor::UI` is
   present, the GPUI window's engine must be the *same instance* the ViewModel
   invariants observe (not a parallel one), so `full_gpui ⊋ full_headless` is a
   genuine strengthening. Document and assert instance identity.

## Migration / build sequence

Incremental; each step is independently valuable and leaves the suite green.

1. **Derive `Subsystem` from `ComponentSet`.** Replace the runtime
   `frontend_geometry.is_some()` branch with `set.subsystems()`. Add `Actor::UI` to
   the GPUI harness's set.
   - **1a (acceptance gate, do not skip):** capture the *selected invariant set per
     blessed slice* (`full`, `sql_only`, `loro_backend`, `org_create`, `gpui`)
     before and after, and assert they are **identical**. This is the only proof
     that the total `subsystems()` mapping is behaviour-preserving — the first draft
     asserted "no behaviour change" while silently dropping four subsystems.
   - **Status:** not built. `Needs` over the `CapMap` replaced this derivation (§1).
2. **Lift the engine signature.** Extract `run_component_pbt(set, src)` from the
   current slice macro + phased loop; route runner choice through
   `needs_real_window()`; define `SeedSource` (§2). Express today's blessed slices as
   one-line `component_pbt!` declarations.
   - **Status:** `pbt/stepper.rs` provides `run_sequence` over the `Stepper` seam,
     `ReplayMode` and `StepOutcome`, and `E2ETransition::required_wiring()` gates a
     replay. `run_component_pbt`, `SeedSource` and `component_pbt!` do not exist (§2).
3. **Cross-set replay semantics (the load-bearing step).** The JSON fixture
   format already exists (`Fixture`, `replay_steps`); the
   work is making it portable across `ComponentSet`s.
   - Add a `ReplayMode::SkipGated` to `replay_steps()` alongside today's strict mode:
     a transition gated out by the node's wiring becomes a recorded
     `SkippedByGating` step instead of a hard panic.
     Assert a `SkippedByGating` step never changes ref state.
   - Extend GPUI failure handling to write `tests/.captures/*.json` (net-new item 3).
   - **3a (spike, blocks bisection):** take an existing headless capture, replay it
     under `SkipGated` against every valid subset of its set, and assert only skips
     appear — never a *new* failure class. This is the §4 property; verify it
     empirically before building step 4.
   - **Status:** `stepper::run_sequence` does `SkipGated`: a gated transition does not
     advance the reference state. `tests/bisection_pbt.rs` checks it without a SUT
     (`NullStepper`): `skip_gated_replay_is_portable_for_committed_capture` compares
     the applied sequence of `full_headless` and of each of its valid children with the
     applicable subsequence, and `editor_transition_skips_purely_under_storeless_node`
     sends a `PressKey` to an Org-only node. Equality is over the *applied transition
     sequence*, **not** a whole-`ReferenceState` `Debug`, which is unstable across
     instances. `replay_steps` stays strict. No runner writes a capture on failure (§4).
4. **Bisection driver.** Thin lattice walk over the engine, **bidirectional**
   (§3: `DownwardMinimal` / `UpwardMinimal` / `Combination`). CLI/env entry to bisect
   a given `RecordedSequence`. Wire GPUI-failure capture → headless lattice replay.
   - **Status:** `holon_pbt_core::bisect` (`bisect.rs`) holds the pure lattice search:
     `Localization{NotReproduced, DownwardMinimal, UpwardMinimal}`, `bisect_downward`
     (greedy over `valid_children`), `bisect_upward` (greedy over
     `valid_parents_within`) and `bisect` (downward if the ceiling reproduces, else
     upward). There is no `Combination` verdict. The node oracle is a
     `FnMut(&ComponentSet) -> bool` closure.
   - **Status:** `pbt::bisect_driver` is the SUT-backed oracle. `reproduces_under(set,
     transitions)` replays the capture with `BisectionStepper`, which builds a
     `ComposedSut::<WideE2E>` per node. `bisect_capture` takes a minimal valid
     descendant of the ceiling as the floor. The entry is the ignored test
     `bisect_capture_from_env` (`HOLON_BISECT_CAPTURE` or `HOLON_BISECT_SLICE`,
     optional `HOLON_BISECT_CEILING` and `HOLON_BISECT_PROBE`);
     `scripts/pbt-bisect.sh` wraps it.
   - **Oracle rule:** a panic counts as a reproduction **iff its message contains the
     reproduction signature** — by default the divergence message of the composed
     harness, overridable via `HOLON_BISECT_SIGNATURE`. An `any-panic ⇒ reproduces`
     oracle localizes wrongly: a sequence generated with Turso can abort on a node
     without Turso with a harness error. Each other panic is logged as an
     *inconclusive node*, so the downward walk never localizes into a node it cannot
     faithfully replay. The cost: a genuine SUT crash without the signature does not
     count either.
   - A GPUI failure can be runner-coupled: it reproduces only on a real window, which
     no bisection node opens.
5. **Resolve the two asymmetries** (editor `required_wiring`, ViewModel engine
   instance identity) with their own focused PBTs.
   - **Status:** asymmetry #1 is resolved; the test
     `editor_transitions_gate_on_any_of_loro_or_turso` pins the gate. The
     `preconditions` still ask for an editor buffer, so the gate alone does not make
     the transition applicable. Asymmetry #2 is open: no test asserts instance identity.
6. **`ComponentSet::validate()`** extends ADR 0007's `Wiring::validate()` with the
   UI rule (`UI ⟹ ≥1 storage + ViewModel`) and the validity-lattice PBT (ADR 0007
   open question #2): blessed sets valid; rule-violating sets rejected. The bisector
   walks only valid nodes (§3).
   - **Status:** `component_set.rs` holds `ComponentSet`, the `Component` enum with
     `of()`, the presets, `validate()` (`ComponentSetError`), `needs_real_window()`,
     `is_subset_of()`, `valid_children()` and `valid_parents_within()`. Dropping
     `ViewModel` under `UI` is not offered.

## Known weaknesses / open questions

1. **GPUI runner can't be the proptest *macro*** — but the reason is **SUT
   re-instantiation under shrinking, not threading** (`proptest-state-machine` is a
   thread-agnostic synchronous loop; the main-thread need is GPUI's window). So the
   two backends *can* share the sequential-loop engine via a `Stepper` seam (§5); the
   only irreducibly-divergent part is the proptest *shrinker*, which re-builds the
   SUT/window per shrink step (impractical for a process-singleton `Application`). UI
   relies on replaying captures shrunk by the headless runner plus component
   bisection. UI sets have no `.proptest-regressions` file — their reproducibility is
   `ReplayCapture`. *Possible future:* a window pool / reset-between-cases could make
   even shrinking viable on UI, but that is out of scope here. Today the GPUI loop
   shrinks with a fresh window per candidate and a low limit (§5).
2. **Display / CI feasibility of UI bisection.** Each UI lattice node needs a real
   DISPLAY and runs for hundreds of seconds; a multi-UI-node walk may exceed CI
   budget or not run headless-CI at all. Mitigation: bisect the *cheapest* axis first
   (drop UI before a backend) — but this fails for UI-*only* bugs, where every
   reproducing node is a UI node. Treat UI bisection as a local/developer capability,
   not a CI default, until measured.
3. **The reference model is assumed correct; in this codebase it frequently is
   not.** Most recent PBT wins were reference-fidelity gaps (drawer-closed render,
   split focus-handoff, click-to-focus stealback, org-roundtrip normalization), not
   prod bugs. Bisection names *where* ref and projection disagree but must **not**
   assert which is wrong; the report wording (§3) is load-bearing for not
   mis-blaming a correct component.
4. **Bidirectional monotonicity.** With both `DownwardMinimal` and `UpwardMinimal`
   probes, a pathological bug that is non-monotone in *both* directions (present only
   in a scattered, non-convex region of the lattice) is still possible. The bisector
   reports "smallest reproducing set found, monotonicity: none" honestly rather than
   guaranteeing minimality.
5. **Validity-pruned lattice.** Because `validate()` forbids some subsets
   (`UI ⟹ ViewModel`), the minimal *valid* reproducing set can be coarser than the
   true minimal cause. The report distinguishes "minimal valid set" from "minimal
   cause."

## References

- ADR 0007 — `Wiring` manifest, `RequiredWiring` (incl. `AnyStorageOf`), validity,
  blessed-vs-valid. This ADR extends it: UI into the set, `Subsystem` derived from
  the set, concrete-sequence bisection.
- ADR 0004 / 0006 — tiers and actor naming the set names.
- ADR 0005 — children-as-ordered-list; ordering authority when multiple storage
  adapters are wired (ADR 0007 open question #3) applies unchanged.
