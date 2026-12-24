#!/usr/bin/env python3
"""Compare the drawn org sync cases of a lane with the ones of its base. `just org-sync-series` runs it.

    scripts/org-sync-series.py <cases per side> <folder with the lane's logs> <folder with the base's logs>
    scripts/org-sync-series.py --self-check

It reads the `random case` lines of `drawn_steps_leave_only_orders_the_store_had` and counts the red cases per class
of their text, a case once in each class that it names.
DAMAGE: a line is nowhere and no notice names it, a move of Holon is lost, an edit of a file does not come in, store and
file differ at rest, or the vault never comes to rest. A text without a class is damage, a class of its own, until CLASSES names it. REST: every
other red. The classes of KNOWN_ENDS take a text out of damage only when the log of the same case holds their proof.
Exit 1, a finding: the lane has more cases of a damage class than the base beyond chance (one-sided Fisher exact test, p
below 0.05 for the class, or for the cases of all damage classes together), or one case of a class of IN_NO_STORE,
whatever the base has: a line is in no store and the user did not delete it. A damage class that only the lane has,
within chance, is named and gives exit 0: it needs a forced or replayed case. Exit 2: a side did not run all its cases.
"""
import collections
import math
import pathlib
import random
import re
import sys
import tempfile

DAMAGE, REST = "DAMAGE", "REST"
OLD_FILE_KEEPS = "the old file of a Holon move keeps lines of the moved subtree"
COPY_CLASS = "fault of the test: names a line that the store holds as no page"
STOPPED_CLASS = "fault of the test: does not settle"
AFTER_ITSELF_CLASS = "the ingest asks to put a line after itself"
INGEST_FAILED = "ingest-failed-partway"
NO_PATH, NO_PAGE_FILE, CLAIM_HELD = "edit-not-written", "page-file-not-made-ready", "claim-of-an-unreadable-file"
SIBLING_UNREAD = "other-file-of-the-guard-unreadable"
# Reports that are no damage when store and files agree at rest, and each page has its file.
WHOLE = {name: name.replace("-", " ") + ", and the case is whole at rest"
         for name in (INGEST_FAILED, NO_PATH, NO_PAGE_FILE, CLAIM_HELD, SIBLING_UNREAD)}
WHOLE_AT_REST = "beside it: nothing at rest, no loss class"
MOVES = r'Holon moves whose block the store lost or put elsewhere: \[(?:"(?:[^"\\]|\\.)*", )*"[^"\\]*, the store has '
MOVED_OUT_CLASS = "reported copy in the old file of a put-back line that Holon moved"
# (class, level, what its texts hold, a text that fits, a near text that does not).
CLASSES = [
    # `known_ends` writes the texts of these, and `classes_of` the classes of WHOLE.
    *((name, REST, f"^{name}: ", f"{name}: sent 13", f"{name} sent 13")
      for name in (COPY_CLASS, STOPPED_CLASS, AFTER_ITSELF_CLASS, *WHOLE.values())),
    # Its text can stand behind others.
    (MOVED_OUT_CLASS, REST, f"{MOVED_OUT_CLASS}: ", f"{MOVED_OUT_CLASS}: ", MOVED_OUT_CLASS),
    ("never-at-rest", DAMAGE, r"the write-back does not settle: |the write-back works at rest: ",
     "the write-back does not settle: sent 13, applied 13, [], []",
     "the write-back does settle: sent 13, applied 13, [], []"),
    ("store-and-file-differ", DAMAGE, r"\.org holds \[[^]]*\] below \S+, and the store (Some|None)",
     r'Notes.org holds [] below a, and the store Some("[c]")', "Notes.org held [c a b]"),
    ("old-file-keeps-moved-lines", DAMAGE, OLD_FILE_KEEPS,
     OLD_FILE_KEEPS + r': ["Notes.org holds [] below b, and the store Some(\"[new101]\")"]',
     r'Notes.org holds [] below b, and the store Some("[new101]")'),
    ("file-keeps-lines-of-another-page", DAMAGE, "keeps blocks of another page's file",
     "a file Holon did not write since the user's save keeps blocks of another page's file: [\"e in e.org\"]",
     "a file Holon did not write since the user's save"),
    ("line-back-in-a-file-of-another-page", DAMAGE, r"\S+ is back in \S+ that does not own it",
     "f is back in /tmp/Other.org that does not own it", "f is back in /tmp/Other.org"),
    ("line-not-in-the-file-of-its-page", DAMAGE,
     r"is not in the file of its owning page |is not back in a file|the file of its page lacks \S+ below ",
     "a is not in the file of its owning page None", "a is in the file of its owning page None"),
    ("page-without-its-file", DAMAGE, r"^\S+ has no file$|is the only file of its page ", "d has no file",
     "d has no files"),
    ("line-below-a-missing-parent", DAMAGE, "store blocks under a missing parent that ",
     'store blocks under a missing parent that no file holds: ["f under the missing e"]',
     'store blocks under a parent: ["f under e"]'),
    ("line-the-user-moved-lost", DAMAGE, "a line the user moved between files is lost",
     "a line the user moved between files is lost: c", "a line the user moved between files: c"),
    ("line-gone-though-holon-changed-it", DAMAGE, "is gone though Holon's change was not in the file",
     "f is gone though Holon's change was not in the file: []", "f is gone: []"),
    ("line-gone-though-another-file-owns-it", DAMAGE, "is gone though another file owns it",
     "a is gone though another file owns it", "a is gone and another file owns it"),
    ("line-deleted-by-no-save", DAMAGE, "an ingest deleted a line that no user save took out",
     "an ingest deleted a line that no user save took out: b", "an ingest deleted a line that a user save took out: b"),
    ("line-lost-to-an-old-read", DAMAGE,
     "a line lost to an ingest that read the store before Holon's change of it|a put-back line lost to a user save "
     "|a block Holon moved below a line, lost with it to a stale user save",
     "a put-back line lost to a user save that landed inside Holon's write: []", "a put-back line: []"),
    ("text-nowhere", DAMAGE,
     r"after a refused save stands nowhere|is in no file and not in the store|the deletion of a copy took \S+ from the "
     r"store|no conflict copy holds the save with a notice|does not hold the overruled ",
     "a block Holon changed after a refused save stands nowhere: b of the save of /tmp/Notes.org",
     "a block Holon changed after a refused save stands in /tmp/Notes.org: b"),
    ("deleted-line-came-back", REST, r"\S+ came back: ", 'e came back: saved /tmp/Notes.org, its page Some("notes-page")',
     "e came late: saved /tmp/Notes.org"),
    ("line-put-back-without-a-notice", REST, "no condition names the put-back of ",
     "no condition names the put-back of c: []", "a condition names the put-back of c: []"),
    ("conflict-copy-of-another-files-line", REST, "a conflict copy for .* that another file owns now: ",
     "a conflict copy for b that another file owns now: []", "a conflict copy for b: []"),
    ("conflict-copy-of-a-put-back-line", REST, "a conflict copy for the put-back of ",
     "a conflict copy for the put-back of e: []", "a conflict copy for e: []"),
    ("deleted-copy-reported-again", REST, r"the deleted copy of \S+ is reported again",
     "the deleted copy of b is reported again", "the deleted copy of b is reported"),
    ("file-refused-after-its-correction", DAMAGE, "is refused after its correction",
     "/tmp/Other/f.org is refused after its correction", "/tmp/Other/f.org is refused"),
    ("refusal-disagrees-with-the-files", DAMAGE,
     r"a refusal at rest disagrees with the slug check at rest|\S+ refused for block:|while it was refused for block:"
     r"|^block:\S+ is contested by .* but no refusal is live",
     'a refusal at rest disagrees with the slug check at rest: ["Other.org refused for block:d"]',
     "a refusal at rest agrees with the slug check at rest"),
    ("order-nobody-made", REST, r"\b[1-9]\d* orders that nobody made|\.org held \[",
     '1 orders that nobody made: ["Other.org held [e f d]"]', "0 orders that nobody made: []"),
    (INGEST_FAILED, DAMAGE,
     r"ingest FAILED partway|doc walk \(`get_blocks`\)|ordering\.place_all failed: place: block \S+ not found",
     "[on_file_changed] doc walk (`get_blocks`) returned 3 of 4 expected blocks", "[on_file_changed] ingest done"),
    (NO_PATH, DAMAGE, "this block's edit is NOT written to disk", "on_block_changed: this block's edit is NOT written to "
     "disk", "on_block_changed: this block's edit is written to disk"),
    (NO_PAGE_FILE, DAMAGE, "page identity-file pre-flight failed", "[FileSyncController] page identity-file pre-flight "
     "failed — continuing with this document's normal write-back path", "[FileSyncController] page identity-file "
     "pre-flight done"),
    (CLAIM_HELD, DAMAGE, "until it can be read, the claim it holds cannot be released",
     "re-parse the current claimant of block slug block:d at Other.org — until it can be read, the claim it holds cannot "
     "be released", "re-parse the current claimant of block slug block:d at Other.org — the claim it holds is released"),
    (SIBLING_UNREAD, DAMAGE, r"write-back guard: parsing sibling projection of .* failed",
     "[OrgMode] File change error Notes.org: write-back guard: parsing sibling projection of Notes/d.org failed",
     "[OrgMode] File change error Notes.org: write-back guard: sibling projection of Notes/d.org parsed"),
    ("typed-word-lost", DAMAGE, r"a typed word is in no file and in no line of the store: \[",
     'a typed word is in no file and in no line of the store: ["user1 in a"]',
     'a typed word is in no line of the store: ["user1 in a"]'),
    ("typed-word-gone-with-its-line", DAMAGE, r"a word of the user that Holon had not read went with its line, and no "
     r"notice names it: \[",
     'a word of the user that Holon had not read went with its line, and no notice names it: ["user1 in a"]',
     'a word of the user went with its line, and a notice names it: ["user1 in a"]'),
    ("text-differs", DAMAGE, r"the store and the file hold other texts of one line: \[",
     'the store and the file hold other texts of one line: ["a: \\"a user1\\" in Notes.org, \\"a\\" in the store"]',
     "the store and the file hold one text of a line"),
    ("removal-without-a-reason-refused", REST,
     "UNGROUNDED WRITE-BACK REMOVAL|write-back would remove on-disk blocks that no op sanctioned",
     "UNGROUNDED WRITE-BACK REMOVAL: 2 of 131 on-disk block(s) would be DELETED", "WRITE-BACK REMOVAL: 2 of 131"),
    ("parent-cycle-reported", REST, "parent cycle reached from ",
     "[nearest_page_ancestor] parent cycle reached from block:f at block:f", "[nearest_page_ancestor] no parent"),
    ("moved-subtree-did-not-land", REST, "blocks failed to land under this document",
     "2 blocks failed to land under this document", "2 blocks landed under this document"),
    ("move-lost-to-an-overruled-edit", REST, "Holon moves lost by an overruled file edit that did not hold the move",
     "Holon moves lost by an overruled file edit that did not hold the move: a moved from below notes-page to below e",
     "Holon moves: a moved from below notes-page to below e"),
    ("moved-line-in-no-store", DAMAGE, MOVES + r"None(?!, a save of \S+ by the user took it out)",
     'Holon moves whose block the store lost or put elsewhere: ["a moved from below f to below b, the store has None"]',
     'Holon moves whose block the store lost or put elsewhere: '
     r'["a moved from below f to below b, the store has Some(\"c\")"]'),
    ("changed-line-gone-with-the-users-deletion", DAMAGE, MOVES + r"None, a save of \S+ by the user took it out",
     'Holon moves whose block the store lost or put elsewhere: ["a moved from below f to below b, the store has None, a '
     'save of Notes.org by the user took it out, and no notice names it though Holon had changed the line too"]',
     'Holon moves whose block the store lost or put elsewhere: ["a moved from below f to below b, the store has None, '
     'and no save of the user took it out"]'),
    ("move-gone-with-a-line-the-user-deleted", REST, "Holon moves of lines a user save took out, gone with the line: ",
     'Holon moves of lines a user save took out, gone with the line: ["a moved from below f to below b, the store has '
     'None, a save of Notes.org by the user took it out"]',
     'Holon moves whose block the store lost or put elsewhere: ["a moved from below f to below b, the store has None, a '
     'save of Notes.org by the user took it out, and no notice names it though Holon had changed the line too"]'),
    ("move-lost-at-a-rename", DAMAGE,
     r"Holon moves lost when the user renamed the file, and no notice names the line: \[",
     'Holon moves lost when the user renamed the file, and no notice names the line: ["c moved from below b to below d, '
     'the store has Some(\\"b\\")"]',
     "Holon moves lost when the user renamed the file, and a notice names the line"),
    ("move-undone", DAMAGE, "Holon moves that the store undid",
     'Holon moves that the store undid: ["b moved from below a to below d"]', "Holon moves that the store kept: []"),
    ("move-lost-and-told", REST, "Holon moves that the store does not hold, and a standing notice names the line: ",
     'Holon moves that the store does not hold, and a standing notice names the line: ["b moved from below a to below d, the '
     'store has Some(\\"a\\")"]',
     'Holon moves that the store does not hold, and a withdrawn notice names the line: ["b moved from below a to below '
     'd, the store has Some(\\"a\\")"]'),
    ("unreadable-file-without-a-notice", DAMAGE, "a file that Holon cannot read stands without a notice",
     "a file that Holon cannot read stands without a notice: /tmp/Notes.org",
     "a file that Holon cannot read stands with a notice: /tmp/Notes.org"),
    ("move-put-elsewhere", DAMAGE, MOVES + "Some",
     'Holon moves whose block the store lost or put elsewhere: '
     r'["a moved from below f to below b, the store has Some(\"c\")"]',
     'Holon moves whose block the store lost or put elsewhere: ["a moved from below f to below b, the store has None"]'),
    ("change-after-the-read", REST,
     "Holon moves of blocks a user save deleted before the move",
     'Holon moves of blocks a user save deleted before the move: ["b moved from below a to below d"]',
     'Holon moves of blocks a user save deleted after the move: ["b moved from below a to below d"]'),
    ("stopped-by-the-rig", REST,
     r"^a store block$|^RIG: |^no file states a block the store does not hold: "
     r"|^every page is in the store, and the file sync creates |^move the line \S+ to \S+: no file holds it as a leaf",
     "no file states a block the store does not hold: block:b below block:other-page", "a store block of b"),
]
IN_NO_STORE = ("moved-line-in-no-store", "line-deleted-by-no-save", "line-the-user-moved-lost")
IN_NO_STORE_ON_MAIN = (
    "main has cases of moved-line-in-no-store and line-deleted-by-no-save itself until #2243 has landed, so main against "
    "main ends red by them too"
)
KNOWN_ENDS = (COPY_CLASS, STOPPED_CLASS, AFTER_ITSELF_CLASS, MOVED_OUT_CLASS)
BY_CHANCE = (
    "a class that both sides have in 2 of 640 cases is missing on the base in about 1 of 8 series, so a class that the "
    "base lacks needs a forced or replayed case"
)
QUOTED = re.compile(r'"((?:[^"\\]|\\.)*)"')
LISTS = re.compile(r"at rest: (?=\[)|the write-back reports (?=\[)")
LEVEL = {name: level for name, level, *_ in CLASSES}
ANY_DAMAGE = "any damage class"


NAMES = re.compile(r"the save deleting (\S+) names (\S+) that the store holds as no page, and no conflict copy holds the "
                   r"save with a notice naming it: ")
DOES_NOT_SETTLE = "the write-back does not settle: "
PANIC = re.compile(r"^thread .* panicked at (\S+):\d+:\d+:\n(.*)$", re.M)
RIG = "a_change_in_holon_reaches_its_files_whole.rs"
MOVED_OUT = re.compile(r"a reported copy of a deleted line that Holon put back and then moved out of the file: "
                       r'\[("[^"]*"(?:, "[^"]*")*)\]')
BACK = re.compile(r"(\S+) is back in \S*?([^/\s]+) that does not own it")
NOTICE = re.compile(r"^notice: (\S+) files \[(.*?)\] blocks \[(.*?)\]", re.M)
PUT_BACK, TWO_FILES, ONE_FILE = "deleted_block_changed_in_holon", "block_in_two_files", "block_in_one_file_again"


def copy_is_reported(back, log):
    """Whether notices in `log` name the line of the text `back`: Holon put it back into the file, and after that its
    copy there and in another file stands reported."""
    line, file = BACK.fullmatch(back).groups()
    heard = [(kind, QUOTED.findall(files)) for kind, files, blocks in NOTICE.findall(log)
             if QUOTED.findall(blocks)[:1] == [line]]
    if (PUT_BACK, [file]) not in heard:
        return False
    since = [notice for notice in heard[heard.index((PUT_BACK, [file])):] if notice[0] in (TWO_FILES, ONE_FILE)]
    return bool(since) and since[-1][0] == TWO_FILES and file in since[-1][1] and len(since[-1][1]) > 1


def known_ends(text, log):
    """The red `text`, with the class in place of each text whose proof stands in `log`, the output of its case."""
    def copy_kept(red):
        proof = (f"RIG: the save deleting {red[1]} is not the last, and a notice naming {red[2]} gives a copy with the "
                 "last save word for word")
        return f"{COPY_CLASS}: " if proof in log.splitlines() else red[0]
    text = NAMES.sub(copy_kept, text)
    text = MOVED_OUT.sub(lambda red: f"{MOVED_OUT_CLASS}: " if all(copy_is_reported(back, log) for back in
                                                                   QUOTED.findall(red[1])) else red[0], text)
    panics = PANIC.findall(log)
    at = next((n for n, (_, words) in enumerate(panics) if words.startswith(DOES_NOT_SETTLE)), 0)
    # Another panic beside the one of the rig can be a cause of its own.
    if text.startswith(DOES_NOT_SETTLE) and at == 1 and panics[0][0].endswith(RIG):
        words = panics[0][1]
        put = re.fullmatch(r"the block before: put (\S+) after (\S+)", words)
        name = STOPPED_CLASS if words == "a store block" else AFTER_ITSELF_CLASS if put and put[1] == put[2] else None
        if name:
            return text.replace(DOES_NOT_SETTLE, f"{name}: ", 1)
    return text


def fits(part):
    return {name for name, _, words, *_ in CLASSES if re.search(words, part)}


def parts_of(text):
    """The quoted entries of the lists at rest (two of them where the text says `beside it`) and of the reports."""
    for start in LISTS.finditer(text):
        at = start.end()
        while text.startswith("[", at):
            at += 1
            while entry := QUOTED.match(text, at):
                yield re.sub(r"\\(.)", r"\1", entry[1])
                at = entry.end() + 2 * text.startswith(", ", entry.end())
            at += 2


def no_class(part):
    """A text without a class, with no id, path, time or number, so that both sides name one fault with one text."""
    part = re.sub(r"/tmp/\.tmp\w+/", "", part)
    part = re.sub(r"\b(new\d+|[a-f]|notes-page|other-page)\b(?!\.org)", "X", part)
    return "NO CLASS: " + re.sub(r"\d+(\.\d+)?([mµn]?s\b)?", "N", part)[:200]


def classes_of(red, log=""):
    text = known_ends(re.sub(r"^(Test|Case) failed: ", "", red), log)
    # The entries of this list look like files that differ for another reason.
    kept = re.compile(re.escape(OLD_FILE_KEEPS) + r"[^\[]*\[(?:" + QUOTED.pattern + r"(?:, )?)*\]")
    found = {"old-file-keeps-moved-lines"} if OLD_FILE_KEEPS in text else set()
    text = kept.sub("", text)
    parts = list(parts_of(text))
    found |= fits(text).union(*map(fits, parts)) | {no_class(part) for part in parts if not fits(part)}
    if WHOLE_AT_REST in text:
        found = {WHOLE.get(name, name) for name in found}
    return found or {no_class(text)}


def chance(lane, base, cases):
    """The chance of `lane` or more red cases of `lane + base` on the lane's side when both sides are the same."""
    both = lane + base
    ways = sum(math.comb(cases, n) * math.comb(cases, both - n) for n in range(lane, min(both, cases) + 1))
    return ways / math.comb(2 * cases, both)


def cases_in(log):
    """The number, the text and the output of each case: a case prints its line at its end."""
    start = 0
    for case in re.finditer(r"^random case (\d+): (.*)$", log, re.M):
        yield case[1], case[2], log[start:case.start()]
        start = case.end()


def read(folder, cases):
    """The classes of the red cases of one side, each with its cases; None when a case is missing."""
    classes, ran, red, drawn = collections.defaultdict(list), 0, 0, collections.Counter()
    for log in sorted(pathlib.Path(folder).glob("*.log")):
        words = log.read_text(errors="replace")
        for counts in re.findall(r"^draws of random cases: (.*)$", words, re.M):
            drawn.update({step: int(n) for step, n in re.findall(r'"step: ([^"]*)": (\d+)', counts)})
        for number, text, output in cases_in(words):
            ran += 1
            if text != "green":
                red += 1
                for name in classes_of(text.removeprefix("red: "), output):
                    classes[name].append(f"{log.stem}:{number}")
    if damaged := {case for name, of in classes.items() if LEVEL.get(name, DAMAGE) == DAMAGE for case in of}:
        classes[ANY_DAMAGE] = sorted(damaged)
    print(f"{folder}: {ran} of {cases} cases ran, {red} red")
    for step, n in sorted(drawn.items()):
        print(f"    drawn {n} times: {step}")
    return classes if ran == cases else None


def compare(lane, base, cases):
    """Prints the table; the findings."""
    findings = []
    rows = {name: LEVEL.get(name, DAMAGE) for name in [*LEVEL, *sorted((lane.keys() | base.keys()) - LEVEL.keys())]}
    for level in (DAMAGE, REST):
        print(f"\n{level}: class | lane | base | p")
        for name in (name for name, of in rows.items() if of == level and (name in lane or name in base)):
            here, there = lane.get(name, []), base.get(name, [])
            p = chance(len(here), len(there), cases)
            print(f"{name} | {len(here)} | {len(there)} | {p:.3f}")
            if level == DAMAGE and here and (not there or p < 0.05 or name in IN_NO_STORE):
                findings.append(name)
                print(f"    lane cases: {' '.join(here)}")
    return findings


def sure(findings, lane, base, cases):
    """The findings beyond chance."""
    return [name for name in findings
            if name in IN_NO_STORE or chance(len(lane[name]), len(base.get(name, [])), cases) < 0.05]


def self_check():
    for name, _, words, fit, near in CLASSES:
        for text in (fit, f'Case failed: 0 orders that nobody made: [] at rest: ["{quote(fit)}"] reported: []'):
            # Only a text at the start of a red is stopped by the rig.
            assert (name in classes_of(text)) and not any(c.startswith("NO CLASS") for c in classes_of(text)), (name, text)
        assert name not in classes_of(near), (name, near)
    entries = [(name, fit) for name, _, _, fit, _ in CLASSES if name not in ("old-file-keeps-moved-lines",)]
    for seed in range(300):
        draw = random.Random(seed)
        drawn = draw.sample(entries, draw.randint(1, 5))
        unknown = [f"planted fault {n}: a \"b\" [c]" for n in range(draw.randint(0, 1))]
        parts = [fit for _, fit in drawn] + unknown
        draw.shuffle(parts)
        inside = ", ".join(f'"{quote(part)}"' for part in parts)
        head = draw.choice(["0 orders that nobody made: [] at rest: ", "the write-back reports "])
        beside = draw.choice([WHOLE_AT_REST, "beside it, at rest: [] [] classes: []"])
        got = classes_of(f"Case failed: {head}[{inside}] reported: [] {beside}")
        want = {name for name, _ in drawn} | {no_class(part) for part in unknown}
        if beside == WHOLE_AT_REST:
            want = {WHOLE.get(name, name) for name in want}
        assert got == want, (seed, got ^ want)
    known_ends_check()
    verdicts_check()
    assert no_class("new12 lies 3.5ms in /tmp/.tmpAb1/f.org") == no_class("a lies 41ms in /tmp/.tmpXy/f.org")
    assert abs(chance(3, 1, 4) - 17 / 70) < 1e-12 and chance(0, 5, 640) == 1
    red = lambda n: {"never-at-rest": ["x"] * n}
    for lane, base, found in [(1, 0, True), (20, 20, False), (40, 20, True), (0, 9, False)]:
        assert bool(compare({k: v for k, v in red(lane).items() if v}, {k: v for k, v in red(base).items() if v}, 640)) == found
    assert compare({"deleted-line-came-back": ["x"] * 40}, {}, 640) == []
    for name in IN_NO_STORE:
        assert compare({name: ["x"]}, {name: ["x"] * 40}, 640) == [name] and compare({}, {name: ["x"]}, 640) == []
    assert compare({"NO CLASS: z": ["x"]}, {}, 640) == ["NO CLASS: z"]
    sides = {"never-at-rest": ["x"], "text-differs": ["x"] * 8, "line-deleted-by-no-save": ["x"]}, {}
    assert sure(compare(*sides, 64), *sides, 64) == ["line-deleted-by-no-save", "text-differs"]
    for name, here, there, code in [("never-at-rest", 1, 0, None), ("never-at-rest", 4, 0, None), ("never-at-rest", 5, 0, 1),
                                    ("never-at-rest", 20, 20, None), (IN_NO_STORE[0], 1, 1, 1)]:
        fit = next(fit for of, _, _, fit, _ in CLASSES if of == name)
        with tempfile.TemporaryDirectory() as folder:
            for side, n in (("lane", here), ("base", there)):
                pathlib.Path(folder, side).mkdir()
                ends = [f"red: Case failed: {fit}"] * n + ["green"] * (640 - n)
                pathlib.Path(folder, side, "1.log").write_text(
                    "".join(f"random case {at}: {end}\n" for at, end in enumerate(ends)))
            assert main(["640", f"{folder}/lane", f"{folder}/base"]) == code, (name, here, there)
    spread = [next(fit for of, _, _, fit, _ in CLASSES if of == name)
              for name in ("never-at-rest", "text-differs", "text-nowhere", "typed-word-lost")]
    apart, together = [[text] for text in spread for _ in range(4)], [spread] * 4
    without_a_class = [[spread[0]]] * 4 + [["planted fault"]] * 4
    for reds, code in ((apart, 1), (together, None), (without_a_class, 1)):
        with tempfile.TemporaryDirectory() as folder:
            for side, texts in (("lane", reds), ("base", [])):
                pathlib.Path(folder, side).mkdir()
                ends = ["red: Case failed: " + " and also ".join(of) for of in texts] + ["green"] * (640 - len(texts))
                pathlib.Path(folder, side, "1.log").write_text(
                    "".join(f"random case {at}: {end}\n" for at, end in enumerate(ends)))
            assert main(["640", f"{folder}/lane", f"{folder}/base"]) == code, reds
    print("org-sync-series: self-check ok")


def verdicts_check():
    """The exit code of 40 red cases against none, for lines in no store and edits that do not come in."""
    failed = ('the write-back reports ["[on_file_changed] doc walk (`get_blocks`) returned 3 of 4 expected blocks", '
              '"ingest FAILED partway"] ')
    moves = "Holon moves whose block the store lost or put elsewhere: "
    lost = "b moved from below a to below d, the store has None"
    by_the_user = "a save of Notes.org by the user took it out"
    put = 'c moved from below a to below d, the store has Some("e")'
    placed = ('the write-back reports ["ordering.place_all failed: place: block block:b not found", '
              '"[OrgMode] File change error Notes.org: ordering.place_all failed: place: block block:b not found"] ')
    for text, code in [
        (placed + WHOLE_AT_REST, None),
        (placed + "beside it, at rest: [] [] classes: []", 1),
        (placed.replace(" not found", " not placed") + WHOLE_AT_REST, 1),
        ('a typed word is in no file and in no line of the store: ["user1 in a"]', 1),
        ('a word of the user that Holon had not read went with its line, and no notice names it: ["user1 in a"]', 1),
        ('the store and the file hold other texts of one line: ["a: \\"a\\" in Notes.org, \\"b\\" in the store"]', 1),
        (f'{moves}["{lost}"]', 1),
        (f'{moves}["{quote(put)}", "{lost}"]', 1),
        (f'{moves}["{lost}", "{quote(put)}"]', 1),
        (f'{moves}["{quote(put)}"]', 1),
        (f'Holon moves that the store undid: ["{quote(put)}"]', 1),
        (f'Holon moves that the store does not hold, and a standing notice names the line: ["{quote(put)}"]', None),
        (f'Holon moves of lines a user save took out, gone with the line: ["{lost}, {by_the_user}"]', None),
        (f'{moves}["{lost}, {by_the_user}, and no notice names it though Holon had changed the line too"]', 1),
        (f'{moves}["{lost}, and no save of the user took it out"]', 1),
        (f'{moves}["{quote(put)}"] and also a put-back line lost to a user save that landed inside: []', 1),
        ('0 orders that nobody made: [] at rest: ["/tmp/.tmpA/Notes.org is refused after its correction"] reported: []', 1),
        ('a refusal at rest disagrees with the slug check at rest: ["/tmp/.tmpA/Notes.org refused for block:d but the check '
         'at rest admits it: no other file declares it"]', 1),
        ('a refusal at rest disagrees with the slug check at rest: ["block:c is contested by [\\"/tmp/.tmpA/Other.org\\", '
         '\\"/tmp/.tmpA/Notes.org\\"] but no refusal is live"]', 1),
        (failed + "beside it, at rest: [] [] classes: []", 1),
        (failed + WHOLE_AT_REST, None),
        *((f'the write-back reports ["{words}"] {beside}', code)
          for words in ("this block's edit is NOT written to disk", "page identity-file pre-flight failed",
                        "until it can be read, the claim it holds cannot be released",
                        "write-back guard: parsing sibling projection of Notes/d.org failed")
          for beside, code in ((WHOLE_AT_REST, None), ("beside it, at rest: [] [] classes: []", 1))),
    ]:
        with tempfile.TemporaryDirectory() as folder:
            sides = [pathlib.Path(folder, side) for side in ("lane", "base")]
            for side, end in zip(sides, (f"red: Case failed: {text}", "green")):
                side.mkdir()
                (side / "1.log").write_text("".join(f"random case {n}: {end}\n" for n in range(40)))
            assert main(["40", *map(str, sides)]) == code, text


def known_ends_check():
    """Each class of `known_ends` with its proof, and without it: then the text stays damage."""
    names = ("the save deleting new142 names a that the store holds as no page, and no conflict copy holds the save with "
             "a notice naming it: [Overrule { text: \"#+ID: a\" }]")
    names = f'Case failed: 0 orders that nobody made: [] at rest: ["{quote(names)}"] reported: []'
    settle = DOES_NOT_SETTLE + 'sent 13, applied 13, ["document re-renders are queued"], []'
    kept = ("RIG: the save deleting {} is not the last, and a notice naming {} gives a copy with the last save word for "
            "word\n")
    panic = lambda words, file=RIG: f"\nthread 'x' (1) panicked at crates/holon-orgmode/tests/{file}:1:2:\n{words}\nnote: x\n"
    ended, stopped = panic(settle), panic("a store block")
    itself, other = (panic(f"the block before: put block:c after block:{after}") for after in "cb")
    back = ('Case failed: a reported copy of a deleted line that Holon put back and then moved out of the file: '
            '["e is back in /tmp/.tmpV8GMLD/Other.org that does not own it"] at crates/x.rs:4931')
    second = back.replace("own it\"]", "own it\", \"b is back in /tmp/.tmpV8GMLD/Other.org that does not own it\"]")
    behind = f'Case failed: the write-back reports [] beside it, at rest: [] [] classes: [{back[13:]}]'
    put_back = 'notice: deleted_block_changed_in_holon files ["Other.org"] blocks ["e"] \n'
    two_files = 'notice: block_in_two_files files ["Notes.org", "Other.org"] blocks ["e"] false\n'
    one_file = 'notice: block_in_one_file_again files [] blocks ["e"] \n'
    damage = "line-back-in-a-file-of-another-page"
    checks = [
        (back, put_back + two_files, MOVED_OUT_CLASS),
        (behind, put_back + two_files, MOVED_OUT_CLASS),
        (back, put_back, damage),
        (back, two_files, damage),
        (back, two_files + put_back, damage),
        (back, put_back + two_files + one_file, damage),
        (back, put_back + two_files + one_file.replace("[]", '["Notes.org", "Other.org"]'), damage),
        (back, put_back.replace('"e"', '"b"') + two_files, damage),
        (back, put_back + two_files.replace('"e"', '"b"'), damage),
        (back, put_back.replace("Other", "Notes") + two_files, damage),
        (back, put_back + two_files.replace("Other", "f"), damage),
        (back, put_back + two_files.replace('"Notes.org", ', ""), damage),
        (second, put_back + two_files, damage),
        (names, kept.format("new142", "a"), COPY_CLASS),
        (names, "", "text-nowhere"),
        (names, kept.format("new141", "a"), "text-nowhere"),
        (names, kept.format("new142", "b"), "text-nowhere"),
        (settle, stopped + ended, STOPPED_CLASS),
        (settle, ended, "never-at-rest"),
        (settle, ended + stopped, "never-at-rest"),
        (settle, panic("a store block", "file_sync_controller.rs") + ended, "never-at-rest"),
        (settle, stopped + panic("another cause") + ended, "never-at-rest"),
        (settle, itself + ended, AFTER_ITSELF_CLASS),
        (settle, other + ended, "never-at-rest"),
        (settle, ended + itself, "never-at-rest"),
    ]
    for red, output, want in checks:
        # The proof of the case before is no proof.
        before = f"{kept.format('new142', 'a')}{stopped}{put_back}{two_files}random case 0: green\n"
        log = f"{before}{output}random case 1: red: {red}\nsteps\n"
        (_, _, _), (_, text, own) = cases_in(log)
        got = classes_of(text.removeprefix("red: "), own)
        assert got == {want}, (red, output, got)
        assert LEVEL[want] == (REST if want in KNOWN_ENDS else DAMAGE), want


def quote(text):
    return text.replace("\\", "\\\\").replace('"', '\\"')


def main(argv):
    if argv == ["--self-check"]:
        return self_check()
    if len(argv) != 3:
        sys.exit(__doc__)
    cases = int(argv[0])
    lane, base = read(argv[1], cases), read(argv[2], cases)
    if lane is None or base is None:
        print("org-sync-series: NO VERDICT, not all cases ran: read the end of each log")
        return 2
    findings = compare(lane, base, cases)
    beyond = sure(findings, lane, base, cases)
    if one_side := [name for name in findings if name not in beyond]:
        print(f"\norg-sync-series: SEEN ON ONE SIDE, needs a forced or replayed case: {', '.join(one_side)}")
        print(f"By chance: {BY_CHANCE}")
    if beyond:
        print(f"\norg-sync-series: FINDING: {', '.join(beyond)}")
        print(f"The test: one-sided Fisher exact test, p below 0.05; one case is enough for {', '.join(IN_NO_STORE)}")
        if any(name in IN_NO_STORE for name in beyond):
            print(f"In no store: {IN_NO_STORE_ON_MAIN}")
        return 1
    print("\norg-sync-series: no more damage than the base beyond chance")


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
