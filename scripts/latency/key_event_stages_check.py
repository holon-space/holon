#!/usr/bin/env python3
"""Property over seeded fmt captures: measure_latency.py's KEY EVENT STAGES
table has one row per stage and key action, with no row printed twice. A
dispatch or e2e row counts that action's lines by their `action` field, in any
span context; any other stage row counts the lines whose span context names
that action's root and no other key root. A capture with key events but no
e2e sample of an action exits 3 naming that action.

usage: key_event_stages_check.py [measure_latency.py]
"""
import pathlib
import random
import re
import subprocess
import sys
import tempfile

REPO = pathlib.Path(__file__).resolve().parent.parent.parent
SCRIPT = sys.argv[1] if len(sys.argv) > 1 else str(REPO / "scripts" / "measure_latency.py")
SEEDS = range(40)
ROOTS = {
    "cell_edit": 'interaction.cell_edit{block="block:b"}',
    "set_field": 'interaction.key{key="text" block="block:b"}:interaction.dispatch{block="block:b"}',
    "split_block": 'interaction.key{key="split_block" block="block:b"}:interaction.dispatch{block="block:b"}',
}
TS = "2026-11-28T03:17:31.170609Z  INFO "


def stage_line(ctx, stage, ms, extra=""):
    prefix = f"{ctx}:" if ctx else ""
    return (f"{TS}{prefix}loro.projection_pass{{mode=\"incremental\"}}: holon_latency: "
            f"holon_latency stage=\"{stage}\" {extra}ms={ms}\n")


def e2e_line(ctx, action, ms):
    prefix = f"{ctx}:" if ctx else ""
    return (f'{TS}{prefix}live_data.apply_batch{{source="block" seq=1}}: holon_latency: holon_latency '
            f'stage="e2e" action={action} block=block:b origin="ui" source="block" ms={ms} '
            f'in_flight=1 backlog=0 contended=false superseded_ms= quiet_batches_us= '
            f'delivery_batch=1 feed=1\n')


# Span contexts a stage line can carry besides its key root: none, a
# non-key interaction, and two key roots at once (counted for neither).
OTHER_CONTEXTS = (
    None,
    'interaction.navigate{block="block:b"}',
    f'{ROOTS["cell_edit"]}:{ROOTS["set_field"]}',
)


def dispatch_line(ctx, action, ms):
    prefix = f"{ctx}:" if ctx else ""
    return (f'{TS}{prefix}interaction.dispatch{{block="block:b"}}: holon_latency: '
            f'holon_latency stage="dispatch" action={action} ms={ms}\n')


def key_event_capture(seed):
    """A shuffled capture and the expected sample count per (action, stage).
    Every stage draws lines in the action's own root and in each of
    OTHER_CONTEXTS; a projection line also names a root in its message only.
    Actions in `unclosed` have key events but no e2e sample."""
    rng = random.Random(seed)
    expected = {}
    lines = []
    unclosed = {a for a in ROOTS if rng.random() < 0.25}

    def count(action, stage, n):
        if n:
            expected[(action, stage)] = expected.get((action, stage), 0) + n

    for action, ctx in ROOTS.items():
        for stage in ("projection", "rows"):
            n = rng.randint(0, 4)
            count(action, stage, n)
            lines += [stage_line(ctx, stage, rng.randint(1, 200)) for _ in range(n)]
        lines += [stage_line(rng.choice(OTHER_CONTEXTS), rng.choice(("projection", "rows")),
                             rng.randint(1, 200), f'reason="{ctx}" ')
                  for _ in range(rng.randint(0, 3))]
        n = rng.randint(1, 4)
        count(action, "dispatch", n)
        lines += [dispatch_line(rng.choice((ctx,) + OTHER_CONTEXTS), action, rng.randint(1, 50))
                  for _ in range(n)]
        if action not in unclosed:
            n = rng.randint(1, 6)
            count(action, "e2e", n)
            lines += [e2e_line(rng.choice((ctx,) + OTHER_CONTEXTS), action, rng.randint(1, 300))
                      for _ in range(n)]
    lines += [stage_line(rng.choice(OTHER_CONTEXTS), rng.choice(("projection", "rows")),
                         rng.randint(1, 200))
              for _ in range(rng.randint(0, 5))]
    rng.shuffle(lines)
    return "".join(lines), expected, unclosed


def main():
    for seed in SEEDS:
        capture, expected, unclosed = key_event_capture(seed)
        with tempfile.NamedTemporaryFile("w", suffix=".log", delete=False) as f:
            f.write(capture)
        run = subprocess.run([sys.executable, SCRIPT, f.name], capture_output=True, text=True)
        pathlib.Path(f.name).unlink()
        table = run.stdout.split("== KEY EVENT STAGES", 1)[1].split("\n==", 1)[0]
        found = re.findall(r"^(\w+)\s+(\w+)\s+(\d+)\s+[\d.]+\s+[\d.]+$", table, re.M)
        rows = {(a, s): int(n) for a, s, n in found}
        if len(found) != len(rows):
            sys.exit(f"red: seed {seed}: KEY EVENT STAGES prints an (action, stage) row twice:\n{table}")
        if rows != expected:
            sys.exit(f"red: seed {seed}: KEY EVENT STAGES rows {sorted(rows.items())} != "
                     f"the capture's {sorted(expected.items())}:\n{table}")
        invalid = set(re.findall(r"RUN INVALID: `(\w+)` key events", run.stderr))
        want_exit = 3 if unclosed else 0
        if run.returncode != want_exit or invalid != unclosed:
            sys.exit(f"red: seed {seed}: exit {run.returncode} (want {want_exit}), RUN INVALID "
                     f"for {sorted(invalid)} (want {sorted(unclosed)}):\n{run.stderr}")
    print(f"green: {len(SEEDS)} seeded captures, every key action's stages counted, "
          f"every unclosed action exits 3")


if __name__ == "__main__":
    main()
