#!/bin/sh
# Builds the grey_levels example for the Kindle and stages a KUAL extension
# folder at <out>/grey-levels; copy it to /mnt/us/extensions/ over USB.
#   kindle/stage-grey-levels.sh <out>
set -eu
[ $# -eq 1 ] || { echo "usage: stage-grey-levels.sh <out>" >&2; exit 2; }
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../../../.." && pwd)
target=${CARGO_TARGET_DIR:-$root/target}
"$here/cargo-armv7.sh" build -p blit-linuxfb --release --example grey_levels
out="$1/grey-levels"
mkdir -p "$out/bin" "$out/fonts"
cp "$here"/kual/grey-levels/* "$out/"
cp "$target/armv7-unknown-linux-musleabihf/release/examples/grey_levels" "$out/bin/grey-levels"
cp "$root/assets/fonts/DejaVuSans.ttf" "$out/fonts/regular.ttf"
cp "$root/assets/fonts/DejaVuSans.ttf" "$out/fonts/bold.ttf"
echo "staged $out"
