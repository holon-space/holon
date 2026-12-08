//! A chord on a focused row runs the op the ROW binds, whatever chrome the
//! collection draws around it.
//!
//! `arb_routed_page` draws pages of rows wrapped in 0..3 op-less same-entity
//! nodes built by the production constructors (`tree_item` + `with_entity`,
//! the streaming `MutableTree` wrapper, a `live_block` of the row) plus
//! hand-built template wrappers, and checks every routing entry point:
//! - P1 chrome invariance: the wrapped page resolves what the bare page does;
//! - P2 dispatch: a chord the row binds dispatches that op on the row, and so
//!   does a primary click (`find_click_intent_oneshot`);
//! - P3 agreement: all entry points resolve the same action;
//! - P4 navigation: Up/Down focus targets do not change with the chrome.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;

use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::Occurrence;
use holon_api::Value;
use holon_api::render_types::OperationDescriptor;
use holon_api::render_types::OperationWiring;
use holon_api::render_types::Trigger;
use holon_frontend::focus_path::InputRouter;
use holon_frontend::focus_path::bubble_input_oneshot;
use holon_frontend::focus_path::build_focus_path;
use holon_frontend::focus_path::build_focus_path_cross_block;
use holon_frontend::focus_path::build_focus_path_with_resolver;
use holon_frontend::focus_path::find_click_intent_oneshot;
use holon_frontend::input::InputAction;
use holon_frontend::input::Key;
use holon_frontend::input::KeyChord;
use holon_frontend::input::WidgetInput;
use holon_frontend::mutable_tree::MutableTree;
use holon_frontend::navigation::Boundary;
use holon_frontend::navigation::CursorHint;
use holon_frontend::navigation::NavDirection;
use holon_frontend::reactive_view_model::ItemFlow;
use holon_frontend::reactive_view_model::ReactiveViewModel;
use proptest::prelude::*;
use proptest::strategy::ValueTree;

// ── Model ──────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ChordOp {
    MoveUp,
    MoveDown,
    Indent,
    Outdent,
    CycleTaskState,
}

const ALL_OPS: [ChordOp; 5] = [
    ChordOp::MoveUp,
    ChordOp::MoveDown,
    ChordOp::Indent,
    ChordOp::Outdent,
    ChordOp::CycleTaskState,
];

impl ChordOp {
    fn name(self) -> &'static str {
        match self {
            ChordOp::MoveUp => "move_up",
            ChordOp::MoveDown => "move_down",
            ChordOp::Indent => "indent",
            ChordOp::Outdent => "outdent",
            ChordOp::CycleTaskState => "cycle_task_state",
        }
    }

    fn keys(self) -> &'static [Key] {
        match self {
            ChordOp::MoveUp => &[Key::Alt, Key::Up],
            ChordOp::MoveDown => &[Key::Alt, Key::Down],
            ChordOp::Indent => &[Key::Tab],
            ChordOp::Outdent => &[Key::Shift, Key::Tab],
            ChordOp::CycleTaskState => &[Key::Cmd, Key::Enter],
        }
    }
}

/// An op-less node that resolves to the row it wraps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Chrome {
    /// `ReactiveViewModel::tree_item` + `with_entity`: the static tree path
    /// (`flat_tree_items`).
    TreeItem,
    /// A `live_block` of the row, its content reached through each entry
    /// point's own child source.
    LiveBlock,
    /// Hand-built template wrapper: `selectable(render_entity())` shape.
    Selectable,
    /// Hand-built template wrapper: `row(render_entity())` shape.
    RowLayout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Collection {
    List,
    Table,
    /// `tree` whose items are `tree_item(..).with_entity(..)`.
    TreeStatic,
    /// `tree` whose items `MutableTree` wraps (production pages).
    TreeStreaming,
}

#[derive(Clone, Debug)]
struct RowSpec {
    ops: Vec<ChordOp>,
    /// Innermost first.
    chrome: Vec<Chrome>,
    inner_toggle: bool,
    inner_drag: bool,
}

#[derive(Clone, Debug)]
struct PageSpec {
    rows: Vec<RowSpec>,
    collection: Collection,
    behind_live_block: bool,
}

impl PageSpec {
    fn bare(&self) -> PageSpec {
        PageSpec {
            rows: self
                .rows
                .iter()
                .map(|r| RowSpec {
                    chrome: vec![],
                    ..r.clone()
                })
                .collect(),
            collection: match self.collection {
                Collection::TreeStreaming => Collection::TreeStatic,
                c => c,
            },
            behind_live_block: self.behind_live_block,
        }
    }

    fn is_bare(&self) -> bool {
        self.rows.iter().all(|r| r.chrome.is_empty())
            && !matches!(
                self.collection,
                Collection::TreeStatic | Collection::TreeStreaming
            )
    }
}

fn row_uri(i: usize) -> EntityUri {
    EntityUri::block(&format!("r{i}"))
}

fn page_uri() -> EntityUri {
    EntityUri::block("page")
}

// ── Building the view-model tree ───────────────────────────────────────

fn row_data(i: usize) -> Arc<HashMap<String, Value>> {
    Arc::new(HashMap::from([(
        "id".to_string(),
        Value::String(row_uri(i).to_string()),
    )]))
}

fn wiring(name: &str, chord: Option<&[Key]>) -> OperationWiring {
    wiring_on(
        name,
        chord.map(|keys| Trigger::KeyChord {
            chord: KeyChord::new(keys),
        }),
    )
}

/// The primary-click op every row root binds.
const CLICK_OP: &str = "open_row";

fn wiring_on(name: &str, trigger: Option<Trigger>) -> OperationWiring {
    OperationWiring {
        modified_param: "id".into(),
        descriptor: OperationDescriptor {
            entity_name: EntityName::new("block"),
            entity_short_name: "block".into(),
            name: name.into(),
            display_name: name.into(),
            required_params: vec![],
            optional_params: vec![],
            affected_fields: vec![],
            id_column: "id".to_string(),
            description: String::new(),
            target_scope: holon_api::TargetScope::Block,
            boundary_behavior: holon_api::BoundaryBehavior::Unclassified,
            menu_exposure: holon_api::MenuExposure::NotListed {
                surface: holon_api::NonMenuSurface::Test,
            },
            trigger,
            bound_params: Default::default(),
            marking_delta: holon_api::marking::MarkingDelta::Undeclared,
            guard: holon_api::pattern::OpGuard::None,
            arcs: holon_api::arcs::TransitionArcs::Undeclared,
        },
    }
}

fn op_wirings(ops: &[ChordOp]) -> Vec<OperationWiring> {
    ops.iter()
        .map(|op| wiring(op.name(), Some(op.keys())))
        .collect()
}

/// The row's own render: the op-owning root (`render_entity` unions the
/// entity's ops onto it) with same-entity inner nodes.
fn render_root(i: usize, row: &RowSpec) -> ReactiveViewModel {
    let mut children = vec![ReactiveViewModel::text(format!("row {i}")).with_entity(row_data(i))];
    if row.inner_toggle {
        let mut toggle =
            ReactiveViewModel::from_widget("state_toggle", HashMap::new()).with_entity(row_data(i));
        toggle.operations = op_wirings(&row.ops);
        children.push(toggle);
    }
    if row.inner_drag {
        let mut drag =
            ReactiveViewModel::from_widget("draggable", HashMap::new()).with_entity(row_data(i));
        drag.operations = vec![wiring("move_block", None)];
        children.push(drag);
    }
    let mut root = ReactiveViewModel::layout("row", children).with_entity(row_data(i));
    root.operations = op_wirings(&row.ops);
    root.operations.push(wiring_on(
        CLICK_OP,
        Some(Trigger::Click {
            modifiers: holon_api::ClickModifiers::none(),
        }),
    ));
    root
}

/// `live_block` contents by block id, shared by every entry point: the plain
/// walker reads the filled slot, the cross-block walker the map, the
/// resolver walker the resolver.
type Contents = HashMap<EntityUri, Arc<ReactiveViewModel>>;

fn live_block_of(
    id: EntityUri,
    content: ReactiveViewModel,
    contents: &mut Contents,
) -> ReactiveViewModel {
    let content = Arc::new(content);
    let lb = ReactiveViewModel::live_block(id.clone());
    lb.slot
        .as_ref()
        .expect("live_block has a slot")
        .content
        .set(content.clone());
    contents.insert(id, content);
    lb
}

fn wrap(
    i: usize,
    inner: ReactiveViewModel,
    chrome: Chrome,
    contents: &mut Contents,
) -> ReactiveViewModel {
    match chrome {
        Chrome::TreeItem => ReactiveViewModel::tree_item(inner, 0, false).with_entity(row_data(i)),
        Chrome::LiveBlock => live_block_of(row_uri(i), inner, contents),
        Chrome::Selectable => ReactiveViewModel::from_widget("selectable", HashMap::new())
            .with_entity(row_data(i))
            .with_children(vec![inner]),
        Chrome::RowLayout => ReactiveViewModel::layout("row", vec![inner]).with_entity(row_data(i)),
    }
}

fn build_page(spec: &PageSpec) -> (Arc<ReactiveViewModel>, Contents) {
    let mut contents = Contents::new();
    let rows: Vec<ReactiveViewModel> = spec
        .rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            row.chrome.iter().fold(render_root(i, row), |inner, c| {
                wrap(i, inner, *c, &mut contents)
            })
        })
        .collect();
    let static_collection = |widget: &str, items: Vec<ReactiveViewModel>| {
        ReactiveViewModel::static_collection(
            widget,
            items,
            0.0,
            ItemFlow::Stacked,
            Default::default(),
        )
    };
    let collection = match spec.collection {
        Collection::List => static_collection("list", rows),
        Collection::Table => static_collection("table", rows),
        Collection::TreeStatic => static_collection(
            "tree",
            rows.into_iter()
                .enumerate()
                .map(|(i, r)| wrap(i, r, Chrome::TreeItem, &mut contents))
                .collect(),
        ),
        Collection::TreeStreaming => {
            let node = static_collection("tree", vec![]);
            let items = node
                .collection
                .as_ref()
                .expect("tree is a collection")
                .items
                .clone();
            let mut tree = MutableTree::new(items);
            for (i, r) in rows.into_iter().enumerate() {
                tree.insert(
                    (row_uri(i), Occurrence::Canonical),
                    None,
                    format!("{i:04}"),
                    Arc::new(r),
                    HashMap::new(),
                );
            }
            node
        }
    };
    let page = if spec.behind_live_block {
        live_block_of(page_uri(), collection, &mut contents)
    } else {
        collection
    };
    (
        Arc::new(ReactiveViewModel::layout("column", vec![page])),
        contents,
    )
}

// ── Entry points ───────────────────────────────────────────────────────

/// `InputAction` projected to a comparable value.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Resolved {
    Nothing,
    Handled,
    Op {
        entity_name: String,
        op: String,
        entity_id: EntityUri,
    },
    Focus {
        block_id: EntityUri,
        placement: String,
    },
}

fn project(action: Option<InputAction>) -> Resolved {
    match action {
        None => Resolved::Nothing,
        Some(InputAction::Handled) => Resolved::Handled,
        Some(InputAction::ExecuteOperation {
            entity_name,
            operation,
            entity_id,
        }) => Resolved::Op {
            entity_name,
            op: operation.name,
            entity_id,
        },
        Some(InputAction::Focus {
            block_id,
            placement,
        }) => Resolved::Focus {
            block_id,
            placement: format!("{placement:?}"),
        },
    }
}

const ENTRY_POINTS: [&str; 6] = [
    "build_focus_path",
    "build_focus_path_cross_block",
    "build_focus_path_with_resolver",
    "InputRouter",
    "InputRouter+resolver",
    "bubble_input_oneshot",
];

/// The click lookup has no input to bubble, so it is no `ENTRY_POINTS` member.
const CLICK_ENTRY: &str = "find_click_intent_oneshot";

/// One routed page: the tree, its `live_block` contents, and one long-lived
/// router per router entry point (so the navigation cache is exercised).
struct Routed {
    root: Arc<ReactiveViewModel>,
    contents: Arc<Contents>,
    router: InputRouter,
    router_resolver: InputRouter,
}

impl Routed {
    fn new(spec: &PageSpec) -> Self {
        let (root, contents) = build_page(spec);
        let contents = Arc::new(contents);
        let router = InputRouter::new();
        router.set_root(root.clone());
        let router_resolver = InputRouter::new();
        router_resolver.set_root(root.clone());
        let c = contents.clone();
        router_resolver.set_block_resolver(Arc::new(move |id: &EntityUri| c.get(id).cloned()));
        Routed {
            root,
            contents,
            router,
            router_resolver,
        }
    }

    fn resolve(&self, entry: &str, id: &EntityUri, input: &WidgetInput) -> Resolved {
        let resolver = |b: &EntityUri| self.contents.get(b).cloned();
        project(match entry {
            "build_focus_path" => build_focus_path(&self.root, id)
                .unwrap_or_else(|| panic!("{entry}: no focus path to {id}"))
                .bubble_input(id, input),
            "build_focus_path_cross_block" => {
                build_focus_path_cross_block(&self.root, &self.contents, id)
                    .unwrap_or_else(|| panic!("{entry}: no focus path to {id}"))
                    .bubble_input(id, input)
            }
            "build_focus_path_with_resolver" => {
                build_focus_path_with_resolver(&self.root, id, &resolver)
                    .unwrap_or_else(|| panic!("{entry}: no focus path to {id}"))
                    .bubble_input(id, input)
            }
            "InputRouter" => self.router.bubble_input(id, input),
            "InputRouter+resolver" => self.router_resolver.bubble_input(id, input),
            "bubble_input_oneshot" => bubble_input_oneshot(&self.root, id, input),
            other => unreachable!("unknown entry point {other}"),
        })
    }
}

fn navigate(direction: NavDirection) -> WidgetInput {
    WidgetInput::Navigate {
        direction,
        hint: CursorHint {
            column: 0,
            boundary: match direction {
                NavDirection::Up => Boundary::Top,
                _ => Boundary::Bottom,
            },
        },
    }
}

// ── Properties ─────────────────────────────────────────────────────────

/// Every (row, input, entry point) of `spec` resolved on the page.
fn resolve_all(spec: &PageSpec) -> BTreeMap<(usize, String, &'static str), Resolved> {
    let routed = Routed::new(spec);
    let mut out = BTreeMap::new();
    for i in 0..spec.rows.len() {
        let id = row_uri(i);
        let mut inputs: Vec<(String, WidgetInput)> = ALL_OPS
            .iter()
            .map(|op| (op.name().to_string(), WidgetInput::chord(op.keys())))
            .collect();
        inputs.push(("nav_up".into(), navigate(NavDirection::Up)));
        inputs.push(("nav_down".into(), navigate(NavDirection::Down)));
        for (label, input) in &inputs {
            for entry in ENTRY_POINTS {
                out.insert((i, label.clone(), entry), routed.resolve(entry, &id, input));
            }
        }
        let click =
            find_click_intent_oneshot(&routed.root, &id).map_or(Resolved::Nothing, |intent| {
                Resolved::Op {
                    entity_name: intent.entity_name.to_string(),
                    op: intent.op_name,
                    entity_id: id.clone(),
                }
            });
        out.insert((i, "click".into(), CLICK_ENTRY), click);
    }
    out
}

fn expected(spec: &PageSpec, i: usize, label: &str) -> Resolved {
    let n = spec.rows.len();
    match label {
        "nav_up" if i > 0 => Resolved::Focus {
            block_id: row_uri(i - 1),
            placement: String::new(),
        },
        "nav_down" if i + 1 < n => Resolved::Focus {
            block_id: row_uri(i + 1),
            placement: String::new(),
        },
        "nav_up" | "nav_down" => Resolved::Nothing,
        "click" => Resolved::Op {
            entity_name: "block".into(),
            op: CLICK_OP.into(),
            entity_id: row_uri(i),
        },
        op => match spec.rows[i].ops.iter().find(|o| o.name() == op) {
            Some(o) => Resolved::Op {
                entity_name: "block".into(),
                op: o.name().into(),
                entity_id: row_uri(i),
            },
            None => Resolved::Nothing,
        },
    }
}

fn same_target(a: &Resolved, b: &Resolved) -> bool {
    match (a, b) {
        (Resolved::Focus { block_id: x, .. }, Resolved::Focus { block_id: y, .. }) => x == y,
        _ => a == b,
    }
}

fn check_page(spec: &PageSpec) -> Result<(), TestCaseError> {
    let wrapped = resolve_all(spec);
    let bare = resolve_all(&spec.bare());
    for ((i, label, entry), got) in &wrapped {
        let bare_got = &bare[&(*i, label.clone(), *entry)];
        let want = expected(spec, *i, label);
        if label.starts_with("nav_") {
            prop_assert!(
                same_target(got, bare_got) && same_target(got, &want),
                "P4 row {i} {label} via {entry}: wrapped {got:?}, bare {bare_got:?}, model {want:?}"
            );
        } else {
            prop_assert_eq!(
                got,
                bare_got,
                "P1 row {} chord {} via {}: wrapped page differs from the bare page",
                i,
                label,
                entry
            );
            prop_assert_eq!(got, &want, "P2 row {} chord {} via {}", i, label, entry);
        }
        if *entry == CLICK_ENTRY {
            continue;
        }
        let first = &wrapped[&(*i, label.clone(), ENTRY_POINTS[0])];
        prop_assert_eq!(
            got,
            first,
            "P3 row {} {} via {} vs {}",
            i,
            label,
            entry,
            ENTRY_POINTS[0]
        );
    }
    Ok(())
}

// ── Generator ──────────────────────────────────────────────────────────

fn arb_chrome() -> impl Strategy<Value = Chrome> {
    prop_oneof![
        3 => Just(Chrome::TreeItem),
        2 => Just(Chrome::LiveBlock),
        1 => Just(Chrome::Selectable),
        1 => Just(Chrome::RowLayout),
    ]
}

fn arb_row() -> impl Strategy<Value = RowSpec> {
    (
        proptest::sample::subsequence(ALL_OPS.to_vec(), 0..=ALL_OPS.len()),
        proptest::collection::vec(arb_chrome(), 0..=3),
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(|(ops, mut chrome, inner_toggle, inner_drag)| {
            // A block cannot embed itself: one `live_block` of the row at most.
            let mut seen_live_block = false;
            chrome.retain(|c| {
                *c != Chrome::LiveBlock || !std::mem::replace(&mut seen_live_block, true)
            });
            RowSpec {
                ops,
                chrome,
                inner_toggle,
                inner_drag,
            }
        })
}

fn arb_routed_page() -> impl Strategy<Value = PageSpec> {
    (
        proptest::collection::vec(arb_row(), 1..=5),
        prop_oneof![
            Just(Collection::List),
            Just(Collection::Table),
            Just(Collection::TreeStatic),
            Just(Collection::TreeStreaming),
        ],
        any::<bool>(),
    )
        .prop_map(|(rows, collection, behind_live_block)| PageSpec {
            rows,
            collection,
            behind_live_block,
        })
}

fn count_arms(spec: &PageSpec, arms: &mut BTreeMap<String, usize>) {
    let mut bump = |k: String| *arms.entry(k).or_default() += 1;
    bump(format!("collection {:?}", spec.collection));
    if spec.behind_live_block {
        bump("page behind live_block".into());
    }
    for r in &spec.rows {
        for c in &r.chrome {
            bump(format!("chrome {c:?}"));
        }
        if r.inner_toggle {
            bump("inner state_toggle".into());
        }
        if r.inner_drag {
            bump("inner draggable".into());
        }
    }
}

// ── Static examples ────────────────────────────────────────────────────

fn row(ops: &[ChordOp], chrome: &[Chrome]) -> RowSpec {
    RowSpec {
        ops: ops.to_vec(),
        chrome: chrome.to_vec(),
        inner_toggle: true,
        inner_drag: true,
    }
}

/// Fixed pages, run through the same properties before the random cases.
fn static_examples() -> Vec<(&'static str, PageSpec)> {
    vec![
        (
            "hand-authored-diag shape: tree > tree_item(ops=[]) > render root(move_up Alt+Up)",
            PageSpec {
                rows: vec![
                    row(&[ChordOp::MoveUp, ChordOp::MoveDown], &[]),
                    row(&[ChordOp::MoveUp, ChordOp::MoveDown], &[]),
                ],
                collection: Collection::TreeStreaming,
                behind_live_block: true,
            },
        ),
        (
            "static tree_item path",
            PageSpec {
                rows: vec![row(&[ChordOp::MoveUp], &[]), row(&[ChordOp::MoveDown], &[])],
                collection: Collection::TreeStatic,
                behind_live_block: false,
            },
        ),
        (
            "live_block-wrapped row",
            PageSpec {
                rows: vec![
                    row(
                        &[ChordOp::MoveUp, ChordOp::CycleTaskState],
                        &[Chrome::LiveBlock],
                    ),
                    row(&[ChordOp::MoveDown], &[]),
                ],
                collection: Collection::List,
                behind_live_block: false,
            },
        ),
        (
            "P4 shrink (lane-1743.test.20261208T032709Z): live_block rows in a streaming tree",
            PageSpec {
                rows: (0..2)
                    .map(|_| RowSpec {
                        ops: vec![],
                        chrome: vec![Chrome::LiveBlock],
                        inner_toggle: false,
                        inner_drag: false,
                    })
                    .collect(),
                collection: Collection::TreeStreaming,
                behind_live_block: false,
            },
        ),
    ]
}

#[test]
fn chord_follows_the_row_through_chrome_static_examples() {
    // Every example runs, so one red names all failing examples.
    let failures: Vec<String> = static_examples()
        .into_iter()
        .filter_map(|(name, spec)| {
            assert!(
                !spec.is_bare(),
                "{name}: a static example must carry chrome"
            );
            check_page(&spec)
                .err()
                .map(|e| format!("static example `{name}`: {e}"))
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    #[test]
    fn chord_follows_the_row_through_chrome(spec in arb_routed_page()) {
        check_page(&spec)?;
    }
}

#[test]
fn chord_follows_the_row_through_chrome_arm_counts() {
    let mut runner = proptest::test_runner::TestRunner::deterministic();
    let mut arms = BTreeMap::new();
    for _ in 0..256 {
        let spec = arb_routed_page()
            .new_tree(&mut runner)
            .expect("generator draws")
            .current();
        count_arms(&spec, &mut arms);
    }
    println!("[arm counts] pages=256 {arms:?}");
    for arm in [
        "collection List",
        "collection Table",
        "collection TreeStatic",
        "collection TreeStreaming",
        "page behind live_block",
        "chrome TreeItem",
        "chrome LiveBlock",
        "chrome Selectable",
        "chrome RowLayout",
        "inner state_toggle",
        "inner draggable",
    ] {
        assert!(
            arms.get(arm).copied().unwrap_or(0) > 0,
            "arm `{arm}` never drawn: {arms:?}"
        );
    }
}

/// Two different ops on one chord at one depth of the row's subtree: a chord
/// must not have two meanings on one row, so routing fails loud and names
/// the entity, the chord, both ops and both widgets.
#[test]
fn two_ops_on_one_chord_at_one_depth_panic_with_names() {
    let id = row_uri(0);
    let mut toggle =
        ReactiveViewModel::from_widget("state_toggle", HashMap::new()).with_entity(row_data(0));
    toggle.operations = vec![wiring("move_up", Some(ChordOp::MoveUp.keys()))];
    let mut selectable =
        ReactiveViewModel::from_widget("selectable", HashMap::new()).with_entity(row_data(0));
    selectable.operations = vec![wiring("indent", Some(ChordOp::MoveUp.keys()))];
    let root = ReactiveViewModel::layout("row", vec![toggle, selectable]).with_entity(row_data(0));
    let tree = Arc::new(ReactiveViewModel::static_collection(
        "tree",
        vec![ReactiveViewModel::tree_item(root, 0, false).with_entity(row_data(0))],
        0.0,
        ItemFlow::Stacked,
        Default::default(),
    ));
    let routed = Routed {
        root: tree,
        contents: Arc::new(Contents::new()),
        router: InputRouter::new(),
        router_resolver: InputRouter::new(),
    };
    routed.router.set_root(routed.root.clone());
    routed.router_resolver.set_root(routed.root.clone());
    routed
        .router_resolver
        .set_block_resolver(Arc::new(|_: &EntityUri| None));
    let input = WidgetInput::chord(ChordOp::MoveUp.keys());
    for entry in ENTRY_POINTS {
        let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            routed.resolve(entry, &id, &input)
        }))
        .expect_err(&format!(
            "{entry}: two ops on one chord at one depth must panic"
        ));
        let msg = err
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| err.downcast_ref::<&str>().map(|s| s.to_string()))
            .expect("panic message is a string");
        for needle in [
            id.to_string().as_str(),
            "Alt",
            "Up",
            "move_up",
            "indent",
            "state_toggle",
            "selectable",
        ] {
            assert!(
                msg.contains(needle),
                "{entry}: panic message lacks `{needle}`: {msg}"
            );
        }
    }
}

/// A block whose content embeds a `live_block` of itself: the view model
/// keeps it (only the frontends refuse to mount it), so every walker that
/// resolves `live_block` content fails loud with the embed path instead of
/// walking the cycle forever.
#[test]
fn a_block_that_embeds_itself_panics_with_its_embed_path() {
    let id = row_uri(0);
    let mut content =
        ReactiveViewModel::layout("row", vec![ReactiveViewModel::live_block(id.clone())])
            .with_entity(row_data(0));
    content.operations = op_wirings(&[ChordOp::MoveUp]);
    let mut contents = Contents::new();
    contents.insert(id.clone(), Arc::new(content));
    let other = row_uri(1);
    let tree = Arc::new(ReactiveViewModel::static_collection(
        "tree",
        vec![
            ReactiveViewModel::live_block(id.clone()),
            ReactiveViewModel::text("row 1").with_entity(row_data(1)),
        ],
        0.0,
        ItemFlow::Stacked,
        Default::default(),
    ));
    let contents = Arc::new(contents);
    let routed = Routed {
        root: tree.clone(),
        contents: contents.clone(),
        router: InputRouter::new(),
        router_resolver: InputRouter::new(),
    };
    routed.router_resolver.set_root(tree);
    routed
        .router_resolver
        .set_block_resolver(Arc::new(move |b: &EntityUri| contents.get(b).cloned()));
    let input = WidgetInput::chord(ChordOp::MoveUp.keys());
    // `id` is found at the cycle's entry (the chord walk below it loops);
    // `other` sits past the cycle (the search for it loops).
    for (entry, target) in [
        "build_focus_path_cross_block",
        "build_focus_path_with_resolver",
        "InputRouter+resolver",
    ]
    .into_iter()
    .flat_map(|e| [(e, &id), (e, &other)])
    {
        let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            routed.resolve(entry, target, &input)
        }))
        .expect_err(&format!(
            "{entry} to {target}: a self-embedding block must panic"
        ));
        let msg = err
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| err.downcast_ref::<&str>().map(|s| s.to_string()))
            .expect("panic message is a string");
        assert!(
            msg.contains(&format!("live_block {id} embeds itself")) && msg.contains("embed path"),
            "{entry} to {target}: panic does not name the self-embedding block and its path: {msg}"
        );
    }
}
