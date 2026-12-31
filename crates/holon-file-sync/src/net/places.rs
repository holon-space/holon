//! The places of the net and the form of their tokens. Every field is text.

use holon_api::Value;
use holon_net::exec::Content;

use crate::file_port::DiskSeen;
use crate::record::Base;
use crate::record::Held;
use crate::record::Holds;
use crate::record::Row;
use crate::record::Wait;
use crate::record::second_file;
use crate::types::Stamp;
use crate::types::TextHash;

pub const VAULT: &str = "vault";

/// `awake`, `wall`: ms. Per subject, written when a time of its rows came;
/// absent: 0.
pub const CLOCK: &str = "Clock";
/// `phase`: start | running | stopping.
pub const PHASE: &str = "Phase";
/// Files that Holon writes too, that the first listing named and that had no
/// look yet: `n`.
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
/// `seen` (see [`seen`]), `stamp`, `look`: the number of this look,
/// `backlog` 1|0: only the first look of the start saw the file. `page`: the
/// page that the text names; "": none, or no text. `went` 1|0: a look found no
/// file here, and no text since then names a page. `had`: the stamp of its last
/// text when it is gone and that text shows the page of its record; "": not
/// known.
pub const ON_DISK: &str = "OnDisk";
/// `files`, one per line: the last look at them gave a text that names this
/// page, and none of them went since. `lines`, one per line: they show the id
/// of this page as a line; written while the page has a [`HOME`].
pub const SHOWN: &str = "Shown";
/// `page`, `base` (as `seen`), `open`, `open_slot`, `marked`, `moved` 1|0 (see
/// [`MOVED_LINES`]), `refused_saw`,
/// `refused_page`, `taken` (the page number that the file was last written at,
/// or found equal to), `owes` 1|0, `beside` (of a refused copy: the file that
/// has the page; "": none), `refused_beside` 1|0 (its waits are for the file
/// that has the page, not for its lines), `waits` (see [`wait_lines`]), `again`
/// 1|0 (its waits are from before the first looks of this start), `waits_until`
/// (ms awake; "": no line waits for a time): written only after the save of the
/// records. Only `ended`: the record ended, and the row goes at once.
pub const RECORD: &str = "Record";
/// `at` (ms awake), of the vault: the last look that found a file gone or with
/// the text of another page.
pub const LAST_LEFT: &str = "LastLeft";
/// `at`, of the vault: the next listing that can prove files gone. "": only
/// after a listing that could read each folder.
pub const PROOF_OWED: &str = "ProofOwed";
/// Of the vault. `at` (ms awake): the start of the last listing that proves a
/// file gone when it does not name it. `clean` 1|0: at its end [`UNKNOWN`] had
/// no file that is read soon, and since then none of the others was read. A
/// later read proves nothing, so only a listing sets it.
pub const PROOF: &str = "Proof";
/// `files`, one per line, of the vault: see [`crate::job::Given::silent`].
/// Absent: none yet. It proves nothing, so it does not wait for [`PROOF`].
pub const SILENT_FILES: &str = "SilentFiles";
/// `files`, one per line, of the vault: each place that can have any page (see
/// [`Told`]). A file that nobody can read is none while its stamp is the one of
/// its last known text: it has only its own page. `stamps`, a line for each of
/// `files`: its stamp in the last listing; "": none, or it is read soon.
///
/// [`Told`]: super::whereis::Told
pub const UNKNOWN: &str = "Unknown";
/// `at` (ms awake), per page: since when only places that nobody can read now
/// keep it (UNREADABLE60-1987). "": a file shows the page again.
pub const HELD: &str = "Held";
/// Of the vault, while no known file is left in it (see
/// [`crate::notice::What::GoneTogether`]): `pending` 1|0. `pages`, one per
/// line: they went at one look with all others.
pub const NONE_LEFT: &str = "NoneLeft";
/// `pending` 1|0, per page: it stays without a file. `at`: the file that took
/// the page with it, while the page still has to leave the store; "": the page
/// stays.
pub const NO_FILE: &str = "NoFile";
/// `file`.
pub const HOME: &str = "Home";
/// `pending` 1|0: a listed file can be the home of a page without the net
/// knowing it, so no page gets its first file now.
pub const HOME_WAITS: &str = "HomeWaits";
/// `no`: bumped for each change of the store that the page saw;
/// [`NO_PAGE`]: no file names this page any more. `edited` 1|0: the user
/// changed it on this device since the start.
pub const PAGE_NOW: &str = "PageNow";
pub const NO_PAGE: &str = "-";
/// `file` ("" = none), `look`, `page_no`, `until` ("" = no time): a job of this
/// subject ended without a change and is not started again before one of them
/// moved. `damaged`, `damaged_no`: the damaged page that it read ("" = none),
/// and the change of this page before the read. `alone`, `synced` (see
/// [`pages_synced`]): as in the input of the job. `path` ("" = none): the page
/// waits until this path, which another page has or which nobody can read,
/// shows something else (`synced`: see [`path_shows`]).
pub const WAITED_FILE: &str = "WaitedFile";
pub const WAITED_PAGE: &str = "WaitedPage";
/// Per page, of the job that decides about a page that lost its file.
pub const WAITED_LOST: &str = "WaitedLost";
/// `pending` 1|0, `doc`, `no`, `at`: changes of records that wait for their
/// save, and before it for a save of `doc` that holds `no`, and for those of
/// `also` ("doc no", one per line). Subject: each file and page that the save
/// is about, or [`NOTES`]; `key`: the one of them that starts it.
pub const UNSAVED: &str = "Unsaved";
pub const NOTES: &str = "\0notes";
/// `holders` (lines), of the vault: each slot and each hung write which can
/// hold the file of any page but its own, see [`CanHold`]. Absent: none did
/// since the start.
pub const NOT_KNOWN: &str = "NotKnown";
/// `files` (lines), of the vault: each file whose record has a line that
/// another take-in moved ([`LineMark::Copy`]). Absent: none had since the
/// start.
///
/// [`LineMark::Copy`]: crate::record::LineMark::Copy
pub const MOVED_LINES: &str = "MovedLines";
/// `no`, per document of the store.
pub const STORE_NOW: &str = "StoreNow";
/// `no`: the disk has the store up to this change; it goes down when an older
/// save lands late. `at`: the next try. `asked`: counts what asks for a save
/// without a change that was told; `answered`: the last one that a save holds.
pub const STORE_SAVED: &str = "StoreSaved";
/// `page`, `file`, `decided`, `seen`, `since` (ms awake of the last new
/// stamp), `first_diff` (ms awake, "" = seen is decided), `changed` (ms
/// awake), `tell_at` (ms awake: news is told from then on), `came_off` (wall
/// ms), `look_at`, `look_text` 1|0, `needs_no`,
/// `needs_page` (the number of the page whose file has the text of the slot),
/// `removed` 1|0, `compare` 1|0 (its text was taken in before the start, and
/// no job compared it with the store since), `old` 1|0 (came off more than a
/// day before the row was made), `news_before` 1|0 (an unreadable slot held
/// news at its last readable look), `lost_id` 1|0 (a job read a text without
/// the page id that the text before it had), `holds`: see [`holds`].
pub const SLOT: &str = "Slot";
/// Present: no look, take-in or removal of this slot runs, also none that
/// hangs. A look in the middle of a removal would see an empty slot.
pub const SLOT_FREE: &str = "SlotFree";
/// `names`: the slots of the page, one per line. `over`: those of them that
/// go because the page has too many.
pub const PAGE_SLOTS: &str = "PageSlots";
/// `at` (ms awake).
pub const LAST_WRITE: &str = "LastWrite";
/// `line`: the line of the last write, the last file of the backlog or the last
/// slot that was only compared. `writes`: the writes since the last job that
/// was none.
pub const LAST_TURN: &str = "LastTurn";
/// `no`: the highest number of the store that went into this line, per line
/// and document.
pub const LAST_NEED: &str = "LastNeed";
/// `pending` 1|0, `at`, and what the last try read: `seen`, `page_no`
/// ("" = no try yet). The next try comes at `at`, or when one of them moved.
pub const ANSWER: &str = "Answer";
/// `pending` 1|0, `at`.
pub const FOLLOW_OWED: &str = "FollowOwed";
/// `pending` 1|0: an effect of this file passed its time limit and did not
/// end yet; only this file waits for it.
/// `write` 1|0: it is the write of a page.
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
/// Per file that Holon only reads. `news`: it changed while Holon runs, so its
/// work goes before the backlog of the others.
pub const ONLY_READ: &str = "OnlyRead";
/// `file`: per page whose id comes from the path of a listed file that Holon
/// only reads. While that file is there, the page gets no other one.
pub const ONLY_READ_PAGE: &str = "OnlyReadPage";
/// The looks and follows of all these files together: a vault can have
/// thousands, and a person waits for none of them.
pub const ONLY_READ_TURN: &str = "OnlyReadTurn";
/// `news`: whose call had that turn last, see [`ONLY_READ`].
pub const ONLY_READ_LAST: &str = "OnlyReadLast";

pub fn content<const N: usize>(fields: [(&str, String); N]) -> Content {
    fields
        .into_iter()
        .map(|(k, v)| (k.to_string(), Value::String(v)))
        .collect()
}

/// For a row of a record: the file is one of [`MOVED_LINES`]. A record that
/// ended has no such field.
pub fn has_moved(record: &Content) -> bool {
    matches!(record.get("moved"), Some(Value::String(s)) if s == "1")
}

/// Is this the record of a second file of its page? The content of a record
/// that has ended has no such field.
pub fn is_second_file(record: &Content) -> bool {
    matches!(record.get("beside"), Some(Value::String(s)) if !s.is_empty())
}

/// The files of the records in these rows, each with [`has_moved`].
pub fn records_of(rows: &[(&str, String, Content)]) -> Vec<(String, bool)> {
    (rows.iter().filter(|(place, ..)| *place == RECORD))
        .map(|(_, file, c)| (file.clone(), has_moved(c)))
        .collect()
}

pub fn field(content: &Content, name: &str) -> String {
    match content.get(name) {
        Some(Value::String(s)) => s.clone(),
        other => panic!("file sync net: field '{name}' is {other:?}"),
    }
}

/// `seen` of a slot whose file has a second name and is not the one that Holon
/// took off: it is neither taken in nor removed.
pub const SECOND_NAME: &str = "second";

/// `seen` of a slot that says nothing about its text.
pub fn no_text(seen: &str) -> bool {
    matches!(seen, "unreadable" | "empty" | "unlooked" | SECOND_NAME)
}

/// The other page of the text in a slot. "": none.
pub fn holds(slot: &Holds) -> String {
    match slot {
        Holds::Own => String::new(),
        Holds::Other(page) => page.as_str().to_string(),
        Holds::NotKnown => NOT_KNOWN.to_string(),
    }
}

/// A line of [`NOT_KNOWN`]. An id can have a blank, but no tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanHold {
    /// Since when (ms awake).
    pub since: i64,
    pub page: String,
    /// The slot, or a name that no slot has for a hung write.
    pub name: String,
}

impl CanHold {
    pub fn line(&self) -> String {
        format!("{}\t{}\t{}", self.since, self.page, self.name)
    }

    /// Those that can hold the file of `page`. What came off after `proof`, the
    /// start of the listing that proves the file gone, is a file that the
    /// listing named.
    pub fn of_page(holders: &str, page: &str, proof: i64) -> Vec<CanHold> {
        let parse = |line: &str| {
            let mut fields = line.splitn(3, '\t').map(str::to_string);
            let mut next = || fields.next().expect("a holder has three fields");
            CanHold {
                since: next().parse().expect("a time"),
                page: next(),
                name: next(),
            }
        };
        let mut holders = Vec::from_iter(holders.lines().map(parse));
        holders.retain(|h| h.page != page && h.since <= proof);
        holders
    }
}

/// The slot can hold the file of any page: no job read its text of now.
pub fn can_hold_any(slot: &Content) -> bool {
    let [seen, decided] = ["seen", "decided"].map(|name| field(slot, name));
    let read = seen == "empty" || seen == decided && field(slot, "holds") != NOT_KNOWN;
    field(slot, "removed") == "0" && !read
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

/// The hash that [`text_seen`] wrote.
pub fn hash_seen(seen: &str) -> Option<TextHash> {
    let hex = seen.strip_prefix("t:")?;
    let byte = |at: usize| u8::from_str_radix(&hex[2 * at..][..2], 16).expect("hex wrote it");
    Some(TextHash(std::array::from_fn(byte)))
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

/// The stamp that [`stamp`] wrote for a text.
pub fn stamp_of(text: &str) -> Stamp {
    let parts: Vec<&str> = text.trim_end_matches(NO_PROOF).split('/').collect();
    let [ns, size, inode] = parts[..] else {
        panic!("file sync net: {text:?} is no stamp of a text")
    };
    Stamp {
        modified_ns: ns.parse().expect("the time of a stamp is a number"),
        size: size.parse().expect("the size of a stamp is a number"),
        inode: inode.parse().expect("the inode of a stamp is a number"),
    }
}

/// The end of a stamp that equals no stamp of a listing.
pub const NO_PROOF: char = '?';

/// The stamp of a look with which a file still has the text of this look.
pub fn proof_of(text: &str) -> Option<Stamp> {
    (!text.is_empty() && !text.ends_with(NO_PROOF)).then(|| stamp_of(text))
}

pub fn stamp_text(stamp: &Stamp) -> String {
    format!("{}/{}/{}", stamp.modified_ns, stamp.size, stamp.inode)
}

pub fn stamp(disk: &DiskSeen) -> String {
    match disk {
        DiskSeen::Text(shown) | DiskSeen::CutInLetter(shown) => match shown.proof() {
            Some(stamp) => stamp_text(&stamp),
            None => format!("{}{NO_PROOF}", stamp_text(&shown.stamp)),
        },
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

/// The text with news that a look read, that no take-in decided, and whose page
/// is not at the path any more ([`crate::job::Given::read_before`]).
pub fn read_before(
    mut row: impl FnMut(&str, &str, &str) -> Option<String>,
    file: &str,
) -> Option<String> {
    let before = row(ON_DISK, file, "before").filter(|before| !before.is_empty())?;
    let page = row(ON_DISK, file, "before_page")?;
    let synced = |base: Option<String>| base.is_some_and(|base| at_base(&before, &base));
    let at_home = (!page.is_empty())
        .then(|| row(HOME, &page, "file"))
        .flatten()
        .filter(|home| !home.is_empty() && home != file)
        .is_some_and(|home| synced(row(RECORD, &home, "base")));
    let refused = planted_faults::fault!(
        "holon-file-sync::a-refused-text-that-was-read-ends-before-a-person-is-told",
        false,
        row(RECORD, file, "refused_saw").is_some_and(|saw| shows_refused(&saw, &before))
    );
    (!at_home && !synced(row(RECORD, file, "base")) && !refused).then_some(before)
}

/// A refusal of a text ends when the file shows another one.
pub fn refusal_counts(refused_saw: &str, seen: &str) -> bool {
    refused_saw.is_empty() || shows_refused(refused_saw, seen)
}

/// The [`Held::Unreadable`] of a wait in its line.
const UNREADABLE: &str = "unreadable";
/// The [`Held::Silent`] of a wait in its line.
const SILENT: &str = "silent";

/// One line for each wait: the place of the row, the hash that it held
/// ([`UNREADABLE`], "": none), and its subject.
pub fn wait_lines(waits: &[Wait]) -> String {
    let line = |wait: &Wait| {
        let (place, subject) = match &wait.row {
            Row::OnDisk(file) => (ON_DISK, file.as_str()),
            Row::Record(file) => (RECORD, file.as_str()),
            Row::Slot(slot) => (SLOT, slot.0.as_str()),
            Row::Page(page) => (HOME, page.as_str()),
            Row::FreePath(file) => (FREE_PATH, file.as_str()),
            Row::NoFile(page) => (NO_FILE, page.as_str()),
        };
        let held = match &wait.held {
            Held::Text(hash) => hex(hash),
            Held::Unreadable => UNREADABLE.into(),
            Held::Silent => SILENT.into(),
            Held::Nothing => String::new(),
        };
        format!("{place} {held} {subject}")
    };
    waits.iter().map(line).collect::<Vec<_>>().join("\n")
}

/// A wait for a path that no other file has now, with the number of the last
/// look at it. It is no hash.
const FREE: &str = "free";
const FREE_PATH: &str = "FreePath";
/// The same while another file has the path.
const TAKEN: &str = "taken";

/// The page lost its path to another page, and its file can still be at a path
/// that nobody read.
fn replaced_unproven(row: &mut RowOf<'_>, page: &str) -> bool {
    row(NO_FILE, page, "unproven").as_deref() == Some("1")
}

type RowOf<'a> = dyn FnMut(&str, &str, &str) -> Option<String> + 'a;

/// What each row that a wait of `file` names held, and what it holds now: the
/// text of a file, of its last sync with the marks, or decided in a slot.
/// `pages`: the waits for the file or the path of another page, which a write
/// ends; else those of a take-in.
/// Reads only these rows.
fn waited_rows(row: &mut RowOf<'_>, file: &str, pages: bool) -> Vec<(String, String)> {
    let waits = row(RECORD, file, "waits").unwrap_or_default();
    let lines = waits.lines().map(|line| {
        let mut parts = line.splitn(3, ' ');
        let mut part = || parts.next().expect("a wait has three parts").to_string();
        (part(), part(), part())
    });
    let lines = lines.filter(|(place, ..)| [HOME, FREE_PATH].contains(&place.as_str()) == pages);
    let is_free = |row: &mut RowOf<'_>, path: &str| {
        row(ON_DISK, path, "seen").is_none_or(|seen| seen == "gone")
            && row(RECORD, path, "open").is_none()
            && row(UNSAVED, path, "pending").as_deref() != Some("1")
    };
    let synced = |row: &mut RowOf<'_>, file: &str| {
        row(RECORD, file, "synced").map(|hash| format!("t:{hash}"))
    };
    let now = |(place, held, subject): (String, String, String)| {
        if place == FREE_PATH {
            let free = planted_faults::fault!(
                "holon-file-sync::a-page-waits-for-ever-for-the-name-of-another-one",
                is_free(row, &subject),
                false
            );
            if !free {
                return (TAKEN.into(), TAKEN.into());
            }
            let look = row(ON_DISK, &subject, "look").unwrap_or_default();
            return (held, format!("{FREE}{look}"));
        }
        if place == ON_DISK
            && planted_faults::fault!(
                "holon-file-sync::a-take-in-does-not-hear-that-the-file-it-waits-for-is-a-placeholder",
                (row(SILENT_FILES, VAULT, "files")
                    .unwrap_or_default()
                    .lines())
                .any(|f| f == subject),
                false
            )
        {
            return (held, SILENT.into());
        }
        let now = match place.as_str() {
            ON_DISK => row(ON_DISK, &subject, "seen"),
            // No line waits for a second file of a page.
            RECORD
                if row(RECORD, file, "beside").is_none_or(|home| home.is_empty())
                    && row(RECORD, &subject, "base").as_deref() == Some("none")
                    && planted_faults::fault!(
                        "holon-file-sync::a-cut-line-does-not-hear-that-the-file-with-its-paste-is-a-second-one",
                        row(RECORD, &subject, "refused_beside").as_deref() == Some("1"),
                        false
                    ) =>
            {
                return (held, hex(&second_file()));
            }
            RECORD => synced(row, &subject),
            SLOT => row(SLOT, &subject, "decided"),
            HOME => row(HOME, &subject, "file")
                .filter(|home| !home.is_empty())
                // Its next file can have the text of the last sync again.
                .filter(|home| {
                    planted_faults::fault!(
                        "holon-file-sync::a-write-does-not-hear-that-the-file-of-the-other-page-is-back",
                        row(ON_DISK, home, "seen").as_deref() != Some("gone"),
                        true
                    )
                })
                .and_then(|home| synced(row, &home)),
            NO_FILE => {
                return (
                    held,
                    if replaced_unproven(row, &subject) {
                        UNREADABLE.into()
                    } else {
                        String::new()
                    },
                );
            }
            other => panic!("no wait is for {other}"),
        };
        let hash = now.as_deref().and_then(|now| {
            if place == ON_DISK && matches!(now, "unreadable" | "nofolder") {
                return Some(UNREADABLE);
            }
            now.strip_prefix("t:")
                .or_else(|| now.strip_prefix("cut:"))
                .or_else(|| Some(now.split_once('|')?.1))
        });
        (held, hash.unwrap_or_default().to_string())
    };
    lines.map(now).collect()
}

/// The file shows a refused text and not the one of the last sync. No line of
/// it is decided, so what its lines wait for starts nothing before another
/// text.
pub fn lines_are_refused(
    row: &mut impl FnMut(&str, &str, &str) -> Option<String>,
    file: &str,
) -> bool {
    let mut has = |place, name| row(place, file, name).unwrap_or_default();
    let (base, seen) = (has(RECORD, "base"), has(ON_DISK, "seen"));
    planted_faults::fault!(
        "holon-file-sync::a-line-that-waits-beside-a-refused-text-starts-its-take-in-for-ever",
        planted_faults::fault!(
            "holon-file-sync::a-second-file-that-is-no-page-is-taken-in-for-ever",
            true,
            base != "none"
        ) && has(RECORD, "refused_beside") != "1"
            && !at_base(&seen, &base)
            && shows_refused(&has(RECORD, "refused_saw"), &seen),
        false
    )
}

/// See [`ONLY_READ_PAGE`].
pub fn is_of_only_read(
    mut row: impl FnMut(&str, &str, &str) -> Option<String>,
    page: &str,
) -> bool {
    row(ONLY_READ_PAGE, page, "file")
        .is_some_and(|file| row(ON_DISK, &file, "seen").is_none_or(|seen| seen != "gone"))
}

/// A row that the take-in of `file` waits for changed, or a start came. Without
/// a text there is nothing to ask again; a file that comes back has a new look.
pub fn wait_ended(mut row: impl FnMut(&str, &str, &str) -> Option<String>, file: &str) -> bool {
    if lines_are_refused(&mut row, file) {
        return false;
    }
    let mut rows = waited_rows(&mut row, file, false);
    // A refused copy has no write, so its wait for a page is one of the
    // take-in.
    if row(RECORD, file, "beside").is_some_and(|home| !home.is_empty()) {
        rows.extend(waited_rows(&mut row, file, true));
    }
    if rows.is_empty() || row(PHASE, VAULT, "phase").as_deref() == Some("start") {
        return false;
    }
    let seen = row(ON_DISK, file, "seen");
    let has_text = seen.is_some_and(|seen| seen.starts_with("t:") || seen.starts_with("cut:"));
    if planted_faults::fault!(
        "holon-file-sync::a-file-without-a-text-asks-again-after-its-wait",
        !has_text,
        false
    ) {
        return false;
    }
    let again = planted_faults::fault!(
        "holon-file-sync::a-wait-from-before-a-start-is-not-asked-again",
        row(RECORD, file, "again").as_deref() == Some("1"),
        false
    );
    again
        || planted_faults::fault!(
            "holon-file-sync::a-wait-does-not-end-when-its-row-changes",
            rows.iter().any(|(held, now)| {
                held != now
                    && planted_faults::fault!(
                        "holon-file-sync::a-file-waits-for-an-unreadable-home-that-went",
                        true,
                        held != UNREADABLE || !now.is_empty()
                    )
            }),
            false
        )
}

/// The file of a page that the write of `file` waits for has another last
/// sync: the ones of all these pages now. "": none changed.
pub fn pages_synced(mut row: impl FnMut(&str, &str, &str) -> Option<String>, file: &str) -> String {
    let rows = waited_rows(&mut row, file, true);
    if !planted_faults::fault!(
        "holon-file-sync::a-write-waits-though-the-file-of-the-other-page-has-the-line",
        rows.iter().any(|(held, now)| held != now),
        false
    ) {
        return String::new();
    }
    let now: Vec<String> = rows.into_iter().map(|(_, now)| format!("{now};")).collect();
    now.concat()
}

/// See [`pages_synced`]: the write that a taken path refused can go again. The
/// path is free, or the file of another page has the line that the write left.
pub fn path_wait_ended(synced: &str) -> bool {
    synced.split(';').any(|now| {
        now.starts_with(FREE)
            || planted_faults::fault!(
                "holon-file-sync::a-write-beside-a-taken-path-does-not-wait-for-the-other-file",
                now == TAKEN,
                false
            )
    })
}

/// What a page without a file waits for at its path: the text there, the page
/// of the record, and if a save of it is still owed. A file that went can be an
/// unread one, so then also if there is such a file, and if a placeholder
/// stands at the path.
pub fn path_shows(mut row: impl FnMut(&str, &str, &str) -> Option<String>, path: &str) -> String {
    let [seen, page, pending] = [(ON_DISK, "seen"), (RECORD, "page"), (UNSAVED, "pending")]
        .map(|(place, name)| row(place, path, name).unwrap_or_default());
    let unread = planted_faults::fault!(
        "holon-file-sync::a-page-behind-a-file-that-goes-unread-later-waits-without-a-notice",
        seen == "gone",
        false
    )
    .then(|| flag(row(UNKNOWN, VAULT, "files").is_some_and(|files| !files.is_empty())))
    .unwrap_or_default();
    let silent = planted_faults::fault!(
        "holon-file-sync::a-page-whose-path-shows-to-be-a-placeholder-later-waits-without-a-notice",
        row(SILENT_FILES, VAULT, "files").is_some_and(|files| files.lines().any(|f| f == path)),
        false
    );
    [seen, page, pending, unread, flag(silent)].join(";")
}

/// The file still shows the text that was refused beside `home`.
pub fn is_refused_copy(
    mut row: impl FnMut(&str, &str, &str) -> Option<String>,
    file: &str,
    home: &str,
) -> bool {
    let saw = row(RECORD, file, "refused_saw").unwrap_or_default();
    planted_faults::fault!(
        "holon-file-sync::an-open-write-waits-for-ever-beside-a-refused-copy",
        row(RECORD, file, "beside").as_deref() == Some(home)
            && !saw.is_empty()
            && row(ON_DISK, file, "seen").is_some_and(|seen| shows_refused(&saw, &seen)),
        false
    )
}

/// The page of a refused copy. A file that had another page keeps the record of
/// that one.
pub fn page_of_copy(mut row: impl FnMut(&str, &str, &str) -> Option<String>, copy: &str) -> String {
    row(RECORD, copy, "page").expect("it has a record")
}

/// The home of a copy has a text without an id: a person is asked about it. Not
/// when that text came to the path after the home went.
pub fn lost_its_id(mut row: impl FnMut(&str, &str, &str) -> Option<String>, home: &str) -> bool {
    row(ON_DISK, home, "seen").is_some_and(|seen| seen != "gone")
        && row(ON_DISK, home, "page").is_none_or(|page| page.is_empty())
        && !went(row, home)
}

pub fn went(mut row: impl FnMut(&str, &str, &str) -> Option<String>, file: &str) -> bool {
    planted_faults::fault!(
        "holon-file-sync::a-new-text-at-the-path-of-a-file-that-went-keeps-the-page-from-its-copy",
        row(ON_DISK, file, "went").as_deref() == Some("1"),
        false
    )
}

pub fn flag(b: bool) -> String {
    if b { "1" } else { "0" }.into()
}
