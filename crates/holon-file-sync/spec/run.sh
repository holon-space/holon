#!/bin/zsh
# run.sh <spec> [config prefix]: each config of the spec with tlx, at most PAR (2) at one time, one line each:
# exit code (0 = holds, 12/13 = violated, 124 = time limit, no result), name, states, time. LIMIT = seconds for one run, HOLD = a file: while it exists no run starts
cd ${0:A:h}; export out=${CARGO_TARGET_DIR:-../../../target}/1987/tlx LIMIT=${LIMIT:-900}; mkdir -p $out
print -l ${2:-$1}*.cfg | grep "^$1_" | xargs -n 1 -P ${PAR:-2} zsh -c '
  [[ -e ${HOLD:-} ]] && { print "HOLD $1"; exit; }; n=${1%.cfg}; SECONDS=0
  timeout $LIMIT nice -n 15 tlx check ${n%%_*}.tla -config $1 -workers 1 > $out/$n.out 2>&1; rc=$?
  print "$rc $n $(grep -Eo "[0-9,]+ distinct states" $out/$n.out | tail -1) ${SECONDS}s"' run1
