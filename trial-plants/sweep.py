"""sweep.py: one build, one control of all tests, then each planted fault only with the tests that reach its place, until its first own red.
pairs.tsv: core or judge TAB fault TAB test name patterns that were red with it before (they run first); its line number is the number of the fault.
Lines: FAULT <name> RED <test> | NORED hits <n>, <k> tests | NOHIT | LIMIT <why>. Round 1 gives each fault BUDGET[0] seconds of tests, round 2 only the LIMIT ones BUDGET[1].
A red counts when the control was green, the fault was hit, and the same test is green without the fault right after it.
Results and control stay in target/sweep-<commit or text>: a second start goes on with the faults that have no line there.
The random cases have one seed, SWEEP_SEED (1): a place that only other cases reach is NOHIT here.
SWEEP_FROM=<number>: begin at this fault. SWEEP_ONLY="<fault> ...": only these, and the control only with their patterns and SWEEP_ALSO=<pattern>."""
import collections, concurrent.futures as cf, hashlib, json, os, pathlib, re, signal, subprocess, sys, tempfile, threading, time

BUDGET = [int(n) for n in os.environ.get("SWEEP_BUDGET", "120 1200").split()]
AT_ONCE = int(os.environ.get("SWEEP_AT_ONCE", "7"))
SEED = os.environ.get("SWEEP_SEED", "1")
only, also = os.environ.get("SWEEP_ONLY", "").split(), os.environ.get("SWEEP_ALSO", "")
root = pathlib.Path.cwd()
crate = root / "crates/holon-file-sync"
faults = [l.split("\t") for l in (root / "trial-plants/pairs.tsv").read_text().splitlines()]
faults = [(n, kind, name, pats) for n, (kind, name, *pats) in enumerate(faults, 1)]
numbers = {name: n for n, _, name, _ in faults}
assert len(numbers) == len(faults) and not [f for f in only if f not in numbers]

text = hashlib.sha1()
for f in sorted([*(crate / "src").rglob("*.rs"), *(crate / "tests").rglob("*.rs"), root / "trial-plants/pairs.tsv", root / "trial-plants/sweep.py"]): text.update(f.read_bytes())
keep = root / "target" / f"sweep-{text.hexdigest()[:12]}-{SEED}{'-only' if only else ''}"
tmp = keep / "tmp"; tmp.mkdir(parents=True, exist_ok=True)

options = ["--config", "profile.test.package.planted-faults.opt-level=2"]
for c in ("holon-file-sync", "holon-net", "petri-net", "holon-org-format", "holon-api"):
    options += ["--config", f"profile.test.package.{c}.opt-level=2", "--config", f"profile.dev.package.{c}.opt-level=2"]
alone = [*options, "-p", "holon-file-sync"]
canonical = [*options, "--workspace", "--features", "holon-integration-tests/pbt,holon-integration-tests/web-arm,holon-gpui/pbt"]
begin = time.time()
shape = alone
with open(keep / "build.log", "w") as log: code = subprocess.run(["cargo", "nextest", "run", *alone, "--no-run"], stdout=log, stderr=log).returncode
said = (keep / "build.log").read_text(errors="replace")
print(said[-3000:], flush=True)
if code and re.search(r"could not compile `branches`", said):
    print("BUILD the crate alone fails in `branches`: the canonical shape", flush=True)
    shape = canonical
    code = subprocess.run(["cargo", "nextest", "run", *canonical, "--no-run"]).returncode
if code: sys.exit(code)
listed = subprocess.run(["cargo", "nextest", "list", *shape, "--list-type", "binaries-only", "--message-format", "json"], stdout=subprocess.PIPE, check=True).stdout
exe = {b["kind"]: b["binary-path"] for b in json.loads(listed)["rust-binaries"].values() if b["binary-id"].split("::")[0] == "holon-file-sync"}
assert exe.keys() == {"lib", "test"}, exe
def names(kind, *more): return re.findall(r"^(\S+): test$", subprocess.run([exe[kind], "--list", *more], stdout=subprocess.PIPE, text=True, check=True).stdout, re.M)
home = {t: k for k in exe for t in names(k)}
for k in exe:
    for t in names(k, "--ignored"): del home[t]
print(f"BUILD {time.time() - begin:.0f} s, {len(home)} tests, {len(faults)} faults, {AT_ONCE} at the same time", flush=True)

def run(test, limit, fault=None, reach=None):
    """(PASS, FAIL or LIMIT, seconds, whether the fault was hit, the first panic)"""
    env = {k: v for k, v in os.environ.items() if not k.startswith(("HOLON_PLANTED_FAULT", "PLANTED_REACH", "RANDOM_SEED", "PROPTEST_"))}
    env |= {"TMPDIR": str(tmp), "RANDOM_SEED": SEED}
    hits = pathlib.Path(tempfile.mktemp(dir=tmp))
    if fault: env |= {"HOLON_PLANTED_FAULT": "holon-file-sync::" + fault, "HOLON_PLANTED_FAULT_HITS": str(hits)}
    if reach: env["PLANTED_REACH"] = str(reach)
    t0 = time.time()
    with tempfile.TemporaryFile("w+", errors="replace", dir=tmp) as log:
        job = subprocess.Popen([exe[home[test]], "--exact", test, "--nocapture"], cwd=crate, env=env, stdout=log, stderr=log, start_new_session=True)
        try: code = job.wait(limit)
        except subprocess.TimeoutExpired:
            os.killpg(job.pid, signal.SIGKILL); job.wait(); code = None
        log.seek(0); text = log.read()
    assert code is None or "running 1 test" in text, f"{test}: not one test ran\n{text[-1000:]}"
    hit = hits.exists() and hits.stat().st_size > 0
    hits.unlink(missing_ok=True)
    why = re.search(r"panicked at (.*\n.*)", text)
    return "LIMIT" if code is None else "PASS" if code == 0 else "FAIL", time.time() - t0, hit, why[1].replace("\n", " ")[:240] if why else ""

def control_of(test):
    reach = pathlib.Path(tempfile.mktemp(dir=tmp))
    end, seconds, _, why = run(test, 1800, reach=reach)
    places = sorted({n.removeprefix("holon-file-sync::") for n in reach.read_text().split()}) if reach.exists() else []
    reach.unlink(missing_ok=True)
    return end, seconds, places, why

saved = keep / "control.json"
todo = [f for f in faults if not only or f[2] in only]
tests = sorted(home)
if only:
    wanted = re.compile("|".join(f"(?:{p})" for p in [*(p for f in todo for p in f[3]), *([also] if also else [])]))
    tests = [t for t in tests if wanted.search(t)]
begin = time.time()
if saved.exists(): control = json.loads(saved.read_text())
else:
    with cf.ThreadPoolExecutor(AT_ONCE) as pool: control = dict(zip(tests, pool.map(control_of, tests)))
    saved.write_text(json.dumps(control))
for t, (end, seconds, _, why) in control.items():
    if end != "PASS": print(f"CONTROL {end} {seconds:.0f} s {t} | {why}")
reds = {t for t, c in control.items() if c[0] != "PASS"}
print(f"CONTROL {len(control)} tests, {len(reds)} not green, {sum(c[1] for c in control.values()):.0f} s of tests in {time.time() - begin:.0f} s", flush=True)
reached = collections.defaultdict(list)
for t, c in control.items():
    for place in c[2]: reached[place].append(t)

cost = [min(BUDGET[0], sum(control[t][1] for t in reached[f[2]] if t not in reds)) for f in todo]
print(f"PLACES {len(todo)} faults, {sum(not reached[f[2]] for f in todo)} not reached; round 1 takes at most {sum(cost) / AT_ONCE / 60:.0f} minutes, when no test is red", flush=True)
results = keep / "results.txt"
def read_results(): return {l.split(" ")[1]: l for l in results.read_text().splitlines() if l.startswith("FAULT ")} if results.exists() else {}
say, count, since = threading.Lock(), collections.Counter(), time.time()
def told(name, verdict, more=()):
    with say:
        with open(results, "a") as f: f.write(f"FAULT {name} {verdict}\n")
        print("\n".join([f"FAULT {name} {verdict}", *more]), flush=True)
        done.add(name); count[verdict.split(" ")[0]] += 1
        if sum(count.values()) % 50 == 0: summary()
def summary():
    last = next((f[0] - 1 for f in todo if f[2] not in done), todo[-1][0])
    print(f"SUMMARY {time.strftime('%H:%M:%S')} {sum(count.values())} in {time.time() - since:.0f} s, all up to number {last} of {len(faults)} are finished: " + ", ".join(f"{n} {k}" for k, n in sorted(count.items())), flush=True)

def sweep(fault, budget):
    _, _, name, pats = fault
    mine = [t for t in reached[name] if t not in reds]
    blind = len(reached[name]) - len(mine)
    if not reached[name]: return told(name, "NOHIT")
    first = lambda t: next((i for i, p in enumerate(pats) if re.search(p, t)), len(pats))
    mine.sort(key=lambda t: (first(t), control[t][1]))
    left, ran, hits, hangs, more = budget, 0, 0, [], []
    for t in mine:
        usual = control[t][1]
        # The first test always runs, also when it alone is longer than the budget.
        if ran and usual > left: continue
        end, seconds, hit, why = run(t, max(10, 3 * usual), name)
        left -= seconds; ran += 1; hits += hit
        if end == "LIMIT": hangs.append(t)
        if end == "FAIL" and hit:
            if run(t, max(10, 3 * usual))[0] == "PASS": return told(name, f"RED {t}", [*more, f"  why {why}"])
            more.append(f"  UNSTEADY, red without the fault too: {t}")
    also_red = f", {blind} more are red in the control" if blind else ""
    if hangs: told(name, f"LIMIT no end in {hangs[0]}, {ran} of {len(mine)} tests ran{also_red}", more)
    elif ran < len(mine): told(name, f"LIMIT {budget} s, {ran} of {len(mine)} tests ran, hits {hits}{also_red}", more)
    else: told(name, f"NORED hits {hits}, {ran} tests{also_red}", more)

todo = [f for f in todo if f[0] >= int(os.environ.get("SWEEP_FROM", "1"))]
for turn, budget in enumerate(BUDGET):
    before = read_results()
    # LIMIT <n> s: the budget was too small; a test without an end is no reason for a second turn.
    open_ = [f for f in todo if f[2] not in before or turn and re.search(rf" LIMIT (?!{budget} )\d+ s,", before[f[2]])]
    done = set(before) - {f[2] for f in open_}
    count.clear(); since = time.time()
    print(f"ROUND {turn + 1}: {len(open_)} faults, {budget} s of tests for each", flush=True)
    if not open_: continue
    with cf.ThreadPoolExecutor(AT_ONCE) as pool: list(pool.map(lambda f: sweep(f, budget), open_))
    summary()
last = read_results()
ends = collections.Counter(last[f[2]].split(" ")[2] for f in todo)
print("END " + ", ".join(f"{n} {k}" for k, n in sorted(ends.items())))
for f in todo:
    if " RED " not in last[f[2]]: print(f"OPEN {f[1]} {last[f[2]]}")
