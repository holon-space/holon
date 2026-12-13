#!/usr/bin/env python3
"""Properties of the hang-watchdog proof of scripts/windowed-gate.py, on its pure functions (no cargo call):
- W1: over drawn inventories of lib, bin, `main` and `harness = false` binaries and drawn arm records (dropped,
  changed, `<unknown test>`, extra), the gate names exactly the tests with no record of their exact binary id and name;
- W2: over drawn nextest.toml texts (key order, inline or own table, `s`, `m`, `min`, `1m 30s`, grace-period, the order
  of the overrides) and drawn nextest matches, the gate names exactly the tests whose budget + MARGIN exceeds the cap
  computed from the drawn numbers (first matching override, else the profile's);
- fail closed: a cap spelling or record line it cannot read raises ConfigError, never passes;
- TIMEOUT net: over drawn nextest status lines, it names exactly the holon-gpui tests that ended by TIMEOUT.
Each rule has a planted fault; the run fails unless every fault makes its property fail.

Run: `python3 scripts/test-windowed-gate-proof.py` (CASES=<n>, SEED=<s>). The fixed examples run first.
"""
import importlib.util
import os
import random
import tomllib
from pathlib import Path

GATE = Path(__file__).resolve().parent / "windowed-gate.py"


def load_gate():
    spec = importlib.util.spec_from_file_location("windowed_gate", GATE)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


G = load_gate()
BINARIES = ["holon-gpui", "holon-gpui::bin/holon-gpui", "holon-gpui::main", "holon-gpui::executor_bridge_test",
            "holon-gpui::reactive_vm_test"]


# ---- W1


def records_text(records):
    return "".join(f"{b}\t{n}\t{budget}\n" for (b, n), budget in records)


def check_w1(tests, records):
    want = sorted(t for t in tests if not any(key == t for key, _ in records))
    got = G.unarmed(tests, G.read_records(records_text(records)))
    assert got == want, (tests, records, got, want)


def draw_w1(rng):
    tests = sorted({(rng.choice(BINARIES), f"m{rng.randint(0, 3)}::t{rng.randint(0, 5)}")
                    for _ in range(rng.randint(1, 12))})
    records = []
    for b, n in tests:
        r = rng.random()
        if r < 0.6:
            records.append(((b, n), 105))
        elif r < 0.7:
            records.append(((rng.choice(BINARIES), n), 105))
        elif r < 0.8:
            records.append(((b, "<unknown test>"), 105))
        elif r < 0.9:
            records.append(((b, n + "x"), 105))
    records += [((rng.choice(BINARIES), f"extra{i}"), 5) for i in range(rng.randint(0, 2))]
    rng.shuffle(records)
    return tests, records


W1_FIXED = {
    "lib and bin tests without a record, only main armed": (
        [("holon-gpui", "render::tests::a"), ("holon-gpui::bin/holon-gpui", "tests::b"),
         ("holon-gpui::main", "action_bar_windowed::c")],
        [(("holon-gpui::main", "action_bar_windowed::c"), 105)]),
    "a harness = false arm that a cfg compiles out": (
        [("holon-gpui::executor_bridge_test", "executor_bridge_test"), ("holon-gpui::main", "a::b")],
        [(("holon-gpui::main", "a::b"), 105)]),
    "a test that recorded <unknown test>": (
        [("holon-gpui::main", "a::b")], [(("holon-gpui::main", "<unknown test>"), 105)]),
    "every test armed": (
        [("holon-gpui", "x::y"), ("holon-gpui::main", "a::b")],
        [(("holon-gpui::main", "a::b"), 105), (("holon-gpui", "x::y"), 105), (("holon-gpui::main", "a::b"), 105)]),
}


# ---- W2

DEFAULT_TOML = '[profile.default]\nslow-timeout = { period = "30s", terminate-after = 4 }\n'


def period_spellings(secs):
    yield f"{secs}s"
    if secs % 60 == 0:
        yield f"{secs // 60}m"
        yield f"{secs // 60}min"
    if secs > 60 and secs % 60:
        yield f"{secs // 60}m {secs % 60}s"
        yield f"{secs // 60}min{secs % 60}s"
    yield f"{secs * 1000}ms"


def slow_spellings(period, after):
    """(how the override's slow-timeout is written, given the override's own lines before it)."""
    for p in period_spellings(period):
        yield lambda filt, p=p: f'filter = "{filt}"\nslow-timeout = {{ period = "{p}", terminate-after = {after} }}\n'
        yield lambda filt, p=p: f'filter = "{filt}"\nslow-timeout = {{ terminate-after = {after}, period = "{p}" }}\n'
        yield lambda filt, p=p: (f'filter = "{filt}"\nslow-timeout = {{ period = "{p}", terminate-after = {after}, '
                                 f'grace-period = "5s" }}\n')
        yield lambda filt, p=p: f'filter = "{filt}"\nslow-timeout={{period="{p}",terminate-after={after}}}\n'
        yield lambda filt, p=p: (f'filter = "{filt}"\n[profile.default.overrides.slow-timeout]\n'
                                 f'terminate-after = {after}\nperiod = "{p}"\n')


def toml_text(default, overrides):
    """`overrides`: [(filter, period, after, spelling index or None for an override with no slow-timeout)]."""
    out = f'[profile.default]\nslow-timeout = {{ period = "{default[0]}s", terminate-after = {default[1]} }}\n'
    for filt, period, after, k in overrides:
        out += "\n[[profile.default.overrides]]\n"
        if k is None:
            out += f'filter = "{filt}"\nsuccess-output = "final"\n'
        else:
            spellings = list(slow_spellings(period, after))
            out += spellings[k % len(spellings)](filt)
    return out


def check_w2(default, overrides, matches, budgets):
    """`matches[i]`: the tests nextest matches to override i; `budgets`: {test: recorded budget}."""
    tests = sorted(budgets)
    default_cap, rules = G.cap_rules(tomllib.loads(toml_text(default, overrides)))
    capped = [(period * after, m) for (_, period, after, k), m in zip(overrides, matches) if k is not None]
    want_caps = {t: next((cap for cap, m in capped if t in m), default[0] * default[1]) for t in tests}
    want = sorted((t, b, want_caps[t]) for t, b in budgets.items() if b + 10 > want_caps[t])
    got = G.over_cap(budgets, G.caps_of(tests, default_cap, rules, [m for (*_, k), m in zip(overrides, matches)
                                                                    if k is not None]))
    assert [(t, b, float(c)) for t, b, c in want] == got, (default, overrides, matches, budgets, got, want)


def draw_w2(rng):
    tests = sorted({(rng.choice(BINARIES), f"m{rng.randint(0, 3)}::t{rng.randint(0, 3)}")
                    for _ in range(rng.randint(1, 8))})
    default = (rng.choice([30, 60]), rng.randint(1, 6))
    overrides, matches = [], []
    for i in range(rng.randint(0, 4)):
        period = rng.choice([30, 60, 90, 45])
        overrides.append((f"test(/^m{i}::/)", period, rng.randint(1, 10),
                          None if rng.random() < 0.2 else rng.randrange(1000)))
        matches.append({t for t in tests if rng.random() < 0.4})
    budgets = {}
    for t in tests:
        cap = next((p * a for (_, p, a, k), m in zip(overrides, matches) if k is not None and t in m),
                   default[0] * default[1])
        budgets[t] = max(1, rng.choice([cap - 10, cap - 11, cap - 9, cap, rng.randint(1, 600)]))
    return default, overrides, matches, budgets


ACTION = ("holon-gpui::main", "action_bar_windowed::taps")
# Every cap spelling, on filters with and without the text `holon-gpui`: a cap of 90 s or 60 s under the 105 s
# default budget must fail W2.
CAP_FILTERS = ["binary_id(holon-gpui::main) & test(/^action_bar_windowed::/)", "test(/^action_bar_windowed::/)",
              "binary(main) & test(/^action_bar_windowed::/)", "package(holon-gpui)"]


def cap_spelling_cases():
    for period, after in ((30, 3), (60, 1)):
        for k in range(len(list(slow_spellings(period, after)))):
            for filt in CAP_FILTERS:
                yield (f"cap {period * after} s spelling {k} on {filt}",
                       ((30, 4), [(filt, period, after, k)], [{ACTION}], {ACTION: 105}))


FAIL_CLOSED = {
    "unknown key on-timeout": DEFAULT_TOML + '[[profile.default.overrides]]\nfilter = "all()"\n'
                                             'slow-timeout = { period = "60s", terminate-after = 2, on-timeout = "pass" }\n',
    "no terminate-after": DEFAULT_TOML + '[[profile.default.overrides]]\nfilter = "all()"\nslow-timeout = "60s"\n',
    "terminate-after 0": DEFAULT_TOML + '[[profile.default.overrides]]\nfilter = "all()"\n'
                                        'slow-timeout = { period = "60s", terminate-after = 0 }\n',
    "a period it cannot read": DEFAULT_TOML + '[[profile.default.overrides]]\nfilter = "all()"\n'
                                              'slow-timeout = { period = "1 fortnight", terminate-after = 2 }\n',
    "a period with a trailing word": DEFAULT_TOML + '[[profile.default.overrides]]\nfilter = "all()"\n'
                                                    'slow-timeout = { period = "60s later", terminate-after = 2 }\n',
    "a platform key": DEFAULT_TOML + '[[profile.default.overrides]]\nplatform = "cfg(unix)"\nfilter = "all()"\n'
                                     'slow-timeout = { period = "60s", terminate-after = 2 }\n',
    "no filter": DEFAULT_TOML + '[[profile.default.overrides]]\nslow-timeout = { period = "60s", terminate-after = 2 }\n',
    "no default slow-timeout": '[profile.default]\nretries = 0\n',
}
BAD_RECORDS = ["holon-gpui::main\ta::b\n", "holon-gpui::main\ta::b\tfive\n",
               "holon-gpui::main\ta::b\t105\nholon-gpui::main\ta::b\t5\n"]


def check_fail_closed():
    for name, text in FAIL_CLOSED.items():
        try:
            G.cap_rules(tomllib.loads(text))
        except G.ConfigError:
            continue
        raise AssertionError(f"fail closed: {name} passed")
    for text in BAD_RECORDS:
        try:
            G.read_records(text)
        except G.ConfigError:
            continue
        raise AssertionError(f"fail closed: the record file {text!r} passed")


# ---- TIMEOUT net

STATUSES = ["PASS", "FAIL", "SIGABRT", "TIMEOUT", "SIGSEGV", "SLOW"]


def status_line(rng, status, binary, name):
    secs = f"[{rng.uniform(0, 999):>8.3f}s]"
    counter = rng.choice(["", f"({rng.randint(1, 9):>2}/11) ", f"({rng.randint(1, 999):>4}/1272) "])
    return f"{' ' * rng.randint(0, 10)}{status} {secs} {counter}{binary} {name}"


def check_timeouts(lines, want):
    got = G.timeouts("\n".join(lines) + "\n")
    assert got == sorted(want), (lines, got, want)


def draw_timeouts(rng):
    lines, want = [], set()
    for _ in range(rng.randint(0, 10)):
        status = rng.choice(STATUSES)
        binary = rng.choice([*BINARIES, "holon-blit", "holon-integration-tests::integration"])
        name = f"m{rng.randint(0, 3)}::t{rng.randint(0, 3)}"
        lines.append(status_line(rng, status, binary, name))
        if status == "TIMEOUT" and binary.startswith("holon-gpui"):
            want.add((binary, name))
        if rng.random() < 0.2:
            lines.append(f"HANG WATCHDOG: {name} exceeded 105 s TIMEOUT [ 1.0s] {binary} {name}")
    return lines, want


TIMEOUT_FIXED = {
    "a TIMEOUT line twice beside a PASS": (
        ["       TIMEOUT [ 120.012s] ( 5/11) holon-gpui::main watchdog_probe::sleep_in_a_loop",
         "          PASS [  10.107s] ( 9/11) holon-gpui::main watchdog_probe::sum_of_waits_each_below_the_budget",
         "       TIMEOUT [ 120.012s] ( 5/11) holon-gpui::main watchdog_probe::sleep_in_a_loop"],
        {("holon-gpui::main", "watchdog_probe::sleep_in_a_loop")}),
    "a TIMEOUT of another crate": (["        TIMEOUT [ 120.000s] holon-blit a::b"], set()),
}


# ---- run

def run(cases, seed):
    for tests, records in W1_FIXED.values():
        check_w1(tests, records)
    for _, args in cap_spelling_cases():
        check_w2(*args)
    check_fail_closed()
    for lines, want in TIMEOUT_FIXED.values():
        check_timeouts(lines, want)
    rng = random.Random(seed)
    for _ in range(cases):
        check_w1(*draw_w1(rng))
        check_w2(*draw_w2(rng))
        check_timeouts(*draw_timeouts(rng))


PLANTED = {
    "W1 keys a record by test name only": ("unarmed", lambda tests, records: sorted(
        t for t in tests if t[1] not in {n for _, n in records})),
    "W2 drops the margin below the cap": ("over_cap", lambda records, caps: sorted(
        (t, b, caps[t]) for t, b in records.items() if t in caps and b > caps[t])),
    "W2 takes the last matching override": ("caps_of", lambda tests, d, rules, matches: {
        t: next((cap for (_, _, cap), m in reversed(list(zip(rules, matches))) if t in m), d) for t in tests}),
    "W2 skips a cap it cannot read": ("cap_seconds", lambda slow, where: (
        G.period_seconds(slow["period"]) * slow["terminate-after"] if isinstance(slow, dict)
        and set(slow) <= {"period", "terminate-after"} else 1e9)),
    "TIMEOUT net reads only lines with a counter": ("timeouts", lambda text: sorted(
        {(l.split()[-2], l.split()[-1]) for l in text.splitlines()
         if l.split()[:1] == ["TIMEOUT"] and "/" in l and l.split()[-2].startswith("holon-gpui")})),
}


def main():
    cases, seed = int(os.environ.get("CASES", "300")), int(os.environ.get("SEED", "0"))
    run(cases, seed)
    print(f"[windowed-gate proof] W1, W2, fail closed, TIMEOUT net: {len(W1_FIXED)} + {len(list(cap_spelling_cases()))} + "
          f"{len(FAIL_CLOSED) + len(BAD_RECORDS)} + {len(TIMEOUT_FIXED)} fixed and {cases} drawn cases each: PASS")
    for fault, (name, planted) in PLANTED.items():
        real = getattr(G, name)
        setattr(G, name, planted)
        try:
            run(cases, seed)
        except AssertionError:
            print(f"[windowed-gate proof] planted fault caught: {fault}")
            continue
        finally:
            setattr(G, name, real)
        raise AssertionError(f"planted fault not caught: {fault}")
    print(f"[windowed-gate proof] {len(PLANTED)} of {len(PLANTED)} planted faults caught: PASS")


if __name__ == "__main__":
    main()
