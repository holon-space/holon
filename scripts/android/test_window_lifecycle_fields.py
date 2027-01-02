"""The cases of the fields pass on an app that does its part, and fail with the reason on an app that does not."""
import contextlib
import io
import re

import pytest
from hypothesis import example, given, strategies as st

import window_lifecycle as rig
from test_window_lifecycle_keyboard import NEVER, TapPhone

SCALE = 420 / 160
WIDTH = 1080
HEIGHT = 2400
TOP = rig.STATUS_BAR_DP * 420 // 160
BOTTOM = HEIGHT - rig.GESTURE_BAR_DP * 420 // 160
PAGE, OVERLAY, PANEL, KEYS, INK = 0xF0, 0x78, 0xF8, 0x90, 0x20
LETTER_DP = 6
# Under the gesture bar, as on the emulator.
PANEL_DP = (16, 395, 898)


def dp(*px):
    return tuple(v / SCALE for v in px)


def row(value, *segments):
    """A row of `value`, with (left dp, right dp, value) segments over it."""
    line = bytearray(bytes([value]) * (WIDTH * 4))
    for left, right, other in segments:
        line[int(left * SCALE) * 4 : int(right * SCALE) * 4] = bytes([other]) * ((int(right * SCALE) - int(left * SCALE)) * 4)
    return bytes(line)


class FieldPhone(TapPhone):
    """The page of FIELDS_ORG, with the caret in the line and the keyboard open, as `edit_block` leaves it. A tap
    into a field of `opens` asks for the keyboard; a tap into a field while one has the focus hides it first unless
    `stays`. The title has no editor: a tap on it leaves the caret in the line and in the compose box, and closes the
    popup of the operation. A closing popup or search that gives the focus back to nothing hides the keyboard only
    with `closing_hides`, Settings only with `settings_hides`. Only with `draws` does a field show its letters and
    Settings its overlay, 1.5 s after the gear. A field that gets the focus fades its box in for 2 s. A new process
    that `rebuilds` takes no tap into the compose box and the operation for 3 s, until it has rebuilt them. Settings scrolls for
    1.5 s after each swipe, and has the invite field and its buttons at its end; a drag of motion events one by one is
    a long press there. With `gpu_lost` "before" the app loses its graphics device at the gear, with "after" at the
    first frame of Settings: the picture stands still, the app goes on. The first letter after the n-th focus gain of
    `anr` gets an ANR: Android closes the app."""

    boxes = {
        "title": dp(90, 215, 620, 80),
        "line": (78, 120, 300, 30),
        "compose": dp(158, 462, 688, 96),
        "button": dp(510, 800, 182, 115),
        "op": dp(182, 928, 842, 80),
        "search-open": (291, 32, 40, 40),
        "gear": (331, 32, 40, 40),
        "search": (29, 93, 353, 32),
    }
    letters_at = {"op": 213 / SCALE}
    settings_end = {"invite": (41, 758, 329, 30), "pair": (41, 698, 329, 34), "paste": (41, 798, 64, 34), "join": (113, 798, 60, 34)}

    def __init__(self, monkeypatch, opens, stays, closing_hides, settings_hides, draws, delay=0.0, lost=0, readable=True, anr=(), rebuilds=True, gpu_lost=None, **more):
        super().__init__(monkeypatch, True, delay, lost, False, readable, **more)
        self.opens, self.stays, self.draws, self.anr, self.rebuilds = opens, stays, draws, anr, rebuilds
        self.gpu_lost, self.frozen = gpu_lost, None
        self.closing_hides, self.settings_hides = closing_hides, settings_hides
        self.focus, self.popup, self.typed = "line", False, {"compose": "", "op": "", "search": "", "invite": ""}
        self.layer, self.before_layer, self.settings_at, self.focused_at = None, None, 0.0, -10.0
        self.scroll, self.end, self.process, self.gains, self.armed = (0, 0, -10.0), 3, 1, 0, False
        self.rebuild_at, self.rebuilt = 0.0, True
        monkeypatch.setattr(rig, "fresh_start", lambda device: device.fresh())

    def restart(self):
        super().restart()
        self.focus, self.popup, self.layer = "line", False, None

    def fresh(self):
        """A new process: no field has the focus, the keyboard is closed."""
        self.focus, self.popup, self.layer, self.shown_at = None, False, None, None
        self.typed, self.frozen = dict.fromkeys(self.typed, ""), None
        self.process, self.rebuild_at, self.rebuilt = self.process + 1, self.clock + 3 * self.rebuilds, not self.rebuilds

    def pid(self):
        return str(self.process)

    def flush(self):
        if not self.rebuilt and self.clock >= self.rebuild_at:
            self.rebuilt = True
            self.log.extend(
                f"I/holon-gpui({self.process:>5}): holon_gpui::views::reactive_shell: [ReactiveShell] Structural change for "
                f"'block:{self.block}-{block}', rebuilding tree"
                for block in ("compose", "op")
            )

    def now(self):
        self.flush()
        return super().now()

    def log_since(self, mark):
        self.flush()
        return super().log_since(mark)

    def hide(self):
        if self.shown_at is not None:
            self.log.append("I/ImeTracker( 7): app:d3cb: onRequestHide at ORIGIN_CLIENT reason HIDE_SOFT_INPUT fromUser false")
        self.shown_at = None

    def into(self, field):
        before, self.focus, self.dropping = self.focus, field, self.lost
        if field != before:
            self.focused_at, self.gains = self.clock, self.gains + 1
            self.armed = self.gains in self.anr
        if field == "line":
            self.caret = 3
        if field not in self.opens:
            return
        if self.shown_at is not None and before is not None and not self.stays:
            self.hide()
        if self.shown_at is None:
            self.log.append("I/holon-gpui( 7): gpui_mobile::android::jni: show_keyboard_android")
            self.shown_at = self.clock + self.delay

    def settings_drawn(self):
        return self.layer == "settings" and self.draws and self.clock >= self.settings_at + 1.5

    def scrolled(self):
        start, target, at = self.scroll
        return start + (target - start) * min((self.clock - at) / 1.5, 1)

    def tap(self):
        x, y = (v / SCALE for v in self.at)

        def hits(boxes):
            return [name for name, (left, top, w, h) in boxes.items() if left <= x < left + w and top <= y < top + h]

        hit = hits(self.boxes)
        if self.clock < self.rebuild_at:
            hit = [name for name in hit if name not in ("compose", "button", "op")]
        if self.layer:
            if self.layer == "search" and "search" in hit:
                self.into("search")
            elif x < 16:
                self.layer, self.focus = None, self.before_layer
                if self.focus is None and self.closing_hides:
                    self.hide()
            elif self.settings_drawn() and self.scrolled() == self.end:
                match hits(self.settings_end):
                    case ["invite"]:
                        self.into("invite")
                    case [button]:
                        pytest.fail(f"a tap at {x:.0f}, {y:.0f} dp pressed {button} in Settings")
            return
        match [name for name in hit if name != "search"]:
            case ["search-open"]:
                self.before_layer, self.layer = self.focus, "search"
                self.typed["search"] = ""
                self.into("search")
            case ["gear"]:
                if self.gpu_lost == "before":
                    self.lose_gpu()
                self.before_layer, self.layer, self.focus = self.focus, "settings", None
                self.settings_at, self.scroll = self.clock, (0, 0, self.clock)
                if self.settings_hides:
                    self.hide()
            case ["title"]:
                self.popup = False
                if self.focus == "op":
                    self.focus = None
                    if self.closing_hides:
                        self.hide()
            case ["button"]:
                self.popup, self.focus, self.typed["op"] = True, None, ""
                self.hide()
            case ["op"] if self.popup:
                self.into("op")
            case ["line" | "compose" as field]:
                self.into(field)

    def drag(self, command):
        x, start, _, end, duration = (int(v) for v in command.split()[2:])
        assert self.settings_drawn(), f"a drag before Settings is drawn moves the page: {command}"
        assert 16 <= x / SCALE < 40 and start > end and duration >= 300, f"a swipe that lands on a row of Settings: {command}"
        self.scroll = (self.scrolled(), min(self.scroll[1] + 1, self.end), self.clock)

    def lose_gpu(self):
        self.frozen = self.frame()
        self.log.append(f"E/holon-gpui({self.process:>5}): gpui_wgpu::wgpu_context: wgpu device lost: reason=Unknown")

    def frame(self):
        rows = [row(PAGE)] * HEIGHT
        for field in ("compose", "op", "search"):
            if (field == "op" and not self.popup) or (field == "search") != (self.layer == "search"):
                continue
            left, top, width, height = self.boxes[field]
            faded = self.clock - self.focused_at
            if field == self.focus and faded < 2:
                rows[int((top + 4) * SCALE)] = row(PAGE, (left, left + width, PAGE - int(0x60 * (1 - faded / 2))))
            if self.draws:
                start = self.letters_at.get(field, left + 2)
                ink = [(start + k * (LETTER_DP + 2), start + k * (LETTER_DP + 2) + LETTER_DP, INK) for k in range(len(self.typed[field]))]
                rows[int((top + height / 2) * SCALE)] = row(PAGE, *ink)
        if self.settings_drawn():
            left, right, bottom = PANEL_DP
            rows = [row(OVERLAY, (left, right, PANEL)) if k < int(bottom * SCALE) else row(OVERLAY) for k in range(HEIGHT)]
            rows[int((400 - 40 * self.scrolled()) * SCALE)] = row(OVERLAY, (left, right, INK))
        if self.shown():
            rows[BOTTOM - 600 : BOTTOM] = [row(KEYS)] * 600
        return rows

    def screen(self, whole=False):
        if self.gpu_lost == "after" and self.frozen is None and self.settings_drawn():
            self.lose_gpu()
        rows = self.frozen or self.frame()
        return WIDTH, rows if whole else rows[TOP:BOTTOM]

    def close(self):
        """Android closes the app after an ANR."""
        self.armed = False
        self.log.append(f"E/ActivityManager(  677): ANR in {self.package} ({self.package}/dev.gpui.mobile.GpuiNativeActivity)")
        self.focus, self.popup, self.layer, self.shown_at = None, False, None, None

    def sh(self, command):
        if command.startswith("input swipe "):
            self.drag(command)
            return ""
        if command.startswith("input motionevent DOWN ") and "MOVE" in command:
            return ""
        if command.startswith("input text "):
            if self.focus in self.typed:
                if self.shown() and self.dropping:
                    self.dropping -= 1
                elif self.shown():
                    self.typed[self.focus] += command.removeprefix("input text ")
            else:
                super().sh(command)
            if self.armed:
                self.close()
            return ""
        if command.startswith("input keyevent KEYCODE_DEL"):
            deleted = command.count("KEYCODE_DEL")
            if self.focus in self.typed:
                self.typed[self.focus] = self.typed[self.focus][:-deleted] if deleted < len(self.typed[self.focus]) else ""
            elif self.focus == "line":
                self.text, self.caret = self.text[: max(self.caret - deleted, 0)] + self.text[self.caret :], max(self.caret - deleted, 0)
            return ""
        return super().sh(command)


FIELDS = {"field-line": "line", "field-compose": "compose", "field-operation": "op", "field-search": "search", "field-invite": "invite"}
PICTURES = {"field-line": ["line"], "field-compose": ["compose-box"], "field-search": ["search"]}
PICTURES["field-operation"] = ["operation-popup", "text-of-the-operation"]
PICTURES["field-invite"] = ["invite-before-tap", "invite-field"]
ALL = frozenset(FIELDS.values())


def step_of(name):
    (step,) = rig.CASES[name].steps
    return step


@given(
    name=st.sampled_from([*FIELDS, "line-to-compose"]),
    opens=st.sets(st.sampled_from(sorted(ALL))).map(frozenset),
    stays=st.booleans(),
    closing_hides=st.booleans(),
    settings_hides=st.booleans(),
    draws=st.booleans(),
    delay=st.sampled_from([0.0, 4.0, 19.0, NEVER]),
    lost=st.integers(0, 2),
    readable=st.booleans(),
    long_press=st.booleans(),
    gpu_lost=st.sampled_from([None, "before", "after"]),
)
@example("field-line", ALL, True, True, True, True, 0.0, 0, True, False, None)
@example("field-line", ALL, True, True, False, True, 0.0, 0, True, False, None)
@example("field-compose", ALL, True, True, True, True, 19.0, 2, True, False, None)
@example("field-compose", ALL, True, True, False, True, 0.0, 0, True, False, None)
@example("field-compose", ALL, True, True, True, False, 0.0, 0, True, False, None)
@example("field-operation", ALL, True, True, True, True, 0.0, 1, True, False, None)
@example("field-operation", ALL - {"op"}, True, True, True, True, 0.0, 0, True, False, None)
@example("field-operation", ALL, True, False, True, True, 0.0, 0, True, False, None)
@example("field-operation", ALL, True, True, True, False, 0.0, 0, True, False, None)
@example("field-line", ALL, True, True, True, True, NEVER, 0, True, False, None)
@example("field-line", ALL, True, True, True, True, 0.0, 0, True, True, None)
@example("field-line", ALL, True, True, True, False, 0.0, 0, True, False, None)
@example("field-invite", ALL, True, True, True, True, 0.0, 0, True, False, None)
@example("field-invite", ALL, True, True, True, True, 0.0, 0, True, False, "after")
@example("field-invite", ALL, True, True, True, True, 0.0, 0, True, False, "before")
@example("field-invite", ALL, True, False, False, True, 4.0, 2, True, False, None)
@example("field-invite", ALL - {"invite"}, True, True, True, True, 0.0, 0, True, False, None)
@example("field-invite", ALL, True, True, True, False, 0.0, 0, True, False, None)
@example("line-to-compose", ALL, True, False, False, False, 0.0, 0, True, False, None)
@example("line-to-compose", ALL, False, True, True, True, 0.0, 0, True, False, None)
@example("line-to-compose", ALL, True, True, True, True, 0.0, 0, False, False, None)
@example("line-to-compose", frozenset({"line"}), False, False, False, True, NEVER, 0, True, False, None)
@example("field-search", ALL, True, True, True, True, 0.0, 1, True, False, None)
@example("field-search", ALL, False, True, True, True, 0.0, 0, True, False, None)
@example("field-search", ALL, True, False, True, True, 0.0, 0, True, False, None)
@example("field-search", ALL - {"search"}, True, True, True, True, 0.0, 0, True, False, None)
@example("field-search", ALL, True, True, True, False, 0.0, 0, True, False, None)
def test_a_field_case_passes_only_on_an_app_that_does_its_part(
    name, opens, stays, closing_hides, settings_hides, draws, delay, lost, readable, long_press, gpu_lost
):
    """A field that shows no letter, a keyboard under Settings, and a tap on the title that leaves the caret in the
    line as the app does by design: the cases judge each as the app's part requires."""
    with pytest.MonkeyPatch.context() as monkeypatch:
        phone = FieldPhone(monkeypatch, opens, stays, closing_hides, settings_hides, draws, delay, lost, readable, long_press=long_press, gpu_lost=gpu_lost)
        if name == "line-to-compose":
            # A round after the first comes from the compose box into the line; a hide there must end in a show.
            moves_keep = stays or ("compose" not in opens and ("line" not in opens or delay < 20))
            good = readable and not long_press and draws and moves_keep
        else:
            field = FIELDS[name]
            leaves = {"line": settings_hides, "compose": settings_hides, "invite": True}.get(field, closing_hides)
            good = readable and not long_press and field in opens and delay < 20 and leaves and draws
            good = good and (stays or field != "search") and (gpu_lost != "before" or field not in ("line", "compose", "invite"))
        reason = None if readable else "the state of the keyboard is unknown"
        with contextlib.nullcontext() if good else pytest.raises(AssertionError, match=reason):
            step_of(name)(phone)
        if good and name in FIELDS:
            assert phone.saved == [f"{picture}-round-{n}" for n in (1, 2, 3) for picture in PICTURES[name]]
            assert phone.text == "anchorone" and phone.typed == {"compose": "", "op": "", "search": "", "invite": "x" if name == "field-invite" and not lost else ""}


@pytest.mark.parametrize("slow_rounds", [set(), {2}, {1, 3}, {1, 2, 3}])
def test_over_a_third_of_three_rounds_not_counted_is_red(monkeypatch, capsys, slow_rounds):
    """The emulator is no judge then; one of three is still a verdict."""
    phone = FieldPhone(monkeypatch, ALL, True, True, True, True)

    def one(device, n):
        if n in slow_rounds:
            raise rig.NotCounted("the finger was down for 1200 ms")

    counted = 3 - len(slow_rounds)
    verdict = f"{counted} of {counted} counted rounds passed, {len(slow_rounds)} not counted"
    with pytest.raises(AssertionError, match=verdict) if len(slow_rounds) > 1 else contextlib.nullcontext():
        rig.rounds("the field", one, 3)(phone)
    assert capsys.readouterr().out.splitlines()[-1] == f"the field: {verdict}"


@given(name=st.sampled_from(sorted(FIELDS)), anr=st.sets(st.integers(1, 3)))
def test_a_round_in_which_the_app_got_an_anr_is_not_counted(name, anr):
    """Android closes an app that is slower than it waits for; a process that ends without that stays a fault."""
    with pytest.MonkeyPatch.context() as monkeypatch:
        phone = FieldPhone(monkeypatch, ALL, True, True, True, True, anr=anr)
        verdict = f"{3 - len(anr)} of {3 - len(anr)} counted rounds passed, {len(anr)} not counted"
        out = io.StringIO()
        with contextlib.redirect_stdout(out), pytest.raises(AssertionError, match=verdict) if len(anr) > 1 else contextlib.nullcontext():
            step_of(name)(phone)
    said = [line.split(": ", 1)[1] for line in out.getvalue().splitlines() if re.search(r", round \d: (PASS|FAIL|NOT COUNTED)", line)]
    assert [line.startswith("NOT COUNTED the app got an ANR") for line in said] == [n in anr for n in (1, 2, 3)], said


@given(rebuilds=st.booleans())
def test_the_early_tap_counts_the_rounds_without_a_letter_and_decides_nothing(rebuilds):
    with pytest.MonkeyPatch.context() as monkeypatch:
        phone = FieldPhone(monkeypatch, ALL, True, True, True, True, rebuilds=rebuilds)
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            step_of("compose-early-tap")(phone)
    assert out.getvalue().splitlines()[-1] == f"early tap: {3 if rebuilds else 0} of 3 rounds got no letter"


@given(name=st.sampled_from(["field-compose", "field-operation"]))
def test_a_field_case_says_when_its_wait_for_the_second_build_is_not_needed(name):
    with pytest.MonkeyPatch.context() as monkeypatch:
        phone = FieldPhone(monkeypatch, ALL, True, True, True, True, rebuilds=False)
        with pytest.raises(AssertionError, match="a second time within 20 s; this wait is not needed any more"):
            step_of(name)(phone)


@given(name=st.sampled_from(["field-line", "field-compose", "field-invite"]))
def test_a_round_whose_app_lost_its_graphics_before_settings_showed_is_not_counted(name):
    with pytest.MonkeyPatch.context() as monkeypatch:
        phone = FieldPhone(monkeypatch, ALL, True, True, True, True, gpu_lost="before")
        out = io.StringIO()
        with contextlib.redirect_stdout(out), pytest.raises(AssertionError, match="0 of 0 counted rounds passed, 3 not counted"):
            step_of(name)(phone)
    said = [line.split(": ", 1)[1] for line in out.getvalue().splitlines() if re.search(r", round \d: (PASS|FAIL|NOT COUNTED)", line)]
    assert all(line.startswith("NOT COUNTED the app lost its graphics device before Settings was seen open") for line in said), said
