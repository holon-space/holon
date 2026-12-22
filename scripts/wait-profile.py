#!/usr/bin/env python3
"""Split the wall time of each test of a nextest run into on-CPU and wait time, and rank the waits.

Input: one samply profile recorded with cargo-nextest as the root process (`<p>.json.gz` and its
`<p>.json.syms.json` from `--unstable-presymbolicate`), the nextest log of the same run, and the
workspace member list (one crate name per word).

A sample stands for the interval since the previous sample of its thread: its wall time is its
`timeDeltas` entry and its CPU time is its `threadCPUDelta` entry. samply merges a run of equal
idle samples into the last one, and that sample's `timeDeltas` entry spans the run. The stack is
the one at the end of the interval.

A parked thread does not show what it waits for. Its wait goes to the last own code that used CPU on that thread,
and the row says so in its kind: "last own line before the wait".

Run: python3 scripts/wait-profile.py --members members.txt --log run.log --test-threads 16 run.json.gz
"""

import argparse
import bisect
import collections
import gzip
import json
import re
import subprocess
import sys
from dataclasses import dataclass, field

KERNEL_LIB = "libsystem_kernel.dylib"
WAIT_LEAVES = frozenset({
    "__psynch_cvwait", "__psynch_mutexwait", "__psynch_rw_rdlock", "__psynch_rw_wrlock", "__semwait_signal",
    "__ulock_wait", "__ulock_wait2", "kevent", "kevent64", "kevent_id", "mach_msg2_trap", "semaphore_timedwait_trap",
    "semaphore_wait_trap", "__select", "poll", "__wait4", "__workq_kernreturn", "flock",
})
SYSCALL_LEAVES = frozenset({
    "read", "pread", "write", "pwrite", "pwritev", "writev", "fsync", "__fcntl", "__fcntl_nocancel", "__open",
    "__open_nocancel", "__openat", "openat", "close", "__close_nocancel", "__unlink", "__unlinkat", "__rename", "mkdir",
    "__getdirentries64", "stat", "lstat", "fstat", "fstatfs", "statfs", "__getattrlist", "readlink", "getentropy", "kqueue",
    "__psynch_cvsignal", "__psynch_cvbroad", "__psynch_mutexdrop", "semaphore_signal_trap", "__bsdthread_create",
    "_kernelrpc_mach_vm_deallocate_trap", "_kernelrpc_mach_vm_map_trap", "_kernelrpc_mach_vm_protect_trap",
    "ftruncate", "__fchmod", "fchmod", "fcntl", "rename", "symlink", "fclonefileat", "__mmap", "mach_vm_map", "__getpid",
    "__sysctl", "__ioctl", "socket", "setsockopt", "__bind", "__connect", "necp_client_action", "__ulock_wake",
    "__psynch_cvclrprepost", "unlinkat", "open$NOCANCEL", "__getsockname",
})
USERSPACE_LEAVES = frozenset({
    "mach_absolute_time", "mach_timebase_info", "__error", "__commpage_gettimeofday_internal", "swtch_pri",
    "semaphore_signal", "mach_vm_reclaim_try_cancel", "mach_vm_reclaim_try_enter", "__commpage_gettimeofday",
    "mach_vm_reclaim_is_reusable",
})
PARK_FRAME = re.compile(
    r"^<tokio::runtime::(park::(Inner|CachedParkThread)>::park|driver::Driver>::park|io::driver::Driver>::turn"
    r"|time::Driver>::park_|scheduler::current_thread::Context>::park|scheduler::multi_thread::park::Inner>::park_"
    r"|scheduler::multi_thread::worker::Context>::park_internal)"
)
FUTURE_BODY = re.compile(r"\{(closure|async_block)#\d+\}$")
CRATE_OF_SYMBOL = re.compile(r"[<&*\s(]*(?:dyn |mut |const )*([A-Za-z_][A-Za-z0-9_]*)")
TEST_BINARY_HASH = re.compile(r"-[0-9a-f]{16}$")
TEST_THREAD_NAME_BYTES = 63
STATUS_LINE = re.compile(
    r"^\s+(PASS|FAIL|FLAKY|TIMEOUT|LEAK|LEAK-FAIL|SIGSEGV|SIGABRT|SIGKILL|ABORT)\s+"
    r"\[\s*([0-9.]+)s\]\s+\(\s*\d+/\d+\)\s+(\S+)\s+(\S+)\s*$"
)
SPLIT_TOLERANCE = 0.02
NO_LINE = " (no line info)"
LAST_OWN_LINE = "last own line before the wait"
TEXT_VMADDR = re.compile(r"segname __TEXT\n\s+vmaddr (0x[0-9a-f]+)")
REPO_PATH = re.compile(r"^/.*?/(crates/)")
SPLIT_TOLERANCE_S = 0.05
UNPROFILED_BELOW_S = 0.1
MISSED_MAX_SHARE = 0.05
UNCLASSIFIED_MAX_SHARE = 0.01
THREAD_PARTS = ("on_cpu", "runnable", "blocked_sync", "blocked_async", "unattributed", "unclassified_leaf")
CATEGORIES = THREAD_PARTS + ("outside_thread",)


class WaitProfileError(Exception):
    pass


@dataclass(frozen=True)
class Site:
    lib: str
    symbol: str
    address: int
    kind: str


@dataclass
class TestSplit:
    """One test, or all tests whose names share the truncated thread name: their threads cannot be told apart."""

    name: str
    tests: int
    nextest_s: float
    seconds: dict = field(default_factory=lambda: dict.fromkeys(CATEGORIES, 0.0))
    cpu_over_wall_s: float = 0.0


@dataclass
class Result:
    tests: list
    unprofiled: dict
    missed: dict
    unclassified: dict
    sites: dict
    site_tests: dict
    leaves: dict
    background: dict
    tail_units: set
    group_seconds: float
    unnamed_frames: int
    cpu_s: float
    cpu_no_function_s: float


def parse_log(text):
    tests = {}
    for line in text.splitlines():
        if line.lstrip().startswith("Summary ["):
            break
        m = STATUS_LINE.match(line)
        if not m:
            continue
        name = m.group(4)
        if name in tests:
            raise WaitProfileError(f"test {name} has two status lines in the log")
        tests[name] = float(m.group(2))
    if not tests:
        raise WaitProfileError("the log has no test status line")
    return tests


def crate_of(symbol):
    m = CRATE_OF_SYMBOL.match(symbol)
    return m.group(1) if m else None


class Symbols:
    def __init__(self, syms, required):
        table = syms["string_table"]
        self.required = required
        self.unnamed = set()
        self.libs = {}
        for d in syms["data"]:
            entries = d["symbol_table"]
            exact = {a: table[entries[i]["symbol"]] for a, i in d["known_addresses"]}
            ranges = sorted((e["rva"], e["size"], table[e["symbol"]]) for e in entries)
            self.libs[d["debug_name"]] = (exact, [r[0] for r in ranges], ranges)

    def name(self, lib, address):
        if lib not in self.libs:
            if lib == KERNEL_LIB or lib in self.required:
                raise WaitProfileError(f"the syms file has no data for library {lib}")
            return f"{lib}+{address:#x}"
        exact, starts, ranges = self.libs[lib]
        if address in exact:
            return exact[address]
        i = bisect.bisect_right(starts, address) - 1
        if i < 0 or address >= ranges[i][0] + max(ranges[i][1], 1):
            self.unnamed.add((lib, address))
            return f"{lib}+{address:#x}"
        return ranges[i][2]


class StackInfo:
    """Per stack index: the leaf, the deepest own-crate frame, the deepest own future body, and whether the
    thread parks in the async runtime below every own frame."""

    def __init__(self, thread, libs, symbols, own_crates):
        stacks, frames, funcs, res = (thread[k] for k in ("stackTable", "frameTable", "funcTable", "resourceTable"))
        n = stacks["length"]
        self.leaf = [None] * n
        self.own = [None] * n
        self.future = [None] * n
        self.park = [False] * n
        for s in range(n):
            f = stacks["frame"][s]
            r = funcs["resource"][frames["func"][f]]
            address = frames["address"][f]
            if r is None or r < 0:
                lib, symbol = "?", f"?+{address:#x}"
                symbols.unnamed.add((lib, address))
            else:
                lib = libs[res["lib"][r]]["debugName"]
                symbol = symbols.name(lib, address)
            prefix = stacks["prefix"][s]
            up = prefix is not None
            self.leaf[s] = (lib, symbol)
            own_here = crate_of(symbol) in own_crates
            here = Site(lib, symbol, address, "")
            self.own[s] = here if own_here else (self.own[prefix] if up else None)
            self.future[s] = here if own_here and FUTURE_BODY.search(symbol) else (self.future[prefix] if up else None)
            if PARK_FRAME.match(symbol):
                self.park[s] = True
            elif not own_here and up:
                self.park[s] = self.park[prefix]


def thread_times(samples):
    times, t = [], 0.0
    for d in samples["timeDeltas"]:
        t += d
        times.append(t)
    return times


def find_test_threads(threads, tests):
    """Group tests by thread name; one thread per test, as nextest runs each test in its own process.

    Returns the groups, the tests too short to show a thread, and the tests whose threads samply never sampled."""
    by_prefix = collections.defaultdict(list)
    for name in tests:
        by_prefix[name[:TEST_THREAD_NAME_BYTES]].append(name)
    found, empty = collections.defaultdict(list), collections.Counter()
    for i, t in enumerate(threads):
        if t["name"] in by_prefix:
            if t["samples"]["length"] > 0:
                found[t["name"]].append(i)
            else:
                empty[t["name"]] += 1
    groups, unprofiled, missed = {}, {}, {}
    for prefix, names in by_prefix.items():
        if not found[prefix] and all(tests[n] < UNPROFILED_BELOW_S for n in names):
            unprofiled.update((n, tests[n]) for n in names)
        elif not found[prefix] and empty[prefix] == len(names):
            missed.update((n, tests[n]) for n in names)
        elif len(found[prefix]) != len(names):
            raise WaitProfileError(
                f"thread name {prefix!r}: {len(found[prefix])} threads for {len(names)} tests {sorted(names)}")
        else:
            groups[prefix] = (sorted(names), found[prefix])
    return groups, unprofiled, missed


def cpu_seconds(thread, info):
    """The CPU time of a thread, and the part of it in no own function: no own frame, or parked below every own frame."""
    smp = thread["samples"]
    total = no_function = 0.0
    for s, cpu in zip(smp["stack"][1:], smp["threadCPUDelta"][1:]):
        if not cpu:
            continue
        total += cpu / 1e6
        if s is None or info.park[s] or info.own[s] is None:
            no_function += cpu / 1e6
    return total, no_function


def split_thread(thread, thread_id, info, split, sites, site_tests, leaves):
    smp = thread["samples"]
    stack, cpu_us, deltas = smp["stack"], smp["threadCPUDelta"], smp["timeDeltas"]
    last_poll = None
    for i in range(1, smp["length"]):
        wall = deltas[i]
        s = stack[i]
        if s is None:
            raise WaitProfileError(f"sample {i} of thread {thread['name']} has no stack")
        cpu = min(cpu_us[i] / 1000.0, wall)
        split.cpu_over_wall_s += (cpu_us[i] / 1000.0 - cpu) / 1000.0
        off = wall - cpu
        split.seconds["on_cpu"] += cpu / 1000.0
        if cpu > 0 and not info.park[s] and info.own[s] is not None:
            last_poll = info.future[s] or info.own[s]
        if off <= 0:
            continue
        lib, leaf = info.leaf[s]
        if lib != KERNEL_LIB or leaf in USERSPACE_LEAVES:
            split.seconds["runnable"] += off / 1000.0
            continue
        leaves[leaf] += off / 1000.0
        if leaf not in WAIT_LEAVES and leaf not in SYSCALL_LEAVES:
            split.seconds["unclassified_leaf"] += off / 1000.0
            continue
        if info.park[s]:
            category, own, kind = "blocked_async", last_poll, LAST_OWN_LINE
        else:
            category, own, kind = "blocked_sync", info.own[s], leaf
        if own is None:
            split.seconds["unattributed"] += off / 1000.0
            continue
        site = Site(own.lib, own.symbol, own.address, kind)
        split.seconds[category] += off / 1000.0
        sites[site] += off / 1000.0
        site_tests[site][thread_id] += off / 1000.0


def tail_threads(spans, test_threads):
    """Test threads still running at the last start that made all test slots busy, and later ones: these end the group."""
    events = sorted([(a, 1) for a, _ in spans.values()] + [(b, -1) for _, b in spans.values()])
    running, last_full = 0, None
    for t, d in events:
        running += d
        if d > 0 and running >= test_threads:
            last_full = t
    if last_full is None:
        return frozenset(spans)
    return frozenset(i for i, (_, end) in spans.items() if end > last_full)


def analyze(profile, syms, log_text, members, test_threads):
    tests = parse_log(log_text)
    threads = profile["threads"]
    binaries = {t["processName"] for t in threads}
    own_crates = {m.replace("-", "_") for m in members}
    own_crates |= {TEST_BINARY_HASH.sub("", b).replace("-", "_") for b in binaries if TEST_BINARY_HASH.search(b)}
    symbols = Symbols(syms, binaries)
    groups, unprofiled, missed = find_test_threads(threads, tests)
    sites, leaves = collections.Counter(), collections.Counter()
    site_tests = collections.defaultdict(collections.Counter)
    splits, spans, unit_of = [], {}, {}
    cpu = []
    for prefix in sorted(groups):
        names, thread_ids = groups[prefix]
        label = names[0] if len(names) == 1 else f"{prefix}* ({len(names)} tests)"
        split = TestSplit(label, len(names), sum(tests[n] for n in names))
        thread_s = 0.0
        for i in thread_ids:
            t = threads[i]
            times = thread_times(t["samples"])
            spans[i] = (times[0], times[-1])
            unit_of[i] = label
            thread_s += (times[-1] - times[0]) / 1000.0
            info = StackInfo(t, profile["libs"], symbols, own_crates)
            split_thread(t, i, info, split, sites, site_tests, leaves)
            cpu.append(cpu_seconds(t, info))
        split.seconds["outside_thread"] = split.nextest_s - thread_s
        if split.seconds["outside_thread"] < -max(SPLIT_TOLERANCE * split.nextest_s, SPLIT_TOLERANCE_S * split.tests):
            raise WaitProfileError(
                f"test {label}: its threads span {thread_s:.3f} s, nextest says {split.nextest_s:.3f} s "
                f"(over {SPLIT_TOLERANCE:.0%} and over {SPLIT_TOLERANCE_S} s per test)")
        splits.append(split)
    unnamed_frames = len(symbols.unnamed)
    background = collections.defaultdict(lambda: [0, 0.0, 0.0])
    for i, t in enumerate(threads):
        if i in spans or t["samples"]["length"] == 0:
            continue
        times = thread_times(t["samples"])
        b = background[t["name"]]
        b[0] += 1
        b[1] += (times[-1] - times[0]) / 1000.0
        cpu.append(cpu_seconds(t, StackInfo(t, profile["libs"], symbols, own_crates)))
        b[2] += cpu[-1][0]
    group_s = sum(tests.values())
    if group_s == 0:
        raise WaitProfileError(f"summed test time 0.000 s over {len(tests)} tests: nothing to profile")
    for what, part, cap in (("tests missed by samply", sum(missed.values()), MISSED_MAX_SHARE),
                            ("unclassified kernel leaves", sum(v for k, v in leaves.items()
                                                               if k not in WAIT_LEAVES and k not in SYSCALL_LEAVES),
                             UNCLASSIFIED_MAX_SHARE)):
        if part > cap * group_s:
            raise WaitProfileError(f"{what}: {part:.3f} s, over {cap:.0%} of the summed test time {group_s:.3f} s")
    tail = tail_threads(spans, test_threads)
    site_tail = {site: sum(secs for i, secs in per.items() if i in tail) for site, per in site_tests.items()}
    unclassified = {k: v for k, v in leaves.items() if k not in WAIT_LEAVES and k not in SYSCALL_LEAVES}
    known = {k: v for k, v in leaves.items() if k not in unclassified}
    return Result(splits, unprofiled, missed, unclassified, dict(sites),
                  {s: (len(per), site_tail[s]) for s, per in site_tests.items()},
                  known, dict(background), {unit_of[i] for i in tail}, group_s, unnamed_frames,
                  sum(c for c, _ in cpu), sum(n for _, n in cpu))


def resolve_lines(sites, dsyms):
    """file:line of each site through `atos` on the DWARF file of its binary; sites of other binaries keep none.

    Code without DWARF lines (thunks, outlined helpers) gets the NO_LINE mark; the header counts them."""
    lines = {}
    by_lib = collections.defaultdict(list)
    for site in sites:
        if site.lib in dsyms:
            by_lib[site.lib].append(site)
    for lib, group in by_lib.items():
        group.sort(key=lambda s: (s.address, s.kind))
        load_commands = subprocess.run(["otool", "-l", dsyms[lib]], check=True, capture_output=True, text=True).stdout
        m = TEXT_VMADDR.search(load_commands)
        if not m:
            raise WaitProfileError(f"otool -l {dsyms[lib]} shows no __TEXT vmaddr")
        base = int(m.group(1), 16)
        # The return address points after the call; one byte back lands on the call line.
        out = subprocess.run(
            ["atos", "-fullPath", "-o", dsyms[lib], "-l", hex(base)] + [hex(base + s.address - 1) for s in group],
            check=True, capture_output=True, text=True,
        ).stdout.splitlines()
        if len(out) != len(group):
            raise WaitProfileError(f"atos gave {len(out)} lines for {len(group)} addresses of {lib}")
        for site, line in zip(group, out):
            m = re.search(r"\(([^()]+:\d+)\)$", line)
            lines[site] = REPO_PATH.sub(r"\1", m.group(1)) if m else f"{site.lib}+{site.address:#x}{NO_LINE}"
    return lines


def render(result, lines):
    out = []
    g = result.group_seconds
    blocked = sum(result.sites.values())
    cat = {c: sum(s.seconds[c] for s in result.tests) for c in CATEGORIES}
    out.append(f"group: {sum(s.tests for s in result.tests)} profiled tests in {len(result.tests)} rows, "
               f"summed test time {g:.3f} s, tail rows {len(result.tail_units)}, "
               f"frame addresses outside every symbol {result.unnamed_frames}, "
               f"sites without file:line in a given DWARF file {sum(v.endswith(NO_LINE) for v in lines.values())}")
    out.append(f"unprofiled tests (under {UNPROFILED_BELOW_S} s, no sampled thread): "
               f"{len(result.unprofiled)}, {sum(result.unprofiled.values()):.3f} s")
    over = sum(s.cpu_over_wall_s for s in result.tests)
    out.append(f"CPU above the sample's wall time (clamped, not in on_cpu): {over:.3f} s")
    share = 100 * result.cpu_no_function_s / result.cpu_s if result.cpu_s else 0.0
    out.append(f"computing time of all threads: {result.cpu_s:.3f} s, in no own function (no own frame on the stack, "
               f"or parked below it): {result.cpu_no_function_s:.3f} s ({share:.1f}%)")
    missed = sum(result.missed.values())
    out.append(f"missed by samply (named thread with 0 samples, fails over {MISSED_MAX_SHARE:.0%}): "
               f"{len(result.missed)}, {missed:.3f} s ({100 * missed / g:.2f}%)"
               + "".join(f"; {n} {v:.3f} s" for n, v in sorted(result.missed.items())))
    unclassified = sum(result.unclassified.values())
    out.append(f"unclassified kernel leaves (in no leaf list, fails over {UNCLASSIFIED_MAX_SHARE:.0%}): "
               f"{len(result.unclassified)}, {unclassified:.3f} s ({100 * unclassified / g:.2f}%)"
               + "".join(f"; {k} {v:.3f} s" for k, v in sorted(result.unclassified.items())))
    out.append("parts (s, share of summed test time): " + ", ".join(
        f"{c} {cat[c]:.3f} ({100 * cat[c] / g:.1f}%)" for c in CATEGORIES))
    out.append("")
    out.append("## Wait sites (ranked by test-seconds blocked)")
    out.append("rank\tseconds\tshare%\tcum%blocked\ttests\ttail%\tkind\tsite\tsymbol")
    cum = 0.0
    ranked = sorted(result.sites.items(), key=lambda kv: (-round(kv[1], 9), kv[0].symbol, kv[0].address, kv[0].kind))
    for rank, (site, secs) in enumerate(ranked, 1):
        cum += secs
        n, tail_s = result.site_tests[site]
        where = lines.get(site, f"{site.lib}+{site.address:#x}")
        out.append(f"{rank}\t{secs:.3f}\t{100 * secs / g:.2f}\t{100 * cum / blocked:.1f}\t"
                   f"{n}\t{100 * tail_s / secs:.0f}\t{site.kind}\t{where}\t{site.symbol}")
    out.append("")
    out.append("## Blocked kernel leaves (test-seconds off CPU)")
    for leaf, secs in sorted(result.leaves.items(), key=lambda kv: (-round(kv[1], 9), kv[0])):
        out.append(f"{leaf}\t{secs:.3f}")
    out.append("")
    out.append("## Tests")
    out.append("test\ttests\tnextest_s\t" + "\t".join(CATEGORIES) + "\ttail")
    for s in sorted(result.tests, key=lambda s: (-s.nextest_s, s.name)):
        out.append(f"{s.name}\t{s.tests}\t{s.nextest_s:.3f}\t" + "\t".join(f"{s.seconds[c]:.3f}" for c in CATEGORIES)
                   + f"\t{'tail' if s.name in result.tail_units else '-'}")
    for name, secs in sorted(result.unprofiled.items()):
        out.append(f"{name}\t1\t{secs:.3f}\tunprofiled")
    for name, secs in sorted(result.missed.items()):
        out.append(f"{name}\t1\t{secs:.3f}\tmissed by samply")
    out.append("")
    out.append("## Background threads (context only, not ranked)")
    out.append("thread name\tcount\twall_s\tcpu_s")
    for name, (count, wall, cpu) in sorted(result.background.items(), key=lambda kv: (-round(kv[1][1], 9), kv[0])):
        out.append(f"{name}\t{count}\t{wall:.3f}\t{cpu:.3f}")
    return "\n".join(out) + "\n"


def load(profile_path):
    if not profile_path.endswith(".json.gz"):
        raise WaitProfileError(f"profile {profile_path} does not end in .json.gz")
    syms_path = profile_path[: -len(".json.gz")] + ".json.syms.json"
    try:
        syms_file = open(syms_path)
    except FileNotFoundError as e:
        raise WaitProfileError(f"missing syms file {syms_path}") from e
    with syms_file:
        syms = json.load(syms_file)
    with gzip.open(profile_path) as f:
        return json.load(f), syms


def main(argv):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("profile", help="samply <p>.json.gz; <p>.json.syms.json must sit beside it")
    ap.add_argument("--log", required=True, help="nextest log of the profiled tests")
    ap.add_argument("--members", required=True, help="file with the workspace member names")
    ap.add_argument("--test-threads", type=int, required=True)
    ap.add_argument("--dsym", action="append", default=[], metavar="BINARY=PATH",
                    help="DWARF file of a profiled binary, for file:line of its sites")
    a = ap.parse_args(argv)
    profile, syms = load(a.profile)
    with open(a.log) as f:
        log_text = f.read()
    with open(a.members) as f:
        members = f.read().split()
    result = analyze(profile, syms, log_text, members, a.test_threads)
    dsyms = dict(d.split("=", 1) for d in a.dsym)
    sys.stdout.write(render(result, resolve_lines(result.sites, dsyms)))


if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except WaitProfileError as e:
        sys.exit(f"wait-profile: {e}")
