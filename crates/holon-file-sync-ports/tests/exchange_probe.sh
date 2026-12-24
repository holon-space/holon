#!/bin/zsh
# exchange_probe.sh linux | android <serial>: runs exchange_probe.c on ext4, f2fs, vfat and overlay in docker, or on an Android device
set -e; cd ${0:A:h}
case $1 in
linux) docker run --rm --privileged -v $PWD:/src:ro debian:stable-slim sh -ec '
  apt-get -qq update >/dev/null; apt-get -qq install -y gcc libc6-dev e2fsprogs f2fs-tools dosfstools >/dev/null 2>&1
  gcc -Wall -o /probe /src/exchange_probe.c; set -- /tmp
  for fs in ext4 f2fs vfat; do truncate -s 128M /$fs.img; mkfs.$fs /$fs.img >/dev/null 2>&1; mkdir /m-$fs
    if mount -o loop /$fs.img /m-$fs; then set -- "$@" /m-$fs; else echo "NOT RUN $fs: this kernel cannot mount it"; fi; done
  /probe "$@"' ;;
android) cc=(~/Library/Android/sdk/ndk/*/toolchains/llvm/prebuilt/*/bin/aarch64-linux-android28-clang(Nn)); [[ -n $cc ]]
  $cc[-1] -static -Wall -o ${TMPDIR:-/tmp}/exchange_probe exchange_probe.c
  adb -s $2 push ${TMPDIR:-/tmp}/exchange_probe /data/local/tmp/ >/dev/null
  adb -s $2 shell 'mkdir -p /sdcard/Documents; /data/local/tmp/exchange_probe /data/local/tmp /sdcard/Documents; rm /data/local/tmp/exchange_probe; mount | grep -E " /data | /storage/emulated "' ;;
esac
