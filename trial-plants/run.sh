#!/usr/bin/env bash
# Repeats reds of the 160-draw series on main 178bebdd, one run after the other, never side by side.
export CARGO_BUILD_JOBS=8 HOLON_PBT_TIMING=measure HOLON_PERF_BUDGET=1
F="--workspace --features holon-integration-tests/pbt,holon-integration-tests/web-arm,holon-gpui/pbt"
OUT=/tmp/soak2-$(date -u +%Y%m%dT%H%M%S); mkdir "$OUT" || exit 4
echo "OUT $OUT"; echo "CELL build START $(date -u +%T)"
cargo test --locked $F --test integration --no-run > $OUT/build.log 2>&1; rc=$?; echo "CELL build EXIT $rc $(date -u +%T)"; tail -2 $OUT/build.log
[ $rc = 0 ] || { grep -a -A12 '^error' $OUT/build.log | head -60; exit 3; }
one() { # name, timeout, test
  name=$1; echo "CELL $name START $(date -u +%T)"
  timeout "$2" cargo test --locked $F --test integration "$3" -- --exact --nocapture > $OUT/$name.log 2>&1; rc=$?
  echo "CELL $name EXIT $rc $(date -u +%T) $(grep -am1 'keystone seed' $OUT/$name.log)"
  grep -aE '^test result|^TRIAL (round .* red|TALLY|SLOW|GAVE-UP|TURN)|^\[hand-authored regression\] (PASSED|RED|running)|^reconciled composed' $OUT/$name.log | cut -c1-900; }
K=general_e2e_composed_pbt::general_e2e_composed_pbt
PROPTEST_CASES=1 PROPTEST_RNG_SEED=16445970744731919419 one seed55 900 $K
grep -am1 '^TRIAL DRAWN' $OUT/seed55.log | cut -c1-6000
python3 - $OUT <<'P' || exit 5
import json, sys
out = sys.argv[1]
line = next(l for l in open(f"{out}/seed55.log", errors="replace") if l.startswith("TRIAL DRAWN "))
drawn = json.loads(line[len("TRIAL DRAWN "):])
kinds = [next(iter(t)) if isinstance(t, dict) else t for t in drawn]
edits = [i for i, k in enumerate(kinds) if k == "EditDecisionSubtree"]
end = next(i for i in range(edits[1], len(kinds)) if kinds[i] == "UndoLastMutation")
undo = drawn[end]
add = {"EditDecisionSubtree": {"root": "block:kd-1", "edit": {"AddOption": {"id": "kd-first-0-e", "key": "e", "label": "Option e"}}}}
join = {"EditDecisionSubtree": {"root": "block:kd-1", "edit": {"Structural": {"op": "Join", "target": {"Child": {"index": 3}}}}}}
delete = {"EditDecisionSubtree": {"root": "block:kd-1", "edit": {"RemoveOption": {"key": "c"}}}}
steps = {"drawn55": drawn[:end + 1], "add-join-undo": [add, join, undo], "delete-undo": [delete, undo]}
sql = {"storage_adapters": ["Turso"], "sync_adapters": [], "actors": ["MCPServer"]}
loro = {"storage_adapters": ["Loro", "Org", "Turso"], "sync_adapters": [], "actors": ["MCPServer"]}
with open(f"{out}/cases.jsonl", "w") as f:
    for name, transitions in steps.items():
        for store, wiring in (("sql", sql), ("loro", loro)):
            f.write(json.dumps({"name": f"{name}-{store}", "description": "trial",
                "locks": ["inv-blocks-match-ref/block_raw", "inv-blocks-match-ref/matview"],
                "initial_state": {"wiring": wiring}, "transitions": transitions}) + "\n")
P
HOLON_HAND_AUTHORED_SIDECAR=$OUT/cases.jsonl one cases 900 hand_authored_regressions::hand_authored_keystone_regressions
grep -a -A2 'panicked at' $OUT/cases.log | cut -c1-900 | head -60
PROPTEST_CASES=1 PROPTEST_RNG_SEED=16314141149816178452 one seed26 900 $K
PROPTEST_CASES=1 PROPTEST_RNG_SEED=3073449459994129826 one seed35 900 $K
TRIAL_ONLY_EXAMPLE=an-outside-edit-of-another-line-keeps-the-unsaved-in-app-edit TRIAL_ROUNDS=60 one example60 3600 $K
for n in seed55 cases seed26 seed35; do echo "== CLASS $n"; timeout 60 bash scripts/keystone-known-reds.sh $OUT/$n.log 2>&1 | grep -aE 'GREEN|known-red|NOVEL|^ +[0-9]+ ' | cut -c1-600; done
echo "DONE $(date -u +%T)"
