#!/usr/bin/env python3
"""Property test of `wait-profile.py` on synthetic samply profiles whose split is known by construction.

The generator draws test threads as runs of samples with a meaning (on CPU, preempted, blocked in a
syscall, parked in the tokio runtime), with CPU deltas that may exceed the sample's wall time as samply's
do, and computes the expected split from that meaning, not from
the stacks.

Run: uv run --no-project --with hypothesis python scripts/test_wait_profile.py
WAIT_PROFILE_SCRIPT=<path> runs the properties against another copy of the script.
"""

import ast
import collections
import copy
import gzip
import importlib.util
import json
import math
import os
import re
from re import _constants as sre, _parser as sre_parse
import subprocess
import sys
import tempfile
from dataclasses import dataclass, replace
from pathlib import Path

from hypothesis import assume, example, given, settings, strategies as st

SCRIPT = Path(os.environ.get("WAIT_PROFILE_SCRIPT") or Path(__file__).resolve().parent / "wait-profile.py")
_spec = importlib.util.spec_from_file_location("wait_profile", SCRIPT)
wp = importlib.util.module_from_spec(_spec)
sys.modules["wait_profile"] = wp
_spec.loader.exec_module(wp)

def script_pattern(name):
    """The parsed pattern `name` of the script beside this file, never of the WAIT_PROFILE_SCRIPT copy, so a copy that
    drops an alternative still meets the input drawn for it."""
    source = (Path(__file__).resolve().parent / "wait-profile.py").read_text()
    node = next(n for n in ast.parse(source).body
                if isinstance(n, ast.Assign) and getattr(n.targets[0], "id", None) == name)
    return sre_parse.parse(node.value.args[0].value)


def walk(items):
    for op, av in items:
        yield op, av
        if op is sre.SUBPATTERN:
            yield from walk(av[3])
        elif op is sre.BRANCH:
            for b in av[1]:
                yield from walk(b)
        elif op in (sre.MAX_REPEAT, sre.MIN_REPEAT):
            yield from walk(av[2])


def expand(items):
    """Every text the pattern matches when each repeat is dropped and each class gives its literal members."""
    out = [""]
    for op, av in items:
        if op is sre.AT:
            continue
        if op is sre.LITERAL:
            alts = [chr(av)]
        elif op is sre.SUBPATTERN:
            alts = expand(av[3])
        elif op is sre.BRANCH:
            alts = [s for b in av[1] for s in expand(b)]
        elif op is sre.IN and all(o is sre.LITERAL for o, _ in av):
            alts = [chr(v) for _, v in av]
        else:
            raise AssertionError(f"expand cannot expand {op}")
        out = [o + a for o in out for a in alts]
    return out


CATEGORY_CHARS = {sre.CATEGORY_SPACE: " ", sre.CATEGORY_DIGIT: "0123456789"}


def item_chars(op, av):
    if op is sre.LITERAL:
        return chr(av)
    if op is sre.RANGE:
        return "".join(map(chr, range(av[0], av[1] + 1)))
    if op is sre.CATEGORY:
        return CATEGORY_CHARS[av]
    raise AssertionError(f"a class item {op} has no characters here")


def classes(name):
    """Per character class of pattern `name` with two or more items, in pattern order: the characters of each item."""
    return [[item_chars(*i) for i in av] for op, av in walk(script_pattern(name)) if op is sre.IN and len(av) > 1]


def branches(name):
    """Per alternation of pattern `name`, in pattern order: the texts of each alternative."""
    return [[t for b in av[1] for t in expand(b)] for op, av in walk(script_pattern(name)) if op is sre.BRANCH]


(HASH_CHARS,) = classes("TEST_BINARY_HASH")
HASH_LEN = next(av[0] for op, av in walk(script_pattern("TEST_BINARY_HASH")) if op is sre.MAX_REPEAT)
BIN = "integration-" + "".join(HASH_CHARS)[:HASH_LEN]
assert len(BIN) == len("integration-") + HASH_LEN and all(c[0] in BIN for c in HASH_CHARS), BIN
KERNEL = wp.KERNEL_LIB
UNSYMBOLIZED = "libunsymbolized.dylib"
LIBS = (BIN, KERNEL, UNSYMBOLIZED)
REFERENCE_CLASS, CRATE_FIRST, CRATE_REST = classes("CRATE_OF_SYMBOL")
(REFERENCE_WORDS,) = branches("CRATE_OF_SYMBOL")
# One crate name per item of each name class; dropping that item leaves a crate name no member has.
CRATE_NAMES = tuple(dict.fromkeys([c[0] + CRATE_REST[0][0] for c in CRATE_FIRST] + [CRATE_FIRST[0][0] + c[0] for c in CRATE_REST]))
MEMBERS = ("my-crate", "other-member") + CRATE_NAMES
ROOT = (UNSYMBOLIZED, "")
(FUTURE_KINDS,) = branches("FUTURE_BODY")
FUTURE_SITES = (("my_crate::sync::converged", 0), ("<my_crate::Store>::flush", 1), ("my_crate::boot::start::{closure#0}", 2))
assert len(FUTURE_SITES) >= len(FUTURE_KINDS)
FUTURES = tuple(f"{site}::{{{FUTURE_KINDS[k % len(FUTURE_KINDS)]}#{n}}}" for k, (site, n) in enumerate(FUTURE_SITES))
FINDING_1 = tuple(f"<{p}my_crate::Store>::get" for p in ("&", "&mut ", "*const ", "*mut ", "dyn ")) + (
    "<(my_crate::Store, u8) as my_crate::Port>::read",)
HELPERS = tuple(dict.fromkeys(
    ("<my_crate::Store>::get", "my_crate::io::replace_via_temp", "<my_crate::Store as my_crate::Port>::read")
    + tuple(f"<{p}my_crate::Store>::get" for p in [c[0] for c in REFERENCE_CLASS] + REFERENCE_WORDS)
    + tuple(f"{c}::io::get" for c in CRATE_NAMES) + FINDING_1))
(STATUSES,) = branches("STATUS_LINE")
MAX_SAMPLED_TESTS, MAX_FAST_TESTS, MAX_UNSAMPLED_TESTS = 5, 2, 2
MAX_SPREAD = 3
# build() gives each test position its own body: a drawn scenario plus the tests at_bound_spread adds.
BODIES = tuple(f"integration::suite::t{j}" for j in range(MAX_SAMPLED_TESTS + MAX_FAST_TESTS + MAX_UNSAMPLED_TESTS + MAX_SPREAD))
BLOCK_ON = "<tokio::runtime::park::CachedParkThread>::block_on::<core::pin::Pin<&mut dyn core::future::Future>>"
# An alternative of PARK_FRAME open at `park_` stands for `park_internal`.
PARKS = tuple(s + "internal" if s.endswith("_") else s for s in expand(script_pattern("PARK_FRAME")))
CONDVAR = "<parking_lot::condvar::Condvar>::wait_until_internal"
FOREIGN = "<core::hash::sip::Hasher<core::hash::sip::Sip13Rounds> as core::hash::Hasher>::write"
FOREIGN_FUTURE = "tokio::runtime::task::harness::poll_future::{closure#0}"
SYS_WRAP = "std::sys::fs::unix::File::read"
WAITS = tuple(sorted(wp.WAIT_LEAVES))
SYSCALLS = tuple(sorted(wp.SYSCALL_LEAVES))
USERSPACE = tuple(sorted(wp.USERSPACE_LEAVES))
UNKNOWN_LEAVES = ("__made_up_wait", "__made_up_wait_too", "__made_up_wait_three")
UNKNOWN_LEAF = UNKNOWN_LEAVES[0]
BIN_SYMBOLS = FUTURES + HELPERS + BODIES + (BLOCK_ON,) + PARKS + (CONDVAR, FOREIGN, SYS_WRAP, FOREIGN_FUTURE)
KERNEL_SYMBOLS = WAITS + SYSCALLS + USERSPACE + UNKNOWN_LEAVES
ADDRESS = {ROOT: 0x5000}
ADDRESS.update(((BIN, s), 0x10000 + k * 0x1000 + 0x24) for k, s in enumerate(BIN_SYMBOLS))
ADDRESS.update(((KERNEL, s), 0x20000 + k * 0x100 + 0x8) for k, s in enumerate(KERNEL_SYMBOLS))
LONG_PREFIX = "boot_suite::several_files_with_one_pages_name::an_id_line_written_by_"
BACKGROUND_NAMES = ("tokio-runtime-worker", "nextest-io", "loro-sync")
THRESHOLD = 1e-9
LAST_OWN_LINE = "last own line before the wait"


@dataclass(frozen=True)
class Seg:
    """Samples with one stack. kind: cpu (own code, maybe preempted), userspace (a kernel leaf that runs in user
    space), sync (a blocking syscall below own code), park (the tokio runtime parks the thread)."""

    kind: str
    samples: tuple  # (timeDelta ms, cpu ms, weight) per sample
    body: bool = True
    future: object = None
    helper: object = None
    leaf: object = None
    park: int = 0
    mid: object = None  # frames between the body and the leaf, drawn by own_and_park_paths; None: the fixed shape of kind


@dataclass(frozen=True)
class Thread:
    name: str
    start: int
    segs: tuple


@dataclass(frozen=True)
class Scenario:
    tests: tuple  # (test name, Thread or None, ms outside the thread)
    background: tuple  # Thread
    test_threads: int
    status_shift: int = 0  # test k gets STATUSES[(k + status_shift) % len(STATUSES)]


def stack_of(seg, body):
    path = [ROOT] + ([(BIN, body)] if seg.body else [])
    if seg.mid is not None:
        path += list(seg.mid) + ([(KERNEL, seg.leaf)] if seg.leaf is not None else [])
    elif seg.kind == "cpu":
        path += [(BIN, BLOCK_ON)] + ([(BIN, FUTURES[seg.future])] if seg.future is not None else [])
        path += ([(BIN, HELPERS[seg.helper])] if seg.helper is not None else []) + [(BIN, FOREIGN)]
    elif seg.kind == "userspace":
        path += ([(BIN, HELPERS[seg.helper])] if seg.helper is not None else []) + [(KERNEL, seg.leaf)]
    elif seg.kind == "sync":
        path += ([(BIN, HELPERS[seg.helper])] if seg.helper is not None else []) + [(BIN, SYS_WRAP), (KERNEL, seg.leaf)]
    else:
        path += [(BIN, BLOCK_ON), (BIN, PARKS[seg.park]), (BIN, CONDVAR), (KERNEL, seg.leaf)]
    return path


def thread_json(thread, body):
    frame_ix, res_ix, stack_ix = {}, {}, {}
    frames = {"address": [], "func": []}
    funcs = {"resource": []}
    res = {"lib": []}
    stacks = {"prefix": [], "frame": []}

    def frame(f):
        if f not in frame_ix:
            if f[0] not in res_ix:
                res_ix[f[0]] = len(res["lib"])
                res["lib"].append(LIBS.index(f[0]))
            funcs["resource"].append(res_ix[f[0]])
            frames["func"].append(len(funcs["resource"]) - 1)
            frames["address"].append(ADDRESS[f])
            frame_ix[f] = len(frames["address"]) - 1
        return frame_ix[f]

    def stack(path):
        prefix = None
        for k in range(len(path)):
            key = tuple(path[: k + 1])
            if key not in stack_ix:
                stack_ix[key] = len(stacks["frame"])
                stacks["prefix"].append(prefix)
                stacks["frame"].append(frame(path[k]))
            prefix = stack_ix[key]
        return prefix

    smp = {"stack": [stack([ROOT])], "timeDeltas": [float(thread.start)], "threadCPUDelta": [5000], "weight": [1]}
    if not thread.segs:
        smp = {k: [] for k in smp}
    for seg in thread.segs:
        s = stack(stack_of(seg, body))
        for td, cpu, w in seg.samples:
            smp["stack"].append(s)
            smp["timeDeltas"].append(float(td))
            smp["threadCPUDelta"].append(cpu * 1000)
            smp["weight"].append(w)
    for table in (frames, funcs, res, stacks, smp):
        table["length"] = len(next(iter(table.values())))
    return {"name": thread.name, "processName": BIN, "samples": smp, "stackTable": stacks, "frameTable": frames,
            "funcTable": funcs, "resourceTable": res}


def span_ms(thread):
    return sum(td for seg in thread.segs for td, _, _ in seg.samples)


def build(sc):
    threads = []
    for j, (_, thread, _) in enumerate(sc.tests):
        if thread is not None:
            threads.append(thread_json(thread, BODIES[j]))
    threads += [thread_json(t, BODIES[0]) for t in sc.background]
    profile = {"libs": [{"debugName": lib} for lib in LIBS], "threads": threads}
    strings, data = [], []
    for lib, names in ((BIN, BIN_SYMBOLS), (KERNEL, KERNEL_SYMBOLS)):
        entries, known = [], []
        for k, name in enumerate(names):
            strings.append(name)
            entries.append({"rva": ADDRESS[(lib, name)] - 0x24 if lib == BIN else ADDRESS[(lib, name)] - 0x8,
                            "size": 0x80, "symbol": len(strings) - 1})
            if k % 2 == 0:
                known.append([ADDRESS[(lib, name)], k])
        data.append({"debug_name": lib, "symbol_table": entries, "known_addresses": known})
    syms = {"string_table": strings, "data": data}
    lines = []
    for k, (name, thread, outside) in enumerate(sc.tests, 1):
        ms = (span_ms(thread) if thread is not None else 0) + outside
        status = STATUSES[(k - 1 + sc.status_shift) % len(STATUSES)]
        lines.append(f"{status:>12} [{ms / 1000:>8.3f}s] ({k:>3}/{len(sc.tests)}) holon-integration-tests::integration {name}")
    lines.append("     Summary [  10.000s] tests run: 1 passed")
    return profile, syms, "\n".join(lines) + "\n"


def expected(sc):
    """The split the script must report, from the meaning of each drawn run of samples."""
    units = collections.defaultdict(list)
    for j, (name, thread, outside) in enumerate(sc.tests):
        if thread is not None and thread.segs:
            units[name[: wp.TEST_THREAD_NAME_BYTES]].append((name, j, thread, outside))
    no_samples = [(name, outside / 1000) for name, thread, outside in sc.tests if thread is None or not thread.segs]
    unprofiled = {name: s for name, s in no_samples if s < wp.UNPROFILED_BELOW_S}
    missed = {name: s for name, s in no_samples if s >= wp.UNPROFILED_BELOW_S}
    unclassified = collections.Counter()
    spans = {j: (t.start, t.start + span_ms(t)) for us in units.values() for _, j, t, _ in us}
    full = [a for a, _ in spans.values() if sum(1 for b, c in spans.values() if b <= a < c) >= sc.test_threads]
    tail = {j for j, (_, end) in spans.items() if not full or end > max(full)}
    tests, sites, site_threads, leaves = {}, collections.Counter(), collections.defaultdict(collections.Counter), collections.Counter()
    tail_units = set()
    for prefix, us in units.items():
        label = us[0][0] if len(us) == 1 else f"{prefix}* ({len(us)} tests)"
        parts = collections.Counter()
        nextest, over = 0.0, 0.0
        for _, j, thread, outside in us:
            nextest += (span_ms(thread) + outside) / 1000
            parts["outside_thread"] += outside / 1000
            tail_units |= {label} if j in tail else set()
            last = None
            for seg in thread.segs:
                path = stack_of(seg, BODIES[j])
                own, park = deepest(path, own_frame), parked(path)
                poll = deepest(path, lambda f: f[1] in FUTURES) or own
                leaf_lib, leaf = path[-1]
                for td, cpu, _ in seg.samples:
                    over += max(cpu - td, 0) / 1000
                    off = max(td - cpu, 0) / 1000
                    parts["on_cpu"] += min(cpu, td) / 1000
                    if cpu > 0 and not park and own is not None:
                        last = poll
                    if off == 0 or leaf_lib != KERNEL or leaf in USERSPACE:
                        parts["runnable"] += off
                        continue
                    if leaf in UNKNOWN_LEAVES:
                        parts["unclassified_leaf"] += off
                        unclassified[leaf] += off
                        continue
                    leaves[leaf] += off
                    target, kind, part = (last, LAST_OWN_LINE, "blocked_async") if park else (
                        own, leaf, "blocked_sync")
                    if target is None:
                        parts["unattributed"] += off
                        continue
                    site = wp.Site(BIN, target[1], ADDRESS[target], kind)
                    parts[part] += off
                    sites[site] += off
                    site_threads[site][j] += off
        tests[label] = (len(us), nextest, {c: parts[c] for c in wp.CATEGORIES}, over)
    background = collections.defaultdict(lambda: [0, 0.0, 0.0])
    for t in sc.background:
        b = background[t.name]
        b[0] += 1
        b[1] += span_ms(t) / 1000
        b[2] += sum(cpu for seg in t.segs for _, cpu, _ in seg.samples) / 1000
    site_tests = {s: (len(per), sum(v for j, v in per.items() if j in tail)) for s, per in site_threads.items()}
    group = sum(v[1] for v in tests.values()) + sum(unprofiled.values()) + sum(missed.values())
    return (tests, unprofiled, missed, dict(unclassified), dict(sites), site_tests, dict(leaves), dict(background),
            tail_units, group)


def expected_cpu(sc):
    """The CPU seconds of all threads, and those of samples without an own frame or parked below every own frame."""
    threads = [(t, BODIES[j]) for j, (_, t, _) in enumerate(sc.tests) if t is not None]
    total = no_function = 0.0
    for thread, body in threads + [(t, BODIES[0]) for t in sc.background]:
        for seg in thread.segs:
            path = stack_of(seg, body)
            cpu = sum(c for _, c, _ in seg.samples) / 1000
            total += cpu
            if parked(path) or deepest(path, own_frame) is None:
                no_function += cpu
    return total, no_function


def close(a, b):
    return math.isclose(a, b, rel_tol=0, abs_tol=THRESHOLD)


def assert_matches(sc, result):
    tests, unprofiled, missed, unclassified, sites, site_tests, leaves, background, tail_units, group = expected(sc)
    got = {s.name: s for s in result.tests}
    assert got.keys() == tests.keys(), (sorted(got), sorted(tests))
    for label, (n, nextest, parts, over) in tests.items():
        s = got[label]
        assert s.tests == n and close(s.nextest_s, nextest), (label, s, n, nextest)
        assert close(s.cpu_over_wall_s, over), (label, s.cpu_over_wall_s, over)
        bad = {c: (s.seconds[c], parts[c]) for c in wp.CATEGORIES if not close(s.seconds[c], parts[c])}
        assert not bad, (label, bad)
    assert result.unprofiled.keys() == unprofiled.keys(), (result.unprofiled, unprofiled)
    assert all(close(result.unprofiled[k], v) for k, v in unprofiled.items()), (result.unprofiled, unprofiled)
    for got_d, want in ((result.missed, missed), (result.unclassified, unclassified)):
        assert got_d.keys() == want.keys() and all(close(got_d[k], v) for k, v in want.items()), (got_d, want)
    assert result.sites.keys() == sites.keys(), (sorted(result.sites, key=repr), sorted(sites, key=repr))
    bad = {s: (result.sites[s], v) for s, v in sites.items() if not close(result.sites[s], v)}
    assert not bad, bad
    bad = {s: (result.site_tests[s], v) for s, v in site_tests.items()
           if result.site_tests[s][0] != v[0] or not close(result.site_tests[s][1], v[1])}
    assert not bad, bad
    assert result.leaves.keys() == leaves.keys(), (result.leaves, leaves)
    assert all(close(result.leaves[k], v) for k, v in leaves.items()), (result.leaves, leaves)
    assert result.background.keys() == background.keys(), (result.background, background)
    assert all(result.background[k][0] == v[0] and close(result.background[k][1], v[1])
               and close(result.background[k][2], v[2]) for k, v in background.items()), (result.background, background)
    assert set(result.tail_units) == tail_units, (result.tail_units, tail_units)
    assert close(result.group_seconds, group), (result.group_seconds, group)


def analyze(sc):
    profile, syms, log = build(sc)
    return wp.analyze(profile, syms, log, list(MEMBERS), sc.test_threads)


def run_cli(sc, with_syms=True, edit=None, name="p.json.gz", args=(), path_dir=None):
    """Runs the script on sc; `edit` changes (profile, syms, log) first, `path_dir` goes first on PATH."""
    profile, syms, log = build(sc)
    if edit is not None:
        profile, syms, log = edit(profile, syms, log)
    env = dict(os.environ)
    if path_dir is not None:
        env["PATH"] = f"{path_dir}{os.pathsep}{env['PATH']}"
    with tempfile.TemporaryDirectory() as tmp:
        d = Path(tmp)
        with gzip.open(d / name, "wt") as f:
            json.dump(profile, f)
        if with_syms:
            (d / "p.json.syms.json").write_text(json.dumps(syms))
        (d / "run.log").write_text(log)
        (d / "members.txt").write_text("\n".join(MEMBERS) + "\n")
        p = subprocess.run([sys.executable, str(SCRIPT), "--members", str(d / "members.txt"), "--log", str(d / "run.log"),
                            "--test-threads", str(sc.test_threads), *args, str(d / name)],
                           capture_output=True, text=True, env=env)
    return p.returncode, p.stdout, p.stderr


def assert_refused(result, want):
    """The run fails with `want` in its error and prints no table. The fault runner matches the message's first words."""
    rc, out, err = result
    assert rc != 0 and out == "" and want in err, f"wanted {want!r} in stderr; rc={rc} out={out!r} err={err!r}"


@st.composite
def segs(draw):
    kind = draw(st.sampled_from(("cpu", "userspace", "sync", "park")))
    samples = []
    for _ in range(draw(st.integers(0, 3))):
        if kind in ("sync", "park") and draw(st.booleans()):
            w = draw(st.integers(2, 10))
            samples.append((w, 0, w))
        else:
            td = draw(st.integers(1, 3))
            cpu = td if kind == "cpu" and draw(st.booleans()) else draw(st.integers(0, td + 2))
            samples.append((td, cpu, 1))
    leaf = {"cpu": st.none(), "userspace": st.sampled_from(USERSPACE), "sync": st.sampled_from(WAITS + SYSCALLS),
            "park": st.sampled_from(WAITS)}[kind]
    cpu_mid, wait_mid = draw(own_and_park_paths())
    return Seg(kind, tuple(samples), body=draw(st.booleans()), leaf=draw(leaf),
               mid=tuple(cpu_mid if kind == "cpu" else wait_mid))


@st.composite
def scenarios(draw):
    n = draw(st.integers(1, MAX_SAMPLED_TESTS))
    shared = draw(st.integers(0, min(n, 3)))
    names = [f"{LONG_PREFIX}{k}" for k in range(shared if shared >= 2 else 0)]
    names += [f"suite::mod{k}::test_{k}" for k in range(len(names), n)]
    starts = draw(st.lists(st.integers(0, 40), min_size=n, max_size=n, unique=True))
    tests = [(name, Thread(name[: wp.TEST_THREAD_NAME_BYTES], start, tuple(draw(st.lists(segs(), min_size=1, max_size=8)))),
              draw(st.integers(0, 50))) for name, start in zip(names, starts)]
    tests += [(f"suite::fast::t{k}", None, draw(st.integers(1, 99))) for k in range(draw(st.integers(0, MAX_FAST_TESTS)))]
    tests += [(f"suite::unsampled::u{k}", Thread(f"suite::unsampled::u{k}", 0, ()), draw(st.integers(1, 99)))
              for k in range(draw(st.integers(0, MAX_UNSAMPLED_TESTS)))]
    background = tuple(Thread(draw(st.sampled_from(BACKGROUND_NAMES)), draw(st.integers(0, 40)),
                              tuple(draw(st.lists(segs(), min_size=1, max_size=4))))
                       for _ in range(draw(st.integers(0, 3))))
    assume(any(outside or (thread is not None and span_ms(thread)) for _, thread, outside in tests))
    return Scenario(tuple(tests), background, draw(st.integers(1, n + 1)), draw(st.integers(0, len(STATUSES) - 1)))


def one_test(segs_, name="suite::merged::idle", outside=7):
    return Scenario(((name, Thread(name, 3, tuple(segs_)), outside),), (), 16)


MERGED_IDLE = one_test([
    Seg("cpu", ((2, 2, 1),), future=0),
    Seg("park", tuple((w, 0, w) for w in range(2, 11)), leaf="__psynch_cvwait"),
    Seg("sync", ((5, 0, 5), (1, 0, 1)), helper=1, leaf="__psynch_mutexwait"),
    Seg("cpu", ((1, 1, 1),), helper=2),
    Seg("park", ((10, 0, 10),), leaf="kevent", park=PARKS.index("<tokio::runtime::time::Driver>::park_internal")),
])
CPU_OVER_WALL = one_test([
    Seg("cpu", ((2, 4, 1), (1, 1, 1)), future=0),
    Seg("sync", ((3, 5, 1),), helper=1, leaf="__psynch_mutexwait"),
])
SHARED_PREFIX = Scenario(tuple(
    (f"{LONG_PREFIX}{k}", Thread(LONG_PREFIX[: wp.TEST_THREAD_NAME_BYTES], 2 * k,
                                 (Seg("cpu", ((1, 1, 1),), future=k), Seg("park", ((4, 0, 4),), leaf="__psynch_cvwait"))), 5)
    for k in range(2)), (), 1)
ONE_SAMPLE = one_test([Seg("cpu", ())])
# Each own frame, future body, park frame and status line of the pattern alternatives, in one run: a dropped alternative
# moves a wait to another site or a test out of the log.
EVERY_ALTERNATIVE = Scenario((("suite::every::alternative", Thread("suite::every::alternative", 3, tuple(
    [Seg("sync", ((2, 0, 2),), helper=k, leaf="__psynch_mutexwait") for k in range(len(HELPERS))]
    + [g for k in range(len(FUTURES)) for g in (Seg("cpu", ((1, 1, 1),), future=k, helper=0),
                                                Seg("park", ((3, 0, 3),), leaf="__psynch_cvwait"))]
    + [Seg("park", ((3, 0, 3),), leaf="__psynch_cvwait", park=k) for k in range(len(PARKS))])), 7),)
    + tuple((f"suite::status::s{k}", None, 10 + k) for k in range(1, len(STATUSES))), (), 16)
MISSED_PROCESS = Scenario(((MERGED_IDLE.tests[0][0], MERGED_IDLE.tests[0][1], 4000),
                           ("suite::missed::m0", Thread("suite::missed::m0", 0, ()), 156)), (), 16)


def at_bound(sc, kind, above):
    """sc with its first test padded by 4 s, plus missed-test time or an unclassified leaf just below or above its bound."""
    name, thread, _ = sc.tests[0]
    sc = Scenario(((name, thread, 4000),) + sc.tests[1:], sc.background, sc.test_threads)
    cap = wp.MISSED_MAX_SHARE if kind == "missed" else wp.UNCLASSIFIED_MAX_SHARE
    group_ms = expected(sc)[-1] * 1000
    x = math.floor(cap * group_ms / (1 - cap)) + (2 if above else -1)
    if kind == "missed":
        return Scenario(sc.tests + (("suite::missed::bound", Thread("suite::missed::bound", 0, ()), x),),
                        sc.background, sc.test_threads)
    leaf = Seg("sync", ((x, 0, x),), helper=0, leaf=UNKNOWN_LEAF)
    return Scenario(((name, Thread(thread.name, thread.start, thread.segs + (leaf,)), 4000),) + sc.tests[1:],
                    sc.background, sc.test_threads)


def drop_last_thread(sc):
    """Two tests share one truncated thread name, but the profile has a thread for only one of them."""
    tests = list(sc.tests)
    name, thread, outside = tests[-1]
    tests[-1] = (name, None, span_ms(thread) + outside)
    return Scenario(tuple(tests), sc.background, sc.test_threads)


def split_samples(sc):
    """Each sample over 1 ms becomes two samples with the same stack and the same sums."""
    def split(thread):
        out = []
        for seg in thread.segs:
            samples = []
            for td, cpu, w in seg.samples:
                if td < 2:
                    samples.append((td, cpu, w))
                    continue
                a = td // 2
                wa = max(w // 2, 1)
                samples += [(a, min(cpu, a), wa), (td - a, cpu - min(cpu, a), max(w - wa, 1))]
            out.append(replace(seg, samples=tuple(samples)))
        return Thread(thread.name, thread.start, tuple(out))
    return Scenario(tuple((n, split(t) if t is not None else None, o) for n, t, o in sc.tests),
                    sc.background, sc.test_threads)


def numbers(result):
    """Every number of the result except the background threads, in a form that compares by value."""
    r9 = lambda v: round(v, 9)
    return ({s.name: (s.tests, r9(s.nextest_s), tuple(r9(s.seconds[c]) for c in wp.CATEGORIES), r9(s.cpu_over_wall_s))
             for s in result.tests},
            {k: r9(v) for k, v in result.unprofiled.items()}, {k: r9(v) for k, v in result.sites.items()},
            {k: (n, r9(t)) for k, (n, t) in result.site_tests.items()}, {k: r9(v) for k, v in result.leaves.items()},
            set(result.tail_units), r9(result.group_seconds), result.unnamed_frames)


@settings(max_examples=150, deadline=None)
@example(sc=MERGED_IDLE)
@example(sc=EVERY_ALTERNATIVE)
@example(sc=SHARED_PREFIX)
@example(sc=MISSED_PROCESS)
@example(sc=CPU_OVER_WALL)
@example(sc=ONE_SAMPLE)
@given(sc=scenarios())
def test_split_equals_drawn_ground_truth(sc):
    assert_matches(sc, analyze(sc))


@settings(max_examples=100, deadline=None)
@example(sc=MERGED_IDLE, extra=(Thread("tokio-runtime-worker", 0, (Seg("park", ((9, 0, 9),), leaf="kevent"),)),), twins=[False])
@example(sc=MERGED_IDLE, extra=(), twins=[True])
@given(sc=scenarios(), extra=st.lists(st.builds(Thread, st.sampled_from(BACKGROUND_NAMES), st.integers(0, 40),
                                                st.lists(segs(), min_size=1, max_size=4).map(tuple)),
                                      max_size=3).map(tuple),
       twins=st.lists(st.booleans(), max_size=MAX_SAMPLED_TESTS))
def test_background_threads_and_split_samples_change_no_number(sc, extra, twins):
    """`twins`: an empty thread beside a sampled test thread of the same name."""
    base = numbers(analyze(sc))
    empty = tuple(Thread(t.name, 0, ()) for (_, t, _), twin in zip(sc.tests, twins) if twin and t is not None and t.segs)
    assert numbers(analyze(Scenario(sc.tests, sc.background + extra + empty, sc.test_threads))) == base
    assert numbers(analyze(split_samples(sc))) == base


@settings(max_examples=20, deadline=None)
@example(sc=MERGED_IDLE, unclassified=False, root="kept")
@example(sc=MERGED_IDLE, unclassified=True, root=None)
@example(sc=MERGED_IDLE, unclassified=False, root=-1)
@given(sc=scenarios(), unclassified=st.booleans(), root=st.sampled_from(("kept", -1, None)))
def test_same_input_gives_byte_identical_table(sc, unclassified, root):
    """`unclassified`: an unclassified leaf under its bound; `root`: the edit of edit_resources, or none."""
    sc = at_bound(sc, "unclassified", above=False) if unclassified else sc
    edit = None if root == "kept" else (lambda p, s, l: (edit_resources(p, root), s, l))
    first, second = run_cli(sc, edit=edit), run_cli(sc, edit=edit)
    assert first[0] == 0, first[2]
    assert first == second


@settings(max_examples=40, deadline=None)
@example(sc=MERGED_IDLE, kind="missed", above=False)
@example(sc=MERGED_IDLE, kind="missed", above=True)
@example(sc=MERGED_IDLE, kind="unclassified", above=False)
@example(sc=MERGED_IDLE, kind="unclassified", above=True)
@given(sc=scenarios(), kind=st.sampled_from(("missed", "unclassified")), above=st.booleans())
def test_missed_tests_and_unclassified_leaves_fail_the_run_only_over_their_bound(sc, kind, above):
    sc = at_bound(sc, kind, above)
    if not above:
        assert_matches(sc, analyze(sc))
        return
    assert_refused(run_cli(sc), "missed by samply" if kind == "missed" else "unclassified kernel leaves")


@settings(max_examples=10, deadline=None)
@example(sc=SHARED_PREFIX)
@given(sc=scenarios().filter(lambda sc: sc.tests[0][0].startswith(LONG_PREFIX)))
def test_a_truncated_name_without_a_thread_per_test_fails_the_run(sc):
    assert_refused(run_cli(drop_last_thread(Scenario(
        tuple(t for t in sc.tests if t[0].startswith(LONG_PREFIX)), sc.background, sc.test_threads))), "threads for")


def add_threadless_test(sc, ms):
    """sc plus one test of the log that has no thread at all in the profile."""
    return Scenario(sc.tests + (("suite::lost::l0", None, ms),), sc.background, sc.test_threads)


@settings(max_examples=20, deadline=None)
@example(sc=MERGED_IDLE, ms=100)
@given(sc=scenarios(), ms=st.integers(100, 5000))
def test_a_test_without_any_thread_fails_the_run(sc, ms):
    assert_refused(run_cli(add_threadless_test(sc, ms)), "0 threads for 1 tests ['suite::lost::l0']")


def add_threadless_group(sc, ms):
    """sc plus a group of tests under one truncated thread name, none of them with a thread in the profile."""
    tests = tuple((f"{GROUP_PREFIX}{k}", None, m) for k, m in enumerate(ms))
    return Scenario(sc.tests + tests, sc.background, sc.test_threads)


@settings(max_examples=20, deadline=None)
@example(sc=MERGED_IDLE, ms=[50, 500])
@given(sc=scenarios(), ms=st.lists(st.integers(1, 5000), min_size=2, max_size=4).filter(
    lambda ms: min(ms) < wp.UNPROFILED_BELOW_S * 1000 <= max(ms)))
def test_a_threadless_group_with_one_test_over_the_unprofiled_bound_fails_the_run(sc, ms):
    assume(len(sc.tests) + len(ms) <= len(BODIES))
    assert_refused(run_cli(add_threadless_group(sc, ms)), f"0 threads for {len(ms)} tests")


def add_partly_empty_threadless_group(sc, ms, empty):
    """sc plus a group of tests under one truncated thread name, none sampled: the first `empty` tests have a thread without samples, the rest none."""
    tests = tuple((f"{GROUP_PREFIX}{k}", Thread(GROUP_PREFIX[: wp.TEST_THREAD_NAME_BYTES], 0, ()) if k < empty else None, m)
                  for k, m in enumerate(ms))
    return Scenario(sc.tests + tests, sc.background, sc.test_threads)


@settings(max_examples=20, deadline=None)
@example(sc=MERGED_IDLE, ms=[500, 500], empty=1)
@given(sc=scenarios(), ms=st.lists(st.integers(1, 5000), min_size=2, max_size=4).filter(
    lambda ms: max(ms) >= wp.UNPROFILED_BELOW_S * 1000), empty=st.integers(1, 3))
def test_a_threadless_group_with_some_empty_threads_fails_the_run(sc, ms, empty):
    assume(len(sc.tests) + len(ms) <= len(BODIES))
    assert_refused(run_cli(add_partly_empty_threadless_group(sc, ms, min(empty, len(ms) - 1))), f"0 threads for {len(ms)} tests")


def add_partly_sampled_group(sc, ms, sampled):
    """sc plus a group of tests under one truncated thread name: the first `sampled` tests have a sampled thread, the rest a thread without samples."""
    segs_ = MERGED_IDLE.tests[0][1].segs
    tests = tuple((f"{GROUP_PREFIX}{k}", Thread(GROUP_PREFIX[: wp.TEST_THREAD_NAME_BYTES], 0, segs_ if k < sampled else ()), m)
                  for k, m in enumerate(ms))
    return Scenario(sc.tests + tests, sc.background, sc.test_threads)


@settings(max_examples=20, deadline=None)
@example(sc=MERGED_IDLE, ms=[500, 500], sampled=1)
@given(sc=scenarios(), ms=st.lists(st.integers(1, 5000), min_size=2, max_size=4), sampled=st.integers(1, 3))
def test_a_name_group_with_some_threads_sampled_and_the_rest_empty_fails_the_run(sc, ms, sampled):
    assume(len(sc.tests) + len(ms) <= len(BODIES))
    k = min(sampled, len(ms) - 1)
    assert_refused(run_cli(add_partly_sampled_group(sc, ms, k)), f"{k} threads for {len(ms)} tests")


def zeroed(sc):
    """sc with every test at 0 s: each test thread keeps only its first sample and no test has time outside it."""
    return Scenario(tuple((name, Thread(t.name, t.start, tuple(replace(g, samples=()) for g in t.segs)) if t else None, 0)
                          for name, t, _ in sc.tests), sc.background, sc.test_threads)


@settings(max_examples=20, deadline=None)
@example(sc=ONE_SAMPLE)
@given(sc=scenarios())
def test_a_run_whose_summed_test_time_is_0_fails_the_run(sc):
    sc = zeroed(sc)
    assert_refused(run_cli(sc), f"summed test time 0.000 s over {len(sc.tests)} tests")


@st.composite
def zeroed_partly_sampled(draw):
    """A run with every test at 0 s where a drawn subset of the name groups, possibly none, has its threads sampled."""
    sc = zeroed(draw(scenarios()))
    keep = {n[: wp.TEST_THREAD_NAME_BYTES]: draw(st.booleans()) for n, _, _ in sc.tests}
    return Scenario(tuple((name, t if keep[name[: wp.TEST_THREAD_NAME_BYTES]] else None, 0) for name, t, _ in sc.tests),
                    sc.background, sc.test_threads)


@settings(max_examples=20, deadline=None)
@example(sc=Scenario((("suite::merged::idle", None, 0),), (), 16))
@given(sc=zeroed_partly_sampled())
def test_a_run_whose_summed_test_time_is_0_fails_the_run_whatever_threads_samply_saw(sc):
    assert_refused(run_cli(sc), f"summed test time 0.000 s over {len(sc.tests)} tests")


PATH_POOL = tuple((BIN, f) for f in FUTURES + HELPERS + PARKS + (BLOCK_ON, CONDVAR, FOREIGN, FOREIGN_FUTURE))


def own_frame(f):
    return f[1] in FUTURES + HELPERS + BODIES


def deepest(path, pred):
    return next((f for f in reversed(path) if pred(f)), None)


def parked(path):
    """A park frame with no own frame below it."""
    return any(f[1] in PARKS and deepest(path[k + 1:], own_frame) is None for k, f in enumerate(path))


@st.composite
def own_and_park_paths(draw):
    """A CPU stack and a waiting stack: the runtime's usual shapes, or a drawn mix of own frames, own future bodies, park and
    foreign frames (a foreign future body too) in any order."""
    mid = st.lists(st.sampled_from(PATH_POOL), min_size=1, max_size=6)
    opt = lambda pool: st.lists(st.sampled_from(pool), max_size=1)
    cpu = st.tuples(opt(FUTURES), opt(HELPERS)).map(lambda fh: [(BIN, f) for f in (BLOCK_ON, *fh[0], *fh[1], FOREIGN)])
    sync = opt(HELPERS).map(lambda h: [(BIN, f) for f in (*h, SYS_WRAP)])
    park = st.sampled_from(PARKS).map(lambda p: [(BIN, BLOCK_ON), (BIN, p), (BIN, CONDVAR)])
    return draw(cpu | mid), draw(sync | park | mid)


@settings(max_examples=300, deadline=None)
@example(paths=([(BIN, FUTURES[0])], [(BIN, FUTURES[0]), (BIN, PARKS[0]), (BIN, HELPERS[0])]))
@example(paths=([(BIN, FUTURES[0]), (BIN, FUTURES[1])], [(BIN, FUTURES[0]), (BIN, PARKS[0])]))
@given(paths=own_and_park_paths())
def test_a_wait_goes_to_the_deepest_own_frame_and_parks_only_below_every_own_frame(paths):
    global stack_of
    cpu_mid, wait_mid = paths
    leaf = "__psynch_cvwait"
    stacks = {"cpu": [ROOT, *cpu_mid], "sync": [ROOT, *wait_mid, (KERNEL, leaf)]}
    thread = Thread("suite::paths::p0", 0, (Seg("cpu", ((1, 1, 1),)), Seg("sync", ((5, 0, 5),), leaf=leaf)))
    saved, stack_of = stack_of, (lambda seg, body: stacks[seg.kind])
    try:
        result = analyze(Scenario((("suite::paths::p0", thread, 0),), (), 1))
    finally:
        stack_of = saved
    poll = None
    if not parked(stacks["cpu"]) and deepest(stacks["cpu"], own_frame) is not None:
        poll = deepest(stacks["cpu"], lambda f: f[1] in FUTURES) or deepest(stacks["cpu"], own_frame)
    target, kind, part = (poll, LAST_OWN_LINE, "blocked_async") if parked(stacks["sync"]) else (
        deepest(stacks["sync"], own_frame), leaf, "blocked_sync")
    want = {wp.Site(BIN, target[1], ADDRESS[target], kind)} if target is not None else set()
    assert set(result.sites) == want, (paths, dict(result.sites), want)
    got = result.tests[0].seconds
    assert close(got["unattributed" if target is None else part], 0.005), (paths, got)


def add_overlong_test(sc, pad, short):
    """sc plus one test whose thread spans more than nextest says, beyond the split tolerance by `short` ms."""
    thread = Thread("suite::long::s0", 0, (Seg("park", ((pad, 0, pad),), leaf="__psynch_cvwait"),))
    span = span_ms(thread)
    nextest = math.floor(span / (1 + wp.SPLIT_TOLERANCE)) - math.ceil(wp.SPLIT_TOLERANCE_S * 1000) - 1 - short
    return Scenario(sc.tests + (("suite::long::s0", thread, nextest - span),), sc.background, sc.test_threads)


@settings(max_examples=20, deadline=None)
@example(sc=MERGED_IDLE, pad=1000, short=0)
@given(sc=scenarios(), pad=st.integers(200, 5000), short=st.integers(0, 100))
def test_threads_longer_than_nextest_time_beyond_the_tolerance_fail_the_run(sc, pad, short):
    assert_refused(run_cli(add_overlong_test(sc, pad, short)), "test suite::long::s0: its threads span")


def add_inside_tolerance_test(sc, pad, inside):
    """sc plus one test whose thread spans `inside` ms more than nextest says, within the split tolerance."""
    thread = Thread("suite::long::s0", 0, (Seg("park", ((pad, 0, pad),), leaf="__psynch_cvwait"),))
    span = span_ms(thread)
    bound = max(math.floor(span * wp.SPLIT_TOLERANCE / (1 + wp.SPLIT_TOLERANCE)), math.ceil(wp.SPLIT_TOLERANCE_S * 1000)) - 1
    return Scenario(sc.tests + (("suite::long::s0", thread, -min(inside, bound)),), sc.background, sc.test_threads)


@settings(max_examples=20, deadline=None)
@example(sc=MERGED_IDLE, pad=1000, inside=49)
@example(sc=MERGED_IDLE, pad=5000, inside=100)
@given(sc=scenarios(), pad=st.integers(200, 5000), inside=st.integers(1, 100))
def test_threads_longer_than_nextest_time_within_the_tolerance_pass(sc, pad, inside):
    rc, out, err = run_cli(add_inside_tolerance_test(sc, pad, inside))
    assert rc == 0 and err == "", (rc, err)


GROUP_PREFIX = "suite::grouped::a_long_shared_prefix_of_several_tests_that_samply_truncates_"


def add_inside_tolerance_group(sc, pads, inside):
    """sc plus a group of tests under one truncated thread name, each thread `inside` ms longer than nextest says.

    Each pad stays below the span where the 2 % arm passes the per-test arm, so the group sits within max(2 %, 0.05 s per test)."""
    tests = []
    for k, pad in enumerate(pads):
        thread = Thread(GROUP_PREFIX[: wp.TEST_THREAD_NAME_BYTES], k, (Seg("park", ((pad, 0, pad),), leaf="__psynch_cvwait"),))
        tests.append((f"{GROUP_PREFIX}{k}", thread, -min(inside, math.ceil(wp.SPLIT_TOLERANCE_S * 1000) - 1)))
    return Scenario(sc.tests + tuple(tests), sc.background, sc.test_threads)


@settings(max_examples=20, deadline=None)
@example(sc=MERGED_IDLE, pads=[1000, 1000], inside=49)
@given(sc=scenarios(), pads=st.lists(st.integers(200, 2400), min_size=2, max_size=4), inside=st.integers(1, 100))
def test_a_group_of_tests_longer_than_nextest_within_the_per_test_tolerance_passes(sc, pads, inside):
    assume(len(sc.tests) + len(pads) <= len(BODIES))
    rc, out, err = run_cli(add_inside_tolerance_group(sc, pads, inside))
    assert rc == 0 and err == "", (rc, err)


def add_overlong_group(sc, pads, short):
    """sc plus a group of tests under one truncated thread name whose threads span `short` + 1 ms beyond max(2 %, 0.05 s per test).

    The excess is shared in proportion to the pads; above 2.55 s per test the 2 % arm decides, below it the per-test arm."""
    span = sum(pads)
    over = max(span // 51, math.ceil(wp.SPLIT_TOLERANCE_S * 1000) * len(pads)) + 1 + short
    shares = [over * pad // span for pad in pads]
    shares[pads.index(max(pads))] += over - sum(shares)
    tests = tuple((f"{GROUP_PREFIX}{k}", Thread(GROUP_PREFIX[: wp.TEST_THREAD_NAME_BYTES], k,
                                               (Seg("park", ((pad, 0, pad),), leaf="__psynch_cvwait"),)), -share)
                  for k, (pad, share) in enumerate(zip(pads, shares)))
    return Scenario(sc.tests + tests, sc.background, sc.test_threads)


@settings(max_examples=20, deadline=None)
@example(sc=MERGED_IDLE, pads=[1000, 1000], short=0)
@example(sc=MERGED_IDLE, pads=[5000, 5000], short=0)
@given(sc=scenarios(), pads=st.lists(st.integers(200, 10000), min_size=2, max_size=4), short=st.integers(0, 100))
def test_a_group_of_tests_longer_than_nextest_beyond_the_per_test_tolerance_fails_the_run(sc, pads, short):
    assume(len(sc.tests) + len(pads) <= len(BODIES))
    assert_refused(run_cli(add_overlong_group(sc, pads, short)), f"({len(pads)} tests): its threads span")


def add_inside_two_percent_group(sc, pads, inside):
    """sc plus a group of tests under one truncated thread name whose threads span up to `inside` ms less than 2 % beyond nextest.

    Every pad is above 2.55 s, so the 2 % arm of max(2 %, 0.05 s per test) decides and the excess stays above 0.05 s per test."""
    span = sum(pads)
    bound = math.floor(span * wp.SPLIT_TOLERANCE / (1 + wp.SPLIT_TOLERANCE)) - 1
    over = bound - min(inside, bound - math.ceil(wp.SPLIT_TOLERANCE_S * 1000) * len(pads) - 1)
    shares = [over * pad // span for pad in pads]
    shares[pads.index(max(pads))] += over - sum(shares)
    tests = tuple((f"{GROUP_PREFIX}{k}", Thread(GROUP_PREFIX[: wp.TEST_THREAD_NAME_BYTES], k,
                                               (Seg("park", ((pad, 0, pad),), leaf="__psynch_cvwait"),)), -share)
                  for k, (pad, share) in enumerate(zip(pads, shares)))
    return Scenario(sc.tests + tests, sc.background, sc.test_threads)


@settings(max_examples=20, deadline=None)
@example(sc=MERGED_IDLE, pads=[5000, 5000], inside=1)
@given(sc=scenarios(), pads=st.lists(st.integers(3000, 10000), min_size=2, max_size=4), inside=st.integers(1, 100))
def test_a_group_of_tests_longer_than_nextest_within_the_two_percent_tolerance_passes(sc, pads, inside):
    assume(len(sc.tests) + len(pads) <= len(BODIES))
    rc, out, err = run_cli(add_inside_two_percent_group(sc, pads, inside))
    assert rc == 0 and err == "", (rc, err)


@settings(max_examples=20, deadline=None)
@example(sc=MERGED_IDLE, ms=[1, 99])
@given(sc=scenarios(), ms=st.lists(st.integers(1, 99), min_size=2, max_size=4))
def test_a_threadless_group_with_every_test_under_the_unprofiled_bound_lists_them_unprofiled(sc, ms):
    assume(len(sc.tests) + len(ms) <= len(BODIES))
    group = add_threadless_group(sc, ms)
    assert_matches(group, analyze(group))


@st.composite
def symbol_tables(draw):
    """Non-overlapping symbol ranges (size 0 included), some starts known exactly, and addresses at each range edge."""
    gaps = draw(st.lists(st.integers(1, 40), min_size=1, max_size=6))
    starts = [0x1000 + sum(gaps[: k + 1]) for k in range(len(gaps))]
    ends = starts[1:] + [starts[-1] + 41]
    ranges = [(s, draw(st.integers(0, e - s)), f"sym{k}") for k, (s, e) in enumerate(zip(starts, ends))]
    exact = draw(st.lists(st.sampled_from(range(len(ranges))), unique=True))
    edges = sorted({a for s, size, _ in ranges for a in (s - 1, s, s + 1, s + size - 1, s + size, s + max(size, 1))})
    return ranges, exact, draw(st.lists(st.sampled_from(edges), min_size=1, max_size=8))


@settings(max_examples=100, deadline=None)
@example(table=([(0x1001, 0, "sym0"), (0x1002, 8, "sym1")], [], [0x1000, 0x1001, 0x1002, 0x1005, 0x100a]))
@given(table=symbol_tables())
def test_an_address_takes_the_name_of_the_symbol_range_that_holds_it(table):
    ranges, exact, addresses = table
    order = list(reversed(range(len(ranges))))
    syms = {"string_table": [ranges[k][2] for k in order],
            "data": [{"debug_name": "lib.dylib", "known_addresses": [[ranges[k][0], order.index(k)] for k in exact],
                      "symbol_table": [{"rva": ranges[k][0], "size": ranges[k][1], "symbol": i} for i, k in enumerate(order)]}]}
    symbols = wp.Symbols(syms, set())
    for a in addresses:
        holds = [name for s, size, name in ranges if s <= a < s + max(size, 1)]
        want = holds[0] if holds else f"lib.dylib+{a:#x}"
        assert symbols.name("lib.dylib", a) == want, (a, symbols.name("lib.dylib", a), want)
        assert (("lib.dylib", a) in symbols.unnamed) == (not holds), (a, symbols.unnamed)


def edit_resources(profile, root):
    """Each thread's resource table in reverse order, and the root frame with resource `root` (no library)."""
    for t in profile["threads"]:
        libs, res = t["resourceTable"]["lib"], t["funcTable"]["resource"]
        t["resourceTable"]["lib"] = libs[::-1]
        t["funcTable"]["resource"] = [root if f == 0 else len(libs) - 1 - r for f, r in enumerate(res)]
    return profile


@settings(max_examples=40, deadline=None, report_multiple_bugs=False)
@example(sc=MERGED_IDLE, root=-1)
@example(sc=MERGED_IDLE, root=None)
@given(sc=scenarios(), root=st.sampled_from((-1, None)))
def test_resource_order_changes_no_number_and_a_frame_without_resource_is_unnamed(sc, root):
    base = numbers(analyze(sc))
    profile, syms, log = build(sc)
    got = numbers(wp.analyze(edit_resources(profile, root), syms, log, list(MEMBERS), sc.test_threads))
    assert got[:-1] == base[:-1], (got, base)
    assert got[-1] == base[-1] + (1 if base[0] else 0), (got[-1], base[-1])


def rename_libs(profile, syms, names):
    for lib in profile["libs"]:
        lib["debugName"] = names.get(lib["debugName"], lib["debugName"])
    for t in profile["threads"]:
        t["processName"] = names.get(t["processName"], t["processName"])
    for d in syms["data"]:
        d["debug_name"] = names.get(d["debug_name"], d["debug_name"])


@settings(max_examples=40, deadline=None)
@example(sc=MERGED_IDLE, bin_name=f"zz-{BIN}", unsymbolized="aa-unsymbolized.dylib")
@given(sc=scenarios(), bin_name=st.sampled_from((f"aa-{BIN}", f"zz-{BIN}")),
       unsymbolized=st.sampled_from(("aa-unsymbolized.dylib", "zz-unsymbolized.dylib")))
def test_library_names_on_either_side_of_the_kernel_library_change_no_number(sc, bin_name, unsymbolized):
    names = {BIN: bin_name, UNSYMBOLIZED: unsymbolized}
    tests, unprofiled, sites, site_tests, *rest = numbers(analyze(sc))
    profile, syms, log = build(sc)
    rename_libs(profile, syms, names)
    moved = lambda site: wp.Site(names.get(site.lib, site.lib), site.symbol, site.address, site.kind)
    want = (tests, unprofiled, {moved(k): v for k, v in sites.items()}, {moved(k): v for k, v in site_tests.items()}, *rest)
    assert numbers(wp.analyze(profile, syms, log, [*MEMBERS, "integration"], sc.test_threads)) == want


def twin_thread(name):
    """An edit that gives the test thread `name` a second thread of the same name."""
    def edit(profile, syms, log):
        profile["threads"].append(copy.deepcopy(next(t for t in profile["threads"] if t["name"] == name)))
        return profile, syms, log
    return edit


@settings(max_examples=20, deadline=None)
@example(sc=MERGED_IDLE, sampled=True, outside=7)
@example(sc=MERGED_IDLE, sampled=False, outside=100)
@given(sc=scenarios(), sampled=st.booleans(), outside=st.integers(100, 5000))
def test_a_test_with_two_threads_of_its_name_fails_the_run(sc, sampled, outside):
    segs_ = MERGED_IDLE.tests[0][1].segs if sampled else ()
    sc = Scenario(sc.tests + (("suite::twin::t0", Thread("suite::twin::t0", 0, segs_), outside),), sc.background,
                  sc.test_threads)
    assume(len(sc.tests) <= len(BODIES))
    assert_refused(run_cli(sc, edit=twin_thread("suite::twin::t0")), f"{2 if sampled else 0} threads for 1 tests")


def busiest(sc):
    """The most test threads that run at one thread's start: the slots a run needs for these threads."""
    spans = [(t.start, t.start + span_ms(t)) for _, t, _ in sc.tests if t is not None and t.segs]
    return max([sum(1 for b, c in spans if b <= a < c) for a, _ in spans], default=1)


STAGGERED = Scenario(tuple((f"suite::mod{k}::test_{k}", Thread(f"suite::mod{k}::test_{k}", start,
                                                               (Seg("park", ((span, 0, span),), leaf="__psynch_cvwait"),)), 5)
                           for k, (start, span) in enumerate(((0, 10), (5, 15), (12, 18)))), (), 2)


@settings(max_examples=60, deadline=None)
@example(sc=STAGGERED)
@given(sc=scenarios())
def test_tail_rows_start_at_the_last_start_that_fills_exactly_every_slot(sc):
    sc = Scenario(sc.tests, sc.background, busiest(sc))
    assert_matches(sc, analyze(sc))



@settings(max_examples=60, deadline=None)
@example(sc=MERGED_IDLE)
@example(sc=STAGGERED)
@given(sc=scenarios())
def test_each_site_counts_its_threads_and_tail_seconds_as_drawn(sc):
    want = expected(sc)[5]
    got = analyze(sc).site_tests
    assert got.keys() == want.keys(), (sorted(got, key=repr), sorted(want, key=repr))
    bad = {s: (got[s], v) for s, v in want.items() if got[s][0] != v[0] or not close(got[s][1], v[1])}
    assert not bad, bad

EXACT_TWO_PERCENT = ((5967, 117), (6375, 125), (6783, 133))
ULP_SIDES = {"below": -math.inf, "on": None, "above": math.inf}


def one_ulp(x, side):
    return x if ULP_SIDES[side] is None else math.nextafter(x, ULP_SIDES[side])


def span_s(deltas):
    times = [sum(deltas[:k + 1]) for k in range(len(deltas))]
    return (times[-1] - times[0]) / 1000.0


@settings(max_examples=10, deadline=None)
@example(sc=MERGED_IDLE, exact=(6375, 125), side="below")
@example(sc=MERGED_IDLE, exact=(6375, 125), side="on")
@example(sc=MERGED_IDLE, exact=(6375, 125), side="above")
@given(sc=scenarios(), exact=st.sampled_from(EXACT_TWO_PERCENT), side=st.sampled_from(sorted(ULP_SIDES)))
def test_a_test_at_the_two_percent_split_tolerance_passes_and_one_ulp_over_fails(sc, exact, side):
    pad, over = exact
    nextest = float(f"{(pad - over) / 1000:8.3f}")
    assert nextest - pad / 1000 == -wp.SPLIT_TOLERANCE * nextest, exact
    span = one_ulp(pad / 1000, side)

    def edit(profile, syms, log):
        deltas = next(th for th in profile["threads"] if th["name"] == "suite::long::s0")["samples"]["timeDeltas"]
        step = math.inf if span_s(deltas) < span else -math.inf
        for _ in range(64):
            if span_s(deltas) == span:
                return profile, syms, log
            deltas[-1] = math.nextafter(deltas[-1], step)
        raise AssertionError(f"no last time delta gives a span of {span!r} s")

    thread = Thread("suite::long::s0", 0, (Seg("park", ((pad, 0, pad),), leaf="__psynch_cvwait"),))
    result = run_cli(Scenario(sc.tests + (("suite::long::s0", thread, -over),), sc.background, sc.test_threads), edit=edit)
    if side == "above":
        assert_refused(result, "its threads span")
    else:
        rc, out, err = result
        assert rc == 0 and err == "", (rc, err)


EXACT_MISSED_SHARE = ((1900, 100), (2242, 118), (7942, 418))


@settings(max_examples=10, deadline=None)
@example(sc=MERGED_IDLE, exact=(2242, 118), side="below")
@example(sc=MERGED_IDLE, exact=(1900, 100), side="on")
@example(sc=MERGED_IDLE, exact=(1900, 100), side="above")
@given(sc=scenarios(), exact=st.sampled_from(EXACT_MISSED_SHARE), side=st.sampled_from(sorted(ULP_SIDES)))
def test_missed_tests_at_their_bound_pass_and_one_ulp_over_fail(sc, exact, side):
    """A missed test of exactly 100 ms one ulp lower would be unprofiled, so the below side needs a longer one."""
    group, missed = exact
    assume(side != "below" or missed > 100)
    as_logged = lambda ms: float(f"{ms / 1000:8.3f}")
    assert as_logged(missed) == wp.MISSED_MAX_SHARE * (as_logged(group) + as_logged(missed)), exact
    logged = one_ulp(as_logged(missed), side)
    name, thread, _ = sc.tests[0]
    assume(thread is not None and all(seg.leaf not in UNKNOWN_LEAVES for seg in thread.segs))

    def edit(profile, syms, log):
        line = next(l for l in log.splitlines() if l.endswith(" suite::missed::m0"))
        return profile, syms, log.replace(line, re.sub(r"\[\s*[0-9.]+s\]", f"[{logged!r}s]", line))

    sc = Scenario(((name, thread, group - span_ms(thread)), ("suite::missed::m0", Thread("suite::missed::m0", 0, ()), missed)),
                  sc.background, sc.test_threads)
    result = run_cli(sc, edit=edit)
    if side == "above":
        assert_refused(result, "missed by samply")
    else:
        rc, out, err = result
        assert rc == 0 and err == "", (rc, err)


@settings(max_examples=40, deadline=None)
@example(sc=MERGED_IDLE, kind="missed")
@example(sc=MERGED_IDLE, kind="unclassified")
@given(sc=scenarios(), kind=st.sampled_from(("missed", "unclassified", "none")))
def test_each_rendered_share_is_its_seconds_over_its_whole(sc, kind):
    sc = at_bound(sc, kind, False) if kind != "none" else sc
    tests, _, missed, unclassified, sites, site_tests, _, _, _, g = expected(sc)
    text = wp.render(analyze(sc), {})

    def shown(got, want, decimals):
        assert abs(float(got) - want) <= 0.5 * 10 ** -decimals + 1e-6, (got, want)

    pct = lambda line: re.search(r"\(([0-9.]+)%\)", line).group(1)
    line_of = lambda start: next(l for l in text.splitlines() if l.startswith(start))
    shown(pct(line_of("missed by samply")), 100 * sum(missed.values()) / g, 2)
    shown(pct(line_of("unclassified kernel leaves")), 100 * sum(unclassified.values()) / g, 2)
    cpu, no_function = expected_cpu(sc)
    printed = re.search(r"([0-9.]+) s, in no own function .*: ([0-9.]+) s \(([0-9.]+)%\)$", line_of("computing time of all threads"))
    shown(printed.group(1), cpu, 3)
    shown(printed.group(2), no_function, 3)
    shown(printed.group(3), 100 * no_function / cpu if cpu else 0.0, 1)
    parts = dict(re.findall(r"(\w+) [0-9.]+ \(([0-9.]+)%\)", line_of("parts")))
    assert parts.keys() == set(wp.CATEGORIES), parts
    for c in wp.CATEGORIES:
        shown(parts[c], 100 * sum(parts_of[c] for _, _, parts_of, _ in tests.values()) / g, 1)
    rows = text.split("## Wait sites")[1].split("\n\n")[0].splitlines()[2:]
    by_row = {(site.kind, site.symbol): site for site in sites}
    blocked, cum = sum(sites.values()), 0.0
    for row in rows:
        _, _, share, cum_pct, _, tail, kind_, _, symbol = row.split("\t")
        site = by_row[(kind_, symbol)]
        cum += sites[site]
        shown(share, 100 * sites[site] / g, 2)
        shown(cum_pct, 100 * cum / blocked, 1)
        shown(tail, 100 * site_tests[site][1] / sites[site], 0)
    assert len(rows) == len(sites), (rows, sites)


NINE_TESTS = Scenario(
    tuple((f"suite::mod{k}::test_{k}",
           Thread(f"suite::mod{k}::test_{k}", k, (Seg("userspace", ((1, 0, 1),), body=False, leaf="__commpage_gettimeofday"),)),
           0) for k in range(MAX_SAMPLED_TESTS))
    + tuple((f"suite::fast::t{k}", None, 1) for k in range(MAX_FAST_TESTS))
    + tuple((f"suite::unsampled::u{k}", Thread(f"suite::unsampled::u{k}", 0, ()), 1) for k in range(MAX_UNSAMPLED_TESTS)),
    (), 1)


def at_bound_spread(sc, kind, above, n):
    """at_bound with its missed time spread over n missed tests, or its unclassified leaf time over n unknown leaves."""
    sc = at_bound(sc, kind, above)
    if kind == "missed":
        x = sc.tests[-1][2]
        assume(x // n >= wp.UNPROFILED_BELOW_S * 1000)
        parts = [x // n + (x % n if k == 0 else 0) for k in range(n)]
        return Scenario(sc.tests[:-1] + tuple((f"suite::missed::bound{k}", Thread(f"suite::missed::bound{k}", 0, ()), p)
                                              for k, p in enumerate(parts)), sc.background, sc.test_threads)
    name, thread, outside = sc.tests[0]
    x = thread.segs[-1].samples[0][0]
    parts = [x // n + (x % n if k == 0 else 0) for k in range(n)]
    leaves = tuple(Seg("sync", ((p, 0, p),), helper=0, leaf=UNKNOWN_LEAVES[k]) for k, p in enumerate(parts))
    return Scenario(((name, Thread(thread.name, thread.start, thread.segs[:-1] + leaves), outside),) + sc.tests[1:],
                    sc.background, sc.test_threads)


@settings(max_examples=40, deadline=None)
@example(sc=MERGED_IDLE, kind="missed", above=True, n=2)
@example(sc=MERGED_IDLE, kind="unclassified", above=True, n=3)
@example(sc=MERGED_IDLE, kind="missed", above=False, n=2)
@example(sc=MERGED_IDLE, kind="unclassified", above=False, n=3)
@example(sc=NINE_TESTS, kind="missed", above=False, n=2)
@given(sc=scenarios(), kind=st.sampled_from(("missed", "unclassified")), above=st.booleans(), n=st.integers(2, MAX_SPREAD))
def test_missed_tests_and_unclassified_leaves_of_several_names_fail_the_run_only_over_their_summed_bound(sc, kind, above, n):
    sc = at_bound_spread(sc, kind, above, n)
    if not above:
        assert_matches(sc, analyze(sc))
        return
    assert_refused(run_cli(sc), "missed by samply" if kind == "missed" else "unclassified kernel leaves")


@settings(max_examples=20, deadline=None)
@example(sc=MERGED_IDLE, kind="missed", n=2)
@example(sc=MERGED_IDLE, kind="unclassified", n=3)
@given(sc=scenarios(), kind=st.sampled_from(("missed", "unclassified")), n=st.integers(2, MAX_SPREAD))
def test_the_rendered_missed_and_unclassified_totals_sum_every_name(sc, kind, n):
    sc = at_bound_spread(sc, kind, False, n)
    _, _, missed, unclassified, _, _, _, _, _, _ = expected(sc)
    start, parts = ("missed by samply", missed) if kind == "missed" else ("unclassified kernel leaves", unclassified)
    line = next(l for l in wp.render(analyze(sc), {}).splitlines() if l.startswith(start))
    got = float(re.search(r": \d+, ([0-9.]+) s", line).group(1))
    assert len(parts) == n and abs(got - sum(parts.values())) <= 0.0005 + 1e-6, \
        f"rendered {start} total {got} s, summed {sum(parts.values()):.3f} s over {len(parts)} names"


@settings(max_examples=10, deadline=None)
@example(sc=MERGED_IDLE)
@given(sc=scenarios())
def test_a_missing_syms_file_fails_the_run(sc):
    assert_refused(run_cli(sc, with_syms=False), "missing syms file")


@settings(max_examples=10, deadline=None)
@example(sc=MERGED_IDLE, data=None)
@given(sc=scenarios(), data=st.data())
def test_a_test_with_two_status_lines_fails_the_run(sc, data):
    k = data.draw(st.integers(0, len(sc.tests) - 1)) if data is not None else 0
    at = data.draw(st.integers(k + 1, len(sc.tests))) if data is not None else 1

    def edit(profile, syms, log):
        lines = log.splitlines()
        return profile, syms, "\n".join(lines[:at] + [lines[k]] + lines[at:]) + "\n"
    assert_refused(run_cli(sc, edit=edit), f"test {sc.tests[k][0]} has two status lines in the log")


@settings(max_examples=10, deadline=None)
@example(sc=MERGED_IDLE, noise=())
@given(sc=scenarios(), noise=st.lists(st.sampled_from(("", "   Compiling my-crate v0.1.0", "------------",
                                                         "        START             my-crate::t suite::a::b")),
                                      max_size=3).map(tuple))
def test_a_log_without_a_status_line_fails_the_run(sc, noise):
    def edit(profile, syms, log):
        return profile, syms, "\n".join(noise + (log.splitlines()[-1],)) + "\n"
    assert_refused(run_cli(sc, edit=edit), "the log has no test status line")


@settings(max_examples=10, deadline=None)
@example(sc=MERGED_IDLE, lib=KERNEL)
@example(sc=MERGED_IDLE, lib=BIN)
@given(sc=scenarios(), lib=st.sampled_from((BIN, KERNEL)))
def test_syms_without_data_for_a_profiled_library_fail_the_run(sc, lib):
    assume(any(f[0] == lib for seg in sc.tests[0][1].segs for f in stack_of(seg, BODIES[0])))

    def edit(profile, syms, log):
        return profile, {**syms, "data": [d for d in syms["data"] if d["debug_name"] != lib]}, log
    assert_refused(run_cli(sc, edit=edit), f"the syms file has no data for library {lib}")


@settings(max_examples=10, deadline=None)
@example(sc=MERGED_IDLE, data=None)
@given(sc=scenarios(), data=st.data())
def test_a_test_thread_sample_without_a_stack_fails_the_run(sc, data):
    length = len(build(sc)[0]["threads"][0]["samples"]["stack"])
    assume(length > 1)
    i = data.draw(st.integers(1, length - 1)) if data is not None else 1

    def edit(profile, syms, log):
        profile["threads"][0]["samples"]["stack"][i] = None
        return profile, syms, log
    assert_refused(run_cli(sc, edit=edit), f"sample {i} of thread {sc.tests[0][1].name} has no stack")


def fake_tools(d, otool_out, atos_extra=0):
    """`otool` that prints otool_out and `atos` that prints one line per address plus atos_extra, in dir d."""
    (d / "otool").write_text(f"#!/bin/sh\nprintf '%s' '{otool_out}'\n")
    (d / "atos").write_text("#!/bin/sh\n"
                            f"n=$(( $# - 5 + {atos_extra} ))\n"
                            "while [ $n -gt 0 ]; do echo 'f (in b) (/r/crates/my-crate/src/a.rs:1)'; n=$((n - 1)); done\n")
    for tool in ("otool", "atos"):
        (d / tool).chmod(0o755)


def has_bin_site(sc):
    return any(site.lib == BIN for site in analyze(sc).sites)


# One __TEXT vmaddr per item of the vmaddr class of TEXT_VMADDR, that item first, so a copy without it finds no vmaddr.
TEXT_SEGMENTS = tuple(f"  segname __TEXT\n   vmaddr 0x{c[0]}100000000\n" for c in classes("TEXT_VMADDR")[0])
TEXT_SEGMENT = TEXT_SEGMENTS[0]


@settings(max_examples=10, deadline=None)
@example(sc=MERGED_IDLE, otool_out="")
@given(sc=scenarios(), otool_out=st.sampled_from(("", "  segname __TEXT\n", "  segname __DATA\n   vmaddr 0x100000000\n",
                                                  "  segname __TEXT\n   vmsize 0x4000\n   vmaddr 0x100000000\n")))
def test_a_dsym_without_a_text_vmaddr_fails_the_run(sc, otool_out):
    assume(has_bin_site(sc))
    with tempfile.TemporaryDirectory() as tmp:
        fake_tools(Path(tmp), otool_out)
        result = run_cli(sc, args=("--dsym", f"{BIN}={tmp}/bin.dwarf"), path_dir=tmp)
    assert_refused(result, f"otool -l {tmp}/bin.dwarf shows no __TEXT vmaddr")


@settings(max_examples=10, deadline=None)
@example(sc=MERGED_IDLE, extra=1)
@example(sc=MERGED_IDLE, extra=-1)
@given(sc=scenarios(), extra=st.integers(-3, 3).filter(bool))
def test_atos_output_with_another_line_count_fails_the_run(sc, extra):
    assume(has_bin_site(sc))
    with tempfile.TemporaryDirectory() as tmp:
        fake_tools(Path(tmp), TEXT_SEGMENT, extra)
        assert_refused(run_cli(sc, args=("--dsym", f"{BIN}={tmp}/bin.dwarf"), path_dir=tmp), "atos gave ")


def fake_atos_per_address(d, root, crate, k):
    """`atos` in dir d that prints, per address a, the line a - load address + k of a file under root/crates/crate."""
    (d / "atos").write_text("#!/bin/sh\nbase=$5\nshift 5\n"
                            f'for a in "$@"; do echo "f (in b) ({root}/crates/{crate}/src/a.rs:$(( $a - $base + {k} )))"; done\n')


def wait_site_rows(out):
    return [tuple(r.split("\t")[6:9]) for r in out.split("## Wait sites")[1].split("\n\n")[0].splitlines()[2:]]


@settings(max_examples=10, deadline=None)
@example(sc=MERGED_IDLE, root="/r", crate="my-crate", k=1, segment=TEXT_SEGMENTS[0])
@example(sc=MERGED_IDLE, root="/r", crate="my-crate", k=1, segment=TEXT_SEGMENTS[1])
@given(sc=scenarios(), root=st.sampled_from(("/r", "/Users/u/w/holon", "/private/tmp/b-1")),
       crate=st.sampled_from(("my-crate", "holon-core")), k=st.integers(1, 100000), segment=st.sampled_from(TEXT_SEGMENTS))
def test_a_dsym_with_matching_atos_output_gives_each_site_its_file_line(sc, root, crate, k, segment):
    assume(has_bin_site(sc))
    with tempfile.TemporaryDirectory() as tmp:
        fake_tools(Path(tmp), segment)
        fake_atos_per_address(Path(tmp), root, crate, k)
        rc, out, err = run_cli(sc, args=("--dsym", f"{BIN}={tmp}/bin.dwarf"), path_dir=tmp)
    assert rc == 0 and err == "", (rc, err)
    want = collections.Counter(
        (s.kind, f"crates/{crate}/src/a.rs:{s.address - 1 + k}" if s.lib == BIN else f"{s.lib}+{s.address:#x}", s.symbol)
        for s in analyze(sc).sites)
    assert collections.Counter(wait_site_rows(out)) == want, (wait_site_rows(out), want)


def fake_atos_some_without_line(d, bits):
    """`atos` in dir d that prints, for its i-th address, a line without file:line when bit i of `bits` is set, else a file:line."""
    (d / "atos").write_text("#!/bin/sh\nshift 5\ni=0\n"
                            f'for a in "$@"; do if [ $(( ({bits} >> i) & 1 )) -eq 1 ]; then echo "f (in b) + 4"; '
                            'else echo "f (in b) (/r/crates/my-crate/src/a.rs:1)"; fi; i=$((i + 1)); done\n')


@settings(max_examples=10, deadline=None)
@example(sc=MERGED_IDLE, bits=0b001)
@example(sc=MERGED_IDLE, bits=0b011)
@given(sc=scenarios(), bits=st.integers(1, 2 ** 12))
def test_the_header_counts_the_dsym_sites_without_file_line(sc, bits):
    n = sum(site.lib == BIN for site in analyze(sc).sites)
    without = sum((bits >> i) & 1 for i in range(n))
    assume(0 < without < n)
    with tempfile.TemporaryDirectory() as tmp:
        fake_tools(Path(tmp), TEXT_SEGMENT)
        fake_atos_some_without_line(Path(tmp), bits)
        rc, out, err = run_cli(sc, args=("--dsym", f"{BIN}={tmp}/bin.dwarf"), path_dir=tmp)
    assert rc == 0 and err == "", (rc, err)
    got = int(re.search(r"sites without file:line in a given DWARF file (\d+)", out).group(1))
    assert got == without, f"header counts {got} sites without file:line, atos gave {without} of {n}"


@settings(max_examples=10, deadline=None)
@example(sc=MERGED_IDLE, name="p.json")
@given(sc=scenarios(), name=st.sampled_from(("p.json", "p.gz", "p.json.gz.bak", "p", "p.json.GZ")))
def test_a_profile_name_without_json_gz_fails_the_run(sc, name):
    assert_refused(run_cli(sc, name=name), "does not end in .json.gz")


if __name__ == "__main__":
    for name, test in list(globals().items()):
        if name.startswith("test_"):
            test()
    print("OK")
