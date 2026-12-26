//! `inv-receiver-org-render-fixed-point` — the phone side's org files equal the
//! render of its store: `inv-org-render-fixed-point`'s oracle, on the receiver.
//!
//! @pbt oracle roundtrip — render(SQL) == on-disk bytes on the receiver, with
//!   the bounded wait of `inv-org-render-fixed-point`.
//! @pbt covers two-instance-org-projection — the receiver writes org files and
//!   has no watcher, so a file it writes wrong stays wrong.
//! @pbt slips-if-removed the slice judges only the owner's org files, so a
//!   receiver that writes stale or partial files after a sync is never seen.

use holon_pbt_core::capabilities::CopiesByFile;
use holon_pbt_core::capabilities::RefCopies;
use holon_pbt_core::capabilities::SutOrgRender;
use holon_pbt_core::invariant::Invariant;
use holon_pbt_core::invariant::InvariantId;
use holon_pbt_core::invariant::InvariantResult;

use crate::pbt::composed::two_instance::SutPairSides;
use crate::pbt::invariants::bodies::org_render_fixed_point::InvOrgRenderFixedPoint;

pub struct InvReceiverOrgRenderFixedPoint;

impl InvReceiverOrgRenderFixedPoint {
    pub const ID: InvariantId = InvariantId("inv-receiver-org-render-fixed-point");
}

/// The receiver's render pairs, seen through the cap the shared oracle reads.
struct ReceiverRender<'a, S>(&'a S);

#[async_trait::async_trait(?Send)]
impl<S: SutPairSides> SutOrgRender for ReceiverRender<'_, S> {
    async fn snapshot_org_render_pairs(
        &self,
        copies: &CopiesByFile,
    ) -> Vec<(String, String, String)> {
        self.0.org_render_pairs(false, copies).await
    }

    async fn vault_root(&self) -> std::path::PathBuf {
        unreachable!("the render fixed point judges no file name")
    }
}

#[allow(async_fn_in_trait)]
impl<R: RefCopies, S: SutPairSides> Invariant<R, S> for InvReceiverOrgRenderFixedPoint {
    fn id(&self) -> InvariantId {
        Self::ID
    }

    async fn check(&self, reference: &R, sut: &S) -> InvariantResult {
        match InvOrgRenderFixedPoint
            .check(reference, &ReceiverRender(sut))
            .await
        {
            InvariantResult::Fail(msg) => {
                InvariantResult::Fail(format!("[inv-receiver-org-render-fixed-point] {msg}"))
            }
            other => other,
        }
    }
}
