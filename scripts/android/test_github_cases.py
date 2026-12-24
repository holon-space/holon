#!/usr/bin/env python3
"""Properties of `github_cases.py`: only good inputs start a run, and a run is green only when each planned case passed.
The last test starts `emulator_case.sh` with programs that only pretend to be the Android tools.

Run: uv run --no-project --with hypothesis --with pytest python -B -m pytest -q test_github_cases.py
"""

import itertools
import json
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import pytest
from hypothesis import example, given, settings, strategies as st

import github_cases as tool
from window_lifecycle import CASES

COMMIT = "28fb6f410197799e28362c760890b02913320f3e"
names = st.sampled_from(sorted(CASES))


# --- plan ------------------------------------------------------------------

commits = st.one_of(
    st.text("0123456789abcdef", min_size=40, max_size=40),
    st.text("0123456789abcdefABCDEFg", min_size=38, max_size=42),
    st.text(max_size=42),
    st.sampled_from(["", "main", COMMIT + "\n", "\n" + COMMIT, COMMIT[:39] + " ", "$(id)", f"{COMMIT};id", "refs/pull/1/head"]),
)


@given(commits)
@example(COMMIT + "\n")
@example(COMMIT.upper())
@example(COMMIT[:39])
@example(COMMIT + "0")
def test_only_a_full_commit_id_starts_a_run(commit):
    good = len(commit) == 40 and set(commit) <= set("0123456789abcdef")
    if good:
        assert tool.plan(commit, "all") == list(CASES)
    else:
        with pytest.raises(SystemExit, match="40 hex signs"):
            tool.plan(commit, "all")


@given(st.lists(st.one_of(names, st.text(max_size=8), st.sampled_from(["", "all", "Home", "home;id", "--times", "$HOME", "ho me", "../home"])), max_size=5), st.sampled_from([" ", "  ", "\n"]))
@example([], " ")
@example(["home", "home"], " ")
def test_only_cases_of_the_script_start_a_run(cases, between):
    text = between.join(cases)
    wanted = text.split()
    if wanted == ["all"]:
        assert tool.plan(COMMIT, text) == list(CASES)
    elif wanted and set(wanted) <= set(CASES) and len(set(wanted)) == len(wanted):
        assert tool.plan(COMMIT, text) == wanted
    else:
        with pytest.raises(SystemExit, match="cases"):
            tool.plan(COMMIT, text)


# --- verdict ---------------------------------------------------------------

# What one machine did, and what one run of the case left in its `cases.txt`.
MACHINES = ["ready", "setup failed", "no files", "empty setup"]
RUNS = ["passed", "failed", "died in the case", "died at the end", "hang", "red after its pass", "ran no case", "no files", "empty file"]
machines = st.tuples(st.sampled_from(MACHINES), st.lists(st.sampled_from(RUNS), min_size=tool.TIMES, max_size=tool.TIMES), st.text("abc :.\t", max_size=12))


def files_of(machine, case, folder):
    """Write what the machine leaves behind. Returns for each run what the verdict must say about it."""
    state, runs, text = machine
    if state == "no files":
        return ["no lines"] * tool.TIMES
    folder.mkdir(parents=True)
    last = {"ready": f"Android is ready for the case {case}", "setup failed": f"FAIL not in time: Android has started {text}", "empty setup": ""}[state]
    (folder / "setup.txt").write_text(f"12:00:01 the emulator starts\n12:07:01 {last}\n" if last else "")
    if state != "ready":
        return [last.strip() or "no lines"] * tool.TIMES
    said = []
    for number, end in enumerate(runs, 1):
        page, passed = "the page is on the screen after 1.5 s", f"{case} 1: PASS"
        lines, wanted = {
            "passed": ([page, passed, "0 failed"], "PASS"),
            "failed": ([page, f"{case} 1: FAIL not within 20 s: {text}", f"second line {passed}", "1 failed"], "FAIL not within 20 s:"),
            "died in the case": ([page], page),
            "died at the end": ([page, passed], "did not end"),
            "hang": ([page, "HANG: no line for 600 s"], "HANG"),
            "red after its pass": ([page, passed, "Traceback", "AssertionError: not put back"], "not put back"),
            "ran no case": (["0 failed"], "0 failed"),
            "no files": ([], last),
            "empty file": ([], last),
        }[end]
        if end != "no files":
            (folder / f"run-{number}").mkdir()
            (folder / f"run-{number}/cases.txt").write_text("".join(line + "\n" for line in lines))
        said.append(wanted)
    return said


@settings(max_examples=400)
@given(st.dictionaries(names, machines, min_size=1, max_size=4), st.lists(names, max_size=2))
def test_a_run_is_green_only_when_each_planned_case_passed(plan, not_planned):
    check_verdict(plan, not_planned)


@pytest.mark.parametrize("run", RUNS)
@pytest.mark.parametrize("state", MACHINES)
def test_each_way_to_end_has_its_own_text(state, run):
    """One fixed case for each member, beside a machine that is all right."""
    good = ("ready", ["passed"] * tool.TIMES, "")
    check_verdict({"home": good, "recents": (state, ["passed"] * (tool.TIMES - 1) + [run], "")}, [])


def test_a_case_without_a_machine_is_red():
    check_verdict({"home": ("no files", [], "")}, ["recents"])


def check_verdict(plan, not_planned):
    with tempfile.TemporaryDirectory() as top:
        expected = {case: files_of(machine, case, Path(top) / f"case-{case}") for case, machine in plan.items()}
        for case in set(not_planned) - set(plan):
            files_of(("ready", ["passed"] * tool.TIMES, ""), case, Path(top) / f"case-{case}")
        rows = tool.verdict(list(plan), Path(top))
    assert [(case, run) for case, run, _ in rows] == [(case, run) for case in plan for run in range(1, tool.TIMES + 1)]
    for case, run, said in rows:
        wanted = expected[case][run - 1]
        assert said == "PASS" if wanted == "PASS" else wanted in said and "PASS" not in said, (case, run, wanted, said)
    assert tool.is_green(rows) == all(wanted == "PASS" for each in expected.values() for wanted in each)


@pytest.mark.parametrize("planned", ["", "[]", "null", "{}"])
def test_a_verdict_without_a_plan_is_red(planned, tmp_path):
    with pytest.raises(SystemExit, match="no case was planned"):
        tool.main(["verdict", planned, str(tmp_path), "success"])


@pytest.mark.parametrize("jobs", ["success", "failure", "cancelled", "skipped"])
@pytest.mark.parametrize("planned", [["home"], ["home", "recents"]])
def test_the_verdict_is_green_only_when_the_files_and_the_jobs_say_so(planned, jobs, tmp_path, capsys):
    """All results that GitHub gives for a job. A file alone proves nothing: the build of the app can upload one too."""
    files_of(("ready", ["passed"] * tool.TIMES, ""), "home", tmp_path / "case-home")
    green = planned == ["home"] and jobs == "success"
    assert tool.main(["verdict", json.dumps(planned), str(tmp_path), jobs]) == (0 if green else 1)
    said = capsys.readouterr().out
    assert said.startswith("GREEN: " if green else "RED: ")
    assert all(case in said for case in planned) and jobs in said.splitlines()[0]


# --- run -------------------------------------------------------------------


def child(*steps):
    return [sys.executable, "-u", "-c", "import time, sys\n" + "\n".join(steps)]


@pytest.mark.parametrize(
    "steps, hangs, code",
    [
        (["print('home 1: PASS')", "print('0 failed')"], False, 0),
        (["print('home 1: FAIL x')", "sys.exit(1)"], False, 1),
        (["print('a', end='')", "sys.exit(3)"], False, 3),
        (["[(print(n), time.sleep(0.4)) for n in range(5)]"], False, 0),
        (["print('home 1: PASS')", "time.sleep(60)"], True, 1),
        (["time.sleep(60)"], True, 1),
        (["print('no end of the line', end='', flush=True)", "time.sleep(60)"], True, 1),
    ],
)
def test_a_case_that_says_nothing_is_stopped(steps, hangs, code, tmp_path):
    """Seven fixed programs: each one is a real process, and the time is real."""
    start = time.monotonic()
    assert tool.follow(child(*steps), tmp_path / "cases.txt", silence=1.5) == code
    assert time.monotonic() - start < 10
    assert hangs == ("HANG: no line for 1.5 s" in (tmp_path / "cases.txt").read_text())


@pytest.mark.parametrize("codes", list(itertools.product([0, 1], repeat=tool.TIMES)))
def test_each_run_that_is_red_leaves_its_stacks(codes, monkeypatch, tmp_path):
    """All orders of green and red runs."""
    left, saved = list(codes), []
    monkeypatch.setattr(tool, "follow", lambda command, file: left.pop(0))
    monkeypatch.setattr(tool, "save_stacks", lambda serial, package, folder: saved.append(folder))
    assert tool.main(["run", "emulator-1", "app", str(tmp_path), "home"]) == max(codes)
    assert saved == [tmp_path / f"run-{n}" for n, code in enumerate(codes, 1) if code] and not left


# --- emulator_case.sh ------------------------------------------------------

BROKEN_DOWNLOADS = """
echo try >> "$ANDROID_HOME/tries"
if [ -e "$ANDROID_HOME/.temp/part" ] || [ "$(wc -l < "$ANDROID_HOME/tries")" -le BROKEN ]; then
  mkdir -p "$ANDROID_HOME/.temp" && touch "$ANDROID_HOME/.temp/part"
  exit 1
fi
"""


@pytest.mark.parametrize("broken", range(5))  # all numbers that matter, so nothing is drawn
def test_a_broken_download_starts_again_from_nothing_two_times(broken, tmp_path):
    programs = {
        "sdk/cmdline-tools/latest/bin/sdkmanager": BROKEN_DOWNLOADS.replace("BROKEN", str(broken)),
        "sdk/cmdline-tools/latest/bin/avdmanager": "exit 1",
        "sdk/platform-tools/adb": "",
        "bin/sudo": 'if [ "$1" = tee ]; then cat >/dev/null; fi',  # else the echo before `| sudo tee` can hit a closed pipe
        "bin/nproc": "echo 4",
        "bin/lscpu": "",
    }
    for name, text in programs.items():
        file = tmp_path / name
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(f"#!/usr/bin/env bash\n{text}\n")
        file.chmod(0o755)
    machine = {"HOME": str(tmp_path), "ANDROID_HOME": str(tmp_path / "sdk"), "PATH": f"{tmp_path / 'bin'}:{os.environ['PATH']}"}
    script = Path(tool.__file__).with_name("emulator_case.sh")
    ended = subprocess.run(["bash", script, "app.apk", tmp_path / "out", "home"], env=machine, capture_output=True, text=True, timeout=60)
    last = (tmp_path / "out/setup.txt").read_text().splitlines()[-1]
    assert ended.returncode != 0
    assert ("avdmanager" if broken < 3 else "sdkmanager") in last and "FAIL in line" in last
    assert (tmp_path / "sdk/tries").read_text().count("try") == min(broken + 1, 3)
