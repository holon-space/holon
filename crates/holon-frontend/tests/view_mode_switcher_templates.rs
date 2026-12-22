use std::collections::BTreeMap;
use std::sync::Arc;

use holon_api::Change;
use holon_api::ChangeOrigin;
use holon_api::Value;
use holon_api::predicate::Predicate;
use holon_api::render_types::Arg;
use holon_api::render_types::RenderExpr;
use holon_api::render_types::RenderProfile;
use holon_api::render_types::RenderVariant;
use holon_api::widget_spec::DataRow;
use holon_api::widget_spec::EnrichedRow;
use holon_frontend::ReactiveViewModel;
use holon_frontend::RenderContext;
use holon_frontend::StubBuilderServices;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive::ReactiveRowSet;
use holon_frontend::reactive_view::start_reactive_views;
use proptest::prelude::*;

fn named(name: &str, value: RenderExpr) -> Arg {
    Arg {
        name: Some(name.to_string()),
        value,
    }
}

fn literal(value: Value) -> RenderExpr {
    RenderExpr::Literal { value }
}

#[test]
fn a_mode_template_with_no_json_form_paints_an_error_node_naming_it() {
    holon_frontend::shadow_builders::register_render_dsl_widget_names();
    let switcher = RenderExpr::FunctionCall {
        name: "view_mode_switcher".to_string(),
        args: vec![
            named("entity_uri", literal(Value::String("block:x".into()))),
            named(
                "modes",
                literal(Value::String(r#"[{"name":"a","icon":"list"}]"#.into())),
            ),
            named(
                "mode_a",
                RenderExpr::FunctionCall {
                    name: "text".to_string(),
                    args: vec![Arg {
                        name: None,
                        value: literal(Value::Float(f64::INFINITY)),
                    }],
                },
            ),
        ],
    };

    let vm = StubBuilderServices::new().interpret(&switcher, &RenderContext::default());

    assert_eq!(vm.widget_name().as_deref(), Some("error"));
    let message = vm.prop_str("message").unwrap();
    assert!(message.contains("mode_a"), "{message}");
    assert!(message.contains("Value::Float inf"), "{message}");
}

const LAYOUTS: [&str; 3] = ["list", "table", "tree"];
/// The last one overflows for a row whose `x` is 1e308.
const TEMPLATES: [&str; 5] = [
    r#"text(col("content"))"#,
    r#"row(text(col("content")), text("second"))"#,
    r#"editable_text(col("content"))"#,
    "render_entity()",
    r#"text(col("x") * 10.0)"#,
];
const SORTS: [Option<&str>; 3] = [None, Some(r#"col("content")"#), Some(r#""-content""#)];
/// Row `b` is drawn by the profile's `big` variant, and in a tree it has no
/// bullet.
const RULE: &str = r#"[#{when: eq("content", "b"), override: #{role: "big", show_bullet: false}}]"#;
const CONTENTS: [&str; 3] = ["a", "b", "c"];
const XS: [f64; 2] = [1.0, 1e308];

#[derive(Clone, Copy, Debug)]
struct Mode {
    layout: &'static str,
    template: &'static str,
    sort: Option<&'static str>,
    rules: bool,
}

impl Mode {
    fn source(self) -> String {
        let sort = self
            .sort
            .map_or(String::new(), |s| format!(", sortkey: {s}"));
        let rules = if self.rules {
            format!(", rules: {RULE}")
        } else {
            String::new()
        };
        format!(
            "{}(#{{item_template: {}{sort}{rules}}})",
            self.layout, self.template
        )
    }
}

#[derive(Clone, Copy, Debug)]
enum SwitchStep {
    Click(usize),
    /// Creates row `row`, or changes it.
    Upsert {
        row: u8,
        content: &'static str,
        x: f64,
    },
}

#[derive(Clone, Debug)]
struct SwitchCase {
    modes: Vec<Mode>,
    steps: Vec<SwitchStep>,
}

fn switch_case() -> impl Strategy<Value = SwitchCase> {
    let mode = (
        prop::sample::select(LAYOUTS.to_vec()),
        prop::sample::select(TEMPLATES.to_vec()),
        prop::sample::select(SORTS.to_vec()),
        any::<bool>(),
    )
        .prop_map(|(layout, template, sort, rules)| Mode {
            layout,
            template,
            sort,
            rules,
        });
    prop::collection::vec(mode, 2..=3).prop_flat_map(|modes| {
        let step = prop_oneof![
            (0..modes.len()).prop_map(SwitchStep::Click),
            (
                0u8..4,
                prop::sample::select(CONTENTS.to_vec()),
                prop::sample::select(XS.to_vec())
            )
                .prop_map(|(row, content, x)| SwitchStep::Upsert { row, content, x }),
        ];
        (Just(modes), prop::collection::vec(step, 1..=10))
            .prop_map(|(modes, steps)| SwitchCase { modes, steps })
    })
}

fn switch_profile() -> RenderProfile {
    let dsl = |source| holon_api::render_dsl::parse_render_dsl(source).expect("the DSL parses");
    RenderProfile {
        name: "switched".to_string(),
        render: dsl(r#"text(col("content"))"#),
        operations: Vec::new(),
        variants: vec![RenderVariant {
            name: "big".to_string(),
            render: dsl(r#"row(text("big"), text(col("content")))"#),
            operations: Vec::new(),
            condition: Predicate::Eq {
                field: "role".to_string(),
                value: Value::String("big".to_string()),
            },
        }],
    }
}

/// On a current-thread runtime every ready driver runs between two yields, so
/// a fixed number of them settles the drivers without a clock. A driver needs
/// one turn for its rows and one for each nested view it starts.
async fn drivers_run() {
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
}

fn painted(node: &ReactiveViewModel) -> serde_json::Value {
    serde_json::to_value(node.snapshot()).expect("a snapshot has a JSON form")
}

/// After each step the slot paints what a new first paint of the active mode
/// over the same rows paints, and a click on the active mode keeps its view.
async fn run_switches(case: &SwitchCase) -> Result<(), String> {
    holon_frontend::shadow_builders::register_render_dsl_widget_names();
    let services: Arc<dyn BuilderServices> = Arc::new(
        StubBuilderServices::with_handle(tokio::runtime::Handle::current())
            .with_profile(switch_profile()),
    );
    let rows = Arc::new(ReactiveRowSet::new());
    rows.set_generation(1);
    let ctx = RenderContext {
        data_source: Some(rows.clone()),
        ..RenderContext::default()
    };
    let parse = |source: &str| {
        holon_api::render_dsl::parse_render_dsl(source)
            .unwrap_or_else(|e| panic!("`{source}` parses: {e:#}"))
    };
    let start = |node: &ReactiveViewModel| {
        start_reactive_views(node, &services, &services.runtime_handle());
    };

    let listed: Vec<String> = (0..case.modes.len())
        .map(|m| format!(r#"{{\"name\":\"m{m}\",\"icon\":\"list\"}}"#))
        .collect();
    let templates: Vec<String> = case
        .modes
        .iter()
        .enumerate()
        .map(|(m, mode)| format!("mode_m{m}: {}", mode.source()))
        .collect();
    let switcher = services.interpret(
        &parse(&format!(
            r#"view_mode_switcher(#{{entity_uri: "block:p", modes: "[{}]", {}}})"#,
            listed.join(","),
            templates.join(", ")
        )),
        &ctx,
    );
    if let Some(message) = switcher.prop_str("message").filter(|_| switcher.is_error()) {
        return Err(format!("the switcher is refused: {message}"));
    }
    start(&switcher);
    let drawn = || {
        let slot = switcher.slot.as_ref().expect("a switcher has a slot");
        slot.content.get_cloned()
    };

    let mut active = 0;
    let mut model: BTreeMap<u8, DataRow> = BTreeMap::new();
    for (i, step) in case.steps.iter().enumerate() {
        match *step {
            SwitchStep::Click(mode) => {
                let before = drawn();
                switcher
                    .view_mode_switch()
                    .switch_mode(&format!("m{mode}"), &services);
                if mode == active && !Arc::ptr_eq(&before, &drawn()) {
                    return Err(format!(
                        "step {i}: a click on the active mode m{mode} built it again"
                    ));
                }
                active = mode;
            }
            SwitchStep::Upsert { row, content, x } => {
                let id = format!("block:r{row}");
                let data = DataRow::from([
                    ("id".to_string(), Value::String(id.clone())),
                    ("content".to_string(), Value::String(content.to_string())),
                    ("x".to_string(), Value::Float(x)),
                ]);
                let enriched = EnrichedRow::from_raw(data.clone(), |_| Default::default());
                let origin = ChangeOrigin::Remote {
                    operation_id: None,
                    trace_id: None,
                };
                rows.apply_change(
                    match model.insert(row, data) {
                        None => Change::Created {
                            data: enriched,
                            origin,
                        },
                        Some(_) => Change::Updated {
                            id,
                            data: enriched,
                            origin,
                        },
                    },
                    1,
                );
            }
        }
        let fresh = services.interpret(&parse(&case.modes[active].source()), &ctx);
        start(&fresh);
        drivers_run().await;
        let (live, fresh) = (painted(&drawn()), painted(&fresh));
        if live != fresh {
            return Err(format!(
                "step {i} {step:?}: the slot of mode m{active} paints {live}, a new first paint {fresh}"
            ));
        }
        for row in model.values() {
            let id = row["id"].as_string().expect("a row id is a string");
            if !fresh.to_string().contains(id) {
                return Err(format!(
                    "step {i} {step:?}: the first paint lacks {id}: {fresh}"
                ));
            }
        }
    }
    Ok(())
}

fn run_switch_case(case: &SwitchCase) -> Result<(), String> {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("test runtime")
        .block_on(run_switches(case))
}

#[test]
fn a_switched_view_mode_paints_what_its_first_paint_paints() {
    let mode = |layout, template, sort, rules| Mode {
        layout,
        template,
        sort,
        rules,
    };
    let upsert = |row, content, x| SwitchStep::Upsert { row, content, x };
    let case = |a, b, steps: &[SwitchStep]| SwitchCase {
        modes: vec![a, b],
        steps: steps.to_vec(),
    };
    let rows = [upsert(0, "b", 1.0), upsert(1, "a", 1.0)];
    let with_rows = |steps: &[SwitchStep]| [&rows[..], steps].concat();
    let found = [
        (
            "two tables, other widget, row change",
            case(
                mode("table", TEMPLATES[0], None, false),
                mode("table", TEMPLATES[1], None, false),
                &with_rows(&[SwitchStep::Click(1), upsert(0, "c", 1.0)]),
            ),
        ),
        (
            "two trees, other widget",
            case(
                mode("tree", TEMPLATES[0], None, false),
                mode("tree", TEMPLATES[2], None, false),
                &with_rows(&[SwitchStep::Click(1)]),
            ),
        ),
        (
            "two lists, other sort order",
            case(
                mode("list", TEMPLATES[0], SORTS[1], false),
                mode("list", TEMPLATES[0], SORTS[2], false),
                &with_rows(&[SwitchStep::Click(1)]),
            ),
        ),
        (
            "two lists, other rules",
            case(
                mode("list", TEMPLATES[3], None, false),
                mode("list", TEMPLATES[3], None, true),
                &with_rows(&[SwitchStep::Click(1)]),
            ),
        ),
        (
            "two lists, a template that overflows and back",
            case(
                mode("list", TEMPLATES[0], None, false),
                mode("list", TEMPLATES[4], None, false),
                &[
                    upsert(0, "a", 1e308),
                    SwitchStep::Click(1),
                    SwitchStep::Click(0),
                ],
            ),
        ),
        (
            "other layout, row change",
            case(
                mode("table", TEMPLATES[0], None, false),
                mode("tree", TEMPLATES[0], None, false),
                &with_rows(&[SwitchStep::Click(1), upsert(0, "c", 1.0)]),
            ),
        ),
        (
            "click on the active mode",
            case(
                mode("table", TEMPLATES[0], None, false),
                mode("tree", TEMPLATES[0], None, false),
                &with_rows(&[SwitchStep::Click(1), SwitchStep::Click(1)]),
            ),
        ),
    ];
    let red: Vec<String> = found
        .iter()
        .filter_map(|(name, case)| {
            let outcome = run_switch_case(case);
            eprintln!("{name}: {case:?}: {outcome:?}");
            outcome.err().map(|e| format!("{name}: {e}"))
        })
        .collect();
    assert!(red.is_empty(), "{}", red.join("\n"));

    proptest::test_runner::TestRunner::new(ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    })
    .run(&switch_case(), |case| {
        eprintln!("{case:?}");
        run_switch_case(&case).map_err(|e| {
            eprintln!("red: {e}");
            TestCaseError::fail(e)
        })
    })
    .unwrap();
}
