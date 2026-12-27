//! Prints the DDL statements of page changes in one session and after a
//! restart. It judges nothing.

use holon_api::EntityUri;
use holon_api::Region;
use holon_integration_tests::pbt::composed::harness::ComposedSut;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2E;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2EMachine;
use holon_integration_tests::pbt::composed::wide_e2e::wide_e2e_ref;
use holon_integration_tests::pbt::reference_state::ReferenceState;
use holon_integration_tests::pbt::transitions::E2ETransition;
use holon_integration_tests::pbt::transitions::NavigateFocus;
use holon_integration_tests::pbt::transitions::Reboot;
use holon_integration_tests::test_tracing::SpanCollector;
use holon_pbt_core::capabilities::RefBlockTree;
use proptest_state_machine::ReferenceStateMachine;
use proptest_state_machine::StateMachineTest;

fn go_to(page: &EntityUri) -> E2ETransition {
    E2ETransition::NavigateFocus(NavigateFocus {
        region: Region::Main,
        block_id: page.clone(),
    })
}

struct Session {
    sut: ComposedSut<WideE2E>,
    state: ReferenceState,
}

impl Session {
    fn step(self, name: &str, step: E2ETransition) -> Self {
        assert!(
            WideE2EMachine::preconditions(&self.state, &step),
            "{step:?} is not allowed here"
        );
        let state = WideE2EMachine::apply(self.state, &step);
        let collector = SpanCollector::global();
        collector.reset();
        let sut = <ComposedSut<WideE2E> as StateMachineTest>::apply(self.sut, &state, step);
        let sql = collector.sql_breakdown();
        let count = |statements: &[(String, usize)]| -> usize {
            statements.iter().map(|(_, count)| count).sum()
        };
        println!(
            "[page]\tstep\t{name}\t{}\t{}",
            count(&sql.ddl),
            count(&sql.reads)
        );
        for (text, count) in &sql.ddl {
            println!(
                "[page]\tddl\t{name}\t{count}\t{}",
                text.split_whitespace().collect::<Vec<_>>().join(" ")
            );
        }
        Self { sut, state }
    }
}

#[test]
fn page_changes_and_a_restart() {
    let state = wide_e2e_ref();
    let sut = <ComposedSut<WideE2E> as StateMachineTest>::init_test(&state);
    let pages: Vec<EntityUri> = state
        .all_block_ids()
        .into_iter()
        .filter(|id| state.is_page_block(id))
        .filter(|id| WideE2EMachine::preconditions(&state, &go_to(id)))
        .collect();
    println!("[page]\tpages\t{pages:?}");
    assert!(pages.len() >= 4, "only {} pages to go to", pages.len());

    let mut session = Session { sut, state };
    for (i, page) in pages.iter().take(4).enumerate() {
        session = session.step(&format!("page {} first time", i + 1), go_to(page));
    }
    for i in [0, 1] {
        session = session.step(&format!("page {} again", i + 1), go_to(&pages[i]));
    }
    session = session.step("restart", E2ETransition::Reboot(Reboot));
    for i in [0, 1] {
        session = session.step(&format!("page {} after restart", i + 1), go_to(&pages[i]));
    }
}
