#!/usr/bin/env python3
"""Parse target="holon_latency" tracing events into per-action latency tables.

The instrumentation (workstream W3) emits one greppable event per pipeline
stage, all under the `holon_latency` tracing target:

  stage=dispatch      action=<op>  block=<id>            ms=<dispatch->op-applied>
  stage=projection    ops=<n> blocks=<n> snapshot_ms=<n> ms=<full projection pass>
  stage=rows            source=<matview> rows=<n> seq=<n>  ms=<CDC batch apply>
  stage=e2e             action=<op> block=<id> source=<m>  ms=<dispatch->row visible (PROD)>
  stage=action_total    action=<kind>                      total_ms=<action->visible rows>
  stage=boot_feed_progress  present=<n> expected=<n>        (feed-convergence heartbeat; NO ms)

`action_total` is the end-to-end wall time of one UI action driven through the
REAL pipeline (dispatch -> Loro commit -> LoroProjection resample -> Turso/matview
CDC -> reactive row batch applied), measured by the headless composed harness.
It excludes only final GPU paint.

Usage:
    python3 scripts/measure_latency.py <logfile>
    <something> | python3 scripts/measure_latency.py -
    python3 scripts/measure_latency.py <logfile> --fail-over-p95 2000   # CI gate (exit 1 if worst action p95 > 2000ms)
    python3 scripts/measure_latency.py <logfile> --ratchet docs/Testing/latency-ceilings.txt

`--ratchet` is the per-rung RATCHET GATE. Unlike `--fail-over-p95` (one global
threshold over the harness-only `action_total` stage), it judges the PROD
`stage=e2e` measurement — interaction -> projection-visible, the exact quantity
the `holon_oracles` latency-slo oracle judges — separately per action, against
per-action ceilings from a checked-in file. Every action named in the ceilings
file MUST produce at least `--min-samples` samples, so a run that silently
stopped measuring fails instead of passing vacuously.

`--max-contention-ms` is a VALIDITY PRECONDITION, not a rung. A machine busy
enough moves wall-clock latency far more than any code change does: measured
over 12 runs of the same corpus on unmodified code, `total.p50.SplitBlock`
tracks the mean boot `matview_ddl` duration with Spearman +0.94 across a 19x
span of that covariate, and at the top of the range even `NavigateFocus` — flat
everywhere else — breached its ceiling. Judging such a run answers a question
about the host, not the tree, so it exits 3 (INVALID) with no rung scored,
which is distinct from exit 1 (a rung is genuinely over its ceiling). It is OFF
unless asked for: the threshold is machine-local, so a caller on a different
host must pick its own or leave it at 0.

The covariate is production boot DDL, so a change that adds matviews or slows
DDL raises it too, and such a change turns the gate INVALID rather than red.
Exit 3 is non-zero everywhere, so that direction fails safe — but it does mean
an INVALID run is a reason to look at the tree, not only at the host.
"""
import re
import sys
from collections import defaultdict

FIELD = re.compile(r'(\w+)=(?:"([^"]*)"|(\S+))')
ANSI = re.compile(r'\x1b\[[0-9;]*m')
# Two line forms, one rung per line; `#` comments and blank lines ignored:
#
#   <stage>.<stat>.<action> = 1130     a GATED rung — over its ceiling fails
#   report.<stage>.<stat>.<action>     a REPORT-ONLY rung — printed, never fails
#
# Deliberately not TOML/JSON: the file is a reviewed ratchet artifact whose
# per-line rationale comments are the point, and the repo's python is 3.9 (no
# stdlib tomllib).
#
# `<stat>` is p50 or p95, and the distinction is load-bearing. `pct()`
# interpolates, so at small n the p95 is dominated by the largest sample: at
# n=12 it is 0.55*v[10] + 0.45*v[11], i.e. the max carries ~45% of the statistic
# and ONE slow sample moves it. Every rung this repo gates is therefore a p50.
# p95 remains accepted by the parser and is printed in the tables above the
# gate, but no p95 rung is currently gated — see docs/Testing/latency-ceilings.txt.
#
# The report-only form exists because a rung can be worth WATCHING before it is
# stable enough to gate. Naming it here keeps it visible in every run instead of
# quietly dropping off the report when it is ungated.
CEILING_LINE = re.compile(
    r'^\s*(e2e|total)\.(p50|p95)\.([A-Za-z_][\w]*)\s*=\s*([0-9]+(?:\.[0-9]+)?)\s*$')
REPORT_LINE = re.compile(r'^\s*report\.(e2e|total)\.(p50|p95)\.([A-Za-z_][\w]*)\s*$')


# The e2e action of each editor interaction root, as a fmt line's span
# context names it (`interaction.key{key="text" ...}:`). The json format is not
# parsed (see `parse`).
KEY_ROOTS = {
    "cell_edit": re.compile(r'interaction\.cell_edit'),
    "set_field": re.compile(r'interaction\.key\{[^}]*\bkey="?text\b'),
    "split_block": re.compile(r'interaction\.key\{[^}]*\bkey="?split_block\b'),
}
KEY_ACTIONS = ("set_field", "split_block", "cell_edit")


def parse(line):
    line = ANSI.sub("", line)
    if "holon_latency" not in line or "stage=" not in line:
        return None
    fields = {}
    for key, quoted, bare in FIELD.findall(line):
        fields[key] = quoted if quoted != "" or bare == "" else bare
    return fields if "stage" in fields else None


def pct(sorted_vals, p):
    if not sorted_vals:
        return 0.0
    k = (len(sorted_vals) - 1) * (p / 100.0)
    lo = int(k)
    hi = min(lo + 1, len(sorted_vals) - 1)
    return sorted_vals[lo] + (sorted_vals[hi] - sorted_vals[lo]) * (k - lo)


def stats(vals):
    s = sorted(vals)
    return (len(s), pct(s, 50), pct(s, 95), max(s) if s else 0.0,
            sum(s) / len(s) if s else 0.0)


def num(fields, key):
    try:
        return float(fields[key])
    except (KeyError, ValueError):
        return None


# Boot DDL against a contended SQLite/Turso layer is the cheapest available
# proxy for how much the host was fighting this run.
CONTENTION_STAGE = "matview_ddl"


def contention_ms(misc_by_stage):
    """Mean `matview_ddl` duration, or None when the run emitted none."""
    vals = misc_by_stage.get(CONTENTION_STAGE)
    return sum(vals) / len(vals) if vals else None


def read_ceilings(path):
    """Parse the ratchet file into ({(stage, stat, action): ceiling_ms}, [rungs]).

    `stage` is `e2e` (the prod interaction->projection-visible correlator) or
    `total` (the harness's `action_total`, keyed by transition name). `stat` is
    `p50` or `p95`. The second return value lists the REPORT-ONLY rungs, which
    are measured and printed but can never fail the gate.

    Fails loudly on a malformed line rather than skipping it: a typo'd rung
    name that silently vanished from the gate would make the gate pass
    vacuously, which is the one failure mode a ratchet must not have.
    """
    ceilings = {}
    report_only = []
    with open(path) as fh:
        for lineno, raw in enumerate(fh, 1):
            line = raw.split("#", 1)[0]
            if not line.strip():
                continue
            r = REPORT_LINE.match(line)
            if r:
                report_only.append((r.group(1), r.group(2), r.group(3)))
                continue
            m = CEILING_LINE.match(line)
            if not m:
                raise SystemExit(
                    f"{path}:{lineno}: malformed ceiling line {raw.rstrip()!r} "
                    f"(expected `<e2e|total>.<p50|p95>.<action> = ms` or "
                    f"`report.<e2e|total>.<p50|p95>.<action>`)")
            ceilings[(m.group(1), m.group(2), m.group(3))] = float(m.group(4))
    # Report-only rungs deliberately do not count: a file listing nothing BUT
    # observations gates nothing, and must say so rather than exit 0.
    if not ceilings:
        raise SystemExit(f"{path}: no gated ceilings defined - the gate would pass vacuously")
    return ceilings, report_only


def ratchet_gate(ceilings, report_only, by_stage, min_samples):
    """Judge each gated rung's statistic against its ratchet ceiling.

    Report-only rungs are measured and printed in the same table but cannot
    affect the verdict. Returns True when every GATED rung is within budget AND
    met its sample floor.
    """
    print("\n" + "=" * 72)
    print(f"LATENCY RATCHET GATE  (per-rung statistic, min {min_samples} samples/rung)")
    print("=" * 72)
    print(f"{'rung':<32}{'n':>5}{'value':>9}{'ceiling':>10}{'headroom':>10}  verdict")
    print("-" * 72)
    ok = True
    for stage, stat, action in sorted(ceilings):
        ceiling = ceilings[(stage, stat, action)]
        rung = f"{stage}.{stat}.{action}"
        vals = by_stage[stage].get(action, [])
        n, p50, p95, _, _ = stats(vals)
        if n < min_samples:
            ok = False
            print(f"{rung:<32}{n:>5}{'-':>9}{ceiling:>10.0f}{'-':>10}  "
                  f"FAIL (need >= {min_samples} samples)")
            continue
        value = p50 if stat == "p50" else p95
        headroom = ceiling - value
        verdict = "ok" if value <= ceiling else "FAIL (over ceiling)"
        if value > ceiling:
            ok = False
        print(f"{rung:<32}{n:>5}{value:>9.1f}{ceiling:>10.0f}"
              f"{headroom:>+10.1f}  {verdict}")

    for stage, stat, action in sorted(report_only):
        rung = f"{stage}.{stat}.{action}"
        n, p50, p95, _, _ = stats(by_stage[stage].get(action, []))
        value = p50 if stat == "p50" else p95
        shown = f"{value:>9.1f}" if n else f"{'-':>9}"
        print(f"{rung:<32}{n:>5}{shown}{'-':>10}{'-':>10}  report-only (not gated)")
    return ok


def main():
    args = sys.argv[1:]
    fail_over_p95 = None
    if "--fail-over-p95" in args:
        i = args.index("--fail-over-p95")
        fail_over_p95 = float(args[i + 1])
        del args[i:i + 2]
    ratchet = None
    if "--ratchet" in args:
        i = args.index("--ratchet")
        ratchet, ratchet_report_only = read_ceilings(args[i + 1])
        del args[i:i + 2]
    min_samples = 5
    if "--min-samples" in args:
        i = args.index("--min-samples")
        min_samples = int(args[i + 1])
        del args[i:i + 2]
    # Opt-in: any threshold is calibrated on one machine, so callers name their
    # own rather than inheriting another host's number.
    max_contention = 0.0
    if "--max-contention-ms" in args:
        i = args.index("--max-contention-ms")
        max_contention = float(args[i + 1])
        del args[i:i + 2]
    if len(args) != 1:
        print(__doc__)
        sys.exit(2)
    src = sys.stdin if args[0] == "-" else open(args[0])

    total_by_action = defaultdict(list)
    e2e_by_action = defaultdict(list)
    # `origin="facade"` samples: an operation driven through
    # HolonService::execute_operation (the agent/MCP session facade). Its clock
    # opens ABOVE the frontend dispatch seam, so it measures a shorter span than
    # a UI interaction and is reported on its own line, never pooled into the
    # e2e table the ratchet gate scores (Martin's ruling D119.a, 2026-09-12).
    facade_by_action = defaultdict(list)
    # An `e2e` event with no `origin` predates the field or lost it. Counted and
    # disclosed rather than silently filed as UI.
    originless_e2e = 0
    dispatch_by_action = defaultdict(list)
    proj_ms, proj_snap, proj_blocks = [], [], []
    # mode=full|incremental counts, and per-reason breakdown of the full passes.
    # `reason` is a new field (Inc 0 of the reseed-latency workstream); logs from
    # before it landed have no `reason`, bucketed as "unlabeled" for back-compat.
    proj_mode_counts = defaultdict(int)
    full_reason_counts = defaultdict(int)
    rows_ms, rows_n = [], []
    # Boot ingest (and any other unrecognized stage): bucket generically by stage
    # name so new instrumentation surfaces without a script edit. `feed_timeouts`
    # counts feed barriers that hit their ceiling (caught_up=false) — i.e. how
    # much of the 2s per-file / 30s convergence budget actually binds.
    misc_by_stage = defaultdict(list)
    feed_timeouts = defaultdict(int)
    # boot_feed_progress is a convergence heartbeat with present/expected counts
    # and NO `ms` field, so the generic ms-bucket above silently drops it. Track
    # it explicitly: how many heartbeats fired and the furthest progress reached.
    feed_progress_ticks = 0
    feed_progress_max = (0, 0)  # (present, expected) at the furthest tick

    roots_seen = set()
    # Stages other than dispatch and e2e, per key action whose root the line's
    # span context names: (action, stage) -> ms.
    key_stage_ms = defaultdict(list)
    for line in src:
        plain = ANSI.sub("", line)
        context = plain.split(" holon_latency:", 1)[0]
        roots = [a for a, root in KEY_ROOTS.items() if root.search(context)]
        roots_seen.update(roots)
        f = parse(line)
        if not f:
            continue
        stage = f["stage"]
        if len(roots) == 1 and stage not in ("dispatch", "e2e"):
            v = num(f, "ms")
            if v is not None:
                key_stage_ms[(roots[0], stage)].append(v)
        if stage == "action_total":
            v = num(f, "total_ms")
            if v is not None:
                total_by_action[f.get("action", "?")].append(v)
        elif stage == "e2e":
            v = num(f, "ms")
            if v is not None:
                origin = f.get("origin")
                if origin == "facade":
                    facade_by_action[f.get("action", "?")].append(v)
                elif origin == "ui":
                    e2e_by_action[f.get("action", "?")].append(v)
                else:
                    originless_e2e += 1
        elif stage == "dispatch":
            v = num(f, "ms")
            if v is not None:
                dispatch_by_action[f.get("action", "?")].append(v)
        elif stage == "projection":
            mode = f.get("mode", "?")
            proj_mode_counts[mode] += 1
            if mode == "full":
                full_reason_counts[f.get("reason", "unlabeled")] += 1
            for lst, k in ((proj_ms, "ms"), (proj_snap, "snapshot_ms"),
                           (proj_blocks, "blocks")):
                v = num(f, k)
                if v is not None:
                    lst.append(v)
        elif stage == "rows":
            for lst, k in ((rows_ms, "ms"), (rows_n, "rows")):
                v = num(f, k)
                if v is not None:
                    lst.append(v)
        elif stage == "boot_feed_progress":
            feed_progress_ticks += 1
            present, expected = num(f, "present"), num(f, "expected")
            if present is not None and present >= feed_progress_max[0]:
                feed_progress_max = (present, expected or feed_progress_max[1])
        else:
            # Generic bucket — boot_parse / boot_write / boot_feed_wait /
            # boot_place_wait / boot_file / boot_ingest_total / boot_feed_converge
            # and any future stage.
            v = num(f, "ms")
            if v is not None:
                misc_by_stage[stage].append(v)
            if f.get("caught_up") == "false":
                feed_timeouts[stage] += 1

    def table(title, by_key, unit="ms"):
        print(f"\n== {title} ==")
        print(f"{'action':<22}{'n':>6}{'p50':>9}{'p95':>9}{'max':>9}{'mean':>9}  ({unit})")
        print("-" * 72)
        for k in sorted(by_key, key=lambda x: -sum(by_key[x])):
            n, p50, p95, mx, mean = stats(by_key[k])
            print(f"{k:<22}{n:>6}{p50:>9.1f}{p95:>9.1f}{mx:>9.1f}{mean:>9.1f}")

    print("=" * 72)
    print("HOLON UI ACTION LATENCY  (headless composed pipeline; excludes GPU paint)")
    print("=" * 72)

    if total_by_action:
        table("END-TO-END  action -> visible rows  (stage=action_total)", total_by_action)
    else:
        print("\n(no stage=action_total events - was RUST_LOG=holon_latency=debug set?)")

    if e2e_by_action:
        table("PROD END-TO-END  interaction -> visible  (stage=e2e, origin=ui)",
              e2e_by_action)

    if facade_by_action:
        table("FACADE  agent/MCP op -> visible  (stage=e2e, origin=facade)",
              facade_by_action)
        print("  NOTE: facade samples start inside HolonService::execute_operation, "
              "above the\n  frontend dispatch seam. They are NOT comparable to the "
              "UI table above and are\n  never pooled with it (D119.a).")

    if originless_e2e:
        print(f"\nWARNING: {originless_e2e} stage=e2e event(s) carried no `origin` "
              f"field and were\nSCORED NOWHERE. Either the log predates the field or "
              f"an emitter lost it.")

    if dispatch_by_action:
        table("DISPATCH stage  action -> op applied  (stage=dispatch)", dispatch_by_action)

    print("\n== KEY EVENT STAGES  (ui origin) ==")
    print(f"{'action':<14}{'stage':<10}{'n':>6}{'p50':>9}{'p95':>9}  (ms)")
    print("-" * 72)
    for action in KEY_ACTIONS:
        rows = [("dispatch", dispatch_by_action.get(action))]
        rows += [(stage, ms) for (a, stage), ms in sorted(key_stage_ms.items()) if a == action]
        rows.append(("e2e", e2e_by_action.get(action)))
        for stage, ms in rows:
            if ms:
                n, p50, p95, _, _ = stats(ms)
                print(f"{action:<14}{stage:<10}{n:>6}{p50:>9.1f}{p95:>9.1f}")
    unclosed = [a for a in KEY_ACTIONS if a in roots_seen and not e2e_by_action.get(a)]
    for action in unclosed:
        print(f"RUN INVALID: `{action}` key events are in the capture but no "
              f"stage=e2e sample of them: the capture lacks the otlp layer "
              f"(HOLON_LOG=...,otlp) the e2e close rides on, or holon_latency is "
              f"held at warn (HOLON_LATENCY_SLO=1).", file=sys.stderr)

    print("\n== PIPELINE STAGE COST (global, all actions) ==")
    print(f"{'stage':<28}{'n':>6}{'p50':>9}{'p95':>9}{'max':>9}{'mean':>9}  (ms)")
    print("-" * 72)
    for name, vals in (("projection (full pass)", proj_ms),
                       ("projection (snapshot only)", proj_snap),
                       ("rows (CDC batch apply)", rows_ms)):
        if vals:
            n, p50, p95, mx, mean = stats(vals)
            print(f"{name:<28}{n:>6}{p50:>9.1f}{p95:>9.1f}{mx:>9.1f}{mean:>9.1f}")

    if proj_mode_counts:
        full_n = proj_mode_counts.get("full", 0)
        incr_n = proj_mode_counts.get("incremental", 0)
        print("\n== PROJECTION MODE ATTRIBUTION ==")
        print(f"  incremental (O(changed) fast path): {incr_n}")
        print(f"  full (reseed walk):                 {full_n}")
        # Legitimate seeds vs the four reseed leaks vs sink-fail recovery.
        legit = {"coldboot"}
        leaks = {"empty_pending_moved_frontier", "unsettled", "orphan",
                 "oversized"}
        if full_reason_counts:
            print("  full-pass reasons:")
            for reason in sorted(full_reason_counts,
                                 key=lambda r: -full_reason_counts[r]):
                cnt = full_reason_counts[reason]
                tag = ("seed" if reason in legit else
                       "LEAK" if reason in leaks else
                       "recovery" if reason == "sink_fail" else "?")
                print(f"    {reason:<32}{cnt:>6}  [{tag}]")

    if misc_by_stage:
        print("\n== BOOT INGEST (stage=boot_*, per file unless noted) ==")
        print(f"{'stage':<28}{'n':>6}{'p50':>9}{'p95':>9}{'max':>9}{'mean':>9}  (ms)")
        print("-" * 72)
        for name in sorted(misc_by_stage, key=lambda x: -sum(misc_by_stage[x])):
            n, p50, p95, mx, mean = stats(misc_by_stage[name])
            print(f"{name:<28}{n:>6}{p50:>9.1f}{p95:>9.1f}{mx:>9.1f}{mean:>9.1f}")
        if feed_timeouts:
            for name, cnt in sorted(feed_timeouts.items()):
                print(f"  ! {name}: {cnt} occurrence(s) hit the feed ceiling "
                      f"(caught_up=false)")
        else:
            print("  (all feed barriers converged; caught_up=true everywhere)")

    if feed_progress_ticks:
        pres, exp = feed_progress_max
        print(f"\nfeed convergence: {feed_progress_ticks} progress heartbeat(s); "
              f"furthest {pres:.0f}/{exp:.0f} blocks present "
              f"(stage=boot_feed_progress — heartbeat, no per-tick ms)")

    if proj_blocks:
        print(f"\nprojection doc size: blocks p50={pct(sorted(proj_blocks),50):.0f} "
              f"max={max(proj_blocks):.0f}  (full-document DFS snapshot per commit)")
    if rows_n:
        print(f"rows per CDC batch:  p50={pct(sorted(rows_n),50):.0f} "
              f"max={max(rows_n):.0f}")

    if proj_ms and total_by_action:
        all_totals = [v for vs in total_by_action.values() for v in vs]
        tot_sum = sum(all_totals)
        proj_sum = sum(proj_ms)
        print(f"\nDOMINATOR: projection accounts for {proj_sum:.0f}ms across "
              f"{len(proj_ms)} passes vs {tot_sum:.0f}ms of end-to-end action wall "
              f"({100*proj_sum/tot_sum:.0f}% of total action time).")

    if unclosed:
        sys.exit(3)

    if max_contention > 0:
        c = contention_ms(misc_by_stage)
        if c is None:
            print(f"\nRUN INVALID: no stage={CONTENTION_STAGE} events, so the "
                  f"contention covariate is unmeasurable and no rung can be judged. "
                  f"Pass --max-contention-ms 0 to score anyway.", file=sys.stderr)
            sys.exit(3)
        if c > max_contention:
            print(f"\nRUN INVALID: {CONTENTION_STAGE} mean {c:.1f}ms exceeds the "
                  f"{max_contention:.1f}ms limit — the host was too busy for this "
                  f"run's latency to mean anything. No rung scored; re-run on a "
                  f"quiet machine.", file=sys.stderr)
            sys.exit(3)
        print(f"\ncontention: {CONTENTION_STAGE} mean {c:.1f}ms "
              f"(limit {max_contention:.1f}ms) — run admitted")

    if ratchet is not None:
        # UI-origin samples only: the ceilings were calibrated on whole
        # interactions, and a facade sample skips part of that span.
        by_stage = {"e2e": e2e_by_action, "total": total_by_action}
        if not ratchet_gate(ratchet, ratchet_report_only, by_stage, min_samples):
            print("\nLATENCY RATCHET GATE FAILED", file=sys.stderr)
            sys.exit(1)
        print("\nLATENCY RATCHET GATE PASSED")

    # CI gate: fail if any action's end-to-end p95 exceeds the threshold. The gate
    # is intentionally generous (the headless keystone runs small docs); it exists to
    # catch a gross latency regression, not to police micro-fluctuations.
    if fail_over_p95 is not None:
        if not total_by_action:
            print(f"\nLATENCY GATE: no stage=action_total events found - cannot "
                  f"evaluate p95 threshold. Was RUST_LOG=holon_latency=debug set?",
                  file=sys.stderr)
            sys.exit(3)
        worst_action, worst_p95 = None, -1.0
        for action, vals in total_by_action.items():
            _, _, p95, _, _ = stats(vals)
            if p95 > worst_p95:
                worst_action, worst_p95 = action, p95
        print(f"\nLATENCY GATE: worst end-to-end p95 = {worst_p95:.1f}ms "
              f"(action={worst_action!r}); threshold = {fail_over_p95:.1f}ms")
        if worst_p95 > fail_over_p95:
            print(f"LATENCY GATE FAILED: p95 {worst_p95:.1f}ms > {fail_over_p95:.1f}ms",
                  file=sys.stderr)
            sys.exit(1)
        print("LATENCY GATE PASSED")


if __name__ == "__main__":
    main()
