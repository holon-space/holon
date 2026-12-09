//! evdev touch input: one finger, mapped to screen pixels.
use std::collections::VecDeque;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::path::PathBuf;

use blit::Point;
use blit::input::Input;
use blit::input::TouchPhase;

use crate::Error;

const EV_SYN: u16 = 0x00;
const EV_ABS: u16 = 0x03;
const SYN_REPORT: u16 = 0x00;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputEvent {
    tv_sec: libc::c_long,
    tv_usec: libc::c_long,
    kind: u16,
    code: u16,
    value: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputAbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

/// Maps raw axis values to screen pixels.
#[derive(Clone, Copy, Debug)]
pub struct TouchCalibration {
    pub width: f32,
    pub height: f32,
    pub swap_axes: bool,
    pub mirror_x: bool,
    pub mirror_y: bool,
}

pub struct TouchInput {
    path: PathBuf,
    file: File,
    cal: TouchCalibration,
    min_x: f32,
    max_x: f32,
    min_y: f32,
    max_y: f32,
    slot: usize,
    tracking_id: i32,
    down: bool,
    dirty: bool,
    raw_x: i32,
    raw_y: i32,
    queue: VecDeque<Input<f32>>,
}

impl TouchInput {
    /// Opens an evdev touch device and grabs it, so no other process (on a
    /// Kindle: the system UI) reads its touches.
    pub fn open(path: &Path, cal: TouchCalibration) -> Result<Self, Error> {
        let file = OpenOptions::new()
            .read(true)
            .open(path)
            .map_err(|e| Error::io(path, "open", e))?;
        let (abs_x, abs_y) = probe_abs_axes(file.as_raw_fd()).ok_or_else(|| {
            Error::device(path, "no absolute touch axes: not an evdev touch screen")
        })?;
        const EVIOCGRAB: libc::c_ulong = 0x4004_4590;
        // safety: EVIOCGRAB reads one int
        if unsafe { libc::ioctl(file.as_raw_fd(), EVIOCGRAB as _, 1 as libc::c_int) } < 0 {
            return Err(Error::os(path, "grab"));
        }
        Ok(Self {
            path: path.to_path_buf(),
            file,
            cal,
            min_x: abs_x.minimum as f32,
            max_x: abs_x.maximum as f32,
            min_y: abs_y.minimum as f32,
            max_y: abs_y.maximum as f32,
            slot: 0,
            tracking_id: -1,
            down: false,
            dirty: false,
            raw_x: 0,
            raw_y: 0,
            queue: VecDeque::new(),
        })
    }

    /// The first device under `dir` named `event<N>` (N in 0..16) that opens
    /// as a touch screen.
    pub fn find(dir: &Path, cal: TouchCalibration) -> Result<Self, Error> {
        let mut refused = Vec::new();
        for n in 0..16 {
            let path = dir.join(format!("event{n}"));
            if !path.exists() {
                continue;
            }
            match Self::open(&path, cal) {
                Ok(touch) => return Ok(touch),
                Err(e) => refused.push(e.to_string()),
            }
        }
        Err(Error::device(
            dir,
            format!("no touch screen among event0..15: {refused:?}"),
        ))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The next touch, waiting up to `timeout_ms` (-1: no limit); `None`
    /// when the wait ends without one or a signal interrupts it.
    pub fn poll_event(&mut self, timeout_ms: libc::c_int) -> Result<Option<Input<f32>>, Error> {
        if let Some(ev) = self.queue.pop_front() {
            return Ok(Some(ev));
        }
        let mut pfd = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // safety: pfd is one valid pollfd
        let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if ready < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                return Ok(None);
            }
            return Err(Error::io(&self.path, "poll", e));
        }
        if ready == 0 {
            return Ok(None);
        }

        let mut buf = [0u8; std::mem::size_of::<InputEvent>() * 32];
        let n = self
            .file
            .read(&mut buf)
            .map_err(|e| Error::io(&self.path, "read", e))?;
        let count = n / std::mem::size_of::<InputEvent>();

        for i in 0..count {
            let start = i * std::mem::size_of::<InputEvent>();
            // safety: InputEvent is plain old data and slice has exact size
            let ev: InputEvent = unsafe { std::ptr::read_unaligned(buf[start..].as_ptr().cast()) };
            match (ev.kind, ev.code) {
                (EV_ABS, ABS_MT_SLOT) => self.slot = ev.value.max(0) as usize,
                (EV_ABS, ABS_MT_TRACKING_ID) if self.slot == 0 => {
                    self.tracking_id = ev.value;
                    self.dirty = true;
                }
                (EV_ABS, ABS_MT_POSITION_X | ABS_X) if self.slot == 0 => {
                    self.raw_x = ev.value;
                    self.dirty = true;
                }
                (EV_ABS, ABS_MT_POSITION_Y | ABS_Y) if self.slot == 0 => {
                    self.raw_y = ev.value;
                    self.dirty = true;
                }
                (EV_SYN, SYN_REPORT) if self.dirty => {
                    self.dirty = false;
                    let position = self.map_point(self.raw_x, self.raw_y);
                    if self.tracking_id >= 0 {
                        let phase = if self.down {
                            TouchPhase::Move
                        } else {
                            TouchPhase::Down
                        };
                        self.down = true;
                        let ev = Input::Touch {
                            id: 0,
                            position,
                            phase,
                        };
                        // coalesce consecutive move events so slow e-ink
                        // refreshes never lag behind
                        if phase == TouchPhase::Move
                            && matches!(
                                self.queue.back(),
                                Some(Input::Touch {
                                    phase: TouchPhase::Move,
                                    ..
                                })
                            )
                        {
                            *self.queue.back_mut().unwrap() = ev;
                        } else {
                            self.queue.push_back(ev);
                        }
                    } else if self.down {
                        self.down = false;
                        self.queue.push_back(Input::Touch {
                            id: 0,
                            position,
                            phase: TouchPhase::Up,
                        });
                    }
                }
                _ => {}
            }
        }
        Ok(self.queue.pop_front())
    }

    fn map_point(&self, rx: i32, ry: i32) -> Point<f32> {
        let mut nx = ((rx as f32 - self.min_x) / (self.max_x - self.min_x)).clamp(0.0, 1.0);
        let mut ny = ((ry as f32 - self.min_y) / (self.max_y - self.min_y)).clamp(0.0, 1.0);
        if self.cal.swap_axes {
            std::mem::swap(&mut nx, &mut ny);
        }
        if self.cal.mirror_x {
            nx = 1.0 - nx;
        }
        if self.cal.mirror_y {
            ny = 1.0 - ny;
        }
        Point::new(nx * self.cal.width, ny * self.cal.height)
    }
}

fn probe_abs_axes(fd: libc::c_int) -> Option<(InputAbsInfo, InputAbsInfo)> {
    // EVIOCGABS(axis) = _IOR('E', 0x40 + axis, struct input_absinfo)
    let eviocgabs = |axis: u16| -> libc::c_ulong {
        let size = std::mem::size_of::<InputAbsInfo>() as libc::c_ulong;
        (2u64 << 30) as libc::c_ulong
            | (size << 16)
            | ((b'E' as libc::c_ulong) << 8)
            | (0x40 + axis as libc::c_ulong)
    };
    let read_abs = |axis: u16| -> Option<InputAbsInfo> {
        let mut info = InputAbsInfo::default();
        // safety: ioctl writes into valid InputAbsInfo
        let rc = unsafe { libc::ioctl(fd, eviocgabs(axis) as _, &mut info) };
        (rc == 0 && info.maximum > info.minimum).then_some(info)
    };
    if let (Some(x), Some(y)) = (read_abs(ABS_MT_POSITION_X), read_abs(ABS_MT_POSITION_Y)) {
        return Some((x, y));
    }
    if let (Some(x), Some(y)) = (read_abs(ABS_X), read_abs(ABS_Y)) {
        return Some((x, y));
    }
    None
}
