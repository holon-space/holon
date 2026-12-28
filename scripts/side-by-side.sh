# shellcheck shell=bash
# Sourced by a justfile recipe with a shebang. The recipe names its checks with `check`, then ends with `run_checks`:
#   skip="<names>"     optional; a check of these names prints its skip line of scripts/lane-check-map.py instead
#   row <names>        these checks never run at the same time; the other checks still run beside them
#   check <kind> <name> <log> <last line> <command...>
#   run_checks <words before the red names> [seconds]
# The kinds: tree reads the tree, or tests the list of changed paths, and no caller may skip it; scoped reads files of the tree
# that scripts/lane-check-map.py lists; script tests a script with made input, and its files stand in that map too.
# The last line is the one that the command prints when it is green, and only then: `*` stands for any text, `|` divides
# two forms. A command that exits 0 without it is red.
side_by_side_names=" " side_by_side_rows="" side_by_side_checks=()

# In a subshell whose exit code the caller drops, this ends only the subshell: run_checks then names the check as lost.
side_by_side_refuse() {
    echo "${0##*/}: $1"
    exit 1
}

row() { side_by_side_rows+="$*;"; }

check() {
    case ${1:-} in
    tree | scoped | script) ;;
    *) side_by_side_refuse "a step needs a kind, tree, scoped or script: check $*" ;;
    esac
    [ $# -ge 5 ] || side_by_side_refuse "a step needs a name, a log, a last line and a command: check $*"
    local name=$2 log=$3 last=$4
    shift 4
    [ -n "$last" ] || side_by_side_refuse "the last line of $name is empty"
    case " ${skip:-} " in *" $name "*)
        # An empty diff gives the skip line. The log gets it too, so no earlier PASS stays there.
        # The log is a link to the file of an earlier run, which tee would write into.
        rm -f "$log"
        ./scripts/lane-check-map.py "$name" </dev/null | tee "$log" | grep "^$name skipped: " >/dev/null \
            || side_by_side_refuse "lane-check-map.py printed no skip line for $name"
        set --
        ;;
    esac
    side_by_side_names+="$name "
    side_by_side_checks+=("$name" "$log" "$last" $# "$@")
}

run_checks() {
    local written name
    if written=$(grep -E '^ *check ' "$0" | grep -vE '^ *check (tree|scoped|script) [a-z0-9_-]+ target/'); then
        side_by_side_refuse "a step needs a kind, tree, scoped or script: $written"
    fi
    written=$(grep -v '^ *#' "$0" | grep -oE '(^|[^[:alnum:]_-])check +(tree|scoped|script) +[a-z0-9_-]+' | awk '{ print $NF }')
    for name in $written; do
        case $side_by_side_names in *" $name "*) ;; *) side_by_side_refuse "the line of the check $name did not run" ;; esac
    done
    [ -n "$written" ] || side_by_side_refuse "no check"
    # A check can be a function of the recipe.
    # shellcheck disable=SC2046 # one word per function
    export -f $(compgen -A function)
    # A time limit is higher than the longest green run of what it limits; here that is model-checking with an empty cache.
    exec ./scripts/side-by-side.py "${0##*/}" "$1" "${2:-14400}" "$side_by_side_rows" "${side_by_side_checks[@]}"
}
