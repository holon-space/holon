//! The stored view of an advice rule: its rows equal a plain query over the
//! tables, and its size follows the blocks that match the rule.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::PathBuf;

use holon_advice::AdviceRule;
use holon_advice::AnchorSelector;
use holon_advice::PropEqSpec;
use holon_advice::ReconcileOutcome;
use holon_advice::ScoringTemplate;
use holon_advice::parse_advice_rule;
use holon_advice::reconcile_advice_rule;
use holon_api::EntityName;
use holon_turso::matview_manager::drop_named_view;
use holon_turso::matview_manager::reconcile_named_view;
use holon_turso::schema_modules::fixed_view_tables_sql;
use holon_turso::schema_modules::fixed_views;
use holon_turso::sql_utils::sql_statements;
use holon_turso::turso::DbHandle;
use holon_turso::turso::TursoBackend;
use proptest::prelude::*;

const VIEW: &str = "advice_rule_r";
const WATCH: &str = "watch_view_of_the_rule";
const COMMON: &str = "common";
const TAGS: &[&str] = &[COMMON, "task", "lesson", "urgent"];
const TYPES: &[&str] = &["note", "person"];
/// JSON values of the property `status`.
const STATUSES: &[&str] = &["\"open\"", "\"done\"", "1"];
const BLOCKS: usize = 5;

type Row = (String, String, i64);

/// A database file with the tables of the product.
struct Store {
    folder: tempfile::TempDir,
    starts: usize,
    _backend: TursoBackend,
    db: DbHandle,
}

impl Store {
    async fn new() -> Self {
        let folder = tempfile::tempdir().expect("temp folder");
        let (_backend, db) = Self::open(folder.path().join("0.db")).await;
        Self {
            folder,
            starts: 0,
            _backend,
            db,
        }
    }

    async fn open(file: PathBuf) -> (TursoBackend, DbHandle) {
        let file = TursoBackend::open_database(file).expect("open the database");
        let events = tokio::sync::broadcast::channel(1024).0;
        let (backend, db) = TursoBackend::new(file, events).expect("backend");
        for ddl in fixed_view_tables_sql().flat_map(sql_statements) {
            db.execute_ddl(ddl).await.expect(ddl);
        }
        // The worlds hold tags without their block.
        let off = "PRAGMA foreign_keys = OFF";
        db.execute(off, vec![]).await.expect(off);
        db.transition_to_ready().await.expect("ready");
        (backend, db)
    }

    /// Without these views the next open takes the file for one of an old build
    /// and copies its rows into a new file, without the view of the rule.
    async fn add_fixed_views(&self) {
        for view in fixed_views() {
            let made = reconcile_named_view(&self.db, &view.name, &view.select).await;
            made.expect("a fixed view");
            for index in view.index_statements() {
                self.db.execute_ddl(&index).await.expect("its index");
            }
        }
    }

    /// Opens a copy of the files: one process keeps an open database by its
    /// path, so the same path could give the old one back.
    async fn restart(self, clean: bool) -> Self {
        if clean {
            self.db.shutdown().await.expect("shutdown");
        }
        let file = |start: usize, end: &str| self.folder.path().join(format!("{start}.db{end}"));
        let starts = self.starts + 1;
        for end in ["", "-wal"] {
            if file(self.starts, end).exists() {
                std::fs::copy(file(self.starts, end), file(starts, end)).expect("copy");
            }
        }
        let (_backend, db) = Self::open(file(starts, "")).await;
        Self {
            folder: self.folder,
            starts,
            _backend,
            db,
        }
    }

    async fn names(&self, filter: &str) -> BTreeSet<String> {
        let sql = format!("SELECT name FROM sqlite_master WHERE {filter}");
        let rows = self.db.query(&sql, HashMap::new()).await.expect("names");
        rows.iter()
            .map(|row| row["name"].as_string().expect("a name").to_string())
            .collect()
    }

    /// The rows of the rule's view and of all that the engine keeps for it.
    async fn stored(&self) -> i64 {
        let mut tables = self
            .names("type = 'table' AND name LIKE '__turso_internal_dbsp_%'")
            .await;
        tables.insert(VIEW.into());
        let mut stored = 0;
        for table in tables {
            let sql = format!("SELECT COUNT(*) AS n FROM {table}");
            let rows = self.db.query(&sql, HashMap::new()).await.expect(&sql);
            stored += rows[0]["n"].as_i64().expect("a count");
        }
        stored
    }

    async fn scores(&self, sql: &str) -> Vec<Row> {
        let rows = self.db.query(sql, HashMap::new()).await;
        let rows = rows.unwrap_or_else(|e| panic!("{sql}: {e:#}"));
        let mut rows: Vec<Row> = rows
            .iter()
            .map(|row| {
                let text = |column: &str| row[column].as_string().expect("text").to_string();
                (
                    text("anchor_id"),
                    text("lesson_id"),
                    row["shared_tag_count"].as_i64().expect("a count"),
                )
            })
            .collect();
        rows.sort();
        rows
    }
}

fn rule(anchor: AnchorSelector, source: AnchorSelector) -> AdviceRule {
    let mut rule = parse_advice_rule(
        "name: r\nactive: true\nk: 3\nanchor:\n  has_tag: x\ncandidates:\n  \
         tag_overlap_recency:\n    source:\n      has_tag: x\n",
    )
    .expect("the rule parses");
    rule.anchor = anchor;
    let ScoringTemplate::TagOverlapRecency(spec) = &mut rule.candidates;
    spec.source = source;
    rule
}

fn source(rule: &AdviceRule) -> &AnchorSelector {
    let ScoringTemplate::TagOverlapRecency(spec) = &rule.candidates;
    &spec.source
}

fn has_tag(tag: &str) -> AnchorSelector {
    AnchorSelector::HasTag(tag.into())
}

fn entity(name: &str) -> AnchorSelector {
    AnchorSelector::Entity(EntityName::new(name))
}

fn status(value: &str) -> AnchorSelector {
    AnchorSelector::PropEq(PropEqSpec {
        key: "status".into(),
        value: value.into(),
    })
}

/// The meaning of a selector, written without the crate's own lowering.
fn holds(selector: &AnchorSelector, id: &str) -> String {
    let raw =
        |test: String| format!("EXISTS (SELECT 1 FROM block_raw x WHERE x.id = {id} AND {test})");
    match selector {
        AnchorSelector::HasTag(tag) => {
            format!(
                "EXISTS (SELECT 1 FROM block_tags x WHERE x.block_id = {id} AND x.tag = '{tag}')"
            )
        }
        AnchorSelector::Entity(name) => raw(format!("x.block_type = '{}'", name.as_str())),
        AnchorSelector::PropEq(PropEqSpec { key, value }) => {
            raw(format!("json_extract(x.properties, '$.{key}') = '{value}'"))
        }
        AnchorSelector::And(parts) => {
            let parts: Vec<_> = parts.iter().map(|part| holds(part, id)).collect();
            parts.join(" AND ")
        }
    }
}

fn plain_query(rule: &AdviceRule) -> String {
    format!(
        "SELECT a.block_id AS anchor_id, c.block_id AS lesson_id, COUNT(*) AS shared_tag_count \
         FROM block_tags a JOIN block_tags c ON c.tag = a.tag AND c.block_id <> a.block_id WHERE \
         {} AND {} GROUP BY a.block_id, c.block_id",
        holds(&rule.anchor, "a.block_id"),
        holds(source(rule), "c.block_id"),
    )
}

/// The view that existing stores hold: it pairs all blocks with a common tag
/// and applies the rule after that.
fn pairs_first(rule: &AdviceRule) -> String {
    let mut seq = 0;
    let mut lower = |selector: &AnchorSelector, id: &str, raw: &str| {
        let parts = selector.lower(id, raw, &mut seq).expect("a safe selector");
        let raw_join = format!("JOIN block_raw {raw} ON {raw}.id = {id}");
        let mut joins = Vec::from_iter(parts.needs_block_raw.then_some(raw_join));
        joins.extend(parts.joins);
        (joins, parts.predicates)
    };
    let (mut joins, mut tests) = lower(&rule.anchor, "atg.block_id", "a");
    let (more_joins, more_tests) = lower(source(rule), "ctg.block_id", "c");
    joins.extend(more_joins);
    tests.extend(more_tests);
    let tests = if tests.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", tests.join(" AND "))
    };
    format!(
        "SELECT atg.block_id AS anchor_id, ctg.block_id AS lesson_id, COUNT(*) AS \
         shared_tag_count FROM block_tags atg JOIN block_tags ctg ON ctg.tag = atg.tag AND \
         ctg.block_id <> atg.block_id {}{tests} GROUP BY atg.block_id, ctg.block_id",
        joins.join(" "),
    )
}

/// What the store holds of the rule before the first start.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Before {
    Nothing,
    /// The view that pairs first, with a watch that reads it.
    PairsFirst,
    /// The process stopped after it dropped that view.
    PairsFirstDropped,
}

const BEFORE: [Before; 3] = [
    Before::Nothing,
    Before::PairsFirst,
    Before::PairsFirstDropped,
];

#[derive(Debug, Clone)]
enum Change {
    /// Replaces all tags of a block, as the writer of tags does.
    Tags(usize, BTreeSet<&'static str>),
    /// Writes the block with its type and its status, or deletes it.
    Block(usize, Option<(&'static str, Option<&'static str>)>),
}

#[derive(Debug, Clone)]
enum Step {
    /// All changes in one transaction.
    Write(Vec<Change>),
    /// A new text of the rule, or none.
    Rule(Option<(AnchorSelector, AnchorSelector)>),
    Restart {
        clean: bool,
    },
}

#[derive(Debug, Clone)]
struct Case {
    world: Vec<Change>,
    before: Before,
    rule: (AnchorSelector, AnchorSelector),
    steps: Vec<Step>,
}

fn tags() -> impl Strategy<Value = BTreeSet<&'static str>> {
    let others = prop::sample::subsequence(&TAGS[1..], 0..=2);
    (prop::bool::weighted(0.8), others)
        .prop_map(|(common, others)| others.into_iter().chain(common.then_some(COMMON)).collect())
}

fn block() -> impl Strategy<Value = (&'static str, Option<&'static str>)> {
    (
        prop::sample::select(TYPES),
        prop::option::of(prop::sample::select(STATUSES)),
    )
}

fn change() -> impl Strategy<Value = Change> {
    prop_oneof![
        (0..BLOCKS, tags()).prop_map(|(id, tags)| Change::Tags(id, tags)),
        (0..BLOCKS, prop::option::weighted(0.8, block())).prop_map(|(id, b)| Change::Block(id, b)),
    ]
}

fn selector() -> impl Strategy<Value = AnchorSelector> {
    let one = prop_oneof![
        4 => prop::sample::select(TAGS).prop_map(has_tag),
        1 => Just(has_tag("absent")),
        2 => prop::sample::select(TYPES).prop_map(entity),
        2 => prop::sample::select(vec!["open", "done", "1"]).prop_map(status),
    ];
    one.prop_recursive(2, 6, 3, |inner| {
        prop::collection::vec(inner, 1..=3).prop_map(AnchorSelector::And)
    })
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        6 => prop::collection::vec(change(), 1..=3).prop_map(Step::Write),
        2 => prop::option::weighted(0.7, (selector(), selector())).prop_map(Step::Rule),
        1 => any::<bool>().prop_map(|clean| Step::Restart { clean }),
    ]
}

fn case() -> impl Strategy<Value = Case> {
    let world = (
        prop::collection::vec(tags(), BLOCKS),
        prop::collection::vec(block(), BLOCKS),
    );
    (
        world,
        prop::sample::select(BEFORE.to_vec()),
        (selector(), selector()),
        prop::collection::vec(step(), 1..=8),
    )
        .prop_map(|((tags, blocks), before, rule, steps)| Case {
            world: world_of(tags.into_iter().zip(blocks)),
            before,
            rule,
            steps,
        })
}

fn world_of(
    blocks: impl IntoIterator<Item = (BTreeSet<&'static str>, (&'static str, Option<&'static str>))>,
) -> Vec<Change> {
    blocks
        .into_iter()
        .enumerate()
        .flat_map(|(id, (tags, block))| [Change::Block(id, Some(block)), Change::Tags(id, tags)])
        .collect()
}

/// One case for each kind of predicate and each `Before`, with an anchor that
/// is a candidate too.
fn fixed_cases() -> Vec<Case> {
    let kinds = [
        (has_tag("task"), has_tag("lesson")),
        (entity("note"), entity("person")),
        (status("open"), status("done")),
        (
            AnchorSelector::And(vec![has_tag(COMMON), entity("note"), status("open")]),
            AnchorSelector::And(vec![status("done"), has_tag("lesson")]),
        ),
        (has_tag(COMMON), has_tag(COMMON)),
        (has_tag("absent"), has_tag("lesson")),
    ];
    let world = || {
        world_of([
            ([COMMON, "task"].into(), ("note", Some("\"open\""))),
            ([COMMON, "lesson"].into(), ("person", Some("\"done\""))),
            (
                [COMMON, "task", "lesson"].into(),
                ("note", Some("\"open\"")),
            ),
            ([COMMON].into(), ("person", Some("1"))),
            (BTreeSet::new(), ("note", None)),
        ])
    };
    let steps = || {
        vec![
            Step::Write(vec![
                Change::Tags(3, [COMMON, "task", "lesson"].into()),
                Change::Block(3, Some(("person", Some("\"done\"")))),
            ]),
            Step::Restart { clean: false },
            Step::Write(vec![Change::Tags(1, [COMMON, "lesson", "urgent"].into())]),
            Step::Write(vec![
                Change::Tags(0, BTreeSet::new()),
                Change::Block(0, None),
            ]),
            Step::Restart { clean: true },
            Step::Rule(Some((has_tag("lesson"), entity("note")))),
            Step::Rule(None),
        ]
    };
    kinds
        .iter()
        .flat_map(|rule| {
            BEFORE.map(|before| Case {
                world: world(),
                before,
                rule: rule.clone(),
                steps: steps(),
            })
        })
        .collect()
}

/// States that the drawn cases must reach, or the property says nothing.
#[derive(Debug, Default, Clone, Copy)]
struct Reached {
    pairs: usize,
    pairs_after_restart: usize,
    empty: usize,
    without_rule: usize,
}

async fn write(db: &DbHandle, there: &mut BTreeSet<usize>, changes: &[Change]) {
    let mut sql = Vec::new();
    for change in changes {
        match change {
            Change::Tags(id, tags) => {
                sql.push(format!("DELETE FROM block_tags WHERE block_id = 'b{id}'"));
                sql.extend(
                    tags.iter()
                        .map(|tag| format!("INSERT INTO block_tags VALUES ('b{id}', '{tag}')")),
                );
            }
            Change::Block(id, None) => {
                there.remove(id);
                sql.push(format!("DELETE FROM block_raw WHERE id = 'b{id}'"));
            }
            Change::Block(id, Some((kind, status))) => {
                let properties = status.map_or("{}".into(), |s| format!("{{\"status\":{s}}}"));
                sql.push(if there.insert(*id) {
                    format!(
                        "INSERT INTO block_raw (id, block_type, properties) \
                         VALUES ('b{id}', '{kind}', '{properties}')"
                    )
                } else {
                    format!(
                        "UPDATE block_raw SET block_type = '{kind}', properties = '{properties}' \
                         WHERE id = 'b{id}'"
                    )
                });
            }
        }
    }
    let sql = sql.into_iter().map(|sql| (sql, vec![])).collect();
    db.transaction(sql).await.expect("write blocks");
}

async fn reconcile(db: &DbHandle, rule: &AdviceRule) -> Result<ReconcileOutcome, String> {
    let outcome = reconcile_advice_rule(db, rule).await;
    outcome.map_err(|e| format!("the rule has no view: {e:#}"))
}

async fn check(case: &Case, reached: &Cell<Reached>) -> Result<(), String> {
    let mut store = Store::new().await;
    store.add_fixed_views().await;
    let mut there = BTreeSet::new();
    write(&store.db, &mut there, &case.world).await;
    let without_a_rule = store.names("1").await;

    let of =
        |(anchor, source): &(AnchorSelector, AnchorSelector)| rule(anchor.clone(), source.clone());
    let mut live = Some(of(&case.rule));
    let first = of(&case.rule);
    if case.before != Before::Nothing {
        let view = reconcile_named_view(&store.db, VIEW, &pairs_first(&first)).await;
        view.expect("the view that pairs first");
        let watch = format!("SELECT anchor_id, lesson_id FROM {VIEW}");
        let watch = reconcile_named_view(&store.db, WATCH, &watch).await;
        watch.expect("a watch on the view");
        if case.before == Before::PairsFirstDropped {
            let dropped = drop_named_view(&store.db, VIEW).await;
            dropped.expect("drop the view that pairs first");
        }
        store = store.restart(false).await;
    }
    let outcome = reconcile(&store.db, &first).await?;
    if outcome != ReconcileOutcome::Created {
        return Err(format!("first start: {outcome:?}, demanded Created"));
    }

    let start = Step::Write(vec![]);
    let mut restarted = false;
    for (at, step) in std::iter::once(&start).chain(&case.steps).enumerate() {
        match step {
            Step::Write(changes) if changes.is_empty() => {}
            Step::Write(changes) => write(&store.db, &mut there, changes).await,
            Step::Rule(text) => {
                let mut next = of(text.as_ref().unwrap_or(&case.rule));
                next.active = text.is_some();
                reconcile(&store.db, &next).await?;
                live = next.active.then_some(next);
            }
            Step::Restart { clean } => {
                store = store.restart(*clean).await;
                restarted = true;
                if let Some(rule) = &live {
                    let outcome = reconcile(&store.db, rule).await?;
                    if outcome != ReconcileOutcome::Unchanged {
                        return Err(format!("step {at}: {outcome:?}, demanded Unchanged"));
                    }
                }
            }
        }

        let mut counts = reached.get();
        match &live {
            Some(rule) => {
                let view = format!("SELECT * FROM {VIEW}");
                let seen = store.scores(&view).await;
                let demanded = store.scores(&plain_query(rule)).await;
                if seen != demanded {
                    return Err(format!(
                        "step {at} {step:?}: the view holds {seen:?}, demanded {demanded:?}"
                    ));
                }
                counts.pairs += usize::from(!seen.is_empty());
                counts.pairs_after_restart += usize::from(restarted && !seen.is_empty());
                counts.empty += usize::from(seen.is_empty());
            }
            None => {
                let names = store.names("1").await;
                if names != without_a_rule {
                    let left: Vec<_> = names.difference(&without_a_rule).collect();
                    return Err(format!("step {at}: the rule went and left {left:?}"));
                }
                counts.without_rule += 1;
            }
        }
        reached.set(counts);
    }
    Ok(())
}

#[test]
fn the_view_equals_the_plain_query() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let reached = Cell::new(Reached::default());
    let mut red = Vec::new();
    for case in fixed_cases() {
        if let Err(why) = runtime.block_on(check(&case, &reached)) {
            red.push(format!("{:?} before {:?}: {why}", case.rule, case.before));
        }
    }
    assert!(red.is_empty(), "red fixed cases:\n{}", red.join("\n"));

    reached.set(Reached::default());
    let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    runner
        .run(&case(), |case| {
            runtime
                .block_on(check(&case, &reached))
                .map_err(TestCaseError::fail)
        })
        .unwrap_or_else(|e| panic!("{e}"));
    let Reached {
        pairs,
        pairs_after_restart,
        empty,
        without_rule,
    } = reached.get();
    assert!(
        [pairs, pairs_after_restart, empty, without_rule]
            .iter()
            .all(|n| *n > 0),
        "the generators missed a state: {:?}",
        reached.get()
    );
}

/// The rows a rule's view keeps in a store of `blocks` blocks that share one
/// tag, of which 10 are anchors and 10 are candidates. The last block arrives
/// after the view.
async fn stored_with(rule: &AdviceRule, blocks: usize) -> i64 {
    let store = Store::new().await;
    let mut there = BTreeSet::new();
    let world: Vec<_> = (0..blocks)
        .flat_map(|id| {
            let (mark, kind, status) = match id {
                0..10 => (Some("task"), "person", Some("\"open\"")),
                10..20 => (Some("lesson"), "note", Some("\"done\"")),
                _ => (None, "other", None),
            };
            [
                Change::Block(id, Some((kind, status))),
                Change::Tags(id, mark.into_iter().chain([COMMON]).collect()),
            ]
        })
        .collect();
    let (last, first) = (&world[world.len() - 2..], &world[..world.len() - 2]);
    write(&store.db, &mut there, first).await;
    reconcile(&store.db, rule).await.expect("the rule's view");
    write(&store.db, &mut there, last).await;
    store.stored().await
}

/// One fixed rule: the property is the absence of rows, whatever the blocks.
#[test]
fn a_rule_without_a_match_stores_no_pairs() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let rule = rule(has_tag("absent"), has_tag("lesson"));
    let stored = runtime.block_on(stored_with(&rule, 45));
    let tags_of_the_candidates = 20;
    assert!(
        stored <= tags_of_the_candidates,
        "{stored} stored rows, demanded at most {tags_of_the_candidates}"
    );
}

/// A fixed list and not drawn: the inputs are the kinds of predicate, and each
/// run counts the whole store.
#[test]
fn the_stored_rows_follow_the_matching_blocks() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let both = |a, b| AnchorSelector::And(vec![a, b]);
    // The last column: rows that one more block without a match may add. The
    // parts of an `and:` apply in their order, so a first part that matches
    // each block keeps one row of it for the anchors and one for the
    // candidates.
    let kinds = [
        ("tag", has_tag("task"), has_tag("lesson"), 0),
        ("entity", entity("person"), entity("note"), 0),
        ("property", status("open"), status("done"), 0),
        ("no anchor", has_tag("absent"), has_tag("lesson"), 0),
        (
            "and, narrow part first",
            both(has_tag("task"), has_tag(COMMON)),
            both(has_tag("lesson"), has_tag(COMMON)),
            0,
        ),
        (
            "and, wide part first",
            both(has_tag(COMMON), has_tag("task")),
            both(has_tag(COMMON), has_tag("lesson")),
            2,
        ),
    ];
    let mut red = Vec::new();
    for (kind, anchor, source, per_block) in kinds {
        let rule = rule(anchor, source);
        let small = runtime.block_on(stored_with(&rule, 45));
        for blocks in [200, 1000] {
            let stored = runtime.block_on(stored_with(&rule, blocks));
            let most = small + per_block * (blocks as i64 - 45);
            println!("{kind}: {small} rows at 45 blocks, {stored} at {blocks}");
            if stored > most {
                red.push(format!(
                    "{kind}: {small} rows at 45 blocks, {stored} at {blocks}, demanded at most \
                     {most}"
                ));
                // The next size takes minutes when this one is red.
                break;
            }
        }
    }
    assert!(red.is_empty(), "red kinds:\n{}", red.join("\n"));
}
