"""The keyboard cases pass on an app that does its part, and fail with the reason on an app that does not."""
import contextlib
import re
import socket
import threading
import time

import pytest
from hypothesis import example, given, strategies as st

import window_lifecycle as rig

NEVER = 10_000.0


class TapPhone:
    """The editor of one block, with the keyboard open, as `edit_block` leaves it. A tap asks for the keyboard when the
    editor gets the caret, and again for each tap only with `asks_again`. Android shows it `delay` s after a request,
    and drops the first `lost` letters after each tap. Enter makes a line and, with `enter_closes`, closes the keyboard.
    Without `readable`, dumpsys names no state of the keyboard. The emulator holds each finger down for `held` ms; the
    app takes a touch of 500 ms or more, or any with `long_press`, for a long press: no request, the caret stays."""

    block, serial = "window-lifecycle-1", "emulator-1"

    def __init__(self, monkeypatch, asks_again, delay, lost, enter_closes, readable, held=20.0, long_press=False):
        self.asks_again, self.delay, self.lost, self.enter_closes, self.readable = asks_again, delay, lost, enter_closes, readable
        self.held, self.long_press, self.saved, self.touches = held, long_press, [], []
        self.editing = True
        self.clock, self.shown_at, self.text, self.caret, self.lines, self.dropping, self.log = 0.0, 0.0, "anchorone", 9, 1, 0, []
        monkeypatch.setattr(time, "sleep", lambda seconds: setattr(self, "clock", self.clock + seconds))
        monkeypatch.setattr(time, "monotonic", lambda: self.clock)
        monkeypatch.setattr(rig, "restart_editor", lambda device: device.restart())

    def restart(self):
        """What `restart_editor` leaves: a new process whose first tap put the caret into the block."""
        self.shown_at, self.editing, self.dropping = None, False, 0
        rig.tap_block(self)
        rig.wait_for("the keyboard is open", self.shown)
        self.caret = len(self.text)

    def touch(self, x, y):
        self.touches.append((x, y))
        self.clock += self.held / 1000
        if not self.long_press and self.held < 500:
            self.sh(f"input tap {x} {y}")
        return self.held

    def save_screen(self, name):
        self.saved.append(name)

    def shown(self):
        return self.shown_at is not None and self.clock >= self.shown_at

    def density(self):
        return 420

    def focused(self):
        return True

    def now(self):
        return len(self.log)

    def log_since(self, mark):
        return self.log[mark:]

    def mcp(self, tool, arguments):
        return {"content": [{"type": "text", "text": f"{self.block}  x=78 y=120 w=300 h=30 visible\n"}]}

    def file(self):
        return f"* {self.text}\n:PROPERTIES:\n:ID: {self.block}\n:END:\n" + "* \n" * (self.lines - 1)

    def sh(self, command):
        if command.startswith("input tap"):
            if self.asks_again or not self.editing:
                self.editing = True
                self.log.append("I/holon-gpui( 7): gpui_mobile::android::jni: show_keyboard_android: using GpuiTextInputView InputConnection")
                self.log.append("I/ImeTracker( 7): app:d3cb: onRequestShow at ORIGIN_CLIENT reason SHOW_SOFT_INPUT fromUser false")
                self.log.append("I/holon-gpui( 7): typed: anchorone")
                if self.shown_at is None:
                    self.shown_at = self.clock + self.delay
            self.caret, self.dropping = 3, self.lost
        elif command == "input keyevent KEYCODE_BACK":
            assert self.shown(), "Back without a keyboard closes the app"
            self.shown_at = None
        elif command == "input keyevent KEYCODE_MOVE_END":
            self.caret = len(self.text)
        elif command == "input keyevent KEYCODE_ENTER":
            self.lines += 1
            if self.enter_closes:
                self.shown_at = None
        elif command.startswith("input text ") and self.shown():
            if self.dropping:
                self.dropping -= 1
            else:
                self.text = self.text[: self.caret] + command.removeprefix("input text ") + self.text[self.caret :]
                self.caret += 1
        elif command == "dumpsys input_method":
            return f"mInputShown={str(self.shown()).lower()}\n" if self.readable else "mServedView=null\n"
        return ""


def step_of(name):
    (step, *_) = rig.CASES[name].steps
    return step


@pytest.mark.parametrize("asks_again", [True, False])
def test_the_log_of_one_tap_names_who_asks_and_nothing_of_the_page(monkeypatch, capsys, asks_again):
    phone = TapPhone(monkeypatch, asks_again, delay=0.0, lost=0, enter_closes=False, readable=True)
    with pytest.raises(AssertionError) if not asks_again else contextlib.nullcontext():
        step_of("tap-after-back")(phone)
    told = [line for line in capsys.readouterr().out.splitlines() if line.startswith("the log of the tap after Back: ")]
    if asks_again:
        assert [line.split(": ", 1)[1] for line in told] == phone.log[:2]
    else:
        assert told == ["the log of the tap after Back: no line: nobody asked for the keyboard, and Android said nothing"]


@given(
    name=st.sampled_from(["tap-after-back", "tap-while-typing", "enter"]),
    asks_again=st.booleans(),
    delay=st.sampled_from([0.0, 0.9, 4.0, 19.0, NEVER]),
    lost=st.integers(0, 2),
    enter_closes=st.booleans(),
    readable=st.booleans(),
    held=st.sampled_from([20.0, 299.0, 301.0, 1200.0]),
    long_press=st.booleans(),
)
@example("tap-after-back", False, 0.0, 0, False, True, 20.0, False)
@example("tap-after-back", True, NEVER, 0, False, True, 20.0, False)
@example("tap-after-back", True, 0.0, 0, False, True, 20.0, True)
@example("tap-after-back", True, 0.0, 0, False, True, 301.0, False)
@example("tap-while-typing", True, 0.0, 1, False, True, 20.0, False)
@example("tap-while-typing", True, 0.0, 0, False, True, 20.0, True)
@example("tap-while-typing", True, 0.0, 0, False, True, 1200.0, False)
@example("enter", True, 0.0, 0, True, True, 20.0, False)
@example("enter", True, 0.0, 0, False, False, 20.0, False)
def test_a_keyboard_case_passes_only_on_an_app_that_does_its_part(name, asks_again, delay, lost, enter_closes, readable, held, long_press):
    with pytest.MonkeyPatch.context() as monkeypatch:
        phone = TapPhone(monkeypatch, asks_again, delay, lost, enter_closes, readable, held, long_press)
        taps = name != "enter"
        # tap-after-back taps before it reads the keyboard; tap-while-typing reads it first.
        if taps and held > rig.MOST_HELD_MS and (readable or name == "tap-after-back"):
            # A slow emulator is no fault of the app: the case stops with its own message, no round counts it.
            with pytest.raises(RuntimeError, match=rf"the emulator held the finger down for {held:.0f} ms"):
                step_of(name)(phone)
            return
        opens = asks_again and delay < 20 and not long_press
        good = readable and {"tap-after-back": opens, "tap-while-typing": lost == 0 and not long_press, "enter": not enter_closes}[name]
        if good:
            step_of(name)(phone)
        else:
            with pytest.raises(AssertionError, match=None if readable else "the state of the keyboard is unknown"):
                step_of(name)(phone)


@pytest.mark.parametrize("name, asks_again, lost", [("tap-after-back", False, 0), ("tap-while-typing", True, 1)])
def test_all_rounds_run_after_a_failed_one_and_the_first_names_the_cause(monkeypatch, capsys, name, asks_again, lost):
    """tap-after-back against an app that asks for no keyboard at a tap into the line that holds the caret."""
    phone = TapPhone(monkeypatch, asks_again=asks_again, delay=0.0, lost=lost, enter_closes=False, readable=True)
    with pytest.raises(AssertionError, match=f"0 of {rig.ROUNDS} rounds passed"):
        step_of(name)(phone)
    out = capsys.readouterr().out.splitlines()
    said = [line for line in out if re.search(r", round \d+: (PASS|FAIL)", line)]
    assert [line.split(": ")[1].split()[0] for line in said] == ["FAIL"] * rig.ROUNDS
    assert out[-1].endswith(f": 0 of {rig.ROUNDS}")
    assert phone.saved == ["first-failed-round-1"]
    if name == "tap-after-back":
        # Each round fails for the cause itself, not because an earlier round left the keyboard closed.
        assert all(line.endswith("opened no keyboard within 20 s; the app did not ask for it") for line in said), said


def test_a_tap_into_the_middle_keeps_each_letter(monkeypatch):
    phone = TapPhone(monkeypatch, asks_again=True, delay=0.0, lost=0, enter_closes=False, readable=True)
    step_of("tap-while-typing")(phone)
    assert sorted(phone.text) == sorted("anchorone" + "bcdfgh" * rig.ROUNDS)


class Console:
    """An emulator console on a local port: greets, asks for the token, answers OK, and waits `slow` s before it
    answers the finger's DOWN. Records each connection's lines."""

    def __init__(self, slow, refuse=False):
        self.slow, self.refuse, self.connections = slow, refuse, []
        self.server = socket.create_server(("127.0.0.1", 0))
        self.port = self.server.getsockname()[1]
        threading.Thread(target=self.serve, daemon=True).start()

    def serve(self):
        while True:
            connection, _ = self.server.accept()
            lines = []
            self.connections.append(lines)
            with connection, connection.makefile("rwb", buffering=0) as console:
                console.write(b"Android Console: Authentication required\r\nAndroid Console: type 'auth <auth_token>'\r\n\r\nOK\r\n")
                while line := console.readline():
                    lines.append(line.decode().strip())
                    if lines[-1].endswith(" 0 1"):
                        time.sleep(self.slow)
                    known = lines[-1].startswith(("auth token-1", "event mouse ")) and not self.refuse
                    console.write(b"OK\r\n" if known else b"KO: unknown command\r\n")


@pytest.mark.parametrize("slow, fails", [(0.0, False), (0.2, False), (0.45, True)])
def test_a_tap_is_one_connection_with_down_then_up_and_a_slow_one_is_named(monkeypatch, tmp_path, capsys, slow, fails):
    console = Console(slow)
    (tmp_path / ".emulator_console_auth_token").write_text("token-1\n")
    monkeypatch.setattr(rig.Path, "home", lambda: tmp_path)
    device = rig.Device.__new__(rig.Device)
    device.serial, device.block = f"emulator-{console.port}", "window-lifecycle-1"
    device.density = lambda: 840
    device.mcp = lambda tool, arguments: {"content": [{"type": "text", "text": f"{device.block}  x=78 y=120 w=300 h=30 visible\n"}]}
    with pytest.raises(RuntimeError, match=r"the emulator held the finger down for \d+ ms") if fails else contextlib.nullcontext():
        rig.tap_block(device)
    x, y = rig.BLOCK_AT[0] * 2, rig.BLOCK_AT[1] * 2
    assert console.connections == [["auth token-1", f"event mouse {x} {y} 0 1", f"event mouse {x} {y} 0 0"]]
    held = int(re.search(r"down for (\d+) ms", capsys.readouterr().out)[1])
    assert slow * 1000 <= held < slow * 1000 + 150


def test_a_refused_touch_is_an_error(monkeypatch, tmp_path):
    console = Console(0.0, refuse=True)
    monkeypatch.setattr(rig.Path, "home", lambda: tmp_path)
    device = rig.Device.__new__(rig.Device)
    device.serial = f"emulator-{console.port}"
    with pytest.raises(RuntimeError, match="emulator console, event mouse 1 2 0 1: KO: unknown command"):
        device.touch(1, 2)
