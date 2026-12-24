//! Undo and redo walk back and forth over every step a person typed, whether
//! the block's write authority is the Loro document or the SQL table. The step
//! holds what the authority holds; the SQL copy holds its stored form.
//!
//! @pbt kind harness
//! @pbt covers undo-typing-steps — a typed step dropped as stale because its
//!   text differs from the stored copy only by the spaces the store removes

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use holon::api::backend_engine::BackendEngine;
use holon::core::sql_operation_provider::SqlOperationProvider;
use holon::di::test_helpers::create_test_engine_with_providers;
use holon::storage::BLOCK_WRITE_TABLE;
use holon::storage::TursoSinkReader;
use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::StorageEntity;
use holon_api::UndoOutcome;
use holon_api::Value;
use holon_api::content_canonical::canonicalize_stored_content;
use holon_core::DataSource;
use holon_core::OperationProvider;
use holon_loro::LoroBlockOperations;
use holon_loro::LoroDocumentStore;
use holon_loro::LoroProjection;
use holon_turso::schema_module::SchemaModule;
use holon_turso::schema_modules::BlockSchemaModule;
use loro::Frontiers;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;
use tokio::sync::RwLock;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    Loro,
    SqlOnly,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum OtherWrite {
    Letters,
    /// Only spaces that the store removes from this kind of block.
    RemovedSpaces,
}

#[derive(Debug, Clone)]
struct Case {
    source: bool,
    base: String,
    pieces: Vec<String>,
    /// The write of another writer, and before which press of the walk (all
    /// undos, then all redos) it lands, modulo the length of the walk.
    other: Option<(OtherWrite, usize)>,
}

fn piece() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => "[a-d]",
        3 => Just(" ".to_string()),
        3 => "[a-d]{2,4} ",
        2 => " [a-d]{1,3}",
        1 => "[a-d]{1,2} [a-d]{1,2}",
        1 => Just("  ".to_string()),
        1 => Just("\t".to_string()),
        1 => Just("\n".to_string()),
        1 => Just("\n\n".to_string()),
        1 => " ?\n {0,2}[a-d]{1,3} ?",
    ]
}

fn case() -> impl Strategy<Value = Case> {
    (
        any::<bool>(),
        prop_oneof![
            Just(String::new()),
            Just("  ".to_string()),
            "[ \t]{0,2}[a-d]{1,3} ?"
        ],
        prop::collection::vec(piece(), 1..9),
        prop::option::weighted(
            0.4,
            (
                prop_oneof![Just(OtherWrite::Letters), Just(OtherWrite::RemovedSpaces)],
                0..64usize,
            ),
        ),
    )
        .prop_map(|(source, base, pieces, other)| Case {
            source,
            base,
            pieces,
            other,
        })
}

fn fixed(source: bool, base: &str, pieces: &[&str]) -> Case {
    Case {
        source,
        base: base.to_string(),
        pieces: pieces.iter().map(|p| p.to_string()).collect(),
        other: None,
    }
}

fn keys(text: &str) -> Vec<String> {
    text.chars().map(String::from).collect()
}

fn fixed_cases() -> Vec<Case> {
    let words = Case {
        source: false,
        base: String::new(),
        pieces: keys("the quick brown fox jumps"),
        other: None,
    };
    let with_other = |write, at: usize| Case {
        other: Some((write, at)),
        ..words.clone()
    };
    vec![
        words.clone(),
        fixed(false, "ab", &["cd "]),
        fixed(false, "ab", &["  ", "\t", "\n", "\n", " cd"]),
        fixed(false, "", &["  ", "ab"]),
        fixed(true, "  ab", &[" cd ", "\n", "  ab"]),
        with_other(OtherWrite::Letters, 0),
        with_other(OtherWrite::Letters, 2),
        with_other(OtherWrite::Letters, 7),
        with_other(OtherWrite::RemovedSpaces, 2),
        with_other(OtherWrite::RemovedSpaces, 7),
        Case {
            other: Some((OtherWrite::Letters, 1)),
            ..fixed(true, "  ab", &[" cd ", "ab"])
        },
    ]
}

/// What the typed text leaves in the write authority after each undo step,
/// from the grouping rule of `holon_core::undo`: typed letters run together,
/// any other character joins the run and ends it, and every other change is a
/// step of its own. A write that leaves the held text alone is no step.
struct Steps {
    texts: Vec<String>,
    run_open: bool,
}

impl Steps {
    fn wrote(&mut self, typed: &str, held: String) {
        let before = self.texts.last().expect("the base").clone();
        if held == before {
            return;
        }
        let mut added = typed.strip_prefix(before.as_str()).unwrap_or("").chars();
        let one_char = match (added.next(), added.next()) {
            (Some(c), None) => Some(c),
            _ => None,
        };
        let joins = self.run_open && one_char.is_some();
        if joins {
            *self.texts.last_mut().expect("the open run") = held;
        } else {
            self.texts.push(held);
        }
        self.run_open = one_char.is_some_and(char::is_alphanumeric);
    }
}

#[derive(Default)]
struct Counts {
    ends_with_space: AtomicUsize,
    starts_with_space: AtomicUsize,
    source_blocks: AtomicUsize,
    other_write_stops: AtomicUsize,
    other_write_passes: AtomicUsize,
    steps: AtomicUsize,
}

impl Counts {
    fn add(counter: &AtomicUsize, n: usize) {
        counter.fetch_add(n, Ordering::Relaxed);
    }

    fn print_and_require_each(&self, mode: Mode) {
        for (name, counter) in [
            ("pieces that end with a space", &self.ends_with_space),
            ("pieces that start with a space", &self.starts_with_space),
            ("source blocks", &self.source_blocks),
            (
                "writes of another writer that stop",
                &self.other_write_stops,
            ),
            (
                "writes of another writer that pass",
                &self.other_write_passes,
            ),
            ("steps", &self.steps),
        ] {
            let n = counter.load(Ordering::Relaxed);
            println!("COUNT {mode:?} {name}: {n}");
            assert!(n > 0, "{mode:?}: no {name} was drawn");
        }
    }
}

struct LoroSide {
    ops: Arc<LoroBlockOperations>,
    projection: LoroProjection,
    _dir: tempfile::TempDir,
}

struct Rig {
    engine: Arc<BackendEngine>,
    sql: Arc<SqlOperationProvider>,
    loro: Option<LoroSide>,
    blocks: AtomicUsize,
}

fn sql_provider(handle: holon::storage::turso::DbHandle) -> SqlOperationProvider {
    SqlOperationProvider::with_edge_fields(
        handle,
        BLOCK_WRITE_TABLE.to_string(),
        "block".to_string(),
        "block".to_string(),
        BlockSchemaModule.edge_fields(),
        Arc::new(holon_api::SystemClock),
    )
}

fn block() -> EntityName {
    EntityName::new("block")
}

fn params(pairs: &[(&str, &str)]) -> StorageEntity {
    pairs
        .iter()
        .map(|(k, v)| ((*k).into(), Value::String(v.to_string())))
        .collect()
}

impl Rig {
    async fn boot(mode: Mode) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(RwLock::new(LoroDocumentStore::new(
            dir.path().to_path_buf(),
        )));
        let ops = Arc::new(LoroBlockOperations::new(
            store.clone(),
            Arc::new(holon_api::SystemClock),
        ));
        let authority = ops.clone();
        let engine = create_test_engine_with_providers(":memory:".into(), move |module| {
            module.with_operation_provider_factory(move |backend| match mode {
                Mode::Loro => authority.clone() as Arc<dyn OperationProvider>,
                Mode::SqlOnly => Arc::new(sql_provider(tokio::task::block_in_place(|| {
                    backend.blocking_read().handle().clone()
                }))),
            })
        })
        .await
        .expect("engine");
        let sql = Arc::new(sql_provider(engine.db_handle().clone()));
        let loro = match mode {
            Mode::SqlOnly => None,
            Mode::Loro => {
                let (clock, views) =
                    holon_integration_tests::pbt::engine_views::start_views_engine();
                let projection = LoroProjection::new(
                    store,
                    Frontiers::default(),
                    sql.clone(),
                    Arc::new(TursoSinkReader::new(engine.db_handle().clone())),
                    dir.path().join("sidecar").join("sc.sync"),
                    holon_api::block_read_model::BlockReadModel::new(),
                    Arc::new(holon_conditions::ConditionBus::new()),
                    clock,
                    views,
                );
                projection
                    .install_doc_subscriptions()
                    .await
                    .expect("subscriptions");
                projection.arm();
                Some(LoroSide {
                    ops,
                    projection,
                    _dir: dir,
                })
            }
        };
        Self {
            engine,
            sql,
            loro,
            blocks: AtomicUsize::new(0),
        }
    }

    async fn project(&self) {
        if let Some(loro) = &self.loro {
            loro.projection.project().await.expect("projection pass");
        }
    }

    async fn type_text(&self, id: &str, text: &str) {
        self.engine
            .execute_operation(
                &block(),
                "set_field",
                params(&[("id", id), ("field", "content"), ("value", text)]),
                OpOrigin::User,
            )
            .await
            .unwrap_or_else(|e| panic!("type {text:?}: {e:#}"));
        self.project().await;
    }

    /// A write to the authority that the undo history does not see.
    async fn write_beside(&self, id: &str, text: &str) {
        let write = params(&[("id", id), ("field", "content"), ("value", text)]);
        match &self.loro {
            Some(loro) => {
                loro.ops
                    .execute_operation(&block(), "set_field", write)
                    .await
            }
            None => {
                self.sql
                    .execute_operation(&block(), "set_field", write)
                    .await
            }
        }
        .unwrap_or_else(|e| panic!("another writer writes {text:?}: {e}"));
        self.project().await;
    }

    async fn stored(&self, id: &str) -> String {
        let rows = self
            .engine
            .db_handle()
            .query(
                &format!("SELECT content FROM {BLOCK_WRITE_TABLE} WHERE id = '{id}'"),
                Default::default(),
            )
            .await
            .expect("read the row");
        rows[0]["content"].as_string().expect("text").to_string()
    }

    async fn held(&self, id: &str) -> String {
        match &self.loro {
            Some(loro) => {
                loro.ops
                    .get_by_id(id)
                    .await
                    .expect("read the document")
                    .expect("the block")
                    .content
            }
            None => self.stored(id).await,
        }
    }

    async fn check(&self, case: &Case, counts: &Counts) -> Result<(), TestCaseError> {
        let id = format!(
            "block:typed-{}",
            self.blocks.fetch_add(1, Ordering::Relaxed)
        );
        let kind = if case.source { "source" } else { "text" };
        self.engine
            .execute_operation(
                &block(),
                "create",
                params(&[
                    ("id", &id),
                    ("parent_id", "sentinel:no_parent"),
                    ("content", &case.base),
                    ("content_type", kind),
                ]),
                OpOrigin::User,
            )
            .await
            .unwrap_or_else(|e| panic!("create: {e:#}"));
        self.project().await;

        let form = |text: &str| canonicalize_stored_content(text, case.source);
        let authority_form = |text: &str| match self.loro {
            Some(_) => text.to_string(),
            None => form(text),
        };
        let mut steps = Steps {
            texts: vec![authority_form(&case.base)],
            run_open: false,
        };
        let mut typed = case.base.clone();
        for piece in &case.pieces {
            typed.push_str(piece);
            self.type_text(&id, &typed).await;
            steps.wrote(&typed, authority_form(&typed));
            prop_assert_eq!(self.held(&id).await, authority_form(&typed), "typed, held");
            prop_assert_eq!(self.stored(&id).await, form(&typed), "typed, stored");
        }
        let ending = |c: char| c == ' ';
        Counts::add(
            &counts.ends_with_space,
            case.pieces.iter().filter(|p| p.ends_with(ending)).count(),
        );
        Counts::add(
            &counts.starts_with_space,
            case.pieces.iter().filter(|p| p.starts_with(ending)).count(),
        );
        Counts::add(&counts.source_blocks, usize::from(case.source));

        let n = steps.texts.len() - 1;
        Counts::add(&counts.steps, n);
        let walk = (0..n)
            .rev()
            .map(|to| ("undo", to))
            .chain((1..=n).map(|to| ("redo", to)));
        let other = case
            .other
            .filter(|_| n > 0)
            .map(|(write, at)| (write, at % (2 * n)));
        for (press, (way, to)) in walk.enumerate() {
            if let Some((write, _)) = other.filter(|(_, at)| *at == press) {
                let now = self.held(&id).await;
                let beside = match write {
                    OtherWrite::Letters => format!("z{now}"),
                    OtherWrite::RemovedSpaces if case.source => format!("{now} "),
                    OtherWrite::RemovedSpaces => format!(" {now} "),
                };
                self.write_beside(&id, &beside).await;
                if write == OtherWrite::Letters {
                    let outcome = self.press(way).await;
                    prop_assert!(
                        matches!(outcome, UndoOutcome::StaleDropped { .. }),
                        "press {press} ({way}) after another writer's {beside:?}: {outcome:?}"
                    );
                    prop_assert_eq!(self.held(&id).await, authority_form(&beside));
                    prop_assert_eq!(self.stored(&id).await, form(&beside));
                    Counts::add(&counts.other_write_stops, 1);
                    return Ok(());
                }
                Counts::add(&counts.other_write_passes, 1);
            }
            let outcome = self.press(way).await;
            let want = &steps.texts[to];
            prop_assert_eq!(&outcome, &UndoOutcome::Applied, "press {} ({})", press, way);
            prop_assert_eq!(&self.held(&id).await, want, "press {} ({})", press, way);
            prop_assert_eq!(
                self.stored(&id).await,
                form(want),
                "press {} ({})",
                press,
                way
            );
        }
        Ok(())
    }

    async fn press(&self, way: &str) -> UndoOutcome {
        let outcome = match way {
            "undo" => self.engine.undo().await,
            _ => self.engine.redo().await,
        }
        .unwrap_or_else(|e| panic!("{way}: {e:#}"));
        self.project().await;
        outcome
    }
}

fn every_step_comes_back(mode: Mode) {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let rig = rt.block_on(Rig::boot(mode));
    let counts = Counts::default();
    let failed: Vec<String> = fixed_cases()
        .iter()
        .filter_map(|case| {
            let failure = rt.block_on(rig.check(case, &counts)).err()?;
            Some(format!("{case:?}\n    {failure}"))
        })
        .collect();
    assert!(
        failed.is_empty(),
        "{mode:?}: {} fixed cases are red:\n{}",
        failed.len(),
        failed.join("\n")
    );
    let mut runner = TestRunner::new(Config {
        cases: 96,
        failure_persistence: None,
        ..Config::default()
    });
    if let Err(e) = runner.run(&case(), |case| rt.block_on(rig.check(&case, &counts))) {
        panic!("{mode:?}: {e}");
    }
    counts.print_and_require_each(mode);
}

#[test]
fn every_typed_step_comes_back_with_loro() {
    every_step_comes_back(Mode::Loro);
}

#[test]
fn every_typed_step_comes_back_without_loro() {
    every_step_comes_back(Mode::SqlOnly);
}
