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
use crate::record::Row;
use crate::store_port::BlockWrite;
use crate::store_port::Expect;

/// The store and the record store of three pages, which hold what they were
/// told.
struct Kept {
    files: World,
    store: Mutex<Vec<StoredBlock>>,
    version: Mutex<u64>,
    disks: Mutex<BTreeMap<FileKey, String>>,
    records: Mutex<BTreeMap<FileKey, FileRecord>>,
    rows: Mutex<BTreeMap<LineId, Hidden>>,
    notes: Mutex<Vec<LineNote>>,
    /// The values that the text of a kept copy lacks.
    lost: Mutex<Vec<RenderLoss>>,
    /// The app stops after so many changes; the next ones never end.
    left: Mutex<usize>,
    /// The next store changes find that the store moved.
    stale: Mutex<usize>,
}

/// The text of the lines l1 to l3.
const NAMES: [&str; 3] = ["one", "two", "three"];

fn key(name: &str) -> FileKey {
    FileKey::parse(name).expect("a path")
}

/// The two other files, with one line each.
fn others() -> [(FileKey, &'static str); 2] {
    [
        (key("q.org"), "page block:q\nfoot {m}"),
        (key("r.org"), "page block:r\nfoot {n}"),
    ]
}

fn is_page(b: &StoredBlock) -> bool {
    b.place.parent == EntityUri::block("root")
}

/// The pages of the store, one after the other in it.
fn pages(store: &[StoredBlock]) -> Vec<&[StoredBlock]> {
    store.chunk_by(|_, b| !is_page(b)).collect()
}

/// The lines of each page as both real stores give them.
fn put_in_order(store: &mut Vec<StoredBlock>) {
    let pages = pages(store).into_iter();
    *store = pages
        .flat_map(|page| lines::in_store_order(page.to_vec()))
        .collect();
}

/// The page and the lines `l1` to `l4` of `text` by number, and their numbers
/// in the order of the text.
fn numbered(text: &str) -> (Vec<&str>, Vec<usize>) {
    let number = |line: &&str| {
        let is = |n: &usize| line.contains(&format!("{{l{n}}}"));
        (1..5).find(is).unwrap_or(0)
    };
    let mut lines: Vec<&str> = text.lines().collect();
    let order = lines.iter().map(number).collect();
    lines.sort_by_key(number);
    (lines, order)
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
        put_in_order(&mut store);
        let text = MarkedLines.render(&file(), &store).expect("a text").text;
        let mut disks = BTreeMap::from([(file(), text)]);
        for (file, text) in others() {
            store.extend(MarkedLines.parse(&file, text).expect("a page").blocks);
            disks.insert(file, text.to_string());
        }
        let records = (disks.iter().zip(pages(&store))).map(|((file, text), page)| {
            let record = FileRecord {
                file: file.clone(),
                page: page[0].block.id.clone(),
                store: Some(StoreVersion("1".into())),
                ..synced(text, None)
            };
            (file.clone(), record)
        });
        Self {
            files: World::new(gone(), &[]),
            records: Mutex::new(records.collect()),
            disks: Mutex::new(disks),
            store: Mutex::new(store),
            version: Mutex::new(1),
            rows: Mutex::default(),
            notes: Mutex::default(),
            lost: Mutex::default(),
            left: Mutex::new(usize::MAX),
            stale: Mutex::new(0),
        }
    }

    fn text(&self) -> String {
        let store = self.store.lock().expect("no panic");
        let page = pages(&store)[0];
        MarkedLines.render(&file(), page).expect("a text").text
    }

    fn fields(&self) -> BTreeMap<LineId, BTreeMap<String, Value>> {
        let store = self.store.lock().expect("no panic");
        let of = |b: &StoredBlock| (b.block.id.clone(), lines::fields(&b.block));
        store.iter().filter(|b| !is_page(b)).map(of).collect()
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
    fn take_in(&self, file: &FileKey, text: &str, stop: usize) -> Result<(), TestCaseError> {
        let mut others = self.disks.lock().expect("no panic");
        others.insert(file.clone(), text.to_string());
        let mut others = others.clone();
        others.remove(file);
        *self.files.disk.lock().expect("no panic") = DiskSeen::Text(shown(text));
        *self.files.other_files.lock().expect("no panic") = (others
            .iter()
            .map(|(file, text)| (file.clone(), DiskSeen::Text(shown(text)))))
        .collect();
        *self.left.lock().expect("no panic") = stop;
        for _ in 0..4 {
            let mut records = self.records.lock().expect("no panic").clone();
            let homes = records
                .values()
                .map(|r| (r.page.clone(), Arc::new(r.clone())));
            let homes = homes.collect();
            let record = records.remove(file);
            let mut run = self.files.job(Job::TakeIn(file.clone()), record.as_ref());
            let mut holders: BTreeMap<LineId, BTreeSet<Row>> = BTreeMap::new();
            for (file, record) in &records {
                let Base::Known { text: base, .. } = &record.base else {
                    unreachable!("each file had a sync");
                };
                let rows = [
                    (&**base, Row::Record(file.clone())),
                    (&others[file], Row::OnDisk(file.clone())),
                ];
                for (text, row) in rows {
                    for id in MarkedLines.ids_in(text) {
                        holders.entry(id).or_default().insert(row.clone());
                    }
                }
            }
            run.given.homes = Arc::new(Mutex::new(homes));
            run.given.holders = Arc::new(holders);
            run.given.records = Arc::new(
                (records.into_iter())
                    .map(|(file, r)| (file, Arc::new(r)))
                    .collect(),
            );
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
            let records = self.records.lock().expect("no panic");
            if end.is_ready()
                && let Base::Known { text: base, .. } = &records[file].base
                && **base == *text
            {
                return Ok(());
            }
        }
        let record = &self.records.lock().expect("no panic")[file];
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
            let mut records = self.records.lock().expect("no panic");
            match change {
                RecordChange::Hidden(row) => {
                    if rows.get(&row.line).is_none_or(|old| row.replaces(old)) {
                        rows.insert(row.line.clone(), row.clone());
                    }
                }
                RecordChange::EndHidden { line, at } => {
                    rows.retain(|id, row| id != line || row.at != *at);
                }
                RecordChange::Record(new) => {
                    records.insert(new.file.clone(), (**new).clone());
                }
                RecordChange::OtherMarks(other) => {
                    let record = records.get_mut(&other.file);
                    record.expect("the file has its record").learn(other);
                }
                RecordChange::Mark { file, text, .. } => {
                    let record = records.get_mut(file).expect("the file has its record");
                    record.being_taken_in = Some(*text);
                }
                RecordChange::Notes(notes) => {
                    *self.notes.lock().expect("no panic") = notes.clone();
                }
                RecordChange::Kept(row) => {
                    let mut lost = self.lost.lock().expect("no panic");
                    lost.extend(row.lost.iter().cloned());
                }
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
        let known = wants.known.as_ref();
        let older = known.is_some_and(|v| v.0.parse::<u64>().expect("a number") > version);
        let pages = pages(&store);
        let on = |id: &LineId| {
            let mut all = (pages.iter()).flat_map(|p| p.iter().map(|b| (&p[0].block.id, b)));
            all.find(|(_, b)| b.block.id == *id)
        };
        let now = |id: &LineId, in_base| match on(id) {
            Some((page, b)) if wants.pages.contains(page) => LineNow::Here(Box::new(b.clone())),
            Some((page, b)) => LineNow::Elsewhere {
                page: page.clone(),
                block: Box::new(b.clone()),
            },
            None if in_base && !older => LineNow::Deleted,
            None => LineNow::NotHeld,
        };
        let page = |id: &PageId| {
            let page = pages.iter().find(|p| p[0].block.id == *id);
            PageView::Loaded {
                doc: StoreDoc::Global,
                mount: None,
                above: Vec::new(),
                blocks: page.expect("no page goes").to_vec(),
                below: Vec::new(),
            }
        };
        let lines = wants.lines.iter();
        Ok(StoreView {
            lines: lines
                .map(|l| (l.line.clone(), now(&l.line, l.in_base)))
                .collect(),
            pages: wants.pages.iter().map(page).collect(),
            version: StoreVersion(version.to_string()),
            holds: vec![(StoreDoc::Global, ChangeNo(version))],
            has_shares: false,
            older_than_known: older,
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
        put_in_order(&mut store);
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
    /// With one more word in each line that came back.
    NewText,
    /// Holon undoes the deletion, and the file gets a new line.
    Undo,
}

#[derive(Debug, Clone)]
struct Case {
    lines: Vec<Vec<(&'static str, Value)>>,
    /// The lines that the first save lacks.
    cut: Vec<usize>,
    back: Back,
    /// The format cannot write the values of `p` any more.
    refused: bool,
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
            Just(Back::NewText),
            Just(Back::Undo)
        ],
        any::<bool>(),
        [stop(), stop()],
        0..5usize,
    )
        .prop_map(|(lines, cut, back, refused, stops, stale)| Case {
            lines,
            cut,
            refused: refused && matches!(back, Back::NewValue),
            back,
            stops,
            stale,
        })
}

/// All values in each line, with each way back and each stop.
fn fixed() -> Vec<Case> {
    // A copy of the whole file also has the lines that nobody cut.
    let mut out = vec![Case {
        lines: vec![vec![], vec![], values()],
        cut: vec![3],
        back: Back::NewValue,
        refused: true,
        stops: [usize::MAX; 2],
        stale: 0,
    }];
    for (back, refused) in [
        (Back::Same, false),
        (Back::Below, false),
        (Back::NewValue, false),
        (Back::NewValue, true),
        (Back::NewText, false),
        (Back::Undo, false),
    ] {
        for stop in [0, 1, 2, 3, usize::MAX] {
            out.push(Case {
                lines: vec![values(); 3],
                cut: vec![1, 2, 3],
                back: back.clone(),
                refused,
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
    let (lines, order) = numbered(&first);
    let in_file = || order.iter().copied();
    let flat = |l: &str| l.trim_start_matches('>').to_string();
    let is_cut = |n: &usize| case.cut.contains(n);
    // The child of a line that goes stands on its own.
    let rest: Vec<String> = in_file()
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
    kept.take_in(&file(), &rest.join("\n"), case.stops[0])?;
    let ids = ["l1", "l2", "l3"].map(EntityUri::block);
    for (n, id) in ids.iter().enumerate() {
        let hides = is_cut(&(n + 1)) && !case.lines[n].is_empty();
        let has = kept.rows.lock().expect("no panic").contains_key(id);
        prop_assert_eq!(has, hides, "the row of {}", id);
    }
    let mut whole_p = "a~b";
    if case.refused {
        whole_p = "bad";
        for row in kept.rows.lock().expect("no panic").values_mut() {
            for (field, value) in &mut row.fields {
                if field.as_str() == "p" {
                    *value = Value::String(whole_p.into());
                }
            }
        }
    }
    let again: Vec<String> = match case.back {
        Back::Same => in_file().map(|n| lines[n].to_string()).collect(),
        Back::Below => {
            let cut = in_file().filter(is_cut).map(|n| flat(lines[n]));
            rest.iter().cloned().chain(cut).collect()
        }
        Back::NewValue => in_file()
            .map(|n| match lines[n].split_once(" {") {
                Some((line, id)) if is_cut(&n) => {
                    format!("{} p=new {{{id}", line.trim_end_matches(" p=a"))
                }
                _ => lines[n].to_string(),
            })
            .collect(),
        Back::NewText => in_file()
            .map(|n| match is_cut(&n) {
                true => lines[n].replacen(NAMES[n - 1], &format!("{} more", NAMES[n - 1]), 1),
                false => lines[n].to_string(),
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
    kept.take_in(&file(), &again.join("\n"), case.stops[1])?;
    let mut want = before;
    if let Back::NewValue = case.back {
        for n in &case.cut {
            let line = want.get_mut(&ids[n - 1]).expect("one of the lines");
            line.insert("p".into(), Value::String("new".into()));
        }
    }
    if let Back::NewText = case.back {
        for n in &case.cut {
            let line = want.get_mut(&ids[n - 1]).expect("one of the lines");
            let text = format!("{} more", NAMES[n - 1]);
            let bare = lines::fields(&Block::new_text(ids[n - 1].clone(), p1(), text));
            line.retain(|key, _| !lines::TEXT.contains(&key.as_str()));
            line.extend(
                bare.into_iter()
                    .filter(|(key, _)| lines::TEXT.contains(&key.as_str())),
            );
        }
    }
    let copies = kept.files.copies.lock().expect("no panic").clone();
    let lost = kept.lost.lock().expect("no panic").clone();
    let mut any_replaced = false;
    for n in 1..=ids.len() {
        let has = |names: &[&str]| {
            case.lines[n - 1]
                .iter()
                .any(|(name, _)| names.contains(name))
        };
        let replaced = is_cut(&n)
            && match case.back {
                Back::NewValue => has(&["p"]),
                Back::NewText => has(&lines::TEXT),
                Back::Same | Back::Below | Back::Undo => false,
            };
        let old = flat(lines[n]);
        let in_copy = copies
            .iter()
            .any(|text| text.lines().any(|line| line == old));
        let named = |loss: &RenderLoss| loss.block == ids[n - 1];
        any_replaced |= replaced;
        // A copy can be the whole text of the file, also with the other lines.
        let told = lost.iter().any(named) || in_copy && replaced;
        prop_assert_eq!(
            told,
            replaced,
            "the copy of {}: {:?} {:?}",
            ids[n - 1],
            copies,
            lost
        );
        if replaced && let Back::NewValue = case.back {
            let whole =
                |loss: &RenderLoss| named(loss) && loss.field == "p" && loss.value == whole_p;
            prop_assert!(
                lost.iter().any(whole),
                "{} lost {}: {:?}",
                ids[n - 1],
                whole_p,
                lost
            );
        }
    }
    prop_assert_eq!(!copies.is_empty(), any_replaced, "{:?}", copies);
    let mut now = kept.fields();
    now.remove(&EntityUri::block("l9"));
    prop_assert_eq!(now, want);
    let rows = kept.rows.lock().expect("no panic");
    let live = rows.values().all(|row| row.back);
    prop_assert!(live, "rows of live lines: {:?}", rows);
    Ok(())
}

/// What happens after the cut line `l3` came back with its values.
#[derive(Debug, Clone)]
enum Later {
    /// The store is again the one from before the line came back.
    PowerCut,
    /// The line gets these values in Holon, and is cut and pasted again.
    Values(Vec<(&'static str, Value)>),
    /// Holon deletes the line, the file loses it, and it is pasted again.
    Deleted,
}

fn check_later(values: &[(&'static str, Value)], later: &Later) -> Result<(), TestCaseError> {
    let l3 = EntityUri::block("l3");
    let life = LineNote::Overruled {
        line: l3.clone(),
        what: Overruled::Life,
    };
    let kept = Kept::new(&[Vec::new(), Vec::new(), values.to_vec()]);
    let without = |text: &str| -> String {
        let lines = text.lines().filter(|line| !line.contains("{l3}"));
        lines.collect::<Vec<_>>().join("\n")
    };
    let whole = usize::MAX;
    let (before, text) = (kept.fields(), kept.text());
    kept.take_in(&file(), &without(&text), whole)?;
    let old_store = kept.store.lock().expect("no panic").clone();
    let old_version = *kept.version.lock().expect("no panic");
    kept.take_in(&file(), &text, whole)?;
    prop_assert_eq!(&kept.fields(), &before, "the first time");

    let mut want = before[&l3].clone();
    let mut deleted = false;
    match later {
        Later::PowerCut => {
            *kept.store.lock().expect("no panic") = old_store;
            *kept.version.lock().expect("no panic") = old_version;
            kept.take_in(&file(), &format!("{text}\nmore {{l9}}"), whole)?;
        }
        Later::Values(new) => {
            {
                let mut store = kept.store.lock().expect("no panic");
                let line = store.iter_mut().find(|b| b.block.id == l3);
                let block = &mut line.expect("it lives").block;
                *block = Block::new_text(l3.clone(), p1(), "three");
                for (name, value) in new {
                    set(block, name, value);
                }
                put_in_order(&mut store);
                *kept.version.lock().expect("no panic") += 1;
            }
            want = kept.fields()[&l3].clone();
            let text = kept.text();
            kept.take_in(&file(), &text, whole)?;
            kept.take_in(&file(), &without(&text), whole)?;
            kept.take_in(&file(), &text, whole)?;
        }
        Later::Deleted => {
            cut(&mut kept.store.lock().expect("no panic"), &l3);
            *kept.version.lock().expect("no panic") += 1;
            kept.take_in(&file(), &without(&text), whole)?;
            kept.take_in(&file(), &text, whole)?;
            let shown = MarkedLines.parse(&file(), &text).expect("a page").blocks;
            let shown = shown.iter().find(|b| b.block.id == l3);
            want = lines::fields(&shown.expect("the file has it").block);
            deleted = true;
        }
    }
    prop_assert_eq!(&kept.fields()[&l3], &want);
    let notes = kept.notes.lock().expect("no panic");
    prop_assert_eq!(notes.contains(&life), deleted, "{:?}", notes);
    Ok(())
}

#[test]
fn a_line_that_lives_again_has_its_last_values_after_a_power_cut_or_a_second_cut() {
    let all = values();
    for later in [
        Later::PowerCut,
        Later::Values(Vec::new()),
        Later::Values(vec![("plain", Value::String("y".into()))]),
        Later::Deleted,
    ] {
        check_later(&all, &later).unwrap_or_else(|e| panic!("{later:?}: {e}"));
    }
    let some = || subsequence(all.clone(), 0..=all.len());
    let later = prop_oneof![
        Just(Later::PowerCut),
        some().prop_map(Later::Values),
        Just(Later::Deleted)
    ];
    TestRunner::default()
        .run(&(some(), later), |(values, later)| {
            check_later(&values, &later)
        })
        .unwrap_or_else(|e| panic!("{e}"));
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
            let mut records = kept.records.lock().expect("no panic");
            let record = records.get_mut(&file()).expect("the file has its record");
            record.base = Base::Known {
                text: without.as_str().into(),
                stamp: None,
            };
        }
        let row = Hidden {
            moved_off: Vec::new(),
            back: false,
            line: l2.clone(),
            fields: Vec::new(),
            at: WallTime(1),
        };
        (kept.rows.lock().expect("no panic")).insert(l2.clone(), row);
        *kept.notes.lock().expect("no panic") = before.clone();
        kept.take_in(&file(), &with_line, usize::MAX)
            .unwrap_or_else(|e| panic!("{before:?}: {e}"));
        let notes = kept.notes.lock().expect("no panic");
        let told = notes.iter().filter(|n| **n == life(&l2)).count();
        assert_eq!(told, 1, "before {before:?}, after {notes:?}");
    }
}

/// Lines are cut from their file and pasted into the one of another page, but
/// not all of them; then the missing ones are pasted too.
#[derive(Debug, Clone)]
struct Carried {
    lines: Vec<Vec<(&'static str, Value)>>,
    /// The first line is always one of them; the second one stands below it.
    pasted: Vec<usize>,
    /// The file that gets the missing lines.
    last: usize,
    stops: [usize; 3],
    stale: usize,
}

fn carried() -> impl Strategy<Value = Carried> {
    let all = values();
    let line = subsequence(all.clone(), 0..=all.len());
    let stop = || prop_oneof![1 => Just(usize::MAX), 1 => 0..4usize];
    (
        proptest::collection::vec(line, 3),
        subsequence(vec![2, 3], 0..=2),
        0..3usize,
        [stop(), stop(), stop()],
        0..5usize,
    )
        .prop_map(|(lines, more, last, stops, stale)| Carried {
            lines,
            pasted: [vec![1], more].concat(),
            last,
            stops,
            stale,
        })
}

fn fixed_carried() -> Vec<Carried> {
    let mut out = Vec::new();
    for lines in [vec![values(); 3], vec![Vec::new(); 3]] {
        for pasted in [vec![1], vec![1, 2], vec![1, 3]] {
            for last in 0..3 {
                for stop in [0, 1, 2, 3, usize::MAX] {
                    out.push(Carried {
                        lines: lines.clone(),
                        pasted: pasted.clone(),
                        last,
                        stops: [stop; 3],
                        stale: 0,
                    });
                }
            }
        }
    }
    out
}

fn check_carried(case: &Carried) -> Result<(), TestCaseError> {
    let kept = Kept::new(&case.lines);
    let before = kept.fields();
    let first = kept.text();
    let (lines, _) = numbered(&first);
    let flat = |n: &usize| lines[*n].trim_start_matches('>').to_string();
    let with = |file: &FileKey, more: Vec<String>| {
        let text = kept.disks.lock().expect("no panic")[file].clone();
        [vec![text], more].concat().join("\n")
    };
    let [b, c] = others().map(|(file, _)| file);
    *kept.stale.lock().expect("no panic") = case.stale;
    let left = [lines[0], lines[4]].join("\n");
    (kept.disks.lock().expect("no panic")).insert(file(), left.clone());
    let pasted = with(&b, case.pasted.iter().map(flat).collect());
    kept.take_in(&b, &pasted, case.stops[0])?;
    kept.take_in(&file(), &left, case.stops[1])?;

    let ids = ["l1", "l2", "l3"].map(EntityUri::block);
    let now = kept.fields();
    let missing: Vec<usize> = (1..4).filter(|n| !now.contains_key(&ids[n - 1])).collect();
    for n in &missing {
        prop_assert!(!case.pasted.contains(n), "{} was pasted", ids[n - 1]);
        // A row without values only says that the line is not in the store.
        let rows = kept.rows.lock().expect("no panic");
        let has = rows
            .get(&ids[n - 1])
            .is_some_and(|row| !row.fields.is_empty());
        prop_assert_eq!(has, !case.lines[n - 1].is_empty(), "row of {}", ids[n - 1]);
    }
    if !missing.is_empty() {
        let last = [file(), b, c][case.last].clone();
        let text = with(&last, missing.iter().map(flat).collect());
        kept.take_in(&last, &text, case.stops[2])?;
    }
    prop_assert_eq!(kept.fields(), before);
    let rows = kept.rows.lock().expect("no panic");
    let live = rows.values().all(|row| row.back);
    prop_assert!(live, "rows of live lines: {:?}", rows);
    Ok(())
}

#[test]
fn a_line_whose_parent_goes_to_another_file_keeps_each_value_that_no_file_showed() {
    for case in fixed_carried() {
        check_carried(&case).unwrap_or_else(|e| panic!("{case:?}: {e}"));
    }
    TestRunner::default()
        .run(&carried(), |case| check_carried(&case))
        .unwrap_or_else(|e| panic!("{e}"));
}
