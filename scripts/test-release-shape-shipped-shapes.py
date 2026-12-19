#!/usr/bin/env python3
"""The shipped build shapes, and the guard of `just check-release-shape` that no shape links `planted-faults/on`.

`guard`: per shape, `cargo tree -i planted-faults -e features` must not show feature `on`.
No argument: the test. Every build command (cargo, napi, trunk) of the release workflows matches a shape and
every shape matches a command; the guard passes on this tree; per shape, a copy of the tree with
`planted-faults/on` reachable in that shape only makes the guard fail and name the package (guard mode, run as a
process, exits 0 on this tree and non-zero with exactly the guard's lines on each planted copy); and `on` enabled in
holon-filesystem makes the guard name every shape that reaches it through its dependencies.
Not a PBT: the test checks every entry of the finite shape list.
"""
import json
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
WORKFLOWS = (".github/workflows/release.yml", ".github/workflows/web.yml", "frontends/gpui/ios/project.yml")
BUILD = re.compile(r"(?:cargo\s(?:.*\s)?build|napi build|trunk build)\b.*")

# (package, manifest, cargo feature args, commands of WORKFLOWS that build this shape)
SHAPES = [
    ("holon-gpui", "Cargo.toml", [],
     [r"cargo build --release --locked -p holon-gpui( --target \$\{\{ matrix\.arch \}\})?"]),
    ("holon-gpui", "Cargo.toml", ["--no-default-features", "--features", "mobile"],
     [r"cargo ndk -t arm64-v8a -P 33 build --locked -p holon-gpui --no-default-features --features mobile --lib --release",
      r'cargo build -p holon-gpui --target "\$\{RUST_TARGET\}" --no-default-features --features mobile \$\{CARGO_FLAGS\} 2>&1']),
    ("holon-worker", "frontends/holon-worker/Cargo.toml", ["--features", "browser"],
     [r"napi build --features browser --profile release-official --platform --target wasm32-wasip1-threads --no-js "
      r"--manifest-path \./Cargo\.toml --output-dir \. \|\| true"]),
    ("holon-dioxus-web", "frontends/dioxus-web/Cargo.toml", [],
     [r"trunk build --release"]),
]


def build_commands():
    cmds = []
    for wf in WORKFLOWS:
        text = re.sub(r"\\\n\s*", " ", (REPO / wf).read_text())
        for line in text.splitlines():
            if line.strip().startswith("#"):
                continue
            if m := BUILD.search(line):
                cmds.append((wf, " ".join(m.group(0).split())))
    assert cmds, "no build command in the workflows"
    return cmds


def coverage_failures():
    failures = []
    cmds = build_commands()
    for wf, cmd in cmds:
        if not any(re.fullmatch(p, cmd) for *_, pats in SHAPES for p in pats):
            failures.append(f"{wf}: build command matches no shape: {cmd}")
    for pkg, manifest, args, pats in SHAPES:
        for p in pats:
            if not any(re.fullmatch(p, cmd) for _, cmd in cmds):
                failures.append(f"shape {pkg} {manifest} {args}: pattern matches no build command: {p}")
    return failures


def ships_on(root, pkg, manifest, args):
    r = subprocess.run(["cargo", "tree", "--locked", "--offline", "--manifest-path", str(root / manifest), "-p", pkg,
                        "--target", "all", "-e", "normal,build,features", "-i", "planted-faults", *args],
                       cwd=root, capture_output=True, text=True)
    if r.returncode != 0:
        assert "package ID specification `planted-faults` did not match any packages" in r.stderr, \
            f"cargo tree -p {pkg} --manifest-path {manifest} {args} failed: {r.stderr}"
        return False
    return 'planted-faults feature "on"' in r.stdout


def guard(root):
    """Per shape that links planted-faults/on: the contract message, then the same message with the shape."""
    return [m for pkg, manifest, args, _ in SHAPES if ships_on(root, pkg, manifest, args)
            for m in (f"check-release-shape: {pkg} links planted-faults with feature on",
                      f"check-release-shape: {pkg} ({' '.join([manifest, *args])}) links planted-faults with feature on")]


def plant(root, pkg, manifest, args):
    """Make `planted-faults/on` a dependency of `pkg` in this shape only, and regenerate its lock offline."""
    if manifest == "Cargo.toml":
        meta = json.loads(subprocess.run(["cargo", "metadata", "--offline", "--no-deps", "--format-version", "1"],
                                         cwd=root, capture_output=True, text=True, check=True).stdout)
        m = Path(next(p["manifest_path"] for p in meta["packages"] if p["name"] == pkg))
    else:
        m = root / manifest
    text = m.read_text()
    assert "planted-faults" not in text, m
    feat = args[args.index("--features") + 1] if "--features" in args else None
    if feat:
        text, n = re.subn(rf'^({re.escape(feat)}\s*=\s*\[)', r'\1"dep:planted-faults", ', text, count=1, flags=re.M)
        assert n == 1, (m, feat)
    rel = Path(*[".."] * len(m.parent.relative_to(root).parts)) / "crates/planted-faults"
    text += f'\n[dependencies.planted-faults]\npath = "{rel}"\nfeatures = ["on"]\noptional = {str(bool(feat)).lower()}\n'
    m.write_text(text)
    subprocess.run(["cargo", "metadata", "--offline", "--format-version", "1", "--manifest-path", str(root / manifest)],
                   cwd=root, capture_output=True, check=True)


def copy_tree(d):
    root = Path(d).resolve() / "tree"
    shutil.copytree(REPO, root, symlinks=True, ignore=shutil.ignore_patterns("target", ".jj", ".git", "node_modules"))
    return root


def transitive_failures():
    """`on` enabled in holon-filesystem reaches every shape through its dependencies; the guard names each one."""
    with tempfile.TemporaryDirectory() as d:
        root = copy_tree(d)
        m = root / "crates/holon-filesystem/Cargo.toml"
        text, n = re.subn(r"^planted-faults\.workspace = true$",
                          'planted-faults = { workspace = true, features = ["on"] }', m.read_text(), flags=re.M)
        assert n == 1, m
        m.write_text(text)
        shipping = [(pkg, manifest, args) for pkg, manifest, args, _ in SHAPES if ships_on(root, pkg, manifest, args)]
        assert {"holon-worker", "holon-dioxus-web"} <= {pkg for pkg, _, _ in shipping}, \
            f"precondition: on through holon-filesystem reaches no frontend workspace: {shipping}"
        found = guard(root)
        missed = [f"the guard misses planted-faults/on through holon-filesystem in {pkg} {manifest} {args}"
                  for pkg, manifest, args in shipping
                  if not any(g.startswith(f"check-release-shape: {pkg} ({' '.join([manifest, *args])})") for g in found)]
        print(f"{'FAIL' if missed else 'PASS'} on through holon-filesystem: {len(shipping)} shapes ship it, guard says {found}")
        return missed


def guard_mode(root):
    """The recipe's call: this script in guard mode, run as a process on `root`."""
    return subprocess.run([sys.executable, str(root / "scripts" / Path(__file__).name), "guard"],
                          cwd=root, capture_output=True, text=True)


def test():
    failures = coverage_failures()
    failures += [f"guard on this tree: {g}" for g in guard(REPO)]
    g = guard_mode(REPO)
    print(f"{'PASS' if g.returncode == 0 else 'FAIL'} guard mode on this tree exits {g.returncode}")
    failures += [] if g.returncode == 0 else [f"guard mode exits {g.returncode} on this tree: {g.stderr}"]
    for pkg, manifest, args, _ in SHAPES:
        with tempfile.TemporaryDirectory() as d:
            root = copy_tree(d)
            plant(root, pkg, manifest, args)
            assert ships_on(root, pkg, manifest, args), f"precondition: planted {pkg} {args} does not ship on"
            found = guard(root)
            ok = any(g.startswith(f"check-release-shape: {pkg} ({' '.join([manifest, *args])})") for g in found)
            contract = f"check-release-shape: {pkg} links planted-faults with feature on"
            if (manifest, args) != ("Cargo.toml", []) and contract not in found:  # the root loop stops the default shape
                ok = False
                print(f"FAIL the stop for {pkg} {manifest} {args} lacks the contract message {contract!r}")
            g = guard_mode(root)
            if g.returncode == 0 or found != g.stderr.splitlines():
                ok = False
                print(f"FAIL guard mode exits {g.returncode} for planted {pkg} {manifest} {args}, stderr {g.stderr!r}")
            print(f"{'PASS' if ok else 'FAIL'} planted on in {pkg} {manifest} {args}: guard says {found}")
            failures += [] if ok else [f"the guard misses planted-faults/on in {pkg} {manifest} {args}"]
    failures += transitive_failures()
    for f in failures:
        print(f"FAIL {f}")
    if failures:
        sys.exit(1)
    print(f"PASS {len(SHAPES)} shipped shapes")


if __name__ == "__main__":
    if sys.argv[1:] == ["guard"]:
        msgs = guard(REPO)
        for g in msgs:
            print(g, file=sys.stderr)
        sys.exit(1 if msgs else 0)
    assert not sys.argv[1:], sys.argv
    test()
