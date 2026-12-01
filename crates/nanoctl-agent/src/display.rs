//! Lightweight RGBA image buffers, captured frames, and display enumeration.
//!
//! On macOS, displays are enumerated directly through CoreGraphics so the build
//! does not pull in `xcap` (which activates all of `objc2-app-kit`,
//! `objc2-av-foundation`, `objc2-foundation`, and the `image` codec tree).
//! On other targets, `Monitor` wraps `xcap::Monitor`.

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

#[cfg(not(target_os = "macos"))]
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

#[cfg(not(target_os = "macos"))]
#[derive(Clone)]
pub struct Monitor(xcap::Monitor);

#[cfg(not(target_os = "macos"))]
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
