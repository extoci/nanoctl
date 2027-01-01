use super::{
    Viewer,
    art::{self, Card, Frame, ease},
};
use std::{
    ptr::null_mut,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    UI::{HiDpi::*, WindowsAndMessaging::*},
};

/// When the card is fully open.
const OPEN: f32 = 0.91;

pub(super) struct Toast {
    card: Card,
    os: String,
    start: Instant,
    deadline: f32,
    leaving: Option<f32>,
    ended: bool,
    /// Changes the card that is already up instead of rising as a new one.
    swaps: bool,
    hover: bool,
    pressed: bool,
    tint: f32,
    last: f32,
    fallback_period: Duration,
    still: bool,
    old_width: f32,
    reduced: bool,
}

impl Toast {
    pub fn ended(v: &Viewer, shown: Option<&Self>) -> Self {
        let mut toast = Self::new(v, true);
        toast.swaps = shown.is_some_and(|t| t.leaving.is_none() && (t.reduced || t.last >= OPEN));
        if toast.swaps {
            toast.deadline = 2.2;
        }
        toast
    }

    pub fn new(v: &Viewer, ended: bool) -> Self {
        let mut motion = 1i32;
        unsafe {
            SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&raw mut motion).cast(), 0);
        }
        Self {
            card: Card::new(&v.name, v.control, ended),
            os: v.os.clone(),
            start: Instant::now(),
            deadline: if ended { 3.1 } else { 4.57 },
            leaving: None,
            ended,
            swaps: false,
            hover: false,
            pressed: false,
            tint: 0.,
            last: 0.,
            fallback_period: primary_period(),
            still: false,
            old_width: Card::new(&v.name, v.control, false).width,
            reduced: motion == 0,
        }
    }

    pub fn swaps(&self) -> bool {
        self.swaps
    }

    pub fn moving(&self) -> bool {
        !self.reduced
            && (!self.still
                || self.leaving.is_some()
                || self.tint != if self.hover { 1. } else { 0. })
    }

    // This is the tray thread. Only wait here when the compositor clock fails.
    // WM_TIMER rounds short delays up to at least 10 ms, even on a 240 Hz display.
    pub fn wait_for_frame(&self) {
        if unsafe { windows::Win32::Graphics::Dwm::DwmFlush() }.is_err() {
            let since_paint = self
                .start
                .elapsed()
                .saturating_sub(Duration::from_secs_f32(self.last));
            std::thread::sleep(self.fallback_period.saturating_sub(since_paint));
        }
    }

    pub fn click(&mut self, down: bool) -> bool {
        let clicked = self.pressed && self.hover && !down;
        self.pressed = down && self.hover;
        self.still = false;
        clicked
    }

    pub fn show(&mut self, hwnd: HWND) -> bool {
        let t = self.start.elapsed().as_secs_f32();
        let dt = (t - self.last).min(0.05);
        self.last = t;
        if t >= self.deadline {
            self.leaving.get_or_insert(t);
        }
        let out = self.leaving.map(|at| t - at);
        if out.is_some_and(|s| self.reduced || s >= 0.52) {
            return false;
        }
        if !self.swaps && !self.reduced && t < 0.2 {
            return true;
        }
        let enter = if self.reduced || self.swaps { 1. } else { t };
        let css = |v| ease(v, [0.25, 0.1, 0.25, 1.]);
        let icon = |v| ease(v, [0.3, 1.5, 0.5, 1.]);
        let (open, opacity, logo, glow, text, shift, offset) = if let Some(s) = out {
            (
                1. - ease(s / 0.24, [0.6, 0., 0.2, 1.]),
                1. - css((s - 0.08) / 0.16),
                1. - icon((s - 0.14) / 0.26),
                css((s - 0.14) / 0.2),
                1. - css(s / 0.1),
                14. * css(s / 0.16),
                ease((s - 0.24) / 0.28, [0.6, 0., 0.9, 0.5]),
            )
        } else {
            (
                ease((enter - 0.57) / 0.34, [0.3, 1.12, 0.35, 1.]),
                css((enter - 0.57) / 0.2),
                icon((enter - 0.45) / 0.26),
                1. - css((enter - 0.45) / 0.2),
                css((enter - 0.63) / 0.2),
                14. * (1. - ease((enter - 0.63) / 0.28, [0.2, 0.7, 0.2, 1.])),
                1. - ease((enter - 0.2) / 0.36, [0.2, 1.1, 0.3, 1.]),
            )
        };
        let mut width = 60. + (self.card.width - 60.) * open;
        if self.swaps && !self.reduced && t < 0.34 {
            width = self.old_width
                + (self.card.width - self.old_width) * ease(t / 0.34, [0.3, 1.12, 0.35, 1.]);
        }
        unsafe {
            let mut work = RECT::default();
            if SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut work).cast(), 0) == 0 {
                return false;
            }
            let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.;
            let mut pt = POINT::default();
            GetCursorPos(&mut pt);
            let x = (work.right - pt.x) as f32 / scale - 16.;
            let y = (work.bottom - pt.y) as f32 / scale - 16.;
            let inside = out.is_none()
                && enter >= 0.83
                && (0.0..width).contains(&x)
                && (0.0..60.).contains(&y);
            if inside && !self.ended {
                self.deadline = f32::INFINITY;
            } else if self.deadline.is_infinite() {
                self.deadline = t + 2.;
            }
            let was_hovered = self.hover;
            self.hover = inside
                && !self.ended
                && (12.0..12. + art::BUTTON).contains(&x)
                && (13.0..47.).contains(&y);
            if inside {
                SetCursor(LoadCursorW(
                    null_mut(),
                    if self.hover { IDC_HAND } else { IDC_ARROW },
                ));
            }
            let target = if self.hover { 1. } else { 0. };
            if self.still && out.is_none() && self.tint == target {
                return true;
            }
            // The idle poll interval predates this hover. Start at the current tint.
            if self.reduced {
                self.tint = target;
            } else if self.hover == was_hovered {
                self.tint += (target - self.tint).clamp(-dt / 0.15, dt / 0.15);
            }
            self.still = enter >= OPEN && (!self.swaps || t >= 0.34);
            let frame = Frame {
                width,
                opacity,
                icon: logo,
                glow,
                text,
                shift,
                hover: self.tint,
                pressed: self.pressed && self.hover,
            };
            let pix = art::paint(&self.card, &self.os, &frame, scale);
            let pos = POINT {
                x: work.right - pix.width() as i32,
                y: work.bottom + ((130. * offset - 92.) * scale).round() as i32,
            };
            present(hwnd, pix, pos)
        }
    }
}

// The toast uses the primary work area. Query its current mode once per toast.
fn primary_period() -> Duration {
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: null selects the primary display and mode owns the output buffer.
    let ok = unsafe { EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut mode) };
    let hz = if ok != 0 && mode.dmDisplayFrequency >= 24 {
        mode.dmDisplayFrequency
    } else {
        60
    };
    Duration::from_secs_f64(1. / f64::from(hz))
}

// UpdateLayeredWindow expects a top-down premultiplied BGRA DIB.
unsafe fn present(hwnd: HWND, mut pix: tiny_skia::Pixmap, pos: POINT) -> bool {
    unsafe {
        let size = SIZE {
            cx: pix.width() as i32,
            cy: pix.height() as i32,
        };
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.cx,
                biHeight: -size.cy,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return false;
        }
        let mut bits = null_mut();
        let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bitmap.is_null() {
            DeleteDC(dc);
            return false;
        }
        for pixel in pix.data_mut().chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        std::ptr::copy_nonoverlapping(pix.data().as_ptr(), bits.cast(), pix.data().len());
        let old = SelectObject(dc, bitmap);
        let blend = BLENDFUNCTION {
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
            ..Default::default()
        };
        let ok = UpdateLayeredWindow(
            hwnd,
            null_mut(),
            &pos,
            &size,
            dc,
            &POINT::default(),
            0,
            &blend,
            ULW_ALPHA,
        );
        SelectObject(dc, old);
        DeleteObject(bitmap);
        DeleteDC(dc);
        if ok != 0 {
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        ok != 0
    }
}
