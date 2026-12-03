//! The drawn-net generator: net files of every place capacity, arc kind,
//! trigger, receiver, timer and probe, with refused names among them.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::LazyLock;

use proptest::prelude::*;

use crate::generate;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cap {
    Single,
    Register,
    Fifo,
    Pool(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recv {
    Keyed,
    StateProbe,
    None,
}

#[derive(Clone, Debug, Default)]
pub struct Timers {
    pub run: Option<u32>,
    pub abandon: Option<u32>,
    pub retry: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct T {
    pub name: String,
    pub auto: bool,
    pub priority: i32,
    pub consumes: Vec<usize>,
    pub reads: Vec<usize>,
    pub inhibits: Vec<usize>,
    pub produces: Vec<usize>,
    pub facts: Vec<usize>,
    pub on_failure: Option<usize>,
    pub on_timeout: Option<usize>,
    pub effect: Option<(String, Recv)>,
    pub timers: Timers,
}

#[derive(Clone, Debug)]
pub struct Net {
    pub places: Vec<(String, Cap)>,
    pub transitions: Vec<T>,
    pub probes: Vec<usize>,
}

/// Names that are no TLA+ identifier, or that a generated identifier already
/// is, whatever else the net holds.
pub const BAD_NAMES: &[&str] = &["Init", "s", "IF", "bad-name", "WF_x", "Outcomes", "vars"];
pub const BAD_EFFECTS: &[&str] = &["run-job", "CASE"];
pub const BAD_TRANSITIONS: &[&str] = &["x y", "T-1"];
/// What TLC.tla of the pinned tla2tools jar exports.
pub const TLC_NAMES: &[&str] = &[
    "Print",
    "PrintT",
    "Assert",
    "JavaTime",
    "TLCGet",
    "TLCSet",
    "Permutations",
    "SortSeq",
    "RandomElement",
    "Any",
    "ToString",
    "TLCEval",
];

pub fn manifest_dir() -> PathBuf {
    PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR at run time"),
    )
}

/// The names the hand-written modules over the generated work-runtime modules
/// declare (definitions and constants), and TLC's names when one extends TLC.
pub fn environment_names() -> Vec<String> {
    let dir = manifest_dir().join("../../docs/Testing/ModelChecking");
    let generated = ["WorkRuntimeShape", "WorkRuntimeNet"];
    let mut names = std::collections::BTreeSet::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let module = path.file_stem().unwrap().to_str().unwrap().to_owned();
        if path.extension().is_none_or(|e| e != "tla") || generated.contains(&module.as_str()) {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let extends: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix("EXTENDS "))
            .flat_map(|l| l.split(',').map(str::trim))
            .collect();
        if !extends.iter().any(|m| m.starts_with("WorkRuntime")) {
            continue;
        }
        if extends.contains(&"TLC") {
            names.extend(TLC_NAMES.iter().map(|n| n.to_string()));
        }
        for line in text.lines() {
            if let Some(constants) = line
                .strip_prefix("CONSTANTS ")
                .or_else(|| line.strip_prefix("CONSTANT "))
            {
                names.extend(constants.split(',').map(|c| c.trim().to_owned()));
                continue;
            }
            let name: String = line
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            let rest = line[name.len()..].trim_start();
            let defines =
                rest.starts_with("==") || (rest.starts_with(['(', '[']) && rest.contains("=="));
            if name.starts_with(|c: char| c.is_ascii_alphabetic()) && defines {
                names.insert(name);
            }
        }
    }
    names.into_iter().collect()
}

/// Place names the generator must refuse: the bad names and every name of the
/// hand-written modules.
pub static REFUSED_PLACES: LazyLock<Vec<String>> = LazyLock::new(|| {
    BAD_NAMES
        .iter()
        .map(|n| n.to_string())
        .chain(environment_names())
        .collect()
});

impl Net {
    pub fn bad_names(&self) -> Vec<&str> {
        let places = self.places.iter().map(|(n, _)| n.as_str());
        let transitions = self.transitions.iter().map(|t| t.name.as_str());
        let effects = self
            .transitions
            .iter()
            .filter_map(|t| t.effect.as_ref())
            .map(|(e, _)| e.as_str());
        places
            .chain(transitions)
            .chain(effects)
            .filter(|n| {
                REFUSED_PLACES.iter().any(|b| b == n)
                    || BAD_EFFECTS.contains(n)
                    || BAD_TRANSITIONS.contains(n)
            })
            .collect()
    }

    pub fn yaml(&self) -> String {
        let p = |i: &usize| format!("\"{}\"", self.places[*i].0);
        let list = |w: &mut String, key: &str, is: &[usize]| {
            if !is.is_empty() {
                writeln!(w, "    {key}:").unwrap();
                for i in is {
                    writeln!(w, "    - {}", p(i)).unwrap();
                }
            }
        };
        let mut w = String::new();
        writeln!(w, "name: drawn\nplaces:").unwrap();
        for (name, cap) in &self.places {
            let cap = match cap {
                Cap::Single => "capacity: single".to_owned(),
                Cap::Register => "capacity: register".to_owned(),
                Cap::Fifo => "capacity: fifo".to_owned(),
                Cap::Pool(n) => format!("capacity: fifo\n    pool: {n}"),
            };
            writeln!(w, "  \"{name}\":\n    {cap}").unwrap();
        }
        writeln!(
            w,
            "transitions:{}",
            if self.transitions.is_empty() {
                " {}"
            } else {
                ""
            }
        )
        .unwrap();
        for t in &self.transitions {
            writeln!(w, "  \"{}\":", t.name).unwrap();
            writeln!(w, "    trigger: {}", if t.auto { "auto" } else { "manual" }).unwrap();
            writeln!(w, "    priority: {}", t.priority).unwrap();
            list(&mut w, "consumes", &t.consumes);
            list(&mut w, "reads", &t.reads);
            list(&mut w, "inhibits", &t.inhibits);
            list(&mut w, "produces", &t.produces);
            list(&mut w, "facts", &t.facts);
            if let Some(i) = &t.on_failure {
                writeln!(w, "    on_failure: {}", p(i)).unwrap();
            }
            if let Some(i) = &t.on_timeout {
                writeln!(w, "    on_timeout: {}", p(i)).unwrap();
            }
            if let Some((effect, recv)) = &t.effect {
                let recv = match recv {
                    Recv::Keyed => "keyed",
                    Recv::StateProbe => "state_probe",
                    Recv::None => "none",
                };
                writeln!(w, "    effect: \"{effect}\"\n    receiver: {recv}").unwrap();
            }
            let tm = &t.timers;
            if tm.run.is_some() || tm.abandon.is_some() || tm.retry.is_some() {
                writeln!(w, "    timers:").unwrap();
                if let Some(m) = tm.run {
                    writeln!(w, "      run: {m}m").unwrap();
                }
                if let Some(m) = tm.abandon {
                    writeln!(w, "      abandon: {m}m").unwrap();
                }
                if let Some(n) = tm.retry {
                    writeln!(w, "      count_bound: {n}\n      backoff: 1m").unwrap();
                }
            }
        }
        let command = "    command:\n      argv:\n      - \"true\"\n      working_dir: .\n      env_allow: []\n      timeout: 1m\n";
        let effects: Vec<&String> = self
            .transitions
            .iter()
            .filter_map(|t| t.effect.as_ref())
            .map(|(e, _)| e)
            .collect();
        if !effects.is_empty() {
            writeln!(w, "effects:").unwrap();
            for e in effects
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
            {
                write!(w, "  \"{e}\":\n    kind: shell\n{command}").unwrap();
                writeln!(w, "    log_path: \"log/{{attempt}}.log\"\n    exit_codes:\n      done: [0]\n      failed: [1]\n      other: outcome_unknown").unwrap();
            }
        }
        if !self.probes.is_empty() {
            writeln!(w, "probes:").unwrap();
            for (k, i) in self.probes.iter().enumerate() {
                write!(w, "  probe{k}:\n{command}").unwrap();
                writeln!(
                    w,
                    "    interval: 1m\n    facts_into: {}\n    subject_field: id",
                    p(i)
                )
                .unwrap();
            }
        }
        w
    }
}

pub fn place_name(i: usize, bad: Option<usize>) -> String {
    bad.map_or_else(|| format!("P{i}"), |b| REFUSED_PLACES[b].clone())
}

pub fn cap() -> impl Strategy<Value = Cap> {
    prop_oneof![
        Just(Cap::Single),
        Just(Cap::Register),
        Just(Cap::Fifo),
        (1u32..=5).prop_map(Cap::Pool),
    ]
}

pub fn transition(index: usize, places: usize) -> impl Strategy<Value = T> {
    let role = prop::collection::vec((0u8..4, 0u8..4), places);
    let ports = (prop::option::of(0..places), prop::option::of(0..places));
    let effect = prop::option::of((
        prop_oneof![9 => Just(None), 1 => (0..BAD_EFFECTS.len()).prop_map(Some)],
        prop_oneof![Just(Recv::Keyed), Just(Recv::StateProbe), Just(Recv::None)],
    ));
    let timers = (
        prop::option::of(1u32..4),
        prop::option::of(1u32..4),
        prop::option::of(1u32..4),
    );
    let named = prop_oneof![19 => Just(None), 1 => (0..BAD_TRANSITIONS.len()).prop_map(Some)];
    (
        any::<bool>(),
        -1i32..3,
        role,
        0..places,
        ports,
        effect,
        timers,
        named,
    )
        .prop_map(
            move |(
                auto,
                priority,
                role,
                forced,
                (on_failure, on_timeout),
                effect,
                (run, abandon, retry),
                named,
            )| {
                let input =
                    |r: u8| -> Vec<usize> { (0..places).filter(|i| role[*i].0 == r).collect() };
                let output = |bit: u8| -> Vec<usize> {
                    (0..places).filter(|i| role[*i].1 & bit != 0).collect()
                };
                let (mut consumes, reads, inhibits) = (input(1), input(2), input(3));
                let (produces, facts) = (output(1), output(2));
                if consumes.is_empty() && reads.is_empty() && inhibits.is_empty() {
                    consumes.push(forced);
                }
                let effect = effect.map(|(bad, recv)| {
                    (
                        bad.map_or_else(|| format!("e{index}"), |b| BAD_EFFECTS[b].to_owned()),
                        recv,
                    )
                });
                let keyed = matches!(effect, Some((_, Recv::Keyed)));
                T {
                    name: named
                        .map_or_else(|| format!("T{index}"), |b| BAD_TRANSITIONS[b].to_owned()),
                    auto,
                    priority,
                    consumes,
                    reads,
                    inhibits,
                    produces,
                    facts,
                    on_failure,
                    on_timeout,
                    effect,
                    timers: Timers {
                        run,
                        abandon,
                        retry: retry.or(keyed.then_some(2)),
                    },
                }
            },
        )
}

pub fn net() -> impl Strategy<Value = Net> {
    (1usize..=12, 0usize..=10).prop_flat_map(|(np, nt)| {
        let names = prop::collection::vec(
            prop_oneof![19 => Just(None), 1 => (0..REFUSED_PLACES.len()).prop_map(Some)],
            np,
        );
        let caps = prop::collection::vec(cap(), np);
        let ts: Vec<_> = (0..nt).map(|i| transition(i, np)).collect();
        let probes = prop::collection::vec(0..np, 0..=7);
        (names, caps, ts, probes).prop_map(|(names, caps, transitions, probes)| {
            let mut seen = std::collections::BTreeSet::new();
            let places = names
                .into_iter()
                .zip(caps)
                .enumerate()
                .map(|(i, (bad, cap))| {
                    let name = place_name(i, bad);
                    let name = if seen.insert(name.clone()) {
                        name
                    } else {
                        format!("P{i}")
                    };
                    (name, cap)
                })
                .collect();
            let mut tnames = std::collections::BTreeSet::new();
            let transitions = transitions
                .into_iter()
                .enumerate()
                .map(|(i, mut t)| {
                    if !tnames.insert(t.name.clone()) {
                        t.name = format!("T{i}");
                    }
                    t
                })
                .collect();
            Net {
                places,
                transitions,
                probes,
            }
        })
    })
}

/// A drawn net and, in half of the nets where an effectful transition takes
/// a non-pool place, one more pure auto reader of that place: a reader that
/// an open take holds (`add_held_reader`).
pub fn with_held_reader() -> impl Strategy<Value = Net> {
    net().prop_flat_map(|net| {
        let takes: Vec<(usize, usize, usize)> = net
            .transitions
            .iter()
            .enumerate()
            .filter(|(_, t)| t.effect.is_some())
            .flat_map(|(i, t)| t.consumes.iter().map(move |p| (i, *p)))
            .filter(|(_, p)| !matches!(net.places[*p].1, Cap::Pool(_)))
            .flat_map(|(i, p)| {
                (0..net.places.len())
                    .filter(move |q| *q != p)
                    .map(move |q| (i, p, q))
            })
            .filter(|(_, _, q)| !matches!(net.places[*q].1, Cap::Pool(_)))
            .collect();
        let held = if takes.is_empty() {
            Just(None).boxed()
        } else {
            prop_oneof![Just(None), prop::sample::select(takes).prop_map(Some)].boxed()
        };
        (Just(net), held, any::<bool>()).prop_map(|(mut net, held, inhibits)| {
            if let Some((taker, p, q)) = held {
                add_held_reader(&mut net, taker, p, q, inhibits);
            }
            net
        })
    })
}

/// Adds a pure auto reader of `p`, which `taker` takes: it reads `p`, or
/// inhibits it and reads a new place that `taker` reads too, its subject.
/// It produces into `q` and inhibits `q`, so its own firing disables it.
fn add_held_reader(net: &mut Net, taker: usize, p: usize, q: usize, inhibits: bool) {
    let reads = if inhibits {
        let r = net.places.len();
        net.places.push((format!("P{r}"), Cap::Single));
        net.transitions[taker].reads.push(r);
        vec![r]
    } else {
        vec![p]
    };
    let name = format!("T{}", net.transitions.len());
    net.transitions.push(T {
        consumes: vec![],
        reads,
        inhibits: if inhibits { vec![p, q] } else { vec![q] },
        produces: vec![q],
        ..t(&name)
    });
}

/// A net that the generator models by construction: an effectful
/// transition takes a place outside pools, and a pure auto reader of that
/// place is held by the open take (`add_held_reader`).
pub fn held_reader_class() -> impl Strategy<Value = Net> {
    let take_cap = prop_oneof![Just(Cap::Single), Just(Cap::Register), Just(Cap::Fifo)];
    let out_cap = prop_oneof![Just(Cap::Single), Just(Cap::Register), Just(Cap::Fifo)];
    let recv = prop_oneof![Just(Recv::Keyed), Just(Recv::StateProbe), Just(Recv::None)];
    (take_cap, out_cap, any::<bool>(), recv, any::<bool>()).prop_map(
        |(take_cap, out_cap, auto, recv, inhibits)| {
            let keyed = matches!(recv, Recv::Keyed);
            let mut net = Net {
                places: vec![("P0".to_owned(), take_cap), ("P1".to_owned(), out_cap)],
                transitions: vec![T {
                    auto,
                    effect: Some(("e0".to_owned(), recv)),
                    timers: Timers {
                        retry: keyed.then_some(2),
                        ..Timers::default()
                    },
                    ..t("T0")
                }],
                probes: vec![],
            };
            add_held_reader(&mut net, 0, 0, 1, inhibits);
            net
        },
    )
}

/// A net that the generator models by construction: an effectful
/// transition takes a pool token, and a second effectful transition of the
/// same subject puts into that pool by a fact or by its failure port.
pub fn pool_put_class() -> impl Strategy<Value = Net> {
    let row_cap = || prop_oneof![Just(Cap::Single), Just(Cap::Register), Just(Cap::Fifo)];
    let recv = || prop_oneof![Just(Recv::Keyed), Just(Recv::StateProbe), Just(Recv::None)];
    let effectful = |name: &str, auto: bool, recv: Recv| {
        let keyed = matches!(recv, Recv::Keyed);
        T {
            auto,
            effect: Some((format!("e{}", &name[1..]), recv)),
            timers: Timers {
                retry: keyed.then_some(2),
                ..Timers::default()
            },
            ..t(name)
        }
    };
    (
        (row_cap(), 1u32..=3, row_cap()),
        (any::<bool>(), recv(), any::<bool>(), recv()),
        any::<bool>(),
    )
        .prop_map(
            move |((subject_cap, size, read_cap), (u_auto, u_recv, t_auto, t_recv), by_port)| {
                let taker = T {
                    consumes: vec![1],
                    reads: vec![0],
                    ..effectful("T0", u_auto, u_recv)
                };
                let putter = T {
                    consumes: vec![],
                    reads: vec![2],
                    facts: if by_port { vec![] } else { vec![1] },
                    on_failure: by_port.then_some(1),
                    ..effectful("T1", t_auto, t_recv)
                };
                Net {
                    places: vec![
                        ("P0".to_owned(), subject_cap),
                        ("P1".to_owned(), Cap::Pool(size)),
                        ("P2".to_owned(), read_cap),
                    ],
                    transitions: vec![taker, putter],
                    probes: vec![],
                }
            },
        )
}

/// A commit of the front attempt of `t`, while a newer attempt of `t` for
/// the same subject is parked or runs, of a FIFO take of `p` that holds a pure
/// reader: the executor records the reader, the spec keeps it held. Dropped
/// once release_held keeps a FIFO hold beside a newer attempt.
pub fn front_commit_releases_fifo_hold(net: &Net, t: &str, p: &str) -> bool {
    let i = net
        .places
        .iter()
        .position(|(n, _)| n == p)
        .unwrap_or_else(|| panic!("a held reader waits on {p}, no place of the net"));
    matches!(net.places[i].1, Cap::Fifo)
        && net
            .transitions
            .iter()
            .any(|u| u.name == t && u.effect.is_some() && u.consumes.contains(&i))
        && net.transitions.iter().any(|u| {
            u.effect.is_none()
                && u.consumes.is_empty()
                && (u.reads.contains(&i) || u.inhibits.contains(&i))
        })
}

pub fn t(name: &str) -> T {
    T {
        name: name.to_owned(),
        auto: true,
        priority: 0,
        consumes: vec![0],
        reads: vec![],
        inhibits: vec![],
        produces: vec![],
        facts: vec![],
        on_failure: None,
        on_timeout: None,
        effect: None,
        timers: Timers::default(),
    }
}

pub fn two_places(cap: Cap, transitions: Vec<T>) -> Net {
    Net {
        places: vec![("P0".to_owned(), cap), ("P1".to_owned(), Cap::Single)],
        transitions,
        probes: vec![],
    }
}

/// One net per place capacity, arc kind, trigger, receiver, timer and probe,
/// and per kind of refused name.
pub fn fixed() -> Vec<Net> {
    let mut nets = vec![];
    for cap in [Cap::Single, Cap::Register, Cap::Fifo, Cap::Pool(2)] {
        nets.push(two_places(
            cap,
            vec![T {
                produces: vec![1],
                ..t("T0")
            }],
        ));
    }
    nets.push(two_places(
        Cap::Single,
        vec![T {
            consumes: vec![],
            reads: vec![0],
            ..t("T0")
        }],
    ));
    nets.push(two_places(
        Cap::Single,
        vec![T {
            consumes: vec![],
            inhibits: vec![0],
            ..t("T0")
        }],
    ));
    nets.push(two_places(
        Cap::Single,
        vec![T {
            facts: vec![1],
            ..t("T0")
        }],
    ));
    for input in 0..3 {
        for outputs in [&[0][..], &[1], &[0, 1]] {
            let mut t0 = T {
                consumes: vec![],
                ..t("T0")
            };
            [&mut t0.consumes, &mut t0.reads, &mut t0.inhibits][input].push(1);
            for &output in outputs {
                [&mut t0.produces, &mut t0.facts][output].push(1);
            }
            nets.push(two_places(Cap::Single, vec![t0]));
        }
    }
    nets.push(two_places(
        Cap::Single,
        vec![T {
            auto: false,
            produces: vec![1],
            ..t("T0")
        }],
    ));
    for recv in [Recv::Keyed, Recv::StateProbe, Recv::None] {
        let effectful = T {
            effect: Some(("e0".to_owned(), recv)),
            on_failure: Some(1),
            on_timeout: Some(1),
            produces: vec![1],
            timers: Timers {
                run: Some(1),
                abandon: Some(2),
                retry: Some(2),
            },
            ..t("T0")
        };
        nets.push(two_places(Cap::Pool(1), vec![effectful]));
    }
    nets.push(two_places(
        Cap::Fifo,
        vec![T {
            effect: Some(("e0".to_owned(), Recv::None)),
            timers: Timers {
                run: Some(3),
                abandon: Some(1),
                retry: None,
            },
            ..t("T0")
        }],
    ));
    nets.push(Net {
        probes: vec![0, 1],
        ..two_places(
            Cap::Register,
            vec![T {
                reads: vec![1],
                consumes: vec![],
                ..t("T0")
            }],
        )
    });
    for cap in [Cap::Single, Cap::Register, Cap::Fifo, Cap::Pool(2)] {
        for reader_effect in [None, Some(("e1".to_owned(), Recv::None))] {
            nets.push(two_places(
                cap,
                vec![
                    T {
                        effect: Some(("e0".to_owned(), Recv::Keyed)),
                        on_failure: Some(0),
                        produces: vec![1],
                        timers: Timers {
                            retry: Some(2),
                            ..Timers::default()
                        },
                        ..t("T0")
                    },
                    T {
                        consumes: vec![],
                        inhibits: vec![0],
                        produces: vec![0],
                        effect: reader_effect.clone(),
                        ..t("T1")
                    },
                ],
            ));
            nets.push(two_places(
                cap,
                vec![
                    T {
                        effect: Some(("e0".to_owned(), Recv::Keyed)),
                        on_failure: Some(0),
                        produces: vec![1],
                        timers: Timers {
                            retry: Some(2),
                            ..Timers::default()
                        },
                        ..t("T0")
                    },
                    T {
                        consumes: vec![],
                        reads: vec![0],
                        produces: vec![1],
                        effect: reader_effect.clone(),
                        ..t("T1")
                    },
                ],
            ));
        }
    }
    nets.push(two_places(Cap::Single, vec![]));
    for bad in REFUSED_PLACES.iter() {
        let mut net = two_places(Cap::Single, vec![t("T0")]);
        net.places[1].0 = bad.clone();
        nets.push(net);
    }
    for bad in BAD_TRANSITIONS {
        nets.push(two_places(Cap::Single, vec![t(bad)]));
    }
    for bad in BAD_EFFECTS {
        nets.push(two_places(
            Cap::Single,
            vec![T {
                effect: Some((bad.to_string(), Recv::None)),
                ..t("T0")
            }],
        ));
    }
    nets
}

/// An environment of the shape the hand-written ones have: outcomes keyed by
/// effect name, written places from the shape module, and every other name the
/// hand-written modules declare.
pub fn env(net: &Net) -> String {
    let effects: std::collections::BTreeSet<&str> = net
        .transitions
        .iter()
        .filter_map(|t| t.effect.as_ref())
        .map(|(e, _)| e.as_str())
        .collect();
    let all = r#"{"ok", "failed", "failed_retryable", "unknown"}"#;
    let outcomes = if effects.is_empty() {
        "<<>>".to_owned()
    } else {
        let fields: Vec<String> = effects.iter().map(|e| format!("{e} |-> {all}")).collect();
        format!("[{}]", fields.join(", "))
    };
    let manual: Vec<String> = net
        .transitions
        .iter()
        .map(|t| format!("\"{}\"", t.name))
        .collect();
    let defined = [
        "EffectOutcomes",
        "Outcomes",
        "Written",
        "Retracted",
        "Manual",
        "Timers",
        "Resolutions",
    ];
    let others: String = environment_names()
        .into_iter()
        .filter(|n| !defined.contains(&n.as_str()))
        .map(|n| format!("{n} == TRUE\n"))
        .collect();
    format!(
        "---- MODULE DrawnEnv ----\nEXTENDS DrawnShape\n{others}EffectOutcomes == {outcomes}\n\
         Outcomes == [t \\in DOMAIN EffectOf |-> EffectOutcomes[EffectOf[t]]]\n\
         Written == ProbePlaces \\cup InputPlaces\nRetracted == Written\nManual == {{{}}}\n\
         Timers == {{\"run\", \"abandon\", \"retry\"}}\nResolutions == {{\"verify\", \"retry\", \"drop\"}}\n====\n",
        manual.join(", ")
    )
}

pub const NAMES: generate::Names<'static> = generate::Names {
    source: "drawn.yaml",
    shape: "DrawnShape",
    env: "DrawnEnv",
    behaviour: "DrawnNet",
};
