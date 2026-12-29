"""The TLC result cache of tlc.py gives the result that TLC gives on the same input, starts TLC
again only for an input it has not finished, and never keeps a crash or reads a damaged entry.
The oracle is a fake TLC that is a pure function of what TLC reads (the root module and the modules
it EXTENDS or INSTANCEs, transitively, the config, the options and the jar), started directly on
the whole spec folder. Each planted defect of PLANTED must turn a property red. No cargo, no java."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import itertools
import json
import os
import random
import shutil
import subprocess
import sys
import tempfile
import threading
from pathlib import Path
from types import SimpleNamespace

HERE = Path(__file__).resolve().parent
WALKS = 4
STEPS = 20
EDIT_CASES = 6

FAKE_TLC = r'''
import hashlib, json, os, re, signal, sys, time
args = sys.argv[1:]
if args == ["-version"]:
    sys.exit(print('openjdk version "27.0.1" 2026-10-24', file=sys.stderr))
jar = open(args[args.index("-cp") + 1], "rb").read()
opts = args[args.index("tlc2.TLC") + 1:]
at = opts.index("-metadir")
del opts[at:at + 2]
cfg = open(opts[opts.index("-config") + 1]).read()
root = opts[-1][:-len(".tla")]
calls = open(os.environ["FAKE_CALLS"], "a")
read, todo = {}, [root]
while todo:
    m = todo.pop()
    if m in read or m in ("Naturals", "Sequences", "TLC"):
        continue
    if not os.path.exists(m + ".tla"):
        calls.write(json.dumps({"root": root, "input": None}) + "\n")
        sys.exit(print(f"Error: Cannot find source file for module {m}.") or 150)
    read[m] = open(m + ".tla").read()
    words = re.findall(r"\w+|,", read[m])
    for k, w in enumerate(words):
        if w == "INSTANCE":
            todo.append(words[k + 1])
        if w == "EXTENDS":
            todo.append(words[k + 1])
            while k + 3 < len(words) and words[k + 2] == ",":
                k += 2
                todo.append(words[k + 1])
input_id = hashlib.sha256(json.dumps([jar.hex(), opts, cfg, sorted(read.items())]).encode()).hexdigest()
calls.write(json.dumps({"root": root, "input": input_id}) + "\n")
calls.close()
h = hashlib.sha256((input_id + os.environ.get("FAKE_SALT", "")).encode()).hexdigest()
time.sleep(float(os.environ.get("FAKE_SLEEP", "0")))
print(f"{int(h[:4], 16)} states generated, {int(h[4:8], 16)} distinct states found, 0 states left on queue.", flush=True)
mode = os.environ.get("FAKE_MODE")
if mode == "kill":
    os.kill(os.getpid(), signal.SIGKILL)
if mode == "crash":
    sys.exit(print("Error: TLC threw an unexpected exception.") or 255)
bit = lambda name: int(hashlib.sha256((h + name).encode()).hexdigest(), 16) % 3 == 0
for line in cfg.splitlines():
    kind, *names = line.split() or [""]
    for name in names if kind in ("INVARIANT", "PROPERTY") else ():
        if bit(name):
            print(f"Error: Invariant {name} is violated." if kind == "INVARIANT" else "Error: Temporal properties were violated.")
            print("State 1: <Initial predicate>\nState 2: <Next>")
            sys.exit(12 if kind == "INVARIANT" else 13)
if int(h[8:10], 16) % 5 == 0:
    print("Error: Deadlock reached.\nState 1: <Initial predicate>")
    sys.exit(11)
print("Model checking completed. No error has been found.")
'''

# (name, file, text, the planted text): each must turn a property red
PLANTED = [
    ("cache absent", "tlc.py", "stored = read_entry(entry_path)", "stored = None"),
    ("a module left out of the key, kept in the folder", "tlc.py",
     '"modules": sorted(modules.items()),', '"modules": sorted(modules.items())[1:],'),
    ("the config left out of the key", "tlc.py", '"cfg": cfg,', '"cfg": "",'),
    ("a crash stored", "tlc.py", "if found is None:", "if False:"),
    ("expected rows compared before the store", "run.py",
     """            if result != ("holds" if r.expected == "holds" else "violated"):""",
     """            body = "\\n".join(l for l in text.splitlines() if not l.startswith(("CMD:", "CACHED:")))
            if not COMPARED.setdefault((r.key, body), result == ("holds" if r.expected == "holds" else "violated")):"""),
]


def load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def modules_under_test(folder: Path, planted=None):
    """(run, tlc) loaded from copies in `folder`, with one planted defect or none."""
    folder.mkdir(parents=True)
    for file in ("run.py", "tlc.py"):
        text = (HERE / file).read_text()
        if planted and planted[1] == file:
            assert text.count(planted[2]) == 1, planted
            text = text.replace(planted[2], planted[3])
            if file == "run.py":
                text = text.replace("def check_rows(", "COMPARED = {}\n\n\ndef check_rows(")
        (folder / file).write_text(text)
    tlc = load(f"tlc_{id(folder)}", folder / "tlc.py")
    run = load(f"run_{id(folder)}", folder / "run.py")
    run.tlc_runner = tlc
    return run, tlc


def fake_tlc(folder: Path) -> Path:
    folder.mkdir(parents=True, exist_ok=True)
    fake = folder / "java"
    fake.write_text(f"#!{sys.executable} -I\n{FAKE_TLC}")
    fake.chmod(0o755)
    return fake


@contextlib.contextmanager
def env(**values):
    saved = {k: os.environ.get(k) for k in values}
    os.environ.update({k: v for k, v in values.items() if v is not None})
    for k in (k for k, v in values.items() if v is None):
        os.environ.pop(k, None)
    try:
        yield
    finally:
        for k, v in saved.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v


def body(text: str) -> list[str]:
    """The lines TLC printed: a log without its CMD or CACHED header lines."""
    return [line for line in text.splitlines() if not line.startswith(("CMD:", "CACHED:"))]


def verdict(code: int, lines: list[str]):
    return code, [line for line in lines if line.startswith("Error:")]


def calls(path: Path) -> list[dict]:
    return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []


def reads_the_same(data: bytes, other: bytes) -> bool:
    try:
        return json.loads(data) == json.loads(other)
    except ValueError:
        return False


def flipped(data: bytes, rng) -> bytes:
    """`data` with one bit changed, so that it reads as other values. A bit in the last digit of `seconds` can leave the number equal: that damages nothing."""
    for again in itertools.count():
        at = rng.randrange(len(data))
        other = data[:at] + bytes([data[at] ^ 1]) + data[at + 1:]
        if not reads_the_same(data, other):
            if again:
                print(f"flip: {again} drawn again", flush=True)
            return other


def test_a_flip_that_leaves_every_value_equal_is_no_damage():
    """Fixed case: the first drawn bit gives another text of the same number."""
    with tempfile.TemporaryDirectory() as tmp:
        _, tlc = modules_under_test(Path(tmp) / "tool")
        entry = Path(tmp) / "entry.json"
        tlc.write_entry(entry, {"exit": 0, "log": "", "seconds": 0.052687284882248026})
        data = entry.read_bytes()
        same = data.index(b"0.052687284882248026") + len(b"0.052687284882248026") - 1
        first = data[:same] + bytes([data[same] ^ 1]) + data[same + 1:]
        assert first != data and reads_the_same(data, first)
        draws = iter([same, 0])
        entry.write_bytes(flipped(data, SimpleNamespace(randrange=lambda _: next(draws))))
        try:
            tlc.read_entry(entry)
        except tlc.ToolError:
            return
        raise Red("a damaged entry was read")


class Red(AssertionError):
    pass


class Walk:
    """One spec folder in two workspaces, a jar, a copy of tlc.py and one cache, changed by drawn
    transitions; every run is checked against the fake TLC started directly on the whole folder."""

    def __init__(self, root: Path, planted, rng: random.Random):
        self.root, self.rng = root, rng
        self.run, self.tlc = modules_under_test(root / "tool", planted)
        self.fake = fake_tlc(root / "bin")
        self.jar = root / "tla2tools.jar"
        self.jar.write_bytes(b"jar 0")
        self.workspaces = [root / "ws1", root / "ws2/deeper"]
        self.ws = 0
        self.uses = {"M0": [("EXTENDS", "M1"), ("EXTENDS", "Naturals")], "M1": [("INSTANCE", "M2")], "M2": []}
        self.salt = {m: 0 for m in self.uses}
        self.configs = {"M0_x": 0, "M1_x": 0, "M2_x": 0}
        self.tlc_version = 0
        self.finished = set()
        self.entry_of = {}
        self.history = []
        self.runs = 0
        self.write()

    def module_text(self, m):
        extends = [u for k, u in self.uses[m] if k == "EXTENDS"]
        lines = [f"---- MODULE {m} ----"]
        if extends:
            # a multi-line EXTENDS: every name after the first on its own line
            lines.append("EXTENDS " + ",\n    ".join(extends))
        lines += [f"\\* salt {self.salt[m]}", "VARIABLE x", "Init == x = 0"]
        for i, (k, u) in enumerate(self.uses[m]):
            if k == "INSTANCE":
                lines.append(f"I{i} == INSTANCE {u}" if i % 2 else f"Next == x' = x /\\ (INSTANCE {u}).Init")
        return "\n".join(lines + ["===="]) + "\n"

    def write(self):
        for ws in self.workspaces:
            specs = ws / "specs"
            if specs.exists():
                shutil.rmtree(specs)
            specs.mkdir(parents=True)
            for m in self.uses:
                (specs / f"{m}.tla").write_text(self.module_text(m))
            for c, salt in self.configs.items():
                (specs / f"{c}.cfg").write_text(f"INIT Init\nNEXT Next\n\\* {salt}\n")

    def red(self, why):
        raise Red(f"{why}; transitions: {self.history}")

    def direct(self, config, add, extra, **fake_env):
        """(exit, printed lines, input id) of the fake TLC on the whole folder, as TLC would be given it."""
        folder = self.root / "direct"
        if folder.exists():
            shutil.rmtree(folder)
        shutil.copytree(self.workspaces[self.ws] / "specs", folder)
        (folder / "run.cfg").write_text((folder / f"{config}.cfg").read_text() + add)
        cmd = [str(self.fake), "-cp", str(self.jar), "tlc2.TLC", "-metadir", str(folder / "states"),
               "-workers", "2", "-fp", "0", *extra, "-config", "run.cfg", f"{config.split('_')[0]}.tla"]
        with env(FAKE_CALLS=str(self.root / "direct-calls"), **fake_env):
            done = subprocess.run(cmd, cwd=folder, capture_output=True, text=True)
        return done.returncode, done.stdout.splitlines(), calls(self.root / "direct-calls")[-1]["input"]

    def entries(self):
        return set((self.root / "cache").glob("*.json"))

    def tlc_run(self, config, add, extra, name=None):
        self.runs += 1
        ws = self.workspaces[self.ws]
        self.run.HERE = ws / "specs"
        (ws / "out").mkdir(exist_ok=True)
        return self.run.tlc(self.jar, ws / "out", config, add, name or f"r{self.runs}", extra)

    def draw_input(self):
        return (self.rng.choice(sorted(self.configs)), self.rng.choice(["", "INVARIANT P1\n", "INVARIANT P1 P2\nPROPERTY L\n"]),
                self.rng.choice([(), ("-lncheck", "final"), ("-deadlock",)]))

    def check(self, inp, mode=None, fresh=False):
        """One run of `inp`: its result is the direct run's, it starts TLC iff its input is not finished (or
        `fresh`), and it stores only a complete verdict."""
        config, add, extra = inp
        want_code, want_lines, input_id = self.direct(config, add, extra)
        key = (input_id, self.tlc_version)
        if mode and (fresh or key not in self.finished):
            want_code, want_lines, _ = self.direct(config, add, extra, FAKE_MODE=mode)
        before, started = self.entries(), len(calls(self.root / "calls"))
        self.tlc.FRESH = fresh
        try:
            with env(FAKE_MODE=mode):
                code, log, _, cached = self.tlc_run(config, add, extra)
        except self.tlc.ToolError as e:
            self.red(f"{inp}: ToolError {e}")
        finally:
            self.tlc.FRESH = False
        started = len(calls(self.root / "calls")) - started
        if (code, body(log.read_text())) != (want_code, want_lines):
            self.red(f"{inp}: result {code} {body(log.read_text())} differs from TLC on the same input: {want_code} {want_lines}")
        if started != (0 if key in self.finished and not fresh else 1):
            self.red(f"{inp}: TLC started {started} times, input {'finished' if key in self.finished else 'new'}"
                     f"{', fresh' if fresh else ''}" + (" (TLC started again for an input that it had already finished)"
                                                         if key in self.finished and started else ""))
        complete = want_code in (0, 11, 12, 13) and input_id is not None
        self.record(inp, key, complete, self.entries() - before, key in self.finished)
        return key, complete, cached

    def record(self, inp, key, complete, new, finished):
        """A complete verdict of a new input is stored once; nothing else is stored."""
        if new and not complete:
            self.red(f"{inp}: a run without a complete verdict was stored: {new}")
        if complete and not finished and len(new) != 1:
            self.red(f"{inp}: a complete verdict of a new input gave {len(new)} new entries")
        if complete:
            self.finished.add(key)
            self.entry_of.update({key: e for e in new})

    def step(self, kind):
        self.history.append(kind)
        rng = self.rng
        if kind == "edit module":
            self.salt[rng.choice(sorted(self.uses))] += 1
        elif kind == "edit config":
            self.configs[rng.choice(sorted(self.configs))] += 1
        elif kind == "add module":
            m = f"M{len(self.uses)}"
            self.uses[m], self.salt[m] = [], 0
            if rng.random() < 0.5:
                self.configs[f"{m}_x"] = 0
        elif kind == "add use":
            names = sorted(self.uses)
            i = rng.randrange(len(names))
            # a use of a module that does not exist yet makes TLC fail until "add module" creates it
            target = rng.choice(names[i + 1:] + [f"M{len(self.uses)}"])
            self.uses[names[i]].append((rng.choice(["EXTENDS", "INSTANCE"]), target))
        elif kind == "jar":
            self.jar.write_bytes(f"jar {rng.random()}".encode())
        elif kind == "tlc.py":
            path = Path(self.tlc.__file__)
            path.write_text(path.read_text() + f"# {rng.random()}\n")
            self.tlc_version += 1
        elif kind == "workspace":
            self.ws = 1 - self.ws
        elif kind == "run":
            for _ in range(rng.randint(1, 3)):
                self.check(self.draw_input())
        elif kind in ("crash", "kill"):
            inp = self.draw_input()
            self.configs[inp[0]] += 1
            self.write()
            self.check(inp, mode=kind)
            self.check(inp)
        elif kind == "concurrent":
            self.concurrent(self.draw_input())
        elif kind == "damage":
            self.damage(self.draw_input())
        elif kind == "fresh":
            inp = self.draw_input()
            self.check(inp)
            self.check(inp, fresh=True)
        elif kind == "fresh differs":
            self.fresh_differs(self.draw_input())
        else:
            raise AssertionError(kind)
        self.write()

    def concurrent(self, inp):
        config, add, extra = inp
        want_code, want_lines, input_id = self.direct(config, add, extra)
        finished = (input_id, self.tlc_version) in self.finished
        before, started = self.entries(), len(calls(self.root / "calls"))
        results = []
        names = [f"r{self.runs}a", f"r{self.runs}b"]
        with env(FAKE_SLEEP="0.3"):
            threads = [threading.Thread(target=lambda n=n: results.append(self.tlc_run(config, add, extra, n))) for n in names]
            for t in threads:
                t.start()
            for t in threads:
                t.join()
        started = len(calls(self.root / "calls")) - started
        got = [(code, body(log.read_text())) for code, log, _, _ in results]
        if len(results) != 2 or any(g != (want_code, want_lines) for g in got):
            self.red(f"{inp} twice at once: {got}, TLC on the same input: {want_code} {want_lines}")
        if started > (0 if finished else 2):
            self.red(f"{inp} twice at once: {started} starts of an input {'finished' if finished else 'new'}")
        complete = want_code in (0, 11, 12, 13) and input_id is not None
        self.record(inp, (input_id, self.tlc_version), complete, self.entries() - before, finished)
        self.check(inp)

    def damage(self, inp):
        key, complete, _ = self.check(inp)
        if not complete:
            return
        entry = self.entry_of[key]
        data = entry.read_bytes()
        how = self.rng.choice(["flip", "truncate", "exit"])
        if how == "flip":
            entry.write_bytes(flipped(data, self.rng))
        elif how == "truncate":
            entry.write_bytes(data[:len(data) // 2])
        else:
            stored = json.loads(data)
            entry.write_text(json.dumps({**stored, "exit": stored["exit"] + 1}))
        try:
            self.tlc_run(*inp)
        except self.tlc.ToolError as e:
            if str(entry) not in str(e):
                self.red(f"{inp}: the error of a damaged entry ({how}) does not name {entry}: {e}")
        else:
            self.red(f"{inp}: a damaged entry ({how}) gave no ToolError")
        entry.unlink()
        self.finished.discard(key)

    def fresh_differs(self, inp):
        """--fresh with a TLC that now gives another verdict on the same input names the stored entry."""
        key, complete, _ = self.check(inp)
        if not complete:
            return
        salt = str(self.rng.random())
        old, salted = self.direct(*inp), self.direct(*inp, FAKE_SALT=salt)
        differs = verdict(*old[:2]) != verdict(*salted[:2])
        self.tlc.FRESH = True
        try:
            with env(FAKE_SALT=salt):
                self.tlc_run(*inp)
        except self.tlc.ToolError as e:
            if not differs or str(self.entry_of[key]) not in str(e):
                self.red(f"{inp}: --fresh error {e} for verdicts {verdict(*old[:2])} and {verdict(*salted[:2])}")
        else:
            if differs:
                self.red(f"{inp}: --fresh got {verdict(*salted[:2])} where the entry holds {verdict(*old[:2])}, no error")
        finally:
            self.tlc.FRESH = False


TRANSITIONS = ("edit module", "edit config", "add module", "add use", "jar", "tlc.py", "workspace", "run", "run",
               "run", "crash", "kill", "concurrent", "damage", "fresh", "fresh differs")
# a fixed walk first: every transition once, each followed by a run of every config
FIXED_WALK = ["run", "run", "edit module", "run", "edit config", "run", "crash", "kill", "workspace", "run", "jar", "run",
              "tlc.py", "run", "add use", "run", "add module", "run", "concurrent", "damage", "fresh", "fresh differs"]


def walk(planted, kinds, rng):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        with env(TLC_CACHE_DIR=str(root / "cache"), FAKE_CALLS=str(root / "calls"), TLC_JAVA=str(root / "bin/java")):
            w = Walk(root, planted, rng)
            for kind in kinds:
                w.step(kind)
                if kind != "run":
                    for config in sorted(w.configs):
                        w.check((config, "", ()))


def differential_walks(planted=None):
    """Raises Red at the first run whose result, TLC start count or store breaks the cache contract."""
    walk(planted, FIXED_WALK, random.Random(0))
    seed = random.randrange(2**32)
    print(f"differential_walks: seed {seed}, {WALKS} walks of {STEPS} steps", flush=True)
    rng = random.Random(seed)
    for _ in range(WALKS):
        walk(planted, [rng.choice(TRANSITIONS) for _ in range(STEPS)], rng)


def test_a_cached_run_gives_what_tlc_gives_and_starts_tlc_once_per_input():
    differential_walks()


class Models:
    """Models A, B, C with configs of one to three invariant rows each, all in one spec folder."""

    def __init__(self, rng: random.Random, single=False):
        self.rows = {}
        for m in "ABC":
            for c in range(1 if single else rng.randint(1, 2)):
                config = f"{m}_c{c}"
                for p in range(1 if single else rng.randint(1, 3)):
                    self.rows[f"{config}.P{p}"] = rng.choice(["holds", "violated", "Deadlock reached"])

    def write(self, specs: Path):
        specs.mkdir(parents=True, exist_ok=True)
        for m in "ABC":
            (specs / f"{m}.tla").write_text(f"---- MODULE {m} ----\nEXTENDS Naturals\nInit == TRUE\n====\n")
        for key in self.rows:
            (specs / f"{key.split('.')[0]}.cfg").write_text("INIT Init\n")

    def row_list(self, run):
        return [run.Row(key, key.split(".")[0], None, "INVARIANT", (key.split(".")[1],), expected, "drawn row")
                for key, expected in self.rows.items()]


def report(run, root: Path, rows, cache: Path, calls_file: Path):
    """(result per row, mismatches, roots of the TLC starts) of run.check_rows."""
    out = root / f"out{random.random()}"
    (out / "states").mkdir(parents=True)
    numbers, before = {}, len(calls(calls_file))
    with env(TLC_CACHE_DIR=str(cache), FAKE_CALLS=str(calls_file)), contextlib.redirect_stdout(io.StringIO()):
        mismatches = run.check_rows(root / "tla2tools.jar", out, numbers, rows)
    return ({r.key: numbers[f"{r.key}.result"] for r in rows}, sorted(mismatches),
            {c["root"] for c in calls(calls_file)[before:]})


def edit_cases():
    """(models, edits): a fixed case of single-row configs whose row flips to the other expectation and back,
    then EDIT_CASES drawn ones of four edits of one row's expectation each."""
    rng = random.Random(0)
    fixed = Models(rng, single=True)
    yield fixed, [("A_c0.P0", "violated" if fixed.rows["A_c0.P0"] == "holds" else "holds"),
                  ("A_c0.P0", fixed.rows["A_c0.P0"])]
    seed = random.randrange(2**32)
    print(f"edit_cases: seed {seed}, {EDIT_CASES} cases", flush=True)
    rng = random.Random(seed)
    for _ in range(EDIT_CASES):
        models = Models(rng)
        yield models, [(key, rng.choice(["holds", "violated", "Deadlock reached"]))
                       for key in rng.choices(sorted(models.rows), k=4)]


def expected_row_edits(planted=None):
    """An edit of one model's expected rows starts no TLC run of another model, and the report after it is
    the report of a run with an empty cache."""
    for models, edits in edit_cases():
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            run, _ = modules_under_test(root / "tool", planted)
            truth, _ = modules_under_test(root / "truth")
            (root / "tla2tools.jar").write_text("jar")
            models.write(root / "specs")
            run.HERE = truth.HERE = root / "specs"
            with env(TLC_JAVA=str(fake_tlc(root / "bin"))):
                report(run, root, models.row_list(run), root / "cache", root / "calls")
                for key, expected in edits:
                    models.rows[key] = expected
                    got = report(run, root, models.row_list(run), root / "cache", root / "calls")
                    want = report(truth, root, models.row_list(truth), root / f"empty{random.random()}", root / "truth-calls")
                    if got[:2] != want[:2]:
                        raise Red(f"{key} expects {expected}: report {got[:2]}, with an empty cache {want[:2]}")
                    if got[2] - {key[0]}:
                        raise Red(f"{key} expects {expected}: TLC started for the models {sorted(got[2] - {key[0]})}")


def test_an_edit_of_one_models_expected_rows_runs_no_other_model_and_reports_the_new_expectation():
    expected_row_edits()


def test_each_planted_defect_turns_a_property_red():
    green = []
    for planted in PLANTED:
        try:
            (expected_row_edits if planted[1] == "run.py" else differential_walks)(planted)
        except Red as e:
            print(f"RED ({planted[0]}): {str(e)[:600]}", flush=True)
        else:
            green.append(planted[0])
    assert not green, f"planted defects that no property finds: {green}"


if __name__ == "__main__":
    assert sys.argv[1:] == [], f"usage: {sys.argv[0]}"
    for name, test in sorted(globals().items()):
        if name.startswith("test_"):
            test()
    print("PASS")
