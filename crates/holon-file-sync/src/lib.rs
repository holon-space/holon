//! The file sync core: it decides what a page file and the store owe each
//! other. It opens no file, no store and reads no clock; the shell carries out
//! what it decides, through the ports declared here.
//!
//! [`FileSync`] holds the net and says which [`Effect`]s are due.
//! [`carry_out`] runs one effect against the ports. A shell does nothing but
//! pass events in, run effects and pass their ends back.

pub mod decide;
pub mod file_port;
pub mod format;
mod job;
mod lines;
pub mod listing;
// Only its tests call it.
#[cfg_attr(not(test), expect(dead_code))]
mod moves;
pub mod net;
pub mod notice;
pub mod record;
pub mod run;
pub mod store_port;
pub mod types;

pub use decide::decide;
pub use lines::fields;
pub use net::Effect;
pub use net::Event;
pub use net::FileSync;
pub use net::Now;
pub use notice::Notice;
pub use run::Ports;
pub use run::carry_out;
