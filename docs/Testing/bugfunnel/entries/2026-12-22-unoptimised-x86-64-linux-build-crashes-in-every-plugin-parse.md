---
id: 2026-12-22-unoptimised-x86-64-linux-build-crashes-in-every-plugin-parse
date: 2026-12-22
gap: ENVIRONMENT
secondary: null
model: none
status: FIXED
summary: >-
  On x86_64 Linux every unoptimised build crashes with SIGSEGV in the first
  plugin parse, so the Linux CI ends in a crash and not in a test verdict.
---

## Bug
- The Linux CI job "Rust Checks" was red on main; the plugin host tests and the keystone end with SIGSEGV on x86_64 Linux
- Found by main while moving test jobs to an x86_64 Linux machine (holon-work #2099)
- Three more Linux-only faults kept the same job red:
  - `frontends/blit` did not compile: its dev-dependency `winit` had no window system for Linux
  - clippy: `&mut size` in `libc::openpty` (`frontends/tui/tests/tui_process/mod.rs`), whose parameter is `*const winsize` on Linux
  - `logging::tests::rust_log_cannot_raise_the_capped_targets` fails when other tests share its process, which only the `cargo test` step of CI did

## Root cause
- The compiler makes wrong machine code for the `wasmi` interpreter loop at opt-level 0 on x86_64 (FastISel): a pointer register is set to 0 right before a read
  - https://github.com/llvm/llvm-project/issues/242844
  - https://github.com/rust-lang/rust/issues/165994
  - https://github.com/wasmi-labs/wasmi/issues/2061
- The `wasmi` profile entries in `Cargo.toml` build `wasmi` at level 3, but its generic code is compiled inside `holon-plugin-host`, at level 0
- Not hit: release builds. The Mac (aarch64) takes another code path

## Missing piece
- No local gate runs on x86_64 Linux: every gate runs on the aarch64 Mac, and the only Linux run was the CI job, which was red for other reasons too

## Remedy
- `[profile.dev.package.holon-plugin-host] opt-level = 1` in `Cargo.toml`, as a `shortcut:` until the pinned nightly has the LLVM fix
- `winit` gets the `wayland` feature; `openpty` takes `&raw mut size`
- The CI test step runs `cargo nextest run`, one process per test, as the local gates do
- Keystone repro: the keystone runs into the same SIGSEGV on x86_64 Linux at level 0; it cannot see the fault on the Mac. Parity work: test jobs on an x86_64 Linux machine
