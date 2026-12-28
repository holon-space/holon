//! A program makes a page out of a section: it writes the page's own file, with
//! the ids of the section, and takes the section out of the old file. The page
//! is there at once, its home is the new file, and in the end each line stands
//! once in Holon and once in the files.
//!
//! While the old file still shows the section, Holon waits for it to leave. It
//! may take the lines out of the old file that the page's file has too. What
//! stands there after [`WAIT`] is a copy that lives only in the old file. The
//! old file deletes nothing of the page. A program that saves the old section
//! again gets exactly one copy of it.

use holon_api::Clock as _;
use holon_conditions::FileSyncChoice;

use super::*;

/// How long Holon waits for the section to leave the old file.
const WAIT: Duration = Duration::from_secs(30);
/// Before and after [`WAIT`] either state is right for so long.
const NEAR: Duration = Duration::from_secs(10);
/// The section left while the page's file had no line: after this time the page
/// is the empty one of its file.
const EMPTY_PAGE: Duration = Duration::from_secs(5 * 60 + 30);
const NOTHING_WAITS: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Lines {
    None,
    Two,
    OneBelowTheOther,
}

/// How the page's own file differs from the section in the old file.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Differs {
    No,
    /// The first line has a word of its own in each of the two.
    OtherWords,
    /// The old section has a line more. It may end in the page or in the copy.
    LineOnlyInTheOld,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum FileOf {
    TheOldPage,
    TheNewPage,
}

/// A line that comes into the page while both files show the section.
#[derive(Clone, Copy, Debug)]
struct Late {
    /// Else a program writes it into the page's own file.
    in_holon: bool,
    /// The file that a program then saves without it. The page's file deletes
    /// the line, the old one does not.
    older_copy: FileOf,
    /// The program saves a text that it had before the page got the line of
    /// the old section. Else it reads the file first.
    from_memory: bool,
    then_restart: bool,
}

/// How Holon learns that both files show the section.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Learns {
    WhileItRuns,
    /// It knows the old file, and the page's file comes while it is closed.
    WhileClosed,
    /// Both files stand in a new vault.
    AtTheFirstStart,
}

#[derive(Clone, Copy, Debug)]
enum Then {
    TheSectionLeaves,
    /// The program read the old file at the start. It saves that text with one
    /// line more beside the section, twice if the section is in it.
    OlderText {
        with_section: bool,
    },
    ALateLine(Late),
    /// The program saves the old file without the section, in several steps.
    TheSectionLeavesInSteps(program_saves::Steps),
}

/// What comes between the two steps.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Meanwhile {
    Nothing,
    /// The section leaves the old file, so its lines stand only in Holon.
    TheSectionLeaves,
    /// The user answers the question. The second step does not come.
    AnAnswer(FileSyncChoice),
}

#[derive(Clone, Copy, Debug)]
enum Saves {
    PageFileFirst {
        learns: Learns,
        wait: Duration,
        then: Then,
    },
    /// First only the page's id and title, then the same file with the lines
    /// of the section and one more.
    InTwoSteps {
        wait: Duration,
        restart_between: bool,
        meanwhile: Meanwhile,
    },
    SectionLeavesFirst {
        wait: Duration,
    },
    BothWhileClosed {
        first: FileOf,
    },
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Story {
    lines: Lines,
    /// The old page has a line above the section and one below it.
    beside_others: bool,
    /// The name of the old file sorts before the one of the page's file.
    old_file_sorts_first: bool,
    differs: Differs,
    saves: Saves,
}

impl Story {
    /// The section with its one line is all that the old file has. Its end
    /// leaves the question about the emptied file open, so no other step may
    /// follow.
    fn may_end_with_a_question(&self) -> bool {
        self.lines == Lines::None && self.differs == Differs::LineOnlyInTheOld
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Way {
    /// Holon refuses the first act and says what to do. The agent does it.
    TagThenMove,
    MoveThenTag,
}

/// An agent takes the page tag from a page, and moves it below another page.
/// Its lines stand once, there, and the file that the page had goes.
#[derive(Clone, Copy, Debug)]
pub(super) struct ToLine {
    way: Way,
    /// The user deletes a line in Holon, then a program saves the text that
    /// the page's file had before.
    older_save: bool,
}

fn file_of() -> impl Strategy<Value = FileOf> {
    prop::sample::select(vec![FileOf::TheOldPage, FileOf::TheNewPage])
}

fn wait() -> impl Strategy<Value = Duration> {
    prop::sample::select(vec![5, 60]).prop_map(Duration::from_secs)
}

fn page_file_first(
    learns: Vec<Learns>,
    then: impl Strategy<Value = Then>,
) -> impl Strategy<Value = Saves> {
    (prop::sample::select(learns), wait(), then)
        .prop_map(|(learns, wait, then)| Saves::PageFileFirst { learns, wait, then })
}

fn section_leaves() -> impl Strategy<Value = Then> {
    prop_oneof![
        1 => Just(Then::TheSectionLeaves),
        1 => any::<bool>().prop_map(|with_section| Then::OlderText { with_section }),
    ]
}

const RAN_BEFORE: [Learns; 2] = [Learns::WhileItRuns, Learns::WhileClosed];

fn both_saves() -> impl Strategy<Value = Saves> {
    prop_oneof![
        4 => page_file_first(RAN_BEFORE.to_vec(), section_leaves()),
        1 => wait().prop_map(|wait| Saves::SectionLeavesFirst { wait }),
        1 => file_of().prop_map(|first| Saves::BothWhileClosed { first }),
    ]
}

fn a_late_line() -> impl Strategy<Value = Then> {
    (any::<bool>(), file_of(), any::<bool>()).prop_map(|(in_holon, older_copy, then_restart)| {
        Then::ALateLine(Late {
            in_holon,
            older_copy,
            from_memory: false,
            then_restart,
        })
    })
}

fn story(saves: impl Strategy<Value = Saves>) -> impl Strategy<Value = Story> {
    let lines = prop::sample::select(vec![Lines::None, Lines::Two, Lines::OneBelowTheOther]);
    let differs = prop_oneof![
        2 => Just(Differs::No),
        1 => Just(Differs::OtherWords),
        1 => Just(Differs::LineOnlyInTheOld),
    ];
    (lines, any::<bool>(), any::<bool>(), differs, saves).prop_map(
        |(lines, beside_others, old_file_sorts_first, differs, saves)| Story {
            lines,
            beside_others,
            old_file_sorts_first,
            differs,
            saves,
        },
    )
}

fn alone(story: Story, then_restart: bool) -> Vec<Case> {
    let vault = match story.saves {
        Saves::PageFileFirst {
            learns: Learns::AtTheFirstStart,
            ..
        } => Start::ByTheFirstStep,
        _ => Start::New(12),
    };
    vec![Case {
        vault,
        steps: vec![Step {
            act: Act::OwnPageFile(story),
            side: Side::Outside,
            then_restart,
        }],
    }]
}

fn one(seed: u8, saves: impl Strategy<Value = Saves>) -> Vec<Case> {
    let rng = TestRng::from_seed(RngAlgorithm::ChaCha, &[seed; 32]);
    let mut runner = TestRunner::new_with_rng(Config::default(), rng);
    let drawn = (story(saves), any::<bool>()).new_tree(&mut runner);
    let (story, then_restart) = drawn.expect("draw a story").current();
    alone(story, then_restart)
}

pub(super) fn drawn(seed: u8) -> Vec<Case> {
    one(seed, both_saves())
}

fn in_two_steps(seconds: u64, restart_between: bool, meanwhile: Meanwhile) -> Saves {
    Saves::InTwoSteps {
        wait: Duration::from_secs(seconds),
        restart_between,
        meanwhile,
    }
}

pub(super) fn drawn_two_steps(seed: u8) -> Vec<Case> {
    let meanwhile = vec![Meanwhile::Nothing, Meanwhile::TheSectionLeaves];
    let saves = (
        prop::sample::select(vec![5, 60]),
        any::<bool>(),
        prop::sample::select(meanwhile),
    );
    one(
        seed,
        saves.prop_map(|(wait, restart, meanwhile)| in_two_steps(wait, restart, meanwhile)),
    )
}

pub(super) fn two_steps(seconds: u64, restart_between: bool) -> Vec<Case> {
    alone(
        fixed(in_two_steps(seconds, restart_between, Meanwhile::Nothing)),
        true,
    )
}

pub(super) fn section_leaves_between(restart_between: bool) -> Vec<Case> {
    alone(
        fixed(in_two_steps(
            60,
            restart_between,
            Meanwhile::TheSectionLeaves,
        )),
        true,
    )
}

pub(super) fn answered(choice: FileSyncChoice) -> Vec<Case> {
    alone(
        fixed(in_two_steps(60, false, Meanwhile::AnAnswer(choice))),
        false,
    )
}

pub(super) fn drawn_late_line(seed: u8) -> Vec<Case> {
    one(seed, page_file_first(RAN_BEFORE.to_vec(), a_late_line()))
}

/// The page's own file came, and the wait is not over.
fn leaves_in_steps(steps: program_saves::Steps) -> Saves {
    Saves::PageFileFirst {
        learns: Learns::WhileItRuns,
        wait: Duration::from_secs(5),
        then: Then::TheSectionLeavesInSteps(steps),
    }
}

pub(super) fn old_file_in_steps(between: program_saves::Between) -> Vec<Case> {
    let steps = program_saves::Steps::title_then_half(between);
    alone(fixed(leaves_in_steps(steps)), true)
}

pub(super) fn drawn_old_file_in_steps() -> impl Strategy<Value = Act> {
    let story = story(program_saves::steps().prop_map(leaves_in_steps));
    story.prop_map(|story| {
        Act::OwnPageFile(Story {
            lines: match story.lines {
                Lines::OneBelowTheOther => Lines::OneBelowTheOther,
                Lines::None | Lines::Two => Lines::Two,
            },
            beside_others: true,
            differs: Differs::No,
            ..story
        })
    })
}

pub(super) fn drawn_first_start(seed: u8) -> Vec<Case> {
    let then = prop_oneof![2 => section_leaves(), 1 => a_late_line()];
    one(seed, page_file_first(vec![Learns::AtTheFirstStart], then))
}

fn to_a_line() -> impl Strategy<Value = ToLine> {
    (
        prop::sample::select(vec![Way::TagThenMove, Way::MoveThenTag]),
        any::<bool>(),
    )
        .prop_map(|(way, older_save)| ToLine { way, older_save })
}

pub(super) fn to_line(way: Way, older_save: bool) -> Vec<Case> {
    vec![Case {
        vault: Start::New(12),
        steps: vec![Step {
            act: Act::PageToLine(ToLine { way, older_save }),
            side: Side::Outside,
            then_restart: true,
        }],
    }]
}

/// Among all other acts.
pub(super) fn step() -> impl Strategy<Value = Step> {
    let late = page_file_first(RAN_BEFORE.to_vec(), a_late_line());
    let own = story(prop_oneof![2 => both_saves(), 1 => late]);
    let stories = prop_oneof![
        3 => own.prop_map(|story| {
            Act::OwnPageFile(Story {
                beside_others: story.beside_others || story.may_end_with_a_question(),
                ..story
            })
        }),
        1 => to_a_line().prop_map(Act::PageToLine),
    ];
    prop_oneof![
        2 => super::step(),
        1 => (stories, any::<bool>()).prop_map(|(act, then_restart)| Step {
            act,
            side: Side::Outside,
            then_restart,
        }),
    ]
}

fn fixed(saves: Saves) -> Story {
    Story {
        lines: Lines::Two,
        beside_others: true,
        old_file_sorts_first: true,
        differs: Differs::No,
        saves,
    }
}

fn first_the_page(learns: Learns, seconds: u64, then: Then) -> Story {
    let wait = Duration::from_secs(seconds);
    fixed(Saves::PageFileFirst { learns, wait, then })
}

pub(super) fn page_first(seconds: u64) -> Vec<Case> {
    let story = first_the_page(Learns::WhileItRuns, seconds, Then::TheSectionLeaves);
    alone(story, true)
}

pub(super) fn first_start(old_file_sorts_first: bool, seconds: u64) -> Vec<Case> {
    let story = Story {
        old_file_sorts_first,
        ..first_the_page(Learns::AtTheFirstStart, seconds, Then::TheSectionLeaves)
    };
    alone(story, true)
}

pub(super) fn section_leaves_first(seconds: u64) -> Vec<Case> {
    let wait = Duration::from_secs(seconds);
    alone(fixed(Saves::SectionLeavesFirst { wait }), true)
}

pub(super) fn closed() -> Vec<Case> {
    let first = FileOf::TheNewPage;
    alone(fixed(Saves::BothWhileClosed { first }), true)
}

/// The old page shows nothing but the bare heading.
pub(super) fn only_a_bare_heading() -> Vec<Case> {
    let story = Story {
        lines: Lines::None,
        beside_others: false,
        ..first_the_page(Learns::WhileItRuns, 5, Then::TheSectionLeaves)
    };
    alone(story, true)
}

/// Before and after the wait.
pub(super) fn other_words() -> Vec<Case> {
    let story = Story {
        differs: Differs::OtherWords,
        ..first_the_page(Learns::WhileItRuns, 60, Then::TheSectionLeaves)
    };
    alone(story, true)
}

pub(super) fn older_text(with_section: bool) -> Vec<Case> {
    let then = Then::OlderText { with_section };
    alone(first_the_page(Learns::WhileItRuns, 5, then), true)
}

pub(super) fn late_line(in_holon: bool) -> Vec<Case> {
    let then = Then::ALateLine(Late {
        in_holon,
        older_copy: FileOf::TheOldPage,
        from_memory: false,
        then_restart: true,
    });
    alone(first_the_page(Learns::WhileItRuns, 5, then), false)
}

/// The save of a file deletes each line at home there that its text does not
/// have, also one that the program never saw.
pub(super) fn from_memory(file: FileOf) -> Vec<Case> {
    let then = Then::ALateLine(Late {
        in_holon: file == FileOf::TheOldPage,
        older_copy: file,
        from_memory: true,
        then_restart: true,
    });
    let story = Story {
        lines: match file {
            FileOf::TheOldPage => Lines::None,
            FileOf::TheNewPage => Lines::Two,
        },
        differs: Differs::LineOnlyInTheOld,
        ..first_the_page(Learns::WhileItRuns, 5, then)
    };
    alone(story, false)
}

/// A file without a line, while Holon has lines for it, and keeps them. It asks
/// before it deletes what it knows of an emptied file. A page's own file that
/// never had a line waits for its lines without a notice.
pub(super) struct Asks {
    /// Each has no line.
    files: Vec<String>,
    /// The text of the page's own file that waits.
    waits: Option<String>,
    keeps: Keeps,
    /// The words of the kept lines.
    words: Vec<String>,
}

/// Which lines Holon keeps, for the page with this number.
#[derive(Clone, Debug, PartialEq)]
enum Keeps {
    /// The section, as lines of the old page: the page's own file came without
    /// a line. No page yet. When the section leaves the old file, it goes into
    /// the page's own file with all its lines.
    Section { number: usize },
    /// As `Section`, but it was all that the old file had, so its leaving
    /// emptied that file. Holon asks, and no file shows the lines meanwhile.
    AllOfTheOldFile { number: usize },
    /// The copy of the section below the old page.
    Copy { number: usize },
    /// The last line of the page.
    LastLine { number: usize },
    /// All lines of the page with this id.
    AllLines { page: EntityUri },
}

fn emptied(file: &str) -> String {
    format!(
        "{file} was emptied, and Holon still has its page. Accept the removal to delete the lines, write the file again from Holon, or save a text into the file."
    )
}

fn offers(notice: &FileSyncNotice, choice: FileSyncChoice) -> bool {
    (notice.question.iter()).any(|question| question.choices.contains(&choice))
}

/// Takes the notices with this headline.
fn take_told(
    conditions: Vec<holon_conditions::Condition>,
    kind: FileSyncKind,
    headline: &str,
    owed: bool,
    faults: &mut Vec<String>,
) -> Vec<holon_conditions::Condition> {
    let (told, others): (Vec<_>, Vec<_>) = conditions.into_iter().partition(|condition| {
        matches!(&condition.reason, ConditionKind::FileSync(notice)
            if notice.kind == kind && notice.detail.headline == headline)
    });
    if told.len() > 1 || (owed && told.is_empty()) {
        faults.push(format!("NOT ONE NOTICE {headline:?}: {told:?}"));
    }
    others
}

fn block_id(kind: &str, number: usize) -> EntityUri {
    EntityUri::from_raw(&format!("block:own-{kind}-{number}"))
}

impl Asks {
    /// A program saved the file of this page without a line.
    pub(super) fn of_a_page(file: &str, page: EntityUri, words: Vec<String>) -> Self {
        Self {
            files: vec![file.to_string()],
            waits: None,
            keeps: Keeps::AllLines { page },
            words,
        }
    }

    pub(super) fn no_page_yet(&self) -> bool {
        matches!(self.keeps, Keeps::Section { .. })
    }

    /// Judges the emptied files and the kept lines, and returns the store
    /// without these lines for the ordinary judge.
    pub(super) fn faults(
        &self,
        shown: Option<&Shown>,
        files: &mut Files,
        pages: &mut Vec<Page>,
        store: &BlockSnapshot,
    ) -> (BlockSnapshot, Vec<String>) {
        let mut faults = Vec::new();
        for name in &self.files {
            let lines = files.get(name).map(|file| typed(&file.text));
            if lines.as_ref().is_none_or(|lines| !lines.is_empty()) {
                faults.push(format!("NOT AN EMPTIED FILE: {name:?} has {lines:?}"));
            }
        }
        let (above, number) = match &self.keeps {
            Keeps::Section { number }
            | Keeps::AllOfTheOldFile { number }
            | Keeps::Copy { number } => (block_id("old", *number), *number),
            Keeps::LastLine { number } => (block_id("part", *number), *number),
            Keeps::AllLines { page } => (page.clone(), 0),
        };
        let page = block_id("part", number);
        let kept: Vec<_> = (store.children_ordered(&above).into_iter())
            .filter(|block| match self.keeps {
                Keeps::Section { .. } | Keeps::AllOfTheOldFile { .. } => {
                    block.id == page && !block.is_page()
                }
                Keeps::Copy { .. } => {
                    block.title() == format!("Part {number}")
                        && !block.is_page()
                        && block.id != page
                }
                Keeps::LastLine { .. } => typed(&block.content) == self.words,
                Keeps::AllLines { .. } => !block.is_page(),
            })
            .collect();
        let mut hidden = Vec::new();
        for block in &kept {
            hidden.push(block.clone());
            hidden.extend(Vault::lines_below(store, &block.id));
        }
        let one_place = kept.len() == 1 || matches!(self.keeps, Keeps::AllLines { .. });
        let words: Vec<_> = hidden.iter().flat_map(|b| typed(&b.content)).collect();
        if !one_place || words != self.words {
            faults.push(format!(
                "HOLON KEEPS {words:?} in {} places, not {:?} once: {:?}",
                kept.len(),
                self.words,
                self.keeps
            ));
        }
        if let Keeps::Copy { .. } = self.keeps {
            let of_the_page = |b: &&Block| b.id.as_str().starts_with("block:own-new-");
            let ids: Vec<_> = hidden.iter().filter(of_the_page).map(|b| &b.id).collect();
            if !ids.is_empty() {
                faults.push(format!("THE KEPT COPY HAS THE IDS OF THE PAGE: {ids:?}"));
            }
        }
        if let Keeps::AllOfTheOldFile { .. } = self.keeps {
            pages.retain(|page| page.file != format!("Part {number}.org"));
        }
        if let Keeps::Section { .. } = self.keeps {
            pages.retain(|page| page.file != format!("Part {number}.org"));
            let shown = shown.expect("both files show it");
            let (above, below) = shown.beside.split_at(shown.beside.len() / 2);
            let wanted = [above, &self.words, below].concat();
            let old = files.get_mut(&shown.old).expect("the old file");
            if typed(&old.text) != wanted {
                faults.push(format!(
                    "THE OLD FILE HAS {:?}, not the section in {wanted:?}",
                    typed(&old.text)
                ));
            }
            // Else a line came in Holon.
            if typed(&shown.old_text) == wanted && old.text != shown.old_text {
                faults.push(format!("HOLON WROTE THE OLD FILE: {:?}", old.text));
            }
            old.text.clone_from(&shown.old_without);
            let own = files.get(&shown.new).map(|file| &file.text);
            if own != self.waits.as_ref() {
                faults.push(format!("HOLON WROTE THE PAGE'S FILE: {own:?}"));
            }
        }
        let hidden: BTreeSet<_> = hidden.iter().map(|b| b.id.to_string()).collect();
        let above: BTreeSet<_> = store
            .iter_blocks()
            .map(|b| b.parent_id.to_string())
            .collect();
        let left = above
            .iter()
            .flat_map(|id| store.children_ordered(&EntityUri::from_raw(id)))
            .filter(|block| !hidden.contains(&block.id.to_string()));
        (BlockSnapshot::from_ordered(left, []), faults)
    }
}

/// A notice about a line that a story permits, by its whole headline.
pub(super) struct OfALine {
    kind: FileSyncKind,
    headline: String,
    /// It must be there, else it may be.
    owed: bool,
}

/// What Holon makes of the section in the old file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Section {
    Waits,
    IsACopy,
}

/// The old file and the page's own file show the lines of one section.
pub(super) struct Shown {
    old: String,
    new: String,
    /// The id of the page.
    id: String,
    /// As the program saved the old file, and the same without the section.
    old_text: String,
    old_without: String,
    only_in_old: Option<String>,
    /// The word of the old section's first line that the page has not.
    old_word: Option<String>,
    /// Holon ran when it learned of both files: it takes the lines that both
    /// have out of the old one. Else they may stand in the copy too.
    each_once: bool,
    /// A program saved the old section again: it stands as one copy.
    saved_again: bool,
    /// The old page's lines beside the section.
    beside: Vec<String>,
    /// The lines of the page. Each has the id that the program or the user
    /// gave.
    lines: Vec<String>,
    /// The awake time when the page's file came, and when the wait began last.
    came: Duration,
    waits_since: Duration,
}

impl Shown {
    pub(super) fn may_be(&self, now: Duration) -> Vec<Section> {
        let copy_is_early = now < self.came + WAIT - NEAR;
        let copy_is_late = now > self.waits_since + WAIT + NEAR;
        let states = [
            (!copy_is_late).then_some(Section::Waits),
            (!copy_is_early).then_some(Section::IsACopy),
        ];
        states.into_iter().flatten().collect()
    }

    /// Makes of `files` and `pages` what the ordinary judge is to see, and
    /// returns what only this state asks for.
    pub(super) fn faults(
        &self,
        section: Section,
        files: &mut Files,
        pages: &mut [Page],
        store: &BlockSnapshot,
    ) -> Vec<String> {
        let mut faults = Vec::new();
        let page = store.block_by_id(&EntityUri::from_raw(&self.id));
        if !page.is_some_and(|block| block.is_page()) {
            faults.push(format!("NO PAGE IN HOLON with the id {}", self.id));
        }
        for word in &self.lines {
            let line = store.block_by_id(&EntityUri::from_raw(&format!("block:own-new-{word}")));
            if !line.is_some_and(|line| typed(&line.content).contains(word)) {
                faults.push(format!("THE LINE {word} OF THE PAGE HAS NOT ITS ID"));
            }
        }
        let shows = |name: &str, word: &String| {
            (files.get(name)).is_some_and(|file| typed(&file.text).contains(word))
        };
        if let Some(word) = &self.only_in_old {
            let times = [&self.old, &self.new].map(|name| usize::from(shows(name, word)));
            // The older text that was saved again has the line too.
            let most = if self.saved_again { 2 } else { 1 };
            if !(1..=most).contains(&times.iter().sum::<usize>()) {
                faults.push(format!(
                    "THE LINE ONLY IN THE OLD SECTION, {word}, IS IN {times:?} of the two files"
                ));
            }
        }
        if let Some(word) = &self.old_word {
            let kept = files.keys().filter(|name| name.starts_with(KEPT));
            // The ordinary judge asks for the notice of a kept copy.
            if !shows(&self.old, word) && !kept.into_iter().any(|copy| shows(copy, word)) {
                faults.push(format!(
                    "THE OLD WORD {word} IS NEITHER IN {:?} NOR IN A KEPT COPY",
                    self.old
                ));
            }
        }
        for word in &self.beside {
            if !shows(&self.old, word) {
                faults.push(format!("{word} IS NOT IN {:?}", self.old));
            }
        }
        if let Some(old) = files.get_mut(&self.old) {
            match section {
                Section::Waits => old.text.clone_from(&self.old_without),
                Section::IsACopy => {
                    let saved = typed(&self.old_text);
                    let mut there = typed(&old.text);
                    there.retain(|word| saved.contains(word));
                    let first = self.old_word.as_ref().and(self.lines.first());
                    let both = |word: &&String| self.lines.contains(*word) && Some(*word) != first;
                    let twice: Vec<_> = there.iter().filter(both).collect();
                    if self.each_once && !self.saved_again && !twice.is_empty() {
                        faults.push(format!("STILL IN BOTH FILES: {twice:?}"));
                    }
                    if self.saved_again {
                        let name = self.new.rsplit('/').next().expect("a name");
                        let title = name.trim_end_matches(".org");
                        let beside = |word: &String| self.beside.contains(word);
                        let section: Vec<_> = saved.into_iter().filter(|w| !beside(w)).collect();
                        faults.extend(not_one_copy(&old.text, title, &section));
                    }
                    let page = pages.iter_mut().find(|page| page.file == self.old);
                    page.expect("the old page").words = there;
                }
            }
        }
        for page in pages
            .iter_mut()
            .filter(|p| [&self.old, &self.new].contains(&&p.file))
        {
            let text = files.get(&page.file).map(|file| typed(&file.text));
            permit(page, text, self.only_in_old.as_ref());
        }
        faults
    }
}

/// The old file shows the section once, and no line of it has the id of a line
/// of the page.
fn not_one_copy(old: &str, title: &str, section: &[String]) -> Vec<String> {
    let words = typed(old);
    let headings = old
        .lines()
        .filter(|line| depth(line).is_some() && line.trim_start_matches('*').trim() == title);
    let mut counts = vec![(title.to_string(), headings.count())];
    counts.extend(section.iter().map(|word| {
        let times = words.iter().filter(|there| *there == word).count();
        (word.clone(), times)
    }));
    let wrong: Vec<_> = counts.iter().filter(|(_, times)| *times != 1).collect();
    let mut faults = Vec::new();
    if !wrong.is_empty() {
        faults.push(format!(
            "NOT ONE COPY of the section in the old file: {wrong:?}"
        ));
    }
    let of_the_page = |line: &&str| {
        let id = line.strip_prefix(":ID: ").unwrap_or_default();
        id.starts_with("own-part-")
            || id
                .strip_prefix("own-new-")
                .is_some_and(|word| section.iter().any(|w| w == word))
    };
    let ids: Vec<_> = old.lines().filter(of_the_page).collect();
    if !ids.is_empty() {
        faults.push(format!("THE COPY HAS THE IDS OF THE PAGE: {ids:?}"));
    }
    faults
}

#[test]
fn a_section_that_is_saved_again_stands_once() {
    let line = |depth: usize, word: &str, id: &str| {
        format!(
            "{} {word}\n:PROPERTIES:\n:ID: {id}\n:END:\n",
            "*".repeat(depth)
        )
    };
    let beside = line(1, "word1 new", "own-new-word1");
    let copy = |n: usize| {
        line(1, "Part 1", &format!("copy-{n}"))
            + line(2, "word2 new", &format!("copy-{n}a")).as_str()
    };
    let faults = |text: &str| not_one_copy(text, "Part 1", &["word2".to_string()]).len();
    assert_eq!(faults(&(beside.clone() + copy(1).as_str())), 0);
    assert_eq!(faults(&beside), 1, "no copy");
    assert_eq!(
        faults(&(beside.clone() + copy(1).as_str() + copy(2).as_str())),
        1,
        "two copies"
    );
    let two_lines = copy(1) + line(2, "word2 new", "copy-2").as_str();
    assert_eq!(faults(&two_lines), 1, "a line twice");
    let old_ids = line(1, "Part 1", "own-part-1") + line(2, "word2 new", "own-new-word2").as_str();
    assert_eq!(faults(&old_ids), 1, "the ids of the page");
}

mod judge {
    use super::*;

    fn store(blocks: &[(&str, &str, &str)]) -> BlockSnapshot {
        let blocks = blocks.iter().map(|(id, above, text)| {
            let uri = |id: &str| EntityUri::from_raw(&format!("block:{id}"));
            let is_page = above.is_empty();
            let above = if is_page {
                EntityUri::no_parent()
            } else {
                uri(above)
            };
            let mut block = Block::new_text(uri(id), above, *text);
            block.set_page(is_page);
            block
        });
        BlockSnapshot::from_ordered(blocks.collect::<Vec<_>>(), [])
    }

    fn files(texts: [(&str, &str); 2]) -> Files {
        let file = |text: &str| File {
            text: text.to_string(),
            written: SystemTime::UNIX_EPOCH,
        };
        BTreeMap::from(texts.map(|(name, text)| (name.to_string(), file(text))))
    }

    const OLD: &str = "* word1 new\n* Part 1\n** word2 new\n* word3 new\n";
    const WITHOUT: &str = "* word1 new\n* word3 new\n";
    const TITLE: &str = "#+ID: own-part-1\n";

    fn shown() -> Shown {
        Shown {
            old: "A notes 1.org".to_string(),
            new: "Part 1.org".to_string(),
            id: "block:own-part-1".to_string(),
            old_text: OLD.to_string(),
            old_without: WITHOUT.to_string(),
            only_in_old: None,
            old_word: None,
            each_once: true,
            saved_again: false,
            beside: vec!["word1".to_string(), "word3".to_string()],
            lines: Vec::new(),
            came: Duration::ZERO,
            waits_since: Duration::ZERO,
        }
    }

    fn faults(asks: &Asks, old: &str, new: &str, blocks: &[(&str, &str, &str)]) -> Vec<String> {
        let mut files = files([("A notes 1.org", old), ("Part 1.org", new)]);
        let store = store(blocks);
        asks.faults(Some(&shown()), &mut files, &mut Vec::new(), &store)
            .1
    }

    #[test]
    fn a_section_whose_page_waits_stays_as_it_is() {
        let asks = Asks {
            files: vec!["Part 1.org".to_string()],
            waits: Some(TITLE.to_string()),
            keeps: Keeps::Section { number: 1 },
            words: vec!["word2".to_string()],
        };
        let part = ("own-part-1", "own-old-1", "Part 1");
        let line = ("own-new-word2", "own-part-1", "word2 new");
        let old = ("own-old-1", "", "A notes 1");
        let right = [old, part, line];
        assert_eq!(faults(&asks, OLD, TITLE, &right), Vec::<String>::new());
        assert_eq!(
            faults(&asks, WITHOUT, TITLE, &right).len(),
            2,
            "the section went"
        );
        assert_eq!(
            faults(&asks, OLD, "", &right).len(),
            1,
            "the page's file was written"
        );
        assert_eq!(
            faults(&asks, OLD, "* word2 new\n", &right).len(),
            2,
            "it has the lines"
        );
        assert_eq!(
            faults(&asks, OLD, TITLE, &[old, part]).len(),
            1,
            "Holon lost the line"
        );
        let page = ("own-part-1", "", "Part 1");
        assert_eq!(
            faults(&asks, OLD, TITLE, &[old, page, line]).len(),
            1,
            "a page already"
        );
    }

    #[test]
    fn an_emptied_old_file_has_its_one_copy_in_holon() {
        let asks = Asks {
            files: vec!["A notes 1.org".to_string()],
            waits: None,
            keeps: Keeps::Copy { number: 1 },
            words: vec!["word2".to_string()],
        };
        let old = ("own-old-1", "", "A notes 1");
        let copy = ("copy-1", "own-old-1", "Part 1");
        let line = ("copy-2", "copy-1", "word2 new");
        let empty = "#+ID: own-old-1\n";
        let judge = |blocks: &[(&str, &str, &str)]| faults(&asks, empty, TITLE, blocks).len();
        assert_eq!(judge(&[old, copy, line]), 0);
        assert_eq!(judge(&[old]), 1, "no copy");
        assert_eq!(judge(&[old, copy]), 1, "a copy without its line");
        assert_eq!(
            judge(&[old, copy, line, ("copy-3", "own-old-1", "Part 1")]),
            1,
            "two copies"
        );
        let of_the_page = ("own-new-word2", "copy-1", "word2 new");
        assert_eq!(judge(&[old, copy, of_the_page]), 1, "an id of the page");
    }

    #[test]
    fn a_section_that_was_all_of_the_old_file_stays_in_holon() {
        let asks = Asks {
            files: vec!["A notes 1.org".to_string()],
            waits: None,
            keeps: Keeps::AllOfTheOldFile { number: 1 },
            words: vec!["word2".to_string()],
        };
        let old = ("own-old-1", "", "A notes 1");
        let part = ("own-part-1", "own-old-1", "Part 1");
        let line = ("own-new-word2", "own-part-1", "word2 new");
        let empty = "#+ID: own-old-1\n";
        let judge =
            |text: &str, blocks: &[(&str, &str, &str)]| faults(&asks, text, TITLE, blocks).len();
        assert_eq!(judge(empty, &[old, part, line]), 0);
        assert_eq!(judge(empty, &[old, part]), 1, "the line is gone");
        assert_eq!(judge(empty, &[old]), 1, "the section is gone");
        let again = ("copy-1", "own-part-1", "word2 new");
        assert_eq!(judge(empty, &[old, part, line, again]), 1, "twice");
        let page = ("own-part-1", "", "Part 1");
        assert_eq!(judge(empty, &[old, page, line]), 1, "a page already");
        assert_eq!(judge(OLD, &[old, part, line]), 1, "not emptied");
    }

    #[test]
    fn the_last_line_of_an_emptied_page_stays_in_holon() {
        let asks = Asks {
            files: vec!["Part 1.org".to_string()],
            waits: None,
            keeps: Keeps::LastLine { number: 1 },
            words: vec!["word4".to_string()],
        };
        let page = ("own-part-1", "", "Part 1");
        let line = ("own-new-word4", "own-part-1", "word4 new");
        assert!(faults(&asks, OLD, TITLE, &[page, line]).is_empty());
        assert_eq!(faults(&asks, OLD, TITLE, &[page]).len(), 1, "it went");
    }

    #[test]
    fn a_line_only_in_the_old_section_stands_somewhere() {
        let judge = |saved_again: bool, old: &str, new: &str| {
            let shown = Shown {
                only_in_old: Some("word2".to_string()),
                saved_again,
                ..shown()
            };
            let mut files = files([("A notes 1.org", old), ("Part 1.org", new)]);
            let store = store(&[("own-part-1", "", "Part 1")]);
            let faults = shown.faults(Section::Waits, &mut files, &mut [], &store);
            faults
                .iter()
                .filter(|fault| fault.contains("ONLY IN THE OLD"))
                .count()
        };
        let line = "* word2 new\n";
        for saved_again in [false, true] {
            assert_eq!(judge(saved_again, OLD, TITLE), 0);
            assert_eq!(judge(saved_again, WITHOUT, line), 0);
            assert_eq!(judge(saved_again, WITHOUT, TITLE), 1, "nowhere");
        }
        assert_eq!(judge(false, OLD, line), 1, "twice");
        assert_eq!(judge(true, OLD, line), 0, "the older text was saved again");
    }

    #[test]
    fn a_notice_is_expected_by_its_whole_headline() {
        let notice = |headline: &str, choices: Vec<FileSyncChoice>| holon_conditions::Condition {
            subject: "Part 1.org".to_string(),
            reason: ConditionKind::FileSync(FileSyncNotice {
                kind: FileSyncKind::Refused,
                detail: holon_conditions::condition_detail::ConditionDetail {
                    headline: headline.to_string(),
                    body: Vec::new(),
                },
                question: Some(holon_conditions::file_sync_notice::FileSyncQuestion {
                    choices,
                    saw: String::new(),
                }),
            }),
        };
        let removal = || notice("a", vec![FileSyncChoice::AcceptRemoval]);
        // How many are left, and how many faults.
        let judge = |told: Vec<holon_conditions::Condition>, headline: &str, owed: bool| {
            let mut faults = Vec::new();
            let left = take_told(told, FileSyncKind::Refused, headline, owed, &mut faults);
            (left.len(), faults.len())
        };
        assert_eq!(judge(vec![removal()], "a", true), (0, 0));
        assert_eq!(judge(vec![removal(), removal()], "a", false), (0, 1), "two");
        assert_eq!(judge(Vec::new(), "a", true), (0, 1), "none, but owed");
        assert_eq!(judge(Vec::new(), "a", false), (0, 0), "none, not owed");
        assert_eq!(
            judge(vec![removal()], "b", false),
            (1, 0),
            "of another line"
        );
    }
}

/// The page may have the word or not, as its file says.
fn permit(page: &mut Page, in_file: Option<Vec<String>>, word: Option<&String>) {
    let (Some(in_file), Some(word)) = (in_file, word) else {
        return;
    };
    let without = |words: &[String]| -> Vec<String> {
        words.iter().filter(|w| *w != word).cloned().collect()
    };
    let times = in_file.iter().filter(|w| *w == word).count();
    if times <= 1 && without(&in_file) == without(&page.words) {
        page.words = in_file;
    }
}

struct Texts {
    number: usize,
    /// Below the page, with their depth.
    lines: Vec<(usize, String)>,
    beside: Vec<String>,
    /// In the first line, in the old file and in the page's file.
    other_words: Option<[String; 2]>,
    only_in_old: Option<String>,
    /// The page's file has a line with its title.
    title: bool,
}

pub(super) fn headline(depth: usize, word: &str, more: &str) -> String {
    let stars = "*".repeat(depth);
    format!("{stars} {word} {more}new\n:PROPERTIES:\n:ID: own-new-{word}\n:END:\n")
}

impl Texts {
    fn new_page(&self) -> String {
        let mut text = format!("#+ID: own-part-{}\n", self.number);
        if self.title {
            text.push_str(&format!("#+TITLE: Part {}\n", self.number));
        }
        let mut more = self
            .other_words
            .as_ref()
            .map(|[_, word]| format!("{word} "));
        for (depth, word) in &self.lines {
            text.push_str(&headline(*depth, word, &more.take().unwrap_or_default()));
        }
        text
    }

    fn old_page(&self, with_section: bool) -> String {
        let n = self.number;
        let mut text = format!("#+ID: own-old-{n}\n");
        let beside: Vec<_> = self.beside.iter().map(|w| headline(1, w, "")).collect();
        let (above, below) = beside.split_at(beside.len() / 2);
        text.push_str(&above.concat());
        if with_section {
            text.push_str(&format!(
                "* Part {n}\n:PROPERTIES:\n:ID: own-part-{n}\n:END:\n"
            ));
            let mut more = self
                .other_words
                .as_ref()
                .map(|[word, _]| format!("{word} "));
            for (depth, word) in &self.lines {
                text.push_str(&headline(depth + 1, word, &more.take().unwrap_or_default()));
            }
            if let Some(word) = &self.only_in_old {
                text.push_str(&headline(2, word, ""));
            }
        }
        text.push_str(&below.concat());
        text
    }
}

fn put_back(number: usize) -> String {
    format!(
        "The text of a line of the page “Part {number}”, or a part of it, was deleted, and it is back. Delete it again if you do not want it."
    )
}

/// A page without a line of its own has its title for an anchor.
fn page(file: &str, first: Option<&String>, text: &str) -> Page {
    let title = file.trim_end_matches(".org").to_string();
    Page {
        anchor: first.cloned().unwrap_or(title),
        file: file.to_string(),
        words: typed(text),
    }
}

/// The page after the section went into its file.
fn with_lines(mut page: Page, words: &[String]) -> Page {
    page.words = words.to_vec();
    if let Some(first) = words.first() {
        page.anchor.clone_from(first);
    }
    page
}

/// So nothing that waits for the time holds up the rest.
async fn while_time_goes<T>(clock: &JumpClock, work: impl Future<Output = T>) -> T {
    let second = Duration::from_secs(1);
    tokio::pin!(work);
    loop {
        tokio::select! {
            done = &mut work => return done,
            () = tokio::time::sleep(second) => clock.awake.jump(second),
        }
    }
}

impl Vault {
    pub(super) fn awake(&self) -> Duration {
        let clock = self
            .clock
            .as_ref()
            .expect("a case with this act has the clock");
        clock.awake.now().since_origin()
    }

    pub(super) fn time_goes_by(&self, wait: Duration) {
        let clock = self
            .clock
            .as_ref()
            .expect("a case with this act has the clock");
        clock.awake.jump(wait);
    }

    /// Prints the vault if this moment is wrong. The story goes on, so that
    /// each kind of fault shows.
    pub(super) async fn right(&mut self, moment: &str) -> Result<Files> {
        let known = self.broken.len();
        let files = self.rest(moment).await?;
        if self.broken.len() > known {
            println!("[wrong] {moment}: {:#?}", &self.broken[known..]);
            self.print_vault("[wrong]").await?;
        }
        Ok(files)
    }

    async fn print_vault(&self, when: &str) -> Result<()> {
        println!("{when} the vault:");
        for block in self.store().await?.iter_blocks() {
            println!(
                "[block] {} below {} page {} {:?}",
                block.id,
                block.parent_id,
                block.is_page(),
                block.content
            );
        }
        for (name, file) in &self.files()? {
            println!("[file] {name:?} {:?}", file.text);
        }
        for notice in self.notices() {
            println!("[notice] {:?}", notice.reason);
        }
        Ok(())
    }

    fn notices(&self) -> Vec<holon_conditions::Condition> {
        let bus = self.app.injector().expect("Holon runs");
        bus.resolve::<Arc<holon_conditions::ConditionBus>>()
            .current()
    }

    /// Takes the question for each emptied file, and the notices about a line
    /// that a story permits.
    pub(super) fn without_expected(
        &self,
        mut conditions: Vec<holon_conditions::Condition>,
        faults: &mut Vec<String>,
    ) -> Vec<holon_conditions::Condition> {
        let asks = self.asks.iter().filter(|asks| asks.waits.is_none());
        let questions = asks.flat_map(|asks| &asks.files);
        let questions = questions.map(|file| (FileSyncKind::Refused, emptied(file), true));
        let of_lines = (self.of_lines.iter())
            .map(|notice| (notice.kind, notice.headline.clone(), notice.owed));
        for (kind, headline, owed) in questions.chain(of_lines) {
            conditions = take_told(conditions, kind, &headline, owed, faults);
        }
        conditions
    }

    /// Until Holon is at rest. The page's own file may wait for its lines, if a
    /// story says so.
    pub(super) async fn settle(&mut self) {
        let asks = self.asks.as_ref().filter(|asks| asks.waits.is_some());
        let Some(asks) = asks else {
            return self.app.settle().await;
        };
        let waits = self.app.settle_but_for(&asks.files[0]).await;
        println!("[the page's own file] waits: {waits}, else at rest");
    }

    /// As [`stops_to_change`](Self::stops_to_change). `file` may still wait for
    /// its lines.
    async fn stops_but_for(&mut self, file: &str, after: &str) -> Result<()> {
        let start = tokio::time::Instant::now();
        loop {
            self.app.settle_but_for(file).await;
            if self.stays(&self.files()?).await? {
                return Ok(());
            }
            if start.elapsed() > LATE {
                self.broken.push(format!(
                    "NO REST: files or lines still change after {after}"
                ));
                return Ok(());
            }
        }
    }

    fn save(&self, file: &str, text: &str) -> Result<()> {
        let path = self.app.org_root().join(file);
        let changes = !path.exists() || std::fs::read_to_string(&path)? != text;
        anyhow::ensure!(changes, "NO RESULT: the save changed no file: {file}");
        println!("[save] {file} gets another text");
        std::fs::write(path, text).with_context(|| format!("save {file}"))
    }

    pub(super) async fn own_page_file(&mut self, story: Story) -> Result<Files> {
        self.made += 1;
        let number = self.made;
        let old = match story.old_file_sorts_first {
            true => format!("A notes {number}.org"),
            false => format!("Z notes {number}.org"),
        };
        let new = format!("Part {number}.org");
        let depths: &[usize] = match story.lines {
            Lines::None => &[],
            Lines::Two => &[1, 1],
            Lines::OneBelowTheOther => &[1, 2],
        };
        let lines: Vec<_> = depths.iter().map(|depth| (*depth, self.word())).collect();
        let beside = match story.beside_others {
            true => vec![self.word(), self.word()],
            false => Vec::new(),
        };
        let other_words = story.differs == Differs::OtherWords && !lines.is_empty();
        let mut texts = Texts {
            number,
            lines,
            beside,
            other_words: other_words.then(|| [self.word(), self.word()]),
            only_in_old: (story.differs == Differs::LineOnlyInTheOld).then(|| self.word()),
            title: matches!(story.saves, Saves::InTwoSteps { .. }),
        };

        let with_section = texts.old_page(true);
        self.save(&old, &with_section)?;
        self.pages
            .push(page(&old, texts.beside.first(), &with_section));
        let is_first_start = matches!(
            story.saves,
            Saves::PageFileFirst {
                learns: Learns::AtTheFirstStart,
                ..
            }
        );
        if !is_first_start {
            self.right("the old file came").await?;
        }

        match story.saves {
            Saves::PageFileFirst { learns, wait, then } => {
                self.page_file_comes([&old, &new], &with_section, &texts, learns)
                    .await?;
                self.time_goes_by(wait);
                let files = self.right("the wait").await?;
                for word in texts.other_words.iter().map(|[word, _]| word) {
                    let has = |file: &File| typed(&file.text).contains(word);
                    let kept = files.iter().filter(|(name, _)| name.starts_with(KEPT));
                    println!(
                        "[old words] in the old file {}, in {} kept copies",
                        files.get(&old).is_some_and(has),
                        kept.filter(|(_, file)| has(file)).count()
                    );
                }
                match then {
                    Then::TheSectionLeaves => {}
                    Then::TheSectionLeavesInSteps(steps) => {
                        self.shown = None;
                        let at = self.pages.len() - 2;
                        self.write_in_steps(at, &texts.old_page(false), steps)
                            .await?;
                        self.pages.pop();
                    }
                    Then::OlderText { with_section } => {
                        texts.beside.push(self.word());
                        // Else the save below is the one from the older text.
                        if with_section {
                            self.older_text(&old, &texts).await?;
                            // Each wrong moment takes the whole time limit of a
                            // step.
                            anyhow::ensure!(self.broken.is_empty(), "the story ends here");
                        }
                    }
                    Then::ALateLine(late) => {
                        self.late_line(late, [&old, &new], &mut texts).await?;
                        // As above.
                        anyhow::ensure!(self.broken.is_empty(), "the story ends here");
                        let (_, last) = texts.lines.last().expect("the late line");
                        let text = self.files()?[&new].text.clone();
                        self.gone.remove(last);
                        if typed(&text).contains(last) {
                            println!("[no save] {new} has {last} already");
                        } else {
                            self.save(&new, &(text + headline(1, last, "").as_str()))?;
                        }
                        if self.asks.take().is_some() {
                            let now = self.awake();
                            let shown = self.shown.as_mut().expect("both files show it");
                            (shown.came, shown.waits_since) = (now, now);
                        }
                        self.pages.pop();
                        self.pages.push(self.new_page_of(&new, &texts));
                        self.right("the page's file has all lines again").await?;
                    }
                }
            }
            Saves::InTwoSteps {
                wait,
                restart_between,
                meanwhile,
            } => {
                let only_the_id = Texts {
                    number,
                    lines: Vec::new(),
                    beside: texts.beside.clone(),
                    other_words: None,
                    only_in_old: None,
                    title: true,
                };
                let files = [&old, &new];
                self.page_file_comes(files, &with_section, &only_the_id, Learns::WhileItRuns)
                    .await?;
                self.time_goes_by(wait);
                let before = self.right("the wait for the lines").await?;
                if restart_between {
                    self.quit_and_start(&before, "only the id came").await?;
                }
                match meanwhile {
                    Meanwhile::Nothing => {
                        self.pages.pop();
                        texts.lines.push((1, self.word()));
                        self.page_file_comes(files, &with_section, &texts, Learns::WhileItRuns)
                            .await?;
                    }
                    Meanwhile::TheSectionLeaves => {
                        let store = self.store().await?;
                        let held = Self::lines_below(&store, &block_id("part", number));
                        self.shown = None;
                        let words = self.asks.take().map_or(Vec::new(), |asks| asks.words);
                        self.save(&old, &texts.old_page(false))?;
                        self.stops_but_for(&new, "the section left").await?;
                        self.time_goes_by(EMPTY_PAGE);
                        self.pages.pop();
                        let own = self.new_page_of(&new, &only_the_id);
                        self.pages.push(with_lines(own, &words));
                        self.right("the section went into the page's file").await?;
                        self.as_before(&held).await?;
                        self.is_a_page(number).await?;
                        self.time_goes_by(NOTHING_WAITS);
                        self.right("the wait with the section in the page's file")
                            .await?;
                        self.print_vault("[the section in the page's file]").await?;
                        texts.lines.push((1, self.word()));
                        self.save(&new, &texts.new_page())?;
                        self.pages.pop();
                    }
                    Meanwhile::AnAnswer(choice) => {
                        return self.answer(choice, &new, &typed(&with_section)).await;
                    }
                }
            }
            Saves::SectionLeavesFirst { wait } => {
                let old_word = texts.other_words.as_ref().map(|[word, _]| word.clone());
                self.old_words.extend(old_word);
                self.save(&old, &texts.old_page(false))?;
                self.stops_to_change("the section left the old file")
                    .await?;
                self.time_goes_by(wait);
                self.stops_to_change("the wait").await?;
                self.save(&new, &texts.new_page())?;
            }
            Saves::BothWhileClosed { first } => {
                self.stop().await?;
                if first == FileOf::TheNewPage {
                    self.save(&new, &texts.new_page())?;
                }
                self.save(&old, &texts.old_page(false))?;
                if first == FileOf::TheOldPage {
                    self.save(&new, &texts.new_page())?;
                }
                let clock = self.clock.clone().expect("a case with this act has it");
                while_time_goes(&clock, self.app.start_app(true)).await?;
                if texts.only_in_old.is_some() && !texts.lines.is_empty() {
                    self.of_lines.push(OfALine {
                        kind: FileSyncKind::PutBack,
                        headline: put_back(number),
                        owed: false,
                    });
                }
            }
        }
        let held = Self::lines_below(&self.store().await?, &block_id("part", number));
        if self.shown.take().is_some() {
            let before = self.files()?[&old].text.clone();
            let known = Self::lines_below(&self.store().await?, &block_id("old", number));
            self.save(&old, &texts.old_page(false))?;
            self.pages.pop();
            if self.asks.is_none() && texts.beside.is_empty() && !known.is_empty() {
                self.asks = Some(Asks {
                    files: vec![old.clone()],
                    waits: None,
                    keeps: Keeps::Copy { number },
                    words: typed(&before),
                });
            }
        }
        let landed = self.asks.take_if(|asks| asks.no_page_yet());
        if landed.is_some() {
            self.stops_but_for(&new, "the section left").await?;
            self.time_goes_by(EMPTY_PAGE);
        }
        self.pages.pop();
        let without = texts.old_page(false);
        self.pages.push(page(&old, texts.beside.first(), &without));
        let mut own = self.new_page_of(&new, &texts);
        if let Some(asks) = landed.as_ref().filter(|_| texts.beside.is_empty()) {
            self.asks = Some(Asks {
                files: vec![old.clone()],
                waits: None,
                keeps: Keeps::AllOfTheOldFile { number },
                words: asks.words.clone(),
            });
            let files = self
                .right("the section left, and the old file is empty")
                .await?;
            self.as_before(&held).await?;
            self.time_goes_by(NOTHING_WAITS);
            let now = self.right("the question waits for an answer").await?;
            self.same_files(&files, &now, "the question waits for an answer");
            for (name, saved) in [(&old, texts.old_page(false)), (&new, texts.new_page())] {
                if now[name].text != saved {
                    self.broken
                        .push(format!("HOLON WROTE {name:?}: {:?}", now[name].text));
                }
            }
            println!(
                "[emptied] Holon asks about the old file and keeps {:?}",
                asks.words
            );
            return Ok(now);
        }
        if let Some(asks) = &landed {
            own = with_lines(own, &asks.words);
        } else if texts.only_in_old.is_some() {
            self.stops_to_change("the section is a page").await?;
            let file = self.files()?.get(&new).map(|file| typed(&file.text));
            permit(&mut own, file, texts.only_in_old.as_ref());
        }
        self.pages.push(own);
        let mut files = self.right("the section is a page").await?;
        let back = put_back(number);
        let is_back = |notice: &&holon_conditions::Condition| {
            matches!(&notice.reason, ConditionKind::FileSync(notice)
                if notice.detail.headline == back)
        };
        println!(
            "[put back] {} needless notices",
            self.notices().iter().filter(is_back).count()
        );
        self.is_a_page(number).await?;
        if landed.is_some() {
            self.as_before(&held).await?;
        }

        self.time_goes_by(NOTHING_WAITS);
        let now = self.right("nothing waits for the time").await?;
        self.same_files(&files, &now, "nothing waits for the time");
        for back in [2, 1] {
            let at = self.pages.len() - back;
            // `act` leaves out the page of the folder.
            self.act(Act::NewLine(at - 1), false).await?;
            let page = &mut self.pages[at];
            page.anchor = page.words[0].clone();
        }
        self.asks = None;
        files = self.right("a new line in each file").await?;
        self.is_a_page(number).await?;
        for word in texts.other_words.iter().map(|[word, _]| word) {
            let has = |(name, file): &(&String, &File)| {
                name.starts_with(KEPT) && typed(&file.text).contains(word)
            };
            let copies = files.iter().filter(has).count();
            if copies > 1 {
                self.broken
                    .push(format!("{copies} KEPT COPIES of the old word {word}"));
            }
        }
        for (name, file) in &now {
            if ![&old, &new].contains(&name) && files.get(name) != Some(file) {
                self.broken
                    .push(format!("ANOTHER FILE CHANGED: {name:?} after {story:?}"));
            }
        }
        Ok(files)
    }

    /// The user answers a question about the page's file, if there is one. No
    /// line of the old page goes, for no program took one out.
    async fn answer(&mut self, choice: FileSyncChoice, new: &str, all: &[String]) -> Result<Files> {
        let question = self
            .notices()
            .into_iter()
            .find_map(|condition| match condition.reason {
                ConditionKind::FileSync(notice)
                    if condition.subject == new && offers(&notice, choice) =>
                {
                    notice.question
                }
                _ => None,
            });
        let Some(question) = question else {
            println!("[{choice:?}] is not offered for {new}");
            return self.files();
        };
        let saw = question.saw;
        let op = choice.op();
        let text = |s: &str| Value::String(s.to_string());
        let params = HashMap::from([
            ("subject".to_string(), text(new)),
            ("saw".to_string(), text(&saw)),
        ]);
        self.app
            .execute_operation(op.entity(), op.op(), params)
            .await
            .with_context(|| format!("Holon refused the answer {choice:?}"))?;
        self.asks = None;
        self.shown = None;
        for after in ["the answer", "60 s after the answer"] {
            self.stops_to_change(after).await?;
            self.print_vault(&format!("[{choice:?}, {after}]")).await?;
            let files = self.files()?;
            let store = self.store().await?;
            for word in all {
                let shows = |(name, file): &(&String, &File)| {
                    !name.starts_with(KEPT) && typed(&file.text).contains(word)
                };
                let there: Vec<_> = files.iter().filter(shows).map(|(name, _)| name).collect();
                let blocks = store.iter_blocks();
                let times = blocks.filter(|b| typed(&b.content).contains(word)).count();
                println!("[{choice:?}] {word} after {after}: files {there:?}, {times} in Holon");
                if there.is_empty() || times != 1 {
                    self.broken.push(format!(
                        "THE ANSWER {choice:?} LEAVES {word} in the files {there:?}, {times} times in Holon after {after}"
                    ));
                }
            }
            self.time_goes_by(NOTHING_WAITS);
        }
        self.files()
    }

    /// Each line has its id, its text and its values still.
    async fn as_before(&mut self, lines: &[Block]) -> Result<()> {
        let store = self.store().await?;
        for line in lines {
            let now = store.block_by_id(&line.id);
            if now.as_ref().map(|now| (&now.content, &now.properties))
                != Some((&line.content, &line.properties))
            {
                self.broken
                    .push(format!("NOT THE LINE AS BEFORE: {line:?}, now {now:?}"));
            }
        }
        Ok(())
    }

    async fn is_a_page(&mut self, number: usize) -> Result<()> {
        let id = block_id("part", number);
        if !(self.store().await?.block_by_id(&id)).is_some_and(|block| block.is_page()) {
            self.broken
                .push(format!("NO PAGE IN HOLON with the id {id} at the end"));
        }
        Ok(())
    }

    /// The file that says it is the page of this number.
    fn file_with_the_id(&self, number: usize) -> Result<Option<String>> {
        let id = format!("#+ID: own-part-{number}\n");
        let files = self.files()?;
        let mut names = files.iter().filter(|(name, _)| !name.starts_with(KEPT));
        let found = names.find(|(_, file)| file.text.contains(&id));
        Ok(found.map(|(name, _)| name.clone()))
    }

    async fn once_in_holon(&mut self, lines: &[String], moment: &str) -> Result<()> {
        let store = self.store().await?;
        for word in lines {
            let shows = |block: &&Block| typed(&block.content).contains(word);
            let times = store.iter_blocks().filter(shows).count();
            if times != 1 {
                self.broken
                    .push(format!("{word} IS {times} TIMES IN HOLON after {moment}"));
            }
        }
        Ok(())
    }

    pub(super) async fn page_to_line(&mut self, story: ToLine) -> Result<Files> {
        self.made += 1;
        let number = self.made;
        let own = format!("Part {number}.org");
        let other = format!("Z notes {number}.org");
        let texts = Texts {
            number,
            lines: (0..3).map(|_| (1, self.word())).collect(),
            beside: vec![self.word()],
            other_words: None,
            only_in_old: None,
            title: false,
        };
        self.save(&own, &texts.new_page())?;
        self.save(&other, &texts.old_page(false))?;
        self.pages.push(self.new_page_of(&own, &texts));
        let beside = texts.old_page(false);
        self.pages.push(page(&other, texts.beside.first(), &beside));
        self.right("two files came").await?;

        let text = |s: &str| Value::String(s.to_string());
        let id = format!("block:own-part-{number}");
        let untag = [("id", text(&id)), ("tag", text("Page"))];
        let below = [
            ("id", text(&id)),
            ("parent_id", text(&format!("block:own-old-{number}"))),
            (
                "after_block_id",
                text(&format!("block:own-new-{}", texts.beside[0])),
            ),
        ];
        if story.way == Way::TagThenMove {
            self.refuses_to_untag(number, &untag).await?;
        }
        self.op("move_block", &below).await?;
        self.stops_to_change("the page has another parent").await?;
        let last_file = self
            .file_with_the_id(number)?
            .context("the page has no file")?;
        self.op("remove_tag", &untag).await?;
        self.stops_to_change("the page is a line").await?;
        let mut lines: Vec<_> = texts.lines.iter().map(|(_, word)| word.clone()).collect();
        self.once_in_holon(&lines, "the page is a line").await?;

        if story.older_save {
            let word = lines.remove(1);
            let line = [("id", text(&format!("block:own-new-{word}")))];
            self.op("delete_subtree", &line).await?;
            self.stops_to_change("a line was deleted in Holon").await?;
            if let Some(file) = self.file_with_the_id(number)? {
                self.save(&file, &texts.new_page())?;
                let moment = "the older text of the page's file";
                self.stops_to_change(moment).await?;
                self.once_in_holon(&lines, moment).await?;
            }
            let [_, held] = self.held().await?;
            if held.contains(&word) {
                self.broken.push(format!("DELETED {word} IS IN HOLON"));
            }
            self.gone.insert(word);
        }
        let left = self.file_with_the_id(number)?;
        println!("[old page file] {left:?} of {story:?}");
        let holon_took_it = left.is_none();
        if let Some(file) = left {
            self.broken.push(format!(
                "THE OLD PAGE FILE {file:?} IS THERE after the page is a line"
            ));
            std::fs::remove_file(self.app.org_root().join(file))?;
        }
        let at = self.pages.len() - 2;
        self.pages.remove(at);
        self.pages[at].words.extend(lines.clone());
        let clock = self.clock.clone().expect("a case with this act has it");
        let moment = "the page's old file went";
        let files = while_time_goes(&clock, self.right(moment)).await?;
        self.once_in_holon(&lines, moment).await?;
        self.time_goes_by(NOTHING_WAITS);
        let now = self.right("nothing waits for the time").await?;
        self.same_files(&files, &now, "nothing waits for the time");
        if story.older_save && holon_took_it {
            anyhow::ensure!(self.broken.is_empty(), "the story ends here");
            return self
                .older_save_makes_a_page(&last_file, &other, &texts)
                .await;
        }
        Ok(now)
    }

    /// Holon says why a page below nothing cannot be a line, and changes
    /// nothing.
    async fn refuses_to_untag(&mut self, number: usize, untag: &[(&str, Value)]) -> Result<()> {
        let (files, store) = (self.files()?, self.store().await?);
        let said = match self.op("remove_tag", untag).await {
            Ok(()) => "nothing, the tag is gone".to_string(),
            Err(e) => format!("{e:#}"),
        };
        let words = format!(
            "Part {number} is a page below nothing, and a line needs a page above it; move it below another page first, then use remove_tag to make it a line."
        );
        if !said.contains(&words) {
            self.broken.push(format!("NOT REFUSED, Holon says: {said}"));
        }
        self.app.settle().await;
        tokio::time::sleep(QUIET).await;
        self.same_files(&files, &self.files()?, "the refused remove_tag");
        if store != self.store().await? {
            (self.broken).push("LINES CHANGED by the refused remove_tag".to_string());
        }
        println!("[refused] remove_tag of Part {number}: {said}");
        Ok(())
    }

    /// An editor still has the text of the page's file, and saves it after the
    /// file went. Its page is there again with the lines of that text, and what
    /// the other file shows of it is one copy. The line that the user deleted
    /// may be back: Holon cannot tell that the editor never saw it.
    async fn older_save_makes_a_page(
        &mut self,
        file: &str,
        other: &str,
        texts: &Texts,
    ) -> Result<Files> {
        let path = self.app.org_root().join(file);
        std::fs::create_dir_all(path.parent().expect("a folder"))?;
        self.save(file, &texts.new_page())?;
        self.stops_to_change("an older save").await?;
        let deleted = texts.lines[1].1.clone();
        let [_, held] = self.held().await?;
        let is_back = held.contains(&deleted);
        println!(
            "[older save] {} deleted lines are back: {deleted}",
            usize::from(is_back)
        );
        let mut own = self.new_page_of(file, texts);
        if is_back {
            self.gone.remove(&deleted);
            self.of_lines.push(OfALine {
                kind: FileSyncKind::Overruled,
                headline: format!(
                    "A line of the page “Part {}” was deleted, but a file still has a copy, so it lives on. Values that the file does not show can be missing.",
                    texts.number
                ),
                owed: true,
            });
        } else {
            own.words.retain(|word| *word != deleted);
        }
        let words = own.words.clone();
        let without = texts.old_page(false);
        let with = self.files()?[other].text.clone();
        self.pages.pop();
        self.pages.push(page(other, texts.beside.first(), &without));
        self.pages.push(own);
        let now = self.awake();
        self.shown = Some(Shown {
            old: other.to_string(),
            new: file.to_string(),
            id: format!("block:own-part-{}", texts.number),
            old_text: with,
            old_without: without.clone(),
            only_in_old: None,
            old_word: None,
            each_once: false,
            saved_again: true,
            beside: texts.beside.clone(),
            lines: words,
            came: now,
            waits_since: now,
        });
        self.right("an older save of the file that went").await?;
        self.time_goes_by(2 * WAIT);
        let files = self.right("the wait after the older save").await?;
        for name in [file, other] {
            println!(
                "[older save] {name:?}: {:?}",
                files.get(name).map(|file| &file.text)
            );
        }
        self.shown = None;
        self.save(other, &without)?;
        self.right("the copy left the other file").await
    }

    fn new_page_of(&self, new: &str, texts: &Texts) -> Page {
        let first = texts.lines.first().map(|(_, word)| word);
        page(new, first, &texts.new_page())
    }

    /// Both files show the section from now on.
    async fn page_file_comes(
        &mut self,
        [old, new]: [&String; 2],
        old_text: &str,
        texts: &Texts,
        learns: Learns,
    ) -> Result<()> {
        if learns == Learns::WhileClosed {
            self.stop().await?;
        }
        self.save(new, &texts.new_page())?;
        let mut section = typed(old_text);
        section.retain(|word| !texts.beside.contains(word));
        let waits = texts.lines.is_empty() && !section.is_empty();
        if learns != Learns::WhileItRuns {
            self.app.start_app(true).await?;
        }
        let without = texts.old_page(false);
        self.pages.pop();
        self.pages.push(page(old, texts.beside.first(), &without));
        self.pages.push(self.new_page_of(new, texts));
        let old_word = texts.other_words.as_ref().map(|[word, _]| word.clone());
        self.old_words.extend(old_word.clone());
        let now = self.awake();
        // The page was there already, if its file did not wait.
        let waited = self.asks.take_if(|asks| asks.waits.is_some()).is_some();
        let before = self.shown.take().filter(|_| !waited);
        self.shown = Some(Shown {
            old: old.clone(),
            new: new.clone(),
            id: format!("block:own-part-{}", texts.number),
            old_text: old_text.to_string(),
            old_without: without,
            only_in_old: texts.only_in_old.clone(),
            old_word,
            each_once: learns == Learns::WhileItRuns,
            saved_again: false,
            beside: texts.beside.clone(),
            lines: texts.lines.iter().map(|(_, word)| word.clone()).collect(),
            came: before.map_or(now, |shown| shown.came),
            waits_since: now,
        });
        if waits {
            self.asks = Some(Asks {
                files: vec![new.clone()],
                waits: Some(texts.new_page()),
                keeps: Keeps::Section {
                    number: texts.number,
                },
                words: section,
            });
        }
        self.right("the page's own file came").await?;
        Ok(())
    }

    async fn quit_and_start(&mut self, files: &Files, moment: &str) -> Result<()> {
        let waits = self.asks.as_ref().is_some_and(|asks| asks.waits.is_some());
        let before = self.awake();
        self.stop().await?;
        let took = self.awake() - before;
        println!("[stop] after {moment}, a file waits: {waits}, took {took:?}");
        self.app.start_app(true).await?;
        let now = self.awake();
        let shown = self.shown.as_mut().expect("both files show it");
        shown.waits_since = now;
        let after = format!("the restart after {moment}");
        let now = self.right(&after).await?;
        self.same_files(files, &now, &after);
        Ok(())
    }

    async fn older_text(&mut self, old: &str, texts: &Texts) -> Result<()> {
        let without = texts.old_page(false);
        let at = self.pages.len() - 2;
        self.pages[at] = page(old, texts.beside.first(), &without);
        let mut files = Files::new();
        // While the page's file waits, the old file keeps the text of the first
        // save, so a second one would change nothing.
        let saves: &[&str] = match self.asks {
            Some(_) => &["first"],
            None => &["first", "second"],
        };
        for time in saves {
            self.save(old, &texts.old_page(true))?;
            let now = self.awake();
            let shown = self.shown.as_mut().expect("both files show it");
            shown.old_text = texts.old_page(true);
            shown.old_without.clone_from(&without);
            shown.beside.clone_from(&texts.beside);
            shown.saved_again = true;
            shown.waits_since = now;
            let moment = format!("the {time} save of the older text");
            self.right(&moment).await?;
            self.time_goes_by(2 * WAIT);
            files = self.right(&format!("the wait after {moment}")).await?;
            for (_, word) in &texts.lines {
                let own = self.pages[at + 1].file.clone();
                let times = [&own, &old.to_string()].map(|name| {
                    let words = files.get(name).map(|file| typed(&file.text));
                    words
                        .iter()
                        .flatten()
                        .filter(|there| *there == word)
                        .count()
                });
                println!(
                    "[copies] {word} after the {time} save: page {}, copy {}",
                    times[0], times[1]
                );
            }
            anyhow::ensure!(self.broken.is_empty(), "the story ends here");
        }
        self.quit_and_start(&files, "the older text").await
    }

    async fn late_line(
        &mut self,
        late: Late,
        [old, new]: [&String; 2],
        texts: &mut Texts,
    ) -> Result<()> {
        let older_file = self.files()?[new].text.clone();
        let older = match late.from_memory {
            true => texts.new_page(),
            false => older_file.clone(),
        };
        let word = self.word();
        texts.lines.push((1, word.clone()));
        if late.in_holon {
            let parent = format!("block:own-part-{}", texts.number);
            self.new_line(&parent, &word).await?;
            if let Some(asks) = &mut self.asks {
                asks.words.push(word.clone());
            }
        } else {
            let never_seen = |only: &String| late.from_memory && typed(&older_file).contains(only);
            if let Some(only) = texts.only_in_old.take_if(|only| never_seen(only)) {
                println!("[never seen] {only} was in the page's file");
                self.shown.as_mut().expect("both files show it").only_in_old = None;
                self.gone.insert(only);
            }
            self.save(new, &(older.clone() + headline(1, &word, "").as_str()))?;
            if self.asks.take().is_some() {
                let now = self.awake();
                let shown = self.shown.as_mut().expect("both files show it");
                (shown.came, shown.waits_since) = (now, now);
            }
        }
        let own = self.pages.last_mut().expect("the page");
        own.words.push(word.clone());
        if own.words.len() == 1 {
            own.anchor.clone_from(&word);
        }
        let shown = self.shown.as_mut().expect("both files show it");
        shown.lines.push(word.clone());
        self.right("a line came into the page").await?;

        let moment = match late.older_copy {
            // The line is at home in the old file.
            FileOf::TheOldPage if self.asks.is_some() && late.from_memory => {
                let text = texts.old_page(true).replace(&headline(2, &word, ""), "");
                self.save(old, &text)?;
                self.gone.insert(word.clone());
                self.asks.as_mut().expect("asks").words.pop();
                self.shown.as_mut().expect("both files show it").lines.pop();
                self.pages.last_mut().expect("the page").words.pop();
                "a save of the old file"
            }
            // Neither file has a text without the line that a program could
            // save.
            _ if self.asks.is_some() => {
                self.time_goes_by(2 * WAIT);
                "the wait with the line in the old file"
            }
            FileOf::TheOldPage => {
                let text = texts.old_page(true).replace(&headline(2, &word, ""), "");
                self.save(old, &text)?;
                let now = self.awake();
                let shown = self.shown.as_mut().expect("both files show it");
                shown.old_text = text;
                shown.saved_again = true;
                shown.waits_since = now;
                self.stops_to_change("an older copy of the old file")
                    .await?;
                self.time_goes_by(2 * WAIT);
                "the wait after an older copy of the old file"
            }
            FileOf::TheNewPage if typed(&older).is_empty() => {
                self.save(new, &older)?;
                self.asks = Some(Asks {
                    files: vec![new.clone()],
                    waits: None,
                    keeps: Keeps::LastLine {
                        number: texts.number,
                    },
                    words: vec![word.clone()],
                });
                self.pages.pop();
                self.pages.push(page(new, None, &older));
                self.shown.as_mut().expect("both files show it").lines.pop();
                "an older copy that empties the page's file"
            }
            FileOf::TheNewPage => {
                self.save(new, &older)?;
                self.stops_to_change("an older copy").await?;
                // As for each page: Holon cannot tell that the program never
                // saw it.
                let line = BTreeSet::from([word.clone()]);
                if !self.gone_on_both_sides(&line).await?.is_empty() {
                    self.pages.pop();
                    let first = texts.lines.first().map(|(_, word)| word);
                    self.pages
                        .push(page(new, first.filter(|first| **first != word), &older));
                    let shown = self.shown.as_mut().expect("both files show it");
                    shown.lines.pop();
                }
                "an older copy of the page's file"
            }
        };
        let files = self.right(moment).await?;
        if late.then_restart {
            self.quit_and_start(&files, moment).await?;
        }
        Ok(())
    }
}
