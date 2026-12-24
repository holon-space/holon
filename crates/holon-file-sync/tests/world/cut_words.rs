//! One side takes all words of a line, and the other one changes the line at
//! the same time (WHOLEWORD1987).

use std::cell::RefCell;
use std::collections::BTreeMap;

use holon_file_sync::format::Merge;
use holon_file_sync::format::MergeEnd;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::RngSeed;
use proptest::test_runner::TestRunner;

use super::calls::Kind;
use super::case::Action;
use super::case::Case;
use super::case::FILE;
use super::case::SaveHow;
use super::case::page_id;
use super::disk::Fault;
use super::editors::HolonOp;
use super::editors::TextOp;
use super::editors::page_lines;
use super::fault_cases::open;
use super::format::CharMerge;
use super::format::read_outline;
use super::format::use_org;
use super::property::Start;
use super::property::random_seed;
use super::property::run_watched;
use super::quality::noticed_copies;

const MERGED: &str = "a line without words on one side has the whole text of the other side";
pub const KEPT: &str = "beside a line without words a kept copy tells the two texts";
pub const ENDS: [&str; 2] = [MERGED, KEPT];
const LOST_BY_THE_STORE: &str =
    "a stop took the edit of Holon out of the store, the file has its text";

/// `file` or `holon` has no words. The line may have the words of the other
/// side only whole; without a merge that gives them, the other text of this line
/// is in `kept`, see [`texts_of`].
pub fn whole_or_kept(
    merge: &dyn Merge,
    base: &str,
    file: &str,
    holon: &str,
    end: &str,
    kept: &[String],
) -> Result<&'static str, String> {
    let words = if file.is_empty() { holon } else { file };
    assert!(!words.is_empty() && (file.is_empty() || holon.is_empty()));
    let whole = matches!(merge.merge(base, file, holon), MergeEnd::Merged(m) if m == words);
    let other = if end == words { "" } else { words };
    if end == words && whole {
        Ok(MERGED)
    } else if (end == words || end.is_empty()) && kept.iter().any(|text| text == other) {
        Ok(KEPT)
    } else {
        Err(format!(
            "from {base:?} to {file:?} in the file and {holon:?} in Holon ends as {end:?}, in kept copies {kept:?}"
        ))
    }
}

/// The texts of this line in the kept copies.
pub fn texts_of(line: &str, copies: &[&str]) -> Vec<String> {
    let lines = copies.iter().flat_map(|copy| read_outline(copy));
    let lines = lines.flat_map(|outline| outline.lines);
    lines
        .filter(|l| l.id.as_deref() == Some(line))
        .map(|l| l.text)
        .collect()
}

/// A copy tells the two texts only when it has the other text of this line.
#[test]
fn a_kept_copy_of_another_line_tells_nothing() {
    use_org(false);
    let copy = |first: &str, second: &str| {
        format!("#+ID: p1\n#+TITLE: a\n- {first} <<l1>>\n- {second} <<l2>>\n")
    };
    let [words, none] = ["w1 w2", ""];
    for (end, copy, told) in [
        (words, Some(copy(none, "w3")), true),
        (words, Some(copy(words, none)), false),
        (words, None, false),
        (none, Some(copy(words, "w3")), true),
        (none, Some(copy(none, words)), false),
        (none, None, false),
        ("w2", Some(copy(words, "w3")), false),
    ] {
        let copies = Vec::from_iter(copy.as_deref());
        let kept = texts_of("l1", &copies);
        for (file, holon) in [(none, words), (words, none)] {
            let is = whole_or_kept(&CharMerge, "w1", file, holon, end, &kept);
            assert_eq!(is.ok(), told.then_some(KEPT), "{end:?} {copy:?}");
        }
    }
}

#[derive(Debug, Clone)]
struct Pair {
    org: bool,
    /// The line has more than one word.
    longer: bool,
    at: usize,
    /// `None`: both sides take all words.
    other: Option<Other>,
    file_first: bool,
    how: SaveHow,
    /// Edits of the next line: before the pair, and between its two edits.
    beside: [Option<bool>; 2],
    after: &'static [Action],
}

#[derive(Debug, Clone, Copy)]
enum Other {
    InHolon(HolonOp),
    InFile(TextOp),
}

const OTHERS: [Other; 9] = [
    Other::InHolon(HolonOp::Edit),
    Other::InHolon(HolonOp::Prepend),
    Other::InHolon(HolonOp::Append),
    Other::InHolon(HolonOp::Middle),
    Other::InHolon(HolonOp::LongText),
    Other::InFile(TextOp::Edit),
    Other::InFile(TextOp::Append),
    Other::InFile(TextOp::Middle),
    Other::InFile(TextOp::LongText),
];

const STOP: Action = Action::Crash { back: 0 };
const fn fails(kind: Kind) -> Action {
    Action::ReleaseKind {
        kind,
        fault: Fault::After,
    }
}

static AFTER: [&[Action]; 9] = [
    &[],
    &[Action::RunUntil(Kind::Read), STOP],
    &[Action::RunUntil(Kind::Keep), STOP],
    &[Action::RunUntil(Kind::Apply), STOP],
    &[Action::RunUntil(Kind::Change), STOP],
    &[Action::RunUntil(Kind::SaveRecords), STOP],
    &[fails(Kind::Keep)],
    &[fails(Kind::Apply)],
    &[fails(Kind::Change)],
];

/// The texts by line id on both sides, and the kept copies with a notice.
#[derive(Debug, Default)]
struct Look {
    order: Vec<String>,
    holon: BTreeMap<String, String>,
    file: BTreeMap<String, String>,
    copies: Vec<String>,
}

fn look(case: &Case<'_>) -> Look {
    let rows = page_lines(&case.world.store, &page_id());
    let id = |row: &holon_file_sync::store_port::StoredBlock| row.block.id.id().to_string();
    let file = case.world.disk.text(FILE).map(read_outline);
    let lines = file.and_then(Result::ok).unwrap_or_default().lines;
    Look {
        order: rows.iter().map(id).collect(),
        holon: (rows.iter().map(|r| (id(r), r.block.content.clone()))).collect(),
        file: (lines.into_iter().filter_map(|l| Some((l.id?, l.text)))).collect(),
        copies: (noticed_copies(&case.world.disk, &case.notices_at_rest).into_iter())
            .map(str::to_string)
            .collect(),
    }
}

impl Pair {
    fn steps(&self) -> (Vec<Action>, Vec<Action>) {
        let holon = |op, at| Action::Holon { op, at, other: 0 };
        let typed = |op, at| Action::Type {
            buffer: 0,
            op,
            at,
            other: 0,
        };
        let (in_file, in_holon) = match self.other {
            None => (TextOp::CutWords, HolonOp::CutWords),
            Some(Other::InHolon(op)) => (TextOp::CutWords, op),
            Some(Other::InFile(op)) => (op, HolonOp::CutWords),
        };
        let next = self.at + 1;
        let [before, between] = self.beside;
        let mut first = Vec::from_iter(self.longer.then(|| holon(HolonOp::Append, self.at)));
        first.push(Action::Rest);
        let mut pair = vec![open(0)];
        pair.extend(before.map(|in_file| match in_file {
            true => typed(TextOp::Append, next),
            false => holon(HolonOp::Append, next),
        }));
        let save = Action::Save {
            buffer: 0,
            how: self.how,
        };
        let mut sides = [
            vec![typed(in_file, self.at), save],
            vec![holon(in_holon, self.at)],
        ];
        if !self.file_first {
            sides.reverse();
        }
        let [one, two] = sides;
        pair.extend(one);
        pair.extend(between.map(|_| holon(HolonOp::Append, next)));
        pair.extend(two);
        (first, pair)
    }

    /// What the line ended as; `None` when no side has words.
    fn run(&self) -> Result<Option<&'static str>, String> {
        let (first, pair) = self.steps();
        let (base, both) = (first.len() - 1, first.len() + pair.len() - 1);
        let after = self.after.iter().map(Action::Maybe);
        let steps: Vec<Action> = (first.into_iter().chain(pair))
            .chain(after)
            .chain([Action::Rest])
            .collect();
        let mut looks = Vec::new();
        run_watched(self.org, Start::Both, &steps, &mut |case| {
            looks.push(look(case))
        })?;
        let line = &looks[base].order[self.at];
        let (base, file, holon) = (
            &looks[base].holon[line],
            &looks[both].file[line],
            &looks[both].holon[line],
        );
        let last = looks.last().unwrap();
        let (end, copies) = (&last.holon[line], &last.copies);
        if self.other.is_none() {
            let gone = [base, file, holon, end].map(|text| text.is_empty());
            return match gone == [false, true, true, true] && copies.is_empty() {
                true => Ok(None),
                false => Err(format!(
                    "both sides cut {base:?}: {file:?}, {holon:?}, then {end:?}, {copies:?}"
                )),
            };
        }
        // The look right behind the stop: Holon did nothing yet.
        if matches!(self.after.last(), Some(Action::Crash { .. }))
            && looks[both + self.after.len()].holon[line] == *base
        {
            return match end == file {
                true => Ok(Some(LOST_BY_THE_STORE)),
                false => Err(format!("only the file has an edit, {file:?}: {end:?}")),
            };
        }
        let copies = Vec::from_iter(copies.iter().map(String::as_str));
        let kept = texts_of(line, &copies);
        whole_or_kept(&CharMerge, base, file, holon, end, &kept).map(Some)
    }
}

fn never_came(ends: &BTreeMap<Option<&str>, u64>) -> Vec<Option<&'static str>> {
    // The merge by characters never gives the whole text of one side.
    let wanted = [None, Some(LOST_BY_THE_STORE), Some(KEPT)];
    (wanted.into_iter())
        .filter(|end| !ends.contains_key(end))
        .collect()
}

/// Each edit of the other side, in both orders and with a stop or a failure
/// behind the two.
#[test]
fn one_side_takes_all_words_of_a_line() {
    let mut ends = BTreeMap::new();
    let mut red = Vec::new();
    for n in 0..160 {
        let bit = |b: usize| n >> b & 1 == 1;
        for (k, after) in AFTER.iter().enumerate() {
            let other = OTHERS.get(n / 16).copied();
            let pair = Pair {
                org: bit(0),
                longer: bit(1),
                at: k % 2,
                other,
                file_first: bit(2),
                how: [SaveHow::InPlace, SaveHow::Rename][usize::from(bit(3))],
                beside: [None; 2],
                after,
            };
            match pair.run() {
                Ok(end) => *ends.entry(end).or_insert(0) += 1,
                Err(why) => red.push(format!("{pair:?}\n{why}")),
            }
        }
    }
    println!("ends: {ends:?}, red: {}", red.len());
    assert!(red.is_empty(), "{}", red[..red.len().min(6)].join("\n\n"));
    assert_eq!(never_came(&ends), []);
}

/// The same among edits of the next line.
#[test]
fn one_side_takes_all_words_of_a_line_among_other_edits() {
    let seed = random_seed().wrapping_add(1_000);
    println!("the seed of the cases: {seed}");
    let mut runner = TestRunner::new(Config {
        cases: Config::default().cases.div_ceil(4),
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(seed),
        ..Config::default()
    });
    let pair = (
        [any::<bool>(), any::<bool>(), any::<bool>()],
        0..2_usize,
        prop::option::weighted(0.9, prop::sample::select(&OTHERS[..])),
        prop::sample::select(vec![SaveHow::InPlace, SaveHow::Rename]),
        [any::<Option<bool>>(), any::<Option<bool>>()],
        prop::sample::select(&AFTER[..]),
    )
        .prop_map(
            |([org, longer, file_first], at, other, how, beside, after)| Pair {
                org,
                longer,
                at,
                other,
                file_first,
                how,
                beside,
                after,
            },
        );
    let ends = RefCell::new(BTreeMap::new());
    let result = runner.run(&pair, |pair| {
        let end = pair.run().map_err(TestCaseError::fail)?;
        *ends.borrow_mut().entry(end).or_insert(0) += 1;
        Ok(())
    });
    println!("ends: {:?}", ends.borrow());
    result.unwrap_or_else(|why| panic!("{why}"));
}
