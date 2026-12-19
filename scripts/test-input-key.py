#!/usr/bin/env python3
"""Prints one input key per test binary of the cargo workspace in the current directory.

    scripts/test-input-key.py [cargo test args]

Builds first (`cargo test --no-run <args>`), so no dep-info file is older than its inputs. Then prints, sorted:
    <target> <key>                     the key changes whenever an input of that binary changes
    <target> always-run <reason>       the binary has an input the key cannot cover
<target> is the nextest binary id (`pkg`, `pkg::test`, `pkg::bin/name`).

The key of one binary hashes:
- global: `rustc -vV`, the cargo args, Cargo.lock, the root Cargo.toml, rust-toolchain(.toml), every cargo config
  file cargo reads, the build env vars, the test-harness env vars, this script;
- every unit of the binary's package closure: the files and the env values of its rustc dep-info file;
- every closure package under the workspace root: all its non-ignored files (manifest, files a proc macro or a
  build script without rerun lines reads);
- every closure build script run: its rerun-if-changed paths and rerun-if-env-changed values;
- run time: the files declared in DECLARATIONS for each run-time read found in the binary's scanned sources, and
  the current value of each env var those sources read by a literal or const name. The scanned sources are the
  files of the binary's own dep-info and of the workspace libs it links (dev-dependencies included), plus, for each
  workspace bin or example it spawns (CARGO_BIN_EXE_<name>, a path into target/*/examples/, `--example <name>`),
  the scanned sources of that target.
The scan searches the masked source only (comments and literal texts blanked, see mask_literals). It is an
allow-list: the token fs, env, process, path, File, Command, OpenOptions, DirEntry, ReadDir or a Path type anywhere
(a macro name or an attribute too), or a call of a path method that reads, prints always-run unless
it is on a DECLARATIONS line or inside a known pure form: an env read by a literal or const name, a spawn of a
workspace bin or example, an fs write, an OpenOptions chain that opens without read. A spawn whose target the scan
cannot name prints always-run too.
The scan reads workspace sources only, so a third-party crate in the package closure of the binary or of a target
it spawns prints always-run unless it is on PURE_CRATES.
Paths under the workspace root or the target dir are hashed relative to it, so worktrees of one tree get equal keys.
"""
import filecmp
import glob
import hashlib
import json
import os
import re
import subprocess
import sys

# Run-time tree reads whose inputs are known: (file, stripped line) -> declared paths and env names.
DECLARATIONS = {
    # The fixture workspace of scripts/test-test-input-key.py.
    ("crates/c/tests/fixture_read.rs",
     'let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/fixture.txt");'):
        {"paths": ["data/fixture.txt"]},
    ("crates/c/tests/fixture_read.rs", "!std::fs::read_to_string(path)"): {"paths": ["data/fixture.txt"]},
}
# Third-party crates whose code (src/ of every locked version) reads no fs, env or process at run time; a mention
# only in a doc comment or in an unrelated identifier counts as none. Matched by package name.
PURE_CRATES = {
    "allocator-api2": "allocator traits and collections",
    "dugong": "graph layout over in-memory graphs",
    "dugong-graphlib": "in-memory graph; its `canonicalize_*` fns order node names",
    "equivalent": "comparison traits",
    "foldhash": "hash functions with a fixed or caller-given seed",
    "hashbrown": "hash map and set",
    "indexmap": "ordered hash map and set",
    "itoa": "integer formatting",
    "memchr": "byte search",
    "proc-macro2": "token streams; fs only in a doc example",
    "quote": "token stream building",
    "rustc-hash": "fixed hash function",
    "serde": "serialization traits",
    "serde_core": "serialization traits",
    "serde_derive": "derive macro, runs at compile time",
    "serde_json": "JSON over caller-given readers; File only in doc examples",
    "syn": "Rust parser; fs, env and process only in doc examples",
    "thiserror": "error derive support",
    "thiserror-impl": "derive macro, runs at compile time",
    "unicode-ident": "identifier tables",
    "zmij": "float formatting",
}
BUILD_ENV_PREFIXES = ("CARGO_BUILD_", "CARGO_PROFILE_", "CARGO_TARGET_", "CARGO_UNSTABLE_")
BUILD_ENV_NAMES = ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTC", "RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER",
                   "RUSTC_BOOTSTRAP",
                   # Read by proc macros of the dependency graph; rustc does not record them in dep-info.
                   "DEFMT_LOG", "ANTITHESIS_OUTPUT_DIR", "STRUM_DEBUG", "TZDIR")
TEST_ENV_NAMES = ("RUST_LOG", "RUST_TEST_THREADS")
TEST_ENV_PREFIXES = ("PROPTEST_", "NEXTEST_")
# Paths or parallelism only: they do not change what a binary does.
BUILD_ENV_IGNORED = ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "CARGO_BUILD_BUILD_DIR", "CARGO_BUILD_JOBS")
RUSTC_OUT_DIR = re.compile(r"/build/[^/]+/[^/]+/out$")
LIB_EXTENSIONS = (".rlib", ".rmeta", ".dylib", ".so", ".dll", ".a", ".lib")

TREE_READ = re.compile(r'CARGO_MANIFEST_DIR|CARGO_WORKSPACE_DIR')
# The regexes below match the masked source of mask_literals, where a string literal is `"` + blanks + `"`; its text
# is in the literals map, keyed by the offset of its opening `"`.
LITERAL = re.compile(r'"[^"]*"')
# Every token that may reach std::fs, std::env, std::process or std::path at run time, and a method call that reads
# through a path value; a macro name or an attribute counts too.
MENTION = re.compile(r'\b(?:fs|env|process|path|File|Command|OpenOptions|DirEntry|ReadDir|Path\w*)\b'
                     r'|\.\s*(?:exists|try_exists|is_file|is_dir|is_symlink|metadata|symlink_metadata|read_dir'
                     r'|read_link|canonicalize)\s*\(')
# The allow-list: a mention keeps the key only inside one of these forms.
# An env read by a string literal or a const of the same file; its name goes into the key.
ENV_READ = re.compile(r'\bstd\s*::\s*env\s*::\s*var(?:_os)?\s*\(\s*(?:(?P<literal>"[^"]*")|(?P<const>[A-Za-z_]\w*))\s*\)')
ENV_NAME = re.compile(r'[A-Za-z0-9_]+')
STR_CONST = re.compile(r'\bconst\s+(?P<name>[A-Za-z_]\w*)\s*:\s*&(?:\'static\s+)?str\s*=\s*(?P<value>"[^"]*")')
# A spawn of a workspace bin or example: env!("CARGO_BIN_EXE_<name>") or a literal path into target/*/examples/;
# spawns() adds the spawned target's reads.
WORKSPACE_SPAWN = re.compile(r'\bstd\s*::\s*process\s*::\s*Command\s*::\s*new\s*\(\s*(?:env!\(\s*(?P<bin>"[^"]*")\s*\)'
                             r'|(?P<path>"[^"]*"))\s*\)')
BIN_EXE = re.compile(r'CARGO_BIN_EXE_[A-Za-z0-9_-]+')
EXAMPLE_PATH = re.compile(r'.*target/.*examples/[A-Za-z0-9_-]+')
FS_WRITE = re.compile(r'\bstd\s*::\s*fs\s*::\s*(?:write|create_dir|create_dir_all|remove_file|remove_dir|remove_dir_all'
                      r'|rename|set_permissions)\s*\(')
# Allowed when its chain up to the `;` opens without a read.
OPTIONS = re.compile(r'\bstd\s*::\s*fs\s*::\s*OpenOptions\s*::\s*new\s*\(\s*\)')
LIB_KINDS = {"lib", "rlib", "dylib", "cdylib", "staticlib"}
# Matched on the text of each literal; a bare `--example` takes its name from the next literal of a list.
SPAWN = re.compile(r'CARGO_BIN_EXE_(?P<bin>[A-Za-z0-9_-]*)|target/\S*?examples/(?P<path>[A-Za-z0-9_-]*)'
                   r'|--example[\s=]*(?P<run>[A-Za-z0-9_-]*)')
NEXT_LITERAL = re.compile(r'\s*,\s*(")')
TARGET_NAME = re.compile(r'[A-Za-z0-9_-]+')
CFG_TEST = re.compile(r'#\[cfg\(test\)\]')
RAW_STRING = re.compile(r'b?r(#*)"')
IDENT_CHAR = re.compile(r'[A-Za-z0-9_]')
STRING = re.compile(r'b?"(?:\\.|[^"\\])*"', re.DOTALL)
CHAR = re.compile(r"b?'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]+\}|.)|[^'\\\n])'")


def run(cmd, cwd, **kw):
    out = subprocess.run(cmd, cwd=cwd, stdout=subprocess.PIPE, text=True, check=False, **kw)
    if out.returncode != 0:
        sys.exit(f"test-input-key: `{' '.join(cmd)}` failed with exit {out.returncode}")
    return out.stdout


class Tree:
    def __init__(self, root, target):
        self.root = os.path.realpath(root)
        self.target = os.path.realpath(target)
        self.digests = {}

    def name(self, path):
        """The worktree-independent name of an absolute path."""
        for base, label in ((self.target, "<target>"), (self.root, "<ws>")):
            if path == base or path.startswith(base + os.sep):
                return label + path[len(base):]
        return path

    def text(self, value):
        return value.replace(self.target, "<target>").replace(self.root, "<ws>")

    def digest(self, path):
        """Content digest of a file, a directory (recursive) or an absent path."""
        if path not in self.digests:
            if os.path.islink(path):
                d = "link:" + self.text(os.readlink(path))
            elif os.path.isdir(path):
                h = hashlib.sha256()
                for dirpath, dirnames, filenames in os.walk(path):
                    dirnames.sort()
                    for f in sorted(filenames):
                        p = os.path.join(dirpath, f)
                        h.update(f"{os.path.relpath(p, path)}\0{self.digest(p)}\0".encode())
                d = "dir:" + h.hexdigest()
            elif os.path.exists(path):
                with open(path, "rb") as fh:
                    d = hashlib.sha256(fh.read()).hexdigest()
            else:
                d = "absent"
            self.digests[path] = d
        return self.digests[path]

    def entry(self, kind, path):
        return f"{kind}\t{self.name(path)}\t{self.digest(path)}"


def dep_info_path(filename):
    """rustc's own dep-info file of an artifact: the one rustc wrote beside it in build/<pkg>/<hash>/out/.

    An artifact uplifted to the profile dir or its examples/ dir is the exactly-one byte-equal build-dir copy;
    cargo's dep file beside an uplifted artifact lists the whole dependency graph and no env, so it is never read."""
    directory, base = os.path.split(filename)
    stem, ext = os.path.splitext(base)
    if ext in LIB_EXTENSIONS:
        stem = stem.removeprefix("lib")
    elif ext not in ("", ".exe", ".wasm"):
        stem = base
    if not RUSTC_OUT_DIR.search(directory):
        parent = os.path.dirname(directory)
        if os.path.basename(directory) in ("examples", "deps"):
            profile = parent
        elif os.path.basename(parent) == "build":
            # A build script of the old layout sits in build/<pkg>-<hash>/ of the profile dir.
            profile = os.path.dirname(parent)
        else:
            profile = directory
        if os.path.isdir(os.path.join(profile, "deps")):
            sys.exit(f"test-input-key: {filename} is in the old cargo build-dir layout (deps/, build/<pkg>-<hash>/);"
                     " only the build/<pkg>/<hash>/out/ layout is read")
        copies = [f for f in glob.glob(os.path.join(profile, "build", "*", "*", "out", stem.replace("-", "_") + ext))
                  if os.path.samefile(f, filename) or filecmp.cmp(f, filename, shallow=False)]
        if len(copies) != 1:
            sys.exit(f"test-input-key: no dep-info file for {filename} (build-dir copies: {copies})")
        return dep_info_path(copies[0])
    path = os.path.join(directory, stem + ".d")
    if not os.path.exists(path):
        sys.exit(f"test-input-key: no dep-info file for {filename}")
    return path


def parse_dep_info(path, root):
    """(files, env) of a rustc dep-info file; relative paths are relative to the workspace root (rustc's cwd)."""
    files, env = set(), {}
    with open(path) as fh:
        for line in fh:
            line = line.rstrip("\n")
            if line.startswith("# env-dep:"):
                name, eq, value = line[len("# env-dep:"):].partition("=")
                env[name] = value if eq else None
            elif line and not line.startswith("#"):
                _, sep, deps = line.partition(": ")
                if not sep and line.endswith(":"):
                    deps = ""
                elif not sep:
                    sys.exit(f"test-input-key: {path}: cannot parse line {line!r}")
                for dep in re.split(r"(?<!\\) ", deps.strip()):
                    if dep:
                        dep = dep.replace("\\ ", " ")
                        files.add(os.path.normpath(os.path.join(root, dep)))
    return files, env


def build_script_output(out_dir):
    """The stdout of a build script run, which cargo keeps beside the run's out dir."""
    path = os.path.join(os.path.dirname(out_dir), "run", "stdout")
    if not os.path.exists(path):
        sys.exit(f"test-input-key: no build script output beside {out_dir}")
    return path


def binary_id(package, target):
    kinds = target["kind"]
    if "test" in kinds:
        return f"{package}::{target['name']}"
    for kind in ("bin", "example", "bench"):
        if kind in kinds:
            return f"{package}::{kind}/{target['name']}"
    return package


def config_files(root):
    found, directory = [], root
    while True:
        for name in ("config.toml", "config"):
            p = os.path.join(directory, ".cargo", name)
            if os.path.isfile(p):
                found.append(p)
        if os.path.dirname(directory) == directory:
            break
        directory = os.path.dirname(directory)
    home = os.environ.get("CARGO_HOME", os.path.expanduser("~/.cargo"))
    found += [os.path.join(home, n) for n in ("config.toml", "config") if os.path.isfile(os.path.join(home, n))]
    return found


def global_entries(tree, args):
    rustc = os.environ.get("RUSTC", "rustc")
    entries = [f"rustc\t{run([rustc, '-vV'], tree.root)}", f"args\t{json.dumps(args)}"]
    for rel in ("Cargo.lock", "Cargo.toml", "rust-toolchain.toml", "rust-toolchain"):
        entries.append(tree.entry("global", os.path.join(tree.root, rel)))
    entries.append(f"command\t{tree.digest(os.path.realpath(__file__))}")
    entries += [f"config\t{i}\t{tree.digest(p)}" for i, p in enumerate(config_files(tree.root))]
    for name in sorted(os.environ):
        if name in BUILD_ENV_IGNORED:
            continue
        if name in BUILD_ENV_NAMES or name.startswith(BUILD_ENV_PREFIXES):
            entries.append(f"build-env\t{name}={tree.text(os.environ[name])}")
        if name in TEST_ENV_NAMES or name.startswith(TEST_ENV_PREFIXES):
            entries.append(f"test-env\t{name}={tree.text(os.environ[name])}")
    return entries


def mask_literals(source):
    """(masked, literals): the source as every search of the scan sees it, None if a literal or comment does not close.

    masked has the offsets and line breaks of the source, comments and char literals blanked, and each string literal
    (raw and byte ones too) blanked to `"` + blanks + `"`; literals maps the offset of that opening `"` to the text."""
    out, literals, i, n = list(source), {}, 0, len(source)
    while i < n:
        quotes = None
        if source.startswith("//", i):
            end = source.find("\n", i)
            end = n if end < 0 else end
        elif source.startswith("/*", i):
            end, depth = i + 2, 1
            while depth:
                if end >= n:
                    return None
                if source.startswith("/*", end):
                    depth, end = depth + 1, end + 2
                elif source.startswith("*/", end):
                    depth, end = depth - 1, end + 2
                else:
                    end += 1
        elif (m := RAW_STRING.match(source, i)) and (i == 0 or not IDENT_CHAR.match(source[i - 1])):
            close = '"' + m.group(1)
            end = source.find(close, m.end())
            if end < 0:
                return None
            quotes = (m.end() - 1, end)
            end += len(close)
        elif (m := STRING.match(source, i)) or (m := CHAR.match(source, i)):
            end = m.end()
            if source[end - 1] == '"':
                quotes = (source.index('"', i), end - 1)
        elif source[i] == '"':
            return None
        else:
            i += 1
            continue
        for k in range(i, end):
            if out[k] != "\n":
                out[k] = " "
        if quotes:
            opening, closing = quotes
            out[opening] = out[closing] = '"'
            literals[opening] = source[opening + 1:closing]
        i = end
    return "".join(out), literals


def item_end(masked, start):
    """Offset just after the item that starts at `start`: its `;` or its balanced braces; None if it does not close."""
    brace, semi = masked.find("{", start), masked.find(";", start)
    if brace < 0 and semi < 0:
        return None
    if brace < 0 or 0 <= semi < brace:
        return semi + 1
    depth = 0
    for k in range(brace, len(masked)):
        depth += {"{": 1, "}": -1}.get(masked[k], 0)
        if depth == 0:
            return k + 1
    return None


def test_only_lines(source):
    """Numbers of the lines that only hold `#[cfg(test)]` items; None if an item's extent does not close."""
    view, lines = mask_literals(source), set()
    if view is None:
        return None
    masked = view[0]
    for m in CFG_TEST.finditer(masked):
        end = item_end(masked, m.end())
        if end is None:
            return None
        first = masked.count("\n", 0, m.start()) + 1
        last = masked.count("\n", 0, end - 1) + 1
        if masked[masked.rfind("\n", 0, m.start()) + 1:m.start()].strip():
            first += 1
        line_end = masked.find("\n", end)
        if masked[end:len(masked) if line_end < 0 else line_end].strip():
            last -= 1
        lines.update(range(first, last + 1))
    return lines


def mentions(masked):
    """The MENTION matches of the masked source."""
    return list(MENTION.finditer(masked))


def allowed(masked, literals):
    """(start, end, env name or None) of each allow-list form."""
    consts = {m["name"]: literals[m.start("value")] for m in STR_CONST.finditer(masked)}
    found = []
    for m in ENV_READ.finditer(masked):
        name = literals[m.start("literal")] if m["literal"] else consts.get(m["const"])
        if name and ENV_NAME.fullmatch(name):
            found.append((*m.span(), name))
    for m in WORKSPACE_SPAWN.finditer(masked):
        if (m["bin"] and BIN_EXE.fullmatch(literals[m.start("bin")])
                or m["path"] and EXAMPLE_PATH.fullmatch(literals[m.start("path")])):
            found.append((*m.span(), None))
    for m in FS_WRITE.finditer(masked):
        found.append((*m.span(), None))
    for m in OPTIONS.finditer(masked):
        end = masked.find(";", m.end())
        chain = masked[m.end():len(masked) if end < 0 else end]
        opened = re.search(r"\.\s*open\s*\(", chain)
        if opened and not re.search(r"\.\s*read\s*\(\s*(?!false\b)", chain[:opened.start()]):
            found.append((*m.span(), None))
    return found


def spawns(masked, literals):
    """(kind, name, line) of each workspace bin or example the source may spawn; name is "" when unresolved."""
    found = []
    for literal in LITERAL.finditer(masked):
        for m in SPAWN.finditer(literals[literal.start()]):
            name = m["bin"] or m["path"] or m["run"] or ""
            if m["run"] == "" and (after := NEXT_LITERAL.match(masked, literal.end())):
                name = literals[after.start(1)] if TARGET_NAME.fullmatch(literals[after.start(1)]) else ""
            found.append(("bin" if m["bin"] is not None else "example", name,
                          masked.count("\n", 0, literal.start()) + 1))
    return found


def runtime_entries(tree, rel, own):
    """(entries, always-run reasons, spawns) of the run-time reads in one workspace source file.

    own: the file is compiled into the test binary with cfg(test); else its `#[cfg(test)]` items are not in it."""
    entries, reasons = [], []
    with open(os.path.join(tree.root, rel), errors="replace") as fh:
        source = fh.read()
    held = {line.strip() for line in source.splitlines()}
    dead = [line for file, line in DECLARATIONS if file == rel and line not in held]
    if dead:
        sys.exit(f"test-input-key: the DECLARATIONS entry ({rel!r}, {dead[0]!r}) names a line that {rel} does not hold")
    skipped = set()
    if not own:
        skipped = test_only_lines(source)
        if skipped is None:
            reasons.append(f"cfg(test) item without a closed extent in {rel}")
            skipped = set()
    view = mask_literals(source)
    if view is None:
        return entries, reasons + [f"literal or comment without an end in {rel}"], []
    masked, literals = view
    tree_reads = {masked.count("\n", 0, m.start()) + 1 for m in LITERAL.finditer(masked)
                  if TREE_READ.search(literals[m.start()])}
    names, declared = [], set()
    for number, line in enumerate(source.splitlines(), 1):
        if number in skipped:
            continue
        found = DECLARATIONS.get((rel, line.strip()))
        if found is not None:
            declared.add(number)
            entries += [tree.entry("fixture", os.path.join(tree.root, p)) for p in found.get("paths", [])]
            names += found.get("env", [])
        elif number in tree_reads:
            reasons.append(f"runtime read {rel}:{number}")
    forms = [f for f in allowed(masked, literals) if masked.count("\n", 0, f[0]) + 1 not in skipped]
    names += [name for _, _, name in forms if name]
    for m in mentions(masked):
        number = masked.count("\n", 0, m.start()) + 1
        if number not in skipped and number not in declared and not any(a <= m.start() < b for a, b, _ in forms):
            reasons.append(f"runtime fs, env, process or path use the scan does not allow {rel}:{number}: "
                           f"{' '.join(m.group().split())}")
    for name in names:
        if name not in ("CARGO_MANIFEST_DIR", "CARGO_WORKSPACE_DIR"):
            value = os.environ.get(name)
            entries.append(f"runtime-env\t{name}\t{'unset' if value is None else '=' + tree.text(value)}")
    return entries, reasons, spawns(masked, literals)


def package_files(tree, packages):
    """Non-ignored files of each package dir under the root, nested package dirs excluded."""
    listed = run(["git", "ls-files", "-co", "--exclude-standard", "-z"], tree.root).split("\0")
    dirs = sorted((d for d in packages.values() if d == tree.root or d.startswith(tree.root + os.sep)),
                  key=len, reverse=True)
    owner_of_dir = {d: [p for p, pd in packages.items() if pd == d] for d in dirs}
    files = {p: [] for p in packages}
    for rel in filter(None, listed):
        path = os.path.join(tree.root, rel)
        for d in dirs:
            if path.startswith(d + os.sep):
                for p in owner_of_dir[d]:
                    files[p].append(path)
                break
    return files


def closure(resolve, package):
    nodes = {n["id"]: n for n in resolve["nodes"]}
    seen, stack = {package}, [d["pkg"] for d in nodes[package]["deps"]]
    while stack:
        p = stack.pop()
        if p in seen:
            continue
        seen.add(p)
        stack += [d["pkg"] for d in nodes[p]["deps"] if any(k["kind"] in (None, "build") for k in d["dep_kinds"])]
    return seen


def main():
    args = sys.argv[1:]
    meta = json.loads(run(["cargo", "metadata", "--format-version", "1", "--all-features"], os.getcwd()))
    tree = Tree(meta["workspace_root"], meta["target_directory"])
    if os.environ.get("CARGO_BUILD_BUILD_DIR"):
        sys.exit("test-input-key: CARGO_BUILD_BUILD_DIR is set; keys need the build dir inside the target dir")
    messages = run(["cargo", "test", "--no-run", "--message-format=json-render-diagnostics", *args], tree.root)
    packages = {p["id"]: os.path.realpath(os.path.dirname(p["manifest_path"])) for p in meta["packages"]}
    names = {p["id"]: p["name"] for p in meta["packages"]}

    units, binaries, scripts = {}, [], {}
    for line in messages.splitlines():
        m = json.loads(line)
        if m["reason"] == "compiler-artifact":
            dep_info = dep_info_path(m["filenames"][0])
            if m["profile"]["test"]:
                binaries.append((binary_id(names[m["package_id"]], m["target"]), m["package_id"], dep_info))
            else:
                units.setdefault(m["package_id"], []).append((dep_info, set(m["target"]["kind"]), m["target"]["name"]))
        elif m["reason"] == "build-script-executed":
            scripts.setdefault(m["package_id"], []).append(build_script_output(m["out_dir"]))
        elif m["reason"] == "build-finished" and not m["success"]:
            sys.exit("test-input-key: cargo test --no-run failed")

    ids = [b[0] for b in binaries]
    duplicates = sorted({i for i in ids if ids.count(i) > 1})
    if duplicates:
        sys.exit(f"test-input-key: two test binaries share the id {duplicates}")

    spawnable = {}
    for p, found in units.items():
        for dep_info, kinds, name in found:
            for kind in {"bin", "example"} & kinds:
                spawnable[(kind, name)] = None if (kind, name) in spawnable else (p, dep_info)

    def checked_closure(package):
        """(package closure, always-run reasons): every walk over a closure takes it from here."""
        members, reasons = closure(meta["resolve"], package), []
        for p in members:
            if not packages[p].startswith(tree.root + os.sep) and packages[p] != tree.root \
                    and names[p] not in PURE_CRATES:
                reasons.append(f"third-party crate {names[p]} is not on PURE_CRATES")
        return members, reasons

    def linked_sources(package, dep_info):
        """(files, always-run reasons) of a spawned target: the files of its dep-info and of the workspace lib units
        of its package closure, which is what is compiled into it."""
        spawned, reasons = checked_closure(package)
        files = set(parse_dep_info(dep_info, tree.root)[0])
        for p in spawned:
            files.update(*(parse_dep_info(d, tree.root)[0] for d, kinds, _ in units.get(p, []) if kinds & LIB_KINDS))
        return files, reasons

    common = global_entries(tree, args)
    files_of = package_files(tree, packages)
    lines = []
    for target, package, own_dep_info in sorted(binaries):
        members, reasons = checked_closure(package)
        entries, sources, own_sources = list(common), set(), set()
        for p in sorted(members):
            for dep_info, kinds, _ in [(own_dep_info, set(), None)] * (p == package) + units.get(p, []):
                files, env = parse_dep_info(dep_info, tree.root)
                if dep_info == own_dep_info or kinds & LIB_KINDS:
                    sources |= files
                if dep_info == own_dep_info:
                    own_sources |= files
                entries += [tree.entry("dep-info", f) for f in files]
                entries += [f"compile-env\t{k}\t{'unset' if v is None else '=' + tree.text(v)}" for k, v in env.items()]
            entries += [tree.entry("package", f) for f in files_of[p]]
            for output in scripts.get(p, []):
                with open(output) as fh:
                    for line in fh:
                        key, _, value = line.strip().removeprefix("cargo::").removeprefix("cargo:").partition("=")
                        if key == "rerun-if-changed":
                            entries.append(tree.entry("build-input", os.path.normpath(os.path.join(packages[p], value))))
                        elif key == "rerun-if-env-changed":
                            v = os.environ.get(value)
                            entries.append(f"build-env\t{value}\t{'unset' if v is None else '=' + tree.text(v)}")
        scanned, todo = set(), sorted(sources)
        while todo:
            f = todo.pop()
            if f in scanned or not (f.startswith(tree.root + os.sep) and f.endswith(".rs")):
                continue
            scanned.add(f)
            rel = os.path.relpath(f, tree.root)
            more, why, spawned_targets = runtime_entries(tree, rel, f in own_sources)
            entries += more
            reasons += why
            for kind, name, number in spawned_targets:
                found = spawnable.get((kind, name))
                if found is None:
                    reasons.append(f"spawn of a {kind} the scan cannot name {rel}:{number}")
                else:
                    spawned, why = linked_sources(*found)
                    reasons += why
                    entries += [tree.entry("dep-info", g) for g in spawned]
                    todo += sorted(spawned)
        if reasons:
            lines.append(f"{target} always-run {'; '.join(sorted(set(reasons)))}")
        else:
            lines.append(f"{target} {hashlib.sha256(chr(10).join(sorted(set(entries))).encode()).hexdigest()}")
    # A failing check stops the command before it prints any line.
    for line in lines:
        print(line)


if __name__ == "__main__":
    main()
