//! A read under the doc lock costs time linear in what it reads. A writer
//! waits for every reader to drain, so a reader whose cost grows with the
//! square of the store stalls every write behind it.
//!
//! The hold is the CPU work of the `read_hold` span the entity store opens
//! around its read lock: the thread CPU time between the span's open and close.
//! The span is synchronous, so that time is its work; preemption under machine
//! load does not count, which skews wall time nonlinearly in the hold length.
//! Every number names its build profile: the test profile is about 11x slower
//! than release, the ratio between sizes is profile-independent.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use holon_api::EntityName;
use holon_api::TypeDefinition;
use holon_api::Value;
use holon_core::TypeWriteAuthority;
use holon_core::storage::types::StorageEntity;
use holon_core::type_write_rule::ScopeReplacement;
use holon_loro::loro_document::LoroDocument;
use holon_loro::loro_entity_operations::LoroTypeWriteAuthority;
use tracing::Subscriber;
use tracing::span;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::prelude::*;
use tracing_subscriber::registry::LookupSpan;

const TYPE: &str = "cookware";
const SMALL: usize = 500;
const GROWTH: usize = 4;
/// Linear growth gives 4x, quadratic 16x; the bound leaves room for noise.
const LINEAR_BOUND: f64 = 8.0;
const SIZES: [usize; 2] = [SMALL, SMALL * GROWTH];
/// Alternating rounds; odd, so the median is one measured hold.
const ROUNDS: usize = 9;
const SCOPE_ROWS: usize = 5;
const PROFILE: &str = if cfg!(debug_assertions) {
    "debug"
} else {
    "release"
};

fn type_def() -> TypeDefinition {
    serde_json::from_value(serde_json::json!({
        "name": TYPE,
        "primary_key": "id",
        "fields": [
            {"name": "id", "sql_type": "TEXT", "primary_key": true},
            {"name": "recipe_id", "sql_type": "TEXT"},
            {"name": "name", "sql_type": "TEXT", "nullable": true},
        ],
    }))
    .expect("the test type parses")
}

fn scope(owner: &str, rows: usize) -> StorageEntity {
    let rows = (0..rows)
        .map(|n| {
            StorageEntity::from([
                (
                    "id".into(),
                    Value::String(format!("{}:{owner}-{n}", EntityName::new(TYPE).as_str())),
                ),
                ("recipe_id".into(), Value::String(owner.to_string())),
                ("name".into(), Value::Null),
            ])
        })
        .collect();
    ScopeReplacement::new("recipe_id".to_string(), owner.to_string(), rows)
        .expect("the scope holds its rows")
        .params()
}

/// The CPU time the calling thread has used so far.
fn thread_cpu() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    assert_eq!(
        rc,
        0,
        "clock_gettime(CLOCK_THREAD_CPUTIME_ID) fails: {}",
        std::io::Error::last_os_error()
    );
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

/// One closed span: its CPU work and its wall time.
#[derive(Clone, Copy, Debug)]
struct Hold {
    cpu: Duration,
    wall: Duration,
}

/// The closed spans, by name.
#[derive(Clone, Default)]
struct Holds(Arc<Mutex<Vec<(String, Hold)>>>);

struct Opened {
    cpu: Duration,
    wall: Instant,
}

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Holds {
    fn on_new_span(&self, _: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        ctx.span(id)
            .expect("a new span is registered")
            .extensions_mut()
            .insert(Opened {
                cpu: thread_cpu(),
                wall: Instant::now(),
            });
    }

    fn on_close(&self, id: span::Id, ctx: Context<'_, S>) {
        let span = ctx.span(&id).expect("a closing span is registered");
        let hold = {
            let ext = span.extensions();
            let opened = ext.get::<Opened>().expect("every span records its start");
            Hold {
                cpu: thread_cpu() - opened.cpu,
                wall: opened.wall.elapsed(),
            }
        };
        self.0
            .lock()
            .expect("the hold list is not poisoned")
            .push((span.name().to_string(), hold));
    }
}

#[derive(Clone, Copy, Debug)]
enum Read {
    ReplaceScope,
    ReadAll,
}

impl Read {
    fn span(self) -> &'static str {
        match self {
            Read::ReplaceScope => "loro.replace_scope.read_hold",
            Read::ReadAll => "loro.read_all.read_hold",
        }
    }
}

/// The read-lock holds of `read` against a store of `SMALL` and one of
/// `SMALL * GROWTH` entities, `ROUNDS` per size, in alternating rounds.
fn holds(read: Read) -> [Vec<Hold>; 2] {
    let holds = Holds::default();
    let subscriber = tracing_subscriber::registry().with(holds.clone());
    let mut per_size = [Vec::new(), Vec::new()];
    tracing::subscriber::with_default(subscriber, || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let def = type_def();
            let entity = EntityName::new(TYPE);
            let authorities = SIZES.map(|_| {
                LoroTypeWriteAuthority::new(
                    Arc::new(LoroDocument::new("global".into()).unwrap()),
                    None,
                )
            });
            let ops = authorities
                .each_ref()
                .map(|authority| authority.for_type(&def).unwrap());
            for (store, n) in ops.iter().zip(SIZES) {
                store
                    .execute_operation(&entity, ScopeReplacement::OP, scope("seed", n))
                    .await
                    .unwrap();
            }
            for _ in 0..ROUNDS {
                for (i, n) in SIZES.into_iter().enumerate() {
                    holds.0.lock().unwrap().clear();
                    match read {
                        Read::ReplaceScope => {
                            ops[i]
                                .execute_operation(
                                    &entity,
                                    ScopeReplacement::OP,
                                    scope("probe", SCOPE_ROWS),
                                )
                                .await
                                .unwrap();
                        }
                        Read::ReadAll => {
                            let rows = authorities[i].read_all(&def).await.unwrap();
                            assert_eq!(rows.len(), n, "read_all returns every live entity");
                        }
                    }
                    let spans = holds.0.lock().unwrap();
                    let mine: Vec<Hold> = spans
                        .iter()
                        .filter(|(name, _)| name == read.span())
                        .map(|(_, d)| *d)
                        .collect();
                    assert_eq!(
                        mine.len(),
                        1,
                        "the read must open its hold span once per call; saw {spans:?}"
                    );
                    per_size[i].push(mine[0]);
                }
            }
        })
    });
    per_size
}

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

fn assert_linear(read: Read) {
    let per_size = holds(read);
    let [small, large] = per_size
        .clone()
        .map(|h| median(h.iter().map(|h| h.cpu).collect()));
    let [small_wall, large_wall] = per_size.map(|h| median(h.iter().map(|h| h.wall).collect()));
    let ratio = large.as_secs_f64() / small.as_secs_f64();
    println!(
        "{read:?} read-lock hold [{PROFILE}], median of {ROUNDS}: CPU N={SMALL} {small:?}, N={} {large:?}, ratio {ratio:.1}x; wall {small_wall:?} -> {large_wall:?}, ratio {:.1}x",
        SMALL * GROWTH,
        large_wall.as_secs_f64() / small_wall.as_secs_f64()
    );
    assert!(
        ratio < LINEAR_BOUND,
        "{read:?}: quadrupling the store multiplied the read-lock CPU work by {ratio:.1}x \
         ({small:?} -> {large:?}, {PROFILE}); a linear read stays under {LINEAR_BOUND}x"
    );
}

#[test]
fn replace_scope_holds_the_read_lock_in_time_linear_in_the_store() {
    assert_linear(Read::ReplaceScope);
}

#[test]
fn read_all_holds_the_read_lock_in_time_linear_in_the_store() {
    assert_linear(Read::ReadAll);
}
