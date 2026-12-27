//! Counting for the measurement of #2564: what ran, how many rows, how long.
use std::sync::Mutex;

#[derive(Clone, Debug, Default)]
pub struct Rec {
    pub kind: &'static str,
    pub text: String,
    pub rows_read: u64,
    pub rows_written: u64,
    pub fullscan: u64,
    pub seeks: u64,
    pub insns: u64,
    pub ns: u64,
}

static LOG: Mutex<Vec<Rec>> = Mutex::new(Vec::new());

pub fn add(rec: Rec) {
    LOG.lock().unwrap().push(rec);
}

pub fn take() -> Vec<Rec> {
    std::mem::take(&mut *LOG.lock().unwrap())
}

pub fn fixed() -> bool {
    std::env::var("C2564_FIX").is_ok()
}
