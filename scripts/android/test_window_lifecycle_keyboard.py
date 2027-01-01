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
    Without `readable`, dumpsys names no state of the keyboard. Android holds the n-th finger down for `hold(n)` ms and
    writes its DOWN and UP into the RecentQueue as `queue` says; the app takes a touch of 500 ms or more, or any with
    `long_press`, for a long press: no request, the caret stays."""

    block = "window-lifecycle-1"

    def __init__(self, monkeypatch, asks_again, delay, lost, enter_closes, readable, hold=lambda phone: 80.0, long_press=False, queue="ns"):
        self.asks_again, self.delay, self.lost, self.enter_closes, self.readable = asks_again, delay, lost, enter_closes, readable
        self.hold, self.long_press, self.queue, self.saved, self.taps, self.times = hold, long_press, queue, [], 0, (0, 0)
        self.editing = True
        self.clock, self.shown_at, self.text, self.caret, self.lines, self.dropping, self.log = 0.0, 0.0, "anchorone", 9, 1, 0, []
        monkeypatch.setattr(time, "sleep", lambda seconds: setattr(self, "clock", self.clock + seconds))
        monkeypatch.setattr(time, "monotonic", lambda: self.clock)
        monkeypatch.setattr(rig, "restart_editor", lambda device: device.restart())

    def restart(self):
        """What `restart_editor` leaves: a new process whose first tap put the caret at the end, the keyboard open."""
        self.shown_at, self.editing, self.dropping, self.caret = self.clock, True, 0, len(self.text)

    def recent_queue(self):
        down, up = self.times
        if self.queue == "reversed":
            down, up = up, down
        unit = "ns" if self.queue == "ns" else ""
        events = "".join(
            f"      {index}: MotionEvent(deviceId=-1, eventTime={at}{unit}, source=TOUCHSCREEN, displayId=0, action={action}, "
            f"pointers=[0: (280.0, 353.0)]), policyFlags=0x62000000, age=5ms\n"
            for index, (at, action) in enumerate(((down, "DOWN"), (up, "UP")))
        )
        if self.queue == "hidden":
            events = "      <the events are not shown in this build>\n"
        return f"Input Dispatcher State:\n  DispatchEnabled: true\n    RecentQueue: length=2\n{events}    PendingEvent: <none>\n  Connections:\n"

    def tap(self):
        if self.asks_again or not self.editing:
            self.editing = True
            self.log.append("I/holon-gpui( 7): gpui_mobile::android::jni: show_keyboard_android: using GpuiTextInputView InputConnection")
            self.log.append("I/ImeTracker( 7): app:d3cb: onRequestShow at ORIGIN_CLIENT reason SHOW_SOFT_INPUT fromUser false")
            self.log.append("I/holon-gpui( 7): typed: anchorone")
            if self.shown_at is None:
                self.shown_at = self.clock + self.delay
        self.caret, self.dropping = 3, self.lost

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
        if command.startswith("input motionevent DOWN "):
            x, y = command.split()[3:5]
            assert command == f"input motionevent DOWN {x} {y} & sleep 0.08; input motionevent UP {x} {y}; wait", command
            self.taps += 1
            held = self.hold(self)
            down = int(self.clock * 1e9) + 1_000_000_000
            self.times = (down, down + int(held * 1e6))
            self.clock += held / 1000
            if not self.long_press and held < 500:
                self.tap()
        elif command == "dumpsys input":
            return self.recent_queue()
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
    long_press=st.booleans(),
    queue=st.sampled_from(["ns", "plain", "hidden"]),
)
@example("tap-after-back", False, 0.0, 0, False, True, False, "ns")
@example("tap-after-back", True, NEVER, 0, False, True, False, "plain")
@example("tap-after-back", True, 0.0, 0, False, True, True, "ns")
@example("tap-after-back", True, 0.0, 0, False, True, False, "hidden")
@example("tap-while-typing", True, 0.0, 1, False, True, False, "ns")
@example("tap-while-typing", True, 0.0, 0, False, True, True, "hidden")
@example("enter", True, 0.0, 0, True, True, False, "ns")
@example("enter", True, 0.0, 0, False, False, False, "ns")
def test_a_keyboard_case_passes_only_on_an_app_that_does_its_part(name, asks_again, delay, lost, enter_closes, readable, long_press, queue):
    """A long press that Android did not hold too long, as a slow app sees it, is a fault of the case's round."""
    with pytest.MonkeyPatch.context() as monkeypatch:
        phone = TapPhone(monkeypatch, asks_again, delay, lost, enter_closes, readable, long_press=long_press, queue=queue)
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
    with pytest.raises(AssertionError, match=f"0 of {rig.ROUNDS} counted rounds passed, 0 not counted"):
        step_of(name)(phone)
    out = capsys.readouterr().out.splitlines()
    said = [line for line in out if re.search(r", round \d+: (PASS|FAIL|NOT COUNTED)", line)]
    assert [line.split(": ")[1].split()[0] for line in said] == ["FAIL"] * rig.ROUNDS
    assert out[-1].endswith(f": 0 of {rig.ROUNDS} counted rounds passed, 0 not counted")
    assert phone.saved == ["first-failed-round-1"]
    if name == "tap-after-back":
        # Each round fails for the cause itself, not because an earlier round left the keyboard closed.
        assert all(line.endswith("opened no keyboard within 20 s; the app did not ask for it") for line in said), said


def test_a_tap_into_the_middle_keeps_each_letter(monkeypatch):
    phone = TapPhone(monkeypatch, asks_again=True, delay=0.0, lost=0, enter_closes=False, readable=True)
    step_of("tap-while-typing")(phone)
    assert sorted(phone.text) == sorted("anchorone" + "bcdfgh" * rig.ROUNDS)



@pytest.mark.parametrize("one", [rig.keyboard_again, rig.letters_around_a_tap])
@pytest.mark.parametrize("slow_rounds", [set(), {3}, {1, 10}, {2, 5, 9}, {1, 4, 6, 8}, set(range(1, 11))])
def test_a_round_that_android_held_too_long_does_not_count(monkeypatch, capsys, one, slow_rounds):
    """The first tap of each slow round is held 1200 ms, so the app sees a long press: that round says nothing."""

    def slow_first_tap(phone):
        phone.round_taps += 1
        return 1200.0 if phone.round in slow_rounds and phone.round_taps == 1 else 80.0

    def numbered(phone, n):
        phone.round, phone.round_taps = n, 0
        one(phone, n)

    phone = TapPhone(monkeypatch, True, 0.0, 0, False, True, hold=slow_first_tap)
    phone.round, phone.round_taps = 0, 0
    counted = rig.ROUNDS - len(slow_rounds)
    verdict = f"{counted} of {counted} counted rounds passed, {len(slow_rounds)} not counted"
    with pytest.raises(AssertionError, match=verdict) if len(slow_rounds) > rig.MOST_NOT_COUNTED else contextlib.nullcontext():
        rig.rounds("the case", numbered)(phone)
    out = capsys.readouterr().out.splitlines()
    rounds = [line.split(": ", 1)[1] for line in out if re.search(r", round \d+: (PASS|FAIL|NOT COUNTED)", line)]
    assert [r.startswith("NOT COUNTED the finger was down for 1200 ms") for r in rounds] == [n in slow_rounds for n in range(1, 11)]
    assert [r for r in rounds if not r.startswith("NOT COUNTED")] == ["PASS"] * counted
    assert out[-1] == f"the case: {verdict}"


@pytest.mark.parametrize("queue, said", [("ns", "the finger was down for 80 ms"), ("plain", "the finger was down for 80 ms"), ("hidden", "hold unknown")])
def test_the_hold_comes_from_the_times_that_android_recorded(monkeypatch, capsys, queue, said):
    phone = TapPhone(monkeypatch, True, 0.0, 0, False, True, queue=queue)
    rig.tap_block(phone)
    out = capsys.readouterr().out.splitlines()
    assert out[-1] == f"tap at 280,353: {said}"
    if queue == "hidden":
        assert out[0] == "RecentQueue: <the events are not shown in this build>"


def test_an_up_before_its_down_is_an_error(monkeypatch):
    phone = TapPhone(monkeypatch, True, 0.0, 0, False, True, queue="reversed")
    with pytest.raises(RuntimeError, match="Android recorded the UP of the tap before its DOWN"):
        rig.tap_block(phone)


@pytest.mark.parametrize("slow", [0, 1, 2, 3])
def test_a_preparing_tap_is_done_again_at_most_twice(monkeypatch, capsys, slow):
    phone = TapPhone(monkeypatch, True, 0.0, 0, False, True, hold=lambda phone: 1200.0 if phone.taps <= slow else 80.0)
    with pytest.raises(RuntimeError, match="a tap that prepares the case, three times") if slow == 3 else contextlib.nullcontext():
        rig.setup_tap(phone)
    assert phone.taps == min(slow + 1, 3)
    assert sum(line.startswith("the tap is done again") for line in capsys.readouterr().out.splitlines()) == min(slow, 2)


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


@pytest.mark.parametrize("slow", [0.0, 0.2, 0.45])
def test_a_console_tap_is_one_connection_with_down_then_up_and_android_times_the_hold(monkeypatch, tmp_path, capsys, slow):
    """The console's answers can be slow; the hold that counts is the one that Android recorded."""
    console = Console(slow)
    (tmp_path / ".emulator_console_auth_token").write_text("token-1\n")
    monkeypatch.setattr(rig.Path, "home", lambda: tmp_path)
    phone = TapPhone(monkeypatch, True, 0.0, 0, False, True)
    device = rig.Device.__new__(rig.Device)
    device.serial, device.block, device.console = f"emulator-{console.port}", phone.block, True
    device.density, device.mcp, device.sh = (lambda: 840), phone.mcp, lambda command: phone.recent_queue()
    phone.times = (1_000_000_000, 1_006_000_000)
    rig.tap_block(device)
    x, y = rig.BLOCK_AT[0] * 2, rig.BLOCK_AT[1] * 2
    assert console.connections == [["auth token-1", f"event mouse {x} {y} 0 1", f"event mouse {x} {y} 0 0"]]
    out = capsys.readouterr().out.splitlines()
    over_the_socket = int(re.search(r"by the console: (\d+) ms over the socket", out[0])[1])
    assert slow * 1000 <= over_the_socket < slow * 1000 + 150
    assert out[-1] == f"tap at {x},{y}: the finger was down for 6 ms"


@pytest.mark.parametrize("asks_again", [True, False])
def test_the_console_case_counts_as_the_finger_case(monkeypatch, capsys, asks_again):
    """The same rounds; only the way of the tap differs, and it is the finger again after the case."""
    phone = TapPhone(monkeypatch, asks_again, 0.0, 0, False, True)
    ways = []
    phone.touch = lambda x, y: (ways.append("console"), phone.sh(f"input motionevent DOWN {x} {y} & sleep 0.08; input motionevent UP {x} {y}; wait"), 3.0)[2]
    with pytest.raises(AssertionError, match="did not ask for it") if not asks_again else contextlib.nullcontext():
        step_of("tap-after-back-console")(phone)
    assert len(ways) == phone.taps and phone.taps >= rig.ROUNDS * 2 - (0 if asks_again else rig.ROUNDS)
    assert not phone.console


def test_a_refused_touch_is_an_error(monkeypatch, tmp_path):
    console = Console(0.0, refuse=True)
    monkeypatch.setattr(rig.Path, "home", lambda: tmp_path)
    device = rig.Device.__new__(rig.Device)
    device.serial = f"emulator-{console.port}"
    with pytest.raises(RuntimeError, match="emulator console, event mouse 1 2 0 1: KO: unknown command"):
        device.touch(1, 2)
