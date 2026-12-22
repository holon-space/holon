"""The tap of a case must come after the app has drawn the page, however long that takes."""
import time

import pytest

import window_lifecycle as rig


class SlowApp:
    """Draws the page `delay` seconds after the navigation, on a clock that only sleeps move."""

    block = "window-lifecycle-1"

    def __init__(self, delay):
        self.delay, self.clock, self.drawn_at = delay, 0.0, None

    def mcp(self, tool, arguments):
        if tool == "execute_operation":
            self.drawn_at = self.clock + self.delay
        shown = self.drawn_at is not None and self.clock >= self.drawn_at
        text = f"{self.block}  x=78 y=120 w=300 h=30 visible\n" if shown else ""
        return {"content": [{"type": "text", "text": text}]}


def pages_drawn_after():
    return [0.0, 1.0, 1.4, 1.6, 2.1, 3.3, 10.0, 30.0]


@pytest.mark.parametrize("delay", pages_drawn_after())
def test_open_page_returns_only_when_the_page_is_drawn(monkeypatch, delay):
    app = SlowApp(delay)
    monkeypatch.setattr(time, "sleep", lambda seconds: setattr(app, "clock", app.clock + seconds))
    monkeypatch.setattr(time, "monotonic", lambda: app.clock)
    rig.open_page(app)
    assert app.clock >= app.drawn_at, f"ready at {app.clock} s, the page is drawn at {app.drawn_at} s"
