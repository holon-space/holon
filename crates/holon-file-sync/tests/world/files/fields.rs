//! The fields of a line beside its words: the edits of both sides, and the
//! fixed cases. An outline file shows only the keyword and the property.

use holon_api::Priority;
use holon_api::block::Block;
use holon_org_format::org_props;

use super::Step::*;
use super::cases::ORDERS;
use super::check::Case;
use super::check::Stats;
use super::*;

/// A field of a line, as [`Op::Field`] changes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Keyword,
    Property,
    Tag,
    Priority,
    Scheduled,
    Deadline,
    /// A text line below the headline.
    SecondText,
}

pub const FIELDS: [Field; 7] = [
    Field::Keyword,
    Field::Property,
    Field::Tag,
    Field::Priority,
    Field::Scheduled,
    Field::Deadline,
    Field::SecondText,
];

/// The names of the counts: a person changes the field in a file, in Holon.
pub const CHANGED: [[&str; 2]; 7] = [
    ["a file changes a keyword", "Holon changes a keyword"],
    ["a file changes a property", "Holon changes a property"],
    ["a file changes a tag", "Holon changes a tag"],
    ["a file changes a priority", "Holon changes a priority"],
    ["a file changes SCHEDULED", "Holon changes SCHEDULED"],
    ["a file changes DEADLINE", "Holon changes DEADLINE"],
    [
        "a file changes a second text",
        "Holon changes a second text",
    ],
];
pub const FIELDS_CARRIED: &str = "a line with a shown field goes to another file";
pub const FIELDS_MOVED: &str = "Holon moves a line with a shown field to another page";
pub const HIDDEN_CHANGED: &str = "Holon changes a value that no file shows";
pub const SAME_WORD: &str = "both sides type the same word into one line";
pub const SAME_WORD_ONLY: &str = "both sides type the same word and nothing else";

const SCHEDULED: &str = "SCHEDULED: ";
const DEADLINE: &str = "DEADLINE: ";
const DAYS: [&str; 3] = ["<2026-12-24 Thu>", "<2026-12-25 Fri>", "<2026-12-28 Mon>"];
const STATES: [&str; 3] = ["TODO", "DOING", "DONE"];
const LETTERS: [&str; 3] = ["A", "B", "C"];

/// The two sides go other ways round, so that they get other values from one
/// old value. The round has an empty place: the field goes.
fn next(all: [&'static str; 3], now: Option<&str>, side: Side) -> Option<&'static str> {
    let at = now.map_or(0, |now| {
        1 + all
            .iter()
            .position(|v| *v == now)
            .expect("a value of the test")
    });
    let by = match side {
        Side::Outside => 1,
        Side::Holon => 2,
    };
    match (at + by) % 4 {
        0 => None,
        n => Some(all[n - 1]),
    }
}

/// What org shows of a line, apart from its id and its property.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Headline {
    pub keyword: Option<String>,
    pub priority: Option<String>,
    pub title: String,
    pub tags: BTreeSet<String>,
    pub scheduled: Option<String>,
    pub deadline: Option<String>,
    pub second: Vec<String>,
}

pub fn is_planning(line: &str) -> bool {
    line.starts_with(SCHEDULED) || line.starts_with(DEADLINE)
}

impl Headline {
    pub fn read(text: &str) -> Self {
        let mut out = Self::default();
        let mut lines = text.split('\n').peekable();
        let (keyword, mut rest) = split_keyword(lines.next().expect("a first line"));
        out.keyword = keyword.map(str::to_string);
        for letter in LETTERS {
            if let Some(after) = rest.strip_prefix(&format!("[#{letter}]")) {
                out.priority = Some(letter.into());
                rest = after.strip_prefix(' ').unwrap_or(after);
                break;
            }
        }
        let (title, last) = rest.rsplit_once(' ').unwrap_or(("", rest));
        let tags = (last.strip_prefix(':')).and_then(|t| t.strip_suffix(':'));
        out.title = match tags {
            Some(tags) if !tags.is_empty() => {
                out.tags = tags.split(':').map(str::to_string).collect();
                title.trim_end().into()
            }
            _ => rest.into(),
        };
        if let Some(planning) = lines.next_if(|l| is_planning(l)) {
            let (scheduled, deadline) = match planning.split_once(DEADLINE) {
                Some((before, day)) => (before, Some(day.trim().to_string())),
                None => (planning, None),
            };
            out.scheduled = (scheduled.strip_prefix(SCHEDULED)).map(|d| d.trim().to_string());
            out.deadline = deadline;
        }
        out.second = lines.map(str::to_string).collect();
        out
    }

    pub fn write(&self) -> String {
        let priority = self.priority.iter().map(|letter| format!("[#{letter}]"));
        let tags = Vec::from_iter(self.tags.iter().cloned()).join(":");
        let head = (self.keyword.iter().cloned())
            .chain(priority)
            .chain((!self.title.is_empty()).then(|| self.title.clone()))
            .chain((!tags.is_empty()).then(|| format!(":{tags}:")));
        let mut out = vec![Vec::from_iter(head).join(" ")];
        let days = [(SCHEDULED, &self.scheduled), (DEADLINE, &self.deadline)];
        let days = days
            .into_iter()
            .filter_map(|(key, day)| Some(format!("{key}{}", day.as_ref()?)));
        let days = Vec::from_iter(days).join(" ");
        out.extend((!days.is_empty()).then_some(days));
        out.extend(self.second.iter().cloned());
        out.join("\n")
    }
}

/// The text with another title: the fields of an org line stay.
pub fn with_title(text: &str, title: impl FnOnce(&str) -> String) -> String {
    if !is_org() || is_block_text(text) {
        return title(text);
    }
    let mut line = Headline::read(text);
    line.title = title(&line.title);
    line.write()
}

/// The text of a line with the property that its file shows.
pub fn text_and_property(text: &str, shown: Option<&str>) -> String {
    match shown {
        Some(value) => format!("{text} :p={value}:"),
        None => text.to_string(),
    }
}

/// `text` as org writes the fields of `block` around it. `text` has the words
/// of the block, its keyword and its marks.
pub fn with_fields(block: &Block, text: String) -> Result<String, String> {
    let (first, second) = text
        .split_once('\n')
        .map_or((&*text, None), |(a, b)| (a, Some(b)));
    let mut line = Headline::read(first);
    line.second = second
        .into_iter()
        .flat_map(|s| s.split('\n'))
        .map(str::to_string)
        .collect();
    line.tags = block.tags.iter().cloned().collect();
    let day = |key: &str| match block.properties.get(key) {
        None => Ok(None),
        Some(Value::String(day)) => Ok(Some(day.clone())),
        Some(other) => Err(format!("{}: {key} is {other:?}", block.id)),
    };
    line.scheduled = day(org_props::SCHEDULED)?;
    line.deadline = day(org_props::DEADLINE)?;
    line.priority = match block.properties.get(org_props::PRIORITY) {
        None => None,
        Some(Value::Integer(rank)) => {
            let priority = Priority::from_rank(*rank as i32).map_err(|e| e.to_string())?;
            Some(priority.letter().to_string())
        }
        Some(other) => return Err(format!("{}: the priority is {other:?}", block.id)),
    };
    Ok(line.write())
}

/// The file shows a field of the line.
pub fn line_has_field(line: &OutlineLine) -> bool {
    let bare = |text: &str| {
        let title = String::new();
        let line = Headline::read(text);
        Headline { title, ..line } == Headline::default()
    };
    let in_text = is_org() && !is_block_text(&line.text) && !bare(&line.text);
    line.shown.is_some() || in_text
}

pub fn has_field(block: &Block) -> bool {
    let shown = block.properties.get(SHOWN).and_then(shown_part);
    line_has_field(&OutlineLine {
        shown,
        ..plain_line(0, shown_text(block))
    })
}

/// A person changes the field of a line in a file.
pub fn change_line(line: &mut OutlineLine, field: Field, word: &str) -> Option<()> {
    if is_block_text(&line.text) {
        return None;
    }
    match (field, is_org()) {
        (Field::Property, _) => {
            line.shown = Some(word.into());
            return Some(());
        }
        (Field::Keyword, false) => {
            line.shown = Some(format!("!{word}"));
            return Some(());
        }
        (_, false) => return None,
        (_, true) => {}
    }
    let mut org = Headline::read(&line.text);
    let day = |now: &Option<String>| next(DAYS, now.as_deref(), Side::Outside).map(str::to_string);
    match field {
        Field::Keyword => {
            org.keyword = next(STATES, org.keyword.as_deref(), Side::Outside).map(str::to_string);
        }
        Field::Priority => {
            org.priority =
                next(LETTERS, org.priority.as_deref(), Side::Outside).map(str::to_string);
        }
        Field::Tag => _ = org.tags.insert(word.into()),
        Field::Scheduled => org.scheduled = day(&org.scheduled),
        Field::Deadline => org.deadline = day(&org.deadline),
        Field::SecondText => org.second.push(word.into()),
        Field::Property => unreachable!("done above"),
    }
    line.text = org.write();
    Some(())
}

impl Files {
    /// The user changes the field in Holon.
    pub(super) fn holon_field(&mut self, page: &EntityUri, field: Field, at: usize) -> Option<()> {
        let lines = self.store.mem.subtree(page).split_off(1);
        let block = lines.get(at % lines.len().max(1))?.block.clone();
        if is_block_text(&shown_text(&block)) {
            return None;
        }
        let word = self.ledger.new_word();
        let write = |field: &str, value: Option<Value>| BlockWrite::SetField {
            block: block.id.clone(),
            field: BlockWriteField::parse(field).expect("a field that a user can write"),
            value,
        };
        let text = |value: &str| Some(Value::String(value.into()));
        if !is_org() {
            let writes = match field {
                Field::SecondText => return None,
                Field::Property | Field::Keyword => {
                    let op = match field {
                        Field::Property => HolonOp::SetShown,
                        _ => HolonOp::SetTask,
                    };
                    holon_writes(&self.store, page, op, at, 0, &word)?
                }
                _ => {
                    let value = format!("secret {}", &word[1..]);
                    let id = block.id.id().to_string();
                    self.ledger.hidden.insert(id, value.clone());
                    self.met([(HIDDEN_CHANGED, true)]);
                    vec![write(hidden(), text(&value))]
                }
            };
            return self.holon(&writes);
        }
        let now = Headline::read(&shown_text(&block));
        let day = |now: &Option<String>| next(DAYS, now.as_deref(), Side::Holon).and_then(text);
        let writes = match field {
            Field::Property => vec![write(SHOWN, text(&word))],
            Field::Keyword => {
                let state = next(STATES, now.keyword.as_deref(), Side::Holon);
                let category = state.map(|s| if s == "DONE" { "done" } else { "active" });
                vec![
                    write(org_props::TASK_STATE, state.and_then(text)),
                    write(org_props::TASK_STATE_CATEGORY, category.and_then(text)),
                ]
            }
            Field::Tag => {
                let tags = now.tags.into_iter().chain([word]).map(Value::String);
                vec![write("tags", Some(Value::Array(tags.collect())))]
            }
            Field::Priority => {
                let letter = next(LETTERS, now.priority.as_deref(), Side::Holon);
                let rank = letter.map(|l| {
                    let letter = l.chars().next().expect("a letter");
                    let priority = Priority::from_letter(letter).expect("a priority");
                    Value::Integer(priority.rank().into())
                });
                vec![write(org_props::PRIORITY, rank)]
            }
            Field::Scheduled => vec![write(org_props::SCHEDULED, day(&now.scheduled))],
            Field::Deadline => vec![write(org_props::DEADLINE, day(&now.deadline))],
            Field::SecondText => {
                vec![write(
                    "content",
                    text(&format!("{}\n{word}", block.content)),
                )]
            }
        };
        self.holon(&writes)
    }

    /// The file of the page itself, no copy, when the person can read it.
    fn readable_home(&self, page: &str) -> Option<String> {
        self.page_files().into_iter().find(|file| {
            !self.ledger.copies.contains(file)
                && !self.ledger.new_files.contains(file)
                && self.can_read(file).is_some()
                && self.page_at(file).as_deref() == Some(page)
        })
    }

    /// Both persons type one word at the end of one line; with `more`, the one
    /// in the file types one more. Neither side has seen the other.
    pub(super) fn same_word(&mut self, page: &str, at: usize, more: bool) -> Option<()> {
        let file = self.readable_home(page)?;
        let mut outline = self.can_read(&file)?;
        let block = EntityUri::block(page);
        let lines = self.store.mem.subtree(&block).split_off(1);
        let line = &lines.get(at % lines.len().max(1))?.block;
        let id = line.id.id();
        let there = (outline.lines.iter_mut()).find(|l| l.id.as_deref() == Some(id))?;
        if is_block_text(&there.text) || there.text != shown_text(line) || there.text.contains('\n')
        {
            return None;
        }
        let word = self.ledger.new_word();
        let more = more.then(|| self.ledger.new_word());
        let writes = holon_writes(&self.store, &block, HolonOp::Append, at, 0, &word)?;
        there.text = with_title(&there.text, |t| {
            let both = with_more(t, &word);
            more.iter().fold(both, |text, more| with_more(&text, more))
        });
        self.holon(&writes)?;
        self.save(&file, &outline);
        self.met([(SAME_WORD, true), (SAME_WORD_ONLY, more.is_none())]);
        Some(())
    }

    /// The judge of a value that holds no word: each of these texts stands in a
    /// line of the store or in a kept copy.
    pub(super) fn all_stand(&self, texts: &[&str]) {
        let store = self.store_view().into_values().flatten().map(|l| l.text);
        let kept = (self.disk.vault_files().into_iter())
            .filter(|name| name.contains(".kept-"))
            .filter_map(|name| self.disk.text(&name).map(str::to_string));
        let there = Vec::from_iter(store.chain(kept));
        for text in texts {
            assert!(
                there.iter().any(|t| t.contains(text)),
                "FIELDS1987: {text:?} is nowhere: {there:?}\n{}",
                self.trace.join("\n")
            );
        }
    }

    /// See [`Step::PageStands`].
    pub(super) fn page_stands(&mut self, page: &str, stands: bool) {
        let store = self.store_view();
        let is_line = store
            .values()
            .flatten()
            .any(|l| l.id.as_deref() == Some(page));
        if is_line && !self.taken_out.contains(page) {
            return;
        }
        let in_a_file = self.files_view().contains_key(page);
        if stands && !self.stood_at_git.contains(page) && !store.contains_key(page) && !in_a_file {
            *self
                .done
                .entry(format!("{page} went before the cut"))
                .or_default() += 1;
            return;
        }
        assert_eq!(
            (store.contains_key(page), in_a_file, is_line),
            (stands, stands, false),
            "PAGEBACK1987: {page} in the store, in a file, as a line\n{}",
            self.trace.join("\n")
        );
        *self
            .done
            .entry(format!("{page} stands: {stands}"))
            .or_default() += 1;
    }

    /// Two equal edits are one: no kept copy, and no word stands two times.
    pub(super) fn no_copy(&self) {
        for line in self.store_view().into_values().flatten() {
            let words = Vec::from_iter(line.text.split_whitespace());
            let once = BTreeSet::from_iter(words.iter());
            assert_eq!(
                once.len(),
                words.len(),
                "{line:?}\n{}",
                self.trace.join("\n")
            );
        }
        let kept = self
            .disk
            .vault_files()
            .into_iter()
            .find(|n| n.contains(".kept-"));
        assert_eq!(kept, None, "SAMETEXTPLUS1796\n{}", self.trace.join("\n"));
    }
}

const A: &str = "a.outline";
const B: &str = "b.outline";

/// Each case in all orders. The names of the counts that must come up.
fn run(orgs: &[bool], merges: &[bool], cases: impl IntoIterator<Item = Vec<Step>>, met: &[&str]) {
    let mut stats = Stats::default();
    for steps in cases {
        for (&org, &merges) in orgs.iter().flat_map(|o| merges.iter().map(move |m| (o, m))) {
            stats.case(&Case {
                org,
                merges,
                orders: ORDERS.iter().map(|order| order.to_vec()).collect(),
                steps: steps.clone(),
            });
        }
    }
    stats.report();
    for name in met {
        assert!(stats.done.contains_key(*name), "{name}: {:?}", stats.done);
    }
}

const BOTH: [bool; 2] = [false, true];

fn on(field: Field) -> [Op; 1] {
    [Op::Field(field)]
}

/// Assures that a changed field comes to the other side, from each side, two
/// times, and beside a new word of the other side.
#[test]
fn files_a_field_of_a_line_goes_to_the_other_side() {
    for (field, names) in FIELDS.into_iter().zip(CHANGED) {
        let cases = on(field).into_iter().flat_map(|op| {
            [
                vec![Edit(A, op, 0), Rest, Edit(A, op, 0)],
                vec![Holon("p1", op, 0), Rest, Holon("p1", op, 0)],
                vec![Edit(A, op, 1), Rest, Holon("p1", op, 1)],
                vec![Edit(A, op, 0), Holon("p1", Op::Append, 0)],
                vec![Holon("p1", op, 0), Edit(A, Op::Append, 0)],
                vec![Holon("p1", op, 0), Go(3), Edit(A, Op::Append, 0)],
            ]
        });
        run(&[true], &[true], cases, &names);
    }
}

/// The same for the two fields that an outline shows.
#[test]
fn files_a_field_of_an_outline_line_goes_to_the_other_side() {
    for (field, names) in FIELDS.into_iter().zip(CHANGED).take(2) {
        let cases = on(field).into_iter().flat_map(|op| {
            [
                vec![Edit(A, op, 0), Rest, Holon("p1", op, 0)],
                vec![Edit(A, op, 0), Holon("p1", Op::Append, 0)],
                vec![Holon("p1", op, 0), Go(3), Edit(A, Op::Append, 0)],
            ]
        });
        run(&[false], &[true], cases, &names);
    }
}

/// Assures that no value goes without a trace when both sides change one field:
/// one stands in the line, the other one in a kept copy with its notice.
#[test]
fn files_both_sides_change_one_field_of_a_line() {
    let values: [&[&str]; 7] = [
        &["TODO", "DOING"],
        &[],
        &[],
        &["[#A]", "[#B]"],
        &["SCHEDULED: <2026-12-24 Thu>", "SCHEDULED: <2026-12-25 Fri>"],
        &["DEADLINE: <2026-12-24 Thu>", "DEADLINE: <2026-12-25 Fri>"],
        &[],
    ];
    for (field, values) in FIELDS.into_iter().zip(values) {
        let cases = on(field).into_iter().flat_map(|op| {
            let end = [Rest, AllStand(values)];
            [
                [vec![Edit(A, op, 0), Holon("p1", op, 0)], end.to_vec()].concat(),
                [
                    vec![Holon("p1", op, 0), Go(3), Edit(A, op, 0)],
                    end.to_vec(),
                ]
                .concat(),
            ]
        });
        run(&[true], &[true, false], cases, &[]);
    }
    let shown = FIELDS.into_iter().take(2).flat_map(on);
    let cases = shown.map(|op| vec![Edit(A, op, 0), Holon("p1", op, 0)]);
    run(&[false], &[true, false], cases, &[]);
}

/// The first line goes from the one file into the other one.
fn carry(what: CarryWhat, paste_first: bool) -> Step {
    Carry(Carried {
        from: A,
        at: 0,
        to: B,
        to_at: 1,
        what,
        paste_first,
        between: 4,
        typed: None,
    })
}

/// Assures that a line keeps its fields when a person cuts or copies it into
/// another file, and also a field that Holon or the file changed just before.
#[test]
fn files_a_line_with_fields_is_cut_or_copied_into_another_file() {
    let ways = [
        carry(CarryWhat::CutWithAllBelow, false),
        carry(CarryWhat::CutWithAllBelow, true),
        carry(CarryWhat::CutAlone, false),
        carry(CarryWhat::Copy, false),
    ];
    let cases = FIELDS.into_iter().flat_map(on).flat_map(|op| {
        ways.into_iter().flat_map(move |way| {
            [
                vec![Edit(A, op, 0), Rest, way],
                vec![Holon("p1", op, 0), Rest, way],
                vec![Holon("p1", op, 0), way],
                vec![way, Holon("p1", op, 0)],
            ]
        })
    });
    run(&BOTH, &[true], cases, &[FIELDS_CARRIED, HIDDEN_CHANGED]);
}

/// The same when Holon moves it, and one side changes the field at that time.
#[test]
#[ignore = "known red: Make no kept copy when no word goes"]
fn files_holon_moves_a_line_with_fields_to_another_page() {
    let way = Move {
        page: "p1",
        at: 0,
        to: "p2",
        to_at: 1,
    };
    let cases = FIELDS.into_iter().flat_map(on).flat_map(|op| {
        [
            vec![Edit(A, op, 0), Rest, way],
            vec![Holon("p1", op, 0), way],
            vec![Edit(A, op, 0), way],
            vec![way, Go(4), Edit(A, op, 0)],
        ]
    });
    run(&BOTH, &[true], cases, &[FIELDS_MOVED, HIDDEN_CHANGED]);
}

fn same_word(more: bool, end: &[Step]) -> [Vec<Step>; 3] {
    [
        vec![SameWord("p1", 0, more)],
        vec![SameWord("p1", 1, more)],
        vec![Edit(A, Op::Append, 0), Rest, SameWord("p1", 0, more)],
    ]
    .map(|steps| [&steps[..], end].concat())
}

/// SAMETEXTPLUS1796: assures one line and no copy when the store merges the two
/// texts. When it merges none, both words stand: one text is in a copy.
#[test]
fn files_both_sides_type_the_same_word_and_the_file_one_more() {
    run(
        &BOTH,
        &[true],
        same_word(true, &[Rest, NoCopy]),
        &[SAME_WORD],
    );
    run(&BOTH, &[false], same_word(true, &[]), &[SAME_WORD]);
}

/// Assures that two equal edits make no copy, also when the store merges none,
/// and also in a file that has one more edit, so that it is not equal as a
/// whole.
#[test]
fn files_both_sides_type_the_same_word_and_nothing_else() {
    let alone = same_word(false, &[Rest, NoCopy]);
    let beside_an_edit = same_word(false, &[Edit(A, Op::Append, 2), Rest, NoCopy]);
    let cases = alone.into_iter().chain(beside_an_edit);
    run(&BOTH, &[true, false], cases, &[SAME_WORD_ONLY]);
}

/// Assures that the test reads and writes each mix of fields without a loss.
#[test]
fn a_headline_of_the_test_goes_round() {
    use_org(true);
    for text in [
        "",
        "w1 w2",
        "TODO w1",
        "TODO",
        "[#A] w1",
        "DONE [#C] w1 *w2* :w3:w4:",
        "w1\nSCHEDULED: <2026-12-24 Thu>",
        "w1\nSCHEDULED: <2026-12-24 Thu> DEADLINE: <2026-12-25 Fri>\nw5\nw6",
        "w1 :w3:\nDEADLINE: <2026-12-25 Fri>",
        "w1\nw5",
    ] {
        assert_eq!(Headline::read(text).write(), text);
    }
}
