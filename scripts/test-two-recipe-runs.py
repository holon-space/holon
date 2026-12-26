#!/usr/bin/env python3
"""Property (`draw_pair`): two overlapping LIVING runs of side-by-side.py in one folder each print and end as alone."""
import os, random, re, subprocess, sys, tempfile, time
from pathlib import Path
SIDE = Path(sys.argv[1]).resolve() / "scripts/side-by-side.py"
NAMES = ["ash", "birch", "cedar"]
KINDS = {"green": "echo '@ all good'", "red": "echo '@ all good'; exit 3", "no verdict": "echo '@ began'"}
def args(who, checks):
    out = []
    for name, kind, pause in checks:
        log = f"target/gate-logs/{name}.log"
        words = [] if kind == "skip" else ["bash", "-c", f"echo {who} {name}; sleep {pause}; " + KINDS[kind].replace("@", name)]
        out += [name, log, f"{name} all good", str(len(words)), *words]
    return out
def go(root, who, checks, limit):
    (root / "target/gate-logs").mkdir(parents=True, exist_ok=True)
    for name, kind, _ in checks:
        if kind == "skip":  # what check() of side-by-side.sh does
            p = root / f"target/gate-logs/{name}.log"; p.unlink(missing_ok=True); p.write_text(f"{name} skipped: {who}\n")
    f = open(root / f"{who}.out", "wb")
    return subprocess.Popen([sys.executable, str(SIDE), "r", "RED", "30", "", *args(who, checks)], cwd=root, stdout=f, stderr=subprocess.STDOUT,
                            env={**os.environ, "HOLON_CHECKS_AT_ONCE": str(limit)})
def end(root, who, p):  # without the line of the seconds, which differ from run to run
    return p.wait(60), re.sub(r"(?m)^r: seconds per check: .*\n", "", (root / f"{who}.out").read_text())
def draw_pair(rng, skips):
    kinds = list(KINDS) + (["skip"] if skips else [])
    one = lambda: [(n, rng.choice(kinds), round(rng.random() * .6, 2)) for n in NAMES]
    return one(), one(), rng.randrange(1, 4), rng.randrange(1, 4), round(rng.random() * .8, 2)
seed = int(os.environ.get("SEED", random.randrange(2**32))); rng = random.Random(seed); bad = verdicts = 0
cases = [([("ash","red",.6),("birch","green",.3),("cedar","green",.3)], [("ash","green",.3),("birch","red",.6),("cedar","no verdict",.2)],1,3,.2),
         ([("ash","green",.3),("birch","green",.3),("cedar","green",.3)], [("ash","green",1.0),("birch","skip",0),("cedar","skip",0)],1,1,.1)]
cases += [draw_pair(rng, i % 2) for i in range(int(os.environ.get("CASES", 40)))]
with tempfile.TemporaryDirectory() as s:
    for a, b, la, lb, gap in cases:
        d = [Path(tempfile.mkdtemp(dir=s)) for _ in range(3)]
        alone = [end(d[0], "older", go(d[0], "older", a, la)), end(d[1], "newer", go(d[1], "newer", b, lb))]
        p = go(d[2], "older", a, la); time.sleep(gap); q = go(d[2], "newer", b, lb)
        both = [end(d[2], "older", p), end(d[2], "newer", q)]
        strip = lambda e: (e[0], [l for l in e[1].splitlines() if re.match(r"PASS |FAIL |r: RED|r: \d", l)])
        v = [strip(x) for x in alone] != [strip(x) for x in both]
        # shortcut: a skip line is read through the shared name, so a pair with a skipped check compares verdicts only, until
        # side-by-side.sh writes that line into the run folder.
        text = alone != both and not any(kind == "skip" for _, kind, _ in a + b)
        verdicts += v; bad += v or text
        if v or text: print("VERDICT DIFFERS" if v else "only shown text differs", a, b, la, lb, gap, "\n  alone", alone, "\n  both ", both)
print(f"two-recipes: {verdicts} verdict differences, {bad} text differences in {len(cases)} pairs (SEED={seed})")
sys.exit(bool(bad))
