//! The old program wrote the share of a line into the file as a value of the
//! line, and people carried such lines into other pages. The list of cases is
//! closed and short, so the test runs all of them in place of drawn ones.

use super::title::NamedLines;
use super::*;
use crate::store_port::BlockWrite;

/// The document of the page, the values of its two lines in the store, and what
/// the file of the old program shows of them.
fn cases() -> [(StoreDoc, [&'static str; 2], [&'static str; 2]); 4] {
    let share = || StoreDoc::Share("s".into());
    [
        (share(), ["", ""], [" p=s", " p=s"]),
        (share(), [" p=gone", ""], [" p=gone", " p=s"]),
        (StoreDoc::Global, ["", ""], [" p=s", ""]),
        (StoreDoc::Global, [" p=gone", ""], [" p=gone", ""]),
    ]
}

/// The line `l` with this text, and `two`.
fn lines(l: &str, [a, b]: [&str; 2]) -> String {
    format!("{l}{a}\ntwo{b}")
}

fn in_file(l: &str, [a, b]: [&str; 2]) -> String {
    format!("page block:p1\n{l}{a} {{l}}\ntwo{b} {{m}}")
}

/// Runs the job, which tells the user nothing. The text of the file, the
/// writes to the store, the calls that change something, and the record after.
fn ran(
    doc: &StoreDoc,
    stored: String,
    disk: &str,
    job: Job,
    record: Option<&FileRecord>,
) -> (
    String,
    Vec<BlockWrite>,
    Vec<&'static str>,
    Option<FileRecord>,
) {
    // Else the store counts as older than the record, and each write waits.
    let known = record
        .and_then(|r| r.store.as_ref())
        .map_or(0, |version| version.0.parse::<u64>().expect("a number"));
    let world = World {
        format: &NamedLines,
        changes: Mutex::new(known + 1),
        doc: doc.clone(),
        lands: Some(0),
        ..World::new(text(disk), &[(p1(), stored.leak())])
    };
    let end = world.run(job, record);
    assert!(end.kept.is_empty() && end.refused.is_none(), "{end:?}");
    let changes = &end.after.as_ref().expect("no failure").changes;
    let mut after = record.cloned();
    for change in changes {
        match change {
            RecordChange::Record(record) => after = Some((**record).clone()),
            RecordChange::History { .. } => {}
            other => panic!("{other:?}"),
        }
    }
    let disk = shown_text(&world.disk.lock().expect("no panic")).expect("a text");
    let applied = world.applied.lock().expect("no panic");
    let writes = applied.iter().flat_map(|c| &c.writes).cloned().collect();
    let calls = world.calls.lock().expect("no panic").clone();
    (disk.text.to_string(), writes, calls, after)
}

fn content_of_l(text: &str) -> BlockWrite {
    BlockWrite::SetField {
        block: EntityUri::block("l"),
        field: holon_api::BlockWriteField::parse("content").expect("a field"),
        value: Some(holon_api::Value::String(text.into())),
    }
}

/// Assures that a start writes no file of the old program and tells nothing,
/// and that an edit on either side arrives and leaves the old marks as they
/// are. The first take-in may give the marks to the store, as other values.
#[test]
fn an_old_mark_stays_in_its_file_and_edits_keep_working() {
    for (doc, held, shown) in cases() {
        let case = format!("{doc:?} {held:?} {shown:?}");
        let old = in_file("one", shown);
        let first = |job| ran(&doc, lines("one", held), &old, job, None);
        assert_eq!(
            first(Job::WriteOut(p1())).0,
            old,
            "{case}: a write at the start"
        );
        let (now, writes, _, record) = first(Job::TakeIn(file()));
        println!("OLDMARK {case}: {writes:?}");
        assert_eq!(now, old, "{case}: the take-in at the start");
        assert!(!writes.contains(&content_of_l("one")), "{case}: {writes:?}");
        let record = record.expect("a record of the old file");
        let held = if writes.is_empty() { held } else { shown };
        let at_rest = |l: &str, record: &FileRecord| {
            for job in [Job::TakeIn(file()), Job::WriteOut(p1())] {
                let disk = in_file(l, shown);
                let (now, writes, calls, _) = ran(&doc, lines(l, held), &disk, job, Some(record));
                assert_eq!((now, writes, calls), (disk, vec![], vec![]), "{case}: {l}");
            }
        };
        at_rest("one", &record);

        let typed = in_file("new", shown);
        let take_in = Job::TakeIn(file());
        let (now, writes, _, after) = ran(&doc, lines("one", held), &typed, take_in, Some(&record));
        assert_eq!(
            (now, writes),
            (typed, vec![content_of_l("new")]),
            "{case}: in the file"
        );
        at_rest("new", &after.expect("a record"));

        let write_out = Job::WriteOut(p1());
        let (now, writes, _, after) = ran(&doc, lines("new", held), &old, write_out, Some(&record));
        assert_eq!(
            (now, writes),
            (in_file("new", shown), vec![]),
            "{case}: in Holon"
        );
        at_rest("new", &after.expect("a record"));
    }
}
