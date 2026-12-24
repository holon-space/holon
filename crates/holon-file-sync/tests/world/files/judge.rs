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
use holon_file_sync::types::Reason;

use super::super::format::hidden;
use super::super::format::is_org;
use super::super::format::read_outline;
use super::super::oracle::word_list;
use super::super::oracle::words_in;
use super::ledger::Ledger;
use super::ledger::Line;
use super::ledger::View;
use super::ledger::file_name;
use super::ledger::is_word;
use super::ledger::old_titles;

/// More jobs than this in the last 180 s are a circle.
pub const MOST_JOBS: usize = 4;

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
    /// The files and pages that the steps met: the names of the draw count
    /// what is there.
    pub met: Vec<String>,
    /// The pages whose saved row says that a person took their file away and
    /// that they still have to leave the store.
    pub going: BTreeSet<String>,
    /// The pages that went with their file and came again with it.
    pub back_as_new: BTreeSet<String>,
    /// The texts that Holon took off the path of a live page into a kept copy,
    /// each the last text of a page that the user deleted in Holon.
    pub unwanted: BTreeSet<String>,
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

/// Rule 7 for a notice at the time when it comes.
pub const CAME: u8 = 10;

/// The file and its page have the last name that a person gave to one of them,
/// or one of the two names when both sides gave one.
pub const NAME: u8 = 11;
/// See [`not_told_once`].
pub const TOLD_ONCE: u8 = 12;

/// The row of a slot goes when its file went.
pub const SLOT_ROW: u8 = 12;

/// A page that went at a start because its file was gone is in a kept copy that
/// a notice names.
pub const GONE_AT_START: u8 = 12;

/// How a red begins about a page that has no file because the path of its name
/// is the one of another page, and nobody is told (PATHTAKEN1987).
pub const PATH_TAKEN: &str = "its path is taken: ";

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

/// The page stands in Holon alone, and one notice at the page tells it.
fn told_path_taken(notice: &Notice, page: &str) -> bool {
    matches!((&notice.about, &notice.what),
        (About::Page(p), What::Refused(Cause::PathTaken { .. } | Cause::NoPath(_))) if p.id() == page)
}

pub const CANNOT_GO: &str = "a page cannot leave the store, and a notice tells it";

pub type Broken = Vec<(u8, String)>;
pub type Excused = BTreeMap<&'static str, u64>;

/// A value that no file shows has a notice as long as it stands.
pub fn tells_a_hidden_value(notice: &Notice, seen: &Seen) -> bool {
    matches!(&notice.what, What::NotInFormat(lost) if lost
        .iter()
        .all(|l| l.detail.starts_with(&format!("{} = ", hidden())) && seen.hidden.contains_key(l.block.id())))
}

/// The person took the file of the page away, and Holon asks what to do with
/// the page: only while this notice stands.
pub fn page_waits_for_an_answer(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    ledger.taken.contains(page)
        && seen.notices.iter().any(
            |n| matches!((&n.about, &n.what), (About::Page(p), What::NoFile(why)) if p.id() == page && !matches!(why, WhyNoFile::Going { .. })),
        )
}

/// The file of the page went while nobody could read another one, or the read
/// of it hung: that one can be its file with a new name (UNREADABLE).
pub fn page_waits_for_an_unread_file(page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    ledger.gone_beside_unreadable.contains(page)
        && ((ledger.unreadable.iter()).any(|path| told_unreadable(path, seen, ledger))
            || (ledger.hung_reads.iter()).any(|path| told_hanging(path, seen, ledger)))
}

/// The page of the copy lives again, or a later start tells of the copy itself.
pub fn named_at_a_start(notice: &Notice, ledger: &Ledger) -> bool {
    matches!(&notice.what, What::KeptCopy { at, .. } if ledger.gone_copies.contains(at.as_str()))
}

/// A file shows the page again, and the lost commits took the saved row that
/// the page went with its file: no record can tell this from a deletion by the
/// user.
pub fn is_page_of_lost_records(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    matches!((&notice.about, &notice.what), (About::Line(page), What::Overruled(Overruled::Life))
        if ledger.lost_rows.contains(page.id())
            && (seen.files.values()).any(|f| f.page.as_ref().is_some_and(|(id, _)| id.as_deref() == Some(page.id()))))
}

pub fn is_copy_of_older_records(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    matches!(&notice.what, What::KeptCopy { at, .. }
        if (seen.kept.get(at.as_str())).is_some_and(|text| ledger.copy_of_older_records(text)))
}

/// No record knows whose text it is, and no file has all of it.
pub fn is_slot_of_lost_records(notice: &Notice, seen: &Seen) -> bool {
    matches!(&notice.what, What::TextWaitsInSlot(slot)
    if (seen.lost_slots.get(&slot.0)).is_some_and(|text| {
        let words = words_in(text);
        !(seen.files.values()).any(|file| words.is_subset(&words_in(&file.text)))
    }))
}

/// These tell what Holon does now; at rest nobody sees them.
pub fn can_come_for_a_time(notice: &Notice, ledger: &Ledger) -> bool {
    match (&notice.about, &notice.what) {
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

/// A new file came to the old path of this renamed one just before Holon wrote
/// there: the page stays at the old path, and a notice names the copy of the
/// new file.
pub fn renamed_beside_a_new_file(notice: &Notice, seen: &Seen, ledger: &Ledger) -> bool {
    let (About::File(file), What::Refused(Cause::SecondFile { .. })) =
        (&notice.about, &notice.what)
    else {
        return false;
    };
    let off = ledger.off_the_old_path.get(file.as_str());
    seen.files.contains_key(file.as_str())
        && off.is_some_and(|off| told_copies(seen).any(|text| text == off))
}

/// The renamed file of this page is refused for the one at its old path
/// (NEWATOLDWRITE1987).
fn keeps_its_old_path(page: &str, home: &str, seen: &Seen, ledger: &Ledger) -> bool {
    seen.notices.iter().any(|n| {
        let About::File(file) = &n.about else {
            return false;
        };
        let of_page = (seen.files.get(file.as_str()))
            .is_some_and(|f| matches!(&f.page, Some((Some(p), _)) if p == page));
        of_page
            && matches!(&n.what, What::Refused(Cause::SecondFile { home: at }) if at.as_str() == home)
            && renamed_beside_a_new_file(n, seen, ledger)
    })
}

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

/// The kept copies whose notice stands and that show this name of a file.
fn kept_with_name(name: &str, seen: &Seen) -> usize {
    let start = format!("{name}.kept-");
    let named = |n: &&Notice| match &n.what {
        What::KeptCopy { at, .. } => at.as_str().rsplit('/').next().unwrap().starts_with(&start),
        _ => false,
    };
    seen.notices.iter().filter(named).count()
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
const OTHER_STEPS: Same = Same::But("the steps met other files or pages");
const BACK_AS_NEW: Same = Same::But("in one order Holon let a page go before its file was back");
pub const DELETED_COPY: &str = "a told copy with the last text of a page that the user deleted";
const NAMES: Same = Same::But("which name of two sides the file has");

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

/// Rule 8 for two orders of one case.
pub fn same_end(a: &Seen, b: &Seen) -> Result<Same, String> {
    let told = [a, b].iter().any(|seen| {
        let other = |n: &&Notice| !tells_a_hidden_value(n, seen);
        seen.notices.iter().any(|n| other(&n))
    });
    let (x, y) = (end_of(a), end_of(b));
    let differ = || match (a.met == b.met, a.back_as_new == b.back_as_new) {
        (false, _) => Ok(OTHER_STEPS),
        (_, false) => Ok(BACK_AS_NEW),
        _ => Err(format!("8: two orders of the looks end in {x:?} and {y:?}")),
    };
    if x.words != y.words {
        let unwanted = |seen: &Seen, word: &String| {
            told_copies(seen).any(|t| seen.unwanted.contains(t) && words_in(t).contains(word))
        };
        let other = |of: &Seen, more: &End, less: &End| {
            (more.words.difference(&less.words)).all(|word| unwanted(of, word))
        };
        return match other(a, &x, &y) && other(b, &y, &x) {
            true => Ok(Same::But(DELETED_COPY)),
            false => differ(),
        };
    }
    if told {
        return Ok(Same::Words);
    }
    if x.homes != y.homes {
        let other = |page: &String| x.homes.get(page) != y.homes.get(page);
        let all = x.homes.keys().chain(y.homes.keys());
        return match all
            .filter(|page| other(page))
            .all(|page| a.both_named.contains(page))
        {
            true => Ok(NAMES),
            false => differ(),
        };
    }
    let (s, t) = (texts(&x), texts(&y));
    if s == t {
        return Ok(match (x.places == y.places, x.ids == y.ids) {
            (_, false) => HOLDER,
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
    let closed = |folder: &str| {
        seen.closed.contains(folder)
            && (path.strip_prefix(folder)).is_some_and(|rest| rest.starts_with('/'))
    };
    ledger.unreadable.contains(path)
        && seen.notices.iter().any(|n| match (&n.about, &n.what) {
            (About::File(f), What::CannotRead(_)) => f.as_str() == path || closed(f.as_str()),
            (About::File(f), What::NotOnThisDisk) => f.as_str() == path,
            _ => false,
        })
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
        let once = matches!(notices[..], [what] if is(what));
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
    let told = |n: &Notice| {
        matches!(&n.about, About::File(f) if f.as_str() == path) && a_call_hangs(n, ledger)
    };
    ledger.hung_reads.contains(path) && seen.notices.iter().any(told)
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
    let (About::File(file), What::WriteWaits(why)) = (&notice.about, &notice.what) else {
        return false;
    };
    let of = |path: &Option<String>| path.as_ref().is_none_or(|path| path == file.as_str());
    (ledger.failed.iter()).any(|(path, reason)| of(path) && why.0.contains(reason.as_str()))
}

/// The user deleted the page or the line in Holon, and a file that does not
/// show the value brought it back.
pub fn back_without_its_value(id: &str, page: &str, seen: &Seen, ledger: &Ledger) -> bool {
    let against =
        ledger.tokens[id].at.is_empty() && (ledger.contested_now(id) || ledger.contested_now(page));
    !seen.hidden.contains_key(id) && (against || ledger.came_back.contains(id))
}

/// The note of a page that came back tells about its lines too.
pub fn life_told(id: &str, page: &str, seen: &Seen) -> bool {
    seen.notices.iter().any(|n| {
        n.what == What::Overruled(Overruled::Life)
            && matches!(&n.about, About::Line(l) if [id, page].contains(&l.id()))
    })
}

/// A notice about two files is right only when the last texts that Holon knows
/// of both name one page.
pub fn read_both(notice: &Notice, seen: &Seen) -> bool {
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
        _ if renamed_beside_a_new_file(notice, seen, ledger) => true,
        (About::Line(line), What::Overruled(Overruled::Life))
            if [&ledger.came_back, &ledger.came_back_before]
                .iter()
                .any(|back| back.contains(line.id())) =>
        {
            true
        }
        (About::Line(page), What::OldTitle(title)) => ledger.title_can_go(page.id(), title),
        (About::Line(line), What::PutBack | What::Overruled(_)) => ledger.contested(line.id()),
        // The file still shows them, so only the text in the slot lacks them.
        (About::Line(page), What::LinesStay(lines)) => {
            let here = seen.store.get(page.id()).map_or(&[][..], Vec::as_slice);
            lines.iter().all(|id| {
                (here.iter().find(|l| l.id.as_deref() == Some(id.id())))
                    .is_some_and(|l| ledger.was_cut(&l.text, page.id()))
            })
        }
        (
            About::File(file),
            What::Refused(Cause::SecondFile { home }) | What::SecondFile { home, .. },
        ) => ledger.copies.contains(file.as_str()) || told_unreadable(home.as_str(), seen, ledger),
        (About::Page(page), What::Refused(Cause::PathTaken { .. } | Cause::NoPath(_))) => {
            taken_path(page.id(), seen).is_some()
                || matches!(&notice.what, What::Refused(Cause::PathTaken { by })
                    if new_file_at_path(page.id(), by.id(), seen)
                        || waits_behind_an_unread_file(page.id(), by.id(), seen, ledger))
        }
        (_, What::KeptCopy { at, .. }) => seen.kept.get(at.as_str()).is_some_and(|text| {
            contested(text)
                || ledger.off_with_another_page.contains(text)
                || ledger
                    .gone_beside_unreadable
                    .iter()
                    .any(|page| text.contains(page.as_str()))
        }),
        (About::Page(page), What::NoFile(WhyNoFile::Replaced { .. })) => {
            let unread = |home: &String| {
                told_unreadable(home, seen, ledger) || told_hanging(home, seen, ledger)
            };
            ledger.taken.contains(page.id())
                || homes(seen)
                    .get(page.id())
                    .is_some_and(|h| h.iter().any(unread))
        }
        (About::Page(page), What::NoFile(WhyNoFile::GoneWithNews)) => {
            ledger.taken.contains(page.id()) && ledger.contested(page.id())
        }
        (About::File(file), What::Refused(Cause::PathTaken { .. })) => {
            let page = (seen.files.get(file.as_str())).and_then(|f| f.page.as_ref()?.0.as_ref());
            page.and_then(|page| seen.titles.get(page))
                .is_some_and(|[title, _]| file_name(title) != stem(file.as_str()))
        }
        (About::File(file), What::CannotRead(_)) => {
            ledger.unreadable.contains(file.as_str())
                || seen.closed.contains(file.as_str())
                || seen.never_listed.contains(file.as_str())
        }
        (About::File(file), What::NotOnThisDisk) => seen.placeholders.contains(file.as_str()),
        (About::File(file), What::SyncConflictFile) => seen.conflicts.contains(file.as_str()),
        (About::File(file), What::Refused(Cause::Emptied)) => {
            an_emptied_file_asks(file.as_str(), seen, ledger)
        }
        (About::Page(page), What::NoFile(WhyNoFile::Going { .. })) => {
            cannot_go(page.id(), seen, ledger)
        }
        (_, What::WriteWaits(_)) => a_call_hangs(notice, ledger) || a_call_failed(notice, ledger),
        (About::Vault, What::CannotRead(_)) => a_call_hangs(notice, ledger),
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

/// New lines have no id in `left`, and the copy of a line gets another one.
fn not_as_left(left: &[Line], is: &[Line], ledger: &Ledger) -> Option<&'static str> {
    let same = |(a, b): (&Line, &Line)| {
        let new = |id: &String| ledger.tokens[id].copied || a.id == b.id;
        a.depth == b.depth && a.text == b.text && a.id.as_ref().is_none_or(new)
    };
    if left.len() == is.len() && left.iter().zip(is).all(same) {
        return None;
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
        } else if !wanted.at.is_empty() && !found.contains(token) {
            broken.push((1, format!("{token} is lost, wanted at {:?}", wanted.at)));
        }
        if stands > wanted.pages().max(1) {
            broken.push((4, format!("{token} stands {stands} times in the store")));
        }
    }
    for word in count.keys().filter(|w| !ledger.tokens.contains_key(**w)) {
        broken.push((4, format!("nobody typed {word}")));
    }

    for page in seen.store.keys() {
        match homes.get(page).map(Vec::as_slice) {
            Some([home]) if ledger.copies.contains(home) => {
                broken.push((2, format!("the copy {home} took {page} from its file")));
            }
            Some([home]) if ledger.unreadable.contains(home) => {
                excuse("the file of a page cannot be read");
            }
            Some([home]) if an_emptied_file_asks(home, seen, ledger) => {
                excuse("a file without lines asks");
            }
            Some([home]) => {
                let (_, lines) = seen.files[home].page.as_ref().unwrap();
                if *lines != seen.store[page] && told_hanging(home, seen, ledger) {
                    excuse("the read of a changed file hangs");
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
                // An edited copy, the only file with the page that Holon
                // deleted.
                if ledger.is_edited_copy(home, page) && !(file_can && title_can) {
                    file_can = true;
                    title_can |= is_org() && file_name(title) == stem(home);
                    excuse(
                        "an edited copy is the only file of a page that Holon deleted, and its name stands",
                    );
                }
                // The new name is that of a refused file, and a notice tells
                // it.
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
                let two = ledger.two_names(page).filter(|_| !name_wins);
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
                let other_title = is_org() && file_name(title) != stem(home) && !waits;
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
            None if let Some(path) = taken_path(page, seen) => {
                match seen.notices.iter().filter(|n| told_path_taken(n, page)).count() {
                    1 => excuse("the path of a page is taken, and one notice tells it"),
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
            (Some(page), None)
                if !seen.store.contains_key(page) && told_hanging(path, seen, ledger) =>
            {
                excuse("the read of a file of no page hangs");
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
            } else if stands_in_a_hanging_file(id, seen, ledger) {
                excuse("a page or a line stands only in a file whose read hangs");
            } else {
                broken.push((5, format!("the id {id} is gone, wanted at {:?}", wanted.at)));
            }
        }
        let Some(page) = page_of(id) else { continue };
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
            } else if moved_while_deleted(line, ledger) {
                excuse("a line that one side deleted and the other one moved");
            } else if page_waits_for_an_unread_file(page, seen, ledger) {
                excuse("a page without a file waits for a file that nobody can read");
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
        let beside = renamed_beside_a_new_file(notice, seen, ledger);
        if !beside && has_a_reason(notice, seen, ledger) {
            continue;
        }
        if beside {
            excuse("a renamed file is refused beside the told copy of a new one at its old path");
        } else if named_at_a_start(notice, ledger) {
            excuse("an earlier start named the copy of the page");
        } else if is_copy_of_older_records(notice, seen, ledger) {
            excuse("a needless copy after the last records were lost");
        } else if is_slot_of_lost_records(notice, seen) {
            excuse("a text waits in a slot whose row is lost");
        } else if is_page_of_lost_records(notice, seen, ledger) {
            excuse("only the lost records knew that the page went with its file");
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
            told => broken.push((6, format!("{told} notices tell that {page} stands again"))),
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
        broken.push((9, format!("{} jobs in the last 180 s", seen.jobs)));
    }
    broken
}
