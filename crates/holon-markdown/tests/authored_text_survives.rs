//! Every authored character of a note is in the block, property, tag, mark or
//! typed field that its generator states, and nowhere else.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::EntityUri;
use holon_api::block::Block;
use holon_core::file_format::FileFormatAdapter;
use holon_core::file_format::FileFormatParseResult;
use holon_markdown::LogseqMarkdownAdapter;
use holon_markdown::build::FOREIGN_OPAQUE_KEY;
use holon_org_format::OrgBlockExt;

use crate::documents::Doc;
use crate::documents::Flavor;
use crate::documents::Want;
use crate::documents::every_doc;
use crate::documents::mark_name;

type Props = BTreeMap<String, String>;

/// What a test compares of one block, all of it spelled as text.
#[derive(Debug, PartialEq)]
struct Seen {
    parent: EntityUri,
    id: Option<String>,
    content: String,
    opaque: Option<String>,
    props: Props,
    tags: BTreeSet<String>,
    marks: BTreeSet<(usize, usize, String)>,
    task: Option<String>,
    scheduled: Option<String>,
    deadline: Option<String>,
}

fn owned(pairs: &[(&str, &str)]) -> Props {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn tags_of(block: &Block) -> BTreeSet<String> {
    block.tags.iter().map(|t| t.to_string()).collect()
}

fn seen(block: &Block, declares: bool) -> Seen {
    let marks = block.marks.iter().flatten();
    Seen {
        parent: block.parent_id.clone(),
        id: declares.then(|| block.id.id().to_string()),
        content: block.content.clone(),
        opaque: block.get_property_str(FOREIGN_OPAQUE_KEY),
        props: block.drawer_properties().into_iter().collect(),
        tags: tags_of(block),
        marks: marks
            .map(|m| (m.start, m.end, mark_name(&m.mark)))
            .collect(),
        task: block.task_state().map(|t| t.to_string()),
        scheduled: block.scheduled().map(|t| t.to_string()),
        deadline: block.deadline().map(|t| t.to_string()),
    }
}

fn wanted(want: &Want, parent: EntityUri) -> Seen {
    Seen {
        parent,
        id: want.id.map(String::from),
        content: want.content.to_string(),
        opaque: want.opaque.map(String::from),
        props: owned(want.props),
        tags: want.tags.iter().map(|t| t.to_string()).collect(),
        marks: want
            .marks
            .iter()
            .map(|(a, b, name)| (*a, *b, name.to_string()))
            .collect(),
        task: want.task.map(String::from),
        scheduled: want.scheduled.map(String::from),
        deadline: want.deadline.map(String::from),
    }
}

/// The first place where `parsed` is not what the pieces of `doc` demand.
fn difference(doc: &Doc, parsed: &FileFormatParseResult) -> Option<String> {
    let page = &parsed.document;
    let mut page_tags = tags_of(page);
    assert!(page_tags.remove("Page"), "the document is a page");
    let page_seen = (
        page.content.as_str(),
        page.drawer_properties().into_iter().collect::<Props>(),
        page_tags,
    );
    let page_wanted = (
        doc.header.title,
        owned(doc.header.props),
        doc.header.tags.iter().map(|t| t.to_string()).collect(),
    );
    if page_seen != page_wanted {
        return Some(format!("page {page_seen:?}\n  wanted {page_wanted:?}"));
    }
    let mut open: Vec<(usize, EntityUri)> = Vec::new();
    for (n, want) in doc.wants.iter().enumerate() {
        let Some(block) = parsed.blocks.get(n) else {
            return Some(format!("block {n} is missing\n  wanted {want:?}"));
        };
        while open.last().is_some_and(|(holds, _)| *holds > want.at) {
            open.pop();
        }
        let parent = open.last().map_or(&page.id, |(_, id)| id).clone();
        let (is, should) = (seen(block, want.id.is_some()), wanted(want, parent));
        if is != should {
            return Some(format!("block {n} {is:?}\n  wanted {should:?}"));
        }
        if let Some(holds) = want.holds {
            open.push((holds, block.id.clone()));
        }
    }
    parsed
        .blocks
        .get(doc.wants.len())
        .map(|b| format!("no piece wrote block {:?}", b.content))
}

/// The documents of one header or piece come first and are all checked, so a
/// red run names every red piece.
#[test]
fn every_authored_character_is_where_its_piece_says() {
    let mut red = Vec::new();
    for flavor in Flavor::ALL {
        let mut checked = 0;
        for doc in every_doc(flavor, 3) {
            if doc.first_duplicate().is_some() {
                continue;
            }
            if doc.pieces > 1 && !red.is_empty() {
                break;
            }
            checked += 1;
            let result = flavor
                .parse(&doc.source)
                .unwrap_or_else(|e| panic!("{flavor:?} {:?} refused: {e:#}", doc.source));
            if let Some(difference) = difference(&doc, &result) {
                println!("RED {flavor:?} {:?}\n  {difference}", doc.source);
                red.push(doc.source);
            }
        }
        println!("{flavor:?}: {checked} documents");
    }
    assert!(red.is_empty(), "{} documents are red", red.len());
}

/// Every sequence of up to `max` entries of `alphabet`, shortest first.
fn sequences<'a>(alphabet: &'a [&'a str], max: usize) -> impl Iterator<Item = Vec<&'a str>> {
    (0..=max).flat_map(move |len| {
        (0..alphabet.len().pow(len as u32)).map(move |mut n| {
            (0..len)
                .map(|_| {
                    let line = alphabet[n % alphabet.len()];
                    n /= alphabet.len();
                    line
                })
                .collect()
        })
    })
}

const OBSIDIAN_LINES: &[&str] = &[
    "",
    "---",
    "key: @",
    "list:",
    "- @",
    "  - @",
    "  [@, '@'] \"@\"",
    "@",
    "  @",
    "\t@",
    "2. @",
    "- [x] @",
    "# @",
    "> [!note] @",
    "> @",
    "%% @ %%",
    "%% @",
    "![[@]]",
    "![@](i.png)",
    "```@",
    "```",
    "~~~~",
];

const LOGSEQ_LINES: &[&str] = &[
    "",
    "blocked-by:: @",
    "REQUIRES:: @",
    "- @",
    "  - @",
    "@",
    "  @",
    "      @",
    "  mood:: @",
    "mood:: @",
    "  contributes-to:: @",
    "  requires:: @",
    "  tags:: @",
    "  SCHEDULED: <2026-07-15 @>",
    "  SCHEDULED: @",
    "  :LOGBOOK:",
    "  :END:",
    "  ```@",
    "  ```",
    "~~~",
];

/// Each `@` of a line sequence becomes a word of its own, so a word that is in
/// no field of the result is text the parse lost, unless the file is refused by
/// the key that cannot be stored. This reaches interleavings
/// that no piece spells; the pieces say which field is the right one.
fn no_word_disappears(flavor: Flavor, alphabet: &[&str], max: usize) {
    let mut lost = Vec::new();
    for lines in sequences(alphabet, max) {
        let source: String = lines
            .iter()
            .enumerate()
            .map(|(n, line)| line.replace('@', &format!("w{n}w")) + "\n")
            .collect();
        let parsed = match flavor.parse(&source) {
            Ok(parsed) => parsed,
            Err(e) => {
                let message = format!("{e:#}");
                assert!(
                    message.contains("cannot be stored as a property"),
                    "{source:?} refused: {message}"
                );
                continue;
            }
        };
        let everything = format!("{:?} {:?}", parsed.document, parsed.blocks);
        // The one text a note does not store: a comment in the frontmatter.
        let has_frontmatter = flavor == Flavor::Obsidian && lines.first() == Some(&"---");
        let end = lines.iter().skip(1).position(|l| *l == "---");
        let frontmatter = end.filter(|_| has_frontmatter).map_or(0, |end| end + 1);
        for (n, line) in lines.iter().enumerate().filter(|(_, l)| l.contains('@')) {
            if n < frontmatter && line.starts_with('#') {
                continue;
            }
            if !everything.contains(&format!("w{n}w")) {
                if lost.len() < 20 {
                    println!("RED {source:?} lost line {}", n + 1);
                }
                lost.push(source.clone());
            }
        }
    }
    assert!(lost.is_empty(), "{} words are lost", lost.len());
}

#[test]
fn no_word_of_a_logseq_line_sequence_disappears() {
    no_word_disappears(Flavor::Logseq, LOGSEQ_LINES, 4);
}

#[test]
fn no_word_of_an_obsidian_line_sequence_disappears() {
    no_word_disappears(Flavor::Obsidian, OBSIDIAN_LINES, 4);
}

/// One node of a drawn list tree: its marker, and whether it can have children.
const NODES: &[(&str, bool)] = &[("- ", true), ("12. ", true), ("- [ ] ", true), ("", false)];
const MAX_DEPTH: usize = 3;

/// Draws every list tree of up to five nodes below a heading, writes it with
/// both usual indentations, and wants the drawn parents back.
#[test]
fn a_list_is_the_tree_its_indentation_draws() {
    let draws: Vec<(usize, usize)> = (0..MAX_DEPTH)
        .flat_map(|depth| (0..NODES.len()).map(move |node| (depth, node)))
        .collect();
    let (mut checked, mut red) = (0, 0);
    for tabs in [false, true] {
        for len in 0..=5u32 {
            for mut n in 0..draws.len().pow(len) {
                let mut source = String::from("# H\n");
                // Text column and name of the open items.
                let mut open: Vec<(usize, String)> = Vec::new();
                let mut wanted = Vec::new();
                let mut is_tree = true;
                for name in (0..len).map(|n| format!("n{n}")) {
                    let (depth, node) = draws[n % draws.len()];
                    n /= draws.len();
                    let (marker, is_item) = NODES[node];
                    if depth > open.len() {
                        is_tree = false;
                        break;
                    }
                    open.truncate(depth);
                    let (column, parent) = open.last().cloned().unwrap_or((0, "H".into()));
                    let indent = if tabs {
                        "\t".repeat(depth)
                    } else {
                        " ".repeat(column)
                    };
                    if is_item {
                        source += &format!("{indent}{marker}{name}\n");
                        // A checkbox is text of its item, not of its marker.
                        let width = marker.find(' ').expect("a marker ends in a space") + 1;
                        open.push((column + width, name.clone()));
                    } else {
                        source += &format!("\n{indent}{name}\n\n");
                    }
                    wanted.push((name, parent));
                }
                if !is_tree {
                    continue;
                }
                checked += 1;
                let parsed = Flavor::Obsidian
                    .parse(&source)
                    .unwrap_or_else(|e| panic!("{source:?} refused: {e:#}"));
                let name_of = |id: &EntityUri| {
                    let block = parsed.blocks.iter().find(|b| b.id == *id);
                    block.map_or("the page", |b| b.content.trim()).to_string()
                };
                let tree: Vec<_> = parsed.blocks[1..]
                    .iter()
                    .map(|b| (b.content.trim().to_string(), name_of(&b.parent_id)))
                    .collect();
                if tree != wanted {
                    if red < 20 {
                        println!("RED {source:?}\n  {tree:?}\n  wanted {wanted:?}");
                    }
                    red += 1;
                }
            }
        }
    }
    println!("{checked} trees");
    assert_eq!(red, 0, "lists with a wrong parent");
}

const PAGE_ID_LINES: &[&str] = &[
    "",
    "id:: x",
    "ID:: y",
    "mood:: a",
    "prose",
    "std::cout << x;",
    "- b",
    "  id:: z",
    "```",
];

/// The controller asks `doc_id_from_content` which document a file is, and
/// stores what `parse` returns: two answers are two documents.
#[test]
fn the_page_id_is_the_same_in_both_readings_of_a_logseq_file() {
    let adapter = LogseqMarkdownAdapter::new();
    let drawn = sequences(PAGE_ID_LINES, 5).map(|lines| lines.join("\n"));
    let documents = every_doc(Flavor::Logseq, 1).map(|doc| doc.source);
    let mut red = 0;
    for source in documents.chain(drawn) {
        // A block id declared twice refuses the parse and says nothing about
        // the page.
        let Ok(parsed) = Flavor::Logseq.parse(&source) else {
            continue;
        };
        let looked_up = adapter
            .doc_id_from_content(&source)
            .unwrap_or_else(|e| panic!("{source:?} refused: {e:#}"));
        let expected = looked_up.clone().unwrap_or(EntityUri::file("P.md"));
        if parsed.document.id != expected {
            if red < 20 {
                println!(
                    "RED {source:?}: parse {}, looked up {looked_up:?}",
                    parsed.document.id
                );
            }
            red += 1;
        }
    }
    assert_eq!(red, 0, "documents with two page ids");
}
