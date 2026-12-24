#!/usr/bin/env python3
"""Which steps of an earlier landing gate scripts/gate-integrate.sh keeps, repeats in part or runs again.

Each case is a throw-away jj repo: a line of commits, and for each track step the rows, job logs and attestation
records that earlier gates left. The real gate script then runs on the last commit inside the real
with-build-slot.sh, with `just` and `cargo` stubbed: each stub call records which step ran and on which test ids.
The cargo stub prints one PASS line per selected module that exists.

Oracle, over the path -> content maps of the model and tables of its own: a step is kept or narrowed only from its
newest full row on the tip, or on an ancestor in the same gate that differs in register files only, and only when
it reads none of what differs. The known-reds classifier must see the list of the new tip, and the log and row of
each step taken from another tip name that tip.

A search of the Rust sources checks that the table of reader modules is complete.

Run: `python3 scripts/test-gate-integrate-reuse.py` (CASES=<n>, SEED=<s>, JOBS=<parallel cases>, ONLY=<text in the
case name>, KEEP=1 keeps the scratch folder). The fixed cases run first.
"""
import concurrent.futures
import importlib.util
import json
import os
import random
import re
import tomllib
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent
spec = importlib.util.spec_from_file_location("attestations", HERE / "test-gate-integrate-attestations.py")
harness = importlib.util.module_from_spec(spec)
spec.loader.exec_module(harness)
sh, run_gate, SCRATCH = harness.sh, harness.run_gate, harness.SCRATCH

LIST = "docs/Testing/KeystoneKnownReds.md"
EVIDENCE = "docs/Testing/known-red-evidence/"
MAP = "docs/Architecture/FeatureMap.md"
COMMIT = "the commit id"
REGISTER = {LIST, EVIDENCE, MAP}

READS = {
    "hand-authored": {LIST}, "timing-gate-build": {COMMIT}, "gate-arch": REGISTER, "projector-lag-lock": set(),
    "check-dioxus-web-wasm": set(), "check-worker-wasm": set(), "arch-validate": set(), "featuremap": REGISTER,
    "guests-verify": set(), "extra-nextest": REGISTER, "windowed-gate": {LIST}, "keystone-smoke": {LIST},
    "check-release-shape": set(), "check-frontend-wasm": set(), "loro-suite": set(), "analyze-arch": set(),
    "keystone-tour": {LIST}, "test-blit-linuxfb-armv7": set(),
}
RECIPE = {"cargo-free-checks": "featuremap", "pbt": "keystone-smoke", "keystone-smoke-shape": "keystone-smoke"}
JUDGES_BY_LIST = {"hand-authored", "extra-nextest", "windowed-gate"}
INTEGRATION = "holon-integration-tests::integration"
READER_MODULES = {
    "holon-integration-tests pbt::known_reds::": {LIST},
    f"{INTEGRATION} dense_patch_engine_exact::": {LIST},
    f"{INTEGRATION} slot_convergence_pbt::": {LIST},
    f"{INTEGRATION} boot_suite::share_mount_boot_writeback::": {LIST},
    f"{INTEGRATION} keystone_tour::": {LIST},
    f"{INTEGRATION} catalog_suite::invariant_doc_links::": REGISTER,
}
FAILED = {
    "hand-authored": ["case-one", "case-two"],
    "extra-nextest": ["holon::main a::b", "holon-loro c::d"],
    "windowed-gate": ["unit_one", "unit_two"],
    "keystone-smoke": ["test general::one"],
    "keystone-tour": [f"{INTEGRATION} keystone_tour::one"],
}

RECORDS = {"keystone-smoke": ["claimed/StructuralKeyBurst", "claimed/DeliverBlockContent"],
           "projector-lag-lock": ["attested/StructuralKeyBurst"], "windowed-gate": ["attested/DeliverBlockContent"]}

STUB = f"""#!/usr/bin/env python3
import json, os, re, sys
RECORDS = {RECORDS}
""" + r"""tool, argv = os.path.basename(sys.argv[0]), sys.argv[1:]
if "--evaluate" in argv:
    os.execv(os.environ["REAL_JUST"], ["just", *argv])
ids = os.environ.get("GATE_ONLY_IDS", "").split("\n") if os.environ.get("GATE_ONLY_IDS") else []
if tool == "cargo":
    if argv[:1] != ["nextest"]:
        sys.exit()
    ids = []
    for expr in [argv[i + 1] for i, a in enumerate(argv) if a == "-E"]:
        for clause in expr.split(" | "):
            m = re.fullmatch(r"\(binary_id\(=([^()]+)\) & test\((=([^()]+)|/\^([^()/]+::)/)\)\)", clause)
            assert m, clause
            ids.append(f"{m[1]} {m[3] or m[4]}")
    gone = open(os.path.expanduser("~/gone-module")).read()
    for n, i in enumerate(ids):
        if i != gone:
            print(f"        PASS [   0.012s] ({n + 1}/{len(ids)}) {i}{'tests::t' if i.endswith('::') else ''}")
    call = "extra-nextest"
else:
    call = argv[0]
    if call == "hand-authored":
        ids = [c for c in os.environ.get("HOLON_HAND_AUTHORED_CASE", "").split(",") if c]
    if call == "windowed-gate":
        ids = [u for u in os.environ.get("WINDOWED_GATE_UNITS", "").split("\n") if u]
for record in RECORDS.get(call, []):
    path = os.path.join(os.environ["GATE_ATTEST_DIR"], record)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    open(path, "w").write(os.path.basename(path) + "\n")
open(os.environ["CALLS"], "a").write(json.dumps([call, ids], separators=(",", ":")).replace(" ", "\\u0020") + "\n")
"""
CLASSIFIER = """#!/bin/sh
printf 'classifier list: %s\\n' "$(cat docs/Testing/KeystoneKnownReds.md)"
"""

BASE = {LIST: "rows 0", EVIDENCE + "a/run.log.zst": "e0", MAP: "map 0", "crates/x/src/lib.rs": "code 0",
        "crates/x/tests/t.rs": "test 0", "Cargo.lock": "lock 0", "scripts/tool.sh": "tool 0",
        "docs/Testing/Other.md": "other 0", "docs/Testing/known-red-evidence-notes.md": "notes 0"}
GREEN, KNOWN, RED, BARE = "green", "green with known reds", "red with ids", "red without ids"
SKIPPED, NARROWED, NO_LOG, NO_RECORD, NO_PART = "skipped", "narrowed", "log missing", "record missing", "log part missing"
STATES = [GREEN, KNOWN, RED, BARE, SKIPPED, NARROWED, NO_LOG, NO_RECORD, NO_PART]


def edit(path, content):
    return lambda files: files.update({path: content})


def delete(path):
    return lambda files: files.pop(path)


def move(old, new):
    return lambda files: files.update({new: files.pop(old)})


def register_class(path):
    return path if path in (LIST, MAP) else EVIDENCE if path.startswith(EVIDENCE) else None


def expected(step, rows, tips, contents):
    """`run`, or the (old tip, ids) of the row that counts: no ids = kept."""
    last = len(contents) - 1
    for row in reversed(rows):
        at, state = row["at"], row["state"]
        if state in (SKIPPED, NARROWED) or not isinstance(at, int):
            continue
        old, new = contents[at], contents[last]
        differ = {p for p in old.keys() | new.keys() if old.get(p) != new.get(p)}
        if at != last and (row["gate"] != "same" or any(register_class(p) is None for p in differ)):
            continue
        break
    else:
        return "run"
    if state in (BARE, NO_RECORD) or (state == NO_LOG):
        return "run"
    seen = ({register_class(p) for p in differ} | ({COMMIT} if at != last else set())) & READS[step]
    ids = FAILED[step] if state == RED else []
    if seen:
        if step not in JUDGES_BY_LIST or state in (KNOWN, NO_PART):
            return "run"
        if step == "extra-nextest":
            ids = ids + [m for m, files in READER_MODULES.items() if files & seen]
    return at, sorted(ids)


def job_log(step, state):
    ts = "2026-12-24T05:01:34Z "
    known = {"hand-authored": "hand-authored: pass-with-note (known reds only)",
             "extra-nextest": "extra nextest: pass-with-note (known reds only)"}
    body = [f"windowed-gate: wall=475.5s serial-sum=858.0s PASS=129 KNOWN-RED={4 if state == KNOWN else 0} FLAKY=0 RED=0 HUNG=0"
            if step == "windowed-gate" else known.get(step, "ok") if state == KNOWN else "ok"]
    part = [] if state == NO_PART else [f"== landing [1]: {step} ==", *body]
    return "".join(ts + line + "\n" for line in
                   ["== landing [2]: gate-compile ==", known["hand-authored"], *part, "== landing [99]: other ==",
                    known["extra-nextest"], "windowed-gate: PASS=1 KNOWN-RED=3 FLAKY=0 RED=0 HUNG=0"])


def seed(home, step, k, row, tip):
    job = f"old-{step}-{k}"
    state = row["state"]
    line = {"gate": "gate-new" if row["gate"] == "same" else "gate-other", "cards": "1", "step": 1, "name": step,
            "start": "2026-12-24T00:00:00Z", "end": "2026-12-24T00:00:01Z", "job": job, "tip": tip}
    if state == SKIPPED:
        line.update(skipped=True, reason="reused", reused_from="x", log="x")
    else:
        line.update(exit=12 if state in (RED, BARE) else 0, full=True, reason="full run", cont=True)
        if state == RED:
            line["failed"] = FAILED[step]
        if state == NARROWED:
            line["only"] = ["some id"]
    if state != NO_LOG:
        (home / "jobs" / f"{job}.log").write_text(job_log(step, state))
    if state != NO_RECORD:
        record = home / ".cache/holon-build/gate-attest" / job / step
        record.mkdir(parents=True)
        for kind in RECORDS.get(step, []):
            (record / kind).parent.mkdir(exist_ok=True)
            (record / kind).write_text(Path(kind).name + "\n")
    return line


def build(repo, commits):
    """The tips and the file maps of BASE and each commit after it, and a sibling of the last one."""
    repo.mkdir()
    sh(repo, "jj", "git", "init", "--quiet")
    fixed = {".gitignore": "target/\n", "scripts/check-target-leftovers.sh": "#!/bin/sh\n",
             "scripts/keystone-known-reds.sh": CLASSIFIER}
    files, on_disk, contents, tips = dict(BASE), {}, [], []

    def commit():
        want = {**fixed, **files}
        for p in on_disk.keys() - want.keys():
            (repo / p).unlink()
        for p, c in want.items():
            if on_disk.get(p) != c:
                (repo / p).parent.mkdir(parents=True, exist_ok=True)
                (repo / p).write_text(c)
                (repo / p).chmod(0o755 if p.startswith("scripts/") else 0o644)
        on_disk.clear()
        on_disk.update(want)
        sh(repo, "jj", "commit", "--quiet", "-m", f"commit {len(tips)}")
        return sh(repo, "jj", "log", "-r", "@-", "--no-graph", "-T", "commit_id").strip()

    for ops in [[], *commits]:
        for op in ops:
            op(files)
        contents.append(dict(files))
        tips.append(commit())
    sh(repo, "jj", "new", "--quiet", tips[-2])
    (repo / LIST).write_text("rows of a sibling")
    sh(repo, "jj", "commit", "--quiet", "-m", "sibling")
    sibling = sh(repo, "jj", "log", "-r", "@-", "--no-graph", "-T", "commit_id").strip()
    sh(repo, "jj", "new", "--quiet", tips[-1])
    return tips, contents, sibling


def check(n, case):
    name, commits, rows, gone = case["name"], case["commits"], case["rows"], case.get("gone", "")
    home = SCRATCH / f"case{n}"
    skills = home / ".claude/skills"
    (skills / "orchestrator").mkdir(parents=True)
    (skills / "orchestrator/scripts").symlink_to(harness.ORCH)
    (skills / "gh-kanban").symlink_to(harness.ORCH.parent.parent / "gh-kanban")
    (home / ".cache/holon-build").mkdir(parents=True)
    (home / "jobs").mkdir()
    stubs = home / "stubs"
    stubs.mkdir()
    for tool in ("just", "cargo"):
        (stubs / tool).write_text(STUB)
        (stubs / tool).chmod(0o755)
    repo = home / "repo"
    tips, contents, sibling = build(repo, commits)
    where = {"sibling": sibling, "unknown": "0123456789abcdef" * 2 + "01234567", "short": tips[-1][:12]}
    lines = [seed(home, step, k, row, where.get(row["at"]) or tips[row["at"]])
             for step in READS for k, row in enumerate(rows[step])]
    log = home / ".cache/holon-build/gate-steps.jsonl"
    log.write_text("".join(json.dumps(r) + "\n" for r in lines))
    (home / "gone-module").write_text(gone)

    rc, calls, out = run_gate(home, repo, stubs, tips[-1], "new", {"claims": True, "attesters": []}, full=False)
    text = re.sub(r"(?m)^\d{4}-\d\d-\d\dT[\d:]+Z ", "", out.read_text())
    assert "step reuse: on" in text, f"{name}: the gate did not reach its tracks, exit {rc}: {out}"
    ran = {}
    for call in calls:
        call, ids = json.loads(call)
        ran.setdefault(RECIPE.get(call, call), []).extend(ids)
    new = [json.loads(r) for r in log.read_text().splitlines()[len(lines):]]
    parts = dict(re.findall(r"(?ms)^== landing \[\d+\]: (\S+)(?: reused)? ==\n(.*?)(?=^== |\Z)", text))
    bad = []
    for step in READS:
        want = expected(step, rows[step], tips, contents)
        got = "run" if step in ran and not ran[step] else sorted(ran[step]) if step in ran else "kept"
        want_got = want if want == "run" else want[1] or "kept"
        if got != want_got:
            bad.append(f"{step}: {rows[step]}: expected {want_got}, got {got}")
            continue
        taken = [r for r in new if r["name"] == step and r.get("skipped")]
        if want == "run":
            if taken:
                bad.append(f"{step}: ran in full and has a skipped row {taken}")
            continue
        old = tips[want[0]]
        other = old != tips[-1]
        if got == "kept" or other:
            if len(taken) != 1 or not taken[0]["reused_from"].startswith(f"old-{step}-") or taken[0]["tip"] != tips[-1] \
                    or taken[0].get("from_tip") != (old if other else None) \
                    or taken[0]["reason"] != ("reused" if got == "kept" else "narrowed"):
                bad.append(f"{step}: {got} from {old}: wrong rows {taken}")
        elif taken:
            bad.append(f"{step}: narrowed on its own tip and has a skipped row {taken}")
        if got == "kept" and f"\nreused {taken[0]['reused_from'] if taken else '?'} " not in "\n" + parts.get(step, ""):
            bad.append(f"{step}: its log part names no job: {parts.get(step)!r}")
        if other and got == "kept" and old not in parts.get(step, ""):
            bad.append(f"{step}: its log part does not name the tip {old}: {parts.get(step)!r}")
        if other and got != "kept" and not re.search(rf"(?m)^reuse: {step} .*{old}", text):
            bad.append(f"{step}: the log does not name the tip {old} of the narrowed run")
    for step in ("hand-authored", "extra-nextest"):
        if step in ran and f"classifier list: {contents[-1][LIST]}\n" not in parts.get(step, "") and not gone:
            bad.append(f"{step}: the classifier did not read the list of the new tip: {parts.get(step)!r}")
    if gone:
        if rc == 0 or not re.search(rf"extra-nextest.*{re.escape(gone)}", text):
            bad.append(f"a module without a test: exit {rc}, and no line of extra-nextest names {gone}")
    elif rc != 0:
        bad.append(f"every step is green or kept, but the gate exits {rc}")
    return [f"{name}: {b} ({out})" for b in bad]


def row(at, state=GREEN, gate="same"):
    return {"at": at, "state": state, "gate": gate}


def every(*rows):
    return {step: [r if r["state"] != RED or step in FAILED else {**r, "state": BARE} for r in rows] for step in READS}


ROWS_CHANGE = [edit(LIST, "rows 1"), edit(EVIDENCE + "b/run.log.zst", "e1"), edit(MAP, "map 1")]
# commit 1 changes code; then all register files, evidence and map, the map only, and nothing.
LINE = [[edit("crates/x/src/lib.rs", "code 1")], [edit(LIST, "rows 1")], [edit(EVIDENCE + "b/run.log.zst", "e1")],
        [edit(MAP, "map 1")], []]
AFTER_CODE, TIP = 1, 5


def evidence(name, logs):
    return [edit(f"{EVIDENCE}{name}/{log}.log.zst", log) for log in logs]


NEW_ROW, NEW_MAP = edit(LIST, "rows 1"), edit(MAP, "map 1")
PAIRS = {
    "#2180": [NEW_MAP, NEW_ROW, *evidence("quarantine-named-table-row-missing-after-remedy", ["main-series"]),
              *evidence("refused-file-corrected-line-lost-load", ["full-run-lines", "gate-rerun-excerpt"]),
              *evidence("split-doc-root-setup-org-sync-under-load", ["main-series"])],
    "#911 first": [NEW_MAP, NEW_ROW, *evidence("shutdown-orphans-late-file-event", ["main-series-mac"]),
                   edit("scripts/test-lane-check-map.py", "changed")],
    "#911 second": [NEW_ROW, *evidence("shutdown-orphans-late-file-event", ["main-nextest-mac"])],
    "#1796": [NEW_MAP, NEW_ROW,
              *evidence("typed-text-gone-after-focus-move-under-load", ["gate-nextest-mac", "main-series-linux"])],
    "#1689": [edit(f"scripts/{s}", "changed") for s in
              ("check-compile-shape.py", "check-gate-scripts.sh", "gate-timing.sh", "shims/cargo",
               "test-check-compile-shape.py")],
}


def fixed_cases():
    cases = [{"name": f"green row at commit {at}", "commits": LINE, "rows": every(row(at))} for at in range(TIP + 1)]
    cases += [{"name": f"{state} row before the register change", "commits": LINE, "rows": every(row(AFTER_CODE, state))}
              for state in STATES[1:]]
    cases += [{"name": f"{state} row on the tip", "commits": LINE, "rows": every(row(TIP, state))}
              for state in (KNOWN, RED, NO_LOG)]
    cases += [{"name": f"row on a tip that does not count: {r}", "commits": LINE, "rows": every(r)}
              for r in (row("sibling"), row("unknown"), row("short"), row(AFTER_CODE, gate="other"), row(TIP, gate="other"))]
    cases += [
        {"name": "newer row in full before an older one", "commits": LINE, "rows": every(row(AFTER_CODE), row(2, RED))},
        {"name": "newest row skipped, older one counts", "commits": LINE, "rows": every(row(2, RED), row(3, SKIPPED), row(4, NARROWED))},
        {"name": "newest row before the code change, older one counts", "commits": LINE, "rows": every(row(3), row(0))},
        {"name": "code renamed into the evidence folder", "commits": [[move("crates/x/src/lib.rs", EVIDENCE + "lib.rs")]], "rows": every(row(0))},
        {"name": "evidence renamed to code", "commits": [[move(EVIDENCE + "a/run.log.zst", "crates/x/src/new.rs")]], "rows": every(row(0))},
        {"name": "evidence deleted", "commits": [[delete(EVIDENCE + "a/run.log.zst")]], "rows": every(row(0))},
        {"name": "another docs file", "commits": [[edit("docs/Testing/Other.md", "other 1")]], "rows": every(row(0))},
        {"name": "a file whose name starts as the evidence folder", "commits": [[edit("docs/Testing/known-red-evidence-notes.md", "n1")]], "rows": every(row(0))},
        {"name": "code changed and changed back", "commits": [LINE[0], [edit("crates/x/src/lib.rs", "code 0"), NEW_ROW]], "rows": every(row(0))},
        {"name": "a reader module without a test", "commits": [ROWS_CHANGE], "rows": every(row(0)),
         "gone": f"{INTEGRATION} slot_convergence_pbt::"},
    ]
    cases += [{"name": f"pair of {k}: {state}", "commits": [ops], "rows": every(row(0, state))}
              for k, ops in PAIRS.items() for state in (RED,)]
    return cases


def drawn_case(rng, n):
    paths = [*BASE, EVIDENCE + "new/run.log.zst", "crates/x/src/new.rs"]
    commits, files = [], dict(BASE)
    for c in range(rng.randint(1, 3)):
        ops = []
        for o in range(rng.randint(0, 3)):
            # Register files are drawn more often, else nearly each case only runs everything again.
            path = rng.choice(paths if rng.random() < 0.25 else [LIST, MAP, EVIDENCE + "a/run.log.zst", EVIDENCE + "new/run.log.zst"])
            kind = rng.choice(["edit", "edit", "edit", "delete", "move"])
            if kind == "edit" or path not in files or path == LIST:
                op = edit(path, f"draw {c} {o}")
            elif kind == "delete":
                op = delete(path)
            else:
                op = move(path, rng.choice([EVIDENCE, "crates/x/src/"]) + f"moved-{c}-{o}")
            op(files)
            ops.append(op)
        commits.append(ops)
    rows = {step: [] for step in READS}
    for step in READS:
        for _ in range(rng.randint(0, 3)):
            at = rng.choice([*range(len(commits) + 1), *range(len(commits) + 1), "sibling", "unknown"])
            state = rng.choice([s for s in STATES if s != RED or step in FAILED])
            rows[step].append(row(at, state, rng.choice(["same", "same", "same", "other"])))
    return {"name": f"drawn {n}", "commits": commits, "rows": rows}


def reader_modules_in_the_sources():
    """The test modules that load the list or name a register file, without those extra-nextest never runs."""
    profile = tomllib.loads((REPO / ".config/nextest.toml").read_text())["profile"]["load-tolerant"]["default-filter"]
    left_out = set(re.findall(rf"binary_id\({INTEGRATION}\) & test\(/\^(\w+)::/\)", profile.rsplit("& not (", 1)[1]))
    names = re.compile(r"\bKnownReds\b|KeystoneKnownReds|known-red-evidence|FeatureMap\.md|join\(\"docs\"\)")
    found = set()
    for path in sorted([*REPO.glob("crates/**/*.rs"), *REPO.glob("frontends/**/*.rs")]):
        parts = path.relative_to(REPO).parts
        if "target" in parts:
            continue
        text = path.read_text()
        code = "\n".join(l for l in text.splitlines() if not l.lstrip().startswith("//"))
        if not names.search(code):
            continue
        folder = "tests" if "tests" in parts else "src"
        i = parts.index(folder)
        module = "::".join(parts[i + 1:]).removesuffix(".rs").removesuffix("::mod")
        tests = re.findall(r"#\[(?:\w+::)?test\b[^\n]*\n((?:\s*#\[[^\n]*\n)*)", code)
        if folder == "tests" and (module in left_out or tests and all("#[ignore" in t for t in tests)):
            continue
        found.add(f"{'/'.join(parts[1:i])}{'::integration' if folder == 'tests' else ''} {module}::")
    return found


def main():
    found = reader_modules_in_the_sources()
    assert found == READER_MODULES.keys(), \
        f"the sources and the table of reader modules differ: only in the sources {sorted(found - READER_MODULES.keys())}, " \
        f"only in the table {sorted(READER_MODULES.keys() - found)}"
    steps = sh(REPO, "bash", str(harness.INTEGRATE), "--steps").split()
    assert set(steps) - {"fmt", "deny", "machete", "gate-compile"} == READS.keys(), "a track step is missing in the table of this test"

    seed_ = int(os.environ.get("SEED", random.randrange(1 << 30)))
    print(f"SEED={seed_}")
    rng = random.Random(seed_)
    cases = fixed_cases() + [drawn_case(rng, n) for n in range(int(os.environ.get("CASES", 6)))]
    cases = [c for c in cases if os.environ.get("ONLY", "") in c["name"]]
    with concurrent.futures.ThreadPoolExecutor(int(os.environ.get("JOBS", 6))) as pool:
        bad = [b for wrong in pool.map(check, range(len(cases)), cases) for b in wrong]
    print("\n".join(bad))
    print(f"[gate-integrate-reuse] {'FAIL' if bad else 'PASS'}: {len(cases)} cases, {len(bad)} wrong, seed {seed_}")
    raise SystemExit(bool(bad))


if __name__ == "__main__":
    main()
