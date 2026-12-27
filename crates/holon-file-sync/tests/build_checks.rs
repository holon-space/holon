//! `just file-sync-core` builds five crates optimized. These tests assure that
//! the build still panics where an unoptimized one does. Not drawn: each asks
//! one question of the build, which has no input.
use std::hint::black_box;

#[test]
#[should_panic(expected = "already-schemed id")]
fn a_debug_assertion_of_holon_api_panics() {
    holon_api::EntityUri::block(black_box("block:a"));
}

#[test]
#[should_panic(expected = "attempt to add with overflow")]
fn an_overflow_panics() {
    black_box(black_box(u8::MAX) + black_box(1));
}
