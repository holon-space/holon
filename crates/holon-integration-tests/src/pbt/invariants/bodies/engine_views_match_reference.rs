//! `inv-engine-views-match-reference`.
//!
//! @pbt oracle differential — every view the engine released equals the same
//!   view recomputed by the batch backend from the SUT's Loro docs and its
//!   focus_roots matview, once everything settles
//! @pbt covers engine-views-drift — a feed the projection never posted, a
//!   feed whose rows and cover disagree, and an engine that stopped
//! @pbt slips-if-removed the engine's views: no other invariant reads them,
//!   and the loro_* invariants tie the Loro docs, not the engine, to the
//!   reference
//!
//! Judged at a fixed point: the engine releases a version only after the
//! projection fed it, so a single-shot difference is the ordinary in-flight
//! window.

use holon_pbt_core::capabilities::EngineViewsObservation;
use holon_pbt_core::capabilities::SutEngineViews;
use holon_pbt_core::invariant::Invariant;
use holon_pbt_core::invariant::InvariantId;
use holon_pbt_core::invariant::InvariantResult;

use crate::pbt::invariants::fixed_point::fixed_point;

pub struct InvEngineViewsMatchReference;

impl InvEngineViewsMatchReference {
    pub const ID: InvariantId = InvariantId("inv-engine-views-match-reference");

    /// `None` when every view agrees; else per differing view a sample of
    /// the rows only one side holds.
    pub fn divergence(obs: &EngineViewsObservation) -> Option<String> {
        let engine = match &obs.engine {
            Ok(engine) => engine,
            Err(stopped) => return Some(format!("the view engine stopped: {stopped}")),
        };
        if engine == &obs.authority {
            return None;
        }
        let report = engine
            .iter()
            .zip(&obs.authority)
            .filter(|(e, a)| e != a)
            .map(|((view, engine), (_, authority))| {
                format!(
                    "{view}: engine ({} rows) only: {:?}\n  authority ({} rows) only: {:?}",
                    engine.len(),
                    only_in(engine, authority),
                    authority.len(),
                    only_in(authority, engine),
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        Some(report)
    }
}

fn only_in<'a>(a: &'a [String], b: &[String]) -> Vec<&'a String> {
    a.iter().filter(|row| !b.contains(row)).take(5).collect()
}

#[allow(async_fn_in_trait)]
impl<R, S> Invariant<R, S> for InvEngineViewsMatchReference
where
    S: SutEngineViews,
{
    fn id(&self) -> InvariantId {
        Self::ID
    }

    async fn check(&self, _: &R, sut: &S) -> InvariantResult {
        let first = sut.engine_views().await;
        let settled = match fixed_point(Self::ID.0, first, || sut.engine_views()).await {
            Ok(settled) => settled,
            Err(still_changing) => return InvariantResult::Fail(still_changing),
        };
        match Self::divergence(&settled) {
            None => InvariantResult::Ok,
            Some(report) => InvariantResult::Fail(format!(
                "[{}] at a fixed point the engine's views differ from the views recomputed from \
                 the Loro docs and focus_roots.\n{report}",
                Self::ID.0
            )),
        }
    }
}
