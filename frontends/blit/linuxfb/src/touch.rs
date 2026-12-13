//! evdev touch input: multi-touch slots, mapped to screen pixels.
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

pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_ABS: u16 = 0x03;
pub const SYN_REPORT: u16 = 0x00;
pub const ABS_MT_SLOT: u16 = 0x2f;
pub const ABS_MT_POSITION_X: u16 = 0x35;
pub const ABS_MT_POSITION_Y: u16 = 0x36;
pub const ABS_MT_TRACKING_ID: u16 = 0x39;
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const BTN_TOUCH: u16 = 0x14a;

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
    cal: Calibration,
    protocol: Protocol,
    slots: Slots,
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
        let protocol = probe_protocol(file.as_raw_fd())
            .map_err(|e| Error::io(path, "read EV_ABS capabilities", e))?;
        let slots = Slots::new(slot_count(file.as_raw_fd()));
        Ok(Self {
            path: path.to_path_buf(),
            file,
            cal: Calibration {
                screen: cal,
                min_x: abs_x.minimum as f32,
                max_x: abs_x.maximum as f32,
                min_y: abs_y.minimum as f32,
                max_y: abs_y.maximum as f32,
            },
            protocol,
            slots,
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
        let (chunks, _) = buf[..n].as_chunks::<{ std::mem::size_of::<InputEvent>() }>();
        let events: Vec<Event> = chunks
            .iter()
            .map(|chunk| {
                // safety: InputEvent is plain old data and the chunk has its
                // exact size
                let ev: InputEvent = unsafe { std::ptr::read_unaligned(chunk.as_ptr().cast()) };
                Event {
                    kind: ev.kind,
                    code: ev.code,
                    value: ev.value,
                }
            })
            .collect();
        let decoded = inputs(&events, self.protocol, &mut self.slots, &self.cal)
            .map_err(|e| Error::device(&self.path, e.to_string()))?;
        self.queue.extend(decoded);
        Ok(self.queue.pop_front())
    }
}

/// How a device reports its fingers; read from its capabilities, never from
/// the stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    /// Type B slots; `ABS_X`/`ABS_Y` and `BTN_TOUCH` only emulate a pointer
    /// for the oldest finger and are ignored.
    Multitouch,
    /// One finger on `ABS_X`/`ABS_Y`, down and up on `BTN_TOUCH`.
    Single,
}

/// One evdev event without its timestamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}

/// The raw axis ranges of a device and where they land on the screen.
#[derive(Clone, Copy, Debug)]
pub struct Calibration {
    pub screen: TouchCalibration,
    pub min_x: f32,
    pub max_x: f32,
    pub min_y: f32,
    pub max_y: f32,
}

impl Calibration {
    fn map_point(&self, rx: i32, ry: i32) -> Point<f32> {
        let mut nx = ((rx as f32 - self.min_x) / (self.max_x - self.min_x)).clamp(0.0, 1.0);
        let mut ny = ((ry as f32 - self.min_y) / (self.max_y - self.min_y)).clamp(0.0, 1.0);
        if self.screen.swap_axes {
            std::mem::swap(&mut nx, &mut ny);
        }
        if self.screen.mirror_x {
            nx = 1.0 - nx;
        }
        if self.screen.mirror_y {
            ny = 1.0 - ny;
        }
        Point::new(nx * self.screen.width, ny * self.screen.height)
    }
}

/// The contacts a device tracks between frames, one per multi-touch slot.
pub struct Slots {
    current: usize,
    contacts: Vec<Contact>,
}

#[derive(Clone, Copy)]
struct Contact {
    tracking_id: i32,
    down: bool,
    dirty: bool,
    raw_x: i32,
    raw_y: i32,
    /// Where the contact that was down at the last frame ended in this frame.
    ended_at: Option<(i32, i32)>,
}

impl Contact {
    fn track(&mut self, tracking_id: i32) {
        if self.down && self.ended_at.is_none() && tracking_id != self.tracking_id {
            self.ended_at = Some((self.raw_x, self.raw_y));
        }
        self.tracking_id = tracking_id;
        self.dirty = true;
    }
}

impl Slots {
    /// No contact down, in a device of `capacity` slots.
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "a touch device has at least one slot");
        let up = Contact {
            tracking_id: -1,
            down: false,
            dirty: false,
            raw_x: 0,
            raw_y: 0,
            ended_at: None,
        };
        Self {
            current: 0,
            contacts: vec![up; capacity],
        }
    }
}

/// An `ABS_MT_SLOT` event named a slot the device does not have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotOutOfRange {
    pub slot: i32,
    pub capacity: usize,
}

impl std::fmt::Display for SlotOutOfRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "touch slot {} outside the {} slots of the device",
            self.slot, self.capacity
        )
    }
}

impl std::error::Error for SlotOutOfRange {}

/// The touches of `events` in kernel order: at each `SYN_REPORT` one
/// `Input::Touch` per slot that changed in that frame, except that a contact
/// that ends and restarts in the frame gives `Up` then `Down`.
pub fn decode(
    events: &[Event],
    protocol: Protocol,
    slots: &mut Slots,
    cal: &Calibration,
) -> Result<Vec<Input<f32>>, SlotOutOfRange> {
    let mut out = Vec::new();
    for ev in events {
        match (ev.kind, ev.code) {
            (EV_ABS, ABS_MT_SLOT) => {
                let capacity = slots.contacts.len();
                slots.current = match usize::try_from(ev.value) {
                    Ok(slot) if slot < capacity => slot,
                    _ => {
                        return Err(SlotOutOfRange {
                            slot: ev.value,
                            capacity,
                        });
                    }
                };
            }
            (EV_ABS, ABS_MT_TRACKING_ID) => slots.contacts[slots.current].track(ev.value),
            (EV_ABS, ABS_MT_POSITION_X) => {
                let contact = &mut slots.contacts[slots.current];
                contact.raw_x = ev.value;
                contact.dirty = true;
            }
            (EV_ABS, ABS_MT_POSITION_Y) => {
                let contact = &mut slots.contacts[slots.current];
                contact.raw_y = ev.value;
                contact.dirty = true;
            }
            (EV_ABS, ABS_X) if protocol == Protocol::Single => {
                slots.contacts[0].raw_x = ev.value;
                slots.contacts[0].dirty = true;
            }
            (EV_ABS, ABS_Y) if protocol == Protocol::Single => {
                slots.contacts[0].raw_y = ev.value;
                slots.contacts[0].dirty = true;
            }
            (EV_KEY, BTN_TOUCH) if protocol == Protocol::Single => {
                slots.contacts[0].track(if ev.value == 0 { -1 } else { 0 });
            }
            (EV_SYN, SYN_REPORT) => {
                for (id, contact) in slots.contacts.iter_mut().enumerate() {
                    if !contact.dirty {
                        continue;
                    }
                    contact.dirty = false;
                    if let Some((raw_x, raw_y)) = contact.ended_at.take() {
                        out.push(Input::Touch {
                            id: id as u64,
                            position: cal.map_point(raw_x, raw_y),
                            phase: TouchPhase::Up,
                        });
                        contact.down = false;
                    }
                    let position = cal.map_point(contact.raw_x, contact.raw_y);
                    let phase = match (contact.tracking_id >= 0, contact.down) {
                        (true, false) => TouchPhase::Down,
                        (true, true) => TouchPhase::Move,
                        (false, true) => TouchPhase::Up,
                        (false, false) => continue,
                    };
                    contact.down = contact.tracking_id >= 0;
                    out.push(Input::Touch {
                        id: id as u64,
                        position,
                        phase,
                    });
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Of each run of consecutive `Move`s of one contact only the last stays, so
/// slow e-ink refreshes never lag behind the finger.
pub fn coalesce(inputs: Vec<Input<f32>>) -> Vec<Input<f32>> {
    let mut out: Vec<Input<f32>> = Vec::with_capacity(inputs.len());
    for input in inputs {
        if let (
            Input::Touch {
                id,
                phase: TouchPhase::Move,
                ..
            },
            Some(Input::Touch {
                id: last_id,
                phase: TouchPhase::Move,
                ..
            }),
        ) = (&input, out.last())
            && id == last_id
        {
            *out.last_mut().expect("matched Some above") = input;
        } else {
            out.push(input);
        }
    }
    out
}

/// The touches `poll_event` queues for `events`: decoded, then coalesced.
pub fn inputs(
    events: &[Event],
    protocol: Protocol,
    slots: &mut Slots,
    cal: &Calibration,
) -> Result<Vec<Input<f32>>, SlotOutOfRange> {
    Ok(coalesce(decode(events, protocol, slots, cal)?))
}

fn read_abs(fd: libc::c_int, axis: u16) -> Option<InputAbsInfo> {
    // EVIOCGABS(axis) = _IOR('E', 0x40 + axis, struct input_absinfo)
    let size = std::mem::size_of::<InputAbsInfo>() as libc::c_ulong;
    let eviocgabs = (2u64 << 30) as libc::c_ulong
        | (size << 16)
        | ((b'E' as libc::c_ulong) << 8)
        | (0x40 + axis as libc::c_ulong);
    let mut info = InputAbsInfo::default();
    // safety: ioctl writes into valid InputAbsInfo
    let rc = unsafe { libc::ioctl(fd, eviocgabs as _, &mut info) };
    (rc == 0 && info.maximum > info.minimum).then_some(info)
}

fn probe_abs_axes(fd: libc::c_int) -> Option<(InputAbsInfo, InputAbsInfo)> {
    if let (Some(x), Some(y)) = (
        read_abs(fd, ABS_MT_POSITION_X),
        read_abs(fd, ABS_MT_POSITION_Y),
    ) {
        return Some((x, y));
    }
    if let (Some(x), Some(y)) = (read_abs(fd, ABS_X), read_abs(fd, ABS_Y)) {
        return Some((x, y));
    }
    None
}

/// `Multitouch` when the device reports multi-touch axes, else `Single`.
fn probe_protocol(fd: libc::c_int) -> std::io::Result<Protocol> {
    // EVIOCGBIT(EV_ABS, len) = _IOC(_IOC_READ, 'E', 0x20 + EV_ABS, len)
    let mut bits = [0u8; 8];
    let request = (2u64 << 30) as libc::c_ulong
        | ((bits.len() as libc::c_ulong) << 16)
        | ((b'E' as libc::c_ulong) << 8)
        | (0x20 + EV_ABS as libc::c_ulong);
    // safety: ioctl writes at most bits.len() bytes into bits
    if unsafe { libc::ioctl(fd, request as _, bits.as_mut_ptr()) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let has = |axis: u16| bits[usize::from(axis / 8)] & (1 << (axis % 8)) != 0;
    Ok(if has(ABS_MT_SLOT) || has(ABS_MT_POSITION_X) {
        Protocol::Multitouch
    } else {
        Protocol::Single
    })
}

/// The multi-touch slots of the device; one for a device without them.
fn slot_count(fd: libc::c_int) -> usize {
    read_abs(fd, ABS_MT_SLOT).map_or(1, |slot| slot.maximum as usize + 1)
}
