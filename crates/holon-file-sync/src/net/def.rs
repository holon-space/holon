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

pub const LOOK: &str = "Look";
pub const AGAIN: &str = "Again";
pub const SETTLED: &str = "Settled";
pub const SLOW_SCAN: &str = "SlowScan";
pub const SCAN: &str = "Scan";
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

/// A slot's text is taken in once it held still for this long, or at the
/// latest this long after it first differed.
pub const SLOT_QUIET_MS: i64 = 1_000;
pub const SLOT_LATEST_MS: i64 = 5_000;
/// A slot that held its decided text this long is removed.
pub const SLOT_KEPT_MS: i64 = 600_000;
/// A page with more slots than this loses the ones that were the page for the
/// shortest time.
pub const SLOTS_OF_PAGE: usize = 60;
/// A page with this many slots waits between two writes.
pub const SLOTS_BEFORE_PAUSE: usize = 30;
pub const WRITE_PAUSE_MS: i64 = 1_000;
/// At a start: a slot that came off longer ago than this goes at once.
pub const SLOT_OLD_WALL_MS: i64 = 86_400_000;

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

/// A follow of the file runs: it consumed its `FollowOwed`.
fn following(r: &mut Reader<'_>, file: &str) -> bool {
    text(r, RECORD, file, "owes").is_some_and(|o| o == "1") && !r.present(FOLLOW_OWED, file)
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
    same && !repaired && (until.is_empty() || !due(r, s, &until))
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
        content([(
            "look",
            text(r, ON_DISK, s.as_str(), "look").unwrap_or_else(|| "0".into()),
        )])
    })
}

fn timed(place: &'static str) -> impl Fn(&mut Reader<'_>, &Subject) -> Option<Content> {
    move |r, s| {
        let at = text(r, place, s.as_str(), "at")?;
        due(r, s.as_str(), &at).then(Content::new)
    }
}

fn take_in(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let file = s.as_str();
    let seen = text(r, ON_DISK, file, "seen")?;
    if matches!(seen.as_str(), "nofolder" | "unreadable") || phase(r) == "stopping" {
        return None;
    }
    if pending(r, UNSAVED, file)
        || pending(r, HANGS, file)
        || settles(r, file)
        || following(r, file)
    {
        return None;
    }
    let answer_waits = pending(r, ANSWER, file);
    let page = if r.present(RECORD, file) {
        let base = text(r, RECORD, file, "base")?;
        let open = text(r, RECORD, file, "open")? == "1";
        let marked = text(r, RECORD, file, "marked")? == "1";
        let refused_saw = text(r, RECORD, file, "refused_saw")?;
        // Only the take-in of another text ends the wait of an answer that
        // cannot be carried out.
        let refused = shows_refused(&refused_saw, &seen);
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
            || planted_faults::fault!(
                "holon-file-sync::an-answer-waits-without-end-beside-the-text-of-the-last-sync",
                answer_waits && !refused_saw.is_empty(),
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
        if refused && !page_moved {
            return None;
        }
        Some(page)
    } else {
        if answer_waits || seen == "gone" || !r.present(LISTED, file) {
            return None;
        }
        None
    };
    let look = text(r, ON_DISK, file, "look")?;
    let page_no = match &page {
        Some(page) => page_now(r, page),
        None => "0".into(),
    };
    if waited(r, WAITED_FILE, file, &look, &page_no) {
        return None;
    }
    if let Some(page) = &page {
        for slot in page_slots(r, page) {
            if planted_faults::fault!(
                "holon-file-sync::f56-the-page-is-read-while-the-text-of-a-slot-is-not-taken-in",
                slot_blocks(r, &slot),
                false
            ) {
                return None;
            }
        }
    }
    let reads = reads_page(r, file, page);
    Some(super::with(
        content([("look", look), ("page_no", page_no)]),
        reads,
    ))
}

fn write_out(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let page = s.as_str();
    let page_no = text(r, PAGE_NOW, page, "no").filter(|no| no != NO_PAGE)?;
    let home = text(r, HOME, page, "file").filter(|f| !f.is_empty());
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
            let due = if open {
                seen == "gone"
            } else {
                !marked && taken < now && at_base(&seen, &base)
            };
            if !due
                || refused_page >= now && refusal_counts(&refused_saw, &seen)
                || pending(r, UNSAVED, &file)
                || pending(r, HANGS, &file)
                // Its first write, from before it had a file.
                || pending(r, HANGS, page)
                || settles(r, &file)
                || following(r, &file)
            {
                return None;
            }
            text(r, ON_DISK, &file, "look")?
        }
        None => {
            // A stop ends the phase `start`, also before the first looks ended.
            let looked = text(r, LEFT, VAULT, "n").is_some_and(|n| n == "0");
            if phase(r) == "start"
                || !looked
                || pending(r, HANGS, page)
                || pending(r, HOME_WAITS, VAULT)
            {
                return None;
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
    if same_file && waited(r, WAITED_PAGE, page, &look, &page_no) {
        return None;
    }
    Some(content([("look", look), ("page_no", page_no)]))
}

/// The next write of the page makes its file again: nothing is at the path, and
/// the write was neither refused nor waits for a change.
fn file_comes_back(r: &mut Reader<'_>, page: &str, file: &str) -> bool {
    let seen = text(r, ON_DISK, file, "seen");
    let page_no = page_now(r, page);
    text(r, RECORD, file, "open").as_deref() == Some("1")
        && text(r, RECORD, file, "page").as_deref() == Some(page)
        && seen.is_none_or(|seen| seen == "gone")
        && text(r, RECORD, file, "refused_page").is_some_and(|no| num(&no) < num(&page_no))
        && !(text(r, WAITED_PAGE, page, "until").as_deref() == Some("")
            && text(r, ON_DISK, file, "look")
                .is_some_and(|look| waited(r, WAITED_PAGE, page, &look, &page_no)))
}

fn take_slot(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let slot = s.as_str();
    if !r.present(SLOT, slot)
        || text(r, SLOT, slot, "removed")? == "1"
        || no_text(&text(r, SLOT, slot, "seen")?)
        || phase(r) == "stopping"
    {
        return None;
    }
    let news = slot_news(r, slot);
    if !news && !compare_owed(r, slot) {
        return None;
    }
    let file = text(r, SLOT, slot, "file")?;
    if pending(r, UNSAVED, &file) || pending(r, HANGS, &file) || following(r, &file) {
        return None;
    }
    let seen = text(r, SLOT, slot, "seen")?;
    if waited(r, WAITED_FILE, slot, &seen, "0") {
        return None;
    }
    let first_diff = num(&text(r, SLOT, slot, "first_diff")?);
    let page = text(r, SLOT, slot, "page")?;
    // A store that lost the page would get it with the lines of the slot alone,
    // and the write would put that page into the file.
    if planted_faults::fault!(
        "holon-file-sync::a-slot-is-taken-in-before-the-file-of-its-page-comes-back",
        file_comes_back(r, &page, &file),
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

fn look_slot(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let slot = s.as_str();
    let at = text(r, SLOT, slot, "look_at")?;
    let due = planted_faults::fault!(
        "holon-file-sync::f3-the-text-that-came-off-is-not-looked-at",
        due(r, slot, &at),
        false
    );
    if text(r, SLOT, slot, "removed")? == "1" || !due {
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

fn remove_slot(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let slot = s.as_str();
    if text(r, SLOT, slot, "removed")? == "1" {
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
    let file = text(r, SLOT, slot, "file")?;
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
    let needs = num(&text(r, SLOT, slot, "needs_no")?);
    let saved = text(r, STORE_SAVED, "Global", "no").map_or(0, |n| num(&n));
    if planted_faults::fault!(
        "holon-file-sync::f61-the-slot-is-removed-before-the-store-is-on-the-disk",
        saved < needs,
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
    let page = text(r, SLOT, slot, "page")?;
    let over = text(r, PAGE_SLOTS, &page, "over")?
        .lines()
        .any(|name| name == slot);
    (held || old || over).then(Content::new)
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
    if !pending(r, UNSAVED, key) || pending(r, RETRY_HANGS, SAVES) {
        return None;
    }
    let doc = text(r, UNSAVED, key, "doc")?;
    let no = num(&text(r, UNSAVED, key, "no")?);
    let saved = text(r, STORE_SAVED, &doc, "no").map_or(0, |n| num(&n));
    let at = text(r, UNSAVED, key, "at")?;
    let there = planted_faults::fault!(
        "holon-file-sync::a-record-is-saved-before-the-store-change-that-it-follows-from",
        saved >= no,
        true
    );
    // The same name as in `remove_slot`: each of the two waits hides the other.
    let there = planted_faults::fault!(
        "holon-file-sync::f61-the-slot-is-removed-before-the-store-is-on-the-disk",
        there,
        true
    );
    (there && due(r, key, &at)).then(Content::new)
}

fn give_answer(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let file = s.as_str();
    let at = text(r, ANSWER, file, "at")?;
    let seen = text(r, ON_DISK, file, "seen").unwrap_or_default();
    let page_no = match text(r, RECORD, file, "page") {
        Some(page) => page_now(r, &page),
        None => "0".into(),
    };
    let same =
        text(r, ANSWER, file, "seen")? == seen && text(r, ANSWER, file, "page_no")? == page_no;
    (pending(r, ANSWER, file)
        && (!same || due(r, file, &at))
        && !pending(r, UNSAVED, file)
        && !pending(r, HANGS, file)
        && !settles(r, file)
        && !following(r, file)
        && phase(r) != "stopping")
        .then(|| content([("seen", seen), ("page_no", page_no)]))
}

fn follow(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let file = s.as_str();
    if !pending(r, FOLLOW_OWED, file)
        || pending(r, UNSAVED, file)
        || pending(r, HANGS, file)
        || r.free(ONE_CHANGE) == 0
    {
        return None;
    }
    let at = text(r, FOLLOW_OWED, file, "at")?;
    due(r, file, &at).then(Content::new)
}

fn started(r: &mut Reader<'_>, _: &Subject) -> Option<Content> {
    (phase(r) == "start" && text(r, LEFT, VAULT, "n").is_some_and(|n| n == "0")).then(Content::new)
}

/// Each effect ends with `Done`; a failure is a token of its own, so the
/// executor never retries.
fn effectful(name: &str, bind: Bind) -> TransitionDef {
    TransitionDef::new(
        name,
        Trigger::Auto,
        Arc::new(bind),
        Body::Effectful(Receiver::Keyed),
    )
    .retry(std::time::Duration::from_secs(1), 1)
}

/// The places a job writes at its end.
fn job(name: &str, bind: Bind, priority: i32) -> TransitionDef {
    effectful(name, bind)
        .consumes(ONE_CHANGE)
        .fact(ON_DISK)
        .fact(FILE_HINT)
        .fact(LOOK_AGAIN)
        .fact(NEXT_SCAN)
        .fact(SETTLES)
        .fact(WAITED_FILE)
        .fact(WAITED_PAGE)
        .fact(UNSAVED)
        .fact(STORE_NOW)
        .fact(RECORD)
        .fact(HOME)
        .fact(SLOT)
        .fact(PAGE_SLOTS)
        .fact(LAST_WRITE)
        .fact(ANSWER)
        .fact(PAGE_NOW)
        .fact(FOLLOW_OWED)
        .fact(HANGS)
        .priority(priority)
}

/// The calls on one slot never run at the same time.
fn alone(def: TransitionDef, beside: bool) -> TransitionDef {
    let def = def.reads(SLOT);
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
        Arc::new(bind),
        Body::pure(move |s: &Subject, c: &Content| Ok(vec![Output::new(to, s, to_content(c))])),
    )
    .consumes(from)
}

/// A `reads` arc is a condition: the transition fires only for a subject that
/// has a token in that place. A row that can be absent, or that has another
/// subject, is read in the guard alone.
pub fn file_sync_net() -> NetDef {
    holon_net::exec::new_net()
        .register(CLOCK, Class::Process)
        .register(PHASE, Class::Process)
        .register(LEFT, Class::Process)
        .register(FILE_HINT, Class::Process)
        .register(LOOK_AGAIN, Class::Process)
        .register(SETTLES, Class::Process)
        .register(ON_DISK, Class::Process)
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
        .register(PAGE_SLOTS, Class::Process)
        .register(LAST_WRITE, Class::Process)
        .register(ANSWER, Class::Process)
        .register(FOLLOW_OWED, Class::Process)
        .register(SCAN_OWED, Class::Process)
        .register(HANGS, Class::Process)
        .register(RETRY_HANGS, Class::Process)
        .register(NEXT_SCAN, Class::Process)
        .register(LISTED, Class::Process)
        .pool(LOOKS, Class::Process, LOOKS_AT_ONCE)
        .pool(ONE_CHANGE, Class::Process, 1)
        .pool(SAVES, Class::Process, 1)
        .pool(FOLLOWS, Class::Process, FOLLOWS_AT_ONCE)
        .transition(
            effectful(LOOK, look)
                .consumes(FILE_HINT)
                .consumes(LOOKS)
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
            effectful(SCAN, |r, s| {
                (r.present(SCAN_OWED, s.as_str()) && !pending(r, RETRY_HANGS, VAULT))
                    .then(Content::new)
            })
            .consumes(SCAN_OWED)
            .fact(SCAN_OWED)
            .fact(NEXT_SCAN)
            .fact(FILE_HINT)
            .fact(LISTED)
            .fact(LEFT),
        )
        .transition(job(TAKE_IN, take_in, 40).reads(ON_DISK))
        .transition(job(WRITE_OUT, write_out, 30).reads(PAGE_NOW))
        .transition(alone(job(TAKE_SLOT, take_slot, 50), false))
        .transition(job(GIVE_ANSWER, give_answer, 60).reads(ANSWER))
        .transition(alone(
            job(REMOVE_SLOT, remove_slot, 20),
            planted_faults::fault!("holon-file-sync::a-removal-runs-beside-a-look", false, true),
        ))
        .transition(alone(
            effectful(LOOK_SLOT, look_slot)
                .consumes(LOOKS)
                .fact(HANGS)
                .fact(SLOT)
                .fact(UNSAVED),
            planted_faults::fault!("holon-file-sync::a-look-runs-beside-a-removal", false, true),
        ))
        .transition(
            effectful(SAVE_STORE, save_store)
                .reads(STORE_NOW)
                .reads(STORE_SAVED)
                .fact(STORE_SAVED),
        )
        .transition(
            effectful(SAVE_RECORDS, save_records)
                .consumes(SAVES)
                .reads(UNSAVED)
                .fact(UNSAVED)
                .fact(RECORD)
                .fact(HOME)
                .fact(SLOT)
                .fact(PAGE_SLOTS)
                .fact(FOLLOW_OWED)
                .fact(PAGE_NOW)
                .priority(70),
        )
        .transition(
            effectful(FOLLOW, follow)
                .consumes(FOLLOW_OWED)
                .consumes(FOLLOWS)
                .fact(HANGS)
                .fact(FOLLOW_OWED)
                .fact(UNSAVED)
                .priority(65),
        )
}
