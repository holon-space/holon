//! A tree over the rows of a shipped stdlib query draws siblings in the order
//! the store holds: the real compiled query, the real streaming tree driver,
//! and the real block operations of one booted session. The oracle reads
//! `parent_id` and `sort_key` of the `block` relation directly.
//!
//! A view over a query without its sort column cannot know the order: it draws
//! the lines by their ids, and above them a notice that names the column and
//! the query.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::QueryLanguage;
use holon_api::Value;
use holon_api::render_types::RenderExpr;
use holon_frontend::AvailableSpace;
use holon_frontend::LiveBlock;
use holon_frontend::QueryContext;
use holon_frontend::ReactiveViewModel;
use holon_frontend::RenderContext;
use holon_frontend::RowOrigin;
use holon_frontend::config::CrdtPreferences;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveEngine;
use holon_frontend::reactive_view::ReactiveView;
use holon_frontend::view_model::ViewKind;
use holon_frontend::view_model::ViewModel;
use holon_pbt_core::part_runner::part_runner;
use holon_pbt_core::retry::retry_until_ok;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;

const GUARD: Duration = Duration::from_secs(120);

/// How long a page may be without a path. A drawn test waits this long for each
/// smaller case, so there a miss ends at the time limit of the test.
const PATH_GUARD: Duration = Duration::from_secs(60);

/// How long a view that shows its lines may still owe its notice.
const NOTICE_GUARD: Duration = Duration::from_secs(10);

/// The feed's day tree (`embedded_page_expanded` in block_profile.yaml) with
/// its item reduced to a text leaf.
const DAY_TREE: &str = r#"tree(#{parent_id: col("parent_id"), sortkey: col("sort_key"), creation_slot: true, virtual_parent: true, item_template: text(col("content"))})"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Descendants,
    FocusedChildren,
    /// The rig's own check: the lines of `descendants` from a query that does
    /// give `sort_key`.
    WithSortKey,
}

impl Source {
    fn prql(self) -> &'static str {
        match self {
            Source::Descendants => "from descendants",
            Source::FocusedChildren => "from focused_children",
            Source::WithSortKey => {
                "from b = block\n\
                 join side:inner p = block_with_path (b.id == p.id)\n\
                 filter (p.path | text.starts_with $context_path_prefix)\n\
                 filter b.content_type != 'source'\n\
                 select {b.id, b.parent_id, b.content, b.content_type, b.sort_key}"
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Op {
    Create,
    SplitAtStart,
    SplitInMiddle,
    SplitAtEnd,
    MoveUp,
    MoveDown,
    Indent,
    Outdent,
    DeleteSubtree,
    DeleteKeepChildren,
}

const OPS: [Op; 10] = [
    Op::Create,
    Op::SplitAtStart,
    Op::SplitInMiddle,
    Op::SplitAtEnd,
    Op::MoveUp,
    Op::MoveDown,
    Op::Indent,
    Op::Outdent,
    Op::DeleteSubtree,
    Op::DeleteKeepChildren,
];

#[derive(Clone, Debug)]
struct Case {
    source: Source,
    store: Store,
    /// Id and parent of each line; the parent is taken modulo the page plus
    /// the lines before this one.
    lines: Vec<(u128, usize)>,
    /// The target is taken modulo the lines the operation applies to.
    steps: Vec<(Op, usize)>,
}

#[derive(Clone, Copy, Debug)]
struct Store {
    loro: bool,
    /// Each line gets a key that starts with the key of every later line. With
    /// Loro on, the store takes no key from outside.
    nested_keys: bool,
}

const SQL: Store = Store {
    loro: false,
    nested_keys: false,
};
const LORO: Store = Store { loro: true, ..SQL };
const NESTED_KEYS: Store = Store {
    nested_keys: true,
    ..SQL
};

fn case_strategy(source: Source, store: Store) -> impl Strategy<Value = Case> {
    (
        prop::collection::vec((any::<u128>(), 0usize..64), 1..9),
        prop::collection::vec((prop::sample::select(OPS.to_vec()), 0usize..64), 0..6),
    )
        .prop_map(move |(lines, steps)| Case {
            source,
            store,
            lines,
            steps,
        })
}

/// Two lines and two children of the second, each pair with ids against its
/// store order: unedited and under each operation at both levels.
fn fixed_cases(source: Source, store: Store) -> Vec<Case> {
    let lines = vec![
        (0xffff << 112, 0),
        (0x1111 << 112, 0),
        (0xeeee << 112, 2),
        (0x2222 << 112, 2),
    ];
    std::iter::once(vec![])
        .chain(
            OPS.into_iter()
                .flat_map(|op| [vec![(op, 0)], vec![(op, 1)]]),
        )
        .map(|steps| Case {
            source,
            store,
            lines: lines.clone(),
            steps,
        })
        .collect()
}

/// For each operation the steps that ran and the steps without a target.
#[derive(Default)]
struct Tally(Mutex<BTreeMap<Op, (usize, usize)>>);

impl Tally {
    fn count(&self, op: Op, ran: bool) {
        let mut tally = self.0.lock().unwrap();
        let (done, without_target) = tally.entry(op).or_default();
        *if ran { done } else { without_target } += 1;
    }
}

struct Booted {
    _dir: tempfile::TempDir,
    engine: Arc<ReactiveEngine>,
    session: Arc<holon_frontend::FrontendSession>,
    shutdown: Arc<holon_api::lifecycle::SessionShutdown>,
}

/// Ends the tasks of a session that a test drops without a quit. A file sync
/// that outlives its database or its runtime reports a fault.
fn end_dropped_session(shutdown: &holon_api::lifecycle::SessionShutdown) {
    shutdown.token().cancel();
    let here = tokio::runtime::Handle::try_current();
    if here.is_ok_and(|rt| rt.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread) {
        // Its tasks cannot run while this thread waits.
        return;
    }
    std::thread::scope(|threads| {
        threads.spawn(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .expect("a runtime to wait in");
            let ended = rt.block_on(shutdown.shutdown(std::time::Duration::from_secs(2)));
            if let Err(late) = ended {
                eprintln!("[test harness] a dropped session still runs: {late}");
            }
        });
    });
}

impl Drop for Booted {
    fn drop(&mut self) {
        end_dropped_session(&self.shutdown);
    }
}

async fn boot(loro: bool) -> Booted {
    let dir = tempfile::tempdir().unwrap();
    let config = HolonConfig {
        db_path: Some(dir.path().join("order.db")),
        vault: VaultConfig {
            root: Some(dir.path().to_path_buf()),
        },
        crdt: CrdtPreferences {
            enabled: Some(loro),
            ..Default::default()
        },
        ..Default::default()
    };
    let device_store: Arc<dyn holon_secrets::KeychainStore> =
        Arc::new(holon_secrets::InMemoryKeychainStore::new());
    let (session, _backend, injector) = tokio::time::timeout(
        GUARD,
        holon_app::new_from_config_with_di(
            config,
            SessionConfig::new(
                holon_api::UiInfo::permissive(),
                Arc::new(holon_api::SystemClock),
            ),
            dir.path().to_path_buf(),
            HashSet::new(),
            Arc::new(holon_conditions::ConditionBus::new()),
            move |injector| {
                injector.override_provider::<holon_secrets::DeviceKeychain>(
                    fluxdi::Provider::root(move |_| {
                        Arc::new(holon_secrets::DeviceKeychain(device_store.clone()))
                    }),
                );
                use holon_frontend::reactive::RenderInterpreterInjectorExt;
                let slot = injector.resolve::<holon_frontend::reactive::BuilderServicesSlot>();
                injector.set_render_interpreter(holon_frontend::reactive::make_interpret_fn(
                    slot.0.clone(),
                ));
                Ok(())
            },
            |injector| injector.clone(),
        ),
    )
    .await
    .expect("boot hang guard")
    .expect("the session must boot");
    let engine = injector.resolve::<ReactiveEngine>();
    let slot = injector.resolve::<holon_frontend::reactive::BuilderServicesSlot>();
    assert!(
        slot.0
            .set(engine.clone() as Arc<dyn BuilderServices>)
            .is_ok()
    );
    Booted {
        _dir: dir,
        engine,
        session,
        shutdown: injector.resolve(),
    }
}

/// Children of each parent in store order, as `(id, sort_key)`.
type Forest = HashMap<String, Vec<(String, String)>>;

impl Booted {
    async fn execute(&self, entity: &str, op: &str, params: &[(&str, Value)]) {
        let params = params
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        tokio::time::timeout(
            GUARD,
            self.session
                .execute_operation(&EntityName::new(entity), op, params),
        )
        .await
        .expect("operation hang guard")
        .unwrap_or_else(|e| panic!("{entity}.{op}: {e:#}"));
    }

    async fn create(&self, id: &str, parent: &str) {
        self.create_with(id, parent, None).await;
    }

    async fn create_with(&self, id: &str, parent: &str, sort_key: Option<&str>) {
        let text = |s: &str| Value::String(s.to_string());
        let mut params = vec![
            ("id", text(id)),
            ("parent_id", text(parent)),
            ("content", text("line")),
        ];
        params.extend(sort_key.map(|key| ("sort_key", text(key))));
        self.execute("block", "create", &params).await;
    }

    async fn select(&self, sql: String) -> Vec<HashMap<String, Value>> {
        self.engine
            .query_engine()
            .expect("the session has a query engine")
            .execute_query(&sql, QueryLanguage::HolonSql, HashMap::new(), None)
            .await
            .expect("read the block relation")
    }

    /// The path of `page`, which its view gives some time after the create.
    async fn path(&self, page: &EntityUri) -> anyhow::Result<String> {
        let engine = self.engine.query_engine().expect("query engine");
        retry_until_ok(PATH_GUARD, Duration::from_millis(20), async || {
            engine.lookup_block_path(page).await
        })
        .await
    }

    async fn content(&self, id: &str) -> String {
        let rows = self
            .select(format!("SELECT content FROM block WHERE id = '{id}'"))
            .await;
        let [row] = rows.as_slice() else {
            panic!("{id} has {} rows", rows.len());
        };
        row["content"]
            .as_string()
            .expect("content is text")
            .to_string()
    }

    async fn stored(&self) -> Forest {
        let rows = self
            .select("SELECT id, parent_id, sort_key FROM block".to_string())
            .await;
        let mut forest = Forest::new();
        for row in rows {
            let column = |name: &str| {
                row.get(name)
                    .and_then(|v| v.as_string())
                    .unwrap_or_else(|| panic!("block row without {name}: {row:?}"))
                    .to_string()
            };
            forest
                .entry(column("parent_id"))
                .or_default()
                .push((column("id"), column("sort_key")));
        }
        for children in forest.values_mut() {
            children.sort_by(|a, b| a.1.cmp(&b.1));
        }
        forest
    }
}

fn children<'a>(forest: &'a Forest, parent: &str) -> &'a [(String, String)] {
    forest.get(parent).map_or(&[], Vec::as_slice)
}

/// The lines under `parent` in outline order.
fn outline(forest: &Forest, parent: &str, out: &mut Vec<String>) {
    for (id, _) in children(forest, parent) {
        out.push(id.clone());
        outline(forest, id, out);
    }
}

fn expected(forest: &Forest, source: Source, page: &str) -> Vec<String> {
    match source {
        Source::Descendants | Source::WithSortKey => {
            let mut out = Vec::new();
            outline(forest, page, &mut out);
            out
        }
        Source::FocusedChildren => children(forest, page)
            .iter()
            .map(|(id, _)| id.clone())
            .collect(),
    }
}

/// The lines of the tree top to bottom, without the page and the creation slot.
fn drawn(tree: &ReactiveViewModel, page: &str) -> Vec<String> {
    fn walk(node: &ReactiveViewModel, out: &mut Vec<String>) {
        if let Some(uri) = node.row_id() {
            let id = uri.to_string();
            if !out.contains(&id) {
                out.push(id);
            }
        }
        for child in &node.children {
            walk(child, out);
        }
        if let Some(view) = &node.collection {
            for item in view.children_snapshot() {
                walk(&item, out);
            }
        }
        if let Some(slot) = &node.slot {
            walk(&slot.content.get_cloned(), out);
        }
    }
    let mut out = Vec::new();
    walk(tree, &mut out);
    out.retain(|id| id != page && !RowOrigin::from_id(id).is_creation_placeholder());
    out
}

/// The lines `op` applies to, in outline order.
fn targets(forest: &Forest, page: &str, op: Op) -> Vec<String> {
    let mut lines = Vec::new();
    outline(forest, page, &mut lines);
    lines.retain(|id| {
        let (parent, siblings) = forest
            .iter()
            .find(|(_, siblings)| siblings.iter().any(|(s, _)| s == id))
            .expect("a line has a parent");
        let at = siblings.iter().position(|(s, _)| s == id).unwrap();
        match op {
            Op::MoveUp | Op::Indent => at > 0,
            Op::MoveDown => at + 1 < siblings.len(),
            Op::Outdent => parent != page,
            Op::Create
            | Op::SplitAtStart
            | Op::SplitInMiddle
            | Op::SplitAtEnd
            | Op::DeleteSubtree
            | Op::DeleteKeepChildren => true,
        }
    });
    lines
}

/// The order counts only once the tree has drawn a marker line created after
/// everything else, so a slow machine waits and a wrong order does not. A first
/// marker can share a change batch with the edit under test; the second cannot.
async fn judge(
    booted: &Booted,
    case: &Case,
    page: &str,
    live: &LiveBlock,
    after: &str,
) -> Result<(), TestCaseError> {
    let query = case.source.prql();
    let mut verdict = Ok(());
    for _ in 0..2 {
        let marker = fresh(uuid::Uuid::new_v4().as_u128());
        booted.create(&marker, page).await;
        let start = tokio::time::Instant::now();
        let (forest, mut want, mut got) = loop {
            let forest = booted.stored().await;
            let want = expected(&forest, case.source, page);
            let got = drawn(&live.tree, page);
            if want.contains(&marker)
                && got.iter().collect::<BTreeSet<_>>() == want.iter().collect::<BTreeSet<_>>()
            {
                break (forest, want, got);
            }
            if start.elapsed() > GUARD {
                return Err(TestCaseError::fail(format!(
                    "`{query}` after {after} draws other lines than the store holds\n \
                     drawn: {got:#?}\n store: {want:#?}"
                )));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        booted
            .execute("block", "delete", &[("id", Value::String(marker.clone()))])
            .await;
        // With Loro on, the relation follows the delete later; the next step
        // must not take the marker as its target.
        while booted
            .stored()
            .await
            .values()
            .flatten()
            .any(|(id, _)| *id == marker)
        {
            assert!(
                start.elapsed() <= GUARD,
                "the store still holds {marker} after its delete"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        want.retain(|id| *id != marker);
        got.retain(|id| *id != marker);
        if got == want {
            return Ok(());
        }
        let keys: Vec<_> = forest
            .values()
            .flatten()
            .filter(|(id, _)| want.contains(id))
            .collect();
        verdict = Err(TestCaseError::fail(format!(
            "`{query}` after {after} draws the lines of the store in another order\n \
             drawn: {got:#?}\n store: {want:#?}\n keys: {keys:#?}"
        )));
    }
    verdict
}

fn fresh(id: u128) -> String {
    format!("block:{}", uuid::Uuid::from_u128(id))
}

async fn run(booted: &Booted, case: &Case, tally: &Tally) -> Result<(), TestCaseError> {
    let page = fresh(uuid::Uuid::new_v4().as_u128());
    booted.create(&page, "block:root-layout").await;
    let mut nodes = vec![page.clone()];
    // The salt keeps one drawn id apart between two cases of the same session
    // and leaves its leading bits, which decide the order, alone.
    let salt = uuid::Uuid::new_v4().as_u128() >> 64;
    for (n, (id, parent)) in case.lines.iter().enumerate() {
        let parent = nodes[parent % nodes.len()].clone();
        let id = fresh((id >> 64 << 64) | (salt.wrapping_add(n as u128) & u64::MAX as u128));
        let key = case
            .store
            .nested_keys
            .then(|| "80".repeat(case.lines.len() - n));
        booted.create_with(&id, &parent, key.as_deref()).await;
        if let Some(key) = key {
            let stored = booted.stored().await;
            assert!(
                children(&stored, &parent).contains(&(id.clone(), key)),
                "the store must keep the key of {id}: {stored:#?}"
            );
        }
        nodes.push(id);
    }

    let uri = EntityUri::parse(&page).expect("page id");
    booted
        .execute(
            "navigation",
            "focus",
            &[
                ("region", Value::String("main".into())),
                ("block_id", Value::String(page.clone())),
            ],
        )
        .await;
    let path = booted.path(&uri).await.expect("the page has a path");
    let services: Arc<dyn BuilderServices> = booted.engine.clone();
    let (_key, live) = booted.engine.watch_query_live(
        case.source.prql().to_string(),
        QueryLanguage::HolonPrql,
        holon_api::render_dsl::parse_render_dsl(DAY_TREE).expect("the day tree parses"),
        Some(QueryContext::for_block_with_path(
            &uri,
            Some(uri.clone()),
            path,
        )),
        services,
    );
    judge(booted, case, &page, &live, "the first paint").await?;

    for (op, at) in &case.steps {
        let forest = booted.stored().await;
        let lines = targets(&forest, &page, *op);
        tally.count(*op, !lines.is_empty());
        if lines.is_empty() {
            continue;
        }
        let line = &lines[at % lines.len()];
        let target = ("id", Value::String(line.clone()));
        let split = |of_length: fn(usize) -> usize| {
            let target = target.clone();
            async move {
                let at = of_length(booted.content(line).await.chars().count());
                let position = ("position", Value::Integer(at as i64));
                booted
                    .execute("block", "split_block", &[target, position])
                    .await
            }
        };
        match op {
            Op::Create => {
                booted
                    .create(&fresh(uuid::Uuid::new_v4().as_u128()), line)
                    .await
            }
            Op::SplitAtStart => split(|_| 0).await,
            Op::SplitInMiddle => split(|length| length / 2).await,
            Op::SplitAtEnd => split(|length| length).await,
            Op::MoveUp => booted.execute("block", "move_up", &[target]).await,
            Op::MoveDown => booted.execute("block", "move_down", &[target]).await,
            Op::Indent => booted.execute("block", "indent", &[target]).await,
            Op::Outdent => booted.execute("block", "outdent", &[target]).await,
            Op::DeleteSubtree => booted.execute("block", "delete_subtree", &[target]).await,
            Op::DeleteKeepChildren => {
                booted
                    .execute("block", "delete_keep_children", &[target])
                    .await
            }
        }
        judge(booted, case, &page, &live, &format!("{op:?}")).await?;
    }
    Ok(())
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn check_fixed(source: Source, store: Store) {
    let runtime = runtime();
    let session = runtime.block_on(boot(store.loro));
    let tally = Tally::default();
    let cases = fixed_cases(source, store);
    let red: Vec<String> = cases
        .iter()
        .filter_map(|case| {
            let red = runtime.block_on(run(&session, case, &tally)).err()?;
            Some(format!("{case:?}\n{red}"))
        })
        .collect();
    println!("fixed steps (ran, without a target): {:?}", tally.0);
    assert!(
        red.is_empty(),
        "{} of {} fixed cases are red:\n{}",
        red.len(),
        cases.len(),
        red.join("\n\n")
    );
    let tally = tally.0.lock().unwrap();
    assert!(
        OPS.iter().all(|op| tally.get(op) == Some(&(2, 0))),
        "each operation runs at both levels: {tally:?}"
    );
}

fn check_drawn(source: Source, store: Store, part: usize) {
    let runtime = runtime();
    let session = runtime.block_on(boot(store.loro));
    let tally = Tally::default();
    let config = Config {
        cases: 11,
        max_shrink_iters: 40,
        failure_persistence: None,
        ..Config::default()
    };
    let result = part_runner(config, part).run(&case_strategy(source, store), |case| {
        runtime.block_on(run(&session, &case, &tally))
    });
    println!("drawn steps (ran, without a target): {:?}", tally.0);
    result.unwrap();
}

/// One test per store and kind of cases, so that each stays far below the time
/// limit of a test. A fault that needs more than 21 pages in one session is
/// not seen.
macro_rules! draws_siblings_in_store_order {
    ($($test:ident => $source:expr;)*) => {
        $(
            mod $test {
                use super::*;

                #[test]
                fn fixed() {
                    check_fixed($source, SQL);
                }

                #[test]
                fn fixed_with_loro() {
                    check_fixed($source, LORO);
                }

                #[test]
                fn fixed_with_nested_keys() {
                    check_fixed($source, NESTED_KEYS);
                }

                #[test]
                fn drawn() {
                    check_drawn($source, SQL, 0);
                }

                #[test]
                fn drawn_with_loro() {
                    check_drawn($source, LORO, 1);
                }

                #[test]
                fn drawn_with_nested_keys() {
                    check_drawn($source, NESTED_KEYS, 2);
                }
            }
        )*
    };
}

draws_siblings_in_store_order! {
    descendants_draws_siblings_in_store_order => Source::Descendants;
    focused_children_draws_siblings_in_store_order => Source::FocusedChildren;
    a_query_that_gives_sort_key_draws_siblings_in_store_order => Source::WithSortKey;
}

/// The one view that takes its order from the `ORDER BY` of its query.
const ORDERED_BY_QUERY: &str = "list, order of the query";

/// Each view that sorts, by `sort_key`: written as `col(..)`, as a descending
/// string, as the key of the roots alone, or left to the view's own choice.
const SORTING_VIEWS: [(&str, &str); 13] = [
    (
        ORDERED_BY_QUERY,
        r#"list(#{item_template: text(col("content"))})"#,
    ),
    (
        "list",
        r#"list(#{sortkey: col("sort_key"), item_template: text(col("content"))})"#,
    ),
    (
        "list, descending",
        r#"list(#{sortkey: "-sort_key", item_template: text(col("content"))})"#,
    ),
    (
        "table",
        r#"table(#{sortkey: col("sort_key"), item_template: text(col("content"))})"#,
    ),
    (
        "table with columns",
        r#"table(#{sortkey: col("sort_key"), columns: [#{header: "A", cell: col("content")}]})"#,
    ),
    (
        "columns",
        r#"columns(#{sortkey: col("sort_key"), item_template: text(col("content"))})"#,
    ),
    (
        "tree",
        r#"tree(#{parent_id: col("parent_id"), sortkey: col("sort_key"), item_template: text(col("content"))})"#,
    ),
    (
        "tree, descending",
        r#"tree(#{parent_id: col("parent_id"), sortkey: "-sort_key", item_template: text(col("content"))})"#,
    ),
    (
        "tree, own choice",
        r#"tree(#{parent_id: col("parent_id"), item_template: text(col("content"))})"#,
    ),
    (
        "tree, roots descending",
        r#"tree(#{parent_id: col("parent_id"), sortkey: col("content"), item_template: text(col("content")), rules: [#{when: eq("level", 0), override: #{sortkey: "-sort_key"}}]})"#,
    ),
    (
        "outline",
        r#"outline(#{parent_id: col("parent_id"), sortkey: col("sort_key"), item_template: text(col("content"))})"#,
    ),
    (
        "outline, own choice",
        r#"outline(#{parent_id: col("parent_id"), item_template: text(col("content"))})"#,
    ),
    (
        "board",
        r#"board(#{lane_field: "task_state", item_template: text(col("content"))})"#,
    ),
];

/// The messages of the error nodes drawn anywhere in `node`.
fn errors(node: &ReactiveViewModel, out: &mut Vec<String>) {
    if node.is_error() {
        out.push(node.prop_str("message").expect("an error has a message"));
    }
    for child in &node.children {
        errors(child, out);
    }
    if let Some(view) = &node.collection {
        for item in view.children_snapshot() {
            errors(&item, out);
        }
    }
    if let Some(slot) = &node.slot {
        errors(&slot.content.get_cloned(), out);
    }
}

/// The messages drawn anywhere in the snapshot `node`.
fn messages(node: &ViewModel, out: &mut Vec<String>) {
    if let ViewKind::Error { message } = &node.kind {
        out.push(message.clone());
    }
    for child in node.children() {
        messages(child, out);
    }
}

/// What a view shows.
#[derive(Debug)]
struct Shown {
    lines: Vec<String>,
    errors: Vec<String>,
    /// The messages of the snapshot, which a frontend draws top to bottom.
    notices: Vec<String>,
    /// The first thing in the view is a message.
    notice_first: bool,
}

impl Shown {
    fn of(tree: &ReactiveViewModel, page: &str) -> Self {
        let mut found = Vec::new();
        errors(tree, &mut found);
        let snapshot = tree.snapshot();
        let mut notices = Vec::new();
        messages(&snapshot, &mut notices);
        Self {
            lines: drawn(tree, page),
            errors: found,
            notices,
            notice_first: matches!(
                snapshot.children().first().map(|first| &first.kind),
                Some(ViewKind::Error { .. })
            ),
        }
    }
}

/// Takes each new tree of `live`, as the platform layer does.
fn catch_up(booted: &Booted, live: &mut LiveBlock) {
    use futures::FutureExt;
    use futures::StreamExt;
    let services: Arc<dyn BuilderServices> = booted.engine.clone();
    while let Some(Some(tree)) = live.structural_changes.next().now_or_never() {
        holon_frontend::reactive_view::start_reactive_views(
            &tree,
            &services,
            &services.runtime_handle(),
        );
        live.tree = tree;
    }
}

/// The view once it shows every line of `want` and, when it owes one, its
/// notice.
async fn shown_live(
    booted: &Booted,
    live: &mut LiveBlock,
    page: &str,
    want: &[String],
    owes_notice: bool,
) -> Shown {
    let start = tokio::time::Instant::now();
    let mut all_since = None;
    loop {
        catch_up(booted, live);
        let shown = Shown::of(&live.tree, page);
        let all = shown.lines.iter().collect::<BTreeSet<_>>() == want.iter().collect();
        if all {
            let since = *all_since.get_or_insert_with(tokio::time::Instant::now);
            if !owes_notice || !shown.notices.is_empty() || since.elapsed() > NOTICE_GUARD {
                return shown;
            }
        } else if start.elapsed() > GUARD {
            return shown;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Every sorting view over a page whose query leaves `sort_key` out, or gives
/// it: live from zero and from two lines with one more arriving, and as a
/// snapshot of the same rows. All members run, so nothing is drawn at random.
///
/// Gives the count of members and, for each wrong one, its name with what it
/// draws, and the details.
async fn views_over(booted: &Booted, with_sort_key: bool) -> (usize, Vec<(String, String)>) {
    let columns = if with_sort_key {
        "id, parent_id, content, sort_key"
    } else {
        "id, parent_id, content"
    };
    let mut members = 0;
    let mut wrong = Vec::new();
    for (view, dsl) in SORTING_VIEWS {
        let by_query = view == ORDERED_BY_QUERY;
        // This view names no sort column, so it misses none.
        if by_query && !with_sort_key {
            continue;
        }
        let expr = holon_api::render_dsl::parse_render_dsl(dsl).expect("the view parses");
        for before in [0usize, 2] {
            let salt = uuid::Uuid::new_v4().as_u128() >> 64;
            let page = fresh(salt);
            booted.create(&page, "block:root-layout").await;
            // The order of these ids is neither the order asked for nor its
            // reverse.
            let ids: Vec<String> = [0x8888, 0xffff, 0x1111][2 - before..]
                .iter()
                .map(|lead| fresh((lead << 112) | salt))
                .collect();
            for id in &ids[..before] {
                booted.create(id, &page).await;
            }
            let order_by = if by_query { " ORDER BY sort_key" } else { "" };
            let query = format!("SELECT {columns} FROM block WHERE parent_id = '{page}'{order_by}");
            let (_key, mut live) = booted.engine.watch_query_live(
                query.clone(),
                QueryLanguage::HolonSql,
                expr.clone(),
                None,
                booted.engine.clone(),
            );
            let mut seen = Vec::new();
            if before > 0 {
                let shown =
                    shown_live(booted, &mut live, &page, &ids[..before], !with_sort_key).await;
                seen.push(("live, first paint", before, shown));
            }
            booted.create(&ids[before], &page).await;
            let shown = shown_live(booted, &mut live, &page, &ids, !with_sort_key).await;
            seen.push(("live, a line arrives", before + 1, shown));

            // A snapshot has no query, so none it could take its order from.
            if !by_query {
                let mut rows = booted.select(query.clone()).await;
                rows.sort_by_key(|row| row["id"].as_string().map(str::to_string));
                let ctx = RenderContext {
                    data_rows: rows.into_iter().map(Arc::new).collect::<Vec<_>>().into(),
                    ..Default::default()
                };
                let tree = booted.engine.interpret(&expr, &ctx);
                seen.push(("snapshot", before + 1, Shown::of(&tree, &page)));
            }

            for (path, count, shown) in seen {
                members += 1;
                let mut order = ids[..count].to_vec();
                if !with_sort_key {
                    order.sort();
                } else if view.ends_with("descending") {
                    order.reverse();
                }
                // A snapshot holds rows only, so its notice cannot name a
                // query.
                let told = match shown.notices.as_slice() {
                    [] => with_sort_key,
                    [notice] => {
                        !with_sort_key
                            && shown.notice_first
                            && notice.contains("sort_key")
                            && (path == "snapshot" || notice.contains(&query))
                    }
                    _ => false,
                };
                let right = told && shown.lines == order;
                if !right {
                    let draws = match (told, shown.lines.len() == count) {
                        (false, _) if shown.notices.is_empty() => "no notice",
                        (false, _) => "another notice",
                        (true, false) => "other lines",
                        (true, true) => "another order",
                    };
                    let member = format!("{view} ({path}, {count} lines): {draws}");
                    let details = format!(
                        "{member}\n   asked: {order:?}\n   drawn: {:?}\n   notices: {:?}",
                        shown.lines, shown.notices
                    );
                    wrong.push((member, details));
                }
            }
        }
    }
    (members, wrong)
}

fn check_views(with_sort_key: bool, claim: &str) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let booted = runtime.block_on(boot(false));
    let (members, wrong) = runtime.block_on(views_over(&booted, with_sort_key));
    let (names, details): (Vec<_>, Vec<_>) = wrong.into_iter().unzip();
    assert!(
        names.is_empty(),
        "{claim}; {} of {members} do not: {}\n{}",
        names.len(),
        names.join("; "),
        details.join("\n")
    );
}

#[test]
fn a_view_without_its_sort_column_draws_its_lines_below_a_notice() {
    check_views(
        false,
        "a view over a query without `sort_key` draws its lines by id, below one notice with the \
         column and the query",
    );
}

#[test]
fn a_view_with_its_sort_column_draws_the_lines_in_order() {
    check_views(true, "a view over a query with `sort_key` draws its order");
}

/// The view once nothing that the engine emitted is still on its way to it.
async fn settled(booted: &Booted, live: &mut LiveBlock, page: &str) -> Shown {
    let watermark = booted.engine.ui_watermark();
    let start = tokio::time::Instant::now();
    loop {
        catch_up(booted, live);
        let emitted = watermark.emitted().expect("emitted seq");
        let quiet = watermark.operations_in_flight() == 0
            && watermark.sample().expect("shown seq") >= emitted
            && watermark.owed().is_empty();
        if quiet {
            return Shown::of(&live.tree, page);
        }
        assert!(
            start.elapsed() < GUARD,
            "the view does not settle: {:?}",
            watermark.owed()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn collections(node: &ReactiveViewModel, visit: &mut impl FnMut(&ReactiveView)) {
    for child in &node.children {
        collections(child, visit);
    }
    if let Some(view) = &node.collection {
        visit(view);
    }
    if let Some(slot) = &node.slot {
        collections(&slot.content.get_cloned(), visit);
    }
}

#[derive(Clone, Copy, Debug)]
enum PanelStep {
    AddLine(u128),
    DeleteLine(usize),
    /// The query of the panel is edited: it gives `sort_key`, or leaves it out.
    Query(bool),
    Space(u16),
    Focus(usize),
}

/// A panel of the user: a block with a query and one of [`SORTING_VIEWS`].
#[derive(Clone, Debug)]
struct Panel {
    view: usize,
    gives_sort_key: bool,
    steps: Vec<PanelStep>,
}

fn panel_strategy() -> impl Strategy<Value = Panel> {
    let step = prop_oneof![
        3 => any::<u128>().prop_map(PanelStep::AddLine),
        1 => any::<usize>().prop_map(PanelStep::DeleteLine),
        1 => any::<bool>().prop_map(PanelStep::Query),
        1 => (200u16..2000).prop_map(PanelStep::Space),
        1 => any::<usize>().prop_map(PanelStep::Focus),
    ];
    (
        1..SORTING_VIEWS.len(),
        any::<bool>(),
        prop::collection::vec(step, 1..8),
    )
        .prop_map(|(view, gives_sort_key, steps)| Panel {
            view,
            gives_sort_key,
            steps,
        })
}

/// Each view through each step while it owes the notice, and through the ways
/// the notice goes: the column comes, the last line goes.
fn fixed_panels() -> Vec<Panel> {
    use PanelStep::*;
    let line = |lead: u128| AddLine(lead << 112);
    (1..SORTING_VIEWS.len())
        .map(|view| Panel {
            view,
            gives_sort_key: false,
            steps: vec![
                line(0x8888),
                line(0xffff),
                line(0x1111),
                Space(400),
                Focus(1),
                Query(true),
                Query(false),
                DeleteLine(0),
                DeleteLine(0),
                DeleteLine(0),
            ],
        })
        .collect()
}

async fn run_panel(booted: &Booted, case: &Panel) -> Result<(), TestCaseError> {
    let (view, dsl) = SORTING_VIEWS[case.view];
    let salt = uuid::Uuid::new_v4().as_u128() >> 64;
    let own = |lead: u128| fresh((lead >> 64 << 64) | salt);
    let [page, panel, query, render] = [(); 4].map(|()| fresh(uuid::Uuid::new_v4().as_u128()));
    let text = |s: &str| Value::String(s.to_string());
    let sql = |gives: bool| {
        let sort_key = if gives { ", sort_key" } else { "" };
        format!("SELECT id, parent_id, content{sort_key} FROM block WHERE parent_id = '{page}'")
    };
    booted.create(&page, "block:root-layout").await;
    booted.create(&panel, "block:root-layout").await;
    for (id, language, content) in [
        (&query, "holon_sql", sql(case.gives_sort_key).as_str()),
        (&render, "render", dsl),
    ] {
        booted
            .execute(
                "block",
                "create",
                &[
                    ("id", text(id)),
                    ("parent_id", text(&panel)),
                    ("content", text(content)),
                    ("content_type", text("source")),
                    ("source_language", text(language)),
                ],
            )
            .await;
    }
    let uri = EntityUri::parse(&panel).expect("panel id");
    let mut live = booted.engine.watch_live(&uri, booted.engine.clone());
    let mut gives = case.gives_sort_key;
    // In the order of the store: a new line goes to the end.
    let mut lines: Vec<String> = Vec::new();
    for step in std::iter::once(None).chain(case.steps.iter().map(Some)) {
        match step {
            None => {}
            Some(PanelStep::AddLine(lead)) => {
                let line = own(*lead);
                if !lines.contains(&line) {
                    booted.create(&line, &page).await;
                    lines.push(line);
                }
            }
            Some(PanelStep::DeleteLine(at)) if !lines.is_empty() => {
                let line = lines.remove(at % lines.len());
                booted
                    .execute("block", "delete", &[("id", text(&line))])
                    .await;
            }
            Some(PanelStep::Query(give)) => {
                gives = *give;
                booted
                    .execute(
                        "block",
                        "set_field",
                        &[
                            ("id", text(&query)),
                            ("field", text("content")),
                            ("value", text(&sql(gives))),
                        ],
                    )
                    .await;
            }
            Some(PanelStep::Space(width)) => collections(&live.tree, &mut |view| {
                view.set_space(Some(AvailableSpace {
                    width_px: f32::from(*width),
                    height_px: 600.0,
                    width_physical_px: f32::from(*width),
                    height_physical_px: 600.0,
                    scale_factor: 1.0,
                }))
            }),
            Some(PanelStep::Focus(at)) if !lines.is_empty() => {
                let line = EntityUri::parse(&lines[at % lines.len()]).expect("line id");
                BuilderServices::set_focus(&*booted.engine, Some(line));
            }
            Some(PanelStep::DeleteLine(_) | PanelStep::Focus(_)) => continue,
        }
        let shown = settled(booted, &mut live, &page).await;
        let mut order = lines.clone();
        if !gives {
            order.sort();
        } else if view.ends_with("descending") {
            order.reverse();
        }
        let owes = !gives && !lines.is_empty();
        let told = match shown.notices.as_slice() {
            [] => !owes,
            [notice] => owes && notice.contains("sort_key") && notice.contains(&panel),
            _ => false,
        };
        prop_assert!(
            told && shown.lines == order,
            "{view} after {step:?}, the query gives sort_key: {gives}, panel {panel}\n asked: \
             {order:#?}\n drawn: {:#?}\n notices: {:?}",
            shown.lines,
            shown.notices
        );
    }
    Ok(())
}

/// The notice of a panel names the panel, comes with the first line and goes
/// with the last or with an edit of the query; space and focus leave it.
#[test]
fn the_notice_of_a_panel_follows_its_query_and_its_lines() {
    check_cases(fixed_panels(), panel_strategy(), 12, |booted, case| {
        Box::pin(run_panel(booted, case))
    });
}

/// `fixed`, then `cases` drawn ones, through one booted session.
fn check_cases<C: std::fmt::Debug>(
    fixed: Vec<C>,
    drawn: impl Strategy<Value = C>,
    cases: u32,
    run: impl for<'a> Fn(
        &'a Booted,
        &'a C,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), TestCaseError>> + 'a>,
    >,
) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let booted = runtime.block_on(boot(false));
    for case in &fixed {
        runtime
            .block_on(run(&booted, case))
            .unwrap_or_else(|e| panic!("fixed case {case:?}: {e}"));
    }
    TestRunner::new(Config {
        cases,
        failure_persistence: None,
        ..Config::default()
    })
    .run(&drawn, |case| runtime.block_on(run(&booted, &case)))
    .unwrap();
}

/// The text of each warning of this process.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

impl Warnings {
    /// One subscriber for the binary: the drivers warn on other threads.
    fn capture() -> &'static Self {
        use tracing_subscriber::layer::SubscriberExt;
        static CAPTURE: std::sync::OnceLock<Warnings> = std::sync::OnceLock::new();
        CAPTURE.get_or_init(|| {
            let warnings = Warnings::default();
            let subscriber = tracing_subscriber::registry().with(warnings.clone());
            tracing::subscriber::set_global_default(subscriber).expect("the only subscriber");
            warnings
        })
    }

    fn about(&self, needle: &str) -> Vec<String> {
        let all = self.0.lock().unwrap();
        all.iter().filter(|w| w.contains(needle)).cloned().collect()
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Fields(String);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0 += &format!("{field}={value:?} ");
            }
        }
        if *event.metadata().level() == tracing::Level::WARN {
            let mut fields = Fields(String::new());
            event.record(&mut fields);
            self.0.lock().unwrap().push(fields.0);
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum GapStep {
    Set(usize, Option<i64>),
    /// A line without a value arrives.
    NewLine(u128),
}

/// A view that sorts by a column which some of its lines do not have.
#[derive(Clone, Debug)]
struct Gaps {
    tree: bool,
    descending: bool,
    /// `source_name`, which the type declares, or the property `weight`.
    declared: bool,
    gives_sort_key: bool,
    lines: Vec<(u128, Option<i64>)>,
    steps: Vec<GapStep>,
}

fn gaps_strategy() -> impl Strategy<Value = Gaps> {
    let value = || prop::option::of(0i64..4);
    let step = prop_oneof![
        3 => (any::<usize>(), value()).prop_map(|(at, value)| GapStep::Set(at, value)),
        1 => any::<u128>().prop_map(GapStep::NewLine),
    ];
    (
        any::<[bool; 4]>(),
        prop::collection::vec((any::<u128>(), value()), 1..5),
        prop::collection::vec(step, 0..5),
    )
        .prop_map(
            |([tree, descending, declared, gives_sort_key], lines, steps)| Gaps {
                tree,
                descending,
                declared,
                gives_sort_key,
                lines,
                steps,
            },
        )
}

/// No line has the value, then one, then all, until the last one loses it; in
/// both directions, with the column declared and not.
fn fixed_gaps() -> Vec<Gaps> {
    use GapStep::*;
    let mut out = Vec::new();
    for descending in [false, true] {
        for declared in [false, true] {
            for gives_sort_key in [false, true] {
                out.push(Gaps {
                    tree: gives_sort_key,
                    descending,
                    declared,
                    gives_sort_key,
                    lines: [0x8888u128, 0xffff, 0x1111]
                        .map(|lead| (lead << 112, None))
                        .to_vec(),
                    steps: vec![
                        NewLine(0x4444 << 112),
                        Set(0, Some(2)),
                        Set(1, Some(1)),
                        Set(2, Some(2)),
                        Set(3, Some(0)),
                        Set(0, None),
                        Set(1, None),
                        Set(2, None),
                        Set(3, None),
                    ],
                });
            }
        }
    }
    let lost = |declared| Gaps {
        tree: false,
        descending: false,
        declared,
        gives_sort_key: false,
        lines: vec![(0, Some(1))],
        steps: vec![Set(0, None)],
    };
    out.extend([lost(false), lost(true)]);
    // The first line of the first batch has no value, a later one has.
    out.push(Gaps {
        tree: false,
        descending: false,
        declared: false,
        gives_sort_key: true,
        lines: vec![
            (0x1111 << 112, None),
            (0x8888 << 112, Some(1)),
            (0xffff << 112, None),
        ],
        steps: vec![],
    });
    out
}

async fn run_gaps(booted: &Booted, case: &Gaps) -> Result<(), TestCaseError> {
    let warnings = Warnings::capture();
    let salt = uuid::Uuid::new_v4().as_u128() >> 64;
    let page = fresh(uuid::Uuid::new_v4().as_u128());
    booted.create(&page, "block:root-layout").await;
    let (column, given) = match case.declared {
        true => ("source_name", "source_name"),
        false => ("weight", "properties"),
    };
    let set = |id: String, value: Option<i64>| async move {
        let value = match value {
            None => Value::Null,
            Some(n) if case.declared => Value::String(n.to_string()),
            Some(n) => Value::Integer(n),
        };
        let id = Value::String(id);
        let field = Value::String(column.to_string());
        booted
            .execute(
                "block",
                "set_field",
                &[("id", id), ("field", field), ("value", value)],
            )
            .await;
    };
    let own = |lead: u128, n: usize| {
        fresh((lead >> 64 << 64) | (salt.wrapping_add(n as u128) & u64::MAX as u128))
    };
    let mut lines: Vec<(String, Option<i64>)> = Vec::new();
    for (n, (lead, value)) in case.lines.iter().enumerate() {
        let id = own(*lead, n);
        booted.create(&id, &page).await;
        if value.is_some() {
            set(id.clone(), *value).await;
        }
        lines.push((id, *value));
    }
    let sort_key = if case.gives_sort_key {
        ", sort_key"
    } else {
        ""
    };
    let query = format!(
        "SELECT id, parent_id, content, {given}{sort_key} FROM block WHERE parent_id = '{page}'"
    );
    let sign = if case.descending { "-" } else { "" };
    let (widget, parent) = match case.tree {
        true => ("tree", r#"parent_id: col("parent_id"), "#),
        false => ("list", ""),
    };
    let dsl = format!(
        r#"{widget}(#{{{parent}sortkey: "{sign}{column}", item_template: text(col("content"))}})"#
    );
    let (_key, mut live) = booted.engine.watch_query_live(
        query,
        QueryLanguage::HolonSql,
        holon_api::render_dsl::parse_render_dsl(&dsl).expect("the view parses"),
        None,
        booted.engine.clone(),
    );
    let mut in_no_line = false;
    for step in std::iter::once(None).chain(case.steps.iter().map(Some)) {
        match step {
            None => {}
            Some(GapStep::Set(at, value)) => {
                let line = at % lines.len();
                lines[line].1 = *value;
                set(lines[line].0.clone(), *value).await;
            }
            Some(GapStep::NewLine(lead)) => {
                let id = own(*lead, lines.len());
                booted.create(&id, &page).await;
                lines.push((id, None));
            }
        }
        // A property that lost its value stays in the store as a null.
        let having = booted
            .select(format!(
                "SELECT id FROM block WHERE parent_id = '{page}' \
                 AND properties LIKE '%\"{column}\"%'"
            ))
            .await;
        in_no_line |= having.is_empty();
        let shown = settled(booted, &mut live, &page).await;
        let mut with: Vec<_> = lines.iter().filter(|line| line.1.is_some()).collect();
        with.sort_by(|a, b| {
            let by_value = a.1.cmp(&b.1);
            let by_value = match case.descending {
                true => by_value.reverse(),
                false => by_value,
            };
            by_value.then(a.0.cmp(&b.0))
        });
        let mut without: Vec<_> = lines.iter().filter(|line| line.1.is_none()).collect();
        if !case.gives_sort_key {
            without.sort();
        }
        let order: Vec<&String> = with
            .into_iter()
            .chain(without)
            .map(|line| &line.0)
            .collect();
        let logged = warnings.about(&page);
        let logged: Vec<_> = logged
            .iter()
            .filter(|w| w.contains("sorts by a column"))
            .collect();
        let asked = usize::from(in_no_line && !case.declared);
        prop_assert!(
            shown.lines.iter().eq(order.iter().copied())
                && shown.notices.is_empty()
                && logged.len() == asked
                && logged.iter().all(|w| w.contains(column)),
            "after {step:?}: {lines:#?}\n asked: {order:#?}\n drawn: {:#?}\n notices: {:?}\n \
             asked for {asked} warnings, logged: {logged:?}",
            shown.lines,
            shown.notices
        );
    }
    Ok(())
}

/// A property that is not set, and a null in a column the query gives, are no
/// mistake of the query: such lines stand last in both directions, with no
/// notice. A column that no line has and no type declares is logged once.
#[test]
fn a_line_without_a_value_stands_last_without_a_notice() {
    Warnings::capture();
    check_cases(fixed_gaps(), gaps_strategy(), 24, |booted, case| {
        Box::pin(run_gaps(booted, case))
    });
}

/// Pages in the order of their pins, and how many are pinned before the
/// sidebar opens.
#[derive(Clone, Debug)]
struct Pins {
    pages: Vec<u128>,
    before: usize,
}

/// The shipped right sidebar draws the newest pin first, each page above its
/// lines in store order. Pins of earlier cases stay in the sidebar and do not
/// count.
async fn run_pins(booted: &Booted, pins: &Pins) -> Result<(), TestCaseError> {
    let salt = uuid::Uuid::new_v4().as_u128() >> 64;
    let mut pages = Vec::new();
    for (n, id) in pins.pages.iter().enumerate() {
        let own = |lead: u128, n: usize| {
            fresh((lead >> 64 << 64) | (salt.wrapping_add(n as u128) & u64::MAX as u128))
        };
        let page = own(*id, 3 * n);
        booted.create(&page, "block:root-layout").await;
        let lines = [own(u128::MAX, 3 * n + 1), own(0, 3 * n + 2)];
        for line in &lines {
            booted.create(line, &page).await;
        }
        pages.push((page, lines));
    }
    let pin = |page: String| async move {
        booted
            .execute(
                "navigation",
                "focus_pin",
                &[
                    ("region", Value::String("right_sidebar".into())),
                    ("block_id", Value::String(page)),
                ],
            )
            .await
    };
    for (page, _) in &pages[..pins.before] {
        pin(page.clone()).await;
    }
    let sidebar = EntityUri::parse("block:default-right-sidebar").expect("sidebar id");
    let mut live = booted.engine.watch_live(&sidebar, booted.engine.clone());
    for count in pins.before..=pages.len() {
        if count > pins.before {
            pin(pages[count - 1].0.clone()).await;
        }
        let want: Vec<String> = pages[..count]
            .iter()
            .rev()
            .flat_map(|(page, lines)| std::iter::once(page).chain(lines).cloned())
            .collect();
        let start = tokio::time::Instant::now();
        let shown = loop {
            catch_up(booted, &mut live);
            let mut shown = Shown::of(&live.tree, "");
            shown.lines.retain(|id| want.contains(id));
            if shown.lines.len() == want.len() || start.elapsed() > GUARD {
                break shown;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let oldest_first: Vec<String> = pages[..count]
            .iter()
            .flat_map(|(page, lines)| std::iter::once(page).chain(lines).cloned())
            .collect();
        let draws = if shown.errors.is_empty() && shown.lines == oldest_first {
            "the oldest pin first"
        } else {
            "something else"
        };
        prop_assert!(
            shown.errors.is_empty() && shown.lines == want,
            "{count} pins, {} of them before the sidebar opened: {draws}\n asked: \
             {want:#?}\n drawn: {:#?}\n errors: {:?}",
            pins.before,
            shown.lines,
            shown.errors
        );
    }
    Ok(())
}

#[test]
fn the_right_sidebar_draws_the_newest_pin_first() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let booted = runtime.block_on(boot(false));
    let ids = [0x8888, 0xffff, 0x1111].map(|lead: u128| lead << 112);
    let red: Vec<String> = [0, 1, 3]
        .into_iter()
        .filter_map(|before| {
            let pins = Pins {
                pages: ids.to_vec(),
                before,
            };
            runtime
                .block_on(run_pins(&booted, &pins))
                .err()
                .map(|e| e.to_string())
        })
        .collect();
    let names: Vec<&str> = red.iter().filter_map(|e| e.lines().next()).collect();
    assert!(
        red.is_empty(),
        "the right sidebar must draw the newest pin first; {} of 3 fixed cases do not: {}\n{}",
        red.len(),
        names.join("; "),
        red.join("\n")
    );

    let strategy = prop::collection::vec(any::<u128>(), 1..6).prop_flat_map(|pages| {
        (0..=pages.len()).prop_map(move |before| Pins {
            pages: pages.clone(),
            before,
        })
    });
    TestRunner::new(Config {
        cases: 16,
        max_shrink_iters: 40,
        failure_persistence: None,
        ..Config::default()
    })
    .run(&strategy, |pins| runtime.block_on(run_pins(&booted, &pins)))
    .unwrap();
}

/// A template of `assets/default` and the query whose rows it draws.
struct Binding {
    place: String,
    query: String,
    language: QueryLanguage,
    template: RenderExpr,
}

/// The `live_query(..)` calls inside `expr`.
fn live_queries(place: &str, expr: &RenderExpr, out: &mut Vec<Binding>) {
    if let RenderExpr::FunctionCall { name, args } = expr {
        if name == "live_query" {
            let arg = |wanted: &str| {
                args.iter()
                    .find(|a| a.name.as_deref() == Some(wanted))
                    .map(|a| &a.value)
            };
            for (key, language) in [
                ("prql", QueryLanguage::HolonPrql),
                ("sql", QueryLanguage::HolonSql),
                ("gql", QueryLanguage::HolonGql),
            ] {
                if let Some(RenderExpr::Literal {
                    value: Value::String(query),
                }) = arg(key)
                {
                    out.push(Binding {
                        place: format!("{place}, live_query"),
                        query: query.clone(),
                        language,
                        template: arg("item_template").expect("an item template").clone(),
                    });
                }
            }
        }
    }
    for child in expr.children() {
        live_queries(place, child, out);
    }
}

/// The columns `expr` reads from its own rows, sort keys included.
fn columns_read(expr: &RenderExpr, out: &mut BTreeSet<String>) {
    let mut sort_key = |name: &str, value: &RenderExpr| {
        if let (
            "sortkey" | "sort_key",
            RenderExpr::Literal {
                value: Value::String(spec),
            },
        ) = (name, value)
        {
            out.insert(
                holon_api::render_eval::SortKey::parse(spec)
                    .expect("a column")
                    .column,
            );
        }
    };
    match expr {
        RenderExpr::FunctionCall { name, .. } if name == "live_query" => return,
        RenderExpr::FunctionCall { args, .. } => {
            for arg in args {
                sort_key(arg.name.as_deref().unwrap_or_default(), &arg.value);
            }
        }
        RenderExpr::Object { fields } => {
            for (name, value) in fields {
                sort_key(name, value);
            }
        }
        RenderExpr::ColumnRef { name } => {
            out.insert(name.clone());
        }
        _ => {}
    }
    for child in expr.children() {
        columns_read(child, out);
    }
}

async fn shipped_bindings(booted: &Booted) -> Vec<Binding> {
    let parse = |place: &str, dsl: &str| {
        holon_api::render_dsl::parse_render_dsl(dsl).unwrap_or_else(|e| panic!("{place}: {e:#}"))
    };
    let mut out = Vec::new();

    let sources = booted
        .select(
            "SELECT id, parent_id, content, source_language FROM block \
             WHERE content_type = 'source'"
                .to_string(),
        )
        .await;
    let text = |row: &HashMap<String, Value>, column: &str| {
        row[column].as_string().expect("a text column").to_string()
    };
    for render in sources
        .iter()
        .filter(|row| text(row, "source_language") == "render")
    {
        let place = text(render, "id");
        let template = parse(&place, &text(render, "content"));
        live_queries(&place, &template, &mut out);
        for query in sources
            .iter()
            .filter(|row| row["parent_id"] == render["parent_id"])
        {
            let language = match text(query, "source_language").as_str() {
                "holon_sql" => QueryLanguage::HolonSql,
                "holon_prql" => QueryLanguage::HolonPrql,
                "holon_gql" => QueryLanguage::HolonGql,
                _ => continue,
            };
            out.push(Binding {
                place: place.clone(),
                query: text(query, "content"),
                language,
                template: template.clone(),
            });
        }
    }

    for (profile, yaml) in [
        (
            "block",
            include_str!("../../../assets/default/types/block_profile.yaml"),
        ),
        (
            "collection",
            include_str!("../../../assets/default/types/collection_profile.yaml"),
        ),
    ] {
        let yaml: serde_yaml::Value = serde_yaml::from_str(yaml).expect("the profile parses");
        for variant in yaml["variants"].as_sequence().expect("variants") {
            let place = format!("{profile}: {}", variant["name"].as_str().expect("a name"));
            let template = parse(&place, variant["render"].as_str().expect("a render"));
            live_queries(&place, &template, &mut out);
            if profile == "collection" {
                out.push(Binding {
                    place,
                    query: "from children".to_string(),
                    language: QueryLanguage::HolonPrql,
                    template,
                });
            }
        }
    }
    out
}

/// The columns of the rows that `binding` hands to its template.
async fn columns_given(
    booted: &Booted,
    binding: &Binding,
    context: &QueryContext,
) -> BTreeSet<String> {
    use futures::StreamExt;
    let mut stream = booted
        .engine
        .query_engine()
        .expect("query engine")
        .watch_query(
            &binding.query,
            binding.language,
            HashMap::new(),
            Some(context.clone()),
            holon_api::render_requirements::RenderRequirements::none(),
        )
        .await
        .unwrap_or_else(|e| panic!("{}: {e:#}", binding.place));
    let batch = tokio::time::timeout(GUARD, stream.next())
        .await
        .expect("first batch hang guard")
        .expect("a watch starts with a batch");
    let first = batch.inner.items.iter().find_map(|change| match change {
        holon_api::Change::Created { data, .. } => Some(data.keys().cloned().collect()),
        _ => None,
    });
    if let Some(columns) = first {
        return columns;
    }
    // No row here: the outer join gives one row of the query's columns.
    assert_eq!(
        binding.language,
        QueryLanguage::HolonSql,
        "{}",
        binding.place
    );
    let rows = booted
        .select(format!(
            "SELECT q.* FROM (SELECT 1 AS one) o LEFT JOIN ({}) q ON 1 = 1",
            binding.query
        ))
        .await;
    rows[0].keys().cloned().collect()
}

#[test]
fn a_shipped_query_gives_every_column_its_template_reads() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let booted = runtime.block_on(boot(false));
    let missing = runtime.block_on(async {
        let page = fresh(uuid::Uuid::new_v4().as_u128());
        booted.create(&page, "block:root-layout").await;
        booted
            .create(&fresh(uuid::Uuid::new_v4().as_u128()), &page)
            .await;
        for region in ["main", "right_sidebar"] {
            booted
                .execute(
                    "navigation",
                    "focus",
                    &[
                        ("region", Value::String(region.into())),
                        ("block_id", Value::String(page.clone())),
                    ],
                )
                .await;
        }
        let uri = EntityUri::parse(&page).expect("page id");
        let path = booted.path(&uri).await.expect("the page has a path");
        let context = QueryContext::for_block_with_path(&uri, Some(uri.clone()), path);

        let mut missing = Vec::new();
        for binding in shipped_bindings(&booted).await {
            let mut read = BTreeSet::new();
            columns_read(&binding.template, &mut read);
            if read.is_empty() {
                continue;
            }
            let given = columns_given(&booted, &binding, &context).await;
            let gap: Vec<_> = read.difference(&given).collect();
            println!("{}: reads {read:?}, lacks {gap:?}", binding.place);
            if !gap.is_empty() {
                missing.push(format!(
                    "{}: `{}` lacks {gap:?}",
                    binding.place, binding.query
                ));
            }
        }
        missing
    });
    assert!(
        missing.is_empty(),
        "a shipped template reads columns that its query does not give:\n{}",
        missing.join("\n")
    );
}
