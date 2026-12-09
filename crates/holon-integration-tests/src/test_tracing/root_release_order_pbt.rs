//! Properties of [`check_roots_released`] over drawn hand-overs of one
//! interaction root between threads: which stage drops the last handle, in
//! which order the stages end, and how many collector reads land between two
//! steps while the stepping thread is paused.

use std::panic::AssertUnwindSafe;
use std::sync::mpsc;
use std::time::SystemTime;

use opentelemetry_sdk::trace::SpanData;
use proptest::prelude::*;

use super::SpanCollector;
use super::begin_test_scope;
use super::check_roots_released;
use super::register_worker_thread;
use super::unregister_worker_thread;

const ROOT: &str = "test.interaction";
const BLOCK: &str = "block:held";
const THREADS: usize = 3;
const MAX_READS: usize = 32;
const STAGES: usize = 3;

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
    /// Step 0 is the release, step `i > 0` is `holders[i - 1]` ending.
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
    )
        .prop_flat_map(|(release, release_thread, names)| {
            let steps = names.len() + 1;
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
                Just((0..steps).collect::<Vec<_>>()).prop_shuffle(),
                proptest::collection::vec(reads(), steps),
                proptest::collection::vec(proptest::option::of(0..THREADS), steps),
            )
        })
        .prop_map(
            |(release, release_thread, holders, order, reads, noise)| Plan {
                release,
                release_thread,
                holders,
                order,
                reads,
                noise,
            },
        )
}

fn extra_handle() -> impl Strategy<Value = ExtraHandle> {
    (0..THREADS, reads(), reads()).prop_map(|(thread, reads_before_cause, reads_after_cause)| {
        ExtraHandle {
            thread,
            reads_before_cause,
            reads_after_cause,
        }
    })
}

fn read(collector: &SpanCollector) -> Vec<SpanData> {
    collector.finished_spans()
}

fn holder_span(name: usize, parent: &tracing::Span) -> tracing::Span {
    tracing::info_span!(parent: parent, "test.stage", name)
}

/// The registry's close of `root`: the close span, then the drop of the
/// registry's handle, then the e2e event on the batch span.
fn become_visible(root: tracing::Span, ms: u64) {
    drop(tracing::info_span!(
        parent: &root,
        "interaction.visible",
        action = "type",
        block = BLOCK,
        ms
    ));
    drop(root);
    tracing::info_span!("test.delivery_batch").in_scope(|| {
        tracing::info!(stage = "e2e", action = "type", block = BLOCK, ms);
    });
}

fn release(how: Release, registry: tracing::Span, later: Option<tracing::Span>) {
    match how {
        Release::Visible => become_visible(registry, 1),
        Release::Retired => {
            drop(tracing::info_span!(parent: &registry, "interaction.retired", block = BLOCK));
            drop(registry);
        }
        Release::Superseded => {
            drop(registry);
            become_visible(later.expect("a superseded root has a later root"), 2);
        }
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// Runs `plan` (and `extra`) on [`THREADS`] worker threads of a fresh scope
/// and returns the window once every step is done.
fn drive(plan: &Plan, extra: Option<&ExtraHandle>) -> Vec<SpanData> {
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

        let root = tracing::info_span!(parent: None, "test.interaction", block = BLOCK);
        let opened = SystemTime::now();
        let later = matches!(plan.release, Release::Superseded).then(|| {
            while SystemTime::now() <= opened {
                std::hint::spin_loop();
            }
            tracing::info_span!(parent: None, "test.interaction", block = BLOCK)
        });
        let mut registry = Some(root.clone());
        let mut later = later;
        let mut stages: Vec<Option<(Option<tracing::Span>, tracing::Span)>> = plan
            .holders
            .iter()
            .map(|h| {
                let parent = h
                    .nested
                    .then(|| tracing::info_span!(parent: &root, "test.dispatch"));
                let stage = holder_span(h.name, parent.as_ref().unwrap_or(&root));
                Some((parent, stage))
            })
            .collect();
        let extra_handle = extra.map(|_| root.clone());
        drop(root);

        for (i, &step) in plan.order.iter().enumerate() {
            if step == 0 {
                let registry = registry.take().expect("one release");
                let later = later.take();
                let how = plan.release;
                on(
                    plan.release_thread,
                    Box::new(move || release(how, registry, later)),
                );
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
                extra.thread,
                Box::new(|| drop(tracing::info_span!("test.later_cause"))),
            );
            reads(1 + extra.reads_after_cause);
            on(extra.thread, Box::new(move || drop(handle)));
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
    let spans = drive(plan, None);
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
    let spans = drive(plan, Some(extra));
    let roots = roots(&spans);
    let checked =
        std::panic::catch_unwind(AssertUnwindSafe(|| check_roots_released(&spans, &roots)));
    let text = match &checked {
        Ok(r) => format!("passed: {r:?}"),
        Err(p) => panic_text(p),
    };
    prop_assert!(
        text.contains(ROOT) && text.contains(BLOCK) && text.contains("holds it past its close"),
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
            order: vec![0, 1],
            reads: vec![0, 0],
            noise: vec![None, None],
        },
        // A superseded root with no stage of its own.
        Plan {
            release: Release::Superseded,
            release_thread: 0,
            holders: vec![],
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
            let extra = ExtraHandle {
                thread,
                reads_before_cause: 0,
                reads_after_cause: 0,
            };
            held_past_its_release_fails(&plan, &extra).unwrap();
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
