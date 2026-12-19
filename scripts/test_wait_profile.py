#!/usr/bin/env python3
"""Property test of `wait-profile.py` on synthetic samply profiles whose split is known by construction.

The generator draws test threads as runs of samples with a meaning (on CPU, preempted, blocked in a
syscall, parked in the tokio runtime), with CPU deltas that may exceed the sample's wall time as samply's
do, and computes the expected split from that meaning, not from
the stacks.

Run: uv run --no-project --with hypothesis python scripts/test_wait_profile.py
WAIT_PROFILE_SCRIPT=<path> runs the properties against another copy of the script.
"""

import collections
import gzip
import importlib.util
import json
import math
import os
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

from hypothesis import assume, example, given, settings, strategies as st

SCRIPT = Path(os.environ.get("WAIT_PROFILE_SCRIPT") or Path(__file__).resolve().parent / "wait-profile.py")
_spec = importlib.util.spec_from_file_location("wait_profile", SCRIPT)
wp = importlib.util.module_from_spec(_spec)
sys.modules["wait_profile"] = wp
_spec.loader.exec_module(wp)

BIN = "integration-0123456789abcdef"
KERNEL = wp.KERNEL_LIB
UNSYMBOLIZED = "libunsymbolized.dylib"
LIBS = (BIN, KERNEL, UNSYMBOLIZED)
MEMBERS = ("my-crate", "other-member")
ROOT = (UNSYMBOLIZED, "")
FUTURES = ("my_crate::sync::converged::{closure#0}", "<my_crate::Store>::flush::{async_block#1}",
           "my_crate::boot::start::{closure#0}::{closure#2}")
HELPERS = ("<my_crate::Store>::get", "my_crate::io::replace_via_temp", "<my_crate::Store as my_crate::Port>::read")
BODIES = tuple(f"integration::suite::t{j}" for j in range(10))
BLOCK_ON = "<tokio::runtime::park::CachedParkThread>::block_on::<core::pin::Pin<&mut dyn core::future::Future>>"
PARKS = ("<tokio::runtime::park::Inner>::park", "<tokio::runtime::scheduler::multi_thread::park::Inner>::park_condvar",
         "<tokio::runtime::time::Driver>::park_internal")
CONDVAR = "<parking_lot::condvar::Condvar>::wait_until_internal"
FOREIGN = "<core::hash::sip::Hasher<core::hash::sip::Sip13Rounds> as core::hash::Hasher>::write"
SYS_WRAP = "std::sys::fs::unix::File::read"
WAITS = tuple(sorted(wp.WAIT_LEAVES))
SYSCALLS = tuple(sorted(wp.SYSCALL_LEAVES))
USERSPACE = tuple(sorted(wp.USERSPACE_LEAVES))
UNKNOWN_LEAF = "__made_up_wait"
BIN_SYMBOLS = FUTURES + HELPERS + BODIES + (BLOCK_ON,) + PARKS + (CONDVAR, FOREIGN, SYS_WRAP)
KERNEL_SYMBOLS = WAITS + SYSCALLS + USERSPACE + (UNKNOWN_LEAF,)
ADDRESS = {ROOT: 0x5000}
ADDRESS.update(((BIN, s), 0x10000 + k * 0x1000 + 0x24) for k, s in enumerate(BIN_SYMBOLS))
ADDRESS.update(((KERNEL, s), 0x20000 + k * 0x100 + 0x8) for k, s in enumerate(KERNEL_SYMBOLS))
LONG_PREFIX = "boot_suite::several_files_with_one_pages_name::an_id_line_written_by_"
BACKGROUND_NAMES = ("tokio-runtime-worker", "nextest-io", "loro-sync")
THRESHOLD = 1e-9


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


def stack_of(seg, body):
    path = [ROOT] + ([(BIN, body)] if seg.body else [])
    if seg.kind == "cpu":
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
        lines.append(f"        PASS [{ms / 1000:>8.3f}s] ({k:>3}/{len(sc.tests)}) holon-integration-tests::integration {name}")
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
                body = BODIES[j] if seg.body else None
                own = HELPERS[seg.helper] if seg.helper is not None else body
                for td, cpu, _ in seg.samples:
                    over += max(cpu - td, 0) / 1000
                    off = max(td - cpu, 0) / 1000
                    parts["on_cpu"] += min(cpu, td) / 1000
                    if seg.kind == "cpu":
                        poll = FUTURES[seg.future] if seg.future is not None else own
                        last = poll if cpu > 0 and poll is not None else last
                        parts["runnable"] += off
                        continue
                    if seg.kind != "park" and cpu > 0 and own is not None:
                        last = own
                    if seg.kind == "userspace" or off == 0:
                        parts["runnable"] += off
                        continue
                    if seg.leaf == UNKNOWN_LEAF:
                        parts["unclassified_leaf"] += off
                        unclassified[seg.leaf] += off
                        continue
                    leaves[seg.leaf] += off
                    target, kind, part = (last, "async-inferred", "blocked_async") if seg.kind == "park" else (
                        own, seg.leaf, "blocked_sync")
                    if target is None:
                        parts["unattributed"] += off
                        continue
                    site = wp.Site(BIN, target, ADDRESS[(BIN, target)], kind)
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
    for _ in range(draw(st.integers(1, 3))):
        if kind in ("sync", "park") and draw(st.booleans()):
            w = draw(st.integers(2, 10))
            samples.append((w, 0, w))
        else:
            td = draw(st.integers(1, 3))
            cpu = td if kind == "cpu" and draw(st.booleans()) else draw(st.integers(0, td + 2))
            samples.append((td, cpu, 1))
    leaf = {"cpu": st.none(), "userspace": st.sampled_from(USERSPACE), "sync": st.sampled_from(WAITS + SYSCALLS),
            "park": st.sampled_from(WAITS)}[kind]
    return Seg(kind, tuple(samples), body=draw(st.booleans()),
               future=draw(st.none() | st.integers(0, len(FUTURES) - 1)) if kind == "cpu" else None,
               helper=draw(st.none() | st.integers(0, len(HELPERS) - 1)) if kind != "park" else None,
               leaf=draw(leaf), park=draw(st.integers(0, len(PARKS) - 1)))


@st.composite
def scenarios(draw):
    n = draw(st.integers(1, 5))
    shared = draw(st.integers(0, min(n, 3)))
    names = [f"{LONG_PREFIX}{k}" for k in range(shared if shared >= 2 else 0)]
    names += [f"suite::mod{k}::test_{k}" for k in range(len(names), n)]
    starts = draw(st.lists(st.integers(0, 40), min_size=n, max_size=n, unique=True))
    tests = [(name, Thread(name[: wp.TEST_THREAD_NAME_BYTES], start, tuple(draw(st.lists(segs(), min_size=1, max_size=8)))),
              draw(st.integers(0, 50))) for name, start in zip(names, starts)]
    tests += [(f"suite::fast::t{k}", None, draw(st.integers(1, 99))) for k in range(draw(st.integers(0, 2)))]
    tests += [(f"suite::unsampled::u{k}", Thread(f"suite::unsampled::u{k}", 0, ()), draw(st.integers(1, 99)))
              for k in range(draw(st.integers(0, 2)))]
    background = tuple(Thread(draw(st.sampled_from(BACKGROUND_NAMES)), draw(st.integers(0, 40)),
                              tuple(draw(st.lists(segs(), min_size=1, max_size=4))))
                       for _ in range(draw(st.integers(0, 3))))
    return Scenario(tuple(tests), background, draw(st.integers(1, n + 1)))


def one_test(segs_, name="suite::merged::idle", outside=7):
    return Scenario(((name, Thread(name, 3, tuple(segs_)), outside),), (), 16)


MERGED_IDLE = one_test([
    Seg("cpu", ((2, 2, 1),), future=0),
    Seg("park", tuple((w, 0, w) for w in range(2, 11)), leaf="__psynch_cvwait"),
    Seg("sync", ((5, 0, 5), (1, 0, 1)), helper=1, leaf="__psynch_mutexwait"),
    Seg("cpu", ((1, 1, 1),), helper=2),
    Seg("park", ((10, 0, 10),), leaf="kevent", park=2),
])
CPU_OVER_WALL = one_test([
    Seg("cpu", ((2, 4, 1), (1, 1, 1)), future=0),
    Seg("sync", ((3, 5, 1),), helper=1, leaf="__psynch_mutexwait"),
])
SHARED_PREFIX = Scenario(tuple(
    (f"{LONG_PREFIX}{k}", Thread(LONG_PREFIX[: wp.TEST_THREAD_NAME_BYTES], 2 * k,
                                 (Seg("cpu", ((1, 1, 1),), future=k), Seg("park", ((4, 0, 4),), leaf="__psynch_cvwait"))), 5)
    for k in range(2)), (), 1)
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
            out.append(Seg(seg.kind, tuple(samples), seg.body, seg.future, seg.helper, seg.leaf, seg.park))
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
@example(sc=SHARED_PREFIX)
@example(sc=MISSED_PROCESS)
@example(sc=CPU_OVER_WALL)
@given(sc=scenarios())
def test_split_equals_drawn_ground_truth(sc):
    assert_matches(sc, analyze(sc))


@settings(max_examples=100, deadline=None)
@example(sc=MERGED_IDLE, extra=(Thread("tokio-runtime-worker", 0, (Seg("park", ((9, 0, 9),), leaf="kevent"),)),))
@given(sc=scenarios(), extra=st.lists(st.builds(Thread, st.sampled_from(BACKGROUND_NAMES), st.integers(0, 40),
                                                st.lists(segs(), min_size=1, max_size=4).map(tuple)),
                                      min_size=1, max_size=3).map(tuple))
def test_background_threads_and_split_samples_change_no_number(sc, extra):
    base = numbers(analyze(sc))
    assert numbers(analyze(Scenario(sc.tests, sc.background + extra, sc.test_threads))) == base
    assert numbers(analyze(split_samples(sc))) == base


@settings(max_examples=20, deadline=None)
@example(sc=MERGED_IDLE)
@given(sc=scenarios())
def test_same_input_gives_byte_identical_table(sc):
    first, second = run_cli(sc), run_cli(sc)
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


TEXT_SEGMENT = "  segname __TEXT\n   vmaddr 0x0000000100000000\n"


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
@example(sc=MERGED_IDLE, root="/r", crate="my-crate", k=1)
@given(sc=scenarios(), root=st.sampled_from(("/r", "/Users/u/w/holon", "/private/tmp/b-1")),
       crate=st.sampled_from(("my-crate", "holon-core")), k=st.integers(1, 100000))
def test_a_dsym_with_matching_atos_output_gives_each_site_its_file_line(sc, root, crate, k):
    assume(has_bin_site(sc))
    with tempfile.TemporaryDirectory() as tmp:
        fake_tools(Path(tmp), TEXT_SEGMENT)
        fake_atos_per_address(Path(tmp), root, crate, k)
        rc, out, err = run_cli(sc, args=("--dsym", f"{BIN}={tmp}/bin.dwarf"), path_dir=tmp)
    assert rc == 0 and err == "", (rc, err)
    want = collections.Counter(
        (s.kind, f"crates/{crate}/src/a.rs:{s.address - 1 + k}" if s.lib == BIN else f"{s.lib}+{s.address:#x}", s.symbol)
        for s in analyze(sc).sites)
    assert collections.Counter(wait_site_rows(out)) == want, (wait_site_rows(out), want)


@settings(max_examples=10, deadline=None)
@example(sc=MERGED_IDLE, name="p.json")
@given(sc=scenarios(), name=st.sampled_from(("p.json", "p.gz", "p.json.gz.bak", "p", "p.json.GZ")))
def test_a_profile_name_without_json_gz_fails_the_run(sc, name):
    assert_refused(run_cli(sc, name=name), "does not end in .json.gz")


if __name__ == "__main__":
    test_split_equals_drawn_ground_truth()
    test_background_threads_and_split_samples_change_no_number()
    test_same_input_gives_byte_identical_table()
    test_missed_tests_and_unclassified_leaves_fail_the_run_only_over_their_bound()
    test_a_truncated_name_without_a_thread_per_test_fails_the_run()
    test_a_test_without_any_thread_fails_the_run()
    test_threads_longer_than_nextest_time_beyond_the_tolerance_fail_the_run()
    test_threads_longer_than_nextest_time_within_the_tolerance_pass()
    test_a_group_of_tests_longer_than_nextest_within_the_per_test_tolerance_passes()
    test_a_group_of_tests_longer_than_nextest_beyond_the_per_test_tolerance_fails_the_run()
    test_a_missing_syms_file_fails_the_run()
    test_a_test_with_two_status_lines_fails_the_run()
    test_a_log_without_a_status_line_fails_the_run()
    test_syms_without_data_for_a_profiled_library_fail_the_run()
    test_a_test_thread_sample_without_a_stack_fails_the_run()
    test_a_dsym_without_a_text_vmaddr_fails_the_run()
    test_atos_output_with_another_line_count_fails_the_run()
    test_a_dsym_with_matching_atos_output_gives_each_site_its_file_line()
    test_a_profile_name_without_json_gz_fails_the_run()
    print("OK")
