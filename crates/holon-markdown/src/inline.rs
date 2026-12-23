//! Syntax-neutral inline scanner for the markdown flavors (Obsidian + LogSeq).
//!
//! Produces a `(content, marks, tags)` triple from one block's raw inline text:
//! `content` is the display text with delimiters stripped, `marks` are
//! `MarkSpan`s over **Unicode-scalar offsets** into `content` (matching Loro's
//! `LoroText::mark` API and the SQL `marks` column), and `tags` are the
//! `#tag` / `#[[multi word]]` names hoisted to the block's tag edge field.
//!
//! Emphasis follows CommonMark 0.31, section 6.2; `~~` and `==` follow the
//! same flanking rule. Markup inside the label of a link stays text.
//!
//! Parse, don't validate: the scanner is total. Anything it does not recognize
//! is emitted verbatim into `content` (never dropped) — the fail-loud
//! disclosure for *whole-block* unsupported constructs (callouts, embeds,
//! queries) happens one layer up in the block parsers.

use std::collections::HashMap;

use holon_api::inline_mark::EntityRef;
use holon_api::inline_mark::InlineMark;
use holon_api::inline_mark::MarkSpan;

use crate::build::FenceSearch;
use crate::build::block_id;

/// Result of scanning one block's inline text.
pub struct InlineParse {
    pub content: String,
    pub marks: Vec<MarkSpan>,
    /// `#tag` / `#[[multi word]]` names, in first-seen order.
    pub tags: Vec<String>,
}

/// Answers "next occurrence of this needle at or after `from`" in O(1) after
/// one O(n) pass per distinct needle, so a line of unmatched openers costs
/// O(n), not O(n^2).
#[derive(Default)]
pub struct NextIndex {
    tables: Vec<(Vec<char>, Vec<usize>)>,
}

impl NextIndex {
    /// `src` must be the same text on every call of one index.
    pub fn find(&mut self, src: &[char], needle: &[char], from: usize) -> Option<usize> {
        assert!(!needle.is_empty(), "an empty needle matches everywhere");
        let table = match self.tables.iter().position(|(n, _)| n == needle) {
            Some(t) => &self.tables[t].1,
            None => {
                let mut next = vec![NONE; src.len() + 1];
                for p in (0..src.len()).rev() {
                    next[p] = if src[p..].starts_with(needle) {
                        p
                    } else {
                        next[p + 1]
                    };
                }
                self.tables.push((needle.to_vec(), next));
                &self.tables.last().expect("just pushed").1
            }
        };
        table.get(from).copied().filter(|&p| p != NONE)
    }
}

const NONE: usize = usize::MAX;

/// A run of one emphasis character that no code span, link or tag contains.
struct Run {
    mark: char,
    /// Length in the source.
    len: usize,
    /// The part that no mark has used yet: position in `Scanner::out`, length.
    at: usize,
    left: usize,
    opens: bool,
    closes: bool,
}

impl Run {
    /// Whether `closer` ends the emphasis that `self` starts.
    fn pairs_with(&self, closer: &Run) -> bool {
        let both_ways = self.closes || closer.opens;
        let sum_of_three = (self.len + closer.len) % 3 == 0 && self.len % 3 != 0;
        self.mark == closer.mark && !(matches!(self.mark, '*' | '_') && both_ways && sum_of_three)
    }
}

struct Scanner {
    src: Vec<char>,
    next: NextIndex,
    /// The starts of the backtick runs in `src`, by length.
    code_runs: HashMap<usize, Vec<usize>>,
    i: usize,
    /// The scanned part of `src` with all emphasis characters still in it;
    /// `marks` index into it.
    out: Vec<char>,
    marks: Vec<MarkSpan>,
    /// The finished text of the block and its marks.
    content: Vec<char>,
    content_marks: Vec<MarkSpan>,
    runs: Vec<Run>,
    /// Where in `src` the last run ends that can open emphasis.
    opened_at: Option<usize>,
    tags: Vec<String>,
    seen_tags: std::collections::HashSet<String>,
}

impl Scanner {
    /// Keeps first-seen order; membership is O(1) so a line of distinct tags
    /// stays linear.
    fn push_tag(&mut self, name: &str) {
        if self.seen_tags.insert(name.to_string()) {
            self.tags.push(name.to_string());
        }
    }

    /// Copy the source up to `end` as it is.
    fn copy_to(&mut self, end: usize) {
        self.out.extend_from_slice(&self.src[self.i..end]);
        self.i = end;
    }

    /// Find the char index of the next occurrence of `needle` at or after
    /// `from`.
    fn find(&mut self, needle: &[char], from: usize) -> Option<usize> {
        self.next.find(&self.src, needle, from)
    }

    fn starts_with(&self, needle: &[char]) -> bool {
        self.src[self.i..].starts_with(needle)
    }

    fn text(&self, from: usize, to: usize) -> String {
        self.src[from..to].iter().collect()
    }

    /// Emit a link whose source ends at `end`. Without a label or a target
    /// nothing would show or lead anywhere, so its source stays text.
    fn link(&mut self, label: String, target: EntityRef, end: usize) {
        let leads_nowhere = matches!(&target, EntityRef::Name { name } if name.is_empty());
        if label.trim().is_empty() || leads_nowhere {
            return self.copy_to(end);
        }
        let start = self.out.len();
        self.out.extend(label.chars());
        self.marks.push(MarkSpan::new(
            start,
            self.out.len(),
            InlineMark::Link { target, label },
        ));
        self.i = end;
    }

    /// The `](` and the `)` of a Markdown link whose label starts at `from`.
    fn md_link(&mut self, from: usize) -> Option<(usize, usize)> {
        let label_end = self.find(&[']'], from)?;
        if self.src.get(label_end + 1) != Some(&'(') {
            return None;
        }
        Some((label_end, self.find(&[')'], label_end + 2)?))
    }

    /// A `#tag` is a tag only at a word boundary (start of block, after
    /// whitespace, an opening bracket or an emphasis opener), never mid-word
    /// (`C#`, `foo#bar`).
    fn at_tag_boundary(&self) -> bool {
        if self.i == 0 || self.opened_at == Some(self.i) {
            return true;
        }
        let prev = self.src[self.i - 1];
        prev.is_whitespace() || prev == '(' || prev == '['
    }

    fn push_run(&mut self) {
        let (mark, start) = (self.src[self.i], self.i);
        let at = self.out.len();
        let end = run_end(&self.src, start);
        self.copy_to(end);
        let len = end - start;
        if matches!(mark, '~' | '=') && len != 2 {
            return;
        }
        let before = start.checked_sub(1).map_or(' ', |p| self.src[p]);
        let after = self.src.get(end).copied().unwrap_or(' ');
        let left = !after.is_whitespace()
            && (!is_punctuation(after) || before.is_whitespace() || is_punctuation(before));
        let right = !before.is_whitespace()
            && (!is_punctuation(before) || after.is_whitespace() || is_punctuation(after));
        let in_word = mark == '_';
        let opens = left && (!in_word || !right || is_punctuation(before));
        let closes = right && (!in_word || !left || is_punctuation(after));
        if opens {
            self.opened_at = Some(end);
        }
        self.runs.push(Run {
            mark,
            len,
            at,
            left: len,
            opens,
            closes,
        });
    }

    /// Pair the runs of `src` and move `out` to the content, without the
    /// characters that a mark uses.
    fn finish_text(&mut self) {
        let mut runs = std::mem::take(&mut self.runs);
        let mut used = vec![false; self.out.len()];
        let mut openers: Vec<usize> = Vec::new();
        // For each kind of closer: no run before this one opens for it. This
        // keeps the time linear.
        let mut searched: HashMap<(char, bool, usize), usize> = HashMap::new();
        for n in 0..runs.len() {
            let (before, rest) = runs.split_at_mut(n);
            let run = &mut rest[0];
            let kind = (run.mark, run.opens, run.len % 3);
            while run.closes && run.left > 0 {
                let from = searched.get(&kind).copied().unwrap_or(0);
                let found = openers
                    .iter()
                    .rposition(|&o| o < from || before[o].pairs_with(run))
                    .filter(|&at| openers[at] >= from);
                let Some(found) = found else {
                    searched.insert(kind, n);
                    break;
                };
                openers.truncate(found + 1);
                let opener = &mut before[openers[found]];
                let len = if opener.left >= 2 && run.left >= 2 {
                    2
                } else {
                    1
                };
                opener.left -= len;
                let start = opener.at + opener.left;
                used[start..start + len].fill(true);
                used[run.at..run.at + len].fill(true);
                self.marks
                    .push(MarkSpan::new(start, run.at, emphasis(run.mark, len)));
                run.at += len;
                run.left -= len;
                if opener.left == 0 {
                    openers.pop();
                }
            }
            if run.opens && run.left > 0 {
                openers.push(n);
            }
        }

        let mut new_at = Vec::with_capacity(used.len() + 1);
        for (c, used) in self.out.drain(..).zip(used) {
            new_at.push(self.content.len());
            if !used {
                self.content.push(c);
            }
        }
        new_at.push(self.content.len());
        self.marks.sort_by_key(|m| m.start);
        let marks = self.marks.drain(..);
        self.content_marks
            .extend(marks.map(|m| MarkSpan::new(new_at[m.start], new_at[m.end], m.mark)));
    }
}

fn emphasis(mark: char, len: usize) -> InlineMark {
    match (mark, len) {
        ('*' | '_', 1) => InlineMark::Italic,
        ('*' | '_', 2) => InlineMark::Bold,
        ('~', 2) => InlineMark::Strike,
        // No highlight mark exists, so `==` maps to the nearest one.
        ('=', 2) => InlineMark::Underline,
        _ => unreachable!("no emphasis of {len} `{mark}`"),
    }
}

/// Every character that is no letter, digit or whitespace. That includes a
/// separate accent (U+0301), which is no punctuation in CommonMark, so
/// emphasis beside one can differ from CommonMark.
fn is_punctuation(c: char) -> bool {
    !c.is_alphanumeric() && !c.is_whitespace()
}

/// The end of the run of equal characters that starts at `start`.
fn run_end(src: &[char], start: usize) -> usize {
    let same = src[start..].iter().take_while(|c| **c == src[start]);
    start + same.count()
}

fn code_runs(src: &[char]) -> HashMap<usize, Vec<usize>> {
    let mut runs: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut i = 0;
    while i < src.len() {
        let end = run_end(src, i);
        if src[i] == '`' {
            runs.entry(end - i).or_default().push(i);
        }
        i = end;
    }
    runs
}

/// Scan one block's inline text. A closed code fence in it is copied as it is.
pub fn scan_inline(text: &str) -> InlineParse {
    let mut s = Scanner {
        src: Vec::new(),
        next: NextIndex::default(),
        code_runs: HashMap::new(),
        i: 0,
        out: Vec::new(),
        marks: Vec::new(),
        content: Vec::new(),
        content_marks: Vec::new(),
        runs: Vec::new(),
        opened_at: None,
        tags: Vec::new(),
        seen_tags: Default::default(),
    };
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut fences = FenceSearch::default();
    let (mut n, mut at, mut scanned) = (0, 0, 0);
    while n < lines.len() {
        let below = lines[n + 1..].iter().copied();
        let fence = fences.lines_below(lines[n], below).map_or(0, |b| b + 1);
        let end = n + fence.max(1);
        let start = at;
        at += lines[n..end].iter().map(|l| l.len()).sum::<usize>();
        if fence > 0 {
            scan_text(&mut s, &text[scanned..start]);
            s.content.extend(text[start..at].chars());
            scanned = at;
        }
        n = end;
    }
    scan_text(&mut s, &text[scanned..]);

    InlineParse {
        content: s.content.into_iter().collect(),
        marks: s.content_marks,
        tags: s.tags,
    }
}

fn scan_text(s: &mut Scanner, text: &str) {
    s.src = text.chars().collect();
    s.next = NextIndex::default();
    s.code_runs = code_runs(&s.src);
    s.i = 0;
    s.opened_at = None;
    while s.i < s.src.len() {
        let at = s.i;

        // --- `\*`: an escaped character is no markup.
        if s.src[at] == '\\' && s.src.get(at + 1).is_some_and(char::is_ascii_punctuation) {
            s.copy_to(at + 2);
            continue;
        }

        // --- Code span: closed by a backtick run of the same length.
        if s.src[at] == '`' {
            let inner = run_end(&s.src, at);
            let close = s.code_runs.get(&(inner - at)).and_then(|starts| {
                let next = starts.partition_point(|start| *start < inner);
                starts.get(next).copied()
            });
            match close {
                Some(close) => {
                    s.i = inner;
                    let start = s.out.len();
                    s.copy_to(close);
                    s.marks
                        .push(MarkSpan::new(start, s.out.len(), InlineMark::Code));
                    s.i = close + (inner - at);
                }
                None => s.copy_to(inner),
            }
            continue;
        }

        // --- Embed `![[...]]` and image `![alt](url)` in a line of text: no
        //     mark shows them, so their source stays.
        if s.starts_with(&['!', '[']) {
            let end = if s.starts_with(&['!', '[', '[']) {
                s.find(&[']', ']'], at + 3).map(|close| close + 2)
            } else {
                s.md_link(at + 2).map(|(_, close)| close + 1)
            };
            // `![[` without an end is no wikilink either.
            let opener = run_end(&s.src, at + 1).min(at + 3);
            s.copy_to(end.unwrap_or(opener));
            continue;
        }

        // --- Wikilink `[[target]]` / `[[target|alias]]` / `[[target#h]]`
        if s.starts_with(&['[', '[']) {
            if let Some(close) = s.find(&[']', ']'], at + 2) {
                let inner = s.text(at + 2, close);
                let (target, label) = inner.split_once('|').unwrap_or((&inner, &inner));
                s.link(label.trim().to_string(), wikilink_target(target), close + 2);
                continue;
            }
        }

        // --- Block ref `((uuid))`; an inner that is no block id stays text.
        if s.starts_with(&['(', '(']) {
            if let Some(close) = s.find(&[')', ')'], at + 2) {
                let raw = s.text(at + 2, close);
                if !raw.trim().is_empty() {
                    match block_id(raw.trim()) {
                        Ok(id) => {
                            s.link(format!("(({raw}))"), EntityRef::from_uri(&id), close + 2);
                        }
                        Err(_) => s.copy_to(close + 2),
                    }
                    continue;
                }
            }
        }

        // --- Markdown link `[text](url)`
        if s.starts_with(&['[']) && !s.starts_with(&['[', '[']) {
            if let Some((label_end, close)) = s.md_link(at + 1) {
                let target = md_link_target(&s.text(label_end + 2, close));
                s.link(s.text(at + 1, label_end), target, close + 1);
                continue;
            }
        }

        // --- Tag `#[[multi word]]` or `#tag`; its source stays in the text.
        if s.src[at] == '#' && s.at_tag_boundary() {
            if s.starts_with(&['#', '[', '[']) {
                if let Some(close) = s.find(&[']', ']'], at + 3) {
                    let name = s.text(at + 3, close);
                    if !name.trim().is_empty() {
                        s.push_tag(name.trim());
                        s.copy_to(close + 2);
                        continue;
                    }
                }
            }
            let name: String = s.src[at + 1..]
                .iter()
                .take_while(|c| is_tag_char(**c))
                .collect();
            if is_valid_tag(&name) {
                s.push_tag(&name);
                s.copy_to(at + 1 + name.chars().count());
                continue;
            }
        }

        if matches!(s.src[at], '*' | '_' | '~' | '=') {
            s.push_run();
            continue;
        }

        s.copy_to(at + 1);
    }
    s.finish_text();
}

fn wikilink_target(target: &str) -> EntityRef {
    // Strip anchor for the name; dangling by default (lazy page-create,
    // links-ruling).
    let name = target.split('#').next().unwrap_or(target).trim();
    EntityRef::Name {
        name: name.to_string(),
    }
}

fn md_link_target(url: &str) -> EntityRef {
    let u = url.trim();
    if u.starts_with("http://") || u.starts_with("https://") || u.starts_with("mailto:") {
        return EntityRef::External { url: u.to_string() };
    }
    // A relative markdown link into the vault — treat as a dangling name ref.
    let path = if u.contains("://") {
        u.to_string()
    } else {
        percent_decoded(u)
    };
    let name = path
        .strip_suffix(".md")
        .or_else(|| path.strip_suffix(".org"))
        .unwrap_or(&path);
    EntityRef::Name {
        name: name.to_string(),
    }
}

/// `text` with each `%XX` sequence that spells a UTF-8 character decoded. Any
/// other `%` stays as it is.
fn percent_decoded(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(percent) = rest.find('%') {
        out.push_str(&rest[..percent]);
        rest = &rest[percent..];
        let bytes: Vec<u8> = rest
            .as_bytes()
            .chunks(3)
            .take(4)
            .map_while(|c| match c {
                [b'%', high, low] => {
                    let digit = |b: &u8| char::from(*b).to_digit(16);
                    Some((digit(high)? * 16 + digit(low)?) as u8)
                }
                _ => None,
            })
            .collect();
        let decoded = (1..=bytes.len())
            // ALLOW(ok): bytes that end inside a character are tried again with one more byte
            .find_map(|n| std::str::from_utf8(&bytes[..n]).ok().map(|c| (c, n * 3)));
        let (text, len) = decoded.unwrap_or(("%", 1));
        out.push_str(text);
        rest = &rest[len..];
    }
    out + rest
}

fn is_tag_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-' || c == '/'
}

fn is_valid_tag(name: &str) -> bool {
    // Obsidian rule: non-empty and contains at least one non-numeric char.
    !name.is_empty() && name.chars().any(|c| !c.is_ascii_digit())
}
