//! The 3-way text merge contract of [`TransientLoroTextMerge`], checked over
//! generated `(base, theirs, mine)` triples.
//!
//! Every char is unique across the three strings, so the strings alone say
//! which base chars each side kept and which chars it inserted. That makes the
//! contract checkable from the inputs:
//! - when both sides inserted text into one word of `base`, the outcome is a
//!   conflict, as their words would mix; else a merge. A word ends at
//!   whitespace that both sides kept:
//! - a char inserted by either side survives, in its side's order, and the text
//!   a side inserted between two base chars stays in one piece;
//! - a base char survives iff neither side deleted it;
//! - no word of the merge holds text of both sides;
//! - without the conflict rule, inserts of both sides into the same gap of
//!   `base` come out mine first, then theirs. An insert's gap is the one after
//!   the last base char its side kept before it.
//!
//! @pbt kind harness
//! @pbt covers file-sync-3way-text-merge — a concurrent file-vs-UI edit of one
//! block never resurrects deleted text nor loses either side's edit

use std::collections::HashMap;
use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use holon_api::BlockContent;
use holon_api::BlockEdges;
use holon_api::EntityUri;
use holon_api::repository::CoreOperations;
use holon_filesystem::TextMergeOutcome as Outcome;
use holon_filesystem::ThreeWayTextMerge;
use holon_loro::LoroBackend;
use holon_loro::LoroDocument;
use holon_loro::TransientLoroTextMerge;
use proptest::prelude::*;

const BASE_POOL: &str = "abc\ndefghijkl𝔞𝔟";
const THEIRS_POOL: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ𝔸";
const MINE_POOL: &str = "0123456789αβγδεζηθικλμνξ😀";

fn outcome_within(limit: u64, base: &str, theirs: &str, mine: &str) -> Outcome {
    TransientLoroTextMerge::with_work_limit(limit)
        .merge_text(base, theirs, mine)
        .unwrap_or_else(|e| panic!("merge_text({base:?}, {theirs:?}, {mine:?}) failed: {e:#}"))
}

fn outcome(base: &str, theirs: &str, mine: &str) -> Outcome {
    TransientLoroTextMerge::default()
        .merge_text(base, theirs, mine)
        .unwrap_or_else(|e| panic!("merge_text({base:?}, {theirs:?}, {mine:?}) failed: {e:#}"))
}

fn merge(base: &str, theirs: &str, mine: &str) -> String {
    match outcome(base, theirs, mine) {
        Outcome::Merged(merged) => merged,
        other => panic!("merge_text({base:?}, {theirs:?}, {mine:?}) gave {other:?}"),
    }
}

/// One side's edit of `base`: which base chars it keeps, and how many fresh
/// chars it inserts into each of the `base.len() + 1` gaps.
#[derive(Clone, Debug)]
struct Edit {
    keep: Vec<bool>,
    inserts: Vec<usize>,
}

impl Edit {
    fn apply(&self, base: &[char], pool: &str) -> String {
        let mut fresh = pool.chars();
        let mut out = String::new();
        for gap in 0..=base.len() {
            for _ in 0..self.inserts[gap] {
                out.push(fresh.next().expect("pool covers the largest edit"));
            }
            if gap < base.len() && self.keep[gap] {
                out.push(base[gap]);
            }
        }
        out
    }
}

fn edit(len: usize) -> impl Strategy<Value = Edit> {
    (
        prop::collection::vec(prop::bool::weighted(0.7), len),
        prop::collection::vec(prop_oneof![3 => Just(0usize), 1 => 1..=2usize], len + 1),
    )
        .prop_map(|(keep, inserts)| Edit { keep, inserts })
}

fn texts(len: usize, theirs: Edit, mine: Edit) -> (String, String, String) {
    let base: Vec<char> = BASE_POOL.chars().take(len).collect();
    (
        base.iter().collect(),
        theirs.apply(&base, THEIRS_POOL),
        mine.apply(&base, MINE_POOL),
    )
}

/// Two edits that delete no base char in common.
fn disjoint_triple() -> impl Strategy<Value = (String, String, String)> {
    (0..=12usize)
        .prop_flat_map(|len| (Just(len), edit(len), edit(len)))
        .prop_map(|(len, theirs, mut mine)| {
            for (kept, theirs_kept) in mine.keep.iter_mut().zip(&theirs.keep) {
                *kept |= !theirs_kept;
            }
            texts(len, theirs, mine)
        })
}

/// Two edits that both delete the base char `at`. Each one replaces it or only
/// deletes it, as its flag says.
fn overlapping_triple() -> impl Strategy<Value = (String, String, String)> {
    (1..=12usize)
        .prop_flat_map(|len| {
            let side = || (edit(len), any::<bool>());
            (Just(len), side(), side(), 0..len)
        })
        .prop_map(|(len, mut theirs, mut mine, at)| {
            for (side, replaces) in [&mut theirs, &mut mine] {
                side.keep[at] = false;
                let from = (0..at).rev().find(|&i| side.keep[i]).map_or(0, |i| i + 1);
                let to = (at + 1..len).find(|&i| side.keep[i]).unwrap_or(len);
                side.inserts[from..=to].fill(0);
                side.inserts[at] = usize::from(*replaces);
            }
            texts(len, theirs.0, mine.0)
        })
}

/// Two edits that insert into different words of `base`: one before its line
/// break, one after it. Both keep the line break.
fn separate_words_triple() -> impl Strategy<Value = (String, String, String)> {
    let line_break = BASE_POOL.chars().position(|c| c == '\n').unwrap();
    (line_break + 1..=12usize)
        .prop_flat_map(|len| (Just(len), edit(len), edit(len), any::<bool>()))
        .prop_map(move |(len, mut first, mut second, swap)| {
            first.inserts[line_break + 1..].fill(0);
            second.inserts[..=line_break].fill(0);
            for side in [&mut first, &mut second] {
                side.keep[line_break] = true;
            }
            if swap {
                texts(len, second, first)
            } else {
                texts(len, first, second)
            }
        })
}

fn triple() -> impl Strategy<Value = (String, String, String)> {
    prop_oneof![
        disjoint_triple(),
        overlapping_triple(),
        separate_words_triple()
    ]
}

/// Each stretch of `side` between two base chars that it kept: the range of
/// base chars it deleted there, and the text it inserted there.
fn stretches(base: &[char], side: &str) -> Vec<(Range<usize>, String)> {
    let (mut from, mut inserted) = (0, String::new());
    let mut out = Vec::new();
    for c in side.chars() {
        match base.iter().position(|b| *b == c) {
            Some(i) => {
                out.push((from..i, std::mem::take(&mut inserted)));
                from = i + 1;
            }
            None => inserted.push(c),
        }
    }
    out.push((from..base.len(), inserted));
    out
}

/// Whether both sides inserted text into one word of `base`. A word ends at
/// whitespace that both sides kept.
fn into_one_word(base: &str, theirs: &str, mine: &str) -> bool {
    let base: Vec<char> = base.chars().collect();
    let separator = |c: &&char| c.is_whitespace() && theirs.contains(**c) && mine.contains(**c);
    let words = |side: &str| -> HashSet<usize> {
        inserts_by_gap(&base, side)
            .into_iter()
            .map(|(gap, _)| base[..gap].iter().filter(separator).count())
            .collect()
    };
    !words(theirs).is_disjoint(&words(mine))
}

/// The gap of `base` each char of `side` that is not in `base` was inserted
/// into, paired with the char.
fn inserts_by_gap(base: &[char], side: &str) -> Vec<(usize, char)> {
    let mut gap = 0;
    let mut out = Vec::new();
    for c in side.chars() {
        match base.iter().position(|b| *b == c) {
            Some(i) => gap = i + 1,
            None => out.push((gap, c)),
        }
    }
    out
}

/// The merge the contract fixes: per gap, mine's inserts, then theirs', then
/// the base char after the gap if both sides kept it.
fn expected(base: &str, theirs: &str, mine: &str) -> String {
    let base: Vec<char> = base.chars().collect();
    let kept = |side: &str| side.chars().collect::<HashSet<char>>();
    let (kept_theirs, kept_mine) = (kept(theirs), kept(mine));
    let (ins_theirs, ins_mine) = (inserts_by_gap(&base, theirs), inserts_by_gap(&base, mine));
    let mut out = String::new();
    for gap in 0..=base.len() {
        out.extend(ins_mine.iter().filter(|(g, _)| *g == gap).map(|(_, c)| c));
        out.extend(ins_theirs.iter().filter(|(g, _)| *g == gap).map(|(_, c)| c));
        if gap < base.len() && kept_theirs.contains(&base[gap]) && kept_mine.contains(&base[gap]) {
            out.push(base[gap]);
        }
    }
    out
}

fn subsequence_of(s: &str, keep: &HashSet<char>) -> String {
    s.chars().filter(|c| keep.contains(c)).collect()
}

fn check(base: &str, theirs: &str, mine: &str) -> Result<(), TestCaseError> {
    check_outcome(base, theirs, mine, outcome(base, theirs, mine))
}

fn check_outcome(
    base: &str,
    theirs: &str,
    mine: &str,
    outcome: Outcome,
) -> Result<(), TestCaseError> {
    let conflict = into_one_word(base, theirs, mine);
    match outcome {
        Outcome::Conflict => prop_assert!(conflict, "the sides insert into no word in common"),
        Outcome::Merged(merged) => {
            prop_assert!(
                !conflict,
                "both sides inserted into one word, yet merged {:?}",
                merged
            );
            check_merged(base, theirs, mine, merged)?;
        }
        Outcome::TooLarge => prop_assert!(false, "{:?} {:?} {:?} is too large", base, theirs, mine),
    }
    Ok(())
}

fn check_merged(base: &str, theirs: &str, mine: &str, merged: String) -> Result<(), TestCaseError> {
    let chars = |s: &str| s.chars().collect::<HashSet<char>>();
    let (b, t, m, r) = (chars(base), chars(theirs), chars(mine), chars(&merged));

    let survivors: HashSet<char> = t
        .union(&m)
        .copied()
        .filter(|c| !b.contains(c) || (t.contains(c) && m.contains(c)))
        .collect();
    prop_assert_eq!(
        merged.chars().count(),
        r.len(),
        "a char appears twice in {:?}",
        merged
    );
    let resurrected: Vec<&char> = r.difference(&survivors).collect();
    prop_assert!(
        resurrected.is_empty(),
        "deleted chars {:?} came back in {:?}",
        resurrected,
        merged
    );
    let lost: Vec<&char> = survivors.difference(&r).collect();
    prop_assert!(
        lost.is_empty(),
        "chars {:?} one side wrote and no side deleted are missing from {:?}",
        lost,
        merged
    );
    prop_assert_eq!(
        subsequence_of(&merged, &t),
        subsequence_of(theirs, &r),
        "theirs' order lost"
    );
    prop_assert_eq!(
        subsequence_of(&merged, &m),
        subsequence_of(mine, &r),
        "mine's order lost"
    );
    let base_chars: Vec<char> = base.chars().collect();
    for side in [theirs, mine] {
        for (_, inserted) in stretches(&base_chars, side) {
            prop_assert!(
                merged.contains(&inserted),
                "{:?}, inserted by {:?}, is split in {:?}",
                inserted,
                side,
                merged
            );
        }
    }
    let inserted = |side: &HashSet<char>| side - &b;
    let (by_theirs, by_mine) = (inserted(&t), inserted(&m));
    for word in merged.split_whitespace() {
        prop_assert!(
            !(word.chars().any(|c| by_theirs.contains(&c))
                && word.chars().any(|c| by_mine.contains(&c))),
            "{:?} in {:?} mixes text of both sides",
            word,
            merged
        );
    }
    prop_assert_eq!(
        merged,
        expected(base, theirs, mine),
        "same-gap inserts out of order"
    );
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 2000,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn merge_keeps_every_edit_and_no_deleted_char_or_is_a_conflict(
        (base, theirs, mine) in triple()
    ) {
        check(&base, &theirs, &mine)?;
    }

    #[test]
    fn under_any_work_limit_a_merge_keeps_every_edit_or_merges_nothing(
        (base, theirs, mine) in triple(),
        limit in prop_oneof![Just(0u64), 0..400u64, Just(u64::MAX)],
    ) {
        let forward = outcome_within(limit, &base, &theirs, &mine);
        let swapped = outcome_within(limit, &base, &mine, &theirs);
        prop_assert_eq!(
            std::mem::discriminant(&forward),
            std::mem::discriminant(&swapped),
            "whether the merge is too large or a conflict must not depend on which side is which"
        );
        if forward != Outcome::TooLarge {
            check_outcome(&base, &theirs, &mine, forward)?;
        }
    }

    #[test]
    fn mine_unchanged_gives_theirs((base, theirs, _) in triple()) {
        prop_assert_eq!(merge(&base, &theirs, &base), theirs);
    }

    #[test]
    fn theirs_unchanged_gives_mine((base, _, mine) in triple()) {
        prop_assert_eq!(merge(&base, &base, &mine), mine);
    }
}

/// Merge the file text `theirs` into a block that holds `mine`. While the
/// merge runs, the user types `!`; another device typed `?` before it and its
/// edit arrives after it.
async fn merge_into_a_live_block(base: &str, theirs: &str, mine: &str) -> String {
    let doc = Arc::new(LoroDocument::new_with_peer_id("ours".to_string(), Some(1)).unwrap());
    let backend_of = |doc: &Arc<LoroDocument>| {
        LoroBackend::from_document(doc.clone(), Arc::new(holon_api::SystemClock))
    };
    let backend = backend_of(&doc);
    backend
        .create_block_with_properties(
            EntityUri::no_parent(),
            BlockContent::text(mine),
            Some(EntityUri::block("a")),
            &HashMap::new(),
            &BlockEdges::default(),
        )
        .await
        .unwrap();
    let peer = Arc::new(LoroDocument::new_with_peer_id("peer".to_string(), Some(2)).unwrap());
    peer.apply_update(&doc.export_snapshot().unwrap()).unwrap();
    backend_of(&peer)
        .insert_text("block:a", mine.chars().count(), "?")
        .await
        .unwrap();

    let (merge_reads, typist_waits) = std::sync::mpsc::channel();
    let typist = {
        let backend = backend_of(&doc);
        std::thread::spawn(move || {
            typist_waits.recv().unwrap();
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(backend.insert_text("block:a", 0, "!"))
                .unwrap();
        })
    };
    backend
        .merge_block_text("block:a", &mut |current| {
            merge_reads.send(())?;
            // Time for the key press to land between the read and the write,
            // if the lock lets it.
            std::thread::sleep(Duration::from_millis(5));
            Ok(Some(merge(base, theirs, &current.text).as_str().into()))
        })
        .await
        .unwrap();
    typist.join().unwrap();
    doc.apply_update(&peer.export_snapshot().unwrap()).unwrap();
    backend.get_block("block:a").await.unwrap().content
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 100,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn a_merge_into_a_live_block_keeps_a_key_press_and_a_peer_edit(
        (base, theirs, mine) in separate_words_triple()
    ) {
        let text = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(merge_into_a_live_block(&base, &theirs, &mine));
        for typed in ['!', '?'] {
            prop_assert_eq!(text.matches(typed).count(), 1, "{:?} in {:?}", typed, text);
        }
        prop_assert_eq!(text.replace(['!', '?'], ""), expected(&base, &theirs, &mine));
    }
}

#[test]
fn a_char_mine_deleted_does_not_come_back() {
    assert_eq!(merge("abcdef", "abcABCeDf", "abf"), "abABCDf");
}

#[test]
fn concurrent_inserts_into_one_gap_put_mine_first() {
    assert_eq!(
        without_conflicts("", "SS", "k"),
        Outcome::Merged("kSS".into())
    );
    assert_eq!(
        without_conflicts("ab", "abSS", "abk"),
        Outcome::Merged("abkSS".into())
    );
}

/// Merged, the edits mix into "xzyw".
#[test]
fn edits_of_one_word_are_a_conflict() {
    assert_eq!(outcome("abcd", "xbyd", "azcw"), Outcome::Conflict);
}

#[test]
fn edits_of_two_words_merge() {
    assert_eq!(merge("ab cd", "xb cd", "ab cy"), "xb cy");
}

/// Strings do not say WHICH of equal chars a side deleted. Both sides deleting
/// one `b` of a run is one edit, as when both sides make the same change.
#[test]
fn equal_chars_deleted_by_both_sides_are_one_delete() {
    assert_eq!(merge("bbbaaa", "bbaaa", "bbaaa"), "bbaaa");
}

/// Merged, both replaced words mix into "Svtd 0". Equal replacements are a
/// conflict too; the caller never merges two equal texts. Repeated chars: the
/// unique-char oracle of the properties cannot judge it.
#[test]
fn two_replacements_of_one_word_are_a_conflict() {
    for (theirs, mine) in [
        ("Saved 0", "edit 0"),
        ("edit 0", "Saved 0"),
        ("Saved 0 x", "Saved 0"),
        ("Saved 0", "Saved 0"),
    ] {
        assert_eq!(outcome("Headline 0", theirs, mine), Outcome::Conflict);
    }
}

// Repeated chars: the strings no longer say which base char a side kept, so
// only properties that hold for ANY minimal diff are checked:
// - a side left at `base` yields the other side exactly;
// - against a side that only inserts, the merge holds exactly the chars of
//   `base`, plus what each side added, minus what the editing side removed
//   (counted as a multiset);
// - two insert-only sides both survive whole, in their order.

const WORDS: &[&str] = &["a", "b", " ", "  ", "\n", "ab", "ba", "the", "at", "cat\n"];

fn repeated_text() -> impl Strategy<Value = String> {
    prop_oneof![
        "[ab \n]{0,16}",
        prop::collection::vec(prop::sample::select(WORDS), 0..8).prop_map(|w| w.concat()),
    ]
}

fn fragment() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => Just(String::new()),
        1 => prop::sample::select(WORDS).prop_map(str::to_owned),
        1 => "[abc \n]{1,3}",
    ]
}

/// `base` with each char kept with probability 0.7 and a fragment put into each
/// gap.
fn rewrite(base: &str) -> BoxedStrategy<String> {
    let len = base.chars().count();
    edit_with(base, prop::collection::vec(prop::bool::weighted(0.7), len))
}

/// `base` with a fragment put into each gap. Keeping every char is a constant,
/// not a generated value, so shrinking cannot turn it into a delete.
fn insert_into(base: &str) -> BoxedStrategy<String> {
    let len = base.chars().count();
    edit_with(base, Just(vec![true; len]))
}

fn edit_with(
    base: &str,
    keep: impl Strategy<Value = Vec<bool>> + 'static,
) -> BoxedStrategy<String> {
    let chars: Vec<char> = base.chars().collect();
    (keep, prop::collection::vec(fragment(), chars.len() + 1))
        .prop_map(move |(kept, inserts)| {
            let mut out = String::new();
            for gap in 0..=chars.len() {
                out.push_str(&inserts[gap]);
                if gap < chars.len() && kept[gap] {
                    out.push(chars[gap]);
                }
            }
            out
        })
        .boxed()
}

fn base_with(
    sides: impl Fn(&str) -> (BoxedStrategy<String>, BoxedStrategy<String>) + 'static,
) -> impl Strategy<Value = (String, String, String)> {
    repeated_text().prop_flat_map(move |base| {
        let (a, b) = sides(&base);
        (Just(base), a, b)
    })
}

fn char_counts(s: &str) -> std::collections::BTreeMap<char, i64> {
    let mut counts = std::collections::BTreeMap::new();
    for c in s.chars() {
        *counts.entry(c).or_insert(0) += 1;
    }
    counts
}

fn is_subsequence(small: &str, big: &str) -> bool {
    let mut big = big.chars();
    small.chars().all(|c| big.any(|d| d == c))
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 2000,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn repeated_chars_theirs_unchanged_gives_mine(
        (base, mine, _) in base_with(|b| (rewrite(b), Just(String::new()).boxed()))
    ) {
        prop_assert_eq!(merge(&base, &base, &mine), mine);
    }

    #[test]
    fn repeated_chars_mine_unchanged_gives_theirs(
        (base, theirs, _) in base_with(|b| (rewrite(b), Just(String::new()).boxed()))
    ) {
        prop_assert_eq!(merge(&base, &theirs, &base), theirs);
    }

    #[test]
    fn repeated_chars_against_an_insert_only_side_count_every_edit(
        (base, edited, inserted) in base_with(|b| (rewrite(b), insert_into(b))),
        limit in prop_oneof![Just(0u64), 0..400u64, Just(u64::MAX)],
    ) {
        let mut want = char_counts(&base);
        for (side, sign) in [(&edited, 1), (&inserted, 1), (&base, -2)] {
            for (c, n) in char_counts(side) {
                *want.entry(c).or_insert(0) += sign * n;
            }
        }
        want.retain(|_, n| *n != 0);
        for (theirs, mine) in [(&edited, &inserted), (&inserted, &edited)] {
            let Outcome::Merged(merged) = outcome_within(limit, &base, theirs, mine) else {
                continue;
            };
            prop_assert_eq!(
                char_counts(&merged),
                want.clone(),
                "merge({:?}, {:?}, {:?}) = {:?}",
                base,
                theirs,
                mine,
                merged
            );
        }
    }

    #[test]
    fn repeated_chars_insert_only_sides_both_survive(
        (base, theirs, mine) in base_with(|b| (insert_into(b), insert_into(b)))
    ) {
        let without = without_conflicts(&base, &theirs, &mine);
        let outcome = outcome(&base, &theirs, &mine);
        prop_assert!(outcome == Outcome::Conflict || outcome == without, "{:?}", outcome);
        let Outcome::Merged(merged) = without else {
            return Err(TestCaseError::fail(format!("{without:?}")));
        };
        prop_assert!(is_subsequence(&theirs, &merged), "theirs {:?} lost in {:?}", theirs, merged);
        prop_assert!(is_subsequence(&mine, &merged), "mine {:?} lost in {:?}", mine, merged);
        prop_assert_eq!(
            merged.chars().count() + base.chars().count(),
            theirs.chars().count() + mine.chars().count()
        );
    }
}

/// A side's edit of a base of few letters: which base chars it keeps, and the
/// text it inserts into each gap. Inserted letters are never base letters: the
/// strings could not show which of two equal letters a side kept. Each side
/// inserts its own letters, so a merged word shows whose text it holds.
type LetterEdit = (Vec<bool>, Vec<String>);

const FIRST_LETTERS: &str = "de";
const SECOND_LETTERS: &str = "fg";

fn letter_edit(len: usize, letters: &str) -> impl Strategy<Value = LetterEdit> {
    let letters = prop::string::string_regex(&format!("[{letters}]{{1,3}}")).unwrap();
    let fragment = prop_oneof![2 => Just(String::new()), 1 => letters];
    (
        prop::collection::vec(prop::bool::weighted(0.7), len),
        prop::collection::vec(fragment, len + 1),
    )
}

fn letter_triple() -> impl Strategy<Value = (String, LetterEdit, LetterEdit)> {
    prop_oneof!["[ab ]{0,10}", "[abc ]{0,10}"].prop_flat_map(|base| {
        let len = base.chars().count();
        (
            Just(base),
            letter_edit(len, FIRST_LETTERS),
            letter_edit(len, SECOND_LETTERS),
        )
    })
}

/// Only the first edit inserts text.
fn one_inserting_side() -> impl Strategy<Value = (String, LetterEdit, LetterEdit)> {
    letter_triple().prop_map(|(base, inserting, mut deleting)| {
        deleting.1.iter_mut().for_each(String::clear);
        (base, inserting, deleting)
    })
}

/// Both edits insert text: one that inserts nothing gets its first letter into
/// the gap `at`.
fn two_inserting_sides() -> impl Strategy<Value = (String, LetterEdit, LetterEdit)> {
    letter_triple()
        .prop_flat_map(|(base, theirs, mine)| {
            let len = base.chars().count();
            (Just(base), Just(theirs), Just(mine), 0..=len)
        })
        .prop_map(|(base, mut theirs, mut mine, at)| {
            for (side, letters) in [(&mut theirs, FIRST_LETTERS), (&mut mine, SECOND_LETTERS)] {
                if side.1.iter().all(String::is_empty) {
                    side.1[at] = letters[..1].to_string();
                }
            }
            (base, theirs, mine)
        })
}

/// The edited text, and the text it inserted between each two base chars it
/// kept.
fn apply_letters(base: &[char], (keep, inserts): &LetterEdit) -> (String, Vec<String>) {
    let (mut text, mut inserted, mut runs) = (String::new(), String::new(), Vec::new());
    for gap in 0..=base.len() {
        text.push_str(&inserts[gap]);
        inserted.push_str(&inserts[gap]);
        if gap < base.len() && keep[gap] {
            text.push(base[gap]);
            runs.push(std::mem::take(&mut inserted));
        }
    }
    runs.push(inserted);
    (text, runs)
}

fn without_conflicts(base: &str, theirs: &str, mine: &str) -> Outcome {
    TransientLoroTextMerge::default()
        .without_conflicts()
        .merge_text(base, theirs, mine)
        .unwrap_or_else(|e| panic!("merge_text({base:?}, {theirs:?}, {mine:?}) failed: {e:#}"))
}

/// A conflict, or the merge without conflicts, which holds each side's
/// inserted text in one piece and no word with letters of both sides. Which
/// base letters it keeps is not checked: no oracle holds yet when the sides
/// delete equal letters.
fn check_letters(base: &str, theirs: &LetterEdit, mine: &LetterEdit) -> Result<(), TestCaseError> {
    let chars: Vec<char> = base.chars().collect();
    let ((theirs_text, theirs_runs), (mine_text, mine_runs)) =
        (apply_letters(&chars, theirs), apply_letters(&chars, mine));
    let Outcome::Merged(merged) = outcome(base, &theirs_text, &mine_text) else {
        return Ok(());
    };
    for run in theirs_runs.iter().chain(&mine_runs) {
        prop_assert!(
            merged.contains(run.as_str()),
            "merge({:?}, {:?}, {:?}) = {:?} split {:?}",
            base,
            theirs_text,
            mine_text,
            merged,
            run
        );
    }
    for word in merged.split_whitespace() {
        prop_assert!(
            !(word.contains(|c| FIRST_LETTERS.contains(c))
                && word.contains(|c| SECOND_LETTERS.contains(c))),
            "merge({:?}, {:?}, {:?}) = {:?} mixes {:?}",
            base,
            theirs_text,
            mine_text,
            merged,
            word
        );
    }
    prop_assert_eq!(
        Outcome::Merged(merged),
        without_conflicts(base, &theirs_text, &mine_text)
    );
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 2000,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn repeated_letters_inserted_by_both_sides_stay_whole_or_are_a_conflict(
        (base, theirs, mine) in two_inserting_sides()
    ) {
        check_letters(&base, &theirs, &mine)?;
    }

    /// shortcut: compared with the merger without its conflicts, as no oracle
    /// of which letters survive holds yet when the sides delete equal letters;
    /// check the letters once one does.
    #[test]
    fn repeated_letters_inserted_by_one_side_merge_as_without_conflicts(
        (base, inserting, deleting) in one_inserting_side()
    ) {
        let chars: Vec<char> = base.chars().collect();
        let (a, b) = (apply_letters(&chars, &inserting).0, apply_letters(&chars, &deleting).0);
        for (theirs, mine) in [(&a, &b), (&b, &a)] {
            let without = without_conflicts(&base, theirs, mine);
            prop_assert!(matches!(without, Outcome::Merged(_)), "{:?}", without);
            prop_assert_eq!(
                outcome(&base, theirs, mine),
                without,
                "merge({:?}, {:?}, {:?})",
                base,
                theirs,
                mine
            );
        }
    }
}

/// Both sides replace the first "ab" of "abab", one with "de", one with "fg".
#[test]
fn repeated_letters_replaced_by_both_sides_stay_readable() {
    let side = |inserted: &str| -> LetterEdit {
        let mut inserts = vec![String::new(); 5];
        inserts[0] = inserted.to_string();
        (vec![false, false, true, true], inserts)
    };
    check_letters("abab", &side("de"), &side("fg")).unwrap();
}

/// `theirs` keeps both base chars, though its line `\n` equals the base's
/// first line.
#[test]
fn an_insert_only_side_keeps_the_chars_of_a_line_it_extends() {
    let (base, theirs, mine) = ("\n ", "a\n \n\n", "\n\n ");
    let merged = merge(base, theirs, mine);
    assert!(
        is_subsequence(theirs, &merged) && is_subsequence(mine, &merged),
        "both insert-only sides must survive whole in {merged:?}"
    );
    assert_eq!(merged.chars().count(), 6, "{merged:?}");
}

#[test]
fn an_unchanged_side_yields_the_edit_despite_repeated_chars() {
    for (base, edited) in [
        ("a ", " b "),
        ("  bdca  ", "        "),
        ("ec   ", " ba    "),
        ("sat and", "milk DONE eggs buy a"),
        ("and eggs mat", "call DONE the buy milk"),
    ] {
        assert_eq!(
            merge(base, base, edited),
            edited,
            "theirs unchanged, base {base:?}"
        );
        assert_eq!(
            merge(base, edited, base),
            edited,
            "mine unchanged, base {base:?}"
        );
    }
}

/// Sides are diffed by grapheme cluster: replacing `e` by `e` + combining acute
/// replaces the whole cluster, so the other side's delete of `e` cannot leave
/// the accent dangling.
#[test]
fn a_combining_mark_stays_with_its_base_char() {
    assert_eq!(merge("e", "", "e\u{301}"), "e\u{301}");
}

/// A cluster's chars move as one unit, but a merge can still put two clusters
/// next to each other: theirs replaces the family, mine appends a child.
#[test]
fn concurrent_edits_of_one_emoji_cluster_keep_both_clusters() {
    assert_eq!(
        without_conflicts("👨‍👩‍👧", "👨‍👩", "👨‍👩‍👧👦"),
        Outcome::Merged("👨‍👩👦".into())
    );
}

const MARKER: &str = "ZZSECRETZZ";
const MARKER_AT: usize = 100;

/// xorshift64*, so the large texts below are the same on every run.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33) as usize % n
    }
}

/// `len` chars over `abcd` with [`MARKER`] at [`MARKER_AT`], and a line break
/// after every `line_len` chars when given.
fn noise(len: usize, line_len: Option<usize>) -> Vec<char> {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut text: Vec<char> = (0..len)
        .map(|i| match line_len {
            Some(n) if i % n == n - 1 => '\n',
            _ => b"abcd"[rng.below(4)] as char,
        })
        .collect();
    text.splice(MARKER_AT..MARKER_AT + MARKER.len(), MARKER.chars());
    text
}

/// `text` with `count` letters at scattered positions replaced by one of
/// `wxyz`, none within two chars of [`MARKER`].
fn substitute(text: &[char], count: usize) -> String {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut out = text.to_vec();
    let near_marker = MARKER_AT - 2..MARKER_AT + MARKER.len() + 2;
    let mut done = 0;
    while done < count {
        let at = rng.below(out.len());
        if near_marker.contains(&at) || !"abcd".contains(out[at]) {
            continue;
        }
        out[at] = b"wxyz"[rng.below(4)] as char;
        done += 1;
    }
    out.into_iter().collect()
}

#[test]
fn a_delete_holds_against_a_side_with_many_edits() {
    for (line_len, edits) in [(None, 3_000), (Some(60), 50)] {
        let base = noise(60_000, line_len);
        let theirs = substitute(&base, edits);
        let base: String = base.into_iter().collect();
        let mine = base.replacen(MARKER, "", 1);
        let want = theirs.replacen(MARKER, "", 1);
        for (theirs, mine) in [(&theirs, &mine), (&mine, &theirs)] {
            match outcome(&base, theirs, mine) {
                Outcome::Merged(merged) => assert!(
                    merged == want,
                    "lines of {line_len:?}: the merge must drop the marker one side deleted and \
                     keep the other side's {edits} substitutions; marker in merge: {}",
                    merged.contains(MARKER)
                ),
                Outcome::TooLarge => assert!(edits > 50, "{edits} edits are merged"),
                Outcome::Conflict => panic!("the marker is far from every substitution"),
            }
        }
    }
}

#[test]
fn a_side_rewriting_a_long_text_is_too_large_to_merge() {
    let base: String = noise(60_000, None).into_iter().collect();
    let theirs: String = base.chars().rev().collect();
    let mine = format!("{base}Q");
    for (theirs, mine) in [(&theirs, &mine), (&mine, &theirs)] {
        assert_eq!(outcome(&base, theirs, mine), Outcome::TooLarge);
    }
}
