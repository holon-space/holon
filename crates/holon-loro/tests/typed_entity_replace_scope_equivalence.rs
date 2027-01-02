//! `replace_scope` tombstones the live entities of its scope that the new rows
//! do not name, writes every row, and refuses a row whose id another scope
//! holds. The expected effect is derived from a per-entity read of the store
//! before the call: read each key through `read_entity`, which resolves the
//! root map per entity. The rows change by every way between two calls: own
//! operations, a peer, undo, revert, a load and a join. After each of them the
//! rows of each owner are those that a walk over all keys finds. While that
//! walk meets a row that it cannot read, both refuse with the reason.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;

use holon_api::EntityName;
use holon_api::TypeDefinition;
use holon_api::Value;
use holon_core::OperationProvider;
use holon_core::TypeWriteAuthority;
use holon_core::storage::types::StorageEntity;
use holon_core::type_write_rule::ScopeReplacement;
use holon_core::type_write_rule::WriteSchema;
use holon_loro::WriteOrigin;
use holon_loro::loro_document::LoroDocument;
use holon_loro::loro_entity_operations::LoroTypeWriteAuthority;
use holon_loro::loro_entity_operations::StoredEntity;
use holon_loro::loro_entity_operations::TOMBSTONE_KEY;
use holon_loro::loro_entity_operations::entity_root_name;
use holon_loro::loro_entity_operations::read_entity;
use holon_loro::loro_entity_operations::rows_read;
use holon_loro::loro_entity_operations::take_over_typed;
use holon_loro::mergeable_child::ensure_map;
use holon_loro::rows_of_owner;
use loro::ExportMode;
use loro::Frontiers;
use loro::LoroMap;
use loro::LoroValue;
use loro::UndoManager;
use loro::ValueOrContainer;
use proptest::prelude::*;
use proptest::sample::Index;
use proptest::test_runner::TestRunner;

const TYPE: &str = "cookware";
const OWNERS: usize = 3;
const IDS: usize = 6;

fn type_def() -> TypeDefinition {
    serde_json::from_value(serde_json::json!({
        "name": TYPE,
        "primary_key": "id",
        "fields": [
            {"name": "id", "sql_type": "TEXT", "primary_key": true},
            {"name": "recipe_id", "sql_type": "TEXT"},
            {"name": "name", "sql_type": "TEXT", "nullable": true},
        ],
    }))
    .expect("the test type parses")
}

fn key_of(n: usize) -> String {
    format!("x{n}")
}

fn owner_of(o: usize) -> String {
    format!("recipe:r{o}")
}

fn scope(owner: usize, ids: &BTreeSet<usize>) -> StorageEntity {
    let rows = ids
        .iter()
        .map(|&n| {
            StorageEntity::from([
                (
                    "id".into(),
                    Value::String(format!("{}:{}", EntityName::new(TYPE).as_str(), key_of(n))),
                ),
                ("recipe_id".into(), Value::String(owner_of(owner))),
                ("name".into(), Value::Null),
            ])
        })
        .collect();
    ScopeReplacement::new("recipe_id".to_string(), owner_of(owner), rows)
        .expect("the scope holds its rows")
        .params()
}

type Rows = HashMap<usize, Option<StoredEntity>>;
/// Why rows cannot be read; each reason names its row.
type Unreadable = Vec<String>;

/// Each key's stored state, read one entity at a time: the judge of each
/// answer.
fn stored(doc: &LoroDocument) -> Result<Rows, Unreadable> {
    let entity = EntityName::new(TYPE);
    let root = entity_root_name(&entity);
    let (mut rows, mut unreadable) = (Rows::new(), Unreadable::new());
    doc.with_read(|d| {
        for n in 0..IDS {
            match read_entity(d, &root, &entity, &key_of(n)) {
                Ok(row) => {
                    rows.insert(n, row);
                }
                Err(reason) => unreadable.push(format!("{reason:#}")),
            }
        }
        Ok(())
    })
    .unwrap();
    if unreadable.is_empty() {
        Ok(rows)
    } else {
        Err(unreadable)
    }
}

/// An answer beside rows that cannot be read is a refusal that names one.
fn assert_refused<T: std::fmt::Debug>(
    what: &str,
    answer: Result<T, String>,
    unreadable: &[String],
) {
    let refusal = match answer {
        Ok(told) => panic!("{what} passed over the unreadable {unreadable:?}: {told:?}"),
        Err(refusal) => refusal,
    };
    assert!(
        unreadable.iter().any(|reason| refusal.contains(reason)),
        "{what} is refused with {refusal:?}, not for one of {unreadable:?}"
    );
}

fn live_owner(stored: &Option<StoredEntity>) -> Option<String> {
    stored
        .as_ref()
        .filter(|s| s.live)
        .and_then(|s| s.fields.get("recipe_id"))
        .and_then(|v| v.as_string().map(str::to_string))
}

/// What the drawn steps met, and how often.
const SITUATIONS: [&str; 10] = [
    "an unreadable row of the same owner",
    "an unreadable row of another owner",
    "a deleted unreadable row of another owner",
    "an unreadable row named in the new rows",
    "an unreadable row at the first question",
    "an unreadable row at the next question",
    "a row unreadable after the index was built",
    "every row readable again",
    "a restart with an unreadable row",
    "every row readable again after such a restart",
];

thread_local! {
    static SEEN: RefCell<BTreeMap<&'static str, usize>> = const { RefCell::new(BTreeMap::new()) };
}

fn saw(situation: &'static str) {
    assert!(SITUATIONS.contains(&situation), "{situation}");
    SEEN.with_borrow_mut(|seen| *seen.entry(situation).or_default() += 1);
}

/// Counts what the replacement of `owner` meets when one row alone is
/// unreadable, so that the refusal is for this row.
fn saw_replacement(doc: &LoroDocument, owner: &str, named: &BTreeSet<usize>) {
    let entity = EntityName::new(TYPE);
    let root = entity_root_name(&entity);
    doc.with_read(|d| {
        let unreadable: Vec<usize> = (0..IDS)
            .filter(|&n| read_entity(d, &root, &entity, &key_of(n)).is_err())
            .collect();
        let [n] = unreadable[..] else { return Ok(()) };
        if named.contains(&n) {
            saw("an unreadable row named in the new rows");
            return Ok(());
        }
        let Some(ValueOrContainer::Container(loro::Container::Map(row))) =
            d.get_map(root.as_str()).get(&key_of(n))
        else {
            return Ok(());
        };
        if let Some(ValueOrContainer::Value(LoroValue::String(held))) = row.get("recipe_id") {
            if held.as_str() == owner {
                saw("an unreadable row of the same owner");
            } else {
                saw("an unreadable row of another owner");
                if matches!(row.get(TOMBSTONE_KEY), Some(ValueOrContainer::Value(at)) if !at.is_null()) {
                    saw("a deleted unreadable row of another owner");
                }
            }
        }
        Ok(())
    })
    .unwrap();
}

fn check_owners(device: &Device) {
    let doc = &device.doc;
    let ask = |column: &str, owner: &str| {
        doc.with_read(|d| rows_of_owner(d, &EntityName::new(TYPE), column, owner))
            .map_err(|e| format!("{e:#}"))
    };
    let stored = stored(doc);
    match (device.was_readable.replace(Some(stored.is_ok())), &stored) {
        (None, Err(_)) => saw("an unreadable row at the first question"),
        (Some(false), Err(_)) => saw("an unreadable row at the next question"),
        (Some(true), Err(_)) => saw("a row unreadable after the index was built"),
        (Some(false), Ok(_)) => {
            saw("every row readable again");
            if device.restarted_unreadable {
                saw("every row readable again after such a restart");
            }
        }
        (None | Some(true), Ok(_)) => {}
    }
    let stored = match stored {
        Ok(stored) => stored,
        Err(unreadable) => {
            for owner in 0..OWNERS {
                device.replace(owner, &BTreeSet::new());
                device.replace(owner, &(0..IDS).collect());
            }
            let read = rows_read();
            for owner in (0..OWNERS).map(owner_of) {
                let what = format!("the question for the rows of {owner}");
                assert_refused(&what, ask("recipe_id", &owner), &unreadable);
            }
            assert_eq!(rows_read(), read, "a refusal reads no row again");
            return;
        }
    };
    let rows_of = |column: &str, owner: &str| ask(column, owner).unwrap();
    for owner in (0..OWNERS).map(owner_of) {
        let walked: BTreeSet<String> = (0..IDS)
            .filter(|n| live_owner(&stored[n]).as_ref() == Some(&owner))
            .map(key_of)
            .collect();
        assert_eq!(rows_of("recipe_id", &owner), walked, "the rows of {owner}");
    }
    // A second column beside the first one.
    for n in 0..IDS {
        let live = stored[&n].as_ref().is_some_and(|s| s.live);
        let walked: BTreeSet<String> = live.then(|| key_of(n)).into_iter().collect();
        let id = format!("{TYPE}:{}", key_of(n));
        assert_eq!(rows_of("id", &id), walked, "the row with the id {id}");
    }
}

fn same(a: &Option<StoredEntity>, b: &Option<StoredEntity>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.live == b.live && a.fields == b.fields,
        _ => false,
    }
}

fn ids() -> impl Strategy<Value = BTreeSet<usize>> {
    prop::collection::btree_set(0..IDS, 0..=IDS)
}

/// What a row holds that this version cannot read.
#[derive(Clone, Debug)]
enum Damage {
    /// A text in place of the row.
    Row,
    /// A list in the column with the owner.
    Owner,
    /// A list in another column.
    Name,
    /// A text that is no JSON, in the bag of the further properties.
    Property,
}

fn damage() -> impl Strategy<Value = Damage> {
    prop_oneof![
        Just(Damage::Row),
        Just(Damage::Owner),
        Just(Damage::Name),
        Just(Damage::Property),
    ]
}

const BAD_PROPERTY: &str = "from_a_later_version";

/// Gives the row this damage in place of the one that it has.
fn put_damage(store: &LoroMap, key: &str, damage: &Damage) -> anyhow::Result<()> {
    repair(store, key)?;
    let list = || LoroValue::from(vec![LoroValue::from(1)]);
    match damage {
        Damage::Row => store.insert(key, "no row")?,
        Damage::Owner => ensure_map(store, key)?.insert("recipe_id", list())?,
        Damage::Name => ensure_map(store, key)?.insert("name", list())?,
        Damage::Property => {
            let bag = ensure_map(&ensure_map(store, key)?, WriteSchema::OVERFLOW_COLUMN)?;
            bag.insert(BAD_PROPERTY, "no JSON")?;
        }
    }
    Ok(())
}

/// Takes the damage of the row away and leaves what else it holds.
fn repair(store: &LoroMap, key: &str) -> anyhow::Result<()> {
    let row = match store.get(key) {
        None => return Ok(()),
        Some(ValueOrContainer::Container(loro::Container::Map(row))) => row,
        Some(_) => return Ok(store.delete(key)?),
    };
    for column in ["recipe_id", "name"] {
        if let Some(ValueOrContainer::Value(LoroValue::List(_))) = row.get(column) {
            row.delete(column)?;
        }
    }
    if let Some(ValueOrContainer::Container(loro::Container::Map(bag))) =
        row.get(WriteSchema::OVERFLOW_COLUMN)
    {
        bag.delete(BAD_PROPERTY)?;
    }
    Ok(())
}

/// What one device does to its rows.
#[derive(Clone, Debug)]
enum Edit {
    Replace {
        owner: usize,
        ids: BTreeSet<usize>,
    },
    Create {
        id: usize,
        owner: usize,
    },
    /// `None` leaves the row without an owner.
    Reown {
        id: usize,
        owner: Option<usize>,
    },
    Delete {
        id: usize,
    },
    Purge {
        id: usize,
    },
    Undo,
    Revert {
        to: Index,
    },
    Damage {
        id: usize,
        damage: Damage,
        deleted: bool,
    },
    /// Every row can be read again.
    Repair,
}

#[derive(Clone, Debug)]
enum Step {
    Mine(Edit),
    Peers(Edit),
    /// Each device takes in what the other did.
    Sync,
    /// The peer writes a list under the name of the type root.
    ListRoot,
    /// Open the document again from its snapshot.
    Load,
    /// Take the rows over into the peer's document, which was asked before.
    Join,
}

fn edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        4 => (0..OWNERS, ids()).prop_map(|(owner, ids)| Edit::Replace { owner, ids }),
        2 => (0..IDS, 0..OWNERS).prop_map(|(id, owner)| Edit::Create { id, owner }),
        2 => (0..IDS, prop::option::weighted(0.8, 0..OWNERS))
            .prop_map(|(id, owner)| Edit::Reown { id, owner }),
        1 => (0..IDS).prop_map(|id| Edit::Delete { id }),
        1 => (0..IDS).prop_map(|id| Edit::Purge { id }),
        2 => Just(Edit::Undo),
        1 => any::<Index>().prop_map(|to| Edit::Revert { to }),
        1 => (0..IDS, damage(), any::<bool>())
            .prop_map(|(id, damage, deleted)| Edit::Damage { id, damage, deleted }),
        3 => Just(Edit::Repair),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        8 => edit().prop_map(Step::Mine),
        3 => edit().prop_map(Step::Peers),
        3 => Just(Step::Sync),
        1 => Just(Step::ListRoot),
        2 => Just(Step::Load),
        1 => Just(Step::Join),
    ]
}

struct Device {
    doc: Arc<LoroDocument>,
    ops: Arc<dyn OperationProvider>,
    undo: UndoManager,
    versions: Vec<Frontiers>,
    /// Whether every row was readable at the last question, if there was one.
    was_readable: Cell<Option<bool>>,
    restarted_unreadable: bool,
}

impl Device {
    /// A device whose document starts from `snapshot`.
    fn new(peer: u64, snapshot: Option<&[u8]>) -> Self {
        let doc = Arc::new(LoroDocument::new_with_peer_id("global".into(), Some(peer)).unwrap());
        if let Some(snapshot) = snapshot {
            doc.apply_update(snapshot).unwrap();
        }
        let ops = LoroTypeWriteAuthority::new(doc.clone(), None)
            .for_type(&type_def())
            .unwrap();
        let undo = doc.with_read(|d| Ok(UndoManager::new(d))).unwrap();
        Self {
            doc,
            ops,
            undo,
            versions: Vec::new(),
            was_readable: Cell::new(None),
            restarted_unreadable: false,
        }
    }

    fn value(&self) -> LoroValue {
        self.doc.with_read(|d| Ok(d.get_deep_value())).unwrap()
    }

    fn import_from(&self, other: &Device) {
        let since = self.doc.with_read(|d| Ok(d.oplog_vv())).unwrap();
        let update = other
            .doc
            .with_read(|d| Ok(d.export(ExportMode::updates(&since))?))
            .unwrap();
        self.doc.apply_update(&update).unwrap();
    }

    /// Writes to the rows beside the operations, as another version may do.
    fn write_raw(&self, write: impl FnOnce(&LoroMap) -> anyhow::Result<()>) {
        let root = entity_root_name(&EntityName::new(TYPE));
        self.doc
            .with_write(WriteOrigin::BlockOps, |txn| {
                write(&txn.get_map(root.as_str()))
            })
            .unwrap();
    }

    /// Runs one operation. A refused one writes nothing.
    fn execute(&self, op: &str, params: StorageEntity) -> Result<(), String> {
        let before = self.value();
        let result = futures::executor::block_on(self.ops.execute_operation(
            &EntityName::new(TYPE),
            op,
            params,
        ));
        if result.is_err() {
            assert_eq!(before, self.value(), "a refused {op} writes nothing");
        }
        result.map(drop).map_err(|e| e.to_string())
    }

    fn apply(&mut self, edit: &Edit) {
        match edit {
            Edit::Replace { owner, ids } => self.replace(*owner, ids),
            Edit::Create { id, owner } => {
                let _ = self.execute("create", row(*id, Some(*owner)));
            }
            Edit::Reown { id, owner } => {
                let _ = self.execute("update", row(*id, *owner));
            }
            Edit::Delete { id } => {
                let _ = self.execute("delete", id_param(*id));
            }
            Edit::Purge { id } => {
                let _ = self.execute("purge", id_param(*id));
            }
            Edit::Undo => {
                let undo = &mut self.undo;
                self.doc
                    .with_write(WriteOrigin::BatchRollback, |txn| {
                        txn.arm_origin();
                        undo.undo()?;
                        Ok(())
                    })
                    .unwrap();
            }
            Edit::Revert { to } => {
                if !self.versions.is_empty() {
                    let version = to.get(&self.versions).clone();
                    self.doc
                        .with_write(WriteOrigin::BatchRollback, |txn| {
                            Ok(txn.revert_to(&version)?)
                        })
                        .unwrap();
                }
            }
            Edit::Damage {
                id,
                damage,
                deleted,
            } => self.write_raw(|store| {
                let key = key_of(*id);
                put_damage(store, &key, damage)?;
                if *deleted && !matches!(damage, Damage::Row) {
                    ensure_map(store, &key)?.insert(TOMBSTONE_KEY, "2027-01-01T00:00:00Z")?;
                }
                Ok(())
            }),
            Edit::Repair => {
                self.write_raw(|store| (0..IDS).try_for_each(|n| repair(store, &key_of(n))));
            }
        }
        let now = self.doc.with_read(|d| Ok(d.state_frontiers())).unwrap();
        self.versions.push(now);
    }

    fn replace(&self, owner: usize, named: &BTreeSet<usize>) {
        let replace = || self.execute(ScopeReplacement::OP, scope(owner, named));
        let before = match stored(&self.doc) {
            Ok(before) => before,
            Err(unreadable) => {
                saw_replacement(&self.doc, &owner_of(owner), named);
                assert_refused("the scope replacement", replace(), &unreadable);
                return;
            }
        };
        let me = owner_of(owner);
        let refused = named.iter().any(|n| {
            before[n].as_ref().is_some_and(|s| s.live)
                && live_owner(&before[n]).as_ref() != Some(&me)
        });
        let answer = replace();
        assert_eq!(
            answer.is_err(),
            refused,
            "only a row that the scope does not hold is refused: {answer:?}"
        );
        if refused {
            return;
        }
        let after = stored(&self.doc).expect("the operation leaves rows that can be read");
        for n in 0..IDS {
            if named.contains(&n) {
                assert_eq!(
                    live_owner(&after[&n]),
                    Some(me.clone()),
                    "named key x{n} is live in the scope"
                );
            } else if live_owner(&before[&n]).as_ref() == Some(&me) {
                assert!(
                    after[&n].as_ref().is_some_and(|s| !s.live),
                    "unnamed live key x{n} of the scope is tombstoned"
                );
            } else {
                assert!(
                    same(&before[&n], &after[&n]),
                    "key x{n} outside the scope is untouched"
                );
            }
        }
    }
}

fn id_param(id: usize) -> StorageEntity {
    StorageEntity::from([("id".into(), Value::String(format!("{TYPE}:{}", key_of(id))))])
}

fn row(id: usize, owner: Option<usize>) -> StorageEntity {
    let owner = owner.map_or(Value::Null, |o| Value::String(owner_of(o)));
    let mut row = id_param(id);
    row.insert("recipe_id".into(), owner);
    row
}

fn run(steps: &[Step]) {
    let mut peers = 0;
    let mut open = |snapshot: Option<&[u8]>| {
        peers += 1;
        Device::new(peers, snapshot)
    };
    let mut mine = open(None);
    let mut peer = open(None);
    for step in steps {
        match step {
            Step::Mine(edit) => mine.apply(edit),
            Step::Peers(edit) => peer.apply(edit),
            Step::Sync => {
                mine.import_from(&peer);
                peer.import_from(&mine);
            }
            Step::ListRoot => peer
                .doc
                .with_write(WriteOrigin::BlockOps, |txn| {
                    let root = entity_root_name(&EntityName::new(TYPE));
                    Ok(txn.get_list(root.as_str()).insert(0, "x")?)
                })
                .unwrap(),
            Step::Load => {
                mine = open(Some(&mine.doc.export_snapshot().unwrap()));
                mine.restarted_unreadable = stored(&mine.doc).is_err();
                if mine.restarted_unreadable {
                    saw("a restart with an unreadable row");
                }
            }
            Step::Join => {
                let joined = open(Some(&peer.doc.export_snapshot().unwrap()));
                joined.replace(0, &BTreeSet::new());
                let unreadable = [stored(&mine.doc).err(), stored(&joined.doc).err()];
                match take_over_typed(&mine.doc, &joined.doc) {
                    Ok(_) => mine = joined,
                    Err(refusal) => {
                        let reasons: Unreadable =
                            unreadable.into_iter().flatten().flatten().collect();
                        assert_refused::<()>("the join", Err(format!("{refusal:#}")), &reasons);
                    }
                }
            }
        }
        check_owners(&mine);
        check_owners(&peer);
    }
}

#[test]
fn a_scope_replacement_has_the_per_entity_expected_effect() {
    let config = ProptestConfig {
        cases: 256,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    // Every situation is met before the drawn cases, too.
    for damage in [Damage::Name, Damage::Property, Damage::Owner, Damage::Row] {
        for deleted in [false, true] {
            run(&[
                mine(0, 1),
                Step::Mine(replaced(0, &[1])),
                Step::Mine(Edit::Damage {
                    id: 0,
                    damage: damage.clone(),
                    deleted,
                }),
                mine(2, 0),
                Step::Load,
                Step::Mine(Edit::Repair),
                Step::Mine(replaced(1, &[])),
            ]);
        }
    }
    let fixed = SEEN.take();
    TestRunner::new(config)
        .run(&prop::collection::vec(step(), 1..25), |steps| {
            run(&steps);
            Ok(())
        })
        .unwrap_or_else(|failure| panic!("{failure}"));
    let drawn = SEEN.take();
    for situation in SITUATIONS {
        assert!(
            fixed.contains_key(situation),
            "no fixed case meets {situation}"
        );
        let times = drawn.get(situation).copied().unwrap_or_default();
        println!("{times:5} x {situation}");
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn a_scope_replacement_reads_the_same_number_of_rows_in_a_larger_store(
        ids in ids(),
        again in ids(),
        sizes in (1usize..40, 1usize..40),
    ) {
        let cost = |others: usize| {
            let device = Device::new(1, None);
            for other in 0..others {
                device.execute("create", row(IDS + other, Some(OWNERS + other))).unwrap();
            }
            // The first question may read every row once.
            device.replace(1, &BTreeSet::new());
            let start = rows_read();
            device.execute(ScopeReplacement::OP, scope(0, &ids)).unwrap();
            device.execute(ScopeReplacement::OP, scope(0, &again)).unwrap();
            rows_read() - start
        };
        prop_assert_eq!(cost(sizes.0), cost(sizes.0 + sizes.1), "rows read beside {:?} others", sizes);
    }
}

fn mine(id: usize, owner: usize) -> Step {
    Step::Mine(Edit::Create { id, owner })
}

fn replaced(owner: usize, ids: &[usize]) -> Edit {
    Edit::Replace {
        owner,
        ids: ids.iter().copied().collect(),
    }
}

/// Each change reaches a document whose rows were asked for before.
#[test]
fn an_undone_row_and_a_joined_row_are_in_their_scope() {
    // The undo brings x0 back to its first owner.
    run(&[
        mine(0, 0),
        Step::Mine(replaced(1, &[1])),
        Step::Mine(Edit::Reown {
            id: 0,
            owner: Some(2),
        }),
        Step::Mine(replaced(2, &[0])),
        Step::Mine(Edit::Undo),
        Step::Mine(Edit::Undo),
        Step::Mine(replaced(0, &[])),
    ]);
    // The join adds x0 to a document that holds x1 and was asked.
    run(&[
        mine(0, 1),
        Step::Peers(replaced(1, &[1])),
        Step::Join,
        Step::Mine(replaced(1, &[])),
    ]);
}

/// Two fixed cases: a batch has uncommitted ops or has none.
#[test]
fn the_rows_of_an_owner_are_refused_while_ops_are_uncommitted() {
    let device = Device::new(1, None);
    device.replace(0, &BTreeSet::from([0]));
    device
        .doc
        .with_write(WriteOrigin::BlockOps, |txn| {
            let ask = || rows_of_owner(txn, &EntityName::new(TYPE), "recipe_id", &owner_of(0));
            assert_eq!(ask()?, BTreeSet::from([key_of(0)]));
            txn.get_map("other").insert("key", 1)?;
            let refused = ask().expect_err("the index has not heard the insert");
            assert!(
                refused.to_string().contains("open write batch"),
                "{refused}"
            );
            Ok(())
        })
        .unwrap();
}
