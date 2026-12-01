"""run.py keeps its exit codes apart: 2 for every crash of the script itself,
never the 1 that means an outcome differs. Its --if-touched gate runs the specs
for a modelled file, skips otherwise, and never reads a broken anchor, a missing
tool or an empty path list as "nothing touched".
Without arguments it runs the tests that call no cargo; `--cargo` runs the others."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import itertools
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


def load_run():
    spec = importlib.util.spec_from_file_location("run", RUN)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def gate(root: Path, paths: str | None, env_extra=None, tree: Path = ROOT):
    """run.py --if-touched of `tree` with a stub `java` on PATH and a missing TLC jar, from `tree`:
    a run that starts TLC ends with exit 2 naming the jar, so it is told apart from a skip."""
    bin_dir = root / "bin"
    bin_dir.mkdir(exist_ok=True)
    java = bin_dir / "java"
    java.write_text("#!/bin/sh\nexit 0\n")
    java.chmod(0o755)
    env = dict(os.environ, PATH=f"{bin_dir}:{os.environ['PATH']}", TLA2TOOLS_JAR=str(root / "no-jar"), **(env_extra or {}))
    changed = root / "changed.txt"
    if paths is not None:
        changed.write_text(paths)
    return subprocess.run([sys.executable, str(tree / RUN.relative_to(ROOT)), "--out", str(root / "out"),
                           "--if-touched", str(changed)], capture_output=True, text=True, env=env, cwd=tree)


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
    inputs = run.GENERATOR_INPUTS.read_text().split()
    run.require_java = lambda: None
    run.tla_jar = lambda: Path("no-jar")
    argv = sys.argv
    wrong = []
    try:
        for checked_in, derived, named in stale_generator_inputs(inputs):
            run.derive_generator_inputs = lambda derived=derived: derived
            for changed in ("Cargo.lock", MODELLED):
                with tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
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
    assert not wrong, f"stale generator inputs that did not fail the run before the build: {wrong}"


def test_a_clean_tree_skips_naming_its_reason():
    with tempfile.TemporaryDirectory() as tmp:
        for name, paths in (("empty", ""), ("blank lines", "\n\n")):
            done = gate(Path(tmp), paths)
            assert (done.returncode, done.stdout.strip()) == (0, "SKIP: no changed path"), (name, done.stdout, done.stderr)


def test_a_missing_or_unreadable_path_list_is_an_error_not_a_skip():
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        done = gate(root, None)
        assert done.returncode == 2 and "SKIP" not in done.stdout, (done.returncode, done.stdout, done.stderr)
        (root / "changed.txt").mkdir()
        done = gate(root, None)
        assert done.returncode == 2 and "SKIP" not in done.stdout, (done.returncode, done.stdout, done.stderr)


def test_missing_java_exits_2_naming_the_search_path():
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "changed.txt").write_text(f"{MODELLED}\n")
        env = dict(os.environ, PATH=str(root), TLA2TOOLS_JAR=str(root / "no-jar"))
        done = subprocess.run([sys.executable, str(RUN), "--out", str(root / "out"), "--if-touched", str(root / "changed.txt")],
                              capture_output=True, text=True, env=env, cwd=ROOT)
        assert done.returncode == 2 and f"PATH={root}" in done.stderr, (done.returncode, done.stderr)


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
            start = time.monotonic()
            run.modelled_files(specs)
            took = time.monotonic() - start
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
            (root / "bin/java").write_text("#!/bin/sh\nexit 0\n")
            (root / "bin/java").chmod(0o755)
            (root / "tla2tools.jar").write_text("")
            (root / "changed.txt").write_text(f"{path}\n")
            env = dict(os.environ, PATH=f"{root / 'bin'}:{os.environ['PATH']}", TLA2TOOLS_JAR=str(root / "tla2tools.jar"))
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
    """A copy of what the --if-touched decision reads: this folder's specs, run.py,
    generator-inputs.txt, and every file a `Models:` comment anchors."""
    os.chdir(ROOT)
    run = load_run()
    for path in [*RUN.parent.glob("*.tla"), RUN, run.GENERATOR_INPUTS,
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


def test_every_file_cargo_reads_by_name_runs_the_drift_check_present_or_absent():
    wrong = []
    for path, present, runs in cargo_named_paths():
        with tempfile.TemporaryDirectory() as tmp:
            tree = Path(tmp) / "tree"
            decision_tree(tree)
            if present:
                (tree / path).parent.mkdir(parents=True, exist_ok=True)
                (tree / path).write_text("")
            done = gate(Path(tmp), f"{path}\n", tree=tree)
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


# tests that build with cargo: `--cargo` runs them; the cargo-free gate runs the others
NEEDS_CARGO = ("test_a_drift_only_change_with_fresh_modules_runs_no_spec",)

if __name__ == "__main__":
    assert sys.argv[1:] in ([], ["--cargo"]), f"usage: {sys.argv[0]} [--cargo]"
    cargo = sys.argv[1:] == ["--cargo"]
    if not cargo:
        test_a_crash_before_any_tool_exits_2()
    for name, test in sorted(globals().items()):
        if (name.startswith("test_") and name != "test_a_crash_before_any_tool_exits_2"
                and (name in NEEDS_CARGO) == cargo):
            test()
    print("PASS")
