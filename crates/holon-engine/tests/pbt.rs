use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;

use chrono::DateTime;
use chrono::Utc;
use holon_engine::Marking;
use holon_engine::NetDef;
use holon_engine::TokenState;
use holon_engine::arc::CreateArc;
use holon_engine::arc::InputArc;
use holon_engine::arc::OutputArc;
use holon_engine::engine::Binding;
use holon_engine::engine::Engine;
use holon_engine::guard::RhaiEvaluator;
use holon_engine::objective;
use holon_engine::value::Value;
use holon_engine::yaml::history::Event;
use holon_engine::yaml::history::History;
use holon_engine::yaml::net::ObjectiveDef;
use holon_engine::yaml::net::YamlNet;
use holon_engine::yaml::net::YamlNetFile;
use holon_engine::yaml::net::YamlTransition;
use holon_engine::yaml::state::YamlMarking;
use holon_engine::yaml::state::YamlToken;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use crate::engine_semantics::marking;
use crate::engine_semantics::net_from_yaml;

const TOKEN_TYPES: &[&str] = &["person", "document", "asset", "monetary"];
const STATUSES: &[&str] = &["active", "pending", "done", "available", "missing"];

fn arb_token(id: String) -> impl Strategy<Value = YamlToken> {
    let type_strategy = proptest::sample::select(TOKEN_TYPES);
    let status_strategy = proptest::sample::select(STATUSES);
    (
        type_strategy,
        status_strategy,
        proptest::collection::btree_map(
            // Prefixed so a generated attribute name can never collide with a
            // Rhai keyword (e.g. `for`, `nil`), which would make `tok.<name>`
            // in the generated objective fail to compile.
            "[a-z]{3,6}".prop_map(|s| format!("attr_{s}")),
            -10.0f64..10.0,
            0..3,
        ),
    )
        .prop_map(move |(token_type, status, float_attrs)| {
            let mut attributes = BTreeMap::new();
            attributes.insert("status".to_string(), Value::String(status.to_string()));
            for (k, v) in float_attrs {
                attributes.insert(k, Value::Float(v));
            }
            YamlToken {
                name: id.clone(),
                token_type: token_type.to_string(),
                attributes,
            }
        })
}

fn arb_value() -> impl Strategy<Value = Value> {
    prop_oneof![
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::Int),
        (proptest::num::f64::NORMAL | proptest::num::f64::ZERO | proptest::num::f64::SUBNORMAL)
            .prop_map(Value::Float),
        ".*".prop_map(Value::String),
        Just(Value::Null),
    ]
}

/// How the create arcs of a transition name their tokens. `Existing` and
/// `Consumed` are about the first arc; the position is taken modulo the number
/// of tokens.
#[derive(Clone, Copy, Debug)]
enum CreatedIds {
    NewPerStep,
    Constant,
    Existing(usize),
    Consumed,
    Equal,
}

fn arb_created_ids() -> impl Strategy<Value = CreatedIds> {
    prop_oneof![
        6 => Just(CreatedIds::NewPerStep),
        2 => Just(CreatedIds::Constant),
        1 => (0..5usize).prop_map(CreatedIds::Existing),
        2 => Just(CreatedIds::Consumed),
        2 => Just(CreatedIds::Equal),
    ]
}

const PER_STEP: &str = " + step.n";

/// The ids that firing `binding` at `step` would create a second time, each
/// with the reason, read from the text of the `id_expr`s.
fn double_created_ids(
    net: &YamlNet,
    marking: &YamlMarking,
    binding: &Binding,
    step: usize,
) -> Vec<(&'static str, String)> {
    let transition = net.transition(&binding.transition_id).unwrap();
    let consumed: BTreeSet<&str> = transition
        .inputs
        .iter()
        .filter(|i| i.consume)
        .map(|i| binding.token_bindings[&i.bind].as_str())
        .collect();
    let mut created = BTreeSet::new();
    let mut doubles = Vec::new();
    for arc in &transition.creates {
        let source = arc.id_expr.to_string();
        let id = match source.strip_suffix(PER_STEP) {
            Some(prefix) => format!("{}{step}", prefix.trim_matches('"')),
            None => source.trim_matches('"').to_string(),
        };
        if consumed.contains(id.as_str()) {
            doubles.push(("created id is a consumed token", id));
        } else if marking.token(&id).is_some() {
            doubles.push(("created id is in the marking", id));
        } else if !created.insert(id.clone()) {
            doubles.push(("two created ids are equal", id));
        }
    }
    doubles
}

fn arb_transition(
    name: String,
    token_ids: Vec<String>,
    token_types: Vec<String>,
) -> impl Strategy<Value = YamlTransition> {
    assert!(!token_ids.is_empty());

    let n_inputs = 1..=token_ids.len().min(2);
    n_inputs
        .prop_flat_map(move |n| {
            let ti = token_ids.clone();
            let tt = token_types.clone();
            proptest::sample::subsequence((0..ti.len()).collect::<Vec<_>>(), n).prop_flat_map(
                move |selected_indices| {
                    let ti2 = ti.clone();
                    let tt2 = tt.clone();
                    let si = selected_indices.clone();
                    let n = si.len();
                    let status_strats: Vec<_> = si
                        .iter()
                        .map(|_| proptest::sample::select(STATUSES))
                        .collect();
                    let consume_strats: Vec<_> = (0..n).map(|_| proptest::bool::ANY).collect();
                    let postcond_strats: Vec<_> = (0..n)
                        .map(|_| proptest::option::of(proptest::sample::select(STATUSES)))
                        .collect();
                    // true = a shared `$status` placeholder, which unifies
                    // across the transition's arcs; false = exact match.
                    let precond_style_strats: Vec<_> =
                        (0..n).map(|_| proptest::bool::ANY).collect();
                    let n_creates = 0..=2usize;
                    (
                        Just(si),
                        Just(ti2),
                        Just(tt2),
                        status_strats,
                        consume_strats,
                        postcond_strats,
                        precond_style_strats,
                        arb_whole_minutes(),
                        n_creates,
                        arb_created_ids(),
                    )
                },
            )
        })
        .prop_map(
            move |(
                selected_indices,
                token_ids,
                token_types,
                statuses,
                consumes,
                postconds,
                placeholder_styles,
                duration,
                n_creates,
                created_ids,
            )| {
                let mut inputs = Vec::new();
                let mut outputs = Vec::new();
                for (i, &idx) in selected_indices.iter().enumerate() {
                    let spec = if placeholder_styles[i] {
                        "$status"
                    } else {
                        statuses[i]
                    };
                    let mut precond = BTreeMap::new();
                    precond.insert(
                        "status".to_string(),
                        spec.parse().expect("generated precond spec is valid"),
                    );
                    let consume = consumes[i];
                    inputs.push(InputArc {
                        bind: token_ids[idx].clone(),
                        token_type: token_types[idx].clone(),
                        precond,
                        consume,
                    });
                    let mut postcond = BTreeMap::new();
                    if let Some(post_status) = &postconds[i] {
                        postcond.insert(
                            "status".to_string(),
                            format!("\"{}\"", post_status).parse().unwrap(),
                        );
                    }
                    if !consume {
                        outputs.push(OutputArc {
                            from: token_ids[idx].clone(),
                            postcond,
                        });
                    }
                }

                let all_types: Vec<&str> =
                    token_types.iter().map(|s: &String| s.as_str()).collect();
                let creates: Vec<CreateArc> = (0..n_creates)
                    .map(|i| {
                        let tt = all_types[i % all_types.len()].to_string();
                        let consumed = inputs.iter().find(|input| input.consume);
                        let id_expr = match (created_ids, consumed) {
                            (CreatedIds::Constant, _) => format!("\"created-{name}-{i}\""),
                            (CreatedIds::Equal, _) => format!("\"created-{name}\""),
                            (CreatedIds::Existing(t), _) if i == 0 => {
                                format!("\"{}\"", token_ids[t % token_ids.len()])
                            }
                            (CreatedIds::Consumed, Some(input)) if i == 0 => {
                                format!("\"{}\"", input.bind)
                            }
                            _ => format!("\"created-{name}-{i}-\"{PER_STEP}"),
                        };
                        CreateArc {
                            id_expr: id_expr.parse().unwrap(),
                            token_type: tt,
                            attrs: BTreeMap::from([(
                                "status".to_string(),
                                holon_engine::AttrInit::Expr("\"new\"".parse().unwrap()),
                            )]),
                        }
                    })
                    .collect();

                YamlTransition {
                    name: name.clone(),
                    inputs,
                    outputs,
                    creates,
                    duration: duration.try_into().unwrap(),
                }
            },
        )
}

/// Attribute that every token of a `RankCase` holds as 1.0. An output arc can
/// set it to 0.0, which turns a division by it non-finite.
const FUSE: &str = "fuse";

#[derive(Clone, Copy, Debug)]
enum NonFinite {
    Nan,
    Infinite,
    NegativeInfinite,
}

impl NonFinite {
    fn numerator(self) -> &'static str {
        match self {
            NonFinite::Nan => "0.0",
            NonFinite::Infinite => "1.0",
            NonFinite::NegativeInfinite => "-1.0",
        }
    }

    fn text(self) -> &'static str {
        match self {
            NonFinite::Nan => "NaN",
            NonFinite::Infinite => "inf",
            NonFinite::NegativeInfinite => "-inf",
        }
    }
}

/// Token positions are taken modulo the number of tokens of the case.
#[derive(Clone, Copy, Debug)]
enum Objective {
    Finite,
    NonFinite(NonFinite),
    NonFiniteOnceBlown(NonFinite, usize),
}

#[derive(Clone, Copy, Debug)]
enum Constraint {
    True,
    False,
    UnknownName,
    ReadsToken(usize),
}

const NON_FINITE: [NonFinite; 3] = [
    NonFinite::Nan,
    NonFinite::Infinite,
    NonFinite::NegativeInfinite,
];

fn arb_objective() -> impl Strategy<Value = Objective> {
    // NaN has a kind of its own, the two infinities share one.
    let non_finite = || {
        prop_oneof![
            Just(NonFinite::Nan),
            proptest::sample::select(&NON_FINITE[1..]),
        ]
    };
    prop_oneof![
        2 => Just(Objective::Finite),
        1 => non_finite().prop_map(Objective::NonFinite),
        5 => (non_finite(), 0..5usize)
            .prop_map(|(value, token)| Objective::NonFiniteOnceBlown(value, token)),
    ]
}

fn arb_constraints() -> impl Strategy<Value = Vec<Constraint>> {
    let constraint = prop_oneof![
        3 => Just(Constraint::True),
        3 => Just(Constraint::False),
        1 => Just(Constraint::UnknownName),
        3 => (0..5usize).prop_map(Constraint::ReadsToken),
    ];
    proptest::collection::vec(constraint, 0..3)
}

/// A net and marking together with what its objective and constraints read,
/// from which the demanded result of `rank` follows without evaluating them.
#[derive(Clone, Debug)]
struct RankCase {
    net: YamlNet,
    marking: YamlMarking,
    objective: Objective,
    objective_reads: BTreeSet<String>,
    constraints: Vec<Constraint>,
}

/// One reason for which `rank` may refuse a case: the error holds all `texts`.
#[derive(Debug)]
struct Refusal {
    kind: &'static str,
    texts: Vec<String>,
}

const KINDS: [&str; 13] = [
    "ranked",
    "constraint false",
    "objective NaN",
    "objective infinite",
    "objective NaN after firing",
    "objective infinite after firing",
    "objective reads a consumed token",
    "constraint names an unknown token",
    "constraint reads a consumed token",
    "no transition enabled",
    "created id is a consumed token",
    "created id is in the marking",
    "two created ids are equal",
];

impl RankCase {
    fn new(
        transitions: Vec<YamlTransition>,
        mut tokens: Vec<YamlToken>,
        finite_objective: &str,
        mut objective_reads: BTreeSet<String>,
        objective: Objective,
        constraints: Vec<Constraint>,
    ) -> Self {
        for token in &mut tokens {
            token.attributes.insert(FUSE.to_string(), Value::Float(1.0));
        }
        let name = |i: usize| tokens[i % tokens.len()].name.clone();
        let expr = match objective {
            Objective::Finite => finite_objective.to_string(),
            Objective::NonFinite(value) => {
                format!("{finite_objective} + {} / 0.0", value.numerator())
            }
            Objective::NonFiniteOnceBlown(value, i) => {
                objective_reads.insert(name(i));
                format!(
                    "{finite_objective} + {} / {}.{FUSE}",
                    value.numerator(),
                    name(i)
                )
            }
        };
        let sources = constraints
            .iter()
            .map(|c| match c {
                Constraint::True => "1 < 2".to_string(),
                Constraint::False => "2 < 1".to_string(),
                Constraint::UnknownName => "ghost.x > 0.0".to_string(),
                Constraint::ReadsToken(i) => format!("{}.{FUSE} >= 0.0", name(*i)),
            })
            .collect();
        let net = YamlNet::new(
            transitions,
            ObjectiveDef {
                expr,
                constraints: sources,
                discount_rate: 0.0,
            },
        )
        .expect("generated net should compile");
        RankCase {
            net,
            marking: YamlMarking {
                clock: DateTime::from_timestamp(1_000_000, 0).unwrap(),
                tokens,
            },
            objective,
            objective_reads,
            constraints,
        }
    }

    fn token_name(&self, i: usize) -> &str {
        &self.marking.tokens[i % self.marking.tokens.len()].name
    }

    /// The refusals in the marking of the case, or in the one that firing
    /// `fired` leaves.
    fn refusals(&self, fired: Option<&Binding>) -> Vec<Refusal> {
        let mut consumed = BTreeSet::new();
        let mut blown = BTreeSet::new();
        let mut texts = Vec::new();
        if let Some(binding) = fired {
            let t = self.net.transition(&binding.transition_id).unwrap();
            for input in t.inputs.iter().filter(|i| i.consume) {
                consumed.insert(binding.token_bindings[&input.bind].as_str());
            }
            for out in t.outputs.iter().filter(|o| o.postcond.contains_key(FUSE)) {
                blown.insert(binding.token_bindings[&out.from].as_str());
            }
            texts.push(format!("'{}'", binding.transition_id));
        }
        let refusal = |kind, more: &[&str]| Refusal {
            kind,
            texts: texts
                .iter()
                .cloned()
                .chain(more.iter().map(|t| t.to_string()))
                .collect(),
        };

        if let Some(binding) = fired {
            let doubles = double_created_ids(&self.net, &self.marking, binding, 1);
            if !doubles.is_empty() {
                return doubles
                    .into_iter()
                    .map(|(kind, id)| refusal(kind, &[&format!("'{id}'")]))
                    .collect();
            }
        }

        let mut refusals = Vec::new();
        let expr = self.net.objective_expr().source.as_str();
        if self
            .objective_reads
            .iter()
            .any(|t| consumed.contains(t.as_str()))
        {
            refusals.push(refusal(
                "objective reads a consumed token",
                &["Variable not found"],
            ));
        } else {
            match self.objective {
                Objective::NonFinite(value) => refusals.push(refusal(
                    match value {
                        NonFinite::Nan => "objective NaN",
                        _ => "objective infinite",
                    },
                    &[expr, value.text()],
                )),
                Objective::NonFiniteOnceBlown(value, i) if blown.contains(self.token_name(i)) => {
                    refusals.push(refusal(
                        match value {
                            NonFinite::Nan => "objective NaN after firing",
                            _ => "objective infinite after firing",
                        },
                        &[expr, value.text()],
                    ))
                }
                Objective::Finite | Objective::NonFiniteOnceBlown(..) => {}
            }
        }
        for (constraint, compiled) in self.constraints.iter().zip(self.net.constraints()) {
            let texts = [compiled.source.as_str(), "Variable not found"];
            match constraint {
                Constraint::UnknownName => {
                    refusals.push(refusal("constraint names an unknown token", &texts))
                }
                Constraint::ReadsToken(i) if consumed.contains(self.token_name(*i)) => {
                    refusals.push(refusal("constraint reads a consumed token", &texts))
                }
                Constraint::True | Constraint::False | Constraint::ReadsToken(_) => {}
            }
        }
        refusals
    }

    fn false_constraints(&self) -> Vec<String> {
        self.constraints
            .iter()
            .zip(self.net.constraints())
            .filter(|(c, _)| matches!(c, Constraint::False))
            .map(|(_, compiled)| compiled.source.clone())
            .collect()
    }
}

fn check_refusal(error: &str, refusals: &[Refusal]) -> Result<(), TestCaseError> {
    prop_assert!(
        refusals
            .iter()
            .any(|r| r.texts.iter().all(|t| error.contains(t.as_str()))),
        "the error {error:?} names none of {refusals:?}"
    );
    Ok(())
}

/// `evaluate` and `rank` refuse a case exactly when a refusal is due, and name
/// it; otherwise `rank` returns the enabled transitions, best score first and
/// equal scores by id. Returns the kinds that the case reached and the order.
fn check_rank(case: &RankCase) -> Result<(Vec<&'static str>, Vec<String>), TestCaseError> {
    let RankCase { net, marking, .. } = case;
    let engine = Engine::new();
    let enabled = engine
        .enabled(net, marking)
        .expect("generated preconds cannot fail to evaluate");
    let mut kinds = Vec::new();

    let before = case.refusals(None);
    match objective::evaluate(&RhaiEvaluator::new(), net, marking) {
        Err(e) => check_refusal(&e, &before)?,
        Ok(result) => {
            prop_assert!(
                before.is_empty(),
                "evaluate gave {} with violations {:?}, but {before:?} is due",
                result.value,
                result.constraint_violations
            );
            prop_assert!(result.value.is_finite());
            prop_assert_eq!(&result.constraint_violations, &case.false_constraints());
            if !result.constraint_violations.is_empty() {
                kinds.push("constraint false");
            }
        }
    }

    let refusals = if before.is_empty() {
        enabled
            .iter()
            .flat_map(|b| case.refusals(Some(b)))
            .collect()
    } else {
        before
    };
    kinds.extend(refusals.iter().map(|r| r.kind));
    let ranked = match engine.rank(net, marking, &enabled) {
        Err(e) => {
            check_refusal(&e, &refusals)?;
            return Ok((kinds, vec![]));
        }
        Ok(ranked) => ranked,
    };
    let order: Vec<String> = ranked
        .iter()
        .map(|r| r.binding.transition_id.clone())
        .collect();
    prop_assert!(
        refusals.is_empty(),
        "rank gave the order {order:?}, but {refusals:?} is due"
    );
    kinds.push(if ranked.is_empty() {
        "no transition enabled"
    } else {
        "ranked"
    });

    let ids: BTreeSet<&String> = order.iter().collect();
    prop_assert_eq!(ids.len(), order.len(), "a transition is ranked twice");
    prop_assert_eq!(
        ids,
        enabled
            .iter()
            .map(|b| &b.transition_id)
            .collect::<BTreeSet<_>>()
    );
    for r in &ranked {
        let minutes = f64::from(net.transition(&r.binding.transition_id).unwrap().duration);
        prop_assert_eq!(
            (r.delta_obj / minutes).to_bits(),
            r.delta_per_minute.to_bits(),
            "score is not delta / duration for {}",
            r.binding.transition_id
        );
    }
    for w in ranked.windows(2) {
        let (a, b) = (w[0].delta_per_minute, w[1].delta_per_minute);
        prop_assert!(
            a > b || (a == b && w[0].binding.transition_id < w[1].binding.transition_id),
            "not sorted: {a} then {b} in {order:?}"
        );
    }
    Ok((kinds, order))
}

/// Two tokens; `spare` is consumed by `z_consume` and `kept` blown by `a_blow`.
fn fixed_case(objective: Objective, constraints: Vec<Constraint>) -> RankCase {
    let net = net_from_yaml(
        r#"
transitions:
  a_blow:
    inputs: [{ bind: k, token_type: kept }]
    outputs: [{ from: k, postcond: { fuse: "0.0" } }]
  z_consume:
    inputs: [{ bind: s, token_type: spare, consume: true }]
    outputs: []
objective: { expr: "0.0" }
"#,
    );
    let tokens = marking(vec![("kept", "kept", vec![]), ("spare", "spare", vec![])]).tokens;
    RankCase::new(
        net.transitions,
        tokens,
        "0.0",
        BTreeSet::new(),
        objective,
        constraints,
    )
}

/// `a` and `b` each move the token `q` from state 0 to their own state; the
/// objective of a state is the literal at that position.
fn scored_case(start: &str, after_a: &str, after_b: &str) -> RankCase {
    let net = net_from_yaml(
        r#"
transitions:
  a:
    inputs: [{ bind: q, token_type: q }]
    outputs: [{ from: q, postcond: { state: "1.0" } }]
  b:
    inputs: [{ bind: q, token_type: q }]
    outputs: [{ from: q, postcond: { state: "2.0" } }]
objective: { expr: "0.0" }
"#,
    );
    let tokens = marking(vec![("q", "q", vec![("state", Value::Float(0.0))])]).tokens;
    RankCase::new(
        net.transitions,
        tokens,
        &format!(
            "if q.state == 1.0 {{ {after_a} }} else if q.state == 2.0 {{ {after_b} }} else {{ {start} }}"
        ),
        BTreeSet::from(["q".to_string()]),
        Objective::Finite,
        vec![],
    )
}

/// `a_report` changes `kept`, consumes `spare` and creates `ids`.
fn created_ids_case(ids: &[&str]) -> RankCase {
    let mut net = net_from_yaml(
        r#"
transitions:
  a_report:
    inputs:
      - { bind: k, token_type: kept }
      - { bind: s, token_type: spare, consume: true }
    outputs: [{ from: k, postcond: { state: '"seen"' } }]
objective: { expr: "0.0" }
"#,
    );
    net.transitions[0].creates = ids
        .iter()
        .map(|id| CreateArc {
            id_expr: format!("\"{id}\"").parse().unwrap(),
            token_type: "report".to_string(),
            attrs: BTreeMap::new(),
        })
        .collect();
    let tokens = marking(vec![
        ("kept", "kept", vec![("state", Value::String("new".into()))]),
        ("spare", "spare", vec![]),
    ])
    .tokens;
    RankCase::new(
        net.transitions,
        tokens,
        "0.0",
        BTreeSet::new(),
        Objective::Finite,
        vec![],
    )
}

/// `(name, case, demanded order)`; an empty order for a refused case.
fn fixed_rank_cases() -> Vec<(&'static str, RankCase, Vec<&'static str>)> {
    use Constraint as C;
    use Objective as O;
    let both = vec!["a_blow", "z_consume"];
    let mut no_transitions = fixed_case(O::Finite, vec![]);
    no_transitions.net.transitions.clear();
    vec![
        (
            "objective is finite",
            fixed_case(O::Finite, vec![]),
            both.clone(),
        ),
        (
            "objective is NaN",
            fixed_case(O::NonFinite(NonFinite::Nan), vec![]),
            vec![],
        ),
        (
            "objective is infinite",
            fixed_case(O::NonFinite(NonFinite::Infinite), vec![]),
            vec![],
        ),
        (
            "objective is negative infinite",
            fixed_case(O::NonFinite(NonFinite::NegativeInfinite), vec![]),
            vec![],
        ),
        (
            "objective is NaN after a firing",
            fixed_case(O::NonFiniteOnceBlown(NonFinite::Nan, 0), vec![]),
            vec![],
        ),
        (
            "objective is infinite after a firing",
            fixed_case(O::NonFiniteOnceBlown(NonFinite::Infinite, 0), vec![]),
            vec![],
        ),
        (
            "objective is negative infinite after a firing",
            fixed_case(
                O::NonFiniteOnceBlown(NonFinite::NegativeInfinite, 0),
                vec![],
            ),
            vec![],
        ),
        (
            "objective reads a consumed token",
            fixed_case(O::NonFiniteOnceBlown(NonFinite::Nan, 1), vec![]),
            vec![],
        ),
        (
            "constraint is true",
            fixed_case(O::Finite, vec![C::True]),
            both.clone(),
        ),
        (
            "constraint is false",
            fixed_case(O::Finite, vec![C::False]),
            both.clone(),
        ),
        (
            "constraint names a missing token",
            fixed_case(O::Finite, vec![C::UnknownName]),
            vec![],
        ),
        (
            "constraint reads a kept token",
            fixed_case(O::Finite, vec![C::ReadsToken(0)]),
            both,
        ),
        (
            "constraint reads a consumed token",
            fixed_case(O::Finite, vec![C::ReadsToken(1)]),
            vec![],
        ),
        ("no transition", no_transitions, vec![]),
        (
            "0.0 and -0.0, a negative",
            scored_case("0.0", "-0.0", "0.0"),
            vec!["a", "b"],
        ),
        (
            "0.0 and -0.0, b negative",
            scored_case("0.0", "0.0", "-0.0"),
            vec!["a", "b"],
        ),
        (
            "infinite positive difference",
            scored_case("-1e308", "0.0", "1e308"),
            vec!["b", "a"],
        ),
        (
            "infinite negative difference",
            scored_case("1e308", "-1e308", "0.0"),
            vec!["b", "a"],
        ),
        (
            "two new created ids",
            created_ids_case(&["report", "summary"]),
            vec!["a_report"],
        ),
        (
            "created id is in the marking",
            created_ids_case(&["kept"]),
            vec![],
        ),
        (
            "created id is a consumed token",
            created_ids_case(&["spare"]),
            vec![],
        ),
        (
            "two create arcs with one id",
            created_ids_case(&["report", "report"]),
            vec![],
        ),
    ]
}

/// Runs `check` on every fixed case and lists all that fail; a panic counts as
/// a failure.
fn check_fixed_rank_cases(check: impl Fn(&RankCase, &[&'static str]) -> Result<(), TestCaseError>) {
    let mut wrong = Vec::new();
    for (name, case, demanded) in fixed_rank_cases() {
        match catch_unwind(AssertUnwindSafe(|| check(&case, &demanded))) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => wrong.push(format!("{name}: {e}")),
            Err(panic) => wrong.push(format!(
                "{name}: panic {:?}",
                panic.downcast_ref::<String>()
            )),
        }
    }
    assert!(wrong.is_empty(), "fixed cases:\n{}", wrong.join("\n"));
}

/// Runs `check` on drawn cases and demands that they reach exactly `kinds`.
fn check_drawn_rank_cases(
    kinds: &[&'static str],
    check: impl Fn(&RankCase) -> Result<Vec<&'static str>, TestCaseError>,
) {
    let reached: RefCell<BTreeMap<&str, usize>> = RefCell::default();
    TestRunner::new(ProptestConfig {
        cases: 800,
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&arb_rank_case(), |case| {
        for kind in check(&case)? {
            *reached.borrow_mut().entry(kind).or_default() += 1;
        }
        Ok(())
    })
    .unwrap();
    let reached = reached.into_inner();
    println!("cases of each kind: {reached:?}");
    assert_eq!(
        reached.keys().copied().collect::<BTreeSet<_>>(),
        kinds.iter().copied().collect(),
        "the generator never reached a kind"
    );
}

#[test]
fn rank_refuses_or_sorts_by_score() {
    check_fixed_rank_cases(|case, demanded| {
        let (_, order) = check_rank(case)?;
        prop_assert_eq!(order, demanded);
        Ok(())
    });
    check_drawn_rank_cases(&KINDS, |case| Ok(check_rank(case)?.0));
}

/// `fire` refuses a firing exactly when it would create an id a second time. A
/// refusal names the transition and the id, and writes nothing.
fn check_created_ids(case: &RankCase) -> Result<Vec<&'static str>, TestCaseError> {
    let RankCase { net, marking, .. } = case;
    let engine = Engine::new();
    let mut kinds = Vec::new();
    for binding in engine.enabled(net, marking).unwrap() {
        let doubles = double_created_ids(net, marking, &binding, 1);
        let mut after = marking.clone();
        let outcome = engine.fire(net, &mut after, &binding, 1);
        if doubles.is_empty() {
            let event = outcome.map_err(TestCaseError::fail)?;
            for created in &event.created {
                prop_assert!(after.token(&created.id).is_some());
            }
            kinds.push("every created id is new");
            continue;
        }
        let Err(error) = outcome else {
            return Err(TestCaseError::fail(format!("fire accepted {doubles:?}")));
        };
        prop_assert!(
            error.contains(&format!("'{}'", binding.transition_id))
                && doubles
                    .iter()
                    .any(|(_, id)| error.contains(&format!("'{id}'"))),
            "the error {error:?} does not name the transition and one of {doubles:?}"
        );
        prop_assert_eq!(state_of(&after), state_of(marking), "a refused fire wrote");
        kinds.extend(doubles.into_iter().map(|(kind, _)| kind));
    }
    Ok(kinds)
}

#[test]
fn fire_refuses_exactly_a_double_created_id() {
    check_fixed_rank_cases(|case, _| check_created_ids(case).map(|_| ()));
    check_drawn_rank_cases(
        &[
            "every created id is new",
            "created id is a consumed token",
            "created id is in the marking",
            "two created ids are equal",
        ],
        check_created_ids,
    );
}

/// The firings of a history replay to the state that they left. The same
/// history with one of its created tokens a second time is refused at that
/// step, which writes nothing. Returns whether there was such a token.
fn check_event_sourcing(net: &YamlNet, marking: &YamlMarking) -> Result<bool, TestCaseError> {
    let engine = Engine::new();
    let mut live = marking.clone();
    let mut history = History { events: vec![] };
    while history.events.len() < 3 {
        let step = history.next_step();
        let enabled = engine.enabled(net, &live).unwrap();
        let Some(binding) = enabled
            .iter()
            .find(|b| double_created_ids(net, &live, b, step).is_empty())
        else {
            break;
        };
        let event = engine
            .fire(net, &mut live, binding, step)
            .map_err(TestCaseError::fail)?;
        history.append(event);
    }

    let mut replayed = marking.clone();
    history.replay(&mut replayed).map_err(TestCaseError::fail)?;
    prop_assert_eq!(state_of(&replayed), state_of(&live));

    let mut created = history.events.iter().flat_map(|e| &e.created);
    let again = created.find(|t| live.token(&t.id).is_some()).cloned();
    let Some(again) = again else {
        return Ok(false);
    };
    let step = history.next_step();
    history.append(Event {
        step,
        time: live.clock(),
        transition: "again".to_string(),
        duration: 1.0.try_into().unwrap(),
        changes: vec![],
        created: vec![again.clone()],
        removed: vec![],
    });
    let mut refused = marking.clone();
    let Err(error) = history.replay(&mut refused) else {
        return Err(TestCaseError::fail("a token was created twice"));
    };
    prop_assert!(
        error.contains(&format!("step {step}")) && error.contains(&format!("'{}'", again.id)),
        "the error {error:?} does not name step {step} and '{}'",
        again.id
    );
    prop_assert_eq!(state_of(&refused), state_of(&live));
    Ok(true)
}

#[test]
fn event_sourcing_roundtrip() {
    let case = created_ids_case(&["report"]);
    assert!(check_event_sourcing(&case.net, &case.marking).unwrap());
    proptest!(
        ProptestConfig { cases: 50, ..config() },
        |((net, marking) in arb_net_and_marking())| {
            check_event_sourcing(&net, &marking)?;
        }
    );
}

fn arb_net_and_marking() -> impl Strategy<Value = (YamlNet, YamlMarking)> {
    arb_rank_case().prop_map(|case| (case.net, case.marking))
}

fn arb_rank_case() -> impl Strategy<Value = RankCase> {
    let n_tokens = 2..=5usize;

    n_tokens
        .prop_flat_map(|nt| {
            let token_ids: Vec<String> = (0..nt).map(|i| format!("tok{i}")).collect();

            let token_strats: Vec<_> = token_ids.iter().map(|id| arb_token(id.clone())).collect();

            let ti = token_ids.clone();
            let n_transitions = 2..=5usize;

            (token_strats, n_transitions).prop_flat_map(move |(tokens, n_trans)| {
                let ti2 = ti.clone();
                let token_types: Vec<String> =
                    tokens.iter().map(|t| t.token_type.clone()).collect();
                let trans_strats: Vec<_> = (0..n_trans)
                    .map(|i| arb_transition(format!("t{i}"), ti2.clone(), token_types.clone()))
                    .collect();
                let blows = proptest::collection::vec(proptest::bool::ANY, n_trans);
                (
                    Just(tokens),
                    trans_strats,
                    blows,
                    arb_objective(),
                    arb_constraints(),
                )
            })
        })
        .prop_map(|(tokens, mut transitions, blows, objective, constraints)| {
            // Make firing move the objective: a kept arc shifts a float attr by
            // a k that varies per transition. `??` because the arc binds by
            // type, so the bound token may lack the attr.
            for (i, t) in transitions.iter_mut().enumerate() {
                let k = ((i * 7 + 3) % 11) as f64 - 5.0;
                for out in &mut t.outputs {
                    let tok = tokens.iter().find(|tk| tk.name == out.from).unwrap();
                    if let Some((attr, _)) = tok
                        .attributes
                        .iter()
                        .find(|(_, v)| matches!(v, Value::Float(_)))
                    {
                        out.postcond.insert(
                            attr.clone(),
                            format!("({}.{} ?? 0.0) + ({:?})", tok.name, attr, k)
                                .parse()
                                .unwrap(),
                        );
                    }
                    if blows[i] {
                        out.postcond
                            .insert(FUSE.to_string(), "0.0".parse().unwrap());
                    }
                }
            }
            let objective_reads = tokens
                .iter()
                .filter(|t| t.attributes.values().any(|v| matches!(v, Value::Float(_))))
                .map(|t| t.name.clone())
                .collect();
            let obj_parts: Vec<String> = tokens
                .iter()
                .flat_map(|t| {
                    t.attributes
                        .iter()
                        .filter(|(_, v)| matches!(v, Value::Float(_)))
                        .map(move |(k, _)| format!("{}.{}", t.name, k))
                })
                .collect();
            let obj_expr = if obj_parts.is_empty() {
                "0.0".to_string()
            } else {
                obj_parts.join(" + ")
            };

            RankCase::new(
                transitions,
                tokens,
                &obj_expr,
                objective_reads,
                objective,
                constraints,
            )
        })
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 50,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn determinism(
        (net, marking) in arb_net_and_marking()
    ) {
        let engine = Engine::new();
        let enabled = engine.enabled(&net, &marking)
            .expect("generated preconds cannot fail to evaluate");

        for binding in &enabled {
            let mut sim1 = marking.clone();
            let mut sim2 = marking.clone();
            let event1 = engine.fire(&net, &mut sim1, binding, 1);
            let event2 = engine.fire(&net, &mut sim2, binding, 1);

            match (event1, event2) {
                (Ok(e1), Ok(e2)) => {
                    prop_assert_eq!(e1.changes.len(), e2.changes.len());
                    for (c1, c2) in e1.changes.iter().zip(e2.changes.iter()) {
                        prop_assert_eq!(&c1.token, &c2.token);
                        prop_assert_eq!(&c1.attr, &c2.attr);
                        prop_assert_eq!(&c1.to, &c2.to);
                    }
                    prop_assert_eq!(sim1.tokens().count(), sim2.tokens().count(),
                        "token count mismatch after firing");
                    for t1 in sim1.tokens() {
                        let t2 = sim2.token(t1.id()).unwrap();
                        prop_assert_eq!(t1.token_type(), t2.token_type());
                        prop_assert_eq!(t1.attrs(), t2.attrs());
                    }
                }
                (Err(_), Err(_)) => {}
                _ => prop_assert!(false, "firing gave different error/ok results"),
            }
        }
    }

    #[test]
    fn validation_passes_for_generated_nets(
        (net, _marking) in arb_net_and_marking()
    ) {
        let errors = net.validate();
        prop_assert!(errors.is_empty(),
            "generated net should be valid but got: {:?}", errors);
    }

    /// Every finite `Value` survives the trip through Rhai that a postcond
    /// value takes, and the accessors agree with the variant.
    #[test]
    fn value_survives_the_rhai_round_trip(value in arb_value()) {
        let back = Value::try_from_dynamic(value.to_rhai_dynamic())
            .expect("a finite value converts back");
        prop_assert_eq!(&back, &value);
        prop_assert_eq!(value.as_f64(), match value {
            Value::Int(i) => Some(i as f64),
            Value::Float(f) => Some(f),
            _ => None,
        });
        prop_assert_eq!(value.as_str(), match &value {
            Value::String(s) => Some(s.as_str()),
            _ => None,
        });
        prop_assert_eq!(value.as_bool(), match &value {
            Value::Bool(b) => Some(*b),
            _ => None,
        });
        prop_assert_eq!(value.to_rhai_dynamic().is_unit(), matches!(value, Value::Null));
    }
}

/// Ten years of 365 days: written out so that a changed bound in the engine
/// disagrees with it.
const LONGEST_MINUTES: f64 = 5_256_000.0;

const FIXED_MINUTES: &[f64] = &[
    0.5,
    -10.0,
    f64::NAN,
    f64::INFINITY,
    f64::NEG_INFINITY,
    2e14,
    0.0,
    -0.0,
    1.0,
    1.5,
    60.0,
    LONGEST_MINUTES,
    LONGEST_MINUTES - 0.5,
    LONGEST_MINUTES + 1.0,
];

fn arb_whole_minutes() -> impl Strategy<Value = f64> {
    prop_oneof![Just(1u32), 1u32..=600, 1u32..=LONGEST_MINUTES as u32].prop_map(f64::from)
}

fn arb_minutes() -> impl Strategy<Value = f64> {
    prop_oneof![
        arb_whole_minutes(),
        (-20i32..=20).prop_map(|quarters| f64::from(quarters) / 4.0),
        (-8i32..=8).prop_map(|quarters| LONGEST_MINUTES + f64::from(quarters) / 4.0),
        proptest::num::f64::ANY,
    ]
}

fn is_whole_minutes_in_range(minutes: f64) -> bool {
    (1.0..=LONGEST_MINUTES).contains(&minutes) && minutes.trunc() == minutes
}

fn yaml_scalar(minutes: f64) -> String {
    serde_yaml::to_string(&minutes).unwrap().trim().to_string()
}

fn net_with_duration(minutes: &str) -> Result<YamlNet, String> {
    let yaml = format!(
        r#"
transitions:
  walk:
    duration: {minutes}
    inputs: [{{ bind: doc, token_type: document, consume: false }}]
    outputs: [{{ from: doc, postcond: {{ state: '"walked"' }} }}]
"#
    );
    let mut file: YamlNetFile = serde_yaml::from_str(&yaml).map_err(|e| e.to_string())?;
    let mut walk = file.transitions.remove("walk").unwrap();
    walk.name = "walk".to_string();
    YamlNet::new(vec![walk], file.objective)
}

fn history_with_duration(minutes: &str) -> Result<History, String> {
    let yaml = format!(
        r#"
events:
  - {{ step: 1, time: "2026-01-01T00:00:00Z", transition: walk, duration: 5, changes: [] }}
  - {{ step: 2, time: "2026-01-01T00:05:00Z", transition: walk, duration: {minutes}, changes: [] }}
"#
    );
    serde_yaml::from_str(&yaml).map_err(|e| e.to_string())
}

fn check_duration_load(minutes: f64) {
    println!("case: duration {minutes:?}");
    let text = yaml_scalar(minutes);
    let net = net_with_duration(&text);
    let history = history_with_duration(&text);
    if is_whole_minutes_in_range(minutes) {
        assert_eq!(
            f64::from(net.expect("whole minutes load").transitions[0].duration),
            minutes
        );
        let history = history.expect("whole minutes load");
        assert_eq!(f64::from(history.events[1].duration), minutes);
        let saved: History =
            serde_yaml::from_str(&serde_yaml::to_string(&history).unwrap()).unwrap();
        assert_eq!(f64::from(saved.events[1].duration), minutes);
    } else {
        let Err(err) = net else {
            panic!("a net with duration {minutes:?} was accepted")
        };
        assert!(err.contains("walk"), "names no transition: {err}");
        assert!(err.contains(&minutes.to_string()), "names no value: {err}");
        let Err(err) = history else {
            panic!("a history with duration {minutes:?} was accepted")
        };
        assert!(err.contains("events[1]"), "names no event: {err}");
        assert!(err.contains(&minutes.to_string()), "names no value: {err}");
    }
}

/// One stored event: how many minutes its time lies before the last
/// representable time, and its duration.
type StoredEvent = (i64, f64);

fn arb_stored_event() -> impl Strategy<Value = StoredEvent> {
    let gap = prop_oneof![0i64..=700, 0i64..=2 * LONGEST_MINUTES as i64];
    (gap, arb_whole_minutes())
}

fn document_at(clock: DateTime<Utc>) -> YamlMarking {
    YamlMarking {
        clock,
        tokens: vec![YamlToken {
            name: "doc1".to_string(),
            token_type: "document".to_string(),
            attributes: BTreeMap::from([("state".to_string(), Value::String("new".into()))]),
        }],
    }
}

fn state_of(marking: &YamlMarking) -> String {
    format!("{marking:?}")
}

/// The clock moves by the duration of the event, or the step is refused
/// because the sum has no representable time.
fn clock_after((gap, minutes): StoredEvent) -> Option<DateTime<Utc>> {
    (minutes <= gap as f64)
        .then(|| time_of(gap) + chrono::Duration::seconds((minutes * 60.0) as i64))
}

fn time_of(gap: i64) -> DateTime<Utc> {
    DateTime::<Utc>::MAX_UTC - chrono::Duration::minutes(gap)
}

fn check_replay_clock(stored: &[StoredEvent]) {
    println!("case: replay of (gap, duration) {stored:?}");
    let events = stored
        .iter()
        .enumerate()
        .map(|(i, (gap, minutes))| Event {
            step: i + 1,
            time: time_of(*gap),
            transition: "walk".to_string(),
            duration: (*minutes).try_into().unwrap(),
            changes: vec![],
            created: vec![],
            removed: vec![],
        })
        .collect();
    let mut marking = document_at(DateTime::UNIX_EPOCH);
    let outcome = History { events }.replay(&mut marking);
    match stored
        .iter()
        .position(|event| clock_after(*event).is_none())
    {
        None => {
            outcome.expect("every clock step fits");
            assert_eq!(Some(marking.clock), clock_after(*stored.last().unwrap()));
        }
        Some(i) => {
            let err = outcome.expect_err("replay left the representable range");
            let step = i + 1;
            assert!(err.contains(&format!("step {step}")), "wrong step: {err}");
        }
    }
}

fn check_fire_clock((gap, minutes): StoredEvent) {
    println!("case: fire {gap} min before the last time, duration {minutes}");
    let net = net_with_duration(&yaml_scalar(minutes)).unwrap();
    let engine = Engine::new();
    let before = document_at(time_of(gap));
    let mut after = before.clone();
    let enabled = engine.enabled(&net, &after).unwrap();
    let outcome = engine.fire(&net, &mut after, &enabled[0], 1);
    match clock_after((gap, minutes)) {
        Some(clock) => {
            outcome.expect("the clock step fits");
            assert_eq!(after.clock, clock);
        }
        None => {
            let err = outcome.expect_err("fire left the representable range");
            assert!(err.contains("walk"), "names no transition: {err}");
            assert_eq!(state_of(&after), state_of(&before), "refused fire wrote");
        }
    }
}

/// A Rhai expression, and the refusal it must get as an attribute value.
type Expression = (String, Option<&'static str>);

fn arb_scalar_expression() -> impl Strategy<Value = Expression> {
    prop_oneof![
        Just("()".to_string()),
        any::<bool>().prop_map(|b| b.to_string()),
        (0i64..=i64::MAX).prop_map(|i| i.to_string()),
        (-1e6f64..1e6).prop_map(|f| format!("{f:?}")),
        "[a-z ]{0,8}".prop_map(|s| format!("\"{s}\"")),
        Just("d.state".to_string()),
    ]
    .prop_map(|source| (source, None))
}

fn arb_expression() -> impl Strategy<Value = Expression> {
    let refused = |source: String, shown| (source, Some(shown));
    prop_oneof![
        4 => arb_scalar_expression(),
        1 => proptest::sample::select(vec![("1.0 / 0.0", "inf"), ("0.0 / 0.0", "NaN")])
            .prop_map(move |(source, shown)| refused(source.to_string(), shown)),
        1 => proptest::collection::vec(arb_scalar_expression(), 0..3).prop_map(move |items| {
            let items: Vec<String> = items.into_iter().map(|(source, _)| source).collect();
            refused(format!("[{}]", items.join(", ")), "unsupported Rhai type array")
        }),
        1 => arb_scalar_expression()
            .prop_map(move |(source, _)| refused(format!("#{{a: {source}}}"), "unsupported Rhai type map")),
        1 => "[a-z]".prop_map(move |c| refused(format!("'{c}'"), "unsupported Rhai type char")),
        1 => Just(refused("Fn(\"f\")".to_string(), "unsupported Rhai type Fn")),
        1 => Just(refused("timestamp()".to_string(), "unsupported Rhai type timestamp")),
        1 => Just(refused("blob(2)".to_string(), "unsupported Rhai type blob")),
        1 => Just(refused("1..3".to_string(), "unsupported Rhai type ")),
    ]
}

#[derive(Clone, Copy, Debug)]
enum ExpressionSite {
    Postcond,
    CreatedAttribute,
    CreatedId,
}

const SITES: &[ExpressionSite] = &[
    ExpressionSite::Postcond,
    ExpressionSite::CreatedAttribute,
    ExpressionSite::CreatedId,
];

/// The transition also writes a valid attribute, so a refusal after a partial
/// write is visible.
fn check_expression_result(site: ExpressionSite, (source, refusal): &Expression) {
    println!("case: {site:?} {source}");
    let mut postcond = BTreeMap::from([("state".to_string(), "\"seen\"".parse().unwrap())]);
    let mut created = CreateArc {
        id_expr: "\"new_doc\"".parse().unwrap(),
        token_type: "note".to_string(),
        attrs: BTreeMap::new(),
    };
    let expr = source.parse().unwrap();
    match site {
        ExpressionSite::Postcond => {
            postcond.insert("value".to_string(), expr);
        }
        ExpressionSite::CreatedAttribute => {
            created
                .attrs
                .insert("value".to_string(), holon_engine::AttrInit::Expr(expr));
        }
        ExpressionSite::CreatedId => created.id_expr = expr,
    }
    let mut net = net_with_duration("5").unwrap();
    net.transitions[0].inputs[0].bind = "d".to_string();
    net.transitions[0].outputs = vec![OutputArc {
        from: "d".to_string(),
        postcond,
    }];
    net.transitions[0].creates = vec![created];

    let engine = Engine::new();
    let before = document_at(DateTime::UNIX_EPOCH);
    let mut after = before.clone();
    let enabled = engine.enabled(&net, &after).unwrap();
    let outcome = engine.fire(&net, &mut after, &enabled[0], 1);
    match refusal {
        None => {
            outcome.expect("a scalar result is a token value");
        }
        Some(shown) => {
            let Err(err) = outcome else {
                panic!("{site:?} accepted the result of {source}: {after:?}")
            };
            assert!(err.contains(source.as_str()), "names no expression: {err}");
            assert!(err.contains(shown), "expected '{shown}': {err}");
            assert_eq!(state_of(&after), state_of(&before), "refused fire wrote");
        }
    }
}

fn config() -> ProptestConfig {
    ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

#[test]
fn load_accepts_exactly_the_whole_minutes_in_range() {
    let failed: Vec<f64> = FIXED_MINUTES
        .iter()
        .copied()
        .filter(|m| std::panic::catch_unwind(|| check_duration_load(*m)).is_err())
        .collect();
    assert!(failed.is_empty(), "fixed cases that fail: {failed:?}");
    proptest!(config(), |(minutes in arb_minutes())| check_duration_load(minutes));
}

#[test]
fn replay_refuses_the_first_event_past_the_clock_range() {
    check_replay_clock(&[(LONGEST_MINUTES as i64, LONGEST_MINUTES)]);
    check_replay_clock(&[(60, 60.0), (59, 60.0), (0, 1.0)]);
    let stored = proptest::collection::vec(arb_stored_event(), 1..=6);
    proptest!(config(), |(stored in stored)| check_replay_clock(&stored));
}

#[test]
fn fire_past_the_clock_range_is_refused_and_writes_nothing() {
    check_fire_clock((60, 60.0));
    check_fire_clock((59, 60.0));
    proptest!(config(), |(event in arb_stored_event())| check_fire_clock(event));
}

#[test]
fn fire_accepts_exactly_the_finite_scalar_results() {
    for site in SITES {
        check_expression_result(
            *site,
            &("[1]".to_string(), Some("unsupported Rhai type array")),
        );
        check_expression_result(
            *site,
            &("#{a: 1}".to_string(), Some("unsupported Rhai type map")),
        );
    }
    proptest!(config(), |(
        site in proptest::sample::select(SITES),
        expression in arb_expression(),
    )| check_expression_result(site, &expression));
}
