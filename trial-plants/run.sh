#!/usr/bin/env bash
# 60 runs of the drawn two-device test on main, four side by side: how often is each red, and which known row covers it?
export CARGO_BUILD_JOBS=8 HOLON_PBT_TIMING=measure HOLON_PERF_BUDGET=1
F="--workspace --features holon-integration-tests/pbt,holon-integration-tests/web-arm,holon-gpui/pbt"
echo "CELL build START $(date -u +%T)"
cargo test --locked $F --test integration --no-run > /tmp/two-build.log 2>&1; rc=$?; echo "CELL build EXIT $rc $(date -u +%T)"; tail -2 /tmp/two-build.log
[ $rc = 0 ] || exit 3
rm -rf /tmp/two; mkdir -p /tmp/two
one() { k=$1; timeout 900 cargo test --locked $F --test integration two_instance_composed_pbt::two_instance_composed_pbt -- --exact --nocapture > /tmp/two/$k.log 2>&1; rc=$?
  echo "RUN $k exit $rc $(date -u +%T)"; }
export -f one; export F
echo "CELL runs START $(date -u +%T)"
seq 1 60 | xargs -P 4 -I@ bash -c 'one @'
echo "CELL runs EXIT 0 $(date -u +%T)"
green=0; red=0
for k in $(seq 1 60); do
  if grep -aq 'test result: ok. 1 passed' /tmp/two/$k.log; then green=$((green+1)); else red=$((red+1)); echo "== RED $k"
    bash scripts/keystone-known-reds.sh /tmp/two/$k.log 2>&1 | grep -aE '^WARN known-red|NOVEL|^ +[0-9]+ |TIMEOUT' | cut -c1-900; fi
done
echo "TALLY green $green red $red sum $((green+red)) of 60"
