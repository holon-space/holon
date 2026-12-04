//! `inv-main-panel-shows-home` wired into the composed catalog. `Needs
//! SutFocus` (the `current_focus` matview) and `RefFocus + RefNavHistory`
//! (the Main focus; the Home setting and the last transition).

use holon_pbt_core::RunMode;
use holon_pbt_core::capabilities::RefFocus;
use holon_pbt_core::capabilities::RefNavHistory;
use holon_pbt_core::capabilities::SutFocus;
use holon_pbt_core::composition::Attribution;
use holon_pbt_core::composition::BridgedInvariant;
use holon_pbt_core::composition::CapId;
use holon_pbt_core::composition::CapInvariant;
use holon_pbt_core::composition::Layer;
use holon_pbt_core::composition::Needs;

use crate::pbt::invariants::bodies::main_panel_shows_home::InvMainPanelShowsHome;

pub fn wire() -> Box<dyn CapInvariant> {
    Box::new(BridgedInvariant::new(
        InvMainPanelShowsHome,
        RunMode::Strict,
        Needs {
            sut_present: vec![CapId::of::<dyn SutFocus>()],
            sut_absent: Vec::new(),
            ref_present: vec![
                CapId::of::<dyn RefFocus>(),
                CapId::of::<dyn RefNavHistory>(),
            ],
        },
        Attribution::at(Layer::ViewModel, file!()),
    ))
}
