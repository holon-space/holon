---
id: 2026-12-27-copy-and-paste-on-android-stay-inside-the-app
date: 2026-12-27
gap: ENVIRONMENT
secondary: ORACLE
model: none
status: PARTIAL
summary: >-
  On Android a text copied in Holon cannot be pasted in another app and the other
  way round, so an invite can neither leave a phone nor come into one.
---

## Bug
A test with two copies of the app on one Android emulator: "Copy invite" in the
first app says "Invite copied to the clipboard", "Paste" in the second app says
"The field holds no invite". Found by an agent that tried the pairing by the
screen.

## Root cause
The Android part of gpui-mobile keeps the copied text in a variable of the
program (`AndroidClipboard` in its Android platform code). It never calls
Android's `ClipboardManager`.

gpui's calls for the clipboard have no error: a refused copy returns nothing, a
refused paste returns `None`. `pairing_ui.rs` and `share_ui.rs` turned `None`
into an empty text, so a paste that failed emptied the field and gave no reason.

## Missing piece
- Keystone: the headless driver has no clipboard of a system, and no test runs on
  Android. The interaction can be drawn, the failing code does not run there.
- Would an invariant have gone red? For the store inside the program: no, a test
  in one process reads back what it wrote. For the paste without a text: no
  property pasted from a clipboard that holds no text.

## Remedy
- gpui-mobile reads and writes the clipboard of the system and gives the reason
  of a refusal.
- `frontends/gpui/src/clipboard.rs` shows that reason, and marks an invite and a
  share ticket as sensitive, so that Android hides them in its preview.
- `pairing_entry_windowed.rs` pastes from a clipboard that holds a picture.
- Open: a test that runs on Android by itself. The way between two apps is a run
  by hand on the emulator.
