//! `owner -> keys of its live rows` for the typed rows of one doc, for each
//! owner column that was asked for.
//!
//! It holds names only: who asks reads the rows from the doc. Commits and
//! imports name the changed keys; the next question reads those rows again. The
//! index lives in the doc's registry entry beside its boundary lock, which each
//! question holds.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;

use holon_api::EntityName;
use loro::LoroDoc;
use loro::LoroMap;

use crate::loro_entity_operations::StoredEntity;
use crate::loro_entity_operations::changed_entities;
use crate::loro_entity_operations::entity_root_name;
use crate::loro_entity_operations::held_root;
use crate::loro_entity_operations::read_entity_in;

pub(crate) type Owners = Arc<Mutex<OwnerIndex>>;

#[derive(Default)]
pub(crate) struct OwnerIndex {
    roots: HashMap<String, TypeRows>,
    /// Type root -> keys to read again, for the roots of `roots` only. The
    /// callback takes no other lock: it runs on the committing thread.
    changed: Arc<Mutex<HashMap<String, HashSet<String>>>>,
    subscription: Option<loro::Subscription>,
}

/// The rows of one type root.
#[derive(Default)]
struct TypeRows {
    by_column: HashMap<String, Rows>,
    /// Key -> why its row cannot be read. Such a row may belong to any owner,
    /// so no owner has an answer while the store holds one.
    unreadable: BTreeMap<String, String>,
}

/// The live rows whose owner column holds a text.
#[derive(Default)]
struct Rows {
    by_owner: HashMap<String, BTreeSet<String>>,
    by_key: HashMap<String, String>,
}

impl Rows {
    fn put(&mut self, key: &str, owner: Option<String>) {
        if let Some(old) = self.by_key.remove(key) {
            let keys = self
                .by_owner
                .get_mut(&old)
                .expect("by_key and by_owner name the same rows");
            keys.remove(key);
            if keys.is_empty() {
                self.by_owner.remove(&old);
            }
        }
        if let Some(owner) = owner {
            self.by_owner
                .entry(owner.clone())
                .or_default()
                .insert(key.to_string());
            self.by_key.insert(key.to_string(), owner);
        }
    }
}

/// The keys of the live rows of `entity` whose `column` holds the text `owner`.
/// Refuses while the doc has uncommitted ops: the index has not heard them.
/// Refuses while any row of `entity` cannot be read: its owner is not known.
pub fn rows_of_owner(
    doc: &LoroDoc,
    entity: &EntityName,
    column: &str,
    owner: &str,
) -> anyhow::Result<BTreeSet<String>> {
    anyhow::ensure!(
        doc.get_pending_txn_len() == 0,
        "the rows of {entity} with {column} = {owner:?} are asked inside an open write batch"
    );
    let owners = crate::doc_lock::indexes_of(doc)
        .expect("the rows of an owner on a LoroDoc no LoroDocument wraps: wrap it first")
        .owners;
    let Some(store) = held_root(doc, &entity_root_name(entity)) else {
        return Ok(BTreeSet::new());
    };
    let mut owners = owners.lock().unwrap();
    Ok(owners
        .rows(doc, &store, entity, column)?
        .by_owner
        .get(owner)
        .cloned()
        .unwrap_or_default())
}

impl OwnerIndex {
    fn rows(
        &mut self,
        doc: &LoroDoc,
        store: &LoroMap,
        entity: &EntityName,
        column: &str,
    ) -> anyhow::Result<&Rows> {
        let changed = &self.changed;
        self.subscription.get_or_insert_with(|| {
            let changed = changed.clone();
            doc.subscribe_root(Arc::new(move |event| {
                let mut changed = changed.lock().unwrap();
                for (root, key) in changed_entities(&event) {
                    if let Some(keys) = changed.get_mut(&root) {
                        keys.insert(key);
                    }
                }
            }))
        });
        let root = entity_root_name(entity);
        let changed = std::mem::take(
            self.changed
                .lock()
                .unwrap()
                .entry(root.clone())
                .or_default(),
        );
        let TypeRows {
            by_column,
            unreadable,
        } = self.roots.entry(root.clone()).or_default();
        // The keys of `changed` are taken: an error here would lose the rest.
        let mut read = |key: &str| match read_entity_in(store, &root, entity, key) {
            Ok(row) => {
                unreadable.remove(key);
                row.filter(|row| row.live)
            }
            Err(reason) => {
                unreadable.insert(key.to_string(), format!("{reason:#}"));
                None
            }
        };
        for key in changed {
            let row = read(&key);
            for (column, rows) in by_column.iter_mut() {
                rows.put(&key, owner_in(&row, column));
            }
        }
        let rows = by_column.entry(column.to_string()).or_insert_with(|| {
            let keys: Vec<String> = store.keys().map(|key| key.to_string()).collect();
            let mut rows = Rows::default();
            for key in keys {
                rows.put(&key, owner_in(&read(&key), column));
            }
            rows
        });
        match unreadable.values().next() {
            Some(reason) => anyhow::bail!("{reason}"),
            None => Ok(rows),
        }
    }
}

fn owner_in(row: &Option<StoredEntity>, column: &str) -> Option<String> {
    row.as_ref()?
        .fields
        .get(column)?
        .as_string()
        .map(str::to_string)
}
