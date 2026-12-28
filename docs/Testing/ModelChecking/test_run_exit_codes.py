"""run.py keeps its exit codes apart: 2 for every crash of the script itself,
never the 1 that means an outcome differs. Its --if-touched gate runs the specs
for a modelled file, skips otherwise, and never reads a broken anchor, a missing
tool or an empty path list as "nothing touched".
Without arguments it runs the tests that call no cargo, AT_ONCE at a time, each as its own program
(`--test <name>`); `--cargo` runs the others."""

from __future__ import annotations

import concurrent.futures
import contextlib
import functools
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
import time
from pathlib import Path

RUN = Path(__file__).resolve().parent / "run.py"
ROOT = RUN.parents[3]
MODELLED = "crates/holon-orgmode/src/di.rs"
SPEC_ANCHOR = "crates/holon-api/src/live_data/home_by.rs:home_diffs_with_progress"


def stub_java(folder: Path, version: str = "27.0.1") -> Path:
    """A `java` that only answers `-version`, for runs that start no TLC."""
    java = folder / "java"
    java.write_text(f'#!/bin/sh\necho \'openjdk version "{version}" 2026-10-24\' >&2\nexit 0\n')
    java.chmod(0o755)
    return java


def load_run():
    spec = importlib.util.spec_from_file_location("run", RUN)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def gate_args(root: Path, paths: str | None, tree: Path):
    """(argv, the variables) of run.py --if-touched of `tree` with a stub TLC_JAVA and a missing TLC jar:
    a run that starts TLC ends with exit 2 naming the jar, so it is told apart from a skip."""
    bin_dir = root / "bin"
    bin_dir.mkdir(exist_ok=True)
    changed = root / "changed.txt"
    if paths is not None:
        changed.write_text(paths)
    return ([str(tree / RUN.relative_to(ROOT)), "--out", str(root / "out"), "--if-touched", str(changed)],
            {"TLC_JAVA": str(stub_java(bin_dir)), "TLA2TOOLS_JAR": str(root / "no-jar")})


@contextlib.contextmanager
def placed(tree: Path, put: str | None):
    """An empty file at `put` in `tree` for the time of one run, and the folders made for it."""
    if put is None:
        yield
        return
    target = tree / put
    assert not target.exists(), f"{put} is a file of the decision tree, a run with it put there would change it"
    made = next(p for p in [*reversed(target.parents), target] if not p.exists())
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text("")
    try:
        yield
    finally:
        shutil.rmtree(made) if made != target else target.unlink()


def gate_process(root: Path, paths: str | None, tree: Path = ROOT, put: str | None = None):
    """The gate run as its own program, for the cases about its exit code and to compare with `gate`."""
    argv, variables = gate_args(root, paths, tree)
    with placed(tree, put):
        return subprocess.run([sys.executable, *argv], capture_output=True, text=True, env=dict(os.environ, **variables),
                              cwd=tree)


RUN_MODULES = {}
GATE_CALLS = []


def tree_run(tree: Path):
    """One run module per tree, whose `modelled_files` is read once: no test changes a spec or an anchor of a tree."""
    if tree not in RUN_MODULES:
        spec = importlib.util.spec_from_file_location(f"run_{len(RUN_MODULES)}", tree / RUN.relative_to(ROOT))
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        module.modelled_files = functools.cache(module.modelled_files)
        RUN_MODULES[tree] = module
    return RUN_MODULES[tree]


def gate(root: Path, paths: str | None, tree: Path = ROOT, put: str | None = None):
    """`gate_process` asked in this process: run.main() of `tree`'s run module with its argv, variables and folder.
    `put` names an empty file put in `tree` for this run only; it must be no spec and no anchor, as those are read once."""
    run = tree_run(tree)
    argv, variables = gate_args(root, paths, tree)
    saved = dict(os.environ), sys.argv, os.getcwd(), sys.stdout, sys.stderr
    out, err = io.StringIO(), io.StringIO()
    os.chdir(tree)
    try:
        if put is not None:
            anchors = {a.path for a in run.modelled_files(run.HERE)}
            assert not put.endswith(".tla") and put not in anchors, f"{put} is read once per tree, a run cannot change it"
        os.environ.update(variables)
        sys.argv = argv
        sys.stdout, sys.stderr = out, err
        with placed(tree, put):
            try:
                run.main()
                code = 0
            except SystemExit as e:
                code = e.code
    finally:
        os.environ.clear()
        os.environ.update(saved[0])
        sys.argv = saved[1]
        os.chdir(saved[2])
        sys.stdout, sys.stderr = saved[3], saved[4]
    done = subprocess.CompletedProcess(argv, code, out.getvalue(), err.getvalue())
    GATE_CALLS.append((root, paths, tree, put, done))
    return done


DIFFERENTIAL = 1


def compare_with_processes(rng: random.Random):
    """DIFFERENTIAL gate calls of this process, drawn over its whole order of calls, run again as their own program in
    the same folder: a state that an earlier call leaves in the run module shows as another exit or output."""
    differ = []
    for root, paths, tree, put, done in rng.sample(GATE_CALLS, min(DIFFERENTIAL, len(GATE_CALLS))):
        root.mkdir()
        try:
            again = gate_process(root, paths, tree, put)
        finally:
            shutil.rmtree(root)
        if (again.returncode, again.stdout, again.stderr) != (done.returncode, done.stdout, done.stderr):
            differ.append((paths[:200] if paths else paths, put, (done.returncode, done.stdout, done.stderr),
                           (again.returncode, again.stdout, again.stderr)))
    assert not differ, f"(paths, put, in this process, as a program) of gate calls that differ: {differ}"
    return len(GATE_CALLS)


def crash_shapes(root: Path):
    """Every --out that the script cannot create before any tool runs."""
    a_file = root / "a-file"
    a_file.write_text("")
    read_only = root / "read-only"
    read_only.mkdir()
    read_only.chmod(0o500)
    yield "out below a file", a_file / "out"
    yield "out is a file", a_file
    yield "out below a read-only folder", read_only / "out"


def test_a_crash_before_any_tool_exits_2():
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        for name, out in crash_shapes(root):
            env = dict(os.environ, TLA2TOOLS_JAR=str(root / "no-jar"))
            done = subprocess.run([sys.executable, str(RUN), "--out", str(out)],
                                  capture_output=True, text=True, env=env, cwd=root)
            assert done.returncode == 2, f"{name}: exit {done.returncode}\n{done.stderr}"
        (root / "read-only").chmod(0o700)


def test_a_modelled_file_runs_the_specs():
    with tempfile.TemporaryDirectory() as tmp:
        done = gate(Path(tmp), f"README.md\n{MODELLED}\n")
        assert done.returncode == 2 and f"{tmp}/no-jar" in done.stderr, (done.returncode, done.stdout, done.stderr)
        assert done.stdout.startswith(f"RUN: {MODELLED} is modelled by Writeback.tla:"), done.stdout


def test_a_change_in_the_spec_folder_runs_the_specs():
    with tempfile.TemporaryDirectory() as tmp:
        done = gate(Path(tmp), "docs/Testing/ModelChecking/run.py\n")
        assert done.returncode == 2 and done.stdout.startswith("RUN: "), (done.returncode, done.stdout, done.stderr)


def test_the_gate_selects_no_scheduled_model():
    """An example, no PBT: the input is the one constant SCHEDULED map, and a change of the
    spec it models reaches every gate config and every full model."""
    run = load_run()
    with tempfile.TemporaryDirectory() as tmp:
        done = gate(Path(tmp), "docs/Testing/ModelChecking/WorkRuntime.tla\n")
    selected = {line.split()[1] for line in done.stdout.splitlines() if line.startswith("SELECTED: ")}
    assert set(run.SCHEDULED.values()) - set(run.SCHEDULED) <= selected and not selected & set(run.SCHEDULED), done.stdout


def test_a_net_file_or_a_generator_source_runs_the_specs():
    for path, why in (("crates/holon-net/nets/work-runtime.yaml", "is a net file"),
                      ("crates/holon-net/nets/new.yaml", "is a net file"),
                      ("crates/petri-workflow/examples/net_to_tla/generate.rs", "is a source of the net-to-TLA+ generator"),
                      ("crates/petri-workflow/src/load.rs", "is a source of the net-to-TLA+ generator"),
                      ("crates/petri-workflow/src/file.rs", "is a source of the net-to-TLA+ generator"),
                      ("crates/petri-workflow/tests/net_to_tla.rs", "is a source of the net-to-TLA+ generator"),
                      ("crates/petri-workflow/Cargo.toml", "is a source of the net-to-TLA+ generator")):
        with tempfile.TemporaryDirectory() as tmp:
            done = gate(Path(tmp), f"docs/other.md\n{path}\n")
            assert done.returncode == 2 and done.stdout.startswith(f"RUN: {path} {why}"), (path, done.stdout, done.stderr)


def test_a_net_file_without_a_row_is_a_tool_error():
    os.chdir(ROOT)
    run = load_run()
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / run.NETS).mkdir(parents=True)
        for nets, text in (((), "no net file"), (("work-runtime.yaml", "new.yaml"), "new.yaml")):
            for net in nets:
                (root / run.NETS / net).write_text("")
            try:
                run.check_generated(None, root, root / "out")
            except run.ToolError as e:
                assert text in str(e), str(e)
            except Exception as e:
                raise AssertionError(f"{nets}: {e!r} instead of a ToolError") from e
            else:
                raise AssertionError(f"{nets}: no error")


def stale_sets(modules):
    """Every subset of `modules`: the ones whose checked-in text is stale."""
    for mask in range(1 << len(modules)):
        yield {m for i, m in enumerate(modules) if mask >> i & 1}


def test_each_checked_in_module_that_is_not_the_generator_output_is_a_mismatch():
    os.chdir(ROOT)
    run = load_run()
    folder = run.HERE.relative_to(run.REPO)
    generated = [m for row in run.GENERATED.values() for m in (row[0], row[2])]
    for stale in stale_sets(generated):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for net in [*run.GENERATED, *run.UNGENERATED]:
                (root / net).parent.mkdir(parents=True, exist_ok=True)
                (root / net).write_text("")
            (root / folder).mkdir(parents=True)
            for m in generated:
                (root / folder / f"{m}.tla").write_text("stale\n" if m in stale else f"fresh {m}\n")
            fake = root / "net_to_tla"
            fake.write_text('#!/bin/sh\nprintf "fresh %s\\n" "$2" > "$5/$2.tla"\nprintf "fresh %s\\n" "$4" > "$5/$4.tla"\n')
            fake.chmod(0o755)
            found = run.check_generated(fake, root, root / "out")
            named = {m.split(".tla ")[0] for m in found}
            assert named == stale and all("-stale" in m and "+fresh" in m for m in found), (stale, found)


def test_every_source_of_the_generator_and_its_test_runs_the_specs():
    """The generator, its drawn-net test and every source of the crate it compiles against."""
    crate = ROOT / "crates/petri-workflow"
    sources = sorted(p.relative_to(ROOT).as_posix() for p in
                     [*(crate / "src").rglob("*.rs"), *(crate / "examples/net_to_tla").rglob("*.rs"),
                      crate / "tests/net_to_tla.rs"])
    assert len(sources) > 2, sources
    for path in sources:
        with tempfile.TemporaryDirectory() as tmp:
            done = gate(Path(tmp), f"docs/other.md\n{path}\n")
            assert done.returncode == 2 and done.stdout.startswith(f"RUN: {path} "), (path, done.stdout, done.stderr)


def generator_build_inputs():
    """Every file cargo reads to build the generator and its drawn-net test: the crate's
    sources and manifest, and the workspace manifest, lock file and toolchain pins."""
    crate = ROOT / "crates/petri-workflow"
    yield from sorted(p.relative_to(ROOT).as_posix() for p in
                      [*(crate / "src").rglob("*.rs"), *(crate / "examples/net_to_tla").rglob("*.rs"),
                       crate / "tests/net_to_tla.rs", crate / "Cargo.toml"])
    yield from (p for p in ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ".cargo/config.toml")
                if (ROOT / p).exists())


def test_every_build_input_of_the_generator_runs_the_specs():
    skipped = []
    for path in generator_build_inputs():
        with tempfile.TemporaryDirectory() as tmp:
            done = gate(Path(tmp), f"docs/other.md\n{path}\n")
            if not (done.returncode == 2 and done.stdout.startswith(f"RUN: {path} ")):
                skipped.append((path, done.returncode, done.stdout.strip()))
    assert not skipped, f"build inputs of the generator that do not run the specs: {skipped}"


def test_a_diff_touching_nothing_modelled_skips():
    with tempfile.TemporaryDirectory() as tmp:
        done = gate(Path(tmp), "docs/other.md\ncrates/holon-orgmode/src/lib.rs\ncrates/holon-net/nets.md\n"
                    "crates/petri-workflow/examples/other.rs\n")
        assert (done.returncode, done.stdout.strip()) == (0, "SKIP: no modelled file touched"), (done.stdout, done.stderr)


def test_only_a_build_input_outside_the_crate_runs_the_drift_check_alone():
    drift_only = {}
    for path in ("Cargo.lock", ".cargo/config.toml", "crates/petri-workflow/src/lib.rs", "crates/petri-workflow/Cargo.toml"):
        with tempfile.TemporaryDirectory() as tmp:
            drift_only[path] = "(drift check only)" in gate(Path(tmp), f"{path}\n").stdout
    assert drift_only == {"Cargo.lock": True, ".cargo/config.toml": True, "crates/petri-workflow/src/lib.rs": False,
                          "crates/petri-workflow/Cargo.toml": False}


def stale_generator_inputs(inputs):
    """(checked-in list, derived list, the mismatch named) for every stale GENERATOR_INPUTS: each path
    left out, two left out, all left out, a path added, two added, one left out and one added, and a
    file of the generator crate that is no source of it."""
    for i in range(len(inputs)):
        yield inputs[:i] + inputs[i + 1:], inputs, "is not what the build reads"
    yield inputs[2:], inputs, "is not what the build reads"
    yield [], inputs, "is not what the build reads"
    yield sorted([*inputs, "crates/other/Cargo.toml"]), inputs, "is not what the build reads"
    yield sorted([*inputs, "crates/other/Cargo.toml", "crates/other/src/lib.rs"]), inputs, "is not what the build reads"
    yield sorted([*inputs[1:], "crates/other/Cargo.toml"]), inputs, "is not what the build reads"
    crate_file = sorted([*inputs, "crates/petri-workflow/assets/table.txt"])
    yield crate_file, crate_file, "outside GENERATOR_SOURCES"


def test_a_stale_generator_inputs_file_fails_every_run_that_does_not_skip():
    """main() with the derivation replaced by a fixed list, so the run needs no cargo before the check."""
    os.chdir(ROOT)
    run = load_run()
    run.modelled_files = functools.cache(run.modelled_files)
    inputs = run.GENERATOR_INPUTS.read_text().split()
    run.tla_jar = lambda: Path("no-jar")
    argv = sys.argv
    wrong = []
    try:
        for checked_in, derived, named in stale_generator_inputs(inputs):
            run.derive_generator_inputs = lambda derived=derived: derived
            for changed in ("Cargo.lock", MODELLED):
                with tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    os.environ["TLC_JAVA"] = str(stub_java(root))
                    run.GENERATOR_INPUTS = root / "generator-inputs.txt"
                    run.GENERATOR_INPUTS.write_text("".join(f"{p}\n" for p in checked_in))
                    (root / "changed.txt").write_text(f"{changed}\n")
                    sys.argv = [str(RUN), "--out", str(root / "out"), "--if-touched", str(root / "changed.txt")]
                    printed = io.StringIO()
                    with contextlib.redirect_stdout(printed):
                        try:
                            run.main()
                            code = None
                        except SystemExit as e:
                            code = e.code
                    out = printed.getvalue()
                    if code != 1 or named not in out or (root / "out/generator-build.log").exists():
                        wrong.append((changed, sorted(set(checked_in) ^ set(inputs)), code, out[-300:]))
    finally:
        sys.argv = argv
        os.environ.pop("TLC_JAVA")
    assert not wrong, f"stale generator inputs that did not fail the run before the build: {wrong}"


def test_a_clean_tree_skips_naming_its_reason():
    with tempfile.TemporaryDirectory() as tmp:
        for name, paths in (("empty", ""), ("blank lines", "\n\n")):
            done = gate(Path(tmp), paths)
            assert (done.returncode, done.stdout.strip()) == (0, "SKIP: no changed path"), (name, done.stdout, done.stderr)


def test_a_missing_or_unreadable_path_list_is_an_error_not_a_skip():
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        done = gate_process(root, None)
        assert done.returncode == 2 and "SKIP" not in done.stdout, (done.returncode, done.stdout, done.stderr)
        (root / "changed.txt").mkdir()
        done = gate_process(root, None)
        assert done.returncode == 2 and "SKIP" not in done.stdout, (done.returncode, done.stdout, done.stderr)


def test_a_missing_or_old_java_for_tlc_exits_2_naming_path_version_and_install():
    """Examples, no PBT: the input space is three cases (missing, too old, no version), and none falls
    back to the java on PATH."""
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "changed.txt").write_text(f"{MODELLED}\n")
        (root / "old").mkdir()
        (root / "path").mkdir()
        cases = (("missing", root / "no-java", "java 27 or newer", "not found"),
                 ("java 21", stub_java(root / "old", "21.0.2"), "java 27 or newer", "found version 21.0.2"),
                 ("no version", root / "path" / "no-version", "-version", "no version"))
        (root / "path" / "no-version").write_text("#!/bin/sh\necho hello\n")
        (root / "path" / "no-version").chmod(0o755)
        for name, java, *texts in cases:
            env = dict(os.environ, PATH=f"{stub_java(root / 'path').parent}:{os.environ['PATH']}", TLC_JAVA=str(java),
                       TLA2TOOLS_JAR=str(root / "no-jar"))
            done = subprocess.run([sys.executable, str(RUN), "--out", str(root / "out"), "--if-touched", str(root / "changed.txt")],
                                  capture_output=True, text=True, env=env, cwd=ROOT)
            want = [str(java), *texts] + (["brew install openjdk"] if name != "no version" else [])
            assert done.returncode == 2 and all(w in done.stderr for w in want), (name, done.returncode, done.stderr)
            assert "no-jar" not in done.stderr, (name, done.stderr)


def test_the_anchors_of_the_repo_specs_resolve_and_cover_continuation_lines():
    os.chdir(ROOT)
    anchors = load_run().modelled_files(RUN.parent)
    assert {a.path for a in anchors} >= {MODELLED, "crates/holon-filesystem/src/file_sync_controller/writeback.rs",
                                         "crates/holon/src/api/ui_watcher.rs"}, sorted(anchors)


def test_an_anchor_with_a_renamed_function_or_missing_file_names_its_spec_line():
    os.chdir(ROOT)
    run = load_run()
    with tempfile.TemporaryDirectory() as tmp:
        specs = Path(tmp)
        for anchor, text in ((SPEC_ANCHOR.replace("home_diffs_with_progress", "renamed_fn"), "no `fn renamed_fn`"),
                             ("crates/gone.rs:f", "does not exist")):
            (specs / "A.tla").write_text(f"---- MODULE A ----\n\\* Models: {anchor} (x)\nAct == TRUE\n")
            try:
                run.modelled_files(specs)
            except run.ToolError as e:
                assert str(e).startswith(f"A.tla:2: {anchor}") and text in str(e), str(e)
            else:
                raise AssertionError(f"{anchor}: no error")


def unparsable_models_lines():
    """`Models:` texts that name no <file>.rs:<function>: prose, a non-Rust file, a Rust file without a function."""
    return ["the apply actor", "crates/holon-api/src/live_data.py:subscribe",
            "crates/holon-api/src/live_data.rs (the apply)", "live_data.rs: subscribe"]


def test_a_models_line_naming_no_anchor_names_its_spec_line():
    os.chdir(ROOT)
    run = load_run()
    with tempfile.TemporaryDirectory() as tmp:
        specs = Path(tmp)
        for text in unparsable_models_lines():
            (specs / "A.tla").write_text(f"---- MODULE A ----\n\\* Models: {text}\nAct == TRUE\n")
            try:
                run.modelled_files(specs)
            except run.ToolError as e:
                assert str(e).startswith("A.tla:2:"), str(e)
            else:
                raise AssertionError(f"{text}: no error")


def long_words():
    """64 KiB words of the characters that the path part of a `Models:` anchor repeats."""
    for unit in ("a", ".rs", "a/", "-", "_."):
        yield unit * (65536 // len(unit))


def test_a_long_word_in_a_models_comment_is_read_in_linear_time():
    os.chdir(ROOT)
    run = load_run()
    with tempfile.TemporaryDirectory() as tmp:
        specs = Path(tmp)
        for word in long_words():
            (specs / "A.tla").write_text(f"---- MODULE A ----\n\\* Models: {SPEC_ANCHOR} {word}\nAct == TRUE\n")
            # Processor time: the checks that run beside this one do not lengthen it.
            start = time.process_time()
            run.modelled_files(specs)
            took = time.process_time() - start
            assert took < 0.3, (word[:6], len(word), took)


def cargo_convention_inputs():
    """Every file cargo or rustup reads by its own naming rule for the build of the generator,
    also before it exists: the crate's build script and the legacy toolchain and config names."""
    yield "crates/petri-workflow/build.rs"
    yield "rust-toolchain"
    yield ".cargo/config"


def test_a_new_build_file_of_the_generator_runs_the_generator_check():
    skipped = []
    for path in cargo_convention_inputs():
        with tempfile.TemporaryDirectory() as tmp:
            done = gate(Path(tmp), f"{path}\n")
            if not (done.returncode == 2 and done.stdout.startswith(f"RUN: {path} ")):
                skipped.append((path, done.returncode, done.stdout.strip()))
    assert not skipped, f"build files of the generator that run no check: {skipped}"


RANDOM_LISTS = 20


def tracked_path_count():
    """How many paths the tree tracks: jj's file list in a jj workspace, else git's (a copy with its own git)."""
    if (ROOT / ".jj").is_dir():
        command = ["jj", "--ignore-working-copy", "file", "list", "-r", "@"]
    else:
        top = subprocess.run(["git", "rev-parse", "--show-toplevel"], cwd=ROOT, capture_output=True, text=True, check=True)
        assert Path(top.stdout.strip()).resolve() == ROOT.resolve(), f"{ROOT} is no jj workspace and no git top level: {top.stdout}"
        command = ["git", "ls-files"]
    paths = subprocess.run(command, cwd=ROOT, capture_output=True, text=True, check=True).stdout.splitlines()
    assert len(paths) >= 5, (command, len(paths))
    return len(paths)


def full_run_lists():
    """Every changed-path list that holds a drift-only build input of the generator beside a path
    that runs the specs on its own (a crate source, a net file, a spec, an anchored file): each pair
    in both orders; lists of three and four paths with the full-run path in each position and
    every mix of drift-only and unmatched paths, at least one drift-only, in the other positions;
    a list of twice as many paths as the tree tracks, with the full-run path first and once more
    last; and RANDOM_LISTS lists of random length between 5 and that, with the full-run path at a
    random position. Twice, because the gate's list is the union of both diff directions
    (scripts/select-tests.py), so a change that renames every file lists each path twice.
    The names that pad a long list are synthetic."""
    run = load_run()
    drift = [p for p in run.GENERATOR_INPUTS.read_text().split() if not p.startswith(run.GENERATOR_SOURCES)]
    full = ["crates/petri-workflow/src/exec.rs", "crates/holon-net/nets/work-runtime.yaml",
            "docs/Testing/ModelChecking/WorkRuntime.tla", MODELLED]
    assert drift, drift
    for d in drift:
        for f in full:
            yield [d, f]
            yield [f, d]
    case = 0
    for length in (3, 4):
        for at in range(length):
            for mix in itertools.product((True, False), repeat=length - 1):
                if not any(mix):
                    continue
                others = [drift[(case + i) % len(drift)] if is_drift else "README.md" for i, is_drift in enumerate(mix)]
                yield others[:at] + [full[case % len(full)]] + others[at:]
                case += 1
    tracked = tracked_path_count()
    longest = 2 * tracked
    pad = [f"synthetic/{i}.txt" for i in range(longest - 2)]
    yield [full[0], drift[0], *pad]
    yield [drift[0], *pad, full[-1]]
    seed = random.randrange(2**32)
    print(f"full_run_lists: {tracked} tracked paths, longest list {longest}, seed {seed}, {RANDOM_LISTS} random lists")
    rng = random.Random(seed)
    for case in range(RANDOM_LISTS):
        others = pad[:rng.randint(5, longest) - 2]
        others.insert(rng.randint(0, len(others)), drift[case % len(drift)])
        others.insert(rng.randint(0, len(others)), full[case % len(full)])
        yield others


def test_a_build_input_beside_a_path_that_runs_the_specs_runs_the_specs():
    drift_only = []
    for paths in full_run_lists():
        with tempfile.TemporaryDirectory() as tmp:
            done = gate(Path(tmp), "".join(f"{p}\n" for p in paths))
            if not (done.returncode == 2 and done.stdout.startswith("RUN: ")) or "(drift check only)" in done.stdout:
                drift_only.append((paths, done.returncode, done.stdout.strip()))
    assert not drift_only, f"changed-path lists that must run the specs but run the drift check only: {drift_only}"


def drift_only_inputs():
    """Every build input of the generator outside the crate: a change to one runs the drift check alone."""
    run = load_run()
    yield from (p for p in run.GENERATOR_INPUTS.read_text().split() if not p.startswith(run.GENERATOR_SOURCES))


def test_a_drift_only_change_with_fresh_modules_runs_no_spec():
    ran = []
    for path in drift_only_inputs():
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "bin").mkdir()
            (root / "tla2tools.jar").write_text("")
            (root / "changed.txt").write_text(f"{path}\n")
            env = dict(os.environ, TLC_JAVA=str(stub_java(root / "bin")), TLA2TOOLS_JAR=str(root / "tla2tools.jar"))
            done = subprocess.run([sys.executable, str(RUN), "--out", str(root / "out"), "--if-touched", str(root / "changed.txt")],
                                  capture_output=True, text=True, env=env, cwd=ROOT)
            last = done.stdout.strip().splitlines()[-1:]
            if (done.returncode, last) != (0, ["drift check passed; the specs are not run for this change"]):
                ran.append((path, done.returncode, last, done.stderr.strip()[-300:]))
    assert not ran, f"drift-only changes that ran more than the drift check: {ran}"


# file names cargo and rustup read by convention wherever they lie: the Cargo reference (build scripts,
# manifest, configuration) and the rustup book (overrides: the toolchain file)
CARGO_NAMES = ("build.rs", "Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml",
               ".cargo/config", ".cargo/config.toml")
# names that differ from one of CARGO_NAMES in one part: the folder, a suffix, a prefix
NOT_CARGO_NAMES = ("config.toml", "config", ".cargo/mutants.toml", ".cargo/config/x", "a.cargo/config.toml",
                   "Cargo.lock.orig", "build.rs.bak", "xCargo.lock", "rust-toolchain.json")


def decision_tree(root: Path):
    """A copy of what the --if-touched decision reads: this folder's specs and configs, run.py and tlc.py,
    generator-inputs.txt, and every file a `Models:` comment anchors."""
    os.chdir(ROOT)
    run = load_run()
    for path in [*RUN.parent.glob("*.tla"), *RUN.parent.glob("*.cfg"), RUN, RUN.with_name("tlc.py"), run.GENERATOR_INPUTS,
                 *(ROOT / a.path for a in run.modelled_files(RUN.parent))]:
        (root / path.relative_to(ROOT)).parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(path, root / path.relative_to(ROOT))


def cargo_named_paths():
    """(path, present, runs) for every name of CARGO_NAMES and NOT_CARGO_NAMES in the generator crate, in a
    crate outside its dependency closure, at the repository root and in a folder that is no crate, each
    with the file present and absent; `runs` is the level a change to it must run."""
    for place in ("crates/petri-workflow/", "crates/holon-turso/", "", "scripts/"):
        for name in CARGO_NAMES + NOT_CARGO_NAMES:
            path = place + name
            runs = ("no check" if name in NOT_CARGO_NAMES
                    else "full" if path == "crates/petri-workflow/Cargo.toml" else "drift check only")
            for present in (True, False):
                yield path, present, runs


DECISION_TREE = []


def shared_decision_tree() -> Path:
    """One `decision_tree` per process, kept until its end, so that `compare_with_processes` can run its calls again."""
    if not DECISION_TREE:
        holder = tempfile.TemporaryDirectory()
        decision_tree(Path(holder.name) / "tree")
        DECISION_TREE.extend((holder, Path(holder.name) / "tree"))
    return DECISION_TREE[1]


def test_every_file_cargo_reads_by_name_runs_the_drift_check_present_or_absent():
    wrong = []
    tree = shared_decision_tree()
    for path, present, runs in cargo_named_paths():
        with tempfile.TemporaryDirectory() as tmp:
            done = gate(Path(tmp), f"{path}\n", tree=tree, put=path if present else None)
            got = ("no check" if (done.returncode, done.stdout.strip()) == (0, "SKIP: no modelled file touched")
                   else "drift check only" if done.returncode == 2 and done.stdout.startswith(f"RUN: {path} ")
                   and "(drift check only)" in done.stdout
                   else "full" if done.returncode == 2 and done.stdout.startswith(f"RUN: {path} ") else done.stdout)
            if got != runs:
                wrong.append((path, present, runs, done.returncode, done.stdout.strip()))
    assert not wrong, f"(path, present, expected, exit, output) of files that run the wrong check: {wrong}"


def unusable_canon_justfiles():
    """Every justfile whose CANON gives no build options: empty, blank, absent, unparsable."""
    yield "empty", 'CANON := ""\n'
    yield "blank", 'CANON := "  \\t "\n'
    yield "absent", 'OTHER := "--workspace"\n'
    yield "unparsable", 'CANON := \n'


def test_a_justfile_without_build_options_is_a_tool_error():
    run = load_run()
    accepted = []
    for name, text in unusable_canon_justfiles():
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "justfile").write_text(text)
            run.REPO = Path(tmp)
            try:
                accepted.append((name, run.canon()))
            except run.ToolError:
                pass
    assert not accepted, f"justfiles whose CANON gave build options: {accepted}"


# the changed paths of a diff that touches the keystroke spec, editor code and the delivery cursor, and
# no file of the work-runtime spec, its net file or the generator
KEYSTROKE_DIFF = ("DEVELOPMENT.md", "crates/holon-api/src/live_data.rs", "crates/holon-frontend/src/editor_view_model.rs",
                  "crates/holon-frontend/src/reactive.rs", "crates/holon-loro/src/doc_lock.rs",
                  "docs/Testing/ModelChecking/Keystroke.tla", "docs/Testing/ModelChecking/KeystrokeReport.md",
                  "frontends/gpui/src/views/editor_view.rs", "scripts/measure_latency.py")
SPEC_TREES = 300


class SpecTree:
    """A spec folder with its graph known by construction: modules with EXTENDS and INSTANCE edges
    (a DAG), `Models:` anchors on code files, modules that anchor nothing, configs per module,
    files of the folder that a module's checks read besides its .tla (`extra`, run.EXTRA_FILES),
    and modules generated from a net file."""

    def __init__(self, run, uses, anchors, configs, extra, generated=(), net="crates/holon-net/nets/work-runtime.yaml"):
        self.folder = "docs/Specs/"
        self.modules = list(uses)
        self.uses = uses
        self.anchors = anchors
        self.configs = configs
        self.extra = extra
        self.generated = set(generated)
        self.net = net
        self.generator_source = run.GENERATOR_SOURCES[0] + "x.rs"
        self.runners = (self.folder + "run.py", self.folder + "tlc.py")

    @classmethod
    def drawn(cls, rng: random.Random, run):
        generated = next(iter(run.GENERATED.values()))[2]
        names = [f"M{chr(97 + i)}" for i in range(rng.randint(2, 6))]
        if rng.random() < 0.4:
            names[rng.randrange(len(names))] = generated
        code = [f"src/c{i}.rs" for i in range(rng.randint(1, 4))]
        return cls(run,
                   uses={m: {n for n in names[i + 1:] if rng.random() < 0.35} for i, m in enumerate(names)},
                   anchors={m: set() if m == generated or rng.random() < 0.3
                            else set(rng.sample(code, rng.randint(1, len(code)))) for m in names},
                   configs={f"{m}_{c}": m for m in names for c in range(rng.randint(0, 2))},
                   extra={m: (f"{m}.qnt",) for m in names if rng.random() < 0.25},
                   generated={generated} & set(names),
                   net=rng.choice(["crates/holon-net/nets/a.yaml", "crates/holon-net/nets/work-runtime.yaml"]))

    @classmethod
    def fixed(cls, run):
        """Ma EXTENDS Mb, Mb INSTANCEs Mc, which anchors src/c0.rs; Mb's checks read Mb.qnt; Md anchors
        nothing; Me uses the generated module; Mf anchors src/c1.rs and is used by no config."""
        generated = next(iter(run.GENERATED.values()))[2]
        return cls(run,
                   uses={"Ma": {"Mb"}, "Mb": {"Mc"}, "Mc": set(), "Md": set(), "Me": {generated}, generated: set(),
                         "Mf": set()},
                   anchors={"Ma": set(), "Mb": set(), "Mc": {"src/c0.rs"}, "Md": set(), "Me": set(), generated: set(),
                            "Mf": {"src/c1.rs"}},
                   configs={"Ma_x": "Ma", "Mb_x": "Mb", "Mc_x": "Mc", "Md_x": "Md", "Md_y": "Md", "Me_x": "Me"},
                   extra={"Mb": ("Mb.qnt",)},
                   generated={generated})

    def write(self, root: Path):
        specs = root / self.folder
        specs.mkdir(parents=True)
        for path in {p for ps in self.anchors.values() for p in ps} | {"src/other.rs"}:
            (root / path).parent.mkdir(parents=True, exist_ok=True)
            (root / path).write_text("fn f() {}\n")
        for i, m in enumerate(self.modules):
            uses = sorted(self.uses[m])
            extends = [u for j, u in enumerate(uses) if (i + j) % 2 == 0]
            instances = [u for u in uses if u not in extends]
            lines = [f"---- MODULE {m} ----"]
            if extends:
                lines.append("EXTENDS Naturals, " + ",\n    ".join(extends))
            lines += [f"\\* Models: {a}:f" for a in sorted(self.anchors[m])]
            lines += [f"I{k} == INSTANCE {u}" for k, u in enumerate(instances)]
            lines.append("====")
            (specs / f"{m}.tla").write_text("\n".join(lines) + "\n")
        for c in self.configs:
            (specs / f"{c}.cfg").write_text("INIT Init\n")
        for f in (f for fs in self.extra.values() for f in fs):
            (specs / f).write_text("")
        (specs / "README.md").write_text("")

    def closure(self, m):
        seen, todo = set(), [m]
        while todo:
            n = todo.pop()
            if n not in seen:
                seen.add(n)
                todo += self.uses[n]
        return seen

    def universe(self):
        """Every path a change to which runs some config, and paths that run none."""
        yield from (self.folder + f"{c}.cfg" for c in self.configs)
        yield from (self.folder + f"{m}.tla" for m in self.modules)
        yield from sorted({p for ps in self.anchors.values() for p in ps})
        yield from (self.folder + f for fs in self.extra.values() for f in fs)
        yield from (self.net, self.generator_source, *self.runners, self.folder + "README.md", "Cargo.lock", "src/other.rs")

    def expected(self, changed):
        """config -> whether a change to `changed` must run it."""
        modelled = {p for ps in self.anchors.values() for p in ps} | {self.net, self.generator_source}
        out = {}
        for c, m in self.configs.items():
            mods = self.closure(m)
            reach = {self.folder + f"{c}.cfg", *(self.folder + f"{n}.tla" for n in mods),
                     *(p for n in mods for p in self.anchors[n]), *(self.folder + f for n in mods for f in self.extra.get(n, ()))}
            if mods & self.generated:
                reach |= {self.net, self.generator_source}
            elif not any(self.anchors[n] for n in mods):
                reach |= modelled
            out[c] = bool(set(self.runners) & set(changed)) or bool(reach & set(changed))
        return out


def spec_tree_cases(run):
    """(tree, changed paths): on the fixed tree each path of its universe alone, then SPEC_TREES drawn
    trees, each with a drawn subset of its universe."""
    fixed = SpecTree.fixed(run)
    for path in fixed.universe():
        yield fixed, [path]
    seed = random.randrange(2**32)
    print(f"spec_tree_cases: seed {seed}, {SPEC_TREES} trees")
    rng = random.Random(seed)
    for _ in range(SPEC_TREES):
        tree = SpecTree.drawn(rng, run)
        universe = list(tree.universe())
        yield tree, rng.sample(universe, rng.randint(1, min(4, len(universe))))


def test_a_change_runs_exactly_the_configs_it_reaches():
    """A config runs iff the change touches its cfg, a module it EXTENDS or INSTANCEs (transitively), a file
    their `Models:` anchors name, the net file or generator of a generated module it uses, or a runner;
    a config whose modules anchor nothing runs on every modelled path."""
    os.chdir(ROOT)
    run = load_run()
    wrong = []
    for tree, changed in spec_tree_cases(run):
        run.EXTRA_FILES = tree.extra
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tree.write(root)
            os.chdir(root)
            try:
                got = run.select(changed, root / tree.folder, tree.folder)
            finally:
                os.chdir(ROOT)
        want = {c for c, runs in tree.expected(changed).items() if runs}
        if set(got) != want or not set(got.values()) <= set(changed):
            wrong.append((tree.uses, tree.anchors, sorted(tree.configs), changed, sorted(got), sorted(want)))
    assert not wrong, f"(uses, anchors, configs, changed, selected, expected), {len(wrong)} wrong: {wrong[:3]}"


CHANGE_KINDS = ("module", "cfg", "anchor", "extra")


def change_targets(tree, kind):
    """The paths or names of `kind` that a change can delete or rename: modules that another module uses,
    cfgs, `Models:` anchor files and extra files."""
    return {"module": sorted({u for us in tree.uses.values() for u in us}),
            "cfg": sorted(tree.configs),
            "anchor": sorted({p for ps in tree.anchors.values() for p in ps}),
            "extra": sorted(tree.folder + f for fs in tree.extra.values() for f in fs)}[kind]


def removal_cases(run):
    """(tree, kind, "delete" or "rename", target): on the fixed tree each target of each kind deleted and
    renamed, then one drawn removal per drawn tree (the generated module among the modules)."""
    fixed = SpecTree.fixed(run)
    for kind in CHANGE_KINDS:
        for target in change_targets(fixed, kind):
            for how in ("delete", "rename"):
                yield fixed, kind, how, target
    seed = random.randrange(2**32)
    print(f"removal_cases: seed {seed}, {SPEC_TREES} trees")
    rng = random.Random(seed)
    for _ in range(SPEC_TREES):
        tree = SpecTree.drawn(rng, run)
        kinds = [k for k in CHANGE_KINDS if change_targets(tree, k)]
        if kinds:
            kind = rng.choice(kinds)
            yield tree, kind, rng.choice(("delete", "rename")), rng.choice(change_targets(tree, kind))


def after_removal(tree, root: Path, kind, how, target):
    """Turns the tree written in `root` into its state after the change: `target` deleted or renamed. A module
    goes with its cfgs (users still name it), an anchor file with the `Models:` lines that name it.
    Returns the changed paths and the configs the change adds."""
    specs = root / tree.folder
    changed, added = [], set()

    def move(old: Path, new: Path | None, text: str | None = None):
        changed.append(old.relative_to(root).as_posix())
        if new is not None:
            new.write_text(old.read_text() if text is None else text)
            changed.append(new.relative_to(root).as_posix())
        old.unlink()

    rename = how == "rename"
    if kind == "module":
        new = f"{target}r"
        old = specs / f"{target}.tla"
        move(old, specs / f"{new}.tla" if rename else None, old.read_text().replace(f"MODULE {target} ", f"MODULE {new} "))
        for c in (c for c, m in tree.configs.items() if m == target):
            move(specs / f"{c}.cfg", specs / f"{new}{c[len(target):]}.cfg" if rename else None)
            added |= {new + c[len(target):]} if rename else set()
    elif kind == "cfg":
        move(specs / f"{target}.cfg", specs / f"{target}r.cfg" if rename else None)
        added |= {f"{target}r"} if rename else set()
    elif kind == "anchor":
        new = target[:-len(".rs")] + "r.rs"
        move(root / target, root / new if rename else None)
        for m in (m for m, ps in tree.anchors.items() if target in ps):
            tla = specs / f"{m}.tla"
            tla.write_text(tla.read_text().replace(f"\\* Models: {target}:f\n", f"\\* Models: {new}:f\n" if rename else ""))
            changed.append(tla.relative_to(root).as_posix())
    else:
        move(root / target, specs / "renamed.qnt" if rename else None)
    return changed, added


def test_a_change_that_deletes_or_renames_a_file_runs_the_configs_it_reached():
    """A change that deletes or renames a module, a cfg, a `Models:` anchor file or an extra file runs every
    remaining config that the folder BEFORE the change reached with a changed path, and each config it adds:
    TLC must report a module that a remaining spec still uses and is gone."""
    os.chdir(ROOT)
    run = load_run()
    wrong = []
    for tree, kind, how, target in removal_cases(run):
        run.EXTRA_FILES = tree.extra
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tree.write(root)
            changed, added = after_removal(tree, root, kind, how, target)
            os.chdir(root)
            try:
                got = run.select(changed, root / tree.folder, tree.folder)
            finally:
                os.chdir(ROOT)
        gone = {c for c in tree.configs if f"{tree.folder}{c}.cfg" in changed}
        want = {c for c, runs in tree.expected(changed).items() if runs and c not in gone} | added
        if set(got) != want:
            wrong.append((tree.uses, tree.anchors, kind, how, target, sorted(got), sorted(want)))
    assert not wrong, f"(uses, anchors, kind, how, target, selected, expected), {len(wrong)} wrong: {wrong[:3]}"


def test_a_diff_outside_the_work_runtime_spec_runs_no_work_runtime_config():
    os.chdir(ROOT)
    run = load_run()
    got = run.select(list(KEYSTROKE_DIFF), run.HERE, "docs/Testing/ModelChecking/")
    configs = {p.stem for p in run.HERE.glob("*.cfg")}
    assert not {c for c in got if c.startswith("WorkRuntime")}, sorted(got)
    assert {c for c in configs if c.startswith(("Keystroke_", "SettleWake_"))} <= set(got), sorted(got)
    assert set(run.select(["docs/Testing/ModelChecking/run.py"], run.HERE, "docs/Testing/ModelChecking/")) == configs


def deleted_module_cases(run):
    """(tree, the deleted module): drawn trees in which a module that another module EXTENDS or INSTANCEs is
    deleted in the change with its configs, their files gone from the tree; the fixed tree's used modules first."""
    fixed = SpecTree.fixed(run)
    for m in sorted({u for us in fixed.uses.values() for u in us}):
        yield fixed, m
    rng = random.Random(random.randrange(2**32))
    for _ in range(SPEC_TREES):
        tree = SpecTree.drawn(rng, run)
        used = sorted({u for us in tree.uses.values() for u in us})
        if used:
            yield tree, rng.choice(used)


def test_deleting_a_used_module_runs_every_config_that_uses_it():
    """A change that deletes a module runs every config whose module EXTENDS or INSTANCEs it (transitively):
    TLC must report that the module is gone."""
    os.chdir(ROOT)
    run = load_run()
    wrong = []
    for tree, gone in deleted_module_cases(run):
        changed = [tree.folder + f"{gone}.tla", *(tree.folder + f"{c}.cfg" for c, m in tree.configs.items() if m == gone)]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tree.write(root)
            for path in changed:
                (root / path).unlink()
            os.chdir(root)
            try:
                got = run.select(changed, root / tree.folder, tree.folder)
            finally:
                os.chdir(ROOT)
        want = {c for c, m in tree.configs.items() if m != gone and gone in tree.closure(m)}
        if not want <= set(got):
            wrong.append((tree.uses, gone, sorted(got), sorted(want)))
    assert not wrong, f"(uses, deleted module, selected, expected), {len(wrong)} wrong: {wrong[:3]}"


STUB_JAVA = """#!/usr/bin/env python3
import json, os, sys
if sys.argv[1:] == ["-version"]:
    sys.exit(print('openjdk version "27.0.1" 2026-10-24', file=sys.stderr))
plan = json.loads(os.environ["STUB_PLAN"])
cfg = open(sys.argv[sys.argv.index("-config") + 1]).read()
seen = {n for line in cfg.splitlines() if line.startswith(("INVARIANT ", "PROPERTY ")) for n in line.split()[1:]}
with open(os.environ["STUB_CALLS"], "a") as f:
    f.write(json.dumps(sorted(seen)) + "\\n")
culprit = plan.get("culprit")
if not (plan.get("at_init") and culprit in seen):
    print("3 states generated, 2 distinct states found, 0 states left on queue.")
if plan["mode"] == "error":
    print("Error: TLC threw an unexpected exception.")
    sys.exit(plan["code"])
if plan["mode"] == "deadlock":
    print("Error: Deadlock reached.")
    print("State 1: <Initial predicate>")
    sys.exit(11)
if culprit in seen and plan.get("at_init"):
    print(f"Error: {'Invariant' if plan['kind'] == 'INVARIANT' else 'Property'} {culprit} is violated by the initial state:")
    print("/\\\\ x = 0")
    sys.exit(12)
if culprit in seen:
    print({"INVARIANT": f"Error: Invariant {culprit} is violated.",
           "ACTION": f"Error: Action property {culprit} is violated.",
           "TEMPORAL": "Error: Temporal properties were violated."}[plan["kind"]])
    print("State 1: <Initial predicate>\\nState 2: <Next>")
    sys.exit(12 if plan["kind"] == "INVARIANT" else 13)
print("Model checking completed. No error has been found.")
"""
RUNNER_CASES = 150
# TLC exits that carry no verdict: a failure, an assumption, an evaluation or parse error, a system error
NO_VERDICT_EXITS = (1, 10, 75, 150, 255)


def stub_row(run, i, kind, expected="holds"):
    """A row of config M_x whose `why` names its kind of property for the stub."""
    return run.Row(f"M_x.P{i}", "M_x", None, "INVARIANT" if kind == "INVARIANT" else "PROPERTY",
                   (f"P{i}",), expected, kind)


def runner_cases():
    """(rows of one config, the plan of the stub TLC): fixed cases first (a run that holds, a violation
    of each row of a mix of an invariant, an action property, two temporal properties and a witness,
    an invariant and a temporal property violated by the initial state, exit 150), then RUNNER_CASES
    drawn ones. A row's `why` names its kind of property for the stub."""
    run = load_run()
    row = lambda i, kind, expected="holds": stub_row(run, i, kind, expected)
    mixed = [row(0, "INVARIANT"), row(1, "ACTION"), row(2, "TEMPORAL"), row(3, "TEMPORAL"),
             row(4, "INVARIANT", "violated")]
    yield mixed, {"mode": "holds"}
    for r in mixed:
        yield mixed, {"mode": "violate", "culprit": r.names[0], "kind": r.why}
    yield mixed, {"mode": "violate", "culprit": "P0", "kind": "INVARIANT", "at_init": True}
    yield mixed, {"mode": "violate", "culprit": "P2", "kind": "TEMPORAL", "at_init": True}
    yield mixed, {"mode": "error", "code": 150}
    seed = random.randrange(2**32)
    print(f"runner_cases: seed {seed}, {RUNNER_CASES} cases")
    rng = random.Random(seed)
    for _ in range(RUNNER_CASES):
        rows = [row(i, rng.choice(("INVARIANT", "ACTION", "TEMPORAL")), "violated" if rng.random() < 0.25 else "holds")
                for i in range(rng.randint(1, 6))]
        mode = rng.choice(("holds", "violate", "violate", "error"))
        if mode == "error":
            yield rows, {"mode": "error", "code": rng.choice(NO_VERDICT_EXITS)}
        elif mode == "violate":
            culprit = rng.choice(rows)
            yield rows, {"mode": "violate", "culprit": culprit.names[0], "kind": culprit.why,
                         "at_init": culprit.why != "ACTION" and rng.random() < 0.3}
        else:
            yield rows, {"mode": "holds"}


def stub_run(rows, plan):
    """run.check_rows on `rows` with a stub TLC_JAVA that follows `plan` and a cache of its own (the plan is
    no TLC input): the results by row key (or "ToolError"), the property set of the cfg of each TLC run, the
    printed report and the mismatches."""
    run = load_run()
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "bin").mkdir()
        (root / "bin/java").write_text(STUB_JAVA)
        (root / "bin/java").chmod(0o755)
        (root / "specs").mkdir()
        (root / "specs/M.tla").write_text("---- MODULE M ----\n====\n")
        (root / "specs/M_x.cfg").write_text("INIT Init\n")
        (root / "out/states").mkdir(parents=True)
        (root / "tla2tools.jar").write_text("")
        run.HERE = root / "specs"
        stub = {"TLC_JAVA": str(root / "bin/java"), "STUB_PLAN": json.dumps(plan),
                "STUB_CALLS": str(root / "calls"), "TLC_CACHE_DIR": str(root / "cache")}
        saved = {k: os.environ.get(k) for k in stub}
        os.environ.update(stub)
        numbers, printed, mismatches = {}, io.StringIO(), None
        try:
            with contextlib.redirect_stdout(printed):
                mismatches = run.check_rows(root / "tla2tools.jar", root / "out", numbers, rows)
            got = {r.key: numbers[f"{r.key}.result"] for r in rows}
        except run.ToolError:
            got = "ToolError"
        finally:
            for k, v in saved.items():
                if v is None:
                    os.environ.pop(k)
                else:
                    os.environ[k] = v
        calls = [set(json.loads(c)) for c in (root / "calls").read_text().splitlines()]
    return got, calls, printed.getvalue(), mismatches


def stub_check_rows(rows, plan):
    got, calls, _, _ = stub_run(rows, plan)
    return got, calls


DEADLOCK = "Deadlock reached"
DEADLOCK_CASES = 60


def stop_cases():
    """Rows of one config whose TLC runs all stop at a deadlock, which names no property: fixed cases first
    (two rows that must hold, a witness alone, a witness of the deadlock, a mix), then DEADLOCK_CASES
    drawn ones of 1-6 rows of every kind, each row must hold, a witness or a witness of the deadlock."""
    run = load_run()
    row = lambda i, kind, expected="holds": stub_row(run, i, kind, expected)
    yield [row(0, "INVARIANT"), row(1, "TEMPORAL")]
    yield [row(0, "INVARIANT", "violated")]
    yield [row(0, "INVARIANT", DEADLOCK)]
    yield [row(0, "INVARIANT"), row(1, "ACTION"), row(2, "TEMPORAL", "violated"), row(3, "INVARIANT", DEADLOCK)]
    seed = random.randrange(2**32)
    print(f"stop_cases: seed {seed}, {DEADLOCK_CASES} cases")
    rng = random.Random(seed)
    for _ in range(DEADLOCK_CASES):
        yield [row(i, rng.choice(("INVARIANT", "ACTION", "TEMPORAL")), rng.choice(("holds", "holds", "violated", DEADLOCK)))
               for i in range(rng.randint(1, 6))]


def test_a_stop_that_names_no_property_reads_no_property_as_violated():
    """TLC stops at a deadlock: a row that expects the deadlock is "violated", every other row "not checked",
    never "holds" nor "violated"; the run is red unless each row expects the deadlock, and a report line
    names the stop."""
    os.chdir(ROOT)
    wrong = []
    for rows in stop_cases():
        got, _, printed, mismatches = stub_run(rows, {"mode": "deadlock"})
        want = {r.key: "violated" if r.expected == DEADLOCK else "not checked" for r in rows}
        red = any(r.expected != DEADLOCK for r in rows)
        if got != want or bool(mismatches) != red or (red and DEADLOCK not in printed):
            wrong.append(([(r.names[0], r.why, r.expected) for r in rows], got, mismatches))
    assert not wrong, f"(rows, results, mismatches), {len(wrong)} wrong: {wrong[:3]}"


def test_one_tlc_run_per_config_reports_each_property():
    """The rows expected to hold share one TLC run whose cfg names all their properties; a witness runs
    alone. After a violation the violated row is named and every other row of that run is "not
    checked"; a TLC exit without a verdict is a ToolError, never a result."""
    os.chdir(ROOT)
    wrong = []
    for rows, plan in runner_cases():
        got, calls = stub_check_rows(rows, plan)
        held = [r for r in rows if r.expected == "holds"]
        if plan["mode"] == "error":
            want, runs_ok = "ToolError", True
        else:
            culprit = plan.get("culprit")
            group = held if culprit in {r.names[0] for r in held} else [r for r in rows if r.names[0] == culprit]
            want = {r.key: "holds" if r not in group else "violated" if r.names[0] == culprit else "not checked"
                    for r in rows}
            runs_ok = (not held or {r.names[0] for r in held} in calls) and all(
                {r.names[0]} in calls for r in rows if r.expected != "holds")
        if got != want or not runs_ok:
            wrong.append(([(r.names[0], r.why, r.expected) for r in rows], plan, got, want, calls))
    assert not wrong, f"(rows, plan, got, expected, cfg property sets), {len(wrong)} wrong: {wrong[:3]}"


def deadlock_cases():
    """Rows of one config (1-6, a mix of kinds, some witnesses) whose TLC run stops at a deadlock."""
    run = load_run()
    rng = random.Random(random.randrange(2**32))
    for _ in range(40):
        yield [run.Row(f"M_x.P{i}", "M_x", None, "INVARIANT" if k == "INVARIANT" else "PROPERTY", (f"P{i}",),
                       "violated" if rng.random() < 0.25 else "holds", k)
               for i, k in enumerate(rng.choice(("INVARIANT", "ACTION", "TEMPORAL")) for _ in range(rng.randint(1, 6)))]


def test_a_deadlock_names_no_property_violated():
    """A run that TLC stops at a deadlock violated none of its properties: no row reads "violated", and no
    row that must hold reads "holds"."""
    os.chdir(ROOT)
    wrong = []
    for rows in deadlock_cases():
        got, _ = stub_check_rows(rows, {"mode": "deadlock"})
        if got != "ToolError" and any(v == "violated" or (v == "holds" and r.expected == "holds")
                                      for r, v in zip(rows, got.values())):
            wrong.append(([(r.names[0], r.why, r.expected) for r in rows], got))
    assert not wrong, f"(rows, results), {len(wrong)} wrong: {wrong[:3]}"


def test_every_java_start_of_the_mutant_and_teeth_checks_has_its_own_tmpdir():
    """TLC deletes its unpacked standard modules from java.io.tmpdir when it ends: a folder shared with
    another TLC or SANY breaks the one still running. Each start names a folder of its own under --out."""
    os.chdir(ROOT)
    run = load_run()
    starts = []

    def fake_run(cmd, stdout=None, stderr=None, cwd=None, **_):
        if cmd[0] != "nice":
            return subprocess.CompletedProcess(cmd, 0, "", "")
        starts.append(cmd)
        kind, prop = (Path(cwd) / cmd[cmd.index("-config") + 1]).read_text().split()[-2:]
        if kind == "INVARIANT":
            stdout.write(f"Invariant {prop} is violated")
            return subprocess.CompletedProcess(cmd, run.TLC_SAFETY)
        stdout.write("Temporal properties were violated")
        return subprocess.CompletedProcess(cmd, run.TLC_LIVENESS)

    configs = {*run.NET_MUTANTS, *run.WORK_RUNTIME_TEETH}
    real = subprocess.run
    with tempfile.TemporaryDirectory() as tmp:
        os.environ["TLC_JAVA"] = str(stub_java(Path(tmp)))
        run.tlc_runner.java()
    subprocess.run = fake_run
    try:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            jar = out / "tla2tools.jar"
            jar.write_text("")
            mismatches = run.check_net_mutants(jar, out / "binary", out, {}, configs)
            mismatches += run.check_work_runtime_teeth(jar, out, {}, configs)
            tmpdirs = [a.removeprefix("-Djava.io.tmpdir=") for c in starts for a in c if a.startswith("-Djava.io.tmpdir=")]
            assert not mismatches, mismatches
            assert len(starts) == len(configs) and len(tmpdirs) == len(starts), (starts, tmpdirs)
            assert len(set(tmpdirs)) == len(tmpdirs), f"two starts share a tmpdir: {tmpdirs}"
            assert all(Path(d).is_dir() and Path(d).is_relative_to(out.resolve()) for d in tmpdirs), tmpdirs
    finally:
        subprocess.run = real
        os.environ.pop("TLC_JAVA")


def test_a_simulated_row_is_red_only_when_one_seeded_worker_reaches_the_violation_in_time():
    """Example-based: the input space is TLC's two outcomes of a simulated row (violation, time limit).
    Each SIMULATED row runs alone as a seeded simulation with one worker and its time limit; a run killed at the
    limit is a mismatch, never a pass."""
    os.chdir(ROOT)
    run = load_run()
    for outcome in ("violated", "time limit"):
        starts = []

        def fake_run(cmd, stdout=None, stderr=None, cwd=None, timeout=None, **_):
            starts.append((cmd, timeout))
            if outcome == "time limit":
                raise subprocess.TimeoutExpired(cmd, timeout)
            prop = (Path(cwd) / cmd[cmd.index("-config") + 1]).read_text().split()[-1]
            stdout.write(f"Error: Invariant {prop} is violated.\nState 1: <Initial predicate>\n"
                         "The number of states generated: 7\n")
            return subprocess.CompletedProcess(cmd, run.TLC_SAFETY)

        rows = [r for r in run.all_rows() if r.key in run.SIMULATED]
        assert len(rows) == len(run.SIMULATED), (rows, run.SIMULATED)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "jar").write_text("")
            java = os.environ.get("TLC_JAVA")
            cache = os.environ["TLC_CACHE_DIR"]
            os.environ.update(TLC_JAVA=str(stub_java(root)), TLC_CACHE_DIR=str(root / "cache"))
            run.tlc_runner.java()
            real = subprocess.run
            subprocess.run = fake_run
            try:
                mismatches = run.check_rows(root / "jar", root, {}, rows)
            finally:
                subprocess.run = real
                os.environ["TLC_CACHE_DIR"] = cache
                if java is None:
                    os.environ.pop("TLC_JAVA")
                else:
                    os.environ["TLC_JAVA"] = java
        assert len(starts) == len(rows), starts
        for cmd, timeout in starts:
            name = Path(cmd[cmd.index("-metadir") + 1]).name
            assert timeout == run.SIMULATED[name], (name, timeout)
            assert cmd[cmd.index("-workers") + 1] == "1", cmd
            assert " ".join(run.SIMULATION) in " ".join(cmd), cmd
        if outcome == "violated":
            assert not mismatches, mismatches
        else:
            assert sorted(mismatches) == sorted(f"{r.key}: expected violation not reached in {run.SIMULATED[r.key]} s"
                                                for r in rows), mismatches


# tests that build with cargo: `--cargo` runs them; the cargo-free gate runs the others
NEEDS_CARGO = ("test_a_drift_only_change_with_fresh_modules_runs_no_spec",)

AT_ONCE = 4


def run_test(name: str, folder: Path):
    """(name, seconds, exit code, output) of one test function as its own program, with its own TMPDIR and TLC cache."""
    (folder / "tmp").mkdir(parents=True)
    env = dict(os.environ, TMPDIR=str(folder / "tmp"), TLC_CACHE_DIR=str(folder / "tlc-cache"))
    start = time.monotonic()
    done = subprocess.run([sys.executable, __file__, "--test", name], stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                          text=True, env=env)
    return name, time.monotonic() - start, done.returncode, done.stdout


def run_tests(cargo: bool):
    names = sorted(n for n in globals() if n.startswith("test_") and (n in NEEDS_CARGO) == cargo)
    with tempfile.TemporaryDirectory() as tmp, concurrent.futures.ThreadPoolExecutor(AT_ONCE) as pool:
        ran = list(pool.map(lambda name: run_test(name, Path(tmp) / name), names))
    red = []
    for name, seconds, code, output in ran:
        print(output, end="")
        if code != 0 or output.splitlines()[-1:] != [f"PASS {name}"]:
            red.append(name)
    print(f"seconds per test: {', '.join(f'{n} {s:.1f}' for n, s, _, _ in sorted(ran, key=lambda r: -r[1]))}")
    print(f"{len(names)} tests, red: {' '.join(red) or 'none'}")
    return not red


if __name__ == "__main__":
    if sys.argv[1:2] == ["--test"]:
        name = sys.argv[2]
        seed = random.randrange(2**32)
        globals()[name]()
        calls = compare_with_processes(random.Random(seed))
        print(f"{name}: {calls} gate calls, differential seed {seed}")
        print(f"PASS {name}")
        sys.exit(0)
    assert sys.argv[1:] in ([], ["--cargo"]), f"usage: {sys.argv[0]} [--cargo] | --test <name>"
    if not run_tests(sys.argv[1:] == ["--cargo"]):
        sys.exit(1)
    print("PASS")
