//! Lightweight RGBA image buffers, captured frames, and display enumeration.
//!
//! On macOS, displays are enumerated directly through CoreGraphics. On Windows,
//! displays are enumerated and fallback-captured directly through Win32 GDI so
//! neither target pulls in `xcap` (and its `image`/codec/WinRT trees).
//! On Linux, `Monitor` wraps `xcap::Monitor`.

use std::ops::Deref;

use anyhow::Result;

#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(dead_code)]
pub struct Rgba<T>(pub [T; 4]);

impl<T> std::ops::Index<usize> for Rgba<T> {
    type Output = T;
    fn index(&self, index: usize) -> &Self::Output {
        &self.0[index]
    }
}

impl<T> std::ops::IndexMut<usize> for Rgba<T> {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        &mut self.0[index]
    }
}

#[derive(Clone, Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub raw: Vec<u8>,
}

impl Frame {
    pub fn new(width: u32, height: u32, raw: Vec<u8>) -> Self {
        Self { width, height, raw }
    }
}

#[cfg(target_os = "linux")]
impl From<xcap::Frame> for Frame {
    fn from(frame: xcap::Frame) -> Self {
        Self {
            width: frame.width,
            height: frame.height,
            raw: frame.raw,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ImageBuffer<C> {
    width: u32,
    height: u32,
    raw: C,
}

pub type RgbaImage = ImageBuffer<Vec<u8>>;
pub type RgbaFrame<'a> = ImageBuffer<&'a [u8]>;

impl<C: Deref<Target = [u8]>> ImageBuffer<C> {
    pub fn from_raw(width: u32, height: u32, raw: C) -> Option<Self> {
        let expected = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        (raw.len() == expected).then_some(Self { width, height, raw })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn as_raw(&self) -> &[u8] {
        &self.raw
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.raw.len()
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub fn get_pixel(&self, x: u32, y: u32) -> &Rgba<u8> {
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        let chunk: &[u8; 4] = self.raw[idx..idx + 4].try_into().expect("pixel in bounds");
        // SAFETY: `Rgba<u8>` is `#[repr(transparent)]` over `[u8; 4]`.
        unsafe { &*std::ptr::from_ref(chunk).cast::<Rgba<u8>>() }
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub fn pixels(&self) -> impl Iterator<Item = Rgba<u8>> + '_ {
        self.raw
            .chunks_exact(4)
            .map(|chunk| Rgba([chunk[0], chunk[1], chunk[2], chunk[3]]))
    }
}

impl RgbaImage {
    #[cfg(test)]
    #[allow(dead_code)]
    pub fn new(width: u32, height: u32) -> Self {
        let len = (width as usize) * (height as usize) * 4;
        Self {
            width,
            height,
            raw: vec![0; len],
        }
    }

    #[allow(dead_code)]
    pub fn into_raw(self) -> Vec<u8> {
        self.raw
    }

    #[allow(dead_code)]
    pub fn from_pixel(width: u32, height: u32, pixel: Rgba<u8>) -> Self {
        let count = (width as usize) * (height as usize);
        let mut raw = Vec::with_capacity(count * 4);
        for _ in 0..count {
            raw.extend_from_slice(&pixel.0);
        }
        Self { width, height, raw }
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub fn from_fn<F: FnMut(u32, u32) -> Rgba<u8>>(width: u32, height: u32, mut f: F) -> Self {
        let mut raw = Vec::with_capacity((width as usize) * (height as usize) * 4);
        for y in 0..height {
            for x in 0..width {
                raw.extend_from_slice(&f(x, y).0);
            }
        }
        Self { width, height, raw }
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub fn get_pixel_mut(&mut self, x: u32, y: u32) -> &mut Rgba<u8> {
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        let chunk: &mut [u8; 4] = (&mut self.raw[idx..idx + 4])
            .try_into()
            .expect("pixel in bounds");
        // SAFETY: `Rgba<u8>` is `#[repr(transparent)]` over `[u8; 4]`.
        unsafe { &mut *std::ptr::from_mut(chunk).cast::<Rgba<u8>>() }
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub fn put_pixel(&mut self, x: u32, y: u32, pixel: Rgba<u8>) {
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        self.raw[idx..idx + 4].copy_from_slice(&pixel.0);
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub fn pixels_mut(&mut self) -> impl Iterator<Item = &mut Rgba<u8>> {
        let (chunks, _) = self.raw.as_chunks_mut::<4>();
        // SAFETY: `Rgba<u8>` is `#[repr(transparent)]` over `[u8; 4]`.
        chunks
            .iter_mut()
            .map(|chunk| unsafe { &mut *std::ptr::from_mut(chunk).cast::<Rgba<u8>>() })
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub fn enumerate_pixels_mut(&mut self) -> impl Iterator<Item = (u32, u32, &mut Rgba<u8>)> {
        let width = self.width;
        self.pixels_mut().enumerate().map(move |(i, px)| {
            let x = (i as u32) % width;
            let y = (i as u32) / width;
            (x, y, px)
        })
    }
}

/// Bilinear RGBA8 resizer used on non-Windows platforms when downscaling frames.
#[cfg(not(target_os = "windows"))]
pub fn resize_bilinear(source: &RgbaFrame<'_>, target_width: u32, target_height: u32) -> RgbaImage {
    let sw = source.width() as usize;
    let sh = source.height() as usize;
    let tw = target_width as usize;
    let th = target_height as usize;
    let src = source.as_raw();
    let mut out = vec![0u8; tw * th * 4];
    if sw == 0 || sh == 0 || tw == 0 || th == 0 {
        return RgbaImage {
            width: target_width,
            height: target_height,
            raw: out,
        };
    }

    let x_scale = sw as f32 / tw as f32;
    let y_scale = sh as f32 / th as f32;
    let x_samples: Vec<(usize, usize, f32)> = (0..tw)
        .map(|tx| {
            let sx = ((tx as f32 + 0.5) * x_scale - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            (x0, x1, sx - x0 as f32)
        })
        .collect();

    for ty in 0..th {
        let sy = ((ty as f32 + 0.5) * y_scale - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let fy = sy - y0 as f32;
        let row0 = y0 * sw * 4;
        let row1 = y1 * sw * 4;
        let dst_row = ty * tw * 4;
        for (tx, &(x0, x1, fx)) in x_samples.iter().enumerate() {
            let i00 = row0 + x0 * 4;
            let i10 = row0 + x1 * 4;
            let i01 = row1 + x0 * 4;
            let i11 = row1 + x1 * 4;
            let w00 = (1.0 - fx) * (1.0 - fy);
            let w10 = fx * (1.0 - fy);
            let w01 = (1.0 - fx) * fy;
            let w11 = fx * fy;
            let dst = dst_row + tx * 4;
            for c in 0..4 {
                let v = src[i00 + c] as f32 * w00
                    + src[i10 + c] as f32 * w10
                    + src[i01 + c] as f32 * w01
                    + src[i11 + c] as f32 * w11;
                out[dst + c] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    RgbaImage {
        width: target_width,
        height: target_height,
        raw: out,
    }
}

#[cfg(target_os = "macos")]
#[derive(Clone, Debug)]
pub struct Monitor {
    id: u32,
    name: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale_factor: f32,
    frequency: f32,
    primary: bool,
}

#[cfg(target_os = "macos")]
impl Monitor {
    pub fn all() -> Result<Vec<Self>> {
        use objc2_core_graphics::{
            CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGError,
            CGGetActiveDisplayList, CGMainDisplayID,
        };

        let main_id = CGMainDisplayID();

        let mut count: u32 = 0;
        let err = unsafe { CGGetActiveDisplayList(0, std::ptr::null_mut(), &mut count) };
        if err != CGError::Success {
            anyhow::bail!("CGGetActiveDisplayList failed ({})", err.0);
        }
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut ids = vec![0 as CGDirectDisplayID; count as usize];
        let err = unsafe { CGGetActiveDisplayList(count, ids.as_mut_ptr(), &mut count) };
        if err != CGError::Success {
            anyhow::bail!("CGGetActiveDisplayList failed ({})", err.0);
        }
        ids.truncate(count as usize);

        let mut monitors = Vec::with_capacity(ids.len());
        for (index, id) in ids.into_iter().enumerate() {
            let bounds = CGDisplayBounds(id);
            let width = bounds.size.width.max(0.0).round() as u32;
            let height = bounds.size.height.max(0.0).round() as u32;
            let mode = CGDisplayCopyDisplayMode(id);
            let (scale_factor, frequency) = match mode.as_deref() {
                Some(mode) => {
                    let pixel_w = CGDisplayMode::pixel_width(Some(mode)) as f64;
                    let scale = if bounds.size.width > 0.0 && pixel_w > 0.0 {
                        (pixel_w / bounds.size.width) as f32
                    } else {
                        1.0
                    };
                    let refresh = CGDisplayMode::refresh_rate(Some(mode)) as f32;
                    (scale, if refresh > 0.0 { refresh } else { 60.0 })
                }
                None => (1.0, 60.0),
            };
            let primary = id == main_id;
            let name = if primary {
                "Primary Display".to_owned()
            } else {
                format!("Display {}", index + 1)
            };
            monitors.push(Self {
                id,
                name,
                x: bounds.origin.x.round() as i32,
                y: bounds.origin.y.round() as i32,
                width,
                height,
                scale_factor,
                frequency,
                primary,
            });
        }
        Ok(monitors)
    }

    pub fn id(&self) -> Result<u32> {
        Ok(self.id)
    }

    pub fn name(&self) -> Result<String> {
        Ok(self.name.clone())
    }

    pub fn friendly_name(&self) -> Result<String> {
        Ok(self.name.clone())
    }

    pub fn x(&self) -> Result<i32> {
        Ok(self.x)
    }

    pub fn y(&self) -> Result<i32> {
        Ok(self.y)
    }

    pub fn width(&self) -> Result<u32> {
        Ok(self.width)
    }

    pub fn height(&self) -> Result<u32> {
        Ok(self.height)
    }

    pub fn scale_factor(&self) -> Result<f32> {
        Ok(self.scale_factor)
    }

    pub fn frequency(&self) -> Result<f32> {
        Ok(self.frequency)
    }

    pub fn is_primary(&self) -> Result<bool> {
        Ok(self.primary)
    }
}

#[cfg(target_os = "windows")]
#[derive(Clone, Debug)]
pub struct Monitor {
    id: u32,
    name: String,
    friendly_name: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale_factor: f32,
    frequency: f32,
    primary: bool,
}

#[cfg(target_os = "windows")]
fn utf16_z_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

#[cfg(target_os = "windows")]
impl Monitor {
    pub fn all() -> Result<Vec<Self>> {
        use std::mem::size_of;
        use windows::Win32::Foundation::{LPARAM, RECT, TRUE};
        use windows::Win32::Graphics::Gdi::{
            CreateDCW, DESKTOPHORZRES, DEVMODEW, DISPLAY_DEVICEW, DeleteDC, ENUM_CURRENT_SETTINGS,
            EnumDisplayDevicesW, EnumDisplayMonitors, EnumDisplaySettingsW, GetDeviceCaps,
            GetMonitorInfoW, HDC, HMONITOR, HORZRES, LOGPIXELSX, MONITORINFO, MONITORINFOEXW,
        };
        use windows::core::{BOOL, PCWSTR};

        const MONITORINFOF_PRIMARY: u32 = 1;

        unsafe extern "system" fn enum_proc(
            h_monitor: HMONITOR,
            _: HDC,
            _: *mut RECT,
            state: LPARAM,
        ) -> BOOL {
            // SAFETY: `state` points to the `Vec<HMONITOR>` owned by `Monitor::all`.
            let list = unsafe { &mut *(state.0 as *mut Vec<HMONITOR>) };
            list.push(h_monitor);
            TRUE
        }

        let mut handles: Vec<HMONITOR> = Vec::new();
        // SAFETY: `enum_proc` only appends to `handles` while `EnumDisplayMonitors` runs synchronously.
        unsafe {
            EnumDisplayMonitors(
                None,
                None,
                Some(enum_proc),
                LPARAM(std::ptr::from_mut(&mut handles) as isize),
            )
            .ok()?;
        }

        let mut monitors = Vec::with_capacity(handles.len());
        for h_monitor in handles {
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
            // SAFETY: `info` is properly initialized with `cbSize = size_of::<MONITORINFOEXW>()`.
            let ok = unsafe {
                GetMonitorInfoW(
                    h_monitor,
                    std::ptr::from_mut(&mut info).cast::<MONITORINFO>(),
                )
                .as_bool()
            };
            if !ok {
                continue;
            }

            let id = h_monitor.0 as usize as u32;
            let name = utf16_z_to_string(&info.szDevice);
            let primary = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;

            let mut dev_mode = DEVMODEW {
                dmSize: size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            // SAFETY: `info.szDevice` is null-terminated UTF-16.
            let has_mode = unsafe {
                EnumDisplaySettingsW(
                    PCWSTR(info.szDevice.as_ptr()),
                    ENUM_CURRENT_SETTINGS,
                    &mut dev_mode,
                )
                .as_bool()
            };
            let (x, y, width, height, frequency) = if has_mode {
                // SAFETY: `EnumDisplaySettingsW` populates the display position variant.
                let pos = unsafe { dev_mode.Anonymous1.Anonymous2.dmPosition };
                let freq = if dev_mode.dmDisplayFrequency > 0 {
                    dev_mode.dmDisplayFrequency as f32
                } else {
                    60.0
                };
                (
                    pos.x,
                    pos.y,
                    dev_mode.dmPelsWidth,
                    dev_mode.dmPelsHeight,
                    freq,
                )
            } else {
                let rc = info.monitorInfo.rcMonitor;
                (
                    rc.left,
                    rc.top,
                    rc.right.saturating_sub(rc.left).max(0) as u32,
                    rc.bottom.saturating_sub(rc.top).max(0) as u32,
                    60.0,
                )
            };

            let mut display_device = DISPLAY_DEVICEW {
                cb: size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            // SAFETY: `info.szDevice` is null-terminated UTF-16 and `cb` is set.
            let friendly_name = if unsafe {
                EnumDisplayDevicesW(PCWSTR(info.szDevice.as_ptr()), 0, &mut display_device, 0)
                    .as_bool()
            } {
                let dev_str = utf16_z_to_string(&display_device.DeviceString);
                if dev_str.is_empty() {
                    name.clone()
                } else {
                    dev_str
                }
            } else {
                name.clone()
            };

            let scale_factor = unsafe {
                let hdc = CreateDCW(
                    PCWSTR(info.szDevice.as_ptr()),
                    PCWSTR(info.szDevice.as_ptr()),
                    PCWSTR::null(),
                    None,
                );
                if hdc.is_invalid() {
                    1.0
                } else {
                    let physical = GetDeviceCaps(Some(hdc), DESKTOPHORZRES);
                    let logical = GetDeviceCaps(Some(hdc), HORZRES);
                    let log_dpi = GetDeviceCaps(Some(hdc), LOGPIXELSX);
                    let _ = DeleteDC(hdc);
                    if logical > 0 && physical > 0 && physical != logical {
                        physical as f32 / logical as f32
                    } else if log_dpi > 0 {
                        log_dpi as f32 / 96.0
                    } else {
                        1.0
                    }
                }
            };

            monitors.push(Self {
                id,
                name,
                friendly_name,
                x,
                y,
                width,
                height,
                scale_factor,
                frequency,
                primary,
            });
        }

        Ok(monitors)
    }

    pub fn id(&self) -> Result<u32> {
        Ok(self.id)
    }

    pub fn name(&self) -> Result<String> {
        Ok(self.name.clone())
    }

    pub fn friendly_name(&self) -> Result<String> {
        Ok(self.friendly_name.clone())
    }

    pub fn x(&self) -> Result<i32> {
        Ok(self.x)
    }

    pub fn y(&self) -> Result<i32> {
        Ok(self.y)
    }

    pub fn width(&self) -> Result<u32> {
        Ok(self.width)
    }

    pub fn height(&self) -> Result<u32> {
        Ok(self.height)
    }

    pub fn scale_factor(&self) -> Result<f32> {
        Ok(self.scale_factor)
    }

    pub fn frequency(&self) -> Result<f32> {
        Ok(self.frequency)
    }

    pub fn is_primary(&self) -> Result<bool> {
        Ok(self.primary)
    }
}

/// Lightweight Win32 GDI desktop capturer used as the Windows fallback when
/// DXGI Desktop Duplication is unavailable or disabled via `NANOCTL_DXGI_CAPTURE=0`.
#[cfg(target_os = "windows")]
pub struct GdiCapture {
    screen_dc: windows::Win32::Graphics::Gdi::HDC,
    mem_dc: windows::Win32::Graphics::Gdi::HDC,
    bitmap: windows::Win32::Graphics::Gdi::HBITMAP,
    old_obj: windows::Win32::Graphics::Gdi::HGDIOBJ,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

#[cfg(target_os = "windows")]
impl GdiCapture {
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Result<Self> {
        use anyhow::ensure;
        use windows::Win32::Graphics::Gdi::{
            CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, ReleaseDC,
            SelectObject,
        };

        ensure!(
            width > 0 && height > 0,
            "GDI capture requires non-zero monitor dimensions"
        );
        // SAFETY: standard Win32 GDI handle creation with cleanup on failure.
        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                anyhow::bail!("GetDC(NULL) failed");
            }
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            if mem_dc.is_invalid() {
                let _ = ReleaseDC(None, screen_dc);
                anyhow::bail!("CreateCompatibleDC failed");
            }
            let bitmap = CreateCompatibleBitmap(screen_dc, width as i32, height as i32);
            if bitmap.is_invalid() {
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(None, screen_dc);
                anyhow::bail!("CreateCompatibleBitmap failed");
            }
            let old_obj = SelectObject(mem_dc, bitmap.into());
            if old_obj.is_invalid() {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(None, screen_dc);
                anyhow::bail!("SelectObject failed");
            }
            Ok(Self {
                screen_dc,
                mem_dc,
                bitmap,
                old_obj,
                x,
                y,
                width,
                height,
            })
        }
    }

    /// Captures the monitor region into a top-down 32-bit BGRA frame.
    pub fn capture_bgra(&self, out: &mut Vec<u8>) -> Result<()> {
        use std::mem::size_of;
        use windows::Win32::Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, DIB_RGB_COLORS, GetDIBits, SRCCOPY,
        };

        let len = (self.width as usize) * (self.height as usize) * 4;
        out.resize(len, 0);

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: self.width as i32,
                biHeight: -(self.height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        // SAFETY: `mem_dc` and `bitmap` are valid handles owned by `self`, and `out` has `len` bytes.
        unsafe {
            BitBlt(
                self.mem_dc,
                0,
                0,
                self.width as i32,
                self.height as i32,
                Some(self.screen_dc),
                self.x,
                self.y,
                SRCCOPY,
            )?;
            let lines = GetDIBits(
                self.mem_dc,
                self.bitmap,
                0,
                self.height,
                Some(out.as_mut_ptr().cast()),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            if lines == 0 {
                anyhow::bail!("GetDIBits failed");
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
impl Drop for GdiCapture {
    fn drop(&mut self) {
        use windows::Win32::Graphics::Gdi::{DeleteDC, DeleteObject, ReleaseDC, SelectObject};
        // SAFETY: restore original bitmap and release all GDI handles once.
        unsafe {
            let _ = SelectObject(self.mem_dc, self.old_obj);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.mem_dc);
            let _ = ReleaseDC(None, self.screen_dc);
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct Monitor(xcap::Monitor);

#[cfg(target_os = "linux")]
impl Monitor {
    pub fn all() -> Result<Vec<Self>> {
        Ok(xcap::Monitor::all()?.into_iter().map(Self).collect())
    }

    #[cfg(target_os = "linux")]
    pub fn inner(&self) -> &xcap::Monitor {
        &self.0
    }

    pub fn id(&self) -> Result<u32> {
        Ok(self.0.id()?)
    }

    pub fn name(&self) -> Result<String> {
        Ok(self.0.name()?)
    }

    pub fn friendly_name(&self) -> Result<String> {
        Ok(self.0.friendly_name()?)
    }

    pub fn x(&self) -> Result<i32> {
        Ok(self.0.x()?)
    }

    pub fn y(&self) -> Result<i32> {
        Ok(self.0.y()?)
    }

    pub fn width(&self) -> Result<u32> {
        Ok(self.0.width()?)
    }

    pub fn height(&self) -> Result<u32> {
        Ok(self.0.height()?)
    }

    pub fn scale_factor(&self) -> Result<f32> {
        Ok(self.0.scale_factor()?)
    }

    pub fn frequency(&self) -> Result<f32> {
        Ok(self.0.frequency()?)
    }

    pub fn is_primary(&self) -> Result<bool> {
        Ok(self.0.is_primary()?)
    }

    pub fn video_recorder(
        &self,
    ) -> Result<(xcap::VideoRecorder, std::sync::mpsc::Receiver<xcap::Frame>)> {
        Ok(self.0.video_recorder()?)
    }
}
