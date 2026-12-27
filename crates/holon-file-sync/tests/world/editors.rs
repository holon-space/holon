//! The two kinds of person: one types in Holon, one in an editor with old
//! buffers. Each edit types one new word.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::BlockWriteField;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::block::Block;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::types::PageId;
use holon_org_format::models::OrgDocumentExt;
use holon_org_format::org_props;

use super::format::Outline;
use super::format::OutlineLine;
use super::format::SECOND;
use super::format::SHOWN;
use super::format::STATE;
use super::format::TOP;
use super::format::TYPED_NAMES;
use super::format::bad_line_text;
use super::format::hidden;
use super::format::is_bad;
use super::format::is_org;
use super::format::line_values;
use super::format::marks_of;
use super::format::page_second;
use super::format::page_shown;
use super::format::page_top;
use super::format::read_outline;
use super::format::shown_part;
use super::format::task_of;
use super::format::write_outline;
use super::oracle::keep_mark;
use super::oracle::mark_copy;
use super::oracle::words_in;
use super::org::LineOp;
use super::org::edit_org_line;
use super::org::holon_edits_line;
use super::org::keyword_op;
use super::org::mark_ops;
use super::org::split_keyword;
use super::org::write_org_over;
use super::places::To;
use super::places::pick_block;
use super::places::plan;
use super::sides::Rows;
use super::store::SimStore;
use super::store::StoreState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextOp {
    Edit,
    /// A new text, all of it bold.
    EditBold,
    /// Another keyword.
    SetTask,
    /// A property with the name of a typed field.
    TypedName,
    Add,
    /// A new line as the first child of a line.
    AddChild,
    /// The line and its children go.
    Delete,
    /// The line goes, its children stay one level up.
    Unwrap,
    /// The line and its children go below another line, as its first child.
    MoveUnder,
    /// `n` neighbours, each with all below it, go to another place.
    MoveBlock {
        n: usize,
        to: To,
    },
    /// `n` neighbours go, each with all below it.
    DeleteBlock(usize),
    /// A list of `n` new lines comes in.
    AddBlock(usize),
    /// [`TextOp::DeleteBlock`], and the editor remembers the lines.
    CutBlock(usize),
    /// The editor remembers `n` neighbours; the text stays.
    CopyBlock(usize),
    /// The remembered lines come in behind another line, with their ids.
    InsertCut,
    /// The id of the line goes; text and place stay.
    StripId,
    /// A copy of the line with its id, with a new text, after another line.
    Paste,
    /// The same, and the copy keeps the old text with one more word.
    PasteMore,
    /// One more word at the end of the line.
    Append,
    /// Another last word.
    EditLast,
    /// The last word of several goes.
    CutLast,
    /// All words of the line go, the line stays.
    CutWords,
    /// The same text again, without an id, right after the line.
    Retype,
    /// A line that is no outline.
    Garble,
    /// The title of the page.
    Title,
    /// The field `p` of the page: a new value, or it goes.
    PageShown,
    /// Only in org: the same with the second key of the drawer.
    PageSecond,
    /// The text before the first headline: a new one, or it goes.
    PageTop,
    /// A new value in the field that a line shows.
    SetShown,
    /// The field that a line shows goes.
    ClearShown,
    /// A new text of several hundred letters.
    LongText,
    /// A new word between the others.
    Middle,
}

/// A text of several hundred letters with the word inside.
pub fn long_text(word: &str) -> String {
    let some = |n: usize| "several words of a long line ".repeat(n);
    format!("{}{word} {}", some(9), some(9).trim_end())
}

/// The text with one more word; an empty line gets the word alone.
pub fn with_more(text: &str, word: &str) -> String {
    match text.is_empty() {
        true => word.to_string(),
        false => format!("{text} {word}"),
    }
}

fn in_the_middle(text: &str, word: &str) -> String {
    let mut words: Vec<&str> = text.split(' ').collect();
    words.insert(words.len() / 2, word);
    words.join(" ")
}

const DAY: &str = "<2026-12-24 Thu>";

/// Every third edit takes away what is there.
fn new_head(old: &Option<String>, other: usize, new: String) -> Option<String> {
    (old.is_none() || other % 3 != 2).then_some(new)
}

/// The text before its last word. A link counts as one word.
fn before_last(text: &str) -> Option<&str> {
    let at = match text.ends_with("]]") {
        true => text.rfind(" [["),
        false => text.rfind(' '),
    };
    at.map(|at| &text[..at])
}

impl TextOp {
    /// The new words that the edit types.
    pub fn words(self) -> usize {
        match self {
            TextOp::AddBlock(n) => n,
            _ => 1,
        }
    }
}

/// The text with another last word.
fn with_last(text: &str, word: &str) -> String {
    match before_last(text) {
        Some(before) => format!("{before} {word}"),
        None => word.to_string(),
    }
}

fn subtree_end(lines: &[OutlineLine], i: usize) -> usize {
    (i + 1..lines.len())
        .find(|&k| lines[k].depth <= lines[i].depth)
        .unwrap_or(lines.len())
}

/// One edit of an editor buffer. `None`: the text is no outline or has no
/// line for the edit, the editor leaves it as it is.
pub fn edit_text(text: &str, op: TextOp, at: usize, other: usize, word: &str) -> Option<String> {
    if op == TextOp::Garble {
        // Behind a last line without a line break it would be text of that
        // line.
        let end = match text.is_empty() || text.ends_with('\n') {
            true => "",
            false => "\n",
        };
        return Some(match is_org() {
            true => format!("{text}{end}* {}\n", bad_line_text(word)),
            false => format!("{text}{end}not an outline {word}\n"),
        });
    }
    if op == TextOp::SetTask && is_org() {
        return edit_org_line(text, keyword_op(other), at, other, word);
    }
    if op == TextOp::Middle && is_org() {
        return edit_org_line(text, LineOp::Middle, at, other, word);
    }
    if op == TextOp::CutWords && is_org() {
        return edit_org_line(text, LineOp::CutWords, at, other, word);
    }
    if op == TextOp::EditBold && is_org() {
        return mark_ops(other)
            .into_iter()
            .find_map(|op| edit_org_line(text, op, at, other, word));
    }
    let mut outline = read_outline(text).ok()?;
    let lines = &mut outline.lines;
    // A person who types a text leaves the keyword before it.
    let retype = |line: &mut OutlineLine, new: &dyn Fn(&str) -> Option<String>| {
        let (keyword, text) = match is_org() {
            true => split_keyword(&line.text),
            false => (None, line.text.as_str()),
        };
        let text = new(text)?;
        line.text = keyword.map_or(text.clone(), |k| format!("{k} {text}"));
        Some(())
    };
    let n = lines.len();
    let new = |depth| OutlineLine {
        depth,
        text: word.to_string(),
        shown: None,
        id: None,
        outside: BTreeMap::new(),
    };
    match op {
        TextOp::Add => {
            let i = at % (n + 1);
            let depth = if i == 0 { 0 } else { lines[i - 1].depth };
            lines.insert(i, new(depth));
        }
        TextOp::AddBlock(_) => {
            let i = at % (n + 1);
            let depth = if i == 0 { 0 } else { lines[i - 1].depth };
            let line = |word: &str| OutlineLine {
                text: word.to_string(),
                ..new(depth)
            };
            lines.splice(i..i, word.split(' ').map(line));
        }
        TextOp::Title => outline.title = Some(format!("page {word}")),
        TextOp::PageShown => outline.shown = new_head(&outline.shown, other, word.to_string()),
        TextOp::PageSecond if is_org() => {
            outline.second = new_head(&outline.second, other, word.to_string())
        }
        TextOp::PageSecond => return None,
        TextOp::PageTop => outline.top = new_head(&outline.top, other, format!("top {word}")),
        _ if n == 0 => return None,
        TextOp::Edit | TextOp::EditBold | TextOp::LongText => {
            let line = &mut lines[at % n];
            keep_mark(word, &line.text, line.shown.as_deref());
            retype(line, &|_| {
                Some(match op {
                    TextOp::EditBold => format!("*{word}*"),
                    TextOp::LongText => long_text(word),
                    _ => word.to_string(),
                })
            })?
        }
        TextOp::Append => {
            let line = &mut lines[at % n];
            line.text = with_more(&line.text, word);
        }
        TextOp::EditLast => {
            retype(&mut lines[at % n], &|text| Some(with_last(text, word)))?;
        }
        TextOp::CutLast => {
            retype(&mut lines[at % n], &|text| {
                before_last(text).map(str::to_string)
            })?;
        }
        TextOp::CutWords => {
            let text = &mut lines[at % n].text;
            if text.is_empty() {
                return None;
            }
            text.clear();
        }
        TextOp::Retype => {
            let i = at % n;
            let mut copy = lines[i].clone();
            copy.id = None;
            copy.shown = None;
            copy.outside.clear();
            let end = subtree_end(lines, i);
            lines.insert(end, copy);
        }
        TextOp::Garble => unreachable!(),
        TextOp::TypedName => {
            let name = TYPED_NAMES[other % TYPED_NAMES.len()];
            lines[at % n]
                .outside
                .insert(name.to_string(), word.to_string());
        }
        TextOp::SetTask => lines[at % n].shown = Some(format!("!{word}")),
        TextOp::AddChild => {
            let i = at % n;
            let depth = lines[i].depth + 1;
            lines.insert(i + 1, new(depth));
        }
        TextOp::Delete => {
            let i = at % n;
            let end = subtree_end(lines, i);
            lines.drain(i..end);
        }
        TextOp::Unwrap => {
            let i = at % n;
            let end = subtree_end(lines, i);
            for line in &mut lines[i + 1..end] {
                line.depth -= 1;
            }
            lines.remove(i);
        }
        TextOp::MoveUnder => {
            let i = at % n;
            let end = subtree_end(lines, i);
            let rest = n - (end - i);
            if rest == 0 {
                return None;
            }
            let moved: Vec<OutlineLine> = lines.drain(i..end).collect();
            let j = other % rest;
            let shift = lines[j].depth + 1;
            let base = moved[0].depth;
            for (k, mut line) in moved.into_iter().enumerate() {
                line.depth = line.depth - base + shift;
                lines.insert(j + 1 + k, line);
            }
        }
        TextOp::MoveBlock { n, to } => {
            let depths: Vec<usize> = lines.iter().map(|l| l.depth).collect();
            let (block, place, depth) = plan(&depths, n, to, at, other)?;
            let base = depths[block.start];
            let mut moved: Vec<OutlineLine> = lines.drain(block).collect();
            for line in &mut moved {
                line.depth = line.depth - base + depth;
            }
            lines.splice(place..place, moved);
        }
        TextOp::CopyBlock(_) | TextOp::InsertCut => unreachable!("the clipboard is of the buffer"),
        TextOp::DeleteBlock(n) | TextOp::CutBlock(n) => {
            let depths: Vec<usize> = lines.iter().map(|l| l.depth).collect();
            lines.drain(pick_block(&depths, n, at)?);
        }
        TextOp::SetShown => lines[at % n].shown = Some(word.to_string()),
        TextOp::ClearShown => lines[at % n].shown.take().map(|_| ())?,
        TextOp::Middle => lines[at % n].text = in_the_middle(&lines[at % n].text, word),
        TextOp::StripId => lines[at % n].id.take().map(|_| ())?,
        TextOp::Paste | TextOp::PasteMore => {
            let i = at % n;
            let mut copy = lines[i].clone();
            copy.id.as_ref()?;
            let kept = match op {
                TextOp::Paste => "",
                _ => copy.text.as_str(),
            };
            mark_copy(word, kept, copy.shown.as_deref());
            copy.text = match op {
                TextOp::Paste => word.to_string(),
                _ => format!("{kept} {word}"),
            };
            let j = other % n;
            let end = subtree_end(lines, j);
            copy.depth = lines[j].depth;
            lines.insert(end, copy);
        }
    }
    written_over(text, &outline)
}

fn written_over(text: &str, outline: &Outline) -> Option<String> {
    Some(match is_org() {
        true => write_org_over(text, outline).ok()?,
        false => write_outline(outline),
    })
}

fn block_lines(text: &str, n: usize, at: usize) -> Option<Vec<OutlineLine>> {
    let lines = read_outline(text).ok()?.lines;
    let depths: Vec<usize> = lines.iter().map(|l| l.depth).collect();
    Some(lines[pick_block(&depths, n, at)?].to_vec())
}

fn insert_block(text: &str, block: &[OutlineLine], at: usize) -> Option<String> {
    let mut outline = read_outline(text).ok()?;
    let base = block.first()?.depth;
    let lines = &mut outline.lines;
    let (place, depth) = match lines.len() {
        0 => (0, 0),
        n => (subtree_end(lines, at % n), lines[at % n].depth),
    };
    let block = block.iter().map(|line| OutlineLine {
        depth: line.depth - base + depth,
        ..line.clone()
    });
    lines.splice(place..place, block);
    written_over(text, &outline)
}

/// An open buffer of an editor: the text it read, and the file it holds open.
#[derive(Debug, Clone)]
pub struct Buffer {
    /// What the buffer read at its open or its last save.
    pub read: String,
    pub text: String,
    /// The text before the last edit, for an undo.
    pub undo: Option<String>,
    pub opened_at: u64,
    /// The text at its open.
    pub opened: String,
    /// The lines whose text Holon changed since then.
    pub holon_since: BTreeSet<EntityUri>,
    /// The lines of which Holon changed any shown value since then.
    pub holon_values: BTreeSet<EntityUri>,
    /// The lines in which the person typed since the buffer was opened.
    pub typed: BTreeSet<String>,
    pub inode: u64,
    /// The place of this program among the open ones.
    pub program: usize,
    /// The page was cut in a letter when the buffer was opened.
    pub read_cut: bool,
    /// The lines that [`TextOp::InsertCut`] brings in.
    pub cut: Vec<OutlineLine>,
}

impl Buffer {
    /// The text after this edit. `None`: it finds nothing to do.
    pub fn edited(&mut self, op: TextOp, at: usize, other: usize, word: &str) -> Option<String> {
        match op {
            TextOp::CutBlock(n) | TextOp::CopyBlock(n) => {
                self.cut = block_lines(&self.text, n, at)?;
                match op {
                    TextOp::CopyBlock(_) => Some(self.text.clone()),
                    _ => edit_text(&self.text, op, at, other, word),
                }
            }
            TextOp::InsertCut => {
                let text = insert_block(&self.text, &self.cut, at)?;
                self.cut.clear();
                Some(text)
            }
            _ => edit_text(&self.text, op, at, other, word),
        }
    }

    /// Holon changed the page from `old` to `new`.
    pub fn holon_did(&mut self, old: &Rows, new: &Rows) {
        let changed = |id: &&EntityUri| old.has(id) && old.text_of(id) != new.text_of(id);
        self.holon_since
            .extend(new.in_order().iter().filter(changed).cloned());
        self.holon_values.extend(new.other_than(old).cloned());
    }

    /// The words of the old lines without an id that the text of a slot
    /// changes at a place where it has another number of new ones, or takes to
    /// another place and changes there: each of these is a new
    /// line, and a slot deletes no line.
    pub fn bare_lines_of_another_number(old: &str, new: &str) -> BTreeSet<String> {
        type Key = Result<String, (usize, String)>;
        let lines = |text: &str| read_outline(text).map(|o| o.lines).unwrap_or_default();
        let (old, new) = (lines(old), lines(new));
        let key = |l: &OutlineLine| l.id.clone().ok_or_else(|| (l.depth, l.text.clone()));
        // Per line that both have: the lines without an id behind it that the
        // other text lacks.
        let own = |of: &[OutlineLine], other: &[OutlineLine]| {
            let other: BTreeSet<Key> = other.iter().map(key).collect();
            let mut behind = None;
            let mut own: BTreeMap<Option<Key>, Vec<(usize, String)>> = BTreeMap::new();
            for line in of {
                if other.contains(&key(line)) {
                    behind = Some(key(line));
                } else if line.id.is_none() {
                    let text = (line.depth, line.text.clone());
                    own.entry(behind.clone()).or_default().push(text);
                }
            }
            own
        };
        let (gone, come) = (own(&old, &new), own(&new, &old));
        let depths = |lines: &[(usize, String)]| lines.iter().map(|l| l.0).collect::<Vec<_>>();
        gone.iter()
            .filter(|(at, gone)| depths(gone) != come.get(at).map_or(vec![], |c| depths(c)))
            .flat_map(|(at, gone)| gone.iter().map(move |l| (at, words_in(&l.1))))
            .filter(|(at, words)| {
                come.iter().any(|(place, lines)| {
                    let mut lines = lines.iter().map(|l| words_in(&l.1));
                    // The core knows a line at another place by its text.
                    lines.any(|now| words.is_subset(&now) && (place == *at || *words != now))
                })
            })
            .flat_map(|(_, words)| words)
            .collect()
    }

    /// The words of a line with an id in `old` that `new` lacks and that no
    /// text in `had` shows with this id, where `new` has at its place one line
    /// without an id, at its depth and with more words: nothing says that this
    /// is the line.
    pub fn changed_line_without_its_id(old: &str, new: &str, had: &[&str]) -> BTreeSet<String> {
        let lines = |text: &str| read_outline(text).map(|o| o.lines).unwrap_or_default();
        let (old, new) = (lines(old), lines(new));
        let ids = |of: &[OutlineLine]| -> BTreeSet<String> {
            of.iter().filter_map(|l| l.id.clone()).collect()
        };
        let had: BTreeSet<String> = had.iter().flat_map(|text| ids(&lines(text))).collect();
        // Per line with an id that both texts have: the other lines behind it.
        let gaps = |of: &[OutlineLine], other: &[OutlineLine]| {
            let other = ids(other);
            let mut behind = None;
            let mut gaps: BTreeMap<Option<String>, Vec<OutlineLine>> = BTreeMap::new();
            for line in of {
                match &line.id {
                    Some(id) if other.contains(id) => behind = Some(id.clone()),
                    _ => gaps.entry(behind.clone()).or_default().push(line.clone()),
                }
            }
            gaps
        };
        let (gone, come) = (gaps(&old, &new), gaps(&new, &old));
        gone.iter()
            .filter_map(|(at, gone)| {
                let ([was], Some([now])) = (&gone[..], come.get(at).map(Vec::as_slice)) else {
                    return None;
                };
                let (words, more) = (words_in(&was.text), words_in(&now.text));
                (was.id.as_ref().is_some_and(|id| !had.contains(id))
                    && now.id.is_none()
                    && was.depth == now.depth
                    && words != more
                    && words.is_subset(&more))
                .then_some(words)
            })
            .flatten()
            .collect()
    }

    /// The words of a pasted copy that now has the id of its line alone, where
    /// the old text of the slot had the id two times: the take-in
    /// of the copy made a new line of the store with these words.
    pub fn copy_that_takes_the_id(old: &str, new: &str, store: &Rows) -> BTreeSet<String> {
        let lines = |text: &str| read_outline(text).map(|o| o.lines).unwrap_or_default();
        let (old, new) = (lines(old), lines(new));
        let with_id = |of: &[OutlineLine], id: &str| -> Vec<BTreeSet<String>> {
            of.iter()
                .filter(|l| l.id.as_deref() == Some(id))
                .map(|l| words_in(&l.text))
                .collect()
        };
        let mut words = BTreeSet::new();
        for id in new.iter().filter_map(|l| l.id.as_deref()) {
            let (before, now) = (with_id(&old, id), with_id(&new, id));
            let ([_, _, ..], [now]) = (&before[..], &now[..]) else {
                continue;
            };
            let stands = |copy: &BTreeSet<String>, own: bool| {
                store.ids().any(|line| {
                    (line.id() == id) == own && copy.is_subset(&words_in(store.text_of(line)))
                })
            };
            for copy in before.iter().filter(|copy| copy.is_subset(now)) {
                if stands(copy, false) && !stands(copy, true) {
                    words.extend(copy.iter().cloned());
                }
            }
        }
        words
    }

    /// The old words of the lines without an id that this save changes, where
    /// Holon changed the line with the same text since the open: both lines
    /// stand.
    pub fn bare_line_changed_by_both(&self, now: &Rows) -> BTreeSet<String> {
        let lines = |text: &str| read_outline(text).map(|o| o.lines).unwrap_or_default();
        let (read, new) = (lines(&self.read), lines(&self.text));
        if read.len() != new.len() {
            return BTreeSet::new();
        }
        let of_holon = |text: &str| {
            self.holon_values
                .iter()
                .any(|id| now.has(id) && now.text_of(id) == text)
        };
        read.iter()
            .zip(&new)
            .filter(|(old, new)| old.id.is_none() && new.id.is_none() && old.text != new.text)
            .filter(|(old, _)| of_holon(&old.text))
            .flat_map(|(old, new)| &words_in(&old.text) & &words_in(&new.text))
            .collect()
    }

    /// The words of the lines whose id the program took out since its open,
    /// and behind or before which it typed: a slot deletes no line, so the old
    /// line stands beside the new one.
    pub fn typed_beside_taken_id(&self) -> BTreeSet<String> {
        let lines = |text: &str| read_outline(text).map(|o| o.lines).unwrap_or_default();
        let new = lines(&self.text);
        lines(&self.opened)
            .iter()
            .filter(|old| old.id.is_some() && new.iter().all(|l| l.id != old.id))
            .map(|old| words_in(&old.text))
            .filter(|words| {
                let longer = |text: &str| {
                    let now = words_in(text);
                    now != *words && words.is_subset(&now)
                };
                new.iter().any(|l| l.id.is_none() && longer(&l.text))
            })
            .flatten()
            .collect()
    }

    /// The person changes the text; the one from before.
    pub fn edit(&mut self, text: String) -> String {
        let before = std::mem::replace(&mut self.text, text);
        let old = line_values(&before);
        let new = line_values(&self.text)
            .into_iter()
            .filter(|line| !old.contains(line));
        self.typed.extend(new.map(|(name, _)| name));
        before
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HolonOp {
    Edit,
    /// One more word at the start of the line.
    Prepend,
    /// One more word at its end.
    Append,
    /// Another last word.
    EditLast,
    /// The last word of several goes.
    CutLast,
    /// All words of the line go, the line stays.
    CutWords,
    AddAfter,
    AddChild,
    Delete,
    /// The user undoes the deletion of a line. It comes back without the lines
    /// below it.
    BringBack,
    Move,
    /// The line goes below another line, as its first child.
    MoveUnder,
    /// `n` neighbours, each with all below it, go to another place.
    MoveBlock {
        n: usize,
        to: To,
    },
    /// `n` neighbours go, each with all below it.
    DeleteBlock(usize),
    /// A list of `n` new lines comes in behind a line.
    AddBlock(usize),
    SetShown,
    /// The shown field goes.
    ClearShown,
    /// A new text of several hundred letters.
    LongText,
    /// A new word between the others.
    Middle,
    /// A value in the shown field that a line shows only in part.
    SetPart,
    /// A value in the shown field that a line does not show.
    SetUnseen,
    SetHidden,
    /// A new text, all of it bold.
    EditBold,
    /// Only in org: a plain word gets bold, and no word changes.
    BoldWord,
    /// Another keyword.
    SetTask,
    /// The line gets the text back that it had at the start.
    FirstText,
    /// A text that the format cannot hold.
    EditBad,
    /// The title of the page.
    Title,
    /// The field `p` of the page: a new value, or it goes.
    PageShown,
    /// Only in org: the same with the second key of the drawer.
    PageSecond,
    /// The text before the first headline: a new one, or it goes.
    PageTop,
    /// Only in org: a property, state, priority or date on the page itself.
    PagePlain,
}

impl HolonOp {
    /// The new words that the edit types.
    pub fn words(self) -> usize {
        match self {
            HolonOp::AddBlock(n) => n,
            _ => 1,
        }
    }
}

/// The lines of the page in document order, without the page.
pub fn page_lines(store: &SimStore, page: &PageId) -> Vec<StoredBlock> {
    if !store.mem.is_live(page) {
        return Vec::new();
    }
    store.mem.subtree(page).split_off(1)
}

pub const BACK_WITH_BELOW: &str =
    "an undo brings back a line with the lines below it that no file has";
pub const BACK_BEFORE_THE_FILE: &str =
    "an undo brings back a line with the lines below it that a file still has";
pub const BACK_BESIDE_AN_EDIT: &str = "an undo brings back a line beside an edit of one below it";

/// The deleted line at its place, and the lines that went with it and that are
/// not live. A line stands behind the last one before it that comes back.
pub fn back_with_all_below(mem: &StoreState, top: StoredBlock) -> Vec<StoredBlock> {
    let mut top = top;
    let siblings = mem.children.get(&top.place.parent);
    let stands = |id: &EntityUri| siblings.is_some_and(|all| all.contains(id));
    top.place.after = top.place.after.filter(stands);
    let gone = mem.deletions.get(&top.block.id);
    let mut back = vec![top];
    for line in gone.into_iter().flat_map(|gone| &gone[1..]) {
        if mem.is_live(&line.block.id) {
            continue;
        }
        let mut line = line.clone();
        let before = back[1..].iter().rev();
        line.place.after = (before.clone())
            .find(|b| b.place.parent == line.place.parent)
            .map(|b| b.block.id.clone());
        back.push(line);
    }
    back
}

/// One edit in Holon, as the user makes it: it lands at once. `None` when the
/// page has no line for it.
pub fn holon_writes(
    store: &SimStore,
    page: &PageId,
    op: HolonOp,
    at: usize,
    other: usize,
    word: &str,
) -> Option<Vec<BlockWrite>> {
    let lines = page_lines(store, page);
    let target = (!lines.is_empty()).then(|| &lines[at % lines.len()]);
    let depths = || -> Vec<usize> {
        let depth = |l: &StoredBlock| {
            let above = std::iter::successors(Some(l), |l| {
                lines.iter().find(|up| up.block.id == l.place.parent)
            });
            above.count() - 1
        };
        lines.iter().map(depth).collect()
    };
    let word_line = |word: &str, place: Place| BlockWrite::Create {
        block: Box::new(StoredBlock {
            block: Block::new_text(
                // Not the word itself: the oracle counts the words in the file.
                EntityUri::block(&format!("u{}", &word[1..])),
                place.parent.clone(),
                word,
            ),
            place,
        }),
        moved_from: None,
    };
    let new_line = |place: Place| word_line(word, place);
    let field = |key: &str| BlockWriteField::parse(key).expect("a plain property key");
    let mut writes = match (op, target) {
        (HolonOp::Title, _) => vec![BlockWrite::SetField {
            block: page.clone(),
            field: if is_org() {
                field("title")
            } else {
                BlockWriteField::Content
            },
            value: Some(Value::String(format!("page {word}"))),
        }],
        (HolonOp::PageShown | HolonOp::PageSecond, _) if is_org() => {
            let own = &store.mem.subtree(page)[0].block;
            let mut drawer = own.file_drawer().expect("a drawer").unwrap_or_default();
            let (key, old) = match op {
                HolonOp::PageShown => (SHOWN, page_shown(own)),
                _ => (SECOND, page_second(own)),
            };
            match new_head(&old, other, word.to_string()) {
                Some(value) => _ = drawer.insert(key.into(), value.into()),
                None => _ = drawer.remove(key),
            }
            let mut new = own.clone();
            new.set_file_drawer((!drawer.is_empty()).then_some(drawer));
            vec![BlockWrite::SetField {
                block: page.clone(),
                field: field(org_props::FILE_PROPERTIES),
                value: new.properties.remove(org_props::FILE_PROPERTIES),
            }]
        }
        (HolonOp::PageShown, _) => {
            let old = page_shown(&store.mem.subtree(page)[0].block);
            vec![BlockWrite::SetField {
                block: page.clone(),
                field: field(SHOWN),
                value: new_head(&old, other, word.to_string()).map(Value::String),
            }]
        }
        (HolonOp::PagePlain, _) if is_org() => {
            let own = &store.mem.subtree(page)[0].block;
            // No word of the ledger: no file shows it.
            let new = match other % 4 {
                0 => vec![(SHOWN, Value::String(format!("plain{}", &word[1..])))],
                1 => vec![
                    (STATE, Value::String("TODO".into())),
                    (
                        org_props::TASK_STATE_CATEGORY,
                        Value::String("active".into()),
                    ),
                ],
                2 => vec![(org_props::PRIORITY, Value::Integer(1 + other as i64 % 3))],
                _ => vec![(org_props::DEADLINE, Value::String(DAY.into()))],
            };
            let goes = own.properties.contains_key(new[0].0) && other / 4 % 3 == 2;
            new.into_iter()
                .map(|(key, value)| BlockWrite::SetField {
                    block: page.clone(),
                    field: field(key),
                    value: (!goes).then_some(value),
                })
                .collect()
        }
        (HolonOp::PageTop, _) => {
            let old = &store.mem.subtree(page)[0].block;
            let top = new_head(&page_top(old), other, format!("{TOP}{word}"));
            let rest = old.content.lines().filter(|l| !l.starts_with(TOP));
            let lines: Vec<&str> = rest.chain(top.as_deref()).collect();
            vec![BlockWrite::SetField {
                block: page.clone(),
                field: BlockWriteField::Content,
                value: Some(Value::String(lines.join("\n"))),
            }]
        }
        (HolonOp::BoldWord, Some(t)) if !is_bad(&t.block.content) => {
            holon_edits_line(&t.block, None, LineOp::Bold, other, word).unwrap()?
        }
        (HolonOp::CutWords, Some(t)) if is_org() => {
            if is_bad(&t.block.content) {
                return None;
            }
            holon_edits_line(&t.block, None, LineOp::CutWords, other, word).unwrap()?
        }
        (HolonOp::CutWords, Some(t)) => {
            if t.block.content.is_empty() {
                return None;
            }
            vec![BlockWrite::SetField {
                block: t.block.id.clone(),
                field: BlockWriteField::Content,
                value: Some(Value::String(String::new())),
            }]
        }
        // An edit at one end leaves the marks of the rest.
        (HolonOp::Prepend | HolonOp::Append | HolonOp::EditLast | HolonOp::CutLast, Some(t))
            if is_org() && t.block.marks.is_some() && !is_bad(&t.block.content) =>
        {
            let op = match op {
                HolonOp::Prepend => LineOp::WordsInFront,
                HolonOp::Append => LineOp::WordsBehind,
                HolonOp::EditLast => LineOp::LastWord,
                _ => LineOp::CutLast,
            };
            holon_edits_line(&t.block, None, op, other, word).unwrap()?
        }
        (HolonOp::EditBold | HolonOp::Middle, Some(t)) if is_org() => {
            if is_bad(&t.block.content) {
                return None;
            }
            let ops = match op {
                HolonOp::Middle => [LineOp::Middle; 2],
                _ => mark_ops(other),
            };
            ops.into_iter()
                .find_map(|op| holon_edits_line(&t.block, None, op, other, word).unwrap())?
        }
        (HolonOp::ClearShown, Some(t)) => {
            t.block.properties.get(SHOWN)?;
            vec![BlockWrite::SetField {
                block: t.block.id.clone(),
                field: field(SHOWN),
                value: None,
            }]
        }
        (HolonOp::SetTask, Some(t)) if is_org() => {
            if is_bad(&t.block.content) {
                return None;
            }
            holon_edits_line(&t.block, None, keyword_op(other), other, word).unwrap()?
        }
        (HolonOp::BringBack, _) => {
            let gone: Vec<&StoredBlock> = store.mem.deleted.values().collect();
            let mut line = gone.get(at % gone.len().max(1)).copied()?.clone();
            let live = |id: &EntityUri| lines.iter().find(|l| l.block.id == *id);
            let old = line.place.clone();
            if old.parent != *page && live(&old.parent).is_none() {
                line.place.parent = page.clone();
            }
            line.place.after = old
                .after
                .filter(|a| live(a).is_some_and(|a| a.place.parent == line.place.parent));
            line.block.parent_id = line.place.parent.clone();
            vec![BlockWrite::Create {
                block: Box::new(line),
                moved_from: None,
            }]
        }
        (HolonOp::Prepend | HolonOp::Append | HolonOp::EditLast | HolonOp::CutLast, Some(t)) => {
            vec![BlockWrite::SetField {
                block: t.block.id.clone(),
                field: BlockWriteField::Content,
                value: Some(Value::String(match op {
                    HolonOp::Prepend => format!("{word} {}", t.block.content),
                    HolonOp::Append => with_more(&t.block.content, word),
                    HolonOp::EditLast => with_last(&t.block.content, word),
                    _ => t.block.content.rsplit_once(' ')?.0.to_string(),
                })),
            }]
        }
        (
            HolonOp::Edit
            | HolonOp::EditBad
            | HolonOp::EditBold
            | HolonOp::FirstText
            | HolonOp::LongText
            | HolonOp::Middle,
            Some(t),
        ) => {
            if !matches!(op, HolonOp::FirstText | HolonOp::Middle) {
                let shown = t.block.properties.get(SHOWN).and_then(shown_part);
                keep_mark(word, &t.block.content, shown.as_deref());
            }
            vec![BlockWrite::SetField {
                block: t.block.id.clone(),
                field: BlockWriteField::Content,
                value: Some(Value::String(if op == HolonOp::EditBad {
                    bad_line_text(word)
                } else if op == HolonOp::FirstText {
                    format!("w{}", at + 1)
                } else if op == HolonOp::EditBold {
                    format!("*{word}*")
                } else if op == HolonOp::LongText {
                    long_text(word)
                } else if op == HolonOp::Middle {
                    in_the_middle(&t.block.content, word)
                } else {
                    word.to_string()
                })),
            }]
        }
        (HolonOp::MoveUnder, Some(t)) => {
            let subtree: Vec<_> = store
                .mem
                .subtree(&t.block.id)
                .into_iter()
                .map(|b| b.block.id)
                .collect();
            let targets: Vec<&StoredBlock> = lines
                .iter()
                .filter(|l| !subtree.contains(&l.block.id))
                .collect();
            if targets.is_empty() {
                return None;
            }
            let under = &targets[other % targets.len()].block.id;
            vec![BlockWrite::Move {
                block: t.block.id.clone(),
                place: Place {
                    parent: under.clone(),
                    after: None,
                },
            }]
        }
        (HolonOp::MoveBlock { n, to }, Some(_)) => {
            let depths = depths();
            let (block, at, depth) = plan(&depths, n, to, at, other)?;
            let base = depths[block.start];
            let mut rest: Vec<(usize, &StoredBlock)> = depths.iter().copied().zip(&lines).collect();
            let moved: Vec<_> = rest.drain(block).filter(|(d, _)| *d == base).collect();
            let above = rest[..at].iter().rev().find(|(d, _)| *d < depth);
            let parent = above.map_or(page, |(_, l)| &l.block.id).clone();
            let mut after = rest[..at]
                .iter()
                .rev()
                .take_while(|(d, _)| *d >= depth)
                .find(|(d, _)| *d == depth)
                .map(|(_, l)| l.block.id.clone());
            let mut step = |(_, line): (usize, &StoredBlock)| BlockWrite::Move {
                block: line.block.id.clone(),
                place: Place {
                    parent: parent.clone(),
                    after: after.replace(line.block.id.clone()),
                },
            };
            moved.into_iter().map(&mut step).collect()
        }
        (HolonOp::DeleteBlock(n), Some(_)) => {
            let depths = depths();
            let block = pick_block(&depths, n, at)?;
            let top = |i: &usize| depths[*i] == depths[block.start];
            let gone = block.clone().filter(top);
            gone.map(|i| BlockWrite::Delete(lines[i].block.id.clone()))
                .collect()
        }
        (HolonOp::AddBlock(_), target) => {
            let parent = target.map_or(page, |t| &t.place.parent);
            let mut after = target.map(|t| t.block.id.clone());
            let mut line = |word: &str| {
                let place = Place {
                    parent: parent.clone(),
                    after: after.replace(EntityUri::block(&format!("u{}", &word[1..]))),
                };
                word_line(word, place)
            };
            word.split(' ').map(&mut line).collect()
        }
        (HolonOp::AddAfter, Some(t)) => vec![new_line(Place {
            parent: t.place.parent.clone(),
            after: Some(t.block.id.clone()),
        })],
        (HolonOp::AddChild, Some(t)) => vec![new_line(Place {
            parent: t.block.id.clone(),
            after: None,
        })],
        (HolonOp::AddAfter | HolonOp::AddChild, None) => vec![new_line(Place {
            parent: page.clone(),
            after: None,
        })],
        (HolonOp::Delete, Some(t)) => vec![BlockWrite::Delete(t.block.id.clone())],
        (HolonOp::Move, Some(t)) => {
            let subtree: Vec<_> = store
                .mem
                .subtree(&t.block.id)
                .into_iter()
                .map(|b| b.block.id)
                .collect();
            let places: Vec<&StoredBlock> = lines
                .iter()
                .filter(|l| !subtree.contains(&l.block.id))
                .collect();
            let place = match places.get(other % (places.len() + 1)) {
                Some(after) => Place {
                    parent: after.place.parent.clone(),
                    after: Some(after.block.id.clone()),
                },
                None => Place {
                    parent: page.clone(),
                    after: None,
                },
            };
            if place == t.place {
                return None;
            }
            vec![BlockWrite::Move {
                block: t.block.id.clone(),
                place,
            }]
        }
        (
            HolonOp::SetShown
            | HolonOp::SetHidden
            | HolonOp::SetPart
            | HolonOp::SetUnseen
            | HolonOp::SetTask,
            Some(t),
        ) => {
            vec![BlockWrite::SetField {
                block: t.block.id.clone(),
                field: field(if op == HolonOp::SetHidden {
                    hidden()
                } else {
                    SHOWN
                }),
                value: Some(match op {
                    HolonOp::SetPart => Value::String(format!("{word}~more")),
                    HolonOp::SetUnseen => Value::Integer(7),
                    HolonOp::SetTask => Value::String(format!("!{word}")),
                    _ => Value::String(word.to_string()),
                }),
            }]
        }
        (HolonOp::BoldWord | HolonOp::PageSecond | HolonOp::PagePlain, Some(_)) | (_, None) => {
            return None;
        }
    };
    // Holon changes a text with its marks, and a keyword with its category.
    if let (
        [
            BlockWrite::SetField {
                block,
                field: changed,
                value,
            },
        ],
        Some(t),
    ) = (writes.as_slice(), target)
        && *block == t.block.id
    {
        let set = |key: &str, value| BlockWrite::SetField {
            block: block.clone(),
            field: field(key),
            value,
        };
        // In org the new text of an edit has no mark.
        let marks = |text: &str| if is_org() { None } else { marks_of(text) };
        let more: Vec<BlockWrite> = match (changed.as_str(), value) {
            ("content", Some(Value::String(text))) if marks(text) != t.block.marks => {
                vec![set(
                    "marks",
                    marks(text).map(|m| Value::String(holon_api::marks_to_json(&m))),
                )]
            }
            (SHOWN, value) if !is_org() => {
                let task = task_of(value.as_ref()).into_iter();
                task.filter(|(key, v)| t.block.properties.get(*key) != v.as_ref())
                    .map(|(key, v)| set(key, v))
                    .collect()
            }
            _ => Vec::new(),
        };
        writes.extend(more);
    }
    Some(writes)
}

/// A program that opened `opened`, last saved `read` and now has `shows`.
pub fn buffer(inode: u64, opened: &str, read: &str, shows: &str) -> Buffer {
    let text = |lines: &str| format!("#+ID: p1\n#+TITLE: page\n{lines}");
    Buffer {
        read: text(read),
        text: text(shows),
        undo: None,
        opened_at: 0,
        opened: text(opened),
        holon_since: BTreeSet::new(),
        holon_values: BTreeSet::new(),
        typed: BTreeSet::new(),
        inode,
        program: inode as usize,
        read_cut: false,
        cut: Vec::new(),
    }
}

/// Only the third text brings a second line; the simulation makes no such red
/// for the others, so the forms are called directly.
#[test]
fn a_word_stands_beside_its_line_only_when_the_program_took_its_id_and_typed() {
    for (text, twice) in [
        ("- w2 w7 <<l2>>\n", false),
        ("- w2\n", false),
        ("- w2 w7\n", true),
        ("- w7\n", false),
        ("- w2 <<l2>>\n- w2 w7\n", false),
    ] {
        let words = buffer(1, "- w2 <<l2>>\n", "- w2 <<l2>>\n", text).typed_beside_taken_id();
        let expected = BTreeSet::from_iter(twice.then(|| "w2".to_string()));
        assert_eq!(words, expected, "{text}");
    }
}

/// The four texts are the whole space of one changed line: with and without a
/// new line beside it, at the same and at another depth.
#[test]
fn only_another_number_of_bare_lines_lets_the_old_one_stand() {
    let text = |bare: &[(usize, &str)]| {
        let mut out = "#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n".to_string();
        for (depth, line) in bare {
            out += &format!("{}- {line}\n", "  ".repeat(*depth));
        }
        out
    };
    let old = text(&[(0, "w3")]);
    let stands = |new: &[(usize, &str)]| Buffer::bare_lines_of_another_number(&old, &text(new));
    let w3 = words_in("w3");
    assert_eq!(stands(&[(0, "w3 w5")]), BTreeSet::new());
    assert_eq!(stands(&[(0, "w3 w5"), (0, "w6")]), w3);
    assert_eq!(stands(&[(1, "w3 w5")]), w3);
    assert_eq!(stands(&[(0, "w3"), (0, "w6")]), BTreeSet::new());
}

/// The old text has w3 with its id; each new text is one form of that place:
/// only one line without an id, at its depth and with more words, lets the old
/// line stand.
#[test]
fn only_one_longer_bare_line_at_its_place_lets_a_line_with_an_id_stand() {
    let text =
        |lines: &str| format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n  - w2 <<l2>>\n{lines}");
    let old = text("- w3 <<l3>>\n- w6 <<l6>>\n");
    let opened = text("- w3\n- w6 <<l6>>\n");
    let stands = |lines: &str| Buffer::changed_line_without_its_id(&old, &text(lines), &[&opened]);
    assert_eq!(stands("- w3 w5\n- w6 <<l6>>\n"), words_in("w3"));
    let had_the_id = Buffer::changed_line_without_its_id(
        &old,
        &text("- w3 w5\n- w6 <<l6>>\n"),
        &[&opened, &old],
    );
    assert_eq!(had_the_id, BTreeSet::new());
    for lines in [
        "- w3 w5 <<l3>>\n- w6 <<l6>>\n",
        "- w3\n- w6 <<l6>>\n",
        "- w5\n- w6 <<l6>>\n",
        "  - w3 w5\n- w6 <<l6>>\n",
        "- w3 w5\n- w7\n- w6 <<l6>>\n",
        "- w3 w5 <<l9>>\n- w6 <<l6>>\n",
        "- w6 <<l6>>\n- w3 w5\n",
        "- w6 <<l6>>\n",
    ] {
        assert_eq!(stands(lines), BTreeSet::new(), "{lines}");
    }
    let changed = text("- w3 w5\n- w6 <<l6>>\n");
    assert_eq!(
        Buffer::changed_line_without_its_id(&opened, &changed, &[&opened]),
        BTreeSet::new()
    );
}

/// The old line stood behind another line and goes to the top of the page. The
/// texts are the whole space of one line there: the same, changed or another
/// one, with and without a line at the old place.
#[test]
fn a_bare_line_changed_at_another_place_lets_the_old_one_stand() {
    let text = |top: &str, depth: usize, behind: Option<&str>| {
        let behind = behind.map(|line| format!("{}- {line}\n", "  ".repeat(depth)));
        let behind = behind.unwrap_or_default();
        format!("#+ID: p1\n#+TITLE: page\n{top}- w1 <<l1>>\n{behind}")
    };
    for depth in [0, 1] {
        let old = text("", depth, Some("w3"));
        let stands = |top: &str, behind| {
            Buffer::bare_lines_of_another_number(&old, &text(top, depth, behind))
        };
        assert_eq!(stands("- w3 w7\n", None), words_in("w3"));
        assert_eq!(stands("- w3\n", None), BTreeSet::new());
        assert_eq!(stands("- w6\n", None), BTreeSet::new());
        assert_eq!(stands("", None), BTreeSet::new());
        for behind in ["w3", "w9", "w3 w9"] {
            for top in ["- w3 w7\n", "- w3\n", "- w6\n", ""] {
                assert_eq!(stands(top, Some(behind)), BTreeSet::new(), "{top}{behind}");
            }
        }
    }
}

/// The old text of the slot has the line w2 and its pasted copy w4, and the
/// store has the copy as the line n. Each other row is a form in which no word
/// stands two times, or stands so for another reason.
#[test]
fn only_a_copy_that_keeps_the_id_alone_stands_beside_its_new_line() {
    let page = super::case::page_id();
    let text = |lines: &str| format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n{lines}");
    let twice = "- w2 <<l2>>\n- w4 <<l2>>\n";
    let taken_in = "- w2 <<l2>>\n- w4 <<n>>\n";
    for (what, old, new, store, words) in [
        ("the copy alone", twice, "- w4 <<l2>>\n", taken_in, "w4"),
        (
            "the copy above its line",
            "- w4 <<l2>>\n- w2 <<l2>>\n",
            "- w4 <<l2>>\n",
            "- w4 <<n>>\n- w2 <<l2>>\n",
            "w4",
        ),
        ("one more word", twice, "- w4 w6 <<l2>>\n", taken_in, "w4"),
        (
            "Holon deleted the line",
            twice,
            "- w4 <<l2>>\n",
            "- w4 <<n>>\n",
            "w4",
        ),
        (
            "the copy has the old word too",
            "- w2 <<l2>>\n- w2 w4 <<l2>>\n",
            "- w2 w4 <<l2>>\n",
            "- w2 <<l2>>\n- w2 w4 <<n>>\n",
            "w2 w4",
        ),
        ("both stay", twice, twice, taken_in, ""),
        ("the line alone", twice, "- w2 <<l2>>\n", taken_in, ""),
        ("another word", twice, "- w6 <<l2>>\n", taken_in, ""),
        ("no id in the new text", twice, "- w4\n", taken_in, ""),
        ("both gone", twice, "", taken_in, ""),
        (
            "the copy had no id",
            "- w2 <<l2>>\n- w4\n",
            "- w4\n",
            taken_in,
            "",
        ),
        (
            "the id stood one time",
            "- w2 <<l2>>\n",
            "- w4 <<l2>>\n",
            taken_in,
            "",
        ),
        (
            "Holon changed the new line",
            twice,
            "- w4 <<l2>>\n",
            "- w2 <<l2>>\n- w5 <<n>>\n",
            "",
        ),
        (
            "Holon deleted the new line",
            twice,
            "- w4 <<l2>>\n",
            "- w2 <<l2>>\n",
            "",
        ),
        (
            "the line has the word already",
            twice,
            "- w4 <<l2>>\n",
            "- w4 <<l2>>\n- w4 <<n>>\n",
            "",
        ),
    ] {
        let store = Rows::of_text(&text(store), &page).unwrap();
        let found = Buffer::copy_that_takes_the_id(&text(old), &text(new), &store);
        assert_eq!(found, words_in(words), "{what}");
    }
}
