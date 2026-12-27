#!/usr/bin/env bash
# How often does a test of holon-frontend's main binary fail when all run in one process, shuffled, 8 threads? 150 runs.
set -uo pipefail
source scripts/cargo-shape-env.sh lane 2>/dev/null || true
export CARGO_BUILD_JOBS=8
F="--workspace --features holon-integration-tests/pbt,holon-integration-tests/web-arm,holon-gpui/pbt"
cargo test --locked $F --test main --no-run --message-format=json > /tmp/fm.json 2> /tmp/fm.err || { tail -20 /tmp/fm.err; exit 9; }
B=$(python3 -c 'import json
for l in open("/tmp/fm.json"):
    try: d=json.loads(l)
    except ValueError: continue
    if d.get("executable") and d["target"]["name"]=="main" and "holon-frontend" in d["manifest_path"]: print(d["executable"])' | tail -1)
echo "binary $B"; [ -x "$B" ] || exit 9
cd crates/holon-frontend; export INSTA_UPDATE=no; g=0; r=0
for i in 2600618754 $(seq 1 149); do
  if timeout 120 "$B" -Z unstable-options --shuffle-seed "$i" --test-threads 8 --nocapture > /tmp/fm.$i 2>&1; then g=$((g+1)); else rc=$?; r=$((r+1)); echo "RED seed $i exit $rc: $(sed -n '/^failures:$/,$p' /tmp/fm.$i | grep '^    [a-z_0-9]*::' | sort -u | tr '\n' ' ')"; [ $r -le 5 ] && grep -aE -A3 'panicked at|shown: ' /tmp/fm.$i | grep -aE -A3 'panic_record' | cut -c1-500 | head -20; fi
done
echo "SUM green $g red $r of 150"; [ $((g+r)) = 150 ]
