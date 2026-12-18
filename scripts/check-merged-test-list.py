#!/usr/bin/env python3
"""Check that merging a crate's integration-test files into one `main` test binary lost, added or changed no test.

    scripts/check-merged-test-list.py list <crate> <before.json> <after.json>
    scripts/check-merged-test-list.py results <crate> <before.log> <after.log>
    scripts/check-merged-test-list.py --self-check

`list` reads two `cargo nextest list --message-format json` outputs; `results` reads two `cargo nextest run
--status-level all --final-status-level none` logs. Before is the base commit, after the merged head. The map turns
a test `<crate>::<bin> <name>` of a before test binary that the after side lacks into `<crate>::main <bin>::<name>`;
every other binary id of the crate (its lib, its bins, a test binary kept) maps to itself. Exit 0 only if the mapped before set equals the after set (`list`:
test ids; `results`: test ids with their final status). Every id on one side only is printed. Exit 1 on a mismatch,
on a crate with no test, and on a before test binary with no `<bin>::` test in `main` afterwards.
"""
import json
import re
import sys

# nextest right-aligns its status label in 12 columns: `        PASS [   0.004s] (2/5) crate::bin some::test`.
STATUS = re.compile(r"^ {0,11}([A-Z][A-Z0-9 +/-]*?) \[[^]]*\] (?:\[[0-9]+/[0-9]+\] )?(?:\([^)]*\) )?(\S+) (\S+)$")
# Labels that are not a test's final status.
NOT_FINAL = {"START", "SLOW", "TRMNTG", "TERMINATING", "RETRY"}


def in_crate(crate, binary_id):
    return binary_id == crate or binary_id.startswith(crate + "::")


def list_ids(crate, text):
    """{(binary id, test name): kind of the binary} of the crate's tests in a nextest JSON list."""
    suites = json.loads(text)["rust-suites"]
    return {(bid, name): s["kind"] for bid, s in suites.items() if in_crate(crate, bid) for name in s["testcases"]}


def run_statuses(crate, text):
    """{(binary id, test name): final status label} of the crate's tests in a nextest run log."""
    out = {}
    for line in text.splitlines():
        m = STATUS.match(line)
        if m and m.group(1) not in NOT_FINAL and in_crate(crate, m.group(2)):
            out[(m.group(2), m.group(3))] = m.group(1)
    return out


def mapped(crate, before, test_bins):
    """The before ids under the merge map; `test_bins` are the before binary ids of kind test."""
    out = {}
    for (bid, name), value in before.items():
        key = (f"{crate}::main", f"{bid.removeprefix(crate + '::')}::{name}") if bid in test_bins else (bid, name)
        out[key] = value
    return out


def compare(crate, before, after, test_bins):
    """The problem lines; empty when the merge kept every test."""
    if not before or not after:
        return [f"no test of crate {crate} in the {'before' if not before else 'after'} input"]
    test_bins = test_bins - {b for b, _ in after}
    problems = []
    for bid in sorted(test_bins):
        prefix = bid.removeprefix(crate + "::") + "::"
        if not any(b == f"{crate}::main" and n.startswith(prefix) for b, n in after):
            problems.append(f"binary {bid} has no module {prefix[:-2]} in {crate}::main")
    want = mapped(crate, before, test_bins)
    mine = set(want.items()) - set(after.items())
    theirs = set(after.items()) - set(want.items())
    problems += [f"only before: {b} {n} {v}" for (b, n), v in sorted(mine)]
    problems += [f"only after:  {b} {n} {v}" for (b, n), v in sorted(theirs)]
    return problems


def check_lists(crate, before_text, after_text):
    before = list_ids(crate, before_text)
    test_bins = {bid for (bid, _), kind in before.items() if kind == "test"}
    # The kind is the binary's, not a result: compare ids only.
    return compare(crate, dict.fromkeys(before, ""), dict.fromkeys(list_ids(crate, after_text), ""), test_bins)


def check_results(crate, before_text, after_text):
    before = run_statuses(crate, before_text)
    # A run log does not carry the binary kind: every `<crate>::<name>` id is a test binary, the lib is `<crate>`.
    test_bins = {bid for bid, _ in before if bid.startswith(crate + "::") and not bid.startswith(crate + "::bin/")}
    return compare(crate, before, run_statuses(crate, after_text), test_bins)


def suite(kind, *names):
    return {"kind": kind, "testcases": {n: {"ignored": False} for n in names}}


def self_check():
    """Each planted fault makes the check fail; the faithful merge passes."""
    base = json.dumps({"rust-suites": {
        "c": suite("lib", "unit"), "c::a": suite("test", "x", "y"), "c::b": suite("test", "x"),
        "other::a": suite("test", "z")}})
    head = {"c": suite("lib", "unit"), "c::main": suite("test", "a::x", "a::y", "b::x")}
    dump = lambda suites: json.dumps({"rust-suites": suites})  # noqa: E731
    cases = {
        "faithful merge": (base, dump(head), False),
        "same list": (base, base, False),
        "mod line deleted": (base, dump({**head, "c::main": suite("test", "a::x", "a::y")}), True),
        "test renamed": (base, dump({**head, "c::main": suite("test", "a::x", "a::w", "b::x")}), True),
        "test added": (base, dump({**head, "c::main": suite("test", "a::x", "a::y", "b::x", "b::v")}), True),
        "lib test lost": (base, dump({**head, "c": suite("lib")}), True),
        "crate absent": (base, dump({"other::a": suite("test", "z")}), True),
    }
    log = lambda *lines: "\n".join(lines)  # noqa: E731
    run_base = log("        PASS [   0.004s] (1/3) c::a x", "        SKIP [         ] (2/3) c::a y",
                   "        PASS [   0.004s] (3/3) c unit", "     Summary [   0.1s] 3 tests run")
    run_head = log("        PASS [   0.004s] (1/3) c::main a::x", "        SKIP [         ] (2/3) c::main a::y",
                   "        PASS [   0.004s] (3/3) c unit")
    run_cases = {
        "faithful run": (run_base, run_head, False),
        "result changed": (run_base, run_head.replace("SKIP", "FAIL"), True),
        "captured output line ignored": (run_base, run_head + "\n            FAIL [ 0.1s] c::main a::q", False),
    }
    bad = [name for name, (b, a, red) in cases.items() if bool(check_lists("c", b, a)) != red]
    bad += [name for name, (b, a, red) in run_cases.items() if bool(check_results("c", b, a)) != red]
    try:
        check_lists("c", "not json", base)
        bad.append("unparseable list")
    except json.JSONDecodeError:
        pass
    for name in bad:
        print(f"self-check FAIL: {name}", file=sys.stderr)
    print("self-check", "FAIL" if bad else "PASS")
    return 1 if bad else 0


def main(argv):
    if argv == ["--self-check"]:
        return self_check()
    if len(argv) != 4 or argv[0] not in ("list", "results"):
        print(__doc__, file=sys.stderr)
        return 2
    mode, crate, before_path, after_path = argv
    with open(before_path) as b, open(after_path) as a:
        problems = (check_lists if mode == "list" else check_results)(crate, b.read(), a.read())
    for p in problems:
        print(p)
    print(f"{mode} {crate}: {'FAIL' if problems else 'PASS'}")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
