#!/usr/bin/env python3
"""Property test of arch-gaps.py over drawn Rust trees, markers, registry, summary lines and gh states.

Each draw builds a base and a head commit in a temp jj repo, runs the check and compares its exit,
FAIL lines, gh calls, report lines and log file with the model in arch_gaps_model.py.

Run: uv run --no-project --with pyyaml --with hypothesis python scripts/flow-checks/test-arch-gaps-items.py
"""
import os
import shutil
import sys
from pathlib import Path

try:
    import hypothesis, yaml  # noqa: F401
except ImportError:
    uv = shutil.which("uv") or "/opt/zerobrew/bin/uv"
    os.execv(uv, [uv, "run", "--offline", "--no-project", "--with", "pyyaml", "--with", "hypothesis",
                  "python", __file__, *sys.argv[1:]])

from hypothesis import HealthCheck, example, given, settings, strategies as st  # noqa: F401

sys.path.insert(0, str(Path(__file__).resolve().parent))
import arch_gaps_harness as H  # noqa: E402
import arch_gaps_model as M  # noqa: E402
from arch_gaps_model import item  # noqa: E402


def ex(want, *args, **kw):
    case = M.make_case(*args, **kw)
    case["want_exit"] = want
    return example(case)


ALPHA_FN = item("fn", "fn_01", above=["ALPHA"])
IMPL = item("impl", "Im01", inside=["ALPHA"],
            methods=[item("fn", "fn_02"), item("fn", "fn_03", above=["BETA"])])
IMPL_CHG = item("impl", "Im01", inside=["ALPHA"],
                methods=[item("fn", "fn_02", body=(2,)), item("fn", "fn_03", above=["BETA"])])
TWIN_M = item("impl", "Im01", inside=["ALPHA"])
TWIN = item("impl", "Im01")
NEST = [["cfgtest", "tests"], ["inner", "w01"]]
APPLIED = {"ALPHA": ("applied", None)}
# enough unchanged text that jj shows the other file as a rename or a copy
REST = [item("fn", f"fn_{n:02}") for n in range(10, 16)]


@settings(max_examples=25, deadline=None, database=None,
          suppress_health_check=[HealthCheck.too_slow, HealthCheck.data_too_large, HealthCheck.filter_too_much])
@ex(0, [ALPHA_FN, item("fn", "fn_02")], [ALPHA_FN, item("fn", "fn_02", body=(2,))])
@ex(0, [ALPHA_FN], [item("fn", "fn_01")], {"ALPHA": ("applied", None)})
@ex(1, [ALPHA_FN], [item("fn", "fn_01", above=["ALPHA"], body=(2,))], {"ALPHA": ("applied", None)})
@ex(0, [IMPL], [IMPL_CHG], {"ALPHA": ("not-applied", "R1")}, log="other-no-nl")
@ex(0, [TWIN_M, TWIN_M], [TWIN_M, TWIN], {"ALPHA": ("applied", None)})
@ex(1, [TWIN_M, TWIN], [TWIN, TWIN_M], {"ALPHA": ("applied", None)})
@ex(1, [ALPHA_FN], [item("fn", "fn_09", above=["ALPHA"])], {"ALPHA": ("applied", None)})
@ex(1, {M.LIB: [ALPHA_FN, item("fn", "fn_02")]}, {M.LIB: [item("fn", "fn_02")], M.XRS: [ALPHA_FN]},
    {"ALPHA": ("applied", None)})
@ex(1, [item("fn", "fn_01")], [item("fn", "fn_01", loose=["ALPHA"])])
@ex(1, [item("fn", "fn_01", above=["ALPHA"], doc="docs")], [item("fn", "fn_01", above=["ALPHA"], doc="changed")])
@ex(1, [ALPHA_FN, item("fn", "fn_02", above=["BETA"])], [ALPHA_FN, item("fn", "fn_02", above=["BETA"], body=(2,))],
    {"BETA": ("not-applied", "D1023.DESIGN")}, gh={11: "CLOSED"}, log="equal")
@ex(1, [item("fn", "fn_01", above=["ALPHA"], doc="docs")], [item("fn", "fn_01", inside=["ALPHA"], doc="docs")],
    {"ALPHA": ("applied", None)})
@ex(1, [item("fn", "fn_01")], [item("fn", "fn_01", above=["alpha"])])
@ex(0, [ALPHA_FN], [item("fn", "fn_01", above=["ALPHA"], body=(1, "H:ALPHA:1")), item("fn", "fn_02", body=("H:BETA:2",))],
    {"ALPHA": ("not-applied", "R1")}, pattern={"BETA": "class"})
@ex(1, [ALPHA_FN, item("fn", "fn_02", above=["BETA"])], [ALPHA_FN, item("fn", "fn_02", above=["BETA"])],
    card={"BETA": 11}, gh={11: "CLOSED"})
@ex(0, [IMPL], [IMPL_CHG], {"ALPHA": ("not-applied", "R1")}, log="absent", form=("- ", "reason"), indent=2)
@ex(0, [ALPHA_FN], [item("fn", "fn_01")], {"ALPHA": ("applied", None)}, log="absent", form=("* ", "tick"), indent=4)
@ex(1, [item("fn", "fn_01", above=["ALPHA"], wrap=NEST)], [item("fn", "fn_01", above=["ALPHA"], body=(2,), wrap=NEST)],
    APPLIED)
@ex(0, [item("fn", "fn_01", above=["ALPHA"], wrap=[["mod", "w01"]])], [item("fn", "fn_01", wrap=[["mod", "w01"]])],
    APPLIED)
@ex(1, [item("inner", "inner"), ALPHA_FN], [item("inner", "inner"), item("fn", "fn_01", above=["ALPHA"], body=(2,))],
    APPLIED)
@ex(0, [item("extern", "fn_05", inside=["ALPHA"])], [item("extern", "fn_05")], APPLIED)
@ex(1, [item("extern", "fn_05", above=["ALPHA"])], [item("extern", "fn_05", above=["ALPHA"])])
@ex(0, [item("macro", "fn_06", inside=["ALPHA"])], [item("macro", "fn_06", inside=["ALPHA"]), item("fn", "fn_02")])
@ex(1, [item("const", "K01", above=["ALPHA"])], [item("const", "K01", above=["ALPHA"])])
@ex(1, [item("fn", "fn_01")], [item("static", "S01", above=["ALPHA"]), item("fn", "fn_01")])
@ex(1, [item("type", "Ty01", above=["ALPHA"])], [item("type", "Ty01", above=["ALPHA"])])
@ex(1, [item("mod", "md01", inside=["ALPHA"])], [item("mod", "md01", inside=["ALPHA"])])
@ex(0, [item("impl", "Im01", methods=[item("const", "K02", above=["ALPHA"])])],
    [item("impl", "Im01", methods=[item("const", "K02", above=["ALPHA"])])])
@ex(1, [item("fn", "fn_01", body=(1, 2))], [item("fn", "fn_01", above=["ALPHA"], body=(1,))])
@ex(1, [item("fn", "fn_01")], [item("fn", "fn_01")], {"ZED-9": ("applied", None)})
@ex(1, {M.LIB: [ALPHA_FN, *REST]}, {M.XRS: [item("fn", "fn_01"), *REST]})
@ex(0, {M.LIB: [ALPHA_FN, *REST]}, {M.XRS: [item("fn", "fn_01"), *REST]}, APPLIED)
@ex(1, {M.LIB: [IMPL, *REST]}, {M.XRS: [IMPL_CHG, *REST]}, APPLIED)
@ex(1, {M.LIB: [ALPHA_FN, *REST]}, {M.LIB: REST, M.XRS: [item("fn", "fn_01"), *REST]})
@given(M.cases())
def test_items(case):
    exp = H.run_and_check(case)
    assert exp["exit"] == case.get("want_exit", exp["exit"]), f"model gives exit {exp['exit']} for a fixed case"


if __name__ == "__main__":
    test_items()
    print("ok")
