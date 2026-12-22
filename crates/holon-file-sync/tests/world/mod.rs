//! The simulated world of the file sync core: disk, store, records, editors,
//! the driver of the real core, and the oracle.

pub mod calls;
pub mod case;
pub mod disk;
pub mod driver;
pub mod editors;
pub mod ends;
pub mod examples;
pub mod fault_cases;
pub mod format;
pub mod in_doubt;
pub mod last_save;
pub mod notices;
pub mod oracle;
mod org;
pub mod overs;
pub mod property;
pub mod quality;
pub mod records;
pub mod rest;
pub mod sides;
pub mod store;
pub mod unknown_end;
pub mod unsaved;
