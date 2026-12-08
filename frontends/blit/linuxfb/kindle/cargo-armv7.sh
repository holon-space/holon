#!/bin/sh
# Runs `cargo <args>` for armv7-unknown-linux-musleabihf (Kindle, cortex-a7):
# C code through armv7-cc (zig cc) and armv7-ar (zig ar), linking with rust-lld, static, NEON on.
# zig as the linker fails with a duplicate `_start` (zig's and Rust's crt1.o).
#   kindle/cargo-armv7.sh check -p blit-linuxfb --all-targets
#   kindle/cargo-armv7.sh build -p blit-linuxfb --release --example grey_levels
# Needs: rustup target armv7-unknown-linux-musleabihf, zig on PATH or $ZIG.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
if [ -z "${ZIG:-}" ]; then
    ZIG=$(command -v zig || true)
    [ -n "$ZIG" ] || { echo "cargo-armv7.sh: no zig on PATH; set ZIG" >&2; exit 2; }
fi
export ZIG
export CC_armv7_unknown_linux_musleabihf="$here/armv7-cc"
export AR_armv7_unknown_linux_musleabihf="$here/armv7-ar"
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER=rust-lld
export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_RUSTFLAGS="-C linker-flavor=ld.lld -C target-cpu=cortex-a7 -C target-feature=+neon,+crt-static"
exec cargo "$@" --target armv7-unknown-linux-musleabihf
