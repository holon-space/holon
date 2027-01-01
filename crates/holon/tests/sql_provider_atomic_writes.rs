//! The SQL provider's multi-statement writes are all-or-nothing, and its diff
//! guard drops an edit only when the stored value is the same.
//!
//! Oracle: the rows read back from an in-memory Turso built from the
//! production schema modules. A failed write must leave every row it would
//! have touched as it was; a successful one must leave exactly the new value.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use holon::core::SqlOperationProvider;
use holon::storage::schema_module::SchemaModule;
use holon::storage::turso::DbHandle;
use holon::storage::turso::TursoBackend;
use holon_api::EdgeField;
use holon_api::EntityName;
use holon_api::StorageEntity;
use holon_api::Value;
use holon_core::OperationProvider;
use holon_turso::schema_modules::BlockSchemaModule;
use holon_turso::schema_modules::CoreSchemaModule;
use holon_turso::schema_modules::LinkSchemaModule;
use proptest::prelude::*;

const ROOT: &str = "sentinel:no_parent";
const BLOCK: &str = "block:subject";

struct Store {
    _backend: TursoBackend,
    db: DbHandle,
    provider: SqlOperationProvider,
}

async fn store() -> Store {
    let (backend, db) = TursoBackend::new_in_memory()
        .await
        .expect("in-memory turso");
    db.execute_ddl("PRAGMA foreign_keys = ON")
        .await
        .expect("FKs");
    CoreSchemaModule.ensure_schema(&db).await.expect("core");
    BlockSchemaModule.ensure_schema(&db).await.expect("block");
    LinkSchemaModule.ensure_schema(&db).await.expect("links");
    let provider = SqlOperationProvider::with_edge_fields(
        db.clone(),
        "block_raw".to_string(),
        "block".to_string(),
        "block".to_string(),
        BlockSchemaModule.edge_fields(),
        std::sync::Arc::new(holon_api::SystemClock),
    );
    Store {
        _backend: backend,
        db,
        provider,
    }
}

fn entity() -> EntityName {
    EntityName::new("block")
}

fn params<const N: usize>(pairs: [(&str, Value); N]) -> StorageEntity {
    pairs.into_iter().map(|(k, v)| (k.into(), v)).collect()
}

fn cases(cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

fn s(text: &str) -> Value {
    Value::String(text.to_string())
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}

async fn create_block(st: &Store, id: &str) {
    st.provider
        .execute_operation(
            &entity(),
            "create",
            params([("id", s(id)), ("parent_id", s(ROOT)), ("content", s("c"))]),
        )
        .await
        .expect("seed create");
}

async fn query_strings(db: &DbHandle, sql: &str, column: &str) -> Vec<String> {
    db.query(sql, HashMap::new())
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .into_iter()
        .map(|row| match row.get(column) {
            Some(Value::String(v)) => v.clone(),
            other => panic!("{sql}: column {column} is not a string: {other:?}"),
        })
        .collect()
}

fn junction(field: EdgeField) -> (&'static str, &'static str, &'static str) {
    match field {
        EdgeField::Tags => ("block_tags", "block_id", "tag"),
        EdgeField::Requires => ("block_requires", "block_id", "required_id"),
        EdgeField::AdviceSuppressed => ("advice_suppressed", "anchor_id", "lesson_id"),
        EdgeField::ContributesTo => ("block_contributes_to", "block_id", "target_id"),
    }
}

async fn stored_targets(db: &DbHandle, field: EdgeField, id: &str) -> BTreeSet<String> {
    let (table, source, target) = junction(field);
    query_strings(
        db,
        &format!("SELECT {target} AS t FROM {table} WHERE {source} = '{id}'"),
        "t",
    )
    .await
    .into_iter()
    .collect()
}

/// A tag is any string; the reference fields hold block ids.
fn target_id(field: EdgeField, name: &str) -> String {
    match field {
        EdgeField::Tags => name.to_string(),
        _ => format!("block:{name}"),
    }
}

async fn set_edges(
    st: &Store,
    field: EdgeField,
    targets: &[String],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    st.provider
        .execute_operation(
            &entity(),
            "set_field",
            params([
                ("id", s(BLOCK)),
                ("field", s(field.column())),
                (
                    "value",
                    Value::Array(targets.iter().map(|t| s(t)).collect()),
                ),
            ]),
        )
        .await
        .map(drop)
}

#[derive(Clone, Debug)]
struct EdgeSetCase {
    field: EdgeField,
    old: BTreeSet<String>,
    new: Vec<String>,
}

impl EdgeSetCase {
    fn has_duplicate(&self) -> bool {
        self.new.iter().collect::<BTreeSet<_>>().len() != self.new.len()
    }
}

/// A replace either stores the new set or fails and keeps the old one: the
/// junction primary key refuses a repeated target, so a repeat is the failing
/// write.
fn edge_set_is_all_or_nothing(case: &EdgeSetCase) -> Result<(), TestCaseError> {
    runtime().block_on(async {
        let st = store().await;
        create_block(&st, BLOCK).await;
        let old: Vec<String> = case.old.iter().cloned().collect();
        set_edges(&st, case.field, &old)
            .await
            .expect("seeding a distinct target set");
        prop_assert_eq!(&stored_targets(&st.db, case.field, BLOCK).await, &case.old);

        let outcome = set_edges(&st, case.field, &case.new).await;
        let stored = stored_targets(&st.db, case.field, BLOCK).await;
        if case.has_duplicate() {
            prop_assert!(outcome.is_err(), "a repeated target must fail the write");
            prop_assert_eq!(&stored, &case.old, "a failed replace must keep the old set");
        } else {
            prop_assert!(
                outcome.is_ok(),
                "a distinct target list must store: {:?}",
                outcome
            );
            prop_assert_eq!(stored, case.new.iter().cloned().collect::<BTreeSet<_>>());
        }
        Ok(())
    })
}

fn edge_field() -> impl Strategy<Value = EdgeField> {
    proptest::sample::select(EdgeField::ALL.to_vec())
}

fn edge_set_case() -> impl Strategy<Value = EdgeSetCase> {
    let name = "[a-z0-9-]{1,6}";
    (
        edge_field(),
        proptest::collection::btree_set(name, 0..4),
        proptest::collection::btree_set(name, 0..4),
        any::<bool>(),
        any::<prop::sample::Index>(),
    )
        .prop_map(|(field, old, new, duplicate, at)| {
            let mut new: Vec<String> = new.into_iter().collect();
            if duplicate {
                let repeated = if new.is_empty() {
                    "dup".to_string()
                } else {
                    new[at.index(new.len())].clone()
                };
                new.push(repeated.clone());
                if new.len() == 1 {
                    new.push(repeated);
                }
            }
            EdgeSetCase {
                field,
                old: old.iter().map(|n| target_id(field, n)).collect(),
                new: new.iter().map(|n| target_id(field, n)).collect(),
            }
        })
}

#[test]
fn edge_set_is_all_or_nothing_over_every_edge_field() {
    let examples = [EdgeSetCase {
        field: EdgeField::Tags,
        old: ["a", "b"].map(String::from).into(),
        new: ["x", "x"].map(String::from).into(),
    }];
    for case in &examples {
        edge_set_is_all_or_nothing(case).unwrap_or_else(|e| panic!("{case:?}: {e}"));
    }

    let drawn = AtomicUsize::new(0);
    let duplicates = AtomicUsize::new(0);
    proptest!(cases(48), |(case in edge_set_case())| {
        drawn.fetch_add(1, Ordering::Relaxed);
        if case.has_duplicate() {
            duplicates.fetch_add(1, Ordering::Relaxed);
        }
        edge_set_is_all_or_nothing(&case)?;
    });
    let (drawn, duplicates) = (drawn.into_inner(), duplicates.into_inner());
    assert!(
        duplicates * 4 >= drawn && duplicates * 4 <= drawn * 3,
        "the failing arm must be drawn in about half the cases: {duplicates} of {drawn}"
    );
}

/// Every row a purge of `BLOCK` reads or removes: the row, its junction rows
/// (cascaded) and its outbound `block_links` rows (deleted explicitly).
async fn purge_footprint(db: &DbHandle) -> (Vec<String>, BTreeSet<String>, Vec<String>) {
    let rows = query_strings(
        db,
        &format!("SELECT id FROM block_raw WHERE id = '{BLOCK}'"),
        "id",
    )
    .await;
    let tags = stored_targets(db, EdgeField::Tags, BLOCK).await;
    let links = query_strings(
        db,
        &format!("SELECT target FROM block_links WHERE source_block_id = '{BLOCK}'"),
        "target",
    )
    .await;
    (rows, tags, links)
}

/// A purge removes the row with its edges, or — when one of its statements
/// fails — leaves all of them. The failure is a test-only trigger that raises
/// on the `block_links` DELETE, the last statement a purge runs.
fn purge_is_all_or_nothing(tags: &BTreeSet<String>, fail: bool) -> Result<(), TestCaseError> {
    runtime().block_on(async {
        let st = store().await;
        create_block(&st, BLOCK).await;
        set_edges(
            &st,
            EdgeField::Tags,
            &tags.iter().cloned().collect::<Vec<_>>(),
        )
        .await
        .expect("seed tags");
        st.db
            .execute(
                &format!(
                    "INSERT INTO block_links (source_block_id, target, kind) \
                     VALUES ('{BLOCK}', 'Elsewhere', 'wiki')"
                ),
                vec![],
            )
            .await
            .expect("seed link");
        if fail {
            st.db
                .execute_ddl(
                    "CREATE TRIGGER refuse_link_delete BEFORE DELETE ON block_links \
                     BEGIN SELECT RAISE(ABORT, 'link delete refused'); END",
                )
                .await
                .expect("the Turso fork must accept a RAISE trigger");
        }
        let before = purge_footprint(&st.db).await;
        prop_assert_eq!(&before.1, tags);

        let outcome = st
            .provider
            .execute_operation(&entity(), "delete", params([("id", s(BLOCK))]))
            .await;
        let after = purge_footprint(&st.db).await;
        if fail {
            prop_assert!(outcome.is_err(), "the trigger must fail the purge");
            prop_assert_eq!(
                after,
                before,
                "a failed purge must leave the row and its edges"
            );
        } else {
            prop_assert!(outcome.is_ok(), "purge: {:?}", outcome.err());
            prop_assert_eq!(after, (Vec::new(), BTreeSet::new(), Vec::new()));
        }
        Ok(())
    })
}

#[test]
fn purge_is_all_or_nothing_with_and_without_a_failing_statement() {
    let examples = [(["a", "b"].map(String::from).into(), false)];
    for (tags, fail) in &examples {
        purge_is_all_or_nothing(tags, *fail).unwrap_or_else(|e| panic!("{tags:?} {fail}: {e}"));
    }
    proptest!(cases(16), |(
        tags in proptest::collection::btree_set("[a-z0-9]{1,6}", 0..4),
        fail in any::<bool>(),
    )| {
        purge_is_all_or_nothing(&tags, fail)?;
    });
}

/// The plain columns the update diff guard compares. `content` is stored in
/// its canonical form (trailing whitespace trimmed); `source_name` verbatim.
#[derive(Clone, Copy, Debug)]
enum TextColumn {
    Content,
    SourceName,
}

impl TextColumn {
    fn name(self) -> &'static str {
        match self {
            Self::Content => "content",
            Self::SourceName => "source_name",
        }
    }

    fn stored_form(self, written: &str) -> String {
        match self {
            Self::Content => {
                holon_api::content_canonical::canonicalize_stored_content(written, false)
            }
            Self::SourceName => written.to_string(),
        }
    }
}

async fn read_column(db: &DbHandle, column: &str) -> Value {
    db.query(
        &format!("SELECT {column} AS v FROM block_raw WHERE id = '{BLOCK}'"),
        HashMap::new(),
    )
    .await
    .expect("read column")
    .into_iter()
    .next()
    .expect("the block row")
    .remove("v")
    .expect("the selected column")
}

/// The stored row; `properties` as its TEXT, since the read path re-prints a
/// nested JSON property in hash order.
async fn read_row(db: &DbHandle) -> std::collections::BTreeMap<String, Value> {
    let mut row = db
        .query(
            &format!("SELECT *, properties AS properties_text FROM block_raw WHERE id = '{BLOCK}'"),
            HashMap::new(),
        )
        .await
        .expect("read row")
        .into_iter()
        .next()
        .expect("the block row");
    row.remove("properties").expect("the properties column");
    row.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

async fn update(st: &Store, fields: StorageEntity) {
    let mut p = fields;
    p.insert("id".into(), s(BLOCK));
    st.provider
        .execute_operation(&entity(), "update", p)
        .await
        .expect("update");
}

/// An edit reaches the store whenever the bytes it stores differ from the
/// stored ones, JSON-equal or not.
fn content_edit_by_bytes(column: TextColumn, old: &str, new: &str) -> Result<(), TestCaseError> {
    runtime().block_on(async {
        let st = store().await;
        create_block(&st, BLOCK).await;
        update(&st, params([(column.name(), s(old))])).await;
        update(&st, params([(column.name(), s(new))])).await;
        prop_assert_eq!(
            read_column(&st.db, column.name()).await,
            s(&column.stored_form(new)),
            "{} edit {:?} -> {:?}",
            column.name(),
            old,
            new
        );
        Ok(())
    })
}

fn old_text() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(r#"{"b":1,"a":2}"#.to_string()),
        Just(r#"{"a":[1,2],"c":"x"}"#.to_string()),
        Just("true".to_string()),
        Just("42".to_string()),
        Just(r#""quoted""#.to_string()),
        "[a-z]{1,8}( [a-z]{1,8})?",
    ]
}

/// A new value derived from the old one: a trailing space, reflowed
/// whitespace, reordered object keys, or the same bytes.
fn edit(old: &str, how: u8) -> String {
    match how {
        0 => format!("{old} "),
        1 => old.replace(',', ", ").replace(':', ": "),
        2 => match serde_json::from_str::<serde_json::Value>(old) {
            Ok(serde_json::Value::Object(map)) => {
                let mut pairs: Vec<_> = map.into_iter().collect();
                pairs.reverse();
                let body: Vec<String> = pairs
                    .into_iter()
                    .map(|(k, v)| format!("{}:{}", serde_json::to_string(&k).unwrap(), v))
                    .collect();
                format!("{{{}}}", body.join(","))
            }
            _ => old.to_string(),
        },
        _ => old.to_string(),
    }
}

#[test]
fn content_edit_by_bytes_reaches_the_store() {
    let examples = [
        (TextColumn::SourceName, "true", "true "),
        (TextColumn::Content, r#"{"a":1}"#, r#"{ "a": 1 }"#),
        (TextColumn::SourceName, r#"{"a":1}"#, r#"{ "a": 1 }"#),
    ];
    for (column, old, new) in examples {
        content_edit_by_bytes(column, old, new)
            .unwrap_or_else(|e| panic!("{column:?} {old:?} -> {new:?}: {e}"));
    }
    proptest!(cases(32), |(
        column in prop_oneof![Just(TextColumn::Content), Just(TextColumn::SourceName)],
        old in old_text(),
        how in 0u8..4,
    )| {
        content_edit_by_bytes(column, &old, &edit(&old, how))?;
    });
}

/// `properties` is compared as JSON: a stored bag whose key order differs
/// from the canonical form, at any depth, is the same bag, so re-writing it is
/// a no-op.
#[test]
fn a_reordered_properties_bag_is_not_an_edit() {
    runtime().block_on(async {
        let st = store().await;
        create_block(&st, BLOCK).await;
        st.db
            .execute(
                &format!(
                    "UPDATE block_raw SET properties = '{{\"b\":1,\"a\":2,\"c\":{{\"y\":2,\"x\":1}}}}', \
                     property_kinds = '{{\"c\":\"json\"}}', updated_at = 1 WHERE id = '{BLOCK}'"
                ),
                vec![],
            )
            .await
            .expect("store a non-canonical bag");
        update(
            &st,
            params([
                ("a", Value::Integer(2)),
                ("b", Value::Integer(1)),
                ("c", Value::Json(r#"{"x":1,"y":2}"#.to_string())),
                ("updated_at", Value::Integer(2)),
            ]),
        )
        .await;
        assert_eq!(read_column(&st.db, "updated_at").await, Value::Integer(1));
        assert_eq!(
            read_column(&st.db, "properties").await,
            s(r#"{"b":1,"a":2,"c":{"y":2,"x":1}}"#),
            "the stored bag keeps its bytes"
        );
    });
}

fn a_mark() -> impl Strategy<Value = holon_api::MarkSpan> {
    use holon_api::InlineMark::*;
    let mark = prop::sample::select(vec![Bold, Italic, Code, Verbatim, Strike, Underline]);
    (0usize..8, 1usize..=2, mark)
        .prop_map(|(start, len, mark)| holon_api::MarkSpan::new(start, start + len, mark))
}

/// Marks are compared as marks, not as their JSON text: the same text
/// written with the marks it holds in another order changes no marks, so
/// the write is no step.
#[test]
fn the_same_marks_in_another_order_are_no_change() {
    proptest!(cases(12), |(mut marks in prop::collection::vec(a_mark(), 2..=3))| {
        holon_api::canonicalize_marks(&mut marks);
        let canonical = holon_api::marks_to_json(&marks);
        marks.reverse();
        let reversed = holon_api::marks_to_json(&marks);
        prop_assume!(reversed != canonical);
        runtime().block_on(async {
            let st = store().await;
            create_block(&st, BLOCK).await;
            st.db
                .execute(
                    &format!(
                        "UPDATE block_raw SET content = 'abcdefghij', marks = '{reversed}' \
                         WHERE id = '{BLOCK}'"
                    ),
                    vec![],
                )
                .await
                .expect("store the marks in another order");
            let stored = read_column(&st.db, "marks").await;
            eprintln!("[marks-order] stored {stored:?}, written {canonical}");
            let value = HashMap::from([
                ("text".to_string(), s("abcdefghij")),
                ("marks".to_string(), s(&canonical)),
            ]);
            let result = st
                .provider
                .execute_operation(
                    &entity(),
                    "set_field",
                    params([
                        ("id", s(BLOCK)),
                        ("field", s("content")),
                        ("value", Value::Object(value)),
                    ]),
                )
                .await
                .expect("set_field");
            prop_assert!(
                result.changes.iter().all(|d| d.field != "marks" && d.old_value == d.new_value),
                "stored {:?}, written {}: changes {:?}",
                stored,
                canonical,
                result.changes
            );
            Ok(())
        })?;
    });
}

/// A second update with the same values writes no column: `updated_at`, which
/// only a write that changed something carries along, keeps the first value.
#[test]
fn an_equal_second_update_writes_nothing() {
    runtime().block_on(async {
        let st = store().await;
        create_block(&st, BLOCK).await;
        let fields = |at: i64| {
            params([
                ("content", s(r#"{"a":1}"#)),
                ("source_name", s("true")),
                ("marks", s(&holon_api::marks_to_json(&[]))),
                ("plain", s("value")),
                ("doc", Value::Json(r#"{"y":2,"x":1}"#.to_string())),
                ("updated_at", Value::Integer(at)),
            ])
        };
        update(&st, fields(1)).await;
        let kinds = read_column(&st.db, "property_kinds").await;
        assert!(
            matches!(kinds, Value::String(_)),
            "the fixture must store a property_kinds map, else the check is vacuous: {kinds:?}"
        );
        let before = read_row(&st.db).await;
        update(&st, fields(2)).await;
        let after = read_row(&st.db).await;
        let changed: Vec<_> = after
            .iter()
            .filter(|(k, v)| before.get(*k) != Some(*v))
            .collect();
        assert!(
            changed.is_empty(),
            "re-written: {changed:?}\nbefore: {before:?}"
        );
    });
}

/// Two writers of the same blocks: whatever command of the first writer the
/// second one comes after, the store ends as one of the two orders one after
/// the other would leave it.
mod two_writers {
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::pin::pin;
    use std::sync::Arc;
    use std::task::Poll;

    use holon::api::AuthoredInput;
    use holon::api::OperationDispatcher;
    use holon_core::BatchOp;
    use holon_core::EventOrigin;
    use holon_core::OriginTaggedWrites;

    use super::*;

    const BLOCKS: [&str; 3] = ["block:a", "block:b", "block:c"];
    const PAGES: [&str; 2] = ["Milk", "Bread"];

    /// One thread: the store cannot run while a writer is polled, so
    /// [`hold_first`] holds at the same command each time.
    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime")
    }

    #[derive(Clone, Debug)]
    enum Write {
        /// `None` removes the property.
        Bag(BTreeMap<&'static str, Option<i64>>),
        Property(&'static str, i64),
        /// What a person types, through the dispatcher.
        Typed(String),
        /// A text with its marks as one update, as a file brings it.
        TextUpdate(String),
        /// A text with its marks as one value, as an undo brings it.
        RichText(String),
        Place {
            under: &'static str,
        },
    }

    #[derive(Clone, Debug)]
    struct Act {
        block: &'static str,
        write: Write,
        /// An update as a batch, as the projection of the CRDT writes it.
        batched: bool,
    }

    fn marked(source: &str) -> (Value, Value) {
        let (label, marks) = holon_org_format::extract_block_marks(source);
        (s(&label), s(&holon_api::marks_to_json(&marks)))
    }

    fn source_text() -> impl Strategy<Value = String> {
        prop_oneof![
            "[a-z]{1,4}",
            (
                "[a-z]{0,6}",
                proptest::sample::select(PAGES.to_vec()),
                "[a-z]{0,3}"
            )
                .prop_map(|(before, page, after)| format!("{before} [[{page}]] {after}x")),
        ]
    }

    fn act() -> impl Strategy<Value = Act> {
        let block = || proptest::sample::select(BLOCKS.to_vec());
        let key = || proptest::sample::select(vec!["p", "q", "r"]);
        let write = prop_oneof![
            3 => proptest::collection::btree_map(key(), proptest::option::of(0i64..4), 1..3)
                .prop_map(Write::Bag),
            2 => (key(), 0i64..4).prop_map(|(k, v)| Write::Property(k, v)),
            2 => source_text().prop_map(Write::Typed),
            1 => source_text().prop_map(Write::TextUpdate),
            1 => source_text().prop_map(Write::RichText),
            3 => block().prop_map(|under| Write::Place { under }),
        ];
        // Mostly one block: only writers of the same block meet.
        (
            prop_oneof![2 => Just(BLOCKS[0]), 1 => block()],
            write,
            any::<bool>(),
        )
            .prop_map(|(block, write, batched)| Act {
                block,
                write,
                batched,
            })
    }

    struct World {
        _backend: TursoBackend,
        db: DbHandle,
        provider: Arc<SqlOperationProvider>,
        dispatcher: OperationDispatcher,
    }

    async fn world() -> World {
        let Store {
            _backend,
            db,
            provider,
        } = store().await;
        let provider = Arc::new(provider);
        for (i, name) in PAGES.iter().enumerate() {
            provider
                .execute_operation(
                    &entity(),
                    "create",
                    params([
                        ("id", s(&format!("block:page-{i}"))),
                        ("parent_id", s(ROOT)),
                        ("content", s(name)),
                        ("tags", Value::Array(vec![s("Page")])),
                    ]),
                )
                .await
                .expect("seed page");
        }
        let (content, marks) = marked("see [[Milk]] now");
        for id in BLOCKS {
            provider
                .execute_operation(
                    &entity(),
                    "create",
                    params([
                        ("id", s(id)),
                        ("parent_id", s(ROOT)),
                        ("content", content.clone()),
                        ("marks", marks.clone()),
                        ("p", Value::Integer(9)),
                    ]),
                )
                .await
                .expect("seed block");
        }
        let dispatcher =
            OperationDispatcher::new(vec![provider.clone() as Arc<dyn OperationProvider>]);
        World {
            _backend,
            db,
            provider,
            dispatcher,
        }
    }

    impl World {
        async fn update(&self, batched: bool, fields: StorageEntity) -> Result<(), String> {
            let done = if batched {
                self.provider
                    .execute_batch_with_origin(
                        &entity(),
                        vec![BatchOp {
                            op_name: "update".to_string(),
                            params: fields,
                            position: None,
                        }],
                        EventOrigin::Loro,
                    )
                    .await
                    .map(drop)
            } else {
                self.provider
                    .execute_operation(&entity(), "update", fields)
                    .await
                    .map(drop)
            };
            done.map_err(|e| e.to_string())
        }

        async fn run(&self, act: &Act) -> Result<(), String> {
            let id = s(act.block);
            let set_field = |field: &str, value: Value| {
                params([("id", s(act.block)), ("field", s(field)), ("value", value)])
            };
            let done = match &act.write {
                Write::Bag(bag) => {
                    let mut fields = params([("id", id)]);
                    for (key, value) in bag {
                        let value = value.map_or(Value::REMOVED, Value::Integer);
                        fields.insert((*key).into(), value);
                    }
                    return self.update(act.batched, fields).await;
                }
                Write::TextUpdate(source) => {
                    let (content, marks) = marked(source);
                    let fields = params([("id", id), ("content", content), ("marks", marks)]);
                    return self.update(act.batched, fields).await;
                }
                Write::Property(key, value) => {
                    self.provider
                        .execute_operation(
                            &entity(),
                            "set_field",
                            set_field(key, Value::Integer(*value)),
                        )
                        .await
                }
                Write::Typed(source) => {
                    self.dispatcher
                        .execute_operation_with_input(
                            &entity(),
                            "set_field",
                            set_field("content", s(source)),
                            AuthoredInput::Live,
                        )
                        .await
                }
                Write::RichText(source) => {
                    let (text, marks) = marked(source);
                    let rich =
                        HashMap::from([("text".to_string(), text), ("marks".to_string(), marks)]);
                    self.provider
                        .execute_operation(
                            &entity(),
                            "set_field",
                            set_field("content", Value::Object(rich)),
                        )
                        .await
                }
                Write::Place { under } => {
                    self.provider
                        .execute_operation(
                            &entity(),
                            "place",
                            params([("id", id), ("parent_id", s(under)), ("sort_key", s("A5"))]),
                        )
                        .await
                }
            };
            done.map(drop).map_err(|e| e.to_string())
        }

        /// The blocks and their links, without the times of the writes.
        async fn seen(&self) -> Vec<String> {
            let mut seen = Vec::new();
            for sql in [
                "SELECT id, parent_id, sort_key, content, marks, properties, property_kinds \
                 FROM block_raw ORDER BY id",
                "SELECT source_block_id, target, kind, resolved_id FROM block_links \
                 ORDER BY source_block_id, target, kind",
            ] {
                for row in self.db.query(sql, HashMap::new()).await.expect("read back") {
                    let row: BTreeMap<_, _> = row
                        .into_iter()
                        .map(|(k, v)| {
                            // An object prints in hash order.
                            let v = match v {
                                Value::Object(map) => {
                                    format!("{:?}", map.into_iter().collect::<BTreeMap<_, _>>())
                                }
                                v => format!("{v:?}"),
                            };
                            (k, v)
                        })
                        .collect();
                    seen.push(format!("{row:?}"));
                }
            }
            seen
        }

        async fn assert_no_circle(&self) -> Result<(), TestCaseError> {
            let rows = self
                .db
                .query("SELECT id, parent_id FROM block_raw", HashMap::new())
                .await
                .expect("read the parents");
            let text = |v: &Value| v.as_string().expect("an id").to_string();
            let parents: HashMap<String, String> = rows
                .iter()
                .map(|r| (text(&r["id"]), text(&r["parent_id"])))
                .collect();
            for id in BLOCKS {
                let mut at = id;
                for _ in 0..=BLOCKS.len() {
                    if at != ROOT {
                        at = &parents[at];
                    }
                }
                prop_assert_eq!(at, ROOT, "a circle of parents holds {}", id);
            }
            Ok(())
        }
    }

    /// Runs `first` until `after` of its commands are done, then `second` to
    /// its end, then the rest of `first`. The last value tells if `first` was
    /// still running.
    async fn hold_first<A, B>(
        db: &DbHandle,
        first: impl Future<Output = A>,
        after: usize,
        second: impl Future<Output = B>,
    ) -> (A, B, bool) {
        let mut first = pin!(first);
        for _ in 0..after {
            if let Poll::Ready(a) = futures::poll!(first.as_mut()) {
                return (a, second.await, false);
            }
            // The store works in order: with this answer the command of
            // `first` is done, and `first` has not seen it yet.
            db.query("SELECT 1 AS n", HashMap::new())
                .await
                .expect("a read behind the command");
        }
        let b = second.await;
        (first.await, b, true)
    }

    type End = (bool, bool, Vec<String>);

    async fn one_after_the_other(first: &Act, second: &Act) -> (bool, bool, Vec<String>) {
        let w = world().await;
        let a = w.run(first).await.is_ok();
        let b = w.run(second).await.is_ok();
        (a, b, w.seen().await)
    }

    async fn orders(a: &Act, b: &Act) -> [End; 2] {
        let ab = one_after_the_other(a, b).await;
        let (b_ok, a_ok, seen) = one_after_the_other(b, a).await;
        [ab, (a_ok, b_ok, seen)]
    }

    /// Gives false when `a` had ended before `after` commands.
    async fn held_case(
        a: &Act,
        b: &Act,
        after: usize,
        orders: &[End; 2],
    ) -> Result<bool, TestCaseError> {
        let w = world().await;
        let (a_end, b_end, held) = hold_first(&w.db, w.run(a), after, w.run(b)).await;
        w.assert_no_circle().await?;
        let end = (a_end.is_ok(), b_end.is_ok(), w.seen().await);
        prop_assert!(
            orders.contains(&end),
            "{b:?} after {after} command(s) of {a:?} gave neither order\nit gave {end:#?} \
             ({a_end:?}, {b_end:?})\none order: {:#?}\nthe other: {:#?}",
            orders[0],
            orders[1]
        );
        Ok(held)
    }

    async fn every_hold(a: &Act, b: &Act) -> Result<usize, TestCaseError> {
        let orders = orders(a, b).await;
        let mut after = 0;
        while held_case(a, b, after, &orders).await? {
            after += 1;
        }
        Ok(after)
    }

    fn act_on(block: &'static str, write: Write, batched: bool) -> Act {
        Act {
            block,
            write,
            batched,
        }
    }

    #[test]
    fn two_writers_end_as_one_after_the_other() {
        let bag = |batched| {
            let bag = BTreeMap::from([("q", Some(1))]);
            act_on("block:a", Write::Bag(bag), batched)
        };
        let property = act_on("block:a", Write::Property("p", 2), false);
        let text = |t: &str| Write::TextUpdate(t.to_string());
        let place = |block, under| act_on(block, Write::Place { under }, false);
        let examples = [
            (
                "a property between read and write",
                bag(false),
                property.clone(),
            ),
            ("the same in a batch", bag(true), property),
            (
                "a text between a typed text and its marks",
                act_on("block:a", Write::Typed("x [[Bread]]".to_string()), false),
                act_on("block:a", text("a longer text with [[Milk]]"), false),
            ),
            (
                "a text between a text and its links",
                act_on("block:a", Write::RichText("x [[Bread]]".to_string()), false),
                act_on("block:a", text("no link"), false),
            ),
            (
                "a move that closes a circle",
                place("block:a", "block:b"),
                place("block:b", "block:a"),
            ),
        ];
        let reds: Vec<String> = examples
            .iter()
            .filter_map(|(what, a, b)| {
                let end = runtime().block_on(every_hold(a, b));
                eprintln!(
                    "EXAMPLE {what}: {}",
                    if end.is_ok() { "green" } else { "RED" }
                );
                end.err().map(|e| format!("{what}: {e}"))
            })
            .collect();
        assert!(reds.is_empty(), "{}", reds.join("\n\n"));

        // Every write sends a command first, so a hold after one always holds.
        for (after, all_held) in [(1usize..2, true), (1..8, false)] {
            let held = AtomicUsize::new(0);
            proptest!(cases(32), |(a in act(), b in act(), after in after)| {
                let was_held = runtime().block_on(async {
                    held_case(&a, &b, after, &orders(&a, &b).await).await
                })?;
                prop_assert!(was_held || !all_held, "{a:?} ended before {b:?} came");
                held.fetch_add(usize::from(was_held), Ordering::Relaxed);
            });
            let held = held.into_inner();
            eprintln!("COUNT cases with the first writer held: {held} of 32");
        }
    }
}
