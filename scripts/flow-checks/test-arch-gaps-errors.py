#!/usr/bin/env python3
"""Property test of the exit-2 errors of arch-gaps.py: summary lines, log path, registry, gh, queries, Rust files.

Each draw is one fault and its valid twin of the same shape. The fault must exit 2 with an 'arch-gaps:'
stderr line, write no log line and print no traceback. The twin must give the outcome the model in
arch_gaps_model.py gives, which is never exit 2.

Run: uv run --no-project --with pyyaml --with hypothesis python scripts/flow-checks/test-arch-gaps-errors.py
"""
import copy
import json
import os
import re
import shutil
import sys
from pathlib import Path

try:
    import hypothesis, yaml  # noqa: F401
except ImportError:
    uv = shutil.which("uv") or "/opt/zerobrew/bin/uv"
    os.execv(uv, [uv, "run", "--offline", "--no-project", "--with", "pyyaml", "--with", "hypothesis",
                  "python", __file__, *sys.argv[1:]])

from hypothesis import HealthCheck, example, given, settings, strategies as st  # noqa: E402

sys.path.insert(0, str(Path(__file__).resolve().parent))
import arch_gaps_harness as H  # noqa: E402
import arch_gaps_model as M  # noqa: E402
from arch_gaps_model import item  # noqa: E402

ALPHA_FN = item("fn", "fn_01", above=["ALPHA"])
IMPL = item("impl", "Im01", inside=["ALPHA"], methods=[item("fn", "fn_02"), item("fn", "fn_03", above=["BETA"])])
IMPL_CHG = item("impl", "Im01", inside=["ALPHA"],
                methods=[item("fn", "fn_02", body=(2,)), item("fn", "fn_03", above=["BETA"])])


def c_a(**kw):
    return M.make_case([ALPHA_FN], [item("fn", "fn_01")], {"ALPHA": ("applied", None)}, **kw)


def c_n(**kw):
    return M.make_case([IMPL], [IMPL_CHG], {"ALPHA": ("not-applied", "R1")}, **kw)


def c_m(**kw):
    return M.make_case([ALPHA_FN, item("fn", "fn_02")], [ALPHA_FN, item("fn", "fn_02", body=(2,))], **kw)


BASES = {"a": c_a, "n": c_n}


def with_(case, **kw):
    out = copy.deepcopy(case)
    out.update(kw)
    return out


def drop(prefix):
    return lambda t: "".join(ln for ln in t.splitlines(True) if not ln.startswith(prefix))


# Summary lines: (base case, bad lines, twin lines). The twin differs from the fault in one detail.
LINES = {
    "tick-open": ("a", ["- `arch-gap: ALPHA applied"], ["- `arch-gap: ALPHA applied` text"]),
    "tick-stray": ("a", ["- arch-gap: ALPHA applied` x"], ["- `arch-gap: ALPHA applied` x"]),
    "free-tail": ("a", ["- arch-gap: ALPHA applied because x"], ["- arch-gap: ALPHA applied: because x"]),
    "verb": ("a", ["- arch-gap: ALPHA aplied"], ["- arch-gap: ALPHA applied"]),
    "id-case": ("a", ["- arch-gap: alpha applied"], ["- arch-gap: ALPHA applied"]),
    "no-ruling": ("n", ["- arch-gap: ALPHA not-applied"], ["- arch-gap: ALPHA not-applied R1"]),
    "bad-ruling": ("n", ["- arch-gap: ALPHA not-applied .R1"], ["- arch-gap: ALPHA not-applied R1"]),
    "applied-ruling": ("a", ["- arch-gap: ALPHA applied R1"], ["- arch-gap: ALPHA applied: R1"]),
    "contradict": ("a", ["- arch-gap: ALPHA applied", "- arch-gap: ALPHA not-applied R1"],
                   ["- arch-gap: ALPHA applied", "- arch-gap: ALPHA applied"]),
    "contradict-ruling": ("n", ["- arch-gap: ALPHA not-applied R1", "* arch-gap: ALPHA not-applied R2"],
                          ["- arch-gap: ALPHA not-applied R1", "- arch-gap: ALPHA not-applied R1"]),
}


def lines_fault(arg):
    base, bad, good = LINES[arg]
    case = BASES[base]()
    return with_(case, lines=bad), [], with_(case, lines=good)


def fence_fault(arg):
    """arg: lines inside the fence. The twin closes the fence, so the check reads none of them."""
    case = c_a()
    inner = "".join(ln + "\n" for ln in arg)

    def unclosed(t):
        return t + "```\n" + inner

    n = M.summary_text(case, "x", "y").count("\n") + 1
    rx = [r"\bsummary\b", re.escape(case["sname"]) + f":{n}: fence is never closed"]
    return with_(case, text_fn=unclosed), rx, with_(case, text_fn=lambda t: t + "```text\n" + inner + "```\n")


def summary_fault(arg):
    if arg == "no-commit":
        return with_(c_a(), text_fn=drop("Commit:")), [], c_a(head_mode="flag")
    if arg == "no-lane":
        return c_n(cards=None, sname="summary.md"), [], c_a(cards=None, sname="summary.md")
    if arg == "no-lane-cards":
        return c_n(cards=None, sname="summary.md"), [], c_n(cards=None)
    if arg == "no-log-line":
        return with_(c_n(), text_fn=drop("- arch-gap-log:")), [], with_(c_a(), text_fn=drop("- arch-gap-log:"))
    raise AssertionError(arg)


def log_fault(arg):
    base, kind = arg
    case = BASES[base]()
    bad = "target/nodir/x.jsonl" if kind == "nodir" else "target/logdir"
    fault = with_(case, text_fn=lambda t: t.replace(M.LOG, bad), dirs=["target/logdir"] if kind == "dir" else [])
    return fault, [r"\blog\b", re.escape(bad)], case


def reg_text(entries):
    return json.dumps(entries, indent=1) + "\n"


def registry_fault(arg):
    case = c_a()
    reg = copy.deepcopy(case["registry"])
    texts = {"not-list": json.dumps(reg[0]) + "\n", "empty": "", "yaml": "[\n", "null": "null\n"}
    if arg in texts:
        text = texts[arg]
    else:
        e = reg[0]
        if arg == "no-query":
            del e["query"]
        elif arg == "no-target":
            del e["target"]
        elif arg.startswith("id="):
            e["id"] = arg[3:]
        elif arg.startswith("card="):
            e["card"] = json.loads(arg[5:])
        elif arg == "no-paths":
            e["query"]["paths"] = []
        elif arg == "dup":
            reg.append(copy.deepcopy(e))
        elif arg == "pattern-int":
            e["query"]["pattern"] = 7
        else:
            raise AssertionError(arg)
        text = reg_text(reg)
    twin = M.make_case([item("fn", "fn_01")], [item("fn", "fn_01", body=(2,))], ids=())
    return with_(case, reg_text=text), [], with_(twin, reg_text="[]\n")


def model_fault(arg):
    """Faults the model knows: a gh state other than OPEN/CLOSED, a bad pattern, a missing query path."""
    kind, val = arg
    kw = {"gh": {11: val}} if kind == "gh" else {"pattern": {"ALPHA": val}} if kind == "pattern" \
        else {"paths": {"ALPHA": (val,)}}
    return c_n(**kw), None, c_n()


JUNK = "crates/a/src/junk.rs"
JUNK_BASE = "fn j() {}\n"
TRICKY = (
    "fn t1<'a>(x: &'a str) -> char { let _ = x; '\"' }",
    'const S1: &str = "/* not a comment";',
    'const S2: &str = r#"say "hi" /*"#;',
    '// a " quote',
    "/* a /* nested */ still comment */",
    "const B1: u8 = b'\"';",
    "const S3: &str = \"a } brace\";",
    "const C1: char = '{';",
)
BAD = ("/* open", "/* a /* b */", 'const S9: &str = "open;', 'const R9: &str = r#"open";', "fn k() {", "}")


def rs_fault(arg):
    """Restriction: in the 'marker' variant the marker is the first line, so the tokenizer reads it before
    the bad construct; a bad construct above the only marker could hide it from a check that stops early."""
    where, tricky, bad = arg
    body = "".join(ln + "\n" for ln in tricky)
    rx = [re.escape(JUNK) + r":\d+"]
    if where == "diff":
        case = c_a()
        f = with_(case, files_base={JUNK: JUNK_BASE}, files_head={JUNK: JUNK_BASE + body + bad + "\n"})
        return f, rx, with_(case, files_base={JUNK: JUNK_BASE}, files_head={JUNK: JUNK_BASE + body})
    case = c_m()
    text = "// arch-gap: ALPHA\n" + JUNK_BASE + body
    f = with_(case, files_base={JUNK: text + bad + "\n"}, files_head={JUNK: text + bad + "\n"})
    return f, rx, with_(case, files_base={JUNK: text}, files_head={JUNK: text})


KINDS = {"lines": lines_fault, "fence": fence_fault, "summary": summary_fault, "log": log_fault,
         "registry": registry_fault, "model": model_fault, "rs": rs_fault}

REG_ARGS = ("not-list", "empty", "yaml", "null", "no-query", "no-target", "id=alpha", "id=A", "card=0",
            "card=-1", "card=true", "card=\"11\"", "no-paths", "dup", "pattern-int")
MODEL_ARGS = [("gh", v) for v in ("MERGED", "EXIT1", "open", "")] + [("pattern", "look"), ("pattern", "open")] \
    + [("paths", "crates/zz")]


@st.composite
def faults(draw):
    kind = draw(st.sampled_from(sorted(KINDS)))
    if kind == "lines":
        arg = draw(st.sampled_from(sorted(LINES)))
    elif kind == "fence":
        arg = draw(st.lists(st.sampled_from(["- arch-gap: alpha bogus", "- arch-gap: ALPHA not-applied R1",
                                             "text", "~~~"]), max_size=2))
    elif kind == "summary":
        arg = draw(st.sampled_from(["no-commit", "no-lane", "no-lane-cards", "no-log-line"]))
    elif kind == "log":
        arg = (draw(st.sampled_from(sorted(BASES))), draw(st.sampled_from(["nodir", "dir"])))
    elif kind == "registry":
        arg = draw(st.sampled_from(REG_ARGS))
    elif kind == "model":
        arg = draw(st.sampled_from(MODEL_ARGS))
    else:
        arg = (draw(st.sampled_from(["diff", "marker"])),
               tuple(draw(st.lists(st.sampled_from(TRICKY), max_size=4))), draw(st.sampled_from(BAD)))
    return kind, arg


STATIC = [("lines", k) for k in sorted(LINES)] + [("fence", []), ("fence", ["- arch-gap: alpha bogus"])] \
    + [("summary", a) for a in ("no-commit", "no-lane", "no-lane-cards", "no-log-line")] \
    + [("log", ("a", "nodir")), ("log", ("n", "dir"))] + [("registry", a) for a in REG_ARGS] \
    + [("model", a) for a in MODEL_ARGS] \
    + [("rs", ("diff", TRICKY, b)) for b in BAD] + [("rs", ("marker", TRICKY[:3], b)) for b in BAD[:2] + BAD[4:5]]


def check(spec):
    fault, rx, twin = KINDS[spec[0]](spec[1])
    exp = H.run_and_check(fault, exit2=rx)
    assert exp["exit"] == 2, f"model gives exit {exp['exit']} for fault {spec}"
    got = H.run_and_check(twin)
    assert got["exit"] != 2, f"model gives exit 2 for the twin of {spec}"


@settings(max_examples=15, deadline=None, database=None,
          suppress_health_check=[HealthCheck.too_slow, HealthCheck.data_too_large])
@given(faults())
def test_errors(spec):
    check(spec)


for _s in STATIC:
    test_errors = example(_s)(test_errors)

if __name__ == "__main__":
    test_errors()
    print("ok")
