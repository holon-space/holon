"""Every keystroke liveness property that a row expects to hold runs its
witness on the same config, and no config runs a property whose subject it
never draws, so no liveness row holds only because its subject never occurs."""

from __future__ import annotations

import importlib.util
import re
import sys
import tempfile
from pathlib import Path

RUN = Path(__file__).resolve().parent / "run.py"
# liveness property -> the invariant whose violation shows that its subject occurs
WITNESS = {"NoLostKeystroke": "NotTypedAndStopped", "ExternalWriteKept": "ExternalNeverAdopted"}
# liveness property -> the config constant line that rules its subject out
NO_SUBJECT = {"ExternalWriteKept": 'External = "none"'}


def load_run():
    spec = importlib.util.spec_from_file_location("run", RUN)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def liveness_properties(run):
    text = (run.HERE / "Keystroke.tla").read_text()
    return {m.group(1) for m in re.finditer(r"^(\w+) == (.*)$", text, re.M) if "<>" in m.group(2) or "~>" in m.group(2)}


def rows_run(run):
    """(config, row) pairs that check_work_runtime starts TLC for, with a TLC stand-in."""
    ran = {}

    def tlc(jar, spec, prop, out, extra=(), name=None, kind=None):
        ran.setdefault(spec, set()).add(prop)
        log = Path(out) / f"{spec}.{prop}.log"
        log.write_text("No error has been found\n1 distinct states found\n")
        return run.TLC_HOLDS, log, 0.0

    run.run_tlc, run.WORK_RUNTIME = tlc, {}
    with tempfile.TemporaryDirectory() as tmp:
        run.check_work_runtime(None, Path(tmp), {})
    return ran


def test_every_liveness_row_that_must_hold_runs_its_witness_on_its_config():
    run = load_run()
    live = liveness_properties(run)
    assert live <= set(WITNESS), f"liveness properties without a witness here: {live - set(WITNESS)}"
    ran = rows_run(run)
    assert set(ran) == set(run.KEYSTROKE), "every keystroke config runs"
    gaps = []
    for spec, rows in run.KEYSTROKE.items():
        cfg = (run.HERE / f"{spec}.cfg").read_text()
        for prop in live & ran[spec]:
            if prop in NO_SUBJECT and NO_SUBJECT[prop] in cfg:
                gaps.append(f"{spec}.{prop} runs, but the config has {NO_SUBJECT[prop]}")
            elif not rows[prop][1] and WITNESS[prop] not in ran[spec]:
                gaps.append(f"{spec}.{prop} must hold, but its witness {WITNESS[prop]} does not run on {spec}")
    assert not gaps, "\n".join(gaps)


def test_a_config_without_the_subject_refuses_a_row_that_expects_it_violated():
    run = load_run()
    for spec in run.KEYSTROKE:
        if NO_SUBJECT["ExternalWriteKept"] in (run.HERE / f"{spec}.cfg").read_text():
            rows = {"ExternalWriteKept": ("PROPERTY", True, "a violation that cannot occur")}
            try:
                run.with_witnesses(spec, rows)
            except AssertionError:
                continue
            raise AssertionError(f"{spec}: a violated ExternalWriteKept row passes on a config without an external write")


if __name__ == "__main__":
    test_every_liveness_row_that_must_hold_runs_its_witness_on_its_config()
    test_a_config_without_the_subject_refuses_a_row_that_expects_it_violated()
    print("PASS")
