//! Headline subtrees and source blocks of org text as byte ranges.
//!
//! A headline's subtree is contiguous: from its headline line to the next
//! headline of the same or a higher level. A headline is identified by the
//! `:ID:` line of its own section (the text before its first child).

use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;

use anyhow::Context;
use anyhow::Result;
use holon_api::EntityUri;
use orgize::Org;
use orgize::SyntaxKind;
use orgize::ast::SourceBlock;
use orgize::rowan::ast::AstNode;

use crate::models::parse_header_args_from_str;
use crate::models::with_source_block;
use crate::parser::names_source_block;
use crate::parser::parse_doc_id_any_carrier;
use crate::parser::parse_org_file;
use crate::parser::split_file_drawer;

/// One headline line of an org text.
#[derive(Debug, Clone)]
struct Headline {
    /// Byte offset of the headline line.
    start: usize,
    /// Byte offset where its own section ends: the next headline of any level.
    section_end: usize,
    level: usize,
    id: Option<String>,
}

fn headline_level(line: &str) -> Option<usize> {
    let stars = line.bytes().take_while(|b| *b == b'*').count();
    if stars == 0 {
        return None;
    }
    match line.as_bytes().get(stars) {
        None | Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r') => Some(stars),
        _ => None,
    }
}

fn section_id(section: &str) -> Option<String> {
    section.lines().skip(1).find_map(|line| {
        let line = line.trim();
        let (key, value) = line.split_at_checked(4)?;
        (key.eq_ignore_ascii_case(":ID:") && !value.trim().is_empty())
            .then(|| value.trim().to_string())
    })
}

fn headlines(text: &str) -> Vec<Headline> {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if let Some(level) = headline_level(line) {
            starts.push((offset, level));
        }
        offset += line.len();
    }
    let mut out = Vec::with_capacity(starts.len());
    for (i, &(start, level)) in starts.iter().enumerate() {
        let section_end = starts.get(i + 1).map_or(text.len(), |(next, _)| *next);
        out.push(Headline {
            start,
            section_end,
            level,
            id: section_id(&text[start..section_end]),
        });
    }
    out
}

/// One source block of an org text.
#[derive(Debug, Clone)]
struct Source {
    /// From its `#+NAME:` line, when it has one, to its end.
    range: Range<usize>,
    /// The headline it stands below, `None` before the first one.
    owner: Option<usize>,
    /// Its `:id`, else the id that the parser mints from its place.
    id: Option<String>,
}

/// The source blocks of `text`, whose headlines are `all`.
fn sources(text: &str, all: &[Headline]) -> Vec<Source> {
    let (_, body) = split_file_drawer(text);
    let body_start = text.len() - body.len();
    let page = parse_doc_id_any_carrier(text);
    let mut out: Vec<Source> = Vec::new();
    let org = Org::parse(body);
    let blocks = org
        .document()
        .syntax()
        .descendants()
        .filter(|node| node.kind() == SyntaxKind::SECTION)
        .flat_map(|section| section.children())
        .filter_map(SourceBlock::cast);
    for block in blocks {
        let node = block.syntax();
        let first = node
            .prev_sibling()
            .filter(names_source_block)
            .unwrap_or_else(|| node.clone());
        let start = body_start + usize::from(first.text_range().start());
        let owner = all.partition_point(|h| h.start <= start).checked_sub(1);
        let index = out.iter().filter(|s| s.owner == owner).count();
        let authored = block
            .parameters()
            .and_then(|args| parse_header_args_from_str(args.as_ref()).remove("id"));
        let owner_id = owner.map_or(page.as_ref(), |at| all[at].id.as_ref());
        out.push(Source {
            range: start..body_start + usize::from(node.text_range().end()),
            owner,
            id: authored.or_else(|| owner_id.map(|id| format!("{id}::src::{index}"))),
        });
    }
    out
}

/// An org text with its headlines and source blocks.
struct Outline<'t> {
    text: &'t str,
    headlines: Vec<Headline>,
    sources: Vec<Source>,
}

impl<'t> Outline<'t> {
    fn of(text: &'t str) -> Self {
        let headlines = headlines(text);
        let sources = sources(text, &headlines);
        Self {
            text,
            headlines,
            sources,
        }
    }

    fn headline(&self, id: &str) -> Option<usize> {
        self.headlines
            .iter()
            .position(|h| h.id.as_deref() == Some(id))
    }

    fn source(&self, id: &str) -> Option<usize> {
        self.sources
            .iter()
            .position(|s| s.id.as_deref() == Some(id))
    }

    fn holds(&self, id: &str) -> bool {
        self.headline(id).is_some() || self.source(id).is_some()
    }

    fn source_text(&self, source: &Source) -> String {
        with_newline(&self.text[source.range.clone()])
    }

    /// The own section of headline `at` without its stars and without each
    /// source block that `goes` names.
    fn own_section(&self, at: usize, goes: impl Fn(&Source) -> bool) -> String {
        let line = &self.headlines[at];
        let mut from = line.start + line.level;
        let mut out = String::new();
        for source in self.sources.iter().filter(|s| s.owner == Some(at)) {
            if goes(source) {
                out.push_str(&self.text[from..source.range.start]);
                from = source.range.end;
            }
        }
        out.push_str(&self.text[from..line.section_end]);
        with_newline(&out)
    }
}

fn subtree_end(all: &[Headline], index: usize, text_len: usize) -> usize {
    let level = all[index].level;
    all[index + 1..]
        .iter()
        .find(|h| h.level <= level)
        .map_or(text_len, |h| h.start)
}

/// The byte range of the subtree whose headline carries `:ID: <bare_id>`.
pub fn subtree_range(text: &str, bare_id: &str) -> Option<Range<usize>> {
    let all = headlines(text);
    let index = all.iter().position(|h| h.id.as_deref() == Some(bare_id))?;
    Some(all[index].start..subtree_end(&all, index, text.len()))
}

/// The level of the headline that carries `:ID: <bare_id>`.
pub fn headline_level_of(text: &str, bare_id: &str) -> Option<usize> {
    headlines(text)
        .into_iter()
        .find(|h| h.id.as_deref() == Some(bare_id))
        .map(|h| h.level)
}

/// `section` with every headline shifted so its first headline is at `level`.
pub fn relevel(section: &str, level: usize) -> String {
    assert!(level >= 1, "an org headline has at least one star");
    let top = section
        .lines()
        .next()
        .and_then(headline_level)
        .unwrap_or_else(|| panic!("a subtree starts with a headline: {section:?}"));
    section
        .split_inclusive('\n')
        .map(|line| match headline_level(line) {
            Some(stars) => {
                let shifted = (stars + level)
                    .checked_sub(top)
                    .filter(|s| *s >= 1)
                    .unwrap_or_else(|| {
                        panic!("headline {line:?} is above the subtree's own headline")
                    });
                format!("{}{}", "*".repeat(shifted), &line[stars..])
            }
            None => line.to_string(),
        })
        .collect()
}

fn with_newline(text: &str) -> String {
    if text.is_empty() || text.ends_with('\n') {
        text.to_string()
    } else {
        format!("{text}\n")
    }
}

/// `text` without the subtree of `bare_id`, and that subtree.
pub fn cut_subtree(text: &str, bare_id: &str) -> Option<(String, String)> {
    let range = subtree_range(text, bare_id)?;
    let section = with_newline(&text[range.clone()]);
    let mut rest = text[..range.start].to_string();
    rest.push_str(&text[range.end..]);
    Some((rest, section))
}

/// `text` with `section` appended as a top-level subtree.
pub fn append_subtree(text: &str, section: &str) -> String {
    let mut out = with_newline(text);
    out.push_str(&with_newline(&relevel(section, 1)));
    out
}

/// `text` with `section` inserted as the first top-level subtree, after the
/// text before the first headline.
pub fn prepend_subtree(text: &str, section: &str) -> String {
    let at = headlines(text).first().map_or(text.len(), |h| h.start);
    let mut out = with_newline(&text[..at]);
    out.push_str(&with_newline(&relevel(section, 1)));
    out.push_str(&text[at..]);
    out
}

/// `text` with the headline of `bare_id` carrying the task keyword `keyword`
/// (none when empty) instead of whichever of `keywords` it carries.
pub fn set_headline_keyword(
    text: &str,
    bare_id: &str,
    keyword: &str,
    keywords: &[&str],
) -> Option<String> {
    let range = subtree_range(text, bare_id)?;
    let line_end = text[range.start..]
        .find('\n')
        .map_or(text.len(), |i| range.start + i);
    let line = &text[range.start..line_end];
    let stars = line.bytes().take_while(|b| *b == b'*').count();
    let rest = line[stars..].trim_start();
    let title = match rest.split_once(' ') {
        Some((first, after)) if keywords.contains(&first) => after,
        None if keywords.contains(&rest) => "",
        _ => rest,
    };
    let headline = if keyword.is_empty() {
        format!("{} {title}", "*".repeat(stars))
    } else {
        format!("{} {keyword} {title}", "*".repeat(stars))
    };
    let mut out = text[..range.start].to_string();
    out.push_str(headline.trim_end());
    out.push_str(&text[line_end..]);
    Some(out)
}

/// The text of the subtree of headline `top` on `disk` without each headline
/// and source block that `rendered` holds with the same text, and the blocks
/// that stay although `rendered` holds them.
fn without_rendered_blocks(
    disk: &Outline,
    top: usize,
    rendered: &Outline,
    bare_ids: &[String],
) -> (String, Vec<String>) {
    let end = subtree_end(&disk.headlines, top, disk.text.len());
    let mut kept = String::new();
    let mut twice = Vec::new();
    // The open headlines above: level on `disk`, level here, gone out.
    let mut above: Vec<(usize, usize, bool)> = Vec::new();
    let source_goes = |source: &Source| {
        source.id.as_ref().is_some_and(|id| {
            !bare_ids.contains(id)
                && rendered.source(id).is_some_and(|other| {
                    rendered.source_text(&rendered.sources[other]) == disk.source_text(source)
                })
        })
    };
    let lines = disk.headlines.iter().enumerate().skip(top);
    for (at, line) in lines.take_while(|(_, h)| h.start < end) {
        while above.last().is_some_and(|(level, ..)| *level >= line.level) {
            above.pop();
        }
        let level = match above.last() {
            None => line.level,
            Some((_, here, true)) => *here,
            Some((on_disk, here, false)) => here + line.level - on_disk,
        };
        let stay: Vec<&Source> = disk
            .sources
            .iter()
            .filter(|s| s.owner == Some(at) && !source_goes(s))
            .collect();
        let in_holon = line.id.as_ref().filter(|id| rendered.holds(id));
        let goes = stay.is_empty()
            && in_holon.is_some_and(|id| {
                !bare_ids.contains(id)
                    && rendered.headline(id).is_some_and(|other| {
                        rendered.own_section(other, |_| true) == disk.own_section(at, |_| true)
                    })
            });
        if !goes {
            kept.push_str(&"*".repeat(level));
            kept.push_str(&disk.own_section(at, source_goes));
            let stay = stay.iter().filter_map(|s| s.id.as_ref());
            twice.extend(in_holon.into_iter().cloned());
            twice.extend(stay.filter(|id| rendered.holds(id)).cloned());
        }
        above.push((line.level, level, goes));
    }
    (kept, twice)
}

fn refuse_twice(twice: &[String]) -> Result<()> {
    let twice: Vec<String> = twice.iter().map(|id| format!("block:{id}")).collect();
    anyhow::ensure!(
        twice.is_empty(),
        "the file holds {0} in a copy that is not the same as {0} in Holon. Remove {0} from that \
         copy in the file, or move it back in Holon",
        twice.join(", "),
    );
    Ok(())
}

/// `out` with the source block `at` of `disk` at the place `disk` gives it, or
/// in front of the text there that would take it in.
fn with_source(disk: &Outline, at: usize, out: &str) -> Result<String> {
    let source = &disk.sources[at];
    let placed = Outline::of(out);
    let mut level = usize::MAX;
    let owner = disk.headlines[..source.owner.map_or(0, |owner| owner + 1)]
        .iter()
        .rev()
        .filter(|h| {
            let is_above = h.level < level;
            level = level.min(h.level);
            is_above
        })
        .find_map(|h| placed.headline(h.id.as_ref()?));
    let before = disk.sources[..at]
        .iter()
        .rev()
        .filter_map(|s| placed.source(s.id.as_ref()?))
        .find(|before| placed.sources[*before].owner == owner);
    let first = placed.sources.iter().find(|s| s.owner == owner);
    let place = match (before, first) {
        (Some(before), _) => placed.sources[before].range.end,
        (None, Some(first)) => first.range.start,
        (None, None) => match owner {
            Some(owner) => placed.headlines[owner].section_end,
            None => placed.headlines.first().map_or(out.len(), |h| h.start),
        },
    };
    let before = with_newline(&out[..place]);
    let after = &out[place..];
    let end = with_source_block(&before, &disk.source_text(source), after).with_context(|| {
        let id = source.id.as_deref().map(|id| format!(" block:{id}"));
        format!(
            "the text beside the copy of the source block{} would take it in. Remove the copy \
             from the file, or end the block that is open there",
            id.unwrap_or_default(),
        )
    })?;
    Ok([&before[..end.from], &end.text, after].concat())
}

/// `out` with `section`, the kept text of headline `at` of `disk`, at the
/// place `disk` gives it.
fn with_subtree(disk: &Outline, at: usize, section: &str, out: &str) -> String {
    let own = &disk.headlines[at];
    let placed = headlines(out);
    let find = |id: &Option<String>| {
        id.as_ref()
            .and_then(|id| placed.iter().position(|h| h.id.as_ref() == Some(id)))
    };
    let mut anchor: Option<(usize, usize)> = None;
    let mut min_level = own.level;
    for earlier in disk.headlines[..at].iter().rev() {
        if earlier.level < min_level {
            min_level = earlier.level;
            if let Some(at) = find(&earlier.id) {
                anchor = Some((placed[at].section_end, placed[at].level + 1));
                break;
            }
        } else if earlier.level == own.level && min_level == own.level {
            if let Some(at) = find(&earlier.id) {
                anchor = Some((subtree_end(&placed, at, out.len()), placed[at].level));
                break;
            }
        }
    }
    let (at, level) = anchor.unwrap_or_else(|| (placed.first().map_or(out.len(), |h| h.start), 1));
    [
        &with_newline(&out[..at]),
        &relevel(section, level),
        &out[at..],
    ]
    .concat()
}

/// `rendered` with the subtree or the source block of each id in `bare_ids`
/// inserted as `disk` holds it, at the position `disk` gives it. A subtree:
///
/// 1. after the subtree of its nearest previous sibling on `disk` that
///    `rendered` holds, at that sibling's level;
/// 2. else directly after the own section of its nearest ancestor on `disk`
///    that `rendered` holds, one level below it;
/// 3. else before the first headline, at level 1.
///
/// A source block goes below its nearest ancestor on `disk` that `rendered`
/// holds, else before the first headline: after its nearest previous source
/// block on `disk` that stands there, else before the first one there.
///
/// Only the headline stars of a kept subtree change, and only when its
/// anchor's level differs from its level on `disk`. An id `disk` does not
/// hold is skipped. Ids are placed in `disk` order, so one kept block can
/// anchor another.
///
/// A block below a kept headline that `rendered` holds with the same own
/// text goes out of the copy, so that no id is twice in the result. What
/// stands below it on `disk` moves up to its place.
///
/// # Errors
///
/// `rendered` holds an id of `bare_ids`, another text of a block below one, or
/// a line below one whose source blocks only `disk` holds. Or an id of
/// `bare_ids` is an image, which has no place of its own to keep.
pub fn keep_subtrees(disk: &str, rendered: &str, bare_ids: &[String]) -> Result<String> {
    let on_disk = Outline::of(disk);
    let in_render = Outline::of(rendered);
    enum Held {
        Headline(usize),
        Source(usize),
    }
    let mut kept: HashMap<usize, Held> = HashMap::new();
    let mut unplaced = Vec::new();
    for id in bare_ids {
        if let Some(at) = on_disk.headline(id) {
            kept.insert(on_disk.headlines[at].start, Held::Headline(at));
        } else if let Some(at) = on_disk.source(id) {
            kept.insert(on_disk.sources[at].range.start, Held::Source(at));
        } else if id.contains("::img::") {
            unplaced.push(EntityUri::block(id));
        }
    }
    if !unplaced.is_empty() {
        let parsed = parse_org_file(
            Path::new("page.org"),
            disk,
            &EntityUri::no_parent(),
            Path::new(""),
        )?;
        if let Some(image) = parsed.blocks.iter().find(|b| unplaced.contains(&b.id)) {
            anyhow::bail!(
                "the file holds a copy of the image {}, which Holon has at another place. Remove \
                 it from the file, or move it back in Holon",
                image.id,
            );
        }
    }
    let mut kept: Vec<(usize, Held)> = kept.into_iter().collect();
    kept.sort_unstable_by_key(|(start, _)| *start);
    let mut out = rendered.to_string();
    let mut kept_to = 0;
    for (start, held) in kept {
        if start < kept_to {
            continue;
        }
        out = match held {
            Held::Headline(at) => {
                kept_to = subtree_end(&on_disk.headlines, at, disk.len());
                let (section, twice) = without_rendered_blocks(&on_disk, at, &in_render, bare_ids);
                refuse_twice(&twice)?;
                with_subtree(&on_disk, at, &section, &out)
            }
            Held::Source(at) => {
                let id = on_disk.sources[at].id.iter();
                let twice: Vec<String> = id.filter(|id| in_render.holds(id)).cloned().collect();
                refuse_twice(&twice)?;
                with_source(&on_disk, at, &out)?
            }
        };
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use holon_api::EntityUri;
    use holon_api::types::ContentType;
    use proptest::prelude::*;
    use proptest::test_runner::Config;
    use proptest::test_runner::TestCaseError;
    use proptest::test_runner::TestRunner;

    use super::*;

    const DISK: &str = "#+ID: page\n\
* A\n:PROPERTIES:\n:ID: a\n:END:\n\
* X\n:PROPERTIES:\n:ID: x\n:END:\nbody of x\n** X child\n:PROPERTIES:\n:ID: xc\n:END:\n\
* B\n:PROPERTIES:\n:ID: b\n:END:\n";

    #[test]
    fn a_subtree_ends_at_the_next_headline_of_its_level() {
        let range = subtree_range(DISK, "x").unwrap();
        assert!(DISK[range.clone()].starts_with("* X\n"));
        assert!(DISK[range].ends_with(":ID: xc\n:END:\n"));
    }

    #[test]
    fn a_kept_subtree_follows_its_previous_sibling() {
        let rendered = "#+ID: page\n* A edited\n:PROPERTIES:\n:ID: a\n:END:\n\
* New\n:PROPERTIES:\n:ID: n\n:END:\n* B\n:PROPERTIES:\n:ID: b\n:END:\n";
        let out = keep_subtrees(DISK, rendered, &["x".to_string()]).unwrap();
        let x = out.find("* X\n").unwrap();
        assert!(out.find("* A edited").unwrap() < x && x < out.find("* New").unwrap());
        assert!(out.contains("body of x\n** X child\n"));
    }

    #[test]
    fn a_first_child_copy_goes_right_after_its_parent_section_at_its_new_level() {
        let disk = "* P\n:PROPERTIES:\n:ID: p\n:END:\n** X\n:PROPERTIES:\n:ID: x\n:END:\n\
** C\n:PROPERTIES:\n:ID: c\n:END:\n";
        let rendered = "* Q\n:PROPERTIES:\n:ID: q\n:END:\n** P\n:PROPERTIES:\n:ID: p\n:END:\n\
*** C\n:PROPERTIES:\n:ID: c\n:END:\n";
        let out = keep_subtrees(disk, rendered, &["x".to_string()]).unwrap();
        assert_eq!(
            out,
            "* Q\n:PROPERTIES:\n:ID: q\n:END:\n** P\n:PROPERTIES:\n:ID: p\n:END:\n\
*** X\n:PROPERTIES:\n:ID: x\n:END:\n*** C\n:PROPERTIES:\n:ID: c\n:END:\n"
        );
    }

    #[test]
    fn without_any_anchor_a_copy_goes_before_the_first_headline() {
        let rendered = "#+ID: page\n* B\n:PROPERTIES:\n:ID: b\n:END:\n";
        let disk =
            "#+ID: page\n* X\n:PROPERTIES:\n:ID: x\n:END:\n* B\n:PROPERTIES:\n:ID: b\n:END:\n";
        assert_eq!(
            keep_subtrees(disk, rendered, &["x".to_string()]).unwrap(),
            disk
        );
    }

    #[test]
    fn a_prepended_subtree_follows_the_file_header() {
        let out = prepend_subtree("#+ID: page\n* B\n", "** X\n*** Y\n");
        assert_eq!(out, "#+ID: page\n* X\n** Y\n* B\n");
    }

    #[test]
    fn a_headline_keyword_is_replaced_or_removed() {
        let text = "* TODO X\n:PROPERTIES:\n:ID: x\n:END:\n";
        let keywords = ["TODO", "DOING", "DONE"];
        assert_eq!(
            set_headline_keyword(text, "x", "DONE", &keywords).unwrap(),
            "* DONE X\n:PROPERTIES:\n:ID: x\n:END:\n"
        );
        assert_eq!(
            set_headline_keyword(text, "x", "", &keywords).unwrap(),
            "* X\n:PROPERTIES:\n:ID: x\n:END:\n"
        );
    }

    #[test]
    fn cut_then_append_moves_a_subtree_to_the_end_at_level_one() {
        let (rest, section) = cut_subtree(DISK, "x").unwrap();
        assert!(!rest.contains(":ID: x\n"));
        let moved = append_subtree("#+ID: other\n", &section);
        assert!(moved.ends_with("* X\n:PROPERTIES:\n:ID: x\n:END:\nbody of x\n** X child\n:PROPERTIES:\n:ID: xc\n:END:\n"));
    }

    /// One block of the drawn files: its place and level in each of them.
    #[derive(Debug, Clone)]
    struct Line {
        name: char,
        disk: Option<usize>,
        rendered: Option<usize>,
        edited: bool,
        held: bool,
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Kind {
        Heading,
        /// A heading with an image below it.
        Picture,
        /// A heading whose id the parser mints.
        BareHeading,
        Source,
        NamedSource,
        /// A source block whose id the parser mints from its place.
        BareSource,
    }

    impl Line {
        fn kind(&self) -> Kind {
            match self.name {
                'a' | 'c' | 'd' | 'e' | 'f' | 'g' => Kind::Heading,
                'b' => Kind::Picture,
                'h' | 'i' => Kind::BareHeading,
                's' | 't' => Kind::Source,
                'u' | 'w' => Kind::NamedSource,
                'v' => Kind::BareSource,
                other => panic!("no kind for {other}"),
            }
        }

        fn is_source(&self) -> bool {
            matches!(
                self.kind(),
                Kind::Source | Kind::NamedSource | Kind::BareSource
            )
        }

        fn has_id(&self) -> bool {
            !matches!(self.kind(), Kind::BareHeading | Kind::BareSource)
        }
    }

    fn section_of(line: &Line, level: usize, edited: bool) -> String {
        let name = line.name;
        let edit = if edited { " edited" } else { "" };
        let stars = "*".repeat(level);
        let drawer = format!(":PROPERTIES:\n:ID: {name}\n:END:\n");
        let key = if name == 'w' { "#+name:" } else { "#+NAME:" };
        let source = |head: &str| format!("{head}\necho {name}{edit}\necho end\n#+END_SRC\n");
        match line.kind() {
            Kind::Heading => format!("{stars} {name}{edit}\n{drawer}body of {name}\n"),
            Kind::Picture => {
                format!("{stars} {name}{edit}\n{drawer}body of {name}\n[[file:{name}.png]]\n")
            }
            Kind::BareHeading => format!("{stars} {name}{edit}\nbody of {name}\n"),
            Kind::Source => source(&format!("#+BEGIN_SRC sh :id {name}")),
            Kind::NamedSource => format!(
                "{key} of {name}\n#+begin_src sh :id {name}\necho {name}{edit}\necho end\n#+end_src\n"
            ),
            Kind::BareSource => source("#+BEGIN_SRC sh"),
        }
    }

    /// A file of `lines`, each heading with its wished level, no deeper than
    /// one below the heading before it.
    fn file_of(lines: impl Iterator<Item = (Line, usize)>, edits: bool) -> String {
        let mut above = 0;
        let mut text = "#+ID: page\n".to_string();
        for (line, level) in lines {
            let level = level.min(above + 1);
            text.push_str(&section_of(&line, level, edits && line.edited));
            if !line.is_source() {
                above = level;
            }
        }
        text
    }

    /// A block as the parser reads it.
    #[derive(Debug, Clone)]
    struct Seen {
        /// `None` when the parser minted it.
        id: Option<String>,
        text: String,
        source: bool,
        /// Its ancestors in the same list, the nearest first.
        above: Vec<usize>,
    }

    impl Seen {
        fn same(&self, other: &Seen) -> bool {
            self.id == other.id && self.text == other.text
        }
    }

    fn seen(text: &str) -> Vec<Seen> {
        let parsed = crate::parser::parse_org_file(
            Path::new("page.org"),
            text,
            &EntityUri::no_parent(),
            Path::new(""),
        )
        .unwrap_or_else(|e| panic!("{e:#}:\n{text}"));
        let mut out: Vec<Seen> = Vec::new();
        for block in &parsed.blocks {
            let id = block.id.id().to_string();
            let minted = id.contains("::") || parsed.headlines_needing_ids.contains(&id);
            let parent = parsed.blocks.iter().position(|b| b.id == block.parent_id);
            let above = parent
                .map(|at| [vec![at], out[at].above.clone()].concat())
                .unwrap_or_default();
            out.push(Seen {
                id: (!minted).then_some(id),
                text: format!("{:?} {}", block.source_name, block.content),
                source: block.content_type == ContentType::Source,
                above,
            });
        }
        out
    }

    fn find<'a>(blocks: &'a [Seen], id: &str) -> Option<&'a Seen> {
        blocks.iter().find(|b| b.id.as_deref() == Some(id))
    }

    fn parent_id<'a>(blocks: &'a [Seen], block: &Seen) -> Option<&'a str> {
        block.above.first().and_then(|at| blocks[*at].id.as_deref())
    }

    /// Keeps the copies `held` of `disk` in `rendered`. The result holds each
    /// id once, loses no block of either text and has each kept source block
    /// where `disk` has it. It fails exactly when the render holds a copy
    /// itself, or another text of a block below a copy, and names the block.
    fn keeps_each_block_once(disk: &str, rendered: &str, held: &[String]) -> Result<(), String> {
        let (on_disk, in_render) = (seen(disk), seen(rendered));
        let is_held = |b: &Seen| b.id.as_ref().is_some_and(|id| held.contains(id));
        for id in held {
            find(&on_disk, id).ok_or_else(|| format!("{id} is not on disk: {on_disk:?}"))?;
        }
        let below_a_copy = |b: &Seen| b.above.iter().any(|at| is_held(&on_disk[*at]));
        let below: Vec<(usize, &Seen)> = on_disk
            .iter()
            .enumerate()
            .filter(|(_, b)| is_held(b) || below_a_copy(b))
            .collect();
        let rendered_as = |b: &Seen| b.id.as_ref().and_then(|id| find(&in_render, id));
        let clashes: Vec<&String> = below
            .iter()
            .filter(|(at, b)| {
                let own_source_stays = || {
                    on_disk.iter().any(|s| {
                        s.source && s.above.first() == Some(at) && rendered_as(s).is_none()
                    })
                };
                rendered_as(b)
                    .is_some_and(|other| is_held(b) || !other.same(b) || own_source_stays())
            })
            .filter_map(|(_, b)| b.id.as_ref())
            .collect();
        let out = match keep_subtrees(disk, rendered, held) {
            Ok(_) if !clashes.is_empty() => {
                return Err(format!("the clash of {clashes:?} is not refused"));
            }
            Ok(out) => out,
            Err(e) => {
                let named = clashes
                    .iter()
                    .any(|id| format!("{e:#}").contains(&format!("block:{id}")));
                return if named {
                    Ok(())
                } else {
                    Err(format!("refused for {clashes:?}: {e:#}"))
                };
            }
        };
        let kept = seen(&out);
        let mut ids: Vec<&String> = kept.iter().filter_map(|b| b.id.as_ref()).collect();
        ids.sort();
        if let Some(twice) = ids.windows(2).find(|pair| pair[0] == pair[1]) {
            return Err(format!("{} is there twice:\n{out}", twice[0]));
        }
        for block in in_render.iter().chain(below.iter().map(|(_, b)| *b)) {
            if !kept.iter().any(|k| k.same(block)) {
                return Err(format!("{block:?} is lost:\n{out}"));
            }
        }
        for block in in_render.iter().filter(|b| b.source && b.id.is_some()) {
            let now = rendered_as(block).and_then(|b| find(&kept, b.id.as_ref()?));
            let now = now.expect("found above");
            if parent_id(&kept, now) != parent_id(&in_render, block) {
                return Err(format!("{block:?} of Holon has another parent:\n{out}"));
            }
        }
        for (_, block) in below.iter().filter(|(_, b)| b.source) {
            let Some(id) = block.id.as_ref().filter(|_| rendered_as(block).is_none()) else {
                continue;
            };
            let wished = if below_a_copy(block) {
                parent_id(&on_disk, block)
            } else {
                let mut above = block.above.iter().filter_map(|at| on_disk[*at].id.as_ref());
                above
                    .find(|id| find(&kept, id).is_some())
                    .map(|id| id.as_str())
            };
            let now = find(&kept, id).expect("found above");
            if parent_id(&kept, now) != wished {
                return Err(format!("{id} belongs below {wished:?}:\n{out}"));
            }
            let stands_at = |b: &Seen| {
                kept.iter().position(|k| match &b.id {
                    Some(id) => k.id.as_ref() == Some(id),
                    None => k.same(b),
                })
            };
            let beside = |at: &usize| kept[*at].source && kept[*at].above == now.above;
            let earlier = on_disk.iter().take_while(|b| b.id.as_ref() != Some(id));
            let wished = earlier
                .filter(|b| b.source)
                .filter_map(stands_at)
                .filter(beside)
                .last();
            let at = stands_at(now).expect("a block of the result");
            let before = (0..at).rev().find(beside);
            if before != wished {
                return Err(format!(
                    "{id} belongs directly after {:?}:\n{out}",
                    wished.map(|at| &kept[at].id)
                ));
            }
        }
        Ok(())
    }

    fn lines() -> impl Strategy<Value = (Vec<Line>, Vec<Line>)> {
        let line = |name: char| {
            (
                proptest::option::weighted(0.8, 1..4usize),
                proptest::option::weighted(0.5, 1..4usize),
                proptest::bool::weighted(0.1),
                proptest::bool::weighted(0.3),
                proptest::bool::weighted(0.05),
            )
                .prop_map(move |(disk, rendered, edited, held, doubled)| {
                    let mut line = Line {
                        name,
                        disk,
                        rendered: None,
                        edited,
                        held: false,
                    };
                    line.held = held && line.has_id() && disk.is_some();
                    line.rendered = rendered.filter(|_| line.has_id() && (!line.held || doubled));
                    line
                })
        };
        ("abcdefghistuvw".chars())
            .map(line)
            .collect::<Vec<_>>()
            .prop_flat_map(|lines| {
                (
                    Just(lines.clone()).prop_shuffle(),
                    Just(lines).prop_shuffle(),
                )
            })
    }

    #[test]
    fn a_kept_copy_repeats_no_block_and_loses_none() {
        let of = |levels: &[(char, usize)]| {
            let line = |&(name, level): &(char, usize)| {
                let line = Line {
                    name,
                    disk: None,
                    rendered: None,
                    edited: false,
                    held: false,
                };
                (line, level)
            };
            file_of(
                levels.iter().map(line).collect::<Vec<_>>().into_iter(),
                false,
            )
        };
        let d_moved = of(&[('b', 1), ('c', 1), ('a', 2)]);
        let held = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        let below_d = of(&[('b', 1), ('c', 1), ('d', 1), ('a', 2)]);
        let examples = [
            (below_d.clone(), d_moved.clone(), held(&["d"])),
            // The file has no last line end.
            (
                below_d.trim_end().to_string(),
                d_moved.clone(),
                held(&["d"]),
            ),
            (
                below_d.replace("body of a", "another body"),
                d_moved.clone(),
                held(&["d"]),
            ),
            // Only the file holds the line below `a`.
            (
                of(&[('b', 1), ('c', 1), ('d', 1), ('a', 2), ('g', 3), ('h', 2)]),
                d_moved,
                held(&["d"]),
            ),
            // Two copies, and one copy below another.
            (
                of(&[('c', 1), ('d', 1), ('a', 2), ('e', 1), ('b', 2)]),
                of(&[('c', 1), ('a', 2), ('b', 2)]),
                held(&["d", "e"]),
            ),
            (
                of(&[('c', 1), ('d', 1), ('e', 2)]),
                of(&[('c', 1)]),
                held(&["d", "e"]),
            ),
            // One example for each kind of block, held at each kind of place.
            (
                of(&[('e', 1), ('s', 1), ('d', 1)]),
                of(&[('e', 1)]),
                held(&["s", "d"]),
            ),
            (
                of(&[('e', 1), ('u', 1), ('c', 2)]),
                of(&[('e', 1), ('c', 2)]),
                held(&["u"]),
            ),
            (of(&[('s', 1), ('e', 1)]), of(&[('e', 1)]), held(&["s"])),
            (of(&[('w', 1), ('e', 1)]), of(&[('e', 1)]), held(&["w"])),
            (of(&[('s', 1)]), of(&[]), held(&["s"])),
            (
                of(&[('e', 1), ('b', 2), ('v', 1)]),
                of(&[('e', 1)]),
                held(&["b"]),
            ),
            // Beside a source block of the page itself.
            (
                of(&[('e', 1), ('t', 1), ('s', 1), ('u', 1)]),
                of(&[('e', 1), ('t', 1), ('u', 1)]),
                held(&["s"]),
            ),
            (
                of(&[('e', 1), ('s', 1), ('t', 1)]),
                of(&[('e', 1), ('t', 1)]),
                held(&["s"]),
            ),
            // The line above the second one is only on disk.
            (
                of(&[('e', 1), ('s', 1), ('h', 2), ('t', 1)]),
                of(&[('e', 1)]),
                held(&["s", "t"]),
            ),
            // The render holds the source block of a copy at another place.
            (
                of(&[('e', 1), ('d', 1), ('s', 1), ('t', 1)]),
                of(&[('e', 1), ('s', 1)]),
                held(&["d"]),
            ),
            (
                of(&[('e', 1), ('d', 1), ('s', 1)]),
                of(&[('e', 1), ('s', 1)]).replace("echo s", "echo another"),
                held(&["d"]),
            ),
            (
                of(&[('e', 1), ('s', 1)]),
                of(&[('e', 1), ('s', 1)]),
                held(&["s"]),
            ),
            // A line below the copy goes out, its source block is only here.
            (
                of(&[('c', 1), ('d', 1), ('a', 2), ('s', 1)]),
                of(&[('c', 1), ('a', 2)]),
                held(&["d"]),
            ),
        ];
        for (disk, rendered, held) in examples {
            keeps_each_block_once(&disk, &rendered, &held)
                .unwrap_or_else(|e| panic!("{held:?} of\n{disk}\nin\n{rendered}\n{e}"));
        }
        // The second file skips a level, which `of` does not write.
        let skipped = of(&[('c', 1), ('d', 1), ('h', 2), ('a', 2), ('g', 3)]);
        for (disk, expected) in [
            (
                of(&[('c', 1), ('d', 1), ('a', 2), ('g', 3)]),
                of(&[('c', 1), ('a', 2), ('d', 1), ('g', 2)]),
            ),
            (
                skipped.replace("*** g", "**** g"),
                of(&[('c', 1), ('a', 2), ('d', 1), ('h', 2), ('g', 2)]),
            ),
        ] {
            assert_eq!(
                keep_subtrees(&disk, &of(&[('c', 1), ('a', 2)]), &held(&["d"])).unwrap(),
                expected,
                "a line below a line that goes moves up to its place"
            );
        }

        let picture = of(&[('b', 1)]);
        let image = held(&["b::img::0"]);
        let refused = keep_subtrees(&picture, &picture.replace("[[file:b.png]]\n", ""), &image);
        let refused = format!(
            "{:#}",
            refused.expect_err("an image has no place of its own")
        );
        assert!(refused.contains("block:b::img::0"), "{refused}");
        assert_eq!(
            keep_subtrees(&of(&[('b', 1), ('a', 1)]), &picture, &held(&["b::img::7"])).unwrap(),
            picture,
            "an image that the file does not hold is skipped"
        );

        TestRunner::new(Config {
            cases: 2048,
            failure_persistence: None,
            ..Config::default()
        })
        .run(&(lines(), any::<bool>()), |((on_disk, in_render), ends)| {
            let held: Vec<String> = on_disk
                .iter()
                .filter(|l| l.held)
                .map(|l| l.name.to_string())
                .collect();
            let mut disk = file_of(
                on_disk.into_iter().filter_map(|l| l.disk.map(|n| (l, n))),
                false,
            );
            if !ends {
                disk.pop();
            }
            let rendered = file_of(
                in_render
                    .into_iter()
                    .filter_map(|l| l.rendered.map(|n| (l, n))),
                true,
            );
            keeps_each_block_once(&disk, &rendered, &held).map_err(|e| {
                TestCaseError::fail(format!("{held:?} of\n{disk}\nin\n{rendered}\n{e}"))
            })
        })
        .unwrap_or_else(|e| panic!("{e}"));
    }
}
