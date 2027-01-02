//! The transitions and their guards. A guard reads only the rows of its own
//! subject and of the rows they name, so its cost follows the change.

use std::sync::Arc;

use holon_net::exec::Body;
use holon_net::exec::Class;
use holon_net::exec::Content;
use holon_net::exec::NetDef;
use holon_net::exec::Output;
use holon_net::exec::Reader;
use holon_net::exec::Receiver;
use holon_net::exec::Subject;
use holon_net::exec::TransitionDef;
use holon_net::exec::Trigger;

use super::places::*;
use super::whereis::WhereIs;
use super::whereis::beside_copies;
use super::whereis::nothing_comes;
use super::whereis::read_comes;
use super::whereis::where_is;

pub const LOOK: &str = "Look";
pub const AGAIN: &str = "Again";
pub const SETTLED: &str = "Settled";
pub const SLOW_SCAN: &str = "SlowScan";
pub const SCAN: &str = "Scan";
pub const PROVE_SCAN: &str = "ProveScan";
pub const PAGE_LOST: &str = "PageLost";
pub const STARTED: &str = "Started";
pub const TAKE_IN: &str = "TakeIn";
pub const WRITE_OUT: &str = "WriteOut";
pub const TAKE_SLOT: &str = "TakeSlot";
pub const LOOK_SLOT: &str = "LookSlot";
pub const REMOVE_SLOT: &str = "RemoveSlot";
pub const SAVE_STORE: &str = "SaveStore";
pub const SAVE_RECORDS: &str = "SaveRecords";
pub const GIVE_ANSWER: &str = "GiveAnswer";
pub const FOLLOW: &str = "Follow";
pub const RECORD_ENDS: &str = "RecordEnds";

/// A slot's text is taken in once it held still for this long, or at the
/// latest this long after it first differed.
pub const SLOT_QUIET_MS: i64 = 1_000;
pub const SLOT_LATEST_MS: i64 = 5_000;
/// A text that no take-in stored this long after it came is told, whatever
/// holds it back (SLOTTOLD1987).
pub const SLOT_TOLD_MS: i64 = SLOT_LATEST_MS + 5_000;
/// A slot that held its decided text this long is removed.
pub const SLOT_KEPT_MS: i64 = 600_000;
/// A page with more slots than this, without those that a program can still
/// write into, loses the ones that were the page for the shortest time.
pub const SLOTS_OF_PAGE: usize = 60;
/// A page with this many slots waits between two writes.
pub const SLOTS_BEFORE_PAUSE: usize = 30;
pub const WRITE_PAUSE_MS: i64 = 1_000;
/// At a start: a slot that came off longer ago than this goes at once. When
/// nobody can say if a program still writes into a slot, it goes after its text
/// stood still this long. And a program that has a slot open this long is told.
pub const SLOT_OLD_WALL_MS: i64 = 86_400_000;

/// A program can rename a file in two steps, so only a listing that starts more
/// than a second after a file went proves it gone.
pub const PROOF_MS: i64 = 1_001;

type Bind = fn(&mut Reader<'_>, &Subject) -> Option<Content>;

fn text(r: &mut Reader<'_>, place: &str, s: &str, f: &str) -> Option<String> {
    r.text(place, s, f)
}

/// `at` is a time of a row of `s` itself: only its clock is written then.
fn due(r: &mut Reader<'_>, s: &str, at: &str) -> bool {
    due_ms(r, s, num(at))
}

fn due_ms(r: &mut Reader<'_>, s: &str, at: i64) -> bool {
    at <= text(r, CLOCK, s, "awake").map_or(0, |now| num(&now))
}

fn phase(r: &mut Reader<'_>) -> String {
    text(r, PHASE, VAULT, "phase").expect("the phase is written at the start")
}

fn pending(r: &mut Reader<'_>, place: &str, s: &str) -> bool {
    text(r, place, s, "pending").is_some_and(|p| p == "1")
}

fn settles(r: &mut Reader<'_>, file: &str) -> bool {
    r.present(SETTLES, file)
}

/// A follow of the file runs, or its `FollowOwed` is not written yet. The
/// marker first: a pure transition that reads a row which a running work took
/// waits for the end of this work.
fn following(r: &mut Reader<'_>, file: &str) -> bool {
    runs(r, FOLLOW, file)
        || text(r, RECORD, file, "owes").is_some_and(|o| o == "1") && !r.present(FOLLOW_OWED, file)
}

fn runs(r: &mut Reader<'_>, job: &str, s: &str) -> bool {
    r.present(&format!("{job}.Running"), s)
}

/// The calls on one slot never run at the same time.
fn slot_free(r: &mut Reader<'_>, slot: &str) -> bool {
    ![LOOK_SLOT, TAKE_SLOT, REMOVE_SLOT]
        .iter()
        .any(|job| runs(r, job, slot))
        && r.present(SLOT_FREE, slot)
}

/// The slot holds a text that no take-in decided yet.
fn slot_news(r: &mut Reader<'_>, slot: &str) -> bool {
    let seen = text(r, SLOT, slot, "seen").expect("a slot of PageSlots has its row");
    let decided = text(r, SLOT, slot, "decided").expect("a slot row has its decided text");
    seen != decided && !no_text(&seen)
}

/// The slots of a page with news are taken in in this order: the time stamp of
/// the text, the look that found it, the name.
fn save_order(r: &mut Reader<'_>, slot: &str) -> (i128, i64, String) {
    let seen = text(r, SLOT, slot, "seen").expect("a slot of PageSlots has its row");
    let first_diff =
        text(r, SLOT, slot, "first_diff").expect("a slot row has its first look with news");
    (modified_ns(&seen), num(&first_diff), slot.to_string())
}

/// The store can have gone back over the take-in of this slot.
fn compare_owed(r: &mut Reader<'_>, slot: &str) -> bool {
    text(r, SLOT, slot, "compare").expect("a slot row says if it was compared") == "1"
}

fn no_look_yet(r: &mut Reader<'_>, slot: &str) -> bool {
    text(r, SLOT, slot, "seen").is_some_and(|s| s == "unlooked")
        && planted_faults::fault!(
            "holon-file-sync::a-first-look-at-a-slot-that-hangs-holds-the-page-back",
            !pending(r, HANGS, slot),
            true
        )
}

/// The page is read only after each of its slots had a look, or its look
/// hangs, and holds no text that waits to be taken in.
fn slot_blocks(r: &mut Reader<'_>, slot: &str) -> bool {
    slot_news(r, slot) || no_look_yet(r, slot)
}

fn page_slots(r: &mut Reader<'_>, page: &str) -> Vec<String> {
    text(r, PAGE_SLOTS, page, "names")
        .map(|names| names.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// The number of the page of a record; "0": no change of it was told.
fn page_now(r: &mut Reader<'_>, page: &str) -> String {
    text(r, PAGE_NOW, page, "no")
        .filter(|no| no != NO_PAGE)
        .unwrap_or_else(|| "0".into())
}

/// A job of this subject waited for a change of what it read.
fn waited(r: &mut Reader<'_>, place: &str, s: &str, look: &str, page_no: &str) -> bool {
    if !r.present(place, s) {
        return false;
    }
    let same = planted_faults::fault!(
        "holon-file-sync::f9-a-wait-does-not-hold-what-the-row-held",
        text(r, place, s, "look").as_deref() == Some(look)
            && text(r, place, s, "page_no").as_deref() == Some(page_no),
        true
    );
    let until = text(r, place, s, "until").expect("a wait has its time");
    let damaged = text(r, place, s, "damaged").expect("a wait names its damaged page");
    let repaired =
        !damaged.is_empty() && text(r, place, s, "damaged_no") != Some(page_now(r, &damaged));
    let inputs = text(r, place, s, "inputs").expect("a wait names the pages that it waits for");
    let news = planted_faults::fault!(
        "holon-file-sync::a-job-waits-its-time-though-a-page-that-it-asked-for-changed",
        inputs.lines().any(|line| {
            let (no, page) = line.split_once(' ').expect("a number and a page");
            page_now(r, page) != no
        }),
        false
    );
    same && !repaired && !news && (until.is_empty() || !due(r, s, &until))
}

/// The page that this job will read, as far as it is known before the read,
/// and the last change of it: the page of `s`, or the one that the last try
/// found damaged.
fn reads_page(r: &mut Reader<'_>, s: &str, page: Option<String>) -> [(&'static str, String); 2] {
    let damaged = text(r, WAITED_FILE, s, "damaged").filter(|page| !page.is_empty());
    let page = damaged.or(page).unwrap_or_default();
    let no = if page.is_empty() {
        String::new()
    } else {
        page_now(r, &page)
    };
    [("reads", page), ("reads_no", no)]
}

fn look(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    (r.present(FILE_HINT, s.as_str()) && !pending(r, HANGS, s.as_str())).then(|| {
        content([
            (
                "look",
                text(r, ON_DISK, s.as_str(), "look").unwrap_or_else(|| "0".into()),
            ),
            (
                "touch",
                text(r, FILE_HINT, s.as_str(), "touch").unwrap_or_default(),
            ),
        ])
    })
}

fn timed(place: &'static str) -> impl Fn(&mut Reader<'_>, &Subject) -> Option<Content> {
    move |r, s| {
        let at = text(r, place, s.as_str(), "at")?;
        due(r, s.as_str(), &at).then(Content::new)
    }
}

fn place_of(r: &mut Reader<'_>, page: &str) -> WhereIs {
    where_is(&super::page_id(page), |place, s, name| {
        text(r, place, s, name)
    })
}

/// The page is a line of a file again. The job ends the record of its own file,
/// and the take-in of the other one waits for that.
fn is_line_again(r: &mut Reader<'_>, page: &str) -> bool {
    planted_faults::fault!(
        "holon-file-sync::the-record-of-a-page-that-is-a-line-again-stays",
        text(r, HOME, page, "file").is_some_and(|home| !home.is_empty())
            && matches!(place_of(r, page), WhereIs::LineIn(_))
            && nothing_comes(|place, s, name| text(r, place, s, name)),
        false
    )
}

/// The job of such a page lets it go, or asks when it went with all others.
fn page_went(r: &mut Reader<'_>, page: &str) -> bool {
    matches!(place_of(r, page), WhereIs::AllWent | WhereIs::Gone(_))
}

/// An open write can make its file again: a refused copy that stands beside it
/// counts only when it gets the page, else it can stay for ever. Which of the
/// two happens is known only when no other file can have the page.
fn can_be_made_again(r: &mut Reader<'_>, page: &str, own: &str) -> bool {
    match place_of(r, page) {
        WhereIs::AllWent | WhereIs::Gone(_) => true,
        WhereIs::At(file) => {
            let file = file.as_str();
            if file == own || !is_refused_copy(|place, s, name| text(r, place, s, name), file, own)
            {
                return false;
            }
            let beside = where_is(
                &super::page_id(page),
                beside_copies(own, |place, s, name| text(r, place, s, name)),
            );
            let is_line = matches!(beside, WhereIs::LineIn(_))
                && planted_faults::fault!(
                    "holon-file-sync::the-open-removal-of-a-page-that-is-a-line-never-ends-beside-its-copy",
                    nothing_comes(|place, s, name| text(r, place, s, name)),
                    false
                );
            (is_line
                || planted_faults::fault!(
                    "holon-file-sync::an-open-write-makes-its-file-again-beside-a-copy-before-the-listing",
                    matches!(beside, WhereIs::AllWent | WhereIs::Gone(_)),
                    true
                ))
                && planted_faults::fault!(
                    "holon-file-sync::an-open-write-makes-its-file-again-though-the-last-copy-gets-the-page",
                    !last_copy_gets_the_page(r, file),
                    true
                )
        }
        WhereIs::LineIn(_) => planted_faults::fault!(
            "holon-file-sync::the-open-removal-of-a-page-that-is-a-line-never-ends",
            nothing_comes(|place, s, name| text(r, place, s, name)),
            false
        ),
        WhereIs::MayBeIn(_) => false,
    }
}

/// The text at the path of a page names no page any more: a program can have
/// put the text with the id into another file, which is taken in first.
fn id_can_be_elsewhere(r: &mut Reader<'_>, file: &str, page: &str) -> bool {
    if text(r, ON_DISK, file, "page").is_none_or(|named| !named.is_empty()) {
        return false;
    }
    let others = text(r, SHOWN, page, "files").unwrap_or_default();
    new_file_comes(r)
        || others.lines().any(|other| {
            other != file
                && r.present(LISTED, other)
                && (!r.present(RECORD, other) || copy_gets_the_page(r, other, file))
                && !pending(r, HANGS, other)
                && planted_faults::fault!(
                    "holon-file-sync::a-text-without-an-id-waits-for-a-file-that-nobody-can-read",
                    !matches!(
                        text(r, ON_DISK, other, "seen").as_deref(),
                        Some("unreadable" | "nofolder")
                    ),
                    true
                )
        })
}

/// The file of the page went, and a text without an id came to its path: the
/// refused copy has the page then. Only while its job can start.
fn copy_gets_the_page(r: &mut Reader<'_>, copy: &str, file: &str) -> bool {
    went(|place, s, name| text(r, place, s, name), file)
        && text(r, RECORD, copy, "beside").as_deref() == Some(file)
        && last_copy_gets_the_page(r, copy)
}

/// The take-in of the refused copy gives it the page, so no open write makes
/// the file of the page again.
fn last_copy_gets_the_page(r: &mut Reader<'_>, copy: &str) -> bool {
    copy_alone(r, copy) && !refused_though_alone(r, copy)
}

/// A file that no look read yet can have an id that another text lost.
fn new_file_comes(r: &mut Reader<'_>) -> bool {
    // Not while a folder is closed: that can stay so.
    let listing_comes = text(r, PROOF_OWED, VAULT, "at").is_some_and(|at| !at.is_empty());
    listing_comes
        || planted_faults::fault!(
            "holon-file-sync::a-text-without-an-id-is-taken-in-before-a-new-file-was-read",
            read_comes(|place, s, name| text(r, place, s, name)),
            false
        )
}

/// The page has another file, and the save of its record did not end. A job
/// that starts now does not know that record, so it cannot end it.
fn home_is_unsaved(r: &mut Reader<'_>, page: &str, file: &str) -> bool {
    let home = text(r, HOME, page, "file").filter(|home| !home.is_empty() && home != file);
    planted_faults::fault!(
        "holon-file-sync::a-file-is-taken-in-before-the-other-file-of-its-page-is-saved",
        home.is_some_and(|home| pending(r, UNSAVED, &home)),
        false
    )
}

/// The home of the page went. A listing or a look that comes can find its
/// placeholder, or the file under its new name.
fn home_can_be_elsewhere(r: &mut Reader<'_>, page: &str, file: &str) -> bool {
    let home = text(r, HOME, page, "file").filter(|home| !home.is_empty() && home != file);
    planted_faults::fault!(
        "holon-file-sync::a-copy-is-taken-in-before-the-listing-after-its-file-went",
        home.is_some_and(|home| text(r, ON_DISK, &home, "seen").as_deref() == Some("gone"))
            && planted_faults::fault!(
                "holon-file-sync::a-file-with-a-new-name-waits-for-ever",
                new_file_comes(r),
                true
            ),
        false
    )
}

/// The write of the home did not end, or nobody saw yet what it took off. The
/// text that came off tells whether a person gave the home the name of `file`
/// (EXCHANGEINWRITE1987).
fn home_is_written(r: &mut Reader<'_>, page: &str, file: &str) -> bool {
    let Some(home) = text(r, HOME, page, "file").filter(|home| !home.is_empty() && home != file)
    else {
        return false;
    };
    let is_there = text(r, ON_DISK, &home, "page").as_deref() == Some(page);
    // The record of the home gets its open write only at the end of the job.
    let hangs = text(r, HANGS, &home, "write").as_deref() == Some("1");
    let refused = text(r, RECORD, &home, "refused_saw").is_some_and(|saw| !saw.is_empty());
    let open = text(r, RECORD, &home, "open").as_deref() == Some("1") && !refused;
    let unlooked = (page_slots(r, page).iter())
        .any(|slot| text(r, SLOT, slot, "seen").as_deref() == Some("unlooked"));
    planted_faults::fault!(
        "holon-file-sync::a-second-file-is-refused-while-the-write-of-its-home-hangs",
        (open || hangs) && is_there,
        false
    ) || planted_faults::fault!(
        "holon-file-sync::a-second-file-is-refused-before-the-slot-of-its-page-had-a-look",
        unlooked && is_there,
        false
    )
}

/// The last take-in knew that the copy is alone and refused it beside the text
/// that is at the home now, for example a damaged one.
fn refused_though_alone(r: &mut Reader<'_>, copy: &str) -> bool {
    planted_faults::fault!(
        "holon-file-sync::a-copy-that-is-refused-though-it-is-alone-is-decided-without-end",
        text(r, RECORD, copy, "refused_alone").as_deref() == Some("1")
            && !wait_ended(|place, s, name| text(r, place, s, name), copy),
        false
    )
}

/// A refused copy is the file that gets its page: no other one is left, or only
/// further copies.
fn copy_alone(r: &mut Reader<'_>, file: &str) -> bool {
    let Some(home) = text(r, RECORD, file, "beside").filter(|home| !home.is_empty()) else {
        return false;
    };
    let page = page_of_copy(|place, s, name| text(r, place, s, name), file);
    !lost_its_id(|place, s, name| text(r, place, s, name), &home)
        && matches!(place_of(r, &page), WhereIs::At(at) if at.as_str() == file)
        && planted_faults::fault!(
            "holon-file-sync::a-copy-is-alone-before-the-listing-proves-it",
            match where_is(
                &super::page_id(&page),
                beside_copies(file, |place, s, name| text(r, place, s, name))
            ) {
                WhereIs::AllWent | WhereIs::Gone(_) => true,
                WhereIs::LineIn(_) => copy_of_a_line_is_alone(r),
                WhereIs::At(_) | WhereIs::MayBeIn(_) => false,
            },
            true
        )
}

/// The page of the copy is a line, so the copy waits for no other file.
fn copy_of_a_line_is_alone(r: &mut Reader<'_>) -> bool {
    planted_faults::fault!(
        "holon-file-sync::a-refused-copy-of-a-page-that-is-a-line-never-gets-the-page",
        nothing_comes(|place, s, name| text(r, place, s, name)),
        false
    )
}

fn before(r: &mut Reader<'_>, file: &str) -> Option<String> {
    let read = read_before(|place, s, name| text(r, place, s, name), file)?;
    // The open write of Holon took the file off, so its slot has the last text.
    // The slot waits for that write.
    let page = text(r, RECORD, file, "page").unwrap_or_default();
    let in_slot = text(r, RECORD, file, "open").as_deref() == Some("1")
        && text(r, ON_DISK, file, "seen")? == "gone"
        && page_slots(r, &page).iter().any(|slot| {
            slot_blocks(r, slot)
                || text(r, SLOT, slot, "seen").is_some_and(|seen| same_text(&seen, &read))
        });
    planted_faults::fault!(
        "holon-file-sync::a-text-that-was-read-holds-back-the-write-that-took-it-off",
        !in_slot,
        true
    )
    .then_some(read)
}

/// Only a look at the slot tells whether the write took the text off that was
/// read, or a person did.
fn slot_can_have_it(r: &mut Reader<'_>, page: &str, file: &str) -> bool {
    read_before(|place, s, name| text(r, place, s, name), file).is_some()
        && page_slots(r, page).iter().any(|slot| no_look_yet(r, slot))
}

fn take_in(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let file = s.as_str();
    let seen = text(r, ON_DISK, file, "seen")?;
    if matches!(seen.as_str(), "nofolder" | "unreadable") {
        return None;
    }
    // What is at the path now is taken in after it.
    let before = before(r, file);
    let without_id = before.is_some() && text(r, ON_DISK, file, "before_page")?.is_empty();
    let seen = before.clone().unwrap_or(seen);
    if pending(r, UNSAVED, file)
        || pending(r, HANGS, file)
        || settles(r, file)
        || following(r, file)
    {
        return None;
    }
    // Until each file had its look, a line cut from this file can stand in a
    // file that nobody read. And of two files with one id that no record knows,
    // the first in the order of the paths keeps it, on each device.
    if planted_faults::fault!(
        "holon-file-sync::a-file-is-taken-in-before-the-first-looks-ended",
        phase(r) == "start",
        false
    ) {
        return None;
    }
    let answer_waits = pending(r, ANSWER, file);
    let refusal_goes = seen == "gone"
        && text(r, RECORD, file, "base").as_deref() == Some("none")
        && text(r, RECORD, file, "refused_saw").is_some_and(|saw| !saw.is_empty());
    let alone = copy_alone(r, file);
    let ended = wait_ended(|place, s, name| text(r, place, s, name), file)
        || !lines_are_refused(&mut |place, s, name| text(r, place, s, name), file)
            && text(r, RECORD, file, "waits_until")
                .is_some_and(|until| !until.is_empty() && due(r, file, &until));
    let page = if r.present(RECORD, file) {
        let base = text(r, RECORD, file, "base")?;
        let open = text(r, RECORD, file, "open")? == "1";
        let marked = text(r, RECORD, file, "marked")? == "1";
        let refused_saw = text(r, RECORD, file, "refused_saw")?;
        // Only the take-in of another text ends the wait of an answer that
        // cannot be carried out.
        // A refused text whose file went needs its copy.
        let refused = planted_faults::fault!(
            "holon-file-sync::a-text-that-was-refused-goes-with-its-file-before-the-rest",
            before.is_none(),
            true
        ) && shows_refused(&refused_saw, &seen);
        if answer_waits
            && planted_faults::fault!(
                "holon-file-sync::an-answer-that-waits-holds-back-the-take-in-of-another-text",
                refused,
                true
            )
        {
            return None;
        }
        // While an answer waits, the take-in of the last sync ends the refusal
        // of another text, once.
        let decides = open
            || marked
            || ended
            || planted_faults::fault!(
                "holon-file-sync::an-answer-waits-without-end-beside-the-text-of-the-last-sync",
                answer_waits && !refused_saw.is_empty(),
                false
            )
            // Its record goes, so the page has no file again.
            || planted_faults::fault!(
                "holon-file-sync::a-refused-file-that-is-gone-is-not-taken-in",
                refusal_goes,
                false
            );
        // Without a text there is nothing to take in; an open write makes the
        // file again.
        if seen == "gone" && open || at_base(&seen, &base) && !decides {
            return None;
        }
        let page = text(r, RECORD, file, "page")?;
        let refused_page = num(&text(r, RECORD, file, "refused_page")?);
        let page_moved = planted_faults::fault!(
            "holon-file-sync::a-refused-text-is-not-decided-again-when-its-page-changes",
            refused_page < num(&page_now(r, &page)),
            false
        );
        if refused && !page_moved && !ended && !last_copy_gets_the_page(r, file) {
            return None;
        }
        if seen != "gone"
            && (before.is_none() || without_id)
            && planted_faults::fault!(
                "holon-file-sync::a-text-without-an-id-is-taken-in-before-the-file-that-has-the-id",
                id_can_be_elsewhere(r, file, &page),
                false
            )
        {
            return None;
        }
        Some(page)
    } else {
        if answer_waits || before.is_none() && (seen == "gone" || !r.present(LISTED, file)) {
            return None;
        }
        // The file can have another path now, and no id tells it.
        if without_id
            && planted_faults::fault!(
                "holon-file-sync::a-text-without-an-id-is-a-new-page-before-its-file-is-looked-for",
                !nothing_comes(|place, s, name| text(r, place, s, name)),
                false
            )
        {
            return None;
        }
        None
    };
    let look = match &before {
        Some(before) => before.clone(),
        None => text(r, ON_DISK, file, "look")?,
    };
    let page_no = match &page {
        Some(page) => page_now(r, page),
        None => "0".into(),
    };
    if waited(r, WAITED_FILE, file, &look, &page_no) {
        return None;
    }
    // The job reads the page that the text names.
    let named = match &before {
        Some(_) => text(r, ON_DISK, file, "before_page").filter(|page| !page.is_empty()),
        None => text(r, ON_DISK, file, "page").filter(|page| !page.is_empty()),
    };
    let known = page.is_some();
    if let Some(page) = named.as_ref().or(page.as_ref())
        && (home_is_unsaved(r, page, file) || home_is_written(r, page, file))
    {
        return None;
    }
    if let Some(page) = &named
        && !known
        && home_can_be_elsewhere(r, page, file)
    {
        return None;
    }
    if let Some(page) = named.or(page.clone())
        && (known || has_file(r, &page))
    {
        for slot in page_slots(r, &page) {
            if planted_faults::fault!(
                "holon-file-sync::f56-the-page-is-read-while-the-text-of-a-slot-is-not-taken-in",
                slot_blocks(r, &slot),
                false
            ) {
                return None;
            }
        }
    }
    // A program that saves by a delete and a create takes it away for a moment.
    if refusal_goes
        && planted_faults::fault!(
            "holon-file-sync::a-refusal-ends-while-its-file-is-away-for-a-moment",
            !nothing_comes(|place, s, name| text(r, place, s, name)),
            false
        )
    {
        return None;
    }
    let reads = reads_page(r, file, page);
    Some(super::with(
        content([("look", look), ("page_no", page_no), ("alone", flag(alone))]),
        reads,
    ))
}

fn write_out(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let page = s.as_str();
    let page_no = text(r, PAGE_NOW, page, "no").filter(|no| no != NO_PAGE)?;
    let home = text(r, HOME, page, "file").filter(|f| !f.is_empty());
    let stays_without = planted_faults::fault!(
        "holon-file-sync::a-page-that-lost-its-file-gets-a-new-one-at-once",
        pending(r, NO_FILE, page),
        false
    );
    // A refused file also gives its page a home.
    if stays_without
        && planted_faults::fault!(
            "holon-file-sync::a-page-that-stays-without-a-file-gets-one-when-a-refused-file-goes",
            true,
            home.is_none()
        )
    {
        return None;
    }
    if home.is_none()
        && planted_faults::fault!(
            "holon-file-sync::the-page-of-a-recipe-that-nobody-read-gets-a-file-of-its-own",
            is_of_only_read(|place, s, name| text(r, place, s, name), page),
            false
        )
    {
        return None;
    }
    let mut alone = false;
    let mut can_come = false;
    let mut synced = String::new();
    let look = match home.clone() {
        Some(file) => {
            let open = text(r, RECORD, &file, "open")? == "1";
            let marked = text(r, RECORD, &file, "marked")? == "1";
            let taken = num(&text(r, RECORD, &file, "taken")?);
            let refused_page = num(&text(r, RECORD, &file, "refused_page")?);
            let refused_saw = text(r, RECORD, &file, "refused_saw")?;
            let now = num(&page_no);
            let base = text(r, RECORD, &file, "base")?;
            let seen = text(r, ON_DISK, &file, "seen")?;
            synced = pages_synced(|place, s, name| text(r, place, s, name), &file);
            let due = if open {
                seen == "gone"
            } else {
                !marked && (taken < now || !synced.is_empty()) && at_base(&seen, &base)
            };
            if !due
                || refused_page >= now
                    && refusal_counts(&refused_saw, &seen)
                    && !path_wait_ended(&synced)
                || before(r, &file).is_some()
                || planted_faults::fault!(
                    "holon-file-sync::an-open-write-goes-on-before-the-look-at-the-slot-that-can-have-a-text-that-was-read",
                    slot_can_have_it(r, page, &file),
                    false
                )
                || pending(r, UNSAVED, &file)
                || pending(r, HANGS, &file)
                // Its first write, from before it had a file.
                || pending(r, HANGS, page)
                || settles(r, &file)
                || following(r, &file)
            {
                return None;
            }
            alone = open && can_be_made_again(r, page, &file);
            can_come = open && !place_of(r, page).is_nowhere();
            text(r, ON_DISK, &file, "look")?
        }
        None => {
            let none_left = planted_faults::fault!(
                "holon-file-sync::a-new-page-gets-a-file-in-an-emptied-vault",
                pending(r, NONE_LEFT, VAULT),
                false
            );
            if pending(r, HANGS, page) || none_left {
                return None;
            }
            if let Some(path) = text(r, WAITED_PAGE, page, "path").filter(|p| !p.is_empty()) {
                synced = planted_faults::fault!(
                    "holon-file-sync::a-page-waits-for-ever-for-a-file-that-nobody-could-read",
                    path_shows(|place, s, name| text(r, place, s, name), &path),
                    text(r, WAITED_PAGE, page, "synced").unwrap_or_default()
                );
            }
            "0".into()
        }
    };
    if planted_faults::fault!(
        "holon-file-sync::f73-the-next-write-waits-until-the-slot-is-removed",
        false,
        page_slots(r, page)
            .iter()
            .any(|slot| text(r, SLOT, slot, "removed").is_some_and(|x| x == "0"))
    ) {
        return None;
    }
    let many = planted_faults::fault!(
        "holon-file-sync::f80-a-page-with-fewer-than-30-slots-waits-for-the-second-between-two-writes",
        page_slots(r, page).len() >= SLOTS_BEFORE_PAUSE,
        true
    );
    let goes_on = planted_faults::fault!(
        "holon-file-sync::f91-a-write-at-a-stop-waits-for-the-second-of-a-page-with-30-slots-or-more",
        phase(r) == "stopping",
        false
    );
    if many
        && !goes_on
        && let Some(last) = text(r, LAST_WRITE, page, "at")
        && !due_ms(r, page, num(&last) + WRITE_PAUSE_MS)
    {
        return None;
    }
    let same_file = planted_faults::fault!(
        "holon-file-sync::a-wait-of-a-page-holds-in-another-file",
        text(r, WAITED_PAGE, page, "file").as_deref() == Some(home.as_deref().unwrap_or_default()),
        true
    );
    if same_file
        && waited(r, WAITED_PAGE, page, &look, &page_no)
        && text(r, WAITED_PAGE, page, "synced").as_ref() == Some(&synced)
        && !(alone && waits_alone(r, page))
        && !none_can_come_now(r, WAITED_PAGE, page)
    {
        return None;
    }
    Some(content([
        ("can_come", flag(can_come)),
        ("look", look),
        ("page_no", page_no),
        ("alone", flag(alone)),
        ("synced", synced),
    ]))
}

/// The write of the page found its path free, and nothing proved then that no
/// other file has the page.
fn waits_alone(r: &mut Reader<'_>, page: &str) -> bool {
    text(r, WAITED_PAGE, page, "alone").as_deref() == Some("0")
}

fn prove_scan(r: &mut Reader<'_>, _: &Subject) -> Option<Content> {
    let at = text(r, PROOF_OWED, VAULT, "at").filter(|at| !at.is_empty())?;
    let left = text(r, LAST_LEFT, VAULT, "at").expect("only a file that went owes a proof");
    (due(r, VAULT, &at)
        && planted_faults::fault!(
            "holon-file-sync::a-listing-in-the-middle-of-a-rename-proves-a-page-gone",
            due_ms(r, VAULT, num(&left) + PROOF_MS),
            true
        )
        && !pending(r, RETRY_HANGS, VAULT))
    .then(Content::new)
}

/// The file that the page lost. `None`: the page has a file, or the store has
/// to lose the page and something else is at the path now.
fn lost_file(r: &mut Reader<'_>, page: &str) -> Option<String> {
    if let Some(file) = text(r, HOME, page, "file").filter(|f| !f.is_empty()) {
        // A file that was only refused never was the file of the page.
        let lost = planted_faults::fault!(
            "holon-file-sync::a-page-goes-when-another-one-was-put-over-its-file",
            text(r, ON_DISK, &file, "seen")? == "gone",
            true
        ) && text(r, RECORD, &file, "base")? != "none"
            && text(r, RECORD, &file, "open")? != "1"
            && before(r, &file).is_none();
        return lost.then_some(file);
    }
    let owed = planted_faults::fault!(
        "holon-file-sync::a-page-whose-record-ended-stays-in-the-store-for-ever",
        pending(r, NO_FILE, page),
        false
    );
    let file = owed.then(|| text(r, NO_FILE, page, "at")).flatten()?;
    let free = file.is_empty()
        || planted_faults::fault!(
            "holon-file-sync::a-page-is-tried-each-5-seconds-while-its-path-holds-a-text-without-a-page",
            text(r, ON_DISK, &file, "seen").is_none_or(|seen| seen == "gone")
                || text(r, ON_DISK, &file, "page").is_some_and(|other| !other.is_empty()),
            true
        );
    free.then_some(file)
}

/// The look of a job that finds only the row of a page without a file. Its wait
/// does not hold when the page gets a file and loses that one too.
fn row_look() -> &'static str {
    planted_faults::fault!(
        "holon-file-sync::the-wait-of-a-page-without-a-file-holds-the-next-loss-of-its-file",
        "row",
        "gone"
    )
}

/// The look of the job for a page that lost the file `at`.
pub(super) fn loss_look(at: &str) -> &'static str {
    if at.is_empty() { row_look() } else { "gone" }
}

pub(super) const FREE_LOOK: &str = "free";

/// The look of the job for a replaced page. Its wait does not hold when the
/// file of the other page left the path (FILEAGAINWHENFREE1987).
fn replaced_look(r: &mut Reader<'_>, page: &str) -> &'static str {
    let taken = text(r, NO_FILE, page, "taken").filter(|at| !at.is_empty());
    let free = taken.is_some_and(|at| {
        text(r, ON_DISK, &at, "seen").is_none_or(|seen| seen == "gone")
            && place_of(r, page).is_gone_for_sure()
    });
    if free { FREE_LOOK } else { row_look() }
}

/// The store lacks the page, and the job kept what knows of the deletion while
/// a file could still come: that wait ends when none can.
fn loss_waited(r: &mut Reader<'_>, page: &str, look: &str, page_no: &str) -> bool {
    !none_can_come_now(r, WAITED_LOST, page) && waited(r, WAITED_LOST, page, look, page_no)
}

fn none_can_come_now(r: &mut Reader<'_>, waits: &str, page: &str) -> bool {
    text(r, waits, page, "can_come").as_deref() == Some("1")
        && planted_faults::fault!(
            "holon-file-sync::the-row-of-a-deleted-page-stays-after-its-last-place-was-read",
            place_of(r, page).is_nowhere(),
            false
        )
}

/// No file of the page is left.
fn page_lost(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let page = s.as_str();
    let file = lost_file(r, page)?;
    // The page stays, so the job only ends its row when the store lost it.
    if file.is_empty() {
        let page_no = page_now(r, page);
        let look = replaced_look(r, page);
        // A write of the page that hangs holds back no question to the store.
        let writes = planted_faults::fault!(
            "holon-file-sync::a-replaced-page-is-not-told-while-its-first-write-hangs",
            text(r, HANGS, page, "write").as_deref() == Some("1"),
            false
        );
        let waits = pending(r, UNSAVED, page)
            || pending(r, HANGS, page) && !writes
            || loss_waited(r, page, look, &page_no);
        // The file of a replaced page can have a new name that no look found
        // yet, and the row has the text of the last sync.
        let gone = planted_faults::fault!(
            "holon-file-sync::the-row-of-a-replaced-page-ends-before-its-new-file-can-be-known",
            text(r, NO_FILE, page, "replaced")? == "0" || page_went(r, page),
            true
        );
        return (!waits && gone).then(|| lost(r, page, look, page_no));
    }
    if r.present(FILE_HINT, &file)
        || pending(r, UNSAVED, &file)
        || pending(r, HANGS, &file)
        || pending(r, HANGS, page)
        || settles(r, &file)
        || following(r, &file)
    {
        return None;
    }
    let slot = planted_faults::fault!(
        "holon-file-sync::a-page-goes-while-a-text-of-it-waits-in-a-slot",
        page_slots(r, page).iter().any(|slot| slot_blocks(r, slot)),
        false
    );
    let page_no = page_now(r, page);
    // Not the number of the look: a take-in that finds no file raises it, and
    // the end of this job starts that take-in again.
    if slot || loss_waited(r, page, "gone", &page_no) {
        return None;
    }
    let goes = (page_went(r, page) || is_line_again(r, page))
        && !other_slot_can_hold(r, page)
        && planted_faults::fault!(
            "holon-file-sync::a-page-goes-before-a-file-that-shows-a-moved-line-again-is-taken-in",
            !shows_moved_line(r),
            true
        );
    goes.then(|| lost(r, page, "gone", page_no))
}

/// A file shows its last sync again, with a line that another take-in moved
/// out of it. Its take-in puts the line back, so no page takes the line along
/// before (SHOWNLINESTAYS1987). A refusal and a call that hangs hold nothing
/// back: a deletion never waits for ever.
fn shows_moved_line(r: &mut Reader<'_>) -> bool {
    let files = text(r, MOVED_LINES, VAULT, "files").unwrap_or_default();
    files.lines().any(|file| {
        let refused = text(r, RECORD, file, "refused_saw").is_some_and(|saw| !saw.is_empty());
        let base = text(r, RECORD, file, "base").unwrap_or_default();
        text(r, RECORD, file, "moved").as_deref() == Some("1")
            && !refused
            && !pending(r, HANGS, file)
            && text(r, ON_DISK, file, "seen").is_some_and(|seen| at_base(&seen, &base))
    })
}

/// The file of the page can have come off the path of another page, and a job
/// reads this text soon.
fn other_slot_can_hold(r: &mut Reader<'_>, page: &str) -> bool {
    planted_faults::fault!(
        "holon-file-sync::a-page-goes-before-the-slots-of-other-pages-were-read",
        text(r, NOT_KNOWN, VAULT, "holders").is_some_and(|holders| {
            // The mark of a page that went with all others is from before the
            // start.
            let Some(proof) = text(r, PROOF, VAULT, "at") else {
                return true;
            };
            let proof = num(&proof);
            (CanHold::of_page(&holders, page, proof).iter()).any(|h| {
                planted_faults::fault!(
                    "holon-file-sync::a-page-waits-for-ever-for-a-slot-that-nobody-can-read",
                    is_read_soon(r, &h.name),
                    true
                )
            })
        }),
        false
    )
}

/// Not when nobody can read the slot, when its text names no page and does not
/// change, or when a call hangs: a deletion never waits for ever
/// (SLOTUNREAD1987).
fn is_read_soon(r: &mut Reader<'_>, slot: &str) -> bool {
    if !r.present(SLOT, slot) {
        return false;
    }
    let file = file_of_slot(r, slot).expect("a slot row has its file");
    let seen = text(r, SLOT, slot, "seen").expect("a slot row says what a look saw");
    let refused = text(r, WAITED_FILE, slot, "until").as_deref() == Some("")
        && waited(r, WAITED_FILE, slot, &seen, "0");
    no_look_yet(r, slot)
        || slot_news(r, slot) && !refused && !pending(r, HANGS, slot) && !pending(r, HANGS, &file)
}

fn lost(r: &mut Reader<'_>, page: &str, look: &str, page_no: String) -> Content {
    content([
        ("can_come", flag(!place_of(r, page).is_nowhere())),
        ("look", look.into()),
        ("page_no", page_no.clone()),
        ("reads", page.to_string()),
        ("reads_no", page_no),
    ])
}

/// The next write of the page makes its file again: nothing is at the path, and
/// the write was neither refused nor waits for a change.
fn file_comes_back(r: &mut Reader<'_>, page: &str, file: &str) -> bool {
    let seen = text(r, ON_DISK, file, "seen");
    let page_no = page_now(r, page);
    // A removal makes no file, and its record can wait for a file that hangs.
    let removes = planted_faults::fault!(
        "holon-file-sync::a-text-that-a-removal-took-off-waits-for-the-file-to-come-back",
        text(r, RECORD, file, "removes").as_deref() == Some("1"),
        false
    );
    !removes
        && text(r, RECORD, file, "open").as_deref() == Some("1")
        && text(r, RECORD, file, "page").as_deref() == Some(page)
        && seen.is_none_or(|seen| seen == "gone")
        && text(r, RECORD, file, "refused_page").is_some_and(|no| num(&no) < num(&page_no))
        && !(text(r, WAITED_PAGE, page, "until").as_deref() == Some("")
            // The proof comes, or a file that names the page.
            && !(waits_alone(r, page) && !shown_in_a_file(r, page))
            && text(r, ON_DISK, file, "look")
                .is_some_and(|look| waited(r, WAITED_PAGE, page, &look, &page_no)))
}

fn take_slot(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let slot = s.as_str();
    if !r.present(SLOT, slot)
        || text(r, SLOT, slot, "removed")? == "1"
        || no_text(&text(r, SLOT, slot, "seen")?)
        || !slot_free(r, slot)
    {
        return None;
    }
    let news = slot_news(r, slot);
    if !news && !compare_owed(r, slot) {
        return None;
    }
    let file = file_of_slot(r, slot)?;
    if pending(r, UNSAVED, &file) || pending(r, HANGS, &file) || following(r, &file) {
        return None;
    }
    let seen = text(r, SLOT, slot, "seen")?;
    if waited(r, WAITED_FILE, slot, &seen, "0") {
        return None;
    }
    let first_diff = num(&text(r, SLOT, slot, "first_diff")?);
    let page = text(r, SLOT, slot, "page")?;
    // An open removal puts no text back. Its end waits for a listing of the
    // whole vault, which a closed folder can hold back for ever.
    let no_write_comes = planted_faults::fault!(
        "holon-file-sync::a-text-of-a-deleted-page-waits-for-a-folder-that-nobody-can-read",
        text(r, RECORD, &file, "removes").as_deref() == Some("1")
            && due_ms(r, slot, first_diff + SLOT_LATEST_MS),
        false
    );
    // A store that lost the page would get it with the lines of the slot alone,
    // and the write would put that page into the file.
    if planted_faults::fault!(
        "holon-file-sync::a-slot-is-taken-in-before-the-file-of-its-page-comes-back",
        !no_write_comes && file_comes_back(r, &page, &file),
        false
    ) {
        return None;
    }
    // The take-in of the other file waits for this slot, so only its look
    // counts.
    if planted_faults::fault!(
        "holon-file-sync::a-slot-text-that-lost-its-id-is-taken-in-before-a-new-file-was-read",
        text(r, SLOT, slot, "lost_id")? == "1" && new_file_comes(r),
        false
    ) {
        return None;
    }
    let own = save_order(r, slot);
    for other in page_slots(r, &page) {
        // An older save can be in it.
        if planted_faults::fault!(
            "holon-file-sync::a-slot-is-taken-in-before-the-first-look-at-another-one",
            no_look_yet(r, &other),
            false
        ) {
            return None;
        }
        if other != slot && slot_news(r, &other) {
            let before = save_order(r, &other) < own;
            if planted_faults::fault!(
                "holon-file-sync::f82-of-two-slots-with-a-new-text-the-newer-one-is-taken-in-first",
                before,
                !before
            ) {
                return None;
            }
        }
    }
    let since = num(&text(r, SLOT, slot, "since")?);
    (!news
        || planted_faults::fault!(
            "holon-file-sync::f77-a-slot-is-taken-in-at-each-look",
            due_ms(r, slot, since + SLOT_QUIET_MS),
            true
        )
        || planted_faults::fault!(
            "holon-file-sync::f78-the-wait-of-takeslot-has-no-end",
            due_ms(r, slot, first_diff + SLOT_LATEST_MS),
            false
        ))
    .then(|| super::with(content([("seen", seen)]), reads_page(r, slot, Some(page))))
}

/// The file of the page of a slot. A page without a file: the path where the
/// slot came off.
fn file_of_slot(r: &mut Reader<'_>, slot: &str) -> Option<String> {
    let page = text(r, SLOT, slot, "page")?;
    let home = text(r, HOME, &page, "file").filter(|f| !f.is_empty());
    home.or_else(|| text(r, SLOT, slot, "file"))
}

fn look_slot(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let slot = s.as_str();
    let at = text(r, SLOT, slot, "look_at")?;
    let due = planted_faults::fault!(
        "holon-file-sync::f3-the-text-that-came-off-is-not-looked-at",
        due(r, slot, &at),
        false
    );
    let free = planted_faults::fault!(
        "holon-file-sync::a-look-runs-beside-a-removal",
        slot_free(r, slot),
        true
    );
    // The take-in reads the slot itself. A look would take the slot out of its
    // line, and slots that change all the time could go before it for ever.
    let in_line = planted_faults::fault!(
        "holon-file-sync::a-slot-that-waits-for-its-take-in-is-looked-at",
        text(r, "SlotOwed", slot, "line").is_some_and(|line| !line.is_empty()),
        false
    );
    if text(r, SLOT, slot, "removed")? == "1" || !due || !free || in_line {
        return None;
    }
    Some(content([("text", text(r, SLOT, slot, "look_text")?)]))
}

/// The file of the page was not written since the store has the text of the
/// slot. A page without a file or a record gets no write that ends this wait.
fn page_lacks(r: &mut Reader<'_>, slot: &str) -> bool {
    let page = text(r, SLOT, slot, "page").expect("a slot row names its page");
    let needs = num(&text(r, SLOT, slot, "needs_page").expect("a slot row has its page number"));
    let Some(now) = text(r, PAGE_NOW, &page, "no").filter(|no| no != NO_PAGE) else {
        return false;
    };
    let Some(file) = text(r, HOME, &page, "file").filter(|f| !f.is_empty()) else {
        return false;
    };
    // A page that comes back counts its changes from 1 again.
    text(r, RECORD, &file, "taken").is_some_and(|taken| num(&taken) < needs.min(num(&now)))
}

/// The slot holds the file of another page, and this page has no file yet.
fn waits_for_its_file(r: &mut Reader<'_>, slot: &str) -> bool {
    let page = text(r, SLOT, slot, "holds").expect("a slot row says what it holds");
    let in_store = text(r, PAGE_NOW, &page, "no").is_some_and(|no| no != NO_PAGE);
    if !in_store {
        return false;
    }
    let Some(file) = text(r, HOME, &page, "file").filter(|f| !f.is_empty()) else {
        // The user is asked about a page that stays without a file.
        return !(pending(r, NO_FILE, &page)
            && text(r, NO_FILE, &page, "at").is_some_and(|at| at.is_empty()));
    };
    let there = text(r, ON_DISK, &file, "seen").is_some_and(|seen| seen != "gone");
    let written = text(r, RECORD, &file, "base").is_some_and(|base| base != "none")
        && text(r, RECORD, &file, "open").is_some_and(|open| open != "1");
    !(there && written) || r.present(FILE_HINT, &file) || pending(r, HANGS, &file)
}

fn remove_slot(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let slot = s.as_str();
    let free = planted_faults::fault!(
        "holon-file-sync::a-removal-runs-beside-a-look",
        slot_free(r, slot),
        true
    );
    if text(r, SLOT, slot, "removed")? == "1" || !free {
        return None;
    }
    let seen = text(r, SLOT, slot, "seen")?;
    if seen != text(r, SLOT, slot, "decided")? {
        return None;
    }
    if planted_faults::fault!(
        "holon-file-sync::a-slot-goes-before-it-is-compared-with-the-store-of-now",
        compare_owed(r, slot),
        false
    ) {
        return None;
    }
    let file = file_of_slot(r, slot)?;
    let retry_at = text(r, SLOT, slot, "retry_at")?;
    if pending(r, UNSAVED, &file) || pending(r, HANGS, &file) || !due(r, slot, &retry_at) {
        return None;
    }
    // Its text is the proof that the exchange landed.
    if planted_faults::fault!(
        "holon-file-sync::the-slot-of-an-open-write-goes-before-its-end",
        text(r, RECORD, &file, "open_slot").is_some_and(|open| open == slot),
        false
    ) {
        return None;
    }
    if planted_faults::fault!(
        "holon-file-sync::a-slot-goes-before-the-page-file-has-its-text",
        page_lacks(r, slot),
        false
    ) {
        return None;
    }
    if planted_faults::fault!(
        "holon-file-sync::a-slot-goes-before-the-page-of-its-text-has-a-file",
        waits_for_its_file(r, slot),
        false
    ) {
        return None;
    }
    let changed = num(&text(r, SLOT, slot, "changed")?);
    let held = planted_faults::fault!(
        "holon-file-sync::f69-a-slot-with-the-expected-text-is-removed-after-the-first-look",
        due_ms(r, slot, changed + SLOT_KEPT_MS),
        true
    );
    let held = planted_faults::fault!(
        "holon-file-sync::f70-the-time-in-sleep-counts-for-the-10-minutes",
        held,
        {
            let wall = text(r, CLOCK, slot, "wall").map_or(0, |wall| num(&wall));
            wall - num(&text(r, SLOT, slot, "came_off")?) >= SLOT_KEPT_MS
        }
    );
    let old = text(r, SLOT, slot, "old")? == "1";
    let over = over(r, slot);
    let wall = text(r, CLOCK, slot, "wall").map_or(0, |wall| num(&wall));
    let still = wall - num(&text(r, SLOT, slot, "last_text")?);
    let unasked = still >= SLOT_OLD_WALL_MS
        || over
            && planted_faults::fault!(
                "holon-file-sync::an-old-file-over-the-limit-goes-unasked-before-ten-minutes",
                held,
                true
            );
    (held || old || over).then(|| content([("unasked", flag(unasked))]))
}

/// The page of the slot has too many, and this one goes.
fn over(r: &mut Reader<'_>, slot: &str) -> bool {
    let page = text(r, SLOT, slot, "page").expect("a slot row has its page");
    text(r, PAGE_SLOTS, &page, "over").is_some_and(|over| over.lines().any(|name| name == slot))
}

fn save_store(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let doc = s.as_str();
    let now = num(&text(r, STORE_NOW, doc, "no")?);
    let saved = num(&text(r, STORE_SAVED, doc, "no")?);
    let at = text(r, STORE_SAVED, doc, "at")?;
    let asked = text(r, STORE_SAVED, doc, "asked")?;
    let answered = text(r, STORE_SAVED, doc, "answered")?;
    ((now > saved || asked != answered) && due(r, doc, &at) && !pending(r, RETRY_HANGS, doc))
        .then(|| content([("no", now.to_string()), ("asked", asked)]))
}

fn save_records(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let key = s.as_str();
    if !pending(r, UNSAVED, key) {
        return None;
    }
    if text(r, UNSAVED, key, "key")? != key {
        return None;
    }
    for line in text(r, UNSAVED, key, "also")?.lines() {
        let (doc, no) = line.rsplit_once(' ').expect("a need has its number");
        if planted_faults::fault!(
            "holon-file-sync::a-save-of-two-files-waits-for-one-document-of-the-store",
            !store_has(r, doc, no),
            false
        ) {
            return None;
        }
    }
    let at = text(r, UNSAVED, key, "at")?;
    due(r, key, &at).then(Content::new)
}

/// The document of a change of a record, and the change of it that the store
/// has on the disk before the record is saved.
fn store_first(r: &mut Reader<'_>, key: &str) -> (String, String) {
    let mut of = |name| text(r, UNSAVED, key, name).expect("a change that waits has its store");
    (of("doc"), of("no"))
}

/// The store is on the disk up to the change `no` of `doc`.
fn store_has(r: &mut Reader<'_>, doc: &str, no: &str) -> bool {
    let saved = text(r, STORE_SAVED, doc, "no").map_or(0, |n| num(&n));
    // One name for the records and the slots: each of the two waits hides the
    // other.
    planted_faults::fault!(
        "holon-file-sync::f61-the-slot-is-removed-before-the-store-is-on-the-disk",
        saved >= num(no),
        true
    )
}

fn give_answer(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let file = s.as_str();
    let at = text(r, ANSWER, file, "at")?;
    let seen = text(r, ON_DISK, file, "seen").unwrap_or_default();
    let page_no = if r.present(NO_FILE, file) {
        // The subject is a page.
        let named = has_file(r, file) || a_page_text_shows(r, file);
        let asked = pending(r, NO_FILE, file) && text(r, NO_FILE, file, "at")?.is_empty();
        let stands = planted_faults::fault!(
            "holon-file-sync::an-answer-about-a-page-that-got-a-file-starts",
            asked && !named,
            asked
        );
        if !stands {
            return None;
        }
        planted_faults::fault!(
            "holon-file-sync::an-answer-about-a-page-does-not-see-its-changes",
            page_now(r, file),
            "0".into()
        )
    } else {
        match text(r, RECORD, file, "page") {
            Some(page) => page_now(r, &page),
            None => "0".into(),
        }
    };
    let page = text(r, ON_DISK, file, "page")
        .filter(|page| !page.is_empty())
        .or_else(|| text(r, RECORD, file, "page"));
    let unsaved_home = page.is_some_and(|page| home_is_unsaved(r, &page, file));
    let same =
        text(r, ANSWER, file, "seen")? == seen && text(r, ANSWER, file, "page_no")? == page_no;
    (pending(r, ANSWER, file)
        && (!same || due(r, file, &at))
        && !pending(r, UNSAVED, file)
        && !pending(r, HANGS, file)
        && !settles(r, file)
        && !following(r, file)
        && !unsaved_home)
        .then(|| {
            content([
                ("seen", seen),
                ("page_no", page_no),
                ("alone", flag(copy_alone(r, file))),
            ])
        })
}

fn follow(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let file = s.as_str();
    if !pending(r, FOLLOW_OWED, file) || pending(r, UNSAVED, file) || pending(r, HANGS, file) {
        return None;
    }
    let at = text(r, FOLLOW_OWED, file, "at")?;
    due(r, file, &at).then(Content::new)
}

fn started(r: &mut Reader<'_>, _: &Subject) -> Option<Content> {
    (phase(r) == "start" && text(r, LEFT, VAULT, "n").is_some_and(|n| n == "0")).then(Content::new)
}

/// Before all work: the lines are whole when the next work is chosen.
const IN_LINE: i32 = 100;
const GO: i32 = 200;

/// How the work of one transition waits for its pool. Only the first of each
/// line reads the pool, so an end costs the same with one page and with all.
///
/// A line is a FIFO place; its token names the subject that waits (`of`).
/// `owed` (per subject) says where it waits: `line`, `class`, and `go` 1|0:
/// the pool is taken and the work starts. A subject keeps its place while it
/// waits. An entry that `owed` does not name is dropped.
///
/// Work that follows from a change of the store stands first in the line of
/// its `store`, which takes no pool, until the disk has the change.
struct Queue {
    job: &'static str,
    owed: &'static str,
    /// The place whose subjects can have this work.
    of: &'static str,
    pool: &'static str,
    /// Reads only rows of the subject and of the rows they name. A row that
    /// all subjects read belongs in `open`.
    due: Bind,
    store: Option<AfterStore>,
    /// The line and the class in it. The class with the oldest first entry
    /// goes first.
    line: fn(&mut Reader<'_>, &str) -> (&'static str, String),
    lines: &'static [(&'static str, i32)],
    /// Whether the first of a class can go now. It holds back its class, so
    /// the answer is the same for the whole class.
    open: fn(&mut Reader<'_>, &str) -> bool,
}

/// `need` (in `owed` and in the entries): the document and the number of the
/// change. In each class the numbers go up, so only its first is asked.
struct AfterStore {
    line: &'static str,
    need: fn(&mut Reader<'_>, &str) -> (String, String),
    there: fn(&mut Reader<'_>, &str, &str) -> bool,
}

impl AfterStore {
    fn is_there(&self, r: &mut Reader<'_>, need: &str) -> bool {
        let (doc, no) = need.split_once('\n').expect("a need has its number");
        (self.there)(r, doc, no)
    }
}

fn not_stopping(r: &mut Reader<'_>, _: &str) -> bool {
    phase(r) != "stopping"
}

/// The record of a file keeps what it owes, so the next start goes on.
fn goes_in_a_stop(r: &mut Reader<'_>, file: &str) -> bool {
    phase(r) != "stopping" || !r.present(ONLY_READ, file)
}

/// A recipe that changes all the time takes every second turn, not each.
fn has_its_turn(r: &mut Reader<'_>, file: &str) -> bool {
    let backlog_waits = |r: &mut Reader<'_>| {
        ["OnlyReadLookLine", "OnlyReadFollowLine"]
            .into_iter()
            .any(|line| text(r, line, VAULT, "of").is_some())
    };
    let is_news =
        |r: &mut Reader<'_>, place, s| text(r, place, s, "news").is_some_and(|n| n == "1");
    planted_faults::fault!(
        "holon-file-sync::a-recipe-that-changes-all-the-time-keeps-the-turn",
        !is_news(r, ONLY_READ, file) || !is_news(r, ONLY_READ_LAST, VAULT) || !backlog_waits(r),
        true
    )
}

/// `lines`: of a file that Holon writes too, of one that it only reads, and of
/// such a one that changed while Holon runs.
fn line_of(r: &mut Reader<'_>, file: &str, lines: [&'static str; 3]) -> &'static str {
    let news = planted_faults::fault!(
        "holon-file-sync::a-recipe-that-a-person-changes-waits-behind-the-backlog",
        text(r, ONLY_READ, file, "news").is_some_and(|news| news == "1"),
        false
    );
    match r.present(ONLY_READ, file) {
        false => lines[0],
        true if news => lines[2],
        true => lines[1],
    }
}

/// A follow starts beside no job. Without this rule the looks take the turn
/// during each job, and the rows of a recipe come after all of them.
fn no_follow_waits_for_the_job(r: &mut Reader<'_>) -> bool {
    planted_faults::fault!(
        "holon-file-sync::the-rows-of-a-recipe-wait-for-the-looks-at-all-the-others",
        r.free(ONE_CHANGE) > 0
            || ["OnlyReadFollowLine", "OnlyReadNewsFollowLine"]
                .into_iter()
                .all(|line| text(r, line, VAULT, "of").is_none()),
        true
    )
}

fn shown_in_a_file(r: &mut Reader<'_>, page: &str) -> bool {
    text(r, SHOWN, page, "files").is_some_and(|files| !files.is_empty())
}

/// A text that is there and does not parse is no file of the page: the question
/// about the page stands beside it, and so its answer must end.
fn a_page_text_shows(r: &mut Reader<'_>, page: &str) -> bool {
    let files = text(r, SHOWN, page, "files").unwrap_or_default();
    files.lines().any(|file| {
        let refused = text(r, ON_DISK, file, "page").is_some_and(|named| named.is_empty())
            && text(r, ON_DISK, file, "seen")
                .is_some_and(|seen| !matches!(&*seen, "gone" | "unreadable" | "nofolder"));
        planted_faults::fault!(
            "holon-file-sync::an-answer-beside-a-refused-text-waits-for-ever",
            !refused,
            true
        )
    })
}

fn has_file(r: &mut Reader<'_>, page: &str) -> bool {
    text(r, HOME, page, "file").is_some_and(|file| !file.is_empty())
}

fn edited(r: &mut Reader<'_>, page: &str) -> bool {
    text(r, PAGE_NOW, page, "edited").is_some_and(|edited| edited == "1")
}

/// Each start compares every page with its file. An edit goes before them, but
/// edits without a pause must not hold them back for ever: after the write of
/// an edit goes one page of the start.
fn start_has_the_turn(r: &mut Reader<'_>) -> bool {
    planted_faults::fault!(
        "holon-file-sync::a-page-of-the-start-has-no-turn-beside-the-edits",
        text(r, LAST_TURN, WRITES, "line").is_some_and(|line| line == "WriteLine")
            && r.present("StartLine", VAULT),
        false
    )
}

/// The feed tells each file of the backlog that was taken in as a change of its
/// page. So while an edit waits, more than one write goes for each file: else
/// the line of the writes never gets shorter before the backlog ends.
const WRITES_IN_A_ROW: i64 = 4;

/// Pages that change without a pause must not hold back the backlog for ever:
/// after [`WRITES_IN_A_ROW`], or after one when no edit waits, goes one file of
/// it, or one slot that is only compared, or one page whose file went.
fn backlog_has_the_turn(r: &mut Reader<'_>) -> bool {
    let wrote = planted_faults::fault!(
        "holon-file-sync::a-write-goes-though-it-had-the-last-turn",
        writes_in_a_row(r) >= WRITES_IN_A_ROW
            || writes_in_a_row(r) > 0
                && planted_faults::fault!(
                    "holon-file-sync::the-backlog-has-a-turn-after-each-write",
                    !r.present("WriteLine", VAULT),
                    true
                ),
        false
    );
    let lost = planted_faults::fault!(
        "holon-file-sync::a-page-whose-file-went-has-no-turn-beside-the-writes",
        r.present("LostLine", VAULT),
        false
    );
    let waits = r.present("CompareLine", VAULT) || r.present("BacklogLine", VAULT) || lost;
    wrote && waits && phase(r) != "stopping"
}

fn writes_in_a_row(r: &mut Reader<'_>) -> i64 {
    text(r, LAST_TURN, VAULT, "writes").map_or(0, |writes| num(&writes))
}

const WRITE_OWED: &str = "WriteOwed";
/// The subject of [`LAST_TURN`] for the writes alone.
const WRITES: &str = "writes";

static QUEUES: [Queue; 11] = [
    Queue {
        job: SAVE_RECORDS,
        owed: "SaveOwed",
        of: UNSAVED,
        pool: SAVES,
        due: save_records,
        store: Some(AfterStore {
            line: "SaveWait",
            need: store_first,
            there: |r, doc, no| {
                planted_faults::fault!(
                    "holon-file-sync::a-record-is-saved-before-the-store-change-that-it-follows-from",
                    store_has(r, doc, no),
                    true
                )
            },
        }),
        line: |_, _| ("SaveLine", VAULT.into()),
        lines: &[("SaveLine", 70)],
        open: |r, _| !pending(r, RETRY_HANGS, SAVES),
    },
    Queue {
        job: FOLLOW,
        owed: "FollowTurn",
        of: FOLLOW_OWED,
        pool: FOLLOWS,
        due: follow,
        store: None,
        line: |r, file| {
            (
                line_of(
                    r,
                    file,
                    ["FollowLine", "OnlyReadFollowLine", "OnlyReadNewsFollowLine"],
                ),
                VAULT.into(),
            )
        },
        lines: &[
            ("FollowLine", 65),
            ("OnlyReadFollowLine", 65),
            ("OnlyReadNewsFollowLine", 71),
        ],
        open: |r, file| r.free(ONE_CHANGE) > 0 && goes_in_a_stop(r, file) && has_its_turn(r, file),
    },
    Queue {
        job: GIVE_ANSWER,
        owed: "AnswerOwed",
        of: ANSWER,
        pool: ONE_CHANGE,
        due: give_answer,
        store: None,
        line: |_, _| ("AnswerLine", VAULT.into()),
        lines: &[("AnswerLine", 60)],
        open: not_stopping,
    },
    Queue {
        job: PROVE_SCAN,
        owed: "ProveTurn",
        of: PROOF_OWED,
        pool: ONE_CHANGE,
        due: prove_scan,
        store: None,
        line: |_, _| ("ProveLine", VAULT.into()),
        lines: &[("ProveLine", 55)],
        open: not_stopping,
    },
    Queue {
        job: PAGE_LOST,
        owed: "LostOwed",
        of: HOME,
        pool: ONE_CHANGE,
        due: page_lost,
        store: None,
        line: |_, _| ("LostLine", VAULT.into()),
        lines: &[("LostLine", 22)],
        open: not_stopping,
    },
    Queue {
        job: TAKE_SLOT,
        owed: "SlotOwed",
        of: SLOT,
        pool: ONE_CHANGE,
        due: take_slot,
        store: None,
        // Each start compares all slots.
        line: |r, slot| {
            let first = planted_faults::fault!(
                "holon-file-sync::a-slot-that-is-only-compared-goes-before-each-write",
                slot_news(r, slot),
                true
            );
            let line = if first { "SlotLine" } else { "CompareLine" };
            (line, VAULT.into())
        },
        lines: &[("SlotLine", 50), ("CompareLine", 27)],
        open: not_stopping,
    },
    Queue {
        job: TAKE_IN,
        owed: "TakeOwed",
        of: ON_DISK,
        pool: ONE_CHANGE,
        due: take_in,
        store: None,
        line: |r, file| {
            let backlog = text(r, ON_DISK, file, "backlog").is_some_and(|b| b == "1");
            // Its write waits for this take-in.
            let page = text(r, RECORD, file, "page").or_else(|| {
                planted_faults::fault!(
                    "holon-file-sync::the-file-of-an-edited-page-without-a-record-stays-in-the-backlog",
                    text(r, ON_DISK, file, "page"),
                    None
                )
            });
            let edited = planted_faults::fault!(
                "holon-file-sync::the-file-of-an-edited-page-stays-in-the-backlog",
                page.is_some_and(|page| edited(r, &page)),
                false
            );
            let line = if backlog && !edited {
                "BacklogLine"
            } else {
                "TakeLine"
            };
            (line, VAULT.into())
        },
        lines: &[("TakeLine", 40), ("BacklogLine", 25)],
        open: not_stopping,
    },
    Queue {
        job: REMOVE_SLOT,
        owed: "RemoveOwed",
        of: SLOT,
        pool: ONE_CHANGE,
        due: remove_slot,
        store: Some(AfterStore {
            line: "RemoveWait",
            need: |r, slot| {
                let no = text(r, SLOT, slot, "needs_no").expect("a slot row has its number");
                ("Global".into(), no)
            },
            there: store_has,
        }),
        // Before the writes: else a page that is written without a pause gets
        // more and more slots.
        line: |r, slot| {
            let before = planted_faults::fault!(
                "holon-file-sync::a-slot-over-the-limit-goes-after-the-next-write",
                over(r, slot),
                false
            );
            (if before { "OverLine" } else { "RemoveLine" }, VAULT.into())
        },
        lines: &[("OverLine", 35), ("RemoveLine", 20)],
        open: |_, _| true,
    },
    Queue {
        job: WRITE_OUT,
        owed: WRITE_OWED,
        of: PAGE_NOW,
        pool: ONE_CHANGE,
        due: write_out,
        store: None,
        line: |r, page| {
            if !has_file(r, page) {
                return ("WriteLine", "first file".into());
            }
            let first = planted_faults::fault!(
                "holon-file-sync::an-edited-page-waits-in-the-line-of-the-start",
                edited(r, page),
                false
            );
            (if first { "WriteLine" } else { "StartLine" }, VAULT.into())
        },
        lines: &[("WriteLine", 30), ("StartLine", 28)],
        open: |r, page| {
            // A stop ends the phase `start`, also before the first looks ended.
            (has_file(r, page)
                || phase(r) != "start"
                    && text(r, LEFT, VAULT, "n").is_some_and(|n| n == "0")
                    && !pending(r, HOME_WAITS, VAULT))
                && !backlog_has_the_turn(r)
                && (text(r, WRITE_OWED, page, "line").is_some_and(|line| line == "StartLine")
                    || !start_has_the_turn(r))
        },
    },
    Queue {
        job: LOOK,
        owed: "LookOwed",
        of: FILE_HINT,
        pool: LOOKS,
        due: look,
        store: None,
        line: |r, file| {
            (
                line_of(
                    r,
                    file,
                    ["LookLine", "OnlyReadLookLine", "OnlyReadNewsLookLine"],
                ),
                VAULT.into(),
            )
        },
        lines: &[
            ("LookLine", 0),
            ("OnlyReadLookLine", 0),
            ("OnlyReadNewsLookLine", 70),
        ],
        open: |r, file| {
            !r.present(ONLY_READ, file)
                || goes_in_a_stop(r, file)
                    && has_its_turn(r, file)
                    && no_follow_waits_for_the_job(r)
        },
    },
    Queue {
        job: LOOK_SLOT,
        owed: "LookSlotOwed",
        of: SLOT,
        pool: LOOKS,
        due: look_slot,
        store: None,
        line: |_, _| ("LookSlotLine", VAULT.into()),
        lines: &[("LookSlotLine", 0)],
        open: |_, _| true,
    },
];

impl Queue {
    fn pool_of(&self, line: &str) -> &'static str {
        match line {
            "OnlyReadLookLine"
            | "OnlyReadFollowLine"
            | "OnlyReadNewsLookLine"
            | "OnlyReadNewsFollowLine" => ONLY_READ_TURN,
            _ => self.pool,
        }
    }

    fn waits(&self, r: &mut Reader<'_>, s: &str, line: &str, class: &str) -> bool {
        text(r, self.owed, s, "line").as_deref() == Some(line)
            && text(r, self.owed, s, "class").as_deref() == Some(class)
    }

    /// The first of the line, whether it waits here, and the input of its work
    /// when it has some. Work in the line of the pool has none while the disk
    /// lacks its store change: the store on the disk can go back.
    fn first(
        &self,
        r: &mut Reader<'_>,
        line: &str,
        class: &str,
    ) -> Option<(String, bool, Option<Content>)> {
        let of = text(r, line, class, "of")?;
        let need = text(r, line, class, "need");
        let waits = self.waits(r, &of, line, class) && text(r, self.owed, &of, "need") == need;
        let there = match &self.store {
            Some(store) if line != store.line => {
                store.is_there(r, &need.expect("an entry after the store has its need"))
            }
            _ => true,
        };
        let input = (waits && there)
            .then(|| (self.due)(r, &Subject::new(&of)))
            .flatten();
        Some((of, waits, input))
    }

    fn put_in_line(&'static self) -> TransitionDef {
        let name = format!("{}Due", self.job);
        let bind = counted(&name, move |r, s| {
            let input = (self.due)(r, s)?;
            let (line, class) = (self.line)(r, s.as_str());
            let Some(store) = &self.store else {
                let class = planted_faults::fault!(
                    "holon-file-sync::work-that-changes-while-it-waits-goes-to-the-end-of-its-line",
                    class,
                    format!("{class}\n{input:?}")
                );
                return (!self.waits(r, s.as_str(), line, &class)).then(|| {
                    content([("line", line.into()), ("class", class), ("go", flag(false))])
                });
            };
            let (doc, no) = (store.need)(r, s.as_str());
            let need = format!("{doc}\n{no}");
            let at = text(r, self.owed, s.as_str(), "line");
            if at.is_some_and(|at| at == line || at == store.line)
                && text(r, self.owed, s.as_str(), "need").as_ref() == Some(&need)
            {
                return None;
            }
            let of_line = format!("{}\n{doc}", store.line);
            let last = text(r, LAST_NEED, &of_line, "no").map_or(0, |last| num(&last));
            let goes_up = planted_faults::fault!(
                "holon-file-sync::each-number-of-the-store-has-a-line-of-its-own",
                last <= num(&no),
                false
            );
            Some(content([
                ("line", store.line.into()),
                ("class", if goes_up { doc } else { need.clone() }),
                ("go", flag(false)),
                ("need", need),
                ("of_line", of_line),
                ("last", last.max(num(&no)).to_string()),
            ]))
        });
        let body = Body::pure(move |s: &Subject, c: &Content| {
            let mut out = self.stands(s, c);
            if self.store.is_some() {
                let last = content([("no", field(c, "last"))]);
                out.push(Output::new(
                    LAST_NEED,
                    &Subject::new(&field(c, "of_line")),
                    last,
                ));
            }
            Ok(out)
        });
        TransitionDef::new(&name, Trigger::Auto, bind, body)
            .reads(self.of)
            .inhibits(&format!("{}.Running", self.job))
            .priority(IN_LINE)
    }

    /// The entry of `of` at the end of its new line, and the row that names it.
    fn stands(&self, of: &Subject, c: &Content) -> Vec<Output> {
        let mut entry = content([("of", of.as_str().into())]);
        if self.store.is_some() {
            entry = super::with(entry, [("need", field(c, "need"))]);
        }
        vec![
            Output::new(&field(c, "line"), &Subject::new(&field(c, "class")), entry),
            Output::new(self.owed, of, c.clone()),
        ]
    }

    /// The disk has the store change of the first one.
    fn there(&'static self, store: &'static AfterStore) -> TransitionDef {
        let name = format!("{}There", store.line);
        let bind = counted(&name, move |r, class| {
            let (of, _, input) = self.first(r, store.line, class.as_str())?;
            input?;
            let need = text(r, store.line, class.as_str(), "need")?;
            if !store.is_there(r, &need) {
                return None;
            }
            let (line, all) = (self.line)(r, &of);
            let class = planted_faults::fault!(
                "holon-file-sync::each-number-of-the-store-waits-for-the-pool",
                all,
                need.clone()
            );
            Some(content([
                ("of", of),
                ("line", line.into()),
                ("class", class),
                ("go", flag(false)),
                ("need", need),
            ]))
        });
        let body = Body::pure(move |_: &Subject, c: &Content| {
            Ok(self.stands(&Subject::new(&field(c, "of")), c))
        });
        TransitionDef::new(&name, Trigger::Auto, bind, body)
            .consumes(store.line)
            .priority(IN_LINE)
    }

    /// The first of the line has no work any more.
    fn drop_first(&'static self, line: &'static str) -> TransitionDef {
        let name = format!("{line}Drop");
        let bind = counted(&name, move |r, class| {
            let (of, waits, input) = self.first(r, line, class.as_str())?;
            input
                .is_none()
                .then(|| content([("of", of), ("waits", flag(waits))]))
        });
        let body = Body::pure(move |_: &Subject, c: &Content| {
            let of = Subject::new(&field(c, "of"));
            let nowhere = nowhere(false);
            Ok((field(c, "waits") == "1")
                .then(|| Output::new(self.owed, &of, nowhere))
                .into_iter()
                .collect())
        });
        TransitionDef::new(&name, Trigger::Auto, bind, body)
            .consumes(line)
            .priority(IN_LINE)
    }

    /// The first of the line gets the pool.
    fn next(&'static self, line: &'static str, priority: i32) -> TransitionDef {
        let name = format!("{line}Next");
        let bind = counted(&name, move |r, class| {
            let (of, _, input) = self.first(r, line, class.as_str())?;
            let mut c = input?;
            if !(self.open)(r, &of) {
                return None;
            }
            let mut input = Vec::from_iter(c.keys().map(ToString::to_string));
            planted_faults::fault!(
                "holon-file-sync::the-job-for-a-lost-page-does-not-hear-if-a-file-can-still-come",
                (),
                input.retain(|name| name != "can_come")
            );
            c.extend(nowhere(true));
            let writes = match self.job {
                WRITE_OUT => writes_in_a_row(r) + 1,
                _ => 0,
            };
            Some(super::with(
                c,
                [
                    ("of", of),
                    ("input", input.join("\n")),
                    ("writes", writes.to_string()),
                ],
            ))
        });
        let body = Body::pure(move |_: &Subject, c: &Content| {
            let of = Subject::new(&field(c, "of"));
            let mut owed = c.clone();
            owed.remove("writes");
            let mut out = vec![Output::new(self.owed, &of, owed)];
            if matches!(
                line,
                "WriteLine" | "StartLine" | "CompareLine" | "BacklogLine" | "LostLine"
            ) {
                let turn = content([("line", line.into()), ("writes", field(c, "writes"))]);
                if self.job == WRITE_OUT {
                    out.push(Output::new(LAST_TURN, &Subject::new(WRITES), turn.clone()));
                }
                out.push(Output::new(LAST_TURN, &Subject::new(VAULT), turn));
            }
            Ok(out)
        });
        TransitionDef::new(&name, Trigger::Auto, bind, body)
            .consumes(line)
            .consumes(self.pool_of(line))
            .priority(priority)
    }

    fn add_to(&'static self, net: NetDef) -> NetDef {
        let net = net
            .register(self.owed, Class::Process)
            .transition(self.put_in_line());
        let net = match &self.store {
            Some(store) => net
                .fifo(store.line, Class::Process)
                .transition(self.drop_first(store.line))
                .transition(self.there(store)),
            None => net,
        };
        self.lines.iter().fold(net, |net, &(line, priority)| {
            net.fifo(line, Class::Process)
                .transition(self.drop_first(line))
                .transition(self.next(line, priority))
        })
    }
}

/// The row of a subject that stands in no line.
fn nowhere(go: bool) -> Content {
    content([
        ("line", String::new()),
        ("class", String::new()),
        ("go", flag(go)),
    ])
}

/// The work that has its pool: its input is the row that the line gave it.
/// Nothing else fires in between, so the guard of the line still holds.
fn queued(job: &str) -> TransitionDef {
    let queue = QUEUES.iter().find(|q| q.job == job);
    let owed = queue.expect("the work has its line").owed;
    let bind = counted(job, move |r, s| {
        if text(r, owed, s.as_str(), "go")? != "1" {
            return None;
        }
        let names = text(r, owed, s.as_str(), "input").expect("the line wrote the input");
        let fields = names.lines().map(|name| {
            let value = r.field(owed, s.as_str(), name);
            (
                name.to_string(),
                value.expect("the row has each field of the input"),
            )
        });
        Some(fields.collect())
    });
    TransitionDef::new(job, Trigger::Auto, bind, Body::Effectful(Receiver::Keyed))
        .retry(std::time::Duration::from_secs(1), 1)
        .consumes(owed)
        .priority(GO)
}

#[cfg(test)]
thread_local! {
    /// How often each guard was asked.
    pub(super) static GUARDS: std::cell::RefCell<std::collections::BTreeMap<String, u64>> =
        const { std::cell::RefCell::new(std::collections::BTreeMap::new()) };
}

type Guard = Arc<dyn Fn(&mut Reader<'_>, &Subject) -> Option<Content> + Send + Sync>;

#[cfg(test)]
fn counted(
    name: &str,
    bind: impl Fn(&mut Reader<'_>, &Subject) -> Option<Content> + Send + Sync + 'static,
) -> Guard {
    let name = name.to_string();
    Arc::new(move |r, s| {
        GUARDS.with_borrow_mut(|guards| *guards.entry(name.clone()).or_default() += 1);
        bind(r, s)
    })
}

#[cfg(not(test))]
fn counted(
    _: &str,
    bind: impl Fn(&mut Reader<'_>, &Subject) -> Option<Content> + Send + Sync + 'static,
) -> Guard {
    Arc::new(bind)
}

/// Each effect ends with `Done`; a failure is a token of its own, so the
/// executor never retries.
fn effectful(name: &str, bind: Bind) -> TransitionDef {
    TransitionDef::new(
        name,
        Trigger::Auto,
        counted(name, bind),
        Body::Effectful(Receiver::Keyed),
    )
    .retry(std::time::Duration::from_secs(1), 1)
}

/// The places that a look writes which found a file gone or its text new.
fn left(def: TransitionDef) -> TransitionDef {
    together(
        def.fact(SHOWN)
            .fact(LAST_LEFT)
            .fact(PROOF_OWED)
            .fact(PROOF)
            .fact(SILENT_FILES)
            .fact(UNKNOWN)
            .fact(HELD),
    )
}

/// The places that change when all known files went, or one of them is back.
fn together(def: TransitionDef) -> TransitionDef {
    def.fact(NONE_LEFT).fact(WAITED_LOST).fact(UNSAVED)
}

/// The places a listing writes at its end.
fn lists(def: TransitionDef) -> TransitionDef {
    together(def)
        .fact(SCAN_OWED)
        .fact(NEXT_SCAN)
        .fact(FILE_HINT)
        .fact(LISTED)
        .fact(LEFT)
        .fact(SHOWN)
        .fact(PROOF_OWED)
        .fact(PROOF)
        .fact(SILENT_FILES)
        .fact(UNKNOWN)
        .fact(HELD)
}

/// The places a job writes at its end.
fn job(name: &str) -> TransitionDef {
    left(queued(name))
        .fact(ON_DISK)
        .fact(FILE_HINT)
        .fact(LOOK_AGAIN)
        .fact(NEXT_SCAN)
        .fact(SETTLES)
        .fact(WAITED_FILE)
        .fact(WAITED_PAGE)
        .fact(STORE_NOW)
        .fact(STORE_SAVED)
        .fact(RECORD)
        .fact(HOME)
        .fact(SLOT)
        .fact(PAGE_SLOTS)
        .fact(LAST_WRITE)
        .fact(ANSWER)
        .fact(PAGE_NOW)
        .fact(FOLLOW_OWED)
        .fact(HANGS)
}

fn alone(def: TransitionDef, beside: bool) -> TransitionDef {
    if beside { def } else { def.consumes(SLOT_FREE) }
}

fn pure_to(
    name: &str,
    from: &'static str,
    bind: impl Fn(&mut Reader<'_>, &Subject) -> Option<Content> + Send + Sync + 'static,
    to: &'static str,
    to_content: fn(&Content) -> Content,
) -> TransitionDef {
    TransitionDef::new(
        name,
        Trigger::Auto,
        counted(name, bind),
        Body::pure(move |s: &Subject, c: &Content| Ok(vec![Output::new(to, s, to_content(c))])),
    )
    .consumes(from)
}

/// A `reads` arc is a condition: the transition fires only for a subject that
/// has a token in that place. A row that can be absent, or that has another
/// subject, is read in the guard alone.
pub fn file_sync_net() -> NetDef {
    let net = holon_net::exec::new_net()
        .register(CLOCK, Class::Process)
        .register(PHASE, Class::Process)
        .register(LEFT, Class::Process)
        .register(FILE_HINT, Class::Process)
        .register(LOOK_AGAIN, Class::Process)
        .register(SETTLES, Class::Process)
        .register(ON_DISK, Class::Process)
        .register(SHOWN, Class::Process)
        .register(LAST_LEFT, Class::Process)
        .register(PROOF_OWED, Class::Process)
        .register(PROOF, Class::Process)
        .register(SILENT_FILES, Class::Process)
        .register(UNKNOWN, Class::Process)
        .register(HELD, Class::Process)
        .register(NONE_LEFT, Class::Process)
        .register(NO_FILE, Class::Process)
        .register(WAITED_LOST, Class::Process)
        .register(RECORD, Class::Process)
        .register(HOME, Class::Process)
        .register(HOME_WAITS, Class::Process)
        .register(PAGE_NOW, Class::Process)
        .register(WAITED_FILE, Class::Process)
        .register(WAITED_PAGE, Class::Process)
        .register(UNSAVED, Class::Process)
        .register(STORE_NOW, Class::Process)
        .register(STORE_SAVED, Class::Process)
        .register(SLOT, Class::Process)
        .register(SLOT_FREE, Class::Process)
        .register(NOT_KNOWN, Class::Process)
        .register(MOVED_LINES, Class::Process)
        .register(PAGE_SLOTS, Class::Process)
        .register(LAST_WRITE, Class::Process)
        .register(LAST_TURN, Class::Process)
        .register(LAST_NEED, Class::Process)
        .register(ANSWER, Class::Process)
        .register(FOLLOW_OWED, Class::Process)
        .register(SCAN_OWED, Class::Process)
        .register(HANGS, Class::Process)
        .register(RETRY_HANGS, Class::Process)
        .register(NEXT_SCAN, Class::Process)
        .register(LISTED, Class::Process)
        .register(ONLY_READ, Class::Process)
        .register(ONLY_READ_PAGE, Class::Process)
        .register(ONLY_READ_LAST, Class::Process)
        .pool(ONLY_READ_TURN, Class::Process, 1)
        .pool(LOOKS, Class::Process, LOOKS_AT_ONCE)
        .pool(ONE_CHANGE, Class::Process, 1)
        .pool(SAVES, Class::Process, 1)
        .pool(FOLLOWS, Class::Process, FOLLOWS_AT_ONCE)
        .transition(
            left(queued(LOOK))
                .consumes(FILE_HINT)
                .fact(HANGS)
                .fact(ON_DISK)
                .fact(HOME)
                .fact(FILE_HINT)
                .fact(LOOK_AGAIN)
                .fact(LEFT)
                .fact(NEXT_SCAN)
                .fact(PHASE),
        )
        .transition(pure_to(
            AGAIN,
            LOOK_AGAIN,
            timed(LOOK_AGAIN),
            FILE_HINT,
            |_| Content::new(),
        ))
        .transition(pure_to(SETTLED, SETTLES, timed(SETTLES), FILE_HINT, |_| {
            Content::new()
        }))
        .transition(pure_to(
            SLOW_SCAN,
            NEXT_SCAN,
            timed(NEXT_SCAN),
            SCAN_OWED,
            |_| Content::new(),
        ))
        .transition(
            TransitionDef::new(
                STARTED,
                Trigger::Auto,
                Arc::new(started),
                Body::pure(|s: &Subject, _: &Content| {
                    Ok(vec![Output::new(
                        PHASE,
                        s,
                        content([("phase", "running".into())]),
                    )])
                }),
            )
            .consumes(PHASE)
            .reads(LEFT),
        )
        .transition(
            TransitionDef::new(
                RECORD_ENDS,
                Trigger::Auto,
                counted(RECORD_ENDS, |r, s| {
                    text(r, RECORD, s.as_str(), "ended").map(|_| Content::new())
                }),
                Body::pure(|_: &Subject, _: &Content| Ok(Vec::new())),
            )
            .consumes(RECORD)
            .priority(GO),
        )
        .transition(
            lists(effectful(SCAN, |r, s| {
                (r.present(SCAN_OWED, s.as_str()) && !pending(r, RETRY_HANGS, VAULT))
                    .then(Content::new)
            }))
            .consumes(SCAN_OWED),
        )
        .transition(lists(queued(PROVE_SCAN)).consumes(PROOF_OWED))
        .transition(job(PAGE_LOST))
        .transition(job(TAKE_IN))
        .transition(job(WRITE_OUT))
        .transition(alone(job(TAKE_SLOT), false))
        .transition(job(GIVE_ANSWER))
        .transition(alone(
            job(REMOVE_SLOT),
            planted_faults::fault!("holon-file-sync::a-removal-runs-beside-a-look", false, true),
        ))
        .transition(alone(
            together(queued(LOOK_SLOT)).fact(HANGS).fact(SLOT),
            planted_faults::fault!("holon-file-sync::a-look-runs-beside-a-removal", false, true),
        ))
        .transition(
            effectful(SAVE_STORE, save_store)
                .reads(STORE_NOW)
                .reads(STORE_SAVED)
                .fact(STORE_SAVED),
        )
        .transition(
            queued(SAVE_RECORDS)
                .fact(UNSAVED)
                .fact(RECORD)
                .fact(HOME)
                .fact(SLOT)
                .fact(PAGE_SLOTS)
                .fact(FOLLOW_OWED)
                .fact(NO_FILE)
                .fact(PAGE_NOW),
        )
        .transition(
            queued(FOLLOW)
                .consumes(FOLLOW_OWED)
                .fact(HANGS)
                .fact(FOLLOW_OWED)
                .fact(UNSAVED),
        );
    QUEUES.iter().fold(net, |net, queue| queue.add_to(net))
}
