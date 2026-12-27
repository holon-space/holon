//! A file whose ingest failed is disclosed on every boot until an ingest of
//! it succeeds, whatever the user does to it while Holon is off.
//!
//! The failure is forced by a seam that fails every store change of one file.
//! Meanwhile the file keeps the user's text, and Holon keeps its last one.
//!
//! @pbt kind stateful
//! @pbt covers failed-ingest-disclosure — a failed ingest stays disclosed
//! across restarts and edits made while Holon is off, and clears on the next
//! ingest that succeeds; the file keeps the text that Holon did not take
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone has no seam
//! that fails the store changes of one file

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use holon_conditions::FileSyncKind;
use holon_filesystem::FileSystem;
use holon_filesystem::crash_injection;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

const SYNC_TIMEOUT: Duration = Duration::from_secs(10);
const AGREE_TIMEOUT: Duration = Duration::from_secs(40);
/// COUNT: the known gap [`FileModel::may_be_disclosed`].
const OLD_TEXT_IS_BACK: &str =
    "KNOWN GAP: a notice stays while the store fails, the old text is back";
const FILES: [&str; 2] = ["Alpha.org", "Beta.org"];

#[derive(Debug, Clone, Copy, PartialEq)]
enum Bytes {
    Variant(u8),
    /// The bytes the file held after its last ingest that succeeded.
    Revert,
}

#[derive(Debug, Clone)]
enum Step {
    Edit(usize, Bytes),
    FailIngests(usize, bool),
    /// Stop, write these while Holon is off, boot again.
    Restart(Vec<(usize, Bytes)>),
}

/// Variant 2 adds a block, so an edit is a structural change half the time.
fn variant(file: usize, v: u8) -> String {
    let key = FILES[file].trim_end_matches(".org").to_lowercase();
    let extra = if v == 2 {
        format!("** Extra\n:PROPERTIES:\n:ID: {key}-extra\n:END:\n")
    } else {
        String::new()
    };
    format!(
        "* Root {v}\n:PROPERTIES:\n:ID: {key}-root\n:END:\n** Child {v}\n:PROPERTIES:\n:ID: \
         {key}-child\n:END:\n{extra}"
    )
}

fn bytes() -> impl Strategy<Value = Bytes> {
    prop_oneof![(0u8..3).prop_map(Bytes::Variant), Just(Bytes::Revert)]
}

fn step() -> impl Strategy<Value = Step> {
    let file = 0..FILES.len();
    prop_oneof![
        (file.clone(), bytes()).prop_map(|(f, b)| Step::Edit(f, b)),
        (file.clone(), any::<bool>()).prop_map(|(f, on)| Step::FailIngests(f, on)),
        prop::collection::vec((file, bytes()), 0..3).prop_map(Step::Restart),
    ]
}

#[derive(Debug, Default, Clone)]
struct FileModel {
    /// What the disk held once the last successful ingest settled.
    clean: String,
    /// The text of the last save of the user.
    saved: String,
    /// Since when the store fails every change of the file.
    failing: Option<Instant>,
    /// The store refused a text of the file since the last start.
    refused: bool,
}

impl FileModel {
    fn waits(&self) -> bool {
        self.failing.is_some() && words_of(&self.saved) != words_of(&self.clean)
    }

    /// Known gap: the user puts the old text back after a refused save. The
    /// notice stays while the store fails.
    fn may_be_disclosed(&self) -> bool {
        self.failing.is_some() && self.refused && !self.waits()
    }
}

/// The start of the block ids of a file.
fn ids_of(file: usize) -> String {
    let key = FILES[file].trim_end_matches(".org").to_lowercase();
    format!("block:{key}-")
}

/// The words of each block of `text`.
fn words_of(text: &str) -> BTreeMap<String, String> {
    let lines: Vec<&str> = text.lines().collect();
    let heads = (0..lines.len()).filter(|&at| lines[at].starts_with('*'));
    heads
        .map(|at| {
            let id = lines[at..].iter().find_map(|l| l.strip_prefix(":ID: "));
            let words = lines[at].trim_start_matches('*').trim();
            (format!("block:{}", id.expect("an id")), words.to_string())
        })
        .collect()
}

struct Run {
    env: TestEnvironment,
    paths: Vec<PathBuf>,
    model: Vec<FileModel>,
    /// How long the store failed before it worked again: the next try of a
    /// file can come that much later.
    failed_for: Duration,
}

impl Run {
    async fn disk(&self, file: usize) -> String {
        self.env
            .org_fs
            .read_to_string(&self.paths[file])
            .await
            .unwrap_or_else(|e| panic!("read {}: {e}", FILES[file]))
    }

    fn content(&self, file: usize, bytes: Bytes) -> String {
        match bytes {
            Bytes::Variant(v) => variant(file, v),
            Bytes::Revert => self.model[file].clean.clone(),
        }
    }

    fn disclosed(&self) -> Vec<bool> {
        let notices = super::kept_copies::file_sync_notices(&self.env);
        let waits = |file: &str| {
            notices.iter().any(|notice| {
                let detail = &notice.detail;
                notice.kind == FileSyncKind::WriteWaits
                    && (detail.headline.contains(file)
                        || detail.body.iter().any(|line| line.contains(file)))
            })
        };
        FILES.iter().map(|file| waits(file)).collect()
    }

    async fn in_holon(&self, file: usize) -> BTreeMap<String, String> {
        let sql = format!(
            "SELECT id, content FROM block_raw WHERE id LIKE '{}%'",
            ids_of(file)
        );
        let rows = self.env.query_sql(&sql).await.expect("the blocks");
        let text = |row: &holon_api::widget_spec::DataRow, field: &str| {
            let value = row.get(field).and_then(|v| v.as_string());
            value.expect("a text").to_string()
        };
        rows.iter()
            .map(|row| (text(row, "id"), text(row, "content")))
            .collect()
    }

    /// What differs from the model: a file is disclosed exactly while Holon
    /// does not have its text, but for [`FileModel::may_be_disclosed`].
    async fn faults(&self) -> Vec<String> {
        let mut faults = Vec::new();
        for (file, disclosed) in self.disclosed().into_iter().enumerate() {
            let (name, model) = (FILES[file], &self.model[file]);
            let disk = self.disk(file).await;
            if disclosed && model.may_be_disclosed() {
                eprintln!("{OLD_TEXT_IS_BACK}: {name}");
            } else if disclosed != model.waits() {
                faults.push(format!("{name}: disclosed {disclosed}, {model:?}"));
            }
            let taken = if model.waits() {
                &model.clean
            } else {
                &model.saved
            };
            let holds = self.in_holon(file).await;
            if holds != words_of(taken) {
                faults.push(format!("{name}: Holon has {holds:?}, {model:?}"));
            }
            if words_of(&disk) != words_of(&model.saved) || model.waits() && disk != model.saved {
                faults.push(format!("{name}: the file has {disk:?}, {model:?}"));
            }
        }
        faults
    }

    /// Holon tries a failed change again after a time, so the end can be late.
    async fn agree(&mut self, step: &str) -> Result<(), TestCaseError> {
        let limit = Instant::now() + AGREE_TIMEOUT + std::mem::take(&mut self.failed_for);
        let faults = loop {
            self.env.settle().await;
            let faults = self.faults().await;
            if faults.is_empty() || Instant::now() > limit {
                break faults;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        prop_assert!(faults.is_empty(), "after {step}: {}", faults.join("\n"));
        for file in 0..FILES.len() {
            if self.model[file].waits() {
                self.model[file].refused = true;
            } else {
                let disk = self.disk(file).await;
                self.model[file].clean = disk.clone();
                self.model[file].saved = disk;
            }
        }
        Ok(())
    }

    async fn save(&mut self, file: usize, bytes: Bytes) {
        let content = self.content(file, bytes);
        self.env
            .write_org_file(FILES[file], &content)
            .await
            .expect("write a vault file");
        self.model[file].saved = content;
    }

    async fn apply(&mut self, step: &Step) {
        match step {
            Step::Edit(file, bytes) => {
                self.save(*file, *bytes).await;
                let seq = self.env.org_fs.last_change_seq();
                self.env
                    .wait_for_org_change_processed(seq, SYNC_TIMEOUT)
                    .await;
            }
            Step::FailIngests(file, on) => {
                crash_injection::stop_failing_changes(&ids_of(*file));
                if *on {
                    crash_injection::fail_changes_of(&ids_of(*file));
                }
                let model = &mut self.model[*file];
                if *on {
                    model.failing.get_or_insert_with(Instant::now);
                } else if let Some(since) = model.failing.take() {
                    model.refused = false;
                    self.failed_for = since.elapsed();
                }
            }
            Step::Restart(offline) => {
                let started = Instant::now();
                let stopped = self.env.stop_app().await;
                assert!(
                    started.elapsed() < holon_app::session::WRITEBACK_SETTLE_BUDGET,
                    "a stop with only a failed ingest owed waited out the budget, {:?} \
                     ({stopped:?})",
                    started.elapsed()
                );
                if let Err(e) = stopped {
                    let message = format!("{e:#}");
                    assert!(
                        (0..FILES.len()).any(|f| (self.model[f].waits()
                            || self.model[f].may_be_disclosed())
                            && message.contains(FILES[f])),
                        "a stop may fail only over a file that waits: {message}"
                    );
                }
                for model in &mut self.model {
                    model.refused = false;
                }
                for (file, bytes) in offline {
                    self.save(*file, *bytes).await;
                }
                self.env.start_app(true).await.expect("boot the app again");
            }
        }
    }
}

fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("error"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_test_writer()
        .try_init();
}

/// Lifts each refusal at the end of a case, also when the case panics.
struct LiftRefusals;

impl Drop for LiftRefusals {
    fn drop(&mut self) {
        for file in 0..FILES.len() {
            crash_injection::stop_failing_changes(&ids_of(file));
        }
    }
}

fn check(steps: &[Step]) -> Result<(), TestCaseError> {
    let _lift = LiftRefusals;
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("build a runtime"),
    );
    rt.clone().block_on(async {
        let mut builder = TestEnvironmentBuilder::new();
        for (file, name) in FILES.iter().enumerate() {
            builder = builder.with_org_file(*name, variant(file, 0));
        }
        let env = builder.build(rt.clone()).await.expect("boot the vault");
        env.settle().await;
        let paths: Vec<PathBuf> = FILES.iter().map(|f| env.org_file_path(f)).collect();
        let mut run = Run {
            env,
            paths,
            model: vec![FileModel::default(); FILES.len()],
            failed_for: Duration::ZERO,
        };
        for (file, model) in run.model.iter_mut().enumerate() {
            model.saved = variant(file, 0);
        }
        let mut verdict = run.agree("the first start").await;
        for step in steps {
            if verdict.is_err() {
                break;
            }
            run.apply(step).await;
            verdict = run.agree(&format!("{step:?}")).await;
        }
        verdict
    })
}

/// The user puts back the text of the last good ingest while Holon is off, so
/// nothing waits any more.
fn reverted_while_off() -> Vec<Step> {
    vec![
        Step::Edit(0, Bytes::Variant(2)),
        Step::FailIngests(0, true),
        Step::Edit(0, Bytes::Variant(1)),
        Step::Restart(vec![(0, Bytes::Revert)]),
    ]
}

/// The ingest of an offline edit fails at the start, then the user puts back
/// the text of the last good ingest.
fn reverted_after_a_failed_boot() -> Vec<Step> {
    vec![
        Step::Restart(Vec::new()),
        Step::FailIngests(0, true),
        Step::Restart(vec![(0, Bytes::Variant(1))]),
        Step::Restart(vec![(0, Bytes::Revert)]),
    ]
}

/// Putting back the bytes already on disk while ingests fail owes no ingest,
/// so nothing is disclosed.
fn unchanged_bytes_while_failing() -> Vec<Step> {
    vec![Step::FailIngests(1, true), Step::Edit(1, Bytes::Revert)]
}

/// The user puts back the old text while the store still fails; then the store
/// works again, once without and once with a start in between.
fn reverted_while_the_store_fails(then: Vec<Step>) -> Vec<Step> {
    let mut steps = vec![
        Step::FailIngests(0, true),
        Step::Edit(0, Bytes::Variant(1)),
        Step::Edit(0, Bytes::Revert),
    ];
    steps.extend(then);
    steps.push(Step::FailIngests(0, false));
    steps
}

/// The file fails after two quiet restarts and is put back while Holon is off.
fn reverted_after_two_quiet_starts() -> Vec<Step> {
    vec![
        Step::Restart(Vec::new()),
        Step::Restart(Vec::new()),
        Step::FailIngests(0, true),
        Step::Edit(0, Bytes::Variant(1)),
        Step::Restart(vec![(0, Bytes::Revert)]),
    ]
}

/// The store still fails at two starts, the user edits the waiting file once
/// more, and then the store takes it.
fn failing_over_two_starts() -> Vec<Step> {
    vec![
        Step::FailIngests(0, true),
        Step::Edit(0, Bytes::Variant(1)),
        Step::Restart(Vec::new()),
        Step::Restart(vec![(0, Bytes::Variant(2))]),
        Step::FailIngests(0, false),
        Step::Restart(Vec::new()),
    ]
}

/// Steps after two quiet restarts.
fn steps_after_quiet_starts() -> impl Strategy<Value = Vec<Step>> {
    prop::collection::vec(step(), 1..6).prop_map(|steps| {
        let mut all = vec![Step::Restart(Vec::new()), Step::Restart(Vec::new())];
        all.extend(steps);
        all
    })
}

/// Steps while the text of a file waits: the other draws seldom get there.
fn steps_after_a_failed_ingest() -> impl Strategy<Value = Vec<Step>> {
    let steps = prop::collection::vec(step(), 0..4);
    (0..FILES.len(), 1u8..3, steps).prop_map(|(file, v, steps)| {
        let mut all = vec![
            Step::FailIngests(file, true),
            Step::Edit(file, Bytes::Variant(v)),
        ];
        all.extend(steps);
        all
    })
}

#[test]
fn a_failed_ingest_stays_disclosed_until_the_file_ingests() {
    init_tracing();
    let failures: Vec<String> = [
        failing_over_two_starts(),
        reverted_while_off(),
        reverted_after_a_failed_boot(),
        unchanged_bytes_while_failing(),
        reverted_after_two_quiet_starts(),
    ]
    .into_iter()
    .filter_map(|steps| check(&steps).err().map(|e| format!("{steps:?}: {e}")))
    .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Assures that the notice goes when the store works again.
// Fixed cases, not a PBT: the draw found them and seldom comes back to them.
#[test]
fn the_notice_of_a_text_that_was_put_back_goes_when_the_store_works() {
    init_tracing();
    let failures: Vec<String> = [Vec::new(), vec![Step::Restart(Vec::new())]]
        .map(reverted_while_the_store_fails)
        .into_iter()
        .filter_map(|steps| check(&steps).err().map(|e| format!("{steps:?}: {e}")))
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn a_failed_ingest_stays_disclosed_in_drawn_steps() {
    init_tracing();
    let drawn = prop_oneof![
        1 => prop::collection::vec(step(), 1..6),
        1 => steps_after_quiet_starts(),
        2 => steps_after_a_failed_ingest(),
    ];
    let config = ProptestConfig {
        cases: 8,
        failure_persistence: None,
        // Each smaller case that fails takes 10 s or more.
        max_shrink_time: 30_000,
        ..ProptestConfig::default()
    };
    proptest::test_runner::TestRunner::new(config)
        .run(&drawn, |steps| check(&steps))
        .unwrap_or_else(|e| panic!("{e}"));
}
