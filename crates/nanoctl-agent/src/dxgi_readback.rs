//! CPU readers borrow a read-only D3D11 mapping. The duplication texture
//! remains private to capture and can be released as soon as the copy finishes.
use std::ptr::NonNull;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

use crate::windows_gpu::GpuDevice;

// One frame being encoded, one waiting for the producer, one being captured.
// A late worker can hold a slot. Never wait for it or grow the pool.
const MAX_MAPPINGS: usize = 3;

pub(super) struct ReadbackPool {
    device: Arc<GpuDevice>,
    frames: Vec<Arc<MappedFrame>>,
    dimensions: (u32, u32),
}

pub(crate) struct MappedFrame {
    device: Arc<GpuDevice>,
    texture: ID3D11Texture2D,
    data: Option<NonNull<u8>>,
    len: usize,
}

// SAFETY: D3D11_MAP_READ grants only read access. The staging texture is
// private, and both reuse and Unmap require exclusive access to MappedFrame.
// Every immediate-context operation takes the device's context lock.
unsafe impl Send for MappedFrame {}
unsafe impl Sync for MappedFrame {}

impl MappedFrame {
    pub(super) fn pixels(&self) -> &[u8] {
        let data = self.data.expect("only mapped frames are published");
        // SAFETY: map checks the exact row pitch and length. Every pixel was
        // initialized by CopyResource before Map returned. The borrow keeps
        // this mapping alive and prevents an exclusive borrow for Unmap.
        unsafe { std::slice::from_raw_parts(data.as_ptr(), self.len) }
    }

    fn unmap(&mut self) {
        if self.data.take().is_some() {
            let _guard = self.device.lock_context();
            unsafe { self.device.context().Unmap(&self.texture, 0) };
        }
    }

    fn map(&mut self, source: &ID3D11Texture2D, row_bytes: u32) -> Result<()> {
        self.unmap();
        let _guard = self.device.lock_context();
        let context = self.device.context();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            context.CopyResource(&self.texture, source);
            context.Map(&self.texture, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        }
        let data = NonNull::new(mapped.pData.cast::<u8>());
        if mapped.RowPitch != row_bytes || data.is_none() {
            unsafe { context.Unmap(&self.texture, 0) };
            anyhow::bail!("DXGI readback requires tightly packed BGRA rows");
        }
        self.data = data;
        Ok(())
    }
}

impl Drop for MappedFrame {
    fn drop(&mut self) {
        self.unmap();
    }
}

impl ReadbackPool {
    pub(super) fn new(device: Arc<GpuDevice>) -> Self {
        Self {
            device,
            frames: Vec::new(),
            dimensions: (0, 0),
        }
    }

    pub(super) fn acquire(&mut self, source: &ID3D11Texture2D) -> Result<Option<Arc<MappedFrame>>> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { source.GetDesc(&mut desc) };
        ensure!(
            desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM
                && desc.SampleDesc.Count == 1
                && desc.SampleDesc.Quality == 0
                && desc.MipLevels == 1
                && desc.ArraySize == 1,
            "unsupported DXGI readback layout"
        );
        // CopyResource has no error return. Reject cross-device copies up front.
        ensure!(
            &unsafe { source.GetDevice()? } == self.device.device(),
            "DXGI readback device mismatch"
        );
        let row_bytes = desc.Width.checked_mul(4).context("readback row overflow")?;
        let len = (row_bytes as usize)
            .checked_mul(desc.Height as usize)
            .filter(|&n| n > 0 && n <= isize::MAX as usize)
            .context("invalid readback size")?;
        if self.dimensions != (desc.Width, desc.Height) {
            self.frames.clear();
            self.dimensions = (desc.Width, desc.Height);
        }
        let index = match self.frames.iter().position(|f| Arc::strong_count(f) == 1) {
            Some(index) => index,
            None if self.frames.len() < MAX_MAPPINGS => {
                let texture = super::media_dxgi::create_readback_texture(
                    &self.device,
                    desc.Width,
                    desc.Height,
                )?;
                self.frames.push(Arc::new(MappedFrame {
                    device: self.device.clone(),
                    texture,
                    data: None,
                    len,
                }));
                self.frames.len() - 1
            }
            None => return Ok(None),
        };
        let frame = &mut self.frames[index];
        let slot = Arc::get_mut(frame).context("readback texture is still in use")?;
        debug_assert_eq!(slot.len, len);
        slot.map(source, row_bytes)?;
        Ok(Some(frame.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_mappings_survive_reuse_resize_and_shutdown() -> Result<()> {
        let Ok(device) = GpuDevice::create() else {
            eprintln!("Skipping mapped texture test because D3D11 video is unavailable");
            return Ok(());
        };
        let mut pool = ReadbackPool::new(device.clone());
        let source = device.create_texture(256, 64, DXGI_FORMAT_B8G8R8A8_UNORM, 0)?;
        let capture = |pool: &mut ReadbackPool, source: &ID3D11Texture2D, width: u32, value: u8| {
            let pixels = vec![value; width as usize * 64 * 4];
            {
                let _guard = device.lock_context();
                unsafe {
                    device.context().UpdateSubresource(
                        source,
                        0,
                        None,
                        pixels.as_ptr().cast(),
                        width * 4,
                        0,
                    );
                }
            }
            pool.acquire(source)
        };
        let held = capture(&mut pool, &source, 256, 11)?.unwrap();
        let second = capture(&mut pool, &source, 256, 22)?.unwrap();
        let third = capture(&mut pool, &source, 256, 33)?.unwrap();
        assert!(capture(&mut pool, &source, 256, 44)?.is_none());
        drop(second);
        let reused = capture(&mut pool, &source, 256, 55)?.unwrap();
        assert_eq!(reused.pixels(), vec![55; 256 * 64 * 4]);
        let wider = device.create_texture(512, 64, DXGI_FORMAT_B8G8R8A8_UNORM, 0)?;
        let resized = capture(&mut pool, &wider, 512, 66)?.unwrap();
        drop(pool);
        assert_eq!(resized.pixels(), vec![66; 512 * 64 * 4]);
        assert_eq!(third.pixels(), vec![33; 256 * 64 * 4]);
        std::thread::spawn(move || {
            assert_eq!(held.pixels(), vec![11; 256 * 64 * 4]);
        })
        .join()
        .unwrap();
        Ok(())
    }
}
