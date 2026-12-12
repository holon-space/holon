#!/usr/bin/env python3
"""Fail when a windowed test can wait past its nextest cap.

A wait that outlives the cap never fails by itself: nextest kills the test first
and prints a bare TIMEOUT instead of the wait's message with the last value it
observed. So a windowed test waits only through the harness (pbt_harness/,
support/, test_init/), and every harness wait takes a `HangDeadline`, a type
that only the harness can build.

Rule 1: outside the harness and the exempt files, no test names a clock or a
timed wait: no identifier of BANNED, after comments and string literals are
stripped.

Rule 2: each `HangDeadline` construction is a `const` item of the harness whose
value this check evaluates below the smallest cap of a `holon-gpui::main`
module. That cap is `period x terminate-after` of `[profile.default]` and of
each `[[profile.default.overrides]]` block whose filter is
`binary_id(holon-gpui::main) & test(/^<module>::/)`.

  check-windowed-deadlines.py [NEXTEST.toml]   default: .config/nextest.toml
  check-windowed-deadlines.py --self-check     prove the check fails every banned spelling and every long deadline
"""

import itertools
import pathlib
import re
import sys
from fractions import Fraction

REPO = pathlib.Path(__file__).resolve().parent.parent
NEXTEST = REPO / ".config/nextest.toml"
TESTS_DIR = "frontends/gpui/tests"
HARNESS = ("pbt_harness", "support", "test_init")

BANNED = frozenset(
    {
        "Instant",
        "SystemTime",
        "elapsed",
        "duration_since",
        "checked_duration_since",
        "saturating_duration_since",
        "timeout",
        "timeout_at",
        "recv_timeout",
        "recv_deadline",
        "wait_timeout",
        "wait_timeout_while",
        "wait_timeout_ms",
        "park_timeout",
        "sleep",
        "sleep_until",
        "sleep_ms",
        "interval",
        "interval_at",
        "timer",
        "Timer",
        "Delay",
        # Beyond timed waits: a clock reading polled in a loop is a deadline too.
        "now",
    }
)

# One entry per test file that must read the clock, with why.
EXEMPT = {
    "frontends/gpui/tests/gpui_composed_windowed_loop.rs": "measures the wall time of each case",
    "frontends/gpui/tests/mcp_write_repaints_windowed.rs": "measures that a click wait spends its whole budget",
    "frontends/gpui/tests/settle_window_fixed_point.rs": "tests the harness: a Pump on a scripted clock",
    "frontends/gpui/tests/sim_driver_waits_windowed.rs": "tests the harness: counts settles on the executor's clock",
}

SECTION = re.compile(r"^\[\[?([\w.-]+)\]\]?\s*$")
FILTER = re.compile(r'^filter\s*=\s*"(.*)"\s*(#.*)?$')
SLOW = re.compile(
    r'^slow-timeout\s*=\s*\{\s*period\s*=\s*"(\d+)s"\s*,\s*terminate-after\s*=\s*(\d+)\s*\}\s*(#.*)?$'
)
GPUI_MODULE = re.compile(r"^binary_id\(holon-gpui::main\) & test\(/\^(\w+)::/\)$")

LITERAL = re.compile(
    r"""r(#*)"[\s\S]*?"\1|b?"(?:\\[\s\S]|[^"\\])*"|b?'(?:\\[\s\S][^']*|[^'\\\n])'|//[^\n]*|/\*[\s\S]*?\*/"""
)
IDENT = re.compile(r"(?<![\w])[A-Za-z_]\w*")
TOKEN = re.compile(
    r"(?P<num>\d[\d_]*(?:\.\d[\d_]*)?(?:[eE][+-]?\d+)?(?:_?(?:[ui](?:8|16|32|64|128|size)|f32|f64))?)"
    r"|(?P<path>[A-Za-z_]\w*(?:\s*::\s*[A-Za-z_]\w*)*)"
    r"|(?P<punct>[()*+\-/,.])"
    r"|(?P<other>\S)"
)
CONST = re.compile(r"\b(?:const|static)\s+([A-Z][A-Z0-9_]*)\s*:[^=;]*=([^;]*);")
CONST_ITEM = re.compile(r"^(?:#\s*\[[^\]]*\]\s*)*(?:pub(?:\s*\([^)]*\))?\s+)?const\s+[A-Z][A-Z0-9_]*\s*:\s*(?:\w+\s*::\s*)*HangDeadline\s*=$")
UNIT = {
    "from_secs": 1,
    "from_secs_f64": 1,
    "from_secs_f32": 1,
    "from_millis": Fraction(1, 1000),
    "from_micros": Fraction(1, 10**6),
    "from_nanos": Fraction(1, 10**9),
    "from_mins": 60,
    "from_hours": 3600,
}
NUMBER = re.compile(r"_?(?:[ui](?:8|16|32|64|128|size)|f32|f64)$")


def strip(text):
    """`text` without comments, string and char contents, newlines kept."""
    return LITERAL.sub(lambda m: ("" if m.group(0)[0] == "/" else '""') + "\n" * m.group(0).count("\n"), text)


def tokens(code):
    """(kind, text, line) per token."""
    out = []
    for m in TOKEN.finditer(code):
        kind = m.lastgroup
        out.append((kind, re.sub(r"\s+", "", m.group(kind)), code.count("\n", 0, m.start()) + 1))
    return out


class Parser:
    """Recursive descent over arithmetic of numbers and Durations. A value is
    (is_duration, seconds or number); None where the tokens are no such
    expression."""

    def __init__(self, toks, consts):
        self.toks = toks
        self.consts = consts

    def at(self, i, text):
        return i < len(self.toks) and self.toks[i][1] == text

    def sum(self, i):
        r = self.product(i)
        while r and (self.at(r[1], "+") or self.at(r[1], "-")):
            nxt = self.product(r[1] + 1)
            if not nxt or nxt[0][0] != r[0][0]:
                break
            sign = 1 if self.at(r[1], "+") else -1
            r = ((r[0][0], r[0][1] + sign * nxt[0][1]), nxt[1])
        return r

    def product(self, i):
        r = self.postfix(i)
        while r and (self.at(r[1], "*") or self.at(r[1], "/")):
            nxt = self.postfix(r[1] + 1)
            if not nxt or (r[0][0] and nxt[0][0]):
                break
            if self.at(r[1], "*"):
                r = ((r[0][0] or nxt[0][0], r[0][1] * nxt[0][1]), nxt[1])
            elif nxt[0][0] or nxt[0][1] == 0:
                break
            else:
                r = ((r[0][0], r[0][1] / nxt[0][1]), nxt[1])
        return r

    def postfix(self, i):
        r = self.primary(i)
        while r and self.at(r[1], ".") and r[1] + 1 < len(self.toks):
            method = self.toks[r[1] + 1][1]
            if method in ("checked_add", "saturating_add") and self.at(r[1] + 2, "("):
                arg = self.sum(r[1] + 3)
                if not arg or arg[0][0] != r[0][0] or not self.at(arg[1], ")"):
                    break
                r = ((r[0][0], r[0][1] + arg[0][1]), arg[1] + 1)
            elif method in ("checked_mul", "saturating_mul", "mul_f32", "mul_f64") and self.at(r[1] + 2, "("):
                arg = self.sum(r[1] + 3)
                if not r[0][0] or not arg or arg[0][0] or not self.at(arg[1], ")"):
                    break
                r = ((True, r[0][1] * arg[0][1]), arg[1] + 1)
            elif method == "unwrap" and self.at(r[1] + 2, "(") and self.at(r[1] + 3, ")"):
                r = (r[0], r[1] + 4)
            else:
                break
        return r

    def args(self, i):
        """The values of `( a, b, ... )` from the `(` at `i`, and the index past `)`."""
        if not self.at(i, "("):
            return None
        vals, i = [], i + 1
        while True:
            r = self.sum(i)
            if not r or r[0][0]:
                return None
            vals.append(r[0][1])
            i = r[1]
            if self.at(i, ","):
                i += 1
                if self.at(i, ")"):
                    return vals, i + 1
            elif self.at(i, ")"):
                return vals, i + 1
            else:
                return None

    def primary(self, i):
        if i >= len(self.toks):
            return None
        kind, text, _ = self.toks[i]
        if kind == "num":
            return (False, Fraction(NUMBER.sub("", text).replace("_", ""))), i + 1
        if text == "(":
            r = self.sum(i + 1)
            if r and self.at(r[1], ")"):
                return r[0], r[1] + 1
            return None
        if kind != "path":
            return None
        name = text.split("::")
        if name[-2:] == ["Duration", "MAX"]:
            return (True, Fraction(2**64)), i + 1
        if name[-2:] == ["Duration", "ZERO"]:
            return (True, Fraction(0)), i + 1
        if len(name) >= 2 and name[-2] == "Duration" and name[-1] in UNIT:
            a = self.args(i + 1)
            if a and len(a[0]) == 1:
                return (True, a[0][0] * UNIT[name[-1]]), a[1]
            return None
        if name[-2:] == ["Duration", "new"]:
            a = self.args(i + 1)
            if a and len(a[0]) == 2:
                return (True, a[0][0] + a[0][1] / 10**9), a[1]
            return None
        if name[-1] in self.consts:
            return self.consts[name[-1]], i + 1
        return None


def consts_of(codes):
    """{name: value} of every `const`/`static` of `codes` ({path: stripped
    text}) that is a number or a Duration, resolved through each other."""
    defs = [(m.group(1), m.group(2)) for code in codes.values() for m in CONST.finditer(code)]
    consts = {}
    while True:
        found = {}
        for name, rhs in defs:
            toks = tokens(rhs)
            r = Parser(toks, consts).sum(0)
            if r and r[1] == len(toks):
                # shortcut: one value per name across files, the longest; key by
                # module once two files bind a name to different values.
                old = found.get(name)
                found[name] = r[0] if old is None or r[0][1] > old[1] else old
        if found == consts:
            return consts
        consts = found


def in_harness(path):
    return pathlib.PurePosixPath(path).relative_to(TESTS_DIR).parts[0] in HARNESS


def banned_lines(code):
    """(line, identifier) of the first banned identifier of each line of `code`."""
    out = {}
    for m in IDENT.finditer(code):
        if m.group(0) in BANNED:
            out.setdefault(code.count("\n", 0, m.start()) + 1, m.group(0))
    return sorted(out.items())


def constructions(toks):
    """(index, kind) of every `HangDeadline::new` call and `HangDeadline { .. }`
    literal of `toks`."""
    out = []
    for i, (kind, text, _) in enumerate(toks):
        name = text.split("::")
        if kind != "path":
            continue
        if name[-2:] == ["HangDeadline", "new"]:
            out.append(i)
        elif name[-1] == "HangDeadline" and i + 1 < len(toks) and toks[i + 1][1] == "{" and (
            i == 0 or toks[i - 1][1] not in ("struct", "impl", "for", ">")
        ):
            out.append(i)
    return out


def deadline_violations(path, toks, consts, cap):
    """Rule 2 for one file."""
    out = []
    for i in constructions(toks):
        line = toks[i][2]
        start = i
        while start > 0 and toks[start - 1][1] not in (";", "{", "}"):
            start -= 1
        head = " ".join(t[1] for t in toks[start:i])
        p = Parser(toks, consts)
        r = p.sum(i + 2) if toks[i][1].endswith("::new") and p.at(i + 1, "(") else None
        close = r[1] + 1 if r and p.at(r[1], ",") else r[1] if r else None
        evaluated = r is not None and r[0][0] and p.at(close, ")") and p.at(close + 1, ";")
        if not in_harness(path) or not CONST_ITEM.match(head):
            out.append(f"{path}:{line}: a HangDeadline built outside a const item of the pbt_harness")
        elif not evaluated:
            out.append(f"{path}:{line}: a HangDeadline whose value this check cannot evaluate")
        elif r[0][1] >= cap:
            out.append(f"{path}:{line}: HangDeadline {float(r[0][1]):g} s is not below the nextest cap {cap} s")
    return out


def violations(sources, default, modules, exempt):
    """`path:line` lines for Rule 1 and Rule 2 over `sources` ({repo-relative
    path: text}), and one line per stale `exempt` entry."""
    codes = {path: strip(text) for path, text in sources.items()}
    consts = consts_of({p: c for p, c in codes.items() if in_harness(p)})
    cap = min([default, *modules.values()])
    out = []
    for path, code in sorted(codes.items()):
        named = banned_lines(code)
        if not in_harness(path) and path not in exempt:
            out += [f"{path}:{line}: names {name}; wait through the pbt_harness (HangDeadline)" for line, name in named]
        if path in exempt and not named:
            out.append(f"{path}: exempt ({exempt[path]}) but names no banned identifier; drop the entry")
        out += deadline_violations(path, tokens(code), consts, cap)
    out += [f"{path}: exempt ({why}) but not a test file" for path, why in sorted(exempt.items()) if path not in codes]
    return out


def caps(text):
    """(default cap, {module: cap}) in seconds, from the default profile."""
    default = None
    modules = {}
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
            g = GPUI_MODULE.match(filt)
            if g:
                modules.setdefault(g.group(1), cap)
            else:
                assert "holon-gpui" not in filt, (
                    f"an override caps holon-gpui by a filter this check cannot read: {filt}"
                )
    assert default is not None, "no slow-timeout in [profile.default]"
    return default, modules


def sources_of(root):
    return {str(p.relative_to(REPO)): p.read_text() for p in sorted((root / TESTS_DIR).rglob("*.rs"))}


def durations(secs):
    """Spellings of a Duration of `secs` (a multiple of 60) seconds."""
    third, half, mins = secs // 3, secs // 2, secs // 60
    yield f"Duration::from_secs({secs})"
    yield f"Duration::from_secs({secs}_u64)"
    yield f"std::time::Duration::from_secs({secs})"
    yield f"Duration::from_millis({secs * 1000:_})"
    yield f"Duration::from_millis({secs * 1000})"
    yield f"Duration::from_micros({secs * 10**6:_})"
    yield f"Duration::from_nanos({secs * 10**9:_})"
    yield f"Duration::from_secs_f64({secs}.0)"
    yield f"Duration::from_secs_f32({secs}.0)"
    yield f"Duration::from_mins({mins})"
    yield f"Duration::from_hours(1) / {3600 // secs}"
    yield f"Duration::new({secs}, 0)"
    yield f"Duration::new({secs - 1}, 1_000_000_000)"
    yield f"Duration::from_secs({third}) * 3"
    yield f"3 * Duration::from_secs({third})"
    yield f"Duration::from_secs(3 * {third})"
    yield f"Duration::from_secs({half}) + Duration::from_secs({half})"
    yield f"Duration::from_secs({mins} * 60)"
    yield f"Duration::from_secs({third}).saturating_mul(3)"
    yield f"Duration::from_secs({third}).checked_mul(3).unwrap()"
    yield f"Duration::from_secs({half}).mul_f64(2.0)"
    yield f"Duration::from_secs({half}).mul_f32(2.0)"


TEST = f"{TESTS_DIR}/a_windowed.rs"
EXEMPT_TEST = f"{TESTS_DIR}/a_latency_windowed.rs"
HARNESS_FILES = [f"{TESTS_DIR}/pbt_harness/settle.rs", f"{TESTS_DIR}/support/mod.rs", f"{TESTS_DIR}/test_init/mod.rs"]
TOML = (
    '[profile.default]\nslow-timeout = { period = "60s", terminate-after = 2 }\n'
    "[[profile.default.overrides]]\n"
    'filter = "binary_id(holon-gpui::main) & test(/^long_loop::/)"\n'
    'slow-timeout = { period = "60s", terminate-after = 10 }\n'
)

# Each spelling names the identifier `{x}` on exactly one line.
SPELLINGS = [
    ("bare", "fn t() {{\n    let a = {x};\n}}\n"),
    ("path-qualified", "fn t() {{\n    let a = std::time::{x}::new();\n}}\n"),
    ("imported under another name", "use std::time::{x} as Other;\nfn t() {{}}\n"),
    ("glob-imported and called", "use tokio::time::*;\nfn t() {{\n    {x}(1);\n}}\n"),
    ("a method", "fn t() {{\n    let a = b.{x}();\n}}\n"),
    ("a field type", "struct S {{\n    f: Option<{x}>,\n}}\n"),
    ("a parameter name", "fn t({x}: Duration) {{}}\n"),
    ("a closure body", "fn t() {{\n    let f = |b| b.{x}(1);\n}}\n"),
    ("a macro argument", 'fn t() {{\n    assert!(b.{x}() > c, "{{c}}");\n}}\n'),
    ("an argument over several lines", "fn t() {{\n    f(\n        a,\n        b.{x}(),\n    );\n}}\n"),
    ("after a char literal and a lifetime", "fn t<'a>(s: &'a str) {{\n    let q = '\"';\n    let a = {x};\n}}\n"),
]

# Each hides `{x}` from the code: no identifier.
HIDDEN = [
    ("a line comment", "fn t() {{\n    // {x}\n}}\n"),
    ("a doc comment", "/// {x}\nfn t() {{}}\n"),
    ("a block comment", "fn t() {{\n    /* a\n    {x} */\n}}\n"),
    ("a string", 'fn t() {{\n    let a = "{x}";\n}}\n'),
    ("a string with an escaped quote", 'fn t() {{\n    let a = "\\" {x}";\n}}\n'),
    ("a raw string", 'fn t() {{\n    let a = r#"" {x}"#;\n}}\n'),
    ("a longer identifier", "fn t() {{\n    let a = {x}s + my_{x} + {x}2;\n}}\n"),
]


def banned_identifiers():
    """(name, sources, toml, exempt, expected failures) for every banned
    identifier in every spelling and place: a test file fails once; the harness,
    an exempt file, a comment, a string or a longer identifier pass."""
    for x in sorted(BANNED):
        for how, src in SPELLINGS:
            text = src.format(x=x)
            yield f"`{x}` {how} in a test file", {TEST: text}, TOML, {}, 1
            for h in HARNESS_FILES:
                yield f"`{x}` {how} in {h}", {h: text}, TOML, {}, 0
            yield f"`{x}` {how} in an exempt file", {EXEMPT_TEST: text}, TOML, {EXEMPT_TEST: "measures latency"}, 0
        for how, src in HIDDEN:
            yield f"`{x}` in {how} of a test file", {TEST: src.format(x=x)}, TOML, {}, 0
    yield "an exempt file that names no banned identifier", {EXEMPT_TEST: "fn t() {}\n"}, TOML, {EXEMPT_TEST: "measures latency"}, 1
    yield "an exempt file that names one only in a comment", {EXEMPT_TEST: "// sleep\n"}, TOML, {EXEMPT_TEST: "measures latency"}, 1
    yield "an exempt entry with no file", {TEST: "fn t() {}\n"}, TOML, {EXEMPT_TEST: "measures latency"}, 1


def hang_deadline_consts():
    """(name, sources, toml, exempt, expected failures) for HangDeadline consts
    below, at and over the smallest cap, in every Duration spelling, through
    other consts; constructions outside a harness const item; and caps that a
    generated nextest.toml lowers."""
    h = HARNESS_FILES[0]
    item = "pub const D: HangDeadline = HangDeadline::new({d});\n"
    for secs, want in ((60, 0), (120, 1), (180, 1)):
        for d in durations(secs):
            vias = [
                ("inline", {h: item.format(d=d)}),
                ("through a Duration const of another harness file", {
                    HARNESS_FILES[1]: f"pub const WAIT: Duration = {d};\n", h: item.format(d="WAIT")}),
                ("in a pub(in crate::pbt_harness) const", {
                    h: f"pub(in crate::pbt_harness) const D: HangDeadline = HangDeadline::new({d});\n"}),
                ("path-qualified over several lines", {
                    h: f"pub const D: settle::HangDeadline =\n    settle::HangDeadline::new(\n        {d},\n    );\n"}),
                ("after a doc comment and an attribute", {
                    h: f"/// The hang guard.\n#[allow(dead_code)]\n" + item.format(d=d)}),
                ("in a const of a fn body", {h: f"fn f() {{\n    const D: HangDeadline = HangDeadline::new({d});\n}}\n"}),
            ]
            if d == f"Duration::from_secs({secs})":
                vias.append(("through a number const", {
                    h: f"const SECS: u64 = {secs};\n" + item.format(d="Duration::from_secs(SECS)")}))
            for via, sources in vias:
                yield f"a {secs} s HangDeadline `{d}` {via}", sources, TOML, {}, want
    one = "Duration::from_secs(1)"
    for place, src in [
        ("a let", f"fn f() {{\n    let d = HangDeadline::new({one});\n}}\n"),
        ("a static", f"static D: HangDeadline = HangDeadline::new({one});\n"),
        ("a call argument", f"fn f() {{\n    settle(HangDeadline::new({one}));\n}}\n"),
        ("a struct literal", f"fn f() -> HangDeadline {{\n    HangDeadline {{ duration: {one} }}\n}}\n"),
        ("a const of a struct literal", f"const D: HangDeadline = HangDeadline {{ duration: {one} }};\n"),
        ("a const that calls a fn", "const D: HangDeadline = HangDeadline::new(short());\n"),
        ("a const of a runtime name", "const D: HangDeadline = HangDeadline::new(wait);\n"),
        ("a const of a number", "const D: HangDeadline = HangDeadline::new(1);\n"),
        ("a const followed by more", f"const D: HangDeadline = HangDeadline::new({one}).max(X);\n"),
    ]:
        yield f"a HangDeadline built in {place} of the harness", {h: src}, TOML, {}, 1
    yield "a HangDeadline const in a test file", {TEST: item.format(d=one)}, TOML, {}, 1
    yield ("a HangDeadline const in an exempt file", {EXEMPT_TEST: "use std::time::Instant;\n" + item.format(d=one)},
           TOML, {EXEMPT_TEST: "measures latency"}, 1)
    yield "the struct and impl of HangDeadline", {
        h: "pub struct HangDeadline {\n    duration: Duration,\n}\nimpl HangDeadline {\n"
        "    const fn new(duration: Duration) -> Self {\n        Self { duration }\n    }\n}\n"
        "impl From<HangDeadline> for HangDeadline {}\n"}, TOML, {}, 0
    for period, after in ((60, 2), (30, 3), (10, 5), (20, 9)):
        cap = period * after
        for module_cap in (None, cap // 2, cap * 5):
            toml = f'[profile.default]\nslow-timeout = {{ period = "{period}s", terminate-after = {after} }}\n'
            if module_cap is not None:
                toml += (
                    "[[profile.default.overrides]]\n"
                    'filter = "binary_id(holon-gpui::main) & test(/^some_loop::/)"\n'
                    f'slow-timeout = {{ period = "{module_cap}s", terminate-after = 1 }}\n'
                    "[[profile.default.overrides]]\n"
                    'filter = "binary_id(holon-app::main) & test(/^x::/)"\n'
                    'slow-timeout = { period = "1s", terminate-after = 1 }\n'
                )
            smallest = min(cap, module_cap or cap)
            for secs, want in ((smallest - 1, 0), (smallest, 1), (smallest + 1, 1)):
                for d in (f"Duration::from_secs({secs})", f"Duration::from_millis({secs * 1000})"):
                    yield (f"a {secs} s HangDeadline under a {cap} s cap and a {module_cap} s module cap",
                           {h: item.format(d=d)}, toml, {}, want)


def fixed_cases():
    """(name, sources, toml, exempt, expected failures): the deadline forms that
    position-based check missed (a deadline in a helper argument, a const, a
    clock reading and a timed wait), in a test file, each failing once per line that names a clock or a timed wait."""
    hang = "const HANG_DEADLINE: Duration = Duration::from_secs(60);\n"
    deadline_spots = [
        "let until = Instant::now() + {x};",
        "let until = clock.now().checked_add({x}).unwrap();",
        "while start.elapsed() <= {x} {{}}",
        'assert!({x} > start.elapsed(), "hung");',
        "if clock.now() - start >= {x} {{}}",
        "let row = rx.recv_timeout({x});",
        "let row = tokio::time::timeout({x}, fut).await;",
    ]
    for secs in (180, 60):
        for d in durations(secs):
            for via, body, n in [
                ("a bound Instant plus the Duration",
                 "let start = Instant::now();\n    let end = start + {d};\n    while Instant::now() < end {{}}", 2),
                ("duration_since against the Duration",
                 "let start = Instant::now();\n    while Instant::now().duration_since(start) < {d} {{}}", 2),
                ("Instant::now().add", "let until = Instant::now().add({d});", 1),
                ("a timeout imported by name", "let r = timeout({d}, fut).await;", 1),
                ("the Duration minus elapsed()",
                 "let start = Instant::now();\n    let left = {d}.saturating_sub(start.elapsed());", 2),
                ("a condvar wait_timeout", "let r = cv.wait_timeout(g, {d});", 1),
                ("a select! against a sleep",
                 'tokio::select! {{ _ = tokio::time::sleep({d}) => panic!("hung"), _ = fut => {{}} }}', 1),
                ("an executor timer", "cx.background_executor().timer({d}).await;", 1),
            ]:
                yield (f"{secs} s as `{d}` through {via}", {TEST: f"fn t() {{\n    {body.format(d=d)}\n}}\n"},
                       TOML, {}, n)
        for unit, n in (("as_secs", secs), ("as_millis", secs * 1000)):
            yield (f"{secs} s as elapsed().{unit}() < {n}",
                   {TEST: f"fn t() {{\n    let start = Instant::now();\n    while start.elapsed().{unit}() < {n} {{}}\n}}\n"},
                   TOML, {}, 2)
    yield "a helper argument added to a bound Instant", {
        TEST: "fn f(timeout: Duration) {\n    let start = Instant::now();\n    let end = start + timeout;\n"
        "    while Instant::now() < end {}\n}\n"}, TOML, {}, 4
    yield "a helper argument against a bound clock reading", {
        TEST: "fn f(wait: Duration) {\n    let start = clock.now();\n    while clock.now() < start + wait {}\n}\n"
        "fn t() {\n    f(Duration::from_secs(180));\n}\n"}, TOML, {}, 2
    guard = 'assert!(timeout <= HANG_DEADLINE, "too long");'
    for pos in deadline_spots:
        use = pos.format(x="timeout")
        for via, body, n in [
            ("asserted before the deadline", f"{guard}\n    {use}", 3),
            ("bound again after the assert", f"{guard}\n    let timeout = timeout * 3;\n    {use}", 4),
            ("bound again with mut after the assert", f"{guard}\n    let mut timeout = timeout;\n    timeout *= 3;\n    {use}", 5),
            ("asserted after the deadline", f"{use}\n    {guard}", 3),
        ]:
            yield f"an argument {via} in `{pos}`", {TEST: f"{hang}fn f(timeout: Duration) {{\n    {body}\n}}\n"}, TOML, {}, n


def cases():
    yield from banned_identifiers()
    yield from hang_deadline_consts()
    yield from fixed_cases()


def self_check():
    wrong = 0
    total = 0
    for name, sources, toml, exempt, want in cases():
        default, modules = caps(toml)
        got = violations(sources, default, modules, exempt)
        total += 1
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
    default, modules = caps(toml.read_text())
    bad = violations(sources_of(REPO), default, modules, EXEMPT)
    for line in bad:
        print(line)
    print(f"[windowed-deadlines] {len(bad)} violation(s) (smallest holon-gpui cap {min([default, *modules.values()])} s)")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
