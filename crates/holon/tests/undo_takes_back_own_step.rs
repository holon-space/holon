//! The person's undo over the SQL block store: `holon::testing::person_undo`.

use std::collections::HashMap;

use holon::api::backend_engine::BackendEngine;
use holon::core::sql_write_authority::SqlWriteAuthority;
use holon::storage::BLOCK_WRITE_TABLE;
use holon::testing::person_undo::*;
use holon::testing::person_undo_page;
use holon::testing::person_undo_page::Counts;
use holon::testing::person_undo_page::JoinWithLinesBelow;
use holon::testing::person_undo_page::Kind;
use holon::testing::person_undo_page::Page;
use holon::testing::person_undo_page::SplitInsideAText;
use holon::testing::person_undo_page::joins_with_lines_below;
use holon::testing::person_undo_page::splits_inside_a_text;
use holon::testing::person_undo_page::undo_gives_the_page_back;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::OpOrigin;
use holon_api::UndoOutcome;
use holon_api::Value;
use holon_core::traits::WriteAuthorityReads;
use proptest::prelude::*;
use tokio::runtime::Runtime;

use crate::undo_move_block_e2e::block_engine;
use crate::undo_move_block_e2e::cases;
use crate::undo_move_block_e2e::create_block;
use crate::undo_move_block_e2e::runtime;

/// The cases of a test share one runtime: an engine keeps the open files of its
/// runtime for the life of the process, also after this stop.
async fn close(engine: &BackendEngine) {
    let stopped = engine.db_handle().shutdown().await;
    stopped.expect("stop the database");
}

fn run(runtime: &Runtime, steps: &[Step]) -> Result<(), TestCaseError> {
    runtime.block_on(async {
        let engine = block_engine().await;
        create_blocks(&engine, "sentinel:no_parent").await;
        let result = undo_takes_back_own_steps(
            &engine,
            async || projected(&engine).await.expect("the row"),
            steps,
        )
        .await;
        close(&engine).await;
        result
    })
}

#[test]
fn one_undo_takes_back_the_last_step_of_the_person() {
    let runtime = runtime();
    let red: Vec<String> = examples()
        .iter()
        .filter_map(|(name, steps)| Some(format!("{name}: {}", run(&runtime, steps).err()?)))
        .collect();
    assert!(red.is_empty(), "{}", red.join("\n"));
    proptest!(cases(64), |(steps in steps())| {
        run(&runtime, &steps)?;
    });
}

#[test]
fn an_undone_delete_puts_a_line_back_below_nothing() {
    runtime().block_on(async {
        let engine = block_engine().await;
        let read = async |id: &str| {
            let sql =
                format!("SELECT parent_id, content FROM {BLOCK_WRITE_TABLE} WHERE id = '{id}'");
            let rows = engine.db_handle().query(&sql, HashMap::new()).await;
            let rows = rows.expect("read the line");
            let row = rows.first()?;
            let text = |column: &str| row[column].as_string_owned().expect("text");
            Some((text("parent_id"), text("content")))
        };
        a_deleted_line_goes_back_below_nothing(&engine, read).await;
        close(&engine).await;
    });
}

async fn block_op(engine: &BackendEngine, op: &str, params: &[(&str, &str)], origin: OpOrigin) {
    let params = params
        .iter()
        .map(|(key, value)| ((*key).into(), Value::String((*value).into())))
        .collect();
    engine
        .execute_operation(&EntityName::new("block"), op, params, origin)
        .await
        .unwrap_or_else(|e| panic!("{op}: {e:#}"));
}

/// Each block with its parent and the copies it absorbed.
async fn places(engine: &BackendEngine) -> Vec<[Option<String>; 3]> {
    let sql = format!(
        "SELECT id, parent_id, json_extract(properties, '$.merged_from') AS absorbed \
         FROM {BLOCK_WRITE_TABLE} ORDER BY id"
    );
    let rows = engine.db_handle().query(&sql, HashMap::new()).await;
    rows.expect("read the blocks")
        .iter()
        .map(|row| {
            ["id", "parent_id", "absorbed"].map(|key| row.get(key).and_then(Value::as_string_owned))
        })
        .collect()
}

/// A merge writes `merged_from` of the copy that stays once for each copy it
/// removes, so one step of the person writes that field `copies` times.
fn merge_of_copies(
    runtime: &Runtime,
    copies: usize,
    agent_writes: bool,
) -> Result<(), TestCaseError> {
    runtime.block_on(async {
        let engine = block_engine().await;
        let result = merge_and_undo(&engine, copies, agent_writes).await;
        close(&engine).await;
        result
    })
}

async fn merge_and_undo(
    engine: &BackendEngine,
    copies: usize,
    agent_writes: bool,
) -> Result<(), TestCaseError> {
    for (id, content) in [("block:k", "list"), ("block:d", "list")] {
        create_block(engine, id, "sentinel:no_parent", content).await;
    }
    create_block(engine, "block:c0", "block:k", "water").await;
    for n in 1..=copies {
        create_block(engine, &format!("block:c{n}"), "block:d", "water").await;
    }
    let apart = places(engine).await;
    let sides = [("canonical", "block:k"), ("duplicate", "block:d")];
    block_op(engine, "merge_blocks", &sides, OpOrigin::User).await;
    let merged = places(engine).await;
    prop_assert_ne!(&merged, &apart);

    if agent_writes {
        let agent = OpOrigin::Agent {
            session_id: "s".into(),
            tool_call_id: "t".into(),
        };
        let write = [
            ("id", "block:c0"),
            ("field", "merged_from"),
            ("value", "block:other 1"),
        ];
        block_op(engine, "set_field", &write, agent).await;
        let written = places(engine).await;
        let outcome = engine.undo().await.expect("undo");
        prop_assert!(
            matches!(outcome, UndoOutcome::StaleDropped { .. }),
            "undo after the agent's write: {outcome:?}"
        );
        prop_assert_eq!(places(engine).await, written);
        return Ok(());
    }
    for _ in 0..2 {
        prop_assert_eq!(engine.undo().await.expect("undo"), UndoOutcome::Applied);
        prop_assert_eq!(places(engine).await, apart.clone());
        prop_assert_eq!(engine.redo().await.expect("redo"), UndoOutcome::Applied);
        prop_assert_eq!(places(engine).await, merged.clone());
    }
    Ok(())
}

#[test]
fn undo_takes_back_a_step_that_writes_one_field_several_times() {
    let runtime = runtime();
    let red: Vec<String> = [(1, false), (2, false), (2, true)]
        .into_iter()
        .filter_map(|(copies, agent)| {
            Some(format!(
                "{copies} removed copies, agent writes {agent}: {}",
                merge_of_copies(&runtime, copies, agent).err()?
            ))
        })
        .collect();
    assert!(red.is_empty(), "{}", red.join("\n"));
    proptest!(cases(16), |(copies in 1..5_usize, agent in any::<bool>())| {
        merge_of_copies(&runtime, copies, agent)?;
    });
}

async fn page(engine: &BackendEngine, root: &EntityUri) -> Page {
    let authority = SqlWriteAuthority::new(engine.db_handle().clone());
    let page = authority.subtree(root).await.expect("read the page");
    vec![page.expect("the page")]
}

/// The fixed cases, then `drawn` cases of `kind`, all on one engine.
fn page_undo(kind: Kind) {
    let runtime = runtime();
    let engine = runtime.block_on(block_engine());
    let number = std::cell::Cell::new(0);
    let counts = Counts::default();
    let run = |case: &person_undo_page::Case| {
        number.set(number.get() + 1);
        let read = async |root: &EntityUri| page(&engine, root).await;
        runtime.block_on(undo_gives_the_page_back(
            &engine,
            "sentinel:no_parent",
            number.get(),
            read,
            case,
            &counts,
        ))
    };
    let mut examples = person_undo_page::examples(kind);
    if let Kind::Split = kind {
        examples.extend(person_undo_page::sql_field_examples());
    }
    let red: Vec<String> = examples
        .iter()
        .filter_map(|case| Some(format!("{}: {}", case.name, run(case).err()?)))
        .collect();
    assert!(red.is_empty(), "{}", red.join("\n"));
    proptest!(cases(64), |(case in person_undo_page::cases(kind))| {
        run(&case)?;
    });
    counts.report("SQL store", kind);
    runtime.block_on(close(&engine));
}

#[test]
fn undo_walks_back_through_every_step() {
    page_undo(Kind::Steps);
}

#[test]
fn undo_gives_a_deleted_line_back_whole() {
    page_undo(Kind::Delete);
}

#[test]
fn undo_gives_joined_lines_back_whole() {
    page_undo(Kind::Join);
}

#[test]
fn undo_gives_a_split_line_back_whole() {
    page_undo(Kind::Split);
}

#[test]
fn a_line_of_another_kind_is_not_joined() {
    page_undo(Kind::RefusedJoin);
}

/// Joins with one write refused: of a line below the joined line, of the
/// joined line, or of the line that takes the text. Then joins without that.
async fn join_with_a_refused_write(
    engine: &BackendEngine,
    number: usize,
    case: &JoinWithLinesBelow,
    refused: usize,
) -> Result<(), TestCaseError> {
    let read = async |root: &EntityUri| page(engine, root).await;
    let page = case.write(engine, "sentinel:no_parent", number, read).await;
    let root = &page.before[0][0].id;
    let (event, row, line) = match refused.checked_sub(page.below.len()) {
        None => ("UPDATE", "NEW", &page.below[refused]),
        Some(0) => ("DELETE", "OLD", &page.joined),
        Some(_) => ("UPDATE", "NEW", &page.target),
    };
    let db = engine.db_handle();
    db.execute_ddl(&format!(
        "CREATE TRIGGER refuse_one_write BEFORE {event} ON {BLOCK_WRITE_TABLE} \
         WHEN {row}.id = '{line}' BEGIN SELECT RAISE(ABORT, 'one write refused'); END"
    ))
    .await
    .expect("create the trigger");
    let outcome = page.join(engine).await;
    db.execute_ddl("DROP TRIGGER refuse_one_write")
        .await
        .expect("drop the trigger");
    let error = outcome.expect_err("the trigger refuses a write of the join");
    prop_assert!(
        format!("{error:#}").contains("one write refused"),
        "{error:#}"
    );
    page.is_as_before(&read(root).await)?;
    page.join(engine).await.expect("a join");
    page.is_joined(&read(root).await)
}

#[test]
fn a_join_with_lines_below_is_written_whole_or_not_at_all() {
    let runtime = runtime();
    let engine = runtime.block_on(block_engine());
    let number = std::cell::Cell::new(0);
    let run = |case: &JoinWithLinesBelow, refused: usize| {
        number.set(number.get() + 1);
        runtime.block_on(join_with_a_refused_write(
            &engine,
            number.get(),
            case,
            refused,
        ))
    };
    let three = JoinWithLinesBelow {
        above: 0,
        folded: false,
        below: 3,
        texts: ["one".into(), "two".into()],
    };
    let red: Vec<String> = [
        ("the first line below", 0),
        ("the second line below", 1),
        ("the joined line", 3),
        ("the text", 4),
    ]
    .into_iter()
    .filter_map(|(name, refused)| Some(format!("{name}: {}", run(&three, refused).err()?)))
    .collect();
    assert!(red.is_empty(), "{}", red.join("\n"));
    let drawn = (joins_with_lines_below(), any::<prop::sample::Index>());
    proptest!(cases(64), |((case, refused) in drawn)| {
        // An empty joined line leaves the text as it is, without a write.
        let writes = case.below + 1 + usize::from(!case.texts[1].is_empty());
        run(&case, refused.index(writes))?;
    });
    runtime.block_on(close(&engine));
}

/// Runs `step` while the store refuses `event` on a row that `rows` selects.
async fn with_a_refused_write<T: std::fmt::Debug>(
    engine: &BackendEngine,
    (event, rows): (&str, &str),
    step: impl Future<Output = anyhow::Result<T>>,
) -> Result<(), TestCaseError> {
    let db = engine.db_handle();
    db.execute_ddl(&format!(
        "CREATE TRIGGER refuse_one_write BEFORE {event} ON {BLOCK_WRITE_TABLE} \
         WHEN {rows} BEGIN SELECT RAISE(ABORT, 'one write refused'); END"
    ))
    .await
    .expect("create the trigger");
    let outcome = step.await;
    db.execute_ddl("DROP TRIGGER refuse_one_write")
        .await
        .expect("drop the trigger");
    let error = outcome.expect_err("the trigger refuses a write of the step");
    prop_assert!(
        format!("{error:#}").contains("one write refused"),
        "{error:#}"
    );
    Ok(())
}

/// A split and its undo, each first with one of its two writes refused: of the
/// line that is made or removed, or of the text of the line that stays.
async fn split_with_a_refused_write(
    engine: &BackendEngine,
    number: usize,
    case: &SplitInsideAText,
    text_refused: bool,
) -> Result<(), TestCaseError> {
    let read = async |root: &EntityUri| page(engine, root).await;
    let page = case.write(engine, "sentinel:no_parent", number, read).await;
    let root = &page.before[0][0].id;
    let text = ("UPDATE", format!("NEW.id = '{}'", page.line));
    let made = ("INSERT", format!("NEW.parent_id = '{root}'"));
    let (event, rows) = if text_refused { &text } else { &made };
    with_a_refused_write(engine, (event, rows), page.split(engine)).await?;
    page.is_as_before(&read(root).await)?;

    page.split(engine).await.expect("a split");
    page.is_split(&read(root).await)?;
    let removed = ("DELETE", format!("OLD.parent_id = '{root}'"));
    let (event, rows) = if text_refused { &text } else { &removed };
    let undo = async {
        match engine.undo().await? {
            UndoOutcome::StaleDropped { reason } => Err(anyhow::anyhow!(reason)),
            other => Ok(other),
        }
    };
    with_a_refused_write(engine, (event, rows), undo).await?;
    page.is_split(&read(root).await)
}

#[test]
fn a_split_and_its_undo_are_written_whole_or_not_at_all() {
    let runtime = runtime();
    let engine = runtime.block_on(block_engine());
    let number = std::cell::Cell::new(0);
    proptest!(cases(32), |(case in splits_inside_a_text(), text_refused in any::<bool>())| {
        number.set(number.get() + 1);
        runtime.block_on(split_with_a_refused_write(&engine, number.get(), &case, text_refused))?;
    });
    runtime.block_on(close(&engine));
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
    let runtime = runtime();
    let engine = runtime.block_on(block_engine());
    let reads = SqlWriteAuthority::new(engine.db_handle().clone());
    let number = std::cell::Cell::new(0);
    let run = |case: &KeywordText| {
        number.set(number.get() + 1);
        runtime.block_on(keyword_text_survives(
            &engine,
            &reads,
            "sentinel:no_parent",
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
    proptest!(cases(32), |(case in keyword_texts())| { run(&case)?; });
}

#[test]
fn keyword_text_survives_an_undone_delete() {
    keyword_undo("delete");
}
