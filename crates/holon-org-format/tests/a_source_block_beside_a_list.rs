//! A page with source blocks and lists, as the user wrote it or with a list
//! item that Holon added, is written so that it reads back as the same blocks
//! below the same parents. It is also written that way when one of the source
//! blocks is a copy that Holon keeps in the file.
//!
//! @pbt kind property

use std::path::Path;

use holon_api::EntityUri;
use holon_api::block::Block;
use holon_api::types::ContentType;
use holon_org_format::OrgRenderer;
use holon_org_format::parse_org_file;
use holon_org_format::subtree::keep_subtrees;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

const FILE: &str = "/vault/p.org";

/// What stands beside each other in a section; `@` is the number of the piece.
const SOURCE: &str = "#+BEGIN_SRC sh :id s@\n  echo @\n\nend @\n#+END_SRC\n";
const NAMED: &str = "#+NAME: n@\n#+BEGIN_SRC sh :id s@\necho @\n#+END_SRC\n";
const LOWER: &str = "#+name: n@\n#+begin_src sh :id s@\necho @\n#+end_src\n";
const TEXTS: [&str; 10] = [
    "para @\n",
    "- item @\n",
    "1. num @\n",
    "- item @\n  - nested @\n",
    "- item @\n  second line @\n",
    "- item @\n  - nested @\n    second line @\n",
    "#+BEGIN_QUOTE\nquote @\n#+END_QUOTE\n",
    "#+BEGIN_EXAMPLE\nexample @\n#+END_EXAMPLE\n",
    "| cell @ |\n",
    ":LOGBOOK:\nlog @\n:END:\n",
];

#[derive(Debug, Clone, Copy)]
struct Piece {
    text: &'static str,
    indent: usize,
    empty_lines_after: usize,
}

fn piece(text: &'static str, indent: usize, empty_lines_after: usize) -> Piece {
    Piece {
        text,
        indent,
        empty_lines_after,
    }
}

impl Piece {
    fn is_source(&self) -> bool {
        self.text.to_ascii_lowercase().contains("#+begin_src")
    }

    fn written(&self, number: usize) -> String {
        let text = self.text.replace('@', &number.to_string());
        let lines = text.lines().map(|line| match line {
            "" => "\n".to_string(),
            line => format!("{}{line}\n", " ".repeat(self.indent)),
        });
        let empty = std::iter::repeat_n("\n".to_string(), self.empty_lines_after);
        lines.chain(empty).collect()
    }
}

/// The text before the first heading, then that of the headings `h1`, `h2`...
#[derive(Debug, Clone)]
struct Page {
    sections: Vec<Vec<Piece>>,
    /// Holon adds a list item to the text of each heading.
    item_added: bool,
}

impl Page {
    fn text(&self) -> String {
        let mut text = "#+ID: p\n".to_string();
        let mut number = 0;
        for (at, section) in self.sections.iter().enumerate() {
            if at > 0 {
                let stars = "*".repeat(at);
                text += &format!("{stars} h{at}\n:PROPERTIES:\n:ID: h{at}\n:END:\n");
            }
            for piece in section {
                number += 1;
                text += &piece.written(number);
            }
        }
        text
    }

    /// A section holds two named source blocks that are text of a list item.
    /// After a change of that text the second name line is text too.
    fn has_two_names_in_a_list(&self, blocks: &[Block]) -> bool {
        let mut number = 0;
        self.sections.iter().any(|section| {
            let names = section.iter().filter(|piece| {
                number += 1;
                let id = format!("s{number}");
                [NAMED, LOWER].contains(&piece.text) && blocks.iter().all(|b| b.id.id() != id)
            });
            names.count() > 1
        })
    }

    /// Every text stands before the source blocks, where Holon writes it.
    fn is_in_holons_order(&self) -> bool {
        self.sections
            .iter()
            .all(|section| section.is_sorted_by_key(Piece::is_source))
    }
}

fn parse(text: &str) -> Result<(Block, Vec<Block>), String> {
    let root = Path::new("/vault");
    parse_org_file(Path::new(FILE), text, &EntityUri::no_parent(), root)
        .map(|parsed| (parsed.document, parsed.blocks))
        .map_err(|e| format!("not readable: {e:#}\n{text}"))
}

fn render(document: &Block, blocks: &[Block]) -> Result<String, String> {
    OrgRenderer::render_document(document, blocks, Path::new(FILE), &document.id)
        .map(|rendered| rendered.text)
        .map_err(|e| format!("not written: {e:#}"))
}

fn seen(document: &Block, blocks: &[Block]) -> Vec<String> {
    [document]
        .into_iter()
        .chain(blocks)
        .map(|b| {
            let name = b.source_name.as_deref();
            format!("{} below {}, {name:?}: {:?}", b.id, b.parent_id, b.content)
        })
        .collect()
}

fn reads_as(text: &str, wanted: &[String], what: &str) -> Result<(), String> {
    let (document, blocks) = parse(text)?;
    let now = seen(&document, &blocks);
    if now == wanted {
        return Ok(());
    }
    Err(format!(
        "{what}\n{text}\nreads as\n{}\nnot as\n{}",
        now.join("\n"),
        wanted.join("\n")
    ))
}

fn lines(text: &str) -> Vec<&str> {
    text.lines().filter(|line| !line.is_empty()).collect()
}

/// A render without the copy no longer has the empty lines before it, which
/// decide whether it keeps its indent.
fn without_indents(text: &str) -> Vec<&str> {
    lines(text).into_iter().map(str::trim_start).collect()
}

fn page_reads_back(page: &Page) -> Result<(), String> {
    let file = page.text();
    let (document, mut blocks) = parse(&file)?;
    if page.has_two_names_in_a_list(&blocks) {
        return Ok(());
    }
    if page.item_added {
        for block in &mut blocks {
            if block.content_type.is_heading() {
                block.content += "\n- added";
            }
        }
    }
    let wanted = seen(&document, &blocks);
    let written = render(&document, &blocks)?;
    reads_as(&written, &wanted, "Holon's text")?;
    let (again, blocks_again) = parse(&written)?;
    if render(&again, &blocks_again)? != written {
        return Err(format!("written another way the second time:\n{written}"));
    }
    // Below a list Holon writes an empty line of its own.
    let nobody_edited = page.is_in_holons_order() && !page.item_added;
    if nobody_edited && lines(&written) != lines(&file) {
        return Err(format!("nobody edited\n{file}\nwritten as\n{written}"));
    }
    for (at, copy) in blocks.iter().enumerate() {
        if copy.content_type != ContentType::Source {
            continue;
        }
        let mut others = blocks.clone();
        others.remove(at);
        let id = copy.id.id().to_string();
        let kept = keep_subtrees(&file, &render(&document, &others)?, &[id])
            .map_err(|e| format!("{} not kept in\n{file}\n{e:#}", copy.id))?;
        reads_as(&kept, &wanted, &format!("the copy {} in", copy.id))?;
        if without_indents(&kept) != without_indents(&written) {
            return Err(format!(
                "with the copy {}:\n{kept}\nas its own block:\n{written}",
                copy.id
            ));
        }
    }
    Ok(())
}

fn pages() -> impl Strategy<Value = Page> {
    let text = prop_oneof![
        proptest::sample::select(vec![SOURCE, NAMED, LOWER]),
        proptest::sample::select(TEXTS.to_vec()),
    ];
    let piece = (text, proptest::sample::select(vec![0, 2, 4]), 0..3usize)
        .prop_map(|(text, indent, empty)| piece(text, indent, empty));
    let section = proptest::collection::vec(piece, 0..5);
    (proptest::collection::vec(section, 1..4), any::<bool>()).prop_map(|(sections, item_added)| {
        Page {
            sections,
            item_added,
        }
    })
}

#[test]
fn a_source_block_beside_a_list_reads_back() {
    let below_a_heading = |pieces: &[Piece]| Page {
        sections: vec![vec![], pieces.to_vec()],
        item_added: false,
    };
    let mut examples = vec![
        // The page's own indented source block, with a list behind it.
        below_a_heading(&[piece(SOURCE, 2, 0), piece(TEXTS[1], 0, 0)]),
        below_a_heading(&[piece(SOURCE, 2, 0), piece(TEXTS[2], 0, 0)]),
        // Two empty lines end the list in the file.
        below_a_heading(&[piece(TEXTS[1], 0, 2), piece(SOURCE, 2, 0)]),
    ];
    // Holon's item stands behind a deeper list, directly before the block.
    let deeper = [
        piece(TEXTS[1], 2, 0),
        piece(NAMED, 4, 0),
        piece(SOURCE, 0, 0),
    ];
    for pieces in [&[piece(SOURCE, 2, 0)][..], &deeper] {
        examples.push(Page {
            item_added: true,
            ..below_a_heading(pieces)
        });
    }
    let red: Vec<String> = examples
        .iter()
        .filter_map(|page| page_reads_back(page).err())
        .collect();
    let drawn = TestRunner::new(Config {
        cases: 1024,
        failure_persistence: None,
        ..Config::default()
    })
    .run(&pages(), |page| {
        page_reads_back(&page).map_err(TestCaseError::fail)
    });
    assert!(
        red.is_empty() && drawn.is_ok(),
        "{} of {} examples:\n{}\ndrawn: {}",
        red.len(),
        examples.len(),
        red.join("\n----\n"),
        drawn.err().map_or(String::new(), |e| e.to_string())
    );
}
