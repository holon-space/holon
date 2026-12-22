//! The places of the net and the form of their tokens. Every field is text.

use holon_api::Value;
use holon_net::exec::Content;

use crate::file_port::DiskSeen;
use crate::record::Base;
use crate::types::Shown;
use crate::types::TextHash;

pub const VAULT: &str = "vault";

/// `awake`, `wall`: ms. Per subject, written when a time of its rows came;
/// absent: 0.
pub const CLOCK: &str = "Clock";
/// `phase`: start | running | stopping.
pub const PHASE: &str = "Phase";
/// Files the first listing named that had no look yet: `n`.
pub const LEFT: &str = "FirstLooksLeft";
/// Something happened to the file: look now.
pub const FILE_HINT: &str = "FileHint";
/// Present: a listing named the file a page. A file without a record is
/// taken in only then, so a kept copy or a conflict file never becomes a page.
pub const LISTED: &str = "ListedPage";
/// `at`: the next try after a look that failed.
pub const LOOK_AGAIN: &str = "LookAgain";
/// `at`: a program can still write into the page that Holon wrote.
pub const SETTLES: &str = "Settles";
/// `seen` (see [`seen`]), `stamp`, `look`: the number of this look.
pub const ON_DISK: &str = "OnDisk";
/// `page`, `base` (as `seen`), `open`, `open_slot`, `marked`, `refused_saw`,
/// `refused_page`, `taken` (the page number that the file was last written at,
/// or found equal to), `owes` 1|0: written only after the save of the
/// records.
pub const RECORD: &str = "Record";
/// `file`.
pub const HOME: &str = "Home";
/// `pending` 1|0: a listed file can be the home of a page without the net
/// knowing it, so no page gets its first file now.
pub const HOME_WAITS: &str = "HomeWaits";
/// `no`: bumped for each change of the store that the page saw;
/// [`NO_PAGE`]: no file names this page any more.
pub const PAGE_NOW: &str = "PageNow";
pub const NO_PAGE: &str = "-";
/// `file` ("" = none), `look`, `page_no`, `until` ("" = no time): a job of this
/// subject ended without a change and is not started again before one of them
/// moved. `damaged`, `damaged_no`: the damaged page that it read ("" = none),
/// and the change of this page before the read.
pub const WAITED_FILE: &str = "WaitedFile";
pub const WAITED_PAGE: &str = "WaitedPage";
/// `pending` 1|0, `doc`, `no`, `at`: changes of records that wait for their
/// save, and before it for a save of `doc` that holds `no`. Subject: the file,
/// or [`NOTES`].
pub const UNSAVED: &str = "Unsaved";
pub const NOTES: &str = "\0notes";
/// `no`, per document of the store.
pub const STORE_NOW: &str = "StoreNow";
/// `no`: the disk has the store up to this change; it goes down when an older
/// save lands late. `at`: the next try. `asked`: counts what asks for a save
/// without a change that was told; `answered`: the last one that a save holds.
pub const STORE_SAVED: &str = "StoreSaved";
/// `page`, `file`, `decided`, `seen`, `since` (ms awake of the last new
/// stamp), `first_diff` (ms awake, "" = seen is decided), `changed` (ms
/// awake), `came_off` (wall ms), `look_at`, `look_text` 1|0, `needs_no`,
/// `needs_page` (the number of the page whose file has the text of the slot),
/// `removed` 1|0, `compare` 1|0 (its text was taken in before the start, and
/// no job compared it with the store since), `old` 1|0 (came off more than a
/// day before the row was made), `news_before` 1|0 (an unreadable slot held
/// news at its last readable look).
pub const SLOT: &str = "Slot";
/// Present: no look, take-in or removal of this slot runs, also none that
/// hangs. A look in the middle of a removal would see an empty slot.
pub const SLOT_FREE: &str = "SlotFree";
/// `names`: the slots of the page, one per line. `over`: those of them that
/// go because the page has too many.
pub const PAGE_SLOTS: &str = "PageSlots";
/// `at` (ms awake).
pub const LAST_WRITE: &str = "LastWrite";
/// `pending` 1|0, `at`, and what the last try read: `seen`, `page_no`
/// ("" = no try yet). The next try comes at `at`, or when one of them moved.
pub const ANSWER: &str = "Answer";
/// `pending` 1|0, `at`.
pub const FOLLOW_OWED: &str = "FollowOwed";
/// `pending` 1|0: an effect of this file passed its time limit and did not
/// end yet; only this file waits for it.
pub const HANGS: &str = "Hangs";
/// `pending` 1|0, per document of the store, [`SAVES`] and [`VAULT`]: a save or
/// a listing hangs and its retry hangs too, so no third one starts.
pub const RETRY_HANGS: &str = "RetryHangs";
pub const SCAN_OWED: &str = "ScanOwed";
/// `at`.
pub const NEXT_SCAN: &str = "NextScan";

pub const LOOKS: &str = "Looks";
pub const LOOKS_AT_ONCE: u32 = 8;
pub const ONE_CHANGE: &str = "OneChange";
pub const SAVES: &str = "Saves";
pub const FOLLOWS: &str = "Follows";
/// After an update each file owes its rows and images at once.
pub const FOLLOWS_AT_ONCE: u32 = 4;

pub fn content<const N: usize>(fields: [(&str, String); N]) -> Content {
    fields
        .into_iter()
        .map(|(k, v)| (k.to_string(), Value::String(v)))
        .collect()
}

pub fn field(content: &Content, name: &str) -> String {
    match content.get(name) {
        Some(Value::String(s)) => s.clone(),
        other => panic!("file sync net: field '{name}' is {other:?}"),
    }
}

/// `seen` of a slot whose file has a second name: it is neither taken in nor
/// removed.
pub const SECOND_NAME: &str = "second";

/// `seen` of a slot that says nothing about its text.
pub fn no_text(seen: &str) -> bool {
    matches!(seen, "unreadable" | "empty" | "unlooked" | SECOND_NAME)
}

/// Of a slot whose `seen` is a text.
pub fn modified_ns(seen: &str) -> i128 {
    let ns = seen.split('/').next().expect("a split has a first part");
    ns.parse()
        .unwrap_or_else(|_| panic!("{seen:?} starts with no time stamp"))
}

pub fn num(text: &str) -> i64 {
    text.parse()
        .unwrap_or_else(|_| panic!("file sync net: {text:?} is no number"))
}

pub fn hex(hash: &TextHash) -> String {
    hash.0.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn text_seen(text: &str) -> String {
    format!("t:{}", hex(&TextHash::of(text)))
}

/// `t:<hash>` for a whole text; the other states have a word of their own.
pub fn seen(disk: &DiskSeen) -> String {
    match disk {
        DiskSeen::Text(shown) => text_seen(&shown.text),
        DiskSeen::CutInLetter(shown) => format!("cut:{}", hex(&TextHash::of(&shown.text))),
        DiskSeen::Gone(_) => "gone".into(),
        DiskSeen::FolderNotPresent => "nofolder".into(),
        DiskSeen::Unreadable(_) => "unreadable".into(),
    }
}

pub fn stamp(disk: &DiskSeen) -> String {
    match disk {
        DiskSeen::Text(Shown { stamp, .. }) | DiskSeen::CutInLetter(Shown { stamp, .. }) => {
            format!("{}/{}/{}", stamp.modified_ns, stamp.size, stamp.inode)
        }
        DiskSeen::Gone(_) | DiskSeen::FolderNotPresent | DiskSeen::Unreadable(_) => String::new(),
    }
}

pub fn base(base: &Base) -> String {
    match base {
        Base::Known { text, .. } => text_seen(text),
        Base::None => "none".into(),
        Base::NotKnown(_) => "notknown".into(),
    }
}

/// A text that ends in the middle of a letter counts as its whole letters: a
/// record holds only those.
pub fn same_text(a: &str, b: &str) -> bool {
    let hash = |seen| str::strip_prefix(seen, "cut:").or(str::strip_prefix(seen, "t:"));
    a == b || hash(a).is_some_and(|a| hash(b) == Some(a))
}

/// The file shows its last sync. No sync yet and no file is the same state.
pub fn at_base(seen: &str, base: &str) -> bool {
    same_text(seen, base) || (base == "none" && seen == "gone")
}

/// The file still shows the text that was refused. When it was refused because
/// it is cut, the whole text with the same letters is another one.
pub fn shows_refused(refused_saw: &str, seen: &str) -> bool {
    refused_saw == seen || !refused_saw.starts_with("cut:") && same_text(refused_saw, seen)
}

/// A refusal of a text ends when the file shows another one.
pub fn refusal_counts(refused_saw: &str, seen: &str) -> bool {
    refused_saw.is_empty() || shows_refused(refused_saw, seen)
}

pub fn flag(b: bool) -> String {
    if b { "1" } else { "0" }.into()
}
