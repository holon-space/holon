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
cell clippy cargo clippy --locked $F --all-targets -- -D warnings -D clippy::await_holding_invalid_type
cell tests cargo nextest run --locked $F --no-tests=fail --no-fail-fast
echo "ROUND hand"; hand
exit $worst
