---
id: 2026-12-27-the-phone-shows-nothing-until-the-pages-are-there
date: 2026-12-27
gap: ORACLE
secondary: ENVIRONMENT
model: UNMODELLED
status: FIXED
summary: >-
  When Holon starts on a phone, the screen stays black until the pages are
  there, from 7 seconds up to several minutes, and nothing says that it works.
---

## Bug
- Found by an agent on the Android emulator, with made-up data (holon-work #2543)
- Black screen: 7.3 s at a plain start, 13.8 s after a join of 1,039 lines, more than 6 minutes at the first look at a folder with 40,000 new lines
- An error of the start came only at the end of the same black time

## Root cause
- `open_holon_window` (`frontends/gpui/src/mobile.rs`) waited for the whole start before it opened the first window
- The start opens the store, joins the pages of two devices and reads the files, so its length grows with the data

## Missing piece
- Can the keystone reach the state? Yes, each boot passes it. The keystone has no window and waits until the start is over
- Would an invariant go red? No. No test asked what a person sees while the start runs
- The window tests open their window over a session that is ready, so the order of the phone did not run there
- Model: the start had one fixed order and no race. A spec does not pay off: the fault is that the window came last

## Remedy
- The first window opens before the store. It names the step of the start, and the pages or the error take its place in the same window
- `start_picture_windowed`: a property test that holds each step of a drawn start and looks at the window. Red before the change, because there is no window while a step is held
- Not covered: the desktop start, and the time on a real phone
