//! A tree over the rows of a shipped stdlib query draws siblings in the order
//! the store holds: the real compiled query, the real streaming tree driver,
//! and the real block operations of one booted session. The oracle reads
//! `parent_id` and `sort_key` of the `block` relation directly.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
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
/// Only a wrong order waits this long.
const ORDER_DEADLINE: Duration = Duration::from_secs(20);

/// The feed's day tree (`embedded_page_expanded` in block_profile.yaml) with
/// its item reduced to a text leaf.
const DAY_TREE: &str = r#"tree(#{parent_id: col("parent_id"), sortkey: col("sort_key"), creation_slot: true, virtual_parent: true, item_template: text(col("content"))})"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Descendants,
    FocusedChildren,
}

impl Source {
    fn prql(self) -> &'static str {
        match self {
            Source::Descendants => "from descendants",
            Source::FocusedChildren => "from focused_children",
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Create,
    Split,
    MoveUp,
    MoveDown,
    Indent,
    Outdent,
    Delete,
}

const OPS: [Op; 7] = [
    Op::Create,
    Op::Split,
    Op::MoveUp,
    Op::MoveDown,
    Op::Indent,
    Op::Outdent,
    Op::Delete,
];

#[derive(Clone, Debug)]
struct Case {
    source: Source,
    /// Id and parent of each line; the parent is taken modulo the page plus
    /// the lines before this one.
    lines: Vec<(u128, usize)>,
    /// The target is taken modulo the lines the operation applies to.
    steps: Vec<(Op, usize)>,
}

fn case_strategy() -> impl Strategy<Value = Case> {
    (
        prop::sample::select(vec![Source::Descendants, Source::FocusedChildren]),
        prop::collection::vec((any::<u128>(), 0usize..64), 1..9),
        prop::collection::vec((prop::sample::select(OPS.to_vec()), 0usize..64), 0..6),
    )
        .prop_map(|(source, lines, steps)| Case {
            source,
            lines,
            steps,
        })
}

/// Two lines whose ids run against their store order, unedited and under each
/// operation, for each source.
fn fixed_cases() -> Vec<Case> {
    let lines = vec![(0xffff << 112, 0), (0x1111 << 112, 0)];
    let steps = std::iter::once(vec![]).chain(OPS.map(|op| vec![(op, 1)]));
    steps
        .flat_map(|steps| {
            [Source::Descendants, Source::FocusedChildren].map(|source| Case {
                source,
                lines: lines.clone(),
                steps: steps.clone(),
            })
        })
        .collect()
}

struct Booted {
    _dir: tempfile::TempDir,
    engine: Arc<ReactiveEngine>,
    session: Arc<holon_frontend::FrontendSession>,
}

async fn boot() -> Booted {
    let dir = tempfile::tempdir().unwrap();
    let config = HolonConfig {
        db_path: Some(dir.path().join("order.db")),
        vault: VaultConfig {
            root: Some(dir.path().to_path_buf()),
        },
        crdt: CrdtPreferences {
            enabled: Some(false),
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

    async fn stored(&self) -> Forest {
        let rows = self
            .engine
            .query_engine()
            .expect("the session has a query engine")
            .execute_query(
                "SELECT id, parent_id, sort_key FROM block",
                QueryLanguage::HolonSql,
                HashMap::new(),
                None,
            )
            .await
            .expect("read the block relation");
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
        Source::Descendants => {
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
            Op::Create | Op::Split | Op::Delete => true,
        }
    });
    lines
}

async fn judge(
    booted: &Booted,
    case: &Case,
    page: &str,
    live: &LiveBlock,
    after: &str,
) -> Result<(), TestCaseError> {
    let forest = booted.stored().await;
    let want = expected(&forest, case.source, page);
    let want_set: BTreeSet<&String> = want.iter().collect();
    let start = tokio::time::Instant::now();
    loop {
        let got = drawn(&live.tree, page);
        if got == want {
            return Ok(());
        }
        let same_lines = got.iter().collect::<BTreeSet<_>>() == want_set;
        if start.elapsed() > if same_lines { ORDER_DEADLINE } else { GUARD } {
            let what = if same_lines {
                "draws the lines of the store in another order"
            } else {
                "draws other lines than the store holds"
            };
            let keys: Vec<_> = forest
                .values()
                .flatten()
                .filter(|(id, _)| want.contains(id))
                .collect();
            return Err(TestCaseError::fail(format!(
                "`{}` after {after} {what}\n drawn: {got:#?}\n store: {want:#?}\n keys: {keys:#?}",
                case.source.prql(),
            )));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn run(booted: &Booted, case: &Case) -> Result<(), TestCaseError> {
    let fresh = |id: u128| format!("block:{}", uuid::Uuid::from_u128(id));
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
        if lines.is_empty() {
            continue;
        }
        let target = Value::String(lines[at % lines.len()].clone());
        match op {
            Op::Create => {
                let parent = lines[at % lines.len()].clone();
                booted
                    .create(&fresh(uuid::Uuid::new_v4().as_u128()), &parent)
                    .await
            }
            Op::Split => {
                booted
                    .execute(
                        "block",
                        "split_block",
                        &[("id", target), ("position", Value::Integer(4))],
                    )
                    .await
            }
            Op::MoveUp => booted.execute("block", "move_up", &[("id", target)]).await,
            Op::MoveDown => {
                booted
                    .execute("block", "move_down", &[("id", target)])
                    .await
            }
            Op::Indent => booted.execute("block", "indent", &[("id", target)]).await,
            Op::Outdent => booted.execute("block", "outdent", &[("id", target)]).await,
            Op::Delete => booted.execute("block", "delete", &[("id", target)]).await,
        }
        judge(booted, case, &page, &live, &format!("{op:?}")).await?;
    }
    Ok(())
}

#[test]
fn a_stdlib_query_draws_siblings_in_store_order() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let booted = runtime.block_on(boot());
    // Every fixed case reports, so one source cannot hide the other.
    let red: Vec<String> = fixed_cases()
        .iter()
        .filter_map(|case| {
            let verdict = runtime.block_on(run(&booted, case));
            verdict.err().map(|e| format!("{case:?}\n{e}"))
        })
        .collect();
    assert!(
        red.is_empty(),
        "{} fixed cases are red:\n{}",
        red.len(),
        red.join("\n\n")
    );
    let mut runner = TestRunner::new(Config {
        cases: 16,
        max_shrink_iters: 40,
        failure_persistence: None,
        ..Config::default()
    });
    runner
        .run(&case_strategy(), |case| {
            runtime.block_on(run(&booted, &case))
        })
        .unwrap();
}
