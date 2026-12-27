//! A write to one line costs the same in a vault eight times larger, upkeep of
//! every view of the product schema included. The lines below the changed line
//! cost only when the write changes their paths: a move or a delete.
//!
//! The oracle is the engine's VM step count, which is the same on each run.
//! Both vaults are made of equal trees, so a line has the same lines around it
//! in the small and in the large one.
//!
//! The foreign keys are off on this connection: the check of a delete reads
//! `block_raw` (#2574), which is no upkeep of a view.

use std::cell::Cell;

use holon_turso::schema_module::EdgeFieldDescriptor;
use holon_turso::schema_module::SchemaModule;
use holon_turso::schema_modules::BlockSchemaModule;
use proptest::prelude::*;

use crate::block_with_path_upkeep_scaling::block_id;
use crate::block_with_path_upkeep_scaling::exec;
use crate::block_with_path_upkeep_scaling::runtime;
use crate::block_with_path_upkeep_scaling::steps_of;
use crate::block_with_path_upkeep_scaling::vault;
use crate::warm_reboot_keeps_matviews::ensure_all;

const TREE: usize = 1000;
const FANOUT: usize = 8;
const SIZES: [usize; 2] = [TREE, 8 * TREE];
const EDGE_FIELDS: usize = 4;
/// Steps of a write that leaves the paths of the lines below alone.
const MOST: u64 = 6000;
/// Steps more for each line below that gets another path, or loses it.
const PER_LINE_MOVED: u64 = 450;
const PER_LINE_ORPHANED: u64 = 240;
/// The written ids sort at another place among more lines, which moves the
/// steps of the two vaults apart by this much.
const PERCENT_APART: u64 = 5;
/// A line above this one has as many lines that require it in both vaults.
const LINES: usize = TREE / 2;

#[derive(Debug, Clone, Copy)]
enum Write {
    /// A new target in this edge field.
    Edge(usize),
    /// Every target of this edge field taken away.
    NoEdges(usize),
    NewLine,
    Text,
    /// The line, with all below it, becomes a child of another root.
    Move,
    /// The line alone; those below it lose their root.
    Delete,
}

impl Write {
    fn most_steps(self, lines_below: u64) -> u64 {
        MOST + match self {
            Write::Move => PER_LINE_MOVED * lines_below,
            Write::Delete => PER_LINE_ORPHANED * lines_below,
            Write::Edge(_) | Write::NoEdges(_) | Write::NewLine | Write::Text => 0,
        }
    }
}

fn every_write() -> Vec<Write> {
    (0..EDGE_FIELDS)
        .flat_map(|field| [Write::Edge(field), Write::NoEdges(field)])
        .chain([Write::NewLine, Write::Text, Write::Move, Write::Delete])
        .collect()
}

fn parent(line: usize) -> Option<usize> {
    let in_tree = line % TREE;
    (in_tree != 0).then(|| line - in_tree + (in_tree - 1) / FANOUT)
}

fn lines_below(line: usize) -> u64 {
    (0..TREE)
        .filter(|&i| std::iter::successors(parent(i), |&p| parent(p)).any(|p| p == line))
        .count() as u64
}

/// The write, and the one that puts the line back. `serial` makes the written
/// value one the vault does not hold.
fn sql(
    write: Write,
    line: usize,
    serial: usize,
    fields: &[EdgeFieldDescriptor],
) -> (String, String) {
    let parent = parent(line).map_or("sentinel:no_parent".to_string(), block_id);
    let line = block_id(line);
    let edge = |field: usize| {
        let d = &fields[field];
        (&d.join_table, &d.source_col, &d.target_col)
    };
    match write {
        Write::Edge(field) => {
            let (table, source, target) = edge(field);
            (
                format!(
                    "INSERT INTO {table} ({source}, {target}) VALUES ('{line}', 'new:{serial}')"
                ),
                format!(
                    "DELETE FROM {table} WHERE {source} = '{line}' AND {target} = 'new:{serial}'"
                ),
            )
        }
        Write::NoEdges(field) => {
            let (table, source, target) = edge(field);
            (
                format!("DELETE FROM {table} WHERE {source} = '{line}'"),
                format!(
                    "INSERT INTO {table} ({source}, {target}) VALUES ('{line}', 'new:{serial}')"
                ),
            )
        }
        Write::NewLine => (
            format!(
                "INSERT INTO block_raw (id, parent_id, content) VALUES ('block:new-{serial}', '{line}', 'new')"
            ),
            format!("DELETE FROM block_raw WHERE id = 'block:new-{serial}'"),
        ),
        Write::Text => (
            format!("UPDATE block_raw SET content = 'text {serial}' WHERE id = '{line}'"),
            format!("UPDATE block_raw SET content = 'text' WHERE id = '{line}'"),
        ),
        Write::Move => (
            format!("UPDATE block_raw SET parent_id = 'block:other-root' WHERE id = '{line}'"),
            format!("UPDATE block_raw SET parent_id = '{parent}' WHERE id = '{line}'"),
        ),
        Write::Delete => (
            format!("DELETE FROM block_raw WHERE id = '{line}'"),
            format!(
                "INSERT INTO block_raw (id, parent_id, content) VALUES ('{line}', '{parent}', 'back {serial}')"
            ),
        ),
    }
}

#[test]
fn a_write_costs_the_same_in_a_larger_vault_and_with_more_lines_below() {
    let rt = runtime();
    let fields = BlockSchemaModule.edge_fields();
    assert_eq!(fields.len(), EDGE_FIELDS);
    let vaults = SIZES.map(|size| {
        rt.block_on(async {
            let vault = vault(&(0..size).map(parent).collect::<Vec<_>>()).await;
            ensure_all(&vault.handle).await;
            exec(
                &vault.conn,
                "INSERT INTO block_raw (id, parent_id, content) \
                 VALUES ('block:other-root', 'sentinel:no_parent', 'other')",
            );
            vault
        })
    });
    let serial = Cell::new(0);
    let steps = |write, line| {
        serial.set(serial.get() + 1);
        let (sql, back) = sql(write, line, serial.get(), &fields);
        vaults.each_ref().map(|vault| {
            let steps = steps_of(&vault.conn, &sql);
            exec(&vault.conn, &back);
            steps
        })
    };
    let fault = |write: Write, line: usize| {
        let at = steps(write, line);
        let below = lines_below(line);
        let most = write.most_steps(below);
        let [small, large] = at;
        let apart = small.abs_diff(large) * 100 > PERCENT_APART * small.max(large);
        eprintln!("[upkeep] {write:?}, {below} lines below: {at:?} steps at {SIZES:?} lines");
        (apart || at.iter().any(|&steps| steps > most)).then(|| {
            format!("{write:?} on line {line}, {below} below: {at:?} steps at {SIZES:?} lines, most {most}")
        })
    };

    let writes = every_write();
    let faults: Vec<String> = writes
        .iter()
        .flat_map(|&write| [400, 100, 10, 1, 0].map(|line| (write, line)))
        .filter_map(|(write, line)| fault(write, line))
        .collect();
    assert!(faults.is_empty(), "writes over their bound: {faults:#?}");

    proptest!(ProptestConfig::with_cases(128), |(kind in 0..writes.len(), line in 0..LINES)| {
        let fault = fault(writes[kind], line);
        prop_assert!(fault.is_none(), "{fault:?}");
    });
    for vault in vaults {
        rt.block_on(vault.close());
    }
}
