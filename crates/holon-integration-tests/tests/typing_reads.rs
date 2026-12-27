//! Prints the SQL statements of one typing step, by live views, pages and
//! letters. It judges nothing.

use holon_api::EntityUri;
use holon_api::QueryLanguage;
use holon_integration_tests::pbt::composed::harness::ComposedSut;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2E;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2EMachine;
use holon_integration_tests::pbt::composed::wide_e2e::wide_e2e_ref;
use holon_integration_tests::pbt::query::QuerySource;
use holon_integration_tests::pbt::query::QueryTable;
use holon_integration_tests::pbt::query::TestQuery;
use holon_integration_tests::pbt::transitions::CreateBlockUnderFocus;
use holon_integration_tests::pbt::transitions::CreateDocument;
use holon_integration_tests::pbt::transitions::E2ETransition;
use holon_integration_tests::pbt::transitions::FocusEditableText;
use holon_integration_tests::pbt::transitions::SetupWatch;
use holon_integration_tests::pbt::transitions::TypeChars;
use holon_integration_tests::test_tracing::SpanCollector;
use holon_pbt_core::capabilities::RefSqlCardinality;
use proptest_state_machine::ReferenceStateMachine;
use proptest_state_machine::StateMachineTest;

const TEXTS: [&str; 9] = ["x", "a", "b", "ab", "cd", "abc", "def", "abcde", "fghij"];

fn typing_step(watches: usize, extra_pages: usize) {
    let collector = SpanCollector::global();
    let mut state = wide_e2e_ref();
    let mut sut = <ComposedSut<WideE2E> as StateMachineTest>::init_test(&state);
    let host = EntityUri::parse("block:typing-reads-host").expect("a block uri");
    let mut steps: Vec<E2ETransition> = (0..extra_pages)
        .map(|i| {
            E2ETransition::CreateDocument(CreateDocument {
                file_name: format!("typing_{i}.org"),
            })
        })
        .collect();
    steps.extend((0..watches).map(|i| {
        E2ETransition::SetupWatch(SetupWatch {
            query_id: format!("query-typing{i}"),
            query: TestQuery {
                table: QueryTable::Blocks,
                columns: vec!["id".to_string(), "content".to_string()],
                predicates: vec![],
                source: QuerySource::AllBlocks,
            },
            language: QueryLanguage::HolonSql,
        })
    }));
    steps.push(E2ETransition::CreateBlockUnderFocus(
        CreateBlockUnderFocus {
            content: "typing host".to_string(),
            id: Some(host.clone()),
        },
    ));
    steps.push(E2ETransition::FocusEditableText(FocusEditableText {
        block_id: host,
    }));
    let setup = steps.len();
    steps.extend(TEXTS.iter().map(|text| {
        E2ETransition::TypeChars(TypeChars {
            text: text.to_string(),
        })
    }));

    for (i, step) in steps.into_iter().enumerate() {
        assert!(
            WideE2EMachine::preconditions(&state, &step),
            "{step:?} is not allowed here"
        );
        state = WideE2EMachine::apply(state, &step);
        collector.reset();
        sut = <ComposedSut<WideE2E> as StateMachineTest>::apply(sut, &state, step);
        if i < setup {
            continue;
        }
        let metrics = collector.snapshot();
        let sql = collector.sql_breakdown();
        let distinct = |text: &str| {
            metrics
                .duplicate_reads
                .iter()
                .find(|d| d.sql == text)
                .map_or(1, |d| d.distinct_bindings)
        };
        let cell = format!(
            "{}\t{}\t{}\t{}",
            state.active_watch_count(),
            state.document_count(),
            i - setup,
            TEXTS[i - setup]
        );
        let store_writes: usize = sql
            .reads
            .iter()
            .chain(&sql.writes)
            .filter(|(text, _)| text.contains("INTO operation "))
            .map(|(_, count)| count)
            .sum();
        println!(
            "[typing]\tstep\t{cell}\t{store_writes}\t{}\t{}",
            metrics.sql_read_count,
            metrics.dedup_read_count()
        );
        for (text, count) in &sql.reads {
            println!(
                "[typing]\tread\t{cell}\t{count}\t{}\t{}",
                distinct(text),
                text.split_whitespace().collect::<Vec<_>>().join(" ")
            );
        }
        println!(
            "[typing]\torigins\t{cell}\n{}",
            collector.queries_by_origin()
        );
    }
}

#[test]
fn no_view_few_pages() {
    typing_step(0, 0);
}

#[test]
fn one_view_few_pages() {
    typing_step(1, 0);
}

#[test]
fn no_view_five_more_pages() {
    typing_step(0, 5);
}

#[test]
fn one_view_five_more_pages() {
    typing_step(1, 5);
}
