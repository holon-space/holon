#!/usr/bin/env bash
# Exercises gate-combine.sh, gate-integrate.sh and gate-timing.sh against
# throwaway jj repos, with `just` and `cargo` stubbed; nothing is built. Exit 0 = every case
# behaves as specified.
# Each part_* function runs in a process and a throwaway folder of its own, GATE_SELF_TEST_JOBS
# (default 4) at once; the verdicts come in the order of this file. SEED replays the drawn cases,
# and `GATE_SELF_TEST_PARTS="weave ..."` runs these parts only.
set -euo pipefail
# Run as a flow job, the job's variables would reach the real slot script of a nested track, which
# then writes into the real job registry.
unset $(compgen -e | grep '^FLOW_')
export GATE_DISK_FLOOR_GIB=0  # the disk guard is the host's, not under test

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
combine="$here/gate-combine.sh"
integrate="$here/gate-integrate.sh"
timing="$here/gate-timing.sh"
# A caller that sourced cargo-shape-env.sh (run-step.sh does) put this checkout's
# shim on PATH; behind the stubs it would keep the gate scripts from adding it in front.
PATH=$(tr ':' '\n' <<<"$PATH" | grep -vxF "$here/shims" | paste -sd: -)
real_just=$(command -v just)
fails=0
expect() {
  local what=$1; shift
  if "$@"; then echo "ok:   $what"; else echo "FAIL: $what"; fails=$((fails + 1)); fi
}
section() { section=$1; echo "== $1"; }

if [ "${1:-}" != --part ]; then
  root="$(mktemp -d)"
  trap 'rm -rf "$root"' EXIT
  live_jobs="$HOME/.cache/holon-flow/runtime/holon-space-holon-work-2/jobs.jsonl"
  live_start=$( [ -e "$live_jobs" ] && wc -c < "$live_jobs" || echo 0)
  export SEED=${SEED:-$RANDOM}; echo "drawn cases: SEED=$SEED"
  read -ra parts <<<"${GATE_SELF_TEST_PARTS:-$(sed -n 's/^part_\([a-z0-9_]*\)() {.*/\1/p' "$0" | tr '\n' ' ')}"
  mkdir "$root/seed"; bash "$0" --part "$root" seed
  printf '%s\n' "${parts[@]}" | xargs -P "${GATE_SELF_TEST_JOBS:-4}" -I{} bash -c '
    s=$SECONDS rc=0; mkdir "$2/$3"; bash "$1" --part "$2" "$3" >"$2/$3.log" 2>&1 || rc=$?
    echo "$rc" >"$2/$3.rc"; echo "part $3: exit $rc, $((SECONDS - s)) s"' _ "$0" "$root" {}
  for part in "${parts[@]}"; do
    cat "$root/$part.log"
    if [ -e "$root/$part.fails" ]; then fails=$((fails + $(cat "$root/$part.fails")))
    else expect "part $part ran to its end (exit $(cat "$root/$part.rc"))" false; fi
  done
  section "the live flow registry"
  # Every id this harness hands out or derives; another job's lines in the same window are no finding.
  expect "holds no job line of this run" [ -z "$( [ -e "$live_jobs" ] && tail -c +$((live_start + 1)) "$live_jobs" | grep -E "check-gate-scripts\.${root##*/}|20261112T000000Z|\"id\":\"g[0-9]+\\." )" ]
  starts=$(cat "$root"/*/flow-runtime/jobs.jsonl 2>/dev/null | grep '"event":"job.start"' | grep -oE '"id":"[^"]*"' || true)
  expect "this run's registry ($(grep -c . <<<"$starts") job starts) starts no job id twice" [ -z "$(sort <<<"$starts" | uniq -d)" ]
  echo "check-gate-scripts: $(cat "$root"/*.log | grep -c '^ok:   ') ok, $fails failure(s)"
  [ "$fails" = 0 ]; exit
fi

root=$2 part=$3 scratch="$2/$3" section="the setup of part $3" finished=""
# A part that `set -e` or a signal ends early leaves no count of its failures, which the runner reports as a red.
ended() { local rc=$?; [ -n "$finished" ] || { echo "ENDED EARLY in section: $section (exit $rc)"; exit 1; }; }
trap ended EXIT
export FLOW_RUNTIME_DIR="$scratch/flow-runtime" TMPDIR="$scratch/tmp"
mkdir "$TMPDIR"
# Each part draws from a start of its own, so a loop shared by two parts draws other cases in each.
RANDOM=$((SEED + $(cksum <<<"$part" | cut -d' ' -f1) % 32768))
cid()  { jj log -r "$1" --no-graph -T 'commit_id'; }
lane() { jj log -r "description(substring:\"$1\")" --no-graph -T 'commit_id'; }
all_commits() { jj log -r 'all()' --no-graph -T 'commit_id ++ "\n"' | sort; }

# A repo at $scratch/$1 with main = {f} and three lanes off main: `clean` adds
# a, `left` and `right` both rewrite f. Leaves the shell in the repo.
make_repo() {
  repo="$scratch/$1"
  integ="$repo/.claude/worktrees/_sw_integ"
  mkdir -p "$repo/.claude/worktrees" && cd "$repo"
  jj git init --quiet
  printf 'base\n' > f
  printf '.claude/worktrees/\ntarget/\n' > .gitignore
  mkdir scripts
  printf '#!/bin/sh\n' > scripts/check-target-leftovers.sh && chmod +x scripts/check-target-leftovers.sh
  printf '#!/bin/sh\n[ "${STUB_CLASSIFY:-}" != note ] || echo "PASS-WITH-NOTE (stub classifier)"\n' > scripts/keystone-known-reds.sh && chmod +x scripts/keystone-known-reds.sh
  jj commit --quiet -m base
  jj bookmark create --quiet main -r @-
  jj workspace add --quiet --name _sw_integ -r main "$integ"
  jj new --quiet main -m clean;  printf 'a\n' > a
  jj new --quiet main -m left;   printf 'left\n' > f
  jj new --quiet main -m right;  printf 'right\n' > f
  jj new --quiet main
}

combine_in_repo() { (cd "$repo" && FLOW_PR_HEADS="$1" "$combine" 2>"$scratch/combine.err"); }

# The clean weave that every part starts from is made once; each part gets a copy.
if [ "$part" = seed ]; then
  make_repo clean
  heads="$(lane clean) $(lane left)"
  weave_rc=0; weave_out=$(combine_in_repo "$heads") || weave_rc=$?
  mkdir -p "$integ/target/gate-logs"
  declare -p heads weave_rc weave_out integ >"$scratch/weave"
  finished=1; exit
fi
. "$root/seed/weave"; seed_integ=$integ
cp -Rp "$root/seed/clean" "$scratch/clean"
repo="$scratch/clean" integ="$scratch/clean/.claude/worktrees/_sw_integ"
cd "$integ"

# The longest part, so it starts first.
part_nested() {
section "a gate step's own script that calls its recipe again"
expect "adds no second call to the just record" python3 "$here/test-just-record-nested.py"
}

part_weave() {
section "a clean weave"
expect "clean weave exits 0 (got $weave_rc)" [ "$weave_rc" = 0 ]
expect "the last stdout line is the integration dir" [ "$(tail -n1 <<<"$weave_out")" = "$seed_integ" ]
expect "the integration checkout holds both lanes" [ "$(cat a f)" = $'a\nleft' ]
expect "target/gate-tip names @-" [ "$(cid @-)" = "$(cat target/gate-tip)" ]

section "a head rewritten locally since its push"
rc=0; combine_in_repo "${heads##* }" >/dev/null || rc=$?
expect "is refused with exit 1 (got $rc)" [ "$rc" = 1 ]

section "a conflicting weave"
make_repo conflict
heads="$(lane clean) $(lane left) $(lane right)"
before=$(all_commits)
integ_before=$(cd "$integ" && cid @)
rc=0; combine_in_repo "$heads" >/dev/null || rc=$?
expect "exits 3 (got $rc)" [ "$rc" = 3 ]
expect "leaves every commit as before" [ "$(all_commits)" = "$before" ]
expect "leaves the integration @ where it was" [ "$(cd "$integ" && cid @)" = "$integ_before" ]
expect "writes no target/gate-tip" [ ! -e "$integ/target/gate-tip" ]
}

# `just` and `cargo` stubs append each call (a `just --evaluate` then runs the real just), its HOLON_PBT_TIMING, the record file of gate-step.sh's runner,
# the build-script env the gate pins and the quiet marker's content to $GATE_PROBE; `just latency-slo-gate` prints $SETTLE_OUT (default: a recorded log
# of the real probe, refused for the first $STUB_BUSY_ROUNDS calls, then admitted), `just timing-gate-build` prints $BUILD_OUT
# `just $STUB_RED` exits 1 and `just $STUB_SLEEP` sleeps 2 s; with STUB_RED_NEXTEST set, every nextest run
# fails one org_suite test no known-red row lists; with STUB_BAD_FILTERSET set, it fails as nextest does on a filterset
# it cannot parse. STUB_EXIT="<tool>:<first arg>=<code> ..." makes those calls exit with that code; the call
# STUB_KILL="<tool>:<first arg>" kills the track that runs it. HOME is a scratch dir, so the hold's marker,
# lock, log and slot walk are scratch files and no real build is lowered.
home="$scratch/home" stubs="$scratch/stubs" probe="$scratch/probe.log"
orch="$home/.claude/skills/orchestrator/scripts"
mkdir -p "$orch" "$home/.cache/holon-build" "$stubs"
ln -s "$HOME"/.claude/skills/orchestrator/scripts/* "$orch/"
. "$orch/process-identity.sh"
# Sets $slot to the two variables by which with-build-slot.sh names process $1 as the holder of a slot.
slot_held_by() {
  local start; start=$(lstart_of "$1") && [ -n "$start" ] || { echo "no start time of process $1" >&2; exit 1; }
  slot=(HOLON_BUILD_SLOT_HOLDER="$1" HOLON_BUILD_SLOT_START="$start")
}
slot_held_by $$; own_slot=("${slot[@]}")
# A track runs in this test's slot after STUB_SEAT_S seconds, or with GATE_HOLD_FIRST set in the real
# one; the quiet hold is the real one. Each take appends "<pid> <epoch s>" to $refusals or, once it has
# returned with the hold, to $takes, and
# STUB_QUIET_RC makes every take fail with that exit.
refusals="$scratch/refusals" takes="$scratch/takes"
rm "$orch/with-build-slot.sh"
cat > "$orch/with-build-slot.sh" <<EOF
#!/usr/bin/env bash
case "\$1" in
  --quiet-hold)
    [ -z "\${STUB_QUIET_RC:-}" ] || { echo "stub: quiet hold refused" >&2; exit "\$STUB_QUIET_RC"; }
    rc=0; "$HOME/.claude/skills/orchestrator/scripts/with-build-slot.sh" "\$@" || rc=\$?
    case "\$rc" in 75) echo "\$2 \$(date +%s)" >> "$refusals" ;; 0) echo "\$2 \$(date +%s)" >> "$takes" ;; esac
    exit "\$rc" ;;
  --quiet-*) exec "$HOME/.claude/skills/orchestrator/scripts/with-build-slot.sh" "\$@" ;;
esac
[ -z "\${GATE_HOLD_FIRST:-}" ] || exec "$HOME/.claude/skills/orchestrator/scripts/with-build-slot.sh" "\$@"
sleep "\${STUB_SEAT_S:-0}"
. "$orch/process-identity.sh"
HOLON_BUILD_SLOT_START="\$(lstart_of \$\$)" || exit 70
export HOLON_BUILD_SLOT_HOLDER=\$\$ HOLON_BUILD_SLOT_START
exec "\$@"
EOF
chmod +x "$orch/with-build-slot.sh"
for tool in just cargo; do
  cat > "$stubs/$tool" <<'EOF'
#!/usr/bin/env bash
echo "$(basename "$0") $* | timing=${HOLON_PBT_TIMING-unset} | record=${GATE_RECORD-unset} | shape=font:${RUST_FONTCONFIG_DLOPEN-unset} sha:${HOLON_BUILD_SHA-unset} time:${HOLON_BUILD_TIME-unset} rustflags:${RUSTFLAGS-unset} | quiet=$(cat "$HOME/.cache/holon-build/quiet" 2>/dev/null)" >> "$GATE_PROBE"
case " $* " in *" --evaluate "*) exec "$REAL_JUST" "$@" ;; esac
[ "$*" != "${STUB_RECALL:-}" ] || STUB_RECALL= HOLON_JUST_RECORD_ARMED=1 just "$@"
[ "${STUB_KILL:-}" != "$(basename "$0"):${1:-}" ] || { kill -TERM "$(ps -o ppid= -p "$PPID" | tr -d ' ')"; sleep 1; exit 1; }
[ "$*" != timing-gate-build ] || [ -z "${STUB_HOLDER_DIES:-}" ] || kill "$HOLON_BUILD_SLOT_HOLDER"
[ "$*" != timing-gate-build ] || printf '%s\n' "${BUILD_OUT:-}"
for kv in ${STUB_EXIT:-}; do [ "${kv%=*}" != "$(basename "$0"):${1:-}" ] || exit "${kv#*=}"; done
[ "$*" != gate-compile ] || [ -z "${GATE_HOLD_FIRST:-}" ] || "$HOME/.claude/skills/orchestrator/scripts/with-build-slot.sh" --quiet-hold "$GATE_PID"
if [ "${1:-}" = latency-slo-gate ]; then
  round=$(grep -c '^just latency-slo-gate ' "$GATE_PROBE") which=refused
  [ "$round" -le "${STUB_BUSY_ROUNDS:-0}" ] || which=admitted
  if [ -n "${SETTLE_OUT+x}" ]; then printf '%b' "$SETTLE_OUT"; else cat "$SETTLE_LOGS/settle-probe-$which.txt"; fi
fi
[ "$*" != "${STUB_RED:-}" ] || exit 1
# The keystone run claims two kinds; two other steps attest them.
record() { [ -z "${GATE_ATTEST_DIR:-}" ] || { mkdir -p "$GATE_ATTEST_DIR/$1"; echo stub > "$GATE_ATTEST_DIR/$1/$2"; }; }
case "$*" in
  keystone-smoke) record claimed StructuralKeyBurst; record claimed DeliverBlockContent ;;
  projector-lag-lock) record attested StructuralKeyBurst ;;
  windowed-gate) record attested DeliverBlockContent ;;
esac
[ "$*" != "${STUB_SLEEP:-}" ] || sleep 2
[ -z "${STUB_RED_NEXTEST:-}" ] || [ "${1:-} ${2:-}" != "nextest run" ] || { echo "        FAIL [   1.000s] holon-integration-tests::integration org_suite::stub_red"; exit 100; }
[ -z "${STUB_BAD_FILTERSET:-}" ] || [ "${1:-} ${2:-}" != "nextest run" ] || { echo "error: failed to parse filterset"; exit 94; }
EOF
done
cat > "$stubs/df" <<'EOF'
#!/bin/sh
# The gate asks in GiB (-g), the real slot script in KiB (-k).
unit=1; [ "$1" != -k ] || unit=1048576
printf 'Filesystem blocks Used Available\nstub 1000 0 %s\n' $((${STUB_DF_FREE:-999} * unit))
EOF
chmod +x "$stubs"/*
tip=$(cat target/gate-tip)
# "<n> <name> <exit>" per gate-steps.jsonl row of gate $1, by step number.
rows_of() {
  python3 -c 'import json, sys
for l in open(sys.argv[1]):
    r = json.loads(l)
    if r["gate"] == sys.argv[2]: print(r["step"], r["name"], r.get("exit", "skipped"))' "$home/.cache/holon-build/gate-steps.jsonl" "$1" | sort -n
}
steps="1 20 23 26 2 13 17 7 14 5 6 8 18 19 25 15 11 3 4 12 10 22 24 9"
sorted_steps=$(tr ' ' '\n' <<<"$steps" | sort -n | tr '\n' ' ')
# Without the caller's HOLON_PBT_TIMING, only the gate scripts can set it.
# The real wrapper asks rustup for rustc; under the scratch HOME rustup would install a toolchain.
# Every call gets a job id of its own (a case may pass its own after it): a track's slot run records
# "<id>.track<n>", and no two runs may record one id twice.
job_prefix="check-gate-scripts.${root##*/}.$part" draws=0
in_stubs() { env -u HOLON_PBT_TIMING REAL_JUST="$real_just" HOME="$home" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" PATH="$stubs:$PATH" GATE_PROBE="$probe" "${own_slot[@]}" GATE_STEP_POLL_S=0.1 SETTLE_LOGS="$here/fixtures" FLOW_JOB_ID="$job_prefix.$BASHPID.$((++draws))" "$@"; }
marker="$home/.cache/holon-build/quiet"
# The probe lines of the steps that go red on a loaded host: the extra nextest,
# the file sync core and the windowed gate.
loaded_red='^(cargo nextest run --profile load-tolerant|just file-sync-core|just windowed-gate) '
# Whether every such line saw the hold of pid $1 and there is at least one.
held_by() { grep -qE "$loaded_red" "$probe" && ! grep -E "$loaded_red" "$probe" | grep -qv " | quiet=$1\$"; }
held_by_none_other() { ! grep -vE "$loaded_red" "$probe" | grep -qv ' | quiet=$'; }
# What the gate exports for a track of gate g4, whose pid is this shell's.
g4=(GATE=g4 GATE_TIP="$tip" GATE_CARDS="1 2" GATE_PID=$$ GATE_RUN_DIR="$integ/target/gate-logs/runs/g4" GATE_ATTEST_ROOT="$integ/target/gate-logs/runs/g4/attest")
mkdir -p "$integ/target/gate-logs/runs/g4"
# Runs every track alone, in order.
tracks_alone() {
  local t
  for t in 0 1 2; do in_stubs "${g4[@]}" GATE_SEAT_ASKED_AT="$(date +%s)" "$integrate" --track $t >>"$scratch/tracks.out" 2>&1 || return; done
}

# The green integrate run g1, whose call record the timing gate and a rerun read.
record_g1() { in_stubs "$integrate" g1 "1 2" "$tip" >"$scratch/g1.out" 2>&1 || { tail -n 20 "$scratch/g1.out"; return 1; }; }

part_integrate() {
seat=$((RANDOM % 3))
section "the integrate run, its tracks granted a seat after $seat s"
rc=0; in_stubs STUB_SEAT_S=$seat "$integrate" g1 "1 2" "$tip" >"$scratch/integrate.out" 2>&1 || rc=$?
expect "exits 0 with every step green (got $rc)" [ "$rc" = 0 ]
[ "$rc" = 0 ] || tail -n 20 "$scratch/integrate.out"
expect "its last line names the candidate tip" [ "$(tail -n1 "$scratch/integrate.out")" = "candidate tip: $tip" ]
order=$(sed -n 's/^== landing \[\([0-9]*\)\].*/\1/p' "$scratch/integrate.out" | tr '\n' ' ')
expect "logs the non-timing steps in order (got $order)" [ "$order" = "$steps " ]
expect "writes one gate-steps row per step" [ "$(rows_of g1 | cut -d' ' -f1 | tr '\n' ' ')" = "$sorted_steps" ]
expect "never calls timing-gate" [ "$(grep -c '^just timing-gate |' "$probe")" = 0 ]
gate_pid=$(sed -n 's/^gate-integrate.sh: g1 (pid \([0-9]*\)).*/\1/p' "$scratch/integrate.out")
expect "runs the loaded-red steps under the gate's own hold" held_by "$gate_pid"
expect "releases the hold at its end" [ ! -e "$marker" ]
seat_lines=$(grep '^track [0-9]*: build seat after ' "$scratch/integrate.out" | sort || true)
expect "each track of its own slot names its seat wait, track 0 none (got: $seat_lines)" \
  [ "$(sed 's/ after [0-9]* s$//' <<<"$seat_lines" | tr '\n' ,)" = "track 1: build seat,track 2: build seat," ]
for n in $(sed 's/.* after \([0-9]*\) s$/\1/' <<<"$seat_lines"); do
  expect "a seat wait of $n s is the stub's $seat s" [ "$((n >= seat && n <= seat + 1))" = 1 ]
done
# The integrate run judges no duration, so every cargo call that runs tests
# measures; fmt runs none.
expect "runs cargo test arms" grep -qE '^cargo (test|nextest) ' "$probe"
unmeasured=$(grep -E '^cargo (test|nextest) ' "$probe" | grep -v ' | timing=measure | ' || true)
expect "runs every cargo test arm with HOLON_PBT_TIMING=measure${unmeasured:+, not: $unmeasured}" [ -z "$unmeasured" ]
# A `just` arm runs cargo inside its recipe, out of the stub's sight: a recipe
# that runs integration tests must default the mode to measure.
unmeasured_just=$(sed -n 's/^just \([^ ]*\) | timing=\([^ |]*\) | .*/\1 \2/p' "$probe" | while read -r r t; do
  [ "$t" != measure ] || continue
  body=$(just --justfile "$here/../justfile" --show "$r")
  grep -qE -- '--test integration|just pbt ' <<<"$body" || continue
  grep -qE 'HOLON_PBT_TIMING=(\$\{HOLON_PBT_TIMING-)?measure' <<<"$body" || printf '%s ' "$r"
done)
expect "runs every just test arm with measure${unmeasured_just:+, not: $unmeasured_just}" [ -z "$unmeasured_just" ]
expect "marks the target for the sweep" [ -f "$integ/target/.gc-mark" ]
# The org_suite tests block only through the extra nextest run: it must select
# the whole workspace with the integration tests' features, narrowed by nothing.
extra_runs=$(grep -E '^cargo nextest run .*--workspace .*--features [^ ]*holon-integration-tests/pbt' "$probe" || true)
expect "runs one whole-workspace nextest with the integration features (got: ${extra_runs:-none})" [ "$(grep -c . <<<"$extra_runs")" = 1 ]
extra_argv="${extra_runs%% | *}"
expect "narrows that run by no filter or package (got: $extra_argv)" grep -qxE 'cargo nextest run --profile load-tolerant --no-fail-fast --no-tests=fail --workspace --features [^ ]*holon-integration-tests/pbt[^ ]*' <<<"$extra_argv"

}

part_integrate_red() {
section "the integrate run with a red org_suite test"
rc=0; in_stubs STUB_RED_NEXTEST=1 "$integrate" g3 "1 2" "$tip" >"$scratch/integrate-org.out" 2>&1 || rc=$?
expect "exits 1 under its runner (got $rc)" [ "$rc" = 1 ]
expect "names the step red with the classifier's exit 12" grep -qx 'RED STEP \[19\] extra-nextest: exit 12, log .*/target/gate-logs/runs/g3-[^/]*/step-19\.log' "$scratch/integrate-org.out"
expect "names the novel red" grep -qx 'EXTRA NEXTEST NOVEL RED' "$scratch/integrate-org.out"
expect "names no candidate tip" [ -z "$(grep '^candidate tip' "$scratch/integrate-org.out")" ]

section "the integrate run whose phone build is red"
rc=0; in_stubs STUB_RED=check-android "$integrate" g8 "1 2" "$tip" >"$scratch/integrate-android.out" 2>&1 || rc=$?
expect "exits 1 (got $rc)" [ "$rc" = 1 ]
expect "ends before the long steps (got $(rows_of g8 | tr '\n' ','))" [ "$(rows_of g8 | tr '\n' ',')" = "1 fmt 0,20 deny 0,23 machete 0,26 check-android 1," ]

section "the integrate run with one red step after gate-compile"
rc=0; in_stubs STUB_RED=gate-arch "$integrate" g2 "1 2" "$tip" >"$scratch/integrate-red.out" 2>&1 || rc=$?
expect "exits 1 (got $rc)" [ "$rc" = 1 ]
expect "names the red step" grep -qx 'RED STEP \[7\] gate-arch: exit 1, log .*/target/gate-logs/runs/g2-[^/]*/step-7\.log' "$scratch/integrate-red.out"
expect "names no other step red" [ "$(grep -c '^RED ' "$scratch/integrate-red.out")" = 1 ]
expect "runs every other step to a green row" [ "$(rows_of g2 | grep -v ' 0$')" = "7 gate-arch 1" ]
expect "writes one gate-steps row per step" [ "$(rows_of g2 | cut -d' ' -f1 | tr '\n' ' ')" = "$sorted_steps" ]
expect "names no candidate tip" [ -z "$(grep '^candidate tip' "$scratch/integrate-red.out")" ]

section "the integrate run with a red cargo-free check"
rc=0; in_stubs STUB_RED=cargo-free-checks "$integrate" g7 "1 2" "$tip" >"$scratch/integrate-cargo-free.out" 2>&1 || rc=$?
expect "exits 1 (got $rc)" [ "$rc" = 1 ]
expect "names the feature-map step red" grep -qx 'RED STEP \[9\] featuremap: exit 1, log .*/target/gate-logs/runs/g7-[^/]*/step-9\.log' "$scratch/integrate-cargo-free.out"

section "the integrate run in which one just call runs twice"
rc=0; in_stubs STUB_RECALL=cargo-free-checks "$integrate" g10 "1 2" "$tip" >"$scratch/integrate-just-twice.out" 2>&1 || rc=$?
expect "exits 1 (got $rc)" [ "$rc" = 1 ]
expect "names the repeated call" grep -qx 'FAIL: just cargo-free-checks ran 2 times' "$scratch/integrate-just-twice.out"
expect "names the red gate" grep -qx 'RED: a just call ran twice in this gate' "$scratch/integrate-just-twice.out"
expect "names no candidate tip" [ -z "$(grep '^candidate tip' "$scratch/integrate-just-twice.out")" ]

}

part_integrate_hold() {
section "the integrate run with a red step under the hold"
rc=0; in_stubs STUB_RED=windowed-gate "$integrate" g5 "1 2" "$tip" >"$scratch/integrate-held-red.out" 2>&1 || rc=$?
expect "exits 1 (got $rc)" [ "$rc" = 1 ]
expect "releases the hold" [ ! -e "$marker" ]

section "the integrate run whose own hold is up before its tracks start"
# gate-compile takes the hold for the gate's pid, so the tracks start under it in the real wrapper.
rc=0; in_stubs GATE_HOLD_FIRST=1 "$integrate" g6 "1 2" "$tip" >"$scratch/integrate-own-hold.out" 2>&1 || rc=$?
expect "exits 0 (got $rc)" [ "$rc" = 0 ]
[ "$rc" = 0 ] || { grep FATAL "$scratch/integrate-own-hold.out" || true; tail -n 20 "$scratch/integrate-own-hold.out"; }
expect "lowers no track of its own" [ -z "$(grep 'this build runs in the background class' "$scratch/integrate-own-hold.out")" ]
expect "releases the hold" [ ! -e "$marker" ]

}

part_wrong_holder() {
section "the integrate run in a slot whose holder is another process than the recorded one"
# The holder's pid lives, but its recorded start time is another one, as after a reuse of the pid.
rc=0; in_stubs HOLON_BUILD_SLOT_START="Thu Jan  1 00:00:00 1970" "$integrate" g11 "1 2" "$tip" >"$scratch/wrong-holder.out" 2>&1 || rc=$?
expect "exits non-zero (got $rc)" [ "$rc" != 0 ]
expect "says that it runs in no build slot" grep -q 'step 1 (fmt): not inside a build slot' "$scratch/wrong-holder.out"
expect "runs no step" [ -z "$(grep -v -- ' --evaluate ' "$probe")" ]
}

# Integrate runs that flow's own judge reads from their rows.
read -ra names <<<"$("$integrate" --steps)"
pre_steps=("${names[@]:0:5}") post=("${names[@]:5}") killable=()
for name in "${post[@]}"; do
  case $name in hand-authored | keystone-smoke | extra-nextest | keystone-tour) ;; *) killable+=("$name") ;; esac
done
stub_key() { case $1 in fmt) echo cargo:fmt ;; extra-nextest) echo cargo:nextest ;; featuremap) echo just:cargo-free-checks ;; *) echo "just:$1" ;; esac; }
# Prints "<property> <0|1> <detail>" for the run of job $1 that ended with $2 and printed $3, drawn as
# reds $4, pre-compile red $5, killed step $6, failure before the steps $7.
judge() {
  # A run the build-slot guard refused (#2044) says nothing of the case; a compare of two runs leaves it out.
  ! grep -q 'not inside a build slot' "$3" || echo "build-slot refusal: job $1" >&2
  python3 - "$@" "$tip" "${names[*]}" "$home/.cache/holon-build" "$HOME/.claude/skills/gh-kanban" <<'PY'
import json, os, re, sys
job, rc, out, reds, pre, kill, early, tip, declared, logs, flow = sys.argv[1:]
sys.path.insert(0, flow)
from flow.gate_rerun import ruled_red
from flow.model import Refused

sel = os.environ.get("JUDGE_SELECTED")
on = (lambda name: True) if sel is None else (lambda name: name in sel.split())
timing = os.environ.get("JUDGE_GATE") == "timing"

def expected_timing():
    # The build compiles and the holder dies only in a run of timing-gate-build; step 16 then returns
    # without running even when unselected, since `step` checks the holder first.
    # offshape: the record holds a call of the gate's own target dir in another shape, so only the shape check is red.
    red = {n for n in (r.split(":")[0] for r in reds.split()) if on(n)}
    if early in ("tree", "usage", "shape") or (early in ("compiled", "holder") and on("timing-gate-build")) or "timing-gate-build" in red:
        return "refused", None
    if early == "offshape" and on("timing-gate-build"):
        red.add("timing-gate-build")
    return ("accepted", sorted(red)) if red else ("green", None)

def expected():
    if timing:
        return expected_timing()
    # A quiet hold is taken only for a selected quiet-track step; the holder dies only when timing-gate-build runs.
    early_on = early and {"quiet": on("extra-nextest") or on("windowed-gate"), "holder": on("timing-gate-build")}.get(early, True)
    if (pre and on(pre.split(":")[0])) or (kill and on(kill)) or early_on:
        return "refused", None
    red = sorted(n for n in (r.split(":")[0] for r in reds.split()) if on(n))
    return ("accepted", red) if red else ("green", None)

def read(name):
    path = os.path.join(logs, name)
    return [json.loads(l) for l in open(path)] if os.path.exists(path) else []

rows, ends, text = read("gate-steps.jsonl"), read("gate-ends.jsonl"), open(out).read()
mine = [r for r in rows if r["gate"] == job.split(".")[0]]
want, want_red = expected()
if int(rc) == 0:
    got, got_red = "green", None
else:
    try:
        # (1,): flow's red_exits for a stage that declares none, as this repo's integrate stage does.
        got, got_red = "accepted", sorted(ruled_red({"jobId": job, "exit": int(rc), "signal": None}, rows, ends, tip, (1,), None))
    except Refused as e:
        got, got_red = "refused", str(e)
print("judged", int((got, got_red if got == "accepted" else None) == (want, want_red)), f"want {want} {want_red}, got {got} {got_red} (exit {rc})")
if int(rc) == 0:
    ran = {r["name"] for r in mine if r.get("job") == job}
    print("ran-all", int(set(declared.split()) <= ran), f"exit 0 while declared steps have no row: {sorted(set(declared.split()) - ran)}")
end = [e for e in ends if e.get("job") == job]
if want == "refused":
    print("own-exit", int(all(e["own"] != 0 for e in end)), f"end rows {end}")
if timing:
    # A red run keeps its build dirs; target-gc prints one of these whenever it runs.
    gc = bool(re.search(r"^(below the floor: |TARGET-GC NOT RUN)", text, re.M))
    print("no-gc-after-red", int(gc == (want == "green")), f"target-gc ran: {gc}")
    skips = re.findall(r"^target-gc skipped: .*$", text, re.M)
    codes = [r.split(":")[1] for r in reds.split() if r.split(":")[0] == "timing-gate" and on("timing-gate")]
    want_skips = [] if want == "refused" else [f"target-gc skipped: the timing run is red (exit {c})" for c in codes] + \
        (["target-gc skipped: the shape check is red (exit 1)"] if early == "offshape" and on("timing-gate-build") else [])
    # The step that finds its holder dead returns 78 and the run ends with that exit, like a red timing run.
    if early == "holder" and on("timing-gate-build") and not any(r.startswith("timing-gate-build:") for r in reds.split()):
        want_skips = ["target-gc skipped: the timing run is red (exit 78)"]
    print("skip-lines", int(skips == want_skips), f"want {want_skips}, got {skips}")
else:
    printed_green = bool(re.search(r"^INTEGRATE GREEN$", text, re.M)) or bool(re.search(r"^candidate tip: ", text, re.M))
    print("green-lines", int(printed_green == (want == "green")), f"INTEGRATE GREEN or candidate tip printed: {printed_green}")
if want == "accepted":
    red = [r for r in mine if not r.get("skipped") and r["exit"] != 0]
    unnamed = [f"[{r['step']}] {r['name']} {r['exit']}" for r in red
               if not re.search(rf"^step \[{r['step']}\] {re.escape(r['name'])}: exit {r['exit']}$", text, re.M)
               or not re.search(rf"^RED STEP \[{r['step']}\] {re.escape(r['name'])}: exit {r['exit']}(, log |$)", text, re.M)]
    print("true-codes", int(not unnamed), f"red rows whose code the log does not name: {unnamed}")
if want in ("accepted", "green"):
    bad = [f"[{r['step']}] {r['name']} job={r.get('job')} tip={str(r.get('tip'))[:7]} cont={r.get('cont')}" for r in mine
           if not r.get("skipped") and (r.get("job") != job or r.get("tip") != tip or r.get("cont") is not True)]
    print("row-identity", int(not bad), f"rows without the gate's job, tip or cont: {bad[:4]}")
    ok = len(end) == 1 and set(end[0]["declared"]) == set(declared.split()) and (want != "green" or (end[0]["exit"], end[0]["own"]) == (0, 0))
    print("end-row", int(ok), f"end rows {end}")
PY
}
# One integrate run of gate $1, launched $2 (bare: as the script; runner: under gate-step.sh with GATE_FULL=1;
# select: as the script, for a batch whose selection runs every step; part: the same, selecting the steps $part_sel),
# with the post-compile reds $3 ("<step>:<code> ..."), the pre-compile red $4, the step $5 whose track dies, and the
# failure before the steps $6 (tree, disk, usage, tip, quiet, holder: the build slot holder dies at timing-gate-build).
flow_case() {
  local gate=$1 launch=$2 reds=$3 pre=$4 kill=$5 early=$6 rc=0 nv stub="" env=() args prop ok detail
  local job="$gate.integrate.20261112T000000Z" holder=""
  if [ "$early" = holder ]; then
    holder=$(sleep 600 >/dev/null 2>&1 & echo $!); slot_held_by "$holder"; env+=("${slot[@]}" STUB_HOLDER_DIES=1)
  fi
  for nv in $reds $pre; do stub+="$(stub_key "${nv%%:*}")=${nv#*:} "; done
  args=("$gate" "1 2" "$tip")
  case $early in
    tree) args[2]=$(cid main) ;;
    disk) env+=(GATE_DISK_FLOOR_GIB=1 STUB_DF_FREE=0) ;;
    usage) args=("$gate" "1 2") ;;
    tip) args[2]=${tip:0:12} ;;
    quiet) env+=(STUB_QUIET_RC=3) ;;
  esac
  [ -z "$kill" ] || env+=(STUB_KILL="$(stub_key "$kill")")
  local launcher=("$integrate")
  case $launch in
    runner) launcher=("$orch/gate-step.sh" run "$integrate"); env+=(GATE_FULL=1) ;;
    select) printf '* every-step\n' >"$scratch/select-all"; env+=(GATE_SELECT=1 GATE_SELECTED="$scratch/select-all") ;;
    part)
      : >"$scratch/select-part"; for nv in $part_sel; do echo "$nv drawn" >>"$scratch/select-part"; done
      env+=(GATE_SELECT=1 GATE_SELECTED="$scratch/select-part"); local -x JUDGE_SELECTED="$part_sel" ;;
  esac
  in_stubs FLOW_JOB_ID="$job" STUB_EXIT="$stub" ${env[@]+"${env[@]}"} "${launcher[@]}" "${args[@]}" >"$scratch/flow.out" 2>&1 || rc=$?
  [ ! -e "$marker" ] || HOME="$home" "$orch/with-build-slot.sh" --quiet-release "$(cat "$marker")" 2>/dev/null
  [ -z "$holder" ] || ! kill -0 "$holder" 2>/dev/null || kill "$holder"
  [ "$launch" != part ] || launch="part[$part_sel]"
  local what="$gate $launch reds=[$reds] pre=[$pre] kill=[$kill] early=[$early]" verdict jrc=0
  verdict=$(judge "$job" "$rc" "$scratch/flow.out" "$reds" "$pre" "$kill" "$early") || jrc=$?
  expect "$what: the judge ran (exit $jrc)" [ "$jrc" = 0 ]
  while read -r prop ok detail; do expect "$what: $prop ($detail)" [ "$ok" = 1 ]; done <<<"$verdict"
}
part_flow_a() {
section "integrate runs that flow's own judge reads from their rows"
flow_case f1 bare "hand-authored:1" "" "" ""
flow_case f2 runner "gate-arch:1" "" "" ""
flow_case f3 bare "hand-authored:1 extra-nextest:100" "" "" ""
flow_case f30 select "keystone-smoke:1" "" "" ""
part_sel="fmt gate-arch windowed-gate"; flow_case f31 part "gate-arch:1 keystone-tour:1" "" "" ""
}
part_flow_b() {
section "integrate runs that flow's own judge reads from their rows"
flow_case f32 select "gate-arch:1" "" "" holder
part_sel="timing-gate-build keystone-tour"; flow_case f33 part "keystone-tour:1" "" "" holder
part_sel="gate-arch"; flow_case f34 part "gate-arch:1" "" "" holder
flow_case f35 runner "timing-gate-build:1 gate-arch:1" "" "" holder
}
part_flow_c() {
section "integrate runs that flow's own judge reads from their rows"
k=4
for code in 1 2 11 12 13 14 100 101; do flow_case "f$k" bare "${killable[k % ${#killable[@]}]}:$code" "" "" ""; k=$((k + 1)); done
}
part_flow_d() {
section "integrate runs that flow's own judge reads from their rows"
flow_case f12 bare "" "" "" ""
flow_case f13 bare "gate-arch:1" "fmt:1" "" ""
flow_case f14 bare "keystone-tour:1" "" "gate-arch" ""
flow_case f15 runner "gate-arch:1" "" "" quiet
flow_case f16 bare "gate-arch:1" "" "" tree
flow_case f17 bare "gate-arch:1" "" "" disk
flow_case f18 bare "" "" "" usage
flow_case f19 bare "gate-arch:1" "" "" tip
}
# A gate whose build slot holder dies after gate-compile: the later steps return without running.
holder_dies_case() {
  local gate=$1 launch=$2 rc=0 h prop ok detail job="$1.integrate.20261112T000000Z" launcher=("$integrate") env=()
  h=$(sleep 600 >/dev/null 2>&1 & echo $!); slot_held_by "$h"
  case $launch in runner) launcher=("$orch/gate-step.sh" run "$integrate"); env+=(GATE_FULL=1) ;; esac
  in_stubs FLOW_JOB_ID="$job" "${slot[@]}" STUB_HOLDER_DIES=1 ${env[@]+"${env[@]}"} "${launcher[@]}" "$gate" "1 2" "$tip" >"$scratch/flow.out" 2>&1 || rc=$?
  ! kill -0 "$h" 2>/dev/null || kill "$h"
  expect "$gate $launch holder dies: a gate whose steps did not all run does not exit 0 (got $rc)" [ "$rc" != 0 ]
  while read -r prop ok detail; do expect "$gate $launch holder dies: $prop ($detail)" [ "$ok" = 1 ]; done <<<"$(judge "$job" "$rc" "$scratch/flow.out" "" "" "" holder)"
  grep -E '^(step \[|RED |INTEGRATE|candidate|gate-step)' "$scratch/flow.out" || true
}
part_flow_holder_dies() {
section "integrate runs that flow's own judge reads from their rows"
for launch in bare runner; do holder_dies_case "f4${#launch}" "$launch"; done
}
codes=(1 2 11 12 13 14 100 101) earlies=(tree disk usage tip quiet holder) launches=(bare runner select part)
# Sets $code; a command substitution would draw in a subshell, which bash reseeds, so SEED would not replay it.
draw_code() { if ((RANDOM % 3)); then code=${codes[RANDOM % ${#codes[@]}]}; else code=$((1 + RANDOM % 255)); fi; }
drawn_flow_cases() {
section "integrate runs that flow's own judge reads from their rows"
for k in "$@"; do
  reds="" pre="" kill="" early=""
  for name in "${post[@]}"; do ((RANDOM % 5)) || { draw_code; reds+="$name:$code "; }; done
  ((RANDOM % 7)) || { draw_code; pre="${pre_steps[RANDOM % ${#pre_steps[@]}]}:$code"; }
  ((RANDOM % 7)) || kill=${killable[RANDOM % ${#killable[@]}]}
  ((RANDOM % 6)) || early=${earlies[RANDOM % ${#earlies[@]}]}
  part_sel=""; for name in "${names[@]}"; do ((RANDOM % 2)) || part_sel+="$name "; done; part_sel=${part_sel% }
  flow_case "f$k" "${launches[RANDOM % 4]}" "${reds% }" "$pre" "$kill" "$early"
done
}
part_flow_drawn_a() { drawn_flow_cases 20 21 22 23 24; }
part_flow_drawn_b() { drawn_flow_cases 25 26 27 28 29; }

# Timing runs that flow's own judge reads from their rows.
# One timing run of gate $1 (a gate id no other run uses, so its rows are this run's), launched $2 as in flow_case,
# with the step reds $3 ("<step>:<code> ...") and the failure $4 (tree, usage, shape: the shape env refuses;
# compiled: the build step compiles; holder: the build slot holder dies at timing-gate-build; offshape: the
# record holds one more call, of no recorded target dir, outside CANON).
# The extra call of an offshape case: one call outside CANON, as this tree's shim records it under gate-timing.sh's
# shape env, run from the checkout so the call builds into the checkout's own target dir.
offshape_call() {
  (
    source "$here/cargo-shape-env.sh" gate >/dev/null || exit
    local rec; rec=$(mktemp "$scratch/offshape.XXXXXX")
    cd "$here/.." && in_stubs env HOLON_CARGO_PLAN=1 HOLON_CARGO_RECORD="$rec" "$here/shims/cargo" test -p holon-org-format -E 'test(=t00)' || exit
    cat "$rec"
  )
}
timing_case() {
  local gate=$1 launch=$2 reds=$3 early=$4 rc=0 nv stub="" env=() args prop ok detail holder="" names
  local job="$gate.timing.20261112T000000Z" launcher=("$timing")
  local -x JUDGE_GATE=timing
  # judge reads the declared step names from $names.
  read -ra names <<<"$("$timing" --steps)"
  cp target/gate-logs/g1-cargo-calls.jsonl "target/gate-logs/$gate-cargo-calls.jsonl"
  if [ "$early" = offshape ]; then
    local call
    if ! call=$(offshape_call) || [ -z "$call" ]; then
      expect "$gate offshape: the shape env dump gives the extra call (got '$call')" false
      return 0
    fi
    echo "$call" >>"target/gate-logs/$gate-cargo-calls.jsonl"
  fi
  for nv in $reds; do stub+="just:${nv%%:*}=${nv#*:} "; done
  args=("$gate" "1 2" "$tip")
  case $early in
    tree) args[2]=$(cid main) ;;
    usage) args=("$gate" "1 2") ;;
    shape) env+=(HOLON_BUILD_TIME=1) ;;
    compiled) env+=(BUILD_OUT="   Compiling holon v0.1.0") ;;
    holder) holder=$(sleep 600 >/dev/null 2>&1 & echo $!); slot_held_by "$holder"; env+=("${slot[@]}" STUB_HOLDER_DIES=1) ;;
  esac
  case $launch in
    runner) launcher=("$orch/gate-step.sh" run "$timing"); env+=(GATE_FULL=1) ;;
    select) printf '* every-step\n' >"$scratch/select-all"; env+=(GATE_SELECT=1 GATE_SELECTED="$scratch/select-all") ;;
    part)
      : >"$scratch/select-part"; for nv in $part_sel; do echo "$nv drawn" >>"$scratch/select-part"; done
      env+=(GATE_SELECT=1 GATE_SELECTED="$scratch/select-part"); local -x JUDGE_SELECTED="$part_sel" ;;
  esac
  in_stubs FLOW_JOB_ID="$job" STUB_EXIT="$stub" ${env[@]+"${env[@]}"} "${launcher[@]}" "${args[@]}" >"$scratch/flow.out" 2>&1 || rc=$?
  [ -z "$holder" ] || ! kill -0 "$holder" 2>/dev/null || kill "$holder"
  [ "$launch" != part ] || launch="part[$part_sel]"
  local what="$gate $launch reds=[$reds] early=[$early]" verdict jrc=0
  verdict=$(judge "$job" "$rc" "$scratch/flow.out" "$reds" "" "" "$early") || jrc=$?
  expect "$what: the judge ran (exit $jrc)" [ "$jrc" = 0 ]
  while read -r prop ok detail; do expect "$what: $prop ($detail)" [ "$ok" = 1 ]; done <<<"$verdict"
}
part_timing_a() {
section "timing runs that flow's own judge reads from their rows"
record_g1
timing_case t1 bare "timing-gate:1" ""
timing_case t2 bare "timing-gate:3" ""
k=0 part_sel="timing-gate-build timing-gate"
for code in 1 2 3 10 11 12 13 14 100 101; do timing_case "t3c$code" "${launches[k % 4]}" "timing-gate:$code" ""; k=$((k + 1)); done
}
part_timing_b() {
section "timing runs that flow's own judge reads from their rows"
record_g1
timing_case t4 bare "timing-gate-build:101" ""
timing_case t5 runner "timing-gate-build:101" compiled
timing_case t6 bare "" compiled
timing_case t7 bare "" holder
timing_case t8 runner "" holder
timing_case t9 bare "timing-gate:1" tree
timing_case t10 bare "" usage
timing_case t11 bare "timing-gate:1" shape
part_sel="timing-gate"; timing_case t12 part "timing-gate:1" holder
part_sel="timing-gate-build"; timing_case t13 part "timing-gate-build:1" ""
part_sel=""; timing_case t14 part "" ""
timing_case t15 runner "timing-gate-build:1" holder
timing_case t16 select "timing-gate:1" ""
timing_case t17 bare "" ""
timing_case t18 runner "" offshape
timing_case t19 select "timing-gate:1" offshape
timing_case t30 runner "timing-gate-build:1" offshape
part_sel="timing-gate"; timing_case t31 part "" offshape
}
part_timing_drawn() {
section "timing runs that flow's own judge reads from their rows"
record_g1
codes+=(3 10) earlies=(tree usage shape compiled holder offshape)
# Both reds.
timing_case t32 "${launches[SEED % 3]}" "timing-gate:${codes[SEED % ${#codes[@]}]}" offshape
read -ra timing_names <<<"$("$timing" --steps)"
for k in 20 21 22 23 24 25 26 27 28 29; do
  reds="" early=""
  for name in "${timing_names[@]}"; do ((RANDOM % 3)) || { draw_code; reds+="$name:$code "; }; done
  ((RANDOM % 4)) || early=${earlies[RANDOM % ${#earlies[@]}]}
  part_sel=""; for name in "${timing_names[@]}"; do ((RANDOM % 2)) || part_sel+="$name "; done; part_sel=${part_sel% }
  timing_case "t$k" "${launches[RANDOM % 4]}" "${reds% }" "$early"
done
}

# Reruns of a red gate's failed tests, judged by flow's own accept.
fixtures="$here/gate-rerun-fixtures" rstubs="$scratch/rerun-stubs" rprobe="$scratch/rerun-probe.log"
mkdir -p "$rstubs"
# Wrappers in front of the stubs above; each call also goes to $RERUN_PROBE with the rerun's narrowing variables.
# A red test step prints the output of its tool:
#   STUB_FAIL_TESTS="<binary-id> <test>;..."  nextest writes the junit file of those failures and exits 100
#   STUB_JUNIT=<file>                         nextest leaves that junit file and exits 100
#   STUB_HAND="<case>,...|none|crash:<case>,...|..."  hand-authored: one shard each, `none` names no case, `crash:` dies by a signal
#   STUB_SMOKE="pbt:<test>,...|shape|reach"   keystone-smoke: a red PBT, a red shape case, or a shape case short of its reach
#   STUB_TOUR="<test>,...|crash"              keystone-tour: red tests, or a binary killed after one red test, before its result
#   STUB_WINDOWED="red|hung:<unit>;..."       windowed-gate.py's settled verdicts; its ids follow its own rule
#   STUB_<HAND|SMOKE|TOUR>_LOG=<file>         the step prints that real log and fails
# STUB_RERUN_RED makes every test call fail; it is set only for a rerun.
cat > "$rstubs/cargo" <<'EOF'
#!/usr/bin/env bash
"$RSTUB_BASE/cargo" "$@" || exit
echo "cargo $*" >> "$RERUN_PROBE"
[ "${1:-} ${2:-}" = "nextest run" ] || exit 0
junit=target/nextest/load-tolerant/junit.xml
mkdir -p "${junit%/*}"
if [ -n "${STUB_JUNIT:-}" ]; then cp "$STUB_JUNIT" "$junit"; exit 100; fi
fails=${STUB_FAIL_TESTS:-}
[ -z "${STUB_RERUN_RED:-}" ] || fails="holon-integration-tests::integration org_suite::red_again"
[ -n "$fails" ] || exit 0
python3 - "$junit" "$fails" <<'PY'
import sys
junit, fails = sys.argv[1], sys.argv[2].split(";")
cases = "".join(f'<testcase name="{t}" classname="{b}"><failure message="stub" type="test failure with exit code 101"/></testcase>'
                for b, t in (f.split(" ") for f in fails))
open(junit, "w").write(f'<?xml version="1.0" encoding="UTF-8"?><testsuites name="nextest-run" tests="9" failures="{len(fails)}" errors="0">'
                       f'<testsuite name="stub" tests="9" failures="{len(fails)}" errors="0">{cases}</testsuite></testsuites>')
for f in fails:
    print(f"        FAIL [   1.000s] {f}")
PY
exit 100
EOF
cat > "$rstubs/just" <<'EOF'
#!/usr/bin/env bash
case " $* " in *" --evaluate "*) exec "$RSTUB_BASE/just" "$@" ;; esac
"$RSTUB_BASE/just" "$@" || exit
echo "just $* | case=${HOLON_HAND_AUTHORED_CASE-unset} | units=$(paste -sd, - <<<"${WINDOWED_GATE_UNITS-}")" >> "$RERUN_PROBE"
[ -z "${STUB_RERUN_RED:-}" ] || { echo "stub: red again"; exit 101; }
# libtest's output of one test binary whose failed tests are the comma list $1.
libtest() {
  local t n=0
  echo "     Running tests/main.rs (target/debug/deps/integration-0)"
  for t in ${1//,/ }; do echo "test $t ... FAILED"; n=$((n + 1)); done
  if [ "$n" = 0 ]; then echo "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 9 filtered out; finished in 1.00s"; return; fi
  printf '\nfailures:\n\nfailures:\n'
  for t in ${1//,/ }; do echo "    $t"; done
  echo; echo "test result: FAILED. 3 passed; $n failed; 0 ignored; 0 measured; 9 filtered out; finished in 1.00s"
}
case ${1:-} in
  hand-authored)
    [ -z "${STUB_HAND_LOG:-}" ] || { cat "$STUB_HAND_LOG"; exit 1; }
    [ -n "${STUB_HAND:-}" ] || exit 0
    k=0; IFS='|' read -ra shards <<<"$STUB_HAND"
    for s in "${shards[@]}"; do
      echo "== hand-authored shard $k (exit 101): target/gate-logs/pbt-hand-authored-shard-$k.log =="
      c=${s#crash:}
      [ "$c" = none ] || for c in ${c//,/ }; do echo "[hand-authored regression] RED case \"$c\""; done
      # crash:<cases>: the replay process dies by a signal in a later case, after naming these, before its result.
      [ "${s#crash:}" = "$s" ] || echo "  process didn't exit successfully: \`integration-0\` (signal: 6, SIGABRT: process abort signal)"
      [ "${s#crash:}" != "$s" ] || [ "$s" = none ] || libtest hand_authored_regressions::hand_authored_keystone_regressions
      s=${s#crash:}
      echo "HAND-AUTHORED RED: shard $k exit 101, red cases: ${s/#none/none, see the log}, log: target/gate-logs/pbt-hand-authored-shard-$k.log"
      k=$((k + 1))
    done
    exit 1 ;;
  keystone-smoke)
    [ -z "${STUB_SMOKE_LOG:-}" ] || { cat "$STUB_SMOKE_LOG"; exit 1; }
    case ${STUB_SMOKE:-} in
      "") exit 0 ;;
      pbt:*) libtest "${STUB_SMOKE#pbt:}"; exit 101 ;;
      shape) libtest ""; echo "[hand-authored regression] RED case \"$STUB_SHAPE_CASE\""; libtest hand_authored_regressions::hand_authored_keystone_regressions; exit 101 ;;
      reach) libtest ""; libtest ""; echo "FAIL: the shape case did not reach both shape invariants (see target/gate-logs/keystone-smoke-shape.log)."; exit 1 ;;
    esac ;;
  keystone-tour)
    [ -z "${STUB_TOUR_LOG:-}" ] || { cat "$STUB_TOUR_LOG"; exit 101; }
    case ${STUB_TOUR:-} in
      "") exit 0 ;;
      crash) echo "     Running tests/main.rs (target/debug/deps/integration-0)"; echo "test keystone_tour::tour_a ... FAILED"
             echo "error: test failed, to rerun pass \`--test integration\`"
             echo "  process didn't exit successfully: \`integration-0\` (signal: 9, SIGKILL: kill)"; exit 101 ;;
      *) libtest "$STUB_TOUR"; exit 101 ;;
    esac ;;
  windowed-gate)
    [ -n "${STUB_WINDOWED:-}" ] || exit 0
    IFS=';' read -ra verdicts <<<"$STUB_WINDOWED"
    for v in "${verdicts[@]}"; do echo "  FAIL: ${v%%:*} ${v#*:}"; done
    [ -z "${GATE_IDS_FILE:-}" ] || [[ ";$STUB_WINDOWED" == *";hung:"* ]] || for v in "${verdicts[@]}"; do echo "failed ${v#*:}" >> "$GATE_IDS_FILE"; done
    exit 1 ;;
esac
EOF
chmod +x "$rstubs"/*
in_rstubs() { in_stubs env RSTUB_BASE="$stubs" RERUN_PROBE="$rprobe" STUB_SHAPE_CASE="$shape_case" PATH="$rstubs:$stubs:$PATH" "$@"; }
shape_case=$("$real_just" --justfile "$here/../justfile" --evaluate SHAPE_CASE)
# The red steps run on a tip whose target check fails under STUB_LEFTOVERS; the gate scripts call it from the checkout.
rerun_tree() {
jj new --quiet "$tip"
printf '#!/bin/sh\n[ -z "${STUB_LEFTOVERS:-}" ]\n' > scripts/check-target-leftovers.sh
chmod +x scripts/check-target-leftovers.sh
jj commit --quiet -m 'stub target check'
tip2=$(cid @-)
jj new --quiet "$tip2" -m other; printf 'other\n' > other; jj commit --quiet -m other
tip3=$(cid @-)
jj new --quiet "$tip2"
}
# Prints "<property> <0|1> <detail>" for the gate job $1 (exit $2) and the rerun job $3 (exit $4) of rerun log $5, with the
# hold $6 (cover | none | open), the rerun started $7 (after | before) the hold returned, the rerun's tests $8 (pass | note |
# novel: red again, then classified), and the mutation $9 of the rerun's input; the gate ran with the STUB_* knobs in the env.
judge_rerun() {
  python3 - "$@" "$tip2" "$home/.cache/holon-build" "$HOME/.claude/skills/gh-kanban" "$rprobe" "$shape_case" <<'PY'
import json, os, re, sys
from datetime import datetime, timedelta, timezone
job, rc, rjob, rrc, out, hold, when, again, mutation, tip, logs, flow, probe, shape = sys.argv[1:]
sys.path.insert(0, flow)
from flow.gate_rerun import accept
from flow.model import Refused

FIXTURE_IDS = {
    "hand-authored-three-red-shards.txt": [
        "crash-restore-a-file-equal-to-its-moved-merge-base-with-a-write-owed-is-disclosed-with-a-copy",
        "hm4-a-crash-over-a-file-only-behind-its-store-keeps-the-stores-edit",
        "hm4-a-crash-over-an-id-less-file-re-stamps-its-ids-at-boot",
        "wbs-an-empty-org-block-survives-write-back-and-a-crash-restart"],
    "extra-nextest-seven-failures.junit.xml": [f"holon-integration-tests::integration {t}" for t in (
        "advice_live_mcp_gate::advice_live_mcp_gate",
        "boot_suite::mcp_mirrored_entity_write_authority::mirrored_entity_keeps_the_connector_as_its_only_write_authority",
        "catalog_suite::advice_dismiss_prod_session_wiring::prod_session_dispatches_dismiss_advice",
        "catalog_suite::advice_step4_red::advice_step6_synthesis_weave_and_dismiss_green",
        "catalog_suite::logseq_parity_replay::logseq_parity_corpus_replay",
        "frontend_suite::tour_spike::tour_spike_parses_advances_and_gates_on_real_engine",
        "two_instance_composed_pbt::two_instance_composed_pbt")],
    "keystone-tour-one-failed.txt": ["holon-integration-tests::integration keystone_tour::keystone_tour"],
    "keystone-smoke-pbt-failed.txt": ["test general_e2e_composed_pbt::general_e2e_composed_pbt", f"case {shape}"],
}
CLASSIFIED = {"extra-nextest", "hand-authored", "keystone-smoke"}
env = os.environ.get
fixture = lambda var: FIXTURE_IDS[os.path.basename(env(var))]


def model():
    """{red step: its failed ids, or None when its red names no complete list}, from the knobs alone."""
    want, exits = {}, dict(kv.split("=") for kv in env("STUB_EXIT", "").split())
    if env("STUB_JUNIT"):
        want["extra-nextest"] = fixture("STUB_JUNIT")
    elif "cargo:nextest" in exits:
        want["extra-nextest"] = None
    elif env("STUB_FAIL_TESTS"):
        want["extra-nextest"] = None if env("STUB_LEFTOVERS") else sorted(env("STUB_FAIL_TESTS").split(";"))
    elif env("STUB_LEFTOVERS"):
        want["extra-nextest"] = None
    if env("STUB_HAND_LOG"):
        want["hand-authored"] = fixture("STUB_HAND_LOG")
    elif env("STUB_HAND"):
        shards = env("STUB_HAND").split("|")
        want["hand-authored"] = None if any(s == "none" or s.startswith("crash:") for s in shards) else sorted({c for s in shards for c in s.split(",")})
    if env("STUB_SMOKE_LOG"):
        want["keystone-smoke"] = fixture("STUB_SMOKE_LOG")
    elif smoke := env("STUB_SMOKE"):
        want["keystone-smoke"] = (None if smoke == "reach" else [f"case {shape}"] if smoke == "shape"
                                  else [f"test {t}" for t in smoke[4:].split(",")] + [f"case {shape}"])
    if env("STUB_TOUR_LOG"):
        want["keystone-tour"] = fixture("STUB_TOUR_LOG")
    elif tour := env("STUB_TOUR"):
        want["keystone-tour"] = None if tour == "crash" else [f"holon-integration-tests::integration {t}" for t in tour.split(",")]
    if win := env("STUB_WINDOWED"):
        verdicts = [v.split(":", 1) for v in win.split(";")]
        want["windowed-gate"] = None if any(k == "hung" for k, _ in verdicts) else [u for _, u in verdicts]
    for key in exits:
        if key.startswith("just:"):
            want[key[5:]] = None
    return {k: (sorted(v) if v is not None else None) for k, v in want.items()}


def read(name):
    path = os.path.join(logs, name)
    return [json.loads(l) for l in open(path)] if os.path.exists(path) else []


rows, ends = read("gate-steps.jsonl"), read("gate-ends.jsonl")
want = model()
red = [r for r in rows if r.get("job") == job and not r.get("skipped") and r["exit"] != 0]
print("gate-red", int(int(rc) == 1 and sorted(r["name"] for r in red) == sorted(want)),
      f"gate exit {rc}, red steps {sorted(r['name'] for r in red)}, drawn {sorted(want)}")
got_ids = {r["name"]: sorted(r["failed"]) if "failed" in r else None for r in red}
print("failed-ids", int(got_ids == want), f"rows {got_ids}, drawn {want}")

at = lambda s: datetime.strptime(s, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=timezone.utc)
iso = lambda t: t.strftime("%Y-%m-%dT%H:%M:%SZ")
t1 = min((at(r["start"]) for r in red), default=at("2020-01-01T00:00:00Z")) - timedelta(seconds=60)
t2 = max((at(r["end"]) for r in red), default=at("2020-01-01T00:00:00Z")) + timedelta(seconds=60)
span = {"cover": f"{iso(t1)} to {iso(t2)}", "none": "2020-01-01T00:00:00Z to 2020-01-01T00:10:00Z", "open": f"{iso(t1)} to open"}[hold]
gate = {"jobId": job, "exit": int(rc), "signal": None, "reason": f"overlapped quiet hold by pid 4242 ({span})"}
complete = all(v is not None for v in want.values())
ok_again = again == "pass" or (again == "note" and set(want) <= CLASSIFIED)
expected = "accepted" if complete and hold == "cover" and when == "after" and mutation == "none" and ok_again else "refused"


def verdict(rerun):
    try:
        accept(gate, rerun, rows, ends, [], tip, False, (1,), None)
        return "accepted", None
    except Refused as e:
        return "refused", str(e)


got, why = verdict({"jobId": rjob, "exit": int(rrc), "signal": None, "reason": None})
print("accept", int(got == expected), f"want {expected}, got {got} {why or ''} (rerun exit {rrc})")
if not complete:
    _, why = verdict({"jobId": rjob, "exit": 0, "signal": None, "reason": None})
    print("no-ids-refused", int(int(rrc) == 2 and "lists no failed test ids" in (why or "")),
          f"rerun exit {rrc} (want 2); a green rerun is refused with: {why}")
if complete and mutation == "none":
    again_rows = {r["name"]: (r.get("tip"), sorted(r.get("only", []))) for r in rows if r.get("job") == rjob}
    print("rerun-rows", int(again_rows == {k: (tip, v) for k, v in want.items()}), f"rows {again_rows}, want {want}")
    kinds, bad = set(), []
    for line in open(probe).read().splitlines():
        # A cargo line holds the filter set's own ` | `; only a just line carries fields.
        call, *rest = [line] if line.startswith("cargo ") else line.split(" | ")
        fields = dict(f.split("=", 1) for f in rest)
        if call.startswith("cargo nextest run "):
            kinds.add("extra-nextest")
            terms = set(re.search(r" --no-tests=fail -E (.*) --workspace ", call)[1].split(" | "))
            ok = terms == {f"(binary_id(={i.split(' ')[0]}) & test(={i.split(' ')[1]}))" for i in want["extra-nextest"]}
        elif call.startswith("just hand-authored"):
            kinds.add("hand-authored")
            ok = call == "just hand-authored" and sorted(fields["case"].split(",")) == want["hand-authored"]
        elif call.startswith("just pbt general 1 --exact ") or call == "just keystone-smoke-shape":
            kinds.add("keystone-smoke")
            ids = want["keystone-smoke"]
            ok = (call == "just keystone-smoke-shape" and f"case {shape}" in ids) or \
                 sorted(f"test {t}" for t in call.split()[5:]) == [i for i in ids if i.startswith("test ")]
        elif call.startswith("just keystone-tour"):
            kinds.add("keystone-tour")
            ok = call.split()[2] == "--exact" and sorted(call.split()[3:]) == [i.split(" ")[1] for i in want["keystone-tour"]]
        elif call == "just windowed-gate":
            kinds.add("windowed-gate")
            ok = sorted(fields["units"].split(",")) == want["windowed-gate"]
        else:
            ok = call.startswith("cargo ") and " nextest " not in call
        if not ok:
            bad.append(line)
    print("narrowed", int(not bad and kinds == set(want)), f"calls not narrowed to the ids: {bad}; steps rerun {sorted(kinds)}, red {sorted(want)}")
    text = open(out).read()
    print("disclosed", int(bool(re.search(r"^gate-integrate.sh rerun: .*; rerun draws fresh cases$", text, re.M))), "the rerun log line")
PY
}
# A shuffled draw of 1..$1 distinct members of the other arguments into $picked; no subshell, so SEED replays it.
pick() {
  local max=$1 i j t; shift; picked=("$@")
  for ((i = ${#picked[@]} - 1; i > 0; i--)); do j=$((RANDOM % (i + 1))); t=${picked[i]}; picked[i]=${picked[j]}; picked[j]=$t; done
  picked=("${picked[@]:0:$((1 + RANDOM % max))}")
}
join_by() { local IFS=$1; shift; echo "$*"; }
pool_tests=("holon-integration-tests::integration org_suite::a" "holon-integration-tests::integration org_suite::a_b" "holon-loro iroh_advertiser::tests::a_b"
  "holon::bin/holon cli::parses" "holon-integration-tests::integration two_instance_composed_pbt::two_instance_composed_pbt")
# Turns one drawn shard into a replay that died by a signal after naming its cases, now and then.
draw_hand_crash() { local i=$((RANDOM % ${#shards[@]})); ((RANDOM % 3)) || [ "${shards[i]}" = none ] || shards[i]="crash:${shards[i]}"; }
pool_cases=(a-b a-b-c hm4-a-crash-over-an-id-less-file-re-stamps-its-ids-at-boot wbs-an-empty-org-block)
pool_tour=(keystone_tour::keystone_tour keystone_tour::tour_a keystone_tour::tour_ab)
pool_units=("holon-gpui" "holon-gpui::main quick_open" "holon-gpui::main quick_open_returns_focus_windowed")
pool_smoke=(general_e2e_composed_pbt::general_e2e_composed_pbt general_e2e_composed_pbt::general_e2e_composed_pbt_live_mcp)
junit_now="$integ/target/nextest/load-tolerant/junit.xml"
# Leaves a junit file of an earlier run, older than any step's start.
old_junit() { mkdir -p "${junit_now%/*}"; cp "$fixtures/extra-nextest-seven-failures.junit.xml" "$junit_now"; touch -t 202001010000 "$junit_now"; }
# One gate run of gate $1 under its runner with the knobs in $knobs, then a rerun of it (mutation $5: none, or a rerun
# of the sibling run with the knobs in $mknobs, on another tip, ...) with hold $2, start $3 and tests $4 (see judge_rerun).
rerun_flow_case() {
  local gate=$1 hold=$2 when=$3 again=$4 mutation=$5 rc=0 rrc=0 ts prop ok detail renv=() verdict
  local job="$1.integrate.20261112T000000Z" target rgate=$1 rtip=$tip2
  local what="$gate rerun knobs=[${knobs[*]}] hold=$hold $when again=$again mutation=$mutation${mknobs[*]:+ [${mknobs[*]}]}"
  in_rstubs FLOW_JOB_ID="$job" GATE_FULL=1 ${knobs[@]+"${knobs[@]}"} "$orch/gate-step.sh" run "$integrate" "$gate" "1 2" "$tip2" >"$scratch/rerun-gate.out" 2>&1 || rc=$?
  target=$job
  if [ "${#mknobs[@]}" -gt 0 ]; then
    rgate=${gate}m target="${gate}m.integrate.20261112T000000Z"
    in_rstubs FLOW_JOB_ID="$target" GATE_FULL=1 "${mknobs[@]}" "$orch/gate-step.sh" run "$integrate" "$rgate" "1 2" "$tip2" >/dev/null 2>&1 || true
  fi
  [ "$mutation" != tip ] || { rtip=$tip3; jj new --quiet "$tip3"; }
  if [ "$when" = after ]; then ts=$(date -u -v+2H +%Y%m%dT%H%M%SZ); else ts=$(date -u -v-1H +%Y%m%dT%H%M%SZ); fi
  [ "$again" = pass ] || renv+=(STUB_RERUN_RED=1)
  [ "$again" != note ] || renv+=(STUB_CLASSIFY=note)
  : > "$rprobe"
  in_rstubs FLOW_JOB_ID="$gate.rerun.$ts" ${renv[@]+"${renv[@]}"} "$integrate" rerun "$rgate" "$rtip" "$target" >"$scratch/rerun.out" 2>&1 || rrc=$?
  [ "$mutation" != tip ] || jj new --quiet "$tip2"
  local jrc=0
  verdict=$( (export ${knobs[@]+"${knobs[@]}"}; judge_rerun "$job" "$rc" "$gate.rerun.$ts" "$rrc" "$scratch/rerun.out" "$hold" "$when" "$again" "$mutation") ) || jrc=$?
  expect "$what: the judge ran (exit $jrc)" [ "$jrc" = 0 ]
  while read -r prop ok detail; do expect "$what: $prop ($detail)" [ "$ok" = 1 ]; done <<<"$verdict"
  [ "$jrc" = 0 ] && ! awk '$2 == 0 { f = 1 } END { exit !f }' <<<"$verdict" || { tail -n 15 "$scratch/rerun-gate.out"; cat "$scratch/rerun.out"; }
}
r1="${pool_tests[0]}" r2="${pool_tests[2]}"
part_rerun_a() {
section "reruns of a red gate's failed tests, judged by flow's own accept"
rerun_tree
knobs=(STUB_HAND_LOG="$fixtures/hand-authored-three-red-shards.txt") mknobs=(); rerun_flow_case r1 cover after pass none
knobs=(STUB_JUNIT="$fixtures/extra-nextest-seven-failures.junit.xml"); rerun_flow_case r2 cover after pass none
knobs=(STUB_TOUR_LOG="$fixtures/keystone-tour-one-failed.txt"); rerun_flow_case r3 cover after pass none
knobs=(STUB_SMOKE_LOG="$fixtures/keystone-smoke-pbt-failed.txt"); rerun_flow_case r4 cover after pass none
knobs=(STUB_FAIL_TESTS="$r1;$r2" STUB_LEFTOVERS=1); rerun_flow_case r5 cover after pass none
old_junit; knobs=(STUB_EXIT=cargo:nextest=101); rerun_flow_case r6 cover after pass none
}
part_rerun_b() {
section "reruns of a red gate's failed tests, judged by flow's own accept"
rerun_tree
mknobs=()
knobs=(STUB_HAND="a-b|none"); rerun_flow_case r7 cover after pass none
knobs=(STUB_SMOKE=reach); rerun_flow_case r8 cover after pass none
knobs=(STUB_TOUR=crash); rerun_flow_case r9 cover after pass none
knobs=(STUB_WINDOWED="red:holon-gpui;hung:holon-gpui::main quick_open"); rerun_flow_case r10 cover after pass none
knobs=(STUB_WINDOWED="red:holon-gpui::main quick_open;red:holon-gpui"); rerun_flow_case r11 cover after pass none
knobs=(STUB_HAND="a-b,a-b-c|wbs-an-empty-org-block" STUB_FAIL_TESTS="$r1"); rerun_flow_case r12 cover after pass none
}
part_rerun_c() {
section "reruns of a red gate's failed tests, judged by flow's own accept"
rerun_tree
mknobs=()
knobs=(STUB_EXIT=just:gate-arch=1 STUB_FAIL_TESTS="$r1"); rerun_flow_case r13 cover after pass none
knobs=(STUB_FAIL_TESTS="$r1;$r2") mknobs=(STUB_FAIL_TESTS="$r1"); rerun_flow_case r14 cover after pass fewer
knobs=(STUB_FAIL_TESTS="$r1") mknobs=(); rerun_flow_case r15 cover after pass tip
knobs=(STUB_SMOKE=shape STUB_FAIL_TESTS="$r2"); rerun_flow_case r16 cover after note none
knobs=(STUB_TOUR=keystone_tour::tour_a); rerun_flow_case r17 cover after note none
knobs=(STUB_HAND="a-b|crash:a-b-c"); rerun_flow_case r18 cover after pass none
}
part_rerun_d() {
section "reruns of a red gate's failed tests, judged by flow's own accept"
rerun_tree
knobs=(STUB_FAIL_TESTS="$r1;$r2") mknobs=(STUB_FAIL_TESTS="$r1;${r2}_near"); rerun_flow_case r40 cover after pass other
mknobs=(STUB_FAIL_TESTS="$r1;$r2;holon-loro sync::one_more"); rerun_flow_case r41 cover after pass extra
knobs=(STUB_FAIL_TESTS="$r1" STUB_HAND=a-b) mknobs=(STUB_FAIL_TESTS="$r1"); rerun_flow_case r42 cover after pass missing-step
knobs=(STUB_FAIL_TESTS="$r1") mknobs=(STUB_FAIL_TESTS="$r1" STUB_TOUR=keystone_tour::tour_a); rerun_flow_case r43 cover after pass extra-step
mknobs=(); rerun_flow_case r44 cover before pass none
rerun_flow_case r45 open after pass none
}
mutations=(none none none fewer other extra missing-step extra-step tip)
drawn_reruns() {
section "reruns of a red gate's failed tests, judged by flow's own accept"
rerun_tree
for k in "$@"; do
  knobs=() mknobs=() stub_exit=""
  mutation=${mutations[RANDOM % ${#mutations[@]}]}
  case $mutation in none | tip) ;; missing-step) pick 2 "${pool_tests[@]}"; knobs+=(STUB_FAIL_TESTS="$(join_by ';' "${picked[@]}")" STUB_HAND=a-b) ;;
    *) pick 3 "${pool_tests[@]}"; [ "${#picked[@]}" -ge 2 ] || picked+=("holon-loro sync::second"); knobs+=(STUB_FAIL_TESTS="$(join_by ';' "${picked[@]}")") ;;
  esac
  if [ "$mutation" = none ] || [ "$mutation" = tip ]; then
    if ! ((RANDOM % 2)); then
      pick 3 "${pool_tests[@]}"; knobs+=(STUB_FAIL_TESTS="$(join_by ';' "${picked[@]}")")
      case $((RANDOM % 4)) in 0) knobs+=(STUB_LEFTOVERS=1) ;; 1) old_junit; knobs=("${knobs[@]:0:${#knobs[@]}-1}"); stub_exit+="cargo:nextest=101 " ;; esac
    fi
    if ! ((RANDOM % 3)); then
      shards=() n=$((1 + RANDOM % 3))
      for ((i = 0; i < n; i++)); do pick 2 "${pool_cases[@]}"; shards+=("$(join_by , "${picked[@]}")"); done
      ((RANDOM % 4)) || shards+=(none)
      draw_hand_crash
      knobs+=(STUB_HAND="$(join_by '|' "${shards[@]}")")
    fi
    if ! ((RANDOM % 4)); then
      case $((RANDOM % 3)) in 0) pick 2 "${pool_smoke[@]}"; knobs+=(STUB_SMOKE="pbt:$(join_by , "${picked[@]}")") ;; 1) knobs+=(STUB_SMOKE=shape) ;; 2) knobs+=(STUB_SMOKE=reach) ;; esac
    fi
    if ! ((RANDOM % 4)); then
      if ((RANDOM % 4)); then pick 2 "${pool_tour[@]}"; knobs+=(STUB_TOUR="$(join_by , "${picked[@]}")"); else knobs+=(STUB_TOUR=crash); fi
    fi
    if ! ((RANDOM % 4)); then
      pick 2 "${pool_units[@]}"; verdicts=()
      for u in "${picked[@]}"; do if ((RANDOM % 4)); then verdicts+=("red:$u"); else verdicts+=("hung:$u"); fi; done
      knobs+=(STUB_WINDOWED="$(join_by ';' "${verdicts[@]}")")
    fi
    ((RANDOM % 8)) || stub_exit+="just:gate-arch=1 "
    [ -n "$stub_exit" ] || [ "${#knobs[@]}" -gt 0 ] || knobs+=(STUB_FAIL_TESTS="${pool_tests[RANDOM % ${#pool_tests[@]}]}")
    [ -z "$stub_exit" ] || knobs+=(STUB_EXIT="${stub_exit% }")
  fi
  failing=${knobs[0]#STUB_FAIL_TESTS=}
  case $mutation in
    fewer) mknobs=(STUB_FAIL_TESTS="${failing%;*}") ;;
    other) mknobs=(STUB_FAIL_TESTS="${failing}_near") ;;
    extra) mknobs=(STUB_FAIL_TESTS="$failing;holon-loro sync::one_more") ;;
    missing-step) mknobs=(STUB_FAIL_TESTS="$failing") ;;
    extra-step) mknobs=(STUB_FAIL_TESTS="$failing" STUB_TOUR=keystone_tour::tour_a) ;;
  esac
  holds=(cover cover cover none open) whens=(after after after before) agains=(pass pass note novel)
  hold=${holds[RANDOM % 5]} when=${whens[RANDOM % 4]} again=${agains[RANDOM % 4]}
  [ "$mutation" = none ] || { hold=cover when=after again=pass; }
  rerun_flow_case "r$k" "$hold" "$when" "$again" "$mutation"
done
}
part_rerun_drawn_a() { drawn_reruns 20 21 22 23; }
part_rerun_drawn_b() { drawn_reruns 24 25 26 27; }

part_rerun_usage() {
section "the rerun's usage errors"
rerun_tree
in_rstubs STUB_FAIL_TESTS="$r1" "$integrate" r1 "1 2" "$tip2" >/dev/null 2>&1 || true
for args in "r1" "r1 $tip2" "r1 ${tip2:0:12} r1.integrate.20261112T000000Z" "r1 $tip2 no.such.job"; do
  rc=0; read -ra a <<<"$args"; in_rstubs "$integrate" rerun "${a[@]}" >"$scratch/rerun-usage.out" 2>&1 || rc=$?
  expect "rerun $args: exits 2 (got $rc)" [ "$rc" = 2 ]
done
expect "a job without red steps is refused by name" grep -q '^RERUN REFUSED: no red step of the gate job no.such.job' "$scratch/rerun-usage.out"
}

# A plain integrate run reuses the steps its tip already passed.
# Each case seeds a fresh step record with earlier rows of some track steps, then runs the gate as a
# flow job does (no GATE_FULL, no GATE_SELECT) or with GATE_FULL=1. A history is
# "<step>:<state>@<tip>,...;..." oldest first:
#   state  green (exit 0, as a step with known reds only) | gone (green, its job log deleted) |
#          red (failed ids, for a test step) | bare (red without ids) | skipped | only (green on a narrowed id list) |
#          sel (green in a selected run, not full: its row carries the selection's reason, not its filter set)
#   tip    same | other (another commit) | at (`@`) | change (a change id) | none (no tip key)
# A red row has exit 101, no verdict of the classifier: test-gate-integrate-reuse.py has the reds by the time limit.
# The oracle: a step is reused iff GATE_FULL is off and its last full, not skipped row on the same commit
# is green with its job log; it runs on exactly the failed ids iff that row is a red test step's with ids.
# A track after the first takes a build seat of its own iff one of its steps runs.
reuse_py() {
  python3 - "$@" <<'PY'
import json, os, sys
mode, d, tip, hist = sys.argv[1:5]
IDS = {"extra-nextest": "holon-integration-tests::integration org_suite::a",
       "keystone-tour": "holon-integration-tests::integration keystone_tour::tour_a",
       "keystone-smoke": "test general_e2e_composed_pbt::general_e2e_composed_pbt",
       "hand-authored": "a-red-case", "windowed-gate": "unit-a"}
# The attestation records that the `just` stub writes.
RECORDS = {"keystone-smoke": ["claimed/StructuralKeyBurst", "claimed/DeliverBlockContent"],
           "projector-lag-lock": ["attested/StructuralKeyBurst"], "windowed-gate": ["attested/DeliverBlockContent"]}
TIPS = {"same": tip, "other": tip[::-1], "at": "@", "change": "k" * 32}
items = [(i, name, *item.split("@")) for i, (name, h) in enumerate(p.split(":") for p in hist.split(";") if p)
         for item in h.split(",")]
rows_path, jobs = f"{d}/gate-steps.jsonl", f"{d}/jobs"
seed_job = lambda k: f"seed.{k}"
if mode == "seed":
    with open(rows_path, "w") as f:
        for k, (i, name, state, t) in enumerate(items):
            row = {"gate": "g0", "cards": "1", "step": i, "name": name, "start": "2026-11-16T00:00:00Z",
                   "end": "2026-11-16T00:01:00Z", "job": seed_job(k), **({"tip": TIPS[t]} if t != "none" else {})}
            if state == "skipped":
                row |= {"skipped": True, "reason": "not selected"}
            else:
                row |= {"wall_s": 60.0, "exit": 101 if state in ("red", "bare") else 0, "cont": True,
                        **({"reason": "changed crates"} if state == "sel" else {"full": True})}
            if state == "red" and name in IDS:
                row["failed"] = [IDS[name]]
            if state == "only":
                row["only"] = [IDS.get(name, "x")]
            f.write(json.dumps(row) + "\n")
            if state != "gone":
                open(f"{jobs}/{seed_job(k)}.log", "w").write("seeded\n")
            kept = f"{d}/gate-attest/{seed_job(k)}/{name}"
            os.makedirs(kept)
            for record in RECORDS.get(name, []):
                os.makedirs(os.path.dirname(f"{kept}/{record}"), exist_ok=True)
                open(f"{kept}/{record}", "w").write("seeded\n")
    sys.exit()
full, rednow, job, rc, probe, *pre = sys.argv[5:]
out = open(f"{d}/out").read().splitlines()
mine = [r for r in map(json.loads, open(rows_path)) if r.get("job") == job]
def expected(name):
    """("reused", seed job) or ("run", ids or None)."""
    counted = [(k, s) for k, (_, n, s, t) in enumerate(items) if n == name and t == "same" and s not in ("skipped", "only", "sel")]
    if full or not counted:
        return "run", None
    k, s = counted[-1]
    if s == "green":
        return "reused", seed_job(k)
    if s == "red" and name in IDS:
        return "run", [IDS[name]]
    return "run", None
ran_red = False
for name in sorted({r["name"] for r in mine} | {n for _, n, _, _ in items} | set(pre)):
    got = [r for r in mine if r["name"] == name]
    print("one-row", int(len(got) == 1), f"{name}: rows {got}")
    if len(got) != 1:
        continue
    r = got[0]
    how, what = ("run", None) if name in pre else expected(name)
    landing = f"== landing [{r['step']}]: {name} =="
    if how == "reused":
        log = f"{jobs}/{what}.log"
        print("reused-row", int(r.get("skipped") is True and r.get("reused_from") == what and r.get("log") == log
                                and r.get("tip") == tip and "wall_s" not in r), f"{name}: from {what}, row {r}")
        print("reused-line", int(f"reused {what} {log}" in out and landing not in out), f"{name}: from {what}")
    else:
        print("ran", int(not r.get("skipped") and "wall_s" in r and landing in out), f"{name}: row {r}")
        print("ids", int(r.get("only") == what), f"{name}: only {r.get('only')}, want {what}")
        ran_red |= name == "extra-nextest" and bool(rednow)
        if name == "windowed-gate":
            units = [l.rstrip("\n").rsplit("units=", 1)[1] for l in open(probe) if l.startswith("just windowed-gate ")]
            print("units", int(units == [",".join(what or [])]), f"windowed-gate units {units}, want {what}")
for t, track in enumerate(os.environ["TRACK_SPEC"].split(";")[1:], 1):
    runs = [e.split(":")[1] for e in track.split() if full or expected(e.split(":")[1])[0] != "reused"]
    seat = any(l.startswith(f"track {t}: build seat after ") for l in out)
    print("seat", int(seat == bool(runs)), f"track {t}: own seat {seat}, steps that run {runs}")
print("verdict", int(int(rc) == (1 if ran_red else 0)), f"exit {rc}, a ran red step: {ran_red}")
PY
}
track_spec=$(sed -n '/^TRACKS=(/,/^)/s/^  "\(.*\)"$/\1/p' "$integrate" | paste -sd ';' -)
reuse_k=0
reuse_case() {
  local full=$1 rednow=$2 hist=$3 rc=0 prop ok detail d job
  reuse_k=$((reuse_k + 1)) d="$scratch/reuse-$reuse_k" job="$job_prefix.reuse.$reuse_k"
  mkdir -p "$d/jobs"
  reuse_py seed "$d" "$tip" "$hist"
  : > "$rprobe"
  in_rstubs HOLON_BUILD_HOLD_LOG="$d/holds.jsonl" FLOW_JOB_ID="$job" FLOW_JOB_LOG="$d/jobs/$job.log" ${full:+GATE_FULL=1} ${rednow:+STUB_RED_NEXTEST=1} \
    "$integrate" g5 "1 2" "$tip" >"$d/out" 2>&1 || rc=$?
  while read -r prop ok detail; do expect "reuse $reuse_k full=${full:-off} red=${rednow:-off} [$hist]: $prop ($detail)" [ "$ok" = 1 ]; done \
    < <(TRACK_SPEC=$track_spec reuse_py judge "$d" "$tip" "$hist" "$full" "$rednow" "$job" "$rc" "$rprobe" fmt deny machete check-android gate-compile)
}
part_reuse_a() {
section "a plain integrate run reuses the steps its tip already passed"
reuse_case "" "" "extra-nextest:green@same"
reuse_case 1 "" "extra-nextest:green@same"
for t in other at change none; do reuse_case "" "" "extra-nextest:green@$t"; done
reuse_case "" "" "extra-nextest:gone@same"
reuse_case "" "" "extra-nextest:red@same"
reuse_case "" 1 "extra-nextest:red@same"
reuse_case "" "" "extra-nextest:bare@same"
reuse_case "" "" "extra-nextest:green@same,red@same"
reuse_case "" "" "extra-nextest:red@same,green@same"
reuse_case "" "" "extra-nextest:green@same,red@other"
}
part_reuse_b() {
section "a plain integrate run reuses the steps its tip already passed"
reuse_case "" "" "extra-nextest:skipped@same"
reuse_case "" "" "extra-nextest:green@same,skipped@same"
reuse_case "" "" "extra-nextest:only@same"
reuse_case "" "" "extra-nextest:green@same,only@same"
reuse_case "" "" "extra-nextest:sel@same"
reuse_case "" "" "extra-nextest:green@same,sel@same"
reuse_case "" "" "windowed-gate:red@same;hand-authored:red@same;keystone-smoke:red@same;keystone-tour:red@same"
reuse_case "" "" "gate-arch:red@same;loro-suite:green@same,bare@same"
reuse_case 1 1 "extra-nextest:green@same;windowed-gate:red@same"
reuse_case "" 1 "extra-nextest:green@same;windowed-gate:green@same"
}
read -ra track_names <<<"$("$integrate" --steps)"; track_names=("${track_names[@]:5}")
states=(green green gone red bare skipped only sel) tips=(same same same other at change none)
drawn_reuses() {
section "a plain integrate run reuses the steps its tip already passed"
for _ in 1 2 3 4 5; do
  hist=""
  for name in "${track_names[@]}"; do
    ((RANDOM % 2)) || continue
    h=""; for ((i = 0; i <= RANDOM % 2; i++)); do h+="${h:+,}${states[RANDOM % 8]}@${tips[RANDOM % 7]}"; done
    hist+="$name:$h;"
  done
  full=""; ((RANDOM % 4)) || full=1
  rednow=""; ((RANDOM % 4)) || rednow=1
  reuse_case "$full" "$rednow" "$hist"
done
}
part_reuse_drawn_a() { drawn_reuses; reuse_case "" "" "$(printf '%s:green@same;' "${track_names[@]}")"; }
part_reuse_drawn_b() { drawn_reuses; }
# The steps before the tracks never take over an earlier run: each one has a green row on this tip, drawn with track steps.
part_reuse_pre() {
section "a plain integrate run reruns every step before the tracks"
read -ra pre_names <<<"$("$integrate" --steps)"; pre_names=("${pre_names[@]:0:5}")
reuse_case "" "" "$(printf '%s:green@same;' "${pre_names[@]}")"
for _ in 1 2 3; do
  hist=""
  for name in "${pre_names[@]}" "${track_names[@]}"; do ((RANDOM % 2)) || hist+="$name:green@same;"; done
  reuse_case "" "" "${hist:-check-android:green@same;}"
done
}

part_tracks() {
section "each track alone"
: > "$probe"
rc=0; tracks_alone || rc=$?
expect "every track exits 0 (got $rc)" [ "$rc" = 0 ]
expect "the loaded-red steps run under the hold" held_by $$
expect "no other step runs under it" held_by_none_other
expect "the hold is released" [ ! -e "$marker" ]
expect "warns of no expired hold" [ -z "$(grep 'quiet hold may have expired' "$scratch/tracks.out")" ]

section "the quiet track whose step outlives the hold's age limit"
rc=0; in_stubs "${g4[@]}" GATE_SEAT_ASKED_AT="$(date +%s)" GATE_QUIET_MAX_AGE_S=1 STUB_SLEEP=windowed-gate "$integrate" --track 1 >"$scratch/track-expired.out" 2>&1 || rc=$?
expect "exits 0 (got $rc)" [ "$rc" = 0 ]
expect "names the time after which reds may be load reds" grep -qE '^quiet hold may have expired; reds after [0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:]{8}Z may be load reds$' "$scratch/track-expired.out"

section "the quiet track while another job holds the hold"
sleep 60 & other=$!
HOME="$home" "$orch/with-build-slot.sh" --quiet-hold "$other" 2>/dev/null
(sleep 1; HOME="$home" "$orch/with-build-slot.sh" --quiet-release "$other" 2>/dev/null) &
: > "$probe"
rc=0; in_stubs "${g4[@]}" GATE_SEAT_ASKED_AT="$(date +%s)" "$integrate" --track 1 >"$scratch/track-wait.out" 2>&1 || rc=$?
kill "$other"; wait
expect "waits for the release and exits 0 (got $rc)" [ "$rc" = 0 ]
expect "then runs its steps under its own hold" held_by $$

}

part_select() {
selected="$scratch/selected"
section "the integrate run of a batch that selects two steps"
printf 'fmt tree-check\nkeystone-tour crate-reached\n' > "$selected"
: > "$probe"
rc=0; in_stubs GATE_SELECT=1 GATE_SELECTED="$selected" "$orch/gate-step.sh" run "$integrate" g7 "1 2" "$tip" >"$scratch/integrate-selected.out" 2>&1 || rc=$?
expect "exits 0 (got $rc)" [ "$rc" = 0 ]
[ "$rc" = 0 ] || tail -n 20 "$scratch/integrate-selected.out"
# The scripts evaluate justfile variables; every other call is a step's.
step_calls=$(grep -v -- ' --evaluate ' "$probe")
expect "runs only the selected steps (got: $(cut -d'|' -f1 <<<"$step_calls" | tr '\n' ','))" \
  [ "$(cut -d'|' -f1 <<<"$step_calls" | tr '\n' ',')" = "cargo fmt --all -- --check ,just keystone-tour ," ]
expect "no step sees the runner's record file" [ -z "$(grep -v ' | record=unset | ' <<<"$step_calls")" ]
expect "writes a skipped row for every other step" [ "$(rows_of g7 | grep -c ' skipped$')" = $(($(wc -w <<<"$steps") - 2)) ]

section "the integrate run of a batch whose extra-nextest args are no filterset"
printf 'extra-nextest r two three\n' > "$selected"
: > "$probe"
rc=0; in_stubs GATE_SELECT=1 GATE_SELECTED="$selected" STUB_BAD_FILTERSET=1 "$orch/gate-step.sh" run "$integrate" g8 "1 2" "$tip" >"$scratch/integrate-bad-filter.out" 2>&1 || rc=$?
expect "exits non-zero (got $rc)" [ "$rc" != 0 ]
expect "names the args" grep -qx 'extra-nextest: GATE_STEP_ARGS is no valid filterset: two three' "$scratch/integrate-bad-filter.out"
expect "names the step red with exit 2" grep -qx 'gate-step.sh: run red: \[19\] extra-nextest (exit 2)' "$scratch/integrate-bad-filter.out"
expect "names no novel red and runs no classifier" [ -z "$(grep -e 'NOVEL' -e '^\[known-reds\]' "$scratch/integrate-bad-filter.out")" ]
expect "makes one cargo nextest call" [ "$(grep -c '^cargo nextest ' "$probe")" = 1 ]

section "the timing gate of a batch that selects no timing step"
: > "$selected"; : > "$probe"
rc=0; in_stubs GATE_SELECT=1 GATE_SELECTED="$selected" "$orch/gate-step.sh" run "$timing" g7 "1 2" "$tip" >"$scratch/timing-selected.out" 2>&1 || rc=$?
expect "exits 0 (got $rc)" [ "$rc" = 0 ]
expect "calls no just or cargo but to evaluate the shape" [ -z "$(grep -v -- ' --evaluate ' "$probe")" ]

}

# The real recipe from this justfile runs; only its steps script is a stub.
recipe="$scratch/recipe"
mkdir -p "$recipe/scripts"
cat > "$recipe/scripts/timing-gate-steps.sh" <<'EOF'
echo "timing-gate-steps | quiet=$(cat "$HOME/.cache/holon-build/quiet")" >> "$GATE_PROBE"
EOF
part_recipe() {
section "the timing-gate recipe while another job holds the hold"
sleep 60 & other=$!
HOME="$home" "$orch/with-build-slot.sh" --quiet-hold "$other" 2>/dev/null
(sleep 1; HOME="$home" "$orch/with-build-slot.sh" --quiet-release "$other" 2>/dev/null) &
: > "$probe"
rc=0; in_stubs "$real_just" --justfile "$here/../justfile" --working-directory "$recipe" timing-gate >"$scratch/recipe-wait.out" 2>&1 || rc=$?
kill "$other"; wait
expect "waits for the release and exits 0 (got $rc)" [ "$rc" = 0 ]
expect "then runs its steps under its own hold" grep -qE "^timing-gate-steps \| quiet=[0-9]+\$" "$probe"
expect "not under the other job's hold" [ -z "$(grep "^timing-gate-steps | quiet=$other\$" "$probe")" ]
expect "releases the hold" [ ! -e "$marker" ]

}

part_landing() {
section "the landing-gate recipe's hand-authored step on a green, a known-red, a novel-red and a stale-row tree"
# The real recipe runs; `just` and `cargo` are the stubs, so every step but the hand-authored one is a probe line.
# The classifier is a stub with the real one's two modes. Example-based: the inputs are the four outcome kinds of
# the step, as in the integrate cases above.
land="$scratch/land"
mkdir -p "$land/scripts"
cp "$here/gate-integrate-steps.sh" "$land/scripts/"
cat > "$land/scripts/keystone-known-reds.sh" <<'EOF'
#!/bin/sh
[ "$1" != --stale ] || exit "${STUB_STALE:-0}"
[ "${STUB_CLASSIFY:-}" != note ] || echo "PASS-WITH-NOTE (stub classifier)"
EOF
land_case() {
  local rc=0
  in_stubs "$@" "$real_just" --justfile "$here/../justfile" --working-directory "$land" landing-gate >"$scratch/land.out" 2>&1 || rc=$?
  echo "$rc"
}
reached() { grep -qE 'landing \[13/17\]' "$scratch/land.out"; }
rc=$(land_case)
expect "green: exits 0 (got $rc)" [ "$rc" = 0 ]
expect "green: reaches the end" grep -qx '== landing gate PASS ==' "$scratch/land.out"
rc=$(land_case STUB_RED=hand-authored STUB_CLASSIFY=note)
expect "known reds only: exits 0 (got $rc)" [ "$rc" = 0 ]
expect "known reds only: says so" grep -qx 'hand-authored: pass-with-note (known reds only)' "$scratch/land.out"
expect "known reds only: reaches the end" grep -qx '== landing gate PASS ==' "$scratch/land.out"
rc=$(land_case STUB_RED=hand-authored)
expect "a novel red: exits 11 (got $rc)" [ "$rc" = 11 ]
expect "a novel red: names it" grep -qx 'HAND-AUTHORED NOVEL RED' "$scratch/land.out"
expect "a novel red: stops before the next step" [ ! "$(reached && echo y)" ]
rc=$(land_case STUB_STALE=2)
expect "a green tree with a stale known-red row: exits 2 (got $rc)" [ "$rc" = 2 ]
expect "a green tree with a stale known-red row: stops before the next step" [ ! "$(reached && echo y)" ]

}

# Quiet-hold waits behind foreign holds, of the quiet track and of the timing-gate recipe.
hold_log="$home/.cache/holon-build/holds.jsonl" dummies="$scratch/dummies"
# Takes the foreign holds in order, each "<seconds>:<release|die>", each for a fresh pid; stops at the
# first take refused (the waiter took the hold in a gap). Every pid goes to $dummies. A hold's seconds
# start at the waiter's first refused take, so a slow waiter start cannot outlive a short hold; a
# waiter with no refused take within $take_deadline_s seconds fails the call.
take_deadline_s=60
foreign_holds() {
  local h p deadline
  for h in "$@"; do
    sleep 300 & p=$!
    echo "$p" >> "$dummies"
    HOME="$home" "$orch/with-build-slot.sh" --quiet-hold "$p" 2>/dev/null || { kill "$p"; wait "$p" 2>/dev/null || true; return 0; }
    deadline=$((SECONDS + take_deadline_s))
    until [ -s "$refusals" ]; do
      [ "$SECONDS" -lt "$deadline" ] || { kill "$p"; wait "$p" 2>/dev/null || true; echo "no waiter took the quiet hold within $take_deadline_s s of the hold of pid $p"; return 1; }
      sleep 0.05
    done
    sleep "${h%%:*}"
    [ "${h#*:}" = die ] || HOME="$home" "$orch/with-build-slot.sh" --quiet-release "$p" 2>/dev/null
    kill "$p"; wait "$p" 2>/dev/null || true
  done
}
# Checks a wait's output $1 against the hold log and the stub's refusals; prints "<invariant> <0|1> <detail>".
check_wait() {
  python3 - "$1" "$hold_log" "$refusals" "$takes" "$dummies" <<'PY'
import calendar, collections, json, re, sys, time
out, log, refusals, returned, dummies = sys.argv[1:]
dummy = set(open(dummies).read().split())
takes = [json.loads(l) for l in open(log) if '"event":"quiet-take"' in l]
own_i = next(i for i, t in enumerate(takes) if str(t["holder"]) not in dummy)
own = takes[own_i]
foreign = [str(t["holder"]) for t in takes[:own_i]]
text = open(out).read()
printed = re.findall(r"^quiet wait at \S+: with-build-slot: quiet hold: held by pid (\d+)", text, re.M)
any_held = collections.Counter(re.findall(r"quiet hold: held by pid (\d+)", text))
ends = re.findall(r"^quiet wait: ended after (\d+) s; took the quiet hold at (\S+)$", text, re.M)
# On a loaded host the take returns seconds after the time in its hold log line.
taken = next(int(l.split()[1]) for l in open(returned) if l.split()[0] == str(own["holder"]))
refused = [int(l.split()[1]) for l in open(refusals) if l.split()[0] == str(own["holder"])]
iso = lambda s: calendar.timegm(time.strptime(s, "%Y-%m-%dT%H:%M:%SZ"))
print("I1", int(printed == foreign), f"holder lines {printed}, foreign takes of the hold log {foreign}")
print("I2", int(len(ends) == (1 if refused else 0) and all(abs(iso(e[1]) - taken) <= 1 for e in ends)),
      f"end lines {ends}, refusals {len(refused)}, own take returned at {taken}")
print("I3", int(all(abs(int(e[0]) - (taken - refused[0])) <= 1 for e in ends)),
      f"end lines {ends}, first refusal {refused[:1]}, own take returned at {taken}")
print("I4", int(all(n == 1 for n in any_held.values())), f"held-by lines per pid {dict(any_held)}")
PY
}
# One wait of caller $1 (track | recipe | none, which runs no waiter) behind the foreign holds $2...
wait_case() {
  local caller=$1 rc=0 driver="" inv ok detail; shift
  local what="$caller behind [$*]"
  : > "$hold_log"; : > "$refusals"; : > "$takes"; : > "$dummies"
  if [ "$#" -gt 0 ]; then
    foreign_holds "$@" & driver=$!
    until [ -e "$marker" ]; do sleep 0.05; done
  fi
  if [ "$caller" = track ]; then
    in_stubs "${g4[@]}" GATE_SEAT_ASKED_AT="$(date +%s)" "$integrate" --track 1 >"$scratch/wait.out" 2>&1 || rc=$?
  elif [ "$caller" = recipe ]; then
    in_stubs "$real_just" --justfile "$here/../justfile" --working-directory "$recipe" timing-gate >"$scratch/wait.out" 2>&1 || rc=$?
  else
    : > "$scratch/wait.out"
  fi
  [ -z "$driver" ] || expect "$what: a waiter took the quiet hold" wait "$driver"
  [ ! -e "$marker" ] || HOME="$home" "$orch/with-build-slot.sh" --quiet-release "$(cat "$marker")" 2>/dev/null
  expect "$what: exits 0 (got $rc)" [ "$rc" = 0 ]
  local checked=0
  check_wait "$scratch/wait.out" >"$scratch/invariants.out" 2>/dev/null || checked=$?
  expect "$what: the invariants were checked (exit $checked)" [ "$checked" = 0 ]
  while read -r inv ok detail; do expect "$what: $inv ($detail)" [ "$ok" = 1 ]; done <"$scratch/invariants.out"
}
part_wait_a() {
section "a quiet-hold wait behind foreign holds, of the quiet track and of the timing-gate recipe"
for caller in track recipe; do
  wait_case "$caller"
  wait_case "$caller" 1:release
  wait_case "$caller" 0.7:die 1:release
done
section "a waiter that never takes the quiet hold fails the case"
never=$( (take_deadline_s=1; wait_case none 1:release) 2>&1 ) || true
expect "a waiter that never takes the hold: the case names it" grep -qx 'FAIL: none behind \[1:release\]: a waiter took the quiet hold' <<<"$never"
section "a wait whose invariants cannot be read fails the case"
# A wait with no own take, behind zero to two foreign holds: check_wait finds no take of its own.
no_own_take_case() {
  local ends=(release die) holds=() n=$((RANDOM % 3)) i out
  for ((i = 0; i < n; i++)); do holds+=("1:${ends[RANDOM % 2]}"); done
  out=$( (take_deadline_s=1; wait_case none ${holds[@]+"${holds[@]}"}) 2>&1 ) || true
  expect "a wait with no own take [${holds[*]}]: the case says its invariants were not checked" grep -qE '^FAIL: none behind \[.*\]: the invariants were checked' <<<"$out"
}
for _ in 1 2 3 4 5 6; do no_own_take_case; done
}
drawn_waits() {
section "a quiet-hold wait behind foreign holds, of the quiet track and of the timing-gate recipe"
ends=(release die) callers=(track recipe)
for _ in 1 2 3 4 5; do
  holds=() n=$((RANDOM % 4))
  # From 0.5 s: a shorter hold can fall between two polls of the waiter, which then never sees it.
  for ((i = 0; i < n; i++)); do t=$((5 + RANDOM % 15)); holds+=("$((t / 10)).$((t % 10)):${ends[RANDOM % 2]}"); done
  wait_case "${callers[RANDOM % 2]}" ${holds[@]+"${holds[@]}"}
done
}
part_wait_drawn_a() { drawn_waits; }
part_wait_drawn_b() { drawn_waits; }

part_wait_refused() {
section "a take of the quiet hold that fails"
for caller in track recipe; do
  rc=0
  if [ "$caller" = track ]; then
    in_stubs STUB_QUIET_RC=3 "${g4[@]}" GATE_SEAT_ASKED_AT="$(date +%s)" "$integrate" --track 1 >"$scratch/wait.out" 2>&1 || rc=$?
  else
    in_stubs STUB_QUIET_RC=3 "$real_just" --justfile "$here/../justfile" --working-directory "$recipe" timing-gate >"$scratch/wait.out" 2>&1 || rc=$?
  fi
  expect "$caller, a take that fails with exit 3: exits 3 (got $rc)" [ "$rc" = 3 ]
  expect "$caller, a take that fails with exit 3: keeps the slot script's stderr" grep -qx 'stub: quiet hold refused' "$scratch/wait.out"
  expect "$caller, a take that fails with exit 3: names it" grep -qx 'QUIET HOLD NOT TAKEN: with-build-slot.sh --quiet-hold exit 3' "$scratch/wait.out"
done

section "a track of its own seat started without its launch time"
# The gate launches every selected track other than 0 through the slot script with
# GATE_SEAT_ASKED_AT set; such a track that lacks it cannot print its seat wait.
seat_track_without_launch_time() {
  local t=$1 rc=0
  in_stubs "${g4[@]}" "$integrate" --track "$t" >"$scratch/no-seat-time.out" 2>&1 || rc=$?
  [ ! -e "$marker" ] || HOME="$home" "$orch/with-build-slot.sh" --quiet-release "$(cat "$marker")" 2>/dev/null
  expect "track $t of its own seat without GATE_SEAT_ASKED_AT: exits non-zero (got $rc)" [ "$rc" != 0 ]
  expect "track $t of its own seat without GATE_SEAT_ASKED_AT: says so" grep -q 'GATE_SEAT_ASKED_AT' "$scratch/no-seat-time.out"
}
for t in 1 2; do seat_track_without_launch_time "$t"; done

}

part_settle() {
section "the timing-gate recipe on a settle probe without a contention line"
for case in "host admitted\n|probe line absent — judging" "|the probe round printed neither an admission nor a contention value"; do
  rc=0; in_stubs SETTLE_OUT="${case%%|*}" "$real_just" --justfile "$here/../justfile" --working-directory "$recipe" timing-gate >"$scratch/recipe-noprobe.out" 2>&1 || rc=$?
  expect "settle output '${case%%|*}': exits 0 (got $rc)" [ "$rc" = 0 ]
  expect "settle output '${case%%|*}': names the state '${case#*|}'" grep -q "${case#*|}" "$scratch/recipe-noprobe.out"
done

section "the timing-gate recipe on the probe's recorded logs"
# The probe refuses the first $1 rounds, then admits; $never refuses every round.
never=999
settle_case() {
  local busy=$1 limit=20 rc=0 out="$scratch/recipe-settle.out" rounds
  [ "$busy" != "$never" ] || limit=2
  : > "$probe"
  in_stubs STUB_BUSY_ROUNDS="$busy" TIMING_SETTLE_LIMIT_S=$limit \
    "$real_just" --justfile "$here/../justfile" --working-directory "$recipe" timing-gate >"$out" 2>&1 || rc=$?
  rounds=$(grep -c '^just latency-slo-gate ' "$probe")
  expect "$busy busy rounds: exits 0 (got $rc)" [ "$rc" = 0 ]
  expect "$busy busy rounds: runs its steps once" [ "$(grep -c '^timing-gate-steps ' "$probe")" = 1 ]
  if [ "$busy" = "$never" ]; then
    expect "a machine that never gets quiet: probes again and again (got $rounds)" [ "$rounds" -gt 1 ]
    expect "a machine that never gets quiet: says that the limit is reached" grep -q "round $rounds: .* — 2s bound reached; judging anyway" "$out"
  else
    expect "$busy busy rounds: judges in round $((busy + 1)) (got $rounds)" [ "$rounds" = $((busy + 1)) ]
    expect "$busy busy rounds: names the admission" grep -qE "round $rounds: mean boot matview_ddl [0-9.]+ms, cut [0-9]+ms — judging" "$out"
  fi
}
for busy in 0 1 "$never" $((2 + RANDOM % 4)); do settle_case "$busy"; done
# The recorded admission is a line the program prints, from one place.
slo_gate="$here/../crates/holon-integration-tests/tests/latency_slo_gate.rs"
admission=$(grep 'host admitted' "$here/fixtures/settle-probe-admitted.txt" || true)
expect "require_a_judgeable_host prints the recorded admission '$admission'" \
  grep -qF "eprintln!(\"$admission\");" <(sed -n '/^fn require_a_judgeable_host() {/,/^}/p' "$slo_gate")
expect "no other place prints it" [ "$(grep -c 'host admitted' "$slo_gate")" = 1 ]

}

part_rerun_env() {
section "a rerun of a red gate job's failed tests, from any caller env"
# The caller's own values of the variables the gate pins, drawn unset or stale: the rerun's
# nextest call sees the gate's values anyway, and lands in the gate's record.
shape_of() { sed -n 's/^cargo nextest run .* | \(shape=[^|]*\) | quiet=.*/\1/p'; }
record_g1
gate_shape=$(shape_of <"$probe")
pbt=$("$real_just" --justfile "$here/../justfile" --evaluate CANON_FEATURES)
: > "$probe"
in_stubs env -u RUST_FONTCONFIG_DLOPEN -u HOLON_BUILD_SHA -u HOLON_BUILD_TIME \
  cargo nextest run --profile load-tolerant --no-fail-fast --no-tests=fail --workspace --features "$pbt" -E 'test(=x)' >/dev/null
expect "a bare cargo rerun builds another shape than the gate ($(shape_of <"$probe"))" [ "$(shape_of <"$probe")" != "$gate_shape" ]
record=target/gate-logs/g1-cargo-calls.jsonl
# Red gate jobs of g1's tip, each with the extra nextest tests $red_sets[k] failed.
red_sets=("${pool_tests[0]}" "${pool_tests[2]};${pool_tests[3]}" "${pool_tests[0]};${pool_tests[1]};${pool_tests[4]}")
for k in "${!red_sets[@]}"; do
  in_rstubs FLOW_JOB_ID="g1.integrate.2026111${k}T000000Z" GATE_FULL=1 STUB_FAIL_TESTS="${red_sets[k]}" "$orch/gate-step.sh" run "$integrate" "g1r$k" "1 2" "$tip" >/dev/null 2>&1 || true
done
draw() { if ((RANDOM % 2)); then printf -v "$1" '%04x%04x' $RANDOM $RANDOM; else printf -v "$1" unset; fi; }
rerun_case() {
  local font=$1 sha=$2 time=$3 k=$4 unsets=() sets=() kv rc=0 calls id filter=""
  local what="rerun from font=$font sha=$sha time=$time, of the tests [${red_sets[k]}]"
  for kv in RUST_FONTCONFIG_DLOPEN=$font HOLON_BUILD_SHA=$sha HOLON_BUILD_TIME=$time; do
    if [ "${kv#*=}" = unset ]; then unsets+=(-u "${kv%%=*}"); else sets+=("$kv"); fi
  done
  IFS=';' read -ra ids <<<"${red_sets[k]}"
  for id in "${ids[@]}"; do filter+="${filter:+ | }(binary_id(=${id% *}) & test(=${id#* }))"; done
  : > "$probe"; calls=$(($(wc -l <"$record")))
  in_rstubs env "${unsets[@]}" "${sets[@]}" "$integrate" rerun g1 "$tip" "g1.integrate.2026111${k}T000000Z" >"$scratch/rerun.out" 2>&1 || rc=$?
  if [ "$time" != unset ]; then
    expect "$what: refused (got $rc)" [ "$rc" != 0 ]
    expect "$what: before any nextest call" [ -z "$(grep '^cargo nextest' "$probe")" ]
    return
  fi
  expect "$what: exits 0 (got $rc)" [ "$rc" = 0 ]
  expect "$what: runs the gate's nextest arm, narrowed to exactly those tests" \
    [ "$(sed -n 's/^\(cargo nextest .*\) | timing=.*/\1/p' "$probe")" = "cargo nextest run --profile load-tolerant --no-fail-fast --no-tests=fail -E $filter --workspace --features $pbt" ]
  expect "$what: in the gate's shape" [ "$(shape_of <"$probe")" = "$gate_shape" ]
  expect "$what: appends its call to the gate's record" [ "$(($(wc -l <"$record")))" = $((calls + 1)) ]
}
# The bare caller of a hand-written rerun script, a shell left from another tip, a release shell.
rerun_case unset unset unset 0
rerun_case off 0123456789ab unset 1
rerun_case unset unset 1 0
for _ in 1 2 3 4 5 6 7 8; do
  draw font; draw sha; draw time
  rerun_case "$font" "$sha" "$time" $((RANDOM % ${#red_sets[@]}))
done
rc=0; in_rstubs "$integrate" rerun g0 "$tip" g1.integrate.20261110T000000Z >/dev/null 2>&1 || rc=$?
expect "a rerun of a gate with no record on this checkout exits 2 (got $rc)" [ "$rc" = 2 ]
rc=0; in_rstubs STUB_RED_NEXTEST=1 "$integrate" rerun g1 "$tip" g1.integrate.20261110T000000Z >/dev/null 2>&1 || rc=$?
expect "a rerun whose nextest run is red again exits with the step's novel-red 12 (got $rc)" [ "$rc" = 12 ]

section "a rerun under another RUSTFLAGS than its gate"
cp "$record" target/gate-logs/g9-cargo-calls.jsonl
in_rstubs RUSTFLAGS=-Cdebuginfo=0 "$integrate" rerun g9 "$tip" g1.integrate.20261110T000000Z >/dev/null 2>&1 || true
rc=0; python3 "$here/check-compile-shape.py" target/gate-logs/g9-cargo-calls.jsonl >"$scratch/shape-g9.out" 2>&1 || rc=$?
expect "fails the timing gate's shape check (got $rc)" [ "$rc" = 1 ]
expect "which names RUSTFLAGS" grep -q '^ENV DIFFERS: RUSTFLAGS ' "$scratch/shape-g9.out"

}

part_timing_tip() {
record_g1
section "the timing gate on the integrated tip"
: > "$probe"
rc=0; in_stubs "$timing" g1 "1 2" "$tip" >"$scratch/timing.out" 2>&1 || rc=$?
expect "exits 0 (got $rc)" [ "$rc" = 0 ]
expect "calls the build check, then timing-gate, then target-gc's replay of the record, and nothing else" \
  [ "$(grep -v -- ' --evaluate ' "$probe" | cut -d' ' -f1-2 | tr '\n' ' ')" = "just timing-gate-build just timing-gate cargo test " ]
expect "the replay builds and runs nothing new: --no-run, no nextest profile" \
  grep -q -- '^cargo test --workspace --features [^ ]* --no-run --message-format=json |' "$probe"

section "one disk floor: the integrate guard and the timing gate's target-gc both use the justfile's"
floor=$(env -u GATE_DISK_FLOOR_GIB "$real_just" --justfile "$here/../justfile" --evaluate GATE_DISK_FLOOR_GIB)
rc=0; in_stubs env -u GATE_DISK_FLOOR_GIB "$timing" g1 "1 2" "$tip" >"$scratch/timing-floor.out" 2>&1 || rc=$?
expect "the timing gate exits 0 (got $rc)" [ "$rc" = 0 ]
expect "its target-gc pass runs at floor $floor GiB" grep -q ", floor $floor GiB\$" "$scratch/timing-floor.out"
rc=0; in_stubs env -u GATE_DISK_FLOOR_GIB STUB_DF_FREE=$((floor - 1)) "$integrate" g1 "1 2" "$tip" >"$scratch/integrate-floor.out" 2>&1 || rc=$?
expect "the integrate run refuses 1 GiB below it: exits 8 (got $rc)" [ "$rc" = 8 ]
expect "and names that floor" grep -qx "DISK BELOW $floor GiB" "$scratch/integrate-floor.out"

section "a red timing gate under disk pressure"
rc=0; in_stubs STUB_RED=timing-gate GATE_DISK_FLOOR_GIB=999999999 "$timing" g1 "1 2" "$tip" >"$scratch/timing-red.out" 2>&1 || rc=$?
expect "exits 1 (got $rc)" [ "$rc" = 1 ]
expect "leaves the target GC out" grep -qx 'target-gc skipped: the timing run is red (exit 1)' "$scratch/timing-red.out"

section "the timing gate on a tip whose binaries are not built"
: > "$probe"
rc=0; in_stubs BUILD_OUT="   Compiling holon v0.1.0" "$timing" g1 "1 2" "$tip" >/dev/null 2>&1 || rc=$?
expect "exits 10 (got $rc)" [ "$rc" = 10 ]
expect "does not call timing-gate" [ "$(grep -c '^just timing-gate |' "$probe")" = 0 ]

}

part_tree_guards() {
record_g1
section "the tree guards"
for script in "$integrate" "$timing"; do
  : > "$probe"
  rc=0; in_stubs "$script" g1 "1 2" "$(cid main)" >/dev/null 2>&1 || rc=$?
  expect "$(basename "$script"): a tip other than @- exits 9 (got $rc)" [ "$rc" = 9 ]
  expect "$(basename "$script"): before any cargo or just call" [ ! -s "$probe" ]
done
: > "$probe"
rc=0; in_rstubs "$integrate" rerun g1 "$(cid main)" g1.integrate.20261110T000000Z >/dev/null 2>&1 || rc=$?
expect "gate-integrate.sh rerun: a tip other than @- exits 9 (got $rc)" [ "$rc" = 9 ]
expect "gate-integrate.sh rerun: before any cargo or just call" [ ! -s "$probe" ]
jj new --quiet main
rc=0; in_stubs "$timing" g1 "1 2" "$tip" >/dev/null 2>&1 || rc=$?
expect "@- off the tip exits 9 (got $rc)" [ "$rc" = 9 ]
jj new --quiet "$tip"; printf 'stray\n' > stray
rc=0; in_stubs "$timing" g1 "1 2" "$tip" >/dev/null 2>&1 || rc=$?
expect "edits on top of the tip exit 9 (got $rc)" [ "$rc" = 9 ]
: > "$probe"
rc=0; in_rstubs "$integrate" rerun g1 "$tip" g1.integrate.20261110T000000Z >/dev/null 2>&1 || rc=$?
expect "gate-integrate.sh rerun: edits on top of the tip exit 9 (got $rc)" [ "$rc" = 9 ]
expect "gate-integrate.sh rerun with edits: before any cargo or just call" [ ! -s "$probe" ]

}

part_early_end() {
section "a self-test with a part that ends early"
mkdir -p "$scratch/early/scripts" && cp "$here/../justfile" "$scratch/early/" && ln -s "$here"/* "$scratch/early/scripts/"
rm "$scratch/early/scripts/check-gate-scripts.sh"
sed 's/^section "a clean weave"$/&; exit 3/' "$here/check-gate-scripts.sh" >"$scratch/early/scripts/check-gate-scripts.sh"
rc=0; GATE_SELF_TEST_PARTS=weave bash "$scratch/early/scripts/check-gate-scripts.sh" >"$scratch/early.out" 2>&1 || rc=$?
expect "exits 1 (got $rc)" [ "$rc" = 1 ]
expect "names the section" grep -qxF "ENDED EARLY in section: a clean weave (exit 3)" "$scratch/early.out"
expect "counts the part as a failure" grep -qxF "FAIL: part weave ran to its end (exit 1)" "$scratch/early.out"
}

"part_$part"
finished=1
echo "$fails" >"$root/$part.fails"
[ "$fails" = 0 ]
