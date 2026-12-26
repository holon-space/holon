#!/usr/bin/env python3
"""Runs a gate in a folder and a session of its own, and ends every process of it.

    scripts/gate-run.py start <gate-id> <command...>
        Runs the command with GATE_RUN_DIR=<checkout>/target/gate-logs/runs/<gate-id>-<UTC>-<random>, a new folder.
        Exit: the command's; 75 when a process of an earlier gate run of this checkout lives (nothing runs then);
        128+N after signal N; 71 when the runner itself failed (full disk, no `ps`, no reader of the output), after it has
        ended the processes; 70 when a process of this run still lives, or may live, 60 s after the end began.
    scripts/gate-run.py cancel <gate-id>
        Ends every run of that gate in this checkout. Exit 0 when no process of them lives, 1 with their names after 60 s.

`start` is two processes. The front stays in the caller's session and passes its signals on. The runner has a session of
its own, so what ends the caller's session does not end it: it sees the front's end and then ends the tree of the command.
The tree is every process of the runner's session and all processes below them, known by number and start time.
shortcut: a process that left the session and lost its parent between two readings (SAMPLE_SECONDS) is not seen; a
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
REFUSED, LEFT, FAILED = 75, 70, 71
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


def say(text):
    """To stderr. Without a reader the text is lost, and the caller goes on ending processes; the exit code tells the rest."""
    try:
        print(f"gate-run: {text}", file=sys.stderr, flush=True)
    except OSError:
        pass


def asked_until(deadline, reading):
    """reading(), asked again while `ps` gives no list; raises its error after the deadline."""
    while True:
        try:
            return reading()
        except (subprocess.CalledProcessError, OSError) as e:
            if time.monotonic() >= deadline:
                raise
            say(f"ps gave no list, asking again: {e}")
            time.sleep(0.5)


def session_of(pid):
    try:
        return os.getsid(pid)
    except ProcessLookupError:
        return None


def same(table, pid, start):
    # Linux `ps` rounds a start time up or down from one reading to the next.
    return pid in table and abs(table[pid][1] - start) <= 1


class Tree:
    """The processes of one run. `known` holds pid -> start of those that the last reading saw."""

    def __init__(self, runner, known):
        self.runner, self.known = runner, dict(known)

    def living(self):
        """pid -> start of every living process of the run but the runner."""
        table = processes()
        runner_pid, runner_start = self.runner
        found = {pid for pid, start in self.known.items() if same(table, pid, start)}
        # When the number of the runner names another process, the session with this number is not of this run.
        if runner_pid not in table or same(table, runner_pid, runner_start):
            found |= {pid for pid in table if session_of(pid) == runner_pid}
        size = -1
        while size != len(found):
            size = len(found)
            found |= {pid for pid, (ppid, _) in table.items() if ppid in found - {runner_pid}}
        found.discard(runner_pid)
        self.known = {pid: table[pid][1] for pid in found}
        return dict(self.known)

    def end(self, seconds):
        """TERM to each process, KILL after GRACE_SECONDS. Returns what still lives after `seconds`; raises when `ps` gives
        no list then. Without a list only the processes in the session of this runner are known to be still the same."""
        began, asked = time.monotonic(), set()
        while True:
            passed = time.monotonic() - began
            try:
                living = self.living()
                if not living or passed >= seconds:
                    return living
            except Exception as e:
                if passed >= seconds:
                    raise
                say(f"ps gave no list, asking again: {e}")
                living = {pid: start for pid, start in self.known.items() if session_of(pid) == os.getpid()}
                time.sleep(0.5)
            for pid, start in living.items():
                if passed >= GRACE_SECONDS or (pid, start) not in asked:
                    asked.add((pid, start))
                    try:
                        os.kill(pid, signal.SIGKILL if passed >= GRACE_SECONDS else signal.SIGTERM)
                    except (ProcessLookupError, PermissionError):  # one that stays is in the next reading
                        pass
            time.sleep(0.1)


def described(living):
    """One line per process: its number, its start time and its command."""
    lines = []
    for pid, start in sorted(living.items()):
        try:
            args = subprocess.run(["ps", "-o", "args=", "-p", str(pid)], stdout=subprocess.PIPE, universal_newlines=True).stdout.strip()
        except OSError as e:
            args = f"(no command: {e})"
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
    if same(processes(), pid, start):
        living[pid] = start
    return living


def watch(gate, command, folder, tree, front, stopped):
    """Starts the command and waits for its end, a signal or the end of the front. Returns the exit code of `start`."""
    # Every other open file goes on to the command: with-build-slot.sh knows the processes of a job by one of them.
    child = subprocess.Popen(command, env={**os.environ, "GATE_RUN_DIR": str(folder)}, close_fds=False)
    tree.known[child.pid] = int(time.time())
    tree.known[child.pid] = processes().get(child.pid, (None, tree.known[child.pid]))[1]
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
                say(f"ps gave no list, asking again: {e}")
            sampled = time.monotonic()
    if child.returncode is None:
        return 128 + stopped[0]
    left = tree.living()
    if left:
        print(f"gate-run: {gate} ended and left {len(left)} process(es), ending them:\n{described(left)}", flush=True)
    return child.returncode if child.returncode >= 0 else 128 - child.returncode


def run(gate, command, folder, lock, front):
    """The runner: `front` is a pipe that ends with the front process."""
    stopped = []
    for signum in SIGNALS:
        signal.signal(signum, lambda got, _: stopped.append(got))
    me = os.getpid()
    tree = Tree((me, processes()[me][1]), {})
    write_record(folder, gate, tree)
    fcntl.flock(lock, fcntl.LOCK_UN)
    try:
        code = watch(gate, command, folder, tree, front, stopped)
    except BaseException:
        code = FAILED
        say(f"{gate}: the runner failed, it ends the processes of the gate:\n{traceback.format_exc()}")
    try:
        living = tree.end(END_SECONDS)
    except Exception:
        say(f"{gate}: no list of processes {END_SECONDS} s after the end began, some may live:\n{traceback.format_exc()}")
        return LEFT
    if not living:
        (folder / RECORD).unlink(missing_ok=True)
        return code
    say(f"{gate}: {len(living)} process(es) live {END_SECONDS} s after the end began:\n{described(living)}")
    try:
        write_record(folder, gate, tree)
    except OSError as e:
        say(f"{gate}: the record keeps the processes of an earlier reading: {e}")
    return LEFT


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
        code = FAILED
        try:
            code = run(gate, command, folder, lock, front)
        except BaseException:  # os._exit would drop the traceback
            traceback.print_exc()
        finally:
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
        if tree.runner[0] in asked_until(deadline, lambda: with_runner(tree)):
            try:
                os.kill(tree.runner[0], signal.SIGTERM)
            except ProcessLookupError:
                pass
    for folder, tree in runs:
        living = asked_until(deadline, lambda: with_runner(tree))
        while living and time.monotonic() < deadline:
            if tree.runner[0] not in living:
                tree.end(max(0, deadline - time.monotonic()))
            time.sleep(0.2)
            living = asked_until(deadline, lambda: with_runner(tree))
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
