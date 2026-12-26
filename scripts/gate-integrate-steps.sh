#!/usr/bin/env bash
# The steps of scripts/gate-integrate.sh that are pipelines: `step` runs one
# command, so each runs as `gate-integrate-steps.sh <name>`.
#
# Needs GATE and PBT_FEATURES (the justfile's CANON_FEATURES). With GATE_STEP_ARGS set (a selected gate),
# extra-nextest runs only the tests that nextest filter set names; a filter set nextest
# cannot parse ends the step with exit 2 before any test runs.
# A red step writes its failed test ids to $GATE_IDS_FILE (scripts/gate-failed-ids.py names
# their grammar); with GATE_ONLY_IDS set (a rerun, one id per line) a step runs exactly those
# tests, through the same known-reds classifier. An id the step cannot run ends it with exit 2.
# extra-nextest also takes `<binary id> <module>::`, each test of that module; a module without a test is an error.
set -euo pipefail

here=$(dirname "$0")
only=()
if [ -n "${GATE_ONLY_IDS:-}" ]; then while IFS= read -r id; do only+=("$id"); done <<<"$GATE_ONLY_IDS"; fi

gate_nextest() {
  HOLON_PBT_TIMING=measure cargo nextest run --profile load-tolerant --no-fail-fast --no-tests=fail "$@" --workspace --features "$PBT_FEATURES"
}
# Each call has its logs in a folder of its own: a call that still runs beside it cannot change its verdict.
# target/gate-logs/$GATE-<name> is a link to the file of the newest call.
new_log() {
  : >"$run/$GATE-$1"
  ln -f "$run/$GATE-$1" "target/gate-logs/$GATE-$1"
}
cannot_rerun() { echo "$1: cannot rerun the id '$2'"; exit 2; }
record_failed() {
  [ -n "${GATE_IDS_FILE:-}" ] || return 0
  local ids
  ids=$(/usr/bin/python3 "$here/gate-failed-ids.py" "$@") || { echo "$1: failed test ids not recorded: gate-failed-ids.py exit $?"; exit 2; }
  [ -z "$ids" ] || sed 's/^/failed /' <<<"$ids" >>"$GATE_IDS_FILE"
}

keystone_smoke() {
  local log=$run/$GATE-smoke.log classified=$run/$GATE-smoke-classify.txt
  local shape tests=() rerun_shape="" id rc=0 r
  new_log smoke.log
  shape=$(just --justfile "$here/../justfile" --evaluate SHAPE_CASE)
  for id in ${only[@]+"${only[@]}"}; do
    case $id in
      "test "*) tests+=("${id#test }") ;;
      "case $shape") rerun_shape=1 ;;
      *) cannot_rerun keystone-smoke "$id" ;;
    esac
  done
  if [ "${#only[@]}" = 0 ]; then
    HOLON_PBT_TIMING=measure just keystone-smoke 2>&1 | tee "$log" || rc=$?
  else
    : >"$log"
    [ "${#tests[@]}" = 0 ] || HOLON_PBT_TIMING=measure just pbt general 1 --exact "${tests[@]}" 2>&1 | tee -a "$log" || rc=$?
    [ -z "$rerun_shape" ] || HOLON_PBT_TIMING=measure just keystone-smoke-shape 2>&1 | tee -a "$log" || { r=$?; [ "$rc" != 0 ] || rc=$r; }
  fi
  [ "$rc" != 0 ] || { bash scripts/keystone-known-reds.sh --stale "$log" || exit 2; return 0; }
  new_log smoke-classify.txt
  bash scripts/keystone-known-reds.sh "$log" | tee "$classified"
  grep -q 'PASS-WITH-NOTE' "$classified" || { record_failed keystone-smoke "$log" "$shape"; echo "KEYSTONE SMOKE NOVEL RED"; exit 11; }
  echo "keystone smoke: pass-with-note (known reds only)"
}
# The replay runs every case; the classifier judges each red case against the
# row the case names.
hand_authored() {
  local log=$run/$GATE-hand.log classified=$run/$GATE-hand-classify.txt
  local id cases=""
  new_log hand.log
  for id in ${only[@]+"${only[@]}"}; do
    [[ $id =~ ^[a-z0-9-]+$ ]] || cannot_rerun hand-authored "$id"
    cases+="${cases:+,}$id"
  done
  env ${cases:+HOLON_HAND_AUTHORED_CASE="$cases"} just hand-authored 2>&1 | tee "$log" && { bash scripts/keystone-known-reds.sh --stale "$log" || exit 2; return 0; }
  new_log hand-classify.txt
  bash scripts/keystone-known-reds.sh "$log" | tee "$classified" || true
  grep -q 'PASS-WITH-NOTE' "$classified" || { record_failed hand-authored "$log"; echo "HAND-AUTHORED NOVEL RED"; exit 11; }
  echo "hand-authored: pass-with-note (known reds only)"
}
extra_nextest() {
  local log=$run/$GATE-extra.log classified=$run/$GATE-extra-classify.txt
  local rc=0 filter=() id set=""
  local modules=()
  new_log extra.log
  for id in ${only[@]+"${only[@]}"}; do
    if [[ $id =~ ^([^\ (),]+)\ ([A-Za-z0-9_:]+::)$ ]]; then
      modules+=("$id")
      set+="${set:+ | }(binary_id(=${BASH_REMATCH[1]}) & test(/^${BASH_REMATCH[2]}/))"
      continue
    fi
    [[ $id =~ ^([^\ (),]+)\ ([^\ (),]+)$ ]] || cannot_rerun extra-nextest "$id"
    set+="${set:+ | }(binary_id(=${BASH_REMATCH[1]}) & test(=${BASH_REMATCH[2]}))"
  done
  if [ -n "$set" ]; then
    filter=(-E "$set")
  elif [ -n "${GATE_STEP_ARGS:-}" ]; then
    # The joined form keeps args that start with `-` from reading as nextest options.
    filter=(--filterset="$GATE_STEP_ARGS")
  fi
  mark=$(mktemp); trap 'rm -f "$mark"' EXIT
  if gate_nextest ${filter[@]+"${filter[@]}"} 2>&1 | tee "$log"; then
    bash scripts/keystone-known-reds.sh --stale "$log" || exit 2
  else
    local status=("${PIPESTATUS[@]}")
    # nextest exits 94 on a command-line filter set it cannot parse, before it builds.
    if [ -n "${GATE_STEP_ARGS:-}" ] && [ "${status[0]}" = 94 ]; then
      echo "extra-nextest: GATE_STEP_ARGS is no valid filterset: $GATE_STEP_ARGS"
      return 2
    fi
    new_log extra-classify.txt
    bash scripts/keystone-known-reds.sh "$log" | tee "$classified" || true
    grep -q 'PASS-WITH-NOTE' "$classified" || rc=12
    [ $rc -ne 0 ] || echo "extra nextest: pass-with-note (known reds only)"
  fi
  for id in ${modules[@]+"${modules[@]}"}; do
    grep -qF -- ") $id" "$log" || { echo "extra-nextest: no test ran in the module '$id'"; rc=2; }
  done
  new_log leftovers.log
  ./scripts/check-target-leftovers.sh "$mark" 2>&1 | tee "$run/$GATE-leftovers.log" || { echo "TARGET LEFTOVERS"; rc=13; }
  [ $rc != 12 ] || record_failed extra-nextest "${CARGO_TARGET_DIR:-target}/nextest/load-tolerant/junit.xml" "$mark"
  return $rc
}
keystone_tour() {
  local log=$run/$GATE-tour.log classified=$run/$GATE-tour-classify.txt id tests=()
  for id in ${only[@]+"${only[@]}"}; do
    [[ $id =~ ^holon-integration-tests::integration\ (keystone_tour::[^\ ]+)$ ]] || cannot_rerun keystone-tour "$id"
    tests+=("${BASH_REMATCH[1]}")
  done
  [ "${#tests[@]}" = 0 ] || tests=(--exact "${tests[@]}")
  local rc=0
  new_log tour.log
  just keystone-tour ${tests[@]+"${tests[@]}"} 2>&1 | tee "$log" || rc=$?
  [ "$rc" != 0 ] || { bash scripts/keystone-known-reds.sh --stale "$log" || exit 2; return 0; }
  new_log tour-classify.txt
  bash scripts/keystone-known-reds.sh "$log" | tee "$classified" || true
  if grep -q '^\[known-reds\] PASS-WITH-NOTE' "$classified"; then
    echo "keystone-tour: pass-with-note (known reds only)"
    return 0
  fi
  record_failed keystone-tour "$log"
  return "$rc"
}

case "${1:-}" in
  keystone-smoke | hand-authored | extra-nextest | keystone-tour) ;;
  *) echo "usage: $0 keystone-smoke|hand-authored|extra-nextest|keystone-tour" >&2; exit 2 ;;
esac
mkdir -p target/gate-logs/runs
run=$(mktemp -d "target/gate-logs/runs/$GATE-$1-$(date -u +%Y%m%dT%H%M%SZ)-XXXXXX")
"${1//-/_}"
