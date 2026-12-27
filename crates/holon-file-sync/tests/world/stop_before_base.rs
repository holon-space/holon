//! Holon stops in the middle of the read of a changed file. The texts and the
//! wanted ends are those of the rig `file_sync_text_merge_keeps_deletes` of the
//! app: whatever stop, the next start keeps the edits of both sides.
//!
//! No draw: the table is short, and each case runs with a stop before each
//! call of a port.

use holon_api::BlockWriteField;
use holon_api::Value;
use holon_file_sync::FileSync;
use holon_file_sync::Ports;
use holon_file_sync::format::Merge;
use holon_file_sync::format::MergeEnd;
use holon_file_sync::notice::What;
use holon_file_sync::record::Base;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::types::FileKey;

use super::calls::Hub;
use super::calls::Kind;
use super::calls::SimPorts;
use super::case::FILE;
use super::case::page_id;
use super::disk::Fault;
use super::disk::SimDisk;
use super::driver::Outside;
use super::driver::World;
use super::editors::page_lines;
use super::format::Edit;
use super::format::use_org;
use super::property::format;
use super::store::SimStore;

const BODY: &str = ":LOGBOOK:\n#+NAME: x\n:END:\nfirst\nmiddle\nlast";
const HOLON: (&str, &str) = ("first", "first of Holon");
const LATER: (&str, &str) = ("middle", "middle after the stop");
const FILE_EDITS: [(&str, &str); 3] = [
    ("last", "last of the file"),
    ("#+NAME: x", "#+NAME: y"),
    ("#+NAME: x\n", ""),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Later {
    Nothing,
    EditInTheFile,
    EditInHolon,
}

/// Holon has an edit from before the stop, and what comes after it.
const ACTS: [(bool, Later); 4] = [
    (true, Later::Nothing),
    (true, Later::EditInTheFile),
    (true, Later::EditInHolon),
    (false, Later::EditInHolon),
];

/// By characters, as the merge of the app, for a text of any length.
struct WholeMerge;

impl Merge for WholeMerge {
    fn merge(&self, base: &str, file: &str, store: &str) -> MergeEnd {
        let chars = |text: &str| text.chars().collect::<Vec<_>>();
        let base = chars(base);
        let (file, store) = (
            Edit::between(&base, &chars(file)),
            Edit::between(&base, &chars(store)),
        );
        let mut out = String::new();
        for gap in 0..=base.len() {
            out.extend(store.inserts[gap].iter().chain(&file.inserts[gap]));
            if gap < base.len() && store.keeps[gap] && file.keeps[gap] {
                out.push(base[gap]);
            }
        }
        MergeEnd::Merged(out)
    }
}

fn page_text(body: &str) -> String {
    format!(
        ":PROPERTIES:\n:ID: p1\n:END:\n#+TITLE: Notes\n* Alpha\n:PROPERTIES:\n:ID: l1\n:END:\n{body}\n"
    )
}

fn replaced(text: &str, (old, new): (&str, &str)) -> String {
    assert_eq!(text.matches(old).count(), 1, "{old:?} in {text:?}");
    text.replace(old, new)
}

fn store_text(store: &SimStore) -> String {
    let file = FileKey::parse(FILE).unwrap();
    let blocks = store.mem.subtree(&page_id());
    format().render(&file, &blocks).expect("the page").text
}

/// A person edits the line in Holon while the sync does not run.
fn holon_types(world: &mut World<'_>, edit: (&str, &str)) {
    world.store.restart(world.starts + 100);
    let line = page_lines(&world.store, &page_id()).remove(0).block;
    let write = BlockWrite::SetField {
        block: line.id,
        field: BlockWriteField::Content,
        value: Some(Value::String(replaced(&line.content, edit))),
    };
    let end = world.store.change(&[], &[write]);
    assert!(matches!(end, Applied::Done(_)), "{end:?}");
    world.store.saved = world.store.mem.clone();
    world.store.told.clear();
}

/// Lets the core work until it wants to make the call `stop`, which has no
/// effect any more. `None`: it came to rest before.
fn run_to_call(world: &mut World<'_>, stop: usize) -> Option<Kind> {
    let mut calls = 0;
    for _ in 0..1_000 {
        if !world.inbox.is_empty() {
            world.deliver(0, false);
        } else if let Some(&id) = world.free_ids().first() {
            if calls == stop {
                return Some(world.hub.open_kind(id));
            }
            calls += 1;
            world.release(id, Fault::None);
        } else if world.core.as_ref().is_some_and(FileSync::at_rest) {
            return None;
        } else {
            assert!(world.go_to_due(), "nothing can happen");
        }
    }
    panic!("no rest\n{}", world.last_steps());
}

/// Where a stop left the read of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Left {
    /// The store does not have the edit of the file.
    BeforeTheStore,
    /// The store has it, and the saved base is the old text.
    BeforeTheBase,
    /// The base is saved, and the file does not have the edit of Holon.
    BeforeTheFile,
    /// The file has the texts of both sides.
    AfterTheFile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum End {
    Ok,
    /// A program saved its older text over the file that Holon wrote, and the
    /// saved record still has the write open. The file wins, and the word of
    /// Holon stands in a kept copy.
    HolonInACopy,
    /// Limit #2082: as above, but the write is saved as closed. The program
    /// never read the word of Holon, and its save looks like a deletion of the
    /// word.
    UnreadWordGone,
    /// Nothing is lost. Holon cannot tell whether the store has the text that
    /// the stopped job read, so what it replaces stands in a kept copy too.
    NeedlessCopy,
}

/// One case with one stop: where it came, and what is wrong at the end.
/// `None`: the core was at rest before the stop. A program that saves its older
/// text then does it without a stop.
fn one_stop(
    edit: (&str, &str),
    (in_holon, later): (bool, Later),
    stop: usize,
) -> Option<(Left, Option<Kind>, Result<End, String>)> {
    let first = page_text(BODY);
    let file = FileKey::parse(FILE).unwrap();
    let parsed = format().parse(&file, &first).expect("the page");
    let mut store = SimStore::default();
    let creates = parsed.blocks.into_iter().map(|block| BlockWrite::Create {
        block: Box::new(block),
        moved_from: None,
    });
    let made = store.change(&[], &Vec::from_iter(creates));
    assert!(matches!(made, Applied::Done(_)), "{made:?}");
    store.told.clear();
    assert_eq!(store_text(&store), first, "the page of the test is no org");
    let mut disk = SimDisk::default();
    disk.create(FILE, &first);

    let hub = Hub::default();
    let sim = SimPorts { hub: hub.clone() };
    let ports = Ports {
        files: &sim,
        store: &sim,
        records: &sim,
        follow: &sim,
        format: format(),
        merge: &WholeMerge,
    };
    let mut world = World::new(ports, hub, disk, store, file);
    world.start();
    assert!(world.settle());
    assert_eq!(world.disk.text(FILE), Some(&*first));
    world.crash();

    if in_holon {
        holon_types(&mut world, HOLON);
    }
    let mut on_disk = replaced(&first, edit);
    world.disk.write_in_place(FILE, &on_disk);
    let edited = on_disk.clone();

    world.start();
    let kind = run_to_call(&mut world, stop);
    let saved_over = in_holon && later == Later::EditInTheFile;
    if kind.is_some() {
        world.crash();
        world.store.restart(world.starts + 50);
    } else if !saved_over {
        return None;
    }
    let taken = store_text(&world.store) != store_text_without(&first, in_holon);
    let record = &world.records.disk.files[0];
    let old_base = matches!(&record.base, Base::Known { text, .. } if **text == *first);
    let left = match (taken, old_base) {
        (false, true) => Left::BeforeTheStore,
        (true, true) => Left::BeforeTheBase,
        (true, false) if world.disk.text(FILE) == Some(&*edited) => Left::BeforeTheFile,
        (true, false) => Left::AfterTheFile,
        (false, false) => panic!("the base is saved before the store"),
    };
    let write_is_open = record.open_write.is_some();
    let base_has_holon = matches!(&record.base, Base::Known { text, .. } if text.contains(HOLON.1));

    let mut wanted = on_disk.clone();
    if in_holon {
        wanted = replaced(&wanted, HOLON);
    }
    match later {
        Later::Nothing => {}
        Later::EditInTheFile => {
            // The program has the text from before the start.
            on_disk = replaced(&on_disk, LATER);
            world.disk.write_in_place(FILE, &on_disk);
            wanted = replaced(&wanted, LATER);
        }
        Later::EditInHolon => {
            holon_types(&mut world, LATER);
            wanted = replaced(&wanted, LATER);
        }
    }
    if kind.is_some() {
        world.start();
    } else {
        world
            .inbox
            .push(Outside::Touched(FileKey::parse(FILE).unwrap()));
    }
    assert!(world.settle());
    assert!(world.inbox.is_empty());

    let in_store = store_text(&world.store);
    let in_file = world.disk.text(FILE).unwrap_or("no file");
    let notices = world.core.as_ref().unwrap().notices();
    let only_copies = notices
        .iter()
        .all(|n| matches!(&n.what, What::KeptCopy { lost, .. } if lost.is_empty()));
    let has_both = in_store == wanted && in_file == wanted;
    let file_wins = saved_over
        && left == Left::AfterTheFile
        && !on_disk.contains(HOLON.1)
        && in_store == on_disk
        && in_file == on_disk;
    let holon_in_a_copy = notices.iter().any(|n| match &n.what {
        What::KeptCopy { at, lost, .. } => {
            lost.is_empty()
                && world
                    .disk
                    .text(at.as_str())
                    .is_some_and(|t| t.contains(HOLON.1))
        }
        _ => false,
    });
    let end = if has_both && notices.is_empty() {
        Ok(End::Ok)
    } else if file_wins && write_is_open && notices.len() == 1 && holon_in_a_copy {
        Ok(End::HolonInACopy)
    } else if file_wins && !write_is_open && base_has_holon && notices.is_empty() {
        Ok(End::UnreadWordGone)
    } else if saved_over
        && has_both
        && only_copies
        && notices.len() == 1
        && (left != Left::BeforeTheFile || kind == Some(Kind::Change))
    {
        Ok(End::NeedlessCopy)
    } else {
        let body = |text: &str| text.rsplit_once("END:\n").unwrap().1.replace('\n', "/");
        Err(format!(
            "store {:?}, file {:?}, wanted {:?}, whole texts wrong {:?}, notices {notices:?}",
            body(&in_store),
            body(in_file),
            body(&wanted),
            (in_store != wanted, in_file != wanted),
        ))
    };
    Some((left, kind, end))
}

fn store_text_without(first: &str, in_holon: bool) -> String {
    if in_holon {
        replaced(first, HOLON)
    } else {
        first.to_string()
    }
}

#[test]
fn a_stop_in_the_read_of_a_file_keeps_the_edits_of_both_sides() {
    use_org(true);
    let (mut wrong, mut table) = (Vec::new(), Vec::new());
    let mut ends = std::collections::BTreeMap::new();
    for edit in FILE_EDITS {
        for act in ACTS {
            let mut stops = Vec::new();
            for stop in 0.. {
                let Some((left, kind, end)) = one_stop(edit, act, stop) else {
                    break;
                };
                let at_rest = kind.is_none();
                stops.push(left);
                let name = format!("{edit:?} {act:?} stop {stop} before {kind:?}, {left:?}");
                table.push(format!(
                    "{name}: {}",
                    end.as_ref()
                        .map_or_else(|_| "wrong".into(), |e| format!("{e:?}"))
                ));
                match end {
                    Ok(end) => *ends.entry((edit, end)).or_insert(0) += 1,
                    Err(why) => wrong.push(format!("{name}: {why}")),
                }
                if at_rest {
                    break;
                }
            }
            for left in [
                Left::BeforeTheStore,
                Left::BeforeTheBase,
                Left::BeforeTheFile,
            ] {
                // Without an edit of Holon the file has all, so no write comes.
                if act.0 || left != Left::BeforeTheFile {
                    assert!(stops.contains(&left), "{edit:?} {act:?}: no stop {left:?}");
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {} wrong\n{}\nTABLE\n{}",
        wrong.len(),
        table.len(),
        wrong.join("\n"),
        table.join("\n")
    );
    for edit in FILE_EDITS {
        for end in [End::HolonInACopy, End::UnreadWordGone, End::NeedlessCopy] {
            // A text that only got words needs no kept copy.
            let comes = end != End::NeedlessCopy || edit != FILE_EDITS[0];
            assert_eq!(
                ends.contains_key(&(edit, end)),
                comes,
                "{edit:?} {end:?} in {ends:?}"
            );
        }
    }
    println!("counted ends: {ends:?}");
}
