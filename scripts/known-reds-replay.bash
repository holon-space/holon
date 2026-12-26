# The self-tests of scripts/keystone-known-reds.sh name this file in BASH_ENV, so the classifier's `python3` is this
# function. The first run of check-known-red-evidence.py on a registry is real; each later one with the same content
# prints the kept output, without starting a Python. KNOWN_REDS_KEPT is the folder of the kept output,
# KNOWN_REDS_PYTHON3 the real python3.
python3() {
    local kept="$KNOWN_REDS_KEPT/bound"
    case "${1-} ${2-} $#" in
    */check-known-red-evidence.py\ --bound\ 2) ;;
    */check-known-red-evidence.py\ --rows\ 3 | */check-known-red-evidence.py\ --tests\ 3)
        kept=$KNOWN_REDS_KEPT/${3//\//%}
        # One classifier run reads one content, so it compares once.
        if [ "${registry_compared-}" != "$3" ]; then
            cmp -s "$3" "$kept.parsed" ||
                { : >|"$kept--rows" && : >|"$kept--tests" && cp "$3" "$kept.$$" && mv "$kept.$$" "$kept.parsed"; } || return
            registry_compared=$3
        fi
        ;;
    *)
        "$KNOWN_REDS_PYTHON3" "$@"
        return
        ;;
    esac
    [ -s "$kept$2" ] || { "$KNOWN_REDS_PYTHON3" "$@" >"$kept.$$" && mv "$kept.$$" "$kept$2"; } || return
    printf '%s\n' "$(<"$kept$2")"
}
