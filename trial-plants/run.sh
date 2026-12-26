#!/usr/bin/env bash
# 160 single draws of the main composed test on main, four side by side, no shrinking: which first reds have no row in the known list?
export CARGO_BUILD_JOBS=8 HOLON_PBT_TIMING=measure HOLON_PERF_BUDGET=1
F="--workspace --features holon-integration-tests/pbt,holon-integration-tests/web-arm,holon-gpui/pbt"
sed -i 's/max_shrink_iters: 200/max_shrink_iters: 0/' crates/holon-integration-tests/tests/general_e2e_composed_pbt.rs
echo "CELL build START $(date -u +%T)"
cargo test --locked $F --test integration --no-run > /tmp/soak-build.log 2>&1; rc=$?; echo "CELL build EXIT $rc $(date -u +%T)"; tail -2 /tmp/soak-build.log
[ $rc = 0 ] || exit 3
rm -rf /tmp/soak; mkdir -p /tmp/soak
one() { k=$1; PROPTEST_CASES=1 timeout 900 cargo test --locked $F --test integration general_e2e_composed_pbt::general_e2e_composed_pbt -- --exact --nocapture > /tmp/soak/$k.log 2>&1; rc=$?
  echo "RUN $k exit $rc $(grep -am1 'keystone seed' /tmp/soak/$k.log) $(date -u +%T)"; }
export -f one; export F
echo "CELL soak START $(date -u +%T)"
seq 1 160 | xargs -P 4 -I@ bash -c 'one @'
echo "CELL soak EXIT 0 $(date -u +%T)"
green=0; red=0
for k in $(seq 1 160); do
  if grep -aq 'test result: ok. 1 passed' /tmp/soak/$k.log; then green=$((green+1)); else red=$((red+1)); echo "== RED $k $(grep -am1 'keystone seed' /tmp/soak/$k.log)"
    bash scripts/keystone-known-reds.sh /tmp/soak/$k.log 2>&1 | grep -aE '^WARN known-red|NOVEL|^ +[0-9]+ |TIMEOUT' | cut -c1-900; fi
done
echo "TALLY green $green red $red sum $((green+red)) of 160"
