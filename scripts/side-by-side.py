#!/usr/bin/python3
"""Runs the checks of a justfile recipe side by side; scripts/side-by-side.sh calls it and describes the checks.

    side-by-side.py <recipe> <red words> <seconds> <rows> (<name> <log> <last line> <count> <word>...)...

Each run makes a new folder target/gate-logs/runs/<recipe>-<UTC>-<random> and reads the logs of its checks only there, so
a check that outlives an earlier run cannot change a verdict. <log> is a link to the log of the newest run.
The logs are printed in list order, each with `PASS <name>` or `FAIL <name> (exit N)` after
it; a check without words is a skipped one, whose log holds its skip line. One line at the end gives the seconds of each
check, the longest first. A check is red when its exit is not 0, when it
passes the time limit (exit 124), or when the last line of its output is not <last line>,
where `*` stands for any text and `|` divides two forms, or when it has written into $HOLON_CARGO_REFUSED
(scripts/shims/fmt-only/cargo does that).
HOLON_CHECKS_AT_ONCE: how many checks run at once; 1 runs them in list order.
HOLON_CHECK_STORE: a folder of results, which only a gate gives, with HOLON_CHECK_GIT (the git folder), HOLON_CHECK_TIP and
HOLON_CHECK_JOB. The start and the result of each check that runs go there. With HOLON_CHECK_KEEP=1 a check whose green result still
holds (scripts/lane-check-map.py) does not run: its old log is printed, then `KEPT <name> (...)`. HOLON_CHECK_KEPT names a
file that then gets {name: {"job", "tip"}} of the kept checks.
With and without a store, a check that can be kept gets only the variables that its row names, so a name that the row
lacks shows in `just lane-checks` too. SEED and CASES do not reach such a check: run its script alone to replay a seed.
INT, TERM and HUP end every check with all processes below it.
"""
import importlib.util
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

GRACE_SECONDS = 5
TAIL_BYTES = 1 << 16
RUNS = "target/gate-logs/runs"
stopped_by = []


class Check:
    def __init__(self, name, log, last, words):
        self.name, self.log, self.last, self.words = name, log, last, words
        self.verdict = None if words else "skip"
        self.kept = self.env = None


class Store:
    """The results of earlier gates, and the place for those of this run."""

    def __init__(self, table, env):
        self.map = table
        self.place, self.git, self.tip, self.job = (env[f"HOLON_CHECK_{key}"] for key in ("STORE", "GIT", "TIP", "JOB"))
        self.keep, self.kept_file, self.outside = env.get("HOLON_CHECK_KEEP") == "1", env.get("HOLON_CHECK_KEPT"), {}

    def decide(self, checks, folder):
        """Marks each check whose green result still holds, and gives it the log of that result."""
        for check in checks:
            if not check.words:
                continue
            entry = self.map.ENTRIES.get(check.name)
            # Read before the check runs: a skill script that changes while it runs must count as a change.
            self.outside[check.name] = self.map.outside_values(entry, self.git)
            if not self.keep:
                continue
            run, why = self.map.judge(self.place, self.git, self.tip, check.name, entry, self.outside[check.name], time.time())
            if not run:
                print(f"RUNS {check.name}: {why}")
                continue
            link, check.log = check.log, os.path.join(folder, f"{check.name}.log")
            shutil.copyfile(self.map.log_of(self.place, check.name, run), check.log)
            replace_link(check.log, link)
            check.kept, check.seconds = run, 0
            check.verdict = f"KEPT {check.name} (green in {run.job} on {run.tip}, {(time.time() - run.ended) / 3600:.1f} h ago)"
        kept = {check.name: {"job": check.kept.job, "tip": check.kept.tip} for check in checks if check.kept}
        if kept and self.kept_file:
            Path(self.kept_file).write_text(json.dumps(kept))
        sys.stdout.flush()

    def write(self, check, verdict):
        self.map.write_result(self.place, check.name, self.tip, self.job, verdict, time.time(), self.outside[check.name], check.log)


def load_map():
    spec = importlib.util.spec_from_file_location("lane_check_map", Path(__file__).resolve().with_name("lane-check-map.py"))
    table = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(table)
    return table


def parse(args):
    checks = []
    while args:
        name, log, last, count, *args = args
        checks.append(Check(name, log, last, args[:int(count)]))
        args = args[int(count):]
    for what in ("name", "log"):
        values = [getattr(check, what) for check in checks]
        twice = sorted({v for v in values if values.count(v) > 1})
        assert not twice, f"two checks have the same {what}: {twice}"
    return checks


def checks_at_once():
    # Half of the cores: a gate runs two recipes at the same time.
    value = os.environ.get("HOLON_CHECKS_AT_ONCE", str(max(1, os.cpu_count() // 2)))
    if not value.isdigit() or int(value) < 1:
        sys.exit(f"HOLON_CHECKS_AT_ONCE must be a whole number from 1, got {value!r}")
    return int(value)


def processes_below(pids):
    """The living processes below `pids`, and those of every process group that one of them leads."""
    rows = subprocess.run(["ps", "-A", "-o", "pid=,ppid=,pgid=,stat="], check=True, stdout=subprocess.PIPE,
                          universal_newlines=True).stdout.splitlines()
    table = [(int(pid), int(ppid), int(pgid)) for pid, ppid, pgid, state in (row.split()[:4] for row in rows) if state[0] != "Z"]
    found, size = set(pids), -1
    while size != len(found):
        size = len(found)
        found |= {pid for pid, ppid, pgid in table if ppid in found or pgid in found}
    return found & {pid for pid, _, _ in table}


def send(pids, signum):
    for pid in pids:
        try:
            os.kill(pid, signum)
        except ProcessLookupError:
            pass


def signal_group(check, signum):
    try:
        os.killpg(check.process.pid, signum)
    except (ProcessLookupError, PermissionError):  # macOS answers PermissionError for a group of ended processes
        pass


def end(running):
    """Ends the checks and all processes below them: TERM, then KILL for those that stay. Without a list of `ps` only the
    processes that share the group of a check, or stand in an earlier list, are known."""
    targets, error = {check.process.pid for check in running}, None
    deadline = time.monotonic() + GRACE_SECONDS
    try:
        targets = processes_below(targets)
        send(targets, signal.SIGTERM)
        while targets and time.monotonic() < deadline:
            time.sleep(0.05)
            for check in running:
                check.process.poll()
            targets = processes_below(targets)
    except (subprocess.CalledProcessError, OSError) as e:
        error = e
        for check in running:
            signal_group(check, signal.SIGTERM)
        while any(check.process.poll() is None for check in running) and time.monotonic() < deadline:
            time.sleep(0.05)
        for check in running:
            signal_group(check, signal.SIGKILL)
    send(targets, signal.SIGKILL)
    for check in running:
        check.process.wait()
    if error:  # last, because a print without a reader raises
        print(f"side-by-side: ps gave no list, a process outside the groups of the checks may live: {error}", flush=True)


def replace_link(log, link):
    new = f"{link}.{os.path.basename(os.path.dirname(log))}"
    os.link(log, new)
    os.replace(new, link)


def start(check, folder, seconds, store):
    link, check.log = check.log, os.path.join(folder, f"{check.name}.log")
    with open(check.log, "xb") as log:
        replace_link(check.log, link)
        if store:  # so that also a check which a KILL or a power loss ends has a newest run that is not green
            store.write(check, "started")
        check.process = subprocess.Popen(["bash", "-uo", "pipefail", "-c", '"$@"', "bash", *check.words],
                                         stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT, start_new_session=True,
                                         env={**check.env, "HOLON_CARGO_REFUSED": os.path.abspath(f"{check.log}.refused")})
    check.started = time.monotonic()
    check.deadline = check.started + seconds


def ends_green(check):
    with open(check.log, "rb") as f:
        f.seek(max(0, f.seek(0, os.SEEK_END) - TAIL_BYTES))
        lines = [line for line in f.read().split(b"\n") if line.strip()]
    green = "|".join(".*".join(map(re.escape, form.split("*"))) for form in check.last.split("|"))
    return bool(lines) and re.fullmatch(green, lines[-1].decode(errors="replace").strip()) is not None


def settle(check, recipe, seconds, over_time):
    """Sets the verdict, and gives the log a line end and the reason that its own text does not show."""
    check.seconds = round(time.monotonic() - check.started)
    code = check.process.returncode
    code = 124 if over_time else 128 - code if code < 0 else code
    reason = ""
    if over_time:
        reason = f"passed its time limit of {seconds} s"
    elif code == 0 and not ends_green(check):
        reason = f"exits 0, but its last line is not {check.last!r}"
    refused = Path(f"{check.log}.refused")
    if refused.exists():
        reason = f"calls {', '.join(line.strip() for line in refused.read_text().splitlines())}"
    check.verdict = f"FAIL {check.name} (exit {code})" if reason or code else f"PASS {check.name}"
    with open(check.log, "rb+") as f:
        if f.seek(0, os.SEEK_END):
            f.seek(-1, os.SEEK_END)
            if f.read(1) != b"\n":
                f.write(b"\n")
        if reason:
            f.write(f"{recipe}: {check.name} {reason}\n".encode())


def end_group(check):
    """Ends what an ended check left in its group, so nothing writes to its log any more."""
    signal_group(check, signal.SIGKILL)


def show(check):
    with open(check.log, "rb") as log:
        shutil.copyfileobj(log, sys.stdout.buffer)
    if check.words:
        sys.stdout.buffer.write(check.verdict.encode() + b"\n")
    sys.stdout.buffer.flush()


def run(recipe, checks, rows, at_once, seconds, folder, store):
    """Runs and shows every check, and shows the kept ones."""
    waiting, running, shown = [check for check in checks if not check.verdict], [], 0
    try:
        while shown < len(checks):
            if stopped_by:
                names = " ".join(check.name for check in running + waiting)
                print(f"{recipe}: stopped by signal {stopped_by[0]}, without a verdict: {names}", flush=True)
                sys.exit(128 + stopped_by[0])
            for check in list(running):
                over_time = check.process.poll() is None
                if over_time and time.monotonic() < check.deadline:
                    continue
                if over_time:
                    end([check])
                running.remove(check)
                end_group(check)
                settle(check, recipe, seconds, over_time)
                if store:
                    store.write(check, "green" if check.verdict.startswith("PASS") else "red")
            for check in list(waiting):
                busy = {other.name for other in running}
                if len(running) < at_once and not any(check.name in row and busy & row for row in rows):
                    start(check, folder, seconds, store)
                    waiting.remove(check)
                    running.append(check)
            while shown < len(checks) and checks[shown].verdict:
                show(checks[shown])
                shown += 1
            time.sleep(0.02)
    finally:
        if running:
            end(running)


def main():
    recipe, red_words, seconds, rows, *rest = sys.argv[1:]
    checks = parse(rest)
    rows = [set(row.split()) for row in rows.split(";") if row]
    unknown = sorted(set().union(*rows) - {check.name for check in checks})
    if unknown:
        sys.exit(f"{recipe}: a row names no check: {' '.join(unknown)}")
    for signum in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(signum, lambda got, _: stopped_by.append(got))
    table = load_map()
    store = Store(table, os.environ) if "HOLON_CHECK_STORE" in os.environ else None
    # A check that starts gates or recipes of its own must not write into the store of this gate.
    for name in [name for name in os.environ if name.startswith("HOLON_CHECK_")]:
        del os.environ[name]
    for check in checks:
        check.env = table.environment(table.ENTRIES.get(check.name), os.environ)
    os.makedirs(RUNS, exist_ok=True)
    folder = tempfile.mkdtemp(prefix=time.strftime(f"{recipe}-%Y%m%dT%H%M%SZ-", time.gmtime()), dir=RUNS)
    if store:
        store.decide(checks, folder)
    run(recipe, checks, rows, checks_at_once(), int(seconds), folder, store)
    ran = sorted((check for check in checks if check.words and not check.kept), key=lambda check: -check.seconds)
    print(f"{recipe}: seconds per check: {', '.join(f'{check.name} {check.seconds}' for check in ran)}")
    red = [check.name for check in checks if check.verdict.startswith("FAIL")]
    if red:
        print(f"{recipe}: {red_words}: {' '.join(red)}")
        return 1
    skipped = sum(check.verdict == "skip" for check in checks)
    kept = sum(check.kept is not None for check in checks)
    print(f"{recipe}: {len(checks) - skipped - kept} passed, {f'{kept} kept, ' if kept else ''}{skipped} skipped")
    return 0


if __name__ == "__main__":
    sys.exit(main())
