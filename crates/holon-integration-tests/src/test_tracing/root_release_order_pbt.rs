//! Properties of [`check_roots_released`] over drawn hand-overs of one
//! interaction root between threads: which stage drops the last handle, in
//! which order the stages end, and how many collector reads land between two
//! steps while the stepping thread is paused. The production latency registry
//! holds the root and lets it go.

use std::panic::AssertUnwindSafe;
use std::sync::mpsc;
use std::time::Instant;
use std::time::SystemTime;

use holon_api::latency_e2e;
use holon_api::latency_e2e::CellOp;
use holon_api::latency_e2e::ClockOrigin;
use holon_api::latency_e2e::Feed;
use holon_api::latency_e2e::Observable;
use holon_api::latency_e2e::Retire;
use holon_api::streaming::BatchTraceContext;
use opentelemetry_sdk::trace::SpanData;
use proptest::prelude::*;

use super::ROOT_HOLDERS;
use super::SpanCollector;
use super::begin_test_scope;
use super::check_roots_released;
use super::register_worker_thread;
use super::unregister_worker_thread;

const ROOT: &str = "test.interaction";
const THREADS: usize = 3;
const MAX_READS: usize = 32;
const STAGES: usize = ROOT_HOLDERS.len();

/// How the latency registry lets the root go.
#[derive(Debug, Clone, Copy)]
enum Release {
    Visible,
    Retired,
    /// A later root on the same block becomes visible and takes the root's
    /// clock with it.
    Superseded,
}

/// One span of work that holds the root while it runs, as a projection pass
/// or a focus move does. A `nested` stage runs under another span of the root
/// that ends on the same thread after the stage, as the dispatch task ends
/// after its focus move.
#[derive(Debug, Clone)]
struct Holder {
    name: usize,
    nested: bool,
    thread: usize,
    reads_before_parent_ends: usize,
}

#[derive(Debug, Clone)]
struct Plan {
    release: Release,
    release_thread: usize,
    holders: Vec<Holder>,
    /// The thread of a task that runs in the root and holds it until the task
    /// ends, as the dispatch task does with its `interaction.dispatch` root
    /// and its `interaction.dispatch_task` mark.
    task: Option<usize>,
    /// Step 0 is the release, step `i` in `1..=holders.len()` is
    /// `holders[i - 1]` ending, the step after them is the task ending.
    order: Vec<usize>,
    /// Collector reads after each step.
    reads: Vec<usize>,
    /// A span of unrelated work that ends on this thread after each step.
    noise: Vec<Option<usize>>,
}

/// A handle on the root that no stage owns, dropped by `thread` after that
/// thread ended a span of later work.
#[derive(Debug, Clone)]
struct ExtraHandle {
    thread: usize,
    /// The thread that ends the span of later work.
    cause_thread: usize,
    /// The handle is on a child span of the root that is no holder stage.
    on_child: bool,
    /// The code that drops the handle, when it is not a plain drop.
    stray: Option<StrayTask>,
    reads_before_cause: usize,
    reads_after_cause: usize,
}

/// Few reads between two steps more often than many: a check that orders
/// span ends by reads tells them apart only by a small count.
fn reads() -> impl Strategy<Value = usize> {
    prop_oneof![3 => 0..=2usize, 1 => 0..=MAX_READS]
}

fn plan() -> impl Strategy<Value = Plan> {
    (
        prop_oneof![
            Just(Release::Visible),
            Just(Release::Retired),
            Just(Release::Superseded)
        ],
        0..THREADS,
        proptest::sample::subsequence((0..STAGES).collect::<Vec<_>>(), 0..=STAGES),
        proptest::option::of(0..THREADS),
    )
        .prop_flat_map(|(release, release_thread, names, task)| {
            let steps = names.len() + 1 + usize::from(task.is_some());
            let holders: Vec<_> = names
                .into_iter()
                .map(|name| {
                    (any::<bool>(), 0..THREADS, reads()).prop_map(
                        move |(nested, thread, reads_before_parent_ends)| Holder {
                            name,
                            nested,
                            thread,
                            reads_before_parent_ends,
                        },
                    )
                })
                .collect();
            (
                Just(release),
                Just(release_thread),
                holders,
                Just(task),
                Just((0..steps).collect::<Vec<_>>()).prop_shuffle(),
                proptest::collection::vec(reads(), steps),
                proptest::collection::vec(proptest::option::of(0..THREADS), steps),
            )
        })
        .prop_map(
            |(release, release_thread, holders, task, order, reads, noise)| Plan {
                release,
                release_thread,
                holders,
                task,
                order,
                reads,
                noise,
            },
        )
}

fn stray_task() -> impl Strategy<Value = Option<StrayTask>> {
    proptest::option::of(prop_oneof![
        Just(StrayTask::OwnSpan),
        Just(StrayTask::InRoot),
        Just(StrayTask::InScopeThenDrop)
    ])
}

fn extra_handle() -> impl Strategy<Value = ExtraHandle> {
    (
        0..THREADS,
        0..THREADS,
        any::<bool>(),
        stray_task(),
        reads(),
        reads(),
    )
        .prop_map(
            |(thread, cause_thread, on_child, stray, reads_before_cause, reads_after_cause)| {
                ExtraHandle {
                    thread,
                    cause_thread,
                    on_child,
                    stray,
                    reads_before_cause,
                    reads_after_cause,
                }
            },
        )
}

/// The drop of `handle` by the code `stray` names; a task is polled once now,
/// so that it ran in its span before the release.
fn stray_drop(stray: Option<StrayTask>, handle: tracing::Span) -> Job {
    use futures::FutureExt;
    use tracing::Instrument;
    let mut task: StrayFuture = match stray {
        None => return Box::new(move || drop(handle)),
        Some(StrayTask::InScopeThenDrop) => {
            return Box::new(move || {
                handle.in_scope(|| tracing::info!("late work in the root"));
                drop(handle);
            });
        }
        Some(StrayTask::OwnSpan) => Box::pin(
            async move {
                let _held = handle;
                std::future::pending::<()>().await
            }
            .instrument(tracing::info_span!(parent: None, "test.other_task")),
        ),
        Some(StrayTask::InRoot) => Box::pin(std::future::pending::<()>().instrument(handle)),
    };
    assert!((&mut task).now_or_never().is_none());
    Box::new(move || drop(task))
}

/// A block of its own for each run: the latency registry is process-wide, so
/// two runs that share a block release each other's roots.
fn fresh_block() -> String {
    static RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    format!(
        "block:held-{}",
        RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

fn read(collector: &SpanCollector) -> Vec<SpanData> {
    collector.finished_spans()
}

/// A span named by `ROOT_HOLDERS[name]`.
fn holder_span(name: usize, parent: &tracing::Span) -> tracing::Span {
    match ROOT_HOLDERS[name] {
        "loro.projection_pass" => tracing::info_span!(parent: parent, "loro.projection_pass"),
        "interaction.focus_new_block" => {
            tracing::info_span!(parent: parent, "interaction.focus_new_block")
        }
        "editor.local_echo_frame" => tracing::info_span!(parent: parent, "editor.local_echo_frame"),
        "interaction.dispatch" => tracing::info_span!(parent: parent, "interaction.dispatch"),
        "backend.execute_operation" => {
            tracing::info_span!(parent: parent, "backend.execute_operation")
        }
        "interaction.dispatch_task" => {
            tracing::info_span!(parent: parent, "interaction.dispatch_task")
        }
        other => unreachable!("{other} is no root holder"),
    }
}

/// What the latency registry waits for before it lets an enrolled root go.
enum Enrolment {
    /// A delivery of the block's row under the root's trace.
    Row(BatchTraceContext, String),
    /// A projection pass that claims the root's cell commit.
    Cell(CellOp),
}

/// Enrols `root` in the latency registry, which then holds a handle on it:
/// as a cell commit when the registry is to retire it, else as a block-row
/// clock.
fn enrol(how: Release, root: &tracing::Span, block: &str) -> Enrolment {
    match how {
        Release::Retired => {
            static COUNTER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
            let op = CellOp {
                doc: 0,
                peer: 0,
                counter: COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            };
            latency_e2e::cell_edit_committed(block, op, root);
            Enrolment::Cell(op)
        }
        Release::Visible | Release::Superseded => root.in_scope(|| {
            latency_e2e::interaction_dispatched(
                "type",
                block,
                Observable::BlockRow(None),
                ClockOrigin::Ui,
            );
            Enrolment::Row(
                BatchTraceContext::from_current_span()
                    .expect("the collector gives every span a trace"),
                block.to_string(),
            )
        }),
    }
}

/// The registry lets `enrolled` go: a row delivery closes it, or a pass that
/// writes nothing for its block retires it. A row delivery also takes every
/// older clock of the block with it.
fn release(enrolled: Enrolment) {
    match enrolled {
        Enrolment::Row(trace, block) => latency_e2e::rows_delivered(
            "test",
            Feed::fresh(),
            Instant::now(),
            [(block.as_str(), Observable::BlockRow(None))],
            &[trace],
        ),
        Enrolment::Cell(op) => {
            let mut claim = latency_e2e::projection_covers(|c| c == op);
            let pass = tracing::info_span!(parent: None, "test.pass");
            claim.link(&pass, &[]);
            claim.wrote(|_| Some(Retire::Unwritten));
        }
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// Runs `plan` (and `extra`) on [`THREADS`] worker threads of a fresh scope
/// and returns the window once every step is done.
fn drive(plan: &Plan, extra: Option<&ExtraHandle>, block: &str) -> Vec<SpanData> {
    let collector = SpanCollector::global();
    let scope = begin_test_scope();
    std::thread::scope(|s| {
        let (ack_tx, ack_rx) = mpsc::channel::<()>();
        let workers: Vec<mpsc::Sender<Job>> = (0..THREADS)
            .map(|_| {
                let (tx, rx) = mpsc::channel::<Job>();
                let ack = ack_tx.clone();
                s.spawn(move || {
                    register_worker_thread(scope);
                    for job in rx {
                        job();
                        ack.send(()).expect("the driver waits for every job");
                    }
                    unregister_worker_thread();
                });
                tx
            })
            .collect();
        let on = |thread: usize, job: Job| {
            workers[thread].send(job).expect("worker alive");
            ack_rx.recv().expect("worker acks its job");
        };
        let reads = |n: usize| {
            for _ in 0..n {
                read(collector);
            }
        };

        let root = tracing::info_span!(parent: None, "test.interaction", block = block);
        let opened = SystemTime::now();
        let later = matches!(plan.release, Release::Superseded).then(|| {
            while SystemTime::now() <= opened {
                std::hint::spin_loop();
            }
            tracing::info_span!(parent: None, "test.interaction", block = block)
        });
        let enrolled = enrol(plan.release, &root, block);
        let mut released = Some(match later {
            Some(later) => enrol(Release::Superseded, &later, block),
            None => enrolled,
        });
        let mut stages: Vec<Option<(Option<tracing::Span>, tracing::Span)>> = plan
            .holders
            .iter()
            .map(|h| {
                let parent = h
                    .nested
                    .then(|| tracing::info_span!(parent: &root, "interaction.dispatch"));
                let stage = holder_span(h.name, parent.as_ref().unwrap_or(&root));
                Some((parent, stage))
            })
            .collect();
        let extra_handle = extra.map(|e| {
            let handle = if e.on_child {
                tracing::info_span!(parent: &root, "test.lingering")
            } else {
                root.clone()
            };
            stray_drop(e.stray, handle)
        });
        let mut task = plan.task.map(|thread| {
            let mark = tracing::info_span!(parent: &root, "interaction.dispatch_task");
            (thread, root.clone(), mark)
        });
        drop(root);

        for (i, &step) in plan.order.iter().enumerate() {
            if step == plan.holders.len() + 1 {
                let (thread, span, mark) = task.take().expect("one task end");
                // As the drop of a future instrumented with the root, then
                // with its mark.
                on(
                    thread,
                    Box::new(move || {
                        let in_mark = mark.enter();
                        drop(span.enter());
                        drop(span);
                        drop(in_mark);
                        drop(mark);
                    }),
                );
            } else if step == 0 {
                let released = released.take().expect("one release");
                on(plan.release_thread, Box::new(move || release(released)));
            } else {
                let holder = &plan.holders[step - 1];
                let (parent, stage) = stages[step - 1].take().expect("one end per stage");
                on(holder.thread, Box::new(move || drop(stage)));
                if let Some(parent) = parent {
                    reads(holder.reads_before_parent_ends);
                    on(holder.thread, Box::new(move || drop(parent)));
                }
            }
            if let Some(thread) = plan.noise[i] {
                on(thread, Box::new(|| drop(tracing::info_span!("test.noise"))));
            }
            reads(plan.reads[i]);
        }
        if let (Some(extra), Some(handle)) = (extra, extra_handle) {
            reads(1 + extra.reads_before_cause);
            on(
                extra.cause_thread,
                Box::new(|| drop(tracing::info_span!("test.later_cause"))),
            );
            reads(1 + extra.reads_after_cause);
            on(extra.thread, handle);
        }
        drop(workers);
    });
    read(collector)
}

fn roots(spans: &[SpanData]) -> Vec<&SpanData> {
    let mut roots: Vec<&SpanData> = spans.iter().filter(|s| s.name == ROOT).collect();
    roots.sort_by_key(|s| s.start_time);
    roots
}

/// A root that only its stages and the registry hold passes the check,
/// whatever the order of the stages and however many reads land between.
fn released_by_its_last_stage_passes(plan: &Plan) -> Result<(), TestCaseError> {
    let spans = drive(plan, None, &fresh_block());
    let roots = roots(&spans);
    let expected = if matches!(plan.release, Release::Superseded) {
        2
    } else {
        1
    };
    prop_assert_eq!(roots.len(), expected, "every drawn root finished");
    let checked =
        std::panic::catch_unwind(AssertUnwindSafe(|| check_roots_released(&spans, &roots)));
    prop_assert!(
        matches!(checked, Ok(Ok(()))),
        "{:?} must pass: {}",
        plan,
        match &checked {
            Ok(r) => format!("{r:?}"),
            Err(p) => panic_text(p),
        }
    );
    Ok(())
}

/// A root that a handle outside every stage holds past its release and a
/// later span end on the dropping thread fails the check, naming the root
/// and its block.
fn held_past_its_release_fails(plan: &Plan, extra: &ExtraHandle) -> Result<(), TestCaseError> {
    let block = fresh_block();
    let spans = drive(plan, Some(extra), &block);
    let roots = roots(&spans);
    let checked =
        std::panic::catch_unwind(AssertUnwindSafe(|| check_roots_released(&spans, &roots)));
    let text = match &checked {
        Ok(r) => format!("passed: {r:?}"),
        Err(p) => panic_text(p),
    };
    prop_assert!(
        text.contains(ROOT) && text.contains(&block) && text.contains("holds it past its close"),
        "{:?} with {:?} must fail naming the root and its block, got {}",
        plan,
        extra,
        text
    );
    Ok(())
}

/// Plans a generator found, run before the drawn ones.
fn fixed_plans() -> Vec<Plan> {
    vec![
        // The registry holds the root alone.
        Plan {
            release: Release::Visible,
            release_thread: 0,
            holders: vec![],
            task: None,
            order: vec![0],
            reads: vec![0],
            noise: vec![None],
        },
        // Reads land between a nested stage's end and its parent's end.
        Plan {
            release: Release::Visible,
            release_thread: 0,
            holders: vec![Holder {
                name: 2,
                nested: true,
                thread: 0,
                reads_before_parent_ends: 2,
            }],
            task: None,
            order: vec![0, 1],
            reads: vec![0, 0],
            noise: vec![None, None],
        },
        // More reads after a nested stage than any grace counted in reads.
        Plan {
            release: Release::Visible,
            release_thread: 0,
            holders: vec![Holder {
                name: 0,
                nested: true,
                thread: 0,
                reads_before_parent_ends: 9,
            }],
            task: None,
            order: vec![0, 1],
            reads: vec![0, 0],
            noise: vec![None, None],
        },
        // A span of the root ends after the release on another thread, as a
        // dispatch task without a focus move does.
        Plan {
            release: Release::Visible,
            release_thread: 0,
            holders: vec![Holder {
                name: 0,
                nested: false,
                thread: 1,
                reads_before_parent_ends: 0,
            }],
            task: None,
            order: vec![0, 1],
            reads: vec![0, 0],
            noise: vec![None, None],
        },
        // The registry retires the root alone: a handle dropped later on the
        // release thread, with no span work there in between, must fail.
        Plan {
            release: Release::Retired,
            release_thread: 0,
            holders: vec![],
            task: None,
            order: vec![0],
            reads: vec![0],
            noise: vec![None],
        },
        // A stage ends before the release on the thread that later drops a
        // handle, after a later span ends on another thread.
        Plan {
            release: Release::Visible,
            release_thread: 0,
            holders: vec![Holder {
                name: 2,
                nested: false,
                thread: 2,
                reads_before_parent_ends: 0,
            }],
            task: None,
            order: vec![0, 1],
            reads: vec![0, 0],
            noise: vec![None, None],
        },
        // The dispatch task's root: released, then the task's focus move ends
        // on the task's thread, then the task ends.
        Plan {
            release: Release::Visible,
            release_thread: 0,
            holders: vec![Holder {
                name: 1,
                nested: false,
                thread: 1,
                reads_before_parent_ends: 0,
            }],
            task: Some(1),
            order: vec![0, 1, 2],
            reads: vec![0, 0, 0],
            noise: vec![None, None, None],
        },
        // A superseded root with no stage of its own.
        Plan {
            release: Release::Superseded,
            release_thread: 0,
            holders: vec![],
            task: None,
            order: vec![0],
            reads: vec![0],
            noise: vec![None],
        },
    ]
}

#[test]
fn fixed_plans_hold_both_properties() {
    for plan in fixed_plans() {
        released_by_its_last_stage_passes(&plan).unwrap();
        for thread in 0..THREADS {
            for cause_thread in 0..THREADS {
                for on_child in [false, true] {
                    for stray in [
                        None,
                        Some(StrayTask::OwnSpan),
                        Some(StrayTask::InRoot),
                        Some(StrayTask::InScopeThenDrop),
                    ] {
                        let extra = ExtraHandle {
                            thread,
                            cause_thread,
                            on_child,
                            stray,
                            reads_before_cause: 0,
                            reads_after_cause: 0,
                        };
                        held_past_its_release_fails(&plan, &extra).unwrap();
                    }
                }
            }
        }
    }
}

proptest! {
    // Found failures go into `fixed_plans`, not into a seed file.
    #![proptest_config(ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn a_root_released_by_its_last_stage_passes(plan in plan()) {
        released_by_its_last_stage_passes(&plan)?;
    }

    #[test]
    fn a_root_held_past_its_release_fails(plan in plan(), extra in extra_handle()) {
        held_past_its_release_fails(&plan, &extra)?;
    }
}

fn panic_text(payload: &Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_else(|| "<non-string panic>".to_string())
}

/// Another task, not the root's own dispatch task, ends after the release
/// while it holds a stray clone of the root.
#[derive(Debug, Clone, Copy)]
enum StrayTask {
    /// A task instrumented with a span of its own; its future owns the clone.
    OwnSpan,
    /// A second task instrumented with a clone of the root.
    InRoot,
    /// No task: code enters the root once (`in_scope`), then drops its clone.
    InScopeThenDrop,
}

type StrayFuture = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

fn stray_task_after_release(kind: StrayTask) -> String {
    use futures::FutureExt;
    use tracing::Instrument;
    let collector = SpanCollector::global();
    let scope = begin_test_scope();
    let block = fresh_block();
    let spans = std::thread::scope(|s| {
        let (ack_tx, ack_rx) = mpsc::channel::<()>();
        let workers: Vec<mpsc::Sender<Job>> = (0..2)
            .map(|_| {
                let (tx, rx) = mpsc::channel::<Job>();
                let ack = ack_tx.clone();
                s.spawn(move || {
                    register_worker_thread(scope);
                    for job in rx {
                        job();
                        ack.send(()).expect("the driver waits for every job");
                    }
                    unregister_worker_thread();
                });
                tx
            })
            .collect();
        let on = |thread: usize, job: Job| {
            workers[thread].send(job).expect("worker alive");
            ack_rx.recv().expect("worker acks its job");
        };
        let root = tracing::info_span!(parent: None, "test.interaction", block = block.as_str());
        let registry = enrol(Release::Visible, &root, &block);
        let stray = root.clone();
        drop(root);
        let task: std::sync::Arc<std::sync::Mutex<Option<StrayFuture>>> = Default::default();
        let stray_slot = std::sync::Arc::new(std::sync::Mutex::new(Some(stray)));
        match kind {
            StrayTask::OwnSpan | StrayTask::InRoot => {
                let t = task.clone();
                let st = stray_slot.clone();
                on(
                    0,
                    Box::new(move || {
                        let stray = st.lock().unwrap().take().unwrap();
                        let mut fut: StrayFuture = match kind {
                            StrayTask::OwnSpan => Box::pin(
                                async move {
                                    let _held = stray;
                                    std::future::pending::<()>().await
                                }
                                .instrument(tracing::info_span!(parent: None, "test.other_task")),
                            ),
                            _ => Box::pin(std::future::pending::<()>().instrument(stray)),
                        };
                        assert!((&mut fut).now_or_never().is_none());
                        *t.lock().unwrap() = Some(fut);
                    }),
                );
            }
            StrayTask::InScopeThenDrop => {}
        }
        on(1, Box::new(move || release(registry)));
        on(
            1,
            Box::new(|| drop(tracing::info_span!("test.later_cause"))),
        );
        read(collector);
        let t = task.clone();
        let st = stray_slot.clone();
        on(
            0,
            Box::new(move || {
                if let Some(fut) = t.lock().unwrap().take() {
                    drop(fut);
                }
                if let Some(stray) = st.lock().unwrap().take() {
                    stray.in_scope(|| tracing::info!("late work in the root"));
                    drop(stray);
                }
            }),
        );
        drop(workers);
        read(collector)
    });
    let roots = roots(&spans);
    assert_eq!(roots.len(), 1, "{kind:?}: one root");
    let checked =
        std::panic::catch_unwind(AssertUnwindSafe(|| check_roots_released(&spans, &roots)));
    match &checked {
        Ok(r) => format!("passed: {r:?}"),
        Err(p) => panic_text(p),
    }
}

#[test]
fn another_task_holding_a_stray_clone_fails() {
    let mut bad = vec![];
    for kind in [
        StrayTask::OwnSpan,
        StrayTask::InRoot,
        StrayTask::InScopeThenDrop,
    ] {
        let text = stray_task_after_release(kind);
        let fails = text.contains("holds it past its close");
        eprintln!(
            "PROBE {kind:?}: {}",
            if fails {
                "check FAILS (as the ruling wants)"
            } else {
                "check PASSES"
            }
        );
        eprintln!("PROBE {kind:?} text: {text}");
        if !fails {
            bad.push(kind);
        }
    }
    assert!(
        bad.is_empty(),
        "the check passes a stray clone of another task: {bad:?}"
    );
}
