//! Is this page gone, and did the person delete it? Only [`where_is`] answers
//! that. It reads rows, so a guard and the net get the same answer.

use planted_faults::fault;

use super::def::PROOF_MS;
use super::ends::is_below;
use super::places::*;
use crate::types::FileKey;
use crate::types::PageId;
use crate::types::UnreadPlace;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum WhereIs {
    At(FileKey),
    /// A text shows the id of the page as a line.
    LineIn(FileKey),
    MayBeIn(Told),
    /// It went at one look with all other files.
    AllWent,
    Gone(Proof),
}

/// Why nobody knows yet that a page is gone, as a notice names it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Told {
    NotRead(FileKey),
    CannotRead(FileKey),
    Closed(String),
    Placeholder(FileKey),
    Hangs(FileKey),
    SwitchRuns(String),
    ListingOwed,
}

/// Only [`where_is`] makes one, and a page goes only with one.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Proof {
    /// It can still have the page: nobody could read it for
    /// [`UNREADABLE_HOLDS_MS`].
    beside: Option<Told>,
}

impl WhereIs {
    /// No file can still show the page, so nothing has to know of it any more.
    pub(crate) fn is_nowhere(&self) -> bool {
        match self {
            Self::At(_) | Self::MayBeIn(_) => false,
            Self::LineIn(_) | Self::AllWent => true,
            Self::Gone(proof) => proof.beside.is_none(),
        }
    }

    /// Alone, not with all other files, and no unread place can have it.
    pub(crate) fn is_gone_for_sure(&self) -> bool {
        matches!(self, Self::Gone(_)) && self.is_nowhere()
    }
}

impl Proof {
    pub(crate) fn beside(&self) -> Option<&Told> {
        self.beside.as_ref()
    }
}

/// So long a place that nobody can read holds the page of another file, and so
/// long after the last file that went a git or jj operation holds each page.
/// The time of the place begins after the time of the operation: both can be
/// 120 s.
pub(crate) const UNREADABLE_HOLDS_MS: i64 = 60_000;

impl Told {
    /// A line of [`UNKNOWN`].
    pub(crate) fn line(&self) -> String {
        match self {
            Self::NotRead(file) => format!("read {}", file.as_str()),
            Self::CannotRead(file) => format!("cannot {}", file.as_str()),
            Self::Closed(folder) => format!("closed {folder}"),
            Self::Placeholder(file) => format!("placeholder {}", file.as_str()),
            Self::Hangs(file) => format!("hangs {}", file.as_str()),
            Self::SwitchRuns(lock) => format!("switch {lock}"),
            Self::ListingOwed => unreachable!("{PROOF_OWED} says it"),
        }
    }

    pub(crate) fn of_line(line: &str) -> Self {
        let (cause, at) = line.split_once(' ').expect("`line` wrote a cause");
        let file = || super::file_key(at);
        match cause {
            "read" => Self::NotRead(file()),
            "cannot" => Self::CannotRead(file()),
            "closed" => Self::Closed(at.into()),
            "placeholder" => Self::Placeholder(file()),
            "hangs" => Self::Hangs(file()),
            "switch" => Self::SwitchRuns(at.into()),
            _ => panic!("file sync net: {line:?} is no cause"),
        }
    }

    /// A look or a listing tells soon what is there.
    pub(crate) fn is_read_soon(&self) -> bool {
        matches!(self, Self::NotRead(_))
    }

    /// It keeps a page for the time of [`HELD`].
    pub(crate) fn nobody_can_read(&self) -> bool {
        !matches!(
            self,
            Self::NotRead(_) | Self::SwitchRuns(_) | Self::ListingOwed
        )
    }

    fn is_at(&self, path: &str) -> bool {
        match self {
            Self::Closed(folder) => is_below(&super::file_key(path), folder),
            _ => self.file().is_some_and(|file| file.as_str() == path),
        }
    }

    /// The place that a notice names.
    pub(crate) fn place(&self) -> UnreadPlace {
        match self {
            Self::Closed(folder) => UnreadPlace::Folder(folder.clone()),
            Self::SwitchRuns(lock) => UnreadPlace::LockFile(lock.clone()),
            _ => UnreadPlace::File(self.file().expect("a listing is no place").clone()),
        }
    }

    pub(crate) fn file(&self) -> Option<&FileKey> {
        match self {
            Self::NotRead(file)
            | Self::CannotRead(file)
            | Self::Placeholder(file)
            | Self::Hangs(file) => Some(file),
            Self::Closed(_) | Self::SwitchRuns(_) | Self::ListingOwed => None,
        }
    }
}

/// The first answer that fits. `see` reads a field of a row: place, subject,
/// name.
pub(crate) fn where_is(
    page: &PageId,
    mut see: impl FnMut(&str, &str, &str) -> Option<String>,
) -> WhereIs {
    let id = page.as_str();
    let mut files = |place: &str, subject: &str, name: &str| -> Vec<String> {
        let files = see(place, subject, name).unwrap_or_default();
        files.lines().map(String::from).collect()
    };
    let mut unknown: Vec<Told> = (files(UNKNOWN, VAULT, "files").iter())
        .map(|line| Told::of_line(line))
        .collect();
    // Of a file with a new text nobody knows what it shows.
    let is_known = |file: &String| {
        fault!(
            "holon-file-sync::the-old-text-of-a-changed-file-says-where-a-page-is",
            !unknown
                .iter()
                .any(|told| told.file().is_some_and(|f| f.as_str() == file)),
            true
        )
    };
    let (shown, changed): (Vec<String>, Vec<String>) =
        files(SHOWN, id, "files").into_iter().partition(is_known);
    let line_in = files(SHOWN, id, "lines").into_iter().find(is_known);
    let marked = files(NONE_LEFT, VAULT, "pages").iter().any(|p| p == id);

    // A copy does not take the page from its own file.
    let own = see(HOME, id, "file").filter(|home| !home.is_empty());
    let home = own.clone().filter(is_known).filter(|home| {
        shown.contains(home)
            || fault!(
                "holon-file-sync::a-page-goes-with-the-text-of-its-emptied-file",
                see(ON_DISK, home, "seen") == Some(text_seen("")),
                false
            )
    });
    if let Some(file) = home.or(shown.into_iter().next()) {
        return WhereIs::At(super::file_key(&file));
    }
    if let Some(file) = fault!(
        "holon-file-sync::a-page-goes-though-a-text-shows-it-as-a-line",
        line_in,
        None
    ) {
        return WhereIs::LineIn(super::file_key(&file));
    }
    // The place that had it last keeps it without an end.
    let had_it = |told: &Told| own.iter().chain(&changed).any(|path| told.is_at(path));
    let holds = fault!(
        "holon-file-sync::a-page-goes-while-nobody-can-read-its-own-file",
        unknown.iter().position(had_it),
        None
    )
    .or_else(|| {
        let had = see(ON_DISK, own.as_deref()?, "had").filter(|had| !had.is_empty())?;
        the_one_with_stamp(&had, &see(UNKNOWN, VAULT, "stamps")?)
    })
    .or_else(|| unknown.iter().position(Told::is_read_soon))
    .or_else(|| {
        let runs = |told: &Told| matches!(told, Told::SwitchRuns(_));
        unknown
            .iter()
            .position(runs)
            .filter(|_| switch_holds(&mut see))
    });
    let can_have_it = |at: Option<usize>| {
        fault!(
            "holon-file-sync::a-page-goes-though-a-file-that-nobody-knows-can-have-it",
            at,
            None
        )
    };
    if let Some(at) = can_have_it(holds) {
        return WhereIs::MayBeIn(unknown.swap_remove(at));
    }
    if fault!(
        "holon-file-sync::a-page-that-went-with-all-files-goes",
        marked,
        false
    ) {
        return WhereIs::AllWent;
    }
    let held = unknown
        .iter()
        .position(Told::nobody_can_read)
        .filter(|_| is_held(id, &mut see));
    if let Some(at) = can_have_it(held) {
        return WhereIs::MayBeIn(unknown.swap_remove(at));
    }
    if !is_proven(see) {
        return WhereIs::MayBeIn(Told::ListingOwed);
    }
    WhereIs::Gone(Proof {
        beside: unknown.into_iter().next(),
    })
}

/// SAMESTAMP1987: the unread file with the stamp that the file of a page had
/// was moved, and nobody read it since. `stamps`: of [`UNKNOWN`].
// shortcut: two disks can have one stamp; add the disk to `Stamp` when met.
pub(crate) fn the_one_with_stamp(had: &str, stamps: &str) -> Option<usize> {
    let is_it = |stamp: &str| {
        fault!(
            "holon-file-sync::an-unread-file-with-the-time-and-size-of-another-is-the-one-that-moved",
            stamp == had,
            stamp.rsplit_once('/').map(|s| s.0) == had.rsplit_once('/').map(|s| s.0)
        )
    };
    let same = Vec::from_iter((0..).zip(stamps.lines()).filter(|(_, stamp)| is_it(stamp)));
    let is_one = fault!(
        "holon-file-sync::a-page-stays-for-one-of-two-unread-files-with-its-stamp",
        same.len() == 1,
        true
    );
    same.first().filter(|_| is_one).map(|(at, _)| *at)
}

/// The time of the places that nobody can read is not over. Without [`HELD`] it
/// did not begin.
fn is_held(page: &str, mut see: impl FnMut(&str, &str, &str) -> Option<String>) -> bool {
    let since = see(HELD, page, "at").filter(|at| !at.is_empty());
    let now = see(CLOCK, page, "awake").map_or(0, |now| num(&now));
    fault!(
        "holon-file-sync::a-page-waits-for-ever-for-a-file-that-nobody-can-read",
        since.is_none_or(|since| now < num(&since) + UNREADABLE_HOLDS_MS),
        true
    )
}

/// SWITCHRUNS60-1987: a long switch goes on taking files away, so the time of a
/// lock file counts from the last file that went.
pub(crate) fn switch_holds(mut see: impl FnMut(&str, &str, &str) -> Option<String>) -> bool {
    let now = see(CLOCK, VAULT, "awake").map_or(0, |now| num(&now));
    see(LAST_LEFT, VAULT, "at").is_some_and(|left| {
        fault!(
            "holon-file-sync::a-lock-file-that-stays-holds-a-page-for-ever",
            now < num(&left) + UNREADABLE_HOLDS_MS,
            true
        )
    })
}

/// Without the places that nobody can read, the page would be gone.
pub(crate) fn only_held(
    page: &PageId,
    mut see: impl FnMut(&str, &str, &str) -> Option<String>,
) -> bool {
    let over = |place: &str, s: &str, name: &str| match place {
        HELD => Some((-UNREADABLE_HOLDS_MS).to_string()),
        _ => see(place, s, name),
    };
    matches!(where_is(page, over), WhereIs::AllWent | WhereIs::Gone(_))
}

/// A place that nobody can read can have the page. A file that a look reads
/// soon takes no question back.
pub(crate) fn is_held_back(
    page: &PageId,
    mut see: impl FnMut(&str, &str, &str) -> Option<String>,
) -> bool {
    let files = see(UNKNOWN, VAULT, "files").unwrap_or_default();
    let stays = Vec::from_iter(files.lines().map(|line| {
        fault!(
            "holon-file-sync::a-file-that-is-read-soon-takes-the-question-about-a-page-back",
            Told::of_line(line).nobody_can_read(),
            true
        )
    }));
    // `files` and `stamps` have one line for each place.
    let over = |place: &str, s: &str, name: &str| {
        let found = see(place, s, name)?;
        if place != UNKNOWN {
            return Some(found);
        }
        let kept = found.split('\n').zip(&stays).filter(|(_, stays)| **stays);
        Some(Vec::from_iter(kept.map(|(line, _)| line)).join("\n"))
    };
    matches!(where_is(page, over), WhereIs::MayBeIn(told) if told != Told::ListingOwed)
}

/// The rows without the refused copies of `page` and without the file `own`: a
/// copy that is told as refused is no file of its page.
pub(crate) fn beside_copies<'a>(
    own: &'a str,
    mut see: impl FnMut(&str, &str, &str) -> Option<String> + 'a,
) -> impl FnMut(&str, &str, &str) -> Option<String> + 'a {
    move |place, s, name| {
        let found = see(place, s, name)?;
        if (place, name) != (SHOWN, "files") {
            return Some(found);
        }
        let mut is_copy = |file: &str| {
            let home = see(RECORD, file, "beside").unwrap_or_default();
            !home.is_empty() && is_refused_copy(&mut see, file, &home)
        };
        let others = found.lines().filter(|file| *file != own && !is_copy(file));
        Some(Vec::from_iter(others).join("\n"))
    }
}

/// A listing after the last loss left no file that is read soon.
fn is_proven(mut see: impl FnMut(&str, &str, &str) -> Option<String>) -> bool {
    let owed = fault!(
        "holon-file-sync::a-page-goes-while-a-listing-is-owed",
        see(PROOF_OWED, VAULT, "at").is_some(),
        false
    );
    // The row of the last loss changes with each file that goes: a page that
    // waits for the listing does not read it.
    if owed {
        return false;
    }
    let left = see(LAST_LEFT, VAULT, "at").map(|at| num(&at));
    let after_the_last_loss = see(PROOF, VAULT, "at").is_some_and(|at| {
        fault!(
            "holon-file-sync::a-listing-from-before-the-last-loss-proves-a-page-gone",
            left.is_none_or(|left| num(&at) >= left + PROOF_MS),
            true
        )
    });
    let read_all = fault!(
        "holon-file-sync::a-listing-that-left-a-file-unread-proves-a-page-gone",
        see(PROOF, VAULT, "clean").as_deref() == Some("1"),
        true
    );
    after_the_last_loss && read_all
}

/// The same for a question that names no page: nothing is left that a look or a
/// listing can still find.
pub(crate) fn nothing_comes(mut see: impl FnMut(&str, &str, &str) -> Option<String>) -> bool {
    !read_comes(&mut see) && is_proven(see)
}

pub(crate) fn read_comes(mut see: impl FnMut(&str, &str, &str) -> Option<String>) -> bool {
    see(UNKNOWN, VAULT, "files")
        .is_some_and(|files| files.lines().any(|line| Told::of_line(line).is_read_soon()))
}

/// The answer for a page that no place has, after a listing.
#[cfg(test)]
pub(crate) fn proven_gone(page: &PageId) -> WhereIs {
    where_is(page, |place, _, name| {
        let rows = [((PROOF, "at"), "0"), ((PROOF, "clean"), "1")];
        rows.into_iter()
            .find(|(at, _)| *at == (place, name))
            .map(|(_, value)| value.into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "block:p1";
    const HOME_FILE: &str = "a.org";
    const COPY: &str = "b.org";
    const OTHER: &str = "c.org";
    const LEFT_AT: i64 = 5_000;

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Own {
        NoHome,
        Shows,
        Empty,
        Went,
    }

    /// The question about a page stays while a look reads another file, and
    /// goes for a place that nobody can read, also beside such a look.
    // Not drawn: a list of all forms.
    #[test]
    fn only_a_place_that_nobody_can_read_takes_a_question_back() {
        let file = |name: &str| super::super::file_key(name);
        let soon = Told::NotRead(file("b.org"));
        let cannot = Told::CannotRead(file("c.org"));
        for (unknown, holds) in [
            (vec![], false),
            (vec![&soon], false),
            (vec![&cannot], true),
            (vec![&soon, &cannot], true),
        ] {
            let lines = Vec::from_iter(unknown.iter().map(|told| told.line())).join("\n");
            let see = |place: &str, _: &str, name: &str| {
                ((place, name) == (UNKNOWN, "files")).then(|| lines.clone())
            };
            let page = PageId::parse("block:p1").expect("an id");
            assert_eq!(is_held_back(&page, see), holds, "{unknown:?}");
        }
    }

    /// Each combination of the facts, so nothing is drawn: the space is finite.
    #[test]
    fn whereis_is_the_first_row_of_the_table_that_fits() {
        let causes = |file: &str| {
            let key = || super::super::file_key(file);
            vec![
                None,
                Some(Told::NotRead(key())),
                Some(Told::CannotRead(key())),
                Some(Told::Placeholder(key())),
                Some(Told::Hangs(key())),
            ]
        };
        let mut unknowns: Vec<Option<Told>> = [HOME_FILE, COPY, OTHER]
            .into_iter()
            .flat_map(causes)
            .collect();
        unknowns.push(Some(Told::Closed("sub folder".into())));
        unknowns.push(Some(Told::SwitchRuns(".git/index.lock".into())));
        let flags = [false, true];
        unknowns.push(Some(Told::Closed(String::new())));
        let (mut cases, mut answers) = (0, [0; 7]);
        let times = [None, Some(""), Some("7000")].map(|since| (since, 7_000 + 59_999));
        let of_a_switch = [LEFT_AT + 59_999, LEFT_AT + 60_000].map(|now| (None, now));
        let times = Vec::from_iter(
            times
                .into_iter()
                .chain([(Some("7000"), 7_000 + 60_000)])
                .chain(of_a_switch),
        );
        let owns = [Own::NoHome, Own::Shows, Own::Empty, Own::Went].map(|own| (own, false));
        for (own, moved) in owns.into_iter().chain([(Own::Went, true)]) {
            for unknown in &unknowns {
                for bits in 0..16 {
                    let [copy, line, marked, clean] = [1, 2, 4, 8].map(|bit| bits & bit != 0);
                    for owed in [None, Some(""), Some("9000")] {
                        for proof in [None, Some(LEFT_AT + PROOF_MS - 1), Some(LEFT_AT + PROOF_MS)]
                        {
                            for (left, (since, now)) in flags
                                .into_iter()
                                .flat_map(|left| times.iter().map(move |time| (left, *time)))
                            {
                                let see = |place: &str, subject: &str, name: &str| {
                                    let shown = [
                                        (own == Own::Shows).then_some(HOME_FILE),
                                        copy.then_some(COPY),
                                    ];
                                    let shown = Vec::from_iter(shown.into_iter().flatten());
                                    match (place, subject, name) {
                                        (SHOWN, PAGE, "files") => Some(shown.join("\n")),
                                        (SHOWN, PAGE, "lines") => line.then(|| OTHER.into()),
                                        (HOME, PAGE, "file") => {
                                            (own != Own::NoHome).then(|| HOME_FILE.into())
                                        }
                                        (ON_DISK, HOME_FILE, "seen") => Some(match own {
                                            Own::NoHome | Own::Went => "gone".into(),
                                            Own::Shows => text_seen("* a"),
                                            Own::Empty => text_seen(""),
                                        }),
                                        (UNKNOWN, VAULT, "files") => {
                                            unknown.as_ref().map(Told::line)
                                        }
                                        (UNKNOWN, VAULT, "stamps") => unknown
                                            .as_ref()
                                            .and_then(Told::file)
                                            .map(|_| "5/3/7".into()),
                                        (ON_DISK, HOME_FILE, "had") => Some(match own {
                                            Own::Went if moved => "5/3/7".into(),
                                            Own::Went => "5/3/8".into(),
                                            _ => String::new(),
                                        }),
                                        (NONE_LEFT, VAULT, "pages") => Some(
                                            if marked {
                                                "block:p2\nblock:p1"
                                            } else {
                                                "block:p2"
                                            }
                                            .into(),
                                        ),
                                        (PROOF_OWED, VAULT, "at") => owed.map(String::from),
                                        (LAST_LEFT, VAULT, "at") => {
                                            left.then(|| LEFT_AT.to_string())
                                        }
                                        (PROOF, VAULT, "at") => proof.map(|at| at.to_string()),
                                        (PROOF, VAULT, "clean") => proof.map(|_| flag(clean)),
                                        (HELD, PAGE, "at") => since.map(String::from),
                                        (CLOCK, PAGE | VAULT, "awake") => Some(now.to_string()),
                                        _ => panic!("no fact: {place} {subject} {name}"),
                                    }
                                };
                                let known = |file: &str| {
                                    unknown
                                        .as_ref()
                                        .and_then(Told::file)
                                        .is_none_or(|f| f.as_str() != file)
                                };
                                let at_home =
                                    matches!(own, Own::Shows | Own::Empty) && known(HOME_FILE);
                                let proven = owed.is_none()
                                    && clean
                                    && proof.is_some_and(|at| !left || at > LEFT_AT + 1_000);
                                let had_it = match &unknown {
                                    Some(Told::Closed(folder)) => {
                                        folder.is_empty() && own != Own::NoHome
                                    }
                                    Some(_) => {
                                        own != Own::NoHome && !known(HOME_FILE)
                                            || copy && !known(COPY)
                                    }
                                    None => false,
                                };
                                let (ends, held) = match unknown {
                                    None => (false, false),
                                    Some(Told::NotRead(_)) => (true, false),
                                    Some(Told::SwitchRuns(_)) => {
                                        (left && now < LEFT_AT + 60_000, false)
                                    }
                                    Some(_) => (false, since != Some("7000") || now < 67_000),
                                };
                                let ends = ends
                                    || moved
                                        && unknown.as_ref().is_some_and(|u| u.file().is_some());
                                let fits = [
                                    at_home || copy && known(COPY),
                                    line && known(OTHER),
                                    had_it || ends,
                                    marked,
                                    held,
                                    !proven,
                                    true,
                                ];
                                let answer = where_is(&super::super::page_id(PAGE), see);
                                let row = match &answer {
                                    WhereIs::At(file) => {
                                        assert_eq!(
                                            file.as_str(),
                                            if at_home { HOME_FILE } else { COPY }
                                        );
                                        0
                                    }
                                    WhereIs::LineIn(_) => 1,
                                    WhereIs::MayBeIn(Told::ListingOwed) => 5,
                                    WhereIs::MayBeIn(told) => {
                                        assert_eq!(Some(told), unknown.as_ref());
                                        if had_it || ends { 2 } else { 4 }
                                    }
                                    WhereIs::AllWent => 3,
                                    WhereIs::Gone(proof) => {
                                        assert_eq!(proof.beside(), unknown.as_ref());
                                        6
                                    }
                                };
                                assert_eq!(
                                    Some(row),
                                    fits.iter().position(|fits| *fits),
                                    "{answer:?}: {own:?} moved {moved} {unknown:?} copy {copy} line {line} marked {marked} \
                                     clean {clean} owed {owed:?} proof {proof:?} left {left} since {since:?} now {now}"
                                );
                                cases += 1;
                                answers[row] += 1;
                            }
                        }
                    }
                }
            }
        }
        println!("whereis: {cases} cases, for each row {answers:?}");
        assert!(answers.iter().all(|n| *n > 0), "{answers:?}");
    }
}
