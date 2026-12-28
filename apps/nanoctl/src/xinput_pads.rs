//! Fresher input for Xbox pads on Windows.
//!
//! gilrs reads Windows pads on a background thread that sleeps 8 ms between
//! reads, so input waits there before the controller hub can see it. XInput can be
//! read from the hub's own 1 ms loop instead.
//!
//! gilrs stays the only source of which pads exist, their IDs, names, batteries
//! and rumble. XInput only replaces the buttons, sticks and triggers of a pad that
//! was matched to one XInput slot, so it can never add a second controller. A pad
//! without a match keeps its gilrs input.

use crate::controller_hub::ControllerState;
use crate::dualsense::ButtonState;
use std::time::{Duration, Instant};

const SLOT_COUNT: usize = 4;
/// Reading an empty XInput slot makes Windows look for devices, which is slow.
/// Empty slots are only read while a pad has no slot, and then this rarely.
const EMPTY_SLOT_INTERVAL: Duration = Duration::from_secs(2);
/// How long a pad and a slot must hold the same buttons, alone, to be matched.
/// Several gilrs reads fit in here, so a late gilrs reading cannot cause a match.
const MATCH_HOLD: Duration = Duration::from_millis(50);
/// How long a matched pad may disagree with its slot before the match is dropped.
const MISMATCH_LIMIT: Duration = Duration::from_millis(500);
/// gilrs' default dead zone, which it applies to sticks and triggers.
const DEADZONE: f32 = 0.1;

/// Input fields of `XINPUT_GAMEPAD`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RawPad {
    buttons: u16,
    left_trigger: u8,
    right_trigger: u8,
    left_stick: [i16; 2],
    right_stick: [i16; 2],
}

/// Input in the hub's units, scaled like the gilrs path.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct PadInput {
    buttons: ButtonState,
    left_stick: [f32; 2],
    right_stick: [f32; 2],
    l2_analog: u8,
    r2_analog: u8,
}

impl PadInput {
    fn write_to(&self, state: &mut ControllerState) {
        state.buttons = self.buttons;
        state.left_stick = self.left_stick;
        state.right_stick = self.right_stick;
        state.l2_analog = self.l2_analog;
        state.r2_analog = self.r2_analog;
    }
}

fn map_stick([x, y]: [i16; 2]) -> [f32; 2] {
    let x = (f32::from(x) / 32767.0).max(-1.0);
    let y = (f32::from(y) / 32767.0).max(-1.0);
    let magnitude = x.hypot(y).min(1.0);
    if magnitude <= DEADZONE {
        return [0.0, 0.0];
    }
    let scale = (magnitude - DEADZONE) / (1.0 - DEADZONE) / magnitude;
    [x * scale, y * scale]
}

fn map_trigger(value: u8) -> u8 {
    let value = f32::from(value) / 255.0;
    (((value - DEADZONE) / (1.0 - DEADZONE)).max(0.0) * 255.0).round() as u8
}

/// The Guide button stays false: gilrs does not report it for these pads either,
/// and Windows opens Game Bar with it.
fn map_pad(raw: RawPad) -> PadInput {
    let pressed = |mask: u16| raw.buttons & mask != 0;
    let l2_analog = map_trigger(raw.left_trigger);
    let r2_analog = map_trigger(raw.right_trigger);
    PadInput {
        buttons: ButtonState {
            dpad_up: pressed(0x0001),
            dpad_down: pressed(0x0002),
            dpad_left: pressed(0x0004),
            dpad_right: pressed(0x0008),
            options: pressed(0x0010),
            create: pressed(0x0020),
            l3: pressed(0x0040),
            r3: pressed(0x0080),
            l1: pressed(0x0100),
            r1: pressed(0x0200),
            cross: pressed(0x1000),
            circle: pressed(0x2000),
            square: pressed(0x4000),
            triangle: pressed(0x8000),
            l2: l2_analog > 20,
            r2: r2_analog > 20,
            ps: false,
            touchpad: false,
            mute: false,
        },
        left_stick: map_stick(raw.left_stick),
        right_stick: map_stick(raw.right_stick),
        l2_analog,
        r2_analog,
    }
}

/// Buttons both sources report the same way. Triggers cross their threshold at
/// slightly different values and Guide may be missing, so neither can be compared.
fn comparable(buttons: ButtonState) -> ButtonState {
    ButtonState {
        l2: false,
        r2: false,
        ps: false,
        ..buttons
    }
}

/// Whether gilrs reads this pad through the Windows `Gamepad` class, which covers
/// every XInput device. gilrs gives exactly those pads a zero UUID. Sony pads
/// have their own reader and are never XInput devices.
fn may_use_xinput(uuid: [u8; 16], vendor_id: Option<u16>) -> bool {
    uuid == [0; 16] && vendor_id.is_some_and(|id| id != crate::dualsense::SONY_VID)
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct SlotReading {
    packet: u32,
    input: PadInput,
}

/// A connected gilrs pad that may also have an XInput slot.
#[derive(Debug)]
struct TrackedPad {
    id: usize,
    /// Buttons as gilrs last reported them.
    buttons: ButtonState,
    slot: Option<usize>,
    /// Slot that has held the same buttons as this pad, and since when.
    candidate: Option<(usize, Instant)>,
    mismatch_since: Option<Instant>,
}

/// Decides which XInput slot belongs to which gilrs pad, and which slots to read.
///
/// The two APIs share no device ID, so pads are matched by elimination when one
/// pad and one slot are left, and otherwise by the buttons being held.
#[derive(Debug, Default)]
struct SlotMatcher {
    pads: Vec<TrackedPad>,
    slots: [Option<SlotReading>; SLOT_COUNT],
    focused: bool,
    /// Next slot of the running search for connected slots.
    search_slot: usize,
    search_done_at: Option<Instant>,
    /// Cleared once a match turned out wrong, until pads connect or disconnect.
    elimination_allowed: bool,
}

impl SlotMatcher {
    /// Takes the pads gilrs currently reports.
    fn set_pads(&mut self, pads: impl Iterator<Item = (usize, ButtonState)>) {
        let mut count = 0;
        let mut changed = false;
        for (id, buttons) in pads {
            let buttons = comparable(buttons);
            if self.pads.get(count).is_none_or(|pad| pad.id != id) {
                changed = true;
                let known = (count..self.pads.len()).find(|&index| self.pads[index].id == id);
                if let Some(index) = known {
                    self.pads.swap(count, index);
                } else {
                    self.pads.insert(
                        count,
                        TrackedPad {
                            id,
                            buttons,
                            slot: None,
                            candidate: None,
                            mismatch_since: None,
                        },
                    );
                }
            }
            self.pads[count].buttons = buttons;
            count += 1;
        }
        changed |= self.pads.len() > count;
        self.pads.truncate(count);
        if changed {
            self.search_slot = 0;
            self.search_done_at = None;
            self.elimination_allowed = true;
        }
    }

    fn input(&self, id: usize) -> Option<&PadInput> {
        if !self.focused {
            return None;
        }
        let pad = self.pads.iter().find(|pad| pad.id == id)?;
        self.slots[pad.slot?].as_ref().map(|slot| &slot.input)
    }

    fn is_free(&self, slot: usize) -> bool {
        self.pads.iter().all(|pad| pad.slot != Some(slot))
    }

    /// Reads the slots that matter and updates the matches. Returns whether the
    /// input of any matched pad may have changed.
    fn poll(
        &mut self,
        now: Instant,
        focused: bool,
        mut read: impl FnMut(usize) -> Option<(u32, RawPad)>,
    ) -> bool {
        // gilrs only gets input while one of our windows has focus. XInput always
        // does, so without this a pad would drive the host from the background.
        let mut changed = self.focused != focused && self.pads.iter().any(|pad| pad.slot.is_some());
        if self.focused && !focused {
            // Slots and packet numbers can be reused while we are not polling.
            // Keep gilrs input until we can confirm the matches again.
            self.slots.fill(None);
            self.search_slot = 0;
            self.search_done_at = None;
            for pad in &mut self.pads {
                pad.slot = None;
                pad.candidate = None;
                pad.mismatch_since = None;
            }
        }
        self.focused = focused;
        if !focused {
            return changed;
        }

        let searching = self.pads.iter().any(|pad| pad.slot.is_none());
        for slot in 0..SLOT_COUNT {
            let free = self.is_free(slot);
            if self.slots[slot].is_some() && (!free || searching) {
                changed |= self.read_slot(slot, &mut read) && !free;
            }
        }
        for pad in &mut self.pads {
            if pad.slot.is_some_and(|slot| self.slots[slot].is_none()) {
                pad.slot = None;
                pad.mismatch_since = None;
            }
        }
        if searching {
            self.search_one_slot(now, &mut read);
        }
        changed |= self.drop_wrong_matches(now);
        changed | self.match_pads(now)
    }

    /// Returns whether the slot's input changed.
    fn read_slot(
        &mut self,
        slot: usize,
        read: &mut impl FnMut(usize) -> Option<(u32, RawPad)>,
    ) -> bool {
        let old = self.slots[slot];
        match read(slot) {
            Some((packet, _)) if old.is_some_and(|old| old.packet == packet) => return false,
            Some((packet, raw)) => {
                self.slots[slot] = Some(SlotReading {
                    packet,
                    input: map_pad(raw),
                });
            }
            None => self.slots[slot] = None,
        }
        old.map(|old| old.input) != self.slots[slot].map(|new| new.input)
    }

    /// Reads at most one empty slot, so a search never adds up to a long pause.
    fn search_one_slot(
        &mut self,
        now: Instant,
        read: &mut impl FnMut(usize) -> Option<(u32, RawPad)>,
    ) {
        if self.search_slot == SLOT_COUNT
            && self
                .search_done_at
                .is_none_or(|at| now.duration_since(at) >= EMPTY_SLOT_INTERVAL)
        {
            self.search_slot = 0;
        }
        while self.search_slot < SLOT_COUNT {
            let slot = self.search_slot;
            self.search_slot += 1;
            if self.search_slot == SLOT_COUNT {
                self.search_done_at = Some(now);
            }
            if self.slots[slot].is_none() {
                self.read_slot(slot, read);
                break;
            }
        }
    }

    fn drop_wrong_matches(&mut self, now: Instant) -> bool {
        let mut dropped = false;
        for pad in &mut self.pads {
            let Some(reading) = pad.slot.and_then(|slot| self.slots[slot]) else {
                continue;
            };
            if comparable(reading.input.buttons) == pad.buttons {
                pad.mismatch_since = None;
            } else if now.duration_since(*pad.mismatch_since.get_or_insert(now)) >= MISMATCH_LIMIT {
                pad.slot = None;
                pad.candidate = None;
                pad.mismatch_since = None;
                self.elimination_allowed = false;
                dropped = true;
            }
        }
        dropped
    }

    fn match_pads(&mut self, now: Instant) -> bool {
        let mut matched = false;
        for index in 0..self.pads.len() {
            if self.pads[index].slot.is_some() {
                continue;
            }
            let candidate = self.only_slot_with_same_buttons(index);
            let previous = self.pads[index].candidate;
            let held_since = previous
                .filter(|(slot, _)| Some(*slot) == candidate)
                .map_or(now, |(_, since)| since);
            let pad = &mut self.pads[index];
            pad.candidate = candidate.map(|slot| (slot, held_since));
            if candidate.is_some() && now.duration_since(held_since) >= MATCH_HOLD {
                pad.slot = candidate;
                pad.candidate = None;
                matched = true;
            }
        }
        matched | self.match_last_pair()
    }

    /// The free slot holding the same buttons as this pad, if some button is held
    /// and no other unmatched pad or free slot holds the same ones.
    fn only_slot_with_same_buttons(&self, index: usize) -> Option<usize> {
        let buttons = self.pads[index].buttons;
        let shared = self
            .pads
            .iter()
            .enumerate()
            .any(|(other, pad)| other != index && pad.slot.is_none() && pad.buttons == buttons);
        if buttons == ButtonState::default() || shared {
            return None;
        }
        only(self.free_slots().filter(|&(_, held)| held == buttons)).map(|(slot, _)| slot)
    }

    fn free_slots(&self) -> impl Iterator<Item = (usize, ButtonState)> + '_ {
        (0..SLOT_COUNT)
            .filter(|&slot| self.is_free(slot))
            .filter_map(|slot| Some((slot, comparable(self.slots[slot]?.input.buttons))))
    }

    /// Matches the last pad to the last connected slot once all slots were read.
    fn match_last_pair(&mut self) -> bool {
        if !self.elimination_allowed || self.search_done_at.is_none() {
            return false;
        }
        let Some((slot, held)) = only(self.free_slots()) else {
            return false;
        };
        let Some(pad) = only(self.pads.iter_mut().filter(|pad| pad.slot.is_none())) else {
            return false;
        };
        if pad.buttons != held {
            return false;
        }
        pad.slot = Some(slot);
        pad.candidate = None;
        true
    }
}

/// The item of an iterator that yields exactly one.
fn only<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
    let first = items.next()?;
    items.next().is_none().then_some(first)
}

#[cfg(target_os = "windows")]
pub(crate) use windows::XInputPads;

#[cfg(target_os = "windows")]
mod windows {
    use super::{RawPad, SlotMatcher, may_use_xinput};
    use crate::controller_hub::{ControllerState, fill_gilrs_state, gilrs_buttons, gilrs_to_state};
    use gilrs::{Gamepad, GamepadId, Gilrs};
    use std::collections::HashMap;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    use windows_sys::Win32::UI::Input::XboxController::XINPUT_STATE;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };

    /// Names and batteries come from slow system calls, so matched pads reuse them.
    const DETAILS_INTERVAL: Duration = Duration::from_secs(2);

    type GetState = unsafe extern "system" fn(u32, *mut XINPUT_STATE) -> u32;

    pub(crate) struct XInputPads {
        get_state: Option<GetState>,
        matcher: SlotMatcher,
        /// Full states of matched pads, and when gilrs last filled them.
        states: HashMap<usize, (ControllerState, Instant)>,
        started: bool,
    }

    impl XInputPads {
        pub(crate) fn new() -> Self {
            Self {
                get_state: load_get_state(),
                matcher: SlotMatcher::default(),
                states: HashMap::new(),
                started: false,
            }
        }

        // A disconnect and reconnect can arrive in one batch with the same gilrs ID.
        pub(crate) fn devices_changed(&mut self) {
            self.matcher = SlotMatcher::default();
            self.states.clear();
            self.started = false;
        }

        /// Reads matched pads. Returns whether their input may have changed.
        pub(crate) fn poll(&mut self, gilrs: &Gilrs, gilrs_changed: bool, now: Instant) -> bool {
            let Some(get_state) = self.get_state else {
                return false;
            };
            if gilrs_changed || !self.started {
                self.started = true;
                self.matcher.set_pads(
                    gilrs
                        .gamepads()
                        .filter(|(_, pad)| may_use_xinput(pad.uuid(), pad.vendor_id()))
                        .map(|(id, pad)| (id.into(), gilrs_buttons(&pad))),
                );
            }
            if self.matcher.pads.is_empty() {
                return false;
            }
            self.matcher.poll(now, app_has_focus(), |slot| {
                let mut state = XINPUT_STATE::default();
                // SAFETY: `get_state` is XInputGetState and `state` is a valid out pointer.
                let result = unsafe { get_state(slot as u32, &mut state) };
                let pad = state.Gamepad;
                (result == ERROR_SUCCESS).then_some((
                    state.dwPacketNumber,
                    RawPad {
                        buttons: pad.wButtons,
                        left_trigger: pad.bLeftTrigger,
                        right_trigger: pad.bRightTrigger,
                        left_stick: [pad.sThumbLX, pad.sThumbLY],
                        right_stick: [pad.sThumbRX, pad.sThumbRY],
                    },
                ))
            })
        }

        /// The state of a matched pad, or `None` when gilrs has to supply it.
        pub(crate) fn state(
            &mut self,
            id: GamepadId,
            pad: &Gamepad<'_>,
            now: Instant,
        ) -> Option<&ControllerState> {
            let input = self.matcher.input(id.into())?;
            let (state, filled_at) = self
                .states
                .entry(id.into())
                .or_insert_with(|| (gilrs_to_state(id, pad), now));
            if now.duration_since(*filled_at) >= DETAILS_INTERVAL {
                fill_gilrs_state(id, pad, state);
                *filled_at = now;
            }
            input.write_to(state);
            Some(state)
        }
    }

    /// Loaded at run time so a Windows install without XInput still starts the app.
    fn load_get_state() -> Option<GetState> {
        let name: Vec<u16> = "xinput1_4.dll\0".encode_utf16().collect();
        // SAFETY: both names are null-terminated, the library is never unloaded, and
        // `GetState` is the documented signature of XInputGetState.
        unsafe {
            let library = LoadLibraryExW(
                name.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            );
            if library.is_null() {
                return None;
            }
            GetProcAddress(library, c"XInputGetState".as_ptr().cast())
                .map(|get_state| std::mem::transmute::<_, GetState>(get_state))
        }
    }

    fn app_has_focus() -> bool {
        let mut process_id = 0;
        // SAFETY: a null window is allowed and leaves `process_id` at 0.
        unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process_id) };
        process_id == std::process::id()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller_hub::preview_dualsense_state;
    use crate::dualsense::{DualSenseColorway, DualSenseOutput, SONY_VID};

    const A: u16 = 0x1000;
    const B: u16 = 0x2000;
    const TICK: Duration = Duration::from_millis(1);

    /// The matcher with fake XInput slots, polled once per millisecond.
    struct Rig {
        matcher: SlotMatcher,
        slots: [Option<(u32, RawPad)>; SLOT_COUNT],
        /// Reads per slot since the last reset, split by whether it was connected.
        connected_reads: [usize; SLOT_COUNT],
        empty_reads: [usize; SLOT_COUNT],
        now: Instant,
        focused: bool,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                matcher: SlotMatcher::default(),
                slots: [None; SLOT_COUNT],
                connected_reads: [0; SLOT_COUNT],
                empty_reads: [0; SLOT_COUNT],
                now: Instant::now(),
                focused: true,
            }
        }

        fn plug(&mut self, slot: usize) {
            self.slots[slot] = Some((1, RawPad::default()));
        }

        fn press(&mut self, slot: usize, buttons: u16) {
            let (packet, pad) = self.slots[slot].as_mut().unwrap();
            *packet += 1;
            pad.buttons = buttons;
        }

        /// Reports the pads as gilrs sees them, by ID and held buttons.
        fn gilrs(&mut self, pads: &[(usize, u16)]) {
            self.matcher
                .set_pads(pads.iter().map(|&(id, buttons)| (id, held(buttons))));
        }

        fn poll(&mut self) -> bool {
            self.now += TICK;
            let (slots, connected, empty) = (
                &self.slots,
                &mut self.connected_reads,
                &mut self.empty_reads,
            );
            self.matcher.poll(self.now, self.focused, |slot| {
                let reads = if slots[slot].is_some() {
                    &mut *connected
                } else {
                    &mut *empty
                };
                reads[slot] += 1;
                slots[slot]
            })
        }

        fn run(&mut self, millis: u64) {
            for _ in 0..millis {
                self.poll();
            }
        }

        fn reset_reads(&mut self) {
            self.connected_reads = [0; SLOT_COUNT];
            self.empty_reads = [0; SLOT_COUNT];
        }

        fn matches(&self) -> Vec<(usize, Option<usize>)> {
            self.matcher
                .pads
                .iter()
                .map(|pad| (pad.id, pad.slot))
                .collect()
        }
    }

    fn held(buttons: u16) -> ButtonState {
        map_pad(RawPad {
            buttons,
            ..Default::default()
        })
        .buttons
    }

    #[test]
    fn every_button_maps_to_its_own_field() {
        let expect = |mask: u16, set: fn(&mut ButtonState)| {
            let mut buttons = ButtonState::default();
            set(&mut buttons);
            assert_eq!(held(mask), buttons, "mask {mask:#06x}");
        };
        expect(0x0001, |b| b.dpad_up = true);
        expect(0x0002, |b| b.dpad_down = true);
        expect(0x0004, |b| b.dpad_left = true);
        expect(0x0008, |b| b.dpad_right = true);
        expect(0x0010, |b| b.options = true);
        expect(0x0020, |b| b.create = true);
        expect(0x0040, |b| b.l3 = true);
        expect(0x0080, |b| b.r3 = true);
        expect(0x0100, |b| b.l1 = true);
        expect(0x0200, |b| b.r1 = true);
        expect(0x1000, |b| b.cross = true);
        expect(0x2000, |b| b.circle = true);
        expect(0x4000, |b| b.square = true);
        expect(0x8000, |b| b.triangle = true);
        // Reserved bits, one of which is Guide in the undocumented XInput call.
        expect(0x0c00, |_| {});
    }

    #[test]
    fn sticks_keep_direction_range_and_gilrs_dead_zone() {
        assert_eq!(map_stick([0, 0]), [0.0, 0.0]);
        assert_eq!(map_stick([3276, 0]), [0.0, 0.0]);
        assert_eq!(map_stick([i16::MAX, 0]), [1.0, 0.0]);
        assert_eq!(map_stick([i16::MIN, 0]), [-1.0, 0.0]);
        assert_eq!(map_stick([0, i16::MAX]), [0.0, 1.0]);
        let [x, y] = map_stick([16384, 0]);
        assert!((x - 0.4445).abs() < 0.001 && y == 0.0, "{x} {y}");
        for x in (i16::MIN..=i16::MAX).step_by(997) {
            for y in (i16::MIN..=i16::MAX).step_by(997) {
                let [mx, my] = map_stick([x, y]);
                assert!((-1.0..=1.0).contains(&mx) && (-1.0..=1.0).contains(&my));
                assert!(mx * f32::from(x) >= 0.0 && my * f32::from(y) >= 0.0);
            }
        }
    }

    #[test]
    fn triggers_span_the_full_range_after_the_dead_zone() {
        assert_eq!(map_trigger(0), 0);
        assert_eq!(map_trigger(25), 0);
        assert_eq!(map_trigger(255), 255);
        assert!((0..255).all(|value| map_trigger(value) <= map_trigger(value + 1)));
        let pad = map_pad(RawPad {
            left_trigger: 255,
            right_trigger: 30,
            ..Default::default()
        });
        assert!(pad.buttons.l2 && !pad.buttons.r2);
    }

    #[test]
    fn only_windows_gamepads_from_other_vendors_use_xinput() {
        assert!(may_use_xinput([0; 16], Some(0x045e)));
        assert!(!may_use_xinput([0; 16], Some(SONY_VID)));
        assert!(!may_use_xinput([0; 16], None));
        let mut uuid = [0; 16];
        uuid[0] = 3;
        assert!(!may_use_xinput(uuid, Some(0x045e)));
    }

    #[test]
    fn xinput_changes_only_the_input_fields() {
        let mut state = preview_dualsense_state(
            0.0,
            DualSenseOutput::default(),
            false,
            DualSenseColorway::MIDNIGHT_BLACK,
        );
        let (id, name, battery) = (state.id.clone(), state.name.clone(), state.battery_percent);
        let input = map_pad(RawPad {
            buttons: A,
            right_trigger: 255,
            left_stick: [i16::MAX, 0],
            right_stick: [0, i16::MIN],
            ..Default::default()
        });
        input.write_to(&mut state);
        assert_eq!((state.id, state.name), (id, name));
        assert_eq!(state.battery_percent, battery);
        assert_eq!(state.buttons, input.buttons);
        assert_eq!(state.left_stick, [1.0, 0.0]);
        assert_eq!(state.right_stick, [0.0, -1.0]);
        assert_eq!((state.l2_analog, state.r2_analog), (0, 255));
    }

    #[test]
    fn a_lone_pad_is_matched_at_once_and_a_press_does_not_wait_for_gilrs() {
        let mut rig = Rig::new();
        rig.plug(2);
        rig.gilrs(&[(5, 0)]);
        rig.run(SLOT_COUNT as u64);
        assert_eq!(rig.matches(), [(5, Some(2))]);
        assert!(!rig.poll(), "an idle pad must not republish");

        // gilrs has not reported this press yet.
        rig.press(2, A);
        assert!(rig.poll());
        assert!(rig.matcher.input(5).unwrap().buttons.cross);
        assert!(!rig.poll());
    }

    #[test]
    fn nothing_is_read_without_a_pad_or_focus() {
        let mut rig = Rig::new();
        rig.plug(0);
        rig.run(5_000);
        rig.gilrs(&[(0, 0)]);
        rig.focused = false;
        rig.run(5_000);
        assert_eq!(rig.connected_reads, [0; SLOT_COUNT]);
        assert_eq!(rig.empty_reads, [0; SLOT_COUNT]);
    }

    #[test]
    fn empty_slots_are_not_read_once_every_pad_is_matched() {
        let mut rig = Rig::new();
        rig.plug(0);
        rig.gilrs(&[(0, 0)]);
        rig.run(10);
        rig.reset_reads();
        rig.run(10_000);
        assert_eq!(rig.connected_reads, [10_000, 0, 0, 0]);
        assert_eq!(rig.empty_reads, [0; SLOT_COUNT]);
    }

    #[test]
    fn empty_slots_are_read_rarely_for_a_pad_without_a_slot() {
        let mut rig = Rig::new();
        rig.gilrs(&[(0, 0)]);
        rig.run(10_000);
        assert!(
            rig.empty_reads
                .iter()
                .all(|&reads| (4..=6).contains(&reads)),
            "{:?}",
            rig.empty_reads
        );
        assert_eq!(rig.matches(), [(0, None)]);
        assert!(rig.matcher.input(0).is_none());
    }

    #[test]
    fn two_pads_are_matched_by_the_first_press() {
        let mut rig = Rig::new();
        rig.plug(0);
        rig.plug(1);
        rig.gilrs(&[(0, 0), (1, 0)]);
        rig.run(100);
        assert_eq!(rig.matches(), [(0, None), (1, None)]);

        // Pad 0 is in slot 1: gilrs order and slot order do not have to agree.
        rig.press(1, A);
        rig.run(8);
        rig.gilrs(&[(0, A), (1, 0)]);
        rig.run(60);
        assert_eq!(rig.matches(), [(0, Some(1)), (1, Some(0))]);
    }

    #[test]
    fn the_same_press_on_two_pads_matches_nothing() {
        let mut rig = Rig::new();
        rig.plug(0);
        rig.plug(1);
        rig.press(0, A);
        rig.press(1, A);
        rig.gilrs(&[(0, A), (1, A)]);
        rig.run(1_000);
        assert_eq!(rig.matches(), [(0, None), (1, None)]);
    }

    #[test]
    fn a_late_gilrs_reading_cannot_swap_two_pads() {
        let mut rig = Rig::new();
        rig.plug(0);
        rig.plug(1);
        rig.gilrs(&[(0, 0), (1, 0)]);
        rig.run(10);
        // Two players alternate the same button. gilrs lags 8 ms behind, so for
        // that long pad 0 looks like slot 1 and the other way round.
        for turn in 0..40 {
            let (first, second) = if turn % 2 == 0 { (A, 0) } else { (0, A) };
            rig.press(0, first);
            rig.press(1, second);
            rig.run(8);
            rig.gilrs(&[(0, first), (1, second)]);
            rig.run(12);
            for (id, slot) in rig.matches() {
                assert!(slot.is_none_or(|slot| slot == id));
            }
        }
    }

    #[test]
    fn hotplug_keeps_the_other_pad_and_matches_the_new_one() {
        let mut rig = Rig::new();
        rig.plug(0);
        rig.gilrs(&[(0, 0)]);
        rig.run(10);
        rig.plug(1);
        rig.gilrs(&[(0, 0), (1, 0)]);
        rig.run(10);
        assert_eq!(rig.matches(), [(0, Some(0)), (1, Some(1))]);

        // XInput may notice the disconnect before gilrs does.
        rig.slots[0] = None;
        assert!(rig.poll());
        assert!(rig.matcher.input(0).is_none());
        rig.gilrs(&[(1, 0)]);
        rig.press(1, B);
        rig.run(1);
        assert_eq!(rig.matches(), [(1, Some(1))]);
        assert!(rig.matcher.input(1).unwrap().buttons.circle);

        // The first pad comes back, in a different slot.
        rig.plug(3);
        rig.gilrs(&[(0, 0), (1, B)]);
        rig.run(10);
        assert_eq!(rig.matches(), [(0, Some(3)), (1, Some(1))]);
    }

    #[test]
    fn a_slot_that_appears_after_the_pad_is_found() {
        let mut rig = Rig::new();
        rig.gilrs(&[(0, 0)]);
        rig.run(100);
        rig.plug(0);
        rig.run(2_100);
        assert_eq!(rig.matches(), [(0, Some(0))]);
    }

    #[test]
    fn a_wrong_match_falls_back_to_gilrs_and_can_recover() {
        let mut rig = Rig::new();
        rig.plug(0);
        rig.gilrs(&[(0, 0)]);
        rig.run(10);
        // gilrs reports a press that the slot never shows.
        rig.gilrs(&[(0, B)]);
        rig.run(600);
        assert_eq!(rig.matches(), [(0, None)]);
        rig.gilrs(&[(0, 0)]);
        rig.run(5_000);
        assert_eq!(rig.matches(), [(0, None)], "elimination was already wrong");

        rig.press(0, A);
        rig.gilrs(&[(0, A)]);
        rig.run(60);
        assert_eq!(rig.matches(), [(0, Some(0))]);
    }

    #[test]
    fn mashing_with_a_late_gilrs_keeps_the_match() {
        let mut rig = Rig::new();
        rig.plug(0);
        rig.gilrs(&[(0, 0)]);
        rig.run(10);
        for press in 0..200 {
            let buttons = if press % 2 == 0 { A } else { 0 };
            rig.press(0, buttons);
            rig.run(12);
            rig.gilrs(&[(0, buttons)]);
            rig.run(18);
            assert_eq!(rig.matches(), [(0, Some(0))]);
        }
    }

    #[test]
    fn swapping_slots_in_the_background_requires_fresh_matches() {
        let mut rig = Rig::new();
        rig.plug(0);
        rig.plug(1);
        rig.press(0, A);
        rig.gilrs(&[(0, A), (1, 0)]);
        rig.run(60);
        assert_eq!(rig.matches(), [(0, Some(0)), (1, Some(1))]);

        rig.focused = false;
        rig.poll();
        rig.plug(0);
        rig.press(0, B); // Same packet number as A on the previous controller.
        rig.gilrs(&[(0, 0), (1, B)]);
        rig.focused = true;
        rig.poll();
        assert_eq!(rig.matches(), [(0, None), (1, None)]);
        rig.run(60);
        assert_eq!(rig.matches(), [(0, Some(1)), (1, Some(0))]);
        assert!(rig.matcher.input(1).unwrap().buttons.circle);
    }

    #[test]
    fn losing_focus_hands_input_back_to_gilrs() {
        let mut rig = Rig::new();
        rig.plug(0);
        rig.gilrs(&[(0, 0)]);
        rig.run(10);
        rig.press(0, A);
        rig.focused = false;
        assert!(rig.poll());
        assert!(rig.matcher.input(0).is_none());
        rig.run(1_000);
        rig.focused = true;
        rig.gilrs(&[(0, A)]);
        rig.run(SLOT_COUNT as u64);
        assert!(rig.matcher.input(0).unwrap().buttons.cross);
    }
}
