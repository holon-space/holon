use std::collections::HashSet;

use crate::CompiledExpr;
use crate::Marking;
use crate::NetDef;
use crate::TokenState;
use crate::guard::RhaiEvaluator;

/// One summand of the objective.
#[derive(Clone, Debug, PartialEq)]
pub enum ObjectiveTerm {
    /// Can read each token of the marking.
    Formula(CompiledExpr),
    /// Worth `weight` while the marking holds `token`, else nothing.
    Token { token: String, weight: f64 },
}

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

    let tokens: HashSet<&str> = marking.tokens().map(|token| token.id()).collect();
    let mut value = 0.0;
    for term in net.objective_terms() {
        let source = match term {
            ObjectiveTerm::Formula(formula) => {
                value += evaluator.eval_compiled_expr(formula, &mut scope)?;
                &formula.source
            }
            ObjectiveTerm::Token { token, weight } => {
                if tokens.contains(token.as_str()) {
                    value += weight;
                }
                token
            }
        };
        if !value.is_finite() {
            return Err(format!(
                "objective '{source}' is not a finite number: {value}"
            ));
        }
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
