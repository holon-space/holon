# holon-blit

A Holon frontend on [blit](https://github.com/nicoburniske/blit), beside the
holon-tui terminal frontend in `frontends/tui`. One renderer (`src/render`) builds
the view model through the `Gfx` adapter (`src/gfx.rs`), so the terminal and
the desktop window draw the same widgets. blit comes from the fork
[holon-space/blit](https://github.com/holon-space/blit), which adds
`Session::with_input` (keys typed before the session opened).

## Binaries

- `holon-blit`: the terminal frontend.
  `cargo run -p holon-blit --bin holon-blit`
- `holon-blit-desktop`: the same renderer in a native window (CPU renderer).
  `cargo run -p holon-blit --features desktop --bin holon-blit-desktop`

Both take the flags of the other frontends (`--vault-root`, `--db-path`,
...) and start the embedded MCP server as `holon-tui` does. The
terminal frontend logs to `~/.config/holon/blit.log`.

## Terminal: kitty keyboard protocol only

blit reads Ctrl and Alt chords only through the kitty keyboard protocol. At
start, holon-blit asks the terminal whether it speaks the protocol. When the
terminal does not confirm it, the status bar shows a note: Ctrl/Alt keys do
not arrive, so Ctrl+Q does not quit. On such a terminal no typed key quits,
not even Ctrl+C (raw mode makes it a plain byte): close the terminal or send
SIGINT (`kill -INT <pid>`). Use a terminal with the protocol (kitty, WezTerm,
Ghostty, foot, iTerm2 with the option on).

Keys typed while holon-blit starts mean what they mean after the first
frame: from its first act until blit's session takes the terminal over,
holon-blit keeps the terminal from editing typed keys (no line editing, no
echo), and the keyboard protocol question hands the keys it reads to blit's
parser. A quit, a start error, a panic and a stop signal (SIGINT, SIGTERM,
SIGHUP) give the terminal its mode back. Known limits:

- Ctrl+C, Ctrl+\ and Ctrl+Z typed during start are signals; after the first
  frame they are keys. Ctrl+C asks for a stop that happens after the start
  ends, through the normal shutdown; it does not end a hung start. Ctrl+\
  ends holon-blit, also a hung start, and Ctrl+Z stops it, both with the
  terminal in the start mode (no echo); `stty sane` gives the shell its mode
  back.
- Keys typed before holon-blit starts belong to the shell that starts it.
- The first frame handles the keys typed during start before anything is on
  screen, so keys that act on a row (arrows, Tab, Enter, the leader chords)
  do nothing then.

## Desktop window gaps

The window shows these gaps in its status bar:

- no accessibility tree
- no IME pre-edit (composed input arrives only when committed)
- no font fallback (glyphs outside the loaded font do not show)

## Widgets without a blit counterpart

These view-model widgets draw a visible `[<name> missing]` placeholder above
their children, in the terminal and in the window:

- `drawer`
- `view_mode_switcher`
- `tree_item`
- `expand_toggle`
- `divider`
- `accordion`

## Tests

- `cargo test -p holon-blit --lib`: key mapping, the keyboard protocol reply,
  typed bursts into the edit buffer.
- `cargo test -p holon-blit --test blit_ui_pbt`: the composed UI property test
  over a headless blit tree (`PROPTEST_SEED`, `PBT_NUM_STEPS`,
  `HOLON_PBT_WEIGHTS` as in `frontends/tui/tests/tui_ui_pbt.rs`).
- `cargo test -p holon-blit --test blit_process`: `holon-blit` on a
  pseudo-terminal: the protocol note, keys typed during start, stop
  signals, the terminal mode after every ending, a dead terminal, stderr and
  MCP.
