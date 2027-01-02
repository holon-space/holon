//! Undo and redo walk back and forth over every step a person typed, whether
//! the block's write authority is the Loro document or the SQL table. The step
//! holds what the authority holds; the SQL copy holds its stored form.
//!
//! @pbt kind harness
//! @pbt covers undo-typing-steps — a typed step dropped as stale because its
//!   text differs from the stored copy only by the spaces the store removes
//! @pbt covers undo-step-per-place — one undo that takes back the letters of
//!   two places of a line
//! @pbt covers stored-form-by-kind — a text stored in the form of another
//!   kind than the one its block has after the update

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use holon::api::backend_engine::BackendEngine;
use holon::core::sql_operation_provider::SqlOperationProvider;
use holon::di::test_helpers::create_test_engine_with_providers;
use holon::storage::BLOCK_WRITE_TABLE;
use holon::storage::TursoSinkReader;
use holon_api::BEFORE_TEXT_PARAM;
use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::StorageEntity;
use holon_api::UndoOutcome;
use holon_api::Value;
use holon_api::content_canonical::canonicalize_stored_content;
use holon_core::DataSource;
use holon_core::OperationProvider;
use holon_integration_tests::pbt::action_actor_state::TypingRun;
use holon_integration_tests::pbt::action_actor_state::typed_step;
use holon_loro::LoroBlockOperations;
use holon_loro::LoroDocumentStore;
use holon_loro::LoroProjection;
use holon_pbt_core::part_runner::part_runner;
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

fn case(mode: Mode, writer: Option<OtherWrite>) -> BoxedStrategy<Case> {
    let word = "[ \t]{0,2}[a-d]{1,3} ?";
    // [`Rig::check`] leaves the other writer out of a blank text in Loro.
    let base = if mode == Mode::Loro && writer.is_some() {
        word.boxed()
    } else {
        prop_oneof![Just(String::new()), Just("  ".to_string()), word].boxed()
    };
    (
        any::<bool>(),
        base,
        prop::collection::vec(piece(), 1..9),
        0..64usize,
    )
        .prop_map(move |(source, base, pieces, at)| Case {
            source,
            base,
            pieces,
            other: writer.map(|write| (write, at)),
        })
        .boxed()
}

fn part_of(cases: u32, part: usize) -> TestRunner {
    let config = Config {
        cases,
        failure_persistence: None,
        ..Config::default()
    };
    part_runner(config, part)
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
        base: "ab".to_string(),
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
        // The other writer types the space of the step that redo brings back.
        Case {
            other: Some((OtherWrite::RemovedSpaces, 1)),
            ..fixed(true, "ab", &[" "])
        },
        Case {
            other: Some((OtherWrite::Letters, 1)),
            ..fixed(true, "  ab", &[" cd ", "ab"])
        },
    ]
}

/// What the typed text leaves in the write authority after each undo step. A
/// write that leaves the held text alone is no step.
struct Steps {
    texts: Vec<String>,
    open: Option<TypingRun>,
}

impl Steps {
    fn wrote(&mut self, typed: &str, held: String) {
        let before = self.texts.last().expect("the base").clone();
        if held == before {
            return;
        }
        let (joins, open) = typed_step(self.open.as_ref(), &before, typed);
        if joins {
            *self.texts.last_mut().expect("the open run") = held;
        } else {
            self.texts.push(held);
        }
        self.open = open;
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

    fn print_and_require_each(&self, mode: Mode, writer: Option<OtherWrite>) {
        for (name, counter) in [
            ("pieces that end with a space", &self.ends_with_space),
            ("pieces that start with a space", &self.starts_with_space),
            ("source blocks", &self.source_blocks),
            ("steps", &self.steps),
        ] {
            let n = counter.load(Ordering::Relaxed);
            println!("COUNT {mode:?} {writer:?} {name}: {n}");
            assert!(n > 0, "{mode:?} {writer:?}: no {name} was drawn");
        }
        let stops = mode == Mode::SqlOnly && writer == Some(OtherWrite::Letters);
        for (name, counter, wanted) in [
            ("stop", &self.other_write_stops, stops),
            ("pass", &self.other_write_passes, writer.is_some() && !stops),
        ] {
            let n = counter.load(Ordering::Relaxed);
            println!("COUNT {mode:?} {writer:?} writes of another writer that {name}: {n}");
            assert_eq!(n > 0, wanted, "{mode:?} {writer:?}: {n} {name}");
        }
    }
}

struct LoroSide {
    ops: Arc<LoroBlockOperations>,
    projection: LoroProjection,
    _dir: tempfile::TempDir,
}

/// The page that holds every typed block.
const HOME: &str = "block:typed-home";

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
        let rig = Self {
            engine,
            sql,
            loro,
            blocks: AtomicUsize::new(0),
        };
        let mut home = params(&[
            ("id", HOME),
            ("parent_id", "sentinel:no_parent"),
            ("content", "Home"),
        ]);
        home.insert("tags".into(), Value::Array(vec!["Page".into()]));
        rig.engine
            .execute_operation(&block(), "create", home, OpOrigin::Sync)
            .await
            .expect("the page of the typed blocks");
        rig.project().await;
        rig
    }

    async fn project(&self) {
        if let Some(loro) = &self.loro {
            loro.projection.project().await.expect("projection pass");
        }
    }

    async fn type_text(&self, id: &str, before: &str, text: &str) {
        self.engine
            .execute_operation(
                &block(),
                "set_field",
                params(&[
                    ("id", id),
                    ("field", "content"),
                    ("value", text),
                    (BEFORE_TEXT_PARAM, before),
                ]),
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
        self.column(id, "content").await
    }

    async fn stored_kind(&self, id: &str) -> String {
        self.column(id, "content_type").await
    }

    async fn column(&self, id: &str, name: &str) -> String {
        let rows = self
            .engine
            .db_handle()
            .query(
                &format!("SELECT {name} FROM {BLOCK_WRITE_TABLE} WHERE id = '{id}'"),
                Default::default(),
            )
            .await
            .expect("read the row");
        rows[0][name].as_string().expect("text").to_string()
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

    async fn new_block(&self, kind: &str, base: &str) -> String {
        let id = format!(
            "block:typed-{}",
            self.blocks.fetch_add(1, Ordering::Relaxed)
        );
        self.engine
            .execute_operation(
                &block(),
                "create",
                params(&[
                    ("id", &id),
                    ("parent_id", HOME),
                    ("content", base),
                    ("content_type", kind),
                ]),
                OpOrigin::User,
            )
            .await
            .unwrap_or_else(|e| panic!("create: {e:#}"));
        self.project().await;
        id
    }

    async fn check(&self, case: &Case, counts: &Counts) -> Result<(), TestCaseError> {
        let kind = if case.source { "source" } else { "text" };
        let id = self.new_block(kind, &case.base).await;

        let form = |text: &str| canonicalize_stored_content(text, case.source);
        let authority_form = |text: &str| match self.loro {
            Some(_) => text.to_string(),
            None => form(text),
        };
        let mut steps = Steps {
            texts: vec![authority_form(&case.base)],
            open: None,
        };
        let mut typed = case.base.clone();
        for piece in &case.pieces {
            let before = typed.clone();
            typed.push_str(piece);
            self.type_text(&id, &before, &typed).await;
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
            // Without a letter between them, the letters or spaces of two
            // writers have no fixed order.
            .filter(|_| n > 0 && (self.loro.is_none() || !case.base.trim().is_empty()))
            .map(|(write, at)| (write, at % (2 * n)));
        let mut text_now = steps.texts[n].clone();
        // With Loro a press moves only the person's letters, and the other
        // writer's stay around them.
        let mut around = ("", "");
        for (press, (way, to)) in walk.enumerate() {
            if let Some((write, _)) = other.filter(|(_, at)| *at == press) {
                let now = self.held(&id).await;
                let (front, back) = match write {
                    OtherWrite::Letters => ("z", ""),
                    // Behind the typed text a redo can land on either side.
                    OtherWrite::RemovedSpaces if self.loro.is_some() => (" ", ""),
                    OtherWrite::RemovedSpaces if case.source => ("", " "),
                    OtherWrite::RemovedSpaces => (" ", " "),
                };
                let beside = format!("{front}{now}{back}");
                self.write_beside(&id, &beside).await;
                text_now = authority_form(&beside);
                if self.loro.is_some() {
                    around = (front, back);
                } else if write == OtherWrite::Letters {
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
            let want = &format!("{}{}{}", around.0, steps.texts[to], around.1);
            // The other writer's spaces can be the very text of this step.
            let expected = if text_now == *want {
                UndoOutcome::NoChange
            } else {
                UndoOutcome::Applied
            };
            let outcome = self.press(way).await;
            prop_assert_eq!(&outcome, &expected, "press {} ({})", press, way);
            prop_assert_eq!(&self.held(&id).await, want, "press {} ({})", press, way);
            text_now = want.clone();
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

fn fixed_steps_come_back(mode: Mode) {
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
}

fn drawn_steps_come_back(mode: Mode, writer: Option<OtherWrite>, part: usize) {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let rig = rt.block_on(Rig::boot(mode));
    let counts = Counts::default();
    let drawn = part_of(24, part).run(&case(mode, writer), |case| {
        rt.block_on(rig.check(&case, &counts))
    });
    if let Err(e) = drawn {
        panic!("{mode:?}: {e}");
    }
    counts.print_and_require_each(mode, writer);
}

/// One update of a block: a new kind, a new text, or both.
#[derive(Debug, Clone)]
struct Update {
    kind_changes: bool,
    text: Option<String>,
}

#[derive(Debug, Clone)]
struct UpdateCase {
    source: bool,
    base: String,
    updates: Vec<Update>,
}

fn block_text() -> impl Strategy<Value = String> {
    prop::collection::vec("[ \t]{0,2}[a-d]{0,2} ?", 1..4).prop_map(|lines| lines.join("\n"))
}

fn update_case() -> impl Strategy<Value = UpdateCase> {
    let update = prop_oneof![Just((true, false)), Just((false, true)), Just((true, true)),]
        .prop_flat_map(|(kind_changes, text_changes)| {
            block_text().prop_map(move |text| Update {
                kind_changes,
                text: text_changes.then_some(text),
            })
        });
    (
        any::<bool>(),
        block_text(),
        prop::collection::vec(update, 1..6),
    )
        .prop_map(|(source, base, updates)| UpdateCase {
            source,
            base,
            updates,
        })
}

fn fixed_update_cases() -> Vec<UpdateCase> {
    let one = |source, base: &str, kind_changes, text: Option<&str>| UpdateCase {
        source,
        base: base.to_string(),
        updates: vec![Update {
            kind_changes,
            text: text.map(str::to_string),
        }],
    };
    vec![
        one(true, "if x:\n    y", false, Some("  if x:\n      y")),
        one(false, "ab", false, Some("  ab")),
        one(false, "  ab", true, None),
        one(true, "  ab", true, None),
        one(false, "ab", true, Some("  cd")),
        one(true, "ab", true, Some("  cd")),
    ]
}

impl Rig {
    async fn update(&self, id: &str, fields: &[(&str, &str)]) {
        let mut write = params(fields);
        write.insert("id".into(), Value::String(id.to_string()));
        if self.loro.is_some() {
            write.insert(
                "parent_id".into(),
                Value::String("sentinel:no_parent".into()),
            );
        }
        let authority: &dyn OperationProvider = match &self.loro {
            Some(loro) => loro.ops.as_ref(),
            None => self.sql.as_ref(),
        };
        authority
            .execute_operation(&block(), "update", write)
            .await
            .unwrap_or_else(|e| panic!("update {fields:?}: {e}"));
        self.project().await;
    }

    async fn check_updates(
        &self,
        case: &UpdateCase,
        counts: &[AtomicUsize; 3],
    ) -> Result<(), TestCaseError> {
        let kind = |source| if source { "source" } else { "text" };
        let id = self.new_block(kind(case.source), &case.base).await;
        let mut source = case.source;
        let mut held = case.base.clone();
        for (n, update) in case.updates.iter().enumerate() {
            source ^= update.kind_changes;
            if let Some(text) = &update.text {
                held = text.clone();
            }
            if update.kind_changes {
                self.update(&id, &[("content_type", kind(source)), ("content", &held)])
                    .await;
            } else if self.loro.is_some() {
                // The authority's "update" writes the whole block, so a text
                // alone goes through its `set_field`.
                self.write_beside(&id, &held).await;
            } else {
                self.update(&id, &[("content", &held)]).await;
            }
            let form = canonicalize_stored_content(&held, source);
            if self.loro.is_none() {
                held = form.clone();
            }
            prop_assert_eq!(&self.held(&id).await, &held, "update {}, held", n);
            prop_assert_eq!(self.stored(&id).await, form, "update {}, stored", n);
            prop_assert_eq!(
                self.stored_kind(&id).await,
                kind(source),
                "update {}, kind",
                n
            );
            let which = match (update.kind_changes, &update.text) {
                (true, None) => 0,
                (false, _) => 1,
                (true, Some(_)) => 2,
            };
            Counts::add(&counts[which], 1);
        }
        Ok(())
    }
}

fn each_text_is_stored_by_its_kind(mode: Mode) {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let rig = rt.block_on(Rig::boot(mode));
    let counts = [const { AtomicUsize::new(0) }; 3];
    let failed: Vec<String> = fixed_update_cases()
        .iter()
        .filter_map(|case| {
            let failure = rt.block_on(rig.check_updates(case, &counts)).err()?;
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
        cases: 64,
        failure_persistence: None,
        ..Config::default()
    });
    if let Err(e) = runner.run(&update_case(), |case| {
        rt.block_on(rig.check_updates(&case, &counts))
    }) {
        panic!("{mode:?}: {e}");
    }
    for (name, counter) in ["kind only", "text only", "kind and text"]
        .iter()
        .zip(&counts)
    {
        let n = counter.load(Ordering::Relaxed);
        println!("COUNT {mode:?} updates of {name}: {n}");
        assert!(n > 0, "{mode:?}: no update of {name} was drawn");
    }
}

#[test]
fn each_text_is_stored_by_its_kind_with_loro() {
    each_text_is_stored_by_its_kind(Mode::Loro);
}

#[test]
fn each_text_is_stored_by_its_kind_without_loro() {
    each_text_is_stored_by_its_kind(Mode::SqlOnly);
}

/// Letters typed key by key at a place, some of them deleted again and typed
/// on, then one write at a place of its own.
#[derive(Debug, Clone)]
struct Round {
    typed: String,
    at: usize,
    deleted: usize,
    typed_on: String,
    then: Then,
    to: usize,
}

#[derive(Debug, Clone)]
enum Then {
    /// A paste, or keys that share a write.
    Insert(String),
    /// Two characters give way to others, as an autocorrection does it.
    Replace(String),
}

fn round() -> impl Strategy<Value = Round> {
    let then = prop_oneof![
        4 => "[A-Z0-9]{1,8}".prop_map(Then::Insert),
        1 => "[A-Z0-9]{1,4} [A-Z]{1,3}".prop_map(Then::Insert),
        1 => "[A-Z0-9]{2,3}".prop_map(Then::Replace),
    ];
    let deleted = prop_oneof![2 => Just(0), 1 => 1..4usize];
    (
        "[a-z0-9]{1,8}",
        0..60usize,
        deleted,
        "[a-z]{0,2}",
        then,
        0..60usize,
    )
        .prop_map(|(typed, at, deleted, typed_on, then, to)| Round {
            typed,
            at,
            deleted,
            typed_on,
            then,
            to,
        })
}

/// The text after each write of `rounds`, the base first. Every write leaves
/// more than the base, so the walk meets the base only at its end.
fn texts_of(base: &str, rounds: &[Round]) -> Vec<String> {
    let mut texts = vec![base.to_string()];
    let mut write = |change: &dyn Fn(&mut String)| {
        let mut text = texts.last().expect("the base").clone();
        change(&mut text);
        let len = text.len();
        texts.push(text);
        len
    };
    let mut len = base.len();
    for round in rounds {
        let mut caret = round.at % (len + 1);
        for key in round.typed.chars() {
            write(&|t| t.insert(caret, key));
            caret += 1;
        }
        for _ in 0..round.deleted.min(round.typed.len() - 1) {
            caret -= 1;
            write(&|t| {
                t.remove(caret);
            });
        }
        for key in round.typed_on.chars() {
            write(&|t| t.insert(caret, key));
            caret += 1;
        }
        len = write(&|t| match &round.then {
            Then::Insert(text) => t.insert_str(round.to % (t.len() + 1), text),
            Then::Replace(text) => {
                let at = round.to % (t.len() - 1);
                t.replace_range(at..at + 2, text);
            }
        });
    }
    texts
}

/// Every place where an insert that makes `after` of `before` can start.
fn insert_starts(before: &str, after: &str) -> Vec<usize> {
    let Some(added) = after.len().checked_sub(before.len()).filter(|n| *n > 0) else {
        return Vec::new();
    };
    (0..=before.len())
        .filter(|at| after[..*at] == before[..*at] && after[at + added..] == before[*at..])
        .collect()
}

/// Whether one undo may take back both writes: `b -> c` goes on where `a -> b`
/// ended, or both delete.
fn may_share_a_step(a: &str, b: &str, c: &str) -> bool {
    if b.len() < a.len() && c.len() < b.len() {
        return true;
    }
    let behind = insert_starts(b, c);
    insert_starts(a, b)
        .iter()
        .any(|start| behind.contains(&(start + b.len() - a.len())))
}

fn fixed_rounds() -> Vec<(&'static str, Round)> {
    let round = |typed: &str, deleted, typed_on: &str, then, to| Round {
        typed: typed.to_string(),
        at: 4,
        deleted,
        typed_on: typed_on.to_string(),
        then,
        to,
    };
    let insert = |t: &str| Then::Insert(t.to_string());
    vec![
        (
            "paste in front of the line",
            round("hello", 0, "", insert("ABC"), 0),
        ),
        (
            "paste in front of the word",
            round("hello", 0, "", insert("ABC"), 4),
        ),
        (
            "paste behind the word",
            round("hello", 0, "", insert("ABC"), 9),
        ),
        (
            "click into the word, one key",
            round("hello", 0, "", insert("X"), 6),
        ),
        (
            "Backspace at the end, typing on",
            round("hello", 2, "y", insert("X"), 0),
        ),
        (
            "autocorrection adds a letter",
            round("helo", 0, "", insert("l"), 6),
        ),
        (
            "autocorrection replaces letters",
            round("teh", 0, "", Then::Replace("he".to_string()), 5),
        ),
        (
            "input method completes the word",
            round("he", 0, "", insert("llo"), 6),
        ),
    ]
}

impl Rig {
    async fn check_places(
        &self,
        source: bool,
        base: &str,
        rounds: &[Round],
        presses: &[bool],
        borders: &AtomicUsize,
    ) -> Result<Vec<String>, TestCaseError> {
        let kind = if source { "source" } else { "text" };
        let id = self.new_block(kind, base).await;
        let texts = texts_of(base, rounds);
        for pair in texts.windows(2) {
            self.type_text(&id, &pair[0], &pair[1]).await;
            prop_assert_eq!(&self.held(&id).await, &pair[1], "typed");
        }
        let mut undone: Vec<String> = Vec::new();
        let redo_all = std::iter::repeat_n(false, texts.len());
        let undo_all = std::iter::repeat_n(true, texts.len());
        for undo in presses.iter().copied().chain(redo_all).chain(undo_all) {
            let now = self.held(&id).await;
            if undo && now != base {
                prop_assert_eq!(self.press("undo").await, UndoOutcome::Applied);
                prop_assert_ne!(&self.held(&id).await, &now, "an undo changes the text");
                undone.push(now);
            } else if !undo && let Some(want) = undone.pop() {
                prop_assert_eq!(self.press("redo").await, UndoOutcome::Applied);
                prop_assert_eq!(&self.held(&id).await, &want, "redo");
            }
        }
        prop_assert_eq!(&self.held(&id).await, base, "all undone");
        let seen = undone;
        prop_assert_eq!(seen.first(), texts.last(), "the redos brought all back");
        for three in texts.windows(3) {
            if may_share_a_step(&three[0], &three[1], &three[2]) {
                continue;
            }
            Counts::add(borders, 1);
            prop_assert!(
                seen.contains(&three[1]),
                "one undo took back the writes of two places: {:?} was typed, then {:?}; the undos showed {:?}",
                three[1],
                three[2],
                seen
            );
        }
        Ok(seen)
    }
}

fn fixed_places_have_their_own_step(mode: Mode) {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let rig = rt.block_on(Rig::boot(mode));
    let borders = AtomicUsize::new(0);
    let mut failed = Vec::new();
    for (name, round) in fixed_rounds() {
        match rt.block_on(rig.check_places(false, "one.", &[round], &[true, false], &borders)) {
            Ok(seen) => println!("STEPS {mode:?} {name}: {seen:?}"),
            Err(e) => failed.push(format!("{name}\n    {e}")),
        }
    }
    assert!(
        failed.is_empty(),
        "{mode:?}: {} reds:\n{}",
        failed.len(),
        failed.join("\n")
    );
}

fn drawn_places_have_their_own_step(mode: Mode, part: usize) {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let rig = rt.block_on(Rig::boot(mode));
    let borders = AtomicUsize::new(0);
    let case = (
        any::<bool>(),
        "[a-z]{1,4}[.]([a-z ]{0,5}[a-z])?",
        prop::collection::vec(round(), 1..4),
        prop::collection::vec(any::<bool>(), 0..14),
    );
    let drawn = part_of(12, part).run(&case, |(source, base, rounds, presses)| {
        rt.block_on(rig.check_places(source, &base, &rounds, &presses, &borders))
            .map(drop)
    });
    if let Err(e) = drawn {
        panic!("{mode:?}: {e}");
    }
    let n = borders.load(Ordering::Relaxed);
    println!("COUNT {mode:?} writes that need a step of their own: {n}");
    assert!(n > 0, "{mode:?}: no write at another place was drawn");
}

/// One test per part, so that each stays far below the time limit of a test.
/// A part writes at most 24 blocks into one store: a fault that needs more of
/// them in one process is not seen here.
macro_rules! parts {
    ($mode:expr, $($test:ident => $run:ident($($arg:expr),*);)*) => {
        $(
            #[test]
            fn $test() {
                $run($mode, $($arg),*);
            }
        )*
    };
    ($mode:expr) => {
        parts! { $mode,
            every_typed_step_comes_back_fixed => fixed_steps_come_back();
            every_typed_step_comes_back_alone_1 => drawn_steps_come_back(None, 0);
            every_typed_step_comes_back_alone_2 => drawn_steps_come_back(None, 1);
            every_typed_step_comes_back_beside_letters
                => drawn_steps_come_back(Some(OtherWrite::Letters), 2);
            every_typed_step_comes_back_beside_removed_spaces
                => drawn_steps_come_back(Some(OtherWrite::RemovedSpaces), 3);
            undo_of_typing_keeps_the_letters_of_another_place_fixed
                => fixed_places_have_their_own_step();
            undo_of_typing_keeps_the_letters_of_another_place_1
                => drawn_places_have_their_own_step(0);
            undo_of_typing_keeps_the_letters_of_another_place_2
                => drawn_places_have_their_own_step(1);
            undo_of_typing_keeps_the_letters_of_another_place_3
                => drawn_places_have_their_own_step(2);
            undo_of_typing_keeps_the_letters_of_another_place_4
                => drawn_places_have_their_own_step(3);
            undo_of_typing_keeps_the_letters_of_another_place_5
                => drawn_places_have_their_own_step(4);
            undo_of_typing_keeps_the_letters_of_another_place_6
                => drawn_places_have_their_own_step(5);
            undo_of_typing_keeps_the_letters_of_another_place_7
                => drawn_places_have_their_own_step(6);
            undo_of_typing_keeps_the_letters_of_another_place_8
                => drawn_places_have_their_own_step(7);
        }
    };
}

mod with_loro {
    use super::*;

    parts!(Mode::Loro);
}

mod without_loro {
    use super::*;

    parts!(Mode::SqlOnly);
}
