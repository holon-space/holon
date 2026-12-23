//! A tree over the rows of a shipped stdlib query draws siblings in the order
//! the store holds: the real compiled query, the real streaming tree driver,
//! and the real block operations of one booted session. The oracle reads
//! `parent_id` and `sort_key` of the `block` relation directly.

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
use holon_frontend::LiveBlock;
use holon_frontend::QueryContext;
use holon_frontend::ReactiveViewModel;
use holon_frontend::RowOrigin;
use holon_frontend::config::CrdtPreferences;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveEngine;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;

const GUARD: Duration = Duration::from_secs(120);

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
    loro: bool,
    /// Id and parent of each line; the parent is taken modulo the page plus
    /// the lines before this one.
    lines: Vec<(u128, usize)>,
    /// The target is taken modulo the lines the operation applies to.
    steps: Vec<(Op, usize)>,
}

fn case_strategy(source: Source) -> impl Strategy<Value = Case> {
    (
        any::<bool>(),
        prop::collection::vec((any::<u128>(), 0usize..64), 1..9),
        prop::collection::vec((prop::sample::select(OPS.to_vec()), 0usize..64), 0..6),
    )
        .prop_map(move |(loro, lines, steps)| Case {
            source,
            loro,
            lines,
            steps,
        })
}

/// Two lines and two children of the second, each pair with ids against its
/// store order: unedited and under each operation at both levels, with Loro off
/// and on.
fn fixed_cases(source: Source) -> Vec<Case> {
    let lines = vec![
        (0xffff << 112, 0),
        (0x1111 << 112, 0),
        (0xeeee << 112, 2),
        (0x2222 << 112, 2),
    ];
    let steps: Vec<_> = std::iter::once(vec![])
        .chain(
            OPS.into_iter()
                .flat_map(|op| [vec![(op, 0)], vec![(op, 1)]]),
        )
        .collect();
    [false, true]
        .into_iter()
        .flat_map(|loro| {
            steps.iter().map({
                let lines = lines.clone();
                move |steps| Case {
                    source,
                    loro,
                    lines: lines.clone(),
                    steps: steps.clone(),
                }
            })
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
        let text = |s: &str| Value::String(s.to_string());
        self.execute(
            "block",
            "create",
            &[
                ("id", text(id)),
                ("parent_id", text(parent)),
                ("content", text("line")),
            ],
        )
        .await;
    }

    async fn select(&self, sql: String) -> Vec<HashMap<String, Value>> {
        self.engine
            .query_engine()
            .expect("the session has a query engine")
            .execute_query(&sql, QueryLanguage::HolonSql, HashMap::new(), None)
            .await
            .expect("read the block relation")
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
        booted.create(&id, &parent).await;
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
    let query_engine = booted.engine.query_engine().expect("query engine");
    let path = query_engine
        .lookup_block_path(&uri)
        .await
        .expect("the page has a path");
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

fn check(source: Source) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let sessions = [false, true].map(|loro| runtime.block_on(boot(loro)));
    let run = |case: &Case, tally: &Tally| {
        runtime.block_on(run(&sessions[usize::from(case.loro)], case, tally))
    };

    let fixed = Tally::default();
    let cases = fixed_cases(source);
    let red: Vec<String> = cases
        .iter()
        .filter_map(|case| run(case, &fixed).err().map(|e| format!("{case:?}\n{e}")))
        .collect();
    println!("fixed steps (ran, without a target): {:?}", fixed.0);
    assert!(
        red.is_empty(),
        "{} of {} fixed cases are red:\n{}",
        red.len(),
        cases.len(),
        red.join("\n\n")
    );
    assert!(
        fixed.0.lock().unwrap().values().all(|(_, none)| *none == 0),
        "a fixed step has no target: {:?}",
        fixed.0
    );

    let drawn = Tally::default();
    let result = TestRunner::new(Config {
        cases: 32,
        max_shrink_iters: 40,
        failure_persistence: None,
        ..Config::default()
    })
    .run(&case_strategy(source), |case| run(&case, &drawn));
    println!("drawn steps (ran, without a target): {:?}", drawn.0);
    result.unwrap();
}

#[test]
fn descendants_draws_siblings_in_store_order() {
    check(Source::Descendants);
}

#[test]
fn focused_children_draws_siblings_in_store_order() {
    check(Source::FocusedChildren);
}

#[test]
fn a_query_that_gives_sort_key_draws_siblings_in_store_order() {
    check(Source::WithSortKey);
}
