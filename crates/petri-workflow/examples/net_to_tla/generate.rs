//! The TLA+ modules of a net: a shape module of the names the outside world
//! refers to, and a behaviour module with one variable per place and one
//! action per firing. The behaviour module extends a hand-written
//! environment module, which extends the shape module.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use petri_workflow::exec::AnswerCodec;
use petri_workflow::exec::AnswerKeys;
use petri_workflow::exec::Body;
use petri_workflow::exec::Capacity;
use petri_workflow::exec::Class;
use petri_workflow::exec::Host;
use petri_workflow::exec::NetDef;
use petri_workflow::exec::Output;
use petri_workflow::exec::PlaceKind;
use petri_workflow::exec::Read;
use petri_workflow::exec::Receiver;
use petri_workflow::exec::Record;
use petri_workflow::exec::Trigger;
use petri_workflow::load::Logic;
use petri_workflow::load::NetLoadError;

pub const HOST: Host<String> = Host {
    encode: |v| v.as_bytes().to_vec(),
    text: |s| s.to_owned(),
    as_text: |v| Some(v.as_str()),
    fact: |_, _| Err("this host reads no probe lines".to_owned()),
    answer: AnswerCodec {
        keys: AnswerKeys {
            id: "answer_id",
            input: "answer_input",
        },
        parse: |_| Err("this host declares no asks"),
        check_expired: |_| Err("this host declares no asks"),
        expired_cause: || "this host declares no asks".to_owned(),
    },
};

static NEXT_CONTENT: AtomicU64 = AtomicU64::new(0);

/// Reads the net file at `path` through the executor's loader, with logic
/// that follows the file: every guard is true and a pure firing puts one
/// fresh token into each place it declares. Which transitions run an effect
/// is learnt from the loader's own refusals.
pub fn read_net(path: &Path) -> Result<NetDef<String>, NetLoadError> {
    read_with(|logic| petri_workflow::load::load(NetDef::new(HOST), path, logic))
}

/// [`read_net`] on net-file text already in hand; `path` is what refusals name.
#[allow(
    dead_code,
    reason = "the drawn-net test reads text, the command line reads files"
)]
pub fn read_text(path: &str, text: &str) -> Result<NetDef<String>, NetLoadError> {
    read_with(|logic| petri_workflow::load::net_def(NetDef::new(HOST), path, text, logic))
}

type Outputs = BTreeMap<String, Vec<String>>;

fn read_with(
    load: impl Fn(&mut dyn FnMut(&str) -> Logic<String>) -> Result<NetDef<String>, NetLoadError>,
) -> Result<NetDef<String>, NetLoadError> {
    let mut effectful = BTreeSet::new();
    let outputs = loop {
        match load(&mut |n| logic(n, &effectful, None)) {
            Ok(net) => break declared_outputs(&net),
            Err(NetLoadError::Logic { transition, .. }) if !effectful.contains(&transition) => {
                effectful.insert(transition);
            }
            Err(e) => return Err(e),
        }
    };
    load(&mut |n| logic(n, &effectful, Some(&outputs)))
}

fn declared_outputs(net: &NetDef<String>) -> Outputs {
    net.transitions()
        .iter()
        .map(|t| {
            let places = t.produces.iter().chain(&t.facts).map(|p| p.to_string());
            (t.name.to_string(), places.collect())
        })
        .collect()
}

fn logic(name: &str, effectful: &BTreeSet<String>, outputs: Option<&Outputs>) -> Logic<String> {
    let bind: Read<String> = Arc::new(|_, _| Some(Record::new()));
    if effectful.contains(name) {
        return Logic::effect(bind);
    }
    let places = outputs.map(|o| o[name].clone()).unwrap_or_default();
    Logic::pure(
        bind,
        Arc::new(move |s, _| {
            Ok(places
                .iter()
                .map(|p| {
                    let n = NEXT_CONTENT.fetch_add(1, Ordering::Relaxed);
                    Output::new(p, s, Record::from([("n".to_owned(), n.to_string())]))
                })
                .collect())
        }),
    )
}

/// The module names of one generation and the path the header names.
pub struct Names<'a> {
    pub source: &'a str,
    pub shape: &'a str,
    pub env: &'a str,
    pub behaviour: &'a str,
}

pub struct Modules {
    pub shape: String,
    pub behaviour: String,
}

/// A construct of the net that the modules cannot express.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GenError {
    NoPlace,
    DerivedPlace(String),
    CandidatePlace(String),
    PlaceClass {
        place: String,
        class: Class,
    },
    Ask(String),
    UndeclaredPlace {
        transition: String,
        place: String,
    },
    UnnamedEffect(String),
    Name {
        what: &'static str,
        name: String,
    },
    Clash {
        identifier: String,
        first: String,
        second: String,
    },
    HeldEffect {
        reader: String,
        place: String,
        take: String,
    },
    HeldManual {
        reader: String,
        place: String,
        take: String,
    },
    HeldConsumer {
        reader: String,
        place: String,
        take: String,
    },
    Refires(String),
    ContinuedAfterAbandon(String),
    PortIntoRead {
        transition: String,
        place: String,
    },
    FactIntoReadPool {
        transition: String,
        place: String,
    },
    PoolOnlyAuto(String),
}

impl fmt::Display for GenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPlace => write!(f, "a net without places: TLA+ declares no state for it"),
            Self::DerivedPlace(p) => {
                write!(f, "derived place {p}: its token is a read, not a variable")
            }
            Self::CandidatePlace(p) => write!(
                f,
                "place {p} with a candidate: apply transitions are not modelled"
            ),
            Self::PlaceClass { place, class } => {
                write!(
                    f,
                    "place {place} of class {class:?}: only process places are modelled"
                )
            }
            Self::Ask(t) => write!(f, "the ask on {t}: asks are not modelled"),
            Self::UndeclaredPlace { transition, place } => {
                write!(
                    f,
                    "transition {transition} names place {place}, which the net does not declare"
                )
            }
            Self::UnnamedEffect(t) => {
                write!(
                    f,
                    "effectful transition {t} names no effect, which the outside world is keyed by"
                )
            }
            Self::Name { what, name } => write!(f, "{what} name {name:?} is no TLA+ identifier"),
            Self::Clash {
                identifier,
                first,
                second,
            } => write!(
                f,
                "identifier {identifier} stands for both {first} and {second}"
            ),
            Self::HeldEffect {
                reader,
                place,
                take,
            } => write!(
                f,
                "effectful transition {reader} reads or inhibits {place}, which {take} takes: a held reader that runs its effect is not modelled"
            ),
            Self::HeldManual {
                reader,
                place,
                take,
            } => write!(
                f,
                "manual transition {reader} reads or inhibits {place}, which {take} takes: a manual reader held by a take is not modelled"
            ),
            Self::HeldConsumer {
                reader,
                place,
                take,
            } => write!(
                f,
                "transition {reader} consumes and reads or inhibits {place}, which {take} takes: a held reader that consumes is not modelled"
            ),
            Self::Refires(t) => write!(
                f,
                "pure auto transition {t} consumes nothing and puts nothing into a place it inhibits: a transition that its own firing leaves enabled is not modelled"
            ),
            Self::ContinuedAfterAbandon(t) => write!(
                f,
                "transition {t} has a keyed or state-probe receiver and an abandon timer: a retry or probe after an abandoned attempt is not modelled"
            ),
            Self::PortIntoRead { transition, place } => write!(
                f,
                "transition {transition} reads {place} and puts its failure port into it: a failure port into a place its transition reads is not modelled"
            ),
            Self::FactIntoReadPool { transition, place } => write!(
                f,
                "effectful transition {transition} reads pool {place} and puts a fact into it: a fact into a pool its transition reads is not modelled"
            ),
            Self::PoolOnlyAuto(t) => write!(
                f,
                "auto transition {t} has no consume or read arc on a non-pool place: a transition without a subject of its own is not modelled"
            ),
        }
    }
}

impl std::error::Error for GenError {}

/// The modules of `net`, or the first construct of it they cannot express.
pub fn generate(net: &NetDef<String>, names: &Names<'_>) -> Result<Modules, GenError> {
    let shape = shape(net)?;
    check_names(&shape, names)?;
    if let Some((reader, place, take)) = shape
        .transitions
        .iter()
        .filter(|t| t.receiver.is_some())
        .flat_map(|t| shape.holds(t).into_iter().map(move |(p, u)| (t, p, u)))
        .next()
    {
        return Err(GenError::HeldEffect {
            reader: reader.name.clone(),
            place: place.to_owned(),
            take: take.name.clone(),
        });
    }
    if let Some((reader, place, take)) = shape
        .transitions
        .iter()
        .filter(|t| !t.auto)
        .flat_map(|t| shape.holds(t).into_iter().map(move |(p, u)| (t, p, u)))
        .next()
    {
        return Err(GenError::HeldManual {
            reader: reader.name.clone(),
            place: place.to_owned(),
            take: take.name.clone(),
        });
    }
    if let Some((reader, place, take)) = shape
        .transitions
        .iter()
        .filter(|t| !t.consumes.is_empty())
        .flat_map(|t| shape.holds(t).into_iter().map(move |(p, u)| (t, p, u)))
        .next()
    {
        return Err(GenError::HeldConsumer {
            reader: reader.name.clone(),
            place: place.to_owned(),
            take: take.name.clone(),
        });
    }
    if let Some(t) = shape.transitions.iter().find(|t| {
        t.auto
            && t.receiver.is_none()
            && t.consumes.is_empty()
            && !t
                .produces
                .iter()
                .chain(&t.facts)
                .any(|p| t.inhibits.contains(p))
    }) {
        return Err(GenError::Refires(t.name.clone()));
    }
    if let Some(t) = shape
        .effectful()
        .find(|t| t.receiver != Some(Receiver::None) && t.abandon)
    {
        return Err(GenError::ContinuedAfterAbandon(t.name.clone()));
    }
    if let Some((t, place)) = shape
        .transitions
        .iter()
        .flat_map(|t| t.on_failure.iter().map(move |p| (t, p)))
        .find(|(t, p)| t.reads.contains(p))
    {
        return Err(GenError::PortIntoRead {
            transition: t.name.clone(),
            place: place.clone(),
        });
    }
    if let Some((t, place)) = shape
        .effectful()
        .flat_map(|t| t.facts.iter().map(move |p| (t, p)))
        .find(|(t, p)| t.reads.contains(p) && matches!(shape.place(p).disc, Disc::Pool(_)))
    {
        return Err(GenError::FactIntoReadPool {
            transition: t.name.clone(),
            place: place.clone(),
        });
    }
    Ok(Modules {
        shape: emit_shape(&shape, names),
        behaviour: emit(&shape, names),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disc {
    /// `single` or `register`: present or absent per subject.
    Bool,
    Fifo,
    /// The free tokens of a pool shared by every subject.
    Pool(u32),
}

#[derive(Clone, Debug)]
pub struct PShape {
    pub name: String,
    pub disc: Disc,
}

#[derive(Clone, Debug)]
pub struct TShape {
    pub name: String,
    pub index: usize,
    pub auto: bool,
    pub priority: i32,
    pub consumes: Vec<String>,
    pub reads: Vec<String>,
    pub inhibits: Vec<String>,
    pub produces: Vec<String>,
    pub facts: Vec<String>,
    pub on_failure: Option<String>,
    pub on_timeout: Option<String>,
    pub receiver: Option<Receiver>,
    pub effect: Option<String>,
    pub max_attempts: Option<u32>,
    pub run_timer: bool,
    pub abandon: bool,
    /// The run timer expires no later than the abandon timer, so an abandoned
    /// attempt's run has already ended.
    pub run_ends_before_abandon: bool,
}

#[derive(Clone, Debug)]
pub struct Shape {
    pub places: Vec<PShape>,
    pub transitions: Vec<TShape>,
    pub probed: Vec<String>,
}

pub fn shape(net: &NetDef<String>) -> Result<Shape, GenError> {
    if net.places().is_empty() {
        return Err(GenError::NoPlace);
    }
    if let Some(work) = net.asks().keys().next() {
        return Err(GenError::Ask(work.to_string()));
    }
    let mut places = vec![];
    for (name, def) in net.places() {
        let name = name.to_string();
        match &def.kind {
            PlaceKind::Derived(_) => return Err(GenError::DerivedPlace(name)),
            PlaceKind::Stored { candidate: Some(_) } => return Err(GenError::CandidatePlace(name)),
            PlaceKind::Stored { candidate: None } => {}
        }
        if def.class != Class::Process {
            return Err(GenError::PlaceClass {
                place: name,
                class: def.class,
            });
        }
        let disc = match (def.pool, def.capacity) {
            (Some(n), _) => Disc::Pool(n),
            (None, Capacity::Fifo) => Disc::Fifo,
            (None, Capacity::Single | Capacity::Register) => Disc::Bool,
        };
        places.push(PShape { name, disc });
    }
    let mut transitions = vec![];
    for (index, t) in net.transitions().iter().enumerate() {
        let name = t.name.to_string();
        let ports = t.on_failure.iter().chain(&t.on_timeout);
        let arcs = [&t.consumes, &t.reads, &t.inhibits, &t.produces, &t.facts];
        for p in arcs.into_iter().flatten().chain(ports) {
            if !net.places().contains_key(p.as_str()) {
                return Err(GenError::UndeclaredPlace {
                    transition: name,
                    place: p.to_string(),
                });
            }
        }
        if net.finds_no_subject(t) {
            return Err(GenError::PoolOnlyAuto(name));
        }
        let receiver = match &t.body {
            Body::Pure(_) => None,
            Body::Effectful(r) => Some(*r),
        };
        if receiver.is_some() && t.effect.is_none() {
            return Err(GenError::UnnamedEffect(name));
        }
        let names = |ps: &[petri_workflow::exec::Place]| ps.iter().map(|p| p.to_string()).collect();
        transitions.push(TShape {
            index,
            auto: t.trigger == Trigger::Auto,
            priority: t.priority,
            consumes: names(&t.consumes),
            reads: names(&t.reads),
            inhibits: names(&t.inhibits),
            produces: names(&t.produces),
            facts: names(&t.facts),
            on_failure: t.on_failure.as_ref().map(|p| p.to_string()),
            on_timeout: t.on_timeout.as_ref().map(|p| p.to_string()),
            receiver,
            effect: t.effect.as_ref().map(|e| e.to_string()),
            max_attempts: t.retry.map(|r| r.max_attempts),
            run_timer: t.run_timer.is_some(),
            abandon: t.abandon.is_some(),
            run_ends_before_abandon: t.run_timer.zip(t.abandon).is_some_and(|(r, a)| r <= a),
            name,
        });
    }
    Ok(Shape {
        places,
        transitions,
        probed: net.probed_places().iter().map(|p| p.to_string()).collect(),
    })
}

const KEYWORDS: &[&str] = &[
    "ACTION",
    "ASSUME",
    "ASSUMPTION",
    "AXIOM",
    "BOOLEAN",
    "BY",
    "CASE",
    "CHOOSE",
    "CONSTANT",
    "CONSTANTS",
    "COROLLARY",
    "DEF",
    "DEFINE",
    "DEFS",
    "DOMAIN",
    "ELSE",
    "ENABLED",
    "EXCEPT",
    "EXTENDS",
    "FALSE",
    "HAVE",
    "HIDE",
    "IF",
    "IN",
    "INSTANCE",
    "LAMBDA",
    "LEMMA",
    "LET",
    "LOCAL",
    "MODULE",
    "NEW",
    "OBVIOUS",
    "OMITTED",
    "ONLY",
    "OTHER",
    "PICK",
    "PROOF",
    "PROPOSITION",
    "PROVE",
    "QED",
    "RECURSIVE",
    "STATE",
    "STRING",
    "SUBSET",
    "SUFFICES",
    "TAKE",
    "TEMPORAL",
    "THEN",
    "THEOREM",
    "TRUE",
    "UNCHANGED",
    "UNION",
    "USE",
    "VARIABLE",
    "VARIABLES",
    "WITH",
    "WITNESS",
];

/// Names the modules, the standard modules they extend, the hand-written
/// environment and property modules over them and TLC define, and the bound
/// variables of the behaviour module.
const FIXED: &[&str] = &[
    "Nat",
    "Seq",
    "Len",
    "Append",
    "Head",
    "Tail",
    "SubSeq",
    "SelectSeq",
    "TotalParked",
    "MovedAll",
    "SupersededAll",
    "RemoveAt",
    "Rank",
    "Keys",
    "RekeyAll",
    "Cardinality",
    "IsFiniteSet",
    "Subj",
    "FiringRule",
    "vars",
    "SumOver",
    "Count",
    "Total",
    "Init",
    "Enabled",
    "AutoTransitions",
    "Preferred",
    "Earlier",
    "MayFire",
    "Quiescent",
    "AutoNext",
    "ManualNext",
    "TimerNext",
    "CallNext",
    "NetNext",
    "EnvNext",
    "Next",
    "Spec",
    "AutoFairness",
    "ProbePlaces",
    "InputPlaces",
    "EffectOf",
    "Outcomes",
    "Written",
    "Retracted",
    "Manual",
    "Timers",
    "Resolutions",
    "World",
    "EffectOutcomes",
    "ProbedInputs",
    "Perms",
    "MaxParked",
    "Bound",
    "JobsInFlight",
    "AtMostPoolJobs",
    "NotAllSlotsBusy",
    "NoJobWhileStarting",
    "NeverJobAndWaiting",
    "FailedStart",
    "FailureReturnsInput",
    "NoStartFails",
    "SlotsConserved",
    "JobEndReturnsSlot",
    "NoJobEnds",
    "Ready",
    "WaitingStarts",
    "NeverReady",
    "Blocked",
    "BlockedResumes",
    "NeverBlocked",
    "StaysBlocked",
    "TimerFairness",
    "LiveSpec",
    "PersonSpec",
    "QuiescentFlat",
    "BoundedNext",
    "BoundedAutoFairness",
    "WaitingRuns",
    "BlockedResumesAtBound",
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
    "s",
    "x",
    "y",
    "t",
    "u",
    "k",
    "r",
    "f",
    "S",
    "b",
    "n",
    "U",
    "retryable",
];

const RUN_STATE: [&str; 10] = [
    "running", "parked", "attempts", "moved", "mark", "retry", "unk", "key", "markkey", "cur",
];

const OUTCOME_ACTIONS: [&str; 9] = [
    "Done",
    "Failed",
    "Unknown",
    "Abandon",
    "RunTimeout",
    "RetryDue",
    "ResolveRetry",
    "ResolveVerify",
    "ResolveDrop",
];

fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !name.starts_with("WF_")
        && !name.starts_with("SF_")
        && !KEYWORDS.contains(&name)
}

/// Every name of the net must be a TLA+ identifier, and every identifier the
/// modules declare must stand for one thing.
fn check_names(shape: &Shape, names: &Names<'_>) -> Result<(), GenError> {
    let mut named: Vec<(&'static str, &str)> = vec![
        ("module", names.shape),
        ("module", names.env),
        ("module", names.behaviour),
    ];
    named.extend(shape.places.iter().map(|p| ("place", p.name.as_str())));
    named.extend(
        shape
            .transitions
            .iter()
            .map(|t| ("transition", t.name.as_str())),
    );
    named.extend(
        shape
            .transitions
            .iter()
            .filter_map(|t| t.effect.as_deref())
            .map(|e| ("effect", e)),
    );
    if let Some((what, name)) = named.into_iter().find(|(_, n)| !is_identifier(n)) {
        return Err(GenError::Name {
            what,
            name: name.to_owned(),
        });
    }
    let mut declared: BTreeMap<String, String> = FIXED
        .iter()
        .map(|n| {
            (
                n.to_string(),
                "a name of the generated or standard modules".to_owned(),
            )
        })
        .collect();
    let mut declare = |identifier: String, origin: String| match declared.get(&identifier) {
        Some(first) => Err(GenError::Clash {
            identifier,
            first: first.clone(),
            second: origin,
        }),
        None => {
            declared.insert(identifier, origin);
            Ok(())
        }
    };
    for m in [names.shape, names.env, names.behaviour] {
        declare(m.to_owned(), format!("module {m}"))?;
    }
    for p in &shape.places {
        let origin = format!("place {}", p.name);
        declare(p.name.clone(), origin.clone())?;
        let derived: &[&str] = match p.disc {
            Disc::Pool(_) => &["Pool", "Lent"],
            _ => &["Write", "Retract"],
        };
        for d in derived {
            declare(format!("{d}_{}", p.name), origin.clone())?;
        }
    }
    for t in &shape.transitions {
        let origin = format!("transition {}", t.name);
        declare(format!("Enabled_{}", t.name), origin.clone())?;
        let firing = if t.receiver.is_some() {
            "Start"
        } else {
            "Fire"
        };
        declare(format!("{firing}_{}", t.name), origin.clone())?;
        if t.receiver.is_some() {
            for v in RUN_STATE.iter().chain(&["probe", "superseded"]) {
                declare(format!("{}_{v}", t.name), origin.clone())?;
            }
            for a in OUTCOME_ACTIONS {
                declare(format!("{a}_{}", t.name), origin.clone())?;
            }
        }
    }
    Ok(())
}

fn quoted_names<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let set: BTreeSet<&str> = names.into_iter().collect();
    let quoted: Vec<String> = set.iter().map(|n| format!("\"{n}\"")).collect();
    format!("{{{}}}", quoted.join(", "))
}

fn emit_shape(shape: &Shape, names: &Names<'_>) -> String {
    let mut w = String::new();
    writeln!(w, "---- MODULE {} ----", names.shape).unwrap();
    writeln!(
        w,
        "\\* Generated from {}. Do not edit: regenerate.",
        names.source
    )
    .unwrap();
    writeln!(w, "\\* The places a probe puts its facts into.").unwrap();
    writeln!(
        w,
        "ProbePlaces == {}",
        quoted_names(shape.probed.iter().map(String::as_str))
    )
    .unwrap();
    writeln!(w, "\\* The places an arc consumes, reads or inhibits.").unwrap();
    let inputs = shape
        .transitions
        .iter()
        .flat_map(|t| t.consumes.iter().chain(&t.reads).chain(&t.inhibits))
        .map(String::as_str);
    writeln!(w, "InputPlaces == {}", quoted_names(inputs)).unwrap();
    writeln!(w, "\\* The effect each effectful transition runs.").unwrap();
    let effects: Vec<String> = shape
        .transitions
        .iter()
        .filter_map(|t| t.effect.as_ref().map(|e| format!("{} |-> \"{e}\"", t.name)))
        .collect();
    if effects.is_empty() {
        writeln!(w, "EffectOf == <<>>").unwrap();
    } else {
        writeln!(w, "EffectOf == [{}]", effects.join(", ")).unwrap();
    }
    writeln!(w, "====").unwrap();
    w
}

impl Shape {
    fn place(&self, name: &str) -> &PShape {
        self.places
            .iter()
            .find(|p| p.name == name)
            .unwrap_or_else(|| panic!("shape() admits only declared places, not {name}"))
    }

    fn pools(&self) -> impl Iterator<Item = (&str, u32)> {
        self.places.iter().filter_map(|p| match p.disc {
            Disc::Pool(n) => Some((p.name.as_str(), n)),
            _ => None,
        })
    }

    fn effectful(&self) -> impl Iterator<Item = &TShape> {
        self.transitions.iter().filter(|t| t.receiver.is_some())
    }

    /// The open takes that hold a binding of `t`: each place outside pools
    /// that `t` reads or inhibits and does not consume, which another
    /// effectful transition consumes.
    fn holds<'a>(&'a self, t: &'a TShape) -> Vec<(&'a str, &'a TShape)> {
        t.stale_rows(self)
            .into_iter()
            .flat_map(|p| {
                self.effectful()
                    .filter(move |u| u.name != t.name && u.consumes.iter().any(|c| c == p))
                    .map(move |u| (p, u))
            })
            .collect()
    }

    /// The auto producers the executor prefers to `t`: those sharing a
    /// produced place and coming first in (priority, declaration) order.
    fn preferred(&self, t: &TShape) -> Vec<&TShape> {
        self.earlier(t)
            .into_iter()
            .filter(|u| u.produces.iter().any(|p| t.produces.contains(p)))
            .collect()
    }

    /// The auto transitions before `t` in priority order, for the L0 rule.
    fn earlier(&self, t: &TShape) -> Vec<&TShape> {
        self.transitions
            .iter()
            .filter(|u| {
                u.auto
                    && (u.priority, std::cmp::Reverse(u.index))
                        > (t.priority, std::cmp::Reverse(t.index))
            })
            .collect()
    }
}

impl TShape {
    /// The rows of the subject whose version change makes a running attempt
    /// stale: read and inhibited places it does not consume, pools excluded.
    fn stale_rows<'a>(&'a self, shape: &'a Shape) -> Vec<&'a str> {
        let mut rows: Vec<&str> = self
            .reads
            .iter()
            .chain(&self.inhibits)
            .map(String::as_str)
            .filter(|p| !self.consumes.iter().any(|c| c == p))
            .filter(|p| !matches!(shape.place(p).disc, Disc::Pool(_)))
            .collect();
        rows.sort();
        rows.dedup();
        rows
    }

    /// The consumed single-token rows whose move since the take supersedes
    /// it: its readers stop waiting and a failure drops the token.
    fn superseding_rows<'a>(&'a self, shape: &'a Shape) -> Vec<&'a str> {
        self.consumes
            .iter()
            .map(String::as_str)
            .filter(|p| shape.place(p).disc == Disc::Bool)
            .collect()
    }
}

/// One action: its parameters, guard conjuncts and the new value of each
/// variable it changes.
struct Action {
    name: String,
    params: String,
    guard: Vec<String>,
    set: BTreeMap<String, String>,
}

impl Action {
    fn new(name: String, params: &str) -> Self {
        Self {
            name,
            params: params.to_owned(),
            guard: vec![],
            set: BTreeMap::new(),
        }
    }
}

/// The marking a firing builds, operation by operation, for subject `s`.
struct Edit<'a> {
    shape: &'a Shape,
    exprs: BTreeMap<String, String>,
    /// Rows of `s` whose version moves.
    bumped: BTreeSet<String>,
    /// Rows of `s` whose version moves only when their condition holds: a
    /// withheld put moves nothing.
    bumped_if: BTreeMap<String, String>,
    /// Pool tokens this action itself no longer holds when it puts.
    released: BTreeMap<String, u32>,
}

impl<'a> Edit<'a> {
    fn new(shape: &'a Shape) -> Self {
        Self {
            shape,
            exprs: BTreeMap::new(),
            bumped: BTreeSet::new(),
            bumped_if: BTreeMap::new(),
            released: BTreeMap::new(),
        }
    }

    fn cur(&self, p: &str) -> String {
        self.exprs.get(p).cloned().unwrap_or_else(|| p.to_owned())
    }

    /// Takes the oldest token of `p` for `s`.
    fn take(&mut self, p: &str) {
        let e = match self.shape.place(p).disc {
            Disc::Bool => format!("[{} EXCEPT ![s] = FALSE]", self.cur(p)),
            Disc::Fifo => format!("[{} EXCEPT ![s] = @ - 1]", self.cur(p)),
            Disc::Pool(_) => format!("({} - 1)", self.cur(p)),
        };
        self.exprs.insert(p.to_owned(), e);
    }

    /// A taken token goes back, with no version change.
    fn restore(&mut self, p: &str) {
        let e = match self.shape.place(p).disc {
            Disc::Bool => format!("[{} EXCEPT ![s] = TRUE]", self.cur(p)),
            Disc::Fifo => format!("[{} EXCEPT ![s] = @ + 1]", self.cur(p)),
            Disc::Pool(_) => format!("({} + 1)", self.cur(p)),
        };
        self.exprs.insert(p.to_owned(), e);
    }

    /// The consumption of a taken token commits: a new version of its row.
    fn commit_take(&mut self, p: &str) {
        match self.shape.place(p).disc {
            Disc::Pool(_) => *self.released.entry(p.to_owned()).or_default() += 1,
            _ => {
                self.bumped.insert(p.to_owned());
            }
        }
    }

    /// A put of fresh content; a pool refuses it when it holds its size.
    fn put(&mut self, p: &str) {
        let e = match self.shape.place(p).disc {
            Disc::Bool => format!("[{} EXCEPT ![s] = TRUE]", self.cur(p)),
            Disc::Fifo => format!("[{} EXCEPT ![s] = @ + 1]", self.cur(p)),
            Disc::Pool(_) => {
                let c = self.cur(p);
                let released = self.released.get(p).copied().unwrap_or(0);
                format!("(IF {c} + Lent_{p} - {released} < Pool_{p} THEN {c} + 1 ELSE {c})")
            }
        };
        if !matches!(self.shape.place(p).disc, Disc::Pool(_)) {
            self.bumped.insert(p.to_owned());
        }
        self.exprs.insert(p.to_owned(), e);
    }

    /// The rows of `rows` whose version this action moves, as a TLA+ set,
    /// and whether the set is surely non-empty.
    fn hit(&self, rows: Vec<&str>) -> Option<(String, bool)> {
        let sure: Vec<String> = rows
            .iter()
            .filter(|p| self.bumped.contains(**p))
            .map(|p| format!("\"{p}\""))
            .collect();
        let mut parts: Vec<String> = rows
            .iter()
            .filter(|p| !self.bumped.contains(**p))
            .filter_map(|p| {
                let c = self.bumped_if.get(*p)?;
                Some(format!("(IF {c} THEN {{\"{p}\"}} ELSE {{}})"))
            })
            .collect();
        if !sure.is_empty() {
            parts.insert(0, format!("{{{}}}", sure.join(", ")));
        }
        match parts.len() {
            0 => None,
            1 => Some((parts.remove(0), !sure.is_empty())),
            _ => Some((format!("({})", parts.join(" \\cup ")), !sure.is_empty())),
        }
    }

    /// Writes the place updates and the stale marks of running attempts into
    /// `a`. `own` is the effectful transition whose own attempt for `s` this
    /// action ends or starts: its stale set is set by the caller.
    fn finish(self, a: &mut Action, own: Option<&str>) {
        for t in self.shape.effectful() {
            let n = &t.name;
            let moved = self.hit(t.stale_rows(self.shape));
            let superseded = self.hit(t.superseding_rows(self.shape));
            let sure = [&moved, &superseded]
                .iter()
                .any(|h| h.as_ref().is_some_and(|h| h.1));
            let any_moves = [&moved, &superseded]
                .iter()
                .filter_map(|h| h.as_ref().map(|h| h.0.clone()))
                .collect::<Vec<_>>()
                .join(" \\cup ");
            let moved = moved.map(|h| h.0);
            let superseded = superseded.map(|h| h.0);
            // The parked attempts of T are other attempts than the one this
            // action ends or starts, so its puts move their rows too.
            let mut parked = format!("{n}_parked[s]");
            if let Some(rows) = &moved {
                parked = format!("MovedAll({parked}, {rows})");
            }
            if let Some(rows) = &superseded {
                parked = format!("SupersededAll({parked}, {rows})");
            }
            if moved.is_some() || superseded.is_some() {
                a.set.insert(
                    format!("{n}_parked"),
                    format!("[{n}_parked EXCEPT ![s] = {parked}]"),
                );
            }
            if moved.is_some() || superseded.is_some() {
                a.set.insert(
                    format!("{n}_cur"),
                    format!(
                        "[{n}_cur EXCEPT ![s] = IF @ \\in {}{} THEN @ + 1 ELSE @]",
                        live(n),
                        if sure {
                            String::new()
                        } else {
                            format!(" /\\ ({any_moves}) # {{}}")
                        }
                    ),
                );
            }
            if Some(n.as_str()) == own {
                continue;
            }
            for (v, rows) in [("moved", moved), ("superseded", superseded)] {
                if let Some(rows) = rows {
                    a.set.insert(
                        format!("{n}_{v}"),
                        format!(
                            "[{n}_{v} EXCEPT ![s] = IF {n}_running[s] THEN @ \\cup {rows} ELSE @]"
                        ),
                    );
                }
            }
        }
        for (p, e) in self.exprs {
            a.set.insert(p, e);
        }
    }
}

/// The stamps of T's attempts and failure mark for `s`.
fn live(n: &str) -> String {
    format!(
        "((IF {n}_running[s] THEN {{{n}_key[s]}} ELSE {{}}) \\cup (IF {n}_mark[s] THEN {{{n}_markkey[s]}} ELSE {{}}) \\cup Keys({n}_parked[s]))"
    )
}

/// A take that commits or rolls back ends what superseded it.
fn clear_superseded(a: &mut Action, t: &TShape, shape: &Shape) {
    if !t.superseding_rows(shape).is_empty() {
        a.set.insert(
            format!("{}_superseded", t.name),
            format!("[{}_superseded EXCEPT ![s] = {{}}]", t.name),
        );
    }
}

fn has(shape: &Shape, p: &str) -> String {
    match shape.place(p).disc {
        Disc::Bool => format!("{p}[s]"),
        Disc::Fifo => format!("{p}[s] > 0"),
        Disc::Pool(_) => format!("{p} > 0"),
    }
}

/// The names of `ts` in declaration order.
fn quoted(ts: &[&TShape]) -> String {
    let quoted: Vec<String> = ts.iter().map(|t| format!("\"{}\"", t.name)).collect();
    format!("{{{}}}", quoted.join(", "))
}

/// `CASE` over `arms`, or `default` when there is none.
fn case(arms: Vec<String>, default: &str) -> String {
    if arms.is_empty() {
        default.to_owned()
    } else {
        format!("\n  CASE {}", arms.join("\n    [] "))
    }
}

fn emit(shape: &Shape, names: &Names<'_>) -> String {
    let mut vars: Vec<String> = shape.places.iter().map(|p| p.name.clone()).collect();
    for t in shape.effectful() {
        for v in RUN_STATE {
            vars.push(format!("{}_{v}", t.name));
        }
        if !t.superseding_rows(shape).is_empty() {
            vars.push(format!("{}_superseded", t.name));
        }
        if t.receiver == Some(Receiver::StateProbe) {
            vars.push(format!("{}_probe", t.name));
        }
    }
    let mut out = String::new();
    let w = &mut out;
    writeln!(w, "---- MODULE {} ----", names.behaviour).unwrap();
    writeln!(
        w,
        "\\* Generated from {}. Do not edit: regenerate.",
        names.source
    )
    .unwrap();
    writeln!(w, "EXTENDS Naturals, FiniteSets, Sequences, {}", names.env).unwrap();
    let pools: Vec<String> = shape.pools().map(|(p, _)| format!("Pool_{p}")).collect();
    writeln!(
        w,
        "CONSTANTS Subj, FiringRule{}",
        pools.iter().map(|p| format!(", {p}")).collect::<String>()
    )
    .unwrap();
    for (p, n) in shape.pools() {
        writeln!(w, "\\* The file declares pool {p} with {n} tokens.").unwrap();
    }
    writeln!(w, "VARIABLES {}", vars.join(", ")).unwrap();
    writeln!(w, "vars == <<{}>>", vars.join(", ")).unwrap();
    writeln!(w).unwrap();
    writeln!(w, "RECURSIVE SumOver(_, _)").unwrap();
    writeln!(w, "SumOver(f, S) == IF S = {{}} THEN 0 ELSE LET x == CHOOSE y \\in S : TRUE IN f[x] + SumOver(f, S \\ {{x}})").unwrap();
    writeln!(w, "Count(b) == Cardinality({{x \\in Subj : b[x]}})").unwrap();
    writeln!(w, "Total(n) == SumOver(n, Subj)").unwrap();
    writeln!(
        w,
        "\\* <T>_parked[s] holds one record per parked attempt: the rows that moved since its read, and the consumed rows a newer token superseded."
    )
    .unwrap();
    writeln!(
        w,
        "TotalParked(p) == SumOver([x \\in Subj |-> Len(p[x])], Subj)"
    )
    .unwrap();
    writeln!(
        w,
        "MovedAll(q, rows) == [k \\in DOMAIN q |-> [q[k] EXCEPT !.moved = q[k].moved \\cup rows]]"
    )
    .unwrap();
    writeln!(w, "SupersededAll(q, rows) == [k \\in DOMAIN q |-> [q[k] EXCEPT !.superseded = q[k].superseded \\cup rows]]").unwrap();
    writeln!(
        w,
        "RemoveAt(q, i) == [k \\in 1..(Len(q) - 1) |-> IF k < i THEN q[k] ELSE q[k + 1]]"
    )
    .unwrap();
    writeln!(w, "\\* <T>_cur[s] stamps T's current input for s, <T>_key[s] the running attempt's read, a parked record's key its read and <T>_markkey[s] the read of the failure mark; equal stamps are equal read keys.").unwrap();
    writeln!(w, "Rank(v, U) == Cardinality({{u \\in U : u < v}})").unwrap();
    writeln!(w, "Keys(q) == {{q[k].key : k \\in DOMAIN q}}").unwrap();
    writeln!(
        w,
        "RekeyAll(q, U) == [k \\in DOMAIN q |-> [q[k] EXCEPT !.key = Rank(@, U)]]"
    )
    .unwrap();
    for (p, _) in shape.pools() {
        let holders: Vec<String> = shape
            .effectful()
            .filter(|t| t.consumes.iter().any(|c| c == p))
            .map(|t| format!("Count({n}_running) + TotalParked({n}_parked)", n = t.name))
            .collect();
        let lent = if holders.is_empty() {
            "0".to_owned()
        } else {
            holders.join(" + ")
        };
        writeln!(w, "\\* Tokens of {p} that running or parked attempts hold.").unwrap();
        writeln!(w, "Lent_{p} == {lent}").unwrap();
    }
    writeln!(w).unwrap();
    let mut init = vec![];
    for p in &shape.places {
        init.push(match p.disc {
            Disc::Bool => format!("{} = [x \\in Subj |-> FALSE]", p.name),
            Disc::Fifo => format!("{} = [x \\in Subj |-> 0]", p.name),
            Disc::Pool(_) => format!("{n} = Pool_{n}", n = p.name),
        });
    }
    for t in shape.effectful() {
        let n = &t.name;
        init.push(format!("{n}_running = [x \\in Subj |-> FALSE]"));
        init.push(format!("{n}_parked = [x \\in Subj |-> <<>>]"));
        init.push(format!("{n}_attempts = [x \\in Subj |-> 0]"));
        init.push(format!("{n}_moved = [x \\in Subj |-> {{}}]"));
        init.push(format!("{n}_mark = [x \\in Subj |-> FALSE]"));
        init.push(format!("{n}_retry = [x \\in Subj |-> FALSE]"));
        init.push(format!("{n}_unk = [x \\in Subj |-> FALSE]"));
        for v in ["key", "markkey", "cur"] {
            init.push(format!("{n}_{v} = [x \\in Subj |-> 0]"));
        }
        if !t.superseding_rows(shape).is_empty() {
            init.push(format!("{n}_superseded = [x \\in Subj |-> {{}}]"));
        }
        if t.receiver == Some(Receiver::StateProbe) {
            init.push(format!("{n}_probe = [x \\in Subj |-> FALSE]"));
        }
    }
    writeln!(w, "Init ==\n  /\\ {}", init.join("\n  /\\ ")).unwrap();
    writeln!(w).unwrap();
    writeln!(w, "\\* Enabled_T(s): the arcs, the open takes that hold a reader, and the executor's own refusals (in flight, retry pending, failed on this input).").unwrap();
    for t in &shape.transitions {
        let mut g = vec![];
        g.extend(t.consumes.iter().map(|p| has(shape, p)));
        g.extend(t.reads.iter().map(|p| has(shape, p)));
        g.extend(t.inhibits.iter().map(|p| format!("~({})", has(shape, p))));
        for (p, u) in shape.holds(t) {
            let n = &u.name;
            g.push(match shape.place(p).disc {
                Disc::Bool => format!(
                    "~({n}_running[s] /\\ \"{p}\" \\notin {n}_superseded[s]) /\\ (\\A k \\in DOMAIN {n}_parked[s] : \"{p}\" \\in {n}_parked[s][k].superseded)"
                ),
                _ => format!("~{n}_running[s] /\\ {n}_parked[s] = <<>>"),
            });
        }
        if t.receiver.is_some() {
            g.push(format!("~{}_running[s]", t.name));
            g.push(format!("~{}_retry[s]", t.name));
            if t.auto {
                g.push(format!("~{}_mark[s]", t.name));
            }
        }
        if g.is_empty() {
            g.push("TRUE".to_owned());
        }
        writeln!(w, "Enabled_{}(s) == {}", t.name, g.join(" /\\ ")).unwrap();
    }
    let auto: Vec<&TShape> = shape.transitions.iter().filter(|t| t.auto).collect();
    let enabled_arms = shape
        .transitions
        .iter()
        .map(|t| format!("t = \"{n}\" -> Enabled_{n}(s)", n = t.name))
        .collect();
    writeln!(w, "Enabled(t, s) =={}", case(enabled_arms, " FALSE")).unwrap();
    writeln!(w, "AutoTransitions == {}", quoted(&auto)).unwrap();
    writeln!(w).unwrap();
    writeln!(
        w,
        "\\* The firing rule. \"executor\": among the enabled auto producers of one place for one"
    )
    .unwrap();
    writeln!(w, "\\* subject only the first in (priority, declaration) order fires. \"L0\": an auto pair fires").unwrap();
    writeln!(
        w,
        "\\* only when no auto pair before it in that order is enabled, for any subject."
    )
    .unwrap();
    let preferred_arms = auto
        .iter()
        .map(|t| format!("t = \"{}\" -> {}", t.name, quoted(&shape.preferred(t))))
        .collect();
    writeln!(w, "Preferred(t) =={}", case(preferred_arms, " {}")).unwrap();
    let earlier_arms = auto
        .iter()
        .map(|t| format!("t = \"{}\" -> {}", t.name, quoted(&shape.earlier(t))))
        .collect();
    writeln!(w, "Earlier(t) =={}", case(earlier_arms, " {}")).unwrap();
    writeln!(w, "MayFire(t, s) ==\n  IF FiringRule = \"executor\"\n  THEN \\A u \\in Preferred(t) : ~Enabled(u, s)\n  ELSE \\A u \\in Earlier(t) : \\A k \\in Subj : ~Enabled(u, k)").unwrap();
    writeln!(
        w,
        "\\* Every call into the executor ends quiescent: no auto pair is enabled."
    )
    .unwrap();
    writeln!(
        w,
        "Quiescent == \\A t \\in AutoTransitions : \\A s \\in Subj : ~Enabled(t, s)"
    )
    .unwrap();
    writeln!(w).unwrap();

    let mut actions: Vec<Action> = vec![];
    let mut fair: Vec<String> = vec![];
    for t in &shape.transitions {
        let n = &t.name;
        let mut a = Action::new(
            if t.receiver.is_some() {
                format!("Start_{n}")
            } else {
                format!("Fire_{n}")
            },
            "s",
        );
        a.guard.push(format!("Enabled_{n}(s)"));
        if t.auto {
            a.guard.push(format!("MayFire(\"{n}\", s)"));
            fair.push(a.name.clone());
        } else {
            a.guard.push("Quiescent".to_owned());
            a.guard.push(format!("\"{n}\" \\in Manual"));
            // A manual firing lifts the subject's failure marks; a parked
            // attempt keeps its mark (Executor::clear_marks).
            for r in shape.effectful() {
                a.set.insert(
                    format!("{}_mark", r.name),
                    format!(
                        "[{m}_mark EXCEPT ![s] = IF {m}_parked[s] # <<>> THEN @ ELSE FALSE]",
                        m = r.name
                    ),
                );
            }
        }
        let mut e = Edit::new(shape);
        for p in &t.consumes {
            e.take(p);
        }
        if t.receiver.is_some() {
            a.set.insert(
                format!("{n}_running"),
                format!("[{n}_running EXCEPT ![s] = TRUE]"),
            );
            a.set.insert(
                format!("{n}_attempts"),
                format!("[{n}_attempts EXCEPT ![s] = @ + 1]"),
            );
            a.set
                .insert(format!("{n}_unk"), format!("[{n}_unk EXCEPT ![s] = FALSE]"));
            a.set.insert(
                format!("{n}_moved"),
                format!("[{n}_moved EXCEPT ![s] = {{}}]"),
            );
            clear_superseded(&mut a, t, shape);
            e.finish(&mut a, Some(n));
            // The new attempt reads the current input; ranking every stamp
            // keeps them within the number of live reads.
            assert!(
                !a.set.contains_key(&format!("{n}_cur")),
                "a start of {n} moves its own read"
            );
            let u = format!("({{{n}_cur[s]}} \\cup {})", live(n));
            let parked = a
                .set
                .get(&format!("{n}_parked"))
                .cloned()
                .unwrap_or_else(|| format!("{n}_parked"));
            for (v, e) in [
                ("cur", format!("Rank({n}_cur[s], U)")),
                ("key", format!("Rank({n}_cur[s], U)")),
                (
                    "markkey",
                    format!("IF {n}_mark[s] THEN Rank({n}_markkey[s], U) ELSE 0"),
                ),
            ] {
                a.set.insert(
                    format!("{n}_{v}"),
                    format!("[{n}_{v} EXCEPT ![s] = LET U == {u} IN {e}]"),
                );
            }
            a.set.insert(
                format!("{n}_parked"),
                format!("[({parked}) EXCEPT ![s] = RekeyAll(@, {u})]"),
            );
        } else {
            for p in &t.consumes {
                e.commit_take(p);
            }
            for p in t.produces.iter().chain(&t.facts) {
                e.put(p);
            }
            e.finish(&mut a, None);
        }
        actions.push(a);
    }
    let mut env_actions: Vec<Action> = vec![];
    for t in shape.effectful() {
        let n = &t.name;
        let probe = t.receiver == Some(Receiver::StateProbe);
        // Done: a fresh attempt records its outputs; a stale one commits its
        // consumption and the facts whose own read row did not move.
        let mut done = Action::new(format!("Done_{n}"), "s");
        done.guard.push(format!("{n}_running[s]"));
        done.guard.push("Quiescent".to_owned());
        done.guard.push(format!("\"ok\" \\in Outcomes[\"{n}\"]"));
        let mut fresh = Edit::new(shape);
        let mut stale = Edit::new(shape);
        for p in &t.consumes {
            fresh.commit_take(p);
            stale.commit_take(p);
        }
        // Lent counts this attempt until running' is FALSE: put against the
        // post-commit holdings.
        for p in t.produces.iter().chain(&t.facts) {
            fresh.put(p);
        }
        // Without the own skip: a resolved parked attempt's puts move the
        // rows of the running one, which Verify takes from here.
        let mut fa = Action::new(String::new(), "s");
        fresh.finish(&mut fa, None);
        let mut sa = Action::new(String::new(), "s");
        for p in &t.facts {
            let mut one = Edit::new(shape);
            one.released = stale.released.clone();
            one.put(p);
            // One put per output: the first put into a read row moves it, so
            // the output of the same place in `produces` is withheld.
            if t.produces.contains(p) && !t.reads.contains(p) {
                one.put(p);
            }
            let put = one.exprs[p].clone();
            // Only a read row compares and sets; an inhibit-only row held
            // nothing, so its fact is put although the row moved (322/E3.b).
            let put = if t.reads.contains(p) {
                format!(
                    "IF \"{p}\" \\in {n}_moved[s] THEN {cur} ELSE {put}",
                    cur = stale.cur(p)
                )
            } else {
                put
            };
            stale.exprs.insert(p.clone(), put);
            if t.reads.contains(p) {
                stale
                    .bumped_if
                    .insert(p.clone(), format!("~(\"{p}\" \\in {n}_moved[s])"));
            } else {
                stale.bumped.insert(p.clone());
            }
        }
        stale.finish(&mut sa, None);
        let ended = [
            (
                format!("{n}_running"),
                format!("[{n}_running EXCEPT ![s] = FALSE]"),
            ),
            (
                format!("{n}_attempts"),
                format!("[{n}_attempts EXCEPT ![s] = 0]"),
            ),
            (
                format!("{n}_retry"),
                format!("[{n}_retry EXCEPT ![s] = FALSE]"),
            ),
            (
                format!("{n}_moved"),
                format!("[{n}_moved EXCEPT ![s] = {{}}]"),
            ),
        ];
        let keys: BTreeSet<String> = fa.set.keys().chain(sa.set.keys()).cloned().collect();
        for k in keys {
            let f = fa.set.get(&k).cloned().unwrap_or_else(|| k.clone());
            let st = sa.set.get(&k).cloned().unwrap_or_else(|| k.clone());
            done.set
                .insert(k, format!("IF {n}_moved[s] = {{}} THEN {f} ELSE {st}"));
        }
        let running_sets: Vec<(String, String)> = ["moved", "superseded"]
            .iter()
            .filter_map(|v| {
                let k = format!("{n}_{v}");
                done.set.get(&k).map(|e| (k, e.clone()))
            })
            .collect();
        for (k, v) in ended.iter().cloned() {
            done.set.insert(k, v);
        }
        clear_superseded(&mut done, t, shape);
        // A fresh Done lifts the mark; a stale one lifts it when the mark's
        // read content differs (Executor::record). The spec has no content:
        // equal stamps keep the mark, different stamps allow both.
        done.set.insert(
            format!("{n}_mark"),
            format!(
                "\\in {{[{n}_mark EXCEPT ![s] = b] : b \\in IF {n}_moved[s] = {{}} THEN {{FALSE}} ELSE IF {n}_markkey[s] = {n}_key[s] THEN {{{n}_mark[s]}} ELSE {{FALSE, {n}_mark[s]}}}}"
            ),
        );
        if probe {
            done.set.insert(
                format!("{n}_probe"),
                format!("[{n}_probe EXCEPT ![s] = FALSE]"),
            );
        }
        env_actions.push(done);

        // Failed: the inputs go back, the mark is set; while the run is open a
        // retryable cause within the count bound waits for the retry timer,
        // any other ends the run and puts the failure port token.
        let superseding = !t.superseding_rows(shape).is_empty();
        let record = if superseding {
            format!(
                "[moved |-> {n}_moved[s], superseded |-> {n}_superseded[s], key |-> {n}_key[s]]"
            )
        } else {
            format!("[moved |-> {n}_moved[s], key |-> {n}_key[s]]")
        };
        // The running attempt's sets once it parks, `when` it parks.
        let parked_clears = |when: &str| {
            let mut m = BTreeMap::from([(
                format!("{n}_moved"),
                format!("[{n}_moved EXCEPT ![s] = {when}{{}}]"),
            )]);
            if superseding {
                m.insert(
                    format!("{n}_superseded"),
                    format!("[{n}_superseded EXCEPT ![s] = {when}{{}}]"),
                );
            }
            m
        };
        let mut failed = Action::new(format!("Failed_{n}"), "s, retryable");
        failed.guard.push(format!("{n}_running[s]"));
        failed.guard.push("Quiescent".to_owned());
        failed.guard.push(format!(
            "retryable \\in (IF \"failed\" \\in Outcomes[\"{n}\"] THEN {{FALSE}} ELSE {{}}) \\cup (IF \"failed_retryable\" \\in Outcomes[\"{n}\"] THEN {{TRUE}} ELSE {{}})"
        ));
        let mut back = Edit::new(shape);
        for p in &t.consumes {
            back.restore(p);
        }
        for p in t.superseding_rows(shape) {
            let restored = back.exprs[p].clone();
            back.exprs.insert(
                p.to_owned(),
                format!("IF \"{p}\" \\in {n}_superseded[s] THEN {p} ELSE {restored}"),
            );
        }
        let not_probe = if probe {
            format!(" /\\ ~{n}_probe[s]")
        } else {
            String::new()
        };
        let waits = match t.max_attempts {
            Some(max) => format!("(retryable{not_probe} /\\ {n}_attempts[s] < {max})"),
            None => "FALSE".to_owned(),
        };
        let mut ported = Edit::new(shape);
        ported.exprs = back.exprs.clone();
        if let Some(port) = &t.on_failure {
            ported.put(port);
        }
        let mut pa = Action::new(String::new(), "s");
        ported.finish(&mut pa, Some(n));
        let mut ba = Action::new(String::new(), "s");
        back.finish(&mut ba, Some(n));
        let keys: BTreeSet<String> = pa.set.keys().chain(ba.set.keys()).cloned().collect();
        for k in keys {
            let p = pa.set.get(&k).cloned().unwrap_or_else(|| k.clone());
            let b = ba.set.get(&k).cloned().unwrap_or_else(|| k.clone());
            failed.set.insert(
                k,
                format!("IF {n}_attempts[s] > 0 /\\ ~{waits} THEN {p} ELSE {b}"),
            );
        }
        failed.set.insert(
            format!("{n}_running"),
            format!("[{n}_running EXCEPT ![s] = FALSE]"),
        );
        failed.set.insert(
            format!("{n}_moved"),
            format!("[{n}_moved EXCEPT ![s] = {{}}]"),
        );
        failed.set.insert(
            format!("{n}_mark"),
            format!("[{n}_mark EXCEPT ![s] = TRUE]"),
        );
        failed.set.insert(
            format!("{n}_markkey"),
            format!("[{n}_markkey EXCEPT ![s] = {n}_key[s]]"),
        );
        clear_superseded(&mut failed, t, shape);
        failed.set.insert(
            format!("{n}_retry"),
            format!("[{n}_retry EXCEPT ![s] = {n}_attempts[s] > 0 /\\ {waits}]"),
        );
        failed.set.insert(
            format!("{n}_attempts"),
            format!(
                "[{n}_attempts EXCEPT ![s] = IF {n}_attempts[s] > 0 /\\ {waits} THEN @ ELSE 0]"
            ),
        );
        if probe {
            failed.set.insert(
                format!("{n}_probe"),
                format!("[{n}_probe EXCEPT ![s] = FALSE]"),
            );
        }
        // An occurrence that saw an unknown outcome parks on a failure: an
        // earlier attempt may have taken effect.
        let mut parks = BTreeMap::from([
            (
                format!("{n}_running"),
                format!("[{n}_running EXCEPT ![s] = FALSE]"),
            ),
            (
                format!("{n}_parked"),
                format!("[{n}_parked EXCEPT ![s] = Append(@, {record})]"),
            ),
            (
                format!("{n}_mark"),
                format!("[{n}_mark EXCEPT ![s] = TRUE]"),
            ),
            (
                format!("{n}_markkey"),
                format!("[{n}_markkey EXCEPT ![s] = {n}_key[s]]"),
            ),
        ]);
        parks.extend(parked_clears(""));
        // A probe's failure says that no earlier attempt took effect: the
        // occurrence fails instead.
        let parking = format!("{n}_unk[s]{not_probe}");
        let keys: BTreeSet<String> = failed.set.keys().chain(parks.keys()).cloned().collect();
        for k in keys {
            let f = failed.set.get(&k).cloned().unwrap_or_else(|| k.clone());
            let p = parks.get(&k).cloned().unwrap_or_else(|| k.clone());
            failed
                .set
                .insert(k, format!("IF {parking} THEN {p} ELSE {f}"));
        }
        env_actions.push(failed);

        // Unknown: the receiver decides. keyed: a new attempt while the count
        // bound allows; state_probe: one probe attempt; otherwise the attempt
        // parks with its inputs.
        let continues = match t.receiver {
            Some(Receiver::Keyed) => match t.max_attempts {
                Some(max) => format!("({n}_attempts[s] > 0 /\\ {n}_attempts[s] < {max})"),
                None => "FALSE".to_owned(),
            },
            Some(Receiver::StateProbe) => format!("~{n}_probe[s]"),
            _ => "FALSE".to_owned(),
        };
        let unknown_set = |a: &mut Action| {
            let mut m = BTreeMap::new();
            m.insert(
                format!("{n}_running"),
                format!("[{n}_running EXCEPT ![s] = {continues}]"),
            );
            m.insert(
                format!("{n}_parked"),
                format!(
                    "[{n}_parked EXCEPT ![s] = IF {continues} THEN @ ELSE Append(@, {record})]"
                ),
            );
            let unless = format!("IF {continues} THEN @ ELSE ");
            m.extend(parked_clears(&unless));
            m.insert(
                format!("{n}_mark"),
                format!("[{n}_mark EXCEPT ![s] = IF {continues} THEN @ ELSE TRUE]"),
            );
            m.insert(
                format!("{n}_markkey"),
                format!("[{n}_markkey EXCEPT ![s] = IF {continues} THEN @ ELSE {n}_key[s]]"),
            );
            m.insert(format!("{n}_unk"), format!("[{n}_unk EXCEPT ![s] = TRUE]"));
            if t.receiver == Some(Receiver::Keyed) {
                m.insert(
                    format!("{n}_attempts"),
                    format!("[{n}_attempts EXCEPT ![s] = IF {continues} THEN @ + 1 ELSE @]"),
                );
            }
            if probe {
                m.insert(
                    format!("{n}_probe"),
                    format!("[{n}_probe EXCEPT ![s] = {continues}]"),
                );
            }
            a.set.extend(m);
        };
        let mut unknown = Action::new(format!("Unknown_{n}"), "s");
        unknown.guard.push(format!("{n}_running[s]"));
        unknown.guard.push("Quiescent".to_owned());
        unknown
            .guard
            .push(format!("\"unknown\" \\in Outcomes[\"{n}\"]"));
        unknown_set(&mut unknown);
        env_actions.push(unknown);
        if t.abandon {
            let mut ab = Action::new(format!("Abandon_{n}"), "s");
            ab.guard.push(format!("{n}_running[s]"));
            ab.guard.push("\"abandon\" \\in Timers".to_owned());
            if t.run_ends_before_abandon {
                ab.guard.push(format!("{n}_attempts[s] = 0"));
            }
            unknown_set(&mut ab);
            env_actions.push(ab);
        }
        if t.run_timer {
            let mut rt = Action::new(format!("RunTimeout_{n}"), "s");
            rt.guard.push(format!("{n}_attempts[s] > 0"));
            rt.guard.push("\"run\" \\in Timers".to_owned());
            rt.set.insert(
                format!("{n}_attempts"),
                format!("[{n}_attempts EXCEPT ![s] = 0]"),
            );
            rt.set.insert(
                format!("{n}_retry"),
                format!("[{n}_retry EXCEPT ![s] = FALSE]"),
            );
            let mut e = Edit::new(shape);
            if let Some(port) = &t.on_timeout {
                e.put(port);
            }
            // The run timer leaves the attempt open: its port put moves T's
            // own rows like any other put.
            e.finish(&mut rt, None);
            env_actions.push(rt);
        }
        if t.max_attempts.is_some() {
            let mut rd = Action::new(format!("RetryDue_{n}"), "s");
            rd.guard.push(format!("{n}_retry[s]"));
            rd.guard.push("\"retry\" \\in Timers".to_owned());
            rd.set.insert(
                format!("{n}_retry"),
                format!("[{n}_retry EXCEPT ![s] = FALSE]"),
            );
            rd.set.insert(
                format!("{n}_mark"),
                format!("[{n}_mark EXCEPT ![s] = FALSE]"),
            );
            env_actions.push(rd);
        }
        // The user resolves a parked attempt; a retry waits until none of T
        // runs for s, as the executor refuses it.
        let resolvable = |name: &str, how: &str| {
            let mut a = Action::new(format!("{name}_{n}"), "s, k");
            if how == "retry" {
                a.guard.push(format!("~{n}_running[s]"));
            }
            a.guard.push("Quiescent".to_owned());
            a.guard.push(format!("\"{how}\" \\in Resolutions"));
            a
        };
        // Parked attempt `k` leaves the park, after the action's own puts
        // moved the rows of the attempts that stay.
        let unpark = |a: &mut Action| {
            let rest = a
                .set
                .get(&format!("{n}_parked"))
                .cloned()
                .unwrap_or_else(|| format!("{n}_parked"));
            a.set.insert(
                format!("{n}_parked"),
                format!("[({rest}) EXCEPT ![s] = RemoveAt(@, k)]"),
            );
        };
        let mut retry = resolvable("ResolveRetry", "retry");
        retry.set.insert(
            format!("{n}_running"),
            format!("[{n}_running EXCEPT ![s] = TRUE]"),
        );
        retry.set.insert(
            format!("{n}_moved"),
            format!("[{n}_moved EXCEPT ![s] = {n}_parked[s][k].moved]"),
        );
        retry.set.insert(
            format!("{n}_key"),
            format!("[{n}_key EXCEPT ![s] = {n}_parked[s][k].key]"),
        );
        if superseding {
            retry.set.insert(
                format!("{n}_superseded"),
                format!("[{n}_superseded EXCEPT ![s] = {n}_parked[s][k].superseded]"),
            );
        }
        unpark(&mut retry);
        retry
            .set
            .insert(format!("{n}_unk"), format!("[{n}_unk EXCEPT ![s] = TRUE]"));
        env_actions.push(retry);
        // Verify records the outputs against the parked attempt's read trace,
        // whose moved rows the spec carries across the park.
        let mut verify = resolvable("ResolveVerify", "verify");
        let from_parked =
            |v: &str| v.replace(&format!("{n}_moved[s]"), &format!("{n}_parked[s][k].moved"));
        let done_like: Vec<(String, String)> = env_actions
            .iter()
            .find(|a| a.name == format!("Done_{n}"))
            .expect("Done is pushed above")
            .set
            .iter()
            .filter(|(k, _)| {
                !k.starts_with(&format!("{n}_"))
                    || k.ends_with("_mark")
                    || k.ends_with("_parked")
                    || k.ends_with("_cur")
            })
            .map(|(k, v)| {
                let v = from_parked(v);
                // Verify compares the mark with the parked attempt's read.
                let v = if *k == format!("{n}_mark") {
                    v.replace(&format!("{n}_key[s]"), &format!("{n}_parked[s][k].key"))
                } else {
                    v
                };
                (k.clone(), v)
            })
            .collect();
        for (k, v) in done_like {
            verify.set.insert(k, v);
        }
        verify.set.insert(
            format!("{n}_attempts"),
            format!("[{n}_attempts EXCEPT ![s] = 0]"),
        );
        // A running attempt keeps its sets, moved by the verified puts; its
        // moved set stays as it is when the puts move none of its rows.
        let moved = format!("{n}_moved");
        let mut kept = vec![(moved.clone(), moved)];
        for (k, v) in &running_sets {
            kept.retain(|(m, _)| m != k);
            kept.push((k.clone(), from_parked(v)));
        }
        for (k, v) in kept {
            verify.set.insert(
                k.clone(),
                format!("IF {n}_running[s] THEN {v} ELSE [{k} EXCEPT ![s] = {{}}]"),
            );
        }
        verify.set.insert(
            format!("{n}_retry"),
            format!("[{n}_retry EXCEPT ![s] = FALSE]"),
        );
        unpark(&mut verify);
        env_actions.push(verify);
        let mut drop = resolvable("ResolveDrop", "drop");
        let mut e = Edit::new(shape);
        for p in &t.consumes {
            e.commit_take(p);
        }
        if let Some(port) = &t.on_failure {
            let mut with_port = Edit::new(shape);
            with_port.released = e.released.clone();
            with_port.put(port);
            e.exprs.insert(
                port.clone(),
                format!(
                    "IF {n}_attempts[s] > 0 THEN {} ELSE {port}",
                    with_port.exprs[port]
                ),
            );
            e.bumped_if
                .insert(port.clone(), format!("{n}_attempts[s] > 0"));
        }
        e.finish(&mut drop, None);
        unpark(&mut drop);
        drop.set.insert(
            format!("{n}_attempts"),
            format!("[{n}_attempts EXCEPT ![s] = 0]"),
        );
        drop.set.insert(
            format!("{n}_retry"),
            format!("[{n}_retry EXCEPT ![s] = FALSE]"),
        );
        env_actions.push(drop);
    }
    for p in &shape.places {
        if matches!(p.disc, Disc::Pool(_)) {
            continue;
        }
        let name = &p.name;
        let mut write = Action::new(format!("Write_{name}"), "s");
        write.guard.push("Quiescent".to_owned());
        write.guard.push(format!("\"{name}\" \\in Written"));
        let mut e = Edit::new(shape);
        e.put(name);
        e.finish(&mut write, None);
        env_actions.push(write);
        let mut retract = Action::new(format!("Retract_{name}"), "s");
        retract.guard.push("Quiescent".to_owned());
        retract.guard.push(format!("\"{name}\" \\in Retracted"));
        retract.guard.push(has(shape, name));
        let mut e = Edit::new(shape);
        e.take(name);
        e.commit_take(name);
        e.finish(&mut retract, None);
        env_actions.push(retract);
    }
    writeln!(w).unwrap();
    let emit_action = |w: &mut String, a: &Action| {
        let unchanged: Vec<&str> = vars
            .iter()
            .filter(|v| !a.set.contains_key(*v))
            .map(String::as_str)
            .collect();
        writeln!(w, "{}({}) ==", a.name, a.params).unwrap();
        for g in &a.guard {
            writeln!(w, "  /\\ {g}").unwrap();
        }
        for (v, e) in &a.set {
            match e.strip_prefix("\\in ") {
                Some(choices) => writeln!(w, "  /\\ {v}' \\in {choices}").unwrap(),
                None => writeln!(w, "  /\\ {v}' = {e}").unwrap(),
            }
        }
        if !unchanged.is_empty() {
            writeln!(w, "  /\\ UNCHANGED <<{}>>", unchanged.join(", ")).unwrap();
        }
        writeln!(w).unwrap();
    };
    writeln!(w, "\\* Firings of the net.").unwrap();
    for a in &actions {
        emit_action(w, a);
    }
    writeln!(
        w,
        "\\* What the outside world does; {} says which of it may happen.",
        names.env
    )
    .unwrap();
    for a in &env_actions {
        emit_action(w, a);
    }
    let call = |a: &Action| match a.params.as_str() {
        "s" => format!("{}(s)", a.name),
        "s, k" => {
            let t = a
                .name
                .split_once('_')
                .expect("a resolution names its transition")
                .1;
            format!("\\E k \\in DOMAIN {t}_parked[s] : {}(s, k)", a.name)
        }
        _ => format!("\\E r \\in {{FALSE, TRUE}} : {}(s, r)", a.name),
    };
    let is_timer = |a: &&Action| {
        ["Abandon_", "RunTimeout_", "RetryDue_"]
            .iter()
            .any(|t| a.name.starts_with(t))
    };
    let groups: [(&str, Vec<&Action>); 4] = [
        (
            "AutoNext",
            actions.iter().filter(|a| fair.contains(&a.name)).collect(),
        ),
        (
            "ManualNext",
            actions.iter().filter(|a| !fair.contains(&a.name)).collect(),
        ),
        ("TimerNext", env_actions.iter().filter(is_timer).collect()),
        (
            "CallNext",
            env_actions.iter().filter(|a| !is_timer(a)).collect(),
        ),
    ];
    for (def, group) in &groups {
        if group.is_empty() {
            writeln!(w, "{def} == FALSE").unwrap();
            continue;
        }
        writeln!(
            w,
            "{def} == \\E s \\in Subj :\n  \\/ {}",
            group
                .iter()
                .map(|a| call(a))
                .collect::<Vec<_>>()
                .join("\n  \\/ ")
        )
        .unwrap();
    }
    writeln!(
        w,
        "\\* The executor fires auto transitions; the user fires manual ones."
    )
    .unwrap();
    writeln!(w, "NetNext == AutoNext \\/ ManualNext").unwrap();
    writeln!(w, "EnvNext == TimerNext \\/ CallNext").unwrap();
    writeln!(w, "Next == NetNext \\/ EnvNext").unwrap();
    writeln!(w, "Spec == Init /\\ [][Next]_vars").unwrap();
    writeln!(
        w,
        "\\* The executor fires every enabled auto pair before it returns."
    )
    .unwrap();
    let fairness = if fair.is_empty() {
        "TRUE".to_owned()
    } else {
        let wf: Vec<String> = fair.iter().map(|f| format!("WF_vars({f}(s))")).collect();
        format!("\\A s \\in Subj : {}", wf.join(" /\\ "))
    };
    writeln!(w, "AutoFairness == {fairness}").unwrap();
    writeln!(w, "====").unwrap();
    out
}
