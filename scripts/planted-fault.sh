#!/usr/bin/env bash
# planted-fault.sh <fault> -- <nextest filter>: runs the CANON nextest with one
# planted fault (crates/planted-faults) switched on and prints one verdict:
#   red          tests failed and the fault was hit          exit 0
#   survived     tests green and the fault was hit           exit 1
#   not-reached  no test process hit the fault               exit 1
#   no-verdict   no build, or no test ran                    exit 2
# A red with no hit is not-reached: the fault did not cause it.
# Runs under the caller's shape env (source scripts/cargo-shape-env.sh lane).
set -uo pipefail

usage() { echo "usage: $0 <crate>::<fault-name> -- <nextest -E filter>" >&2; exit 2; }
[ $# -eq 3 ] && [ "$2" = "--" ] || usage
fault=$1 filter=$3
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
canon=$(just --justfile "$root/justfile" --evaluate CANON) || { echo "planted-fault: just --evaluate CANON failed" >&2; exit 2; }
out="$root/target/planted-faults"
mkdir -p "$out"
stem="$out/$fault.$(date -u +%Y%m%dT%H%M%SZ).$$"
hits="$stem.hits" log="$stem.log"
: > "$hits"

# shellcheck disable=SC2086 # CANON is a word list
(cd "$root" && HOLON_PLANTED_FAULT=$fault HOLON_PLANTED_FAULT_HITS=$hits \
    cargo nextest run $canon --no-tests=fail -E "$filter") > "$log" 2>&1
rc=$?
count=$(grep -c "^$fault [0-9][0-9]*\$" "$hits")

# nextest: 0 all passed, 100 tests failed; any other code (101 build failed, 4 no tests run, ...) is no run.
case $rc in
  0 | 100) if [ "$count" -eq 0 ]; then verdict=not-reached code=1
           elif [ $rc -eq 100 ]; then verdict=red code=0
           else verdict=survived code=1; fi ;;
  *) verdict=no-verdict code=2 ;;
esac
echo "planted-fault: $verdict fault=$fault hits=$count nextest-exit=$rc log=$log"
exit $code
