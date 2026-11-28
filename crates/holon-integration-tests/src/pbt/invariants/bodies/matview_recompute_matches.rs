//! `inv-matview-consistent-with-recompute`.
//!
//! @pbt oracle differential — every IVM-maintained MATERIALIZED view equals its
//!   own defining SELECT re-executed now (judged at a fixed point, past
//!   transient CDC maintenance lag)
//! @pbt covers matview-dup / matview-drift — the "22-vs-20 matview DUP" class
//!   where IVM incremental maintenance PERSISTS a row-count divergence the
//!   recompute would not produce
//! @pbt slips-if-removed an IVM antijoin / consolidation bug that leaves a
//!   matview permanently out of sync with its query, invisible to every
//!   ref-comparison invariant (they compare against the reference model, not
//!   against the view's OWN defining query)
//!
//! Differential: `matview_rows` (what IVM maintains) vs `recompute_rows` (the
//! stored defining SELECT evaluated now), per materialized view. Both come from
//! [`SutMatviews::matview_recompute_snapshot`] as canonically-sorted multisets,
//! so this body is a pure comparison judged at a fixed point.
//!
//! A single-shot divergence is NOT automatically a bug: the matview read and
//! the recompute are two separate queries, and a concurrent write between them
//! (or an in-flight CDC pass) yields a spurious one-tick diff that self-heals
//! in one maintenance pass. So the body judges the snapshot only at a fixed
//! point ([`fixed_point`]).

use holon_pbt_core::capabilities::SutMatviews;
use holon_pbt_core::invariant::Invariant;
use holon_pbt_core::invariant::InvariantId;
use holon_pbt_core::invariant::InvariantResult;

use crate::pbt::invariants::fixed_point::fixed_point;

/// The diverging view's name with its IVM rows and its recompute rows.
type Divergence<'a> = (&'a str, &'a [Vec<String>], &'a [Vec<String>]);

type Snapshot = Vec<(String, Vec<Vec<String>>, Vec<Vec<String>>)>;

pub struct InvMatviewRecomputeMatches;

impl InvMatviewRecomputeMatches {
    pub const ID: InvariantId = InvariantId("inv-matview-consistent-with-recompute");
}

#[allow(async_fn_in_trait)]
impl<R, S> Invariant<R, S> for InvMatviewRecomputeMatches
where
    S: SutMatviews,
{
    fn id(&self) -> InvariantId {
        Self::ID
    }

    async fn check(&self, _: &R, sut: &S) -> InvariantResult {
        let first = sut.matview_recompute_snapshot().await;
        let settled =
            match fixed_point(Self::ID.0, first, || sut.matview_recompute_snapshot()).await {
                Ok(settled) => settled,
                Err(still_changing) => return InvariantResult::Fail(still_changing),
            };
        match Self::first_divergence(&settled) {
            None => InvariantResult::Ok,
            Some((name, matview, recompute)) => InvariantResult::Fail(format!(
                "[inv-matview-consistent-with-recompute] at a fixed point the IVM-maintained view \
                 disagrees with its own defining SELECT: a real matview drift.\n{}",
                Self::describe(name, matview, recompute)
            )),
        }
    }
}

impl InvMatviewRecomputeMatches {
    /// First view whose IVM-maintained rows differ from its recompute, if any.
    fn first_divergence(snapshot: &Snapshot) -> Option<Divergence<'_>> {
        snapshot.iter().find_map(|(name, matview, recompute)| {
            (matview != recompute).then_some((
                name.as_str(),
                matview.as_slice(),
                recompute.as_slice(),
            ))
        })
    }

    /// First-divergent-layer report: name the view, both row counts, and the
    /// first differing row on each side.
    fn describe(name: &str, matview: &[Vec<String>], recompute: &[Vec<String>]) -> String {
        let first_diff = matview
            .iter()
            .zip(recompute.iter())
            .find(|(m, r)| m != r)
            .map(|(m, r)| {
                format!("--- first differing row ---\nmatview:   {m:?}\nrecompute: {r:?}")
            })
            .unwrap_or_else(|| {
                // Same prefix, different length: the extra/missing tail row.
                let idx = matview.len().min(recompute.len());
                format!(
                    "--- length mismatch, first unmatched row (index {idx}) ---\nmatview:   \
                     {:?}\nrecompute: {:?}",
                    matview.get(idx),
                    recompute.get(idx),
                )
            });
        format!(
            "view `{name}`: matview has {} rows, recompute has {} rows\n{first_diff}",
            matview.len(),
            recompute.len(),
        )
    }
}
