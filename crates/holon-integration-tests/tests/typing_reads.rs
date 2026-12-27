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

#[derive(Debug, PartialEq)]
enum EditorLeg {
    Cell,
    Dispatch,
}

const TEXTS: [&str; 9] = ["x", "a", "b", "ab", "cd", "abc", "def", "abcde", "fghij"];

fn typing_step(leg: EditorLeg, watches: usize, extra_pages: usize) {
    let collector = SpanCollector::global();
    if leg == EditorLeg::Dispatch {
        // One process for each test: nothing else reads the variable.
        unsafe { std::env::set_var("HOLON_TYPING_READS_DISPATCH", "1") };
    }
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
            "{leg:?}\t{}\t{}\t{}\t{}",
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
        for (origin, text) in reads_in_order(collector) {
            println!("[typing]\tsent\t{cell}\t{origin}\t{text}");
        }
    }
}

/// Every query span since the last reset, the test's own included: the spans
/// around it from the outside in, and its text.
fn reads_in_order(collector: &SpanCollector) -> Vec<(String, String)> {
    let spans = collector.finished_spans();
    let mut queries: Vec<_> = spans.iter().filter(|s| s.name == "query").collect();
    queries.sort_by_key(|s| s.start_time);
    queries
        .into_iter()
        .map(|query| {
            let mut chain = Vec::new();
            let mut parent = query.parent_span_id;
            while let Some(span) = spans.iter().find(|s| s.span_context.span_id() == parent) {
                chain.insert(0, span.name.to_string());
                parent = span.parent_span_id;
            }
            let text = query
                .attributes
                .iter()
                .find(|kv| kv.key.as_str() == "sql")
                .expect("a query span carries its text")
                .value
                .to_string();
            (
                chain.join(" > "),
                text.split_whitespace().collect::<Vec<_>>().join(" "),
            )
        })
        .collect()
}

#[test]
fn letters_into_the_cell() {
    typing_step(EditorLeg::Cell, 0, 0);
}

#[test]
fn whole_line_as_an_operation() {
    typing_step(EditorLeg::Dispatch, 0, 0);
}

#[test]
fn whole_line_one_view_five_more_pages() {
    typing_step(EditorLeg::Dispatch, 1, 5);
}
