#!/usr/bin/env bash
# Whole nextest of main, three rounds: the list of reds that main shows by chance.
set -uo pipefail
F="--workspace --features holon-integration-tests/pbt,holon-integration-tests/web-arm,holon-gpui/pbt"
echo "CELL build START $(date -u +%T)"; cargo nextest run $F --no-run > /tmp/build.log 2>&1; rc=$?; echo "CELL build EXIT $rc $(date -u +%T)"; [ $rc = 0 ] || { tail -40 /tmp/build.log; exit $rc; }
for i in $(seq 1 60); do for t in ics_series copied_heading_children; do
  cargo nextest run $F -E "test(/$t/)" --no-fail-fast > /tmp/one.log 2>&1; rc=$?
  echo "CELL $t $i EXIT $rc $(grep -a Summary /tmp/one.log | tail -1)"; [ $rc = 0 ] || { echo "=== $t round $i"; grep -aE -A25 'panicked at|minimal failing|FAIL ' /tmp/one.log | head -90; }
done; done
for i in 1 2 3; do cargo nextest run $F --no-fail-fast > /tmp/all.log 2>&1; echo "=== whole round $i"; cat /tmp/all.log; echo "CELL whole $i $(grep -a Summary /tmp/all.log | tail -1)"; done
