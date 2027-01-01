"""A check of a case must come after Android and the app have done their part, however long that takes."""
import json
import math
import re
import time

import pytest
from hypothesis import example, given, strategies as st

import window_lifecycle as rig


class SlowDevice:
    """Writes one log line per `(second, text)`, on a clock that only sleeps move."""

    def __init__(self, monkeypatch, *lines, focus=0.0, report=0.0):
        self.lines, self.focus, self.report, self.clock = lines, focus, report, 0.0
        monkeypatch.setattr(time, "sleep", lambda seconds: setattr(self, "clock", self.clock + seconds))
        monkeypatch.setattr(time, "monotonic", lambda: self.clock)

    def log_since(self, mark):
        return [text for at, text in self.lines if self.clock >= at]

    def focused(self):
        return self.clock >= self.focus

    def configuration(self):
        return "new" if self.clock >= self.report else "old"


def sessions_after():
    return [0.0, 1.9, 2.1, 3.8, 10.0, 50.0]


def windows_after():
    return [0.0, 1.9, 2.1, 3.8, 10.0, 19.0]


@pytest.mark.parametrize("second", sessions_after())
@pytest.mark.parametrize("first", sessions_after())
@pytest.mark.parametrize("line, counted", [(rig.STARTED, [1, 1]), (rig.JOINED, [0, 2])])
def test_sessions_counts_each_new_window(monkeypatch, first, second, line, counted):
    device = SlowDevice(monkeypatch, (first, line), (second, rig.JOINED))
    assert rig.sessions(device, "mark", 2) == counted


@pytest.mark.parametrize("crash", sessions_after())
def test_a_crash_before_the_join_is_named(monkeypatch, crash):
    device = SlowDevice(monkeypatch, (crash, "E/holon: PANIC at app.rs"), (crash + 5, rig.JOINED))
    with pytest.raises(AssertionError, match="crashed: E/holon: PANIC"):
        rig.sessions(device, "mark", 1)


def test_a_window_without_a_session_is_an_error(monkeypatch):
    with pytest.raises(AssertionError, match="not within 60 s: each new window starts or joins a session"):
        rig.sessions(SlowDevice(monkeypatch, (0.0, rig.JOINED)), "mark", 2)


@pytest.mark.parametrize("report", windows_after()[1:])
def test_changing_waits_for_the_report_of_android(monkeypatch, report):
    device = SlowDevice(monkeypatch, report=report)
    rig.changing(lambda device: time.sleep(0.1))(device)
    assert device.clock >= report


def test_changing_fails_when_android_changes_nothing(monkeypatch):
    device = SlowDevice(monkeypatch, report=1000.0)
    with pytest.raises(AssertionError, match="not within 20 s: Android reports another configuration to the app"):
        rig.changing(lambda device: None)(device)


@pytest.mark.parametrize("focus", windows_after())
@pytest.mark.parametrize("entered", windows_after())
@pytest.mark.parametrize("new", [True, False])
def test_window_in_front_waits_for_the_window_and_its_focus(monkeypatch, focus, entered, new):
    device = SlowDevice(monkeypatch, (entered, rig.ENTERED), focus=focus)
    rig.window_in_front(device, "mark", new)
    assert device.clock >= (max(focus, entered) if new else focus)


@pytest.mark.parametrize("crash", windows_after())
def test_a_crash_before_the_window_is_named(monkeypatch, crash):
    device = SlowDevice(monkeypatch, (crash, "E/holon: PANIC at app.rs"), focus=crash + 5)
    with pytest.raises(AssertionError, match="crashed: E/holon: PANIC"):
        rig.window_in_front(device, "mark", new=False)


def test_a_new_window_that_never_starts_is_an_error(monkeypatch):
    with pytest.raises(AssertionError, match="not within 20 s: the app's new window has the focus"):
        rig.window_in_front(SlowDevice(monkeypatch), "mark", new=True)


class SlowKeyboard:
    """A tap on the drawn block opens the editor. Android reports the keyboard as shown `shown` seconds later, and the
    keyboard has the editor's connection `ready` seconds after that. Android drops each letter that comes before.
    The page file has each key `saved` seconds after the press."""

    block = "window-lifecycle-1"

    def __init__(self, monkeypatch, shown, ready, drawn=0.0, saved=0.0):
        self.shown, self.ready, self.drawn, self.saved = shown, ready, drawn, saved
        self.clock, self.tapped, self.at_end, self.anchor, self.text = 0.0, None, False, "anchor", ""
        self.saves = [(0.0, "anchor")]
        monkeypatch.setattr(time, "sleep", lambda seconds: setattr(self, "clock", self.clock + seconds))
        monkeypatch.setattr(time, "monotonic", lambda: self.clock)

    def density(self):
        return 420

    def mcp(self, tool, arguments):
        drawn = f"{self.block}  x=78 y=120 w=300 h=30 visible\n" if self.clock >= self.drawn else ""
        return {"content": [{"type": "text", "text": drawn}]}

    def file(self):
        text = [text for at, text in self.saves if self.clock >= at][-1]
        return f"#+ID: page\n* {text}\n:PROPERTIES:\n:ID: {self.block}\n:END:\n"

    def sh(self, command):
        since = -1.0 if self.tapped is None else self.clock - self.tapped
        shown, ready = since >= self.shown, since >= self.shown + self.ready
        if command.startswith("input motionevent DOWN ") and self.clock >= self.drawn:
            self.tapped = self.clock
        elif command == "dumpsys input":
            return "  RecentQueue: length=0\n"
        elif command == "input keyevent KEYCODE_MOVE_END":
            self.at_end = shown
        elif command.startswith("input text ") and ready:
            letter = command.removeprefix("input text ")
            if self.at_end:
                self.text += letter
            else:
                self.anchor = f"anc{letter}hor"
            self.save()
        elif command.startswith("input keyevent KEYCODE_DEL") and ready:
            self.text = self.text[: -command.count("KEYCODE_DEL")]
            self.save()
        elif command == "dumpsys input_method":
            # Android prints the same connection before and after the keyboard takes letters.
            return (
                f"mInputShown={str(shown).lower()}\n"
                "mServedInputConnection=RemoteInputConnectionImpl{connection=dev.gpui.mobile.GpuiTextInputView$1@2}\n"
            )
        return ""

    def save(self):
        self.saves.append((self.clock + self.saved, self.anchor + self.text))


def keyboard_ready_after():
    return [(shown, ready) for shown in (0.0, 0.9, 1.1, 4.0, 15.0) for ready in (0.0, 0.4, 4.0, 15.0)]


@pytest.mark.parametrize("shown, ready", keyboard_ready_after())
def test_no_letter_is_typed_before_the_keyboard_takes_it(monkeypatch, shown, ready):
    device = SlowKeyboard(monkeypatch, shown, ready)
    rig.edit_block(device)
    rig.type_keys(device, "one")
    assert device.text == "one"


@pytest.mark.parametrize("drawn", [0.0, 0.9, 4.0, 30.0])
@pytest.mark.parametrize("saved", [0.0, 0.9, 4.9, 5.1, 12.0])
@pytest.mark.parametrize("ready", [0.0, 4.0, 15.0])
def test_edit_block_leaves_the_text_as_it_was(monkeypatch, capsys, drawn, saved, ready):
    device = SlowKeyboard(monkeypatch, 1.0, ready, drawn, saved)
    rig.edit_block(device)
    assert (device.anchor + device.text, rig.headline(device)) == ("anchor", "anchor")
    # One press each 5 s, and each press before `ready` is lost.
    assert re.search(r"block: (\d+) of \d+ presses lost", capsys.readouterr().out)[1] == str(math.ceil(ready / 5.25))


def test_a_keyboard_that_takes_no_letter_is_an_error(monkeypatch):
    with pytest.raises(AssertionError, match="block window-lifecycle-1: no letter arrived after 12 presses in 60 s"):
        rig.edit_block(SlowKeyboard(monkeypatch, 1.0, 1000.0))


NEVER = 10_000.0


class LatePhone:
    """An Android on which one thing, `late`, comes `delay` seconds after the script asked for it, and all others at once."""

    package, serial, vault, block = "app", "emulator-1", "/vault", "window-lifecycle-1"

    def __init__(self, monkeypatch, late, delay):
        self.late, self.delay, self.clock = late, delay, 0.0
        self.asked, self.steps, self.rebooted, self.plugged = {}, [], False, None
        self.plug = "lifecycle keyboard"
        monkeypatch.setattr(time, "sleep", lambda seconds: setattr(self, "clock", self.clock + seconds))
        monkeypatch.setattr(time, "monotonic", lambda: self.clock)
        monkeypatch.setattr(rig.subprocess, "Popen", lambda *args, **kwargs: Plug(self))

    def ask(self, thing):
        self.asked.setdefault(thing, self.clock)

    def there(self, thing):
        return thing in self.asked and self.clock >= self.asked[thing] + (self.delay if thing == self.late else 0.0)

    def launch(self):
        self.ask("focus")
        self.ask("MCP")

    def focused(self):
        return self.there("focus") if "focus" in self.asked else not self.there("background")

    def pid(self):
        return "" if self.there("process ended") else "7"

    def density(self):
        return 420

    def forward_mcp(self):
        self.steps.append(self.clock)

    def file(self):
        return "* new\n" if self.there("save") else "* old\n"

    def screen(self):
        # Each picture of a moving screen differs from the one before.
        text = "still" if self.there("rest of the screen") else str(self.clock)
        return 20, [(text * 80).encode()[:80]]

    def mcp(self, tool, arguments):
        if tool == "list_tables" and not self.there("MCP"):
            raise ConnectionRefusedError
        self.ask("rest of the screen")
        return {"content": [{"type": "text", "text": f"{self.block}  x=78 y=120 w=300 h=30 visible\n"}]}

    def adb(self, *args):
        assert args == ("reboot",)
        self.ask("Android")

    def sh(self, command):
        if command == "input keyevent KEYCODE_HOME":
            self.ask("background")
            self.ask("window ended")
        elif command == "input keyevent KEYCODE_BACK":
            assert self.there("keyboard"), "Back without a keyboard closes the app"
            self.ask("keyboard closed")
        elif command.startswith("am stack remove 5"):
            self.ask("process ended")
        elif command == "dumpsys input_method":
            return f"mInputShown={str(self.there('keyboard') and not self.there('keyboard closed')).lower()}\n"
        elif command == "dumpsys input":
            return self.plug if self.there("plugged") and not self.there("unplugged") else ""
        elif command == "dumpsys activity activities":
            state = "DESTROYED" if self.there("window ended") else "STOPPED"
            return f"* Task{{1 #5 type=standard A=app}}\n  * Hist #0: ActivityRecord{{1 app/.Main}}\n state={state}\n"
        elif command.startswith("cat /proc/sys/kernel/random/boot_id"):
            if "Android" in self.asked and not self.there("Android"):
                raise RuntimeError("adb: device offline")
            return "second" if self.there("Android") else "first"
        elif command == "getprop sys.boot_completed":
            self.ask("storage")
            self.ask("rest")
            return "1"
        elif command.startswith("[ -d /vault ]"):
            return "yes" if self.there("storage") else ""
        elif command == "head -1 /proc/stat":
            idle = max(0.0, self.clock - self.asked["rest"] - (self.delay if self.late == "rest" else 0.0))
            return f"cpu {(self.clock - idle) * 100:.0f} 0 0 {idle * 100:.0f} 0 0 0 0 0 0"
        return ""


class Plug:
    """The process that holds a virtual input device. The phone takes a finger as Back by the rule of Android's
    EdgeBackGestureHandler. It drops each event that comes before it sees the device, and each one that it has not read
    when the device goes."""

    def __init__(self, phone):
        self.stdin, self.phone = self, phone
        self.now, self.finger, self.path = 0, {}, []
        phone.ask("plugged")

    def write(self, text):
        for command in map(json.loads, text.splitlines()):
            if command["command"] == "register":
                self.phone.plug = command["name"]
            elif command["command"] == "delay":
                self.now += command["duration"]
            elif command["command"] == "inject" and self.phone.there("plugged"):
                events = command["events"]
                self.finger |= dict(zip(events[1::3], events[2::3], strict=True))
                self.path.append((self.now, self.finger["ABS_MT_POSITION_X"], self.finger["BTN_TOUCH"]))
        if self.path:
            (down, start, _), (moved, _, _) = self.path[:2]
            _, end, touches = self.path[-1]
            if start <= 24 * self.phone.density() / 160 and moved - down <= 250 and end - start > 300 and not touches:
                self.phone.ask("background")

    def flush(self):
        pass

    def close(self):
        if not self.phone.there("background"):
            self.phone.asked.pop("background", None)

    def wait(self, timeout):
        pass


def after(*things):
    """The step, on a phone that was asked for `things` before."""

    def prepared(step):
        def run(phone):
            for thing in things:
                phone.ask(thing)
            step(phone)

        return run

    return prepared


def home(phone):
    phone.sh("input keyevent KEYCODE_HOME")


# What can be late, the longest wait for it, and the step that must wait for it.
WAITS = {
    "focus": (20, rig.boot),
    "MCP": (40, rig.boot),
    "save": (20, after("save")(lambda phone: rig.file_holds(phone, "new"))),
    "background": (20, lambda phone: (home(phone), rig.in_background(phone))),
    "window ended": (20, lambda phone: (home(phone), rig.window_ended(phone))),
    "process ended": (20, rig.remove_task),
    "keyboard": (20, after("keyboard")(rig.keyboard_closes)),
    "keyboard closed": (20, after("keyboard")(rig.keyboard_closes)),
    "plugged": (20, rig.hardware_keyboard),
    "unplugged": (20, after("plugged", "unplugged")(rig.keyboard_gone)),
    "Android": (180, rig.restart_android),
    "storage": (60, rig.restart_android),
    "rest": (180, rig.restart_android),
    "rest of the screen": (20, after("keyboard")(lambda phone: rig.pictures(phone, 1))),
}


def delays():
    return [0.0, 0.9, 1.6, 3.8, 10.0, 17.0]


@pytest.mark.parametrize("delay", delays())
@pytest.mark.parametrize("late", WAITS)
def test_each_wait_lasts_until_its_thing_is_there(monkeypatch, late, delay):
    phone = LatePhone(monkeypatch, late, delay)
    WAITS[late][1](phone)
    assert phone.there(late), f"went on at {phone.clock} s without: {late}"


@pytest.mark.parametrize("late", WAITS)
def test_each_wait_ends_with_an_error(monkeypatch, late):
    phone = LatePhone(monkeypatch, late, NEVER)
    limit, step = WAITS[late]
    with pytest.raises(AssertionError, match=f"not within {limit} s: "):
        step(phone)


@pytest.mark.parametrize("late", ["plugged", "background"])
@pytest.mark.parametrize("delay", delays())
def test_android_takes_the_finger_as_back(monkeypatch, late, delay):
    phone = LatePhone(monkeypatch, late, delay)
    phone.ask("keyboard")
    *steps, to_the_front = rig.CASES["back-gesture"].steps
    for step in steps:
        step(phone)
    assert not phone.focused() and to_the_front is rig.icon


@pytest.mark.parametrize("name", ["home", "back-key", "back-gesture"])
def test_an_app_that_stays_in_front_is_an_error(monkeypatch, name):
    phone = LatePhone(monkeypatch, "background", NEVER)
    phone.ask("keyboard")
    with pytest.raises(AssertionError, match="not within 20 s: the app is in the background"):
        for step in rig.CASES[name].steps:
            step(phone)


def test_a_moving_screen_gives_no_picture_for_the_comparison(monkeypatch):
    assert rig.pictures(LatePhone(monkeypatch, "rest of the screen", 3.8), 3) == [(20, [b"still" * 16])] * 3


# At a density of 420, 3 x 20 dp are 7 x 52 pixels. The caret of the app has 5 x 45, and 6 x 51 at 480.
@given(
    density=st.sampled_from([320, 420, 480]),
    left=st.integers(0, 40),
    top=st.integers(0, 40),
    width=st.integers(1, 20),
    height=st.integers(1, 80),
    turns=st.integers(2, 9),
    seconds=st.floats(0.1, 4),
)
@example(420, 9, 9, 5, 45, 2, 3)
@example(480, 9, 9, 6, 51, 2, 3)
@example(420, 9, 9, 7, 52, 2, 3)
@example(420, 9, 9, 8, 52, 2, 3)
@example(420, 9, 9, 7, 53, 2, 3)
@example(320, 9, 9, 7, 40, 2, 3)
@example(480, 9, 9, 6, 60, 2, 3)
@example(480, 9, 9, 6, 61, 2, 3)
@example(420, 0, 0, 20, 20, 8, 3)
def test_only_a_spot_as_small_as_the_caret_may_change_for_ever(density, left, top, width, height, turns, seconds):
    """The spot shows `turns` pictures one after the other, for ever. One picture takes `seconds`: 3 on GitHub, 0.3 on a Mac."""
    with pytest.MonkeyPatch.context() as monkeypatch:
        phone = LatePhone(monkeypatch, "rest of the screen", 0.0)
        phone.density, taken = lambda: density, 0

        def screen():
            nonlocal taken
            phone.clock += seconds
            taken += 1
            row = bytearray(60 * 4)
            row[left * 4 : (left + width) * 4] = bytes([taken % turns]) * width * 4
            return 60, [bytes(row) if top <= y < top + height else bytes(60 * 4) for y in range(120)]

        phone.screen = screen
        if width <= 3 * density // 160 and height <= 20 * density // 160:
            assert len(rig.pictures(phone, 1)) == 1
            assert taken == 2
        else:
            with pytest.raises(AssertionError, match="not within 20 s: "):
                rig.pictures(phone, 1)


@given(st.lists(st.booleans(), min_size=21, max_size=21))
@example([True] * 9 + [False] * 12)
@example([True] * 20 + [False])
@example([True] * 21)
@example([False] * 21)
def test_the_pictures_show_the_page_without_the_caret_too(caret):
    """A picture comes at any moment of the blink, so many in a row can show the caret."""
    with pytest.MonkeyPatch.context() as monkeypatch:
        phone = LatePhone(monkeypatch, "rest of the screen", 0.0)
        states = iter(caret)
        phone.screen = lambda: (20, [b"|" * 4 + bytes(76) if next(states) else bytes(80)])
        shown = [rows[0][:1] == b"|" for _, rows in rig.pictures(phone, rig.MOST_PICTURES)]
    first, *others = caret[1:]
    until_it_changes = [first, *others[: others.index(not first) + 1]] if (not first) in others else caret[1:]
    assert shown == until_it_changes


def spots_screen(spots, frame):
    """60 x 120 pixels; each spot (left, top, width, height) shows the value `frame`."""
    rows = [bytearray(60 * 4) for _ in range(120)]
    for left, top, width, height in spots:
        for y in range(top, top + height):
            rows[y][left * 4 : (left + width) * 4] = bytes([frame % 251 + 1]) * width * 4
    return 60, [bytes(row) for row in rows]



@given(still=st.integers(0, rig.MOST_PICTURES), caret=st.booleans())
@example(still=10, caret=False)
def test_the_pictures_after_the_rest_differ_in_the_caret_at_most(still, caret):
    """A page that is still for `still` pictures and then changes in more than the caret is no page at rest."""
    with pytest.MonkeyPatch.context() as monkeypatch:
        phone = LatePhone(monkeypatch, "rest of the screen", 0.0)
        caret_spot, page_spot = [(9, 9, 2, 40)], [(0, 0, 60, 120)]
        frames = iter([spots_screen([], 0)] * (2 + still) + [spots_screen(caret_spot if caret else page_spot, 7)] * 30)
        phone.screen = lambda: next(frames)
        try:
            taken = rig.pictures(phone, rig.MOST_PICTURES)
        except AssertionError:
            return
    assert all(rig.only_a_caret_apart(taken[0], picture, 420) for picture in taken)


@given(
    density=st.sampled_from([320, 420, 480]),
    spots=st.lists(st.tuples(st.integers(0, 50), st.integers(0, 100), st.integers(1, 10), st.integers(1, 20)), min_size=1, max_size=3),
)
@example(420, [(9, 0, 1, 1), (9, 100, 1, 1)])
@example(420, [(9, 9, 2, 1), (0, 10, 40, 1)])
def test_only_changes_inside_one_caret_box_are_at_rest(density, spots):
    """Several spots that change at once count as one box around all of them."""
    lefts = [l for l, _, _, _ in spots]
    rights = [l + w - 1 for l, _, w, _ in spots]
    tops = [t for _, t, _, _ in spots]
    bottoms = [t + h - 1 for _, t, _, h in spots]
    inside = max(rights) - min(lefts) < 3 * density // 160 and max(bottoms) - min(tops) < 20 * density // 160
    assert rig.only_a_caret_apart(spots_screen(spots, 0), spots_screen(spots, 1), density) == inside


@pytest.mark.parametrize("wider, higher", [(1, 0), (0, 1), (1, 1)])
def test_a_screen_that_changes_its_size_is_not_at_rest(wider, higher):
    """All three ways to differ from a screen of 20 x 30 pixels."""
    before, after = ((width, [bytes(width * 4)] * height) for width, height in ((20, 30), (20 + wider, 30 + higher)))
    assert not rig.only_a_caret_apart(before, after, 420)
