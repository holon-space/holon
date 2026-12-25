#!/usr/bin/env bash
# Two checks over production code.
#
# 1. No `spawn(`, `spawn_blocking(` or `defer(` call contains a call that admits
# an operation: admitted inside the task, the operation takes its place in the
# write order when the task first runs. Admit first, spawn the returned future.
# A call admits when it names an entry (`execute_operation*`,
# `execute_with_parsed_carriers`, `admit`, `dispatch_intent*`) as a method or by
# path, names a free function whose body admits, or names a method whose body
# admits and that is defined in a file the inventory classifies `entry`; a body
# admits when it calls an admitting function, transitively. An admitting call
# whose spawn's own event is the admission point carries
# `// ALLOW(admit-in-spawn): <reason>` in the comment directly above its line;
# one inside `defer` carries `// ALLOW(admit-in-defer): <reason>`. The planted
# forms in scripts/admission-sites-fixtures/ run first, with the helpers and
# methods that the fixtures define (methods.inventory classifies the fixture
# `entry`): the scan must report exactly their lines that end with `// REPORTED`.
#
# 2. Inventory of every production call into an entry other than `admit`, per
# file, checked against scripts/admission-sites.inventory. Each inventory row
# classifies its file: `entry` sites reach the OperationEngine and must pass
# the dispatcher's admission step before any spawn or await; `below` sites run
# inside an operation that was already admitted (provider-to-provider calls,
# the dispatcher's own routing) or wrap the engine without being a caller;
# `queue` sites keep the writes of a person in the order of the keys, and the
# engine admits each write when it leaves the queue. Any other class is an error.
# A new, moved or vanished call site fails the check until it is classified.
#
# Usage: scripts/check-admission-sites.sh            # check
#        scripts/check-admission-sites.sh --print    # print the observed counts
set -euo pipefail
cd "$(dirname "$0")/.."

inventory=${ADMISSION_INVENTORY:-scripts/admission-sites.inventory}
entries='execute_operation(_with_origin)?|execute_with_parsed_carriers|execute_intent(_parts)?|execute_gesture(_parts)?|commit_keystroke|dispatch_intent(_sync|_awaitable|_awaiting_result|_chain)?'
admits="$entries|admit"

scan() {
    # shellcheck disable=SC2086 # the scan roots are a deliberate word list
    ast-grep scan --json=stream --inline-rules "$1" ${ADMISSION_SCAN_ROOTS:-crates frontends} \
        --globs '!**/tests/**' --globs '!**/benches/**' --globs '!**/examples/**' \
        --globs '!**/testing/**' --globs '!*_test.rs' --globs '!*_tests.rs' \
        --globs '!crates/holon-integration-tests/**' --globs '!crates/*-testing/**' \
        --globs '!crates/holon-macros-test/**'
}

not_in_test_mod='
    inside:
      stopBy: end
      kind: mod_item
      follows:
        kind: attribute_item
        regex: "cfg\\(test\\)"'

# Call sites naming an entry, per file. Counting parsed nodes rules out the entry
# name inside a string literal, a doc comment or a trailing comment: a string or
# a comment is one token, never an identifier. A macro invocation's body is an
# unparsed token tree, so a call inside one is counted as the token sequence
# `<entry> ( … )` instead of as a call expression.
observed() {
    scan "
id: entry-call
language: rust
rule:
  any:
    - kind: call_expression
      has:
        field: function
        regex: \"(^|::|\\\\.)($entries)(::<[^>]*>)?\$\"
    - kind: token_tree
      inside: {kind: token_tree, stopBy: end}
      follows:
        kind: identifier
        regex: \"^($entries)\$\"
        not:
          follows:
            regex: \"^fn\$\"
  not:
$not_in_test_mod
" | jq -r '.file' | sort | uniq -c | awk '{ print $1, $2 }'
}

# A call to an entry or to one of the methods `$2` by method or path, or to
# one of the free functions `$1`.
admitting_call() {
    cat <<EOF
kind: call_expression
any:
  - has:
      field: function
      regex: "(^|::|\\\\.)($admits|${2:-NO_SUCH_METHOD})\$"
  - has:
      field: function
      any: [{kind: identifier}, {kind: scoped_identifier}]
      regex: "(^|::)(${1:-NO_SUCH_FN})\$"
EOF
}

indent() { sed "s/^/$1/"; }

# A function that admits when called: in its body, outside any closure the body
# builds (a handler admits at its own event), a call to an entry, to one of the
# admitting free functions `$1` by bare name, or to one of the admitting methods
# `$2` through `self.` or `Self::`. Other receivers are not followed: a method
# name alone cannot tell two types' methods apart.
admitting_body() {
    cat <<EOF
  has:
    field: name
    pattern: \$NAME
  all:
    - has:
        field: body
        stopBy: end
        kind: call_expression
        any:
          - has:
              field: function
              regex: "(^|::|\\\\.)($admits)\$"
          - has:
              field: function
              kind: identifier
              regex: "^(${1:-NO_SUCH_FN})\$"
          - has:
              field: function
              regex: "^(self\\\\.|Self::)(${2:-NO_SUCH_METHOD})\$"
        not:
          inside:
            kind: closure_expression
            stopBy: {kind: function_item}
EOF
}

admitting_fns() {
    scan "
id: admitting-fn
language: rust
rule:
  kind: function_item
  not:
    any:
      - inside: {kind: impl_item, stopBy: end}
      - inside: {kind: trait_item, stopBy: end}
      - inside:
          stopBy: end
          kind: mod_item
          follows:
            kind: attribute_item
            regex: \"cfg\\\\(test\\\\)\"
$(admitting_body "$1" "$2")
" | jq -r '.metaVariables.single.NAME.text' | sort -u | paste -sd '|' -
}

# Methods and trait default methods in `entry` files only: a `below` file's
# methods (`set_field`, `delete`, …) run inside an admitted operation.
admitting_methods() {
    scan "
id: admitting-method
language: rust
rule:
  kind: function_item
  any:
    - inside: {kind: impl_item, stopBy: end}
    - inside: {kind: trait_item, stopBy: end}
  not:
$not_in_test_mod
$(admitting_body "$1" "$2")
" | jq -r '"\(.file) \(.metaVariables.single.NAME.text)"' \
        | awk 'NR == FNR { if ($3 == "entry") entry[$2] = 1; next } entry[$1] { print $2 }' "$inventory" - \
        | sort -u | paste -sd '|' -
}

# Calls `$3` matches that contain an admitting call, minus those whose line is
# directly preceded by a comment carrying `$4`. Inside a macro body both calls
# are token sequences `<name> ( … )`; there a helper and a method name match
# alike, since the tokens do not tell a path from a receiver.
admits_inside() {
    scan "
id: admit-inside
language: rust
rule:
  any:
    - all:
        - $(admitting_call "$1" "$2" | indent '          ' | sed '1s/^ *//')
        - inside:
            stopBy: end
            kind: call_expression
            has:
              field: function
              regex: \"(^|::|\\\\.)($3)\$\"
    - all:
        - kind: token_tree
          follows:
            kind: identifier
            regex: \"^($admits|${1:-NO_SUCH_FN}|${2:-NO_SUCH_METHOD})\$\"
            not:
              follows:
                regex: \"^fn\$\"
        - inside: {kind: token_tree, stopBy: end}
        - inside:
            stopBy: end
            any:
              - kind: call_expression
                has:
                  field: function
                  regex: \"(^|::|\\\\.)($3)\$\"
              - kind: token_tree
                follows:
                  kind: identifier
                  regex: \"^($3)\$\"
  not:
$not_in_test_mod
" \
        | jq -r '"\(.file) \(.range.start.line + 1)"' \
        | sort -u \
        | while read -r f line; do
            allowed=$(awk -v n="$line" -v marker="$4" '
                NR < n { if (/^[[:space:]]*\/\//) { block = block $0 "\n" } else { block = "" } }
                NR == n { print (index(block, marker) > 0) ? 1 : 0; exit }' "$f")
            [ "$allowed" = 1 ] || echo "$f:$line"
        done
}

in_spawn() { admits_inside "$1" "$2" 'spawn(_local|_blocking)?' 'ALLOW(admit-in-spawn)'; }
in_defer() { admits_inside "$1" "$2" 'defer' 'ALLOW(admit-in-defer)'; }

if [ "${1-}" = "--print" ]; then
    observed
    exit 0
fi

unknown=$(awk '!/^#/ && NF && $3 !~ /^(entry|below|queue)$/' "$inventory")
if [ -n "$unknown" ]; then
    echo "check-admission-sites: unknown class in $inventory (entry | below | queue):" >&2
    echo "$unknown" >&2
    exit 1
fi

fixtures=scripts/admission-sites-fixtures
planted=$(grep -Hn '// REPORTED$' "$fixtures"/*.rs | cut -d: -f1,2 | sort) \
    || { echo "check-admission-sites: no planted form in $fixtures" >&2; exit 1; }
planted_helpers=$(ADMISSION_SCAN_ROOTS=$fixtures admitting_fns "" "")
planted_methods=$(ADMISSION_SCAN_ROOTS=$fixtures inventory=$fixtures/methods.inventory admitting_methods "" "")
reported=$(export ADMISSION_SCAN_ROOTS=$fixtures
    { in_spawn "$planted_helpers" "$planted_methods"; in_defer "$planted_helpers" "$planted_methods"; } | sort)
if [ "$planted" != "$reported" ]; then
    echo "check-admission-sites: the scan misreads the planted forms in $fixtures (< planted, > reported); the scan is broken" >&2
    diff <(echo "$planted") <(echo "$reported") >&2 || true
    exit 1
fi

helpers=""
methods=""
while :; do
    next_helpers=$(admitting_fns "$helpers" "$methods")
    next_methods=$(admitting_methods "$helpers" "$methods")
    [ "$next_helpers" != "$helpers" ] || [ "$next_methods" != "$methods" ] || break
    helpers=$next_helpers
    methods=$next_methods
done
[ -n "$helpers" ] || { echo "check-admission-sites: found no admitting free function; the scan is broken" >&2; exit 1; }
[ -n "$methods" ] || { echo "check-admission-sites: found no admitting method; the scan is broken" >&2; exit 1; }
spawned=$(in_spawn "$helpers" "$methods")
if [ -n "$spawned" ]; then
    echo "check-admission-sites: a spawned task admits an operation; admit before the spawn:" >&2
    echo "$spawned" >&2
    exit 1
fi
deferred=$(in_defer "$helpers" "$methods")
if [ -n "$deferred" ]; then
    echo "check-admission-sites: a deferred closure admits an operation; mark it ALLOW(admit-in-defer) with the reason it may run after its gesture:" >&2
    echo "$deferred" >&2
    exit 1
fi

expected=$(grep -v '^#' "$inventory" | awk 'NF { print $1, $2 }')
actual=$(observed)
if [ "$expected" != "$actual" ]; then
    echo "check-admission-sites: production entry call sites differ from $inventory" >&2
    diff <(echo "$expected") <(echo "$actual") >&2 || true
    echo "Classify each changed file (entry | below | queue) in $inventory; an entry site must admit before it spawns or awaits." >&2
    exit 1
fi
entry_sites=$(grep -v '^#' "$inventory" | awk '$3 == "entry" { s += $1 } END { print s + 0 }')
files=$(grep -v '^#' "$inventory" | awk '$3 == "entry"' | wc -l | tr -d ' ')
echo "check-admission-sites: OK — $entry_sites entry call site(s) in $files file(s) must admit; $(echo "$helpers" | tr '|' '\n' | wc -l | tr -d ' ') admitting free function(s) and $(echo "$methods" | tr '|' '\n' | wc -l | tr -d ' ') method(s) followed into spawns and defers"
