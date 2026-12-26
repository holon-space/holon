#!/usr/bin/env python3
"""scripts/gate-run.py: one gate at a time, a folder per run, and no process left when a run has ended.

Run: `scripts/test-gate-run.py` (CASES=<n> draws n cases, default 12; SEED=<n> replays a run).
Each case starts a tree of stand-in processes: any of them can ignore the signals, lead a session of its own, or end
before its children. The run then ends in one of ENDS. A drawn case also has a set of TROUBLES, that hit what gate-run.py
itself needs, shortly before the end or at it, and pass a second later. For each case:
- while the run lives, a second start is refused with exit 75 and the number and start time of each living process, and
  its command does not run;
- when `start` or `cancel` returns, no process of the tree lives, and the exit code tells how the run ended; after a
  trouble it can be 71 instead;
- a process that the run did not start lives on, also when a record holds its number with another start time;
- the next start of the same gate runs, in another folder.
Fixed cases: one tree for each end, a process that no signal ends, a full disk in the middle of a run, a `ps` that never
comes back, and a record with reused numbers.
"""
import json
import os
import random
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

TOOL = Path(__file__).resolve().parent / "gate-run.py"
SAMPLE, GRACE = 0.3, 1
# Long, for a machine under load; only the end of a process that no signal reaches uses up its whole time.
END, END_SURVIVOR = 60, 5
WAIT = 90
# The tool with short times, END_SECONDS from the file `end`; no signal of it reaches the processes that the file
# `unkillable` names.
DRIVER = f"""
import importlib.util, os, sys
spec = importlib.util.spec_from_file_location("gate_run", {str(TOOL)!r})
tool = importlib.util.module_from_spec(spec)
spec.loader.exec_module(tool)
tool.SAMPLE_SECONDS, tool.GRACE_SECONDS, tool.END_SECONDS = {SAMPLE}, {GRACE}, float(open("end").read())
real = os.kill
def kill(pid, signum):
    if not os.path.exists("unkillable") or str(pid) not in open("unkillable").read().split():
        real(pid, signum)
os.kill = kill
sys.exit(tool.main())
"""
# One process of the tree. The root ends after the file `go` is there. A process that ends before its children outside the session of the run waits for the reading
# that holds them, because gate-run.py does not promise to see them otherwise.
NODE = """
import json, os, signal, subprocess, sys, time
node = json.loads(sys.argv[1])
if node["ignores"]:
    for signum in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(signum, signal.SIG_IGN)
children = [subprocess.Popen([sys.executable, "node.py", json.dumps(child)], start_new_session=child["session"])
            for child in node["children"]]
with open("pids", "a") as f:
    f.write(f"{os.getpid()}\\n")
while (node["exit"] is None or len(open("pids").read().split()) < node["wait_for"]
       or node["root"] and not os.path.exists("go")):
    time.sleep(0.02)
record = os.path.join(os.environ["GATE_RUN_DIR"], "processes.json")
while node["out"] and not {c.pid for c in children if c.poll() is None} <= {pid for pid, _ in json.load(open(record))["known"]}:
    time.sleep(0.02)
sys.exit(node["exit"])
"""
ENDS = ["ends itself", "cancel", "TERM to the front", "INT to the front", "HUP to the front", "KILL to the front's session"]
TROUBLES = ["reader of the output gone", "ps fails", "ps cannot start", "disk full"]
FAILED = 71


def node(*children, ignores=False, session=False, ends=None):
    """`ends`: the exit code with which it ends when the whole tree has started; None lets it live."""
    return {"ignores": ignores, "session": session, "exit": ends, "root": False, "children": list(children)}


def nodes(tree):
    return [tree] + [n for child in tree["children"] for n in nodes(child)]


def completed(tree, outside=False):
    """Sets what each process needs to know about the tree; `outside`: its parent is not in the session of the run."""
    total = len(nodes(tree))

    def visit(n, outside):
        outside = outside or n["session"]
        n["wait_for"], n["out"] = total, outside or any(child["session"] for child in n["children"])
        for child in n["children"]:
            visit(child, outside)

    visit(tree, outside)
    tree["root"] = True
    return tree


STUBBORN = node(node(ignores=True, session=True), ignores=True, session=True)
FIXED = {
    "ends itself": node(STUBBORN, node(node(), ends=0), ends=3),
    **{how: node(STUBBORN, node(node(ignores=True), ends=0), node(node(), session=True, ends=0)) for how in ENDS[1:]},
}


def alive(pid):
    state = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], stdout=subprocess.PIPE, universal_newlines=True).stdout.strip()
    return bool(state) and not state.startswith("Z")


def until(what, condition, seconds=WAIT):
    deadline = time.monotonic() + seconds
    while not condition():
        assert time.monotonic() < deadline, f"not in {seconds} s: {what}"
        time.sleep(0.03)


class World:
    def __init__(self, scratch):
        self.dir = Path(tempfile.mkdtemp(dir=scratch))
        (self.dir / "driver.py").write_text(DRIVER)
        (self.dir / "node.py").write_text(NODE)
        (self.dir / "end").write_text(str(END))
        # The front and its runner find only this `ps`.
        self.ps = self.dir / "path/ps"
        self.ps.parent.mkdir()
        self.ps.write_text(f'#!/bin/sh\n[ ! -e "{self.dir}/ps-fails" ] || exit 1\nexec {shutil.which("ps")} "$@"\n')
        self.ps.chmod(0o755)
        self.env = {**os.environ, "PATH": str(self.ps.parent)}
        self.reader = None
        self.bystander = subprocess.Popen(["sleep", "600"], start_new_session=True)
        self.bad = []

    def want(self, ok, text):
        if not ok:
            self.bad.append(text)

    def pids(self):
        path = self.dir / "pids"
        return [int(pid) for pid in path.read_text().split()] if path.exists() else []

    def living(self):
        return [pid for pid in self.pids() if alive(pid)]

    def start(self, tree, read=True):
        """`read`: the output goes to a file; else to a pipe that `trouble` closes."""
        if read:
            out = os.open(self.dir / "out", os.O_WRONLY | os.O_CREAT)
        else:
            self.reader, out = os.pipe()
        self.front = subprocess.Popen([sys.executable, "driver.py", "start", "g1", sys.executable, "node.py", json.dumps(tree)],
                                      cwd=self.dir, env=self.env, stdin=subprocess.DEVNULL, stdout=out,
                                      stderr=subprocess.STDOUT, start_new_session=True)
        os.close(out)

    def output(self):
        path = self.dir / "out"
        return path.read_text() if path.exists() else "(output without a reader)"

    def records(self):
        return list(self.dir.glob("target/gate-logs/runs/*/processes.json"))

    def whole(self, size, stay):
        """Waits until `size` processes started, `stay` of them live, and the record holds these."""
        until("the whole tree", lambda: len(self.pids()) == size and len(self.living()) == stay)
        record = self.records()[0]
        until("a record of the whole tree", lambda: set(self.living()) <= {pid for pid, _ in json.loads(record.read_text())["known"]})

    def begin(self, troubles):
        if "reader of the output gone" in troubles:
            os.close(self.reader)
        if "ps fails" in troubles:
            (self.dir / "ps-fails").touch()
        if "ps cannot start" in troubles:
            self.ps.rename(self.dir / "ps-away")
        if "disk full" in troubles:
            # A write through the link fails: /dev/full on Linux, no such device on macOS.
            self.full = self.records()[0].with_name("processes.json.new")
            until("the link to a full disk", self.link)

    def link(self):
        try:
            self.full.symlink_to("/dev/full")
        except FileExistsError:  # the runner writes the record just now
            return False
        return True

    def pass_by(self, troubles):
        if "ps fails" in troubles:
            (self.dir / "ps-fails").unlink()
        if "ps cannot start" in troubles:
            (self.dir / "ps-away").rename(self.ps)
        if "disk full" in troubles:
            self.full.unlink()

    def tool(self, *args, env=None):
        done = subprocess.run([sys.executable, "driver.py", *args], cwd=self.dir, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                              stderr=subprocess.STDOUT, universal_newlines=True, timeout=WAIT)
        return done.returncode, done.stdout

    def second(self, gate="g2"):
        """A start of `gate`: (exit, text, the folder in which its command ran or None)."""
        (self.dir / "second").unlink(missing_ok=True)
        rc, text = self.tool("start", gate, "sh", "-c", 'echo "$GATE_RUN_DIR" >second')
        path = self.dir / "second"
        return rc, text, path.read_text().strip() if path.exists() else None

    def refused(self, living):
        rc, text, ran = self.second()
        named = {int(pid) for pid in re.findall(r"pid (\d+), started \d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ: ", text)}
        self.want(rc == 75 and ran is None, f"a second start beside a living run: exit {rc}, its command ran in {ran}")
        self.want(set(living) <= named, f"the refusal names {sorted(named)}, want all of {sorted(living)}")

    def ended(self, when):
        """No process of the run is left, the bystander lives, and the next start of the gate runs in a new folder."""
        left = self.living()
        self.want(not left, f"{len(left)} of {len(self.pids())} processes live after {when}")
        self.want(alive(self.bystander.pid), "a process that the run did not start was ended")
        rc, text, ran = self.second("g1")
        self.want(rc == 0 and ran is not None, f"the next start: exit {rc}: {text}")
        folders = [p for p in (self.dir / "target/gate-logs/runs").iterdir() if p.is_dir()]
        self.want(ran in map(str, map(Path.resolve, folders)) and len(folders) == 2, f"folder {ran} of the next run, all: {folders}")

    def sweep(self):
        for pid in self.living():
            os.kill(pid, signal.SIGKILL)
        self.bystander.kill()
        self.bystander.wait()
        if self.front.poll() is None:
            os.killpg(self.front.pid, signal.SIGKILL)
            self.front.wait()


def problems(world, tree, how, troubles=(), pause=0):
    tree = completed(json.loads(json.dumps(tree)))
    size, stay = len(nodes(tree)), sum(n["exit"] is None for n in nodes(tree))
    if how == "ends itself" and not troubles:
        (world.dir / "go").touch()
    world.start(tree, "reader of the output gone" not in troubles)
    if troubles or how != "ends itself":
        world.whole(size, stay + (how == "ends itself"))
        world.refused(world.living())
    world.begin(troubles)
    time.sleep(pause)
    later = threading.Timer(1, world.pass_by, (troubles,))
    later.start()
    if how == "ends itself":
        (world.dir / "go").touch()
        want = tree["exit"]
    elif how == "cancel":
        rc, text = world.tool("cancel", "g1", env=world.env)
        world.want(rc == 0, f"cancel: exit {rc}: {text}")
        world.want(not world.living(), "processes live when cancel returns")
        want = 143
    elif how == "KILL to the front's session":
        if world.front.poll() is None:
            os.killpg(world.front.pid, signal.SIGKILL)
        until("the end of the tree", lambda: not world.living())
        # The runner removes its record after the last process.
        until("the end of the run", lambda: not world.records())
        want = -9
    else:
        signum = getattr(signal, "SIG" + how.split()[0])
        world.front.send_signal(signum)
        want = 128 + signum
    rc = world.front.wait(timeout=WAIT)
    left = world.living()
    world.want(not left, f"{len(left)} of {size} processes live when start returns")
    later.join()
    world.want(rc == want or troubles and rc == FAILED, f"start: exit {rc}, want {want}: {world.output()}")
    world.want(len(world.pids()) == size, f"{len(world.pids())} of {size} processes started")
    world.ended(how)


def survivor(world, how):
    """A process that no signal of the tool ends: each end says so, and the next start is refused until it is gone."""
    (world.dir / "end").write_text(str(END_SURVIVOR))
    world.start(completed(node(node(session=True), ends=0 if how == "ends itself" else None)))
    world.whole(2, 2)
    child = max(world.pids(), key=lambda pid: os.getsid(pid) == pid)
    (world.dir / "unkillable").write_text(str(child))
    if how == "ends itself":
        (world.dir / "go").touch()
    else:
        world.front.send_signal(signal.SIGTERM)
    rc, text = world.front.wait(timeout=WAIT), world.output()
    world.want(rc == 70 and f"pid {child}, started" in text, f"start: exit {rc}, want 70 with the number {child}: {text}")
    world.want(world.living() == [child], f"living: {world.living()}, want {child}")
    world.refused([child])
    rc, text = world.tool("cancel", "g1")
    world.want(rc == 1 and f"pid {child}, started" in text, f"cancel: exit {rc}, want 1 with the number {child}: {text}")
    (world.dir / "unkillable").unlink()
    (world.dir / "end").write_text(str(END))
    rc, text = world.tool("cancel", "g1")
    world.want(rc == 0, f"cancel: exit {rc}: {text}")
    world.ended("the second cancel")


def failed(world):
    """The runner fails while the gate still works: the gate ends, and is red."""
    world.start(completed(node(STUBBORN, ends=0)))
    world.whole(3, 3)
    world.begin(["disk full"])
    rc = world.front.wait(timeout=WAIT)
    world.pass_by(["disk full"])
    world.want(rc == FAILED and "the runner failed" in world.output(), f"start: exit {rc}, want {FAILED}: {world.output()}")
    world.ended("a full disk")


def blind(world):
    """`ps` never comes back: what shares the runner's session ends, and the rest keeps the next start away."""
    (world.dir / "end").write_text(str(END_SURVIVOR))
    world.start(completed(node(node(ignores=True), node(session=True))))
    world.whole(3, 3)
    child = max(world.pids(), key=lambda pid: os.getsid(pid) == pid)
    world.begin(["ps cannot start"])
    world.front.send_signal(signal.SIGTERM)
    rc = world.front.wait(timeout=WAIT)
    world.want(rc == 70, f"start: exit {rc}, want 70: {world.output()}")
    world.want(world.living() == [child], f"living: {world.living()}, want {child}")
    world.pass_by(["ps cannot start"])
    (world.dir / "end").write_text(str(END))
    world.refused([child])
    rc, text = world.tool("cancel", "g1")
    world.want(rc == 0, f"cancel: exit {rc}: {text}")
    world.ended("cancel")


def reused(world, verb):
    """The numbers of an ended run name another process now."""
    world.front = world.bystander
    folder = world.dir / "target/gate-logs/runs/g1-old"
    folder.mkdir(parents=True)
    then = int(time.time()) - 1000
    pid = world.bystander.pid
    (folder / "processes.json").write_text(json.dumps({"gate": "g1", "runner": [pid, then], "known": [[pid, then]]}))
    if verb == "cancel":
        rc, text = world.tool("cancel", "g1")
        world.want(rc == 0, f"cancel: exit {rc}: {text}")
    world.ended(verb)


def draw(rng):
    how = rng.choice(ENDS)

    def one(depth):
        count = rng.randrange(3) if depth else 0
        return node(*(one(depth - 1) for _ in range(count)), ignores=rng.random() < 0.4, session=rng.random() < 0.4,
                    ends=0 if rng.random() < 0.3 else None)

    tree = node(*(one(2) for _ in range(rng.randrange(1, 4))), ignores=rng.random() < 0.4,
                ends=rng.randrange(4) if how == "ends itself" else None)
    troubles = [trouble for trouble in TROUBLES if rng.random() < 0.3]
    return tree, how, troubles, rng.choice([0, 3 * SAMPLE]) if troubles else 0


def main():
    seed = int(os.environ.get("SEED", random.randrange(2**32)))
    rng = random.Random(seed)
    print(f"SEED={seed}")
    cases = [(f"{how}, fixed tree", problems, (FIXED[how], how)) for how in ENDS]
    cases += [(f"a process that no signal ends, {how}", survivor, (how,)) for how in ("TERM to the front", "ends itself")]
    cases += [("a full disk in the middle of a run", failed, ()), ("no ps from the end on", blind, ())]
    cases += [(f"reused numbers, {verb}", reused, (verb,)) for verb in ("start", "cancel")]
    drawn = [draw(rng) for _ in range(int(os.environ.get("CASES", "12")))]
    cases += [(f"{how}, tree {json.dumps(tree)}, {', '.join(troubles) or 'no trouble'}, {pause} s before", problems,
               (tree, how, troubles, pause)) for tree, how, troubles, pause in drawn]
    failures = 0
    with tempfile.TemporaryDirectory() as scratch:
        for what, check, args in cases:
            world = World(scratch)
            try:
                check(world, *args)
            except (AssertionError, subprocess.TimeoutExpired) as e:
                world.bad.append(f"{type(e).__name__}: {e}")
            finally:
                world.sweep()
            print(f"{'FAIL' if world.bad else 'ok'}: {what}" + "".join(f"\n  {b}" for b in world.bad), flush=True)
            failures += len(world.bad)
    print(f"test-gate-run: {failures} failure(s) (SEED={seed})")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
