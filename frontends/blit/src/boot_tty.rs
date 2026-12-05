//! The terminal mode while holon-blit boots: from the first act of `main`
//! until blit's session takes the terminal over, the line discipline passes
//! every typed byte through unedited, so a key typed during the boot reaches
//! blit's parser as it would after the first frame.

use std::fs::File;
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;

use anyhow::Context;

/// The input side of raw mode. ISIG stays: Ctrl+C typed during the boot asks
/// for a stop after the boot ends, Ctrl+\ ends a hung boot and Ctrl+Z suspends
/// it (full raw mode would make both data). IXON goes, since it eats Ctrl+S and
/// Ctrl+Q.
pub fn input_raw(mut mode: libc::termios) -> libc::termios {
    mode.c_lflag &= !(libc::ICANON | libc::ECHO | libc::IEXTEN);
    mode.c_iflag &= !(libc::ICRNL | libc::IXON);
    mode
}

/// The terminal in [`input_raw`] mode; gives the terminal its mode back on
/// [`BootTty::restore`], or when a panic unwinds past it.
pub struct BootTty {
    tty: File,
    saved: libc::termios,
    restored: bool,
}

impl BootTty {
    pub fn enter() -> anyhow::Result<Self> {
        let tty = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .context("opening /dev/tty to set its boot mode")?;
        // SAFETY: termios is plain data; tcgetattr fills it.
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(tty.as_raw_fd(), &mut saved) } != 0 {
            return Err(std::io::Error::last_os_error()).context("reading the terminal mode");
        }
        set(&tty, &input_raw(saved)).context("setting the boot terminal mode")?;
        Ok(Self {
            tty,
            saved,
            restored: false,
        })
    }

    pub fn restore(mut self) -> anyhow::Result<()> {
        self.restored = true;
        set(&self.tty, &self.saved).context("giving the terminal its mode back")
    }
}

impl Drop for BootTty {
    fn drop(&mut self) {
        if !self.restored && std::thread::panicking() {
            if let Err(e) = set(&self.tty, &self.saved) {
                eprintln!("giving the terminal its mode back after a panic: {e}");
            }
        }
    }
}

fn set(tty: &File, mode: &libc::termios) -> std::io::Result<()> {
    // SAFETY: a valid fd and termios for the duration of the call.
    if unsafe { libc::tcsetattr(tty.as_raw_fd(), libc::TCSANOW, mode) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
