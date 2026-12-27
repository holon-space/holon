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
    /// Both, on a disk without a swap.
    NoSwap,
}

/// The quality rules that the fixed case `name` reaches in its outline or its
/// `org` form. A case that is not in this list reaches none.
pub fn named(name: &str, org: bool, no_swap: bool) -> BTreeSet<Quality> {
    use Form::*;
    use Quality::*;
    let list: &[(&str, Form, &[Quality])] = &[
        (
            super::fault_cases::CLOSED_COPY_OF_A_SLOT,
            Both,
            &[EarlierWord],
        ),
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
            "an old window saves the old word of a line that was cut and pasted back",
            Both,
            &[NeedlessNotice, ValueInCopy],
        ),
        (
            "an old window saves into a slot whose text is no outline",
            Both,
            &[ValueInCopy],
        ),
        (
            "a person pastes a cut line over the word that a late save put into it",
            Both,
            &[NeedlessNotice],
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
            "an old window changes the order of two lines and lacks a third one that Holon changed",
            Both,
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
        // BRANCHBACK1987: a word that the last sync and the page show stays in
        // the page. The program that saved the page did not touch that line,
        // and its text is the same as that of a person who took the word back.
        (
            "a late write into a slot, then a save of the page",
            Both,
            &[NeedlessNotice],
        ),
        (
            "a late write into a slot between the halves of another save",
            Both,
            &[NeedlessNotice],
        ),
        (
            "the first look at a slot hangs, a program saves into the slot, and the user saves the page",
            Both,
            &[NeedlessNotice],
        ),
        (
            "the page is cut in a letter, and the slot of another program waits with a word",
            Both,
            &[NeedlessNotice],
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
            "the first record loses 3 commits, FileOnly: an outside edit",
            Both,
            &[NeedlessNotice],
        ),
        (
            "the first record loses 2 commits, PageOnly: an outside edit",
            Both,
            &[NeedlessNotice],
        ),
        (
            "an old window over a text of Holon before 1 commits are lost",
            Both,
            &[NeedlessNotice],
        ),
        (
            "an old window over a text of Holon after 1 commits are lost",
            Both,
            &[NeedlessNotice],
        ),
        (
            "a cut line comes back with its old text over the word of a slot",
            Both,
            &[NeedlessNotice],
        ),
        (
            "an old window types over a word that a write of Holon had changed before the file went",
            Both,
            &[ValueInCopy],
        ),
        (
            "a window without ids types over a line while a write has the page off its path",
            NoSwap,
            &[ValueInCopy],
        ),
    ];
    let in_form = |form: Form| match form {
        Both => true,
        Outline => !org,
        Org => org,
        NoSwap => no_swap,
    };
    let rules = list
        .iter()
        .find(|(n, form, _)| *n == name && in_form(*form));
    rules
        .map(|(.., r)| r.iter().copied().collect())
        .unwrap_or_default()
}

/// A fixed case reaches exactly the rules that it names.
pub fn check_named(name: &str, org: bool, no_swap: bool, found: &[Found]) -> Result<(), String> {
    let got: BTreeSet<Quality> = found.iter().map(|(q, _)| *q).collect();
    let want = named(name, org, no_swap);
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

/// One line per rule, each with its cases and its shortest one.
pub fn report(all: &BTreeMap<Quality, Tally>, cases: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for rule in ALL {
        let tally = all.get(&rule);
        let n = tally.map_or(0, |t| t.cases.len());
        lines.push(format!("QUALITY {rule:?}: {n} in {cases} cases"));
        let Some(tally) = tally else { continue };
        let mut text = tally.cases.join("\n---\n");
        if let Some((n, steps)) = &tally.shortest {
            text.push_str(&format!("\nshortest case, {n} steps: {steps}"));
        }
        lines.push(text);
    }
    lines
}

/// `QUALITY_STRICT=<rule>`: this rule is red in random cases, so that proptest
/// makes the case small.
pub fn strict_rule() -> Option<Quality> {
    let name = std::env::var("QUALITY_STRICT").ok()?;
    let rule = ALL.into_iter().find(|q| format!("{q:?}") == name);
    Some(rule.unwrap_or_else(|| panic!("QUALITY_STRICT={name} names no rule of {ALL:?}")))
}

#[test]
fn a_rule_counts_a_case_one_time_and_tells_the_shortest() {
    let mut all = BTreeMap::new();
    for at in 0..3 {
        let found = [" one", " again"].map(|s| (Quality::TwoTimes, format!("case {at}{s}")));
        count(&mut all, &found, 10 - at, &format!("steps {at}"));
    }
    let lines = report(&all, 2048);
    assert_eq!(lines[0], "QUALITY TwoTimes: 3 in 2048 cases");
    assert!(lines[1].ends_with("shortest case, 8 steps: steps 2"));
    assert_eq!(lines.len(), 5);
}

#[test]
fn a_fixed_case_reaches_exactly_its_named_rules() {
    let one = |q| vec![(q, "x".to_string())];
    assert!(check_named("no such case", false, false, &[]).is_ok());
    assert!(check_named("no such case", false, false, &one(Quality::TwoTimes)).is_err());
    let named = "the same 310 s later, and a look at the slot fails";
    assert!(check_named(named, false, false, &one(Quality::EarlierWord)).is_ok());
    assert!(check_named(named, false, false, &[]).is_err());
    assert!(check_named(named, false, false, &one(Quality::TwoTimes)).is_err());
    let outline = "the same with a rest between the saves";
    assert!(check_named(outline, false, false, &one(Quality::ValueInCopy)).is_ok());
    assert!(check_named(outline, true, false, &one(Quality::ValueInCopy)).is_err());
    assert!(check_named(outline, true, false, &[]).is_ok());
}
