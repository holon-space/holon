//! The real stores and the real disk behind the ports of `holon-file-sync`.

#![recursion_limit = "256"]

pub mod adapters;
#[cfg(unix)]
pub mod disk;
pub mod loro_store;
#[cfg(unix)]
mod open_files;
pub mod record_store;
pub mod sql_store;

use holon_api::ContentType;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::Expect;
use holon_file_sync::store_port::StoreChange;

/// See [`ContentType::parse_order_rank`]. A kind that cannot be read counts as
/// text: the read of its line refuses it.
fn order_rank(kind: Option<&str>) -> u8 {
    // ALLOW(ok): a kind that cannot be read counts as text, see above.
    let kind = kind.and_then(|kind| kind.parse().ok());
    kind.unwrap_or(ContentType::Text).parse_order_rank()
}

/// `write` gives its line the time of now as its last change. A write of the
/// value that the change expects there changes nothing.
fn moves_the_time(change: &StoreChange, write: &BlockWrite) -> bool {
    let is_there = change
        .expects
        .iter()
        .any(|(_, expect)| match (expect, write) {
            (
                Expect::Field {
                    block,
                    field,
                    value,
                },
                BlockWrite::SetField {
                    block: b,
                    field: f,
                    value: v,
                },
            ) => (block, field, value) == (b, f, v),
            (Expect::Place { block, place }, BlockWrite::Move { block: b, place: p }) => {
                (block, place) == (b, p)
            }
            _ => false,
        });
    let changes = planted_faults::fault!(
        "holon-file-sync-ports::a-line-written-with-its-own-text-gets-a-new-time",
        !is_there,
        true
    );
    planted_faults::fault!(
        "holon-file-sync-ports::a-changed-line-keeps-its-old-time",
        changes,
        false
    )
}
