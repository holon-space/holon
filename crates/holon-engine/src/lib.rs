//! @c4 component
//! @c4 layer Engine
//! Pattern: Interpreter
//! @c4 uses holon-expr "compiled Rhai expressions" "Rust"
//!
//! Standalone Petri-net engine: YAML-defined nets with Rhai guards, WSJF
//! ranking, and what-if analysis.

pub mod arc;
pub mod display;
pub mod engine;
pub mod guard;
pub mod objective;
pub mod value;
pub mod yaml;

use std::collections::BTreeMap;

pub use arc::AttrInit;
pub use arc::CmpOp;
pub use arc::CreateArc;
pub use arc::InputArc;
pub use arc::OutputArc;
pub use arc::PostcondExpr;
pub use arc::PrecondSpec;
use chrono::DateTime;
use chrono::Utc;
pub use guard::CompiledExpr;
pub use objective::ObjectiveTerm;
use value::DurationMinutes;
use value::Value;

pub trait TokenState {
    fn id(&self) -> &str;
    fn token_type(&self) -> &str;
    fn get(&self, attr: &str) -> Option<&Value>;
    fn attrs(&self) -> &BTreeMap<String, Value>;
}

pub trait TransitionDef {
    fn id(&self) -> &str;
    fn inputs(&self) -> &[InputArc];
    fn outputs(&self) -> &[OutputArc];
    fn creates(&self) -> &[CreateArc];
    fn duration_minutes(&self) -> DurationMinutes;
}

pub trait NetDef {
    type Transition: TransitionDef;
    fn transitions(&self) -> Box<dyn Iterator<Item = &Self::Transition> + '_>;
    fn transition(&self, id: &str) -> Option<&Self::Transition>;
    /// The objective is the sum of these terms.
    fn objective_terms(&self) -> &[ObjectiveTerm];
    fn constraints(&self) -> &[CompiledExpr];
    fn discount_rate(&self) -> f64;
}

pub trait Marking: Clone {
    type Token: TokenState;
    fn clock(&self) -> DateTime<Utc>;
    fn set_clock(&mut self, t: DateTime<Utc>);
    fn tokens(&self) -> Box<dyn Iterator<Item = &Self::Token> + '_>;
    fn token(&self, id: &str) -> Option<&Self::Token>;
    fn set_attr(&mut self, token_id: &str, attr: &str, value: Value);
    /// An id that the marking already holds is an error and changes nothing.
    fn create_token(
        &mut self,
        id: String,
        token_type: String,
        attrs: BTreeMap<String, Value>,
    ) -> Result<(), String>;
    fn remove_token(&mut self, id: &str);
}
