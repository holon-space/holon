#!/usr/bin/env python3
"""Fail when a holon-gpui test can hang into its nextest cap with no named report.

A test that outlives the cap dies by a bare TIMEOUT. The hang watchdog
(frontends/gpui/tests/support/watchdog.rs) bounds every test of a process by the
clock: past its budget it aborts with a `HANG WATCHDOG:` line that names the
test. This check holds the two facts that guarantee rests on:

Rule W1: every holon-gpui test target arms the watchdog. A libtest target
declares `mod watchdog;` from support/watchdog.rs and a `#[ctor::ctor]` fn whose
whole body is `watchdog::arm();`. A `harness = false` target declares the module
and calls `watchdog::arm();` as the first statement of its `main`. A target the
check cannot classify fails.

Rule W2: every row of the watchdog's BUDGETS table is below the cap nextest gives
its binary and test prefix (`period x terminate-after` of `[profile.default]` or
of the override whose filter names them), every holon-gpui override has its row,
the table ends with a ("*", "*", ..) row, and no row is shadowed by an earlier
one. A row or a filter the check cannot read fails.

Rule D: each HangDeadline const of the `hang_deadline` core of
pbt_harness/settle.rs is `HangDeadline::new(Duration::from_secs(N))` with N below
the ("*", "*") budget, so a single wait fails with its own report before the
watchdog fires. The compiler holds the rest: the core's private `new` and field
refuse every other construction.

  check-windowed-deadlines.py [NEXTEST.toml]   default: .config/nextest.toml
  check-windowed-deadlines.py --self-check     prove the check fails every unarmed target and every budget at or over its cap
"""

import pathlib
import re
import sys

REPO = pathlib.Path(__file__).resolve().parent.parent
NEXTEST = REPO / ".config/nextest.toml"
PKG = "frontends/gpui"
CARGO = f"{PKG}/Cargo.toml"
TESTS = f"{PKG}/tests"
WATCHDOG = f"{TESTS}/support/watchdog.rs"
SETTLE = f"{TESTS}/pbt_harness/settle.rs"

SECTION = re.compile(r"^\[\[?([\w.-]+)\]\]?\s*$")
FILTER = re.compile(r'^filter\s*=\s*"(.*)"\s*(#.*)?$')
SLOW = re.compile(
    r'^slow-timeout\s*=\s*\{\s*period\s*=\s*"(\d+)s"\s*,\s*terminate-after\s*=\s*(\d+)\s*\}\s*(#.*)?$'
)
GPUI_FILTER = re.compile(r"^binary_id\((holon-gpui::\w+)\)(?: & test\(/\^(\w+::)/\))?$")
KEY = re.compile(r'^(\w[\w-]*)\s*=\s*(?:"([^"]*)"|(true|false))\s*(#.*)?$')
COMMENT = re.compile(r"//[^\n]*|/\*[\s\S]*?\*/")
MOD_DECL = re.compile(r'#\[path\s*=\s*"support/watchdog\.rs"\]\s*mod\s+watchdog\s*;')
CTOR_ARM = re.compile(r"#\[ctor::ctor\]\s*fn\s+\w+\s*\(\s*\)\s*\{\s*watchdog::arm\(\);\s*\}")
MAIN_ARM = re.compile(r"\bfn\s+main\s*\(\s*\)\s*\{\s*watchdog::arm\(\);")
TABLE = re.compile(r"pub const BUDGETS: &\[\(&str, &str, u64\)\] = &\[\n(.*?)\n\];", re.S)
ROW = re.compile(r'^\s*\("([^"]+)", "([^"]+)", (\d+)\),$')
CORE = re.compile(r"\bmod hang_deadline\s*\{(.*?)\n\}", re.S)
CONSTRUCTION = re.compile(r"HangDeadline::new\(")
CONST_VALUE = re.compile(r"HangDeadline::new\(Duration::from_secs\((\d+)\)\)")


def caps(text):
    """(default cap, {(binary id, prefix or "*"): cap}) in seconds, from the default profile."""
    default = None
    gpui = {}
    section = None
    filt = None
    for line in text.splitlines():
        line = line.strip()
        m = SECTION.match(line)
        if m:
            section, filt = m.group(1), None
            continue
        m = FILTER.match(line)
        if m:
            filt = m.group(1)
            continue
        m = SLOW.match(line)
        if not m:
            continue
        cap = int(m.group(1)) * int(m.group(2))
        if section == "profile.default":
            default = cap
        elif section == "profile.default.overrides":
            assert filt is not None, f"a slow-timeout override with no filter before it: {line}"
            g = GPUI_FILTER.match(filt)
            if g:
                gpui.setdefault((g.group(1), g.group(2) or "*"), cap)
            else:
                assert "holon-gpui" not in filt, f"an override caps holon-gpui by a filter this check cannot read: {filt}"
    assert default is not None, "no slow-timeout in [profile.default]"
    return default, gpui


def targets(cargo, files):
    """(name, path, harness) of every test target of the package, or a str: why a target cannot be classified."""
    rows = []
    section = None
    autotests = True
    for line in cargo.splitlines():
        line = line.strip()
        m = SECTION.match(line)
        if m:
            section = m.group(1)
            if section == "test":
                rows.append({})
            continue
        m = KEY.match(line)
        if not m:
            continue
        value = m.group(2) if m.group(2) is not None else m.group(3) == "true"
        if section == "package" and m.group(1) == "autotests":
            autotests = value
        elif section == "test":
            rows[-1][m.group(1)] = value
    out = []
    for row in rows:
        if "name" not in row:
            out.append("a [[test]] row with no name")
            continue
        path = row.get("path", f"tests/{row['name']}.rs")
        harness = row.get("harness", True)
        if not isinstance(harness, bool) or not isinstance(path, str):
            out.append(f"[[test]] {row['name']}: harness or path this check cannot read")
            continue
        out.append((row["name"], f"{PKG}/{path}", harness))
    if autotests:
        named = {t[1] for t in out if isinstance(t, tuple)}
        for f in sorted(files):
            if re.fullmatch(rf"{TESTS}/[^/]+\.rs", f) and f not in named:
                out.append((pathlib.Path(f).stem, f, True))
    return out


def w1(sources):
    bad = []
    for t in targets(sources[CARGO], sources):
        if isinstance(t, str):
            bad.append(f"{CARGO}: W1 {t}")
            continue
        name, path, harness = t
        if path not in sources:
            bad.append(f"{CARGO}: W1 test target {name}: no file {path}")
            continue
        code = COMMENT.sub("", sources[path])
        if not MOD_DECL.search(code):
            bad.append(f"{path}: W1 test target {name} declares no `mod watchdog;` from support/watchdog.rs")
        arm = CTOR_ARM if harness else MAIN_ARM
        if not arm.search(code):
            how = "a #[ctor::ctor] fn whose body is `watchdog::arm();`" if harness else "`watchdog::arm();` first in `main`"
            bad.append(f"{path}: W1 test target {name} does not arm the watchdog by {how}")
    return bad


def budgets(text):
    """[(binary, prefix, budget s)] of the BUDGETS table, or a str: why it cannot be read."""
    m = TABLE.search(COMMENT.sub("", text))
    if not m:
        return "no BUDGETS table"
    rows = []
    for line in m.group(1).splitlines():
        if not line.strip():
            continue
        r = ROW.match(line)
        if not r:
            return f"a BUDGETS row this check cannot read: {line.strip()}"
        rows.append((r.group(1), r.group(2), int(r.group(3))))
    return rows


def covers(a, b):
    """True when row key `a` matches every test that row key `b` matches."""
    return a[0] in ("*", b[0]) and (a[1] == "*" or (b[1] != "*" and b[1].startswith(a[1])))


def w2(rows, default, gpui):
    bad = []
    if not rows or rows[-1][:2] != ("*", "*"):
        bad.append(f'{WATCHDOG}: W2 BUDGETS does not end with a ("*", "*", ..) row')
    for i, (binary, prefix, secs) in enumerate(rows):
        if binary != "*" and not binary.startswith("holon-gpui::"):
            bad.append(f"{WATCHDOG}: W2 row {binary} {prefix}: not a holon-gpui binary")
            continue
        if any(covers(r[:2], (binary, prefix)) for r in rows[:i]):
            bad.append(f"{WATCHDOG}: W2 row {binary} {prefix}: an earlier row matches every test it matches")
        cap = gpui.get((binary, prefix), gpui.get((binary, "*"), default))
        if secs >= cap:
            bad.append(f"{WATCHDOG}: W2 row {binary} {prefix}: budget {secs} s is not below the nextest cap {cap} s")
    for key in gpui:
        if key not in {r[:2] for r in rows}:
            bad.append(f"{WATCHDOG}: W2 nextest override {key[0]} {key[1]} has no BUDGETS row")
    return bad


def rule_d(settle, rows):
    core = CORE.search(COMMENT.sub("", settle))
    if not core:
        return [f"{SETTLE}: D no `mod hang_deadline` core"]
    limit = [secs for b, p, secs in rows if (b, p) == ("*", "*")]
    if not limit:
        return []
    bad = []
    for m in CONSTRUCTION.finditer(core.group(1)):
        v = CONST_VALUE.match(core.group(1), m.start())
        if not v:
            bad.append(f"{SETTLE}: D a HangDeadline built by a spelling this check cannot evaluate")
        elif int(v.group(1)) >= limit[0]:
            bad.append(f"{SETTLE}: D a HangDeadline of {v.group(1)} s is not below the default watchdog budget {limit[0]} s")
    return bad


def violations(sources, toml):
    default, gpui = caps(toml)
    rows = budgets(sources[WATCHDOG])
    if isinstance(rows, str):
        return [*w1(sources), f"{WATCHDOG}: W2 {rows}"]
    return [*w1(sources), *w2(rows, default, gpui), *rule_d(sources[SETTLE], rows)]


def sources_of(root):
    files = [root / CARGO, *sorted((root / TESTS).glob("*.rs")), root / WATCHDOG, root / SETTLE]
    return {str(p.relative_to(root)): p.read_text() for p in files}


# ---- self-check: generated and fixed cases, each with its expected failure count ----

TABLE_OF = 'pub const BUDGETS: &[(&str, &str, u64)] = &[\n{}\n];\n'
CORE_OF = "mod hang_deadline {{\n    pub const HANG_DEADLINE: HangDeadline = {};\n}}\n"
LIBTEST_OK = '#[path = "support/watchdog.rs"]\nmod watchdog;\n\n#[ctor::ctor]\nfn arm_hang_watchdog() {\n    watchdog::arm();\n}\n'
MAIN_OK = '#[path = "support/watchdog.rs"]\nmod watchdog;\n\nfn main() {\n    watchdog::arm();\n    run();\n}\n'


def toml_of(default, overrides):
    period, after = default
    out = f'[profile.default]\nslow-timeout = {{ period = "{period}s", terminate-after = {after} }}\n'
    for filt, (period, after) in overrides:
        out += f'[[profile.default.overrides]]\nfilter = "{filt}"\nslow-timeout = {{ period = "{period}s", terminate-after = {after} }}  # cap\n'
    return out


def rows_of(rows):
    return TABLE_OF.format("\n".join(f'    ("{b}", "{p}", {s}),' for b, p, s in rows))


def tree(cargo, files, rows=(("*", "*", 105),), settle=CORE_OF.format("HangDeadline::new(Duration::from_secs(60))")):
    return {CARGO: cargo, **files, WATCHDOG: rows_of(rows) if isinstance(rows, tuple) else rows, SETTLE: settle}


CARGO_OF = '[package]\nname = "holon-gpui"\nautotests = false\n\n' + "{}"
DEFAULT_TOML = toml_of((30, 4), [])


def libtest_forms():
    """(name, main.rs text, expected W1 failures) of a libtest target."""
    yield "armed by ctor", LIBTEST_OK, 0
    yield "ctor arm commented out", LIBTEST_OK.replace("    watchdog::arm();", "    // watchdog::arm();"), 1
    yield "ctor attribute missing", LIBTEST_OK.replace("#[ctor::ctor]\n", ""), 1
    yield "ctor does more than arm", LIBTEST_OK.replace("    watchdog::arm();", "    watchdog::arm();\n    other();"), 1
    yield "ctor arm after another statement", LIBTEST_OK.replace("    watchdog::arm();", "    other();\n    watchdog::arm();"), 1
    yield "no mod declaration", LIBTEST_OK.replace('#[path = "support/watchdog.rs"]\nmod watchdog;\n', "mod watchdog { pub fn arm() {} }\n"), 1
    yield "mod from another path", LIBTEST_OK.replace("support/watchdog.rs", "support/other.rs"), 1
    yield "neither mod nor arm", "mod a_windowed;\n", 2
    yield "a harness=false form in a libtest target", MAIN_OK, 1


def main_forms():
    """(name, harness = false target text, expected W1 failures)."""
    yield "armed first in main", MAIN_OK, 0
    yield "arm not first", MAIN_OK.replace("    watchdog::arm();\n    run();", "    run();\n    watchdog::arm();"), 1
    yield "arm after the list protocol", MAIN_OK.replace("    watchdog::arm();\n", "    if listed() {\n        return;\n    }\n    watchdog::arm();\n"), 1
    yield "arm commented out", MAIN_OK.replace("    watchdog::arm();", "    /* watchdog::arm(); */"), 1
    yield "arm in another fn", MAIN_OK.replace("fn main() {\n    watchdog::arm();\n    run();\n}", "fn main() {\n    run();\n}\nfn run() {\n    watchdog::arm();\n}"), 1
    yield "no mod declaration", MAIN_OK.replace('#[path = "support/watchdog.rs"]\nmod watchdog;\n', ""), 1
    yield "a ctor form in a harness=false target", LIBTEST_OK, 1


def w1_cases():
    for name, text, want in libtest_forms():
        cargo = CARGO_OF.format('[[test]]\nname = "main"\npath = "tests/main.rs"\n')
        yield f"W1 libtest: {name}", tree(cargo, {f"{TESTS}/main.rs": text}), DEFAULT_TOML, want
    for name, text, want in main_forms():
        for spelling in ('harness = false', 'harness = false  # own main'):
            cargo = CARGO_OF.format(f'[[test]]\nname = "replay"\n{spelling}\n')
            yield f"W1 harness=false ({spelling}): {name}", tree(cargo, {f"{TESTS}/replay.rs": text}), DEFAULT_TOML, want
    two = CARGO_OF.format('[[test]]\nname = "main"\npath = "tests/main.rs"\n\n[[test]]\nname = "replay"\nharness = false\nrequired-features = ["pbt"]\n')
    for (n1, t1, w1_), (n2, t2, w2_) in ((a, b) for a in libtest_forms() for b in main_forms()):
        yield f"W1 two targets: {n1} + {n2}", tree(two, {f"{TESTS}/main.rs": t1, f"{TESTS}/replay.rs": t2}), DEFAULT_TOML, w1_ + w2_
    yield "W1 a target with no file", tree(CARGO_OF.format('[[test]]\nname = "gone"\nharness = false\n'), {}), DEFAULT_TOML, 1
    yield "W1 a target with no name", tree(CARGO_OF.format("[[test]]\nharness = false\n"), {}), DEFAULT_TOML, 1
    yield "W1 a harness value it cannot read", tree(CARGO_OF.format('[[test]]\nname = "replay"\nharness = "no"\n'), {f"{TESTS}/replay.rs": MAIN_OK}), DEFAULT_TOML, 1
    auto = '[package]\nname = "holon-gpui"\n\n[[test]]\nname = "replay"\nharness = false\n'
    yield "W1 autotests: an unarmed auto target", tree(auto, {f"{TESTS}/replay.rs": MAIN_OK, f"{TESTS}/loose.rs": "#[test]\nfn t() {}\n"}), DEFAULT_TOML, 2
    yield "W1 autotests: an armed auto target", tree(auto, {f"{TESTS}/replay.rs": MAIN_OK, f"{TESTS}/loose.rs": LIBTEST_OK}), DEFAULT_TOML, 0


def w2_cases():
    lib = CARGO_OF.format('[[test]]\nname = "main"\npath = "tests/main.rs"\n')
    files = {f"{TESTS}/main.rs": LIBTEST_OK}
    loop = "binary_id(holon-gpui::main) & test(/^long_loop::/)"
    whole = "binary_id(holon-gpui::replay)"
    for period, after in ((30, 4), (60, 2), (20, 6), (60, 10)):
        cap = period * after
        for name, secs, want in (("below", cap - 1, 0), ("equal", cap, 1), ("over", cap + 1, 1)):
            yield f"W2 default cap {cap}: {name}", tree(lib, files, (("*", "*", secs),), CORE_OF.format("HangDeadline::new(Duration::from_secs(1))")), toml_of((period, after), []), want
            toml = toml_of((30, 4), [(loop, (period, after))])
            rows = (("holon-gpui::main", "long_loop::", secs), ("*", "*", 105))
            yield f"W2 module override cap {cap}: {name}", tree(lib, files, rows), toml, want
            toml = toml_of((30, 4), [(whole, (period, after))])
            rows = (("holon-gpui::replay", "*", secs), ("*", "*", 105))
            yield f"W2 binary override cap {cap}: {name}", tree(lib, files, rows), toml, want
            rows = (("holon-gpui::replay", "probe::", secs), ("holon-gpui::replay", "*", 1), ("*", "*", 105))
            yield f"W2 prefix row under a binary override cap {cap}: {name}", tree(lib, files, rows), toml, want
    toml = toml_of((30, 4), [(loop, (60, 10))])
    yield "W2 an override with no row", tree(lib, files), toml, 1
    yield "W2 an override and its row", tree(lib, files, (("holon-gpui::main", "long_loop::", 570), ("*", "*", 105))), toml, 0
    yield "W2 an override row shadowed by *", tree(lib, files, (("*", "*", 105), ("holon-gpui::main", "long_loop::", 570))), toml, 2
    yield "W2 a row shadowed by its binary row", tree(lib, files, (("holon-gpui::main", "*", 100), ("holon-gpui::main", "probe::", 5), ("*", "*", 105))), DEFAULT_TOML, 1
    yield "W2 no * row", tree(lib, files, (("holon-gpui::main", "probe::", 5),)), DEFAULT_TOML, 1
    yield "W2 a row of another crate", tree(lib, files, (("holon::main", "probe::", 5), ("*", "*", 105))), DEFAULT_TOML, 1
    yield "W2 a row it cannot read", tree(lib, files, TABLE_OF.format('    ("*", "*", 105 + 0),')), DEFAULT_TOML, 1
    yield "W2 a row commented out", tree(lib, files, TABLE_OF.format('    ("*", "*", 105),\n    // ("holon-gpui::main", "long_loop::", 570),')), toml, 1
    yield "W2 no table", tree(lib, files, "pub fn arm() {}\n"), DEFAULT_TOML, 1
    for filt in ("binary_id(holon-gpui::main) & test(long_loop)", "package(holon-gpui)", "binary_id(holon-gpui::main) | test(/^x::/)"):
        yield f"W2 a gpui filter it cannot read: {filt}", (tree(lib, files), toml_of((30, 4), [(filt, (60, 10))])), None, "raises"


def d_cases():
    lib = CARGO_OF.format('[[test]]\nname = "main"\npath = "tests/main.rs"\n')
    files = {f"{TESTS}/main.rs": LIBTEST_OK}
    for budget in (60, 105, 300):
        for name, secs, want in (("below", budget - 1, 0), ("equal", budget, 1), ("over", budget + 1, 1)):
            settle = CORE_OF.format(f"HangDeadline::new(Duration::from_secs({secs}))")
            yield f"D budget {budget}: {name}", tree(lib, files, (("*", "*", budget),), settle), toml_of((60, 6), []), want
    for spelling in ("HangDeadline::new(Duration::from_millis(500))", "HangDeadline::new(LONG)", "HangDeadline::new(Duration::from_secs(30) * 2)"):
        yield f"D a spelling it cannot evaluate: {spelling}", tree(lib, files, settle=CORE_OF.format(spelling)), DEFAULT_TOML, 1
    yield "D no core", tree(lib, files, settle="pub struct HangDeadline;\n"), DEFAULT_TOML, 1


def cases():
    yield from w1_cases()
    yield from w2_cases()
    yield from d_cases()


def self_check():
    wrong = 0
    total = 0
    for name, sources, toml, want in cases():
        total += 1
        if want == "raises":
            sources, toml = sources
            try:
                got = violations(sources, toml)
            except AssertionError:
                continue
            print(f"[windowed-deadlines] self-check {name}: no error, expected one: {got}")
            wrong += 1
            continue
        got = violations(sources, toml)
        if len(got) != want:
            print(f"[windowed-deadlines] self-check {name}: {len(got)} failure(s), expected {want}: {got}")
            wrong += 1
    print(f"[windowed-deadlines] self-check: {total - wrong} of {total} cases as expected")
    return wrong


def main(argv):
    if argv == ["--self-check"]:
        wrong = self_check()
        print(f"[windowed-deadlines] self-check {'FAILED' if wrong else 'passed'}")
        return 1 if wrong else 0
    toml = pathlib.Path(argv[0]) if argv else NEXTEST
    sources = sources_of(REPO)
    bad = violations(sources, toml.read_text())
    for line in bad:
        print(line)
    n = sum(1 for t in targets(sources[CARGO], sources) if isinstance(t, tuple))
    print(f"[windowed-deadlines] {len(bad)} violation(s) ({n} holon-gpui test targets, {len(budgets(sources[WATCHDOG]))} budget rows)")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
