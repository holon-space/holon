use holon_file_sync::format::Merge;
use holon_file_sync::format::MergeEnd;
use holon_file_sync_ports::adapters::merge::TextMerge;
use proptest::prelude::*;

/// More work than the merge does for one text.
const TOO_LONG: usize = 20_000;

fn insert(base: &str, at: usize, text: &str) -> String {
    format!("{}{text}{}", &base[..at], &base[at..])
}

proptest! {
    /// Each side has its own letters, so the place of each insert is certain.
    #[test]
    fn new_text_of_both_sides_stays_and_the_store_comes_first(
        base in "[a-e ]{0,30}",
        file in "[x-z]{1,6}",
        store in "[p-r]{1,6}",
        (file_at, store_at) in any::<(prop::sample::Index, prop::sample::Index)>(),
        same_place in any::<bool>(),
    ) {
        let file_at = file_at.index(base.len() + 1);
        let store_at = if same_place { file_at } else { store_at.index(base.len() + 1) };
        let expected = if store_at <= file_at {
            insert(&insert(&base, file_at, &file), store_at, &store)
        } else {
            insert(&insert(&base, store_at, &store), file_at, &file)
        };
        prop_assert_eq!(
            TextMerge::default().merge(
                &base,
                &insert(&base, file_at, &file),
                &insert(&base, store_at, &store),
            ),
            MergeEnd::Merged(expected)
        );
    }
}

/// Example: the limit is one number, and a drawn text near it costs seconds.
#[test]
fn a_text_with_too_many_changes_is_not_merged() {
    let base = "a".repeat(TOO_LONG);
    let end = TextMerge::default().merge(&base, &"b".repeat(TOO_LONG), &format!("{base}c"));
    assert_eq!(end, MergeEnd::TooLarge);
}

/// The edits of one side. The numbers count words of the base; one that is too
/// large starts again at the first word.
#[derive(Debug, Clone, Default)]
struct Edits {
    deleted: Option<usize>,
    /// The word, the letter in it or the whole word, and what stands there now.
    changed: Option<(usize, Option<usize>, String)>,
    /// The word stands before this word of the base, or at the end.
    inserted: Option<(usize, String)>,
}

impl Edits {
    /// The word `i` after the edits.
    fn word(&self, base: &[String], i: usize) -> Option<String> {
        if self.deleted.is_some_and(|at| at % base.len() == i) {
            return None;
        }
        let mut word = base[i].clone();
        if let Some((at, letter, typed)) = &self.changed
            && at % base.len() == i
        {
            match letter.map(|letter| letter % word.len()) {
                Some(letter) => word.replace_range(letter..=letter, typed),
                None => word.clone_from(typed),
            }
        }
        Some(word)
    }

    fn text(&self, base: &[String]) -> String {
        let new = |i| {
            let new = self.inserted.as_ref();
            new.filter(|(at, _)| at % (base.len() + 1) == i)
                .map(|(_, word)| word.clone())
        };
        let words = (0..base.len()).flat_map(|i| [new(i), self.word(base, i)]);
        Vec::from_iter(words.chain([new(base.len())]).flatten()).join(" ")
    }
}

fn edits(letters: &'static str) -> impl Strategy<Value = Edits> {
    (
        prop::option::of(0..6_usize),
        prop::option::of((0..6_usize, prop::option::of(0..5_usize), letters)),
        prop::option::of((0..7_usize, letters)),
    )
        .prop_map(|(deleted, changed, inserted)| Edits {
            deleted,
            changed,
            inserted,
        })
}

const OF_THE_FILE: std::ops::RangeInclusive<char> = 'x'..='z';
const OF_THE_STORE: std::ops::RangeInclusive<char> = 'p'..='r';

/// The words of a base differ, so each has one place.
fn case() -> impl Strategy<Value = (Vec<String>, Edits, Edits)> {
    let base = prop::collection::btree_set("[a-e]{2,5}", 1..6)
        .prop_map(Vec::from_iter)
        .prop_shuffle();
    (base, edits("[x-z]{1,3}"), edits("[p-r]{1,3}"))
}

/// The merge works by letters, so it keeps letters and not words: the core
/// decides which merged text it uses.
#[test]
fn each_letter_that_a_side_typed_stays_beside_each_edit_of_the_other_one() {
    let check = |base: &[String], file: &Edits, store: &Edits| {
        let (b, f, s) = (base.join(" "), file.text(base), store.text(base));
        if b == f || b == s || f == s {
            return Ok(());
        }
        let MergeEnd::Merged(merged) = TextMerge::default().merge(&b, &f, &s) else {
            return Err(TestCaseError::fail("a short text is too large"));
        };
        for (side, letters) in [(&f, OF_THE_FILE), (&s, OF_THE_STORE)] {
            let typed =
                |text: &str| String::from_iter(text.chars().filter(|c| letters.contains(c)));
            prop_assert_eq!(
                typed(side),
                typed(&merged),
                "{:?} {:?} {:?}: {:?}",
                b,
                f,
                s,
                merged
            );
        }
        Ok(())
    };
    let deleted = Edits {
        deleted: Some(1),
        ..Edits::default()
    };
    let changed = |typed: &str| Edits {
        changed: Some((1, Some(2), typed.into())),
        ..Edits::default()
    };
    let base = ["bad", "cabbed", "ace"].map(String::from);
    check(&base, &changed("x"), &deleted).expect("Holon deletes the word");
    check(&base, &deleted, &changed("p")).expect("the file deletes the word");
    proptest!(|((base, file, store) in case())| check(&base, &file, &store)?);
}
