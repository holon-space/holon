# Holon project task runner

set dotenv-load

# GPUI/blinc builds link libfontconfig on Linux; RUST_FONTCONFIG_DLOPEN=on makes the
# fontconfig -sys build script dlopen it at runtime instead of static-linking (needed
# for fresh clones/CI/jj workspaces). Previously lived in an untracked .env; tracked
# here so every checkout inherits it. `export` puts it in recipes' environment.
export RUST_FONTCONFIG_DLOPEN := "on"

# --- Canonical compile shape (D85.c) ----------------------------------------
# Every host-profile gate MUST resolve the same package set and the same feature
# set. Cargo's build-dir name is a metadata hash over the resolved features, so a
# recipe that spells its selection differently mints a fresh
# `target/debug/build/<crate>/<hash>/` for every target it touches and abandons
# the old one forever — one off-shape `cargo check` was measured adding 711 unit
# directories, and holon-app reached 878 of them for 34 test targets.
#
# CANON normalises both halves of that hash: the package set (`--workspace`) and
# the feature set (CANON_FEATURES). Narrow what RUNS with `--test <name>` or
# nextest's `-E`, never with `-p`: `-p` narrows the feature resolve too, which is
# the churn. `build` and `test` stay off CANON — a developer build is not a gate
# and must not link the pbt instrumentation.
#
# `just target-gc` reclaims whatever churn predates this.
CANON_FEATURES := "holon-integration-tests/pbt,holon-integration-tests/web-arm,holon-gpui/pbt"
CANON := "--workspace --features " + CANON_FEATURES
# The one clippy lint set. Every clippy call lints with it: another set reruns
# every workspace member's clippy unit (scripts/check-compile-shape.py).
# clippy.toml lists the tracing span guards; one held across `.await` leaves
# its span current on the worker thread and panics an unrelated task. That
# lint is allow-by-default, so it needs its own `-D` next to `-D warnings`.
CLIPPY_LINTS := "-D warnings -D clippy::await_holding_invalid_type"
# uv with a fixed Python and with packages as of one day, so that this line names every version that a test gets.
UV_RUN := "uv run --no-project --python 3.14.9 --exclude-newer 2026-12-27T00:00:00Z"

# The other half of the shape is the build-script env: a variable a build
# script reruns on (RUST_FONTCONFIG_DLOPEN, HOLON_BUILD_SHA) must hold one value
# across a gate, or the crates above it rebuild in place. scripts/cargo-shape-env.sh
# is its one source. scripts/check-compile-shape.py judges recorded cargo calls
# against both halves; its EXCEPTIONS list holds the off-shape calls and why.

# Gate/check recipes write their logs to `target/gate-logs/<name>.log`, never to
# a fixed /tmp path: `target/` is per jj workspace, so parallel lanes no longer
# overwrite one another's verdict in a shared file (a lane was once observed
# reading another workspace's build result as its own). Basenames are unchanged,
# so `holon-build.log`, `pbt-general.log` etc. stay recognizable.

# List available recipes
default:
    @just --list

# --- Setup ------------------------------------------------------------------

# Install cargo plugins used by this workspace (idempotent, uses cargo-binstall).
setup:
    #!/usr/bin/env bash
    set -euo pipefail
    if ! command -v cargo-binstall >/dev/null 2>&1; then
        echo "Installing cargo-binstall..."
        cargo install cargo-binstall
    fi
    cargo binstall --no-confirm \
        cargo-llvm-cov \
        cargo-crap \
        cargo-deny \
        cargo-machete \
        cargo-mutants \
        cargo-ndk \
        cargo-nextest \
        cargo-watch \
        samply
    # polydup: cross-language duplicate detector. Pinned to nightscape's
    # incremental-rolling-hash fork (no crates.io / binstall release yet).
    cargo install --git https://github.com/nightscape/polydup-fork \
        --branch perf/incremental-rolling-hash polydup
    # archidoc: architecture-IR compiler — scans the tree into JSON, renders
    # C4 diagrams, and validates implementation against intended design.
    # Pinned to nightscape's fork `dev` branch, which bundles three upstream PRs
    # (GitSmart86/archidoc #4 crate-root lib.rs attachment, #5 paragraph
    # descriptions, #6 .gitignore/hidden-dir aware walking). No crates.io release.
    cargo install --git https://github.com/nightscape/archidoc \
        --branch dev archidoc-cli
    rustup component add llvm-tools-preview
    echo ""
    echo "Setup complete. Try: just analyze"

# --- Architecture (archidoc) ------------------------------------------------

archidoc_baseline := "docs/Architecture/baseline"

# Compile crate + frontend architecture IR into _context/ (gitignored).
# `archidoc ir compile` MERGES into an existing current.json rather than
# replacing it, so a stale one from an earlier tree kills the run outright
# ("conflicting C4 levels: existing 'unknown' vs new 'component'"). The output
# is a pure function of the tree, so discard it first and always compile fresh.
arch-compile:
    #!/usr/bin/env bash
    set -euo pipefail
    rm -f _context/crates/current.json _context/frontends/current.json
    archidoc ir compile "{{justfile_directory()}}/crates"    --output-dir _context/crates
    archidoc ir compile "{{justfile_directory()}}/frontends" --output-dir _context/frontends

# Regenerate the committed @c4 design baselines. Run after an *intentional*
# structural change (crate added/removed/relevelled), then commit the result.
arch-baseline:
    #!/usr/bin/env bash
    set -euo pipefail
    # `--design` MERGES into an existing architecture.json, so a crate deleted
    # from the tree would linger in the baseline forever. Discard first: the
    # baseline is a pure function of the tree's @c4 annotations.
    rm -f {{archidoc_baseline}}/crates/architecture.json {{archidoc_baseline}}/frontends/architecture.json
    archidoc ir compile "{{justfile_directory()}}/crates"    --design --output-dir {{archidoc_baseline}}/crates
    archidoc ir compile "{{justfile_directory()}}/frontends" --design --output-dir {{archidoc_baseline}}/frontends
    # archidoc canonicalizes the scanned PATH into `scan_root`, so a committed
    # baseline would otherwise record the absolute path of whichever workspace
    # regenerated it and churn on every run. Nothing reads the field; rewrite it
    # repo-relative so the file is a pure function of the tree.
    /usr/bin/python3 scripts/rewrite-scan-root.py \
        {{archidoc_baseline}}/crates/architecture.json    crates \
        {{archidoc_baseline}}/frontends/architecture.json frontends

# Fail if the crate/frontend @c4 structure drifts from the committed baseline.
arch-validate: arch-compile
    archidoc ir validate --strict {{archidoc_baseline}}/crates/architecture.json    _context/crates/current.json
    archidoc ir validate --strict {{archidoc_baseline}}/frontends/architecture.json _context/frontends/current.json

# Fail if a crate's `@c4 uses` arrows drift from its real Cargo dependencies —
# a real dependency with no arrow (missing), or an arrow with no dependency
# (stale). Reads the workspace dep graph from `cargo metadata`. Frontends are
# intentionally arrow-free (and their dir names don't match their package
# names), so only the crate graph is gated.
arch-check-deps: arch-compile
    archidoc ir check-deps _context/crates/current.json --manifest-dir "{{justfile_directory()}}" --strict

# Regenerate the crate map + C4 diagrams from the @c4 annotations (the source of
# truth lives in each crate's src/lib.rs). Commit the regenerated files.
arch-docs: arch-compile
    python3 scripts/gen-crate-map.py _context/crates/current.json _context/frontends/current.json docs/Architecture/CrateMap.md
    archidoc ir render plantuml _context/crates/current.json    --output-dir docs/Architecture/c4/crates
    archidoc ir render plantuml _context/frontends/current.json --output-dir docs/Architecture/c4/frontends

# --- Property-Based Tests ---------------------------------------------------

# Run a PBT by name: general, petri, orgmode, loro
pbt name='general' cases='64' *FLAGS:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    # inv-sql-budget, inherited by `keystone-smoke` and `keystone-full` (both
    # delegate here) — this is the one place to disarm the keystone's read
    # budget. Armed by default: budgets are checked against the DEDUPLICATED
    # read count, so the still-open redundancy roster (task #15) no longer
    # inflates them and is gated separately by MAX_READ_REPEAT_PER_BINDING.
    export HOLON_PERF_BUDGET=${HOLON_PERF_BUDGET-1}
    case "{{name}}" in
        general)
            PROPTEST_CASES={{cases}} cargo test \
                {{CANON}} --test integration general_e2e_composed_pbt:: \
                -- --nocapture {{FLAGS}} 2>&1 | tee target/gate-logs/pbt-general.log
            ;;
        petri)
            PROPTEST_CASES={{cases}} cargo test \
                {{CANON}} --test main petri_e2e_pbt:: \
                -- --nocapture {{FLAGS}} 2>&1 | tee target/gate-logs/pbt-petri.log
            ;;
        orgmode)
            # BOTH org round-trip modules. `org_block_round_trip_pbt` drives the
            # `FileFormatAdapter` seam write-back renders through, so it is the
            # only gate that sees body+source-child data loss; it was in no `just`
            # recipe until 2026-08-04, which is why a renderer regression reached
            # a green report. The filter is a substring: the skips keep the other
            # `*_round_trip_pbt` modules out.
            PROPTEST_CASES={{cases}} cargo test \
                {{CANON}} --test main round_trip_pbt:: \
                -- --skip org_block_round_trip_pbt:: --skip turso_block_ \
                --nocapture {{FLAGS}} 2>&1 | tee target/gate-logs/pbt-orgmode.log
            PROPTEST_CASES={{cases}} cargo test \
                {{CANON}} --test main org_block_round_trip_pbt:: \
                -- --nocapture {{FLAGS}} 2>&1 | tee -a target/gate-logs/pbt-orgmode.log
            ;;
        loro)
            PROPTEST_CASES={{cases}} cargo test \
                {{CANON}} --test main api_pbt::loro_backend_pbt:: \
                -- --nocapture {{FLAGS}} 2>&1 | tee target/gate-logs/pbt-loro.log
            ;;
        *)
            echo "Unknown PBT: {{name}}. Available: general, petri, orgmode, loro"
            exit 1
            ;;
    esac

# In-lane agent gate: single-sequence keystone smoke. Agents run THIS, never the
# full sweep (it exceeds the 600s foreground cap under parallel-lane load); the
# full sweep is the orchestrator's weave-time gate (keystone-full).
#
# One drawn case may carry no decision, so the smoke also replays one
# hand-authored case in which the shape gate refuses one edit and admits one.
#
# A draw that ends on a registered known red is spent and drawn again, up to 4
# extra draws; only known reds up to that cap is a FLOOR BREACH (red).
#
# It is also the gate's latency rung: it runs inside `just timing-gate`, under
# the quiet hold, in the mode that recipe sets. It is the only place the 200ms
# SLO is checked over generated transitions.
keystone-smoke:
    #!/usr/bin/env bash
    set -euo pipefail
    just pbt general 1
    just keystone-smoke-shape

SHAPE_CASE := "shape-gate-refuses-then-admits-in-one-case"

# The shape half of `keystone-smoke`: its one hand-authored case must reach both shape invariants.
keystone-smoke-shape:
    #!/usr/bin/env bash
    set -euo pipefail
    L=target/gate-logs/keystone-smoke-shape.log
    HOLON_PERF_BUDGET=${HOLON_PERF_BUDGET-1} HOLON_HAND_AUTHORED_CASE={{SHAPE_CASE}} \
        cargo test {{CANON}} --test integration hand_authored_regressions::hand_authored_keystone_regressions \
        -- --nocapture 2>&1 | tee "$L"
    grep -qE '^\[shape reach\] tagged-subtree edits admitted=[1-9][0-9]* refused=[1-9][0-9]* simulator comparisons=[1-9]' "$L" || {
        echo "FAIL: the shape case did not reach both shape invariants (see $L)."
        exit 1
    }

# Land-gate battery member: one fixed replay through the transition alphabet
# (crates/holon-integration-tests/tests/keystone_tour.rs).
keystone-tour *FLAGS:
    HOLON_PBT_TIMING=measure HOLON_PERF_BUDGET=${HOLON_PERF_BUDGET-1} cargo test {{CANON}} \
        --test integration keystone_tour:: -- --include-ignored --nocapture {{FLAGS}}

# Land-gate battery member: the Loro consolidator suite (projection atomicity,
# kind fidelity, unseeded-vault split, consolidator-epoch restart). It was in no
# gate recipe until 2026-09-01, so two of its tests sat red on `main` — a stale
# edge-column mirror and an invariant-10 epoch flip — with nothing to catch
# them. Seconds of runtime; run it wherever `keystone-smoke` runs.
loro-suite:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    L=target/gate-logs/loro-suite.log
    if cargo nextest run {{CANON}} \
        --test integration -E 'test(/^loro_suite::/)' --no-fail-fast --no-tests=fail 2>&1 | tee "$L"; then exit 0; fi
    bash scripts/keystone-known-reds.sh "$L"

# LogSeq-DB write gate: the two round-trip legs that judge Holon's bytes with
# LOGSEQ'S OWN validator and graph diff. They are `#[ignore]`d so a plain
# `cargo test` can never report them as passing when the oracle is absent, and
# this recipe is the only thing that runs them — a W-lane touching
# holon-logseq-db is not green without it.
#
# HOLON_LOGSEQ_ORACLE must name a LogSeq checkout at the schema version the
# graphs under test carry, with deps/db installed and LogSeq's two deleted
# scripts restored. docs/Testing/LogseqDbOracle.md has the setup; the tests
# assert those preconditions and fail loudly rather than skipping.
lsqdb-oracle:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    : "${HOLON_LOGSEQ_ORACLE:?set it to a prepared LogSeq checkout — see docs/Testing/LogseqDbOracle.md}"
    cargo test -p holon-logseq-db --all-targets -- --include-ignored --nocapture 2>&1 \
        | tee target/gate-logs/holon-lsqdb-oracle.log

# Certify the org format against its capability profile (real round trip)
capability-cert:
    scripts/capability-cert.sh

# Falsify every clause of the org profile — a clause that cannot go red is decoration
capability-sweep:
    scripts/capability-flip-sweep.sh

# Pattern-drift guard for the known-reds registry: replays the archived
# 2026-07-31 full-depth corpus through the classifier and asserts its verdict is
# unchanged. Cheap (no build) — run it after touching any assertion message that
# docs/Testing/KeystoneKnownReds.md quotes in a `Match pattern`, and after any
# edit to the classifier itself (the second half pins how it reads a log's
# pass/fail outcome, green corpus logs included).
known-reds-fixture *FLAGS:
    scripts/keystone-known-reds-fixture.sh {{FLAGS}}

# A lane's nextest run (the printed `nextest:` args): runs to its end, judges its
# reds with scripts/keystone-known-reds.sh, and writes the red list.
[positional-arguments]
lane-nextest *ARGS:
    scripts/lane-nextest.py run "$@"

# Reruns only the tests on that red list, with the same args.
[positional-arguments]
lane-nextest-reds *ARGS:
    scripts/lane-nextest.py rerun "$@"

# Replay hand-authored keystone regressions (concrete transition sequences from
# docs/Testing/HandAuthoredRegressions.md) through the keystone harness. Same
# --features pbt gate as the keystone; fail-loud on any red or parse error.
hand-authored *FLAGS:
    #!/usr/bin/env bash
    # pipefail is REQUIRED: without it the recipe's exit status is `tee`'s, so a
    # failing suite exited 0 and every weave/land gate using this recipe was a
    # silent false green (observed 2026-07-25).
    set -euo pipefail
    mkdir -p target/gate-logs
    # See `pbt` for why the budget is armed by default.
    export HOLON_PERF_BUDGET=${HOLON_PERF_BUDGET-1}
    # This replay asserts no duration of ITS own; it only carried the composed
    # harness's latency oracles. `measure` keeps the measurement and drops the
    # verdict, so it runs at lane load. The latency rung lives in `just timing-gate`.
    export HOLON_PBT_TIMING=${HOLON_PBT_TIMING-measure}
    L=target/gate-logs/pbt-hand-authored.log
    echo "HOLON_PBT_TIMING=$HOLON_PBT_TIMING" | tee "$L"
    # D175.a: known-red until the never-seeded seed pass lands
    # (docs/Testing/bugfunnel/entries/2026-09-22-unseeded-vault-blocks-are-sql-only-so-a-loro-fed-read-model-cannot-show-them.md).
    # Re-strict by deleting this default the day that pass lands; the
    # invariant itself excludes NOTHING, so the case reds again on its own.
    # A case registered as a known red names its row in `known_red` instead of
    # being skipped (docs/Testing/HandAuthoredRegressions.md). The other cases
    # skipped here red with a panic their row does not match, until admission
    # Inc 2 (the external-rewrite row is unowned):
    #   external-rewrite-keeps-a-promoted-pages-body: external-rewrite-drops-page-body
    #   a-failed-create-cancels-its-keystrokes-with-one-disclosure: failed-slot-create-sqlonly-keystrokes-run-anyway
    #   a-failed-create-cancels-its-keystrokes-with-one-disclosure-loro-dispatch: failed-slot-create-loro-dispatch-keystrokes-run-anyway
    #   split-then-two-backspaces-caret-follows-second-join: join-then-stale-second-join
    export HOLON_HAND_AUTHORED_SKIP=${HOLON_HAND_AUTHORED_SKIP-reboot-orphans-the-previous-boots-watchers,external-rewrite-keeps-a-promoted-pages-body,a-failed-create-cancels-its-keystrokes-with-one-disclosure,a-failed-create-cancels-its-keystrokes-with-one-disclosure-loro-dispatch,split-then-two-backspaces-caret-follows-second-join}
    # A caller that picks the cases, the sidecar or the test flags gets one process.
    if [ -n "${HOLON_HAND_AUTHORED_CASE-}${HOLON_HAND_AUTHORED_SIDECAR-}" ] || [ -n "{{FLAGS}}" ]; then
        cargo test \
            {{CANON}} --test integration hand_authored_regressions:: \
            -- --nocapture {{FLAGS}} 2>&1 | tee -a "$L"
    else
        cargo test {{CANON}} --test integration --no-run 2>&1 | tee -a "$L"
        # Four processes; the replay deals the cases to them by boot template, so
        # each wiring boots cold in one shard. Shard 0 also runs the module's
        # other tests; the rest run only the replay.
        pids=()
        for k in 0 1 2 3; do
            filter=(hand_authored_regressions::); [ "$k" = 0 ] || filter=(--exact hand_authored_regressions::hand_authored_keystone_regressions)
            HOLON_HAND_AUTHORED_SHARD=$k/4 cargo test \
                {{CANON}} --test integration \
                -- --nocapture "${filter[@]}" > "target/gate-logs/pbt-hand-authored-shard-$k.log" 2>&1 &
            pids+=($!)
        done
        reds=()
        for k in "${!pids[@]}"; do
            S=target/gate-logs/pbt-hand-authored-shard-$k.log
            rc=0; wait "${pids[$k]}" || rc=$?
            echo "== hand-authored shard $k (exit $rc): $S ==" | tee -a "$L"
            tee -a "$L" < "$S"
            [ "$rc" = 0 ] && continue
            red=$(sed -n 's/.*\] RED case "\([^"]*\)".*/\1/p' "$S" | paste -sd, -)
            reds+=("shard $k exit $rc, red cases: ${red:-none, see the log}, log: $S")
        done
        if [ "${#reds[@]}" -gt 0 ]; then
            printf 'HAND-AUTHORED RED: %s\n' "${reds[@]}" | tee -a "$L"
            exit 1
        fi
    fi
    if [ "$HOLON_PBT_TIMING" = measure ]; then ./scripts/assert-measure-mode.sh "$L"; fi

# The projector-lag lock: committed reproducers for Loro→SQL read-your-own-write
# races — `convert_block_to_page` (bugfunnel
# 2026-09-19-convert-block-to-page-move-races-loro-sql-projection), the net
# gate locating the page that compound just minted, `instantiate_template`
# reading its definition, and a keystroke reading the task keyword the previous
# keystroke cleared. Each runs in its own test PROCESS
# because the lag is a process-global env var the projector reads on every pass
# — see the module docs in tests/projector_lag_lock.rs.
#
# Each module holds exactly ONE test, so the count is the gate: anything other
# than `1 passed` is a FAILURE — a filtered or partial run reports `0 passed`
# with exit 0 and would otherwise prove nothing.
projector-lag-lock:
    #!/usr/bin/env bash
    # pipefail is REQUIRED for the same reason as `hand-authored`: without it the
    # recipe's status is `tee`'s and a failing test exits 0.
    set -euo pipefail
    mkdir -p target/gate-logs
    for MOD in projector_lag_lock template_instantiation_under_lag move_guard_under_lag task_keyword_under_lag focus_on_new_block_under_lag structural_burst_under_lag remote_list_under_lag turn_into_page_under_lag undo_under_lag; do
        LOG=target/gate-logs/projector-lag-lock-$MOD.log
        cargo test {{CANON}} --test integration "$MOD::" -- --nocapture 2>&1 | tee "$LOG"
        grep -qE '^test result: ok\. 1 passed' "$LOG" || {
            echo "FAIL: $MOD did not report 'test result: ok. 1 passed'."
            echo "A zero-test or filtered run is a FAILURE, not a pass — the lock proves nothing."
            grep -E '^test result:' "$LOG" || echo "(no 'test result:' line at all)"
            exit 1
        }
    done

# Weave-time full keystone sweep (orchestrator-run, typically in background)
keystone-full cases='16':
    just pbt general {{cases}}

# Nightly full-depth keystone tier — LOCAL, not CI.
#
# The per-weave gate stays `keystone-smoke` (ONE case). This tier runs the
# keystone at full depth N times serialized and judges the result against
# docs/Testing/KeystoneKnownReds.md: a failure whose signature matches a
# registered known red is a WARN (exit 0); ANY other signature exits non-zero.
#
# LOCAL nightly (Martin's machine / an orchestrator session), deliberately NOT a
# GitHub Actions job: `.github/workflows/ci.yml`'s `cargo test --workspace` has
# never reached the holon-integration-tests binaries — it spends ~14min
# compiling and then dies in the `holon` crate's own suite (200/200 recent runs
# red), and a full-depth keystone is hours of runtime on top. A scheduled job
# would be a gate that never actually ran the keystone. Re-evaluate once CI is
# green and the runner budget is known.
#
# Keystone runs must be serialized against every other keystone lane:
#   parallel --semaphore --id holon-keystone -j1 \
#       --fg -- just keystone-nightly
keystone-nightly runs='2' cases='64':
    #!/usr/bin/env bash
    # pipefail is REQUIRED: `just pbt` pipes through tee, so without it this
    # recipe's status would be tee's and every red run would read as green.
    set -euo pipefail
    mkdir -p target/gate-logs
    stamp=$(date +%Y%m%d-%H%M%S)
    failed_logs=()
    for i in $(seq 1 {{runs}}); do
        log="target/gate-logs/keystone-nightly-${stamp}-run${i}.log"
        echo "== keystone-nightly run ${i}/{{runs}} (cases={{cases}}) -> $log =="
        rc=0
        just pbt general {{cases}} 2>&1 | tee "$log" || rc=$?
        if [ "$rc" -eq 0 ]; then
            echo "== run ${i}: GREEN =="
        else
            echo "== run ${i}: RED (exit $rc) — classifying =="
            failed_logs+=("$log")
        fi
    done
    echo ""
    if [ "${#failed_logs[@]}" -eq 0 ]; then
        echo "keystone-nightly: {{runs}}/{{runs}} runs GREEN at cases={{cases}}."
        exit 0
    fi
    scripts/keystone-known-reds.sh "${failed_logs[@]}"

# Vault-scale keystone lane: the ONE composed keystone over a ~25k-block
# synthetic vault — Martin's real vault is 24,369 blocks, and the keystone's
# scale knob defaults to 0, so no default run has ever been within three orders
# of magnitude of the regime where the turso IVM commit cost goes
# full-recompute (BugFunnel 2026-07-28). This lane exists so
# `inv-settle-budget` actually ENTERS that regime.
#
# EXPECTED RED at 25k until the turso-side fix lands: `inv-settle-budget` fires
# with the measured per-transition duration (seconds, not milliseconds). That
# red IS the deliverable — do not soften it.
#
# HOLON_SOAK_SETTLE_MS does double duty: it raises the convergence WAIT CAP (so
# a slow projection finishes and is MEASURED, instead of the settle giving up
# mid-projection) AND it scales the headless boot's LoroSyncControllerHandle
# poll budget (builder.rs). At 25k the ingest needs far more than the 120s a
# smaller value allows — boot fails loud with "LoroSyncControllerHandle never
# resolved" if this is too small. It deliberately does NOT move the
# invariant's hard-fail threshold.
keystone-scale size='25000' cases='1' settle_ms='900000' per_doc='200' *FLAGS:
    #!/usr/bin/env bash
    # pipefail is REQUIRED: without it the recipe's exit status is `tee`'s, so a
    # failing suite exits 0 and every gate using this recipe is a silent false
    # green (observed 2026-07-25).
    set -euo pipefail
    mkdir -p target/gate-logs
    stamp="$(date +%Y%m%d-%H%M%S)"
    log="target/gate-logs/pbt-keystone-scale-${stamp}.log"
    echo "keystone-scale: HOLON_SOAK_SEED_BLOCKS={{size}} cases={{cases}} settle={{settle_ms}}ms"
    echo "log: $log"
    HOLON_SOAK_SEED_BLOCKS={{size}} HOLON_SOAK_SETTLE_MS={{settle_ms}} \
        HOLON_SOAK_BLOCKS_PER_DOC={{per_doc}} HOLON_PBT_FORCE_FULL=1 \
        RUST_LOG="holon_latency=debug" \
        PROPTEST_CASES={{cases}} cargo test \
        {{CANON}} --test integration general_e2e_composed_pbt:: \
        -- --nocapture {{FLAGS}} 2>&1 | tee "$log"

# The ONE keystone driven over the LIVE MCP surface (LiveMcpE2E composition,
# windowless — same E2ETransition alphabet + invariant catalog as headless).
# Needs a running app serving MCP with reset enabled, e.g.:
#   HOLON_MCP_ALLOW_RESET=1 just live-verify 8710
# HOLON_MCP_ALLOW_RESET is REQUIRED at app launch: besides un-gating the
# reset_vault tool it routes the desktop window through the rebindable
# TEST-MODE launch that installs the reset builder (main.rs); without it the
# per-case reset fails with "no window/pump wired".
# Focus the alphabet with the standard weights knob, e.g. an MCP-data-tool-only
# walk: just keystone-mcp 8710 32 '*:0,DenseProjectionEdit:100'
keystone-mcp port='8710' cases='8' weights='':
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    if ! curl -sf "http://127.0.0.1:{{port}}/health" > /dev/null; then
        echo "no app serving http://127.0.0.1:{{port}} — start one first, e.g.:"
        echo "  HOLON_MCP_ALLOW_RESET=1 just live-verify {{port}}"
        exit 1
    fi
    HOLON_PBT_LIVE_MCP=1 MCP_SERVER_PORT={{port}} PROPTEST_CASES={{cases}} \
        HOLON_PBT_WEIGHTS="{{weights}}" cargo test \
        {{CANON}} --test integration \
        general_e2e_composed_pbt::general_e2e_composed_pbt_live_mcp \
        -- --nocapture 2>&1 | tee target/gate-logs/pbt-keystone-mcp.log

# Launch the app for live MCP-driven verification: throwaway config+vault, own
# MCP port (registry: 8710/8720/8730/... — pick one per verifier). Leaves the
# app running in the background; caller drives it over http://127.0.0.1:PORT/mcp
# and kills the printed pid when done. Built with `--features pbt` — that
# feature is what wires the self-check suite behind the `run_self_checks` tool.
live-verify port='8710' dir='/tmp/holon-live-verify':
    #!/usr/bin/env bash
    set -euo pipefail
    rm -rf "{{dir}}"
    mkdir -p "{{dir}}/config" "{{dir}}/vault"
    HOLON_CONFIG_DIR="{{dir}}/config" HOLON_VAULT_ROOT="{{dir}}/vault" \
        MCP_SERVER_PORT={{port}} cargo run -p holon-gpui --features pbt \
        > "{{dir}}/app.log" 2>&1 &
    app_pid=$!
    echo "launched holon-gpui pid=${app_pid}, waiting for /health ..."
    for _ in $(seq 1 150); do
        if curl -sf "http://127.0.0.1:{{port}}/health" > /dev/null; then
            echo "READY pid=${app_pid} port={{port}} state-dir={{dir}}"
            exit 0
        fi
        sleep 2
    done
    echo "app failed to become healthy; log tail:"; tail -20 "{{dir}}/app.log"
    kill "${app_pid}" 2> /dev/null || true
    exit 1

# Run all PBTs sequentially
pbt-all cases='32':
    just pbt general {{cases}}
    just pbt petri {{cases}}
    just pbt orgmode {{cases}}
    just pbt loro {{cases}}

# Extended-generator sweep — the ONE keystone under wide-codepoint / empty / whitespace /
# org-special content arms (HOLON_PBT_EXTENDED_GEN gates them in the SHARED generators,
# so the composed keystone exercises them). Replaces the retired standalone extended_gen_pbt
# (§8.10: coverage lives in the ONE keystone, not a wiring-axis twin).
pbt-extended-gen cases='64' *FLAGS:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    PROPTEST_CASES={{cases}} HOLON_PBT_EXTENDED_GEN=1 cargo test \
        {{CANON}} --test integration general_e2e_composed_pbt:: \
        -- --nocapture {{FLAGS}} 2>&1 | tee target/gate-logs/pbt-extended-gen.log

# Layout-override sweep — the ONE keystone with the index.org override arms (prql/gql/sql
# layouts + profile file); HOLON_PBT_LAYOUT_OVERRIDE gates them in write_org_file.rs.
# Replaces the retired standalone layout_override_pbt. KNOWN RED (pre-existing): the link-mark
# [[label]] extraction divergence on UI-origin ApplyMutation Update on block:root-layout
# (capture /tmp/layout_full_8case_finding.captured.json) still reproduces here — triage via
# the keystone, then remove this note.
pbt-layout-override cases='64' *FLAGS:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    PROPTEST_CASES={{cases}} HOLON_PBT_LAYOUT_OVERRIDE=1 cargo test \
        {{CANON}} --test integration general_e2e_composed_pbt:: \
        -- --nocapture {{FLAGS}} 2>&1 | tee target/gate-logs/pbt-layout-override.log

# Measure end-to-end UI action latency (indent / outdent / cycle-state / split / ...).
# Drives the REAL pipeline (dispatch -> Loro commit -> LoroProjection resample ->
# Turso/matview CDC -> reactive rows) through the headless composed keystone with the
# `holon_latency` tracing target enabled, then prints a per-action count/p50/p95/max
# table plus per-stage cost. Measures everything EXCEPT final GPU paint, and
# records OTel spans at their default `info` so a slow run can be explained.
measure-latency cases='16' *FLAGS:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    RUST_LOG="holon_latency=debug" PROPTEST_CASES={{cases}} \
        cargo test {{CANON}} \
        --test integration general_e2e_composed_pbt:: -- --nocapture {{FLAGS}} \
        > target/gate-logs/holon-latency.log 2>&1 || true
    echo "raw log: target/gate-logs/holon-latency.log ($(grep -c holon_latency target/gate-logs/holon-latency.log || true) events)"
    python3 scripts/measure_latency.py target/gate-logs/holon-latency.log --max-contention-ms 30

# The clock-reading half of the org deep-authored-text tests: the linearity of
# the parse and the render pass, and the 100k-marker and 8k-nesting round trips.
# Their oracles read the host's load as well as the code (a loaded host made
# them red in every lane, #337), so they are `#[ignore]`d in the test target and
# run here, as a quiet gate timing step. `cargo test` rather than nextest: the
# scale rungs are minutes of work, past any per-test cap that fits a lane.
org-deep-text-timing *FLAGS:
    #!/usr/bin/env bash
    # pipefail is REQUIRED for the same reason as `hand-authored`: without it the
    # recipe's exit status is `tee`'s, so a failing test would report success.
    set -euo pipefail
    mkdir -p target/gate-logs
    # `timing-gate` sets the mode of every timing step in one line.
    export HOLON_PBT_TIMING=${HOLON_PBT_TIMING-measure}
    echo "org-deep-text-timing: load before $(sysctl -n vm.loadavg 2>/dev/null || uptime)"
    cargo test {{CANON}} --test deep_authored_text_never_aborts \
        -- --ignored --nocapture --test-threads=1 {{FLAGS}} 2>&1 \
        | tee target/gate-logs/org-deep-text-timing.log

# Self-check for the clock-origin split in the latency log parsers (D119.a).
# The Rust side keeps UI and facade samples apart with types; these scripts have
# no type system to lean on, and that is where the split leaked once already
# (tight_arm.py pooled both origins into one p95). Fast, no build, no app.
latency-scripts-selfcheck:
    /usr/bin/python3 scripts/latency/selfcheck.py

# Latency RATCHET gate — per-rung interaction->visible ceilings over two stages:
# the PROD `stage=e2e` measurement (the exact quantity the runtime
# `holon_oracles` latency-slo oracle judges — see crates/holon-api/src/
# latency_e2e.rs "SLO endpoint") and the harness's `stage=action_total`.
# Ceilings live in docs/Testing/latency-ceilings.txt and only ever move DOWN;
# the 200ms SLO stays the documented target, not the gate threshold.
#
# Every GATED rung is a p50. p95 is printed but not gated: it interpolates, so
# at replay-scale n it is dominated by the single largest sample and flaps on
# unmodified code. That file also carries two REPORT-ONLY rungs (the SplitBlock
# pair), printed every run but unable to fail the build until their bimodal slow
# mode is attributed. See the ceilings file for the measured spreads.
#
# Unlike `measure-latency` (a report), this FAILS the build on a regression, and
# refuses to pass vacuously: every GATED rung must produce at least
# --min-samples samples, and a file with no gated rung at all is an error.
#
# The drive is the DETERMINISTIC hand-authored replay (latency-ratchet.jsonl),
# not a random keystone sweep: a ratchet needs the same rungs and the same
# sample counts every run, or the statistic it compares against a fixed ceiling
# moves for reasons that have nothing to do with the code.
#
#   just latency-gate                          # the gate
#   just latency-gate /tmp/tightened.txt       # prove-it-can-fail run
latency-gate ceilings='docs/Testing/latency-ceilings.txt':
    #!/usr/bin/env bash
    # pipefail so a `tee`'d failure cannot report success (see `hand-authored`).
    set -euo pipefail
    # Tree assertion: a failed `cd` must never yield a green that ran nothing
    # (a gate exited 0 having run 0 tests in the WRONG tree, 2026-07-25).
    corpus=crates/holon-integration-tests/hand-authored-regressions/latency-ratchet.jsonl
    for f in scripts/measure_latency.py {{ceilings}} "$corpus" \
             crates/holon-integration-tests/tests/hand_authored_regressions.rs; do
        [ -f "$f" ] || { echo "latency-gate: wrong tree — missing $f" >&2; exit 2; }
    done
    # Per-invocation log. A fixed /tmp path collides when two trees (or a lane
    # and its verifier) run this gate at once, and the loser reads the other's
    # output — which reads as an inexplicable failure in a tree that is fine.
    log="$(mktemp -t holon-latency-gate)"
    echo "latency-gate: run log $log"
    # The replay's own correctness has its own gates (`keystone-smoke`,
    # `hand-authored`); this gate's subject is latency. So a non-zero test exit is
    # DISCLOSED, not swallowed and not fatal — a run that died early loses
    # samples, which the --min-samples floor below turns into a hard failure.
    status=0
    RUST_LOG="holon_latency=debug" \
        HOLON_HAND_AUTHORED_SIDECAR="hand-authored-regressions/latency-ratchet.jsonl" \
        cargo test {{CANON}} \
        --test integration hand_authored_regressions:: -- --nocapture > "$log" 2>&1 || status=$?
    [ "$status" -eq 0 ] || echo "latency-gate: NOTE — replay exited $status; latency data below is still judged (see $log)"
    # Floor of 18: every rung is driven >= 20 times by construction, so a count
    # below this means the replay lost transitions, not that the workload is
    # small. See the corpus header for why the counts are >= 20.
    # Three outcomes, and a caller must read $? not just its truthiness: 0 green,
    # 1 a rung over its ceiling, 3 the host was too busy to judge (see the
    # ceilings header). 3 propagates rather than being swallowed, so an
    # unjudgeable run can never be mistaken for a passing one.
    gate=0
    python3 scripts/measure_latency.py "$log" --ratchet {{ceilings}} --min-samples 18 \
        --max-contention-ms 30 || gate=$?
    if [ "$gate" -eq 3 ]; then
        echo "latency-gate: INVALID (not red) — nothing was judged; re-run on a quiet machine."
    fi
    exit "$gate"

# Latency SCALE gate — the same deterministic replay as `latency-gate`, but
# over a soak-seeded few-thousand-block vault and against SLO-derived ceilings
# instead of a measured ratchet. It is the covering rung for the navigation
# entry in docs/Testing/bugfunnel/entries/: navigation mints one materialized
# view per first-visited block, and that mint costs O(vault), so the cost is
# invisible at the 33-block scale every other rung runs at.
#
# The gated rung is `e2e.p50.navigate` — the stage and origin the SLO itself
# names. The harness's `total.*` rungs are report-only: `action_total` includes
# a whole-SUT convergence wait no user waits for, and `total.SetupWatch` is
# structurally false-green because a watch registration returns before its view
# is minted. The ceilings file argues both at length, and every run prints
# `scripts/latency/mint_attribution.py`, which scores the mints on their own
# events instead of inside a borrowed window.
#
# THE GATE IS RED AT SCALE AND GREEN ON A SMALL CORPUS ON AN UNMODIFIED TREE,
# BY DESIGN. Do NOT add it to `landing-gate` until the fix lands. See
# docs/Testing/soak/README.md.
#
# `size` and `per_doc` must yield at least one soak page per navigation in the
# corpus; the recipe refuses to run otherwise rather than replay against blocks
# that do not exist.
#
# `max_load` screens the HOST, so a busy machine yields exit 3 UNJUDGED instead
# of a red that looks like a regression. Load average, not the sibling gate's
# mean `matview_ddl`: at soak scale that covariate is dominated by the very
# mints this rung scores, so it would reject every run when the defect is worst
# and go quiet once it is fixed. Machine-local, like the ceilings.
#
# `settle_ms` is the boot and per-action convergence CAP, not a sleep — a
# settled SUT returns in one quiet floor. It has to grow with the seed (at 3200
# blocks a 30s cap is not enough to resolve the boot's Loro-sync handle), and
# every size must use the SAME value or the sizes are not comparable.
#
#   just latency-scale-gate                    # 1600 blocks / 32 pages — the gate
#   just latency-scale-gate 204 6              # ~200 blocks / 34 pages — the control
latency-scale-gate size='1600' per_doc='50' settle_ms='180000' max_load='32' ceilings='docs/Testing/latency-scale-ceilings.txt':
    #!/usr/bin/env bash
    # pipefail so a `tee`'d failure cannot report success (see `hand-authored`).
    set -euo pipefail
    # Tree assertion: a failed `cd` must never yield a green that ran nothing
    # (a gate exited 0 having run 0 tests in the WRONG tree, 2026-07-25).
    corpus=crates/holon-integration-tests/hand-authored-regressions/latency-scale.jsonl
    for f in scripts/measure_latency.py scripts/latency/mint_attribution.py {{ceilings}} "$corpus" \
             crates/holon-integration-tests/tests/latency_scale_gate.rs; do
        [ -f "$f" ] || { echo "latency-scale-gate: wrong tree — missing $f" >&2; exit 2; }
    done
    # 1-minute load average, read the same way before and after the run.
    # An unreadable reading is fatal, never admitted: awk compares an empty
    # string to the limit LEXICALLY and prints "not busy", so a silent parse
    # failure would disable the screen exactly when nobody is looking.
    # `assert_load` is separate because a bare `exit` inside `read_load` would
    # leave only its command substitution, not the recipe.
    read_load() { uptime | sed 's/.*averages*: *//' | tr -s ' ,' ' ' | cut -d' ' -f1; }
    assert_load() {
        case "$1" in
            "" | *[!0-9.]* | *.*.*)
                echo "latency-scale-gate: cannot parse a load average out of \`uptime\` (got '${1}') — the host screen would silently admit every run" >&2
                return 1 ;;
        esac
    }
    navs=$(grep -o 'block:soak-doc-' "$corpus" | wc -l | tr -d ' ')
    pages=$(( ({{size}} + {{per_doc}} - 1) / {{per_doc}} ))
    if [ "$pages" -lt "$navs" ]; then
        echo "latency-scale-gate: size={{size}} per_doc={{per_doc}} seeds only $pages soak pages; the corpus navigates to $navs" >&2
        exit 2
    fi
    log="$(mktemp -t holon-latency-scale-gate)"
    echo "latency-scale-gate: size={{size}} per_doc={{per_doc}} settle_ms={{settle_ms}} pages=$pages corpus_navigations=$navs"
    echo "latency-scale-gate: run log $log"
    # Screened BEFORE the run as well as after, so a machine that is already
    # busy costs seconds rather than the full boot-and-replay.
    load_before="$(read_load)"
    assert_load "$load_before" || exit 2
    echo "latency-scale-gate: load before $load_before (limit {{max_load}})"
    uptime
    if [ "$(awk -v a="$load_before" -v l={{max_load}} 'BEGIN { print (a > l) ? 1 : 0 }')" -eq 1 ]; then
        echo "latency-scale-gate: UNJUDGED (not red) — host load $load_before is already over the {{max_load}} limit before the run; wall-clock rungs would be inflated. Re-run on a quiet machine."
        exit 3
    fi
    # The workload's own correctness has other gates; this gate's subject is
    # latency, so a non-zero test exit is DISCLOSED rather than fatal — a run
    # that died early loses samples, which the --min-samples floor turns into a
    # hard failure below.
    status=0
    HOLON_SOAK_SEED_BLOCKS={{size}} HOLON_SOAK_BLOCKS_PER_DOC={{per_doc}} \
        HOLON_SOAK_SHAPE=wide HOLON_SOAK_SETTLE_MS={{settle_ms}} \
        RUST_LOG="holon_latency=debug" \
        cargo test {{CANON}} \
        --test integration latency_scale_gate:: -- --nocapture > "$log" 2>&1 || status=$?
    [ "$status" -eq 0 ] || echo "latency-scale-gate: NOTE — replay exited $status; latency data below is still judged (see $log)"
    # The SUT's own live block count, asserted at boot by wide_e2e and echoed
    # here: a seed that never reached the store would otherwise let every rung
    # pass at small-corpus speed.
    seed_line="$(grep -m1 '\[soak-seed\] live_blocks=' "$log" || true)"
    if [ -z "$seed_line" ]; then
        echo "latency-scale-gate: the SUT never disclosed a seeded block count — the corpus did not boot at scale (see $log)" >&2
        exit 2
    fi
    echo "latency-scale-gate: $seed_line"
    # Where the per-block mints actually land. Printed before the verdict
    # because the verdict's own `total.*` rows cannot show it: the mint falls
    # outside the window of the transition that caused it.
    python3 scripts/latency/mint_attribution.py "$log"
    gate=0
    # Contention screening is off HERE and screened on host load instead — see
    # the recipe header and the ceilings file.
    python3 scripts/measure_latency.py "$log" --ratchet {{ceilings}} --min-samples 30 \
        --max-contention-ms 0 || gate=$?
    # Load is judged AFTER the run so a machine that got busy mid-run is caught
    # too. A busy host inflates every wall-clock rung, so its verdict is
    # UNJUDGED (3), never RED (1) — a red must mean the tree, not the machine.
    load_after="$(read_load)"
    assert_load "$load_after" || exit 2
    echo "latency-scale-gate: load after $load_after (before $load_before, limit {{max_load}})"
    busy=$(awk -v a="$load_before" -v b="$load_after" -v l={{max_load}} \
        'BEGIN { print (a > l || b > l) ? 1 : 0 }')
    if [ "$busy" -eq 1 ]; then
        echo "latency-scale-gate: UNJUDGED (not red) — host load $load_before/$load_after over the {{max_load}} limit; wall-clock rungs are inflated. Re-run on a quiet machine."
        exit 3
    fi
    if [ "$gate" -eq 3 ]; then
        echo "latency-scale-gate: INVALID (not red) — nothing was judged; see $log."
    fi
    exit "$gate"

# The latency SLO as a GATE (Martin's ruling D50.a) — two rungs plus their own
# wiring check, three tests in one headless binary; the last step of
# `landing-gate`.
# Distinct from `latency-gate`
# above: that one is a per-rung REGRESSION RATCHET against ceilings that only
# move down, this one judges the fixed 200ms SLO and a throughput floor (a
# controlled drain test). A tree can regress within its ratchet and still be
# inside the SLO, or blow the SLO without moving a p50 — neither gate subsumes
# the other.
#
# Serialized (nextest's `--no-capture` runs one test at a time): the rungs
# measure wall-clock latency, so two of them running at once would each measure
# the other's load. Nextest gives each rung its own process: the correlator's
# pending clocks are process-global, and a failed rung's orphans would poison
# the next one.
latency-slo-gate *FLAGS:
    #!/usr/bin/env bash
    # pipefail so a `tee`'d failure cannot report success (see `hand-authored`).
    set -euo pipefail
    mkdir -p target/gate-logs
    # Tree assertion: a failed `cd` must never yield a green that ran nothing
    # (a gate exited 0 having run 0 tests in the WRONG tree, 2026-07-25).
    for f in crates/holon-integration-tests/tests/latency_slo_gate.rs \
             crates/holon-api/src/latency_slo.rs \
             crates/holon-api/src/latency_drain.rs; do
        [ -f "$f" ] || { echo "latency-slo-gate: wrong tree — missing $f" >&2; exit 2; }
    done
    # `timing-gate` sets the mode of every timing step in one line.
    export HOLON_PBT_TIMING=${HOLON_PBT_TIMING-measure}
    cargo nextest run {{CANON}} --test integration -E 'test(/^latency_slo_gate::/)' --ignore-default-filter \
        --no-capture --no-fail-fast --no-tests=fail {{FLAGS}} 2>&1 \
        | tee target/gate-logs/latency-slo-gate.log

# Measure the atoms (Lamport-height deltas) the keystone's two Loro write legs
# spend per transition: the SUT primary vs the oracle's shadow primary.
# Both tests are `#[ignore]`d — the keystone gate is the bottleneck and this
# measurement must add no gate time. `cargo test`, not nextest: the
# instrumented run boots a composed SUT per drawn case, so it outlives every
# per-test cap in .config/nextest.toml, and the harness here has none.
# PROPTEST_CASES sets how many cases the instrumented run draws.
atom-counts *FLAGS:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    L=target/gate-logs/atom-counts.log
    HOLON_ATOM_COUNTS=1 cargo test {{CANON}} --test integration keystone_atom_counts:: {{FLAGS}} \
        -- --ignored --test-threads=1 --nocapture 2>&1 | tee "$L"

# Report what an `owning_page` walk costs each write authority on a
# 10 000-block vault. A debug build cannot seed that vault inside the nextest
# cap, so the test is `#[ignore]`d and runs here in release.
owning-page-cost *FLAGS:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    L=target/gate-logs/owning-page-cost.log
    cargo test --release {{CANON}} --test integration authority_owning_page_latency:: \
        -- --ignored --nocapture {{FLAGS}} 2>&1 | tee "$L"
    grep -q 'test result: ok. 1 passed' "$L" \
        || { echo "owning-page-cost: the walk did not run"; exit 1; }

# Compare the drawn org sync cases of this tree with the ones of `base`: a commit, or a folder with its tree on a
# machine without the repository. Both sides run at the same time, so that they bear the same load. The rule of the
# verdict stands in scripts/org-sync-series.py. A base without the test gets this tree's holon-orgmode tests; when
# they do not compile there, the recipe names the errors and stops.
org-sync-series base cases='640':
    #!/usr/bin/env bash
    set -euo pipefail
    [ $(({{cases}} % 8)) = 0 ] && [ {{cases}} -gt 0 ] || { echo "org-sync-series: cases must be a multiple of 8"; exit 2; }
    tests=crates/holon-orgmode/tests
    name=drawn_steps_leave_only_orders_the_store_had
    out=$PWD/target/org-sync-series
    mkdir -p "$out/base"
    rm -rf "$out/base/tree" "$out/base/logs" "$out/lane"
    mkdir -p "$out/base/tree" "$out/base/logs" "$out/lane/logs"
    if [ -d "{{base}}" ]; then
        tar -C "{{base}}" --exclude ./target --exclude ./.git --exclude ./.jj -cf - . | tar -C "$out/base/tree" -xmf -
    else
        git archive "{{base}}" | tar -C "$out/base/tree" -xmf -
    fi
    if grep -rq "fn $name" "$out/base/tree/$tests"; then
        echo "org-sync-series: the base runs its own test"
    else
        echo "org-sync-series: the base lacks the test and runs the tests of this tree"
        rm -r "$out/base/tree/$tests"
        cp -R "$tests" "$out/base/tree/$tests"
    fi
    build() {
        local side=$1 tree=$2
        if ! (cd "$tree" && CARGO_TARGET_DIR="$out/target-$side" cargo test -p holon-orgmode --features di,crash-injection \
            --test main --no-run --message-format=json-render-diagnostics) >"$out/$side/build.json" 2>"$out/$side/build.log"; then
            echo "org-sync-series: the tests do not compile on the $side:"
            grep -A6 '^error' "$out/$side/build.log" || tail -40 "$out/$side/build.log"
            exit 2
        fi
        jq -r 'select(.target.name == "main" and .executable != null) | .executable' "$out/$side/build.json" >"$out/$side/binary"
        [ -x "$(cat "$out/$side/binary")" ] || { echo "org-sync-series: no test binary for the $side"; exit 2; }
    }
    build lane "$PWD"
    build base "$out/base/tree"
    export out name PROPTEST_CASES=$(({{cases}} / 8))
    # A run with a red case exits 101; the script counts the cases that ran.
    printf '%s\n' {1..8}' '{lane,base} | xargs -P 8 -L 1 bash -c '"$(cat "$out/$2/binary")" --ignored --nocapture "$name" \
        >"$out/$2/logs/$1.log" 2>&1 || echo "exit $?" >>"$out/$2/logs/$1.log"' _
    ./scripts/org-sync-series.py {{cases}} "$out/lane/logs" "$out/base/logs" 2>&1 | tee "$out/verdict.log"

# Scale-soak: drive the REAL pipeline against a seeded 5–10k-block vault WITH CRDT on,
# measuring per-action latency vs the p95<200ms SLO plus RSS growth. Boots the keystone
# (`general_e2e_composed_pbt`, forced to the full_headless/CRDT wiring) over a synthetic
# vault of `size` extra blocks (deep trees, tasks, links, unicode; deterministic seed),
# then drives ~`actions` mixed actions (edit / indent / outdent / split / toggle / nav)
# and prints the per-action-type latency table + dominator + RSS start→peak→end.
# Results land in docs/Testing/soak/ . Runtime: minutes (boot re-seeds the vault per
# proptest case). See DEVELOPMENT.md "Scale Soak".
#
#   just soak                 # 5000 blocks, ~320 actions
#   just soak 10000 480       # 10k blocks
soak size='5000' actions='320' settle_ms='30000' per_doc='200' soften='':
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    mkdir -p docs/Testing/soak
    stamp="$(date +%Y%m%d-%H%M%S)"
    log="target/gate-logs/holon-soak-${stamp}.log"
    rss="target/gate-logs/holon-soak-rss-${stamp}.csv"
    out="docs/Testing/soak/soak-{{size}}-blocks-${stamp}.txt"
    # ~20 actions per proptest case (draws 1..40); derive case count from target actions.
    cases=$(( ({{actions}} + 19) / 20 )); [ "$cases" -lt 1 ] && cases=1
    echo "soak: size={{size}} blocks  actions≈{{actions}} (cases=$cases)  settle={{settle_ms}}ms  CRDT=on"
    echo "raw log: $log   rss: $rss   report: $out"
    # Background RSS sampler (self-terminates when the test process exits).
    bash scripts/soak_rss_sampler.sh "$rss" 'general_e2e_composed_pb[t]' 2 &
    sampler=$!
    HOLON_SOAK_SEED_BLOCKS={{size}} HOLON_SOAK_SETTLE_MS={{settle_ms}} \
        HOLON_SOAK_BLOCKS_PER_DOC={{per_doc}} HOLON_PBT_FORCE_FULL=1 \
        HOLON_PBT_INVARIANTS="{{soften}}" \
        RUST_LOG="holon_latency=debug" PROPTEST_CASES="$cases" \
        cargo test {{CANON}} \
        --test integration general_e2e_composed_pbt:: -- --nocapture \
        > "$log" 2>&1 || echo "NOTE: test exited non-zero (see $log tail) — latency data below is still valid"
    wait "$sampler" 2>/dev/null || true
    {
        echo "# Holon scale-soak — $stamp"
        echo "# size={{size}} blocks  actions≈{{actions}} (cases=$cases)  settle={{settle_ms}}ms  per_doc={{per_doc}}  CRDT=on"
        [ -n "{{soften}}" ] && echo "# DISCLOSED SOFTENING: HOLON_PBT_INVARIANTS={{soften}} ($(grep -c 'softened (DISCLOSED degraded run)' "$log" || true) softened failures — see raw log)"
        echo "# raw log: $log"
        echo ""
        echo "action_total events: $(grep -c 'stage=action_total' "$log" || true)"
        echo ""
        # No contention precondition here: its threshold is calibrated on the
        # ratchet corpus, and a seeded 5-10k-block vault raises boot DDL by
        # workload rather than by contention.
        python3 scripts/measure_latency.py "$log" --fail-over-p95 200 --max-contention-ms 0 || true
        echo ""
        echo "== RSS (resident set, MB) =="
        awk -F, 'NR>1{v=$2; if(NR==2)start=v; if(v>peak)peak=v; end=v; n++}
            END{ if(n>0) printf "samples=%d  start=%.0f  peak=%.0f  end=%.0f  growth=%+.0f MB\n", n,start,peak,end,end-start;
                 else print "no RSS samples" }' "$rss"
    } | tee "$out"
    echo ""
    echo "SLO verdict + full table written to: $out"

# --- Memory & async-stall profiling -----------------------------------------

# Heap-profile a headless soak workload with dhat, then print top allocators
# (no web viewer needed). Writes dhat-heap.json in the repo root.
heap-profile blocks='2000':
    #!/usr/bin/env bash
    set -euo pipefail
    HOLON_SOAK_SEED_BLOCKS={{blocks}} \
        cargo run --release --example diag_harness -p holon-integration-tests \
        --features heap-profile
    bash scripts/analyze_dhat.sh dhat-heap.json

# Async-stall profile a headless soak workload; attach the tokio-console CLI to
# it. Needs: cargo install tokio-console. Requires --cfg tokio_unstable (set).
tokio-console-harness blocks='2000' hold='120':
    #!/usr/bin/env bash
    set -euo pipefail
    echo "console aggregator -> 127.0.0.1:6669 (holding {{hold}}s after ingest)"
    echo "attach from another shell:  tokio-console http://127.0.0.1:6669"
    RUSTFLAGS="--cfg tokio_unstable" \
        HOLON_SOAK_SEED_BLOCKS={{blocks}} HOLON_DIAG_HOLD_SECS={{hold}} \
        cargo run --example diag_harness -p holon-integration-tests \
        --features tokio-console

# Run the REAL GPUI desktop app with tokio-console attached to its live runtime
# (the DatabaseActor, file-sync, save-worker tasks). Attach as above.
tokio-console-app:
    RUSTFLAGS="--cfg tokio_unstable" \
        cargo run -p holon-gpui --features tokio-console

# --- Lib slices (composed catch triads + slice component tests) ---------------
# The declare_pbt_slice!/component_pbt! standalone slice binaries were retired
# (§8.10: coverage lives in the ONE composed keystone). What remains are the
# cfg(test) lib slice tests (catch triads, component integration tests) —
# nextest's default filter EXCLUDES lib targets, so run them explicitly:
pbt-lib-slices:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    cargo nextest run {{CANON}} --lib -E 'package(holon-integration-tests)' --no-tests=fail \
        2>&1 | tee target/gate-logs/pbt-lib-slices.log

# --- Mutation Testing -------------------------------------------------------

# Run cargo-mutants on one file of one crate; per-crate flags: docs/Testing/Testing.md
mutants pkg='holon-filesystem' file='crates/holon-filesystem/src/vault_path.rs' timeout='300' *FLAGS:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    cargo mutants \
        -p {{pkg}} {{FLAGS}} \
        --file {{file}} \
        --timeout {{timeout}} \
        --output target/gate-logs/mutants-out 2>&1 | tee target/gate-logs/mutants.log

# Show last mutants results
mutants-results:
    @cat target/gate-logs/mutants-out/outcomes.json 2>/dev/null | python3 -m json.tool || echo "No results found. Run 'just mutants' first."

# --- Assets ----------------------------------------------------------------

# Download icons listed in assets/icons/manifest.toml
icons *FLAGS:
    ./assets/icons/download.sh {{FLAGS}}

# --- Build & Check ----------------------------------------------------------

# Workspace build
build *FLAGS: icons
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    cargo build --workspace {{FLAGS}} 2>&1 | tee target/gate-logs/holon-build.log

# Clippy across workspace, deny-on-warning. CI runs this recipe, so the gate and
# a local run share ONE feature set and ONE lint set.
clippy:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    cargo clippy {{CANON}} --all-targets -- {{CLIPPY_LINTS}} 2>&1 | tee target/gate-logs/holon-clippy.log

# Run all workspace tests (not PBTs — those are slow). Deliberately OFF the
# canonical feature shape above: unifying would pull in every pbt-gated test
# this recipe exists to skip, which is a "which tests run" change, not a
# compile-shape one.
test:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    cargo nextest run --workspace --no-tests=fail 2>&1 | tee target/gate-logs/holon-test.log

# Rot guard for the out-of-workspace wasi worker: `cargo check --workspace`
# cannot see it, so an API change in holon-api compiles clean and breaks the
# worker silently. Mirrors the CI rust-checks step; wired into `precommit`.
# EMNAPI_LINK_DIR: napi-build's wasi shim demands it, but `cargo check` never
# links, so an empty stub dir is safe — the real dir comes from `napi build`
# (frontends/holon-worker/scripts/build.sh). The native `--no-default-features`
# run is what actually EXECUTES the worker's serde-glue tests (`browser` pulls
# wasm-only Turso IO, and the wasm target has no test harness).
check-worker-wasm:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    # Install only when missing: `rustup target add` reaches the network even for
    # an already-installed target, and this recipe runs at every commit.
    if ! rustup target list --installed | grep -qx wasm32-wasip1-threads; then
        rustup target add wasm32-wasip1-threads
    fi
    EMNAPI_LINK_DIR="$(mktemp -d)" cargo check \
        --manifest-path frontends/holon-worker/Cargo.toml \
        --target wasm32-wasip1-threads --features browser \
        2>&1 | tee target/gate-logs/holon-worker-wasm-check.log
    cargo test \
        --manifest-path frontends/holon-worker/Cargo.toml \
        --lib --no-default-features \
        2>&1 | tee target/gate-logs/holon-worker-native-test.log

# Needs the docker daemon (OrbStack) up and never starts it: a stopped daemon is a red step.
# The blit-linuxfb tests on linux/arm/v7 with NEON on: the only run of its `target_arch = "arm"` SIMD paths.
test-blit-linuxfb-armv7:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    frontends/blit/linuxfb/kindle/test-armv7.sh 2>&1 | tee target/gate-logs/test-blit-linuxfb-armv7.log

# Staleness guard for the tracked guest `.wasm` artifacts. They are build
# OUTPUTS living in the tree: nothing else ties
# `crates/holon-plugin-host/plugins/cooklang.wasm` to `guests/cooklang/src/`,
# so a source edit without a rebuild leaves every plugin test green on the old
# binary. Rebuilds each guest into a scratch dir and compares sha256. The
# rebuild is reproducible because `guests/build.sh` pins the toolchain channel
# named in `rust-toolchain.toml`.
# Inc 3 (deleting `crates/holon-kitchen/src/cook.rs`) requires this green:
# after it the guest IS the cooklang parser, with no native leg left to
# disagree with a stale one.
guests-verify:
    #!/usr/bin/env bash
    set -euo pipefail
    scratch=$(mktemp -d)
    trap 'rm -rf "$scratch"' EXIT
    status=0
    for entry in cooklang:crates/holon-plugin-host/plugins \
                 testkit:crates/holon-plugin-host/tests/fixtures; do
        name=${entry%%:*}
        dir=${entry#*:}
        guests/build.sh "$name" "$scratch"
        tracked=$(shasum -a 256 "$dir/$name.wasm" | cut -d' ' -f1)
        rebuilt=$(shasum -a 256 "$scratch/$name.wasm" | cut -d' ' -f1)
        if [ "$tracked" != "$rebuilt" ]; then
            echo "STALE GUEST ARTIFACT: $dir/$name.wasm is $tracked, a rebuild of guests/$name is $rebuilt — run: guests/build.sh $name $dir"
            status=1
        else
            echo "guest $name: $tracked matches its source"
        fi
    done
    exit $status

# The layout crate is what a wasm frontend will call, so its dependency set
# (dugong + serde + thiserror) must stay wasm-clean from the first commit —
# a native-only dep added later is far more expensive to back out.
check-net-layout-wasm:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    if ! rustup target list --installed | grep -qx wasm32-unknown-unknown; then
        rustup target add wasm32-unknown-unknown
    fi
    cargo check -p holon-net-layout --target wasm32-unknown-unknown \
        2>&1 | tee target/gate-logs/holon-net-layout-wasm-check.log

# Draw the derived Petri net as a standalone SVG. With no second argument it
# derives production's block catalog; pass a `CompiledNet` JSON to draw a live
# engine's net instead.
net-svg-dump out="target/derived-net.svg" net="":
    #!/usr/bin/env bash
    set -euo pipefail
    cargo run -p holon-net --example net_svg_dump -- {{out}} {{net}}

# Rot guard for the BROWSER target. `check-worker-wasm` above covers only
# wasm32-wasip1-threads, so a crate that compiles native and wasi but not
# wasm32-unknown-unknown was caught by no gate at all — a native-only dep in
# holon-frontend's graph (tracing-appender → the unmaintained `symlink` crate)
# sat there until someone ran this by hand (BugFunnel 2026-08-15 D15.b). The
# `getrandom_backend` rustflag this target needs lives in .cargo/config.toml.
# MEASURED (2026-08-15): warm 2s. Only the first build of the wasm dep graph
# costs minutes — the same warm/cold profile `gate-compile` already has.
check-frontend-wasm:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    # Install only when missing — see check-worker-wasm: `rustup target add` is a
    # network touch even when the target is already there.
    if ! rustup target list --installed | grep -qx wasm32-unknown-unknown; then
        rustup target add wasm32-unknown-unknown
    fi
    cargo check -p holon-frontend --target wasm32-unknown-unknown \
        2>&1 | tee target/gate-logs/holon-frontend-wasm-check.log

# Rot guard for the browser FRONTEND crate. `check-frontend-wasm` above covers
# holon-frontend, the shared library; dioxus-web is the app that consumes it and
# is OUTSIDE the cargo workspace (wasm32-only, root Cargo.toml `exclude`), so
# `cargo check --workspace` never sees it and its call sites rot silently
# whenever a holon-frontend signature changes. Hence --manifest-path rather than
# -p. Normally built via `trunk`; this is the cheap typecheck-only leg.
check-dioxus-web-wasm:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    if ! rustup target list --installed | grep -qx wasm32-unknown-unknown; then
        rustup target add wasm32-unknown-unknown
    fi
    cargo check --manifest-path frontends/dioxus-web/Cargo.toml \
        --target wasm32-unknown-unknown \
        2>&1 | tee target/gate-logs/holon-dioxus-web-wasm-check.log

# Rot guard for the ANDROID target, via holon-turso — the crate whose graph
# actually drives the NDK C toolchain (ring + turso compile .S/.c through
# cc-rs). `cargo ndk` rather than bare `cargo`: cc-rs defaults to the
# UNVERSIONED tool name `aarch64-linux-android-clang`, which no NDK ships, so
# a bare cross-build fails in ring's build script before the linker is ever
# reached. cargo-ndk puts the toolchain on PATH and exports the versioned
# CC_/AR_/LINKER vars for the -P API level, and discovers the NDK itself
# (ANDROID_NDK_HOME, else the highest $ANDROID_HOME/ndk/*), so no version is
# pinned here.
check-android:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    # Install only when missing — see check-worker-wasm: `rustup target add` is a
    # network touch even when the target is already there.
    if ! rustup target list --installed | grep -qx aarch64-linux-android; then
        rustup target add aarch64-linux-android
    fi
    cargo ndk -t arm64-v8a -P 33 check -p holon-turso \
        2>&1 | tee target/gate-logs/holon-android-check.log
    # `android_main` and the mobile boot path compile only for this target.
    cargo ndk -t arm64-v8a -P 33 check -p holon-gpui --no-default-features --features mobile --lib \
        2>&1 | tee target/gate-logs/holon-gpui-android-check.log

# --- Code Quality -----------------------------------------------------------

# Check formatting
fmt-check:
    cargo fmt --check

# Audit dependencies for vulnerabilities, license issues, and bans. The frontends
# and wasm guests with their own lockfile get the same license check (the
# cooklang guest's `.wasm` ships inside holon-plugin-host). `--locked` fails on
# a stale lockfile instead of rewriting it unseen. `checks` narrows the root
# check to the named cargo-deny checks; empty runs them all.
DENY_OWN_LOCKS := "frontends/holon-worker frontends/dioxus-web frontends/waterui guests/cooklang guests/testkit"
deny *checks:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    cargo deny --locked check {{checks}} 2>&1 | tee target/gate-logs/holon-deny.log
    for manifest in {{DENY_OWN_LOCKS}}; do
        cargo deny --locked --manifest-path $manifest/Cargo.toml --config deny.toml check licenses 2>&1 | tee target/gate-logs/holon-deny-${manifest##*/}.log
    done

# Find unused dependencies
machete:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    cargo machete 2>&1 | tee target/gate-logs/holon-machete.log

# Detect copy-pasted code (requires: npx or npm i -g jscpd)
duplication:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    npx jscpd . 2>&1 | tee target/gate-logs/holon-duplication.log

# Run all lints and quality checks locally
lint:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    failed=0
    echo "=== cargo fmt ==="
    cargo fmt --check || { echo "FAIL: formatting"; failed=1; }
    echo ""
    echo "=== cargo clippy ==="
    cargo clippy {{CANON}} --all-targets -- {{CLIPPY_LINTS}} 2>&1 | tee target/gate-logs/holon-clippy.log || { echo "FAIL: clippy"; failed=1; }
    echo ""
    echo "=== cargo deny ==="
    just deny || { echo "FAIL: deny"; failed=1; }
    echo ""
    echo "=== cargo machete ==="
    cargo machete 2>&1 | tee target/gate-logs/holon-machete.log || { echo "FAIL: machete"; failed=1; }
    echo ""
    echo "=== jscpd (duplication) ==="
    npx jscpd . 2>&1 | tee target/gate-logs/holon-duplication.log || { echo "FAIL: duplication"; failed=1; }
    echo ""
    if [ "$failed" -ne 0 ]; then
        echo "Some checks failed. See output above."
        exit 1
    fi
    echo "All checks passed."

# --- Code Analysis ----------------------------------------------------------
# Individual analyzers write logs to target/gate-logs/holon-analyze-*.log. These are
# per-workspace developer logs — nothing collects them; CI reads only exit codes.

# CRAP metric (complexity × inverse coverage). Requires lcov.info.
analyze-crap:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    if [ ! -f lcov.info ] || [ $(find lcov.info -mmin -60 2>/dev/null | wc -l) -eq 0 ]; then
        echo "Generating fresh lcov.info via cargo-llvm-cov..."
        # Coverage runs the whole test suite. Use nextest so .config/nextest.toml
        # enforces per-test timeouts (2 min default, 10 min for E2E PBTs).
        # cucumber-rs uses its own CLI; nextest can't enumerate it.
        # --no-fail-fast so individual failing tests don't abort coverage.
        # cucumber-rs uses its own CLI; nextest can't enumerate it.
        # --ignore-run-fail: llvm-cov writes lcov.info even if nextest exits non-zero.
        # (Mutually exclusive with --no-fail-fast in cargo-llvm-cov.)
        # Excluded:
        #   cucumber          — uses its own CLI, nextest can't enumerate it
        #   tui_ui_pbt        — process::exit on PBT failure aborts coverage write
        cargo llvm-cov nextest --workspace --no-tests=fail --lcov --output-path lcov.info \
            --ignore-run-fail \
            -E 'not (binary(cucumber) + binary(tui_ui_pbt))' 2>&1 \
            | tee target/gate-logs/holon-analyze-coverage.log
    fi
    # Threshold / examples-exclude / missing-coverage policy live in
    # .cargo-crap.toml and are picked up automatically from the repo root.
    # Human report — every function over threshold, for visibility.
    cargo crap --lcov lcov.info 2>&1 | tee target/gate-logs/holon-analyze-crap.log
    # Regression gate — fail ONLY when a function's CRAP score rose vs the
    # recorded baseline. New code can't make the pre-existing hotspots worse;
    # the backlog (Phase 5) is paid down incrementally, not blocked. We compare
    # via tools/crap_check_regression.py rather than `cargo crap --fail-regression`
    # because the latter pairs functions by name only and mispairs the many
    # duplicate-named functions in this repo (see the script's docstring).
    # Regenerate the baseline with `just crap-baseline` after intentional changes.
    if [ -f crap-baseline.json ]; then
        cargo crap --lcov lcov.info --format json --output target/gate-logs/holon-crap-current.json
        python3 tools/crap_check_regression.py \
            --baseline crap-baseline.json --current target/gate-logs/holon-crap-current.json \
            2>&1 | tee -a target/gate-logs/holon-analyze-crap.log
    else
        echo "No crap-baseline.json — skipping regression gate. Run 'just crap-baseline'." \
            | tee -a target/gate-logs/holon-analyze-crap.log
    fi

# Record the current CRAP scores as the regression baseline (crap-baseline.json).
# Run after intentionally accepting new complexity, or to lower the bar as the
# Phase 5 backlog is paid down. Requires a fresh lcov.info (run analyze-crap first).
crap-baseline:
    #!/usr/bin/env bash
    set -euo pipefail
    if [ ! -f lcov.info ]; then
        echo "lcov.info missing — run 'just analyze-crap' first to generate coverage."
        exit 1
    fi
    cargo crap --lcov lcov.info --format json --output crap-baseline.json
    echo "Wrote crap-baseline.json"

# Dependency audit (vulnerabilities, licenses, bans).
analyze-deny:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    just deny 2>&1 | tee target/gate-logs/holon-analyze-deny.log

# Unused dependency detection.
analyze-machete:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    cargo machete 2>&1 | tee target/gate-logs/holon-analyze-machete.log

# Lint with clippy at the workspace level, with the gate's lint set.
analyze-clippy:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    cargo clippy {{CANON}} --all-targets -- {{CLIPPY_LINTS}} 2>&1 \
        | tee target/gate-logs/holon-analyze-clippy.log

# Copy-paste / duplication detection via polydup.
analyze-duplication:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    polydup scan . 2>&1 | tee target/gate-logs/holon-analyze-duplication.log

# Architecture lints (cycles, banned imports, etc.).
analyze-arch:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    ./archlint/archlint --all 2>&1 | tee target/gate-logs/holon-analyze-arch.log

# Run every analyzer. Continues on failure; reports a summary at the end.
analyze:
    #!/usr/bin/env bash
    set -uo pipefail
    failed=()
    for step in clippy deny machete arch duplication crap; do
        echo ""
        echo "=== analyze-${step} ==="
        if ! just "analyze-${step}"; then
            failed+=("${step}")
        fi
    done
    echo ""
    if [ "${#failed[@]}" -ne 0 ]; then
        echo "Failed analyzers: ${failed[*]}"
        exit 1
    fi
    echo "All analyzers passed."

# Watch & run a UI frontend (recompiles on source changes)
# chrome-trace available for: gpui, blinc
# Only kills the old app if the new build succeeds.
watch ui='gpui' *FLAGS:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    UI="{{ui}}"
    EXTRA_FLAGS="{{FLAGS}}"
    BIN="target/debug/holon-${UI}"
    APP_PID=""
    OUTER_PID=$$

    restart_app() {
        if [ -n "$APP_PID" ]; then
            kill "$APP_PID" 2>/dev/null || true
            wait "$APP_PID" 2>/dev/null || true
        fi
        "$BIN" $EXTRA_FLAGS &
        APP_PID=$!
        echo ">>> App started (PID $APP_PID) <<<"
    }

    cleanup() {
        [ -n "$APP_PID" ] && kill "$APP_PID" 2>/dev/null || true
        [ -n "${WATCH_PID:-}" ] && kill "$WATCH_PID" 2>/dev/null || true
    }
    trap cleanup EXIT
    trap restart_app USR1

    # Initial build and run
    cargo build -p "holon-${UI}" --features chrome-trace 2>&1 | tee target/gate-logs/holon-build.log
    restart_app

    # cargo-watch only builds; signals outer script on success
    cargo watch -s "cargo build -p holon-${UI} --features chrome-trace 2>&1 | tee target/gate-logs/holon-build.log && kill -USR1 ${OUTER_PID} || echo '>>> Build failed — keeping old instance running <<<'" &
    WATCH_PID=$!

    # Block until cargo-watch exits; USR1 interrupts wait to trigger restart_app
    while kill -0 "$WATCH_PID" 2>/dev/null; do
        wait "$WATCH_PID" 2>/dev/null || true
    done

# --- Profiling -------------------------------------------------------------

# Profile a PBT with samply (opens Firefox Profiler UI)
profile name='petri' cases='4' *FLAGS:
    #!/usr/bin/env bash
    set -euo pipefail
    filter=""
    case "{{name}}" in
        general)  pkg="holon-integration-tests"; test="integration"; feat="--features pbt"
                  filter="general_e2e_composed_pbt::" ;;
        petri)    pkg="holon"; test="petri_e2e_pbt"; feat="" ;;
        orgmode)  pkg="holon-orgmode"; test="main"; feat=""
                  filter="round_trip_pbt:: --skip org_block_round_trip_pbt::" ;;
        *)        echo "Unknown: {{name}}"; exit 1 ;;
    esac
    bin=$(cargo test -p "$pkg" $feat --test "$test" --no-run --message-format=json 2>/dev/null \
        | jq -r 'select(.executable) | .executable' | head -1)
    PROPTEST_CASES={{cases}} samply record "$bin" $filter --nocapture {{FLAGS}}

# Sample stack traces of a stuck PBT (finds the right child process automatically)
sample-pbt name='general' cases='1' duration='5':
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    filter=""
    case "{{name}}" in
        general)  pkg="holon-integration-tests"; test="integration"; feat="--features pbt"
                  filter="general_e2e_composed_pbt::" ;;
        petri)    pkg="holon"; test="petri_e2e_pbt"; feat="" ;;
        orgmode)  pkg="holon-orgmode"; test="main"; feat=""
                  filter="round_trip_pbt:: --skip org_block_round_trip_pbt::" ;;
        *)        echo "Unknown: {{name}}"; exit 1 ;;
    esac
    bin=$(cargo test -p "$pkg" $feat --test "$test" --no-run --message-format=json 2>/dev/null \
        | jq -r 'select(.executable) | .executable' | head -1)
    binary_name=$(basename "$bin")
    echo "Binary: $bin"
    echo "Starting PBT in background..."
    PROPTEST_CASES={{cases}} "$bin" $filter --nocapture > target/gate-logs/pbt-sample-out.log 2>&1 &
    root_pid=$!
    echo "Root PID: $root_pid"
    echo "Waiting for child processes to spawn..."
    sleep 15
    # Find the leaf child process (the one actually running test logic, not waiting on fork)
    # proptest fork mode: root → cargo child → forked test child
    # We want the deepest descendant that's using CPU
    leaf_pid=$(ps -eo pid,ppid,pcpu,comm | grep "$binary_name" | grep -v grep \
        | awk '{print $1, $2, $3}' \
        | sort -t' ' -k3 -rn \
        | head -1 | awk '{print $1}')
    if [ -z "$leaf_pid" ]; then
        echo "No child process found. Test may have finished. Output:"
        cat target/gate-logs/pbt-sample-out.log
        exit 1
    fi
    echo "Sampling PID $leaf_pid for {{duration}}s..."
    sample "$leaf_pid" {{duration}} -f target/gate-logs/pbt-sample.txt
    kill "$root_pid" 2>/dev/null || true
    pkill -P "$root_pid" 2>/dev/null || true
    echo "Stack trace saved to target/gate-logs/pbt-sample.txt"
    echo ""
    echo "=== Top of stack (where time is spent) ==="
    grep -E '^\s+\d+\s' target/gate-logs/pbt-sample.txt | sort -rn | head -20
    echo ""
    echo "=== Test output ==="
    tail -30 target/gate-logs/pbt-sample-out.log

# Profile an arbitrary binary with samply
profile-bin *ARGS:
    samply record {{ARGS}}

# --- Coverage ---------------------------------------------------------------

# Run app with coverage instrumentation
coverage:
    ./scripts/run-with-coverage.sh -d macos

# Process Rust coverage data
coverage-rust:
    ./scripts/process-rust-coverage.sh html

# Process Flutter coverage data
coverage-flutter:
    ./scripts/process-flutter-coverage.sh

# --- Quality gates (two-tier) -------------------------------------------------
# Tier 1: cheap checks at every commit. Tier 2: full keystone before every push.
# jj does not fire git hooks — run these by hand (or scripts/install-git-hooks.sh
# wires them up for plain-git users). See DEVELOPMENT.md "Quality gates".

# The canonical typecheck and lint, as clippy: a `cargo check` beside it would
# build every workspace member a second time. `--all-targets` plus the two pbt features is what it
# takes to compile a TEST target at all: a bare `cargo check --workspace` builds
# only lib+bin, so eight windowed GPUI test binaries were uncompilable for days
# while every gate reported green (BugFunnel 2026-08-14 PERCEPTION). Lanes
# compose THIS recipe instead of retyping the feature list — a lane that spells
# the features differently is a lane running a different gate.
gate-compile:
    #!/usr/bin/env bash
    # pipefail is REQUIRED, exactly as on `hand-authored` above: without a
    # shebang `just` runs the body under `sh -cu`, the exit status is `tee`'s,
    # and the recipe passes however red the compile is.
    set -euo pipefail
    mkdir -p target/gate-logs
    cargo clippy {{CANON}} --all-targets -- {{CLIPPY_LINTS}} \
        2>&1 | tee target/gate-logs/gate-compile.log
    just check-web-arm

# Every test target enables gpui's `test-support`, which provides
# `Window::render_to_image` by itself; release builds get it only from the
# holon-space zed fork, so a fork rebase that drops it (the in-app MCP
# screenshot) fails here and in no test.
# Typecheck of what ships: the workspace without any dev-dependency.
check-release-shape:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    gpui_features=$(cargo tree --locked --workspace -e normal,build,features -i gpui)
    if grep -q 'gpui feature "test-support"' <<<"$gpui_features"; then
        echo "check-release-shape: a non-dev dependency enables gpui/test-support, so this check no longer sees the release API" >&2
        exit 1
    fi
    # What ships: every member with a bin, cdylib or staticlib target, resolved alone as its build resolves it.
    shipped=$(cargo metadata --locked --no-deps --format-version 1 | python3 -c 'import json, sys
    for p in json.load(sys.stdin)["packages"]:
        if any(k in ("bin", "cdylib", "staticlib") for t in p["targets"] for k in t["kind"]): print(p["name"])')
    [ -n "$shipped" ] || { echo "check-release-shape: cargo metadata lists no shipped package" >&2; exit 1; }
    for pkg in $shipped; do
        if ! tree=$(cargo tree --locked -p "$pkg" -e normal,build,features -i planted-faults 2>&1); then
            grep -q 'package ID specification `planted-faults` did not match any packages' <<<"$tree" \
                || { echo "check-release-shape: cargo tree -p $pkg failed: $tree" >&2; exit 1; }
        elif grep -q 'planted-faults feature "on"' <<<"$tree"; then
            echo "check-release-shape: $pkg links planted-faults with feature on" >&2
            exit 1
        fi
    done
    python3 scripts/test-release-shape-shipped-shapes.py guard
    cargo check --locked --workspace --lib --bins \
        2>&1 | tee target/gate-logs/check-release-shape.log

# Reclaim superseded `target/<profile>/build/<crate>/<hash>/` directories
# (D85.c part A): a hash dir is garbage once a newer dir for the same
# crate/target exists. The CANON feature shape above is what stops NEW churn;
# this sweeps whatever churn predates it, or slips in from an off-shape recipe
# (`profile`, `sample-pbt`, `scripts/capability-cert*.sh`, wasm/android checks).
# It keeps every dir a replay of the recorded cargo calls (scripts/cargo-shape-env.sh) uses.
# Refuses to run while cargo/rustc is using the target dir. Dry run by default.
# The free disk a gate needs, and the floor below which every target-gc pass (gates, seed) frees hash dirs.
GATE_DISK_FLOOR_GIB := env("GATE_DISK_FLOOR_GIB", "130")

target-gc target_dir='target' *FLAGS:
    #!/usr/bin/env bash
    set -euo pipefail
    HOLON_CARGO_RECORD=${HOLON_CARGO_RECORD:-{{target_dir}}/cargo-shape/calls.jsonl} \
      /usr/bin/python3 scripts/target-gc.py {{target_dir}} --apply {{FLAGS}}

# Web arm (dioxus-web under test) typecheck — the SAME shape as `gate-compile`
# above (CANON_FEATURES carries web-arm too, D85.c), so this call costs cargo
# nothing once gate-compile has run: it re-asks the identical question and gets
# a cached no-op. Kept as its own recipe/log so `precommit`/`landing-gate` can
# report it as a distinct step and so `just check-web-arm` still works standalone.
check-web-arm:
    #!/usr/bin/env bash
    # pipefail is REQUIRED, exactly as in gate-compile above: without it the
    # exit status is `tee`'s and the recipe passes however red the compile is.
    set -euo pipefail
    mkdir -p target/gate-logs
    cargo clippy {{CANON}} --all-targets -- {{CLIPPY_LINTS}} \
        2>&1 | tee target/gate-logs/check-web-arm.log

# The gate's checks that read the tree and build nothing: the integrate gate's
# feature-map step, landing-gate and prepush run them, each once. The only
# cargo command allowed here is `cargo fmt` (it reads the tree and builds
# nothing): scripts/shims/fmt-only/cargo refuses any other. Only model-checking
# gets the real cargo: it builds the generator of a net that the diff touches.
# The checks run side by side (scripts/side-by-side.sh). Every one runs, has its own log and prints one `PASS <name>` or
# `FAIL <name> (exit N)` line, in the order of the list.
# `skip` names steps that the caller's diff cannot turn red: only `lane-checks` gives it, a gate never does.
cargo-free-checks *skip:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    source scripts/side-by-side.sh
    skip="{{skip}}"
    steps=$(grep -E '^ *check ' "$0")
    for step in {{skip}}; do
        grep -qE "^ *check (scoped|script) $step target/" <<<"$steps" \
            || { echo "cargo-free-checks: $step is no step that a caller may skip"; exit 1; }
    done
    export PATH="$PWD/scripts/shims/fmt-only:$PATH"
    fmt_check() { cargo fmt --all -- --check && echo "fmt-check: PASS"; }
    # Runs the TLA+ configs that the diff reaches (run.py `select`), else logs the skip.
    # MODEL_CHECK_CHANGED names a file of changed paths; without it they are the diff from the fork point of
    # MODEL_CHECK_BASE (default main).
    model_checking() {
        local -x PATH=${PATH#"$PWD/scripts/shims/fmt-only:"}
        local changed=${MODEL_CHECK_CHANGED:-target/gate-logs/model-checking-changed.txt}
        [ -n "${MODEL_CHECK_CHANGED:-}" ] || python3 scripts/select-tests.py --changed-paths "${MODEL_CHECK_BASE:-main}" >"$changed" || return
        python3 docs/Testing/ModelChecking/run.py --out target/model-checking/logs --if-touched "$changed"
    }
    # Both judge what happens within a time.
    row model-checking known-red-gate-load
    check tree model-checking target/gate-logs/gate-arch-model-checking.log 'numbers: *|SKIP: no modelled file touched*|drift check passed; the specs are not run for this change' model_checking
    # The trigger's own tests run on every gate, also when model-checking skips.
    check scoped model-checking-trigger target/gate-logs/gate-arch-model-checking-trigger.log 'PASS' python3 docs/Testing/ModelChecking/test_run_exit_codes.py
    check script model-checking-cache target/gate-logs/gate-arch-model-checking-cache.log 'PASS' python3 docs/Testing/ModelChecking/test_tlc_cache.py
    check scoped model-checking-keystroke-rows target/gate-logs/gate-arch-model-checking-keystroke-rows.log 'PASS' python3 docs/Testing/ModelChecking/test_keystroke_rows.py
    check script admission-sites-count target/gate-logs/gate-arch-admission-sites-count.log 'test-admission-sites-count: OK*' ./scripts/test-admission-sites-count.sh
    check script check-target-leftovers target/gate-logs/gate-arch-check-target-leftovers.log 'test-check-target-leftovers: PASS' ./scripts/test-check-target-leftovers.sh
    check tree admission-sites target/gate-logs/gate-arch-admission-sites.log 'check-admission-sites: OK*' ./scripts/check-admission-sites.sh
    check tree regression-descriptions target/gate-logs/gate-arch-regression-descriptions.log 'regression descriptions and comments: no ticket numbers' ./scripts/check-regression-descriptions.sh
    # The duration-assertion ratchet, the generated nextest split, the timing
    # gate's verdict pin and the long tests' timeout margins. All read the tree
    # only, so they belong here rather than past the build.
    check tree timing-assertions target/gate-logs/gate-arch-timing-assertions.log 'timing-split: assertions PASS*' ./scripts/check-timing-assertions.sh
    check tree timing-split target/gate-logs/gate-arch-timing-split.log 'test-timing-split: OK' ./scripts/test-timing-split.py
    check script timing-gate-verdict target/gate-logs/gate-arch-timing-gate-verdict.log 'check-timing-gate-verdict: PASS' ./scripts/check-timing-gate-verdict.sh
    check tree timeout-margins target/gate-logs/gate-arch-timeout-margins.log '[timeout-margins] * listed test(s), 0 failure(s)' ./scripts/check-timeout-margins.py
    check tree timeout-margins-self-check target/gate-logs/gate-arch-timeout-margins-self-check.log '[timeout-margins] self-check passed' ./scripts/check-timeout-margins.py --self-check
    check script windowed-gate-proof target/gate-logs/gate-arch-windowed-gate-proof.log '[windowed-gate proof] * planted faults caught: PASS' ./scripts/python311 scripts/test-windowed-gate-proof.py
    check tree known-red-evidence target/gate-logs/gate-arch-known-red-evidence.log '[known-red-evidence] PASS: *' ./scripts/check-known-red-evidence.py
    check tree known-red-evidence-self-check target/gate-logs/gate-arch-known-red-evidence-self-check.log '[known-red-evidence] self-check PASS' ./scripts/check-known-red-evidence.py --self-check
    check scoped known-reds-fixture target/gate-logs/gate-arch-known-reds-fixture.log '[fixture] PASS*' ./scripts/keystone-known-reds-fixture.sh
    check script known-reds-property-checks target/gate-logs/gate-arch-known-reds-property-checks.log 'PASS *' ./scripts/known-reds-property-checks.py
    check script known-reds-gating-seed target/gate-logs/gate-arch-known-reds-gating-seed.log '[known-reds-property-checks] PASS: *' ./scripts/test-known-reds-property-checks.py
    check tree adr-net-names target/gate-logs/gate-arch-adr-net-names.log '[adr-net-names] PASS: *' ./scripts/check-adr-net-names.py
    check tree adr-net-names-self-check target/gate-logs/gate-arch-adr-net-names-self-check.log '[adr-net-names] self-check PASS' ./scripts/check-adr-net-names.py --self-check
    # A changed doc must not state the share rule that ADR 0037 replaced; tr joins a phrase that wraps.
    share_sink_docs() {
        local f changed text hit=0
        changed=$(python3 scripts/select-tests.py --changed-paths "${MODEL_CHECK_BASE:-main}") || return
        while read -r f; do
            case $f in docs/Testing/bugfunnel/entries/*) continue ;; docs/*) ;; *) continue ;; esac
            [ -f "$f" ] || continue
            # In another locale tr and grep stop at a byte that is no character.
            text=$(LC_ALL=C tr -s '[:space:]' ' ' <"$f") || return
            if LC_ALL=C grep -q -i 'one-way projection sink' <<<"$text"; then echo "$f: one-way projection sink"; hit=1; fi
        done <<<"$changed"
        [ "$hit" -eq 0 ] && echo "share-sink-docs: PASS"
    }
    check tree share-sink-docs target/gate-logs/gate-arch-share-sink-docs.log 'share-sink-docs: PASS' share_sink_docs
    check tree red-logs target/gate-logs/gate-arch-red-logs.log '[red-logs] PASS: *' ./scripts/check-red-logs.py
    check tree red-logs-self-check target/gate-logs/gate-arch-red-logs-self-check.log '[red-logs] self-check PASS' ./scripts/check-red-logs.py --self-check
    check script compile-shape target/gate-logs/gate-arch-compile-shape.log 'ok' ./scripts/test-check-compile-shape.py
    check tree nextest-no-tests target/gate-logs/gate-arch-nextest-no-tests.log 'check-nextest-no-tests: *, 0 failure(s)' ./scripts/check-nextest-no-tests.py
    check tree nextest-no-tests-reach target/gate-logs/gate-arch-nextest-no-tests-reach.log 'ok' ./scripts/test-no-tests-check-reach.py
    check script nextest-no-tests-cases target/gate-logs/gate-arch-nextest-no-tests-cases.log 'ok: *' ./scripts/test-check-nextest-no-tests.py
    check tree org-sync-series target/gate-logs/gate-arch-org-sync-series.log 'org-sync-series: self-check ok' ./scripts/org-sync-series.py --self-check
    check script count-hash-folders target/gate-logs/gate-arch-count-hash-folders.log 'test-count-hash-folders: * ok' ./scripts/test-count-hash-folders.py
    check script integrate-track-walls target/gate-logs/gate-arch-integrate-track-walls.log 'ok: *' ./scripts/test-integrate-track-walls.py
    check script known-red-evidence-row-key target/gate-logs/gate-arch-known-red-evidence-row-key.log 'test-known-red-evidence-row-key: 0 failure(s)' ./scripts/test-known-red-evidence-row-key.py
    check script known-red-gate-load target/gate-logs/gate-arch-known-red-gate-load.log 'known-red-gate-load self-check: OK *' ./scripts/test-known-red-gate-load.py
    check tree known-red-sites target/gate-logs/gate-arch-known-red-sites.log 'every pinned site holds a panic site' ./scripts/flow-checks/test-known-red-sites.py
    check script python311 target/gate-logs/gate-arch-python311.log 'test-python311: 0 failure(s)' ./scripts/python311 scripts/test-python311.py
    check script archlint-baseline target/gate-logs/gate-arch-archlint-baseline.log '[archlint baseline] * drawn runs PASS *' ./scripts/python311 scripts/test-archlint-baseline.py
    check script archlint-test-modules target/gate-logs/gate-arch-archlint-test-modules.log 'test-archlint-test-modules: 0 failure(s)' ./scripts/python311 scripts/test-archlint-test-modules.py
    check script twin-own-red-names target/gate-logs/gate-arch-twin-own-red-names.log 'PASS *' ./scripts/python311 scripts/test-twin-own-red.py
    check script planted-fault-verdict target/gate-logs/gate-arch-planted-fault-verdict.log 'PASS *' ./scripts/python311 scripts/test-planted-fault.py
    check tree featuremap target/gate-logs/landing-featuremap.log 'docs/Architecture/FeatureMap.md is up to date' /usr/bin/python3 scripts/featuremap.py check
    check script bugfunnel-pbt target/gate-logs/gate-arch-bugfunnel-pbt.log 'OK' {{UV_RUN}} --with pyyaml --with hypothesis python scripts/test_bugfunnel.py
    check script wait-profile-pbt target/gate-logs/gate-arch-wait-profile-pbt.log 'OK' {{UV_RUN}} --with hypothesis python scripts/test_wait_profile.py
    check script just-calls-once target/gate-logs/gate-arch-just-calls-once.log 'ok: *' ./scripts/test-just-calls-once.py
    check tree keep-check-results target/gate-logs/gate-arch-keep-check-results.log 'test-keep-check-results: 0 failure(s)' ./scripts/test-keep-check-results.py
    check script lane-check-map target/gate-logs/gate-arch-lane-check-map.log 'test-lane-check-map: 0 failure(s) *' ./scripts/python311 scripts/test-lane-check-map.py
    # Tests the program that lists the changed paths, so that list must not decide whether it runs.
    check tree select-tests-fork-point target/gate-logs/gate-arch-select-tests-fork-point.log 'seed *; PASS' ./scripts/test-select-tests-fork-point.py
    # Keeps the deny.toml ignore of RUSTSEC-2026-0514 true.
    check tree hickory-dnssec-off target/gate-logs/gate-arch-hickory-dnssec-off.log '[hickory-dnssec] PASS: *' ./scripts/check-hickory-dnssec-off.py . {{DENY_OWN_LOCKS}}
    check tree hickory-dnssec-off-self-check target/gate-logs/gate-arch-hickory-dnssec-off-self-check.log '[hickory-dnssec] self-check: * lock files, 0 wrong' ./scripts/check-hickory-dnssec-off.py --self-check
    check tree every-test-has-a-recipe target/gate-logs/gate-arch-every-test-has-a-recipe.log 'test-every-test-has-a-recipe: 0 failure(s) *' ./scripts/test-every-test-has-a-recipe.py
    check script gate-run target/gate-logs/gate-arch-gate-run.log 'test-gate-run: 0 failure(s) *' ./scripts/test-gate-run.py
    check script gate-run-trouble target/gate-logs/gate-arch-gate-run-trouble.log 'trouble: 0 of * cases red *' ./scripts/test-gate-run-trouble.py .
    check script side-by-side target/gate-logs/gate-arch-side-by-side.log 'test-side-by-side: 0 failure(s) *' ./scripts/test-side-by-side.py
    check script two-recipe-runs target/gate-logs/gate-arch-two-recipe-runs.log 'two-recipes: 0 verdict differences, 0 text differences *' ./scripts/test-two-recipe-runs.py .
    check script android target/gate-logs/gate-arch-android.log '* passed*' ./scripts/test-android.sh
    check script arch-gaps-items target/gate-logs/gate-arch-arch-gaps-items.log 'ok' {{UV_RUN}} --with pyyaml --with hypothesis python scripts/flow-checks/test-arch-gaps-items.py
    check script arch-gaps-errors target/gate-logs/gate-arch-arch-gaps-errors.log 'ok' {{UV_RUN}} --with pyyaml --with hypothesis python scripts/flow-checks/test-arch-gaps-errors.py
    check script check-gate-attestations target/gate-logs/gate-arch-check-gate-attestations.log '[check-gate-attestations] PASS: *' ./scripts/test-check-gate-attestations.py
    check script copy-tree target/gate-logs/gate-arch-copy-tree.log 'seed *: * cases, 0 failure(s)' ./scripts/test-copy-tree-tracks-tree-under-test.py
    check script merged-test-list target/gate-logs/gate-arch-merged-test-list.log 'self-check PASS' ./scripts/check-merged-test-list.py --self-check
    check script gate-keystone-tour target/gate-logs/gate-arch-gate-keystone-tour.log '[gate-keystone-tour] PASS: 0 failing case(s), *' python3 scripts/test-gate-keystone-tour.py
    # The gate judges its own record of the just calls at its end; 0 draws no second run of the slow scripts here.
    check script just-record-nested target/gate-logs/gate-arch-just-record-nested.log 'nested just record: ok' ./scripts/test-just-record-nested.py 0
    check scoped target-gc target/gate-logs/gate-arch-target-gc.log 'PASS' python3 scripts/test-target-gc.py
    check tree fmt-check target/gate-logs/gate-fmt-check.log 'fmt-check: PASS' fmt_check
    run_checks "red scripts"

# The fast checks a lane runs before verify. The cargo-free checks of the kind tree, machete and arch-validate run
# always; deny, archlint and the other cargo-free checks run only when the diff from the fork point of `base` reaches
# them (scripts/lane-check-map.py), so a new advisory on an unchanged lock file stays the gate's. Each mapped check it
# skips prints why. A diff that touches the map, its test, its recording or this file runs every check: a broken map
# could skip its own test. The checks run side by side, those of cargo-free-checks too. The outputs come in the order
# of the list, each after its check and all checks above it have ended; a log in target/gate-logs grows while its check runs.
lane-checks base:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    source scripts/side-by-side.sh
    changed=$(python3 scripts/select-tests.py --changed-paths {{base}})
    all=""
    for path in justfile scripts/lane-check-map.py scripts/test-lane-check-map.py scripts/fixtures/lane-check-opened.txt; do
        ! grep -qxF "$path" <<<"$changed" || all=1
    done
    # ask <check>: sets `verdict` to `run` or to the check's one skip line. Any other answer ends the recipe,
    # so a broken map cannot skip a check.
    ask() {
        local rc=0
        [ -z "$all" ] || { verdict=run; return; }
        verdict=$(./scripts/lane-check-map.py "$1" <<<"$changed") || rc=$?
        if [ "$rc" -eq 0 ] && [[ $verdict != *$'\n'* ]] && [[ $verdict = run || $verdict = "$1 skipped: "* ]]; then
            return
        fi
        echo "lane-checks: lane-check-map.py gave no verdict on $1 (exit $rc): '$verdict'"
        exit 1
    }
    skippable=$(just --show cargo-free-checks | sed -nE 's/^ *check (scoped|script) ([a-z0-9_-]+) target\/.*/\2/p')
    [ -n "$skippable" ] || { echo "lane-checks: cargo-free-checks names no scoped or script step"; exit 1; }
    free_skip=""
    for step in $skippable; do
        ask "$step"
        [ "$verdict" = run ] || free_skip+=" $step"
    done
    skip=""
    for step in deny archlint; do
        ask "$step"
        [ "$verdict" = run ] || skip+=" $step"
    done
    # shellcheck disable=SC2086 # one word per step
    check tree cargo-free-checks target/gate-logs/lane-cargo-free-checks.log 'cargo-free-checks: * passed, * skipped' \
        env MODEL_CHECK_BASE={{base}} just cargo-free-checks $free_skip
    check tree machete target/gate-logs/lane-machete.log 'Done!' just machete
    check tree arch-validate target/gate-logs/lane-arch-validate.log 'Design validation passed*' just arch-validate
    check scoped deny target/gate-logs/lane-deny.log 'licenses ok' just deny
    check scoped archlint target/gate-logs/lane-archlint.log 'archlint: *, 0 new violation(s).' just analyze-arch
    # Above the limit that cargo-free-checks gives each of its own checks, so that the inner one names the check.
    run_checks "red checks" 18000

# Architecture rules (archlint + the Rust-side structural tests). Its own
# package, so `cargo nextest run --workspace` was the only thing that ran it and
# no gate runs that — a red architecture test sat on main for 4 days
# (BugFunnel 2026-08-12). Cheap (~35s): any per-lane or per-landing gate list,
# even a hand-picked subset, should include THIS recipe — omitting it is how a
# red architecture rule escapes a landing. It leaves out the cargo-free checks:
# a gate list runs `just cargo-free-checks` beside it.
# The checks run side by side (scripts/side-by-side.sh), those of a `row` one after the other.
gate-arch:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    source scripts/side-by-side.sh
    # The tests build in the same target folder; the others set time limits on what they start.
    row planted-faults-off architecture_rules merged-binaries-one-process
    row gate-integrate-tmpdir lane-nextest
    check script gate-arch-verdicts target/gate-logs/gate-arch-verdicts.log 'test-gate-arch-verdicts: 0 failure(s)' ./scripts/test-gate-arch-verdicts.py
    # Calls `cargo nextest --help`, so it cannot sit among the cargo-free checks.
    check script run-step-header target/gate-logs/gate-arch-run-step-header.log 'ok' ./scripts/flow-checks/test-run-step-header.py
    # Reads `cargo metadata`, so it cannot sit among the cargo-free checks.
    check tree select-tests-registry-data target/gate-logs/gate-arch-select-tests-registry-data.log 'test-select-tests-registry-data: 0 failure(s)' ./scripts/test-select-tests-registry-data.py
    check tree select-tests-dev-edges target/gate-logs/gate-arch-select-tests-dev-edges.log 'test-select-tests-dev-edges: 0 failure(s)' ./scripts/test-select-tests-dev-edges.py
    check tree light-paths-gate target/gate-logs/gate-arch-light-paths-gate.log 'test-light-paths-gate: 0 failure(s)' ./scripts/test-light-paths-gate.py
    check tree release-shape-shipped-shapes target/gate-logs/gate-arch-release-shape-shipped-shapes.log 'PASS * shipped shapes' ./scripts/test-release-shape-shipped-shapes.py
    check tree planted-faults-off target/gate-logs/gate-arch-planted-faults-off.log 'test result: ok.*' cargo test -p planted-faults --no-default-features
    # Each case is a whole integrate run under the real build slot script: too slow for the cargo-free checks.
    check script gate-integrate-tmpdir target/gate-logs/gate-arch-gate-integrate-tmpdir.log 'ok: *' ./scripts/test-gate-integrate-tmpdir.py
    check script gate-integrate-reuse target/gate-logs/gate-arch-gate-integrate-reuse.log 'test-gate-integrate-reuse: ok' ./scripts/test-gate-integrate-reuse.py
    # Asks jj for the tree id, so it cannot run in the cargo-free checks' copied tree.
    check script windowed-gate-logs target/gate-logs/gate-arch-windowed-gate-logs.log '[windowed-gate logs] a missing or malformed --tree exits 2 *: PASS' ./scripts/flow-checks/test-windowed-gate-logs.py
    check script windowed-gate-unit-logs target/gate-logs/gate-arch-windowed-gate-unit-logs.log '[windowed-gate unit-log] * drawn runs PASS *' ./scripts/test-windowed-gate-unit-logs.py
    # Builds a fixture crate with cargo.
    check script lane-nextest target/gate-logs/gate-arch-lane-nextest.log 'ok' python3 scripts/test-lane-nextest.py
    # Each reads `cargo metadata`, rustc or the history of this repository, or builds a fixture crate.
    check tree select-tests-self-check target/gate-logs/gate-arch-select-tests-self-check.log '[select-tests] self-check PASS: *' ./scripts/select-tests.py --self-check
    check tree own-locks target/gate-logs/gate-arch-own-locks.log 'PASS own locks' python3 scripts/test_own_locks_resolve.py
    check tree owned-known-reds target/gate-logs/gate-arch-owned-known-reds.log '[owned-known-reds] *: PASS' ./scripts/flow-checks/test-owned-known-reds.py
    check tree tests-cover-diff target/gate-logs/gate-arch-tests-cover-diff.log '[tests-cover-diff] per change: * chains PASS; *' ./scripts/flow-checks/test-tests-cover-diff.py
    check tree undeclared-test-files target/gate-logs/gate-arch-undeclared-test-files.log '[undeclared-test-files] generated: * cases PASS' ./scripts/flow-checks/test-undeclared-test-files.py
    check script select-tests-nextest-line target/gate-logs/gate-arch-select-tests-nextest-line.log 'test-select-tests-nextest-line: 0 failure(s)' ./scripts/test-select-tests-nextest-line.py
    check tree gate-extra-nextest target/gate-logs/gate-arch-gate-extra-nextest.log 'ok' env "BASE=${MODEL_CHECK_BASE:-main}" python3 scripts/test-gate-extra-nextest.py
    check script gate-integrate-attestations target/gate-logs/gate-arch-gate-integrate-attestations.log '[gate-integrate-attestations] PASS: *' ./scripts/test-gate-integrate-attestations.py
    # nextest gives each test its own process, so only this check sees a test that leaves state behind.
    check tree merged-binaries-one-process target/gate-logs/gate-arch-merged-binaries-one-process.log 'GREEN' ./scripts/test-merged-binaries-one-process.py --draws 1
    # Runs for every diff: it tests the recipe that tests the program behind the list of changed paths.
    check tree cargo-free-checks-recipe target/gate-logs/gate-arch-cargo-free-checks-recipe.log 'test-cargo-free-checks: 0 failure(s)' ./scripts/python311 scripts/test-cargo-free-checks.py
    # Too slow for every gate: left out when the list of changed paths names only others than those that start with the
    # pattern `paths`. An empty list proves nothing, so it leaves out no check.
    if_changed() {
        local paths=$1 changed
        shift
        changed=$(python3 scripts/select-tests.py --changed-paths "${MODEL_CHECK_BASE:-main}") || return
        if [ -z "$changed" ] || grep -qE "^($paths)" <<<"$changed"; then "$@"; else echo "SKIP: the diff touches no path of $paths"; fi
    }
    check tree known-reds-mutants target/gate-logs/gate-arch-known-reds-mutants.log '[known-reds-mutants] PASS: *|SKIP: *' \
        if_changed 'scripts/(keystone-known-reds|known[-_]reds|test-known-reds)' ./scripts/test-known-reds-mutants.py
    check tree known-reds-draw-floor target/gate-logs/gate-arch-known-reds-draw-floor.log '[draw-floor] PASS: *|SKIP: *' \
        if_changed 'scripts/(keystone-known-reds|known[-_]reds|test-known-reds)' env RUNS=0 python3 ./scripts/test-known-reds-draw-floor.py
    check tree test-input-key target/gate-logs/gate-arch-test-input-key.log '0 of * tests failed|SKIP: *' \
        if_changed 'scripts/(test-|fixtures/)?test-input-key|rust-toolchain' {{UV_RUN}} --with hypothesis python scripts/test-test-input-key.py
    check tree architecture_rules target/gate-logs/gate-arch.log 'Summary [*' cargo nextest run {{CANON}} --test architecture_rules --no-tests=fail
    run_checks "red checks"

# Tier 1 pre-commit gate: gate-integrity lints, defensive-code ratchet, typecheck.
# The justfile guard runs FIRST and costs ~10ms: a never-fail recipe invalidates
# every later verdict in this file, so it is checked before anything trusts one.
# MEASURED (2026-08-15): the whole warm tier = 64s end-to-end (gate-compile 12s,
# ratchet ~5s, check-frontend-wasm 2s, the rest worker). The FIRST run after a
# rebase compiles every test target and costs minutes — the one-off both wasm
# checks pay too.
# A keystone smoke was CUT from this tier: even PROPTEST_CASES=2 takes ~4.5min
# because proptest unconditionally replays the persisted regression seeds and
# each case pays full composed-SUT boot — it belongs in `just prepush` (Tier 2).
precommit:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "== Tier 1 [1/7]: justfile pipefail guard =="
    ./scripts/check-justfile-pipefail.sh
    ./scripts/check-unix-cfg.sh
    echo "== Tier 1 [2/7]: defensive-code ratchet =="
    ./scripts/defensive-ratchet.sh
    echo "== Tier 1 [3/7]: duration-assertion ratchet =="
    ./scripts/check-timing-assertions.sh
    ./scripts/check-timing-gate-verdict.sh
    echo "== Tier 1 [4/7]: workspace typecheck incl. every test target =="
    just gate-compile
    echo "== Tier 1 [5/7]: browser-target typecheck =="
    just check-frontend-wasm
    echo "== Tier 1 [6/7]: out-of-workspace browser frontend =="
    just check-dioxus-web-wasm
    echo "== Tier 1 [7/7]: out-of-workspace worker =="
    just check-worker-wasm
    echo "== Tier 1 PASS =="

# Tier 2 pre-push gate: architecture rules, then the full keystone at default
# PROPTEST_CASES=16 (includes the persisted regression seeds in
# tests/general_e2e_composed_pbt.proptest-regressions). The two cheap checks run
# FIRST — architecture 40s, browser-target 2s warm, against the keystone's 5min —
# so a structural or browser-target red fails fast.
# MEASURED (2026-07-07): green keystone ~5min quiet; a RED run that shrinks ~15min.
prepush:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    echo "== Tier 2 [1/5]: cargo-free checks =="
    just cargo-free-checks
    echo "== Tier 2 [2/5]: architecture rules =="
    just gate-arch
    echo "== Tier 2 [3/5]: browser-target typecheck =="
    just check-frontend-wasm
    echo "== Tier 2 [4/5]: out-of-workspace browser frontend =="
    just check-dioxus-web-wasm
    echo "== Tier 2 [5/5]: full keystone (PROPTEST_CASES=16) =="
    PROPTEST_CASES=16 cargo test \
        {{CANON}} --test integration general_e2e_composed_pbt:: \
        2>&1 | tee target/gate-logs/prepush-keystone.log
    echo "== Tier 2 PASS =="

# Details (D-gate-windowed.a): WINDOWED_GATE_JOBS units at a time (default
# min(4, cores/4)), each `--test-threads=1`, killed and marked HUNG after
# WINDOWED_GATE_TIMEOUT seconds (default 900). Reds whose signatures are all
# registered (docs/Testing/WindowedKnownReds.md, via keystone-known-reds.sh) are
# pass-with-note; any other red or HUNG fails. Logs: target/gate-logs/windowed/.
# Windowed GPUI gate: each holon-gpui test binary (each module of `main`) alone, in parallel.
windowed-gate:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs/windowed
    # No `frontends/gpui/tests/*` test asserts a duration; the composed loop
    # inherits `inv-settle-budget` only, so this gate measures rather than
    # judges. Its paint waits still go red on a heavily loaded host, so
    # scripts/gate-integrate.sh runs it under the quiet hold.
    export HOLON_PBT_TIMING=${HOLON_PBT_TIMING-measure}
    tree="$(jj log -r @ --no-graph -T commit_id)"
    [ -n "$tree" ] || { echo "windowed-gate: jj gave no commit id for @" >&2; exit 1; }
    L=target/gate-logs/windowed-gate.log
    echo "HOLON_PBT_TIMING=$HOLON_PBT_TIMING" | tee "$L"
    ./scripts/python311 scripts/windowed-gate.py --features {{CANON_FEATURES}} \
        --log-dir target/gate-logs/windowed --tree "$tree" 2>&1 | tee -a "$L"
    # The per-binary logs hold the oracle output; the summary log does not.
    if [ "$HOLON_PBT_TIMING" = measure ]; then
        cat target/gate-logs/windowed/*.log >> "$L"
        ./scripts/assert-measure-mode.sh "$L"
    fi

# The timing half of the landing gate: everything whose own assertion is a
# duration, and nothing else. It runs under the quiet hold, as do the steps of
# `QUIET_TRACK` in scripts/gate-integrate.sh.
#
# `--profile timing` and the recipes that `TIMING_OWNERS` names besides this
# one are complementary halves of the timing set (scripts/timing-split.py). `keystone-smoke`
# is the rung of the 200ms interaction→projection-visible SLO over generated
# transitions. A hand-authored subset cannot be that rung: its corpus misses
# budgeted kinds, `SharePage` among them, while the generated keystone draws
# from the whole alphabet.
timing-gate:
    #!/usr/bin/env bash
    # pipefail so a `tee`'d failure cannot report success (see `hand-authored`).
    set -euo pipefail
    mkdir -p target/gate-logs
    # This recipe TAKES the machine-wide quiet hold, it does not expect a caller
    # to hold it: `flow job run --quiet-hold` only DECLARES one (it skips the
    # load cap), and a declared hold does not stop the next job from taking the
    # empty hold and lowering this tree. Taking it here makes every caller
    # clean: the land gate, a lane and a bare `just timing-gate`.
    SLOT=~/.claude/skills/orchestrator/scripts/with-build-slot.sh
    "{{justfile_directory()}}/scripts/quiet-wait.sh" "$SLOT" $$
    export HOLON_BUILD_QUIET_HOLDER=$$
    trap "bash $SLOT --quiet-release $$" EXIT
    # The mode of every step below. Every duration budget measures until build
    # and test are stable; `enforce` here makes this gate judge them again.
    export HOLON_PBT_TIMING=measure
    # Taking the hold LOWERS the other builds, it does not finish their in-flight
    # work, so the latency rung's own contention probe can refuse to score right
    # after it. Wait for that probe — the rung's own measure of "quiet enough",
    # not a load cap of this recipe's invention — bounded, and then judge
    # anyway: a timed-out wait yields no verdict, never a fabricated green.
    P=target/gate-logs/timing-gate-settle.log
    limit=${TIMING_SETTLE_LIMIT_S:-600}
    deadline=$(( $(date +%s) + limit ))
    round=0
    while :; do
        round=$(( round + 1 ))
        just latency-slo-gate a_slowed_pipeline_fails_the_drain_test > "$P" 2>&1 || true
        # No contention line is a valid probe state (an admitted host prints
        # none); it is named below. Any other grep failure stops the gate.
        grc=0; lines="$(grep -oE 'mean boot matview_ddl [0-9.]+ms[^.]*' "$P")" || grc=$?
        case $grc in
            0) probe="$(tail -1 <<<"$lines")" ;;
            1) probe= ;;
            *) echo "timing-gate settle: grep on $P failed (exit $grc)"; exit "$grc" ;;
        esac
        if grep -q 'host admitted' "$P"; then
            echo "timing-gate settle: round $round: ${probe:-probe line absent} — judging"
            break
        fi
        if [ -z "$probe" ]; then
            echo "timing-gate settle: round $round: the probe round printed neither an admission nor a contention value — the probe itself is broken, and waiting cannot fix it; judging now (see $P)"
            break
        fi
        if [ "$(date +%s)" -ge "$deadline" ]; then
            echo "timing-gate settle: round $round: ${probe:-probe line absent} — ${limit}s bound reached; judging anyway, so a busy host yields NO VERDICT rather than a wait without end"
            break
        fi
        echo "timing-gate settle: round $round: ${probe:-probe line absent} — too busy, waiting"
        sleep "${GATE_STEP_POLL_S:-30}"
    done
    # The steps are independent and the verdict is one; the runner is a script
    # so planted steps can pin it (scripts/check-timing-gate-verdict.sh).
    bash scripts/timing-gate-steps.sh \
      "latency SLO (D50.a)" \
        'just latency-slo-gate' \
      "org deep-text wall-clock budgets" \
        'just org-deep-text-timing' \
      "the timing-critical nextest profile" \
        'L=target/gate-logs/timing-profile.log
         # Exit 4 means the default-filter selects nothing: scripts/timing-split.py resolve names the row.
         cargo nextest run {{CANON}} --profile timing --no-fail-fast --no-tests=fail 2>&1 | tee "$L"' \
      "keystone smoke, latency rung" \
        'K=target/gate-logs/timing-gate-keystone.log
         just keystone-smoke 2>&1 | tee "$K"
         # Which of the 129 budgeted kinds this rung actually judged. One random
         # draw cannot touch them all, so a single run WARNS and lists what it
         # missed; the hard red lives over the accumulated window.
         /usr/bin/python3 scripts/timing-split.py coverage "$K"'

# Builds every binary `timing-gate` runs, with the same cargo shapes, so the
# quiet hold times tests and never a compile. Keep in step with `timing-gate`.
timing-gate-build:
    cargo nextest run {{CANON}} --no-run --no-tests=fail
    cargo test {{CANON}} --no-run
    cargo test {{CANON}} --test deep_authored_text_never_aborts --no-run

# The wide nextest sweep at whatever load the lanes produce: the exact
# complement of the timing group. JUnit is on, so every run feeds the
# duration ledger the caps are derived from.
load-tolerant-nextest *FLAGS:
    #!/usr/bin/env bash
    # pipefail so a `tee`'d failure cannot report success (see `hand-authored`).
    set -euo pipefail
    mkdir -p target/gate-logs
    export HOLON_PBT_TIMING=${HOLON_PBT_TIMING-measure}
    L=target/gate-logs/load-tolerant-nextest.log
    echo "HOLON_PBT_TIMING=$HOLON_PBT_TIMING" | tee "$L"
    # The ledger's `p95_low` filter is the hang detector, and it can only work
    # on an honest load stamp, so the load is SAMPLED across the run rather than
    # read once at the end.
    LOAD_START=$(sysctl -n vm.loadavg | awk '{print $2}')
    ( while :; do sysctl -n vm.loadavg | awk '{print $2}'; sleep 30; done ) \
        > target/gate-logs/load-tolerant-load.txt & SAMPLER=$!
    MARK=$(mktemp)
    trap 'kill $SAMPLER 2>/dev/null || true; rm -f "$MARK"' EXIT
    rc=0
    cargo nextest run {{CANON}} --profile load-tolerant --no-fail-fast --no-tests=fail {{FLAGS}} \
        2>&1 | tee -a "$L" || rc=$?
    kill $SAMPLER 2>/dev/null || true
    ./scripts/check-target-leftovers.sh "$MARK" 2>&1 | tee -a "$L" || rc=1
    LOAD_MAX=$(sort -g target/gate-logs/load-tolerant-load.txt | tail -1)
    echo "load over the run: start=$LOAD_START max=$LOAD_MAX" | tee -a "$L"
    # Record BEFORE resolve: the JUnit is the calibration data the caps are
    # derived from, and losing it to a later step's failure wastes the whole run.
    /usr/bin/python3 scripts/timing-split.py record target/nextest/load-tolerant/junit.xml \
        "$LOAD_START" "$LOAD_MAX" 2>&1 | tee -a "$L"
    # The binaries are built now, so this is the cheap place to ask nextest what
    # each generated filter actually selects — a cap row that selects nothing is
    # a cap that silently does not exist. It gets THIS run's feature set, since
    # the workspace does not build under `--all-features`.
    /usr/bin/python3 scripts/timing-split.py resolve {{CANON}} 2>&1 | tee -a "$L"
    if [ "$HOLON_PBT_TIMING" = measure ]; then ./scripts/assert-measure-mode.sh "$L"; fi
    exit $rc

# The composed landing gate: what a lane runs before reporting done and what the
# orchestrator runs before weaving. One recipe name, so it survives being passed
# through `parallel ... -- <cmd>` (which sheds a quote layer, so no gate string
# may carry parens or nested quotes).
landing-gate:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p target/gate-logs
    echo "== landing [1/17]: fmt =="
    cargo fmt --all -- --check
    echo "== landing [1b/17]: licences and advisories (cargo-deny) =="
    just deny
    echo "== landing [2/17]: typecheck incl. every test target =="
    just gate-compile
    echo "== landing [3/17]: typecheck of the release feature set =="
    just check-release-shape
    echo "== landing [4/17]: browser-target typecheck =="
    just check-frontend-wasm
    echo "== landing [5/17]: out-of-workspace browser frontend =="
    just check-dioxus-web-wasm
    echo "== landing [6/17]: out-of-workspace wasi worker =="
    just check-worker-wasm
    echo "== landing [7/17]: architecture rules =="
    just gate-arch
    echo "== landing [8/17]: @c4 structure matches the committed baseline =="
    just arch-validate 2>&1 | tee target/gate-logs/landing-arch-validate.log
    echo "== landing [9/17]: cargo-free checks, feature map included =="
    just cargo-free-checks
    echo "== landing [10/17]: architecture lints (archlint) =="
    just analyze-arch 2>&1 | tee target/gate-logs/landing-analyze-arch.log
    echo "== landing [11/17]: loro consolidator suite =="
    just loro-suite
    # Steps 12-14 MEASURE latency and judge nothing about it. The gate script
    # runs 12 and 13 at any load and 14 under the quiet hold, because the
    # windowed paint waits go red on a loaded host.
    echo "== landing [12/17]: hand-authored regressions (latency measured) =="
    GATE=landing bash scripts/gate-integrate-steps.sh hand-authored
    echo "== landing [13/17]: projector-lag lock =="
    just projector-lag-lock
    echo "== landing [14/17]: windowed GPUI tests (latency measured) =="
    just windowed-gate
    echo "== landing [15/17]: guest wasm artifacts match their source =="
    just guests-verify
    # Runs under the quiet hold, as do the steps of `QUIET_TRACK` in
    # scripts/gate-integrate.sh: it holds `keystone-smoke`, the SLO gate, the
    # deep-text budgets and the timing profile.
    echo "== landing [16/17]: timing-critical tests and the latency rung =="
    just timing-gate
    echo "== landing [17/17]: target-gc (D85.c, this lane's own target/ only) =="
    just target-gc || echo "target-gc: non-fatal (busy or nothing to reclaim), see above"
    echo "== landing gate PASS =="

# --- Observability ----------------------------------------------------------
# Run records are emitted by every keystone/GPUI PBT run as a side effect (see
# crates/holon-integration-tests/src/pbt/run_result.rs) into
# .observability/runs/*.result.json. These recipes convert them to canonical
# YAML and publish to the GitHub `observability` release (indefinite retention,
# CORS-open for the Pages report). Local runs are a first-class source — see
# docs/Proposals/observability-report.md.

# Convert local .result.json -> canonical .yaml + rebuild the cumulative
# runs.json index. Idempotent; reads only, writes under .observability/.
obs-collect:
    python3 scripts/holon_obs.py collect

# Collect, then upload runs.json (--clobber) and any new runs/<id>.yaml to the
# GitHub `observability` release via `gh`. Pure upload — runs NO tests.
obs-push:
    python3 scripts/holon_obs.py push

# Serve .observability/ over HTTP so the report can be opened locally (browsers
# block file:// fetch of the JSON data).
obs-serve port='8000':
    python3 scripts/holon_obs.py serve --port {{port}}

# Run the GPUI Gherkin replay with offscreen PIXEL capture (macOS only — the
# Metal headless renderer; on Linux no renderer exists and frames are skipped).
# Writes a frame sequence + events.jsonl into
# .observability/captures/<stamp>-gherkin/, refreshes runs.json + captures.json,
# then serves the report so the flipbook is immediately viewable at
# http://127.0.0.1:8000/observability/report/.
gherkin-replay-capture feature='frontends/gpui/tests/features/ordinary_block_interaction.feature':
    #!/usr/bin/env bash
    set -euo pipefail
    stamp="$(date -u +%Y%m%dT%H%M%SZ)"
    dir=".observability/captures/${stamp}-gherkin"
    mkdir -p "$dir"
    echo "capturing frames to $dir"
    HOLON_CAPTURE_DIR="$dir" GHERKIN_FEATURE="$(pwd)/{{feature}}" \
        cargo test {{CANON}} --test gpui_gherkin_replay -- --test-threads=1
    just obs-collect
    echo "frames: $dir"
