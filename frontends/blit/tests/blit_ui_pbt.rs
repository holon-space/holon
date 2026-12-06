//! blit composed windowed random runner — the blit sibling of the holon-tui
//! `tui_ui_pbt`: the wide-seeded `ComposedSut<WideE2E>` base rendered by the
//! blit frontend on a headless tree, gestures driven through the real
//! `TuiUserDriver`, ONE generated `E2ETransition` sequence from the windowed
//! alphabet, the full composed catalog checked every tick.
//!
//! `harness = false`. Run with: `cargo test -p holon-blit --test blit_ui_pbt`.
//! `PROPTEST_SEED`, `PBT_NUM_STEPS` and `HOLON_PBT_WEIGHTS` work as in
//! `frontends/tui/tests/tui_ui_pbt.rs`.
#![recursion_limit = "256"]

mod common;

fn main() {
    if holon_integration_tests::libtest_list::handled_list_protocol("blit_ui_pbt") {
        return;
    }
    common::pbt_main::run("blit_ui_pbt");
}
