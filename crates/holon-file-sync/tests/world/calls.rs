//! Every port call of the core stays open until the test ends it. The world
//! computes the end from its state at that moment.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Context;
use std::task::Poll;

use async_trait::async_trait;
use holon_file_sync::file_port::DiskSeen;
use holon_file_sync::file_port::Failure;
use holon_file_sync::file_port::FileChange;
use holon_file_sync::file_port::FileEnd;
use holon_file_sync::file_port::FilePort;
use holon_file_sync::file_port::KeptCopy;
use holon_file_sync::file_port::ListError;
use holon_file_sync::file_port::Listing;
use holon_file_sync::file_port::Scope;
use holon_file_sync::file_port::SlotEnd;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::file_port::SlotSeen;
use holon_file_sync::file_port::WithoutAnswer;
use holon_file_sync::listing::Known;
use holon_file_sync::listing::Walk;
use holon_file_sync::record::FollowPort;
use holon_file_sync::record::Loaded;
use holon_file_sync::record::Owed;
use holon_file_sync::record::RecordChange;
use holon_file_sync::record::RecordError;
use holon_file_sync::record::RecordPort;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::DecideUnderLock;
use holon_file_sync::store_port::EndNotKnown;
use holon_file_sync::store_port::MovedFrom;
use holon_file_sync::store_port::OldLine;
use holon_file_sync::store_port::StoreChange;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StorePort;
use holon_file_sync::store_port::StoreView;
use holon_file_sync::store_port::Wants;
use holon_file_sync::types::ChangeNo;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::Reason;
use holon_file_sync::types::Stamp;
use holon_file_sync::types::TextHash;
use holon_file_sync::types::WallTime;

pub enum Call {
    Read(FileKey),
    /// Its next steps, until it needs a text or ends.
    List(Scope, Arc<Mutex<Walk>>),
    Change(FileChange, SlotName),
    FreeSlot(FileKey),
    LookAtSlot(SlotName),
    ReadSlot(SlotName),
    RemoveSlot(SlotName, (Stamp, TextHash), WithoutAnswer),
    Keep(KeptCopy, WallTime),
    View(Wants),
    Apply(StoreChange),
    ApplyDecided(Wants, DecideUnderLock),
    Save(StoreDoc),
    SaveRecords(Vec<RecordChange>),
    Follow(String, Owed),
}

/// The kinds of call, for the faults and the counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    Read,
    List,
    Change,
    FreeSlot,
    LookAtSlot,
    ReadSlot,
    RemoveSlot,
    Keep,
    View,
    Apply,
    ApplyDecided,
    Save,
    SaveRecords,
    Follow,
}

/// What cannot go on while a call fails or hangs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Holds {
    /// The page with its file and its store.
    Page,
    Slot(SlotName),
    /// Only news about files.
    Listing,
}

impl Call {
    pub fn holds(&self) -> Holds {
        match self {
            Call::List(..) => Holds::Listing,
            Call::LookAtSlot(slot) | Call::ReadSlot(slot) | Call::RemoveSlot(slot, ..) => {
                Holds::Slot(slot.clone())
            }
            Call::Read(_)
            | Call::Change(..)
            | Call::FreeSlot(_)
            | Call::Keep(..)
            | Call::View(_)
            | Call::Apply(_)
            | Call::ApplyDecided(..)
            | Call::Save(_)
            | Call::SaveRecords(_)
            | Call::Follow(..) => Holds::Page,
        }
    }

    pub fn kind(&self) -> Kind {
        match self {
            Call::Read(_) => Kind::Read,
            Call::List(..) => Kind::List,
            Call::Change(..) => Kind::Change,
            Call::FreeSlot(_) => Kind::FreeSlot,
            Call::LookAtSlot(_) => Kind::LookAtSlot,
            Call::ReadSlot(_) => Kind::ReadSlot,
            Call::RemoveSlot(..) => Kind::RemoveSlot,
            Call::Keep(..) => Kind::Keep,
            Call::View(_) => Kind::View,
            Call::Apply(_) => Kind::Apply,
            Call::ApplyDecided(..) => Kind::ApplyDecided,
            Call::Save(_) => Kind::Save,
            Call::SaveRecords(_) => Kind::SaveRecords,
            Call::Follow(..) => Kind::Follow,
        }
    }
}

pub enum Reply {
    Read(DiskSeen),
    List(Result<Listing, ListError>),
    /// The listing needs this text.
    ListNeeds(FileKey),
    Change(FileEnd),
    FreeSlot(Result<SlotName, Failure>),
    LookAtSlot(SlotSeen),
    ReadSlot(DiskSeen),
    RemoveSlot(SlotEnd),
    Keep(Result<FileKey, Reason>),
    View(Result<StoreView, EndNotKnown>),
    Apply(Result<Applied, EndNotKnown>),
    ApplyDecided(Result<Option<Applied>, EndNotKnown>),
    Save(Result<ChangeNo, Reason>),
    SaveRecords(Result<(), RecordError>),
    Follow(Result<(), Reason>),
}

#[derive(Default)]
pub struct HubState {
    next: u64,
    pub open: BTreeMap<u64, Call>,
    done: BTreeMap<u64, Reply>,
}

#[derive(Clone, Default)]
pub struct Hub(pub Arc<Mutex<HubState>>);

impl Hub {
    /// The commits that the core asked for and that did not end yet.
    pub fn open_commits(&self) -> Vec<Vec<RecordChange>> {
        let open = &self.0.lock().unwrap().open;
        let commit = |call: &Call| match call {
            Call::SaveRecords(changes) => Some(changes.clone()),
            _ => None,
        };
        open.values().filter_map(commit).collect()
    }

    pub fn open_ids(&self) -> Vec<u64> {
        self.0.lock().unwrap().open.keys().copied().collect()
    }

    pub fn open_kind(&self, id: u64) -> Kind {
        self.0.lock().unwrap().open[&id].kind()
    }

    pub fn holds(&self, id: u64) -> Holds {
        self.0.lock().unwrap().open[&id].holds()
    }

    pub fn take(&self, id: u64) -> Call {
        self.0
            .lock()
            .unwrap()
            .open
            .remove(&id)
            .expect("no such open call")
    }

    /// The call goes on: a later release does its next step.
    pub fn put_back(&self, id: u64, call: Call) {
        self.0.lock().unwrap().open.insert(id, call);
    }

    /// Some open call matches.
    pub fn any_open(&self, pred: impl Fn(&Call) -> bool) -> bool {
        self.0.lock().unwrap().open.values().any(pred)
    }

    /// The first open call for which `pick` has an answer, with this answer.
    pub fn pick_open<T>(&self, pick: impl Fn(&Call) -> Option<T>) -> Option<(u64, T)> {
        let hub = self.0.lock().unwrap();
        hub.open
            .iter()
            .find_map(|(id, call)| Some((*id, pick(call)?)))
    }

    pub fn open_matches(&self, id: u64, pred: impl Fn(&Call) -> bool) -> bool {
        self.0.lock().unwrap().open.get(&id).is_some_and(pred)
    }

    pub fn end(&self, id: u64, reply: Reply) {
        self.0.lock().unwrap().done.insert(id, reply);
    }

    /// Calls taken but never ended: a call that never comes back.
    pub fn is_empty(&self) -> bool {
        self.0.lock().unwrap().open.is_empty()
    }

    async fn call(&self, call: Call) -> Reply {
        let id = {
            let mut state = self.0.lock().unwrap();
            state.next += 1;
            let id = state.next;
            state.open.insert(id, call);
            id
        };
        Pending {
            hub: self.clone(),
            id,
        }
        .await
    }
}

struct Pending {
    hub: Hub,
    id: u64,
}

impl Future for Pending {
    type Output = Reply;

    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Reply> {
        match self.hub.0.lock().unwrap().done.remove(&self.id) {
            Some(reply) => Poll::Ready(reply),
            None => Poll::Pending,
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        let mut state = self.hub.0.lock().unwrap();
        state.open.remove(&self.id);
        state.done.remove(&self.id);
    }
}

macro_rules! expect_reply {
    ($reply:expr, $variant:ident) => {
        match $reply {
            Reply::$variant(value) => value,
            _ => panic!(concat!(
                "the world answered ",
                stringify!($variant),
                " with another reply"
            )),
        }
    };
}

pub struct SimPorts {
    pub hub: Hub,
}

#[async_trait]
impl FilePort for SimPorts {
    async fn read(&self, file: &FileKey) -> DiskSeen {
        expect_reply!(self.hub.call(Call::Read(file.clone())).await, Read)
    }

    async fn list(&self, scope: &Scope, known: Option<Known>) -> Result<Listing, ListError> {
        let walk = Arc::new(Mutex::new(Walk::new(scope, known)));
        loop {
            match self.hub.call(Call::List(scope.clone(), walk.clone())).await {
                Reply::ListNeeds(file) => {
                    let disk = self.read(&file).await;
                    walk.lock().unwrap().was_read(disk);
                }
                reply => return expect_reply!(reply, List),
            }
        }
    }

    async fn change(&self, change: &FileChange, slot: &SlotName) -> FileEnd {
        expect_reply!(
            self.hub
                .call(Call::Change(change.clone(), slot.clone()))
                .await,
            Change
        )
    }

    async fn free_slot(&self, file: &FileKey) -> Result<SlotName, Failure> {
        expect_reply!(self.hub.call(Call::FreeSlot(file.clone())).await, FreeSlot)
    }

    async fn look_at_slot(&self, slot: &SlotName) -> SlotSeen {
        expect_reply!(
            self.hub.call(Call::LookAtSlot(slot.clone())).await,
            LookAtSlot
        )
    }

    async fn read_slot(&self, slot: &SlotName) -> DiskSeen {
        expect_reply!(self.hub.call(Call::ReadSlot(slot.clone())).await, ReadSlot)
    }

    async fn remove_slot(
        &self,
        slot: &SlotName,
        decided: &(Stamp, TextHash),
        without_answer: WithoutAnswer,
    ) -> SlotEnd {
        expect_reply!(
            self.hub
                .call(Call::RemoveSlot(slot.clone(), *decided, without_answer))
                .await,
            RemoveSlot
        )
    }

    async fn keep(&self, copy: &KeptCopy, at: WallTime) -> Result<FileKey, Reason> {
        expect_reply!(self.hub.call(Call::Keep(copy.clone(), at)).await, Keep)
    }
}

#[async_trait]
impl StorePort for SimPorts {
    async fn view(&self, wants: &Wants) -> Result<StoreView, EndNotKnown> {
        expect_reply!(self.hub.call(Call::View(wants.clone())).await, View)
    }

    async fn apply(&self, change: StoreChange) -> Result<Applied, EndNotKnown> {
        expect_reply!(self.hub.call(Call::Apply(change)).await, Apply)
    }

    async fn apply_decided(
        &self,
        wants: &Wants,
        decide: DecideUnderLock,
    ) -> Result<Option<Applied>, EndNotKnown> {
        expect_reply!(
            self.hub
                .call(Call::ApplyDecided(wants.clone(), decide))
                .await,
            ApplyDecided
        )
    }

    async fn save(&self, doc: &StoreDoc) -> Result<ChangeNo, Reason> {
        expect_reply!(self.hub.call(Call::Save(doc.clone())).await, Save)
    }

    async fn old_lines(&self, _: &[MovedFrom]) -> Result<Vec<OldLine>, EndNotKnown> {
        panic!("old lines belong to moves between documents, which the r1 world has not")
    }
}

#[async_trait]
impl RecordPort for SimPorts {
    async fn load(&self) -> Result<Loaded, RecordError> {
        panic!("the core loads no records: the shell loads them before the start")
    }

    async fn save(&self, changes: &[RecordChange]) -> Result<(), RecordError> {
        expect_reply!(
            self.hub.call(Call::SaveRecords(changes.to_vec())).await,
            SaveRecords
        )
    }
}

#[async_trait]
impl FollowPort for SimPorts {
    async fn follow(&self, _: &FileKey, text: &str, what: Owed) -> Result<(), Reason> {
        expect_reply!(
            self.hub.call(Call::Follow(text.to_string(), what)).await,
            Follow
        )
    }
}
