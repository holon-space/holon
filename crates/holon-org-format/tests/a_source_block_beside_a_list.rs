//! A page with source blocks and lists, as the user wrote it or with a list
//! item that Holon added, is written so that it reads back as the same blocks
//! below the same parents. It is also written that way when one of the source
//! blocks is a copy that Holon keeps in the file. No line of the text goes out
//! of the file. A notice says when Holon moves text to the other side of a
//! source block, and no page gets it without a move. The pages have no line and
//! no source block that the user removed: there the notice can be missing or
//! false. The same holds for a source block whose text has a line such as
//! `:END:`; the pages have one only behind an open begin line. With an image,
//! or an open begin line and two spellings of `SRC`, the notice is not checked.
//!
//! @pbt kind property

use std::path::Path;

use holon_api::EntityUri;
use holon_api::LossKind;
use holon_api::block::Block;
use holon_api::types::ContentType;
use holon_org_format::OrgRenderer;
use holon_org_format::models::OrgBlockExt;
use holon_org_format::models::OrgDocumentExt;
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
const TEXTS: [&str; 21] = [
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
    "#+BEGIN_SRC sh\nnever @\n",
    "#+begin_src\nnever @\n",
    "#+BEGIN_QUOTE\nnever @\n",
    "#+BEGIN_EXAMPLE\nnever @\n",
    ":LOGBOOK:\nnever @\n",
    "#+NAME: t@\n| cell @ |\n",
    "#+NAME: t@\n",
    "#+CAPTION: caption @\n",
    "#+CAPTION: caption @\npara @\n",
    "#+ATTR_HTML: :width @\n",
    "[[file:image@.png]]\n",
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
        self.text.to_ascii_lowercase().contains("#+end_src")
    }

    fn is_image(&self) -> bool {
        self.text.starts_with("[[file:")
    }

    fn begins_a_source(&self) -> bool {
        self.text.to_ascii_lowercase().starts_with("#+begin_src")
    }

    fn is_keyword_line(&self) -> bool {
        self.text.starts_with("#+") && self.text.lines().count() == 1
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
    /// The line that Holon adds to the text of each heading.
    added: Option<&'static str>,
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

    /// Holon writes an image behind the text, so away from its keyword line,
    /// which then belongs to what stood below the image.
    fn has_a_keyword_line_and_an_image(&self) -> bool {
        self.sections.iter().any(|section| {
            section.iter().any(Piece::is_image) && section.iter().any(Piece::is_keyword_line)
        })
    }

    /// The empty lines on both sides of an image come together when Holon
    /// writes the image behind the text, and two empty lines end a list.
    fn has_an_image_between_empty_lines(&self) -> bool {
        self.sections.iter().any(|section| {
            section.windows(2).any(|pair| {
                pair[1].is_image() && pair.iter().all(|piece| piece.empty_lines_after > 0)
            })
        })
    }

    /// Only a source block that spells `SRC` the same way ends an open
    /// `#+BEGIN_SRC` line. So such a line can stand between two source blocks,
    /// and Holon can move it to before or behind one of them without a notice.
    /// An empty line that it had behind it can come back with the second write.
    fn has_an_open_source_and_two_spellings(&self) -> bool {
        self.sections.iter().any(|section| {
            let spelled = |begin: &str| {
                let mut sources = section.iter().filter(|piece| piece.is_source());
                sources.any(|piece| piece.text.contains(begin))
            };
            let open = |piece: &Piece| !piece.is_source() && piece.begins_a_source();
            section.iter().any(open) && spelled("#+BEGIN_SRC") && spelled("#+begin_src")
        })
    }

    /// The lines of the source blocks, as `outside` compares them. A source
    /// block without an end takes in all up to the end of the next one.
    fn source_lines(&self) -> Vec<String> {
        let mut number = 0;
        let mut lines = Vec::new();
        for section in &self.sections {
            let mut open = Vec::new();
            for piece in section {
                number += 1;
                let text = piece.written(number);
                if piece.begins_a_source() || piece.is_source() || !open.is_empty() {
                    open.extend(trimmed_lines(&text).map(str::to_string));
                }
                if piece.is_source() {
                    lines.append(&mut open);
                }
            }
        }
        lines
    }

    fn keyword_lines_above_a_source(&self) -> Vec<String> {
        let mut number = 0;
        let mut lines = Vec::new();
        for section in &self.sections {
            let mut above = Vec::new();
            for piece in section {
                number += 1;
                if piece.is_source() || piece.begins_a_source() {
                    lines.append(&mut above);
                }
                if piece.is_keyword_line() {
                    above.push(piece.written(number).trim().to_string());
                }
                if !piece.is_keyword_line() || piece.empty_lines_after > 0 {
                    above.clear();
                }
            }
        }
        lines
    }

    /// The lines of `text` outside of the source blocks and without the line
    /// that Holon added. The images stand at the end, because Holon writes them
    /// at a place and with an indent of its own, and so do the keyword lines
    /// right above a source block, which go with their block.
    fn outside(&self, text: &str) -> Vec<String> {
        let sources = self.source_lines();
        let above_a_source = self.keyword_lines_above_a_source();
        let (mut elsewhere, mut lines): (Vec<_>, Vec<_>) = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter(|line| Some(line.trim()) != self.added)
            // Holon writes a line of changed text that would be read as org with
            // a comma, which org takes off.
            .map(|line| line.replacen(",#+", "#+", 1))
            .partition(|line| {
                let line = line.trim();
                line.starts_with("[[file:") || above_a_source.iter().any(|above| above == line)
            });
        lines.retain(|line| !sources.iter().any(|source| source == line.trim()));
        elsewhere.sort_unstable_by_key(|line| line.trim().to_string());
        lines.extend(elsewhere.iter().map(|line| line.trim().to_string()));
        lines
    }

    /// Whether each line of the file is in `text` and no other line is, with
    /// the text around the source blocks in the order of the file.
    fn holds_each_line(&self, text: &str, what: &str) -> Result<(), String> {
        let (file, now) = (self.outside(&self.text()), self.outside(text));
        if now == file {
            return Ok(());
        }
        Err(format!(
            "{what} has other lines\n{}\nthan the file\n{}",
            now.join("\n"),
            file.join("\n")
        ))
    }

    /// Whether `told`, that text goes to the other side of a source block, is
    /// what `text` shows.
    fn tells_a_move(&self, text: &str, told: bool, what: &str) -> Result<(), String> {
        if self.sections.iter().flatten().any(Piece::is_image)
            || self.has_an_open_source_and_two_spellings()
        {
            return Ok(());
        }
        let file = self.text();
        let now = trimmed_lines(text).filter(|line| Some(*line) != self.added);
        let moved = !now.eq(trimmed_lines(&file));
        if moved == told {
            return Ok(());
        }
        Err(format!(
            "{what}: moved {moved}, told {told}\n{file}\nwritten as\n{text}"
        ))
    }

    /// Every text stands before the source blocks, where Holon writes it. An
    /// image has a place and an indent of Holon's own.
    fn is_in_holons_order(&self) -> bool {
        self.sections.iter().all(|section| {
            section.is_sorted_by_key(Piece::is_source)
                && section.iter().all(|piece| !piece.is_image())
        })
    }
}

fn parse(text: &str) -> Result<(Block, Vec<Block>), String> {
    let root = Path::new("/vault");
    parse_org_file(Path::new(FILE), text, &EntityUri::no_parent(), root)
        .map(|parsed| (parsed.document, parsed.blocks))
        .map_err(|e| format!("not readable: {e:#}\n{text}"))
}

/// Holon's text, and whether it says that text goes to the other side of a
/// source block.
fn render(document: &Block, blocks: &[Block]) -> Result<(String, bool), String> {
    OrgRenderer::render_document(document, blocks, Path::new(FILE), &document.id)
        .map(|rendered| {
            let told = rendered.losses.iter().any(|loss| {
                matches!(
                    loss.kind,
                    LossKind::WrittenBeforeSource | LossKind::WrittenAfterSource
                )
            });
            (rendered.text, told)
        })
        .map_err(|e| format!("not written: {e:#}"))
}

/// The text of a block without the keyword lines: org reads one as text or not,
/// by the line below it, and an empty line behind them is in the block's text
/// or beside it. `Page::holds_each_line` looks at the keyword lines.
fn content(block: &Block) -> String {
    let is_keyword_line = |line: &str| {
        let line = line.trim().to_ascii_lowercase();
        ["#+name:", "#+caption:", "#+attr_html:"]
            .iter()
            .any(|key| line.starts_with(key))
    };
    let not_in_the_text: Vec<_> = [block.keyword_lines(), block.header_keyword_lines()]
        .into_iter()
        .flat_map(|lines| lines.expect("Holon reads what it stored"))
        .map(|line| line.raw)
        .collect();
    let mut all = not_in_the_text
        .iter()
        .map(String::as_str)
        .chain(block.content.lines());
    if !all.any(is_keyword_line) {
        return block.content.clone();
    }
    let lines = block.content.lines().filter(|line| !is_keyword_line(line));
    let lines: Vec<&str> = lines.filter(|line| !line.trim().is_empty()).collect();
    lines.join("\n")
}

fn seen(document: &Block, blocks: &[Block]) -> Vec<String> {
    [document]
        .into_iter()
        .chain(blocks)
        .map(|b| {
            let name = b.source_name.as_deref();
            format!("{} below {}, {name:?}: {:?}", b.id, b.parent_id, content(b))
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

fn trimmed_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim)
        .map(|line| line.strip_prefix(',').unwrap_or(line))
        .filter(|line| !line.is_empty())
}

fn lines(text: &str) -> Vec<&str> {
    text.lines().filter(|line| !line.is_empty()).collect()
}

/// A copy can stand on another side of a text than its own block would, and a
/// render without it no longer has the empty lines before it, which decide
/// whether it keeps its indent.
fn lines_in_any_place(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = lines(text).into_iter().map(str::trim_start).collect();
    lines.sort_unstable();
    lines
}

fn page_reads_back(page: &Page) -> Result<(), String> {
    let file = page.text();
    let (document, mut blocks) = parse(&file)?;
    if page.has_a_keyword_line_and_an_image() || page.has_an_image_between_empty_lines() {
        return Ok(());
    }
    if let Some(added) = page.added {
        for block in &mut blocks {
            if block.content_type.is_heading() {
                block.content += &format!("\n{added}");
            }
        }
    }
    let wanted = seen(&document, &blocks);
    let (written, told) = render(&document, &blocks)?;
    reads_as(&written, &wanted, "Holon's text")?;
    page.holds_each_line(&written, "Holon's text")?;
    page.tells_a_move(&written, told, "Holon's text")?;
    let (again, blocks_again) = parse(&written)?;
    let second = render(&again, &blocks_again)?.0;
    if second != written && !page.has_an_open_source_and_two_spellings() {
        return Err(format!(
            "written another way the second time:\n{written}\nthen\n{second}"
        ));
    }
    // Below a list Holon writes an empty line of its own.
    let nobody_edited = page.is_in_holons_order() && page.added.is_none();
    if nobody_edited && lines(&written) != lines(&file) {
        return Err(format!("nobody edited\n{file}\nwritten as\n{written}"));
    }
    // Without the copy, a block with the id of its place gets that id written.
    let has_id_of_place = |b: &Block| b.id.id().contains("::src::");
    let id_of_place = blocks.iter().any(has_id_of_place);
    // Holon writes such a block with `#+END_SRC`, also when its text has that
    // line, which then ends it.
    if blocks
        .iter()
        .any(|b| has_id_of_place(b) && b.content.contains("#+END_SRC"))
    {
        return Ok(());
    }
    for (at, copy) in blocks.iter().enumerate() {
        if copy.content_type != ContentType::Source {
            continue;
        }
        let mut others = blocks.clone();
        others.remove(at);
        // The other one would get the id of the copy's place, so Holon refuses
        // the copy with an error that names it.
        if has_id_of_place(copy) && others.iter().any(has_id_of_place) {
            continue;
        }
        let id = copy.id.id().to_string();
        let (without_the_copy, told) = render(&document, &others)?;
        let kept = keep_subtrees(&file, &without_the_copy, &[id])
            .map_err(|e| format!("{} not kept in\n{file}\n{e:#}", copy.id))?;
        let what = format!("the text with the copy {}", copy.id);
        reads_as(&kept, &wanted, &what)?;
        if id_of_place {
            continue;
        }
        page.holds_each_line(&kept, &what)?;
        page.tells_a_move(&kept, told, &what)?;
        if lines_in_any_place(&kept) != lines_in_any_place(&written) {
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
    let added = proptest::sample::select(vec![None, Some("- added"), Some("added")]);
    (proptest::collection::vec(section, 1..4), added)
        .prop_map(|(sections, added)| Page { sections, added })
}

#[test]
fn a_source_block_beside_a_list_reads_back() {
    let below_a_heading = |pieces: &[Piece]| Page {
        sections: vec![vec![], pieces.to_vec()],
        added: None,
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
            added: Some("- added"),
            ..below_a_heading(pieces)
        });
    }
    for taker in &TEXTS[10..] {
        let beside = [piece(SOURCE, 0, 0), piece(taker, 0, 0)];
        examples.push(below_a_heading(&beside));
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
