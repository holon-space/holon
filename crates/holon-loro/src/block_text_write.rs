//! The one way to write a whole new value into a block's `LoroText`.
//!
//! The write compares whole words. A word that both values hold keeps its Loro
//! chars, so another device's delete of it still counts after the merge. A
//! changed word is written new as a whole: a letter kept by chance would vanish
//! from the typed word together with the old word.

use std::collections::HashMap;
use std::collections::HashSet;
use std::ops::Range;

use anyhow::Result;
use loro::LoroText;
use similar::DiffTag;
use unicode_segmentation::UnicodeSegmentation;

use crate::text_merge_provider::bounded_diff;
use crate::text_merge_provider::walk;

/// Work of the word diff, in compared words, above which only the words that
/// both values share at their start and end are kept.
const WORK_LIMIT: u64 = 20_000_000;

/// Makes `new` the value of `text`.
#[allow(clippy::disallowed_methods)]
pub fn write_block_text(text: &LoroText, new: &str) -> Result<()> {
    let old = text.to_string();
    let (old, new) = (segments(&old), segments(new));
    let (old_words, new_words) = (words(&old), words(&new));
    let mut at = 0;
    let (mut old_from, mut new_from) = (0, 0);
    let end = (old_words.len(), new_words.len());
    for (i, j) in kept_words(&old_words, &new_words)?.into_iter().chain([end]) {
        write_gap(
            text,
            &mut at,
            &old[old_from..=2 * i],
            &new[new_from..=2 * j],
        )?;
        if (i, j) != end {
            at += chars(old_words[i]);
        }
        (old_from, new_from) = (2 * i + 2, 2 * j + 2);
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Blank,
    Word,
    /// A Chinese or Japanese character: such text has no blanks between words.
    Sign,
}

fn kind(cluster: &str) -> Kind {
    match cluster.chars().next() {
        Some(c) if c.is_whitespace() => Kind::Blank,
        Some(
            '\u{2E80}'..='\u{2FDF}'
            | '\u{3005}'..='\u{3007}'
            | '\u{3021}'..='\u{3029}'
            | '\u{3041}'..='\u{30FF}'
            | '\u{31F0}'..='\u{31FF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FF66}'..='\u{FF9F}'
            | '\u{1B000}'..='\u{1B16F}'
            | '\u{20000}'..='\u{3FFFF}',
        ) => Kind::Sign,
        _ => Kind::Word,
    }
}

/// `text` as blank, word, blank, …, word, blank; a blank can be empty. A sign
/// is a word of its own.
fn segments(text: &str) -> Vec<&str> {
    let (mut out, mut start, mut last) = (Vec::new(), 0, Kind::Blank);
    for (at, cluster) in text.grapheme_indices(true) {
        let next = kind(cluster);
        if next == last && next != Kind::Sign {
            continue;
        }
        out.push(&text[start..at]);
        if next != Kind::Blank && last != Kind::Blank {
            out.push("");
        }
        (start, last) = (at, next);
    }
    out.push(&text[start..]);
    if last != Kind::Blank {
        out.push("");
    }
    out
}

fn words<'a>(segments: &[&'a str]) -> Vec<&'a str> {
    segments.iter().skip(1).step_by(2).copied().collect()
}

fn chars(s: &str) -> usize {
    s.chars().count()
}

/// The index pairs of the words that stay, in order: a longest common
/// subsequence of the two values.
fn kept_words<'a>(old: &[&'a str], new: &[&'a str]) -> Result<Vec<(usize, usize)>> {
    let same = |(a, b): &(&&str, &&str)| a == b;
    let head = old.iter().zip(new).take_while(same).count();
    let ends = old[head..].iter().rev().zip(new[head..].iter().rev());
    let tail = ends.take_while(same).count();
    let (old_end, new_end) = (old.len() - tail, new.len() - tail);

    // A word that only one value holds never stays; without it the diff of a
    // rewritten text is short.
    let old_shared = shared(old, head..old_end, &new[head..new_end]);
    let new_shared = shared(new, head..new_end, &old[head..old_end]);
    let mut ids: HashMap<&'a str, usize> = HashMap::new();
    let mut intern = |words: &[&'a str], at: &[usize]| -> Vec<usize> {
        at.iter()
            .map(|&i| {
                let next = ids.len();
                *ids.entry(words[i]).or_insert(next)
            })
            .collect()
    };
    let (old_ids, new_ids) = (intern(old, &old_shared), intern(new, &new_shared));

    let mut kept: Vec<(usize, usize)> = (0..head).map(|i| (i, i)).collect();
    match bounded_diff(&old_ids, &new_ids, WORK_LIMIT) {
        Some(ops) => {
            for (tag, o, n) in walk(&ops, old_ids.len(), new_ids.len())? {
                if tag == DiffTag::Equal {
                    kept.extend(o.zip(n).map(|(o, n)| (old_shared[o], new_shared[n])));
                }
            }
        }
        None => tracing::warn!(
            old_words = old.len(),
            new_words = new.len(),
            "the new value of a long block differs in too many words to compare them: its middle \
             is written new, so text that another device deletes there at the same time comes back"
        ),
    }
    kept.extend((old_end..old.len()).zip(new_end..new.len()));
    Ok(kept)
}

/// The indices in `range` of the words that `other` holds too.
fn shared(words: &[&str], range: Range<usize>, other: &[&str]) -> Vec<usize> {
    let other: HashSet<&str> = other.iter().copied().collect();
    range.filter(|&i| other.contains(words[i])).collect()
}

/// Writes the segments between two kept words. Each new word takes the place,
/// and so the marks, of its old partner; the last pair also takes the words
/// that have no partner.
fn write_gap(text: &LoroText, at: &mut usize, old: &[&str], new: &[&str]) -> Result<()> {
    let shorter = old.len().min(new.len());
    if shorter > 1 {
        let (old, new) = (paired(old, shorter), paired(new, shorter));
        for (k, (old, new)) in old.iter().zip(&new).enumerate() {
            // A blank kept between two new words would vanish with the old
            // words and join the new ones.
            let beside_kept = k == 0 || k == shorter - 1;
            if old == new && beside_kept {
                *at += chars(old);
            } else {
                replace(text, at, old, new)?;
            }
        }
        return Ok(());
    }
    let (old, new) = (old.concat(), new.concat());
    let head = common_blanks(old.chars(), new.chars());
    *at += chars(&new[..head]);
    let (old, new) = (&old[head..], &new[head..]);
    let tail = common_blanks(old.chars().rev(), new.chars().rev());
    let (old_end, new_end) = (old.len() - tail, new.len() - tail);
    replace(text, at, &old[..old_end], &new[..new_end])?;
    *at += chars(&new[new_end..]);
    Ok(())
}

/// `gap` as `len` segments: its last word takes in the words before it that
/// are too many.
fn paired(gap: &[&str], len: usize) -> Vec<String> {
    let (first, rest) = gap.split_at(len - 2);
    let (last_blank, words) = rest.split_last().expect("a gap ends with a blank");
    let mut out: Vec<String> = first.iter().map(|s| s.to_string()).collect();
    out.push(words.concat());
    out.push(last_blank.to_string());
    out
}

/// Bytes of the blanks that both sequences start with.
fn common_blanks(a: impl Iterator<Item = char>, b: impl Iterator<Item = char>) -> usize {
    a.zip(b)
        .take_while(|(a, b)| a == b && a.is_whitespace())
        .map(|(c, _)| c.len_utf8())
        .sum()
}

/// Replaces `old`, which starts at `at`. The new piece goes in after the first
/// old char, so it lies inside every mark that covers the old piece.
fn replace(text: &LoroText, at: &mut usize, old: &str, new: &str) -> Result<()> {
    let (old, len) = (chars(old), chars(new));
    let lead = old.min(1);
    text.insert(*at + lead, new)?;
    text.delete(*at + lead + len, old - lead)?;
    text.delete(*at, lead)?;
    *at += len;
    Ok(())
}
