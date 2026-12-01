//! OS-level pointer lock and raw relative mouse delta capture for 3D/FPS games.
//!
//! - macOS: dissociates the cursor with `CGAssociateMouseAndMouseCursorPosition(0)`,
//!   hides the cursor with `CGDisplayHideCursor`, and drains hardware deltas via
//!   `CGGetLastMouseDelta`.
//! - Windows: confines the cursor to the active window with `ClipCursor`, hides it,
//!   and re-centers it on each poll to extract unbounded relative deltas.
//! - `Drop` always unlocks so the OS cursor is never left trapped on exit or panic.

pub struct PointerLock {
    active: bool,
    #[cfg(target_os = "windows")]
    center: Option<(i32, i32)>,
}

impl Default for PointerLock {
    fn default() -> Self {
        Self::new()
    }
}

impl PointerLock {
    pub fn new() -> Self {
        Self {
            active: false,
            #[cfg(target_os = "windows")]
            center: None,
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn lock(&mut self) {
        if self.active {
            return;
        }
        #[cfg(target_os = "macos")]
        {
            macos::drain_raw_delta();
            macos::set_locked(true);
            self.active = true;
        }
        #[cfg(target_os = "windows")]
        {
            if let Some(center) = windows::lock_foreground() {
                self.center = Some(center);
                self.active = true;
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            self.active = true;
        }
    }

    pub fn unlock(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        #[cfg(target_os = "macos")]
        {
            macos::set_locked(false);
            macos::drain_raw_delta();
        }
        #[cfg(target_os = "windows")]
        {
            windows::unlock_foreground();
            self.center = None;
        }
    }

    pub fn drain_deltas(&mut self) -> Vec<(i16, i16)> {
        if !self.active {
            return Vec::new();
        }
        #[cfg(target_os = "macos")]
        {
            let (dx, dy) = macos::drain_raw_delta();
            split_i16_deltas(dx, dy)
        }
        #[cfg(target_os = "windows")]
        {
            let Some(center) = self.center else {
                return Vec::new();
            };
            let (dx, dy) = windows::drain_centered_delta(center);
            split_i16_deltas(dx, dy)
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Vec::new()
        }
    }
}

impl Drop for PointerLock {
    fn drop(&mut self) {
        self.unlock();
    }
}

pub fn split_i16_deltas(mut dx: i32, mut dy: i32) -> Vec<(i16, i16)> {
    let mut out = Vec::new();
    while dx != 0 || dy != 0 {
        let sx = dx.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let sy = dy.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        dx -= i32::from(sx);
        dy -= i32::from(sy);
        out.push((sx, sy));
    }
    out
}

pub fn is_toggle_hotkey(key: &str, control: bool, alt: bool, shift: bool) -> bool {
    control && alt && shift && key.eq_ignore_ascii_case("m")
}

#[cfg(target_os = "macos")]
mod macos {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGAssociateMouseAndMouseCursorPosition(connected: u32) -> i32;
        fn CGMainDisplayID() -> u32;
        fn CGDisplayHideCursor(display: u32) -> i32;
        fn CGDisplayShowCursor(display: u32) -> i32;
        fn CGGetLastMouseDelta(delta_x: *mut i32, delta_y: *mut i32);
    }

    pub fn set_locked(locked: bool) {
        unsafe {
            let display = CGMainDisplayID();
            if locked {
                let _ = CGAssociateMouseAndMouseCursorPosition(0);
                let _ = CGDisplayHideCursor(display);
            } else {
                let _ = CGAssociateMouseAndMouseCursorPosition(1);
                let _ = CGDisplayShowCursor(display);
            }
        }
    }

    pub fn drain_raw_delta() -> (i32, i32) {
        let mut dx = 0i32;
        let mut dy = 0i32;
        unsafe {
            CGGetLastMouseDelta(&mut dx, &mut dy);
        }
        (dx, dy)
    }
}

#[cfg(target_os = "windows")]
mod windows {
    use std::ffi::c_void;

    #[repr(C)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetForegroundWindow() -> *mut c_void;
        fn GetWindowRect(hwnd: *mut c_void, rect: *mut Rect) -> i32;
        fn ClipCursor(rect: *const Rect) -> i32;
        fn GetCursorPos(point: *mut Point) -> i32;
        fn SetCursorPos(x: i32, y: i32) -> i32;
        fn ShowCursor(show: i32) -> i32;
    }

    pub fn lock_foreground() -> Option<(i32, i32)> {
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.is_null() {
                return None;
            }
            let mut rect = Rect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetWindowRect(hwnd, &mut rect) == 0 {
                return None;
            }
            let cx = rect.left + (rect.right - rect.left) / 2;
            let cy = rect.top + (rect.bottom - rect.top) / 2;
            let _ = ClipCursor(&rect);
            let _ = SetCursorPos(cx, cy);
            while ShowCursor(0) >= 0 {}
            Some((cx, cy))
        }
    }

    pub fn unlock_foreground() {
        unsafe {
            let _ = ClipCursor(std::ptr::null());
            while ShowCursor(1) < 0 {}
        }
    }

    pub fn drain_centered_delta((cx, cy): (i32, i32)) -> (i32, i32) {
        let mut pt = Point { x: cx, y: cy };
        unsafe {
            if GetCursorPos(&mut pt) == 0 {
                return (0, 0);
            }
            let dx = pt.x - cx;
            let dy = pt.y - cy;
            if dx != 0 || dy != 0 {
                let _ = SetCursorPos(cx, cy);
            }
            (dx, dy)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_i16_deltas_handles_zero_small_and_overflow() {
        assert!(split_i16_deltas(0, 0).is_empty());
        assert_eq!(split_i16_deltas(12, -7), vec![(12, -7)]);
        assert_eq!(
            split_i16_deltas(40_000, -40_000),
            vec![(i16::MAX, i16::MIN), (7_233, -7_232)]
        );
    }

    #[test]
    fn toggle_hotkey_matches_ctrl_alt_shift_m() {
        assert!(is_toggle_hotkey("m", true, true, true));
        assert!(is_toggle_hotkey("M", true, true, true));
        assert!(!is_toggle_hotkey("m", true, true, false));
        assert!(!is_toggle_hotkey("m", true, false, true));
        assert!(!is_toggle_hotkey("m", false, true, true));
        assert!(!is_toggle_hotkey("n", true, true, true));
    }
}
