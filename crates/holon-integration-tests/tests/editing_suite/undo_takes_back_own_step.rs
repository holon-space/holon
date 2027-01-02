//! The person's undo over the Loro block store: `holon::testing::person_undo`.
//!
//! The block is read from the Loro document, so no step but a click waits for
//! the SQL row, which follows the document later.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use holon::core::sql_write_authority::SqlWriteAuthority;
use holon::storage::BLOCK_WRITE_TABLE;
use holon::testing::person_undo::*;
use holon::testing::person_undo_page;
use holon::testing::person_undo_page::Counts;
use holon::testing::person_undo_page::Kind;
use holon::testing::person_undo_page::Page;
use holon::testing::person_undo_page::joins_with_lines_below;
use holon::testing::person_undo_page::splits_inside_a_text;
use holon::testing::person_undo_page::undo_gives_the_page_back;
use holon_api::ApiError;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::OpOrigin;
use holon_api::UndoOutcome;
use holon_api::Value;
use holon_api::repository::CoreOperations;
use holon_core::traits::WriteAuthorityReads;
use holon_integration_tests::test_environment::TestEnvironment;
use holon_loro::DocScope;
use holon_loro::LoroBlockOperations;
use holon_loro::TREE_NAME;
use holon_loro::loro_backend::LoroBackend;
use proptest::prelude::*;

/// Where the lines stand: below nothing, or in a page.
const ROOTS: [&str; 2] = ["sentinel:no_parent", "block:journals"];

async fn backend(app: &TestEnvironment) -> LoroBackend {
    let store = app.loro_doc_store().expect("a Loro session");
    let doc = store
        .read()
        .await
        .get_doc(DocScope::Global)
        .await
        .expect("global doc");
    LoroBackend::from_document(doc, Arc::new(holon_api::SystemClock))
}

async fn stored(app: &TestEnvironment, id: &str) -> Option<Doc> {
    let backend = backend(app).await;
    let page = async |id: &str| {
        let block = backend.get_block(id).await.expect("the page");
        (block.content.clone(), block.tags.to_vec())
    };
    let parent = async |id: &str| {
        let block = backend.get_block(id).await.expect("the block");
        block.parent_id.to_string()
    };
    match backend.get_block(id).await {
        Ok(block) => Some(Doc::new(
            block.parent_id.to_string(),
            block.content.clone(),
            block.collapsed,
            block.widget_only,
            block.block_type.map(|kind| kind.to_string()),
            &block.properties,
            Beside {
                pages: [page(PAGES[0][0]).await, page(PAGES[1][0]).await],
                places: [
                    parent(PAGES[1][0]).await,
                    parent("block:p1").await,
                    parent("block:p2").await,
                ],
            },
        )),
        Err(ApiError::BlockNotFound { .. }) => None,
        Err(e) => panic!("read {id}: {e:#}"),
    }
}

/// Runs `steps` on lines below `root`.
fn run(root: &str, steps: &[Step]) -> Result<(), TestCaseError> {
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    runtime.clone().block_on(async {
        let app = TestEnvironment::new(runtime.clone()).expect("environment");
        app.start_app(true).await.expect("start_app");
        create_blocks(app.engine(), root).await;
        let read = async || stored(&app, BLOCK).await.expect("the block");
        undo_takes_back_own_steps(app.engine(), read, steps).await
    })
}

#[test]
fn one_undo_takes_back_the_last_step_of_the_person_with_loro() {
    let red: Vec<String> = examples()
        .iter()
        .filter_map(|(name, steps)| Some(format!("{name}: {}", run(ROOTS[0], steps).err()?)))
        .collect();
    assert!(red.is_empty(), "{}", red.join("\n"));
    let config = ProptestConfig {
        cases: 8,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    proptest!(config, |(root in proptest::sample::select(&ROOTS[..]), steps in steps())| {
        run(root, &steps)?;
    });
}

#[test]
fn an_undone_delete_puts_a_line_back_below_nothing_with_loro() {
    let (runtime, app) = session();
    runtime.block_on(async {
        let read = async |id: &str| match backend(&app).await.get_block(id).await {
            Ok(block) => Some((block.parent_id.to_string(), block.content.clone())),
            Err(ApiError::BlockNotFound { .. }) => None,
            Err(e) => panic!("read {id}: {e:#}"),
        };
        a_deleted_line_goes_back_below_nothing(app.engine(), read).await;
    });
}

/// The typed fields read "not set" and `false` (or null) as one value, so the
/// shared property cannot tell them apart; the document can. Fixed cases: the
/// values before a write of the three fields are a closed set.
#[test]
fn undo_puts_back_what_the_document_held_before_a_typed_field_was_written() {
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    runtime.clone().block_on(async {
        let app = TestEnvironment::new(runtime.clone()).expect("environment");
        app.start_app(true).await.expect("start_app");
        create_blocks(app.engine(), "block:journals").await;
        let held = async |field: &str| {
            let read = backend(&app).await.stored_property(BLOCK, field).await;
            read.expect("read the document")
        };
        for (field, on, off) in [
            ("collapsed", Value::Boolean(true), Value::Boolean(false)),
            ("widget_only", Value::Boolean(true), Value::Boolean(false)),
            ("block_type", "person".into(), Value::Null),
        ] {
            let writes = [on.clone(), off, on];
            let mut before = Vec::new();
            for value in &writes {
                before.push(held(field).await);
                let params = [("id", BLOCK.into()), ("field", field.into())]
                    .into_iter()
                    .chain([("value", value.clone())])
                    .map(|(k, v)| (k.into(), v))
                    .collect();
                app.engine()
                    .execute_operation(
                        &EntityName::new("block"),
                        "set_field",
                        params,
                        OpOrigin::User,
                    )
                    .await
                    .unwrap_or_else(|e| panic!("{field} = {value:?}: {e:#}"));
            }
            assert_eq!(before[0], None, "{field} is not set at the start");
            for (k, before) in before.iter().enumerate().rev() {
                assert_eq!(
                    app.engine().undo().await.expect("undo"),
                    UndoOutcome::Applied
                );
                assert_eq!(&held(field).await, before, "{field} before write {k}");
            }
            for value in writes {
                assert_eq!(
                    app.engine().redo().await.expect("redo"),
                    UndoOutcome::Applied
                );
                assert_eq!(held(field).await, Some(value), "{field} after a redo");
            }
        }
    });
}

/// The row lags behind the document for a few milliseconds, so the drawn cases
/// meet the lag only at times. Here each field that the check reads meets it:
/// the row is put back by hand. Fixed cases, because these fields are a closed
/// list. No case here: delete, split, join, marks and tags.
#[test]
fn an_undo_does_not_depend_on_the_row_that_lags() {
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    runtime.clone().block_on(async {
        let app = TestEnvironment::new(runtime.clone()).expect("environment");
        app.start_app(true).await.expect("start_app");
        create_blocks(app.engine(), "block:journals").await;
        let old_row = format!(
            "UPDATE {BLOCK_WRITE_TABLE} SET parent_id = 'block:journals', content = 'old', \
             properties = '{{}}' WHERE id = '{BLOCK}'"
        );
        let no_row = format!("DELETE FROM {BLOCK_WRITE_TABLE} WHERE id = 'block:new'");
        let new = [("parent_id", "block:p2"), ("content", "word")];
        let field = |name, value| [("field", name), ("value", value)];
        let writes = [
            ("block:new", "create", &new[..], &no_row),
            (BLOCK, "move_block", &new[..1], &old_row),
            (BLOCK, "set_field", &field("content", "typed"), &old_row),
            (BLOCK, "set_field", &field("task_state", "DONE"), &old_row),
            (BLOCK, "set_field", &field("Probe", "value"), &old_row),
        ];
        let mut red = Vec::new();
        for (id, op, params, lag) in writes {
            let before = stored(&app, id).await;
            let case = format!("{op} {params:?}");
            let params = [&[("id", id)], params].concat();
            let params = params
                .into_iter()
                .map(|(key, value)| (key.into(), Value::String(value.into())));
            app.engine()
                .execute_operation(
                    &EntityName::new("block"),
                    op,
                    params.collect(),
                    OpOrigin::User,
                )
                .await
                .unwrap_or_else(|e| panic!("{case}: {e:#}"));
            assert_ne!(stored(&app, id).await, before, "{case}");
            app.settle().await;
            let rows = app.engine().db_handle().execute(lag, Vec::new()).await;
            assert_eq!(rows.expect("write the old row"), 1, "{case}");
            let outcome = app.engine().undo().await.expect("undo");
            if outcome != UndoOutcome::Applied || stored(&app, id).await != before {
                red.push(format!("{case}: {outcome:?}"));
            }
            app.settle().await;
        }
        assert!(red.is_empty(), "{}", red.join("\n"));
    });
}

/// The page in the document, then in the rows that follow it. Its file is not
/// read, and the file sync pauses between two writes of one file.
pub(crate) async fn page(app: &TestEnvironment, root: &EntityUri) -> Page {
    app.wait_for_loro_quiescence(Duration::from_secs(60)).await;
    let store = app.loro_doc_store().expect("a Loro session").clone();
    let document = LoroBlockOperations::new(store, Arc::new(holon_api::SystemClock));
    let rows = SqlWriteAuthority::new(app.engine().db_handle().clone());
    let copies: [&dyn WriteAuthorityReads; 2] = [&document, &rows];
    let mut page = Page::new();
    for copy in copies {
        let lines = copy.subtree(root).await.expect("read the page");
        page.push(lines.expect("the page"));
    }
    page
}

fn session() -> (Arc<tokio::runtime::Runtime>, TestEnvironment) {
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let app = runtime.block_on(async {
        let app = TestEnvironment::new(runtime.clone()).expect("environment");
        app.start_app(true).await.expect("start_app");
        app
    });
    (runtime, app)
}

/// The fixed cases, then drawn cases of `kind`, all in one session.
fn page_undo(kind: Kind) {
    let (runtime, app) = session();
    let number = std::cell::Cell::new(0);
    let counts = Counts::default();
    let run = |case: &person_undo_page::Case| {
        number.set(number.get() + 1);
        let read = async |root: &EntityUri| page(&app, root).await;
        runtime.block_on(undo_gives_the_page_back(
            app.engine(),
            "block:journals",
            number.get(),
            read,
            case,
            &counts,
        ))
    };
    let mut examples = person_undo_page::examples(kind);
    if let Kind::Split = kind {
        examples.extend(person_undo_page::loro_field_examples());
    }
    let red: Vec<String> = examples
        .iter()
        .filter_map(|case| Some(format!("{}: {}", case.name, run(case).err()?)))
        .collect();
    assert!(red.is_empty(), "{}", red.join("\n"));
    let config = ProptestConfig {
        cases: 16,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    proptest!(config, |(case in person_undo_page::cases(kind))| {
        run(&case)?;
    });
    counts.report("Loro store", kind);
}

#[test]
fn undo_walks_back_through_every_step_with_loro() {
    page_undo(Kind::Steps);
}

#[test]
fn undo_gives_a_deleted_line_back_whole_with_loro() {
    page_undo(Kind::Delete);
}

#[test]
fn undo_gives_joined_lines_back_whole_with_loro() {
    page_undo(Kind::Join);
}

#[test]
fn undo_gives_a_split_line_back_whole_with_loro() {
    page_undo(Kind::Split);
}

#[test]
fn a_line_of_another_kind_is_not_joined_with_loro() {
    page_undo(Kind::RefusedJoin);
}

/// Each node of the document whose id holds `page`, with its place and all it
/// holds but the time of its last write.
fn nodes(doc: &loro::LoroDoc, page: &str) -> Vec<String> {
    let tree = doc.get_tree(TREE_NAME);
    let mut nodes: Vec<String> = tree
        .get_nodes(false)
        .into_iter()
        .filter_map(|node| {
            let meta = tree.get_meta(node.id).expect("the meta map of a node");
            let mut held = meta.get_deep_value().into_map().expect("a map");
            held.make_mut().remove("updated_at");
            let mut held: Vec<String> = held.iter().map(|(k, v)| format!("{k}={v:?}")).collect();
            held.sort();
            let held = held.join(" ");
            let place = (node.parent, tree.fractional_index(node.id));
            held.contains(page).then(|| format!("{held} {place:?}"))
        })
        .collect();
    nodes.sort();
    nodes
}

/// The commits of `step` that leave another document than its last one, which
/// is the document with a part of the step.
async fn partial_commits(
    app: &TestEnvironment,
    name: &str,
    step: impl Future<Output = ()>,
) -> usize {
    let store = app.loro_doc_store().expect("a Loro session").clone();
    let document = store.read().await.get_doc(DocScope::Global).await;
    let document = document.expect("global doc");
    let commits = Arc::new(Mutex::new(Vec::new()));
    // ALLOW(loro_doc_escape): the callback only reads what a commit left.
    let doc = document.doc();
    let name = name.to_string();
    let subscription = doc.subscribe_root(Arc::new({
        let (doc, commits) = (doc.clone(), commits.clone());
        move |_| commits.lock().unwrap().push(nodes(&doc, &name))
    }));
    step.await;
    app.settle().await;
    drop(subscription);
    let commits = commits.lock().unwrap();
    let whole = commits.last().expect("the step commits");
    commits.iter().filter(|left| *left != whole).count()
}

#[test]
fn a_split_its_undo_and_its_redo_are_one_commit_each_with_loro() {
    let (runtime, app) = session();
    let number = std::cell::Cell::new(0);
    let config = ProptestConfig {
        cases: 16,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    proptest!(config, |(case in splits_inside_a_text())| {
        number.set(number.get() + 1);
        runtime.block_on(async {
            let read = async |root: &EntityUri| page(&app, root).await;
            let page = case.write(app.engine(), "block:journals", number.get(), read).await;
            let root = page.before[0][0].id.clone();
            // The new line has an id of its own, so its parent finds it.
            let name = root.id();
            let engine = app.engine();
            let split = partial_commits(&app, name, async {
                page.split(engine).await.expect("a split");
            })
            .await;
            let after = read(&root).await;
            page.is_split(&after)?;
            let applied = |outcome| assert!(matches!(outcome, Ok(UndoOutcome::Applied)), "{outcome:?}");
            let undo = partial_commits(&app, name, async { applied(engine.undo().await) }).await;
            page.is_as_before(&read(&root).await)?;
            let redo = partial_commits(&app, name, async { applied(engine.redo().await) }).await;
            page.is_split(&read(&root).await)?;
            prop_assert_eq!([split, undo, redo], [0, 0, 0], "commits with a part of split, undo, redo");
            Ok(())
        })?;
    });
}

/// Another device and a crash get the document as a commit leaves it, so no
/// commit of a join may leave a part of the join.
#[test]
fn a_join_with_lines_below_is_one_commit_with_loro() {
    let (runtime, app) = session();
    let number = std::cell::Cell::new(0);
    let config = ProptestConfig {
        cases: 16,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    proptest!(config, |(case in joins_with_lines_below())| {
        number.set(number.get() + 1);
        runtime.block_on(async {
            let read = async |root: &EntityUri| page(&app, root).await;
            let page = case.write(app.engine(), "block:journals", number.get(), read).await;
            let root = page.before[0][0].id.clone();
            let name = format!("{}-line", root.id());
            let parts = partial_commits(&app, &name, async {
                page.join(app.engine()).await.expect("a join");
            })
            .await;
            page.is_joined(&read(&root).await)?;
            prop_assert_eq!(parts, 0, "commits that leave a part of the join");
            Ok(())
        })?;
    });
}

/// A line with the text "`word` `rest`" and the state `state`.
#[derive(Debug, Clone)]
struct KeywordText {
    state: Option<&'static str>,
    word: &'static str,
    rest: String,
}

/// A task whose text starts with a task word, for example "TODO ab" in a line
/// that is DOING, keeps its text and its state through a step and its undo.
async fn keyword_text_survives(
    engine: &holon::api::backend_engine::BackendEngine,
    reads: &dyn WriteAuthorityReads,
    above: &str,
    n: usize,
    step: &str,
    KeywordText { state, word, rest }: &KeywordText,
) -> Result<(), TestCaseError> {
    let entity = EntityName::new("block");
    let id = |name: &str| format!("block:kw{n}-{name}");
    let text = format!("{word} {rest}");
    let p = |pairs: Vec<(&str, Value)>| -> holon_api::StorageEntity {
        pairs.into_iter().map(|(k, v)| (k.into(), v)).collect()
    };
    let first = p(vec![
        ("id", id("a").into()),
        ("parent_id", above.into()),
        ("content", "above".into()),
    ]);
    engine
        .execute_operation(&entity, "create", first, OpOrigin::Sync)
        .await
        .expect("create a");
    let mut second = p(vec![
        ("id", id("b").into()),
        ("parent_id", above.into()),
        ("content", text.clone().into()),
        ("after_block_id", id("a").into()),
    ]);
    if let Some(state) = *state {
        second.insert("task_state".into(), state.into());
    }
    engine
        .execute_operation(&entity, "create", second, OpOrigin::Sync)
        .await
        .expect("create b");
    let uri = EntityUri::parse(&id("b")).expect("uri");
    let read = async || {
        let line = reads.block(&uri).await.expect("read").expect("the line");
        (line.content.clone(), line.get_property("task_state"))
    };
    let before = read().await;
    let mut params = p(vec![("id", id("b").into())]);
    if step == "join_block" {
        params.insert("position".into(), 0_i64.into());
    }
    engine
        .execute_operation(&entity, step, params, OpOrigin::User)
        .await
        .expect("the step");
    let outcome = engine.undo().await;
    let after = read().await;
    prop_assert_eq!(
        &after,
        &before,
        "{} of a line, undo answered {:?}",
        step,
        outcome
    );
    Ok(())
}

fn keyword_texts() -> impl Strategy<Value = KeywordText> {
    let state = prop_oneof![
        Just(None),
        Just(Some("TODO")),
        Just(Some("DOING")),
        Just(Some("DONE"))
    ];
    (
        state,
        proptest::sample::select(vec!["TODO", "DOING", "DONE", "ab"]),
        "[a-z]{1,4}",
    )
        .prop_map(|(state, word, rest)| KeywordText { state, word, rest })
}

fn keyword_undo(step: &'static str) {
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let app = runtime.block_on(async {
        let app = TestEnvironment::new(runtime.clone()).expect("environment");
        app.start_app(true).await.expect("start_app");
        app
    });
    let store = app.loro_doc_store().expect("a Loro session").clone();
    let reads = holon_loro::LoroBlockOperations::new(store, Arc::new(holon_api::SystemClock));
    let number = std::cell::Cell::new(0);
    let run = |case: &KeywordText| {
        number.set(number.get() + 1);
        runtime.block_on(keyword_text_survives(
            app.engine(),
            &reads,
            "block:journals",
            number.get(),
            step,
            case,
        ))
    };
    let fixed = KeywordText {
        state: Some("DOING"),
        word: "TODO",
        rest: "ab".into(),
    };
    run(&fixed).unwrap_or_else(|e| panic!("fixed case: {e}"));
    let config = ProptestConfig {
        cases: 16,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    proptest!(config, |(case in keyword_texts())| { run(&case)?; });
}

#[test]
fn keyword_text_survives_an_undone_delete_with_loro() {
    keyword_undo("delete");
}

#[test]
fn keyword_text_survives_an_undone_join_with_loro() {
    keyword_undo("join_block");
}
