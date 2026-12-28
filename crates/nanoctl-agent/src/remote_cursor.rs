//! DXGI can deliver the hardware pointer separately from desktop pixels.
//! Only desktop viewers that request this channel receive cursor updates.
use base64::Engine;
use serde_json::{Value, json};
use std::ptr::null_mut;
use windows_sys::Win32::{Graphics::Gdi::*, UI::WindowsAndMessaging::*};

#[derive(Default)]
pub struct Cursor {
    last: Option<(i32, i32, u32, u32, usize)>,
    shape: usize,
}

impl Cursor {
    pub fn sample(&mut self, stats: &crate::media::PipelineStats) -> Option<Value> {
        let (left, top, w, h) = (*stats.cursor_area.lock().ok()?)?;
        let mut info = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetCursorInfo(&mut info) } == 0 {
            return None;
        }
        let x = info.ptScreenPos.x - left;
        let y = info.ptScreenPos.y - top;
        let visible =
            info.flags == CURSOR_SHOWING && x >= 0 && y >= 0 && (x as u32) < w && (y as u32) < h;
        let next = if visible {
            (x, y, w, h, info.hCursor as usize)
        } else {
            (0, 0, 0, 0, 0)
        };
        if self.last == Some(next) {
            return None;
        }
        let mut msg = json!({"type":"cursor","position":visible.then(||[x as f32/w as f32,y as f32/h as f32])});
        if visible && self.shape != next.4 {
            msg["image"] = image(info.hCursor)?;
            self.shape = next.4;
        }
        self.last = Some(next);
        Some(msg)
    }
}

// Render against black and white to recover transparency for both legacy masks
// and alpha cursors. Send a new bitmap only when the cursor handle changes.
fn image(icon: HCURSOR) -> Option<Value> {
    unsafe {
        let mut meta = ICONINFO::default();
        if GetIconInfo(icon, &mut meta) == 0 {
            return None;
        }
        let mut bitmap = BITMAP::default();
        let mono = meta.hbmColor.is_null();
        let source = if mono { meta.hbmMask } else { meta.hbmColor };
        let read = GetObjectW(source, size_of::<BITMAP>() as i32, (&raw mut bitmap).cast());
        DeleteObject(meta.hbmMask);
        if !mono {
            DeleteObject(meta.hbmColor);
        }
        let w = bitmap.bmWidth;
        let h = bitmap.bmHeight / if mono { 2 } else { 1 };
        if read == 0 || !(1..=128).contains(&w) || !(1..=128).contains(&h) {
            return None;
        }
        let dib = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h * 2,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return None;
        }
        let mut bits = null_mut();
        let surface = CreateDIBSection(dc, &dib, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if surface.is_null() {
            DeleteDC(dc);
            return None;
        }
        let old = SelectObject(dc, surface);
        let len = (w * h * 4) as usize;
        std::ptr::write_bytes(bits.cast::<u8>(), 0, len);
        std::ptr::write_bytes(bits.cast::<u8>().add(len), 255, len);
        let ok = DrawIconEx(dc, 0, 0, icon, w, h, 0, null_mut(), DI_NORMAL) != 0
            && DrawIconEx(dc, 0, h, icon, w, h, 0, null_mut(), DI_NORMAL) != 0;
        GdiFlush();
        let (black, white) =
            std::slice::from_raw_parts_mut(bits.cast::<u8>(), len * 2).split_at_mut(len);
        for (b, a) in black.chunks_exact_mut(4).zip(white.chunks_exact(4)) {
            b[3] = 255 - a[0].saturating_sub(b[0]);
            b.swap(0, 2);
            let alpha = u32::from(b[3]).max(1);
            for c in &mut b[..3] {
                *c = (u32::from(*c) * 255 / alpha).min(255) as u8;
            }
        }
        let bytes = base64::engine::general_purpose::STANDARD.encode(black);
        SelectObject(dc, old);
        DeleteObject(surface);
        DeleteDC(dc);
        ok.then(|| json!({"width":w,"height":h,"hot":[meta.xHotspot,meta.yHotspot],"rgba":bytes}))
    }
}
