//! `inv-main-panel-shows-home`.
//!
//! @pbt oracle correspondence
//! @pbt covers home-on-boot-and-go-home — after a first launch or a Go Home,
//!   and after a restart that keeps Main on Home, the Main panel root is the
//!   page the `:home:` setting names
//! @pbt slips-if-removed Go Home or the first launch writes a NULL history row
//!   (an empty main panel) while the reference nav model drifts with it
//!
//! Judges the SUT against the Home SETTING, not against the reference
//! navigation history: `inv-navigation-focus` compares the two histories, so a
//! fault both share passes it. A missing or dangling Home skips here;
//! `inv-conditions-match-ref` judges its disclosure.

use holon_pbt_core::capabilities::CapRegion;
use holon_pbt_core::capabilities::RefFocus;
use holon_pbt_core::capabilities::RefNavHistory;
use holon_pbt_core::capabilities::SutFocus;
use holon_pbt_core::invariant::Invariant;
use holon_pbt_core::invariant::InvariantId;
use holon_pbt_core::invariant::InvariantResult;

pub struct InvMainPanelShowsHome;

impl InvMainPanelShowsHome {
    pub const ID: InvariantId = InvariantId("inv-main-panel-shows-home");
}

/// Transitions that always end on Home when Home resolves.
const GOES_HOME: [&str; 2] = ["StartApp", "NavigateHome"];

/// Transitions that boot the app again on the same store.
const REBOOTS: [&str; 8] = [
    "Reboot",
    "CrashRestart",
    "EpochFlipRejected",
    "DeleteHeadlineWhileOff",
    "ReleaseDatabaseAndRestart",
    "RebootAfterUpgrade",
    "RebootWhileDatabaseHeld",
    "RebootWithBacklogHeld",
];

#[allow(async_fn_in_trait)]
impl<R, S> Invariant<R, S> for InvMainPanelShowsHome
where
    R: RefFocus + RefNavHistory,
    S: SutFocus,
{
    fn id(&self) -> InvariantId {
        Self::ID
    }

    async fn check(&self, ref_: &R, sut: &S) -> InvariantResult {
        let Some(kind) = ref_.last_transition() else {
            return InvariantResult::Skipped("no transition yet".into());
        };
        let Ok(home) = ref_.home_target() else {
            return InvariantResult::Skipped("no Home page: the condition is judged".into());
        };
        let judged = GOES_HOME.contains(&kind)
            || (REBOOTS.contains(&kind)
                && ref_.current_focus(CapRegion::Main).as_ref() == Some(&home));
        if !judged {
            return InvariantResult::Skipped(format!("{kind} does not go Home"));
        }
        let main = sut
            .current_focus_rows()
            .await
            .into_iter()
            .find(|(region, _)| region == "main")
            .and_then(|(_, block)| block);
        if main.as_deref() == Some(home.as_str()) {
            InvariantResult::Ok
        } else {
            InvariantResult::Fail(format!(
                "[inv-main-panel-shows-home] after {kind} the Main panel root is {main:?}, \
                 but :home: names {home}"
            ))
        }
    }
}
