#![cfg(feature = "pbt")]
//! Undo and redo pressed right behind an edit, and behind each other. Before a
//! replay the engine checks that the block still holds what the step wrote.
//! Read from a projection that has not caught up, that check takes the
//! person's own edit for a foreign one and drops the step.
//!
//! ## Why this module holds exactly ONE test
//!
//! Same reason as `projector_lag_lock.rs`: the lag is a process-global
//! environment variable read by the projector on every pass.
//!
//! @pbt kind harness
//! @pbt covers undo-checks-the-write-authority — an undo or redo pressed
//!   before the projection holds the edit is applied

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;

use holon_api::EntityName;
use holon_api::UndoOutcome;
use holon_api::Value;
use holon_api::content_canonical::canonicalize_stored_content;
use holon_integration_tests::TestEnvironment;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

/// Far wider than the race needs; the point is determinism, not calibration.
const LAG_MS: &str = "600";

const VAULT_FILE: &str = "#+TITLE: Undo Lag
#+ID: undo-lag
* Near
:PROPERTIES:
:ID: undo-lag-near
:END:
** Text
:PROPERTIES:
:ID: undo-lag-text
:END:
#+BEGIN_SRC python :id undo-lag-source
print()
#+END_SRC
* Far
:PROPERTIES:
:ID: undo-lag-far
:END:
";

const TEXT: &str = "block:undo-lag-text";
const SOURCE: &str = "block:undo-lag-source";
const PARENTS: [&str; 2] = ["block:undo-lag-near", "block:undo-lag-far"];

/// Left out: a delete; a write with the text before the edit, whose step has no
/// text to check; and a move to the parent the block already has, which makes
/// no undo step.
#[derive(Debug, Clone)]
enum Edit {
    Write { source: bool, text: String },
    MoveToOtherParent,
    Create { text: String },
}

fn edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        3 => (any::<bool>(), " ?[a-d]{2,5} ?").prop_map(|(source, text)| Edit::Write { source, text }),
        1 => Just(Edit::MoveToOtherParent),
        1 => "[a-d]{2,5}".prop_map(|text| Edit::Create { text }),
    ]
}

/// Text and parent of each block of the test.
type Rows = BTreeMap<String, (String, String)>;

struct World {
    app: TestEnvironment,
    created: std::cell::Cell<usize>,
    far: std::cell::Cell<bool>,
}

impl World {
    async fn rows(&self) -> Rows {
        self.app.settle().await;
        self.app
            .query_sql(
                "SELECT id, content, parent_id FROM block_raw WHERE id LIKE 'block:undo-lag-%'",
            )
            .await
            .expect("read the projection")
            .into_iter()
            .map(|row| {
                let text = |c: &str| row[c].as_string().expect("a text column").to_string();
                (text("id"), (text("content"), text("parent_id")))
            })
            .collect()
    }

    async fn apply(&self, edit: &Edit) {
        let created;
        let (op, params) = match edit {
            Edit::Write { source, text } => (
                "set_field",
                vec![
                    ("id", if *source { SOURCE } else { TEXT }),
                    ("field", "content"),
                    ("value", text),
                ],
            ),
            Edit::MoveToOtherParent => {
                self.far.set(!self.far.get());
                (
                    "move_block",
                    vec![
                        ("id", TEXT),
                        ("parent_id", PARENTS[usize::from(self.far.get())]),
                    ],
                )
            }
            Edit::Create { text } => {
                created = format!("block:undo-lag-new-{}", self.created.get());
                self.created.set(self.created.get() + 1);
                (
                    "create",
                    vec![
                        ("id", created.as_str()),
                        ("parent_id", PARENTS[1]),
                        ("content", text),
                    ],
                )
            }
        };
        let params: HashMap<String, Value> = params
            .into_iter()
            .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
            .collect();
        self.app
            .session_arc()
            .execute_operation(&EntityName::new("block"), op, params)
            .await
            .unwrap_or_else(|e| panic!("{edit:?}: {e:#}"));
    }

    /// Press until nothing is left, with no wait between two presses.
    async fn press_all(&self, redo: bool) -> Result<usize, TestCaseError> {
        let session = self.app.session_arc();
        for pressed in 0.. {
            let outcome = match redo {
                true => session.redo().await,
                false => session.undo().await,
            }
            .expect("undo or redo");
            match outcome {
                UndoOutcome::Applied => {}
                UndoOutcome::Empty => return Ok(pressed),
                other => prop_assert!(false, "redo {redo}, press {pressed}: {other:?}"),
            }
        }
        unreachable!()
    }

    async fn check(&self, edits: &[Edit]) -> Result<(), TestCaseError> {
        let before = self.rows().await;
        self.far.set(false);
        for edit in edits {
            self.apply(edit).await;
        }
        let undone = self.press_all(false).await?;
        prop_assert_eq!(&self.rows().await, &before, "all undone");
        let redone = self.press_all(true).await?;
        prop_assert_eq!(redone, undone);
        let after = self.rows().await;
        if let Some(Edit::Write { source, text }) =
            edits.iter().rfind(|e| matches!(e, Edit::Write { .. }))
        {
            prop_assert_eq!(
                &after[if *source { SOURCE } else { TEXT }].0,
                &canonicalize_stored_content(text, *source),
                "redone"
            );
        }
        self.press_all(false).await?;
        prop_assert_eq!(&self.rows().await, &before, "undone again");
        Ok(())
    }
}

#[test]
fn undo_and_redo_right_behind_an_edit_are_applied() {
    // SAFETY: single-threaded test entry, before any engine, runtime or
    // projector task exists, and this module holds no other test.
    unsafe { std::env::set_var("HOLON_TEST_PROJECTOR_LAG_MS", LAG_MS) };
    let rt = Arc::new(tokio::runtime::Runtime::new().expect("build runtime"));
    let world = rt.block_on(async {
        let app = TestEnvironment::new(rt.clone()).expect("TestEnvironment::new");
        app.write_org_file("undo-lag.org", VAULT_FILE)
            .await
            .expect("write the vault file");
        app.set_enable_loro(true);
        app.start_app(true).await.expect("start_app");
        World {
            app,
            created: Default::default(),
            far: Default::default(),
        }
    });
    let write = |source, text: &str| Edit::Write {
        source,
        text: text.to_string(),
    };

    rt.block_on(async {
        let before = world.rows().await;
        world.apply(&write(false, "lagging")).await;
        let row = world
            .app
            .query_sql(&format!(
                "SELECT content FROM block_raw WHERE id = '{TEXT}'"
            ))
            .await
            .expect("read the projection");
        assert_eq!(
            row[0]["content"].as_string(),
            Some(before[TEXT].0.as_str()),
            "the projection holds the edit already, so this run does not exercise the lag"
        );
        world.press_all(false).await.expect("undo");
    });

    for case in [
        vec![write(false, "ab")],
        vec![write(true, "ab")],
        vec![write(false, "ab "), write(false, " cd")],
        vec![write(true, "ab "), write(true, " cd")],
        vec![Edit::MoveToOtherParent],
        vec![Edit::Create { text: "ab".into() }],
    ] {
        rt.block_on(world.check(&case))
            .unwrap_or_else(|e| panic!("{case:?}\n{e}"));
    }
    TestRunner::new(Config {
        cases: 8,
        // A red case leaves its steps on the shared stack, so a shrunk case
        // would lie.
        max_shrink_iters: 0,
        failure_persistence: None,
        ..Config::default()
    })
    .run(&prop::collection::vec(edit(), 1..5), |edits| {
        rt.block_on(world.check(&edits))
    })
    .unwrap_or_else(|e| panic!("{e}"));
}
