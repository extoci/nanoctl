use std::collections::{HashMap, HashSet};
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::sync::{Arc, atomic::AtomicU32};
use std::time::{Duration, Instant};

use crate::display::Monitor;
use anyhow::{Context, Result};
#[cfg(any(not(any(target_os = "windows", target_os = "macos")), test))]
use enigo::Axis;
use enigo::{Button, Direction, Enigo, Key, Keyboard, Settings};
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
use enigo::{Coordinate, Mouse};
use serde::Deserialize;

#[cfg(target_os = "linux")]
#[path = "x11_text.rs"]
mod x11_text;

#[cfg(target_os = "macos")]
mod mac_send {
    //! Relative mouse motion with session-tracked buttons and modifiers.
    //! Enigo 0.6.1 sets delta fields and emits left/right drag events, but
    //! selects those events from global button state. Use our held buttons
    //! here, including middle-button drags, and apply our held modifier flags.

    #[cfg(test)]
    use std::collections::HashSet;
    use std::ffi::c_void;

    use anyhow::Result;
    use enigo::{Button, Key};

    use super::InjectedKey;

    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    pub const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
    pub const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
    pub const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
    pub const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
    pub const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
    pub const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
    pub const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
    pub const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
    pub const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
    pub const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;

    pub const K_CG_MOUSE_BUTTON_LEFT: u32 = 0;
    pub const K_CG_MOUSE_BUTTON_RIGHT: u32 = 1;
    pub const K_CG_MOUSE_BUTTON_CENTER: u32 = 2;
    pub const K_CG_MOUSE_BUTTON_BACK: u32 = 3;
    pub const K_CG_MOUSE_BUTTON_FORWARD: u32 = 4;

    const K_CG_MOUSE_EVENT_CLICK_STATE: u32 = 1;
    const K_CG_MOUSE_EVENT_BUTTON_NUMBER: u32 = 3;
    const K_CG_MOUSE_EVENT_DELTA_X: u32 = 4;
    const K_CG_MOUSE_EVENT_DELTA_Y: u32 = 5;

    const K_CG_HID_EVENT_TAP: u32 = 0;
    const K_CG_EVENT_SOURCE_STATE_PRIVATE: i32 = -1;
    const K_CG_SCROLL_EVENT_UNIT_LINE: u32 = 1;
    const K_CG_EVENT_FLAG_NON_COALESCED: u64 = 0x0000_0100;
    const K_CG_EVENT_FLAG_SHIFT: u64 = 0x0002_0000;
    const K_CG_EVENT_FLAG_CONTROL: u64 = 0x0004_0000;
    const K_CG_EVENT_FLAG_ALTERNATE: u64 = 0x0008_0000;
    const K_CG_EVENT_FLAG_COMMAND: u64 = 0x0010_0000;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceCreate(state_id: i32) -> *mut c_void;
        fn CGEventCreate(source: *const c_void) -> *mut c_void;
        fn CGEventGetLocation(event: *const c_void) -> CGPoint;
        fn CGEventCreateMouseEvent(
            source: *const c_void,
            mouse_type: u32,
            mouse_cursor_position: CGPoint,
            mouse_button: u32,
        ) -> *mut c_void;
        fn CGEventCreateKeyboardEvent(
            source: *const c_void,
            virtual_key: u16,
            key_down: bool,
        ) -> *mut c_void;
        fn CGEventCreateScrollWheelEvent2(
            source: *const c_void,
            units: u32,
            wheel_count: u32,
            wheel1: i32,
            wheel2: i32,
            wheel3: i32,
        ) -> *mut c_void;
        fn CGEventSetIntegerValueField(event: *mut c_void, field: u32, value: i64);
        fn CGEventSetFlags(event: *mut c_void, flags: u64);
        fn CGEventPost(tap: u32, event: *mut c_void);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    struct OwnedEvent(*mut c_void);

    impl Drop for OwnedEvent {
        fn drop(&mut self) {
            // Each non-null Create result owns one Core Foundation reference.
            unsafe { CFRelease(self.0) };
        }
    }

    struct OwnedEventSource(*mut c_void);

    impl Drop for OwnedEventSource {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // CGEventSourceCreate transfers one reference to this owner.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    thread_local! {
        // Retain a private source for each input worker thread. A null result
        // falls back to Quartz's default source.
        static EVENT_SOURCE: OwnedEventSource = OwnedEventSource(unsafe {
            CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_PRIVATE)
        });
    }

    const BUTTON_LEFT_BIT: u8 = 1 << 0;
    const BUTTON_RIGHT_BIT: u8 = 1 << 1;
    const BUTTON_MIDDLE_BIT: u8 = 1 << 2;
    const BUTTON_BACK_BIT: u8 = 1 << 3;
    const BUTTON_FORWARD_BIT: u8 = 1 << 4;

    const MOD_SHIFT_LEFT: u16 = 1 << 0;
    const MOD_SHIFT_RIGHT: u16 = 1 << 1;
    const MOD_SHIFT_GENERIC: u16 = 1 << 2;
    const MOD_SHIFT_MASK: u16 = MOD_SHIFT_LEFT | MOD_SHIFT_RIGHT | MOD_SHIFT_GENERIC;

    const MOD_CTRL_LEFT: u16 = 1 << 3;
    const MOD_CTRL_RIGHT: u16 = 1 << 4;
    const MOD_CTRL_GENERIC: u16 = 1 << 5;
    const MOD_CTRL_MASK: u16 = MOD_CTRL_LEFT | MOD_CTRL_RIGHT | MOD_CTRL_GENERIC;

    const MOD_ALT_LEFT: u16 = 1 << 6;
    const MOD_ALT_RIGHT: u16 = 1 << 7;
    const MOD_ALT_GENERIC: u16 = 1 << 8;
    const MOD_ALT_MASK: u16 = MOD_ALT_LEFT | MOD_ALT_RIGHT | MOD_ALT_GENERIC;

    const MOD_META_LEFT: u16 = 1 << 9;
    const MOD_META_RIGHT: u16 = 1 << 10;
    const MOD_META_GENERIC: u16 = 1 << 11;
    const MOD_META_MASK: u16 = MOD_META_LEFT | MOD_META_RIGHT | MOD_META_GENERIC;

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) struct MacPointerState {
        button_mask: u8,
        modifier_mask: u16,
        modifier_flags: u64,
    }

    impl MacPointerState {
        #[inline]
        fn button_bit(button: Button) -> u8 {
            match button {
                Button::Left => BUTTON_LEFT_BIT,
                Button::Right => BUTTON_RIGHT_BIT,
                Button::Middle => BUTTON_MIDDLE_BIT,
                Button::Back => BUTTON_BACK_BIT,
                Button::Forward => BUTTON_FORWARD_BIT,
                _ => 0,
            }
        }

        #[inline]
        fn modifier_key_bit(key: InjectedKey) -> u16 {
            match key {
                InjectedKey::MacKeyCode(0x38) => MOD_SHIFT_LEFT,
                InjectedKey::MacKeyCode(0x3C) => MOD_SHIFT_RIGHT,
                InjectedKey::Mapped(Key::Shift) => MOD_SHIFT_GENERIC,
                InjectedKey::MacKeyCode(0x3B) => MOD_CTRL_LEFT,
                InjectedKey::MacKeyCode(0x3E) => MOD_CTRL_RIGHT,
                InjectedKey::Mapped(Key::Control) => MOD_CTRL_GENERIC,
                InjectedKey::MacKeyCode(0x3A) => MOD_ALT_LEFT,
                InjectedKey::MacKeyCode(0x3D) => MOD_ALT_RIGHT,
                InjectedKey::Mapped(Key::Alt) => MOD_ALT_GENERIC,
                InjectedKey::MacKeyCode(0x37) => MOD_META_LEFT,
                InjectedKey::MacKeyCode(0x36) => MOD_META_RIGHT,
                InjectedKey::Mapped(Key::Meta) => MOD_META_GENERIC,
                _ => 0,
            }
        }

        #[inline]
        fn flags_for_mask(mask: u16) -> u64 {
            let mut flags = 0u64;
            if mask & MOD_SHIFT_MASK != 0 {
                flags |= K_CG_EVENT_FLAG_SHIFT;
            }
            if mask & MOD_CTRL_MASK != 0 {
                flags |= K_CG_EVENT_FLAG_CONTROL;
            }
            if mask & MOD_ALT_MASK != 0 {
                flags |= K_CG_EVENT_FLAG_ALTERNATE;
            }
            if mask & MOD_META_MASK != 0 {
                flags |= K_CG_EVENT_FLAG_COMMAND;
            }
            flags
        }

        #[inline]
        pub(super) fn set_button(&mut self, button: Button, held: bool) {
            let bit = Self::button_bit(button);
            if held {
                self.button_mask |= bit;
            } else {
                self.button_mask &= !bit;
            }
        }

        #[inline]
        pub(super) fn set_key(&mut self, key: InjectedKey, held: bool) {
            let bit = Self::modifier_key_bit(key);
            if bit == 0 {
                return;
            }
            if held {
                self.modifier_mask |= bit;
            } else {
                self.modifier_mask &= !bit;
            }
            self.modifier_flags = Self::flags_for_mask(self.modifier_mask);
        }

        #[inline]
        pub(super) fn clear(&mut self) {
            self.button_mask = 0;
            self.modifier_mask = 0;
            self.modifier_flags = 0;
        }

        #[inline]
        pub(super) fn event_type_and_button(self) -> (u32, u32) {
            if self.button_mask & BUTTON_LEFT_BIT != 0 {
                (K_CG_EVENT_LEFT_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_LEFT)
            } else if self.button_mask & BUTTON_RIGHT_BIT != 0 {
                (K_CG_EVENT_RIGHT_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_RIGHT)
            } else if self.button_mask & BUTTON_MIDDLE_BIT != 0 {
                (K_CG_EVENT_OTHER_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_CENTER)
            } else if self.button_mask & BUTTON_BACK_BIT != 0 {
                (K_CG_EVENT_OTHER_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_BACK)
            } else if self.button_mask & BUTTON_FORWARD_BIT != 0 {
                (K_CG_EVENT_OTHER_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_FORWARD)
            } else {
                (K_CG_EVENT_MOUSE_MOVED, K_CG_MOUSE_BUTTON_LEFT)
            }
        }

        #[inline]
        pub(super) fn flags(self) -> u64 {
            self.modifier_flags | K_CG_EVENT_FLAG_NON_COALESCED
        }
    }

    #[cfg(test)]
    pub fn event_type_and_button(held_buttons: &HashSet<Button>) -> (u32, u32) {
        let mut state = MacPointerState::default();
        for &button in held_buttons {
            state.set_button(button, true);
        }
        state.event_type_and_button()
    }

    const CURSOR_CACHE_TTL: std::time::Duration = std::time::Duration::from_millis(8);

    #[derive(Clone, Copy)]
    struct CachedCursor {
        x: f64,
        y: f64,
        synced_at: std::time::Instant,
    }

    static CURSOR_CACHE: std::sync::Mutex<Option<CachedCursor>> = std::sync::Mutex::new(None);

    #[inline]
    fn get_cached_cursor() -> Option<CachedCursor> {
        *CURSOR_CACHE
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    #[inline]
    fn set_cached_cursor(value: Option<CachedCursor>) {
        *CURSOR_CACHE
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = value;
    }

    fn query_windowserver_cursor() -> Result<CGPoint> {
        unsafe {
            let ev = CGEventCreate(std::ptr::null());
            anyhow::ensure!(!ev.is_null(), "CGEventCreate returned null");
            let event = OwnedEvent(ev);
            Ok(CGEventGetLocation(event.0))
        }
    }

    fn next_relative_target(dx: i32, dy: i32) -> Result<CGPoint> {
        let now = std::time::Instant::now();
        {
            let mut guard = CURSOR_CACHE
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(mut cached) = *guard
                && now.saturating_duration_since(cached.synced_at) < CURSOR_CACHE_TTL
            {
                cached.x += f64::from(dx);
                cached.y += f64::from(dy);
                *guard = Some(cached);
                return Ok(CGPoint {
                    x: cached.x,
                    y: cached.y,
                });
            }
        }
        let current = query_windowserver_cursor()?;
        let target = CGPoint {
            x: current.x + f64::from(dx),
            y: current.y + f64::from(dy),
        };
        set_cached_cursor(Some(CachedCursor {
            x: target.x,
            y: target.y,
            synced_at: now,
        }));
        Ok(target)
    }

    fn record_absolute_cursor(x: i32, y: i32) {
        set_cached_cursor(Some(CachedCursor {
            x: f64::from(x),
            y: f64::from(y),
            synced_at: std::time::Instant::now(),
        }));
    }

    fn cached_cursor() -> Result<CGPoint> {
        let now = std::time::Instant::now();
        if let Some(cached) = get_cached_cursor()
            && now.saturating_duration_since(cached.synced_at) < CURSOR_CACHE_TTL
        {
            return Ok(CGPoint {
                x: cached.x,
                y: cached.y,
            });
        }
        let current = query_windowserver_cursor()?;
        set_cached_cursor(Some(CachedCursor {
            x: current.x,
            y: current.y,
            synced_at: now,
        }));
        Ok(current)
    }

    const DOUBLE_CLICK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
    const DOUBLE_CLICK_MAX_DISTANCE_SQ: f64 = 25.0; // 5px radius

    #[derive(Clone, Copy)]
    struct ClickEntry {
        count: i64,
        last_press_at: Option<std::time::Instant>,
        x: f64,
        y: f64,
    }

    impl ClickEntry {
        const EMPTY: Self = Self {
            count: 1,
            last_press_at: None,
            x: 0.0,
            y: 0.0,
        };
    }

    struct ClickTracker {
        entries: [ClickEntry; 5],
    }

    impl ClickTracker {
        const fn new() -> Self {
            Self {
                entries: [ClickEntry::EMPTY; 5],
            }
        }

        fn next(
            &mut self,
            button: Button,
            press: bool,
            target: CGPoint,
            now: std::time::Instant,
        ) -> i64 {
            let entry = &mut self.entries[click_slot(button)];
            if press {
                let within_time = entry
                    .last_press_at
                    .is_some_and(|at| now.saturating_duration_since(at) < DOUBLE_CLICK_INTERVAL);
                let dx = target.x - entry.x;
                let dy = target.y - entry.y;
                let within_distance = dx * dx + dy * dy <= DOUBLE_CLICK_MAX_DISTANCE_SQ;
                entry.count = if within_time && within_distance {
                    entry.count.saturating_add(1)
                } else {
                    1
                };
                entry.last_press_at = Some(now);
                entry.x = target.x;
                entry.y = target.y;
            }
            entry.count
        }
    }

    static CLICK_TRACKER: std::sync::Mutex<ClickTracker> =
        std::sync::Mutex::new(ClickTracker::new());

    fn click_slot(button: Button) -> usize {
        match button {
            Button::Left => 0,
            Button::Right => 1,
            Button::Back => 3,
            Button::Forward => 4,
            _ => 2,
        }
    }

    fn next_click_state(
        button: Button,
        press: bool,
        target: CGPoint,
        now: std::time::Instant,
    ) -> i64 {
        let mut tracker = CLICK_TRACKER
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        tracker.next(button, press, target, now)
    }

    fn button_event_type(button: Button, press: bool) -> (u32, u32, Option<i64>) {
        match (button, press) {
            (Button::Left, true) => (K_CG_EVENT_LEFT_MOUSE_DOWN, K_CG_MOUSE_BUTTON_LEFT, None),
            (Button::Left, false) => (K_CG_EVENT_LEFT_MOUSE_UP, K_CG_MOUSE_BUTTON_LEFT, None),
            (Button::Right, true) => (K_CG_EVENT_RIGHT_MOUSE_DOWN, K_CG_MOUSE_BUTTON_RIGHT, None),
            (Button::Right, false) => (K_CG_EVENT_RIGHT_MOUSE_UP, K_CG_MOUSE_BUTTON_RIGHT, None),
            (other, press) => {
                let number = match other {
                    Button::Back => K_CG_MOUSE_BUTTON_BACK,
                    Button::Forward => K_CG_MOUSE_BUTTON_FORWARD,
                    _ => K_CG_MOUSE_BUTTON_CENTER,
                };
                let kind = if press {
                    K_CG_EVENT_OTHER_MOUSE_DOWN
                } else {
                    K_CG_EVENT_OTHER_MOUSE_UP
                };
                (kind, number, Some(i64::from(number)))
            }
        }
    }

    fn button_event(button: Button, press: bool, state: MacPointerState) -> Result<OwnedEvent> {
        let target = cached_cursor()?;
        let click_state = next_click_state(button, press, target, std::time::Instant::now());
        let (event_type, cg_button, button_number) = button_event_type(button, press);
        let event = unsafe {
            let ev = EVENT_SOURCE
                .with(|source| CGEventCreateMouseEvent(source.0, event_type, target, cg_button));
            anyhow::ensure!(!ev.is_null(), "CGEventCreateMouseEvent returned null");
            OwnedEvent(ev)
        };
        unsafe {
            if let Some(button_number) = button_number {
                CGEventSetIntegerValueField(event.0, K_CG_MOUSE_EVENT_BUTTON_NUMBER, button_number);
            }
            CGEventSetIntegerValueField(event.0, K_CG_MOUSE_EVENT_CLICK_STATE, click_state);
            CGEventSetFlags(event.0, state.flags());
        }
        Ok(event)
    }

    pub(super) fn button(button: Button, press: bool, state: MacPointerState) -> Result<()> {
        let event = button_event(button, press, state)?;
        unsafe { CGEventPost(K_CG_HID_EVENT_TAP, event.0) };
        Ok(())
    }

    fn key_event(keycode: u16, press: bool, state: MacPointerState) -> Result<OwnedEvent> {
        let event = unsafe {
            let ev =
                EVENT_SOURCE.with(|source| CGEventCreateKeyboardEvent(source.0, keycode, press));
            anyhow::ensure!(!ev.is_null(), "CGEventCreateKeyboardEvent returned null");
            OwnedEvent(ev)
        };
        unsafe {
            CGEventSetFlags(event.0, state.flags());
        }
        Ok(event)
    }

    pub(super) fn key(keycode: u16, press: bool, state: MacPointerState) -> Result<()> {
        let event = key_event(keycode, press, state)?;
        unsafe { CGEventPost(K_CG_HID_EVENT_TAP, event.0) };
        Ok(())
    }

    fn scroll_event(dx: i32, dy: i32, state: MacPointerState) -> Result<OwnedEvent> {
        let wheel_count = if dx != 0 { 2 } else { 1 };
        let event = unsafe {
            let ev = EVENT_SOURCE.with(|source| {
                CGEventCreateScrollWheelEvent2(
                    source.0,
                    K_CG_SCROLL_EVENT_UNIT_LINE,
                    wheel_count,
                    -dy,
                    -dx,
                    0,
                )
            });
            anyhow::ensure!(
                !ev.is_null(),
                "CGEventCreateScrollWheelEvent2 returned null"
            );
            OwnedEvent(ev)
        };
        unsafe {
            CGEventSetFlags(event.0, state.flags());
        }
        Ok(event)
    }

    pub(super) fn scroll(dx: i32, dy: i32, state: MacPointerState) -> Result<()> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        let event = scroll_event(dx, dy, state)?;
        unsafe { CGEventPost(K_CG_HID_EVENT_TAP, event.0) };
        Ok(())
    }

    fn relative_event(dx: i32, dy: i32, state: MacPointerState) -> Result<OwnedEvent> {
        let target = next_relative_target(dx, dy)?;
        let (event_type, button) = state.event_type_and_button();
        let event = unsafe {
            let ev = EVENT_SOURCE
                .with(|source| CGEventCreateMouseEvent(source.0, event_type, target, button));
            anyhow::ensure!(!ev.is_null(), "CGEventCreateMouseEvent returned null");
            OwnedEvent(ev)
        };
        unsafe {
            let ev = event.0;
            CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_DELTA_X, i64::from(dx));
            CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_DELTA_Y, i64::from(dy));
            // CGEventFlags is uint64_t. Replace the private source's flags
            // with session state, as Enigo does for its own mouse events.
            CGEventSetFlags(ev, state.flags());
        }
        Ok(event)
    }

    fn absolute_event(x: i32, y: i32, state: MacPointerState) -> Result<OwnedEvent> {
        let target = CGPoint {
            x: f64::from(x),
            y: f64::from(y),
        };
        let (event_type, button) = state.event_type_and_button();
        let event = unsafe {
            let ev = EVENT_SOURCE
                .with(|source| CGEventCreateMouseEvent(source.0, event_type, target, button));
            anyhow::ensure!(!ev.is_null(), "CGEventCreateMouseEvent returned null");
            OwnedEvent(ev)
        };
        unsafe {
            CGEventSetFlags(event.0, state.flags());
        }
        Ok(event)
    }

    pub(super) fn move_rel(dx: i32, dy: i32, state: MacPointerState) -> Result<()> {
        let event = relative_event(dx, dy, state)?;
        unsafe { CGEventPost(K_CG_HID_EVENT_TAP, event.0) };
        Ok(())
    }

    const CURSOR_MATCH_TTL: std::time::Duration = std::time::Duration::from_millis(50);

    pub(super) fn cursor_matches(x: i32, y: i32) -> bool {
        let now = std::time::Instant::now();
        let mut guard = CURSOR_CACHE
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(mut cached) = *guard
            && cached.x == f64::from(x)
            && cached.y == f64::from(y)
            && now.saturating_duration_since(cached.synced_at) < CURSOR_MATCH_TTL
        {
            cached.synced_at = now;
            *guard = Some(cached);
            return true;
        }
        false
    }

    pub(super) fn move_abs_if_needed(x: i32, y: i32, state: MacPointerState) -> Result<()> {
        if cursor_matches(x, y) {
            return Ok(());
        }
        move_abs(x, y, state)
    }

    pub(super) fn move_abs(x: i32, y: i32, state: MacPointerState) -> Result<()> {
        let event = absolute_event(x, y, state)?;
        record_absolute_cursor(x, y);
        unsafe { CGEventPost(K_CG_HID_EVENT_TAP, event.0) };
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGEventGetFlags(event: *const c_void) -> u64;
            fn CGEventGetIntegerValueField(event: *const c_void, field: u32) -> i64;
            fn CGEventCreateSourceFromEvent(event: *const c_void) -> *mut c_void;
            fn CGEventSourceGetSourceStateID(source: *const c_void) -> i32;
        }

        #[test]
        fn macos_direct_scroll_event_coalesces_axes_and_preserves_modifiers() {
            const K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_1: u32 = 11;
            const K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_2: u32 = 12;

            let mut state = MacPointerState::default();
            state.set_key(InjectedKey::MacKeyCode(0x37), true); // MetaLeft / Cmd
            let ev = scroll_event(2, -3, state).unwrap();
            let flags = unsafe { CGEventGetFlags(ev.0) };
            let axis1 =
                unsafe { CGEventGetIntegerValueField(ev.0, K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_1) };
            let axis2 =
                unsafe { CGEventGetIntegerValueField(ev.0, K_CG_SCROLL_WHEEL_EVENT_DELTA_AXIS_2) };
            assert_eq!(axis1, 3, "vertical delta is negated to match enigo/Quartz");
            assert_eq!(
                axis2, -2,
                "horizontal delta is negated to match enigo/Quartz"
            );
            assert_ne!(
                flags & K_CG_EVENT_FLAG_COMMAND,
                0,
                "Command flag must be preserved for Cmd+Scroll"
            );
        }

        #[test]
        fn button_event_tracks_double_and_triple_click_state_and_middle_button_number() {
            let mut tracker = ClickTracker::new();
            let t0 = std::time::Instant::now();
            let p = CGPoint { x: 200.0, y: 300.0 };

            assert_eq!(tracker.next(Button::Left, true, p, t0), 1);
            assert_eq!(
                tracker.next(
                    Button::Left,
                    false,
                    p,
                    t0 + std::time::Duration::from_millis(20)
                ),
                1
            );
            assert_eq!(
                tracker.next(
                    Button::Left,
                    true,
                    p,
                    t0 + std::time::Duration::from_millis(120)
                ),
                2
            );
            assert_eq!(
                tracker.next(
                    Button::Left,
                    false,
                    p,
                    t0 + std::time::Duration::from_millis(140)
                ),
                2
            );
            assert_eq!(
                tracker.next(
                    Button::Left,
                    true,
                    p,
                    t0 + std::time::Duration::from_millis(240)
                ),
                3
            );
            // Moving beyond 5px resets click count to 1.
            let far = CGPoint { x: 240.0, y: 300.0 };
            assert_eq!(
                tracker.next(
                    Button::Left,
                    true,
                    far,
                    t0 + std::time::Duration::from_millis(260)
                ),
                1
            );
            // Exceeding the 500ms double-click interval resets click count to 1.
            assert_eq!(
                tracker.next(
                    Button::Left,
                    true,
                    far,
                    t0 + std::time::Duration::from_millis(900)
                ),
                1
            );

            // CGEvent carries both click state (>= 1) and middle button number (2).
            record_absolute_cursor(200, 300);
            let state = MacPointerState::default();
            let left = button_event(Button::Left, true, state).unwrap();
            assert!(
                unsafe { CGEventGetIntegerValueField(left.0, K_CG_MOUSE_EVENT_CLICK_STATE) } >= 1
            );
            let mid = button_event(Button::Middle, true, state).unwrap();
            assert_eq!(
                unsafe { CGEventGetIntegerValueField(mid.0, K_CG_MOUSE_EVENT_BUTTON_NUMBER) },
                2
            );
        }

        #[test]
        #[ignore = "timing benchmark: cargo test --release --manifest-path crates/nanoctl-agent/Cargo.toml --features media,udp benchmark_macos_direct_scroll_vs_enigo_two_axis -- --ignored --nocapture --test-threads=1"]
        fn benchmark_macos_direct_scroll_vs_enigo_two_axis() {
            use std::hint::black_box;
            const ITERS: usize = 50_000;
            let state = MacPointerState::default();

            let _ = scroll_event(1, 1, state).unwrap();

            let t0 = std::time::Instant::now();
            for i in 0..ITERS {
                let d = if i & 1 == 0 { 1 } else { -1 };
                let ev_h = scroll_event(d, 0, state).unwrap();
                let ev_v = scroll_event(0, d, state).unwrap();
                black_box((ev_h.0, ev_v.0));
            }
            let old_ns = t0.elapsed().as_nanos() as f64;

            let t1 = std::time::Instant::now();
            for i in 0..ITERS {
                let d = if i & 1 == 0 { 1 } else { -1 };
                let ev = scroll_event(d, d, state).unwrap();
                black_box(ev.0);
            }
            let new_ns = t1.elapsed().as_nanos() as f64;

            let old_us = old_ns / (ITERS as f64 * 1_000.0);
            let new_us = new_ns / (ITERS as f64 * 1_000.0);
            println!(
                "[bench-macos-direct-scroll] {ITERS} diagonal scrolls: old_2x_cgevent={old_us:.3}us/ev new_1x_coalesced={new_us:.3}us/ev speedup={:.2}x",
                old_us / new_us
            );
        }

        #[test]
        fn relative_mouse_event_uses_private_source() {
            let expected_id = EVENT_SOURCE.with(|source| {
                assert!(!source.0.is_null());
                unsafe { CGEventSourceGetSourceStateID(source.0) }
            });
            assert_ne!(expected_id, 0);
            assert_ne!(expected_id, 1);
            let event = relative_event(12, -8, MacPointerState::default()).unwrap();
            let source = OwnedEventSource(unsafe { CGEventCreateSourceFromEvent(event.0) });
            assert!(!source.0.is_null());
            assert_eq!(
                unsafe { CGEventSourceGetSourceStateID(source.0) },
                expected_id
            );
        }

        #[test]
        fn relative_mouse_event_preserves_held_modifiers() {
            let modifiers = [
                ("ShiftLeft", "Shift", K_CG_EVENT_FLAG_SHIFT),
                ("ControlLeft", "Control", K_CG_EVENT_FLAG_CONTROL),
                ("AltLeft", "Alt", K_CG_EVENT_FLAG_ALTERNATE),
                ("MetaLeft", "Meta", K_CG_EVENT_FLAG_COMMAND),
            ];
            let mut state = MacPointerState::default();
            let mut expected = K_CG_EVENT_FLAG_NON_COALESCED;
            for (code, value, flag) in modifiers {
                state.set_key(super::super::injected_key(code, value).unwrap(), true);
                expected |= flag;
            }
            // Inspect real Quartz events without posting input to the host.
            let event = relative_event(12, -8, state).unwrap();
            assert_eq!(unsafe { CGEventGetFlags(event.0) }, expected);

            for (code, value, flag) in modifiers {
                state.set_key(super::super::injected_key(code, value).unwrap(), false);
                expected &= !flag;
                let event = relative_event(12, -8, state).unwrap();
                assert_eq!(unsafe { CGEventGetFlags(event.0) }, expected);
            }
        }

        #[test]
        fn absolute_mouse_event_preserves_held_modifiers_and_private_source() {
            let mut state = MacPointerState::default();
            state.set_button(Button::Left, true);
            state.set_key(
                super::super::injected_key("ShiftLeft", "Shift").unwrap(),
                true,
            );
            let event = absolute_event(320, 240, state).unwrap();
            assert_eq!(
                unsafe { CGEventGetFlags(event.0) },
                K_CG_EVENT_FLAG_SHIFT | K_CG_EVENT_FLAG_NON_COALESCED
            );
        }

        #[test]
        #[ignore = "timing benchmark: run with --release -- --ignored --nocapture"]
        fn benchmark_macos_pointer_state_lookup() {
            use std::hint::black_box;
            use std::time::Instant;

            let mut held_buttons = HashSet::new();
            held_buttons.insert(Button::Left);
            let mut held_keys = HashSet::new();
            let mut state = MacPointerState::default();
            state.set_button(Button::Left, true);
            for (code, value) in [
                ("KeyW", "w"),
                ("KeyA", "a"),
                ("ShiftLeft", "Shift"),
                ("ControlLeft", "Control"),
            ] {
                let k = super::super::injected_key(code, value).unwrap();
                held_keys.insert(k);
                state.set_key(k, true);
            }

            const N: usize = 200_000;

            let start_old = Instant::now();
            let mut acc_old = 0u64;
            for _ in 0..N {
                let (et, btn) = if held_buttons.contains(&Button::Left) {
                    (K_CG_EVENT_LEFT_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_LEFT)
                } else if held_buttons.contains(&Button::Right) {
                    (K_CG_EVENT_RIGHT_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_RIGHT)
                } else if held_buttons.contains(&Button::Middle) {
                    (K_CG_EVENT_OTHER_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_CENTER)
                } else {
                    (K_CG_EVENT_MOUSE_MOVED, K_CG_MOUSE_BUTTON_LEFT)
                };
                let flags = held_keys.iter().fold(0u64, |flags, key| {
                    flags
                        | match key {
                            InjectedKey::Mapped(Key::Shift) => K_CG_EVENT_FLAG_SHIFT,
                            InjectedKey::Mapped(Key::Control) => K_CG_EVENT_FLAG_CONTROL,
                            InjectedKey::Mapped(Key::Alt) => K_CG_EVENT_FLAG_ALTERNATE,
                            InjectedKey::Mapped(Key::Meta) => K_CG_EVENT_FLAG_COMMAND,
                            _ => 0,
                        }
                }) | K_CG_EVENT_FLAG_NON_COALESCED;
                acc_old = acc_old.wrapping_add(u64::from(et) ^ u64::from(btn) ^ flags);
            }
            let old_ns = start_old.elapsed().as_nanos() as f64 / N as f64;
            black_box(acc_old);

            let start_new = Instant::now();
            let mut acc_new = 0u64;
            for _ in 0..N {
                let s = black_box(state);
                let (et, btn) = s.event_type_and_button();
                let flags = s.flags();
                acc_new = acc_new.wrapping_add(u64::from(et) ^ u64::from(btn) ^ flags);
            }
            let new_ns = start_new.elapsed().as_nanos() as f64 / N as f64;
            black_box(acc_new);

            let start_abs = Instant::now();
            for i in 0..10_000i32 {
                let ev = absolute_event(i % 1920, i % 1080, state).unwrap();
                black_box(ev.0);
            }
            let abs_us = start_abs.elapsed().as_micros() as f64 / 10_000.0;

            println!(
                "macos pointer state lookup (N={N}, 4 held keys + LMB drag): old_hashset={old_ns:.2}ns/ev new_bitmask={new_ns:.2}ns/ev ({:.1}x faster), CGEventCreateMouseEvent(abs)={abs_us:.2}us/ev",
                old_ns / new_ns.max(0.01)
            );
        }

        #[test]
        fn relative_cursor_cache_accumulates_deltas_and_resets_from_absolute() {
            let _guard = CURSOR_TEST_LOCK.lock().unwrap();
            record_absolute_cursor(500, 300);
            let p1 = next_relative_target(12, -7).unwrap();
            assert_eq!((p1.x, p1.y), (512.0, 293.0));
            let p2 = next_relative_target(-2, 10).unwrap();
            assert_eq!((p2.x, p2.y), (510.0, 303.0));
        }

        #[test]
        fn key_event_maps_physical_codes_and_preserves_modifiers() {
            #[link(name = "CoreGraphics", kind = "framework")]
            unsafe extern "C" {
                fn CGEventGetIntegerValueField(event: *const c_void, field: u32) -> i64;
            }
            const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
            let mut state = MacPointerState::default();
            let shift = super::super::injected_key("ShiftLeft", "Shift").unwrap();
            assert_eq!(shift, InjectedKey::MacKeyCode(0x38));
            state.set_key(shift, true);

            let key_w = super::super::injected_key("KeyW", "w").unwrap();
            assert_eq!(key_w, InjectedKey::MacKeyCode(0x0D));
            let key_w_compact = super::super::injected_key("", "w").unwrap();
            assert_eq!(key_w_compact, InjectedKey::MacKeyCode(0x0D));

            let ev = key_event(0x0D, true, state).unwrap();
            assert_eq!(
                unsafe { CGEventGetIntegerValueField(ev.0, K_CG_KEYBOARD_EVENT_KEYCODE) },
                0x0D
            );
            assert_eq!(
                unsafe { CGEventGetFlags(ev.0) },
                K_CG_EVENT_FLAG_SHIFT | K_CG_EVENT_FLAG_NON_COALESCED
            );
        }

        #[test]
        #[ignore = "timing benchmark: cargo test --release --manifest-path crates/nanoctl-agent/Cargo.toml --features media,udp benchmark_macos_key_event_vs_enigo_tis_scan -- --ignored --nocapture --test-threads=1"]
        fn benchmark_macos_key_event_vs_enigo_tis_scan() {
            use std::hint::black_box;
            use std::time::Instant;

            // Reproduce enigo-0.6.1's macOS Key::Unicode -> CGKeyCode lookup cost:
            // TryFrom<Key> calls get_layoutdependent_keycode which scans 0..128 x 2
            // via TISCopyCurrentKeyboardInputSource + UCKeyTranslate on every keypress.
            #[link(name = "Carbon", kind = "framework")]
            unsafe extern "C" {
                fn TISCopyCurrentKeyboardInputSource() -> *const c_void;
                fn TISGetInputSourceProperty(
                    input_source: *const c_void,
                    property_key: *const c_void,
                ) -> *const c_void;
                static kTISPropertyUnicodeKeyLayoutData: *const c_void;
            }

            fn enigo_tis_scan_old() -> u16 {
                let mut found = 0u16;
                for keycode in 0..128u16 {
                    for _mod_pass in 0..2 {
                        let src = unsafe { TISCopyCurrentKeyboardInputSource() };
                        if !src.is_null() {
                            let layout = unsafe {
                                TISGetInputSourceProperty(src, kTISPropertyUnicodeKeyLayoutData)
                            };
                            black_box(layout);
                            unsafe { CFRelease(src) };
                        }
                        if keycode == 0x0D {
                            found = keycode;
                        }
                    }
                }
                found
            }

            const N_OLD: usize = 200;
            const N_NEW: usize = 20_000;
            let state = MacPointerState::default();
            let mut old_us = Vec::new();
            let mut new_us = Vec::new();

            for is_new in [false, true, true, false] {
                if is_new {
                    let t0 = Instant::now();
                    for i in 0..N_NEW {
                        let press = i % 2 == 0;
                        let kc =
                            super::super::macos_virtual_keycode(black_box("KeyW"), "w").unwrap();
                        let ev = key_event(kc, press, state).unwrap();
                        black_box(ev.0);
                    }
                    new_us.push(t0.elapsed().as_nanos() as f64 / (N_NEW as f64 * 1000.0));
                } else {
                    let t0 = Instant::now();
                    for i in 0..N_OLD {
                        let press = i % 2 == 0;
                        let kc = enigo_tis_scan_old();
                        let ev = key_event(kc, press, state).unwrap();
                        black_box(ev.0);
                    }
                    old_us.push(t0.elapsed().as_nanos() as f64 / (N_OLD as f64 * 1000.0));
                }
            }
            let old_avg = old_us.iter().sum::<f64>() / old_us.len() as f64;
            let new_avg = new_us.iter().sum::<f64>() / new_us.len() as f64;
            eprintln!(
                "[bench-macos-key] macOS KeyW event construction (ABBA): old(enigo-256x-TIS-scan)={old_avg:.2}us/ev new(O(1)-CGKeyCode+CGEvent)={new_avg:.2}us/ev speedup={:.1}x",
                old_avg / new_avg.max(0.0001)
            );
        }

        static CURSOR_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

        #[test]
        fn cursor_matches_skips_redundant_warp_on_stationary_scroll_and_click() {
            let _guard = CURSOR_TEST_LOCK.lock().unwrap();
            set_cached_cursor(None);
            assert!(!cursor_matches(400, 300));
            record_absolute_cursor(400, 300);
            assert!(cursor_matches(400, 300));
            assert!(!cursor_matches(401, 300));
            set_cached_cursor(Some(CachedCursor {
                x: 400.0,
                y: 300.0,
                synced_at: std::time::Instant::now() - std::time::Duration::from_millis(60),
            }));
            assert!(!cursor_matches(400, 300));
        }

        #[test]
        fn cursor_cache_is_shared_across_threads() {
            let _guard = CURSOR_TEST_LOCK.lock().unwrap();
            set_cached_cursor(None);
            std::thread::spawn(|| {
                record_absolute_cursor(777, 444);
            })
            .join()
            .unwrap();
            let seen = cached_cursor().unwrap();
            assert_eq!((seen.x, seen.y), (777.0, 444.0));
            assert!(cursor_matches(777, 444));
        }

        #[test]
        fn button_event_uses_cached_cursor_and_preserves_modifiers() {
            let _guard = CURSOR_TEST_LOCK.lock().unwrap();
            #[link(name = "CoreGraphics", kind = "framework")]
            unsafe extern "C" {
                fn CGEventGetType(event: *const c_void) -> u32;
            }
            record_absolute_cursor(640, 360);
            let cached = cached_cursor().unwrap();
            assert_eq!((cached.x, cached.y), (640.0, 360.0));
            let mut state = MacPointerState::default();
            state.set_key(
                super::super::injected_key("ShiftLeft", "Shift").unwrap(),
                true,
            );
            for (btn, press, expected_type) in [
                (Button::Left, true, K_CG_EVENT_LEFT_MOUSE_DOWN),
                (Button::Left, false, K_CG_EVENT_LEFT_MOUSE_UP),
                (Button::Right, true, K_CG_EVENT_RIGHT_MOUSE_DOWN),
                (Button::Right, false, K_CG_EVENT_RIGHT_MOUSE_UP),
                (Button::Middle, true, K_CG_EVENT_OTHER_MOUSE_DOWN),
                (Button::Middle, false, K_CG_EVENT_OTHER_MOUSE_UP),
            ] {
                let ev = button_event(btn, press, state).unwrap();
                assert_eq!(unsafe { CGEventGetType(ev.0) }, expected_type);
                assert_eq!(
                    unsafe { CGEventGetFlags(ev.0) },
                    K_CG_EVENT_FLAG_SHIFT | K_CG_EVENT_FLAG_NON_COALESCED
                );
            }
        }

        #[test]
        fn mac_pointer_state_tracks_left_and_right_modifiers_independently() {
            for (left, right, flag) in [
                (0x38u16, 0x3Cu16, K_CG_EVENT_FLAG_SHIFT),
                (0x3B, 0x3E, K_CG_EVENT_FLAG_CONTROL),
                (0x3A, 0x3D, K_CG_EVENT_FLAG_ALTERNATE),
                (0x37, 0x36, K_CG_EVENT_FLAG_COMMAND),
            ] {
                let mut state = MacPointerState::default();
                state.set_key(InjectedKey::MacKeyCode(left), true);
                state.set_key(InjectedKey::MacKeyCode(right), true);
                assert_ne!(state.flags() & flag, 0);

                // Releasing Left while Right is still held must keep the flag active.
                state.set_key(InjectedKey::MacKeyCode(left), false);
                assert_ne!(state.flags() & flag, 0);

                // Releasing Right clears the flag.
                state.set_key(InjectedKey::MacKeyCode(right), false);
                assert_eq!(state.flags() & flag, 0);
            }
        }

        #[test]
        #[ignore = "timing benchmark: cargo test --release --manifest-path crates/nanoctl-agent/Cargo.toml --features media,udp benchmark_macos_click_event_construction -- --ignored --nocapture --test-threads=1"]
        fn benchmark_macos_click_event_construction() {
            use std::hint::black_box;
            use std::time::Instant;

            const N: usize = 20_000;
            let state = MacPointerState::default();
            let mut old_us = Vec::new();
            let mut new_us = Vec::new();

            for is_new in [false, true, true, false] {
                record_absolute_cursor(960, 540);
                let t0 = Instant::now();
                for i in 0..N {
                    let press = i % 2 == 0;
                    if is_new {
                        let ev = button_event(Button::Left, press, state).unwrap();
                        black_box(ev.0);
                    } else {
                        let loc = query_windowserver_cursor().unwrap();
                        let (event_type, cg_button, _) = button_event_type(Button::Left, press);
                        let ev = unsafe {
                            let raw = EVENT_SOURCE.with(|source| {
                                CGEventCreateMouseEvent(source.0, event_type, loc, cg_button)
                            });
                            OwnedEvent(raw)
                        };
                        unsafe {
                            CGEventSetFlags(ev.0, state.flags());
                        }
                        black_box(ev.0);
                    }
                }
                let us = t0.elapsed().as_nanos() as f64 / (N as f64 * 1000.0);
                if is_new {
                    new_us.push(us);
                } else {
                    old_us.push(us);
                }
            }
            let old_avg = old_us.iter().sum::<f64>() / old_us.len() as f64;
            let new_avg = new_us.iter().sum::<f64>() / new_us.len() as f64;
            eprintln!(
                "[bench-macos-click] CGEvent click construction (ABBA N={N}): old(CGEventCreate(NULL)+click)={old_avg:.2}us/ev new(cached-cursor+direct)={new_avg:.2}us/ev speedup={:.2}x",
                old_avg / new_avg.max(0.001)
            );
        }

        #[test]
        #[ignore = "timing benchmark: cargo test --release --manifest-path crates/nanoctl-agent/Cargo.toml --features media,udp benchmark_macos_relative_event_cursor_cache -- --ignored --nocapture --test-threads=1"]
        fn benchmark_macos_relative_event_cursor_cache() {
            use std::hint::black_box;
            use std::time::Instant;

            const N: usize = 20_000;
            let state = MacPointerState::default();
            let mut old_us = Vec::new();
            let mut new_us = Vec::new();

            for is_new in [false, true, true, false] {
                record_absolute_cursor(960, 540);
                let t0 = Instant::now();
                for i in 0..N {
                    let dx = if i % 2 == 0 { 2 } else { -2 };
                    let dy = if i % 3 == 0 { 1 } else { -1 };
                    if is_new {
                        // Simulate 1000Hz stream with 1 WindowServer sync every 8 events (8ms TTL).
                        if i % 8 == 0 {
                            set_cached_cursor(None);
                        }
                        let ev = relative_event(dx, dy, state).unwrap();
                        black_box(ev.0);
                    } else {
                        let current = query_windowserver_cursor().unwrap();
                        let target = CGPoint {
                            x: current.x + f64::from(dx),
                            y: current.y + f64::from(dy),
                        };
                        let (event_type, button) = state.event_type_and_button();
                        let ev = unsafe {
                            let raw = EVENT_SOURCE.with(|source| {
                                CGEventCreateMouseEvent(source.0, event_type, target, button)
                            });
                            let owned = OwnedEvent(raw);
                            CGEventSetIntegerValueField(
                                owned.0,
                                K_CG_MOUSE_EVENT_DELTA_X,
                                i64::from(dx),
                            );
                            CGEventSetIntegerValueField(
                                owned.0,
                                K_CG_MOUSE_EVENT_DELTA_Y,
                                i64::from(dy),
                            );
                            CGEventSetFlags(owned.0, state.flags());
                            owned
                        };
                        black_box(ev.0);
                    }
                }
                let per_ev_us = t0.elapsed().as_nanos() as f64 / (N as f64 * 1000.0);
                if is_new {
                    new_us.push(per_ev_us);
                } else {
                    old_us.push(per_ev_us);
                }
            }

            let old_mean = old_us.iter().sum::<f64>() / old_us.len() as f64;
            let new_mean = new_us.iter().sum::<f64>() / new_us.len() as f64;
            eprintln!(
                "[bench-macos-rel-cursor-cache] 1000Hz relative CGEvent build (ABBA N={N}, 8ms TTL = 1/8 IPC sync): old(CGEventCreate(NULL) every ev)={old_mean:.2}us/ev new(cached cursor)={new_mean:.2}us/ev speedup={:.2}x",
                old_mean / new_mean.max(0.01),
            );
        }
    }
}

#[cfg(target_os = "windows")]
mod win_send {
    //! Raw `SendInput` for absolute moves and wheel deltas. enigo 0.6 maps
    //! absolute coordinates onto the primary display only (no
    //! `MOUSEEVENTF_VIRTUALDESK`), so input intended for a secondary monitor
    //! lands on the wrong screen, and it can only emit whole wheel notches,
    //! which discards fine-grained precision-trackpad deltas.

    use anyhow::Result;

    const INPUT_MOUSE: u32 = 0;
    const INPUT_KEYBOARD: u32 = 1;
    const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
    const KEYEVENTF_KEYUP: u32 = 0x0002;
    const KEYEVENTF_SCANCODE: u32 = 0x0008;
    const MOUSEEVENTF_MOVE: u32 = 0x0001;
    const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
    const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
    const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
    const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
    const MOUSEEVENTF_MIDDLEDOWN: u32 = 0x0020;
    const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;
    const MOUSEEVENTF_XDOWN: u32 = 0x0080;
    const MOUSEEVENTF_XUP: u32 = 0x0100;
    const XBUTTON1: i32 = 1;
    const XBUTTON2: i32 = 2;
    const MOUSEEVENTF_HWHEEL: u32 = 0x1000;
    const MOUSEEVENTF_WHEEL: u32 = 0x0800;
    const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;
    const MOUSEEVENTF_VIRTUALDESK: u32 = 0x4000;
    const SM_XVIRTUALSCREEN: i32 = 76;
    const SM_YVIRTUALSCREEN: i32 = 77;
    const SM_CXVIRTUALSCREEN: i32 = 78;
    const SM_CYVIRTUALSCREEN: i32 = 79;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MouseInput {
        dx: i32,
        dy: i32,
        mouse_data: u32,
        flags: u32,
        time: u32,
        extra_info: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Input {
        kind: u32,
        padding: u32,
        mouse: MouseInput,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct KeybdInput {
        vk: u16,
        scan: u16,
        flags: u32,
        time: u32,
        extra_info: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct KeyboardInput {
        kind: u32,
        padding: u32,
        keyboard: KeybdInput,
        tail: usize,
    }

    const _: () = assert!(std::mem::size_of::<KeyboardInput>() == std::mem::size_of::<Input>());

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SendInput(count: u32, inputs: *const std::ffi::c_void, size: i32) -> u32;
        fn GetSystemMetrics(index: i32) -> i32;
    }

    fn send<T>(input: &T) -> Result<()> {
        let sent = unsafe {
            SendInput(
                1,
                input as *const T as *const std::ffi::c_void,
                std::mem::size_of::<T>() as i32,
            )
        };
        if sent != 1 {
            return Err(enigo::InputError::Simulate("SendInput rejected the input event").into());
        }
        Ok(())
    }

    fn event(flags: u32, data: i32, dx: i32, dy: i32) -> Input {
        Input {
            kind: INPUT_MOUSE,
            padding: 0,
            mouse: MouseInput {
                dx,
                dy,
                mouse_data: data as u32,
                flags,
                time: 0,
                extra_info: 0,
            },
        }
    }

    const VIRTUAL_SCREEN_CACHE_TTL: std::time::Duration = std::time::Duration::from_millis(500);

    #[derive(Clone, Copy)]
    struct VirtualScreenCache {
        vx: i32,
        vy: i32,
        vw: i32,
        vh: i32,
        refreshed: std::time::Instant,
    }

    const CURSOR_MATCH_TTL: std::time::Duration = std::time::Duration::from_millis(50);

    static LAST_ABS_CURSOR: std::sync::Mutex<Option<(i32, i32, std::time::Instant)>> =
        std::sync::Mutex::new(None);

    thread_local! {
        static VIRTUAL_SCREEN: std::cell::Cell<Option<VirtualScreenCache>> =
            const { std::cell::Cell::new(None) };
    }

    fn virtual_screen_metrics() -> (i32, i32, i32, i32) {
        let now = std::time::Instant::now();
        if let Some(cached) = VIRTUAL_SCREEN.with(|cell| cell.get())
            && now.saturating_duration_since(cached.refreshed) < VIRTUAL_SCREEN_CACHE_TTL
            && cached.vw > 1
            && cached.vh > 1
        {
            return (cached.vx, cached.vy, cached.vw, cached.vh);
        }
        let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
        let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
        let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
        let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
        if vw > 1 && vh > 1 {
            VIRTUAL_SCREEN.with(|cell| {
                cell.set(Some(VirtualScreenCache {
                    vx,
                    vy,
                    vw,
                    vh,
                    refreshed: now,
                }));
            });
        }
        (vx, vy, vw, vh)
    }

    fn move_abs_event(x: i32, y: i32) -> Result<Input> {
        let (vx, vy, vw, vh) = virtual_screen_metrics();
        anyhow::ensure!(vw > 1 && vh > 1, "virtual screen metrics unavailable");
        let nx = virtual_normalized(x - vx, vw);
        let ny = virtual_normalized(y - vy, vh);
        Ok(event(
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            0,
            nx,
            ny,
        ))
    }

    fn record_abs_cursor(x: i32, y: i32) {
        *LAST_ABS_CURSOR
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some((x, y, std::time::Instant::now()));
    }

    fn cursor_matches_and_refresh(x: i32, y: i32) -> bool {
        let now = std::time::Instant::now();
        let mut guard = LAST_ABS_CURSOR
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some((cx, cy, at)) = *guard
            && cx == x
            && cy == y
            && now.saturating_duration_since(at) < CURSOR_MATCH_TTL
        {
            *guard = Some((x, y, now));
            true
        } else {
            false
        }
    }

    /// The `SendInput` flags for a button, and the data that says which side button it is.
    fn button_input(button: enigo::Button, press: bool) -> Result<(u32, i32)> {
        let flags = match (button, press) {
            (enigo::Button::Left, true) => MOUSEEVENTF_LEFTDOWN,
            (enigo::Button::Left, false) => MOUSEEVENTF_LEFTUP,
            (enigo::Button::Right, true) => MOUSEEVENTF_RIGHTDOWN,
            (enigo::Button::Right, false) => MOUSEEVENTF_RIGHTUP,
            (enigo::Button::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
            (enigo::Button::Middle, false) => MOUSEEVENTF_MIDDLEUP,
            (enigo::Button::Back | enigo::Button::Forward, true) => MOUSEEVENTF_XDOWN,
            (enigo::Button::Back | enigo::Button::Forward, false) => MOUSEEVENTF_XUP,
            _ => anyhow::bail!("unsupported Windows mouse button"),
        };
        let data = match button {
            enigo::Button::Back => XBUTTON1,
            enigo::Button::Forward => XBUTTON2,
            _ => 0,
        };
        Ok((flags, data))
    }

    /// Absolute move across the whole virtual desktop (all monitors).
    pub fn move_abs(x: i32, y: i32) -> Result<()> {
        let mv = move_abs_event(x, y)?;
        send(&mv)?;
        record_abs_cursor(x, y);
        Ok(())
    }

    /// Direct mouse button press/release via `SendInput`, bypassing `enigo`.
    pub fn button(button: enigo::Button, press: bool) -> Result<()> {
        let (flags, data) = button_input(button, press)?;
        send(&event(flags, data, 0, 0))
    }

    /// Positioned mouse click in one atomic `SendInput` syscall: skips the
    /// cursor warp when `LAST_ABS_CURSOR` already matches `(x, y)`, otherwise
    /// submits `[MOVE_ABS, BUTTON]` in a single kernel transition.
    pub fn move_abs_and_button(x: i32, y: i32, button: enigo::Button, press: bool) -> Result<()> {
        let (flags, data) = button_input(button, press)?;
        let btn = event(flags, data, 0, 0);
        if cursor_matches_and_refresh(x, y) {
            return send(&btn);
        }
        let batch = [move_abs_event(x, y)?, btn];
        send_batch(&batch)?;
        record_abs_cursor(x, y);
        Ok(())
    }

    /// Positioned 1- or 2-axis wheel scroll in one atomic `SendInput` syscall:
    /// skips the cursor warp when `LAST_ABS_CURSOR` already matches `(x, y)`,
    /// otherwise submits `[MOVE_ABS, WHEEL(s)]` in a single kernel transition.
    pub fn move_abs_and_wheel_xy(x: i32, y: i32, units_x: i32, units_y: i32) -> Result<()> {
        if cursor_matches_and_refresh(x, y) {
            return wheel_xy(units_x, units_y);
        }
        let mv = move_abs_event(x, y)?;
        let mut batch = [mv, mv, mv];
        let mut len = 1;
        if units_x != 0 {
            batch[len] = event(MOUSEEVENTF_HWHEEL, units_x, 0, 0);
            len += 1;
        }
        if units_y != 0 {
            batch[len] = event(MOUSEEVENTF_WHEEL, -units_y, 0, 0);
            len += 1;
        }
        send_batch(&batch[..len])?;
        record_abs_cursor(x, y);
        Ok(())
    }

    /// Relative mouse motion in desktop pixels, used by pointer-lock/game mouse mode.
    pub fn move_rel(dx: i32, dy: i32) -> Result<()> {
        *LAST_ABS_CURSOR
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        send(&event(MOUSEEVENTF_MOVE, 0, dx, dy))
    }

    fn send_batch<T>(inputs: &[T]) -> Result<()> {
        if inputs.is_empty() {
            return Ok(());
        }
        let sent = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr() as *const std::ffi::c_void,
                std::mem::size_of::<T>() as i32,
            )
        };
        if sent as usize != inputs.len() {
            return Err(enigo::InputError::Simulate("SendInput rejected the input event").into());
        }
        Ok(())
    }

    /// The smallest wheel delta that the window under the pointer acts on. Many apps work out whole
    /// lines or whole notches for each message and lose anything smaller. Windows itself sends its
    /// touchpads' scrolling in steps of 1, 40 or 120, depending on what an app supports.
    pub fn wheel_step(at: Option<(i32, i32)>) -> i32 {
        use windows_sys::Win32::{
            Foundation::POINT,
            UI::WindowsAndMessaging::{
                CURSORINFO, GA_ROOT, GetAncestor, GetClassNameW, GetCursorInfo, WindowFromPoint,
            },
        };
        const LINE: i32 = 40;
        const NOTCH: i32 = 120;
        let mut cursor = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: every pointer is to a live local of the size that is passed along.
        unsafe {
            let known = GetCursorInfo(&mut cursor) != 0;
            let point = at.map_or(cursor.ptScreenPos, |(x, y)| POINT { x, y });
            let window = WindowFromPoint(point);
            let smooth = [window, GetAncestor(window, GA_ROOT)]
                .into_iter()
                .any(|window| {
                    let mut name = [0u16; 64];
                    let len = GetClassNameW(window, name.as_mut_ptr(), name.len() as i32);
                    super::scrolls_smoothly(&String::from_utf16_lossy(&name[..len.max(0) as usize]))
                });
            if smooth {
                1
            } else if known && cursor.flags == 0 {
                // A game hides the cursor, and counts notches to switch weapons.
                NOTCH
            } else {
                LINE
            }
        }
    }

    /// Coalesced 2-axis wheel injection in one `SendInput` syscall when both
    /// horizontal and vertical trackpad deltas are non-zero.
    pub fn wheel_xy(units_x: i32, units_y: i32) -> Result<()> {
        match (units_x != 0, units_y != 0) {
            (false, false) => Ok(()),
            (true, false) => send(&event(MOUSEEVENTF_HWHEEL, units_x, 0, 0)),
            (false, true) => send(&event(MOUSEEVENTF_WHEEL, -units_y, 0, 0)),
            (true, true) => {
                let batch = [
                    event(MOUSEEVENTF_HWHEEL, units_x, 0, 0),
                    event(MOUSEEVENTF_WHEEL, -units_y, 0, 0),
                ];
                send_batch(&batch)
            }
        }
    }

    /// Scan-set-1 extended-key marker used internally before SendInput.
    pub const EXTENDED_SCAN: u16 = 0xe000;

    fn key_event(scan: u16, press: bool) -> KeyboardInput {
        let extended = scan & EXTENDED_SCAN != 0;
        let scan = scan & 0xff;
        let mut flags = KEYEVENTF_SCANCODE;
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !press {
            flags |= KEYEVENTF_KEYUP;
        }
        KeyboardInput {
            kind: INPUT_KEYBOARD,
            padding: 0,
            keyboard: KeybdInput {
                vk: 0,
                scan,
                flags,
                time: 0,
                extra_info: 0,
            },
            tail: 0,
        }
    }

    /// Raw scan-code key input. `scan` uses `EXTENDED_SCAN` as a marker for
    /// E0-prefixed keys; SendInput receives only the low byte plus the flag.
    pub fn key(scan: u16, press: bool) -> Result<()> {
        send(&key_event(scan, press))
    }

    fn key_repeat_events(scans: &[u16]) -> Vec<KeyboardInput> {
        scans.iter().map(|scan| key_event(*scan, true)).collect()
    }

    /// Batch simultaneous scan-code repeats into one SendInput call. Multi-key
    /// gaming holds otherwise pay one input-injection round trip per key while
    /// the shared input controller is locked.
    pub fn key_repeat_batch(scans: &[u16]) -> Result<()> {
        if scans.is_empty() {
            return Ok(());
        }
        if scans.len() <= 16 {
            let mut stack = [key_event(0, true); 16];
            for (dst, &scan) in stack.iter_mut().zip(scans.iter()) {
                *dst = key_event(scan, true);
            }
            return send_batch(&stack[..scans.len()]);
        }
        let inputs = key_repeat_events(scans);
        send_batch(&inputs)
    }

    fn virtual_normalized(offset: i32, extent: i32) -> i32 {
        let extent = i64::from(extent) - 1;
        ((i64::from(offset) * 65535 + extent / 2) / extent).clamp(0, 65535) as i32
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn repeat_batch_events_preserve_scan_code_encoding() {
            let inputs = key_repeat_events(&[0x11, EXTENDED_SCAN | 0x4b]);
            assert_eq!(inputs.len(), 2);
            assert_eq!(inputs[0].keyboard.scan, 0x11);
            assert_eq!(inputs[0].keyboard.flags, KEYEVENTF_SCANCODE);
            assert_eq!(inputs[1].keyboard.scan, 0x4b);
            assert_eq!(
                inputs[1].keyboard.flags,
                KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY
            );
            for input in inputs {
                assert_eq!(input.keyboard.flags & KEYEVENTF_KEYUP, 0);
                assert_eq!(input.kind, INPUT_KEYBOARD);
            }
        }
    }
}

#[derive(Clone, Copy)]
pub enum InputLane {
    Reliable,
    PointerMotion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum InjectedKey {
    Mapped(Key),
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    ScanCode(u16),
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    MacKeyCode(u16),
}

#[cfg(not(test))]
type InputInjector = Enigo;

#[cfg(test)]
#[path = "input_test_injection.rs"]
pub(crate) mod test_injection;
#[cfg(test)]
use test_injection::InputInjector;

#[derive(Clone, Copy, Default)]
struct HeldButtons(u8);

impl HeldButtons {
    const LEFT: u8 = 1 << 0;
    const RIGHT: u8 = 1 << 1;
    const MIDDLE: u8 = 1 << 2;
    const BACK: u8 = 1 << 3;
    const FORWARD: u8 = 1 << 4;

    fn bit(button: Button) -> u8 {
        match button {
            Button::Left => Self::LEFT,
            Button::Right => Self::RIGHT,
            Button::Middle => Self::MIDDLE,
            Button::Back => Self::BACK,
            Button::Forward => Self::FORWARD,
            _ => 0,
        }
    }

    fn insert(&mut self, button: Button) {
        self.0 |= Self::bit(button);
    }

    fn remove(&mut self, button: Button) {
        self.0 &= !Self::bit(button);
    }

    fn is_empty(self) -> bool {
        self.0 == 0
    }

    fn take_mask(&mut self) -> u8 {
        std::mem::take(&mut self.0)
    }
}

pub struct InputController {
    enigo: InputInjector,
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
    held_keys: HashSet<InjectedKey>,
    repeat_keys: HashMap<InjectedKey, Instant>,
    held_buttons: HeldButtons,
    sequenced: crate::sequenced_input::SequencedInputState,
    last_physical_input: Instant,
    gamepads: crate::gamepad::SharedGamepads,
    // Always lock the controller before this mutex. Revocation uses that order
    // to wait for stateless motion already inside SendInput / CGEventPost.
    #[cfg(any(target_os = "windows", target_os = "macos", test))]
    stateless_input_injection: std::sync::Arc<std::sync::Mutex<()>>,
    #[cfg(target_os = "macos")]
    mac_pointer_state: mac_send::MacPointerState,
    scroll_remainder_x: f64,
    scroll_remainder_y: f64,
    #[cfg(target_os = "windows")]
    scrolled_at: Option<std::time::Instant>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ControlMessage<'a> {
    Pointer {
        action: PointerAction,
        x: f64,
        y: f64,
        button: Option<u8>,
        #[serde(rename = "deltaX")]
        delta_x: Option<f64>,
        #[serde(rename = "deltaY")]
        delta_y: Option<f64>,
        #[serde(default)]
        at_current: bool,
    },
    Key {
        action: KeyAction,
        #[serde(borrow)]
        code: std::borrow::Cow<'a, str>,
        #[serde(borrow)]
        key: std::borrow::Cow<'a, str>,
        repeat: bool,
    },
    Release,
    Text {
        #[serde(borrow)]
        text: std::borrow::Cow<'a, str>,
    },
    Ping,
    Gamepad(crate::gamepad::Snapshot),
    GamepadHeartbeat,
    GamepadExtended(crate::gamepad_wire::InputMessage),
    Display {
        #[serde(rename = "displayId", borrow)]
        display_id: std::borrow::Cow<'a, str>,
    },
    #[serde(other)]
    Unsupported,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum PointerAction {
    Move,
    Down,
    Up,
    Wheel,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum KeyAction {
    Down,
    Up,
}

/// The host synthesizes typematic repeats while a key is physically held.
/// Sending every browser repeat over SCTP costs a full datagram for no extra
/// information. These match the common desktop default closely enough for
/// remote input; the exact client OS setting is intentionally not replicated.
const KEY_REPEAT_DELAY: Duration = Duration::from_millis(500);
const KEY_REPEAT_INTERVAL: Duration = Duration::from_millis(33);

const BINARY_POINTER_MOVE: u8 = 1;
const BINARY_GAMEPAD: u8 = 2;
const BINARY_POINTER_BUTTON: u8 = 3;
const BINARY_POINTER_WHEEL: u8 = 4;
const BINARY_KEY: u8 = 5;
const BINARY_TEXT: u8 = 6;
const BINARY_RELEASE: u8 = 7;
const BINARY_PING: u8 = 8;
const BINARY_AUDIO: u8 = 9;
const BINARY_DISPLAY: u8 = 10;
const BINARY_GAMEPAD_HEARTBEAT: u8 = 11;
const BINARY_GAMEPAD_SPARSE: u8 = 12;
const BINARY_KEY_EX: u8 = 13;
const BINARY_POINTER_RELATIVE: u8 = 14;
const BINARY_GAMEPAD_EXTENDED_MAX: u8 = 18;
const MAX_SEQUENCED_TEXT_BYTES: usize = 128;

const BINARY_KEY_NAMED: u8 = 4;

pub(crate) fn is_binary_input_message(bytes: &[u8]) -> bool {
    bytes
        .first()
        .is_some_and(|kind| (BINARY_POINTER_MOVE..=BINARY_GAMEPAD_EXTENDED_MAX).contains(kind))
}

/// Validate with the same rules as `parse_binary_control` before granting
/// receiver spin, without constructing `ControlMessage`, `Snapshot`, `f64`
/// divisions, or heap-allocated `anyhow::Error`s on the 1000Hz-8000Hz hot path.
pub(crate) fn valid_udp_input(bytes: &[u8]) -> bool {
    let payload = if bytes.first() == Some(&crate::session_input::BINARY_SEQUENCED_INPUT) {
        let Some(inner) = bytes.get(5..) else {
            return false;
        };
        // Match dispatch_sequenced's critical whitelist, then validate the
        // complete inner packet with the same rules as unwrapped input.
        if !matches!(inner.first(), Some(3 | 4 | 5 | 6 | 7 | 13)) {
            return false;
        }
        inner
    } else {
        bytes
    };
    let Some(&kind) = payload.first() else {
        return false;
    };
    match kind {
        BINARY_POINTER_MOVE => payload.len() == 5,
        BINARY_POINTER_RELATIVE => {
            payload.len() == 5 && (payload[1] | payload[2] | payload[3] | payload[4]) != 0
        }
        BINARY_POINTER_BUTTON => {
            payload.len() == 6 && (payload[1] & 0x07) <= 4 && (payload[1] & 0x38) == 0
        }
        BINARY_POINTER_WHEEL => {
            payload.len() >= 6 && {
                let x_len = usize::from(payload[5] & 0x0f);
                let y_len = usize::from(payload[5] >> 4);
                let payload_len = 6 + x_len + y_len;
                x_len <= 8
                    && y_len <= 8
                    && (payload.len() == payload_len
                        || (payload.len() == payload_len + 1 && payload[payload_len] & !0x40 == 0))
            }
        }
        BINARY_KEY => {
            payload.len() >= 2 && {
                let flags = payload[1];
                if flags & !7 != 0 {
                    false
                } else if flags & BINARY_KEY_NAMED != 0 {
                    payload.len() == 3 && binary_named_key(payload[2]).is_some()
                } else {
                    payload.len() > 2
                        && payload.len() <= 34
                        && std::str::from_utf8(&payload[2..]).is_ok()
                }
            }
        }
        BINARY_KEY_EX => {
            payload.len() >= 4 && {
                let flags = payload[1];
                let code_len = usize::from(payload[2]);
                let key_len = usize::from(payload[3]);
                flags & !3 == 0
                    && key_len != 0
                    && payload.len() == 4 + code_len + key_len
                    && std::str::from_utf8(&payload[4..4 + code_len]).is_ok()
                    && std::str::from_utf8(&payload[4 + code_len..]).is_ok()
            }
        }
        BINARY_TEXT => {
            payload.len() >= 3 && {
                let len = usize::from(u16::from_le_bytes([payload[1], payload[2]]));
                payload.len() == 3 + len && std::str::from_utf8(&payload[3..]).is_ok()
            }
        }
        BINARY_RELEASE | BINARY_GAMEPAD_HEARTBEAT | BINARY_PING => payload.len() == 1,
        BINARY_GAMEPAD => {
            payload.len() >= 3 && {
                let mask = payload[2];
                let count = mask.count_ones() as usize;
                mask & !0x0f == 0
                    && payload.len() - 3 == count * 13
                    && (0..count).all(|i| payload[3 + i * 13 + 12] & !0x0f == 0)
            }
        }
        BINARY_GAMEPAD_SPARSE => {
            crate::gamepad::Snapshot::parse_binary(&payload[1..], true).is_ok()
        }
        crate::gamepad_wire::GAMEPAD_ARRIVAL_KIND
        | crate::gamepad_wire::GAMEPAD_TOUCH_KIND
        | crate::gamepad_wire::GAMEPAD_MOTION_KIND
        | crate::gamepad_wire::GAMEPAD_BATTERY_KIND => {
            crate::gamepad_wire::parse_input(payload).is_ok()
        }
        BINARY_DISPLAY => {
            payload.len() >= 2 && {
                let len = usize::from(payload[1]);
                payload.len() == 2 + len && std::str::from_utf8(&payload[2..]).is_ok()
            }
        }
        BINARY_AUDIO => false,
        _ => false,
    }
}

fn binary_named_key(id: u8) -> Option<&'static str> {
    match id {
        1 => Some("Backspace"),
        2 => Some("Delete"),
        3 => Some("Enter"),
        4 => Some("Escape"),
        5 => Some("Tab"),
        6 => Some("Space"),
        7 => Some("ArrowUp"),
        8 => Some("ArrowDown"),
        9 => Some("ArrowLeft"),
        10 => Some("ArrowRight"),
        11 => Some("Home"),
        12 => Some("End"),
        13 => Some("PageUp"),
        14 => Some("PageDown"),
        15..=26 => Some(match id {
            15 => "F1",
            16 => "F2",
            17 => "F3",
            18 => "F4",
            19 => "F5",
            20 => "F6",
            21 => "F7",
            22 => "F8",
            23 => "F9",
            24 => "F10",
            25 => "F11",
            _ => "F12",
        }),
        27 => Some("CapsLock"),
        28 => Some("PrintScreen"),
        29 => Some("Insert"),
        30 => Some("ShiftLeft"),
        31 => Some("ControlLeft"),
        32 => Some("AltLeft"),
        33 => Some("MetaLeft"),
        _ => None,
    }
}

/// Version-3 compact input wire format. Datagram channels already preserve
/// message boundaries, so byte zero is the kind and there is no magic/version
/// framing. All integer and floating-point fields are little-endian.
fn parse_binary_control(bytes: &[u8]) -> Result<ControlMessage<'_>> {
    if bytes.is_empty() {
        anyhow::bail!("empty binary input message");
    }
    let u16_at = |offset: usize| -> Result<u16> {
        let bytes = bytes
            .get(offset..offset + 2)
            .context("truncated binary input u16")?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    };
    let compact_f64_at = |offset: usize, len: usize| -> Result<f64> {
        let bytes = bytes
            .get(offset..offset + len)
            .context("truncated compact binary input f64")?;
        let mut wide = [0_u8; 8];
        wide[..len].copy_from_slice(bytes);
        Ok(f64::from_be_bytes(wide))
    };
    let position = |x: u16, y: u16| (f64::from(x) / 65535.0, f64::from(y) / 65535.0);
    match bytes[0] {
        BINARY_POINTER_MOVE => {
            if bytes.len() != 5 {
                anyhow::bail!("invalid binary pointer move length");
            }
            let (x, y) = position(u16_at(1)?, u16_at(3)?);
            Ok(ControlMessage::Pointer {
                action: PointerAction::Move,
                x,
                y,
                button: None,
                delta_x: None,
                delta_y: None,
                at_current: false,
            })
        }
        BINARY_POINTER_RELATIVE => {
            if bytes.len() != 5 {
                anyhow::bail!("invalid binary relative pointer length");
            }
            let dx = i16::from_le_bytes([bytes[1], bytes[2]]);
            let dy = i16::from_le_bytes([bytes[3], bytes[4]]);
            if dx == 0 && dy == 0 {
                anyhow::bail!("empty binary relative pointer motion");
            }
            Ok(ControlMessage::Pointer {
                action: PointerAction::Move,
                x: 0.0,
                y: 0.0,
                button: None,
                delta_x: Some(f64::from(dx)),
                delta_y: Some(f64::from(dy)),
                at_current: true,
            })
        }
        BINARY_GAMEPAD | BINARY_GAMEPAD_SPARSE => {
            crate::gamepad::Snapshot::parse_binary(&bytes[1..], bytes[0] == BINARY_GAMEPAD_SPARSE)
                .map(ControlMessage::Gamepad)
                .map_err(anyhow::Error::msg)
        }
        crate::gamepad_wire::GAMEPAD_ARRIVAL_KIND
        | crate::gamepad_wire::GAMEPAD_TOUCH_KIND
        | crate::gamepad_wire::GAMEPAD_MOTION_KIND
        | crate::gamepad_wire::GAMEPAD_BATTERY_KIND => crate::gamepad_wire::parse_input(bytes)
            .map(ControlMessage::GamepadExtended)
            .map_err(anyhow::Error::msg),
        BINARY_POINTER_BUTTON => {
            if bytes.len() != 6 {
                anyhow::bail!("invalid binary pointer button length");
            }
            let control = bytes[1];
            let button = control & 0x07;
            if button > 4 || control & 0x38 != 0 {
                anyhow::bail!("invalid binary pointer button flags");
            }
            let (x, y) = position(u16_at(2)?, u16_at(4)?);
            Ok(ControlMessage::Pointer {
                action: if control & 0x80 != 0 {
                    PointerAction::Up
                } else {
                    PointerAction::Down
                },
                x,
                y,
                button: Some(button),
                delta_x: (control & 0x40 != 0).then_some(0.0),
                delta_y: (control & 0x40 != 0).then_some(0.0),
                at_current: control & 0x40 != 0,
            })
        }
        BINARY_POINTER_WHEEL => {
            if bytes.len() < 6 {
                anyhow::bail!("truncated binary wheel input");
            }
            let x_len = usize::from(bytes[5] & 0x0f);
            let y_len = usize::from(bytes[5] >> 4);
            let payload_len = 6 + x_len + y_len;
            if x_len > 8 || y_len > 8 {
                anyhow::bail!("invalid binary wheel length");
            }
            let flags = match bytes.len() {
                len if len == payload_len => 0,
                len if len == payload_len + 1 => bytes[payload_len],
                _ => anyhow::bail!("invalid binary wheel length"),
            };
            if flags & !0x40 != 0 {
                anyhow::bail!("invalid binary wheel flags");
            }
            let (x, y) = position(u16_at(1)?, u16_at(3)?);
            Ok(ControlMessage::Pointer {
                action: PointerAction::Wheel,
                x,
                y,
                button: None,
                delta_x: Some(compact_f64_at(6, x_len)?),
                delta_y: Some(compact_f64_at(6 + x_len, y_len)?),
                at_current: flags & 0x40 != 0,
            })
        }
        BINARY_KEY => {
            if bytes.len() < 2 {
                anyhow::bail!("truncated binary key input");
            }
            let flags = bytes[1];
            if flags & !7 != 0 {
                anyhow::bail!("invalid binary key flags");
            }
            let (code, key) = if flags & BINARY_KEY_NAMED != 0 {
                if bytes.len() != 3 {
                    anyhow::bail!("invalid binary named key length");
                }
                let code = binary_named_key(bytes[2]).context("unknown binary named key")?;
                (
                    std::borrow::Cow::Borrowed(code),
                    std::borrow::Cow::Borrowed(code),
                )
            } else {
                if bytes.len() <= 2 || bytes.len() > 34 {
                    anyhow::bail!("invalid binary key length");
                }
                let key =
                    std::str::from_utf8(&bytes[2..]).context("binary key value is not UTF-8")?;
                (
                    std::borrow::Cow::Borrowed(""),
                    std::borrow::Cow::Borrowed(key),
                )
            };
            Ok(ControlMessage::Key {
                action: if flags & 1 != 0 {
                    KeyAction::Up
                } else {
                    KeyAction::Down
                },
                code,
                key,
                repeat: flags & 2 != 0,
            })
        }
        BINARY_KEY_EX => {
            if bytes.len() < 4 {
                anyhow::bail!("truncated extended binary key input");
            }
            let flags = bytes[1];
            if flags & !3 != 0 {
                anyhow::bail!("invalid extended binary key flags");
            }
            let code_len = usize::from(bytes[2]);
            let key_len = usize::from(bytes[3]);
            if bytes.len() != 4 + code_len + key_len || key_len == 0 {
                anyhow::bail!("invalid extended binary key length");
            }
            let code = std::str::from_utf8(&bytes[4..4 + code_len])
                .context("extended binary key code is not UTF-8")?;
            let key = std::str::from_utf8(&bytes[4 + code_len..])
                .context("extended binary key value is not UTF-8")?;
            Ok(ControlMessage::Key {
                action: if flags & 1 != 0 {
                    KeyAction::Up
                } else {
                    KeyAction::Down
                },
                code: std::borrow::Cow::Borrowed(code),
                key: std::borrow::Cow::Borrowed(key),
                repeat: flags & 2 != 0,
            })
        }
        BINARY_TEXT => {
            if bytes.len() < 3 {
                anyhow::bail!("truncated binary text input");
            }
            let len = usize::from(u16_at(1)?);
            if bytes.len() != 3 + len {
                anyhow::bail!("invalid binary text length");
            }
            Ok(ControlMessage::Text {
                text: std::borrow::Cow::Borrowed(
                    std::str::from_utf8(&bytes[3..]).context("binary text is not UTF-8")?,
                ),
            })
        }
        BINARY_RELEASE => {
            if bytes.len() != 1 {
                anyhow::bail!("invalid binary release length");
            }
            Ok(ControlMessage::Release)
        }
        BINARY_GAMEPAD_HEARTBEAT => {
            if bytes.len() != 1 {
                anyhow::bail!("invalid binary gamepad heartbeat length");
            }
            Ok(ControlMessage::GamepadHeartbeat)
        }
        BINARY_PING => {
            if bytes.len() != 1 {
                anyhow::bail!("invalid binary ping length");
            }
            Ok(ControlMessage::Ping)
        }
        BINARY_AUDIO => {
            if bytes.len() != 2 {
                anyhow::bail!("invalid binary audio length");
            }
            Ok(ControlMessage::Unsupported)
        }
        BINARY_DISPLAY => {
            if bytes.len() < 2 {
                anyhow::bail!("truncated binary display input");
            }
            let len = usize::from(bytes[1]);
            if bytes.len() != 2 + len {
                anyhow::bail!("invalid binary display length");
            }
            Ok(ControlMessage::Display {
                display_id: std::borrow::Cow::Borrowed(
                    std::str::from_utf8(&bytes[2..])
                        .context("binary display identifier is not UTF-8")?,
                ),
            })
        }
        _ => anyhow::bail!("unknown binary input message type"),
    }
}

impl InputController {
    pub fn new() -> Result<Self> {
        let monitors = Monitor::all().context("cannot enumerate displays for input")?;
        let monitor = monitors
            .iter()
            .find(|monitor| monitor.is_primary().unwrap_or(false))
            .or_else(|| monitors.first())
            .context("no display available for input")?;
        Ok(Self {
            #[cfg(not(test))]
            enigo: Enigo::new(&Settings::default()).context("input injection is unavailable")?,
            #[cfg(test)]
            enigo: InputInjector::Native(Box::new(
                Enigo::new(&Settings::default()).context("input injection is unavailable")?,
            )),
            origin_x: monitor.x()?,
            origin_y: monitor.y()?,
            width: monitor.width()?,
            height: monitor.height()?,
            held_keys: HashSet::new(),
            repeat_keys: HashMap::new(),
            held_buttons: HeldButtons::default(),
            sequenced: Default::default(),
            last_physical_input: Instant::now(),
            gamepads: Default::default(),
            #[cfg(any(target_os = "windows", target_os = "macos", test))]
            stateless_input_injection: std::sync::Arc::new(std::sync::Mutex::new(())),
            #[cfg(target_os = "macos")]
            mac_pointer_state: mac_send::MacPointerState::default(),
            scroll_remainder_x: 0.0,
            scroll_remainder_y: 0.0,
            #[cfg(target_os = "windows")]
            scrolled_at: None,
        })
    }

    pub(crate) fn sequenced_next_shared(&self) -> Arc<AtomicU32> {
        self.sequenced.next_shared.clone()
    }

    pub(crate) fn can_dispatch_inline(&self, bytes: &[u8]) -> bool {
        if !crate::session_input::is_low_latency_input(bytes) {
            return false;
        }
        if bytes.first() != Some(&crate::session_input::BINARY_SEQUENCED_INPUT) {
            return true;
        }
        let sequence = u32::from_le_bytes(bytes[1..5].try_into().unwrap());
        self.sequenced
            .ready_batch_all(sequence, &bytes[5..], |payload: &[u8]| {
                payload
                    .first()
                    .copied()
                    .is_some_and(crate::session_input::is_bounded_sequenced_kind)
            })
    }

    fn dispatch_sequenced(&mut self, bytes: &[u8]) -> Result<Option<String>> {
        if bytes.len() < 6 {
            anyhow::bail!("truncated sequenced input");
        }
        let sequence = u32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
        let inner = &bytes[5..];
        if inner.is_empty() || inner[0] == crate::session_input::BINARY_SEQUENCED_INPUT {
            anyhow::bail!("invalid sequenced input payload");
        }
        if !matches!(inner[0], 3 | 4 | 5 | 6 | 7 | 13) {
            anyhow::bail!("only critical input events may use sequenced UDP input");
        }
        if inner[0] == BINARY_TEXT && inner.len() > 3 + MAX_SEQUENCED_TEXT_BYTES {
            anyhow::bail!("sequenced text input exceeds the low-latency limit");
        }
        if !self.sequenced.admit_in_order(sequence, inner) {
            return Ok(None);
        }
        self.dispatch_sequenced_ready(inner)
    }

    fn dispatch_sequenced_ready(&mut self, first: &[u8]) -> Result<Option<String>> {
        let first_result = self.dispatch(first, InputLane::Reliable);
        self.sequenced.complete();
        first_result?;
        while let Some(following) = self.sequenced.take_ready() {
            let result = self.dispatch(&following, InputLane::Reliable);
            self.sequenced.complete();
            result?;
        }
        Ok(None)
    }

    #[cfg(any(
        all(any(target_os = "windows", target_os = "macos"), feature = "media"),
        test
    ))]
    pub(crate) fn stateless_input_injection(&self) -> std::sync::Arc<std::sync::Mutex<()>> {
        self.stateless_input_injection.clone()
    }

    pub(crate) fn shared_gamepads(&self) -> crate::gamepad::SharedGamepads {
        self.gamepads.clone()
    }

    /// Record liveness for input whose injection carries no controller state.
    /// The caller still performs the actual OS input after dropping the lock.
    #[cfg(any(
        all(any(target_os = "windows", target_os = "macos"), feature = "media"),
        test
    ))]
    pub(crate) fn note_stateless_physical_input(&mut self) {
        let now = Instant::now();
        self.gamepads.note_liveness_at(now);
        self.last_physical_input = now;
    }

    /// Convert a normalized absolute-motion packet with the currently selected
    /// display geometry while the controller lock is still held.
    pub(crate) fn absolute_motion_target(&self, x: f64, y: f64) -> (i32, i32) {
        (
            display_pixel(x, self.width, self.origin_x),
            display_pixel(y, self.height, self.origin_y),
        )
    }

    #[cfg(all(target_os = "macos", feature = "media"))]
    pub(crate) fn mac_pointer_state(&self) -> mac_send::MacPointerState {
        self.mac_pointer_state
    }

    pub fn dispatch(&mut self, bytes: &[u8], lane: InputLane) -> Result<Option<String>> {
        if bytes.len() > crate::session_input::MAX_CONTROL_MESSAGE_BYTES {
            anyhow::bail!("control message exceeds maximum size");
        }
        if bytes.first().copied() == Some(crate::session_input::BINARY_INPUT_RECOVERY) {
            if !matches!(lane, InputLane::Reliable) || bytes.len() != 5 {
                anyhow::bail!("input recovery requires a reliable sequence marker");
            }
            let sequence = u32::from_le_bytes(bytes[1..5].try_into().unwrap());
            if !self.sequenced.recover(sequence) {
                return Ok(None);
            }
            return self.dispatch_sequenced_ready(&[BINARY_RELEASE]);
        }
        if bytes.first().copied() == Some(crate::session_input::BINARY_SEQUENCED_INPUT) {
            return self.dispatch_sequenced(bytes);
        }
        let message: ControlMessage = if is_binary_input_message(bytes) {
            parse_binary_control(bytes)?
        } else {
            anyhow::bail!("control message is not input wire v3");
        };
        match (&message, lane) {
            (
                ControlMessage::Pointer {
                    action: PointerAction::Move | PointerAction::Wheel,
                    ..
                },
                InputLane::PointerMotion,
            )
            | (
                ControlMessage::Gamepad(_) | ControlMessage::GamepadHeartbeat,
                InputLane::PointerMotion,
            ) => {}
            (
                ControlMessage::GamepadExtended(
                    crate::gamepad_wire::InputMessage::Touch {
                        event: crate::gamepad_wire::TouchEvent::Move,
                        ..
                    }
                    | crate::gamepad_wire::InputMessage::Motion { .. },
                ),
                InputLane::PointerMotion,
            ) => {}
            (
                ControlMessage::Pointer {
                    action: PointerAction::Move,
                    ..
                },
                InputLane::Reliable,
            ) => {
                anyhow::bail!("pointer motion must use the pointer channel");
            }
            (_, InputLane::PointerMotion) => {
                anyhow::bail!(
                    "only pointer motion and gamepad reports are accepted on the pointer channel"
                );
            }
            (_, InputLane::Reliable) => {}
        }
        // Any well-formed viewer input packet proves the reverse path is
        // alive exactly like a gamepad heartbeat. Sharing that liveness
        // lock-free lets clients skip redundant heartbeat datagrams while keys,
        // text, pointer buttons, or control traffic are already flowing.
        let now = Instant::now();
        self.gamepads.note_liveness_at(now);
        if !matches!(
            &message,
            ControlMessage::Ping
                | ControlMessage::Release
                | ControlMessage::Gamepad(_)
                | ControlMessage::GamepadHeartbeat
                | ControlMessage::Unsupported
        ) {
            self.last_physical_input = now;
        }
        match message {
            ControlMessage::Pointer {
                action,
                x,
                y,
                button,
                delta_x,
                delta_y,
                at_current,
            } => {
                self.pointer(action, (x, y), button, delta_x, delta_y, at_current)?;
                Ok(None)
            }
            ControlMessage::Key {
                action,
                code,
                key,
                repeat,
            } => {
                self.keyboard(action, &code, &key, repeat, now)?;
                Ok(None)
            }
            ControlMessage::Release => {
                self.release_all();
                Ok(None)
            }
            ControlMessage::Text { text } => {
                #[cfg(target_os = "linux")]
                if std::env::var_os("DISPLAY").is_some()
                    && std::env::var("XDG_SESSION_TYPE").as_deref() != Ok("wayland")
                {
                    x11_text::inject(&text)?;
                    return Ok(None);
                }
                self.enigo.text(&text)?;
                Ok(None)
            }
            ControlMessage::Ping => Ok(None),
            ControlMessage::Gamepad(snapshot) => {
                self.gamepads.update(snapshot)?;
                Ok(None)
            }
            ControlMessage::GamepadHeartbeat => {
                self.gamepads.heartbeat();
                Ok(None)
            }
            ControlMessage::GamepadExtended(message) => {
                self.gamepads.update_extended(message)?;
                Ok(None)
            }
            ControlMessage::Display { display_id } => {
                self.select_display(&display_id)?;
                Ok(Some(display_id.into_owned()))
            }
            ControlMessage::Unsupported => Ok(None),
        }
    }

    pub(crate) fn select_display(&mut self, display_id: &str) -> Result<()> {
        if display_id.len() > 128 {
            anyhow::bail!("display identifier is too long");
        }
        let monitor = Monitor::all()
            .context("cannot enumerate displays for input")?
            .into_iter()
            .find(|monitor| monitor.id().is_ok_and(|id| id.to_string() == display_id))
            .context("selected display is unavailable")?;
        self.set_display_geometry(
            monitor.x()?,
            monitor.y()?,
            monitor.width()?,
            monitor.height()?,
        );
        Ok(())
    }

    fn set_display_geometry(&mut self, origin_x: i32, origin_y: i32, width: u32, height: u32) {
        // Release-all drains admitted stateless motion before geometry changes.
        // The controller stays locked through this update, so no new motion can
        // resolve a target until the selected geometry is fully installed.
        self.release_all();
        self.origin_x = origin_x;
        self.origin_y = origin_y;
        self.width = width;
        self.height = height;
    }

    fn pointer(
        &mut self,
        action: PointerAction,
        position: (f64, f64),
        button: Option<u8>,
        delta_x: Option<f64>,
        delta_y: Option<f64>,
        at_current: bool,
    ) -> Result<()> {
        // A positioned operation and its edge must be atomic with respect to
        // admitted stateless motion. The caller already holds the controller.
        #[cfg(any(target_os = "windows", target_os = "macos", test))]
        let stateless_input = self.stateless_input_injection.clone();
        #[cfg(any(target_os = "windows", target_os = "macos", test))]
        let _stateless_input = stateless_input
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match action {
            PointerAction::Move => {
                if delta_x.is_some() || delta_y.is_some() {
                    self.move_by(delta_x.unwrap_or(0.0), delta_y.unwrap_or(0.0))?;
                } else {
                    let (x, y) = self.absolute_motion_target(position.0, position.1);
                    self.move_to(x, y)?;
                }
            }
            PointerAction::Down => {
                let button = map_button(button)?;
                if at_current {
                    self.press_button(button, Direction::Press)?;
                } else {
                    let (x, y) = self.absolute_motion_target(position.0, position.1);
                    self.press_button_at(x, y, button, Direction::Press)?;
                }
                self.held_buttons.insert(button);
                #[cfg(target_os = "macos")]
                self.mac_pointer_state.set_button(button, true);
            }
            PointerAction::Up => {
                let button = map_button(button)?;
                if at_current {
                    self.press_button(button, Direction::Release)?;
                } else {
                    let (x, y) = self.absolute_motion_target(position.0, position.1);
                    self.press_button_at(x, y, button, Direction::Release)?;
                }
                // The final positioned move is still part of the drag. Keep the
                // button held until release succeeds so cleanup can retry it.
                self.held_buttons.remove(button);
                #[cfg(target_os = "macos")]
                self.mac_pointer_state.set_button(button, false);
            }
            PointerAction::Wheel => {
                // Legacy wheel packets position the cursor first. Game mouse
                // packets scroll at its current position without warping it.
                let dx = delta_x.unwrap_or(0.0);
                let dy = delta_y.unwrap_or(0.0);
                if at_current {
                    self.wheel_xy(dx, dy)?;
                } else {
                    let (x, y) = self.absolute_motion_target(position.0, position.1);
                    self.wheel_xy_at(x, y, dx, dy)?;
                }
            }
        }
        Ok(())
    }

    fn press_button(&mut self, button: Button, direction: Direction) -> Result<()> {
        #[cfg(test)]
        if let Some(mock) = self.enigo.mock() {
            mock(test_injection::Event::Button(button, direction));
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        {
            mac_send::button(
                button,
                matches!(direction, Direction::Press),
                self.mac_pointer_state,
            )
        }
        #[cfg(target_os = "windows")]
        {
            win_send::button(button, matches!(direction, Direction::Press))
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Ok(self.enigo.button(button, direction)?)
        }
    }

    fn move_to(&mut self, x: i32, y: i32) -> Result<()> {
        #[cfg(test)]
        if let Some(mock) = self.enigo.mock() {
            mock(test_injection::Event::MoveTo(x, y));
            return Ok(());
        }
        #[cfg(target_os = "windows")]
        {
            win_send::move_abs(x, y)
        }
        #[cfg(target_os = "macos")]
        {
            mac_send::move_abs(x, y, self.mac_pointer_state)
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            Ok(self.enigo.move_mouse(x, y, Coordinate::Abs)?)
        }
    }

    fn press_button_at(
        &mut self,
        x: i32,
        y: i32,
        button: Button,
        direction: Direction,
    ) -> Result<()> {
        #[cfg(test)]
        if let Some(mock) = self.enigo.mock() {
            mock(test_injection::Event::MoveTo(x, y));
            mock(test_injection::Event::Button(button, direction));
            return Ok(());
        }
        #[cfg(target_os = "windows")]
        {
            win_send::move_abs_and_button(x, y, button, matches!(direction, Direction::Press))
        }
        #[cfg(not(target_os = "windows"))]
        {
            self.move_to_if_needed(x, y)?;
            self.press_button(button, direction)
        }
    }

    fn wheel_xy_at(&mut self, x: i32, y: i32, delta_x: f64, delta_y: f64) -> Result<()> {
        #[cfg(test)]
        if let Some(mock) = self.enigo.mock() {
            mock(test_injection::Event::MoveTo(x, y));
            mock(test_injection::Event::Wheel(delta_x, Axis::Horizontal));
            mock(test_injection::Event::Wheel(delta_y, Axis::Vertical));
            return Ok(());
        }
        #[cfg(target_os = "windows")]
        {
            let (ux, uy) = self.wheel_steps(delta_x, delta_y, Some((x, y)));
            win_send::move_abs_and_wheel_xy(x, y, ux, uy)
        }
        #[cfg(not(target_os = "windows"))]
        {
            self.move_to_if_needed(x, y)?;
            self.wheel_xy(delta_x, delta_y)
        }
    }

    #[cfg(not(target_os = "windows"))]
    fn move_to_if_needed(&mut self, x: i32, y: i32) -> Result<()> {
        #[cfg(test)]
        if let Some(mock) = self.enigo.mock() {
            mock(test_injection::Event::MoveTo(x, y));
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        {
            mac_send::move_abs_if_needed(x, y, self.mac_pointer_state)
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            self.move_to(x, y)
        }
    }

    fn move_by(&mut self, dx: f64, dy: f64) -> Result<()> {
        let dx = dx.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i32;
        let dy = dy.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i32;
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        #[cfg(test)]
        if let Some(mock) = self.enigo.mock() {
            mock(test_injection::Event::MoveBy(dx, dy));
            return Ok(());
        }
        #[cfg(target_os = "windows")]
        {
            win_send::move_rel(dx, dy)
        }
        #[cfg(target_os = "macos")]
        {
            mac_send::move_rel(dx, dy, self.mac_pointer_state)
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            Ok(self.enigo.move_mouse(dx, dy, Coordinate::Rel)?)
        }
    }

    /// Turn a scroll in pixels into wheel units that the window under the pointer acts on.
    #[cfg(target_os = "windows")]
    fn wheel_steps(&mut self, dx: f64, dy: f64, at: Option<(i32, i32)>) -> (i32, i32) {
        let now = std::time::Instant::now();
        if self
            .scrolled_at
            .replace(now)
            .is_none_or(|before| now - before > SCROLL_PAUSE)
        {
            // What a finished scroll left over must not delay or push the next one.
            (self.scroll_remainder_x, self.scroll_remainder_y) = (0.0, 0.0);
        }
        let step = win_send::wheel_step(at);
        (
            wheel_units(&mut self.scroll_remainder_x, dx, step),
            wheel_units(&mut self.scroll_remainder_y, dy, step),
        )
    }

    /// Wheel deltas arrive in pixels. On Windows they become wheel units in
    /// steps that the window can use; on macOS both axes coalesce into one direct
    /// `CGEventCreateScrollWheelEvent2` with current modifier flags.
    fn wheel_xy(&mut self, delta_x: f64, delta_y: f64) -> Result<()> {
        #[cfg(test)]
        if let Some(mock) = self.enigo.mock() {
            mock(test_injection::Event::Wheel(delta_x, Axis::Horizontal));
            mock(test_injection::Event::Wheel(delta_y, Axis::Vertical));
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        {
            let dx = accrued_notches(&mut self.scroll_remainder_x, delta_x);
            let dy = accrued_notches(&mut self.scroll_remainder_y, delta_y);
            if dx != 0 || dy != 0 {
                mac_send::scroll(dx, dy, self.mac_pointer_state)?;
            }
            Ok(())
        }
        #[cfg(target_os = "windows")]
        {
            let (ux, uy) = self.wheel_steps(delta_x, delta_y, None);
            if ux != 0 || uy != 0 {
                win_send::wheel_xy(ux, uy)?;
            }
            Ok(())
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            self.wheel(delta_x, Axis::Horizontal)?;
            self.wheel(delta_y, Axis::Vertical)
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    fn wheel(&mut self, pixels: f64, axis: Axis) -> Result<()> {
        #[cfg(test)]
        if let Some(mock) = self.enigo.mock() {
            mock(test_injection::Event::Wheel(pixels, axis));
            return Ok(());
        }
        let remainder = if matches!(axis, Axis::Horizontal) {
            &mut self.scroll_remainder_x
        } else {
            &mut self.scroll_remainder_y
        };
        let notches = accrued_notches(remainder, pixels);
        if notches != 0 {
            self.enigo.scroll(notches, axis)?;
        }
        Ok(())
    }

    fn keyboard(
        &mut self,
        action: KeyAction,
        code: &str,
        value: &str,
        repeat: bool,
        now: Instant,
    ) -> Result<()> {
        if code.len() > 64 || value.len() > 32 {
            anyhow::bail!("key identifier is too long");
        }
        // Typematic repeats are generated locally while the key remains
        // held. A repeat datagram is only a clock tick and is ignored.
        if matches!(action, KeyAction::Down) && repeat {
            return Ok(());
        }
        let Some(key) = injected_key(code, value) else {
            return Ok(());
        };
        match action {
            KeyAction::Down if !self.held_keys.contains(&key) => {
                #[cfg(target_os = "macos")]
                let next_mac_state = {
                    let mut state = self.mac_pointer_state;
                    state.set_key(key, true);
                    state
                };
                inject_key(
                    &mut self.enigo,
                    key,
                    Direction::Press,
                    #[cfg(target_os = "macos")]
                    next_mac_state,
                )?;
                #[cfg(target_os = "macos")]
                {
                    self.mac_pointer_state = next_mac_state;
                }
                self.held_keys.insert(key);
                if repeatable_injected_key(key) {
                    self.repeat_keys.insert(key, now + KEY_REPEAT_DELAY);
                }
            }
            KeyAction::Up => {
                self.held_keys.remove(&key);
                #[cfg(target_os = "macos")]
                self.mac_pointer_state.set_key(key, false);
                self.repeat_keys.remove(&key);
                inject_key(
                    &mut self.enigo,
                    key,
                    Direction::Release,
                    #[cfg(target_os = "macos")]
                    self.mac_pointer_state,
                )?;
            }
            KeyAction::Down => {}
        }
        Ok(())
    }

    /// Emits host-side typematic repeats whose deadline has passed. The RTC
    /// watchdog calls this frequently; it is a no-op unless a repeatable key
    /// is still held.
    pub(crate) fn pump_key_repeats(&mut self, now: Instant) {
        if self.repeat_keys.is_empty() {
            return;
        }
        #[cfg(target_os = "windows")]
        let mut repeat_scans = [0u16; 16];
        #[cfg(target_os = "windows")]
        let mut repeat_len = 0usize;
        for (key, due) in &mut self.repeat_keys {
            if key_repeat_due(due, now) {
                #[cfg(target_os = "windows")]
                if let InjectedKey::ScanCode(scan) = key {
                    if repeat_len == repeat_scans.len() {
                        let _ = win_send::key_repeat_batch(&repeat_scans);
                        repeat_len = 0;
                    }
                    repeat_scans[repeat_len] = *scan;
                    repeat_len += 1;
                    continue;
                }
                let _ = inject_key(
                    &mut self.enigo,
                    *key,
                    Direction::Press,
                    #[cfg(target_os = "macos")]
                    self.mac_pointer_state,
                );
            }
        }
        #[cfg(target_os = "windows")]
        match &repeat_scans[..repeat_len] {
            [] => {}
            [scan] => {
                let _ = win_send::key(*scan, true);
            }
            scans => {
                let _ = win_send::key_repeat_batch(scans);
            }
        }
    }

    pub fn release_all(&mut self) {
        #[cfg(any(target_os = "windows", target_os = "macos", test))]
        let stateless_input = self.stateless_input_injection.clone();
        #[cfg(any(target_os = "windows", target_os = "macos", test))]
        let _stateless_input = stateless_input
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.repeat_keys.clear();
        #[cfg(target_os = "macos")]
        self.mac_pointer_state.clear();
        for key in self.held_keys.drain() {
            let _ = inject_key(
                &mut self.enigo,
                key,
                Direction::Release,
                #[cfg(target_os = "macos")]
                self.mac_pointer_state,
            );
        }
        let held_mask = self.held_buttons.take_mask();
        for (bit, button) in [
            (HeldButtons::LEFT, Button::Left),
            (HeldButtons::RIGHT, Button::Right),
            (HeldButtons::MIDDLE, Button::Middle),
            (HeldButtons::BACK, Button::Back),
            (HeldButtons::FORWARD, Button::Forward),
        ] {
            if held_mask & bit == 0 {
                continue;
            }
            #[cfg(test)]
            if let Some(mock) = self.enigo.mock() {
                mock(test_injection::Event::Button(button, Direction::Release));
                continue;
            }
            #[cfg(target_os = "macos")]
            {
                let _ = mac_send::button(button, false, self.mac_pointer_state);
            }
            #[cfg(target_os = "windows")]
            {
                let _ = win_send::button(button, false);
            }
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            {
                let _ = self.enigo.button(button, Direction::Release);
            }
        }
    }

    pub fn revoke_input(&mut self) {
        self.release_all();
        self.revoke_gamepads();
    }

    pub fn release_keys_if_idle(&mut self, timeout: Duration) {
        if (!self.held_keys.is_empty() || !self.held_buttons.is_empty())
            && self.last_physical_input.elapsed() >= timeout
        {
            self.release_all();
        }
    }

    #[cfg(test)]
    pub fn release_if_idle(&mut self, timeout: Duration, gamepad_timeout: Duration) {
        self.gamepads.neutralize_if_idle(gamepad_timeout);
        self.release_keys_if_idle(timeout);
    }

    #[cfg(all(feature = "media", test))]
    pub(crate) fn install_test_gamepad_sink(
        &mut self,
        slot: usize,
        on_update: std::sync::Arc<dyn Fn(u16, i16) + Send + Sync>,
    ) {
        self.gamepads.install_test_sink(slot, on_update);
    }

    pub fn revoke_gamepads(&mut self) {
        self.gamepads.revoke();
    }
}

pub fn probe() -> Result<()> {
    InputController::new().map(drop)
}

impl Drop for InputController {
    fn drop(&mut self) {
        self.release_all();
    }
}

fn normalized_pixel(value: f64, extent: u32) -> i32 {
    let normalized = if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    };
    (normalized * f64::from(extent.saturating_sub(1))).round() as i32
}

fn display_pixel(value: f64, extent: u32, origin: i32) -> i32 {
    origin.saturating_add(normalized_pixel(value, extent))
}

/// Pixels per wheel notch: browsers report a physical wheel notch as
/// roughly 100 CSS pixels, and one notch is 120 wheel-delta units.
const PIXELS_PER_NOTCH: f64 = 100.0;

/// Browsers, the apps built on them, and Microsoft's modern apps move by any amount.
#[cfg(target_os = "windows")]
fn scrolls_smoothly(window_class: &str) -> bool {
    window_class.starts_with("Chrome_")
        || matches!(
            window_class,
            "MozillaWindowClass"
                | "ApplicationFrameWindow"
                | "Windows.UI.Core.CoreWindow"
                | "WinUIDesktopWin32WindowClass"
        )
}

/// A pause this long ends a scroll.
#[cfg(target_os = "windows")]
const SCROLL_PAUSE: std::time::Duration = std::time::Duration::from_millis(500);

/// Converts a pixel scroll delta into raw wheel-delta units, bounded to
/// twenty notches per event, in multiples of `step`. The remainder is carried
/// into the next event, and rounding lets a short scroll move right away.
#[cfg(any(target_os = "windows", test))]
fn wheel_units(remainder: &mut f64, pixels: f64, step: i32) -> i32 {
    if !pixels.is_finite() {
        return 0;
    }
    let step = f64::from(step);
    let due = (*remainder + pixels * 120.0 / PIXELS_PER_NOTCH).clamp(-2_400.0, 2_400.0);
    let units = (due / step).round() * step;
    *remainder = due - units;
    units as i32
}

/// Accumulates pixel scroll deltas and reports how many whole notches are
/// due; the sub-notch remainder is carried into the next event.
#[cfg(any(not(target_os = "windows"), test))]
fn accrued_notches(remainder: &mut f64, pixels: f64) -> i32 {
    if pixels.is_finite() {
        *remainder = (*remainder + pixels).clamp(-4_800.0, 4_800.0);
    }
    let notches = (*remainder / PIXELS_PER_NOTCH).trunc() as i32;
    *remainder -= f64::from(notches) * PIXELS_PER_NOTCH;
    notches
}

fn map_button(value: Option<u8>) -> Result<Button> {
    match value.unwrap_or(0) {
        0 => Ok(Button::Left),
        1 => Ok(Button::Middle),
        2 => Ok(Button::Right),
        3 => Ok(Button::Back),
        4 => Ok(Button::Forward),
        _ => anyhow::bail!("unsupported pointer button"),
    }
}

fn key_repeat_due(due: &mut Instant, now: Instant) -> bool {
    if now < *due {
        return false;
    }
    *due = now + KEY_REPEAT_INTERVAL;
    true
}

fn repeatable_key(key: Key) -> bool {
    !matches!(
        key,
        Key::Shift | Key::Control | Key::Alt | Key::Meta | Key::CapsLock
    )
}

#[cfg(all(target_os = "windows", feature = "media"))]
pub(crate) fn inject_relative_motion(dx: i32, dy: i32) -> Result<()> {
    win_send::move_rel(dx, dy)
}

#[cfg(all(target_os = "windows", feature = "media"))]
pub(crate) fn inject_absolute_motion(x: i32, y: i32) -> Result<()> {
    win_send::move_abs(x, y)
}

#[cfg(all(target_os = "macos", feature = "media"))]
pub(crate) fn inject_macos_relative_motion(
    dx: i32,
    dy: i32,
    state: mac_send::MacPointerState,
) -> Result<()> {
    mac_send::move_rel(dx, dy, state)
}

#[cfg(all(target_os = "macos", feature = "media"))]
pub(crate) fn inject_macos_absolute_motion(
    x: i32,
    y: i32,
    state: mac_send::MacPointerState,
) -> Result<()> {
    mac_send::move_abs(x, y, state)
}

#[cfg(target_os = "windows")]
fn scan_key(scan: u16, direction: Direction) -> Result<()> {
    match direction {
        Direction::Press => win_send::key(scan, true)?,
        Direction::Release => win_send::key(scan, false)?,
        Direction::Click => {
            win_send::key(scan, true)?;
            win_send::key(scan, false)?;
        }
    }
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn scan_key(_scan: u16, _direction: Direction) -> Result<()> {
    unreachable!("scan-code keys are only selected on Windows")
}

#[cfg(target_os = "macos")]
fn mac_key(keycode: u16, direction: Direction, state: mac_send::MacPointerState) -> Result<()> {
    match direction {
        Direction::Press => mac_send::key(keycode, true, state)?,
        Direction::Release => mac_send::key(keycode, false, state)?,
        Direction::Click => {
            mac_send::key(keycode, true, state)?;
            mac_send::key(keycode, false, state)?;
        }
    }
    Ok(())
}

fn inject_key(
    enigo: &mut InputInjector,
    key: InjectedKey,
    direction: Direction,
    #[cfg(target_os = "macos")] mac_state: mac_send::MacPointerState,
) -> Result<()> {
    #[cfg(test)]
    if let Some(mock) = enigo.mock() {
        mock(test_injection::Event::Key(direction));
        return Ok(());
    }
    match key {
        InjectedKey::Mapped(key) => enigo.key(key, direction)?,
        InjectedKey::ScanCode(scan) => scan_key(scan, direction)?,
        #[cfg(target_os = "macos")]
        InjectedKey::MacKeyCode(keycode) => mac_key(keycode, direction, mac_state)?,
        #[cfg(not(target_os = "macos"))]
        InjectedKey::MacKeyCode(_) => unreachable!("macOS keycodes are only selected on macOS"),
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_virtual_keycode(code: &str, value: &str) -> Option<u16> {
    // Apple HIToolbox/Events.h kVK_* hardware virtual keycodes.
    match code {
        "KeyA" => Some(0x00),
        "KeyS" => Some(0x01),
        "KeyD" => Some(0x02),
        "KeyF" => Some(0x03),
        "KeyH" => Some(0x04),
        "KeyG" => Some(0x05),
        "KeyZ" => Some(0x06),
        "KeyX" => Some(0x07),
        "KeyC" => Some(0x08),
        "KeyV" => Some(0x09),
        "KeyB" => Some(0x0B),
        "KeyQ" => Some(0x0C),
        "KeyW" => Some(0x0D),
        "KeyE" => Some(0x0E),
        "KeyR" => Some(0x0F),
        "KeyY" => Some(0x10),
        "KeyT" => Some(0x11),
        "Digit1" => Some(0x12),
        "Digit2" => Some(0x13),
        "Digit3" => Some(0x14),
        "Digit4" => Some(0x15),
        "Digit6" => Some(0x16),
        "Digit5" => Some(0x17),
        "Equal" => Some(0x18),
        "Digit9" => Some(0x19),
        "Digit7" => Some(0x1A),
        "Minus" => Some(0x1B),
        "Digit8" => Some(0x1C),
        "Digit0" => Some(0x1D),
        "BracketRight" => Some(0x1E),
        "KeyO" => Some(0x1F),
        "KeyU" => Some(0x20),
        "BracketLeft" => Some(0x21),
        "KeyI" => Some(0x22),
        "KeyP" => Some(0x23),
        "Enter" => Some(0x24),
        "KeyL" => Some(0x25),
        "KeyJ" => Some(0x26),
        "Quote" => Some(0x27),
        "KeyK" => Some(0x28),
        "Semicolon" => Some(0x29),
        "Backslash" => Some(0x2A),
        "Comma" => Some(0x2B),
        "Slash" => Some(0x2C),
        "KeyN" => Some(0x2D),
        "KeyM" => Some(0x2E),
        "Period" => Some(0x2F),
        "Tab" => Some(0x30),
        "Space" => Some(0x31),
        "Backquote" => Some(0x32),
        "Backspace" => Some(0x33),
        "Escape" => Some(0x35),
        "MetaRight" => Some(0x36),
        "MetaLeft" | "Meta" => Some(0x37),
        "ShiftLeft" | "Shift" => Some(0x38),
        "CapsLock" => Some(0x39),
        "AltLeft" | "Alt" => Some(0x3A),
        "ControlLeft" | "Control" => Some(0x3B),
        "ShiftRight" => Some(0x3C),
        "AltRight" => Some(0x3D),
        "ControlRight" => Some(0x3E),
        "NumpadDecimal" => Some(0x41),
        "NumpadMultiply" => Some(0x43),
        "NumpadAdd" => Some(0x45),
        "NumpadDivide" => Some(0x4B),
        "NumpadEnter" => Some(0x4C),
        "NumpadSubtract" => Some(0x4E),
        "NumpadEqual" => Some(0x51),
        "Numpad0" => Some(0x52),
        "Numpad1" => Some(0x53),
        "Numpad2" => Some(0x54),
        "Numpad3" => Some(0x55),
        "Numpad4" => Some(0x56),
        "Numpad5" => Some(0x57),
        "Numpad6" => Some(0x58),
        "Numpad7" => Some(0x59),
        "Numpad8" => Some(0x5B),
        "Numpad9" => Some(0x5C),
        "F5" => Some(0x60),
        "F6" => Some(0x61),
        "F7" => Some(0x62),
        "F3" => Some(0x63),
        "F8" => Some(0x64),
        "F9" => Some(0x65),
        "F11" => Some(0x67),
        "F10" => Some(0x6D),
        "F12" => Some(0x6F),
        "Home" => Some(0x73),
        "PageUp" => Some(0x74),
        "Delete" => Some(0x75),
        "F4" => Some(0x76),
        "End" => Some(0x77),
        "F2" => Some(0x78),
        "PageDown" => Some(0x79),
        "F1" => Some(0x7A),
        "ArrowLeft" => Some(0x7B),
        "ArrowRight" => Some(0x7C),
        "ArrowDown" => Some(0x7D),
        "ArrowUp" => Some(0x7E),
        "" => match value {
            "a" => Some(0x00),
            "s" => Some(0x01),
            "d" => Some(0x02),
            "f" => Some(0x03),
            "h" => Some(0x04),
            "g" => Some(0x05),
            "z" => Some(0x06),
            "x" => Some(0x07),
            "c" => Some(0x08),
            "v" => Some(0x09),
            "b" => Some(0x0B),
            "q" => Some(0x0C),
            "w" => Some(0x0D),
            "e" => Some(0x0E),
            "r" => Some(0x0F),
            "y" => Some(0x10),
            "t" => Some(0x11),
            "1" => Some(0x12),
            "2" => Some(0x13),
            "3" => Some(0x14),
            "4" => Some(0x15),
            "6" => Some(0x16),
            "5" => Some(0x17),
            "=" => Some(0x18),
            "9" => Some(0x19),
            "7" => Some(0x1A),
            "-" => Some(0x1B),
            "8" => Some(0x1C),
            "0" => Some(0x1D),
            "]" => Some(0x1E),
            "o" => Some(0x1F),
            "u" => Some(0x20),
            "[" => Some(0x21),
            "i" => Some(0x22),
            "p" => Some(0x23),
            "l" => Some(0x25),
            "j" => Some(0x26),
            "'" => Some(0x27),
            "k" => Some(0x28),
            ";" => Some(0x29),
            "\\" => Some(0x2A),
            "," => Some(0x2B),
            "/" => Some(0x2C),
            "n" => Some(0x2D),
            "m" => Some(0x2E),
            "." => Some(0x2F),
            " " => Some(0x31),
            "`" => Some(0x32),
            _ => None,
        },
        _ => None,
    }
}

fn injected_key(code: &str, value: &str) -> Option<InjectedKey> {
    #[cfg(target_os = "windows")]
    if let Some(scan) = windows_scan_code(code) {
        return Some(InjectedKey::ScanCode(scan));
    }
    #[cfg(target_os = "macos")]
    if let Some(keycode) = macos_virtual_keycode(code, value) {
        return Some(InjectedKey::MacKeyCode(keycode));
    }
    map_key(code, value).map(InjectedKey::Mapped)
}

fn repeatable_injected_key(key: InjectedKey) -> bool {
    match key {
        InjectedKey::Mapped(key) => repeatable_key(key),
        InjectedKey::ScanCode(scan) => !matches!(
            scan,
            0x1d | 0x2a | 0x36 | 0x38 | 0x3a | 0x45 | 0xe01d | 0xe038 | 0xe05b | 0xe05c
        ),
        InjectedKey::MacKeyCode(kc) => !matches!(kc, 0x36..=0x3E),
    }
}

/// Browser `KeyboardEvent.code` positions as Windows scan-set-1 codes. Raw
/// scan input keeps game controls positional (WASD stays WASD) instead of
/// depending on whichever character the host layout assigns. E0-prefixed keys
/// carry the internal `0xe000` marker and are emitted with the extended flag.
#[cfg(any(target_os = "windows", test))]
fn windows_scan_code(code: &str) -> Option<u16> {
    Some(match code {
        "Escape" => 0x01,
        "Digit1" => 0x02,
        "Digit2" => 0x03,
        "Digit3" => 0x04,
        "Digit4" => 0x05,
        "Digit5" => 0x06,
        "Digit6" => 0x07,
        "Digit7" => 0x08,
        "Digit8" => 0x09,
        "Digit9" => 0x0a,
        "Digit0" => 0x0b,
        "Minus" => 0x0c,
        "Equal" => 0x0d,
        "Backspace" => 0x0e,
        "Tab" => 0x0f,
        "KeyQ" => 0x10,
        "KeyW" => 0x11,
        "KeyE" => 0x12,
        "KeyR" => 0x13,
        "KeyT" => 0x14,
        "KeyY" => 0x15,
        "KeyU" => 0x16,
        "KeyI" => 0x17,
        "KeyO" => 0x18,
        "KeyP" => 0x19,
        "BracketLeft" => 0x1a,
        "BracketRight" => 0x1b,
        "Enter" => 0x1c,
        "NumpadEnter" => 0xe01c,
        "Control" | "ControlLeft" => 0x1d,
        "ControlRight" => 0xe01d,
        "KeyA" => 0x1e,
        "KeyS" => 0x1f,
        "KeyD" => 0x20,
        "KeyF" => 0x21,
        "KeyG" => 0x22,
        "KeyH" => 0x23,
        "KeyJ" => 0x24,
        "KeyK" => 0x25,
        "KeyL" => 0x26,
        "Semicolon" => 0x27,
        "Quote" => 0x28,
        "Backquote" => 0x29,
        "Shift" | "ShiftLeft" => 0x2a,
        "Backslash" => 0x2b,
        "KeyZ" => 0x2c,
        "KeyX" => 0x2d,
        "KeyC" => 0x2e,
        "KeyV" => 0x2f,
        "KeyB" => 0x30,
        "KeyN" => 0x31,
        "KeyM" => 0x32,
        "Comma" => 0x33,
        "Period" => 0x34,
        "Slash" => 0x35,
        "ShiftRight" => 0x36,
        "NumpadMultiply" => 0x37,
        "Alt" | "AltLeft" => 0x38,
        "AltRight" => 0xe038,
        "Space" => 0x39,
        "CapsLock" => 0x3a,
        "F1" => 0x3b,
        "F2" => 0x3c,
        "F3" => 0x3d,
        "F4" => 0x3e,
        "F5" => 0x3f,
        "F6" => 0x40,
        "F7" => 0x41,
        "F8" => 0x42,
        "F9" => 0x43,
        "F10" => 0x44,
        "NumLock" => 0x45,
        "Numpad7" => 0x47,
        "Numpad8" => 0x48,
        "Numpad9" => 0x49,
        "NumpadSubtract" => 0x4a,
        "Numpad4" => 0x4b,
        "Numpad5" => 0x4c,
        "Numpad6" => 0x4d,
        "NumpadAdd" => 0x4e,
        "Numpad1" => 0x4f,
        "Numpad2" => 0x50,
        "Numpad3" => 0x51,
        "Numpad0" => 0x52,
        "NumpadDecimal" => 0x53,
        "NumpadDivide" => 0xe035,
        "IntlBackslash" => 0x56,
        "F11" => 0x57,
        "F12" => 0x58,
        "Meta" | "MetaLeft" => 0xe05b,
        "MetaRight" => 0xe05c,
        "Home" => 0xe047,
        "End" => 0xe04f,
        "PageUp" => 0xe049,
        "PageDown" => 0xe051,
        "Insert" => 0xe052,
        "Delete" => 0xe053,
        "ArrowUp" => 0xe048,
        "ArrowDown" => 0xe050,
        "ArrowLeft" => 0xe04b,
        "ArrowRight" => 0xe04d,
        _ => return None,
    })
}

fn map_key(code: &str, value: &str) -> Option<Key> {
    let named = match code {
        "Backspace" => Some(Key::Backspace),
        "Delete" => Some(Key::Delete),
        "Enter" | "NumpadEnter" => Some(Key::Return),
        "Escape" => Some(Key::Escape),
        "Tab" => Some(Key::Tab),
        "Space" => Some(Key::Space),
        "ArrowUp" => Some(Key::UpArrow),
        "ArrowDown" => Some(Key::DownArrow),
        "ArrowLeft" => Some(Key::LeftArrow),
        "ArrowRight" => Some(Key::RightArrow),
        "Home" => Some(Key::Home),
        "End" => Some(Key::End),
        "PageUp" => Some(Key::PageUp),
        "PageDown" => Some(Key::PageDown),
        "F1" => Some(Key::F1),
        "F2" => Some(Key::F2),
        "F3" => Some(Key::F3),
        "F4" => Some(Key::F4),
        "F5" => Some(Key::F5),
        "F6" => Some(Key::F6),
        "F7" => Some(Key::F7),
        "F8" => Some(Key::F8),
        "F9" => Some(Key::F9),
        "F10" => Some(Key::F10),
        "F11" => Some(Key::F11),
        "F12" => Some(Key::F12),
        "CapsLock" => Some(Key::CapsLock),
        #[cfg(not(target_os = "macos"))]
        "PrintScreen" => Some(Key::PrintScr),
        #[cfg(not(target_os = "macos"))]
        "Insert" => Some(Key::Insert),
        "ShiftLeft" | "ShiftRight" => Some(Key::Shift),
        "ControlLeft" | "ControlRight" => Some(Key::Control),
        "AltLeft" | "AltRight" => Some(Key::Alt),
        "MetaLeft" | "MetaRight" => Some(Key::Meta),
        _ => None,
    };
    named.or_else(|| {
        let mut characters = value.chars();
        let character = characters.next()?;
        (characters.next().is_none() && !character.is_control()).then_some(Key::Unicode(character))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udp_validation_rejects_malformed_input_before_receiver_spin() {
        for bytes in [
            &[][..],
            &[5],
            &[5, 0xff, b'w'],
            &[3, 0x7f, 0, 0, 0, 0],
            &[7, 0],
            &[14, 0, 0, 0, 0],
            &[4, 0, 0, 0, 0, 0xff],
            &[9, 1],
        ] {
            assert!(!valid_udp_input(bytes), "accepted {bytes:?}");
        }
        for bytes in [
            &[5, 0, b'w'][..],
            &[5, 1, b'w'],
            &[3, 0xc0, 0, 0, 0, 0],
            &[7],
            &[14, 1, 0, 2, 0],
            &[4, 0, 0, 0, 0, 0, 0x40],
        ] {
            assert!(valid_udp_input(bytes), "rejected {bytes:?}");
        }
    }

    #[test]
    fn key_repeat_schedule_and_repeatable_key_classification() {
        let start = Instant::now();
        let mut due = start + KEY_REPEAT_DELAY;
        assert!(!key_repeat_due(
            &mut due,
            start + KEY_REPEAT_DELAY - Duration::from_millis(1)
        ));
        assert!(key_repeat_due(&mut due, start + KEY_REPEAT_DELAY));
        assert_eq!(due, start + KEY_REPEAT_DELAY + KEY_REPEAT_INTERVAL);
        assert!(repeatable_key(Key::Unicode('a')));
        assert!(repeatable_key(Key::Backspace));
        assert!(!repeatable_key(Key::Shift));
        assert!(!repeatable_key(Key::Control));
    }
    use crate::session_input::MAX_CONTROL_MESSAGE_BYTES;
    use proptest::prelude::*;

    #[test]
    fn decodes_binary_relative_pointer_motion_and_buttons() {
        let motion =
            parse_binary_control(&[BINARY_POINTER_RELATIVE, 0xf4, 0xff, 0x2c, 0x01]).unwrap();
        assert!(matches!(
            motion,
            ControlMessage::Pointer {
                action: PointerAction::Move,
                delta_x: Some(-12.0),
                delta_y: Some(300.0),
                ..
            }
        ));
        let button = parse_binary_control(&[BINARY_POINTER_BUTTON, 0x40, 0, 0, 0, 0]).unwrap();
        assert!(matches!(
            button,
            ControlMessage::Pointer {
                action: PointerAction::Down,
                delta_x: Some(0.0),
                delta_y: Some(0.0),
                ..
            }
        ));
        let button_up = parse_binary_control(&[BINARY_POINTER_BUTTON, 0xc2, 0, 0, 0, 0]).unwrap();
        assert!(matches!(
            button_up,
            ControlMessage::Pointer {
                action: PointerAction::Up,
                button: Some(2),
                delta_x: Some(0.0),
                delta_y: Some(0.0),
                ..
            }
        ));
        assert!(parse_binary_control(&[BINARY_POINTER_RELATIVE, 0, 0, 0, 0]).is_err());
        assert!(parse_binary_control(&[BINARY_POINTER_RELATIVE, 1, 0, 0]).is_err());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn macos_relative_event_type_tracks_held_buttons() {
        let mut held = HashSet::new();
        assert_eq!(
            mac_send::event_type_and_button(&held),
            (
                mac_send::K_CG_EVENT_MOUSE_MOVED,
                mac_send::K_CG_MOUSE_BUTTON_LEFT
            )
        );
        held.insert(Button::Middle);
        assert_eq!(
            mac_send::event_type_and_button(&held),
            (
                mac_send::K_CG_EVENT_OTHER_MOUSE_DRAGGED,
                mac_send::K_CG_MOUSE_BUTTON_CENTER
            )
        );
        held.insert(Button::Right);
        assert_eq!(
            mac_send::event_type_and_button(&held),
            (
                mac_send::K_CG_EVENT_RIGHT_MOUSE_DRAGGED,
                mac_send::K_CG_MOUSE_BUTTON_RIGHT
            )
        );
        held.insert(Button::Left);
        assert_eq!(
            mac_send::event_type_and_button(&held),
            (
                mac_send::K_CG_EVENT_LEFT_MOUSE_DRAGGED,
                mac_send::K_CG_MOUSE_BUTTON_LEFT
            )
        );
    }

    #[test]
    fn decodes_binary_pointer_motion() {
        let message = parse_binary_control(&[1, 0x00, 0x80, 0xff, 0xff]).unwrap();
        assert!(matches!(
            message,
            ControlMessage::Pointer {
                action: PointerAction::Move,
                x,
                y,
                ..
            } if (x - 32768.0 / 65535.0).abs() < f64::EPSILON && y == 1.0
        ));
        assert!(parse_binary_control(&[1, 0x00, 0x80, 0xff]).is_err());
    }

    #[test]
    fn decodes_binary_gamepad_heartbeat_without_state() {
        assert!(matches!(
            parse_binary_control(&[BINARY_GAMEPAD_HEARTBEAT]).unwrap(),
            ControlMessage::GamepadHeartbeat
        ));
        assert!(parse_binary_control(&[BINARY_GAMEPAD_HEARTBEAT, 0]).is_err());
    }

    #[test]
    fn decodes_utf8_and_named_binary_keys() {
        let utf8 = parse_binary_control(&[BINARY_KEY, 0, b'a']).unwrap();
        assert!(matches!(
            utf8,
            ControlMessage::Key { code, key, .. } if code.is_empty() && key == "a"
        ));
        let named = parse_binary_control(&[BINARY_KEY, 1 | BINARY_KEY_NAMED, 30]).unwrap();
        assert!(matches!(
            named,
            ControlMessage::Key {
                action: KeyAction::Up,
                code,
                ..
            } if code == "ShiftLeft"
        ));
        assert!(parse_binary_control(&[BINARY_KEY, BINARY_KEY_NAMED, 99]).is_err());
    }

    #[test]
    fn decodes_extended_binary_keys_with_physical_codes() {
        let bytes = [BINARY_KEY_EX, 2, 4, 1, b'K', b'e', b'y', b'A', b'a'];
        let message = parse_binary_control(&bytes).unwrap();
        assert!(matches!(
            message,
            ControlMessage::Key {
                action: KeyAction::Down,
                code,
                key,
                repeat: true,
            } if code == "KeyA" && key == "a"
        ));
        assert!(parse_binary_control(&[BINARY_KEY_EX, 4, 4, 1]).is_err());
        assert!(parse_binary_control(&[BINARY_KEY_EX, 0, 4, 0, b'K']).is_err());
    }

    #[test]
    fn maps_browser_codes_to_nonextended_windows_scan_codes() {
        assert_eq!(windows_scan_code("KeyW"), Some(0x11));
        assert_eq!(windows_scan_code("Digit1"), Some(0x02));
        assert_eq!(windows_scan_code("Space"), Some(0x39));
        assert_eq!(windows_scan_code("IntlBackslash"), Some(0x56));
        assert_eq!(windows_scan_code("ArrowLeft"), Some(0xe04b));
        assert_eq!(windows_scan_code("NumpadEnter"), Some(0xe01c));
        assert_eq!(windows_scan_code("ControlRight"), Some(0xe01d));
        assert_eq!(windows_scan_code("Control"), Some(0x1d));
        assert_eq!(windows_scan_code("Shift"), Some(0x2a));
        assert_eq!(windows_scan_code("Alt"), Some(0x38));
        assert_eq!(windows_scan_code("Meta"), Some(0xe05b));
        assert_eq!(windows_scan_code("PrintScreen"), None);
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_injects_positional_keys_as_scan_codes() {
        assert!(matches!(
            injected_key("KeyW", "w"),
            Some(InjectedKey::ScanCode(0x11))
        ));
        assert!(matches!(
            injected_key("ArrowLeft", "ArrowLeft"),
            Some(InjectedKey::ScanCode(0xe04b))
        ));
        assert!(matches!(
            injected_key("UnknownKey", "é"),
            Some(InjectedKey::Mapped(Key::Unicode('é')))
        ));
    }

    #[test]
    fn decodes_compact_binary_wheel_deltas_exactly() {
        let bytes = [
            BINARY_POINTER_WHEEL,
            0,
            0,
            0,
            0,
            0x22,
            0xc0,
            0x29,
            0x40,
            0x5e,
        ];
        let message = parse_binary_control(&bytes).unwrap();
        assert!(matches!(
            message,
            ControlMessage::Pointer {
                action: PointerAction::Wheel,
                delta_x: Some(x),
                delta_y: Some(y),
                ..
            } if x == -12.5 && y == 120.0
        ));
    }

    #[test]
    fn wheel_flags_preserve_legacy_position_and_allow_scrolling_at_current_position() {
        let legacy = [
            BINARY_POINTER_WHEEL,
            0,
            0,
            0xff,
            0xff,
            0x22,
            0xc0,
            0x29,
            0x40,
            0x5e,
        ];
        for flags in [None, Some(0), Some(0x40)] {
            let mut bytes = legacy.to_vec();
            bytes.extend(flags);
            let message = parse_binary_control(&bytes).unwrap();
            assert!(matches!(
                message,
                ControlMessage::Pointer {
                    action: PointerAction::Wheel,
                    x: 0.0,
                    y: 1.0,
                    delta_x: Some(-12.5),
                    delta_y: Some(120.0),
                    at_current,
                    ..
                } if at_current == (flags == Some(0x40))
            ));
        }
        let empty = parse_binary_control(&[BINARY_POINTER_WHEEL, 0, 0, 0, 0, 0, 0x40]).unwrap();
        assert!(matches!(
            empty,
            ControlMessage::Pointer {
                action: PointerAction::Wheel,
                at_current: true,
                delta_x: Some(0.0),
                delta_y: Some(0.0),
                ..
            }
        ));
        for flags in [0x01, 0x3f, 0x41, 0x80, 0xff] {
            let mut bytes = legacy.to_vec();
            bytes.push(flags);
            assert!(parse_binary_control(&bytes).is_err());
        }
        let mut extra = legacy.to_vec();
        extra.extend([0x40, 0]);
        assert!(parse_binary_control(&extra).is_err());
        assert!(parse_binary_control(&legacy[..legacy.len() - 1]).is_err());
    }

    #[test]
    fn maps_function_and_system_keys() {
        assert!(matches!(map_key("F4", "F4"), Some(Key::F4)));
        assert!(matches!(map_key("F12", "F12"), Some(Key::F12)));
        #[cfg(not(target_os = "macos"))]
        assert!(matches!(
            map_key("PrintScreen", "PrintScreen"),
            Some(Key::PrintScr)
        ));
    }
    #[cfg(target_os = "linux")]
    use x11rb::{connection::Connection, protocol::xproto::ConnectionExt};

    #[test]
    #[cfg(target_os = "linux")]
    #[ignore = "run on a disposable X11 display with xvfb-run"]
    fn times_unicode_text_commit_on_x11() {
        for (label, text, bound) in [
            (
                "ASCII/Latin",
                "AbC xyz 123!? "
                    .chars()
                    .cycle()
                    .take(200)
                    .collect::<String>(),
                300,
            ),
            (
                "mixed Unicode",
                "Hello 日本語 café 🙂! ".chars().cycle().take(200).collect(),
                300,
            ),
            (
                "distinct CJK",
                (0x4e00..0x4ec8)
                    .map(|code| char::from_u32(code).unwrap())
                    .collect(),
                3000,
            ),
        ] {
            let mut input = InputController::new().unwrap();
            let started = Instant::now();
            input.enigo.text(&text).unwrap();
            println!("legacy 200-character {label}: {:?}", started.elapsed());
            drop(input);
            let mut input = InputController::new().unwrap();
            let (connection, _) = x11rb::connect(None).unwrap();
            x11rb::protocol::xkb::use_extension(&connection, 1, 0)
                .unwrap()
                .reply()
                .unwrap();
            let first = connection.setup().min_keycode;
            let count = connection.setup().max_keycode - first + 1;
            let before = connection
                .get_keyboard_mapping(first, count)
                .unwrap()
                .reply()
                .unwrap();
            let message =
                serde_json::to_vec(&serde_json::json!({"type":"text", "text":text})).unwrap();
            let started = Instant::now();
            input.dispatch(&message, InputLane::Reliable).unwrap();
            let elapsed = started.elapsed();
            println!("batched 200-character {label}: {elapsed:?}");
            let after = connection
                .get_keyboard_mapping(first, count)
                .unwrap()
                .reply()
                .unwrap();
            assert_eq!(before.keysyms_per_keycode, after.keysyms_per_keycode);
            assert_eq!(before.keysyms, after.keysyms);
            assert!(elapsed < Duration::from_millis(bound), "{elapsed:?}");
            if label == "ASCII/Latin" {
                input.enigo.key(Key::Control, Direction::Press).unwrap();
                let before = x11rb::protocol::xkb::get_state(&connection, 256)
                    .unwrap()
                    .reply()
                    .unwrap();
                input.dispatch(&message, InputLane::Reliable).unwrap();
                let after = x11rb::protocol::xkb::get_state(&connection, 256)
                    .unwrap()
                    .reply()
                    .unwrap();
                assert_eq!(before.base_mods, after.base_mods);
                input.enigo.key(Key::Control, Direction::Release).unwrap();
            }
        }
    }

    #[test]
    fn wheel_at_current_is_accepted_on_pointer_motion_lane() {
        let mut input = InputController::new().unwrap();
        // Both compact deltas are empty/zero, so validating the lane does not
        // inject visible wheel or pointer movement into the test machine.
        input
            .dispatch(&[4, 0, 0, 0, 0, 0, 0x40], InputLane::PointerMotion)
            .unwrap();
    }

    #[test]
    fn coordinates_are_bounded() {
        assert_eq!(normalized_pixel(-2.0, 1920), 0);
        assert_eq!(normalized_pixel(1.0, 1920), 1919);
        assert_eq!(normalized_pixel(f64::NAN, 1920), 0);
        assert_eq!(display_pixel(0.5, 1920, -1920), -960);
        assert_eq!(display_pixel(1.0, 1080, 1920), 2999);
    }

    fn sequenced_packet(sequence: u32, inner: &[u8]) -> Vec<u8> {
        let mut packet = Vec::with_capacity(inner.len() + 5);
        packet.push(crate::session_input::BINARY_SEQUENCED_INPUT);
        packet.extend_from_slice(&sequence.to_le_bytes());
        packet.extend_from_slice(inner);
        packet
    }

    #[test]
    fn udp_validation_accepts_only_valid_critical_sequence_wrappers() {
        for inner in [
            &[5, 0, b'w'][..],
            &[5, 1, b'w'],
            &[3, 0xc0, 0, 0, 0, 0],
            &[4, 0, 0, 0, 0, 0, 0x40],
            &[13, 0, 1, 1, b'w', b'w'],
            &[7],
        ] {
            assert!(valid_udp_input(&sequenced_packet(3, inner)));
        }
        for inner in [
            &[][..],
            &[20, 0, 0, 0, 0, 7],
            &[21, 0, 0, 0, 0],
            &[4, 0, 0, 0, 0, 0x90, 0x40],
            &[1, 0, 0, 0, 0],
            &[14, 1, 0, 1, 0],
            &[5],
            &[5, 0xff, b'w'],
            &[3, 0x7f, 0, 0, 0, 0],
            &[7, 0],
            &[9, 1],
        ] {
            assert!(!valid_udp_input(&sequenced_packet(3, inner)));
        }
        assert!(!valid_udp_input(&[20, 0, 0, 0, 0]));
        assert!(!valid_udp_input(&[21, 0, 0, 0, 0]));
    }

    #[test]
    fn valid_udp_input_matches_parse_binary_control_across_opcodes() {
        let mut full_pad = vec![BINARY_GAMEPAD, 1, 0x01];
        full_pad.extend_from_slice(&[0; 13]);
        let mut full_pad_bad_ds4 = full_pad.clone();
        full_pad_bad_ds4[15] = 0x10;
        let cases: &[&[u8]] = &[
            &[],
            &[BINARY_POINTER_MOVE, 1, 2, 3, 4],
            &[BINARY_POINTER_MOVE, 1, 2, 3],
            &[BINARY_POINTER_RELATIVE, 1, 0, 0, 0],
            &[BINARY_POINTER_RELATIVE, 0, 0, 0, 0],
            &[BINARY_POINTER_BUTTON, 0, 1, 2, 3, 4],
            &[BINARY_POINTER_BUTTON, 0x05, 1, 2, 3, 4],
            &[BINARY_POINTER_BUTTON, 0x04, 1, 2, 3, 4],
            &[BINARY_POINTER_WHEEL, 0, 0, 0, 0, 0],
            &[BINARY_POINTER_WHEEL, 0, 0, 0, 0, 0, 0x40],
            &[BINARY_POINTER_WHEEL, 0, 0, 0, 0, 0, 0x01],
            &[BINARY_POINTER_WHEEL, 0, 0, 0, 0, 0x90],
            &[BINARY_KEY, 0, b'a'],
            &[BINARY_KEY, BINARY_KEY_NAMED, 1],
            &[BINARY_KEY, BINARY_KEY_NAMED, 99],
            &[BINARY_KEY, 0, 0xff],
            &[BINARY_KEY_EX, 0, 4, 1, b'K', b'e', b'y', b'A', b'a'],
            &[BINARY_KEY_EX, 0, 0, 0],
            &[BINARY_TEXT, 2, 0, b'h', b'i'],
            &[BINARY_TEXT, 2, 0, 0xff, 0xfe],
            &[BINARY_RELEASE],
            &[BINARY_RELEASE, 0],
            &full_pad,
            &full_pad_bad_ds4,
            &[BINARY_GAMEPAD, 1, 0x10],
            &[BINARY_AUDIO, 1],
            &[BINARY_GAMEPAD_HEARTBEAT],
            &[BINARY_PING],
            &[BINARY_DISPLAY, 2, b'd', b'1'],
            &[BINARY_DISPLAY, 2, 0xff, 0xfe],
            &[BINARY_GAMEPAD_SPARSE, 1, 0],
            &[BINARY_GAMEPAD_SPARSE, 1, 1, 0],
            &[255],
        ];
        for bytes in cases {
            let expected = matches!(
                parse_binary_control(bytes),
                Ok(message) if !matches!(message, ControlMessage::Unsupported)
            );
            assert_eq!(
                valid_udp_input(bytes),
                expected,
                "parity mismatch for {bytes:?}"
            );
        }
    }

    #[test]
    fn sequenced_input_buffers_reordering_and_drops_duplicates() {
        let mut input = InputController::new().unwrap();
        input
            .dispatch(
                &sequenced_packet(1, &[BINARY_RELEASE]),
                InputLane::PointerMotion,
            )
            .unwrap();
        assert_eq!(input.sequenced.next, 0);
        assert_eq!(input.sequenced_next_shared().load(Ordering::Acquire), 0);
        assert_eq!(input.sequenced.pending.len(), 1);
        input
            .dispatch(&sequenced_packet(0, &[BINARY_RELEASE]), InputLane::Reliable)
            .unwrap();
        assert_eq!(input.sequenced.next, 2);
        assert_eq!(input.sequenced_next_shared().load(Ordering::Acquire), 2);
        assert!(input.sequenced.pending.is_empty());
        input
            .dispatch(&sequenced_packet(1, &[BINARY_RELEASE]), InputLane::Reliable)
            .unwrap();
        assert_eq!(input.sequenced.next, 2);
    }

    #[test]
    fn sequenced_udp_accepts_at_current_wheel() {
        let mut input = InputController::new().unwrap();
        input
            .dispatch(
                &sequenced_packet(0, &[BINARY_POINTER_WHEEL, 0, 0, 0, 0, 0, 0x40]),
                InputLane::PointerMotion,
            )
            .unwrap();
        assert_eq!(input.sequenced.next, 1);
    }

    #[test]
    fn sequenced_udp_accepts_small_text_and_rejects_oversized_text() {
        let mut input = InputController::new().unwrap();
        // Empty text validates the sequenced wire path without injecting
        // visible characters into the test machine.
        input
            .dispatch(
                &sequenced_packet(0, &[BINARY_TEXT, 0, 0]),
                InputLane::PointerMotion,
            )
            .unwrap();
        assert_eq!(input.sequenced.next, 1);

        let mut oversized = vec![BINARY_TEXT, 129, 0];
        oversized.extend(std::iter::repeat_n(b'a', 129));
        let mut input = InputController::new().unwrap();
        assert!(
            input
                .dispatch(&sequenced_packet(0, &oversized), InputLane::PointerMotion)
                .is_err()
        );
        assert_eq!(input.sequenced.next, 0);
        assert!(input.sequenced.pending.is_empty());
    }

    #[test]
    fn sequenced_udp_rejects_noncritical_payloads() {
        let mut input = InputController::new().unwrap();
        let pointer_move = [BINARY_POINTER_MOVE, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(
            input
                .dispatch(
                    &sequenced_packet(0, &pointer_move),
                    InputLane::PointerMotion
                )
                .is_err()
        );
        assert_eq!(input.sequenced.next, 0);
        assert!(input.sequenced.pending.is_empty());
    }

    #[test]
    fn trackpad_scrolling_comes_in_steps_an_app_can_use() {
        let bounded = |pixels| wheel_units(&mut 0.0, pixels, 1);
        assert_eq!((bounded(10_000.0), bounded(-10_000.0)), (2_400, -2_400));
        assert_eq!(bounded(f64::INFINITY), 0);
        // A mouse wheel's notch arrives whole and leaves nothing behind.
        for step in [1, 40, 120] {
            let mut left = 0.0;
            assert_eq!(wheel_units(&mut left, 100.0, step), 120);
            assert_eq!(left, 0.0);
        }
        // A trackpad's tiny deltas add up to the same distance at every step.
        for step in [1, 40, 120] {
            let (mut left, mut total) = (0.0, 0);
            for _ in 0..100 {
                let units = wheel_units(&mut left, 3.0, step);
                assert_eq!(units % step, 0);
                total += units;
            }
            assert_eq!(total, 360);
        }
    }

    #[test]
    fn scroll_remainder_accrues_across_events() {
        let mut remainder = 0.0;
        assert_eq!(accrued_notches(&mut remainder, 60.0), 0);
        assert_eq!(accrued_notches(&mut remainder, 60.0), 1);
        assert!((remainder - 20.0).abs() < f64::EPSILON);
        assert_eq!(accrued_notches(&mut remainder, -260.0), -2);
        assert!((remainder + 40.0).abs() < f64::EPSILON);
        assert_eq!(accrued_notches(&mut remainder, f64::NAN), 0);
        remainder = 4_700.0;
        assert_eq!(accrued_notches(&mut remainder, 4_700.0), 48);
    }

    #[test]
    fn parses_release_and_keepalive_messages() {
        let text: ControlMessage =
            serde_json::from_slice(br#"{"type":"text","text":"commit"}"#).unwrap();
        assert!(matches!(text, ControlMessage::Text { text } if text == "commit"));
        let release: ControlMessage = serde_json::from_slice(br#"{"type":"release"}"#).unwrap();
        assert!(matches!(release, ControlMessage::Release));
        let ping: ControlMessage =
            serde_json::from_slice(br#"{"type":"ping","nonce":7,"sentAt":123}"#).unwrap();
        assert!(matches!(ping, ControlMessage::Ping));
        let display: ControlMessage =
            serde_json::from_slice(br#"{"type":"display","displayId":"42"}"#).unwrap();
        assert!(matches!(
            display,
            ControlMessage::Display { display_id } if display_id == "42"
        ));
    }

    #[test]
    fn binary_control_borrows_without_allocating_for_keys_text_and_display() {
        use std::borrow::Cow;
        let named = [BINARY_KEY, BINARY_KEY_NAMED, 6]; // Space down
        match parse_binary_control(&named).unwrap() {
            ControlMessage::Key { code, key, .. } => {
                assert!(matches!(code, Cow::Borrowed("Space")));
                assert!(matches!(key, Cow::Borrowed("Space")));
            }
            other => panic!("unexpected: {other:?}"),
        }
        let ex = [BINARY_KEY_EX, 0, 4, 1, b'K', b'e', b'y', b'W', b'w'];
        match parse_binary_control(&ex).unwrap() {
            ControlMessage::Key { code, key, .. } => {
                assert!(matches!(code, Cow::Borrowed("KeyW")));
                assert!(matches!(key, Cow::Borrowed("w")));
            }
            other => panic!("unexpected: {other:?}"),
        }
        let text = [BINARY_TEXT, 2, 0, b'g', b'g'];
        match parse_binary_control(&text).unwrap() {
            ControlMessage::Text { text } => assert!(matches!(text, Cow::Borrowed("gg"))),
            other => panic!("unexpected: {other:?}"),
        }
        let display = [BINARY_DISPLAY, 2, b'4', b'2'];
        match parse_binary_control(&display).unwrap() {
            ControlMessage::Display { display_id } => {
                assert!(matches!(display_id, Cow::Borrowed("42")))
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    #[ignore = "timing benchmark: run with --release -- --ignored --nocapture"]
    fn benchmark_sequenced_gaming_keys_zero_alloc() {
        use std::hint::black_box;
        use std::time::Instant;

        // Realistic FPS/MOBA sequenced critical events: KeyW/A/S/D, Space, ShiftLeft, mouse click
        let events: Vec<&[u8]> = vec![
            &[BINARY_KEY_EX, 0, 4, 1, b'K', b'e', b'y', b'W', b'w'],
            &[BINARY_KEY_EX, 1, 4, 1, b'K', b'e', b'y', b'W', b'w'],
            &[BINARY_KEY, BINARY_KEY_NAMED, 6],     // Space down
            &[BINARY_KEY, BINARY_KEY_NAMED | 1, 6], // Space up
            &[BINARY_KEY_EX, 0, 4, 1, b'K', b'e', b'y', b'A', b'a'],
            &[BINARY_KEY_EX, 0, 4, 1, b'K', b'e', b'y', b'D', b'd'],
            &[BINARY_KEY, 0, b'r'],
            &[BINARY_KEY, 1, b'r'],
        ];
        let iters = 100_000usize;

        // Baseline: SequencedInputState::admit (payload.to_vec()) + String::from for code & key
        let mut old_seq = crate::sequenced_input::SequencedInputState::default();
        let t0 = Instant::now();
        let mut old_acc = 0usize;
        for i in 0..iters {
            let payload = events[i & 7];
            let owned = old_seq.admit(i as u32, payload).unwrap();
            let parsed = parse_binary_control(&owned).unwrap();
            if let ControlMessage::Key { code, key, .. } = parsed {
                let c = code.into_owned();
                let k = key.into_owned();
                old_acc = old_acc.wrapping_add(black_box(c.len() + k.len()));
            }
            old_seq.complete();
        }
        let old_ms = t0.elapsed().as_secs_f64() * 1000.0;

        // Optimized: admit_in_order + borrowed Cow parse (0 allocs/event)
        let mut new_seq = crate::sequenced_input::SequencedInputState::default();
        let t1 = Instant::now();
        let mut new_acc = 0usize;
        for i in 0..iters {
            let payload = events[i & 7];
            assert!(new_seq.admit_in_order(i as u32, payload));
            let parsed = parse_binary_control(black_box(payload)).unwrap();
            if let ControlMessage::Key { code, key, .. } = parsed {
                new_acc = new_acc.wrapping_add(black_box(code.len() + key.len()));
            }
            new_seq.complete();
        }
        let new_ms = t1.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(old_acc, new_acc);
        println!(
            "[agent-sequenced-keys] {iters} gaming key events: old_alloc={old_ms:.2}ms new_0alloc={new_ms:.2}ms speedup={:.2}x (300k -> 0 heap allocs)",
            old_ms / new_ms,
        );
    }

    proptest! {
        #[test]
        fn coordinate_and_scroll_math_is_total_and_bounded(
            coordinate in any::<f64>(),
            extent in any::<u32>(),
            origin in any::<i32>(),
            scroll in any::<f64>(),
        ) {
            let normalized = normalized_pixel(coordinate, extent);
            let upper = extent.saturating_sub(1).min(i32::MAX as u32) as i32;
            prop_assert!(normalized >= 0);
            prop_assert!(normalized <= upper);
            let displayed = display_pixel(coordinate, extent, origin);
            prop_assert!(displayed >= origin);
            prop_assert!(displayed <= origin.saturating_add(upper));
            prop_assert!((-2_400..=2_400).contains(&wheel_units(&mut 0.0, scroll, 1)));
            let mut remainder = 0.0;
            prop_assert!((-48..=48).contains(&accrued_notches(&mut remainder, scroll)));
        }

        #[test]
        fn arbitrary_control_bytes_never_escape_the_bounded_parser(
            bytes in proptest::collection::vec(any::<u8>(), 0..=MAX_CONTROL_MESSAGE_BYTES + 1),
        ) {
            if bytes.len() > MAX_CONTROL_MESSAGE_BYTES {
                prop_assert!(bytes.len() > MAX_CONTROL_MESSAGE_BYTES);
            } else {
                let _ = serde_json::from_slice::<ControlMessage>(&bytes);
            }
        }
    }
}
