#!/usr/bin/env python3
"""trace.py <run>: the trace of one red run, only what changed in each step."""
import pathlib, re, sys

out = pathlib.Path(__file__).resolve().parents[3] / "target/1987/tlx" / (sys.argv[1] + ".out")
prev = {}
for m in re.finditer(r"(?ms)^State (\d+):? ?<?(\w+).*?$(.*?)(?=^State |\Z)", out.read_text()):
    cur = dict(re.findall(r"(?m)^\s*(?:/\\ )?(\w+) = (.*)$", m.group(3)))
    print(m.group(1), m.group(2), " ".join(f"{k}={v}" for k, v in sorted(cur.items()) if prev.get(k) != v)[:900])
    prev = cur
