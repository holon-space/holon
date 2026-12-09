//! Drawn net files through the loader and the TLA+ generator: every net the
//! loader accepts becomes modules SANY parses, or an `Err` that names the
//! construct the modules cannot express. Never a module SANY refuses.
//!
//! SANY is java: TLA2TOOLS_JAR names the jar (run.py sets it), so the test is
//! ignored in a plain `cargo test`.

#[allow(dead_code)]
mod drawn_net;
#[path = "../examples/net_to_tla/generate.rs"]
#[allow(dead_code)]
mod generate;

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use drawn_net::*;
use petri_workflow::exec::Body;
use petri_workflow::exec::Class;
use petri_workflow::exec::Executor;
use petri_workflow::exec::LoadError;
use petri_workflow::exec::NetDef;
use petri_workflow::exec::PureBody;
use petri_workflow::exec::Read;
use petri_workflow::exec::Record;
use petri_workflow::exec::TransitionDef;
use petri_workflow::exec::Trigger;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

/// A transition that reads or inhibits, and does not consume, a place
/// another effectful transition takes: the take's open attempt holds its
/// binding.
struct Hold {
    reader: String,
    place: String,
    take: String,
    single_token: bool,
    reader_effectful: bool,
    reader_manual: bool,
    reader_consumes: bool,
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
                            reader_manual: !t.auto,
                            reader_consumes: !t.consumes.is_empty(),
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
                .filter(|g| g.contains("_parked[s]"))
                .map(move |g| format!("{reader}: {g}"))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The conjunct over the take's parked attempts: each one superseded on a
/// single-token place, none on a FIFO row.
fn expected_guard(h: &Hold) -> String {
    let t = &h.take;
    let guard = if h.single_token {
        format!(
            "(\\A k \\in DOMAIN {t}_parked[s] : \"{}\" \\in {t}_parked[s][k].superseded)",
            h.place
        )
    } else {
        format!("{t}_parked[s] = <<>>")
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

fn jar() -> PathBuf {
    let jar = std::env::var("TLA2TOOLS_JAR")
        .expect("TLA2TOOLS_JAR names tla2tools.jar; docs/Testing/ModelChecking/run.py sets it");
    assert!(
        Path::new(&jar).is_file(),
        "TLA2TOOLS_JAR={jar} is not a file"
    );
    PathBuf::from(jar)
}

static CASE: AtomicUsize = AtomicUsize::new(0);
static REFUSED: AtomicUsize = AtomicUsize::new(0);
static HELD: AtomicUsize = AtomicUsize::new(0);
static SUPERSEDING: AtomicUsize = AtomicUsize::new(0);
static NOT_SUPERSEDING: AtomicUsize = AtomicUsize::new(0);
static POOL_ONLY_AUTO: AtomicUsize = AtomicUsize::new(0);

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
    let pools_only = |t: &drawn_net::T| {
        t.consumes
            .iter()
            .chain(&t.reads)
            .all(|p| matches!(net.places[*p].1, drawn_net::Cap::Pool(_)))
    };
    if let Some(t) = net.transitions.iter().find(|t| t.auto && pools_only(t)) {
        prop_assert!(
            matches!(&first, Err(generate::GenError::PoolOnlyAuto(n)) if *n == t.name),
            "the generator does not refuse {} by PoolOnlyAuto: {:?}\n{yaml}",
            t.name,
            first.as_ref().err()
        );
        pool_only_auto_refused_at_load(def, &t.name)?;
        POOL_ONLY_AUTO.fetch_add(1, Ordering::Relaxed);
        return Ok(());
    }
    let bad = net.bad_names();
    let holds = net.holds();
    let held_effect = holds.iter().any(|h| h.reader_effectful);
    let held_manual = holds.iter().any(|h| h.reader_manual);
    let held_consumer = holds.iter().any(|h| h.reader_consumes);
    let refires = |t: &drawn_net::T| {
        t.auto
            && t.effect.is_none()
            && t.consumes.is_empty()
            && !t
                .produces
                .iter()
                .chain(&t.facts)
                .any(|p| t.inhibits.contains(p))
    };
    let probe_abandon = |t: &drawn_net::T| {
        matches!(
            t.effect,
            Some((_, drawn_net::Recv::StateProbe | drawn_net::Recv::Keyed))
        ) && t.timers.abandon.is_some()
    };
    let port_read = |t: &drawn_net::T, p: &usize| t.reads.contains(p);
    let porting = net
        .transitions
        .iter()
        .any(|t| t.on_failure.iter().any(|p| port_read(t, p)));
    let pool_fact = |t: &drawn_net::T, p: &usize| {
        t.effect.is_some()
            && t.reads.contains(p)
            && matches!(net.places[*p].1, drawn_net::Cap::Pool(_))
    };
    let pooling = net
        .transitions
        .iter()
        .any(|t| t.facts.iter().any(|p| pool_fact(t, p)));
    let earlier = held_effect || held_manual || held_consumer;
    let refiring = net.transitions.iter().any(refires);
    let probing = net.transitions.iter().any(probe_abandon);
    match first {
        Ok(_) if bad.is_empty() && held_effect => Err(TestCaseError::fail(format!(
            "no refusal of an effectful reader that a take holds\n{yaml}"
        ))),
        Ok(_) if bad.is_empty() && held_manual => Err(TestCaseError::fail(format!(
            "no refusal of a manual reader that a take holds\n{yaml}"
        ))),
        Ok(_) if bad.is_empty() && held_consumer => Err(TestCaseError::fail(format!(
            "no refusal of a consuming reader that a take holds\n{yaml}"
        ))),
        Ok(_) if bad.is_empty() && refiring => Err(TestCaseError::fail(format!(
            "no refusal of a transition that its own firing leaves enabled\n{yaml}"
        ))),
        Ok(_) if bad.is_empty() && probing => Err(TestCaseError::fail(format!(
            "no refusal of a retry or probe beside an abandon timer\n{yaml}"
        ))),
        Ok(_) if bad.is_empty() && porting => Err(TestCaseError::fail(format!(
            "no refusal of a failure port into a place its transition reads\n{yaml}"
        ))),
        Ok(_) if bad.is_empty() && pooling => Err(TestCaseError::fail(format!(
            "no refusal of a fact into a pool its transition reads\n{yaml}"
        ))),
        Err(generate::GenError::FactIntoReadPool { transition, place })
            if bad.is_empty() && !earlier && !refiring && !probing && !porting =>
        {
            prop_assert!(
                net.transitions.iter().any(|t| t.name == transition
                    && t.facts
                        .iter()
                        .any(|p| net.places[*p].0 == place && pool_fact(t, p))),
                "the refusal of {transition} on {place} names no fact into a read pool of the net\n{yaml}"
            );
            REFUSED.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        Err(generate::GenError::PortIntoRead { transition, place })
            if bad.is_empty() && !earlier && !refiring && !probing =>
        {
            prop_assert!(
                net.transitions.iter().any(|t| t.name == transition
                    && t.on_failure
                        .iter()
                        .any(|p| net.places[*p].0 == place && port_read(t, p))),
                "the refusal of {transition} on {place} names no port into a read place of the net\n{yaml}"
            );
            REFUSED.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        Err(generate::GenError::Refires(t)) if bad.is_empty() && !earlier => {
            prop_assert!(
                net.transitions.iter().any(|u| u.name == t && refires(u)),
                "the refusal names {t}, which its own firing does not leave enabled\n{yaml}"
            );
            REFUSED.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        Err(generate::GenError::ContinuedAfterAbandon(t))
            if bad.is_empty() && !earlier && !refiring =>
        {
            prop_assert!(
                net.transitions
                    .iter()
                    .any(|u| u.name == t && probe_abandon(u)),
                "the refusal names {t}, which has no retry or probe with an abandon timer\n{yaml}"
            );
            REFUSED.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        Err(generate::GenError::HeldConsumer {
            reader,
            place,
            take,
        }) if bad.is_empty() && !held_effect && !held_manual => {
            prop_assert!(
                holds.iter().any(|h| h.reader_consumes
                    && (&h.reader, &h.place, &h.take) == (&reader, &place, &take)),
                "the refusal of {reader} held on {place} by {take} names no consuming hold of the net\n{yaml}"
            );
            REFUSED.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        Err(generate::GenError::HeldManual {
            reader,
            place,
            take,
        }) if bad.is_empty() && !held_effect => {
            prop_assert!(
                holds.iter().any(|h| h.reader_manual
                    && (&h.reader, &h.place, &h.take) == (&reader, &place, &take)),
                "the refusal of {reader} held on {place} by {take} names no manual hold of the net\n{yaml}"
            );
            REFUSED.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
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

/// The executor refuses the net the generator refused by `PoolOnlyAuto`,
/// for the same transition.
fn pool_only_auto_refused_at_load(
    def: NetDef<String>,
    transition: &str,
) -> Result<(), TestCaseError> {
    match Executor::new(def) {
        Err(LoadError::NoSubject(t)) if t == transition => Ok(()),
        Err(e) => Err(TestCaseError::fail(format!(
            "the executor refuses {transition} by {e:?}, not NoSubject"
        ))),
        Ok(_) => Err(TestCaseError::fail(format!(
            "the executor loads {transition}, which the generator refuses by PoolOnlyAuto"
        ))),
    }
}

/// A net built in Rust, which no loader has checked, with an auto
/// transition that consumes one pool and reads another.
#[test]
fn a_built_pool_only_auto_transition_is_refused_by_the_generator_and_the_executor() {
    let bind: Read<String> = Arc::new(|_, _| Some(Record::new()));
    let body: PureBody<String> = Arc::new(|_, _| Ok(vec![]));
    let net = NetDef::new(generate::HOST)
        .pool("Cpu", Class::Process, 2)
        .pool("Disk", Class::Process, 1)
        .place("Done", Class::Process)
        .transition(
            TransitionDef::new("Take", Trigger::Auto, bind, Body::Pure(body))
                .consumes("Cpu")
                .reads("Disk")
                .inhibits("Done"),
        );
    let refused = generate::generate(&net, &NAMES).err();
    assert_eq!(
        refused,
        Some(generate::GenError::PoolOnlyAuto("Take".to_owned()))
    );
    pool_only_auto_refused_at_load(net, "Take").unwrap();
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
        "random cases: {cases}; SANY runs: {}; named refusals: {}; pool-only auto refusals: {}; nets with a held reader: {}; takes of a single-token place: {}; takes of FIFO or pool places only: {}",
        CASE.load(Ordering::Relaxed),
        REFUSED.load(Ordering::Relaxed),
        POOL_ONLY_AUTO.load(Ordering::Relaxed),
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
