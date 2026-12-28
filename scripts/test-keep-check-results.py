#!/usr/bin/env python3
"""Property check of the kept check results: scripts/lane-check-map.py keeps the green result of a gate check only when
nothing changed that the check saw.

Run: `scripts/test-keep-check-results.py` (SEED=<n>, CASES=<n>, default 40). It also plants each fault of FAULTS into the
source of the map and must go red on it.

A case is a throw-away git history with stand-in checks and a line of events: gates on drawn tips (a gate decides each
check, and runs and stores those that it does not keep), a changed skill file, a new version of a program, a moved main, a changed entry, passed time,
a lost log or store entry. A stand-in returns all that it really read, listed or asked for. Two laws:
- safe: a kept result is green, at most 24 hours old, has its log, is from an ancestor, has no newer run that is not
  green, on any tip, and the stand-in reads the same there and now;
- of use: a check is kept when its newest run is such a green one and only things changed that no check sees.
A stand-in can start to read a file that its row does not name. The decision cannot see that: a wrong keep then passes only
when the search of the sources (`unnamed`) reports the file.
The real table has one row for each check of the two recipes. A script of a row names no path that the row does not name,
unless scripts/fixtures/lane-check-mentions.txt accepts it.
The runner, scripts/side-by-side.py, gets drawn lines of gates too, with real checks that end green or red or hang until the
gate gets TERM or KILL: it keeps a check exactly when its newest run was green on the same file, prints the log of that run, names
its job, and stores each start and each end once. Each check prints two variables that change from gate to gate: a changed value runs a
check again when its row names the variable, and a check with a list never sees one that its row does not name.
PBT fit: the input is a history, and the oracle is what the stand-in read, which the map never learns.
"""
import collections
import importlib.util
import json
import os
import random
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import types
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
SOURCE = (REPO / "scripts/lane-check-map.py").read_text()
DAY = 24 * 3600
CHECKS = ("alpha", "beta", "gamma", "delta")
FREE = ["other/one", "other/two"]  # no entry names these
POOL = ["docs/a.md", "docs/b.md", "docs/sub/c.md", "data/x", "data/y", "scripts/lib/m1.py", "scripts/lib/m2.py"]
SCRIPTS = [f"scripts/{check}.py" for check in CHECKS]
NEW = ["docs/new.md", "docs/sub/new.md", "data/new", "other/new"]


def load(source):
    module = types.ModuleType("lane_check_map")
    module.__file__ = str(REPO / "scripts/lane-check-map.py")
    exec(compile(source, module.__file__, "exec"), module.__dict__)
    return module


def justfile(just):
    lines = [f"V := 'v{just['V']}'", "", "cargo-free-checks *skip:", "    #!/usr/bin/env bash", f"    helper() {{ echo {just['helper']}; }}"]
    for check in just["order"]:
        lines += [f"    # about {check} {just['comment']}", f"    check tree {check} target/{check}.log 'ok' \\", f"        ./scripts/{check}.py {just[check]}"]
    lines += ["", "gate-arch:", "    echo none", "", "one:", "    for r in two; do just $r; done" if just["indirect"] else "    just two",
              f"    echo {just['one']}", "", "two:", f"    echo {{{{V}}}} {just['two']}", "", "free:", f"    echo {just['free']}", ""]
    return "\n".join(lines)


class Stand:
    """A stand-in check: what it reads, and an entry that names all of it."""

    def __init__(self, rng, check, reads=(), recipes=(), lists=()):
        self.check, self.script = check, f"scripts/{check}.py"
        self.reads = [*reads] or rng.sample(POOL + NEW[:3], rng.randint(0, 2))
        self.lists = lists or rng.sample(["docs", "docs/sub", "data"], rng.randint(0, 1))
        self.recipes = recipes or rng.choice([(), (), ("one",), ("two",)])
        self.skill, self.main, self.program = rng.random() < 0.3, rng.random() < 0.2, rng.random() < 0.3
        self.whole_justfile = rng.random() < 0.1
        files = [self.script, "scripts/lib/**", *self.reads]
        files += ["justfile"] * self.whole_justfile
        outside = ["skill:tool/**"] * self.skill + ["commit:main"] * self.main
        self.entry = (tuple(files), tuple(f"{folder}/**" for folder in self.lists), self.recipes, tuple(outside))

    def run(self, world, skills, main, version):
        """What the check sees. Its script names the module that it imports."""
        tree, just = world
        script = tree.get(self.script)
        extra = script[1].split()[2:] if script else []
        seen = [script, script and tree.get(f"scripts/lib/{script[1].split()[0]}.py"), [tree.get(p) for p in self.reads],
                [[p for p in sorted(tree) if p.startswith(f"{folder}/")] for folder in self.lists], just[self.check], just["helper"]]
        if self.recipes:
            seen.append([just["two"], just["V"]] + [just["one"]] * ("one" in self.recipes))
        seen.append([tree.get(path) for path in extra])
        return repr(seen + [justfile(just)] * self.whole_justfile + [sorted(skills.items())] * self.skill + [main] * self.main + [version] * self.program)


def change(rng, world, stats):
    tree, just = dict(world[0]), dict(world[1])
    for _ in range(rng.randint(1, 2)):
        kind = rng.choice(["edit", "edit", "free", "add", "delete", "rename", "rename", "mode", "reads", "just", "just", "order"])
        present = sorted(tree)
        if kind in ("edit", "free"):
            path = rng.choice(FREE if kind == "free" else present)
            old = tree.get(path, ("100644", "m1 0"))
            tree[path] = (old[0], f"{rng.choice(['m1', 'm2'])} {rng.random()}")
        elif kind == "reads":  # a check starts to read a file, which its row may not name
            path = rng.choice(SCRIPTS)
            tree[path] = (tree[path][0], " ".join(tree[path][1].split()[:2] + [rng.choice(POOL[:5])]))
        elif kind == "add":
            tree[rng.choice(NEW)] = ("100644", f"m1 {rng.random()}")
        elif kind == "delete":
            tree.pop(rng.choice([p for p in present if p not in SCRIPTS]))
        elif kind == "rename":
            stats["case with a rename"] += 1
            tree[rng.choice(NEW + POOL)] = tree.pop(rng.choice([p for p in present if p not in SCRIPTS]))
        elif kind == "mode":
            path = rng.choice(present)
            tree[path] = ("100755" if tree[path][0] == "100644" else "100644", tree[path][1])
        elif kind == "just":
            just[rng.choice([*CHECKS, "one", "two", "V", "free", "comment", "helper"])] += 1
        else:
            just["order"] = tuple(rng.sample(CHECKS, len(CHECKS)))
        if len(tree) < 4:
            tree["other/two"] = ("100644", "m1 0")
    return tree, just


def draw_history(rng, stats):
    """[(parent, world)]: a line with side branches; a commit can bring an old world back."""
    tree = {path: ("100644", f"m1 {i}") for i, path in enumerate(POOL + SCRIPTS + FREE)}
    just = {**dict.fromkeys([*CHECKS, "one", "two", "V", "free", "comment", "helper"], 0), "order": CHECKS, "indirect": rng.random() < 0.5}
    commits, tip = [(None, (tree, just))], 0
    for _ in range(rng.randint(2, 5)):
        if tip and rng.random() < 0.3:  # the same batch, built again
            tree, just = commits[tip][1]
            commits.append((commits[tip][0], ({**tree, FREE[0]: ("100644", f"m1 {rng.random()}")}, just)))
            tip = len(commits) - 1
            continue
        parent = rng.randrange(len(commits)) if rng.random() < 0.25 else tip
        world = commits[rng.randrange(len(commits))][1] if rng.random() < 0.15 else change(rng, commits[parent][1], stats)
        commits.append((parent, world))
        tip = len(commits) - 1
    return commits


def write_history(repo, commits):
    subprocess.run(["git", "init", "-q", "--bare", str(repo)], check=True)
    out = []
    for number, (parent, (tree, just)) in enumerate(commits):
        out.append(f"commit refs/heads/c{number}\nmark :{number + 1}\ncommitter t <t@t> {1700000000 + number} +0000\ndata 1\nx")
        out.append(f"from :{parent + 1}\ndeleteall" if parent is not None else "")
        for path, (mode, text) in {**tree, "justfile": ("100644", justfile(just))}.items():
            out.append(f"M {mode} inline {path}\ndata {len(text.encode())}\n{text}")
    script = "\n".join(line for line in out if line) + "\n"
    subprocess.run(["git", "--git-dir", str(repo), "fast-import", "--quiet"], input=script.encode(), check=True)
    names = subprocess.run(["git", "--git-dir", str(repo), "rev-parse", *(f"c{n}" for n in range(len(commits)))], check=True,
                           stdout=subprocess.PIPE).stdout.decode().split()
    return names


def ancestors(commits, tip):
    while tip is not None:
        yield tip
        tip = commits[tip][0]


def invisible(old, new):
    """Whether two worlds differ only in what no stand-in sees."""
    (tree, just), (tree2, just2) = old, new
    hidden = ("order", "comment", "free")
    return ({p: v for p, v in tree.items() if not p.startswith("other/")} == {p: v for p, v in tree2.items() if not p.startswith("other/")}
            and {k: v for k, v in just.items() if k not in hidden} == {k: v for k, v in just2.items() if k not in hidden})


def reason(why):
    """The reason without names; a changed input gives its kind."""
    if "an input changed" not in why:
        return why.split(": ")[0]
    key = why.split(": ", 1)[1].split(", ")[0]
    kind = re.match(r"just \w+|names|skill|commit|entry", key)
    return f"changed {kind.group() if kind else 'file'}"


# (event, tip, full, verdict of each run). The commits 1 and 2 are the same batch, built two times on commit 0.
FIXED = {
    "a red run on the first build of the batch": [("gate", 0, False, "green"), ("gate", 1, True, "red"), ("gate", 2, False, "green")],
    "a red run on another tip, whose files are others": [("gate", 0, False, "green"), ("gate", 1, True, "red"), ("gate", 0, False, "green")],
    "a run without an end between the green one and now": [("gate", 0, False, "green"), ("gate", 1, True, "started"), ("gate", 1, False, "green")],
    "a red run while the row says all": [("gate", 0, False, "green"), ("row", 0, False, ""), ("gate", 1, False, "red"), ("row", 0, False, ""),
                                         ("gate", 2, False, "green")],
    "the newest result is lost": [("gate", 0, False, "green"), ("gate", 1, True, "green"), ("lose", 0, False, ""), ("gate", 1, False, "green")],
    # Each script reads FREE[0], which no row names, and commit 1 changes it.
    "a read that no row names": [("unnamed", 0, False, ""), ("gate", 0, False, "green"), ("gate", 1, False, "green")],
    # The same read, and commit 1 deletes the file, so only the search in commit 0 can name it.
    "a read that no row names, of a deleted file": [("unnamed", 0, True, ""), ("gate", 0, False, "green"), ("gate", 1, False, "green")],
    # Each row lists the names in `docs` only; each script reads the content of docs/a.md, and commit 1 changes that.
    "a read of a file of which the row has the name only": [("name only", 0, False, ""), ("gate", 0, False, "green"), ("gate", 1, False, "green")],
    # Each check runs the recipe `one`. Commit 1 changes the recipe that `one` calls, commit 2 a variable of that recipe.
    "a change behind a recipe": [("recipes", 0, False, ""), ("gate", 0, False, "green"), ("gate", 1, False, "green"), ("gate", 2, False, "green")],
    # `age` puts the next gate at 24 hours and that many seconds after the newest run of each check.
    "the edge of the 24 hours": [("gate", 0, False, "green"), ("age", -1, False, ""), ("gate", 0, False, "green"), ("age", 0, False, ""),
                               ("gate", 0, False, "green"), ("age", 1, False, ""), ("gate", 0, False, "green")],
    # Each check asks for NEW[0], and the commits 1 and 2 add it.
    "a file that was not there": [("new", 0, False, ""), ("gate", 0, False, "green"), ("gate", 1, False, "green")],
}


def play(lcm, rng, folder, stats, script=()):
    """One case, drawn or with the steps of `script`. Returns the first broken law, or None."""
    commits = draw_history(rng, stats)
    if script:
        tree, just = commits[0][1]
        path = {"new": NEW[0], "name only": "docs/a.md"}.get(script[0][0], FREE[0])
        if script[0][0] in ("unnamed", "name only"):
            tree = {**tree, **{name: ("100644", f"m1 0 {path}") for name in SCRIPTS}}
        worlds = [({**tree, path: ("100644", f"m1 {n}")}, just) for n in (1, 2)]
        if script[0][0] == "unnamed" and script[0][2]:
            worlds[0][0].pop(path)
        if script[0][0] == "recipes":
            worlds = [(tree, {**just, name: 1}) for name in ("two", "V")]
        commits = [(None, (tree, just)), *((0, world) for world in worlds)]
    repo, store, skills = folder / "repo.git", folder / "store", folder / "skills"
    tips = write_history(repo, commits)
    (skills / "tool").mkdir(parents=True)
    skill, main, version, clock = {"tool/run.py": "0"}, 0, 0, 1_800_000_000.0
    program = folder / "program"
    program.touch(0o755)
    lcm.PROGRAMS, lcm.FOR_ALL = (str(program),), ("entry", f"program:{program}")
    forced = {"new": {"reads": NEW[:1]}, "recipes": {"recipes": ("one",)}, "name only": {"reads": ["data/x"], "lists": ["docs"]}}.get(script[0][0], {}) if script else {}
    stands = {check: Stand(rng, check, **forced) for check in CHECKS}
    table = {check: lcm.Entry(*stand.entry) for check, stand in stands.items()}
    rows = {}  # the other row of a check, which `row` puts into the table
    always = None if script else rng.choice([None, None, CHECKS[0]])
    if always:
        table[always] = rng.choice(["it reads the date", None])
    ran = collections.defaultdict(list)  # check -> its runs, oldest first
    log = folder / "log"
    log.write_text("ok\n")
    position, age = 0, None
    for step in range(len(script) or rng.randint(4, 12)):
        event = script[step][0] if script else rng.choice(["gate"] * 9 + ["skill", "version", "main", "time", "log", "entry", "table", "half", "row", "row"])
        clock += rng.choice([60, 3600])
        runs = [run for check in CHECKS for run in ran[check]]
        if event == "skill":
            skill[rng.choice(["tool/run.py", "tool/new.py"])] = str(rng.random())
        elif event == "version":
            version += 1
        elif event == "main":
            main = rng.randrange(len(commits))
        elif event == "time":
            clock += rng.choice([11, 23, 25]) * 3600
        elif event == "log" and runs:
            run = rng.choice(runs)
            (run["place"] / "log").unlink(missing_ok=True)
            run["log"] = False
        elif event == "entry" and [run for run in runs if run["verdict"] == "green"]:
            # A lost red one leaves no trace, so only a green one is lost.
            run = rng.choice([run for run in runs if run["verdict"] == "green"])
            if rng.random() < 0.5:
                shutil.rmtree(run["place"])
                ran[run["check"]].remove(run)
            else:
                (run["place"] / "result.json").unlink(missing_ok=True)
                run["verdict"] = "gone"
        elif event == "row":  # from a list to `all`, and back
            for check in CHECKS if script else [rng.choice([c for c in CHECKS if c != always])]:
                table[check], rows[check] = rows.get(check, "no record yet"), table[check]
                stats["row changed to all or back"] += 1
        elif event == "lose":
            for check in CHECKS:
                if ran[check]:
                    (ran[check][-1]["place"] / "result.json").unlink()
                    ran[check][-1]["verdict"] = "gone"
        elif event == "table":
            check = rng.choice([c for c in CHECKS if c != always])
            old = table[check]
            table[check] = old if isinstance(old, str) else lcm.Entry(old.files + (rng.choice(["data/**", "docs/*.md"]),), *old[1:])
        elif event == "half":
            half = store / rng.choice(CHECKS) / ".new-half"
            half.mkdir(parents=True, exist_ok=True)
            (half / "log").write_text("ok\n")
        if event != "gate":
            age = script[step][1] if event == "age" else None
            continue
        position = rng.randrange(len(commits)) if rng.random() < 0.25 else min(position + rng.choice([0, 1, 1, 2]), len(commits) - 1)
        for path, text in skill.items():
            (skills / path).write_text(text)
        program.write_text(f"#!/bin/sh\necho {version}\n")
        lcm.versions.cache_clear()
        subprocess.run(["git", "--git-dir", str(repo), "update-ref", "refs/heads/main", tips[main]], check=True)
        full = rng.random() < 0.3  # GATE_FULL=1: it runs and stores all, and keeps nothing
        if script:
            _, position, full, forced = script[step]
        world, line = commits[position][1], set(ancestors(commits, position))
        for check in CHECKS:
            stand, entry = stands[check], table[check]
            clock = clock + 1 if age is None else ran[check][-1]["ended"] + DAY + age
            sees = stand.run(world, skill, main, version)
            proven = isinstance(entry, lcm.Entry)
            outside = lcm.outside_values(entry, repo, skills)
            now = lcm.inputs_at(repo, tips[position], check, entry, outside) if proven else {}
            # A check that always runs has a perfect result here, and runs all the same.
            found = (lcm.read_runs(store, repo, tips[position], check, entry) if proven
                     else [lcm.Run("green", clock - 1, "job", tips[position], now, True, True)])
            kept, why = lcm.decide(entry, now, found, clock)
            kept = None if full else kept
            if kept and not proven:
                return f"step {step}, {check} is kept, but it always runs: {entry}"
            same = {"world": world, "skill": dict(skill), "main": main, "version": version}
            where = f"step {step}, {check} on c{position}"
            if kept:
                run = next(run for run in ran[check] if run["ended"] == kept.ended)
                stats["kept"] += 1
                stats["kept again after a kept decision"] += run.get("kept", 0)
                stats["kept on a tip of an earlier gate"] += run["at"] != position
                run["kept"] = 1
                faults = {"it was not green": run["verdict"] != "green", "its log is gone": not run["log"],
                          "it is too old": not 0 <= clock - run["ended"] <= DAY, "its tip is no ancestor": run["at"] not in line,
                          "the check saw something else": run["sees"] != sees, "its entry was another": run["entry"] != entry,
                          "a newer run is not green": any(other["ended"] > run["ended"] and other["verdict"] != "green" for other in ran[check])}
                if faults["the check saw something else"] and any(
                        lcm.unnamed(entry, tree, lambda path: tree[path][1]) for tree in (run["world"][0], world[0])):
                    stats["kept wrongly, and the search names the unnamed file"] += 1
                    faults["the check saw something else"] = False
                if any(faults.values()):
                    return f"{where} is kept from c{run['at']}, but {', '.join(name for name, bad in faults.items() if bad)}"
                continue
            stats[f"runs again: {reason(why)}"] += not full
            last = ran[check][-1] if ran[check] else None
            if (not full and proven and last and last["verdict"] == "green" and last["log"] and clock - last["ended"] <= DAY and last["at"] in line
                    and last["entry"] == entry and last["skill"] == skill and (last["main"], last["version"]) == (main, version) and not stand.whole_justfile
                    and invisible(last["world"], world)):
                return f"{where} runs again ({why}), but nothing changed that a check can see since c{last['at']}"
            verdict = forced if script else rng.choice(["green"] * 6 + ["red", "red", "started"])
            lcm.write_result(store, check, tips[position], f"job{step}", verdict, clock, outside, log)
            place = max((p for p in (store / check).iterdir() if not p.name.startswith(".")), key=lambda p: float(p.name.split("-")[0]))
            ran[check].append({"check": check, "at": position, "verdict": verdict, "ended": clock, "sees": sees, "log": True,
                               "entry": entry, "place": place, **same})
    return None


# (name, text of the map, its replacement). Each one must turn a law red.
FAULTS = [
    ("a missing entry is kept", 'entry or "it has no entry"', 'entry or ""'),
    ("a red result is kept", 'if run.verdict != "green":', 'if False:'),
    ("a changed file is not seen", 'if seen(path)}', 'if False}'),
    ("a new file in a listed folder is not seen", 'filter(matcher([g]), tree)', '()'),
    ("a new file is not seen", '[key for key in sorted({**now, **run.inputs})', '[key for key in sorted(run.inputs)'),
    ("the mode of a file is not seen", '{path: what for what, path in rows}', '{path: "0 " + what[7:] for what, path in rows}'),
    ("a changed skill script is not seen", 'values[key] = sha256(', 'values[key] = "" and sha256('),
    ("a moved main is not seen", 'values[key] = git(', 'values[key] = "" and git('),
    ("a recipe behind another recipe is not seen", 'if re.search(r"\\bjust\\b(?![-\\w])", text):', 'if False:'),
    ("a variable of a recipe is not seen", '    todo += [("variable", v)', '    [("variable", v)'),
    ("the line of the check is not seen", 'if owner == check:', 'if False:'),
    ("a changed entry is not seen", 'values = {"entry": repr(tuple(entry)), ', 'values = {"entry": "", '),
    ("a result of any age is kept", '<= MAX_AGE_S', '< 1e12'),
    ("a result is kept a second too long", '<= MAX_AGE_S', '<= MAX_AGE_S + 1'),
    ("a result of exactly 24 hours is not kept", '<= MAX_AGE_S', '< MAX_AGE_S'),
    ("a result without a log is kept", 'if not run.log:', 'if False:'),
    ("a result of no ancestor is kept", 'if not run.ancestor:', 'if False:'),
    ("a red run on another tip is passed over", 'if run.verdict != "green":', 'if run.verdict != "green" and run.ancestor:'),
    ("a new version of a program is not seen", '**versions(PROGRAMS)}', '**dict.fromkeys(versions(PROGRAMS), "")}'),
    ("a result of 3 days is kept", '<= MAX_AGE_S', '<= 3 * MAX_AGE_S'),
    ("a file that no row names is not reported", 'return sorted(pair for pair in words', 'return sorted(pair for pair in ()'),
    ("a lost result is passed over", 'runs.append(Run("gone"', '(Run("gone"'),
    ("every check always runs", '        return run, ""', '        return None, "never"'),
]


def cases(lcm, seed, count, stats):
    """The first broken law, or None."""
    for name, script in [*FIXED.items(), *((number, ()) for number in range(count))]:
        with tempfile.TemporaryDirectory(prefix="test-keep-") as folder:
            problem = play(lcm, random.Random(f"{seed}/{name}"), Path(folder), stats, script)
        if problem:
            return f"case {name}: {problem}"
    return None


def run_gates(runner, rng, folder, stats):
    """One line of gates through the runner. Returns the first broken law, or None."""
    tree, store = folder / "tree", folder / "store"
    for place in ("scripts", "target", "docs/Testing/ModelChecking"):  # the map lists the last one
        (tree / place).mkdir(parents=True)
    git = ["git", "-C", str(tree), "-c", "user.name=t", "-c", "user.email=t@t"]
    names = CHECKS[:4]  # the last one has no row
    rows = f"{names[0]!r}: Entry(files=('{names[0]}.txt',), outside=('env:SHARE',)), {names[1]!r}: Entry(files=('{names[1]}.txt',)), "
    (tree / "scripts/lane-check-map.py").write_text(f"{SOURCE}\nENTRIES = {{{rows}{names[2]!r}: 'it reads the date'}}\n")
    (tree / "scripts/side-by-side.py").write_text(runner)
    (tree / "justfile").write_text("cargo-free-checks:\n    #!/usr/bin/env bash\n" + "".join(f"    check tree {n} target/{n}.log ok cat\n" for n in names))
    (tree / ".gitignore").write_text("target\n__pycache__\n")
    for name in names:
        (tree / f"{name}.txt").write_text("green 0")
    subprocess.run([*git, "init", "-q"], check=True)
    last, count = {}, collections.Counter()  # check -> (verdict, text of its file, job) of its newest run; its runs
    todo = 'read -r how n <"$1.txt"; echo "$how $n ${SHARE-none} ${OTHER-none}"; while [ -e "target/hang-$1" ]; do sleep 0.05; done; [ "$how" = green ] && echo ok'
    args = [word for n in names for word in (n, f"target/{n}.log", "ok", "5", "bash", "-c", todo, "bash", n)]
    for step in range(rng.randint(3, 6)):
        job, how = f"job{step}", rng.choice(["keep", "keep", "keep", "full", "lane"])
        for name in rng.sample(names, rng.randint(0, 2)):
            (tree / f"{name}.txt").write_text(f"{rng.choice(['green', 'green', 'red'])} {step}")
        stop = rng.choice([signal.SIGTERM, signal.SIGKILL]) if how != "lane" and rng.random() < 0.3 else None
        if stop:  # the first check hangs, and has a new text so that it runs; the next gate finds that text again
            (tree / f"{names[0]}.txt").write_text(f"green stop{step}")
            (tree / f"target/hang-{names[0]}").touch()
        drawn = {key: value for key in ("SHARE", "OTHER") if (value := rng.choice([None, "1", "1", "2"]))}
        share, other = (drawn.get(key, "none") for key in ("SHARE", "OTHER"))
        sees = {names[0]: f"{share} none", names[1]: "none none", names[2]: f"{share} {other}", names[3]: f"{share} {other}"}
        texts = {name: f"{(tree / f'{name}.txt').read_text()} {sees[name]}" for name in names}
        subprocess.run([*git, "add", "-A"], check=True)
        subprocess.run([*git, "commit", "-q", "--allow-empty", "-m", "x"], check=True)
        tip = subprocess.run([*git, "rev-parse", "HEAD"], check=True, stdout=subprocess.PIPE).stdout.decode().strip()
        kept_file = folder / f"kept{step}"
        env = {**{key: value for key, value in os.environ.items() if key not in ("SHARE", "OTHER")}, **drawn, "HOLON_CHECKS_AT_ONCE": "3"}
        if how != "lane":  # `just lane-checks` gives no store
            env.update({"HOLON_CHECK_STORE": str(store), "HOLON_CHECK_GIT": str(tree / ".git"), "HOLON_CHECK_TIP": tip,
                        "HOLON_CHECK_JOB": job, "HOLON_CHECK_KEEP": "1" if how == "keep" else "", "HOLON_CHECK_KEPT": str(kept_file)})
        with open(folder / "out", "wb") as out:
            gate = subprocess.Popen([sys.executable, "scripts/side-by-side.py", "cargo-free-checks", "red checks", "50", "", *args], cwd=tree, env=env,
                                    stdout=out, stderr=subprocess.STDOUT)
        old = last.get(names[0], ("", "", "", ""))
        stats["runner: runs again for its variable alone"] += (how == "keep" and old[0] == "green" and old[1] != texts[names[0]]
                                                               and old[1].split()[:2] == texts[names[0]].split()[:2])
        kept = {n: {"job": last[n][2], "tip": last[n][3]} for n in names[:2] if how == "keep" and last.get(n, ("",))[0] == "green" and last[n][1] == texts[n]}
        ran = [n for n in names if n not in kept]
        stored = lambda n: len([p for p in (store / n).iterdir() if not p.name.startswith(".")]) if (store / n).is_dir() else 0
        if stop:  # the other checks end first, so only the hanging one is stopped
            end = time.monotonic() + 30
            while any(stored(n) < count[n] + 2 for n in ran[1:]) and time.monotonic() < end:
                time.sleep(0.05)
            gate.send_signal(stop)
        code = gate.wait(60)
        (tree / f"target/hang-{names[0]}").unlink(missing_ok=True)
        output, verdict = (folder / "out").read_text(), {n: "started" if stop and n == names[0] else texts[n].split()[0] for n in ran}
        for n in ran if how != "lane" else ():
            last[n] = (verdict[n], texts[n], job, tip)
            count[n] += 1 if verdict[n] == "started" else 2
        stats["runner: kept"] += len(kept)
        stats["runner: a red check"] += "red" in verdict.values()
        stats["runner: a stopped gate"] += stop == signal.SIGTERM
        stats["runner: a killed gate"] += stop == signal.SIGKILL
        stats["runner: a lane with a variable that a row lacks"] += how == "lane" and "OTHER" in drawn
        red = [n for n in ran if verdict[n] == "red"]
        want = {signal.SIGTERM: 143, signal.SIGKILL: -9}[stop] if stop else 1 if red else 0
        faults = {f"exit {code}, not {want}": code != want}
        faults["the file of the kept checks"] = (json.loads(kept_file.read_text()) if kept_file.exists() else {}) != kept
        faults["the runs in the store"] = any(stored(n) != count[n] for n in names)
        if not stop:
            blocks = [f"{texts[n]}\nok\nKEPT {n} \\(green in {kept[n]['job']} on {kept[n]['tip']}, 0.0 h ago\\)\n" if n in kept
                      else f"{texts[n]}\nok\nPASS {n}\n" if verdict[n] == "green" else f"{texts[n]}\nFAIL {n} \\(exit 1\\)\n" for n in names]
            whole = "(?:RUNS .*\n)*" + "".join(blocks) + "cargo-free-checks: seconds per check: .*\n"
            whole += f"cargo-free-checks: red checks: {' '.join(red)}\n" if red else f"cargo-free-checks: {len(ran)} passed, {f'{len(kept)} kept, ' if kept else ''}0 skipped\n"
            faults["the output"] = not re.fullmatch(whole, output)
        if any(faults.values()):
            return f"gate {step}, {how}{f', {stop.name}' if stop else ''}, expects kept {kept}: {', '.join(name for name, bad in faults.items() if bad)}\n{output}"
    return None


# (name, text of the runner, its replacement). Each one must turn a law of `run_gates` red.
RUNNER_FAULTS = [
    ("a check gets each variable of the gate", "check.env = table.environment(table.ENTRIES.get(check.name), os.environ)", "check.env = dict(os.environ)"),
    ("a lane check gets each variable", "    for check in checks:\n        check.env = ", "    for check in checks:\n        check.env = dict(os.environ) if not store else "),
    ("a changed variable is not seen", "self.outside[check.name] = self.map.outside_values(entry, self.git)",
     "self.outside[check.name] = {**self.map.outside_values(entry, self.git), 'env:SHARE': ''}"),
    ("the start of a check is not stored", 'store.write(check, "started")', 'pass'),
    ("a check without an end is stored as green", 'store.write(check, "started")', 'store.write(check, "green")'),
    ("a red check is stored as green", 'if check.verdict.startswith("PASS") else "red"', 'if check.verdict else "red"'),
    ("a full gate keeps", 'env.get("HOLON_CHECK_KEEP") == "1"', 'True'),
    ("a check without a row is kept", "self.map.ENTRIES.get(check.name)\n", "self.map.ENTRIES.get(check.name, self.map.Entry())\n"),
    ("a kept check is named PASS", 'check.verdict = f"KEPT {check.name} (', 'check.verdict = f"PASS {check.name} ('),
]


RUNNER_NEEDED = ("runner: kept", "runner: a red check", "runner: a stopped gate", "runner: a killed gate", "runner: a lane with a variable that a row lacks",
                 "runner: runs again for its variable alone")


def runner_cases(runner, seed, count, stats, needed=()):
    """The first broken law, or None. It draws `count` cases, and more while no case has a needed one."""
    for number in range(20 * count):
        if number >= count and all(stats[name] for name in needed):
            break
        with tempfile.TemporaryDirectory(prefix="test-keep-") as folder:
            problem = run_gates(runner, random.Random(f"runner/{seed}/{number}"), Path(folder), stats)
        if problem:
            return f"runner case {number}: {problem}"
    return None


KNOWN_REDS = "docs/Testing/KeystoneKnownReds.md"
# The checks with a list that run again after a new row there; each of them opens the file. The others with a list are kept.
READ_KNOWN_REDS = {"known-reds-fixture", "known-reds-property-checks", "featuremap", "gate-keystone-tour", "lane-nextest",
                   "select-tests-nextest-line", "windowed-gate-logs"}


def the_tree():
    """The recipes of this tree, and its files."""
    dump = json.loads(subprocess.run(["just", "--justfile", str(REPO / "justfile"), "--dump", "--dump-format", "json"], check=True,
                                     stdout=subprocess.PIPE).stdout)
    files = subprocess.run(["git", "-C", str(REPO), "ls-files", "-z"], check=True, stdout=subprocess.PIPE).stdout.decode().split("\0")[:-1]
    assert files, f"git lists no file here: {REPO}"
    return dump, dict.fromkeys(files, "old")


def interpreters(lcm, tree):
    """{interpreter: a script} of the scripts that the rows with a list read: by its first line, or written out as a path."""
    read, found = lcm.matcher([g for entry in lcm.ENTRIES.values() if not entry.always for g in entry.files if not g.endswith(".rs")]), {}
    for path in filter(read, tree):
        if Path(path).suffix not in ("", ".py", ".sh", ".bash"):
            continue
        text = (REPO / path).read_bytes().decode(errors="replace")
        first = re.match(r"#!(?:/usr/bin/env (?:-S )?)?(\S+)", text)
        found.update(dict.fromkeys([*(first.groups() if first else ()), *re.findall(r"/usr/bin/python\d[\w.]*", text)], path))
    return found


def recipe_problems(source):
    """In each recipe, with its own PATH, the runner can ask for every input outside the tree."""
    problems, dirs = [], os.environ["PATH"].split(os.pathsep)
    with tempfile.TemporaryDirectory(prefix="test-keep-") as folder:
        # A recipe that runs this test has its own stand-ins on PATH, and its own list of refused calls.
        env = {**os.environ, "PATH": os.pathsep.join(d for d in dirs if "/scripts/shims" not in d), "HOLON_CARGO_REFUSED": f"{folder}/refused"}
        tree = Path(folder, "tree")
        for name in ("scripts/shims", "docs/Testing/ModelChecking"):
            shutil.copytree(REPO / name, tree / name)
        for name in ("justfile", "scripts/side-by-side.sh", "scripts/python311"):
            shutil.copy2(REPO / name, tree / name)
        (tree / "scripts/lane-check-map.py").write_text(source)
        (tree / "scripts/side-by-side.py").write_text(ASK_ALL)
        (tree / "scripts/side-by-side.py").chmod(0o755)
        subprocess.run(["git", "init", "-q", str(tree)], check=True)
        for recipe in ("cargo-free-checks", "gate-arch"):
            done = subprocess.run(["just", recipe], cwd=tree, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            if done.returncode or b"asked for all" not in done.stdout:
                problems.append(f"{recipe}: the runner cannot ask for the inputs outside the tree: {done.stdout.decode()[-400:]}")
    return problems


ASK_ALL = """#!/usr/bin/env python3
import importlib.util
spec = importlib.util.spec_from_file_location("lane_check_map", "scripts/lane-check-map.py")
table = importlib.util.module_from_spec(spec)
spec.loader.exec_module(table)
for entry in table.ENTRIES.values():
    table.outside_values(entry, ".git")
print("asked for all")
"""


def row_problems(lcm):
    """A change of a file that the line of a check starts, or of an input outside the tree, makes the check run. Each
    interpreter of a script that a row reads is such an input, or comes with the system."""
    (dump, tree), problems = the_tree(), []
    problems += [f"{path} starts {name}, which PROGRAMS of the map does not name" for name, path in interpreters(lcm, tree).items()
                 if name not in (*lcm.PROGRAMS, "/bin/sh", "/bin/bash")]
    for name, entry in lcm.ENTRIES.items():
        if entry.always:
            continue
        line = " ".join(line for recipe in lcm.RECIPES for line in lcm.own_and_rest(dump["recipes"][recipe], name)[0])
        started = {word.removeprefix("./") for word in re.findall(r"[\w./-]+", line)} & set(tree)
        old = lcm.inputs(name, entry, tree, dump, dict.fromkeys(lcm.FOR_ALL + entry.outside, "old"))
        problems += [f"{name} starts {path}, but a change of it does not make it run" for path in sorted(started)
                     if lcm.inputs(name, entry, {**tree, path: "new"}, dump, dict.fromkeys(lcm.FOR_ALL + entry.outside, "old")) == old]
        problems += [f"a change of {key} does not make {name} run" for key in lcm.FOR_ALL + entry.outside
                     if lcm.inputs(name, entry, tree, dump, {**dict.fromkeys(lcm.FOR_ALL + entry.outside, "old"), key: "new"}) == old]
    return problems


def table_problems(lcm, fixture):
    """The table has one row for each check of the two recipes, and no other. `fixture` holds the accepted mentions."""
    dump, tree = the_tree()
    lines = [line for name in lcm.RECIPES for line in lcm.body_lines(dump["recipes"][name])]
    checks = {found.group(1) for found in map(lcm.CHECK_LINE.match, lines) if found}
    problems = [f"the table and the recipes differ: {name}" for name in sorted(checks ^ (set(lcm.ENTRIES) - {"archlint", "deny"}))]
    assert KNOWN_REDS in tree, KNOWN_REDS
    sees = {name for name, entry in lcm.ENTRIES.items() if not entry.always
            and lcm.inputs(name, entry, tree, dump, {}) != lcm.inputs(name, entry, {**tree, KNOWN_REDS: "new"}, dump, {})}
    problems += [f"a new row in {KNOWN_REDS}: {name} {'runs' if name in sees else 'does not run'} again" for name in sorted(sees ^ READ_KNOWN_REDS)]
    accepted, reasons = lcm.read_mentions(fixture)
    problems += [f"{lcm.MENTIONS.name} gives no reason for {script}" for script in accepted if not reasons[script]]
    return problems + [f"{script} names {path}, which the row of {check} does not: name it there, or accept the mention (see scripts/lane-check-map.py)"
                       for script, paths in lcm.mentions(REPO).items() for path, checks in paths.items()
                       for check in sorted(checks - accepted.get(script, {}).get(path, set()))]


def fixture_problems(lcm, rng, count):
    """A mention or a reason that the fixture does not hold makes the table red, for that one alone."""
    text = lcm.MENTIONS.read_text()
    problems = table_problems(lcm, text)
    found, reasons = lcm.read_mentions(text)
    if not problems and lcm.write_mentions(found, reasons) != text:
        problems = [f"{lcm.MENTIONS.name} does not come back the same from read and write"]
    triples = sorted((script, path, check) for script, paths in found.items() for path, checks in paths.items() for check in checks)
    now = lcm.mentions(REPO)
    lcm.mentions = lambda root: now
    for script, path, check in rng.sample([t for t in triples if t[2] in now.get(t[0], {}).get(t[1], ())], count) if not problems else ():
        found[script][path].remove(check)
        without = table_problems(lcm, lcm.write_mentions(found, reasons))
        found[script][path].add(check)
        if len(without) != 1 or not without[0].startswith(f"{script} names {path}, which the row of {check} does not"):
            problems.append(f"without {script}, {path}, {check} in the fixture: {without}")
        without = table_problems(lcm, lcm.write_mentions(found, {**reasons, script: ""}))
        if without != [f"{lcm.MENTIONS.name} gives no reason for {script}"]:
            problems.append(f"without the reason of {script} in the fixture: {without}")
    return problems


def main():
    seed, count = os.environ.get("SEED") or str(random.randrange(10**6)), int(os.environ.get("CASES", "40"))
    failures, stats = fixture_problems(load(SOURCE), random.Random(f"fixture/{seed}"), 5), collections.Counter()
    failures += row_problems(load(SOURCE)) + recipe_problems(SOURCE)
    for name in ("/usr/bin/python3", "uv"):
        short = load(SOURCE)
        short.PROGRAMS = tuple(program for program in short.PROGRAMS if program != name)
        if [problem.split(" starts ")[1].split(",")[0] for problem in row_problems(short)] != [name]:
            failures.append(f"PROGRAMS without {name} stays green")
    old = ' if "/scripts/shims" not in d'
    assert SOURCE.count(old) == 1, old
    found = recipe_problems(SOURCE.replace(old, ""))
    print(f"planted fault 'the cargo of the recipe is asked': {found or 'NOT FOUND'}"[:600])
    if len(found) != 1 or "'cargo', '--version'" not in found[0]:
        failures.append(f"a question to the cargo that refuses stays green: {found}")
    problem = cases(load(SOURCE), seed, count, stats)
    failures += [problem] if problem else []
    for name, number in sorted(stats.items()):
        print(f"{number:6} {name}")
    print(f"seed {seed}: {count} cases")
    if not problem:
        needed = ["kept", "kept again after a kept decision", "kept on a tip of an earlier gate", "case with a rename", "row changed to all or back",
                  "kept wrongly, and the search names the unnamed file"]
        failures += [f"no case has: {name}" for name in needed if not stats[name]]
        for name, old, new in FAULTS:
            if SOURCE.count(old) != 1:
                failures.append(f"planted fault {name!r}: its text stands {SOURCE.count(old)} times in the map")
                continue
            found = cases(load(SOURCE.replace(old, new)), seed, 40 * count, collections.Counter())
            print(f"planted fault {name!r}: {found or 'NOT FOUND'}")
            failures += [] if found else [f"planted fault {name!r} stays green"]
    runner = (REPO / "scripts/side-by-side.py").read_text()
    stats = collections.Counter()
    problem = runner_cases(runner, seed, max(4, count // 4), stats, RUNNER_NEEDED)
    failures += [problem] if problem else [f"no case has: {name}" for name in RUNNER_NEEDED if not stats[name]]
    for name, number in sorted(stats.items()):
        print(f"{number:6} {name}")
    for name, old, new in RUNNER_FAULTS if not problem else ():
        assert runner.count(old) == 1, f"planted fault {name!r}: its text stands {runner.count(old)} times in the runner"
        found = runner_cases(runner.replace(old, new), seed, 20 * count, collections.Counter())
        print(f"planted fault {name!r}: {(found or 'NOT FOUND').splitlines()[0]}")
        failures += [] if found else [f"planted fault {name!r} stays green"]
    for failure in failures:
        print(f"FAIL {failure}  (SEED={seed})")
    print(f"test-keep-check-results: {len(failures)} failure(s)")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
