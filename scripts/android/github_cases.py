#!/usr/bin/env python3
"""The decisions of `.github/workflows/android-window-cases.yml`.

    github_cases.py plan <commit> <cases>             check both inputs, print the cases as JSON
    github_cases.py run <serial> <package> <folder> <case>
                                                      run one case; after a red run save the app's thread stacks
    github_cases.py verdict <cases as JSON> <folder> <result of the case jobs>
                                                      red when a planned case has no PASS, or when a job has failed

Each case has a machine of its own, which leaves the folder `case-<case>` with
`setup.txt` (the emulator) and `run-<n>/cases.txt` (window_lifecycle.py).
"""

import json
import queue
import re
import subprocess
import sys
import threading
import time
from pathlib import Path

from window_lifecycle import ADB, CASES

TIMES = 2
# The longest step without a line is a restart of Android: its three waits end after 420 s at the latest.
SILENCE = 600


def plan(commit, cases):
    if not re.fullmatch("[0-9a-f]{40}", commit):
        raise SystemExit(f"the commit must be 40 hex signs in lower case, not {commit!r}")
    names = list(CASES) if cases.split() == ["all"] else cases.split()
    if not names or len(set(names)) != len(names) or not set(names) <= set(CASES):
        raise SystemExit(f"the cases must be 'all' or different names of {', '.join(CASES)}, not {cases!r}")
    return names


def follow(command, file, silence=SILENCE):
    """Run the command, show and save its lines. Stop it after `silence` seconds without a line. Returns the exit code."""
    process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    lines = queue.Queue()

    def read():
        for line in process.stdout:
            lines.put(line)
        lines.put(None)

    threading.Thread(target=read, daemon=True).start()
    with file.open("w") as out:

        def say(line):
            print(time.strftime("%H:%M:%S"), line, end="", flush=True)
            out.write(line)
            out.flush()

        while True:
            try:
                line = lines.get(timeout=silence)
            except queue.Empty:
                say(f"HANG: no line for {silence} s\n")
                process.kill()
                return 1
            if line is None:
                return process.wait()
            say(line)


def save_stacks(serial, package, folder):
    def adb(*args):
        return subprocess.run([ADB, "-s", serial, *args], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=120, check=False).stdout

    def become(command, user):
        # adb goes away and comes back after a change of its user, sometimes two times.
        for _ in range(30):
            if adb("shell", "id -u").strip() == user:
                return
            adb(command)
            time.sleep(2)
        raise RuntimeError(f"adb {command}: adb does not answer as user {user.decode()}")

    become("root", b"0")
    # When Android ended the app because it gave no answer, the stacks of that moment are in /data/anr.
    (folder / "stacks.txt").write_bytes(adb("shell", f"debuggerd -b $(pidof {package}); cat /data/anr/anr_*"))
    become("unroot", b"2000")


def verdict(cases, folder):
    """For each planned run (case, number, what it said): PASS, the text of its FAIL, or why it has no result."""

    def lines(file):
        return file.read_text().splitlines() if file.exists() else []

    rows = []
    for case in cases:
        machine = folder / f"case-{case}"
        for run in range(1, TIMES + 1):
            said = lines(machine / f"run-{run}/cases.txt")
            failed = [line for line in said if line.startswith(f"{case} 1: FAIL ")]
            if said[-2:] == [f"{case} 1: PASS", "0 failed"]:
                result = "PASS"
            elif failed:
                result = failed[0].split(": ", 1)[1]
            else:
                last = ([*lines(machine / "setup.txt"), *said] or ["no lines"])[-1]
                result = f"did not end, the last line of its machine: {last.replace('PASS', 'passed')}"
            rows.append((case, run, result))
    return rows


def is_green(rows):
    return all(said == "PASS" for _, _, said in rows)


def main(args):
    match args:
        case ["plan", commit, cases]:
            print(json.dumps(plan(commit, cases)))
        case ["run", serial, package, folder, name] if name in CASES:
            script = [sys.executable, "-B", "-u", str(Path(__file__).with_name("window_lifecycle.py"))]
            red = False
            for run in range(1, TIMES + 1):
                out = Path(folder) / f"run-{run}"
                out.mkdir(parents=True)
                if follow([*script, "--serial", serial, "--package", package, "--out", str(out), "--times", "1", name], out / "cases.txt"):
                    red = True
                    save_stacks(serial, package, out)
            return int(red)
        case ["verdict", planned, folder, jobs]:
            cases = json.loads(planned or "null")
            if not cases:
                raise SystemExit("RED: no case was planned")
            rows = verdict(cases, Path(folder))
            passed = sum(said == "PASS" for _, _, said in rows)
            # The build of the app can upload files too, so a file counts only beside the result that GitHub gives.
            green = is_green(rows) and jobs == "success"
            print(f"{'GREEN' if green else 'RED'}: {passed} of {len(rows)} runs passed, the jobs of the cases: {jobs}")
            print("\n| case | run | result |\n|---|---|---|")
            for name, run, said in rows:
                print(f"| {name} | {run} | {said.replace('|', '/')} |")
            return 0 if green else 1
        case _:
            raise SystemExit(__doc__)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
