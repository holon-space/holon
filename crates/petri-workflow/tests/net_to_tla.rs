//! Drawn net files through the loader and the TLA+ generator: every net the
//! loader accepts becomes modules SANY parses, or an `Err` that names the
//! construct the modules cannot express. Never a module SANY refuses.
//!
//! SANY is java: TLA2TOOLS_JAR names the jar (run.py sets it), so the test is
//! ignored in a plain `cargo test`.

#[path = "../examples/net_to_tla/generate.rs"]
#[allow(dead_code)]
mod generate;

use std::fmt::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::LazyLock;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cap {
    Single,
    Register,
    Fifo,
    Pool(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Recv {
    Keyed,
    StateProbe,
    None,
}

#[derive(Clone, Debug, Default)]
struct Timers {
    run: Option<u32>,
    abandon: Option<u32>,
    retry: Option<u32>,
}

#[derive(Clone, Debug)]
struct T {
    name: String,
    auto: bool,
    priority: i32,
    consumes: Vec<usize>,
    reads: Vec<usize>,
    inhibits: Vec<usize>,
    produces: Vec<usize>,
    facts: Vec<usize>,
    on_failure: Option<usize>,
    on_timeout: Option<usize>,
    effect: Option<(String, Recv)>,
    timers: Timers,
}

#[derive(Clone, Debug)]
struct Net {
    places: Vec<(String, Cap)>,
    transitions: Vec<T>,
    probes: Vec<usize>,
}

/// Names that are no TLA+ identifier, or that a generated identifier already
/// is, whatever else the net holds.
const BAD_NAMES: &[&str] = &["Init", "s", "IF", "bad-name", "WF_x", "Outcomes", "vars"];
const BAD_EFFECTS: &[&str] = &["run-job", "CASE"];
const BAD_TRANSITIONS: &[&str] = &["x y", "T-1"];
/// What TLC.tla of the pinned tla2tools jar exports.
const TLC_NAMES: &[&str] = &[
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

/// The names the hand-written modules over the generated work-runtime modules
/// declare (definitions and constants), and TLC's names when one extends TLC.
fn environment_names() -> Vec<String> {
    let manifest =
        std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR at run time");
    let dir = Path::new(&manifest).join("../../docs/Testing/ModelChecking");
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
static REFUSED_PLACES: LazyLock<Vec<String>> = LazyLock::new(|| {
    BAD_NAMES
        .iter()
        .map(|n| n.to_string())
        .chain(environment_names())
        .collect()
});

impl Net {
    fn bad_names(&self) -> Vec<&str> {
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

    fn yaml(&self) -> String {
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

/// A transition that reads or inhibits, and does not consume, a place
/// another effectful transition takes: the take's open attempt holds its
/// binding.
struct Hold {
    reader: String,
    place: String,
    take: String,
    single_token: bool,
    reader_effectful: bool,
}

impl Net {
    fn holds(&self) -> Vec<Hold> {
        let mut holds = vec![];
        for t in &self.transitions {
            let mut rows: Vec<usize> = t.reads.iter().chain(&t.inhibits).copied().collect();
            rows.sort();
            rows.dedup();
            for i in rows {
                let (place, cap) = &self.places[i];
                if matches!(cap, Cap::Pool(_)) || t.consumes.contains(&i) {
                    continue;
                }
                for u in &self.transitions {
                    if u.name != t.name && u.effect.is_some() && u.consumes.contains(&i) {
                        holds.push(Hold {
                            reader: t.name.clone(),
                            place: place.clone(),
                            take: u.name.clone(),
                            single_token: *cap != Cap::Fifo,
                            reader_effectful: t.effect.is_some(),
                        });
                    }
                }
            }
        }
        holds
    }
}

/// The hold conjuncts of every `Enabled_` definition of `behaviour`.
fn hold_guards(behaviour: &str) -> Vec<String> {
    behaviour
        .lines()
        .filter(|l| l.starts_with("Enabled_"))
        .flat_map(|l| {
            let reader = l["Enabled_".len()..].split('(').next().unwrap().to_owned();
            l.split(" /\\ ")
                .filter(|g| g.contains("_parked[s] > 0)"))
                .map(move |g| format!("{reader}: {g}"))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn expected_guard(h: &Hold) -> String {
    let open = format!("~({t}_running[s] \\/ {t}_parked[s] > 0)", t = h.take);
    let guard = if h.single_token {
        format!("({open} \\/ \"{}\" \\in {}_superseded[s])", h.place, h.take)
    } else {
        open
    };
    format!("{}: {guard}", h.reader)
}

/// Each effectful take declares `<T>_superseded` exactly when it consumes a
/// single-token place, and its failure restores exactly those places only if
/// no newer token superseded them: a FIFO row keeps every token and a pool
/// row has no version.
fn check_superseded(net: &Net, behaviour: &str, yaml: &str) -> Result<(), TestCaseError> {
    let declared: Vec<&str> = behaviour
        .lines()
        .find_map(|l| l.strip_prefix("VARIABLES "))
        .expect("the behaviour module declares its variables")
        .split(", ")
        .collect();
    for u in net.transitions.iter().filter(|u| u.effect.is_some()) {
        let var = format!("{}_superseded", u.name);
        let single = |i: &usize| matches!(net.places[*i].1, Cap::Single | Cap::Register);
        let supersedes = u.consumes.iter().any(single);
        prop_assert_eq!(
            declared.contains(&var.as_str()),
            supersedes,
            "{} declared for the takes of {:?}\n{}",
            var,
            u.consumes
                .iter()
                .map(|i| &net.places[*i])
                .collect::<Vec<_>>(),
            yaml
        );
        if supersedes {
            SUPERSEDING.fetch_add(1, Ordering::Relaxed);
        } else if !u.consumes.is_empty() {
            NOT_SUPERSEDING.fetch_add(1, Ordering::Relaxed);
        }
        let head = format!("Failed_{}(s, retryable) ==", u.name);
        let failed: Vec<&str> = behaviour
            .lines()
            .skip_while(|l| *l != head)
            .take_while(|l| !l.is_empty())
            .collect();
        prop_assert!(!failed.is_empty(), "no {} in\n{}", head, behaviour);
        for i in &u.consumes {
            let p = &net.places[*i].0;
            let primed = format!("  /\\ {p}' = ");
            let restore = failed
                .iter()
                .find(|l| l.starts_with(&primed))
                .ok_or_else(|| {
                    TestCaseError::fail(format!("{head} does not restore {p}\n{yaml}"))
                })?;
            prop_assert_eq!(
                restore.contains(&format!("\"{p}\" \\in {var}[s]")),
                single(i),
                "the restore of {} by {}: {}\n{}",
                p,
                head,
                restore,
                yaml
            );
        }
    }
    Ok(())
}

fn place_name(i: usize, bad: Option<usize>) -> String {
    bad.map_or_else(|| format!("P{i}"), |b| REFUSED_PLACES[b].clone())
}

fn cap() -> impl Strategy<Value = Cap> {
    prop_oneof![
        Just(Cap::Single),
        Just(Cap::Register),
        Just(Cap::Fifo),
        (1u32..=5).prop_map(Cap::Pool),
    ]
}

fn transition(index: usize, places: usize) -> impl Strategy<Value = T> {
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

fn net() -> impl Strategy<Value = Net> {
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

fn t(name: &str) -> T {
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

fn two_places(cap: Cap, transitions: Vec<T>) -> Net {
    Net {
        places: vec![("P0".to_owned(), cap), ("P1".to_owned(), Cap::Single)],
        transitions,
        probes: vec![],
    }
}

/// One net per place capacity, arc kind, trigger, receiver, timer and probe,
/// and per kind of refused name.
fn fixed() -> Vec<Net> {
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

fn jar() -> PathBuf {
    let jar = std::env::var("TLA2TOOLS_JAR")
        .expect("TLA2TOOLS_JAR names tla2tools.jar; docs/Testing/ModelChecking/run.py sets it");
    assert!(
        Path::new(&jar).is_file(),
        "TLA2TOOLS_JAR={jar} is not a file"
    );
    PathBuf::from(jar)
}

/// An environment of the shape the hand-written ones have: outcomes keyed by
/// effect name, written places from the shape module, and every other name the
/// hand-written modules declare.
fn env(net: &Net) -> String {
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

const NAMES: generate::Names<'static> = generate::Names {
    source: "drawn.yaml",
    shape: "DrawnShape",
    env: "DrawnEnv",
    behaviour: "DrawnNet",
};

static CASE: AtomicUsize = AtomicUsize::new(0);
static REFUSED: AtomicUsize = AtomicUsize::new(0);
static HELD: AtomicUsize = AtomicUsize::new(0);
static SUPERSEDING: AtomicUsize = AtomicUsize::new(0);
static NOT_SUPERSEDING: AtomicUsize = AtomicUsize::new(0);

/// A scratch dir outside `target/`, removed also when a case panics: the
/// target-leftovers check of the gate may run beside this test.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            let msg = format!("remove {}: {e}", self.0.display());
            // A second panic during unwinding aborts and hides the first one.
            if std::thread::panicking() {
                eprintln!("{msg}");
            } else {
                panic!("{msg}");
            }
        }
    }
}

/// A fresh scratch dir under the system temp dir (never `target/`).
fn scratch() -> Scratch {
    let dir = std::env::temp_dir().join(format!(
        "net_to_tla-{}-{}",
        std::process::id(),
        CASE.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    Scratch(dir)
}

/// SANY extracts its standard modules to java.io.tmpdir and deletes them at
/// exit; a shared dir breaks a SANY that runs in parallel.
fn sany_command(jar: &Path, dir: &Path) -> Command {
    let mut java = Command::new("java");
    java.arg(format!("-Djava.io.tmpdir={}/", dir.display()))
        .arg("-cp")
        .arg(jar)
        .args(["tla2sany.SANY", "DrawnNet.tla"])
        .current_dir(dir);
    java
}

/// SANY's verdict on the modules: `Ok` when it processed every module with no
/// error, else its output.
fn sany(jar: &Path, env: &str, modules: &generate::Modules) -> Result<(), String> {
    let scratch = scratch();
    let dir = &scratch.0;
    std::fs::write(dir.join("DrawnShape.tla"), &modules.shape).unwrap();
    std::fs::write(dir.join("DrawnEnv.tla"), env).unwrap();
    std::fs::write(dir.join("DrawnNet.tla"), &modules.behaviour).unwrap();
    let out = sany_command(jar, dir).output().expect("java runs");
    judge(
        out.status.success(),
        &String::from_utf8_lossy(&out.stdout),
        &String::from_utf8_lossy(&out.stderr),
    )
}

/// SANY prints its own errors on stdout; stderr holds JVM noise (for example a
/// shutdown `NoClassDefFoundError`) that says nothing about the modules.
fn judge(success: bool, stdout: &str, stderr: &str) -> Result<(), String> {
    let processed = ["DrawnShape", "DrawnEnv", "DrawnNet"]
        .iter()
        .all(|m| stdout.contains(&format!("Semantic processing of module {m}\n")));
    if success && processed && !stdout.contains("rror") {
        Ok(())
    } else {
        Err(format!("{stdout}{stderr}"))
    }
}

fn check(jar: &Path, net: &Net) -> Result<(), TestCaseError> {
    let yaml = net.yaml();
    let def = generate::read_text("drawn.yaml", &yaml).map_err(|e| {
        TestCaseError::fail(format!("the loader refuses the drawn net: {e}\n{yaml}"))
    })?;
    let first = generate::generate(&def, &NAMES);
    let bad = net.bad_names();
    let holds = net.holds();
    let held_effect = holds.iter().any(|h| h.reader_effectful);
    match first {
        Ok(_) if bad.is_empty() && held_effect => Err(TestCaseError::fail(format!(
            "no refusal of an effectful reader that a take holds\n{yaml}"
        ))),
        Err(generate::GenError::HeldEffect {
            reader,
            place,
            take,
        }) if bad.is_empty() => {
            prop_assert!(
                holds.iter().any(|h| h.reader_effectful
                    && (&h.reader, &h.place, &h.take) == (&reader, &place, &take)),
                "the refusal of {reader} held on {place} by {take} names no effectful hold of the net\n{yaml}"
            );
            REFUSED.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        Ok(modules) if bad.is_empty() => {
            let mut want: Vec<String> = holds.iter().map(expected_guard).collect();
            let mut got = hold_guards(&modules.behaviour);
            want.sort();
            got.sort();
            prop_assert_eq!(got, want, "hold guards of\n{}", yaml);
            if !holds.is_empty() {
                HELD.fetch_add(1, Ordering::Relaxed);
            }
            check_superseded(net, &modules.behaviour, &yaml)?;
            let again = generate::generate(&def, &NAMES).expect("the first generation succeeded");
            prop_assert_eq!(&again.shape, &modules.shape);
            prop_assert_eq!(&again.behaviour, &modules.behaviour);
            sany(jar, &env(net), &modules).map_err(|out| {
                TestCaseError::fail(format!(
                    "SANY refuses the modules of\n{yaml}\n{out}\n{}",
                    modules.behaviour
                ))
            })
        }
        Ok(_) => Err(TestCaseError::fail(format!(
            "no refusal of the names {bad:?}\n{yaml}"
        ))),
        Err(e) => {
            let named = match &e {
                generate::GenError::Name { name, .. } => name,
                generate::GenError::Clash { identifier, .. } => identifier,
                _ => {
                    return Err(TestCaseError::fail(format!(
                        "an expressible net refused: {e}\n{yaml}"
                    )));
                }
            };
            prop_assert!(
                bad.contains(&named.as_str()),
                "the refusal `{e}` names none of {bad:?}\n{yaml}"
            );
            REFUSED.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }
}

#[test]
#[ignore = "needs TLA2TOOLS_JAR and java; run.py runs it"]
fn every_drawn_net_is_a_module_sany_parses_or_a_named_refusal() {
    let jar = jar();
    let fixed = fixed();
    for net in &fixed {
        check(&jar, net).unwrap_or_else(|e| panic!("fixed case {net:?}: {e}"));
    }
    println!("fixed cases: {}", fixed.len());
    let cases = std::env::var("NET_TO_TLA_CASES")
        .map_or(64, |c| c.parse().expect("NET_TO_TLA_CASES is a count"));
    let mut runner = TestRunner::new(Config {
        cases,
        failure_persistence: None,
        ..Config::default()
    });
    runner.run(&net(), |net| check(&jar, &net)).unwrap();
    println!(
        "random cases: {cases}; SANY runs: {}; named refusals: {}; nets with a held reader: {}; takes of a single-token place: {}; takes of FIFO or pool places only: {}",
        CASE.load(Ordering::Relaxed),
        REFUSED.load(Ordering::Relaxed),
        HELD.load(Ordering::Relaxed),
        SUPERSEDING.load(Ordering::Relaxed),
        NOT_SUPERSEDING.load(Ordering::Relaxed)
    );
}

#[test]
fn a_place_named_like_an_environment_name_is_a_named_clash() {
    let names = environment_names();
    for known in [
        "World",
        "EffectOutcomes",
        "ProbedInputs",
        "FailedStart",
        "NoJobWhileStarting",
        "Permutations",
    ] {
        assert!(
            names.iter().any(|n| n == known),
            "{known} not read: {names:?}"
        );
    }
    let unrefused: Vec<String> = names
        .into_iter()
        .filter(|name| {
            let mut net = two_places(Cap::Single, vec![t("T0")]);
            net.places[1].0 = name.clone();
            let def = generate::read_text("drawn.yaml", &net.yaml()).unwrap();
            !matches!(
                generate::generate(&def, &NAMES),
                Err(generate::GenError::Clash { identifier, .. }) if identifier == *name
            )
        })
        .collect();
    assert!(
        unrefused.is_empty(),
        "places the generator does not refuse as a clash: {unrefused:?}"
    );
}

#[test]
fn a_place_named_like_a_generated_identifier_is_a_named_clash() {
    let mut net = two_places(
        Cap::Single,
        vec![T {
            effect: Some(("e0".to_owned(), Recv::None)),
            ..t("T0")
        }],
    );
    net.places[1].0 = "Start_T0".to_owned();
    let def = generate::read_text("drawn.yaml", &net.yaml()).unwrap();
    let e = generate::generate(&def, &NAMES).err().expect("a clash");
    assert!(
        matches!(&e, generate::GenError::Clash { identifier, .. } if identifier == "Start_T0"),
        "{e}"
    );
}

/// The drawn nets hold every pair of an input arc and an output arc on one
/// place of one transition, as a production net does (an inhibitor on the
/// place a firing produces into), and `produces` with `facts` on one place.
#[test]
fn drawn_nets_hold_an_input_and_an_output_arc_on_one_place() {
    use proptest::strategy::ValueTree;
    let mut runner = TestRunner::new(Config {
        failure_persistence: None,
        ..Config::default()
    });
    let mut drawn = std::collections::BTreeSet::new();
    for _ in 0..512 {
        let net = net().new_tree(&mut runner).unwrap().current();
        for t in &net.transitions {
            if t.produces.iter().any(|i| t.facts.contains(i)) {
                drawn.insert(("produces", "facts"));
            }
            let inputs = [
                ("consumes", &t.consumes),
                ("reads", &t.reads),
                ("inhibits", &t.inhibits),
            ];
            for (input, is) in inputs {
                for (output, os) in [("produces", &t.produces), ("facts", &t.facts)] {
                    if is.iter().any(|i| os.contains(i)) {
                        drawn.insert((input, output));
                    }
                }
            }
        }
    }
    assert_eq!(drawn.len(), 7, "pairs drawn: {drawn:?}");
}

const CLEAN: &str = "Semantic processing of module DrawnShape\nSemantic processing of module DrawnEnv\nSemantic processing of module DrawnNet\n";
const JVM_NOISE: &str = "Exception in thread \"Reference Handler\" java.lang.NoClassDefFoundError: jdk/internal/ref/Cleaner\n";

#[test]
fn jvm_shutdown_noise_on_stderr_is_no_sany_error() {
    assert_eq!(judge(true, CLEAN, JVM_NOISE), Ok(()));
}

#[test]
fn a_sany_error_on_stdout_is_a_refusal() {
    let parse_error = format!("{CLEAN}***Parse Error***\nFatal errors while parsing TLA+ spec\n");
    assert!(judge(true, &parse_error, "").is_err());
    assert!(judge(false, CLEAN, "").is_err());
}

fn tmpdir_arg(java: &Command) -> String {
    java.get_args()
        .filter_map(|a| a.to_str()?.strip_prefix("-Djava.io.tmpdir="))
        .collect()
}

#[test]
fn concurrent_sany_starts_each_get_their_own_tmpdir_and_leave_no_scratch() {
    let jar = Path::new("tla2tools.jar");
    let seen: Vec<(PathBuf, String)> = std::thread::scope(|scope| {
        let starts: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let scratch = scratch();
                    assert!(scratch.0.starts_with(std::env::temp_dir()));
                    let java = sany_command(jar, &scratch.0);
                    assert_eq!(java.get_current_dir(), Some(scratch.0.as_path()));
                    (scratch.0.clone(), tmpdir_arg(&java))
                })
            })
            .collect();
        starts.into_iter().map(|s| s.join().unwrap()).collect()
    });
    for (dir, arg) in &seen {
        assert_eq!(arg, &format!("{}/", dir.display()));
        assert!(!dir.exists(), "{} was left behind", dir.display());
    }
    let dirs: std::collections::HashSet<_> = seen.iter().map(|(d, _)| d).collect();
    assert_eq!(dirs.len(), seen.len(), "two starts share a scratch dir");
}

#[test]
fn a_panicking_case_leaves_no_scratch() {
    let dir = std::sync::Mutex::new(None);
    let caught = std::panic::catch_unwind(|| {
        let scratch = scratch();
        *dir.lock().unwrap() = Some(scratch.0.clone());
        panic!("a case fails");
    });
    assert!(caught.is_err());
    let dir = dir.into_inner().unwrap().unwrap();
    assert!(!dir.exists(), "{} was left behind", dir.display());
}
