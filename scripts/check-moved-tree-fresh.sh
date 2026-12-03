#!/usr/bin/env bash
# Fails when a warm tree, copied to a new path, compiles any unit: a build
# script that prints an absolute path makes every new lane rebuild it and its
# dependents. The build is the gate's clippy shape (CANON, CLIPPY_LINTS), with
# HOLON_BUILD_SHA pinned as the gate pins it.
#
# Usage: HOLON_BUILD_SHA=<sha> scripts/check-moved-tree-fresh.sh <src>
#   <src>  a source tree with its own target/ (no .jj/.git needed); it is built
#          twice in place (the second build must compile nothing), then
#          cloned to <src>.moved with one APFS clonefile(2) call (macOS) and
#          built there.
# Exit: 0 moved tree compiled nothing; 1 it compiled units; 2 <src> is not warm.
set -euo pipefail
src=$(cd "${1:?usage: HOLON_BUILD_SHA=<sha> $0 <src>}" && pwd)
: "${HOLON_BUILD_SHA:?pin HOLON_BUILD_SHA, as the gate shape does}"
export HOLON_BUILD_SHA
source "$(dirname "$0")/cargo-shape-env.sh" lane
canon=$(just --justfile "$src/justfile" --evaluate CANON)
lints=$(just --justfile "$src/justfile" --evaluate CLIPPY_LINTS)
dst="$src.moved"
[ ! -e "$dst" ] || { echo "$dst exists; remove it first" >&2; exit 2; }

# Prints the units the build compiled, one per line.
build() {
  local dir=$1 log=$2
  # shellcheck disable=SC2086
  (cd "$dir" && cargo clippy -v -j "${JOBS:-2}" $canon --all-targets -- $lints) > "$log" 2>&1 \
    || { tail -40 "$log" >&2; echo "build in $dir failed, log $log" >&2; exit 2; }
  grep -E '^ *(Compiling|Checking) ' "$log" || true
}

build "$src" "$src.warm1.log" > /dev/null
warm=$(build "$src" "$src.warm2.log")
if [ -n "$warm" ]; then
  echo "source not warm: its second build compiled:" >&2
  echo "$warm" >&2
  exit 2
fi
echo "source warm: second build compiled 0 units"

python3 -c 'import ctypes, sys
libc = ctypes.CDLL(None, use_errno=True)
sys.exit(libc.clonefile(sys.argv[1].encode(), sys.argv[2].encode(), 0) and ctypes.get_errno() or 0)' "$src" "$dst" \
  || { echo "clonefile $src -> $dst failed" >&2; exit 2; }
moved=$(build "$dst" "$src.moved.log")
rm -rf "$dst"
if [ -z "$moved" ]; then
  echo "moved tree compiled 0 units"
  exit 0
fi
echo "moved tree compiled $(echo "$moved" | wc -l | tr -d ' ') units:"
echo "$moved"
echo "dirty reasons:"
grep -E '^ *Dirty ' "$src.moved.log" | sed "s|$dst|<moved>|g; s|$src|<src>|g"
exit 1
