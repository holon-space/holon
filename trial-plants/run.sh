#!/usr/bin/env bash
# Head of each run script on builder-1: build shape, a cp that takes the macOS flag -c, cells with their exit codes.
export CARGO_BUILD_JOBS=8 HOLON_PBT_TIMING=measure HOLON_PERF_BUDGET=1
F="--workspace --features holon-integration-tests/pbt,holon-integration-tests/web-arm,holon-gpui/pbt"
mkdir -p /tmp/lane-bin
printf '%s\n' '#!/bin/bash' 'a=(); for x in "$@"; do [ "$x" = -c ] && x=--reflink=auto; a+=("$x"); done' 'exec /usr/bin/cp "${a[@]}"' > /tmp/lane-bin/cp
chmod +x /tmp/lane-bin/cp; export PATH=/tmp/lane-bin:$PATH
worst=0
cell() { local n=$1 rc; shift; echo "CELL $n START $(date -u +%T)"; "$@" 2>&1; rc=$?; echo "CELL $n EXIT $rc $(date -u +%T)"; [ $rc = 0 ] || worst=1; }
tests() { cell "$1" cargo nextest run --locked $F --no-tests=fail --no-fail-fast "${@:3}" -E "$2"; }
hand() {
  export HOLON_HAND_AUTHORED_SKIP; HOLON_HAND_AUTHORED_SKIP=$(sed -n 's/^ *export HOLON_HAND_AUTHORED_SKIP=${HOLON_HAND_AUTHORED_SKIP-\(.*\)}$/\1/p' justfile); echo "SKIP $HOLON_HAND_AUTHORED_SKIP"
  mkdir -p target/gate-logs; local k f c
  for k in 0 1 2 3; do f="hand_authored_regressions::"; [ $k = 0 ] || f="--exact hand_authored_regressions::hand_authored_keystone_regressions"
    HOLON_HAND_AUTHORED_SHARD=$k/4 cargo test --locked $F --test integration -- --nocapture $f > target/gate-logs/shard-$k.log 2>&1 & eval "p$k=$!"; done
  for k in 0 1 2 3; do eval "wait \$p$k"; c=$?; [ $c = 0 ] || worst=1; echo "CELL hand$k EXIT $c"; grep -aE 'RED case|red case|test result|panicked at|^error|invalid option' target/gate-logs/shard-$k.log | cut -c1-600; done
}
cell build cargo nextest run --locked $F --test integration --no-run
cell list bash -c "cargo nextest list --locked $F --test integration --message-format json --list-type binaries-only > target/reds-bins.json"
cat > target/reds.py <<'PY'
import concurrent.futures, json, os, pathlib, re, statistics, subprocess, sys, time
CASE = "instantiate-template-undo-removes-whole-instantiation"
TEST = "hand_authored_regressions::hand_authored_keystone_regressions"
bins = json.load(open("target/reds-bins.json"))["rust-binaries"]
binary = bins["holon-integration-tests::integration"]["binary-path"]
crate = "crates/holon-integration-tests"
root = pathlib.Path("target/reds"); root.mkdir(exist_ok=True)
def one(i, tag):
    log = root / f"{tag}-{i}.log"; t = time.time()
    with open(log, "w") as f:
        try:
            rc = subprocess.run([binary, "--exact", TEST, "--nocapture"], cwd=crate, stdout=f, stderr=subprocess.STDOUT, timeout=600,
                env={**os.environ, "HOLON_HAND_AUTHORED_CASE": CASE, "HOLON_PERF_BUDGET": "1", "HOLON_PBT_TIMING": "measure",
                     "CARGO_MANIFEST_DIR": os.path.abspath(crate)}).returncode
        except subprocess.TimeoutExpired:
            rc = "TIMEOUT"
    text = log.read_text(errors="replace")
    ran = f'running case "{CASE}"' in text
    res = "green" if rc == 0 and ran and "1 passed" in text else "red" if ran and "1 failed" in text else "neither"
    return i, rc, res, time.time() - t, text
for spec in sys.argv[1:]:
    copies, runs = map(int, spec.split(":"))
    tag = f"{copies}-{time.strftime('%H%M%S')}"
    print(f"=== {tag} start load {os.getloadavg()}", flush=True)
    with concurrent.futures.ThreadPoolExecutor(copies) as ex:
        rs = list(ex.map(lambda i: one(i, tag), range(runs)))
    n = {k: sum(r[2] == k for r in rs) for k in ("green", "red", "neither")}
    print(f"=== {tag} runs {runs} green {n['green']} red {n['red']} neither {n['neither']} median {statistics.median(r[3] for r in rs):.1f} s max {max(r[3] for r in rs):.1f} s load {os.getloadavg()}")
    first = True
    for i, rc, res, d, text in rs:
        L = [re.sub(r"\x1b\[[0-9;]*m", "", l) for l in text.splitlines()]
        died = sum("stream DIED" in l for l in L); quar = sum("QUARANTINING" in l for l in L)
        if res == "green":
            if died or quar: print(f"GREEN-WITH-ERROR {tag}-{i} died {died} quarantine {quar}")
            continue
        print(f"{res.upper()} {tag}-{i} rc {rc} {d:.1f} s died {died} quarantine {quar}")
        for k, l in enumerate(L):
            if "panicked at" in l: print("   ", " // ".join(L[k:k+2])[:2500])
        if first:
            first = False
            s = next((k for k, l in enumerate(L) if "Applying transition 1/" in l), 0)
            print("---- trace of this run"); print("\n".join(l[:1500] for l in L[s:s+120])); print("---- end")
    sys.stdout.flush()
PY
cell alone python3 target/reds.py 8:200 16:200
for round in 1 2 3 4 5; do echo "ROUND $round"; hand; done
exit $worst
