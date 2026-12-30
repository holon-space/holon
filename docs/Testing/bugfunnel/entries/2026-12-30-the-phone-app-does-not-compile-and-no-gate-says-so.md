---
id: 2026-12-30-the-phone-app-does-not-compile-and-no-gate-says-so
date: 2026-12-30
gap: ENVIRONMENT
secondary: null
model: none
status: FIXED
summary: >-
  The Android app did not compile from main, and `just check-android` could not
  say so, because it stopped at its first command.
---

## Bug

A run of `just check-android` by hand on main ended with exit 101. Two faults,
one behind the other:

- `cargo ndk … check -p holon-turso` failed in the crate `branches`
- `cargo ndk … check -p holon-gpui --no-default-features --features mobile --lib`,
  which the recipe did not reach, failed in `holon-file-sync-ports`

## Root cause

- `branches` without its feature `std` calls `core::intrinsics::abort`, which the
  pinned nightly does not have. `holon-turso` turned `std` on only for its tests,
  so its library alone built without it. The same error is on record for
  30 November and 11 December.
- `rename2` in `crates/holon-file-sync-ports/src/disk.rs` serves Linux and
  Android and named its flags `libc::c_uint`. On Android `libc` has
  `RENAME_EXCHANGE` as a signed number. The code came to main on 28 December.

## Missing piece

Would the keystone have made the case? No: it is no interaction. Would an
invariant have gone red? No: the tests build for the Mac and for Linux, and the
code for Android is not in those builds.

No landing check compiled anything for Android. The recipe existed, but only
people ran it, and its first command was known to be red, so the second fault
stood behind the first.

## Remedy

- `holon-turso` has `branches` with `std` as a normal dependency, and `rename2`
  leaves the number type to `libc`.
- `check-android` is a step of every landing check, whatever the change touches:
  the second fault came through a crate that nobody counts as a phone crate.
  It runs before the long steps and ends the check when it is red.
- It compiles only. That the app starts and works on a phone is not shown.
