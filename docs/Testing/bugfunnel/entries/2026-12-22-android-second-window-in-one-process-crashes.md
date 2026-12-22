---
id: 2026-12-22-android-second-window-in-one-process-crashes
date: 2026-12-22
gap: ENVIRONMENT
secondary: null
model: UNMODELLED
status: FIXED
summary: >-
  On Android a change to dark mode or a new font size, a Bluetooth keyboard, or Back and a tap on the icon closes the app, and it opens no window again until its process is killed.
---

## Bug
Found by an agent on the emulator (Android 16) during the spike holon-space/holon-work#2093. The app crashed each time that Android replaced its window: dark mode, a new font size, a hardware keyboard, Back and then the icon, removal from the recent apps and then the icon. Home and then the icon is good. After the crash, two more taps gave the same crash.

## Root cause
Android ends the activity and starts a new one in the same process, which calls `android_main` again. gpui-mobile 620e596 keeps the platform object of the first window for ever (src/android/jni.rs of the fork, line 304; `init_platform` only warns when it is already set). Its thread check compares with the looper of the first thread, so gpui panics with "must construct App on main thread".

The app handle (the same file, line 299) and the keyboard view (`GpuiTextInputView.sView`) also stay with the first window. The Holon session stays too (`frontends/gpui/src/mobile.rs`, `boot_holon_window`), so a second window has to join it.

## Missing piece
- Is there a sequence in the keystone that reaches this state? No: no transition ends a window and starts one in the same process.
- Would an invariant go red? The failing code does not run in the wiring of the keystone. The Android part compiles only for Android, and no gate starts an emulator.

`model: UNMODELLED`: the second window has to join the session of the first, which is a hand-over, and no spec models the life of a window. A spec of its own does not pay off now: the state is one slot and one lock, and the property tests draw every order. The candidate is the spec of the host net (holon-space/holon-work#2109), when it gets the place "a window exists".

## Remedy
- The manifest keeps the window for each setting that the app does not draw differently, and Back leaves the app as Home does. `scripts/android/window_lifecycle.py` drives each case on an emulator.
- A window that Android does replace (display size, removal from the recent apps, "Don't keep activities") has its own state in the gpui-mobile fork (`src/window_state.rs`), and it joins the running session (`frontends/gpui/src/running_session.rs`).
- `window_state_pbt.rs`, `running_session_slot_pbt.rs` and `window_joins_session_windowed_pbt.rs` in `frontends/gpui/tests` draw the orders of windows, boots and typed text. The emulator script stays a run by hand: no gate starts an emulator.
