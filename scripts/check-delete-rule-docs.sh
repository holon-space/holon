#!/usr/bin/env bash
# Fails when a design doc states the old delete rule (subtree inverse or trash,
# Loro revive) or cites code by file:line; fails loud when a doc cannot be read.
# Usage: check-delete-rule-docs.sh [root]  (root defaults to the repo tree)
set -euo pipefail
root=${1:-.}
docs=(
    docs/Proposals/OPERATION_SURFACES.md
    docs/adr/0031-native-transition-catalog-and-macro-reification.md
    docs/Architecture/Model.md
)
forbidden='subtree inverse|or a trash|revive a deleted subtree|loro revive|block deletes become reversible|\.rs:[0-9]'
hits=0
for d in "${docs[@]}"; do
    f="$root/$d"
    [ -f "$f" ] || { echo "missing doc: $f"; exit 2; }
    rc=0
    out=$(grep -n -i -E "$forbidden" "$f") || rc=$?
    case $rc in
        0) sed "s|^|$d:|" <<<"$out"; hits=1 ;;
        1) ;;
        *) echo "cannot read doc: $f (grep exit $rc)"; exit 2 ;;
    esac
done
if [ "$hits" -ne 0 ]; then
    echo "check-delete-rule-docs: FAIL"
    exit 1
fi
echo "check-delete-rule-docs: PASS (${#docs[@]} docs)"
