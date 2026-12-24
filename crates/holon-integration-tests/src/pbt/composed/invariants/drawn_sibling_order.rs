//! `inv-drawn-sibling-order` wired into the composed catalog.

use holon_pbt_core::RunMode;
use holon_pbt_core::capabilities::RefBlockTree;
use holon_pbt_core::capabilities::RefFocus;
use holon_pbt_core::capabilities::RefJournalFeed;
use holon_pbt_core::capabilities::RefLayout;
use holon_pbt_core::capabilities::RefNavHistory;
use holon_pbt_core::capabilities::RefToggle;
use holon_pbt_core::capabilities::SutExpandedRender;
use holon_pbt_core::capabilities::SutRenderer;
use holon_pbt_core::capabilities::SutSqlProjection;
use holon_pbt_core::composition::Attribution;
use holon_pbt_core::composition::BridgedInvariant;
use holon_pbt_core::composition::CapId;
use holon_pbt_core::composition::CapInvariant;
use holon_pbt_core::composition::Layer;
use holon_pbt_core::composition::Needs;

use crate::pbt::invariants::bodies::drawn_sibling_order::InvDrawnSiblingOrder;

pub fn wire() -> Box<dyn CapInvariant> {
    Box::new(BridgedInvariant::new(
        InvDrawnSiblingOrder,
        RunMode::Strict,
        Needs {
            sut_present: vec![
                CapId::of::<dyn SutRenderer>(),
                CapId::of::<dyn SutExpandedRender>(),
                CapId::of::<dyn SutSqlProjection>(),
            ],
            sut_absent: Vec::new(),
            ref_present: vec![
                CapId::of::<dyn RefBlockTree>(),
                CapId::of::<dyn RefFocus>(),
                CapId::of::<dyn RefJournalFeed>(),
                CapId::of::<dyn RefLayout>(),
                CapId::of::<dyn RefNavHistory>(),
                CapId::of::<dyn RefToggle>(),
            ],
        },
        Attribution::at(Layer::ViewModel, file!()),
    ))
}
