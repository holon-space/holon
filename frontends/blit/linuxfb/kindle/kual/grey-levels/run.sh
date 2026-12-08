#!/bin/sh
# /mnt/us is mounted noexec, so the binary runs from /var/tmp.
set -eu
cd "$(dirname "$0")"
cp bin/grey-levels /var/tmp/grey-levels
chmod +x /var/tmp/grey-levels
/var/tmp/grey-levels /dev/fb0 /dev/input fonts/regular.ttf fonts/bold.ttf > grey-levels.log 2>&1
