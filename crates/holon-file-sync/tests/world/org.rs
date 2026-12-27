//! The org format of the world.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use holon_api::BlockWriteField;
use holon_api::ContentType;
use holon_api::EntityRef;
use holon_api::EntityUri;
use holon_api::InlineMark;
use holon_api::MarkSpan;
use holon_api::Rendered;
use holon_api::Value;
use holon_api::block::Block;
use holon_api::link_parser::LinkTargetClassifier;
use holon_file_sync::format::Follows;
use holon_file_sync::format::Format;
use holon_file_sync::format::FormatVersion;
use holon_file_sync::format::Parsed;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::LineId;
use holon_file_sync::types::PageId;
use holon_file_sync::types::Reason;
use holon_file_sync::types::TextHash;
use holon_org_format::OrgRenderer;
use holon_org_format::org_props;
use holon_org_format::parse_org_lines;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use super::files::fields::Headline;
use super::files::fields::is_planning;
use super::files::fields::with_fields;
use super::format::BROKEN;
use super::format::IMAGE;
use super::format::Outline;
use super::format::OutlineFormat;
use super::format::OutlineLine;
use super::format::SECOND;
use super::format::SHOWN;
use super::format::SOURCE;
use super::format::TOP;
use super::format::TYPED_NAME;
use super::format::WAS_TITLE;
use super::format::has_title_line;
use super::format::is_block_text;
use super::format::read_outline;
use super::format::root;
use super::format::shows_id;
use super::format::use_org;
use super::format::write_outline;

const VAULT: &str = "/vault";

/// The real org parser and renderer behind the port of the core.
pub struct OrgFormat;

fn disk_path(file: &FileKey) -> std::path::PathBuf {
    Path::new(VAULT).join(file.as_str())
}

fn reason(error: impl std::fmt::Display) -> Reason {
    Reason(format!("{error:#}"))
}

/// The block without what tells only its place, its id or the moment of the
/// parse.
fn without_position(mut block: Block) -> Block {
    for key in [org_props::LEVEL, org_props::SEQUENCE, "ID"] {
        block.properties.remove(key);
    }
    block.created_at = 0;
    block.updated_at = 0;
    block
}

impl Format for OrgFormat {
    fn version(&self) -> FormatVersion {
        FormatVersion("org-1".into())
    }

    fn writes(&self, _: &FileKey) -> bool {
        true
    }

    fn parse(&self, file: &FileKey, text: &str) -> Result<Parsed, Reason> {
        if text.contains(BROKEN) {
            return Err(Reason("a broken line".into()));
        }
        let read = parse_org_lines(
            &disk_path(file),
            text,
            &root(),
            Path::new(VAULT),
            &LinkTargetClassifier::default(),
        )
        .map_err(reason)?;
        let page_id = read.document.id.clone();
        let mut without_id = BTreeSet::new();
        if page_id.is_file() {
            without_id.insert(page_id.clone());
        }
        // The first line of the page text is its name, which comes from the
        // path. The declared title is the property `title`.
        let mut page = read.document;
        let name = Path::new(file.as_str())
            .file_stem()
            .and_then(|name| name.to_str())
            .ok_or_else(|| Reason(format!("{file:?} has no name")))?;
        page.content = match page.content.split_once('\n') {
            Some((_, text)) => format!("{name}\n{text}"),
            None => name.to_string(),
        };
        let tag = blake_tag(file.as_str());
        // The last block seen at each depth.
        let mut parents = vec![page_id.clone()];
        let mut last_child: BTreeMap<EntityUri, EntityUri> = BTreeMap::new();
        let mut seconds = BTreeMap::new();
        let mut written = BTreeSet::from([page_id.clone()]);
        let mut blocks = vec![StoredBlock {
            block: without_position(page),
            place: Place {
                parent: root(),
                after: None,
            },
        }];
        for (n, line) in read.lines.into_iter().enumerate() {
            let mut block = line.block;
            if !line.has_id || !written.insert(block.id.clone()) {
                let id = EntityUri::block(&format!("f{tag}-{n}-{}", blake_tag(&block.content)));
                let in_text = std::mem::replace(&mut block.id, id.clone());
                if line.has_id {
                    seconds.insert(id, in_text);
                } else {
                    without_id.insert(id);
                }
            }
            parents.truncate(line.depth);
            let parent = parents[line.depth - 1].clone();
            parents.push(block.id.clone());
            // It names the id of the parent, which each parse makes anew. The
            // renderer writes these lines only below that id.
            if without_id.contains(&block.id) && without_id.contains(&parent) && parent != page_id {
                block.properties.remove(org_props::SOURCE_LINES);
            }
            block.parent_id = parent.clone();
            let after = last_child.insert(parent.clone(), block.id.clone());
            blocks.push(StoredBlock {
                block: without_position(block),
                place: Place { parent, after },
            });
        }
        Ok(Parsed {
            page: (!page_id.is_file()).then_some(page_id),
            blocks,
            without_id,
            seconds,
        })
    }

    fn render(&self, file: &FileKey, blocks: &[StoredBlock]) -> Result<Rendered, Reason> {
        let (page, lines) = blocks
            .split_first()
            .ok_or_else(|| Reason("render without a page".into()))?;
        let lines: Vec<Block> = lines.iter().map(|l| l.block.clone()).collect();
        OrgRenderer::render_document(&page.block, &lines, &disk_path(file), &page.block.id)
            .map_err(reason)
    }

    fn ids_in(&self, text: &str) -> BTreeSet<LineId> {
        let keys = [ID_LINE, ":ID: ", SOURCE_ID];
        text.lines()
            .filter_map(|l| keys.iter().find_map(|key| l.strip_prefix(*key)))
            .filter(|id| !id.is_empty())
            .map(EntityUri::block)
            .collect()
    }

    fn follows(&self, _: &FileKey, text: &str) -> Follows {
        Follows {
            rows: text.contains("\n:p: "),
            images: false,
        }
    }

    fn is_layout(&self, property: &str) -> bool {
        org_props::PARSER_CARRIERS.contains(&property)
    }

    fn page_file(&self, titles: &[&str]) -> Result<FileKey, Reason> {
        // The world gives a page the same path in both formats.
        OutlineFormat.page_file(titles)
    }

    fn collision_key(&self, file: &FileKey) -> String {
        holon_api::caseless_fold(file.as_str())
    }

    fn shipped(&self, _: &PageId) -> Option<Arc<str>> {
        None
    }
}

fn blake_tag(text: &str) -> String {
    TextHash::of(text).0[..6]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// An org file as the test reads it. `todo` is the value of its `#+TODO:`
/// line.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OrgFile {
    pub outline: Outline,
    pub todo: Option<String>,
    /// The lines of [`HEAD_LINES`] before the first headline.
    pub head: Vec<String>,
}

const ID_LINE: &str = "#+ID: ";
const TITLE_LINE: &str = "#+TITLE: ";
const TODO_LINE: &str = "#+TODO: ";
/// The keywords of a file without a `#+TODO:` line.
const DEFAULT_TODO: &str = "TODO DOING LATER NOW ? | DONE CANCELLED CLOSED";
/// A header line that means nothing to Holon, and a text among the header
/// lines.
const HEAD_LINES: [&str; 2] = ["#+DESCRIPTION: d", "between the header lines"];
/// The first line of a source block, and the same with an id.
const SOURCE_LINE: &str = "#+BEGIN_SRC python";
const SOURCE_ID: &str = "#+BEGIN_SRC python :id ";
const SOURCE_END: &str = "#+END_SRC";
/// This keyword is one only before a text; alone it is the text.
const LONE_TEXT: &str = "?";

/// The small reader of the test, with no code of the parser of Holon. A text
/// that [`write_org_file`] does not write is an error, but the drawer may have
/// its two lines in the other order.
pub fn read_org_file(text: &str) -> Result<OrgFile, String> {
    let mut file = OrgFile::default();
    let text = match text.strip_prefix(":PROPERTIES:\n") {
        Some(rest) => {
            let (drawer, rest) = rest.split_once(":END:\n").ok_or("a drawer without :END:")?;
            for raw in drawer.lines() {
                let (slot, value) = match raw.split_once(": ") {
                    Some((":p", value)) => (&mut file.outline.shown, value),
                    Some((":q", value)) => (&mut file.outline.second, value),
                    _ => return Err(format!("{raw:?} is no property of the page")),
                };
                if slot.replace(value.to_string()).is_some() {
                    return Err(format!("{raw:?} stands two times"));
                }
            }
            rest
        }
        None => text,
    };
    let headline = text.lines().position(|l| l.starts_with('*'));
    // The renderer sets a blank line in front of the top text.
    let is_blank = |(n, l): &(usize, &str)| l.is_empty() && headline.is_none_or(|first| *n < first);
    let numbered = text.lines().enumerate().filter(|l| !is_blank(l));
    let (head, lines): (Vec<_>, Vec<_>) = numbered.partition(|(n, l)| {
        headline.is_none_or(|first| *n < first) && (HEAD_LINES.contains(l) || l.starts_with(TOP))
    });
    let (top, head): (Vec<_>, Vec<_>) = head.into_iter().partition(|(_, l)| l.starts_with(TOP));
    let top: Vec<&str> = top.into_iter().map(|(_, l)| l).collect();
    let is_twice = top.iter().collect::<BTreeSet<_>>().len() < top.len();
    if planted_faults::fault!(
        "holon-file-sync::judge-two-top-texts-are-no-outline",
        is_twice,
        top.len() > 1
    ) {
        return Err(format!("top texts: {top:?}"));
    }
    file.outline.top = (!top.is_empty()).then(|| top.join("\n"));
    file.head = head.into_iter().map(|(_, l)| l.to_string()).collect();
    let mut lines = lines.into_iter().peekable();
    // The head lines stand in any order, each one time.
    let is_head = |l: &str| {
        [ID_LINE, TITLE_LINE, TODO_LINE]
            .iter()
            .any(|k| l.starts_with(k))
    };
    while let Some((n, raw)) = lines.next_if(|(_, l)| is_head(l)) {
        let (slot, key) = match raw {
            _ if raw.starts_with(ID_LINE) => (&mut file.outline.page, ID_LINE),
            _ if raw.starts_with(TITLE_LINE) => (&mut file.outline.title, TITLE_LINE),
            _ => (&mut file.todo, TODO_LINE),
        };
        if slot.replace(raw[key.len()..].to_string()).is_some() {
            return Err(format!("line {n}: {raw:?} stands two times"));
        }
    }
    keywords(file.todo.as_deref())?;
    // The depth of what stands below the last headline.
    let mut deepest = 0;
    while let Some((n, raw)) = lines.next() {
        let id = raw.strip_prefix(SOURCE_ID).map(str::to_string);
        let text = if id.is_some() || raw == SOURCE_LINE {
            let mut body = Vec::new();
            loop {
                match lines.next().ok_or("a source block without an end")? {
                    (_, SOURCE_END) => break,
                    (_, more) => body.push(more),
                }
            }
            Some(format!("{SOURCE}{}", body.join("\n")))
        } else {
            (raw.starts_with(IMAGE) && raw.ends_with("]]")).then(|| raw.to_string())
        };
        if let Some(text) = text {
            file.outline.lines.push(OutlineLine {
                depth: deepest,
                text,
                shown: None,
                id,
                outside: BTreeMap::new(),
            });
            continue;
        }
        let text = raw.trim_start_matches('*');
        let stars = raw.len() - text.len();
        let text = text
            .strip_prefix(' ')
            .map(|t| t.strip_suffix(' ').unwrap_or(t))
            .filter(|t| stars > 0 && t.trim() == *t)
            .ok_or_else(|| format!("line {n}: {raw:?} is no headline"))?;
        let mut line = OutlineLine {
            depth: stars - 1,
            text: text.to_string(),
            shown: None,
            id: None,
            outside: BTreeMap::new(),
        };
        if let Some((_, planning)) = lines.next_if(|(_, l)| is_planning(l)) {
            line.text = format!("{}\n{planning}", line.text);
        }
        if lines.next_if(|(_, l)| *l == ":PROPERTIES:").is_some() {
            loop {
                let (n, raw) = lines.next().ok_or("a drawer without :END:")?;
                if let Some(title) = raw.strip_prefix(":title: ") {
                    line.outside.insert(WAS_TITLE.into(), title.into());
                    continue;
                }
                let slot = match raw {
                    ":END:" => break,
                    _ if raw.starts_with(":ID: ") => &mut line.id,
                    _ if raw.starts_with(":p: ") => &mut line.shown,
                    _ => return Err(format!("line {n}: {raw:?} is no property of the test")),
                };
                let value = raw.split_once(": ").unwrap().1;
                if slot.replace(value.to_string()).is_some() {
                    return Err(format!("line {n}: {raw:?} stands two times"));
                }
            }
        }
        // The words of the test below a headline are its second text.
        while let Some((_, more)) = lines.next_if(|(_, l)| l.starts_with('w')) {
            line.text = format!("{}\n{more}", line.text);
        }
        if line.text.contains('\n') || line.text.ends_with(':') {
            line.text = Headline::read(&line.text).write();
        }
        if line.depth > deepest {
            return Err(format!("line {n}: {raw:?} is two levels below its parent"));
        }
        deepest = line.depth + 1;
        file.outline.lines.push(line);
    }
    Ok(file)
}

pub fn write_org_file(file: &OrgFile) -> String {
    let mut out = String::new();
    let drawer: String = [(SHOWN, &file.outline.shown), (SECOND, &file.outline.second)]
        .into_iter()
        .filter_map(|(key, value)| Some(format!(":{key}: {}\n", value.as_ref()?)))
        .collect();
    if !drawer.is_empty() {
        out.push_str(&format!(":PROPERTIES:\n{drawer}:END:\n"));
    }
    let mut head = |key: &str, value: &Option<String>| {
        if let Some(value) = value {
            out.push_str(&format!("{key}{value}\n"));
        }
    };
    head(ID_LINE, &file.outline.page);
    head(TITLE_LINE, &file.outline.title);
    head(TODO_LINE, &file.todo);
    for line in file.head.iter().chain(&file.outline.top) {
        out.push_str(&format!("{line}\n"));
    }
    let known = keywords(file.todo.as_deref()).expect("a todo line of the test");
    let mut deepest = 0;
    for line in &file.outline.lines {
        if is_block_text(&line.text) {
            assert_eq!(
                line.depth, deepest,
                "org has {line:?} below the last headline"
            );
            assert!(line.shown.is_none() && line.outside.is_empty(), "{line:?}");
            match line.text.strip_prefix(SOURCE) {
                Some(body) => {
                    let id = line.id.iter().map(|id| format!(" :id {id}"));
                    let id: String = id.collect();
                    out.push_str(&format!("{SOURCE_LINE}{id}\n{body}\n{SOURCE_END}\n"));
                }
                None => {
                    assert!(line.id.is_none(), "an image has no id: {line:?}");
                    out.push_str(&format!("{}\n", line.text));
                }
            }
            continue;
        }
        deepest = line.depth + 1;
        // The renderer writes a blank after a keyword without a text.
        let end = if line.text != LONE_TEXT && known.iter().any(|(k, _)| *k == line.text) {
            " "
        } else {
            ""
        };
        let outside: String = line
            .outside
            .iter()
            .filter(|(name, _)| *name != WAS_TITLE)
            .map(|(name, value)| format!("{TYPED_NAME}{name}={value}"))
            .collect();
        let mut parts = line.text.split('\n').peekable();
        let headline = parts.next().expect("a first line");
        out.push_str(&format!(
            "{} {headline}{outside}{end}\n",
            "*".repeat(line.depth + 1),
        ));
        if let Some(planning) = parts.next_if(|l| is_planning(l)) {
            out.push_str(&format!("{planning}\n"));
        }
        let second: String = parts.map(|l| format!("{l}\n")).collect();
        let title = line.outside.get(WAS_TITLE);
        let (id, shown) = (line.id.as_ref(), line.shown.as_ref());
        if id.is_none() && shown.is_none() && title.is_none() {
            out.push_str(&second);
            continue;
        }
        out.push_str(":PROPERTIES:\n");
        for (key, value) in [("ID", id), (SHOWN, shown), (WAS_TITLE, title)] {
            if let Some(value) = value {
                out.push_str(&format!(":{key}: {value}\n"));
            }
        }
        out.push_str(&format!(":END:\n{second}"));
    }
    out
}

/// The lines of an org text. Its `#+TODO:` line is only in [`read_org_file`].
pub fn read_org(text: &str) -> Result<Outline, String> {
    read_org_file(text).map(|file| file.outline)
}

pub fn write_org(outline: &Outline) -> String {
    write_org_file(&OrgFile {
        outline: outline.clone(),
        ..OrgFile::default()
    })
}

/// The page of the drawn world: its `#+TODO:` line names the default keywords,
/// so all other rules stay.
pub fn write_org_with_todo(outline: &Outline) -> String {
    write_org_file(&OrgFile {
        outline: outline.clone(),
        todo: Some(DEFAULT_TODO.into()),
        ..OrgFile::default()
    })
}

/// The value of the `#+TODO:` line in the header, also of a text that is cut
/// later.
pub fn todo_line(text: &str) -> Option<&str> {
    let mut header = text.lines().take_while(|line| !line.starts_with('*'));
    header.find_map(|line| line.strip_prefix(TODO_LINE))
}

/// Only a program takes the `#+TODO:` line of the page away: `gone` says that
/// its last save had no such line. A file that has the line again ends that.
pub fn check_todo_stays(text: &str, gone: &mut bool) -> Result<(), String> {
    match todo_line(text) {
        Some(DEFAULT_TODO) => {
            *gone = false;
            Ok(())
        }
        None if *gone => Ok(()),
        todo => Err(format!(
            "the #+TODO: line of the page is now {todo:?}: {text}"
        )),
    }
}

/// `text` with another outline; its `#+TODO:` line stays.
pub fn write_org_over(text: &str, outline: &Outline) -> Result<String, String> {
    Ok(write_org_file(&OrgFile {
        outline: outline.clone(),
        ..read_org_file(text)?
    }))
}

/// The keywords of a file, each with "active" or "done", from the value of its
/// `#+TODO:` line.
pub fn keywords(todo: Option<&str>) -> Result<Vec<(String, &'static str)>, String> {
    let (open, done) = todo
        .unwrap_or(DEFAULT_TODO)
        .split_once(" | ")
        .ok_or_else(|| format!("{todo:?} has no ' | '"))?;
    let all: Vec<_> = open
        .split(' ')
        .map(|k| (k, "active"))
        .chain(done.split(' ').map(|k| (k, "done")))
        .map(|(k, category)| (k.to_string(), category))
        .collect();
    match all
        .iter()
        .find(|(k, _)| k.is_empty() || k.contains(['(', '|']))
    {
        Some((k, _)) => Err(format!("{k:?} is no keyword of the test")),
        None => Ok(all),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    Plain(String),
    Bold(String),
    Link { target: String, label: String },
}

/// A headline text: its keyword, and its pieces with one blank between them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Rich {
    keyword: Option<String>,
    pieces: Vec<Piece>,
}

fn read_rich(raw: &str, keywords: &[(String, &'static str)]) -> Result<Rich, String> {
    let unknown = || format!("{raw:?} has a form that the test does not know");
    let (first, after) = raw.split_once(' ').unwrap_or((raw, ""));
    let keyword = raw != LONE_TEXT && keywords.iter().any(|(k, _)| k == first);
    let mut rest = if keyword { after } else { raw };
    let mut pieces = Vec::new();
    while !rest.is_empty() {
        let (piece, end) = if let Some(bold) = rest.strip_prefix('*') {
            let len = bold.find('*').ok_or_else(unknown)?;
            (Piece::Bold(bold[..len].to_string()), len + 2)
        } else if let Some(link) = rest.strip_prefix("[[") {
            let len = link.find("]]").ok_or_else(unknown)?;
            let (target, label) = link[..len].split_once("][").ok_or_else(unknown)?;
            let piece = Piece::Link {
                target: target.to_string(),
                label: label.to_string(),
            };
            (piece, len + 4)
        } else {
            let len = [" *", " [["]
                .iter()
                .filter_map(|open| rest.find(open))
                .min()
                .unwrap_or(rest.len());
            (Piece::Plain(rest[..len].to_string()), len)
        };
        let shown = match &piece {
            Piece::Plain(text) | Piece::Bold(text) | Piece::Link { label: text, .. } => text,
        };
        // Org reads empty braces as text.
        let words = shown.replace("_{}", "").replace("^{}", "");
        if shown.is_empty()
            || shown.trim() != shown
            || words.contains(|c| "*/_=~+[]<>{}^\\:#".contains(c))
        {
            return Err(unknown());
        }
        pieces.push(piece);
        rest = &rest[end..];
        if !rest.is_empty() {
            rest = rest
                .strip_prefix(' ')
                .filter(|r| !r.is_empty())
                .ok_or_else(unknown)?;
        }
    }
    Ok(Rich {
        keyword: keyword.then(|| first.to_string()),
        pieces,
    })
}

/// The keyword of a headline text with the default keywords, and what follows.
pub fn split_keyword(text: &str) -> (Option<&str>, &str) {
    let (first, after) = text.split_once(' ').unwrap_or((text, ""));
    let known = keywords(None).expect("the default keywords");
    match text != LONE_TEXT && known.iter().any(|(k, _)| k == first) {
        true => (Some(first), after),
        false => (None, text),
    }
}

/// The bold words and the links of a headline text.
pub fn marked(text: &str) -> Vec<String> {
    let known = keywords(None).expect("the default keywords");
    // ALLOW(ok): a text that the user broke has no mark.
    let rich = read_rich(text, &known).ok();
    let pieces = rich.into_iter().flat_map(|rich| rich.pieces);
    pieces
        .filter(|p| !matches!(p, Piece::Plain(_)))
        .map(|p| {
            write_rich(&Rich {
                keyword: None,
                pieces: vec![p],
            })
        })
        .collect()
}

/// The edits that `EditBold` makes in org: the first one that the line has
/// something for.
pub fn mark_ops(other: usize) -> [LineOp; 2] {
    let ops = [
        LineOp::NewBold,
        LineOp::AddLink,
        LineOp::Bold,
        LineOp::Unbold,
        LineOp::Retarget,
    ];
    [ops[other % ops.len()], LineOp::AddLink]
}

/// The edit that `SetTask` makes in org.
pub fn keyword_op(other: usize) -> LineOp {
    match other % 2 {
        0 => LineOp::NextKeyword,
        _ => LineOp::Keyword,
    }
}

fn write_rich(rich: &Rich) -> String {
    let pieces = rich.pieces.iter().map(|piece| match piece {
        Piece::Plain(text) => text.clone(),
        Piece::Bold(text) => format!("*{text}*"),
        Piece::Link { target, label } => format!("[[{target}][{label}]]"),
    });
    rich.keyword
        .iter()
        .cloned()
        .chain(pieces)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The source block or the image with this text, as Holon has it when it was
/// read below `parent` without an id: with the id of its place.
pub fn org_block(parent: &EntityUri, text: &str) -> Block {
    let line = |depth, text: &str, id| OutlineLine {
        depth,
        text: text.to_string(),
        shown: None,
        id,
        outside: BTreeMap::new(),
    };
    let text = write_org(&Outline {
        lines: vec![
            line(0, "w", Some(parent.id().to_string())),
            line(1, text, None),
        ],
        ..Outline::default()
    });
    let read = parse_org_lines(
        &disk_path(&FileKey::parse("page.org").unwrap()),
        &text,
        &root(),
        Path::new(VAULT),
        &LinkTargetClassifier::default(),
    )
    .expect("a block of the test");
    without_position(read.lines.into_iter().nth(1).expect("the block").block)
}

/// The headline text of a store line, as org writes it, with no code of the
/// renderer of Holon. A mark that the test does not know is an error, and also
/// marks that lie over each other or past the end of the text.
pub fn line_as_org(block: &Block) -> Result<String, String> {
    match block.content_type {
        ContentType::Source => return Ok(format!("{SOURCE}{}", block.content)),
        ContentType::Image => return Ok(format!("{IMAGE}{}]]", block.content)),
        ContentType::Text => {}
    }
    let fail = |what: &str| Err(format!("{}: {what}: {block:?}", block.id));
    let content: Vec<char> = block.content.chars().collect();
    let mut marks: Vec<&MarkSpan> = block.marks.iter().flatten().collect();
    marks.sort_by_key(|m| m.start);
    let mut out = String::new();
    let mut at = 0;
    for mark in marks {
        if mark.start < at || mark.end > content.len() || mark.start == mark.end {
            return fail("marks that do not fit the text");
        }
        out.extend(&content[at..mark.start]);
        let inside: String = content[mark.start..mark.end].iter().collect();
        out.push_str(&match &mark.mark {
            InlineMark::Bold => format!("*{inside}*"),
            InlineMark::Link { target, .. } => format!("[[{}][{inside}]]", target_text(target)),
            _ => return fail("a mark that the test does not know"),
        });
        at = mark.end;
    }
    out.extend(&content[at..]);
    let out = match block.properties.get(org_props::TASK_STATE) {
        None => out,
        Some(Value::String(keyword)) if out.is_empty() => keyword.clone(),
        Some(Value::String(keyword)) => format!("{keyword} {out}"),
        Some(_) => return fail("a keyword that is no text"),
    };
    let has_field = [
        org_props::PRIORITY,
        org_props::SCHEDULED,
        org_props::DEADLINE,
    ]
    .iter()
    .any(|key| block.properties.contains_key(*key));
    match has_field || !block.tags.is_empty() {
        true => with_fields(block, out),
        false => Ok(out),
    }
}

fn target_text(target: &EntityRef) -> &str {
    match target {
        EntityRef::External { url } => url,
        EntityRef::Scheme { raw } => raw,
        EntityRef::Name { name } => name,
    }
}

/// The category of each keyword in the store is the one that the `#+TODO:`
/// line of `text` gives it.
pub fn check_categories<'b>(
    text: &str,
    lines: impl IntoIterator<Item = &'b Block>,
) -> Result<(), String> {
    let known = keywords(read_org_file(text)?.todo.as_deref())?;
    for block in lines {
        let get = |key: &str| match block.properties.get(key) {
            Some(Value::String(v)) => Some(v.as_str()),
            _ => None,
        };
        let keyword = get(org_props::TASK_STATE);
        let wanted = keyword.and_then(|k| known.iter().find(|(name, _)| name == k));
        if keyword.is_some() != wanted.is_some()
            || get(org_props::TASK_STATE_CATEGORY) != wanted.map(|(_, category)| *category)
        {
            return Err(format!(
                "{}: {keyword:?} has the wrong category: {block:?}",
                block.id
            ));
        }
    }
    Ok(())
}

pub const TARGETS: [&str; 4] = [
    "https://a.example/1",
    "https://a.example/2",
    "block:l1",
    "Other page",
];

/// Each has other keywords, and `WAIT` is open in one and done in another.
pub const TODO_LINES: [Option<&str>; 4] = [
    None,
    Some("TODO WAIT | DONE GONE"),
    Some("TODO DOING | DONE WAIT"),
    Some("NEXT | DONE"),
];

/// A headline text that the renderer refuses.
pub fn bad_text(word: &str) -> String {
    format!("[#1] {word}")
}

/// An edit inside one line that both persons can make.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineOp {
    WordsInFront,
    WordsBehind,
    /// Another last word; a bold word or a link counts as one.
    LastWord,
    CutLast,
    /// All words go, the keyword stays.
    CutWords,
    /// A new word between the others.
    Middle,
    /// A new text, all of it bold.
    NewBold,
    /// A link with a new label at the end.
    AddLink,
    /// A plain word gets bold.
    Bold,
    Unbold,
    /// A link gets another target.
    Retarget,
    /// Another keyword, or none.
    Keyword,
    /// None, the first open keyword, the first done one, none again.
    NextKeyword,
}

pub const LINE_OPS: [LineOp; 12] = [
    LineOp::WordsInFront,
    LineOp::WordsBehind,
    LineOp::LastWord,
    LineOp::CutLast,
    LineOp::Middle,
    LineOp::NewBold,
    LineOp::AddLink,
    LineOp::Bold,
    LineOp::Unbold,
    LineOp::Retarget,
    LineOp::Keyword,
    LineOp::NextKeyword,
];

/// `None`: the line has nothing for the edit. `word` is used by the two edits
/// that type one.
fn edit_rich(
    rich: &Rich,
    known: &[(String, &'static str)],
    op: LineOp,
    other: usize,
    word: &str,
) -> Option<Rich> {
    let mut new = rich.clone();
    let nth = |wanted: fn(&Piece) -> bool| {
        let all: Vec<usize> = (0..rich.pieces.len())
            .filter(|&i| wanted(&rich.pieces[i]))
            .collect();
        (!all.is_empty()).then(|| all[other % all.len()])
    };
    match op {
        LineOp::WordsInFront => new.pieces.insert(0, Piece::Plain(word.to_string())),
        LineOp::WordsBehind => new.pieces.push(Piece::Plain(word.to_string())),
        LineOp::LastWord | LineOp::CutLast => {
            if let Piece::Plain(text) = new.pieces.pop()?
                && let Some((before, _)) = text.rsplit_once(' ')
            {
                new.pieces.push(Piece::Plain(before.to_string()));
            }
            if op == LineOp::LastWord {
                new.pieces.push(Piece::Plain(word.to_string()));
            } else if new.pieces.is_empty() {
                return None;
            }
        }
        LineOp::CutWords => {
            // A lone `?` would be a word.
            if new.pieces.is_empty() || new.keyword.as_deref() == Some(LONE_TEXT) {
                return None;
            }
            new.pieces.clear();
        }
        LineOp::Middle => {
            let i = rich.pieces.len() / 2;
            let word = Piece::Plain(word.to_string());
            match rich.pieces.get(i) {
                Some(Piece::Plain(text)) => {
                    let words: Vec<_> = text.split(' ').collect();
                    let (before, after) = words.split_at(words.len() / 2);
                    let plain =
                        |words: &[&str]| (!words.is_empty()).then(|| Piece::Plain(words.join(" ")));
                    let parts = [plain(before), Some(word), plain(after)];
                    new.pieces.splice(i..=i, parts.into_iter().flatten());
                }
                _ => new.pieces.insert(i, word),
            }
        }
        LineOp::NewBold => new.pieces = vec![Piece::Bold(word.to_string())],
        LineOp::AddLink => new.pieces.push(Piece::Link {
            target: TARGETS[other % TARGETS.len()].to_string(),
            label: word.to_string(),
        }),
        LineOp::Bold => {
            let i = nth(|p| matches!(p, Piece::Plain(_)))?;
            let Piece::Plain(text) = &rich.pieces[i] else {
                unreachable!()
            };
            let mut words: Vec<Piece> = text
                .split(' ')
                .map(|w| Piece::Plain(w.to_string()))
                .collect();
            let k = other % words.len();
            words[k] = Piece::Bold(text.split(' ').nth(k)?.to_string());
            new.pieces.splice(i..=i, words);
        }
        LineOp::Unbold => {
            let i = nth(|p| matches!(p, Piece::Bold(_)))?;
            let Piece::Bold(text) = &rich.pieces[i] else {
                unreachable!()
            };
            new.pieces[i] = Piece::Plain(text.clone());
        }
        LineOp::Retarget => {
            let i = nth(|p| matches!(p, Piece::Link { .. }))?;
            let Piece::Link { target, .. } = &mut new.pieces[i] else {
                unreachable!()
            };
            let next = TARGETS
                .iter()
                .position(|t| t == target)
                .map_or(0, |k| k + 1);
            *target = TARGETS[next % TARGETS.len()].to_string();
        }
        LineOp::Keyword => {
            new.keyword = known.get(other % (known.len() + 1)).map(|(k, _)| k.clone());
            if new.pieces.is_empty() && new.keyword.as_deref() == Some(LONE_TEXT) {
                return None;
            }
        }
        LineOp::NextKeyword => {
            let first = |of: &str| known.iter().find(|(_, category)| *category == of);
            let is_done = |k: &String| known.contains(&(k.clone(), "done"));
            let next = match &rich.keyword {
                None => first("active"),
                Some(k) if is_done(k) => None,
                Some(_) => first("done"),
            };
            new.keyword = next.map(|(k, _)| k.clone());
        }
    }
    // A lone `?` is text, and it is the keyword as soon as words follow it.
    let question = Piece::Plain(LONE_TEXT.to_string());
    if new.keyword.is_none()
        && new.pieces.len() > 1
        && new.pieces[0] == question
        && known.iter().any(|(k, _)| k == LONE_TEXT)
    {
        new.pieces.remove(0);
        new.keyword = Some(LONE_TEXT.to_string());
    }
    (new != *rich).then_some(new)
}

/// The edit in an editor buffer. `None` as in [`super::editors::edit_text`].
pub fn edit_org_line(
    text: &str,
    op: LineOp,
    at: usize,
    other: usize,
    word: &str,
) -> Option<String> {
    // ALLOW(ok): a buffer that the user broke has no line for the edit.
    let mut file = read_org_file(text).ok()?;
    let known = keywords(file.todo.as_deref()).unwrap();
    let count = file.outline.lines.len();
    let line = file.outline.lines.get_mut(at.checked_rem(count)?)?;
    // ALLOW(ok): the same for a line that the user broke.
    let rich = read_rich(&line.text, &known).ok()?;
    line.text = write_rich(&edit_rich(&rich, &known, op, other, word)?);
    Some(write_org_file(&file))
}

/// Only the `#+TODO:` line of a buffer changes.
pub fn edit_todo_line(text: &str, other: usize) -> Option<String> {
    // ALLOW(ok): a buffer that the user broke stays as it is.
    let mut file = read_org_file(text).ok()?;
    let new = TODO_LINES[other % TODO_LINES.len()].map(str::to_string);
    if new == file.todo {
        return None;
    }
    file.todo = new;
    Some(write_org_file(&file))
}

/// The same edit in Holon: the writes of the fields that it changes. `todo` is
/// the value of the `#+TODO:` line of the page.
pub fn holon_edits_line(
    block: &Block,
    todo: Option<&str>,
    op: LineOp,
    other: usize,
    word: &str,
) -> Result<Option<Vec<BlockWrite>>, String> {
    let known = keywords(todo)?;
    let old = read_rich(&line_as_org(block)?, &known)?;
    let Some(new) = edit_rich(&old, &known, op, other, word) else {
        return Ok(None);
    };
    let write = |field: &str, value: Option<String>| BlockWrite::SetField {
        block: block.id.clone(),
        field: BlockWriteField::parse(field).expect("a field that a user can write"),
        value: value.map(Value::String),
    };
    let mut writes = Vec::new();
    if new.keyword != old.keyword {
        let category = known
            .iter()
            .find(|(k, _)| Some(k) == new.keyword.as_ref())
            .map(|(_, category)| category.to_string());
        writes.push(write(org_props::TASK_STATE, new.keyword));
        writes.push(write(org_props::TASK_STATE_CATEGORY, category));
    }
    if new.pieces != old.pieces {
        let (content, marks) = text_and_marks(&new.pieces);
        let marks = (!marks.is_empty()).then(|| holon_api::marks_to_json(&marks));
        writes.push(write("content", Some(content)));
        writes.push(write("marks", marks));
    }
    Ok(Some(writes))
}

fn text_and_marks(pieces: &[Piece]) -> (String, Vec<MarkSpan>) {
    let mut content = String::new();
    let mut marks = Vec::new();
    for piece in pieces {
        if !content.is_empty() {
            content.push(' ');
        }
        let start = content.chars().count();
        let (text, mark) = match piece {
            Piece::Plain(text) => (text, None),
            Piece::Bold(text) => (text, Some(InlineMark::Bold)),
            Piece::Link { target, label } => {
                let raw = target.clone();
                let target = if raw.starts_with("https:") {
                    EntityRef::External { url: raw }
                } else if raw.contains(':') {
                    EntityRef::Scheme { raw }
                } else {
                    EntityRef::Name { name: raw }
                };
                let mark = InlineMark::Link {
                    target,
                    label: label.clone(),
                };
                (label, Some(mark))
            }
        };
        content.push_str(text);
        let end = content.chars().count();
        marks.extend(mark.map(|mark| MarkSpan::new(start, end, mark)));
    }
    (content, marks)
}

/// A write of a field that the outline world does not have. False: it is
/// another field.
pub fn set_org_field(block: &mut Block, field: &BlockWriteField, value: Option<&Value>) -> bool {
    match (field, value) {
        (BlockWriteField::Marks, None) => block.marks = None,
        (BlockWriteField::Marks, Some(Value::String(json) | Value::Json(json))) => {
            block.marks = Some(holon_api::marks_from_json(json).expect("marks as JSON"));
        }
        (BlockWriteField::TaskState, None) => {
            block.properties.remove(org_props::TASK_STATE);
        }
        (BlockWriteField::TaskState, Some(value)) => {
            block
                .properties
                .insert(org_props::TASK_STATE.into(), value.clone());
        }
        _ => return false,
    }
    true
}

fn piece() -> impl Strategy<Value = LineKind> {
    prop_oneof![
        3 => Just(LineKind::Plain),
        2 => Just(LineKind::Bold),
        2 => (0..TARGETS.len()).prop_map(LineKind::Link),
    ]
}

#[derive(Debug, Clone, Copy)]
enum LineKind {
    Plain,
    Bold,
    Link(usize),
}

/// A drawn org file: page id, title and `#+TODO:` line may be missing; each
/// line has an own depth, keyword, pieces, field `p` and id, or lacks them.
pub fn org_file() -> impl Strategy<Value = OrgFile> {
    let line = (
        0..4usize,
        prop::option::of(0..8usize),
        prop::collection::vec(piece(), 0..4),
        prop::bool::weighted(0.3),
        prop::bool::weighted(0.7),
    );
    (
        prop::bool::weighted(0.8),
        prop::bool::weighted(0.8),
        0..TODO_LINES.len(),
        prop::collection::vec(line, 0..7),
    )
        .prop_map(|(page, title, todo, drawn)| {
            let todo = TODO_LINES[todo];
            let known = keywords(todo).unwrap();
            let mut words = 0;
            let mut word = || {
                words += 1;
                format!("w{words}")
            };
            let mut lines: Vec<OutlineLine> = Vec::new();
            for (n, (up, keyword, pieces, shown, id)) in drawn.into_iter().enumerate() {
                let deepest = lines.last().map_or(0, |l| l.depth + 1);
                let pieces = pieces
                    .into_iter()
                    .map(|kind| match kind {
                        LineKind::Plain => Piece::Plain(format!("{} {}", word(), word())),
                        LineKind::Bold => Piece::Bold(word()),
                        LineKind::Link(target) => Piece::Link {
                            target: TARGETS[target].to_string(),
                            label: word(),
                        },
                    })
                    .collect();
                let rich = Rich {
                    keyword: keyword.map(|k| known[k % known.len()].0.clone()),
                    pieces,
                };
                lines.push(OutlineLine {
                    outside: Default::default(),
                    depth: deepest.saturating_sub(up),
                    text: write_rich(&rich),
                    shown: shown.then(&mut word),
                    id: id.then(|| format!("l{n}")),
                });
            }
            OrgFile {
                outline: Outline {
                    page: page.then(|| "p1".to_string()),
                    title: title.then(|| "page".to_string()),
                    lines,
                    ..Outline::default()
                },
                todo: todo.map(str::to_string),
                head: Vec::new(),
            }
        })
}

/// How often each kind of case was drawn; a kind that never came is red.
struct Seen(RefCell<BTreeMap<String, usize>>);

impl Seen {
    fn of(kinds: impl IntoIterator<Item = String>) -> Self {
        Self(RefCell::new(kinds.into_iter().map(|k| (k, 0)).collect()))
    }

    fn count(&self, kind: &str, yes: bool) {
        *self.0.borrow_mut().get_mut(kind).expect("a listed kind") += usize::from(yes);
    }

    fn file(&self, file: &OrgFile) {
        let lines = &file.outline.lines;
        let known = keywords(file.todo.as_deref()).unwrap();
        let rich: Vec<Rich> = lines
            .iter()
            .map(|l| read_rich(&l.text, &known).unwrap())
            .collect();
        let any = |wanted: fn(&Piece) -> bool| rich.iter().any(|r| r.pieces.iter().any(wanted));
        for (kind, yes) in FILE_KINDS.into_iter().zip([
            any(|p| matches!(p, Piece::Plain(_))),
            any(|p| matches!(p, Piece::Bold(_))),
            any(|p| matches!(p, Piece::Link { .. })),
            rich.iter()
                .any(|r| r.keyword.is_some() && !r.pieces.is_empty()),
            rich.iter()
                .any(|r| r.keyword.is_some() && r.pieces.is_empty()),
            lines.iter().any(|l| l.text.is_empty()),
            lines.iter().any(|l| l.shown.is_some()),
            lines.iter().any(|l| l.id.is_none()),
            lines.iter().any(|l| l.depth > 1),
            file.outline.page.is_none(),
            file.outline.title.is_none(),
            file.todo.is_some(),
            lines.is_empty(),
        ]) {
            self.count(kind, yes);
        }
    }

    fn check(self) {
        let seen = self.0.into_inner();
        println!("drawn: {seen:#?}");
        assert!(
            seen.values().all(|n| *n > 0),
            "a kind was never drawn: {seen:?}"
        );
    }
}

const FILE_KINDS: [&str; 13] = [
    "plain",
    "bold",
    "link",
    "keyword and text",
    "only a keyword",
    "empty line",
    "field p",
    "no line id",
    "third level",
    "no page id",
    "no title",
    "todo line",
    "no lines",
];

fn file_kinds() -> impl Iterator<Item = String> {
    FILE_KINDS.into_iter().map(str::to_string)
}

fn for_all<S: Strategy>(strategy: S, check: impl Fn(S::Value) -> Result<(), String>) {
    let mut runner = TestRunner::new(Config {
        cases: 2048,
        failure_persistence: None,
        ..Config::default()
    });
    if let Err(e) = runner.run(&strategy, |v| check(v).map_err(TestCaseError::fail)) {
        panic!("{e}");
    }
}

fn page_file() -> FileKey {
    FileKey::parse("page.org").unwrap()
}

fn same<T: PartialEq + std::fmt::Debug>(what: &str, got: &T, want: &T) -> Result<(), String> {
    if got == want {
        return Ok(());
    }
    Err(format!("{what}\ngot  {got:#?}\nwant {want:#?}"))
}

/// Assures that the check reads a title line of a text whose body the format
/// cannot read, in both formats, and finds none where the head has none.
#[test]
fn a_title_line_is_read_from_the_head_alone() {
    for_all(
        (org_file(), any::<bool>(), any::<bool>()),
        |(file, org, bad)| {
            use_org(org);
            let mut text = match org {
                true => write_org_file(&file),
                false => write_outline(&file.outline),
            };
            if bad {
                text.push_str(&match org {
                    true => format!("* {}\n", bad_text("w99")),
                    false => "x\n".to_string(),
                });
                if read_outline(&text).is_ok() {
                    return Err(format!("the body of {text:?} can be read"));
                }
            }
            let titled = file.outline.title.is_some();
            same("has a title line", &has_title_line(&text), &Ok(titled))?;
            match org {
                true => same("the todo line", &todo_line(&text), &file.todo.as_deref()),
                false => Ok(()),
            }
        },
    );
}

/// Assures that a page without its `#+TODO:` line is right only after a save
/// without it, and no longer when the file had the line again. All cases are
/// here.
#[test]
fn only_a_save_takes_the_todo_line_away() {
    let page = |todo: Option<&str>| {
        write_org_file(&OrgFile {
            todo: todo.map(str::to_string),
            ..OrgFile::default()
        })
    };
    let [with, without, other] = [Some(DEFAULT_TODO), None, Some("A | B")].map(page);
    for (text, gone, right, after) in [
        (&with, false, true, false),
        (&with, true, true, false),
        (&without, false, false, false),
        (&without, true, true, true),
        (&other, false, false, false),
        (&other, true, false, true),
    ] {
        let mut now = gone;
        let end = check_todo_stays(text, &mut now);
        assert_eq!((end.is_ok(), now), (right, after), "{text:?}, gone {gone}");
    }
}

/// Assures that the small reader takes the head lines in each order, as the
/// parser of Holon does, and refuses one that stands two times or below the
/// first headline.
#[test]
fn head_lines_are_read_in_any_order() {
    let [id, title, todo] = ["#+ID: p1", "#+TITLE: page", "#+TODO: NEXT | DONE"];
    let body = "* w1\n:PROPERTIES:\n:ID: l1\n:END:\n";
    let text = |head: &[&str]| format!("{}\n{body}", head.join("\n"));
    let want = read_org_file(&text(&[id, title, todo])).unwrap();
    for order in [
        [id, todo, title],
        [title, id, todo],
        [title, todo, id],
        [todo, id, title],
        [todo, title, id],
    ] {
        assert_eq!(read_org_file(&text(&order)), Ok(want.clone()), "{order:?}");
    }
    for line in [id, title, todo] {
        let twice = read_org_file(&text(&[id, title, todo, line]));
        assert!(twice.is_err(), "{line} two times: {twice:?}");
        let below = read_org_file(&format!("{}\n{body}{line}\n", [id, title, todo].join("\n")));
        assert!(below.is_err(), "{line} below the first headline: {below:?}");
    }
    let two = read_org_file(&text(&[id, title, todo, "top w5", "top w4"])).unwrap();
    assert_eq!(two.outline.top.as_deref(), Some("top w5\ntop w4"));
    let twice = read_org_file(&text(&[id, title, todo, "top w5", "top w5"]));
    assert!(twice.is_err(), "{twice:?}");
    // The parser of Holon reads the same page id and title in both orders.
    let core = |head: &[&str]| {
        let parsed = OrgFormat.parse(&page_file(), &text(head)).unwrap();
        let title = parsed.blocks[0].block.properties.get("title").cloned();
        (parsed.page, title)
    };
    assert_eq!(core(&[id, title]), core(&[title, id]));
}

/// Assures that an editor buffer that nobody edits keeps its bytes, so each
/// difference in the world comes from an edit or from the core.
#[test]
fn org_small_reader_reads_what_the_small_writer_writes() {
    let seen = Seen::of(file_kinds());
    for_all(org_file(), |file| {
        seen.file(&file);
        let text = write_org_file(&file);
        same("read(write(x))", &read_org_file(&text)?, &file)?;
        same(
            "outline alone",
            &read_org(&write_org(&file.outline))?,
            &file.outline,
        )?;
        same("write over", &write_org_over(&text, &file.outline)?, &text)
    });
    seen.check();
}

/// Assures that the real parser and renderer keep each line as a user reads
/// it, and that the store line (text, marks, keyword) says the same.
#[test]
fn org_render_of_a_parsed_text_shows_the_same_lines() {
    let seen = Seen::of(file_kinds());
    for_all(org_file(), |file| {
        seen.file(&file);
        let text = write_org_file(&file);
        let parsed = OrgFormat
            .parse(&page_file(), &text)
            .map_err(|e| format!("{e}\n{text}"))?;
        same(
            "page id",
            &parsed.page.is_some(),
            &file.outline.page.is_some(),
        )?;
        let blocks: Vec<&Block> = parsed.blocks[1..].iter().map(|b| &b.block).collect();
        for (block, line) in blocks.iter().zip(&file.outline.lines) {
            same("store line", &line_as_org(block)?, &line.text)?;
            same(
                "without_id",
                &parsed.without_id.contains(&block.id),
                &line.id.is_none(),
            )?;
        }
        check_categories(&text, blocks.iter().copied())?;
        let rendered = OrgFormat
            .render(&page_file(), &parsed.blocks)
            .map_err(|e| format!("{e}\n{text}"))?;
        same("losses", &rendered.losses, &Vec::new())?;
        let mut shown = read_org_file(&rendered.text)?;
        same(
            "number of lines",
            &shown.outline.lines.len(),
            &file.outline.lines.len(),
        )?;
        // The render writes the ids that the parser made.
        for (line, wanted) in shown.outline.lines.iter_mut().zip(&file.outline.lines) {
            line.id = line.id.take().filter(|_| wanted.id.is_some());
        }
        same("lines", &shown.outline.lines, &file.outline.lines)?;
        same("todo", &shown.todo, &file.todo)?;
        if file.outline.page.is_some() {
            same(
                "head",
                &(shown.outline.page, shown.outline.title),
                &(file.outline.page, file.outline.title),
            )?;
        }
        Ok(())
    });
    seen.check();
}

/// Assures that a page that nobody changed looks unchanged to the core after
/// Holon wrote it.
#[test]
fn org_parse_of_a_render_gives_the_same_page() {
    let seen = Seen::of(file_kinds());
    for_all(org_file(), |file| {
        seen.file(&file);
        let text = write_org_file(&file);
        let parse = |text: &str| {
            OrgFormat
                .parse(&page_file(), text)
                .map_err(|e| format!("{e}\n{text}"))
        };
        let first = parse(&text)?;
        same("the same text again", &parse(&text)?, &first)?;
        let rendered = OrgFormat
            .render(&page_file(), &first.blocks)
            .map_err(|e| e.0)?;
        let second = parse(&rendered.text)?;
        if first.without_id.is_empty() {
            same("text", &rendered.text, &text)?;
            return same("page", &second, &first);
        }
        // The new ids are a drawer that the first text did not have.
        let bare = |parsed: &Parsed| -> Vec<StoredBlock> {
            let mut blocks = parsed.blocks.clone();
            for stored in &mut blocks {
                stored
                    .block
                    .properties
                    .retain(|k, _| !org_props::PARSER_CARRIERS.contains(&k.as_str()));
            }
            blocks
        };
        same("blocks", &bare(&second), &bare(&first))
    });
    seen.check();
}

/// Parent, neighbour before it, second id, and whether the text has no id.
type Numbered = (Option<usize>, Option<usize>, Option<LineId>, bool);

/// The place of each block and its second id, with a number for each block in
/// place of its id: the formats make other ids from the same place.
fn numbered(parsed: &Parsed) -> Vec<Numbered> {
    let number = |id: &EntityUri| parsed.blocks.iter().position(|b| b.block.id == *id);
    parsed
        .blocks
        .iter()
        .map(|b| {
            (
                number(&b.place.parent),
                b.place.after.as_ref().map(|id| number(id).unwrap()),
                parsed.seconds.get(&b.block.id).cloned(),
                parsed.without_id.contains(&b.block.id),
            )
        })
        .collect()
}

/// Assures that the children of a pasted line stand below the copy, and that
/// the line is told as a second one, as in the outline format.
#[test]
fn org_lines_with_one_id_stand_where_the_outline_has_them() {
    let seen = Seen::of(["one id at two lines", "the id of the page at a line"].map(String::from));
    let ids = prop::collection::vec(prop::option::weighted(0.6, 0..4usize), 7);
    for_all((org_file(), ids), |(mut file, ids)| {
        for (n, (line, id)) in file.outline.lines.iter_mut().zip(ids).enumerate() {
            line.text = format!("w{n}");
            line.shown = None;
            // `p1` is the id of the page.
            line.id = id.map(|id| {
                if id == 0 {
                    "p1".into()
                } else {
                    format!("l{id}")
                }
            });
        }
        file.outline.page = Some("p1".into());
        let org = OrgFormat
            .parse(&page_file(), &write_org_file(&file))
            .map_err(|e| e.0)?;
        let outline = OutlineFormat
            .parse(&page_file(), &write_outline(&file.outline))
            .map_err(|e| e.0)?;
        let page = EntityUri::block("p1");
        seen.count(
            "one id at two lines",
            org.seconds.values().any(|id| *id != page),
        );
        seen.count(
            "the id of the page at a line",
            org.seconds.values().any(|id| *id == page),
        );
        same("places", &numbered(&org), &numbered(&outline))
    });
    seen.check();
}

/// Assures that a source block and an image are lines with a place in both
/// formats, and that Holon writes them back byte by byte, each with its id
/// where the file can show one.
#[test]
fn blocks_that_are_no_headlines_are_read_and_written_in_both_formats() {
    let kinds = [
        "a source block with an id",
        "a source block without an id",
        "a source block that has the id of its place",
        "an image",
    ];
    let seen = Seen::of(kinds.map(String::from));
    // Below each headline: a source block of one of three kinds, and an image.
    let below = prop::collection::vec((prop::option::of(0..3usize), prop::bool::ANY), 7);
    for_all((org_file(), below), |(file, below)| {
        let mut lines = Vec::new();
        let mut of_its_place = BTreeSet::new();
        for (n, (line, (source, image))) in file.outline.lines.iter().zip(below).enumerate() {
            let new = |depth, text: String, id: Option<String>| OutlineLine {
                depth,
                text,
                shown: None,
                id,
                outside: BTreeMap::new(),
            };
            lines.push(new(line.depth, format!("w{n}"), Some(format!("l{n}"))));
            if let Some(kind) = source {
                seen.count(kinds[kind], true);
                if kind == 2 {
                    of_its_place.insert(lines.len());
                }
                let id = (kind == 0).then(|| format!("s{n}"));
                lines.push(new(line.depth + 1, format!("{SOURCE}w1{n}\nw2{n}"), id));
            }
            if image {
                seen.count(kinds[3], true);
                lines.push(new(line.depth + 1, format!("{IMAGE}w3{n}.png]]"), None));
            }
        }
        let org = Outline {
            page: Some("p1".into()),
            title: Some("page".into()),
            lines,
            ..Outline::default()
        };
        same("the small reader", &read_org(&write_org(&org))?, &org)?;
        let mut no_ids = org.clone();
        for line in &mut no_ids.lines {
            line.id = None;
        }
        let no_ids = write_org(&no_ids);
        let read = || OrgFormat.parse(&page_file(), &no_ids).map_err(|e| e.0);
        same("two reads of one text", &read()?.blocks, &read()?.blocks)?;
        let mut outline = org.clone();
        for line in &mut outline.lines {
            line.text = line.text.replace('\n', " ");
        }
        let mut places = Vec::new();
        #[expect(clippy::type_complexity, reason = "the columns of one table")]
        let formats: [(&dyn Format, Outline, fn(&Outline) -> String); 2] = [
            (&OrgFormat, org, write_org),
            (&OutlineFormat, outline, write_outline),
        ];
        for (format, mut shown, write) in formats {
            let parsed = format
                .parse(&page_file(), &write(&shown))
                .map_err(|e| e.0)?;
            places.push(numbered(&parsed));
            let mut blocks = parsed.blocks;
            for (n, line) in shown.lines.iter_mut().enumerate() {
                let block = &mut blocks[n + 1].block;
                if of_its_place.contains(&n) {
                    block.id = EntityUri::block(&format!("{}::src::0", block.parent_id.id()));
                }
                line.id = shows_id(block).then(|| block.id.id().to_string());
            }
            let written = format.render(&page_file(), &blocks).map_err(|e| e.0)?;
            same("the text", &written.text, &write(&shown))?;
        }
        same("places", &places[0], &places[1])
    });
    seen.check();
}

/// Assures that a text that a person broke ends as a page or as a reason,
/// never as a panic, and that the small reader and the parser agree on which
/// texts are a page.
#[test]
fn org_adapter_never_panics() {
    let seen = Seen::of(["a page", "a reason", "the small reader refuses"].map(String::from));
    let junk = prop::sample::select(vec![
        "* ",
        "** ",
        "****** ",
        "*",
        "[[",
        "]]",
        "][",
        "[#A] ",
        "[#1] ",
        ":PROPERTIES:\n",
        ":END:\n",
        ":ID: l0\n",
        ":ID: a b\n",
        ":ID: \n",
        ":p: \n",
        ":task_state: x\n",
        "#+ID: p1\n",
        "#+TITLE: x\n",
        "#+TODO: A | B\n",
        "#+TODO: |\n",
        "#+BEGIN_SRC sql\n",
        "#+END_SRC\n",
        "\n",
        "\r\n",
        " ",
        "\t",
        "TODO ",
        ":t:",
        "w99",
        "\u{a0}",
        "\u{1f600}",
        "é",
        "\0",
        "<<x",
        "-----\n",
        "[[file:x.png]]\n",
        "SCHEDULED: <x>\n",
        "/",
        "=",
        "~",
        "_",
        "{",
        "\\",
    ]);
    let cuts = prop::collection::vec((any::<prop::sample::Index>(), junk, prop::bool::ANY), 0..8);
    for_all((org_file(), cuts), |(file, cuts)| {
        let mut text = write_org_file(&file);
        for (at, junk, line_start) in cuts {
            let places: Vec<usize> = text
                .char_indices()
                .map(|(i, _)| i)
                .filter(|&i| !line_start || i == 0 || text.as_bytes()[i - 1] == b'\n')
                .chain([text.len()])
                .collect();
            text.insert_str(places[at.index(places.len())], junk);
        }
        let ends = std::panic::catch_unwind(|| {
            let parsed = OrgFormat.parse(&page_file(), &text)?;
            // A refusal to write the page is an end too.
            let _ = OrgFormat.render(&page_file(), &parsed.blocks);
            Ok::<_, Reason>(parsed)
        })
        .map_err(|_| format!("panic for {text:?}"))?;
        seen.count("a page", ends.is_ok());
        seen.count("a reason", ends.is_err());
        let small = read_org_file(&text);
        seen.count("the small reader refuses", small.is_err());
        match ends {
            Err(Reason(e)) if e.is_empty() => Err(format!("no reason for {text:?}")),
            _ => Ok(()),
        }
    });
    seen.check();
}

/// Assures that one edit of a line, made in the file or in Holon, ends in the
/// same text, marks, keyword and category, as the real parser reads them.
#[test]
fn org_line_edit_is_the_same_in_the_file_and_in_holon() {
    let kinds = LINE_OPS.iter().map(|op| format!("{op:?}"));
    let seen = Seen::of(kinds.chain(["only the todo line".to_string()]));
    let edit = (
        prop::sample::select(LINE_OPS.to_vec()),
        0..8usize,
        0..12usize,
    );
    let check = |(file, (op, at, other)): (OrgFile, (LineOp, usize, usize))| {
        let text = write_org_file(&file);
        let parse = |text: &str| {
            OrgFormat
                .parse(&page_file(), text)
                .map_err(|e| format!("{e}\n{text}"))
        };
        if let Some(new) = edit_todo_line(&text, other) {
            seen.count("only the todo line", true);
            let parsed = parse(&new)?;
            check_categories(&new, parsed.blocks[1..].iter().map(|b| &b.block))?;
            for (stored, line) in parsed.blocks[1..].iter().zip(&file.outline.lines) {
                same(
                    "raw text of a line",
                    &line_as_org(&stored.block)?,
                    &line.text,
                )?;
            }
        }
        let edited = edit_org_line(&text, op, at, other, "w50");
        let lines = parse(&text)?.blocks.split_off(1);
        if lines.is_empty() {
            return same("an edit without a line", &edited, &None);
        }
        let mut block = lines[at % lines.len()].block.clone();
        let writes = holon_edits_line(&block, file.todo.as_deref(), op, other, "w50")?;
        let (Some(edited), Some(writes)) = (&edited, &writes) else {
            return same("both have the edit", &edited.is_some(), &writes.is_some());
        };
        seen.count(&format!("{op:?}"), true);
        for write in writes {
            let BlockWrite::SetField { field, value, .. } = write else {
                return Err(format!("{write:?} is no field"));
            };
            apply(&mut block, field, value.as_ref());
        }
        let from_file = &parse(edited)?.blocks[1 + at % lines.len()].block;
        let values = |b: &Block| {
            let get = |key: &str| b.properties.get(key).cloned();
            (
                b.content.clone(),
                b.marks.clone(),
                get(org_props::TASK_STATE),
                get(org_props::TASK_STATE_CATEGORY),
            )
        };
        same("values", &values(&block), &values(from_file))
    };
    let lone_question = OrgFile {
        outline: Outline {
            lines: vec![OutlineLine {
                outside: Default::default(),
                depth: 0,
                text: LONE_TEXT.to_string(),
                shown: None,
                id: None,
            }],
            ..Outline::default()
        },
        ..OrgFile::default()
    };
    check((lone_question, (LineOp::AddLink, 0, 0))).unwrap();
    for_all((org_file(), edit), check);
    seen.check();
}

fn apply(block: &mut Block, field: &BlockWriteField, value: Option<&Value>) {
    match (field, value) {
        _ if set_org_field(block, field, value) => {}
        (BlockWriteField::Content, Some(Value::String(text))) => block.content = text.clone(),
        (BlockWriteField::Property(key), Some(value)) => {
            block
                .properties
                .insert(key.as_str().to_string(), value.clone());
        }
        (BlockWriteField::Property(key), None) => {
            block.properties.remove(key.as_str());
        }
        _ => panic!("{field:?} to {value:?}"),
    }
}

/// Store texts that come back changed: with fewer blanks, as a keyword, a
/// cookie, a tag, a link or a verbatim mark, or that the renderer refuses.
const CHANGED_TEXTS: [&str; 32] = [
    "w1 ",
    " w1",
    "\tw1",
    "w1\t",
    "w1\n",
    "w1\n\nw2",
    "w1\n\n",
    "w1 \nw2",
    "w1\r\nw2",
    " ",
    ":PROPERTIES:",
    "TODO w1",
    "TODO",
    "DONE",
    "[#A] w1",
    "[#1] w1",
    "[[w1]]",
    "[[w1][w2]]",
    "[[w1][w1]]",
    "[[|][|]]",
    "w1 :t:",
    ":t:",
    "w1 :::",
    "*w1*",
    "/w1/ w2",
    "=w1=",
    "[[* ]]",
    "[[\t=]]",
    "*w2* ,",
    "w1\nSCHEDULED: <2026-12-22 Tue>",
    "w1\n[[file:x.png]]",
    "w1\n#+BEGIN_SRC sql\nw2\n#+END_SRC",
];

fn store_text() -> impl Strategy<Value = String> {
    let part = prop::sample::select(vec![
        "w1",
        "w2",
        "é",
        " ",
        "  ",
        "\t",
        "\n",
        "\r",
        "\u{a0}",
        "* ",
        "*",
        "#+",
        "#+TITLE: ",
        "#+TODO: ",
        ":PROPERTIES:",
        ":END:",
        ":ID: x",
        ":t:",
        "TODO ",
        "DONE",
        "[#A] ",
        "[#1] ",
        "[[",
        "][",
        "]]",
        "[[file:x.png]]",
        "/",
        "=",
        "_",
        "~",
        ",",
        "- ",
        "|",
        "\\",
        "SCHEDULED: ",
        "<2026-12-22 Tue>",
        "#+BEGIN_SRC sql",
        "#+END_SRC",
        "#+begin_example",
        "#+end_example",
    ]);
    prop::collection::vec(part, 0..10).prop_map(|parts| parts.concat())
}

fn check_text_is_shown(text: &str, seen: &Seen) -> Result<(), String> {
    let line = |id: &str, after: Option<&str>, text: &str| StoredBlock {
        block: Block::new_text(EntityUri::block(id), EntityUri::block("p1"), text),
        place: Place {
            parent: EntityUri::block("p1"),
            after: after.map(EntityUri::block),
        },
    };
    let mut page = Block::new_text(EntityUri::block("p1"), root(), "page");
    page.set_page(true);
    let page = StoredBlock {
        block: page,
        place: Place {
            parent: root(),
            after: None,
        },
    };
    let blocks = [page, line("l1", None, text), line("l2", Some("l1"), "w9")];
    let rendered = match OrgFormat.render(&page_file(), &blocks) {
        Err(Reason(reason)) => {
            seen.count("refused", true);
            return match reason.is_empty() {
                true => Err(format!("{text:?} is refused without a reason")),
                false => Ok(()),
            };
        }
        Ok(rendered) => rendered,
    };
    // Only the text of the line: its own drawer and the next line are cut off.
    let shown = rendered
        .text
        .strip_prefix("#+ID: p1\n")
        .and_then(|t| t.strip_suffix("* w9\n:PROPERTIES:\n:ID: l2\n:END:\n"))
        .ok_or_else(|| format!("{text:?} changes the lines around it: {:?}", rendered.text))?;
    let (title, body) = shown
        .split_once("\n:PROPERTIES:\n:ID: l1\n:END:\n")
        .ok_or_else(|| format!("{text:?} has no drawer: {shown:?}"))?;
    if let Some(lost) = lost_char(text, title.chars().chain(body.chars())) {
        return Err(format!(
            "{lost:?} of {text:?} is not in the file: {:?}",
            rendered.text
        ));
    }
    seen.count("shown with a loss", !rendered.losses.is_empty());
    seen.count("shown without a loss", rendered.losses.is_empty());
    seen.count("more than one line", text.trim().contains('\n'));
    Ok(())
}

/// The first character of `text` that `file` does not show in order. Org
/// shows a link whose label is its target as the link alone.
fn lost_char(text: &str, mut file: impl Iterator<Item = char>) -> Option<char> {
    let mut shown = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("[[") {
        shown.push_str(&rest[..at]);
        rest = &rest[at + 2..];
        shown.push_str("[[");
        if let Some((target, tail)) = rest.split_once("][")
            && !target.contains(']')
            && let Some(tail) = tail.strip_prefix(target).and_then(|t| t.strip_prefix("]]"))
        {
            shown.push_str(target);
            shown.push_str("]]");
            rest = tail;
        }
    }
    shown.push_str(rest);
    shown
        .chars()
        .filter(|c| !c.is_whitespace())
        .find(|c| !file.any(|f| f == *c))
}

/// Assures that a person who edits a line in the file sees all its words
///, so what they remove is their edit.
#[test]
fn org_render_shows_each_character_of_a_store_text() {
    let kinds = [
        "refused",
        "shown with a loss",
        "shown without a loss",
        "more than one line",
    ];
    assert_eq!(lost_char("[[w1][w1]]", "[[w1]]".chars()), None);
    assert_eq!(lost_char("[[w1][w2]]", "[[w1]]".chars()), Some('['));
    let seen = Seen::of(kinds.map(String::from));
    for text in CHANGED_TEXTS {
        check_text_is_shown(text, &seen).unwrap();
    }
    for_all(store_text(), |text| check_text_is_shown(&text, &seen));
    seen.check();
}
