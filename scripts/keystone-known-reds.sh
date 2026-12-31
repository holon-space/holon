#!/usr/bin/env bash
# Classify FAILED keystone full-depth runs against the known-reds registry.
#
# Usage:
#   scripts/keystone-known-reds.sh <run.log> [<run.log> ...]
#   scripts/keystone-known-reds.sh --class <run.log>
#   scripts/keystone-known-reds.sh --stale <run.log>
#   scripts/keystone-known-reds.sh --by-time <run.log>
#
# `--class` takes exactly one log, keeps the exit codes below and prints only
# one word on stdout: `green` (exit 0, the run passed), `known-red-only` (exit
# 0, every red matched a row) or `red` (exit 1 or 3). On exit 2 it prints no word.
#
# `--stale` is for a step that its own command already judged green: it prints
# only the STALE reports below and exits 0, or 2 as below.
#
# `--by-time` says why a red nextest run is red, with one word on stdout and exit
# 0: `by-time` when the time limit stopped every test that is red outside the
# registry and none of them printed a panic, else `other`. It exits 3 without a
# word when the log admits no verdict or holds a run without its `Summary` line.
#
# A STALE report names a deterministic known red whose test (the registry's
# `Test | Registry key` table) has a nextest PASS in the log. It is a question
# for Martin and never changes the exit code.
#
# `just keystone-nightly` passes only the runs that exited non-zero, but logs
# also arrive by hand, so each log's outcome is read from the log itself. For a
# FAILED run the script extracts the failure signatures — the first message line
# of every panic, which is either the composed-keystone oracle verdict
# ("reconciled composed sequence diverged from the oracle: [(...)]") or a
# harness assertion — and matches each one against the `Match pattern` column of
# docs/Testing/KeystoneKnownReds.md. A GREEN run has nothing to classify.
#
# A keystone run also has to have DRAWN something. The keystone keeps drawing
# past a registered known red and discloses its sample as one
# `[keystone-sample] … verdict=OK|FLOOR-BREACH` line (the floor itself lives in
# ONE place, crates/holon-integration-tests/src/pbt/known_reds.rs). A keystone
# log without that line stopped at its first known red or was truncated: its
# sample is unverified, so it is a FAILURE here, not a pass-with-note.
#
# Exit 0  — nothing to triage: every extracted signature matched a `known-red`
#           row (printed as WARN), every keystone run disclosed verdict=OK,
#           and/or every log was green.
# Exit 1  — at least one signature matched nothing, a FAILED run yielded no
#           signature at all, or a keystone run's sample is below the floor /
#           undisclosed. All are regressions to triage, NOT rows to add.
#           Also a CROSS-FAMILY match: a row's wording fired from a site the
#           row does not list, which is a new failure wearing a known red's
#           words until a log proves the same root cause is re-raised there.
#           Also KNOWN TEXT IN ANOTHER TEST: a row that names tests (in its
#           `; tests` clause, its Signature or Evidence cell, or the `Test |
#           Registry key` table) matched in a test it does not name, or where
#           the log proves no test. A row that names a module covers the tests
#           of it whose function names stand in the same two cells. A row that
#           names no test covers every test. A row whose Signature pattern is
#           a status line of a workspace test (`^TIMEOUT: <unit>`) names its
#           tests there, unless it has a `; tests` clause.
#           A libtest section does not name its crate, so there a row covers its
#           test path in every binary; `cargo nextest list` shows shared paths.
# Exit 2  — usage error, missing registry, or a command this script runs
#           failed: the log is not classified, and stderr names the command.
# Exit 3  — at least one log admits no verdict: INDETERMINATE (empty, or
#           truncated before the run said anything) or UNREADABLE (no such
#           file). Never silently a pass — the input is broken, so nothing can
#           be said about the run at all. Also a nextest status label this
#           script does not know: guessing its meaning would guess the verdict.
#
# A hand-authored replay log names the case of each panic. A case's panic is
# known only when it matches exactly the row the case names (`known_red`), so
# one row never covers another case; a red case without a panic is novel.
# A case that names a row and runs green prints a NOTE line, not a failure.
# A row some case names matches nothing outside a replay log: no other log
# attributes a panic to a case, so such a panic stays novel.
#
# A panic inside a passing test is no failure either: the
# `NOTE: N panic(s) inside passing tests (ignored): <tests>` line counts it and
# names each test.
#
# The registry is the single source of truth for the patterns; this script holds
# none of its own. Apart from that, it knows two kinds of panic: the keystone's
# injected boot fault (`INJECTED_SITE` below), which is no failure at all, and
# proptest's fork-mode wrappers (`fork_wrapper` below), which follow the verdict
# of the primary panic of their own test instance.
set -eEuo pipefail
export LC_ALL=C

# Names the command by its first line: an awk program spans many.
fail() {
    echo "[known-reds] ERROR: ${1%%$'\n'*} failed (exit $2); the log is not classified." >&2
    exit 2
}
trap 'fail "$BASH_COMMAND" "$?"' ERR

class=0
stale_only=0
by_time=0
if [[ "${1:-}" =~ ^--(class|stale|by-time)$ ]]; then
    case $1 in --class) class=1 ;; --stale) stale_only=1 ;; --by-time) by_time=1 ;; esac
    if [ "$#" -ne 2 ]; then
        echo "usage: $0 $1 <run.log>" >&2
        exit 2
    fi
    shift
fi

here=$(dirname "${BASH_SOURCE[0]}")
repo_root=$(cd "$here/.." && pwd)
registry="$repo_root/docs/Testing/KeystoneKnownReds.md"

if [ "$#" -lt 1 ]; then
    echo "usage: $0 <run.log> [<run.log> ...]" >&2
    exit 2
fi
if [ ! -f "$registry" ]; then
    echo "[known-reds] registry missing: $registry" >&2
    exit 2
fi

work=$(mktemp -d)
say_class() {
    local rc=$1
    case $rc in
        0) if [ "$green" -eq 1 ]; then echo green >&3; else echo known-red-only >&3; fi ;;
        1 | 3) echo red >&3 ;;
    esac
}
say_stale() {
    [ "$1" -ne 2 ] || return 2
    awk '/^\[known-reds\] STALE: / { p = 1 } /^$/ { p = 0 } p' "$work/full-output" >&3
}
say_by_time() {
    [ "$1" -le 1 ] || return "$1"
    local started ended
    started=$(awk '/^ +Starting [0-9]+ tests? across / { n++ } END { print n + 0 }' "$work/log.1")
    ended=$(awk '/^ +Summary \[/ { n++ } END { print n + 0 }' "$work/log.1")
    if [ "$started" -ne "$ended" ]; then
        echo "[known-reds] INCOMPLETE: the log starts $started test run(s) and ends $ended." >&2
        return 3
    fi
    if [ "$novel" -gt 0 ] && [ "$novel" -eq "$stopped" ] && [ "$cross" -eq 0 ] && [ "$other" -eq 0 ] && [ "$sample_bad" -eq 0 ]; then echo by-time >&3; else echo other >&3; fi
}
if [ "$class" -eq 1 ] || [ "$stale_only" -eq 1 ] || [ "$by_time" -eq 1 ]; then
    exec 3>&1 >"$work/full-output"
    green=0
fi
trap 'rc=$?; [ "$class" -eq 0 ] || say_class "$rc"; [ "$stale_only" -eq 0 ] || { say_stale "$rc" && rc=0 || rc=$?; }; [ "$by_time" -eq 0 ] || { say_by_time "$rc" && rc=0 || rc=$?; }; rm -rf "$work" || fail "rm -rf $work" "$?"; exit "$rc"' EXIT

# A flow job log carries `YYYY-MM-DDTHH:MM:SSZ ` before every line of the run's
# output; every extraction below is anchored on the run's own text, so each log
# is read through this one filter. Lines without the prefix pass unchanged.
strip_job_timestamp() {
    sed -E 's/^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z //'
}

# The input logs' `BASE:`/`TREE:` lines head the output, so a tee of it names
# the tree it judged. An unreadable log is reported in the loop below.
log_seq=0
for log in "$@"; do
    [ -f "$log" ] && [ -r "$log" ] || continue
    strip_job_timestamp <"$log" >"$work/log.$((++log_seq))"
    awk '/^BASE: / && !b { print; b = 1 } /^TREE: / && !t { print; t = 1 } b && t { exit }' "$work/log.$log_seq"
done | awk '!seen[$0]++'

# Registry rows come from scripts/check-known-red-evidence.py, the one parser of
# the table (it also lints it); only `known-red` rows classify. A cell cannot
# hold a literal `|` (the table separator), so a pattern writes alternation as
# `&#124;`, decoded by that parser.
#
# `site` is an ERE over `<file>:<line>:<col>` listing every MEASURED site that
# reports the row's root cause — one row per root cause, so the ERE alternates
# over the asserting site and each harness that re-raises its verdict (the
# windowed GPUI loop re-reports the composed keystone's verdict at its own
# site). Empty means the row is not pinned yet (no evidence log on this machine
# to measure it from) and is not site-checked. A pinned row whose wording
# matches a signature from ANOTHER site is a cross-family match: the run fails
# loudly rather than re-attributing the signature (Martin, 2026-10-13).
#
# `companions` are invariant-id globs the row's root cause also trips; see the
# matching awk for when they count.
rows="$work/rows"
python3 "$repo_root/scripts/check-known-red-evidence.py" --rows "$registry" >"$rows"
if [ ! -s "$rows" ]; then
    echo "[known-reds] registry has no known-red rows — every failure is novel."
fi
bound="$work/bound"
python3 "$repo_root/scripts/check-known-red-evidence.py" --bound >"$bound"
tests="$work/tests"
python3 "$repo_root/scripts/check-known-red-evidence.py" --tests "$registry" >"$tests"

# The keystone's `BootFault::TaskPanic` panics on purpose and asserts the
# disclosure itself. Only this payload at this site is no failure: it is
# removed before the outcome is read, so it can neither fail a green run nor
# take the PRIMARY slot from a real failure.
export INJECTED_SITE=crates/holon-integration-tests/src/pbt/composed/boot_fault.rs:22:5
export INJECTED_PAYLOAD='keystone boot fault: injected task panic'
injected=0

# grep whose "no line selected" (exit 1) is a result; any other exit stops the run.
grep_selecting() {
    local rc=0
    grep "$@" || rc=$?
    [ "$rc" -le 1 ] || fail "grep $*" "$rc"
    return "$rc"
}

# awk whose `exit 3` is a verdict it printed itself (the log admits none); any
# other failure stops the run.
awk_verdict() {
    local rc=0
    awk "$@" || rc=$?
    [ "$rc" -ne 3 ] || exit 3
    [ "$rc" -eq 0 ] || fail "awk" "$rc"
}

# A keystone log must disclose the sample its verdict rests on. Prints the
# disclosure and counts the log into `sample_bad` when the sample is below the
# floor or absent. It runs outside any condition, so a failing command in it
# still stops the run.
check_sample() {
    local log="$1" line
    # A run of the HEADLESS keystone only, read from the test runner's own
    # lines: cargo build output names the target without running it, and
    # `general_e2e_composed_pbt_windowed` discloses no sample.
    grep_selecting -qE "^[[:space:]]*test general_e2e_composed_pbt::general_e2e_composed_pbt |thread 'general_e2e_composed_pbt::general_e2e_composed_pbt'|::integration general_e2e_composed_pbt::general_e2e_composed_pbt\$" "$log" || return 0
    line=$(awk 'index($0, "[keystone-sample] cases=") { l = $0 } END { print l }' "$log")
    if [ -z "$line" ]; then
        echo "SAMPLE: UNDISCLOSED — this keystone run printed no [keystone-sample] line, so"
        echo "        it stopped at its first failure (or was truncated) instead of drawing on."
        echo "        Nothing can be said about draws it never made."
        sample_bad=$((sample_bad + 1))
        return 0
    fi
    echo "SAMPLE: ${line#*\] }"
    [ "$line" != "${line%verdict=OK*}" ] || sample_bad=$((sample_bad + 1))
}

# What the log says the run DID: `failed`, `green`, or `indeterminate` (it says
# nothing either way). Read from the harness's own verdict lines — cargo test's
# `test result:`, cargo's and just's failure diagnostics, nextest's `Summary` /
# `FAIL` — because the classifier is handed logs by hand as often as by
# `just keystone-nightly`, and a green run's absence of panics is not a missing
# signature.
#
# Precedence is deliberate where a log carries BOTH a green verdict and
# something error-shaped: only the harness's own failure vocabulary outranks an
# explicit `test result: ok.`, because a test that prints a line starting
# `error: ` on its own stdout has not failed, and reading it as one reproduces
# the very false alarm this classifier exists to avoid. With no green verdict to
# weigh it against, any error-shaped line still counts as failure evidence.
harness_failed_re='^test result: FAILED|^ +(FAIL|FAIL \+ LEAK|FLKY-FL [0-9]+/[0-9]+) \[|tests run:.* [1-9][0-9]* (failed|timed out)|^error: (test failed|could not compile|recipe .* failed|process didn.t exit successfully|linking with|failed to run custom build command)'
green_verdict_re='^test result: ok\.|tests run: [0-9]+ passed'
any_error_re='^error(\[[A-Za-z0-9]+\])?: '

log_outcome() {
    local log="$1"
    if grep_selecting -qE "$harness_failed_re" "$log"; then
        printf 'failed'
    elif grep_selecting -qE "$green_verdict_re" "$log"; then
        printf 'green'
    elif grep_selecting -qE "$any_error_re" "$log"; then
        printf 'failed'
    else
        printf 'indeterminate'
    fi
}

novel=0
stopped=0
matched=0
cross=0
other=0
collateral=0
in_passing=0
sample_bad=0
log_seq=0
green=0
green_declared=0
indeterminate=0
unreadable=0
: >"$work/novel"
: >"$work/hits"
: >"$work/dropped"
: >"$work/stale"

for log in "$@"; do
    if [ ! -f "$log" ] || [ ! -r "$log" ]; then
        echo "[known-reds] UNREADABLE: $log — not a readable file." >&2
        unreadable=$((unreadable + 1))
        continue
    fi
    nlog="$work/log.$((++log_seq))"

    # A panic prints "thread '…' panicked at <file>:<line>:" and the message on
    # the NEXT line; that message line IS the signature. Proptest re-panics on
    # every shrink step, so one failing case yields dozens of near-identical
    # lines — hence the aggregation below.
    #
    # In a nextest log every line of test output belongs to one test instance
    # (a unit in one run; each `Starting` line opens a run):
    # the captured block (indented by 4) under its status line, or, under
    # `--no-capture`, the lines between its `START` and its status line. Thread
    # names cannot do this: a `harness = false` binary panics on `main`, a test
    # may panic on a worker thread, and names repeat across binaries.
    #
    # Under `--no-capture` behind its marker line nextest runs one test at a
    # time until the run's `Summary`, so START to status proves the owner as a
    # captured block does; a panic owned so by a passing test is dropped.
    #
    # A panic on the thread of a passing libtest test (a `should_panic` test,
    # or one that catches the panic) is dropped. Its thread name must equal
    # the full name of a test whose `test <name> ... ` head ran in the same
    # libtest run (`running N tests` up to the next one, within the owning
    # nextest instance, else within one cargo `Running` section), and that
    # run's `failures:` list must not name it. The verdict words are never
    # read: other threads' text splices into them in every way. libtest's
    # main thread writes the list after every test has ended, so the list is
    # whole unless the run's last `test result:` failed count disagrees with
    # it; then, or without that line, the run drops none.
    #
    # Another thread's output can also split a head. Text before the name on
    # the head's line is skipped. A head cut after the name, or after its
    # `' (`, continues the one head its scope has open; with two or more open,
    # its name and that of the head it leaves open are lost and the panics
    # stay classified. A location cut before its `<line>:<col>:` is completed
    # by a later line, and the message is the line after that one. A panic
    # whose message line is missing (another head follows, or the log ends)
    # is printed with a fixed message.
    #
    # A failed test whose output holds a panic has that panic as its signature.
    # A timeout's signature starts with its test instance, so the matching pass
    # can read it beside that instance's panics. Otherwise its status line is the signature, under nextest's long label
    # (`TMT` reads as `TIMEOUT`), followed by the first `Error: ` line of its
    # output when it returned one, so two root causes stay two signatures.
    # A signal-6 abort whose own output has a line `HANG WATCHDOG: <its test> exceeded <N> s`
    # is `WATCHDOG: <binary id> <test>`: the watchdog ended it, not a crash.
    # Labels are nextest-runner's reporter/displayer/imp.rs `status_str` /
    # `short_status_str`; a label outside that set stops the run (exit 3).
    #
    # A retried test's last failing `TRY n` line is its verdict, judged by that
    # try's own output (the output after a status line is its try's). When a
    # later try passes (`FLAKY n/m`), its failed tries and their panics are not
    # failures. The stress index `[i/n]` is dropped from the signature so a
    # pattern names the test once; nextest also repeats status lines in its
    # closing summary, hence the dedup.
    #
    # The injected boot-fault panic is counted into `injected`, not printed. A
    # panic line starts with its test instance when the text proves the owner
    # (otherwise \034 and the name of the libtest test whose thread panicked, when
    # a head of that test ran in its libtest run, else empty) and \035: the scope
    # of a row's collateral pairs and of a row's tests.
    sigs="$work/sigs"
    SRC_LOG="$log" awk_verdict -v pins_path="$tests" '
        # The thread name of panic head `line`, or "" when the text lost it,
        # or the open head'"'"'s text behind `open_mark` when the line continues one.
        function thread_of(line,    t, s) {
            sub(/^ +/, "", line)
            t = substr(line, 9)
            if (index(line, "thread " q) == 1 && index(t, q)) return substr(t, 1, index(t, q) - 1)
            # Text written before the name on its line; `"`, `(`, `[` and `=` glued to it are not part of it.
            if (match(line, "[^ " q "]*" q " [(][0-9]+[)] panicked at |[^ " q "]*" q " panicked at ") && substr(line, RSTART, 1) != q) {
                t = substr(line, RSTART, index(substr(line, RSTART), q) - 1)
                sub(/^[="([]+/, "", t)
                s = scope()
                if (substr(line, RSTART - 8, 8) != "thread " q) closes_head(s)
                return t
            }
            # Text written after the name: the head continues an open one.
            s = scope()
            if (!open_heads[s]) return ""
            return closes_head(s) ? open_mark head_name[s] : ""
        }
        # Closes one open head of scope `s`; whether it was the only one open.
        function closes_head(s) {
            if (!open_heads[s]) return 0
            if (!--open_heads[s]) return 1
            head_name[s] = ""
            return 0
        }
        # The name `thread_of` read in libtest run `u`: an open head names the
        # one test of `u` whose full name ends its text behind a character no
        # name holds, or starts its text followed by a character no name holds
        # or by another test'"'"'s `test ` line; either way optionally with a
        # verdict word glued behind it.
        function named(u, t,    i, n, w, found) {
            if (substr(t, 1, 1) != open_mark) return t
            t = substr(t, 2); found = ""
            for (i = 1; i <= n_ran[u]; i++) {
                n = ran_name[u, i]
                for (w = 1; w <= 3; w++)
                    if (ends_name(t, n glued[w]) || starts_name(t, n glued[w])) {
                        if (found != "" && found != n) return ""
                        found = n
                    }
            }
            return found
        }
        function ends_name(t, n,    p) {
            p = length(t) - length(n)
            return p >= 0 && substr(t, p + 1) == n && (p == 0 || substr(t, p, 1) !~ /[A-Za-z0-9_:-]/)
        }
        function starts_name(t, n,    p) {
            p = length(n) + 1
            return substr(t, 1, p - 1) == n && (substr(t, p, 1) !~ /[A-Za-z0-9_:-]/ || substr(t, p, 5) == "test ")
        }
        function head_starts(line) { return index(line, "thread " q) || line ~ /panicked at / }
        # Each `thread '"'"'<name>` or `thread '"'"'<name>'"'"' (…` on a line opens a panic
        # head; it stays open until a `… panicked at` line continues it. A
        # later `<name>'"'"' (` line names the one open head.
        function track_head(line,    rest, i, j, seg, s, n, name) {
            if (line ~ /panicked at /) return
            s = scope()
            if (!index(line, "thread " q)) {
                if (match(line, "[^ " q "]+" q " [(]")) head_name[s] = substr(line, RSTART, RLENGTH - 3)
                return
            }
            rest = line; n = 0
            while ((i = index(rest, "thread " q)) > 0) {
                rest = substr(rest, i + 8)
                seg = (j = index(rest, "thread " q)) ? substr(rest, 1, j - 1) : rest
                if ((i = index(seg, q))) {
                    if (substr(seg, i, 3) != q " (") continue
                    seg = substr(seg, 1, i - 1)
                }
                if (!n++) name = seg
            }
            if (!n) return
            if (!open_heads[s]) head_name[s] = n == 1 ? name : ""
            open_heads[s] += n
        }
        # Sets LABEL, STRESS and UNIT from a nextest status line, whose label
        # nextest right-aligns in 12 columns and spells in capitals; returns 0
        # for any other line.
        function parse_status(line,    head) {
            if (!match(line, /^ *[A-Z][A-Za-z0-9 +\/-]* \[[^]]*\] /)) return 0
            head = substr(line, 1, RLENGTH)
            LABEL = head; sub(/^ +/, "", LABEL); sub(/ +\[[^]]*\] $/, "", LABEL)
            if (index(head, " [") != (length(LABEL) < 12 ? 13 : length(LABEL) + 1)) return 0
            if (LABEL ~ /[a-z]/ && LABEL !~ /^(Summary|Stress test)$/) return 0
            UNIT = substr(line, RLENGTH + 1)
            STRESS = ""
            if (match(UNIT, /^\[[0-9]+\/[0-9]+\] /)) {
                STRESS = substr(UNIT, 1, RLENGTH); UNIT = substr(UNIT, RLENGTH + 1)
            }
            sub(/^\([^)]*\) /, "", UNIT)
            return 1
        }
        function unknown_label(label) {
            stopped = 1
            printf "[known-reds] UNKNOWN nextest status label \"%s\" at %s:%d — the classifier cannot read this run.\n", label, ENVIRON["SRC_LOG"], FNR >"/dev/stderr"
            exit 3
        }
        # The long label of a failing status, short or long form.
        function long_label(s) {
            if (s ~ /^(TMT|TIMEOUT)$/) return "TIMEOUT"
            if (s ~ /^(LKFAIL|LEAK-FAIL)$/) return "LEAK-FAIL"
            if (s ~ /^(FL\+LK|FAIL \+ LEAK)$/) return "FAIL + LEAK"
            if (s ~ /^SIG [0-9]+$/) return "ABORT " s
            if (s ~ /^(FAIL|XFAIL|ABORT|ABORT SIG [0-9]+)$/) return s
            if (s ~ ("^(" signals ")$")) return "SIG" s
            if (s ~ ("^SIG(" signals ")$")) return s
            unknown_label(LABEL)
        }
        # "progress", "meta", "pass" or "fail" (setting FAIL_LABEL).
        function outcome(label,    s) {
            if (label ~ /^(Summary|Stress test|SKIP|SETUP|SETUP SLOW|SETUP PASS|SETUP LEAK|SETUP TMPASS)$/) return "meta"
            if (label ~ /^SETUP /) {
                s = label; sub(/^SETUP /, "", s)
                FAIL_LABEL = "SETUP " long_label(s)
                return "fail"
            }
            s = label; sub(/^TRY [0-9]+ /, "", s)
            if (s ~ /^(START|SLOW|TRMNTG|TERMINATING)$/) return "progress"
            if (s ~ /^(PASS|LEAK|TMPASS|TIMEOUT-PASS|SLOW \+ LEAK|SLOW\+TMPASS)$/ || s ~ /^FLAKY [0-9]+\/[0-9]+$/) return "pass"
            if (s ~ /^FLKY-FL [0-9]+\/[0-9]+$/) { FAIL_LABEL = "FLKY-FL"; return "fail" }
            FAIL_LABEL = long_label(s)
            return "fail"
        }
        # OWNER is the test instance whose output the current line is.
        function track_status(o, inst) {
            if (o == "progress") {
                if (LABEL ~ /START$/) live = inst
                captured = ""
            } else if (o == "meta") {
                captured = ""; live = ""
                if (LABEL == "Summary") serial = 0
            } else {
                if (inst == live) live = ""
                captured = inst
            }
        }
        function track_line(line) {
            if (captured != "" && line !~ /^(    |  [a-z]+ ───$|$)/) captured = ""
            OWNER = captured != "" ? captured : live
        }
        function scope() { return OWNER != "" ? OWNER : section }
        # Whether the text proves which test the current line belongs to.
        function owner_certain() { return captured != "" || (serial && live != "") }
        # The libtest run of the current line: its scope and the line of its
        # `running N tests`.
        function unit() { return scope() SUBSEP unit_of[scope()] }
        function track_unit(line) { if (line ~ /^ *running [0-9]+ tests?\r?$/) unit_of[scope()] = FNR }
        # Whether libtest run `u` reports the test named `name` as passing.
        function passing_name(u, name,    k) {
            k = u SUBSEP name
            return name != "" && (k in ran) && !(k in listed) && (u in result_failed) && result_failed[u] == n_listed[u] + 0
        }
        # Whether the output of test instance `inst` holds a panic that is not
        # a passing test'"'"'s own.
        function has_real_panic(inst, t,    k, parts) {
            for (k in panics) {
                split(k, parts, SUBSEP)
                if (parts[1] == inst && ((k SUBSEP t) in panic_try) && !passing_name(parts[1] SUBSEP parts[2], named(parts[1] SUBSEP parts[2], parts[3]))) return 1
            }
            return 0
        }
        # The pass/fail status of `inst` that owns a panic at line `at`: the one
        # that opened its captured block, or the one that ends its serial run.
        function status_at(inst, at, opened,    k, o) {
            o = ""
            for (k = 1; k <= n_status[inst]; k++) {
                if (status_line[inst, k] < at) o = status_is[inst, k]
                else return opened ? o : status_is[inst, k]
            }
            return opened ? o : ""
        }
        function try_of(label,    n) {
            n = label; sub(/^TRY /, "", n); sub(/ .*$/, "", n)
            return n
        }
        function try_no(label) { return label ~ /^TRY [0-9]+ / ? try_of(label) : 0 }
        # Judges the panic with message `msg`, by the head that the globals u,
        # owner, certain, name, at, opened and loc hold.
        function judge(msg) {
            if ((owner in passed) && !(owner in flaky_failed)) return
            if (certain && status_at(owner, at, opened) == "pass") {
                in_passing++; sub(/^[0-9]+\/(\[[0-9]+\/[0-9]+\] )?/, "", owner); print owner >>dropped_out; return
            }
            if (passing_name(u, name)) { in_passing++; print name >>dropped_out; return }
            sub(/^ +/, "", msg)
            if (replay_case != "") { msg = msg "\037" replay_case "\037" declared[replay_case]; judged[replay_case] = 1 }
            if (loc == ENVIRON["INJECTED_SITE"] && msg == ENVIRON["INJECTED_PAYLOAD"]) injected++
            else print (certain ? owner : (name != "" && ((u SUBSEP name) in ran) ? "\034" name : "")) "\035" loc "\t" msg
        }
        # Location `head`, cut before its last colon, completed by the digits
        # and colons that end `line`; "" when they do not complete it.
        function completed(head, line) {
            sub(/\r$/, "", line)
            if (!match(line, /[0-9:]+$/)) return ""
            head = head substr(line, RSTART)
            return head ~ /:[0-9]+:[0-9]+:$/ ? substr(head, 1, length(head) - 1) : ""
        }
        function emit(sig, inst) {
            if (!((inst SUBSEP sig) in killed)) { killed[inst SUBSEP sig] = 1; print (inst != "" ? inst "\035" : "") "nextest\t" sig }
        }
        BEGIN {
            split("|ok|FAILED", glued, "|"); no_message = "(no message line: another panic head follows)"
            while ((r = (getline pin < pins_path)) > 0) { split(pin, f, "\037"); pinned[f[1]] = f[2] }
            if (r < 0) { printf "[known-reds] cannot read %s\n", pins_path >"/dev/stderr"; exit 2 }
            close(pins_path)
        }
        FNR == 1 { section = ""; live = ""; captured = ""; serial = 0; marked = 0; run = 0; replay_case = ""; split("", open_heads); split("", head_name); split("", unit_of) }
        # The line after a judged head is its message, unless it starts a head of its own.
        judging {
            judging = 0
            if (!head_starts($0)) { track_line($0); track_head($0); track_unit($0); judge($0); next }
            judge(no_message)
        }
        # The marker comes before the `Starting` of its run; a run cut off before
        # its `Summary` does not carry it into the next run.
        index($0, "ignoring --test-threads because --no-capture is specified") { marked = 1 }
        # The header of a cargo run ends any nextest instance, so a cut-off one owns none of the panics of the later run.
        /^ +Running .* \(.*\)$/ || /^ +Doc-tests / { section = FNR ": " $0; live = ""; captured = ""; serial = 0 }
        /^ +Starting [0-9]+ tests? across / { run++; serial = marked; marked = 0 }
        # A location cut before its `<line>:<col>:` continues on the first later
        # line that completes it, before the next head, verdict line or run.
        FNR == NR && cut_at != "" {
            if (head_starts($0) || /test [^ ]+ |running [0-9]+ tests?|^ +(Running|Doc-tests|Starting) / || parse_status($0)) cut_at = ""
            else if ((loc = completed(cut_head, $0)) != "") { tail_at[cut_at] = FNR; tail_loc[cut_at] = loc; cut_at = "" }
        }
        FNR == NR {
            if (parse_status($0)) {
                inst = run "/" STRESS UNIT
                o = outcome(LABEL)
                track_status(o, inst)
                try_now[inst] = try_no(LABEL)
                if (o == "pass" || o == "fail") { n_status[inst]++; status_line[inst, n_status[inst]] = FNR; status_is[inst, n_status[inst]] = o }
                if (o == "pass" && (UNIT in pinned) && !(UNIT in stale)) { stale[UNIT] = 1; print pinned[UNIT] "\t" UNIT "\t" ENVIRON["SRC_LOG"] ":" FNR >>stale_out }
                if (LABEL ~ /^FLAKY / || (LABEL ~ /^TRY / && o == "pass")) passed[inst] = 1
                else if (LABEL ~ /^FLKY-FL /) flaky_failed[inst] = 1
                else if (LABEL ~ /^TRY [0-9]+ / && o == "fail" && try_of(LABEL) + 0 > last_try[inst] + 0) last_try[inst] = try_of(LABEL)
                next
            }
            track_line($0)
            track_head($0)
            track_unit($0)
            # The `failures:` list names one test per line, indented 4 deeper.
            if (listing != "" && $0 ~ list_re) {
                name = $0; sub(/^ +/, "", name); sub(/\r$/, "", name)
                if (!((listing SUBSEP name) in listed)) { listed[listing SUBSEP name] = 1; n_listed[listing]++ }
            } else listing = ""
            if (match($0, /^ *failures:\r?$/)) { listing = unit(); list_re = "^" substr($0, 1, index($0, "f") - 1) "    [^ ]+\r?$" }
            if (match($0, /^ *test result: (ok|FAILED)\. [0-9]+ passed; [0-9]+ failed/)) {
                n = substr($0, RSTART, RLENGTH); sub(/ failed$/, "", n); sub(/^.* /, "", n)
                result_failed[unit()] = n
            }
            # Unbuffered stderr of another thread can put any text, even part of
            # a word, before the head on its line, and several verdict lines on one line.
            rest = $0
            while (match(rest, /test [^ ]+ (- should panic )?\.\.\. /)) {
                name = substr(rest, RSTART + 5, RLENGTH - 5); sub(/ (- should panic )?\.\.\. $/, "", name)
                if (!((unit() SUBSEP name) in ran)) ran_name[unit(), ++n_ran[unit()]] = name
                ran[unit() SUBSEP name] = 1
                rest = substr(rest, RSTART + RLENGTH)
            }
            if (/panicked at /) {
                panics[unit() SUBSEP thread_of($0)]++
                panic_try[unit() SUBSEP thread_of($0) SUBSEP try_now[scope()]] = 1
                cut_head = $0; sub(/^.*panicked at /, "", cut_head); sub(/\r$/, "", cut_head)
                cut_at = cut_head !~ /:[0-9]+:[0-9]+:$/ && cut_head ~ /(\.rs|:|:[0-9]+|:[0-9]+:[0-9]*)$/ ? FNR : ""
            }
            else if (OWNER != "" && /^ *Error: / && !((OWNER SUBSEP try_now[OWNER]) in error_of)) {
                error_of[OWNER, try_now[OWNER]] = $0; sub(/^ +/, "", error_of[OWNER, try_now[OWNER]])
            }
            # The watchdog line of the test whose output this is: an abort it explains gets its own label.
            if (OWNER != "" && match($0, /^ *HANG WATCHDOG: [^ ]+ exceeded [0-9]+ s/)) {
                watchdog = substr($0, RSTART, RLENGTH); sub(/^ *HANG WATCHDOG: /, "", watchdog); sub(/ exceeded [0-9]+ s$/, "", watchdog)
                watchdog_of[OWNER, try_now[OWNER], watchdog] = 1
            }
            next
        }
        parse_status($0) {
            inst = run "/" STRESS UNIT
            o = outcome(LABEL)
            track_status(o, inst)
            if (o != "fail") next
            if (LABEL ~ /^SETUP /) { emit(FAIL_LABEL ": " UNIT); next }
            if ((inst in passed) && !(inst in flaky_failed)) next
            if (LABEL ~ /^TRY [0-9]+ / && try_of(LABEL) != last_try[inst]) next
            vtry = try_no(LABEL)
            if (FAIL_LABEL == "TIMEOUT") emit(FAIL_LABEL ": " UNIT, inst)
            else if (FAIL_LABEL ~ /^(SIGABRT|ABORT SIG 6)$/ && ((inst SUBSEP vtry SUBSEP substr(UNIT, index(UNIT, " ") + 1)) in watchdog_of)) emit("WATCHDOG: " UNIT, inst)
            else if (FAIL_LABEL !~ /^(FAIL|FAIL \+ LEAK|FLKY-FL)$/) emit(FAIL_LABEL ": " UNIT, inst)
            else if (!has_real_panic(inst, vtry)) emit(FAIL_LABEL ": " UNIT (((inst SUBSEP vtry) in error_of) ? ": " error_of[inst, vtry] : ""), inst)
            next
        }
        { track_line($0); track_head($0); track_unit($0) }
        # A hand-authored replay names the case it runs and the row that case
        # is registered under; a panic between those lines is that case'"'"'s.
        /\[hand-authored regression\] running case "/ {
            replay_case = $0; sub(/^.*running case "/, "", replay_case); sub(/".*$/, "", replay_case)
            declared[replay_case] = match($0, /\(known red: [^,]*,/) ? substr($0, RSTART + 12, RLENGTH - 13) : ""
        }
        /\[hand-authored regression\] (PASSED|RED) case "/ {
            if (/\] RED case "/) red_case[replay_case] = 1
            else if (declared[replay_case] != "") print "note\t" replay_case "\037" declared[replay_case]
            replay_case = ""
        }
        /panicked at / {
            u = unit(); owner = OWNER; certain = owner_certain(); name = named(u, thread_of($0)); at = FNR; opened = captured != ""
            if (FNR in tail_at) { pending = FNR; next }
            loc = $0; sub(/^.*panicked at /, "", loc); sub(/\r$/, "", loc); sub(/:$/, "", loc)
            judging = 1
            next
        }
        FNR == tail_at[pending] { loc = tail_loc[pending]; pending = ""; judging = 1; next }
        END {
            if (judging && !stopped) judge(no_message)
            print injected + 0, in_passing + 0 >injected_out
            if (!stopped)
                for (c in red_case) if (!(c in judged)) print "-\tthe red case printed no panic\037" c "\037" declared[c]
        }' q="'" open_mark="$(printf '\001')" signals="HUP|INT|QUIT|ILL|TRAP|ABRT|BUS|FPE|KILL|USR1|SEGV|USR2|PIPE|ALRM|TERM" injected_out="$work/injected" dropped_out="$work/dropped" stale_out="$work/stale" "$nlog" "$nlog" >"$sigs"

    read -r log_injected log_in_passing <"$work/injected"
    in_passing=$((in_passing + log_in_passing))
    if [ "$log_injected" -gt 0 ]; then
        echo "[known-reds] INJECTED: $log_injected keystone boot-fault panic(s) at $INJECTED_SITE in $log — expected, not a failure."
        injected=$((injected + log_injected))
    fi

    # Panics ARE failure evidence, and outrank the verdict lines: a run killed
    # mid-shrink is truncated before cargo ever prints `test result:`.
    if [ -s "$sigs" ]; then
        outcome=failed
    else
        outcome=$(log_outcome "$nlog")
    fi

    if [ "$outcome" = green ]; then
        echo "[known-reds] GREEN: $log — run passed, nothing to classify."
        green=$((green + 1))
        continue
    fi

    if [ "$outcome" = indeterminate ]; then
        echo "[known-reds] INDETERMINATE: $log — the log states no pass/fail"
        echo "               outcome (empty, truncated before any verdict, or not a"
        echo "               keystone run log). Tail:"
        tail -20 "$nlog" | sed 's/^/               | /'
        indeterminate=$((indeterminate + 1))
        continue
    fi

    if [ ! -s "$sigs" ]; then
        echo "[known-reds] NOVEL: $log — run failed but no panic signature was extracted"
        echo "               (compile error or a new failure shape). Tail:"
        tail -20 "$nlog" | sed 's/^/               | /'
        novel=$((novel + 1))
        continue
    fi

    base=${log##*/}
    echo ""
    echo "=== $base ==="

    # One awk matches every signature against every row. It prints the
    # PRIMARY and shrink-tail entries, appends novel signatures to `novel` and
    # known-red hits (`<row index>\t<example>`) to `hits`, and writes this
    # log's counts to `counts`.
    #
    # Volatile payloads (per-run UUIDs, span Ids, resolver-map contents,
    # split-block indices) are normalized away, so dedup and registry matching
    # operate on the stable shape of the signature.
    #
    # A registry row names ONE violation, so a signature is known only when each
    # of its violations is: an oracle verdict
    # `…diverged from the oracle: [("inv-a", "…"), ("inv-b", "…")]…` splits per
    # invariant, and an `inv-sql-budget` message of N violations splits into N
    # `1 budget violation(s)` messages. A budget message that holds a different
    # number of violations than it announces stops the run (exit 3): the split
    # cannot be trusted, so neither can a verdict. A violation no pattern knows
    # is still known when its invariant is a companion of a row hit by ANOTHER
    # violation of the same signature: alone, a companion is novel.
    #
    # The FIRST panic is what actually failed the run; proptest then re-runs
    # the same case (or a genuinely different one) while shrinking, so every
    # panic after it is a shrink-tail re-panic — printed separately so it
    # can't be mistaken for the run's real failure.
    #
    # A panic is collateral (unwind noise from a thread tearing down after some
    # other panic) when its payload is an opaque `Any { .. }` or it originates
    # in tracing-subscriber's span teardown, not in workspace code. It is also
    # collateral when it matches a collateral pair of a row that another panic
    # of its proven test instance matched, and no other signature of that
    # instance is novel or cross-family; the first pass over the signatures
    # finds those instances. A fork wrapper is collateral in an instance whose
    # other signatures are all known and at least one matched a row; without
    # such a primary in its instance it is novel. Collateral
    # is reported but never counts toward novel/matched or the verdict. The
    # keystone's own sample-floor panic is reported through the sample verdict
    # below, and the hand-authored replay's closing report lists cases that
    # are each judged on their own panic: neither is a signature.
    LOG_BASE="$base" WORK="$work" awk_verdict '
        function normalize(s,    out, pre) {
            if (s ~ /^Test failed: .*\.$/) s = substr(s, 14, length(s) - 14)
            gsub(/[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}/, "<uuid>", s)
            out = ""
            while (match(s, /Id\([0-9]+\)/)) {
                pre = substr(s, RSTART - 1, 1)
                out = out substr(s, 1, RSTART - 1) ((RSTART == 1 || pre !~ /[A-Za-z0-9_]/) ? "Id(N)" : substr(s, RSTART, RLENGTH))
                s = substr(s, RSTART + RLENGTH)
            }
            s = out s
            gsub(/Mapped: \[[^]]*\]/, "Mapped: [...]", s)
            gsub(/split-[0-9]+/, "split-N", s)
            return s
        }
        # The end of the Debug-escaped string that opens at s[p], or 0.
        function string_end(s, p,    c) {
            for (p++; p <= length(s); p++) {
                c = substr(s, p, 1)
                if (c == "\\") p++
                else if (c == "\"") return p
            }
            return 0
        }
        # Fills PIECE[1..n] with the violations of `sig`, each shaped as the
        # panic would read had that violation fired alone; returns n.
        function split_violations(sig,    at, prefix, n, p, id_end, msg_end, head, msg, suffix, budget_head, i, announced, rest, k, one, j, out) {
            PIECE[1] = sig
            at = index(sig, "diverged from the oracle: [(")
            if (at == 0) return 1
            at += length("diverged from the oracle: ")
            prefix = substr(sig, 1, at - 1)
            n = 0; p = at + 1
            while (1) {
                if (substr(sig, p, 2) != "(\"") return 1
                id_end = string_end(sig, p + 1)
                if (!id_end || substr(sig, id_end, 3) != "\", ") return 1
                msg_end = string_end(sig, id_end + 3)
                if (!msg_end || substr(sig, msg_end + 1, 1) != ")") return 1
                n++
                head[n] = substr(sig, p, id_end + 4 - p)
                msg[n] = substr(sig, id_end + 4, msg_end - id_end - 4)
                p = msg_end + 2
                if (substr(sig, p, 2) == ", ") { p += 2; continue }
                if (substr(sig, p, 1) == "]") break
                return 1
            }
            suffix = substr(sig, p + 1)
            budget_head = "[inv-sql-budget] 1 budget violation(s):\\n  "
            out = 0
            for (i = 1; i <= n; i++) {
                if (!match(msg[i], /^\[inv-sql-budget\] [0-9]+ budget violation\(s\):\\n  /)) {
                    PIECE[++out] = prefix "[" head[i] msg[i] "\")]" suffix
                    continue
                }
                announced = substr(msg[i], length("[inv-sql-budget] ") + 1) + 0
                rest = substr(msg[i], RLENGTH + 1)
                k = 0
                # Every metric label, not only sql_*: the budget also writes wall, query and memory ceilings.
                while (match(rest, /\\n  [^ ]+\.[a-z_]+: /)) {
                    one[++k] = substr(rest, 1, RSTART - 1)
                    rest = substr(rest, RSTART + 4)
                }
                one[++k] = rest
                if (k != announced) {
                    printf "[known-reds] ERROR: an inv-sql-budget message announces %d violation(s) but splits into %d: %s\n", announced, k, msg[i] >"/dev/stderr"
                    stopped = 1
                    exit 3
                }
                for (j = 1; j <= k; j++) PIECE[++out] = prefix "[" head[i] budget_head one[j] "\")]" suffix
            }
            while (out > 1 && PIECE[out] == "") out--
            return out
        }
        function glob_re(g,    r, i, c) {
            r = "^"
            for (i = 1; i <= length(g); i++) {
                c = substr(g, i, 1)
                if (c == "*") r = r ".*"
                else if (c == "?") r = r "."
                else if (index("\\.[]^$+{}()|/", c)) r = r "\\" c
                else r = r c
            }
            return r "$"
        }
        function row_index(k,    i) {
            for (i = 1; i <= nrows; i++) if (key[i] == k) return i
            return 0
        }
        # Whether row `i` covers the test instance `inst`, or else the libtest test
        # `name`: a row without tests covers every test, a row with tests only a
        # proven owner whose unit it names, or a libtest test whose name is the test
        # path of one of them. A hand-authored replay case names its row itself.
        function covers(i, inst, name,    u) {
            if (ntests[i] == 0 || replay_case != "") return 1
            if (inst == "") return name != "" && (i SUBSEP " " name) in path_of
            u = inst
            sub(/^[0-9]+\/(\[[0-9]+\/[0-9]+\] )?/, "", u)
            return (i SUBSEP u) in test_of
        }
        # Matches the violations of `norm` at `loc` in instance `inst` (libtest test `name`) against the rows:
        # sets HIT[1..nhits], cross_hit, other_hit (a row whose wording and site match a violation in a test
        # the row does not name) and novel_pieces (the violations neither a row nor a companion knows).
        function match_rows(norm, loc, inst, name,    n, i, j, h, g, ng, hit, wrong_site, elsewhere, nunmatched, invariant, at, cut, claimed, globs) {
            n = split_violations(norm)
            nhits = 0; cross_hit = 0; other_hit = 0; nunmatched = 0
            split("", is_hit)
            for (j = 1; j <= n; j++) {
                hit = 0; wrong_site = 0; elsewhere = 0
                for (i = 1; i <= nrows; i++) {
                    if (!(PIECE[j] ~ pat[i]) || (replay_case == "" && (key[i] in bound))) continue
                    if (site[i] == "" || loc ~ site[i]) {
                        if (covers(i, inst, name)) { hit = i; break }
                        if (!elsewhere) elsewhere = i
                    } else if (!wrong_site) wrong_site = i
                }
                if (hit) {
                    if (!(hit in is_hit)) { is_hit[hit] = 1; HIT[++nhits] = hit }
                } else if (wrong_site) {
                    if (!cross_hit) cross_hit = wrong_site
                } else if (elsewhere) {
                    if (!other_hit) other_hit = elsewhere
                } else UNMATCHED[++nunmatched] = PIECE[j]
            }
            novel_pieces = ""
            for (j = 1; j <= nunmatched; j++) {
                invariant = ""
                if ((at = index(UNMATCHED[j], prefix_inv))) {
                    invariant = substr(UNMATCHED[j], at + length(prefix_inv))
                    if ((cut = index(invariant, "\""))) invariant = substr(invariant, 1, cut - 1)
                }
                claimed = 0
                for (h = 1; h <= nhits; h++) {
                    ng = split(comp[HIT[h]], globs, " ")
                    for (g = 1; g <= ng; g++) if (invariant ~ glob_re(globs[g])) claimed = 1
                }
                if (!claimed) novel_pieces = novel_pieces substr(UNMATCHED[j], 1, 240) "\n"
            }
        }
        # The row whose collateral pair the signature `norm` at `loc` matches, among
        # the rows its instance `inst` matched; 0 when none or `inst` is not clean.
        function collateral_row(inst, norm, loc,    i, k) {
            if (inst == "" || (inst in unclean)) return 0
            for (i = 1; i <= nrows; i++)
                if ((inst SUBSEP i) in inst_hit)
                    for (k = 1; k <= npairs[i]; k++)
                        if (norm ~ pair_msg[i, k] && loc ~ pair_site[i, k]) return i
            return 0
        }
        # Whether the signature is one of the fork-mode wrappers of proptest, which
        # re-report the failure of the primary panic of their test and say nothing of their own.
        function fork_wrapper(norm, loc) {
            return (norm ~ "^Test failed normally in child process\\.$" && loc ~ "/proptest-[0-9.]+/src/test_runner/runner\\.rs:[0-9]+:[0-9]+$") || norm == "failed in other process"
        }
        # The row a timed-out instance is attributed to, or 0: a timeout re-reports
        # the panics of its test, so it belongs to a row only when every panic of its
        # instance is known and they all name that one row.
        function timeout_row(inst,    i) {
            if (inst == "" || (inst in unclean) || inst_rows[inst] != 1) return 0
            for (i = 1; i <= nrows; i++) if ((inst SUBSEP i) in inst_hit) return i
            return 0
        }
        # Splits a signature line into INST, NAME (the libtest test of a panic without INST), LOC and SIG.
        function read_sig(line,    d, tab) {
            d = index(line, "\035")
            INST = d ? substr(line, 1, d - 1) : ""
            NAME = ""
            if (substr(INST, 1, 1) == "\034") { NAME = substr(INST, 2); INST = "" }
            line = substr(line, d + 1)
            tab = index(line, "\t")
            LOC = tab ? substr(line, 1, tab - 1) : line
            SIG = tab ? substr(line, tab + 1) : ""
        }
        BEGIN { FS = "\037"; prefix_inv = "diverged from the oracle: [(\"" }
        FILENAME == bound_path { bound[$0] = 1; next }
        FILENAME == rows_path {
            if ($1 != "") {
                key[++nrows] = $1; pat[nrows] = $2; site[nrows] = $3; comp[nrows] = $4
                ntests[nrows] = $5 == "" ? 0 : split($5, scoped, ",")
                for (t = 1; t <= ntests[nrows]; t++) { test_of[nrows, scoped[t]] = 1; path_of[nrows, substr(scoped[t], index(scoped[t], " "))] = 1 }
                for (f = 6; f < NF; f += 2) { npairs[nrows]++; pair_msg[nrows, npairs[nrows]] = $f; pair_site[nrows, npairs[nrows]] = $(f + 1) }
            }
            next
        }
        FNR == 1 { sig_pass++ }
        # First pass: which rows each proven instance matched, and whether any
        # of its signatures (other than a fixed-rule collateral) is unknown.
        sig_pass == 1 {
            read_sig($0)
            if (INST == "" || LOC == "note" || LOC == "nextest") next
            panicked[INST] = 1
            sub(/^\t+/, "", SIG); sub(/\t+$/, "", SIG)
            if (index(SIG, "\037")) { unclean[INST] = 1; next }
            if (index(SIG, "Any { .. }") || LOC ~ /tracing-subscriber-.*sharded\.rs/) next
            if (fork_wrapper(normalize(SIG), LOC)) next
            match_rows(normalize(SIG), LOC, INST, NAME)
            if (cross_hit || other_hit || novel_pieces != "") { unknown_of[INST] = unknown_of[INST] LOC "\t" normalize(SIG) "\n" }
            for (h = 1; h <= nhits; h++) {
                if (!((INST, HIT[h]) in inst_hit)) inst_rows[INST]++
                inst_hit[INST, HIT[h]] = 1; inst_known[INST] = 1
            }
            next
        }
        # An instance is clean when each of its unknown signatures is a collateral
        # pair of a row the instance matched.
        sig_pass == 2 && !resolved {
            resolved = 1
            for (inst in unknown_of) {
                nu = split(unknown_of[inst], unknown, "\n")
                for (k = 1; k < nu; k++) {
                    tab = index(unknown[k], "\t")
                    if (!collateral_row(inst, substr(unknown[k], tab + 1), substr(unknown[k], 1, tab - 1))) { unclean[inst] = 1; break }
                }
            }
        }
        {
            read_sig($0)
            $0 = LOC "\t" SIG
            tab = index($0, "\t")
            loc = tab ? substr($0, 1, tab - 1) : $0
            sig = tab ? substr($0, tab + 1) : ""
            sub(/^\t+/, "", sig); sub(/\t+$/, "", sig)
            if (loc == "note") {
                cut = index(sig, "\037")
                print "[known-reds] NOTE: known_red " substr(sig, cut + 1) " case \"" substr(sig, 1, cut - 1) "\": declared known red, ran green"
                green_declared++
                next
            }
            timeout_of = 0
            if (LOC == "nextest" && INST != "" && index(SIG, "TIMEOUT: ") == 1) {
                if ((timeout_of = timeout_row(INST))) {
                    replay_case = ""
                    match_rows(normalize(sig), loc, INST, NAME)
                    if (nhits || cross_hit || other_hit) timeout_of = 0
                }
                if (!timeout_of) {
                    if (SIG in timeout_novel) next
                    timeout_novel[SIG] = 1
                }
            }
            # Carries its instance for the test scope of a row; one line per signature, as a novel TIMEOUT.
            if (LOC == "nextest" && INST != "" && index(SIG, "TIMEOUT: ") != 1) {
                if (SIG in status_seen) next
                status_seen[SIG] = 1
            }
            if (!timeout_of) line_no++
            replay_case = ""; declared_row = ""
            first = index(sig, "\037")
            if (first) {
                last = first
                while ((cut = index(substr(sig, last + 1), "\037"))) last += cut
                declared_row = substr(sig, last + 1)
                replay_case = last > first ? substr(sig, first + 1, last - first - 1) : substr(sig, first + 1)
                sig = substr(sig, 1, first - 1)
            }
            norm = normalize(sig)
            if (index(sig, "[keystone-sample] FLOOR BREACH:")) {
                class = "sample-floor"
            } else if (replay_case == "" && sig ~ /^hand-authored replay: [0-9]+ red case\(s\): /) {
                class = "replay-report"
            } else if (index(sig, "Any { .. }") || loc ~ /tracing-subscriber-.*sharded\.rs/) {
                class = "collateral"
                collateral++
            } else if (timeout_of) {
                class = "collateral:timeout:" key[timeout_of]
                collateral++
            } else if (replay_case == "" && (crow = collateral_row(INST, norm, loc))) {
                class = "collateral:" key[crow]
                collateral++
            } else if (replay_case == "" && fork_wrapper(norm, loc) && INST != "" && (INST in inst_known) && !(INST in unclean)) {
                class = "collateral:fork-wrapper"
                collateral++
            } else {
                match_rows(norm, loc, INST, NAME)
                if (cross_hit) {
                    print "[known-reds] FAIL: cross-family match: " key[cross_hit] " at " loc
                    print "             The row" q "s wording matched, but it asserts from"
                    print "             " site[cross_hit] " — so this signature belongs to another family."
                    print "             Triage it (bug-gap-triage). Add this site to the row ONLY if"
                    print "             the log shows the SAME root cause re-raised there (an outer"
                    print "             harness re-reporting the inner verdict); never to silence it."
                    class = "cross-family:" key[cross_hit]
                    cross++
                } else if (novel_pieces != "") {
                    class = "novel"
                    if (replay_case != "")
                        print "[known-reds] FAIL: case \"" replay_case "\" matches no row; it names " (declared_row != "" ? declared_row : "no row")
                    # Grouped by normalized message, not location: a panic site and
                    # the terminal re-report proptest prints are one novel signature.
                    printf "%s", novel_pieces >>novel_out
                    novel++
                    if (loc == "nextest" && index(sig, "TIMEOUT: ") == 1 && !(INST in panicked)) stopped_tests++
                } else if (other_hit) {
                    owner_of = INST != "" ? INST : NAME != "" ? "libtest test " NAME : "no test the log proves"
                    sub(/^[0-9]+\/(\[[0-9]+\/[0-9]+\] )?/, "", owner_of)
                    print "[known-reds] FAIL: known text in another test: " key[other_hit] " in " owner_of
                    print "             The row" q "s wording and site matched, but the row names other tests."
                    print "             A known text in a test the row does not name is new until a"
                    print "             person or main has judged it (bug-gap-triage)."
                    class = "known-text-other-test:" key[other_hit]
                    other++
                } else if (replay_case != "" && !(nhits == 1 && HIT[1] == row_index(declared_row))) {
                    class = "novel"
                    matched_rows = ""
                    for (h = 1; h <= nhits; h++) matched_rows = matched_rows (h > 1 ? "+" : "") key[HIT[h]]
                    print "[known-reds] FAIL: case \"" replay_case "\" matches " matched_rows "; it names " (declared_row != "" ? declared_row : "no row")
                    printf "case \"%s\": %s\n", replay_case, substr(norm, 1, 240) >>novel_out
                    novel++
                } else {
                    class = "known-red:"
                    for (h = 1; h <= nhits; h++) {
                        class = class (h > 1 ? "+" : "") key[HIT[h]]
                        print HIT[h] "\t" ENVIRON["LOG_BASE"] " @ " loc ": " substr(norm, 1, 240) >>hits_out
                    }
                    matched++
                }
            }
            entry = "[" class "] " ENVIRON["LOG_BASE"] " @ " loc (replay_case != "" ? " case \"" replay_case "\"" : "") ": " substr(norm, 1, 240)
            if (line_no == 1 && !timeout_of) print "PRIMARY: " entry
            else tail[++ntail] = entry
        }
        END {
            if (stopped) exit 3
            if (ntail) {
                print "  -- shrink tail (" ntail " re-panics after the primary; may be a"
                print "     different bug than the one that actually failed the run) --"
                for (t = 1; t <= ntail; t++) print "  " tail[t]
            }
            print novel + 0, matched + 0, cross + 0, collateral + 0, green_declared + 0, stopped_tests + 0, other + 0 >counts_out
        }' q="'" novel_out="$work/novel" hits_out="$work/hits" counts_out="$work/counts" rows_path="$rows" bound_path="$bound" "$bound" "$rows" "$sigs" "$sigs"
    read -r log_novel log_matched log_cross log_collateral log_green_declared log_stopped log_other <"$work/counts"
    other=$((other + log_other))
    novel=$((novel + log_novel))
    stopped=$((stopped + log_stopped))
    matched=$((matched + log_matched))
    cross=$((cross + log_cross))
    collateral=$((collateral + log_collateral))
    green_declared=$((green_declared + log_green_declared))

    check_sample "$nlog"
done
echo ""

awk 'BEGIN { FS = "\037" }
    FNR == NR { if ($1 != "") key[++nrows] = $1; next }
    {
        tab = index($0, "\t"); i = substr($0, 1, tab - 1)
        if (!count[i]++) example[i] = substr($0, tab + 1)
    }
    END {
        for (i = 1; i <= nrows; i++)
            if (count[i]) { print "WARN known-red [" key[i] "] x" count[i]; print "     " example[i] }
    }' "$rows" "$work/hits"
while IFS=$'\t' read -r -u 3 key test at; do
    echo ""
    echo "[known-reds] STALE: $key: its test $test passed at $at."
    echo "             The row is a deterministic known red, so this pass says it no longer fires."
    echo "             Move the row to fixed-pending-soak once Martin agrees, or fix the"
    echo "             \`Test | Registry key\` table in docs/Testing/KeystoneKnownReds.md."
done 3<"$work/stale"
if [ -s "$work/novel" ]; then
    echo ""
    echo "NOVEL signatures (distinct, with occurrence counts):"
    sort "$work/novel" | uniq -c | sort -rn | sed 's/^/  /'
fi

echo ""
if [ "$in_passing" -ne 0 ]; then
    dropped=$(sort -u "$work/dropped" | awk 'NR > 1 { printf ", " } { printf "%s", $0 }')
    echo "[known-reds] NOTE: $in_passing panic(s) inside passing tests (ignored): $dropped"
fi
if [ "$injected" -ne 0 ]; then
    echo "[known-reds] $injected injected boot-fault panic(s) excluded — see INJECTED above."
fi
no_verdict=$((indeterminate + unreadable))
if [ "$no_verdict" -ne 0 ]; then
    echo "[known-reds] $indeterminate log(s) stated no outcome, $unreadable unreadable — see above."
fi
if [ "$cross" -ne 0 ]; then
    echo "[known-reds] FAIL: $cross cross-family match(es) — see above."
    echo "             A row's wording fired from a site the row does not list."
    echo "             That is a new failure wearing a known red's words until a"
    echo "             log proves the same root cause is re-raised there."
    exit 1
fi
if [ "$other" -ne 0 ]; then
    echo "[known-reds] FAIL: $other known-red text(s) in a test the row does not name — see above."
    [ "$novel" -ne 0 ] || exit 1
fi
if [ "$novel" -ne 0 ]; then
    echo "[known-reds] FAIL: $novel novel panic(s), $matched known-red panic(s), $collateral collateral (ignored)."
    echo "             A novel signature is a regression to triage (bug-gap-triage),"
    echo "             not a row to add to $registry."
    exit 1
fi
if [ "$sample_bad" -ne 0 ]; then
    echo "[known-reds] FAIL: $sample_bad keystone run(s) whose sample is below the floor or"
    echo "             undisclosed — see SAMPLE above. $matched known-red panic(s) matched, but a"
    echo "             run that drew too few cases is not a pass-with-note: the invariants it"
    echo "             never reached are untested, not green."
    exit 1
fi
if [ "$no_verdict" -ne 0 ]; then
    echo "[known-reds] NO VERDICT: nothing can be said about $no_verdict of the $# log(s)."
    echo "             Re-run the keystone and keep the whole log."
    exit 3
fi
if [ "$matched" -eq 0 ] && [ "$collateral" -eq 0 ] && [ "$green_declared" -eq 0 ]; then
    echo "[known-reds] PASS: $green green run(s), nothing to classify."
    exit 0
fi
echo "[known-reds] PASS-WITH-NOTE: $matched known-red panic(s), 0 novel, $collateral collateral (ignored)."
if [ "$green_declared" -ne 0 ]; then
    echo "             Plus $green_declared declared known-red case(s) that ran green — see NOTE above."
fi
if [ "$green" -ne 0 ]; then
    echo "             Plus $green green run(s) with nothing to classify."
fi
echo "             Registry: docs/Testing/KeystoneKnownReds.md"
