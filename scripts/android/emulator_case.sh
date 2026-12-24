#!/usr/bin/env bash
# Runs one window case on an emulator of a GitHub machine (Linux with KVM).
# Usage: emulator_case.sh <apk> <folder> <case>
# When the case cannot start, the last line of <folder>/setup.txt says why.
set -Eeuo pipefail
APK=$1 OUT=$2 CASE=$3
HERE=$(dirname "$0")
P=space.holon.gpui
VAULT=/storage/emulated/0/Android/data/$P/files/holon-pkm
IMAGE="system-images;android-36;google_apis;x86_64"
SERIAL=emulator-5584
A=("$ANDROID_HOME/platform-tools/adb" -s "$SERIAL")
export ANDROID_AVD_HOME=$HOME/.android/avd
mkdir -p "$OUT" "$ANDROID_AVD_HOME" ~/Library/Android
# window_lifecycle.py looks for adb where Android Studio puts it on a Mac.
ln -sfn "$ANDROID_HOME" ~/Library/Android/sdk

say() { echo "$(date -u +%T) $*" | tee -a "$OUT/setup.txt"; }
trap 'say "FAIL in line $LINENO: $BASH_COMMAND"' ERR
save() { # without an emulator, `adb logcat` waits for ever
  timeout 60 "${A[@]}" exec-out screencap -p >"$OUT/last.png" || true
  timeout 60 "${A[@]}" logcat -d -v time >"$OUT/whole.logcat" || true
}
trap save EXIT
within() { # <seconds> <what> <command...>
  local end=$((SECONDS + $1)) what=$2
  shift 2
  until "$@"; do
    [ $SECONDS -lt $end ] || { say "FAIL not in time: $what"; exit 1; }
    sleep 1
  done
}

echo 'KERNEL=="kvm", GROUP="kvm", MODE="0666", OPTIONS+="static_node=kvm"' | sudo tee /etc/udev/rules.d/99-kvm4all.rules
sudo udevadm control --reload-rules
sudo udevadm trigger --name-match=kvm
say "machine: $(nproc) processors, $(lscpu | sed -n 's/^Model name: *//p')"
packages() { # a download can break, then the next try starts from nothing
  rm -rf "$ANDROID_HOME/.temp" "$ANDROID_HOME/.downloadIntermediates"
  (yes || true) | "$ANDROID_HOME/cmdline-tools/latest/bin/sdkmanager" emulator platform-tools "$IMAGE" >/dev/null
}
packages || packages || packages
echo no | "$ANDROID_HOME/cmdline-tools/latest/bin/avdmanager" create avd -n cases -k "$IMAGE" -d pixel_7
CONFIG=$ANDROID_AVD_HOME/cases.avd/config.ini
sed -i -E '/^(hw\.keyboard|hw\.ramSize|hw\.lcd\.(width|height|density)) *=/d' "$CONFIG"
printf 'hw.keyboard=no\nhw.ramSize=4096\nhw.lcd.width=1080\nhw.lcd.height=2400\nhw.lcd.density=420\n' >>"$CONFIG"
nohup "$ANDROID_HOME/emulator/emulator" -avd cases -port "${SERIAL#emulator-}" -gpu swiftshader_indirect -no-window \
  -no-audio -no-boot-anim -no-snapshot -cores 4 >"$OUT/emulator.log" 2>&1 &
EMULATOR=$!
say "the emulator starts"
booted() {
  kill -0 "$EMULATOR" 2>/dev/null || { say "FAIL the emulator has ended: $(tail -n 1 "$OUT/emulator.log")"; exit 1; }
  [ "$("${A[@]}" shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = 1 ]
}
within 420 "Android has started" booted
"${A[@]}" shell settings put global hide_error_dialogs 1

# An x86 emulator has a PC keyboard of its own, so Android reports no change when the case "keyboard" connects one.
user_is() { [ "$("${A[@]}" shell id -u 2>/dev/null | tr -d '\r')" = "$1" ]; }
# adb goes away and comes back after a change of its user, sometimes two times.
becomes() { user_is "$2" || { "${A[@]}" "$1" || true; sleep 2; user_is "$2"; }; }
within 60 "adb is root" becomes root 0
"${A[@]}" shell 'cd /sys/bus/serio/drivers/atkbd && for d in serio*; do echo -n "$d" > unbind; done'
within 60 "adb is not root" becomes unroot 2000
no_keyboard() { [[ $("${A[@]}" shell am get-config) == *nokeys* ]]; }
within 30 "Android has no hardware keyboard" no_keyboard

# After its own start, and after the first start of an app, Android works for about a minute. In this time it can replace
# the window of the app, and it ends an app that answers no key for 5 s.
at_rest() {
  local first second
  for _ in 1 2 3 4; do
    first=$("${A[@]}" shell head -1 /proc/stat)
    sleep 5
    second=$("${A[@]}" shell head -1 /proc/stat)
    printf '%s\n%s\n' "$first" "$second" | awk '{ s = 0; for (i = 2; i <= 9; i++) s += $i; idle[NR] = $5; all[NR] = s }
      END { exit (idle[2] - idle[1]) <= 0.6 * (all[2] - all[1]) }' || return 1
  done
}
within 600 "Android is at rest after its start" at_rest

storage() { "${A[@]}" shell '[ -d /storage/emulated/0/Android/data ]'; }
within 120 "the storage is there" storage
"${A[@]}" install "$APK"
"${A[@]}" shell am start -W -n "$P/dev.gpui.mobile.GpuiNativeActivity"
vault() { "${A[@]}" shell "[ -d $VAULT ]"; }
within 120 "the app has started and made its vault" vault
sleep 5
"${A[@]}" shell am force-stop "$P"
within 600 "Android is at rest after the first start of the app" at_rest
say "Android is ready for the case $CASE"

trap - ERR
python3 -B "$HERE/github_cases.py" run "$SERIAL" "$P" "$OUT" "$CASE"
