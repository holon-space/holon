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
use crate::record::NewId;
use crate::record::Refusal;
use crate::record::TakenText;
use crate::record::Wait;
use crate::store_port::StoreVersion;
use crate::types::WallTime;

const A: usize = 0;
const B: usize = 1;
const C: usize = 2;
const NAMES: [&str; 3] = ["A", "B", "C"];

pub(crate) type Pages = [&'static str; 3];
pub(crate) type Text = Vec<StoredBlock>;
/// Takes in one file: the table runs with the decisions alone and with jobs.
pub(crate) type Reader = fn(&mut World, usize, Option<Pages>, bool);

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
    /// Holon stops after the marks of the other files are saved, before the
    /// store change. The marks stay: a line that the person cut can come back
    /// without a notice, and nothing is lost.
    ReadMarked(usize),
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
/// A paste that waits is no move any more.
const LATER: &[&[Step]] = &[
    &[Seconds(30), Read(C), Read(A), Read(B)],
    &[Read(C), Seconds(30), Read(A), Read(C)],
    &[Read(A), Read(B), Seconds(30), Read(C)],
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
        name: "a paste is read, Holon moves its line, and the cut is read after that",
        start: ["x=one", "z", "w"],
        steps: &[
            Save(C, "w x=one"),
            Read(C),
            Save(A, ""),
            Holon(["", "z x=one", "w"]),
            Read(A),
            Write(B),
        ],
        orders: LATER,
        pages: ["", "z x=one", "w"],
        also: &[],
    },
    Case {
        name: "an edited paste is read, Holon moves its line, and the cut is read after that",
        start: ["x=one", "z", "w"],
        steps: &[
            Save(C, "w x=two"),
            Read(C),
            Save(A, ""),
            Holon(["", "z x=one", "w"]),
            Read(A),
            Write(B),
        ],
        orders: LATER,
        pages: ["", "z x=two", "w"],
        also: &[],
    },
    Case {
        name: "a paste goes again after Holon moved its line and the cut was read",
        start: ["x", "z", "w"],
        steps: &[
            Save(C, "w x"),
            Read(C),
            Save(A, ""),
            Holon(["", "z x", "w"]),
            Read(A),
            Write(B),
            Save(C, "w"),
        ],
        orders: LATER,
        pages: ["", "z x", "w"],
        also: &["note put back x"],
    },
    Case {
        name: "a copy is read, and Holon moves its line and writes the old file",
        start: ["x", "z", "w"],
        steps: &[
            Save(C, "w x"),
            Read(C),
            Holon(["", "z x", "w"]),
            Write(A),
            Write(B),
        ],
        orders: LATER,
        pages: ["", "z x", "w copy=x"],
        also: &[],
    },
    Case {
        name: "a cut line that Holon edited too",
        start: ["x=one", "z", ""],
        steps: &[Holon(["x=new", "z", ""]), Save(A, ""), Save(B, "z x=two")],
        orders: TWO,
        pages: ["", "z x=new", ""],
        also: &["kept x=two"],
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
        also: &["note old text x", "kept x=old"],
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
        also: &["kept x=two"],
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
    Case {
        name: "Holon moves the line above a deleted one before the deletion lands",
        start: ["x=one .c", "z", ""],
        steps: &[Save(A, "x=one"), ReadBeside(A, ["", "z x=one .c", ""])],
        orders: TWO,
        pages: ["", "z x=one .c", ""],
        also: &["note put back c"],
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
        name: "a pasted line with a new text becomes a copy beside its original",
        start: ["x=one", "z", ""],
        steps: &[Save(B, "z x=two"), Read(B), Seconds(30)],
        orders: TWO,
        pages: ["x=one", "z copy=two", ""],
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
        name: "Holon moves an original with an edit in its file to an untouched paste",
        start: ["x=one .c", "z", ""],
        steps: &[
            Save(B, "z x=one .c"),
            Save(A, "x=two .c"),
            Holon(["", "z x=one .c", ""]),
        ],
        orders: &[&[Read(B), Read(A)], &[Read(B), Write(B), Read(A)]],
        pages: ["", "z copy=one x=two .c", ""],
        also: &[],
    },
    Case {
        name: "Holon moves the original to an edited copy",
        start: ["x=one .c", "z", ""],
        steps: &[
            Save(B, "z x=one .c"),
            Read(B),
            Save(B, "z x=two .c"),
            Holon(["", "z x=one .c", ""]),
        ],
        orders: TWO,
        pages: ["", "z copy=two x=one .c", ""],
        also: &[],
    },
    Case {
        name: "Holon moves a cut line to its edited copy, and the user moves the new text back to the old file, the cut is read first",
        start: ["", "z y=one", ""],
        steps: &[
            Save(A, "y=two"),
            Read(A),
            Save(B, "z"),
            Read(B),
            Holon(["y=one", "z", ""]),
            Save(B, "z y=two"),
            Read(B),
            Save(A, ""),
        ],
        orders: &[&[Read(A), Read(B)]],
        pages: ["", "z y=one", ""],
        also: &["kept y=two"],
    },
    Case {
        name: "Holon moves a cut line to its edited copy, and the user moves the new text back to the old file, the paste is read first",
        start: ["", "z y=one", ""],
        steps: &[
            Save(A, "y=two"),
            Read(A),
            Save(B, "z"),
            Read(B),
            Holon(["y=one", "z", ""]),
            Save(B, "z y=two"),
            Read(B),
            Save(A, ""),
        ],
        orders: &[&[Read(B), Read(A)]],
        pages: ["", "z y=two", ""],
        also: &["kept y=one"],
    },
    Case {
        name: "Holon moves the original to a copy with an edited child",
        start: ["x=one .c", "z", ""],
        steps: &[
            Save(B, "z x=one .c"),
            Read(B),
            Save(B, "z x=one .c=two"),
            Holon(["", "z x=one .c", ""]),
        ],
        orders: TWO,
        pages: ["", "z x=one .copy=two .c", ""],
        also: &[],
    },
    Case {
        name: "Holon moves a line that the user cut to its edited copy",
        start: ["x=one .c", "z", ""],
        steps: &[
            Save(B, "z x=one .c"),
            Read(B),
            Save(B, "z x=two .c"),
            Save(A, ""),
            Holon(["", "z x=one .c", ""]),
        ],
        orders: TWO,
        pages: ["", "z x=two .c", ""],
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
        also: &["note put back x"],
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
        name: "a line goes, the line below it stays, and one below that is cut",
        start: ["x .c ..d", "z", ""],
        steps: &[Save(A, "c"), Save(B, "z d")],
        orders: TWO,
        pages: ["c", "z d", ""],
        also: &[],
    },
    Case {
        name: "Holon deletes the line above one that waits for its paste",
        start: ["x .c ..d", "z", ""],
        steps: &[
            Save(A, "x .c"),
            Save(B, "z d"),
            Read(A),
            Holon(["x", "z", ""]),
        ],
        orders: TWO,
        pages: ["x", "z d", ""],
        also: &[],
    },
    Case {
        name: "Holon deletes the line above one that is cut",
        start: ["x .c ..d", "z", ""],
        steps: &[Save(A, "x .c"), Save(B, "z d"), Holon(["x", "z", ""])],
        orders: TWO,
        pages: ["x", "z d", ""],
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
    // A line below a copy that waits stands in the store below the line above.
    Case {
        name: "a line below a waiting copy is cut with it",
        start: ["y c", "x", ""],
        steps: &[Save(A, "y .x ..c"), Read(A), Save(A, "y")],
        orders: TWO,
        pages: ["y", "x", ""],
        also: &[],
    },
    Case {
        name: "a line below a waiting copy is cut with it, into the other file",
        start: ["y c", "x", ""],
        steps: &[Save(A, "y .x ..c"), Read(A), Save(A, "y"), Save(B, "x c")],
        orders: TWO,
        pages: ["y", "x c", ""],
        also: &[],
    },
    Case {
        name: "a line below a waiting copy is cut with it, and Holon moved it",
        start: ["y c", "x", ""],
        steps: &[
            Save(A, "y .x ..c"),
            Read(A),
            Holon(["y c", "x", ""]),
            Save(A, "y"),
        ],
        orders: TWO,
        pages: ["y c", "x", ""],
        also: &["note put back c"],
    },
    // Holon moves the line back while the write that brought it is open.
    Case {
        name: "a line that Holon moved back, after a stop in the write of its new file",
        start: ["x y", "z", ""],
        steps: &[
            Holon(["y", "z x", ""]),
            WriteStopped(B),
            Holon(["x y", "z", ""]),
        ],
        orders: TWO,
        pages: ["x y", "z", ""],
        also: &[],
    },
    Case {
        name: "a line that Holon moved back, after a stop in the write of its old file",
        start: ["x y", "z", ""],
        steps: &[
            Holon(["y", "z x", ""]),
            Write(B),
            WriteStopped(A),
            Holon(["x y", "z", ""]),
        ],
        orders: TWO,
        pages: ["x y", "z", ""],
        also: &[],
    },
    Case {
        name: "a line that Holon moved back, after a stop and an edit beside it",
        start: ["x y", "z", ""],
        steps: &[
            Holon(["y", "z x", ""]),
            WriteStopped(B),
            Holon(["x y", "z", ""]),
            Save(B, "z=new x"),
        ],
        orders: TWO,
        pages: ["x y", "z=new", ""],
        also: &[],
    },
    Case {
        name: "a line that Holon moved back, after a stop and an edit in it",
        start: ["x y", "z", ""],
        steps: &[
            Holon(["y", "z x", ""]),
            WriteStopped(B),
            Holon(["x y", "z", ""]),
            Save(B, "z x=new"),
        ],
        orders: TWO,
        pages: ["x=new y", "z", ""],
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
        also: &[],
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
        also: &[],
    },
    Case {
        name: "a last sync that names a line deleted since",
        start: ["x", "y", ""],
        steps: &[
            Holon(["x .y", "", ""]),
            Write(A),
            Holon(["x", "y", ""]),
            Save(B, ""),
            Save(A, ""),
            Read(B),
            Save(A, "x .y"),
        ],
        orders: TWO,
        pages: ["x .y", "", ""],
        also: &[],
    },
    Case {
        name: "two open writes that name a line deleted since, pasted into the first",
        start: ["x", "y", "w"],
        steps: &[
            Holon(["x .y", "", "w"]),
            WriteStopped(A),
            Holon(["x", "", "w .y"]),
            WriteStopped(C),
            Holon(["x", "y", "w"]),
            Save(B, ""),
            Save(A, ""),
            Save(C, ""),
            Read(B),
            Save(A, "x .y"),
            Save(C, "w"),
        ],
        orders: THREE,
        pages: ["x .y", "", "w"],
        also: &[],
    },
    Case {
        name: "two open writes that name a line deleted since, pasted into the second",
        start: ["x", "y", "w"],
        steps: &[
            Holon(["x .y", "", "w"]),
            WriteStopped(A),
            Holon(["x", "", "w .y"]),
            WriteStopped(C),
            Holon(["x", "y", "w"]),
            Save(B, ""),
            Save(A, ""),
            Save(C, ""),
            Read(B),
            Save(A, "x"),
            Save(C, "w .y"),
        ],
        orders: THREE,
        pages: ["x", "", "w .y"],
        also: &[],
    },
    Case {
        name: "a last sync that names a line deleted since, after a stop",
        start: ["x", "y", ""],
        steps: &[
            Holon(["x .y", "", ""]),
            Write(A),
            Holon(["x", "y", ""]),
            Save(B, ""),
            Save(A, ""),
            ReadStopped(B),
            Save(A, "x .y"),
        ],
        orders: TWO,
        pages: ["x .y", "", ""],
        also: &[],
    },
    Case {
        name: "two open writes that name a line deleted since, after a stop, pasted into the first",
        start: ["x", "y", "w"],
        steps: &[
            Holon(["x .y", "", "w"]),
            WriteStopped(A),
            Holon(["x", "", "w .y"]),
            WriteStopped(C),
            Holon(["x", "y", "w"]),
            Save(B, ""),
            Save(A, ""),
            Save(C, ""),
            ReadStopped(B),
            Save(A, "x .y"),
            Save(C, "w"),
        ],
        orders: THREE,
        pages: ["x .y", "", "w"],
        also: &[],
    },
    Case {
        name: "two open writes that name a line deleted since, after a stop, pasted into the second",
        start: ["x", "y", "w"],
        steps: &[
            Holon(["x .y", "", "w"]),
            WriteStopped(A),
            Holon(["x", "", "w .y"]),
            WriteStopped(C),
            Holon(["x", "y", "w"]),
            Save(B, ""),
            Save(A, ""),
            Save(C, ""),
            ReadStopped(B),
            Save(A, "x"),
            Save(C, "w .y"),
        ],
        orders: THREE,
        pages: ["x", "", "w .y"],
        also: &[],
    },
    Case {
        name: "a last sync that names a line deleted since, after a stop before the store change",
        start: ["x", "y", ""],
        steps: &[
            Holon(["x .y", "", ""]),
            Write(A),
            Holon(["x", "y", ""]),
            Save(B, ""),
            Save(A, ""),
            ReadMarked(B),
            Save(A, "x .y"),
        ],
        orders: TWO,
        pages: ["x .y", "", ""],
        also: &[],
    },
    Case {
        name: "an open write that names a line deleted since, after a stop before the store change",
        start: ["x", "y", ""],
        steps: &[
            Holon(["x .y", "", ""]),
            WriteStopped(A),
            Holon(["x", "y", ""]),
            Save(B, ""),
            Save(A, ""),
            ReadMarked(B),
            Save(A, "x .y"),
        ],
        orders: TWO,
        pages: ["x .y", "", ""],
        also: &[],
    },
    Case {
        name: "two open writes that name a line deleted since, after a stop before the store change, pasted into the first",
        start: ["x", "y", "w"],
        steps: &[
            Holon(["x .y", "", "w"]),
            WriteStopped(A),
            Holon(["x", "", "w .y"]),
            WriteStopped(C),
            Holon(["x", "y", "w"]),
            Save(B, ""),
            Save(A, ""),
            Save(C, ""),
            ReadMarked(B),
            Save(A, "x .y"),
            Save(C, "w"),
        ],
        orders: THREE,
        pages: ["x .y", "", "w"],
        also: &[],
    },
    Case {
        name: "two open writes that name a line deleted since, after a stop before the store change, pasted into the second",
        start: ["x", "y", "w"],
        steps: &[
            Holon(["x .y", "", "w"]),
            WriteStopped(A),
            Holon(["x", "", "w .y"]),
            WriteStopped(C),
            Holon(["x", "y", "w"]),
            Save(B, ""),
            Save(A, ""),
            Save(C, ""),
            ReadMarked(B),
            Save(A, "x"),
            Save(C, "w .y"),
        ],
        orders: THREE,
        pages: ["x", "", "w .y"],
        also: &[],
    },
    Case {
        name: "a cut line that waited and that Holon moved out of the line above it, and that one goes to another file",
        start: ["p .x q", "z", ""],
        steps: &[
            Save(A, "p q"),
            Save(C, "x"),
            Read(A),
            Save(C, ""),
            Holon(["x p q", "z", ""]),
            Save(A, "q"),
            Save(B, "z p"),
        ],
        orders: TWO,
        pages: ["x q", "z p", ""],
        also: &["note put back x"],
    },
    // The marks of a take-in whose store change never began. Named limit, class
    // `CUT_AFTER_STOP` of `property.rs`: a line that the user deleted comes
    // back.
    Case {
        name: "after a stop: a cut line comes back, a child",
        start: ["x .c", "z", ""],
        steps: &[Save(A, ""), Save(B, "z x"), ReadMarked(B)],
        orders: TWO,
        pages: ["", "z x .c", ""],
        also: &[],
    },
    Case {
        name: "a line that Holon moved out of the line above it, and the user cuts both and pastes only that one into another file",
        start: ["p .x q", "z", ""],
        steps: &[Holon(["x p q", "z", ""]), Save(A, "q"), Save(B, "z p")],
        orders: TWO,
        pages: ["x q", "z p", ""],
        also: &["note put back x"],
    },
    Case {
        name: "a line and the one above it are cut, and only that one is pasted into another file",
        start: ["p .x q", "z", ""],
        steps: &[Save(A, "q"), Save(B, "z p")],
        orders: TWO,
        pages: ["q", "z p", ""],
        also: &[],
    },
    Case {
        name: "a cut line that waited, the line above it is deleted, and then its paste goes",
        start: ["p .x q", "", "z"],
        steps: &[
            Save(A, "p q"),
            Save(C, "z x"),
            Read(A),
            Save(A, "q"),
            Read(A),
            Save(C, "z"),
        ],
        orders: THREE,
        pages: ["q", "", "z"],
        also: &[],
    },
    Case {
        name: "after a stop: a cut line comes back, with a child of Holon that was pasted",
        start: ["x", "z", ""],
        steps: &[
            Holon(["x .c", "z", ""]),
            WriteStopped(A),
            Save(A, ""),
            Save(B, "z x .c"),
            ReadMarked(B),
            Save(B, "z"),
        ],
        orders: TWO,
        pages: ["x .c", "z", ""],
        also: &["note put back x"],
    },
    Case {
        name: "a line cut from two files in turn, and pasted into a third one",
        start: ["x", "z", ""],
        steps: &[
            Save(A, ""),
            Save(B, "z x"),
            Read(B),
            Save(B, "z"),
            Read(B),
            Seconds(30),
            Read(B),
            Read(A),
            Save(C, "x"),
        ],
        orders: &[&[Read(C)]],
        pages: ["", "z", "x"],
        also: &[],
    },
];

#[test]
fn a_line_in_two_files_ends_as_the_user_expects() {
    let wrong = wrong_ends(World::read_with_plan, &[], &[]);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    let limit = |case: &&Case| {
        let marked = case.steps.iter().any(|step| matches!(step, ReadMarked(_)));
        marked && case.name.starts_with("after a stop: a cut line comes back")
    };
    let n = CASES.iter().filter(limit).count();
    println!("SHOWN by {n} fixed cases: a stop after the marks, and a cut line comes back");
    assert_ne!(n, 0);
}

/// `more`: a case, and a note that only this reader can give, in each order.
/// `ends`: a case, and the pages to which this reader brings it.
pub(crate) fn wrong_ends(
    reader: Reader,
    more: &[(&str, &str)],
    ends: &[(&str, [&str; 3])],
) -> Vec<String> {
    let mut wrong = Vec::new();
    for name in more
        .iter()
        .map(|(name, _)| name)
        .chain(ends.iter().map(|(name, _)| name))
    {
        assert!(CASES.iter().any(|case| case.name == *name), "{name}");
    }
    for case in CASES {
        let more = more.iter().filter(|(name, _)| *name == case.name);
        let also: BTreeSet<String> = (case.also.iter())
            .chain(more.map(|(_, note)| note))
            .map(|s| s.to_string())
            .collect();
        for order in case.orders {
            let end = catch_unwind(AssertUnwindSafe(|| {
                let mut world = World::new(case.start);
                world.reader = reader;
                world.wished = also.clone();
                for step in case.steps.iter().chain(*order) {
                    world.step(*step);
                }
                world.rest();
                let end = world.seen();
                (0..3).for_each(|f| world.step(Write(f)));
                world.rest();
                (end, world.seen())
            }));
            let own = ends.iter().find(|(name, _)| *name == case.name);
            let pages = own.map_or(case.pages, |(_, pages)| *pages);
            let wanted = (pages.map(str::to_string), also.clone());
            match end {
                Err(why) => {
                    let text = why.downcast_ref::<String>().map(String::as_str);
                    let why = text.or(why.downcast_ref::<&str>().copied());
                    let why = why.expect("a panic has a text");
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
    wrong
}

pub(crate) fn id(name: &str) -> LineId {
    EntityUri::block(name)
}

pub(crate) fn name(id: &LineId) -> &str {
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
pub(crate) fn parse(page: usize, text: &str) -> (Text, BTreeMap<LineId, LineId>) {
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
pub(crate) fn place(page: &mut Text) {
    let mut last: BTreeMap<LineId, LineId> = BTreeMap::new();
    for b in &mut page[1..] {
        b.place.after = last.insert(b.place.parent.clone(), b.block.id.clone());
        b.block.parent_id = b.place.parent.clone();
    }
}

pub(crate) fn show(page: &[StoredBlock]) -> String {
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

pub(crate) fn find<'s>(store: &'s [Text], id: &LineId) -> Option<(usize, &'s StoredBlock)> {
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

pub(crate) fn apply(store: &mut [Text], write: &BlockWrite) {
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
pub(crate) fn split(page: &[StoredBlock]) -> (Text, Vec<PageBelow>) {
    let (below, blocks): (Text, Text) = page.iter().cloned().partition(is_page);
    let below = below.into_iter().map(|b| PageBelow {
        page: b.block.id,
        place: b.place,
    });
    (blocks, below.collect())
}

pub(crate) struct Disk {
    pub text: Text,
    pub refused: bool,
    pub base: Text,
    pub open: Option<Text>,
    pub marks: Marks,
    /// The time when the marks were made.
    pub marked: Duration,
    pub rest: RestOfRecord,
}

/// What only a job reads and writes.
#[derive(Default)]
pub(crate) struct RestOfRecord {
    pub new_ids: Vec<NewId>,
    pub taken: Option<TakenText>,
    pub refusal: Option<Refusal>,
    pub waits: Vec<Wait>,
    /// The number of the store change that the record knows.
    pub version: u64,
}

pub(crate) struct World {
    pub keys: [FileKey; 3],
    pub pages: [PageId; 3],
    pub disks: [Disk; 3],
    pub store: Vec<Text>,
    pub deleted: BTreeSet<LineId>,
    /// Those of `deleted` that no file took away.
    pub deleted_by_holon: BTreeSet<LineId>,
    /// What the jobs saved about deleted lines; the plan alone saves nothing.
    pub hidden: BTreeMap<LineId, Hidden>,
    pub slots: Vec<(Text, BTreeSet<LineId>)>,
    pub now: Duration,
    /// Kept copies and notes.
    pub told: BTreeSet<String>,
    pub reader: Reader,
    /// What the case wishes beside the pages.
    pub wished: BTreeSet<String>,
    /// The changes of the store so far.
    pub changes: u64,
    /// Holon stops before the next store change.
    pub stops_before_change: bool,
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

pub(crate) fn told(note: &LineNote) -> String {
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
        LineNote::Lacking { lines, .. } => {
            let names: Vec<_> = lines.iter().map(name).collect();
            return format!("note lacking {}", names.join(" "));
        }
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

pub(crate) fn kept(line: &StoredBlock) -> String {
    format!("kept {}={}", name(&line.block.id), line.block.content)
}

impl World {
    pub(crate) fn new(start: Pages) -> Self {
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
                rest: RestOfRecord::default(),
            }
        };
        Self {
            keys: NAMES.map(|n| FileKey::parse(&format!("{n}.md")).unwrap()),
            pages: NAMES.map(id),
            disks: [disk(A), disk(B), disk(C)],
            store,
            deleted: BTreeSet::new(),
            deleted_by_holon: BTreeSet::new(),
            hidden: BTreeMap::new(),
            slots: Vec::new(),
            now: Duration::ZERO,
            told: BTreeSet::new(),
            reader: Self::read_with_plan,
            wished: BTreeSet::new(),
            changes: 0,
            stops_before_change: false,
        }
    }

    fn step(&mut self, step: Step) {
        match step {
            Save(f, text) => self.save(f, text, false),
            Refused(f, text) => self.save(f, text, true),
            Holon(pages) => self.holon(pages),
            Read(f) => self.read(f, None, false),
            ReadStopped(f) => self.read(f, None, true),
            ReadMarked(f) => {
                self.stops_before_change = true;
                self.read(f, None, true);
                self.stops_before_change = false;
            }
            ReadBeside(f, pages) => self.read(f, Some(pages), false),
            Write(f) => self.write(f, false),
            WriteStopped(f) => self.write(f, true),
            FileGone(f) => {
                let page = vec![self.disks[f].base[0].clone()];
                let copies = waiting_copies(&self.disks[f].marks);
                self.slots.push((self.disks[f].base.clone(), copies));
                self.disks[f] = Disk {
                    text: page.clone(),
                    refused: false,
                    base: page,
                    open: None,
                    marks: Marks::new(),
                    marked: self.now,
                    rest: RestOfRecord::default(),
                };
            }
            Seconds(n) => self.now += Duration::from_secs(n),
        }
    }

    pub(crate) fn save(&mut self, f: usize, text: &str, refused: bool) {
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

    pub(crate) fn holon(&mut self, pages: Pages) {
        self.changes += 1;
        let ids = |store: &[Text]| -> BTreeSet<LineId> {
            store.iter().flatten().map(|b| b.block.id.clone()).collect()
        };
        let before = ids(&self.store);
        self.deleted_by_holon.extend(before.clone());
        self.store = (0..3).map(|p| parse(p, pages[p]).0).collect();
        let now = ids(&self.store);
        self.deleted.extend(before);
        self.deleted.retain(|id| !now.contains(id));
        self.deleted_by_holon.retain(|id| !now.contains(id));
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
        let text = Side::new(&disk.text);
        let mut copies = Vec::new();
        for line in text.lines() {
            for own in own_ids(&self.keys[f], &text, line) {
                let free = find(&self.store, &own).is_none();
                copies.push(own);
                if free {
                    break;
                }
            }
        }
        let ids: BTreeSet<&LineId> = ids.into_iter().chain(&copies).collect();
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
            has_shares: false,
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
            .map(|d| {
                // A file that shows its open write lacks nothing by the user.
                let done = d.open.as_ref() == Some(&d.text);
                last_sync(if done { &d.text } else { &d.base }, &d.marks)
            })
            .collect();
        let mut others: Vec<usize> = (0..3).filter(|g| *g != f).collect();
        let text = Side::new(&disk.text);
        others.sort_by_key(|g| {
            self.disks[*g].text[1..]
                .iter()
                .any(|b| text.has(&b.block.id))
        });
        let nothing = BTreeSet::new();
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
                    whole_base: &self.disks[g].base,
                    open: Side::new(d.open.as_deref().unwrap_or_default()),
                    taken_out: &nothing,
                    silent: false,
                    marks: &d.marks,
                    in_doubt: false,
                    by_user: false,
                    sync: SyncNow::InStore,
                }
            })
            .collect();
        let slots: Vec<SlotText<'_>> = (self.slots.iter())
            .map(|(text, copies)| SlotText {
                text: Side::new(text),
                copies,
                cut: const { &BTreeSet::new() },
            })
            .collect();
        let b = Between {
            moved_off: &[],
            whole_base: &[],
            shown_store: &|_| None,
            is_layout: &|_| false,
            stays: &|_| false,
            cut_under_write: &|_, _| false,
            file: &self.keys[f],
            page: &self.pages[f],
            text,
            base: Side::new(&bases[f]),
            open: Side::new(disk.open.as_deref().unwrap_or_default()),
            marks: &disk.marks,
            in_doubt: false,
            stopped: false,
            by_user: false,
            holders: &holders,
            rows: &[],
            slots: &slots,
            view: &view,
            hidden: &BTreeMap::new(),
            written: &[],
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
            .filter_map(|(id, fate)| Some((id.clone(), fate.mark(b.marks.get(id))?)))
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
                        synced(&b.base, b.marks, id).or(b.open.by_id.get(id).copied()),
                        held,
                        &mut said,
                        &mut put,
                    );
                }
                Fate::MovedHere | Fate::CopyIsLine => match &held {
                    None => {
                        if self.deleted_by_holon.contains(id) {
                            said.push(told(&life));
                        }
                        put(create(id));
                    }
                    Some((_, held)) => {
                        if !same(line, held) {
                            match pasted(line, Some(held), &copied) {
                                Pasted::Same(_) => {}
                                Pasted::Old(_) => match super::old_text(&b, &fates, line, held) {
                                    OldText::ToldAsPutBack | OldText::Joined => {}
                                    OldText::Noted => said.push(told(&old_text)),
                                    OldText::Kept => {
                                        said.push(told(&old_text));
                                        said.push(kept(line));
                                    }
                                },
                                Pasted::Edited(_) => put(set_text(line)),
                                Pasted::BothChanged => said.push(kept(line)),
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
                Fate::PageBelowIt => unreachable!("no page of a case stands below a line"),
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
        let raw = Side::new(&disk.base);
        let held = split(&self.store[f]).0;
        let held = Side::new(&held);
        let goes = |id: &LineId| {
            section(&after[f], id).iter().all(|b| {
                let off = holon_moved_it_off(&b.block.id, &raw, &in_store, &disk.marks, &held);
                !off && gone.get(&b.block.id).is_some_and(|was| {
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
        for (id, fate) in &fates {
            if matches!(fate, Fate::NotDeleted { in_doubt: true, .. }) {
                said.push(kept(b.base.by_id[id]));
            }
        }

        let file = |key: &FileKey| self.keys.iter().position(|k| k == key).unwrap();
        let told_others = (told_others(&b, b.holders, &fates, &around.along).into_iter())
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
        let forgotten = forgotten(&view, &deleted, &holders)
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

    pub(crate) fn holds(&self, expect: &Expect) -> bool {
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
            Expect::Field {
                block,
                field,
                value,
            } => find(&self.store, block)
                .is_some_and(|(_, b)| fields(&b.block).get(field.as_str()) == value.as_ref()),
            Expect::Absent(block) => find(&self.store, block).is_none(),
        }
    }

    fn read(&mut self, f: usize, beside: Option<Pages>, stops: bool) {
        (self.reader)(self, f, beside, stops);
    }

    fn read_with_plan(&mut self, f: usize, beside: Option<Pages>, stops: bool) {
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
        if self.stops_before_change {
            return;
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
        self.deleted_by_holon.retain(|id| find(store, id).is_none());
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

    /// Not while a save is unread, or while a marked line that the file shows
    /// is on the page or in no store: a take-in decides about it first.
    fn write(&mut self, f: usize, stops: bool) {
        let disk = &self.disks[f];
        let text = Side::new(&disk.text);
        let undecided = (disk.marks.keys())
            .filter(|id| text.has(id))
            .any(|id| find(&self.store, id).is_none_or(|(p, _)| p == f));
        if disk.refused || disk.text != disk.base || undecided {
            return;
        }
        let (blocks, _) = split(&self.store[f]);
        let mut new = without_waiting(&blocks, &text, &disk.marks);
        for line in &disk.text[1..] {
            let id = &line.block.id;
            let Some((on, _)) = find(&self.store, id).filter(|(p, _)| *p != f) else {
                continue;
            };
            let other = &self.disks[on];
            let arrived = Side::new(&other.text).has(id)
                && Side::new(&other.base).has(id)
                && !other.marks.contains_key(id);
            if arrived && !disk.marks.contains_key(id) {
                continue;
            }
            let mut parent = &line.place.parent;
            while !new.iter().any(|b| b.block.id == *parent) {
                parent = &text.by_id[parent].place.parent;
            }
            let beside = |id: &LineId| {
                new.iter()
                    .any(|n| n.block.id == *id && n.place.parent == *parent)
            };
            let at = Place {
                parent: parent.clone(),
                after: (disk.text[1..].iter().map(|o| &o.block.id))
                    .take_while(|o| *o != id)
                    .filter(|o| beside(o))
                    .last()
                    .cloned(),
            };
            insert(std::slice::from_mut(&mut new), vec![line.clone()], &at);
        }
        let marks: Marks = (disk.marks.iter())
            .filter(|(id, mark)| {
                **mark != LineMark::Copy && new.iter().chain(&blocks).any(|b| b.block.id == **id)
            })
            .map(|(id, mark)| (id.clone(), mark.clone()))
            .collect();
        let disk = &mut self.disks[f];
        if new != disk.text {
            let copies = waiting_copies(&disk.marks);
            self.slots.push((disk.base.clone(), copies));
            disk.text = new.clone();
            if stops {
                disk.open = Some(new);
                return;
            }
        }
        // As the job of a write saves it, from its last sync.
        for b in &disk.base[1..] {
            let line = &b.block.id;
            if self.deleted_by_holon.contains(line) {
                let row = Hidden {
                    moved_off: Vec::new(),
                    back: false,
                    line: line.clone(),
                    fields: Vec::new(),
                    at: WallTime(0),
                };
                self.hidden.insert(line.clone(), row);
            }
        }
        disk.marks = marks;
        disk.base = new;
        disk.rest = RestOfRecord {
            version: self.changes,
            ..RestOfRecord::default()
        };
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

    pub(crate) fn seen(&self) -> ([String; 3], BTreeSet<String>) {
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

/// A git switch there and back, in the job that gives the line back to its
/// file: the store has it on page A with the text of the other branch. All
/// states that the record of A can have, not drawn ones.
#[test]
fn a_line_that_comes_back_with_a_git_switch_keeps_each_word() {
    /// The record of A, when its take-in wrote "w2".
    enum Record {
        Saved,
        /// Its save waits. `told`: with [`Between::written`].
        Waits {
            told: bool,
        },
        /// The take-in was stopped before its save.
        Stopped,
        /// A later take-in read A without the line, so only the slot has its
        /// text. `waits`: the line waits for its new file.
        Cut {
            waits: bool,
        },
    }
    let with = |mut blocks: Text, words: &str| {
        blocks[1].block.content = words.to_string();
        blocks
    };
    let pages = [parse(A, "x").0, parse(B, "x").0];
    let (page_a, page_b) = (pages[A][0].block.id.clone(), pages[B][0].block.id.clone());
    let x = pages[A][1].block.id.clone();
    let keys = ["a.org", "b.org"].map(|key| FileKey::parse(key).unwrap());
    let end = |held: &str, words: &str, copy: bool, by_user: bool, record: Record| {
        let (stored, file) = (with(pages[A].clone(), held), with(pages[B].clone(), words));
        let marks: Marks = copy
            .then(|| (x.clone(), LineMark::Copy))
            .into_iter()
            .collect();
        let cut = vec![pages[A][0].clone()];
        let saved = with(pages[A].clone(), "w2");
        let old = with(pages[A].clone(), words);
        let written = match record {
            Record::Waits { told: true } => vec![saved[1].clone()],
            _ => Vec::new(),
        };
        let base = match record {
            Record::Cut { .. } => vec![file[0].clone()],
            _ => last_sync(&file, &marks),
        };
        let waiting = match record {
            Record::Cut { waits: true } => {
                let mark = LineMark::Waits {
                    was: Some(Box::new(old[1].clone())),
                    left: None,
                    with_file: false,
                    original: None,
                };
                Marks::from([(x.clone(), mark)])
            }
            _ => Marks::new(),
        };
        let holders = [Holder {
            file: &keys[A],
            page: &page_a,
            now: HolderNow::Text(Side::new(&cut)),
            base: Side::new(match record {
                Record::Saved => &saved,
                Record::Waits { .. } | Record::Stopped => &old,
                Record::Cut { .. } => &cut,
            }),
            whole_base: &[],
            open: Side::new(&[]),
            marks: &waiting,
            in_doubt: matches!(record, Record::Stopped),
            by_user,
            taken_out: const { &BTreeSet::new() },
            silent: false,
            sync: SyncNow::InStore,
        }];
        let copies = BTreeSet::new();
        let slots = [SlotText {
            text: Side::new(&old),
            copies: &copies,
            cut: const { &BTreeSet::new() },
        }];
        let loaded = |blocks: &Text| PageView::Loaded {
            doc: StoreDoc::Global,
            mount: None,
            above: Vec::new(),
            blocks: blocks.clone(),
            below: Vec::new(),
        };
        let elsewhere = LineNow::Elsewhere {
            page: page_a.clone(),
            block: Box::new(stored[1].clone()),
        };
        let text = Side::new(&file);
        let own = own_ids(&keys[B], &text, &file[1]).next();
        let own = own.expect("it has no end");
        let view = StoreView {
            pages: vec![loaded(&vec![pages[B][0].clone()]), loaded(&stored)],
            lines: BTreeMap::from([(x.clone(), elsewhere), (own, LineNow::NotHeld)]),
            version: StoreVersion(String::new()),
            holds: Vec::new(),
            has_shares: false,
            older_than_known: false,
        };
        let b = Between {
            file: &keys[B],
            page: &page_b,
            text: Side::new(&file),
            base: Side::new(&base),
            moved_off: &[],
            whole_base: &[],
            open: Side::new(&[]),
            marks: &marks,
            in_doubt: false,
            stopped: false,
            by_user: false,
            holders: &holders,
            rows: &[],
            slots: &slots,
            view: &view,
            hidden: &BTreeMap::new(),
            written: &written,
            waited: Duration::ZERO,
            stays: &|_| false,
            cut_under_write: &|_, _| false,
            shown_store: &|_| None,
            is_layout: &|_| false,
        };
        let fates = fates(&b);
        assert_eq!(fates[&x], Fate::MovedHere);
        match pasted(&file[1], Some(&stored[1]), &copied(&b)) {
            Pasted::Edited(_) => "the file".to_string(),
            Pasted::BothChanged => "both".to_string(),
            Pasted::Old(_) => format!("{:?}", old_text(&b, &fates, &file[1], &stored[1])),
            Pasted::Same(_) => "the store".to_string(),
            other => format!("{other:?}"),
        }
    };
    for copy in [false, true] {
        assert_eq!(
            end("w2", "w2 w7", copy, true, Record::Saved),
            "the file",
            "{copy}"
        );
        // Holon wrote the text of A.
        let old = if copy { "Kept" } else { "ToldAsPutBack" };
        assert_eq!(
            end("w2", "w2 w7", copy, false, Record::Saved),
            old,
            "{copy}"
        );
        // A word was typed in Holon since, or the file lacks a saved word.
        assert_eq!(
            end("w2 w9", "w2 w7", copy, true, Record::Saved),
            "both",
            "{copy}"
        );
        assert_eq!(end("w2", "w7", copy, true, Record::Saved), "both", "{copy}");
    }
    // Each word of the file is in the store.
    assert_eq!(end("w2 w9", "w9", true, true, Record::Saved), "Noted");
    assert_eq!(end("w2 w9", "w9", true, false, Record::Saved), "Noted");
    // The text of A before its take-in, while the save of that take-in waits.
    let waits = |held: &str, told| end(held, "w2 w7", true, true, Record::Waits { told });
    assert_eq!(waits("w2", true), "the file");
    assert_eq!(waits("w2 w9", true), "both");
    // The store change did not land yet.
    assert_eq!(waits("w2 w7 w9", true), "the store");
    // Holon typed, and no take-in ran.
    assert_eq!(waits("w2 w9", false), "the store");
    for copy in [false, true] {
        let stopped = |held: &str| end(held, "w2 w7", copy, false, Record::Stopped);
        assert_eq!(stopped("w2"), "the file", "{copy}");
        assert_eq!(stopped("w2 w9"), "both", "{copy}");
        assert_eq!(stopped("w2 w7 w9"), "the store", "{copy}");
    }
    let cut = |held: &str, waits| end(held, "w2 w7", false, true, Record::Cut { waits });
    assert_eq!(cut("w2 w8", false), "Kept");
    assert_eq!(cut("w2", false), "Kept");
    // The store has each word of the slot.
    assert_eq!(cut("w2 w7", false), "the store");
    assert_eq!(cut("w8 w2 w7", false), "the store");
    // The text is the last sync of A until the cut: Holon typed over it.
    assert_eq!(cut("w2 w8", true), "the store");
}

/// A fixed table: each row is one ruling, and the drawn cases of
/// `property.rs` and of the test world reach the same rule.
#[test]
fn the_newest_known_text_stands_only_when_no_other_save_has_the_line() {
    let x = id("x");
    let with = |words: &str| {
        let mut line = parse(A, "x").0.remove(1);
        line.block.content = words.to_string();
        line
    };
    // The line of the file is "w1 w2", as in the last sync of another file.
    let end = |held: &str, own: Option<(&str, bool)>, saved: Option<&str>| {
        let (line, held) = (with("w1 w2"), with(held));
        let own_text = own.map(|(words, _)| with(words));
        let saved = saved.map(with);
        let copied = Copied {
            sync_in_doubt: false,
            syncs: BTreeMap::new(),
            left: BTreeSet::from([&x]),
            own: own_text.iter().map(|text| (&x, text)).collect(),
            others: vec![BTreeMap::from([(&x, &line)])],
            waited: BTreeMap::new(),
            still_shown: BTreeSet::new(),
            with_file: BTreeSet::new(),
            in_doubt: Vec::new(),
            by_user: saved.iter().map(|text| (&x, text)).collect(),
            own_by_user: own.is_some_and(|(_, by_user)| by_user),
            synced: BTreeSet::from([&x]),
            back_from_slot: BTreeSet::new(),
            went_from_here: BTreeMap::new(),
            is_layout: &|_| false,
        };
        match pasted(&line, Some(&held), &copied) {
            Pasted::Same(_) => "same",
            Pasted::Old(_) => "old",
            Pasted::Edited(_) => "the file",
            Pasted::BothChanged => "both",
            Pasted::NoBase => "no base",
        }
    };
    let (user, holon) = (true, false);
    // A git switch there and back, and nobody typed: the file stands.
    assert_eq!(end("w1", Some(("w1", user)), None), "the file");
    assert_eq!(end("w1", None, Some("w1")), "the file");
    assert_eq!(end("w1", Some(("w1 w2", user)), Some("w1")), "the file");
    // Holon got a word between.
    assert_eq!(end("w1 w3", Some(("w1", user)), None), "both");
    assert_eq!(end("w1 w3", None, Some("w1")), "both");
    assert_eq!(end("w1 w3", Some(("w1 w2", user)), Some("w1")), "both");
    // Holon wrote the other text: nobody knows who took the word off.
    assert_eq!(end("w1", Some(("w1", holon)), None), "old");
    // Nobody saved another text, so the user of Holon took the word off.
    assert_eq!(end("w1", None, None), "same");
    assert_eq!(end("w1", Some(("w1 w2", user)), None), "same");
    assert_eq!(end("w1", Some(("w1", user)), Some("w1 w2")), "same");
    // The store has each word.
    assert_eq!(end("w3 w1 w2", Some(("w1", user)), Some("w1")), "same");
}

/// A fixed table: each row is one ruling, and the drawn cases of the test world
/// reach the same rule.
#[test]
fn words_that_the_user_took_out_of_a_carried_line_go_when_a_file_showed_them() {
    let x = id("x");
    let with = |words: &str| {
        let mut line = parse(A, "x").0.remove(1);
        line.block.content = words.to_string();
        line
    };
    // The last sync of the old file is "w1 w2 w3", and an older text "w1 w2".
    let end = |line: &str, held: &str, own: bool, synced: bool| {
        let [line, held, older, newest] = [line, held, "w1 w2", "w1 w2 w3"].map(with);
        let copied = Copied {
            sync_in_doubt: false,
            syncs: BTreeMap::new(),
            left: BTreeSet::from([&x]),
            own: (own.then_some((&x, &older))).into_iter().collect(),
            others: vec![
                BTreeMap::from([(&x, &older)]),
                BTreeMap::from([(&x, &newest)]),
            ],
            waited: BTreeMap::new(),
            still_shown: BTreeSet::new(),
            with_file: BTreeSet::new(),
            in_doubt: Vec::new(),
            by_user: BTreeMap::new(),
            own_by_user: false,
            synced: synced.then_some(&x).into_iter().collect(),
            back_from_slot: BTreeSet::new(),
            went_from_here: BTreeMap::new(),
            is_layout: &|_| false,
        };
        match pasted(&line, Some(&held), &copied) {
            Pasted::Same(_) => "same",
            Pasted::Old(_) => "old",
            Pasted::Edited(_) => "the file",
            Pasted::BothChanged => "both",
            Pasted::NoBase => "no base",
        }
    };
    for line in ["", "w3", "w2 w3"] {
        assert_eq!(end(line, "w1 w2 w3", false, true), "the file", "{line}");
        // An older store.
        assert_eq!(end(line, "w1 w2", false, true), "the file", "{line}");
        // No file showed the word of Holon.
        assert_eq!(end(line, "w1 w2 w3 w4", false, true), "no base", "{line}");
        // The file of the paste showed the line before, without a word.
        assert_eq!(end(line, "w1 w2 w3", true, true), "both", "{line}");
        // Only a slot has the newest text.
        assert_eq!(end(line, "w1 w2 w3", false, false), "both", "{line}");
    }
    // The user can have taken the word out of the older text.
    assert_eq!(end("w2", "w1 w2 w3", false, true), "both");
    // The user typed a word too.
    assert_eq!(end("w3 w5", "w1 w2 w3", false, true), "both");
}
