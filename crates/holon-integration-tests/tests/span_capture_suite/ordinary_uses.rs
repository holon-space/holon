//! The ordinary uses of a vault, on the real disk and with the file system and
//! the file watcher of the product: open it, type, and make, rename, move or
//! delete a page or a folder, in Holon and outside, and quit and start.
//!
//! At rest after each step the files and Holon hold the same text, each word
//! that the user typed is in both, no other file was written, and no notice
//! stands.
//!
//! @pbt kind harness
//! @pbt covers ordinary-uses-on-disk — one act of the user at a time reaches
//! the other side, with the Loro store and without it

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use anyhow::Context as _;
use anyhow::Result;
use holon::sync::clock_scheduler::reconcile_clock;
use holon_api::CalendarDate;
use holon_api::ContentType;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::block::Block;
use holon_conditions::ConditionKind;
use holon_conditions::file_sync_notice::FileSyncKind;
use holon_conditions::file_sync_notice::FileSyncNotice;
use holon_core::storage::BlockQuery as _;
use holon_core::storage::BlockSnapshot;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::file_meter::JumpClock;
use holon_integration_tests::test_tracing::SpanCollector;
use holon_integration_tests::test_tracing::attach_scope_to_runtime;
use holon_integration_tests::test_tracing::begin_test_scope;
use holon_loro::share_identity::IdentitySlot;
use holon_loro::shared_tree::SharedTreeId;
use holon_orgmode::org_renderer::OrgRenderer;
use holon_orgmode::parser::parse_org_file;
use proptest::prelude::*;
use proptest::strategy::ValueTree as _;
use proptest::test_runner::Config;
use proptest::test_runner::RngAlgorithm;
use proptest::test_runner::TestRng;
use proptest::test_runner::TestRunner;

mod at_rest;
mod both_sides;
mod lost_records;
mod names;
mod new_title;
mod old_leftovers;
mod old_reader;
mod old_recipes;
mod own_page_file;
mod pairing;
mod program_saves;
mod quit_at_once;
mod share_lost_record;
mod share_mark;

use super::a_page_keeps_its_blocks_and_its_own_lines::exchange;
use super::a_page_keeps_its_blocks_and_its_own_lines::tree_op;

/// A step that is not right after this time is wrong.
const LATE: Duration = Duration::from_secs(12);
/// No file and no line may change in this time after a step.
const QUIET: Duration = Duration::from_millis(1500);
const LONG_REST: Duration = Duration::from_secs(10);
const CASE_HANGS: Duration = Duration::from_secs(100);
const FOLDER: &str = "own-folder";
/// A hidden folder of the vault in which a backup program gives each page file
/// a second name.
const BACKUP: &str = ".backup";
const LAST_PAGE: usize = usize::MAX;

#[derive(Clone, Copy, Debug)]
enum Side {
    Holon,
    /// While Holon runs.
    Outside,
    /// While Holon is closed.
    Closed,
}

/// The numbers choose a page and a line of it.
#[expect(
    clippy::large_enum_variant,
    reason = "Copy, and a case has few of them"
)]
#[derive(Clone, Copy, Debug)]
enum Act {
    Type(usize, usize),
    NewLine(usize),
    MakePage,
    /// At the end of a page, with a line below it.
    Heading(usize),
    /// The heading of [`Act::Heading`] becomes a page: with "Turn into page" in
    /// Holon, with the tag `:Page:` in the file.
    HeadingToPage(usize),
    RenamePage(usize),
    Name(names::NameAct),
    Title(new_title::TitleAct),
    /// Into the folder, or out of it.
    MovePage(usize),
    DeletePage(usize),
    RenameFolder,
    /// A line with the lines below it, to a place in a page.
    MoveLine {
        page: usize,
        line: usize,
        to: usize,
        place: usize,
    },
    /// Git writes the files of another branch, and then these again. Nobody
    /// types meanwhile.
    Switch {
        page: usize,
        /// The page has another file name in the other branch.
        renamed: bool,
        back: Side,
    },
    /// A save of a page that Holon cannot take.
    Refused(Bad, usize, Then),
    /// A file that is not text and has no page yet.
    NewNotText(Then),
    /// While Holon runs, whatever the side of the step.
    ProgramSaves(program_saves::Series),
    /// While Holon runs, whatever the side of the step.
    WritesInSteps(program_saves::InSteps),
    /// A program makes a page out of a section, with the page's own file.
    OwnPageFile(own_page_file::Story),
    /// An agent makes a page a line, then the page's old file goes.
    PageToLine(own_page_file::ToLine),
    /// One line, changed in Holon and outside at once; the side of the step is
    /// the first.
    BothSides(both_sides::Both),
    /// Nobody does anything for a longer time.
    Nothing,
    /// Midnight passes while Holon runs, whatever the side of the step.
    DayEnds,
    /// A copy of Holon's records, for a later [`Act::Lose`].
    KeepCopy,
    /// The files meet other records than the ones Holon had at its quit.
    Lose {
        loss: lost_records::Loss,
        /// The long page is also changed outside, before the next start.
        changed_outside: bool,
    },
}

#[derive(Clone, Copy, Debug)]
enum Bad {
    NotText,
    PriorityTwice,
    /// Good text in a file that Holon has no right to read.
    NoRight,
}

/// What the user does after a save that Holon cannot take.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Then {
    /// Types in another page, and quits and starts.
    GoesOn,
    Corrects,
    GoesOnThenCorrects,
}

#[derive(Clone, Copy, Debug)]
struct Step {
    act: Act,
    side: Side,
    then_restart: bool,
}

fn act() -> impl Strategy<Value = Act> {
    prop_oneof![
        3 => (any::<usize>(), any::<usize>()).prop_map(|(page, line)| Act::Type(page, line)),
        2 => any::<usize>().prop_map(Act::NewLine),
        1 => Just(Act::MakePage),
        1 => any::<usize>().prop_map(Act::RenamePage),
        1 => any::<usize>().prop_map(Act::MovePage),
        1 => any::<usize>().prop_map(Act::DeletePage),
        1 => Just(Act::RenameFolder),
        2 => any::<[usize; 4]>()
            .prop_map(|[page, line, to, place]| Act::MoveLine { page, line, to, place }),
        1 => (any::<usize>(), any::<bool>(), side())
            .prop_map(|(page, renamed, back)| switch(page, renamed, back)),
        1 => (prop_oneof![Just(Bad::NotText), Just(Bad::PriorityTwice)], any::<usize>())
            .prop_map(|(bad, page)| Act::Refused(bad, page, Then::GoesOnThenCorrects)),
        1 => program_saves::series().prop_map(Act::ProgramSaves),
    ]
}

fn side() -> impl Strategy<Value = Side> {
    prop_oneof![Just(Side::Holon), Just(Side::Outside), Just(Side::Closed)]
}

fn step() -> impl Strategy<Value = Step> {
    (act(), side(), any::<bool>()).prop_map(|(act, side, then_restart)| Step {
        act,
        side,
        then_restart,
    })
}

/// A page of `lines` headlines with every kind of text that a line can have.
fn long_page(lines: usize) -> String {
    let mut text = "#+ID: own-long\n".to_string();
    for i in 0..lines {
        let depth = if i % 10 == 0 { "*" } else { "**" };
        let (headline, planning, property, body) = match i % 10 {
            1 => (format!("long{i} with *bold* and /italic/ text"), "", "", ""),
            2 => (format!("long{i} to [[id:own-notes][my notes]]"), "", "", ""),
            3 => (
                format!("long{i} to [[https://example.org][a site]] and on"),
                "",
                "",
                "",
            ),
            4 => (format!("TODO long{i} open"), "", "", ""),
            5 => (format!("DONE [#A] long{i} closed :red:"), "", "", ""),
            6 => (
                format!("TODO long{i} planned"),
                "SCHEDULED: <2026-01-05 Mon>\n",
                "",
                "",
            ),
            7 => (format!("long{i} owned"), "", ":owner: Ada\n", ""),
            8 => (
                format!("long{i} with a body"),
                "",
                "",
                "Two lines below it,\none with ~code~ in it.\n",
            ),
            _ => (format!("long{i} plain"), "", "", ""),
        };
        text.push_str(&format!(
            "{depth} {headline}\n{planning}:PROPERTIES:\n:ID: own-long-{i}\n{property}:END:\n{body}"
        ));
    }
    text
}

/// The pages of [`Vault::open`] without the notes.
fn few_pages(lines: usize) -> [(&'static str, String); 3] {
    [
        ("Folder.org", short_page("folder")),
        ("Folder/Inner page.org", short_page("inner")),
        ("Long page.org", long_page(lines)),
    ]
}

fn short_page(name: &str) -> String {
    let line = |i: usize| format!("* {name}{i} text\n:PROPERTIES:\n:ID: own-{name}-{i}\n:END:\n");
    format!("#+ID: own-{name}\n{}{}", line(0), line(1))
}

#[derive(Clone, Debug)]
struct Page {
    /// The first word of its first line; it says which page a file is.
    anchor: String,
    /// Below the root of the vault.
    file: String,
    /// The words that the user typed into it, in the order of the file.
    words: Vec<String>,
}

impl Page {
    fn dir(&self) -> Option<&str> {
        self.file.rsplit_once('/').map(|(dir, _)| dir)
    }

    fn name(&self) -> &str {
        self.file.rsplit('/').next().expect("a name")
    }
}

#[derive(Clone, Debug, PartialEq)]
struct File {
    text: String,
    written: SystemTime,
}

type Files = BTreeMap<String, File>;

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

/// The user's words of the text: each has a letter part and a number. An id
/// may hold such a word too, and is no text of the user.
fn typed(text: &str) -> Vec<String> {
    let ours = |word: &&str| {
        ["long", "notes", "inner", "folder", "inbox", "word"]
            .iter()
            .any(|kind| {
                word.strip_prefix(kind).is_some_and(|number| {
                    !number.is_empty() && number.chars().all(|c| c.is_ascii_digit())
                })
            })
    };
    text.lines()
        .filter(|line| !line.starts_with(":ID:") && !line.starts_with("#+ID:"))
        .flat_map(words)
        .filter(ours)
        .map(str::to_string)
        .collect()
}

/// The page file that Holon ships.
const SHIPPED: &str = "Journals.org";

/// The file with this text, which nobody has the right to read. It comes into
/// the vault at once, so Holon cannot read it before.
fn lock(root: &std::path::Path, file: &str, text: &str) -> Result<()> {
    let beside = root.with_extension("locked");
    std::fs::write(&beside, text)?;
    std::fs::set_permissions(&beside, std::fs::Permissions::from_mode(0o000))?;
    anyhow::ensure!(std::fs::read(&beside).is_err(), "it can still be read");
    Ok(std::fs::rename(&beside, root.join(file))?)
}

fn unlock(root: &std::path::Path, file: &str, text: &str) -> Result<()> {
    let path = root.join(file);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
    anyhow::ensure!(
        std::fs::read_to_string(&path)? == text,
        "a locked file was written"
    );
    Ok(())
}

/// Where Holon keeps the text of a page whose file went while it was closed.
const KEPT: &str = ".holon/kept/";

/// The number of stars, if the line is a headline.
fn depth(line: &str) -> Option<usize> {
    let stars = line.len() - line.trim_start_matches('*').len();
    (stars > 0 && line[stars..].starts_with(' ')).then_some(stars)
}

/// The text without the headline `nth` and all below it, and these lines.
fn cut(text: &str, nth: usize) -> (String, String) {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let heads: Vec<_> = (0..lines.len())
        .filter_map(|i| Some((i, depth(lines[i])?)))
        .collect();
    let (start, own) = heads[nth];
    let end = heads[nth + 1..].iter().find(|(_, other)| *other <= own);
    let end = end.map_or(lines.len(), |(i, _)| *i);
    let rest = [&lines[..start], &lines[end..]].concat().concat();
    (rest, lines[start..end].concat())
}

/// The text with `piece` in front of its top headline `place`, or at its end.
fn paste(text: &str, piece: &str, place: usize) -> String {
    let up = piece.lines().next().and_then(depth).expect("a headline") - 1;
    let piece = piece.split_inclusive('\n').map(|line| match depth(line) {
        Some(_) => &line[up..],
        None => line,
    });
    let mut lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut tops = (0..lines.len()).filter(|i| depth(lines[*i]) == Some(1));
    let at = tops.nth(place).unwrap_or(lines.len());
    lines.splice(at..at, piece);
    lines.concat()
}

/// The copies that are permitted but not owed. An error when an owed copy is
/// missing, or when a copy is neither owed nor permitted.
fn needless_copies(
    copies: &BTreeMap<String, Vec<String>>,
    owed: &[Vec<String>],
    permitted: &[Vec<String>],
) -> std::result::Result<BTreeSet<String>, String> {
    let (mut owed_left, mut permitted_left) = (owed.to_vec(), permitted.to_vec());
    let take = |left: &mut Vec<Vec<String>>, words: &Vec<String>| {
        let at = left.iter().position(|text| text == words);
        at.map(|at| left.remove(at)).is_some()
    };
    let more: Vec<_> = (copies.iter())
        .filter(|(_, words)| !take(&mut owed_left, words))
        .collect();
    let all_permitted = more
        .iter()
        .all(|(_, words)| take(&mut permitted_left, words));
    if !owed_left.is_empty() || !all_permitted {
        let kept: Vec<_> = copies.values().collect();
        return Err(format!(
            "KEPT COPIES HAVE {kept:?}, not {owed:?}, permitted {permitted:?}"
        ));
    }
    Ok(more.into_iter().map(|(name, _)| name.clone()).collect())
}

#[test]
fn a_copy_is_owed_or_permitted_once() {
    // The copies, the owed texts, the permitted texts; the needless copies.
    #[expect(clippy::type_complexity, reason = "the columns of one table")]
    let rows: [(&[&str], &[&str], &[&str], Option<&[usize]>); 9] = [
        (&[], &[], &["branch"], Some(&[])),
        (&["branch"], &[], &["branch"], Some(&[0])),
        (&["went", "branch"], &["went"], &["branch"], Some(&[1])),
        (&["a", "b"], &[], &["a", "b"], Some(&[0, 1])),
        (&["branch", "branch"], &[], &["branch"], None),
        (&["branch more"], &[], &["branch"], None),
        (&["branch"], &["went"], &["branch"], None),
        (&["other"], &[], &[], None),
        (&[], &["went"], &[], None),
    ];
    for (copies, owed, permitted, needless) in rows {
        let list = |text: &&str| -> Vec<String> { words(text).map(str::to_string).collect() };
        let named: BTreeMap<_, _> = (copies.iter().enumerate())
            .map(|(nth, text)| (nth.to_string(), list(text)))
            .collect();
        let [owed, permitted] = [owed, permitted].map(|texts| texts.iter().map(list).collect());
        let (owed, permitted): (Vec<_>, Vec<_>) = (owed, permitted);
        let found = needless_copies(&named, &owed, &permitted);
        let expected: Option<BTreeSet<String>> =
            needless.map(|all| all.iter().map(usize::to_string).collect());
        assert_eq!(found.clone().ok(), expected, "{copies:?}: {found:?}");
    }
}

/// A copy whose words all stand on pages is no text that went, and one with
/// other words is not in the page. "No page showed when Holon kept it" is about
/// an earlier moment, so the pages of now cannot make it untrue.
fn says_the_truth(notice: &str, copy: &str, all_on_pages: bool) -> bool {
    let went = notice.contains("no page shows") || notice.contains("kind: GoneAtStart");
    let stands = line_of(notice, copy).contains("both changes are in");
    !(went && all_on_pages) && !(stands && !all_on_pages)
}

/// What `notice` says of `copy` itself: it can be about several copies.
fn line_of<'a>(notice: &'a str, copy: &str) -> &'a str {
    let (_, after) = notice.split_once(copy).expect("the notice names the copy");
    after.split('"').next().expect("the rest of its line")
}

/// `notice` is about kept copies, and it says nothing else of the owed `copy`
/// than that no page showed it: the file of its page went. The headline is
/// silent when it is also about a copy that was kept for safety.
fn says_that_its_page_went(notice: &str, copy: &str) -> bool {
    let is_in_a_page = |text: &str| {
        text.contains("both changes are in") || text.contains("the page shows Holon's line")
    };
    let of_copy = line_of(notice, copy);
    let headline = notice.contains("no page showed when Holon kept");
    !is_in_a_page(of_copy) && (headline || notice.contains("both changes are in"))
}

#[test]
fn a_notice_of_an_owed_copy_is_true_or_not() {
    let went = "a text that no page showed when Holon kept it";
    let (own, safe) = ("both changes are in A", "b.org: both changes are in B");
    let rows = [
        (format!(r#""{went}" ["a.org"]"#), true),
        (format!(r#""{went}" ["a.org: {own}"]"#), false),
        (
            format!(r#""{went}" ["a.org: the page shows Holon's line"]"#),
            false,
        ),
        (r#""2 copies of texts" ["a.org"]"#.to_string(), false),
        (format!(r#""2 copies of texts" ["{safe}", "a.org"]"#), true),
        (
            format!(r#""2 copies of texts" ["{safe}", "a.org: {own}"]"#),
            false,
        ),
        (
            format!(r#""Both changes are in the page." ["a.org: {own}"]"#),
            false,
        ),
    ];
    for (notice, truth) in rows {
        assert_eq!(says_that_its_page_went(&notice, "a.org"), truth, "{notice}");
    }
}

/// The notice names a folder that has no file now, and the number of the pages
/// that went out of it. `went` has their files.
fn tells_of_an_emptied_folder(notice: &FileSyncNotice, went: &[String], files: &[&str]) -> bool {
    let folders: BTreeSet<&str> = (went.iter())
        .flat_map(|file| file.match_indices('/').map(|(end, _)| &file[..end]))
        .collect();
    notice.kind == FileSyncKind::FolderEmptied
        && notice.detail.body.is_empty()
        && folders.into_iter().any(|folder| {
            let below = |file: &str| file.starts_with(&format!("{folder}/"));
            let pages = went.iter().filter(|file| below(file)).count();
            let says = format!(
                "No page file is left in {folder}, and {pages} pages went with their files. "
            );
            !files.iter().any(|file| below(file)) && notice.detail.headline.starts_with(&says)
        })
}

#[test]
fn a_notice_of_an_emptied_folder_is_true_or_not() {
    let says = "No page file is left in A, and 1 pages went with their files. If the disk";
    let two = "No page file is left in A, and 2 pages went with their files. If the disk";
    let other = "No page file is left in B, and 1 pages went with their files. If the disk";
    let rows: [(&str, &[&str], &[&str], bool); 8] = [
        (says, &["A/x.org"], &["A.org"], true),
        (two, &["A/x.org", "A/y.org"], &["A.org"], true),
        (says, &["A/x.org"], &["A/y.org"], false),
        (says, &["A/x.org"], &["A/b/y.org"], false),
        (two, &["A/x.org"], &[], false),
        (says, &["A/x.org", "A/y.org"], &[], false),
        (other, &["A/x.org"], &[], false),
        (says, &[], &[], false),
    ];
    for (headline, went, files, is_true) in rows {
        let notice = FileSyncNotice {
            kind: FileSyncKind::FolderEmptied,
            detail: holon_conditions::condition_detail::ConditionDetail {
                headline: headline.to_string(),
                body: vec![],
            },
            question: None,
        };
        let went: Vec<_> = went.iter().map(|file| file.to_string()).collect();
        let found = tells_of_an_emptied_folder(&notice, &went, files);
        assert_eq!(found, is_true, "{headline:?}, {went:?}, {files:?}");
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Told {
    /// The page has its lines of before again.
    LineIsBack,
    /// Holon takes nothing from the file.
    FileIsRefused,
}

/// What the notice says of a page that a move over two pages changed. `faults`
/// judges whether it is true. `back`: the lines that a save lacked and the file
/// has again.
fn told_of_a_move(notice: &FileSyncNotice, was: &Page, moved: &Page, back: usize) -> Option<Told> {
    let (headline, body) = (&notice.detail.headline, &notice.detail.body);
    let title = lost_records::quoted_title(&was.file);
    match notice.kind {
        FileSyncKind::PutBack => {
            let lost_a_word = was.words.iter().any(|word| !moved.words.contains(word));
            // The first line of a body is the number of the lines that it
            // names.
            let only_this_page =
                headline.contains(&title) && body.iter().skip(1).all(|line| line.contains(&title));
            (lost_a_word && only_this_page).then_some(Told::LineIsBack)
        }
        FileSyncKind::Overruled => {
            let lost_a_word = was.words.iter().any(|word| !moved.words.contains(word));
            let lives_on = headline.contains(&title) && headline.contains("it lives on");
            (lost_a_word && lives_on && body.is_empty()).then_some(Told::LineIsBack)
        }
        FileSyncKind::LinesStay => {
            let true_of_them = lost_records::tells_the_lines(notice, &was.file, back);
            (was.words != moved.words && true_of_them).then_some(Told::LineIsBack)
        }
        FileSyncKind::Refused => (was.words != moved.words
            && headline.contains(&format!(" {} ", was.file)))
        .then_some(Told::FileIsRefused),
        _ => None,
    }
}

#[test]
fn a_notice_after_a_move_tells_of_the_page_that_it_names() {
    let page = |words: &[&str]| Page {
        anchor: "a".to_string(),
        file: "My notes.org".to_string(),
        words: words.iter().map(|word| word.to_string()).collect(),
    };
    let back = "You deleted a line of the page “My notes”, or words of it, and the text is back.";
    let other = "You deleted a line of the page “Long page”, or words of it, and the text is back.";
    let refused =
        "Holon cannot read the text of My notes.org as a page, so it takes nothing from it.";
    let refuses_another =
        "Holon cannot read the text of Long page.org as a page, so it takes nothing from it.";
    let (less, more, same): (&[&str], &[&str], &[&str]) = (&["a"], &["a", "b", "c"], &["a", "b"]);
    let lives =
        "A line of the page “My notes” was deleted, but a file still has a copy, so it lives on.";
    let stays = "1 line of the page “My notes” that a save of its file lacked is back.";
    let stays_elsewhere = "1 line of the page “Long page” that a save of its file lacked is back.";
    let two = "2 notices of this kind stand:";
    #[expect(clippy::type_complexity, reason = "the columns of one table")]
    let rows: [(FileSyncKind, &str, &[&str], &[&str], usize, Option<Told>); 20] = [
        (
            FileSyncKind::PutBack,
            back,
            &[],
            less,
            0,
            Some(Told::LineIsBack),
        ),
        (
            FileSyncKind::PutBack,
            back,
            &[two, "a line of the page “My notes”: "],
            less,
            0,
            Some(Told::LineIsBack),
        ),
        (
            FileSyncKind::PutBack,
            back,
            &[two, "a line of the page “Long page”: "],
            less,
            0,
            None,
        ),
        (FileSyncKind::PutBack, back, &[], more, 0, None),
        (FileSyncKind::PutBack, back, &[], same, 0, None),
        (FileSyncKind::PutBack, other, &[], less, 0, None),
        (
            FileSyncKind::Refused,
            refused,
            &["the reason"],
            more,
            0,
            Some(Told::FileIsRefused),
        ),
        (
            FileSyncKind::Refused,
            refused,
            &["the reason"],
            less,
            0,
            Some(Told::FileIsRefused),
        ),
        (
            FileSyncKind::Refused,
            refused,
            &["the reason"],
            same,
            0,
            None,
        ),
        (
            FileSyncKind::Refused,
            refuses_another,
            &["My notes.org"],
            more,
            0,
            None,
        ),
        (
            FileSyncKind::Overruled,
            lives,
            &[],
            less,
            0,
            Some(Told::LineIsBack),
        ),
        (FileSyncKind::Overruled, lives, &[], same, 0, None),
        (FileSyncKind::Overruled, back, &[], less, 0, None),
        (FileSyncKind::KeptCopy, refused, &[], more, 0, None),
        (FileSyncKind::LinesStay, back, &[], less, 1, None),
        (
            FileSyncKind::LinesStay,
            stays,
            &[],
            less,
            1,
            Some(Told::LineIsBack),
        ),
        (FileSyncKind::LinesStay, stays, &[], less, 0, None),
        (FileSyncKind::LinesStay, stays, &[], less, 2, None),
        (FileSyncKind::LinesStay, stays, &[], same, 1, None),
        (FileSyncKind::LinesStay, stays_elsewhere, &[], less, 1, None),
    ];
    for (kind, headline, body, moved, back, told) in rows {
        let notice = FileSyncNotice {
            kind,
            detail: holon_conditions::condition_detail::ConditionDetail {
                headline: headline.to_string(),
                body: body.iter().map(|line| line.to_string()).collect(),
            },
            question: None,
        };
        let found = told_of_a_move(&notice, &page(&["a", "b"]), &page(moved), back);
        assert_eq!(found, told, "{notice:?}, {moved:?}, {back}");
    }
}

struct Vault {
    app: TestEnvironment,
    pages: Vec<Page>,
    gone: BTreeSet<String>,
    /// The words of each page whose file went while Holon was closed.
    went_closed: Vec<Vec<String>>,
    /// The pages whose files went since this start, while Holon ran.
    went_running: Vec<Page>,
    /// The words of each page of a branch that git took out again, and of each
    /// page in the older records that came back. A copy of such a text is not
    /// owed, but one is no fault when a true notice names it.
    may_be_kept: Vec<Vec<String>>,
    /// The words of each page when the copy of the records was made.
    older: Vec<Vec<String>>,
    /// This start found a broken database.
    database_broke: bool,
    /// The file that Holon cannot take now, and the words of its page in Holon.
    refused: Option<(String, Vec<String>)>,
    /// The file that nobody has the right to read now, and its text.
    locked: Option<(String, String)>,
    /// Holon could not read each file when it started, so the page that it
    /// ships is not written before the next start.
    shipped_page_waits: bool,
    /// The file that was changed while Holon got other records;
    /// `lost_records` judges its words, its copies and its notices.
    contested: Option<String>,
    /// The words of the lines that this change took out of the file.
    taken_out: Vec<String>,
    /// This change was made to a vault that was copied without its database.
    copied_and_changed: bool,
    /// The Loro store went, or an older one came back.
    loro_lost: bool,
    /// The title of the folder's page.
    folder: String,
    /// The user put a picture into the folder.
    picture: bool,
    made: usize,
    /// The kept copies that a notice named, for `pairing`.
    told_copies: BTreeSet<String>,
    /// The title in Holon of a page whose file has another name, by the anchor.
    titles: BTreeMap<String, String>,
    broken: Vec<String>,
    idle_steps: usize,
    /// The file of the shared page, and the id of its share.
    share: Option<(String, String)>,
    /// Two files show the lines of one section.
    shown: Option<own_page_file::Shown>,
    /// Holon waits for an answer about an emptied file.
    asks: Option<own_page_file::Asks>,
    of_lines: Vec<own_page_file::OfALine>,
    /// Words of an old section that its page does not have. A copy of them is
    /// not owed.
    old_words: Vec<String>,
    /// The clock of Holon.
    clock: Arc<JumpClock>,
}

impl Vault {
    /// The folder of a closed Holon: vault, database and all other state,
    /// packed with `tar -czf`.
    fn unpack(rt: &Arc<tokio::runtime::Runtime>, loro: bool, packed: &[u8]) -> Result<Self> {
        let app = TestEnvironment::new_on_disk(rt.clone())?;
        app.set_enable_loro(loro);
        let mut tar = std::process::Command::new("tar")
            .args(["-xzf", "-", "-C"])
            .arg(app.temp_path())
            .stdin(std::process::Stdio::piped())
            .spawn()
            .context("start tar")?;
        tar.stdin.take().expect("piped").write_all(packed)?;
        anyhow::ensure!(tar.wait()?.success(), "tar cannot unpack the vault");
        let mut vault = Self::of(app);
        // No word that is in the vault already.
        vault.made = 1000;
        for (file, File { text, .. }) in vault.files()? {
            let words = typed(&text);
            // The journal pages of Holon itself.
            let Some(anchor) = words.first().cloned() else {
                continue;
            };
            vault.pages.push(Page {
                anchor,
                file,
                words,
            });
        }
        Ok(vault)
    }

    fn behind_a_link(self) -> Result<Self> {
        let given = self.app.org_root();
        let real = self.app.temp_path().join("behind the link");
        std::fs::rename(given, &real)?;
        std::os::unix::fs::symlink(&real, given)?;
        Ok(self)
    }

    fn of(mut app: TestEnvironment) -> Self {
        let clock = Arc::new(JumpClock::default());
        app.boot_clock = clock.clone();
        Self {
            app,
            pages: Vec::new(),
            gone: BTreeSet::new(),
            went_closed: Vec::new(),
            went_running: Vec::new(),
            may_be_kept: Vec::new(),
            older: Vec::new(),
            database_broke: false,
            refused: None,
            locked: None,
            shipped_page_waits: false,
            contested: None,
            taken_out: Vec::new(),
            copied_and_changed: false,
            loro_lost: false,
            folder: "Folder".to_string(),
            picture: false,
            made: 0,
            titles: BTreeMap::new(),
            told_copies: BTreeSet::new(),
            broken: Vec::new(),
            idle_steps: 0,
            share: None,
            shown: None,
            asks: None,
            of_lines: Vec::new(),
            old_words: Vec::new(),
            clock,
        }
    }

    async fn open(rt: &Arc<tokio::runtime::Runtime>, loro: bool, lines: usize) -> Result<Self> {
        let [folder, inner, long] = few_pages(lines);
        let notes = ("My notes.org", short_page("notes"));
        Self::with_files(rt, loro, &[folder, inner, long, notes])
    }

    async fn open_tagged(rt: &Arc<tokio::runtime::Runtime>, loro: bool) -> Result<Self> {
        let mut vault = Self::open(rt, loro, 12).await?;
        let word = vault.word();
        let path = vault.app.org_root().join("My notes.org");
        let old = std::fs::read_to_string(&path)?;
        std::fs::write(&path, format!("{old}* Part 1 :Page:\n** {word} new\n"))?;
        vault.pages.push(Page {
            anchor: word.clone(),
            file: "My notes/Part 1.org".to_string(),
            words: vec![word],
        });
        Ok(vault)
    }

    async fn open_ignored(rt: &Arc<tokio::runtime::Runtime>, loro: bool) -> Result<Self> {
        let vault = Self::open(rt, loro, 12).await?;
        let root = vault.app.org_root();
        let (repository, name) = (root.parent(), root.file_name());
        let (repository, name) = (repository.expect("a folder"), name.expect("a name"));
        std::fs::create_dir(repository.join(".git"))?;
        let rule = format!("{}/\n", name.to_string_lossy());
        std::fs::write(repository.join(".gitignore"), rule)?;
        Ok(vault)
    }

    fn with_files(
        rt: &Arc<tokio::runtime::Runtime>,
        loro: bool,
        files: &[(&str, String)],
    ) -> Result<Self> {
        let app = TestEnvironment::new_on_disk(rt.clone())?;
        app.set_enable_loro(loro);
        let mut vault = Self::of(app);
        for (file, text) in files {
            let path = vault.app.org_root().join(file);
            std::fs::create_dir_all(path.parent().expect("a folder"))?;
            std::fs::write(&path, text)?;
            let words = typed(text);
            vault.pages.push(Page {
                anchor: words.first().expect("a first line").clone(),
                file: file.to_string(),
                words,
            });
        }
        Ok(vault)
    }

    fn files(&self) -> Result<Files> {
        let mut files = Files::new();
        let mut dirs = vec![self.app.org_root().to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir)? {
                let path = entry?.path();
                let name = path.strip_prefix(self.app.org_root())?.to_string_lossy();
                if path.is_dir() {
                    if name != BACKUP {
                        dirs.push(path);
                    }
                } else if name.ends_with(".org") {
                    let written = std::fs::metadata(&path)?.modified()?;
                    let locked = self.locked.as_ref().filter(|(locked, _)| *locked == name);
                    if let Some((_, text)) = locked {
                        let text = text.clone();
                        files.insert(name.to_string(), File { text, written });
                        continue;
                    }
                    let text =
                        std::fs::read(&path).with_context(|| format!("the test reads {name}"))?;
                    let text = String::from_utf8_lossy(&text).into_owned();
                    files.insert(name.to_string(), File { text, written });
                }
            }
        }
        Ok(files)
    }

    async fn store(&self) -> Result<BlockSnapshot> {
        let snapshot = self.app.session().block_query().snapshot().await;
        snapshot.map_err(|e| anyhow::anyhow!("read the store: {e}"))
    }

    /// The page in the store that holds the first line of `page`. The line can
    /// stand twice, then the one below the page's title counts. A page without
    /// a line has its title for an anchor.
    fn stored_page(store: &BlockSnapshot, page: &Page) -> Option<Block> {
        let title = page.name().trim_end_matches(".org");
        let lines = store
            .iter_blocks()
            .filter(|block| words(&block.content).any(|word| word == page.anchor));
        let above: Vec<_> = lines
            .filter_map(|line| store.block_by_id(&line.parent_id))
            .collect();
        let own = above.iter().find(|block| block.title() == title);
        if let Some(found) = own.or(above.first()) {
            return Some(found.clone());
        }
        let mut pages = store.iter_blocks().filter(|block| block.is_page());
        pages.find(|block| block.title() == page.anchor).cloned()
    }

    /// The titles of the pages above the page and its own, from the top.
    fn titles(store: &BlockSnapshot, page: &Block) -> Vec<String> {
        let mut titles = vec![page.title()];
        let mut above = page.parent_id.clone();
        while above != EntityUri::no_parent() {
            let Some(parent) = store.block_by_id(&above) else {
                titles.insert(0, format!("<no block {above}>"));
                break;
            };
            titles.insert(0, parent.title());
            above = parent.parent_id;
        }
        titles
    }

    fn lines_below(store: &BlockSnapshot, parent: &EntityUri) -> Vec<Block> {
        let mut lines = Vec::new();
        for child in store.children_ordered(parent) {
            if !child.is_page() {
                let id = child.id.clone();
                lines.push(child);
                lines.extend(Self::lines_below(store, &id));
            }
        }
        lines
    }

    fn word(&mut self) -> String {
        self.made += 1;
        format!("word{}", self.made)
    }

    async fn op(&self, name: &str, params: &[(&str, Value)]) -> Result<()> {
        let params: HashMap<String, Value> = params
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect();
        self.app
            .execute_operation("block", name, params)
            .await
            .with_context(|| format!("Holon refused {name}"))
    }

    /// The user's words in the files, and in the store.
    async fn held(&self) -> Result<[BTreeSet<String>; 2]> {
        let files = self.files()?;
        let store = self.store().await?;
        let in_files = files.values().flat_map(|file| typed(&file.text));
        let in_store = store.iter_blocks().flat_map(|block| typed(&block.content));
        Ok([in_files.collect(), in_store.collect()])
    }

    /// The person who moves a line over the edge of a share in Holon gets an
    /// error that says why, and nothing changes.
    async fn refuses(&mut self, act: Act) -> Result<()> {
        let (files, store) = (self.files()?, self.store().await?);
        let said = match self.act(act, true).await {
            Ok(_) => "nothing, the move is done".to_string(),
            Err(e) => format!("{e:#}"),
        };
        if !said.contains("cross-boundary move of a shared subtree is not supported yet") {
            self.broken.push(format!("NOT REFUSED, Holon says: {said}"));
        }
        self.app.settle().await;
        tokio::time::sleep(QUIET).await;
        self.same_files(&files, &self.files()?, "the refused move");
        if store != self.store().await? {
            (self.broken).push("LINES CHANGED by the refused move".to_string());
        }
        Ok(())
    }

    /// The faults after a move over two pages that Holon may put back or refuse
    /// with a notice. `told` has the notices that said so. `save_lacked`:
    /// another program saved a file without lines of `was`.
    async fn faults_of_a_move(
        &mut self,
        was: &[Page],
        save_lacked: bool,
        told: &mut BTreeSet<String>,
    ) -> Result<Vec<String>> {
        let start = tokio::time::Instant::now();
        loop {
            self.app.settle().await;
            self.refused = None;
            let bus = self.app.injector().expect("Holon runs");
            let bus = bus.resolve::<Arc<holon_conditions::ConditionBus>>();
            let files = self.files()?;
            for condition in bus.current().iter() {
                let ConditionKind::FileSync(notice) = &condition.reason else {
                    continue;
                };
                for (at, was) in was.iter().enumerate() {
                    let moved = &self.pages[at];
                    let is_back = |line: &&str| {
                        let words = typed(line);
                        let mut words = words.iter();
                        words.any(|w| was.words.contains(w) && !moved.words.contains(w))
                    };
                    let back = match files.get(&was.file) {
                        Some(file) if save_lacked => file.text.lines().filter(is_back).count(),
                        _ => 0,
                    };
                    match told_of_a_move(notice, was, moved, back) {
                        Some(Told::LineIsBack) => {
                            self.pages[at].words = was.words.clone();
                            told.insert(format!("NOTICE {condition:?}"));
                        }
                        Some(Told::FileIsRefused) => {
                            self.refused = Some((was.file.clone(), was.words.clone()));
                        }
                        None => {}
                    }
                }
            }
            let faults = self.faults().await?;
            let (excused, faults): (Vec<_>, Vec<_>) =
                (faults.into_iter()).partition(|fault| told.contains(fault));
            if faults.is_empty() || start.elapsed() > LATE {
                println!(
                    "[excused] {}: {excused:#?}, refused: {:?}",
                    excused.len(),
                    self.refused
                );
                return Ok(faults);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn all_there(&mut self, words: &BTreeSet<String>, after: &str) -> Result<()> {
        let [files, store] = self.held().await?;
        let gone = |word: &&String| !files.contains(*word) && !store.contains(*word);
        let gone: Vec<_> = words.iter().filter(gone).collect();
        if !gone.is_empty() {
            self.broken
                .push(format!("WORDS GONE: {gone:?} after {after}"));
        }
        Ok(())
    }

    /// What is wrong now, one line each.
    async fn faults(&self) -> Result<Vec<String>> {
        let no_page_yet = (self.asks.as_ref()).is_some_and(own_page_file::Asks::no_page_yet);
        let Some(shown) = self.shown.as_ref().filter(|_| !no_page_yet) else {
            return self.faults_as(None).await;
        };
        let mut faults = Vec::new();
        for section in shown.may_be(self.awake()) {
            let wrong = self.faults_as(Some(section)).await?;
            if wrong.is_empty() {
                return Ok(wrong);
            }
            let as_section = |fault| format!("{fault} (if {section:?})");
            faults.extend(wrong.into_iter().map(as_section));
        }
        Ok(faults)
    }

    /// `section`: what Holon makes of a section that two files show.
    async fn faults_as(&self, section: Option<own_page_file::Section>) -> Result<Vec<String>> {
        let mut files = self.files()?;
        let mut store = self.store().await?;
        let mut faults = Vec::new();
        let mut pages = self.pages.clone();
        if let Some(asks) = &self.asks {
            (store, faults) = asks.faults(self.shown.as_ref(), &mut files, &mut pages, &store);
        }
        if let (Some(shown), Some(section)) = (&self.shown, section) {
            faults.extend(shown.faults(section, &mut files, &mut pages, &store));
        }
        let files = files;
        let mut in_files: BTreeMap<String, Vec<&String>> = BTreeMap::new();
        let copies = Self::copies(&files);
        for (name, file) in files.iter().filter(|(name, _)| !name.starts_with(KEPT)) {
            for word in typed(&file.text) {
                in_files.entry(word).or_default().push(name);
            }
        }
        let mut in_store: BTreeMap<String, usize> = BTreeMap::new();
        for word in store.iter_blocks().flat_map(|block| typed(&block.content)) {
            *in_store.entry(word).or_default() += 1;
        }
        for (word, times) in &in_store {
            let wanted = pages.iter().flat_map(|page| &page.words);
            if *times > wanted.filter(|w| *w == word).count().max(1) {
                faults.push(format!("{word} IS {times} TIMES IN HOLON"));
            }
        }
        for page in &pages {
            let contested = self.contested.as_ref() == Some(&page.file);
            let not_there = |found: &dyn Fn(&String) -> bool| -> Vec<&String> {
                page.words.iter().filter(|word| !found(word)).collect()
            };
            let in_no_file = not_there(&|word| in_files.contains_key(word));
            if !in_no_file.is_empty() && !contested {
                faults.push(format!("IN NO FILE: {in_no_file:?} of {:?}", page.file));
            }
            let refused = self.refused.as_ref().filter(|(file, _)| *file == page.file);
            if let Some((file, known)) = refused {
                let stored = Self::stored_page(&store, page);
                let lines = stored.map(|stored| Self::lines_below(&store, &stored.id));
                let in_holon: Vec<_> = (lines.iter().flatten())
                    .flat_map(|line| typed(&line.content))
                    .collect();
                if in_holon != *known {
                    faults.push(format!(
                        "HOLON HAS THE WORDS {in_holon:?} of the refused {file:?}, not {known:?}"
                    ));
                }
            }
            let refused = refused.is_some();
            let not_stored = not_there(&|word| refused || contested || in_store.contains_key(word));
            if !not_stored.is_empty() {
                faults.push(format!("NOT IN HOLON: {not_stored:?} of {:?}", page.file));
            }
            let holders: BTreeSet<_> = page
                .words
                .iter()
                .filter_map(|word| in_files.get(word))
                .flatten()
                .collect();
            // After a move that Holon put back a word can belong to two pages.
            let belongs = |name: &String, word: &String| {
                let mut there = pages.iter().filter(|p| p.file == *name);
                there.any(|p| p.words.contains(word))
            };
            let elsewhere = |word: &String| {
                let mut names = in_files.get(word).into_iter().flatten();
                names.any(|name| **name != page.file && !belongs(name, word))
            };
            if page.words.iter().any(elsewhere) {
                faults.push(format!("{:?} IS IN {holders:?}", page.file));
            }
            let stored = Self::stored_page(&store, page);
            if !refused && !contested && !stored.as_ref().is_some_and(Block::is_page) {
                faults.push(format!("NO PAGE IN HOLON: {:?}", page.file));
            }
            let (Some(file), Some(stored), false) = (files.get(&page.file), stored, refused) else {
                continue;
            };
            let place = format!("{}.org", Self::titles(&store, &stored).join("/"));
            if place != self.place(page) {
                faults.push(format!("{:?} IS THE PAGE {place:?} IN HOLON", page.file));
            }
            if typed(&file.text) != page.words && !contested {
                faults.push(format!(
                    "{:?} HAS THE WORDS {:?}, not {:?}",
                    page.file,
                    typed(&file.text),
                    page.words
                ));
            }
            faults.extend(self.differs(page, &file.text, &stored, &store)?);
        }
        for word in &self.gone {
            if let Some(names) = in_files.get(word) {
                faults.push(format!("DELETED {word} IS IN {names:?}"));
            }
            if in_store.contains_key(word) {
                faults.push(format!("DELETED {word} IS IN HOLON"));
            }
        }
        let bus = self.app.injector().expect("Holon runs");
        let bus = bus.resolve::<Arc<holon_conditions::ConditionBus>>();
        let conditions = self.without_expected(bus.current(), &mut faults);
        let named = Self::copies_named(&conditions);
        // `lost_records` judges the copies of a contested page.
        let needless = if self.contested.is_some() {
            copies.keys().cloned().collect()
        } else {
            let of_a_section = copies
                .values()
                .filter(|words| words.iter().any(|word| self.old_words.contains(word)));
            let permitted = [
                self.may_be_kept.clone(),
                of_a_section.cloned().collect::<Vec<_>>(),
            ]
            .concat();
            needless_copies(&copies, &self.went_closed, &permitted).unwrap_or_else(|fault| {
                faults.push(fault);
                BTreeSet::new()
            })
        };
        for name in named.iter().filter(|name| !copies.contains_key(*name)) {
            faults.push(format!("NO COPY {name:?}, but a notice names it"));
        }
        let gone_at_start =
            |condition: &&holon_conditions::Condition| Self::gone_at_start(condition).is_some();
        if conditions.iter().filter(gone_at_start).count() > 1 {
            faults.push("MORE THAN ONE NOTICE of files that went".to_string());
        }
        let of_the_database: Vec<_> = (conditions.iter())
            .filter_map(|condition| match &condition.reason {
                ConditionKind::DatabaseMovedAside { backup, .. } => Some(("moved aside", backup)),
                ConditionKind::DatabaseOwnedStateLost { backup, .. } => Some(("lost", backup)),
                _ => None,
            })
            .collect();
        if self.database_broke {
            let mut kinds: Vec<_> = of_the_database.iter().map(|(kind, _)| *kind).collect();
            kinds.sort();
            let there = |(_, backup): &(&str, &String)| std::path::Path::new(backup).exists();
            if kinds != ["lost", "moved aside"] || !of_the_database.iter().all(there) {
                faults.push(format!(
                    "NOT THE TWO NOTICES of the broken database: {of_the_database:?}"
                ));
            }
        }
        let back = (self.taken_out.iter()).filter(|word| in_files.contains_key(*word));
        let back = back.count();
        let (of_lines, conditions): (Vec<_>, Vec<_>) =
            conditions.into_iter().partition(|condition| {
                let contested = self.contested.as_ref();
                contested.is_some_and(|file| match &condition.reason {
                    ConditionKind::FileSync(notice) => {
                        lost_records::tells_the_lines(notice, file, back)
                    }
                    _ => false,
                })
            });
        if of_lines.len() != usize::from(back > 0) {
            faults.push(format!(
                "NOT ONE NOTICE of the {back} lines that came back: {of_lines:?}"
            ));
        }
        let (lives_on, conditions): (Vec<_>, Vec<_>) =
            conditions.into_iter().partition(|condition| {
                self.loro_lost
                    && matches!(&condition.reason, ConditionKind::FileSync(notice)
                        if lost_records::says_that_lines_live_on(notice, files.keys()))
            });
        if self.loro_lost {
            println!("[LOSTSTORE1987] {} untrue notices", lives_on.len());
        }
        let went_running: Vec<_> = (self.went_running.iter())
            .filter(|went| self.pages.iter().all(|page| page.anchor != went.anchor))
            .map(|went| went.file.clone())
            .collect();
        let names: Vec<_> = files.keys().map(String::as_str).collect();
        let (told, others): (Vec<_>, Vec<_>) = conditions
            .into_iter()
            .filter(|condition| {
                !self.database_broke
                    || !matches!(
                        condition.reason,
                        ConditionKind::DatabaseMovedAside { .. }
                            | ConditionKind::DatabaseOwnedStateLost { .. }
                    )
            })
            .filter(|condition| Self::gone_at_start(condition).is_none())
            .filter(|condition| {
                !matches!(&condition.reason, ConditionKind::FileSync(notice)
                    if tells_of_an_emptied_folder(notice, &went_running, &names))
            })
            .filter(|condition| {
                !self.copied_and_changed
                    || !matches!(&condition.reason, ConditionKind::FileSync(notice)
                        if self.says_a_true_wait(notice, |word| in_files.contains_key(word)))
            })
            .filter(|condition| {
                !self.shipped_page_waits
                    || !matches!(condition.reason, ConditionKind::VaultStartIncomplete { .. })
            })
            // True by design after an edit and a start, and for each share.
            .filter(|condition| {
                !matches!(
                    condition.reason,
                    ConditionKind::UndoHistoryClearedAtBoot { .. }
                        | ConditionKind::OwnerRecoveryCodeNotShown
                        | ConditionKind::BearerTicketEnrollment { .. }
                )
            })
            .map(|condition| format!("{condition:?}"))
            .partition(|notice| {
                let refuses =
                    notice.contains("kind: Refused") || notice.contains("kind: CannotRead");
                let of_refused = self.refused.as_ref();
                of_refused.is_some_and(|(file, _)| refuses && notice.contains(file))
                    || (self.contested.as_ref()).is_some_and(|file| notice.contains(file))
            });
        let all_on_pages =
            |copy: &String| (copies[copy].iter()).all(|word| in_files.contains_key(word));
        let (of_copies, others): (Vec<_>, Vec<_>) = others.into_iter().partition(|notice| {
            let mut about = copies.keys().filter(|copy| notice.contains(*copy));
            notice.contains("kind: KeptCopy")
                && about.clone().next().is_some()
                && about.all(|copy| match needless.contains(copy) {
                    true => says_the_truth(notice, copy, all_on_pages(copy)),
                    false => says_that_its_page_went(notice, copy),
                })
        });
        if self.contested.is_none() {
            for copy in copies.keys() {
                let kept = of_copies.iter().filter(|notice| notice.contains(copy));
                let kept = kept.count();
                // The notice of files that went stands for one start, then the
                // copy has its own.
                let went = match needless.contains(copy) && all_on_pages(copy) {
                    true => 0,
                    false => named.iter().filter(|name| *name == copy).count(),
                };
                if kept + went != 1 {
                    faults.push(format!(
                        "NOT ONE TRUE NOTICE for the copy {copy:?}: {kept} of its own, {went} of files that went"
                    ));
                }
            }
        }
        faults.extend(self.picture_fault()?);
        let others = self.without_waiting_names(others, &mut faults);
        faults.extend(others.iter().map(|notice| format!("NOTICE {notice}")));
        if let (Some(file), [] | [_, _, ..]) = (&self.refused, &told[..]) {
            faults.push(format!("NOT ONE NOTICE for {file:?}: {told:?}"));
        }
        Ok(faults)
    }

    /// The kept copies that this notice names, if it is the one of files that
    /// went while Holon was closed.
    fn gone_at_start(condition: &holon_conditions::Condition) -> Option<&[String]> {
        match &condition.reason {
            ConditionKind::FileSync(notice) if notice.kind == FileSyncKind::GoneAtStart => {
                Some(&notice.detail.body)
            }
            _ => None,
        }
    }

    /// The words of each kept copy.
    fn copies(files: &Files) -> BTreeMap<String, Vec<String>> {
        (files.iter())
            .filter(|(name, _)| name.starts_with(KEPT))
            .map(|(name, file)| (name.clone(), typed(&file.text)))
            .collect()
    }

    fn copies_named(conditions: &[holon_conditions::Condition]) -> Vec<String> {
        let named = conditions.iter().filter_map(Self::gone_at_start);
        named.flatten().cloned().collect()
    }

    /// The first line in which the file and the page in Holon differ, both
    /// written by the one renderer. Blanks at the end of the text of a block
    /// may differ (BLANKEND2245), in a code block they may not.
    fn differs(
        &self,
        page: &Page,
        text: &str,
        stored: &Block,
        store: &BlockSnapshot,
    ) -> Result<Option<String>> {
        let root = self.app.org_root();
        let path = root.join(&page.file);
        let read = parse_org_file(&path, text, &EntityUri::no_parent(), root)?;
        let render = |document: &Block, mut lines: Vec<Block>| -> Result<String> {
            for line in &mut lines {
                if line.content_type == ContentType::Text {
                    let end = line.content.trim_end_matches([' ', '\t']).len();
                    line.content.truncate(end);
                }
            }
            Ok(OrgRenderer::render_document(document, &lines, &path, &document.id)?.text)
        };
        let file = render(&read.document, read.blocks)?;
        let mut holon = render(stored, Self::lines_below(store, &stored.id))?;
        if let Some((_, share)) = self.share.as_ref().filter(|(file, _)| *file == page.file) {
            holon = share_mark::without_share_mark(&holon, share);
        }
        if file == holon {
            return Ok(None);
        }
        let (mut a, mut b) = (file.lines(), holon.lines());
        loop {
            match (a.next(), b.next()) {
                (a, b) if a == b && a.is_some() => {}
                (a, b) => {
                    return Ok(Some(format!(
                        "{:?} DIFFERS: file {a:?}, Holon {b:?}",
                        page.file
                    )));
                }
            }
        }
    }

    /// Wait until the vault is right and stays as it is, and return its files.
    async fn rest(&mut self, after: &str) -> Result<Files> {
        self.give_free_names();
        let start = tokio::time::Instant::now();
        loop {
            self.settle().await;
            let faults = self.faults().await?;
            let files = self.files()?;
            if !faults.is_empty() && start.elapsed() < LATE {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            let still = self.stays(&files).await?;
            if !still && start.elapsed() < LATE {
                continue;
            }
            let wrong = faults
                .into_iter()
                .chain((!still).then(|| "NO REST: files or lines still change".to_string()));
            self.broken
                .extend(wrong.map(|fault| format!("{fault} after {after}")));
            let needless =
                needless_copies(&Self::copies(&files), &self.went_closed, &self.may_be_kept);
            if let (Ok(needless), None) = (needless, &self.contested) {
                println!(
                    "[needless copy] {} after {after}: {needless:?}",
                    needless.len()
                );
            }
            return self.files();
        }
    }

    async fn stays(&self, files: &Files) -> Result<bool> {
        let store = self.store().await?;
        tokio::time::sleep(QUIET).await;
        Ok(*files == self.files()? && store == self.store().await?)
    }

    /// Like [`rest`](Self::rest), after a move whose faults are judged already.
    async fn stops_to_change(&mut self, after: &str) -> Result<()> {
        let start = tokio::time::Instant::now();
        loop {
            self.settle().await;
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

    /// Quit and start. Nothing changed, so Holon writes nothing.
    async fn restart(&mut self, before: &Files, after: &str) -> Result<Files> {
        self.stop().await?;
        self.database_broke = false;
        self.same_files(before, &self.files()?, &format!("{after}, at the stop"));
        self.app.start_app(true).await?;
        let files = self.rest(&format!("{after}, restart")).await?;
        self.same_files(before, &files, &format!("{after}, at the start"));
        Ok(files)
    }

    fn same_files(&mut self, before: &Files, now: &Files, after: &str) {
        let names: BTreeSet<_> = before.keys().chain(now.keys()).collect();
        for name in names {
            let what = match (before.get(name), now.get(name)) {
                (Some(old), Some(new)) if old.text != new.text => "TEXT CHANGED",
                (Some(old), Some(new)) if old.written != new.written => "WRITTEN AGAIN",
                (Some(_), Some(_)) => continue,
                // `faults` judges the kept copies.
                (None, _) if name.starts_with(KEPT) => continue,
                (None, _) => "NEW FILE",
                (_, None) => "FILE GONE",
            };
            self.broken.push(format!("{what}: {name:?} after {after}"));
        }
    }

    /// The act, and which page it touches. `None`: there is nothing to do it
    /// to.
    async fn act(&mut self, act: Act, in_holon: bool) -> Result<Option<Vec<usize>>> {
        let count = self.pages.len();
        // The folder's page itself is only renamed, by its own act.
        let own = |nth: usize| match nth {
            LAST_PAGE => count - 1,
            _ => 1 + nth % (count - 1),
        };
        if count == 1 && !matches!(act, Act::MakePage | Act::RenameFolder) {
            return Ok(None);
        }
        let text = |s: &str| Value::String(s.to_string());
        let root = self.app.org_root().to_path_buf();
        let store = match in_holon {
            true => Some(self.store().await?),
            false => None,
        };
        let page_id = |page: &Page| -> Result<String> {
            let store = store.as_ref().expect("an act in Holon");
            let stored = Self::stored_page(store, page);
            Ok(stored
                .with_context(|| format!("Holon has no page {:?}", page.file))?
                .id
                .to_string())
        };
        let rename = |from: &str, to: &str| -> Result<()> {
            let to = root.join(to);
            std::fs::create_dir_all(to.parent().expect("a folder"))?;
            std::fs::rename(root.join(from), to).with_context(|| format!("rename {from}"))
        };
        match act {
            Act::Type(nth, line) => {
                let at = own(nth);
                let word = self.word();
                let page = self.pages[at].clone();
                if let Some(store) = &store {
                    let page = Self::stored_page(store, &page).context("no such page")?;
                    let mut lines = Self::lines_below(store, &page.id);
                    lines.retain(|line| !typed(&line.content).is_empty());
                    let line = &lines[line % lines.len()];
                    let last = typed(&line.content).pop().expect("a typed word");
                    let words = &mut self.pages[at].words;
                    let place = words.iter().position(|word| *word == last);
                    words.insert(place.expect("a word of the page") + 1, word.clone());
                    self.op(
                        "set_field",
                        &[
                            ("id", text(line.id.as_str())),
                            ("field", text("content")),
                            ("value", text(&format!("{} {word}", line.content))),
                        ],
                    )
                    .await?;
                } else {
                    let path = root.join(&page.file);
                    let old = std::fs::read_to_string(&path)?;
                    let anchors: Vec<_> = old
                        .lines()
                        .filter(|line| depth(line).is_some())
                        .filter_map(|line| typed(line).into_iter().next())
                        .collect();
                    let anchor = &anchors[line % anchors.len()];
                    let new = old.replacen(&format!("{anchor} "), &format!("{anchor} {word} "), 1);
                    std::fs::write(&path, &new)?;
                    self.pages[at].words = typed(&new);
                }
                Ok(Some(vec![at]))
            }
            Act::NewLine(nth) => {
                let at = own(nth);
                let word = self.word();
                let page = &self.pages[at];
                if in_holon {
                    let parent = page_id(page)?;
                    self.new_line(&parent, &word).await?;
                } else {
                    let path = root.join(&page.file);
                    let old = std::fs::read_to_string(&path)?;
                    std::fs::write(&path, format!("{old}* {word} new\n"))?;
                }
                self.pages[at].words.push(word);
                Ok(Some(vec![at]))
            }
            Act::Heading(nth) => {
                let at = own(nth);
                let word = self.word();
                let title = format!("Part {}", self.made);
                let page = &self.pages[at];
                if in_holon {
                    let id = format!("block:own-part-{}", self.made);
                    self.op(
                        "create",
                        &[
                            ("id", text(&id)),
                            ("parent_id", text(&page_id(page)?)),
                            ("content", text(&title)),
                            ("content_type", text("text")),
                        ],
                    )
                    .await?;
                    self.new_line(&id, &word).await?;
                } else {
                    let path = root.join(&page.file);
                    let old = std::fs::read_to_string(&path)?;
                    std::fs::write(&path, format!("{old}* {title}\n** {word} new\n"))?;
                }
                self.pages[at].words.push(word);
                Ok(Some(vec![at]))
            }
            Act::HeadingToPage(nth) => {
                let at = own(nth);
                let path = root.join(&self.pages[at].file);
                let old = std::fs::read_to_string(&path)?;
                let mut headings = old.lines().filter(|line| line.starts_with("* Part "));
                let heading = headings.next().context("no heading to make a page of")?;
                let word = self.pages[at].words.pop().expect("the line below it");
                if let Some(store) = &store {
                    let mut lines = store.iter_blocks();
                    let line = lines.find(|line| words(&line.content).any(|w| w == word));
                    let id = &line
                        .context("Holon has no line below the heading")?
                        .parent_id;
                    self.op("convert_block_to_page", &[("target", text(id.as_str()))])
                        .await?;
                } else {
                    let tagged = format!("{heading} :Page:\n");
                    std::fs::write(&path, old.replacen(&format!("{heading}\n"), &tagged, 1))?;
                }
                let above = self.pages[at].file.trim_end_matches(".org");
                self.pages.push(Page {
                    anchor: word.clone(),
                    file: format!("{above}/{}.org", heading.trim_start_matches("* ")),
                    words: vec![word],
                });
                Ok(Some(vec![at, count]))
            }
            Act::MakePage => {
                let word = self.word();
                let title = format!("Made {}", self.made);
                if in_holon {
                    let id = format!("block:own-made-{}", self.made);
                    self.op(
                        "create",
                        &[
                            ("id", text(&id)),
                            ("parent_id", text(EntityUri::no_parent().as_str())),
                            ("content", text(&title)),
                            ("tags", Value::Array(vec![text("Page")])),
                        ],
                    )
                    .await?;
                    self.new_line(&id, &word).await?;
                } else {
                    let path = root.join(format!("{title}.org"));
                    std::fs::write(path, format!("* {word} new\n"))?;
                }
                self.pages.push(Page {
                    anchor: word.clone(),
                    file: format!("{title}.org"),
                    words: vec![word],
                });
                Ok(Some(vec![count]))
            }
            Act::Name(act) => self.name(act, in_holon).await,
            Act::Title(act) => self.new_title(act).await,
            Act::RenamePage(nth) => {
                let at = own(nth);
                self.titles.remove(&self.pages[at].anchor);
                self.made += 1;
                let title = format!("Renamed {}", self.made);
                let page = self.pages[at].clone();
                let to = match page.dir() {
                    Some(dir) => format!("{dir}/{title}.org"),
                    None => format!("{title}.org"),
                };
                if in_holon {
                    self.set_title(&page_id(&page)?, &title).await?;
                } else {
                    rename(&page.file, &to)?;
                }
                self.pages[at].file = to;
                Ok(Some(vec![at]))
            }
            Act::MovePage(nth) => {
                let at = own(nth);
                let page = self.pages[at].clone();
                // Holon refuses to take a page out of its parent page.
                if in_holon && page.dir().is_some() {
                    return Ok(None);
                }
                let (parent, to) = match page.dir() {
                    Some(_) => (EntityUri::no_parent(), page.name().to_string()),
                    None => (
                        EntityUri::block(FOLDER),
                        format!("{}/{}", self.folder, page.name()),
                    ),
                };
                if in_holon {
                    let params = [
                        ("id", text(&page_id(&page)?)),
                        ("parent_id", text(parent.as_str())),
                    ];
                    self.op("move_block", &params).await?;
                } else {
                    rename(&page.file, &to)?;
                }
                self.pages[at].file = to;
                Ok(Some(vec![at]))
            }
            Act::DeletePage(nth) => {
                let at = own(nth);
                if in_holon {
                    let id = page_id(&self.pages[at])?;
                    self.op("delete_subtree", &[("id", text(&id))]).await?;
                } else {
                    std::fs::remove_file(root.join(&self.pages[at].file))?;
                }
                let page = self.pages.remove(at);
                self.gone.extend(page.words);
                Ok(Some(Vec::new()))
            }
            Act::RenameFolder => {
                let old = self.folder.clone();
                if !root.join(&old).is_dir() {
                    return Ok(None);
                }
                self.made += 1;
                let new = format!("Binder {}", self.made);
                if in_holon {
                    self.set_title(&format!("block:{FOLDER}"), &new).await?;
                    self.folder.clone_from(&new);
                    self.pages[0].file = format!("{new}.org");
                } else {
                    rename(&old, &new)?;
                }
                for page in &mut self.pages {
                    if let Some(below) = page.file.strip_prefix(&format!("{old}/")) {
                        page.file = format!("{new}/{below}");
                    }
                }
                Ok(Some(vec![0]))
            }
            Act::MoveLine {
                page,
                line,
                to,
                place,
            } => {
                let (from, to) = (own(page), own(to));
                let text_of = |at: usize| std::fs::read_to_string(root.join(&self.pages[at].file));
                let old = text_of(from)?;
                let heads = old.lines().filter(|line| depth(line).is_some()).count();
                // The anchor stays, it says which page the file is.
                if heads == 1 {
                    return Ok(None);
                }
                let line = 1 + line % (heads - 1);
                let (rest, piece) = cut(&old, line);
                if typed(&piece).contains(&self.pages[from].anchor) {
                    return Ok(None);
                }
                let target = if from == to {
                    rest.clone()
                } else {
                    text_of(to)?
                };
                let tops = target.lines().filter(|line| depth(line) == Some(1)).count();
                let place = place % (tops + 1);
                let new = paste(&target, &piece, place);
                if from == to && new == old {
                    return Ok(None);
                }
                if let Some(store) = &store {
                    let stored = |at: usize| Self::stored_page(store, &self.pages[at]);
                    let source = stored(from).context("no such page")?;
                    let line = Self::lines_below(store, &source.id).swap_remove(line);
                    let parent = stored(to).context("no such page")?;
                    let siblings = store.children_ordered(&parent.id);
                    let mut siblings = siblings
                        .iter()
                        .filter(|other| !other.is_page() && other.id != line.id);
                    let mut params = vec![
                        ("id", text(line.id.as_str())),
                        ("parent_id", text(parent.id.as_str())),
                    ];
                    if place > 0 {
                        let after = siblings.nth(place - 1).context("no such place")?;
                        params.push(("after_block_id", text(after.id.as_str())));
                    }
                    self.op("move_block", &params).await?;
                } else {
                    if from != to {
                        std::fs::write(root.join(&self.pages[from].file), &rest)?;
                    }
                    std::fs::write(root.join(&self.pages[to].file), &new)?;
                }
                self.pages[from].words = typed(&rest);
                self.pages[to].words = typed(&new);
                Ok(Some(vec![from, to]))
            }
            Act::Switch { .. }
            | Act::Refused(..)
            | Act::NewNotText(_)
            | Act::ProgramSaves(_)
            | Act::WritesInSteps(_)
            | Act::OwnPageFile(_)
            | Act::PageToLine(_)
            | Act::BothSides(_)
            | Act::Nothing
            | Act::DayEnds
            | Act::KeepCopy
            | Act::Lose { .. } => {
                unreachable!("these are no single act")
            }
        }
    }

    /// Change the files, while Holon runs or while it is closed.
    async fn outside(
        &mut self,
        side: Side,
        change: impl FnOnce(&std::path::Path) -> Result<()>,
    ) -> Result<()> {
        let closed = matches!(side, Side::Closed);
        if closed {
            self.stop().await?;
        }
        change(self.app.org_root())?;
        if closed {
            self.app.start_app(true).await?;
        }
        Ok(())
    }

    /// The other branch has a word more in one page, does not have another
    /// page, and has one of its own.
    async fn switch(
        &mut self,
        nth: usize,
        renamed: bool,
        [side, back]: [Side; 2],
        before: Files,
    ) -> Result<Files> {
        let count = self.pages.len();
        if count < 3 {
            self.idle_steps += 1;
            return Ok(before);
        }
        let (changed, absent) = (1 + nth % (count - 1), 1 + (nth + 1) % (count - 1));
        let (pages, gone) = (self.pages.clone(), self.gone.clone());
        let (more, own) = (self.word(), self.word());
        let branch = format!("Branch {}.org", self.made);
        let anchor = self.pages[changed].anchor.clone();
        let old = &before[&self.pages[changed].file].text;
        let new = old.replacen(&format!("{anchor} "), &format!("{anchor} {more} "), 1);
        self.pages[changed].words = typed(&new);
        let own_text = format!(
            "#+ID: own-branch-{own}\n* {own} new\n:PROPERTIES:\n:ID: own-line-{own}\n:END:\n"
        );
        self.pages.push(Page {
            anchor: own.clone(),
            file: branch.clone(),
            words: vec![own.clone()],
        });
        let mine = self.pages[changed].file.clone();
        if renamed {
            let other = format!("Other name {}.org", self.made);
            self.pages[changed].file = match self.pages[changed].dir() {
                Some(dir) => format!("{dir}/{other}"),
                None => other,
            };
        }
        let theirs = self.pages[changed].file.clone();
        let branch_text = self.pages[changed].words.clone();
        let absent = self.pages.remove(absent);
        match side {
            Side::Closed => self.went_closed.push(absent.words.clone()),
            Side::Holon | Side::Outside => self.went_running.push(absent.clone()),
        }
        self.gone.extend(absent.words);
        // Git takes a file away before it writes the new one.
        let replace = |root: &std::path::Path, from: &str, to: &str, text: &str| -> Result<()> {
            std::fs::remove_file(root.join(from))?;
            Ok(std::fs::write(root.join(to), text)?)
        };
        self.outside(side, |root| {
            std::fs::remove_file(root.join(&absent.file))?;
            replace(root, &mine, &theirs, &new)?;
            Ok(std::fs::write(root.join(&branch), &own_text)?)
        })
        .await?;
        let there = self.files()?;
        let files = self.rest("a git switch").await?;
        self.same_files(&there, &files, "a git switch");

        (self.pages, self.gone) = (pages, gone);
        if let Side::Closed = back {
            self.went_closed.push(vec![own.clone()]);
        }
        self.may_be_kept.push(branch_text);
        self.gone.extend([more, own]);
        self.outside(back, |root| {
            std::fs::remove_file(root.join(&branch))?;
            replace(root, &theirs, &mine, &before[&mine].text)?;
            Ok(std::fs::write(
                root.join(&absent.file),
                &before[&absent.file].text,
            )?)
        })
        .await?;
        let back = self.files()?;
        let files = self.rest("the git switch back").await?;
        self.same_files(&back, &files, "the git switch back");
        Ok(files)
    }

    async fn nothing(&mut self, before: Files) -> Result<Files> {
        let store = self.store().await?;
        let spans = SpanCollector::global();
        let calls = self.app.file_calls.take();
        for port in ["list ", "view "] {
            anyhow::ensure!(
                calls.iter().any(|call| call.starts_with(port)),
                "the meter saw no {port}at a port of the file sync"
            );
        }
        anyhow::ensure!(
            spans.snapshot().sql_total() > 0,
            "the meter of the statements sees nothing"
        );
        spans.reset();
        tokio::time::sleep(LONG_REST).await;
        let calls = self.app.file_calls.take();
        if !calls.is_empty() {
            let some = &calls[..calls.len().min(8)];
            self.broken.push(format!(
                "WORK AT REST: {} calls at the ports: {some:?}",
                calls.len()
            ));
        }
        let sql = spans.snapshot();
        let statements = sql.sql_total();
        if statements > 0 {
            self.broken.push(format!(
                "WORK AT REST: {statements} statements at the store: {:?}",
                spans.sql_breakdown()
            ));
        }
        if store != self.store().await? {
            self.broken.push("LINES CHANGED at rest".to_string());
        }
        let files = self.files()?;
        self.same_files(&before, &files, "a long rest");
        Ok(files)
    }

    /// Holon makes the journal file of the new day, and writes no other one.
    async fn day_ends(&mut self, before: &Files) -> Result<Files> {
        let half_a_day = Duration::from_secs(12 * 60 * 60);
        let half_a_day = i64::try_from(half_a_day.as_millis())?;
        self.clock.awake.advance(half_a_day);
        let engine = self.app.engine();
        reconcile_clock(engine.db_handle(), self.clock.as_ref()).await?;
        let day = CalendarDate::from_clock(self.clock.as_ref()).ymd();
        let journal = format!("Journals/{day}.org");
        let start = tokio::time::Instant::now();
        while !self.files()?.contains_key(&journal) && start.elapsed() < LATE {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let files = self.rest("the end of the day").await?;
        let mut others = files.clone();
        if others.remove(&journal).is_none() {
            self.broken
                .push(format!("NO FILE {journal:?} after the end of the day"));
        }
        self.same_files(before, &others, "the end of the day");
        Ok(files)
    }

    async fn refused(
        &mut self,
        (bad, then): (Bad, Then),
        nth: Option<usize>,
        side: Side,
        before: Files,
    ) -> Result<Files> {
        let count = self.pages.len();
        if count < 3 {
            self.idle_steps += 1;
            return Ok(before);
        }
        let word = self.word();
        let at = nth.map_or(count, |nth| 1 + nth % (count - 1));
        if at == count {
            self.pages.push(Page {
                anchor: word.clone(),
                file: format!("New {}.org", self.made),
                words: Vec::new(),
            });
        }
        let file = self.pages[at].file.clone();
        let old = before.get(&file).map_or("", |file| &file.text);
        let line = |cookie: &str, drawer: &str| {
            format!(
                "{old}* {cookie}{word} new\n:PROPERTIES:\n:ID: own-line-{word}\n{drawer}:END:\n"
            )
        };
        let good = line("", "");
        let saved = match bad {
            Bad::NotText => [good.as_bytes(), b"\xff\n"].concat(),
            Bad::PriorityTwice => line("[#A] ", ":priority: B\n").into_bytes(),
            Bad::NoRight => good.clone().into_bytes(),
        };
        self.refused = Some((file.clone(), self.pages[at].words.clone()));
        self.pages[at].words.push(word);
        let known = self.pages_in_holon().await?;
        if let Bad::NoRight = bad {
            self.locked = Some((file.clone(), good.clone()));
        }
        self.outside(side, |root| match bad {
            Bad::NoRight => lock(root, &file, &good),
            _ => Ok(std::fs::write(root.join(&file), &saved)?),
        })
        .await?;
        let there = self.files()?;
        let mut files = self.rest("a save that Holon cannot take").await?;
        if at == count {
            self.no_page_more(&known, "the save").await?;
        }
        self.same_files(&there, &files, "a save that Holon cannot take");
        self.show_refusal(&file, "the save");
        if then != Then::Corrects {
            for side in [Side::Holon, Side::Outside] {
                let step = Step {
                    act: Act::Type(nth.map_or(0, |nth| nth + 1), 0),
                    side,
                    then_restart: matches!(side, Side::Outside),
                };
                files = self.one_act(step, files).await?;
            }
            self.show_refusal(&file, "a restart");
            if at == count {
                self.no_page_more(&known, "a restart").await?;
            }
        }
        if then == Then::GoesOn {
            return Ok(files);
        }
        self.refused = None;
        self.outside(side, |root| match bad {
            Bad::NoRight => unlock(root, &file, &good),
            _ => Ok(std::fs::write(root.join(&file), &good)?),
        })
        .await?;
        self.locked = None;
        let files = self.rest("the correction of the refused file").await?;
        let more = self.pages_in_holon().await?.len() - known.len();
        anyhow::ensure!(
            more == usize::from(at == count),
            "{more} pages more in Holon after the correction of {file:?}"
        );
        Ok(files)
    }

    /// Nobody has the right to read the notes at the first start of the vault.
    async fn first_start_with_a_locked_file(&mut self, loro: bool) -> Result<()> {
        let page = self.pages.last().expect("the notes");
        let (file, words) = (page.file.clone(), page.words.clone());
        let path = self.app.org_root().join(&file);
        let text = std::fs::read_to_string(&path)?;
        lock(self.app.org_root(), &file, &text)?;
        self.locked = Some((file.clone(), text.clone()));
        self.refused = Some((file.clone(), Vec::new()));
        self.shipped_page_waits = true;
        self.app.start_app(true).await?;
        let mut files = self.rest("the first start with a locked file").await?;
        self.show_refusal(&file, "the first start");
        self.shipped_page_waits_and_is_told(loro, &file, &files, "the first start");
        files = self.restart(&files, "the locked file").await?;
        self.shipped_page_waits_and_is_told(loro, &file, &files, "a restart");
        for side in [Side::Holon, Side::Outside] {
            let step = Step {
                act: Act::Type(1, 0),
                side,
                then_restart: false,
            };
            files = self.one_act(step, files).await?;
        }
        self.refused = None;
        unlock(self.app.org_root(), &file, &text)?;
        self.locked = None;
        files = self.rest("the right to read the file").await?;
        let all: BTreeSet<_> = words.into_iter().collect();
        self.all_there(&all, "the right to read the file").await?;
        self.shipped_page_waits_and_is_told(loro, &file, &files, "the right to read the file");
        self.stop().await?;
        self.same_files(
            &files,
            &self.files()?,
            "the right to read the file, at the stop",
        );
        self.shipped_page_waits = false;
        self.app.start_app(true).await?;
        let now = self.rest("the start that reads each file").await?;
        match now.get(SHIPPED) {
            Some(shipped) => {
                files
                    .entry(SHIPPED.to_string())
                    .or_insert_with(|| shipped.clone());
            }
            None => self
                .broken
                .push(format!("NO {SHIPPED:?} although Holon can read each file")),
        }
        self.same_files(&files, &now, "the start that reads each file");
        self.restart(&now, "the page that Holon ships").await?;
        self.stop().await
    }

    /// The page that Holon ships is not written while a file cannot be read,
    /// and a notice says so. Without Loro the file sync writes it from the
    /// store.
    fn shipped_page_waits_and_is_told(
        &mut self,
        loro: bool,
        unread: &str,
        files: &Files,
        after: &str,
    ) {
        let there = files.contains_key(SHIPPED);
        let bus = self.app.injector().expect("Holon runs");
        let bus = bus.resolve::<Arc<holon_conditions::ConditionBus>>();
        let current = bus.current();
        let told = |condition: &holon_conditions::Condition| {
            matches!(&condition.reason, ConditionKind::VaultStartIncomplete { cause, .. }
                if cause.contains(&format!("did not write its default page {SHIPPED}"))
                    && cause.contains(unread))
        };
        let told = current.iter().any(told);
        println!("[refusal] {SHIPPED:?} after {after}: there {there}, a notice {told}");
        if (there && loro) || (!there && !told) {
            let fault = format!("{SHIPPED:?} there {there}, a notice {told}, after {after}");
            self.broken.push(fault);
        }
    }

    /// The id and the title of each page in Holon.
    async fn pages_in_holon(&self) -> Result<BTreeMap<EntityUri, String>> {
        let store = self.store().await?;
        let pages = store.iter_blocks().filter(|block| block.is_page());
        Ok(pages.map(|page| (page.id.clone(), page.title())).collect())
    }

    /// Holon makes no page, not even an empty one, for a new file that it
    /// cannot read.
    async fn no_page_more(
        &mut self,
        known: &BTreeMap<EntityUri, String>,
        after: &str,
    ) -> Result<()> {
        let mut now = self.pages_in_holon().await?;
        now.retain(|id, _| !known.contains_key(id));
        if !now.is_empty() {
            self.broken.push(format!(
                "A PAGE FOR AN UNREADABLE FILE: {now:?} after {after}"
            ));
        }
        Ok(())
    }

    fn show_refusal(&self, file: &str, after: &str) -> Vec<FileSyncKind> {
        let bus = self.app.injector().expect("Holon runs");
        let bus = bus.resolve::<Arc<holon_conditions::ConditionBus>>();
        let kinds: Vec<_> = (bus.current().iter())
            .filter(|condition| format!("{condition:?}").contains(file))
            .filter_map(|condition| match &condition.reason {
                ConditionKind::FileSync(notice) => Some(notice.kind),
                _ => None,
            })
            .collect();
        println!("[refusal] {file:?} after {after}: {kinds:?}");
        kinds
    }

    async fn new_line(&self, parent: &str, word: &str) -> Result<()> {
        let text = |s: &str| Value::String(s.to_string());
        self.op(
            "create",
            &[
                ("id", text(&format!("block:own-new-{word}"))),
                ("parent_id", text(parent)),
                ("content", text(&format!("{word} new"))),
                ("content_type", text("text")),
            ],
        )
        .await
    }

    async fn set_title(&self, id: &str, title: &str) -> Result<()> {
        let text = |s: &str| Value::String(s.to_string());
        let params = [
            ("id", text(id)),
            ("field", text("content")),
            ("value", text(title)),
        ];
        self.op("set_field", &params).await
    }

    /// Every file that the act does not touch is as it was, below its new name
    /// if its folder has one. A page in which the user typed keeps its other
    /// lines; its file is what the user saved, unless a line needs an id.
    fn others_are_untouched(
        &mut self,
        step: Step,
        touched: &[usize],
        (pages, before): (&[Page], &Files),
        saved: Option<&Files>,
        now: &Files,
        after: &str,
    ) {
        let mut wrong = Vec::new();
        let known: BTreeSet<_> = pages.iter().chain(&self.pages).map(|p| &p.file).collect();
        for name in now.keys().filter(|name| !known.contains(name)) {
            if !before.contains_key(name) && !name.starts_with(KEPT) {
                wrong.push(format!("NEW FILE: {name:?}"));
            }
        }
        for (name, old) in before.iter().filter(|(name, _)| !known.contains(name)) {
            if now.get(name) != Some(old) {
                wrong.push(format!("ANOTHER FILE CHANGED: {name:?}"));
            }
        }
        for (at, page) in self.pages.iter().enumerate() {
            let old = pages.iter().find(|p| p.anchor == page.anchor);
            let old = old.and_then(|p| before.get(&p.file));
            let (Some(old), Some(new)) = (old, now.get(&page.file)) else {
                continue; // Made by this step, or `faults` said it.
            };
            if !touched.contains(&at) {
                if old.text != new.text {
                    wrong.push(format!("ANOTHER PAGE CHANGED: {:?}", page.file));
                } else if old.written != new.written && !matches!(step.act, Act::RenameFolder) {
                    wrong.push(format!("WRITTEN AGAIN: {:?}", page.file));
                }
            } else if matches!(step.act, Act::Type(..) | Act::NewLine(_)) {
                let lines =
                    |text: &str| -> BTreeSet<String> { text.lines().map(str::to_string).collect() };
                let (then, here) = (lines(&old.text), lines(&new.text));
                let lost: Vec<_> = then.difference(&here).collect();
                if lost.len() > usize::from(matches!(step.act, Act::Type(..))) {
                    wrong.push(format!("OTHER LINES CHANGED: {lost:?}"));
                }
                let saved = saved.and_then(|files| files.get(&page.file));
                if matches!(step.act, Act::Type(..)) && saved.is_some_and(|file| file != new) {
                    wrong.push(format!("THE USER'S FILE WRITTEN: {:?}", page.file));
                }
            }
        }
        if let Act::MoveLine { .. } = step.act {
            // The stars of a line change with its place.
            let lines = |files: &Files| -> Vec<String> {
                let of_page = |at: &usize| files.get(&self.pages[*at].file);
                let touched: BTreeSet<_> = touched.iter().collect();
                let texts = touched.into_iter().filter_map(of_page);
                let mut lines: Vec<_> = texts
                    .flat_map(|file| file.text.lines())
                    .map(|line| line.trim_start_matches('*').trim().to_string())
                    .filter(|line| !line.is_empty())
                    .collect();
                lines.sort();
                lines
            };
            if lines(before) != lines(now) {
                wrong.push("THE MOVED LINES CHANGED".to_string());
            }
        }
        self.broken
            .extend(wrong.into_iter().map(|w| format!("{w} after {after}")));
    }

    async fn step(&mut self, step: Step, before: Files) -> Result<Files> {
        let files = match step.act {
            Act::Switch {
                page,
                renamed,
                back,
            } => {
                let sides = [step.side, back];
                self.switch(page, renamed, sides, before).await?
            }
            Act::Refused(bad, nth, then) => {
                self.refused((bad, then), Some(nth), step.side, before)
                    .await?
            }
            Act::NewNotText(then) => {
                self.refused((Bad::NotText, then), None, step.side, before)
                    .await?
            }
            Act::ProgramSaves(series) => self.program_saves(series, before).await?,
            Act::WritesInSteps(act) => self.writes_in_steps(act, before).await?,
            Act::OwnPageFile(story) => self.own_page_file(story).await?,
            Act::PageToLine(story) => self.page_to_line(story).await?,
            Act::BothSides(both) => return self.both_sides(both, step.side).await,
            Act::Nothing => self.nothing(before).await?,
            Act::DayEnds => self.day_ends(&before).await?,
            Act::KeepCopy => self.keep_copy(before).await?,
            Act::Lose {
                loss,
                changed_outside,
            } => self.lose(loss, changed_outside, before).await?,
            _ => return self.one_act(step, before).await,
        };
        match step.then_restart {
            true => self.restart(&files, &format!("{step:?}")).await,
            false => Ok(files),
        }
    }

    async fn one_act(&mut self, step: Step, before: Files) -> Result<Files> {
        let after = format!("{step:?}");
        let pages = self.pages.clone();
        let touched = match step.side {
            Side::Holon => self.act(step.act, true).await?,
            Side::Outside => {
                let touched = self.act(step.act, false).await?;
                if let Act::DeletePage(_) = step.act {
                    let left = |page: &&Page| self.pages.iter().all(|p| p.anchor != page.anchor);
                    self.went_running.extend(pages.iter().filter(left).cloned());
                }
                touched
            }
            Side::Closed => {
                self.stop().await?;
                let touched = self.act(step.act, false).await?;
                if let (Act::DeletePage(_), Some(_)) = (step.act, &touched) {
                    let left = |page: &&Page| self.pages.iter().all(|p| p.anchor != page.anchor);
                    let went = pages.iter().find(left).expect("the deleted page");
                    self.went_closed.push(went.words.clone());
                }
                touched
            }
        };
        let saved = match step.side {
            Side::Holon => None,
            Side::Outside | Side::Closed => Some(self.files()?),
        };
        if let Side::Closed = step.side {
            self.app.start_app(true).await?;
        }
        let files = self.rest(&after).await?;
        match touched {
            Some(at) => self.others_are_untouched(
                step,
                &at,
                (&pages[..], &before),
                saved.as_ref(),
                &files,
                &after,
            ),
            None => self.idle_steps += 1,
        }
        match step.then_restart {
            true => self.restart(&files, &after).await,
            false => Ok(files),
        }
    }
}

/// Closed vaults that the program with the file sync controller wrote, with
/// drawn edits on both sides. No program of today can write them again.
const OLD_LORO: &[u8] = include_bytes!("../fixtures/old_vault_loro.tar.gz");
const OLD_STORE: &[u8] = include_bytes!("../fixtures/old_vault_store.tar.gz");

#[derive(Clone, Copy, Debug)]
enum Start {
    /// Files that Holon does not know, with so many lines in the long page.
    New(usize),
    /// New files, so few pages that Holon names each notice of one kind.
    FewPages,
    /// [`OLD_LORO`] or [`OLD_STORE`].
    Old,
    /// As `Old`; the folder that Holon gets is a link to the vault.
    OldBehindALink,
    /// New files; nobody has the right to read one of them.
    Locked,
    /// New files; a heading of the notes has the tag `:Page:`.
    Tagged,
    /// New files; a git repository around the vault ignores its folder.
    Ignored,
    /// New files; the first step adds its own and starts Holon.
    ByTheFirstStep,
}

struct Case {
    vault: Start,
    steps: Vec<Step>,
}

async fn run(rt: &Arc<tokio::runtime::Runtime>, loro: bool, case: &Case) -> Vec<String> {
    let vault = match case.vault {
        Start::New(lines) => Vault::open(rt, loro, lines).await,
        Start::Old if loro => Vault::unpack(rt, loro, OLD_LORO),
        Start::Old => Vault::unpack(rt, loro, OLD_STORE),
        Start::OldBehindALink => {
            let packed = if loro { OLD_LORO } else { OLD_STORE };
            Vault::unpack(rt, loro, packed).and_then(Vault::behind_a_link)
        }
        Start::Locked | Start::ByTheFirstStep => Vault::open(rt, loro, 12).await,
        Start::FewPages => Vault::with_files(rt, loro, &few_pages(12)),
        Start::Tagged => Vault::open_tagged(rt, loro).await,
        Start::Ignored => Vault::open_ignored(rt, loro).await,
    };
    let mut vault = match vault {
        Ok(vault) => vault,
        Err(e) => return vec![format!("NO VAULT: {e:#}")],
    };
    let held = |step: &Step| matches!((step.act, step.side), (Act::BothSides(_), Side::Outside));
    if case.steps.iter().any(held) {
        vault.app.watch_gate = Some(Arc::default());
    }
    let steps = async {
        if let Start::Locked = case.vault {
            return vault.first_start_with_a_locked_file(loro).await;
        }
        if let Start::ByTheFirstStep = case.vault {
            let mut files = Files::new();
            for step in &case.steps {
                files = vault.step(*step, files).await?;
            }
            return vault.stop().await;
        }
        let written = vault.files()?;
        vault.app.start_app(true).await?;
        let mut files = vault.rest("the first start").await?;
        // The first start of a day makes the journal page of that day.
        let mut old = files.clone();
        old.retain(|name, _| written.contains_key(name) || !name.starts_with("Journals"));
        old.retain(|name, _| {
            written.contains_key(name) || !vault.pages.iter().any(|page| page.file == *name)
        });
        if let Start::New(_) | Start::FewPages | Start::Tagged | Start::Ignored = case.vault {
            // Holon may write ids into files that it reads for the first time.
            for name in old.keys().filter(|name| !written.contains_key(*name)) {
                vault
                    .broken
                    .push(format!("NEW FILE: {name:?} after the first start"));
            }
        } else {
            vault.same_files(&written, &old, "the first start");
        }
        // From here on the vault is one that Holon wrote.
        files = vault.restart(&files, "the first start").await?;
        for step in &case.steps {
            files = vault.step(*step, files).await?;
        }
        vault.stop().await
    };
    match tokio::time::timeout(CASE_HANGS, steps).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => vault.broken.push(format!("STOPPED: {e:#}")),
        Err(_) => vault.broken.push(format!("NOT DONE in {CASE_HANGS:?}")),
    }
    if vault.idle_steps > 0 {
        println!("[idle] {} steps did nothing", vault.idle_steps);
    }
    vault.broken
}

fn runtime() -> Arc<tokio::runtime::Runtime> {
    SpanCollector::global();
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(2).enable_all();
    attach_scope_to_runtime(&mut builder, begin_test_scope());
    Arc::new(builder.build().expect("tokio runtime"))
}

fn report(name: &str, start: std::time::Instant, broken: &[String]) {
    println!(
        "[case] {} {name} {:.1?} {broken:#?}",
        if broken.is_empty() { "GREEN" } else { "RED" },
        start.elapsed()
    );
}

fn check(loro: bool, cases: Vec<Case>) {
    let rt = runtime();
    let mut broken = Vec::new();
    for case in &cases {
        let start = std::time::Instant::now();
        let found = rt.block_on(run(&rt, loro, case));
        let name = format!("loro {loro}, {:?}, {:?}", case.vault, case.steps);
        report(&name, start, &found);
        broken.extend(found.into_iter().map(|fault| format!("{name}: {fault}")));
    }
    assert!(broken.is_empty(), "{broken:?}\n{broken:#?}");
}

/// One line of each kind of text, and a new line, in a page of 300 lines.
fn typing(side: Side) -> Vec<Case> {
    const LONG_PAGE: usize = 1;
    let mut steps: Vec<_> = [1, 2, 3, 5, 6, 7, 8]
        .map(|line| Act::Type(LONG_PAGE, line))
        .into_iter()
        .chain([Act::NewLine(LONG_PAGE)])
        .map(|act| Step {
            act,
            side,
            then_restart: false,
        })
        .collect();
    steps.last_mut().expect("a step").then_restart = true;
    if let Side::Closed = side {
        steps.drain(..6);
    }
    vec![Case {
        vault: Start::New(300),
        steps,
    }]
}

/// Steps of a long case, on the same start.
fn part(steps: std::ops::Range<usize>, mut long: Vec<Case>) -> Vec<Case> {
    for case in &mut long {
        case.steps = case.steps[steps.clone()].to_vec();
    }
    long
}

fn only(nth: usize, long: Vec<Case>) -> Vec<Case> {
    part(nth..nth + 1, long)
}

/// One act on a page, then quit and start.
fn alone(side: Side, act: Act) -> Vec<Case> {
    let steps = vec![Step {
        act,
        side,
        then_restart: true,
    }];
    vec![Case {
        vault: Start::New(12),
        steps,
    }]
}

const NOTES: usize = 2;

/// A heading becomes a page, and the user types in both pages, before and
/// after a restart.
fn heading_to_page(side: Side) -> Vec<Case> {
    let steps = vec![
        Step {
            act: Act::Heading(NOTES),
            side: match side {
                Side::Holon => Side::Holon,
                Side::Outside | Side::Closed => Side::Outside,
            },
            then_restart: false,
        },
        Step {
            act: Act::HeadingToPage(NOTES),
            side,
            then_restart: false,
        },
    ];
    vec![Case {
        vault: Start::New(12),
        steps: [steps, typing_in_both()].concat(),
    }]
}

/// In the notes and in the page that was a heading of them.
fn typing_in_both() -> Vec<Step> {
    let typed = |page, side, then_restart| Step {
        act: Act::Type(page, 0),
        side,
        then_restart,
    };
    vec![
        typed(NOTES, Side::Holon, false),
        typed(LAST_PAGE, Side::Holon, false),
        typed(NOTES, Side::Outside, false),
        typed(LAST_PAGE, Side::Outside, true),
        typed(LAST_PAGE, Side::Holon, false),
        typed(NOTES, Side::Outside, false),
    ]
}

/// The user leaves the refused file as it is.
fn left_refused(side: Side, bad: Bad) -> Vec<Case> {
    let mut cases = alone(side, Act::Refused(bad, 1, Then::GoesOn));
    // The act has a quit and a start of its own.
    cases[0].steps[0].then_restart = false;
    cases
}

/// A line that has a link, to the second place of a page.
fn line_to(page: usize, to: usize) -> Act {
    Act::MoveLine {
        page,
        line: 1,
        to,
        place: 1,
    }
}

fn switch(page: usize, renamed: bool, back: Side) -> Act {
    Act::Switch {
        page,
        renamed,
        back,
    }
}

/// The notes get a new name in Holon, and git changes the files while Holon is
/// closed.
fn renamed_then(switch: Act) -> Vec<Case> {
    let step = |(act, side)| Step {
        act,
        side,
        then_restart: false,
    };
    let steps = [(Act::RenamePage(2), Side::Holon), (switch, Side::Closed)];
    vec![Case {
        vault: Start::New(12),
        steps: steps.map(step).to_vec(),
    }]
}

fn two_lines(sides: [Side; 2]) -> Vec<Case> {
    let step = |(line, side)| Step {
        act: Act::Type(1, line),
        side,
        then_restart: line == 1,
    };
    let steps = sides.into_iter().enumerate().map(step).collect();
    vec![Case {
        vault: Start::New(12),
        steps,
    }]
}

fn drawn(seed: u8, step: impl Strategy<Value = Step>) -> Vec<Case> {
    let rng = TestRng::from_seed(RngAlgorithm::ChaCha, &[seed; 32]);
    let mut runner = TestRunner::new_with_rng(Config::default(), rng);
    let steps = prop::collection::vec(step, 2..=5).new_tree(&mut runner);
    let steps = steps.expect("draw the steps").current();
    vec![Case {
        vault: Start::New(20),
        steps,
    }]
}

/// Two devices; the notes of the first are shared with the second.
struct Pair {
    vaults: [Vault; 2],
    tree: SharedTreeId,
    /// The device that may restart. It calls the other one, whose address
    /// stays.
    restarts: usize,
}

impl Pair {
    async fn open(rt: &Arc<tokio::runtime::Runtime>, restarts: usize) -> Result<Self> {
        let mut first = Vault::open(rt, true, 12).await?;
        let inbox = [("Inbox.org", short_page("inbox"))];
        let mut second = Vault::with_files(rt, true, &inbox)?;
        second.made = 500;
        for vault in [&mut first, &mut second] {
            vault.app.start_app(true).await?;
            let slot = vault.app.injector().expect("Holon runs");
            let slot = slot.resolve::<Arc<IdentitySlot>>();
            let key = slot.loaded().await;
            key.map_err(|e| anyhow::anyhow!("no device key: {e}"))?;
        }
        let start = "the first start";
        tokio::try_join!(first.rest(start), second.rest(start))?;
        let share = [("id", "block:own-notes"), ("retention", "none")];
        let shared = tree_op(&first.app, "share_subtree", &share).await;
        let ticket = shared["ticket"].as_str().context("no ticket")?;
        let accept = [("parent_id", "block:own-inbox"), ("ticket", ticket)];
        tree_op(&second.app, "accept_shared_subtree", &accept).await;
        let tree = serde_json::from_value(shared["shared_tree_id"].clone())?;
        let notes = first.pages.last().expect("the notes").clone();
        let id = shared["shared_tree_id"].as_str().context("no share id")?;
        first.share = Some((notes.file.clone(), id.to_string()));
        let file = format!("Inbox/{}", notes.file);
        second.share = Some((file.clone(), id.to_string()));
        second.pages.push(Page { file, ..notes });
        Ok(Self {
            vaults: [first, second],
            tree,
            restarts,
        })
    }

    /// The devices exchange the shared page, and both come to rest.
    async fn meet(&mut self, after: &str) -> Result<()> {
        let [caller, other] = [self.restarts, 1 - self.restarts].map(|at| &self.vaults[at].app);
        exchange(caller, other, &self.tree).await;
        let [first, second] = &mut self.vaults;
        let names = [0, 1].map(|at| format!("{after}, device {at}"));
        tokio::try_join!(first.rest(&names[0]), second.rest(&names[1]))?;
        Ok(())
    }

    /// An act in the shared page on the device `at` reaches the other device.
    async fn step(&mut self, at: usize, step: Step) -> Result<()> {
        let other = 1 - at;
        let (pages, before) = (
            self.vaults[other].pages.clone(),
            self.vaults[other].files()?,
        );
        let files = self.vaults[at].files()?;
        self.vaults[at].one_act(step, files).await?;
        let words = &self.vaults[at].pages.last().expect("the shared page").words;
        let words = words.clone();
        let shared = pages.len() - 1;
        self.vaults[other].pages[shared].words = words;
        let after = format!("{step:?} on device {at}");
        self.meet(&after).await?;
        let vault = &mut self.vaults[other];
        let now = vault.files()?;
        vault.others_are_untouched(step, &[shared], (&pages[..], &before), None, &now, &after);
        Ok(())
    }

    /// A line goes from the long page into the shared notes, or back. Holon may
    /// refuse it, or hold it with a true notice of the page that it holds; no
    /// word goes, and Holon goes on.
    async fn move_line(&mut self, side: Side, act: Act) -> Result<()> {
        let vault = &mut self.vaults[0];
        let all: BTreeSet<_> = vault.pages.iter().flat_map(|p| p.words.clone()).collect();
        let was = vault.pages.clone();
        if let Side::Holon = side {
            vault.refuses(act).await?;
        } else {
            let moved = vault.act(act, false).await?;
            moved.context("no line to move")?;
        }
        let mut told = BTreeSet::new();
        let faults = vault.faults_of_a_move(&was, false, &mut told).await?;
        (vault.broken).extend(faults.iter().map(|f| format!("{f} after the move")));
        vault.all_there(&all, "the move").await?;
        vault.stops_to_change("the move, device 0").await?;

        for side in [Side::Holon, Side::Outside] {
            let was = vault.pages[1].words.clone();
            vault
                .act(Act::Type(0, 0), matches!(side, Side::Holon))
                .await?;
            let new = vault.pages[1]
                .words
                .iter()
                .filter(|word| !was.contains(word));
            let new: BTreeSet<_> = new.cloned().collect();
            let start = tokio::time::Instant::now();
            loop {
                vault.app.settle().await;
                let [files, store] = vault.held().await?;
                if new.is_subset(&files) && new.is_subset(&store) {
                    break;
                }
                if start.elapsed() > LATE {
                    let fault = format!("HOLON DOES NOT GO ON: {new:?} of {side:?}");
                    vault.broken.push(fault);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        vault.app.stop_app().await?;
        vault.app.start_app(true).await?;
        vault.app.settle().await;
        vault.all_there(&all, "the move and a restart").await?;
        if !faults.is_empty() {
            return Ok(());
        }
        let [first, second] = &mut self.vaults;
        exchange(&first.app, &second.app, &self.tree).await;
        let faults = first.faults_of_a_move(&was, false, &mut told).await?;
        (first.broken).extend(
            faults
                .iter()
                .map(|f| format!("{f} after the move and a restart")),
        );
        let notes = first.pages.last().expect("the notes");
        let in_holon = match &first.refused {
            Some((file, known)) if *file == notes.file => known,
            _ => &notes.words,
        };
        second.pages.last_mut().expect("the notes").words = in_holon.clone();
        tokio::try_join!(
            first.stops_to_change("the move and the exchange, device 0"),
            second.rest("the move, device 1")
        )?;
        Ok(())
    }
}

#[expect(clippy::large_enum_variant, reason = "a run has few cases")]
#[derive(Clone, Debug)]
enum SharedCase {
    /// Acts in the shared page, each on a device.
    Acts(usize, Vec<(usize, Step)>),
    /// A line to the shared page, or from it.
    MoveLine(Side, Act),
    /// See [`Pair::beside_a_lost_record`].
    LostRecord,
}

async fn run_shared(rt: &Arc<tokio::runtime::Runtime>, case: &SharedCase) -> Vec<String> {
    let restarts = match case {
        SharedCase::Acts(restarts, _) => *restarts,
        SharedCase::MoveLine(..) | SharedCase::LostRecord => 0,
    };
    let mut opened = None;
    let steps = async {
        let pair = opened.insert(Pair::open(rt, restarts).await?);
        pair.meet("the share").await?;
        match case {
            SharedCase::Acts(_, steps) => {
                for (at, step) in steps {
                    pair.step(*at, *step).await?;
                }
            }
            SharedCase::MoveLine(side, act) => pair.move_line(*side, *act).await?,
            SharedCase::LostRecord => pair.beside_a_lost_record().await?,
        }
        for vault in &mut pair.vaults {
            vault.app.stop_app().await?;
        }
        anyhow::Ok(())
    };
    let done = tokio::time::timeout(CASE_HANGS, steps).await;
    let mut broken = Vec::new();
    for (at, vault) in opened
        .iter()
        .flat_map(|pair| pair.vaults.iter().enumerate())
    {
        broken.extend(vault.broken.iter().map(|f| format!("device {at}: {f}")));
    }
    match done {
        Ok(Ok(())) => {}
        Ok(Err(e)) => broken.push(format!("STOPPED: {e:#}")),
        Err(_) => broken.push(format!("NOT DONE in {CASE_HANGS:?}")),
    }
    broken
}

fn check_shared(case: SharedCase) {
    let rt = runtime();
    let start = std::time::Instant::now();
    let broken = rt.block_on(run_shared(&rt, &case));
    report(&format!("shared {case:?}"), start, &broken);
    assert!(broken.is_empty(), "{broken:#?}");
}

/// Each device types in Holon and outside, in a drawn order.
fn shared_drawn(seed: u8) -> SharedCase {
    let act = || {
        prop_oneof![
            any::<usize>().prop_map(|line| Act::Type(LAST_PAGE, line)),
            Just(Act::NewLine(LAST_PAGE)),
        ]
    };
    let places = vec![(0, false), (0, true), (1, false), (1, true)];
    let steps = Just(places).prop_shuffle().prop_flat_map(move |places| {
        let rest = prop::collection::vec((act(), any::<bool>(), any::<bool>()), places.len());
        (Just(places), rest)
    });
    let case = (0..2usize, steps).prop_map(|(restarts, (places, rest))| {
        let step = |((at, outside), (act, closed, then_restart))| {
            let side = match (outside, closed && at == restarts) {
                (false, _) => Side::Holon,
                (true, false) => Side::Outside,
                (true, true) => Side::Closed,
            };
            let then_restart = then_restart && at == restarts;
            (
                at,
                Step {
                    act,
                    side,
                    then_restart,
                },
            )
        };
        SharedCase::Acts(restarts, places.into_iter().zip(rest).map(step).collect())
    });
    let rng = TestRng::from_seed(RngAlgorithm::ChaCha, &[seed; 32]);
    let mut runner = TestRunner::new_with_rng(Config::default(), rng);
    case.new_tree(&mut runner).expect("draw the case").current()
}

/// One step of a drawn case, on the same start.
fn shared_only(seed: u8, nth: usize) -> SharedCase {
    match shared_drawn(seed) {
        SharedCase::Acts(restarts, steps) => SharedCase::Acts(restarts, vec![steps[nth]]),
        SharedCase::MoveLine(..) | SharedCase::LostRecord => unreachable!("only acts are drawn"),
    }
}

mod shared {
    use super::*;

    #[test]
    fn row_8_drawn_1() {
        check_shared(shared_drawn(1));
    }

    #[test]
    fn row_8_drawn_1_only_0() {
        check_shared(shared_only(1, 0));
    }

    #[test]
    fn row_8_drawn_1_only_1() {
        check_shared(shared_only(1, 1));
    }

    #[test]
    fn row_8_drawn_1_only_2() {
        check_shared(shared_only(1, 2));
    }

    #[test]
    fn row_8_drawn_1_only_3() {
        check_shared(shared_only(1, 3));
    }

    #[test]
    fn row_8_drawn_2() {
        check_shared(shared_drawn(2));
    }

    #[test]
    fn row_8_drawn_2_only_0() {
        check_shared(shared_only(2, 0));
    }

    #[test]
    fn row_8_drawn_2_only_1() {
        check_shared(shared_only(2, 1));
    }

    #[test]
    fn row_8_drawn_2_only_2() {
        check_shared(shared_only(2, 2));
    }

    #[test]
    fn row_8_drawn_2_only_3() {
        check_shared(shared_only(2, 3));
    }

    #[test]
    fn row_8_holon_refuses_a_line_into_the_share() {
        check_shared(SharedCase::MoveLine(Side::Holon, line_to(1, 2)));
    }

    #[test]
    fn row_8_line_into_the_share_outside() {
        check_shared(SharedCase::MoveLine(Side::Outside, line_to(1, 2)));
    }

    #[test]
    fn row_8_holon_refuses_a_line_out_of_the_share() {
        check_shared(SharedCase::MoveLine(Side::Holon, line_to(2, 1)));
    }

    #[test]
    fn row_8_line_out_of_the_share_outside() {
        check_shared(SharedCase::MoveLine(Side::Outside, line_to(2, 1)));
    }

    #[test]
    fn row_8_file_without_a_record() {
        check_shared(SharedCase::LostRecord);
    }
}

/// Each case is a test of its own, for the time limit of a test. The fixed
/// cases take each act alone; pages: the one in the folder is 0, the long one
/// 1, the notes 2.
macro_rules! rows {
    ($($name:ident: $case:expr;)*) => {
        mod loro {
            use super::*;
            $(#[test] fn $name() { check(true, $case); })*
        }
        mod store {
            use super::*;
            $(#[test] fn $name() { check(false, $case); })*
        }
    };
}

rows! {
    row_1_open_old: vec![Case { vault: Start::Old, steps: Vec::new() }];
    row_1_open_old_and_type: vec![Case {
        vault: Start::Old,
        steps: [Side::Holon, Side::Outside]
            .map(|side| Step { act: Act::Type(1, 1), side, then_restart: true })
            .to_vec(),
    }];
    row_1_open_old_behind_a_link_and_type: vec![Case {
        vault: Start::OldBehindALink,
        steps: [Side::Holon, Side::Outside]
            .map(|side| Step { act: Act::Type(1, 1), side, then_restart: true })
            .to_vec(),
    }];
    row_1_open: vec![Case { vault: Start::New(300), steps: Vec::new() }];
    row_1_open_a_heading_with_the_page_tag: vec![Case { vault: Start::Tagged, steps: typing_in_both() }];
    row_1_open_in_an_ignored_folder_and_type: vec![Case {
        vault: Start::Ignored,
        steps: [Side::Holon, Side::Outside]
            .map(|side| Step { act: Act::Type(1, 1), side, then_restart: true })
            .to_vec(),
    }];
    row_2_type_in_holon: typing(Side::Holon);
    row_2_type_in_holon_part_1: part(0..3, typing(Side::Holon));
    row_2_type_in_holon_part_2: part(2..5, typing(Side::Holon));
    row_2_type_in_holon_part_3: part(4..7, typing(Side::Holon));
    row_2_type_in_holon_part_4: part(6..8, typing(Side::Holon));
    row_2_type_outside: typing(Side::Outside);
    row_2_type_outside_part_1: part(0..3, typing(Side::Outside));
    row_2_type_outside_part_2: part(2..5, typing(Side::Outside));
    row_2_type_outside_part_3: part(4..7, typing(Side::Outside));
    row_2_type_outside_part_4: part(6..8, typing(Side::Outside));
    row_2_type_closed: typing(Side::Closed);
    row_2_type_in_holon_only_0: only(0, typing(Side::Holon));
    row_2_type_in_holon_only_1: only(1, typing(Side::Holon));
    row_2_type_in_holon_only_2: only(2, typing(Side::Holon));
    row_2_type_in_holon_only_3: only(3, typing(Side::Holon));
    row_2_type_in_holon_only_4: only(4, typing(Side::Holon));
    row_2_type_in_holon_only_5: only(5, typing(Side::Holon));
    row_2_type_in_holon_only_6: only(6, typing(Side::Holon));
    row_2_type_in_holon_only_7: only(7, typing(Side::Holon));
    row_2_type_outside_only_0: only(0, typing(Side::Outside));
    row_2_type_outside_only_1: only(1, typing(Side::Outside));
    row_2_type_outside_only_2: only(2, typing(Side::Outside));
    row_2_type_outside_only_3: only(3, typing(Side::Outside));
    row_2_type_outside_only_4: only(4, typing(Side::Outside));
    row_2_type_outside_only_5: only(5, typing(Side::Outside));
    row_2_type_outside_only_6: only(6, typing(Side::Outside));
    row_2_type_outside_only_7: only(7, typing(Side::Outside));
    row_2_type_closed_only_0: only(0, typing(Side::Closed));
    row_2_type_closed_only_1: only(1, typing(Side::Closed));
    row_3_make_in_holon: alone(Side::Holon, Act::MakePage);
    row_3_make_outside: alone(Side::Outside, Act::MakePage);
    row_3_make_closed: alone(Side::Closed, Act::MakePage);
    row_3_heading_to_page_in_holon: heading_to_page(Side::Holon);
    row_3_heading_to_page_outside: heading_to_page(Side::Outside);
    row_3_heading_to_page_closed: heading_to_page(Side::Closed);
    row_3_own_page_file_page_first: own_page_file::page_first(5);
    row_3_own_page_file_page_first_and_a_copy_after_the_wait: own_page_file::page_first(60);
    row_3_own_page_file_in_two_steps_5_s: own_page_file::two_steps(5, false);
    row_3_own_page_file_in_two_steps_5_s_and_a_restart: own_page_file::two_steps(5, true);
    row_3_own_page_file_in_two_steps_60_s: own_page_file::two_steps(60, false);
    row_3_own_page_file_in_two_steps_60_s_and_a_restart: own_page_file::two_steps(60, true);
    row_3_own_page_file_in_two_steps_section_leaves_between: own_page_file::section_leaves_between(false);
    row_3_own_page_file_in_two_steps_section_leaves_between_and_a_restart: own_page_file::section_leaves_between(true);
    row_3_own_page_file_in_two_steps_answer_accept_removal: own_page_file::answered(holon_conditions::FileSyncChoice::AcceptRemoval);
    row_3_own_page_file_in_two_steps_answer_rewrite_from_store: own_page_file::answered(holon_conditions::FileSyncChoice::RewriteFromStore);
    row_3_own_page_file_in_two_steps_drawn_1: own_page_file::drawn_two_steps(1);
    row_3_own_page_file_in_two_steps_drawn_2: own_page_file::drawn_two_steps(2);
    row_3_own_page_file_in_two_steps_drawn_3: own_page_file::drawn_two_steps(3);
    row_3_own_page_file_in_two_steps_drawn_4: own_page_file::drawn_two_steps(4);
    row_3_own_page_file_section_leaves_first: own_page_file::section_leaves_first(5);
    row_3_own_page_file_section_leaves_first_60_s: own_page_file::section_leaves_first(60);
    row_3_own_page_file_closed: own_page_file::closed();
    row_1_own_page_file_first_start_old_file_first: own_page_file::first_start(true, 5);
    row_1_own_page_file_first_start_page_file_first: own_page_file::first_start(false, 5);
    row_1_own_page_file_first_start_and_a_copy_after_the_wait: own_page_file::first_start(true, 60);
    row_1_own_page_file_first_start_drawn_1: own_page_file::drawn_first_start(1);
    row_1_own_page_file_first_start_drawn_2: own_page_file::drawn_first_start(2);
    row_1_own_page_file_first_start_drawn_3: own_page_file::drawn_first_start(3);
    row_1_own_page_file_first_start_drawn_4: own_page_file::drawn_first_start(4);
    row_1_own_page_file_first_start_drawn_5: own_page_file::drawn_first_start(5);
    row_1_own_page_file_first_start_drawn_6: own_page_file::drawn_first_start(6);
    row_1_own_page_file_first_start_drawn_7: own_page_file::drawn_first_start(7);
    row_1_own_page_file_first_start_drawn_8: own_page_file::drawn_first_start(8);
    row_3_own_page_file_only_a_bare_heading: own_page_file::only_a_bare_heading();
    row_3_own_page_file_other_words: own_page_file::other_words();
    row_3_own_page_file_older_text_with_the_section: own_page_file::older_text(true);
    row_3_own_page_file_older_text_without_the_section: own_page_file::older_text(false);
    row_3_own_page_file_drawn_1: own_page_file::drawn(1);
    row_3_own_page_file_drawn_2: own_page_file::drawn(2);
    row_3_own_page_file_drawn_3: own_page_file::drawn(3);
    row_3_own_page_file_drawn_4: own_page_file::drawn(4);
    row_3_own_page_file_drawn_5: own_page_file::drawn(5);
    row_3_own_page_file_drawn_6: own_page_file::drawn(6);
    row_3_own_page_file_drawn_7: own_page_file::drawn(7);
    row_3_own_page_file_drawn_8: own_page_file::drawn(8);
    row_3_own_page_file_drawn_9: own_page_file::drawn(9);
    row_3_own_page_file_drawn_10: own_page_file::drawn(10);
    row_3_own_page_file_drawn_11: own_page_file::drawn(11);
    row_3_own_page_file_drawn_12: own_page_file::drawn(12);
    row_3_own_page_file_drawn_13: own_page_file::drawn(13);
    row_3_own_page_file_drawn_14: own_page_file::drawn(14);
    row_3_own_page_file_drawn_15: own_page_file::drawn(15);
    row_3_own_page_file_drawn_16: own_page_file::drawn(16);
    row_5_a_line_that_another_file_shows_from_holon: own_page_file::late_line(true);
    row_5_a_line_that_another_file_shows_from_a_program: own_page_file::late_line(false);
    row_5_a_line_that_another_file_shows_drawn_1: own_page_file::drawn_late_line(1);
    row_5_a_line_that_another_file_shows_drawn_2: own_page_file::drawn_late_line(2);
    row_5_a_line_that_another_file_shows_drawn_3: own_page_file::drawn_late_line(3);
    row_5_a_line_that_another_file_shows_drawn_4: own_page_file::drawn_late_line(4);
    row_5_a_line_that_another_file_shows_drawn_5: own_page_file::drawn_late_line(5);
    row_5_a_line_that_another_file_shows_drawn_6: own_page_file::drawn_late_line(6);
    row_5_a_save_from_memory_of_the_page_file: own_page_file::from_memory(own_page_file::FileOf::TheNewPage);
    row_5_a_save_from_memory_of_the_old_file: own_page_file::from_memory(own_page_file::FileOf::TheOldPage);
    row_3_page_to_line_tag_then_move: own_page_file::to_line(own_page_file::Way::TagThenMove, false);
    row_3_page_to_line_tag_then_move_and_an_older_save: own_page_file::to_line(own_page_file::Way::TagThenMove, true);
    row_3_page_to_line_move_then_tag: own_page_file::to_line(own_page_file::Way::MoveThenTag, false);
    row_3_page_to_line_move_then_tag_and_an_older_save: own_page_file::to_line(own_page_file::Way::MoveThenTag, true);
    row_3_rename_in_holon: alone(Side::Holon, Act::RenamePage(2));
    row_3_rename_outside: alone(Side::Outside, Act::RenamePage(2));
    row_3_rename_closed: alone(Side::Closed, Act::RenamePage(2));
    row_3_move_in_holon: alone(Side::Holon, Act::MovePage(2));
    row_3_move_outside: alone(Side::Outside, Act::MovePage(2));
    row_3_move_closed: alone(Side::Closed, Act::MovePage(2));
    row_3_move_out_outside: alone(Side::Outside, Act::MovePage(0));
    row_3_move_out_closed: alone(Side::Closed, Act::MovePage(0));
    row_3_delete_in_holon: alone(Side::Holon, Act::DeletePage(2));
    row_3_delete_outside: alone(Side::Outside, Act::DeletePage(2));
    row_3_delete_closed: alone(Side::Closed, Act::DeletePage(2));
    row_3_folder_in_holon: alone(Side::Holon, Act::RenameFolder);
    row_3_folder_outside: alone(Side::Outside, Act::RenameFolder);
    row_3_folder_closed: alone(Side::Closed, Act::RenameFolder);
    row_3_folder_title_one_level: new_title::one_level();
    row_3_folder_title_two_levels: new_title::two_levels();
    row_3_folder_title_after_new_pages: new_title::above_new_pages(new_title::When::AtOnce);
    row_3_folder_title_with_their_files: new_title::above_new_pages(new_title::When::WithTheFile);
    row_3_new_page_title_with_the_files: new_title::of_a_new_page(new_title::When::WithTheFile);
    row_3_two_pages_swap_names: names::swap();
    row_3_the_other_page_leaves_the_name: names::the_other_page_leaves();
    row_3_the_page_gives_the_name_up: names::given_up();
    row_3_capitals_only: names::capitals();
    row_3_taken_name_and_the_folder_moves: names::the_folder_moves();
    row_3_names_drawn_1: drawn(1, names::step());
    row_3_names_drawn_2: drawn(2, names::step());
    row_4_move_inside_in_holon: alone(Side::Holon, line_to(1, 1));
    row_4_move_inside_outside: alone(Side::Outside, line_to(1, 1));
    row_4_move_over_in_holon: alone(Side::Holon, line_to(1, 2));
    row_4_move_over_outside: alone(Side::Outside, line_to(1, 2));
    row_4_move_over_closed: alone(Side::Closed, line_to(1, 2));
    row_5_holon_then_outside: two_lines([Side::Holon, Side::Outside]);
    row_5_outside_then_holon: two_lines([Side::Outside, Side::Holon]);
    row_5_other_words_of_one_line_holon_first: alone(Side::Holon, Act::BothSides(both_sides::Both::OtherWords));
    row_5_other_words_of_one_line_file_first: alone(Side::Outside, Act::BothSides(both_sides::Both::OtherWords));
    row_5_the_same_word_holon_first: alone(Side::Holon, Act::BothSides(both_sides::Both::SameWord));
    row_5_the_same_word_file_first: alone(Side::Outside, Act::BothSides(both_sides::Both::SameWord));
    row_5_deleted_in_the_file_holon_first: alone(Side::Holon, Act::BothSides(both_sides::Both::DeletedInFile));
    row_5_deleted_in_the_file_file_first: alone(Side::Outside, Act::BothSides(both_sides::Both::DeletedInFile));
    row_5_deleted_in_holon_holon_first: alone(Side::Holon, Act::BothSides(both_sides::Both::DeletedInHolon));
    row_5_deleted_in_holon_file_first: alone(Side::Outside, Act::BothSides(both_sides::Both::DeletedInHolon));
    row_5b_far_apart: program_saves::far_apart();
    row_5b_a_blank_at_the_end: program_saves::a_blank_at_the_end();
    row_5b_each_5_ms: program_saves::every(5);
    row_5b_each_300_ms: program_saves::every(300);
    row_5b_code: program_saves::code();
    row_5b_own_text: program_saves::own_text();
    row_5b_only_a_blank: program_saves::only_a_blank(false);
    row_5b_only_a_blank_in_code: program_saves::only_a_blank(true);
    row_5b_typed_blank: program_saves::typed_blank();
    row_6_switch: alone(Side::Outside, switch(0, false, Side::Outside));
    row_6_switch_closed: alone(Side::Closed, switch(0, false, Side::Closed));
    row_7_renamed_page_changes: renamed_then(switch(2, false, Side::Outside));
    row_7_renamed_page_absent: renamed_then(switch(1, false, Side::Outside));
    row_7_renamed_page_has_its_old_name: renamed_then(switch(2, true, Side::Outside));
    row_9_not_text: alone(Side::Outside, Act::Refused(Bad::NotText, 1, Then::GoesOnThenCorrects));
    row_9_not_text_left: left_refused(Side::Outside, Bad::NotText);
    row_9_not_text_corrected: alone(Side::Outside, Act::Refused(Bad::NotText, 1, Then::Corrects));
    row_9_not_text_closed: alone(Side::Closed, Act::Refused(Bad::NotText, 1, Then::GoesOnThenCorrects));
    row_9_not_text_closed_left: left_refused(Side::Closed, Bad::NotText);
    row_9_not_text_closed_corrected: alone(Side::Closed, Act::Refused(Bad::NotText, 1, Then::Corrects));
    row_9_no_right: alone(Side::Outside, Act::Refused(Bad::NoRight, 1, Then::GoesOnThenCorrects));
    row_9_no_right_closed: alone(Side::Closed, Act::Refused(Bad::NoRight, 1, Then::GoesOnThenCorrects));
    row_9_no_right_at_the_first_start: vec![Case { vault: Start::Locked, steps: Vec::new() }];
    row_9_new_file_not_text: alone(Side::Outside, Act::NewNotText(Then::GoesOnThenCorrects));
    row_9_priority_twice: alone(Side::Outside, Act::Refused(Bad::PriorityTwice, 1, Then::GoesOnThenCorrects));
    row_9_priority_twice_left: left_refused(Side::Outside, Bad::PriorityTwice);
    row_9_priority_twice_corrected: alone(Side::Outside, Act::Refused(Bad::PriorityTwice, 1, Then::Corrects));
    row_9_priority_twice_closed: alone(Side::Closed, Act::Refused(Bad::PriorityTwice, 1, Then::GoesOnThenCorrects));
    row_9_priority_twice_closed_left: left_refused(Side::Closed, Bad::PriorityTwice);
    row_9_priority_twice_closed_corrected: alone(Side::Closed, Act::Refused(Bad::PriorityTwice, 1, Then::Corrects));
    row_10_nothing: vec![Case {
        vault: Start::New(300),
        steps: vec![Step { act: Act::Nothing, side: Side::Holon, then_restart: false }],
    }];
    row_10_midnight_passes: vec![Case {
        vault: Start::New(12),
        steps: [Act::DayEnds, Act::Type(1, 1)]
            .map(|act| Step { act, side: Side::Holon, then_restart: true })
            .to_vec(),
    }];
    drawn_1: drawn(1, step());
    drawn_2: drawn(2, step());
    drawn_3: drawn(3, step());
    drawn_4: drawn(4, step());
    drawn_with_own_page_files_1: drawn(1, own_page_file::step());
    drawn_with_own_page_files_2: drawn(2, own_page_file::step());
    drawn_with_own_page_files_3: drawn(3, own_page_file::step());
    drawn_with_own_page_files_4: drawn(4, own_page_file::step());
    row_5_in_steps_new_page_at_once: program_saves::in_steps(program_saves::FileOf::NewPage, program_saves::Between::Nothing);
    row_5_in_steps_new_page_5_s: program_saves::in_steps(program_saves::FileOf::NewPage, program_saves::Between::Awake(5));
    row_5_in_steps_new_page_60_s: program_saves::in_steps(program_saves::FileOf::NewPage, program_saves::Between::Awake(60));
    row_5_in_steps_new_page_and_a_restart: program_saves::in_steps(program_saves::FileOf::NewPage, program_saves::Between::AStopAndAStart);
    row_5_in_steps_new_page_in_the_folder_at_once: program_saves::in_steps(program_saves::FileOf::NewPageInTheFolder, program_saves::Between::Nothing);
    row_5_in_steps_new_page_in_the_folder_5_s: program_saves::in_steps(program_saves::FileOf::NewPageInTheFolder, program_saves::Between::Awake(5));
    row_5_in_steps_new_page_in_the_folder_60_s: program_saves::in_steps(program_saves::FileOf::NewPageInTheFolder, program_saves::Between::Awake(60));
    row_5_in_steps_new_page_in_the_folder_and_a_restart: program_saves::in_steps(program_saves::FileOf::NewPageInTheFolder, program_saves::Between::AStopAndAStart);
    row_5_in_steps_page_that_exists_at_once: program_saves::in_steps(program_saves::FileOf::Page(1), program_saves::Between::Nothing);
    row_5_in_steps_page_that_exists_5_s: program_saves::in_steps(program_saves::FileOf::Page(1), program_saves::Between::Awake(5));
    row_5_in_steps_page_that_exists_60_s: program_saves::in_steps(program_saves::FileOf::Page(1), program_saves::Between::Awake(60));
    row_5_in_steps_page_that_exists_and_a_restart: program_saves::in_steps(program_saves::FileOf::Page(1), program_saves::Between::AStopAndAStart);
    row_5_in_steps_old_file_of_a_section_at_once: own_page_file::old_file_in_steps(program_saves::Between::Nothing);
    row_5_in_steps_old_file_of_a_section_5_s: own_page_file::old_file_in_steps(program_saves::Between::Awake(5));
    row_5_in_steps_old_file_of_a_section_60_s: own_page_file::old_file_in_steps(program_saves::Between::Awake(60));
    row_5_in_steps_old_file_of_a_section_and_a_restart: own_page_file::old_file_in_steps(program_saves::Between::AStopAndAStart);
    row_5_in_steps_drawn_1: program_saves::drawn_in_steps(1);
    row_5_in_steps_drawn_2: program_saves::drawn_in_steps(2);
    row_5_in_steps_drawn_3: program_saves::drawn_in_steps(3);
    row_5_in_steps_drawn_4: program_saves::drawn_in_steps(4);
    row_5_in_steps_drawn_5: program_saves::drawn_in_steps(5);
    row_5_in_steps_drawn_6: program_saves::drawn_in_steps(6);
    row_5_in_steps_drawn_7: program_saves::drawn_in_steps(7);
    row_5_in_steps_drawn_8: program_saves::drawn_in_steps(8);
    drawn_with_writes_in_steps_1: drawn(1, program_saves::step_in_steps());
    drawn_with_writes_in_steps_2: drawn(2, program_saves::step_in_steps());
    drawn_with_writes_in_steps_3: drawn(3, program_saves::step_in_steps());
    drawn_with_writes_in_steps_4: drawn(4, program_saves::step_in_steps());
}

/// Known red in some runs: one line stands in the file of its old page and in
/// the file of its new page until the next start. Holon shows it once.
#[test]
#[ignore = "known red: A line stands in the old file and in its new page's file after two quick acts"]
fn row_3_new_page_title_at_once_loro() {
    check(true, new_title::of_a_new_page(new_title::When::AtOnce));
}

/// Known red in some runs: one line stands in the file of its old page and in
/// the file of its new page until the next start. Holon shows it once.
#[test]
#[ignore = "known red: A line stands in the old file and in its new page's file after two quick acts"]
fn row_3_new_page_title_at_once_store() {
    check(false, new_title::of_a_new_page(new_title::When::AtOnce));
}

/// An old vault whose file lost its page id while Holon was closed, as when an
/// older copy of the file comes back.
async fn page_file_without_its_id(
    rt: &Arc<tokio::runtime::Runtime>,
    packed: &[u8],
    loro: bool,
) -> Result<()> {
    const FILE: &str = "My notes.org";
    const ID_LINE: &str = "#+ID: own-notes\n";
    let mut vault = Vault::unpack(rt, loro, packed)?;
    let path = vault.app.org_root().join(FILE);
    let with_id = std::fs::read_to_string(&path)?;
    let without_id = with_id.replacen(ID_LINE, "", 1);
    assert_ne!(with_id, without_id, "the old file has its id line");
    std::fs::write(&path, &without_id)?;
    let before = vault.files()?;

    vault.app.start_app(true).await?;
    for after in ["the first start", "the second start"] {
        let files = vault.rest(after).await?;
        let store = vault.store().await?;
        let notes = vault
            .pages
            .iter()
            .find(|page| page.file == FILE)
            .expect("a page of the vault");
        let page = Vault::stored_page(&store, notes).expect("the lines are in the store");
        // The links name this id, so they lead to the lines only when the page
        // keeps it.
        assert_eq!(page.id, EntityUri::block("own-notes"), "after {after}");
        let same_title = store
            .iter_blocks()
            .filter(|block| block.is_page() && block.title() == page.title())
            .count();
        assert_eq!(same_title, 1, "one page with this title after {after}");
        for (name, file) in &before {
            let now = &files[name].text;
            // Holon may give the file its id back, and writes nothing else.
            let id_came_back = name == FILE && *now == with_id;
            assert!(
                *now == file.text || id_came_back,
                "{name} changed after {after}:\n{now}"
            );
        }
        assert_eq!(vault.broken, Vec::<String>::new(), "after {after}");
        if after == "the first start" {
            vault.stop().await?;
            vault.app.start_app(true).await?;
        }
    }
    vault.stop().await
}

/// Fixed cases: the only input is the stored state of an older program.
#[test]
fn an_old_page_whose_file_lost_its_id_keeps_its_id_and_its_links() {
    let rt = runtime();
    for (loro, packed) in [(true, OLD_LORO), (false, OLD_STORE)] {
        rt.block_on(page_file_without_its_id(&rt, packed, loro))
            .unwrap_or_else(|e| panic!("loro {loro}: {e:#}"));
    }
}

/// A backup program gives each page file a second name outside of the vault and
/// one in a hidden folder, again before each edit.
async fn page_files_with_second_names(
    rt: &Arc<tokio::runtime::Runtime>,
    loro: bool,
) -> Result<Vec<String>> {
    let mut vault = Vault::open(rt, loro, 12).await?;
    let outside = tempfile::tempdir()?;
    let root = vault.app.org_root().to_path_buf();
    vault.app.start_app(true).await?;
    let mut files = vault.rest("the first start").await?;
    let sides = [Side::Holon, Side::Holon, Side::Outside, Side::Holon];
    for (nth, side) in sides.into_iter().enumerate() {
        for folder in [outside.path().to_path_buf(), root.join(BACKUP)] {
            for page in &vault.pages {
                let second = folder.join(nth.to_string()).join(&page.file);
                std::fs::create_dir_all(second.parent().expect("a folder"))?;
                std::fs::hard_link(root.join(&page.file), &second)?;
            }
        }
        let before = files.clone();
        let step = Step {
            act: Act::Type(1, nth),
            side,
            then_restart: nth + 1 == sides.len(),
        };
        files = vault.step(step, files).await?;
        if let Side::Holon = side {
            for page in &vault.pages {
                let second = outside.path().join(nth.to_string()).join(&page.file);
                assert_eq!(
                    std::fs::read_to_string(second)?,
                    before[&page.file].text,
                    "the second name of {} after edit {nth}",
                    page.file
                );
            }
        }
    }
    vault.stop().await?;
    Ok(vault.broken)
}

fn check_second_names(loro: bool) {
    let rt = runtime();
    let broken = rt.block_on(page_files_with_second_names(&rt, loro));
    let broken = broken.unwrap_or_else(|e| panic!("{e:#}"));
    assert!(broken.is_empty(), "{broken:#?}");
}

/// Fixed case: the number of names of a file is the only input that is new
/// here; the drawn cases of `holon-file-sync` have it beside all others.
#[test]
fn page_files_with_second_names_take_each_edit_loro() {
    check_second_names(true);
}

#[test]
fn page_files_with_second_names_take_each_edit_store() {
    check_second_names(false);
}
