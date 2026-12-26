#!/usr/bin/env python3
"""Self-check for scripts/target-gc.py on small fake target dirs.

Run: `python3 scripts/test-target-gc.py`. Exits non-zero on the first violation.
TARGET_GC=<path> runs the checks against another copy of the script. SEED=<n> replays the generated cases.
"""
import contextlib
import importlib.machinery
import importlib.util
import json
import os
import random
import re
import resource
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
SCRIPT = Path(os.environ.get("TARGET_GC", REPO / "scripts" / "target-gc.py"))

OLD = 1_000_000_000
PREV_MARK = 2_000_000_000
MARK = 2_000_000_100


def gc(target, *args, env=None, run=(str(SCRIPT),), **popen):
    return subprocess.run(
        [sys.executable, *run, str(target), *args], capture_output=True, text=True, **popen,
        env={k: v for k, v in os.environ.items() if k != "HOLON_CARGO_RECORD"} if env is None else env,
    )


# A manifest in FAKE_CARGO_OWN_WORKSPACES is a workspace of its own with its own target dir, whose build script needs
# a variable that its recipe sets per call and that no record holds (napi-build's EMNAPI_LINK_DIR).
FAKE_CARGO = """#!/usr/bin/python3
import json, os, sys
argv = sys.argv[1:]
manifest = next((a.partition("=")[2] or argv[i + 1] for i, a in enumerate(argv) if a.partition("=")[0] == "--manifest-path"), None)
own = manifest in json.loads(os.environ.get("FAKE_CARGO_OWN_WORKSPACES", "[]"))
if argv[0] == "metadata":
    root = os.path.join(os.path.dirname(os.path.abspath(manifest)), "target") if own else os.environ["FAKE_CARGO_TARGET"]
    print(json.dumps({"target_directory": root}))
    sys.exit(0)
with open(os.environ["FAKE_CARGO_LOG"], "a") as f:
    f.write(json.dumps({"argv": argv, "sha": os.environ.get("HOLON_BUILD_SHA")}) + "\\n")
if own and "EMNAPI_LINK_DIR" not in os.environ:
    sys.stderr.write("EMNAPI_LINK_DIR must be set: NotPresent\\n")
    sys.exit(101)
sys.stdout.write(open(os.environ["FAKE_CARGO_MESSAGES"]).read())
"""


RECORDED = [["test", "--workspace", "--", "--ignored"],
            ["nextest", "run", "--profile", "load-tolerant", "--workspace", "--cargo-profile", "dev", "-E", "test(x)",
             "--no-fail-fast", "--test", "t"],
            ["check", "--target", "wasm32-unknown-unknown", "-p", "holon-web"],
            ["fmt", "--check"],
            ["clippy", "--workspace", "--all-targets", "--", "-D", "warnings", "-D", "clippy::await_holding_invalid_type"]]
REPLAYED = [["test", "--workspace", "--no-run", "--message-format=json"],
            ["test", "--workspace", "--profile", "dev", "--test", "t", "--no-run", "--message-format=json"],
            ["check", "--target", "wasm32-unknown-unknown", "-p", "holon-web", "--message-format=json"],
            ["clippy", "--workspace", "--all-targets", "--message-format=json", "--", "-D", "warnings", "-D",
             "clippy::await_holding_invalid_type"]]

OWN_WORKSPACES = ["frontends/holon-worker/Cargo.toml", "frontends/dioxus-web/Cargo.toml"]
LINTS = ["-D", "warnings", "-D", "clippy::await_holding_invalid_type"]
# Recorded calls of a full gate, by what the replay must do with each.
BUILDS_NOTHING = [["fmt", "--all", "--", "--check"],
                  ["deny", "--locked", "--manifest-path", "frontends/holon-worker/Cargo.toml", "--config", "deny.toml",
                   "check", "licenses"],
                  ["tree", "--locked", "--workspace", "-e", "normal,build,features", "-i", "gpui"],
                  ["metadata", "--format-version", "1"],
                  ["nextest", "run", "--binaries-metadata", "b.json", "--cargo-metadata", "c.json", "--workspace-remap",
                   ".", "-E", "test(/^x::/)", "--no-fail-fast"]]
BUILDS_HERE = [["check", "--locked", "--workspace", "--lib", "--bins"],
               ["check", "-p", "holon-frontend", "--target", "wasm32-unknown-unknown"],
               ["nextest", "run", "--workspace", "--features", "holon-gpui/pbt", "--no-run"],
               ["test", "--workspace", "--test", "integration", "keystone_tour::", "--", "--nocapture"],
               ["clippy", "--workspace", "--all-targets", "--", *LINTS],
               ["check", "--manifest-path", "crates/holon-api/Cargo.toml"],
               ["test", "--workspace", "--features", "holon-gpui/pbt", "--no-run"]]
BUILDS_ELSEWHERE = [["check", "--manifest-path", "frontends/holon-worker/Cargo.toml", "--target", "wasm32-wasip1-threads",
                     "--features", "browser"],
                    ["test", "--manifest-path", "frontends/holon-worker/Cargo.toml", "--lib", "--no-default-features"],
                    ["check", "--manifest-path=frontends/dioxus-web/Cargo.toml", "--target", "wasm32-unknown-unknown"]]
# The integrate record that failed the count: its build calls and one call of each kind that builds nothing.
GATE_RECORD = [BUILDS_NOTHING[0], BUILDS_NOTHING[1], BUILDS_HERE[4], BUILDS_HERE[0], BUILDS_HERE[1],
               ["check", "--manifest-path", "frontends/dioxus-web/Cargo.toml", "--target", "wasm32-unknown-unknown"],
               BUILDS_ELSEWHERE[0], BUILDS_ELSEWHERE[1], BUILDS_HERE[2], BUILDS_NOTHING[4]]


# The pid of the running `held_open` child. The fake lsof asks only for its files: a look at every process of the
# machine takes seconds, and check_refuses_while_open makes the real one.
HOLDER = tempfile.NamedTemporaryFile("w", prefix="target-gc-holder-pid-")


def note_holder(line):
    HOLDER.seek(0)
    HOLDER.truncate()
    HOLDER.write(line)
    HOLDER.flush()


def recorded_build(target, in_use, rng=None, uplifted=(), calls=RECORDED):
    """The env of a gc run after a recorded build whose replay reports the units in `in_use`: as a compiled
    artifact, as a build-script run (its out dir), as a bin cargo copied up to the profile dir (at most one per
    crate, as cargo has one such path), or (without rng) as an artifact and a run."""
    tools = target / "fake-tools"
    tools.mkdir()
    (tools / "cargo").write_text(FAKE_CARGO)
    (tools / "cargo").chmod(0o755)
    (tools / "lsof").write_text(f'#!/bin/sh\nread -r pid <"{HOLDER.name}" || exit 0\nexec "{shutil.which("lsof")}" "$@" -p "$pid"\n')
    (tools / "lsof").chmod(0o755)
    record = target / "calls.jsonl"
    env = {"HOLON_BUILD_SHA": "0123abcd", "HOLON_BUILD_TIME": None}
    record.write_text("".join(json.dumps({"argv": argv, "env": env}) + "\n" for argv in calls))
    messages = []
    for unit in in_use:
        kinds = [rng.choice(["artifact", "run", "copied"])] if rng else ["artifact", "run"]
        copied = unit.parents[2] / unit.parent.name
        if "copied" in kinds and copied.exists():
            kinds = ["run"]
        if "copied" in kinds:
            shutil.copy(unit / "out" / unit.parent.name.replace("-", "_"), copied)
            messages.append({"reason": "compiler-artifact", "fresh": True, "filenames": [str(copied)]})
        if "artifact" in kinds:
            messages.append({"reason": "compiler-artifact", "fresh": True,
                             "filenames": [str(next((unit / "out").iterdir()))]})
        if "run" in kinds:
            messages.append({"reason": "build-script-executed", "out_dir": str(unit / "out")})
    messages += [{"reason": "compiler-artifact", "fresh": True, "filenames": [str(p)]} for p in uplifted]
    messages.append({"reason": "build-finished", "success": True})
    (target / "messages.jsonl").write_text("".join(json.dumps(m) + "\n" for m in messages))
    # A shim runs the next program after the last shim folder, so a shim folder behind the fake tools hides them.
    path = [d for d in os.environ["PATH"].split(os.pathsep) if Path(d).name != "shims"]
    return {**os.environ, "PATH": os.pathsep.join([str(tools), *path]), "HOLON_CARGO_RECORD": str(record),
            "FAKE_CARGO_TARGET": str(target), "FAKE_CARGO_OWN_WORKSPACES": json.dumps(OWN_WORKSPACES),
            "FAKE_CARGO_LOG": str(target / "cargo.log"), "FAKE_CARGO_MESSAGES": str(target / "messages.jsonl")}


def plant(path, when, size=16):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(b"x" * size)
    os.utime(path, (when, when))


def age_tree(root, when):
    for dirpath, dirnames, filenames in os.walk(root):
        for name in dirnames + filenames:
            os.utime(os.path.join(dirpath, name), (when, when))
    os.utime(root, (when, when))


def hash_dir(target, profile, crate, digest, ident, when):
    unit = target / profile / "build" / crate / digest
    plant(unit / "fingerprint" / ident, when)
    plant(unit / "fingerprint" / "invoked.timestamp", when)
    plant(unit / "out" / f"lib{crate}-{digest}.rmeta", when, size=64)
    (unit / "out" / crate.replace("-", "_")).write_text(digest)
    age_tree(unit, when)
    return unit


def fake_target():
    """A target as a gate leaves it, with both markers set; returns (target, paths)."""
    target = Path(tempfile.mkdtemp(prefix="target-gc-test-"))
    inc = target / "debug" / "incremental"
    p = {
        "stale": inc / "holon-0stale",
        "used_prev": inc / "holon-1usedprev",
        "used_deep": inc / "holon_app-2useddeep",
    }
    p["planted"] = [
        target / "debug" / "holon-gpui",
        target / "debug" / ".cargo-lock",
        target / "debug" / "examples" / "demo",
        target / "release" / "incremental" / "holon-0rel" / "s-r" / "dep-graph.bin",
        target / "wasm32-unknown-unknown" / "debug" / "incremental" / "holon-0w" / "s-w" / "x.bin",
        target / "gate-logs" / "gate-smoke.log",
        target / "nextest" / "archive.bin",
    ]
    for f in p["planted"]:
        plant(f, OLD)
    p["sole_hash"] = hash_dir(target, "debug", "memchr", "aaaaaaaaaaaaaaaa", "lib-memchr", OLD)
    for d in ("debug", "release", "wasm32-unknown-unknown", "gate-logs", "nextest"):
        age_tree(target / d, OLD)

    plant(p["stale"] / "s-a-working" / "dep-graph.bin", OLD, size=100)
    plant(p["stale"] / "s-a.lock", OLD, size=0)
    plant(p["used_prev"] / "s-b" / "query-cache.bin", PREV_MARK + 10)
    # A build that reused an old session and wrote one file deep inside it.
    plant(p["used_deep"] / "s-c" / "old.o", OLD)
    plant(p["used_deep"] / "s-c" / "work-products.bin", MARK + 10)
    for d in ("stale", "used_prev", "used_deep"):
        for sub in p[d].iterdir():
            if sub.is_dir():
                os.utime(sub, (OLD, OLD))
        os.utime(p[d], (OLD, OLD))

    plant(target / ".gc-mark.prev", PREV_MARK, size=0)
    plant(target / ".gc-mark", MARK, size=0)
    return target, p


def check_marker_sweep():
    target, p = fake_target()
    try:
        r = gc(target, "--incremental", "--apply", "--keep", "1")
        assert r.returncode == 0, f"exit {r.returncode}: {r.stdout}{r.stderr}"
        assert not p["stale"].exists(), "an incremental dir older than both markers survived"
        assert p["used_prev"].exists(), "an incremental dir the previous build used was swept"
        assert p["used_deep"].exists(), "an incremental dir with one file newer than the marker was swept"
    finally:
        shutil.rmtree(target)


def check_marker_keeps_dirs_beyond_keep():
    target, p = fake_target()
    newer = p["used_prev"].parent / "holon-3usedlast"
    plant(newer / "s-d" / "query-cache.bin", MARK + 20)
    os.utime(newer / "s-d", (OLD, OLD))
    os.utime(newer, (OLD, OLD))
    try:
        r = gc(target, "--incremental", "--apply", "--keep", "1")
        assert r.returncode == 0, f"exit {r.returncode}: {r.stdout}{r.stderr}"
        assert p["used_prev"].exists(), "a dir the previous marker build used was swept once it fell beyond --keep"
        assert not p["stale"].exists(), "an incremental dir older than both markers survived"
    finally:
        shutil.rmtree(target)


def check_nothing_outside():
    target, p = fake_target()
    try:
        r = gc(target, "--incremental", "--apply", "--keep", "1", env=recorded_build(target, []))
        assert r.returncode == 0, f"exit {r.returncode}: {r.stdout}{r.stderr}"
        for f in p["planted"]:
            assert f.exists(), f"swept a file outside debug/incremental and the build hash dirs: {f}"
        assert p["sole_hash"].exists(), "swept the only build hash dir of its crate and target"
    finally:
        shutil.rmtree(target)


@contextlib.contextmanager
def held_open(path, program="sh"):
    """A child process started as `program` holds `path` open for the time of the block."""
    with tempfile.TemporaryDirectory(prefix="target-gc-holder-") as tools:
        exe = Path(tools) / program
        exe.symlink_to("/bin/bash")
        holder = subprocess.Popen([str(exe), "-c", 'exec 3<"$1"; echo ready; read -r _', "sh", str(path)],
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        try:
            assert holder.stdout.readline().strip() == "ready"
            note_holder(f"{holder.pid}\n")
            yield holder
        finally:
            note_holder("")
            holder.communicate()


def check_refuses_while_open():
    for program in ("sh", "cargo", "OrbStack Helper"):
        target, p = fake_target()
        held = p["stale"] / "s-a-working" / "dep-graph.bin"
        try:
            with held_open(held, program) as holder:
                r = gc(target, "--incremental", "--apply", "--keep", "1")
                assert r.returncode == 3, f"expected the busy exit 3, got {r.returncode}: {r.stdout}{r.stderr}"
                # macOS names a program behind a link by the link's target.
                name = subprocess.run(["ps", "-o", "ucomm=", "-p", str(holder.pid)], capture_output=True, text=True, check=True).stdout.strip()
                assert f"{name}({holder.pid})" in r.stderr, f"the refusal does not name the holder {name}:\n{r.stderr}"
                assert p["stale"].exists() and held.exists(), "deleted while a process held a file open"
            r = gc(target, "--incremental", "--apply", "--keep", "1")
            assert r.returncode == 0, f"after {program} ended: exit {r.returncode}: {r.stdout}{r.stderr}"
            assert not p["stale"].exists(), f"swept nothing after {program} ended"
        finally:
            shutil.rmtree(target)


GATE_STUBS = {
    "jj": '#!/bin/sh\n[ "$1" != log ] || echo "$STUB_TIP"\n',
    "just": '#!/bin/sh\ncase " $* " in *" GATE_DISK_FLOOR_GIB "*) echo 1000000000 ;; *" --evaluate "*) echo stub ;; esac\n',
    "df": '#!/bin/sh\nprintf "Filesystem blocks Used Available\\nstub 1000 0 77\\n"\n',
}
NOT_RUN = "TARGET-GC NOT RUN (exit 3), 77 GiB free, see above"


def check_next_gate_start_repeats_a_refused_clean_up():
    """The real gate scripts, their tools stubbed: a clean-up that gate-timing.sh could not run is one line with the
    free space, and each later start of gate-integrate.sh tries it again before its disk check, until it ran once.
    A start of a tip that has step rows leaves the clean-up to the next tip, and an empty note stops no gate.
    Enumerated: the only input is how many of these starts still find the file open."""
    for busy_starts in (0, 2):
        ws, target = Path(tempfile.mkdtemp(prefix="target-gc-gate-")), Path(tempfile.mkdtemp(prefix="target-gc-test-"))
        try:
            old, used = (hash_dir(target, "debug", "c", f"{i:016x}", "lib-c", OLD + i) for i in (1, 2))
            assert gc(target, "--mark").returncode == 0
            env = recorded_build(target, [used])
            (target / "gate-logs").mkdir()
            shutil.copy(env.pop("HOLON_CARGO_RECORD"), target / "gate-logs" / "g1-cargo-calls.jsonl")
            (ws / "target").symlink_to(target)
            (ws / "scripts").mkdir()
            for script in (REPO / "scripts").iterdir():
                (ws / "scripts" / script.name).symlink_to(script)
            for name, to in (("target-gc.py", SCRIPT), ("check-compile-shape.py", "/usr/bin/true"), ("timing-breaches.py", os.devnull)):
                (ws / "scripts" / name).unlink()
                (ws / "scripts" / name).symlink_to(to)
            for name, text in GATE_STUBS.items():
                (target / "fake-tools" / name).write_text(text)
                (target / "fake-tools" / name).chmod(0o755)
            runner = ws / ".claude/skills/orchestrator/scripts/gate-step.sh"
            runner.parent.mkdir(parents=True)
            runner.write_text('gate_steps() { : >"$GATE_RECORD"; }\nstep() { shift 2; "$@"; }\n')
            tip = "0123456789" * 4
            env = {k: v for k, v in env.items() if not k.startswith(("FLOW_", "GATE_", "HOLON_"))}
            env.update(HOME=str(ws), STUB_TIP=tip, GATE_RECORD=str(ws / "record"))

            def gate(script, gate_id):
                r = subprocess.run(["bash", str(ws / "scripts" / script), gate_id, "1", tip], cwd=ws, env=env,
                                   stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
                return r.returncode, r.stdout, [l for l in r.stdout.splitlines() if "NOT RUN" in l]

            with held_open(old / "out" / "c", "OrbStack Helper"):
                rc, out, lines = gate("gate-timing.sh", "g1")
                assert (rc, lines) == (0, [NOT_RUN]), f"the timing gate: exit {rc}, {lines}:\n{out}"
                for _ in range(busy_starts):
                    rc, out, lines = gate("gate-integrate.sh", "g2")
                    assert (rc, lines) == (8, [NOT_RUN]), f"a gate start, file still open: exit {rc}, {lines}:\n{out}"
                    assert old.exists(), "deleted while a process held a file open"
            note, rows = target / ".gc-pending", ws / ".cache/holon-build/gate-steps.jsonl"
            rows.parent.mkdir(parents=True)
            rows.write_text(json.dumps({"gate": "g2", "step": 7, "name": "gate-arch", "exit": 1, "tip": tip}) + "\n")
            rc, out, lines = gate("gate-integrate.sh", "g2")
            assert (rc, lines) == (8, []) and "TARGET-GC NOT REPEATED" in out, f"a start of a tip that has rows: exit {rc}, {lines}:\n{out}"
            assert old.exists() and note.exists(), f"a tip that has rows: old there: {old.exists()}, note there: {note.exists()}:\n{out}"
            rows.write_text(json.dumps({"gate": "g2", "step": 7, "name": "gate-arch", "exit": 1, "tip": "f" * 40}) + "\n")
            whole = note.read_bytes()
            note.write_bytes(b"")
            rc, out, lines = gate("gate-integrate.sh", "g3")
            assert (rc, lines) == (8, [NOT_RUN.replace("exit 3", "exit 1")]) and "DISK BELOW" in out, f"an empty note: exit {rc}, {lines}:\n{out}"
            note.write_bytes(whole)
            rc, out, lines = gate("gate-integrate.sh", "g3")
            assert (rc, lines) == (8, []), f"the gate start after the file was closed: exit {rc}, {lines}:\n{out}"
            assert not old.exists() and used.exists(), f"old there: {old.exists()}, used there: {used.exists()}:\n{out}"
            assert out.index("unused below floor: freed 1 of 1 dirs") < out.index("DISK BELOW"), f"cleaned up after the disk check:\n{out}"
            rc, out, lines = gate("gate-integrate.sh", "g4")
            assert (rc, lines) == (8, []) and "freed" not in out, f"repeated a clean-up that had run:\n{out}"
        finally:
            shutil.rmtree(ws)
            shutil.rmtree(target)


CONTAINER_STUBS = {
    "docker": """#!/usr/bin/env python3
import json, os, sys
if sys.argv[1] == "run":
    open(os.environ["DOCKER_LOG"], "a").write(json.dumps(sys.argv[2:]) + "\\n")
print(0)
""",
    "rustup": "#!/bin/sh\necho armv7-unknown-linux-musleabihf\n",
    "cargo": '#!/bin/sh\ncat "$FAKE_CARGO_MESSAGES"\n',
    "file": "#!/bin/sh\necho 'ELF 32-bit LSB executable, ARM, EABI5'\n",
    "timeout": '#!/bin/sh\nshift 3\nexec "$@"\n',
    "zig": "#!/bin/sh\n",
    "jj": "#!/bin/sh\n",
}


def mounts(argv):
    """(source, writable) of every bind mount of a `docker run` argv."""
    found = []
    for i, arg in enumerate(argv):
        name, eq, value = arg.partition("=")
        if name not in ("-v", "--volume", "--mount"):
            assert not name.startswith(("-v", "--volumes-from")), f"a mount in a form this check does not read: {arg}"
            continue
        value = value if eq else argv[i + 1]
        if name == "--mount":
            opts = dict(o.partition("=")[::2] for o in value.split(","))
            found.append((Path(opts.get("source") or opts["src"]), not {"readonly", "ro"} & opts.keys()))
        else:
            source, _dest, *opts = value.split(":")
            found.append((Path(source), "ro" not in ",".join(opts).split(",")))
    return found


def check_container_sees_only_its_own_target_folder():
    """The `docker run` calls that the real test-armv7.sh makes, for a build of drawn test binaries: the container sees
    the crate, the font its tests read and the folder of the binary, and nothing of the profile dirs the clean-up
    deletes from; it can write to no source."""
    seed = int(os.environ.get("SEED", random.randrange(1 << 30)))
    print(f"SEED={seed}")
    rng = random.Random(seed)
    folders = ["deps", "build/blit-linuxfb/0123456789abcdef/out"]
    for case in [[f] for f in folders] + [[rng.choice(folders) for _ in range(rng.randint(1, 3))] for _ in range(4)]:
        ws = Path(tempfile.mkdtemp(prefix="target-gc-armv7-")).resolve()
        try:
            crate = ws / "frontends/blit/linuxfb"
            shutil.copytree(REPO / "frontends/blit/linuxfb", crate)
            armv7 = ws / "target/armv7-unknown-linux-musleabihf"
            bins = [armv7 / "debug" / folder / f"main-{i:016x}" for i, folder in enumerate(case)]
            for f in [*bins, ws / "target/debug/holon", ws / "target/release/holon"]:
                plant(f, OLD)
            (ws / "messages").write_text("".join(json.dumps(
                {"reason": "compiler-artifact", "profile": {"test": True}, "executable": str(b),
                 "target": {"src_path": str(crate / "tests/main.rs")}}) + "\n" for b in bins))
            tools = ws / "tools"
            tools.mkdir()
            for name, text in CONTAINER_STUBS.items():
                (tools / name).write_text(text)
                (tools / name).chmod(0o755)
            env = {**os.environ, "PATH": f"{tools}:{os.environ['PATH']}", "DOCKER_LOG": str(ws / "docker.log"),
                   "FAKE_CARGO_MESSAGES": str(ws / "messages")}
            r = subprocess.run([str(crate / "kindle/test-armv7.sh")], env=env, capture_output=True, text=True)
            assert r.returncode == 0, f"exit {r.returncode}: {r.stdout}{r.stderr}"
            runs = [json.loads(line) for line in (ws / "docker.log").read_text().splitlines()]
            assert len(runs) == len(bins), f"{len(runs)} containers for {len(bins)} binaries"
            for binary, argv in zip(bins, runs):
                seen = [(source.resolve(), writable) for source, writable in mounts(argv)]
                for profile in (ws / "target/debug", ws / "target/release"):
                    assert not [s for s, _ in seen if s == profile or s in profile.parents or profile in s.parents], (
                        f"the container sees {profile}: {argv}")
                assert not [s for s, writable in seen if writable and armv7 not in (s, *s.parents)], (
                    f"the container can write outside its own target folder: {argv}")
                for needed in (binary, crate / "tests", ws / "assets/fonts/DejaVuSans.ttf"):
                    assert [s for s, _ in seen if s in (needed, *needed.parents)], f"the container lacks {needed}: {argv}"
        finally:
            shutil.rmtree(ws)


def check_dry_run():
    target, p = fake_target()
    try:
        r = gc(target, "--incremental", "--keep", "1")
        assert r.returncode == 0, f"exit {r.returncode}: {r.stdout}{r.stderr}"
        assert p["stale"].exists(), "the dry run deleted"
        assert str(p["stale"]) in r.stdout, f"the dry run does not name the stale dir:\n{r.stdout}"
        assert "would free" in r.stdout and "100 B" in r.stdout and "2 files" in r.stdout, r.stdout
    finally:
        shutil.rmtree(target)


def check_needs_marker():
    target, p = fake_target()
    try:
        (target / ".gc-mark").unlink()
        (target / ".gc-mark.prev").unlink()
        r = gc(target, "--incremental", "--apply")
        assert r.returncode != 0, "swept without a marker"
        assert p["stale"].exists(), "deleted without a marker"
    finally:
        shutil.rmtree(target)


def check_mark_rotates():
    target = Path(tempfile.mkdtemp(prefix="target-gc-test-"))
    try:
        assert gc(target, "--mark").returncode == 0
        first = (target / ".gc-mark").stat().st_mtime
        os.utime(target / ".gc-mark", (first - 50, first - 50))
        assert gc(target, "--mark").returncode == 0
        assert (target / ".gc-mark.prev").stat().st_mtime == first - 50, "the old marker was not kept as .prev"
        assert (target / ".gc-mark").stat().st_mtime >= time.time() - 5, "the new marker is not fresh"
    finally:
        shutil.rmtree(target)


def check_keep_newest_per_name():
    target, p = fake_target()
    inc = target / "debug" / "incremental"
    olds = [inc / f"loro_suite-{i}old" for i in range(3)]
    for i, d in enumerate(olds):
        plant(d / "s-x" / "dep-graph.bin", OLD + 10 * i)
        os.utime(d / "s-x", (OLD + 10 * i, OLD + 10 * i))
        os.utime(d, (OLD + 10 * i, OLD + 10 * i))
    try:
        r = gc(target, "--incremental", "--apply", "--keep", "2")
        assert r.returncode == 0, f"exit {r.returncode}: {r.stdout}{r.stderr}"
        assert not olds[0].exists(), "the third-newest dir of a unit name survived keep 2"
        assert olds[1].exists() and olds[2].exists(), "one of the two newest dirs of a unit name was swept"
        assert p["stale"].exists(), "a stale dir among the newest two of its unit name was swept"
    finally:
        shutil.rmtree(target)


def check_incremental_only_under_disk_pressure():
    for below, swept in (("0", False), ("1e12", True)):
        target, p = fake_target()
        old = hash_dir(target, "debug", "holon-app", "aaaaaaaaaaaaaaaa", "test-integration-test-loro_suite", OLD)
        hash_dir(target, "debug", "holon-app", "bbbbbbbbbbbbbbbb", "test-integration-test-loro_suite", MARK)
        try:
            r = gc(target, "--apply", "--keep", "1", "--floor", below, env=recorded_build(target, []))
            assert r.returncode == 0, f"exit {r.returncode}: {r.stdout}{r.stderr}"
            assert not old.exists(), f"the build hash sweep did not run at threshold {below} GiB"
            assert p["stale"].exists() != swept, (
                "the incremental sweep %s at threshold %s GiB" % ("did not run" if swept else "ran", below)
            )
        finally:
            shutil.rmtree(target)


def check_supersession():
    target = Path(tempfile.mkdtemp(prefix="target-gc-test-"))
    try:
        old = hash_dir(target, "debug", "holon-app", "aaaaaaaaaaaaaaaa", "test-integration-test-loro_suite", OLD)
        new = hash_dir(target, "debug", "holon-app", "bbbbbbbbbbbbbbbb", "test-integration-test-loro_suite", MARK)
        rel = hash_dir(target, "release", "holon-app", "cccccccccccccccc", "test-integration-test-loro_suite", OLD)
        r = gc(target, "--keep", "1", "--apply", env=recorded_build(target, []))
        assert r.returncode == 0, f"exit {r.returncode}: {r.stdout}{r.stderr}"
        assert not old.exists(), "the superseded hash dir survived"
        assert new.exists(), "the newest hash dir was collected"
        assert rel.exists(), "a release hash dir was superseded by a debug one"
    finally:
        shutil.rmtree(target)


def check_in_use_never_collected():
    """Generated groups of hash dirs, some of them used by the recorded build: the pass keeps every used dir,
    and of the unused ones each group keeps only the newest it has room for under --keep."""
    seed = int(os.environ.get("SEED", random.randrange(1 << 30)))
    print(f"SEED={seed}")
    rng = random.Random(seed)
    # The used dir is older than its two unused siblings: what the wasm steps and a seed leave behind.
    examples = [[(3, {0})]]
    cases = examples + [[(rng.randint(1, 5), None) for _ in range(rng.randint(1, 3))] for _ in range(30)]
    for groups in cases:
        target = Path(tempfile.mkdtemp(prefix="target-gc-test-"))
        try:
            plan_, in_use = [], []
            for g, (n, used) in enumerate(groups):
                ages = rng.sample(range(100), n)
                used = used if used is not None else set(rng.sample(range(n), rng.randint(0, n)))
                units = [hash_dir(target, "debug", f"crate-{g}", f"{g:x}{i:015x}", f"bin-crate-{g}", OLD + 10 * age)
                         for i, age in enumerate(sorted(ages))]
                in_use += [units[i] for i in used]
                plan_.append((units, used))
            keep = 2 if groups is examples[0] else rng.choice([1, 2])
            env = recorded_build(target, in_use, rng)
            args = ["--apply", "--keep", str(keep)]
            if groups is examples[0] or rng.random() < 0.5:
                # A refused pass and its repeat keep and delete what one pass does, from the one replay.
                with held_open(next(plan_[0][0][0].glob("fingerprint/*"))):
                    r = gc(target, *args, env=env)
                    assert r.returncode == 3, f"exit {r.returncode}, not the busy 3: {r.stdout}{r.stderr}"
                    assert all(u.exists() for units, _ in plan_ for u in units), "deleted while a file was open"
                args.append("--retry")
            r = gc(target, *args, env=env)
            assert r.returncode == 0, f"exit {r.returncode}: {r.stdout}{r.stderr}"
            for units, used in plan_:
                for i in used:
                    assert units[i].exists(), f"collected a dir the recorded build uses (keep {keep}):\n{r.stdout}"
                unused = [u for i, u in enumerate(units) if i not in used]
                room = max(0, keep - len(used))
                want = unused[len(unused) - room:] if room else []
                assert [u for u in unused if u.exists()] == want, (
                    f"unused survivors {[u.name for u in unused if u.exists()]}, want {[u.name for u in want]}"
                    f" (keep {keep}, {len(used)} used):\n{r.stdout}")
            calls = [json.loads(line) for line in (target / "cargo.log").read_text().splitlines()]
            assert calls and all(c["sha"] == "0123abcd" for c in calls), f"the replay lost the recorded env: {calls}"
            assert [c["argv"] for c in calls] == REPLAYED, f"replayed {calls}, want {REPLAYED}"
        finally:
            shutil.rmtree(target)


def check_every_recorded_call_replays_or_is_listed():
    """Generated full-gate records: every recorded call either replays or is listed as not replayed with its
    reason, and neither target-gc nor scripts/count-hash-folders.py fails on any of them."""
    seed = int(os.environ.get("SEED", random.randrange(1 << 30)))
    print(f"SEED={seed}")
    rng = random.Random(seed)
    pool = BUILDS_NOTHING + BUILDS_HERE + BUILDS_ELSEWHERE
    # A record with no call of the canonical shape left the count with an empty canonical replay.
    # Two recorded calls whose replays are one cargo call, as a gate's nextest run and its `cargo test --no-run`.
    cases = [[BUILDS_HERE[2], BUILDS_HERE[6]], GATE_RECORD, [BUILDS_ELSEWHERE[2], BUILDS_NOTHING[1], BUILDS_ELSEWHERE[1]]] + [[rng.choice(pool) for _ in range(rng.randint(1, 12))] for _ in range(30)]
    for calls in cases:
        target = Path(tempfile.mkdtemp(prefix="target-gc-test-"))
        try:
            env = recorded_build(target, [], calls=calls)
            r = gc(target, "--apply", "--keep", "2", env=env)
            assert r.returncode == 0, f"exit {r.returncode} on {calls}:\n{r.stdout}{r.stderr}"
            lines = r.stdout.splitlines()
            for argv in calls:
                shown = shlex.join(["cargo", *argv])
                manifest = (argv[1].partition("=")[2] or argv[2]).removesuffix("/Cargo.toml")
                want = ("replayed: " if argv in BUILDS_HERE else
                        "not replayed (builds nothing): " if argv in BUILDS_NOTHING else
                        f"not replayed (builds into {target.resolve().parent / manifest / 'target'},")
                assert any(line.startswith(want) and line.endswith(shown) for line in lines), (
                    f"{shown}: no line starting {want!r}:\n{r.stdout}")
            replayed = [c["argv"] for c in map(json.loads, (target / "cargo.log").read_text().splitlines())] \
                if (target / "cargo.log").exists() else []
            assert not [a for a in replayed if any(m in " ".join(a) for m in OWN_WORKSPACES)], f"replayed {replayed}"
            assert gc(target, "--mark").returncode == 0
            c = subprocess.run([sys.executable, str(REPO / "scripts" / "count-hash-folders.py"), str(target),
                                "--mark", str(target / ".gc-mark"), "--record", env["HOLON_CARGO_RECORD"]],
                               capture_output=True, text=True, env=env)
            assert c.returncode == 0, f"count-hash-folders exit {c.returncode} on {calls}:\n{c.stdout}{c.stderr}"
        finally:
            shutil.rmtree(target)


def check_no_record_keeps_hash_dirs():
    target = Path(tempfile.mkdtemp(prefix="target-gc-test-"))
    try:
        old = hash_dir(target, "debug", "holon-app", "aaaaaaaaaaaaaaaa", "lib-holon_app", OLD)
        for i in range(3):
            hash_dir(target, "debug", "holon-app", f"b{i:015x}", "lib-holon_app", MARK + i)
        env = {k: v for k, v in os.environ.items() if k != "HOLON_CARGO_RECORD"}
        r = gc(target, "--keep", "1", "--apply", env=env)
        assert r.returncode == 0, f"exit {r.returncode}: {r.stdout}{r.stderr}"
        assert old.exists(), "collected a hash dir without knowing which dirs the last build uses"
        assert "HOLON_CARGO_RECORD" in r.stdout, f"the skipped hash pass is not disclosed:\n{r.stdout}"
    finally:
        shutil.rmtree(target)


# Runs the script given as its first argument, but the process ends without any clean-up after its first deletion.
DIES_IN_DELETE = """
import os, runpy, shutil, sys
real = shutil.rmtree
def rmtree(path):
    real(path)
    os._exit(9)
shutil.rmtree = rmtree
sys.argv = sys.argv[1:]
runpy.run_path(sys.argv[0], run_name="__main__")
"""
ABSENT, CUT = "absent", "cut"


def check_pending_note_is_whole_or_loud():
    """Drawn orders of everything that can end a pass early or run beside a refused one, against a model of
    .gc-pending: a pass that ran takes the note away, a pass refused or stopped later leaves its own whole list, and
    whatever ends before the list is written leaves the note as it was. A repeat deletes what the list permits; from
    a cut or empty note it deletes nothing and names the file."""
    seed = int(os.environ.get("SEED", random.randrange(1 << 30)))
    print(f"SEED={seed}")
    rng = random.Random(seed)
    ops = ["pass", "refused", "refused repeat", "repeat", "dry run", "mark", "failed replay", "dies in the write",
           "dies in the delete", "cut", "empty"]
    cases = [["refused", "empty", "repeat", "pass", "repeat"], ["refused", "cut", "repeat", "refused", "repeat"],
             ["refused", "dies in the write", "repeat"], ["dies in the write", "repeat"],
             ["dies in the delete", "dry run", "mark", "failed replay", "repeat"]]
    cases += [[rng.choice(ops) for _ in range(rng.randint(3, 8))] for _ in range(20)]
    for case in cases:
        target = Path(tempfile.mkdtemp(prefix="target-gc-test-")).resolve()
        note, units, listed = target / ".gc-pending", [], ABSENT
        try:
            recorded = {**recorded_build(target, []), "FAKE_CARGO_LOG": os.devnull, "PYTHONDONTWRITEBYTECODE": "1"}
            for n, op in enumerate(case):
                for _ in range(rng.randint(1, 3)):
                    units.append(hash_dir(target, "debug", "c", f"{len(units):016x}", "lib-c", OLD + len(units)))
                alive = [u for u in units if u.exists()]
                used = rng.sample(alive, rng.randint(0, len(alive)))
                (target / "messages.jsonl").write_text("".join(
                    json.dumps({"reason": "build-script-executed", "out_dir": str(u / "out")}) + "\n" for u in used))
                call, popen = dict(recorded), {}
                if "repeat" not in op and op != "failed replay" and rng.random() < 0.2:
                    del call["HOLON_CARGO_RECORD"]
                    used = None
                fresh = None if used is None else sorted(map(str, used))
                before = note.read_bytes() if note.exists() else None

                def doomed(names):
                    if names is None:
                        return set()
                    unused = [u for u in alive if str(u) not in names]
                    room = max(0, 2 - (len(alive) - len(unused)))
                    return set(unused[:len(unused) - room])

                args, want_rc, want_gone, kept = ["--apply"], 0, set(), True
                if op in ("cut", "empty"):
                    if before is not None:
                        note.write_bytes(before[:0 if op == "empty" else rng.randrange(max(1, len(before)))])
                        listed = CUT
                    continue
                if op == "mark":
                    args = ["--mark"]
                elif op == "dry run":
                    args = []
                elif op == "failed replay":
                    call["FAKE_CARGO_MESSAGES"], want_rc = str(target / "missing"), 1
                elif op == "dies in the write":
                    popen["preexec_fn"], want_rc = lambda: resource.setrlimit(resource.RLIMIT_FSIZE, (1, 1)), 1
                elif op in ("repeat", "refused repeat"):
                    args.append("--retry")
                    if listed == CUT:
                        want_rc = 1
                    elif listed != ABSENT:
                        want_rc = 3 if op == "refused repeat" else 0
                        if want_rc == 0:
                            want_gone, kept, listed = doomed(listed), False, ABSENT
                else:
                    want_gone = doomed(fresh) if op != "refused" else set()
                    want_rc = 3 if op == "refused" else 9 if op == "dies in the delete" and want_gone else 0
                    kept, listed = False, fresh if want_rc else ABSENT
                if op == "dies in the delete":
                    popen["run"] = ("-c", DIES_IN_DELETE, str(SCRIPT))
                with held_open(alive[0] / "out" / "c") if "refused" in op else contextlib.nullcontext():
                    r = gc(target, *args, env=call, **popen)
                told = f"step {n} of {case}: exit {r.returncode}\n{r.stdout}{r.stderr}"
                assert r.returncode == want_rc, f"want exit {want_rc}, {told}"
                gone = {u for u in alive if not u.exists()}
                assert gone == want_gone or want_rc == 9 and len(gone) == 1 and gone <= want_gone, (
                    f"deleted {sorted(u.name for u in gone)}, want {sorted(u.name for u in want_gone)}, {told}")
                after = note.read_bytes() if note.exists() else None
                if kept:
                    assert after == before, f"the note was {before}, now {after}, {told}"
                else:
                    assert (ABSENT if after is None else json.loads(after)) == listed, f"the note is {after}, want {listed}, {told}"
                if listed == CUT and "repeat" in op:
                    assert str(note) in r.stderr and "Traceback" not in r.stderr, f"the cut note is not named, {told}"
        finally:
            shutil.rmtree(target)


def check_unknown_unit_fails_loud():
    """A bin cargo reports as copied up leaves its unit unknown when no file under a hash dir equals it, or when
    two do."""
    for equal_copies in (0, 2):
        target = Path(tempfile.mkdtemp(prefix="target-gc-test-"))
        try:
            old = hash_dir(target, "debug", "holon", "aaaaaaaaaaaaaaaa", "bin-holon", OLD)
            for i in range(2):
                hash_dir(target, "debug", "holon", f"b{i:015x}", "bin-holon", MARK + i)
            plant(target / "debug" / "holon", OLD)
            for unit in sorted((target / "debug" / "build" / "holon").iterdir())[:equal_copies]:
                shutil.copy(target / "debug" / "holon", unit / "out" / "holon")
            r = gc(target, "--keep", "1", "--apply", env=recorded_build(target, [], uplifted=[target / "debug" / "holon"]))
            assert r.returncode != 0, f"collected with an unknown unit ({equal_copies} equal copies):\n{r.stdout}"
            assert str(target / "debug" / "holon") in r.stderr, f"the failure does not name the artifact:\n{r.stderr}"
            assert old.exists(), "deleted with an unknown unit"
        finally:
                shutil.rmtree(target)


def check_hash_pass_only_below_floor():
    """Above the floor the unused dirs that --keep keeps survive; below it they go, oldest first, until the
    floor is free. The dirs are sparse files of 8 GiB apparent each, so what other processes write meanwhile stays
    far below one dir."""
    size = 8 * 1024 ** 3
    for extra, gone in ((None, 0), (1.5 * size, 2), (1e15, 3)):
        target = Path(tempfile.mkdtemp(prefix="target-gc-test-"))
        try:
            olds = [hash_dir(target, "debug", f"c{i}", "aaaaaaaaaaaaaaaa", f"lib-c{i}", OLD + 50 - 10 * i) for i in range(3)]
            news = [hash_dir(target, "debug", f"c{i}", "bbbbbbbbbbbbbbbb", f"lib-c{i}", MARK) for i in range(3)]
            for o in olds:
                with open(o / "out" / "big.bin", "wb") as f:
                    f.truncate(size)
                age_tree(o, os.stat(o).st_mtime)
            assert gc(target, "--mark").returncode == 0
            free = shutil.disk_usage(target).free
            floor = 0 if extra is None else (free + extra) / 1024 ** 3
            r = gc(target, "--apply", "--keep", "2", "--floor", repr(floor), env=recorded_build(target, news))
            assert r.returncode == 0, f"exit {r.returncode}: {r.stdout}{r.stderr}"
            assert all(n.exists() for n in news), "collected a used dir"
            order = [line.split()[1] for line in r.stdout.splitlines() if line.startswith("rm ")]
            assert order == [str(o) for o in reversed(olds)][:gone], f"floor +{extra} B: deleted {order}:\n{r.stdout}"
        finally:
            shutil.rmtree(target)


def replay_argv_of_script():
    loader = importlib.machinery.SourceFileLoader("target_gc_under_test", str(SCRIPT))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    mod = importlib.util.module_from_spec(spec)
    loader.exec_module(mod)
    check = mod._shape_check()
    return lambda argv: mod.replay_argv(check, argv)


MESSAGE_FORMAT_EXAMPLES = [
    (["check", "--workspace", "--message-format=json"], ["check", "--workspace", "--message-format=json"]),
    (["check", "--workspace", "--message-format", "short", "-p", "holon-web"],
     ["check", "--workspace", "-p", "holon-web", "--message-format=json"]),
    # A recorded build call that ends in its own `--message-format=json`.
    (["build", "--locked", "-j", "2", "--workspace", "--features", "holon-integration-tests/pbt,holon-integration-tests/web-arm,holon-gpui/pbt", "--example", "net_to_tla", "--test", "net_to_tla", "--message-format=json"],
     ["build", "--locked", "-j", "2", "--workspace", "--features", "holon-integration-tests/pbt,holon-integration-tests/web-arm,holon-gpui/pbt", "--example", "net_to_tla", "--test", "net_to_tla", "--message-format=json"]),
    (["build", "--locked", "-j", "2", "--workspace", "--features", "holon-integration-tests/pbt,holon-integration-tests/web-arm,holon-gpui/pbt", "--example", "net_to_tla", "--test", "net_to_tla", "--message-format", "json"],
     ["build", "--locked", "-j", "2", "--workspace", "--features", "holon-integration-tests/pbt,holon-integration-tests/web-arm,holon-gpui/pbt", "--example", "net_to_tla", "--test", "net_to_tla", "--message-format=json"]),
]


def check_replay_has_one_message_format():
    """The replay holds exactly one `--message-format`, `json`, whatever message formats the recorded call held
    (cargo refuses two kinds), and every other recorded arg stays, in order."""
    replay = replay_argv_of_script()
    for recorded, want in MESSAGE_FORMAT_EXAMPLES:
        assert replay(recorded) == want, f"replay of {recorded}: {replay(recorded)}, want {want}"
    seed = int(os.environ.get("SEED", random.randrange(1 << 30)))
    print(f"SEED={seed}")
    rng = random.Random(seed)
    units = [["--workspace"], ["-p", "holon-web"], ["--test", "t"], ["--features", "x"], ["--locked"], ["--all-targets"]]
    for _ in range(200):
        sub = rng.choice(["test", "check", "clippy", "build"])
        others = [u for u in units if rng.random() < 0.5]
        after = ["--", *LINTS] if sub == "clippy" else rng.choice([[], ["--", "--ignored"]])
        marked = list(others)
        for _ in range(rng.randint(0, 2)):
            value = rng.choice(["json", "short", "human", "json-diagnostic-rendered-ansi"])
            mf = rng.choice([[f"--message-format={value}"], ["--message-format", value]])
            marked.insert(rng.randint(0, len(marked)), mf)
        recorded = [sub, *sum(marked, []), *after]
        flat = sum(others, [])
        want = [sub, *flat, *(["--no-run"] if sub == "test" else []), "--message-format=json",
                *(after if sub == "clippy" else [])]
        got = replay(recorded)
        assert got == want, f"replay of {recorded}: {got}, want {want}"


def check_repeat_keeps_the_builds_of_a_reused_step():
    """A gate start refused the clean-up, built its tip and went red in another step; the next start of the SAME tip
    reuses the green timing-gate-build and repeats the clean-up from the list of the gate before. The timing gate then
    has to find the builds of its tip. Drawn: how many dirs the old list names and how many new ones the tip has."""
    rng = random.Random(int(os.environ.get("SEED", "2485")))
    reds, cases = [], [(2, 1)] + [(rng.randint(0, 3), rng.randint(1, 3)) for _ in range(8)]
    for n_old, n_new in cases:
        ws, target = Path(tempfile.mkdtemp(prefix="target-gc-gate-")), Path(tempfile.mkdtemp(prefix="target-gc-test-"))
        saved = dict(os.environ)
        try:
            old = [hash_dir(target, "debug", "c", f"{i:016x}", "lib-c", OLD + i) for i in range(n_old)]
            other = hash_dir(target, "debug", "other", "f" * 16, "lib-other", OLD)
            assert gc(target, "--mark").returncode == 0
            os.environ.update({k: v for k, v in recorded_build(target, [*old, other]).items() if k != "HOLON_CARGO_RECORD"})
            (target / "gate-logs").mkdir()
            for g in ("g0", "g1"):
                shutil.copy(target / "calls.jsonl", target / "gate-logs" / f"{g}-cargo-calls.jsonl")
            (ws / "target").symlink_to(target)
            (ws / "scripts").mkdir()
            for script in (REPO / "scripts").iterdir():
                (ws / "scripts" / script.name).symlink_to(script)
            for name, to in (("target-gc.py", SCRIPT), ("check-compile-shape.py", "/usr/bin/true")):
                (ws / "scripts" / name).unlink()
                (ws / "scripts" / name).symlink_to(to)
            built = " ".join(str(target / "debug/build/c" / f"{0xa0 + i:016x}") for i in range(n_new))
            # The stub of `just deny` ends a gate start after its clean-up and disk check, before the tracks.
            just = ('#!/bin/sh\ncase " $* " in *" GATE_DISK_FLOOR_GIB "*) echo 1 ;; *" --evaluate "*) echo stub ;;\n'
                    f'*" deny "*) exit 1 ;; *" timing-gate-build "*) for d in {built}; do [ "$STUB_TIP" != {"b" * 40} ] || [ -d "$d" ] || echo "   Compiling c $d"; done ;; esac\n')
            for name, text in {**GATE_STUBS, "just": just}.items():
                (target / "fake-tools" / name).write_text(text)
                (target / "fake-tools" / name).chmod(0o755)
            runner = ws / ".claude/skills/orchestrator/scripts/gate-step.sh"
            runner.parent.mkdir(parents=True)
            runner.write_text('gate_steps() { : >"$GATE_RECORD"; }\nstep() { shift 2; "$@"; }\n')
            for k in [k for k in os.environ if k.startswith(("FLOW_", "GATE_", "HOLON_"))]:
                del os.environ[k]
            os.environ.update(HOME=str(ws), GATE_RECORD=str(ws / "record"), HOLON_BUILD_HOLD_LOG=str(ws / "holds.jsonl"))

            def gate(script, *args):
                r = subprocess.run(["bash", str(ws / "scripts" / script), *args], cwd=ws, stdout=subprocess.PIPE,
                                   stderr=subprocess.STDOUT, text=True)
                return r.returncode, r.stdout

            before, tip = "a" * 40, "b" * 40
            with held_open(next(other.glob("fingerprint/*")), "OrbStack Helper"):
                os.environ["STUB_TIP"] = before
                rc, out = gate("gate-timing.sh", "g0", "1", before)
                assert rc == 0 and NOT_RUN in out, f"the gate before: exit {rc}:\n{out}"
                os.environ["STUB_TIP"] = tip
                gate("gate-integrate.sh", "g1", "1", tip)
            for i in range(n_new):
                hash_dir(target, "debug", "c", f"{0xa0 + i:016x}", "lib-c", OLD + 100 + i)
            (ws / "jobs").mkdir()
            (ws / "jobs/j1.log").write_text("== landing [17]: timing-gate-build ==\n")
            (ws / "gate-attest/j1/timing-gate-build").mkdir(parents=True)
            (ws / "gate-steps.jsonl").write_text(json.dumps({"gate": "g1", "step": 17, "name": "timing-gate-build", "full": True,
                                                              "exit": 0, "tip": tip, "job": "j1"}) + "\n")
            _, start = gate("gate-integrate.sh", "g1", "1", tip)
            _, verdicts = gate("gate-integrate.sh", "--decide", "g1", tip, str(ws / "jobs"))
            assert "timing-gate-build: reused j1" in verdicts, f"the step is not reused:\n{verdicts}"
            shutil.copy(target / "calls.jsonl", target / "gate-logs" / "g1-cargo-calls.jsonl")
            rc, out = gate("gate-timing.sh", "g1", "1", tip)
            print(f"old {n_old} new {n_new}: timing gate exit {rc}; start: {[l for l in start.splitlines() if 'freed' in l or 'NOT RUN' in l]}")
            if rc != 0:
                reds.append((n_old, n_new, rc, [l for l in out.splitlines() if "GATE COMPILED" in l]))
        finally:
            os.environ.clear()
            os.environ.update(saved)
            shutil.rmtree(ws)
            shutil.rmtree(target)
    assert not reds, f"the repeated clean-up deleted builds of a reused step, {len(reds)} of {len(cases)}: {reds[:2]}"


def main():
    checks = [check_replay_has_one_message_format,
              check_every_recorded_call_replays_or_is_listed, check_in_use_never_collected, check_no_record_keeps_hash_dirs, check_hash_pass_only_below_floor,
              check_unknown_unit_fails_loud, check_pending_note_is_whole_or_loud,
              check_marker_sweep, check_nothing_outside, check_refuses_while_open,
              check_next_gate_start_repeats_a_refused_clean_up, check_container_sees_only_its_own_target_folder,
              check_dry_run, check_needs_marker, check_keep_newest_per_name,
              check_incremental_only_under_disk_pressure, check_mark_rotates, check_supersession,
              check_marker_keeps_dirs_beyond_keep, check_repeat_keeps_the_builds_of_a_reused_step]
    for check in checks:
        check()
        print(f"ok {check.__name__}")
    print("PASS")


if __name__ == "__main__":
    main()
