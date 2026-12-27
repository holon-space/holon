#!/usr/bin/env bash
# What does taking in one more made-up recipe read, write and cost at 100 and at 400 recipes? One after the other, three runs each.
export CARGO_BUILD_JOBS=8 HOLON_PBT_TIMING=measure HOLON_PERF_BUDGET=1 C2564_RUNS=3
F="--workspace --features holon-integration-tests/pbt,holon-integration-tests/web-arm,holon-gpui/pbt"
echo "CELL build START $(date -u +%T)"
cargo test --locked $F --test integration --no-run > /tmp/c2564-build.log 2>&1; rc=$?
echo "CELL build EXIT $rc $(date -u +%T)"; grep -aE -A12 '^error' /tmp/c2564-build.log | head -120; tail -2 /tmp/c2564-build.log
[ $rc = 0 ] || exit 3
uptime; worst=0
one() { local name=$1 t=$2
  echo "CELL $name START $(date -u +%T)"
  timeout 2400 cargo test --locked $F --test integration "c2564_measure::$t" -- --exact --nocapture --test-threads=1 > "/tmp/c2564-$name.log" 2>&1; rc=$?
  echo "CELL $name EXIT $rc $(date -u +%T)"; [ $rc = 0 ] || worst=1
  grep -aE '^C2564|panicked at|test result' "/tmp/c2564-$name.log"; [ $rc = 0 ] || tail -40 "/tmp/c2564-$name.log" | cut -c1-600
}
one loro with_loro
one sql without_loro
export C2564_FIX=1
one loro-index with_loro
uptime; exit $worst
