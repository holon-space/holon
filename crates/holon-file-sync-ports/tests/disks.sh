#!/bin/zsh
# disks.sh <test binary>: the exchange test on disk images of macOS; only APFS has the exchange
set -e; bin=$1; at=$(mktemp -d); list=()
trap 'for m in $at/*(N/); do hdiutil detach -quiet $m || true; done; rm -f $at/*.dmg; rmdir $at/*(N/) $at' EXIT
for fs in "APFS=exchanges" "Case-sensitive APFS=exchanges" "HFS+=refuses" "ExFAT=refuses" "MS-DOS=refuses"; do
  name=${${fs%=*}//[^A-Za-z]/}; mkdir $at/$name
  hdiutil create -quiet -size 64m -fs ${fs%=*} -volname HOLONTEST $at/$name.dmg
  hdiutil attach -quiet -nobrowse -mountpoint $at/$name $at/$name.dmg
  list+=("$at/$name=${fs#*=}")
done
HOLON_EXCHANGE_FOLDERS=${(j.:.)list} $bin the_exchange_on_each_disk --nocapture
