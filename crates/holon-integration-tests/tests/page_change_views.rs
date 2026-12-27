//! Prints the DDL statements, views and watchers of page changes in one
//! session and after a restart, and the cost of a typed letter beside many
//! views. It judges nothing.

use std::collections::HashMap;

use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::OpOrigin;
use holon_api::OperationEngine;
use holon_api::Region;
use holon_api::Value;
use holon_integration_tests::pbt::composed::boot_phases::measure;
use holon_integration_tests::pbt::composed::harness::ComposedSut;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2E;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2EMachine;
use holon_integration_tests::pbt::composed::wide_e2e::wide_e2e_ref;
use holon_integration_tests::pbt::reference_state::ReferenceState;
use holon_integration_tests::pbt::transitions::CreateBlockUnderFocus;
use holon_integration_tests::pbt::transitions::E2ETransition;
use holon_integration_tests::pbt::transitions::FocusEditableText;
use holon_integration_tests::pbt::transitions::NavigateFocus;
use holon_integration_tests::pbt::transitions::Reboot;
use holon_integration_tests::pbt::transitions::TypeChars;
use holon_integration_tests::test_tracing::SpanCollector;
use holon_pbt_core::capabilities::RefBlockTree;
use holon_pbt_core::capabilities::RefLayout;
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
    fn boot() -> Self {
        let state = wide_e2e_ref();
        let sut = <ComposedSut<WideE2E> as StateMachineTest>::init_test(&state);
        Self { sut, state }
    }

    /// Views in the store (all, one for each watched block), views and leases
    /// that the database actor owns, running watchers.
    fn counts(&self) -> String {
        let handle = self.sut.handle();
        let db = handle.engine().expect("a Turso boot").db_handle();
        let views = |filter: &str| {
            self.sut
                .runtime()
                .block_on(db.query(
                    &format!(
                        "SELECT name FROM sqlite_master WHERE type='view' AND name LIKE \
                         'watch_view_%' {filter}"
                    ),
                    HashMap::new(),
                ))
                .expect("list the views")
                .len()
        };
        let owned = db.matview_stats();
        format!(
            "{}\t{}\t{}\t{}\t{}",
            views(""),
            views("AND sql LIKE '%OR parent_id = ''%'"),
            owned.leased_views,
            owned.active_leases,
            handle
                .reactive()
                .expect("a frontend")
                .active_watcher_count()
        )
    }

    fn apply(self, step: E2ETransition) -> Self {
        assert!(
            WideE2EMachine::preconditions(&self.state, &step),
            "{step:?} is not allowed here"
        );
        let state = WideE2EMachine::apply(self.state, &step);
        SpanCollector::global().reset();
        let sut = <ComposedSut<WideE2E> as StateMachineTest>::apply(self.sut, &state, step);
        Self { sut, state }
    }

    fn step(self, name: &str, step: E2ETransition) -> Self {
        let session = self.apply(step);
        let collector = SpanCollector::global();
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
        println!("[page]\tcounts\t{name}\t{}", session.counts());
        session
    }
}

/// Each kill leaves the files of a session with one more page open.
#[test]
fn views_after_two_kills() {
    let mut session = Session::boot();
    let peers = session.sut.primary_peer_ids().clone();
    println!("[page]\tcounts\tkill: start\t{}", session.counts());
    let pages: Vec<EntityUri> = session
        .state
        .all_block_ids()
        .into_iter()
        .filter(|id| session.state.is_page_block(id))
        .filter(|id| WideE2EMachine::preconditions(&session.state, &go_to(id)))
        .take(3)
        .collect();
    for (i, page) in pages.iter().enumerate() {
        session = session.step(&format!("kill: page {} open", i + 1), go_to(page));
        session.sut.settle_projections();
        let left = session
            .sut
            .handle()
            .frontend()
            .expect("a frontend")
            .killed_now();
        drop(session);
        let state = wide_e2e_ref();
        let sut = ComposedSut::<WideE2E>::boot_restored(&state, &left, &peers);
        session = Session { sut, state };
        println!(
            "[page]\tcounts\tkill: start after kill {}\t{}",
            i + 1,
            session.counts()
        );
    }
}

#[test]
fn page_changes_and_a_restart() {
    let mut session = Session::boot();
    println!("[page]\tcounts\tstart\t{}", session.counts());
    let state = &session.state;
    let pages: Vec<EntityUri> = state
        .all_block_ids()
        .into_iter()
        .filter(|id| state.is_page_block(id))
        .filter(|id| WideE2EMachine::preconditions(state, &go_to(id)))
        .collect();
    println!("[page]\tpages\t{pages:?}");
    assert!(pages.len() >= 4, "only {} pages to go to", pages.len());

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

#[test]
fn one_letter_beside_many_views() {
    let host = EntityUri::parse("block:many-views-host").expect("a block uri");
    let mut session = Session::boot()
        .step(
            "create",
            E2ETransition::CreateBlockUnderFocus(CreateBlockUnderFocus {
                content: "host".to_string(),
                id: Some(host.clone()),
            }),
        )
        .step(
            "focus",
            E2ETransition::FocusEditableText(FocusEditableText { block_id: host }),
        );
    let letter = |text: &str| {
        E2ETransition::TypeChars(TypeChars {
            text: text.to_string(),
        })
    };
    session = session.step("warm-up", letter("x"));

    let mut held = Vec::new();
    for views in [0, 100, 1000] {
        let engine = session.sut.handle().engine().expect("a Turso boot").clone();
        for i in held.len()..views {
            // The text that `watch_ui` sends for one block.
            let sql = format!(
                "SELECT * FROM block WHERE id = 'block:absent-{i}' OR parent_id = \
                 'block:absent-{i}'"
            );
            held.push(
                session
                    .sut
                    .runtime()
                    .block_on(engine.subscribe_sql(&sql))
                    .expect("open a view"),
            );
        }
        drop(engine);
        for text in ["a", "b", "c", "d", "e"] {
            let name = format!("letter beside {views}");
            let (after, costs) = measure(|| session.apply(letter(text)));
            session = after;
            print!("{}", costs.lines(&name));
        }
        println!("[page]\tcounts\tbeside {views}\t{}", session.counts());
    }
}

/// Time of the view that a watcher opens, over blocks that exist.
fn new_views_in_a_vault_of(blocks: usize) {
    // One process for each test: nothing else reads the variable.
    unsafe { std::env::set_var("HOLON_BOOT_FILLER_BLOCKS", blocks.to_string()) };
    let session = Session::boot();
    session.sut.settle_projections();
    let engine = session.sut.handle().engine().expect("a Turso boot").clone();
    let mut held = Vec::new();
    for i in 0..10 {
        let sql = format!(
            "SELECT * FROM block WHERE id = 'block:archive-{i}' OR parent_id = 'block:archive-{i}'"
        );
        let (stream, costs) = measure(|| {
            session
                .sut
                .runtime()
                .block_on(engine.subscribe_sql(&sql))
                .expect("open a view")
        });
        held.push(stream);
        print!("{}", costs.lines(&format!("new view in {blocks}")));
    }
}

#[test]
fn new_views_in_a_vault_of_500() {
    new_views_in_a_vault_of(500);
}

#[test]
fn new_views_in_a_vault_of_2000() {
    new_views_in_a_vault_of(2000);
}

#[test]
fn new_views_in_a_vault_of_5000() {
    new_views_in_a_vault_of(5000);
}

#[test]
fn one_visit_to_a_page_with_many_parts() {
    // One process for each test: nothing else reads the variable.
    unsafe { std::env::set_var("HOLON_MANY_PARTS", "1") };
    let session = Session::boot();
    session.sut.settle_projections();
    println!("[page]\tcounts\tparts: start\t{}", session.counts());
    let engine = session.sut.handle().engine().expect("a Turso boot").clone();
    for page in ["many-parts", "archive", "many-parts"] {
        SpanCollector::global().reset();
        let params = HashMap::from([
            ("region".into(), Value::String("main".to_string())),
            ("block_id".into(), Value::String(format!("block:{page}"))),
        ]);
        session
            .sut
            .runtime()
            .block_on(engine.execute_operation(
                &EntityName::new("navigation"),
                "focus",
                params,
                OpOrigin::User,
            ))
            .expect("open the page");
        session.sut.settle_projections();
        for (text, count) in &SpanCollector::global().sql_breakdown().ddl {
            println!(
                "[page]\tddl\tparts: {page}\t{count}\t{}",
                text.split_whitespace().collect::<Vec<_>>().join(" ")
            );
        }
        println!("[page]\tcounts\tparts: {page}\t{}", session.counts());
    }
}
