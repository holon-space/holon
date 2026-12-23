//! THE AGREEMENT GATE — ADR 0024 Phase-2 spike exit criterion (plan §7.1).
//!
//! One guard *semantics*, two *evaluators* that must agree (ADR 0024 P1b). This
//! test proves it: for the same [`Guard`] and the same world, the in-memory
//! [`Guard::evaluate`] and the SQL [`Guard::to_sql`] (run against an in-memory
//! Turso DB with a `clock` stub) produce the SAME enabled/disabled verdict AND
//! the SAME binding set — on a seeded journal fixture and across generated
//! worlds.
//!
//! If this ever goes red the Pattern AST shape is wrong; that is what the spike
//! is for (plan §7.1: "If this cannot be made to agree, stop and escalate").

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::OnceLock;

use holon_api::Value;
use holon_api::pattern::BuiltinRef;
use holon_api::pattern::CmpOp;
use holon_api::pattern::CurrentSchema;
use holon_api::pattern::FieldRef;
use holon_api::pattern::Guard;
use holon_api::pattern::GuardEvalError;
use holon_api::pattern::GuardLiteral;
use holon_api::pattern::GuardParseError;
use holon_api::pattern::InMemoryWorld;
use holon_api::pattern::Operand;
use holon_api::pattern::PathPattern;
use holon_api::pattern::PathSegment;
use holon_api::pattern::Pattern;
use holon_api::pattern::Subject;
use holon_api::pattern::WorldBlock;
use holon_rules::parse_holon_rule;
use holon_turso::turso::DbHandle;
use holon_turso::turso::TursoBackend;
use proptest::prelude::*;
use tokio::runtime::Runtime;

// ─── DB harness (the reactive evaluator's substrate) ──────────────────────

/// A shared current-thread runtime: proptest cases are sync, the DB is async.
fn rt() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| Runtime::new().expect("tokio runtime"))
}

/// Fresh in-memory DB with the spike schema: a `block(id, name, parent_id,
/// properties)` table, a `block_tags` junction, and a deterministic `clock`
/// relation (never `date('now')` — ADR 0024 P5).
async fn setup_db(world: &InMemoryWorld) -> DbHandle {
    let (backend, handle) = TursoBackend::new_in_memory().await.expect("in-memory db");
    std::mem::forget(backend);
    for ddl in [
        // `content_type` is the block relation's own column, distinct from
        // `name`: a `block.<column>` comparison under a block subject reads
        // it, and the in-memory world reads the matching `columns` entry.
        "CREATE TABLE block (id TEXT PRIMARY KEY, name TEXT NOT NULL, parent_id TEXT, \
         content_type TEXT, collapsed INTEGER, properties TEXT NOT NULL DEFAULT '{}')",
        "CREATE TABLE block_tags (block_id TEXT NOT NULL, tag TEXT NOT NULL, PRIMARY KEY \
         (block_id, tag))",
        "CREATE TABLE clock (today TEXT PRIMARY KEY)",
    ] {
        handle.execute_ddl(ddl).await.expect("ddl");
    }
    handle
        .execute(
            "INSERT INTO clock (today) VALUES (?)",
            vec![turso::Value::Text(world.today.clone())],
        )
        .await
        .expect("seed clock");
    for b in &world.blocks {
        let props = serde_json::to_string(&b.properties).expect("props json");
        handle
            .execute(
                "INSERT INTO block (id, name, parent_id, content_type, collapsed, properties) \
                 VALUES (?, ?, ?, ?, ?, ?)",
                vec![
                    turso::Value::Text(b.id.clone()),
                    turso::Value::Text(b.name.clone()),
                    match &b.parent_id {
                        Some(p) => turso::Value::Text(p.clone()),
                        None => turso::Value::Null,
                    },
                    match b.columns.get("content_type").and_then(Value::as_string) {
                        Some(v) => turso::Value::Text(v.to_string()),
                        None => turso::Value::Null,
                    },
                    match b.columns.get("collapsed") {
                        Some(Value::Boolean(v)) => turso::Value::Integer(i64::from(*v)),
                        Some(Value::Integer(v)) => turso::Value::Integer(*v),
                        None => turso::Value::Null,
                        other => unreachable!("no generator draws a `collapsed` cell {other:?}"),
                    },
                    turso::Value::Text(props),
                ],
            )
            .await
            .expect("insert block");
        for tag in &b.tags {
            handle
                .execute(
                    "INSERT INTO block_tags (block_id, tag) VALUES (?, ?)",
                    vec![
                        turso::Value::Text(b.id.clone()),
                        turso::Value::Text(tag.clone()),
                    ],
                )
                .await
                .expect("insert tag");
        }
    }
    handle
}

/// The SQL evaluator's bindings for `guard` against `world`, sorted.
async fn sql_bindings(guard: &Guard, world: &InMemoryWorld) -> Vec<String> {
    let handle = setup_db(world).await;
    let sql = guard
        .to_sql(&CurrentSchema)
        .expect("a block/clock guard compiles");
    let rows = handle
        .query(&sql, HashMap::new())
        .await
        .unwrap_or_else(|e| panic!("SQL query failed:\n{sql}\n\nerror: {e}"));
    let mut out: Vec<String> = rows
        .iter()
        .map(|r| {
            r.get("binding")
                .unwrap_or_else(|| panic!("row missing `binding` column for:\n{sql}"))
                .as_string()
                .expect("binding is text")
                .to_string()
        })
        .collect();
    out.sort();
    out
}

/// The dispatcher gate's own query shape (ADR 0031 Inc 3): for a block
/// subject, "does THIS id bind?"; for a clock subject, "does the clock row
/// bind?". `subjects` are asked against ONE seeded DB, in the gate's order.
async fn sql_gate_verdicts(guard: &Guard, world: &InMemoryWorld, subjects: &[String]) -> Vec<bool> {
    let handle = setup_db(world).await;
    let mut out = Vec::new();
    match &guard.subject {
        Subject::Relation(r) => unreachable!("guard_strategy generates no relation guard: {r}"),
        Subject::Clock => {
            let sql = guard
                .to_sql_any(&CurrentSchema)
                .expect("a block/clock guard compiles");
            let rows = handle
                .query(&sql, HashMap::new())
                .await
                .unwrap_or_else(|e| panic!("gate clock query failed:\n{sql}\n\nerror: {e}"));
            out.push(!rows.is_empty());
        }
        Subject::Block => {
            let sql = guard
                .to_sql_bound(&CurrentSchema)
                .expect("a block/clock guard compiles");
            for s in subjects {
                let rows = handle
                    .query_positional(&sql, vec![turso::Value::Text(s.clone())])
                    .await
                    .unwrap_or_else(|e| panic!("gate bound query failed:\n{sql}\n\nerror: {e}"));
                out.push(!rows.is_empty());
            }
        }
    }
    out
}

/// The in-memory evaluator's bindings for `guard` against `world`, sorted.
fn inmem_bindings(guard: &Guard, world: &InMemoryWorld) -> Vec<String> {
    let mut out: Vec<String> = guard
        .evaluate(world)
        .expect("a block/clock guard evaluates")
        .bindings
        .into_iter()
        .map(|b| match b {
            holon_api::pattern::Binding::Today(t) => t,
            holon_api::pattern::Binding::Block(id) => id,
        })
        .collect();
    out.sort();
    out
}

fn wb(id: &str, name: &str, parent: Option<&str>, tags: &[&str], kind: Option<&str>) -> WorldBlock {
    let mut properties = HashMap::new();
    if let Some(k) = kind {
        properties.insert("kind".to_string(), Value::String(k.to_string()));
    }
    WorldBlock {
        id: id.to_string(),
        name: name.to_string(),
        parent_id: parent.map(str::to_string),
        properties,
        tags: tags.iter().map(|s| s.to_string()).collect(),
        columns: HashMap::new(),
    }
}

// ─── The seeded fixture (exit-criterion clauses a/b/c) ────────────────────

#[test]
fn journal_guard_fixture_agreement() {
    // The journal guard, authored as YAML (both forms must agree — §7.1).
    let sugar =
        parse_holon_rule("name: daily_journal\nwhen: 'not block_exists(\"Journals/{today}\")'\n")
            .expect("sugar parses")
            .guard;
    let canonical = parse_holon_rule(
        "name: daily_journal\ninput:\n  - bind: c\n    type: clock\n  - bind: j\n    type: \
         journal\n    when: 'block_exists(\"Journals/{today}\")'\n    absent: true\n",
    )
    .expect("canonical parses")
    .guard;
    assert_eq!(
        sugar, canonical,
        "both YAML forms desugar to the same guard"
    );
    assert_eq!(sugar.subject, Subject::Clock);
    let guard = sugar;

    // (a) today's journal ABSENT ⇒ both evaluators say ENABLED.
    let absent = InMemoryWorld::new(vec![wb("j", "Journals", None, &[], None)], "2026-07-10");
    let inmem = inmem_bindings(&guard, &absent);
    let sql = rt().block_on(sql_bindings(&guard, &absent));
    assert_eq!(inmem, vec!["2026-07-10".to_string()], "in-mem enabled");
    assert_eq!(inmem, sql, "absent: in-memory ≡ SQL");

    // (b/c) today's journal PRESENT ⇒ both say DISABLED (empty binding set).
    let present = InMemoryWorld::new(
        vec![
            wb("j", "Journals", None, &[], None),
            wb("d", "2026-07-10", Some("j"), &[], None),
        ],
        "2026-07-10",
    );
    let inmem = inmem_bindings(&guard, &present);
    let sql = rt().block_on(sql_bindings(&guard, &present));
    assert!(inmem.is_empty(), "in-mem disabled");
    assert_eq!(inmem, sql, "present: in-memory ≡ SQL");

    // Day rollover re-enables (the clock relation drives re-fire — P5).
    let tomorrow = InMemoryWorld::new(
        vec![
            wb("j", "Journals", None, &[], None),
            wb("d", "2026-07-10", Some("j"), &[], None),
        ],
        "2026-07-11",
    );
    assert_eq!(
        inmem_bindings(&guard, &tomorrow),
        rt().block_on(sql_bindings(&guard, &tomorrow)),
        "rollover: in-memory ≡ SQL"
    );
    assert!(!inmem_bindings(&guard, &tomorrow).is_empty(), "re-enabled");
}

#[test]
fn advice_has_tag_fixture_agreement() {
    // Deliverable 5: the advice guard `has_tag("project")` (block-driven).
    let guard = parse_holon_rule("name: r\nwhen: 'has_tag(\"project\")'\n")
        .expect("parses")
        .guard;
    assert_eq!(guard.subject, Subject::Block);
    let world = InMemoryWorld::new(
        vec![
            wb("a", "A", None, &["project"], None),
            wb("b", "B", None, &["lesson"], None),
            wb("c", "C", None, &["project", "urgent"], None),
        ],
        "2026-07-10",
    );
    let inmem = inmem_bindings(&guard, &world);
    let sql = rt().block_on(sql_bindings(&guard, &world));
    assert_eq!(inmem, vec!["a".to_string(), "c".to_string()]);
    assert_eq!(inmem, sql, "advice guard: in-memory ≡ SQL");
}

/// The ADR 0031 parent predicate — `page_under_non_page`, the relational form
/// of the shared chokepoint `page_under_non_page_prohibited` — must agree
/// across both evaluators, INCLUDING the root case a `parent(..)` hop decides
/// by existence rather than by the inner predicate.
#[test]
fn page_under_non_page_fixture_agreement() {
    let guard =
        parse_holon_rule("name: r\nwhen: 'has_tag(\"Page\") and parent(not has_tag(\"Page\"))'\n")
            .expect("parses")
            .guard;
    assert_eq!(guard.subject, Subject::Block);

    let world = InMemoryWorld::new(
        vec![
            // A root page: no parent ⇒ legal, so it must NOT bind.
            wb("root", "Root", None, &["Page"], None),
            // A page under a page ⇒ legal.
            wb("ok", "OK", Some("root"), &["Page"], None),
            // A plain block under a page ⇒ legal (not a page itself).
            wb("plain", "Plain", Some("root"), &[], None),
            // A page under a NON-page ⇒ the prohibited topology.
            wb("bad", "Bad", Some("plain"), &["Page"], None),
            // A plain block under a non-page ⇒ legal.
            wb("also", "Also", Some("plain"), &[], None),
        ],
        "2026-07-10",
    );
    let inmem = inmem_bindings(&guard, &world);
    let sql = rt().block_on(sql_bindings(&guard, &world));
    assert_eq!(
        inmem,
        vec!["bad".to_string()],
        "only the page under a non-page parent"
    );
    assert_eq!(
        inmem,
        sql,
        "parent predicate: in-memory ≡ SQL\nsql = {}",
        guard.to_sql(&CurrentSchema).expect("compiles")
    );
}

// ─── The property test (agreement across generated worlds) ────────────────

const NAMES: &[&str] = &[
    "Journals",
    "Work",
    "note",
    "2026-07-10",
    "2026-07-11",
    "leaf",
];
const TAGS: &[&str] = &["project", "lesson", "urgent"];
const KINDS: &[&str] = &["note", "task", "1"];
const TWO_POW_53: i64 = 1 << 53;
/// Few integers, so that a cell and a literal are often equal.
const INTEGERS: &[i64] = &[0, 1, -1, TWO_POW_53, TWO_POW_53 + 1, i64::MIN, i64::MAX];
const FLOATS: &[f64] = &[
    0.5,
    1.0,
    9_007_199_254_740_992.0,
    9_223_372_036_854_775_808.0,
];
const DATE_TIME: &str = "2026-07-10T00:00:00Z";
/// `kind`, keys with punctuation or a space, and the empty key.
const KEYS: &[&str] = &["kind", "it's", "$x", "a.b", "a[0]", "a b", ""];
const TODAYS: &[&str] = &["2026-07-10", "2026-07-11"];

fn property_cell() -> impl Strategy<Value = Value> {
    prop_oneof![
        Just(Value::Null),
        prop::sample::select(KINDS).prop_map(|k| Value::String(k.to_string())),
        prop::sample::select(INTEGERS).prop_map(Value::Integer),
        prop::sample::select(FLOATS).prop_map(Value::Float),
        any::<bool>().prop_map(Value::Boolean),
        Just(Value::DateTime(DATE_TIME.to_string())),
    ]
}

/// A world of up to 6 blocks (parents point only at earlier blocks, so no
/// cycles) plus a clock value. Deliberately dense in `Journals` / date names so
/// the journal inhibitor flips both ways.
fn world_strategy() -> impl Strategy<Value = InMemoryWorld> {
    let block = (
        prop::sample::select(NAMES),
        prop::option::of(0usize..6),
        prop::collection::vec(prop::sample::select(TAGS), 0..3),
        prop::collection::hash_map(prop::sample::select(KEYS), property_cell(), 2..6),
        // A map under `a`, which an unquoted path to the key `a.b` walks into.
        prop::option::of(property_cell()),
        prop::option::of(prop::sample::select(KINDS)),
        prop::option::of(prop_oneof![
            any::<bool>().prop_map(Value::Boolean),
            prop::sample::select(INTEGERS).prop_map(Value::Integer),
        ]),
    );
    (
        prop::collection::vec(block, 0..6),
        prop::sample::select(TODAYS),
    )
        .prop_map(|(specs, today)| {
            let blocks = specs
                .into_iter()
                .enumerate()
                .map(
                    |(i, (name, parent_idx, tags, cells, nested, content_type, collapsed))| {
                        let mut properties: HashMap<String, Value> =
                            cells.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
                        if let Some(cell) = nested {
                            properties.insert(
                                "a".to_string(),
                                Value::Object(HashMap::from([("b".to_string(), cell)])),
                            );
                        }
                        let mut tags: Vec<String> = tags.into_iter().map(str::to_string).collect();
                        tags.sort();
                        tags.dedup();
                        let mut columns = HashMap::new();
                        if let Some(v) = content_type {
                            columns
                                .insert("content_type".to_string(), Value::String(v.to_string()));
                        }
                        if let Some(v) = collapsed {
                            columns.insert("collapsed".to_string(), v);
                        }
                        WorldBlock {
                            id: format!("b{i}"),
                            name: name.to_string(),
                            parent_id: parent_idx.filter(|p| *p < i).map(|p| format!("b{p}")),
                            properties,
                            tags,
                            columns,
                        }
                    },
                )
                .collect();
            InMemoryWorld::new(blocks, today.to_string())
        })
}

fn text(v: &str) -> Operand {
    Operand::Lit(GuardLiteral::String(v.to_string()))
}

fn int(v: i64) -> Operand {
    Operand::Lit(GuardLiteral::Integer(v))
}

fn property(key: &str) -> FieldRef {
    FieldRef::Property(key.to_string())
}

fn block_column(name: &str) -> FieldRef {
    FieldRef::Column {
        relation: "block".to_string(),
        name: name.to_string(),
    }
}

fn cmp(field: FieldRef, op: CmpOp, rhs: Operand) -> Pattern {
    Pattern::Field { field, op, rhs }
}

const OPS: &[CmpOp] = &[
    CmpOp::Eq,
    CmpOp::Ne,
    CmpOp::Gt,
    CmpOp::Lt,
    CmpOp::Gte,
    CmpOp::Lte,
];

/// Every field kind against every literal kind with every operator. That
/// includes the ordered text comparison `Guard::from_body` refuses: a guard
/// built by hand can hold one, and the evaluators must still agree on it.
fn comparison_strategy() -> impl Strategy<Value = Pattern> {
    let field = prop_oneof![
        1 => Just(FieldRef::Name),
        3 => prop::sample::select(KEYS).prop_map(property),
        1 => Just(block_column("content_type")),
        1 => Just(block_column("collapsed")),
    ];
    let literal = prop_oneof![
        prop::sample::select(NAMES).prop_map(text),
        prop::sample::select(KINDS).prop_map(text),
        Just(text(DATE_TIME)),
        prop::sample::select(INTEGERS).prop_map(int),
        prop::sample::select(INTEGERS).prop_map(int),
    ];
    (field, prop::sample::select(OPS), literal).prop_map(|(field, op, rhs)| cmp(field, op, rhs))
}

/// A clock-driven guard: BlockExists paths that always carry `{today}`, under
/// arbitrary And/Or/Not (the inhibitor family — the journal rule generalized).
fn clock_body_strategy() -> impl Strategy<Value = Pattern> {
    let leaf = prop_oneof![
        Just(vec![
            PathSegment::Lit("Journals".to_string()),
            PathSegment::Builtin(BuiltinRef::Today)
        ]),
        Just(vec![
            PathSegment::Lit("Work".to_string()),
            PathSegment::Builtin(BuiltinRef::Today)
        ]),
        Just(vec![PathSegment::Builtin(BuiltinRef::Today)]),
    ]
    .prop_map(|segments| Pattern::BlockExists(PathPattern { segments }));
    recursive_bool(leaf)
}

/// A block-driven guard: HasTag / field comparisons / literal-path existence,
/// under arbitrary And/Or/Not. No builtin (block-subject by construction).
fn block_body_strategy() -> impl Strategy<Value = Pattern> {
    let leaf = prop_oneof![
        1 => prop::sample::select(TAGS).prop_map(|t| Pattern::HasTag(t.to_string())),
        4 => comparison_strategy(),
        1 => (prop::sample::select(NAMES), prop::sample::select(NAMES)).prop_map(|(a, b)| {
            Pattern::BlockExists(PathPattern {
                segments: vec![
                    PathSegment::Lit(a.to_string()),
                    PathSegment::Lit(b.to_string()),
                ],
            })
        }),
    ];
    // `Parent` joins the recursion so the oracle stays TOTAL over the
    // block-driven grammar: every leaf is reachable under either hop and
    // every hop under And/Or/Not.
    leaf.prop_recursive(3, 12, 3, |inner| {
        prop_oneof![
            inner.clone().prop_map(|p| Pattern::Not(Box::new(p))),
            inner.clone().prop_map(|p| Pattern::Parent(Box::new(p))),
            inner.clone().prop_map(|p| Pattern::Child(Box::new(p))),
            inner.clone().prop_map(|p| Pattern::Sibling(Box::new(p))),
            prop::collection::vec(inner.clone(), 1..3).prop_map(Pattern::And),
            prop::collection::vec(inner, 1..3).prop_map(Pattern::Or),
        ]
    })
}

/// Wrap a leaf strategy in bounded And/Or/Not nesting. No `Parent`: it is
/// block-driven, so it is illegal under the clock subject.
fn recursive_bool(
    leaf: impl Strategy<Value = Pattern> + 'static,
) -> impl Strategy<Value = Pattern> {
    leaf.prop_recursive(3, 12, 3, |inner| {
        prop_oneof![
            inner.clone().prop_map(|p| Pattern::Not(Box::new(p))),
            prop::collection::vec(inner.clone(), 1..3).prop_map(Pattern::And),
            prop::collection::vec(inner, 1..3).prop_map(Pattern::Or),
        ]
    })
}

fn guard_strategy() -> impl Strategy<Value = Guard> {
    prop_oneof![
        1 => clock_body_strategy().prop_map(|body| Guard {
            subject: Subject::Clock,
            body
        }),
        4 => block_body_strategy().prop_map(|body| Guard {
            subject: Subject::Block,
            body
        }),
    ]
}

/// Every number a cell or a literal is drawn from, in ascending order.
const ASCENDING: &[Value] = &[
    Value::Integer(i64::MIN),
    Value::Integer(-1),
    Value::Integer(0),
    Value::Float(0.5),
    Value::Integer(1),
    Value::Integer(TWO_POW_53),
    Value::Integer(TWO_POW_53 + 1),
    Value::Integer(i64::MAX),
    Value::Float(9_223_372_036_854_775_808.0),
];

/// A block whose cell makes a bare ordered comparison true, added to `world`.
/// Free drawing seldom reaches one, and hides it under other predicates.
fn true_ordered_case() -> impl Strategy<Value = (InMemoryWorld, Guard)> {
    let comparison = prop::sample::select(&[
        (Ordering::Less, CmpOp::Lt),
        (Ordering::Less, CmpOp::Lte),
        (Ordering::Equal, CmpOp::Lte),
        (Ordering::Equal, CmpOp::Gte),
        (Ordering::Greater, CmpOp::Gte),
        (Ordering::Greater, CmpOp::Gt),
    ])
    .prop_flat_map(|(order, op)| {
        let pairs: Vec<(Value, i64)> = ASCENDING
            .iter()
            .enumerate()
            .flat_map(|(c, cell)| ASCENDING.iter().enumerate().map(move |l| (c, cell, l)))
            .filter(|(c, _, (l, _))| c.cmp(l) == order)
            .filter_map(|(_, cell, (_, literal))| match literal {
                Value::Integer(i) => Some((cell.clone(), *i)),
                _ => None,
            })
            .collect();
        (prop::sample::select(pairs), Just(op))
    });
    (world_strategy(), prop::sample::select(KEYS), comparison).prop_map(
        |(mut world, key, ((cell, literal), op))| {
            let mut block = wb("ordered", "note", None, &[], None);
            block.properties.insert(key.to_string(), cell);
            world.blocks.push(block);
            let guard = Guard {
                subject: Subject::Block,
                body: cmp(property(key), op, int(literal)),
            };
            (world, guard)
        },
    )
}

fn case_strategy() -> impl Strategy<Value = (InMemoryWorld, Guard)> {
    prop_oneof![
        3 => (world_strategy(), guard_strategy()),
        1 => true_ordered_case(),
    ]
}

/// The binding SETS of the two evaluators are equal.
fn binding_sets_agree(world: &InMemoryWorld, guard: &Guard) -> Result<(), String> {
    let inmem = inmem_bindings(guard, world);
    let sql = rt().block_on(sql_bindings(guard, world));
    if inmem == sql {
        return Ok(());
    }
    Err(format!(
        "DISAGREEMENT in memory {inmem:?}, in SQL {sql:?}\nsql = {}",
        guard.to_sql(&CurrentSchema).expect("compiles")
    ))
}

/// The SUBJECT-BOUND form the dispatcher gate actually issues (ADR 0031)
/// gives the in-memory verdict per subject — including for an id absent
/// from the world, the fail-shut case a naive `enabled()` gate gets wrong.
fn gate_verdicts_agree(world: &InMemoryWorld, guard: &Guard) -> Result<(), String> {
    let inmem = inmem_bindings(guard, world);
    let (subjects, expected): (Vec<String>, Vec<bool>) = match &guard.subject {
        Subject::Relation(r) => unreachable!("guard_strategy generates no relation guard: {r}"),
        Subject::Clock => (vec![], vec![!inmem.is_empty()]),
        Subject::Block => world
            .blocks
            .iter()
            .map(|b| b.id.clone())
            .chain(std::iter::once("b:absent-from-world".to_string()))
            .map(|id| {
                let bound = inmem.contains(&id);
                (id, bound)
            })
            .unzip(),
    };
    let sql = rt().block_on(sql_gate_verdicts(guard, world, &subjects));
    if expected == sql {
        return Ok(());
    }
    Err(format!(
        "GATE DISAGREEMENT for {subjects:?}: in memory {expected:?}, in SQL {sql:?}"
    ))
}

/// A fixed state with the verdict it must get: one block with the given cells.
struct Example {
    name: String,
    world: InMemoryWorld,
    guard: Guard,
    expected: bool,
}

fn example(
    name: &str,
    properties: &[(&str, Value)],
    columns: &[(&str, Value)],
    body: Pattern,
    expected: bool,
) -> Example {
    let owned = |cells: &[(&str, Value)]| {
        cells
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect::<HashMap<_, _>>()
    };
    let mut block = wb("x", "note", None, &[], None);
    block.properties = owned(properties);
    block.columns = owned(columns);
    Example {
        name: name.to_string(),
        world: InMemoryWorld::new(vec![block], TODAYS[0]),
        guard: Guard {
            subject: Subject::Block,
            body,
        },
        expected,
    }
}

/// Fixed states that go through the same property as the drawn ones.
fn examples() -> Vec<Example> {
    let words = |v: &str| Value::String(v.to_string());
    let mut out = vec![
        example("And([])", &[], &[], Pattern::And(vec![]), true),
        example("Or([])", &[], &[], Pattern::Or(vec![]), false),
        example(
            "name > \"m\"",
            &[],
            &[],
            cmp(FieldRef::Name, CmpOp::Gt, text("m")),
            false,
        ),
    ];
    for (name, cell, op, literal, expected) in [
        ("absent == 1", None, CmpOp::Eq, 1, false),
        ("absent > 1", None, CmpOp::Gt, 1, false),
        ("absent != 1", None, CmpOp::Ne, 1, true),
        ("null == 1", Some(Value::Null), CmpOp::Eq, 1, false),
        ("null > 1", Some(Value::Null), CmpOp::Gt, 1, false),
        ("null != 1", Some(Value::Null), CmpOp::Ne, 1, true),
        ("zebra > 1", Some(words("zebra")), CmpOp::Gt, 1, false),
        ("true == 1", Some(Value::Boolean(true)), CmpOp::Eq, 1, true),
        ("true > 0", Some(Value::Boolean(true)), CmpOp::Gt, 0, true),
        (
            "false == 0",
            Some(Value::Boolean(false)),
            CmpOp::Eq,
            0,
            true,
        ),
        ("1 == 1", Some(Value::Integer(1)), CmpOp::Eq, 1, true),
        ("1 != 1", Some(Value::Integer(1)), CmpOp::Ne, 1, false),
        ("1 > 1", Some(Value::Integer(1)), CmpOp::Gt, 1, false),
        ("1 < 1", Some(Value::Integer(1)), CmpOp::Lt, 1, false),
        ("1 >= 1", Some(Value::Integer(1)), CmpOp::Gte, 1, true),
        ("1 <= 1", Some(Value::Integer(1)), CmpOp::Lte, 1, true),
        ("1.0 == 1", Some(Value::Float(1.0)), CmpOp::Eq, 1, true),
        ("1.5 == 1", Some(Value::Float(1.5)), CmpOp::Eq, 1, false),
        ("1.5 > 1", Some(Value::Float(1.5)), CmpOp::Gt, 1, true),
        ("-1.5 < -1", Some(Value::Float(-1.5)), CmpOp::Lt, -1, true),
        (
            "2^53 + 1 > 2^53",
            Some(Value::Integer(TWO_POW_53 + 1)),
            CmpOp::Gt,
            TWO_POW_53,
            true,
        ),
        (
            "2^63 as a float > i64::MAX",
            Some(Value::Float(9_223_372_036_854_775_808.0)),
            CmpOp::Gt,
            i64::MAX,
            true,
        ),
    ] {
        let cells: Vec<_> = cell.into_iter().map(|v| ("kind", v)).collect();
        out.push(example(
            name,
            &cells,
            &[],
            cmp(property("kind"), op, int(literal)),
            expected,
        ));
    }
    for (name, cell, op, expected) in [
        ("text == itself", words(DATE_TIME), CmpOp::Eq, true),
        ("text != itself", words(DATE_TIME), CmpOp::Ne, false),
        (
            "DateTime == its own text",
            Value::DateTime(DATE_TIME.to_string()),
            CmpOp::Eq,
            true,
        ),
        (
            "DateTime != its own text",
            Value::DateTime(DATE_TIME.to_string()),
            CmpOp::Ne,
            false,
        ),
    ] {
        out.push(example(
            name,
            &[("kind", cell)],
            &[],
            cmp(property("kind"), op, text(DATE_TIME)),
            expected,
        ));
    }
    for (name, column, cell, op, literal, expected) in [
        (
            "INTEGER column 1 == \"1\"",
            "collapsed",
            Value::Integer(1),
            CmpOp::Eq,
            text("1"),
            false,
        ),
        (
            "INTEGER column 1 != \"1\"",
            "collapsed",
            Value::Integer(1),
            CmpOp::Ne,
            text("1"),
            true,
        ),
        (
            "TEXT column \"1\" == 1",
            "content_type",
            words("1"),
            CmpOp::Eq,
            int(1),
            false,
        ),
    ] {
        out.push(example(
            name,
            &[],
            &[(column, cell)],
            cmp(block_column(column), op, literal),
            expected,
        ));
    }
    let nested = Value::Object(HashMap::from([("b".to_string(), Value::Integer(7))]));
    out.push(example(
        "key \"a.b\" beside a: {b}",
        &[("a.b", Value::Integer(1)), ("a", nested.clone())],
        &[],
        cmp(property("a.b"), CmpOp::Eq, int(1)),
        true,
    ));
    out.push(example(
        "no key \"a.b\" beside a: {b}",
        &[("a", nested)],
        &[],
        cmp(property("a.b"), CmpOp::Eq, int(7)),
        false,
    ));
    for key in ["a[0]", "", "a b", "it's", "$x"] {
        out.push(example(
            &format!("key {key:?}"),
            &[(key, Value::Integer(1))],
            &[],
            cmp(property(key), CmpOp::Eq, int(1)),
            true,
        ));
    }
    out
}

/// How many drawn cases reached the states a wrong comparison rule gets wrong.
#[derive(Debug, Default, Clone, Copy)]
struct Reached {
    true_ordered: usize,
    kind_mismatch: usize,
    special_key: usize,
}

impl Reached {
    fn count(&mut self, world: &InMemoryWorld, guard: &Guard) {
        let mut comparisons = Vec::new();
        collect_comparisons(&guard.body, &mut comparisons);
        let any = |f: &dyn Fn(&FieldRef, CmpOp, &Operand, &Value) -> bool| {
            comparisons.iter().any(|(field, op, rhs)| {
                world
                    .blocks
                    .iter()
                    .filter_map(|b| cell(b, field))
                    .any(|v| f(field, *op, rhs, &v))
            })
        };
        let is_text = |v: &Value| matches!(v, Value::String(_) | Value::DateTime(_));
        let text_literal = |rhs: &Operand| matches!(rhs, Operand::Lit(GuardLiteral::String(_)));
        self.true_ordered += usize::from(comparisons.iter().any(|(field, op, rhs)| {
            !matches!(op, CmpOp::Eq | CmpOp::Ne)
                && !inmem_bindings(
                    &Guard {
                        subject: Subject::Block,
                        body: cmp(field.clone(), *op, rhs.clone()),
                    },
                    world,
                )
                .is_empty()
        }));
        self.kind_mismatch += usize::from(any(&|_, _, rhs, v| {
            *v != Value::Null && is_text(v) != text_literal(rhs)
        }));
        self.special_key += usize::from(any(
            &|field, _, _, _| matches!(field, FieldRef::Property(k) if k != "kind"),
        ));
    }
}

fn collect_comparisons(p: &Pattern, out: &mut Vec<(FieldRef, CmpOp, Operand)>) {
    match p {
        Pattern::Field { field, op, rhs } => out.push((field.clone(), *op, rhs.clone())),
        Pattern::HasTag(_) | Pattern::BlockExists(_) => {}
        Pattern::And(ps) | Pattern::Or(ps) => {
            ps.iter().for_each(|p| collect_comparisons(p, out));
        }
        Pattern::Not(p) | Pattern::Parent(p) | Pattern::Child(p) | Pattern::Sibling(p) => {
            collect_comparisons(p, out);
        }
    }
}

fn cell(block: &WorldBlock, field: &FieldRef) -> Option<Value> {
    match field {
        FieldRef::Name => Some(Value::String(block.name.clone())),
        FieldRef::Property(k) => block.properties.get(k).cloned(),
        FieldRef::Column { name, .. } => block.columns.get(name).cloned(),
    }
}

/// Run `agree` over the fixed examples, then over drawn worlds and guards.
fn check_agreement(agree: fn(&InMemoryWorld, &Guard) -> Result<(), String>) {
    let mut red = Vec::new();
    for Example {
        name,
        world,
        guard,
        expected,
    } in examples()
    {
        println!("example {name:?}: {:?} over {:?}", guard.body, world.blocks);
        // Caught, so that one panic does not hide the examples after it.
        let verdict = std::panic::catch_unwind(|| {
            agree(&world, &guard).and_then(|()| {
                let holds = !inmem_bindings(&guard, &world).is_empty();
                if holds == expected {
                    Ok(())
                } else {
                    Err(format!("both evaluators say {holds}, demanded {expected}"))
                }
            })
        })
        .unwrap_or_else(|panic| Err(format!("PANIC {:?}", panic.downcast_ref::<String>())));
        if let Err(why) = verdict {
            println!("RED example {name:?}: {why}");
            red.push(name);
        }
    }
    assert!(red.is_empty(), "red examples: {red:?}");

    let reached = std::cell::Cell::new(Reached::default());
    let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: 400,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    runner
        .run(&case_strategy(), |(world, guard)| {
            println!("case: {guard:?} over {:?} on {}", world.blocks, world.today);
            let mut counts = reached.get();
            counts.count(&world, &guard);
            reached.set(counts);
            agree(&world, &guard).map_err(|why| {
                println!("RED case: {why}");
                TestCaseError::fail(why)
            })
        })
        .unwrap_or_else(|e| panic!("{e}"));

    let reached = reached.get();
    println!("[agreement] reached {reached:?}");
    assert!(
        reached.true_ordered > 0 && reached.kind_mismatch > 0 && reached.special_key > 0,
        "the generators missed a state the property is about: {reached:?}"
    );
}

/// The pinned invariant: in-memory ≡ SQL, on every generated world+guard.
#[test]
fn in_memory_agrees_with_sql() {
    check_agreement(binding_sets_agree);
}

#[test]
fn gate_bound_form_agrees_with_in_memory() {
    check_agreement(gate_verdicts_agree);
}

// ─── Refusals: what neither evaluator may answer ──────────────────────────

/// One step around a comparison. `And`/`Or` put an accepted part before it, so
/// a check that stops at the first part misses it.
fn wrap(inner: Pattern, step: usize) -> Pattern {
    let accepted = || Pattern::HasTag(TAGS[0].to_string());
    match step {
        0 => Pattern::Not(Box::new(inner)),
        1 => Pattern::Parent(Box::new(inner)),
        2 => Pattern::Child(Box::new(inner)),
        3 => Pattern::Sibling(Box::new(inner)),
        4 => Pattern::And(vec![accepted(), inner]),
        _ => Pattern::Or(vec![accepted(), inner]),
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 400,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn from_body_refuses_an_ordered_text_comparison_at_any_depth(
        (field, spelled) in prop_oneof![
            Just((FieldRef::Name, "name".to_string())),
            prop::sample::select(KEYS).prop_map(|k| (property(k), k.to_string())),
            Just((block_column("content_type"), "block.content_type".to_string())),
        ],
        op in prop::sample::select(vec![CmpOp::Gt, CmpOp::Lt, CmpOp::Gte, CmpOp::Lte]),
        literal in prop::sample::select(NAMES),
        steps in prop::collection::vec(0usize..6, 0..5),
    ) {
        println!("case: {field:?} {op:?} {literal:?} under {steps:?}");
        let body = |rhs: Operand| {
            steps
                .iter()
                .fold(cmp(field.clone(), op, rhs), |inner, step| wrap(inner, *step))
        };
        prop_assert_eq!(
            Guard::from_body(body(text(literal))),
            Err(GuardParseError::OrderedTextComparison {
                field: spelled,
                literal: literal.to_string(),
            })
        );
        prop_assert!(Guard::from_body(body(int(1))).is_ok());
    }
}

/// The SQL compiler refuses `key` by name, under any `steps` around it.
fn key_is_refused_by_name(key: &str, steps: &[usize]) -> Result<(), String> {
    println!("case: {key:?} under {steps:?}");
    let guard = Guard {
        subject: Subject::Block,
        body: steps
            .iter()
            .fold(cmp(property(key), CmpOp::Eq, int(1)), |inner, step| {
                wrap(inner, *step)
            }),
    };
    let refusal = Err(GuardEvalError::UnsupportedPropertyKey {
        key: key.to_string(),
    });
    let got = guard.to_sql(&CurrentSchema);
    if got == refusal {
        return Ok(());
    }
    Err(format!("key {key:?} is not refused by name: {got:?}"))
}

#[test]
fn an_unsupported_property_key_is_refused_by_name() {
    let red: Vec<String> = ["a\"b", "a\\b", "a\u{1f}b", "a\u{7f}b", "a\u{9f}b"]
        .iter()
        .filter_map(|key| key_is_refused_by_name(key, &[]).err())
        .collect();
    assert!(red.is_empty(), "red examples: {red:?}");

    let bad = prop_oneof![
        Just('"'),
        Just('\\'),
        prop::char::range('\0', '\u{1f}'),
        prop::char::range('\u{7f}', '\u{9f}'),
    ];
    let steps = prop::collection::vec(0usize..6, 0..3);
    let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: 400,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    runner
        .run(
            &("[a-z.']{0,3}", bad, "[a-z.']{0,3}", steps),
            |(before, bad, after, steps)| {
                key_is_refused_by_name(&format!("{before}{bad}{after}"), &steps)
                    .map_err(TestCaseError::fail)
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
}

// ─── The relation arm: one guard, two evaluators, over integration_state ───

/// The `integration_state` columns the relation guards below compare, seeded
/// into a table shaped like the production mirror.
struct MirrorRow {
    id: &'static str,
    config_status: &'static str,
    configurable: i64,
    configure_progress: &'static str,
}

const MIRROR: &[MirrorRow] = &[
    MirrorRow {
        id: "integration:gcal",
        config_status: "unconfigured",
        configurable: 1,
        configure_progress: "",
    },
    MirrorRow {
        id: "integration:gmail",
        config_status: "configured",
        configurable: 1,
        configure_progress: "",
    },
    MirrorRow {
        id: "integration:todoist",
        config_status: "unconfigured",
        configurable: 0,
        configure_progress: "",
    },
    MirrorRow {
        id: "integration:claude-history",
        config_status: "unconfigured",
        configurable: 1,
        configure_progress: "Waiting for you to finish in the browser.",
    },
];

async fn setup_mirror_db() -> DbHandle {
    let (backend, handle) = TursoBackend::new_in_memory().await.expect("in-memory db");
    std::mem::forget(backend);
    handle
        .execute_ddl(
            "CREATE TABLE integration_state (id TEXT PRIMARY KEY, config_status TEXT NOT NULL, \
             configurable INTEGER NOT NULL, configure_progress TEXT NOT NULL)",
        )
        .await
        .expect("ddl");
    for r in MIRROR {
        handle
            .execute(
                "INSERT INTO integration_state (id, config_status, configurable, \
                 configure_progress) VALUES (?, ?, ?, ?)",
                vec![
                    turso::Value::Text(r.id.to_string()),
                    turso::Value::Text(r.config_status.to_string()),
                    turso::Value::Integer(r.configurable),
                    turso::Value::Text(r.configure_progress.to_string()),
                ],
            )
            .await
            .expect("seed mirror row");
    }
    handle
}

fn row_values(r: &MirrorRow) -> HashMap<String, Value> {
    HashMap::from([
        ("id".to_string(), Value::String(r.id.to_string())),
        (
            "config_status".to_string(),
            Value::String(r.config_status.to_string()),
        ),
        ("configurable".to_string(), Value::Integer(r.configurable)),
        (
            "configure_progress".to_string(),
            Value::String(r.configure_progress.to_string()),
        ),
    ])
}

/// The SQL gate's verdict per seeded row, in `MIRROR` order.
async fn sql_relation_verdicts(guard: &Guard) -> Vec<bool> {
    let handle = setup_mirror_db().await;
    let sql = guard
        .to_sql_bound(&CurrentSchema)
        .expect("a relation guard compiles");
    let mut out = Vec::new();
    for r in MIRROR {
        let rows = handle
            .query_positional(&sql, vec![turso::Value::Text(r.id.to_string())])
            .await
            .unwrap_or_else(|e| panic!("relation gate query failed:\n{sql}\n\nerror: {e}"));
        out.push(!rows.is_empty());
    }
    out
}

/// The two evaluators must agree row for row, for every guard shape the
/// relation grammar admits.
#[test]
fn a_relation_guard_binds_the_matching_row_in_sql() {
    let sources = [
        "integration.config_status == \"unconfigured\"",
        "integration.config_status != \"unconfigured\"",
        "integration.configurable == 1",
        "integration.configurable == \"1\"",
        "integration.configure_progress == \"\"",
        "integration.config_status == \"unconfigured\" and integration.configurable == 1",
        "integration.config_status == \"unconfigured\" and integration.configurable == 1 and \
         integration.configure_progress == \"\"",
        "integration.config_status == \"configured\" or integration.configurable == 0",
        "not integration.configurable == 1",
    ];
    for source in sources {
        let guard = Guard::parse(source).unwrap_or_else(|e| panic!("{source:?} must parse: {e}"));
        let sql = rt().block_on(sql_relation_verdicts(&guard));
        let rows: Vec<bool> = MIRROR
            .iter()
            .map(|r| {
                guard
                    .evaluate_row(&row_values(r))
                    .unwrap_or_else(|e| panic!("{source:?} must evaluate over a row: {e}"))
            })
            .collect();
        assert_eq!(
            rows,
            sql,
            "AGREEMENT DISAGREEMENT for {source:?}\n  rows: {:?}",
            MIRROR.iter().map(|r| r.id).collect::<Vec<_>>()
        );
    }
}

/// A row missing a column the guard names has no answer, in either direction —
/// the render layer must be told rather than shown a fabricated `false`.
#[test]
fn a_row_without_the_guards_column_is_an_error_not_a_false() {
    let guard = Guard::parse("integration.configurable == 1").expect("parses");
    let mut row = row_values(&MIRROR[0]);
    row.remove("configurable");
    let err = guard
        .evaluate_row(&row)
        .expect_err("a missing column must not read as `false`");
    let msg = err.to_string();
    assert!(
        msg.contains("configurable"),
        "the error must name the missing column, got: {msg}"
    );
}
