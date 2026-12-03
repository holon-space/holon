//! The drawn-net generator: places of every discipline, transitions with
//! drawn arcs and key selectors, binds as data that read and produce, and
//! drawn external firings. Faults the net must refuse (undeclared reads and
//! produces, wrong output kinds, full output rows) are drawn on purpose.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::sync::Arc;

use proptest::prelude::*;

use super::KEYS;
use super::TestKinds;
use super::arb_discipline;
use super::arb_places;
use crate::ArcSpec;
use crate::At;
use crate::BuildError;
use crate::Discipline;
use crate::Fire;
use crate::KeyOrder;
use crate::KeySel;
use crate::Net;
use crate::NetBuilder;
use crate::Out;
use crate::RowView;
use crate::Transition;
use crate::TransitionId;
use crate::Trigger;

/// A place and, when fixed, the key of the row an arc touches.
pub type ArcS = (u8, Option<u8>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Guard {
    Always,
    /// Enabled when the sum of what the bind read is even.
    EvenSum,
}

#[derive(Clone, Debug)]
pub enum OutS {
    /// The token is the sum of what the bind read plus this offset.
    New(u32),
    Moved(usize, At),
    Unit,
}

#[derive(Clone, Debug)]
pub struct BindSpec {
    pub reads: Vec<ArcS>,
    pub scan: Option<u8>,
    pub guard: Guard,
    pub outputs: Vec<(ArcS, OutS)>,
}

#[derive(Clone, Debug)]
pub struct TSpec {
    pub trigger: Trigger,
    pub priority: i32,
    pub consumes: Vec<ArcS>,
    pub reads: Vec<u8>,
    pub same_key_reads: Vec<u8>,
    pub inhibits: Vec<ArcS>,
    pub produces: Vec<u8>,
    /// `KeyOrder::ByHead` of this place, else ascending.
    pub by_head: Option<u8>,
    pub bind: BindSpec,
}

/// One writer per place (transition id = place index) comes first: it fires
/// externally with the binding as the new token (a unit for Counted).
#[derive(Clone, Debug)]
pub struct NetSpec {
    pub places: Vec<(u8, Discipline)>,
    pub transitions: Vec<TSpec>,
}

/// An external firing: an index into `NetSpec::externals` (modulo), a key, a
/// binding.
pub type Call = (usize, u8, u32);

#[derive(Clone, Debug)]
pub struct NetCase {
    pub net: NetSpec,
    pub calls: Vec<Call>,
}

pub const SETTLE_BOUND: usize = 24;

thread_local! {
    static BIND_LOG: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
}

/// Starts a log of the keys the drawn transitions' binds are called with, on
/// this thread.
pub(crate) fn log_binds() {
    BIND_LOG.with(|log| *log.borrow_mut() = Some(Vec::new()));
}

/// Ends the log `log_binds` started.
pub(crate) fn take_bind_log() -> Vec<u8> {
    BIND_LOG.with(|log| log.borrow_mut().take().expect("log_binds started a log"))
}

/// One write into a marking of `keys` keys, on a net whose arcs, bind reads
/// and outputs all stay at their own key and whose binds scan no place.
#[derive(Clone, Debug)]
pub struct WriteCostCase {
    pub net: NetSpec,
    pub keys: u8,
    /// The written row: a place (its writer fires) and a key.
    pub write: (u8, u8),
}

pub fn arb_write_cost_case() -> impl Strategy<Value = WriteCostCase> {
    (arb_net_spec(), 2u8..=24, any::<(u8, u8)>()).prop_map(|(mut net, keys, (p, k))| {
        for t in &mut net.transitions {
            let arcs = t.consumes.iter_mut().chain(&mut t.inhibits);
            let bind = t.bind.reads.iter_mut();
            let outputs = t.bind.outputs.iter_mut().map(|(a, _)| a);
            for arc in arcs.chain(bind).chain(outputs) {
                arc.1 = None;
            }
            t.bind.scan = None;
        }
        let write = (p % net.places.len() as u8, k % keys);
        WriteCostCase { net, keys, write }
    })
}

fn arb_arc(n: u8) -> impl Strategy<Value = ArcS> {
    (0..n, prop::option::weighted(0.3, 0..KEYS))
}

fn arb_tspec(places: Vec<(u8, Discipline)>) -> impl Strategy<Value = TSpec> {
    let n = places.len() as u8;
    let arcs = |max| prop::collection::vec(arb_arc(n), 0..=max);
    let place_set = |max| prop::collection::vec(0..n, 0..=max);
    let out_kind = prop_oneof![
        (0u32..4).prop_map(OutS::New),
        (
            0usize..3,
            prop_oneof![(0usize..3).prop_map(At::Index), Just(At::Back)]
        )
            .prop_map(|(i, at)| OutS::Moved(i, at)),
        Just(OutS::Unit)
    ];
    let outputs = prop::collection::vec(
        (
            arb_arc(n),
            out_kind,
            prop::bool::weighted(0.85),
            prop::bool::weighted(0.5),
        ),
        0..=3,
    );
    let bind = (
        arcs(2),
        prop::option::weighted(0.2, 0..n),
        prop_oneof![Just(Guard::Always), Just(Guard::EvenSum)],
        outputs,
    );
    let shape = (
        prop::bool::weighted(0.6),
        0i32..2,
        arcs(2),
        place_set(1),
        place_set(1),
        arcs(1),
    );
    let faults = (prop::bool::weighted(0.1), prop::bool::weighted(0.1));
    (shape, bind, faults, prop::bool::weighted(0.5)).prop_map(
        move |(shape, bind, (undeclared_read, undeclared_produce), by_head)| {
            let (auto, priority, consumes, extra_reads, mut same_key_reads, inhibits) = shape;
            let (bind_reads, scan, guard, outputs) = bind;
            let mut moved = BTreeSet::new();
            let outputs: Vec<(ArcS, OutS)> = outputs
                .into_iter()
                .map(|(arc, kind, right, requeue)| {
                    // A move back into the consumed row: the requeue of a
                    // failed take.
                    let arc = match kind {
                        OutS::Moved(i, _) if requeue && i < consumes.len() => consumes[i],
                        _ => arc,
                    };
                    let discipline = places[arc.0 as usize].1;
                    let kind = match kind {
                        _ if right && discipline.is_counted() => OutS::Unit,
                        OutS::Unit if right => OutS::New(0),
                        OutS::Moved(i, at) if i < consumes.len() && moved.insert(i) => {
                            let fifo = discipline == Discipline::Fifo;
                            OutS::Moved(i, if right && !fifo { At::Back } else { at })
                        }
                        OutS::Moved(..) => OutS::New(1),
                        kind => kind,
                    };
                    (arc, kind)
                })
                .collect();
            let mut reads: Vec<u8> = bind_reads
                .iter()
                .map(|a| a.0)
                .chain(scan)
                .chain(extra_reads)
                .collect();
            if undeclared_read && !reads.is_empty() {
                let dropped = reads[0];
                reads.retain(|p| *p != dropped);
                same_key_reads.retain(|p| *p != dropped);
            }
            let own_consume = consumes.iter().any(|(_, k)| k.is_none());
            if auto && !own_consume && same_key_reads.is_empty() {
                same_key_reads.push(0);
            }
            let by_head = consumes
                .iter()
                .find(|(p, k)| k.is_none() && !places[*p as usize].1.is_counted())
                .filter(|_| by_head)
                .map(|(p, _)| *p);
            let mut produces: Vec<u8> = outputs.iter().map(|(a, _)| a.0).collect();
            if undeclared_produce && !produces.is_empty() {
                produces.remove(0);
            }
            TSpec {
                trigger: if auto {
                    Trigger::Auto
                } else {
                    Trigger::External
                },
                priority,
                consumes,
                reads,
                same_key_reads,
                inhibits,
                produces,
                by_head,
                bind: BindSpec {
                    reads: bind_reads,
                    scan,
                    guard,
                    outputs,
                },
            }
        },
    )
}

pub fn arb_net_spec() -> impl Strategy<Value = NetSpec> {
    arb_places(4).prop_flat_map(|places| {
        let ts = prop::collection::vec(arb_tspec(places.clone()), 1..=5);
        (Just(places), ts).prop_map(|(places, transitions)| NetSpec {
            places,
            transitions,
        })
    })
}

pub fn arb_net_case() -> impl Strategy<Value = NetCase> {
    let calls = prop::collection::vec((0usize..16, 0..KEYS, 0u32..6), 0..20);
    (arb_net_spec(), calls).prop_map(|(net, calls)| NetCase { net, calls })
}

fn arc(a: &ArcS) -> ArcSpec<TestKinds> {
    ArcSpec {
        place: a.0,
        key: a.1.map_or(KeySel::Own, KeySel::Fixed),
    }
}

fn sum_of(row: Option<RowView<'_, TestKinds>>) -> u64 {
    match row {
        Some(RowView::Tokens(t)) => t.iter().map(|x| u64::from(**x)).sum(),
        Some(RowView::Count(n)) => u64::from(n),
        None => 0,
    }
}

impl NetSpec {
    pub fn build(&self) -> Net<TestKinds> {
        self.build_with_writers(true)
    }

    /// Without writers, places that only the drawn transitions produce, or
    /// none, stay hard to fill.
    pub fn build_with_writers(&self, writers: bool) -> Net<TestKinds> {
        self.try_build_with_writers(writers)
            .expect("the generator draws only nets that build")
    }

    pub fn try_build_with_writers(&self, writers: bool) -> Result<Net<TestKinds>, BuildError<u8>> {
        let mut b = NetBuilder::default();
        for &(p, d) in &self.places {
            b.place(p, d);
        }
        for &(p, d) in self.places.iter().filter(|_| writers) {
            b.transition(Transition {
                name: format!("write{p}"),
                trigger: Trigger::External,
                priority: 0,
                consumes: vec![],
                reads: vec![],
                same_key_reads: vec![],
                inhibits: vec![],
                produces: vec![p],
                key_order: KeyOrder::Ascending,
                bind: Arc::new(move |_, key, binding| {
                    let out = if d.is_counted() {
                        Out::Unit
                    } else {
                        Out::New(*binding.unwrap())
                    };
                    Some(Fire {
                        outputs: vec![(p, *key, out)],
                    })
                }),
            });
        }
        for (i, t) in self.transitions.iter().enumerate() {
            let spec = t.clone();
            b.transition(Transition {
                name: format!("t{i}"),
                trigger: t.trigger,
                priority: t.priority,
                consumes: t.consumes.iter().map(arc).collect(),
                reads: t.reads.clone(),
                same_key_reads: t.same_key_reads.clone(),
                inhibits: t.inhibits.iter().map(arc).collect(),
                produces: t.produces.clone(),
                key_order: t.by_head.map_or(KeyOrder::Ascending, KeyOrder::ByHead),
                bind: Arc::new(move |view, key, binding| {
                    BIND_LOG.with(|log| log.borrow_mut().as_mut().map(|log| log.push(*key)));
                    let row = |a: &ArcS| arc(a).row(key);
                    let mut sum = u64::from(binding.copied().unwrap_or(0));
                    for (p, k) in spec.consumes.iter().chain(&spec.bind.reads).map(row) {
                        sum += sum_of(view.row(&p, &k));
                    }
                    if let Some(p) = spec.bind.scan {
                        sum += view.keys(&p).map_or(0, |ks| ks.len() as u64);
                    }
                    if spec.bind.guard == Guard::EvenSum && sum % 2 == 1 {
                        return None;
                    }
                    let outputs = spec.bind.outputs.iter().map(|(a, o)| {
                        let (p, k) = row(a);
                        let out = match o {
                            OutS::New(off) => Out::New((sum as u32).wrapping_add(*off)),
                            OutS::Moved(i, at) => Out::Moved { from: *i, at: *at },
                            OutS::Unit => Out::Unit,
                        };
                        (p, k, out)
                    });
                    Some(Fire {
                        outputs: outputs.collect(),
                    })
                }),
            });
        }
        b.build()
    }

    pub fn externals(&self) -> Vec<TransitionId> {
        let n = self.places.len();
        let generated = self
            .transitions
            .iter()
            .enumerate()
            .filter(|(_, t)| t.trigger == Trigger::External);
        (0..n)
            .map(TransitionId)
            .chain(generated.map(|(i, _)| TransitionId(n + i)))
            .collect()
    }
}

/// A drawn net whose transition `transition` (an index into
/// `NetSpec::transitions`) orders its keys by the head of any drawn place.
#[derive(Clone, Debug)]
pub struct ByHeadCase {
    pub net: NetSpec,
    pub transition: usize,
    pub place: u8,
}

pub fn arb_by_head_case() -> impl Strategy<Value = ByHeadCase> {
    (
        arb_net_spec(),
        any::<prop::sample::Index>(),
        any::<prop::sample::Index>(),
    )
        .prop_map(|(mut net, t, p)| {
            let transition = t.index(net.transitions.len());
            let place = net.places[p.index(net.places.len())].0;
            net.transitions[transition].by_head = Some(place);
            ByHeadCase {
                net,
                transition,
                place,
            }
        })
}

/// A goal pair over a drawn net and marking.
#[derive(Clone, Debug)]
pub struct PlanCase {
    pub net: NetSpec,
    pub writers: bool,
    /// Tokens (Counted: units) per row, capped by the discipline when seeded.
    pub marking: Vec<((u8, u8), u32)>,
    /// An index into the built net's transitions (modulo).
    pub goal: usize,
    pub key: u8,
}

/// Each place in at most one need slot (consume or same-key read) of the
/// whole net, every consume at its own key: no two needs share a row.
fn without_contention(mut net: NetSpec) -> NetSpec {
    let mut used = BTreeSet::new();
    for t in &mut net.transitions {
        t.consumes.retain(|a| used.insert(a.0));
        t.by_head = t.by_head.filter(|p| t.consumes.iter().any(|a| a.0 == *p));
        for a in &mut t.consumes {
            a.1 = None;
        }
        t.same_key_reads.retain(|p| used.insert(*p));
        if t.trigger == Trigger::Auto && t.consumes.is_empty() && t.same_key_reads.is_empty() {
            t.trigger = Trigger::External;
        }
    }
    net
}

pub fn arb_plan_case() -> impl Strategy<Value = PlanCase> {
    let net = (arb_net_spec(), any::<bool>())
        .prop_map(|(net, free)| if free { without_contention(net) } else { net });
    let marking = prop::collection::vec(((0u8..4, 0..KEYS), 1u32..=2), 0..=4);
    (net, any::<bool>(), marking, 0usize..16, 0..KEYS).prop_map(
        |(net, writers, marking, goal, key)| {
            let n = net.places.len() as u8;
            let marking = marking.into_iter().filter(|((p, _), _)| *p < n).collect();
            PlanCase {
                net,
                writers,
                marking,
                goal,
                key,
            }
        },
    )
}

/// One need place of a drawn discipline, needed by 1..=3 consume arcs of the
/// goal and filled by an external writer, with a marking of 0..=3 tokens
/// (capped by the discipline when seeded).
pub fn arb_capped_need_case() -> impl Strategy<Value = (Discipline, usize, u32)> {
    (arb_discipline(), 1usize..=3, 0u32..=3)
}

/// One step of a restore case: a write appends a newer token to the feed, a
/// take moves the feed's head into a free Running row, a fail moves an open
/// take's token back, a commit ends an open take with its token gone. Fail
/// and Commit pick an open take by index modulo the open count, oldest first.
#[derive(Clone, Debug)]
pub enum RestoreOp {
    Write,
    Take,
    Fail(usize),
    Commit(usize),
}

pub fn arb_restore_ops() -> impl Strategy<Value = Vec<RestoreOp>> {
    let op = prop_oneof![
        Just(RestoreOp::Write),
        Just(RestoreOp::Take),
        (0usize..3).prop_map(RestoreOp::Fail),
        (0usize..3).prop_map(RestoreOp::Commit),
    ];
    prop::collection::vec(op, 0..24)
}

pub const FEED: u8 = 0;
pub const RUNNING: u8 = 1;
/// The feed's only row.
pub const FEED_KEY: u8 = 0;

/// The external transitions of the restore net, by id.
pub struct RestoreNet {
    pub net: Net<TestKinds>,
    pub write: TransitionId,
    pub take: TransitionId,
    pub fail: TransitionId,
    pub commit: TransitionId,
}

/// A Fifo feed whose tokens grow with write order; a take moves the head into
/// `Running[key]`; a fail puts it back at the index its write order gives.
pub fn restore_net() -> RestoreNet {
    let mut b = NetBuilder::default();
    b.place(FEED, Discipline::Fifo);
    b.place(RUNNING, Discipline::Single);
    let feed = ArcSpec {
        place: FEED,
        key: KeySel::Fixed(FEED_KEY),
    };
    let external = |name: &str| Transition {
        name: name.into(),
        trigger: Trigger::External,
        priority: 0,
        consumes: vec![],
        reads: vec![],
        same_key_reads: vec![],
        inhibits: vec![],
        produces: vec![],
        key_order: KeyOrder::Ascending,
        bind: Arc::new(|_, _, _| None),
    };
    let write = b.transition(Transition {
        produces: vec![FEED],
        bind: Arc::new(|_, _, binding| {
            Some(Fire {
                outputs: vec![(FEED, FEED_KEY, Out::New(*binding.unwrap()))],
            })
        }),
        ..external("write")
    });
    let take = b.transition(Transition {
        consumes: vec![feed.clone()],
        produces: vec![RUNNING],
        bind: Arc::new(|_, key, _| {
            Some(Fire {
                outputs: vec![(
                    RUNNING,
                    *key,
                    Out::Moved {
                        from: 0,
                        at: At::Back,
                    },
                )],
            })
        }),
        ..external("take")
    });
    let fail = b.transition(Transition {
        consumes: vec![ArcSpec {
            place: RUNNING,
            key: KeySel::Own,
        }],
        reads: vec![FEED],
        produces: vec![FEED],
        bind: Arc::new(|view, key, _| {
            let Some(RowView::Tokens(held)) = view.row(&RUNNING, key) else {
                unreachable!("Running is a token place the fail consumes")
            };
            let token = *held[0];
            let Some(RowView::Tokens(feed)) = view.row(&FEED, &FEED_KEY) else {
                unreachable!("the fail reads the feed")
            };
            let index = feed.iter().filter(|t| ***t < token).count();
            Some(Fire {
                outputs: vec![(
                    FEED,
                    FEED_KEY,
                    Out::Moved {
                        from: 0,
                        at: At::Index(index),
                    },
                )],
            })
        }),
        ..external("fail")
    });
    let commit = b.transition(Transition {
        consumes: vec![ArcSpec {
            place: RUNNING,
            key: KeySel::Own,
        }],
        bind: Arc::new(|_, _, _| Some(Fire { outputs: vec![] })),
        ..external("commit")
    });
    RestoreNet {
        net: b.build().expect("the restore net builds"),
        write,
        take,
        fail,
        commit,
    }
}

/// One step of a waiter case: a key starts waiting with a token newer than
/// every earlier one, a unit frees up in the pool, a key that holds a unit
/// ends and returns nothing. Arrive and Done of a busy or idle key do nothing.
#[derive(Clone, Debug)]
pub enum WaiterOp {
    Arrive(u8),
    Free,
    Done(u8),
}

pub fn arb_waiter_ops() -> impl Strategy<Value = Vec<WaiterOp>> {
    let op = prop_oneof![
        (0..KEYS).prop_map(WaiterOp::Arrive),
        Just(WaiterOp::Free),
        (0..KEYS).prop_map(WaiterOp::Done),
    ];
    prop::collection::vec(op, 0..24)
}

pub const WAIT: u8 = 0;
pub const POOL: u8 = 1;
pub const HELD: u8 = 2;
pub const POOL_SIZE: u32 = 2;
/// The pool's only row.
pub const POOL_KEY: u8 = 0;

pub struct WaiterNet {
    pub net: Net<TestKinds>,
    pub arrive: TransitionId,
    pub free: TransitionId,
    pub done: TransitionId,
}

/// Keys wait in `WAIT[key]`; the auto `take` moves a waiter into `HELD[key]`
/// for one pool unit, trying keys by the arrival of their waiting token.
pub fn waiter_net() -> WaiterNet {
    let mut b = NetBuilder::default();
    b.place(WAIT, Discipline::Single);
    b.place(POOL, Discipline::Counted { size: POOL_SIZE });
    b.place(HELD, Discipline::Single);
    let own = |place| ArcSpec {
        place,
        key: KeySel::Own,
    };
    let external = |name: &str| Transition {
        name: name.into(),
        trigger: Trigger::External,
        priority: 0,
        consumes: vec![],
        reads: vec![],
        same_key_reads: vec![],
        inhibits: vec![],
        produces: vec![],
        key_order: KeyOrder::Ascending,
        bind: Arc::new(|_, _, _| None),
    };
    let arrive = b.transition(Transition {
        produces: vec![WAIT],
        bind: Arc::new(|_, key, binding| {
            Some(Fire {
                outputs: vec![(WAIT, *key, Out::New(*binding.unwrap()))],
            })
        }),
        ..external("arrive")
    });
    let free = b.transition(Transition {
        produces: vec![POOL],
        bind: Arc::new(|_, _, _| {
            Some(Fire {
                outputs: vec![(POOL, POOL_KEY, Out::Unit)],
            })
        }),
        ..external("free")
    });
    let done = b.transition(Transition {
        consumes: vec![own(HELD)],
        bind: Arc::new(|_, _, _| Some(Fire { outputs: vec![] })),
        ..external("done")
    });
    b.transition(Transition {
        trigger: Trigger::Auto,
        consumes: vec![
            own(WAIT),
            ArcSpec {
                place: POOL,
                key: KeySel::Fixed(POOL_KEY),
            },
        ],
        produces: vec![HELD],
        key_order: KeyOrder::ByHead(WAIT),
        bind: Arc::new(|_, key, _| {
            Some(Fire {
                outputs: vec![(
                    HELD,
                    *key,
                    Out::Moved {
                        from: 0,
                        at: At::Back,
                    },
                )],
            })
        }),
        ..external("take")
    });
    WaiterNet {
        net: b.build().expect("the waiter net builds"),
        arrive,
        free,
        done,
    }
}
