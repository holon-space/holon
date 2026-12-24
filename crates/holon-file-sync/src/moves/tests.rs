//! Fixed cases of the decisions about two files, each from a state where files
//! and store agree, up to what the user sees at rest.
//!
//! A page is written as its lines: a point for each level, the name, and the
//! text where it is another word than the name: `x=one .c`. A line whose name
//! begins with `page` is a page.

use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;

use holon_api::BlockWriteField;
use holon_api::Value;
use holon_api::block::Block;

use super::*;
use crate::format::Parsed;
use crate::lines::Known;
use crate::lines::with_ids;
use crate::store_port::StoreVersion;

const A: usize = 0;
const B: usize = 1;
const C: usize = 2;
const NAMES: [&str; 3] = ["A", "B", "C"];

type Pages = [&'static str; 3];
type Text = Vec<StoredBlock>;

#[derive(Debug, Clone, Copy)]
enum Step {
    /// The user or a program saves this text.
    Save(usize, &'static str),
    /// The file has this text, and it cannot be taken in.
    Refused(usize, &'static str),
    /// The user changes the store to these pages in Holon.
    Holon(Pages),
    Read(usize),
    /// Holon stops after the store change, before the record is saved.
    ReadStopped(usize),
    /// The store changes to these pages after the decision.
    ReadBeside(usize, Pages),
    Write(usize),
    /// Holon stops after the file is written, before the record is closed.
    WriteStopped(usize),
    FileGone(usize),
    Seconds(u64),
}
use Step::*;

/// What the user sees at the end: the pages, the kept copies, the notes, and
/// the lines that wait.
struct Case {
    name: &'static str,
    start: Pages,
    steps: &'static [Step],
    /// Each of these orders ends the same way.
    orders: &'static [&'static [Step]],
    pages: Pages,
    also: &'static [&'static str],
}

const NO_ORDER: &[&[Step]] = &[&[]];
const TWO: &[&[Step]] = &[
    &[Read(A), Read(B)],
    &[Read(B), Read(A)],
    &[Read(A), Write(A), Read(B)],
    &[Read(B), Write(B), Read(A)],
];
const THREE: &[&[Step]] = &[
    &[Read(A), Read(B), Read(C)],
    &[Read(A), Read(C), Read(B)],
    &[Read(B), Read(A), Read(C)],
    &[Read(B), Read(C), Read(A)],
    &[Read(C), Read(A), Read(B)],
    &[Read(C), Read(B), Read(A)],
];

const CASES: &[Case] = &[
    // A line that the user moves.
    Case {
        name: "a cut line with its child comes to the other page",
        start: ["x=one .c y", "z", ""],
        steps: &[Save(A, "y"), Save(B, "z x=one .c")],
        orders: TWO,
        pages: ["y", "z x=one .c", ""],
        also: &[],
    },
    Case {
        name: "a cut line that was edited after the paste",
        start: ["x=one", "z", ""],
        steps: &[Save(A, ""), Save(B, "z x=two")],
        orders: TWO,
        pages: ["", "z x=two", ""],
        also: &[],
    },
    Case {
        name: "a cut line that Holon edited too",
        start: ["x=one", "z", ""],
        steps: &[Holon(["x=new", "z", ""]), Save(A, ""), Save(B, "z x=two")],
        orders: TWO,
        pages: ["", "z x=new", ""],
        also: &["kept x=two", "note old text x"],
    },
    Case {
        name: "a line that only Holon edited",
        start: ["x=one", "z", ""],
        steps: &[Holon(["x=new", "z", ""]), Save(A, ""), Save(B, "z x=one")],
        orders: TWO,
        pages: ["", "z x=new", ""],
        also: &[],
    },
    Case {
        name: "a paste of the text from before the last write",
        start: ["x=old", "z", ""],
        steps: &[
            Holon(["x=new", "z", ""]),
            Write(A),
            Save(A, ""),
            Save(B, "z x=old"),
        ],
        orders: TWO,
        pages: ["", "z x=new", ""],
        also: &["note old text x"],
    },
    Case {
        name: "a changed paste of a line that Holon set back",
        start: ["x=old", "z", ""],
        steps: &[
            Holon(["x=new", "z", ""]),
            Write(A),
            Holon(["x=old", "z", ""]),
            Save(A, ""),
            Save(B, "z x=two"),
        ],
        orders: TWO,
        pages: ["", "z x=old", ""],
        also: &["kept x=two", "note old text x"],
    },
    Case {
        name: "a stop after the store change of a move",
        start: ["x=one .c", "z", ""],
        steps: &[Save(A, ""), Save(B, "z x=two .c"), ReadStopped(B)],
        orders: TWO,
        pages: ["", "z x=two .c", ""],
        also: &[],
    },
    Case {
        name: "the new parent goes to a third page before the move lands",
        start: ["x", "p", ""],
        steps: &[Save(A, ""), Save(B, "p .x"), ReadBeside(B, ["x", "", "p"])],
        orders: TWO,
        pages: ["", "x", "p"],
        also: &[],
    },
    // A line that two files show.
    Case {
        name: "a pasted line waits before it is a copy",
        start: ["x=one", "z", ""],
        steps: &[Save(B, "z x=one"), Read(B), Seconds(29)],
        orders: TWO,
        pages: ["x=one", "z", ""],
        also: &["B waits x"],
    },
    Case {
        name: "a pasted line becomes a copy",
        start: ["x=one .c", "z", ""],
        steps: &[
            Save(B, "z x=one .c"),
            Read(B),
            Seconds(20),
            Read(B),
            Seconds(10),
        ],
        orders: TWO,
        pages: ["x=one .c", "z copy=one .copy=c", ""],
        also: &[],
    },
    Case {
        name: "a pasted line whose original is cut later",
        start: ["x=one", "z", ""],
        steps: &[Save(B, "z x=one"), Read(B), Seconds(20), Save(A, "")],
        orders: TWO,
        pages: ["", "z x=one", ""],
        also: &[],
    },
    Case {
        name: "a pasted line becomes a copy while its original is edited",
        start: ["x=one", "z", ""],
        steps: &[Save(B, "z x=one"), Read(B), Seconds(30), Save(A, "x=two")],
        orders: TWO,
        pages: ["x=two", "z copy=one", ""],
        also: &[],
    },
    Case {
        name: "Holon deletes the original of a pasted line",
        start: ["x=one", "z", ""],
        steps: &[Save(B, "z x=one"), Read(B), Holon(["", "z", ""]), Write(A)],
        orders: TWO,
        pages: ["", "z x=one", ""],
        also: &["note life x"],
    },
    Case {
        name: "a paste of a line that Holon deleted, and the original stays as it was",
        start: ["x=one", "z", ""],
        steps: &[Holon(["", "z", ""]), Save(B, "z x=one")],
        orders: &[&[Read(B), Read(A), Write(A)]],
        pages: ["", "z x=one", ""],
        also: &["note life x"],
    },
    Case {
        name: "a paste of a line that Holon deleted, read when no file has the line",
        start: ["x=one", "z", ""],
        steps: &[Holon(["", "z", ""]), Save(B, "z x=one")],
        orders: &[&[Read(A), Write(A), Read(B)]],
        pages: ["", "z x=one", ""],
        also: &[],
    },
    Case {
        name: "a paste of a line that Holon deleted, and the original is edited",
        start: ["x=one", "z", ""],
        steps: &[Holon(["", "z", ""]), Save(B, "z x=one"), Save(A, "x=two")],
        orders: &[
            &[Read(A), Read(B), Seconds(30)],
            &[Read(B), Read(A), Seconds(30)],
        ],
        pages: ["x=two", "z copy=one", ""],
        also: &["note life x"],
    },
    Case {
        name: "two files have a copy of a line of the other one, and Holon deletes both",
        start: ["x=one", "z", ""],
        steps: &[Save(A, "x=one z"), Save(B, "z x=one"), Holon(["", "", ""])],
        orders: TWO,
        pages: ["z", "x=one", ""],
        also: &["note life x", "note life z"],
    },
    Case {
        name: "Holon moves the original to the page of the pasted line",
        start: ["x=one", "z", ""],
        steps: &[Save(B, "z x=one"), Read(B), Holon(["", "z x=new", ""])],
        orders: TWO,
        pages: ["", "z x=new", ""],
        also: &[],
    },
    Case {
        name: "a line of Holon pasted over its old text in the old file",
        start: ["x=old", "z", ""],
        steps: &[Holon(["", "z x=new", ""]), Write(B), Save(A, "x=new")],
        orders: &[&[Read(A), Read(B)], &[Read(B), Read(A)]],
        pages: ["", "z x=new", ""],
        also: &["A waits x"],
    },
    Case {
        name: "a pasted line that was cut again after a stop",
        start: ["x=one", "z", ""],
        steps: &[
            Save(B, "z x=one"),
            Read(B),
            Save(A, ""),
            ReadStopped(B),
            Save(B, "z"),
        ],
        orders: TWO,
        pages: ["", "z", ""],
        also: &[],
    },
    Case {
        name: "a cut parent with a child of Holon, deleted after a stop",
        start: ["x", "z", ""],
        steps: &[
            Holon(["x .c", "z", ""]),
            WriteStopped(A),
            Save(A, ""),
            Save(B, "z x .c"),
            Read(B),
            Read(A),
            Save(B, "z"),
        ],
        orders: TWO,
        pages: ["", "z", ""],
        also: &[],
    },
    // A file that cannot be read.
    Case {
        name: "a paste waits for a refused file whose record has the line",
        start: ["x=one", "z", ""],
        steps: &[Refused(A, "y"), Save(B, "z x=one")],
        orders: TWO,
        pages: ["x=one", "z", ""],
        also: &["B waits x"],
    },
    Case {
        name: "a paste moves the line when the refusal ends",
        start: ["x=one", "z", ""],
        steps: &[
            Refused(A, "y"),
            Save(B, "z x=one"),
            Read(B),
            Seconds(60),
            Save(A, "y"),
        ],
        orders: TWO,
        pages: ["y", "z x=one", ""],
        also: &[],
    },
    Case {
        name: "a cut waits for a refused file that names the line",
        start: ["x=one", "z", ""],
        steps: &[Save(A, ""), Refused(B, "z x=one")],
        orders: TWO,
        pages: ["x=one", "z", ""],
        also: &["A waits x"],
    },
    Case {
        name: "a cut moves the line when the refusal ends",
        start: ["x=one", "z", ""],
        steps: &[
            Save(A, ""),
            Refused(B, "z x=one"),
            Read(A),
            Write(A),
            Save(B, "z x=one"),
        ],
        orders: TWO,
        pages: ["", "z x=one", ""],
        also: &[],
    },
    Case {
        name: "a child that Holon adds below a cut line that waits",
        start: ["x .c", "z", ""],
        steps: &[
            Save(A, ""),
            Refused(B, "z x"),
            Read(A),
            Holon(["x .c ..n", "z", ""]),
            Write(A),
        ],
        orders: TWO,
        pages: ["x .c ..n", "z", ""],
        also: &["A waits c", "A waits x"],
    },
    Case {
        name: "the same, and then the refusal ends",
        start: ["x .c", "z", ""],
        steps: &[
            Save(A, ""),
            Refused(B, "z x"),
            Read(A),
            Holon(["x .c ..n", "z", ""]),
            Write(A),
            Save(B, "z x"),
        ],
        orders: TWO,
        pages: ["", "z x .c ..n", ""],
        also: &["note put back c"],
    },
    Case {
        name: "a line that Holon put below a cut line that waits",
        start: ["x c", "z", ""],
        steps: &[
            Holon(["x .c", "z", ""]),
            Save(A, "c"),
            Refused(B, "z x"),
            Read(A),
            Write(A),
            Save(B, "z x"),
        ],
        orders: TWO,
        pages: ["c", "z x", ""],
        also: &[],
    },
    Case {
        name: "a child that a refused third file names stays",
        start: ["x .c", "z", ""],
        steps: &[Save(A, ""), Save(B, "z x"), Refused(C, "c")],
        orders: THREE,
        pages: ["c", "z x", ""],
        also: &["A waits c"],
    },
    // A line that Holon moves.
    Case {
        name: "a line that Holon moved stays there",
        start: ["x=one", "z", ""],
        steps: &[Holon(["", "z x=one", ""])],
        orders: TWO,
        pages: ["", "z x=one", ""],
        also: &[],
    },
    Case {
        name: "a line that Holon moved and the user edits in the old file",
        start: ["x=one", "z", ""],
        steps: &[Holon(["", "z x=one", ""]), Save(A, "x=two")],
        orders: TWO,
        pages: ["", "z x=two", ""],
        also: &[],
    },
    Case {
        name: "a line that Holon moved, cut from its new file",
        start: ["x=one", "z", ""],
        steps: &[Holon(["", "z x=one", ""]), Write(B), Save(B, "z")],
        orders: TWO,
        pages: ["x=one", "z", ""],
        also: &["note put back x"],
    },
    Case {
        name: "a line that Holon moved and edited, cut from its new file",
        start: ["x=one", "z", ""],
        steps: &[Holon(["", "z x=new", ""]), Write(B), Save(B, "z")],
        orders: TWO,
        pages: ["x=new", "z", ""],
        also: &["note old text x", "note put back x"],
    },
    Case {
        name: "a line that Holon moved, cut from its new file into a third one",
        start: ["x", "z", ""],
        steps: &[Holon(["", "z x", ""]), Write(B), Save(B, "z"), Save(C, "x")],
        orders: THREE,
        pages: ["", "z", "x"],
        also: &[],
    },
    Case {
        name: "the same, and the third file is refused",
        start: ["x", "z", ""],
        steps: &[
            Holon(["", "z x", ""]),
            Write(B),
            Save(B, "z"),
            Refused(C, "x"),
        ],
        orders: THREE,
        pages: ["", "z x", ""],
        also: &["B waits x"],
    },
    Case {
        name: "a line that the user deleted and Holon moved",
        start: ["x=one", "z", ""],
        steps: &[Holon(["", "z x=one", ""]), Save(A, "")],
        orders: TWO,
        pages: ["", "z x=one", ""],
        also: &["note put back x"],
    },
    Case {
        name: "a section that the user deleted and Holon moved",
        start: ["x=one .c ..d", "z", ""],
        steps: &[Holon(["", "z x=one .c ..d", ""]), Save(A, "")],
        orders: TWO,
        pages: ["", "z x=one .c ..d", ""],
        also: &["note put back x"],
    },
    Case {
        name: "two lines that the user deleted, and Holon moved one below the other",
        start: ["x y", "z", ""],
        steps: &[Holon(["", "z x .y", ""]), Save(A, "")],
        orders: TWO,
        pages: ["", "z x .y", ""],
        also: &["note put back x", "note put back y"],
    },
    Case {
        name: "a line that both sides moved to the same page",
        start: ["x=one", "z", ""],
        steps: &[Holon(["", "z x=one", ""]), Save(A, ""), Save(B, "z x=one")],
        orders: TWO,
        pages: ["", "z x=one", ""],
        also: &[],
    },
    // What is below a moved line.
    Case {
        name: "a cut line whose child the user pasted alone",
        start: ["x .c", "z", ""],
        steps: &[Save(A, ""), Save(B, "z c")],
        orders: TWO,
        pages: ["", "z c", ""],
        also: &[],
    },
    Case {
        name: "a cut line whose child the user pasted nowhere",
        start: ["x .c ..d", "z", ""],
        steps: &[Save(A, ""), Save(B, "z x")],
        orders: TWO,
        pages: ["", "z x", ""],
        also: &[],
    },
    Case {
        name: "a cut line without the line between it and its grandchild",
        start: ["x .c ..d", "z", ""],
        steps: &[Save(A, ""), Save(B, "z x d")],
        orders: TWO,
        pages: ["", "z x d", ""],
        also: &[],
    },
    Case {
        name: "a cut line whose child stays in the old file",
        start: ["x .c d", "z", ""],
        steps: &[Save(A, "d c"), Save(B, "z x")],
        orders: TWO,
        pages: ["d c", "z x", ""],
        also: &[],
    },
    Case {
        name: "a cut line whose child stays, cut from its new file too",
        start: ["x .c", "z", ""],
        steps: &[Save(A, "c"), Save(B, "z x"), Read(A), Save(B, "z")],
        orders: TWO,
        pages: ["c", "z", ""],
        also: &[],
    },
    Case {
        name: "the child that stays goes below its own child",
        start: ["x .c ..d", "z", ""],
        steps: &[Save(A, "d .c"), Save(B, "z x")],
        orders: TWO,
        pages: ["d .c", "z x", ""],
        also: &[],
    },
    Case {
        name: "the child that stays goes below a line that Holon put below it",
        start: ["x .c d", "z", ""],
        steps: &[
            Holon(["x .c ..d", "z", ""]),
            Save(A, "d .c"),
            Save(B, "z x"),
        ],
        orders: TWO,
        pages: ["c .d", "z x", ""],
        also: &["note place c"],
    },
    Case {
        name: "Holon put a line below the child that stays",
        start: ["d x .c", "z", ""],
        steps: &[Holon(["x .c ..d", "z", ""]), Save(A, "d c"), Save(B, "z x")],
        orders: TWO,
        pages: ["c .d", "z x", ""],
        also: &[],
    },
    Case {
        name: "a line that Holon put below the moved line stays where that stood",
        start: ["d .c w e", "z", ""],
        steps: &[
            Holon(["d w e .c", "z", ""]),
            Save(A, "d .c w"),
            Save(B, "z e"),
        ],
        orders: TWO,
        pages: ["d w c", "z e", ""],
        also: &[],
    },
    Case {
        name: "a line that Holon put below the moved line and the user elsewhere",
        start: ["c d w e", "z", ""],
        steps: &[
            Holon(["d w e .c", "z", ""]),
            Save(A, "d .c w"),
            Save(B, "z e"),
        ],
        orders: TWO,
        pages: ["d w c", "z e", ""],
        also: &["note place c"],
    },
    Case {
        name: "a line that Holon put below the moved line and the user elsewhere, back at its old place",
        start: ["d w c e", "z", ""],
        steps: &[
            Holon(["d w e .c", "z", ""]),
            Save(A, "d .c w"),
            Save(B, "z e"),
        ],
        orders: TWO,
        pages: ["d .c w", "z e", ""],
        also: &[],
    },
    Case {
        name: "a child that Holon added below a moved line",
        start: ["x", "z", ""],
        steps: &[Holon(["x .n", "z", ""]), Save(A, ""), Save(B, "z x")],
        orders: TWO,
        pages: ["", "z x .n", ""],
        also: &[],
    },
    Case {
        name: "a child that Holon added below a child that is pasted nowhere",
        start: ["x .c", "z", ""],
        steps: &[Holon(["x .c ..n", "z", ""]), Save(A, ""), Save(B, "z x")],
        orders: TWO,
        pages: ["", "z x .c ..n", ""],
        also: &["note put back c"],
    },
    Case {
        name: "a page below a child that is pasted nowhere",
        start: ["x .c ..page", "z", ""],
        steps: &[Save(A, ""), Save(B, "z x")],
        orders: TWO,
        pages: ["", "z x .c ..page", ""],
        also: &["note put back c"],
    },
    Case {
        name: "a child that Holon edited and the user pasted nowhere",
        start: ["x .c=one", "z", ""],
        steps: &[Holon(["x .c=two", "z", ""]), Save(A, ""), Save(B, "z x")],
        orders: TWO,
        pages: ["", "z x .c=two", ""],
        also: &["note put back c"],
    },
    Case {
        name: "a child that the text from before the last write lacks",
        start: ["x", "z", ""],
        steps: &[
            Holon(["x .c", "z", ""]),
            Write(A),
            Save(A, ""),
            Save(B, "z x"),
        ],
        orders: TWO,
        pages: ["", "z x .c", ""],
        also: &["note put back c"],
    },
    // Holon moved a line of the file below the line that comes.
    Case {
        name: "a line of the file that Holon put below the moved line",
        start: ["x", "z c", ""],
        steps: &[Holon(["x .c", "z", ""]), Save(A, ""), Save(B, "z c x")],
        orders: TWO,
        pages: ["", "z x .c", ""],
        also: &[],
    },
    Case {
        name: "a line that Holon put below the moved line and the user moved",
        start: ["x", "z c", ""],
        steps: &[Holon(["x .c", "z", ""]), Save(A, ""), Save(B, "c z x")],
        orders: TWO,
        pages: ["", "z x .c", ""],
        also: &["note place c"],
    },
    Case {
        name: "a line that Holon and the user put below the moved line",
        start: ["x", "z c", ""],
        steps: &[Holon(["x .c", "z", ""]), Save(A, ""), Save(B, "z x .c")],
        orders: TWO,
        pages: ["", "z x .c", ""],
        also: &[],
    },
    Case {
        name: "a line pasted below a line that Holon put below it",
        start: ["x", "z c", ""],
        steps: &[Holon(["x .c", "z", ""]), Save(A, ""), Save(B, "z c .x")],
        orders: TWO,
        pages: ["", "z x .c", ""],
        also: &["note place x"],
    },
    Case {
        name: "a line that Holon put below the moved line, whose file is gone",
        start: ["", "z c", ""],
        steps: &[
            Holon(["", "z", "x .c"]),
            Write(C),
            FileGone(C),
            Save(B, "z c x"),
        ],
        orders: NO_ORDER,
        pages: ["", "z x .c", ""],
        also: &[],
    },
    Case {
        name: "a line that Holon put below the moved line, cut there",
        start: ["x", "z c", ""],
        steps: &[
            Holon(["x .c", "z", ""]),
            Write(A),
            Save(A, ""),
            Save(B, "z c x"),
        ],
        orders: TWO,
        pages: ["", "z c x", ""],
        also: &["note put back c"],
    },
    Case {
        name: "a line that Holon put below the moved line and its file keeps",
        start: ["x", "z c", ""],
        steps: &[
            Holon(["x .c", "z", ""]),
            Write(A),
            Save(A, "c"),
            Save(B, "z c x"),
        ],
        orders: TWO,
        pages: ["c", "z x", ""],
        also: &[],
    },
    // One cut is carried out one time.
    Case {
        name: "a moved line that Holon moves back before its old file is read",
        start: ["d e", "z", ""],
        steps: &[
            Save(A, "d"),
            Save(B, "z e"),
            Read(B),
            Holon(["d e", "z", ""]),
        ],
        orders: TWO,
        pages: ["d e", "z", ""],
        also: &[],
    },
    Case {
        name: "a moved line that is edited and copied back before its old file is read",
        start: ["d e", "z", ""],
        steps: &[
            Save(A, "d"),
            Save(B, "z e"),
            Read(B),
            Save(B, "z e=two"),
            Save(A, "d e=two"),
        ],
        orders: TWO,
        pages: ["d", "z e=two", ""],
        also: &["A waits e"],
    },
    Case {
        name: "a line that Holon edited and moved onto its waiting copy",
        start: ["e", "z", ""],
        steps: &[
            Save(B, "z e"),
            Read(B),
            Save(A, ""),
            Holon(["", "z e=new", ""]),
        ],
        orders: TWO,
        pages: ["", "z e=new", ""],
        also: &[],
    },
    Case {
        name: "a child that came off a moved line, cut before its file is read",
        start: ["d .c", "z", ""],
        steps: &[Save(A, "c"), Save(B, "z d"), Read(B), Save(A, "")],
        orders: TWO,
        pages: ["", "z d", ""],
        also: &[],
    },
    // A paste with a new shape.
    Case {
        name: "a paste with the child beside its parent",
        start: ["d .c x", "z", ""],
        steps: &[Save(A, ""), Save(B, "z d c x")],
        orders: TWO,
        pages: ["", "z d c x", ""],
        also: &[],
    },
    Case {
        name: "a paste with another line first and the child below it",
        start: ["d .c x", "z", ""],
        steps: &[Save(A, ""), Save(B, "z x .c d")],
        orders: TWO,
        pages: ["", "z x .c d", ""],
        also: &[],
    },
    Case {
        name: "a paste with the parent below its child",
        start: ["d .c x", "z", ""],
        steps: &[Save(A, ""), Save(B, "c .d z x")],
        orders: TWO,
        pages: ["", "c .d z x", ""],
        also: &[],
    },
    Case {
        name: "a copy with the child beside its parent waits",
        start: ["d .c", "z", ""],
        steps: &[Save(B, "z d c")],
        orders: TWO,
        pages: ["d .c", "z", ""],
        also: &["B waits c", "B waits d"],
    },
    Case {
        name: "a paste with one line two times",
        start: ["d .c x", "z", ""],
        steps: &[Save(A, ""), Save(B, "z c x c")],
        orders: TWO,
        pages: ["", "z c x again=c", ""],
        also: &[],
    },
    Case {
        name: "a paste with one line two times, one of them below another",
        start: ["d .c x", "z", ""],
        steps: &[Save(A, ""), Save(B, "z c d .c x")],
        orders: TWO,
        pages: ["", "z c d .again=c x", ""],
        also: &[],
    },
    // The open write of another file.
    Case {
        name: "an open write that names a line deleted since",
        start: ["x", "y", ""],
        steps: &[
            Holon(["x .y", "", ""]),
            WriteStopped(A),
            Holon(["x", "y", ""]),
            Save(B, ""),
            Save(A, ""),
            Read(B),
            Save(A, "x .y"),
        ],
        orders: TWO,
        pages: ["x .y", "", ""],
        also: &["note life y"],
    },
    Case {
        name: "an open write that names a line deleted since, after a stop",
        start: ["x", "y", ""],
        steps: &[
            Holon(["x .y", "", ""]),
            WriteStopped(A),
            Holon(["x", "y", ""]),
            Save(B, ""),
            Save(A, ""),
            ReadStopped(B),
            Save(A, "x .y"),
        ],
        orders: TWO,
        pages: ["x .y", "", ""],
        also: &["note life y"],
    },
];

#[test]
fn a_line_in_two_files_ends_as_the_user_expects() {
    let mut wrong = Vec::new();
    for case in CASES {
        for order in case.orders {
            let end = catch_unwind(AssertUnwindSafe(|| {
                let mut world = World::new(case.start);
                for step in case.steps.iter().chain(*order) {
                    world.step(*step);
                }
                world.rest();
                let end = world.seen();
                (0..3).for_each(|f| world.step(Write(f)));
                world.rest();
                (end, world.seen())
            }));
            let wanted = (
                case.pages.map(str::to_string),
                case.also.iter().map(|s| s.to_string()).collect(),
            );
            match end {
                Err(why) => {
                    let why = why.downcast_ref::<String>().map_or("?", String::as_str);
                    wrong.push(format!("{} {order:?}: {why}", case.name));
                }
                Ok((end, written)) => {
                    if end != wanted {
                        wrong.push(format!("{} {order:?}:\n    {end:?}", case.name));
                    } else if written != wanted {
                        wrong.push(format!(
                            "{} {order:?}, all files written:\n    {written:?}",
                            case.name
                        ));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

fn id(name: &str) -> LineId {
    EntityUri::block(name)
}

fn name(id: &LineId) -> &str {
    let name = id.as_str().trim_start_matches("block:");
    match name.split_once('-') {
        Some(("copy", _)) => "copy",
        Some(("line" | "second", _)) => "again",
        _ => name,
    }
}

fn is_page(block: &StoredBlock) -> bool {
    name(&block.block.id).starts_with("page")
}

/// A line whose name stands two times is in the map, as in [`Parsed::seconds`].
fn parse(page: usize, text: &str) -> (Text, BTreeMap<LineId, LineId>) {
    let new = |id: LineId, parent: LineId, text: &str| StoredBlock {
        block: Block {
            created_at: 0,
            updated_at: 0,
            ..Block::new_text(id, parent.clone(), text)
        },
        place: Place {
            parent,
            after: None,
        },
    };
    let mut out = vec![new(id(NAMES[page]), id("root"), "a page")];
    let mut seconds = BTreeMap::new();
    let mut up = vec![id(NAMES[page])];
    for (at, word) in text.split_whitespace().enumerate() {
        let word_name = word.trim_start_matches('.');
        let depth = word.len() - word_name.len();
        let (name, text) = word_name.split_once('=').unwrap_or((word_name, word_name));
        let mut own = id(name);
        if out.iter().any(|b| b.block.id == own) {
            own = id(&format!("at-{at}"));
            seconds.insert(own.clone(), id(name));
        }
        out.push(new(own.clone(), up[depth].clone(), text));
        up.truncate(depth + 1);
        up.push(own);
    }
    place(&mut out);
    (out, seconds)
}

/// Sets each place to the one of the order.
fn place(page: &mut Text) {
    let mut last: BTreeMap<LineId, LineId> = BTreeMap::new();
    for b in &mut page[1..] {
        b.place.after = last.insert(b.place.parent.clone(), b.block.id.clone());
        b.block.parent_id = b.place.parent.clone();
    }
}

fn show(page: &[StoredBlock]) -> String {
    let mut depth = BTreeMap::from([(&page[0].block.id, 0)]);
    let words: Vec<String> = page[1..]
        .iter()
        .map(|b| {
            let d = depth[&b.place.parent];
            depth.insert(&b.block.id, d + 1);
            let (name, text) = (name(&b.block.id), &b.block.content);
            let points = ".".repeat(d);
            if name == text {
                format!("{points}{name}")
            } else {
                format!("{points}{name}={text}")
            }
        })
        .collect();
    words.join(" ")
}

fn find<'s>(store: &'s [Text], id: &LineId) -> Option<(usize, &'s StoredBlock)> {
    store
        .iter()
        .enumerate()
        .find_map(|(at, page)| Some((at, page.iter().find(|b| b.block.id == *id)?)))
}

fn within(store: &[Text], id: &LineId, top: &LineId) -> bool {
    std::iter::successors(Some(id), |id| find(store, id).map(|(_, b)| &b.place.parent))
        .any(|up| up == top)
}

/// Puts `lines`, a line with all that is below it, at a place.
fn insert(store: &mut [Text], mut lines: Text, at: &Place) {
    let (page, _) = find(store, &at.parent).expect("the parent is in the store");
    let blocks = &store[page];
    let index = match &at.after {
        None => blocks.iter().position(|b| b.block.id == at.parent),
        Some(after) => {
            let (_, b) = find(store, after).expect("the line before is in the store");
            assert_eq!(
                b.place.parent, at.parent,
                "{after} stands below another line"
            );
            let section = section(blocks, after);
            let last = &section.last().unwrap().block.id;
            blocks.iter().position(|b| b.block.id == *last)
        }
    };
    let index = index.unwrap() + 1;
    lines[0].place.parent = at.parent.clone();
    store[page].splice(index..index, lines);
    place(&mut store[page]);
}

fn take(store: &mut [Text], id: &LineId) -> Text {
    let (page, _) = find(store, id).unwrap_or_else(|| panic!("{id} is not in the store"));
    let out = section(&store[page], id);
    store[page].retain(|b| !out.contains(b));
    place(&mut store[page]);
    out
}

fn apply(store: &mut [Text], write: &BlockWrite) {
    match write {
        BlockWrite::Create { block, .. } => {
            assert!(find(store, &block.block.id).is_none());
            insert(store, vec![(**block).clone()], &block.place);
        }
        BlockWrite::SetField { block, value, .. } => {
            let (page, _) = find(store, block).expect("the line is in the store");
            let line = store[page].iter_mut().find(|b| b.block.id == *block);
            let Some(Value::String(text)) = value else {
                unreachable!("only texts change here")
            };
            line.unwrap().block.content = text.clone();
        }
        BlockWrite::Move { block, place } => {
            assert!(
                !within(store, &place.parent, block),
                "{block} would stand below itself"
            );
            let lines = take(store, block);
            insert(store, lines, place);
        }
        BlockWrite::Delete(block) => {
            let lines = take(store, block);
            assert!(!lines.iter().any(is_page), "a page goes with {block}");
        }
    }
}

/// The page as the store gives it, and the pages below its lines.
fn split(page: &[StoredBlock]) -> (Text, Vec<PageBelow>) {
    let (below, blocks): (Text, Text) = page.iter().cloned().partition(is_page);
    let below = below.into_iter().map(|b| PageBelow {
        page: b.block.id,
        place: b.place,
    });
    (blocks, below.collect())
}

struct Disk {
    text: Text,
    refused: bool,
    base: Text,
    open: Option<Text>,
    marks: Marks,
    /// The time when the marks were made.
    marked: Duration,
}

struct World {
    keys: [FileKey; 3],
    pages: [PageId; 3],
    disks: [Disk; 3],
    store: Vec<Text>,
    deleted: BTreeSet<LineId>,
    slots: Vec<Text>,
    now: Duration,
    /// Kept copies and notes.
    told: BTreeSet<String>,
}

/// What a take-in decides.
struct Plan {
    change: StoreChange,
    forgotten: Vec<(usize, BTreeSet<LineId>)>,
    told_others: Vec<(usize, Marks)>,
    marks: Marks,
    /// The copies that get an id of their own.
    own: BTreeMap<LineId, LineId>,
    told: Vec<String>,
}

fn told(note: &LineNote) -> String {
    let (what, line) = match note {
        LineNote::PutBack { line, .. } => ("put back", line),
        LineNote::Overruled { line, what } => (
            match what {
                Overruled::Place => "place",
                Overruled::Life => "life",
                Overruled::OldText => "old text",
            },
            line,
        ),
        LineNote::OldTitle { .. } => unreachable!("no file has a new name"),
        LineNote::Lacking { .. } => unreachable!("a move names one line"),
        LineNote::MovedTo { .. } => unreachable!("all pages are in one document"),
    };
    format!("note {what} {}", name(line))
}

fn same(a: &StoredBlock, b: &StoredBlock) -> bool {
    fields(&a.block) == fields(&b.block)
}

fn set_text(line: &StoredBlock) -> BlockWrite {
    BlockWrite::SetField {
        block: line.block.id.clone(),
        field: BlockWriteField::Content,
        value: Some(Value::String(line.block.content.clone())),
    }
}

/// Merges the text of a line of one file: a line without a base is new there.
fn three_way(
    line: &StoredBlock,
    base: Option<&StoredBlock>,
    held: &StoredBlock,
    said: &mut Vec<String>,
    put: &mut impl FnMut(BlockWrite),
) {
    if same(line, held) || base.is_some_and(|base| same(line, base)) {
        return;
    }
    match base {
        Some(base) if same(base, held) => put(set_text(line)),
        Some(_) => said.push(kept(line)),
        None => {
            said.push(kept(held));
            put(set_text(line));
        }
    }
}

fn kept(line: &StoredBlock) -> String {
    format!("kept {}={}", name(&line.block.id), line.block.content)
}

impl World {
    fn new(start: Pages) -> Self {
        let store: Vec<Text> = (0..3).map(|p| parse(p, start[p]).0).collect();
        let disk = |p: usize| {
            let (text, _) = split(&store[p]);
            Disk {
                base: text.clone(),
                text,
                refused: false,
                open: None,
                marks: Marks::new(),
                marked: Duration::ZERO,
            }
        };
        Self {
            keys: NAMES.map(|n| FileKey::parse(&format!("{n}.md")).unwrap()),
            pages: NAMES.map(id),
            disks: [disk(A), disk(B), disk(C)],
            store,
            deleted: BTreeSet::new(),
            slots: Vec::new(),
            now: Duration::ZERO,
            told: BTreeSet::new(),
        }
    }

    fn step(&mut self, step: Step) {
        match step {
            Save(f, text) => self.save(f, text, false),
            Refused(f, text) => self.save(f, text, true),
            Holon(pages) => self.holon(pages),
            Read(f) => self.read(f, None, false),
            ReadStopped(f) => self.read(f, None, true),
            ReadBeside(f, pages) => self.read(f, Some(pages), false),
            Write(f) => self.write(f, false),
            WriteStopped(f) => self.write(f, true),
            FileGone(f) => {
                let page = vec![self.disks[f].base[0].clone()];
                self.slots.push(self.disks[f].base.clone());
                self.disks[f] = Disk {
                    text: page.clone(),
                    refused: false,
                    base: page,
                    open: None,
                    marks: Marks::new(),
                    marked: self.now,
                };
            }
            Seconds(n) => self.now += Duration::from_secs(n),
        }
    }

    fn save(&mut self, f: usize, text: &str, refused: bool) {
        let (blocks, seconds) = parse(f, text);
        let parsed = Parsed {
            page: None,
            blocks,
            without_id: BTreeSet::new(),
            seconds,
        };
        let known = Known {
            text: &self.disks[f].base,
            ..Known::default()
        };
        let text = with_ids(&self.keys[f], &self.pages[f], &parsed, &known, true, None);
        self.disks[f].text = text.blocks;
        self.disks[f].refused = refused;
    }

    fn holon(&mut self, pages: Pages) {
        let ids = |store: &[Text]| -> BTreeSet<LineId> {
            store.iter().flatten().map(|b| b.block.id.clone()).collect()
        };
        let before = ids(&self.store);
        self.store = (0..3).map(|p| parse(p, pages[p]).0).collect();
        let now = ids(&self.store);
        self.deleted.extend(before);
        self.deleted.retain(|id| !now.contains(id));
    }

    fn view(&self, f: usize) -> StoreView {
        let disk = &self.disks[f];
        let named: BTreeSet<&LineId> = (disk.base.iter().chain(disk.open.iter().flatten()))
            .map(|b| &b.block.id)
            .collect();
        let ids: BTreeSet<&LineId> = (named.iter().copied())
            .chain(disk.text.iter().map(|b| &b.block.id))
            .chain(disk.marks.keys())
            .collect();
        let lines: BTreeMap<LineId, LineNow> = ids
            .iter()
            .filter(|id| ***id != self.pages[f])
            .map(|id| {
                let now = match find(&self.store, id) {
                    Some((p, b)) if p == f => LineNow::Here(Box::new(b.clone())),
                    Some((p, b)) => LineNow::Elsewhere {
                        page: self.pages[p].clone(),
                        block: Box::new(b.clone()),
                    },
                    None if named.contains(*id) && self.deleted.contains(*id) => LineNow::Deleted,
                    None => LineNow::NotHeld,
                };
                ((*id).clone(), now)
            })
            .collect();
        let pages = self.store.iter().enumerate();
        let pages = pages
            .filter(|(p, page)| *p == f || page.iter().any(|b| ids.contains(&b.block.id)))
            .map(|(_, page)| {
                let (blocks, below) = split(page);
                PageView::Loaded {
                    doc: StoreDoc::Global,
                    mount: None,
                    above: Vec::new(),
                    blocks,
                    below,
                }
            })
            .collect();
        StoreView {
            pages,
            lines,
            version: StoreVersion(String::new()),
            holds: Vec::new(),
            older_than_known: false,
        }
    }

    /// The rules of one file are the smallest ones that do: a line that both
    /// sides changed keeps the text of the store.
    fn plan(&self, f: usize) -> Plan {
        let view = self.view(f);
        let disk = &self.disks[f];
        let names: Vec<BTreeSet<LineId>> = (self.disks.iter())
            .map(|d| {
                (d.text.iter().chain(&d.base))
                    .map(|b| b.block.id.clone())
                    .collect()
            })
            .collect();
        let bases: Vec<Text> = (self.disks.iter())
            .map(|d| last_sync(&d.base, &d.marks))
            .collect();
        let mut others: Vec<usize> = (0..3).filter(|g| *g != f).collect();
        let text = Side::new(&disk.text);
        others.sort_by_key(|g| {
            self.disks[*g].text[1..]
                .iter()
                .any(|b| text.has(&b.block.id))
        });
        let holders: Vec<Holder<'_>> = others
            .iter()
            .map(|&g| {
                let d = &self.disks[g];
                Holder {
                    file: &self.keys[g],
                    page: &self.pages[g],
                    now: if d.refused {
                        HolderNow::Unread(&names[g])
                    } else {
                        HolderNow::Text(Side::new(&d.text))
                    },
                    base: Side::new(&bases[g]),
                    open: Side::new(d.open.as_deref().unwrap_or_default()),
                    marks: &d.marks,
                }
            })
            .collect();
        let slots: Vec<Side<'_>> = self.slots.iter().map(|s| Side::new(s)).collect();
        let b = Between {
            file: &self.keys[f],
            page: &self.pages[f],
            text,
            base: Side::new(&bases[f]),
            marks: &disk.marks,
            holders: &holders,
            slots: &slots,
            view: &view,
            waited: self.now - disk.marked,
        };
        let fates = fates(&b);
        let copied = copied(&b);
        let around = around_moves(&b, &fates);
        let mut said: Vec<String> = around.notes.iter().map(told).collect();
        let mut after = self.store.clone();
        for write in &around.before {
            apply(&mut after, write);
        }

        let (stored, _) = split(&self.store[f]);
        let stored = Side::new(&stored);
        let marks: Marks = (fates.iter())
            .filter(|(_, fate)| !matches!(fate, Fate::OwnLine { .. }))
            .filter_map(|(id, fate)| Some((id.clone(), fate.mark()?)))
            .collect();
        // A line that waits is on its way out: what counts is where the lines
        // below it stand without it.
        let page = without_waiting(&split(&self.store[f]).0, &b.text, &marks);
        let page = Side::new(&page);
        let out: BTreeSet<&LineId> = (stored.lines().map(|l| &l.block.id))
            .filter(|id| !page.has(id))
            .collect();
        let in_store = in_store(&b.base, b.marks, &fates);
        let in_store = Side::new(&in_store);
        let base = without(&in_store, &out);
        let base = Side::new(&base);
        let moved_in_file = |id: &LineId| {
            let was = if base.has(id) { &base } else { &page };
            changed_places(&b.text, was).contains(id)
        };
        let moved_in_store = |id: &LineId| changed_places(&page, &base).contains(id);

        let mut arrivals = Vec::new();
        let mut expects = Vec::new();
        let mut own = BTreeMap::new();
        let mut last: BTreeMap<LineId, LineId> = BTreeMap::new();
        for line in b.text.lines() {
            let id = &line.block.id;
            let plain = Fate::OwnFile {
                base: synced(&b.base, b.marks, id),
            };
            let fate = fates.get(id).unwrap_or(&plain);
            let held = find(&after, id).map(|(page, b)| (page, b.clone()));
            let mut parent = &line.place.parent;
            loop {
                let here = find(&after, parent).is_some_and(|(p, _)| p == f)
                    || around.along.contains(parent)
                    || own.contains_key(parent);
                if here && !within(&after, parent, id) {
                    break;
                }
                if *fate == Fate::MovedHere && within(&after, parent, id) {
                    said.push(told(&LineNote::Overruled {
                        line: id.clone(),
                        what: Overruled::Place,
                    }));
                }
                parent = &b.text.by_id[parent].place.parent;
            }
            let new_parent = own.get(parent).unwrap_or(parent);
            let place = Place {
                parent: new_parent.clone(),
                after: last.get(new_parent).cloned(),
            };
            let ring = within(&after, &line.place.parent, id);
            let mut put = |write: BlockWrite| {
                apply(&mut after, &write);
                arrivals.push(write);
            };
            let create = |id: &LineId| BlockWrite::Create {
                block: Box::new(StoredBlock {
                    block: Block {
                        id: id.clone(),
                        parent_id: place.parent.clone(),
                        ..line.block.clone()
                    },
                    place: place.clone(),
                }),
                moved_from: None,
            };
            let life = LineNote::Overruled {
                line: id.clone(),
                what: Overruled::Life,
            };
            let old_text = LineNote::Overruled {
                line: id.clone(),
                what: Overruled::OldText,
            };
            match fate {
                Fate::OwnFile { base } => match &held {
                    None => {
                        let open = (disk.open.iter().flatten()).find(|b| b.block.id == *id);
                        let deleted = matches!(view.lines.get(id), Some(LineNow::Deleted));
                        if deleted && [*base, open].into_iter().flatten().any(|b| same(b, line)) {
                            continue;
                        }
                        if deleted {
                            said.push(told(&life));
                        }
                        put(create(id));
                    }
                    Some((_, held)) => {
                        three_way(line, *base, held, &mut said, &mut put);
                        let before = stored.by_id[id];
                        let comes_off = out.contains(&before.place.parent)
                            && taken_off(line, synced(&b.base, b.marks, id), before);
                        let moved =
                            moved_in_file(id) && changed_places(&b.text, &page).contains(id);
                        if moved || comes_off {
                            if !comes_off && moved_in_store(id) || ring {
                                said.push(told(&LineNote::Overruled {
                                    line: id.clone(),
                                    what: Overruled::Place,
                                }));
                            } else {
                                expects.push(Expect::Place {
                                    block: id.clone(),
                                    place: stored.by_id[id].place.clone(),
                                });
                                put(BlockWrite::Move {
                                    block: id.clone(),
                                    place,
                                });
                            }
                        }
                    }
                },
                Fate::HolonMoved => {
                    let (_, held) = held.as_ref().expect("it lives on another page");
                    three_way(
                        line,
                        b.base.by_id.get(id).copied(),
                        held,
                        &mut said,
                        &mut put,
                    );
                }
                Fate::MovedHere | Fate::CopyIsLine => match &held {
                    None => {
                        said.push(told(&life));
                        put(create(id));
                    }
                    Some((_, held)) => {
                        if !same(line, held) {
                            match pasted(line, Some(held), &copied) {
                                Pasted::Same(_) => {}
                                Pasted::Old(_) => said.push(told(&old_text)),
                                Pasted::Edited(_) => put(set_text(line)),
                                Pasted::BothChanged => {
                                    said.push(told(&old_text));
                                    said.push(kept(line));
                                }
                                Pasted::NoBase => {
                                    said.push(kept(held));
                                    put(set_text(line));
                                }
                            }
                        }
                        if *fate == Fate::MovedHere {
                            put(BlockWrite::Move {
                                block: id.clone(),
                                place,
                            });
                        }
                    }
                },
                Fate::OwnLine { id: new } => {
                    put(create(new));
                    own.insert(id.clone(), new.clone());
                }
                Fate::CopyWaits { .. } | Fate::WaitsForUnread { .. } => {}
                Fate::NotDeleted { .. } | Fate::PutBack => {
                    unreachable!("the file shows {id}")
                }
            }
            let now = own.get(id).unwrap_or(id);
            if let Some((page, held)) = find(&after, now)
                && page == f
            {
                // What stands below a line that waits comes up when that one
                // goes.
                let mut at = held;
                while marks.contains_key(&at.place.parent) && !b.text.has(&at.place.parent) {
                    at = find(&after, &at.place.parent).expect("a line above").1;
                }
                last.insert(at.place.parent.clone(), at.block.id.clone());
            }
        }

        let gone: BTreeMap<&LineId, &StoredBlock> = (fates.iter())
            .filter(|(id, _)| !b.text.has(id))
            .filter_map(|(id, fate)| match fate {
                Fate::OwnFile { base } => Some((id, base.expect("the file had it"))),
                _ => None,
            })
            .collect();
        let goes = |id: &LineId| {
            section(&after[f], id).iter().all(|b| {
                gone.get(&b.block.id).is_some_and(|was| {
                    let was = in_store.by_id.get(&b.block.id).unwrap_or(was);
                    was.place.parent == b.place.parent && same(was, b)
                })
            })
        };
        for id in gone.keys() {
            let (_, held) = find(&after, id).expect("it is on the page");
            if !goes(id) {
                said.push(format!("note put back {}", name(id)));
            } else if !goes(&held.place.parent) {
                arrivals.push(BlockWrite::Delete((*id).clone()));
            }
        }
        for id in (fates.iter()).filter_map(|(id, f)| (*f == Fate::PutBack).then_some(id)) {
            said.push(format!("note put back {}", name(id)));
        }

        let file = |key: &FileKey| self.keys.iter().position(|k| k == key).unwrap();
        let told_others = (told_others(&b, &fates, &around.along).into_iter())
            .map(|(key, marks)| (file(key), marks))
            .collect();
        let change = store_change(&view, around, arrivals, expects);
        let mut end = self.store.clone();
        for write in &change.writes {
            apply(&mut end, write);
        }
        let deleted: BTreeSet<LineId> = (self.store.iter().flatten())
            .map(|b| b.block.id.clone())
            .filter(|id| find(&end, id).is_none())
            .collect();
        let forgotten = forgotten(&deleted, &holders)
            .into_iter()
            .map(|(key, ids)| (file(key), ids))
            .collect();
        Plan {
            change,
            forgotten,
            told_others,
            marks,
            own,
            told: said,
        }
    }

    fn holds(&self, expect: &Expect) -> bool {
        match expect {
            Expect::Place { block, place } => {
                find(&self.store, block).is_some_and(|(_, b)| b.place == *place)
            }
            Expect::Subtree { blocks, pages } => {
                let top = &blocks[0].block.id;
                find(&self.store, top).is_some_and(|(page, _)| {
                    let (now, below) = split(&section(&self.store[page], top));
                    now == *blocks && below == *pages
                })
            }
            Expect::Field { .. } | Expect::Absent(_) => unreachable!("no case makes one"),
        }
    }

    fn read(&mut self, f: usize, beside: Option<Pages>, stops: bool) {
        if self.disks[f].refused {
            return;
        }
        let disk = &mut self.disks[f];
        if disk.open.as_ref().is_some_and(|open| *open == disk.text) {
            disk.base = disk.open.take().unwrap();
        }
        let plan = self.plan(f);
        for (g, ids) in plan.forgotten {
            let marks = ids.into_iter().map(|id| (id, LineMark::Copy));
            self.disks[g].marks.extend(marks);
        }
        if let Some(pages) = beside {
            self.holon(pages);
        }
        if !plan.change.expects.iter().all(|(_, e)| self.holds(e)) {
            return;
        }
        let before = self.store.clone();
        for write in &plan.change.writes {
            apply(&mut self.store, write);
        }
        self.deleted
            .extend(before.iter().flatten().map(|b| b.block.id.clone()));
        let store = &self.store;
        self.deleted.retain(|id| find(store, id).is_none());
        self.told.extend(plan.told);
        if stops {
            return;
        }
        for (g, marks) in plan.told_others {
            self.disks[g].marks.extend(marks);
        }
        let disk = &mut self.disks[f];
        for b in &mut disk.text {
            for id in [&mut b.block.id, &mut b.block.parent_id, &mut b.place.parent]
                .into_iter()
                .chain(&mut b.place.after)
            {
                if let Some(own) = plan.own.get(id) {
                    *id = own.clone();
                }
            }
        }
        disk.base = disk.text.clone();
        disk.open = None;
        disk.marks = plan.marks;
        disk.marked = self.now;
    }

    /// Not while a save is unread, or while a pasted line waits.
    fn write(&mut self, f: usize, stops: bool) {
        let disk = &mut self.disks[f];
        let waits = (disk.marks.keys())
            .filter(|id| disk.text.iter().any(|b| b.block.id == **id))
            .any(|id| find(&self.store, id).is_none_or(|(p, _)| p != f));
        if disk.refused || disk.text != disk.base || waits {
            return;
        }
        let (blocks, _) = split(&self.store[f]);
        let new = without_waiting(&blocks, &Side::new(&disk.text), &disk.marks);
        if new == disk.text {
            return;
        }
        self.slots.push(disk.base.clone());
        disk.text = new.clone();
        if stops {
            disk.open = Some(new);
            return;
        }
        disk.marks
            .retain(|id, mark| *mark != LineMark::Copy && !new.iter().any(|b| b.block.id == *id));
        disk.base = new;
    }

    /// Reads all files until nothing changes any more.
    fn rest(&mut self) {
        for _ in 0..6 {
            let before = self.seen();
            (0..3).for_each(|f| self.read(f, None, false));
            if self.seen() == before {
                return;
            }
        }
        panic!("no rest: {:?}", self.seen());
    }

    fn seen(&self) -> ([String; 3], BTreeSet<String>) {
        let mut also = self.told.clone();
        for (f, disk) in self.disks.iter().enumerate() {
            also.extend(
                disk.marks
                    .keys()
                    .map(|id| format!("{} waits {}", NAMES[f], name(id))),
            );
        }
        ([A, B, C].map(|p| show(&self.store[p])), also)
    }
}
