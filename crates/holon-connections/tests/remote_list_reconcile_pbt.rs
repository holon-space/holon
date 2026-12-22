//! The generic remote-list reconciler, over BOTH identity shapes a sidecar can
//! declare: a peer that issues row ids (`key: .id`) and one where identity is
//! content (`key: "[.name, .cat]"`).
//!
//! Running one property body against two connections is the point. What the
//! reconciler may know about a list is exactly what its sidecar declares, so a
//! property that holds for one key shape and not the other would mean identity
//! had leaked into the Rust.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use holon_api::Value;
use holon_api::entity::TypeDefinition;
use holon_connections::CompiledListSync;
use holon_connections::ListSnapshot;
use holon_connections::ListSyncSpec;
use holon_connections::LocalIntent;
use holon_connections::LocalRow;
use holon_connections::PushIntent;
use holon_connections::ReconcileOutcome;
use holon_connections::RemoteListReconciler;
use holon_connections_testing::apply_local_intents;
use holon_core::file_format::TypedRowSet;
use proptest::prelude::*;

const FETCHED_AT: &str = "2026-09-14T12:00:00+00:00";
const FRESH_TOMBSTONE: &str = "2026-09-13T12:00:00+00:00";
const EXPIRED_TOMBSTONE: &str = "2026-08-01T12:00:00+00:00";

// ---------------------------------------------------------------------------
// The two connections, declared exactly as a sidecar declares them.
// ---------------------------------------------------------------------------

const SHOPPING_TYPE: &str = r#"
name: shopping_item
default_lifetime: persistent
primary_key: id
fields:
  - { name: id, sql_type: TEXT, primary_key: true }
  - { name: name, sql_type: TEXT }
  - { name: cat, sql_type: TEXT }
  - { name: count, sql_type: TEXT, nullable: true }
  - { name: checked, sql_type: INTEGER }
  - { name: deleted_at, sql_type: TEXT, nullable: true }
  - { name: last_seen_remote, sql_type: TEXT, nullable: true }
  - { name: remote_base, sql_type: TEXT, nullable: true }
soft_delete:
  tombstone_field: deleted_at
  retention_days: 7
"#;

const SHOPPING_LIST_SYNC: &str = r#"
entity: shopping_item
pull_tool: pull_list
commit_tool: commit
list_row_type: shopping_list
version_column: version
key: "[.name, .cat]"
display_name: '.name + " in " + .cat'
watermark_column: last_seen_remote
base_column: remote_base
batch_row_type: shopping_commit
command_row_type: shopping_command
merge_columns: [count]
latch_columns: [checked]
"#;

/// A second system, reached through the same reconciler by declaring its own
/// block. Todoist-shaped: the peer issues the row id, so identity is `.id` and
/// no content pair is involved.
const TASK_TYPE: &str = r#"
name: todo_task
default_lifetime: persistent
primary_key: id
fields:
  - { name: id, sql_type: TEXT, primary_key: true }
  - { name: content, sql_type: TEXT }
  - { name: day_order, sql_type: REAL, nullable: true }
  - { name: checked, sql_type: INTEGER }
  - { name: removed_at, sql_type: TEXT, nullable: true }
  - { name: synced_at, sql_type: TEXT, nullable: true }
  - { name: merge_base, sql_type: TEXT, nullable: true }
soft_delete:
  tombstone_field: removed_at
  retention_days: 3
"#;

const TASK_LIST_SYNC: &str = r#"
entity: todo_task
pull_tool: list_tasks
commit_tool: sync_commands
list_row_type: todo_cursor
version_column: sync_token
key: .id
display_name: .content
watermark_column: synced_at
base_column: merge_base
batch_row_type: todo_batch
command_row_type: todo_command
merge_columns: [day_order]
latch_columns: [checked]
"#;

/// One connection under test, plus the vocabulary the fixtures need to build a
/// row for it. Nothing below this struct knows which peer it is driving.
struct Conn {
    label: &'static str,
    compiled: Arc<CompiledListSync>,
    /// The local primary key of the identity `n`. Derived from content for the
    /// content-keyed peer, minted by the peer for the id-keyed one — which is
    /// the whole difference between them.
    row_id: fn(u8) -> String,
    /// The identity-bearing columns of `n`, as both legs spell them.
    identity: fn(u8) -> Vec<(&'static str, Value)>,
    /// How a disclosure names `n` to a person.
    display_name: fn(u8) -> String,
    merge_column: &'static str,
    /// Merge value `v` as the mirror column reads it back.
    local_merge: fn(i64) -> Value,
    /// Merge value `v` as the peer's JSON carries it.
    remote_merge: fn(i64) -> Value,
    tombstone_column: &'static str,
    /// The fetch time less the type's `retention_days`.
    oldest_live_tombstone: &'static str,
    watermark_column: &'static str,
}

/// Shopping amounts are free text, compared as the peer's own spelling.
const AMOUNTS: [&str; 4] = ["1", "2kg", "0,5 l", "4 Zehen"];

fn amount(v: i64) -> Value {
    Value::String(AMOUNTS[v as usize].into())
}

fn compile(connection: &str, type_yaml: &str, spec_yaml: &str) -> Arc<CompiledListSync> {
    let declared: TypeDefinition = serde_yaml::from_str(type_yaml).expect("the declared type");
    let spec: ListSyncSpec = serde_yaml::from_str(spec_yaml).expect("the list_sync block");
    CompiledListSync::compile(connection, spec, &declared).expect("the connection compiles")
}

fn shopping() -> Conn {
    Conn {
        label: "shopping (content key)",
        compiled: compile("shopping", SHOPPING_TYPE, SHOPPING_LIST_SYNC),
        row_id: |n| format!("shopping-item:staples:item{n}"),
        identity: |n| {
            vec![
                ("name", Value::String(format!("item{n}"))),
                ("cat", Value::String("staples".into())),
            ]
        },
        display_name: |n| format!("item{n} in staples"),
        merge_column: "count",
        local_merge: amount,
        remote_merge: amount,
        tombstone_column: "deleted_at",
        oldest_live_tombstone: "2026-09-07T12:00:00+00:00",
        watermark_column: "last_seen_remote",
    }
}

fn tasks() -> Conn {
    Conn {
        label: "tasks (server id key)",
        compiled: compile("tasks", TASK_TYPE, TASK_LIST_SYNC),
        row_id: |n| format!("todo-task:{n}"),
        identity: |n| vec![("content", Value::String(format!("task {n}")))],
        display_name: |n| format!("task {n}"),
        merge_column: "day_order",
        // A REAL column reads the peer's whole number back as a float; the
        // merge comparison has to see through that difference.
        local_merge: |v| Value::Float(v as f64),
        remote_merge: Value::Integer,
        tombstone_column: "removed_at",
        oldest_live_tombstone: "2026-09-11T12:00:00+00:00",
        watermark_column: "synced_at",
    }
}

fn connections() -> Vec<Conn> {
    vec![shopping(), tasks()]
}

// ---------------------------------------------------------------------------
// Scenario: where each identity lives, and what each side says about it.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tombstone {
    None,
    Fresh,
    /// Exactly as old as the type's retention window.
    OldestLive,
    Expired,
}

#[derive(Debug, Clone, Copy)]
enum Placement {
    /// Only the peer has it.
    RemoteOnly,
    /// Only we have it. `ever_seen` is the watermark: without one the peer has
    /// never carried the row, so its absence says nothing about it.
    LocalOnly { ever_seen: bool, tomb: Tombstone },
    Both {
        tomb: Tombstone,
        local_count: i64,
        remote_count: i64,
        local_checked: bool,
        remote_checked: bool,
    },
}

#[derive(Debug, Clone)]
struct Scenario(Vec<Placement>);

fn placement() -> impl Strategy<Value = Placement> {
    let tomb = prop_oneof![
        6 => Just(Tombstone::None),
        2 => Just(Tombstone::Fresh),
        1 => Just(Tombstone::OldestLive),
        1 => Just(Tombstone::Expired),
    ];
    prop_oneof![
        2 => Just(Placement::RemoteOnly),
        2 => (any::<bool>(), tomb.clone())
            .prop_map(|(ever_seen, tomb)| Placement::LocalOnly { ever_seen, tomb }),
        5 => (tomb, 0i64..4, 0i64..4, any::<bool>(), any::<bool>()).prop_map(
            |(tomb, local_count, remote_count, local_checked, remote_checked)| Placement::Both {
                tomb,
                local_count,
                remote_count,
                local_checked,
                remote_checked,
            }
        ),
    ]
}

fn scenario() -> impl Strategy<Value = Scenario> {
    prop::collection::vec(placement(), 0..8).prop_map(Scenario)
}

fn tombstone_value(conn: &Conn, tomb: Tombstone) -> Value {
    match tomb {
        Tombstone::None => Value::Null,
        Tombstone::Fresh => Value::String(FRESH_TOMBSTONE.into()),
        Tombstone::OldestLive => Value::String(conn.oldest_live_tombstone.into()),
        Tombstone::Expired => Value::String(EXPIRED_TOMBSTONE.into()),
    }
}

/// The local mirror row for identity `n`.
fn local_row(
    conn: &Conn,
    n: u8,
    count: i64,
    checked: bool,
    tomb: Tombstone,
    seen: bool,
) -> LocalRow {
    let mut columns: BTreeMap<String, Value> = BTreeMap::new();
    columns.insert("id".into(), Value::String((conn.row_id)(n)));
    for (column, value) in (conn.identity)(n) {
        columns.insert(column.into(), value);
    }
    columns.insert(conn.merge_column.into(), (conn.local_merge)(count));
    columns.insert("checked".into(), Value::Integer(i64::from(checked)));
    columns.insert(conn.tombstone_column.into(), tombstone_value(conn, tomb));
    columns.insert(
        conn.watermark_column.into(),
        if seen {
            Value::String("2026-09-13T00:00:00+00:00".into())
        } else {
            Value::Null
        },
    );
    LocalRow {
        id: (conn.row_id)(n),
        columns,
    }
}

/// The peer's row for identity `n`, as the connection's `response` mapping
/// produced it: the peer's columns under the declared type's names.
fn remote_row(conn: &Conn, n: u8, count: i64, checked: bool) -> holon_api::entity::StorageEntity {
    let mut row: holon_api::entity::StorageEntity = Default::default();
    row.insert("id".into(), Value::String((conn.row_id)(n)));
    for (column, value) in (conn.identity)(n) {
        row.insert(column.into(), value);
    }
    row.insert(conn.merge_column.into(), (conn.remote_merge)(count));
    row.insert("checked".into(), Value::Integer(i64::from(checked)));
    row
}

/// The mapped stream of one pull: the version envelope and the list's rows.
fn row_sets(
    conn: &Conn,
    remote: Vec<holon_api::entity::StorageEntity>,
    version: i64,
) -> Vec<TypedRowSet> {
    let spec = conn.compiled.spec();
    let mut cursor: holon_api::entity::StorageEntity = Default::default();
    cursor.insert("id".into(), Value::String("cursor".into()));
    cursor.insert(spec.version_column.as_str().into(), Value::Integer(version));
    vec![
        TypedRowSet {
            type_name: spec.list_row_type.clone(),
            owner_column: "id".into(),
            owner_value: "cursor".into(),
            rows: vec![cursor],
        },
        TypedRowSet {
            type_name: spec.entity.clone(),
            owner_column: "id".into(),
            owner_value: "list".into(),
            rows: remote,
        },
    ]
}

fn snapshot_of(
    conn: &Conn,
    remote: Vec<holon_api::entity::StorageEntity>,
    version: i64,
) -> ListSnapshot {
    ListSnapshot::from_rows(&conn.compiled, &row_sets(conn, remote, version), FETCHED_AT)
        .expect("the snapshot maps in full")
}

/// Merge value `v` as the peer's JSON carries it, for a recorded base.
fn served_json(conn: &Conn, v: i64) -> serde_json::Value {
    match (conn.remote_merge)(v) {
        Value::String(text) => serde_json::Value::String(text),
        Value::Integer(number) => serde_json::Value::from(number),
        other => panic!("no JSON spelling for the merge value {other:?}"),
    }
}

/// The scenario as the raw rows of both sides, every timestamp as text and
/// every flag as an integer.
fn rows_of(
    conn: &Conn,
    scenario: &Scenario,
) -> (Vec<LocalRow>, Vec<holon_api::entity::StorageEntity>) {
    let mut local = Vec::new();
    let mut remote = Vec::new();
    for (index, placement) in scenario.0.iter().enumerate() {
        let n = index as u8;
        match *placement {
            Placement::RemoteOnly => remote.push(remote_row(conn, n, 1, false)),
            Placement::LocalOnly { ever_seen, tomb } => {
                local.push(local_row(conn, n, 1, false, tomb, ever_seen));
            }
            Placement::Both {
                tomb,
                local_count,
                remote_count,
                local_checked,
                remote_checked,
            } => {
                local.push(local_row(conn, n, local_count, local_checked, tomb, true));
                remote.push(remote_row(conn, n, remote_count, remote_checked));
            }
        }
    }
    (local, remote)
}

/// The scenario as the two sides the reconciler reads.
fn sides(conn: &Conn, scenario: &Scenario) -> (Vec<LocalRow>, ListSnapshot) {
    let (local, remote) = rows_of(conn, scenario);
    (local, snapshot_of(conn, remote, 7))
}

fn ids_of<'a>(intents: impl Iterator<Item = &'a LocalIntent>) -> BTreeSet<String> {
    intents
        .map(|intent| match intent {
            LocalIntent::Insert { id, .. }
            | LocalIntent::SetColumn { id, .. }
            | LocalIntent::TouchWatermark { id, .. }
            | LocalIntent::Delete { id }
            | LocalIntent::ReapTombstone { id } => id.clone(),
        })
        .collect()
}

fn deleted_ids(outcome: &ReconcileOutcome) -> BTreeSet<String> {
    ids_of(
        outcome
            .local
            .iter()
            .filter(|intent| matches!(intent, LocalIntent::Delete { .. })),
    )
}

// ---------------------------------------------------------------------------
// Properties. Each runs over EVERY connection.
// ---------------------------------------------------------------------------

/// Prints the case before it runs and its failure before proptest shrinks it,
/// so a red is told apart from a run that hangs.
fn reported(
    case: &str,
    check: impl FnOnce() -> Result<(), TestCaseError>,
) -> Result<(), TestCaseError> {
    eprintln!("case: {case}");
    let outcome = check();
    if let Err(e) = &outcome {
        eprintln!("RED: {e}");
    }
    outcome
}

fn check_a_round_converges(scenario: &Scenario) -> Result<(), TestCaseError> {
    for conn in connections() {
        let (local, snapshot) = sides(&conn, scenario);
        let reconciler = RemoteListReconciler::new(conn.compiled.clone());
        let first = reconciler
            .reconcile(&local, &snapshot)
            .expect("first round");
        let settled = apply_local_intents(&conn.compiled, &local, &first.local)
            .expect("the first round's writes land");
        let second = reconciler
            .reconcile(&settled, &snapshot)
            .expect("second round");

        let unsettled: Vec<_> = second
            .local
            .iter()
            .filter(|intent| !matches!(intent, LocalIntent::TouchWatermark { .. }))
            .collect();
        prop_assert!(
            unsettled.is_empty(),
            "{}: a settled mirror still decides {unsettled:?}",
            conn.label
        );
        // Pushes DO survive: a tombstone the peer has not accepted yet is
        // still outstanding after a local write, and the round commits it.
        // What must not survive is a push the first round already resolved
        // by writing locally.
        prop_assert!(
            second.push.len() <= first.push.len(),
            "{}: the second round pushes MORE than the first",
            conn.label
        );
    }
    Ok(())
}

fn written(
    conn: &Conn,
    local: &[LocalRow],
    intents: &[LocalIntent],
) -> Result<Vec<LocalRow>, TestCaseError> {
    apply_local_intents(&conn.compiled, local, intents)
        .map_err(|e| TestCaseError::fail(format!("{}: the round's writes: {e:#}", conn.label)))
}

/// The one mirror row that carries the identity `n`, whatever its id is.
fn only_row_of<'a>(
    conn: &Conn,
    rows: &'a [LocalRow],
    n: u8,
) -> Result<&'a LocalRow, TestCaseError> {
    let held: Vec<&LocalRow> = rows
        .iter()
        .filter(|row| {
            (conn.identity)(n)
                .iter()
                .all(|(column, value)| row.columns.get(*column) == Some(value))
        })
        .collect();
    match held.as_slice() {
        [row] => Ok(row),
        other => Err(TestCaseError::fail(format!(
            "{}: identity {n} must have one row, got {other:?}",
            conn.label
        ))),
    }
}

/// What a round does to every tombstone of the scenario. `own_ids` gives the
/// mirror rows ids the peer does not use, where the key does not read the id.
fn check_what_becomes_of_a_deletion(
    scenario: &Scenario,
    own_ids: bool,
) -> Result<(), TestCaseError> {
    for conn in connections() {
        let (mut local, snapshot) = sides(&conn, scenario);
        if own_ids && conn.compiled.spec().key != ".id" {
            for row in &mut local {
                row.id = format!("{}-own", row.id);
                row.columns
                    .insert("id".into(), Value::String(row.id.clone()));
            }
        }
        let reconciler = RemoteListReconciler::new(conn.compiled.clone());
        let round = reconciler.reconcile(&local, &snapshot).expect("the round");

        for (at, intent) in round.local.iter().enumerate() {
            let LocalIntent::Insert { id, .. } = intent else {
                continue;
            };
            if local.iter().any(|row| row.id == *id) {
                prop_assert!(
                    at > 0 && round.local[at - 1] == LocalIntent::ReapTombstone { id: id.clone() },
                    "{}: {id} is held, so its insert must follow its removal directly: {:?}",
                    conn.label,
                    round.local
                );
            }
        }

        let settled = written(&conn, &local, &round.local)?;
        for (index, placement) in scenario.0.iter().enumerate() {
            let n = index as u8;
            match *placement {
                Placement::Both {
                    tomb: Tombstone::Expired,
                    remote_count,
                    remote_checked,
                    ..
                } => {
                    let row = only_row_of(&conn, &settled, n)?;
                    let was = only_row_of(&conn, &local, n)?;
                    let shown = ["id", conn.tombstone_column, conn.merge_column, "checked"]
                        .map(|column| row.columns.get(column).cloned());
                    prop_assert_eq!(
                        (row.id.as_str(), shown),
                        (
                            was.id.as_str(),
                            [
                                Some(Value::String(was.id.clone())),
                                Some(Value::Null),
                                Some((conn.remote_merge)(remote_count)),
                                Some(Value::Integer(i64::from(remote_checked))),
                            ]
                        ),
                        "{}: identity {} must be live again under its own id with the peer's \
                         values",
                        conn.label,
                        n
                    );
                }
                Placement::Both {
                    tomb: Tombstone::Fresh | Tombstone::OldestLive,
                    ..
                } => {
                    let was = only_row_of(&conn, &local, n)?;
                    prop_assert_eq!(only_row_of(&conn, &settled, n)?, was);
                    prop_assert!(
                        round.push.iter().any(
                            |push| matches!(push, PushIntent::Remove { row, .. } if row == was)
                        ),
                        "{}: the peer is not told that {} is deleted",
                        conn.label,
                        was.id
                    );
                }
                Placement::LocalOnly {
                    tomb: Tombstone::Expired | Tombstone::Fresh | Tombstone::OldestLive,
                    ..
                } => prop_assert!(
                    only_row_of(&conn, &settled, n).is_err(),
                    "{}: a deletion the peer has too must leave no row",
                    conn.label
                ),
                Placement::RemoteOnly
                | Placement::LocalOnly {
                    tomb: Tombstone::None,
                    ..
                }
                | Placement::Both {
                    tomb: Tombstone::None,
                    ..
                } => {}
            }
        }

        for stopped_after in 0..=round.local.len() {
            let partial = written(&conn, &local, &round.local[..stopped_after])?;
            let next = reconciler
                .reconcile(&partial, &snapshot)
                .expect("the round after a stop");
            let resumed = written(&conn, &partial, &next.local)?;
            for (index, placement) in scenario.0.iter().enumerate() {
                if let Placement::RemoteOnly
                | Placement::Both {
                    tomb: Tombstone::None | Tombstone::Expired,
                    ..
                } = placement
                {
                    let row = only_row_of(&conn, &resumed, index as u8)?;
                    prop_assert_eq!(
                        row.columns.get(conn.tombstone_column),
                        Some(&Value::Null),
                        "{}: {} is still deleted after a round that stopped after {} writes and \
                         the round after it",
                        conn.label,
                        row.id,
                        stopped_after
                    );
                }
            }
        }
    }
    Ok(())
}

fn deletion_examples() -> Vec<Scenario> {
    let both = |tomb, local_count, remote_count| Placement::Both {
        tomb,
        local_count,
        remote_count,
        local_checked: false,
        remote_checked: true,
    };
    let gone = |tomb| Placement::LocalOnly {
        ever_seen: true,
        tomb,
    };
    vec![
        Scenario(vec![both(Tombstone::Expired, 1, 2)]),
        Scenario(vec![gone(Tombstone::Expired)]),
        Scenario(vec![both(Tombstone::Fresh, 1, 2)]),
        Scenario(vec![both(Tombstone::OldestLive, 1, 2)]),
        Scenario(vec![
            both(Tombstone::Expired, 1, 2),
            both(Tombstone::Expired, 0, 0),
            both(Tombstone::None, 1, 2),
        ]),
        Scenario(vec![]),
    ]
}

#[test]
fn the_fixed_deletions_settle() {
    for scenario in deletion_examples() {
        for own_ids in [false, true] {
            reported(&format!("own ids {own_ids}, {scenario:?}"), || {
                check_a_round_converges(&scenario)?;
                check_what_becomes_of_a_deletion(&scenario, own_ids)
            })
            .expect("the fixed case");
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// A second reconcile against the same snapshot decides nothing new. If it
    /// did, a list nobody is editing would keep producing writes — and a round
    /// that never quiesces cannot tell a real remote change from its own echo.
    #[test]
    fn a_round_converges_against_an_unchanged_snapshot(scenario in scenario()) {
        reported(&format!("{scenario:?}"), || check_a_round_converges(&scenario))?;
    }

    /// A deletion the peer was not told about inside the window is undone: the
    /// row is live again under its own id with the peer's values. One still in
    /// the window is pushed and left alone, one the peer shares leaves no row,
    /// and a round that stops between two writes is finished by the next one.
    #[test]
    fn an_expired_deletion_the_peer_still_lists_comes_back(
        scenario in scenario(),
        own_ids in any::<bool>(),
    ) {
        reported(&format!("own ids {own_ids}, {scenario:?}"), || {
            check_what_becomes_of_a_deletion(&scenario, own_ids)
        })?;
    }

    /// A row the peer has never carried is never deleted by its absence. This
    /// is the one asymmetry that makes absence-as-deletion safe: without a
    /// watermark, "not in the snapshot" carries no information at all.
    #[test]
    fn an_unseen_local_row_is_pushed_never_deleted(scenario in scenario()) {
        for conn in connections() {
            let (local, snapshot) = sides(&conn, &scenario);
            let outcome = RemoteListReconciler::new(conn.compiled.clone())
                .reconcile(&local, &snapshot)
                .expect("the round");
            let deleted = deleted_ids(&outcome);
            let pushed: BTreeSet<String> = outcome
                .push
                .iter()
                .map(|push| match push {
                    PushIntent::Add { row, .. }
                    | PushIntent::Update { row, .. }
                    | PushIntent::Remove { row, .. } => row.id.clone(),
                })
                .collect();

            for (index, placement) in scenario.0.iter().enumerate() {
                let Placement::LocalOnly { ever_seen: false, tomb: Tombstone::None } = *placement
                else {
                    continue;
                };
                let id = (conn.row_id)(index as u8);
                prop_assert!(!deleted.contains(&id), "{}: deleted the unseen row {id}", conn.label);
                prop_assert!(pushed.contains(&id), "{}: never pushed the unseen row {id}", conn.label);
            }
        }
    }

    /// No round unsets a latch column except on a live row Holon holds set,
    /// whose base says the peer served it set and which the peer now serves
    /// unset — across a whole list of rows, tombstones and bases at once. A
    /// row an `Insert` writes is one Holon holds no live copy of, so the insert
    /// path cannot carry an unset past that rule either.
    #[test]
    fn a_latch_column_is_never_unset_by_a_round(
        scenario in scenario(),
        bases in prop::collection::vec(prop::option::of(any::<bool>()), 8),
    ) {
        for conn in connections() {
            let (mut local, snapshot) = sides(&conn, &scenario);
            for row in &mut local {
                let index = (0..scenario.0.len())
                    .find(|n| (conn.row_id)(*n as u8) == row.id)
                    .expect("every local row comes from a placement");
                if let Some(checked) = bases[index] {
                    row.columns.insert(
                        conn.compiled.spec().base_column.clone(),
                        Value::String(
                            serde_json::json!({ "checked": i64::from(checked) }).to_string(),
                        ),
                    );
                }
            }
            let outcome = RemoteListReconciler::new(conn.compiled.clone())
                .reconcile(&local, &snapshot)
                .expect("the round");
            for intent in &outcome.local {
                match intent {
                    LocalIntent::SetColumn { id, column, value } if column == "checked" => {
                        if *value == Value::Integer(1) {
                            continue;
                        }
                        let index = (0..scenario.0.len())
                            .find(|n| (conn.row_id)(*n as u8) == *id)
                            .expect("a set targets a placed row");
                        let lowered_by_peer = matches!(
                            scenario.0[index],
                            Placement::Both {
                                tomb: Tombstone::None,
                                local_checked: true,
                                remote_checked: false,
                                ..
                            }
                        ) && bases[index] == Some(true);
                        prop_assert!(
                            *value == Value::Integer(0) && lowered_by_peer,
                            "{}: a round set the latch of {id} to {value:?} under {:?} with base \
                             {:?}",
                            conn.label,
                            scenario.0[index],
                            bases[index]
                        );
                    }
                    LocalIntent::Insert { id, .. } => {
                        let replaced = local.iter().find(|row| row.id == *id);
                        prop_assert!(
                            replaced.is_none_or(|row| {
                                row.column(conn.tombstone_column)
                                    == Some(&Value::String(EXPIRED_TOMBSTONE.into()))
                            }),
                            "{}: an insert replaced the live row {id}",
                            conn.label
                        );
                    }
                    _ => {}
                }
            }
        }
    }

    /// A peer's set latch always reaches Holon; an unset one only where the
    /// base says the peer served it set. A wrong check skips one item; a wrong
    /// un-check re-buys it every trip, so a Holon set the peer has not served
    /// stays. `base` is `Some(None)` for a base recorded before the latch was
    /// part of it: it holds no `checked` key, so it never lowers.
    #[test]
    fn a_latch_column_lowers_only_on_the_peers_own_unset(
        base in prop::option::of(prop::option::of(any::<bool>())),
        mine in any::<bool>(),
        theirs in any::<bool>(),
    ) {
        for conn in connections() {
            let mut row = local_row(&conn, 0, 1, mine, Tombstone::None, true);
            if let Some(checked) = base {
                let served = served_json(&conn, 1);
                let mut recorded = serde_json::json!({ conn.merge_column: served });
                if let Some(checked) = checked {
                    recorded["checked"] = serde_json::Value::from(i64::from(checked));
                }
                row.columns.insert(
                    conn.compiled.spec().base_column.clone(),
                    Value::String(recorded.to_string()),
                );
            }
            let snapshot = snapshot_of(&conn, vec![remote_row(&conn, 0, 1, theirs)], 1);
            let outcome = RemoteListReconciler::new(conn.compiled.clone())
                .reconcile(&[row], &snapshot)
                .expect("the round");
            let latched: Vec<&Value> = outcome
                .local
                .iter()
                .filter_map(|intent| match intent {
                    LocalIntent::SetColumn { column, value, .. } if column == "checked" => {
                        Some(value)
                    }
                    _ => None,
                })
                .collect();
            let want = match (theirs, mine, base) {
                (true, false, _) => vec![Value::Integer(1)],
                (false, true, Some(Some(true))) => vec![Value::Integer(0)],
                _ => vec![],
            };
            prop_assert_eq!(
                latched,
                want.iter().collect::<Vec<_>>(),
                "{}: base {:?}, Holon {}, peer {}",
                conn.label, base, mine, theirs
            );
            prop_assert!(outcome.push.is_empty(), "{}: a latch change was pushed", conn.label);
        }
    }

    /// A live tombstone is pushed as a removal and is not overwritten locally:
    /// the pull must not undo a deletion the peer has not been told about.
    #[test]
    fn a_live_tombstone_is_pushed_not_resurrected(scenario in scenario()) {
        for conn in connections() {
            let (local, snapshot) = sides(&conn, &scenario);
            let outcome = RemoteListReconciler::new(conn.compiled.clone())
                .reconcile(&local, &snapshot)
                .expect("the round");
            let removed: BTreeSet<String> = outcome
                .push
                .iter()
                .filter_map(|push| match push {
                    PushIntent::Remove { row, .. } => Some(row.id.clone()),
                    PushIntent::Add { .. } | PushIntent::Update { .. } => None,
                })
                .collect();
            let written = ids_of(outcome.local.iter());

            for (index, placement) in scenario.0.iter().enumerate() {
                let Placement::Both { tomb: Tombstone::Fresh | Tombstone::OldestLive, .. } = *placement
                else {
                    continue;
                };
                let id = (conn.row_id)(index as u8);
                prop_assert!(removed.contains(&id), "{}: {id} was not pushed as removed", conn.label);
                prop_assert!(!written.contains(&id), "{}: {id} was written over its tombstone", conn.label);
            }
        }
    }

    /// The peer's value and the column's read-back spelling of it compare
    /// equal: a free-text amount as the same text, a number as the same number.
    /// Without that, every round would rewrite the merge column and a quiet
    /// list would look permanently busy.
    #[test]
    fn an_unchanged_merge_column_is_not_rewritten(counts in prop::collection::vec(0i64..4, 1..6)) {
        for conn in connections() {
            let scenario = Scenario(
                counts
                    .iter()
                    .map(|count| Placement::Both {
                        tomb: Tombstone::None,
                        local_count: *count,
                        remote_count: *count,
                        local_checked: true,
                        remote_checked: true,
                    })
                    .collect(),
            );
            let (mut local, snapshot) = sides(&conn, &scenario);
            for (row, count) in local.iter_mut().zip(&counts) {
                let served = served_json(&conn, *count);
                let base = serde_json::json!({ conn.merge_column: served, "checked": 1 });
                row.columns.insert(
                    conn.compiled.spec().base_column.clone(),
                    Value::String(base.to_string()),
                );
            }
            let outcome = RemoteListReconciler::new(conn.compiled.clone())
                .reconcile(&local, &snapshot)
                .expect("the round");
            let sets: Vec<_> = outcome
                .local
                .iter()
                .filter(|intent| matches!(intent, LocalIntent::SetColumn { .. }))
                .collect();
            prop_assert!(sets.is_empty(), "{}: rewrote an unchanged row: {sets:?}", conn.label);
            prop_assert!(outcome.push.is_empty(), "{}: pushed an agreed row", conn.label);
        }
    }

    /// A merge column settles three-way against the value the peer last
    /// served: Holon's change alone is pushed, the peer's alone is taken, and
    /// anything else takes the peer's value and discloses Holon's — an unknown
    /// base included.
    #[test]
    fn a_merge_column_settles_three_way(
        base in prop::option::of(0i64..3),
        mine in 0i64..3,
        theirs in 0i64..3,
    ) {
        for conn in connections() {
            let mut row = local_row(&conn, 0, mine, false, Tombstone::None, true);
            if let Some(base) = base {
                let served = served_json(&conn, base);
                row.columns.insert(
                    conn.compiled.spec().base_column.clone(),
                    Value::String(serde_json::json!({ conn.merge_column: served }).to_string()),
                );
            }
            let snapshot = snapshot_of(&conn, vec![remote_row(&conn, 0, theirs, false)], 1);
            let outcome = RemoteListReconciler::new(conn.compiled.clone())
                .reconcile(&[row], &snapshot)
                .expect("the round");
            let taken = outcome.local.iter().any(|intent| {
                matches!(intent, LocalIntent::SetColumn { column, .. } if column == conn.merge_column)
            });
            let pushed = outcome
                .push
                .iter()
                .any(|push| matches!(push, PushIntent::Update { .. }));
            let (want_taken, want_pushed, want_disclosed) = if mine == theirs {
                (false, false, false)
            } else if base == Some(theirs) {
                (false, true, false)
            } else if base == Some(mine) {
                (true, false, false)
            } else {
                (true, false, true)
            };
            prop_assert_eq!(
                (taken, pushed, !outcome.overwritten.is_empty()),
                (want_taken, want_pushed, want_disclosed),
                "{}: base {:?}, Holon {}, peer {} → (taken, pushed, disclosed); disclosed {:?}",
                conn.label, base, mine, theirs, outcome.overwritten
            );
            for disclosure in &outcome.overwritten {
                let named = format!("`{}` of {}: ", conn.merge_column, (conn.display_name)(0));
                prop_assert!(
                    disclosure.starts_with(&named)
                        && !disclosure.contains('[')
                        && !disclosure.contains("Some("),
                    "{}: the disclosure {disclosure:?} does not open with {named:?} or prints a \
                     key or a debug value",
                    conn.label
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Identity is load-bearing: a key that folds two rows is a failure, never a
// silent merge. Under a complete snapshot the survivor's absence would read as
// a deletion of the other.
// ---------------------------------------------------------------------------

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// Two DISTINCT peer rows the key expression collapses — the same content
    /// pair under the content key, the same id under the server key — are
    /// refused, whatever else the list holds.
    #[test]
    fn two_remote_rows_sharing_a_key_are_refused(
        counts in prop::collection::vec(0i64..4, 1..6),
        pick in any::<prop::sample::Index>(),
        twin_count in 0i64..4,
    ) {
        for conn in connections() {
            let mut remote: Vec<_> = counts
                .iter()
                .enumerate()
                .map(|(n, count)| remote_row(&conn, n as u8, *count, false))
                .collect();
            let twin = pick.index(counts.len()) as u8;
            remote.push(remote_row(&conn, twin, twin_count, true));
            let message = ListSnapshot::from_rows(&conn.compiled, &row_sets(&conn, remote, 1), FETCHED_AT)
                .expect_err(&format!("{}: a folded key was accepted", conn.label))
                .to_string();
            prop_assert!(
                message.contains("share the key"),
                "{}: the refusal does not name the collision: {message}",
                conn.label
            );
        }
    }

    /// Two mirror rows under different primary keys that the key expression
    /// collapses are refused, whatever else the mirror and the peer hold. The
    /// key columns stay identical — that is what makes them one identity — and
    /// only the primary key differs.
    #[test]
    fn two_local_rows_sharing_a_key_are_refused(
        scenario in scenario(),
        pick in any::<prop::sample::Index>(),
    ) {
        for conn in connections() {
            let (mut local, snapshot) = sides(&conn, &scenario);
            prop_assume!(!local.is_empty());
            let mut twin = pick.get(&local).clone();
            twin.id = format!("{}-duplicate", twin.id);
            local.push(twin);
            let message = RemoteListReconciler::new(conn.compiled.clone())
                .reconcile(&local, &snapshot)
                .expect_err(&format!("{}: a folded local key was accepted", conn.label))
                .to_string();
            prop_assert!(
                message.contains("share the key"),
                "{}: the refusal does not name the collision: {message}",
                conn.label
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Every spelling of a typed timestamp and latch
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum TimeSpelling {
    Text,
    DateTime,
}

#[derive(Debug, Clone, Copy)]
enum EmptySpelling {
    Null,
    Absent,
}

#[derive(Debug, Clone, Copy)]
enum FlagSpelling {
    Integer,
    Boolean,
    Float,
}

/// How a storage reader may hand back the columns a round reads as typed
/// values: a timestamp as text or a date-time, an empty cell as NULL or no
/// cell, a flag as an integer, a boolean or a float.
#[derive(Debug, Clone, Copy)]
struct Respelling {
    time: TimeSpelling,
    empty: EmptySpelling,
    flag: FlagSpelling,
    /// An unset flag spelled as an empty cell instead of its typed zero.
    empty_flag: bool,
}

impl Respelling {
    fn time(&self, canonical: Option<&Value>) -> Option<Value> {
        match canonical {
            Some(Value::String(text)) => Some(match self.time {
                TimeSpelling::Text => Value::String(text.clone()),
                TimeSpelling::DateTime => Value::DateTime(text.clone()),
            }),
            Some(Value::Null) | None => match self.empty {
                EmptySpelling::Null => Some(Value::Null),
                EmptySpelling::Absent => None,
            },
            Some(other) => panic!("a canonical timestamp is text or empty, got {other:?}"),
        }
    }

    fn flag(&self, on: bool) -> Option<Value> {
        if !on && self.empty_flag {
            return match self.empty {
                EmptySpelling::Null => Some(Value::Null),
                EmptySpelling::Absent => None,
            };
        }
        Some(match self.flag {
            FlagSpelling::Integer => Value::Integer(i64::from(on)),
            FlagSpelling::Boolean => Value::Boolean(on),
            FlagSpelling::Float => Value::Float(f64::from(u8::from(on))),
        })
    }

    fn local(&self, conn: &Conn, mut row: LocalRow) -> LocalRow {
        for column in [conn.tombstone_column, conn.watermark_column] {
            let spelled = self.time(row.columns.get(column));
            set_cell(&mut row.columns, column, spelled);
        }
        let on = row.columns.get("checked") == Some(&Value::Integer(1));
        set_cell(&mut row.columns, "checked", self.flag(on));
        row
    }

    fn remote(
        &self,
        mut row: holon_api::entity::StorageEntity,
    ) -> holon_api::entity::StorageEntity {
        let on = row.get("checked") == Some(&Value::Integer(1));
        match self.flag(on) {
            Some(value) => {
                row.insert("checked".into(), value);
            }
            None => {
                row.remove("checked");
            }
        }
        row
    }
}

fn set_cell(columns: &mut BTreeMap<String, Value>, column: &str, value: Option<Value>) {
    match value {
        Some(value) => {
            columns.insert(column.into(), value);
        }
        None => {
            columns.remove(column);
        }
    }
}

fn respelling() -> impl Strategy<Value = Respelling> {
    (
        prop_oneof![Just(TimeSpelling::Text), Just(TimeSpelling::DateTime)],
        prop_oneof![Just(EmptySpelling::Null), Just(EmptySpelling::Absent)],
        prop_oneof![
            Just(FlagSpelling::Integer),
            Just(FlagSpelling::Boolean),
            Just(FlagSpelling::Float)
        ],
        any::<bool>(),
    )
        .prop_map(|(time, empty, flag, empty_flag)| Respelling {
            time,
            empty,
            flag,
            empty_flag,
        })
}

fn sides_spelled(
    conn: &Conn,
    scenario: &Scenario,
    spelling: &Respelling,
) -> (Vec<LocalRow>, ListSnapshot) {
    let (local, remote) = rows_of(conn, scenario);
    (
        local
            .into_iter()
            .map(|row| spelling.local(conn, row))
            .collect(),
        snapshot_of(
            conn,
            remote.into_iter().map(|row| spelling.remote(row)).collect(),
            7,
        ),
    )
}

/// What a round decided, without the cell spellings its intents carry along:
/// the decision is which rows are written, deleted or pushed and which flag
/// values are set.
fn decisions(outcome: &ReconcileOutcome) -> Vec<String> {
    let mut shape: Vec<String> = outcome
        .local
        .iter()
        .map(|intent| match intent {
            LocalIntent::Insert { id, .. } => format!("insert {id}"),
            LocalIntent::SetColumn { id, column, value } if column == "checked" => {
                let on = match value {
                    Value::Integer(n) => *n != 0,
                    Value::Boolean(b) => *b,
                    other => panic!("a latch was set to {other:?}"),
                };
                format!("set {id} {column} {on}")
            }
            LocalIntent::SetColumn { id, column, .. } => format!("set {id} {column}"),
            LocalIntent::TouchWatermark { id, .. } => format!("touch {id}"),
            LocalIntent::Delete { id } => format!("delete {id}"),
            LocalIntent::ReapTombstone { id } => format!("reap {id}"),
        })
        .collect();
    shape.extend(outcome.push.iter().map(|push| match push {
        PushIntent::Add { row, .. } => format!("add {}", row.id),
        PushIntent::Update { row, .. } => format!("update {}", row.id),
        PushIntent::Remove { row, .. } => format!("remove {}", row.id),
    }));
    shape.extend(outcome.overwritten.iter().cloned());
    shape.extend(outcome.withheld.iter().cloned());
    shape.sort();
    shape
}

fn check_spellings_read_alike(
    scenario: &Scenario,
    spelling: &Respelling,
) -> Result<(), TestCaseError> {
    for conn in connections() {
        let reconciler = RemoteListReconciler::new(conn.compiled.clone());
        let (local, snapshot) = sides(&conn, scenario);
        let canonical = reconciler.reconcile(&local, &snapshot).expect("the round");
        let (local, snapshot) = sides_spelled(&conn, scenario, spelling);
        let respelled = reconciler
            .reconcile(&local, &snapshot)
            .unwrap_or_else(|e| panic!("{}: {spelling:?} was refused: {e:#}", conn.label));
        prop_assert_eq!(
            decisions(&canonical),
            decisions(&respelled),
            "{}: {:?} changed what the round decided for {:?}",
            conn.label,
            spelling,
            scenario
        );
    }
    Ok(())
}

/// The cases a generator once had to find, run through the same property
/// before the random ones: a date-time tombstone and a date-time watermark.
fn spelling_examples() -> Vec<(Scenario, Respelling)> {
    let date_time = Respelling {
        time: TimeSpelling::DateTime,
        empty: EmptySpelling::Null,
        flag: FlagSpelling::Integer,
        empty_flag: false,
    };
    vec![
        (
            Scenario(vec![Placement::Both {
                tomb: Tombstone::Fresh,
                local_count: 1,
                remote_count: 1,
                local_checked: false,
                remote_checked: false,
            }]),
            date_time,
        ),
        (
            Scenario(vec![Placement::LocalOnly {
                ever_seen: true,
                tomb: Tombstone::None,
            }]),
            date_time,
        ),
    ]
}

#[test]
fn the_fixed_spelling_cases_read_alike() {
    for (scenario, spelling) in spelling_examples() {
        check_spellings_read_alike(&scenario, &spelling).expect("the fixed case");
    }
}

/// The two fixed cases, stated as the outcome a person needs: a deletion the
/// peer is told about, and a row the peer dropped removed.
#[test]
fn a_date_time_tombstone_is_pushed_and_a_date_time_watermark_is_deleted() {
    let spelling = spelling_examples()[0].1;
    for conn in connections() {
        let reconciler = RemoteListReconciler::new(conn.compiled.clone());
        let (scenario, _) = &spelling_examples()[0];
        let (local, snapshot) = sides_spelled(&conn, scenario, &spelling);
        let outcome = reconciler.reconcile(&local, &snapshot).expect("the round");
        assert!(
            outcome
                .push
                .iter()
                .any(|push| matches!(push, PushIntent::Remove { .. })),
            "{}: a date-time tombstone was not pushed: {outcome:?}",
            conn.label
        );
        let (scenario, _) = &spelling_examples()[1];
        let (local, snapshot) = sides_spelled(&conn, scenario, &spelling);
        let outcome = reconciler.reconcile(&local, &snapshot).expect("the round");
        assert_eq!(
            deleted_ids(&outcome),
            BTreeSet::from([(conn.row_id)(0)]),
            "{}: a row with a date-time watermark was not deleted: {outcome:?}",
            conn.label
        );
    }
}

#[derive(Debug, Clone, Copy)]
enum Refusal {
    Tombstone,
    Watermark,
    LocalLatch,
    RemoteLatch,
    BaseLatch,
}

impl Refusal {
    fn column(self, conn: &Conn) -> &'static str {
        match self {
            Refusal::Tombstone => conn.tombstone_column,
            Refusal::Watermark => conn.watermark_column,
            Refusal::LocalLatch | Refusal::RemoteLatch | Refusal::BaseLatch => "checked",
        }
    }

    fn bad_value(self) -> BoxedStrategy<Value> {
        match self {
            Refusal::Tombstone | Refusal::Watermark => prop_oneof![
                any::<i64>().prop_map(Value::Integer),
                any::<bool>().prop_map(Value::Boolean),
                (-1.0e6..1.0e6f64).prop_map(Value::Float),
            ]
            .boxed(),
            Refusal::LocalLatch | Refusal::RemoteLatch | Refusal::BaseLatch => {
                prop::sample::select(vec!["1", "0", "true", "false", "yes", ""])
                    .prop_map(|text| Value::String(text.into()))
                    .boxed()
            }
        }
    }
}

fn refusal() -> impl Strategy<Value = Refusal> {
    prop::sample::select(vec![
        Refusal::Tombstone,
        Refusal::Watermark,
        Refusal::LocalLatch,
        Refusal::RemoteLatch,
        Refusal::BaseLatch,
    ])
}

/// One more row after the drawn scenario, whose one cell is spelled in a way
/// the column's type cannot hold. Its row is the only one that can fail.
fn check_unreadable_spelling_is_refused(
    scenario: &Scenario,
    refusal: Refusal,
    bad: &Value,
) -> Result<(), TestCaseError> {
    for conn in connections() {
        let mut placements = scenario.0.clone();
        placements.push(match refusal {
            Refusal::Tombstone | Refusal::Watermark => Placement::LocalOnly {
                ever_seen: false,
                tomb: Tombstone::None,
            },
            Refusal::LocalLatch | Refusal::RemoteLatch | Refusal::BaseLatch => Placement::Both {
                tomb: Tombstone::None,
                local_count: 1,
                remote_count: 1,
                local_checked: false,
                remote_checked: false,
            },
        });
        let victim = (placements.len() - 1) as u8;
        let (mut local, mut remote) = rows_of(&conn, &Scenario(placements));
        let column = refusal.column(&conn);
        let row = local.last_mut().expect("the victim has a local row");
        match refusal {
            Refusal::Tombstone | Refusal::Watermark | Refusal::LocalLatch => {
                row.columns.insert(column.into(), bad.clone());
            }
            Refusal::RemoteLatch => {
                remote
                    .last_mut()
                    .expect("the victim has a remote row")
                    .insert(column.into(), bad.clone());
            }
            Refusal::BaseLatch => {
                let Value::String(text) = bad else {
                    panic!("a latch refusal is drawn as text")
                };
                row.columns.insert(
                    conn.compiled.spec().base_column.clone(),
                    Value::String(serde_json::json!({ "checked": text }).to_string()),
                );
            }
        }
        let message = RemoteListReconciler::new(conn.compiled.clone())
            .reconcile(&local, &snapshot_of(&conn, remote, 7))
            .expect_err(&format!("{}: {refusal:?} {bad:?} was read", conn.label));
        let message = format!("{message:#}");
        prop_assert!(
            message.contains(&format!("`{column}`")) && message.contains(&(conn.row_id)(victim)),
            "{}: the refusal of {refusal:?} {bad:?} does not name the column and the row: {message}",
            conn.label
        );
    }
    Ok(())
}

#[test]
fn the_fixed_unreadable_spellings_are_refused() {
    for (refusal, bad) in [
        (Refusal::Tombstone, Value::Integer(1)),
        (Refusal::Watermark, Value::Boolean(true)),
        (Refusal::LocalLatch, Value::String("1".into())),
        (Refusal::RemoteLatch, Value::String("true".into())),
        (Refusal::BaseLatch, Value::String("1".into())),
    ] {
        check_unreadable_spelling_is_refused(&Scenario(vec![]), refusal, &bad)
            .expect("the fixed case");
    }
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// A round decides the same whichever way a storage reader spells the
    /// tombstone, the watermark and the latch: a deletion is not forgotten, a
    /// dropped row is not pushed back and a peer's set flag is not lost.
    #[test]
    fn a_round_reads_every_spelling_of_a_timestamp_and_latch_alike(
        scenario in scenario(),
        spelling in respelling(),
    ) {
        check_spellings_read_alike(&scenario, &spelling)?;
    }

    /// A spelling the column cannot hold is an error that names the column
    /// and the row, never an absent tombstone or an unset flag.
    #[test]
    fn an_unreadable_spelling_is_refused_by_name(
        scenario in scenario(),
        (refusal, bad) in refusal().prop_flat_map(|r| (Just(r), r.bad_value())),
    ) {
        check_unreadable_spelling_is_refused(&scenario, refusal, &bad)?;
    }
}

/// A freshness shape nobody implements is a load failure naming the offender,
/// not a connection that silently sends nothing. The declaration is the whole
/// contract, so a typo in it must not become a peer serving stale bodies.
#[test]
fn an_unknown_cache_buster_is_refused_by_name() {
    let yaml = format!("{SHOPPING_LIST_SYNC}cache_buster: every_other_tuesday\n");
    let message = serde_yaml::from_str::<ListSyncSpec>(&yaml)
        .expect_err("an unknown freshness shape was accepted")
        .to_string();
    assert!(
        message.contains("every_other_tuesday"),
        "the refusal does not name the offending value: {message}"
    );
    assert!(
        message.contains("epoch_millis"),
        "the refusal does not say what IS accepted: {message}"
    );
}

/// Every pull rewrites the merge base, so a base kept in the row's primary key,
/// the list's version cursor or a column the key reads would move the row's
/// identity or the cursor under it. The sidecar is refused where it loads.
#[test]
fn a_base_column_carrying_identity_or_the_version_is_refused() {
    let declared: TypeDefinition = serde_yaml::from_str(SHOPPING_TYPE).expect("the declared type");
    for (what, base, spec_yaml) in [
        (
            "the primary key",
            "id",
            SHOPPING_LIST_SYNC.replace("base_column: remote_base", "base_column: id"),
        ),
        (
            "the version column",
            "remote_base",
            SHOPPING_LIST_SYNC.replace("version_column: version", "version_column: remote_base"),
        ),
        (
            "a column the key reads",
            "name",
            SHOPPING_LIST_SYNC.replace("base_column: remote_base", "base_column: name"),
        ),
    ] {
        let spec: ListSyncSpec = serde_yaml::from_str(&spec_yaml).expect("the list_sync block");
        let message = format!(
            "{:#}",
            CompiledListSync::compile("shopping", spec, &declared)
                .expect_err(&format!("a base kept in {what} was accepted"))
        );
        assert!(
            message.contains(&format!("merge base in '{base}'")),
            "the refusal of a base kept in {what} does not name it: {message}"
        );
    }
}

const SHOPPING_COLUMNS: [&str; 8] = [
    "id",
    "name",
    "cat",
    "count",
    "checked",
    "deleted_at",
    "last_seen_remote",
    "remote_base",
];

fn compile_shopping_with_key(type_yaml: &str, key: &str) -> anyhow::Result<Arc<CompiledListSync>> {
    let declared: TypeDefinition = serde_yaml::from_str(type_yaml).expect("the declared type");
    let spec_yaml =
        SHOPPING_LIST_SYNC.replace("key: \"[.name, .cat]\"", &format!("key: \"{key}\""));
    let spec: ListSyncSpec = serde_yaml::from_str(&spec_yaml).expect("the list_sync block");
    CompiledListSync::compile("shopping", spec, &declared)
}

proptest! {
    #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

    /// A key may read a column the peer mirrors (`name`, `count`, ...) and
    /// must not read one only Holon holds and a round writes: the merge base,
    /// the watermark and the tombstone. Otherwise the key changes under a row
    /// every round and the row is deleted and inserted forever.
    #[test]
    fn a_key_reading_a_column_only_holon_holds_is_refused(
        column in prop::sample::select(SHOPPING_COLUMNS.to_vec()),
    ) {
        let outcome = compile_shopping_with_key(SHOPPING_TYPE, &format!("[.name, .cat, .{column}]"));
        let held = ["deleted_at", "last_seen_remote", "remote_base"].contains(&column);
        if held {
            let message = format!("{:#}", outcome.expect_err("a key reading a Holon-only column was accepted"));
            prop_assert!(
                message.contains(&format!("'{column}'")),
                "the refusal does not name '{column}': {message}"
            );
        } else {
            prop_assert!(outcome.is_ok(), "a key reading '{column}' was refused: {:#}", outcome.err().unwrap());
        }
    }
}

/// One fixed input and no input space beyond it: a numeric column is probed
/// with numbers, so a key that converts it compiles.
#[test]
fn a_key_converting_a_numeric_column_compiles() {
    let typed = SHOPPING_TYPE.replace(
        "  - { name: checked, sql_type: INTEGER }",
        "  - { name: checked, sql_type: INTEGER }\n  - { name: qty, sql_type: INTEGER }",
    );
    compile_shopping_with_key(&typed, "[.name, (.qty | tonumber)]")
        .unwrap_or_else(|e| panic!("a valid key was refused: {e:#}"));
}

/// A column type the probe has no spelling for is refused by name, not probed
/// as text.
#[test]
fn a_column_type_the_probe_cannot_spell_is_refused_by_name() {
    let typed = SHOPPING_TYPE.replace(
        "  - { name: checked, sql_type: INTEGER }",
        "  - { name: checked, sql_type: INTEGER }\n  - { name: blob, sql_type: BLOB }",
    );
    let message = format!(
        "{:#}",
        compile_shopping_with_key(&typed, "[.name, .cat]")
            .expect_err("a column the probe cannot spell was accepted")
    );
    assert!(
        message.contains("blob") && message.contains("BLOB"),
        "the refusal does not name the column and its type: {message}"
    );
}

/// The common case costs nothing to declare: a sidecar that says nothing about
/// freshness gets a connection that asks for none.
#[test]
fn a_connection_declares_no_cache_buster_by_default() {
    let spec: ListSyncSpec = serde_yaml::from_str(SHOPPING_LIST_SYNC).expect("the block parses");
    assert_eq!(spec.cache_buster, holon_connections::CacheBuster::None);
}

// ---------------------------------------------------------------------------
// A mirror row's id is a REFERENCE to the entity it mirrors
// ---------------------------------------------------------------------------

/// The scheme of a mirror row's id names the DECLARED TYPE — not the list it
/// came from, not the peer. A dispatcher that checks a reference's scheme
/// against its entity refuses anything else as a foreign reference, so a row
/// keyed any other way is a row no follow-up operation can write to.
#[test]
fn every_built_row_id_is_a_reference_to_the_declared_type() {
    for conn in connections() {
        let expected = holon_api::EntityName::new(conn.compiled.spec().entity.clone());
        let snapshot = snapshot_of(
            &conn,
            (0..3).map(|n| remote_row(&conn, n, 1, false)).collect(),
            1,
        );
        for (_, row) in snapshot.rows() {
            let uri = holon_api::entity_uri::EntityUri::parse(&row.id).unwrap_or_else(|e| {
                panic!(
                    "{}: the row id '{}' is not a reference: {e}",
                    conn.label, row.id
                )
            });
            assert_eq!(
                uri.scheme(),
                expected.as_str(),
                "{}: the row id '{}' names something other than the type it mirrors",
                conn.label,
                row.id
            );
        }
    }
}

/// An id carrying someone else's scheme is refused where it enters, not
/// written and discovered later. The peer's mapping is what derives it, so a
/// mapping that derives the wrong one is a load-bearing failure.
#[test]
fn a_row_id_under_a_foreign_scheme_is_refused() {
    let conn = shopping();
    let mut row = remote_row(&conn, 1, 1, false);
    // `shopping:` names the LIST, which the row already carries in its own
    // column; it does not name the entity.
    row.insert("id".into(), Value::String("shopping:staples:item1".into()));
    let message =
        ListSnapshot::from_rows(&conn.compiled, &row_sets(&conn, vec![row], 1), FETCHED_AT)
            .expect_err("a foreign-scheme id was accepted")
            .to_string();
    assert!(
        message.contains("shopping-item"),
        "the refusal does not name the scheme the row must carry: {message}"
    );
}

// ---------------------------------------------------------------------------
// A peer that takes a push of its tick, and matches an addition by its name,
// raw or normalized, through the shopping sidecar's own `peer_match`.
// ---------------------------------------------------------------------------

const PICKED_LIST_SYNC: &str = r#"
entity: shopping_item
pull_tool: pull_list
commit_tool: commit
list_row_type: shopping_list
version_column: version
key: "[.name, .cat]"
display_name: '.name + " in " + .cat'
watermark_column: last_seen_remote
base_column: remote_base
batch_row_type: shopping_commit
command_row_type: shopping_command
merge_columns: [count, checked]
"#;

const SHOPPING_SIDECAR: &str = include_str!("../../../assets/integrations/shopping.yaml");

fn picked_list() -> Conn {
    let sidecar: serde_yaml::Value = serde_yaml::from_str(SHOPPING_SIDECAR).expect("the sidecar");
    let peer_match = sidecar["holon"]["list_sync"]["peer_match"].clone();
    assert!(
        peer_match.is_string(),
        "the shopping sidecar declares no list_sync.peer_match"
    );
    let mut spec: serde_yaml::Mapping =
        serde_yaml::from_str(PICKED_LIST_SYNC).expect("the list_sync block");
    spec.insert("peer_match".into(), peer_match);
    Conn {
        label: "shopping (tick merged, matched by name)",
        compiled: compile(
            "picked",
            SHOPPING_TYPE,
            &serde_yaml::to_string(&spec).expect("the list_sync block"),
        ),
        ..shopping()
    }
}

/// A flag as one side spells it: the mirror's `INTEGER`, or a mapping's
/// boolean.
fn flag(on: bool, as_boolean: bool) -> Value {
    if as_boolean {
        Value::Boolean(on)
    } else {
        Value::Integer(i64::from(on))
    }
}

/// The names [`spelling`] draws, each letter in the forms the app reads alike:
/// the small letter, its capital, and accents the app's table removes. The
/// app's table has no letter of the last five names except `i`, `n`, `g`, `a`
/// and `m`.
const NAMES: [[&[char]; 4]; 8] = [
    ITEM,
    ITEM,
    ITEM,
    [&['þ', 'Þ'], &['i', 'I'], &['n', 'N'], &['g', 'G']],
    [&['ð', 'Ð'], &['i', 'I'], &['n', 'N'], &['g', 'G']],
    [&['ŋ', 'Ŋ'], &['a', 'A'], &['m', 'M'], &['i', 'I']],
    [&['д', 'Д'], &['о', 'О'], &['м', 'М'], &['а', 'А']],
    [&['ο', 'Ο'], &['δ', 'Δ'], &['ο', 'Ο'], &['ς', 'Σ']],
];
// `İ` lower-cased before the table removes its dot leaves a combining dot.
const ITEM: [&[char]; 4] = [
    &['i', 'I', 'í', 'İ'],
    &['t', 'T', 'ť', 'Ť'],
    &['e', 'E', 'é', 'Ë'],
    &['m', 'M', 'ḿ', 'Ṁ'],
];

/// One of [`NAMES`] and its index `n` as a digit, in one of the spellings the
/// app normalizes alike: each letter in one of its forms, and at most one `.`,
/// `,`, `-` or space put in. The digit is never touched, so `n` stays readable.
fn spelling() -> impl Strategy<Value = String> {
    (
        0..NAMES.len(),
        prop::array::uniform4(0usize..4),
        prop::option::of((0usize..5, prop::sample::select(vec!['.', ',', '-', ' ']))),
    )
        .prop_map(|(n, styles, separator)| {
            let mut name: Vec<char> = NAMES[n]
                .iter()
                .zip(styles)
                .map(|(forms, style)| forms[style % forms.len()])
                .collect();
            name.push(char::from_digit(n as u32, 10).expect("one digit"));
            if let Some((at, sep)) = separator {
                // After `,`, `-` or space the app lowers `Σ` to `σ`: another
                // name. After `.` it gives `ς`, the same name, but not drawn.
                let at = if name[at] == 'Σ' { at + 1 } else { at };
                name.insert(at, sep);
            }
            name.into_iter().collect()
        })
}

/// The `n` of a name drawn by [`spelling`].
fn base_of(name: &str) -> char {
    let digits: Vec<char> = name.chars().filter(char::is_ascii_digit).collect();
    assert_eq!(digits.len(), 1, "a drawn name carries one digit: {name:?}");
    digits[0]
}

fn item(name: &str, cat: u8, seen: bool) -> LocalRow {
    let mut columns: BTreeMap<String, Value> = BTreeMap::new();
    // A drawn spelling holds characters a reference cannot carry.
    let hex: String = name.bytes().map(|b| format!("{b:02x}")).collect();
    let id = format!("shopping-item:cat{cat}:{hex}");
    columns.insert("id".into(), Value::String(id.clone()));
    columns.insert("name".into(), Value::String(name.into()));
    columns.insert("cat".into(), Value::String(format!("cat{cat}")));
    columns.insert("count".into(), amount(0));
    columns.insert("checked".into(), Value::Integer(0));
    columns.insert("deleted_at".into(), Value::Null);
    columns.insert(
        "last_seen_remote".into(),
        if seen {
            Value::String("2026-09-13T00:00:00+00:00".into())
        } else {
            Value::Null
        },
    );
    LocalRow { id, columns }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// A flag merged as a column settles three-way whichever spelling each side
    /// and the base carry it in: `1` and `true` are one value, so an unchanged
    /// flag is neither rewritten nor pushed.
    #[test]
    fn a_merged_flag_settles_three_way_across_its_spellings(
        base in prop::option::of((any::<bool>(), any::<bool>())),
        mine in any::<bool>(),
        theirs in (any::<bool>(), any::<bool>()),
    ) {
        let conn = picked_list();
        let mut row = local_row(&conn, 0, 0, mine, Tombstone::None, true);
        if let Some((on, as_boolean)) = base {
            let served = if as_boolean { serde_json::json!(on) } else { serde_json::json!(i64::from(on)) };
            row.columns.insert(
                "remote_base".into(),
                Value::String(serde_json::json!({ "count": AMOUNTS[0], "checked": served }).to_string()),
            );
        }
        let mut remote = remote_row(&conn, 0, 0, false);
        remote.insert("checked".into(), flag(theirs.0, theirs.1));
        let snapshot = snapshot_of(&conn, vec![remote], 1);
        let outcome = RemoteListReconciler::new(conn.compiled.clone())
            .reconcile(&[row], &snapshot)
            .expect("the round");
        let taken = outcome.local.iter().any(|intent| {
            matches!(intent, LocalIntent::SetColumn { column, .. } if column == "checked")
        });
        let pushed = outcome.push.iter().any(|push| matches!(push, PushIntent::Update { .. }));
        let base = base.map(|(on, _)| on);
        let theirs = theirs.0;
        let want = if mine == theirs {
            (false, false, false)
        } else if base == Some(theirs) {
            (false, true, false)
        } else if base == Some(mine) {
            (true, false, false)
        } else {
            (true, false, true)
        };
        prop_assert_eq!(
            (taken, pushed, !outcome.overwritten.is_empty()),
            want,
            "base {:?}, Holon {}, peer {} → (taken, pushed, disclosed); disclosed {:?}",
            base, mine, theirs, outcome.overwritten
        );
    }

    /// The names the app reads alike, drawn over every spelling of [`NAMES`].
    #[test]
    fn an_addition_the_peer_would_match_to_another_item_is_withheld(
        held in prop::collection::btree_set((spelling(), 0u8..3), 0..4),
        added in prop::collection::btree_set((spelling(), 0u8..3), 0..6),
    ) {
        check_one_addition_per_name_is_sent(&held, &added, base_of)?;
    }
}

type Named = BTreeSet<(String, u8)>;

/// The peer matches an addition by its name, raw or normalized, so of Holon's
/// additions under one name at most one is sent, and none under a name the peer
/// holds; every other one is withheld, and the text names it and its holder.
/// `name_of` tells which spellings are one name to the peer.
fn check_one_addition_per_name_is_sent(
    held: &Named,
    added: &Named,
    name_of: impl Fn(&str) -> char,
) -> Result<(), TestCaseError> {
    let added: Named = added.difference(held).cloned().collect();
    reported(&format!("held {held:?}, added {added:?}"), || {
        for (a, _) in &added {
            for (h, _) in held {
                if name_of(a) == name_of(h) && !a.is_ascii() && a.to_lowercase() == h.to_lowercase()
                {
                    eprintln!("pair: held {h:?}, added {a:?}");
                }
            }
        }
        let conn = picked_list();
        let remote = held
            .iter()
            .map(|(name, cat)| {
                let mut row: holon_api::entity::StorageEntity = Default::default();
                for (column, value) in item(name, *cat, true).columns {
                    if ["id", "name", "cat", "count", "checked"].contains(&column.as_str()) {
                        row.insert(column.into(), value);
                    }
                }
                row
            })
            .collect();
        let local: Vec<LocalRow> = added
            .iter()
            .map(|(name, cat)| item(name, *cat, false))
            .collect();
        let snapshot = snapshot_of(&conn, remote, 1);
        let outcome = RemoteListReconciler::new(conn.compiled.clone())
            .reconcile(&local, &snapshot)
            .expect("the round");

        let mut sent: BTreeMap<char, usize> = BTreeMap::new();
        for push in &outcome.push {
            let PushIntent::Add { row, .. } = push else {
                prop_assert!(false, "an addition-only round pushed {push:?}");
                unreachable!()
            };
            let Some(Value::String(name)) = row.columns.get("name") else {
                panic!("an addition without a name: {row:?}");
            };
            *sent.entry(name_of(name)).or_default() += 1;
        }
        let held_names: BTreeSet<char> = held.iter().map(|(n, _)| name_of(n)).collect();
        let added_names: BTreeSet<char> = added.iter().map(|(n, _)| name_of(n)).collect();
        let want: BTreeMap<char, usize> = added_names
            .difference(&held_names)
            .map(|&n| (n, 1))
            .collect();
        prop_assert_eq!(&sent, &want, "held {:?}, added {:?}", held, added);
        prop_assert_eq!(
            outcome.withheld.len() + outcome.push.len(),
            added.len(),
            "every addition is sent or withheld: {:?}",
            outcome.withheld
        );
        for disclosure in &outcome.withheld {
            let withheld = added
                .iter()
                .find(|(n, c)| disclosure.starts_with(&format!("{n} in cat{c} is not sent")));
            let Some((withheld, _)) = withheld else {
                return Err(TestCaseError::fail(format!(
                    "the disclosure {disclosure:?} does not open with the withheld item's name"
                )));
            };
            prop_assert!(
                held.iter()
                    .chain(&added)
                    .any(|(n, c)| name_of(n) == name_of(withheld)
                        && disclosure.ends_with(&format!("already holds {n} in cat{c} under it"))),
                "the disclosure {disclosure:?} does not name an item of the same name"
            );
            prop_assert!(!disclosure.contains('['), "{disclosure:?} shows a raw key");
        }
        Ok(())
    })
}

#[test]
fn the_fixed_additions_are_sent_once_per_name() {
    // The words without a digit end in the sigma itself.
    let name_of = |name: &str| match name {
        "þing0" | "Þing0" | "þing" | "Þing" => 'þ',
        "ðing" => 'ð',
        "οδος0" | "ΟΔΟΣ0" | "οδος" | "ΟΔΟΣ" => 'ο',
        "Milk" | "milk" => 'm',
        "д" | "Д" => 'д',
        other => panic!("no identity for {other:?}"),
    };
    let named = |names: &[&str]| -> Named {
        names
            .iter()
            .zip(0..)
            .map(|(n, cat)| (n.to_string(), cat))
            .collect()
    };
    let cases: [(&[&str], &[&str]); 10] = [
        (&["þing0"], &["Þing0"]),
        (&["þing"], &["Þing"]),
        (&["οδος0"], &["ΟΔΟΣ0"]),
        (&["οδος"], &["ΟΔΟΣ"]),
        (&["ΟΔΟΣ"], &["οδος"]),
        (&["Milk"], &["milk"]),
        (&["þing"], &["ðing"]),
        (&["þing"], &["Milk", "д"]),
        (&[], &["Д", "д"]),
        (&[], &["þing"]),
    ];
    let red: Vec<String> = cases
        .iter()
        .filter_map(|(held, added)| {
            check_one_addition_per_name_is_sent(&named(held), &named(added), name_of)
                .err()
                .map(|e| format!("held {held:?}, added {added:?}: {e}"))
        })
        .collect();
    assert!(red.is_empty(), "{}", red.join("\n"));
}
