#!/usr/bin/env python3
"""Drive the Holon app on an Android emulator through every way in which Android
keeps, ends or replaces its window, and check that the app still works.

Run by hand, on an emulator only:

    scripts/android/window_lifecycle.py --serial emulator-5584 \\
        --package space.holon.gpui --out target/window-lifecycle [CASE ...]

Each case types "one" into a block, does its steps, and types "two". It passes
when the window is the expected one, nothing crashed, and the block's file holds
"anchoronetwo". A picture case compares the screen with the screen of a fresh
start under the same setting.
"""

import argparse
import dataclasses
import json
import re
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

ADB = Path.home() / "Library/Android/sdk/platform-tools/adb"
ACTIVITY = "dev.gpui.mobile.GpuiNativeActivity"
PAGE_FILE = "0 Window lifecycle.org"
PAGE = "block:window-lifecycle-page"
PAGE_ORG = "#+ID: window-lifecycle-page\n* anchor\n:PROPERTIES:\n:ID: window-lifecycle-block\n:END:\n"
CRASH = re.compile(r"PANIC at|panicked at|FATAL EXCEPTION|Fatal signal|must construct App|ANR in")
ENTERED = "android_main: entered"
# Where the block "anchor" is drawn at 420 dpi, in px.
BLOCK_AT = (280, 353)
STATUS_BAR_DP = 45
GESTURE_BAR_DP = 24
# Two fresh starts can draw the edges of the letters with colour values that differ by up to 4 of 255.
COLOUR_NOISE = 8

KEPT, NEW = "kept", "new"


@dataclasses.dataclass(frozen=True)
class Case:
    window: str
    steps: tuple
    before: tuple = ()
    picture: bool = False


class Device:
    def __init__(self, serial, package, out):
        self.serial, self.package, self.out = serial, package, out
        self.vault = f"/storage/emulated/0/Android/data/{package}/files/holon-pkm"
        self.keyboard = None
        self.rebooted = False
        if not serial.startswith("emulator-") or self.sh("getprop ro.kernel.qemu").strip() != "1":
            raise SystemExit(f"{serial} is not an emulator: this script changes settings and restarts the app")
        self.forward_mcp()

    def forward_mcp(self):
        port = self.adb("forward", "tcp:0", "tcp:8520").strip()
        self.mcp_url = f"http://127.0.0.1:{port}/mcp"

    def adb(self, *args, text=True):
        run = subprocess.run([ADB, "-s", self.serial, *args], capture_output=True, text=text, check=False)
        if run.returncode != 0:
            raise RuntimeError(f"adb {args}: exit {run.returncode}: {run.stderr}")
        return run.stdout

    def sh(self, command):
        return self.adb("shell", command)

    def pid(self):
        return self.sh(f"pidof {self.package} || true").strip()

    def focused(self):
        return f"{self.package}/" in "".join(
            line for line in self.sh("dumpsys window").splitlines() if "mCurrentFocus" in line
        )

    def launch(self):
        self.sh(
            "am start -W -a android.intent.action.MAIN -c android.intent.category.LAUNCHER "
            f"-n {self.package}/{ACTIVITY}"
        )

    def force_stop(self):
        self.sh(f"am force-stop {self.package}")

    def file(self):
        return self.sh(f"cat '{self.vault}/{PAGE_FILE}'")

    def log_since(self, mark):
        return self.adb("logcat", "-d", "-v", "time", "-T", mark).splitlines()

    def now(self):
        return self.sh("date '+%m-%d %H:%M:%S.000'").strip()

    def density(self):
        return int(re.findall(r"density: (\d+)", self.sh("wm density"))[-1])

    def screen(self):
        """The pixels between the status bar and the gesture bar, as (width, rows)."""
        raw = self.adb("exec-out", "screencap", text=False)
        width, height = (int.from_bytes(raw[i : i + 4], "little") for i in (0, 4))
        body = raw[len(raw) - width * height * 4 :]
        density = self.density()
        top, bottom = STATUS_BAR_DP * density // 160, height - GESTURE_BAR_DP * density // 160
        return width, [body[y * width * 4 : (y + 1) * width * 4] for y in range(top, bottom)]

    def save_screen(self, name):
        (self.out / f"{name}.png").write_bytes(self.adb("exec-out", "screencap", "-p", text=False))

    def mcp(self, tool, arguments):
        def post(body, session=None):
            headers = {
                "Content-Type": "application/json",
                "Accept": "application/json, text/event-stream",
                "Host": "127.0.0.1:8520",
            }
            if session:
                headers["mcp-session-id"] = session
            request = urllib.request.Request(self.mcp_url, json.dumps(body).encode(), headers)
            with urllib.request.urlopen(request, timeout=20) as reply:
                return reply.headers.get("mcp-session-id"), reply.read().decode()

        info = {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "window-lifecycle", "version": "0"}}
        session, _ = post({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": info})
        post({"jsonrpc": "2.0", "method": "notifications/initialized"}, session)
        _, raw = post({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": tool, "arguments": arguments}}, session)
        data = [line[5:] for line in raw.splitlines() if line.startswith("data:") and line[5:].strip()]
        reply = json.loads(data[0] if data else raw)
        if "error" in reply or reply["result"].get("isError"):
            raise RuntimeError(f"MCP {tool}: {json.dumps(reply)[:400]}")
        return reply["result"]


def wait_for(what, condition, timeout=20):
    end = time.monotonic() + timeout
    while not condition():
        if time.monotonic() > end:
            raise AssertionError(f"not within {timeout} s: {what}")
        time.sleep(0.25)


def boot(device):
    """Start the app and wait until its MCP server answers."""

    def answers():
        try:
            device.mcp("list_tables", {})
            return True
        except OSError:
            return False

    device.launch()
    wait_for("the app's window has the focus", device.focused)
    wait_for("the MCP server answers", answers, 40)


def open_page(device):
    device.mcp(
        "execute_operation",
        {"entity_name": "navigation", "operation": "focus", "params": {"region": "main", "block_id": PAGE}},
    )
    time.sleep(1.5)


def fresh_start(device):
    # The first start reports the lost undo history on the screen, the second has none to report.
    for _ in range(2):
        device.force_stop()
        boot(device)
    open_page(device)


def reset_page(device):
    device.force_stop()
    local = device.out / PAGE_FILE
    local.write_text(PAGE_ORG)
    device.adb("push", str(local), f"{device.vault}/")


def edit_block(device):
    scale = device.density() / 420
    device.sh(f"input tap {int(BLOCK_AT[0] * scale)} {int(BLOCK_AT[1] * scale)}")
    time.sleep(1)
    device.sh("input keyevent KEYCODE_MOVE_END")


def type_keys(device, word):
    """One key at a time: letters that come faster than the app saves them can change places."""
    for letter in word:
        device.sh(f"input text {letter}")
        time.sleep(0.5)


def file_holds(device, text):
    wait_for(f"the file holds {text!r}", lambda: text in device.file())


# --- steps -----------------------------------------------------------------


def shell(command, rest=2.0):
    def step(device):
        device.sh(command.format(package=device.package))
        time.sleep(rest)

    return step


def icon(device):
    device.launch()
    time.sleep(2)


def back_gesture(device):
    device.sh("input swipe 2 1200 700 1200 120")
    time.sleep(2)


def in_background(device):
    wait_for("the app is in the background", lambda: not device.focused())


def remove_task(device):
    tasks = re.findall(rf"\* Task\{{\S+ #(\d+) .*{re.escape(device.package)}", device.sh("dumpsys activity activities"))
    assert tasks, "the app has no task"
    device.sh(f"am stack remove {tasks[0]}")
    time.sleep(2)


def keyboard_shown(device):
    return "mInputShown=true" in device.sh("dumpsys input_method")


def keyboard_closes(device):
    wait_for("the keyboard is open", lambda: keyboard_shown(device))
    device.sh("input keyevent KEYCODE_BACK")
    wait_for("the keyboard is closed", lambda: not keyboard_shown(device))
    assert device.focused(), "Back closed the app together with the keyboard"


def hardware_keyboard(device):
    keys = [f"KEY_{c}" for c in "QWERTYUIOPASDFGHJKLZXCVBNM"] + ["KEY_ENTER", "KEY_SPACE"]
    register = {
        "id": 1, "command": "register", "name": "lifecycle keyboard", "vid": 0x18D1, "pid": 0x2C42, "bus": "bluetooth",
        "configuration": [{"type": "UI_SET_EVBIT", "data": ["EV_KEY"]}, {"type": "UI_SET_KEYBIT", "data": keys}],
    }
    device.keyboard = subprocess.Popen([ADB, "-s", device.serial, "shell", "uinput", "-"], stdin=subprocess.PIPE, text=True)
    device.keyboard.stdin.write(json.dumps(register) + "\n")
    device.keyboard.stdin.flush()
    wait_for("Android sees the keyboard", lambda: "lifecycle keyboard" in device.sh("dumpsys input"))
    time.sleep(2)


def unplug_keyboard(device):
    if device.keyboard:
        device.keyboard.stdin.close()
        device.keyboard.wait(timeout=10)
        device.keyboard = None
        time.sleep(2)


def restart_android(device):
    device.adb("reboot")
    device.adb("wait-for-device")
    wait_for("Android has started", lambda: device.sh("getprop sys.boot_completed").strip() == "1", 180)
    device.sh("input keyevent KEYCODE_MENU")
    device.forward_mcp()
    device.rebooted = True


CASES = {
    "home": Case(KEPT, (shell("input keyevent KEYCODE_HOME"), in_background, icon)),
    "dark-mode": Case(KEPT, (shell("cmd uimode night yes"),), picture=True),
    "font-size": Case(KEPT, (shell("settings put system font_scale 1.3"),), picture=True),
    "bold-text": Case(KEPT, (shell("settings put secure font_weight_adjustment 300"),), picture=True),
    "language": Case(KEPT, (shell("cmd locale set-app-locales {package} --locales ar"),), picture=True),
    "keyboard": Case(KEPT, (hardware_keyboard, unplug_keyboard)),
    "back-key": Case(KEPT, (keyboard_closes, shell("input keyevent KEYCODE_BACK"), in_background, icon)),
    "back-gesture": Case(KEPT, (keyboard_closes, back_gesture, in_background, icon)),
    "display-size": Case(NEW, (shell("wm density 480"),), picture=True),
    "recents": Case(NEW, (remove_task, icon)),
    # Android reads this setting only when it starts.
    "finish-activities": Case(
        NEW,
        (shell("input keyevent KEYCODE_HOME"), icon),
        before=(shell("settings put global always_finish_activities 1"), restart_android),
    ),
}


def saved_settings(device):
    """The commands that put every setting back that a case changes."""
    commands = [
        f"cmd uimode night {'yes' if 'yes' in device.sh('cmd uimode night') else 'no'}",
        f"cmd locale set-app-locales {device.package} --locales ''",
        "wm density reset",
    ]
    for table, key in (("system", "font_scale"), ("secure", "font_weight_adjustment"), ("global", "always_finish_activities")):
        value = device.sh(f"settings get {table} {key}").strip()
        commands.append(f"settings delete {table} {key}" if value == "null" else f"settings put {table} {key} {value}")
    return commands


def check(device, name, case):
    for step in case.before:
        step(device)
    reset_page(device)
    fresh_start(device)
    edit_block(device)
    type_keys(device, "one")
    file_holds(device, "anchorone")

    pid, mark = device.pid(), device.now()
    time.sleep(1)
    for step in case.steps:
        step(device)
    device.save_screen(f"{name}-after")

    log = device.log_since(mark)
    crashes = [line for line in log if CRASH.search(line)]
    assert not crashes, f"crashed: {crashes[0][:200]}"
    assert device.pid() == pid, f"the process changed: {pid} -> {device.pid()}"
    assert device.focused(), "the app has no window with the focus"
    entered = sum(ENTERED in line for line in log)
    assert (entered == 0) == (case.window == KEPT), f"expected the window to be {case.window}, {entered} new windows started"

    if case.window == NEW:
        edit_block(device)
    type_keys(device, "two")
    file_holds(device, "anchoronetwo")
    device.mcp("type_text", {"text": "three"})
    file_holds(device, "anchoronetwothree")

    if case.picture:
        # Eight pictures, because the caret of the open editor blinks.
        shown = pictures(device, 8)
        device.save_screen(f"{name}-running")
        fresh_start(device)
        (fresh,) = pictures(device, 1)
        device.save_screen(f"{name}-fresh")
        assert {width for width, _ in shown} == {fresh[0]}
        most, different = min(difference(rows, fresh[1]) for _, rows in shown)
        verdict = f"{different} rows differ from the screen of a fresh start, by at most {most} of 255"
        print(f"{name}: {verdict}", flush=True)
        assert most <= COLOUR_NOISE, verdict


def difference(shown, fresh):
    """The largest difference of one colour value, and the number of rows that differ."""
    rows = [(a, b) for a, b in zip(shown, fresh, strict=True) if a != b]
    return max((abs(p - q) for a, b in rows for p, q in zip(a, b, strict=True)), default=0), len(rows)


def pictures(device, count):
    """The page without the keyboard."""
    if keyboard_shown(device):
        device.sh("input keyevent KEYCODE_BACK")
    open_page(device)
    time.sleep(2)
    return [device.screen() for _ in range(count)]


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--serial", required=True)
    parser.add_argument("--package", required=True)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--times", type=int, default=2)
    parser.add_argument("cases", nargs="*", choices=[[], *CASES], metavar="CASE")
    args = parser.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)
    device = Device(args.serial, args.package, args.out)
    restore = saved_settings(device)
    failed = 0
    for name in args.cases or CASES:
        for run in range(1, args.times + 1):
            mark, verdict = device.now(), "PASS"
            try:
                check(device, f"{name}-{run}", CASES[name])
            except (AssertionError, RuntimeError, OSError) as error:
                verdict, failed = f"FAIL {error}", failed + 1
                device.save_screen(f"{name}-{run}-failed")
            finally:
                unplug_keyboard(device)
                for command in restore:
                    device.sh(command)
                if device.rebooted:
                    restart_android(device)
                    device.rebooted = False
            (args.out / f"{name}-{run}.logcat").write_text("\n".join(device.log_since(mark)))
            print(f"{name} {run}: {verdict}", flush=True)
    print(f"{failed} failed", flush=True)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
