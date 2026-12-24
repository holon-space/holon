//! A line that a take-in deleted comes back with the values that no text shows.

use holon_api::Value;
use proptest::prelude::*;
use proptest::sample::subsequence;
use proptest::test_runner::TestRunner;

use super::*;
use crate::lines;
use crate::record::Hidden;
use crate::record::LineNote;
use crate::record::Overruled;
use crate::store_port::BlockWrite;
use crate::store_port::Expect;

/// The store and the record store of one page, which hold what they were told.
struct Kept {
    files: World,
    store: Mutex<Vec<StoredBlock>>,
    version: Mutex<u64>,
    record: Mutex<Option<FileRecord>>,
    rows: Mutex<BTreeMap<LineId, Hidden>>,
    notes: Mutex<Vec<LineNote>>,
    /// The app stops after so many changes; the next ones never end.
    left: Mutex<usize>,
    /// The next store changes find that the store moved.
    stale: Mutex<usize>,
}

fn list(items: &[&str]) -> Value {
    Value::Array(items.iter().map(|i| Value::String(i.to_string())).collect())
}

/// One value of each kind that [`MarkedLines`] does not show, or shows in part.
fn values() -> Vec<(&'static str, Value)> {
    let text = |t: &str| Value::String(t.into());
    vec![
        ("p", text("a~b")),
        ("plain", text("x")),
        ("number", Value::Integer(7)),
        ("tags", list(&["t1", "t2"])),
        ("requires", list(&["block:r"])),
        ("advice_suppressed", list(&["block:s"])),
        ("contributes_to", list(&["block:c"])),
        ("collapsed", Value::Boolean(true)),
        ("widget_only", Value::Boolean(true)),
        ("block_type", text("person")),
        ("source_name", text("name")),
        ("source_language", text("prql")),
        ("content_type", text("source")),
        ("marks", text(r#"[{"start":0,"end":3,"kind":"Bold"}]"#)),
        ("task_state", text("TODO")),
    ]
}

/// The store sets a value as the port says it.
fn set(block: &mut Block, name: &str, value: &Value) {
    let uris = |v: &Value| match v {
        Value::Array(items) => items
            .iter()
            .map(|i| LineId::parse(i.as_string().expect("text")).expect("an id"))
            .collect::<Vec<_>>(),
        other => panic!("{other:?}"),
    };
    let on = *value == Value::Boolean(true);
    let text = || value.as_string().expect("text").to_string();
    match name {
        "tags" => block.tags = vec!["t1".to_string(), "t2".to_string()].into(),
        "requires" => block.requires = uris(value),
        "advice_suppressed" => block.advice_suppressed = uris(value),
        "contributes_to" => block.contributes_to = uris(value),
        "collapsed" => block.collapsed = on,
        "widget_only" => block.widget_only = on,
        "block_type" => {
            block.block_type = Some(holon_api::EntityName::parse_named(&text()).expect("a name"));
        }
        "source_name" => block.source_name = Some(text()),
        "source_language" => {
            block.source_language = Some(text().parse().expect("a language"));
        }
        "content_type" => block.content_type = text().parse().expect("a type"),
        "marks" => {
            block.marks = Some(holon_api::marks_from_json(&text()).expect("marks"));
        }
        _ => _ = block.properties.insert(name.into(), value.clone()),
    }
}

impl Kept {
    fn new(lines: &[Vec<(&'static str, Value)>]) -> Self {
        let mut store = blocks(&p1(), "one {l1}\n>two {l2}\nthree {l3}\nstays {l4}");
        let names = ["l1", "l2", "l3", "l4"].map(EntityUri::block);
        // A page that loses its last line counts as emptied, so one stays.
        let values = lines.iter().map(Vec::as_slice).chain([Default::default()]);
        for (n, (b, values)) in store[1..].iter_mut().zip(values).enumerate() {
            let content = ["one", "two", "three", "stays"][n].to_string();
            let parent = if n == 1 { names[0].clone() } else { p1() };
            b.block = Block::new_text(names[n].clone(), parent.clone(), content);
            b.place = Place {
                parent,
                after: match n {
                    2 => Some(names[0].clone()),
                    3 => Some(names[2].clone()),
                    _ => None,
                },
            };
            for (name, value) in values {
                set(&mut b.block, name, value);
            }
        }
        let text = MarkedLines.render(&file(), &store).expect("a text").text;
        let record = FileRecord {
            store: Some(StoreVersion("1".into())),
            base: Base::Known {
                text: text.as_str().into(),
                stamp: None,
            },
            ..synced("page block:p1", None)
        };
        Self {
            files: World::new(gone(), &[]),
            store: Mutex::new(store),
            version: Mutex::new(1),
            record: Mutex::new(Some(record)),
            rows: Mutex::default(),
            notes: Mutex::default(),
            left: Mutex::new(usize::MAX),
            stale: Mutex::new(0),
        }
    }

    fn text(&self) -> String {
        let store = self.store.lock().expect("no panic");
        MarkedLines.render(&file(), &store).expect("a text").text
    }

    fn fields(&self) -> BTreeMap<LineId, BTreeMap<String, Value>> {
        let store = self.store.lock().expect("no panic");
        let of = |b: &StoredBlock| (b.block.id.clone(), lines::fields(&b.block));
        store[1..].iter().map(of).collect()
    }

    /// `true`: the app runs still.
    fn one_more(&self) -> bool {
        let mut left = self.left.lock().expect("no panic");
        let runs = *left > 0;
        *left = left.saturating_sub(1);
        runs
    }

    /// Take-ins of `text` until its record stands; the first one stops after
    /// `stop` changes.
    fn take_in(&self, text: &str, stop: usize) -> Result<(), TestCaseError> {
        *self.files.disk.lock().expect("no panic") = DiskSeen::Text(shown(text));
        *self.left.lock().expect("no panic") = stop;
        for _ in 0..4 {
            let record = self.record.lock().expect("no panic").clone();
            let mut run = self.files.job(Job::TakeIn(file()), record.as_ref());
            run.given.hidden = Arc::new(self.rows.lock().expect("no panic").clone());
            run.given.notes = self.notes.lock().expect("no panic").clone().into();
            run.ports = Ports {
                files: &self.files,
                store: self,
                records: self,
                follow: &self.files,
                format: &MarkedLines,
                merge: &NoMerge,
            };
            let job = async {
                let end = run.finish().await;
                let after = end.after.unwrap_or_else(|| panic!("{:?}", end.failed));
                RecordPort::save(self, &after.changes).await.expect("saved");
            };
            let end = std::pin::pin!(job).poll(&mut Context::from_waker(Waker::noop()));
            *self.left.lock().expect("no panic") = usize::MAX;
            let record = self.record.lock().expect("no panic");
            if end.is_ready()
                && let Some(FileRecord {
                    base: Base::Known { text: base, .. },
                    ..
                }) = &*record
                && **base == *text
            {
                return Ok(());
            }
        }
        let record = self.record.lock().expect("no panic");
        Err(TestCaseError::fail(format!(
            "no record of {text:?}: {record:?}"
        )))
    }
}

#[async_trait]
impl RecordPort for Kept {
    async fn load(&self) -> Result<crate::record::Loaded, crate::record::RecordError> {
        unimplemented!()
    }

    async fn save(&self, changes: &[RecordChange]) -> Result<(), crate::record::RecordError> {
        if !self.one_more() {
            std::future::pending::<()>().await;
        }
        for change in changes {
            let mut rows = self.rows.lock().expect("no panic");
            let mut record = self.record.lock().expect("no panic");
            match change {
                RecordChange::Hidden(row) => {
                    if rows.get(&row.line).is_none_or(|old| row.replaces(old)) {
                        rows.insert(row.line.clone(), row.clone());
                    }
                }
                RecordChange::EndHidden { line, at } => {
                    rows.retain(|id, row| id != line || row.at != *at);
                }
                RecordChange::Record(new) => *record = Some((**new).clone()),
                RecordChange::Mark { text, .. } => {
                    let record = record.as_mut().expect("the file has its record");
                    record.being_taken_in = Some(*text);
                }
                RecordChange::Notes(notes) => {
                    *self.notes.lock().expect("no panic") = notes.clone();
                }
                // Its values are judged in run.rs.
                RecordChange::Kept(_) => {}
                other => panic!("{other:?}"),
            }
        }
        Ok(())
    }
}

#[async_trait]
impl StorePort for Kept {
    async fn view(&self, wants: &Wants) -> Result<StoreView, EndNotKnown> {
        let store = self.store.lock().expect("no panic").clone();
        let version = *self.version.lock().expect("no panic");
        let now = |id: &LineId, in_base| match store.iter().find(|b| b.block.id == *id) {
            Some(b) => LineNow::Here(Box::new(b.clone())),
            None if in_base => LineNow::Deleted,
            None => LineNow::NotHeld,
        };
        let lines = wants.lines.iter();
        Ok(StoreView {
            lines: lines
                .map(|l| (l.line.clone(), now(&l.line, l.in_base)))
                .collect(),
            pages: vec![PageView::Loaded {
                doc: StoreDoc::Global,
                mount: None,
                above: Vec::new(),
                blocks: store.clone(),
                below: Vec::new(),
            }],
            version: StoreVersion(version.to_string()),
            holds: vec![(StoreDoc::Global, ChangeNo(version))],
            older_than_known: false,
        })
    }

    async fn apply(&self, change: StoreChange) -> Result<Applied, EndNotKnown> {
        let stale = {
            let mut stale = self.stale.lock().expect("no panic");
            let is = *stale > 0;
            *stale = stale.saturating_sub(1);
            is
        };
        if stale {
            return Ok(Applied::Stale(Vec::new()));
        }
        if !self.one_more() {
            std::future::pending::<()>().await;
        }
        let mut store = self.store.lock().expect("no panic");
        for (_, expect) in &change.expects {
            if let Expect::Subtree { blocks, .. } = expect {
                assert!(blocks.iter().all(|b| store.contains(b)), "{expect:?}");
            }
        }
        for write in change.writes {
            match write {
                BlockWrite::Create { block, .. } => {
                    assert!(store.iter().all(|b| b.block.id != block.block.id));
                    put(&mut store, vec![*block]);
                }
                BlockWrite::Move { block, place } => {
                    let mut moved = cut(&mut store, &block);
                    moved[0].block.parent_id = place.parent.clone();
                    moved[0].place = place;
                    put(&mut store, moved);
                }
                BlockWrite::Delete(id) => _ = cut(&mut store, &id),
                BlockWrite::SetField {
                    block,
                    field,
                    value,
                } => {
                    let at = store.iter().position(|b| b.block.id == block);
                    let line = &mut store[at.expect("a live line")].block;
                    match (field.as_str(), value) {
                        ("content", Some(Value::String(text))) => line.content = text,
                        (name, Some(value)) => set(line, name, &value),
                        (name, None) => _ = line.properties.remove(name),
                    }
                }
            }
        }
        let mut version = self.version.lock().expect("no panic");
        *version += 1;
        Ok(Applied::Done(ChangeNo(*version)))
    }

    async fn apply_decided(
        &self,
        wants: &Wants,
        decide: DecideUnderLock,
    ) -> Result<Option<Applied>, EndNotKnown> {
        match decide(&self.view(wants).await?) {
            Some(change) => self.apply(change).await.map(Some),
            None => Ok(None),
        }
    }

    async fn save(&self, _: &StoreDoc) -> Result<ChangeNo, Reason> {
        Ok(ChangeNo(*self.version.lock().expect("no panic")))
    }

    async fn old_lines(&self, _: &[MovedFrom]) -> Result<Vec<OldLine>, EndNotKnown> {
        unimplemented!()
    }
}

/// The line and all below it; the next line stands after the one before it.
fn cut(store: &mut Vec<StoredBlock>, id: &LineId) -> Vec<StoredBlock> {
    let mut ids = BTreeSet::from([id.clone()]);
    let mut out = Vec::new();
    let all = std::mem::take(store);
    for b in all {
        if ids.contains(&b.block.id) || ids.contains(&b.place.parent) {
            ids.insert(b.block.id.clone());
            out.push(b);
        } else {
            store.push(b);
        }
    }
    let after = out.first().expect("a live line").place.after.clone();
    for b in store.iter_mut() {
        if b.place.after.as_ref() == Some(id) {
            b.place.after = after.clone();
        }
    }
    out
}

fn put(store: &mut Vec<StoredBlock>, lines: Vec<StoredBlock>) {
    let (id, place) = (lines[0].block.id.clone(), lines[0].place.clone());
    for b in store.iter_mut() {
        if b.place.parent == place.parent && b.place.after == place.after && b.block.id != p1() {
            b.place.after = Some(id.clone());
        }
    }
    let above = place.after.as_ref().unwrap_or(&place.parent);
    let mut at = store.iter().position(|b| b.block.id == *above);
    if place.after.is_some() {
        let mut below = BTreeSet::from([above.clone()]);
        for (n, b) in store.iter().enumerate() {
            if below.contains(&b.place.parent) {
                below.insert(b.block.id.clone());
                at = Some(n);
            }
        }
    }
    let at = at.expect("the line stands beside a live one") + 1;
    store.splice(at..at, lines);
}

#[derive(Debug, Clone)]
enum Back {
    /// The old text: a paste at the same place, the rest of a save, or a second
    /// program with the old text.
    Same,
    /// The cut lines at the end of the page.
    Below,
    /// With another shown part of `p` in each line that came back.
    NewValue,
    /// Holon undoes the deletion, and the file gets a new line.
    Undo,
}

#[derive(Debug, Clone)]
struct Case {
    lines: Vec<Vec<(&'static str, Value)>>,
    /// The lines that the first save lacks.
    cut: Vec<usize>,
    back: Back,
    stops: [usize; 2],
    stale: usize,
}

fn case() -> impl Strategy<Value = Case> {
    let all = values();
    let line = subsequence(all.clone(), 0..=all.len());
    let stop = || prop_oneof![1 => Just(usize::MAX), 1 => 0..4usize];
    (
        proptest::collection::vec(line, 3),
        subsequence(vec![1, 2, 3], 1..=3),
        prop_oneof![
            Just(Back::Same),
            Just(Back::Below),
            Just(Back::NewValue),
            Just(Back::Undo)
        ],
        [stop(), stop()],
        0..5usize,
    )
        .prop_map(|(lines, cut, back, stops, stale)| Case {
            lines,
            cut,
            back,
            stops,
            stale,
        })
}

/// All values in each line, with each way back and each stop.
fn fixed() -> Vec<Case> {
    let mut out = Vec::new();
    for back in [Back::Same, Back::Below, Back::NewValue, Back::Undo] {
        for stop in [0, 1, 2, 3, usize::MAX] {
            out.push(Case {
                lines: vec![values(); 3],
                cut: vec![1, 2, 3],
                back: back.clone(),
                stops: [stop, stop],
                stale: if stop == 2 { 4 } else { 0 },
            });
        }
    }
    out
}

fn check(case: &Case) -> Result<(), TestCaseError> {
    let kept = Kept::new(&case.lines);
    let before = kept.fields();
    let store = kept.store.lock().expect("no panic").clone();
    let first = kept.text();
    let lines: Vec<&str> = first.lines().collect();
    let flat = |l: &str| l.trim_start_matches('>').to_string();
    let is_cut = |n: &usize| case.cut.contains(n);
    // The child of a line that goes stands on its own.
    let rest: Vec<String> = (0..lines.len())
        .filter(|n| !is_cut(n))
        .map(|n| {
            if n == 2 && is_cut(&1) {
                flat(lines[n])
            } else {
                lines[n].to_string()
            }
        })
        .collect();
    *kept.stale.lock().expect("no panic") = case.stale;
    kept.take_in(&rest.join("\n"), case.stops[0])?;
    let ids = ["l1", "l2", "l3"].map(EntityUri::block);
    for (n, id) in ids.iter().enumerate() {
        let hides = is_cut(&(n + 1)) && !case.lines[n].is_empty();
        let has = kept.rows.lock().expect("no panic").contains_key(id);
        prop_assert_eq!(has, hides, "the row of {}", id);
    }
    let again: Vec<String> = match case.back {
        Back::Same => lines.iter().map(ToString::to_string).collect(),
        Back::Below => {
            let cut = (1..lines.len()).filter(is_cut).map(|n| flat(lines[n]));
            rest.iter().cloned().chain(cut).collect()
        }
        Back::NewValue => (0..lines.len())
            .map(|n| match lines[n].split_once(" {") {
                Some((line, id)) if is_cut(&n) => {
                    format!("{} p=new {{{id}", line.trim_end_matches(" p=a"))
                }
                _ => lines[n].to_string(),
            })
            .collect(),
        Back::Undo => {
            *kept.store.lock().expect("no panic") = store;
            *kept.version.lock().expect("no panic") += 1;
            rest.iter()
                .cloned()
                .chain(["more {l9}".to_string()])
                .collect()
        }
    };
    *kept.stale.lock().expect("no panic") = case.stale;
    kept.take_in(&again.join("\n"), case.stops[1])?;
    let mut want = before;
    if let Back::NewValue = case.back {
        for n in &case.cut {
            let line = want.get_mut(&ids[n - 1]).expect("one of the lines");
            line.insert("p".into(), Value::String("new".into()));
        }
    }
    let mut now = kept.fields();
    now.remove(&EntityUri::block("l9"));
    prop_assert_eq!(now, want);
    let rows = kept.rows.lock().expect("no panic");
    prop_assert!(rows.is_empty(), "rows of live lines: {:?}", rows);
    Ok(())
}

#[test]
fn a_line_that_comes_back_has_each_value_that_the_file_did_not_show() {
    for case in fixed() {
        check(&case).unwrap_or_else(|e| panic!("{case:?}: {e}"));
    }
    TestRunner::default()
        .run(&case(), |case| check(&case))
        .unwrap_or_else(|e| panic!("{e}"));
}

/// All subsets of the notes that a record can have about other lines, so no
/// drawn case.
#[test]
fn a_line_that_holon_deleted_comes_back_with_one_note_beside_notes_of_other_lines() {
    let [l2, l3, l4] = ["l2", "l3", "l4"].map(EntityUri::block);
    let life = |line: &LineId| LineNote::Overruled {
        line: line.clone(),
        what: Overruled::Life,
    };
    let stays = |by: Option<&str>| LineNote::Lacking {
        page: p1(),
        by: by.map(|name| SlotName(name.into())),
        lines: BTreeSet::from([l4.clone()]),
    };
    let others = [life(&l3), stays(None), stays(Some("slot"))];
    for some in 0..1 << others.len() {
        let before: Vec<LineNote> = (others.iter().enumerate())
            .filter(|(n, _)| some & (1 << n) != 0)
            .map(|(_, note)| note.clone())
            .collect();
        let kept = Kept::new(&[Vec::new(), Vec::new(), Vec::new()]);
        let with_line = kept.text();
        cut(&mut kept.store.lock().expect("no panic"), &l2);
        let without = kept.text();
        {
            let mut record = kept.record.lock().expect("no panic");
            let record = record.as_mut().expect("the file has its record");
            record.base = Base::Known {
                text: without.as_str().into(),
                stamp: None,
            };
        }
        let row = Hidden {
            line: l2.clone(),
            fields: Vec::new(),
            at: WallTime(1),
        };
        (kept.rows.lock().expect("no panic")).insert(l2.clone(), row);
        *kept.notes.lock().expect("no panic") = before.clone();
        kept.take_in(&with_line, usize::MAX)
            .unwrap_or_else(|e| panic!("{before:?}: {e}"));
        let notes = kept.notes.lock().expect("no panic");
        let told = notes.iter().filter(|n| **n == life(&l2)).count();
        assert_eq!(told, 1, "before {before:?}, after {notes:?}");
    }
}
