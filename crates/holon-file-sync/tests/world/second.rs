//! A second known file with a page of its own that never changes. So the
//! deletion of the file of a case empties no vault. The world answers each call
//! about it at once: it moves no call of the case.

use std::collections::BTreeMap;
use std::sync::Arc;

use holon_api::EntityUri;
use holon_api::Value;
use holon_api::block::Block;
use holon_file_sync::decide::Job;
use holon_file_sync::record::Base;
use holon_file_sync::record::FileRecord;
use holon_file_sync::record::RecordChange;
use holon_file_sync::store_port::LineNow;
use holon_file_sync::store_port::PageView;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StoreVersion;
use holon_file_sync::store_port::StoreView;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::store_port::Wants;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::PageId;
use holon_file_sync::types::Shown;
use holon_file_sync::types::Stamp;

use super::calls::Call;
use super::calls::Reply;
use super::disk::Fault;
use super::disk::SimDisk;
use super::format::is_org;
use super::format::root;
use super::store::SimStore;

pub struct Second {
    pub record: FileRecord,
    blocks: Vec<StoredBlock>,
}

impl Second {
    /// `version`: of the store of the vault at the first start.
    pub fn new(version: StoreVersion) -> Self {
        let id = EntityUri::block("stays");
        let mut page = Block::new_text(id.clone(), root(), "stays");
        page.set_page(true);
        if is_org() {
            (page.properties).insert("title".into(), Value::String("stays".into()));
        }
        let line = Block::new_text(EntityUri::block("stays1"), id.clone(), "always there");
        let blocks = Vec::from([page, line].map(|block| StoredBlock {
            place: Place {
                parent: block.parent_id.clone(),
                after: None,
            },
            block,
        }));
        let file = FileKey::parse("stays.outline").unwrap();
        let format = super::property::format();
        let text = format.render(&file, &blocks).expect("a plain page").text;
        let stamp = Stamp {
            modified_ns: 1,
            size: text.len() as u64,
            inode: u64::MAX,
        };
        let record = FileRecord {
            file,
            page: id,
            base: Base::Known {
                text: Arc::from(text),
                stamp: Some(stamp),
            },
            base_file: None,
            old_title: None,
            store: Some(version),
            stored: None,
            paired: true,
            home_unread: false,
            folder: None,
            format: Some(format.version()),
            saved: None,
            base_young: false,
            over: BTreeMap::new(),
            being_taken_in: None,
            open_write: None,
            lines: BTreeMap::new(),
            new_ids: Vec::new(),
            refusal: None,
            waits: Vec::new(),
            owes: Default::default(),
        };
        Self { record, blocks }
    }

    pub fn on_disk(&self) -> (FileKey, Shown) {
        let Base::Known {
            text,
            stamp: Some(stamp),
        } = &self.record.base
        else {
            unreachable!("made in `new`")
        };
        let shown = Shown {
            text: text.clone(),
            stamp: *stamp,
            young: false,
        };
        (self.record.file.clone(), shown)
    }

    pub fn has_job(&self, job: &Job) -> bool {
        match job {
            Job::TakeIn(file) => *file == self.record.file,
            Job::WriteOut(page) | Job::PageLost(page) => self.is_page(page),
            Job::TakeSlot(_) | Job::Answer(..) => false,
        }
    }

    fn is_page(&self, page: &PageId) -> bool {
        *page == self.record.page
    }

    fn has_change(&self, change: &RecordChange) -> bool {
        match change {
            RecordChange::Mark { file, .. } => *file == self.record.file,
            RecordChange::Record(record) => record.file == self.record.file,
            _ => false,
        }
    }

    /// This call is about this file, or a part of it is.
    pub fn is_asked(&self, call: &Call) -> bool {
        match call {
            Call::Read(file) => *file == self.record.file,
            Call::View(wants) | Call::ApplyDecided(wants, _) => {
                matches!(&wants.pages[..], [page] if self.is_page(page))
            }
            Call::SaveRecords(changes) => changes.iter().any(|c| self.has_change(c)),
            _ => false,
        }
    }

    /// The answer, or the call without its part about this file.
    #[expect(
        clippy::result_large_err,
        reason = "the call goes on to the next world"
    )]
    pub fn answer(&self, call: Call, disk: &SimDisk, store: &mut SimStore) -> Result<Reply, Call> {
        Ok(match call {
            Call::Read(file) => Reply::Read(disk.look(&file)),
            Call::View(wants) => Reply::View(Ok(self.view(&wants, store))),
            Call::ApplyDecided(wants, decide) => {
                let change = decide(&self.view(&wants, store));
                assert!(change.is_none(), "a change of the page that never changes");
                Reply::ApplyDecided(Ok(None))
            }
            Call::SaveRecords(mut changes) => {
                changes.retain(|c| !self.has_change(c));
                if !changes.is_empty() {
                    return Err(Call::SaveRecords(changes));
                }
                Reply::SaveRecords(Ok(()))
            }
            _ => panic!("not a call about the second file"),
        })
    }

    fn view(&self, wants: &Wants, store: &mut SimStore) -> StoreView {
        let version = Wants {
            known: wants.known.clone(),
            ..Wants::default()
        };
        let Reply::View(Ok(view)) = store.answer(Call::View(version), Fault::None) else {
            unreachable!("a view without a fault")
        };
        let line = |id: &EntityUri| match self.blocks.iter().find(|b| b.block.id == *id) {
            Some(here) => LineNow::Here(Box::new(here.clone())),
            None => LineNow::NotHeld,
        };
        StoreView {
            pages: vec![PageView::Loaded {
                doc: StoreDoc::Global,
                mount: None,
                above: Vec::new(),
                blocks: self.blocks.clone(),
                below: Vec::new(),
            }],
            lines: (wants.lines.iter())
                .map(|wanted| (wanted.line.clone(), line(&wanted.line)))
                .collect(),
            ..view
        }
    }
}

/// Examples, not a PBT: the draws of the files world have the rule; here the
/// one file of a vault goes, and the three moments of a stop are the input.
#[test]
fn the_only_file_of_a_vault_goes_and_its_page_stays() {
    use std::time::Duration;

    use holon_file_sync::Notice;
    use holon_file_sync::notice::What;

    use super::case::FILE;
    use super::case::page_id;
    use super::driver::World;
    use super::property::Start;
    use super::property::with_world;

    for org in [false, true] {
        for second in [false, true] {
            for stop in [None, Some(false), Some(true)] {
                let case = format!("org {org}, second {second}, stop {stop:?}");
                with_world(org, Start::Both, second, |world| {
                    world.start();
                    assert!(world.settle(), "{case}");
                    world.pass(Duration::from_secs(400));
                    let text = world.disk.text(FILE).unwrap().to_string();
                    let restart = |world: &mut World<'_>, now: bool| {
                        if now {
                            world.crash();
                            world.start();
                        }
                    };
                    world.disk.remove(FILE);
                    restart(world, stop == Some(false));
                    world.touched_from_outside();
                    assert!(world.settle(), "{case}");
                    restart(world, stop == Some(true));
                    assert!(world.settle(), "{case}");
                    world.count_jobs_from_here();
                    world.pass(Duration::from_secs(400));
                    assert!(world.jobs <= 2, "{case}: {} jobs", world.jobs);
                    let told = |world: &World<'_>| {
                        let all = world.core.as_ref().unwrap().notices();
                        let of = |n: &&Notice| matches!(n.what, What::GoneTogether { .. });
                        (all.len(), all.iter().filter(of).count())
                    };
                    assert_eq!(world.store.mem.is_live(&page_id()), !second, "{case}");
                    if second {
                        return;
                    }
                    assert_eq!(told(world), (1, 1), "{case}");
                    world.disk.create(FILE, &text);
                    world.touched_from_outside();
                    assert!(world.settle(), "{case}");
                    assert_eq!(told(world), (0, 0), "{case}");
                    assert!(world.store.mem.is_live(&page_id()), "{case}");
                    assert_eq!(world.disk.text(FILE), Some(&*text), "{case}");
                });
            }
        }
    }
}
