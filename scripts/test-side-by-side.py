#!/usr/bin/python3
"""The gate recipes give the same names and verdicts however many of their checks run at once.

Run: `scripts/test-side-by-side.py` (CASES=<n> draws n cases, default 12; SEED=<n> replays a run).
Each case takes the real text of a recipe, puts 1 to 6 stand-in checks in the place of its check lines and runs it with
limit 1 and with a limit from 2 to 4. For each run:
- one `PASS <name>` or `FAIL <name> (exit N)` line per check, in list order; the recipe fails iff a check is red, and then
  names every red check in one line;
- one line gives the seconds of every check;
- a check is red when its exit is not 0, when a signal ends it, when it passes its time limit, or when it exits 0 and its
  last line is not its verdict line;
- so also when checks of an earlier run in the same folder live on and write their last line as the new ones end;
- each log, and its place in the recipe's output, holds that check's whole output and no other's;
- at most `limit` checks run at the same time, and never two of one row.
EXAMPLES holds one case per behaviour, two checks that need each other to run, two red checks, and the check lines that
bash can lose.
A check of cargo-free-checks that calls any cargo subcommand but `fmt` is red and its log names the call, also when the
check drops the failure; `fmt`, the function model_checking and the checks of gate-arch reach the cargo behind it.
A recipe that gets INT, TERM or HUP ends red, and no process of its checks is left; so also when `ps` fails then, or when
the output has no reader.
"""
import os
import random
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
RECIPES = ("cargo-free-checks", "gate-arch")
RUN_SECONDS = 40
CHECK_SECONDS = 3
VERDICT = re.compile(r"(?:PASS [a-z-]+|FAIL [a-z-]+ \(exit \d+\))")
NAMES = ["ash", "birch", "cedar", "elm", "fir", "hazel"]
LONG = 40000
# behaviour -> (what the stand-in does after its start line, the output of that, the exit in its verdict or None for PASS).
# `@` stands for the check's name; `@ all good` is the verdict line.
BEHAVIOURS = {
    "green": ("echo '@ all good'", "@ all good\n", None),
    "blank lines at the end": ("printf '@ all good\\n\\n \\n'", "@ all good\n\n \n", None),
    "no line end": ("printf '@ all good'", "@ all good", None),
    "very long": (f"yes '@ line' | head -n {LONG}; printf '@ \\377\\n'; echo '@ all good'",
                  "@ line\n" * LONG + "@ \udcff\n@ all good\n", None),
    "exit 1": ("echo '@ all good'; exit 1", "@ all good\n", 1),
    "exit 77": ("echo '@ broke' >&2; exit 77", "@ broke\n", 77),
    "killed": ("echo '@ all good'; kill -KILL $$", "@ all good\n", 137),
    "no output": ("exit 0", "", 0),
    "verdict line missing": ("echo '@ began'", "@ began\n", 0),
    "verdict line not last": ("echo '@ all good'; echo '@ began again'", "@ all good\n@ began again\n", 0),
    "verdict line inside another": ("echo 'not @ all good'", "not @ all good\n", 0),
    "leaves a process": ("sleep 600 & echo $! >>pids; echo '@ all good'", "@ all good\n", None),
    "hangs": ("sleep 600 & echo $! >>pids; wait", "", 124),
}
SILENT = {"no output"}
# How a check line can stand in a recipe so that bash does not see its red or does not run it.
LOST = ["( {} ) || true", "if false; then {}; fi"]

OLD_LAST_LINES = ["@ all good", "@ broke"]
# (what the new check does, the last line of the old one)
OLD_RUNS = [("green", "@ broke"), ("verdict line missing", "@ all good"), ("exit 1", "@ all good")]

# Each stop lasts until the checks that ignore signals are killed, so the pairs are not crossed.
STOPS = [("cargo-free-checks", "INT to the group", 1), ("cargo-free-checks", "TERM to just", 3),
         ("gate-arch", "TERM to just", 1), ("gate-arch", "INT to the group", 3),
         ("cargo-free-checks", "HUP to the helper", 2)]
# (how many calls of `ps` in the recipe work before each one fails, whether the output has a reader)
PS_FAILS = [(0, True), (1, True), (0, False)]


def stand_in(name, behaviour, pause):
    start = "" if behaviour in SILENT else f"echo '{name} starts'\n"
    if behaviour.startswith("meets "):
        body = (f"touch met-{name}; for _ in $(seq 50); do [ ! -e met-{behaviour[6:]} ] || {{ echo '{name} all good'; exit 0; }}; "
                "sleep 0.1; done; exit 1")
    elif behaviour == "ignores signals":
        body = "trap '' INT TERM; echo $$ >>pids; sleep 600 & echo $! >>pids; while :; do sleep 0.1; done"
    else:
        body = BEHAVIOURS[behaviour][0].replace("@", name)
    return (f"#!/bin/bash\necho $$ >>pids\necho 'start {name}' >>events\n{start}sleep {pause}\n"
            f"echo 'end {name}' >>events\n{body}\n")


def expected(name, behaviour):
    """(the check's whole output, its verdict line)"""
    if behaviour.startswith("meets "):
        return f"{name} starts\n{name} all good\n", f"PASS {name}"
    _, out, rc = BEHAVIOURS[behaviour]
    start = "" if behaviour in SILENT else f"{name} starts\n"
    return start + out.replace("@", name), f"PASS {name}" if rc is None else f"FAIL {name} (exit {rc})"


def recipe_text(recipe, lines, seconds):
    """The recipe with `lines` in the place of its check lines and `seconds` as the time limit; the text around them is the real one."""
    text = subprocess.run(["just", "--show", recipe], cwd=REPO, check=True, stdout=subprocess.PIPE, universal_newlines=True).stdout
    rows = text.splitlines()
    first = next(i for i, row in enumerate(rows) if re.match(r" *check (tree|scoped|script) ", row))
    tail = next(i for i, row in enumerate(rows) if row.strip().startswith("run_checks "))
    assert first < tail, f"{recipe}: no check line before its end"
    head = [row for row in rows[:first] if not row.strip().startswith("row ")]
    return "\n".join(head + ["    " + line for line in lines] + [f"{rows[tail]} {seconds}"] + rows[tail + 1:]) + "\n"


def check_line(name):
    return f"check script {name} target/gate-logs/{name}.log '{name} * good' ./{name}"


class Run:
    def __init__(self, scratch, recipe, checks, limit, form="{}", seconds=CHECK_SECONDS, extra=(), old=None,
                 ps_works=None, reader=True):
        """`old`: check -> last line that this check of an earlier, killed run writes when the new check has written all.
        `ps_works`, `reader`: as in PS_FAILS; None: every `ps` works."""
        self.dir = Path(tempfile.mkdtemp(dir=scratch))
        (self.dir / "scripts").symlink_to(REPO / "scripts")
        self.old = old or {}
        if self.old:
            self.start_old_run(recipe)
        for name, behaviour, pause in checks:
            if name in self.old:
                self.put(f"{name}-new", stand_in(name, behaviour, pause))
                self.put(name, f"#!/bin/bash\n./{name}-new; rc=$?\ntouch ended-{name}\n"
                               f"until [ -e old-wrote-{name} ]; do sleep 0.01; done\nexit $rc\n")
            else:
                self.put(name, stand_in(name, behaviour, pause))
        (self.dir / "justfile").write_text(
            recipe_text(recipe, [*extra, form.format(check_line(checks[0][0]))] + [check_line(c[0]) for c in checks[1:]], seconds))
        env = {**os.environ, "HOLON_CHECKS_AT_ONCE": str(limit)}
        if ps_works is not None:
            (self.dir / "bin").mkdir()
            self.put("bin/ps", f"#!/bin/sh\necho call >>'{self.dir}/ps-calls'\n"
                               f"[ $(wc -l <'{self.dir}/ps-calls') -le {ps_works} ] || exit 1\nexec {shutil.which('ps')} \"$@\"\n")
            env["PATH"] = f"{self.dir / 'bin'}:{env['PATH']}"
        self.out = self.dir / "out"
        if not reader:
            read, write = os.pipe()
            os.close(read)
        with open(self.out, "wb") if reader else os.fdopen(write, "wb") as out:
            self.proc = subprocess.Popen(["just", recipe], cwd=self.dir, env=env, stdin=subprocess.DEVNULL, stdout=out,
                                         stderr=subprocess.STDOUT, start_new_session=True)

    def put(self, name, text):
        """A new file each time: bash reads a running script from its file."""
        path = self.dir / name
        path.unlink(missing_ok=True)
        path.write_text(text)
        path.chmod(0o755)

    def start_old_run(self, recipe):
        """Runs the recipe until each check has begun, then kills all of it but the checks."""
        for name, last in self.old.items():
            self.put(name, f"#!/bin/bash\necho $$ >>old-pids\nyes '{name} of the old run' | head -n 200\ntouch old-began-{name}\n"
                           f"until [ -e ended-{name} ]; do sleep 0.01; done\necho '{last}'\ntouch old-wrote-{name}\n"
                           f"while :; do echo '{last}'; sleep 0.01; done\n")
        (self.dir / "justfile").write_text(recipe_text(recipe, [check_line(name) for name in self.old], 600))
        old = subprocess.Popen(["just", recipe], cwd=self.dir, env={**os.environ, "HOLON_CHECKS_AT_ONCE": str(len(self.old))},
                               stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, start_new_session=True)
        deadline = time.monotonic() + RUN_SECONDS
        while not all((self.dir / f"old-began-{name}").exists() for name in self.old):
            assert time.monotonic() < deadline and old.poll() is None, "the checks of the old run did not begin"
            time.sleep(0.02)
        os.killpg(old.pid, signal.SIGKILL)
        old.wait()

    def end_old_run(self):
        """How many checks of the old run lived until now."""
        lived = [int(pid) for pid in self.text("old-pids").split() if alive(pid)]
        for pid in lived:
            os.kill(pid, signal.SIGKILL)
        return len(lived)

    def text(self, rel):
        path = self.dir / rel
        return path.read_text(errors="surrogateescape") if path.exists() else ""

    def pids(self):
        return [int(pid) for pid in self.text("pids").split()]

    def left(self):
        if any(alive(pid) for pid in self.pids()):
            time.sleep(0.5)  # a process that got its end signal may need a moment to leave the process table
        return [pid for pid in self.pids() if alive(pid)]

    def wait(self, seconds):
        """The exit code, or None when the recipe did not end; then its processes are ended here."""
        try:
            return self.proc.wait(timeout=seconds)
        except subprocess.TimeoutExpired:
            return None

    def sweep(self):
        for pid in self.left():
            os.kill(pid, signal.SIGKILL)
        try:
            os.killpg(self.proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        self.proc.wait()


def alive(pid):
    state = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], stdout=subprocess.PIPE, universal_newlines=True).stdout.strip()
    return bool(state) and not state.startswith("Z")


def most_at_once(events, names):
    now = most = 0
    for what, name in (event.split() for event in events.splitlines()):
        now += 0 if name not in names else 1 if what == "start" else -1
        most = max(most, now)
    return most


def problems(scratch, recipe, checks, limit, row=(), old=None):
    """`row` names checks that must not run at the same time; `old` as in Run."""
    run = Run(scratch, recipe, checks, limit, extra=["row " + " ".join(row)] if row else [], old=old)
    rc = run.wait(RUN_SECONDS)
    old_lived = run.end_old_run()
    left = run.left()
    run.sweep()
    bad = []
    if old_lived != len(run.old):
        bad.append(f"{old_lived} checks of the old run lived until the end of the new one, want {len(run.old)}")
    if rc is None:
        return [f"the recipe did not end in {RUN_SECONDS} s; its last line: {run.text('out').splitlines()[-1:]}"]
    if left:
        bad.append(f"{len(left)} process(es) of the checks outlive the recipe")
    want = {name: expected(name, behaviour) for name, behaviour, _ in checks}
    verdicts = [verdict for _, verdict in want.values()]
    lines = run.text("out").splitlines()
    got = [line for line in lines if VERDICT.fullmatch(line)]
    if got != verdicts:
        bad.append(f"verdict lines {got}, want {verdicts}")
    if (rc != 0) != any(v.startswith("FAIL") for v in verdicts):
        bad.append(f"exit {rc} with the verdicts {verdicts}")
    red = " ".join(name for name, (_, verdict) in want.items() if verdict.startswith("FAIL"))
    if red and not any(re.fullmatch(f"{recipe}: red \\w+: {red}", line) for line in lines):
        bad.append(f"no line names all red checks: {red}")
    times = [line.partition(": seconds per check: ")[2] for line in lines if line.startswith(f"{recipe}: seconds per check: ")]
    timed = sorted(entry.split()[0] for line in times for entry in line.split(", "))
    if len(times) != 1 or timed != sorted(want):
        bad.append(f"the seconds per check are {times}, want one line with {sorted(want)}")
    printed = [line for line in lines if re.match(rf"(not )?({'|'.join(want)}) ", line)]
    whole = [line for out, _ in want.values() for line in out.splitlines() if line.strip()]
    if printed != whole:
        bad.append(f"the recipe's output holds {len(printed)} lines of its checks, want {len(whole)} in list order")
    for name, (out, _) in want.items():
        if not run.text(f"target/gate-logs/{name}.log").startswith(out):
            bad.append(f"the log of {name} does not hold its whole output")
        others = [n for n in want if n != name and f"{n} " in run.text(f"target/gate-logs/{name}.log")]
        if others:
            bad.append(f"the log of {name} holds lines of {others}")
    if most_at_once(run.text("events"), want) > limit:
        bad.append(f"{most_at_once(run.text('events'), want)} checks at once")
    if row and most_at_once(run.text("events"), row) > 1:
        bad.append(f"checks of the row {row} ran at the same time")
    return bad


def lost_problems(scratch, recipe, form):
    """A red check whose line bash can lose, before a green one: the recipe is red and names it."""
    run = Run(scratch, recipe, [("ash", "exit 1", 0), ("birch", "green", 0)], 2, form)
    rc = run.wait(RUN_SECONDS)
    run.sweep()
    if rc in (0, None) or not re.search(r"\bash\b", run.text("out")):
        return [f"exit {rc}, the red check ash is lost: {run.text('out').splitlines()}"]
    return []


def stop_problems(scratch, recipe, how, limit, ps_works=None, reader=True):
    run = Run(scratch, recipe, [(name, "ignores signals", 0) for name in NAMES[:4]], limit, seconds=600, ps_works=ps_works, reader=reader)
    started = time.monotonic()
    while run.text("events").count("end ") < limit and time.monotonic() - started < 20:
        time.sleep(0.05)
    count = run.text("events").count("end ")
    time.sleep(0.3)
    if how == "INT to the group":
        os.killpg(run.proc.pid, signal.SIGINT)
    elif how == "TERM to just":
        os.kill(run.proc.pid, signal.SIGTERM)
    else:  # each check leads its own group, and the helper is its parent
        helper = subprocess.run(["ps", "-o", "ppid=", "-p", str(os.getpgid(run.pids()[0]))], check=True, stdout=subprocess.PIPE).stdout
        os.kill(int(helper), signal.SIGHUP)
    rc = run.wait(15)
    left = run.left()
    run.sweep()
    bad = []
    if count != limit:
        bad.append(f"{count} checks ran at once before the stop, want {limit}")
    if rc in (0, None):
        bad.append(f"exit {rc} after the stop")
    if left:
        bad.append(f"{len(left)} process(es) of the checks are left")
    if ps_works is not None and not run.text("ps-calls"):
        bad.append("the recipe called no `ps`")
    if ps_works is not None and reader and not re.search(r"'ps'.* returned non-zero", run.text("out")):
        bad.append(f"the error of `ps` is not printed: {run.text('out').splitlines()}")
    return bad


# The longest green run of the step model-checking that a step log holds: 248 model checks one after the other, none cached.
LONGEST_MODEL_CHECK = 7271
CLOCK = 1000  # one second of the test stands for this many


def draw_model_check_seconds(rng):
    """How long the model checks of a diff take: from all cached to none cached."""
    return rng.randrange(1, LONGEST_MODEL_CHECK + 1)


def long_check_problems(scratch, seconds):
    """The recipe's own line and function of model-checking, with a run.py that is green after `seconds` of a fast clock."""
    recipe = "cargo-free-checks"
    folder = Path(tempfile.mkdtemp(dir=scratch))
    text = subprocess.run(["just", "--show", recipe], cwd=REPO, check=True, stdout=subprocess.PIPE, universal_newlines=True).stdout
    line = next(row.strip() for row in text.splitlines() if re.match(r" *check \w+ model-checking ", row))
    (folder / "justfile").write_text(recipe_text(recipe, [line], ""))
    (folder / "scripts").symlink_to(REPO / "scripts")
    tool = folder / "docs/Testing/ModelChecking/run.py"
    tool.parent.mkdir(parents=True)
    tool.write_text(f"import time\ntime.sleep({seconds / CLOCK})\nprint('numbers: stand-in')\n")
    (folder / "clock").mkdir()
    (folder / "clock/sitecustomize.py").write_text(f"import time\nreal = time.monotonic\ntime.monotonic = lambda: real() * {CLOCK}\n")
    (folder / "changed").write_text("docs/a.md\n")
    done = subprocess.run(["just", recipe], cwd=folder, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                          universal_newlines=True, timeout=RUN_SECONDS,
                          env={**os.environ, "PYTHONPATH": str(folder / "clock"), "MODEL_CHECK_CHANGED": str(folder / "changed")})
    if done.returncode or "PASS model-checking" not in done.stdout.splitlines():
        return [f"a green check of {seconds} s: exit {done.returncode}: {done.stdout.splitlines()}"]
    return []


def cargo_problems(scratch, recipe, words, drops, model_checking):
    """One check that calls `cargo <words>` between two green ones, or model_checking whose run.py does it."""
    with tempfile.TemporaryDirectory(dir=scratch) as folder:
        folder = Path(folder)
        (folder / "bin").mkdir()
        (folder / "docs/Testing/ModelChecking").mkdir(parents=True)
        (folder / "scripts").symlink_to(REPO / "scripts")
        call = f"nice cargo {words}" + (" || true" if drops else " || exit 1")
        files = {"bin/cargo": f"echo \"cargo $*\" >>'{folder}/reached'", "ash": "echo 'ash all good'", "birch": f"{call}\necho 'birch all good'",
                 "cedar": "echo 'cedar all good'"}
        for name, text in files.items():
            (folder / name).write_text(f"#!/bin/bash\n{text}\n")
            (folder / name).chmod(0o755)
        (folder / "docs/Testing/ModelChecking/run.py").write_text(
            f"import subprocess\nsubprocess.run({['nice', 'cargo', *words.split()]}, check=True)\nprint('birch all good')\n")
        lines = [check_line(name) for name in ("ash", "birch", "cedar")]
        if model_checking:
            lines[1] = lines[1].replace("./birch", "model_checking")
        (folder / "justfile").write_text(recipe_text(recipe, lines, RUN_SECONDS))
        env = {**os.environ, "PATH": f"{folder / 'bin'}:{os.environ['PATH']}", "MODEL_CHECK_CHANGED": "/dev/null"}
        done = subprocess.run(["just", recipe], cwd=folder, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                              universal_newlines=True)
        reached = (folder / "reached").read_text().splitlines() if (folder / "reached").exists() else []
        log = (folder / "target/gate-logs/birch.log").read_text()
    call = f"cargo {words}".strip()
    refused = recipe == "cargo-free-checks" and words.split()[:1] != ["fmt"] and not model_checking
    verdicts = [line for line in done.stdout.splitlines() if VERDICT.fullmatch(line)]
    bad = []
    if len(verdicts) != 3 or [v.startswith("PASS") for v in verdicts] != [True, not refused, True] or (done.returncode != 0) != refused:
        bad.append(f"exit {done.returncode}, verdicts {verdicts}, want birch {'red' if refused else 'green'}:\n{done.stdout[-1500:]}")
    if [line.strip() for line in reached] != ([] if refused else [call]):
        bad.append(f"the cargo behind it got {reached}")
    if refused and not re.search(rf"^{recipe}: birch calls {re.escape(call)}$", log, re.M):
        bad.append(f"the log of birch does not name the call: {log}")
    return bad


def draw(rng):
    kinds = [b for b in BEHAVIOURS if b != "hangs"]
    count = rng.randrange(1, 7)
    checks = [(name, rng.choice(kinds), round(rng.random() / 5, 2)) for name in rng.sample(NAMES, count)]
    names = [name for name, _, _ in checks]
    row = rng.sample(names, rng.randrange(count + 1))
    old = {name: rng.choice(OLD_LAST_LINES).replace("@", name) for name in names if rng.random() < 0.3}
    return rng.choice(RECIPES), checks, rng.randrange(2, 5), row, old


def main():
    seed = int(os.environ.get("SEED", random.randrange(2**32)))
    rng = random.Random(seed)
    print(f"SEED={seed}")
    failures = []

    def report(what, bad):
        print(f"{'FAIL' if bad else 'ok'}: {what}" + "".join(f"\n  {b}" for b in bad), flush=True)
        failures.extend(bad)

    with tempfile.TemporaryDirectory() as scratch:
        for recipe in RECIPES:
            for behaviour in BEHAVIOURS:
                checks = [("ash", "green", 0.2), ("birch", behaviour, 0), ("cedar", "green", 0)]
                report(f"{recipe}, `{behaviour}` between two green checks, limit 3", problems(scratch, recipe, checks, 3))
            report(f"{recipe}, two checks that need each other, limit 2",
                   problems(scratch, recipe, [("ash", "meets birch", 0), ("birch", "meets ash", 0)], 2))
            report(f"{recipe}, a row of two checks beside a third one, limit 3",
                   problems(scratch, recipe, [(name, "green", 0.3) for name in NAMES[:3]], 3, NAMES[:2]))
            report(f"{recipe}, two red checks around a green one, limit 3",
                   problems(scratch, recipe, [("ash", "exit 1", 0), ("birch", "green", 0), ("cedar", "exit 77", 0)], 3))
            for behaviour, last in OLD_RUNS:
                report(f"{recipe}, `{behaviour}` while the same check of an old run ends with `{last}`",
                       problems(scratch, recipe, [("ash", behaviour, 0), ("birch", "green", 0)], 2, old={"ash": last.replace("@", "ash")}))
            for form in LOST:
                report(f"{recipe}, `{form.format('check ...')}`", lost_problems(scratch, recipe, form))
        for recipe, how, limit in STOPS:
            report(f"{recipe}, {how}, limit {limit}", stop_problems(scratch, recipe, how, limit))
        for ps_works, reader in PS_FAILS:
            report(f"gate-arch, TERM to just, `ps` fails after {ps_works} calls, {'a' if reader else 'no'} reader of the output",
                   stop_problems(scratch, "gate-arch", "TERM to just", 3, ps_works, reader))
        calls = [("build", False), ("metadata --no-deps", False), ("metadata --no-deps", True), ("", True), ("fmt --all", False)]
        calls += [(" ".join(rng.sample(["fmt", "build", "metadata", "test", "+nightly", "--locked", "fmtx"], rng.randint(1, 3))), rng.random() < 0.5)
                  for _ in range(4)]
        for words, drops in calls:
            for recipe, model_checking in (("cargo-free-checks", False), ("cargo-free-checks", True), ("gate-arch", False)):
                report(f"{recipe}, {'model_checking' if model_checking else 'a check'} calls `cargo {words}`{', drops its failure' * drops}",
                       cargo_problems(scratch, recipe, words, drops, model_checking))
        for seconds in [LONGEST_MODEL_CHECK, 1] + [draw_model_check_seconds(rng) for _ in range(4)]:
            report(f"model checks that take {seconds} s", long_check_problems(scratch, seconds))
        for _ in range(int(os.environ.get("CASES", "12"))):
            recipe, checks, limit, row, old = draw(rng)
            for at_once in (1, limit):
                report(f"{recipe}, {checks}, row {row}, old run {old}, limit {at_once}",
                       problems(scratch, recipe, checks, at_once, row, old))
    print(f"test-side-by-side: {len(failures)} failure(s) (SEED={seed})")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
