//! Results that lose no word: a line two times with its notice, a word in a
//! kept copy with its notice, a needless but true notice. A fixed case names
//! the ones it reaches; random runs count them.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_file_sync::notice::Notice;
use holon_file_sync::notice::What;

use super::disk::SimDisk;
use super::oracle::words_in;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Quality {
    /// A word stands two times, and a notice names it or a kept copy has it.
    TwoTimes,
    /// The earlier word stands, the later one is in a kept copy.
    EarlierWord,
    /// A true notice for which the check knows no second side.
    NeedlessNotice,
    /// A value of one side is in a kept copy, not in the store.
    ValueInCopy,
}

pub const ALL: [Quality; 4] = [
    Quality::TwoTimes,
    Quality::EarlierWord,
    Quality::NeedlessNotice,
    Quality::ValueInCopy,
];

/// A quality result with the text that a red would have.
pub type Found = (Quality, String);

/// The most cases with one rule in one random run of 2,048 cases.
pub const LIMIT: usize = 3;

/// The texts of the kept copies that a notice names.
pub fn noticed_copies<'d>(disk: &'d SimDisk, notices: &[Notice]) -> Vec<&'d str> {
    let copy = |n: &Notice| match &n.what {
        What::KeptCopy { at, .. } => disk.text(at.as_str()),
        _ => None,
    };
    notices.iter().filter_map(copy).collect()
}

/// The words of the kept copies that a notice names.
pub fn in_copies(disk: &SimDisk, notices: &[Notice]) -> BTreeSet<String> {
    noticed_copies(disk, notices)
        .into_iter()
        .flat_map(words_in)
        .collect()
}

/// The forms of a fixed case that reach its named rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    Both,
    Outline,
    Org,
}

/// The quality rules that the fixed case `name` reaches in its outline or its
/// `org` form. A case that is not in this list reaches none.
pub fn named(name: &str, org: bool) -> BTreeSet<Quality> {
    use Form::*;
    use Quality::*;
    let list: &[(&str, Form, &[Quality])] = &[
        (
            "a program saves the synced word late, and the word of the other slot stands",
            Both,
            &[EarlierWord],
        ),
        (
            "a program saves the synced word over the page beside two slots",
            Both,
            &[EarlierWord],
        ),
        (
            "a program saves the synced word over the page",
            Both,
            &[EarlierWord],
        ),
        (
            "a program exchanges the page for one with the synced word",
            Both,
            &[EarlierWord],
        ),
        (
            "an earlier slot without the id stands over a later save of the repaired page",
            Both,
            &[EarlierWord],
        ),
        (
            "the other slot ends while the job of the later slot hangs",
            Both,
            &[EarlierWord],
        ),
        (
            "the same 310 s later, and a look at the slot fails",
            Both,
            &[EarlierWord],
        ),
        (
            "two slots, the earlier one shows the line without its id",
            Both,
            &[EarlierWord],
        ),
        (
            "two slots, the earlier one shows the line without its id, then its text goes over the page",
            Both,
            &[EarlierWord],
        ),
        (
            "a stop after a take-in made a new line, before its record; then Holon edits that line",
            Both,
            &[NeedlessNotice, ValueInCopy],
        ),
        (
            "a garbled save between two late halves keeps the later slot word in a copy",
            Both,
            &[NeedlessNotice],
        ),
        (
            "a buffer from before a value shown in part saves over it, beside a line that the format cannot write",
            Outline,
            &[ValueInCopy],
        ),
        (
            "a program sets a value in the later slot text, and the page of Holon has a refused text: the value stays in the copy",
            Both,
            &[ValueInCopy],
        ),
        (
            "a program writes into a slot whose old text is no outline",
            Both,
            &[ValueInCopy],
        ),
        (
            "a slot without a readable old text has a line below another one and a new line",
            Both,
            &[ValueInCopy],
        ),
        (
            "a slot without a readable old text has two lines in another order and a new line",
            Both,
            &[ValueInCopy],
        ),
        (
            "an old text goes into a slot whose old text is broken, beside a value of Holon",
            Both,
            &[ValueInCopy],
        ),
        (
            "the later slot text has a new title, and the page of Holon has a refused text",
            Both,
            &[ValueInCopy],
        ),
        (
            "the same with a rest between the saves",
            Outline,
            &[ValueInCopy],
        ),
        (
            "the same, and the other line cannot be written",
            Outline,
            &[ValueInCopy],
        ),
        (
            "the same, and the program read the value and took it out",
            Both,
            &[ValueInCopy],
        ),
        (
            "the same, and the program typed another value",
            Outline,
            &[ValueInCopy],
        ),
        (
            "two saves of a buffer from before a value shown in part, beside a line that the format cannot write",
            Outline,
            &[ValueInCopy],
        ),
        (
            "Holon deletes a line of a marked text after a stop, and the old text is no page",
            Org,
            &[NeedlessNotice],
        ),
        (
            "a program takes away a line that another one shows without its id and edits in a slot",
            Both,
            &[NeedlessNotice],
        ),
        (
            "a slot gets a line without its task, and Holon deleted this line",
            Both,
            &[NeedlessNotice],
        ),
        (
            "a late old text in a slot shows a deleted line under another one",
            Both,
            &[NeedlessNotice],
        ),
        (
            "R2SAVED 1: a late word, a second one, then the page is saved with the first one again",
            Both,
            &[EarlierWord],
        ),
        (
            "a person takes a word back in the page while a slot with it writes the store",
            Both,
            &[EarlierWord],
        ),
        (
            "another program saves the page as it is while a slot writes the store",
            Both,
            &[NeedlessNotice],
        ),
        // The disk shows the same as in the case before, where a person took a
        // word back: the core cannot tell them apart.
        (
            "R2SAVED 2: the same, and another program saves the page as it is",
            Both,
            &[NeedlessNotice],
        ),
        // The same bytes as an undo in the page: the word of the slot goes to
        // a copy.
        (
            "a program saves the text of its open over a word that another one saved late into its slot",
            Both,
            &[NeedlessNotice],
        ),
        (
            "a page brings the word of the older one of two slots",
            Both,
            &[EarlierWord],
        ),
        (
            "a slot without the id of a line, then the other slot is saved again and goes over the page",
            Both,
            &[EarlierWord],
        ),
        (
            "an old buffer saves the page while such a word stands only in the store",
            Both,
            &[EarlierWord],
        ),
        (
            "a buffer from before the title of Holon is saved, then a refused text",
            Org,
            &[NeedlessNotice],
        ),
        (
            "a save is cut in a letter in a slot whose look hangs over a rest",
            Both,
            &[NeedlessNotice],
        ),
        (
            "a stop before the record of a deletion, then the user takes the deletion back",
            Both,
            &[NeedlessNotice],
        ),
        (
            "a stop before the record of a take-in, then the user takes the edit back",
            Both,
            &[NeedlessNotice],
        ),
        (
            "a person takes a word back in the page while a slot with it writes the store, and a stop after the copy",
            Both,
            &[EarlierWord],
        ),
        (
            "another program saves the page as it is while a slot writes the store, and a stop after the copy",
            Both,
            &[NeedlessNotice],
        ),
        (
            "a stop before the record of a take-in, then the user types the line again",
            Both,
            &[NeedlessNotice],
        ),
        (
            "an old buffer takes the title of Holon back beside a refused text",
            Org,
            &[NeedlessNotice],
        ),
        (
            "Holon edits a line while the title of a slot changes",
            Org,
            &[NeedlessNotice],
        ),
        (
            "the look at a slot with a new text hangs",
            Both,
            &[NeedlessNotice],
        ),
        ("the same at once", Both, &[NeedlessNotice]),
        (
            "a slot without a readable old text has a line that Holon deleted",
            Both,
            &[NeedlessNotice],
        ),
        (
            "two programs save one line late, and one pastes a line with its id and saves over the page",
            Both,
            &[NeedlessNotice],
        ),
        (
            "the records lose 1 commits: an outside edit after a write",
            Both,
            &[NeedlessNotice],
        ),
        (
            "the records lose 2 commits: an outside edit after a write",
            Both,
            &[NeedlessNotice],
        ),
        (
            "the records lose 3 commits: an outside edit after a write",
            Both,
            &[NeedlessNotice],
        ),
        (
            "the records lose 2 commits: an outside edit after a take-in",
            Both,
            &[NeedlessNotice],
        ),
        (
            "the records lose 2 commits: the file goes back to its older text",
            Both,
            &[NeedlessNotice],
        ),
        (
            "the records lose 3 commits: the file goes back to its older text",
            Both,
            &[NeedlessNotice],
        ),
        (
            "the first record loses 3 commits, FileOnly: an outside edit",
            Both,
            &[NeedlessNotice],
        ),
        (
            "the first record loses 2 commits, PageOnly: an outside edit",
            Both,
            &[NeedlessNotice],
        ),
    ];
    let in_form = |form: Form| form == Both || (form == Org) == org;
    let rules = list
        .iter()
        .find(|(n, form, _)| *n == name && in_form(*form));
    rules
        .map(|(.., r)| r.iter().copied().collect())
        .unwrap_or_default()
}

/// A fixed case reaches exactly the rules that it names.
pub fn check_named(name: &str, org: bool, found: &[Found]) -> Result<(), String> {
    let got: BTreeSet<Quality> = found.iter().map(|(q, _)| *q).collect();
    let want = named(name, org);
    if got == want {
        return Ok(());
    }
    Err(format!(
        "the quality rules {got:?} are not the named {want:?}: {found:#?}"
    ))
}

/// The counted cases of one rule: the text of each, the steps of the shortest.
#[derive(Debug, Default)]
pub struct Tally {
    pub cases: Vec<String>,
    pub shortest: Option<(usize, String)>,
}

/// Counts one random case: each rule at most once.
pub fn count(all: &mut BTreeMap<Quality, Tally>, found: &[Found], steps: usize, text: &str) {
    let mut seen = BTreeSet::new();
    for (rule, red) in found {
        if !seen.insert(*rule) {
            continue;
        }
        let tally = all.entry(*rule).or_default();
        tally.cases.push(red.clone());
        if tally.shortest.as_ref().is_none_or(|(n, _)| steps < *n) {
            tally.shortest = Some((steps, text.to_string()));
        }
    }
}

/// One line per rule; the rules above the limit are red.
pub fn report(all: &BTreeMap<Quality, Tally>, cases: usize) -> (Vec<String>, Vec<String>) {
    let (mut lines, mut red) = (Vec::new(), Vec::new());
    for rule in ALL {
        let tally = all.get(&rule);
        let n = tally.map_or(0, |t| t.cases.len());
        let line = format!("QUALITY {rule:?}: {n} in {cases} cases, limit {LIMIT}");
        lines.push(line.clone());
        let Some(tally) = tally else { continue };
        let mut text = tally.cases.join("\n---\n");
        if let Some((n, steps)) = &tally.shortest {
            text.push_str(&format!("\nshortest case, {n} steps: {steps}"));
        }
        lines.push(text.clone());
        if n > LIMIT {
            red.push(format!("{line}\n{text}"));
        }
    }
    (lines, red)
}

/// `QUALITY_STRICT=<rule>`: this rule is red in random cases, so that proptest
/// makes the case small.
pub fn strict_rule() -> Option<Quality> {
    let name = std::env::var("QUALITY_STRICT").ok()?;
    let rule = ALL.into_iter().find(|q| format!("{q:?}") == name);
    Some(rule.unwrap_or_else(|| panic!("QUALITY_STRICT={name} names no rule of {ALL:?}")))
}

#[test]
fn a_rule_is_red_only_above_three_cases_in_a_run() {
    for (n, red) in [(3, false), (4, true)] {
        let mut all = BTreeMap::new();
        for at in 0..n {
            let found = vec![
                (Quality::TwoTimes, format!("case {at}")),
                (Quality::TwoTimes, format!("case {at} again")),
            ];
            count(&mut all, &found, 10 - at, &format!("steps {at}"));
        }
        let (lines, reds) = report(&all, 2048);
        assert_eq!(
            lines[0],
            format!("QUALITY TwoTimes: {n} in 2048 cases, limit 3")
        );
        assert!(lines[1].ends_with(&format!("shortest case, {} steps: steps {}", 11 - n, n - 1)));
        assert_eq!(reds.len(), usize::from(red), "{n}: {reds:?}");
        assert_eq!(lines.iter().filter(|l| l.starts_with("QUALITY")).count(), 4);
    }
}

#[test]
fn a_fixed_case_reaches_exactly_its_named_rules() {
    let one = |q| vec![(q, "x".to_string())];
    assert!(check_named("no such case", false, &[]).is_ok());
    assert!(check_named("no such case", false, &one(Quality::TwoTimes)).is_err());
    let named = "the same 310 s later, and a look at the slot fails";
    assert!(check_named(named, false, &one(Quality::EarlierWord)).is_ok());
    assert!(check_named(named, false, &[]).is_err());
    assert!(check_named(named, false, &one(Quality::TwoTimes)).is_err());
    let outline = "the same with a rest between the saves";
    assert!(check_named(outline, false, &one(Quality::ValueInCopy)).is_ok());
    assert!(check_named(outline, true, &one(Quality::ValueInCopy)).is_err());
    assert!(check_named(outline, true, &[]).is_ok());
}
