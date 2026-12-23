use std::collections::BTreeMap;
use std::collections::BTreeSet;

use chrono::DateTime;
use chrono::Utc;

use crate::Marking;
use crate::NetDef;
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
        let mut result = Vec::new();
        for transition in net.transitions() {
            if let Some(binding) = self.find_binding(transition, marking)? {
                result.push(binding);
            }
        }
        Ok(result)
    }

    /// Try to find a valid binding for all input arcs of a transition.
    fn find_binding<T: TransitionDef, M: Marking>(
        &self,
        transition: &T,
        marking: &M,
    ) -> Result<Option<Binding>, String> {
        let mut token_bindings = BTreeMap::new();
        let mut bound_tokens = Vec::new();
        let mut placeholders = BTreeMap::new();

        let found = self.bind_arcs(
            transition.inputs(),
            marking,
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
    fn bind_arcs<M: Marking>(
        &self,
        arcs: &[crate::InputArc],
        marking: &M,
        token_bindings: &mut BTreeMap<String, String>,
        bound_tokens: &mut Vec<String>,
        placeholders: &mut BTreeMap<String, Value>,
    ) -> Result<bool, String> {
        let Some((arc, rest)) = arcs.split_first() else {
            return Ok(true);
        };
        for (token_id, new_placeholders) in
            self.evaluator
                .matching_tokens(marking, arc, bound_tokens, placeholders)?
        {
            token_bindings.insert(arc.bind.clone(), token_id.clone());
            bound_tokens.push(token_id);
            let saved_placeholders = placeholders.clone();
            placeholders.extend(new_placeholders);
            if self.bind_arcs(rest, marking, token_bindings, bound_tokens, placeholders)? {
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

        let mut rhai_maps: BTreeMap<String, rhai::Map> = BTreeMap::new();
        for (bind_name, token_id) in &binding.token_bindings {
            let token = marking
                .token(token_id)
                .ok_or_else(|| format!("token '{token_id}' not found"))?;
            rhai_maps.insert(bind_name.clone(), RhaiEvaluator::token_to_map(token));
        }

        let mut changes = Vec::new();
        let time = marking.clock();

        for output in transition.outputs() {
            let token_id = binding
                .token_bindings
                .get(&output.from)
                .ok_or_else(|| format!("output references unbound name: {}", output.from))?;

            let token = marking
                .token(token_id)
                .ok_or_else(|| format!("token '{token_id}' not found"))?;

            for (attr, expr) in &output.postcond {
                let old_val = token.get(attr).cloned().unwrap_or(Value::Null);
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
        let new_clock = advance_clock(time, duration)
            .map_err(|e| format!("transition '{}': {e}", binding.transition_id))?;

        let mut created_ids = BTreeSet::new();
        for token in &created {
            if marking.token(&token.id).is_some() || !created_ids.insert(&token.id) {
                return Err(format!(
                    "transition '{}': created token id '{}' already exists",
                    binding.transition_id, token.id
                ));
            }
        }

        // Last, so that a refused firing leaves the marking unchanged.
        for change in &changes {
            marking.set_attr(&change.token, &change.attr, change.to.clone());
        }
        for token in &created {
            marking
                .create_token(
                    token.id.clone(),
                    token.token_type.clone(),
                    token.attrs.clone(),
                )
                .expect("the created ids were checked above");
        }
        for token_id in &removed {
            marking.remove_token(token_id);
        }
        marking.set_clock(new_clock);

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
        let obj_before = crate::objective::evaluate(&self.evaluator, net, marking)?.value;

        let mut ranked = Vec::with_capacity(enabled.len());
        for (i, binding) in enabled.iter().enumerate() {
            let transition = net
                .transition(&binding.transition_id)
                .ok_or_else(|| format!("unknown transition: {}", binding.transition_id))?;
            let mut sim = marking.clone();
            // Use a high step offset so created-token IDs don't collide with
            // real firings
            self.fire(net, &mut sim, binding, usize::MAX - i)
                .map_err(|e| format!("simulating '{}': {e}", binding.transition_id))?;
            let obj_after = crate::objective::evaluate(&self.evaluator, net, &sim)
                .map_err(|e| {
                    format!(
                        "objective after simulating '{}': {e}",
                        binding.transition_id
                    )
                })?
                .value;
            let delta = obj_after - obj_before;
            let duration = f64::from(transition.duration_minutes());
            ranked.push(RankedTransition {
                binding: binding.clone(),
                delta_obj: delta,
                delta_per_minute: delta / duration,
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
