#!/usr/bin/env python3
"""Property over seeded fmt captures: measure_latency.py's KEY EVENT STAGES
table has one row per stage and key action, counting exactly the stage lines
whose span context names that action's root; a capture with key events but no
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


def e2e_line(action, ms):
    return (f'{TS}live_data.apply_batch{{source="block" seq=1}}: holon_latency: holon_latency '
            f'stage="e2e" action={action} block=block:b origin="ui" source="block" ms={ms} '
            f'in_flight=1 backlog=0 contended=false superseded_ms= quiet_batches_us= '
            f'delivery_batch=1 feed=1\n')


def dispatch_line(action, ms):
    return (f'{TS}{ROOTS[action]}: holon_latency: holon_latency stage="dispatch" '
            f'action={action} ms={ms}\n')


def key_event_capture(seed):
    """A shuffled capture and the expected sample count per (action, stage).
    The contexts are the ones a capture holds: a projection pass runs in its
    interaction's span, a rows line in none (noise the table must not count).
    Actions in `unclosed` have key events but no e2e sample."""
    rng = random.Random(seed)
    expected = {}
    lines = []
    unclosed = {a for a in ROOTS if rng.random() < 0.25}
    for action, ctx in ROOTS.items():
        n = rng.randint(0, 5)
        if n:
            expected[(action, "projection")] = n
        for _ in range(n):
            lines.append(stage_line(ctx, "projection", rng.randint(1, 200), 'mode="incremental" '))
        n = rng.randint(1, 4)
        expected[(action, "dispatch")] = n
        lines += [dispatch_line(action, rng.randint(1, 50)) for _ in range(n)]
        if action not in unclosed:
            n = rng.randint(1, 6)
            expected[(action, "e2e")] = n
            lines += [e2e_line(action, rng.randint(1, 300)) for _ in range(n)]
    lines += [stage_line(None, rng.choice(("projection", "rows")), rng.randint(1, 200))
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
        rows = {(a, s): int(n) for a, s, n in
                re.findall(r"^(\w+)\s+(\w+)\s+(\d+)\s+[\d.]+\s+[\d.]+$", table, re.M)}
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
