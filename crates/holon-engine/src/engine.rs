use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;

use chrono::DateTime;
use chrono::Utc;

use crate::InputArc;
use crate::Marking;
use crate::NetDef;
use crate::ObjectiveTerm;
use crate::PrecondSpec;
use crate::TokenState;
use crate::TransitionDef;
use crate::arc::AttrInit;
use crate::guard::RhaiEvaluator;
use crate::value::DurationMinutes;
use crate::value::Value;
use crate::yaml::history::AttrChange;
use crate::yaml::history::CreatedToken;
use crate::yaml::history::Event;

/// A binding of input arc bind-names to actual token ids, plus captured
/// placeholders.
#[derive(Clone, Debug)]
pub struct Binding {
    pub transition_id: String,
    pub token_bindings: BTreeMap<String, String>, // bind_name → token_id
    pub placeholders: BTreeMap<String, Value>,
}

/// A ranked transition with its expected value improvement.
#[derive(Clone, Debug)]
pub struct RankedTransition {
    pub binding: Binding,
    pub delta_obj: f64,
    pub delta_per_minute: f64,
    /// How many terms of the objective were calculated for this step.
    pub calculated_terms: usize,
}

/// The first transition wins for an id that a net has twice, as in
/// [`NetDef::transition`].
pub fn transitions_by_id<N: NetDef>(net: &N) -> HashMap<&str, &N::Transition> {
    let mut by_id = HashMap::new();
    for transition in net.transitions() {
        by_id.entry(transition.id()).or_insert(transition);
    }
    by_id
}

/// The tokens that an arc can bind, each list in the order of the marking.
struct TokenIndex<'a, K> {
    by_type: HashMap<&'a str, Vec<&'a K>>,
    /// By type, attribute and text of the attribute.
    by_text: HashMap<(&'a str, &'a str, &'a str), Vec<&'a K>>,
    /// Type and attribute with a value that is not a text: `by_text` does not
    /// have all tokens for them.
    not_text: HashSet<(&'a str, &'a str)>,
}

impl<'a, K: TokenState> TokenIndex<'a, K> {
    fn new<M: Marking<Token = K>>(marking: &'a M) -> Self {
        let mut index = TokenIndex {
            by_type: HashMap::new(),
            by_text: HashMap::new(),
            not_text: HashSet::new(),
        };
        for token in marking.tokens() {
            let token_type = token.token_type();
            index.by_type.entry(token_type).or_default().push(token);
            for (attr, value) in token.attrs() {
                if let Value::String(text) = value {
                    let key = (token_type, attr.as_str(), text.as_str());
                    index.by_text.entry(key).or_default().push(token);
                } else {
                    index.not_text.insert((token_type, attr));
                }
            }
        }
        index
    }

    fn candidates<'s>(&'s self, arc: &'s InputArc) -> &'s [&'a K] {
        let token_type = arc.token_type.as_str();
        // A comparison that fails on any token of the type is an error.
        let exact = if has_comparison(arc) {
            None
        } else {
            arc.precond.iter().find_map(|(attr, spec)| match spec {
                PrecondSpec::Exact(text) if !self.not_text.contains(&(token_type, attr)) => {
                    Some((token_type, attr.as_str(), text.as_str()))
                }
                _ => None,
            })
        };
        let tokens = match exact {
            Some(key) => self.by_text.get(&key),
            None => self.by_type.get(token_type),
        };
        tokens.map_or(&[], Vec::as_slice)
    }
}

fn has_comparison(arc: &InputArc) -> bool {
    arc.precond
        .values()
        .any(|spec| matches!(spec, PrecondSpec::Comparison { .. }))
}

/// The time after a step of `duration`; an error when no `DateTime` holds it.
pub fn advance_clock(
    time: DateTime<Utc>,
    duration: DurationMinutes,
) -> Result<DateTime<Utc>, String> {
    time.checked_add_signed(chrono::Duration::minutes(duration.into()))
        .ok_or_else(|| {
            format!(
                "advancing clock {time} by {duration} minutes overflows the representable \
                 datetime range"
            )
        })
}

pub struct Engine {
    evaluator: RhaiEvaluator,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    pub fn new() -> Self {
        Engine {
            evaluator: RhaiEvaluator::new(),
        }
    }

    /// Find all enabled transitions with their bindings.
    pub fn enabled<N: NetDef, M: Marking>(
        &self,
        net: &N,
        marking: &M,
    ) -> Result<Vec<Binding>, String> {
        let tokens = TokenIndex::new(marking);
        let mut result = Vec::new();
        for transition in net.transitions() {
            if let Some(binding) = self.find_binding(transition, &tokens)? {
                result.push(binding);
            }
        }
        Ok(result)
    }

    /// Try to find a valid binding for all input arcs of a transition.
    fn find_binding<T: TransitionDef, K: TokenState>(
        &self,
        transition: &T,
        tokens: &TokenIndex<K>,
    ) -> Result<Option<Binding>, String> {
        let mut token_bindings = BTreeMap::new();
        let mut bound_tokens = Vec::new();
        let mut placeholders = BTreeMap::new();

        let found = self.bind_arcs(
            transition.inputs(),
            tokens,
            &mut token_bindings,
            &mut bound_tokens,
            &mut placeholders,
        )?;

        Ok(found.then(|| Binding {
            transition_id: transition.id().to_string(),
            token_bindings,
            placeholders,
        }))
    }

    /// Backtracking search for a token assignment that satisfies all input
    /// arcs. A greedy first-match pass would starve later arcs when an
    /// earlier arc of the same token type grabs the only token satisfying
    /// the later precond.
    fn bind_arcs<K: TokenState>(
        &self,
        arcs: &[InputArc],
        tokens: &TokenIndex<K>,
        token_bindings: &mut BTreeMap<String, String>,
        bound_tokens: &mut Vec<String>,
        placeholders: &mut BTreeMap<String, Value>,
    ) -> Result<bool, String> {
        let Some((arc, rest)) = arcs.split_first() else {
            return Ok(true);
        };
        let candidates = tokens.candidates(arc);
        if has_comparison(arc) {
            for token in candidates {
                if !bound_tokens.iter().any(|id| id == token.id()) {
                    self.evaluator.check_precond(*token, arc, placeholders)?;
                }
            }
        }
        for token in candidates {
            if bound_tokens.iter().any(|id| id == token.id()) {
                continue;
            }
            let Some(new_placeholders) = self.evaluator.check_precond(*token, arc, placeholders)?
            else {
                continue;
            };
            let token_id = token.id().to_string();
            token_bindings.insert(arc.bind.clone(), token_id.clone());
            bound_tokens.push(token_id);
            let saved_placeholders = placeholders.clone();
            placeholders.extend(new_placeholders);
            if self.bind_arcs(rest, tokens, token_bindings, bound_tokens, placeholders)? {
                return Ok(true);
            }
            *placeholders = saved_placeholders;
            bound_tokens.pop();
            token_bindings.remove(&arc.bind);
        }
        Ok(false)
    }

    /// Fire a transition: apply postconditions, move tokens, record changes.
    pub fn fire<N: NetDef, M: Marking>(
        &self,
        net: &N,
        marking: &mut M,
        binding: &Binding,
        step: usize,
    ) -> Result<Event, String> {
        let transition = net
            .transition(&binding.transition_id)
            .ok_or_else(|| format!("unknown transition: {}", binding.transition_id))?;
        let token = |id: &str| marking.token(id);
        let event = self.event(transition, token, marking.clock(), binding, step)?;
        apply(marking, &event)?;
        Ok(event)
    }

    /// What a firing at `time` does to the marking whose tokens `token` finds.
    fn event<'a, T: TransitionDef, K: TokenState + 'a>(
        &self,
        transition: &T,
        token: impl Fn(&str) -> Option<&'a K>,
        time: DateTime<Utc>,
        binding: &Binding,
        step: usize,
    ) -> Result<Event, String> {
        let bound = |id: &str| token(id).ok_or_else(|| format!("token '{id}' not found"));

        let mut rhai_maps: BTreeMap<String, rhai::Map> = BTreeMap::new();
        for (bind_name, token_id) in &binding.token_bindings {
            let map = RhaiEvaluator::token_to_map(bound(token_id)?);
            rhai_maps.insert(bind_name.clone(), map);
        }

        let mut changes = Vec::new();

        for output in transition.outputs() {
            let token_id = binding
                .token_bindings
                .get(&output.from)
                .ok_or_else(|| format!("output references unbound name: {}", output.from))?;

            let bound_token = bound(token_id)?;

            for (attr, expr) in &output.postcond {
                let old_val = bound_token.get(attr).cloned().unwrap_or(Value::Null);
                let new_val =
                    self.evaluator
                        .eval_postcond(expr, &rhai_maps, &binding.placeholders)?;
                if old_val != new_val {
                    changes.push(AttrChange {
                        token: token_id.clone(),
                        attr: attr.clone(),
                        from: old_val,
                        to: new_val,
                    });
                }
            }
        }

        // `step` lets an id_expr produce a unique id per firing.
        let mut create_maps = rhai_maps.clone();
        let mut step_map = rhai::Map::new();
        step_map.insert("n".into(), rhai::Dynamic::from(step as i64));
        create_maps.insert("step".into(), step_map);

        let mut created = Vec::new();
        for create_arc in transition.creates() {
            let new_id = self
                .evaluator
                .eval_postcond(&create_arc.id_expr, &create_maps, &binding.placeholders)?
                .to_string();
            let mut attrs = BTreeMap::new();
            for (attr, init) in &create_arc.attrs {
                let val = match init {
                    AttrInit::Literal(v) => v.clone(),
                    AttrInit::Expr(expr) => {
                        self.evaluator
                            .eval_postcond(expr, &rhai_maps, &binding.placeholders)?
                    }
                };
                attrs.insert(attr.clone(), val);
            }
            created.push(CreatedToken {
                id: new_id,
                token_type: create_arc.token_type.clone(),
                attrs,
            });
        }

        let mut removed = Vec::new();
        for input in transition.inputs() {
            if input.consume {
                let token_id = binding
                    .token_bindings
                    .get(&input.bind)
                    .expect("consumed input must be bound");
                removed.push(token_id.clone());
            }
        }

        let duration = transition.duration_minutes();
        advance_clock(time, duration)
            .map_err(|e| format!("transition '{}': {e}", binding.transition_id))?;

        let mut created_ids = BTreeSet::new();
        for new in &created {
            if token(&new.id).is_some() || !created_ids.insert(&new.id) {
                return Err(format!(
                    "transition '{}': created token id '{}' already exists",
                    binding.transition_id, new.id
                ));
            }
        }

        Ok(Event {
            step,
            time,
            transition: binding.transition_id.clone(),
            duration,
            changes,
            created,
            removed,
        })
    }

    /// Rank enabled transitions by Δobj/duration (WSJF), equal scores by id.
    pub fn rank<N: NetDef, M: Marking>(
        &self,
        net: &N,
        marking: &M,
        enabled: &[Binding],
    ) -> Result<Vec<RankedTransition>, String> {
        let reads_all_tokens = !net.constraints().is_empty()
            || net
                .objective_terms()
                .iter()
                .any(|term| matches!(term, ObjectiveTerm::Formula(_)));
        let obj_before = if reads_all_tokens {
            crate::objective::evaluate(&self.evaluator, net, marking)?.value
        } else {
            0.0
        };
        let mut weights: HashMap<&str, Vec<f64>> = HashMap::new();
        for term in net.objective_terms() {
            if let ObjectiveTerm::Token { token, weight } = term {
                weights.entry(token).or_default().push(*weight);
            }
        }

        let transitions = transitions_by_id(net);
        let mut tokens: HashMap<&str, &M::Token> = HashMap::new();
        for token in marking.tokens() {
            tokens.entry(token.id()).or_insert(token);
        }

        let mut ranked = Vec::with_capacity(enabled.len());
        for (i, binding) in enabled.iter().enumerate() {
            let id = binding.transition_id.as_str();
            let transition = *transitions
                .get(id)
                .ok_or_else(|| format!("unknown transition: {id}"))?;
            // Use a high step offset so created-token IDs don't collide with
            // real firings
            let event = self
                .event(
                    transition,
                    |token| tokens.get(token).copied(),
                    marking.clock(),
                    binding,
                    usize::MAX - i,
                )
                .map_err(|e| format!("simulating '{id}': {e}"))?;

            let (delta, calculated_terms) = if reads_all_tokens {
                let mut after = marking.clone();
                apply(&mut after, &event)?;
                let obj_after = crate::objective::evaluate(&self.evaluator, net, &after)
                    .map_err(|e| format!("objective after simulating '{id}': {e}"))?
                    .value;
                (obj_after - obj_before, net.objective_terms().len())
            } else {
                let created = event.created.iter().map(|token| (&token.id, 1.0));
                let removed = event.removed.iter().map(|token| (token, -1.0));
                let (mut delta, mut calculated_terms) = (0.0, 0);
                for (token, sign) in created.chain(removed) {
                    for weight in weights.get(token.as_str()).into_iter().flatten() {
                        delta += sign * weight;
                        calculated_terms += 1;
                    }
                }
                if !delta.is_finite() {
                    return Err(format!(
                        "the gain of '{id}' is not a finite number: {delta}"
                    ));
                }
                (delta, calculated_terms)
            };
            let duration = f64::from(transition.duration_minutes());
            ranked.push(RankedTransition {
                binding: binding.clone(),
                delta_obj: delta,
                delta_per_minute: delta / duration,
                calculated_terms,
            });
        }

        ranked.sort_by(|a, b| {
            b.delta_per_minute
                .partial_cmp(&a.delta_per_minute)
                .expect("the difference of two finite objectives is not NaN")
                .then_with(|| a.binding.transition_id.cmp(&b.binding.transition_id))
        });

        Ok(ranked)
    }
}

/// An `event` of [`Engine::event`] for the present state of `marking`.
fn apply<M: Marking>(marking: &mut M, event: &Event) -> Result<(), String> {
    let new_clock = advance_clock(event.time, event.duration)?;
    for change in &event.changes {
        marking.set_attr(&change.token, &change.attr, change.to.clone());
    }
    for token in &event.created {
        marking
            .create_token(
                token.id.clone(),
                token.token_type.clone(),
                token.attrs.clone(),
            )
            .expect("`Engine::event` checked the created ids");
    }
    for token_id in &event.removed {
        marking.remove_token(token_id);
    }
    marking.set_clock(new_clock);
    Ok(())
}
