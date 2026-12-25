//! The nine rules for a vault at rest, from what a person can see and what the
//! persons did. Nothing here reads a state of the core.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::EntityUri;
use holon_api::RenderLoss;
use holon_file_sync::format::MergeEnd;
use holon_file_sync::notice::About;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::What;
use holon_file_sync::record::Cause;
use holon_file_sync::record::Overruled;
use holon_file_sync::record::WhyNoFile;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::LineId;
use holon_file_sync::types::Reason;

use super::super::cut_words;
use super::super::cut_words::texts_of;
use super::super::cut_words::whole_or_kept;
use super::super::format::UNHELD;
use super::super::format::is_block_text;
use super::super::format::is_org;
use super::super::format::read_outline;
use super::super::format::root;
use super::super::oracle::word_list;
use super::super::oracle::words_in;
use super::Op;
use super::names;
use super::ledger::Ledger;
use super::ledger::Line;
use super::ledger::MovedThenDeleted;
use super::ledger::News;
use super::ledger::PlacedBlock;
use super::ledger::tokens;
use super::ledger::Side;
use super::ledger::Texts;
use super::ledger::Token;
use super::ledger::View;
use super::ledger::blocks_of;
use super::ledger::headline_grew;
use super::ledger::file_name;
use super::ledger::is_word;
use super::ledger::old_titles;

/// More jobs than this in the last 180 s are a circle.
pub const MOST_JOBS: usize = 4;

pub const MANY_FILES: &str = "the slow listing gives each of many files one job";

/// A planted fault takes this excuse away, alone or with one that can hold at
/// the same moment.
macro_rules! excuse_out {
    ($($name:literal),+) => { $(planted_faults::fault!($name, false, true))||+ };
}

/// The slow listing looks at each file whose page cannot go, so many files give
/// many jobs. A circle does one of them again.
pub fn one_job_each<T: Ord>(jobs: &[T]) -> bool {
    jobs.len() == jobs.iter().collect::<BTreeSet<_>>().len()
}

#[derive(Debug, Clone, PartialEq)]
pub struct VaultFile {
    pub text: String,
    pub title: Option<String>,
    /// The page that the text names, with its lines. `None`: the test cannot
    /// read it.
    pub page: Option<(Option<String>, Vec<Line>)>,
}

#[derive(Debug, Clone, Default)]
pub struct Seen {
    pub store: View,
    /// The title of each page of the store, and the one that its file shows.
    pub titles: BTreeMap<String, [String; 2]>,
    /// The pages whose name is only in the path of the file: an org page without
    /// the property `title`. Its file shows no title.
    pub named_by_path: BTreeSet<String>,
    /// The value that no file shows, of each line and page of the store.
    pub hidden: BTreeMap<String, String>,
    /// By page: the lines with a value that a write tells, sorted.
    pub unheld: BTreeMap<String, Vec<(String, String)>>,
    pub files: BTreeMap<String, VaultFile>,
    /// The kept copies, with their texts.
    pub kept: BTreeMap<String, String>,
    pub notices: Vec<Notice>,
    /// The texts in the slots whose rows went with the last commits.
    pub lost_slots: BTreeMap<String, String>,
    /// The jobs of the last 180 s.
    pub jobs: usize,
    /// See [`one_job_each`].
    pub one_job_each: bool,
    /// See [`Ledger::may_double`].
    pub may_double: BTreeSet<String>,
    /// See [`Ledger::both_named`].
    pub both_named: BTreeSet<String>,
    /// The text that Holon last read or wrote at each path.
    pub known: BTreeMap<String, String>,
    /// The files with another stamp than the text that Holon last read or wrote
    /// there.
    pub other_stamp: BTreeSet<String>,
    /// The same for the file of each page, also when it has another name now.
    pub known_of_page: BTreeMap<String, String>,
    /// The conflict files, the files with only a placeholder here and the
    /// folders that nobody can list.
    pub conflicts: BTreeSet<String>,
    /// Conflict files that no listing showed before their folder was closed:
    /// Holon knows only that it cannot read them.
    pub never_listed: BTreeSet<String>,
    pub placeholders: BTreeSet<String>,
    pub closed: BTreeSet<String>,
    /// The pages that stood below a line as it was deleted.
    pub left_a_line: BTreeSet<String>,
    /// The lines that a person pasted and Holon moved.
    pub pasted_and_moved: BTreeSet<String>,
    /// See [`Ledger::deletion_came_off`].
    pub deletion_came_off: BTreeSet<String>,
    /// Each step of the persons: what they saw, and what they made of it.
    pub acts: Vec<String>,
    /// The words that a person removed.
    pub removed: BTreeSet<String>,
    /// The words that a person typed and did not remove.
    pub wanted: BTreeSet<String>,
    /// The paths that the titles above each page below another one gave it, at
    /// each moment.
    pub paths_given: BTreeMap<String, BTreeSet<String>>,
    /// The titles above each page below another one, from the top, as they are now.
    pub titles_above: BTreeMap<String, Vec<String>>,
    /// The page that each page below another one, or below a line of it, stands in.
    pub page_above: BTreeMap<String, String>,
    /// Where Holon wrote the first file of each page.
    pub first_at: BTreeMap<String, String>,
    /// See [`Ledger::either_folder`].
    pub either_folder: BTreeSet<String>,
    /// The pages that Holon made while the file of the page above got another
    /// name, each with the folders of the old and the new name.
    pub made_in_a_rename: BTreeMap<String, BTreeSet<String>>,
    /// The pages that a job of Holon took out of the store, also when they
    /// live again.
    pub let_go: BTreeSet<String>,
    /// The pages whose saved row says that a person took their file away and
    /// that they still have to leave the store.
    pub going: BTreeSet<String>,
    /// The pages that had a file at the last rest beside a known file, and the
    /// living ones that lost it when no known file was left, with their paths.
    pub known_pages: BTreeMap<String, String>,
    pub all_went: BTreeMap<String, String>,
    pub ever_went: BTreeSet<String>,
    pub paths_of: BTreeMap<String, BTreeSet<String>>,
    pub went_first: BTreeSet<String>,
    pub taken_over: BTreeSet<String>,
    /// No known file is there now.
    pub none_left: bool,
    /// The texts that Holon took off the path of a live page into a kept copy,
    /// each the last text of a page that the user deleted in Holon.
    pub unwanted: BTreeSet<String>,
    /// The words of the texts that went from the path of a deleted page with no
    /// sign for Holon that a person wants them, by the reason.
    pub went_unseen: BTreeMap<&'static str, BTreeSet<String>>,
    /// The lines with a word that went with its file before Holon read it, and
    /// the lines above them.
    pub edited_unread: BTreeSet<String>,
    /// See [`Ledger::ever_taken_along`].
    pub taken_along: BTreeSet<(String, String)>,
    /// See [`is_copy_of_a_page_without_a_file`].
    pub copies_without_a_file: BTreeSet<String>,
    /// The words of the files that a person deleted.
    pub went_with_a_deleted_file: BTreeSet<String>,
    /// Each change of the words of one line, with the text that the person met.
    pub met: Vec<(Op, String)>,
    /// The words of the lines that a person of Holon deleted one by one.
    pub deleted_in_holon: BTreeSet<String>,
    /// The deleted pages that live at a free path, each with its notice.
    pub at_a_free_path: BTreeSet<String>,
    /// See [`Ledger::replaced_beside`].
    pub replaced_beside: BTreeMap<String, (String, String)>,
    /// The texts that stand in the slots.
    pub slots: BTreeSet<String>,
    /// The slots with another text than the one that their saved row decided,
    /// each with its page.
    pub undecided_slots: BTreeMap<String, String>,
    /// The same by the name of the slot.
    pub slot_texts: BTreeMap<String, String>,
    /// The lines of the store that a person took out of the file.
    pub cut: BTreeSet<String>,
    /// The same with a word that was typed in Holon, for which the line stays.
    pub cut_beside_typed_words: BTreeSet<String>,
    /// The words of the originals that came in the place of a changed paste.
    pub in_place_of_a_paste: BTreeSet<String>,
    /// The files that changed, and no event told Holon yet.
    pub untold: BTreeSet<String>,
    /// The words that went out with the other branch, and no read of Holon ended
    /// with them.
    pub unread_in_the_other_branch: BTreeSet<String>,
    pub undone_after_look: BTreeSet<String>,
    pub undone_unseen: BTreeSet<String>,
    /// The texts of [`Ledger::carried_from_a_window`], by the id of the line.
    pub from_a_window: BTreeMap<String, String>,
    pub went_beside_an_undo: BTreeSet<String>,
    /// See [`Ledger::went_empty`].
    pub went_empty: BTreeMap<String, String>,
}

impl Seen {
    pub fn find_cuts(&mut self, ledger: &Ledger) {
        for (page, lines) in &self.store {
            for line in lines {
                let Some(id) = &line.id else { continue };
                if ledger.was_cut(&line.text, page) {
                    self.cut.insert(id.clone());
                } else if ledger.cut_beside_typed_words(&line.text, page) {
                    self.cut_beside_typed_words.insert(id.clone());
                }
            }
        }
    }
}

/// What the end of a case is compared by, over the orders of the looks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct End {
    pub words: BTreeSet<String>,
    pub homes: BTreeMap<String, Vec<String>>,
    /// The lines of each page, without their ids: a new line has another one
    /// in each run.
    pub places: BTreeMap<String, Vec<(usize, String)>>,
    /// The page of each line that has the id of a person's line.
    pub ids: BTreeMap<String, String>,
}

/// The page and its file have the right lines, but not in the order in which
/// the only side that changed them left them.
pub const ORDER: &str = "not in the order of the person: ";

pub const LINK_KEPT: &str = "Holon made a link of words that a person took out of the file, and a kept copy tells the text of the file";

/// WHOLEWORD1987: without a merge both texts are kept.
pub const BACK_WITHOUT_ITS_VALUE: &str = "a line that the user deleted in Holon came back without its hidden value, and a notice names it";
pub const PAGE_WAITS_UNREAD: &str = "a page without a file waits for a file that nobody can read";
pub const WORDS_KEPT: &str = "a word that one side took stands in the text of the other side, and a kept copy tells the two texts";

/// UNDONEAFTERSTOP1987: the saved mark is one hash of the whole file, so it does
/// not tell the text of the take-in from one that lacks a word since.
pub const UNDONE_AFTER_STOP: &str =
    "words that Holon took between a take-in and its record come back with a paste, and PutBack tells it";

/// A word of a line with one of the two limits of UNDONEAFTERSTOP1987.
pub const UNDONE_WORD: &str = "a word that Holon took came back with such a paste";

/// UNDONEAFTERSTOP1987, and the stop came before the take-in landed.
pub const UNDONE_BEFORE_IT_LANDED: &str =
    "words that Holon took between a mark and its take-in come back with a paste, and PutBack tells it";

/// The double of CARRIEDOLDTEXT1987, for a line that Holon emptied.
pub const EMPTIED_BESIDE_ITS_PASTE: &str =
    "a line that Holon emptied is back in its page, its cut text is a line where it was pasted, and PutBack tells it";

/// CARRIEDOLDTEXT1987, for a line that Holon emptied: the empty line stands.
pub const EMPTIED_AS_SYNCED: &str =
    "Holon emptied a line with the text that the person carried, and the empty line stands";

/// LOSTRECORDNOTICE1987.
pub const LOST_RECORD_TOLD: &str =
    "after a lost record the text of the file stands, and a kept copy tells the text of Holon";

/// TYPEDMOVE1987 wants one notice beside the two texts of one line.
pub const TWO_TEXTS: &str = "two texts of one line without its one notice: ";

pub const BOTH_STAND: [&str; 2] = [
    "two texts of a carried line stand, and LinesStay tells it",
    "two texts of a carried line stand, and PutBack tells it",
];

pub const PARENT_STANDS: &str =
    "the line above a typed carried line stands two times, and PutBack tells it";

/// EARLYPAGEMOVE1987: a page does not stand where a person of Holon put it.
pub const PAGE_PLACE: &str = "not the place that a person gave the page: ";

/// OLDTITLEGOES1987.
pub const OLD_TITLE_GOES: &str = "a renamed page became a line, and its old title went";

/// PLACEOFBACKPAGE1987.
pub const PLACE_WENT: &str = "a page that went and that its file makes again has no place";

/// PLACEOFBACKPAGE1987, for the pages below.
pub const PLACE_ABOVE_WENT: &str = "a page that went and came back has no page below it";

/// `lived`: the page `above` lived before and after this change of Holon, `is`:
/// the parent now of the page that stood below it.
pub fn is_back_without_the_page_below(
    lived: [bool; 2],
    above: &EntityUri,
    is: Option<&EntityUri>,
) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-a-page-that-is-back-has-its-old-pages-below-it",
        lived == [false, true] && is.is_some_and(|is| is != above),
        false
    )
}

/// TAKENINTHENOLDER1987. The second one: a look had read the older text before too.
pub const TAKEN_IN_THEN_OLDER: [&str; 2] = [
    "Holon took a word in that it had read, and then read the text of an old window without it",
    "Holon read the text of an old window, took a word in that it had read before, and read that text again",
];

fn taken_in_then_older(word: &str, ledger: &Ledger) -> Option<&'static str> {
    planted_faults::fault!(
        "holon-file-sync::judge-a-word-that-was-taken-in-stands-after-the-text-of-an-old-window",
        (ledger.taken_in_then_older.get(word)).map(|looked| TAKEN_IN_THEN_OLDER[*looked as usize]),
        None
    )
}

/// READISKEPT1987 over a change of the git branch.
pub const READ_IN_A_BRANCH: &str =
    "Holon read the old file of a line in one git branch, and its lines stand below the line in the next one";

/// The page is as the person left it, and below a line it has lines more that its
/// old file had, with the same text, see [`Ledger::read_in_a_branch`].
pub fn has_lines_of_a_branch(left: &[Line], is: &[Line], ledger: &Ledger) -> bool {
    let mut rest = is.to_vec();
    for (page, read) in &ledger.read_in_a_branch {
        let Some(at) = rest.iter().position(|l| l.id.as_ref() == Some(page)) else {
            continue;
        };
        let below = rest[at + 1..].iter().take_while(|l| l.depth > rest[at].depth);
        let below = at + 1..at + 1 + below.count();
        let more = |l: &Line| {
            let of = |o: &Line| o.id.is_some() && o.id == l.id;
            !left.iter().any(of) && read.iter().any(|r| of(r) && r.text == l.text)
        };
        let mut n = 0..;
        rest.retain(|l| !(below.contains(&n.next().unwrap()) && more(l)));
    }
    rest.len() < is.len() && not_as_left(left, &rest, ledger).is_none()
}

pub const OLD_FILE_UNREAD: &str =
    "the old file of a line came back and went before Holon read it";

pub const PLACE_LOST: &str = "only the lost store had the place of a page";

/// `was`: the parent of the page in the store that a crash lost, `is`: its
/// parent in the store that is left. Equal places are no loss of the crash.
pub fn place_went_with_the_store(was: Option<&EntityUri>, is: Option<&EntityUri>) -> bool {
    is.is_none()
        || planted_faults::fault!(
            "holon-file-sync::judge-a-place-that-only-the-lost-store-had-is-wanted",
            was.is_some_and(|was| Some(was) != is),
            false
        )
}

/// `was`: the page lived before this change of Holon, `is`: its parent now.
pub fn made_again_without_its_place(was: bool, is: Option<&EntityUri>) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-a-page-that-is-made-again-has-its-old-place",
        !was && is == Some(&root()),
        false
    )
}

/// Rule 7 for a notice at the time when it comes.
pub const CAME: u8 = 10;

/// The file and its page have the last name that a person gave to one of them,
/// or one of the two names when both sides gave one.
pub const NAME: u8 = 11;
/// A person makes a file without the id of a page at the path of a page that
/// Holon made and that has no file yet: the two can become one page.
pub const ONE_PATH: &str = "a new file is the file of the new page of its path";
/// See [`not_told_once`].
pub const TOLD_ONCE: u8 = 12;
/// A source block or an image is not where a person put it.
pub const BLOCK: u8 = 13;
/// A person who types without a pause holds no other change back.
pub const HELD_BACK: u8 = 14;
/// See [`unheld_values`].
pub const UNHELD_TOLD: u8 = 15;

/// The row of a slot goes when its file went.
pub const SLOT_ROW: u8 = 12;
/// SLOTTOLD1987: at rest the text in a slot is stored, or a notice says that
/// it waits there or cannot be read.
pub const SLOT_TOLD: u8 = 12;

/// A text that a read found waits for its take-in without end.
pub const TEXT_WAITS: u8 = 16;
pub const TEXT_WAITS_IN_A_HANG: &str =
    "a text that was read waits while a job of its file hangs, and a notice tells it";
pub const TEXT_WAITS_UNREAD: &str =
    "a text that was read waits while its file cannot be read, and a notice tells it";

pub const BEHIND_A_FILE_THAT_WENT: &str =
    "a page waits for the path of a file that went with all others, and a notice tells it";

/// A page that went at a start because its file was gone is in a kept copy that
/// a notice names.
pub const GONE_AT_START: u8 = 12;

/// How a red begins about a page that has no file because the path of its name
/// is the one of another page, and nobody is told (PATHTAKEN1987).
pub const PATH_TAKEN: &str = "its path is taken: ";

/// The count of the pages whose name from a person went, with its notice.
pub const NAME_CANNOT_STAY: &str =
    "the name that a person gave a file cannot stay, and one notice tells it";

fn path_of_name(page: &str, seen: &Seen) -> Option<String> {
    let [name, _] = seen.titles.get(page)?;
    let above = planted_faults::fault!(
        "holon-file-sync::judge-a-page-below-another-one-has-its-path-at-the-top",
        seen.titles_above.get(page).map(Vec::as_slice).unwrap_or_default(),
        &[]
    );
    let titles = above.iter().chain([name]);
    let names = Vec::from_iter(titles.map(|title| title.split(' ').next().unwrap()));
    Some(format!("{}.outline", names.join("/")))
}

pub const EMPTY_BESIDE_A_HANG: &str =
    "a page without a line has no file while a call for its path hangs, and a notice tells it";

/// No file stands at the path of this page, and a call for this path never
/// ends. The page has no line, so no word waits for the file.
pub fn empty_page_waits_for_a_hang(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let hangs = |path: &String| {
        !seen.files.contains_key(path)
            && ledger.hung.contains(&Some(path.clone()))
            && told_that_a_call_hangs(path, seen, ledger)
    };
    planted_faults::fault!(
        "holon-file-sync::judge-an-empty-page-waits-for-a-hang-at-its-path",
        seen.store.get(page).is_some_and(|lines| lines.is_empty())
            && path_of_name(page, seen).as_ref().is_some_and(hangs),
        false
    )
}

/// The path that the name of the page gives, when the file of another page
/// stands there.
pub fn taken_path(page: &str, seen: &Seen) -> Option<String> {
    let path = path_of_name(page, seen)?;
    let other = |f: &VaultFile| matches!(&f.page, Some((Some(p), _)) if p != page);
    seen.files.get(&path).is_some_and(other).then_some(path)
}

/// The file at the path of this page has no page id yet, and `by` is the page
/// that Holon made of it.
fn new_file_at_path(page: &str, by: &str, seen: &Seen) -> bool {
    let path = |[title, _]: &[String; 2]| format!("{}.outline", file_name(title));
    let no_id = |f: &VaultFile| matches!(&f.page, Some((None, _)));
    by != page
        && seen.store.contains_key(by)
        && (seen.titles.get(page)).is_some_and(|t| seen.files.get(&path(t)).is_some_and(no_id))
}

/// The page that has the path of this one, while nobody can read its file,
/// which has another name now.
fn waits_behind_an_unread_file(page: &str, by: &str, seen: &Seen, ledger: &Ledger) -> bool {
    by != page
        && taken_path(page, seen).is_none()
        && home(by, seen).is_some_and(|home| told_unreadable(&home, seen, ledger))
}

/// The file of this page went with all others, from this path.
fn went_from(page: &str, file: &str, seen: &Seen) -> bool {
    let known = || seen.paths_of.get(page).is_some_and(|paths| paths.contains(file));
    (seen.all_went.get(page)).is_some_and(|path| path == file || known())
}

/// The page of this known file has another path now, and nobody can read it there.
fn hidden_under_a_new_name(file: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let known = seen.known_pages.iter().filter(|(_, path)| *path == file);
    let mut homes = known.filter_map(|(page, _)| home(page, seen));
    !seen.files.contains_key(file) && homes.any(|at| at != file && ledger.unreadable.contains(&at))
}

/// So many notices tell that the file of this page went with all others.
fn told_gone_together(page: &str, seen: &Seen) -> usize {
    let names = |n: &&Notice| matches!(&n.what, What::GoneTogether { files, .. } if files.iter().any(|f| went_from(page, f.as_str(), seen)));
    seen.notices.iter().filter(names).count()
}

pub const UNREAD_UNDER_A_NEW_NAME: &str =
    "every known file went, and nobody can read the one that has a new name";

pub const NONE_LEFT_TO_READ: &str =
    "files went together beside a file of a known page that nobody can read";

/// ALLGONE1987: only a text with the id of a known page ends it.
fn nobody_can_read_one_that_is_left(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    let What::GoneTogether { files, none_left: true } = &notice.what else {
        return false;
    };
    let went = |file: &FileKey| {
        (seen.all_went.keys()).any(|page| went_from(page, file.as_str(), seen))
    };
    let known = |file: &VaultFile| {
        matches!(&file.page, Some((Some(page), _)) if seen.known_pages.contains_key(page))
    };
    !files.is_empty()
        && files.iter().all(went)
        && (seen.files.iter().filter(|(_, file)| known(file)))
            .all(|(path, _)| told_unreadable(path, seen, ledger))
}

/// The page is no known one, and a notice tells that no known file is there.
fn waits_for_a_known_file(page: &str, seen: &Seen) -> bool {
    let told = |n: &Notice| matches!(n.what, What::GoneTogether { none_left: true, .. });
    seen.none_left && !seen.known_pages.contains_key(page) && seen.notices.iter().any(told)
}

/// A page without lines has no file, and the notice of an emptied vault says why.
pub fn empty_page_of_an_emptied_vault(page: &str, seen: &Seen) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-an-empty-page-has-the-notice-of-an-emptied-vault",
        told_gone_together(page, seen) == 1 || waits_for_a_known_file(page, seen),
        false
    )
}

pub const PATH_FREE_UNSEEN: &str =
    "a page waits for a path whose file just got another name, and Holon did not look again";

/// The path of the name of `page` had the file of `by` when Holon looked, and a
/// person gave that file another name since.
pub fn waits_for_a_path_that_got_free(notice: &Notice, seen: &Seen) -> bool {
    let What::Refused(Cause::PathTaken { by }) = &notice.what else {
        return false;
    };
    let read = |path: &String| {
        let known = seen.known.get(path)?;
        read_outline(known).ok()?.page
    };
    let page = match &notice.about {
        About::Page(page) => page,
        About::File(file) => return exchanged_unseen(file.as_str(), by.id(), &read, seen),
        _ => return false,
    };
    planted_faults::fault!(
        "holon-file-sync::judge-a-path-that-got-free-unseen-is-no-reason",
        path_of_name(page.id(), seen).is_some_and(|path| {
            !seen.files.contains_key(&path) && read(&path).as_deref() == Some(by.id())
        }) && homes(seen).contains_key(by.id()),
        false
    )
}

/// `file` and the file at the path that its page waits for exchanged their
/// names, and Holon did not read `file` since.
fn exchanged_unseen(
    file: &str,
    by: &str,
    read: &dyn Fn(&String) -> Option<String>,
    seen: &Seen,
) -> bool {
    let stands = |path: &str| seen.files.get(path)?.page.as_ref()?.0.clone();
    let waits = read(&file.to_string()).filter(|page| page != by);
    planted_faults::fault!(
        "holon-file-sync::judge-an-exchange-of-two-names-that-is-unseen-is-no-reason",
        waits.is_some_and(|page| {
            let path = path_of_name(&page, seen);
            stands(file).as_deref() == Some(by)
                && path.is_some_and(|path| stands(&path).as_ref() == Some(&page))
        }),
        false
    )
}

/// The path of the name of `page` is the one of `by`, whose file went with all
/// others, and one notice tells that.
fn waits_behind_a_file_that_went(page: &str, by: &str, seen: &Seen) -> bool {
    let path = path_of_name(page, seen);
    planted_faults::fault!(
        "holon-file-sync::judge-a-page-waits-behind-a-file-that-went-with-all",
        path.is_some_and(|path| {
            !seen.files.contains_key(&path) && seen.all_went.get(by) == Some(&path)
        }) && told_gone_together(by, seen) == 1,
        false
    )
}

/// Holon knows the file at the path of this page as the one of the page, and
/// nobody can read which file stands there now.
fn cannot_know_its_file(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let is_of = |text: &String| {
        read_outline(text).is_ok_and(|known| known.page.as_deref() == Some(page))
    };
    let other = |f: &VaultFile| matches!(&f.page, Some((Some(p), _)) if p != page);
    (seen.known.iter()).any(|(path, text)| {
        seen.files.get(path).is_some_and(other)
            && is_of(text)
            && told_unreadable(path, seen, ledger)
    })
}

/// PATHTAKEN1987: the page has no file, and nobody can read which text stands
/// at the path of its name.
fn waits_for_an_unreadable_path(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    let About::Page(page) = &notice.about else {
        return false;
    };
    let path = |[title, _]: &[String; 2]| format!("{}.outline", file_name(title));
    home(page.id(), seen).is_none()
        && (seen.titles.get(page.id())).is_some_and(|t| ledger.unreadable.contains(&path(t)))
}

/// The page stands in a file that nobody can read, or whose read hangs.
fn stands_in_an_unread_file(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let unread =
        |home: &String| told_unreadable(home, seen, ledger) || told_hanging(home, seen, ledger);
    homes(seen).get(page).is_some_and(|h| h.iter().any(unread))
}

/// The page stands in Holon alone, and one notice at the page tells it.
fn told_path_taken(notice: &Notice, page: &str) -> bool {
    matches!((&notice.about, &notice.what),
        (About::Page(p), What::Refused(Cause::PathTaken { .. } | Cause::NoPath(_))) if p.id() == page)
}

pub const PLACEHOLDER_AT_PATH: &str =
    "the file at the path of a page is not on this disk, and one notice tells the page's side";

pub const BELOW_ITS_PATH_TAKEN: &str =
    "the path of a page below another one is taken, and one notice tells it";

/// TWOFACTSTWONOTICES1987: this page can get no file, for the file of another
/// page has its path and is not on this disk.
fn placeholder_at_its_path(notice: &Notice, page: &str, seen: &Seen) -> bool {
    let refused = match (&notice.about, &notice.what) {
        (About::File(path), What::Refused(Cause::DiskRefuses(why)))
            if why.0.contains("Holon cannot read it") =>
        {
            path.as_str()
        }
        _ => return false,
    };
    planted_faults::fault!(
        "holon-file-sync::judge-a-page-whose-path-a-placeholder-has-is-not-told-about-its-file",
        seen.placeholders.contains(refused)
            && home(page, seen).is_none()
            && taken_path(page, seen).as_deref() == Some(refused),
        false
    )
}

fn placeholder_at_a_path(notice: &Notice, seen: &Seen) -> bool {
    seen.store.keys().any(|page| placeholder_at_its_path(notice, page, seen))
}

pub const PATH_NOT_READ: &str =
    "nobody can read the file at the path of a page, and one notice tells it";

pub const CANNOT_GO: &str = "a page cannot leave the store, and a notice tells it";

pub type Broken = Vec<(u8, String)>;
pub type Excused = BTreeMap<&'static str, u64>;

/// Whether the notice names only values that a write tells. That each one
/// stands is judged at rest.
pub fn tells_an_unheld_value(notice: &Notice) -> bool {
    matches!((&notice.about, &notice.what), (About::Page(_), What::NotInFormat(lost))
        if !lost.is_empty() && lost.iter().all(|l| l.field == UNHELD))
}

/// NOTINFILE1987: each page with a file has one notice with exactly the values
/// that a write tells, and no other page has one.
fn unheld_values(seen: &Seen, broken: &mut Broken) {
    let homes = homes(seen);
    let wanted: BTreeMap<_, _> = (seen.unheld.iter())
        .filter(|(page, _)| homes.contains_key(*page))
        .collect();
    let told: Vec<_> = (seen.notices.iter())
        .filter_map(|n| match (&n.about, &n.what) {
            (About::Page(page), What::NotInFormat(lost)) => Some((page.id(), lost)),
            _ => None,
        })
        .collect();
    for (page, values) in &wanted {
        let of_page: Vec<_> = told.iter().filter(|(p, _)| *p == page.as_str()).collect();
        let names = |lost: &[RenderLoss]| {
            let mut all =
                Vec::from_iter((lost.iter()).map(|l| (l.block.id().to_string(), l.value.clone())));
            all.sort();
            all == **values
        };
        if !matches!(of_page[..], [(_, lost)] if names(lost)) {
            broken.push((
                UNHELD_TOLD,
                format!("the file of {page} lacks {values:?}, told is {of_page:?}"),
            ));
        }
    }
    for (page, lost) in told {
        if !wanted.contains_key(&page.to_string()) {
            broken.push((
                UNHELD_TOLD,
                format!("{page} has no file that lacks {lost:?}"),
            ));
        }
    }
}

/// The person took the file of the page away, and Holon asks what to do with
/// the page: only while this notice stands.
pub fn page_waits_for_an_answer(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    ledger.taken.contains(page)
        && seen.notices.iter().any(
            |n| matches!((&n.about, &n.what), (About::Page(p), What::NoFile(why)) if p.id() == page && !matches!(why, WhyNoFile::Going { .. })),
        )
}

/// The file of the page went while another one can be read later: a
/// placeholder, a file in a closed folder, or a read that hangs. A file that
/// nobody can read holds no page back (UNREADABLE).
pub fn page_waits_for_an_unread_file(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    ledger.gone_beside_unreadable.contains(page)
        && ((ledger.unreadable.iter())
            .any(|path| is_read_later(path, seen) && told_unreadable(path, seen, ledger))
            || (ledger.hung_reads.keys()).any(|path| told_hanging(path, seen, ledger)))
}

/// A page of the older notice came back, and the notice names the others until
/// they are back too.
pub fn names_fewer_gone_pages(notice: &Notice, stood: &[Notice]) -> bool {
    let What::GoneAtStart { copies } = &notice.what else {
        return false;
    };
    stood.iter().any(|old| {
        matches!(&old.what, What::GoneAtStart { copies: before }
            if copies.len() < before.len() && copies.iter().all(|at| before.contains(at)))
    })
}

/// Named limit of REMADEAFTERSTOP1987: a stop in the middle of a write looks the
/// same on a disk without an exchange.
pub const TAKEN_OVER_UNREAD: &str =
    "a file that nobody can read stands at the path of another page, and a notice tells it";
pub const GONE_AFTER_EXCHANGE: &str =
    "a file that was deleted after the exchange, before a stop, comes back without a notice";

pub const CAN_BE_ITS_FILE: &str =
    "a page without a file waits for an unreadable one that can be its own, and a notice names both";

/// OPENGONE1987: nobody can read this file, and what Holon last knew of it does
/// not say that it is the file of another page.
fn can_be_its_file(page: &str, path: &str, ledger: &Ledger, seen: &Seen) -> bool {
    let of_another = |text: &String| {
        read_outline(text).is_ok_and(|known| known.page.is_some_and(|of| of != page))
    };
    (ledger.unreadable.contains(path) || ledger.hung_reads.contains_key(path))
        && !seen.known.get(path).is_some_and(of_another)
}

fn told_what_can_be_its_file(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    seen.notices.iter().any(|n| {
        matches!((&n.about, &n.what), (About::Page(p), What::CanBeItsFile(file))
            if p.id() == page && can_be_its_file(page, file.as_str(), ledger, seen))
    })
}

/// The page of the copy lives again, or a later start tells of the copy itself.
pub fn named_at_a_start(notice: &Notice, ledger: &Ledger) -> bool {
    matches!(&notice.what, What::KeptCopy { at, .. } if ledger.gone_copies.contains(at.as_str()))
}

pub fn is_copy_of_older_records(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    matches!(&notice.what, What::KeptCopy { at, .. }
    if ledger.copies_of_older_records.contains(at.as_str())
        || (seen.kept.get(at.as_str())).is_some_and(|text| {
            ledger.copy_of_older_records(text) || ledger.copy_at_a_start(text)
        }))
}

/// The notice of such a copy stands until the user ends it.
pub fn keep_copies_of_older_records(seen: &Seen, ledger: &mut Ledger) {
    let of_older = |n: &&Notice| is_copy_of_older_records(n, seen, ledger);
    let at = |n: &Notice| match &n.what {
        What::KeptCopy { at, .. } => at.as_str().to_string(),
        what => unreachable!("{what:?} is no copy"),
    };
    let copies = Vec::from_iter(seen.notices.iter().filter(of_older).map(at));
    ledger.copies_of_older_records.extend(copies);
}

/// Only the store that a crash lost had the page of this link.
fn links_to_a_lost_page(text: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let mut pages = text.split("[[block:").skip(1).filter_map(|link| link.split(']').next());
    pages.any(|page| ledger.lost_pages.contains(page) && !seen.store.contains_key(page))
}

/// No record knows whose text it is, and no file has all of it.
pub fn is_slot_of_lost_records(notice: &Notice, seen: &Seen) -> bool {
    matches!(&notice.what, What::TextWaitsInSlot(slot)
    if (seen.lost_slots.get(&slot.0)).is_some_and(|text| {
        let words = words_in(text);
        !(seen.files.values()).any(|file| words.is_subset(&words_in(&file.text)))
    }))
}

fn is_read_later(path: &str, seen: &Seen) -> bool {
    let closed = |folder: &String| {
        (path.strip_prefix(folder.as_str())).is_some_and(|rest| rest.starts_with('/'))
    };
    seen.placeholders.contains(path) || seen.closed.iter().any(closed)
}

/// The told kept copies with the id of the page.
fn copies_of_page(page: &str, seen: &Seen) -> usize {
    told_copies(seen).filter(|text| text.contains(page)).count()
}

/// Nobody can read the file of the page, so Holon took the page for a deleted
/// one: a kept copy has its text until the file can be read.
fn went_with_a_copy(path: &str, page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    !seen.store.contains_key(page)
        && told_unreadable(path, seen, ledger)
        && copies_of_page(page, seen) > 0
}

/// The id of a page or a line in such a file.
fn went_with_the_copy_of_its_page(id: &str, seen: &Seen, ledger: &Ledger) -> bool {
    seen.files.iter().any(|(path, file)| {
        matches!(&file.page, Some((Some(page), lines))
            if (page == id || lines.iter().any(|l| l.id.as_deref() == Some(id)))
                && went_with_a_copy(path, page, seen, ledger))
    })
}

pub const CUT_WITHOUT_A_WORD_OF_HOLON: &str =
    "a line is put back until its paste is read: the file that lost it never showed its last word";

/// Holon reads the cut before the paste, and the file of the cut lacks a word
/// of the line.
pub fn cut_without_a_word_of_holon(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    let (About::Line(line), What::PutBack) = (&notice.about, &notice.what) else {
        return false;
    };
    planted_faults::fault!(
        "holon-file-sync::judge-a-cut-line-without-its-last-word-has-no-reason",
        (seen.store.values().flatten())
            .filter(|l| l.id.as_deref() == Some(line.id()))
            .any(|l| ledger.cut_without_a_word_of_holon(line.id(), &l.text)),
        false
    )
}

pub const MOVE_UNDONE: &str = "a git switch undoes a move in Holon, and PutBack tells it";

/// MOVEUNDONEBYSWITCH1987.
pub fn tells_of_an_undone_move(notice: &Notice, ledger: &Ledger) -> bool {
    let (About::Line(line), What::PutBack) = (&notice.about, &notice.what) else {
        return false;
    };
    planted_faults::fault!(
        "holon-file-sync::judge-a-move-that-a-git-switch-undoes-has-no-reason",
        ledger.undone_moves.contains(line.id()),
        false
    )
}

/// OLDERSTOREMOVE1987.
pub const OLDER_STORE_UNDID_A_MOVE: &str =
    "a store that a stop took back undoes a move that the files had, and LinesStay tells it";

/// Each line that the notice names stands on the page that the older store had.
pub fn tells_of_a_move_that_an_older_store_undid(
    notice: &Notice,
    seen: &Seen,
    ledger: &Ledger,
) -> bool {
    let (About::Line(page), What::LinesStay(lines)) = (&notice.about, &notice.what) else {
        return false;
    };
    planted_faults::fault!(
        "holon-file-sync::judge-a-move-that-an-older-store-undid-has-no-reason",
        lines.iter().all(|line| {
            let line = (line.id().to_string(), page.id().to_string());
            ledger.moved_off_older_page.contains(&line) && stands_on(&line.0, &line.1, seen)
        }),
        false
    )
}

fn stands_on(id: &str, page: &str, seen: &Seen) -> bool {
    let lines = seen.store.get(page).into_iter().flatten();
    lines.into_iter().any(|l| l.id.as_deref() == Some(id))
}

/// Such a line that nobody touched since: the store and all files have it only
/// on its old page now, and no notice says so.
fn undone_by_an_older_store_untold(id: &str, page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let in_a_file_of_another_page = (seen.files.values()).any(|file| {
        file.page.as_ref().is_some_and(|(of, lines)| {
            of.as_deref() != Some(page) && lines.iter().any(|l| l.id.as_deref() == Some(id))
        })
    });
    let told = seen.notices.iter().any(|n| match (&n.about, &n.what) {
        (_, What::LinesStay(lines)) => lines.iter().any(|l| l.id() == id),
        (About::Line(line), _) => line.id() == id,
        _ => false,
    });
    ledger.is_untouched(id)
        && stands_on(id, page, seen)
        && !seen.store.keys().any(|on| on != page && stands_on(id, on, seen))
        && !in_a_file_of_another_page
        && !told
}

/// These tell what Holon does now; at rest nobody sees them.
pub fn can_come_for_a_time(notice: &Notice, ledger: &Ledger) -> bool {
    match (&notice.about, &notice.what) {
        // Holon can have read the cut before the paste.
        (About::Line(line), What::PutBack) => ledger.cut_and_changed(line.id()),
        // The file can have had another name since Holon read it.
        (About::Page(page), What::NoFile(WhyNoFile::Going { at })) => {
            ledger.gone_paths.contains(at.as_str()) || ledger.taken.contains(page.id())
        }
        (_, What::NoFile(WhyNoFile::Going { at })) => ledger.gone_paths.contains(at.as_str()),
        (About::Page(page), What::TextWaitsInSlot(_)) => {
            ledger.both_changed(page.id()) || ledger.came_off.contains(page.id())
        }
        // Holon can have read the second file before it went.
        // The same for the file beside it.
        (About::File(file), What::Refused(Cause::SecondFile { home })) => {
            ledger.gone_paths.contains(file.as_str())
                || planted_faults::fault!(
                    "holon-file-sync::judge-a-copy-told-beside-a-file-that-just-went-has-no-reason",
                    ledger.gone_paths.contains(home.as_str()),
                    false
                )
        }
        // Only a saved record can still tell it after a start.
        (About::File(file), What::Refused(Cause::DiskRefuses(_))) => {
            let were = &ledger.were_read_only;
            were.contains("") || were.contains(file.as_str())
        }
        (About::File(file), What::Refused(Cause::CannotWrite(_))) => {
            ledger.were_bad.contains(file.as_str())
        }
        // The file has another text than the one that the user answered about.
        (About::File(file), What::WriteWaits(why)) => {
            why.0 == "the answer cannot be carried out now"
                && ledger.answered.contains(file.as_str())
        }
        _ => false,
    }
}

/// GOINGNOTICE1987: what can keep a page, whose file a person took away, in
/// the store since the last rest.
pub fn something_holds_pages(seen: &Seen, ledger: &Ledger) -> bool {
    !(ledger.unreadable.is_empty() && ledger.were_unreadable.is_empty() && ledger.hung.is_empty())
        || (seen.notices.iter())
            .any(|n| matches!((&n.about, &n.what), (About::File(_), What::Refused(_))))
}

fn is_told_as_going(page: &str, seen: &Seen) -> bool {
    seen.notices.iter().any(|n| {
        matches!((&n.about, &n.what), (About::Page(p), What::NoFile(WhyNoFile::Going { .. }))
            if p.id() == page)
    })
}

/// The page cannot leave the store at this rest, and the cause is told.
fn cannot_go(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let told = |is: &dyn Fn(&Notice) -> bool| seen.notices.iter().any(is);
    seen.going.contains(page)
        && seen.store.contains_key(page)
        && (!seen.placeholders.is_empty() && told(&|n| n.what == What::NotOnThisDisk)
            || !seen.closed.is_empty() && told(&|n| matches!(n.what, What::CannotRead(_)))
            || told(&|n| a_call_hangs(n, ledger)))
}

/// Holon changed the page after its file went, and has not looked at the file
/// that a person put back.
pub fn asks_about_a_file_that_is_back(notice: &Notice, ledger: &Ledger) -> bool {
    matches!((&notice.about, &notice.what), (About::Page(page), What::NoFile(WhyNoFile::GoneWithNews))
        if ledger.back.contains_key(page.id()) && ledger.holon_changed(page.id()))
}

/// The page stays while nobody can read the file that is back, and both is
/// told.
fn goes_when_the_file_is_read(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    matches!((&notice.about, &notice.what), (About::Page(page), What::NoFile(WhyNoFile::Going { at }))
        if ledger.back.get(page.id()).is_some_and(|back| back == at.as_str())
            && seen.store.contains_key(page.id())
            && told_unreadable(at.as_str(), seen, ledger))
}

/// The file of another page came to the path of this one just before Holon
/// wrote there: the page stays, and a notice names the copy of that file.
pub fn written_over(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let off = ledger.written_over.get(page);
    off.is_some_and(|off| told_copies(seen).any(|text| text == off))
}

pub const OVER_ITS_LINE: &str =
    "a page is whole again in the file where a person had put the old file of its line";

pub const REPLACED_WAS_TOLD: &str =
    "a page has a file again after the notice that another file replaced its own one";

/// The person did not delete what the old file showed, and the page was told as
/// one without a file. Now it is whole in a new one.
fn replaced_was_told(name: &str, page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let stands = tokens(&seen.store);
    (ledger.told_replaced.get(page)).is_some_and(|names| {
        names.contains(name)
            && names.iter().all(|name| stands.contains_key(name))
    }) && homes(seen).contains_key(page)
}

pub const LINE_WAITS_UNREAD: &str =
    "the old file of a line stays over the file of its page, beside an unreadable file";

/// `page` is a line of a page whose file nobody can write now, and a notice tells
/// that. The store has each word of the old file, or Holon took it away.
fn new_home_waits(path: &str, page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let homes = homes(seen);
    let waits = |of: &String| match homes.get(of) {
        Some(at) => at.iter().any(|at| told_unreadable(at, seen, ledger)),
        None => seen.notices.iter().any(|n| {
            matches!((&n.about, &n.what), (About::Page(p), What::NoFile(_)) if p.id() == of)
        }),
    };
    let mut on = (seen.store.iter())
        .filter(|(_, lines)| lines.iter().any(|l| l.id.as_deref() == Some(page)));
    let stored: BTreeSet<_> = (seen.store.values().flatten())
        .flat_map(|l| words_in(&l.text))
        .collect();
    let by_holon = |word: &String| {
        (ledger.tokens.get(word))
            .is_some_and(|t| t.at.is_empty() && t.gone_by == Some(Side::Holon))
    };
    on.next().is_some_and(|(of, _)| waits(of))
        && (words_in(&seen.files[path].text).iter()).all(|w| stored.contains(w) || by_holon(w))
}

/// LINETAKESOWNPATH1987: this file shows a line that lives on another page now,
/// and nobody can read the file of that one, so Holon does not write over it.
/// One notice names the page that lost its file here.
fn old_file_waits_unread(path: &str, page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let has = |lines: &[Line], id: &str| lines.iter().any(|l| l.id.as_deref() == Some(id));
    let homes = homes(seen);
    let unread = |of: &String| {
        (homes.get(of)).is_some_and(|at| at.iter().any(|at| told_unreadable(at, seen, ledger)))
    };
    let told = |on: &String| {
        let replaced = |n: &&Notice| {
            matches!((&n.about, &n.what), (About::Page(p), What::NoFile(WhyNoFile::Replaced { by, at }))
                if p.id() == on && by.id() == page && at.as_str() == path)
        };
        seen.notices.iter().filter(replaced).count() == 1
    };
    let shown = read_outline(&seen.files[path].text).map(|outline| outline.lines);
    seen.store.iter().any(|(on, lines)| has(lines, page) && told(on))
        && shown.is_ok_and(|shown| {
            (shown.iter().filter_map(|l| l.id.as_deref()))
                .any(|id| seen.store.iter().any(|(of, lines)| has(lines, id) && unread(of)))
        })
}

pub const PAGE_LINE_WAITS_UNREAD: &str =
    "the old file of a page that is a line now stays beside the unread file of its new page";

/// LINEWAITSFORUNREADFILE1987 for a whole page: nobody can read the file where
/// its line has to go, and one notice names that file.
fn page_waits_as_a_line(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let homes = homes(seen);
    let waits_for = |file: &String| {
        ledger.unreadable.contains(file) && told_of_the_page(file, seen) == 1
    };
    let is_line = |lines: &[Line]| lines.iter().any(|l| l.id.as_deref() == Some(page));
    (seen.store.iter().filter(|(_, lines)| is_line(lines)))
        .any(|(on, _)| homes.get(on).is_some_and(|at| at.iter().any(waits_for)))
}

pub const NAME_AFTER_AN_EXCHANGE: &str =
    "a page has no file of its name after an exchange during a write, and notices tell it";

/// EXCHANGEINWRITE1987: Holon wrote this page over the file of another one, or
/// its own file came off so. A notice names the copy, and one names the page
/// without a file or the second file.
pub fn name_waits_after_an_exchange(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let homes = homes(seen);
    let mut off = told_copies(seen).filter_map(|text| ledger.off_with_another_page.get(text));
    off.any(|(path, of)| {
        let has_no_file = of == page && !homes.contains_key(page);
        let stands_there = homes.get(page).is_some_and(|at| at.contains(path));
        seen.notices.iter().any(|n| match (&n.about, &n.what) {
            (About::Page(p), What::Refused(Cause::PathTaken { .. })) => {
                has_no_file && p.id() == page
            }
            (About::File(_), What::Refused(Cause::SecondFile { home })) => {
                stands_there && home.as_str() == path
            }
            _ => false,
        })
    })
}

/// The renamed file of this page is refused for the one at its old path, where
/// Holon wrote over a new file, and a notice names the copy of that file
/// (NEWATOLDWRITE1987).
fn keeps_its_old_path(page: &str, home: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let of_page = |file: &FileKey| {
        (seen.files.get(file.as_str()))
            .is_some_and(|f| matches!(&f.page, Some((Some(p), _)) if p == page))
    };
    (told_copies(seen).filter_map(|text| ledger.off_with_another_page.get(text)))
        .any(|(path, of)| path == home && of == page)
        && seen.notices.iter().any(|n| {
            matches!((&n.about, &n.what), (About::File(file), What::Refused(Cause::SecondFile { home: at }))
                if at.as_str() == home && of_page(file))
        })
}

/// Two files changed their names just before Holon wrote into one of them: its
/// page stands in both now, and the other page has no file. Only beside the
/// told copy of exactly the text that came off.
pub fn told_beside_a_file_that_came_off(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    let off = told_copies(seen).filter_map(|text| ledger.off_with_another_page.get(text));
    is_about_a_file_that_came_off(notice, seen, off)
}

pub const WAITS_FOR_THE_CALL: &str =
    "a page whose file Holon wrote over has no file while that write hangs, and a notice tells it";

/// Holon's own write took the only file of this page off, and the write or the
/// first look at its slot hangs and is told (EXCHANGEINWRITE1987). The text
/// stands in the slot.
pub fn waits_for_a_hanging_write(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let look_hangs = |path: &String| {
        let home = seen.files.get(path).and_then(|file| file.page.as_ref());
        home.and_then(|(page, _)| page.as_ref())
            .is_some_and(|home| {
                seen.notices
                    .iter()
                    .any(|n| look_at_slot_hangs(n, home, ledger))
            })
    };
    let write_hangs = |path: &String| {
        ledger.hung.contains(&Some(path.clone())) && told_that_a_call_hangs(path, seen, ledger)
    };
    (ledger.off_with_another_page.iter()).any(|(text, (path, of))| {
        of == page && seen.slots.contains(text) && (write_hangs(path) || look_hangs(path))
    })
}

pub const FIRST_WRITE_HANGS: &str =
    "a page without a file waits for its first write, which hangs, and a notice tells it";

/// The page never got a file: a call of its first write did not come back.
pub fn first_write_hangs(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let of_page = |n: &Notice| matches!(&n.about, About::Page(p) if p.id() == page);
    (seen.notices.iter()).any(|n| of_page(n) && a_call_hangs(n, ledger))
}

pub const UNDECIDED: &str =
    "a second file is not decided while the write of its page's file hangs, and a notice tells it";

/// Two files of one page: the one of a write that hangs, and the one that the
/// person gave another name meanwhile.
pub fn undecided_beside_a_hanging_write(files: &[String], seen: &Seen, ledger: &Ledger) -> bool {
    files.len() == 2
        && (ledger.off_with_another_page.values())
            .any(|(path, of)| files.contains(path) && waits_for_a_hanging_write(of, seen, ledger))
}

/// The look at the slot of this page never ends, and this notice tells it.
fn look_at_slot_hangs(notice: &Notice, page: &str, ledger: &Ledger) -> bool {
    matches!((&notice.about, &notice.what), (About::Page(of), What::CannotRead(why))
        if of.id() == page && why.0.ends_with(" hangs") && ledger.hung_slots.contains(page))
}

pub const TEXT_WAITS_FOR_A_HANGING_SLOT: &str =
    "a text waits for a slot of its page, and the look at the slot hangs";

pub fn its_slot_hangs(path: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let Some((Some(page), _)) = seen.files.get(path).and_then(|file| file.page.as_ref()) else {
        return false;
    };
    seen.notices.iter().any(|n| look_at_slot_hangs(n, page, ledger))
}

/// `off`: the path and the page of each text that came off.
fn is_about_a_file_that_came_off<'l>(
    notice: &Notice,
    seen: &Seen,
    mut off: impl Iterator<Item = &'l (String, String)>,
) -> bool {
    match (&notice.about, &notice.what) {
        (
            About::File(_),
            What::Refused(Cause::SecondFile { home }) | What::SecondFile { home, .. },
        ) => off.any(|(path, _)| path == home.as_str()),
        (About::Page(page), What::NoFile(WhyNoFile::Replaced { .. })) => {
            !homes(seen).contains_key(page.id()) && off.any(|(_, of)| of == page.id())
        }
        _ => false,
    }
}

/// A person deleted the file of the page, and an older file of the same page is
/// its file now: the text that it replaced is kept (OLDCOPY1987). Right only
/// while a word of it stands on no page and in no file.
pub fn kept_beside_an_older_file(text: &str, about: &About, seen: &Seen, ledger: &Ledger) -> bool {
    let Some(page) = read_outline(text).ok().and_then(|outline| outline.page) else {
        return false;
    };
    let of_page = |file: &VaultFile| matches!(&file.page, Some((Some(p), _)) if *p == page);
    let on_a_page = (seen.store.values().flatten()).flat_map(|l| word_list(&l.text));
    let in_a_file = seen.files.values().flat_map(|f| words_in(&f.text));
    let stands: BTreeSet<String> = on_a_page.chain(in_a_file).collect();
    ledger.taken.contains(&page)
        && ledger.is_news(&page, &page, about)
        && seen.store.contains_key(&page)
        && seen.files.values().any(of_page)
        && !words_in(text).is_subset(&stands)
}

pub const OLDER_TITLE: &str = "OLDERTITLE1987: an older text became the file of a page, and a told kept copy has the title that went";

/// The text shows the last title that Holon gave its page, which has another
/// one now.
fn keeps_the_last_title(text: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let outline = read_outline(text).ok().filter(|_| !is_org());
    let Some((Some(page), Some(title))) = outline.map(|o| (o.page, o.title)) else {
        return false;
    };
    ledger.last_title(&page) == Some(&title)
        && seen.titles.get(&page).is_some_and(|[now, _]| *now != title)
}

/// The page has the title of its file, and a notice names the copy with the
/// title that went.
fn older_title_is_told(page: &str, home: &str, title: &str, seen: &Seen, ledger: &Ledger) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-an-older-title-in-the-file-is-no-reason",
        seen.files[home].title.as_deref() == Some(title)
            && seen.notices.iter().any(|n| {
                let What::KeptCopy { at, .. } = &n.what else {
                    return false;
                };
                seen.kept.get(at.as_str()).is_some_and(|text| {
                    keeps_the_last_title(text, seen, ledger)
                        && read_outline(text).unwrap().page.as_deref() == Some(page)
                })
            }),
        false
    )
}

/// The page got another title after the start on an older store, and the text
/// shows the title that this store had: the file and the store differed.
pub fn shows_an_older_title(text: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let Ok(outline) = read_outline(text) else {
        return false;
    };
    let (Some(page), Some(title)) = (outline.page, outline.title) else {
        return false;
    };
    ledger.older_titles.get(&page) == Some(&title)
        && seen.titles.get(&page).is_some_and(|[now, _]| *now != title)
}

/// The note tells about a line with a word that its file never showed.
pub fn a_line_stays_with_a_new_word(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    let (About::Line(page), What::LinesStay(lines)) = (&notice.about, &notice.what) else {
        return false;
    };
    let here = seen.store.get(page.id()).into_iter().flatten();
    here.filter_map(|l| Some((l.id.as_deref()?, &l.text)))
        .filter(|(id, _)| lines.iter().any(|line| line.id() == *id))
        .any(|(id, text)| ledger.was_cut_without_new_words(id, text, &notice.about))
}

/// What this notice tells of the things that a person took out.
pub fn news_in(notice: &Notice, seen: &Seen, ledger: &Ledger) -> Vec<News> {
    match (&notice.about, &notice.what) {
        (About::Line(page), What::LinesStay(lines)) => {
            let news = |line: &LineId| (line.id().to_string(), page.id().to_string());
            lines.iter().map(news).collect()
        }
        (about, What::KeptCopy { at, .. }) => (seen.kept.get(at.as_str()))
            .filter(|text| kept_beside_an_older_file(text, about, seen, ledger))
            .and_then(|text| read_outline(text).unwrap().page)
            .map(|page| (page.clone(), page))
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

pub const VALUE_WENT_WITH_THE_ORIGINAL: &str = "the user deleted a line in Holon with its hidden value, and a notice names its copy that lives on";

/// One of a line and its copy was deleted: the other one can have a new id,
/// but it has its words.
pub fn one_of_two_went(token: &str, ledger: &Ledger) -> bool {
    !is_word(token) && ledger.tokens[token].copied && ledger.tokens[token].one_went
}

/// MOVEDTHENDELETED1987, its two sides.
pub const DELETED_BEFORE_THE_NEW_FILE: &str =
    "a line that Holon moved was deleted in its old file alone, and one notice tells that it stays";
/// Holon tells it when the cloud drive brings the text back.
pub const DELETED_BEHIND_A_PLACEHOLDER: &str =
    "a line was deleted in its old file, which became a placeholder before Holon read the deletion";

fn deleted_behind_a_placeholder(id: &str, seen: &Seen) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-a-deletion-behind-a-placeholder-needs-a-notice",
        seen.placeholders.iter().any(|path| {
            let read = seen.known.get(path).and_then(|text| read_outline(text).ok());
            read.is_some_and(|page| page.lines.iter().any(|l| l.id.as_deref() == Some(id)))
        }),
        false
    )
}

/// The person deleted the page, and the line was not on it any more.
pub const MOVED_OFF_A_DELETED_FILE: &str =
    "a line that Holon moved away stays without a notice when its whole old file is deleted";
pub const DELETED_BESIDE_THE_NEW_FILE: &str =
    "a line that Holon moved was deleted in its old file while the new one showed it";
/// Holon cannot know if the person saw the line there, and the notice is true.
pub const DELETED_BESIDE_AND_TOLD: &str =
    "one notice tells of a moved line that was deleted in its old file while the new one showed it";
pub const PAGE_DELETED_IN_THE_OLD_FILE: &str =
    "a line was deleted in its old file while the page that Holon made of it had its own file";
pub const PAGE_DELETED_THERE_AND_TOLD: &str =
    "one notice tells of a deleted line whose page had its own file";
/// OLDTITLEWITHOUTROW1987: the notice is true, and nobody typed the title.
/// The return of the file is no paste of the line.
pub const BACK_WITH_ITS_FILE: &str =
    "a line that was put back went and came again with the whole file of its page";
pub const NAME_OF_A_COPY: &str =
    "a page became a line, and the line has the name of the only copy that is left";
pub const TITLE_IN_ITS_LINE: &str =
    "a title that a person typed into the file of a page is the text of its line";

/// One side deleted the line, and the other one moved it before it saw that
/// (contract, L128 and L129): it can stand where it was moved to.
pub fn moved_while_deleted(line: Option<&str>, ledger: &Ledger) -> bool {
    line.is_some_and(|id| ledger.moved_and_deleted.contains(id))
}

fn second_file_of<'s>(path: &str, seen: &'s Seen) -> Option<&'s str> {
    seen.notices.iter().find_map(|n| match (&n.about, &n.what) {
        (
            About::File(f),
            What::Refused(Cause::SecondFile { home }) | What::SecondFile { home, .. },
        ) if f.as_str() == path => Some(home.as_str()),
        _ => None,
    })
}

/// The file of the page is refused for a file that nobody can read now: this
/// one can still be the file of the page.
fn refused_beside_an_unread_file(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    seen.files.iter().any(|(path, file)| {
        matches!(&file.page, Some((Some(p), _)) if p == page)
            && second_file_of(path, seen).is_some_and(|home| told_unreadable(home, seen, ledger))
    })
}

fn homes(seen: &Seen) -> BTreeMap<String, Vec<String>> {
    let mut homes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (path, file) in &seen.files {
        if second_file_of(path, seen).is_none()
            && let Some((Some(page), _)) = &file.page
        {
            homes.entry(page.clone()).or_default().push(path.clone());
        }
    }
    homes
}

/// The one file of the page.
pub fn home(page: &str, seen: &Seen) -> Option<String> {
    let files = homes(seen).remove(page)?;
    let [home] = <[String; 1]>::try_from(files).ok()?;
    Some(home)
}

/// The name of a file without its folder and its ending.
pub fn stem(path: &str) -> &str {
    let name = path.rsplit_once('/').map_or(path, |(_, name)| name);
    name.strip_suffix(".outline").unwrap_or(name)
}

/// No file can have the name of this title: told of the page, of its file or of
/// the path that the title gives.
pub fn tells_no_name(page: &str, home: &str, seen: &Seen) -> bool {
    seen.notices.iter().any(|n| told_no_name(n, page, home))
}

fn told_no_name(notice: &Notice, page: &str, home: &str) -> bool {
    matches!(&notice.what, What::Refused(Cause::DiskRefuses(_) | Cause::NoPath(_)))
        && match &notice.about {
            About::Page(p) => p.id() == page,
            About::File(file) => {
                file.as_str() == home || home.is_empty() && names::gives_no_name(stem(file.as_str()))
            }
            _ => false,
        }
}

pub const BELOW_A_LONG_NAME: &str =
    "no disk takes the folder of a page below one with a long title, and one notice tells the path";

/// The path in the notice has a folder that no disk takes: the title of a page.
fn below_a_long_name(path: &str, seen: &Seen) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-a-folder-that-no-disk-takes-is-no-reason",
        path.rsplit_once('/').is_some_and(|(folder, _)| {
            let of_pages = seen.titles.values().map(|[title, _]| title);
            // A deleted page still stands above the pages that it left.
            let above = planted_faults::fault!(
                "holon-file-sync::judge-a-long-title-of-a-deleted-page-names-no-folder",
                Vec::from_iter(seen.titles_above.values().flatten()),
                Vec::new()
            );
            let titles = Vec::from_iter(of_pages.chain(above));
            folder.split('/').any(|part| {
                (titles.iter()).any(|title| names::takes_no_disk(title) && file_name(title) == part)
            })
        }),
        false
    )
}

/// The page can get no file, for no disk takes its title or the one of a page
/// above it, and exactly one notice names the path.
pub fn told_below_a_long_name(page: &str, seen: &Seen, _: &Ledger) -> bool {
    let told = |n: &&Notice| {
        matches!((&n.about, &n.what), (About::File(path), What::Refused(Cause::DiskRefuses(_)))
            if (below_a_long_name(path.as_str(), seen) || names::takes_no_disk(stem(path.as_str())))
                && stem(path.as_str()) == file_name(&seen.titles[page][0]))
            || matches!((&n.about, &n.what), (About::Page(p), What::Refused(Cause::NoPath(_)))
                if p.id() == page
                    && planted_faults::fault!(
                        "holon-file-sync::judge-a-page-below-a-long-title-is-told-two-times",
                        true,
                        false
                    ))
    };
    let mut told = seen.notices.iter().filter(told);
    matches!((told.next(), told.next()), (Some(n), None) if matches!(n.about, About::File(_)))
}

pub const BELOW_NO_NAME: &str =
    "no folder can have the name of a title above a page, and one notice tells it";

/// LONGNAME1987, for a title above the page: the page has no file, and this
/// notice is about it or about the path that the titles give it now.
fn tells_no_folder(notice: &Notice, page: &str, seen: &Seen) -> bool {
    let Some(above) = seen.titles_above.get(page) else {
        return false;
    };
    planted_faults::fault!(
        "holon-file-sync::judge-a-page-below-a-name-that-no-folder-has-gets-a-file",
        above.iter().any(|title| names::gives_no_name(title)),
        false
    ) && home(page, seen).is_none()
        && match (&notice.about, &notice.what) {
            (About::Page(p), What::Refused(Cause::NoPath(_))) => p.id() == page,
            (About::File(path), What::Refused(Cause::DiskRefuses(_))) => {
                let titles = above.iter().chain([&seen.titles[page][0]]);
                let names = Vec::from_iter(titles.map(|title| file_name(title)));
                planted_faults::fault!(
                    "holon-file-sync::judge-a-refused-path-of-old-titles-tells-of-the-page",
                    path.as_str() == format!("{}.outline", names.join("/")),
                    true
                )
            }
            _ => false,
        }
}

/// Exactly one notice tells that this page has no file for a title above it.
pub fn told_no_folder(page: &str, seen: &Seen) -> bool {
    let tells = |n: &&Notice| tells_no_folder(n, page, seen);
    seen.notices.iter().filter(tells).count() == 1
}

/// On a disk with one file for all spellings of a name: the file of this path
/// cannot come, for another spelling of it is there, and the user is told.
fn told_other_spelling(notice: &Notice, seen: &Seen) -> bool {
    matches!((&notice.about, &notice.what), (About::File(path), What::Refused(Cause::DiskRefuses(why)))
        if why.0.contains("in another spelling")
            && seen.files.keys().any(|there| names::other_spelling(there, path.as_str())))
}

/// Another file has the name that this one is to get, and the user is told.
pub fn waits_for_its_name(home: &str, seen: &Seen) -> bool {
    seen.notices.iter().any(
        |n| matches!((&n.about, &n.what), (About::File(f), What::Refused(Cause::PathTaken { .. })) if f.as_str() == home),
    )
}

pub const IN_A_COPY_OF_A_START: &str = "RECORDBACK1987: a page went at a start, and the notice of the start names a kept copy with the line";

fn stands_in_a_copy_of_a_start(id: &str, seen: &Seen) -> bool {
    let named = |at: &String| {
        (seen.notices.iter()).any(|n| {
            matches!(&n.what, What::GoneAtStart { copies } if copies.iter().any(|c| c.as_str() == at))
        })
    };
    (seen.kept.iter()).any(|(at, text)| {
        named(at)
            && read_outline(text).is_ok_and(|copy| {
                copy.page.as_deref() == Some(id)
                    || copy.lines.iter().any(|l| l.id.as_deref() == Some(id))
            })
    })
}

/// The kept copies whose notice stands.
fn told_copies(seen: &Seen) -> impl Iterator<Item = &String> {
    seen.kept.iter().filter_map(|(path, text)| {
        let told = |n: &Notice| match &n.what {
            What::KeptCopy { at, .. } => at.as_str() == path,
            What::GoneAtStart { copies } => copies.iter().any(|at| at.as_str() == path),
            _ => false,
        };
        seen.notices.iter().any(told).then_some(text)
    })
}

pub const COPY_STANDS: &str =
    "an older file is the file of the page now, and a kept copy has the later text of the line";

/// OLDCOPY1987 (b): the only file that is left of the page was a refused copy.
/// Its word stands, and a told copy has the line without it.
pub fn older_file_decides(
    name: &str,
    line: &str,
    page: &str,
    seen: &Seen,
    ledger: &Ledger,
) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-an-older-word-stands-without-a-copy",
        ledger.only_a_copy.contains(page)
            || ledger.taken.contains(page) && !ledger.decided.is_empty(),
        true
    ) && a_told_copy_lacks(name, line, page, seen)
}

pub const OLDER_TEXT_CAME_OFF: &str =
    "Holon's write took an older text of the file off, which decides, and a kept copy has the later text of the line";

/// A record had the text that Holon was about to write.
pub const LOST_AND_BACK: &str = "what a stop took out of the store came back, and nobody had deleted it";

pub const ADDED_BELOW_A_CUT_LINE: &str =
    "a line that Holon added below a line that a person cut goes along with it";

pub const TAKEN_ALONG: &str =
    "a line stays below the one that took it along from a file that came and went";

pub const ALONG_OR_IN_A_COPY: &str =
    "a line went along with another one, or a told copy has its page (SWITCHBACK1987)";

pub const LATE_WRITE_BACK: &str =
    "LATEWRITEBACK1987: what a write brought is back after a person deleted it at once under a new name";

/// The word is in the title that Holon made of the line.
pub const TITLE_BESIDE_A_COPY: &str =
    "a person took a word out of a line as Holon made it a page, and a told copy has the line without it";

/// Holon made the page a line of another page, whose file it cannot write now:
/// the old file stays until then.
pub const NEW_HOME_WAITS: &str =
    "the file of a page that became a line stays while the page of the line has no file to write";

pub const LANDED_STANDS: &str =
    "#2082: a word of Holon stands in a carried line, and the old window that carried it did not have the word";
pub const READ_IN_AN_OLD_FILE: &str =
    "a word that was read in the old file of a line stands in the store and in the file of the line";

pub const COPY_OF_A_PAGE_WITHOUT_A_FILE: &str =
    "a kept copy has a line of a page whose file went as another file showed the line changed";

/// SWITCHBACK1987 (ii): nothing says which of the two texts is the later one.
pub fn is_copy_of_a_page_without_a_file(text: &str, ledger: &Ledger) -> bool {
    let has_the_line = read_outline(text).is_ok_and(|copy| {
        ledger.went_with_another_text.iter().any(|(page, was)| {
            copy.page.as_ref() == Some(page)
                && (copy.lines.iter()).any(|l| l.id == was.id && l.text == was.text)
        })
    });
    planted_faults::fault!(
        "holon-file-sync::judge-a-copy-of-a-page-without-a-file-has-no-reason",
        has_the_line,
        false
    )
}

/// A told copy has this line of the page without the word.
pub fn a_told_copy_lacks(name: &str, line: &str, page: &str, seen: &Seen) -> bool {
    let without = |text: &String| {
        read_outline(text).is_ok_and(|outline| {
            outline.page.as_deref() == Some(page)
                && (outline.lines.iter())
                    .any(|l| l.id.as_deref() == Some(line) && !word_list(&l.text).contains(&name.to_string()))
        })
    };
    is_word(name) && told_copies(seen).any(without)
}

pub const NO_NAME_WANTED: &str =
    "a file got its name or its text after a title that gives no name, and Holon asks for no other name";

pub fn asks_about_an_emptied_file(home: &str, seen: &Seen) -> bool {
    seen.notices.iter().any(|n| {
        n.what == What::Refused(Cause::Emptied)
            && matches!(&n.about, About::File(f) if f.as_str() == home)
    })
}

/// The kept copies whose notice stands and that show this name of a file.
fn kept_with_name(name: &str, seen: &Seen) -> usize {
    let start = format!("{name}.kept-");
    let named = |n: &&Notice| match &n.what {
        What::KeptCopy { at, .. } => at.as_str().rsplit('/').next().unwrap().starts_with(&start),
        _ => false,
    };
    seen.notices.iter().filter(named).count()
}

pub const BLOCK_WAITS_IN_A_HANG: &str =
    "a block of a line in a file whose read hangs is not taken in, and a notice tells it";

pub const BLOCK_BELOW_A_NEW_WORD: &str =
    "a block stands below its headline, which has a word more than where the block was put";
pub const BLOCK_OF_A_REPLACED_FILE: &str =
    "a page lives without a file, with the blocks that its file had, and a notice tells it";

fn differ<'a>(
    is: &'a [PlacedBlock],
    wanted: &'a [PlacedBlock],
) -> impl Iterator<Item = &'a PlacedBlock> {
    let more = is.iter().filter(|b| !wanted.contains(b));
    more.chain(wanted.iter().filter(|b| !is.contains(b)))
}

/// Each source block and each image stands on exactly the pages and below the
/// headlines where a person put it, or a kept copy that a notice names has it.
fn blocks_elsewhere(seen: &Seen, ledger: &Ledger, excuse: &mut dyn FnMut(&'static str)) -> Broken {
    let mut broken = Broken::new();
    let homes = homes(seen);
    for (page, wanted) in &ledger.blocks {
        let store = seen.store.get(page).map(|lines| ("Holon", lines));
        let files = homes.get(page).into_iter().flatten();
        let files = files.map(|home| (home.as_str(), &seen.files[home].page.as_ref().unwrap().1));
        let places = store.into_iter().chain(files);
        let mut stands: Vec<_> = places.map(|(at, l)| (at, blocks_of(l))).collect();
        if stands.is_empty() {
            stands.push(("no place", Vec::new()));
        }
        let line_hangs = |(above, _): &PlacedBlock| {
            seen.files.iter().any(|(path, file)| {
                let mut lines = file.page.iter().flat_map(|(_, lines)| lines);
                lines.any(|l| l.text == *above) && told_hanging(path, seen, ledger)
            })
        };
        let stands_somewhere = |block: &PlacedBlock| {
            planted_faults::fault!(
                "holon-file-sync::judge-a-block-goes-beside-a-hanging-read",
                stands.iter().any(|(_, is)| is.contains(block)),
                true
            )
        };
        for (at, is) in stands.iter().filter(|(_, is)| is != wanted) {
            let told = |(_, text): &PlacedBlock| {
                let words = word_list(text);
                told_copies(seen).any(|copy| words.iter().all(|w| words_in(copy).contains(w)))
            };
            // Below the same headline, with a word that the paste does not have.
            let newer = |(above, is): &PlacedBlock, (below, pasted): &PlacedBlock| {
                let pasted = word_list(pasted);
                above == below && word_list(is).iter().any(|w| !pasted.contains(w))
            };
            let gives_way = |(i, w): (&PlacedBlock, &PlacedBlock)| i == w || newer(i, w) && told(w);
            let below_a_new_word = |(i, w): (&PlacedBlock, &PlacedBlock)| {
                planted_faults::fault!(
                    "holon-file-sync::judge-a-headline-with-a-new-word-is-another-one",
                    i == w || i.1 == w.1 && headline_grew(&w.0, &i.0),
                    i == w
                )
            };
            let had = blocks_of(ledger.taken_lines.get(page).map_or(&[][..], Vec::as_slice));
            let lives_without_a_file = planted_faults::fault!(
                "holon-file-sync::judge-a-page-lives-without-the-blocks-of-its-file",
                !homes.contains_key(page) && page_waits_for_an_answer(page, seen, ledger),
                false
            );
            let mut gone = wanted.iter().filter(|b| !is.contains(b));
            if is.iter().all(|b| wanted.contains(b)) && is.len() < wanted.len() && gone.all(told) {
                excuse("a block that is no headline is only in a kept copy");
            } else if is.len() == wanted.len() && is.iter().zip(wanted).all(gives_way) {
                excuse("a pasted block lacks a word of its line, and is in a kept copy");
            } else if is.len() == wanted.len() && is.iter().zip(wanted).all(below_a_new_word) {
                excuse(BLOCK_BELOW_A_NEW_WORD);
            } else if lives_without_a_file
                && wanted.iter().all(|w| is.contains(w))
                && is.iter().all(|b| wanted.contains(b) || had.contains(b))
            {
                excuse(BLOCK_OF_A_REPLACED_FILE);
            } else if differ(is, wanted).all(line_hangs) && wanted.iter().all(stands_somewhere) {
                excuse(BLOCK_WAITS_IN_A_HANG);
            } else {
                broken.push((
                    BLOCK,
                    format!("{at} has for {page} the blocks {is:?}, wanted {wanted:?}"),
                ));
            }
        }
    }
    broken
}

fn title_in_file<'a>(page: &str, seen: &'a Seen) -> Option<&'a String> {
    (!seen.named_by_path.contains(page)).then(|| &seen.titles[page][1])
}

/// Every place where a person finds a typed word.
fn words_to_find(seen: &Seen) -> BTreeSet<String> {
    let store = seen
        .store
        .values()
        .flatten()
        .flat_map(|l| word_list(&l.text));
    // A path holds a part of the name only.
    let names = (seen.named_by_path.iter()).flat_map(|page| word_list(&seen.titles[page][0]));
    let files = seen.files.values().flat_map(|f| words_in(&f.text));
    let kept = told_copies(seen).flat_map(|text| words_in(text));
    let titles = old_titles(seen).flat_map(|(_, title)| word_list(&title));
    let waits = (seen.notices.iter())
        .filter_map(|n| match &n.what {
            What::TextWaitsInSlot(slot) => seen.slot_texts.get(&slot.0),
            _ => None,
        })
        .flat_map(|text| words_in(text));
    let told = kept.chain(titles).chain(waits);
    store.chain(names).chain(files).chain(told).collect()
}

pub fn end_of(seen: &Seen) -> End {
    let shown = |lines: &Vec<Line>| lines.iter().map(|l| (l.depth, l.text.clone())).collect();
    End {
        words: words_to_find(seen),
        homes: homes(seen),
        places: (seen.store.iter())
            .map(|(page, lines)| (page.clone(), shown(lines)))
            .collect(),
        ids: (seen.store.iter())
            .flat_map(|(page, lines)| lines.iter().map(move |l| (page, l)))
            .filter_map(|(page, l)| Some((l.id.clone()?, page.clone())))
            .filter(|(id, _)| id[1..].parse::<usize>().is_ok())
            .collect(),
    }
}

/// How the ends of two orders were compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Same {
    /// With a notice only the words count.
    Words,
    All,
    /// A difference that ORDERFREE1987 permits, by its letter there.
    But(&'static str),
}

const PLACE: Same = Same::But("(a) the place of a line in its page");
const HOLDER: Same = Same::But("(b) which page has the old id");
const COPY: Same = Same::But("(c) one more copy");
pub const ONE_LOOK: &str = "in one order a file was gone before the last ones went";
pub const DELETED_COPY: &str = "a told copy with the last text of a page that the user deleted";
pub const OTHER_BRANCH: &str = "a word is only in the branch that is out, and no read had it";
pub const UNDONE_IN_ONE_ORDER: &str =
    "in one order a job saw a deletion before its undo, and the line lives there";
pub const WINDOW_IN_ONE_ORDER: &str =
    "a carried line has the text of an old window, or the newer one with a notice";
pub const OLD_TEXT_IN_ONE_ORDER: &str =
    "in one order the text of Holon stands with the word that the person replaced, and a notice and a kept copy tell it";
pub const OLD_TEXT_IN_A_COPY: &str =
    "in one order the text of Holon with the word that the person replaced stands only in a told kept copy";
pub const AT_A_FREE_PATH: &str =
    "in one order a deleted page lives at a free path, and in the other it went";
pub const WENT_BESIDE_AN_UNDO: &str =
    "UNDOBESIDEDELETE1987: a line that a person deleted goes after an undo in Holon";
pub const LIVES_BESIDE_AN_UNDO: &str =
    "UNDOBESIDEDELETE1987: a line that a person deleted lives after an undo in Holon";
pub const WENT_WITH_A_NAME: &str =
    "an id that no file showed goes with the old name of a file without an id";
pub const EXCHANGED_NAMES: &str =
    "a person exchanged the names of two files, and a notice tells the title that Holon gave";
pub const NAME_OF_A_PASSED_TITLE: &str =
    "a file keeps the name of an earlier title, and no file can have the name of the new one";
pub const NAME_OF_THE_FIRST_TITLE: &str =
    "a file keeps the name of the first title of its page, and no file can have the name of the new one";
pub const LOOKED_AT_COPY: &str =
    "a look read a copy, no take-in had it, and then the file of the page got another name";
pub const RENAMED_BEFORE_IDS: &str =
    "a new file got another name before it showed its page id, and Holon asks about the page of the old name";
/// UNDOLINE1987: the undo of a line does not keep a page.
pub const WENT_WITH_ITS_FILE: &str =
    "a line that an undo brought back goes with its page: a person deleted the file that showed it";
pub const BELOW_A_TYPED_WORD: &str =
    "a deleted line stays below one with a typed word, and is told";
pub const CUT_FIRST_DOUBLE: &str =
    "a told second line has the word that Holon replaced (CUTFIRSTDOUBLE1987)";
/// CARRIEDOLDTEXT1987: both ends are right, see [`EMPTIED_BESIDE_ITS_PASTE`]
/// and [`EMPTIED_AS_SYNCED`].
pub const EMPTIED_IN_ONE_ORDER: &str =
    "a line that Holon emptied has its told paste beside it in one order, and stands alone in the other";
pub const MET_ANOTHER_TEXT: &str =
    "a person changed a line that had another text in the other order";
pub const UNREAD_EDIT: &str =
    "a person edited a line that Holon deleted, and Holon read the edit in one order only";
pub const DELETED_ANOTHER_LINE: &str =
    "a person of Holon deleted a line that stood at another place in the other order";
pub const DELETION_CAME_OFF: &str =
    "a deletion came off the path in a write of Holon, and the line stays and is told";
pub const PASTE_AFTER_A_DELETION: &str =
    "Holon deleted a line that a person had pasted, and the pasted one stays and is told";
const NAMES: Same = Same::But("which name of two sides the file has");
pub const EITHER_FOLDER: Same =
    Same::But("which name of its page the folder of a new page has, as a person gives another one");
const LEFT_A_LINE: Same =
    Same::But("in one order a page left a line before Holon knew of its paste");

/// One step found another text, so these are not two orders of the same events.
/// The rules judge each of them alone.
pub const OTHER_ACTS: &str = "the persons saw other texts as they acted";
pub const OTHER_FOLDER: &str = "the first file of a page came before or after its place changed";

pub const OTHER_MOMENT: &str = "both orders tell a kept copy, each of its own moment";

/// The person removed the word after the moment of this copy.
fn only_in_a_copy_of_another_moment(word: &str, seen: &Seen, other: &Seen) -> bool {
    let mut lines = seen.store.values().flatten();
    other.removed.contains(word)
        && seen.removed.contains(word)
        && told_copies(seen).any(|text| words_in(text).contains(word))
        && told_copies(other).next().is_some()
        && !lines.any(|l| word_list(&l.text).iter().any(|w| w == word))
        && !seen
            .files
            .values()
            .any(|f| words_in(&f.text).contains(word))
}

/// The persons removed the word here too, and only a kept copy that the user is
/// told of has it.
fn removed_and_only_in_a_copy(word: &str, seen: &Seen) -> bool {
    let mut lines = seen.store.values().flatten();
    seen.removed.contains(word)
        && told_copies(seen).any(|text| words_in(text).contains(word))
        && !lines.any(|l| word_list(&l.text).iter().any(|w| w == word))
        && !seen
            .files
            .values()
            .any(|f| words_in(&f.text).contains(word))
}

/// In `other` the persons removed the word, and the lines with it that they
/// changed had another text there, or no person typed it there. A person saves a
/// whole file, so a kept copy of it can have a removed word of a line that no
/// act names.
fn decided_otherwise(word: &str, seen: &Seen, other: &Seen) -> bool {
    let names_it = |act: &&String| {
        let mut words = act.split(|c: char| !c.is_alphanumeric());
        words.any(|w| w == word)
    };
    let acts = |seen: &'_ Seen| Vec::from_iter(seen.acts.iter().filter(names_it).cloned());
    match other.removed.contains(word) {
        true => {
            acts(seen) != acts(other)
                || seen.acts != other.acts && removed_and_only_in_a_copy(word, seen)
        }
        false => !other.wanted.contains(word) && seen.acts != other.acts,
    }
}

/// A file stays in the folder that the place of its page gave it first.
fn has_an_older_folder(page: &str, a: &Seen, b: &Seen, ends: [&End; 2]) -> bool {
    let firsts = [a, b].map(|seen| seen.first_at.get(page));
    let given = |(seen, end): (&Seen, &End)| {
        let paths = seen.paths_given.get(page);
        let homes = end.homes.get(page).into_iter().flatten();
        paths.is_some_and(|paths| {
            homes
                .chain(seen.first_at.get(page))
                .all(|at| paths.contains(at))
        })
    };
    firsts.iter().all(Option::is_some)
        && firsts[0] != firsts[1]
        && [a, b].into_iter().zip(ends).all(given)
}

pub const MADE_IN_A_RENAME: &str = "which of two names of the file above gives the folder of a new page";

/// `a/b.outline` has the pages below its page in `a/b`.
pub fn folder_of_pages_below(path: &str) -> String {
    path.rsplit_once('.').expect("a page file has an extension").0.to_string()
}

/// The texts of the lines of each page, sorted.
fn texts(end: &End) -> Vec<(&str, &str)> {
    let mut all: Vec<_> = (end.places.iter())
        .flat_map(|(page, lines)| lines.iter().map(move |(_, text)| (&**page, &**text)))
        .collect();
    all.sort();
    all
}

/// The one text that `more` has in addition.
fn one_more<'e>(more: &[(&'e str, &'e str)], less: &[(&str, &str)]) -> Option<&'e str> {
    let at = (0..more.len()).find(|n| less.get(*n) != Some(&more[*n]))?;
    (more[at + 1..] == less[at..]).then_some(more[at].1)
}

fn told_to_stay(id: &str, page: &str, seen: &Seen) -> bool {
    seen.notices.iter().any(|n| match (&n.about, &n.what) {
        (About::Line(of), What::LinesStay(lines)) => {
            of.id() == page && lines.iter().any(|line| line.id() == id)
        }
        _ => false,
    })
}

/// A write of Holon took the text without the line off the path, so the line
/// stays with a notice. In the other order Holon read that text before, and the
/// line went (DELETEDINAWRITE1987).
fn stays_as_its_deletion_came_off(word: &str, seen: &Seen, other: &Seen) -> bool {
    let has = |line: &Line, id: &String| line.id.as_ref() == Some(id);
    seen.store.iter().any(|(page, lines)| {
        lines.iter().any(|line| {
            word_list(&line.text).iter().any(|w| w == word)
                && line.id.as_ref().is_some_and(|id| {
                    seen.deletion_came_off.contains(id)
                        && seen.cut.contains(id)
                        && told_to_stay(id, page, seen)
                        && !other.store.values().flatten().any(|l| has(l, id))
                })
        })
    })
}

/// In the other order Holon had read the pasted line before the user deleted it,
/// so the deletion took this one line.
fn pasted_line_stays(word: &str, seen: &Seen, other: &Seen) -> bool {
    seen.store.values().flatten().any(|line| {
        word_list(&line.text).iter().any(|w| w == word)
            && line.id.as_ref().is_some_and(|id| {
                let told = |n: &Notice| {
                    matches!((&n.about, &n.what), (About::Line(l), What::Overruled(Overruled::Life)) if l.id() == id)
                };
                seen.pasted_and_moved.contains(id)
                    && seen.notices.iter().any(told)
                    && !(other.store.values().flatten()).any(|l| l.id.as_ref() == Some(id))
            })
    })
}

/// All files went, and the orders differ only in pages whose file went before
/// the last one: a look can have seen that or not.
fn only_first_ones_differ(a: &Seen, b: &Seen) -> bool {
    let words = |of: &Seen, other: &Seen| -> BTreeMap<String, BTreeSet<String>> {
        let both = of.store.iter().filter(|(page, _)| other.store.contains_key(*page));
        both.map(|(page, lines)| {
            let words = lines.iter().flat_map(|l| word_list(&l.text));
            (page.clone(), words.collect())
        })
        .collect()
    };
    let first = |page: &&String| [a, b].iter().all(|seen| seen.went_first.contains(*page));
    let in_one = |page: &&String| a.store.contains_key(*page) != b.store.contains_key(*page);
    let mut differ = a.store.keys().chain(b.store.keys()).filter(in_one).peekable();
    let all_went = [a, b].iter().all(|seen| !seen.ever_went.is_empty());
    all_went && differ.peek().is_some() && differ.all(|page| first(&page)) && words(a, b) == words(b, a)
}

/// A person deleted a line with the one above it, which stays in both orders
/// for a word typed in Holon. The line below may go, or stay with a notice
/// (CHILDSTAYS1987).
fn stays_below_a_typed_word(word: &str, seen: &Seen, other: &Seen) -> bool {
    let told = |id: &String, page: &str| told_to_stay(id, page, seen);
    let typed = |line: &Line| {
        let id = line.id.as_ref();
        id.is_some_and(|id| {
            [seen, other]
                .iter()
                .all(|s| s.cut_beside_typed_words.contains(id))
        })
    };
    seen.store.iter().any(|(page, lines)| {
        lines.iter().enumerate().any(|(at, line)| {
            let mut depth = line.depth;
            let mut above = lines[..at].iter().rev().filter(|l| {
                let is = l.depth < depth;
                depth = depth.min(l.depth);
                is
            });
            word_list(&line.text).iter().any(|w| w == word)
                && (line.id.as_ref()).is_some_and(|id| seen.cut.contains(id) && told(id, page))
                && above.any(typed)
        })
    })
}

/// Rule 8 for two orders of one case.
pub fn same_end(a: &Seen, b: &Seen) -> Result<Same, String> {
    let same = same_steps_end(a, b);
    // Other jobs are the widest reason, so an exact one comes before it.
    let exact = planted_faults::fault!(
        "holon-file-sync::judge-other-jobs-hide-the-exact-reason",
        !matches!(same, Err(_) | Ok(Same::But(OTHER_ACTS))),
        same.is_ok()
    );
    if exact {
        return same;
    }
    if differ_by_the_text_met(a, b) {
        Ok(Same::But(MET_ANOTHER_TEXT))
    } else if differ_by_a_line_taken_along(a, b, false) {
        Ok(Same::But(TAKEN_ALONG))
    } else if differ_by_a_line_taken_along(a, b, true) {
        Ok(Same::But(ALONG_OR_IN_A_COPY))
    } else {
        same
    }
}

/// LINEBELOWSTAYS1987: in one order the line went with its own page, in the
/// other one it stays below the line that took it along. All else is equal.
/// `copies`: one order can have the rest of that page in a told copy.
fn differ_by_a_line_taken_along(a: &Seen, b: &Seen, copies: bool) -> bool {
    let mut words = BTreeSet::new();
    let [x, y] = [a, b].map(|seen| {
        let mut rest = seen.clone();
        for (page, lines) in &mut rest.store {
            lines.retain(|line| {
                let along = (line.id.as_ref())
                    .is_some_and(|id| seen.taken_along.contains(&(id.clone(), page.clone())));
                if along {
                    words.extend(word_list(&line.text));
                }
                !along
            });
        }
        end_of(&rest)
    });
    if copies {
        if words.is_empty() {
            return false;
        }
        for seen in [a, b] {
            let texts = told_copies(seen).filter(|text| {
                planted_faults::fault!(
                    "holon-file-sync::judge-no-line-goes-along-beside-a-copy-of-its-page",
                    seen.copies_without_a_file.contains(*text),
                    false
                )
            });
            let deleted = |word: &String| {
                planted_faults::fault!(
                    "holon-file-sync::judge-a-word-that-nobody-deleted-goes-beside-a-told-copy",
                    seen.went_with_a_deleted_file.contains(word),
                    true
                )
            };
            words.extend(texts.flat_map(|text| words_in(text)).filter(deleted));
        }
    }
    let same = planted_faults::fault!(
        "holon-file-sync::judge-two-orders-never-differ-by-a-line-taken-along",
        (x.homes, x.places, x.ids) == (y.homes, y.places, y.ids),
        false
    );
    same && (&x.words ^ &y.words).is_subset(&words)
}

/// The ends are equal without the words that a change of a person met in only
/// one order. Only a change that takes words away can make such a word go.
fn differ_by_the_text_met(a: &Seen, b: &Seen) -> bool {
    let ops = |seen: &Seen| Vec::from_iter(seen.met.iter().map(|(op, _)| *op));
    if ops(a) != ops(b) {
        return false;
    }
    let words = |text: &str| BTreeSet::from_iter(word_list(text));
    let (mut met, mut taken) = (BTreeSet::new(), BTreeSet::new());
    for ((op, was), (_, other)) in a.met.iter().zip(&b.met).filter(|(x, y)| x != y) {
        let both = &words(was) | &words(other);
        if *op != Op::Append {
            taken.extend(both.iter().cloned());
        }
        met.extend(both);
    }
    let (x, y) = (end_of(a), end_of(b));
    let rest = |end: &End| -> Vec<(String, Vec<String>)> {
        let without = |text: &str| {
            let words = word_list(text).into_iter();
            words.filter(|word| !met.contains(word)).collect()
        };
        let mut all = Vec::from_iter(
            (texts(end).into_iter()).map(|(page, text)| (page.to_string(), without(text))),
        );
        all.sort();
        all
    };
    !met.is_empty()
        && (&x.words ^ &y.words).is_subset(&taken)
        && x.homes == y.homes
        && rest(&x) == rest(&y)
}

fn same_steps_end(a: &Seen, b: &Seen) -> Result<Same, String> {
    let told = [a, b]
        .iter()
        .any(|seen| (seen.notices.iter()).any(|n| !tells_an_unheld_value(n)));
    let (x, y) = (end_of(a), end_of(b));
    let other_ends = || match only_first_ones_differ(a, b) {
        true => Ok(Same::But(ONE_LOOK)),
        false => Err(format!("8: two orders of the looks end in {x:?} and {y:?}")),
    };
    let differ = || match a.acts == b.acts {
        true => other_ends(),
        false => Ok(Same::But(OTHER_ACTS)),
    };
    if x.words != y.words {
        let more = [(a, b, &x, &y), (b, a, &y, &x)];
        let each = |may: &dyn Fn(&str, &Seen, &Seen) -> bool| {
            more.iter().all(|(seen, other, more, less)| {
                (more.words.difference(&less.words)).all(|word| may(word, seen, other))
            })
        };
        let reasons = (a.went_unseen.keys()).chain(b.went_unseen.keys());
        for why in reasons {
            let went = |word: &str, _: &Seen, less: &Seen| {
                (less.went_unseen.get(why)).is_some_and(|words| words.contains(word))
            };
            if each(&went) {
                return Ok(Same::But(*why));
            }
        }
        let unwanted = |word: &str, seen: &Seen, _: &Seen| {
            told_copies(seen).any(|t| seen.unwanted.contains(t) && words_in(t).contains(word))
        };
        let replaced = |word: &str, seen: &Seen, _: &Seen| {
            (seen.replaced_beside.get(word))
                .is_some_and(|(page, id)| told_once_that_it_stays(id, page, seen).is_some())
        };
        let kept = |word: &str, seen: &Seen, other: &Seen| {
            other.deleted_in_holon.contains(word) && !seen.deleted_in_holon.contains(word)
        };
        // DELETEDUNREAD1987 for a line: only an edit that Holon read keeps the
        // line, and its notice tells that.
        let edit_was_read = |word: &str, seen: &Seen, less: &Seen| {
            let Some(unread) = less.went_unseen.get(super::UNREAD_WENT) else {
                return false;
            };
            let has = |text: &String| words_in(text).contains(word);
            let edit_stands = (seen.store.values().flatten().map(|line| &line.text))
                .chain(told_copies(seen))
                .any(|text| !words_in(text).is_disjoint(unread));
            let told = |id: &String| {
                planted_faults::fault!(
                    "holon-file-sync::judge-an-unread-edit-brings-a-line-back-without-a-notice",
                    seen.notices.iter().any(|n| {
                        n.what == What::Overruled(Overruled::Life)
                            && matches!(&n.about, About::Line(line) if line.id() == id)
                    }),
                    true
                )
            };
            let is_back = (seen.store.values().flatten())
                .filter(|line| has(&line.text))
                .filter_map(|line| line.id.as_ref())
                .any(|id| less.edited_unread.contains(id) && told(id));
            unread.contains(word)
                || edit_stands && is_back && less.deleted_in_holon.contains(word)
        };
        // BRANCHBACK1987: a write of Holon fell between the two branch changes.
        let in_the_other_branch = |word: &str, _: &Seen, less: &Seen| {
            less.unread_in_the_other_branch.contains(word)
        };
        let lives_after_a_look = |word: &str, seen: &Seen, other: &Seen| {
            planted_faults::fault!(
"holon-file-sync::judge-a-line-lives-after-an-undo-without-a-look",
seen.undone_after_look.contains(word),
true
) && other.undone_unseen.contains(word)
        };
        let went_beside_an_undo =
            |word: &str, _: &Seen, other: &Seen| planted_faults::fault!(
"holon-file-sync::judge-each-line-goes-beside-an-undo-in-one-order",
other.went_beside_an_undo.contains(word),
true
);
        let lives_at_a_free_path = |word: &str, seen: &Seen, other: &Seen| {
            planted_faults::fault!(
                "holon-file-sync::judge-a-page-at-a-free-path-ends-the-same-in-each-order",
                seen.at_a_free_path.iter().any(|page| {
                    !other.store.contains_key(page)
                        && !other.files.values().any(|f| {
                            f.page.as_ref().is_some_and(|(id, _)| id.as_ref() == Some(page))
                        })
                        && (seen.store.get(page).into_iter().flatten())
                            .any(|line| word_list(&line.text).iter().any(|w| w == word))
                }),
                false
            )
        };
        // #2082 in the order that saw the line gone before it saw it pasted.
        let of_a_window = |word: &str, seen: &Seen, other: &Seen| {
            (seen.from_a_window.iter()).any(|(id, old)| {
                let has = |text: &str| word_list(text).iter().any(|w| w == word);
                let is_old = |seen| text_of(id, seen) == Some(old);
                other.from_a_window.get(id) == Some(old)
                    && text_of(id, seen).is_some_and(has)
                    && is_old(seen) != is_old(other)
                    && [seen, other].iter().all(|s| is_old(s) || told_old_text(id, s))
            })
        };
        // The person typed over a pasted line that Holon had changed too. After a
        // look at the paste the two texts are one, before it the one of Holon stands.
        let replaced_and_told = |word: &str, seen: &Seen, other: &Seen| {
            let copies: Vec<_> = told_copies(seen).map(String::as_str).collect();
            (seen.store.values().flatten()).any(|line| {
                let (Some(id), words) = (&line.id, word_list(&line.text)) else {
                    return false;
                };
                let Some(joined) = text_of(id, other).map(word_list) else {
                    return false;
                };
                let is_of_the_person = |text: &String| {
                    let typed = word_list(text);
                    !typed.is_empty()
                        && !typed.iter().any(|w| w == word)
                        && typed.iter().all(|w| joined.contains(w))
                };
                let told = planted_faults::fault!(
                    "holon-file-sync::judge-a-replaced-word-stands-in-one-order-untold",
                    told_as(id, Overruled::OldText, seen)
                        && cut_words::texts_of(id, &copies).iter().any(is_of_the_person),
                    true
                );
                words.iter().any(|w| w == word)
                    && !joined.iter().any(|w| w == word)
                    && words.iter().all(|w| w == word || joined.contains(w))
                    && told
            })
        };
        let beside_an_emptied_line = |word: &str, seen: &Seen, other: &Seen| {
            planted_faults::fault!(
                "holon-file-sync::judge-an-emptied-line-ends-the-same-in-each-order",
                other.went_empty.iter().any(|(id, text)| {
                    let at = (seen.store.iter()).find(|(_, lines)| {
                        (lines.iter()).any(|l| l.id.as_ref() == Some(id) && l.text.is_empty())
                    });
                    word_list(text).iter().any(|w| w == word)
                        && text_of(id, other) == Some("")
                        && at.is_some_and(|(page, _)| {
                            emptied_beside_its_paste(id, page, text, seen)
                        })
                }),
                false
            )
        };
        // The reverse: the text of the person stands, and the one of Holon is in
        // the copy. In the other order both are one text.
        let replaced_in_a_copy = |word: &str, seen: &Seen, other: &Seen| {
            let copies: Vec<_> = told_copies(seen).map(String::as_str).collect();
            (seen.store.values().flatten()).any(|line| {
                let Some(id) = &line.id else { return false };
                let Some(joined) = text_of(id, other).map(word_list) else {
                    return false;
                };
                let typed = word_list(&line.text);
                let is_of_holon = |text: &String| {
                    let held = word_list(text);
                    held.iter().any(|w| w == word)
                        && held.iter().all(|w| w == word || joined.contains(w))
                        && joined.iter().all(|w| typed.contains(w) || held.contains(w))
                };
                !typed.is_empty()
                    && typed.len() < joined.len()
                    && typed.iter().all(|w| joined.contains(w))
                    && !joined.iter().any(|w| w == word)
                    && planted_faults::fault!(
                        "holon-file-sync::judge-a-text-of-holon-goes-in-one-order-without-a-copy",
                        cut_words::texts_of(id, &copies).iter().any(is_of_holon),
                        true
                    )
            })
        };
        // A write of Holon fell between the cut and the paste of a line with all
        // below it: a deleted line came back below the second text.
        let below_a_told_double = |word: &str, seen: &Seen, _: &Seen| {
            seen.deleted_in_holon.contains(word)
                && (seen.store.iter()).any(|(page, lines)| {
                    (lines.iter().enumerate()).any(|(at, line)| {
                        let upper = lines[..at].iter().rfind(|l| l.depth < line.depth);
                        word_list(&line.text).iter().any(|w| w == word)
                            && (line.id.as_ref()).is_some_and(|id| told_as(id, Overruled::Life, seen))
                            && upper.is_some_and(|upper| stands_twice_and_told(upper, page, seen))
                    })
                })
        };
        return if each(&replaced) || each(&below_a_told_double) {
            Ok(Same::But(CUT_FIRST_DOUBLE))
        } else if each(&beside_an_emptied_line) {
            Ok(Same::But(EMPTIED_IN_ONE_ORDER))
        } else if each(&in_the_other_branch) {
            Ok(Same::But(OTHER_BRANCH))
        } else if each(&unwanted) {
            Ok(Same::But(DELETED_COPY))
        } else if each(&stays_below_a_typed_word) {
            Ok(Same::But(BELOW_A_TYPED_WORD))
        } else if each(&stays_as_its_deletion_came_off) {
            Ok(Same::But(DELETION_CAME_OFF))
        } else if each(&pasted_line_stays) {
            Ok(Same::But(PASTE_AFTER_A_DELETION))
        } else if x.homes == y.homes && each(&edit_was_read) {
            Ok(Same::But(UNREAD_EDIT))
        } else if each(&kept) {
            Ok(Same::But(DELETED_ANOTHER_LINE))
        } else if each(&only_in_a_copy_of_another_moment) {
            Ok(Same::But(OTHER_MOMENT))
        } else if each(&decided_otherwise) {
            Ok(Same::But(OTHER_ACTS))
        } else if each(&|word, _, other| other.in_place_of_a_paste.contains(word)) {
            Ok(Same::But(IN_PLACE_OF_ITS_PASTE))
        } else if each(&lives_after_a_look) {
            Ok(Same::But(UNDONE_IN_ONE_ORDER))
        } else if each(&went_beside_an_undo) {
            Ok(Same::But(WENT_BESIDE_AN_UNDO))
        } else if each(&lives_at_a_free_path) {
            Ok(Same::But(AT_A_FREE_PATH))
        } else if each(&of_a_window) {
            Ok(Same::But(WINDOW_IN_ONE_ORDER))
        } else if (&x.homes, &x.ids) == (&y.homes, &y.ids) && each(&replaced_and_told) {
            Ok(Same::But(OLD_TEXT_IN_ONE_ORDER))
        } else if (&x.homes, &x.ids) == (&y.homes, &y.ids) && each(&replaced_in_a_copy) {
            Ok(Same::But(OLD_TEXT_IN_A_COPY))
        } else {
            other_ends()
        };
    }
    if told {
        return Ok(Same::Words);
    }
    if x.homes != y.homes {
        let other = |page: &&String| x.homes.get(*page) != y.homes.get(*page);
        let mut all = x.homes.keys().chain(y.homes.keys()).filter(other);
        if all.all(|page| a.both_named.contains(page)) {
            return Ok(NAMES);
        }
    }
    // The folder of a page follows the line above it. Each page keeps as many
    // files as in the other order.
    let left: BTreeSet<_> = &a.left_a_line ^ &b.left_a_line;
    let either: BTreeSet<_> = &a.either_folder & &b.either_folder;
    let files = |end: &End| -> Vec<_> {
        (end.homes.iter())
            .map(|(page, at)| {
                let folders = [a, b].map(|seen| seen.made_in_a_rename.get(page));
                let path = |path: &String| match path.rsplit_once('/') {
                    Some((folder, name)) if folders.iter().flatten().any(|f| f.contains(folder)) && !excuse_out!("holon-file-sync::judge-a-page-made-in-a-rename-has-one-folder", "holon-file-sync::judge-a-page-made-in-a-rename-or-by-either-name-has-one-folder", "holon-file-sync::judge-a-page-made-in-a-rename-has-no-older-folder") => {
                        name.to_string()
                    }
                    _ => path.clone(),
                };
                let other = left.contains(page) && !excuse_out!("holon-file-sync::judge-a-page-that-left-a-line-has-one-folder")
                    || either.contains(page) && !excuse_out!("holon-file-sync::judge-a-page-made-beside-a-new-name-has-one-folder", "holon-file-sync::judge-a-page-made-beside-a-new-name-has-no-older-folder", "holon-file-sync::judge-a-page-made-in-a-rename-or-by-either-name-has-one-folder")
                    || has_an_older_folder(page, a, b, [&x, &y]) && !excuse_out!("holon-file-sync::judge-a-page-has-no-older-folder", "holon-file-sync::judge-a-page-made-beside-a-new-name-has-no-older-folder", "holon-file-sync::judge-a-page-made-in-a-rename-has-no-older-folder");
                let paths = (!other).then(|| at.iter().map(path).collect::<Vec<_>>());
                (page.clone(), at.len(), paths)
            })
            .collect()
    };
    if files(&x) != files(&y) {
        return differ();
    }
    let (s, t) = (texts(&x), texts(&y));
    if s == t {
        return Ok(match (x.places == y.places, x.ids == y.ids) {
            (_, false) => HOLDER,
            _ if x.homes != y.homes => {
                let other = |page: &&String| x.homes.get(*page) != y.homes.get(*page);
                let mut others = x.homes.keys().filter(other);
                let mut others_made = others.clone();
                let made = |page: &String| {
                    [a, b].iter().any(|seen| seen.made_in_a_rename.contains_key(page))
                };
                if others.clone().any(|page| left.contains(page)) {
                    LEFT_A_LINE
                } else if others.all(|page| either.contains(page)) {
                    EITHER_FOLDER
                } else if others_made.all(|page| made(page)) {
                    Same::But(MADE_IN_A_RENAME)
                } else {
                    Same::But(OTHER_FOLDER)
                }
            }
            (false, true) => PLACE,
            (true, true) => Same::All,
        });
    }
    // The order that shows the copy must have the reason for it.
    let (more, reasons) = match s.len() > t.len() {
        true => (one_more(&s, &t), &a.may_double),
        false => (one_more(&t, &s), &b.may_double),
    };
    let may = |text: &str| word_list(text).iter().any(|w| reasons.contains(w));
    match more {
        Some(text) if may(text) => Ok(COPY),
        _ => differ(),
    }
}

pub const EMPTIED_FILE_OF_A_DELETED_PAGE: &str =
    "a file without lines, whose page the user deleted in Holon, asks";

/// Holon asks about a file from which a person took all lines; the page stands
/// until the answer.
pub fn an_emptied_file_asks(path: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let emptied = |f: &VaultFile| {
        matches!(&f.page, Some((Some(page), lines))
            if lines.is_empty() && ledger.emptied.contains(page))
    };
    seen.files.get(path).is_some_and(emptied)
        && seen.notices.iter().any(|n| {
            matches!((&n.about, &n.what), (About::File(f), What::Refused(Cause::Emptied)) if f.as_str() == path)
                && n.question.is_some()
        })
}

/// Nobody can read the file now, and the user is told so.
pub fn told_unreadable(path: &str, seen: &Seen, ledger: &Ledger) -> bool {
    ledger.unreadable.contains(path) && told_as_unreadable(path, seen).next().is_some()
}

/// How many notices name the file. That of its closed folder counts only when
/// none does.
fn told_of_the_page(path: &str, seen: &Seen) -> usize {
    let of_file = |n: &&Notice| matches!(&n.about, About::File(f) if f.as_str() == path);
    match told_as_unreadable(path, seen).filter(of_file).count() {
        0 => told_as_unreadable(path, seen).count(),
        told => told,
    }
}

/// The notices that nobody can read the file, or list its folder.
fn told_as_unreadable<'s>(path: &'s str, seen: &'s Seen) -> impl Iterator<Item = &'s Notice> {
    let closed = move |folder: &str| {
        seen.closed.contains(folder)
            && (path.strip_prefix(folder)).is_some_and(|rest| rest.starts_with('/'))
    };
    (seen.notices.iter()).filter(move |n| match (&n.about, &n.what) {
        (About::File(f), What::CannotRead(_)) => f.as_str() == path || closed(f.as_str()),
        (About::File(f), What::NotOnThisDisk) => f.as_str() == path,
        _ => false,
    })
}

/// Nobody can read a text that Holon took off the path of this page.
fn is_about_an_unread_slot(notice: &Notice, ledger: &Ledger) -> bool {
    matches!((&notice.about, &notice.what), (About::Page(page), What::CannotRead(_))
        if ledger.unread_slots.values().any(|of| of == page.id()))
}

/// Holon does not know what it took off the path of this page, and says so.
fn told_of_an_unread_slot(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let at_page = |n: &Notice| matches!(&n.about, About::Page(p) if p.id() == page);
    (seen.notices.iter()).any(|n| at_page(n) && is_about_an_unread_slot(n, ledger))
}

/// Nobody can list the folder of this file now, and the user is told so.
fn in_a_closed_folder(path: &str, seen: &Seen) -> bool {
    seen.notices.iter().any(|n| {
        matches!((&n.about, &n.what), (About::File(folder), What::CannotRead(_))
            if seen.closed.contains(folder.as_str())
                && path.strip_prefix(folder.as_str()).is_some_and(|rest| rest.starts_with('/')))
    })
}

/// A conflict file, a placeholder and a folder that nobody can list have one
/// notice each, with its own word.
fn not_told_once(seen: &Seen, ledger: &Ledger) -> Vec<String> {
    let told = |path: &String, is: fn(&What) -> bool| {
        let about = |n: &&Notice| matches!(&n.about, About::File(f) if f.as_str() == path);
        let notices = seen.notices.iter().filter(about);
        let notices = notices.filter(|n| !a_call_hangs(n, ledger));
        let notices: Vec<_> = notices.collect();
        let two_facts = seen.placeholders.contains(path) && is_two_facts(&notices, seen);
        let once = two_facts || matches!(notices[..], [n] if is(&n.what));
        (!once).then(|| format!("{path} is not told once: {notices:?}"))
    };
    let conflict = |what: &What| *what == What::SyncConflictFile;
    let placeholder = |what: &What| *what == What::NotOnThisDisk;
    let closed = |what: &What| matches!(what, What::CannotRead(_));
    (seen
        .conflicts
        .iter()
        .filter_map(|path| told(path, conflict)))
    .chain((seen.placeholders.iter()).filter_map(|path| told(path, placeholder)))
    .chain((seen.closed.iter()).filter_map(|path| told(path, closed)))
    .collect()
}

/// NOFILEUNREAD1987: the person took the file of a changed page away, and
/// nobody is asked while a file that cannot be read can have the page.
pub fn question_waits_for_an_unread_file(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    ledger.taken.contains(page)
        && (ledger.contested(page) || ledger.came_off.contains(page))
        && an_unread_file_has_any_page(seen, ledger)
}

/// NOFILEUNREAD1987: the person put the file of another page over the one of
/// this page, and nobody is told while an unread file can have the page.
pub fn replaced_page_waits_for_an_unread_file(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-a-replaced-page-is-told-beside-a-file-that-nobody-can-read",
        ledger.taken.contains(page)
            && taken_path(page, seen).is_some()
            && an_unread_file_has_any_page(seen, ledger),
        false
    )
}

/// Nobody can read a file, the person is told so, and its last known text does
/// not say which page it has now.
fn an_unread_file_has_any_page(seen: &Seen, ledger: &Ledger) -> bool {
    let moved = |path: &String| {
        let of = (seen.files.get(path)).and_then(|f| f.page.as_ref()?.0.as_ref());
        of.and_then(|of| seen.titles.get(of))
            .is_some_and(|[title, _]| file_name(title) != stem(path))
    };
    let changed = |path: &String| seen.known.contains_key(path) && seen.other_stamp.contains(path);
    (ledger.unreadable.iter())
        .filter(|path| told_unreadable(path, seen, ledger))
        .any(|path| is_new_to_holon(path, seen) || moved(path) || changed(path))
}

fn is_new_to_holon(path: &str, seen: &Seen) -> bool {
    !(seen.titles.values()).any(|[title, _]| file_name(title) == stem(path))
}

/// A question about the page is untrue then.
fn an_unread_file_can_have(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let has_it = |path: &String| homes(seen).get(page).is_some_and(|h| h.contains(path));
    (ledger.unreadable.iter())
        .filter(|path| told_unreadable(path, seen, ledger))
        .any(|path| is_new_to_holon(path, seen) || has_it(path))
}

/// A read or the take-in of the file never ends, and the user is told so.
pub fn told_hanging(path: &str, seen: &Seen, ledger: &Ledger) -> bool {
    (ledger.hung_reads.contains_key(path) || ledger.hung_jobs.contains(path)) && told_that_a_call_hangs(path, seen, ledger)
}

pub const HANG_OF_ITS_PATH: &str =
    "a page waits for a job that hangs at a path that its file had, and a notice tells it";
pub const BELOW_A_HANG: &str =
    "a new page waits for its folder: the page above waits for a job that hangs, and a notice tells it";

/// HANGOFPAGE1987: the file of the page has or had since the last rest the path
/// at which a job hangs.
pub fn waits_for_a_hang_of_its_path(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-a-page-waits-only-for-a-hang-at-its-path-now",
        (seen.paths_of.get(page)).is_some_and(|paths| {
            paths.iter().any(|path| told_hanging(path, seen, ledger))
        }),
        false
    )
}

/// The page above gives the folder of the first file of this page.
pub fn waits_below_a_hang(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-a-new-page-waits-for-no-hang-of-the-page-above",
        !seen.known_of_page.contains_key(page)
            && !seen.first_at.contains_key(page)
            && (seen.page_above.get(page))
                .is_some_and(|above| waits_for_a_hang_of_its_path(above, seen, ledger)),
        false
    )
}

pub fn told_that_a_call_hangs(path: &str, seen: &Seen, ledger: &Ledger) -> bool {
    seen.notices.iter().any(|n| {
        matches!(&n.about, About::File(f) if f.as_str() == path) && a_call_hangs(n, ledger)
    })
}

pub const IN_A_HANGING_FILE: &str = "a page or a line stands only in a file whose job hangs";

/// The page or the line stands in a file whose job hangs. A line that Holon
/// knew there before that read is no such line while it has the page.
pub fn stands_in_a_hanging_file(id: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let has = |lines: &[Line]| lines.iter().any(|l| l.id.as_deref() == Some(id));
    seen.files.iter().any(|(path, file)| {
        let Some((Some(page), lines)) = &file.page else {
            return false;
        };
        let knew = planted_faults::fault!(
"holon-file-sync::judge-a-line-that-holon-knew-stands-only-in-a-hanging-file",
seen.store.contains_key(page),
false
)
            && match ledger.hung_reads.get(path) {
                Some(text) => shows(text, id),
                None => file_had(page, id, seen),
            };
        // Its last sync has a line that no take-in gave to the page yet.
        let never_came = planted_faults::fault!(
            "holon-file-sync::judge-a-line-of-the-last-sync-is-always-in-its-page",
            ledger.came_back.contains(id) && !ledger.store_had_again.contains(id),
            false
        );
        (page == id || has(lines) && (!knew || never_came)) && told_hanging(path, seen, ledger)
    })
}

/// The text that Holon knows of the file of the page has the line.
fn file_had(page: &str, id: &str, seen: &Seen) -> bool {
    (seen.known_of_page.get(page)).is_some_and(|text| shows(text, id))
}

fn shows(text: &str, id: &str) -> bool {
    let outline = read_outline(text).expect("a text that Holon knows");
    outline.lines.iter().any(|l| l.id.as_deref() == Some(id))
}

/// The line went from a file that Holon read into this one, which nobody can
/// read. A line that Holon knew in this file is no such line.
pub fn stands_in_an_unreadable_file(id: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let has = |lines: &[Line]| lines.iter().any(|l| l.id.as_deref() == Some(id));
    seen.files.iter().any(|(path, file)| {
        let Some((Some(page), lines)) = &file.page else {
            return false;
        };
        has(lines) && !file_had(page, id, seen) && told_unreadable(path, seen, ledger)
    })
}

pub const NO_PAGE_IN_A_HANG: &str = "a call of the job of a file of no page hangs";
pub const ROW_WAITS_FOR_A_HANG: &str =
    "the row of an empty slot stays while a call for the file of its page hangs, and a notice tells it";

pub fn row_waits_for_a_hang(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    seen.files.iter().any(|(path, file)| {
        matches!(&file.page, Some((Some(of), _)) if of == page)
            && told_that_a_call_hangs(path, seen, ledger)
    })
}
pub const NEVER_READ: &str = "the file of a page that Holon never met is told as unreadable";

/// Holon never had a text of this file or of its page, and tells the file.
fn waits_unread(path: &str, page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    !seen.store.contains_key(page)
        && !seen.known.contains_key(path)
        && !seen.known_of_page.contains_key(page)
        && told_unreadable(path, seen, ledger)
}

pub const BACK_UNREAD: &str = "a deleted page whose file is back waits until it can be read";

/// The file tells the page, and its notice tells that nobody can read it yet.
/// `id`: the page or one of its lines.
fn is_back_unread(path: &str, id: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let of_page = (seen.files.get(path)).is_some_and(|file| {
        matches!(&file.page, Some((Some(page), lines))
            if (page == id || lines.iter().any(|l| l.id.as_deref() == Some(id)))
                && !seen.store.contains_key(page)
                && ledger.back_unread.contains(page))
    });
    planted_faults::fault!(
        "holon-file-sync::judge-a-page-that-is-back-unread-lives-at-once",
        of_page && told_unreadable(path, seen, ledger),
        false
    )
}

/// A person deleted the page in Holon, or made a line of it, and Holon cannot
/// ask its file.
pub fn shows_a_page_that_went(path: &str, page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let deleted = ledger.tokens.get(page).is_some_and(|t| t.at.is_empty());
    (deleted || ledger.as_lines.contains_key(page)) && told_unreadable(path, seen, ledger)
        || deleted && told_read_only(path, seen, ledger)
}

/// A call that never ends keeps the write of its own file, and of no other one.
pub fn a_call_hangs(notice: &Notice, ledger: &Ledger) -> bool {
    let of = |hung: &Option<String>| match (hung, &notice.about) {
        (Some(path), About::File(file)) => path == file.as_str(),
        _ => true,
    };
    let job = matches!(&notice.about, About::File(file)
        if ledger.hung_jobs.contains(file.as_str()));
    let hangs = |why: &Reason| why.0.ends_with(" hangs");
    let told = match (&notice.about, &notice.what) {
        (_, What::WriteWaits(why)) | (About::Vault, What::CannotRead(why)) => hangs(why),
        _ => false,
    };
    told && (job || ledger.hung.iter().any(of))
}

/// A call ended with this failure, and Holon has not rested since: at a rest it
/// has tried again.
pub fn a_call_failed(notice: &Notice, ledger: &Ledger) -> bool {
    let (file, why) = match (&notice.about, &notice.what) {
        (About::File(file), What::WriteWaits(why)) => (Some(file.as_str()), why),
        (About::File(file), What::CannotRead(why))
            if planted_faults::fault!(
                "holon-file-sync::judge-a-read-that-hung-and-failed-is-no-reason",
                true,
                false
            ) =>
        {
            (Some(file.as_str()), why)
        }
        (About::Vault, What::RecordNotSaved(why)) => (None, why),
        _ => return false,
    };
    let of = |path: &Option<String>| file.is_none() || path.is_none() || path.as_deref() == file;
    (ledger.failed.iter()).any(|(path, reason)| of(path) && why.0.contains(reason.as_str()))
}

/// Holon cannot look at such a file, so it cannot tell that the page has two.
fn told_that_it_hangs(path: &str, seen: &Seen, ledger: &Ledger) -> bool {
    seen.notices.iter().any(|n| {
        matches!(&n.about, About::File(f) if f.as_str() == path) && a_call_hangs(n, ledger)
    })
}

/// The user deleted the page or the line in Holon, and a file that does not
/// show the value brought it back.
pub fn back_without_its_value(id: &str, page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let token = &ledger.tokens[id];
    // A copy of the file shows it, and no person wants it on a page.
    let only_in_copies = planted_faults::fault!(
        "holon-file-sync::judge-a-value-that-went-is-lost-while-a-copy-shows-its-line",
        token.pages() == 0 && token.gone_by == Some(Side::Holon),
        false
    );
    let against = (token.at.is_empty() || only_in_copies)
        && (ledger.contested_now(id)
            || ledger.contested_now(page)
            || ledger.deleted_in_an_older_store.contains(id));
    !seen.hidden.contains_key(id) && (against || ledger.came_back.contains(id))
}

/// The value went with the original of a copied line. The note of the page of
/// the copy does not tell that.
pub fn value_went_with_the_original(id: &str, seen: &Seen, ledger: &Ledger) -> bool {
    !seen.hidden.contains_key(id) && ledger.original_went_in_holon(id) && life_told(id, id, seen)
}

pub const MOVED_AFTER_ITS_PAGE_CAME_BACK: &str = "a line came back with its page and without its hidden value, a notice names the page, and then the line went to another page";

/// The take-in that makes the page again hangs, so its note is still to come.
fn comes_back_in_a_hang(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let shows = |path: &String| {
        let shown = seen.files.get(path).and_then(|file| file.page.as_ref());
        shown.is_some_and(|(of, _)| of.as_deref() == Some(page))
    };
    planted_faults::fault!(
        "holon-file-sync::judge-the-note-of-a-page-that-comes-back-does-not-wait-for-a-hang",
        (ledger.hung_jobs.iter()).any(|path| shows(path) && told_hanging(path, seen, ledger)),
        false
    )
}

/// The line lost its value when its page came back, not when it moved.
pub fn moved_after_its_page_came_back(id: &str, seen: &Seen, ledger: &Ledger) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-a-line-that-moved-after-its-page-came-back-has-no-reason",
        !seen.hidden.contains_key(id)
            && (ledger.again_on.get(id)).is_some_and(|page| {
                life_told(page, page, seen) || comes_back_in_a_hang(page, seen, ledger)
            }),
        false
    )
}

/// The note of a page that came back tells about its lines too.
pub fn life_told(id: &str, page: &str, seen: &Seen) -> bool {
    seen.notices.iter().any(|n| {
        n.what == What::Overruled(Overruled::Life)
            && matches!(&n.about, About::Line(l) if [id, page].contains(&l.id()))
    })
}

pub const COPY_KEEPS_A_DELETED_PAGE: &str =
    "a page that Holon deleted lives on in a copy of its file, and a notice says so";

/// COPYOFDELETED1987: Holon took its file off, and the copy has an own word.
fn copy_keeps_a_deleted_page(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    ledger.went_in_holon(page)
        && planted_faults::fault!(
            "holon-file-sync::judge-a-copy-keeps-a-deleted-page-in-silence",
            life_told(page, page, seen),
            true
        )
}

pub const BESIDE_A_LOST_ID: &str =
    "a copy stays refused beside the file of its page that lost its id";

/// A notice about two files is right only when the last texts that Holon knows
/// of both name one page. A text without an id names the page whose file it is.
pub fn read_both(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    named_by_both(notice, seen)
        || beside_a_lost_id(notice, seen, ledger)
        || beside_a_placeholder(notice, seen) && !excuse_out!("holon-file-sync::judge-a-copy-beside-a-placeholder-has-no-reason", "holon-file-sync::judge-a-copy-beside-a-placeholder-that-went-has-no-reason")
        || went_after_the_read(notice, seen, ledger) && !excuse_out!("holon-file-sync::judge-a-copy-told-after-its-file-went-has-no-reason", "holon-file-sync::judge-a-copy-beside-a-placeholder-that-went-has-no-reason")
        || read_before_it_went(notice, seen, ledger)
}

pub const READ_BEFORE_IT_WENT: &str = "a copy is told for a time after a person took it away";

/// A job read the copy, then a person took it away. Holon tells a refused file
/// until a take-in finds that it is gone for good.
pub fn read_before_it_went(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    let (About::File(file), What::Refused(Cause::SecondFile { home })) =
        (&notice.about, &notice.what)
    else {
        return false;
    };
    let page = |path: &FileKey| read_outline(seen.known.get(path.as_str())?).ok()?.page;
    let over_home = ledger.put_over_home.contains(file.as_str())
        && !excuse_out!("holon-file-sync::judge-a-copy-put-over-its-home-has-no-notice-for-a-time");
    (over_home || ledger.gone_paths.contains(file.as_str()))
        && !seen.known.contains_key(file.as_str())
        && !seen.files.contains_key(file.as_str())
        && page(home).is_some()
        && planted_faults::fault!(
            "holon-file-sync::judge-a-copy-that-went-has-no-notice-for-a-time",
            true,
            false
        )
}

pub const NEWER_TITLE: &str =
    "a title of Holon is newer than the name that Holon had taken in from a person";
pub const BESIDE_A_PLACEHOLDER: &str = "a copy is told beside a file that became a placeholder";
pub const TWO_FACTS: &str = "a placeholder whose path is taken has two notices";

/// TWOFACTSTWONOTICES1987: each of the two has its own remedy.
pub fn two_facts(path: &str, seen: &Seen) -> bool {
    let about = |n: &&Notice| matches!(&n.about, About::File(f) if f.as_str() == path);
    let told = Vec::from_iter(seen.notices.iter().filter(about));
    seen.placeholders.contains(path) && is_two_facts(&told, seen)
}

fn is_two_facts(told: &[&Notice], seen: &Seen) -> bool {
    let taken = |n: &Notice| {
        matches!(n.what, What::Refused(Cause::PathTaken { .. })) || placeholder_at_a_path(n, seen)
    };
    matches!(told, [a, b] if (a.what == What::NotOnThisDisk && taken(b))
        || (taken(a) && b.what == What::NotOnThisDisk))
}

/// The file of the page is not on this disk any more, so only its last text
/// says which page it has.
pub fn beside_a_placeholder(notice: &Notice, seen: &Seen) -> bool {
    let (About::File(file), What::Refused(Cause::SecondFile { home })) =
        (&notice.about, &notice.what)
    else {
        return false;
    };
    let copy = (seen.known.get(file.as_str())).and_then(|text| read_outline(text).ok()?.page);
    seen.placeholders.contains(home.as_str())
        && copy.is_some_and(|page| seen.known_of_page.contains_key(&page))
}

pub const WENT_AFTER_THE_READ: &str =
    "a copy is told beside a file that went between the read and the notice";

/// Holon read one page in both files, and then another job read that the first
/// one is gone.
pub fn went_after_the_read(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    let (About::File(file), What::Refused(Cause::SecondFile { home })) =
        (&notice.about, &notice.what)
    else {
        return false;
    };
    let page = |text: Option<&String>| read_outline(text?).ok()?.page;
    let copy = page(seen.known.get(file.as_str()));
    !seen.known.contains_key(home.as_str())
        && copy.is_some()
        && copy == page(ledger.read_before_gone.get(home.as_str()))
}

/// Holon read the text without an id, and the copy names the page of that file.
pub fn beside_a_lost_id(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    let (About::File(file), What::Refused(Cause::SecondFile { home })) =
        (&notice.about, &notice.what)
    else {
        return false;
    };
    let read = |path: &FileKey| read_outline(seen.known.get(path.as_str())?).ok();
    let page = read(file).and_then(|copy| copy.page);
    read(home).is_some_and(|text| text.page.is_none())
        && page.is_some()
        && page.as_ref() == ledger.adopted.get(home.as_str())
}

pub const BEFORE_THE_EVENT: &str =
    "a copy is told as one before an event says that its file has another text";

/// Both files named one page when Holon read them. Then the copy changed, and
/// neither an event nor a read could tell Holon.
pub fn told_before_the_event(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    let (About::File(file), What::Refused(Cause::SecondFile { home })) =
        (&notice.about, &notice.what)
    else {
        return false;
    };
    let now = seen.files.get(file.as_str()).map(|f| &f.text);
    seen.untold.contains(file.as_str())
        && now != seen.known.get(file.as_str())
        && !ledger.copies.contains(home.as_str())
        && named_by_both(notice, seen)
}

pub const BESIDE_THE_WRITTEN_FILE: &str =
    "a copy is told beside the file that Holon wrote over the one of another page";

/// Holon wrote the page over the file that a person put at its path, so two
/// files of the page are there again.
pub fn beside_the_written_file(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    let (About::File(file), What::Refused(Cause::SecondFile { home })) =
        (&notice.about, &notice.what)
    else {
        return false;
    };
    let page = |path: &FileKey| seen.files.get(path.as_str())?.page.as_ref()?.0.as_ref();
    page(file).is_some()
        && page(file) == page(home)
        && (ledger.off_with_another_page.values()).any(|(path, _)| path == home.as_str())
}

pub const MADE_BESIDE_AN_UNREAD_FILE: &str =
    "a file is told beside the one that Holon made while nobody could read it";

/// A person moved the file of the page over one path, and nobody could read it
/// there, so Holon made a file at the old path.
pub fn beside_the_one_made_for_it(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    let (About::File(file), What::Refused(Cause::SecondFile { home })) =
        (&notice.about, &notice.what)
    else {
        return false;
    };
    ledger.made_beside_unread.get(home.as_str()).map(String::as_str) == Some(file.as_str())
        && named_by_both(notice, seen)
}

pub const TWIN_OF_A_DELETED_PAGE: &str =
    "a file is told as the second one beside its twin, and Holon deleted the page";

/// Nobody can tell which of the two is the file of the page, and with the page
/// both go.
pub fn beside_the_twin_of_a_deleted_page(notice: &Notice, ledger: &Ledger) -> bool {
    let What::Refused(Cause::SecondFile { home }) = &notice.what else {
        return false;
    };
    ledger.twins.contains(home.as_str()) && ledger.decided.contains_key(home.as_str())
}

/// Nobody can tell which of the two is the copy, and the user deleted their
/// page before Holon took one of them off.
pub fn told_of_a_twin(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    let (About::File(_), What::Refused(Cause::SecondFile { home })) =
        (&notice.about, &notice.what)
    else {
        return false;
    };
    ledger.twins.contains(home.as_str()) && named_by_both(notice, seen)
}

pub const STOOD_BEFORE_THE_PAGE: &str =
    "a file is told as the second one of a page that was a line when the file came";

/// The user made the line a page before Holon read its old file, so the page has
/// a file of its own and only the notice tells of the old one.
pub fn stood_before_the_page(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    let (About::File(file), What::Refused(Cause::SecondFile { .. })) =
        (&notice.about, &notice.what)
    else {
        return false;
    };
    planted_faults::fault!(
        "holon-file-sync::judge-a-file-from-before-its-page-is-told-without-a-reason",
        ledger.stood_before_the_page.contains(file.as_str()) && named_by_both(notice, seen),
        false
    )
}

fn named_by_both(notice: &Notice, seen: &Seen) -> bool {
    let page = |path: &FileKey| read_outline(seen.known.get(path.as_str())?).ok()?.page;
    match (&notice.about, &notice.what) {
        (
            About::File(file),
            What::Refused(Cause::SecondFile { home }) | What::SecondFile { home, .. },
        ) => page(file).is_some() && page(file) == page(home),
        _ => true,
    }
}

pub const CUT_OF_LOST_RECORDS: &str =
    "only the lost records knew that a person cut a pasted line, and a notice names it";

pub fn tells_a_cut_of_lost_records(notice: &Notice, ledger: &Ledger) -> bool {
    matches!((&notice.about, &notice.what), (About::Line(line), What::Overruled(Overruled::Life))
        if ledger.only_lost_records_knew_the_cut.contains(line.id()))
}

/// The person wanted the line away, and it still stands on the page to which
/// Holon had moved it.
fn stands_where_holon_moved_it(id: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let stands = |lines: &Vec<Line>| lines.iter().any(|l| l.id.as_deref() == Some(id));
    ledger.deleted_where_it_left.contains(id) && seen.store.values().any(stands)
}

/// See [`Ledger::stopped_elsewhere`].
fn back_after_a_stop(id: &str, seen: &Seen, ledger: &Ledger) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-words-that-are-back-after-a-stop-give-no-reason",
        (seen.store.iter()).any(|(page, lines)| {
            (lines.iter().filter(|l| l.id.as_deref() == Some(id)))
                .any(|l| ledger.stopped_elsewhere(id, page, &l.text))
        }),
        false
    )
}

/// Another line on another page than `page` has the whole pasted text.
fn emptied_beside_its_paste(id: &str, page: &str, file: &str, seen: &Seen) -> bool {
    let told = planted_faults::fault!(
        "holon-file-sync::judge-an-emptied-line-is-back-beside-its-paste-without-a-notice",
        put_back_once(id, seen),
        true
    );
    let elsewhere = seen.store.iter().filter(|(other, _)| *other != page);
    told && (elsewhere.flat_map(|(_, lines)| lines))
        .any(|l| l.id.as_deref() != Some(id) && l.text == file)
}

/// The word is wanted only on the page where its line stands empty, see
/// [`Ledger::emptied_as_synced`].
fn went_with_an_emptied_line(
    word: &str,
    at: &BTreeSet<String>,
    seen: &Seen,
    ledger: &Ledger,
) -> bool {
    let mut lines = (seen.store.iter())
        .filter(|(page, _)| at.iter().eq([*page]))
        .flat_map(|(_, lines)| lines);
    lines.any(|line| {
        line.text.is_empty()
            && (line.id.as_ref())
                .and_then(|id| ledger.emptied_as_synced(id))
                .is_some_and(|text| word_list(text).iter().any(|w| w == word))
    })
}

fn put_back_once(id: &str, seen: &Seen) -> bool {
    let told = (seen.notices.iter()).filter(|n| {
        n.what == What::PutBack && matches!(&n.about, About::Line(l) if l.id() == id)
    });
    told.count() == 1
}

pub const INTO_A_REFUSED_COPY: &str =
    "a refused copy gets the page of a deleted file with a line that only the file had, and is told";

/// The copies that lacked this line of Holon when the person deleted the file.
pub fn copies_without<'a>(
    notice: &Notice,
    ledger: &'a Ledger,
) -> Option<&'a BTreeMap<String, String>> {
    match (&notice.about, &notice.what) {
        (About::Line(line), What::PutBack) => planted_faults::fault!(
            "holon-file-sync::judge-a-line-is-put-back-into-a-refused-copy-without-a-reason",
            ledger.not_in_a_refused_copy.get(line.id()),
            None
        ),
        _ => None,
    }
}

/// The copy that got the page can have got the name of its title too.
fn a_refused_copy_got_the_line(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    let About::Line(line) = &notice.about else {
        return false;
    };
    let shows = |page: &String, at: &String| {
        seen.files.get(at).and_then(|f| f.page.as_ref()).is_some_and(|(of, lines)| {
            of.as_ref() == Some(page) && lines.iter().any(|l| l.id.as_deref() == Some(line.id()))
        })
    };
    copies_without(notice, ledger).is_some_and(|copies| {
        copies.iter().any(|(copy, page)| match seen.files.contains_key(copy) {
            true => shows(page, copy),
            false => seen.files.keys().any(|at| shows(page, at)),
        })
    })
}

pub const WITHOUT_AN_ANSWER: &str =
    "a line is back that a store call without an answer moved or deleted, and a notice names it";

/// STOPPEDTAKEIN1987: the core cannot know who took the line off its page.
pub fn back_after_no_answer(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    let (About::Line(line), What::PutBack | What::Overruled(Overruled::Life)) =
        (&notice.about, &notice.what)
    else {
        return false;
    };
    let stands = seen.store.values().flatten();
    planted_faults::fault!(
        "holon-file-sync::judge-a-line-back-after-a-store-call-without-an-answer-has-no-reason",
        ledger.changed_without_an_answer.contains(line.id())
            && stands.filter(|l| l.id.as_deref() == Some(line.id())).count() == 1,
        false
    )
}

/// Whether the persons gave a reason for this notice.
fn has_the_name_of_a_copy(page: &str, title: &String, seen: &Seen, ledger: &Ledger) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-the-name-of-the-last-copy-gives-no-reason",
        (ledger.named_by_a_copy.get(page)).is_some_and(|titles| titles.contains(title)),
        false
    ) && (seen.store.values().flatten())
        .any(|line| line.id.as_deref() == Some(page) && line.text != *title)
}

pub fn has_a_reason(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    let contested = |text: &str| {
        seen.store
            .iter()
            .flat_map(|(page, lines)| lines.iter().map(move |l| (page, l)))
            .filter_map(|(page, l)| Some((page, l.id.as_ref()?)))
            .flat_map(|(page, id)| [page, id])
            .chain(ledger.tokens.keys().filter(|t| !is_word(t)))
            .any(|id| text.contains(id.as_str()) && ledger.contested(id))
    };
    match (&notice.about, &notice.what) {
        _ if tells_an_unheld_value(notice) => true,
        _ if back_after_no_answer(notice, seen, ledger) => true,
        _ if told_beside_a_file_that_came_off(notice, seen, ledger) => true,
        _ if tells_a_cut_of_lost_records(notice, ledger) => true,
        _ if told_before_the_event(notice, seen, ledger) && !excuse_out!("holon-file-sync::judge-a-copy-told-before-the-event-has-no-reason", "holon-file-sync::judge-a-twin-told-before-the-event-has-no-reason") => true,
        _ if beside_the_written_file(notice, seen, ledger) && !excuse_out!("holon-file-sync::judge-a-copy-beside-the-written-file-has-no-reason", "holon-file-sync::judge-a-twin-beside-the-written-file-has-no-reason") => true,
        _ if beside_the_twin_of_a_deleted_page(notice, ledger) && !excuse_out!("holon-file-sync::judge-the-twin-of-a-deleted-page-has-no-reason", "holon-file-sync::judge-a-twin-has-no-reason") => true,
        _ if told_of_a_twin(notice, seen, ledger) && !excuse_out!("holon-file-sync::judge-a-twin-that-both-files-name-has-no-reason", "holon-file-sync::judge-a-twin-has-no-reason", "holon-file-sync::judge-a-twin-told-before-the-event-has-no-reason", "holon-file-sync::judge-a-twin-beside-the-written-file-has-no-reason") => true,
        (About::Line(line), What::Overruled(Overruled::Life))
            if [
                &ledger.came_back,
                &ledger.came_back_before,
                &ledger.deleted_in_an_older_store,
            ]
            .iter()
            .any(|back| back.contains(line.id())) =>
        {
            true
        }
        (About::Line(page), What::OldTitle(title))
            if has_the_name_of_a_copy(page.id(), title, seen, ledger) =>
        {
            true
        }
        (About::Line(page), What::OldTitle(title)) => ledger.title_can_go(page.id(), title),
        // The cut can be read before the paste: the line is back with the page
        // below it.
        (About::Line(line), What::Overruled(Overruled::Place) | What::PutBack)
            if ledger.pasted_below_itself.contains(line.id()) =>
        {
            true
        }
        (About::Line(line), What::Overruled(Overruled::OldText))
            if ledger.old_texts.contains(line.id()) =>
        {
            true
        }
        (About::Line(line), What::Overruled(Overruled::OldText))
            if (ledger.older_by_switch.get(line.id())).is_some_and(|[old, _]| {
                stands_over_a_switch(line.id(), old, seen, ledger).is_some()
            }) =>
        {
            true
        }
        (About::Line(line), What::PutBack) if stands_where_holon_moved_it(line.id(), seen, ledger) => {
            true
        }
        (About::Line(line), What::PutBack) if back_on_an_older_page(line.id(), seen, ledger) => true,
        // LINEBACKISTOLD1987: the core cannot know who took the words.
        (About::Line(line), What::PutBack) if back_after_a_stop(line.id(), seen, ledger) => true,
        (About::Line(line), What::PutBack)
            if (ledger.typed_where_it_was_put_back.iter())
                .any(|[id, page]| {
                    id == line.id()
                        && (stands_beside_its_copy(id, page, seen)
                            || planted_faults::fault!(
                                "holon-file-sync::judge-a-put-back-copy-is-told-only-as-a-line",
                                waits_beside_its_copy(id, page, seen),
                                false
                            ))
                }) =>
        {
            true
        }
        (About::Line(line), What::PutBack)
            if ledger.deleted_beside_the_new_file.contains(line.id())
                || matches!(
                    ledger.moved_then_deleted.get(line.id()),
                    Some(MovedThenDeleted::BesideTheNewFile | MovedThenDeleted::BesideItsOwnFile)
                ) =>
        {
            true
        }
        // MOVEDTHENDELETED1987: only PutBack tells about such a line.
        (About::Line(line), What::Overruled(_))
            if planted_faults::fault!(
                "holon-file-sync::judge-a-moved-line-has-each-notice-after-its-old-file-went",
                ledger.moved_then_deleted.contains_key(line.id()),
                false
            ) =>
        {
            false
        }
        (About::Line(line), What::PutBack | What::Overruled(_)) => ledger.contested(line.id()),
        // The file still shows them, so only the text in the slot lacks them.
        (About::Line(page), What::LinesStay(lines)) => {
            // CUTINSLOT1987, with the paste in the old file of a line.
            if lines.iter().all(|id| ledger.is_beside_its_paste(id.id())) {
                return true;
            }
            // The page can be a line of another page by now.
            let of_line = planted_faults::fault!(
                "holon-file-sync::judge-a-line-that-stays-goes-with-a-page-that-became-a-line",
                (seen.store.values())
                    .find(|lines| lines.iter().any(|l| l.id.as_deref() == Some(page.id()))),
                None
            );
            let here = seen.store.get(page.id()).or(of_line).map_or(&[][..], Vec::as_slice);
            lines.iter().all(|id| {
                (here.iter().find(|l| l.id.as_deref() == Some(id.id()))).is_some_and(|l| {
                    let page = page.id();
                    ledger.was_cut(&l.text, page)
                        || ledger.was_cut_without_new_words(id.id(), &l.text, &notice.about)
                        || ledger.is_news(id.id(), page, &notice.about)
                            && (ledger.cut_and_typed(id.id())
                                || ledger.stay_beside.contains(id.id()))
                })
            })
        }
        (
            About::File(file),
            What::Refused(Cause::SecondFile { home }) | What::SecondFile { home, .. },
        ) => {
            ledger.copies.contains(file.as_str())
                || told_unreadable(home.as_str(), seen, ledger)
                || stood_before_the_page(notice, seen, ledger)
        }
        (About::Page(page), What::Refused(Cause::DiskRefuses(_) | Cause::NoPath(_)))
            if (seen.titles.get(page.id())).is_some_and(|[t, _]| names::gives_no_name(t)) =>
        {
            true
        }
        (About::File(_), _) if told_other_spelling(notice, seen) => true,
        (About::File(_), _) if placeholder_at_a_path(notice, seen) => true,
        _ if seen.titles_above.keys().any(|page| tells_no_folder(notice, page, seen)) => true,
        (About::File(file), What::Refused(Cause::DiskRefuses(_)))
            if names::takes_no_disk(stem(file.as_str()))
                || below_a_long_name(file.as_str(), seen)
                || (seen.files.get(file.as_str()))
                    .and_then(|f| f.page.as_ref()?.0.as_ref())
                    .and_then(|page| seen.titles.get(page))
                    .is_some_and(|[title, _]| names::takes_no_disk(title))
                || (seen.files.get(file.as_str()))
                    .and_then(|f| f.title.as_ref())
                    .is_some_and(|title| {
                        planted_faults::fault!(
                            "holon-file-sync::judge-a-long-title-in-the-file-is-no-reason",
                            !is_org() && names::takes_no_disk(title),
                            false
                        )
                    }) =>
        {
            true
        }
        (About::Page(page), What::Refused(Cause::PathTaken { .. } | Cause::NoPath(_))) => {
            taken_path(page.id(), seen).is_some()
                || waits_for_a_path_that_got_free(notice, seen)
                || matches!(&notice.what, What::Refused(Cause::PathTaken { by })
                    if new_file_at_path(page.id(), by.id(), seen)
                        || waits_behind_a_file_that_went(page.id(), by.id(), seen)
                        || waits_behind_an_unread_file(page.id(), by.id(), seen, ledger))
        }
        (_, What::KeptCopy { at, .. }) => seen.kept.get(at.as_str()).is_some_and(|text| {
            contested(text)
                || ledger.has_an_older_line(at.as_str(), text)
                || ledger.has_a_line_that_went_back(text)
                || shows_an_older_title(text, seen, ledger)
                || keeps_the_last_title(text, seen, ledger)
                || ledger.off_with_another_page.contains_key(text)
                || links_to_a_lost_page(text, seen, ledger)
                || kept_beside_an_older_file(text, &notice.about, seen, ledger)
                || kept_with_a_word_of_a_lost_store(text, seen, ledger)
                || is_copy_of_a_page_without_a_file(text, ledger)
                || ledger
                    .gone_beside_unreadable
                    .iter()
                    .any(|page| text.contains(page.as_str()))
        }),
        (
            About::Page(page),
            What::NoFile(WhyNoFile::Replaced { .. } | WhyNoFile::GoneWithNews),
        ) if an_unread_file_can_have(page.id(), seen, ledger) => false,
        (About::Page(page), What::NoFile(WhyNoFile::Replaced { .. })) => {
            ledger.taken.contains(page.id())
                || seen.taken_over.contains(page.id())
                || stands_in_an_unread_file(page.id(), seen, ledger)
        }
        (About::Page(page), What::NoFile(WhyNoFile::GoneWithNews))
            if ledger.renamed_before_ids.contains(page.id()) =>
        {
            true
        }
        (About::Page(page), What::NoFile(WhyNoFile::GoneWithNews)) => {
            ledger.taken.contains(page.id())
                && (ledger.contested(page.id()) && !excuse_out!("holon-file-sync::judge-a-contested-page-that-went-has-no-reason", "holon-file-sync::judge-a-page-that-went-with-news-has-no-reason")
                    || ledger.has_older_lines(page.id()) && !excuse_out!("holon-file-sync::judge-a-page-with-older-lines-that-went-has-no-reason", "holon-file-sync::judge-a-page-that-went-with-news-has-no-reason"))
                || ledger.holon_changed(page.id())
                    && stands_in_an_unread_file(page.id(), seen, ledger)
        }
        (About::File(file), What::Refused(Cause::PathTaken { .. })) => {
            let page = (seen.files.get(file.as_str())).and_then(|f| f.page.as_ref()?.0.as_ref());
            page.and_then(|page| seen.titles.get(page))
                .is_some_and(|[title, _]| file_name(title) != stem(file.as_str()))
                || waits_for_a_path_that_got_free(notice, seen)
        }
        _ if ledger.vault_gone && without_its_vault(notice) => true,
        (About::File(file), What::CannotRead(_)) => {
            ledger.unreadable.contains(file.as_str())
                || seen.closed.contains(file.as_str())
                || seen.never_listed.contains(file.as_str())
                || a_call_failed(notice, ledger)
        }
        (About::Page(page), What::CannotRead(_)) => {
            is_about_an_unread_slot(notice, ledger) || look_at_slot_hangs(notice, page.id(), ledger)
        }
        (About::Page(page), What::TextWaitsInSlot(slot)) => {
            let is = |of: &String| of == page.id();
            ledger.unread_slots.get(&slot.0).is_some_and(is)
                || planted_faults::fault!(
                    "holon-file-sync::judge-a-text-in-the-slot-of-a-write-that-hangs-has-no-reason",
                    seen.undecided_slots.get(&slot.0).is_some_and(is)
                        && seen.notices.iter().any(|n| a_call_hangs(n, ledger)),
                    false
                )
        }
        (About::File(file), What::NotOnThisDisk) => seen.placeholders.contains(file.as_str()),
        (About::File(file), What::SyncConflictFile) => seen.conflicts.contains(file.as_str()),
        (About::File(file), What::Refused(Cause::Emptied)) => {
            an_emptied_file_asks(file.as_str(), seen, ledger)
        }
        (About::Page(page), What::NoFile(WhyNoFile::Going { .. })) => {
            cannot_go(page.id(), seen, ledger)
        }
        (About::File(file), What::Refused(Cause::DiskRefuses(_))) => {
            ledger.refuses(file.as_str())
        }
        (About::File(file), What::Refused(Cause::CannotWrite(why))) => {
            bad_line(file.as_str(), seen).is_some_and(|id| why.0.contains(id))
        }
        _ if ledger.vault_gone && without_its_vault(notice) => true,
        (_, What::WriteWaits(_)) => {
            a_call_hangs(notice, ledger)
                || a_call_failed(notice, ledger)
                || waits_for_an_unreadable_path(notice, seen, ledger)
        }
        (About::Page(page), What::CanBeItsFile(file)) => {
            let read = |home: &String| !ledger.unreadable.contains(home);
            can_be_its_file(page.id(), file.as_str(), ledger, seen)
                && !(homes(seen).get(page.id())).is_some_and(|homes| homes.iter().any(read))
        }
        (About::Vault, What::VaultNotThere) => ledger.vault_gone,
        (About::Vault, What::RecordNotSaved(why)) => {
            a_call_failed(notice, ledger)
                || why.0 == "SaveRecords hangs" && ledger.hung.contains(&None)
        }
        (About::Vault, What::CannotRead(why)) => {
            why.0.ends_with(" hangs") && ledger.hung_listing
                || planted_faults::fault!(
                    "holon-file-sync::judge-a-listing-that-failed-is-no-reason",
                    ledger.failed.iter().any(|(_, reason)| *reason == why.0),
                    false
                )
        }
        (About::File(folder), What::FolderEmptied { pages }) => {
            let inside = |path: &&String| {
                (path.strip_prefix(folder.as_str())).is_some_and(|rest| rest.starts_with('/'))
            };
            let is_empty = !seen.files.keys().any(|path| inside(&path));
            *pages > 0 && (is_empty || ledger.gone_paths.iter().any(|path| inside(&path)))
        }
        // Each text is of a page that is gone, and a start came before.
        (_, What::GoneAtStart { copies }) => {
            ledger.started_again
                && copies.iter().any(|at| {
                    seen.kept.get(at.as_str()).is_some_and(|text| {
                        !(seen.store.keys()).any(|page| text.contains(page.as_str()))
                    })
                })
        }
        (About::Vault, What::GoneTogether { files, none_left }) => {
            let went = |file: &FileKey| {
                (seen.all_went.keys()).any(|page| went_from(page, file.as_str(), seen))
                    || planted_faults::fault!(
                        "holon-file-sync::judge-an-unread-file-with-a-new-name-is-still-at-its-old-one",
                        hidden_under_a_new_name(file.as_str(), seen, ledger),
                        false
                    )
            };
            !files.is_empty() && files.iter().all(went) && *none_left == seen.none_left
        }
        _ => false,
    }
}

/// Each file fails while the folder of the vault is not there. Holon tells it
/// of a file only until a listing shows that all are gone.
pub fn without_its_vault(notice: &Notice) -> bool {
    matches!(notice.about, About::Page(_) | About::File(_))
        && matches!(notice.what, What::CannotRead(_) | What::WriteWaits(_))
}

/// ONENOTICE1987, TYPEDMOVE1987: the only notice about this line tells that it
/// stays or that it was put back. Returns which one, of [`BOTH_STAND`].
pub fn told_once_that_it_stays(id: &str, page: &str, seen: &Seen) -> Option<&'static str> {
    let names = |n: &&Notice| match (&n.about, &n.what) {
        _ if tells_an_unheld_value(n) => false,
        (_, What::LinesStay(lines)) => lines.iter().any(|l| l.id() == id),
        (About::Line(line), _) => line.id() == id,
        _ => false,
    };
    let told: Vec<_> = seen.notices.iter().filter(names).collect();
    let on_page = |about: &About| matches!(about, About::Line(at) if at.id() == page);
    match told[..] {
        [n] if matches!(n.what, What::LinesStay(_)) && on_page(&n.about) => Some(BOTH_STAND[0]),
        [n] if n.what == What::PutBack => Some(BOTH_STAND[1]),
        _ => None,
    }
}

fn told_as(id: &str, why: Overruled, seen: &Seen) -> bool {
    seen.notices.iter().any(|n| {
        n.what == What::Overruled(why) && matches!(&n.about, About::Line(line) if line.id() == id)
    })
}

fn stands_twice_and_told(line: &Line, page: &str, seen: &Seen) -> bool {
    let same: Vec<_> = seen.store[page].iter().filter(|l| l.text == line.text).collect();
    let told = (same.iter().filter_map(|l| l.id.as_ref()))
        .any(|id| told_once_that_it_stays(id, page, seen).is_some());
    same.len() > 1
        && planted_faults::fault!(
            "holon-file-sync::judge-a-line-below-a-second-text-stays-without-its-notice",
            told,
            true
        )
}

/// The notice tells that a carried line stays, but no second text of it stands.
/// The line stands on a page whose file went and came back.
fn back_with_its_file(id: &str, seen: &Seen, ledger: &Ledger) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-a-file-that-is-back-pastes-its-lines",
        (seen.store.iter()).any(|(page, lines)| {
            ledger.files_that_came.contains(page) && lines.iter().any(|l| l.id.as_deref() == Some(id))
        }),
        false
    )
}

fn tells_of_one_text(notice: &Notice, ledger: &Ledger) -> bool {
    match (&notice.about, &notice.what) {
        (About::Line(line), What::PutBack) => ledger.one_text_stands(line.id()),
        (_, What::LinesStay(lines)) => lines.iter().any(|l| ledger.one_text_stands(l.id())),
        _ => false,
    }
}

/// A notice that a person sees at this page or at one of its lines.
fn put_backs(id: &str, seen: &Seen) -> usize {
    (seen.notices.iter())
        .filter(|n| n.what == What::PutBack)
        .filter(|n| matches!(&n.about, About::Line(l) if l.id() == id))
        .count()
}

fn told_at(page: &str, seen: &Seen) -> bool {
    let lines = &seen.store[page];
    let home = homes(seen).remove(page).unwrap_or_default();
    seen.notices.iter().any(|n| {
        !tells_an_unheld_value(n)
            && match &n.about {
                About::Vault => false,
                About::File(file) => home.iter().any(|h| h == file.as_str()),
                About::Page(p) => p.id() == page,
                About::Line(l) => {
                    l.id() == page || lines.iter().any(|x| x.id.as_deref() == Some(l.id()))
                }
            }
    })
}

/// Holon has a block behind a headline of the same parent.
pub const BLOCKS_FIRST: &str = "org has each block before the headlines of its parent";

/// The lines in the order that org can write: behind a headline a block would
/// be one of that headline.
fn blocks_first(lines: &[Line]) -> Vec<Line> {
    let mut out: Vec<Line> = Vec::new();
    for line in lines {
        let parent = out.iter().rposition(|l| l.depth < line.depth);
        let mut at = out.len();
        if is_block_text(&line.text) {
            at = parent.map_or(0, |n| n + 1);
            at += (out[at..].iter())
                .take_while(|l| is_block_text(&l.text))
                .count();
        }
        out.insert(at, line.clone());
    }
    out
}

/// As one side left the page, with the text of the store of each line that a
/// person carried with the text of an old window. Second: `is`, both without the
/// lines that a person deleted in one of two files.
fn left_by_one_side(
    page: &str,
    is: &[Line],
    seen: &Seen,
    ledger: &Ledger,
) -> Option<[Vec<Line>; 2]> {
    let (left, deleted) = ledger.left_by_one_side(page)?;
    // TYPEDMOVE1987: the line stays on its old page, and the pasted one is wanted.
    let is_own = |id: &String| {
        planted_faults::fault!(
            "holon-file-sync::judge-the-pasted-one-of-two-texts-is-not-wanted",
            ledger.stay_beside.contains(id)
                && !is.iter().any(|l| l.id.as_ref() == Some(id)),
            false
        )
    };
    let [mut left, is] = [left, is].map(|lines| {
        let stays =
            |l: &&Line| l.id.as_ref().is_none_or(|id| !deleted.contains(id) || is_own(id));
        lines.iter().filter(stays).cloned().collect::<Vec<_>>()
    });
    for line in &mut left {
        let id = line.id.as_deref();
        if let Some(text) = id.and_then(|id| stands_for_a_window(id, seen, ledger)) {
            line.text = text.into();
        } else if let Some(text) =
            id.and_then(|id| stands_over_a_switch(id, &line.text, seen, ledger))
        {
            line.text = text.into();
        }
    }
    Some([left, is])
}

/// What Holon added below a line of the page that a person cut from another file
/// goes along with it, also when the person pasted a copy first and then deleted
/// the original. While the original stands, the copy takes only itself.
fn added_below_a_cut_line(page: &str, seen: &Seen, ledger: &Ledger) -> BTreeSet<String> {
    let Some((left, deleted)) = ledger.left_by_one_side(page) else {
        return BTreeSet::new();
    };
    let mut along = BTreeSet::new();
    let mut cut: Option<(usize, &String)> = None;
    for line in &seen.store[page] {
        let Some(id) = &line.id else { continue };
        cut = cut.filter(|(depth, _)| line.depth > *depth);
        if deleted.contains(id) {
            let stays = planted_faults::fault!(
                "holon-file-sync::judge-a-line-added-below-an-original-that-went-stays",
                false,
                ledger.tokens[id].copied
            );
            cut = cut.or((!stays).then_some((line.depth, id)));
        } else if let Some((_, cut)) = cut
            && planted_faults::fault!(
                "holon-file-sync::judge-a-line-added-below-a-copied-line-goes-along",
                !ledger.on_another_page_too(cut, id, page),
                true
            )
            && ledger.placed_in_holon(id)
            && !left.iter().any(|l| l.id.as_ref() == Some(id))
        {
            along.insert(id.clone());
        }
    }
    along
}

/// New lines have no id in `left`, and a line that stands on another page too
/// gets another one here.
fn not_as_left(left: &[Line], is: &[Line], ledger: &Ledger) -> Option<&'static str> {
    let same = |(a, b): (&Line, &Line)| {
        let new = |id: &String| {
            let token = &ledger.tokens[id];
            token.copied || token.pages() > 1 || a.id == b.id
        };
        a.depth == b.depth && a.text == b.text && a.id.as_ref().is_none_or(new)
    };
    if left.len() == is.len() && left.iter().zip(is).all(same) {
        return None;
    }
    // Such a line stays where Holon has it, and the lines below it with it: the
    // others stand in the order that the person gave them.
    let stays =
        |l: &&Line| (l.id.as_ref()).is_some_and(|id| ledger.pasted_below_itself.contains(id));
    if left.iter().chain(is).any(|l| stays(&l)) {
        let others = |lines: &[Line]| -> Vec<String> {
            let others = lines.iter().filter(|l| !stays(l));
            others.map(|l| l.text.clone()).collect()
        };
        if others(left) == others(is) {
            return None;
        }
    }
    let sorted = |lines: &[Line]| {
        let mut all: Vec<_> = lines.iter().map(|l| (l.depth, l.text.clone())).collect();
        all.sort();
        all
    };
    Some(if sorted(left) == sorted(is) {
        ORDER
    } else {
        "not as the person left it: "
    })
}

/// NOTLANDEDCUT1987.
pub const STAYS_IN_DOUBT: &str =
    "a cut line stays after a stop inside its take-in, and LinesStay tells it";

/// OLDERSTOREMOVE1987: visible, and only after a power cut.
pub const OLDER_PAGE_HAS_IT: &str =
    "a line that a person deleted after a stop comes back on the page of the older store";

/// The person deleted the line after the stop that took the store back to
/// where this page had it.
fn older_page_has_it(id: &str, page: &str, ledger: &Ledger) -> bool {
    let token = ledger.tokens.get(id);
    (ledger.on_older_page).contains(&(id.to_string(), page.to_string()))
        && token.is_some_and(|t| t.at.is_empty() && t.gone_in_a_file())
}

/// LINEBACKISTOLD1987: such a line stands again, so the notice is true.
fn back_on_an_older_page(id: &str, seen: &Seen, ledger: &Ledger) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-a-line-back-on-an-older-page-is-told-without-a-reason",
        (seen.store.iter()).any(|(page, lines)| {
            lines.iter().any(|l| l.id.as_deref() == Some(id)) && older_page_has_it(id, page, ledger)
        }),
        false
    )
}

/// How the notice about a store call without a known end begins.
pub const END_NOT_KNOWN: &str = "the end of the store call is not known";

pub const CUT_BACK_IN_OPEN_CALL: &str =
    "a line cut back during a store call without a known end stays, and a notice names it";

/// CUTBACKUNKNOWNEND1987: such a line is the only difference between what the
/// person left on `page` and what is there. It stands one time, and is told.
pub fn stays_in_open_call(
    page: &str,
    [left, is]: [&[Line]; 2],
    seen: &Seen,
    ledger: &Ledger,
) -> bool {
    let has = |lines: &[Line], id: &str| lines.iter().any(|l| l.id.as_deref() == Some(id));
    let stays = |id: &str| {
        let on: Vec<_> = (seen.store.iter())
            .flat_map(|(on, lines)| lines.iter().map(move |l| (on, l)))
            .filter(|(_, l)| l.id.as_deref() == Some(id))
            .collect();
        let told = seen.notices.iter().any(|n| match (&n.about, &n.what) {
            (About::Line(of), What::LinesStay(lines)) => {
                on.iter().any(|(on, _)| *on == of.id()) && lines.iter().any(|l| l.id() == id)
            }
            _ => false,
        });
        ledger.back_in_open_call.contains(id)
            && has(left, id) != has(is, id)
            && on.len() == 1
            && planted_faults::fault!(
                "holon-file-sync::judge-a-line-cut-back-in-an-open-call-stays-untold",
                told,
                true
            )
    };
    let others = |lines: &[Line]| -> Vec<Line> {
        let other = |l: &&Line| !l.id.as_deref().is_some_and(stays);
        lines.iter().filter(other).cloned().collect()
    };
    let [left_others, others] = [left, is].map(others);
    [left_others.len(), others.len()] != [left.len(), is.len()]
        && not_as_left(&left_others, &others, ledger).is_none()
}

pub const PASTED_AND_OFF: &str =
    "a pasted line came off with the text of its file, and it stands on the page beside what a person typed there later";

/// CARRIEDOLDTEXT1987: such a line is all that the page has more than the person
/// left there. The later text never showed it, so it is not deleted.
pub fn stands_after_its_paste_came_off(
    page: &str,
    [left, is]: [&[Line]; 2],
    seen: &Seen,
    ledger: &Ledger,
) -> bool {
    let stands = |line: &Line| {
        let Some(id) = &line.id else { return false };
        let all = seen.store.values().flatten();
        planted_faults::fault!(
            "holon-file-sync::judge-a-line-more-on-a-page-needs-no-paste-that-came-off",
            ledger.pasted_and_off.contains(&(id.clone(), page.into())),
            true
        ) && left.iter().all(|l| l.id.as_ref() != Some(id))
            && all.filter(|l| l.id.as_ref() == Some(id)).count() == 1
    };
    let others: Vec<Line> = is.iter().filter(|l| !stands(l)).cloned().collect();
    others.len() < is.len() && not_as_left(left, &others, ledger).is_none()
}

/// The page has all that the person left, and each line more is one that a stop
/// explains.
pub fn stays_after_a_stop(
    page: &str,
    left: &[Line],
    is: &[Line],
    seen: &Seen,
    ledger: &Ledger,
) -> Option<&'static str> {
    let told = |id: &str| {
        ledger.stopped_in_doubt
            && seen.notices.iter().any(|n| match (&n.about, &n.what) {
                (About::Line(of), What::LinesStay(lines)) => {
                    of.id() == page && lines.iter().any(|l| l.id() == id)
                }
                _ => false,
            })
    };
    let here = |l: &&Line| left.iter().any(|old| old.id == l.id && l.id.is_some());
    let known = |l: &&Line| here(l) || left.iter().any(|old| old.id.is_none() && old.text == l.text);
    let (same, more): (Vec<_>, Vec<_>) = is.iter().partition(known);
    // A line below one that stays can have another depth.
    if !same.iter().map(|l| &l.text).eq(left.iter().map(|l| &l.text)) {
        return None;
    }
    let more: Option<Vec<&str>> = more.iter().map(|l| l.id.as_deref()).collect();
    let more = more.filter(|ids| !ids.is_empty())?;
    if more.iter().all(|id| told(id)) {
        return Some(STAYS_IN_DOUBT);
    }
    let older = |id: &&str| older_page_has_it(id, page, ledger);
    (more.iter().all(older)).then_some(OLDER_PAGE_HAS_IT)
}

pub const DELETED_BEFORE_THE_OLD_FILE: &str = "a line that a person deleted before Holon wrote its old file is back on its old page, and PutBack tells it";

/// The page has all that one side left, and beside it only what
/// [`Ledger::deleted_before_its_old_file`] or
/// [`Ledger::cut_before_its_old_file`] explains.
fn before_the_old_file(
    page: &str,
    left: &[Line],
    is: &[Line],
    seen: &Seen,
    ledger: &Ledger,
) -> Option<&'static str> {
    let told = |id: &str| {
        planted_faults::fault!(
            "holon-file-sync::the-judge-permits-a-line-back-in-its-old-file-without-its-notice",
            seen.notices.iter().any(|n| {
                n.what == What::PutBack && matches!(&n.about, About::Line(l) if l.id() == id)
            }),
            true
        )
    };
    let back = |[id, old]: &[String; 2]| {
        let at = is.iter().position(|l| l.id.as_ref() == Some(id));
        let Some(at) = at.filter(|_| old == page && told(id)) else {
            return false;
        };
        let below = is[at + 1..].iter().take_while(|l| l.depth > is[at].depth);
        let end = at + 1 + below.count();
        not_as_left(left, &[&is[..at], &is[end..]].concat(), ledger).is_none()
    };
    if ledger.deleted_before_its_old_file.iter().any(back) {
        return Some(DELETED_BEFORE_THE_OLD_FILE);
    }
    let (all, gone) = ledger.left_by_one_side(page)?;
    let pasted = |[id, _, to]: &[String; 3]| {
        let stays = |l: &&Line| l.id.as_ref().is_none_or(|l| l == id || !gone.contains(l));
        let all: Vec<Line> = all.iter().filter(stays).cloned().collect();
        let at = all.iter().position(|l| l.id.as_ref() == Some(id));
        let mut is = is.to_vec();
        let Some(copy) = at.filter(|_| to == page && told(id)).and_then(|at| is.get_mut(at)) else {
            return false;
        };
        copy.id = Some(id.clone());
        not_as_left(&all, &is, ledger).is_none()
    };
    (ledger.cut_before_its_old_file.iter().any(pasted)).then_some(TWICE_BEFORE_THE_OLD_FILE)
}

/// LOSTRECORDNOTICE1987: Holon took the word out of a line and lost the record
/// of its file. A told copy has the text of Holon, so no second notice comes.
fn lost_record_told(name: &str, line: Option<&str>, ledger: &Ledger, copies: &[&str]) -> bool {
    let without = |id| texts_of(id, copies).iter().any(|text| word_list(text).iter().all(|word| word != name));
    ledger.older_records && is_word(name) && line.is_some_and(without)
}

/// The texts of the kept copies that a notice names.
fn kept_and_told(seen: &Seen) -> Vec<&str> {
    let copy = |n: &Notice| match &n.what {
        What::KeptCopy { at, .. } => seen.kept.get(at.as_str()).map(String::as_str),
        _ => None,
    };
    seen.notices.iter().filter_map(copy).collect()
}

/// OLDFILEBACK1987: Holon deleted the page with this line, and a person put the
/// line into its old file again before Holon took that file off.
pub const PASTED_INTO_A_PAGE_THAT_WENT: &str =
    "a deleted line was pasted into the file of its deleted page, and a told copy has it";

pub fn pasted_into_a_page_that_went(id: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let went = |page: &String| ledger.holon_deleted(page) && !seen.store.contains_key(page);
    planted_faults::fault!(
        "holon-file-sync::judge-a-line-pasted-into-a-deleted-page-is-lost",
        true,
        false
    ) && ledger.line_went_in_holon(id)
        && ledger.tokens[id].at.iter().all(went)
        && !texts_of(id, &kept_and_told(seen)).is_empty()
}

/// Else no file would show the line until the answer.
pub const WAITS_FOR_AN_ANSWER: &str =
    "a file still shows a line that Holon moved to a page that waits for an answer";

/// Holon cannot know if the file of the new page has the line already.
pub const WAITS_FOR_AN_UNREAD_FILE: &str =
    "a file still shows a line that Holon moved to a page whose file cannot be read";

/// The one file of the page cannot be read, and one notice says so.
fn file_is_unread_and_told(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    home(page, seen)
        .is_some_and(|f| ledger.unreadable.contains(&f) && told_of_the_page(&f, seen) == 1)
}

pub const PASTED_BESIDE_A_HANG: &str =
    "a line that a person cut stays in its page, because the file with its paste hangs";

/// The page without the lines that a person cut and pasted into a file whose
/// take-in hangs.
fn without_lines_in_a_hang(page: &str, seen: &Seen, ledger: &Ledger) -> Vec<Line> {
    let there: BTreeSet<&String> = (seen.files.iter())
        .filter(|(path, _)| told_hanging(path, seen, ledger))
        .filter_map(|(_, file)| file.page.as_ref())
        .flat_map(|(_, lines)| lines.iter().filter_map(|l| l.id.as_ref()))
        .collect();
    // A block has no id and goes with the line above it.
    let mut waits = false;
    let stays = |l: &&Line| {
        waits = match &l.id {
            Some(id) => there.contains(id),
            None => planted_faults::fault!(
                "holon-file-sync::judge-a-block-stays-when-its-line-waits-beside-a-hang",
                waits,
                false
            ),
        };
        !waits
    };
    seen.store[page].iter().filter(stays).cloned().collect()
}

pub const QUESTION_WAITS: &str =
    "nobody is asked about a page beside a file that nobody can read";

pub const REPLACED_WAITS: &str =
    "nobody is told about a page whose file was replaced beside a file that nobody can read";

fn no_answer_yet(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    page_waits_for_an_answer(page, seen, ledger)
        || question_waits_for_an_unread_file(page, seen, ledger)
}

fn without_lines_of(
    waits: impl Fn(&str, &Seen, &Ledger) -> bool,
    lines: &[Line],
    seen: &Seen,
    ledger: &Ledger,
) -> Vec<Line> {
    let there: BTreeSet<&String> = (seen.store.iter())
        .filter(|(page, _)| waits(page, seen, ledger))
        .flat_map(|(_, lines)| lines.iter().filter_map(|l| l.id.as_ref()))
        .collect();
    let stays = |l: &&Line| l.id.as_ref().is_none_or(|id| !there.contains(id));
    lines.iter().filter(stays).cloned().collect()
}

/// The old file keeps the line of a page, and the lines below it, as long as
/// the page can get no file.
fn without_pages_below_a_long_name(lines: &[Line], seen: &Seen, ledger: &Ledger) -> Vec<Line> {
    let mut rest = without_lines_of(told_below_a_long_name, lines, seen, ledger);
    let is_page = |id: &String| {
        seen.store.contains_key(id) && told_below_a_long_name(id, seen, ledger)
    };
    rest.retain(|l| !l.id.as_ref().is_some_and(is_page));
    rest
}

pub const KEPT_FOR_NO_NAME: &str =
    "a line that became a page stays in its old file, because no file can have its name";

/// LONGNAME1987 for a line that became a page: `lines` without this line and
/// all that its page has, while the page has no file and one notice tells why.
fn without_lines_of_no_name(lines: &[Line], seen: &Seen) -> Vec<Line> {
    let own_name = |page: &str, titles: &[String; 2]| {
        let tells = |n: &&Notice| told_no_name(n, page, "");
        names::gives_no_name(&titles[0])
            && home(page, seen).is_none()
            && seen.notices.iter().filter(tells).count() == 1
    };
    let has_no_name = |(page, titles): &(&String, &[String; 2])| {
        planted_faults::fault!(
            "holon-file-sync::judge-a-line-without-a-file-name-leaves-its-old-file",
            told_no_folder(page, seen) || own_name(page, titles),
            false
        )
    };
    let gone: BTreeSet<&String> = (seen.titles.iter().filter(has_no_name))
        .flat_map(|(page, _)| {
            let below = seen.store.get(page).into_iter().flatten();
            below.filter_map(|l| l.id.as_ref()).chain([page])
        })
        .collect();
    let stays = |l: &&Line| l.id.as_ref().is_none_or(|id| !gone.contains(id));
    lines.iter().filter(stays).cloned().collect()
}

/// LOSTMOVE1987: the lost store alone had the move, and no text is lost.
pub const LOST_MOVE: &str = "a move of Holon that only the lost store had is undone";
/// The same when the lost store alone had the line too.
pub const LOST_NEW_MOVE: &str =
    "a line that only the lost store had taken in and moved comes back from its file";

pub const HANGS_BESIDE_ITS_FILE: &str = "a second file of a page hangs, and a notice names it";
pub const UNREAD_COPY: &str = "a copy that nobody can read stands beside the file of its page";
pub const UNREAD_BESIDE_ITS_FILE: &str =
    "nobody can read a second file of a page, and a notice names it";
pub const NEW_FILE_HANGS: &str = "the read of a new file hangs, and a notice names it";
/// MOVEDTWICESTOP1987: a named limit, the line stands in both pages.
pub const TWICE_AFTER_TWO_MOVES: &str = "a line that a person moved to the page between two moves of Holon, which no file had at a stop, stands there too";
pub const CUT_BESIDE_ITS_COPY: &str = "a person cut a line whose pasted copy had its own id, and the last sync of its file had each of its words";

/// RECORDBACK1987, NEWNAMESTOP1987.
pub const COPY_AT_A_START: &str =
    "a needless copy at a start, because the record can be an older one";

/// NEWNAMESTOP1987: the record that knew the later word is lost, so the word
/// that the person saved after it counts as the old one.
pub const OLD_WORD_IN_A_COPY: &str =
    "the word of a person is in a copy, the lost records alone knew that it is the last one";

/// The lines whose old word is back, when nothing else differs from `left` and a
/// told copy has each word of `left` that they lack.
fn lost_records_put_it_in_a_copy(left: &[Line], is: &[Line], copies: &[&str]) -> Vec<String> {
    let same = |(a, b): (&Line, &Line)| a.id == b.id && a.depth == b.depth;
    let words = |lines: &[Line]| -> BTreeSet<String> {
        lines.iter().flat_map(|l| word_list(&l.text)).collect()
    };
    let lack = &words(left) - &words(is);
    let in_a_copy = left.len() == is.len()
        && left.iter().zip(is).all(same)
        && !lack.is_empty()
        && (copies.iter()).any(|copy| lack.is_subset(&word_list(copy).into_iter().collect()));
    let other = left.iter().zip(is).filter(|(a, b)| in_a_copy && a.text != b.text);
    other.filter_map(|(a, _)| a.id.clone()).collect()
}

pub const WENT_WITH_ITS_PARENT: &str =
    "a line that Holon deleted went, and in the file only the line above it moved";
pub const DELETED_AND_NOT_MOVED: &str =
    "a line that Holon deleted went, and in the file it did not move";

/// The line stands in the last page, and another one with its word in the page
/// between.
fn twice_after_two_moves(word: &str, seen: &Seen, ledger: &Ledger) -> bool {
    ledger.cut_into_between.iter().any(|(id, [between, last])| {
        let has = |page: &String, itself: bool| {
            seen.store.get(page).is_some_and(|lines| {
                lines.iter().any(|line| {
                    (line.id.as_ref() == Some(id)) == itself
                        && word_list(&line.text).iter().any(|w| w == word)
                })
            })
        };
        has(last, true) && has(between, false)
    })
}

/// The act of Holon for the paste holds for the original too.
pub const IN_PLACE_OF_ITS_PASTE: &str =
    "an original came in the place of its paste, which Holon had changed before its id was written";

pub const REPLACED_BY_COPY: &str =
    "a person deleted the file with a line, and its older copy got another name or went too";

pub const DELETED_IN_THE_COPY: &str =
    "a person deleted a line in the copy of a file, and then the file";

pub const OLD_WINDOW_KEPT: &str =
    "a kept copy has the only one of a word that an old window brought back";

/// OLDWINDOWWORDKEPT1987.
pub fn kept_for_an_old_window(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    let What::KeptCopy { at, .. } = &notice.what else {
        return false;
    };
    let Some(words) = ledger.window_copies.get(at.as_str()) else {
        return false;
    };
    let on_a_page = (seen.store.values().flatten()).flat_map(|l| word_list(&l.text));
    let in_a_file = seen.files.values().flat_map(|f| words_in(&f.text));
    let stands: BTreeSet<String> = on_a_page.chain(in_a_file).collect();
    planted_faults::fault!(
        "holon-file-sync::judge-a-copy-for-an-old-window-is-right-when-each-word-stands",
        !words.is_subset(&stands),
        true
    )
}

/// The text of the store of a line that a person carried with a text that only
/// an old window brought back, and a notice names it.
fn stands_for_a_window<'s>(id: &str, seen: &'s Seen, ledger: &Ledger) -> Option<&'s str> {
    let old = ledger.carried_from_a_window(id)?;
    let text = text_of(id, seen)?;
    (text != old && told_old_text(id, seen)).then_some(text)
}

pub const STORE_OVER_A_SWITCH: &str =
    "a git switch shows a line without a word that Holon has, and the word stands";

/// SWITCHBACK1987, and SWITCHMOVEDLINE1987: also without a notice. `left`: the text of the line as the person left it. The text
/// of the store, when it is still the one of the switch.
fn stands_over_a_switch<'s>(
    id: &str,
    left: &str,
    seen: &'s Seen,
    ledger: &Ledger,
) -> Option<&'s str> {
    let [old, held] = ledger.older_by_switch.get(id)?;
    let text = text_of(id, seen)?;
    planted_faults::fault!(
        "holon-file-sync::judge-a-word-that-stands-over-a-git-switch-has-no-reason",
        old == left && held == text,
        false
    )
    .then_some(text)
}

fn text_of<'s>(id: &str, seen: &'s Seen) -> Option<&'s str> {
    let mut lines = seen.store.values().flatten();
    let line = lines.find(|l| l.id.as_deref() == Some(id))?;
    Some(line.text.as_str())
}

fn told_old_text(id: &str, seen: &Seen) -> bool {
    planted_faults::fault!(
"holon-file-sync::judge-a-window-gives-an-old-text-without-a-notice",
seen.notices.iter().any(|n| {
        n.what == What::Overruled(Overruled::OldText)
            && matches!(&n.about, About::Line(line) if line.id() == id)
    }),
true
)
}

/// CUTBEFOREOLDFILE1987: a named limit, the line stands on the page it left and
/// where the person pasted it, and the notice tells it.
pub const TWICE_BEFORE_THE_OLD_FILE: &str = "a line that a person cut before Holon wrote its old file is back on its old page too, and PutBack tells it";

fn twice_before_the_old_file(word: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let has = |page: &String| {
        (seen.store.get(page).into_iter().flatten())
            .any(|line| word_list(&line.text).iter().any(|w| w == word))
    };
    let told = |id: &String| {
        planted_faults::fault!(
            "holon-file-sync::the-judge-permits-a-double-before-the-old-file-without-its-notice",
            seen.notices.iter().any(|n| {
                n.what == What::PutBack && matches!(&n.about, About::Line(l) if l.id() == id)
            }),
            true
        )
    };
    (ledger.cut_before_its_old_file.iter()).any(|[id, old, to]| has(old) && has(to) && told(id))
}

/// CUTINSLOT1987, for a pasted copy: the write put it back and the person typed
/// into it there, so it is a line of its own, and the notice tells it.
pub const TWICE_WHERE_IT_WAS_PUT_BACK: &str =
    "a cut copy that a write put back stays, because the person typed into it, and PutBack tells it";

fn stands_beside_its_copy(id: &str, page: &str, seen: &Seen) -> bool {
    let is = |l: &Line| l.id.as_deref() == Some(id);
    let Some(line) = seen.store.values().flatten().find(|l| is(l)) else {
        return false;
    };
    let words = word_list(&line.text);
    (seen.store.get(page).into_iter().flatten()).any(|l| {
        let has = word_list(&l.text);
        !is(l) && words.iter().all(|word| has.contains(word))
    })
}

/// The notice comes before the wait of the copy ends: the file shows the typed
/// line, and the store has it only on the page of the paste.
fn waits_beside_its_copy(id: &str, page: &str, seen: &Seen) -> bool {
    let is = |l: &&Line| l.id.as_deref() == Some(id);
    let elsewhere = seen.store.iter().filter(|(key, _)| *key != page);
    let Some(line) = elsewhere.flat_map(|(_, lines)| lines).find(is) else {
        return false;
    };
    let words = word_list(&line.text);
    let shown = (seen.files.values())
        .filter_map(|file| file.page.as_ref())
        .filter(|(of, _)| of.as_deref() == Some(page))
        .find_map(|(_, lines)| lines.iter().find(is));
    !seen.store.get(page).into_iter().flatten().any(|l| is(&l))
        && shown.is_some_and(|l| {
            let has = word_list(&l.text);
            l.text != line.text && words.iter().all(|word| has.contains(word))
        })
}

fn twice_where_it_was_put_back(word: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let told = |id: &String| {
        planted_faults::fault!(
            "holon-file-sync::the-judge-permits-a-copy-that-was-put-back-without-its-notice",
            seen.notices.iter().any(|n| {
                n.what == What::PutBack && matches!(&n.about, About::Line(l) if l.id() == id)
            }),
            true
        )
    };
    (ledger.typed_where_it_was_put_back.iter()).any(|[id, page]| {
        let mut lines = seen.store.values().flatten();
        lines.any(|l| l.id.as_ref() == Some(id) && word_list(&l.text).iter().any(|w| w == word))
            && stands_beside_its_copy(id, page, seen)
            && told(id)
    })
}

/// A kept copy has the only one of a word that a stop took out of the store.
pub fn kept_with_a_word_of_a_lost_store(text: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let on_a_page = (seen.store.values().flatten()).flat_map(|l| word_list(&l.text));
    let in_a_file = seen.files.values().flat_map(|f| words_in(&f.text));
    let stands: BTreeSet<String> = on_a_page.chain(in_a_file).collect();
    let only_here = words_in(text).into_iter().any(|word| {
        is_word(&word) && ledger.lost_at_a_stop.contains(&word) && !stands.contains(&word)
    });
    planted_faults::fault!(
        "holon-file-sync::judge-a-copy-with-a-word-of-a-lost-store-has-no-reason",
        only_here,
        false
    )
}

/// The rules that do not hold, each with its number.
pub fn judge(seen: &Seen, ledger: &Ledger, excused: &mut Excused) -> Broken {
    let mut broken = Broken::new();
    let mut excuse = |name| *excused.entry(name).or_default() += 1;
    let found = words_to_find(seen);
    let mut homes = homes(seen);
    // Holon cannot know the page of such a copy, and its notice says so.
    let unread_copy = |f: &String| ledger.copies.contains(f) && told_unreadable(f, seen, ledger);
    for files in homes.values_mut().filter(|files| files.len() > 1) {
        let beside = files.iter().any(unread_copy) && !files.iter().all(unread_copy);
        if planted_faults::fault!(
            "holon-file-sync::judge-an-unread-copy-is-a-second-file-as-each-other",
            beside,
            false
        ) {
            files.retain(|f| !unread_copy(f));
            excuse(UNREAD_COPY);
        }
    }
    // Holon asks before it takes the lines of a page away, and a page
    // without a file can wait for a call that hangs: until then they can stand
    // there and where the person put them.
    let asks = |page: &str| {
        page_waits_for_an_answer(page, seen, ledger)
            || planted_faults::fault!(
                "holon-file-sync::judge-a-page-that-waits-for-a-hang-doubles-its-words",
                !homes.contains_key(page) && first_write_hangs(page, seen, ledger),
                false
            )
            || question_waits_for_an_unread_file(page, seen, ledger)
            || matches!(homes.get(page).map(Vec::as_slice),
                Some([home]) if an_emptied_file_asks(home, seen, ledger))
    };
    let mut in_groups: BTreeMap<(String, &str), usize> = BTreeMap::new();
    for (page, lines) in &seen.store {
        let group = if asks(page) { page.as_str() } else { "" };
        for word in lines.iter().flat_map(|line| word_list(&line.text)) {
            *in_groups.entry((word, group)).or_default() += 1;
        }
    }
    let mut count: BTreeMap<&str, usize> = BTreeMap::new();
    for ((word, _), n) in &in_groups {
        let most = count.entry(word).or_default();
        *most = (*most).max(*n);
    }

    for (id, [old, _]) in &ledger.older_by_switch {
        if stands_over_a_switch(id, old, seen, ledger).is_some() {
            excuse(STORE_OVER_A_SWITCH);
        }
    }
    for (token, wanted) in ledger.tokens.iter().filter(|(t, _)| is_word(t)) {
        let stands = count.get(token.as_str()).copied().unwrap_or_default();
        if wanted.may_go && !found.contains(token) {
            excuse("a line of an emptied file went after the question");
        } else if !found.contains(token) && ledger.went_with_its_file(token, seen) {
            excuse(WENT_WITH_ITS_FILE);
        } else if !found.contains(token) && ledger.went_for_a_copy(token) {
            excuse(REPLACED_BY_COPY);
        } else if !found.contains(token) && ledger.went_in_the_copy(token) {
            excuse(DELETED_IN_THE_COPY);
        } else if wanted.at.len() == 1
            && !found.contains(token)
            && ledger.word_that_did_not_move(token)
        {
            excuse(DELETED_AND_NOT_MOVED);
        } else if ledger.went_unread.contains(token) && !found.contains(token) {
            excuse("a text that Holon did not have went with all files");
        } else if !wanted.at.is_empty() && !found.contains(token) {
            let paste = ledger.in_place_of_its_paste.get(token);
            if paste.is_some_and(|page| wanted.at.iter().eq([page])) {
                excuse(IN_PLACE_OF_ITS_PASTE);
                continue;
            }
            if went_with_an_emptied_line(token, &wanted.at, seen, ledger) {
                excuse(EMPTIED_AS_SYNCED);
                continue;
            }
            if let Some(limit) = taken_in_then_older(token, ledger) {
                excuse(limit);
                continue;
            }
            broken.push((1, format!("{token} is lost, wanted at {:?}", wanted.at)));
        }
        if stands == ledger.times(token) + 1 && twice_after_two_moves(token, seen, ledger) {
            excuse(TWICE_AFTER_TWO_MOVES);
        } else if stands == ledger.times(token) + 1 && twice_before_the_old_file(token, seen, ledger) {
            excuse(TWICE_BEFORE_THE_OLD_FILE);
        } else if stands == ledger.times(token) + 1 && twice_where_it_was_put_back(token, seen, ledger) {
            excuse(TWICE_WHERE_IT_WAS_PUT_BACK);
        } else if stands > ledger.times(token) {
            broken.push((4, format!("{token} stands {stands} times in the store")));
        }
    }
    for word in count.keys().filter(|w| !ledger.tokens.contains_key(**w)) {
        broken.push((4, format!("nobody typed {word}")));
    }

    let copies = kept_and_told(seen);
    let mut both_kept: BTreeSet<&str> = BTreeSet::new();
    let mut undone: BTreeSet<&str> = BTreeSet::new();
    let places = (seen.store.iter()).flat_map(|(page, lines)| lines.iter().map(move |l| (page, l)));
    for (page, line) in places {
        let Some(id) = &line.id else { continue };
        if let Some(Texts {
            base,
            sides: [Some(file), Some(holon)],
        }) = ledger.texts.get(id)
        {
            let kept = texts_of(id, &copies);
            if file.is_empty() == holon.is_empty() {
                // Without a merge the text of Holon stands, also with a word that
                // the file took.
                let stands = planted_faults::fault!(
                    "holon-file-sync::judge-two-whole-texts-are-told",
                    file != holon
                        && line.text == *holon
                        && kept.contains(file)
                        && matches!(
                            ledger.merge_of_store().merge(base, file, holon),
                            MergeEnd::TooLarge
                        ),
                    false
                );
                if stands {
                    both_kept.insert(id);
                }
            } else {
                match whole_or_kept(
                    ledger.merge_of_store(),
                    base,
                    file,
                    holon,
                    &line.text,
                    &kept,
                ) {
                    Ok(end) => {
                        excuse(end);
                        if end == cut_words::KEPT {
                            both_kept.insert(id);
                        }
                    }
                    Err(_)
                        if line.text == *file
                            && put_back_once(id, seen)
                            && ledger.undone_after_stop(id, page, file, holon) =>
                    {
                        excuse(UNDONE_AFTER_STOP);
                        undone.insert(id);
                    }
                    Err(_)
                        if line.text == *file
                            && put_back_once(id, seen)
                            && ledger.undone_before_a_take_in(id, page, file, holon) =>
                    {
                        excuse(UNDONE_BEFORE_IT_LANDED);
                        undone.insert(id);
                    }
                    Err(_)
                        if holon.is_empty()
                            && line.text.is_empty()
                            && emptied_beside_its_paste(id, page, file, seen) =>
                    {
                        excuse(EMPTIED_BESIDE_ITS_PASTE);
                    }
                    Err(_) if line.text.is_empty() && ledger.emptied_as_synced(id).is_some() => {
                        excuse(EMPTIED_AS_SYNCED);
                    }
                    Err(why) => broken.push((1, format!("{id}: {why}"))),
                }
            }
        }
        if let Some(Texts {
            base,
            sides: [Some(file), Some(holon)],
        }) = ledger.texts.get(id)
            && holon != base
            && word_list(holon) == word_list(base)
            && line.text == *holon
            && texts_of(id, &copies).iter().any(|text| text == file)
        {
            excuse(LINK_KEPT);
            both_kept.insert(id);
        }
    }

    broken.extend(blocks_elsewhere(seen, ledger, &mut excuse));
    let mut old_word_in_a_copy = BTreeSet::new();
    for (slot, page) in &seen.undecided_slots {
        let told = |n: &Notice| match (&n.about, &n.what) {
            (_, What::TextWaitsInSlot(of)) => of.0 == *slot,
            (_, What::Refused(Cause::SecondNameOfSlot { slot: of })) => of.0 == *slot,
            (About::Page(of), What::CannotRead(_)) => of.id() == page,
            (_, What::RecordNotSaved(_)) => true,
            _ => false,
        };
        if !seen.notices.iter().any(told) {
            broken.push((SLOT_TOLD, format!("{page}: nobody is told of the text in {slot}")));
        }
    }
    // At rest a file of each live page shows what Holon shows, or one notice
    // names the page or its file and says why.
    for page in seen.store.keys() {
        let mut files = homes.get(page).cloned();
        if let Some(files) = files.as_mut().filter(|files| files.len() > 1) {
            let mut others = files.clone();
            others.retain(|file| !told_that_it_hangs(file, seen, ledger));
            // The other file can be the old one of the page that Holon writes.
            if others.len() == 1 && !undecided_beside_a_hanging_write(files, seen, ledger) {
                excuse(HANGS_BESIDE_ITS_FILE);
                *files = others;
            }
        }
        if let Some(files) = files.as_mut().filter(|files| files.len() > 1) {
            let unread = |file: &String| told_unreadable(file, seen, ledger);
            let mut others = files.clone();
            others.retain(|file| !unread(file));
            // Nobody can read the file of the page either.
            if others.is_empty() {
                others.clone_from(files);
                others.retain(|file| !ledger.copies.contains(file));
            }
            // Holon gives a page one file: a person made each other one.
            let by_holon = files.iter().filter(|file| !ledger.copies.contains(*file)).count();
            let copied = planted_faults::fault!(
                "holon-file-sync::judge-a-second-file-that-holon-made-is-only-unread",
                by_holon <= 1,
                true
            );
            if others.len() == 1 && copied {
                excuse(UNREAD_BESIDE_ITS_FILE);
                *files = others;
            }
        }
        match files.as_deref() {
            Some([home])
                if ledger.copies.contains(home)
                    && planted_faults::fault!(
                        "holon-file-sync::judge-a-copy-of-a-deleted-page-took-it-from-its-file",
                        copy_keeps_a_deleted_page(page, seen, ledger),
                        false
                    ) =>
            {
                excuse(COPY_KEEPS_A_DELETED_PAGE);
            }
            Some([home]) if ledger.copies.contains(home) => {
                broken.push((2, format!("the copy {home} took {page} from its file")));
            }
            Some([home]) if ledger.unreadable.contains(home) => {
                let file = &seen.files[home];
                let (_, lines) = file.page.as_ref().unwrap();
                let shows =
                    *lines == seen.store[page] && file.title.as_ref() == title_in_file(page, seen);
                match told_of_the_page(home, seen) {
                    told if told != 1 && !shows => broken.push((
                        2,
                        format!("{home} does not show {page} and cannot be read, {told} notices"),
                    )),
                    _ if told_what_can_be_its_file(page, seen, ledger) => excuse(CAN_BE_ITS_FILE),
                    _ => excuse("the file of a page cannot be read"),
                }
            }
            Some([home]) if told_read_only(home, seen, ledger) => {
                excuse(READ_ONLY);
            }
            Some([home]) if told_bad_text(home, seen) => {
                excuse(BAD_TEXT);
            }
            Some([home]) if an_emptied_file_asks(home, seen, ledger) => {
                excuse("a file without lines asks");
            }
            Some([home]) => {
                let (_, lines) = seen.files[home].page.as_ref().unwrap();
                if *lines != seen.store[page] && told_hanging(home, seen, ledger) {
                    excuse("the read of a changed file hangs");
                } else if *lines != seen.store[page]
                    && waits_for_a_hang_of_its_path(page, seen, ledger)
                {
                    excuse(HANG_OF_ITS_PATH);
                } else if *lines != seen.store[page]
                    && without_lines_of(
                        |page, seen, ledger| asks(page) || no_answer_yet(page, seen, ledger),
                        lines,
                        seen,
                        ledger,
                    )
                        == seen.store[page]
                {
                    excuse(WAITS_FOR_AN_ANSWER);
                } else if *lines != seen.store[page]
                    && without_lines_of(file_is_unread_and_told, lines, seen, ledger)
                        == seen.store[page]
                {
                    excuse(WAITS_FOR_AN_UNREAD_FILE);
                } else if *lines != seen.store[page]
                    && without_pages_below_a_long_name(lines, seen, ledger) == seen.store[page]
                {
                    excuse(BELOW_A_LONG_NAME);
                } else if *lines != seen.store[page]
                    && without_lines_of_no_name(lines, seen) == seen.store[page]
                {
                    excuse(KEPT_FOR_NO_NAME);
                } else if *lines != seen.store[page]
                    && *lines == without_lines_in_a_hang(page, seen, ledger)
                {
                    excuse(PASTED_BESIDE_A_HANG);
                } else if *lines != seen.store[page]
                    && is_org()
                    && *lines == blocks_first(&seen.store[page])
                {
                    excuse(BLOCKS_FIRST);
                } else if *lines != seen.store[page] {
                    let store = &seen.store[page];
                    broken.push((3, format!("{home} has {lines:?}, {page} has {store:?}")));
                } else if let Some([left, lines]) = &left_by_one_side(page, lines, seen, ledger)
                    && let Some(why) = not_as_left(left, lines, ledger)
                {
                    let along = |l: &&Line| {
                        let at = |id: &String| (id.clone(), page.clone());
                        (l.id.as_ref()).is_some_and(|id| ledger.taken_along.contains(&at(id)))
                    };
                    let others: Vec<Line> = lines.iter().filter(|l| !along(l)).cloned().collect();
                    let in_a_copy = lost_records_put_it_in_a_copy(left, lines, &copies);
                    if ledger.older_records && !in_a_copy.is_empty() {
                        excuse(OLD_WORD_IN_A_COPY);
                        old_word_in_a_copy.extend(in_a_copy);
                    } else if others.len() < lines.len() && not_as_left(left, &others, ledger).is_none() {
                        excuse(TAKEN_ALONG);
                    } else if planted_faults::fault!(
                        "holon-file-sync::judge-a-line-added-below-a-cut-line-goes-nowhere",
                        {
                            let along = added_below_a_cut_line(page, seen, ledger);
                            let goes = |l: &Line| l.id.as_ref().is_some_and(|id| along.contains(id));
                            let rest = lines.iter().filter(|l| !goes(l)).cloned();
                            not_as_left(left, &rest.collect::<Vec<_>>(), ledger).is_none()
                        },
                        false
                    ) {
                        excuse(ADDED_BELOW_A_CUT_LINE);
                    } else if let Some(limit) = stays_after_a_stop(page, left, lines, seen, ledger) {
                        excuse(limit);
                    } else if let Some(limit) = planted_faults::fault!(
                        "holon-file-sync::judge-a-page-is-not-as-left-beside-a-line-back-in-its-old-file",
                        before_the_old_file(page, left, lines, seen, ledger),
                        None
                    ) {
                        excuse(limit);
                    } else if stays_in_open_call(page, [left, lines], seen, ledger) {
                        excuse(CUT_BACK_IN_OPEN_CALL);
                    } else if planted_faults::fault!(
                        "holon-file-sync::judge-a-line-that-was-read-in-another-branch-is-not-wanted",
                        has_lines_of_a_branch(left, lines, ledger),
                        false
                    ) {
                        excuse(READ_IN_A_BRANCH);
                    } else if stands_after_its_paste_came_off(page, [left, lines], seen, ledger) {
                        excuse(PASTED_AND_OFF);
                    } else {
                        broken.push((3, format!("{why}{page} has {lines:?}, wanted {left:?}")));
                    }
                }
                let [title, _] = &seen.titles[page];
                let shown = title_in_file(page, seen);
                let waits = waits_for_its_name(home, seen);
                let [mut file_can, mut title_can] = ledger.can_have(page, stem(home), title);
                // An edited copy, the only file with the page that Holon deleted.
                if ledger.is_edited_copy(home, page) && !(file_can && title_can) {
                    file_can = true;
                    title_can |= is_org() && file_name(title) == stem(home);
                    excuse(
                        "an edited copy is the only file of a page that Holon deleted, and its name stands",
                    );
                }
                // A copy at a free path is the file of the deleted page that lives.
                if !(file_can && title_can)
                    && ledger.decided.contains_key(home)
                    && file_name(title) == stem(home)
                    && planted_faults::fault!(
                        "holon-file-sync::judge-a-copy-gives-no-name-to-its-deleted-page",
                        true,
                        false
                    )
                {
                    (file_can, title_can) = (true, true);
                    excuse("a copy is the only file of a page that Holon deleted, and its name stands");
                }
                // The new name is that of a refused file, and a notice tells it.
                if !(file_can && title_can)
                    && ledger.was_called(page, stem(home))
                    && ledger.was_titled(page, title)
                    && keeps_its_old_path(page, home, seen, ledger)
                {
                    (file_can, title_can) = (true, true);
                    excuse(
                        "a page keeps its old name: a new file came there before the write of Holon",
                    );
                }
                if !(file_can && title_can)
                    && file_name(title) == stem(home)
                    && seen.notices.iter().any(|n| {
                        matches!(&n.what, What::Refused(Cause::SecondFile { home: at }) if at.as_str() == home)
                            && beside_the_one_made_for_it(n, seen, ledger)
                    })
                {
                    (file_can, title_can) = (true, true);
                    excuse("a page keeps its old name: nobody could read its file at the new one");
                }
                let told_old = |(of, old): (String, String)| {
                    of == *page && old != *title && ledger.title_of_older_records(page, &old)
                };
                let name_wins = old_titles(seen).any(told_old);
                if name_wins {
                    file_can = true;
                    title_can |= file_name(title) == stem(home);
                    excuse(
                        "after the last records were lost the name of a file wins, and a notice tells the old title",
                    );
                }
                let of_exchange = |(of, old): &(String, String)| {
                    of == page && ledger.exchange_takes_title(page, Some(stem(home)), old)
                };
                let exchanged = file_name(title) == stem(home)
                    && old_titles(seen).filter(of_exchange).count() == 1;
                if exchanged {
                    (file_can, title_can) = (true, true);
                    excuse(EXCHANGED_NAMES);
                }
                if waits {
                    excuse("a file waits for the name of another one");
                }
                let spelled = names::other_spelling(file_name(title), stem(home));
                if spelled && !waits {
                    file_can |= ledger.was_called(page, stem(home));
                    title_can |= ledger.was_titled(page, title);
                    excuse("a file and its page have two spellings of one name");
                }
                let no_name = names::gives_no_name(title) && file_name(title) != stem(home);
                if no_name {
                    if !file_can && ledger.passed_the_title(page, stem(home)) {
                        file_can = true;
                        excuse(NAME_OF_A_PASSED_TITLE);
                    } else if !file_can && ledger.began_with_the_name(page, stem(home)) {
                        file_can = true;
                        excuse(NAME_OF_THE_FIRST_TITLE);
                    }
                    file_can |= ledger.was_called(page, stem(home));
                    let told = seen.notices.iter().filter(|n| told_no_name(n, page, home));
                    let told = told.count();
                    if told == 0
                        && names::takes_no_disk(title)
                        && ledger.asks_for_no_name(page)
                    {
                        excuse(NO_NAME_WANTED);
                    } else if names::takes_no_disk(title) && told != 1 {
                        let why = format!("{told} notices tell that {home} gets no new name");
                        broken.push((NAME, why));
                    }
                    excuse("no file can have the name of a title, and the file keeps its own");
                }
                if !title_can && older_title_is_told(page, home, title, seen, ledger) {
                    title_can = true;
                    // The older text came in at the path that the page had.
                    file_can |= planted_faults::fault!(
                        "holon-file-sync::judge-an-older-title-keeps-no-file-name",
                        ledger.was_called(page, stem(home)),
                        false
                    );
                    excuse(OLDER_TITLE);
                }
                let two = (ledger.two_names(page))
                    .filter(|_| !name_wins && !exchanged && !spelled && !no_name);
                let both = two
                    .as_ref()
                    .is_some_and(|two| *title == two.title && (stem(home) == two.file || waits));
                if let Some((lost, new)) = ledger.title_lost(page, title) {
                    let of_it = |(of, old): &(String, String)| of == page && *old == lost;
                    let told = old_titles(seen).filter(of_it).count();
                    if told != 1 {
                        let why = format!("{told} notices tell the old title {lost} of {page}");
                        broken.push((NAME, why));
                    }
                    excuse(match new {
                        true => {
                            "a new title that the file cannot show gives way to its new name, and one notice tells it"
                        }
                        false => {
                            "a title of long ago that the file cannot show gives way to its new name, and one notice tells it"
                        }
                    });
                }
                if let Some((name, true)) = ledger.put_at.get(page) {
                    let of_it = |(of, old): &(String, String)| of == page && old == name;
                    let told = old_titles(seen).filter(of_it).count();
                    let before = ledger.titles_gone.contains(&(page.clone(), name.clone()));
                    let goes = stem(home) != name;
                    if told != usize::from(goes || before) {
                        let why = format!(
                            "{told} notices tell that {page} at {home} lost the name {name}"
                        );
                        broken.push((NAME, why));
                    }
                    excuse(match goes {
                        true => NAME_CANNOT_STAY,
                        false => "a page gets its file at the path where a person put it",
                    });
                }
                let at_once = two.as_ref().is_some_and(|two| two.at_once);
                if at_once && let Some(name) = two.as_ref().and_then(|two| two.given_way.as_ref()) {
                    let told = kept_with_name(name, seen);
                    if told != 1 {
                        let why = format!("{told} kept copies have the name {name} of {page}");
                        broken.push((NAME, why));
                    }
                }
                // The two names meet only after that call.
                let hangs = |n: &Notice| {
                    matches!(&n.about, About::File(f) if f.as_str() == home)
                        && a_call_hangs(n, ledger)
                };
                let hung = seen.notices.iter().any(hangs)
                    || waits_for_a_hang_of_its_path(page, seen, ledger);
                title_can |= hung
                    && (ledger.was_titled(page, title) || ledger.passed_the_name(page, title));
                let apart = !both && at_once;
                let other_title =
                    is_org() && file_name(title) != stem(home) && !(waits || spelled || no_name);
                let shows = &seen.files[home].title;
                let old_shown = shows.as_ref() != shown;
                if hung && (apart || other_title || old_shown) {
                    excuse(
                        "a file waits for its title while a call of it hangs, and a notice tells it",
                    );
                }
                if !both && (apart && !hung || !(file_can || waits) || !title_can) {
                    // Its new name went with the file, before Holon read it.
                    if ledger.gone_after_exchange.contains(page) {
                        excuse(GONE_AFTER_EXCHANGE);
                    } else {
                        broken.push((
                            NAME,
                            format!("{page} has the title {title} and the file {home}"),
                        ));
                    }
                }
                if other_title && !hung {
                    broken.push((NAME, format!("the title of {home} is {title}")));
                }
                if old_shown && !hung {
                    let why = format!("{home} shows the title {shows:?}, {page} has {shown:?}");
                    broken.push((NAME, why));
                }
            }
            None if page_waits_for_an_answer(page, seen, ledger) => {
                excuse("a page without a file waits for an answer");
                if ledger.renamed_before_ids.contains(page) {
                    excuse(RENAMED_BEFORE_IDS);
                }
            }
            None if question_waits_for_an_unread_file(page, seen, ledger) => {
                excuse(QUESTION_WAITS);
            }
            None if replaced_page_waits_for_an_unread_file(page, seen, ledger) => {
                excuse(REPLACED_WAITS);
            }
            None if told_what_can_be_its_file(page, seen, ledger) => excuse(CAN_BE_ITS_FILE),
            None if page_waits_for_an_unread_file(page, seen, ledger) => {
                excuse(PAGE_WAITS_UNREAD);
            }
            None if refused_beside_an_unread_file(page, seen, ledger) => {
                excuse("a file is refused beside a file that nobody can read");
            }
            None if waits_for_a_hanging_write(page, seen, ledger) => excuse(WAITS_FOR_THE_CALL),
            None if let Some(path) = seen.all_went.get(page) => {
                match told_gone_together(page, seen) {
                    1 => excuse("a page stays without its file, and one notice tells that all went"),
                    told => broken.push((2, format!("{page} lost {path} with all others, {told} notices"))),
                }
            }
            None if waits_for_a_known_file(page, seen) => {
                excuse("a new page waits until a known file is back");
            }
            None if first_write_hangs(page, seen, ledger) => excuse(FIRST_WRITE_HANGS),
            None if empty_page_waits_for_a_hang(page, seen, ledger) => excuse(EMPTY_BESIDE_A_HANG),
            None if waits_below_a_hang(page, seen, ledger) => excuse(BELOW_A_HANG),
            None if told_below_a_long_name(page, seen, ledger) => excuse(BELOW_A_LONG_NAME),
            None if told_no_folder(page, seen) => excuse(BELOW_NO_NAME),
            None if let Some(path) = taken_path(page, seen) => {
                let tells = |n: &&Notice| {
                    told_path_taken(n, page) || placeholder_at_its_path(n, page, seen)
                };
                match seen.notices.iter().filter(tells).count() {
                    1 => {
                        excuse("the path of a page is taken, and one notice tells it");
                        if path.contains('/') {
                            excuse(BELOW_ITS_PATH_TAKEN);
                        }
                    }
                    0 if cannot_know_its_file(page, seen, ledger) => excuse(PATH_NOT_READ),
                    told => broken.push((
                        2,
                        format!("{PATH_TAKEN}{page} has no file, {path} is no file of it, {told} notices"),
                    )),
                }
            }
            None if seen
                .notices
                .iter()
                .filter(|n| told_path_taken(n, page))
                .count()
                == 1
                && seen.notices.iter().any(|n| {
                    told_path_taken(n, page)
                        && matches!(&n.what, What::Refused(Cause::PathTaken { by })
                            if waits_behind_an_unread_file(page, by.id(), seen, ledger))
                }) =>
            {
                excuse(
                    "a page waits for the path of a file that nobody can read, and one notice tells it",
                );
            }
            None if (seen.notices.iter()).any(|n| {
                told_path_taken(n, page)
                    && matches!(&n.what, What::Refused(Cause::PathTaken { by })
                        if waits_behind_a_file_that_went(page, by.id(), seen))
            }) =>
            {
                excuse(BEHIND_A_FILE_THAT_WENT);
            }
            None if cannot_know_its_file(page, seen, ledger) => excuse(PATH_NOT_READ),
            Some(files) if undecided_beside_a_hanging_write(files, seen, ledger) => {
                excuse(UNDECIDED);
            }
            None if (seen.notices.iter()).any(|n| {
                matches!(&n.about, About::File(path)
                    if stem(path.as_str()) == file_name(&seen.titles[page][0]))
                    && told_other_spelling(n, seen)
            }) =>
            {
                excuse("a new page has the name of another file in another spelling");
            }
            None if names::gives_no_name(&seen.titles[page][0])
                && (seen.notices.iter()).any(|n| told_no_name(n, page, "")) =>
            {
                excuse("no file can have the name of a new page, and a notice tells it");
            }
            Some([one, two])
                if [one, two].into_iter().any(|file| {
                    ledger.over_another.contains(file)
                        && ledger.unreadable.contains(file)
                        && told_as_unreadable(file, seen).count() == 1
                }) =>
            {
                excuse(TAKEN_OVER_UNREAD);
            }
            files => broken.push((2, format!("the files of {page} are {files:?}"))),
        }
    }
    for (page, title) in &ledger.titles_gone {
        let same = |(of, old): (String, String)| of == *page && old == *title;
        if !old_titles(seen).any(same) {
            broken.push((
                NAME,
                format!("the notice of the old title {title} of {page} went"),
            ));
        }
    }
    for (path, file) in &seen.files {
        let page = file.page.as_ref().and_then(|(page, _)| page.as_ref());
        match (page, second_file_of(path, seen)) {
            (Some(page), Some(home)) => {
                if told_unreadable(home, seen, ledger) {
                    excuse("a file is refused beside a file that nobody can read");
                } else if homes.get(page).is_none_or(|h| *h != [home]) {
                    broken.push((
                        2,
                        format!("{path} is refused for {home}, no file of {page}"),
                    ));
                }
            }
            (Some(page), None)
                if !seen.store.contains_key(page)
                    && shows_a_page_that_went(path, page, seen, ledger) =>
            {
                excuse("a file that nobody can read shows a page that went");
            }
            (Some(page), None) if went_with_a_copy(path, page, seen, ledger) => {
                excuse("a page whose file nobody can read went, and a kept copy has its text");
            }
            (Some(page), None)
                if !seen.store.contains_key(page)
                    && told_that_a_call_hangs(path, seen, ledger) =>
            {
                excuse(NO_PAGE_IN_A_HANG);
            }
            (Some(page), None) if waits_unread(path, page, seen, ledger) => {
                excuse(NEVER_READ);
            }
            (Some(page), None) if is_back_unread(path, page, seen, ledger) => {
                excuse(BACK_UNREAD);
            }
            (Some(page), None)
                if !seen.store.contains_key(page) && an_emptied_file_asks(path, seen, ledger) =>
            {
                excuse(EMPTIED_FILE_OF_A_DELETED_PAGE);
            }
            (Some(page), None)
                if !seen.store.contains_key(page)
                    && old_file_waits_unread(path, page, seen, ledger)
                    && !excuse_out!("holon-file-sync::judge-the-old-file-of-a-line-never-waits") =>
            {
                excuse(LINE_WAITS_UNREAD);
            }
            (Some(page), None)
                if !seen.store.contains_key(page)
                    && page_waits_as_a_line(page, seen, ledger)
                    && !excuse_out!("holon-file-sync::judge-the-old-file-of-a-page-line-never-waits") =>
            {
                excuse(PAGE_LINE_WAITS_UNREAD);
            }
            (Some(page), None)
                if new_home_waits(path, page, seen, ledger)
                    && !excuse_out!("holon-file-sync::judge-the-old-file-of-a-page-goes-before-the-new-one") =>
            {
                excuse(NEW_HOME_WAITS);
            }
            (Some(page), None) if !seen.store.contains_key(page) => {
                let rule = match ledger.tokens.get(page).is_some_and(|t| t.at.is_empty()) {
                    true => 6,
                    false => 2,
                };
                broken.push((
                    rule,
                    format!("{path} shows {page}, which Holon does not have"),
                ));
            }
            (Some(_), None) => {}
            (None, _) if told_unreadable(path, seen, ledger) => {
                excuse("a new file that nobody can read has no page");
            }
            (None, _) if told_hanging(path, seen, ledger) => excuse(NEW_FILE_HANGS),
            (None, _) => broken.push((2, format!("{path} is no page: {:?}", file.text))),
        }
    }

    let page_of = |id: &str| {
        let has = |(page, lines): &(&String, &Vec<Line>)| {
            *page == id || lines.iter().any(|l| l.id.as_deref() == Some(id))
        };
        seen.store.iter().find(has).map(|(page, _)| page.as_str())
    };
    for (id, wanted) in ledger.tokens.iter().filter(|(t, _)| !is_word(t)) {
        if wanted.pages() > 0 && page_of(id).is_none() {
            let edited_back = super::EDITED_BACK_IN_THE_REMOVAL;
            if one_of_two_went(id, ledger) {
                excuse("the id of one of two lines went");
            } else if (seen.files.keys()).any(|path| is_back_unread(path, id, seen, ledger)) {
                excuse(BACK_UNREAD);
            } else if (seen.went_unseen.get(edited_back)).is_some_and(|ids| ids.contains(id)) {
                excuse(edited_back);
            } else if wanted.may_go {
                excuse("a line of an emptied file went after the question");
            } else if ledger.went_unread.contains(id) {
                excuse("a text that Holon did not have went with all files");
            } else if ledger.went_with_its_file(id, seen) {
                excuse(WENT_WITH_ITS_FILE);
            } else if planted_faults::fault!(
                "holon-file-sync::judge-an-id-that-no-file-showed-is-wanted-after-a-new-name",
                ledger.went_with_a_name(id, seen),
                false
            ) {
                excuse(WENT_WITH_A_NAME);
            } else if stands_in_an_unreadable_file(id, seen, ledger) {
                excuse("a line stands only in a file that nobody can read");
            } else if went_with_the_copy_of_its_page(id, seen, ledger) {
                excuse("the id of a page or a line whose file nobody can read went with its page");
            } else if stands_in_a_hanging_file(id, seen, ledger) {
                excuse(IN_A_HANGING_FILE);
            } else if ledger.deleted_and_did_not_move(id) {
                excuse(match ledger.seen_gone_with_its_parent(id) {
                    true => WENT_WITH_ITS_PARENT,
                    false => DELETED_AND_NOT_MOVED,
                });
            } else if pasted_into_a_page_that_went(id, seen, ledger) {
                excuse(PASTED_INTO_A_PAGE_THAT_WENT);
            } else if ledger.cut_beside_copy.contains(id) {
                excuse(CUT_BESIDE_ITS_COPY);
            } else if ledger.went_for_a_copy(id) {
                excuse(REPLACED_BY_COPY);
            } else if ledger.went_in_the_copy(id) {
                excuse(DELETED_IN_THE_COPY);
            } else if planted_faults::fault!(
                "holon-file-sync::judge-an-id-in-a-copy-of-a-start-is-lost",
                stands_in_a_copy_of_a_start(id, seen),
                false
            ) {
                excuse(IN_A_COPY_OF_A_START);
            } else {
                broken.push((5, format!("the id {id} is gone, wanted at {:?}", wanted.at)));
            }
        }
        let Some(page) = page_of(id) else { continue };
        if ledger.lost_moves.get(id).is_some_and(|of| of == page) && !wanted.at.contains(page) {
            excuse(LOST_MOVE);
        }
        if (ledger.lost_new_moves.get(id)).is_some_and(|of| of.contains(page))
            && !wanted.at.contains(page)
        {
            excuse(LOST_NEW_MOVE);
        }
        if ledger.hidden.get(id) != seen.hidden.get(id) {
            if back_without_its_value(id, page, seen, ledger) && life_told(id, page, seen) {
                excuse(BACK_WITHOUT_ITS_VALUE);
                continue;
            }
            if back_without_its_value(id, page, seen, ledger) && ledger.came_back.contains(page) {
                excuse(
                    "a file makes a page again that the user deleted in Holon, without its hidden values",
                );
                continue;
            }
            if moved_after_its_page_came_back(id, seen, ledger) {
                excuse(MOVED_AFTER_ITS_PAGE_CAME_BACK);
                continue;
            }
            if value_went_with_the_original(id, seen, ledger) {
                excuse(VALUE_WENT_WITH_THE_ORIGINAL);
                continue;
            }
            let [was, is] = [ledger.hidden.get(id), seen.hidden.get(id)];
            broken.push((
                5,
                format!("the hidden value of {id} was {was:?} and is {is:?}"),
            ));
        }
    }

    for (page, lines) in &seen.store {
        let mut back: Vec<(Option<&str>, &str)> = Vec::new();
        let words: Vec<_> = lines.iter().map(|l| (l, word_list(&l.text))).collect();
        for (line, words) in &words {
            let names = line.id.iter().chain(words).map(String::as_str);
            back.extend(names.map(|name| (line.id.as_deref(), name)));
        }
        back.push((None, page));
        for (line, name) in back {
            let Some(token) = ledger.tokens.get(name).filter(|t| t.at.is_empty()) else {
                continue;
            };
            if token.may_return {
                excuse("a deletion that only the lost store had came back");
            } else if token.lost
                && planted_faults::fault!(
                    "holon-file-sync::the-judge-permits-that-a-deleted-line-is-back-after-a-lost-store",
                    token.gone_by.is_none(),
                    true
                )
            {
                excuse(LOST_AND_BACK);
            } else if ledger.older_records && ledger.taken.contains(page) {
                excuse("the lost records alone knew that the deleted file was written");
            } else if token.gone_in_a_file() && written_over(page, seen, ledger) {
                excuse("a page stays that Holon wrote over the file that replaced it, with a copy");
            } else if token.gone_in_a_file()
                && ledger.over_its_line.contains(page)
                && !excuse_out!("holon-file-sync::judge-a-page-over-the-old-file-of-its-line-needs-a-notice")
            {
                excuse(OVER_ITS_LINE);
            } else if is_word(name) && line.is_some_and(|id| both_kept.contains(id)) {
                excuse(WORDS_KEPT);
            } else if is_word(name) && line.is_some_and(|id| old_word_in_a_copy.contains(id)) {
                excuse(OLD_WORD_IN_A_COPY);
            } else if is_word(name)
                && !token.gone_in_a_file()
                && line.is_some_and(|id| undone.contains(id))
            {
                excuse(UNDONE_WORD);
            } else if !token.gone_in_a_file() && lost_record_told(name, line, ledger, &copies) {
                excuse(LOST_RECORD_TOLD);
            } else if line.is_some_and(|id| older_page_has_it(id, page, ledger)) {
                excuse(OLDER_PAGE_HAS_IT);
            } else if token.gone_in_a_file() && ledger.went_unread.contains(name) {
                excuse("a deletion that Holon did not have went with all files");
            } else if token.gone_in_a_file()
                && seen.all_went.contains_key(page)
                && told_gone_together(page, seen) == 1
            {
                excuse("a file went shortly before the last one, and its page stays");
            } else if line.is_none()
                && planted_faults::fault!(
                    "holon-file-sync::judge-a-line-that-became-a-page-owes-a-notice-when-its-file-goes",
                    ledger.moved_then_deleted.get(name) == Some(&MovedThenDeleted::WithItsFile),
                    false
                )
            {
                match put_backs(name, seen) {
                    0 => excuse(MOVED_OFF_A_DELETED_FILE),
                    1 => excuse(DELETED_BEFORE_THE_NEW_FILE),
                    n => broken.push((6, format!("{n} notices put the page {name} back"))),
                }
            } else if moved_while_deleted(line, ledger) {
                excuse("a line that one side deleted and the other one moved");
            } else if question_waits_for_an_unread_file(page, seen, ledger) {
                excuse(QUESTION_WAITS);
            } else if replaced_page_waits_for_an_unread_file(page, seen, ledger) {
                excuse(REPLACED_WAITS);
            } else if told_what_can_be_its_file(page, seen, ledger) {
                excuse(CAN_BE_ITS_FILE);
            } else if page_waits_for_an_unread_file(page, seen, ledger) {
                excuse(PAGE_WAITS_UNREAD);
            } else if refused_beside_an_unread_file(page, seen, ledger) {
                excuse("a deletion waits in a file that is refused beside an unreadable one");
            } else if cannot_know_its_file(page, seen, ledger) {
                excuse("a page stays while nobody can read the file at its path");
            } else if line.is_some_and(|id| older_file_decides(name, id, page, seen, ledger)) {
                excuse(COPY_STANDS);
            } else if token.gone_in_a_file()
                && ledger.came_off.contains(page)
                && line.is_some_and(|id| a_told_copy_lacks(name, id, page, seen))
            {
                excuse(OLDER_TEXT_CAME_OFF);
            } else if line
                .is_some_and(|id| ledger.taken_along.contains(&(id.into(), page.clone())))
            {
                excuse(TAKEN_ALONG);
            } else if ledger.gone_after_exchange.contains(page) && !told_at(page, seen) {
                excuse(GONE_AFTER_EXCHANGE);
            } else if planted_faults::fault!(
                "holon-file-sync::judge-a-word-that-was-read-in-an-old-file-needs-a-notice",
                is_word(name)
                    && token.gone_in_a_file()
                    && !told_at(page, seen)
                    && ledger.read_in_old_files.contains(name)
                    && (seen.files.values())
                        .any(|f| matches!(&f.page, Some((Some(p), _)) if p == page)
                            && words_in(&f.text).contains(name)),
                false
            ) {
                excuse(READ_IN_AN_OLD_FILE);
            } else if planted_faults::fault!(
                "holon-file-sync::judge-a-word-that-landed-stands-after-an-old-paste-only-with-a-notice",
                line.is_some_and(|id| ledger.landed_words.get(name).is_some_and(|of| of == id)),
                false
            ) {
                excuse(LANDED_STANDS);
            } else if planted_faults::fault!(
                "holon-file-sync::judge-what-a-late-write-brought-comes-back-only-with-a-notice",
                ledger.late_write_back.contains(name),
                false
            ) {
                excuse(LATE_WRITE_BACK);
            } else if planted_faults::fault!(
                "holon-file-sync::judge-a-told-copy-says-nothing-of-the-title-of-a-new-page",
                token.gone_in_a_file()
                    && line.is_some_and(|id| {
                        (seen.store.get(page).into_iter().flatten())
                            .any(|l| l.id.as_deref() == Some(id) && l.text.contains("[[block:"))
                            && a_told_copy_lacks(name, id, page, seen)
                    }),
                false
            ) {
                excuse(TITLE_BESIDE_A_COPY);
            } else if line.is_some_and(|id| {
                (ledger.older_by_switch.get(id)).is_some_and(|[old, _]| {
                    is_word(name)
                        && !word_list(old).iter().any(|w| w == name)
                        && stands_over_a_switch(id, old, seen, ledger).is_some()
                })
            }) {
                excuse(STORE_OVER_A_SWITCH);
            } else if token.gone_in_a_file()
                && planted_faults::fault!(
                    "holon-file-sync::judge-a-page-that-was-told-as-replaced-needs-one-more-notice",
                    replaced_was_told(name, page, seen, ledger),
                    false
                )
            {
                excuse(REPLACED_WAS_TOLD);
            } else if !told_at(page, seen) {
                broken.push((6, format!("{name} came back on {page} without a notice")));
            }
        }
    }

    for id in (ledger.moved_then_deleted.iter())
        .filter(|(_, how)| **how != MovedThenDeleted::BesideTheNewFile)
        .map(|(id, _)| id)
    {
        let mut lines = seen.store.values().flatten();
        if !seen.store.contains_key(id) && !lines.any(|l| l.id.as_ref() == Some(id)) {
            broken.push((1, format!("{id} is gone, moved by Holon and deleted in its old file")));
        }
    }
    for (id, _) in (ledger.moved_then_deleted.iter())
        .filter(|(_, how)| **how == MovedThenDeleted::BesideItsOwnFile)
    {
        match put_backs(id, seen) {
            0 => excuse(PAGE_DELETED_IN_THE_OLD_FILE),
            1 => excuse(PAGE_DELETED_THERE_AND_TOLD),
            n => broken.push((6, format!("{n} notices put the page {id} back"))),
        }
    }
    for (page, title) in old_titles(seen) {
        if has_the_name_of_a_copy(&page, &title, seen, ledger) {
            excuse(NAME_OF_A_COPY);
        }
    }

    for line in seen.store.values().flatten() {
        let Some(id) = &line.id else { continue };
        match (ledger.moved_then_deleted.get(id), put_backs(id, seen)) {
            (None | Some(MovedThenDeleted::BesideItsOwnFile), _) => {}
            (Some(MovedThenDeleted::Alone | MovedThenDeleted::WithItsFile), 1) => {
                excuse(DELETED_BEFORE_THE_NEW_FILE)
            }
            (Some(MovedThenDeleted::Alone), 0) if deleted_behind_a_placeholder(id, seen) => {
                excuse(DELETED_BEHIND_A_PLACEHOLDER);
            }
            (Some(MovedThenDeleted::WithItsFile), 0) => excuse(MOVED_OFF_A_DELETED_FILE),
            (Some(MovedThenDeleted::BesideTheNewFile), 0) => excuse(DELETED_BESIDE_THE_NEW_FILE),
            (Some(MovedThenDeleted::BesideTheNewFile), 1) => excuse(DELETED_BESIDE_AND_TOLD),
            (Some(how), n) => broken.push((
                6,
                format!("{n} notices put {id} back, deleted in its old file: {how:?}"),
            )),
        }
        if let Some(title) = ledger.title_of_line(id) {
            let in_its_file = |f: &VaultFile| {
                let of_it = (f.page.as_ref()).is_some_and(|(page, _)| page.as_ref() == Some(id));
                of_it && f.title.as_ref() == Some(title)
            };
            if line.text.contains(title.as_str()) {
                excuse(TITLE_IN_ITS_LINE);
            } else if !seen.files.values().any(in_its_file)
                && !seen.kept.values().any(|text| text.contains(title.as_str()))
                && !format!("{:?}", seen.notices).contains(title.as_str())
            {
                broken.push((1, format!("the title {title} of the line {id} is lost")));
            }
        }
    }

    for (page, lines) in &ledger.off_at_start {
        // A file from before Holon gave it an id is known by its words.
        let words: BTreeSet<_> = lines.iter().flat_map(|l| word_list(&l.text)).collect();
        let named = told_copies(seen).any(|text| {
            text.contains(page.as_str()) || !words.is_empty() && words.is_subset(&words_in(text))
        });
        if !seen.store.contains_key(page) && !named {
            broken.push((
                GONE_AT_START,
                format!("{page} went at a start without a word"),
            ));
        }
    }

    for page in seen
        .going
        .iter()
        .filter(|page| seen.store.contains_key(*page))
    {
        if !is_told_as_going(page, seen) {
            broken.push((
                2,
                format!("{page} cannot leave the store, and nobody is told"),
            ));
        } else if cannot_go(page, seen, ledger) {
            excuse(CANNOT_GO);
        }
    }

    for (id, page) in &ledger.moved_off_older_page {
        if undone_by_an_older_store_untold(id, page, seen, ledger) {
            broken.push((6, format!("{id} is back on {page} after a stop without a notice")));
        }
    }

    unheld_values(seen, &mut broken);
    for notice in &seen.notices {
        if goes_when_the_file_is_read(notice, seen, ledger) {
            excuse("a page goes beside its file that is back and that nobody can read");
            continue;
        }
        let of_a_stop = matches!((&notice.about, &notice.what), (About::Line(line), What::PutBack)
            if back_after_a_stop(line.id(), seen, ledger));
        let one_text = tells_of_one_text(notice, ledger) && !of_a_stop;
        let came_with_its_file = matches!((&notice.about, &notice.what), (About::Line(line), What::PutBack)
            if back_with_its_file(line.id(), seen, ledger));
        if one_text && came_with_its_file {
            excuse(BACK_WITH_ITS_FILE);
            continue;
        }
        if one_text {
            broken.push((
                7,
                format!("{notice:?}, but one text stands: {:?}", seen.store),
            ));
            continue;
        }
        if placeholder_at_a_path(notice, seen) {
            excuse(PLACEHOLDER_AT_PATH);
        }
        if has_a_reason(notice, seen, ledger) {
            continue;
        }
        if kept_for_an_old_window(notice, seen, ledger) {
            excuse(OLD_WINDOW_KEPT);
            continue;
        }
        if a_refused_copy_got_the_line(notice, seen, ledger) {
            excuse(INTO_A_REFUSED_COPY);
            continue;
        }
        if tells_of_an_undone_move(notice, ledger) {
            excuse(MOVE_UNDONE);
            continue;
        }
        if beside_the_one_made_for_it(notice, seen, ledger)
            && !excuse_out!("holon-file-sync::judge-a-file-beside-the-one-made-for-it-has-no-reason")
        {
            excuse(MADE_BESIDE_AN_UNREAD_FILE);
            continue;
        }
        if tells_of_a_move_that_an_older_store_undid(notice, seen, ledger) {
            excuse(OLDER_STORE_UNDID_A_MOVE);
            continue;
        }
        if nobody_can_read_one_that_is_left(notice, seen, ledger)
            && !excuse_out!("holon-file-sync::judge-an-unread-file-is-a-known-one-that-is-left")
        {
            excuse(NONE_LEFT_TO_READ);
            continue;
        }
        if named_at_a_start(notice, ledger) {
            excuse("an earlier start named the copy of the page");
        } else if is_copy_of_older_records(notice, seen, ledger) {
            excuse(match &notice.what {
                What::KeptCopy { at, .. } if ledger.copies_of_older_records.contains(at.as_str()) => {
                    "a needless copy of an earlier start stands"
                }
                _ if ledger.older_records => "a needless copy after the last records were lost",
                _ => COPY_AT_A_START,
            });
        } else if is_slot_of_lost_records(notice, seen) {
            excuse("a text waits in a slot whose row is lost");
        } else {
            broken.push((7, format!("a needless notice {notice:?}")));
        }
        if let (About::Page(page), What::Refused(Cause::PathTaken { by })) =
            (&notice.about, &notice.what)
            && new_file_at_path(page.id(), by.id(), seen)
        {
            excuse("a new file has the path of a page before its text has the page id");
        }
    }
    for page in ledger
        .stands_again
        .iter()
        .filter(|p| seen.store.contains_key(*p))
    {
        let of_page = |n: &&Notice| {
            n.what == What::PutBack && matches!(&n.about, About::Line(l) if l.id() == page)
        };
        match seen.notices.iter().filter(of_page).count() {
            1 => excuse("Holon wrote a page over the file of another one, and one notice tells it"),
            0 if told_of_an_unread_slot(page, seen, ledger) => excuse(
                "Holon wrote a page over a file that nobody can read, and one notice tells it",
            ),
            told => broken.push((6, format!("{told} notices tell that {page} stands again"))),
        }
    }
    for (page, (times, beside)) in &ledger.went_beside {
        let deleted = ledger.tokens.get(page).is_some_and(Token::gone_in_a_file);
        let in_slot = (beside.iter()).find_map(|b| ledger.unread_slots.get(b));
        if beside.is_disjoint(&ledger.unreadable) && in_slot.is_none()
            || seen.store.contains_key(page)
            || !deleted
            || ledger.holon_changed(page)
        {
            continue;
        }
        if in_slot.is_some_and(|of| !told_of_an_unread_slot(of, seen, ledger)) {
            broken.push((
                TOLD_ONCE,
                format!("nobody is told of the unread slot {beside:?}"),
            ));
        }
        match copies_of_page(page, seen) {
            n if (1..=*times).contains(&n) => {
                excuse("a page went beside a file that nobody can read, and a kept copy tells it");
            }
            n => broken.push((
                1,
                format!("{page} went beside {beside:?}, which nobody can read, with {n} copies"),
            )),
        }
    }
    for path in &seen.never_listed {
        if in_a_closed_folder(path, seen) {
            excuse("a conflict file in a closed folder that no listing showed");
        } else {
            broken.push((
                TOLD_ONCE,
                format!("nobody is told that {path} was not seen"),
            ));
        }
    }
    broken.extend((not_told_once(seen, ledger).into_iter()).map(|why| (TOLD_ONCE, why)));
    if seen.jobs > MOST_JOBS {
        if seen.one_job_each {
            excuse(MANY_FILES);
        } else {
            broken.push((9, format!("{} jobs in the last 180 s", seen.jobs)));
        }
    }
    broken
}

/// The jobs between two rests. A step changes a file and its page, and each
/// other file can hold its lines: a take-in, a write, a take-in of a slot and
/// one more try for each. A page that waits is tried once a minute.
#[derive(Debug, Clone, Copy, Default)]
pub struct WayToRest {
    pub steps: usize,
    pub files: usize,
    pub minutes: usize,
    pub jobs: usize,
}

impl WayToRest {
    pub fn bound(&self) -> usize {
        4 * (self.steps + 1) * (self.files + 1) + self.minutes * self.files
    }

    /// The count with the highest number is the largest share.
    pub fn share(&self) -> String {
        let tenths = (10 * self.jobs).div_ceil(self.bound());
        format!("the jobs to a rest are at most {:03} % of their bound", 10 * tenths)
    }

    pub fn too_long(&self) -> Option<(u8, String)> {
        (self.jobs > self.bound())
            .then(|| (9, format!("too many jobs to a rest, at most {}: {self:?}", self.bound())))
    }
}

pub const READ_ONLY: &str = "the disk refuses each change of a file, and one notice tells it";

/// The file cannot get the text of its page, and exactly one notice says so.
pub fn told_read_only(path: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let tells = |n: &&Notice| {
        matches!((&n.about, &n.what), (About::File(f), What::Refused(Cause::DiskRefuses(_))) if f.as_str() == path)
    };
    ledger.refuses(path) && seen.notices.iter().filter(tells).count() == 1
}

pub const BAD_TEXT: &str = "the format cannot write a line of a page, and one notice names it";

/// A line of the page of this file that the format cannot write.
fn bad_line<'s>(path: &str, seen: &'s Seen) -> Option<&'s String> {
    let page = seen.files.get(path)?.page.as_ref()?.0.as_ref()?;
    let bad = |line: &&Line| crate::world::format::is_bad(&line.text);
    seen.store.get(page)?.iter().find(bad)?.id.as_ref()
}

/// The file cannot get the text of its page, and exactly one notice says so.
pub fn told_bad_text(path: &str, seen: &Seen) -> bool {
    let tells = |n: &&Notice| {
        matches!((&n.about, &n.what), (About::File(f), What::Refused(Cause::CannotWrite(_))) if f.as_str() == path)
    };
    bad_line(path, seen).is_some() && seen.notices.iter().filter(tells).count() == 1
}
