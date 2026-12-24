//! File-per-transition pattern for the E2E PBT.
//!
//! @pbt kind transition-dispatch
//! @pbt covers transition-enum-dispatch — declare_e2e_transitions! generated
//!   E2ETransition enum: variant union caps, hand-rolled trait match, strategy
//!   aggregator (RESTRICTED file — structural recommendations in
//!   docs/Testing/PBT-Audit-2026-07-16.md, not edited here).
//!
//! Each transition kind owns its data (a struct), generation strategy
//! (`holon_pbt_core::TransitionFactory<ReferenceState>`), and behaviour
//! (`holon_pbt_core::TransitionImpl<Ref, S>`, bound on fine-grained SUT caps).
//! The `declare_e2e_transitions!` macro generates the dispatch enum, the
//! `From<variant>` impls, the hand-rolled trait dispatch on the enum, the
//! `SqlBudget` dispatch, and the strategy aggregator.
//!
//! See `experiments/enum-dispatch-examples/pbt-state-machine/` for the
//! standalone proof-of-concept; this module ports that pattern into
//! the real PBT.
//!
//! ## Cross-PBT trait vocabulary
//!
//! Transitions implement the generic `holon_pbt_core::{TransitionFactory,
//! TransitionImpl}` traits (shared with the layout / editor-pure PBTs)
//! rather than a PBT-local trait. The enum dispatches them by a hand-rolled
//! `match` (a foreign generic trait can't be `enum_dispatch`ed). The
//! integration-test-only SQL budget is split into a separate
//! `transition_budgets::SqlBudget` trait so the shared behaviour trait stays
//! medium-agnostic.
//!
//! - There is no bundle trait. Each transition's `TransitionImpl` is bound on
//!   exactly the fine-grained SUT capability traits it drives (via
//!   `cap_transition!`); the `E2ETransition` enum's `TransitionImpl` is bound
//!   on the inlined union of every variant's caps (via
//!   `declare_e2e_transitions!`), so a variant narrowed to a single cap still
//!   satisfies it. The former coarse `SutHandle` view was deleted.

/// Per-variant weight multiplier read from the `HOLON_PBT_WEIGHTS`
/// environment variable. The macro `declare_e2e_transitions!` applies
/// this automatically to every arm of `aggregate_transitions`, so
/// individual variants don't need to wire it themselves.
///
/// Format: comma-separated `pattern:multiplier` pairs.
/// `pattern` is matched case-insensitively against the variant name.
/// Patterns may contain a single `*` glob for prefix / suffix /
/// contains matching.
///
/// Examples:
///
/// ```text
/// HOLON_PBT_WEIGHTS=Indent:200            # boost a single variant
/// HOLON_PBT_WEIGHTS=Indent:200,Outdent:200,ToggleState:200,Move*:100
/// HOLON_PBT_WEIGHTS=*Edit*:0,Click*:50    # silence one family, boost another
/// ```
///
/// When several patterns match a variant, the LAST one wins, so
/// `*:0,DenseProjectionEdit:100` silences everything except one variant.
/// Multiplier `0` removes the variant from the strategy entirely
/// (`weighted_generator` still computes its base weight, but
/// `Union::new_weighted` drops zero-weight arms). Multiplier defaults
/// to `1` for any variant not matched by any pattern. A malformed entry
/// panics rather than being skipped.
///
/// Why a single env var: previously each "interesting family"
/// (chord ops, navigation, edit) needed its own bespoke env var
/// wired into each variant's `weighted_generator`. The macro-applied
/// generic shim lets future verification work tune any subset
/// without touching transition source.
pub fn variant_weight_multiplier(variant_name: &'static str) -> u32 {
    use std::sync::OnceLock;

    static PARSED: OnceLock<Vec<(WeightPattern, u32)>> = OnceLock::new();
    let rules = PARSED.get_or_init(|| match std::env::var("HOLON_PBT_WEIGHTS") {
        Ok(raw) => parse_weight_spec(&raw),
        Err(_) => Vec::new(),
    });
    multiplier_for(rules, variant_name)
}

fn multiplier_for(rules: &[(WeightPattern, u32)], variant_name: &str) -> u32 {
    rules
        .iter()
        .rev()
        .find(|(pattern, _)| pattern.matches(variant_name))
        .map_or(1, |(_, mult)| *mult)
}

#[derive(Debug)]
enum WeightPattern {
    Exact(String),
    Prefix(String),
    Suffix(String),
    Contains(String),
    Star, // bare `*` → matches every variant
}

impl WeightPattern {
    fn matches(&self, name: &str) -> bool {
        let n = name.to_ascii_lowercase();
        match self {
            Self::Exact(s) => n == *s,
            Self::Prefix(s) => n.starts_with(s),
            Self::Suffix(s) => n.ends_with(s),
            Self::Contains(s) => n.contains(s),
            Self::Star => true,
        }
    }
}

fn parse_weight_spec(raw: &str) -> Vec<(WeightPattern, u32)> {
    let mut rules = Vec::new();
    for entry in raw.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let (pat_raw, mult_raw) = entry.split_once(':').unwrap_or_else(|| {
            panic!("HOLON_PBT_WEIGHTS entry '{entry}': expected `pattern:multiplier`")
        });
        let mult: u32 = mult_raw.trim().parse().unwrap_or_else(|e| {
            panic!("HOLON_PBT_WEIGHTS entry '{entry}': multiplier must be a u32: {e}")
        });
        let pat_lower = pat_raw.trim().to_ascii_lowercase();
        let pattern = if pat_lower == "*" {
            WeightPattern::Star
        } else if let Some(stripped) = pat_lower.strip_prefix('*') {
            if let Some(middle) = stripped.strip_suffix('*') {
                WeightPattern::Contains(middle.to_string())
            } else {
                WeightPattern::Suffix(stripped.to_string())
            }
        } else if let Some(stripped) = pat_lower.strip_suffix('*') {
            WeightPattern::Prefix(stripped.to_string())
        } else {
            WeightPattern::Exact(pat_lower)
        };
        rules.push((pattern, mult));
    }
    rules
}

/// `declare_e2e_transitions!` — the only central code in the file-
/// per-transition pattern.
///
/// Wraps `declarative_enum_dispatch::enum_dispatch!` (which generates
/// the trait, the enum, and the trait-for-enum dispatch impl using
/// only `macro_rules!` — no proc macros) and adds the proptest-state-
/// machine strategy aggregator.
///
/// Adding a transition = create the file + add one line to the call.
#[macro_export]
macro_rules! declare_e2e_transitions {
    (
        $vis:vis enum $enum_name:ident {
            $($variant:ident($ty:ty)),* $(,)?
        }
    ) => {
        #[derive(Clone, Debug, ::serde::Serialize, ::serde::Deserialize)]
        $vis enum $enum_name {
            $( $variant($ty) ),*
        }

        $(
            impl ::core::convert::From<$ty> for $enum_name {
                fn from(v: $ty) -> Self { $enum_name::$variant(v) }
            }
        )*

        // Dispatch the FOREIGN generic behaviour trait onto the enum by a
        // hand-rolled match (replaces `declarative_enum_dispatch`, which can
        // only define+dispatch its own local trait, not a foreign generic
        // one). Concrete-`S` dispatch: generic over `S` (bound on the inlined
        // union of every variant's fine-grained caps, below), so the SUT is
        // monomorphised (the runner passes `&mut E2ESut<V>`). This is what
        // lets each variant's `TransitionImpl<R, S>` impl narrow `S` to just
        // the one capability it needs — that narrower bound is implied by the
        // enum impl's union, so a variant bound on `S: SutEditorMirrorWrite`
        // still satisfies this enum impl.
        // Ref-side dispatch (S-independent): preconditions + apply_to_ref.
        impl ::holon_pbt_core::TransitionRef<$crate::pbt::reference_state::ReferenceState>
            for $enum_name {
            type Reason = ::holon_pbt_core::validation::Reason;

            fn preconditions(
                &self,
                state: &$crate::pbt::reference_state::ReferenceState,
            ) -> ::validated::Validated<(), ::holon_pbt_core::validation::Reason> {
                if let fail @ ::validated::Validated::Fail(_) =
                    state.copies_window_gate(self.variant_name())
                {
                    return fail;
                }
                match self {
                    $( $enum_name::$variant(v) => <$ty as ::holon_pbt_core::TransitionRef<
                        $crate::pbt::reference_state::ReferenceState,
                    >>::preconditions(v, state), )*
                }
            }

            fn apply_to_ref(&self, state: &mut $crate::pbt::reference_state::ReferenceState) {
                // Atom-count recorder: opens the tick so every shadow
                // write site inside this apply is attributed to this kind.
                ::holon_loro_testing::atom_counts::begin_ref_transition(self.variant_name());
                let before: ::std::collections::BTreeSet<::holon_api::EntityUri> =
                    state.domain.block_state.blocks.keys().cloned().collect();
                let copies_before = state.snapshot_copies();
                // The shape gate refuses a Holon-side write that leaves a
                // decision broken; the model refuses it the same way.
                let snapshot = $crate::pbt::shape_state::before_step(self.variant_name(), state);
                match self {
                    $( $enum_name::$variant(v) => <$ty as ::holon_pbt_core::TransitionRef<
                        $crate::pbt::reference_state::ReferenceState,
                    >>::apply_to_ref(v, state), )*
                }
                state.domain.block_state.settle_typed_through_keyword();
                $crate::pbt::shape_state::after_step(snapshot, state);
                state.follow_copies(copies_before);
                state.record_removed_blocks(before);
                // E-solid shadow-mesh centralized primary catch-up: after every
                // ref transition, mirror the ref block map into the shadow
                // primary at the SUT's fed Lamport height. One site covers all
                // machines dispatching this enum; a variant the mirror misses
                // self-heals at the next catch-up. No-op until the mesh exists.
                state.shadow_catch_up_primary();
            }
        }

        // SUT-side dispatch (concrete-`S`): apply_to_sut. Generic over `S`
        // bound on the inlined union (below) of every variant's fine-grained
        // caps; a variant may narrow `S` to just the cap it needs and still
        // satisfy this union. The union is spelled out explicitly here rather
        // than behind a single `SutHandle` supertrait bundle (which was
        // deleted), so adding a cap to one variant surfaces as one `+ Sut…`
        // line here — the single place the enum's cap requirements live.
        #[allow(async_fn_in_trait)]
        impl<S: ::holon_pbt_core::capabilities::SutEditorMirrorWrite
            + ::holon_pbt_core::capabilities::SutBlockTreeWrite
            + ::holon_pbt_core::capabilities::SutEdgeFieldWrite
            + ::holon_pbt_core::capabilities::SutLoro
            + ::holon_pbt_core::capabilities::SutFocusWrite
            + ::holon_pbt_core::capabilities::SutNavHistoryWrite
            + ::holon_pbt_core::capabilities::SutWatchRegister
            + ::holon_pbt_core::capabilities::SutViewControl
            + ::holon_pbt_core::capabilities::SutMcpEmit
            + ::holon_pbt_core::capabilities::SutDenseTools
            + ::holon_pbt_core::capabilities::SutHistoryWrite
            + ::holon_pbt_core::capabilities::SutNavHistoryDrive
            + ::holon_pbt_core::capabilities::SutBlockInteract
            + ::holon_frontend::pbt_caps::SutArrowNavigate
            + ::holon_pbt_core::capabilities::SutMutate
            + ::holon_pbt_core::capabilities::SutSeamMutate
            + ::holon_pbt_core::capabilities::SutWriteFaults
            + ::holon_pbt_core::capabilities::SutBlockCreate
            + ::holon_pbt_core::capabilities::SutTemplateInstantiate
            + ::holon_pbt_core::capabilities::SutBlockToPage
            + ::holon_pbt_core::capabilities::SutRehomeEntity
            + ::holon_pbt_core::capabilities::SutPageIdentity
            + ::holon_pbt_core::capabilities::SutClockAdvance
            + ::holon_pbt_core::capabilities::SutFixtureFs
            + ::holon_pbt_core::capabilities::SutAppLifecycle
            + ::holon_pbt_core::capabilities::SutDispatchHold
            + ::holon_pbt_core::capabilities::SutTwoInstance
            + ::holon_pbt_core::capabilities::SutEntityTypeRegister
            + ::holon_pbt_core::capabilities::SutTypedEntity
            + ::holon_pbt_core::capabilities::SutTypedEntityWrite
            + ::holon_pbt_core::capabilities::SutRemoteListSync
            + ::holon_pbt_core::capabilities::SutIntegrationConnect
            + ::holon_pbt_core::capabilities::SutSearch
            + ::holon_pbt_core::capabilities::SutFullSync
            + ::holon_pbt_core::capabilities::SutRebuildViews
            + ::holon_pbt_core::capabilities::SutReadOnlyEditAttempt
            + ::holon_pbt_core::capabilities::SutShapeEdit
            + ::holon_pbt_core::capabilities::SutUnschemedIdDispatch
            + ::holon_pbt_core::capabilities::SutCyclicPlaceAttempt
            + ::holon_pbt_core::capabilities::SutPrivateFieldWriteAttempt
            + $crate::pbt::transitions::apply_mutation::SutApplyMutation
            + $crate::pbt::transitions::start_app::SutBootWatches
            + $crate::pbt::composed::two_instance::SutPairSides>
            ::holon_pbt_core::TransitionImpl<
                $crate::pbt::reference_state::ReferenceState,
                S,
            > for $enum_name {
            async fn apply_to_sut(
                &self,
                state: &$crate::pbt::reference_state::ReferenceState,
                sut: &mut S,
            ) {
                $crate::pbt::shape_state::arm(state.shape.step_refusal());
                match self {
                    $( $enum_name::$variant(v) => <$ty as ::holon_pbt_core::TransitionImpl<
                        $crate::pbt::reference_state::ReferenceState,
                        S,
                    >>::apply_to_sut(v, state, sut).await, )*
                }
                $crate::pbt::shape_state::arm(None);
            }
        }

        #[cfg(feature = "otel-testing")]
        impl $crate::pbt::transition_budgets::SqlBudget for $enum_name {
            fn expected_sql<R: ::holon_pbt_core::capabilities::RefSqlCardinality>(
                &self,
                state: &R,
            ) -> $crate::pbt::transition_budgets::ExpectedSql {
                match self {
                    $( $enum_name::$variant(v) =>
                        <$ty as $crate::pbt::transition_budgets::SqlBudget>::expected_sql(v, state), )*
                }
            }
        }

        impl $enum_name {
            /// Every variant name, in declaration order — the KIND ALPHABET.
            /// The composed harness's interleaving mask parses against this, so
            /// a mask naming a kind that does not exist fails loud instead of
            /// silently arming nothing.
            pub const VARIANT_NAMES: &'static [&'static str] =
                &[ $( stringify!($variant) ),* ];

            /// Variant name for trace logging and Markov-weighting in
            /// generators that bias on the previous transition kind.
            pub fn variant_name(&self) -> &'static str {
                match self {
                    $( Self::$variant(_) => stringify!($variant), )*
                }
            }

            /// Value-level mirror of the type-level `TransitionFactory::required_wiring`
            /// gate used in `aggregate_transitions`. Needed at replay time so the
            /// shared engine (`stepper::run_sequence`) can decide, per concrete
            /// transition, whether a subset's wiring gates it out — turning it into
            /// a deterministic `SkippedByGating` no-op rather than re-deriving the
            /// alphabet (ADR 0009 §4).
            pub fn required_wiring(&self) -> ::holon_pbt_core::RequiredWiring {
                match self {
                    $( Self::$variant(_) => <$ty as ::holon_pbt_core::TransitionFactory<
                        $crate::pbt::reference_state::ReferenceState,
                    >>::required_wiring(), )*
                }
            }

            /// Value-level mirror of `TransitionFactory::required_caps` — the cap-analog
            /// of [`required_wiring`](Self::required_wiring), consumed at replay time so
            /// `stepper::run_sequence` can gate a concrete transition against a composed
            /// SUT's `cap_set` exactly as generation does (PCG-2).
            pub fn required_caps(&self) -> Vec<::holon_pbt_core::composition::CapId> {
                match self {
                    $( Self::$variant(_) => <$ty as ::holon_pbt_core::TransitionFactory<
                        $crate::pbt::reference_state::ReferenceState,
                    >>::required_caps(), )*
                }
            }

            /// The step this transition writes as, plus a docstring when its
            /// payload is a document.
            ///
            /// Rendering RE-PARSES its own output and compares serde values: a
            /// value the template cannot express (a field pinned by
            /// `#[step_default]` holding some other value) fails here, at record
            /// time, instead of being silently narrowed on replay.
            pub fn render_step(&self) -> ::holon_pbt_core::step_vocabulary::RenderedStep {
                use ::holon_pbt_core::step_vocabulary::StepVocabulary;
                let rendered = match self {
                    $( Self::$variant(v) => <$ty as StepVocabulary>::render_step(v), )*
                };
                let mine = ::holon_pbt_core::step_vocabulary::comparable_step_value(
                    match self {
                        $( Self::$variant(v) => <$ty as StepVocabulary>::step_json(v), )*
                    },
                );
                let round_tripped = Self::parse_step(&rendered.text, rendered.docstring.as_deref())
                    .unwrap_or_else(|e| panic!(
                        "{} rendered the step {:?}, which does not parse back: {e}",
                        self.variant_name(), rendered.text,
                    ));
                let theirs = ::holon_pbt_core::step_vocabulary::comparable_step_value(
                    match &round_tripped {
                        $( Self::$variant(v) => <$ty as StepVocabulary>::step_json(v), )*
                    },
                );
                assert_eq!(
                    mine, theirs,
                    "{} rendered the step {:?}, which parses back to a DIFFERENT value — \
                     the template cannot express this value (a #[step_default] field holds a \
                     non-default value?)",
                    self.variant_name(), rendered.text,
                );
                rendered
            }

            /// Resolve one Gherkin step to exactly one transition. Zero matches
            /// and several matches are both hard errors — never a guess.
            ///
            /// KNOWN SHARPNESS, for whoever adds a template here: a variant
            /// whose template structurally matches the step but whose FIELDS
            /// then fail to parse aborts the whole resolution (the `?` below),
            /// even if another variant would have accepted the step. No pair in
            /// today's catalog can reach that (the registration ambiguity check
            /// keeps skeletons apart), but a new template that overlaps an
            /// existing skeleton would turn a wrong-field error into a
            /// "no transition" for a step that IS spelled correctly. Keep
            /// skeletons distinct rather than relying on field parsing to
            /// disambiguate.
            pub fn parse_step(
                text: &str,
                docstring: ::core::option::Option<&str>,
            ) -> ::core::result::Result<Self, ::std::string::String> {
                use ::holon_pbt_core::step_vocabulary::StepVocabulary;
                let mut matched: ::std::vec::Vec<(&'static str, Self)> = ::std::vec::Vec::new();
                $(
                    if let ::core::option::Option::Some(v) =
                        <$ty as StepVocabulary>::parse_step(text, docstring)
                            .map_err(|e| format!(
                                "step {text:?} matches the {} template but its fields do not \
                                 parse: {e}",
                                stringify!($variant),
                            ))?
                    {
                        matched.push((stringify!($variant), Self::$variant(v)));
                    }
                )*
                match matched.len() {
                    1 => ::core::result::Result::Ok(matched.pop().unwrap().1),
                    0 => ::core::result::Result::Err(format!(
                        "no step template describes {text:?}"
                    )),
                    _ => ::core::result::Result::Err(format!(
                        "step {text:?} is AMBIGUOUS — it is described by {:?}",
                        matched.iter().map(|(n, _)| *n).collect::<::std::vec::Vec<_>>(),
                    )),
                }
            }

            /// `(variant, template)` for every declared step — the input to the
            /// registration-time ambiguity refusal.
            pub fn step_catalog() -> ::std::vec::Vec<(&'static str, &'static str)> {
                use ::holon_pbt_core::step_vocabulary::StepVocabulary;
                ::std::vec![ $((
                    stringify!($variant),
                    <$ty as StepVocabulary>::TEMPLATE,
                )),* ]
            }

            /// Every variant's example values — what the catalog-wide
            /// round-trip property draws from.
            pub fn step_catalog_examples() -> ::std::vec::Vec<Self> {
                use ::holon_pbt_core::step_vocabulary::StepVocabulary;
                let mut out = ::std::vec::Vec::new();
                $(
                    out.extend(
                        <$ty as StepVocabulary>::step_examples()
                            .into_iter()
                            .map(Self::$variant),
                    );
                )*
                out
            }

            /// Registration-time refusal: structurally ambiguous templates, and
            /// any struct whose serde key set drifted from its declared fields.
            pub fn check_step_vocabulary() -> ::core::result::Result<(), ::std::string::String> {
                use ::holon_pbt_core::step_vocabulary::StepVocabulary;
                ::holon_pbt_core::step_vocabulary::check_template_ambiguity(&Self::step_catalog())?;
                $(
                    {
                        let examples = <$ty as StepVocabulary>::step_examples();
                        let example = examples.first().ok_or_else(|| format!(
                            "{}: step_examples() is empty — the round-trip property would be \
                             vacuous for it",
                            stringify!($variant),
                        ))?;
                        ::holon_pbt_core::step_vocabulary::check_field_coverage(
                            stringify!($variant),
                            <$ty as StepVocabulary>::TEMPLATE,
                            <$ty as StepVocabulary>::field_names(),
                            &<$ty as StepVocabulary>::step_json(example),
                        )?;
                    }
                )*
                ::core::result::Result::Ok(())
            }
        }

        $vis fn aggregate_transitions(
            state: &$crate::pbt::reference_state::ReferenceState,
        ) -> ::proptest::strategy::BoxedStrategy<$enum_name> {
            use ::proptest::strategy::{Strategy, Union};

            let arms = transition_arms(state);
            assert!(
                !arms.is_empty(),
                "declare_e2e_transitions!: no transition applicable in state {state:?} \
                 — at least one variant must be unconditionally enabled."
            );
            Union::new_weighted(arms.into_iter().map(|(_, weight, arm)| (weight, arm)).collect())
                .boxed()
        }

        /// The weighted arms `aggregate_transitions` draws from, named, in
        /// declaration order.
        $vis fn transition_arms(
            state: &$crate::pbt::reference_state::ReferenceState,
        ) -> ::std::vec::Vec<(
            &'static str,
            u32,
            ::proptest::strategy::BoxedStrategy<$enum_name>,
        )> {
            use $crate::pbt::transition_dispatch::variant_weight_multiplier;

            // The block-interaction generators each enumerate every block and
            // ask whether the main panel renders it. Walking the rendered set
            // per candidate makes one alphabet O(blocks² × depth); holding it
            // for this call makes it O(blocks). `state` is borrowed, so
            // nothing can mutate it under the hold.
            let _rendered_set = state.hold_rendered_set();

            let mut arms = ::std::vec::Vec::new();

            $(
                // ADR 0007 item 3: derive the alphabet from the manifest.
                // A variant whose `RequiredWiring` the active wiring doesn't
                // satisfy is structurally absent — not even offered to the
                // generator (the dynamic `weighted_generator` would Fail it
                // anyway, but the manifest gate makes the exclusion explicit
                // and reason-free).
                let promised = <$ty as ::holon_pbt_core::TransitionFactory<
                    $crate::pbt::reference_state::ReferenceState,
                >>::required_wiring()
                    .satisfied_by(&state.harness.wiring)
                    && state.caps_available(&<$ty as ::holon_pbt_core::TransitionFactory<
                        $crate::pbt::reference_state::ReferenceState,
                    >>::required_caps());
                // The promise `inv-alphabet-coverage` judges: admitted by the
                // manifest, so the run owes evidence it is drawable.
                if promised {
                    $crate::pbt::alphabet_coverage::note_promised(stringify!($variant));
                }
                if promised
                    // Absent, not rejected, while the model describes no such
                    // step (a block on disk in two files).
                    && state.copies_window_gate(stringify!($variant)).is_good()
                {
                    // Per-variant arm built by the shared `holon_pbt_core::weighted_arm`
                    // helper (one aggregation path across every PBT). The
                    // `HOLON_PBT_WEIGHTS` multiplier is applied there; `0` removes
                    // the variant (`Good(None)`), and rejections come back as
                    // `Fail(reasons)` for `record_rejection` to account.
                    match ::holon_pbt_core::weighted_arm::<_, $ty, $enum_name>(
                        state,
                        variant_weight_multiplier(stringify!($variant)),
                        |v| $enum_name::from(v),
                    ) {
                        ::validated::Validated::Good(Some((weight, arm))) => {
                            $crate::pbt::alphabet_coverage::note_offered(stringify!($variant));
                            arms.push((stringify!($variant), weight, arm))
                        }
                        ::validated::Validated::Good(None) => {}
                        ::validated::Validated::Fail(reasons) => {
                            $crate::pbt::alphabet_coverage::note_declined(
                                stringify!($variant),
                                &reasons,
                            );
                            ::holon_pbt_core::validation::record_rejection(
                                stringify!($variant),
                                &reasons,
                            );
                        }
                    }
                }
            )*
            arms
        }

        /// Every declared variant's drawability gate: `(name, required_wiring,
        /// required_caps)` — the SAME two conditions `aggregate_transitions` checks
        /// to admit a variant into a wiring's alphabet. Macro-generated from the one
        /// variant list, so a NEW variant is covered automatically and cannot drift.
        /// Consumed by the non-vacuity guard, which asserts each gate is satisfiable
        /// by at least one shipped (blessed) composition.
        $vis fn all_transition_gates() -> ::std::vec::Vec<(
            &'static str,
            ::holon_pbt_core::RequiredWiring,
            ::std::vec::Vec<::holon_pbt_core::composition::CapId>,
        )> {
            ::std::vec![ $((
                stringify!($variant),
                <$ty as ::holon_pbt_core::TransitionFactory<
                    $crate::pbt::reference_state::ReferenceState,
                >>::required_wiring(),
                <$ty as ::holon_pbt_core::TransitionFactory<
                    $crate::pbt::reference_state::ReferenceState,
                >>::required_caps(),
            )),* ]
        }

        /// Every declared variant whose `weighted_generator` declines `state`
        /// with nothing but `ReasonClass::NotDrawnHere` reasons. Those reasons
        /// are returned by generators that never bind the state, so one state
        /// decides the whole set. Macro-generated from the one variant list, so
        /// a variant that joins or leaves the set is a visible test diff
        /// (`alphabet_coverage`: the set must equal `EXPECTED_ABSENT`).
        $vis fn kinds_declining_by_construction(
            state: &$crate::pbt::reference_state::ReferenceState,
        ) -> ::std::vec::Vec<&'static str> {
            let mut names: ::std::vec::Vec<&'static str> = ::std::vec::Vec::new();
            $(
                if let ::validated::Validated::Fail(reasons) =
                    <$ty as ::holon_pbt_core::TransitionFactory<
                        $crate::pbt::reference_state::ReferenceState,
                    >>::weighted_generator(state)
                {
                    if reasons.iter().all(|r| {
                        ::holon_pbt_core::validation::Reason::class(r)
                            == ::holon_pbt_core::validation::ReasonClass::NotDrawnHere
                    }) {
                        names.push(stringify!($variant));
                    }
                }
            )*
            names
        }
    };
}

#[cfg(test)]
mod weight_spec_tests {
    use super::*;

    #[test]
    fn a_later_rule_overrides_a_leading_star() {
        let rules = parse_weight_spec("*:0,DenseProjectionEdit:100");
        assert_eq!(multiplier_for(&rules, "DenseProjectionEdit"), 100);
        assert_eq!(multiplier_for(&rules, "SplitBlock"), 0);
    }
}

/// Confined proof that the generic-over-`R` `cap_transition!` arm expands and
/// type-checks. An *uninvoked* macro arm is unchecked, so this dummy transition
/// exercises it (generic `R` bound + `sql_budget:` clause) WITHOUT touching any
/// real transition file. Asserts `declared_caps()` single-sources the cap and,
/// under `otel-testing`, that the `sql_budget:` clause emits a working generic
/// `SqlBudget::expected_sql`.
#[cfg(test)]
mod cap_transition_generic_arm_selftest {
    use ::holon_pbt_core::capabilities::RefBlockTree;
    use ::holon_pbt_core::capabilities::SutBlockTreeWrite;
    use ::holon_pbt_core::composition::CapId;

    #[derive(Clone, Debug)]
    struct DummyGenericTransition;

    crate::cap_transition! {
        DummyGenericTransition: SutBlockTreeWrite,
        where R: [RefBlockTree],
        |_me, _state, _sut| { /* generic over R + S: SutBlockTreeWrite; body unused */ }
        sql_budget: |_me, state| {
            crate::pbt::transition_budgets::ExpectedSql {
                reads: state.block_count() + 10,
                writes: 2,
                ddl: 0,
                tolerance: 1,
            }
        }
    }

    #[test]
    fn declared_caps_single_sources_the_cap() {
        assert_eq!(
            DummyGenericTransition::declared_caps(),
            vec![CapId::of::<dyn SutBlockTreeWrite>()],
        );
    }

    #[cfg(feature = "otel-testing")]
    #[test]
    fn sql_budget_clause_emits_generic_expected_sql() {
        use ::holon_pbt_core::capabilities::RefSqlCardinality;

        use crate::pbt::transition_budgets::SqlBudget;

        struct DummyRef;
        impl RefSqlCardinality for DummyRef {
            fn block_count(&self) -> usize {
                3
            }
            fn document_count(&self) -> usize {
                1
            }
            fn active_watch_count(&self) -> usize {
                0
            }
            fn last_navigate_first_visit(&self) -> bool {
                false
            }
            fn last_open_tab_activated(&self) -> bool {
                false
            }
            fn last_open_tab_rerenders(
                &self,
            ) -> (
                holon_pbt_core::budget::FocusRerender,
                holon_pbt_core::budget::FocusRerender,
            ) {
                (
                    holon_pbt_core::budget::FocusRerender::None,
                    holon_pbt_core::budget::FocusRerender::None,
                )
            }
            fn last_open_tab_caret_seat(&self) -> holon_pbt_core::budget::CaretSeat {
                holon_pbt_core::budget::CaretSeat::Fresh
            }
            fn last_keystroke_created_its_target(&self) -> bool {
                false
            }
            fn content_writes_reach_sql(&self) -> bool {
                false
            }
            fn last_draw_promoted(&self) -> bool {
                false
            }
            fn last_backspace_joins(&self) -> usize {
                0
            }
        }

        let sql = DummyGenericTransition.expected_sql(&DummyRef);
        assert_eq!(sql.reads, 13); // block_count (3) + 10
        assert_eq!(sql.writes, 2);
        assert_eq!(sql.ddl, 0);
        assert_eq!(sql.tolerance, 1);
    }
}
