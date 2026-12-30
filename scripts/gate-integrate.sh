#!/usr/bin/env bash
# The first half of the landing gate: every gate step that judges no duration,
# in the integration checkout that gate-combine.sh prepared (the
# current directory). It also builds every binary `just timing-gate` runs, so
# scripts/gate-timing.sh compiles nothing.
#
# Usage, inside a build slot (`flow job run ... -- scripts/gate-integrate.sh ...`):
#   scripts/gate-integrate.sh <gate-id> "<cards>" <tip>
#   GATE_DISK_FLOOR_GIB  free disk the gate needs (default: the justfile's).
#
#   scripts/gate-integrate.sh --steps   prints the step names, for the selection
#   scripts/gate-integrate.sh --decide <gate-id> <tip> <jobs folder>   prints how each track step would run, runs none
#   scripts/gate-integrate.sh rerun <gate-id> <tip> <red gate job id>
#     reruns every red step of that gate job on exactly the failed test ids its
#     row names, as a `step` of this job, in the gate's shape env, and appends
#     its cargo calls to the gate's record, so gate-timing.sh after it compiles
#     nothing. Log: target/gate-logs/rerun-<UTC>.log. Exit: 0 when every rerun
#     step is green, else the first red step's; 9 = the checkout is not <tip>;
#     2 = usage, no record of that gate here, no red step, or a red step without
#     failed ids or a rerun of its own (before any test runs).
#
# After gate-compile the steps run at once in TRACKS, one build slot per track:
# no step reads another step's output. The steps of QUIET_TRACK go red on a
# loaded host, so that track runs under the machine-wide quiet hold when one of
# them is selected; the other tracks run at any load. A track with no selected
# step runs in the gate's own slot. Each step writes its own log and
# gate-steps.jsonl row; the logs follow in TRACKS order.
#
# Last stdout line on green: `candidate tip: <tip>`, the argument for
# scripts/gate-timing.sh.
# A full run starts itself under gate-step.sh's runner (GATE_FULL=1 unless
# GATE_SELECT=1), which writes the gate-ends row that flow reads.
# A run in a flow job whose caller set neither GATE_FULL nor GATE_SELECT reuses
# the rows of its tip: a track step whose last full row on <tip> is green
# (known reds only exit 0 too) does not run again; its log names that job and
# its job log (`reused <job> <log>`) and its row is skipped with `reused_from`.
# A red test step with failed ids runs on exactly those ids.
# When the time limit alone stopped the tests in the newest red run of
# extra-nextest or loro-suite (gate-red-by-time.py; known reds do not count),
# its repeat runs with NEXTEST_TEST_THREADS=5, after every track and under the
# quiet hold. The log and a skipped row (`five tests at once`) say so. A log
# that cannot say why the step was red refuses the repeat. `rerun` keeps the
# same rule, without the hold, when it runs in a flow job.
# A row of the same gate on an ancestor counts as well when only register files
# (reuse() names them) differ. A step that reads one of these runs again, or a
# test step only its failed ids and the test modules that read it; the log and
# a skipped row (`reused` or `narrowed`) name the old tip, the row as `from_tip`.
# Exit 0: every step green. A red step before gate-compile stops the run with
# its exit code; 9 = the checkout is not <tip>, 8 = free disk below the floor,
# 2 = usage or a <tip> that is no full commit id.
# After gate-compile every step runs to its end and each red step is named. A
# track that ended early, or a step that returned without running, exits with
# its code. Under the runner a run red in
# these steps only exits 0, and the runner ends it with exit 1. Without the
# runner it exits with the code of the first red step in TRACKS order; a red
# extra nextest alone exits 12 or 13, or 2 when its filter set is unparsable.
set -euo pipefail

# Balanced by step time; the first track runs in the
# gate's own slot. A step is <n>:<name>, its number in gate-steps.jsonl.
TRACKS=(
  "13:hand-authored 17:timing-gate-build 7:gate-arch 14:projector-lag-lock 5:check-dioxus-web-wasm 6:check-worker-wasm 8:arch-validate 18:guests-verify"
  "19:extra-nextest 25:file-sync-core 15:windowed-gate"
  "11:keystone-smoke 3:check-release-shape 4:check-frontend-wasm 12:loro-suite 10:analyze-arch 22:keystone-tour 24:test-blit-linuxfb-armv7 9:featuremap"
)
QUIET_TRACK=1
read -ra STEPS <<<"${TRACKS[*]}"
step_names() { echo fmt deny machete check-android gate-compile "${STEPS[@]#*:}"; }
# Sets the positional parameters to the command of track step $1.
step_command() {
  case $1 in
    featuremap) set -- just cargo-free-checks ;;
    keystone-smoke | hand-authored | extra-nextest | keystone-tour) set -- bash "$(dirname "$0")/gate-integrate-steps.sh" "$1" ;;
    loro-suite | projector-lag-lock) set -- env HOLON_PBT_TIMING=measure just "$1" ;;
    *) set -- just "$1" ;;
  esac
  STEP_CMD=("$@")
}
if [ "${1:-}" = --steps ]; then step_names; exit; fi
if [ -z "${GATE_RUN_DIR:-}" ]; then
  case ${1:-} in
    --track | --decide) ;;
    rerun) [ "$#" -ne 4 ] || exec python3 "$(dirname "$0")/gate-run.py" start "$2" bash "$0" "$@" ;;
    *) [ "$#" -ne 3 ] || exec python3 "$(dirname "$0")/gate-run.py" start "$1" bash "$0" "$@" ;;
  esac
fi
if [ -z "${GATE_RECORD:-}" ] && [ "${1:-}" != --track ] && [ "${1:-}" != --decide ] && [ "${1:-}" != rerun ]; then
  if [ -n "${GATE_FULL:-}${GATE_SELECT:-}" ]; then export GATE_REUSE=; else export GATE_REUSE=1; fi
  [ "${GATE_SELECT:-}" = 1 ] || export GATE_FULL=1
  exec bash ~/.claude/skills/orchestrator/scripts/gate-step.sh run "$0" "$@"
fi
step_file() { echo "$GATE_RUN_DIR/step-$1.$2"; }
SLOT=~/.claude/skills/orchestrator/scripts/with-build-slot.sh
# The hold names the gate's own pid, and every track names it as its holder
# (HOLON_BUILD_QUIET_HOLDER), so no track of this gate is lowered.
quiet_hold() {
  "$(dirname "$0")/quiet-wait.sh" "$SLOT" "$GATE_PID" || exit
  quiet_age_watch & watch=$!
  trap '"$SLOT" --quiet-release "$GATE_PID"; ! kill -0 "$watch" 2>/dev/null || kill "$watch"; [ -z "${TRACK_TMP:-}" ] || rm -rf "$TRACK_TMP"' EXIT
}
# with-build-slot.sh treats a hold older than its age limit (3 h) as free, so
# another job may then take it while this track still runs.
quiet_age_watch() {
  local s
  trap 'kill "$s"; exit' TERM
  sleep "${GATE_QUIET_MAX_AGE_S:-10800}" >/dev/null & s=$!
  wait "$s"
  echo "quiet hold may have expired; reds after $(date -u +%Y-%m-%dT%H:%M:%SZ) may be load reds"
}
# Whether the batch's selection runs step $1 (every step runs without one).
selected() {
  [ "${GATE_SELECT:-}" = 1 ] && [ "${GATE_FULL:-}" != 1 ] || return 0
  awk -v s="$1" '$1 == s || $1 == "*" { f = 1 } END { exit !f }' "$GATE_SELECTED"
}
# The steps of track $1, without those in GATE_ALONE: these run in the track `alone`, after every other track.
track_steps() {
  local entry
  if [ "$1" = alone ]; then echo "${GATE_ALONE:-}"; return; fi
  for entry in ${TRACKS[$1]}; do
    [[ " ${GATE_ALONE:-} " == *" $entry "* ]] || echo "$entry"
  done
}
# A track whose every step is reused runs nothing: it needs no slot and no quiet hold.
track_selected() {
  local entry
  for entry in $(track_steps "$1"); do
    selected "${entry#*:}" || continue
    [ "${GATE_REUSE:-}" = 1 ] && [[ "$(reuse "${entry%%:*}" "${entry#*:}" peek)" == "reused "* ]] || return 0
  done
  return 1
}
# Says in the log and in a skipped row that step $1 ($2) repeats its run of job $3 (on tip $4, when it is another) with five tests at once.
five_at_once() {
  echo "repeat with five tests at once: the time limit alone stopped the tests of $2 in $3"
  note_row "$1" "$2" "five tests at once" "{\"reused_from\": \"$3\"${4:+, \"from_tip\": \"$4\"}}"
}
# Writes a skipped row for step $1 ($2) with the reason $3 and the fields of the JSON object $4.
note_row() {
  python3 - "$ROWS" "$GATE" "$GATE_CARDS" "$@" <<'PY'
import datetime, json, os, sys
rows, gate, cards, n, name, reason, more = sys.argv[1:]
now = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
row = {"gate": gate, "cards": cards, "step": int(n), "name": name, "start": now, "end": now, "skipped": True,
       "reason": reason, "job": os.environ.get("GATE_JOB_ID") or os.environ.get("FLOW_JOB_ID", ""), "tip": os.environ["GATE_TIP"], **json.loads(more)}
open(rows, "a").write(json.dumps(row) + "\n")
PY
}
# A step sees neither the record file of gate-step.sh's runner nor its temp folder.
# Its row names the gate's job, also in a track that holds a slot under a job id of its own.
# Returns the step's exit, which `step` under the runner only writes to the record.
# The step writes its attestation records (GATE_ATTEST_DIR) into a folder of its own; they are
# stored under the step's job and name, and a reused or narrowed step copies its stored records in.
gate_step() {
  local n=$1 name=$2 how=run from="" log="" old="" modules="" verdict rc=0
  local -x GATE_ATTEST_DIR=$GATE_ATTEST_ROOT/steps/$name
  mkdir -p "$GATE_ATTEST_DIR"
  shift 2
  if [ "${GATE_REUSE:-}" = 1 ]; then
    verdict=$(reuse "$n" "$name") || return
    { read -r how from log old; modules=$(cat); } <<<"$verdict"
  fi
  case $how in
    reused) cp -R "$ATTEST_STORE/$from/$name/." "$GATE_ATTEST_DIR/"
      printf '== landing [%s]: %s reused ==\nreused %s %s\n' "$n" "$name" "$from" "$log"
      [ -z "$old" ] || echo "from tip $old, which differs from $GATE_TIP in register files only"
      return 0 ;;
    gone) echo "reuse: the job log or attestation record $log of $from is gone, so $name runs" ;;
    narrow)
      cp -R "$ATTEST_STORE/$from/$name/." "$GATE_ATTEST_DIR/"
      local -x GATE_ONLY_IDS
      GATE_ONLY_IDS=$(python3 ~/.claude/skills/orchestrator/scripts/gate-rerun.py "$ROWS" "$from" "$name") || return
      GATE_ONLY_IDS=$(printf '%s\n' "$GATE_ONLY_IDS" "$modules" | sed '/^$/d')
      # Without ids the step would run in full and its row would say that it ran in part, or the reverse.
      [ -n "$GATE_ONLY_IDS" ] || { echo "reuse: no test ids for the narrowed step $name of $from"; return 2; }
      echo "reuse: $name runs only the failed tests of $from${old:+ on tip $old}${modules:+ and the modules that read a changed register file: ${modules//$'\n'/, }}"
      [ "$name" != windowed-gate ] || set -- env WINDOWED_GATE_UNITS="$GATE_ONLY_IDS" "$@" ;;
  esac
  if [[ $log == five:* ]]; then
    five_at_once "$n" "$name" "${log#five:}" "$old" || return
    local -x NEXTEST_TEST_THREADS=5
  fi
  local kept=$GATE_ATTEST_ROOT/kept-$name.json
  if [ "$name" = featuremap ] || [ "$name" = gate-arch ]; then
    # Their runner, scripts/side-by-side.py, stores each result, and keeps one only when steps may be reused.
    local -x HOLON_CHECK_STORE HOLON_CHECK_GIT HOLON_CHECK_TIP=$GATE_TIP HOLON_CHECK_JOB=${GATE_JOB_ID:-$GATE} HOLON_CHECK_KEEP=${GATE_REUSE:-} HOLON_CHECK_KEPT=$kept
    HOLON_CHECK_STORE="$(dirname "$ROWS")/check-results" HOLON_CHECK_GIT=$(jj --ignore-working-copy git root) || return
  fi
  FLOW_JOB_ID=${GATE_JOB_ID:-${FLOW_JOB_ID:-}} step "$n" "$name" env -u GATE_RUN_DIR -u GATE_RECORD -u GATE_SELECTED -u GATE_CHANGED HOLON_JUST_RECORD_ARMED=1 TMPDIR="$GATE_STEP_TMP" "$@" || rc=$?
  [ ! -e "$kept" ] || note_row "$n" "$name" kept "{\"kept\": $(cat "$kept")}" || return
  mkdir -p "$ATTEST_STORE/${GATE_JOB_ID:-$GATE}"
  rm -rf "$ATTEST_STORE/${GATE_JOB_ID:-$GATE}/$name"
  cp -R "$GATE_ATTEST_DIR" "$ATTEST_STORE/${GATE_JOB_ID:-$GATE}/$name"
  [ "$rc" = 0 ] || return "$rc"
  [ -z "${GATE_RECORD:-}" ] || return "$(awk -v l="red [$n] $name (exit " 'index($0, l) == 1 { rc = substr($0, length(l) + 1) + 0 } END { print rc + 0 }' "$GATE_RECORD")"
}
# How step $1 ($2) runs, from its last row that ran in full and was not skipped, on this tip or
# on an ancestor of the same gate from which only register files differ. The first line is
# `reused <job> <log> [<old tip>]`, `gone <job> <log>`, `narrow <job> - [<old tip>]` or `run`; after `narrow` come
# the reader modules to run, one `<binary id> <module>::` per line. `five:<job>` in place of `-`, or
# `run <job> five:<job> [<old tip>]`, asks for five tests at once: that job is the newest red run. With $3 = peek it writes no skipped row.
# Only a full commit id equals GATE_TIP, so rows of `@` or a change id never count.
reuse() {
  python3 - "$ROWS" "$GATE_TIP" "$1" "$2" "${GATE_JOB_LOG%/*}" "$GATE" "$GATE_CARDS" "$GATE_JOB_ID" "${3:-}" "$ATTEST_STORE" "$(dirname "$0")" <<'PY'
import datetime, json, os, re, subprocess, sys
rows_path, tip, n, name, jobs, gate, cards, job, peek, store, scripts = sys.argv[1:]

LIST, EVIDENCE, MAP = "docs/Testing/KeystoneKnownReds.md", "docs/Testing/known-red-evidence/", "docs/Architecture/FeatureMap.md"
COMMIT = "commit id"
# The steps with a time limit per test, and their exit when the classifier found a red outside the list.
JUDGED_RED = {"extra-nextest": 12, "loro-suite": 1}
REGISTER = {LIST, EVIDENCE, MAP}
# What each step reads of the register files and of the commit id. A step that is missing here runs on each new tip.
READS = {
    "hand-authored": {LIST}, "timing-gate-build": {COMMIT}, "gate-arch": REGISTER, "projector-lag-lock": set(),
    "check-dioxus-web-wasm": set(), "check-worker-wasm": set(), "arch-validate": set(), "featuremap": REGISTER,
    "guests-verify": set(), "extra-nextest": REGISTER, "windowed-gate": {LIST}, "keystone-smoke": {LIST},
    "check-release-shape": set(), "check-frontend-wasm": set(), "loro-suite": set(), "analyze-arch": set(),
    "keystone-tour": {LIST}, "test-blit-linuxfb-armv7": set(), "file-sync-core": {LIST},
}
# The steps where the list only judges the reds after the run, except in these test modules.
INTEGRATION = "holon-integration-tests::integration"
READER_MODULES = {
    "hand-authored": {},
    "windowed-gate": {},
    "extra-nextest": {
        "holon-integration-tests pbt::known_reds::": {LIST},
        f"{INTEGRATION} dense_patch_engine_exact::": {LIST},
        f"{INTEGRATION} slot_convergence_pbt::": {LIST},
        f"{INTEGRATION} two_instance_composed_pbt::": {LIST},
        f"{INTEGRATION} boot_suite::share_mount_boot_writeback::": {LIST},
        f"{INTEGRATION} keystone_tour::": {LIST},
        f"{INTEGRATION} catalog_suite::invariant_doc_links::": REGISTER,
        # Walks the whole repository for seed files.
        f"{INTEGRATION} catalog_suite::no_tracked_proptest_regressions::": {EVIDENCE},
    },
}


def git(*args, ok=(0,), **kw):
    if "dir" not in git.__dict__:
        git.dir = subprocess.run(["jj", "--ignore-working-copy", "git", "root"], check=True, stdout=subprocess.PIPE, text=True).stdout.strip()
    r = subprocess.run(["git", "--git-dir", git.dir, *args], stdout=subprocess.PIPE, text=True, **kw)
    if r.returncode not in ok:
        sys.exit(f"reuse: git {' '.join(args)}: exit {r.returncode}")
    return r


def register_diff(old):
    """The register files that differ between `old` and the tip, or None when `old` is no known ancestor or another path differs."""
    if not re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", old or ""):
        return None
    if git("cat-file", "--batch-check=%(objecttype)", input=old + "\n").stdout.strip() != "commit":
        return None
    if git("merge-base", "--is-ancestor", old, tip, ok=(0, 1)).returncode:
        return None
    paths = git("diff-tree", "-r", "-z", "--name-only", "--no-renames", "--ignore-submodules=none", old, tip).stdout.split("\0")[:-1]
    found = {EVIDENCE if p.startswith(EVIDENCE) else p for p in paths}
    return found if found <= REGISTER else None


def judged_without_known_reds(log):
    """Whether the step's part of the job log shows no red excused by the list; windowed-gate leaves such a red out of its failed ids."""
    if not os.path.exists(log):
        return False
    lines = [re.sub(r"^\d{4}-\d\d-\d\dT[\d:]+Z ", "", l.rstrip("\n")) for l in open(log, errors="replace")]
    heads = [i for i, l in enumerate(lines) if re.fullmatch(rf"== landing \[\d+\]: {re.escape(name)} ==", l)]
    if len(heads) != 1:
        return False
    end = next((i for i in range(heads[0] + 1, len(lines)) if lines[i].startswith("== landing [")), len(lines))
    part = "\n".join(lines[heads[0]:end])
    if name == "windowed-gate":
        return re.findall(r"\bKNOWN-RED=(\d+)", part) == ["0"]
    return "pass-with-note" not in part.lower()


rows = [json.loads(l) for l in open(rows_path) if l.strip()] if os.path.exists(rows_path) else []
last, differ, known, runs = {}, set(), {tip: set()}, []
for r in reversed(rows):
    if r["name"] != name or not (r.get("full") or "only" in r) or r.get("skipped"):
        continue
    at = r.get("tip")
    if at != tip and r.get("gate") != gate:
        continue
    if at not in known:
        known[at] = register_diff(at)
    if known[at] is None:
        continue
    runs.append(r)
    if "only" not in r:
        last, differ = r, known[at]
        break
if not last.get("job") or "exit" not in last:
    print("run")
    sys.exit()
old = "" if last["tip"] == tip else last["tip"]
seen = (differ | {COMMIT}) & READS.get(name, {COMMIT}) if old else set()
log = f"{jobs}/{last['job']}.log"
kept = f"{store}/{last['job']}/{name}"
green = last["exit"] == 0
if green:
    for needed in (log, kept):
        if not os.path.exists(needed):
            print("gone", last["job"], needed)
            sys.exit()
if seen and (name not in READER_MODULES or not judged_without_known_reds(log)):
    print("run")
    sys.exit()
modules = [m for m, reads in READER_MODULES.get(name, {}).items() if reads & seen]


def skipped_row(reason):
    if peek:
        return
    now = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    row = {"gate": gate, "cards": cards, "step": int(n), "name": name, "start": now, "end": now, "skipped": True,
           "reason": reason, "reused_from": last["job"], "log": log, "job": job, "tip": tip, **({"from_tip": old} if old else {})}
    open(rows_path, "a").write(json.dumps(row) + "\n")


def five():
    """`five:<job>` when the newest red run of the step is red by the time limit alone, else `-`."""
    red = [r for r in runs if r.get("exit")]
    if not red or red[0]["exit"] != JUDGED_RED.get(name):
        return "-"
    judge = subprocess.run([f"{scripts}/gate-red-by-time.py", f"{jobs}/{red[0]['job']}.log", name], stdout=subprocess.PIPE, text=True)
    if judge.returncode:
        sys.exit(judge.returncode)
    if judge.stdout != "by-time\n":
        return "-"
    before = {i for r in red[1:] for i in r.get("failed", [])} - set(red[0].get("failed", []))
    if before and not peek:
        print(f"red before, green since (read each text before the landing): {', '.join(sorted(before))}", file=sys.stderr)
    return f"five:{red[0]['job']}"


if green and not modules:
    skipped_row("reused")
    print("reused", last["job"], log, old)
elif green or last.get("failed") and os.path.isdir(kept) and name in ("keystone-smoke", "hand-authored", "extra-nextest", "keystone-tour", "windowed-gate"):
    threads = five()
    if old and threads == "-":
        # The row of the run itself comes from gate-step.sh, which has no field for the old tip.
        skipped_row("narrowed")
    print("\n".join([f"narrow {last['job']} {threads} {old}", *modules]))
elif name == "loro-suite" and (threads := five()) != "-":
    print(f"run {last['job']} {threads} {old}")
else:
    print("run")
PY
}
track() {
  local entry n name rc
  if [ "$1" != 0 ] && [ "$1" != alone ] && track_selected "$1"; then
    : "${GATE_SEAT_ASKED_AT:?track $1 runs in a build seat of its own: its launcher must set GATE_SEAT_ASKED_AT}"
    echo "track $1: build seat after $(($(date +%s) - GATE_SEAT_ASKED_AT)) s"
  fi
  [ -n "${GATE_STEP_TMP:-}" ] || { GATE_STEP_TMP=$(mktemp -d); TRACK_TMP=$GATE_STEP_TMP; trap 'rm -rf "$TRACK_TMP"' EXIT; }
  [[ "$1" != "$QUIET_TRACK" && "$1" != alone ]] || ! track_selected "$1" || quiet_hold
  for entry in $(track_steps "$1"); do
    n=${entry%%:*} name=${entry#*:}
    step_command "$name"
    rc=0; gate_step "$n" "$name" "${STEP_CMD[@]}" >"$(step_file "$n" log)" 2>&1 || rc=$?
    echo "$rc" >"$(step_file "$n" rc)"
    echo "step [$n] $name: exit $rc"
  done
}

# shellcheck source=/dev/null
source ~/.claude/skills/orchestrator/scripts/gate-step.sh
ROWS="$(dirname "${HOLON_BUILD_HOLD_LOG:-$HOME/.cache/holon-build/holds.jsonl}")/gate-steps.jsonl"
ATTEST_STORE="$(dirname "$ROWS")/gate-attest"
if [ "${1:-}" = --decide ]; then
  GATE=$2 GATE_TIP=$3 GATE_JOB_LOG=$4/. GATE_CARDS="" GATE_JOB_ID=""
  for entry in "${STEPS[@]}"; do
    verdict=$(reuse "${entry%%:*}" "${entry#*:}" peek) || exit
    echo "${entry#*:}: $verdict"
  done
  exit
fi
# shellcheck disable=SC2046
gate_steps $(step_names)
[ "${1:-}" != --track ] || { track "$2"; exit; }

# Needs GATE and tip. The tracks and reruns inherit the shape env, and
# scripts/gate-timing.sh checks the gate's record of every cargo call before it builds.
gate_env() {
  [ "$(jj log -r @- --no-graph -T 'commit_id')" = "$tip" ] || { echo "WRONG TREE: @- is not the tip $tip"; exit 9; }
  [ -z "$(jj diff -r @ --summary)" ] || { echo "WRONG TREE: @ carries edits on top of the tip $tip"; exit 9; }
  mkdir -p target/gate-logs
  export HOLON_CARGO_RECORD=$PWD/target/gate-logs/$GATE-cargo-calls.jsonl
  export HOLON_JUST_RECORD=$PWD/target/gate-logs/$GATE-just-calls.jsonl
  # shellcheck source=scripts/cargo-shape-env.sh
  source "$(dirname "$0")/cargo-shape-env.sh" gate
  PBT_FEATURES=$(just --justfile "$(dirname "$0")/../justfile" --evaluate CANON_FEATURES)
  export PBT_FEATURES
}

if [ "${1:-}" = rerun ]; then
  [ "$#" -eq 4 ] || { echo "usage: $0 rerun <gate-id> <tip> <red gate job id>" >&2; exit 2; }
  [[ $3 =~ ^([0-9a-f]{40}|[0-9a-f]{64})$ ]] || { echo "usage: <tip> is a full commit id, not '$3'" >&2; exit 2; }
  unset GATE_SELECT GATE_FULL
  export GATE=$2 HOLON_GATE_ID=$2 GATE_TIP=$3 GATE_CARDS=${GATE_CARDS:-${FLOW_CARD:-none}}
  tip=$3 red_job=$4
  [ -s "target/gate-logs/$GATE-cargo-calls.jsonl" ] || { echo "NO GATE RECORD: target/gate-logs/$GATE-cargo-calls.jsonl"; exit 2; }
  gate_env
  read -ra red <<<"$(python3 -c 'import json, sys
rows = [json.loads(l) for l in open(sys.argv[1]) if l.strip()]
red = sorted((r["step"], r["name"]) for r in rows if r.get("job") == sys.argv[2] and not r.get("skipped") and r["exit"] != 0)
print(" ".join(f"{n}:{name}" for n, name in red))' "$ROWS" "$red_job")"
  [ "${#red[@]}" -gt 0 ] || { echo "RERUN REFUSED: no red step of the gate job $red_job in $ROWS"; exit 2; }
  declare -A ids threads
  for entry in "${red[@]}"; do
    name=${entry#*:}
    case $name in keystone-smoke | hand-authored | extra-nextest | keystone-tour | windowed-gate) ;;
      *) echo "RERUN REFUSED: step $name cannot be rerun"; exit 2 ;;
    esac
    ids[$name]=$(python3 ~/.claude/skills/orchestrator/scripts/gate-rerun.py "$ROWS" "$red_job" "$name") && [ -n "${ids[$name]}" ] \
      || { echo "RERUN REFUSED: red step $name of $red_job recorded no failed test ids"; exit 2; }
    threads[$name]=other
    if [ "$name" = extra-nextest ] && [ -n "${FLOW_JOB_LOG:-}" ]; then
      threads[$name]=$("$(dirname "$0")/gate-red-by-time.py" "${FLOW_JOB_LOG%/*}/$red_job.log" "$name") || { echo "RERUN REFUSED: see above"; exit 2; }
    fi
  done
  log=target/gate-logs/rerun-$(date -u +%Y%m%dT%H%M%SZ).log
  {
    echo "BASE: $(jj log -r main --no-graph -T commit_id)"
    echo "TREE: $tip"
    echo "STARTED: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
    echo "gate-integrate.sh rerun: $GATE, the failed tests of $red_job; rerun draws fresh cases"
    shape_env_header
    first=0
    for entry in "${red[@]}"; do
      n=${entry%%:*} name=${entry#*:} rc=0
      if [ "$name" = windowed-gate ]; then set -- env WINDOWED_GATE_UNITS="${ids[$name]}" just windowed-gate
      else set -- bash "$(dirname "$0")/gate-integrate-steps.sh" "$name"; fi
      [ "${threads[$name]}" != by-time ] || { five_at_once "$n" "$name" "$red_job" ""; set -- env NEXTEST_TEST_THREADS=5 "$@"; }
      GATE_ONLY_IDS=${ids[$name]} step "$n" "$name" env -u GATE_RUN_DIR "$@" || rc=$?
      [ "$first" != 0 ] || first=$rc
    done
    exit "$first"
  } 2>&1 | tee "$log"
  exit
fi

[ "$#" -eq 3 ] || { echo "usage: $0 <gate-id> \"<cards>\" <tip>" >&2; exit 2; }
[[ $3 =~ ^([0-9a-f]{40}|[0-9a-f]{64})$ ]] || { echo "usage: <tip> is a full commit id, as flow's --tip names it, not '$3'" >&2; exit 2; }
export GATE=$1 GATE_CARDS=$2 HOLON_GATE_ID=$1 GATE_PID=$$ HOLON_BUILD_QUIET_HOLDER=$$ GATE_TIP=$3 GATE_JOB_ID=${FLOW_JOB_ID:-} GATE_JOB_LOG=${FLOW_JOB_LOG:-}
tip=$3
# A reused step's log is the job log of the job that ran it, next to this job's.
[ -n "$GATE_JOB_LOG" ] || GATE_REUSE=

gate_env
DISK_FLOOR_GIB=$(just --justfile "$(dirname "$0")/../justfile" --evaluate GATE_DISK_FLOOR_GIB)
# The repeat goes by the list of an earlier gate, so it could delete what a reused step of this tip built.
if grep -qsF "$tip" "$ROWS"; then
  [ ! -e target/.gc-pending ] || echo "TARGET-GC NOT REPEATED: $tip has step rows, whose builds a reused step needs; the next new tip repeats it"
else
  python3 "$(dirname "$0")/target-gc.py" target --apply --retry --floor "$DISK_FLOOR_GIB" \
    || echo "TARGET-GC NOT RUN (exit $?), $(df -g . | awk 'NR==2{print $4}') GiB free, see above"
fi
[ "$(df -g . | awk 'NR==2{print $4}')" -ge "$DISK_FLOOR_GIB" ] || { echo "DISK BELOW $DISK_FLOOR_GIB GiB"; exit 8; }
# A new file under the old name: gate-timing.sh and a rerun read it there, and an earlier run cannot write into it.
: >"$GATE_RUN_DIR/cargo-calls.jsonl"
: >"$GATE_RUN_DIR/just-calls.jsonl"
ln -f "$GATE_RUN_DIR/cargo-calls.jsonl" "$HOLON_CARGO_RECORD"
ln -f "$GATE_RUN_DIR/just-calls.jsonl" "$HOLON_JUST_RECORD"
export HOLON_CARGO_RECORD=$GATE_RUN_DIR/cargo-calls.jsonl HOLON_JUST_RECORD=$GATE_RUN_DIR/just-calls.jsonl
echo "gate-integrate.sh: $GATE (pid $$), tip $tip, cards: $GATE_CARDS"
shape_env_header
if [ "${GATE_REUSE:-}" = 1 ]; then echo "step reuse: on, from the rows of tip $tip in $ROWS and of its ancestors in $GATE that differ in register files only"
else echo "step reuse: off (GATE_FULL=1, GATE_SELECT=1 or no flow job log)"; fi

python3 "$(dirname "$0")/target-gc.py" target --mark
GATE_STEP_TMP=$(mktemp -d); export GATE_STEP_TMP
export GATE_ATTEST_ROOT=$GATE_RUN_DIR/attest
trap 'rm -rf "$GATE_STEP_TMP"' EXIT
# These always run: gate-compile writes the cargo record that gate-timing.sh checks.
GATE_REUSE= gate_step 1 fmt cargo fmt --all -- --check
GATE_REUSE= gate_step 20 deny just deny
GATE_REUSE= gate_step 23 machete just machete
# Before the long steps: a phone build that does not compile ends the run here.
GATE_REUSE= gate_step 26 check-android just check-android
GATE_REUSE= gate_step 2 gate-compile just gate-compile
GATE_ALONE=""
for entry in "${STEPS[@]}"; do
  [ "${GATE_REUSE:-}" = 1 ] || break
  # A refusal is reported by the step itself, in its track.
  verdict=$(reuse "${entry%%:*}" "${entry#*:}" peek 2>/dev/null) || continue
  [[ ${verdict%%$'\n'*} != *" five:"* ]] || GATE_ALONE+="${GATE_ALONE:+ }$entry"
done
export GATE_ALONE
[ -z "$GATE_ALONE" ] || echo "after every track, one at a time: $GATE_ALONE"
pids=()
"$0" --track 0 & pids+=($!)
for t in $(seq 1 $((${#TRACKS[@]} - 1))); do
  track_selected "$t" || { "$0" --track "$t" & pids+=($!); continue; }
  # A track of its own takes a slot of its own and writes its own job record.
  env -u HOLON_BUILD_SLOT_HOLDER -u FLOW_JOB_STATUS -u FLOW_JOB_LOG -u FLOW_JOB_TMPDIR FLOW_JOB_ID="${FLOW_JOB_ID:-$GATE}.track$t" GATE_SEAT_ASKED_AT="$(date +%s)" \
    ~/.claude/skills/orchestrator/scripts/with-build-slot.sh "$0" --track "$t" & pids+=($!)
done
fail="" red="" extra_red=""
for t in "${!pids[@]}"; do
  rc=0; wait "${pids[$t]}" || rc=$?
  [ "$rc" = 0 ] || { echo "RED TRACK $t: exit $rc"; fail=${fail:-$rc}; }
done
[ -z "$GATE_ALONE" ] || { rc=0; "$0" --track alone || rc=$?; [ "$rc" = 0 ] || { echo "RED TRACK alone: exit $rc"; fail=${fail:-$rc}; }; }

for entry in "${STEPS[@]}"; do
  n=${entry%%:*} name=${entry#*:}
  [ ! -f "$(step_file "$n" log)" ] || cat "$(step_file "$n" log)"
  rc=$(cat "$(step_file "$n" rc)" 2>/dev/null) || { echo "RED STEP [$n] $name: its track ended before it"; fail=${fail:-1}; continue; }
  [ "$rc" = 0 ] && continue
  # Under the runner a step red is one the record names; any other exit (78: no build slot) means the step did not run.
  if { [ "${GATE_FULL:-}" = 1 ] || [ "${GATE_SELECT:-}" = 1 ]; } && ! grep -qxF "red [$n] $name (exit $rc)" "$GATE_RECORD"; then
    echo "RED STEP [$n] $name: exit $rc without running, log $(step_file "$n" log)"; fail=${fail:-$rc}; continue
  fi
  echo "RED STEP [$n] $name: exit $rc, log $(step_file "$n" log)"
  if [ "$name" = extra-nextest ]; then extra_red=$rc; [ "$rc" != 12 ] || echo "EXTRA NEXTEST NOVEL RED"
  else red=${red:-$rc}; fi
done
python3 - "$ROWS" "$GATE" "${GATE_JOB_ID:-${FLOW_JOB_ID:-}}" <<'PY'
import json, sys
rows, gate, job = sys.argv[1:]
for row in map(json.loads, open(rows)):
    if (row["gate"], row.get("job"), row.get("reason")) == (gate, job, "kept"):
        for name, old in row["kept"].items():
            print(f"LEFT OUT {name}: green in {old['job']} on {old['tip']}")
PY
# A red half ends the gate here, so it prints the breach summary gate-timing.sh would print.
[ -z "$fail$red$extra_red" ] || python3 "$(dirname "$0")/timing-breaches.py" "$GATE" || echo "TIMING BREACHES NOT SUMMARIZED (exit $?)"
[ -z "$fail" ] || exit "$fail"
python3 "$(dirname "$0")/check-just-calls-once.py" "$HOLON_JUST_RECORD" || { echo "RED: a just call ran twice in this gate"; exit 1; }
if [ -n "$red$extra_red" ]; then
  [ "${GATE_FULL:-}" != 1 ] && [ "${GATE_SELECT:-}" != 1 ] || exit 0
  exit "${red:-$extra_red}"
fi
echo "== attestation check =="
bash "$(dirname "$0")/gate-attest-check.sh" "$GATE_ATTEST_ROOT" || { echo "RED: a claimed attestation did not happen in this gate"; exit 1; }
echo "INTEGRATE GREEN"
echo "candidate tip: $tip"
