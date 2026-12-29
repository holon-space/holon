//! Slots whose rows are lost, beside files that have nothing to do with them.

use std::cell::RefCell;

use proptest::prelude::*;

use super::*;
use crate::format::Parsed;
use crate::record::LostSlot;

thread_local! {
    /// The file and the text of each parse, in the order of the calls.
    static PARSED: RefCell<Vec<(FileKey, String)>> = const { RefCell::new(Vec::new()) };
}

/// The first word can name a page, and the rest is the text of the page. As in
/// the vault, a file that Holon only reads names none.
struct Mixed;

impl Format for Mixed {
    fn version(&self) -> crate::format::FormatVersion {
        Words.version()
    }
    fn writes(&self, file: &FileKey) -> bool {
        file.as_str().ends_with(".org")
    }
    fn parse(&self, file: &FileKey, text: &str) -> Result<Parsed, Reason> {
        PARSED.with_borrow_mut(|parsed| parsed.push((file.clone(), text.to_string())));
        let id = named(text).filter(|_| self.writes(file));
        let page = id.clone().unwrap_or_else(|| page_id("block:none"));
        let words = Vec::from_iter(text.split_whitespace().filter(|w| !w.starts_with("block:")));
        let block = holon_api::block::Block {
            created_at: 0,
            updated_at: 0,
            ..holon_api::block::Block::new_text(
                page,
                holon_api::EntityUri::no_parent(),
                words.join(" "),
            )
        };
        Ok(Parsed {
            without_id: (id.is_none().then(|| block.id.clone()).into_iter()).collect(),
            page: id,
            blocks: vec![crate::store_port::StoredBlock {
                block,
                place: crate::store_port::Place {
                    parent: holon_api::EntityUri::no_parent(),
                    after: None,
                },
            }],
            seconds: BTreeMap::new(),
        })
    }
    fn render(
        &self,
        _: &FileKey,
        _: &[crate::store_port::StoredBlock],
    ) -> Result<holon_api::Rendered, Reason> {
        Err(Reason("not in this test".into()))
    }
    fn ids_in(&self, text: &str) -> BTreeSet<LineId> {
        Words.ids_in(text)
    }
    fn follows(&self, file: &FileKey, text: &str) -> crate::format::Follows {
        Words.follows(file, text)
    }
    fn is_layout(&self, property: &str) -> bool {
        Words.is_layout(property)
    }
    fn page_file(&self, titles: &[&str]) -> Result<FileKey, Reason> {
        Words.page_file(titles)
    }
    fn collision_key(&self, file: &FileKey) -> String {
        Words.collision_key(file)
    }
    fn shipped(&self, page: &PageId) -> Option<Arc<str>> {
        Words.shipped(page)
    }
}

fn named(text: &str) -> Option<PageId> {
    let first = text.split_whitespace().next()?;
    first.starts_with("block:").then(|| page_id(first))
}

/// A file of the vault: one that Holon writes, or a recipe.
#[derive(Debug, Clone, Copy)]
enum Kind {
    Org,
    Recipe,
}

/// What the text of a slot says about the page of a file.
#[derive(Debug, Clone, Copy)]
enum Slot {
    NoPage,
    /// Another value than each text of its file.
    OtherValue(usize),
    /// Of a page that has no file.
    ForeignPage,
}

struct Vault {
    kinds: Vec<Kind>,
    disk: Vec<Shown>,
}

impl Vault {
    fn file(&self, n: usize) -> FileKey {
        file_key(&match self.kinds[n] {
            Kind::Org => format!("r{n}.org"),
            Kind::Recipe => format!("r{n}.cook"),
        })
    }

    fn number(&self, file: &FileKey) -> usize {
        let all = 0..self.kinds.len();
        all.into_iter()
            .find(|n| self.file(*n) == *file)
            .expect("a file of the vault")
    }

    fn text(&self, n: usize, word: &str, version: u64) -> Shown {
        match self.kinds[n] {
            Kind::Org => shown(&format!("block:r{n} {word}"), version),
            Kind::Recipe => shown(word, version),
        }
    }

    fn record(&self, n: usize) -> FileRecord {
        FileRecord {
            file: self.file(n),
            page: page_id(&format!("block:r{n}")),
            ..record(&self.disk[n])
        }
    }

    /// The job takes the text of an earlier look before the one of now.
    fn takes_older(&self, n: usize, read: &Shown) -> End {
        let base = record(read).base;
        End::Job(Box::new(JobEnd {
            read_before: Some(TextHash::of(&read.text)),
            seen: Some(DiskSeen::Text(self.disk[n].clone())),
            after: Some(After {
                changes: vec![RecordChange::Record(Arc::new(FileRecord {
                    base,
                    ..self.record(n)
                }))],
                ..After::default()
            }),
            ..JobEnd::default()
        }))
    }

    /// Ends each call well until none runs.
    fn settle(&self, hand: &mut Hand) {
        let synced = |n: usize| saves(&self.disk[n], self.record(n));
        while !hand.open.is_empty() {
            let effect = hand.open.remove(0);
            let end = match &effect.work {
                Work::Scan { .. } => End::Scan(Ok(Listing {
                    files: (self.disk.iter().enumerate())
                        .map(|(n, text)| Listed {
                            file: self.file(n),
                            stamp: text.stamp,
                            kind: ListedKind::Page,
                        })
                        .collect(),
                    still: true,
                    ..Listing::default()
                })),
                Work::Look(file) => {
                    let text = self.disk[self.number(file)].clone();
                    End::Look {
                        names: Some(Names::Page(named(&text.text))),
                        disk: DiskSeen::Text(text),
                    }
                }
                Work::Job(Job::TakeIn(file)) => {
                    let n = self.number(file);
                    let given = effect.given.as_ref().expect("a job");
                    match &given.read_before {
                        Some(read) => self.takes_older(n, read),
                        None => synced(n),
                    }
                }
                Work::Job(Job::WriteOut(page)) => {
                    let home = hand.sync.home_of(page.as_str()).expect("a file");
                    synced(self.number(&file_key(&home)))
                }
                Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(0))),
                Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                other => panic!("not in this vault: {other:?}"),
            };
            hand.event(Event::Ended(effect.id, Ended(end)));
        }
    }
}

/// The files `edits` get a new text, one after the other.
fn lost_slots_beside_files(kinds: &[Kind], slots: &[Slot], edits: &[usize]) {
    PARSED.set(Vec::new());
    let mut vault = Vault {
        kinds: kinds.to_vec(),
        disk: Vec::new(),
    };
    vault.disk = (0..kinds.len()).map(|n| vault.text(n, "base", 1)).collect();
    let lost = |(n, slot): (usize, &Slot)| match slot {
        Slot::NoPage => format!("lost{n}"),
        Slot::OtherValue(of) => format!("block:r{} lost{n}", of % kinds.len()),
        Slot::ForeignPage => format!("block:foreign lost{n}"),
    };
    let texts = Vec::from_iter(slots.iter().enumerate().map(lost));
    let loaded = Loaded {
        files: (0..kinds.len()).map(|n| vault.record(n)).collect(),
        lost_slots: (texts.iter().enumerate())
            .map(|(n, text)| LostSlot {
                name: SlotName(format!("s{n}")),
                now: DiskSeen::Text(shown(text, 5)),
            })
            .collect(),
        ..Loaded::default()
    };
    let (sync, effects) = FileSync::start(loaded, &Mixed, at(0));
    let mut hand = Hand {
        sync,
        open: Vec::new(),
        starts: BTreeMap::new(),
        clock: 1,
        slot_texts: BTreeMap::new(),
        ended: 0,
    };
    hand.take(effects);
    vault.settle(&mut hand);
    for (version, n) in (2..).zip(edits) {
        let n = n % kinds.len();
        vault.disk[n] = vault.text(n, &format!("new{version}"), version);
        hand.event(Event::FileTouched(vault.file(n)));
        vault.settle(&mut hand);
        hand.clock += 6;
        hand.event(Event::Due);
        vault.settle(&mut hand);
        let record = &hand.sync.records[&vault.file(n)];
        assert_eq!(text_of(&record.base), Some(&*vault.disk[n].text));
    }
    assert_eq!(
        hand.sync.told.lost_slots.len(),
        slots.len(),
        "each stays told"
    );
    let needless = Vec::from_iter((PARSED.take().into_iter()).filter(|(file, text)| {
        texts.contains(text) && named(text) != Some(vault.record(vault.number(file)).page)
    }));
    assert!(
        needless.is_empty(),
        "parsed as the file of another page: {needless:?}"
    );

    // The ids change no answer: beside the one of the page each text is parsed.
    for n in 0..kinds.len() {
        let record = &hand.sync.records[&vault.file(n)];
        let base = text_of(&record.base).expect("a text").to_string();
        // The same value in another form.
        let same = base.replace(' ', "  ");
        for text in texts.iter().chain([&base, &same]) {
            let has = |ids| crate::decide::base_has(record, text, &ids, &Mixed);
            let answer = has(Mixed.ids_in(text));
            assert_eq!(answer, has(BTreeSet::from([record.page.clone()])), "{text}");
            assert_eq!(answer, *text == base || *text == same, "{text}");
        }
    }
}

fn kind() -> impl Strategy<Value = Kind> {
    prop_oneof![Just(Kind::Org), Just(Kind::Recipe)]
}

fn slot() -> impl Strategy<Value = Slot> {
    prop_oneof![
        Just(Slot::NoPage),
        any::<usize>().prop_map(Slot::OtherValue),
        Just(Slot::ForeignPage),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: ProptestConfig::default().cases.min(32),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn a_lost_slot_is_parsed_only_as_the_file_of_the_page_that_it_names(
        kinds in prop::collection::vec(kind(), 1..=5),
        slots in prop::collection::vec(slot(), 1..=6),
        edits in prop::collection::vec(any::<usize>(), 0..6),
    ) {
        lost_slots_beside_files(&kinds, &slots, &edits);
    }
}
