//! Shared enumerated documents for the adapter contract tests: a page header
//! followed by every sequence of up to `max_pieces` pieces. Each header and
//! piece states by hand the blocks its text must become. Exhaustive
//! enumeration stands in for a random generator: the space is small enough to
//! cover in full.

use std::path::Path;

use holon_api::EntityUri;
use holon_api::inline_mark::EntityRef;
use holon_api::inline_mark::InlineMark;
use holon_core::file_format::FileFormatAdapter;
use holon_core::file_format::FileFormatParseResult;
use holon_markdown::LogseqMarkdownAdapter;
use holon_markdown::ObsidianMarkdownAdapter;

pub const ROOT: &str = "/vault";

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Flavor {
    Logseq,
    Obsidian,
}

impl Flavor {
    pub const ALL: [Flavor; 2] = [Flavor::Logseq, Flavor::Obsidian];

    pub fn adapter(self) -> Box<dyn FileFormatAdapter> {
        match self {
            Flavor::Logseq => Box::new(LogseqMarkdownAdapter::new()),
            Flavor::Obsidian => Box::new(ObsidianMarkdownAdapter::new()),
        }
    }

    fn alphabet(self) -> (&'static [Piece], &'static [Header]) {
        match self {
            Flavor::Logseq => (LOGSEQ_PIECES, LOGSEQ_HEADERS),
            Flavor::Obsidian => (OBSIDIAN_PIECES, OBSIDIAN_HEADERS),
        }
    }

    pub fn parse(self, source: &str) -> anyhow::Result<FileFormatParseResult> {
        let root = Path::new(ROOT);
        self.adapter()
            .parse(&root.join("P.md"), source, &EntityUri::no_parent(), root)
    }
}

/// One block a piece of text must become, in full.
#[derive(Clone, Copy, Debug)]
pub struct Want {
    /// The declared id.
    pub id: Option<&'static str>,
    /// Where the block starts; it closes every open block that `holds` only
    /// what starts further right.
    pub at: usize,
    /// Where a child of this block starts at the earliest; `None` for a leaf.
    pub holds: Option<usize>,
    pub content: &'static str,
    pub opaque: Option<&'static str>,
    pub props: &'static [(&'static str, &'static str)],
    pub tags: &'static [&'static str],
    /// Char range and [`mark_name`] of each mark.
    pub marks: &'static [(usize, usize, &'static str)],
    pub task: Option<&'static str>,
    pub scheduled: Option<&'static str>,
    pub deadline: Option<&'static str>,
}

const LEAF: Want = Want {
    id: None,
    at: 0,
    holds: None,
    content: "",
    opaque: None,
    props: &[],
    tags: &[],
    marks: &[],
    task: None,
    scheduled: None,
    deadline: None,
};

/// A LogSeq bullet in column 0.
const BULLET: Want = Want {
    holds: Some(1),
    ..LEAF
};

/// A LogSeq bullet in column 2.
const NESTED: Want = Want {
    at: 2,
    holds: Some(3),
    ..LEAF
};

/// `H1`, then the column of the text: an Obsidian heading holds everything
/// that is no heading of its own level or above.
const H1: Want = Want {
    at: 1,
    holds: Some(2),
    ..LEAF
};
const COLUMN_0: usize = 10;
const TEXT: Want = Want {
    at: COLUMN_0,
    ..LEAF
};
const ITEM: Want = Want {
    at: COLUMN_0,
    holds: Some(COLUMN_0 + 2),
    ..LEAF
};

/// What stands in the text column of an [`ITEM`].
const IN_ITEM: Want = Want {
    at: COLUMN_0 + 2,
    ..LEAF
};
const NESTED_ITEM: Want = Want {
    holds: Some(COLUMN_0 + 4),
    ..IN_ITEM
};

/// A mark as the pieces spell it: its kind, or `link:` and the link target.
pub fn mark_name(mark: &InlineMark) -> String {
    match mark {
        InlineMark::Link { target, .. } => match target {
            EntityRef::Name { name } => format!("link:{name}"),
            EntityRef::Scheme { raw } => format!("link:{raw}"),
            EntityRef::External { url } => format!("link:{url}"),
        },
        other => other.loro_key().to_string(),
    }
}

/// Text that starts a block of its own, with the blocks it becomes. Only the
/// first line may declare an id.
pub struct Piece {
    pub text: &'static str,
    pub wants: &'static [Want],
}

const fn piece(text: &'static str, wants: &'static [Want]) -> Piece {
    Piece { text, wants }
}

/// The text of a page above its first bullet or paragraph.
pub struct Header {
    pub text: &'static str,
    pub id: Option<&'static str>,
    pub title: &'static str,
    pub props: &'static [(&'static str, &'static str)],
    pub tags: &'static [&'static str],
    pub wants: &'static [Want],
}

const NO_HEADER: Header = Header {
    text: "",
    id: None,
    title: "P",
    props: &[],
    tags: &[],
    wants: &[],
};

const DATE: &str = "<2026-07-15 Wed>";

const LOGSEQ_PIECES: &[Piece] = &[
    piece(
        "- a",
        &[Want {
            content: "a",
            ..BULLET
        }],
    ),
    piece(
        "- a\n  id:: x",
        &[Want {
            id: Some("x"),
            content: "a",
            ..BULLET
        }],
    ),
    piece(
        "- b\n  id:: y",
        &[Want {
            id: Some("y"),
            content: "b",
            ..BULLET
        }],
    ),
    piece(
        "  - c",
        &[Want {
            content: "c",
            ..NESTED
        }],
    ),
    piece(
        "  - c\n    id:: x",
        &[Want {
            id: Some("x"),
            content: "c",
            ..NESTED
        }],
    ),
    piece(
        "- {{query (todo TODO)}}",
        &[Want {
            content: "{{query (todo TODO)}}",
            opaque: Some("query"),
            ..BULLET
        }],
    ),
    piece(
        "- see ((a b))",
        &[Want {
            content: "see ((a b))",
            ..BULLET
        }],
    ),
    piece(
        "- see ((é)) and ((a|b))",
        &[Want {
            content: "see ((é)) and ((a|b))",
            ..BULLET
        }],
    ),
    piece(
        "- s\n  std::cout << x;\n  http://a::b\n  a/b:: c",
        &[Want {
            content: "s\nstd::cout << x;\nhttp://a::b\na/b:: c",
            ..BULLET
        }],
    ),
    piece(
        "- m\n  mood:: high\n  empty::\n  logseq.order-list-type:: number\n  größe:: 3",
        &[Want {
            content: "m",
            props: &[
                ("mood", "high"),
                ("empty", ""),
                ("logseq.order-list-type", "number"),
                ("größe", "3"),
            ],
            ..BULLET
        }],
    ),
    piece(
        "- r\n  mood:: a\n  mood:: b",
        &[Want {
            content: "r\nmood:: b",
            props: &[("mood", "a")],
            ..BULLET
        }],
    ),
    piece(
        "- f\n  ```rust\n  a:: b\n  - x\n\n    SCHEDULED: <2026-07-15 Wed>\n  **b** #t\n  ```\n  mood:: high",
        &[Want {
            content: "f\n```rust\na:: b\n- x\n\n  SCHEDULED: <2026-07-15 Wed>\n**b** #t\n```",
            props: &[("mood", "high")],
            ..BULLET
        }],
    ),
    piece(
        "- ```\n  c:: d\n  ```",
        &[Want {
            content: "```\nc:: d\n```",
            ..BULLET
        }],
    ),
    piece(
        "- u\n  ```\n  k:: v",
        &[Want {
            content: "u\n```",
            props: &[("k", "v")],
            ..BULLET
        }],
    ),
    piece(
        "- d\n  :LOGBOOK:\n  CLOCK: [x]\n  :END:\n  more",
        &[
            Want {
                content: "d\nmore",
                ..BULLET
            },
            Want {
                at: 1,
                content: "  :LOGBOOK:\n  CLOCK: [x]\n  :END:",
                opaque: Some("logbook"),
                ..LEAF
            },
        ],
    ),
    piece(
        "- e\n  :LOGBOOK:\n  CLOCK: [x]",
        &[Want {
            content: "e\n:LOGBOOK:\nCLOCK: [x]",
            ..BULLET
        }],
    ),
    piece(
        "- p\n  SCHEDULED: <tomorrow>\n  DEADLINE: call Bob\n  z",
        &[Want {
            content: "p\nSCHEDULED: <tomorrow>\nDEADLINE: call Bob\nz",
            ..BULLET
        }],
    ),
    piece(
        "- TODO q\n  SCHEDULED: <2026-07-15 Wed>\n  DEADLINE: 2026-07-16",
        &[Want {
            content: "q",
            task: Some("TODO"),
            scheduled: Some(DATE),
            deadline: Some("2026-07-16"),
            ..BULLET
        }],
    ),
    piece(
        "- w\n  SCHEDULED: <2026-07-15 Wed>\n  SCHEDULED: <2026-07-16 Thu>\n  DEADLINE: <2026-07-17 Fri> call Bob",
        &[Want {
            content: "w\nSCHEDULED: <2026-07-16 Thu>\nDEADLINE: <2026-07-17 Fri> call Bob",
            scheduled: Some(DATE),
            ..BULLET
        }],
    ),
    piece(
        "- i\n    deep\nlazy",
        &[Want {
            content: "i\n  deep\nlazy",
            ..BULLET
        }],
    ),
    piece(
        "- t\n  tags:: [[a b]], c, [[d, e]]",
        &[Want {
            content: "t",
            tags: &["a b", "c", "d, e"],
            ..BULLET
        }],
    ),
    piece(
        "- k\n  blocked-by:: a\n  REQUIRES:: b\n  blocked-by:: c\n  tags:: d\n  tags:: e",
        &[Want {
            content: "k",
            props: &[("REQUIRES", "a b c")],
            tags: &["d", "e"],
            ..BULLET
        }],
    ),
    piece(
        "\t- g\n\t  more",
        &[Want {
            content: "g\nmore",
            ..NESTED
        }],
    ),
    piece(
        "- **[[L]]** [[Page#Heading]]",
        &[Want {
            content: "L Page#Heading",
            marks: &[(0, 1, "bold"), (0, 1, "link:L"), (2, 14, "link:Page")],
            ..BULLET
        }],
    ),
];

const OBSIDIAN_PIECES: &[Piece] = &[
    piece(
        "a",
        &[Want {
            content: "a",
            ..TEXT
        }],
    ),
    piece(
        "a ^x",
        &[Want {
            id: Some("x"),
            content: "a",
            ..TEXT
        }],
    ),
    piece(
        "b ^y",
        &[Want {
            id: Some("y"),
            content: "b",
            ..TEXT
        }],
    ),
    piece(
        "# H ^x",
        &[Want {
            id: Some("x"),
            content: "H",
            ..H1
        }],
    ),
    piece(
        "- item ^y",
        &[Want {
            id: Some("y"),
            content: "item",
            ..ITEM
        }],
    ),
    piece(
        "> [!note] n",
        &[Want {
            content: "> [!note] n",
            opaque: Some("callout"),
            ..TEXT
        }],
    ),
    piece(
        "see ((a b)) and ((x\"y))",
        &[Want {
            content: "see ((a b)) and ((x\"y))",
            ..TEXT
        }],
    ),
    piece(
        "NOW is the time.",
        &[Want {
            content: "NOW is the time.",
            ..TEXT
        }],
    ),
    piece(
        "# TODO list",
        &[Want {
            content: "TODO list",
            ..H1
        }],
    ),
    piece(
        "- DONE x\n- [ ] NOW y\n- [x] z",
        &[
            Want {
                content: "DONE x",
                ..ITEM
            },
            Want {
                content: "NOW y",
                task: Some("TODO"),
                ..ITEM
            },
            Want {
                content: "z",
                task: Some("DONE"),
                ..ITEM
            },
        ],
    ),
    piece(
        "~~~\n# x\n\n~~~",
        &[Want {
            content: "~~~\n# x\n\n~~~",
            opaque: Some("code"),
            ..TEXT
        }],
    ),
    piece(
        "````\n```\n- a\n```\n````",
        &[Want {
            content: "````\n```\n- a\n```\n````",
            opaque: Some("code"),
            ..TEXT
        }],
    ),
    piece(
        "``` a ``` b",
        &[Want {
            content: " a  b",
            marks: &[(0, 3, "code")],
            ..TEXT
        }],
    ),
    piece(
        "- a\n  more\n  - b\n- c",
        &[
            Want {
                content: "a\nmore",
                ..ITEM
            },
            Want {
                content: "b",
                ..NESTED_ITEM
            },
            Want {
                content: "c",
                ..ITEM
            },
        ],
    ),
    piece(
        "- a\n\n  p1\n  p2\n  ![i](i.png)\n  ```\n  # c\n  ```",
        &[
            Want {
                content: "a",
                ..ITEM
            },
            Want {
                content: "p1\np2",
                ..IN_ITEM
            },
            Want {
                content: "![i](i.png)",
                opaque: Some("embed"),
                ..IN_ITEM
            },
            Want {
                content: "  ```\n  # c\n  ```",
                opaque: Some("code"),
                ..IN_ITEM
            },
        ],
    ),
    piece(
        "- one\n    two ^z",
        &[Want {
            id: Some("z"),
            content: "one\n  two",
            ..ITEM
        }],
    ),
    piece(
        "- ```\n  - q\n\n  ```\n  r",
        &[Want {
            content: "```\n- q\n\n```\nr",
            ..ITEM
        }],
    ),
    piece(
        "\t- g",
        &[Want {
            at: COLUMN_0 + 4,
            holds: Some(COLUMN_0 + 6),
            content: "g",
            ..LEAF
        }],
    ),
    piece(
        "![alt](i.png)",
        &[Want {
            content: "![alt](i.png)",
            opaque: Some("embed"),
            ..TEXT
        }],
    ),
    piece(
        "**[[L]]** [[Page#Heading]]",
        &[Want {
            content: "L Page#Heading",
            marks: &[(0, 1, "bold"), (0, 1, "link:L"), (2, 14, "link:Page")],
            ..TEXT
        }],
    ),
];

const LOGSEQ_HEADERS: &[Header] = &[
    NO_HEADER,
    Header {
        text: "id:: x\n\n",
        id: Some("x"),
        ..NO_HEADER
    },
    Header {
        text: "title:: T\n\n",
        title: "T",
        props: &[("title", "T")],
        ..NO_HEADER
    },
    Header {
        text: "\n\n",
        ..NO_HEADER
    },
    Header {
        text: "Intro\n",
        wants: &[Want {
            content: "Intro",
            ..LEAF
        }],
        ..NO_HEADER
    },
    Header {
        text: "p1\np2\n\n  p3\n",
        wants: &[
            Want {
                content: "p1\np2",
                ..LEAF
            },
            Want {
                content: "  p3",
                ..LEAF
            },
        ],
        ..NO_HEADER
    },
    Header {
        text: "NOW is the time.\n",
        wants: &[Want {
            content: "NOW is the time.",
            ..LEAF
        }],
        ..NO_HEADER
    },
    Header {
        text: "prose\nid:: abc\n",
        wants: &[Want {
            content: "prose\nid:: abc",
            ..LEAF
        }],
        ..NO_HEADER
    },
    Header {
        text: "std::cout << x;\nid:: abc\n",
        wants: &[Want {
            content: "std::cout << x;\nid:: abc",
            ..LEAF
        }],
        ..NO_HEADER
    },
    Header {
        text: "~~~\n- q\n\nr:: s\n~~~\n",
        wants: &[Want {
            content: "~~~\n- q\n\nr:: s\n~~~",
            ..LEAF
        }],
        ..NO_HEADER
    },
    Header {
        text: "mood:: high\n\nempty::\nIntro\n",
        props: &[("mood", "high"), ("empty", "")],
        wants: &[Want {
            content: "Intro",
            ..LEAF
        }],
        ..NO_HEADER
    },
    Header {
        text: "mood:: a\nmood:: b\n",
        props: &[("mood", "a")],
        wants: &[Want {
            content: "mood:: b",
            ..LEAF
        }],
        ..NO_HEADER
    },
    Header {
        text: "tags:: [[a]], b, [[c, d]], [[e f]]\n",
        tags: &["a", "b", "c, d", "e f"],
        ..NO_HEADER
    },
    Header {
        text: "blocked-by:: a\nREQUIRES:: b\nblocked-by:: c d\n",
        props: &[("blocked-by", "a c d"), ("REQUIRES", "b")],
        ..NO_HEADER
    },
    Header {
        text: "REQUIRES::\n\nREQUIRES:: a\nREQUIRES:: b\ntags:: t\ntags:: u\n",
        props: &[("REQUIRES", "a b")],
        tags: &["t", "u"],
        ..NO_HEADER
    },
    Header {
        text: "blocked-by:: [[Page X]]\n",
        props: &[("blocked-by", "[[Page X]]")],
        ..NO_HEADER
    },
];

const OBSIDIAN_HEADERS: &[Header] = &[
    NO_HEADER,
    Header {
        text: "\n\n",
        ..NO_HEADER
    },
    Header {
        text: "---\n---\n",
        ..NO_HEADER
    },
    Header {
        text: "---\nA paragraph\n---\n\n",
        wants: &[Want {
            content: "---\nA paragraph\n---",
            ..TEXT
        }],
        ..NO_HEADER
    },
    Header {
        text: "---\na: 1\n\n",
        wants: &[Want {
            content: "---\na: 1",
            ..TEXT
        }],
        ..NO_HEADER
    },
    Header {
        text: "---\na: 1\nA: 2\n---\n\n",
        wants: &[Want {
            content: "---\na: 1\nA: 2\n---",
            ..TEXT
        }],
        ..NO_HEADER
    },
    Header {
        text: "---\nblocked-by: a\nBLOCKED-BY: b\n---\n\n",
        wants: &[Want {
            content: "---\nblocked-by: a\nBLOCKED-BY: b\n---",
            ..TEXT
        }],
        ..NO_HEADER
    },
    Header {
        text: "---\n  a: 1\n---\n\n",
        wants: &[Want {
            content: "---\n  a: 1\n---",
            ..TEXT
        }],
        ..NO_HEADER
    },
    Header {
        text: "---\na: 1\nhttp://x\n---\n\n",
        wants: &[Want {
            content: "---\na: 1\nhttp://x\n---",
            ..TEXT
        }],
        ..NO_HEADER
    },
    Header {
        text: "---\na: 1\n- x\n---\n\n",
        wants: &[
            Want {
                content: "---\na: 1",
                ..TEXT
            },
            Want {
                content: "x",
                ..ITEM
            },
            Want {
                content: "---",
                ..TEXT
            },
        ],
        ..NO_HEADER
    },
    Header {
        text: "---\ntitle: T\n\n# comment\ntime: 10:30\nempty:\nquoted: \"it's\"\nhalf: \"a\" and \"b\"\ntags: [\"a, b\", c]\naliases:\n  - \"My Note\"\n---\n",
        title: "T",
        props: &[
            ("time", "10:30"),
            ("empty", ""),
            ("quoted", "it's"),
            ("half", "\"a\" and \"b\""),
        ],
        tags: &["a, b", "c", "My Note"],
        ..NO_HEADER
    },
    Header {
        text: "---\nmap:\n  a: 1\n  b:\n    c: 2\npoem: |\n  one\n\n  two\nlink: [[Page]]\nflow: [x, 'y, z']\nlist:\n- x\n- y\nmixed:\n  - m: 1\n    n: 2\n---\n",
        props: &[
            ("map", "a: 1\nb:\n  c: 2"),
            ("poem", "|\none\n\ntwo"),
            ("link", "[[Page]]"),
            ("flow", "x, y, z"),
            ("list", "x, y"),
            ("mixed", "- m: 1\n  n: 2"),
        ],
        ..NO_HEADER
    },
];

/// A generated document with everything its header and pieces demand.
pub struct Doc {
    pub source: String,
    pub header: &'static Header,
    /// The blocks in source order.
    pub wants: Vec<Want>,
    /// The declared ids in source order, each with its 1-based line.
    pub declared: Vec<(&'static str, usize)>,
    /// The index of each piece, in order.
    pub pieces: Vec<usize>,
}

impl Doc {
    /// The first id declared twice, with both lines.
    pub fn first_duplicate(&self) -> Option<(&'static str, usize, usize)> {
        self.declared
            .iter()
            .enumerate()
            .find_map(|(n, (id, line))| {
                self.declared[..n]
                    .iter()
                    .find(|(first, _)| first == id)
                    .map(|(_, first_line)| (*id, *first_line, *line))
            })
    }
}

pub fn every_doc(flavor: Flavor, max_pieces: usize) -> impl Iterator<Item = Doc> {
    let (pieces, _) = flavor.alphabet();
    (0..=max_pieces).flat_map(move |len| docs_of(flavor, len, 0..pieces.len().pow(len as u32)))
}

/// The documents of [`every_doc`] that start with the piece of index `first`,
/// or those without a piece, shortest first.
pub fn docs_starting_with(
    flavor: Flavor,
    first: Option<usize>,
    max_pieces: usize,
) -> impl Iterator<Item = Doc> {
    let (pieces, _) = flavor.alphabet();
    let lengths = match first {
        None => 0..=0,
        Some(first) => {
            assert!(first < pieces.len(), "{flavor:?} has no piece {first}");
            1..=max_pieces
        }
    };
    lengths.flat_map(move |len| {
        let numbers = first.unwrap_or(0)..pieces.len().pow(len as u32);
        docs_of(flavor, len, numbers.step_by(pieces.len()))
    })
}

/// The documents of `len` pieces that `numbers` spell, with every header. The
/// lowest digit of a number, to the base of the piece count, is the first
/// piece.
fn docs_of(
    flavor: Flavor,
    len: usize,
    numbers: impl Iterator<Item = usize>,
) -> impl Iterator<Item = Doc> {
    let (pieces, headers) = flavor.alphabet();
    numbers.flat_map(move |n| {
        headers.iter().map(move |header| {
            let mut n = n;
            let chosen = (0..len).map(|_| {
                let index = n % pieces.len();
                n /= pieces.len();
                (index, &pieces[index])
            });
            build(flavor, header, chosen)
        })
    })
}

fn build(
    flavor: Flavor,
    header: &'static Header,
    pieces: impl Iterator<Item = (usize, &'static Piece)>,
) -> Doc {
    let mut doc = Doc {
        source: header.text.to_string(),
        header,
        wants: header.wants.to_vec(),
        declared: header.id.map(|id| (id, 1)).into_iter().collect(),
        pieces: Vec::new(),
    };
    for (index, p) in pieces {
        let line = doc.source.lines().count() + 1;
        doc.declared
            .extend(p.wants.iter().filter_map(|w| w.id).map(|id| (id, line)));
        doc.wants.extend(p.wants);
        doc.source.push_str(p.text);
        doc.source.push_str(match flavor {
            Flavor::Logseq => "\n",
            Flavor::Obsidian => "\n\n",
        });
        doc.pieces.push(index);
    }
    doc
}
