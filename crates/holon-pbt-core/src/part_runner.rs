use proptest::test_runner::Config;
use proptest::test_runner::TestRunner;

/// The runner of the drawn part number `part` of a test: with a fixed seed too,
/// every part draws cases of its own.
pub fn part_runner(config: Config, part: usize) -> TestRunner {
    let mut runner = TestRunner::new(config);
    for _ in 0..part {
        runner.new_rng();
    }
    runner
}
