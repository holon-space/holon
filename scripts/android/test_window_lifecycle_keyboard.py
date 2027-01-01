"""The keyboard cases pass on an app that does its part, and fail with the reason on an app that does not."""
import contextlib
import re
import time

import pytest
from hypothesis import example, given, strategies as st

import window_lifecycle as rig

NEVER = 10_000.0


class TapPhone:
    """The editor of one block, with the keyboard open, as `edit_block` leaves it. A tap asks for the keyboard when the
    editor gets the caret, and again for each tap only with `asks_again`. Android shows it `delay` s after a request,
    and drops the first `lost` letters after each tap. Enter makes a line and, with `enter_closes`, closes the keyboard.
    Without `readable`, dumpsys names no state of the keyboard."""

    block = "window-lifecycle-1"

    def __init__(self, monkeypatch, asks_again, delay, lost, enter_closes, readable):
        self.asks_again, self.delay, self.lost, self.enter_closes, self.readable = asks_again, delay, lost, enter_closes, readable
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
)
@example("tap-after-back", False, 0.0, 0, False, True)
@example("tap-after-back", True, NEVER, 0, False, True)
@example("tap-while-typing", True, 0.0, 1, False, True)
@example("enter", True, 0.0, 0, True, True)
@example("enter", True, 0.0, 0, False, False)
def test_a_keyboard_case_passes_only_on_an_app_that_does_its_part(name, asks_again, delay, lost, enter_closes, readable):
    with pytest.MonkeyPatch.context() as monkeypatch:
        phone = TapPhone(monkeypatch, asks_again, delay, lost, enter_closes, readable)
        opens = asks_again and delay < 20
        good = readable and {"tap-after-back": opens, "tap-while-typing": lost == 0, "enter": not enter_closes}[name]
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
    if name == "tap-after-back":
        # Each round fails for the cause itself, not because an earlier round left the keyboard closed.
        assert all(line.endswith("opened no keyboard within 20 s; the app did not ask for it") for line in said), said


def test_a_tap_into_the_middle_keeps_each_letter(monkeypatch):
    phone = TapPhone(monkeypatch, asks_again=True, delay=0.0, lost=0, enter_closes=False, readable=True)
    step_of("tap-while-typing")(phone)
    assert sorted(phone.text) == sorted("anchorone" + "bcdfgh" * rig.ROUNDS)
