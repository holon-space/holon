#!/usr/bin/env python3
"""Runs a gate in a folder and a session of its own, and ends every process of it.

    scripts/gate-run.py start <gate-id> <command...>
        Runs the command with GATE_RUN_DIR=<checkout>/target/gate-logs/runs/<gate-id>-<UTC>-<random>, a new folder.
        Exit: the command's; 75 when a process of an earlier gate run of this checkout lives (nothing runs then);
        128+N after signal N; 70 when a process of this run still lives 60 s after the end began.
    scripts/gate-run.py cancel <gate-id>
        Ends every run of that gate in this checkout. Exit 0 when no process of them lives, 1 with their names after 60 s.

`start` is two processes. The front stays in the caller's session and passes its signals on. The runner has a session of
its own, so what ends the caller's session does not end it: it sees the front's end and then ends the tree of the command.
The tree is known by process number and start time: the children of its processes and every process of their sessions.
shortcut: a process that left its session and lost its parent between two readings (SAMPLE_SECONDS) is not seen; a
reading from the kernel (Linux subreaper) would see it, macOS has none.
"""
import datetime
import fcntl
import json
import os
import select
import signal
import subprocess
import sys
import tempfile
import time
import traceback
from pathlib import Path

RUNS = Path("target/gate-logs/runs")
RECORD = "processes.json"
SAMPLE_SECONDS = 2
GRACE_SECONDS = 10
END_SECONDS = 60
REFUSED, LEFT = 75, 70
SIGNALS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)


def processes():
    """pid -> (parent pid, start in epoch seconds) of every process that has not ended."""
    out = subprocess.run(["ps", "-A", "-o", "pid=,ppid=,stat=,lstart="], check=True, stdout=subprocess.PIPE,
                         universal_newlines=True, env={**os.environ, "LC_ALL": "C", "TZ": "UTC"}).stdout
    table = {}
    for row in out.splitlines():
        pid, ppid, state, *start = row.split()
        if state[0] != "Z":
            at = datetime.datetime.strptime(" ".join(start), "%a %b %d %H:%M:%S %Y").replace(tzinfo=datetime.timezone.utc)
            table[int(pid)] = (int(ppid), int(at.timestamp()))
    return table


def session_of(pid):
    try:
        return os.getsid(pid)
    except ProcessLookupError:
        return None


class Tree:
    """The processes of one run. `known` holds pid -> start of its living processes and of the leaders of their sessions."""

    def __init__(self, runner, known):
        self.runner, self.known = runner, dict(known)

    def is_known(self, pid, table):
        # Linux `ps` rounds a start time up or down from one reading to the next.
        return pid in self.known and pid in table and abs(table[pid][1] - self.known[pid]) <= 1

    def living(self):
        """pid -> start of every living process of the run but the runner."""
        table = processes()
        runner_pid, runner_start = self.runner
        runner_lives = runner_pid in table and abs(table[runner_pid][1] - runner_start) <= 1
        runner_replaced = runner_pid in table and not runner_lives
        sessions = {pid: session_of(pid) for pid in table}
        # A number that names another process now is no session of this run.
        ours = {pid for pid in self.known if pid not in table or self.is_known(pid, table)}
        if not runner_replaced:
            ours.add(runner_pid)
        found = {pid for pid in self.known if self.is_known(pid, table)}
        size = -1
        while size != len(found):
            size = len(found)
            found |= {pid for pid, (ppid, _) in table.items()
                      if ppid in found or sessions[pid] in ours | found and ppid != runner_pid}
        found.discard(runner_pid)
        leaders = {sessions[pid] for pid in found}
        self.known = {**{pid: start for pid, start in self.known.items() if pid in leaders},
                      **{pid: table[pid][1] for pid in found}}
        return {pid: table[pid][1] for pid in found}

    def end(self, seconds=END_SECONDS, grace=GRACE_SECONDS):
        """TERM to each process, KILL after `grace`. Returns what still lives after `seconds`."""
        began, asked = time.monotonic(), set()
        while True:
            passed = time.monotonic() - began
            try:
                living = self.living()
            except (subprocess.CalledProcessError, OSError) as e:
                if passed >= seconds:
                    raise
                print(f"gate-run: ps gave no list, asking again: {e}", file=sys.stderr, flush=True)
                time.sleep(0.5)
                continue
            if not living or passed >= seconds:
                return living
            for pid, start in living.items():
                if passed >= grace or (pid, start) not in asked:
                    asked.add((pid, start))
                    try:
                        os.kill(pid, signal.SIGKILL if passed >= grace else signal.SIGTERM)
                    except ProcessLookupError:
                        pass
            time.sleep(0.1)


def described(living):
    """One line per process: its number, its start time and its command."""
    lines = []
    for pid, start in sorted(living.items()):
        args = subprocess.run(["ps", "-o", "args=", "-p", str(pid)], stdout=subprocess.PIPE, universal_newlines=True).stdout.strip()
        at = datetime.datetime.fromtimestamp(start, datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        lines.append(f"  pid {pid}, started {at}: {args[:200] or '(ended just now)'}")
    return "\n".join(lines)


def write_record(folder, gate, tree):
    new = folder / f"{RECORD}.new"
    new.write_text(json.dumps({"gate": gate, "runner": tree.runner, "known": sorted(tree.known.items())}))
    new.replace(folder / RECORD)


def earlier_runs(gate=None):
    """(folder, tree) of each run with a record: one that has not ended, or that left a process."""
    runs = []
    for path in sorted(RUNS.glob(f"*/{RECORD}")):
        try:
            record = json.loads(path.read_text())
        except FileNotFoundError:  # the run ended since the glob
            continue
        if gate in (None, record["gate"]):
            runs.append((path.parent, Tree(tuple(record["runner"]), {pid: start for pid, start in record["known"]})))
    return runs


def with_runner(tree):
    """The living processes of the run, its runner included."""
    living, (pid, start) = tree.living(), tree.runner
    table = processes()
    if pid in table and abs(table[pid][1] - start) <= 1:
        living[pid] = start
    return living


def run(gate, command, folder, lock, front):
    """The runner: `front` is a pipe that ends with the front process."""
    stopped = []
    for signum in SIGNALS:
        signal.signal(signum, lambda got, _: stopped.append(got))
    me = os.getpid()
    tree = Tree((me, processes()[me][1]), {})
    write_record(folder, gate, tree)
    fcntl.flock(lock, fcntl.LOCK_UN)
    # Every other open file goes on to the command: with-build-slot.sh knows the processes of a job by one of them.
    child = subprocess.Popen(command, env={**os.environ, "GATE_RUN_DIR": str(folder)}, close_fds=False)
    tree.known[child.pid] = processes().get(child.pid, (me, int(time.time())))[1]
    write_record(folder, gate, tree)
    sampled = time.monotonic()
    while child.poll() is None and not stopped:
        if select.select([front], [], [], 0.2)[0]:
            stopped.append(signal.SIGKILL)
        elif time.monotonic() - sampled >= SAMPLE_SECONDS:
            try:
                tree.living()
                write_record(folder, gate, tree)
            except subprocess.CalledProcessError as e:
                print(f"gate-run: ps gave no list, asking again: {e}", file=sys.stderr, flush=True)
            sampled = time.monotonic()
    ended_itself = child.returncode is not None
    left = tree.living() if ended_itself else {}
    if left:
        print(f"gate-run: {gate} ended and left {len(left)} process(es), ending them:\n{described(left)}", flush=True)
    living = tree.end()
    if living:
        write_record(folder, gate, tree)
        print(f"gate-run: {gate}: {len(living)} process(es) live {END_SECONDS} s after the end began:\n{described(living)}", flush=True)
        return LEFT
    (folder / RECORD).unlink(missing_ok=True)
    if not ended_itself:
        return 128 + stopped[0]
    return child.returncode if child.returncode >= 0 else 128 - child.returncode


def start(gate, command):
    RUNS.mkdir(parents=True, exist_ok=True)
    lock = open(RUNS / ".lock", "w")
    fcntl.flock(lock, fcntl.LOCK_EX)
    for folder, tree in earlier_runs():
        living = with_runner(tree)
        if living:
            print(f"gate-run: REFUSED: {len(living)} process(es) of the earlier gate run {folder} live; end them with "
                  f"`scripts/gate-run.py cancel <gate-id>`:\n{described(living)}", file=sys.stderr)
            return REFUSED
        (folder / RECORD).unlink(missing_ok=True)
    now = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    folder = Path(tempfile.mkdtemp(prefix=f"{gate}-{now}-", dir=RUNS.resolve()))
    front, keep = os.pipe()
    sys.stdout.flush()
    pid = os.fork()
    if pid == 0:
        os.close(keep)
        os.setsid()
        code = LEFT
        try:
            code = run(gate, command, folder, lock, front)
        except BaseException:  # os._exit would drop the traceback
            traceback.print_exc()
        finally:
            sys.stdout.flush()
            os._exit(code)
    os.close(front)
    lock.close()

    def forward(signum, _):
        os.kill(pid, signum)

    for signum in SIGNALS:
        signal.signal(signum, forward)
    _, status = os.waitpid(pid, 0)
    return os.WEXITSTATUS(status) if os.WIFEXITED(status) else 128 + os.WTERMSIG(status)


def cancel(gate):
    deadline = time.monotonic() + END_SECONDS
    runs = earlier_runs(gate)
    left = {}
    for _, tree in runs:
        if tree.runner[0] in with_runner(tree):
            os.kill(tree.runner[0], signal.SIGTERM)
    for folder, tree in runs:
        living = with_runner(tree)
        while living and time.monotonic() < deadline:
            if tree.runner[0] not in living:
                tree.end(max(0, deadline - time.monotonic()))
            time.sleep(0.2)
            living = with_runner(tree)
        left.update(living)
        if not living:
            (folder / RECORD).unlink(missing_ok=True)
    if left:
        print(f"gate-run: cancel {gate}: {len(left)} process(es) live after {END_SECONDS} s:\n{described(left)}", file=sys.stderr)
        return 1
    print(f"gate-run: cancel {gate}: {len(runs)} run(s), no process of them lives")
    return 0


def main():
    if len(sys.argv) >= 4 and sys.argv[1] == "start":
        return start(sys.argv[2], sys.argv[3:])
    if len(sys.argv) == 3 and sys.argv[1] == "cancel":
        return cancel(sys.argv[2])
    print("usage: gate-run.py start <gate-id> <command...> | gate-run.py cancel <gate-id>", file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main())
