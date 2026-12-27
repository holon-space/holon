#!/usr/bin/env python3
"""Model of the arch-gap marker check.

Draws Rust trees with `// arch-gap: <ID>` markers, a gap registry and a lane
summary, and computes the outcome the check must give from the two trees and
the `jj diff --git --context 0` text. Shared by the test-arch-gaps-*.py files.
"""
import copy
import itertools
import json
import re

from hypothesis import strategies as st

ID_RE = re.compile(r"^[A-Z][A-Z0-9-]+$")
MARK_RE = re.compile(r"^\s*//\s*arch-gap:")
HUNK_RE = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")
REG_IDS = ("ALPHA", "BETA", "GAM-1")
CARD = {"ALPHA": 11, "BETA": 12, "GAM-1": 13, "ZED-9": 19}
LIB = "crates/a/src/lib.rs"
XRS = "crates/a/src/x.rs"
ABRS = "crates/ab/src/lib.rs"
FILES = (LIB, XRS, ABRS)
README = ("crates/a/README.md", "# a\n// arch-gap: ZED-9\nQHIT_ALPHA 0\n")
KINDS = ("fn", "fn", "struct", "enum", "trait", "impl", "impl")
HEADER = {"fn": "fn {}() {{", "struct": "struct {} {{", "enum": "enum {} {{",
          "trait": "trait {} {{", "impl": "impl {} {{"}
BODY = {"fn": "let v{0} = {0};", "struct": "f{0}: u8,", "enum": "V{0},",
        "trait": "const K{0}: u32;", "impl": "const K{0}: u32 = {0};"}
PREFIX = {"fn": "fn_", "struct": "St", "enum": "En", "trait": "Tr", "impl": "Im",
          "const": "K", "static": "S", "type": "Ty", "mod": "md", "extern": "fn_", "macro": "fn_"}
LINE = {"const": "const {}: u32 = 1;", "static": "static {}: u32 = 1;", "type": "type {} = u32;"}
NONITEM = (*LINE, "mod", "extern", "macro")
WRAPS = ("mod", "cfgtest", "inner")
PATTERNS = {"plain": "QHIT_{}", "class": r"Q\p{{Lu}}IT_{}", "look": "QHIT(?=_{})", "open": "QHIT_[{}"}
MARK_POOL = ("ALPHA",) * 4 + ("BETA",) * 3 + ("GAM-1",) * 2 + ("ZED-9", "alpha")
PATH_POOL = ("crates/a",) * 8 + ("crates/a/",) * 2 + ("crates", LIB, "crates/ab")
RULINGS = ("R1", "ALIAS1545", "D1023.DESIGN")
LOG = "target/gaplog.jsonl"
OTHER_LOG = '{"card": 99, "gap": "OLD", "lane": "c1", "ruling": "R0"}'


def item(kind, name, *, above=(), inside=(), body=(1,), methods=(), doc=None, attr=False, loose=(), wrap=()):
    """kind "inner" is a file-start `#![..]`; NONITEM kinds are no items, but extern/macro hold `fn <name>`.
    wrap lists [WRAPS entry, mod name] pairs, outermost first."""
    return {"kind": kind, "name": name, "above": list(above), "inside": list(inside), "body": list(body),
            "methods": list(methods), "doc": doc, "attr": attr, "loose": list(loose), "wrap": [list(w) for w in wrap]}


def render_file(items):
    """Returns (text, recs, marks); a rec span is 1-based inclusive, a mark owner is a rec or None."""
    lines, recs, marks = [], [], []
    for i, it in enumerate(items):
        if i:
            lines.append("")
        _render(it, "", None, (), lines, recs, marks)
    return "\n".join(lines) + "\n", recs, marks


def _mark(ind, gid, owner, lines, marks):
    lines.append(f"{ind}// arch-gap: {gid}")
    marks.append({"line": len(lines), "id": gid, "owner": owner})


def _render(it, ind, parent, plabel, lines, recs, marks):
    for w, wname in it["wrap"]:
        if w == "cfgtest":
            lines.append(f"{ind}#[cfg(test)]")
        lines.append(f"{ind}mod {wname} {{")
        ind += "    "
        if w == "inner":
            lines.append(f"{ind}#![allow(unused)]")
    for gid in it["loose"]:
        _mark(ind, gid, parent, lines, marks)
    if it["loose"]:
        lines.append("")
    if it["kind"] == "inner":
        lines.append("#![allow(dead_code)]")
    elif it["kind"] in NONITEM:
        _nonitem(it, ind, parent, plabel, lines, recs, marks)
    else:
        _item(it, ind, parent, plabel, lines, recs, marks)
    for _ in it["wrap"]:
        ind = ind[:-4]
        lines.append(ind + "}")


def _nonitem(it, ind, parent, plabel, lines, recs, marks):
    kind, name = it["kind"], it["name"]
    for gid in it["above"]:
        _mark(ind, gid, parent, lines, marks)
    if kind in LINE:
        lines.append(ind + LINE[kind].format(name))
        return
    if kind == "mod":
        lines.append(f"{ind}mod {name} {{")
        for gid in it["inside"]:
            _mark(ind + "    ", gid, parent, lines, marks)
        lines.append(ind + "}")
        return
    opens, closes = (['extern "C" {'], ["}"]) if kind == "extern" else (
        [f"macro_rules! mac_{name} {{", "    () => {"], ["    };", "}"])
    sub = ind + "    " * len(opens)
    lines.extend(ind + o for o in opens)
    rec = {"label": plabel + (("fn", name),), "name": name, "parent": parent}
    start = len(lines) + 1
    for gid in it["inside"]:
        _mark(sub, gid, rec, lines, marks)
    if kind == "extern":
        lines.append(f"{sub}fn {name}();")
    else:
        lines.extend([f"{sub}fn {name}() {{", f"{sub}    let v1 = 1;", f"{sub}}}"])
    rec["span"] = (start, len(lines))
    recs.append(rec)
    lines.extend(ind + c for c in closes)


def _item(it, ind, parent, plabel, lines, recs, marks):
    kind = it["kind"]
    rec = {"label": plabel + ((kind, it["name"]),), "name": it["name"], "parent": parent}
    start = len(lines) + 1
    if it["doc"] is not None:
        lines.append(f"{ind}/// {it['name']} {it['doc']}")
    for gid in it["above"]:
        _mark(ind, gid, rec, lines, marks)
    if it["attr"]:
        lines.append(f"{ind}#[allow(dead_code)]")
    lines.append(ind + HEADER[kind].format(it["name"]))
    for gid in it["inside"]:
        _mark(ind + "    ", gid, rec, lines, marks)
    for b in it["body"]:
        if isinstance(b, str):
            _, gid, n = b.split(":")
            lines.append(f"{ind}    // QHIT_{gid} {n}")
        else:
            lines.append(ind + "    " + BODY[kind].format(b))
    for m in it["methods"]:
        lines.append("")
        _render(m, ind + "    ", rec, rec["label"], lines, recs, marks)
    lines.append(ind + "}")
    rec["span"] = (start, len(lines))
    recs.append(rec)


FORMS = {"plain": ("", ""), "dash": ("- ", ""), "star": ("* ", ""), "tick": ("- ", "tick"),
         "reason": ("", "reason")}


def summary_line(gid, status, ruling=None, form="dash", indent=0):
    """form is a FORMS name or a (list marker, tail) pair; tail is "", "tick" or "reason"."""
    marker, tail = FORMS[form] if isinstance(form, str) else form
    core = f"arch-gap: {gid} {status}" + (f" {ruling}" if status == "not-applied" else "")
    body = {"": core, "tick": f"`{core}` reason text", "reason": core + ": reason text"}[tail]
    return " " * indent + marker + body


def reg_entry(gid, pattern="plain", paths=("crates/a",), card=None):
    return {"id": gid, "target": {"doc": "docs/Architecture/Model.md", "section": "Gaps"},
            "card": card or CARD[gid], "query": {"pattern": PATTERNS[pattern].format(gid), "paths": list(paths)}}


def make_case(base, head, status=None, *, ids=REG_IDS, gh=None, head_mode="commit", cards="#42",
              sname="lane-7-summary.md", reg_alt=False, log="empty", pattern=None, paths=None, form="dash",
              card=None, indent=0):
    """gh maps card numbers to stub states; card maps ids to a card shared with another id."""
    base = base if isinstance(base, dict) else {LIB: base}
    head = head if isinstance(head, dict) else {LIB: head}
    status = status or {}
    pattern, paths, card = pattern or {}, paths or {}, {**CARD, **(card or {})}
    return {"base": base, "head": head, "status": status,
            "lines": [summary_line(g, s, r, form, indent) for g, (s, r) in status.items()],
            "registry": [reg_entry(g, pattern.get(g, "plain"), paths.get(g, ("crates/a",)), card[g]) for g in ids],
            "gh": {**{c: "OPEN" for c in set(card.values())}, **(gh or {})}, "head_mode": head_mode, "cards": cards,
            "sname": sname, "reg_alt": reg_alt, "log": log}


def under(path, p):
    p = p.rstrip("/")
    return path == p or path.startswith(p + "/")


def rendered(tree):
    return {f: render_file(its) for f, its in tree.items() if its}


def _touch(diff, base, head):
    """Touched base records as (id, path that the change shows them under), touched head records as id."""
    tb, th = set(), set()
    old = new = None
    ro = rn = 0
    o = c = 0

    def hit(tree, f, n):
        return [id(r) for r in (tree[f][1] if f in tree else ()) if r["span"][0] <= n <= r["span"][1]]

    for ln in diff.splitlines():
        if (ro or rn) and ln[:1] in ("-", "+"):
            if ln[0] == "-":
                tb.update((i, new or old) for i in hit(base, old, o))
                o, ro = o + 1, ro - 1
            else:
                if not MARK_RE.match(ln[1:]):
                    th.update(hit(head, new, c))
                c, rn = c + 1, rn - 1
            continue
        if ln.startswith("--- "):
            old = None if ln[4:] == "/dev/null" else ln[6:]
        elif ln.startswith("+++ "):
            new = None if ln[4:] == "/dev/null" else ln[6:]
        elif m := HUNK_RE.match(ln):
            o, ro = int(m[1]), int(m[2] if m[2] is not None else 1)
            c, rn = int(m[3]), int(m[4] if m[4] is not None else 1)
            if rn == 0 and new in head:
                for r in head[new][1]:
                    if r["span"][0] <= c and c + 1 <= r["span"][1]:
                        th.add(id(r))
    return tb, th


def _holds(tree):
    out = {}
    for f, (_, _, marks) in tree.items():
        for mk in marks:
            if mk["owner"] is not None and ID_RE.match(mk["id"]):
                out.setdefault(id(mk["owner"]), set()).add(mk["id"])
    return out


def fail(file=None, name=None, gid=None, line=None):
    return {"alts": [] if file is None else [(file, name)], "id": gid, "line": line}


def expect(case, diff):
    """Expected outcome: exit, FAIL causes, exit-2 causes, gh cards, log lines, report lines."""
    base, head = rendered(case["base"]), rendered(case["head"])
    reg = {e["id"]: e for e in case["registry"]}
    regname = "gaps-alt.yaml" if case["reg_alt"] else "gaps.yaml"
    tracked = [f for f in head] + [README[0]]
    ex2, causes, logs, reports = [], [], [], []
    for e in case["registry"]:
        if e["query"]["pattern"] in (PATTERNS["look"].format(e["id"]), PATTERNS["open"].format(e["id"])):
            ex2.append([regname, e["id"]])
        for p in e["query"]["paths"]:
            if not any(under(f, p) for f in tracked):
                ex2.append([e["id"]])
    tb, th = _touch(diff, base, head)
    hb, hh = _holds(base), _holds(head)
    head_ids = set()
    for f, (_, recs, marks) in head.items():
        per = {}
        for mk in marks:
            gid, own = mk["id"], mk["owner"]
            if not ID_RE.match(gid):
                causes.append(fail(f, None, None, mk["line"]))
                continue
            head_ids.add(gid)
            if gid not in reg:
                causes.append(fail(f, own and own["name"], gid))
            if own is None:
                causes.append(fail(f, None, gid, mk["line"]))
            else:
                per.setdefault((id(own), gid), []).append(mk)
        for (_, gid), ms in per.items():
            if len(ms) >= 2:
                ms.sort(key=lambda m: m["line"])
                causes.append(fail(f, ms[0]["owner"]["name"], gid, ms[1]["line"] if gid in reg else None))
    gh_cards = sorted(reg[g]["card"] for g in head_ids if g in reg)
    for g in sorted(head_ids & set(reg)):
        state = case["gh"][reg[g]["card"]]
        if state == "CLOSED":
            causes.append(fail(gid=g))
        elif state != "OPEN":
            ex2.append([str(reg[g]["card"])])

    def count(tree, holds, f, label, gid):
        return sum(1 for r in tree[f][1] if r["label"] == label and gid in holds.get(id(r), ())) if f in tree else 0

    need = {}
    found = [(shown, f, r) for f, (_, recs, _) in base.items() for r in recs for i, shown in sorted(tb) if i == id(r)]
    found += [(f, None, r) for f, (_, recs, _) in head.items() for r in recs if id(r) in th]
    for shown, old, r in found:
        for gid in (hh if old is None else hb).get(id(r), ()):
            if gid in reg:
                need.setdefault(gid, []).append((shown, old, r))
    lane = f"c{case['cards'][1:]}" if case["cards"] else "c7"
    for gid in case["status"]:
        if gid not in reg:
            causes.append({**fail(gid=gid), "prefix": "summary: -:"})
    for gid, holders in sorted(need.items()):
        st_, ruling = case["status"].get(gid, (None, None))
        if st_ is None:
            causes.append({"alts": [(shown, r["name"]) for shown, _, r in holders], "id": gid, "line": None})
        elif st_ == "applied":
            alts = [(shown, r["name"]) for shown, old, r in holders if old is None or
                    count(head, hh, shown, r["label"], gid) >= count(base, hb, old, r["label"], gid)]
            if alts:
                causes.append({"alts": alts, "id": gid, "line": None})
        else:
            logs.append(json.dumps({"gap": gid, "card": reg[gid]["card"], "lane": lane, "ruling": ruling}))
    if not ex2:
        for e in case["registry"]:
            gid = e["id"]
            for f, (text, recs, _) in head.items():
                if not any(under(f, p) for p in e["query"]["paths"]):
                    continue
                for n, ln in enumerate(text.splitlines(), 1):
                    if f"QHIT_{gid} " in ln and not any(
                            gid in hh.get(id(r), ()) and r["span"][0] <= n <= r["span"][1] for r in recs):
                        reports.append(f"report: {f}:{n}: {gid} query match without marker")
    code = 2 if ex2 else 1 if causes else 0
    return {"exit": code, "ex2": ex2, "causes": causes, "gh": gh_cards, "log": logs, "reports": reports}


@st.composite
def cases(draw):
    ctr = itertools.count(1)

    def marks():
        if draw(st.integers(0, 2)):
            return []
        return draw(st.lists(st.sampled_from(MARK_POOL), min_size=1, max_size=2, unique=True))

    def loose():
        return [draw(st.sampled_from(MARK_POOL))] if draw(st.integers(0, 9)) == 0 else []

    def new_item(top):
        if draw(st.integers(0, 4)):
            kind = draw(st.sampled_from(KINDS)) if top else "fn"
        else:
            kind = draw(st.sampled_from(NONITEM if top else ("const",)))
        wrap = []
        if top and not draw(st.integers(0, 3)):
            wrap = [[w, f"w{next(ctr):02d}"] for w in draw(st.lists(st.sampled_from(WRAPS), min_size=1, max_size=2))]
        it = item(kind, f"{PREFIX[kind]}{next(ctr):02d}", above=marks(), inside=[] if kind in LINE else marks(),
                  body=draw(st.lists(st.integers(1, 9), max_size=3)),
                  doc=draw(st.sampled_from([None, None, "docs"])), attr=draw(st.booleans()), loose=loose(), wrap=wrap)
        if kind == "impl":
            it["methods"] = [new_item(False) for _ in range(draw(st.integers(0, 2)))]
        return it

    others = draw(st.lists(st.sampled_from(FILES[1:]), unique=True, max_size=2))
    base = {f: [item("inner", "inner")] * (not draw(st.integers(0, 4))) +
            [new_item(True) for _ in range(draw(st.integers(1, 3)))] for f in (LIB, *others)}
    head = copy.deepcopy(base)
    for f in FILES:
        head.setdefault(f, [])

    def slots():
        out = []
        for f, its in head.items():
            for i, it in enumerate(its):
                if it["kind"] == "inner":
                    continue
                out.append((its, i, it, f))
                out.extend((it["methods"], j, m, None) for j, m in enumerate(it["methods"]))
        return out

    for op in draw(st.lists(st.sampled_from(
            ("body_add", "body_del", "body_chg", "qhit", "mk_add", "mk_del", "mk_move", "doc", "attr",
             "rename", "item_add", "item_del", "dup", "move")), max_size=4)):
        sl = slots()
        if op == "item_add" or not sl:
            f = draw(st.sampled_from(FILES))
            lo = 1 if head[f] and head[f][0]["kind"] == "inner" else 0
            head[f].insert(draw(st.integers(lo, len(head[f]))), new_item(True))
            continue
        cont, i, it, f = draw(st.sampled_from(sl))
        if it["kind"] in NONITEM and op not in ("mk_add", "mk_del", "item_del", "dup", "move"):
            continue
        if op == "body_add":
            it["body"].append(draw(st.integers(1, 9)))
        elif op in ("body_del", "body_chg") and it["body"]:
            j = draw(st.integers(0, len(it["body"]) - 1))
            if op == "body_del":
                it["body"].pop(j)
            else:
                it["body"][j] = 10 + draw(st.integers(0, 9))
        elif op == "qhit":
            it["body"].insert(draw(st.integers(0, len(it["body"]))),
                              f"H:{draw(st.sampled_from(REG_IDS))}:{draw(st.integers(1, 9))}")
        elif op == "mk_add":
            it[draw(st.sampled_from(("above",) if it["kind"] in LINE else ("above", "inside")))].append(
                draw(st.sampled_from(MARK_POOL)))
        elif op == "mk_del":
            where = [k for k in ("above", "inside", "loose") if it[k]]
            if where:
                lst = it[draw(st.sampled_from(where))]
                lst.pop(draw(st.integers(0, len(lst) - 1)))
        elif op == "mk_move":
            src, dst = ("above", "inside") if it["above"] else ("inside", "above")
            if it[src]:
                it[dst].append(it[src].pop(0))
        elif op == "doc":
            it["doc"] = draw(st.sampled_from([None, "docs", "changed"]))
        elif op == "attr":
            it["attr"] = not it["attr"]
        elif op == "rename":
            it["name"] = f"{PREFIX[it['kind']]}{next(ctr):02d}"
        elif op == "item_del":
            cont.pop(i)
        elif op == "dup":
            cont.insert(i + 1, copy.deepcopy(it))
        elif op == "move" and f is not None:
            dst = draw(st.sampled_from([g for g in FILES if g != f]))
            head[dst].append(cont.pop(i))
    head = {f: its for f, its in head.items() if its}

    trouble = draw(st.integers(0, 5)) == 0
    pat_pool = ["plain"] * 6 + ["class"] * 3 + (["look", "open"] if trouble else [])
    path_pool = PATH_POOL + (("crates/zz",) if trouble else ())
    ids = list(REG_IDS) if draw(st.integers(0, 3)) else draw(
        st.lists(st.sampled_from(REG_IDS), unique=True, max_size=3))
    registry = []
    for g in ids:
        p1 = draw(st.sampled_from(path_pool))
        paths = [p1]
        card = draw(st.sampled_from((11, 12))) if draw(st.booleans()) else CARD[g]
        if draw(st.integers(0, 3)) == 0:
            p2 = draw(st.sampled_from(path_pool))
            if not (under(p1, p2) or under(p2, p1)):
                paths.append(p2)
        registry.append(reg_entry(g, draw(st.sampled_from(pat_pool)), paths, card))

    status, lines = {}, []
    for g in REG_IDS + (("ZED-9",) if draw(st.integers(0, 7)) == 0 else ()):
        s = draw(st.sampled_from(("none", "applied", "not-applied")))
        if s == "none":
            continue
        r = draw(st.sampled_from(RULINGS)) if s == "not-applied" else None
        status[g] = (s, r)
        form = (draw(st.sampled_from(("", "- ", "* "))), draw(st.sampled_from(("", "tick", "reason"))))
        lines.append(summary_line(g, s, r, form, draw(st.integers(0, 4))))
    if lines and draw(st.integers(0, 4)) == 0:
        lines.append(draw(st.sampled_from(lines)))
    lines = list(draw(st.permutations(lines)))
    gh_pool = ["OPEN"] * 8 + ["CLOSED"] + (["MERGED", "EXIT1"] if trouble else [])
    cards = draw(st.sampled_from(["#42", None]))
    return {"base": base, "head": head, "status": status, "lines": lines, "registry": registry,
            "gh": {c: draw(st.sampled_from(gh_pool)) for c in sorted(set(CARD.values()) | {11, 12})},
            "head_mode": draw(st.sampled_from(("commit", "commit", "flag", "flag-wrong"))), "cards": cards,
            "sname": "lane-7-summary.md" if cards is None else draw(
                st.sampled_from(("lane-7-summary.md", "summary.md"))),
            "reg_alt": draw(st.booleans()), "log": draw(st.sampled_from(("absent", "empty", "other", "other-no-nl", "equal")))}


def summary_text(case, base_change, head_change):
    out = ["# Lane summary", ""]
    if case["head_mode"] == "commit":
        out.append(f"Commit: {head_change}")
    elif case["head_mode"] == "flag-wrong":
        out.append(f"Commit: {base_change}")
    if case["cards"]:
        out.append(f"Cards: {case['cards']}")
    out += ["", "## Gaps", "", f"- arch-gap-log: {LOG}", *case["lines"]]
    return "\n".join(out) + "\n"
