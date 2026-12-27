//! A write to one line costs the same in a vault eight times larger, upkeep of
//! every view of the product schema included.
//!
//! The oracle is the engine's VM step count, which is the same on each run.
//! Each drawn write goes to the same line of a small and of a large vault that
//! hold the same rows there. A row that a scan reads costs at least one step,
//! so [`SLACK`] is the most rows by which a write may read more.
//!
//! The delete of a line is not drawn: its foreign key check reads `block_raw`.

use std::cell::Cell;

use holon_turso::schema_module::EdgeFieldDescriptor;
use holon_turso::schema_module::SchemaModule;
use holon_turso::schema_modules::BlockSchemaModule;
use proptest::prelude::*;

use crate::block_with_path_upkeep_scaling::Shape;
use crate::block_with_path_upkeep_scaling::block_id;
use crate::block_with_path_upkeep_scaling::runtime;
use crate::block_with_path_upkeep_scaling::steps_of;
use crate::block_with_path_upkeep_scaling::vault;
use crate::warm_reboot_keeps_matviews::ensure_all;

const SIZES: [usize; 2] = [1000, 8000];
const EDGE_FIELDS: usize = 4;
/// Steps a write may take more in the large vault.
const SLACK: u64 = 0;

#[derive(Debug, Clone, Copy)]
enum Write {
    /// A new target in this edge field.
    Edge(usize),
    /// Every target of this edge field taken away.
    NoEdges(usize),
    NewLine,
    Text,
}

fn writes() -> impl Strategy<Value = Write> {
    prop_oneof![
        (0..EDGE_FIELDS).prop_map(Write::Edge),
        (0..EDGE_FIELDS).prop_map(Write::NoEdges),
        Just(Write::NewLine),
        Just(Write::Text),
    ]
}

/// `serial` makes the written value one the vault does not hold.
fn sql(write: Write, line: usize, serial: usize, fields: &[EdgeFieldDescriptor]) -> String {
    let line = block_id(line);
    match write {
        Write::Edge(field) => {
            let EdgeFieldDescriptor {
                join_table,
                source_col,
                target_col,
                ..
            } = &fields[field];
            format!(
                "INSERT INTO {join_table} ({source_col}, {target_col}) VALUES ('{line}', 'new:{serial}')"
            )
        }
        Write::NoEdges(field) => format!(
            "DELETE FROM {} WHERE {} = '{line}'",
            fields[field].join_table, fields[field].source_col
        ),
        Write::NewLine => format!(
            "INSERT INTO block_raw (id, parent_id, content) VALUES ('block:new-{serial}', '{line}', 'new')"
        ),
        Write::Text => {
            format!("UPDATE block_raw SET content = 'text {serial}' WHERE id = '{line}'")
        }
    }
}

#[test]
fn a_write_to_one_line_costs_the_same_in_a_vault_eight_times_larger() {
    let rt = runtime();
    let fields = BlockSchemaModule.edge_fields();
    assert_eq!(fields.len(), EDGE_FIELDS);
    let vaults = SIZES.map(|size| {
        rt.block_on(async {
            let vault = vault(&Shape::FANOUT_8.parents(size)).await;
            ensure_all(&vault.handle).await;
            vault
        })
    });
    let serial = Cell::new(0);
    let steps = |write, line| {
        serial.set(serial.get() + 1);
        let sql = sql(write, line, serial.get(), &fields);
        vaults.each_ref().map(|vault| steps_of(&vault.conn, &sql))
    };

    let every_write = (0..EDGE_FIELDS)
        .flat_map(|field| [Write::Edge(field), Write::NoEdges(field)])
        .chain([Write::NewLine, Write::Text]);
    let grown: Vec<String> = every_write
        .filter_map(|write| {
            let [small, large] = steps(write, 500);
            eprintln!(
                "[upkeep] {write:?}: {small} steps at {} lines, {large} at {}",
                SIZES[0], SIZES[1]
            );
            (large > small + SLACK).then(|| format!("{write:?}: {small} -> {large}"))
        })
        .collect();
    assert!(
        grown.is_empty(),
        "VM steps of one write grow from {} to {} lines: {grown:?}",
        SIZES[0],
        SIZES[1]
    );

    proptest!(ProptestConfig::with_cases(64), |(write in writes(), line in 0..SIZES[0])| {
        let [small, large] = steps(write, line);
        prop_assert!(
            large <= small + SLACK,
            "VM steps of {write:?} on line {line}: {small} -> {large}"
        );
    });
    for vault in vaults {
        rt.block_on(vault.close());
    }
}
