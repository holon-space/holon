//! Asks the terminal whether it speaks the kitty keyboard protocol. blit
//! reads Ctrl and Alt chords only through that protocol and never asks.

use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::time::Duration;

use anyhow::Context;
use blit::input::Input;
use blit::input::Key;
use blit::input::KeyInput;
use blit::input::Modifiers;

/// Shown in the status bar at start when the terminal did not confirm the
/// protocol.
pub const NOTE: &str = "No kitty keyboard protocol: Ctrl/Alt keys do not arrive; to quit, close the terminal or send SIGINT";

/// The status line at start.
pub fn startup_status(confirmed: bool) -> &'static str {
    if confirmed { "Ready" } else { NOTE }
}

/// The protocol flags query, then primary device attributes. Every terminal
/// answers the second; a protocol terminal answers the first before it.
pub const QUERY: &[u8] = b"\x1b[?u\x1b[c";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reply {
    Confirmed,
    NotConfirmed,
    Incomplete,
}

/// What the terminal sent back after [`QUERY`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classified {
    pub reply: Reply,
    /// Every byte that is no reply (keys typed before or between the
    /// replies), in order.
    pub typed: Vec<u8>,
}

/// Classifies the bytes the terminal sent back after [`QUERY`].
/// The reply is complete only at the attributes, so none of it is left
/// queued for the session to read as keys.
pub fn classify(bytes: &[u8]) -> Classified {
    let mut typed = Vec::new();
    let mut rest = bytes;
    let mut flags = false;
    while let Some(start) = find(rest, b"\x1b[?") {
        typed.extend_from_slice(&rest[..start]);
        let body = &rest[start + 3..];
        let params = body
            .iter()
            .take_while(|b| b.is_ascii_digit() || **b == b';')
            .count();
        let reply = match body.get(params) {
            Some(b'u') if params > 0 => {
                flags = true;
                rest = &body[params + 1..];
                continue;
            }
            Some(b'c') if flags => Reply::Confirmed,
            Some(b'c') => Reply::NotConfirmed,
            None => {
                typed.extend_from_slice(&rest[start..]);
                return Classified {
                    reply: Reply::Incomplete,
                    typed,
                };
            }
            Some(_) => {
                typed.extend_from_slice(&rest[start..start + 3 + params]);
                rest = &body[params..];
                continue;
            }
        };
        typed.extend_from_slice(&body[params + 1..]);
        return Classified { reply, typed };
    }
    typed.extend_from_slice(rest);
    Classified {
        reply: Reply::Incomplete,
        typed,
    }
}

/// Turns keys typed before the session opened, in the legacy encoding the
/// terminal sends without the protocol, into inputs. A sequence this does not
/// know is logged and dropped.
pub fn legacy_inputs(bytes: &[u8]) -> Vec<Input<i32>> {
    let key = |key| Input::Key(KeyInput::new(key));
    let mut inputs = Vec::new();
    let mut text = String::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let (input, used) = match rest {
            [b'\x1b', b'[' | b'O', b'A', ..] => (key(Key::ArrowUp), 3),
            [b'\x1b', b'[' | b'O', b'B', ..] => (key(Key::ArrowDown), 3),
            [b'\x1b', b'[' | b'O', b'C', ..] => (key(Key::ArrowRight), 3),
            [b'\x1b', b'[' | b'O', b'D', ..] => (key(Key::ArrowLeft), 3),
            [b'\x1b', b'[' | b'O', b'H', ..] => (key(Key::Home), 3),
            [b'\x1b', b'[' | b'O', b'F', ..] => (key(Key::End), 3),
            [b'\x1b', b'[', b'3', b'~', ..] => (key(Key::Delete), 4),
            [b'\x1b', b'[' | b'O', ..] => {
                let end = rest[2..]
                    .iter()
                    .position(|b| (0x40..=0x7e).contains(b))
                    .map_or(rest.len(), |i| i + 3);
                tracing::warn!(
                    "dropping an unknown key sequence typed before the session: {:?}",
                    String::from_utf8_lossy(&rest[..end])
                );
                (Input::None, end)
            }
            [b'\x1b', ..] => (key(Key::Escape), 1),
            [b'\r', ..] => (key(Key::Enter), 1),
            [b'\t', ..] => (key(Key::Tab), 1),
            [0x7f, ..] => (key(Key::Backspace), 1),
            [c @ 0x01..=0x1a, ..] => (
                Input::Key(KeyInput {
                    modifiers: Modifiers::CONTROL,
                    ..KeyInput::new(Key::Character(char::from(c + b'a' - 1)))
                }),
                1,
            ),
            _ => {
                let len = utf8_len(rest[0]).min(rest.len());
                match std::str::from_utf8(&rest[..len]) {
                    Ok(s) => text.push_str(s),
                    Err(e) => tracing::warn!(
                        "dropping a byte typed before the session that is no UTF-8: {:?} ({e})",
                        &rest[..len]
                    ),
                }
                rest = &rest[len.max(1)..];
                continue;
            }
        };
        if !text.is_empty() {
            inputs.push(Input::Text(std::mem::take(&mut text)));
        }
        if !matches!(input, Input::None) {
            inputs.push(input);
        }
        rest = &rest[used..];
    }
    if !text.is_empty() {
        inputs.push(Input::Text(text));
    }
    inputs
}

fn utf8_len(first: u8) -> usize {
    match first.leading_ones() {
        2 => 2,
        3 => 3,
        4 => 4,
        _ => 1,
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Sends [`QUERY`] to the controlling terminal in raw mode and reads the
/// reply. A terminal that does not answer within `wait` counts as not
/// confirming; the caller shows [`NOTE`]. The probe reads keys typed before
/// the reply off the terminal, so it hands them back in `typed`.
pub fn probe(wait: Duration) -> anyhow::Result<Classified> {
    let mut tty = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .context("opening /dev/tty to ask for the kitty keyboard protocol")?;
    let raw = RawMode::enter(&tty)?;
    let answer = ask(&mut tty, wait);
    raw.leave(&tty)?;
    let answer = answer?;
    if answer.reply == Reply::Incomplete {
        tracing::warn!("the terminal did not answer the keyboard protocol query within {wait:?}");
    }
    Ok(answer)
}

/// `wait` bounds each silence between reply bytes, so a silent terminal ends
/// the probe after `wait`.
fn ask(tty: &mut File, wait: Duration) -> anyhow::Result<Classified> {
    tty.write_all(QUERY)
        .context("writing the keyboard protocol query")?;
    tty.flush()
        .context("flushing the keyboard protocol query")?;
    let mut got = Vec::new();
    loop {
        let answer = classify(&got);
        if answer.reply != Reply::Incomplete {
            return Ok(answer);
        }
        // select, not poll: macOS poll reports /dev/tty as POLLNVAL at once,
        // and the read after it blocks until a key arrives.
        let fd = tty.as_raw_fd();
        // SAFETY: fd_set is plain data; FD_ZERO/FD_SET fill it for one open fd.
        let mut readable: libc::fd_set = unsafe { std::mem::zeroed() };
        unsafe {
            libc::FD_ZERO(&mut readable);
            libc::FD_SET(fd, &mut readable);
        }
        let mut timeout = libc::timeval {
            tv_sec: wait.as_secs() as libc::time_t,
            tv_usec: wait.subsec_micros() as libc::suseconds_t,
        };
        // SAFETY: valid pointers for the duration of the call.
        let ready = unsafe {
            libc::select(
                fd + 1,
                &mut readable,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut timeout,
            )
        };
        if ready < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e).context("waiting for the keyboard protocol reply");
        }
        if ready == 0 {
            return Ok(classify(&got));
        }
        // One byte per read, so keys typed after the reply stay queued for the
        // session.
        let mut buf = [0u8; 1];
        let n = tty
            .read(&mut buf)
            .context("reading the keyboard protocol reply")?;
        if n == 0 {
            return Ok(classify(&got));
        }
        got.extend_from_slice(&buf[..n]);
    }
}

struct RawMode(libc::termios);

impl RawMode {
    fn enter(tty: &File) -> anyhow::Result<Self> {
        // SAFETY: termios is plain data; tcgetattr fills it.
        let mut original: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(tty.as_raw_fd(), &mut original) } != 0 {
            return Err(std::io::Error::last_os_error()).context("reading the terminal mode");
        }
        let mut raw = original;
        // SAFETY: raw is a valid termios.
        unsafe { libc::cfmakeraw(&mut raw) };
        if unsafe { libc::tcsetattr(tty.as_raw_fd(), libc::TCSANOW, &raw) } != 0 {
            return Err(std::io::Error::last_os_error()).context("setting raw terminal mode");
        }
        Ok(Self(original))
    }

    fn leave(self, tty: &File) -> anyhow::Result<()> {
        if unsafe { libc::tcsetattr(tty.as_raw_fd(), libc::TCSANOW, &self.0) } != 0 {
            return Err(std::io::Error::last_os_error()).context("restoring the terminal mode");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use blit::input::Input;
    use blit::input::Key;
    use blit::input::KeyInput;
    use blit::input::Modifiers;
    use proptest::prelude::*;

    use super::Reply;
    use super::classify;
    use super::legacy_inputs;

    /// One key typed before the session opened: its legacy bytes and the
    /// input it stands for (`Err` for a character of a text run).
    fn typed_key() -> impl Strategy<Value = (Vec<u8>, Result<Input<i32>, char>)> {
        let key = |bytes: &[u8], key| (bytes.to_vec(), Ok(Input::Key(KeyInput::new(key))));
        let ctrl_q = Input::Key(KeyInput {
            modifiers: Modifiers::CONTROL,
            ..KeyInput::new(Key::Character('q'))
        });
        let special = vec![
            key(b"\x1b[A", Key::ArrowUp),
            key(b"\x1bOB", Key::ArrowDown),
            key(b"\x1b[C", Key::ArrowRight),
            key(b"\x1bOD", Key::ArrowLeft),
            key(b"\x1b[H", Key::Home),
            key(b"\x1bOF", Key::End),
            key(b"\x1b[3~", Key::Delete),
            key(b"\x1b", Key::Escape),
            key(b"\r", Key::Enter),
            key(b"\t", Key::Tab),
            key(b"\x7f", Key::Backspace),
            (b"\x11".to_vec(), Ok(ctrl_q)),
        ];
        prop_oneof![
            1 => "[a-zé€🙂 ]".prop_map(|c: String| {
                let char = c.chars().next().unwrap();
                (c.into_bytes(), Err(char))
            }),
            1 => prop::sample::select(special),
        ]
    }

    /// Keys typed early, in legacy encoding: their bytes and their inputs,
    /// with neighbouring characters merged into one text run as blit does.
    fn noise() -> impl Strategy<Value = (Vec<u8>, Vec<Input<i32>>)> {
        prop::collection::vec(typed_key(), 0..6).prop_map(|keys| {
            let mut bytes = Vec::new();
            let mut inputs: Vec<Input<i32>> = Vec::new();
            for (b, input) in keys {
                bytes.extend(b);
                match (input, inputs.last_mut()) {
                    (Err(c), Some(Input::Text(run))) => run.push(c),
                    (Err(c), _) => inputs.push(Input::Text(c.to_string())),
                    (Ok(input), _) => inputs.push(input),
                }
            }
            (bytes, inputs)
        })
    }

    fn device_attributes() -> impl Strategy<Value = Vec<u8>> {
        prop::collection::vec(1u16..100, 1..6).prop_map(|params| {
            let joined: Vec<String> = params.iter().map(u16::to_string).collect();
            format!("\x1b[?{}c", joined.join(";")).into_bytes()
        })
    }

    /// A whole answer with keys typed before, between and after the replies:
    /// its bytes, whether it confirms the protocol, and the typed bytes.
    fn reply() -> impl Strategy<Value = (Vec<u8>, bool, Vec<u8>)> {
        (
            noise(),
            prop::option::of(0u16..32),
            noise(),
            device_attributes(),
            noise(),
        )
            .prop_map(
                |((before, _), flags, (between, _), attributes, (after, _))| {
                    let mut bytes = before.clone();
                    if let Some(flags) = flags {
                        bytes.extend(format!("\x1b[?{flags}u").into_bytes());
                    }
                    bytes.extend(&between);
                    bytes.extend(attributes);
                    bytes.extend(&after);
                    (bytes, flags.is_some(), [before, between, after].concat())
                },
            )
    }

    fn check(bytes: &[u8], confirms: bool, typed: &[u8]) {
        let want = if confirms {
            Reply::Confirmed
        } else {
            Reply::NotConfirmed
        };
        let whole = classify(bytes);
        assert_eq!(whole.reply, want, "{:?}", String::from_utf8_lossy(bytes));
        assert_eq!(
            whole.typed,
            typed,
            "typed keys lost or changed in {:?}",
            String::from_utf8_lossy(bytes)
        );
        for cut in 0..bytes.len() {
            let got = classify(&bytes[..cut]).reply;
            assert!(
                got == Reply::Incomplete || got == want,
                "prefix {:?} classified {got:?}, whole reply {want:?}",
                String::from_utf8_lossy(&bytes[..cut])
            );
        }
    }

    #[test]
    fn known_terminal_replies() {
        check(b"\x1b[?1u\x1b[?62;22c", true, b"");
        check(b"\x1b[?0u\x1b[?1;2c", true, b"");
        check(b"\x1b[?64;1;2;6;9;15;16;17;18;21;22;28c", false, b"");
        check(b"q\x1b[A\x1b[?6c", false, b"q\x1b[A");
        check(b" \x1b[?1uj\x1b[?62c\r", true, b" j\r");
        assert_eq!(classify(b"").reply, Reply::Incomplete);
        assert_eq!(classify(b"\x1b[?1u").reply, Reply::Incomplete);
        assert_eq!(classify(b"x\x1b[?1").typed, b"x\x1b[?1");
    }

    proptest! {
        #[test]
        fn a_reply_confirms_exactly_when_it_carries_the_flags_and_keeps_typed_keys(
            (bytes, confirms, typed) in reply()
        ) {
            check(&bytes, confirms, &typed);
        }

        #[test]
        fn typed_keys_decode_to_their_inputs((bytes, inputs) in noise()) {
            prop_assert_eq!(legacy_inputs(&bytes), inputs);
        }
    }
}
