//! What a page of the store is after it was written to an org file and read
//! again.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;

use holon_api::ContentType;
use holon_api::EntityUri;
use holon_api::InlineMark;
use holon_api::MarkSpan;
use holon_api::block::Block;
use holon_block_roundtrip_testing::HeadlineSpec;
use holon_block_roundtrip_testing::MarkedContent;
use holon_block_roundtrip_testing::build_blocks;
use holon_block_roundtrip_testing::headline_spec_strategy;
use holon_block_roundtrip_testing::marked_content_strategy;
use holon_block_roundtrip_testing::root_headlines_strategy;
use holon_block_roundtrip_testing::valid_body;
use holon_block_roundtrip_testing::valid_property_value;
use holon_block_roundtrip_testing::valid_title;
use holon_file_sync::format::Format;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::types::FileKey;
use holon_file_sync_ports::adapters::org::OrgFormat;
use holon_org_format::OrgDocumentExt;
use holon_org_format::models::SourceLines;
use holon_org_format::org_props;
use proptest::prelude::*;
use proptest::sample::Index;

/// A page below other pages, as the store has it.
#[derive(Debug, Clone)]
struct Page {
    /// The pages above it and its own name.
    names: Vec<String>,
    blocks: Vec<StoredBlock>,
    /// The text of each headline whose links were typed as text: the file
    /// makes marks of them.
    typed_links: HashMap<EntityUri, String>,
}

fn name() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => "[a-zA-Z0-9][a-zA-Z0-9 ]{0,12}[a-zA-Z0-9]",
        1 => "[a-z]{1,5}\\.[a-zA-Z]{1,5}",
    ]
}

/// Most pages are small; some have about 300 lines.
fn headlines() -> impl Strategy<Value = Vec<HeadlineSpec>> {
    prop_oneof![
        7 => root_headlines_strategy(),
        1 => prop::collection::vec(headline_spec_strategy(1, 1, 1), 50..=80),
    ]
}

fn page() -> impl Strategy<Value = Page> {
    (
        prop::collection::vec(name(), 1..=3),
        prop::option::of(valid_body()),
        prop::option::of(valid_title()),
        prop::option::of(valid_property_value()),
        headlines(),
        prop::collection::vec((any::<Index>(), marked_content_strategy()), 0..=4),
        prop::collection::vec((any::<Index>(), "[a-z]{1,4}/[a-z]{1,4}\\.png"), 0..=3),
    )
        .prop_map(
            |(names, body, title, property, headlines, marked, images)| {
                let id = EntityUri::block("page");
                let name = names.last().expect("a page has a name");
                let text = body.map_or(name.clone(), |body| format!("{name}\n{}", body.trim()));
                let mut page = Block::new_text(id.clone(), EntityUri::no_parent(), text);
                page.set_page(true);
                page.set_file_title(title);
                page.set_file_drawer(
                    property
                        .map(|value| serde_json::Map::from_iter([("CUSTOM".into(), value.into())])),
                );
                let mut lines = with_own_ids(build_blocks(&id, &headlines));
                let mut typed_links = HashMap::new();
                for (at, marked) in marked {
                    let (id, text) = mark(&mut lines, at, marked);
                    typed_links.insert(id, text);
                }
                for (at, path) in images {
                    add_image(&mut lines, at, path);
                }
                Page {
                    names,
                    blocks: in_order(page, lines),
                    typed_links,
                }
            },
        )
}

fn texts(lines: &[Block]) -> Vec<usize> {
    let is_text = |n: &usize| lines[*n].content_type == ContentType::Text;
    (0..lines.len()).filter(is_text).collect()
}

/// The first line of one headline gets the text and its marks. Returns the
/// headline and its text as the file gives it back.
fn mark(lines: &mut [Block], at: Index, marked: MarkedContent) -> (EntityUri, String) {
    let texts = texts(lines);
    let line = &mut lines[texts[at.index(texts.len())]];
    let letters: Vec<char> = marked.content.chars().collect();
    let marks = marked.marks.into_iter().map(|mut span: MarkSpan| {
        if let InlineMark::Link { label, .. } = &mut span.mark {
            *label = letters[span.start..span.end].iter().collect();
        }
        span
    });
    let marks: Vec<MarkSpan> = marks.collect();
    line.marks = (!marks.is_empty()).then_some(marks);
    let body = line
        .content
        .split_once('\n')
        .map(|(_, body)| body.to_string());
    let with_body = |first: String| match &body {
        Some(body) => format!("{first}\n{body}"),
        None => first,
    };
    line.content = with_body(marked.content);
    (line.id.clone(), with_body(marked.expected_after_cycle))
}

/// The image stands after the source blocks of a headline and before the
/// headlines below it, where org reads it.
fn add_image(lines: &mut Vec<Block>, at: Index, path: String) {
    let texts = texts(lines);
    let owner = texts[at.index(texts.len())];
    let below = lines[owner + 1..].iter();
    let after = below.take_while(|b| b.content_type != ContentType::Text);
    let place = owner + 1 + after.count();
    let id = EntityUri::block(&format!("image-{}", lines.len()));
    let image = Block::new_image(id, lines[owner].id.clone(), path);
    lines.insert(place, image);
}

/// Shrinking gives many drawn blocks one id.
fn with_own_ids(mut lines: Vec<Block>) -> Vec<Block> {
    let mut last_with: HashMap<EntityUri, EntityUri> = HashMap::new();
    for (n, line) in lines.iter_mut().enumerate() {
        let id = EntityUri::block(&format!("line-{n}"));
        last_with.insert(std::mem::replace(&mut line.id, id.clone()), id);
        if let Some(parent) = last_with.get(&line.parent_id) {
            line.parent_id = parent.clone();
        }
        for key in [org_props::LEVEL, org_props::SEQUENCE, "ID"] {
            line.properties.remove(key);
        }
    }
    lines
}

fn in_order(page: Block, lines: Vec<Block>) -> Vec<StoredBlock> {
    let mut last_child = HashMap::new();
    let first = StoredBlock {
        place: Place {
            parent: EntityUri::no_parent(),
            after: None,
        },
        block: page,
    };
    let lines = lines.into_iter().map(|block| StoredBlock {
        place: Place {
            parent: block.parent_id.clone(),
            after: last_child.insert(block.parent_id.clone(), block.id.clone()),
        },
        block,
    });
    std::iter::once(first).chain(lines).collect()
}

/// Each value of the block that a person can set, by the name that a loss has
/// for it. The pattern names each field, so a new one does not compile until
/// it is judged here.
fn values(block: &Block) -> BTreeMap<String, String> {
    let Block {
        id: _,
        parent_id: _,
        created_at: _,
        updated_at: _,
        tags,
        requires,
        advice_suppressed,
        contributes_to,
        content,
        content_type,
        source_language,
        source_name,
        properties,
        marks,
        collapsed,
        widget_only,
        block_type,
    } = block;
    let mut marks: Vec<String> = marks.iter().flatten().map(|m| format!("{m:?}")).collect();
    marks.sort();
    let mut out = BTreeMap::from([
        ("tags".to_string(), format!("{tags:?}")),
        ("requires".to_string(), format!("{requires:?}")),
        (
            "advice_suppressed".to_string(),
            format!("{advice_suppressed:?}"),
        ),
        ("contributes_to".to_string(), format!("{contributes_to:?}")),
        ("content".to_string(), content.clone()),
        ("content_type".to_string(), format!("{content_type:?}")),
        (
            "source_language".to_string(),
            format!("{source_language:?}"),
        ),
        ("source_name".to_string(), format!("{source_name:?}")),
        ("marks".to_string(), format!("{marks:?}")),
        ("collapsed".to_string(), format!("{collapsed:?}")),
        ("widget_only".to_string(), format!("{widget_only:?}")),
        ("block_type".to_string(), format!("{block_type:?}")),
    ]);
    let format = OrgFormat::default();
    let set = properties
        .iter()
        .filter(|(key, value)| !format.is_layout(key) && !value.is_null());
    out.extend(set.map(|(key, value)| (key.clone(), format!("{value:?}"))));
    // Their order has no meaning.
    let header: BTreeMap<_, _> = block.get_source_header_args().into_iter().collect();
    if !header.is_empty() {
        out.insert("_source_header_args".into(), format!("{header:?}"));
    }
    out
}

/// Org has no place for the blanks at the ends of a title and for the blank
/// lines at the ends of a body.
fn without_blanks_at_the_ends(text: &str) -> String {
    let is_blank = |line: &&str| line.chars().all(|c| c == ' ' || c == '\t');
    let mut lines: VecDeque<&str> = text.split('\n').collect();
    let title = lines.pop_front().expect("a split gives a line");
    while lines.front().is_some_and(is_blank) {
        lines.pop_front();
    }
    while lines.back().is_some_and(is_blank) {
        lines.pop_back();
    }
    lines.push_front(title.trim_matches([' ', '\t']));
    Vec::from(lines).join("\n")
}

/// Org has no place for a blank inside the ends of a mark, but in brackets.
fn without_blanks_in_the_ends(text: &str, marks: &[MarkSpan]) -> Vec<MarkSpan> {
    let letters: Vec<char> = text.chars().collect();
    let has_brackets = |m: &MarkSpan| {
        use InlineMark::Link;
        use InlineMark::Sub;
        use InlineMark::Super;
        matches!(m.mark, Link { .. } | Sub | Super)
    };
    let in_brackets = |at: usize| {
        let mut marks = marks.iter().filter(|m| has_brackets(m));
        marks.any(|m| (m.start..m.end).contains(&at))
    };
    let is_blank = |at: usize| [' ', '\t', '\n'].contains(&letters[at]) && !in_brackets(at);
    let mut out = marks.to_vec();
    for m in out.iter_mut().filter(|m| !has_brackets(m)) {
        while m.start < m.end && is_blank(m.start) {
            m.start += 1;
        }
        while m.start < m.end && is_blank(m.end - 1) {
            m.end -= 1;
        }
    }
    out.retain(|m| m.start < m.end);
    out
}

/// The stored block as the file can give it back: a text and a mark lack the
/// blanks at their ends, a link typed as text is a mark, and text that looks
/// like markup stands between marks for verbatim.
fn as_in_file(stored: &Block, typed_links: Option<&String>, read: &Block) -> Block {
    let mut out = stored.clone();
    if stored.content_type == ContentType::Text {
        out.content = without_blanks_at_the_ends(&stored.content);
    }
    if let Some(text) = typed_links.filter(|text| **text != stored.content) {
        // The places of all marks move with the text; the tests of
        // holon-org-format judge them.
        out.content = without_blanks_at_the_ends(text);
        out.marks = read.marks.clone();
        return out;
    }
    let stored_marks = stored.marks.as_deref().unwrap_or_default();
    let mut marks = without_blanks_in_the_ends(&stored.content, stored_marks);
    for span in read.marks.iter().flatten() {
        let mut letters = read
            .content
            .chars()
            .skip(span.start)
            .take(span.end - span.start);
        let looks_like_markup = letters.any(|c| "*/_+=~[]^{}".contains(c));
        if span.mark == InlineMark::Verbatim && looks_like_markup && !marks.contains(span) {
            marks.push(span.clone());
        }
    }
    out.marks = Some(marks);
    out
}

/// The names of the values that differ.
pub(super) fn changed(stored: &Block, read: &Block) -> BTreeSet<String> {
    let (stored, read) = (values(stored), values(read));
    let names = stored.keys().chain(read.keys());
    names
        .filter(|name| stored.get(*name) != read.get(*name))
        .cloned()
        .collect()
}

fn reads_back_or_names_each_loss(page: &Page) -> Result<(), TestCaseError> {
    let format = OrgFormat::default();
    let titles: Vec<&str> = page.names.iter().map(String::as_str).collect();
    let file = format.page_file(&titles).expect("a path for these names");
    prop_assert!(format.writes(&file));

    let written = format
        .render(&file, &page.blocks)
        .expect("a page that org can write");
    let read = format
        .parse(&file, &written.text)
        .expect("the text that was just written");
    let text = &written.text;
    prop_assert_eq!(
        read.page.as_ref(),
        Some(&page.blocks[0].block.id),
        "{}",
        text
    );
    prop_assert!(read.seconds.is_empty(), "{:?}\n{}", read.seconds, text);
    prop_assert_eq!(read.blocks.len(), page.blocks.len(), "{}", text);

    // A line without an id in the text is found by its place.
    let named: HashMap<&EntityUri, &EntityUri> = read
        .blocks
        .iter()
        .zip(&page.blocks)
        .map(|(read, stored)| (&read.block.id, &stored.block.id))
        .collect();
    let in_store = |id: &EntityUri| named.get(id).map_or(id.clone(), |id| (*id).clone());
    let ids = format.ids_in(text);
    for (stored, read_line) in page.blocks.iter().zip(&read.blocks) {
        let id = &stored.block.id;
        if read.without_id.contains(&read_line.block.id) {
            prop_assert_eq!(stored.block.content_type, ContentType::Image, "{}", text);
        } else {
            prop_assert_eq!(id, &read_line.block.id, "{}", text);
            prop_assert!(ids.contains(id), "{} is not in {:?}\n{}", id, ids, text);
        }
        let place = Place {
            parent: in_store(&read_line.place.parent),
            after: read_line.place.after.as_ref().map(in_store),
        };
        prop_assert_eq!(&stored.place, &place, "the place of {}\n{}", id, text);

        let told: BTreeSet<String> = written
            .losses
            .iter()
            .filter(|loss| loss.block == *id)
            .map(|loss| loss.field.clone())
            .collect();
        let silent: Vec<_> = changed(
            &as_in_file(&stored.block, page.typed_links.get(id), &read_line.block),
            &read_line.block,
        )
        .difference(&told)
        .map(|name| {
            let value = |b: &Block| values(b).get(name).cloned();
            (name.clone(), value(&stored.block), value(&read_line.block))
        })
        .collect();
        prop_assert!(silent.is_empty(), "{} lost {:?}\n{}", id, silent, text);
    }

    let again = format
        .render(&file, &read.blocks)
        .expect("a page that was read");
    prop_assert_eq!(&again.text, text);
    prop_assert_eq!(
        format.follows(&file, text).images,
        page.blocks.iter().any(|b| b.block.is_image_block())
    );
    Ok(())
}

fn page_with(lines: Vec<Block>) -> Page {
    let id = EntityUri::block("page");
    let mut page = Block::new_text(id, EntityUri::no_parent(), "page");
    page.set_page(true);
    Page {
        names: vec!["page".into()],
        blocks: in_order(page, lines),
        typed_links: HashMap::new(),
    }
}

fn line(name: &str, text: &str) -> Block {
    Block::new_text(EntityUri::block(name), EntityUri::block("page"), text)
}

/// A person leaves an empty line between the title of a line and its text.
#[test]
fn an_empty_line_below_a_title_is_no_loss() {
    let page = page_with(vec![
        line("line-0", "title\n\nfirst\n\nsecond"),
        line("line-1", "title\n \t\n  first\n\n"),
    ]);
    reads_back_or_names_each_loss(&page).unwrap_or_else(|e| panic!("{e}"));
}

/// The property found it: the mark goes from the end of a word to the next one.
#[test]
fn a_blank_in_the_end_of_a_mark_is_no_loss() {
    let mut marked = line("line-0", "aifur *x* g __y__ ke");
    marked.marks = Some(vec![MarkSpan::new(9, 12, InlineMark::Code)]);
    let page = page_with(vec![marked]);
    reads_back_or_names_each_loss(&page).unwrap_or_else(|e| panic!("{e}"));
}

/// What a person leaves beside a title at a pause.
fn blank() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec!["", " ", "  ", "\t", "\u{a0}"])
}

fn path_shows_the_name(titles: &[String]) -> Result<(), TestCaseError> {
    let format = OrgFormat::default();
    let good = !titles.is_empty()
        && titles
            .iter()
            .all(|t| !t.is_empty() && !t.starts_with('.') && !t.contains('\0'));
    let titles: Vec<&str> = titles.iter().map(String::as_str).collect();
    let file = format.page_file(&titles);
    prop_assert_eq!(file.is_ok(), good, "{:?}", file);
    let Ok(file) = file else {
        return Ok(());
    };
    let read = format.parse(&file, "").expect("an empty file");
    prop_assert_eq!(read.page, None);
    let path = file.as_str().strip_suffix(".org").expect("an org file");
    let names: Vec<&str> = path.split('/').collect();
    prop_assert_eq!(&read.blocks[0].block.content, names.last().unwrap());
    prop_assert_eq!(names.len(), titles.len());
    for (name, title) in names.into_iter().zip(&titles) {
        let bare = title.trim();
        prop_assert_eq!(name.trim(), bare);
        // Without its blanks such a title gives no path.
        prop_assert!(
            name == bare || bare.is_empty() || bare.starts_with('.'),
            "the title {:?} gives the name {:?}",
            title,
            name
        );
    }
    // A person can make a file or a folder with these blanks: it has the name
    // of its page all the same.
    let by_hand = FileKey::parse(&format!("{}.org", titles.join("/"))).expect("a path");
    prop_assert_eq!(format.collision_key(&by_hand), format.collision_key(&file));
    let longer = FileKey::parse(&format!("{path}x.org")).expect("a path");
    prop_assert_ne!(format.collision_key(&longer), format.collision_key(&file));
    Ok(())
}

/// A person types a title and stops for a moment behind a blank.
#[test]
fn a_pause_behind_a_blank_leaves_no_blank_in_the_path() {
    for titles in [
        &["My notes "][..],
        &["My notes ", "sub"],
        &["folder ", "below"],
    ] {
        let titles: Vec<String> = titles.iter().map(ToString::to_string).collect();
        path_shows_the_name(&titles).unwrap_or_else(|e| panic!("{titles:?}: {e}"));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn a_written_page_is_read_again_or_names_each_loss(page in page()) {
        reads_back_or_names_each_loss(&page)?;
    }

    /// A second reading that differs is an edit for the core that nobody made.
    #[test]
    fn one_text_has_one_reading(page in page()) {
        let format = OrgFormat::default();
        let file = FileKey::parse("a.org").unwrap();
        let text = format.render(&file, &page.blocks).expect("a page that org can write").text;
        prop_assert_eq!(format.parse(&file, &text), format.parse(&file, &text));
    }

    /// The path of a page is inside the vault, a listing shows it, and it
    /// gives the name back without the blanks at its ends; or there is none.
    #[test]
    fn a_path_shows_the_name_of_its_page(
        titles in prop::collection::vec(
            prop_oneof![
                4 => name(),
                4 => (blank(), name(), blank()).prop_map(|(a, name, b)| format!("{a}{name}{b}")),
                1 => Just(String::new()),
                1 => "[ \t]{1,3}",
                1 => Just(".".to_string()),
                1 => Just("..".to_string()),
                1 => " {0,1}\\.[a-z]{1,4}",
                1 => "[a-z]{1,3}\0",
            ],
            0..=3,
        )
    ) {
        path_shows_the_name(&titles)?;
    }
}

proptest! {
    /// Assures that of the header lines only the one with the id of the page is
    /// no text: without it a page says what the file without that line says.
    #[test]
    fn a_header_says_the_same_without_the_line_with_the_page_id(
        others in prop::collection::vec(
            prop::sample::select(vec!["#+AUTHOR: ann", "#+FILETAGS: :a:b:", "#+DATE: own-notes"]),
            0..=3,
        ),
        at in any::<Index>(),
        key in prop::sample::select(vec!["#+ID:", "#+id:"]),
        below_a_text: bool,
    ) {
        let format = OrgFormat::default();
        let file = FileKey::parse("My notes.org").unwrap();
        let id = EntityUri::block("own-notes");
        let header = |lines: &[String]| {
            let before = if below_a_text { "A text.\n" } else { "" };
            let lines: String = lines.iter().map(|line| format!("{line}\n")).collect();
            let read = format.parse(&file, &format!("{before}{lines}* A line\n")).unwrap();
            let page = &read.blocks[0].block;
            page.properties.get(org_props::HEADER_LINES).cloned()
        };
        let mut lines: Vec<String> = others.iter().map(ToString::to_string).collect();
        let without = header(&lines);
        lines.insert(at.index(lines.len() + 1), format!("{key} own-notes"));
        let with = header(&lines).expect("the id line is a header line");
        prop_assert_eq!(format.without_page_id(&id, org_props::HEADER_LINES, &with), without);
        let other = EntityUri::block("other");
        prop_assert_eq!(
            format.without_page_id(&other, org_props::HEADER_LINES, &with),
            Some(with.clone())
        );
    }
}

/// The lines of a code block as a person types them: words that have no name, a
/// name two times, odd spaces, any letters, no id, results below it.
#[derive(Debug, Clone, PartialEq)]
struct TypedBlock {
    words: Vec<&'static str>,
    begin: &'static str,
    space: &'static str,
    end: &'static str,
    results: bool,
    header: bool,
    has_id: bool,
    /// `None` is the language that the block has.
    language: Option<&'static str>,
    /// `None` is the text that the block has, else the empty lines in its
    /// place.
    body: Option<&'static str>,
}

const EMPTY_BODIES: [&str; 3] = ["", "\n", "  \n"];

fn typed_block() -> impl Strategy<Value = TypedBlock> {
    let word = prop::sample::select(vec![
        "-n",
        "-n 20",
        "-l",
        "-r",
        "word",
        ":var a=1",
        ":var b=2",
        ":results output",
        ":exports both",
        ":tangle",
    ]);
    (
        prop::collection::vec(word, 0..=4),
        prop::sample::select(vec!["#+BEGIN_SRC", "#+begin_src", "#+Begin_Src"]),
        prop::sample::select(vec![" ", "  ", "\t"]),
        prop::sample::select(vec!["", " ", " \t"]),
        any::<bool>(),
        prop::bool::weighted(0.2),
        any::<bool>(),
        prop_oneof![
            2 => Just(None),
            1 => Just(Some("")),
            1 => Just(Some(":id")),
            1 => Just(Some(":var")),
        ],
        prop::option::weighted(0.4, prop::sample::select(EMPTY_BODIES.to_vec())),
    )
        .prop_map(
            |(words, begin, space, end, results, header, has_id, language, body)| TypedBlock {
                words,
                begin,
                space,
                end,
                results,
                header,
                has_id,
                language,
                body,
            },
        )
        .boxed()
}

impl TypedBlock {
    /// The first line that the renderer wrote, as the person types it.
    fn first_line(&self, written: &str) -> String {
        let (before, after) = written.split_once(" :id ").expect("an id");
        let language = before.strip_prefix("#+BEGIN_SRC ").expect("a language");
        let (id, values) = after.split_once(' ').unwrap_or((after, ""));
        let id = format!(":id {id}");
        let mut all = vec![self.begin];
        all.extend(Some(self.language.unwrap_or(language)).filter(|word| !word.is_empty()));
        all.extend(&self.words);
        all.extend(self.has_id.then_some(id.as_str()));
        all.extend(Some(values).filter(|values| !values.is_empty()));
        all.join(self.space) + self.end
    }
}

/// A line of arguments above a code block.
const HEADER: &str = "#+HEADER: :var c=3";

fn is_first_line(line: &str) -> bool {
    line.to_ascii_lowercase().starts_with("#+begin_src") && line.contains(":id ")
}

/// The last line of the code block. Org wants the letters of `src` as in the
/// first line.
fn end_line(first: &str) -> String {
    let name = &first["#+begin_".len()..][.."src".len()];
    format!("#+END_{name}")
}

/// Whether org reads an id in this first line.
fn reads_an_id(first: &str) -> bool {
    let file = FileKey::parse("line.org").unwrap();
    let read = OrgFormat::default().parse(&file, &format!("{first}\n{}\n", end_line(first)));
    let read = read.expect("a code block");
    let line = read
        .blocks
        .iter()
        .find(|line| is_source(line))
        .expect("a code block");
    !read.without_id.contains(&line.block.id)
}

/// The text with its code blocks as typed, and the first line of each.
fn with_typed_blocks(written: &str, typed: &[TypedBlock]) -> (String, Vec<(String, bool)>) {
    let mut firsts: Vec<(String, bool)> = Vec::new();
    let mut text = String::new();
    let mut is_left_out = false;
    for line in written.lines() {
        if is_left_out && line != "#+END_SRC" {
            continue;
        }
        is_left_out = false;
        if is_first_line(line) {
            let how = &typed[firsts.len() % typed.len()];
            if how.header {
                text += HEADER;
                text += "\n";
            }
            firsts.push((how.first_line(line), how.has_id));
            text += firsts.last().expect("it was just pushed").0.as_str();
            if let Some(body) = how.body {
                is_left_out = true;
                text += "\n";
                text += body;
                continue;
            }
        } else if line == "#+END_SRC" {
            text += end_line(&firsts.last().expect("its first line").0).as_str();
        } else {
            text += line;
        }
        text += "\n";
        if line == "#+END_SRC" && typed[(firsts.len() - 1) % typed.len()].results {
            text += "\n#+RESULTS:\n: 1\n";
        }
    }
    (text, firsts)
}

/// What happens to the code blocks of each line, in a file or in Holon.
#[derive(Debug, Clone, PartialEq)]
enum Act {
    Nothing,
    /// `None` is a block added in Holon, which has no line of a person.
    AddedAbove(Option<TypedBlock>),
    FirstDeleted,
    LastMovedAbove,
}

fn is_source(line: &StoredBlock) -> bool {
    line.block.content_type == ContentType::Source
}

/// A code block that a person types into the file, with the line breaks of that
/// file, as the store gets it: its id does not come from its place.
fn block_from_a_file(typed: &TypedBlock, id: &EntityUri, crlf: bool) -> (Block, String) {
    let written = format!("#+BEGIN_SRC new :id {}\ncode\n#+END_SRC\n", id.id());
    let (mut text, mut firsts) = with_typed_blocks(&written, std::slice::from_ref(typed));
    if crlf {
        text = text.replace('\n', "\r\n");
    }
    let file = FileKey::parse("added.org").unwrap();
    let read = OrgFormat::default().parse(&file, &text);
    let mut lines = read.expect("a code block").blocks.into_iter();
    let mut block = lines.find(is_source).expect("a code block").block;
    block.id = id.clone();
    (block, firsts.remove(0).0)
}

/// The blocks after the act, and the typed first line of each block that a
/// person added.
fn after_the_act(
    act: &Act,
    blocks: &[StoredBlock],
    crlf: bool,
) -> (Vec<StoredBlock>, Vec<(EntityUri, String)>) {
    let mut typed_lines = Vec::new();
    let is_one_run = |a: &StoredBlock, b: &StoredBlock| {
        is_source(a) && is_source(b) && a.block.parent_id == b.block.parent_id
    };
    let mut out = Vec::new();
    for run in blocks.chunk_by(is_one_run) {
        let mut run = run.to_vec();
        if is_source(&run[0]) {
            match act {
                Act::Nothing => {}
                Act::AddedAbove(typed) => {
                    let mut added = run[0].clone();
                    let id = EntityUri::block(&format!("added-{}", out.len()));
                    let mut content = added.block.content;
                    let block = match typed {
                        Some(typed) => {
                            let (block, first) = block_from_a_file(typed, &id, crlf);
                            typed_lines.push((id, first));
                            if typed.body.is_some() {
                                content = block.content.clone();
                            }
                            block
                        }
                        None => Block {
                            id,
                            content_type: ContentType::Source,
                            source_language: Some("added".parse().unwrap()),
                            ..Block::default()
                        },
                    };
                    added.block = Block {
                        parent_id: added.block.parent_id,
                        content,
                        ..block
                    };
                    run.insert(0, added);
                }
                Act::FirstDeleted => {
                    run.remove(0);
                }
                Act::LastMovedAbove => run.rotate_right(1),
            }
        }
        out.extend(run);
    }
    (out, typed_lines)
}

/// The number of each code block among those of its line.
fn numbers(blocks: &[StoredBlock]) -> HashMap<EntityUri, usize> {
    let mut in_parent: HashMap<&EntityUri, usize> = HashMap::new();
    let sources = blocks.iter().filter(|line| is_source(line));
    sources
        .map(|StoredBlock { block, .. }| {
            let count = in_parent.entry(&block.parent_id).or_default();
            *count += 1;
            (block.id.clone(), *count - 1)
        })
        .collect()
}

/// A page, what a person typed into its file, and what the store has of it.
#[derive(Debug, Clone)]
struct TypedPage {
    page: Page,
    typed: Vec<TypedBlock>,
    same_code: bool,
    on_the_page: bool,
    crlf: bool,
    lines_have_ids: bool,
    /// The store has the ids of the places, as the older program gave them.
    old_ids: bool,
    /// The block stands below another headline than the one in its id.
    parent_is_gone: bool,
    /// The older program did that, and wrote the line itself: the store still
    /// has the one that it read before.
    line_is_older: bool,
    /// Each block with an id is a copy, which gets an id of its own.
    pasted: bool,
    act: Act,
    changed_in_holon: bool,
}

fn typed_page() -> impl Strategy<Value = TypedPage> {
    let act = prop_oneof![
        1 => Just(Act::Nothing),
        2 => prop::option::weighted(0.7, typed_block()).prop_map(Act::AddedAbove),
        1 => Just(Act::FirstDeleted),
        1 => Just(Act::LastMovedAbove),
    ];
    (
        // Unboxed, the drawn page overflows the stack of a test thread.
        (
            page().boxed(),
            prop::collection::vec(typed_block(), 1..=6),
            act.boxed(),
        ),
        (any::<bool>(), any::<bool>(), prop::bool::weighted(0.1)),
        (any::<bool>(), any::<bool>(), any::<bool>(), any::<bool>()),
        (any::<bool>(), prop::bool::weighted(0.2)),
    )
        .prop_map(
            |(
                (page, typed, act),
                (same_code, on_the_page, crlf),
                (lines_have_ids, old_ids, parent_is_gone, line_is_older),
                (pasted, changed_in_holon),
            )| TypedPage {
                page,
                typed,
                same_code,
                on_the_page,
                crlf,
                lines_have_ids,
                old_ids,
                parent_is_gone,
                line_is_older,
                pasted,
                act,
                changed_in_holon,
            },
        )
}

fn typed_line(words: &[&'static str]) -> TypedBlock {
    TypedBlock {
        words: words.to_vec(),
        begin: "#+begin_src",
        space: " ",
        end: "",
        results: false,
        header: false,
        has_id: false,
        language: None,
        body: None,
    }
}

/// Three code blocks with the ids of their places. Org reads no id at the end
/// of the first two lines.
fn no_line_takes_an_id(act: Act) -> TypedPage {
    let page = Block::new_text(EntityUri::block("page"), EntityUri::no_parent(), "place");
    let line = Block::new_text(EntityUri::block("line"), page.id.clone(), "line");
    let code = (0..3).map(|n| Block {
        id: EntityUri::block(&format!("code-{n}")),
        parent_id: line.id.clone(),
        content: "same code".into(),
        content_type: ContentType::Source,
        source_language: Some("python".parse().unwrap()),
        ..Block::default()
    });
    let lines = std::iter::once(line.clone()).chain(code).collect();
    TypedPage {
        page: Page {
            names: vec!["place".into()],
            blocks: in_order(page, lines),
            typed_links: HashMap::new(),
        },
        typed: vec![
            typed_line(&["-n"]),
            typed_line(&["-r"]),
            typed_line(&["-n", ":var a=1"]),
        ],
        same_code: true,
        on_the_page: false,
        crlf: false,
        lines_have_ids: true,
        old_ids: true,
        parent_is_gone: false,
        line_is_older: false,
        pasted: false,
        act,
        changed_in_holon: false,
    }
}

/// The text of the page ends in a list item, which takes in a code block that
/// stands right below it.
fn code_below_a_list() -> TypedPage {
    let text = "place\nA text.\n0.";
    let page = Block::new_text(EntityUri::block("page"), EntityUri::no_parent(), text);
    let line = Block::new_text(EntityUri::block("line"), page.id.clone(), "line");
    TypedPage {
        page: Page {
            names: vec!["place".into()],
            blocks: in_order(page, vec![line]),
            typed_links: HashMap::new(),
        },
        typed: vec![typed_line(&[])],
        same_code: false,
        on_the_page: true,
        lines_have_ids: false,
        old_ids: false,
        ..no_line_takes_an_id(Act::Nothing)
    }
}

/// How the lines that cannot take their id ended, where the parser mints the id
/// of another block at their place.
#[derive(Debug, Default)]
struct Ends {
    made: Cell<usize>,
    /// The line has no language, so the made one takes no id either.
    stays: Cell<usize>,
    /// The older program wrote the line itself below another headline.
    older: Cell<usize>,
    /// The line was read below another headline than the one in the block's id.
    typed_here: Cell<usize>,
}

/// The kept lines as they were read under the id that the block has now.
fn read_with_the_id_of_the_block(block: &mut Block) {
    let lines = block.properties[org_props::SOURCE_LINES].as_string();
    let mut lines: SourceLines = serde_json::from_str(lines.expect("a text")).expect("lines");
    let (before, after) = lines.written.rsplit_once(" :id ").expect("a made head");
    let after = &after[after.find([' ', '\n']).expect("a line break")..];
    lines.written = format!("{before} :id {}{after}", block.id.id());
    let json = serde_json::to_string(&lines).expect("lines are JSON");
    block.set_property(org_props::SOURCE_LINES, json);
}

/// Assures that a line that a person typed is never written over by a made head
/// because its headline is another one, and that a write takes no word out of
/// the first line of a code block and gives no block the id or the line of
/// another one: the line stays byte for byte, an id that is new or that the
/// place no longer gives stands at its end if org reads it there. A loss names
/// each word that has no place: after a change of the block in Holon, where the
/// older program minted the id below another headline and wrote the line
/// itself, and where the line takes no id and its place gives the one of
/// another block.
#[test]
fn the_first_line_of_a_typed_code_block_stays_or_a_loss_names_its_words() {
    let bodies = std::iter::once(None).chain(EMPTY_BODIES.map(Some));
    let added = bodies.map(|body| {
        Act::AddedAbove(Some(TypedBlock {
            body,
            ..typed_line(&["-n"])
        }))
    });
    for act in added.chain([Act::AddedAbove(None), Act::LastMovedAbove]) {
        for crlf in [false, true] {
            let ends = Ends::default();
            let case = TypedPage {
                crlf,
                ..no_line_takes_an_id(act.clone())
            };
            first_lines_stay(&case, &ends).unwrap_or_else(|e| panic!("{e}\n{case:?}"));
            assert!(ends.made.get() > 0, "{case:?}");
        }
    }
    let no_language = TypedBlock {
        language: Some(""),
        ..typed_line(&[])
    };
    for act in [
        Act::AddedAbove(Some(no_language.clone())),
        Act::LastMovedAbove,
        Act::FirstDeleted,
    ] {
        let (case, ends) = (
            TypedPage {
                typed: vec![typed_line(&[]), typed_line(&[]), no_language.clone()],
                ..no_line_takes_an_id(act)
            },
            Ends::default(),
        );
        first_lines_stay(&case, &ends).unwrap_or_else(|e| panic!("{e}\n{case:?}"));
        assert!(ends.stays.get() > 0, "{case:?}");
    }
    let ends = Ends::default();
    let below_another_headline = |line_is_older| TypedPage {
        parent_is_gone: true,
        line_is_older,
        ..no_line_takes_an_id(Act::Nothing)
    };
    for case in [
        code_below_a_list(),
        below_another_headline(false),
        below_another_headline(true),
    ] {
        first_lines_stay(&case, &ends).unwrap_or_else(|e| panic!("{e}\n{case:?}"));
    }
    let ends = Ends::default();
    let cases = std::env::var("PROPTEST_CASES");
    let cases = cases.map_or(128, |n| n.parse().expect("a number of cases"));
    proptest!(ProptestConfig::with_cases(cases), |(case in typed_page())| {
        first_lines_stay(&case, &ends)?;
    });
    println!("lines at the place of another block: {ends:?}");
    for count in [&ends.made, &ends.older, &ends.typed_here] {
        assert!(count.get() > 0, "no drawn page has such a line: {ends:?}");
    }
}

fn first_lines_stay(case: &TypedPage, ends: &Ends) -> Result<(), TestCaseError> {
    let TypedPage {
        page,
        typed,
        act,
        same_code,
        on_the_page,
        crlf,
        lines_have_ids,
        old_ids,
        parent_is_gone,
        line_is_older,
        pasted,
        changed_in_holon,
    } = case.clone();
    let format = OrgFormat::default();
    let file = FileKey::parse("a.org").unwrap();
    let mut blocks = page.blocks.clone();
    if on_the_page {
        let mut lines = blocks.into_iter().map(|line| line.block);
        let page = lines.next().expect("the page");
        let code = Block {
            id: EntityUri::block("on-the-page"),
            parent_id: page.id.clone(),
            content: "code".into(),
            content_type: ContentType::Source,
            source_language: Some("sh".parse().unwrap()),
            ..Block::default()
        };
        blocks = in_order(page, std::iter::once(code).chain(lines).collect());
    }
    for line in blocks
        .iter_mut()
        .filter(|line| same_code && is_source(line))
    {
        line.block.content = "same code".into();
    }
    let written = format
        .render(&file, &blocks)
        .expect("a page that org can write")
        .text;
    let (mut text, firsts) = with_typed_blocks(&written, &typed);
    if !lines_have_ids {
        for line in &blocks {
            let drawer = format!(":PROPERTIES:\n:ID: {}\n:END:\n", line.block.id.id());
            text = text.replace(&drawer, "");
        }
    }

    if crlf {
        text = text.replace('\n', "\r\n");
    }
    let read = format.parse(&file, &text).expect("the typed text");
    let (without_id, mut read) = (read.without_id, read.blocks);
    let before = numbers(&read);
    prop_assert_eq!(
        before.len(),
        firsts.len(),
        "a code block is not read: {}",
        text
    );
    // By the id: the first line, and the number of the place that gives the id.
    let mut known: HashMap<EntityUri, (String, Option<usize>)> = HashMap::new();
    let mut made_ones: Vec<EntityUri> = Vec::new();
    let mut without_place: HashSet<EntityUri> = HashSet::new();
    let sources = read.iter_mut().filter(|line| is_source(line));
    for (n, (StoredBlock { block, .. }, (first, has_id))) in sources.zip(firsts).enumerate() {
        let nth = before[&block.id];
        let is_read = !without_id.contains(&block.id);
        prop_assert!(has_id || !is_read);
        let names_one = first.split_whitespace().any(|word| word == ":id");
        let has_place = !names_one && reads_an_id(&format!("{first} :id x"));
        if !is_read {
            // The id of a parse is none of the store.
            block.id = match old_ids {
                true => EntityUri::block(&format!("{}::src::{nth}", block.parent_id.id())),
                false => EntityUri::block(&format!("typed-{n}")),
            };
        }
        // Org reads the id of a made line only after a language.
        let has_language = block
            .source_language
            .as_ref()
            .is_some_and(|l| !l.to_string().is_empty());
        let is_gone = !is_read && old_ids && parent_is_gone;
        let is_made = is_gone && line_is_older && has_language;
        if is_gone && (is_made || !line_is_older) {
            block.id = EntityUri::block(&format!("gone-{n}::src::{nth}"));
        }
        let is_typed_here = is_gone && !line_is_older;
        if is_made {
            made_ones.push(block.id.clone());
            read_with_the_id_of_the_block(block);
            ends.older.set(ends.older.get() + 1);
        } else if is_typed_here {
            ends.typed_here.set(ends.typed_here.get() + 1);
        }
        let known_line = if is_made || (!is_read && !has_place) {
            (first, None)
        } else if is_read && pasted {
            let id = EntityUri::block(&format!("pasted-{n}"));
            let (begin, rest) = first.split_at(first.rfind(":id ").expect("it has an id"));
            let line = format!("{begin}{}", rest.replacen(block.id.id(), id.id(), 1));
            block.id = id;
            (line, None)
        } else if !is_read && old_ids && !is_typed_here {
            (first, Some(nth))
        } else if !is_read {
            (format!("{first} :id {}", block.id.id()), None)
        } else {
            (first, None)
        };
        if !is_read && !has_place {
            without_place.insert(block.id.clone());
        }
        known.insert(block.id.clone(), known_line);
        if changed_in_holon {
            block.source_language = Some("other".parse().unwrap());
        }
    }

    let (now, added) = after_the_act(&act, &read, crlf);
    for (id, first) in added {
        let names_one = first.split_whitespace().any(|word| word == ":id");
        let line = if reads_an_id(&first) {
            first
        } else if !names_one && reads_an_id(&format!("{first} :id x")) {
            format!("{first} :id {}", id.id())
        } else {
            without_place.insert(id.clone());
            first
        };
        known.insert(id, (line, None));
    }
    let numbers = numbers(&now);
    // Without an id in the line, the parser gives the block the one of another.
    let ids: HashSet<&EntityUri> = now.iter().map(|line| &line.block.id).collect();
    for StoredBlock { block, .. } in now
        .iter()
        .filter(|line| without_place.contains(&line.block.id))
    {
        let here = format!("{}::src::{}", block.parent_id.id(), numbers[&block.id]);
        let here = EntityUri::block(&here);
        if here == block.id || !ids.contains(&here) {
            continue;
        }
        let language = block
            .source_language
            .as_ref()
            .map_or(String::new(), |l| l.to_string());
        if !reads_an_id(&format!("#+BEGIN_SRC {language} :id x")) {
            ends.stays.set(ends.stays.get() + 1);
        } else if !made_ones.contains(&block.id) {
            made_ones.push(block.id.clone());
            ends.made.set(ends.made.get() + 1);
        }
    }
    let mut without_lines = now.clone();
    for line in &mut without_lines {
        line.block.properties.remove(org_props::SOURCE_LINES);
    }
    let after = format.render(&file, &now);
    let made = format.render(&file, &without_lines);
    let after = after.expect("a page that was read");
    let made = made.expect("a page that was read").text;
    let want = now
        .iter()
        .filter(|line| is_source(line))
        .filter_map(|line| {
            let id = &line.block.id;
            let (first, place) = known.get(id)?;
            Some((
                id,
                match place {
                    Some(nth) if numbers[id] != *nth => format!("{first} :id {}", id.id()),
                    _ => first.clone(),
                },
            ))
        });
    let want: Vec<(&EntityUri, String)> = want.collect();
    let is_begin = |line: &&str| {
        line.to_ascii_lowercase().starts_with("#+begin_src")
            && !line.starts_with("#+BEGIN_SRC added :id added-")
    };
    // The written text says the same, and a second write changes nothing.
    let second = format
        .parse(&file, &after.text)
        .expect("the text that was just written");
    let mut lines = second.blocks;
    prop_assert_eq!(lines.len(), now.len(), "{}", after.text);
    for (line, stored) in lines
        .iter_mut()
        .zip(&now)
        .filter(|(line, _)| is_source(line))
    {
        if second.without_id.contains(&line.block.id) {
            let has_no_id =
                |(first, place): &(String, Option<usize>)| place.is_some() || !reads_an_id(first);
            let id = &stored.block.id;
            prop_assert!(
                known.get(id).is_some_and(has_no_id),
                "{} is gone: {}",
                id,
                after.text
            );
            line.block.id = id.clone();
        }
        prop_assert_eq!(&line.block.id, &stored.block.id, "{}", after.text);
        let mut changed = changed(&stored.block, &line.block);
        // The line that the writer puts into an empty block ends with CR LF.
        let is_the_empty_line = stored.block.content.is_empty() && line.block.content == "\r";
        if crlf && is_the_empty_line {
            changed.remove("content");
        }
        prop_assert!(
            changed.is_empty(),
            "{:?} of {:?}\n{}",
            changed,
            line.block,
            after.text
        );
    }
    let again = format
        .render(&file, &lines)
        .expect("a page that was read")
        .text;
    prop_assert_eq!(&again, &after.text);

    if act == Act::Nothing {
        let held = after.text.lines().filter(|line| *line == HEADER).count();
        let told = after
            .losses
            .iter()
            .filter(|loss| loss.value.contains(HEADER))
            .count();
        let typed = text.lines().filter(|line| *line == HEADER).count();
        prop_assert_eq!(held + told, typed, "{}\n{}", text, after.text);
    }
    let made: Vec<&str> = made.lines().filter(is_begin).collect();
    prop_assert_eq!(made.len(), want.len());
    let got: Vec<&str> = after.text.lines().filter(is_begin).collect();
    prop_assert_eq!(got.len(), want.len(), "{}\n{}", text, after.text);
    for ((got, made), (id, want)) in got.into_iter().zip(made).zip(&want) {
        if made_ones.contains(id) {
            prop_assert_eq!(got, made);
        } else if !changed_in_holon {
            prop_assert_eq!(got, want);
            continue;
        }
        let told = after.losses.iter().filter(|loss| loss.block == **id);
        let told: Vec<&str> = told
            .flat_map(|loss| loss.value.split_whitespace())
            .collect();
        let held: Vec<&str> = got.split_whitespace().collect();
        for word in want.split_whitespace().skip(2) {
            prop_assert!(
                held.contains(&word) || told.contains(&word),
                "{:?} of {:?} is gone from {:?}, told {:?}",
                word,
                want,
                got,
                told
            );
        }
    }
    Ok(())
}

/// Example: the extension is the whole input.
#[test]
fn a_file_of_another_format_is_neither_read_nor_written() {
    let format = OrgFormat::default();
    for (path, is_org) in [
        ("a.org", true),
        ("b/A.ORG", true),
        ("a.md", false),
        ("a.cook", false),
        ("a.png", false),
        ("org", false),
    ] {
        let file = FileKey::parse(path).unwrap();
        assert_eq!(format.writes(&file), is_org, "{path}");
        let read = format.parse(&file, "* a\n:PROPERTIES:\n:ID: a\n:END:\n");
        assert_eq!(read.is_ok(), is_org, "{path}");
    }
}
