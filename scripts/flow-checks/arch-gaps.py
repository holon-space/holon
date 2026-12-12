#!/usr/bin/env python3
"""Check that a lane which touches code marked as an architecture gap says what it did about the gap.

    uv run --no-project --with pyyaml python scripts/flow-checks/arch-gaps.py --base <rev> --summary <path> [--head <rev>]

Run from the repo or lane root. The registry docs/Architecture/gaps.yaml lists the gaps; a marker is a line
`// arch-gap: <ID>` directly above an item (fn, impl, struct, enum, trait) or inside it, and belongs to the smallest
such item. An item's span runs from the comment lines directly above it, through its attributes, to its closing brace.
The head is `--head`, else the summary's `Commit:` change. An item of the base tree is touched when a `-` line of the
base..head diff falls inside its span, an item of the head tree when a `+` line other than a marker line does
(enclosing items included). Each touched item that holds a marker needs a summary line:
  - `arch-gap: <ID> applied`: the marker is gone from the item;
  - `arch-gap: <ID> not-applied <ruling id>`: appends {gap, card, lane, ruling} to the `arch-gap-log: <path>` file.
A reason may follow a backticked line, or `: ` after an unbackticked one. Summary lines inside a ``` or ~~~ fence are not read. An `arch-gap-log:` path is checked before any work.
Every marker of the head tree must be well formed, inside an item, registered, and of a gap whose card is open.
Query matches of a gap that no marked item covers are reported, never failed.
Report lines go to stdout. Exit 0 PASS, 1 FAIL (one `FAIL:` stderr line per problem, last), 2 when the registry, the summary, a tool's output,
the log or a Rust file the check must parse cannot be read, and 2 with a traceback on any other exception.
"""
import argparse
import bisect
import functools
import json
import re
import subprocess
import sys
import traceback
from pathlib import Path

import yaml

ID = r"[A-Z][A-Z0-9-]+"
RULING = r"[A-Za-z0-9][A-Za-z0-9._-]*"
MARKER_START = re.compile(r"^\s*//\s*arch-gap:")
MARKER = re.compile(rf"^\s*// arch-gap: ({ID})$")
SUMMARY_LINE = re.compile(r"^\s*(?:[-*]\s+)?(?:`arch-gap:([^`]*)`.*|arch-gap:(.*))$")
SUMMARY_START = re.compile(r"^\s*(?:[-*]\s+)?`?arch-gap:")
SUMMARY_BODY = re.compile(rf"^ ({ID}) (applied|not-applied ({RULING}))$")
FENCE = re.compile(r"\s*(`{3,}|~{3,})")
HUNK = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")
ITEM_KINDS = {"fn", "impl", "struct", "enum", "trait"}
QUALIFIERS = {"pub", "async", "unsafe", "const", "default", "extern"}
GATE_KEYS = {"id", "target", "card", "query"}
PAIR = {")": "(", "]": "[", "}": "{"}
TOKEN = re.compile(r"""
    (?P<ws>\s+) | (?P<line>//[^\n]*) | (?P<block>/\*) | (?P<raw>[bc]?r(?P<hashes>\#*)")
  | (?P<str>[bc]?"(?:\\.|[^"\\])*") | (?P<badstr>[bc]?")
  | (?P<char>b?'(?:\\(?:u\{[0-9a-fA-F]+\}|x[0-9a-fA-F]{2}|.)|[^\\'])')
  | (?P<ident>r\#\w+|[A-Za-z_]\w*) | (?P<punct>.)
""", re.X | re.S)


class Unreadable(Exception):
    pass


def need(cond, msg):
    if not cond:
        raise Unreadable(msg)


def run(*cmd):
    try:
        p = subprocess.run(cmd, capture_output=True, text=True, encoding="utf-8")
    except (OSError, UnicodeDecodeError) as e:
        raise Unreadable(f"`{' '.join(cmd)}`: {e}")
    need(p.returncode == 0, f"`{' '.join(cmd)}` exited {p.returncode}: {p.stderr.strip()}")
    return p.stdout


def jj(*args):
    return run("jj", "--ignore-working-copy", "--color", "never", *args)


def file_text(rev, path):
    return jj("file", "show", "-r", rev, "--", f'root-file:"{path}"')


def tokenize(path, text):
    starts = [0] + [m.end() for m in re.finditer("\n", text)]

    def line(pos):
        return bisect.bisect_right(starts, pos)

    toks, pos = [], 0
    while pos < len(text):
        m = TOKEN.match(text, pos)
        kind = m.lastgroup
        if kind == "block":
            depth, i = 1, m.end()
            while depth:
                o, c = text.find("/*", i), text.find("*/", i)
                need(c != -1, f"{path}:{line(pos)}: unterminated block comment")
                depth, i = (depth + 1, o + 2) if o != -1 and o < c else (depth - 1, c + 2)
            pos = i
            continue
        if kind == "raw":
            close = '"' + m.group("hashes")
            end = text.find(close, m.end())
            need(end != -1, f"{path}:{line(pos)}: unterminated raw string")
            toks.append(("lit", text[pos:end + len(close)], line(pos)))
            pos = end + len(close)
            continue
        need(kind != "badstr", f"{path}:{line(pos)}: unterminated string")
        if kind in ("str", "char"):
            toks.append(("lit", m.group(), line(pos)))
        elif kind in ("ident", "punct"):
            toks.append((kind, m.group(), line(pos)))
        pos = m.end()
    match, stack = {}, []
    for i, (kind, t, ln) in enumerate(toks):
        if kind == "punct" and t in "([{":
            stack.append(i)
        elif kind == "punct" and t in ")]}":
            need(stack and toks[stack[-1]][1] == PAIR[t], f"{path}:{ln}: unbalanced `{t}`")
            match[stack.pop()] = i
    need(not stack, stack and f"{path}:{toks[stack[-1]][2]}: unclosed `{toks[stack[-1]][1]}`")
    return toks, match


def impl_name(toks):
    out = ""
    for kind, t, _ in toks:
        if t == "where":
            break
        if out and kind != "punct" and out[-1] not in "<(&':":
            out += " "
        out += t
    return out


def parse_items(path, text):
    """The items of one file, each {label, start, last, marks: {id: [line]}}, the marker problems, and the ids of
    well-formed markers inside no item."""
    toks, match = tokenize(path, text)
    lines = text.split("\n")

    def at(j):
        return toks[j][1] if j < len(toks) else ""

    items, stack, inner_ends = [], [], set()
    for k in range(len(toks)):
        if k and not (toks[k - 1][0] == "punct" and toks[k - 1][1] in "{};") and k - 1 not in inner_ends:
            continue
        j = k
        if at(j) == "#" and at(j + 1) == "!" and at(j + 2) == "[":
            inner_ends.add(match[j + 2])
            continue
        while at(j) == "#" and at(j + 1) == "[":
            j = match[j + 1] + 1
        while True:
            if at(j) == "pub" and at(j + 1) == "(":
                j = match[j + 1] + 1
            elif at(j) == "extern" and j + 1 < len(toks) and toks[j + 1][0] == "lit":
                j += 2
            elif at(j) in QUALIFIERS:
                j += 1
            else:
                break
        kind = at(j)
        if kind not in ITEM_KINDS or toks[j][0] != "ident":
            continue
        e = j + 1
        while at(e) not in ("{", ";"):
            need(e < len(toks) and at(e) not in (")", "]", "}"),
                 f"{path}:{toks[j][2]}: `{kind}` header has no {{ or ;")
            e = match[e] + 1 if at(e) in ("(", "[") else e + 1
        close = match[e] if at(e) == "{" else e
        start = toks[k][2]
        while start > 1 and lines[start - 2].lstrip().startswith("//"):
            start -= 1
        while stack and stack[-1][1] < k:
            stack.pop()
        label = f"{kind} {impl_name(toks[j + 1:e]) if kind == 'impl' else at(j + 1)}"
        item = {"label": f"{stack[-1][0]['label']} > {label}" if stack else label,
                "start": start, "last": toks[close][2], "marks": {}}
        items.append(item)
        stack.append((item, close))
    problems, loose = [], set()
    for n, line in enumerate(lines, 1):
        if not MARKER_START.match(line):
            continue
        if not (m := MARKER.match(line)):
            problems.append(f"{path}:{n}: -: marker is not `// arch-gap: <ID>`")
            continue
        inside = [it for it in items if it["start"] <= n <= it["last"]]
        if not inside:
            problems.append(f"{path}:{n}: -: {m.group(1)}: marker is inside no fn/impl/struct/enum/trait")
            loose.add(m.group(1))
            continue
        min(inside, key=lambda it: it["last"] - it["start"])["marks"].setdefault(m.group(1), []).append(n)
    for it in items:
        for gid, ns in it["marks"].items():
            if len(ns) > 1:
                problems.append(f"{path}:{ns[1]}: {it['label']}: {gid}: {len(ns)} markers on one item")
    return items, problems, loose


@functools.cache
def tree(rev, path):
    return parse_items(path, file_text(rev, path))


def diff_files(base, head):
    """Per changed .rs file: old and new path, removed base lines, added (line, text), pure-deletion points."""
    lines = jj("diff", "--from", base, "--to", head, "--git", "--context", "0", 'root-glob:"**/*.rs"').split("\n")
    files, cur, i = [], None, 0
    while i < len(lines):
        line = lines[i]
        i += 1
        if line.startswith("diff --git "):
            cur = {"old": None, "new": None, "removed": set(), "added": [], "points": []}
            files.append(cur)
        elif line.startswith(("--- ", "+++ ")):
            need(cur is not None, f"jj diff: `{line}` before any `diff --git` line")
            p = line[4:]
            cur["old" if line[0] == "-" else "new"] = None if p == "/dev/null" else p[2:]
        elif line.startswith("@@"):
            m = HUNK.match(line)
            need(cur is not None and m, f"jj diff: cannot read hunk header `{line}`")
            a, b, c, d = (int(g) if g is not None else 1 for g in m.groups())
            if d == 0:
                cur["points"].append(c)
            while b or d:
                need(i < len(lines), f"jj diff: hunk `{line}` ends early")
                body = lines[i]
                i += 1
                if body.startswith("\\"):
                    continue
                if body.startswith("-") and b:
                    cur["removed"].add(a)
                    a, b = a + 1, b - 1
                elif body.startswith("+") and d:
                    cur["added"].append((c, body[1:]))
                    c, d = c + 1, d - 1
                else:
                    raise Unreadable(f"jj diff: hunk `{line}` has unexpected line `{body}`")
    return files


def resolve(rev):
    ids = jj("log", "--no-graph", "-r", rev, "-T", 'commit_id ++ "\n"').split()
    need(len(ids) == 1, f"revision `{rev}` names {len(ids)} commits, not one")
    return ids[0]


def card_state(card):
    state = run("gh", "issue", "view", str(card), "-R", "holon-space/holon-work", "--json", "state",
                "-q", ".state").strip()
    need(state in ("OPEN", "CLOSED"), f"gh issue view {card}: state `{state}` is not OPEN or CLOSED")
    return state


def load_registry(path):
    try:
        gaps = yaml.safe_load(Path(path).read_text())
    except (OSError, UnicodeDecodeError, yaml.YAMLError) as e:
        raise Unreadable(f"registry {path}: {e}")
    need(isinstance(gaps, list), f"registry {path}: not a list")
    out = {}
    for g in gaps:
        need(isinstance(g, dict) and set(g) == GATE_KEYS
             and isinstance(g["id"], str) and re.fullmatch(ID, g["id"])
             and isinstance(g["target"], dict) and set(g["target"]) == {"doc", "section"}
             and all(isinstance(v, str) and v for v in g["target"].values())
             and type(g["card"]) is int and g["card"] >= 1
             and isinstance(g["query"], dict) and set(g["query"]) == {"pattern", "paths"}
             and isinstance(g["query"]["pattern"], str) and g["query"]["pattern"]
             and isinstance(g["query"]["paths"], list) and g["query"]["paths"]
             and all(isinstance(p, str) and p for p in g["query"]["paths"]),
             f"registry {path}: entry {g!r} does not match "
             "{id, target: {doc, section}, card: int >= 1, query: {pattern, paths}}")
        need(g["id"] not in out, f"registry {path}: id {g['id']} twice")
        out[g["id"]] = g
    return out


def parse_summary(path):
    try:
        text = Path(path).read_text()
    except (OSError, UnicodeDecodeError) as e:
        raise Unreadable(f"summary {path}: {e}")
    numbered, fence, opened = [], "", 0
    for n, line in enumerate(text.splitlines(), 1):
        if f := FENCE.match(line):
            if not fence:
                fence, opened = f.group(1), n
            elif f.group(1)[0] == fence[0] and len(f.group(1)) >= len(fence):
                fence = ""
        elif not fence:
            numbered.append((n, line))
    need(not fence, f"summary {path}:{opened}: fence is never closed")
    text = "\n".join(line for _, line in numbered)
    lines = {}
    for n, line in numbered:
        if not SUMMARY_START.match(line):
            continue
        m = SUMMARY_LINE.match(line)
        body = m and (m.group(1) if m.group(1) is not None else m.group(2).rstrip().split(": ", 1)[0])
        b = m and SUMMARY_BODY.match(body)
        need(b, f"summary {path}:{n}: `{line.strip()}` is not `arch-gap: <ID> applied` or "
                "`arch-gap: <ID> not-applied <ruling id>`")
        verdict = ("applied", None) if b.group(2) == "applied" else ("not-applied", b.group(3))
        need(lines.get(b.group(1), verdict) == verdict, f"summary {path}:{n}: contradicts an earlier line for {b.group(1)}")
        lines[b.group(1)] = verdict
    commit = re.search(r"^Commit:\s+([k-z]{8,32})\b", text, re.M)
    log = re.search(r"^\s*(?:[-*]\s+)?`?arch-gap-log:\s*(\S+?)`?\s*$", text, re.M)
    card = re.search(r"^Cards:\s*#?(\d+)", text, re.M) or re.search(r"lane-(\d+)-summary\.md$", Path(path).name)
    if any(verb == "not-applied" for verb, _ in lines.values()):
        need(log, f"summary {path}: a not-applied line needs an `arch-gap-log: <path>` line")
        need(card, f"summary {path}: a not-applied line needs a `Cards:` line or a lane-<N>-summary.md name")
    if log:
        p = Path(log.group(1))
        need(p.parent.is_dir() and (not p.exists() or p.is_file()), f"log {p}: no such folder, or not a file")
    return {"lines": lines, "commit": commit and commit.group(1), "log": log and log.group(1),
            "lane": card and f"c{card.group(1)}"}


def check(registry, regpath, summary, base, head):
    fails = []

    def fail(msg):
        if msg not in fails:
            fails.append(msg)

    marker_files = set(jj("file", "search", "-r", head, "--name-only", "--pattern", r"regex:^\s*//\s*arch-gap:",
                          'root-glob:"**/*.rs"').splitlines())
    present = set()
    for path in sorted(marker_files):
        items, problems, loose = tree(head, path)
        for p in problems:
            fail(p)
        present |= loose & registry.keys()
        for it in items:
            for gid, ns in it["marks"].items():
                if gid in registry:
                    present.add(gid)
                else:
                    fail(f"{path}:{ns[0]}: {it['label']}: {gid}: id is not in the registry")
    for gid, g in registry.items():
        if gid in present and card_state(g["card"]) == "CLOSED":
            fail(f"-: -: {gid}: card #{g['card']} is closed, its markers must go")

    sites = {}
    for f in diff_files(base, head):
        olds = tree(base, f["old"])[0] if f["old"] else []
        heads = tree(head, f["new"])[0] if f["new"] else []
        touched = [(False, it) for it in olds if any(it["start"] <= r <= it["last"] for r in f["removed"])]
        adds = [n for n, t in f["added"] if not MARKER_START.match(t)]
        touched += [(True, it) for it in heads
                    if any(it["start"] <= n <= it["last"] for n in adds)
                    or any(it["start"] <= c and c + 1 <= it["last"] for c in f["points"])]

        def holders(items, label, gid):
            return sum(i["label"] == label and gid in i["marks"] for i in items)

        for in_head, it in touched:
            for gid in it["marks"]:
                if gid in registry:
                    # a base item still holds its marker unless the head has fewer marked items of its label
                    held = in_head or holders(heads, it["label"], gid) >= holders(olds, it["label"], gid)
                    sites.setdefault(gid, []).append((f["new"] or f["old"], it, held))

    lines = summary["lines"]
    for gid in lines:
        if gid not in registry:
            fail(f"summary: -: {gid}: id is not in the registry")
    for gid, found in sites.items():
        verdict = lines.get(gid)
        for shown, it, held in found:
            if verdict is None:
                fail(f"{shown}: {it['label']}: {gid}: touched marked item needs `arch-gap: {gid} applied` or "
                     f"`arch-gap: {gid} not-applied <ruling id>` in the summary")
            elif verdict[0] == "applied" and held:
                fail(f"{shown}: {it['label']}: {gid}: summary says applied but the item still holds the marker")
    logged = [gid for gid in registry if gid in sites and lines.get(gid, ("",))[0] == "not-applied"]

    reports = []
    for gid, g in registry.items():
        roots = []
        for p in g["query"]["paths"]:
            p = p.rstrip("/")
            need(jj("file", "list", "-r", head, f'root:"{p}"').strip(),
                 f"registry {regpath}: {gid}: query path {p} is not in the head tree")
            roots.append(f'root:"{p}"')
        try:
            found = jj("file", "search", "-r", head, "-n", "--pattern", f"regex:{g['query']['pattern']}", *roots)
        except Unreadable as e:
            raise Unreadable(f"registry {regpath}: {gid}: query pattern {g['query']['pattern']!r}: {e}") from e
        for out in found.splitlines():
            path, n, _ = out.split(":", 2)
            n = int(n)
            items = tree(head, path)[0] if path in marker_files else []
            if path.endswith(".rs") and not any(gid in it["marks"] and it["start"] <= n <= it["last"] for it in items):
                reports.append(f"report: {path}:{n}: {gid} query match without marker")
    return fails, reports, logged


def append_log(summary, registry, gids):
    if not gids:
        return
    log = Path(summary["log"])
    try:
        old = log.read_text() if log.exists() else ""
        have = set(old.split("\n"))
        new = [line for gid in gids
               if (line := json.dumps({"gap": gid, "card": registry[gid]["card"], "lane": summary["lane"],
                                       "ruling": summary["lines"][gid][1]})) not in have]
        if new:
            with log.open("a") as f:
                f.write(("\n" if old and not old.endswith("\n") else "") + "".join(line + "\n" for line in new))
    except (OSError, UnicodeDecodeError) as e:
        raise Unreadable(f"log {log}: {e}")


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--base", required=True)
    ap.add_argument("--summary", required=True)
    ap.add_argument("--head")
    ap.add_argument("--registry", default="docs/Architecture/gaps.yaml")
    args = ap.parse_args()
    try:
        registry = load_registry(args.registry)
        summary = parse_summary(args.summary)
        head = args.head or summary["commit"]
        need(head, f"summary {args.summary}: no line `Commit: <change id>`")
        fails, reports, logged = check(registry, args.registry, summary, resolve(args.base), resolve(head))
        append_log(summary, registry, logged)
    except Unreadable as e:
        print(f"arch-gaps: {e}", file=sys.stderr)
        return 2
    for r in reports:
        print(r)
    if not fails:
        print("arch-gaps: PASS")
        return 0
    # the gate shows only the last stderr lines, so the item lines go last
    print(f"arch-gaps: FAIL, {len(fails)} item(s)", file=sys.stderr)
    for f in fails:
        print(f"FAIL: {f}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception:
        # exit 1 means findings, so a crash (bad input or a bug of the check) exits 2 with its traceback
        traceback.print_exc()
        sys.exit(2)
