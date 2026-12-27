#!/usr/bin/python3
"""Property tests for scripts/check-compile-shape.py.

    scripts/test-check-compile-shape.py [cases]              the check's verdicts; no cargo
    scripts/test-check-compile-shape.py --unit-graph [cases]  also the narrowing rule the check trusts, against
                                                              cargo's unit graph (resolves, builds nothing)

SEED=<n> replays a run. CHECK=<path> runs the properties against another copy of the check.
Properties:
- a call of CANON, spelt any way, plus any narrowing (`--test`, `--no-run`, nextest `--profile`, `-E`, test filters) passes;
- one off-shape build option, or one shape-env value that differs from the other calls, or HOLON_BUILD_TIME set,
  or a clippy call with a lint set other than CLIPPY_LINTS, fails the check;
- a nextest run without `--no-tests=fail`, with it twice, or with another `--no-tests` value fails the check;
- the shim records each call's cwd and the target dir cargo builds it into, by cargo's precedence (--target-dir,
  CARGO_TARGET_DIR, CARGO_BUILD_TARGET_DIR, the nearest .cargo/config build.target-dir, then CARGO_HOME's, the workspace
  root's target), or "unknown" when -C, a --config naming the dir or an unreadable config entry moves it;
- calls into another target dir than the checkout's own (a test's fixture) change no verdict, and each prints its NOT
  JUDGED line; a call into the own dir, an unknown one or none recorded is judged, whatever its argv looks like;
- with --unit-graph: the units of a narrowed call are a subset of the units of `cargo test CANON --no-run`.
A failed property prints `FAILED <property>: <assertion>`.
"""
import functools
import glob
import importlib.machinery
import importlib.util
import json
import os
import pathlib
import random
import shlex
import subprocess
import sys
import tempfile

REPO = os.path.dirname(os.path.dirname(os.path.realpath(__file__)))
CHECK = os.environ.get("CHECK", os.path.join(REPO, "scripts", "check-compile-shape.py"))
ENV = {"RUST_FONTCONFIG_DLOPEN": "on", "HOLON_BUILD_SHA": "0123456789ab", "HOLON_BUILD_TIME": None,
       "RUSTFLAGS": None}
# Written out here, not read from the check, so a check that forgets one is caught.
OFF_SHAPE = [["-p", "holon-org-format"], ["--package=holon-api"], ["-pholon-core"],
             ["--features", "holon-gpui/chrome-trace"], ["-F", "holon-gpui/chrome-trace"],
             ["--no-default-features"], ["--all-features"], ["--release"], ["--exclude", "holon-gpui"],
             ["--config", "profile.dev.opt-level=1"], ["-r"], ["-Fholon-gpui/chrome-trace"]]
NO_TESTS = "--no-tests=fail"
STATIC_TESTS = ["integration", "deep_authored_text_never_aborts"]
# One off-shape call per EXCEPTIONS entry of the check, by its name; a check that drops, adds or renames one fails.
EXCEPTED = [("app and tool launches", ["run", "-p", "holon-gpui", "--features", "chrome-trace"]),
            ("another target triple", ["check", "--target", "wasm32-unknown-unknown", "-p", "holon-web"]),
            ("out-of-workspace manifests", ["build", "--manifest-path", "frontends/holon-worker/Cargo.toml", "--release"]),
            ("release shape", ["check", "--workspace", "--lib", "--bins"]),
            ("capability certificate", ["test", "--workspace", "--features", "holon/test-helpers", "--test", "capability_cert"]),
            ("planted faults off", ["test", "-p", "planted-faults", "--no-default-features"]),
            ("file sync core", ["nextest", "run", "--no-tests=fail", "-p", "holon-file-sync",
                                "--config", "profile.dev.package.petri-net.opt-level=2"])]


def load_check():
    loader = importlib.machinery.SourceFileLoader("check_compile_shape", CHECK)
    spec = importlib.util.spec_from_loader(loader.name, loader)
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    return mod


@functools.lru_cache(None)
def evaluate(name):
    return tuple(shlex.split(subprocess.run(["just", "--justfile", os.path.join(REPO, "justfile"), "--evaluate", name],
                                      capture_output=True, text=True, check=True).stdout))


def canon_args():
    return evaluate("CANON")


def clippy_lints():
    return list(evaluate("CLIPPY_LINTS"))


def other_lints(rng):
    """A lint set other than CLIPPY_LINTS: one pair dropped or added, the pairs reordered, or none."""
    lints = clippy_lints()
    pairs = [lints[i:i + 2] for i in range(0, len(lints), 2)]
    op = rng.choice(["drop", "add", "reorder", "none"])
    if op == "drop":
        pairs.pop(rng.randrange(len(pairs)))
    elif op == "add":
        pairs.insert(rng.randrange(len(pairs) + 1), ["-D", "clippy::pedantic"])
    elif op == "reorder":
        pairs.reverse()
    else:
        pairs = []
    return [a for p in pairs for a in p]


def test_files():
    """Test target names from the tree, without cargo."""
    return sorted({os.path.basename(p)[:-3] for p in glob.glob(os.path.join(REPO, "crates", "*", "tests", "*.rs"))})


def test_names():
    meta = json.loads(subprocess.run(["cargo", "metadata", "--format-version", "1", "--no-deps"], cwd=REPO,
                                     capture_output=True, text=True, check=True).stdout)
    return sorted({t["name"] for p in meta["packages"] for t in p["targets"] if "test" in t["kind"]})


def narrowing(rng, tests):
    """(subcommand words, args): CANON with a random subset of the narrowing vocabulary."""
    nextest = rng.random() < 0.5
    args = list(canon_args())
    words = ["nextest", "run"] if nextest else ["test"]
    # Spellings of the same build options: `--all`, feature order, `--features=`.
    if rng.random() < 0.3:
        args[args.index("--workspace")] = "--all"
    i = args.index("--features")
    feats = args[i + 1].split(",")
    rng.shuffle(feats)
    args[i:i + 2] = ["--features=" + ",".join(feats)] if rng.random() < 0.3 else ["--features", ",".join(feats)]
    picked = rng.sample(tests, rng.choice([0, 1, 1, 2]))
    for t in picked:
        args += ["--test", t]
    if rng.random() < 0.5:
        args.append("--no-run")
    if nextest and rng.random() < 0.5:
        args += ["--profile", rng.choice(["default", "load-tolerant", "timing"])]
    if nextest and rng.random() < 0.5:
        args += ["-E", "test(/%s/)" % rng.choice(["org_suite", "views", "a b"])]
    if nextest:
        args.insert(rng.choice(breaks(args)), NO_TESTS)
    if not nextest and rng.random() < 0.5:
        args += ["--", "--ignored", "--test-threads=1"]
    return words, args


def breaks(args):
    """Indices where a token can go without splitting an option from its value or landing after `--`."""
    end = args.index("--") if "--" in args else len(args)
    takes_value = {"--test", "--profile", "-E", "--features", "-p", "--package"}
    return [i for i in range(end + 1) if i == 0 or args[i - 1] not in takes_value]


def without_one_option(rng):
    """CANON with one of its build options dropped: --workspace, or the feature list."""
    args = list(canon_args())
    i = rng.choice([i for i, a in enumerate(args) if a.startswith("--")])
    return args[:i] + args[i + 1 + (args[i] == "--features"):]


# The distinct shapes of the 137 calls that scripts/test-lane-nextest.py's fixture made inside gate1689's timing step.
FIXTURE_1689 = [["build", "--tests", "--quiet"],
                ["nextest", "run", "--no-fail-fast", "--test-threads", "1", NO_TESTS, "-E", "all()"],
                ["nextest", "run", "--no-fail-fast", "--test-threads", "1", NO_TESTS, "-E", "all()", "--success-output", "immediate"],
                ["nextest", "run", "--no-fail-fast", "--test-threads", "1", NO_TESTS, "-E", "not (test(=t00))"],
                ["nextest", "run", "--no-fail-fast", "--test-threads", "1", NO_TESTS, "-E",
                 "(not (test(=t02))) & ((binary_id(fixture::main) & test(=t00)) | (binary_id(fixture::main) & test(=t04)))"]]
SHIM = os.path.join(REPO, "scripts", "shims", "cargo")

PLANTED_OFF = next(e for e in EXCEPTED if e[0] == "planted faults off")


def planted_near_misses(rng, cases):
    """The planted-faults-off call with one more build option, or under another compiling subcommand."""
    _name, argv = PLANTED_OFF
    for _ in range(cases):
        if rng.random() < 0.5:
            extra = rng.choice(OFF_SHAPE)
            at = rng.randint(1, len(argv))
            yield [*argv[:at], *extra, *argv[at:]]
        else:
            yield [rng.choice(["check", "build", "clippy"]), *argv[1:]]


def call(words, args, **env):
    return {"argv": [*words, *args], "env": {**ENV, **env}}


def into(c, target_dir):
    """`c` with a recorded target dir; MISSING leaves it out, as a record from before the shim wrote one."""
    return c if target_dir is MISSING else {**c, "target_dir": target_dir}


MISSING = object()


def own_dir():
    """The checkout's own target dir: CHECK's checkout, as no variable or cargo config of this env moves it."""
    moved = [v for v in ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR") if os.environ.get(v)]
    home = os.environ.get("CARGO_HOME") or os.path.join(os.path.expanduser("~"), ".cargo")
    moved += [p for p in glob.glob(os.path.join(home, "config*")) + glob.glob(os.path.join(REPO, ".cargo", "config*"))
              if "target-dir" in pathlib.Path(p).read_text()]
    if moved:
        raise SystemExit("test-check-compile-shape: %s move the own target dir; unset them" % moved)
    return os.path.realpath(os.path.join(os.path.dirname(os.path.dirname(os.path.realpath(CHECK))), "target"))


def fixture_call(rng, canon):
    """A call a test makes with its own cargo: a gate1689 fixture shape, or one that fails any check it were judged by."""
    return rng.choice([
        lambda: call(rng.choice(FIXTURE_1689)[:1], rng.choice(FIXTURE_1689)[1:]),
        lambda: call(["test"], [*canon, *rng.choice(OFF_SHAPE)]),
        lambda: call(["test"], canon),
        lambda: call(["nextest", "run"], canon),
        lambda: call(["clippy"], [*canon, "--", "-D", "warnings"]),
        lambda: call(["test"], canon, RUSTFLAGS="-Cdebuginfo=0"),
        lambda: call(["build"], ["--tests"], HOLON_BUILD_TIME="1"),
    ])()


def check_own_dir_near_misses(check, want, own):
    """Fixture calls the check must still judge, as their recorded target dir is the own one, unknown or missing:
    a fixture cwd or a fixture argv alone sets no call aside."""
    base = call(["test"], [*canon_args(), "--no-run"])
    for argv in FIXTURE_1689:
        for target_dir in (own, "unknown", MISSING):
            near = {**into(call(argv[:1], argv[1:]), target_dir), "cwd": "/tmp/fixture"}
            fails = verdict(check, want, [base, near])
            assert any(f.startswith("OFF SHAPE: cargo %s " % shlex.join(argv)) for f in fails), \
                "cargo %s into %s passed: %s" % (shlex.join(argv), "no recorded dir" if target_dir is MISSING else target_dir, fails)


def check_foreign_calls(check, rng, cases, tests, own):
    """A record with fixture calls into other target dirs has the verdict of its own calls alone, and through the
    command line one NOT JUDGED line per fixture call, in record order."""
    want = check.canon()
    canon = canon_args()
    others = [os.path.realpath(os.path.join(tempfile.gettempdir(), "fixture", "target")), own + "-other",
              os.path.join(REPO, "crates", "holon", "target")]
    static = [[("gate", call(["test"], [*canon, "--no-run"]))] + [("fixture", call(a[:1], a[1:])) for a in FIXTURE_1689],
              [("fixture", call(a[:1], a[1:])) for a in FIXTURE_1689]]
    for i in range(len(static) + cases):
        if i < len(static):
            drawn = static[i]
        else:
            drawn = []
            for _ in range(rng.randint(1, 4)):
                words, args = narrowing(rng, tests)
                if rng.random() < 0.3:
                    cut = rng.choice(breaks(args))
                    args = args[:cut] + rng.choice(OFF_SHAPE) + args[cut:]
                drawn.append(("gate", call(words, args)))
            drawn += [("fixture", fixture_call(rng, canon)) for _ in range(rng.randint(0, 4))]
            rng.shuffle(drawn)
        record = [into(c, rng.choice([own, "unknown", MISSING])) if kind == "gate" else into(c, rng.choice(others))
                  for kind, c in drawn]
        gate = [c for (kind, _c), c in zip(drawn, record) if kind == "gate"]
        got, alone = verdict(check, want, record), verdict(check, want, gate) if gate else []
        assert got == alone, "fixture calls changed the verdict:\n%s\nwith them: %s\nwithout: %s" % (
            "\n".join(json.dumps({"argv": c["argv"], "target_dir": c.get("target_dir")}) for c in record), got, alone)
        if i < len(static) or i % 5 == 0:
            check_listing(record, gate, own)


def run_check(calls):
    with tempfile.TemporaryDirectory() as tmp:
        path = os.path.join(tmp, "calls.jsonl")
        with open(path, "w") as f:
            f.writelines(json.dumps(c) + "\n" for c in calls)
        r = subprocess.run([sys.executable, CHECK, path], capture_output=True, text=True)
    return r.returncode, r.stdout.splitlines()[:-1], r.stderr


def check_listing(record, gate, own):
    rc, lines, err = run_check(record)
    listed = [l for l in lines if l.startswith("NOT JUDGED: ")]
    want = ["NOT JUDGED: cargo %s builds into %s, not %s" % (shlex.join(c["argv"]), c["target_dir"], own)
            for c in record if c not in gate]
    assert listed == want, "listed %s\nwant %s\n%s" % (listed, want, err)
    grc, glines, gerr = run_check(gate) if gate else (0, [], "")
    assert (rc, [l for l in lines if l not in listed]) == (grc, glines), \
        "the command line judges the record as exit %d %s, its own calls as exit %d %s\n%s%s" % (rc, lines, grc, glines, err, gerr)


def draw_target_dir(rng, root):
    """(argv, cwd, env, the dir cargo builds into or "unknown") over a fresh tree under `root`."""
    top, pkg, out, home = (os.path.join(root, d) for d in ("top", "top/pkg", "elsewhere", "cargo-home"))
    src = os.path.join(pkg, "src")
    for d in (src, out, home):
        os.makedirs(d)
    top_kind = rng.choice(["workspace", "package", "none"])
    if top_kind != "none":
        with open(os.path.join(top, "Cargo.toml"), "w") as f:
            f.write('[workspace]\nmembers = ["pkg"]\n' if top_kind == "workspace" else '[package]\nname = "top"\n')
    with open(os.path.join(pkg, "Cargo.toml"), "w") as f:
        f.write('[package]\nname = "pkg"\n')
    cwd = rng.choice([top, pkg, src, out])
    manifest_dir = {top: top if top_kind != "none" else None, pkg: pkg, src: pkg, out: None}[cwd]
    pre, post, env = [], [], {"CARGO_HOME": home}
    if cwd == out or rng.random() < 0.3:
        manifest_dir = rng.choice([pkg] + ([top] if top_kind != "none" else []))
        path = os.path.join(manifest_dir, "Cargo.toml")
        path = path if rng.random() < 0.5 else os.path.relpath(path, cwd)
        post += rng.choice([["--manifest-path", path], ["--manifest-path=" + path]])
    if manifest_dir is None:
        want = "unknown"
    else:
        want = os.path.join(top if top_kind == "workspace" else manifest_dir, "target")

    def value(base):
        v = rng.choice(["t-%d" % rng.randrange(9), "../up-%d" % rng.randrange(9), "s/t",
                        os.path.join(root, "abs-%d" % rng.randrange(9))])
        return v, os.path.join(base, v)

    # cargo reads the nearest .cargo/config of cwd's ancestors first and CARGO_HOME's last; a relative value
    # resolves against the dir that holds the .cargo dir.
    nearest_first = [d for d in (src, pkg, top, out, root) if (cwd + "/").startswith(d + "/")] + [None]
    by_rank = {}
    for d in rng.sample(nearest_first, rng.randint(0, min(3, len(nearest_first)))):
        owner = os.path.dirname(home) if d is None else d
        v, at = value(owner)
        form = rng.choice(['[build]\ntarget-dir = "%s"\n', "build.target-dir = '%s'\n",
                           '[net]\nretry = 2\n[build]\ntarget-dir="%s" # here\n', '[build]\ntarget-dir = """%s"""\n'])
        path = os.path.join(home if d is None else os.path.join(d, ".cargo"), rng.choice(["config.toml", "config"]))
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            f.write(form % v)
        by_rank[nearest_first.index(d)] = "unknown" if '"""' in form else at
    if by_rank:
        want = by_rank[min(by_rank)]
    for var in ("CARGO_BUILD_TARGET_DIR", "CARGO_TARGET_DIR"):
        if rng.random() < 0.4:
            v, want = value(cwd)
            env[var] = v
    if rng.random() < 0.1:
        pre += ["--config", rng.choice(['build.target-dir="x"', "other.toml"])]
        want = "unknown"
    if rng.random() < 0.3:
        v, want = value(cwd)
        pre += rng.choice([["--target-dir", v], ["--target-dir=" + v]])
    if rng.random() < 0.1:
        pre = ["-C", root, *pre]
        want = "unknown"
    if rng.random() < 0.3:
        post += ["--", "--target-dir", "after-dashes"]
    words = rng.choice([["build"], ["test", "--no-run"], ["nextest", "run", NO_TESTS], ["check"]])
    return [*words[:1], *pre, *words[1:], *post], cwd, env, want if want == "unknown" else os.path.realpath(want)


def shim_record(argv, cwd, env):
    with tempfile.TemporaryDirectory() as tmp:
        path = os.path.join(tmp, "calls.jsonl")
        r = subprocess.run([sys.executable, SHIM, *argv], cwd=cwd, capture_output=True, text=True,
                           env={"PATH": os.environ["PATH"], "HOME": tmp, "HOLON_CARGO_PLAN": "1",
                                "HOLON_CARGO_RECORD": path, **env})
        assert r.returncode == 0, "the shim refused cargo %s: %s" % (shlex.join(argv), r.stderr)
        with open(path) as f:
            return json.loads(f.readline())


def check_target_dirs(rng, cases):
    """The shim records the dir cargo builds each drawn call into, and the gate's plain call into the checkout's own.
    Every 8th draw runs the shim as a process; the others ask its `target_dir` in process."""
    own = shim_record(["test"], REPO, {})
    assert own.get("target_dir") == os.path.realpath(os.path.join(REPO, "target")), \
        "a plain call in the checkout records target_dir %r, not its target" % own.get("target_dir")
    loader = importlib.machinery.SourceFileLoader("cargo_shim", SHIM)
    shim = importlib.util.module_from_spec(importlib.util.spec_from_loader(loader.name, loader))
    loader.exec_module(shim)
    for i in range(cases):
        with tempfile.TemporaryDirectory() as tmp:
            root = os.path.realpath(tmp)
            argv, cwd, env, want = draw_target_dir(rng, root)
            got = shim_record(argv, cwd, env) if i % 8 == 0 else {"cwd": cwd, "target_dir": shim.target_dir(argv, cwd, env)}
            layout = sorted(os.path.relpath(os.path.join(d, f), root) for d, _s, fs in os.walk(root) for f in fs)
            assert (got.get("cwd"), got.get("target_dir")) == (cwd, want), \
                "cargo %s in %s with %s over %s: recorded cwd %r target_dir %r, want %r" % (
                    shlex.join(argv), cwd, env, layout, got.get("cwd"), got.get("target_dir"), want)


def verdict(check, want, calls):
    return check.judge(calls, want, clippy_lints())


def check_properties(check, rng, cases, tests):
    """The verdicts on records of one target dir."""
    want = check.canon()
    canon = canon_args()
    examples = [(["test"], [*canon, "--test", t, "--no-run"]) for t in STATIC_TESTS]
    for i in range(len(examples) + cases):
        words, args = examples[i] if i < len(examples) else narrowing(rng, tests)
        base = call(words, args)
        lint = call(["clippy"], [*canon, "--all-targets", "--", *clippy_lints()])
        fails = verdict(check, want, [base, lint])
        assert not fails, "narrowed call refused: cargo %s\n%s" % (shlex.join(base["argv"]), fails)
        relint = call(["clippy"], [*canon, "--all-targets", "--", *other_lints(rng)])
        assert verdict(check, want, [base, lint, relint]), "second lint set passed: cargo %s" % shlex.join(relint["argv"])

        token = rng.choice(OFF_SHAPE)
        cut = rng.choice(breaks(args))
        off = call(words, args[:cut] + token + args[cut:])
        assert verdict(check, want, [base, off]), "off-shape token %s passed in cargo %s" % (token, shlex.join(off["argv"]))
        short = call(words, without_one_option(rng))
        assert verdict(check, want, [base, short]), "cargo %s passed" % shlex.join(short["argv"])

        if words[0] == "nextest":
            i = args.index(NO_TESTS)
            other = rng.choice([args[:i] + args[i + 1:], args[:i] + [NO_TESTS] + args[i:],
                                args[:i] + [rng.choice(["--no-tests=pass", "--no-tests=warn", "--no-tests=auto"])] + args[i + 1:]])
            fails = verdict(check, want, [base, call(words, other)])
            assert any(f.startswith("NO-TESTS: ") for f in fails), "cargo %s passed: %s" % (shlex.join(words + other), fails)

        name = rng.choice(sorted(ENV))
        other = rng.choice(["off", "", None, "1"] if ENV[name] is not None else ["on", ""])
        if other == ENV[name]:
            other = "x"
        assert verdict(check, want, [base, call(words, args, **{name: other})]), \
            "%s=%r beside %r passed" % (name, other, ENV[name])
    wasm = call(["clippy"], ["--target", "wasm32-unknown-unknown", "-p", "holon-web", "--", "-D", "warnings"])
    assert not verdict(check, want, [call(["test"], canon), wasm]), "excepted clippy refused: cargo %s" % shlex.join(wasm["argv"])
    names = [n for n, _reason, _pred in check.EXCEPTIONS]
    assert [n for n, _argv in EXCEPTED] == names, "EXCEPTED %s, not the EXCEPTIONS of the check %s" % (
        [n for n, _argv in EXCEPTED], names)
    for name, argv in EXCEPTED:
        sub, args = check.subcommand(argv)
        got = check.exception(sub, check.reduce(sub, args), args)
        assert got == name, "cargo %s is excepted as %r, not %r" % (shlex.join(argv), got, name)
        fails = verdict(check, want, [call(["test"], [*canon, "--no-run"]), call(argv[:1], argv[1:])])
        assert not fails, "excepted call refused: cargo %s\n%s" % (shlex.join(argv), fails)
    for argv in planted_near_misses(rng, cases):
        sub, args = check.subcommand(argv)
        got = check.exception(sub, check.reduce(sub, args), args)
        assert got != PLANTED_OFF[0], "near miss cargo %s is excepted as %r" % (shlex.join(argv), got)
    glob = call(["--config", "profile.dev.debug=0", "test"], [*canon, "--no-run"])
    assert verdict(check, want, [call(["test"], [*canon, "--no-run"]), glob]), "global --config passed: cargo %s" % shlex.join(glob["argv"])
    assert verdict(check, want, [call(["test"], canon, HOLON_BUILD_TIME="1")]), "HOLON_BUILD_TIME set passed"
    assert verdict(check, want, []) == ["no cargo calls recorded"]


def check_exclusions():
    """The planted records the check must refuse, through its command line."""
    canon = canon_args()
    planted = {
        "a recipe with its own feature": [call(["test"], [*canon, "--features", "holon-gpui/chrome-trace"])],
        "a call without RUST_FONTCONFIG_DLOPEN": [call(["test"], canon),
                                                  call(["nextest", "run"], [*canon, NO_TESTS], RUST_FONTCONFIG_DLOPEN=None)],
        "a second lint set": [call(["clippy"], [*canon, "--all-targets", "--", *clippy_lints()]),
                              call(["clippy"], [*canon, "--all-targets", "--", "-D", "warnings"])],
        "a nextest run without --no-tests=fail": [call(["nextest", "run"], [*canon, "--profile", "timing"])],
        "an empty record": [],
        "a missing record": None,
    }
    with tempfile.TemporaryDirectory() as tmp:
        for what, calls in planted.items():
            path = os.path.join(tmp, "calls.jsonl")
            if os.path.exists(path):
                os.remove(path)
            if calls is not None:
                with open(path, "w") as f:
                    f.writelines(json.dumps(c) + "\n" for c in calls)
            r = subprocess.run([sys.executable, CHECK, path], capture_output=True, text=True)
            print("%s: exit %d, %s" % (what, r.returncode, r.stdout.strip().splitlines()[0]))
            assert r.returncode == 1, "%s passed the check:\n%s%s" % (what, r.stdout, r.stderr)


INTERNED = {}
NAMES = {}


def unit_ids(words, args):
    """The identities of the units `cargo <words> <args>` would build; nextest builds what `cargo test` does.
    An identity is an int shared by all calls: a nested tuple would rehash its whole dependency tree per lookup."""
    build = []
    skip = {"--profile": 1, "-E": 1, "--no-run": 0, NO_TESTS: 0}
    i = 0
    while i < len(args) and args[i] != "--":
        if args[i] in skip:
            i += 1 + skip[args[i]]
            continue
        build.append(args[i])
        i += 1
    out = subprocess.run(["cargo", "test", *build, "--no-run", "--unit-graph", "-Z", "unstable-options"], cwd=REPO,
                         capture_output=True, text=True)
    assert out.returncode == 0, "unit graph of cargo test %s failed:\n%s" % (shlex.join(build), out.stderr[-2000:])
    units = json.loads(out.stdout)["units"]
    memo = {}

    def ident(i):
        if i not in memo:
            u = dict(units[i])
            deps = u.pop("dependencies")
            # The whole unit: cargo varies a unit's profile (debuginfo of a build dependency) with the graph around it.
            key = (json.dumps(u, sort_keys=True), tuple(sorted(ident(d["index"]) for d in deps)))
            memo[i] = INTERNED.setdefault(key, len(INTERNED))
            NAMES[memo[i]] = "%s %s %s" % (u["pkg_id"].rsplit("#", 1)[-1], u["mode"], u["target"]["name"])
        return memo[i]

    return {ident(i) for i in range(len(units))}


def check_unit_graph(rng, cases, tests):
    canon = canon_args()
    whole = unit_ids(["test"], canon)
    examples = [(["test"], [*canon, "--test", t]) for t in STATIC_TESTS]
    for i in range(len(examples) + cases):
        words, args = examples[i] if i < len(examples) else narrowing(rng, tests)
        extra = unit_ids(words, args) - whole
        print("unit graph: cargo %s: %d unit(s) outside CANON" % (shlex.join([*words, *args]), len(extra)))
        assert not extra, [NAMES[x] for x in sorted(extra)[:5]]


def main():
    argv = sys.argv[1:]
    graph = argv[:1] == ["--unit-graph"]
    cases = int(argv[1 if graph else 0]) if len(argv) > (1 if graph else 0) else (6 if graph else 200)
    seed = int(os.environ.get("SEED", random.randrange(1 << 30)))
    print("SEED=%d" % seed)
    rng = random.Random(seed)
    tests = test_names() if graph else test_files()
    check = load_check()
    own = own_dir()
    want = check.canon()
    props = [("properties", lambda: check_properties(check, rng, cases if not graph else 200, tests)),
             ("exclusions", check_exclusions),
             ("target dirs", lambda: check_target_dirs(rng, 2 * cases)),
             ("own-dir near misses", lambda: check_own_dir_near_misses(check, want, own)),
             ("foreign calls", lambda: check_foreign_calls(check, rng, max(cases // 2, 20), tests, own))]
    if graph:
        props.append(("unit graph", lambda: check_unit_graph(rng, cases, tests)))
    for name, prop in props:
        try:
            prop()
        except AssertionError as e:
            print("FAILED %s: %s" % (name, e))
            sys.exit(1)
        print("ok %s" % name)
    print("ok")


if __name__ == "__main__":
    main()
