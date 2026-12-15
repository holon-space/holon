//! Headline subtrees of org text as byte ranges.
//!
//! A headline's subtree is contiguous: from its headline line to the next
//! headline of the same or a higher level. A headline is identified by the
//! `:ID:` line of its own section (the text before its first child).

use std::ops::Range;

use anyhow::Result;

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

/// The text of `subtree` without each line that `rendered` holds with the same
/// own section, and the blocks that stay although `rendered` holds them.
fn without_rendered_lines<'a>(
    disk: &str,
    subtree: impl Iterator<Item = &'a Headline>,
    rendered: &str,
    in_render: &[Headline],
    bare_ids: &[String],
) -> (String, Vec<String>) {
    let own_section =
        |text: &str, h: &Headline| with_newline(&text[h.start + h.level..h.section_end]);
    let mut kept = String::new();
    let mut twice = Vec::new();
    // The open headlines above: level on `disk`, level here, gone out.
    let mut above: Vec<(usize, usize, bool)> = Vec::new();
    for line in subtree {
        while above.last().is_some_and(|(level, ..)| *level >= line.level) {
            above.pop();
        }
        let level = match above.last() {
            None => line.level,
            Some((_, here, true)) => *here,
            Some((on_disk, here, false)) => here + line.level - on_disk,
        };
        let section = own_section(disk, line);
        let in_holon = line.id.as_ref().and_then(|id| {
            in_render
                .iter()
                .find(|h| h.id.as_ref() == Some(id))
                .zip(Some(id))
        });
        let goes = in_holon.is_some_and(|(other, id)| {
            !bare_ids.contains(id) && own_section(rendered, other) == section
        });
        if !goes {
            kept.push_str(&"*".repeat(level));
            kept.push_str(&section);
            twice.extend(in_holon.map(|(_, id)| format!("block:{id}")));
        }
        above.push((line.level, level, goes));
    }
    (kept, twice)
}

/// `rendered` with the subtree of each id in `bare_ids` inserted as `disk`
/// holds it, at the position `disk` gives it:
///
/// 1. after the subtree of its nearest previous sibling on `disk` that
///    `rendered` holds, at that sibling's level;
/// 2. else directly after the own section of its nearest ancestor on `disk`
///    that `rendered` holds, one level below it;
/// 3. else before the first headline, at level 1.
///
/// Only the headline stars of a kept subtree change, and only when its
/// anchor's level differs from its level on `disk`. An id `disk` does not
/// hold is skipped. Ids are placed in `disk` order, so one kept subtree can
/// anchor another.
///
/// A line below a kept headline that `rendered` holds with the same own
/// section goes out of the copy, so that no id is twice in the result. What
/// stands below it on `disk` moves up to its place.
///
/// # Errors
///
/// `rendered` holds an id of `bare_ids`, or another text of a line below one.
pub fn keep_subtrees(disk: &str, rendered: &str, bare_ids: &[String]) -> Result<String> {
    let on_disk = headlines(disk);
    let mut kept: Vec<usize> = bare_ids
        .iter()
        .filter_map(|id| on_disk.iter().position(|h| h.id.as_deref() == Some(id)))
        .collect();
    kept.sort_unstable();
    kept.dedup();
    let in_render = headlines(rendered);
    let mut out = rendered.to_string();
    let mut kept_to = 0;
    for index in kept {
        let own = &on_disk[index];
        if own.start < kept_to {
            continue;
        }
        kept_to = subtree_end(&on_disk, index, disk.len());
        let (section, twice) = without_rendered_lines(
            disk,
            on_disk[index..].iter().take_while(|h| h.start < kept_to),
            rendered,
            &in_render,
            bare_ids,
        );
        anyhow::ensure!(
            twice.is_empty(),
            "the file holds {0} in a copy that is not the same as {0} in Holon. Remove {0} from \
             that copy in the file, or move it back in Holon",
            twice.join(", "),
        );
        let section = with_newline(&section);
        let placed = headlines(&out);
        let find = |id: &Option<String>| {
            id.as_ref()
                .and_then(|id| placed.iter().position(|h| h.id.as_ref() == Some(id)))
        };
        let mut anchor: Option<(usize, usize)> = None;
        let mut min_level = own.level;
        for earlier in on_disk[..index].iter().rev() {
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
        let (at, level) =
            anchor.unwrap_or_else(|| (placed.first().map_or(out.len(), |h| h.start), 1));
        let mut spliced = with_newline(&out[..at]);
        spliced.push_str(&relevel(&section, level));
        spliced.push_str(&out[at..]);
        out = spliced;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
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

    /// One line of the drawn files: its place and level in each of them.
    #[derive(Debug, Clone)]
    struct Line {
        name: char,
        has_id: bool,
        disk: Option<usize>,
        rendered: Option<usize>,
        edited: bool,
        held: bool,
    }

    fn section_of(line: &Line, level: usize, edited: bool) -> String {
        let name = line.name;
        let drawer = if line.has_id {
            format!(":PROPERTIES:\n:ID: {name}\n:END:\n")
        } else {
            String::new()
        };
        let edit = if edited { " edited" } else { "" };
        format!(
            "{} {name}{edit}\n{drawer}body of {name}\n",
            "*".repeat(level)
        )
    }

    /// A file of `lines`, each with its wished level, no deeper than one below
    /// the line before it.
    fn file_of(lines: impl Iterator<Item = (Line, usize)>, edits: bool) -> String {
        let mut above = 0;
        let mut text = "#+ID: page\n".to_string();
        for (line, level) in lines {
            let level = level.min(above + 1);
            text.push_str(&section_of(&line, level, edits && line.edited));
            above = level;
        }
        text
    }

    fn starless_sections(text: &str) -> Vec<(Option<String>, String)> {
        headlines(text)
            .into_iter()
            .map(|h| (h.id, with_newline(&text[h.start + h.level..h.section_end])))
            .collect()
    }

    /// Keeps the copies `held` of `disk` in `rendered`. The result holds each
    /// id once and loses no section of either text. It fails exactly when the
    /// render holds a copy itself, or another text of a line below a copy.
    fn keeps_each_line_once(disk: &str, rendered: &str, held: &[String]) -> Result<(), String> {
        let in_render = starless_sections(rendered);
        let mut below: Vec<(Option<String>, String)> = Vec::new();
        for id in held {
            let range = subtree_range(disk, id).ok_or("a held copy is not on disk")?;
            below.extend(starless_sections(&disk[range]));
        }
        let clashes = below.iter().any(|(id, section)| {
            id.as_ref().is_some_and(|id| {
                in_render.iter().any(|(other, text)| {
                    other.as_ref() == Some(id) && (text != section || held.contains(id))
                })
            })
        });
        let out = match keep_subtrees(disk, rendered, held) {
            Ok(_) if clashes => return Err("a clash is not refused".into()),
            Ok(out) => out,
            Err(_) if clashes => return Ok(()),
            Err(e) => return Err(format!("refused without a clash: {e:#}")),
        };
        let kept = starless_sections(&out);
        let mut ids: Vec<&String> = kept.iter().filter_map(|(id, _)| id.as_ref()).collect();
        ids.sort();
        if let Some(twice) = ids.windows(2).find(|pair| pair[0] == pair[1]) {
            return Err(format!("{} is there twice:\n{out}", twice[0]));
        }
        for section in in_render.iter().chain(&below) {
            if !kept.contains(section) {
                return Err(format!("{section:?} is lost:\n{out}"));
            }
        }
        Ok(())
    }

    fn lines() -> impl Strategy<Value = (Vec<Line>, Vec<Line>)> {
        let line = |(name, has_id): (char, bool)| {
            (
                proptest::option::weighted(0.8, 1..4usize),
                proptest::option::weighted(0.5, 1..4usize),
                proptest::bool::weighted(0.1),
                proptest::bool::weighted(0.3),
                proptest::bool::weighted(0.05),
            )
                .prop_map(move |(disk, rendered, edited, held, doubled)| {
                    let held = held && has_id && disk.is_some();
                    Line {
                        name,
                        has_id,
                        disk,
                        rendered: rendered.filter(|_| has_id && (!held || doubled)),
                        edited,
                        held,
                    }
                })
        };
        ("abcdefghi".chars())
            .map(|name| line((name, name < 'h')))
            .collect::<Vec<_>>()
            .prop_flat_map(|lines| {
                (
                    Just(lines.clone()).prop_shuffle(),
                    Just(lines).prop_shuffle(),
                )
            })
    }

    #[test]
    fn a_kept_copy_repeats_no_line_and_loses_none() {
        let of = |levels: &[(char, usize)]| {
            let line = |&(name, level): &(char, usize)| {
                let line = Line {
                    name,
                    has_id: true,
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
        ];
        for (disk, rendered, held) in examples {
            keeps_each_line_once(&disk, &rendered, &held)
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
            keeps_each_line_once(&disk, &rendered, &held).map_err(|e| {
                TestCaseError::fail(format!("{held:?} of\n{disk}\nin\n{rendered}\n{e}"))
            })
        })
        .unwrap_or_else(|e| panic!("{e}"));
    }
}
