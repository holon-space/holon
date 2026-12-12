//! Touch decoding against a finger model: a drawn finger script is rendered to
//! the evdev stream a kernel driver sends, multi-touch (type B, with or without
//! pointer emulation) or single-touch, and the decoded touches must be the
//! script's own down/move/up list.
//!
//! Generator restrictions, each true of the production input:
//! - Raw coordinates stay inside the calibrated axis range: the kernel reports
//!   values within the min/max that `EVIOCGABS` gives.
//! - The calibration maps raw units 1:1 onto a power-of-two screen, so expected
//!   positions compare exactly; the mapping arithmetic is not under test here.
//! - A slot goes up (tracking id -1) before it gets a new tracking id, and a
//!   value equal to the axis's last value is not sent: the kernel's slot state
//!   and its duplicate filter do this.

use blit::Point;
use blit::input::Input;
use blit::input::TouchPhase;
use blit_linuxfb::touch;
use blit_linuxfb::touch::Calibration;
use blit_linuxfb::touch::Event;
use blit_linuxfb::touch::Protocol;
use blit_linuxfb::touch::SlotOutOfRange;
use blit_linuxfb::touch::Slots;
use blit_linuxfb::touch::TouchCalibration;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

const MAX_X: i32 = 1024;
const MAX_Y: i32 = 2048;
const CASES: u32 = 512;

fn calibration() -> Calibration {
    Calibration {
        screen: TouchCalibration {
            width: MAX_X as f32,
            height: MAX_Y as f32,
            swap_axes: false,
            mirror_x: false,
            mirror_y: false,
        },
        min_x: 0.0,
        max_x: MAX_X as f32,
        min_y: 0.0,
        max_y: MAX_Y as f32,
    }
}

fn config() -> ProptestConfig {
    ProptestConfig {
        cases: CASES,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

/// One drawn finger action: a slot that is up goes down at `(x, y)`; a slot
/// that is down lifts when `lift`, else moves to `(x, y)`. `sync` ends the
/// frame after the action.
#[derive(Clone, Copy, Debug)]
struct Action {
    slot: usize,
    lift: bool,
    x: i32,
    y: i32,
    sync: bool,
}

#[derive(Clone, Copy, Debug)]
enum Device {
    /// With `pointer_emulation` the driver also sends `ABS_X`/`ABS_Y` and
    /// `BTN_TOUCH` for the oldest finger, as
    /// `input_mt_report_pointer_emulation`.
    Multitouch {
        capacity: usize,
        pointer_emulation: bool,
    },
    /// One finger on `ABS_X`/`ABS_Y`, down and up on `BTN_TOUCH`.
    Single,
}

impl Device {
    fn protocol(self) -> Protocol {
        match self {
            Device::Multitouch { .. } => Protocol::Multitouch,
            Device::Single => Protocol::Single,
        }
    }

    fn capacity(self) -> usize {
        match self {
            Device::Multitouch { capacity, .. } => capacity,
            Device::Single => 1,
        }
    }
}

/// A device and what its fingers do on it.
#[derive(Clone, Debug)]
struct Script {
    device: Device,
    actions: Vec<Action>,
    /// Lengths of the reads the stream arrives in; the last read takes the
    /// rest.
    reads: Vec<usize>,
}

fn script() -> impl Strategy<Value = Script> {
    let device = prop_oneof![
        3 => (1usize..=5, any::<bool>()).prop_map(|(capacity, pointer_emulation)| {
            Device::Multitouch {
                capacity,
                pointer_emulation,
            }
        }),
        1 => Just(Device::Single),
    ];
    device.prop_flat_map(|device| {
        let action = (
            0..device.capacity(),
            prop::bool::weighted(0.3),
            prop_oneof![Just(0), Just(MAX_X), 0..=MAX_X],
            prop_oneof![Just(0), Just(MAX_Y), 0..=MAX_Y],
            prop::bool::weighted(0.4),
        )
            .prop_map(|(slot, lift, x, y, sync)| Action {
                slot,
                lift,
                x,
                y,
                sync,
            });
        (
            prop::collection::vec(action, 0..40),
            prop::collection::vec(1usize..=32, 0..8),
        )
            .prop_map(move |(actions, reads)| Script {
                device,
                actions,
                reads,
            })
    })
}

#[derive(Clone, Copy, Debug)]
enum Change {
    Down,
    Move,
    Up,
}

#[derive(Clone, Copy, Debug, Default)]
struct Finger {
    down: bool,
    x: i32,
    y: i32,
}

/// The finger model's touches and the stream a kernel sends for them. Each
/// touch carries the index of the `SYN_REPORT` that ends its frame.
struct Rendered {
    events: Vec<Event>,
    touches: Vec<(usize, Input<f32>)>,
}

fn abs(code: u16, value: i32) -> Event {
    Event {
        kind: touch::EV_ABS,
        code,
        value,
    }
}

fn render(script: &Script) -> Rendered {
    let mut fingers = vec![Finger::default(); script.device.capacity()];
    let mut frame: Vec<(usize, Change)> = Vec::new();
    let mut out = Rendered {
        events: Vec::new(),
        touches: Vec::new(),
    };
    let mut kernel = Kernel::new(script.device);
    let mut close = |frame: &mut Vec<(usize, Change)>, fingers: &[Finger], out: &mut Rendered| {
        if frame.is_empty() {
            return;
        }
        for &(slot, change) in frame.iter() {
            kernel.send(slot, change, fingers[slot], &mut out.events);
        }
        kernel.emulate_pointer(fingers, &mut out.events);
        out.events.push(Event {
            kind: touch::EV_SYN,
            code: touch::SYN_REPORT,
            value: 0,
        });
        let sync = out.events.len() - 1;
        frame.sort_by_key(|&(slot, _)| slot);
        for &(slot, change) in frame.iter() {
            let finger = fingers[slot];
            let phase = match change {
                Change::Down => TouchPhase::Down,
                Change::Move => TouchPhase::Move,
                Change::Up => TouchPhase::Up,
            };
            out.touches.push((
                sync,
                Input::Touch {
                    id: slot as u64,
                    position: Point::new(finger.x as f32, finger.y as f32),
                    phase,
                },
            ));
        }
        frame.clear();
    };
    for action in &script.actions {
        if frame.iter().any(|&(slot, _)| slot == action.slot) {
            close(&mut frame, &fingers, &mut out);
        }
        let finger = &mut fingers[action.slot];
        let change = if !finger.down {
            finger.down = true;
            finger.x = action.x;
            finger.y = action.y;
            Some(Change::Down)
        } else if action.lift {
            finger.down = false;
            Some(Change::Up)
        } else if (finger.x, finger.y) != (action.x, action.y) {
            finger.x = action.x;
            finger.y = action.y;
            Some(Change::Move)
        } else {
            None
        };
        if let Some(change) = change {
            frame.push((action.slot, change));
        }
        if action.sync {
            close(&mut frame, &fingers, &mut out);
        }
    }
    close(&mut frame, &fingers, &mut out);
    out
}

/// The axis values a kernel driver holds, so it sends only what changed.
struct Kernel {
    device: Device,
    slot: usize,
    next_tracking_id: i32,
    tracking_ids: Vec<Option<i32>>,
    positions: Vec<(i32, i32)>,
    pointer: (i32, i32),
    touching: bool,
}

impl Kernel {
    fn new(device: Device) -> Self {
        Self {
            device,
            slot: 0,
            next_tracking_id: 0,
            tracking_ids: vec![None; device.capacity()],
            positions: vec![(0, 0); device.capacity()],
            pointer: (0, 0),
            touching: false,
        }
    }

    fn send(&mut self, slot: usize, change: Change, finger: Finger, events: &mut Vec<Event>) {
        if let Device::Single = self.device {
            match change {
                Change::Down => {
                    send_changed(
                        &mut self.pointer,
                        touch::ABS_X,
                        touch::ABS_Y,
                        finger,
                        events,
                    );
                    events.push(key(touch::BTN_TOUCH, 1));
                }
                Change::Move => send_changed(
                    &mut self.pointer,
                    touch::ABS_X,
                    touch::ABS_Y,
                    finger,
                    events,
                ),
                Change::Up => events.push(key(touch::BTN_TOUCH, 0)),
            }
            return;
        }
        if slot != self.slot {
            events.push(abs(touch::ABS_MT_SLOT, slot as i32));
            self.slot = slot;
        }
        match change {
            Change::Down => {
                events.push(abs(touch::ABS_MT_TRACKING_ID, self.next_tracking_id));
                self.tracking_ids[slot] = Some(self.next_tracking_id);
                self.next_tracking_id += 1;
            }
            Change::Up => {
                events.push(abs(touch::ABS_MT_TRACKING_ID, -1));
                self.tracking_ids[slot] = None;
                return;
            }
            Change::Move => {}
        }
        send_changed(
            &mut self.positions[slot],
            touch::ABS_MT_POSITION_X,
            touch::ABS_MT_POSITION_Y,
            finger,
            events,
        );
    }

    /// The end of a frame of a multi-touch driver with pointer emulation: the
    /// oldest finger on `ABS_X`/`ABS_Y`, and `BTN_TOUCH` while any is down.
    fn emulate_pointer(&mut self, fingers: &[Finger], events: &mut Vec<Event>) {
        let Device::Multitouch {
            pointer_emulation: true,
            ..
        } = self.device
        else {
            return;
        };
        let oldest = (0..fingers.len())
            .filter_map(|slot| self.tracking_ids[slot].map(|id| (id, slot)))
            .min()
            .map(|(_, slot)| slot);
        if let Some(slot) = oldest {
            send_changed(
                &mut self.pointer,
                touch::ABS_X,
                touch::ABS_Y,
                fingers[slot],
                events,
            );
        }
        if oldest.is_some() != self.touching {
            self.touching = oldest.is_some();
            events.push(key(touch::BTN_TOUCH, i32::from(self.touching)));
        }
    }
}

fn send_changed(
    held: &mut (i32, i32),
    x_code: u16,
    y_code: u16,
    finger: Finger,
    events: &mut Vec<Event>,
) {
    if held.0 != finger.x {
        events.push(abs(x_code, finger.x));
    }
    if held.1 != finger.y {
        events.push(abs(y_code, finger.y));
    }
    *held = (finger.x, finger.y);
}

fn key(code: u16, value: i32) -> Event {
    Event {
        kind: touch::EV_KEY,
        code,
        value,
    }
}

/// The stream cut into the drawn reads: `(start, end)` event index ranges.
fn reads(script: &Script, len: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0;
    for &n in &script.reads {
        let end = (start + n).min(len);
        out.push((start, end));
        start = end;
    }
    out.push((start, len));
    out
}

/// The decoded touches, read by read, are the finger model's touches.
fn decode_is_the_finger_model(script: &Script) -> Result<(), TestCaseError> {
    let rendered = render(script);
    let mut slots = Slots::new(script.device.capacity());
    let mut got = Vec::new();
    for (start, end) in reads(script, rendered.events.len()) {
        got.extend(
            touch::decode(
                &rendered.events[start..end],
                script.device.protocol(),
                &mut slots,
                &calibration(),
            )
            .map_err(|e| TestCaseError::fail(e.to_string()))?,
        );
    }
    let want: Vec<_> = rendered.touches.into_iter().map(|(_, t)| t).collect();
    prop_assert_eq!(got, want, "events {:?}", rendered.events);
    Ok(())
}

/// The model's coalescing: of a run of consecutive `Move`s of one id only the
/// last stays.
fn coalesced(touches: Vec<Input<f32>>) -> Vec<Input<f32>> {
    let moving = |t: &Input<f32>| match t {
        Input::Touch {
            id,
            phase: TouchPhase::Move,
            ..
        } => Some(*id),
        _ => None,
    };
    let mut out = Vec::new();
    for (i, touch) in touches.iter().enumerate() {
        let run_goes_on =
            moving(touch).is_some() && touches.get(i + 1).and_then(moving) == moving(touch);
        if !run_goes_on {
            out.push(touch.clone());
        }
    }
    out
}

/// Each read queues the model's touches of the frames it ends, coalesced.
fn queued_touches_are_coalesced(script: &Script) -> Result<(), TestCaseError> {
    let rendered = render(script);
    let mut slots = Slots::new(script.device.capacity());
    for (start, end) in reads(script, rendered.events.len()) {
        let got = touch::inputs(
            &rendered.events[start..end],
            script.device.protocol(),
            &mut slots,
            &calibration(),
        )
        .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let want = coalesced(
            rendered
                .touches
                .iter()
                .filter(|(sync, _)| (start..end).contains(sync))
                .map(|(_, t)| t.clone())
                .collect(),
        );
        prop_assert_eq!(
            got,
            want,
            "read {}..{} of {:?}",
            start,
            end,
            rendered.events
        );
    }
    Ok(())
}

fn action(slot: usize, lift: bool, x: i32, y: i32, sync: bool) -> Action {
    Action {
        slot,
        lift,
        x,
        y,
        sync,
    }
}

/// Fixed scripts: pointer emulation of an oldest finger in slot 1 while slot
/// 0 moves; two fingers down, moving and lifting in shared frames; a lift and
/// re-touch of slot 0 at its old spot; the highest slot; a single-touch finger
/// moving in small reads.
fn fixed_scripts() -> Vec<Script> {
    vec![
        Script {
            device: Device::Multitouch {
                capacity: 2,
                pointer_emulation: true,
            },
            actions: vec![
                action(1, false, 500, 600, true),
                action(0, false, 10, 20, true),
                action(0, false, 11, 21, true),
                action(1, true, 0, 0, true),
                action(0, false, 12, 22, true),
                action(0, true, 0, 0, true),
            ],
            reads: vec![],
        },
        Script {
            device: Device::Multitouch {
                capacity: 2,
                pointer_emulation: false,
            },
            actions: vec![
                action(0, false, 10, 20, false),
                action(1, false, 500, 600, true),
                action(0, false, 11, 21, false),
                action(1, false, 501, 601, true),
                action(0, false, 12, 22, true),
                action(1, true, 0, 0, false),
                action(0, true, 0, 0, true),
            ],
            reads: vec![],
        },
        Script {
            device: Device::Multitouch {
                capacity: 3,
                pointer_emulation: false,
            },
            actions: vec![
                action(0, false, 7, 9, true),
                action(0, true, 0, 0, true),
                action(0, false, 7, 9, true),
                action(2, false, MAX_X, MAX_Y, true),
                action(2, true, 0, 0, true),
                action(0, true, 0, 0, true),
            ],
            reads: vec![3, 1],
        },
        Script {
            device: Device::Single,
            actions: vec![
                action(0, false, 100, 200, true),
                action(0, false, 101, 200, true),
                action(0, false, 102, 201, true),
                action(0, true, 0, 0, true),
            ],
            reads: vec![2, 2, 2],
        },
    ]
}

fn check_all(property: fn(&Script) -> Result<(), TestCaseError>) {
    for fixed in fixed_scripts() {
        property(&fixed).unwrap_or_else(|e| panic!("{fixed:?}: {e}"));
    }
    TestRunner::new(config())
        .run(&script(), |s| property(&s))
        .unwrap();
}

#[test]
fn decoded_touches_follow_every_finger() {
    check_all(decode_is_the_finger_model);
}

#[test]
fn queued_moves_of_one_finger_coalesce() {
    check_all(queued_touches_are_coalesced);
}

/// A slot event outside the device's slots fails, naming the slot; slot =
/// capacity runs first.
#[test]
fn a_slot_outside_the_device_is_an_error() {
    let check = |capacity: usize, slot: i32| -> Result<(), TestCaseError> {
        let mut slots = Slots::new(capacity);
        let result = touch::decode(
            &[abs(touch::ABS_MT_SLOT, slot)],
            Protocol::Multitouch,
            &mut slots,
            &calibration(),
        );
        let err = match result {
            Ok(touches) => {
                return Err(TestCaseError::fail(format!(
                    "slot {slot} of {capacity} decoded to {touches:?}"
                )));
            }
            Err(err) => err,
        };
        prop_assert_eq!(err, SlotOutOfRange { slot, capacity });
        prop_assert!(err.to_string().contains(&slot.to_string()), "{}", err);
        Ok(())
    };
    for capacity in 1..=5 {
        check(capacity, capacity as i32).unwrap();
    }
    TestRunner::new(config())
        .run(
            &(1usize..=5).prop_flat_map(|capacity| {
                (
                    Just(capacity),
                    prop_oneof![capacity as i32..capacity as i32 + 1000, i32::MIN..0],
                )
            }),
            |(capacity, slot)| check(capacity, slot),
        )
        .unwrap();
}
