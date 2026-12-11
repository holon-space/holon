---
id: 2026-11-30-share-subtree-unreachable-on-touch
date: 2026-11-30
gap: ENVIRONMENT
model: none
status: OPEN
summary: >-
  On an Android phone a touch user cannot start "Share subtree…": the only
  entry is the block editor's right-click menu, and no touch ever sends a
  right click, so every right-click menu is unreachable on touch.
---

## Bug
Found by dogfooding on the phone. "Share subtree…" and "Copy block ID" live
only in the editor's context menu (`context_menu_extender` in
`frontends/gpui/src/views/editor_view.rs`). The gpui-component input opens that
menu on a right mouse down. gpui-mobile turns touches into mouse events itself
(gpui-mobile src/android/window.rs and src/ios/window.rs): a tap is a left click, a drag a
scroll, and a finger held still is a left click on lift. Nothing sends a right
click, so the image and pie menus are unreachable too.

## Root cause
- The touch state machine of gpui-mobile knew taps and scrolls only; a long
  press, the platform convention for a context menu on Android and iOS, did
  not exist.
- No touch-first entry for sharing existed elsewhere (the mobile action bar
  lists ops, and `share_subtree` is not one of them).
- Even with the menu open, its "Share subtree…" did nothing on a phone. The
  mobile boot opens its window with `launch_holon_window_rebindable`
  (`frontends/gpui/src/mobile.rs`), which passes no share backend to
  `launch_holon_window_impl` (`frontends/gpui/src/lib.rs`). That function
  installs the `ShareTrigger` global only when a backend is present, so the
  menu item only logged "ShareTrigger global missing". Desktop opens its window
  through `launch_holon_window_with_engine_and_share` and was not affected.

## Missing piece
- Environment: no test sent touch input. Windowed tests click with a mouse,
  where a right click exists, so every context menu was reachable in tests and
  none on the device.
- Litmus (COVERAGE vs ENVIRONMENT): the interaction (open the menu, pick an
  item) is generatable with a mouse; the failing path, finger input through
  gpui-mobile's classifier, did not exist in the test environment.
- The windowed test window is opened the same way as the mobile one, so once a
  touch could open the menu, the test showed the inert item too.
- Model: none. The bug is a missing input mapping and a missing wiring, not an
  order of events.

## Remedy
- gpui-mobile: a pure `TouchClassifier` shared by Android and iOS; a finger
  held still for `LONG_PRESS` sends a right click. Its host PBT draws holds
  below, at and above the threshold, moves below, at and above the slop, a
  second finger and a cancel.
- Holon: the test touch helpers call that classifier, and a windowed PBT
  long-presses a drawn row's editor and taps a drawn menu item.
- The mobile boot hands its share backend to the window launch, so the
  `ShareTrigger` global is installed on Android and iOS as on desktop.
- The mobile action bar offers "Share…" for the focused block.
