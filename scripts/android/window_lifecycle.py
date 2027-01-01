#!/usr/bin/env python3
"""Drive the Holon app on an Android emulator through every way in which Android
keeps, ends or replaces its window, and check that the app still works.

Run by hand, on an emulator only:

    scripts/android/window_lifecycle.py --serial emulator-5584 \\
        --package space.holon.gpui --out target/window-lifecycle [CASE ...]

Each case types "one" into a block, does its steps, and types "two". It passes
when the window is the expected one, nothing crashed, and the block's file holds
"anchoronetwo". A setting must reach the app: the case first sets another value,
and fails when Android reports no change. A new window must also join the
running session, open the keyboard, and paste what the ended window copied. A
picture case compares the screen with the screen of a fresh start under the same
setting.

Android can end the process of a removed task after about one second. "recents"
makes sure of that and wants a new process with its own session.
"recents-at-once" taps the icon before, and wants a new window in the same
process.

"tap-after-back", "tap-while-typing" and "enter" check the keyboard in the same
window; the last two change the block on purpose and type no "two".
"""

import argparse
import dataclasses
import itertools
import json
import re
import socket
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

ADB = Path.home() / "Library/Android/sdk/platform-tools/adb"
ACTIVITY = "dev.gpui.mobile.GpuiNativeActivity"
PAGE_FILE = "0 Window lifecycle.org"
PAGE = "block:window-lifecycle-page"
PAGE_ORG = "#+ID: window-lifecycle-page\n* anchor\n:PROPERTIES:\n:ID: {block}\n:END:\n"
CRASH = re.compile(r"PANIC at|panicked at|FATAL EXCEPTION|Fatal signal|must construct App|ANR in")
ENTERED = "android_main: entered"
STARTED, JOINED = "join_or_boot: started", "join_or_boot: joined"
# Where the block "anchor" is drawn at 420 dpi, in px.
BLOCK_AT = (280, 353)
STATUS_BAR_DP = 45
GESTURE_BAR_DP = 24
# Two fresh starts can draw the edges of the letters with colour values that differ by up to 4 of 255.
COLOUR_NOISE = 8
# The caret of the open editor blinks, so every second picture shows it, by chance. All of 20: one time in a million.
MOST_PICTURES = 20

PROBE_LETTERS = "bcdfghjklmpq"

KEPT, NEW, NEW_PROCESS = "kept", "new", "new in a new process"
# Below 500 ms the app takes a touch for a tap, above for a long press.
MOST_HELD_MS = 300
# More than a third of the rounds not counted: the emulator is no judge.
MOST_NOT_COUNTED = 3


@dataclasses.dataclass(frozen=True)
class Case:
    window: str
    steps: tuple
    before: tuple = ()
    picture: bool = False
    typed_after: bool = True


class Device:
    def __init__(self, serial, package, out):
        self.serial, self.package, self.out = serial, package, out
        self.vault = f"/storage/emulated/0/Android/data/{package}/files/holon-pkm"
        self.block = None
        self.plugged = None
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

    def touch(self, x, y):
        """A finger down and up at pixel (x, y) through the emulator's touch screen, over one console connection.
        `event mouse <x> <y> <device> <buttonstate>`, device 0 = touch screen: the console's own help, emulator 36.6.
        Returns how long the finger was down, in ms."""
        with socket.create_connection(("127.0.0.1", int(self.serial.removeprefix("emulator-"))), timeout=10) as connection:
            console = connection.makefile("rwb", buffering=0)

            def say(line=None):
                name = "auth" if (line or "").startswith("auth ") else line or "greeting"
                if line is not None:
                    console.write(f"{line}\n".encode())
                while (raw := console.readline()) and (answer := raw.decode().strip()) != "OK":
                    if answer.startswith("KO"):
                        raise RuntimeError(f"emulator console, {name}: {answer}")
                if not raw:
                    raise RuntimeError(f"emulator console, {name}: the connection closed")

            say()
            token = Path.home() / ".emulator_console_auth_token"
            if token.exists() and token.read_text().strip():
                say(f"auth {token.read_text().strip()}")
            down = time.monotonic()
            say(f"event mouse {x} {y} 0 1")
            say(f"event mouse {x} {y} 0 0")
            return (time.monotonic() - down) * 1000

    def pid(self):
        return self.sh(f"pidof {self.package} || true").strip()

    def focused(self):
        return f"{self.package}/" in "".join(
            line for line in self.sh("dumpsys window").splitlines() if "mCurrentFocus" in line
        )

    def configuration(self):
        """What Android last reported to the app's window, without its sequence numbers."""
        record = rf"\* Hist [^\n]*{re.escape(self.package)}/.*?mLastReportedConfigurations:\n([^\n]*\n[^\n]*)"
        reported = re.search(record, self.sh("dumpsys activity activities"), re.DOTALL)
        return re.sub(r" a?s\.\d+", "", reported[1]) if reported else ""

    def launch(self, first=""):
        self.sh(
            f"{first}am start -W -a android.intent.action.MAIN -c android.intent.category.LAUNCHER "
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


def happens(condition, timeout):
    end = time.monotonic() + timeout
    while not condition():
        if time.monotonic() > end:
            return False
        time.sleep(0.25)
    return True


def wait_for(what, condition, timeout=20):
    if not happens(condition, timeout):
        raise AssertionError(f"not within {timeout} s: {what}")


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
    asked = time.monotonic()
    device.mcp(
        "execute_operation",
        {"entity_name": "navigation", "operation": "focus", "params": {"region": "main", "block_id": PAGE}},
    )
    block_is_on_screen(device)
    print(f"the page is on the screen after {time.monotonic() - asked:.1f} s", flush=True)


def block_is_on_screen(device):
    """Wait until the app has drawn the block where the script taps."""
    x, y = (at / (420 / 160) for at in BLOCK_AT)
    drawn = re.compile(rf"{device.block}\s+x=(\S+) y=(\S+) w=(\S+) h=(\S+) visible")

    def under_the_tap():
        report = device.mcp("describe_ui", {"block_id": PAGE})["content"][0]["text"]
        rects = (map(float, found) for found in drawn.findall(report))
        return any(left <= x <= left + width and top <= y <= top + height for left, top, width, height in rects)

    wait_for("the block is on the screen", under_the_tap, 60)


def fresh_start(device):
    # The first start reports the lost undo history on the screen, the second has none to report.
    for _ in range(2):
        device.force_stop()
        boot(device)
    open_page(device)


def reset_page(device):
    device.force_stop()
    # A new id each time: the clipboard can still hold the id of an earlier run.
    device.block = f"window-lifecycle-{int(time.time())}"
    local = device.out / PAGE_FILE
    local.write_text(PAGE_ORG.format(block=device.block))
    device.adb("push", str(local), f"{device.vault}/")


class NotCounted(Exception):
    """Android held the finger down so long that the app may take the tap for a long press: no verdict on the app."""


# One MotionEvent line of the RecentQueue of `dumpsys input` (AOSP EventEntry.cpp; newer builds write "ns").
MOTION = re.compile(r"MotionEvent\(.*?eventTime=(\d+)(?:ns)?\b.*?action=(DOWN|UP)\b")


def hold_ms(device):
    """How long the last finger was down, from the times that Android recorded; None when the dump hides them."""
    lines = device.sh("dumpsys input").splitlines()
    starts = [k for k, line in enumerate(lines) if line.strip().startswith("RecentQueue:")]
    assert starts, "dumpsys input has no RecentQueue"
    head = lines[starts[0]]

    def indent(line):
        return len(line) - len(line.lstrip())

    queue = list(itertools.takewhile(lambda line: indent(line) > indent(head), lines[starts[0] + 1 :]))
    times = {action: int(found) for found, action in (m.groups() for m in map(MOTION.search, queue) if m)}
    if set(times) != {"DOWN", "UP"}:
        print(f"RecentQueue: {(queue or [head])[0].strip()[:160]}", flush=True)
        return None
    if times["UP"] < times["DOWN"]:
        raise RuntimeError(f"Android recorded the UP of the tap before its DOWN: {times}")
    return (times["UP"] - times["DOWN"]) / 1e6


def tap_block(device):
    """A finger that does not wait for the app. `input tap` sends UP only when the app has read DOWN, and with slow
    frames the app sees a long press; here UP is a command of its own and queues while DOWN still waits.
    `event mouse` of the emulator console is no finger: Android takes it for a stylus."""
    block_is_on_screen(device)
    scale = device.density() / 420
    x, y = int(BLOCK_AT[0] * scale), int(BLOCK_AT[1] * scale)
    if getattr(device, "console", False):
        print(f"tap at {x},{y} by the console: {device.touch(x, y):.0f} ms over the socket", flush=True)
    else:
        device.sh(f"input motionevent DOWN {x} {y} & sleep 0.08; input motionevent UP {x} {y}; wait")
    held = hold_ms(device)
    if held is None:
        print(f"tap at {x},{y}: hold unknown", flush=True)
        return
    print(f"tap at {x},{y}: the finger was down for {held:.0f} ms", flush=True)
    if held > MOST_HELD_MS:
        raise NotCounted(f"the finger was down for {held:.0f} ms: the app may take it for a long press")


def setup_tap(device):
    """A tap that prepares a case; Android holding it too long does not count, so it is done again, at most twice."""
    for again in range(3):
        try:
            return tap_block(device)
        except NotCounted as error:
            if again == 2:
                raise RuntimeError(f"a tap that prepares the case, three times: {error}") from None
            print(f"the tap is done again: {error}", flush=True)


def edit_block(device):
    """Open the block's editor with the caret at the end, and wait until the keyboard types into it."""
    setup_tap(device)
    wait_for("the keyboard is open", lambda: keyboard_shown(device))
    device.sh("input keyevent KEYCODE_MOVE_END")
    letters_arrive(device)


def headline(device):
    found = re.findall(r"^\* (.*)$", device.file(), re.MULTILINE)
    assert len(found) == 1, f"the page has {len(found)} blocks: {found}"
    return found[0]


def letters_arrive(device):
    """Type letters until one arrives, then delete them. Android shows the keyboard before the keyboard has its
    connection to the editor, and drops the letters that come between."""
    before = headline(device)

    def arrived():
        text = headline(device)
        assert text.startswith(before), f"block {device.block}: a letter is not at the end: {before!r} -> {text!r}"
        return text[len(before) :]

    for presses, letter in enumerate(PROBE_LETTERS, 1):
        device.sh(f"input text {letter}")
        if happens(arrived, 5):
            break
    else:
        raise AssertionError(f"block {device.block}: no letter arrived after {presses} presses in {5 * presses} s")
    # The letters pressed after the one that arrived can still be on their way, the last one comes last.
    wait_for("the last letter is in the file", lambda: letter in arrived())
    letters = arrived()
    device.sh("input keyevent" + " KEYCODE_DEL" * len(letters))
    file_holds(device, before)
    print(f"the keyboard types into the block: {presses - len(letters)} of {presses} presses lost", flush=True)


def copy_block_id(device):
    """Fill the clipboard from the block's menu: the emulator loses its GPU when the app draws a text selection."""
    x, y = (int(at * device.density() / 420) for at in BLOCK_AT)
    device.sh(f"input swipe {x} {y} {x} {y} 900")
    time.sleep(1)
    device.mcp("click", {"entity_id": f"editor-menu-copy-block-id-block:{device.block}"})
    time.sleep(1)


def type_keys(device, word):
    """One key at a time: letters that come faster than the app saves them can change places."""
    for letter in word:
        device.sh(f"input text {letter}")
        time.sleep(0.5)


def file_holds(device, text):
    wait_for(f"the file holds {text!r}", lambda: f"* {text}\n" in device.file())


# --- steps -----------------------------------------------------------------


def shell(command, rest=2.0):
    def step(device):
        device.sh(command.format(package=device.package))
        time.sleep(rest)

    return step


def changing(step):
    """The step, with the check that Android reported another configuration to the app."""

    def checked(device):
        before = device.configuration()
        assert before, "Android reported no configuration to the app"
        step(device)
        wait_for("Android reports another configuration to the app", lambda: device.configuration() not in ("", before))
        after = device.configuration()
        old, new = (" ".join(word for word in one.split() if word not in other.split()) for one, other in ((before, after), (after, before)))
        print(f"Android reported to the app: {old or '-'} -> {new or '-'}", flush=True)

    return checked


def icon(device):
    device.launch()
    time.sleep(2)


def in_background(device):
    wait_for("the app is in the background", lambda: not device.focused())


def window_ended(device):
    def ended():
        record = re.search(rf"\* Hist .*{re.escape(device.package)}/.*?state=(\w+)", device.sh("dumpsys activity activities"), re.DOTALL)
        return record is None or record[1] == "DESTROYED"

    wait_for("Android has ended the window", ended)


def remove_command(device):
    tasks = re.findall(rf"\* Task\{{\S+ #(\d+) .*{re.escape(device.package)}", device.sh("dumpsys activity activities"))
    assert tasks, "the app has no task"
    return f"am stack remove {tasks[0]}"


def remove_task(device):
    def ended():
        # Android does not always end the process of a removed task by itself.
        device.sh(f"am kill {device.package}")
        return not device.pid()

    device.sh(remove_command(device))
    wait_for("Android has ended the process", ended)


def remove_task_and_tap_icon(device):
    device.launch(first=f"{remove_command(device)}; ")
    time.sleep(2)


def keyboard_shown(device):
    said = device.sh("dumpsys input_method")
    assert "mInputShown=" in said, "dumpsys input_method names no mInputShown: the state of the keyboard is unknown"
    return "mInputShown=true" in said


def keyboard_closes(device):
    wait_for("the keyboard is open", lambda: keyboard_shown(device))
    device.sh("input keyevent KEYCODE_BACK")
    wait_for("the keyboard is closed", lambda: not keyboard_shown(device))
    assert device.focused(), "Back closed the app together with the keyboard"


ROUNDS = 10


def restart_editor(device):
    """A new process, with the caret in no line: the next tap is a focus gain, which opens the keyboard also where
    a tap into the line that holds the caret does not."""
    fresh_start(device)
    edit_block(device)


def rounds(what, one):
    """All ROUNDS rounds of `one`. A round after a failed or not counted one starts from `restart_editor`: that round
    can leave the keyboard closed, where Back would send the app to the background, or a menu open. Over NOT_COUNTED
    rounds that Android held too long, the emulator is no judge."""

    def step(device):
        passed, counted, first, bad = 0, 0, None, False
        for n in range(1, ROUNDS + 1):
            if bad:
                print(f"{what}, round {n}: starts from a new process", flush=True)
                restart_editor(device)
            try:
                one(device, n)
                passed, counted, bad = passed + 1, counted + 1, False
                print(f"{what}, round {n}: PASS", flush=True)
            except NotCounted as error:
                bad = True
                print(f"{what}, round {n}: NOT COUNTED {error}", flush=True)
            except AssertionError as error:
                if first is None:
                    device.save_screen(f"first-failed-round-{n}")
                counted, first, bad = counted + 1, first or error, True
                print(f"{what}, round {n}: FAIL {error}", flush=True)
        not_counted = ROUNDS - counted
        verdict = f"{what}: {passed} of {counted} counted rounds passed, {not_counted} not counted"
        print(verdict, flush=True)
        assert passed == counted and not_counted <= MOST_NOT_COUNTED, f"{verdict}; the first that failed: {first}"

    return step


# Who asks for the keyboard, and what Android answers. Only these lines: the rest of the log can hold page text.
KEYBOARD_LOG = re.compile(r"(show|hide)_keyboard_android|ImeTracker.*: on(Request(Show|Hide)|Shown|Hidden|Failed|Cancelled)\b")


def by_console(one):
    """`one`, with its taps through the emulator console's touch screen."""

    def run(device, n):
        device.console = True
        try:
            one(device, n)
        finally:
            device.console = False

    return run


def keyboard_again(device, n):
    """Back closes the keyboard and leaves the caret in the line. A tap into the same line must bring it back."""
    tap_block(device)
    keyboard_closes(device)
    mark = device.now()
    tap_block(device)
    opened = happens(lambda: keyboard_shown(device), 20)
    log = [line for line in device.log_since(mark) if KEYBOARD_LOG.search(line)]
    if n == 1:
        for line in log or ["no line: nobody asked for the keyboard, and Android said nothing"]:
            print(f"the log of the tap after Back: {line}", flush=True)
    if not opened:
        asked = any("show_keyboard_android" in line for line in log)
        raise AssertionError(f"the tap into the same line opened no keyboard within 20 s; the app {'asked' if asked else 'did not ask'} for it")


def letters_around_a_tap(device, n):
    """Type, tap into the same line in the middle of its word ("anchor" lies under BLOCK_AT), type on: no letter may
    be lost. `input text` sends key events and does not use the soft keyboard's own text path (commitText), so this
    case does not prove that path."""
    wait_for("the keyboard is open", lambda: keyboard_shown(device))
    device.sh("input keyevent KEYCODE_MOVE_END")
    before = headline(device)
    type_keys(device, "bcd")
    tap_block(device)
    type_keys(device, "fgh")
    want = sorted(before + "bcdfgh")
    happens(lambda: len(headline(device)) >= len(want), 20)
    text = headline(device)
    assert sorted(text) == want, f"{before!r}, then bcd, a tap and fgh, gave {text!r}"
    # bcd went to the end; a tap that the app took moved the caret, so fgh stands inside a word of `before`.
    at = [k for k in range(1, len(before)) if text == before[:k] + "fgh" + before[k:] + "bcd" and before[k - 1 : k + 1].isalpha()]
    assert at, f"the tap moved the caret into no word: {before!r}, then bcd, a tap and fgh, gave {text!r}"
    assert keyboard_shown(device), "the keyboard went"


def enter_keeps_the_keyboard(device):
    """Enter makes a new line, and the keyboard stays open for 3 s."""

    def lines():
        return len(re.findall(r"(?m)^\*+(?: |$)", device.file()))

    before = lines()
    device.sh("input keyevent KEYCODE_ENTER")
    wait_for("the file has a new line", lambda: lines() == before + 1)
    end = time.monotonic() + 3
    while time.monotonic() < end:
        assert keyboard_shown(device), "the keyboard went after Enter"
        time.sleep(0.25)


def send(device, *commands):
    device.plugged.stdin.write("".join(json.dumps({"id": 1, **command}) + "\n" for command in commands))
    device.plugged.stdin.flush()


def plug_in(device, name, bus, codes, **more):
    """Give Android another input device, until `unplug`."""
    configuration = [{"type": f"UI_SET_{kind}BIT", "data": data} for kind, data in codes.items()]
    device.plugged = subprocess.Popen([ADB, "-s", device.serial, "shell", "uinput", "-"], stdin=subprocess.PIPE, text=True)
    send(device, {"command": "register", "name": name, "vid": 0x18D1, "pid": 0x2C42, "bus": bus, "configuration": configuration, **more})
    wait_for(f"Android sees the {name}", lambda: name in device.sh("dumpsys input"))
    time.sleep(2)


def unplug(device):
    if device.plugged:
        device.plugged.stdin.close()
        device.plugged.wait(timeout=10)
        device.plugged = None
        time.sleep(2)


def hardware_keyboard(device):
    keys = [f"KEY_{c}" for c in "QWERTYUIOPASDFGHJKLZXCVBNM"] + ["KEY_ENTER", "KEY_SPACE"]
    plug_in(device, "lifecycle keyboard", "bluetooth", {"EV": ["EV_KEY"], "KEY": keys})


def back_gesture(device):
    """Swipe with a finger from the left edge. `input swipe` does not do: it waits for the app after each event, and
    Android drops a back gesture whose first move comes more than 250 ms after the touch. The finger stays plugged in,
    because Android cancels the gesture when the device goes before it has read the end of the touch."""
    largest = {"ABS_MT_SLOT": 9, "ABS_MT_TRACKING_ID": 9, "ABS_MT_POSITION_X": 1079, "ABS_MT_POSITION_Y": 2399}
    axes = [
        {"code": axis, "info": {"value": 0, "minimum": 0, "maximum": most, "fuzz": 0, "flat": 0, "resolution": 0}}
        for axis, most in largest.items()
    ]
    codes = {"EV": ["EV_KEY", "EV_ABS"], "KEY": ["BTN_TOUCH"], "ABS": list(largest), "PROP": ["INPUT_PROP_DIRECT"]}
    plug_in(device, "lifecycle finger", "virtual", codes, abs_info=axes)

    def report(**values):
        events = [word for code, value in values.items() for word in ("EV_KEY" if code == "BTN_TOUCH" else "EV_ABS", code, value)]
        return {"command": "inject", "events": [*events, "EV_SYN", "SYN_REPORT", 0]}

    pause = {"command": "delay", "duration": 20}
    moves = [command for x in range(35, 701, 35) for command in (pause, report(ABS_MT_POSITION_X=x))]
    send(
        device,
        {"command": "updateTimeBase"},
        report(ABS_MT_TRACKING_ID=1, BTN_TOUCH=1, ABS_MT_POSITION_X=2, ABS_MT_POSITION_Y=1200),
        *moves,
        pause,
        report(ABS_MT_TRACKING_ID=-1, BTN_TOUCH=0),
    )


def keyboard_gone(device):
    wait_for("Android no longer sees the keyboard", lambda: "lifecycle keyboard" not in device.sh("dumpsys input"))


def restart_android(device):
    # Android writes a changed setting to disk up to two seconds after the command.
    time.sleep(3)
    boot = "cat /proc/sys/kernel/random/boot_id"
    old = device.sh(boot)
    device.adb("reboot")

    def restarted():
        # The old Android still answers for a moment, and then nothing does.
        try:
            return device.sh(boot) != old and device.sh("getprop sys.boot_completed").strip() == "1"
        except RuntimeError:
            return False

    def at_rest():
        def times():
            return [int(ticks) for ticks in device.sh("head -1 /proc/stat").split()[1:]]

        first = times()
        time.sleep(2)
        spent = [b - a for a, b in zip(first, times(), strict=True)]
        return spent[3] > 0.6 * sum(spent)

    wait_for("Android has started again", restarted, 180)
    wait_for("the storage is there", lambda: device.sh(f"[ -d {device.vault} ] && echo yes || true").strip() == "yes", 60)
    device.sh("input keyevent KEYCODE_MENU")
    wait_for("Android is at rest", at_rest, 180)
    device.forward_mcp()
    device.rebooted = True


def setting(window, value, other):
    """Give Android the setting `value` while the app runs, after a start with the setting `other`."""
    return Case(window, (changing(shell(value)),), before=(shell(other),), picture=True)


CASES = {
    "home": Case(KEPT, (shell("input keyevent KEYCODE_HOME"), in_background, icon)),
    "dark-mode": setting(KEPT, "cmd uimode night yes", "cmd uimode night no"),
    "font-size": setting(KEPT, "settings put system font_scale 1.3", "settings put system font_scale 1.0"),
    "bold-text": setting(KEPT, "settings put secure font_weight_adjustment 300", "settings put secure font_weight_adjustment 0"),
    "language": setting(KEPT, "cmd locale set-app-locales {package} --locales ar", "cmd locale set-app-locales {package} --locales en-US"),
    "keyboard": Case(KEPT, (changing(hardware_keyboard), unplug, keyboard_gone)),
    "back-key": Case(KEPT, (keyboard_closes, shell("input keyevent KEYCODE_BACK"), in_background, icon)),
    "back-gesture": Case(KEPT, (keyboard_closes, back_gesture, in_background, unplug, icon)),
    # The last tap leaves the caret where it hit the block; the frame types "two" at the end.
    "tap-after-back": Case(KEPT, (rounds("the keyboard again", keyboard_again), shell("input keyevent KEYCODE_MOVE_END"))),
    # Android takes the console's touch for a stylus unless handwriting is off; it is set before the app starts.
    "tap-after-back-console": Case(
        KEPT,
        (rounds("the keyboard again by the console", by_console(keyboard_again)), shell("input keyevent KEYCODE_MOVE_END")),
        before=(shell("settings put secure stylus_handwriting_enabled 0"),),
    ),
    "tap-while-typing": Case(KEPT, (rounds("letters around a tap", letters_around_a_tap),), typed_after=False),
    "enter": Case(KEPT, (enter_keeps_the_keyboard,), typed_after=False),
    "display-size": setting(NEW, "wm density 480", "wm density reset"),
    "recents": Case(NEW_PROCESS, (remove_task, icon)),
    "recents-at-once": Case(NEW, (remove_task_and_tap_icon,)),
    # Android reads this setting only when it starts.
    "finish-activities": Case(
        NEW,
        (shell("input keyevent KEYCODE_HOME"), window_ended, icon),
        before=(shell("settings put global always_finish_activities 1"), restart_android),
    ),
}


def saved_settings(device):
    """The commands that put every setting back that a case changes."""
    night = re.search(r"Night mode: (\w+)", device.sh("cmd uimode night"))[1]
    locales = re.search(r"are \[(.*)\]", device.sh(f"cmd locale get-app-locales {device.package}"))[1]
    density = re.search(r"Override density: (\d+)", device.sh("wm density"))
    commands = [
        f"cmd uimode night {night}",
        f"cmd locale set-app-locales {device.package} --locales '{locales}'",
        f"wm density {density[1] if density else 'reset'}",
    ]
    for table, key in (("system", "font_scale"), ("secure", "font_weight_adjustment"), ("global", "always_finish_activities"), ("secure", "stylus_handwriting_enabled")):
        value = device.sh(f"settings get {table} {key}").strip()
        commands.append(f"settings delete {table} {key}" if value == "null" else f"settings put {table} {key} {value}")
    return commands


def log_without_crash(device, mark):
    log = device.log_since(mark)
    crashes = [line for line in log if CRASH.search(line)]
    assert not crashes, f"crashed: {crashes[0][:200]}"
    return log


def window_in_front(device, mark, new):
    """Wait until the app's window has the focus, and with `new` until a new window has started."""

    def there():
        log = log_without_crash(device, mark)
        return device.focused() and (not new or any(ENTERED in line for line in log))

    wait_for(f"the app's {'new ' if new else ''}window has the focus", there)


def sessions(device, mark, windows):
    """Wait until each new window has its session. Returns how many windows started one and how many joined one."""

    def counts():
        log = log_without_crash(device, mark)
        return [sum(text in line for line in log) for text in (STARTED, JOINED)]

    wait_for("each new window starts or joins a session", lambda: sum(counts()) >= windows, 60)
    return counts()


def check(device, name, case):
    for step in case.before:
        step(device)
    reset_page(device)
    fresh_start(device)
    edit_block(device)
    type_keys(device, "one")
    file_holds(device, "anchorone")
    if case.window == NEW:
        copy_block_id(device)

    pid, mark = device.pid(), device.now()
    time.sleep(1)
    for step in case.steps:
        step(device)
    device.save_screen(f"{name}-after")

    window_in_front(device, mark, new=case.window != KEPT)
    log = log_without_crash(device, mark)
    ended = any(f"Killing {pid}:{device.package}/" in line for line in log)
    assert ended == (case.window == NEW_PROCESS), "Android ended the process first" if ended else "Android did not end the process"
    assert device.pid() and (device.pid() != pid) == ended, f"the process: {pid} -> {device.pid()}"
    entered = sum(ENTERED in line for line in log)
    assert (entered == 0) == (case.window == KEPT), f"expected the window to be {case.window}, {entered} new windows started"
    started, joined = sessions(device, mark, entered)
    print(f"process {pid} -> {device.pid()}, new windows: {entered}, sessions started: {started}, joined: {joined}", flush=True)
    assert (started, joined) == ((1, 0) if ended else (0, entered)), f"{entered} new windows: {started} started a session, {joined} joined it"
    if not case.typed_after:
        return
    if case.window != KEPT:
        edit_block(device)
    type_keys(device, "two")
    file_holds(device, "anchoronetwo")
    device.mcp("type_text", {"text": "three"})
    file_holds(device, "anchoronetwothree")
    if case.window == NEW:
        device.mcp("type_text", {"text": "v", "modifiers": ["ctrl"]})
        file_holds(device, f"anchoronetwothree{device.block}")
        # An open editor breaks a line that just fits earlier than the read view: keep the picture to one line.
        device.sh("input keyevent" + " KEYCODE_DEL" * len(device.block))
        file_holds(device, "anchoronetwothree")

    if case.picture:
        shown = pictures(device, MOST_PICTURES)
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


def only_a_caret_apart(last, shown, density):
    """The caret of the open editor blinks for ever. It is 2 x 17 dp large."""
    if (last[0], len(last[1])) != (shown[0], len(shown[1])):
        return False
    rows = list(zip(last[1], shown[1], strict=True))
    changed = [y for y, (a, b) in enumerate(rows) if a != b]
    if not changed:
        return True
    if changed[-1] - changed[0] >= 20 * density // 160:
        return False
    columns = [x // 4 for y in changed for x, (p, q) in enumerate(zip(*rows[y], strict=True)) if p != q]
    return max(columns) - min(columns) < 3 * density // 160


def pictures(device, most):
    """The page without the keyboard: pictures until the caret has come or gone, at most `most`."""
    if keyboard_shown(device):
        keyboard_closes(device)
    open_page(device)
    shown, density = None, device.density()

    def at_rest():
        nonlocal shown
        last, shown = shown, device.screen()
        return last is not None and only_a_caret_apart(last, shown, density)

    wait_for("two pictures in a row differ in the caret at most", at_rest)
    taken = [shown]
    while len(taken) < most and taken[-1] == shown:
        taken.append(device.screen())
        assert only_a_caret_apart(shown, taken[-1], density), "the page changed after it was at rest"
    return taken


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
                # Before the settings go back: a restart of Android clears the log.
                (args.out / f"{name}-{run}.logcat").write_text("\n".join(device.log_since(mark)))
                unplug(device)
                for command in restore:
                    device.sh(command)
                if device.rebooted:
                    restart_android(device)
                    device.rebooted = False
                assert saved_settings(device) == restore, f"not put back: {saved_settings(device)}"
            print(f"{name} {run}: {verdict}", flush=True)
    print(f"{failed} failed", flush=True)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
