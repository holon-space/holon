#!/usr/bin/env python3
"""Property tests for scripts/test-input-key.py, over copies of the fixture workspace scripts/fixtures/test-input-key.

    uv run --no-project --with hypothesis python scripts/test-test-input-key.py [test ...]
    uv run --no-project --with hypothesis python scripts/test-test-input-key.py --fault <F>

CASES=<n> sets the examples per test (default 6). KEY_CMD=<path> runs the properties against another copy of the
command. --fault <F> runs the test named in FAULTS against a copy of the command with fault F planted, and prints
CAUGHT only when that test fails on its own assertion.

Properties, for each input kind of the fixture (one test each):
- a drawn edit of that input changes the key of exactly the targets written in its READERS row, and no other;
- reverting the edit gives the first keys back;
- c and c::undeclared (an undeclared run-time read) print always-run in every run, the other targets a key;
- two copies of the tree at drawn paths print equal keys; edits nobody reads change no key;
- a run-time read in crates/c/src/scanned.rs, which the lib of c includes, makes c::fixture_read and c::runtime_env
  print always-run, unless it sits in an exact `#[cfg(test)]` item whose extent the command can close;
- a DECLARATIONS entry whose line its scanned file does not hold stops the command with an error naming the entry;
- a run-time read added to a build script or a proc macro never prints always-run;
- a run-time read in a test target of c, in b as a dev-dependency of c, or in a lib that a spawned example links,
  in any spelling outside the allow-list (a const path, a bound name, a multi-line, imported or aliased form, a
  qualified or UFCS path, a module name passed to a macro, a dir or process read) makes the targets that run it print always-run; so does a
  token in a macro name or an attribute (env!, #[path]) that reads nothing at run time; a literal or const env name
  read by std::env::var, option_env!, a mention in a comment or string, a local type, and an fs write keep a key that
  tracks the input;
- a dev-dependency of a package is in the key of its test targets;
- a third-party crate in a package closure makes the targets that link it, and the tests that spawn a target that
  links it, print always-run, unless it is on the command's PURE_CRATES (walkdir is not, itoa is);
- the run-time read of the fixture example is scanned only for the binaries that run it: the example itself when it
  has `test = true`, and a test that spawns it; a test that spawns a bin without run-time reads keeps a key;
- a test that spawns a program that is not a workspace target (an external program, a shell) prints always-run; the
  program name only in a comment or a string keeps a key; a spawn through a const, also one bound to
  CARGO_BIN_EXE_<name>, prints always-run;
- the command reads from the target dir only rustc's dep-info and artifacts in build/<pkg>/<hash>/out/, the
  build script stdout, and the uplifted executables; a drawn edit to a cargo-written look-alike changes no key;
- a target dir that holds cargo's old build-dir layout (deps/*.d, build/<pkg>-<hash>/) stops the command with an
  error that names the layout and prints no line, also when cargo first reports an old-layout build script; another extra dir in the profile dir changes no key.
The readers are written out here from the fixture's sources, not derived from the command.
"""
import glob
import os
import re
import shutil
import subprocess
import sys
import tempfile

from hypothesis import Phase, assume, example, given, settings
from hypothesis import strategies as st

# A fault run needs a failing example, not the smallest one.
settings.register_profile("fault", phases=[Phase.explicit, Phase.reuse, Phase.generate])
if sys.argv[1:2] == ["--fault"]:
    settings.load_profile("fault")

REPO = os.path.dirname(os.path.dirname(os.path.realpath(__file__)))
FIXTURE = os.path.join(REPO, "scripts", "fixtures", "test-input-key")
COMMAND = os.path.join(REPO, "scripts", "test-input-key.py")
CASES = int(os.environ.get("CASES", "6"))

B_SIDE = {"b", "b::b_it", "b::bin/b-tool"}
A_SIDE = {"a", "a::a_it"} | B_SIDE
C_KEYED = {"c::fixture_read", "c::runtime_env"}
# c's unit tests and c::undeclared read data/undeclared.txt undeclared; c::fixture_read and c::runtime_env link the
# lib of c built without cfg(test), so its test module is not in them. a::path_attr and b::abs_include read nothing
# at run time, but their #[path] and env! tokens are mentions.
ALWAYS = {"c", "c::undeclared", "a::path_attr", "b::abs_include"}
KEYED = A_SIDE | C_KEYED
TARGETS = KEYED | ALWAYS

# Files that the fixture's sources read, and the targets that read them. Rust files get a comment appended.
FILE_READERS = {
    "source": {"shared/common.rs": A_SIDE, "crates/b/examples/b-example.rs": B_SIDE},
    # The binary of b is in the key of every test target of b: b_it can run it.
    "bin-input": {"crates/b/src/bin/b-tool.rs": B_SIDE, "data/bin-only.txt": B_SIDE},
    "include-relative": {"data/a.txt": A_SIDE, "crates/b/assets/blob.bin": B_SIDE},
    "include-absolute": {"data/abs.txt": B_SIDE},
    "build-input": {"data/build-input.txt": A_SIDE},
    "declared-fixture": {"data/fixture.txt": {"c::fixture_read"}},
    "package-file": {"crates/c/notes.txt": C_KEYED, "crates/a/Cargo.toml": A_SIDE},
    # e is only a build-dependency of a, so b reaches it through that edge.
    "build-dependency": {"crates/e/src/lib.rs": A_SIDE, "crates/e/notes.txt": A_SIDE},
    "undeclared-read": {"data/undeclared.txt": set()},
    "unrelated": {"data/unrelated.txt": set(), "README.md": set(), "data/example.txt": set()},
}
ENV_READERS = {"build-env": ("TIK_BUILD_ENV", A_SIDE), "compile-env": ("TIK_COMPILE_ENV", B_SIDE),
               "example-env": ("TIK_EXAMPLE_ENV", B_SIDE), "runtime-env": ("TIK_RUNTIME_ENV", {"c::runtime_env"}),
               "unrelated-env": ("TIK_UNRELATED", set())}

# fault -> (test that must catch it, then pairs of: source text of the command, its replacement)
FAULTS = {
    "scan-example-sources": ("test_example_scope", "                if dep_info == own_dep_info or kinds & LIB_KINDS:",
                             '                if not {"custom-build", "proc-macro"} & kinds:'),
    "drop-spawned-reads": ("test_example_scope", "                    todo += sorted(spawned)", "                    pass"),
    "unresolved-spawn-no-reason": ("test_example_scope",
                                   'reasons.append(f"spawn of a {kind} the scan cannot name {rel}:{number}")', "pass"),
    # One fault per reason row of the command: its reason write becomes a no-op. Each test draws a binary where that
    # row is the only reason.
    "cfg-unclosed-no-reason": ("test_cfg_test_items",
                               'reasons.append(f"cfg(test) item without a closed extent in {rel}")', "pass"),
    "unmasked-no-reason": ("test_cfg_test_items",
                           'return entries, reasons + [f"literal or comment without an end in {rel}"], []',
                           "return entries, reasons, []"),
    "runtime-read-no-reason": ("test_runtime_read_forms", 'reasons.append(f"runtime read {rel}:{number}")', "pass"),
    "mention-no-reason": ("test_runtime_read_forms",
                          'reasons.append(f"runtime fs, env, process or path use the scan does not allow {rel}:',
                          '(f"runtime fs, env, process or path use the scan does not allow {rel}:'),
    "file-reasons-dropped": ("test_runtime_read_forms", "return entries, reasons, spawns(masked, literals)",
                             "return entries, [], spawns(masked, literals)"),
    "closure-reasons-dropped": ("test_third_party_crate", "return members, reasons", "return members, []"),
    "spawned-closure-reasons-dropped": ("test_spawned_third_party_crate",
                                        "spawned, reasons = checked_closure(package)",
                                        "spawned, reasons = checked_closure(package)[0], []"),
    "linked-reasons-dropped": ("test_spawned_third_party_crate", "return files, reasons", "return files, []"),
    "binary-closure-reasons-dropped": ("test_third_party_crate", "members, reasons = checked_closure(package)",
                                       "members, reasons = checked_closure(package)[0], []"),
    "scan-why-dropped": ("test_runtime_read_forms",
                         "more, why, spawned_targets = runtime_entries(tree, rel, f in own_sources)",
                         "(more, _, spawned_targets), why = runtime_entries(tree, rel, f in own_sources), []"),
    "scan-why-not-added": ("test_runtime_read_forms", "\n            reasons += why\n", "\n            pass\n"),
    "spawn-why-dropped": ("test_spawned_third_party_crate", "spawned, why = linked_sources(*found)",
                          "(spawned, _), why = linked_sources(*found), []"),
    "spawn-why-not-added": ("test_spawned_third_party_crate", "\n                    reasons += why\n",
                            "\n                    pass\n"),
    # One fault per allow-list entry of the run-time scan, each widening the entry.
    "drop-external-spawn": ("test_example_scope", r"EXAMPLE_PATH = re.compile(r'.*target/.*examples/[A-Za-z0-9_-]+')",
                            r"EXAMPLE_PATH = re.compile(r'.*')"),
    "accept-env-read-by-any-name": ("test_runtime_read_forms", 'else consts.get(m["const"])',
                                    'else consts.get(m["const"], m["const"])'),
    "accept-any-fs-call": ("test_runtime_read_forms", r"fs\s*::\s*(?:write|", r"fs\s*::\s*(?:\w+|write|"),
    "accept-options-read": ("test_runtime_read_forms", "if opened and not re.search(", "if opened or not re.search("),
    "no-use-items": ("test_runtime_read_forms", "    return list(MENTION.finditer(masked))",
                     ("    return [m for m in MENTION.finditer(masked)\n"
                      "            if not any(u.start() <= m.start() < u.end() for u in re.finditer(r'\\buse\\b[^;]*;', masked))]")),
    "accept-any-env-macro-program": ("test_example_scope", r"BIN_EXE = re.compile(r'CARGO_BIN_EXE_[A-Za-z0-9_-]+')",
                                     r"BIN_EXE = re.compile(r'[A-Za-z0-9_-]+')"),
    "drop-allowed-env-names": ("test_runtime_keyed_forms", "names += [name for _, _, name in forms if name]",
                               "names += []"),
    "module-names-never-count": ("test_runtime_read_forms", r"\b(?:fs|env|process|path|File",
                                 r"\b(?:File"),
    "spawned-own-files-only": ("test_spawned_lib_read", "        for p in spawned:\n", "        for p in []:\n"),
    "accept-unlisted-crates": ("test_third_party_crate", "and names[p] not in PURE_CRATES:",
                               "and names[p] not in PURE_CRATES and False:"),
    "ignore-pure-crates": ("test_third_party_crate", "and names[p] not in PURE_CRATES:", "and True:"),
    "drop-third-party-reason": ("test_third_party_crate", 'reasons.append(f"third-party crate {names[p]} is not on PURE_CRATES")',
                                "pass"),
    "workspace-crates-as-third-party": ("test_third_party_crate",
                                        "if not packages[p].startswith(tree.root + os.sep) and packages[p] != tree.root",
                                        "if packages[p].startswith(tree.root + os.sep) or packages[p] == tree.root"),
    "drop-dev-dependencies": ("test_dev_dependency",
                              'seen, stack = {package}, [d["pkg"] for d in nodes[package]["deps"]]',
                              ('seen, stack = {package}, [d["pkg"] for d in nodes[package]["deps"]'
                              ' if any(k["kind"] in (None, "build") for k in d["dep_kinds"])]')),
    "drop-build-dependencies": ("test_build_dependency",
        'if any(k["kind"] in (None, "build") for k in d["dep_kinds"])]',
        'if any(k["kind"] in (None,) for k in d["dep_kinds"])]'),
    "scan-literal-one-line-forms-only": (
        "test_runtime_read_forms", "    for m in mentions(masked):",
        r"""    for m in re.finditer(r'\benv::var(?:_os)?(?=\(\s*")|\bfs::\w+\(\s*"[^"\n]*"\s*\)', source):"""),
    "drop-rs-dep-info": ("test_source", 'entries += [tree.entry("dep-info", f) for f in files]',
                            'entries += [tree.entry("dep-info", f) for f in files if not f.endswith(".rs")]'),
    "drop-non-rs-dep-info": ("test_include_relative", 'entries += [tree.entry("dep-info", f) for f in files]',
                                'entries += [tree.entry("dep-info", f) for f in files if f.endswith(".rs")]'),
    # Non-.rs entries only: a wrong .rs path crashes the run-time scan, which is no catch.
    "relative-against-package-dir": (
        "test_include_relative",
        "files, env = parse_dep_info(dep_info, tree.root)",
        "files, env = parse_dep_info(dep_info, tree.root, packages[p])",
        "def parse_dep_info(path, root):", "def parse_dep_info(path, root, package_dir):",
        "                        files.add(os.path.normpath(os.path.join(root, dep)))",
        ("                        base = root if os.path.isabs(dep) or dep.endswith('.rs') else package_dir\n"
         "                        files.add(os.path.normpath(os.path.join(base, dep)))")),
    "no-workspace-relative-names": ("test_two_worktrees_equal", '((self.target, "<target>"), (self.root, "<ws>"))',
                                       '((self.target, "<target>"),)'),
    "drop-absolute-dep-info": ("test_include_absolute",
                                  "                        files.add(os.path.normpath(os.path.join(root, dep)))",
                                  ("                        if not os.path.isabs(dep):\n"
                                   "                            files.add(os.path.normpath(os.path.join(root, dep)))")),
    "drop-rerun-if-changed": ("test_build_input", 'if key == "rerun-if-changed":',
                                 'if key == "rerun-if-changed-dropped":'),
    "drop-rerun-if-env-changed": ("test_build_env", 'elif key == "rerun-if-env-changed":',
                                     'elif key == "rerun-if-env-changed-dropped":'),
    "drop-env-dep": ("test_compile_env", "for k, v in env.items()]", "for k, v in env.items() if False]"),
    "drop-cargo-lock": ("test_cargo_lock", 'for rel in ("Cargo.lock", ', "for rel in ("),
    "drop-rustflags": ("test_rustflags", 'BUILD_ENV_NAMES = ("RUSTFLAGS", ', "BUILD_ENV_NAMES = ("),
    "drop-cargo-args": ("test_profile", 'f"args\\t{json.dumps(args)}"', '"args"'),
    "drop-rustc-version": ("test_toolchain", "f\"rustc\\t{run([rustc, '-vV'], tree.root)}\"", '"rustc"'),
    "drop-declared-fixture": ("test_declared_fixture", 'for p in found.get("paths", [])]',
                                  'for p in found.get("paths", []) if False]'),
    "drop-package-files": ("test_package_file", "for f in files_of[p]]", "for f in files_of[p] if False]"),
    "drop-runtime-env": ("test_runtime_env", 'if name not in ("CARGO_MANIFEST_DIR", "CARGO_WORKSPACE_DIR"):',
                             "if False:"),
    "never-always-run": ("test_undeclared_read", "        if reasons:", "        if False:"),
    "own-package-only": ("test_source", "for p in sorted(members):", "for p in [package]:"),
    "scan-test-items-of-dependencies": ("test_declared_fixture", "    if not own:", "    if False:"),
    "drop-declaration-line-check": ("test_declared_fixture", "    if dead:\n", "    if False:\n"),
    "skip-test-items-of-own-unit": ("test_undeclared_read", "    if not own:", "    if True:"),
    "skip-unclosed-item-to-end-of-file": ("test_cfg_test_items", "if end is None:\n            return None",
                                              "if end is None:\n            end = len(masked)"),
    "skip-every-cfg-naming-test": ("test_cfg_test_items", r"CFG_TEST = re.compile(r'#\[cfg\(test\)\]')",
                                       r"CFG_TEST = re.compile(r'#\[cfg\w*\([^\]]*\btest\b[^\]]*\]')"),
    "no-raw-string-masking": ("test_cfg_test_items", "elif (m := RAW_STRING.match(source, i))",
                                  "elif False and (m := RAW_STRING.match(source, i))"),
    "non-nesting-block-comments": ("test_cfg_test_items", "depth, end = depth + 1, end + 2", "end += 2"),
    "no-char-masking": ("test_cfg_test_items", "(m := STRING.match(source, i)) or (m := CHAR.match(source, i))",
                            "(m := STRING.match(source, i))"),
    "scan-unmasked-when-masking-fails": ("test_cfg_test_items", "if view is None:\n        return None",
                                         "if view is None:\n        view = source, {}",
                                         ('    if view is None:\n        return entries, reasons + [f"literal or comment'
                                          ' without an end in {rel}"], []'),
                                         "    if view is None:\n        view = source, dict.fromkeys(range(len(source)), '')"),
    "drop-executable-units": ("test_bin_input", "            else:\n                units.setdefault(",
                                  '            elif "bin" not in m["target"]["kind"]:\n                units.setdefault('),
    "take-cargo-uplift-dep-file": ("test_example_env", "    if not RUSTC_OUT_DIR.search(directory):",
                                       ('    if not os.path.exists(os.path.join(directory, stem + ".d"))'
                                        " and not RUSTC_OUT_DIR.search(directory):")),
    "drop-old-layout-guard": ("test_layout", '        if os.path.isdir(os.path.join(profile, "deps")):',
                                  "        if False:"),
    "drop-test-env": ("test_test_env", "if name in TEST_ENV_NAMES or name.startswith(TEST_ENV_PREFIXES):",
                          "if False:"),
    "search-raw-text": ("test_runtime_keyed_forms", "    for m in mentions(masked):", "    for m in mentions(source):"),
    "walk-skips-closure-check": ("test_spawned_third_party_crate", "        spawned, reasons = checked_closure(package)",
                                 '        spawned, reasons = closure(meta["resolve"], package), []'),
    "key-every-env": ("test_unrelated_env", "if name in BUILD_ENV_NAMES or name.startswith(BUILD_ENV_PREFIXES):",
                      "if True:"),
    "key-every-root-file": ("test_unrelated",
                            '    entries.append(f"command\\t{tree.digest(os.path.realpath(__file__))}")',
                            ('    entries.append(f"command\\t{tree.digest(os.path.realpath(__file__))}")\n'
                             '    listed = run(["git", "ls-files", "-co", "--exclude-standard", "-z"], tree.root)\n'
                             '    entries += [tree.entry("global", os.path.join(tree.root, r))\n'
                             '                for r in filter(None, listed.split("\\0"))]')),
}

SCRATCH = tempfile.mkdtemp(prefix="test-input-key-")
_roots = {}


# Runs the command with an audit hook that writes every path it opens to the log file.
AUDITED = """import runpy, sys
log = open(sys.argv[1], "w")
sys.addaudithook(lambda event, args: event == "open" and isinstance(args[0], str) and print(args[0], file=log, flush=True))
sys.argv = sys.argv[2:]
runpy.run_path(sys.argv[0], run_name="__main__")
"""


def printed(root, args=(), opened=None, targets=TARGETS, **env):
    """{target: key or 'always-run ...'} printed by the command for the tree at root.

    opened: a log file that gets every path the command opens."""
    full = dict(os.environ)
    for k, v in env.items():
        if v is None:
            full.pop(k, None)
        else:
            full[k] = v
    audit = ["-c", AUDITED, opened] if opened else []
    out = subprocess.run([sys.executable, *audit, os.environ.get("KEY_CMD", COMMAND), *args], cwd=root, env=full,
                         capture_output=True, text=True, check=False)
    if out.returncode != 0:
        raise RuntimeError(f"command failed in {root} (exit {out.returncode}):\n{out.stderr[-3000:]}")
    result = dict(line.split(" ", 1) for line in out.stdout.splitlines())
    assert set(result) == targets, f"targets printed {sorted(result)}, expected {sorted(targets)}"
    return result


def keys(root, args=(), **env):
    """printed(), with ALWAYS always-run and every other target keyed."""
    return expect(printed(root, args, **env), ALWAYS, KEYED)


def expect(result, always, keyed):
    for t in always:
        assert result[t].startswith("always-run "), f"{t} printed {result[t]!r}, expected always-run"
    for t in keyed:
        assert not result[t].startswith("always-run"), f"{t} printed {result[t]!r}, expected a key"
    return result


def copy_tree(*parts):
    root = os.path.join(SCRATCH, str(len(os.listdir(SCRATCH))), *parts)
    os.makedirs(os.path.dirname(root), exist_ok=True)
    shutil.copytree(FIXTURE, root, ignore=shutil.ignore_patterns("target"))
    subprocess.run(["git", "init", "-q"], cwd=root, check=True)
    return root


def baseline(name, env):
    """A built copy of the fixture and its keys, shared by the examples of one test."""
    if name not in _roots:
        root = copy_tree(name, "ws")
        if name == "include-absolute":
            # A literal absolute path has no token; it is written into this copy only, as it names the copy.
            with open(os.path.join(root, "crates", "b", "src", "lib.rs"), "a") as fh:
                fh.write(f'\npub const B_ABS: &str = include_str!("{os.path.join(root, "data", "abs.txt")}");\n')
        _roots[name] = (root, keys(root, **env))
    return _roots[name]


def changed(before, after):
    return {t for t in KEYED if before[t] != after[t]}


def check(name, readers, edit, revert, args=(), base_env=(), **env):
    base_env = dict(base_env)
    root, before = baseline(name, base_env)
    edit(root)
    try:
        after = keys(root, args, **{**base_env, **env})
    finally:
        revert(root)
    assert changed(before, after) == readers, (
        f"{name}: keys changed for {sorted(changed(before, after))}, readers are {sorted(readers)}")
    again = keys(root, **base_env)
    assert again == before, f"{name}: revert changed keys of {sorted(changed(before, again))}"


def assert_named_always(name, target, reason):
    """The baseline of test `name` printed always-run for target, with a reason that names the token."""
    printed_ = _roots[name][1][target]
    assert printed_.startswith("always-run ") and reason in printed_, (
        f"{target} printed {printed_!r}, expected always-run naming {reason!r}")


def file_edit(path, text):
    def edit(root):
        p = os.path.join(root, path)
        shutil.copy2(p, p + ".orig")
        with open(p, "a") as fh:
            fh.write(f"\n{'#' if path.endswith('.toml') else '//' if path.endswith('.rs') else ''} {text}\n")

    def revert(root):
        p = os.path.join(root, path)
        os.replace(p + ".orig", p)
    return edit, revert


def nothing(root):
    pass


TEXT = st.text(st.characters(min_codepoint=97, max_codepoint=122), min_size=1, max_size=12)


def file_kind_test(kind):
    @settings(max_examples=CASES, deadline=None, database=None)
    @given(st.sampled_from(sorted(FILE_READERS[kind])), TEXT)
    def test(path, text):
        check(kind, FILE_READERS[kind][path], *file_edit(path, text))
    test.__name__ = "test_" + kind.replace("-", "_")
    return test


def env_kind_test(kind):
    name, readers = ENV_READERS[kind]

    @settings(max_examples=CASES, deadline=None, database=None)
    @given(TEXT)
    def test(value):
        check(kind, readers, nothing, nothing, **{name: value})
    test.__name__ = "test_" + kind.replace("-", "_")
    return test


test_source = file_kind_test("source")
test_bin_input = file_kind_test("bin-input")
test_include_relative = file_kind_test("include-relative")


@settings(max_examples=CASES, deadline=None, database=None)
@given(st.sampled_from(sorted(FILE_READERS["include-absolute"])), TEXT)
def test_include_absolute(path, text):
    """A literal absolute include in b's lib (written into this test's own copy) keys b; the env!-built one in
    b::abs_include is always-run."""
    check("include-absolute", FILE_READERS["include-absolute"][path], *file_edit(path, text))
    assert_named_always("include-absolute", "b::abs_include", "crates/b/tests/abs_include.rs:1: env")


test_build_input = file_kind_test("build-input")
DECLARED_LINE = 'let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/fixture.txt");'


@settings(max_examples=CASES, deadline=None, database=None)
@given(st.sampled_from(sorted(FILE_READERS["declared-fixture"])), TEXT, st.booleans())
@example("data/fixture.txt", "probe", True)
def test_declared_fixture(path, text, dead):
    """An edit of the declared fixture changes the key of its reader; a DECLARATIONS entry whose line its scanned
    file does not hold (a comment drawn into that line) stops the command with an error that names the entry."""
    if not dead:
        check("declared-fixture", FILE_READERS["declared-fixture"][path], *file_edit(path, text))
        return
    root = copy_tree("declared-dead", "ws")
    rel = os.path.join("crates", "c", "tests", "fixture_read.rs")
    with open(os.path.join(root, rel)) as fh:
        source = fh.read()
    assert source.count(DECLARED_LINE) == 1, f"{rel} no longer holds the declared line"
    with open(os.path.join(root, rel), "w") as fh:
        fh.write(source.replace(DECLARED_LINE, DECLARED_LINE.replace("let path =", f"let path /* {text} */ =")))
    out = subprocess.run([sys.executable, os.environ.get("KEY_CMD", COMMAND)], cwd=root, capture_output=True,
                         text=True, check=False)
    assert out.returncode != 0 and out.stdout == "", f"dead entry: printed {out.stdout[:600]!r} (exit {out.returncode})"
    assert repr(rel) in out.stderr and repr(DECLARED_LINE) in out.stderr, (
        f"dead entry: the error does not name the entry: {out.stderr[-600:]}")


test_package_file = file_kind_test("package-file")
test_build_dependency = file_kind_test("build-dependency")
test_undeclared_read = file_kind_test("undeclared-read")
test_unrelated = file_kind_test("unrelated")
test_build_env = env_kind_test("build-env")
test_compile_env = env_kind_test("compile-env")
test_runtime_env = env_kind_test("runtime-env")
test_example_env = env_kind_test("example-env")
test_unrelated_env = env_kind_test("unrelated-env")


@settings(max_examples=CASES, deadline=None, database=None)
@given(st.sampled_from([("--release",), ("--profile", "tik")]))
def test_profile(args):
    check("profile", KEYED, nothing, nothing, args)


@settings(max_examples=CASES, deadline=None, database=None)
@given(TEXT)
def test_rustflags(flag):
    check("rustflags", KEYED, nothing, nothing, RUSTFLAGS=f"--cfg tik_{flag}")


@settings(max_examples=CASES, deadline=None, database=None)
@given(TEXT)
def test_toolchain(line):
    # One wrapper path for every run: RUSTC is a keyed build env var, only its -vV output may differ.
    wrapper, extra = os.path.join(SCRATCH, "rustc-wrapper.sh"), os.path.join(SCRATCH, "rustc-extra-line")
    if not os.path.exists(wrapper):
        with open(extra, "w") as fh:
            fh.write("")
        with open(wrapper, "w") as fh:
            fh.write(f'#!/bin/sh\nif [ "$1" = -vV ]; then "{shutil.which("rustc")}" -vV; cat "{extra}"; '
                     f'else exec "{shutil.which("rustc")}" "$@"; fi\n')
        os.chmod(wrapper, 0o755)

    def edit(root):
        with open(extra, "w") as fh:
            fh.write(f"tik: {line}\n")

    def revert(root):
        with open(extra, "w") as fh:
            fh.write("")
    check("toolchain", KEYED, edit, revert, base_env={"RUSTC": wrapper})


@settings(max_examples=CASES, deadline=None, database=None)
@given(st.sampled_from(["3"]))
def test_cargo_lock(version):
    def edit(root):
        p = os.path.join(root, "Cargo.lock")
        shutil.copy2(p, p + ".orig")
        with open(p) as fh:
            text = fh.read()
        assert "\nversion = 4\n" in text
        with open(p, "w") as fh:
            fh.write(text.replace("\nversion = 4\n", f"\nversion = {version}\n"))

    def revert(root):
        p = os.path.join(root, "Cargo.lock")
        os.replace(p + ".orig", p)
    check("cargo-lock", KEYED, edit, revert)


@settings(max_examples=max(2, CASES // 2), deadline=None, database=None)
@given(st.lists(TEXT, min_size=1, max_size=3), st.lists(TEXT, min_size=1, max_size=3))
def test_two_worktrees_equal(first, second):
    if first == second:
        second = second + ["other"]
    a = copy_tree(*first, "ws")
    b = copy_tree(*second, "ws")
    ka, kb = keys(a), keys(b)
    assert {t: ka[t] for t in KEYED} == {t: kb[t] for t in KEYED}, (
        f"worktrees {a} and {b}: keys differ for {sorted(changed(ka, kb))}")


@settings(max_examples=CASES, deadline=None, database=None)
@given(st.sampled_from(["RUST_LOG", "RUST_TEST_THREADS", "PROPTEST_CASES", "NEXTEST_PROFILE"]), TEXT)
def test_test_env(name, value):
    assume(os.environ.get(name) != value)
    check("test-env", KEYED, nothing, nothing, **{name: value})


EXACT = "#[cfg(test)]"
NEAR_MISSES = ['#[cfg(any(test, feature = "x"))]', "#[cfg(all(test, unix))]", "#[cfg_attr(test, allow(dead_code))]"]
RAW = 'const _: &str = r#"a"}"b"#;'
NESTED_COMMENT = "/* } /* } */ } */"
LIFETIME = "fn l<'a>(x: &'a str) -> char { let _ = x; '}' }"
BYTE_CHAR = "const _: u8 = b'}';"
DECOR = [RAW, 'const _: &[u8] = br"{";', 'const _: &[u8] = b"}{";', LIFETIME, BYTE_CHAR, NESTED_COMMENT, "// } {",
         r'const _: &str = "\"}{\"";']
READ = 'fn r() { let _ = std::fs::read_to_string("../../data/undeclared.txt"); }'
SCANNED = "crates/c/src/scanned.rs"
NEUTRAL = "// Text that test_cfg_test_items of scripts/test-test-input-key.py replaces.\n"


@settings(max_examples=CASES, deadline=None, database=None)
@given(st.sampled_from([EXACT, *NEAR_MISSES]), *[st.lists(st.sampled_from(DECOR), max_size=3)] * 3,
       st.sampled_from(["closed", "missing-brace", "open-comment"]), st.booleans(), st.booleans())
@example(EXACT, [], [], [], "missing-brace", False, False)
@example(EXACT, [], [], [], "open-comment", False, False)
@example(EXACT, [], [], [], "missing-brace", False, True)
@example(EXACT, [], [], [], "open-comment", False, True)
@example(NEAR_MISSES[0], [], [], [], "closed", False, True)
@example(NEAR_MISSES[1], [], [], [], "closed", False, True)
@example(NEAR_MISSES[2], [], [], [], "closed", False, True)
@example(EXACT, [], [RAW], [], "closed", False, True)
@example(EXACT, [], [NESTED_COMMENT], [], "closed", False, True)
@example(EXACT, [], [LIFETIME], [], "closed", False, True)
@example(EXACT, [], [BYTE_CHAR], [], "closed", False, True)
@example(EXACT, DECOR, DECOR, DECOR, "closed", False, True)
@example(EXACT, DECOR, DECOR, DECOR, "closed", True, True)
def cfg_test_items(form, before, inside, after, end, read_after, read_inside):
    """c::fixture_read and c::runtime_env link the lib of c built without cfg(test); it includes scanned.rs.

    Without a read, only an item the command cannot close (or a literal without an end) gives them always-run."""
    lines = [*before, form, "mod t {", *inside, *([READ] if read_inside else []),
             *(["}"] if end != "missing-brace" else []), *after,
             *([READ.replace("fn r(", "fn after(")] if read_after else []), *(["/* "] if end == "open-comment" else [])]
    unclosed = end == "open-comment" or (form == EXACT and end == "missing-brace")
    always = unclosed or read_after or (form != EXACT and read_inside)
    root, _ = baseline("cfg-test-items", {})
    path = os.path.join(root, SCANNED)
    with open(path, "w") as fh:
        fh.write("\n".join(lines) + "\n")
    try:
        result = printed(root)
    finally:
        with open(path, "w") as fh:
            fh.write(NEUTRAL)
    expect(result, ALWAYS | (C_KEYED if always else set()), A_SIDE | (set() if always else C_KEYED))
    for t in C_KEYED if always else ():
        assert SCANNED in result[t], f"{t} printed {result[t]!r}, expected a reason naming {SCANNED}"
    # c compiles scanned.rs into its own test binary: a read in it, or a literal without an end, is a reason of c.
    reason = read_inside or read_after or end == "open-comment"
    CFG_BRANCHES[reason] += 1
    if reason:
        assert SCANNED in result["c"], f"c printed {result['c']!r}, expected a reason naming {SCANNED}"
    else:
        assert SCANNED not in result["c"], f"c printed {result['c']!r}, expected no reason naming {SCANNED}"


CFG_BRANCHES = {True: 0, False: 0}


def test_cfg_test_items():
    CFG_BRANCHES.update({True: 0, False: 0})
    cfg_test_items()
    assert all(CFG_BRANCHES.values()), f"a branch of the c oracle was never drawn: branches {CFG_BRANCHES}"


COMPILE_TIME_SOURCES = {"crates/a/build.rs": A_SIDE, "crates/d/src/lib.rs": B_SIDE}


@settings(max_examples=CASES, deadline=None, database=None)
@given(st.sampled_from(sorted(COMPILE_TIME_SOURCES)), TEXT)
def test_compile_time_source(path, name):
    """A build script and a proc macro run inside the build: their reads are no run-time reads of a test."""
    def edit(root):
        p = os.path.join(root, path)
        shutil.copy2(p, p + ".orig")
        with open(p, "a") as fh:
            fh.write(f'\n#[allow(dead_code)]\nfn tik_{name}() {{ let _ = std::fs::read_to_string("../../data/unrelated.txt"); }}\n')

    def revert(root):
        p = os.path.join(root, path)
        os.replace(p + ".orig", p)
    check("compile-time-source", COMPILE_TIME_SOURCES[path], edit, revert)
    assert_named_always("compile-time-source", "a::path_attr", "crates/a/tests/path_attr.rs:1: path")


# What the command may open under the target dir: rustc's output dirs, a build script's stdout, uplifted executables.
TARGET_READS = re.compile(r"/debug/(build/[^/]+/[^/]+/out/[^/]+|build/[^/]+/[^/]+/run/stdout|b-tool|examples/b-example)$")


def cargo_lookalikes(root):
    """Files cargo writes into the target dir that resemble an input of the key: its uplift dep file and fingerprints."""
    target = os.path.join(root, "target", "debug")
    found = glob.glob(os.path.join(target, "examples", "*.d")) + glob.glob(os.path.join(target, "build", "*", "*", "fingerprint", "*"))
    found += glob.glob(os.path.join(target, "build", "*", "*", "run", "*"))
    return sorted(f for f in found if not f.endswith("/run/stdout"))


@settings(max_examples=CASES, deadline=None, database=None)
@given(st.data(), TEXT)
@example(None, "uplift")
def test_cargo_lookalikes(data, text):
    root, before = baseline("cargo-lookalikes", {})
    candidates = cargo_lookalikes(root)
    assert any(f.endswith("/examples/b-example.d") for f in candidates), f"no uplift dep file among {candidates}"
    assert any("/fingerprint/" in f for f in candidates), f"no fingerprint file among {candidates}"
    path = (next(f for f in candidates if f.endswith(".d")) if data is None
            else data.draw(st.sampled_from(candidates), label="look-alike"))
    shutil.copy2(path, path + ".orig")
    with open(path, "a") as fh:
        fh.write(f"\n{root}/crates/b/src/lib.rs: {root}/data/unrelated.txt\n# env-dep:TIK_LOOKALIKE={text}\n")
    log = os.path.join(SCRATCH, "opened.log")
    try:
        after = expect(printed(root, opened=log), ALWAYS, KEYED)
    finally:
        os.replace(path + ".orig", path)
    target = os.path.realpath(os.path.join(root, "target")) + os.sep
    with open(log) as fh:
        opened = {os.path.realpath(line.rstrip("\n")) for line in fh}
    assert any(p.startswith(target) and p.endswith(".d") for p in opened), f"{log} holds no dep-info read"
    outside = sorted(p for p in opened if p.startswith(target) and not TARGET_READS.search(p))
    assert not outside, f"the command opened target files outside its class: {outside}"
    assert changed(before, after) == set(), f"{path}: keys changed for {sorted(changed(before, after))}"


OLD_LAYOUT = {"deps/b-0123456789abcdef.d": "deps/libb-0123456789abcdef.rlib: crates/b/src/lib.rs\n",
              "build/b-0123456789abcdef/output": "cargo:rerun-if-changed=build.rs\n",
              "build/a-0123456789abcdef/build-script-build": ""}
NEAR_MISS_DIRS = ["dep", "deps-old", "old-deps", "build-0123456789abcdef"]
# A cargo that reports the old layout's build script of a as the first artifact of the test build.
FAKE_CARGO = """#!{python}
import json, os, sys
if sys.argv[1:2] == ["test"]:
    script = os.path.join({target!r}, "debug", "build", "a-0123456789abcdef", "build-script-build")
    print(json.dumps({{"reason": "compiler-artifact", "package_id": "a", "filenames": [script],
                      "target": {{"name": "build-script-build", "kind": ["custom-build"]}}, "profile": {{"test": False}}}}))
    sys.exit(0)
os.execv({cargo!r}, [{cargo!r}, *sys.argv[1:]])
"""


def fake_cargo(root):
    bin_dir = os.path.join(root, "fake-cargo")
    os.makedirs(bin_dir)
    path = os.path.join(bin_dir, "cargo")
    with open(path, "w") as fh:
        fh.write(FAKE_CARGO.format(python=sys.executable, target=os.path.join(root, "target"), cargo=shutil.which("cargo")))
    os.chmod(path, 0o755)
    return bin_dir


@settings(max_examples=CASES, deadline=None, database=None, report_multiple_bugs=False)
@given(st.sampled_from(["old", "old-build-script-first", *NEAR_MISS_DIRS]))
@example("old")
@example("old-build-script-first")
def test_layout(case):
    """Cargo's old build-dir layout in the target dir stops the command; another extra dir changes no key.

    old adds the old layout's deps/*.d and build/<pkg>-<hash>/ to a built tree; old-build-script-first also has
    cargo report the old-layout build script first; a near-miss name adds that empty dir."""
    near_miss = case if case in NEAR_MISS_DIRS else None
    root, before = baseline("layout", {})
    debug = os.path.join(root, "target", "debug")
    added = [os.path.join(debug, near_miss)] if near_miss else [os.path.join(debug, p) for p in OLD_LAYOUT]
    for path in added:
        if near_miss:
            os.makedirs(path)
        else:
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "w") as fh:
                fh.write(OLD_LAYOUT[os.path.relpath(path, debug)])
    try:
        if near_miss:
            after = keys(root)
            assert changed(before, after) == set(), f"dir {near_miss}: keys changed for {sorted(changed(before, after))}"
            return
        env = dict(os.environ)
        if case == "old-build-script-first":
            env["PATH"] = fake_cargo(root) + os.pathsep + env["PATH"]
        out = subprocess.run([sys.executable, os.environ.get("KEY_CMD", COMMAND)], cwd=root, env=env,
                             capture_output=True, text=True, check=False)
        assert out.returncode != 0 and out.stdout == "", f"{case}: old layout printed {out.stdout[:600]!r} (exit {out.returncode})"
        assert "old cargo build-dir layout" in out.stderr, f"{case}: old layout error does not name the layout: {out.stderr[-600:]}"
    finally:
        for path in added:
            shutil.rmtree(path if near_miss else os.path.dirname(path))
        shutil.rmtree(os.path.join(root, "fake-cargo"), ignore_errors=True)


# Run-time reads of a file or an env var that a test target of c makes; each one must print always-run.
RUNTIME_READ_FORMS = {
    "const-path": 'const P: &str = "../../data/unrelated.txt";\nfn read() -> String {{ std::fs::read_to_string(P).unwrap_or_default() }}\n',
    "pathbuf": 'fn read() -> String {{ std::fs::read_to_string(std::path::PathBuf::from("../../data/unrelated.txt")).unwrap_or_default() }}\n',
    "env-binding": 'fn read() -> String {{ let n = String::from("{name}"); std::env::var(n.as_str()).unwrap_or_default() }}\n',
    "env-wrapped": 'fn read() -> String {{\n    std::env::var(\n        "{name}",\n    ).unwrap_or_default()\n}}\n',
    "env-imported": 'use std::env::var;\nfn read() -> String {{ var("{name}").unwrap_or_default() }}\n',
    "env-brace-import": 'use std::env::{{var}};\nfn read() -> String {{ var("{name}").unwrap_or_default() }}\n',
    "env-alias": 'use std::env as e;\nfn read() -> String {{ e::var("{name}").unwrap_or_default() }}\n',
    "env-var-os-binding": 'fn read() -> String {{ let n = "{name}"; format!("{{:?}}", std::env::var_os(n)) }}\n',
    "env-manifest-dir": 'fn read() -> String {{ std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default() }}\n',
    "env-manifest-dir-const": ('const D: &str = "CARGO_MANIFEST_DIR";\n'
                               'fn read() -> String {{ std::env::var(D).unwrap_or_default() }}\n'),
    "env-vars": 'fn read() -> String {{ std::env::vars().map(|(k, _)| k).collect() }}\n',
    "fs-multiline": 'fn read() -> String {{\n    std::fs::read_to_string(\n        "../../data/unrelated.txt",\n    )\n    .unwrap_or_default()\n}}\n',
    "fs-imported": 'use std::fs::read_to_string;\nfn read() -> String {{ read_to_string("../../data/unrelated.txt").unwrap_or_default() }}\n',
    "file-open": 'fn read() -> String {{ format!("{{:?}}", std::fs::File::open("../../data/unrelated.txt").is_ok()) }}\n',
    "options-read": 'fn read() -> String {{\n    let f = std::fs::OpenOptions::new()\n        .read(true)\n        .open("../../data/unrelated.txt");\n    format!("{{:?}}", f.is_ok())\n}}\n',
    "path-exists": 'fn read() -> String {{ std::path::Path::new("../../data/unrelated.txt").exists().to_string() }}\n',
    "read-dir": 'fn read() -> String {{ format!("{{:?}}", std::fs::read_dir("../../data").is_ok()) }}\n',
    "process": 'fn read() -> String {{ format!("{{:?}}", std::process::Command::new("true").status().is_ok()) }}\n',
    "file-alias": 'use std::fs::File as F;\nfn read() -> String {{ format!("{{:?}}", F::open("../../data/unrelated.txt").is_ok()) }}\n',
    "file-qualified": 'fn read() -> String {{ format!("{{:?}}", <std::fs::File>::open("../../data/unrelated.txt").is_ok()) }}\n',
    "path-ufcs-exists": 'fn read() -> String {{ std::path::Path::exists(std::path::Path::new("../../data/unrelated.txt")).to_string() }}\n',
    "path-ufcs-read-dir": 'fn read() -> String {{ format!("{{:?}}", std::path::Path::read_dir(std::path::Path::new("../../data")).is_ok()) }}\n',
    "process-alias": 'use std::process::Command as Cmd;\nfn read() -> String {{ format!("{{:?}}", Cmd::new("true").status().is_ok()) }}\n',
    "process-qualified": 'fn read() -> String {{ format!("{{:?}}", <std::process::Command>::new("true").status().is_ok()) }}\n',
    "env-fn-alias": 'use std::env::var as v;\nfn read() -> String {{ v("{name}").unwrap_or_default() }}\n',
    "std-alias": 'use std as s;\nfn read() -> String {{ s::fs::read_to_string("../../data/unrelated.txt").unwrap_or_default() }}\n',
    "module-brace-alias": 'use std::{{fs as f}};\nfn read() -> String {{ f::read_to_string("../../data/unrelated.txt").unwrap_or_default() }}\n',
    "include-manifest-dir": ('const S: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/unrelated.txt"));\n'
                             'fn read() -> String {{ S.to_string() }}\n'),
    "env-macro": 'const M: &str = env!("CARGO_PKG_NAME");\nfn read() -> String {{ M.to_string() }}\n',
    "env-macro-spaced": 'fn read() -> String {{ env !("CARGO_PKG_NAME").to_string() }}\n',
    "path-attr": '#[path = "../../../shared/common.rs"]\nmod m;\nfn read() -> String {{ m::shared().to_string() }}\n',
    "macro-module-ident": ('macro_rules! m {{ ($x:ident) => {{ std::$x::read_to_string("../../data/unrelated.txt").unwrap_or_default() }} }}\n'
                           'fn read() -> String {{ m!(fs) }}\n'),
}


def write_drawn(root, source):
    """Adds the test target c::drawn, whose test calls the fn read() of source."""
    with open(os.path.join(root, "crates", "c", "tests", "drawn.rs"), "w") as fh:
        fh.write(source)
        fh.write("#[test]\nfn reads() { let _ = read(); }\n")


@settings(max_examples=CASES, deadline=None, database=None)
@given(st.sampled_from(sorted(RUNTIME_READ_FORMS)), TEXT)
@example("const-path", "probe")
@example("file-alias", "probe")
@example("file-qualified", "probe")
@example("path-ufcs-exists", "probe")
@example("path-ufcs-read-dir", "probe")
@example("process-alias", "probe")
@example("process-qualified", "probe")
@example("env-var-os-binding", "probe")
@example("options-read", "probe")
@example("module-brace-alias", "probe")
@example("macro-module-ident", "probe")
@example("include-manifest-dir", "probe")
@example("env-macro-spaced", "probe")
@example("path-attr", "probe")
@example("env-manifest-dir", "probe")
@example("env-manifest-dir-const", "probe")
def test_runtime_read_forms(form, name):
    root = copy_tree("runtime-read-forms", "ws")
    write_drawn(root, RUNTIME_READ_FORMS[form].format(name="TIK_DRAWN_" + name.upper()))
    result = printed(root, targets=TARGETS | {"c::drawn"})
    assert result["c::drawn"].startswith("always-run "), f"{form}: c::drawn printed {result['c::drawn']!r}, expected always-run"


# Near misses of RUNTIME_READ_FORMS that keep a key: form -> (source, the input the key must track: a file, the env
# var {name}, or None for a form that reads nothing).
RUNTIME_KEYED_FORMS = {
    "env-multiline": ('fn read() -> String {{\n    std::env::var(\n        "{name}"\n    )\n    .unwrap_or_default()\n}}\n',
                      "env"),
    "env-const": ('const N: &str = "{name}";\nfn read() -> String {{ std::env::var(N).unwrap_or_default() }}\n', "env"),
    "env-compile-time": ('fn read() -> String {{ option_env!("{name}").unwrap_or_default().to_string() }}\n', "env"),
    "mention": (('// std::fs::read_to_string(p); std::env::var(n)\n'
                'const T: &str = "std::process::Command::new(x) fs::read(p) std::env::var(n)";\n'
                'fn read() -> String {{ T.to_string() }}\n'), None),
    "fs-write": ('fn read() -> String {{ format!("{{:?}}", std::fs::remove_file("../../target/tik-none").is_ok()) }}\n',
                 None),
    "local-type": (('struct Cmd;\nimpl Cmd {{\n    fn new() -> Self {{ Cmd }}\n}}\n'
                    'fn read() -> String {{ let _ = Cmd::new(); String::new() }}\n'), None),
    "options-write": (('fn read() -> String {{\n    let f = std::fs::OpenOptions::new()\n        .append(true)\n'
                      '        .open("../../target/tik-none");\n    format!("{{:?}}", f.is_ok())\n}}\n'), None),
}


@settings(max_examples=CASES, deadline=None, database=None)
@given(st.sampled_from(sorted(RUNTIME_KEYED_FORMS)), TEXT, TEXT)
@example("env-multiline", "probe", "on")
@example("mention", "probe", "on")
def test_runtime_keyed_forms(form, name, value):
    """A near miss of a run-time read keeps c::drawn keyed; its key changes exactly when the input it reads does."""
    template, read = RUNTIME_KEYED_FORMS[form]
    env_name = "TIK_DRAWN_" + name.upper()
    root = copy_tree("runtime-keyed-forms", "ws")
    write_drawn(root, template.format(name=env_name))
    drawn_keyed = KEYED | {"c::drawn"}
    before = expect(printed(root, targets=TARGETS | {"c::drawn"}, **{env_name: None}), ALWAYS, drawn_keyed)
    if read in ("env", None):
        after = printed(root, targets=TARGETS | {"c::drawn"}, **{env_name: value})
    else:
        file_edit(read, value)[0](root)
        after = printed(root, targets=TARGETS | {"c::drawn"}, **{env_name: None})
    expect(after, ALWAYS, drawn_keyed)
    moved = {t for t in drawn_keyed if before[t] != after[t]}
    expected = {"c::drawn"} if read else set()
    assert moved == expected, f"{form}: keys changed for {sorted(moved)}, expected {sorted(expected)}"


@settings(max_examples=CASES, deadline=None, database=None)
@given(st.sampled_from(sorted(RUNTIME_READ_FORMS)), TEXT)
@example("const-path", "probe")
@example("path-attr", "probe")
@example("env-macro", "probe")
@example("include-manifest-dir", "probe")
def test_helper_crate_read(form, name):
    """A run-time read form in b, a dev-dependency of c, makes the test targets of b and of c print always-run."""
    root = copy_tree("helper-crate-read", "ws")
    with open(os.path.join(root, "crates", "c", "Cargo.toml"), "a") as fh:
        fh.write('\n[dev-dependencies]\nb = { path = "../b" }\n')
    with open(os.path.join(root, "crates", "b", "src", "lib.rs"), "a") as fh:
        fh.write("\n" + RUNTIME_READ_FORMS[form].format(name="TIK_DRAWN_" + name.upper()))
    expect(printed(root), ALWAYS | B_SIDE | C_KEYED, A_SIDE - B_SIDE)


# Test sources of b that spawn a workspace target -> whether b::spawn is always-run: the spawned target reads at run
# time, or the source has a mention outside the allow-list.
SPAWN_FORMS = {
    "bin-env": ('fn spawned() -> &\'static str { env!("CARGO_BIN_EXE_b-tool") }\n', True),
    "example-path": ('fn spawned() -> &\'static str { "../../target/debug/examples/b-example" }\n', True),
    "cargo-run": ('fn spawned() -> [&\'static str; 3] { ["run", "--example", "b-example"] }\n', True),
    "example-path-unresolved": ('fn spawned() -> String { format!("../../target/debug/examples/{}", "b-example") }\n',
                                True),
    "bin-command": ('fn spawned() -> bool { std::process::Command::new(env!("CARGO_BIN_EXE_b-tool")).status().is_ok() }\n',
                    False),
    "bin-const": (('const BIN: &str = env!("CARGO_BIN_EXE_b-tool");\n'
                  'fn spawned() -> bool { std::process::Command::new(BIN).status().is_ok() }\n'), True),
    "example-command": (('fn spawned() -> bool {\n    std::process::Command::new(\n'
                        '        "../../target/debug/examples/b-example",\n    )\n    .status()\n    .is_ok()\n}\n'), True),
    "external": ('fn spawned() -> bool { std::process::Command::new("git").arg("--version").status().is_ok() }\n', True),
    "shell": (('use std::process::Command;\nfn spawned() -> bool {\n'
              '    Command::new("sh").args(["-c", "cat ../../data/unrelated.txt"]).status().is_ok()\n}\n'), True),
    "external-const": (('const GIT: &str = "git";\n'
                       'fn spawned() -> bool { std::process::Command::new(GIT).status().is_ok() }\n'), True),
    "external-const-beside-bin-const": (('const BIN: &str = env!("CARGO_BIN_EXE_b-tool");\nconst GIT: &str = "git";\n'
                                        'fn spawned() -> bool { std::process::Command::new(BIN).status().is_ok()'
                                        ' && std::process::Command::new(GIT).status().is_ok() }\n'), True),
    "external-const-commented-bin": (('// const GIT: &str = env!("CARGO_BIN_EXE_b-tool");\nconst GIT: &str = "git";\n'
                                     'fn spawned() -> bool { std::process::Command::new(GIT).status().is_ok() }\n'), True),
    "external-env-macro": ('fn spawned() -> bool { std::process::Command::new(env!("CARGO_PKG_NAME")).status().is_ok() }\n',
                           True),
    "external-mention": (('// std::process::Command::new("git").arg("-c")\n'
                         'fn spawned() -> &\'static str { "spawning git with Command::new(\\"git\\")" }\n'), False),
}


@settings(max_examples=CASES, deadline=None, database=None)
@given(st.booleans(), st.sampled_from([None, *sorted(SPAWN_FORMS)]))
@example(False, None)
@example(False, "example-path")
@example(True, "bin-env")
@example(False, "bin-const")
@example(False, "external")
@example(False, "external-const")
@example(False, "external-env-macro")
@example(False, "external-const-beside-bin-const")
@example(False, "external-const-commented-bin")
@example(False, "example-path-unresolved")
def test_example_scope(example_test, spawn):
    """The example's const-path read makes always-run only the binaries that run it, and a spawn of a program outside
    the workspace makes its test always-run; the b side stays keyed."""
    root = copy_tree("example-scope", "ws")
    targets, always = set(TARGETS), set(ALWAYS)
    if example_test:
        with open(os.path.join(root, "crates", "b", "Cargo.toml"), "a") as fh:
            fh.write('\n[[example]]\nname = "b-example"\ntest = true\n')
        targets.add("b::example/b-example")
        always.add("b::example/b-example")
    if spawn:
        source, reads = SPAWN_FORMS[spawn]
        with open(os.path.join(root, "crates", "b", "tests", "spawn.rs"), "w") as fh:
            fh.write(source + "#[test]\nfn spawns() { let _ = spawned(); }\n")
        targets.add("b::spawn")
        if reads:
            always.add("b::spawn")
    expect(printed(root, targets=targets), always, targets - always)


@settings(max_examples=CASES, deadline=None, database=None)
@given(st.sampled_from(sorted(RUNTIME_READ_FORMS)), TEXT)
@example("const-path", "probe")
def test_spawned_lib_read(form, name):
    """A test that spawns a workspace example of another package is always-run when a lib the example links reads at
    run time, also when the example itself reads nothing."""
    root = copy_tree("spawned-lib-read", "ws")
    with open(os.path.join(root, "crates", "b", "examples", "quiet.rs"), "w") as fh:
        fh.write("fn main() { let _ = b::b(); }\n")
    with open(os.path.join(root, "crates", "b", "src", "lib.rs"), "a") as fh:
        fh.write("\n" + RUNTIME_READ_FORMS[form].format(name="TIK_DRAWN_" + name.upper()))
    with open(os.path.join(root, "crates", "c", "tests", "spawn.rs"), "w") as fh:
        fh.write('#[test]\nfn spawns() { let _ = std::process::Command::new("../../target/debug/examples/quiet").status(); }\n')
    result = printed(root, targets=TARGETS | {"c::spawn"})
    assert result["c::spawn"].startswith("always-run "), f"{form}: c::spawn printed {result['c::spawn']!r}, expected always-run"


@settings(max_examples=CASES, deadline=None, database=None)
@given(st.sampled_from(sorted(FILE_READERS["include-relative"])), TEXT)
def test_dev_dependency(path, text):
    """A dev-dependency of the package is in the key of its test targets."""
    root = copy_tree("dev-dependency", "ws")
    with open(os.path.join(root, "crates", "c", "Cargo.toml"), "a") as fh:
        fh.write('\n[dev-dependencies]\nb = { path = "../b" }\n')
    before = keys(root)
    edit, revert = file_edit(path, text)
    edit(root)
    after = keys(root)
    revert(root)
    readers = FILE_READERS["include-relative"][path] | C_KEYED
    assert changed(before, after) == readers, f"{path}: keys changed for {sorted(changed(before, after))}, readers are {sorted(readers)}"


# A third-party crate drawn as a dependency of a fixture crate -> (version requirement, on PURE_CRATES).
THIRD_PARTY = {"walkdir": ("2", False), "itoa": ("1", True)}
# (fixture crate, dependency table) -> the targets whose package closure then holds the drawn crate.
THIRD_PARTY_REACH = {("a", "dependencies"): A_SIDE, ("a", "dev-dependencies"): A_SIDE - B_SIDE,
                     ("b", "dependencies"): B_SIDE, ("b", "dev-dependencies"): B_SIDE,
                     ("c", "dependencies"): C_KEYED, ("c", "dev-dependencies"): C_KEYED}


@settings(max_examples=CASES, deadline=None, database=None)
@given(st.sampled_from(sorted(THIRD_PARTY_REACH)), st.sampled_from(sorted(THIRD_PARTY)))
@example(("c", "dev-dependencies"), "walkdir")
@example(("a", "dependencies"), "itoa")
def test_third_party_crate(table, crate):
    """A third-party crate in the package closure makes the targets that link it print always-run, naming the crate,
    unless it is on PURE_CRATES; every other target keeps its key."""
    root = copy_tree("third-party-crate", "ws")
    package, kind = table
    version, pure = THIRD_PARTY[crate]
    with open(os.path.join(root, "crates", package, "Cargo.toml"), "a") as fh:
        fh.write(f'\n[{kind}.{crate}]\nversion = "{version}"\n')
    reach = set() if pure else THIRD_PARTY_REACH[table]
    result = expect(printed(root, CARGO_NET_OFFLINE="true"), ALWAYS | reach, KEYED - reach)
    for t in reach:
        assert f"third-party crate {crate} " in result[t], f"{t} printed {result[t]!r}, expected {crate} named"


@settings(max_examples=CASES, deadline=None, database=None)
@given(st.sampled_from(["dependencies", "dev-dependencies"]), st.sampled_from(sorted(THIRD_PARTY)))
@example("dev-dependencies", "walkdir")
def test_spawned_third_party_crate(kind, crate):
    """A test that spawns a workspace example of another package is always-run, naming the crate, when the example
    links a third-party crate that is not on PURE_CRATES; a listed crate keeps its key."""
    root = copy_tree("spawned-third-party-crate", "ws")
    version, pure = THIRD_PARTY[crate]
    with open(os.path.join(root, "crates", "b", "Cargo.toml"), "a") as fh:
        fh.write(f'\n[{kind}.{crate}]\nversion = "{version}"\n')
    with open(os.path.join(root, "crates", "b", "examples", "quiet.rs"), "w") as fh:
        fh.write("fn main() { let _ = b::b(); }\n")
    with open(os.path.join(root, "crates", "c", "tests", "spawn.rs"), "w") as fh:
        fh.write('#[test]\nfn spawns() { let _ = std::process::Command::new("../../target/debug/examples/quiet").status(); }\n')
    result = printed(root, CARGO_NET_OFFLINE="true", targets=TARGETS | {"c::spawn"})
    if pure:
        assert not result["c::spawn"].startswith("always-run"), f"{crate}: c::spawn printed {result['c::spawn']!r}, expected a key"
    else:
        assert f"third-party crate {crate} " in result["c::spawn"], \
            f"{kind} {crate}: c::spawn printed {result['c::spawn']!r}, expected always-run naming {crate}"


TESTS = {name: fn for name, fn in globals().items() if name.startswith("test_") and callable(fn)}


def run_tests(names):
    failed = []
    for name in names:
        try:
            TESTS[name]()
            print(f"PASS {name}", flush=True)
        except AssertionError as e:
            print(f"FAIL {name}: AssertionError: {str(e).splitlines()[0]}", flush=True)
            failed.append((name, "assertion"))
        # A crash is reported as ERROR, never counted as a caught fault.
        except Exception as e:  # noqa: BLE001
            print(f"ERROR {name}: {type(e).__name__}: {str(e)[-600:]}", flush=True)
            failed.append((name, "error"))
    return failed


def plant(fault):
    test, *texts = FAULTS[fault]
    with open(COMMAND) as fh:
        source = fh.read()
    for old, new in zip(texts[::2], texts[1::2]):
        assert source.count(old) == 1, f"{fault}: the planted text occurs {source.count(old)} times in the command"
        source = source.replace(old, new)
    path = os.path.join(SCRATCH, f"test-input-key-{fault}.py")
    with open(path, "w") as fh:
        fh.write(source)
    return test, path


def main():
    args = sys.argv[1:]
    if args == ["--fault-count"]:
        print(len(FAULTS))
        return
    print(f"scratch {SCRATCH}", flush=True)
    if args[:1] == ["--fault"]:
        test, path = plant(args[1])
        os.environ["KEY_CMD"] = path
        failed = run_tests([test])
        caught = failed == [(test, "assertion")]
        print(f"{'CAUGHT' if caught else 'MISSED'} {args[1]} by {test}", flush=True)
        sys.exit(0 if caught else 1)
    unknown = [a for a in args if a not in TESTS]
    assert not unknown, f"unknown tests {unknown}; tests are {sorted(TESTS)}"
    failed = run_tests(args or sorted(TESTS))
    print(f"{len(failed)} of {len(args or TESTS)} tests failed", flush=True)
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
