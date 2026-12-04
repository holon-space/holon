//! Asks the terminal whether it speaks the kitty keyboard protocol. blit
//! reads Ctrl and Alt chords only through that protocol and never asks.

use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::time::Duration;

use anyhow::Context;

/// Shown in the status bar at start when the terminal did not confirm the
/// protocol.
pub const NOTE: &str = "This terminal did not confirm the kitty keyboard protocol: Ctrl/Alt keys (Ctrl+Q quits) do not arrive";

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

/// Classifies the bytes the terminal sent back after [`QUERY`]. Bytes that
/// are no reply (keys typed before the reply) are skipped.
/// The reply is complete only at the attributes, so none of it is left
/// queued for the session to read as keys.
pub fn classify(bytes: &[u8]) -> Reply {
    let mut rest = bytes;
    let mut flags = false;
    while let Some(start) = find(rest, b"\x1b[?") {
        let body = &rest[start + 3..];
        let params = body
            .iter()
            .take_while(|b| b.is_ascii_digit() || **b == b';')
            .count();
        match body.get(params) {
            Some(b'u') if params > 0 => flags = true,
            Some(b'c') if flags => return Reply::Confirmed,
            Some(b'c') => return Reply::NotConfirmed,
            None => return Reply::Incomplete,
            Some(_) => {}
        }
        rest = &body[params..];
    }
    Reply::Incomplete
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Sends [`QUERY`] to the controlling terminal in raw mode and reads the
/// reply. A terminal that does not answer within `wait` counts as not
/// confirming; the caller shows [`NOTE`].
pub fn probe(wait: Duration) -> anyhow::Result<bool> {
    let mut tty = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .context("opening /dev/tty to ask for the kitty keyboard protocol")?;
    let raw = RawMode::enter(&tty)?;
    let answer = ask(&mut tty, wait);
    raw.leave(&tty)?;
    let reply = answer?;
    if reply == Reply::Incomplete {
        tracing::warn!("the terminal did not answer the keyboard protocol query within {wait:?}");
    }
    Ok(reply == Reply::Confirmed)
}

/// `wait` bounds each silence between reply bytes, so a silent terminal ends
/// the probe after `wait`.
fn ask(tty: &mut File, wait: Duration) -> anyhow::Result<Reply> {
    tty.write_all(QUERY)
        .context("writing the keyboard protocol query")?;
    tty.flush()
        .context("flushing the keyboard protocol query")?;
    let mut got = Vec::new();
    loop {
        let reply = classify(&got);
        if reply != Reply::Incomplete {
            return Ok(reply);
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
            return Ok(Reply::Incomplete);
        }
        // One byte per read, so keys typed after the reply stay queued for the
        // session.
        let mut buf = [0u8; 1];
        let n = tty
            .read(&mut buf)
            .context("reading the keyboard protocol reply")?;
        if n == 0 {
            return Ok(Reply::Incomplete);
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
    use proptest::prelude::*;

    use super::Reply;
    use super::classify;

    /// Bytes a terminal may send before its reply: keys typed early, in
    /// legacy encoding.
    fn noise() -> impl Strategy<Value = Vec<u8>> {
        prop::collection::vec(
            prop_oneof![
                "[a-z ]".prop_map(String::into_bytes),
                Just(b"\x1b[A".to_vec()),
                Just(b"\x1bOB".to_vec()),
                Just(b"\x1b[3~".to_vec()),
            ],
            0..4,
        )
        .prop_map(|parts| parts.concat())
    }

    fn device_attributes() -> impl Strategy<Value = Vec<u8>> {
        prop::collection::vec(1u16..100, 1..6).prop_map(|params| {
            let joined: Vec<String> = params.iter().map(u16::to_string).collect();
            format!("\x1b[?{}c", joined.join(";")).into_bytes()
        })
    }

    /// A whole reply and whether it confirms the protocol.
    fn reply() -> impl Strategy<Value = (Vec<u8>, bool)> {
        (noise(), prop::option::of(0u16..32), device_attributes()).prop_map(
            |(noise, flags, attributes)| {
                let mut bytes = noise;
                if let Some(flags) = flags {
                    bytes.extend(format!("\x1b[?{flags}u").into_bytes());
                }
                bytes.extend(attributes);
                (bytes, flags.is_some())
            },
        )
    }

    fn check(bytes: &[u8], confirms: bool) {
        let want = if confirms {
            Reply::Confirmed
        } else {
            Reply::NotConfirmed
        };
        assert_eq!(
            classify(bytes),
            want,
            "{:?}",
            String::from_utf8_lossy(bytes)
        );
        for cut in 0..bytes.len() {
            let got = classify(&bytes[..cut]);
            assert!(
                got == Reply::Incomplete || got == want,
                "prefix {:?} classified {got:?}, whole reply {want:?}",
                String::from_utf8_lossy(&bytes[..cut])
            );
        }
    }

    #[test]
    fn known_terminal_replies() {
        check(b"\x1b[?1u\x1b[?62;22c", true);
        check(b"\x1b[?0u\x1b[?1;2c", true);
        check(b"\x1b[?64;1;2;6;9;15;16;17;18;21;22;28c", false);
        check(b"q\x1b[A\x1b[?6c", false);
        assert_eq!(classify(b""), Reply::Incomplete);
        assert_eq!(classify(b"\x1b[?1u"), Reply::Incomplete);
    }

    proptest! {
        #[test]
        fn a_reply_confirms_exactly_when_it_carries_the_flags((bytes, confirms) in reply()) {
            check(&bytes, confirms);
        }
    }
}
