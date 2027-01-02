//! Two peers that hold the same operations show the same document state, also
//! when only one of them read or replaced a scope of a type that holds nothing.
//! A Loro root a peer only looks at has no operation to replicate, so it must
//! not appear in that peer's state alone.

use std::sync::Arc;

use holon_api::EntityName;
use holon_api::TypeDefinition;
use holon_api::Value;
use holon_core::TypeWriteAuthority;
use holon_core::storage::types::StorageEntity;
use holon_core::type_write_rule::ScopeReplacement;
use holon_loro::loro_document::LoroDocument;
use holon_loro::loro_entity_operations::LoroTypeWriteAuthority;
use holon_loro::loro_entity_operations::entity_root_name;
use holon_loro::loro_entity_operations::held_entities;
use holon_loro::loro_entity_operations::read_changed_rows;
use holon_loro::loro_entity_operations::take_over_typed;
use holon_loro::write_origin::WriteOrigin;
use loro::ExportMode;
use proptest::prelude::*;

const TYPES: [&str; 2] = ["cookware", "recipe_timer"];
const OWNERS: [&str; 2] = ["recipe:r0", "recipe:r1"];

fn type_def(name: &str) -> TypeDefinition {
    serde_json::from_value(serde_json::json!({
        "name": name,
        "primary_key": "id",
        "fields": [
            {"name": "id", "sql_type": "TEXT", "primary_key": true},
            {"name": "recipe_id", "sql_type": "TEXT"},
            {"name": "name", "sql_type": "TEXT", "nullable": true},
        ],
    }))
    .expect("the test type parses")
}

#[derive(Clone, Debug)]
enum Step {
    Replace {
        peer: usize,
        ty: usize,
        owner: usize,
        rows: u8,
    },
    Read {
        peer: usize,
        ty: usize,
    },
    ReadAll {
        peer: usize,
        ty: usize,
    },
    Sync,
    /// Every row of the type goes, so the root holds no key.
    PurgeAll {
        peer: usize,
        ty: usize,
    },
    /// A batch that writes rows and a declaration, is read, and is taken back.
    TakeBack {
        peer: usize,
        ty: usize,
        owner: usize,
        by_undo: bool,
    },
    Declare {
        peer: usize,
        ty: usize,
    },
    /// A root of another kind under the name of the type.
    Foreign {
        peer: usize,
        ty: usize,
    },
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        8 => (0..2usize, 0..2usize, 0..2usize, 0..3u8).prop_map(|(peer, ty, owner, rows)| {
            Step::Replace {
                peer,
                ty,
                owner,
                rows,
            }
        }),
        8 => (0..2usize, 0..2usize).prop_map(|(peer, ty)| Step::Read { peer, ty }),
        8 => (0..2usize, 0..2usize).prop_map(|(peer, ty)| Step::ReadAll { peer, ty }),
        8 => Just(Step::Sync),
        8 => (0..2usize, 0..2usize).prop_map(|(peer, ty)| Step::PurgeAll { peer, ty }),
        8 => (0..2usize, 0..2usize, 0..2usize, any::<bool>()).prop_map(
            |(peer, ty, owner, by_undo)| Step::TakeBack {
                peer,
                ty,
                owner,
                by_undo,
            }
        ),
        8 => (0..2usize, 0..2usize).prop_map(|(peer, ty)| Step::Declare { peer, ty }),
        2 => (0..2usize, 0..2usize).prop_map(|(peer, ty)| Step::Foreign { peer, ty }),
    ]
}

/// The id of a row of `ty`: entity references carry the entity's scheme.
fn row_id(ty: &str, owner: &str, n: u8) -> String {
    format!("{}:{owner}-{n}", EntityName::new(ty).as_str())
}

fn scope(ty: &str, owner: &str, rows: u8) -> StorageEntity {
    let rows = (0..rows)
        .map(|n| {
            StorageEntity::from([
                ("id".into(), Value::String(row_id(ty, owner, n))),
                ("recipe_id".into(), Value::String(owner.to_string())),
                ("name".into(), Value::Null),
            ])
        })
        .collect();
    ScopeReplacement::new("recipe_id".to_string(), owner.to_string(), rows)
        .expect("the scope holds its rows")
        .params()
}

/// Hands each peer the other's missing operations, as a transport does.
fn sync(a: &LoroDocument, b: &LoroDocument) {
    send(a, b);
    send(b, a);
}

fn send(from: &LoroDocument, to: &LoroDocument) {
    let known = to.with_read(|d| Ok(d.oplog_vv())).unwrap();
    let update = from
        .with_read(|d| Ok(d.export(ExportMode::updates(&known))?))
        .unwrap();
    to.apply_update(&update).unwrap();
}

fn state(doc: &LoroDocument) -> loro::LoroValue {
    doc.with_read(|d| Ok(d.get_deep_value())).unwrap()
}

async fn replace(doc: &Arc<LoroDocument>, ty: usize, owner: usize, rows: u8) {
    LoroTypeWriteAuthority::new(doc.clone(), None)
        .for_type(&type_def(TYPES[ty]))
        .unwrap()
        .execute_operation(
            &EntityName::new(TYPES[ty]),
            ScopeReplacement::OP,
            scope(TYPES[ty], OWNERS[owner], rows),
        )
        .await
        .unwrap();
}

/// What each reader of a typed root says about `doc`.
async fn answers(doc: &Arc<LoroDocument>) -> Vec<String> {
    let authority = LoroTypeWriteAuthority::new(doc.clone(), None);
    let mut said = Vec::new();
    let mut names = std::collections::BTreeSet::new();
    for ty in TYPES {
        let def = type_def(ty);
        let mut all: Vec<_> = (authority.read_all(&def).await.unwrap())
            .into_iter()
            .map(|row| {
                format!(
                    "{:?}",
                    row.into_iter()
                        .collect::<std::collections::BTreeMap<_, _>>()
                )
            })
            .collect();
        all.sort();
        said.push(format!("read_all {ty}: {all:?}"));
        for owner in OWNERS {
            for n in 0..3 {
                let id = row_id(ty, owner, n);
                let row = authority.read(&def, &id).await.unwrap();
                let row = row.map(|r| r.into_iter().collect::<std::collections::BTreeMap<_, _>>());
                said.push(format!("read {id}: {row:?}"));
                names.insert((
                    entity_root_name(&EntityName::new(ty)),
                    format!("{owner}-{n}"),
                ));
            }
        }
    }
    let (held, (changed, unreadable)) = doc
        .with_read(|d| Ok((held_entities(d), read_changed_rows(d, &names))))
        .unwrap();
    names.extend(held.iter().cloned());
    said.push(format!("held_entities: {held:?}"));
    let mut rows: Vec<String> = (changed.into_values().flatten())
        .map(|(uri, row)| {
            let row = row.map(|r| r.into_iter().collect::<std::collections::BTreeMap<_, _>>());
            format!("{uri}: {row:?}")
        })
        .collect();
    rows.sort();
    said.push(format!("read_changed_rows: {rows:?} {unreadable:?}"));
    let defs = authority.stored_definitions().await.unwrap();
    let names: Vec<&str> = defs.readable.iter().map(|d| d.name.as_str()).collect();
    said.push(format!(
        "stored_definitions: {names:?} {}",
        defs.unreadable.len()
    ));
    let empty = LoroDocument::new_with_peer_id("global".into(), Some(8)).unwrap();
    said.push(format!(
        "take_over_typed: {:?}",
        take_over_typed(doc, &empty).unwrap()
    ));
    said
}

/// The readers of `doc` answer as on a document that was never read before, and
/// leave its state as it was. Both peers are read here, so two peers with the
/// same wrong root would look equal at the end.
async fn check(doc: &Arc<LoroDocument>, after: &Step, foreign: bool) {
    let fresh = Arc::new(LoroDocument::new_with_peer_id("global".into(), Some(9)).unwrap());
    let all = doc
        .with_read(|d| Ok(d.export(ExportMode::all_updates())?))
        .unwrap();
    fresh.apply_update(&all).unwrap();
    let before = state(doc);
    let (now, first) = (answers(doc).await, answers(&fresh).await);
    if !foreign {
        assert_eq!(
            before,
            state(doc),
            "the readers registered a root, after {after:?}"
        );
    }
    for (now, first) in now.iter().zip(&first) {
        assert_eq!(
            now, first,
            "another answer than at the first read, after {after:?}"
        );
    }
}

async fn run(script: &[Step]) {
    let peers: Vec<Arc<LoroDocument>> = (1..=2)
        .map(|p| Arc::new(LoroDocument::new_with_peer_id("global".into(), Some(p)).unwrap()))
        .collect();
    let authorities: Vec<LoroTypeWriteAuthority> = peers
        .iter()
        .map(|doc| LoroTypeWriteAuthority::new(doc.clone(), None))
        .collect();
    let mut foreign = false;
    for step in script {
        foreign |= matches!(step, Step::Foreign { .. });
        let before: Vec<_> = peers.iter().map(|doc| state(doc)).collect();
        match *step {
            Step::Replace {
                peer,
                ty,
                owner,
                rows,
            } => {
                let def = type_def(TYPES[ty]);
                authorities[peer]
                    .for_type(&def)
                    .unwrap()
                    .execute_operation(
                        &EntityName::new(TYPES[ty]),
                        ScopeReplacement::OP,
                        scope(TYPES[ty], OWNERS[owner], rows),
                    )
                    .await
                    .unwrap();
            }
            Step::Read { peer, ty } => {
                let def = type_def(TYPES[ty]);
                authorities[peer]
                    .read(&def, &row_id(TYPES[ty], OWNERS[0], 0))
                    .await
                    .unwrap();
            }
            Step::ReadAll { peer, ty } => {
                authorities[peer]
                    .read_all(&type_def(TYPES[ty]))
                    .await
                    .unwrap();
            }
            Step::Sync => sync(&peers[0], &peers[1]),
            Step::PurgeAll { peer, ty } => {
                let rows = authorities[peer].for_type(&type_def(TYPES[ty])).unwrap();
                for owner in OWNERS {
                    for n in 0..3 {
                        let id = Value::String(row_id(TYPES[ty], owner, n));
                        rows.execute_operation(
                            &EntityName::new(TYPES[ty]),
                            "purge",
                            StorageEntity::from([("id".into(), id)]),
                        )
                        .await
                        .unwrap();
                    }
                }
            }
            Step::TakeBack {
                peer,
                ty,
                owner,
                by_undo,
            } => {
                let doc = &peers[peer];
                let (before, mut manager) = doc
                    .with_write(WriteOrigin::BlockOps, |txn| {
                        Ok((txn.state_frontiers(), loro::UndoManager::new(txn)))
                    })
                    .unwrap();
                replace(doc, ty, owner, 2).await;
                authorities[peer]
                    .store_definition(&type_def(TYPES[ty]))
                    .await
                    .unwrap();
                answers(doc).await;
                doc.with_write(WriteOrigin::BlockOps, |txn| {
                    if by_undo {
                        while manager.undo()? {}
                    } else {
                        txn.revert_to(&before)?;
                    }
                    Ok(())
                })
                .unwrap();
            }
            Step::Declare { peer, ty } => authorities[peer]
                .store_definition(&type_def(TYPES[ty]))
                .await
                .unwrap(),
            Step::Foreign { peer, ty } => peers[peer]
                .with_write(WriteOrigin::BlockOps, |txn| {
                    let root = entity_root_name(&EntityName::new(TYPES[ty]));
                    txn.get_list(loro::ContainerID::new_root(
                        &root,
                        loro::ContainerType::List,
                    ))
                    .push(1)?;
                    Ok(())
                })
                .unwrap(),
        }
        if !foreign && matches!(step, Step::Read { .. } | Step::ReadAll { .. }) {
            let now: Vec<_> = peers.iter().map(|doc| state(doc)).collect();
            assert_eq!(before, now, "the step registered a root: {step:?}");
        }
        for doc in &peers {
            check(doc, step, foreign).await;
        }
    }
    sync(&peers[0], &peers[1]);
    assert_eq!(
        answers(&peers[0]).await,
        answers(&peers[1]).await,
        "two peers with the same operations answer differently after {script:?}"
    );
    // Of two roots under one name the value of a whole document shows one, and
    // which one depends on the order in which the document saw them.
    if foreign {
        return;
    }
    assert_eq!(
        state(&peers[0]),
        state(&peers[1]),
        "two peers with the same operations show different states after {script:?}"
    );
}

fn block_on(script: &[Step]) {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(run(script));
}

#[test]
fn an_empty_scope_replacement_on_one_peer_leaves_both_states_equal() {
    block_on(&[Step::Replace {
        peer: 0,
        ty: 0,
        owner: 0,
        rows: 0,
    }]);
}

#[test]
fn a_root_that_lost_its_last_row_reads_as_one_that_was_never_held() {
    for by_undo in [false, true] {
        let batch = Step::TakeBack {
            peer: 0,
            ty: 0,
            owner: 0,
            by_undo,
        };
        block_on(std::slice::from_ref(&batch));
        let rows = Step::Replace {
            peer: 0,
            ty: 0,
            owner: 0,
            rows: 2,
        };
        let purge = Step::PurgeAll { peer: 0, ty: 0 };
        let foreign = Step::Foreign { peer: 1, ty: 0 };
        block_on(&[rows, purge, foreign, Step::Sync, batch]);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn peers_with_the_same_operations_show_the_same_state(
        script in prop::collection::vec(step(), 1..12)
    ) {
        block_on(&script);
    }
}
