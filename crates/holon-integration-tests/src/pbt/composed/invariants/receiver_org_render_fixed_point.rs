//! `inv-receiver-org-render-fixed-point`, wired for any slice that supplies
//! `SutPairSides`: only the two-instance slice does.

use holon_pbt_core::RunMode;
use holon_pbt_core::capabilities::RefCopies;
use holon_pbt_core::composition::Attribution;
use holon_pbt_core::composition::BridgedInvariant;
use holon_pbt_core::composition::CapId;
use holon_pbt_core::composition::CapInvariant;
use holon_pbt_core::composition::Layer;
use holon_pbt_core::composition::Needs;

use crate::pbt::composed::two_instance::SutPairSides;
use crate::pbt::invariants::bodies::receiver_org_render_fixed_point::InvReceiverOrgRenderFixedPoint;

pub fn wire() -> Box<dyn CapInvariant> {
    Box::new(BridgedInvariant::new(
        InvReceiverOrgRenderFixedPoint,
        RunMode::Strict,
        Needs {
            sut_present: vec![CapId::of::<dyn SutPairSides>()],
            sut_absent: Vec::new(),
            ref_present: vec![CapId::of::<dyn RefCopies>()],
        },
        Attribution::at(Layer::OrgRoundTrip, file!()),
    ))
}
