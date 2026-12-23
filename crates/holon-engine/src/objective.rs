use crate::Marking;
use crate::NetDef;
use crate::guard::RhaiEvaluator;

pub struct ObjectiveResult {
    /// Always finite.
    pub value: f64,
    /// Sources of the constraints that evaluated to false.
    pub constraint_violations: Vec<String>,
}

pub fn evaluate<N: NetDef, M: Marking>(
    evaluator: &RhaiEvaluator,
    net: &N,
    marking: &M,
) -> Result<ObjectiveResult, String> {
    let mut scope = RhaiEvaluator::build_marking_scope(marking);

    let discount_rate = net.discount_rate();
    if discount_rate > 0.0 {
        scope.push("discount", rhai::Dynamic::from(1.0 / (1.0 + discount_rate)));
    } else {
        scope.push("discount", rhai::Dynamic::from(1.0_f64));
    }

    let value = evaluator.eval_compiled_expr(net.objective_expr(), &mut scope)?;
    if !value.is_finite() {
        return Err(format!(
            "objective '{}' is not a finite number: {value}",
            net.objective_expr().source
        ));
    }

    let mut violations = Vec::new();
    for constraint in net.constraints() {
        if !evaluator.eval_compiled_bool(constraint, &mut scope)? {
            violations.push(constraint.source.clone());
        }
    }

    Ok(ObjectiveResult {
        value,
        constraint_violations: violations,
    })
}
