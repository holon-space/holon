//! Properties of the planted-fault switch over drawn variable values, hits
//! paths, asked names and processes (one `Switch` per process, all appending
//! to one hits file):
//! - the error class follows from the inputs alone, and nothing else panics;
//! - `armed(n)` is true exactly for the switched-on name;
//! - the hits counter counts the armed calls of its process;
//! - the hits file holds one `<name> <pid>` line per process that hit the fault
//!   at least once, and none when no process did.

use std::cell::Cell;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use planted_faults::Switch;
use planted_faults::SwitchError;
use proptest::prelude::*;

const NAMES: &[&str] = &[
    "holon-filesystem::store-moved-reads-refused",
    "holon-core::off-by-one",
    "petri_workflow::x2",
];

#[derive(Debug, Clone)]
enum FaultValue {
    Unset,
    Valid(usize),
    Bad(String),
}

#[derive(Debug, Clone, Copy)]
enum HitsPath {
    Unset,
    Writable,
    InMissingDir,
    IsADirectory,
}

#[derive(Debug, Clone)]
struct Case {
    on: bool,
    fault: FaultValue,
    hits: HitsPath,
    /// Per process: indexes into NAMES of the asked names, in call order.
    processes: Vec<Vec<usize>>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Class {
    Ok,
    BuildWithoutOn,
    BadName,
    HitsUnset,
    HitsNotWritable,
}

fn class(r: &Result<Switch, SwitchError>) -> Class {
    match r {
        Ok(_) => Class::Ok,
        Err(SwitchError::BuildWithoutOn { .. }) => Class::BuildWithoutOn,
        Err(SwitchError::BadName(_)) => Class::BadName,
        Err(SwitchError::HitsUnset(_)) => Class::HitsUnset,
        Err(SwitchError::HitsNotWritable { .. }) => Class::HitsNotWritable,
    }
}

fn expected_class(c: &Case) -> Class {
    let fault_set = !matches!(c.fault, FaultValue::Unset);
    let hits_set = !matches!(c.hits, HitsPath::Unset);
    if !c.on && (fault_set || hits_set) {
        return Class::BuildWithoutOn;
    }
    match (&c.fault, c.hits) {
        (FaultValue::Bad(_), _) => Class::BadName,
        (FaultValue::Valid(_), HitsPath::Unset) => Class::HitsUnset,
        (_, HitsPath::InMissingDir | HitsPath::IsADirectory) => Class::HitsNotWritable,
        _ => Class::Ok,
    }
}

fn hits_path(dir: &Path, h: HitsPath) -> Option<PathBuf> {
    match h {
        HitsPath::Unset => None,
        HitsPath::Writable => Some(dir.join("fault.hits")),
        HitsPath::InMissingDir => Some(dir.join("missing").join("fault.hits")),
        HitsPath::IsADirectory => Some(dir.to_path_buf()),
    }
}

fn check(c: &Case) -> Result<(), TestCaseError> {
    let dir = tempfile::tempdir().expect("a temp dir");
    let fault = match &c.fault {
        FaultValue::Unset => None,
        FaultValue::Valid(i) => Some(NAMES[*i].to_string()),
        FaultValue::Bad(s) => Some(s.clone()),
    };
    let hits = hits_path(dir.path(), c.hits);
    let want = expected_class(c);
    let mut processes_hit = 0;
    for calls in &c.processes {
        let r = Switch::parse(c.on, fault.clone(), hits.clone());
        prop_assert_eq!(class(&r), want, "{:?}", r);
        let Ok(switch) = r else { continue };
        let mut armed_calls = 0;
        for &i in calls {
            let armed = switch.armed(NAMES[i]);
            prop_assert_eq!(
                armed,
                fault.as_deref() == Some(NAMES[i]),
                "armed({})",
                NAMES[i]
            );
            armed_calls += u64::from(armed);
        }
        prop_assert_eq!(switch.hits(), armed_calls);
        processes_hit += usize::from(armed_calls > 0);
    }
    if want == Class::Ok
        && let Some(path) = hits
    {
        let text = fs::read_to_string(&path).expect("the hits file was created");
        let lines: Vec<&str> = text.lines().collect();
        prop_assert_eq!(lines.len(), processes_hit, "{:?}", text);
        let pid = std::process::id();
        for line in lines {
            prop_assert_eq!(line, format!("{} {pid}", fault.as_deref().unwrap()));
        }
    }
    Ok(())
}

fn bad_name() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(String::new()),
        Just("M2".to_string()),
        Just("holon-filesystem::".to_string()),
        Just("::store-moved".to_string()),
        Just("holon-filesystem::Store-moved".to_string()),
        Just("holon-filesystem::store--moved".to_string()),
        Just("holon-filesystem::store-moved-".to_string()),
        Just("holon-filesystem:store-moved".to_string()),
        "[a-z]{1,8}::[a-z]{1,8} ",
        "[A-Z0-9_]{1,6}",
    ]
}

fn case() -> impl Strategy<Value = Case> {
    let fault = prop_oneof![
        Just(FaultValue::Unset),
        (0..NAMES.len()).prop_map(FaultValue::Valid),
        bad_name().prop_map(FaultValue::Bad),
    ];
    let hits = prop_oneof![
        Just(HitsPath::Unset),
        Just(HitsPath::Writable),
        Just(HitsPath::InMissingDir),
        Just(HitsPath::IsADirectory),
    ];
    let processes = prop::collection::vec(prop::collection::vec(0..NAMES.len(), 0..6), 1..4);
    (any::<bool>(), fault, hits, processes).prop_map(|(on, fault, hits, processes)| Case {
        on,
        fault,
        hits,
        processes,
    })
}

/// The bare probe names lanes used by hand, and a fault set without its hits
/// file.
fn examples() -> Vec<Case> {
    vec![
        Case {
            on: true,
            fault: FaultValue::Bad("M2".into()),
            hits: HitsPath::Writable,
            processes: vec![vec![0]],
        },
        Case {
            on: true,
            fault: FaultValue::Valid(0),
            hits: HitsPath::Unset,
            processes: vec![vec![0]],
        },
        Case {
            on: true,
            fault: FaultValue::Valid(0),
            hits: HitsPath::Writable,
            processes: vec![vec![0, 0, 1], vec![], vec![1], vec![0]],
        },
    ]
}

#[test]
fn switch_examples() {
    for c in examples() {
        check(&c).unwrap_or_else(|e| panic!("{c:?}: {e}"));
    }
}

proptest! {
    #[test]
    fn switch_classifies_and_counts(c in case()) {
        check(&c)?;
    }

    /// `from_env` is `parse` with the feature `on` of this build.
    #[test]
    fn from_env_is_parse_of_this_build(c in case()) {
        let dir = tempfile::tempdir().expect("a temp dir");
        let fault = match &c.fault {
            FaultValue::Unset => None,
            FaultValue::Valid(i) => Some(NAMES[*i].to_string()),
            FaultValue::Bad(s) => Some(s.clone()),
        };
        let hits = hits_path(dir.path(), c.hits);
        prop_assert_eq!(
            class(&Switch::from_env(fault.clone(), hits.clone())),
            class(&Switch::parse(cfg!(feature = "on"), fault, hits))
        );
    }
}

/// Without `on`, `armed` is a constant `false`, so the mutant branch of every
/// `fault!` folds away in that build.
#[cfg(not(feature = "on"))]
const _: () = assert!(!planted_faults::armed(NAMES[0]));

/// With no fault switched on (this test process sets neither variable), the
/// macro runs the original exactly once and the mutant never.
#[test]
fn fault_macro_runs_the_original_once_when_off() {
    assert!(std::env::var_os(planted_faults::FAULT_VAR).is_none());
    let (original, mutant) = (Cell::new(0), Cell::new(0));
    let v = planted_faults::fault!(
        "planted-faults::macro-check",
        {
            original.set(original.get() + 1);
            1
        },
        {
            mutant.set(mutant.get() + 1);
            2
        }
    );
    assert_eq!((v, original.get(), mutant.get()), (1, 1, 0));
}
