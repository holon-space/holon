//! KEPTTOLD1987: each kept copy has exactly one notice that names it, and a
//! notice says truly which text stands.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::caseless_fold;
use holon_file_sync::notice::About;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::PageOfCopy;
use holon_file_sync::notice::What;
use holon_file_sync::record::Overruled;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::PageId;
use holon_file_sync::types::WallTime;

use super::calls::Kind;
use super::case::Action;
use super::disk::Fault;
use super::disk::SimDisk;
use super::driver::World;
use super::editors::HolonOp;
use super::editors::TextOp;
use super::format::is_org;
use super::format::read_outline;
use super::format::shown_title;
use super::oracle::typed_words;
use super::property::Start;
use super::property::run_watched;
use super::store::SimStore;

pub const COPY: &str = "KEPTTOLD1987 copy: ";
pub const SIDE: &str = "KEPTTOLD1987 side: ";
pub const OTHER_NAME: &str = "a notice of a copy is true only for the name of the page";
pub const OTHER_SPELLING: &str =
    "a notice of a copy is true only for the spelling of the name of the page";

/// The last notice of each copy that the user closed.
pub type ClosedCopies = BTreeMap<String, Closed>;

pub struct Closed {
    pub notice: Notice,
    /// What the notice said.
    pub saved: Option<WallTime>,
    pub kept_last: Option<WallTime>,
    /// The number of the start of Holon.
    pub start: u64,
    /// A rest after it had the close in the saved rows.
    pub is_saved: bool,
}

#[derive(Default)]
pub struct Dismissed {
    /// These have no notice, and need none.
    pub copies: BTreeSet<String>,
    pub wrong: Vec<String>,
}

/// At a rest: a closed notice stays closed over each start, and ends when Holon
/// keeps the copy once more.
pub fn dismissed(closed: &mut ClosedCopies, world: &World, notices: &[Notice]) -> Dismissed {
    let mut found = Dismissed::default();
    let not_saved = (notices.iter()).any(|n| matches!(n.what, What::RecordNotSaved(_)));
    let rows = &world.records.disk.kept;
    closed.retain(|at, was| {
        let last = world.kept_last.get(at).copied();
        let is_last = was.saved.is_none() || was.saved == was.kept_last;
        if world.disk.text(at).is_none()
            || !is_last
            || (last != was.kept_last && last.is_some_and(|last| last.0 != 0))
        {
            return false;
        }
        let row = rows.iter().find(|row| row.at.as_str() == at);
        let is_saved = row.is_some_and(|row| row.dismissed);
        let told = notices.iter().find_map(|n| match &n.what {
            What::KeptCopy { at: of, saved, .. } if of.as_str() == at => Some(*saved),
            _ => None,
        });
        match told {
            // The close was not saved as Holon ended, or crossed a new keep.
            Some(saved) if !was.is_saved && (was.start != world.starts || saved != was.saved) => {
                return false;
            }
            Some(_) => {
                let why = format!("{COPY}the user closed the notice of {at}, and it is back");
                found.wrong.push(why);
            }
            None if !is_saved && !not_saved => {
                let why = format!("{COPY}the closed notice of {at} comes back at the next start");
                found.wrong.push(why);
            }
            None => {
                was.is_saved = is_saved;
                found.copies.insert(at.clone());
            }
        }
        true
    });
    found
}

/// The copies without one notice of their own, and the notices of a copy that
/// is not there. `closed`: nobody can list the folder of the copy.
pub fn not_told_once<'a>(
    kept: impl IntoIterator<Item = &'a String>,
    notices: &[Notice],
    closed: impl Fn(&str) -> bool,
) -> Vec<String> {
    let kept: BTreeSet<&str> = kept.into_iter().map(String::as_str).collect();
    let named: Vec<&str> = notices
        .iter()
        .flat_map(|n| match &n.what {
            What::KeptCopy { at, .. } => std::slice::from_ref(at),
            What::GoneAtStart { copies } => copies,
            _ => &[],
        })
        .map(|at| at.as_str())
        .collect();
    let times = |at: &str| named.iter().filter(|name| **name == at).count();
    let wrong = (kept.iter())
        .filter(|at| times(at) != 1 && !closed(at))
        .map(|at| format!("{COPY}{at} has {} notices", times(at)));
    let not_there = (named.iter())
        .filter(|at| !kept.contains(*at) && !closed(at))
        .map(|at| format!("{COPY}a notice names {at}, which is not there"));
    wrong.chain(not_there).collect()
}

/// A notice that comes now and names the wrong text: it says that the text of
/// Holon stands, and the change that the core made to this page took a word of
/// it away; or it says that a text is back, and the line is not there.
/// `has_its_end`: a word of Holon that a person took out of the file, or that
/// another notice tells ([`told_elsewhere`]): this page has both changes.
pub fn wrong_side(
    notice: &Notice,
    store: &SimStore,
    disk: &SimDisk,
    has_its_end: impl Fn(&str) -> bool,
) -> Option<String> {
    if let Some((at, page)) = says_they_differ(notice) {
        let is_wrong =
            has_the_page(at, page, store, disk) && other_name(page, store, disk).is_none();
        return is_wrong.then(|| {
            let of_holon = store
                .mem
                .blocks
                .get(page)
                .map(|page| (&page.content, shown_title(page)));
            format!(
                "{SIDE}{at:?} has the words and the title of {page}, whose name and title are \
                 {of_holon:?}, and the notice says that they differ"
            )
        });
    }
    if let What::KeptCopy {
        page: Some(PageOfCopy::HasBoth(page)),
        ..
    } = &notice.what
    {
        let went: Vec<&String> = (store.took.get(page).into_iter().flatten())
            .filter(|word| !store.has_word(word) && !has_its_end(word))
            .collect();
        return (!went.is_empty()).then(|| {
            format!("{SIDE}{went:?} of Holon went from {page}, and the notice says that both stand")
        });
    }
    let About::Line(line) = &notice.about else {
        return None;
    };
    match &notice.what {
        What::Overruled(Overruled::OldText) => {
            let went: Vec<&String> = (store.took.get(line).into_iter().flatten())
                .filter(|word| !store.has_word(word))
                .collect();
            (!went.is_empty()).then(|| {
                format!(
                    "{SIDE}{went:?} of Holon went from {line}, and the notice says that Holon's \
                     text stands"
                )
            })
        }
        What::PutBack => (!store.mem.blocks.contains_key(line))
            .then(|| format!("{SIDE}{line} is told as back, and Holon does not have it")),
        _ => None,
    }
}

/// The word is in another copy than the one of `notice`, whose notice does not
/// say that its page has all of it.
pub fn told_elsewhere<'a>(
    word: &str,
    notice: &Notice,
    notices: &[Notice],
    text: impl Fn(&str) -> Option<&'a str>,
) -> bool {
    notices
        .iter()
        .filter(|n| n.about != notice.about)
        .any(|n| match &n.what {
            What::KeptCopy {
                page: Some(PageOfCopy::HasBoth(_)),
                ..
            } => false,
            What::KeptCopy { at, .. } => {
                text(at.as_str()).is_some_and(|text| typed_words(text).iter().any(|w| w == word))
            }
            _ => false,
        })
}

// All cases, not a PBT: which copy has the word, and what its notice says.
#[test]
fn a_word_is_told_elsewhere_only_in_another_copy_that_says_so() {
    let page = || PageId::parse("block:p1").expect("an id");
    let told = |at: &str, page| {
        let at = FileKey::parse(at).expect("a path");
        let what = What::KeptCopy {
            at: at.clone(),
            lost: Vec::new(),
            page,
            saved: None,
        };
        Notice {
            about: About::File(at),
            what,
            question: None,
        }
    };
    let own = told("a.outline", Some(PageOfCopy::HasBoth(page())));
    let text = |at: &str| Some(if at == "c.outline" { "- w2" } else { "- w1" });
    for (other, elsewhere) in [
        (told("a.outline", None), false),
        (told("b.outline", None), true),
        (
            told(
                "b.outline",
                Some(PageOfCopy::HasHolonsLine {
                    page: page(),
                    line: None,
                }),
            ),
            true,
        ),
        (told("b.outline", Some(PageOfCopy::HasBoth(page()))), false),
        (told("c.outline", None), false),
    ] {
        let all = [own.clone(), other];
        assert_eq!(told_elsewhere("w1", &own, &all, text), elsewhere, "{all:?}");
    }
}

/// A true notice whose copy has only another name than the page: which names.
pub fn only_the_name_differs(
    notice: &Notice,
    store: &SimStore,
    disk: &SimDisk,
) -> Option<&'static str> {
    let (at, page) = says_they_differ(notice)?;
    (has_the_page(at, page, store, disk).then(|| other_name(page, store, disk))).flatten()
}

fn says_they_differ(notice: &Notice) -> Option<(&FileKey, &PageId)> {
    match &notice.what {
        What::KeptCopy {
            at,
            page: Some(PageOfCopy::HasHolonsLine { page, .. }),
            ..
        } => Some((at, page)),
        _ => None,
    }
}

/// The copy has the words of the page, and no other title.
fn has_the_page(at: &FileKey, page: &PageId, store: &SimStore, disk: &SimDisk) -> bool {
    let copy = disk.text(at.as_str()).unwrap_or_default();
    let title = read_outline(copy).ok().and_then(|copy| copy.title);
    let of_holon = store.mem.blocks.get(page).map(shown_title);
    let of_page =
        (store.mem.blocks.values()).filter(|b| store.mem.page_of(&b.id).as_ref() == Some(page));
    let in_holon = BTreeSet::from_iter(of_page.flat_map(|b| typed_words(&b.content)));
    title.is_none_or(|title| Some(title) == of_holon)
        && BTreeSet::from_iter(typed_words(copy)) == in_holon
}

/// An org file does not show the name of its page: the file in the vault has
/// another one than the page in Holon.
fn other_name(page: &PageId, store: &SimStore, disk: &SimDisk) -> Option<&'static str> {
    let of_holon = store.mem.blocks.get(page).filter(|_| is_org())?;
    let of_holon = of_holon.content.split(' ').next()?;
    let files = disk
        .vault_files()
        .into_iter()
        .filter(|at| !at.contains(".kept-"));
    let mut of_page = files.filter(|at| {
        let outline = disk.text(at).and_then(|text| read_outline(text).ok());
        outline.is_some_and(|outline| outline.page.as_deref() == Some(page.id()))
    });
    let other = of_page.find_map(|at| {
        let name = at.rsplit('/').next()?.strip_suffix(".outline")?;
        (name != of_holon).then(|| name.to_string())
    })?;
    Some(if caseless_fold(&other) == caseless_fold(of_holon) {
        OTHER_SPELLING
    } else {
        OTHER_NAME
    })
}

fn both_change_one_word() -> Vec<Action> {
    vec![
        super::fault_cases::open(0),
        Action::Holon {
            op: HolonOp::Edit,
            at: 0,
            other: 0,
        },
        Action::Type {
            buffer: 0,
            op: TextOp::Edit,
            at: 0,
            other: 0,
        },
        super::fault_cases::save(0),
    ]
}

/// One fixed case, which the drawn ones reach by chance only: after the user
/// closed the notice of a copy, a start brings no notice.
#[test]
fn a_closed_notice_of_a_copy_stays_closed_over_a_start() {
    let more = [
        Action::Rest,
        Action::CloseCopy { at: 0 },
        Action::Rest,
        Action::Crash { back: 0 },
        Action::Rest,
    ];
    let steps = [both_change_one_word(), more.to_vec()].concat();
    run_watched(false, Start::Both, &steps, &mut |_| {}).unwrap_or_else(|e| panic!("{e}"));
}

/// One fixed case, because no drawn one fails each save of the records from the
/// first copy on: the job tries again and again, and from its first failure on
/// the copy has its one notice and no second file.
#[test]
fn a_copy_whose_row_cannot_be_saved_is_told_and_kept_once() {
    const TRIES: usize = 5;
    let end = |kind, fault| Action::ReleaseKind { kind, fault };
    let mut steps = both_change_one_word();
    let before = steps.len();
    for _ in 0..TRIES {
        steps.extend([
            end(Kind::Keep, Fault::None),
            end(Kind::SaveRecords, Fault::Never),
        ]);
    }
    let (mut step, mut tries) = (0, 0);
    run_watched(false, Start::Both, &steps, &mut |case| {
        step += 1;
        if step < before + 3 {
            return;
        }
        let files = case.world.disk.vault_files();
        let kept = Vec::from_iter(files.iter().filter(|at| at.contains(".kept-")));
        assert_eq!(kept.len(), 1, "step {step}");
        let notices = case.world.core.as_ref().expect("it runs").notices();
        let wrong = not_told_once(kept, &notices, |_| false);
        assert!(wrong.is_empty(), "step {step}: {wrong:?}");
        tries += 1;
    })
    .unwrap_or_else(|e| panic!("{e}"));
    assert!(tries >= 2 * (TRIES - 1), "{tries}");
}
