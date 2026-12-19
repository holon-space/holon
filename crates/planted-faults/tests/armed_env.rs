//! `fault!` read through the process environment: each error class stops the
//! process with a message that names its variable and value; a clean switch
//! runs the mutant for its own name only. One child process per drawn case.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::process::Command;

use planted_faults::FAULT_VAR;
use planted_faults::HITS_VAR;
use proptest::prelude::*;

const SITE: &str = "planted-faults::env-check";
const CHILD: &str = "PLANTED_FAULTS_ENV_CHILD";

#[test]
fn child() {
    if std::env::var_os(CHILD).is_some() {
        println!(
            "value={}",
            planted_faults::fault!("planted-faults::env-check", 1, 2)
        );
    }
}

#[derive(Debug, Clone)]
enum Hits {
    Unset,
    Writable,
    Directory,
    InMissingDir,
}

fn os(s: &str) -> Option<OsString> {
    Some(OsString::from(s))
}

fn env_case() -> impl Strategy<Value = (Option<OsString>, Hits)> {
    let fault = prop_oneof![
        Just(None),
        Just(os(SITE)),
        Just(os("planted-faults::other")),
        Just(os("")),
        "[A-Z0-9_]{1,6}".prop_map(|s| os(&s)),
        "[a-z]{1,6}::[a-z]{1,6}-?".prop_map(|s| os(&s)),
        "[a-z]{0,4}".prop_map(|s| Some(OsString::from_vec([s.as_bytes(), &[0xff]].concat()))),
    ];
    let hits = prop_oneof![
        Just(Hits::Unset),
        Just(Hits::Writable),
        Just(Hits::Directory),
        Just(Hits::InMissingDir)
    ];
    (fault, hits)
}

fn run(fault: &Option<OsString>, hits: &Hits) -> Result<(), TestCaseError> {
    let dir = tempfile::tempdir().unwrap();
    let path: Option<PathBuf> = match hits {
        Hits::Unset => None,
        Hits::Writable => Some(dir.path().join("f.hits")),
        Hits::Directory => Some(dir.path().to_path_buf()),
        Hits::InMissingDir => Some(dir.path().join("missing").join("f.hits")),
    };
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .env_remove(FAULT_VAR)
        .env_remove(HITS_VAR);
    if let Some(f) = fault {
        cmd.env(FAULT_VAR, f);
    }
    if let Some(p) = &path {
        cmd.env(HITS_VAR, p);
    }
    let out = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !cfg!(feature = "on") {
        prop_assert!(
            out.status.success() && stdout.contains("value=1"),
            "{stdout}{stderr}"
        );
        return Ok(());
    }
    let utf8 = fault.as_ref().map(|f| f.to_str());
    let bad_name = utf8
        .flatten()
        .is_some_and(|f| !planted_faults::is_fault_name(f));
    let not_writable = matches!(hits, Hits::Directory | Hits::InMissingDir);
    let names: Option<String> = if utf8 == Some(None) {
        Some(format!(
            "{FAULT_VAR} is not UTF-8: {:?}",
            fault.as_ref().unwrap()
        ))
    } else if bad_name {
        Some(format!("{FAULT_VAR}={:?}", utf8.flatten().unwrap()))
    } else if fault.is_some() && path.is_none() {
        Some(format!(
            "{FAULT_VAR}={:?} is set, but {HITS_VAR} is unset",
            utf8.flatten().unwrap()
        ))
    } else if not_writable {
        Some(format!("{HITS_VAR}={}", path.as_ref().unwrap().display()))
    } else {
        None
    };
    match names {
        Some(names) => prop_assert!(
            !out.status.success() && stderr.contains("planted-faults: ") && stderr.contains(&names),
            "want a stop naming {names}\nstdout: {stdout}\nstderr: {stderr}"
        ),
        None => {
            let armed = utf8.flatten() == Some(SITE);
            let want = if armed { "value=2" } else { "value=1" };
            prop_assert!(
                out.status.success() && stdout.contains(want),
                "{stdout}{stderr}"
            );
            if let (true, Some(p)) = (armed, &path) {
                let lines = std::fs::read_to_string(p).unwrap();
                prop_assert_eq!(lines.lines().count(), 1, "{:?}", lines);
            }
        }
    }
    Ok(())
}

/// Each error class and the armed run, before the drawn cases.
fn examples() -> Vec<(Option<OsString>, Hits)> {
    vec![
        (os("NOT_A_FAULT"), Hits::Writable),
        (Some(OsString::from_vec(vec![0xff])), Hits::Writable),
        (os(SITE), Hits::Unset),
        (os(SITE), Hits::Directory),
        (os(SITE), Hits::Writable),
        (os("planted-faults::other"), Hits::Writable),
        (None, Hits::Unset),
    ]
}

#[test]
fn fault_reads_the_env_and_stops_loud_on_each_error_class() {
    for (fault, hits) in examples() {
        if let Err(e) = run(&fault, &hits) {
            panic!("example ({fault:?}, {hits:?}): {e}");
        }
    }
    proptest::test_runner::TestRunner::new(ProptestConfig::with_cases(48))
        .run(&env_case(), |(fault, hits)| run(&fault, &hits))
        .unwrap();
}
