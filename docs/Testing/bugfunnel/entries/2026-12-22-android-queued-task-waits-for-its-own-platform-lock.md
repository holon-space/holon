---
id: 2026-12-22-android-queued-task-waits-for-its-own-platform-lock
date: 2026-12-22
gap: ENVIRONMENT
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  On Android the app can freeze for ever while text is typed through the MCP tool `type_text`.
---

## Bug
Found by an agent on the emulator (Android 16) during holon-space/holon-work#1788: the app stopped in the middle of a word and never drew again. A loop of 5-letter words through `type_text` froze the build with the old gpui-mobile 12 times in 300 words, and the build with the repair 0 times in 300.

## Root cause
gpui-mobile 620e596 runs the queued main-thread tasks as `self.state.lock().dispatcher.flush_main_thread_tasks()` (src/android/platform.rs of the fork), so the platform lock is held while a task runs. The task of the MCP input sends the key to the window. When the window has to be drawn again first, `HolonApp::render` asks for the safe area (`safe_area_top_px` in `frontends/gpui/src/mobile.rs`), and `AndroidPlatform::primary_window` takes the same lock on the same thread. The stacks of all 12 freezes show this path.

Not checked: whether a key from the Android keyboard can reach the same path.

## Missing piece
- Is there a sequence in the keystone that reaches this state? The keystone types text, but the failing code compiles only for Android.
- Would an invariant go red? Not in the wiring of the keystone. No gate starts an emulator.

`model: UNMODELLED`: a lock is held while a queued task runs, and the freeze needs a redraw that is due when the key comes. No spec models the platform lock of the fork or its task queue. A spec does not pay off: with the repair no task runs under this lock, so no order of keys and redraws is left to check.

## Remedy
- gpui-mobile f17a5c1 keeps the dispatcher outside the locked state, so a queued task runs without the platform lock. Every place in the fork that runs a queued task was read for the same fault.
- Open: no automated test covers it. `scripts/android/window_lifecycle.py` types through the same tool, but it is a run by hand.
