//! **Increment F step 7 — the live-instance MCP gate** (advice feature; ADR
//! 0021/0022, docs/Proposals/advice-feature-implementation-plan.md).
//!
//! The plan's step 7 is the ONE part of the advice loop that is deliberately
//! NOT a keystone red-green iteration: "the final proof is an end-to-end run
//! via the `holon` MCP on a running instance — lesson surfaces under its task,
//! dismissal removes it and persists, deletion leaves no dangling row." It is
//! the integration check the headless keystone (`advice_step4_red.rs`) cannot
//! cover, because that test asserts on the in-process render snapshot, not on
//! the MCP surface a real frontend exposes.
//!
//! This gate makes that run self-contained and CI-green: it boots the SAME
//! composed `full_headless` session the keystone drives (a real Turso
//! `BackendEngine` with the advice-rule reconciler installed + a real
//! `ReactiveEngine` carrying the advice weave sidecar), seeds the exact advice
//! scenario the step-6 proof uses, then attaches the embedded `holon` MCP
//! server (`holon_mcp::di::start_embedded_mcp_server_with_debug` — the same
//! server every frontend launches) over that session and drives EVERY
//! assertion OVER THE MCP WIRE:
//!
//! 1. `describe_ui` shows the lessons woven under the task (they live on a
//!    separate page, so their appearance on the anchor's page is proof of the
//!    weave, and each carries the read-only `dismiss_advice` affordance).
//! 2. `execute_operation block.dismiss_advice` (the wire form of the frontend
//!    op_button) removes the top lesson, the 3rd candidate backfills at k=2,
//!    and `execute_raw_sql` confirms the dismissal PERSISTED in
//!    `advice_suppressed`.
//! 3. `execute_operation block.delete` on a woven lesson leaves NO dangling row
//!    in the rule's anchor-denormalized matview.
//!
//! Mirrors the `McpUserDriver` rung (`mcp_user_driver.rs`) and the
//! `try_start_embedded_mcp` helper (`pbt/ui_harness.rs`), but backs the server
//! with an in-process composed session rather than an external app, so no live
//! app / iOS sim is required. Requires `--features pbt`.
//!
//! @pbt kind harness
//! @pbt covers advice-live-mcp-gate — advice weave proven over a LIVE
//! out-of-process MCP app @pbt overlaps general_e2e_composed_pbt_live_mcp —
//! kept: out-of-process thread affinity

use holon_api::EdgeFieldUpdate;
use holon_api::EntityUri;
use holon_api::Region;
use holon_api::Tags;
use holon_api::Value;
use holon_api::block::Block;
use holon_integration_tests::McpUserDriver;
use holon_integration_tests::pbt::composed::harness::ComposedSut;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2E;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2EMachine;
use holon_integration_tests::pbt::composed::wide_e2e::wide_e2e_ref;
use holon_integration_tests::pbt::reference_state::ReferenceState;
use holon_integration_tests::pbt::transitions::E2ETransition;
use holon_integration_tests::pbt::transitions::NavigateFocus;
use holon_integration_tests::pbt::transitions::SetEdgeField;
use holon_integration_tests::pbt::transitions::WriteOrgFile;
use holon_orgmode::models::OrgBlockExt;
use proptest_state_machine::ReferenceStateMachine;
use proptest_state_machine::StateMachineTest;

/// The generator's placeholder document uri (`WriteOrgFile::GEN_PLACEHOLDER`):
/// top-level headings are parented to it and `apply_to_ref` remaps them to the
/// resolved per-document uri. Mirrors `advice_step4_red.rs`.
fn gen_placeholder() -> EntityUri {
    EntityUri::block("gen-placeholder")
}

fn heading(id: &str, headline: &str) -> Block {
    let uri = EntityUri::block(id);
    let mut b = Block::new_text(uri, gen_placeholder(), headline);
    b.set_property("ID", Value::String(id.to_string()));
    b
}

/// The advice-rule file — one ACTIVE `holon_advice_rule_yaml` block: anchors
/// are `task`-tagged blocks, candidates are `lesson`-tagged blocks sharing a
/// tag, ranked by shared-tag count, `k = 2` (truncation live). Same shape the
/// step-6 proof and the bundled `lessons_for_tasks.yaml` mint.
fn advice_rule_file() -> WriteOrgFile {
    let yaml = concat!(
        "name: pbt_lessons\n",
        "active: true\n",
        "anchor:\n",
        "  has_tag: task\n",
        "candidates:\n",
        "  tag_overlap_recency:\n",
        "    source:\n",
        "      has_tag: lesson\n",
        "k: 2\n",
    );
    let parsed = holon_advice::parse_advice_rule(yaml).expect("hand-built advice rule must parse");
    assert!(parsed.active);
    assert_eq!(parsed.k.get(), 2);
    rule_file(yaml)
}

fn rule_file(yaml: &str) -> WriteOrgFile {
    let rule_heading = heading("advice-rule-h", "Advice rules");
    let mut rule_block = Block::new_source(
        EntityUri::block("advice-rule-h::src::0"),
        EntityUri::block("advice-rule-h"),
        "holon_advice_rule_yaml",
        yaml,
    );
    rule_block.set_sequence(1);
    WriteOrgFile {
        filename: "advice_1.org".to_string(),
        blocks: vec![rule_heading, rule_block],
        keyword_set: None,
    }
}

/// The task anchor — on its OWN page, so nothing but the weave can put a lesson
/// on it.
fn anchor_file() -> WriteOrgFile {
    WriteOrgFile {
        filename: "anchor_1.org".to_string(),
        blocks: vec![heading("anchor-a", "Ship the release")],
        keyword_set: None,
    }
}

/// Three lessons on a SEPARATE page (never navigated), so their canonical home
/// is elsewhere and their appearance under the anchor is unambiguously the
/// weave. k=2 keeps the 3rd (`lesson-d`) as the live truncation / backfill
/// candidate.
fn lessons_file() -> WriteOrgFile {
    WriteOrgFile {
        filename: "lessons_1.org".to_string(),
        blocks: vec![
            heading("lesson-b", "Cut a changelog first"),
            heading("lesson-c", "Tag the commit"),
            heading("lesson-d", "Announce in the channel"),
        ],
        keyword_set: None,
    }
}

fn set_tags(id: &str, csv: &str) -> SetEdgeField {
    SetEdgeField {
        block_id: EntityUri::block(id),
        update: EdgeFieldUpdate::Tags(Tags::from_csv(csv)),
    }
}

type Sut = ComposedSut<WideE2E>;

/// Precondition-checked apply through the keystone's exact path (mirrors
/// `advice_step4_red::step`).
fn step(mut ref_state: ReferenceState, sut: Sut, t: E2ETransition) -> (ReferenceState, Sut) {
    assert!(
        WideE2EMachine::preconditions(&ref_state, &t),
        "preconditions failed for {t:?}"
    );
    ref_state = WideE2EMachine::apply(ref_state, &t);
    let sut = <Sut as StateMachineTest>::apply(sut, &ref_state, t);
    (ref_state, sut)
}

/// Bind an ephemeral loopback port, then release it — the embedded MCP server
/// re-binds it. A tiny TOCTOU window, acceptable for a single-process test.
fn free_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("local_addr").port()
}

/// `describe_ui` for the main panel as a JSON tree.
async fn main_panel_ui(driver: &McpUserDriver) -> serde_json::Value {
    driver
        .call_tool_json(
            "describe_ui",
            serde_json::json!({ "block_id": MAIN_PANEL, "format": "json" }),
        )
        .await
        .expect("describe_ui over MCP")
}

/// Collect the `entity.id` of every widget node in a `describe_ui` tree.
///
/// A woven advice row is a node whose entity ROW id is the canonical lesson id
/// (ADR 0015 rule 3: the display-placed row keeps the lesson's id; the
/// `Occurrence` is `serde(skip)` so it never rides the wire). This must key on
/// a node's entity id — NOT a raw substring over the JSON — because the anchor
/// node's own row carries an `advice_suppressed` COLUMN naming every dismissed
/// lesson: after a dismissal the anchor's row literally contains the dismissed
/// lesson id, which is expected state, not a surviving woven row.
fn collect_entity_ids(v: &serde_json::Value, out: &mut std::collections::BTreeSet<String>) {
    match v {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::Object(entity)) = map.get("entity")
                && let Some(serde_json::Value::String(id)) = entity.get("id")
            {
                out.insert(id.clone());
            }
            for val in map.values() {
                collect_entity_ids(val, out);
            }
        }
        serde_json::Value::Array(arr) => {
            for val in arr {
                collect_entity_ids(val, out);
            }
        }
        _ => {}
    }
}

/// The set of widget-node entity ids in the current main-panel tree.
fn rendered_entity_ids(ui: &serde_json::Value) -> std::collections::BTreeSet<String> {
    let mut ids = std::collections::BTreeSet::new();
    collect_entity_ids(ui, &mut ids);
    ids
}

const MAIN_PANEL: &str = "block:default-main-panel";

#[test]
fn advice_live_mcp_gate() {
    holon_integration_tests::pbt::set_loro_peer_id_if_unset("1");
    let ref_state = wide_e2e_ref();
    assert!(
        ref_state.action.app_started,
        "wide_e2e_ref boots pre-started"
    );
    let sut = Sut::init_test(&ref_state);

    // ── Seed the advice scenario through the keystone transition path (proven
    //    green by advice_step4_red): ACTIVE rule, anchor on its own page, three
    //    lessons on another page, navigate the main panel to the anchor page,
    //    then pool-tag so b∩a=3, c∩a=2, d∩a=1 → k=2 woven {b,c}, d truncated.
    // ──
    let (ref_state, sut) = step(
        ref_state,
        sut,
        E2ETransition::WriteOrgFile(advice_rule_file()),
    );
    let (ref_state, sut) = step(ref_state, sut, E2ETransition::WriteOrgFile(anchor_file()));
    let (ref_state, sut) = step(ref_state, sut, E2ETransition::WriteOrgFile(lessons_file()));

    let anchor_doc = ref_state
        .doc_uri_by_name("anchor_1")
        .expect("anchor_1 page block must exist after WriteOrgFile");
    let (ref_state, sut) = step(
        ref_state,
        sut,
        E2ETransition::NavigateFocus(NavigateFocus {
            region: Region::Main,
            block_id: anchor_doc,
        }),
    );

    let (ref_state, sut) = step(
        ref_state,
        sut,
        E2ETransition::SetEdgeField(set_tags("anchor-a", "task,p1,p2,p3")),
    );
    let (ref_state, sut) = step(
        ref_state,
        sut,
        E2ETransition::SetEdgeField(set_tags("lesson-b", "lesson,p1,p2,p3")),
    );
    let (ref_state, sut) = step(
        ref_state,
        sut,
        E2ETransition::SetEdgeField(set_tags("lesson-c", "lesson,p1,p2")),
    );
    let (_ref_state, sut) = step(
        ref_state,
        sut,
        E2ETransition::SetEdgeField(set_tags("lesson-d", "lesson,p1")),
    );

    // Converge the three projections + recompute the weave sidecar (the same
    // settle the WideE2E slice runs after every apply), so the render the MCP
    // server snapshots is the post-weave one.
    sut.settle_projections();
    let engine = sut
        .handle()
        .engine()
        .expect("full_headless boots a Turso engine")
        .clone();
    let reactive = sut
        .handle()
        .reactive()
        .expect("full_headless boots a ReactiveEngine");
    sut.runtime().block_on(reactive.refresh_advice_sidecar());

    // ── Attach the embedded holon MCP server over THIS session and connect a
    //    driver — every assertion below crosses the MCP wire. ──
    let port = free_loopback_port();
    // The embedded server reads MCP_SERVER_PORT (default_port is only a
    // fallback) — pin it to the port we bound so the listener lands where the
    // driver connects.
    unsafe {
        std::env::set_var("MCP_SERVER_PORT", port.to_string());
    }
    {
        let _guard = sut.runtime().enter();
        let services: std::sync::Arc<dyn holon_frontend::reactive::BuilderServices> =
            reactive.clone();
        holon_mcp::di::start_embedded_mcp_server_with_debug(
            Some(engine.clone()),
            Some(services),
            port,
            std::sync::Arc::new(holon_mcp::server::DebugServices::default()),
        );
    }
    holon_integration_tests::pbt::wait_for_mcp_listener(
        port,
        holon_integration_tests::pbt::ui_harness::MCP_BIND_TIMEOUT,
        "advice-live-mcp-gate",
    );

    let base_url = format!("http://127.0.0.1:{port}/mcp");
    let driver = sut
        .runtime()
        .block_on(McpUserDriver::connect(&base_url))
        .expect("connect to the embedded holon MCP server");

    let anchor = EntityUri::block("anchor-a");
    let lesson_b = EntityUri::block("lesson-b");
    let lesson_c = EntityUri::block("lesson-c");
    let lesson_d = EntityUri::block("lesson-d");

    // ── 1. The lessons surface woven under the task (over MCP). ──
    let ui = sut.runtime().block_on(main_panel_ui(&driver));
    let ids = rendered_entity_ids(&ui);
    let ui_str = serde_json::to_string(&ui).expect("serialize describe_ui json");
    assert!(
        ids.contains(lesson_b.as_str()),
        "describe_ui: top lesson {lesson_b} must be woven under the anchor (it lives on a \
         separate page, so a rendered row with this id is the weave). rendered ids={ids:?} \
         ui={ui_str}"
    );
    assert!(
        ids.contains(lesson_c.as_str()),
        "describe_ui: 2nd lesson {lesson_c} must be woven under the anchor. rendered ids={ids:?} \
         ui={ui_str}"
    );
    assert!(
        !ids.contains(lesson_d.as_str()),
        "describe_ui: {lesson_d} is the k=2 truncation → no woven row pre-dismiss. rendered \
         ids={ids:?} ui={ui_str}"
    );
    assert!(
        ui_str.contains("dismiss_advice"),
        "describe_ui: woven advice rows must carry the read-only dismiss_advice affordance (ADR \
         0021). ui={ui_str}"
    );

    // ── 2. Dismissal over MCP removes the top lesson, backfills the 3rd, and
    //       persists. ──
    sut.runtime()
        .block_on(driver.call_tool_text(
            "execute_operation",
            serde_json::json!({
                "entity_name": "block",
                "operation": "dismiss_advice",
                "params": { "anchor_id": anchor.as_str(), "lesson_id": lesson_b.as_str() },
            }),
        ))
        .expect("dismiss_advice over MCP");
    sut.settle_projections();
    sut.runtime().block_on(reactive.refresh_advice_sidecar());

    let ui = sut.runtime().block_on(main_panel_ui(&driver));
    let ids = rendered_entity_ids(&ui);
    let ui_str = serde_json::to_string(&ui).expect("serialize describe_ui json");
    assert!(
        !ids.contains(lesson_b.as_str()),
        "describe_ui post-dismiss: {lesson_b}'s woven row must be gone (its id may still appear \
         in the anchor's advice_suppressed column — that is expected). rendered ids={ids:?} \
         ui={ui_str}"
    );
    assert!(
        ids.contains(lesson_c.as_str()),
        "describe_ui post-dismiss: {lesson_c} must remain woven. rendered ids={ids:?} ui={ui_str}"
    );
    assert!(
        ids.contains(lesson_d.as_str()),
        "describe_ui post-dismiss: {lesson_d} must BACKFILL at k=2. rendered ids={ids:?} \
         ui={ui_str}"
    );

    // Persistence: the dismissal is durable in the authored exclusion set
    // (`advice_suppressed`), read over the wire.
    let rows = sut
        .runtime()
        .block_on(driver.execute_raw_sql("SELECT anchor_id, lesson_id FROM advice_suppressed"))
        .expect("execute_raw_sql advice_suppressed over MCP");
    let rows_str = serde_json::to_string(&rows).expect("serialize rows");
    assert!(
        rows_str.contains(anchor.as_str()) && rows_str.contains(lesson_b.as_str()),
        "advice_suppressed must persist ({anchor}, {lesson_b}); got {rows_str}"
    );

    // ── 3. Deleting a woven lesson leaves NO dangling row in the rule matview.
    // ──
    sut.runtime()
        .block_on(driver.call_tool_text(
            "execute_operation",
            serde_json::json!({
                "entity_name": "block",
                "operation": "delete",
                "params": { "id": lesson_c.as_str() },
            }),
        ))
        .expect("delete lesson-c over MCP");
    sut.settle_projections();
    sut.runtime().block_on(reactive.refresh_advice_sidecar());

    let matview_rows = sut
        .runtime()
        .block_on(driver.execute_raw_sql("SELECT lesson_id FROM advice_rule_pbt_lessons"))
        .expect("execute_raw_sql advice matview over MCP");
    let matview_str = serde_json::to_string(&matview_rows).expect("serialize matview rows");
    assert!(
        !matview_str.contains(lesson_c.as_str()),
        "deleted lesson {lesson_c} must leave no dangling row in advice_rule_pbt_lessons; got \
         {matview_str}"
    );
    assert!(
        matview_str.contains(lesson_d.as_str()),
        "the surviving lesson {lesson_d} must still be in the matview; got {matview_str}"
    );
}

#[derive(Clone, Debug)]
enum Edit {
    /// A new definition under the same rule name.
    Rule {
        anchor_tag: &'static str,
        k: u8,
    },
    LessonText {
        lesson: &'static str,
        text: u16,
    },
}

/// Edits of the active rule and of the lessons that it shows, in any order.
fn rule_and_lesson_edits() -> impl proptest::strategy::Strategy<Value = Vec<Edit>> {
    use proptest::prelude::*;
    let edit = prop_oneof![
        (
            prop_oneof![Just("task"), Just("p3"), Just("nobody")],
            1..=10u8
        )
            .prop_map(|(anchor_tag, k)| Edit::Rule { anchor_tag, k }),
        (
            prop_oneof![Just("block:lesson-b"), Just("block:lesson-c")],
            any::<u16>()
        )
            .prop_map(|(lesson, text)| Edit::LessonText { lesson, text }),
    ];
    proptest::collection::vec(edit, 1..12)
}

/// Assures that the running weaver alone, without a refresh from the test,
/// follows edits of the rule on the real engine.
#[test]
fn the_running_weaver_follows_edits_of_the_rule_and_of_its_lessons() {
    use holon_frontend::advice_weaver::AdviceSidecar;
    use holon_frontend::advice_weaver::recompute_sidecar;
    use holon_frontend::advice_weaver::spawn_session_weaver;
    use proptest::strategy::Strategy;
    use proptest::strategy::ValueTree;

    holon_integration_tests::pbt::set_loro_peer_id_if_unset("1");
    let mut seeded = (wide_e2e_ref(), Sut::init_test(&wide_e2e_ref()));
    for t in [
        E2ETransition::WriteOrgFile(advice_rule_file()),
        E2ETransition::WriteOrgFile(anchor_file()),
        E2ETransition::WriteOrgFile(lessons_file()),
        E2ETransition::SetEdgeField(set_tags("anchor-a", "task,p1,p2,p3")),
        E2ETransition::SetEdgeField(set_tags("lesson-b", "lesson,p1,p2,p3")),
        E2ETransition::SetEdgeField(set_tags("lesson-c", "lesson,p1,p2")),
    ] {
        seeded = step(seeded.0, seeded.1, t);
    }
    let sut = seeded.1;
    let engine = sut.handle().engine().expect("a Turso engine").clone();
    let watched = AdviceSidecar::default();
    spawn_session_weaver(sut.runtime().handle(), engine.clone(), watched.clone());
    let rows = |sidecar: &AdviceSidecar| {
        let sidecar = sidecar.lock().unwrap();
        let anchor = sidecar.get(&EntityUri::block("anchor-a"));
        anchor.map(|rows| {
            rows.iter()
                .map(|r| r["content"].clone())
                .collect::<Vec<_>>()
        })
    };
    let stored = || {
        let fresh = AdviceSidecar::default();
        sut.runtime()
            .block_on(recompute_sidecar(engine.as_ref(), &fresh));
        rows(&fresh)
    };
    let apply = |edit: &Edit| {
        let (id, content) = match edit {
            Edit::Rule { anchor_tag, k } => (
                "block:advice-rule-h::src::0",
                format!(
                    "name: pbt_lessons\nactive: true\nanchor:\n  has_tag: {anchor_tag}\n\
                     candidates:\n  tag_overlap_recency:\n    source:\n      has_tag: \
                     lesson\nk: {k}\n"
                ),
            ),
            Edit::LessonText { lesson, text } => (*lesson, format!("text {text}")),
        };
        let params = [
            ("id", id.to_string()),
            ("field", "content".into()),
            ("value", content),
        ]
        .into_iter()
        .map(|(name, value)| (name.into(), Value::String(value)))
        .collect();
        sut.runtime()
            .block_on(engine.execute_operation(
                &holon_api::EntityName::new("block"),
                "set_field",
                params,
                holon_api::OpOrigin::User,
            ))
            .expect("the edit is stored");
    };

    let mut runner = proptest::test_runner::TestRunner::deterministic();
    let mut cases = vec![vec![
        Edit::Rule {
            anchor_tag: "p3",
            k: 2,
        },
        Edit::LessonText {
            lesson: "block:lesson-b",
            text: 1,
        },
        Edit::Rule {
            anchor_tag: "task",
            k: 2,
        },
        Edit::LessonText {
            lesson: "block:lesson-b",
            text: 2,
        },
    ]];
    cases.extend((0..5).map(|_| {
        rule_and_lesson_edits()
            .new_tree(&mut runner)
            .expect("a case")
            .current()
    }));
    let mut stale = Vec::new();
    for case in &cases {
        eprintln!("CASE {case:?}");
        for (n, edit) in case.iter().enumerate() {
            apply(edit);
            sut.settle_projections();
            let start = std::time::Instant::now();
            while rows(&watched) != stored() && start.elapsed().as_secs() < 3 {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let (shown, stored) = (rows(&watched), stored());
            if shown != stored {
                eprintln!("RED after edit {n} {edit:?}: shown {shown:?}, stored {stored:?}");
                stale.push((n, edit.clone()));
            }
        }
    }
    assert!(
        stale.is_empty(),
        "the shown advice stayed old after {stale:?}"
    );
}

/// The advice rule as the test last wrote it.
#[derive(Clone, Debug)]
struct RuleText {
    name: &'static str,
    active: bool,
    anchor_tag: &'static str,
    k: usize,
}

const RULE_BLOCK: &str = "block:advice-rule-h::src::0";
/// A rule name must be a slug.
const UNPARSEABLE: &str = "Not A Slug";
const LESSONS: [&str; 3] = ["block:lesson-b", "block:lesson-c", "block:lesson-d"];
const RULE: RuleText = RuleText {
    name: "pbt_lessons",
    active: true,
    anchor_tag: "task",
    k: 2,
};

impl RuleText {
    fn parses(&self) -> bool {
        self.name != UNPARSEABLE
    }

    /// The boundary to SQL refuses a quote in a tag, so no view can be built.
    fn offers_a_view(&self) -> bool {
        self.parses() && self.active && !self.anchor_tag.contains('\'')
    }

    fn has_an_error(&self) -> bool {
        !self.offers_a_view() && (self.active || !self.parses())
    }

    fn yaml(&self) -> String {
        format!(
            "name: {}\nactive: {}\nanchor:\n  has_tag: \"{}\"\ncandidates:\n  \
             tag_overlap_recency:\n    source:\n      has_tag: lesson\nk: {}\n",
            self.name, self.active, self.anchor_tag, self.k
        )
    }
}

#[derive(Clone, Debug)]
enum LiveStep {
    /// Edits the rule. Without one it comes back as a new block, or with its
    /// org file when it never was there.
    PutRule(RuleText),
    RemoveRule,
    LessonText {
        lesson: usize,
        text: u16,
    },
    LessonTags {
        lesson: usize,
        tags: Vec<&'static str>,
    },
    Dismiss {
        lesson: usize,
    },
    /// Takes every dismissal back.
    Restore,
}

/// The steps, and after which of them the user looks. A step without a look
/// has the next one right behind it.
#[derive(Clone, Debug)]
struct LiveCase {
    with_rule: bool,
    steps: Vec<(LiveStep, bool)>,
}

/// What the user sees of the advice: the rows under each anchor, best first,
/// the error text on the rule block, and the rule views in the store.
#[derive(Debug, Default, PartialEq)]
struct Seen {
    advice: std::collections::BTreeMap<String, Vec<(String, String)>>,
    rule_block_error: bool,
    rule_views: Vec<String>,
}

/// A session on the real engine with its own running weaver.
struct LiveAdvice {
    ref_state: ReferenceState,
    sut: Sut,
    watched: holon_frontend::advice_weaver::AdviceSidecar,
    rule_block: std::sync::Arc<std::sync::Mutex<String>>,
    rule: Option<RuleText>,
    org_file_written: bool,
}

impl LiveAdvice {
    fn start(with_rule: bool) -> Self {
        holon_integration_tests::pbt::set_loro_peer_id_if_unset("1");
        let mut seeded = (wide_e2e_ref(), Sut::init_test(&wide_e2e_ref()));
        let rule = with_rule.then(|| E2ETransition::WriteOrgFile(advice_rule_file()));
        for t in rule.into_iter().chain([
            E2ETransition::WriteOrgFile(anchor_file()),
            E2ETransition::WriteOrgFile(lessons_file()),
            E2ETransition::SetEdgeField(set_tags("anchor-a", "task,p1,p2,p3")),
            E2ETransition::SetEdgeField(set_tags("lesson-b", "lesson,p1,p2,p3")),
            E2ETransition::SetEdgeField(set_tags("lesson-c", "lesson,p1,p2")),
            E2ETransition::SetEdgeField(set_tags("lesson-d", "lesson,p1")),
        ]) {
            seeded = step(seeded.0, seeded.1, t);
        }
        let (ref_state, sut) = seeded;
        let engine = sut.handle().engine().expect("a Turso engine").clone();
        let watched = holon_frontend::advice_weaver::AdviceSidecar::default();
        holon_frontend::advice_weaver::spawn_session_weaver(
            sut.runtime().handle(),
            engine.clone(),
            watched.clone(),
        );
        let rule_block = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let painted = rule_block.clone();
        sut.runtime().spawn(async move {
            let mut watch = holon::api::watch_ui(engine, EntityUri::block("advice-rule-h::src::0"))
                .await
                .expect("the rule block is watched");
            while let Some(event) = watch.recv().await {
                if let holon_api::UiEvent::Structure { render_expr, .. } = event {
                    *painted.lock().unwrap() = format!("{render_expr:?}");
                }
            }
        });
        Self {
            ref_state,
            sut,
            watched,
            rule_block,
            rule: with_rule.then_some(RULE),
            org_file_written: with_rule,
        }
    }

    fn operation(&self, name: &str, params: &[(&str, &str)]) {
        let params = params
            .iter()
            .map(|(name, value)| (*name, Value::String(value.to_string())));
        self.operation_with(name, params.collect());
    }

    fn operation_with(&self, name: &str, params: Vec<(&str, Value)>) {
        let engine = self.sut.handle().engine().expect("a Turso engine");
        let params = params.into_iter().map(|(k, v)| (k.into(), v)).collect();
        self.sut
            .runtime()
            .block_on(engine.execute_operation(
                &holon_api::EntityName::new("block"),
                name,
                params,
                holon_api::OpOrigin::User,
            ))
            .unwrap_or_else(|e| panic!("{name} is stored: {e:#}"));
    }

    fn set_content(&self, id: &str, content: &str) {
        self.operation(
            "set_field",
            &[("id", id), ("field", "content"), ("value", content)],
        );
    }

    fn set_list(&self, id: &str, field: &str, values: &[&str]) {
        let values = values.iter().map(|v| Value::String(v.to_string()));
        self.operation_with(
            "set_field",
            vec![
                ("id", Value::String(id.into())),
                ("field", Value::String(field.into())),
                ("value", Value::Array(values.collect())),
            ],
        );
    }

    fn apply(mut self, change: &LiveStep) -> Self {
        match change {
            LiveStep::PutRule(rule) => {
                if self.rule.is_some() {
                    self.set_content(RULE_BLOCK, &rule.yaml());
                } else if self.org_file_written {
                    self.operation(
                        "create",
                        &[
                            ("id", RULE_BLOCK),
                            ("parent_id", "block:advice-rule-h"),
                            ("content_type", "source"),
                            ("source_language", "holon_advice_rule_yaml"),
                            ("content", &rule.yaml()),
                        ],
                    );
                } else {
                    let file = E2ETransition::WriteOrgFile(rule_file(&rule.yaml()));
                    (self.ref_state, self.sut) = step(self.ref_state, self.sut, file);
                    self.org_file_written = true;
                }
                self.rule = Some(rule.clone());
            }
            LiveStep::RemoveRule => {
                if self.rule.take().is_some() {
                    self.operation("delete", &[("id", RULE_BLOCK)]);
                }
            }
            LiveStep::LessonText { lesson, text } => {
                self.set_content(LESSONS[*lesson], &format!("text {text}"));
            }
            LiveStep::LessonTags { lesson, tags } => self.set_list(LESSONS[*lesson], "tags", tags),
            LiveStep::Dismiss { lesson } => self.operation(
                "dismiss_advice",
                &[
                    ("anchor_id", "block:anchor-a"),
                    ("lesson_id", LESSONS[*lesson]),
                ],
            ),
            LiveStep::Restore => self.set_list("block:anchor-a", "advice_suppressed", &[]),
        }
        self
    }

    fn rows(&self, sql: &str) -> Vec<holon_api::widget_spec::DataRow> {
        let engine: &dyn holon_api::QueryEngine =
            self.sut.handle().engine().expect("a Turso engine").as_ref();
        self.sut
            .runtime()
            .block_on(engine.execute_query(
                sql,
                holon_api::QueryLanguage::HolonSql,
                Default::default(),
                None,
            ))
            .unwrap_or_else(|e| panic!("{sql}: {e:#}"))
    }

    fn seen(&self) -> Seen {
        let text = |row: &holon_api::widget_spec::DataRow, column: &str| {
            row[column].as_string().expect("a text column").to_string()
        };
        let advice = self.watched.lock().unwrap().clone();
        let advice = advice.iter().map(|(anchor, rows)| {
            let rows = rows.iter().map(|r| (text(r, "id"), text(r, "content")));
            (anchor.to_string(), rows.collect())
        });
        Seen {
            advice: advice.collect(),
            rule_block_error: self.rule_block.lock().unwrap().contains("advice rule: "),
            rule_views: self
                .rows(
                    "SELECT name FROM sqlite_master WHERE type = 'view' AND name LIKE \
                     'advice_rule_%' ORDER BY name",
                )
                .iter()
                .map(|r| text(r, "name"))
                .collect(),
        }
    }

    /// The advice from a plain query over the tags, without the rule's view.
    fn demanded(&self) -> Seen {
        let live = self.rule.as_ref().filter(|r| r.offers_a_view());
        let mut advice = std::collections::BTreeMap::<String, Vec<(String, String)>>::new();
        if let Some(rule) = live {
            let rows = self.rows(&format!(
                "SELECT a.block_id AS anchor_id, l.block_id AS lesson_id, b.content, COUNT(*) AS \
                 shared, b.updated_at FROM block_tags a JOIN block_tags l ON l.tag = a.tag AND \
                 l.block_id <> a.block_id JOIN block_tags at ON at.block_id = a.block_id AND \
                 at.tag = '{}' JOIN block_tags lt ON lt.block_id = l.block_id AND lt.tag = \
                 'lesson' JOIN block_raw b ON b.id = l.block_id LEFT JOIN advice_suppressed s ON \
                 s.anchor_id = a.block_id AND s.lesson_id = l.block_id WHERE s.lesson_id IS NULL \
                 GROUP BY a.block_id, l.block_id, b.content, b.updated_at ORDER BY shared DESC, \
                 b.updated_at DESC, l.block_id",
                rule.anchor_tag
            ));
            for row in rows {
                let text = |column: &str| row[column].as_string().expect("text").to_string();
                let best = advice.entry(text("anchor_id")).or_default();
                if best.len() < rule.k {
                    best.push((text("lesson_id"), text("content")));
                }
            }
        }
        Seen {
            advice,
            rule_block_error: self.rule.as_ref().is_some_and(RuleText::has_an_error),
            rule_views: live
                .map(|r| format!("advice_rule_{}", r.name))
                .into_iter()
                .collect(),
        }
    }

    /// Waits until the user sees what the store demands.
    fn judge(&self) -> Result<(), String> {
        self.sut.settle_projections();
        // ALLOW(physical_time): the weaver runs on the real runtime
        let start = std::time::Instant::now();
        loop {
            let (seen, demanded) = (self.seen(), self.demanded());
            if seen == demanded {
                return Ok(());
            }
            if start.elapsed().as_secs() >= 3 {
                return Err(format!(
                    "seen {seen:?}\n    demanded {demanded:?}\n    rule block {}",
                    self.rule_block.lock().unwrap()
                ));
            }
            // ALLOW(physical_time): the weaver runs on the real runtime
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

fn run_live(case: &LiveCase) -> Result<(), String> {
    let mut live = LiveAdvice::start(case.with_rule);
    live.judge().map_err(|wrong| format!("start: {wrong}"))?;
    for (n, (step, looks)) in case.steps.iter().enumerate() {
        live = live.apply(step);
        if *looks || n + 1 == case.steps.len() {
            live.judge()
                .map_err(|wrong| format!("step {n} {step:?}: {wrong}"))?;
        }
    }
    Ok(())
}

fn fixed_live_cases() -> Vec<(&'static str, LiveCase)> {
    let put = |change: fn(&mut RuleText)| {
        let mut rule = RULE;
        change(&mut rule);
        LiveStep::PutRule(rule)
    };
    let mut cases: Vec<_> = [
        ("added", false, put(|_| ())),
        ("edited", true, put(|r| r.anchor_tag = "p3")),
        ("shorter list", true, put(|r| r.k = 1)),
        ("switched off", true, put(|r| r.active = false)),
        ("renamed", true, put(|r| r.name = "renamed")),
        ("removed", true, LiveStep::RemoveRule),
        ("build fails", true, put(|r| r.anchor_tag = "a'b")),
        ("does not parse", true, put(|r| r.name = UNPARSEABLE)),
    ]
    .into_iter()
    .map(|(name, with_rule, change)| {
        let steps = [
            change,
            LiveStep::LessonText { lesson: 0, text: 1 },
            LiveStep::Dismiss { lesson: 0 },
            LiveStep::Restore,
            put(|_| ()),
            LiveStep::LessonText { lesson: 0, text: 2 },
        ];
        let steps = steps.map(|step| (step, true)).to_vec();
        (name, LiveCase { with_rule, steps })
    })
    .collect();
    cases.push((
        "two edits without a pause",
        LiveCase {
            with_rule: true,
            steps: vec![
                (put(|r| r.anchor_tag = "p3"), false),
                (put(|r| r.k = 1), true),
                (put(|r| r.active = false), false),
                (put(|_| ()), true),
                (LiveStep::LessonText { lesson: 0, text: 1 }, true),
            ],
        },
    ));
    let with_tags = |tags| LiveStep::LessonTags { lesson: 0, tags };
    cases.push((
        "the tags of a lesson",
        LiveCase {
            with_rule: true,
            steps: vec![
                (with_tags(vec!["lesson", "p1"]), true),
                (with_tags(vec!["p1", "p2"]), true),
                (with_tags(vec!["lesson", "p1", "p2", "p3"]), true),
            ],
        },
    ));
    cases
}

/// Assures that the user sees the advice of the current rule through every
/// state of the rule, and an error on the rule block exactly while its view
/// cannot be built. The cases are fixed, because the start of a session costs
/// seconds: `advice_reconciler::tests::drawn` draws the histories of the rules
/// and `advice_weaver::tests::session` those of the lessons.
#[test]
fn the_running_weaver_follows_every_state_of_the_rule() {
    let mut red = Vec::new();
    for (name, case) in fixed_live_cases() {
        if let Err(wrong) = run_live(&case) {
            eprintln!("RED {name}, {wrong}");
            red.push(name);
        }
    }
    assert!(red.is_empty(), "red: {red:#?}");
}
