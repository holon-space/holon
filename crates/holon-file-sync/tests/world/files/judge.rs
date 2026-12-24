//! The nine rules for a vault at rest, from what a person can see and what the
//! persons did. Nothing here reads a state of the core.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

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
use super::super::format::hidden;
use super::super::format::is_block_text;
use super::super::format::is_org;
use super::super::format::read_outline;
use super::super::oracle::word_list;
use super::super::oracle::words_in;
use super::ledger::Ledger;
use super::ledger::Line;
use super::ledger::News;
use super::ledger::PlacedBlock;
use super::ledger::Texts;
use super::ledger::Token;
use super::ledger::View;
use super::names;
use super::ledger::blocks_of;
use super::ledger::file_name;
use super::ledger::is_word;
use super::ledger::old_titles;

/// More jobs than this in the last 180 s are a circle.
pub const MOST_JOBS: usize = 4;

pub const MANY_FILES: &str = "the slow listing gives each of many files one job";

/// The slow listing looks at each file whose page cannot go, so many files give
/// many jobs. A circle does one of them again.
pub fn one_job_each<T: Ord>(jobs: &[T]) -> bool {
    jobs.len() == jobs.iter().collect::<BTreeSet<_>>().len()
}

#[derive(Debug, Clone)]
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
    /// The value that no file shows, of each line and page of the store.
    pub hidden: BTreeMap<String, String>,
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
    /// The pages that a job of Holon took out of the store, also when they
    /// live again.
    pub let_go: BTreeSet<String>,
    /// The pages whose saved row says that a person took their file away and
    /// that they still have to leave the store.
    pub going: BTreeSet<String>,
    /// The texts that Holon took off the path of a live page into a kept copy,
    /// each the last text of a page that the user deleted in Holon.
    pub unwanted: BTreeSet<String>,
    /// The texts that stand in the slots.
    pub slots: BTreeSet<String>,
    /// The lines of the store that a person took out of the file.
    pub cut: BTreeSet<String>,
    /// The same with a word that was typed in Holon, for which the line stays.
    pub cut_beside_typed_words: BTreeSet<String>,
    /// The files that changed, and no event told Holon yet.
    pub untold: BTreeSet<String>,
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

/// WHOLEWORD1987: without a merge both texts are kept.
pub const WORDS_KEPT: &str = "a word that one side took stands in the text of the other side, and a kept copy tells the two texts";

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

/// The row of a slot goes when its file went.
pub const SLOT_ROW: u8 = 12;

/// A page that went at a start because its file was gone is in a kept copy that
/// a notice names.
pub const GONE_AT_START: u8 = 12;

/// How a red begins about a page that has no file because the path of its name
/// is the one of another page, and nobody is told (PATHTAKEN1987).
pub const PATH_TAKEN: &str = "its path is taken: ";

/// The count of the pages whose name from a person went, with its notice.
pub const NAME_CANNOT_STAY: &str =
    "the name that a person gave a file cannot stay, and one notice tells it";

/// The path that the name of the page gives, when the file of another page
/// stands there.
fn taken_path(page: &str, seen: &Seen) -> Option<String> {
    let [name, _] = seen.titles.get(page)?;
    let path = format!("{}.outline", name.split(' ').next().unwrap());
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

pub const PATH_NOT_READ: &str =
    "nobody can read the file at the path of a page, and one notice tells it";

pub const CANNOT_GO: &str = "a page cannot leave the store, and a notice tells it";

pub type Broken = Vec<(u8, String)>;
pub type Excused = BTreeMap<&'static str, u64>;

/// A value that no file shows has a notice as long as it stands.
pub fn tells_a_hidden_value(notice: &Notice, seen: &Seen) -> bool {
    matches!(&notice.what, What::NotInFormat(lost) if lost
        .iter()
        .all(|l| l.field == hidden() && seen.hidden.contains_key(l.block.id())))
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
            || (ledger.hung_reads.iter()).any(|path| told_hanging(path, seen, ledger)))
}

/// The page of the copy lives again, or a later start tells of the copy itself.
pub fn named_at_a_start(notice: &Notice, ledger: &Ledger) -> bool {
    matches!(&notice.what, What::KeptCopy { at, .. } if ledger.gone_copies.contains(at.as_str()))
}

pub fn is_copy_of_older_records(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    matches!(&notice.what, What::KeptCopy { at, .. }
        if ledger.copies_of_older_records.contains(at.as_str())
            || (seen.kept.get(at.as_str())).is_some_and(|text| ledger.copy_of_older_records(text)))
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

pub const WENT_INTO_A_DELETED_PAGE: &str =
    "the id of a line that a person put into the file of a deleted page went with the page";

/// MOVEDINTODELETED1987: one kept copy with a notice has the words of the line.
fn went_into_a_deleted_page(id: &str, seen: &Seen, ledger: &Ledger) -> bool {
    ledger.tokens[id].at.iter().all(|page| {
        let has_words = |line: &Line| {
            let shows = |copy: &&String| copy.lines().any(|l| l.contains(&line.text));
            told_copies(seen).filter(shows).count() == 1
        };
        !seen.store.contains_key(page)
            && ledger.holon_deleted(page)
            && ledger.left_in_file(page, id).is_some_and(has_words)
    })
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
fn told_no_name(notice: &Notice, page: &str, home: &str) -> bool {
    matches!(&notice.what, What::Refused(Cause::DiskRefuses(_)))
        && match &notice.about {
            About::Page(p) => p.id() == page,
            About::File(file) => {
                file.as_str() == home || home.is_empty() && names::takes_no_disk(stem(file.as_str()))
            }
            _ => false,
        }
}

/// Another file has the name that this one is to get, and the user is told.
pub fn waits_for_its_name(home: &str, seen: &Seen) -> bool {
    seen.notices.iter().any(
        |n| matches!((&n.about, &n.what), (About::File(f), What::Refused(Cause::PathTaken { .. })) if f.as_str() == home),
    )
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

/// OLDCOPY1987 (b): the only file that is left of the page was a refused copy.
/// Its word stands, and a told copy has the line without it.
pub fn older_file_decides(
    name: &str,
    line: &str,
    page: &str,
    seen: &Seen,
    ledger: &Ledger,
) -> bool {
    let without = |text: &String| {
        read_outline(text).is_ok_and(|outline| {
            outline.page.as_deref() == Some(page)
                && (outline.lines.iter())
                    .any(|l| l.id.as_deref() == Some(line) && !word_list(&l.text).contains(&name.to_string()))
        })
    };
    is_word(name)
        && (ledger.only_a_copy.contains(page)
            || ledger.taken.contains(page) && !ledger.decided.is_empty())
        && told_copies(seen).any(without)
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
            let mut gone = wanted.iter().filter(|b| !is.contains(b));
            if is.iter().all(|b| wanted.contains(b)) && is.len() < wanted.len() && gone.all(told) {
                excuse("a block that is no headline is only in a kept copy");
            } else if is.len() == wanted.len() && is.iter().zip(wanted).all(gives_way) {
                excuse("a pasted block lacks a word of its line, and is in a kept copy");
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

/// Every place where a person finds a typed word.
fn words_to_find(seen: &Seen) -> BTreeSet<String> {
    let store = seen
        .store
        .values()
        .flatten()
        .flat_map(|l| word_list(&l.text));
    let files = seen.files.values().flat_map(|f| words_in(&f.text));
    let kept = told_copies(seen).flat_map(|text| words_in(text));
    store.chain(files).chain(kept).collect()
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
pub const DELETED_COPY: &str = "a told copy with the last text of a page that the user deleted";
pub const BELOW_A_TYPED_WORD: &str =
    "a deleted line stays below one with a typed word, and is told";
const NAMES: Same = Same::But("which name of two sides the file has");
const LEFT_A_LINE: Same =
    Same::But("in one order a page left a line before Holon knew of its paste");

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

/// A person deleted a line with the one above it, which stays in both orders
/// for a word typed in Holon. The line below may go, or stay with a notice
/// (CHILDSTAYS1987).
fn stays_below_a_typed_word(word: &str, seen: &Seen, other: &Seen) -> bool {
    let told = |id: &String, page: &str| {
        seen.notices.iter().any(|n| match (&n.about, &n.what) {
            (About::Line(of), What::LinesStay(lines)) => {
                of.id() == page && lines.iter().any(|line| line.id() == id)
            }
            _ => false,
        })
    };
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
    let told = [a, b].iter().any(|seen| {
        let other = |n: &&Notice| !tells_a_hidden_value(n, seen);
        seen.notices.iter().any(|n| other(&n))
    });
    let (x, y) = (end_of(a), end_of(b));
    let differ = || Err(format!("8: two orders of the looks end in {x:?} and {y:?}"));
    if x.words != y.words {
        let more = [(a, b, &x, &y), (b, a, &y, &x)];
        let each = |may: &dyn Fn(&str, &Seen, &Seen) -> bool| {
            more.iter().all(|(seen, other, more, less)| {
                (more.words.difference(&less.words)).all(|word| may(word, seen, other))
            })
        };
        let unwanted = |word: &str, seen: &Seen, _: &Seen| {
            told_copies(seen).any(|t| seen.unwanted.contains(t) && words_in(t).contains(word))
        };
        return if each(&unwanted) {
            Ok(Same::But(DELETED_COPY))
        } else if each(&stays_below_a_typed_word) {
            Ok(Same::But(BELOW_A_TYPED_WORD))
        } else {
            differ()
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
    let files = |end: &End| -> Vec<_> {
        (end.homes.iter())
            .map(|(page, at)| {
                let paths = (!left.contains(page)).then(|| at.clone());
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
            _ if x.homes != y.homes => LEFT_A_LINE,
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
fn told_unreadable(path: &str, seen: &Seen, ledger: &Ledger) -> bool {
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
        let notices: Vec<_> = notices.map(|n| &n.what).collect();
        let two_facts = seen.placeholders.contains(path) && is_two_facts(&notices);
        let once = two_facts || matches!(notices[..], [what] if is(what));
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

/// A read of the file never ends, and the user is told so.
pub fn told_hanging(path: &str, seen: &Seen, ledger: &Ledger) -> bool {
    ledger.hung_reads.contains(path) && told_that_a_call_hangs(path, seen, ledger)
}

fn told_that_a_call_hangs(path: &str, seen: &Seen, ledger: &Ledger) -> bool {
    seen.notices.iter().any(|n| {
        matches!(&n.about, About::File(f) if f.as_str() == path) && a_call_hangs(n, ledger)
    })
}

/// The page or the line stands in a file whose read hangs. A line that Holon
/// knew there is no such line while it has the page.
pub fn stands_in_a_hanging_file(id: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let has = |lines: &[Line]| lines.iter().any(|l| l.id.as_deref() == Some(id));
    seen.files.iter().any(|(path, file)| {
        let Some((Some(page), lines)) = &file.page else {
            return false;
        };
        let knew = seen.store.contains_key(page) && file_had(page, id, seen);
        (page == id || has(lines) && !knew) && told_hanging(path, seen, ledger)
    })
}

/// The text that Holon knows of the file of the page has the line.
fn file_had(page: &str, id: &str, seen: &Seen) -> bool {
    seen.known_of_page.get(page).is_some_and(|text| {
        let outline = read_outline(text).expect("a text that Holon knows");
        outline.lines.iter().any(|l| l.id.as_deref() == Some(id))
    })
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

/// A person deleted the page in Holon, which cannot ask its file.
pub fn shows_a_page_that_went(path: &str, page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    ledger.tokens.get(page).is_some_and(|t| t.at.is_empty()) && told_unreadable(path, seen, ledger)
}

/// A call that never ends keeps the write of its own file, and of no other one.
pub fn a_call_hangs(notice: &Notice, ledger: &Ledger) -> bool {
    let of = |hung: &Option<String>| match (hung, &notice.about) {
        (Some(path), About::File(file)) => path == file.as_str(),
        _ => true,
    };
    let hangs = |why: &Reason| why.0.ends_with(" hangs");
    let told = match (&notice.about, &notice.what) {
        (_, What::WriteWaits(why)) | (About::Vault, What::CannotRead(why)) => hangs(why),
        _ => false,
    };
    told && ledger.hung.iter().any(of)
}

/// A call ended with this failure, and Holon has not rested since: at a rest it
/// has tried again.
pub fn a_call_failed(notice: &Notice, ledger: &Ledger) -> bool {
    let (file, why) = match (&notice.about, &notice.what) {
        (About::File(file), What::WriteWaits(why)) => (Some(file.as_str()), why),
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
    let against =
        ledger.tokens[id].at.is_empty() && (ledger.contested_now(id) || ledger.contested_now(page));
    !seen.hidden.contains_key(id) && (against || ledger.came_back.contains(id))
}

/// The value went with the original of a copied line. The note of the page of
/// the copy does not tell that.
pub fn value_went_with_the_original(id: &str, seen: &Seen, ledger: &Ledger) -> bool {
    !seen.hidden.contains_key(id) && ledger.original_went_in_holon(id) && life_told(id, id, seen)
}

/// The note of a page that came back tells about its lines too.
pub fn life_told(id: &str, page: &str, seen: &Seen) -> bool {
    seen.notices.iter().any(|n| {
        n.what == What::Overruled(Overruled::Life)
            && matches!(&n.about, About::Line(l) if [id, page].contains(&l.id()))
    })
}

pub const BESIDE_A_LOST_ID: &str =
    "a copy stays refused beside the file of its page that lost its id";

/// A notice about two files is right only when the last texts that Holon knows
/// of both name one page. A text without an id names the page whose file it is.
pub fn read_both(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    named_by_both(notice, seen)
        || beside_a_lost_id(notice, seen, ledger)
        || beside_a_placeholder(notice, seen)
}

pub const NEWER_TITLE: &str =
    "a title of Holon is newer than the name that Holon had taken in from a person";
pub const BESIDE_A_PLACEHOLDER: &str = "a copy is told beside a file that became a placeholder";
pub const TWO_FACTS: &str = "a placeholder whose path is taken has two notices";

/// TWOFACTSTWONOTICES1987: each of the two has its own remedy.
pub fn two_facts(path: &str, seen: &Seen) -> bool {
    let about = |n: &&Notice| matches!(&n.about, About::File(f) if f.as_str() == path);
    let told = Vec::from_iter(seen.notices.iter().filter(about).map(|n| &n.what));
    seen.placeholders.contains(path) && is_two_facts(&told)
}

fn is_two_facts(told: &[&What]) -> bool {
    let taken = |what: &What| matches!(what, What::Refused(Cause::PathTaken { .. }));
    matches!(told, [a, b] if (**a == What::NotOnThisDisk && taken(b))
        || (taken(a) && **b == What::NotOnThisDisk))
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

/// Whether the persons gave a reason for this notice.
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
        _ if tells_a_hidden_value(notice, seen) => true,
        _ if told_beside_a_file_that_came_off(notice, seen, ledger) => true,
        _ if told_before_the_event(notice, seen, ledger) => true,
        _ if beside_the_written_file(notice, seen, ledger) => true,
        (About::Line(line), What::Overruled(Overruled::Life))
            if [&ledger.came_back, &ledger.came_back_before]
                .iter()
                .any(|back| back.contains(line.id())) =>
        {
            true
        }
        (About::Line(page), What::OldTitle(title)) => ledger.title_can_go(page.id(), title),
        (About::Line(line), What::Overruled(Overruled::Place))
            if ledger.pasted_below_itself.contains(line.id()) =>
        {
            true
        }
        (About::Line(line), What::Overruled(Overruled::OldText))
            if ledger.old_texts.contains(line.id()) =>
        {
            true
        }
        (About::Line(line), What::PutBack | What::Overruled(_)) => ledger.contested(line.id()),
        // The file still shows them, so only the text in the slot lacks them.
        (About::Line(page), What::LinesStay(lines)) => {
            let here = seen.store.get(page.id()).map_or(&[][..], Vec::as_slice);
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
        ) => ledger.copies.contains(file.as_str()) || told_unreadable(home.as_str(), seen, ledger),
        (About::Page(page), What::Refused(Cause::DiskRefuses(_)))
            if (seen.titles.get(page.id())).is_some_and(|[t, _]| names::takes_no_disk(t)) =>
        {
            true
        }
        (About::File(file), What::Refused(Cause::DiskRefuses(_)))
            if names::takes_no_disk(stem(file.as_str()))
                || (seen.files.get(file.as_str()))
                    .and_then(|f| f.page.as_ref()?.0.as_ref())
                    .and_then(|page| seen.titles.get(page))
                    .is_some_and(|[title, _]| names::takes_no_disk(title)) =>
        {
            true
        }
        (About::Page(page), What::Refused(Cause::PathTaken { .. } | Cause::NoPath(_))) => {
            taken_path(page.id(), seen).is_some()
                || matches!(&notice.what, What::Refused(Cause::PathTaken { by })
                    if new_file_at_path(page.id(), by.id(), seen)
                        || waits_behind_an_unread_file(page.id(), by.id(), seen, ledger))
        }
        (_, What::KeptCopy { at, .. }) => seen.kept.get(at.as_str()).is_some_and(|text| {
            contested(text)
                || ledger.off_with_another_page.contains_key(text)
                || kept_beside_an_older_file(text, &notice.about, seen, ledger)
                || ledger
                    .gone_beside_unreadable
                    .iter()
                    .any(|page| text.contains(page.as_str()))
        }),
        (About::Page(page), What::NoFile(WhyNoFile::Replaced { .. })) => {
            ledger.taken.contains(page.id()) || stands_in_an_unread_file(page.id(), seen, ledger)
        }
        (About::Page(page), What::NoFile(WhyNoFile::GoneWithNews)) => {
            ledger.taken.contains(page.id()) && ledger.contested(page.id())
                || ledger.holon_changed(page.id())
                    && stands_in_an_unread_file(page.id(), seen, ledger)
        }
        (About::File(file), What::Refused(Cause::PathTaken { .. })) => {
            let page = (seen.files.get(file.as_str())).and_then(|f| f.page.as_ref()?.0.as_ref());
            page.and_then(|page| seen.titles.get(page))
                .is_some_and(|[title, _]| file_name(title) != stem(file.as_str()))
        }
        _ if ledger.vault_gone && without_its_vault(notice) => true,
        (About::File(file), What::CannotRead(_)) => {
            ledger.unreadable.contains(file.as_str())
                || seen.closed.contains(file.as_str())
                || seen.never_listed.contains(file.as_str())
        }
        (About::Page(page), What::CannotRead(_)) => {
            is_about_an_unread_slot(notice, ledger) || look_at_slot_hangs(notice, page.id(), ledger)
        }
        (About::Page(page), What::TextWaitsInSlot(slot)) => ledger
            .unread_slots
            .get(&slot.0)
            .is_some_and(|of| of == page.id()),
        (About::File(file), What::NotOnThisDisk) => seen.placeholders.contains(file.as_str()),
        (About::File(file), What::SyncConflictFile) => seen.conflicts.contains(file.as_str()),
        (About::File(file), What::Refused(Cause::Emptied)) => {
            an_emptied_file_asks(file.as_str(), seen, ledger)
        }
        (About::Page(page), What::NoFile(WhyNoFile::Going { .. })) => {
            cannot_go(page.id(), seen, ledger)
        }
        (_, What::WriteWaits(_)) => a_call_hangs(notice, ledger) || a_call_failed(notice, ledger),
        (About::Vault, What::VaultNotThere) => ledger.vault_gone,
        (About::Vault, What::RecordNotSaved(_)) => a_call_failed(notice, ledger),
        (About::Vault, What::CannotRead(why)) => why.0.ends_with(" hangs") && ledger.hung_listing,
        // Each text is of a page that is gone, and a start came before.
        (_, What::GoneAtStart { copies }) => {
            ledger.started_again
                && copies.iter().any(|at| {
                    seen.kept.get(at.as_str()).is_some_and(|text| {
                        !(seen.store.keys()).any(|page| text.contains(page.as_str()))
                    })
                })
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
        _ if tells_a_hidden_value(n, seen) => false,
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

/// The notice tells that a carried line stays, but no second text of it stands.
fn tells_of_one_text(notice: &Notice, ledger: &Ledger) -> bool {
    match (&notice.about, &notice.what) {
        (About::Line(line), What::PutBack) => ledger.one_text_stands(line.id()),
        (_, What::LinesStay(lines)) => lines.iter().any(|l| ledger.one_text_stands(l.id())),
        _ => false,
    }
}

/// A notice that a person sees at this page or at one of its lines.
fn told_at(page: &str, seen: &Seen) -> bool {
    let lines = &seen.store[page];
    let home = homes(seen).remove(page).unwrap_or_default();
    seen.notices.iter().any(|n| {
        !tells_a_hidden_value(n, seen)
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

/// Else no file would show the line until the answer.
pub const WAITS_FOR_AN_ANSWER: &str =
    "a file still shows a line that Holon moved to a page that waits for an answer";

fn without_lines_that_wait(lines: &[Line], seen: &Seen, ledger: &Ledger) -> Vec<Line> {
    let there: BTreeSet<&String> = (seen.store.iter())
        .filter(|(page, _)| page_waits_for_an_answer(page, seen, ledger))
        .flat_map(|(_, lines)| lines.iter().filter_map(|l| l.id.as_ref()))
        .collect();
    let stays = |l: &&Line| l.id.as_ref().is_none_or(|id| !there.contains(id));
    lines.iter().filter(stays).cloned().collect()
}

/// LOSTMOVE1987: the lost store alone had the move, and no text is lost.
pub const LOST_MOVE: &str = "a move of Holon that only the lost store had is undone";
/// The same when the lost store alone had the line too.
pub const LOST_NEW_MOVE: &str =
    "a line that only the lost store had taken in and moved comes back from its file";

pub const HANGS_BESIDE_ITS_FILE: &str = "a second file of a page hangs, and a notice names it";

pub const ONLY_NEIGHBOURS_MOVED: &str =
    "a line that Holon deleted went, and in the file only its neighbours can have moved";

/// The rules that do not hold, each with its number.
pub fn judge(seen: &Seen, ledger: &Ledger, excused: &mut Excused) -> Broken {
    let mut broken = Broken::new();
    let mut excuse = |name| *excused.entry(name).or_default() += 1;
    let found = words_to_find(seen);
    let homes = homes(seen);
    // Holon asks before it takes the lines of a page away: until the answer
    // they can stand there and where the person put them.
    let asks = |page: &str| {
        page_waits_for_an_answer(page, seen, ledger)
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

    for (token, wanted) in ledger.tokens.iter().filter(|(t, _)| is_word(t)) {
        let stands = count.get(token.as_str()).copied().unwrap_or_default();
        if wanted.may_go && !found.contains(token) {
            excuse("a line of an emptied file went after the question");
        } else if !wanted.at.is_empty()
            && !found.contains(token)
            && ledger.word_beside_a_move(token)
        {
            excuse(ONLY_NEIGHBOURS_MOVED);
        } else if !wanted.at.is_empty() && !found.contains(token) {
            broken.push((1, format!("{token} is lost, wanted at {:?}", wanted.at)));
        }
        if stands > wanted.times() {
            broken.push((4, format!("{token} stands {stands} times in the store")));
        }
    }
    for word in count.keys().filter(|w| !ledger.tokens.contains_key(**w)) {
        broken.push((4, format!("nobody typed {word}")));
    }

    let copies = kept_and_told(seen);
    let mut both_kept: BTreeSet<&str> = BTreeSet::new();
    for line in seen.store.values().flatten() {
        let Some(id) = &line.id else { continue };
        if let Some(Texts {
            base,
            sides: [Some(file), Some(holon)],
        }) = ledger.texts.get(id)
            && file.is_empty() != holon.is_empty()
        {
            let kept = texts_of(id, &copies);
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
                Err(why) => broken.push((1, format!("{id}: {why}"))),
            }
        }
    }

    broken.extend(blocks_elsewhere(seen, ledger, &mut excuse));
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
        match files.as_deref() {
            Some([home]) if ledger.copies.contains(home) => {
                broken.push((2, format!("the copy {home} took {page} from its file")));
            }
            Some([home]) if ledger.unreadable.contains(home) => {
                let file = &seen.files[home];
                let (_, lines) = file.page.as_ref().unwrap();
                let shows = *lines == seen.store[page]
                    && file.title.as_ref() == Some(&seen.titles[page][1]);
                match told_of_the_page(home, seen) {
                    told if told != 1 && !shows => broken.push((
                        2,
                        format!("{home} does not show {page} and cannot be read, {told} notices"),
                    )),
                    _ => excuse("the file of a page cannot be read"),
                }
            }
            Some([home]) if an_emptied_file_asks(home, seen, ledger) => {
                excuse("a file without lines asks");
            }
            Some([home]) => {
                let (_, lines) = seen.files[home].page.as_ref().unwrap();
                if *lines != seen.store[page] && told_hanging(home, seen, ledger) {
                    excuse("the read of a changed file hangs");
                } else if *lines != seen.store[page]
                    && without_lines_that_wait(lines, seen, ledger) == seen.store[page]
                {
                    excuse(WAITS_FOR_AN_ANSWER);
                } else if *lines != seen.store[page]
                    && is_org()
                    && *lines == blocks_first(&seen.store[page])
                {
                    excuse(BLOCKS_FIRST);
                } else if *lines != seen.store[page] {
                    let store = &seen.store[page];
                    broken.push((3, format!("{home} has {lines:?}, {page} has {store:?}")));
                } else if let Some(left) = ledger.left_by_one_side(page)
                    && let Some(why) = not_as_left(left, lines, ledger)
                {
                    broken.push((3, format!("{why}{page} has {lines:?}, wanted {left:?}")));
                }
                let [title, shown] = &seen.titles[page];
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
                if waits {
                    excuse("a file waits for the name of another one");
                }
                let no_name = names::takes_no_disk(title) && file_name(title) != stem(home);
                if no_name {
                    file_can |= ledger.was_called(page, stem(home));
                    let told = seen.notices.iter().filter(|n| told_no_name(n, page, home));
                    let told = told.count();
                    if told != 1 {
                        let why = format!("{told} notices tell that {home} gets no new name");
                        broken.push((NAME, why));
                    }
                    excuse("no file can have the name of a title, and the file keeps its own");
                }
                let two = (ledger.two_names(page)).filter(|_| !name_wins && !no_name);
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
                let hung = seen.notices.iter().any(hangs);
                title_can |= hung && ledger.was_titled(page, title);
                let apart = !both && at_once;
                let other_title =
                    is_org() && file_name(title) != stem(home) && !(waits || no_name);
                let shows = &seen.files[home].title;
                let old_shown = shows.as_ref() != Some(shown);
                if hung && (apart || other_title || old_shown) {
                    excuse(
                        "a file waits for its title while a call of it hangs, and a notice tells it",
                    );
                }
                if !both && (apart && !hung || !(file_can || waits) || !title_can) {
                    broken.push((
                        NAME,
                        format!("{page} has the title {title} and the file {home}"),
                    ));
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
            }
            None if page_waits_for_an_unread_file(page, seen, ledger) => {
                excuse("a page without a file waits for a file that nobody can read");
            }
            None if refused_beside_an_unread_file(page, seen, ledger) => {
                excuse("a file is refused beside a file that nobody can read");
            }
            None if waits_for_a_hanging_write(page, seen, ledger) => excuse(WAITS_FOR_THE_CALL),
            None if first_write_hangs(page, seen, ledger) => excuse(FIRST_WRITE_HANGS),
            None if let Some(path) = taken_path(page, seen) => {
                match seen.notices.iter().filter(|n| told_path_taken(n, page)).count() {
                    1 => excuse("the path of a page is taken, and one notice tells it"),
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
            None if cannot_know_its_file(page, seen, ledger) => excuse(PATH_NOT_READ),
            Some(files) if undecided_beside_a_hanging_write(files, seen, ledger) => {
                excuse(UNDECIDED);
            }
            None if names::takes_no_disk(&seen.titles[page][0])
                && (seen.notices.iter()).any(|n| told_no_name(n, page, "")) =>
            {
                excuse("no file can have the name of a new page, and a notice tells it");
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
                if !seen.store.contains_key(page) && told_hanging(path, seen, ledger) =>
            {
                excuse("the read of a file of no page hangs");
            }
            (Some(page), None)
                if !seen.store.contains_key(page) && an_emptied_file_asks(path, seen, ledger) =>
            {
                excuse(EMPTIED_FILE_OF_A_DELETED_PAGE);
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
            if one_of_two_went(id, ledger) {
                excuse("the id of one of two lines went");
            } else if wanted.may_go {
                excuse("a line of an emptied file went after the question");
            } else if stands_in_an_unreadable_file(id, seen, ledger) {
                excuse("a line stands only in a file that nobody can read");
            } else if went_with_the_copy_of_its_page(id, seen, ledger) {
                excuse("the id of a page or a line whose file nobody can read went with its page");
            } else if stands_in_a_hanging_file(id, seen, ledger) {
                excuse("a page or a line stands only in a file whose read hangs");
            } else if ledger.only_neighbours_moved(id) {
                excuse(ONLY_NEIGHBOURS_MOVED);
            } else if went_into_a_deleted_page(id, seen, ledger) {
                excuse(WENT_INTO_A_DELETED_PAGE);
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
                excuse(
                    "a line that the user deleted in Holon came back without its hidden value, and a notice names it",
                );
                continue;
            }
            if back_without_its_value(id, page, seen, ledger) && ledger.came_back.contains(page) {
                excuse(
                    "a file makes a page again that the user deleted in Holon, without its hidden values",
                );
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
            } else if ledger.older_records && ledger.taken.contains(page) {
                excuse("the lost records alone knew that the deleted file was written");
            } else if token.gone_in_a_file() && written_over(page, seen, ledger) {
                excuse("a page stays that Holon wrote over the file that replaced it, with a copy");
            } else if is_word(name) && line.is_some_and(|id| both_kept.contains(id)) {
                excuse(WORDS_KEPT);
            } else if !token.gone_in_a_file() && lost_record_told(name, line, ledger, &copies) {
                excuse(LOST_RECORD_TOLD);
            } else if moved_while_deleted(line, ledger) {
                excuse("a line that one side deleted and the other one moved");
            } else if page_waits_for_an_unread_file(page, seen, ledger) {
                excuse("a page without a file waits for a file that nobody can read");
            } else if refused_beside_an_unread_file(page, seen, ledger) {
                excuse("a deletion waits in a file that is refused beside an unreadable one");
            } else if cannot_know_its_file(page, seen, ledger) {
                excuse("a page stays while nobody can read the file at its path");
            } else if line.is_some_and(|id| older_file_decides(name, id, page, seen, ledger)) {
                excuse("an older file is the file of the page now, and a kept copy has the later text of the line");
            } else if !told_at(page, seen) {
                broken.push((6, format!("{name} came back on {page} without a notice")));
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

    for notice in &seen.notices {
        if goes_when_the_file_is_read(notice, seen, ledger) {
            excuse("a page goes beside its file that is back and that nobody can read");
            continue;
        }
        if tells_of_one_text(notice, ledger) {
            broken.push((
                7,
                format!("{notice:?}, but one text stands: {:?}", seen.store),
            ));
            continue;
        }
        if has_a_reason(notice, seen, ledger) {
            continue;
        }
        if named_at_a_start(notice, ledger) {
            excuse("an earlier start named the copy of the page");
        } else if is_copy_of_older_records(notice, seen, ledger) {
            excuse("a needless copy after the last records were lost");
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
