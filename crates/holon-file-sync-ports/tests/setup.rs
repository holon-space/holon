//! The setup that the tests of the ports share.

use std::path::Path;

use proptest::prelude::Strategy;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseResult;
use proptest::test_runner::TestRunner;

pub fn copy_dir(from: &Path, to: &Path) {
    for entry in std::fs::read_dir(from).unwrap() {
        let path = entry.unwrap().path();
        let target = to.join(path.file_name().unwrap());
        if path.is_dir() {
            std::fs::create_dir_all(&target).unwrap();
            copy_dir(&path, &target);
        } else {
            std::fs::copy(&path, &target).unwrap();
        }
    }
}

/// For tests whose cases wait for the disk.
pub const THREADS: u32 = 4;

/// Runs the cases of `config` on [`THREADS`] threads, for a property whose
/// cases wait for the disk. Gives the first failure of each thread that has
/// one.
pub fn run_side_by_side<S: Strategy>(
    config: Config,
    draw: impl Fn() -> S + Sync,
    test: impl Fn(S::Value) -> TestCaseResult + Sync,
) -> Result<(), String> {
    let config = Config {
        cases: config.cases.div_ceil(THREADS),
        ..config
    };
    let red: Vec<String> = std::thread::scope(|s| {
        let part = || {
            TestRunner::new(config.clone())
                .run(&draw(), &test)
                .map_err(|e| e.to_string())
        };
        let threads: Vec<_> = (0..THREADS).map(|_| s.spawn(part)).collect();
        threads
            .into_iter()
            .filter_map(|t| {
                t.join()
                    .expect("the runner catches a panic of a case")
                    .err()
            })
            .collect()
    });
    if red.is_empty() {
        Ok(())
    } else {
        Err(red.join("\n"))
    }
}
