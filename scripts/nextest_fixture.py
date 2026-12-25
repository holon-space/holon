"""A one-crate workspace whose tests t00..t07 act out a plan, for property checks over a real nextest run.

The env var PLAN gives each test's outcome: `P` passes, `K` panics with the wording of a known-red row of
docs/Testing/KeystoneKnownReds.md, `U` panics with a wording no row lists, `X` kills nextest, `S` interrupts it.
`C` and `D` print the lines of the env var CAPTURE first, then fail like `K` (`C`) or pass (`D`).
"""
import importlib.util
import os
import re
import subprocess
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
N = 8
TESTS = [f"t{i:02}" for i in range(N)]
UNLISTED = "planted red outside the known-reds list"
STATUS = re.compile(r"^( *)([A-Z][A-Z0-9 +/-]*?) +\[[^]]*\] (?:\([^)]*\) )?\S+ (t\d\d)$")
# nextest indents the output a test captured by this many columns.
CAPTURE_INDENT = 4


def load_runner():
    spec = importlib.util.spec_from_file_location("lane_nextest", REPO / "scripts" / "lane-nextest.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


RUNNER = load_runner()
GHOST = "[ 0.001s] (1/1) other::bin ghost"
# Lines a test can print that imitate nextest's own, one per pattern of scripts/lane-nextest.py, built from its data:
# (label, line, whether the runner reads the line as a passing status line).
POOL = ([(word, f"{word} due to test failure", False) for word, _ in [RUNNER.SUMMARY_WORD, *RUNNER.CANCEL_WORDS]]
        + [("FAIL", f"FAIL {GHOST}", False)]
        + [(label, f"{label} {GHOST}", True) for label in [*RUNNER.PASSING_LABELS, RUNNER.RETRY_PREFIX + "PASS"]])


def forges(label, indent):
    """True when a captured line that starts with `label` after `indent` spaces reads as nextest's own line."""
    return indent + CAPTURE_INDENT + len(label) == 12


def drawable(pool_index, indent, red_prints):
    """A red or end-of-run line never where it forges nextest's own; a passing line there only when no red test prints
    it: inside a red test's output the classifier takes it as nextest's own and loses that test's panic."""
    label, _, passing = POOL[pool_index]
    return not forges(label, indent) or (passing and not red_prints)


def captured_line(pool_index, indent):
    return " " * indent + POOL[pool_index][1]


def known_red_wording():
    rows = subprocess.run([sys.executable, str(REPO / "scripts/check-known-red-evidence.py"), "--rows",
                           str(REPO / "docs/Testing/KeystoneKnownReds.md")], capture_output=True, text=True,
                          check=True).stdout
    for row in rows.splitlines():
        key, pattern, site, *_ = row.split("\x1f")
        if not site and re.fullmatch(r"[A-Za-z0-9 _'-]+", pattern) and not pattern.startswith("not classifier"):
            return pattern
    raise AssertionError("no unpinned known-red row with a literal pattern to plant")


def fixture(root, wording):
    (root / "tests").mkdir()
    (root / "Cargo.toml").write_text('[package]\nname = "fixture"\nversion = "0.0.0"\nedition = "2021"\n\n'
                                     '[workspace]\n')
    (root / "src").mkdir()
    (root / "src/lib.rs").write_text("")
    tests = "".join(f"#[test]\nfn {t}() {{\n    act({i});\n}}\n\n" for i, t in enumerate(TESTS))
    (root / "tests/main.rs").write_text(f"""fn act(i: usize) {{
    let plan = std::env::var("PLAN").unwrap();
    if plan[..i].contains('U') {{
        let secs = std::env::var("SLEEP_AFTER_U").map_or(0, |s| s.parse().unwrap());
        std::thread::sleep(std::time::Duration::from_secs(secs));
    }}
    let capture = || std::env::var("CAPTURE").unwrap().lines().for_each(|l| println!("{{l}}"));
    match &plan[i..=i] {{
        "P" => {{}}
        "K" => panic!("{wording}"),
        "C" => {{
            capture();
            panic!("{wording}")
        }}
        "D" => capture(),
        "U" => panic!("{UNLISTED}"),
        "X" => {{
            let nextest = std::os::unix::process::parent_id().to_string();
            std::process::Command::new("kill").args(["-9", &nextest]).status().unwrap();
            std::thread::sleep(std::time::Duration::from_secs(5));
        }}
        "S" => {{
            extern "C" {{ fn signal(sig: i32, handler: usize) -> usize; }}
            unsafe {{ signal(2, 1); }}
            let nextest = std::os::unix::process::parent_id().to_string();
            std::process::Command::new("kill").args(["-INT", &nextest]).status().unwrap();
            std::thread::sleep(std::time::Duration::from_secs(1));
        }}
        o => unreachable!("{{o}}"),
    }}
}}

{tests}""")


def ran_tests(output):
    """(test, status) per nextest status line of `output`, in order, up to its closing summary.

    A line counts only at nextest's own column, so a test's captured output (indented by CAPTURE_INDENT) cannot
    end the run early or add a test.
    """
    lines = output.splitlines()
    # nextest repeats the red status lines in its closing summary.
    end = next((i for i, l in enumerate(lines) if re.match(r" {5}Summary ", l)), len(lines))
    found = (m.groups() for m in map(STATUS.match, lines[:end]) if m)
    # A loaded host delays a test's output pipe close: nextest then labels a pass `LEAK` and a fail `FAIL + LEAK`.
    return [(t, "PASS" if s == "LEAK" else s.removesuffix(" + LEAK"))
            for indent, s, t in found if len(indent) + len(s) == 12]


# A `cargo` that stands in for nextest: prints $FAKE_DIR/before, blocks until the test writes one byte into the
# fifo $FAKE_DIR/release, then prints $FAKE_DIR/after. A planted fault puts its own code at `first` and `block`.
READ_ONE_BYTE = 'open(os.path.join(d, "release"), "rb", buffering=0).read(1)'
FAKE_CARGO = """#!/usr/bin/env python3
import os, sys, time
d = os.environ["FAKE_DIR"]
{first}
out = sys.stdout.buffer
out.write(open(os.path.join(d, "before"), "rb").read())
out.flush()
{block}
out.write(open(os.path.join(d, "after"), "rb").read())
out.flush()
"""


def fake_cargo(d, before, after, first="", block=READ_ONE_BYTE):
    """A dir to put first on PATH whose `cargo` prints `before`, blocks on the fifo `d/release`, then prints `after`."""
    (d / "bin").mkdir(parents=True)
    (d / "before").write_bytes(before)
    (d / "after").write_bytes(after)
    os.mkfifo(d / "release")
    cargo = d / "bin" / "cargo"
    cargo.write_text(FAKE_CARGO.format(first=first, block=block))
    cargo.chmod(0o755)
    return d / "bin"
