//! Holon's own places: blocks that stand below nothing without the page mark by
//! design, so no file holds them. Holon alone creates them.

use crate::EntityUri;
use crate::PROPOSALS_ROOT_ID;

/// The ids of all own places, each without its `block:` scheme.
pub const OWN_PLACES: [&str; 1] = [PROPOSALS_ROOT_ID];

pub fn is_own_place(id: &EntityUri) -> bool {
    OWN_PLACES
        .iter()
        .any(|place| *id == EntityUri::block(place))
}
