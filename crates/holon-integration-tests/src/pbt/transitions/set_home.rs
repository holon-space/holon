//! Transition: change the Home setting, the Main Panel layout block's
//! `:home:` property.
//!
//! @pbt rung dispatch
//!   UNFAITHFUL SHORTCUT: `apply_set_home` dispatches the property editor's
//!   `block.set_field` directly, bypassing the editor gesture.
//! @pbt covers nav-home — Go Home follows the setting: another page, a
//!   dangling id, or no setting (the `home-not-set` condition)

use holon_api::EntityUri;
use holon_pbt_core::TransitionFactory;
use holon_pbt_core::TransitionRef;
use holon_pbt_core::capabilities::RefBlockTree;
use holon_pbt_core::capabilities::RefLayout;
use holon_pbt_core::capabilities::RefLifecycle;
use holon_pbt_core::capabilities::RefNavHistoryMut;
use holon_pbt_core::capabilities::SutNavHistoryWrite;
use holon_pbt_core::validation::Reason;
use holon_pbt_core::validation::check;
use proptest::prelude::*;
use proptest::strategy::BoxedStrategy;
use validated::Validated;

use crate::pbt::ref_caps::nav::MAIN_PANEL_ID;
#[cfg(feature = "otel-testing")]
use crate::pbt::transition_budgets::MutationKind;
#[cfg(feature = "otel-testing")]
use crate::pbt::transition_budgets::expected_sql_for_kind;

/// A page id no block carries: the dangling setting.
pub const DANGLING_HOME: &str = "no-such-home-page";

/// Set `:home:` to a bare page id, or remove it with `None`.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, holon_macros::StepVocabulary)]
#[step_template("I set Home to {home}")]
pub struct SetHome {
    pub home: Option<String>,
}

impl<R: RefLifecycle + RefLayout + RefBlockTree + RefNavHistoryMut> TransitionFactory<R>
    for SetHome
{
    fn required_caps() -> Vec<::holon_pbt_core::composition::CapId> {
        Self::declared_caps()
    }

    type Reason = Reason;
    fn weighted_generator(state: &R) -> Validated<(u32, BoxedStrategy<Self>), Reason> {
        let mut homes: Vec<Option<String>> = state
            .all_block_ids()
            .into_iter()
            .filter(|id| state.is_page_block(id))
            .map(|id| Some(id.id().to_string()))
            .collect();
        homes.push(Some(DANGLING_HOME.to_string()));
        homes.push(None);
        let probe = SetHome { home: None };
        probe.preconditions(state).map(|_| {
            let strat = proptest::sample::select(homes)
                .prop_map(|home| SetHome { home })
                .boxed();
            (1, strat)
        })
    }
}

impl<R: RefLifecycle + RefLayout + RefBlockTree + RefNavHistoryMut> TransitionRef<R> for SetHome {
    type Reason = Reason;

    fn preconditions(&self, state: &R) -> Validated<(), Reason> {
        let checks: Vec<Validated<(), Reason>> = vec![
            check(state.app_started(), Reason::AppNotStarted),
            check(
                state
                    .all_block_ids()
                    .contains(&EntityUri::block(MAIN_PANEL_ID)),
                Reason::NoHomeSettingBlock,
            ),
        ];
        checks
            .into_iter()
            .collect::<Validated<Vec<()>, _>>()
            .map(|_| ())
    }

    fn apply_to_ref(&self, state: &mut R) {
        state.nav_set_home(self.home.as_deref());
    }
}

crate::cap_transition! {
    SetHome: SutNavHistoryWrite,
    where R: [ RefLifecycle + RefLayout + RefBlockTree + RefNavHistoryMut ],
    |me, _state, sut| {
        sut.apply_set_home(me.home.as_deref()).await;
    }
    sql_budget: |_me, state| {
        expected_sql_for_kind(
            MutationKind::Update,
            state.active_watch_count(),
            state.block_count(),
            state.document_count(),
        )
    }
}
