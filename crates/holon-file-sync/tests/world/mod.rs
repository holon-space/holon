//! The simulated world of the file sync core: disk, store, records, editors,
//! the driver of the real core, and the oracle.

mod bases;
pub mod block_cases;
pub mod calls;
pub mod came;
pub mod case;
pub mod contents;
pub mod disk;
mod drawn_deletions;
pub mod driver;
pub mod editors;
pub mod ends;
pub mod examples;
pub mod fault_cases;
pub mod files;
pub mod format;
pub mod in_doubt;
pub mod last_save;
pub mod late_deletion;
pub mod lost_words;
mod no_file;
pub mod notices;
pub mod oracle;
mod org;
pub mod overs;
pub mod page_deleted;
mod pasted;
pub mod places;
pub mod property;
pub mod quality;
pub mod records;
pub mod rest;
pub mod sides;
pub mod store;
pub mod unknown_end;
pub mod unsaved;
mod words_back;
