#!/usr/bin/env python3
"""Property check of scripts/lane-check-map.py, which decides which path-scoped checks a lane diff runs, and of the
recipes that use it.

Run: `scripts/python311 scripts/test-lane-check-map.py` (SEED=<n>, CASES=<n>, default 200). Needs Python >= 3.11
(archlint reads TOML). The drawn cases call the map in this process; the recipes run for closed lists of cases. Properties:
- P1 every file `archlint --all` reads in this tree (archlint.py collect_all_files) and every file under archlint/
  selects archlint: a lane that skips archlint never skips a file archlint would judge;
- P2 a path drawn inside a check's scope selects the check, and a path drawn outside it does not;
- P3 a drawn diff (a list of inside and outside paths) gets `run` iff one of its paths is inside, and the CLI prints
  `<check> skipped: diff touches none of <globs>` with every glob of the scope otherwise;
- P4 the CLI refuses an unknown check with a non-zero exit;
- P5 a diff that renames a path out of a check's scope runs the check: the path list that `just lane-checks`
  computes from a jj repo still reaches the rename's source;
- P6 the two Python path selectors list both the source and the destination of a rename;
- P7 every file that a recorded run of a step opened (scripts/fixtures/lane-check-opened.txt) or that a spec anchors selects the
  step, and for drawn sets of changed paths a step is skipped only when no opened file of it is in the set;
- P8 `just lane-checks`, run for a diff in a scratch repo whose scripts are stubs, runs a mapped cargo-free step iff
  a changed path is in its scope, names each step it does not run as skipped and never as passed, runs every other
  step, and is red exactly when a step that ran is red; `just deny` and `just analyze-arch` run by their scopes too;
  a diff that touches the justfile, the map, its test or its recording runs every step and asks the map nothing;
- P9 `just cargo-free-checks` without a list, and as `prepush`, `landing-gate` and the integrate gate call it, runs
  every step whatever the diff; with a name that is no skippable step it is red and runs nothing;
- P10 `just lane-checks` with a map that gives no verdict on a step (no output, another text, a crash) is red or runs the step.
- P11 a map that gives no verdict on one check only makes `just lane-checks` red with a line that names the check and the
  answer; `just cargo-free-checks <step>` is red when the map has no skip line for it;
- P12 `just cargo-free-checks` and `just gate-arch` with one step that has no kind, or a word that is no kind, are red,
  name the step and start nothing;
- P13 the steps with a kind that may be skipped are the ones with a recording and a scope, and no step whose recording
  holds a Rust file is of the kind `script`;
- P14 a call of `check` without a kind makes both recipes red in each form of the call that bash accepts;
- P15 `just lane-checks` runs the test of select-tests.py whatever a broken select-tests.py lists.
- P16 `just lane-checks` is red, and names the step, when a recipe that it calls exits non-zero, or exits 0 without the
  last line that its step waits for.
- P17 the step share-sink-docs names exactly the changed documents that hold its phrase, whatever bytes stand around it.
PBT fit (property-based-testing/reference/when-to-use-pbt.md): the input is a set of paths with a crisp oracle (the
scope's membership, and archlint's own file list for P1), so it fits. Fixed near misses run first through P2.
"""
import importlib.util
import json
import os
import random
import re
import shlex
import shutil
import subprocess
import tempfile
import sys
from pathlib import Path

assert sys.version_info >= (3, 11), f"archlint needs Python >= 3.11, running {sys.version}"

REPO = Path(__file__).resolve().parent.parent
SCRIPT = REPO / "scripts/lane-check-map.py"


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


lcm = load("lane_check_map", SCRIPT)
archlint = load("archlint", REPO / "archlint/archlint.py")
select_tests = load("select_tests", REPO / "scripts/select-tests.py")
cover_diff = load("tests_cover_diff", REPO / "scripts/flow-checks/tests-cover-diff.py")
sys.path.insert(0, str(REPO / "docs/Testing/ModelChecking"))  # run.py imports its sibling tlc.py
run_specs = load("model_checking_run", REPO / "docs/Testing/ModelChecking/run.py")
STATIC_RENAMES = [("crates/a b/src/l\u00fcge.rs", "docs/z \u00fc/l\u00fcge.rs"), ("deny.toml", "notes/deny.toml")]

# (check, path, selected)
STATIC = [
    ("archlint", "Cargo.toml", True),
    ("archlint", "README.md", True),
    ("archlint", "archlint/rules/no-unwrap.yml", True),
    ("archlint", "crates/a/src/lib.rs", True),
    ("archlint", "frontends/gpui/Cargo.toml", True),
    ("archlint", "Cargo.lock", False),
    ("archlint", "crates/a/README.md", False),
    ("archlint", "docs/Testing/TimingCritical.md", False),
    ("archlint", "crates/a/src/lib.rs.orig", False),
    ("archlint", "guests/cooklang/src/lib.rs", False),
    ("archlint", "scripts/lane-check-map.py", False),
    ("deny", "Cargo.lock", True),
    ("deny", "frontends/holon-worker/Cargo.lock", True),
    ("deny", "guests/testkit/Cargo.toml", True),
    ("deny", "deny.toml", True),
    ("deny", "deny.toml.bak", False),
    ("deny", "crates/a/src/lib.rs", False),
    ("deny", "Cargo.lockfile", False),
    ("deny", ".cargo/config.toml", True),
    ("deny", "justfile", True),
    ("compile-shape", "crates/holon-app/tests/new_suite.rs", True),
    ("compile-shape", "crates/holon-app/tests/new_suite/part.rs", False),
    ("compile-shape", "crates/holon-app/src/lib.rs", False),
    ("target-gc", "frontends/blit/linuxfb/kindle/test-armv7.sh", True),
    ("target-gc", "frontends/blit/src/lib.rs", False),
]

SPECS = "docs/Testing/ModelChecking"
FREE, ARCH = "cargo-free-checks", "gate-arch"
RECIPES = {name: subprocess.run(["just", "--justfile", str(REPO / "justfile"), "--show", name],
                                capture_output=True, text=True, check=True).stdout for name in (FREE, ARCH)}
KINDS = ("tree", "scoped", "script")
# (indent, kind, step, green last line, command) of each step line
STEP_LINE = re.compile(rf"^( *)check (?:({'|'.join(KINDS)}) )?([\w-]+) target/\S+ '([^']+)' (?:\\\n *)?(.*)$", re.M)
STEPS = {name: {step: (kind, command) for _, kind, step, _, command in STEP_LINE.findall(text)} for name, text in RECIPES.items()}
# step -> a last line that its recipe takes for green
GREEN = {step: last.split("|")[0].replace("*", "0") for text in RECIPES.values() for _, _, step, last, _ in STEP_LINE.findall(text)}
# recipe that lane-checks calls -> (step, a last line that lane-checks takes for green)
CALLED = {recipe: (step, last.split("|")[0].replace("*", "0")) for _, _, step, last, command in STEP_LINE.findall(
    subprocess.run(["just", "--justfile", str(REPO / "justfile"), "--show", "lane-checks"], capture_output=True, text=True, check=True).stdout)
    for recipe in re.findall(r"\bjust ([\w-]+)", command)}
LANE_STEPS = {"machete": "machete", "arch-validate": "arch-validate", "deny": "deny", "analyze-arch": "archlint"}


def body(recipe, step):
    """The step's command, or the body of the function that is its command."""
    command = STEPS[recipe].get(step, ("", ""))[1]
    function = re.search(rf"^    {re.escape(command)}\(\) \{{\n(.*?)^    \}}$", RECIPES[recipe], re.M | re.S)
    return function.group(1) if function else command


def green_line(script, self_check=False):
    """What the stub of `script` prints last, with or without `--self-check`: the green line of the step that runs it so."""
    call = re.compile(rf"{re.escape(script)}(?![\w-])(?P<own> --self-check)?")
    lines = [GREEN[step] for recipe, steps in STEPS.items() for step in steps
             if (m := call.search(body(recipe, step))) and bool(m["own"]) == self_check]
    return lines[0] if lines else ""


def starts(step):
    """What the step starts in the scratch repo: each script with its arguments, a function's body included."""
    command = body(FREE, step)
    return [" ".join(part.split()) for part in re.findall(rf"(?:scripts|{re.escape(SPECS)})/[^&\n]+\.(?:py|sh)\b[^&\n]*",
                                                         command.replace("./scripts/python311 ", ""))]


def recorded():
    """step -> the names that the recording holds; one that ends in `/` stands for every file below it."""
    opened = {}
    for line in (REPO / "scripts/fixtures/lane-check-opened.txt").read_text().splitlines():
        if not line.startswith("#"):
            step, name = line.split("\t")
            opened.setdefault(step, []).append(name)
    return opened


OPENED = recorded()
# The test of the program that lists the changed paths: it runs for every diff.
LIST_TEST = "select-tests-fork-point"
STEP_SCRIPTS = {step: starts(step) for step in [*OPENED, LIST_TEST] if step != "deny"}
TRIGGER, CACHE, FIXTURE, PROPERTIES, TOUR = "model-checking-trigger", "model-checking-cache", "known-reds-fixture", "known-reds-property-checks", "gate-keystone-tour"
SPEC_TEXT = "\n".join(p.read_text() for p in sorted((REPO / SPECS).iterdir()) if p.suffix in (".tla", ".py", ".txt"))
HOME_BY = "crates/holon-api/src/live_data/home_by.rs"
BOOT_FAULT = "crates/holon-integration-tests/src/pbt/composed/boot_fault.rs"
CORPUS = "crates/holon-integration-tests/hand-authored-regressions/fixture-logs-2026-07-31/new.log.zst"
REGISTRY = "docs/Testing/KeystoneKnownReds.md"

WORDS = ["a", "holon-core", "src", "tests", "x_y", "gpui", "lib", "v2"]
EXTS = [".rs", ".md", ".py", ".toml", ".lock", ".yml", ".txt", ""]
ROOTS = ["crates", "frontends", "docs", "scripts", "guests", "archlint", ".github", "assets"]


def draw_inside(rng, check):
    """A path that one glob of the scope matches by construction."""
    glob = rng.choice(lcm.SCOPES[check])
    out, parts = [], glob.split("/")
    for i, part in enumerate(parts):
        if part == "**":
            out += [rng.choice(WORDS) for _ in range(rng.randint(1 if i == len(parts) - 1 else 0, 3))]
        else:
            out.append(part.replace("*", rng.choice(WORDS)))
    return "/".join(out)


def in_scope(check, path):
    """The scope written as plain path tests, independent of the glob translation."""
    parts = path.split("/")
    if check == "archlint":
        return (parts[0] in ("crates", "frontends") and len(parts) > 1 and (path.endswith(".rs") or parts[-1] == "Cargo.toml")
                or len(parts) == 1 and (path == "Cargo.toml" or path.endswith(".md"))
                or parts[0] == "archlint" and len(parts) > 1
                or path == "scripts/python311")
    if check == "deny":
        return parts[-1] in ("Cargo.toml", "Cargo.lock") or path in ("deny.toml", "justfile") or (
            path.startswith(".cargo/") or len(parts) == 1 and path.startswith("rust-toolchain"))
    if path == "justfile" or path.startswith("scripts/"):
        return True
    if check in (FIXTURE, PROPERTIES, TOUR):
        return path in (REGISTRY, BOOT_FAULT) or path.startswith(
            ("docs/Testing/known-red-evidence/", "crates/holon-integration-tests/hand-authored-regressions/"))
    if check in ("python311", "archlint-baseline", "archlint-test-modules", "lane-check-map") and path.startswith("archlint/"):
        return True
    if check == "target-gc":
        return path.startswith("frontends/blit/linuxfb/")
    if check == "compile-shape":
        return path == "Cargo.toml" or path.startswith(".cargo/") or (
            len(parts) == 4 and (parts[0], parts[2]) == ("crates", "tests") and path.endswith(".rs"))
    if path.startswith(SPECS + "/") and check in (TRIGGER, CACHE, "model-checking-keystroke-rows", "lane-check-map", "copy-tree"):
        return True
    return check == TRIGGER and (
        path.startswith(("crates/holon-net/nets/", "crates/petri-workflow/", "crates/petri-net/", ".cargo/"))
        or path in ("Cargo.toml", "Cargo.lock") or len(parts) == 1 and path.startswith("rust-toolchain")
        or path in SPEC_TEXT and path.endswith(".rs") and path.startswith(("crates/", "frontends/")))


def draw_any(rng):
    depth = rng.randint(0, 4)
    dirs = ([rng.choice(ROOTS)] if depth else []) + [rng.choice(WORDS) for _ in range(depth - 1)]
    name = rng.choice(["Cargo.toml", "Cargo.lock", "deny.toml", "python311", rng.choice(WORDS) + rng.choice(EXTS)])
    return "/".join(dirs + [name])


def draw_rename(rng, check):
    """A rename from inside the scope to a path outside it."""
    dst = draw_any(rng)
    while in_scope(check, dst):
        dst = draw_any(rng)
    return draw_inside(rng, check), dst


def draw_renames(rng, count):
    """(check, src, dst) of `count` renames out of a check's scope whose paths can lie side by side in one repo."""
    files, folders, renames = set(), set(), []
    for src, dst in STATIC_RENAMES:
        files |= {src, dst}
        folders |= {parent.as_posix() for p in (src, dst) for parent in Path(p).parents}
    while len(renames) < count:
        check = rng.choice(sorted(lcm.SCOPES))
        pair = draw_rename(rng, check)
        above = {parent.as_posix() for p in pair for parent in Path(p).parents}
        if files & {*pair, *above} or folders & set(pair) or above & set(pair):
            continue
        files |= set(pair)
        folders |= above
        renames.append((check, *pair))
    return renames


def renamed_paths(renames):
    """The changed paths of a scratch jj repo whose one change is `renames`: (what the lane-checks recipe computes,
    jj_changed, chain_paths)."""
    shown = subprocess.run(["just", "--justfile", str(REPO / "justfile"), "--show", "lane-checks"],
                           capture_output=True, text=True, check=True).stdout
    command = re.sub(r"\{\{ *base *\}\}", "@-", re.search(r"changed=\$\((.*)\)", shown).group(1))
    command = command.replace("scripts/select-tests.py", str(REPO / "scripts/select-tests.py"))
    with tempfile.TemporaryDirectory() as repo:
        run = lambda *argv: subprocess.run(argv, cwd=repo, capture_output=True, text=True, check=True).stdout
        run("jj", "git", "init", ".")
        root = Path(repo)
        for i, (src, _) in enumerate(renames):
            (root / src).parent.mkdir(parents=True, exist_ok=True)
            (root / src).write_text(f"fn moved_{i}() {{}}\n" * 8)
        run("jj", "commit", "-m", "base")
        for src, dst in renames:
            (root / dst).parent.mkdir(parents=True, exist_ok=True)
            (root / src).rename(root / dst)
        recipe = run("bash", "-c", command).splitlines()
        run("jj", "commit", "-m", "rename")
        cwd = os.getcwd()
        os.chdir(repo)
        try:
            [(_, chain)] = cover_diff.chain_paths("@--", "@-")
            return recipe, select_tests.jj_changed("@--"), chain
        finally:
            os.chdir(cwd)


# One check of each kind and the two that are no step, each with a path inside its scope and one outside.
CLI_CASES = [(check, [path]) for check, inside in (("archlint", "Cargo.toml"), ("deny", "Cargo.lock"),
                                                   ("model-checking-trigger", "Cargo.lock"), ("windowed-gate-proof", "scripts/a.sh"))
             for path in (inside, "docs/a.md")]


def cli(check, paths):
    return subprocess.run([sys.executable, str(SCRIPT), check], input="\n".join(paths), capture_output=True, text=True)


STUB_BODY = {
    ".py": "#!/usr/bin/env python3\nimport json, os, sys\nstart = ' '.join([{rel!r}, *sys.argv[1:]])\nopen({ran!r}, 'a').write(start + '\\n')\nprint({own!r} if sys.argv[1:] == ['--self-check'] else {last!r})\n"
           "sys.exit(json.load(open({red!r})).get(start, 0))\n",
    ".sh": "#!/bin/sh\nstart=\"{rel}${{*:+ $*}}\"\necho \"$start\" >>'{ran}'\necho {quoted}\ncase $(cat '{red}') in *'\"'\"$start\"'\": '*) exit 3 ;; esac\n",
}
LIVE_SCRIPTS = ("scripts/lane-check-map.py", "scripts/select-tests.py", "scripts/jj_read.py", "scripts/side-by-side.sh",
                "scripts/side-by-side.py")
RED_EXIT = 3
# Files of the base commit that no recipe starts, so a drawn diff may delete or rename them.
DATA_FILES = [HOME_BY, BOOT_FAULT, CORPUS, REGISTRY, "Cargo.toml", "crates/a/src/lib.rs", "docs/notes.md"]


class ScratchRepo:
    """A jj repo with this tree's justfile, specs, lane-check-map.py and select-tests.py. Every other script is a stub
    that records its start and exits RED_EXIT when the case makes it red, both by files, because the runner gives a check few variables; `cargo`, `uv` and the other recipes are stubs too."""

    def __init__(self, root):
        self.repo, self.bin, self.ran, self.red = root / "repo", root / "bin", root / "ran", root / "red"
        # The gate's recording shim runs the next `just` on PATH: below, that is this repo's own one, which would run the shim again.
        self.just = shutil.which("just", path=os.pathsep.join(
            d for d in os.environ["PATH"].split(os.pathsep) if Path(d).resolve() != REPO / "scripts/shims"))
        shutil.copytree(REPO / SPECS, self.repo / SPECS, ignore=shutil.ignore_patterns("__pycache__"))
        shutil.copy(REPO / "justfile", self.repo / "justfile")
        scripts = [p for folder in ("scripts", SPECS) for p in (REPO / folder).rglob("*")
                   if p.suffix in STUB_BODY]
        for path in scripts:
            rel = path.relative_to(REPO).as_posix()
            text = path.read_text() if rel in LIVE_SCRIPTS else STUB_BODY[path.suffix].format(
                rel=rel, ran=str(self.ran), red=str(self.red), last=green_line(rel), own=green_line(rel, True), quoted=shlex.quote(green_line(rel)))
            self.write(rel, text, 0o755)
        for rel in DATA_FILES:
            self.write(rel, f"{rel}\n" * 8)
        self.write(".gitignore", "target/\n__pycache__/\n")
        self.write("scripts/python311", '#!/bin/sh\nexec python3 "$@"\n', 0o755)
        self.bin.mkdir()
        self.tool("cargo", "exit 0")
        self.tool("uv", 'while [ "$1" != python ]; do shift; done\nshift\nexec python3 "$@"')
        last = " ".join(f"{recipe}) echo {shlex.quote(line)} ;;" for recipe, (_, line) in CALLED.items())
        self.tool("just", f'case $1 in cargo-free-checks|lane-checks|--show) exec "{self.just}" "$@" ;; esac\n'
                  f"""echo "just $*" >>'{self.ran}'\nRED=$(cat '{self.red}')\n"""
                  """case $RED in *'"quiet '"$1"'": '*) exit 0 ;; *'"just '"$1"'": '*) rc=3 ;; *) rc=0 ;; esac\n"""
                  f'case $1 in {last} *) ;; esac\nexit $rc')
        self.jj("git", "init", ".")
        self.jj("describe", "-m", "base")
        self.root = self.base = self.commit("@")
        self.jj("bookmark", "create", "main", "-r", "@")

    def write(self, rel, text, mode=0o644):
        path = self.repo / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        path.chmod(mode)

    def tool(self, name, body):
        (self.bin / name).write_text(f"#!/bin/sh\n{body}\n")
        (self.bin / name).chmod(0o755)

    def jj(self, *argv):
        return subprocess.run(["jj", *argv], cwd=self.repo, capture_output=True, text=True, check=True).stdout

    def commit(self, rev):
        return self.jj("log", "--no-graph", "-r", rev, "-T", "commit_id").strip()

    def change(self, diff, map_text=None):
        """Applies `diff`: ("touch", path), ("delete", path) or ("rename", src, dst), to a base that holds `map_text` as its map."""
        self.jj("new", self.root)
        if map_text is not None:
            self.write(MAP, map_text, 0o755)
            self.jj("commit", "-m", "another map")
        self.base = self.commit("@-")
        for kind, path, *dst in diff:
            if kind == "delete":
                (self.repo / path).unlink()
            elif kind == "rename":
                self.write(dst[0], (self.repo / path).read_text())
                (self.repo / path).unlink()
            else:
                old = self.repo / path
                self.write(path, (old.read_text() if old.exists() else "") + "# touched\n", 0o755 if old.exists() else 0o644)

    def run(self, *argv, red=()):
        """(exit code, output lines, the scripts that started) of a command in the repo."""
        self.ran.write_text("")
        self.red.write_text(json.dumps({r: RED_EXIT for r in red}))
        child = {k: v for k, v in os.environ.items() if not k.startswith(("MODEL_CHECK_", "HOLON_JUST_", "LANE_REPO"))}
        child |= {"PATH": f"{self.bin}:{child['PATH']}", "RAN": str(self.ran)}
        r = subprocess.run(argv, cwd=self.repo, env=child, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        return r.returncode, r.stdout.splitlines(), self.ran.read_text().splitlines()


def diff_paths(diff):
    return [path for _, *paths in diff for path in paths]


# What a change of any script, or of the justfile, runs.
ALL = list(STEP_SCRIPTS)
# (diff, the steps that must run)
STATIC_DIFFS = [
    ([("touch", "crates/a/src/lib.rs")], []),
    ([("touch", HOME_BY)], [TRIGGER]),
    ([("touch", REGISTRY)], [FIXTURE, PROPERTIES, TOUR]),
    ([("touch", CORPUS)], [FIXTURE, PROPERTIES, TOUR]),
    ([("touch", BOOT_FAULT)], [FIXTURE, PROPERTIES, TOUR]),
    ([("rename", HOME_BY, "docs/home_by.rs")], [TRIGGER]),
    ([("rename", REGISTRY, "docs/Testing/Renamed.md")], [FIXTURE, PROPERTIES, TOUR]),
    ([("delete", CORPUS)], [FIXTURE, PROPERTIES, TOUR]),
    ([("touch", "Cargo.lock")], [TRIGGER]),
    ([("touch", "archlint/rules/new.yml")], ["python311", "archlint-baseline", "archlint-test-modules", "lane-check-map"]),
    ([("touch", "crates/a/tests/new_suite.rs"), ("touch", "docs/a.md")], ["compile-shape"]),
    ([("touch", "scripts/new-words.txt")], ALL),
    ([], []),
]
MAP = "scripts/lane-check-map.py"
# A diff that touches one of these can break the map or its test, so the map must not decide about it.
MAP_FILES = ["justfile", MAP, "scripts/test-lane-check-map.py", "scripts/fixtures/lane-check-opened.txt"]
ASKED = "the map was asked"
SKIPS_ALL = f"""#!/usr/bin/env python3
import os, sys
ENTRIES = {{}}
environment = lambda entry, variables: dict(variables)
if __name__ == "__main__":
    open(os.environ["RAN"], "a").write("{ASKED}\\n")
    print(sys.argv[1], "skipped: diff touches none of a")
"""


def opened_files():
    """step -> the files of this tree that OPENED and, for the trigger, the `Models:` anchors name."""
    opened = {step: [name for name in names if not name.endswith("/")]
              + [p.relative_to(REPO).as_posix() for name in names if name.endswith("/")
                 for p in (REPO / name).rglob("*") if p.is_file() and "__pycache__" not in p.parts]
              for step, names in OPENED.items()}
    opened[TRIGGER] += sorted({path for path, _ in run_specs.MODELS_ANCHOR.findall(SPEC_TEXT)})
    return opened


def kind_problems():
    """P13."""
    kinds = {step: kind for step, (kind, _) in STEPS[FREE].items()}
    skippable = {step for step, kind in kinds.items() if kind in ("scoped", "script")}
    problems = [f"P13 {what} {sorted(got)}, skippable steps {sorted(skippable)}" for what, got in (
        ("recorded steps", set(STEP_SCRIPTS) - {LIST_TEST}), ("scopes", set(lcm.SCOPES) - {"archlint", "deny"})) if got != skippable]
    return problems + [f"P13 {step} opens {name} and is of the kind script" for step, names in OPENED.items()
                       for name in names if name.endswith(".rs") and kinds.get(step) == "script"]


def unkinded_problems(repo, rng):
    """P12: every step without its kind, then one new step with a drawn word at a drawn place of each recipe."""
    problems = []
    live = (REPO / "justfile").read_text()
    # (recipe, the start of a step's line, its broken form, the step to name)
    cases = [(recipe, f"    check {kind} {step} target/", f"    check {step} target/", step)
             if kind else (recipe, f"    check {step} target/", f"    check {step} target/", step)
             for recipe, steps in STEPS.items() for step, (kind, _) in steps.items()]
    for recipe in STEPS:
        before = rng.choice([old for name, old, _, _ in cases if name == recipe])
        word = rng.choice(["", "trees ", "SCRIPT ", "check "])
        cases.append((recipe, before, f"    check {word}new-step target/new.log ./scripts/new.sh\n{before}", "new-step"))
    repo.change([])
    for recipe, old, new, step in cases:
        assert live.count(old) == 1, f"the justfile holds {live.count(old)} lines {old!r}"
        repo.write("justfile", live.replace(old, new))
        rc, out, ran = repo.run(repo.just, recipe)
        if rc == 0 or ran or not any(line.startswith(f"{recipe}: ") for line in out) or not any(step in line for line in out):
            problems.append(f"P12 {recipe} with the line {new.splitlines()[0].strip()!r}: exit {rc}, started {len(ran)}, output {out[:2]}")
    return problems


# How a recipe line can call `check`: what stands before the call, and what stands between the word and its arguments.
CALL_LEADS = ["    ", "    \t", '    [ -z "" ] && ', "    if true; then "]
CALL_GAPS = [" ", "  ", " \\\n        ", "\\\n        "]


def draw_unkinded_call(rng, lead, gap):
    """A call of `check` without a kind in one of the forms that bash accepts."""
    name = f"new-{rng.choice(WORDS).replace('_', '-')}"
    return f"{lead}check{gap}{name} target/new.log ./scripts/new.sh" + ("; fi" if "then" in lead else "")


def unkinded_form_problems(repo, rng):
    """P14: a step without a kind is refused in each form of the call, never passed."""
    problems = []
    live = (REPO / "justfile").read_text()
    repo.change([])
    for recipe, steps in STEPS.items():
        for lead in CALL_LEADS:
            for gap in CALL_GAPS:
                step, (kind, _) = rng.choice(sorted(steps.items()))
                before = f"    check {kind} {step} target/"
                call = draw_unkinded_call(rng, lead, gap)
                repo.write("justfile", live.replace(before, f"{call}\n{before}"))
                rc, out, _ = repo.run(repo.just, recipe)
                if rc == 0:
                    problems.append(f"P14 {recipe} with the call {call!r}: exit 0, {[line for line in out if 'new.log' in line]}")
    return problems


def draw_blind_selector(rng, live):
    """scripts/select-tests.py with a fault that leaves the script itself out of the changed paths."""
    kept = rng.choice(ROOTS[:3])
    old, new = rng.choice([('revset = f"fork_point(@ | {base})"', 'revset = "@"'),
                           ("    return sorted(paths)\n", f"    return sorted(p for p in paths if p.startswith({kept!r}))\n"),
                           ("    return sorted(paths)\n", "    return []\n")])
    assert live.count(old) == 1, old
    return live.replace(old, new)


def blind_selector_problems(repo, rng):
    """P15: a diff that breaks the list of changed paths still runs the test of that list."""
    problems = []
    live = (REPO / "scripts/select-tests.py").read_text()
    for _ in range(6):
        repo.change([])
        broken = draw_blind_selector(rng, live)
        repo.write("scripts/select-tests.py", broken, 0o755)
        rc, _, ran = repo.run("just", "lane-checks", repo.base, red=STEP_SCRIPTS["select-tests-fork-point"])
        if rc == 0:
            fault = next(new for old, new in zip(live.splitlines(), broken.splitlines()) if old != new)
            problems.append(f"P15 select-tests.py with {fault.strip()!r}: lane-checks exit 0, "
                            f"its test started: {STEP_SCRIPTS['select-tests-fork-point'][0] in ran}")
    return problems


def lane_checks_problems(repo, diff, steps, red, map_text=None):
    """P8 for one diff whose steps to run are `steps`, with the scripts `red` red."""
    repo.change(diff, map_text)
    rc, out, ran = repo.run("just", "lane-checks", repo.base, red=red)
    label = f"P8 {diff} red={sorted(red)}"
    problems = []
    steps = {*steps, LIST_TEST}
    red_steps = {step for step in steps if set(STEP_SCRIPTS[step]) & set(red)}
    for step, scripts in STEP_SCRIPTS.items():
        skip = [line for line in out if line.startswith(f"{step} skipped: diff touches none of ")]
        verdicts = [line for line in out if re.fullmatch(rf"(PASS|FAIL) {step}( .*)?", line)]
        started = [s for s in scripts if s in ran]
        if step not in steps:
            if started or verdicts or len(skip) != 1:
                problems.append(f"{label}: {step} must be skipped, started {started}, verdicts {verdicts}, skip lines {len(skip)}")
        elif not started or skip or verdicts != [f"FAIL {step} (exit {RED_EXIT})" if step in red_steps else f"PASS {step}"]:
            problems.append(f"{label}: {step} must run, started {started}, verdicts {verdicts}, skip lines {skip}")
    for check, start in {"deny": "just deny", "archlint": "just analyze-arch"}.items():
        want = any(in_scope(check, p) or p in MAP_FILES for p in diff_paths(diff))
        if (start in ran) != want or (f"PASS {check}" in out) != want:
            problems.append(f"{label}: {check} must {'run' if want else 'be skipped'}, started {start in ran}")
    passed = {line.split()[1] for line in out if line.startswith("PASS ")}
    if missing := other_steps() - passed:
        problems.append(f"{label}: steps without a scope that did not pass: {sorted(missing)}")
    if ASKED in ran:
        problems.append(f"{label}: the map was asked")
    if (rc != 0) != bool(red_steps):
        problems.append(f"{label}: exit {rc}, red steps {sorted(red_steps)}\n" + "\n".join(out[-15:]))
    return problems


def called_recipe_problems(repo):
    """P16."""
    problems = []
    repo.change([("touch", "Cargo.lock"), ("touch", "Cargo.toml")])
    for recipe, step in LANE_STEPS.items():
        for how, code in (("just", RED_EXIT), ("quiet", 0)):
            rc, out, ran = repo.run("just", "lane-checks", repo.base, red=[f"{how} {recipe}"])
            if rc == 0 or f"just {recipe}" not in ran or f"FAIL {step} (exit {code})" not in out or f"lane-checks: red checks: {step}" not in out:
                problems.append(f"P16 {how} {recipe}, exit {code}: lane-checks exit {rc}, last {out[-1:]}")
    return problems


PHRASE = b"one-way projection sink"
AROUND = [b"", b"a word ", "\u00fc \u2192 ".encode(), b"\xff ", b"line\n" * 60000]
GAPS = [b" ", b"\n", b" \n\t"]


def draw_document(rng):
    """(the bytes of a document, whether it holds the phrase)"""
    held = rng.random() < 0.6
    text = PHRASE if held else rng.choice([b"", b"one-way projection, sink", b"projection sink", b"one-way \xc3\xbc projection sink"])
    text = rng.choice(GAPS).join((text.upper() if rng.random() < 0.3 else text).split(b" "))
    return rng.choice(AROUND) + text + b"\n" + rng.choice(AROUND), held


def share_sink_problems(repo, rng):
    """P17: the phrase between each pair of surroundings, then drawn documents."""
    documents = [(before + PHRASE + b"\n" + after, True) for before in AROUND for after in AROUND]
    documents += [draw_document(rng) for _ in range(40)]
    repo.change([])
    for i, (text, _) in enumerate(documents):
        (repo.repo / f"docs/share-{i}.md").write_bytes(text)
    want = {f"docs/share-{i}.md" for i, (_, held) in enumerate(documents) if held}
    rc, out, _ = repo.run("bash", "-uo", "pipefail", "-c", body(FREE, "share-sink-docs"))
    got = {line.split(": ")[0] for line in out if line.startswith("docs/")}
    wrong = sorted(want ^ got)
    return [f"P17 {len(wrong)} of {len(want)} documents: {[documents[int(re.search(r'[0-9]+', name).group())][0][:40] for name in wrong[:4]]}, "
            f"exit {rc}, last {out[-1:]}"] if wrong or rc == 0 else []


def other_steps():
    return set(STEPS[FREE]) - set(STEP_SCRIPTS)


def integrate_command():
    """The command that scripts/gate-integrate.sh gives its cargo-free step."""
    script = (REPO / "scripts/gate-integrate.sh").read_text()
    function = re.search(r"^step_command\(\) \{\n.*?^\}\n", script, re.M | re.S).group(0)
    return subprocess.run(["bash", "-c", f'{function}step_command featuremap; printf "%s\\n" "${{STEP_CMD[@]}}"'],
                          capture_output=True, text=True, check=True).stdout.splitlines()


# (output, exit code) of a map that gives no verdict on a step: neither `run` nor the step's skip line.
NO_VERDICT = [("", 0), ("", 1), ("run", 1), ("RUN", 0), ("Run.", 0), ("skipped", 0), ("Traceback", 0),
              ("archlint skipped: diff touches none of deny.toml", 0)]


def broken_map_problems(repo, output, code):
    """P10: a map that gives no verdict on a step makes `just lane-checks` red, or the step runs."""
    repo.change([], f"#!/usr/bin/env python3\nimport sys\nprint({output!r})\nsys.exit({code})\n")
    rc, out, ran = repo.run("just", "lane-checks", repo.base)
    unstarted = [s for scripts in STEP_SCRIPTS.values() for s in scripts if s not in ran]
    return [f"P10 a map that prints {output!r} and exits {code}: exit {rc}, not started {unstarted}"] if rc == 0 and unstarted else []


# check -> what starts when lane-checks runs it in full
MAPPED = {"archlint": ["just analyze-arch"], "deny": ["just deny"], **STEP_SCRIPTS}


def broken_check_problems(repo, check, output, code):
    """P11 for one check: the map is live for every other one, so a reader with a test of its own shows here."""
    main_line = 'if __name__ == "__main__":\n'
    live = SCRIPT.read_text()
    assert live.count(main_line) == 1
    broken = live.replace(main_line, f"if sys.argv[1:] == [{check!r}]:\n    print({output!r})\n    sys.exit({code})\n" + main_line)
    repo.change([], broken)
    label = f"P11 {check}: a map that prints {output!r} and exits {code}"
    problems = []
    rc, out, ran = repo.run("just", "lane-checks", repo.base)
    named = [line for line in out if line.startswith("lane-checks: ") and check in line and output.split("\n")[0] in line]
    if rc == 0 or not named:
        started = [s for s in MAPPED[check] if s in ran]
        problems.append(f"{label}: lane-checks exit {rc}, started {started}, lines that name check and answer {named}, last {out[-1:]}")
    if check in STEP_SCRIPTS and (code or not output.startswith(f"{check} skipped: ")):
        rc, out, ran = repo.run("just", "cargo-free-checks", check)
        if rc == 0 or not any(line.startswith("cargo-free-checks: ") and check in line for line in out):
            problems.append(f"{label}: cargo-free-checks {check} exit {rc}, last {out[-1:]}")
    return problems


def broken_check_cases():
    """(check, output, exit code): no output and another check's skip line for checks of each kind, each other shape once."""
    skip_line = lambda check: lcm.verdict(check, [])
    cases = [(check, output, 0) for check in ("archlint", "deny", TRIGGER, CACHE, FIXTURE, PROPERTIES)
             for output in ("", skip_line("archlint" if check != "archlint" else TRIGGER))]
    return cases + [(FIXTURE, skip_line(FIXTURE), 1), (FIXTURE, f"{skip_line(FIXTURE)}\nrun", 0), (FIXTURE, "run", 1), (FIXTURE, f"{FIXTURE} skipped", 0)]


def gate_problems(repo):
    """P9: an empty diff and a diff outside every scope, each on every path of a gate; then the refused lists."""
    problems = []
    every = [s for scripts in STEP_SCRIPTS.values() for s in scripts]
    for diff in ([], [("touch", "crates/a/src/lib.rs")]):
        repo.change(diff)
        for argv in (["just", "cargo-free-checks"], integrate_command(), [repo.just, "prepush"], [repo.just, "landing-gate"]):
            rc, out, ran = repo.run(*argv)
            missing = [s for s in every if s not in ran]
            unnamed = [step for step in STEP_SCRIPTS if f"PASS {step}" not in out]
            if rc != 0 or missing or unnamed or any(" skipped: " in line for line in out):
                problems.append(f"P9 {argv} on {diff}: exit {rc}, not started {missing}, no PASS line {unnamed}\n" + "\n".join(out[-10:]))
    for names in (["no-such-step"], [TRIGGER, "no-such-step"], ["fmt-check"], ["known-red-sites"], ["archlint"], [f"{TRIGGER}x"]):
        rc, out, ran = repo.run("just", "cargo-free-checks", *names)
        if rc == 0 or ran or not any(names[-1] in line for line in out):
            problems.append(f"P9 list {names}: exit {rc}, started {ran[:3]}, output {out[-3:]}")
    return problems


def report(failures, note):
    shown = {}
    for f in failures:
        shown.setdefault(f.split()[0], []).append(f)
    for prop, found in shown.items():
        print(*(f[:1500] for f in found[:9]), f"{prop}: {len(found)} failure(s)", sep="\n")
    print(f"test-lane-check-map: {len(failures)} failure(s) ({note})")
    sys.exit(1 if failures else 0)


def main():
    seed = int(os.environ.get("SEED", random.randrange(1 << 30)))
    cases = int(os.environ.get("CASES", 200))
    rng = random.Random(seed)
    failures = kind_problems()
    with tempfile.TemporaryDirectory() as scratch:
        repo = ScratchRepo(Path(scratch))
        failures += unkinded_problems(repo, rng)
        repo.write("justfile", (REPO / "justfile").read_text())
        failures += unkinded_form_problems(repo, rng)
        repo.write("justfile", (REPO / "justfile").read_text())
        failures += blind_selector_problems(repo, rng)
        for diff, steps in STATIC_DIFFS:
            failures += lane_checks_problems(repo, diff, steps, set())
        for path, red in zip(MAP_FILES, ({scripts[-1] for scripts in STEP_SCRIPTS.values() if scripts}, STEP_SCRIPTS["lane-check-map"], (), ())):
            failures += lane_checks_problems(repo, [("touch", path)], ALL, set(red), SKIPS_ALL)
        for output, code in NO_VERDICT:
            failures += broken_map_problems(repo, output, code)
    if set(OPENED) - set(lcm.SCOPES):
        report(failures, f"stopped before P1, a recorded check has no scope: SEED={seed}")

    read = [f.relative_to(archlint.REPO_ROOT).as_posix() for f in archlint.collect_all_files()]
    read += [p.relative_to(REPO).as_posix() for p in (REPO / "archlint").rglob("*") if p.is_file()]
    assert len(read) > 100, f"archlint reads only {len(read)} files: the oracle has nothing to judge"
    failures += [f"P1 archlint reads {p} but the map skips it" for p in read if not lcm.selects("archlint", p)]

    for check, path, want in STATIC:
        if lcm.selects(check, path) != want:
            failures.append(f"P2 static {check} {path}: want selected={want}")
    for _ in range(cases):
        for check in lcm.SCOPES:
            inside = draw_inside(rng, check)
            if not in_scope(check, inside) or not lcm.selects(check, inside):
                failures.append(f"P2 {check} {inside}: drawn inside, oracle={in_scope(check, inside)}")
            path = draw_any(rng)
            if lcm.selects(check, path) != in_scope(check, path):
                failures.append(f"P2 {check} {path}: map={lcm.selects(check, path)} oracle={in_scope(check, path)}")

    for i in range(cases + len(CLI_CASES)):
        check, diff = CLI_CASES[i] if i < len(CLI_CASES) else (
            rng.choice(sorted(lcm.SCOPES)), [draw_any(rng) for _ in range(rng.randint(0, 6))])
        want = "run" if any(in_scope(check, p) for p in diff) else (
            f"{check} skipped: diff touches none of {' '.join(lcm.SCOPES[check])}")
        got = [(0, lcm.verdict(check, diff))]
        if i < len(CLI_CASES):
            r = cli(check, diff)
            got.append((r.returncode, r.stdout.strip()))
        failures += [f"P3 {check} {diff}: got {g}, want {want!r}" for g in got if g != (0, want)]

    r = cli("no-such-check", ["Cargo.lock"])
    if r.returncode == 0:
        failures.append("P4 an unknown check exits 0")

    drawn = draw_renames(rng, cases)
    recipe, *selectors = renamed_paths(STATIC_RENAMES + [(src, dst) for _, src, dst in drawn])
    for check, src, dst in drawn:
        if (got := lcm.verdict(check, {src, dst} & set(recipe))) != "run":
            failures.append(f"P5 {check} rename {src} -> {dst}: got {got!r}, want 'run'")
    for src, dst in STATIC_RENAMES + [(src, dst) for _, src, dst in drawn]:
        failures += [f"P6 {name} rename {src} -> {dst}: lists {sorted({src, dst} & set(got))}, want both paths"
                     for name, got in zip(("jj_changed", "chain_paths"), selectors) if not {src, dst} <= set(got)]

    opened = {step: set(paths) for step, paths in opened_files().items()}
    for step, paths in opened.items():
        failures += [f"P7 {step} opens {p} but the map skips it" for p in paths if step not in lcm.SCOPES or not lcm.selects(step, p)][:3]
    pool = sorted({p for paths in opened.values() for p in paths})
    for _ in range(cases):
        changed = {rng.choice(pool) if rng.random() < 0.5 else draw_any(rng) for _ in range(rng.randint(0, 4))}
        for step, paths in opened.items():
            if step in lcm.SCOPES and lcm.verdict(step, changed) != "run" and (hit := changed & paths):
                failures.append(f"P7 {step} is skipped for {sorted(changed)} and opens {sorted(hit)}")

    with tempfile.TemporaryDirectory() as scratch:
        repo = ScratchRepo(Path(scratch))
        failures += gate_problems(repo)
        failures += called_recipe_problems(repo)
        failures += share_sink_problems(repo, rng)
        for check, output, code in broken_check_cases():
            failures += broken_check_problems(repo, check, output, code)

    report(failures, f"SEED={seed}, CASES={cases}, {len(read)} archlint files")


if __name__ == "__main__":
    main()
