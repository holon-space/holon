#!/usr/bin/env python3
"""Why a gate step was red in an earlier job: prints `by-time` when the time limit alone stopped its tests, else `other`.

Usage: scripts/gate-red-by-time.py <job log> <step name>

Hands the test output of the step's part of the log to `keystone-known-reds.sh --by-time`. Exit 1 without a word when
the log is gone or ends before the step's verdict.
"""
import re
import subprocess
import sys
import tempfile
from pathlib import Path

log, name = sys.argv[1:]
STAMP = r"\d{4}-\d\d-\d\dT[\d:]+Z "


def refuse(why):
    sys.exit(f"cannot tell why {name} was red: {why} ({log}). GATE_FULL=1 runs every step again.")


if not Path(log).exists():
    refuse("the job log is gone")
lines = open(log, errors="replace").readlines()
heads = [i for i, l in enumerate(lines) if re.fullmatch(rf"(?:{STAMP})?== landing \[\d+\]: {re.escape(name)} ==\n", l)]
if len(heads) != 1:
    refuse(f"the job log has {len(heads)} parts of the step")
# The step prints the classifier's report, which starts with one of the first two forms, behind the test output.
end = next((i for i in range(heads[0] + 1, len(lines))
            if re.match(rf"(?:{STAMP})?(?:=== \S+\.log ===$|\[known-reds\] |== landing \[)", lines[i])), None)
if end is None or "== landing [" in lines[end]:
    refuse("its part of the job log ends before the verdict")
with tempfile.NamedTemporaryFile("w", suffix=".log") as part:
    part.writelines(lines[heads[0]:end])
    part.flush()
    r = subprocess.run([Path(__file__).with_name("keystone-known-reds.sh"), "--by-time", part.name], stdout=subprocess.PIPE, text=True)
if r.returncode or r.stdout not in ("by-time\n", "other\n"):
    refuse(f"the classifier ends with exit {r.returncode} and the word {r.stdout!r}")
print(r.stdout, end="")
