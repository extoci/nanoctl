//! Windows DXGI Desktop Duplication capture.
//!
//! Unlike the xcap `VideoRecorder` fallback this only emits a frame when the
//! compositor reports changed pixels, reads back the union of the frame's
//! dirty/move rects instead of the whole texture, and tags the frame as
//! backend-verified changed so the producer can skip its full-frame memcmp.

use std::collections::HashSet;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak, atomic::Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::display::{Frame, Monitor};
use crate::dxgi_recovery::{DxgiRecoveryBudget, ForegroundChange, QuietRebuild};
use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Texture2D,
};

use crate::windows_gpu::{GpuDevice, GpuTexture, gpu_texture_capacity};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_DENIED, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_HUNG,
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_SESSION_DISCONNECTED,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT, IDXGIDevice,
    IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTONULL, MonitorFromWindow};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use windows::core::{HRESULT, Interface};

use super::{DirtyRect, LatestFrame, PipelineStats};

const MAX_PATCH_LOG_LEN: usize = 4;

/// Contiguous native BGRA bytes for all dirty rects of one emitted frame,
/// pooled across frames to avoid per-frame `VirtualAlloc`/`VirtualFree` and
/// zero-page-fault storms on windowed gaming and desktop scrolling.
#[derive(Default)]
struct PatchEntry {
    emit_gen: u64,
    /// Each clipped rectangle and its byte count, in storage order.
    rects: Vec<(RECT, usize)>,
    bytes: Vec<u8>,
}

impl PatchEntry {
    fn reserve_regions(&mut self, rects: &[RECT], width: usize, height: usize) {
        let mut total_bytes = 0;
        for rect in rects {
            let left = (rect.left.max(0) as usize).min(width);
            let right = (rect.right.max(0) as usize).min(width);
            let top = (rect.top.max(0) as usize).min(height);
            let bottom = (rect.bottom.max(0) as usize).min(height);
            if left < right && top < bottom {
                total_bytes += (right - left) * 4 * (bottom - top);
            }
        }
        self.rects.reserve(rects.len());
        // Doubling a large allocation can exceed the pool's one-frame limit.
        self.bytes.reserve_exact(total_bytes);
    }

    fn clear(&mut self) {
        self.emit_gen = 0;
        self.rects.clear();
        self.bytes.clear();
    }
}

/// Dirty-region pixels of a contiguous run of small-dirty emits.
type PatchLog = std::collections::VecDeque<PatchEntry>;
type AcquiredFrame = (
    Frame,
    Vec<DirtyRect>,
    Option<Arc<GpuTexture>>,
    Option<super::NativeVideoFrame>,
);

static ACTIVE_OUTPUTS: OnceLock<(Mutex<HashSet<usize>>, Condvar)> = OnceLock::new();

fn active_outputs() -> &'static (Mutex<HashSet<usize>>, Condvar) {
    ACTIVE_OUTPUTS.get_or_init(|| (Mutex::new(HashSet::new()), Condvar::new()))
}

fn lock_active_outputs() -> MutexGuard<'static, HashSet<usize>> {
    active_outputs()
        .0
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Exclusive process-local ownership of one output's duplication session.
/// Windows rejects a second `DuplicateOutput` while another session for the
/// same output exists; this includes nanoctl's replay warmup racing its real
/// capture pipeline. The permit is stored after `duplication` below so struct
/// drop order releases the COM session before another waiter may open one.
struct OutputPermit(usize);

impl OutputPermit {
    fn acquire(h_monitor: HMONITOR) -> Result<Self> {
        let key = h_monitor.0 as usize;
        let started = Instant::now();
        let mut active = lock_active_outputs();
        loop {
            if active.insert(key) {
                return Ok(Self(key));
            }
            let remaining = Duration::from_secs(3).saturating_sub(started.elapsed());
            if remaining.is_zero() {
                bail!("timed out waiting for the active DXGI output duplication");
            }
            let (guard, _) = active_outputs()
                .1
                .wait_timeout(active, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            active = guard;
        }
    }

    #[cfg(test)]
    fn try_acquire(h_monitor: HMONITOR) -> Result<Self> {
        let key = h_monitor.0 as usize;
        if lock_active_outputs().insert(key) {
            Ok(Self(key))
        } else {
            bail!("DXGI output duplication is already active")
        }
    }
}

impl Drop for OutputPermit {
    fn drop(&mut self) {
        lock_active_outputs().remove(&self.0);
        active_outputs().1.notify_one();
    }
}

struct CaptureSurface {
    frame: Arc<GpuTexture>,
    // Damage since this particular texture was last copied, including frames
    // consumed by other pool slots while an encoder held this one.
    pending: SurfaceDamage,
}

fn union_damage(a: DirtyRect, b: DirtyRect) -> DirtyRect {
    DirtyRect {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }
}

#[derive(Default)]
struct SurfaceDamage {
    cells: [Option<DirtyRect>; 4],
}

impl SurfaceDamage {
    fn from_rects(rects: &[DirtyRect], full: DirtyRect, split: bool) -> Self {
        let mut damage = Self::default();
        if rects.is_empty() {
            damage.cells[0] = Some(full);
            return damage;
        }
        for &rect in rects {
            // Group by origin, but keep the entire rectangle across boundaries.
            let cell = if split {
                usize::from(rect.left >= full.right / 2)
                    + 2 * usize::from(rect.top >= full.bottom / 2)
            } else {
                0
            };
            damage.include(cell, rect);
        }
        damage
    }

    fn include(&mut self, cell: usize, rect: DirtyRect) {
        self.cells[cell] = Some(self.cells[cell].map_or(rect, |old| union_damage(old, rect)));
    }

    fn accumulate(&mut self, damage: &Self) {
        for (index, rect) in damage.cells.iter().enumerate() {
            if let Some(rect) = rect {
                self.include(index, *rect);
            }
        }
    }

    fn regions(self, full: DirtyRect) -> impl Iterator<Item = DirtyRect> {
        let area = |r: DirtyRect| u64::from(r.right - r.left) * u64::from(r.bottom - r.top);
        let mut cells = self.cells;
        let mut rects = cells.iter().copied().flatten();
        if let Some(first) = rects.next() {
            let mut bounds = first;
            let mut pixels = area(first);
            for rect in rects {
                bounds = union_damage(bounds, rect);
                pixels += area(rect);
            }
            // Extra driver calls must save at least half the transfer and
            // 256 KiB. An empty list selects CopyResource for a full refresh.
            if pixels * 2 > area(bounds) || area(bounds).saturating_sub(pixels) < 65_536 {
                cells = [None; 4];
                if bounds != full {
                    cells[0] = Some(bounds);
                }
            }
        }
        cells.into_iter().flatten()
    }
}

fn copy_gpu_frame(
    gpu_frames: &mut Vec<CaptureSurface>,
    device: &Arc<GpuDevice>,
    (width, height): (u32, u32),
    texture: &ID3D11Texture2D,
    dirty: Option<&[DirtyRect]>,
    split: bool,
) -> Result<(Arc<GpuTexture>, u64)> {
    let full = DirtyRect {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    // Copy final desktop pixels, including move destinations. Track changes
    // even on textures still held by the encoder.
    if let Some(rects) = dirty {
        let damage = SurfaceDamage::from_rects(rects, full, split);
        for surface in gpu_frames.iter_mut() {
            surface.pending.accumulate(&damage);
        }
    }
    let available = gpu_frames.iter().position(|surface| {
        Arc::strong_count(&surface.frame) == 1 && surface.frame.dimensions() == (width, height)
    });
    let surface = match available {
        Some(index) => &mut gpu_frames[index],
        None if gpu_frames.len() < gpu_texture_capacity() => {
            let frame = GpuTexture::new(device.clone(), width, height)?;
            gpu_frames.push(CaptureSurface {
                frame,
                pending: SurfaceDamage::default(),
            });
            gpu_frames.last_mut().unwrap()
        }
        None => bail!("all GPU capture textures are still referenced by encoders"),
    };
    let mut boxes = [D3D11_BOX::default(); 4];
    let mut count = 0;
    let mut pixels = 0;
    for (index, rect) in std::mem::take(&mut surface.pending)
        .regions(full)
        .enumerate()
    {
        boxes[index] = D3D11_BOX {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
            front: 0,
            back: 1,
        };
        count = index + 1;
        pixels += u64::from(rect.right - rect.left) * u64::from(rect.bottom - rect.top);
    }
    surface.frame.copy_from(texture, &boxes[..count])?;
    if count == 0 {
        pixels = u64::from(width) * u64::from(height);
    }
    Ok((surface.frame.clone(), pixels * 4))
}

struct Duplication {
    factory: IDXGIFactory1,
    device: Arc<GpuDevice>,
    duplication: IDXGIOutputDuplication,
    /// Allocated lazily on the first CPU readback so GPU-direct capture never
    /// pins a full-monitor staging texture (33 MB at 4K) in RAM/VRAM, and
    /// automatically recreated if monitor dimensions change.
    staging: Option<(u32, u32, ID3D11Texture2D)>,
    gpu_requested: bool,
    /// Capture only when the encoder can use a frame.
    on_demand: bool,
    /// The last captured frame has not been given back to Windows yet.
    holding: bool,
    damage_copy: bool,
    split_copy: bool,
    spare: Option<Vec<u8>>,
    readback: Option<super::dxgi_readback::ReadbackPool>,
    /// Bounded retry state for GPU capture-copy failures. Texture
    /// allocation/copy errors are often transient resource pressure;
    /// degrading to CPU readback for the rest of the session on a single
    /// failure paid a full-frame readback on every frame forever.
    gpu_retry: crate::windows_gpu::GpuRetry,
    gpu_frames: Vec<CaptureSurface>,
    /// Reusable scratch buffers for `GetFrameDirtyRects` / `GetFrameMoveRects`
    /// so steady-state 60/120 fps capture performs zero per-frame rect heap
    /// allocations.
    dirty_rect_scratch: Vec<RECT>,
    move_rect_scratch: Vec<DXGI_OUTDUPL_MOVE_RECT>,
    _permit: OutputPermit,
    width: u32,
    height: u32,
    /// Number of frames emitted so far — recycled buffers older than this
    /// generation need the logged patches below to catch up.
    emit_gen: u64,
    /// Pixel data of recent emits' dirty regions for a contiguous run of
    /// small-dirty emits. A high-dirty emit clears it (storing patches would
    /// cost more than the clone it saves), so entries are a gap-free run.
    patch_log: PatchLog,
    /// Recycled `PatchEntry` buffers evicted from `patch_log` so steady-state
    /// dirty-rect logging performs zero per-frame multi-megabyte allocations.
    patch_pool: Vec<PatchEntry>,
    /// First emit generation covered by `patch_log` (== next emit when empty).
    /// A recycled buffer emitted at gen >= log_base - 1 can be brought
    /// current by replaying the log.
    log_base: u64,
}

fn clip_dirty_rects(width: u32, height: u32, rects: &[RECT]) -> Vec<DirtyRect> {
    rects
        .iter()
        .filter_map(|rect| {
            let left = rect.left.max(0) as u32;
            let top = rect.top.max(0) as u32;
            let right = (rect.right.max(0) as u32).min(width);
            let bottom = (rect.bottom.max(0) as u32).min(height);
            (right > left && bottom > top).then_some(DirtyRect {
                left,
                top,
                right,
                bottom,
            })
        })
        .collect()
}

/// A moving window can leave only thin strips of a large patch visible.
/// Skip only pixels covered by one actual update, never gaps between updates.
fn replay_exposed_edges(
    width: usize,
    buf: &mut [u8],
    rect: RECT,
    bytes: &[u8],
    update: &DirtyRect,
) -> Option<usize> {
    // Patch entries are clipped when recorded. Keep the ordinary contiguous
    // copy for small patches and modest overlaps.
    let left = rect.left as usize;
    let top = rect.top as usize;
    let right = rect.right as usize;
    let bottom = rect.bottom as usize;
    let x0 = left.max(update.left as usize);
    let x1 = right.min(update.right as usize);
    let y0 = top.max(update.top as usize);
    let y1 = bottom.min(update.bottom as usize);
    if x0 >= x1 || y0 >= y1 {
        return None;
    }
    let covered = (x1 - x0) * (y1 - y0) * 4;
    if covered < bytes.len() - bytes.len() / 4 {
        return None;
    }
    let stride = (right - left) * 4;
    let prefix = (x0 - left) * 4;
    let suffix = (x1 - left) * 4;
    for (y, row) in (top..bottom).zip(bytes.chunks_exact(stride)) {
        let start = (y * width + left) * 4;
        let dst = &mut buf[start..start + stride];
        if y < y0 || y >= y1 {
            dst.copy_from_slice(row);
        } else {
            dst[..prefix].copy_from_slice(&row[..prefix]);
            dst[suffix..].copy_from_slice(&row[suffix..]);
        }
    }
    Some(covered)
}

fn replay_patch_log(
    width: u32,
    buf_gen: u64,
    patch_log: &PatchLog,
    buf: &mut [u8],
    dirty: &[DirtyRect],
) -> u64 {
    let mut skipped = 0;
    // copy_dirty reads the final desktop pixels next. Check one real rectangle
    // to keep this linear. A bounding box could include unchanged gaps.
    let overwritten = dirty
        .iter()
        .max_by_key(|r| u64::from(r.right - r.left) * u64::from(r.bottom - r.top));
    let w = width as usize;
    let frame_row_bytes = w * 4;
    for entry in patch_log {
        if entry.emit_gen <= buf_gen {
            continue;
        }
        let mut base = 0usize;
        for &(rect, byte_len) in &entry.rects {
            let end = base.saturating_add(byte_len).min(entry.bytes.len());
            let bytes = &entry.bytes[base..end];
            base = end;
            if overwritten.is_some_and(|r| {
                rect.left >= r.left as i32
                    && rect.top >= r.top as i32
                    && rect.right <= r.right as i32
                    && rect.bottom <= r.bottom as i32
            }) {
                skipped += byte_len as u64;
                continue;
            }
            if byte_len >= 64 * 1024
                && let Some(update) = overwritten
                && let Some(covered) = replay_exposed_edges(w, buf, rect, bytes, update)
            {
                skipped += covered as u64;
                continue;
            }
            let left = rect.left.max(0) as usize;
            let top = rect.top.max(0) as usize;
            let cols = (rect.right - rect.left).max(0) as usize;
            let rows = (rect.bottom - rect.top).max(0) as usize;
            if cols == 0 || rows == 0 {
                continue;
            }
            if left == 0 && cols == w {
                let start = top * frame_row_bytes;
                let len = rows * frame_row_bytes;
                if start + len <= buf.len() && len <= bytes.len() {
                    buf[start..start + len].copy_from_slice(&bytes[..len]);
                }
                continue;
            }
            let mut offset = 0usize;
            let len = cols * 4;
            for y in top..top + rows {
                let start = (y * w + left) * 4;
                if start + len <= buf.len() && offset + len <= bytes.len() {
                    buf[start..start + len].copy_from_slice(&bytes[offset..offset + len]);
                }
                offset += len;
            }
        }
    }
    skipped
}

fn push_patch_entry(
    patch_log: &mut PatchLog,
    patch_pool: &mut Vec<PatchEntry>,
    entry: PatchEntry,
    max_entry_bytes: usize,
) {
    patch_log.push_back(entry);
    while patch_log.len() > MAX_PATCH_LOG_LEN {
        if let Some(evicted) = patch_log.pop_front() {
            recycle_patch_entry(patch_pool, evicted, max_entry_bytes);
        }
    }
}

fn take_patch_entry(patch_pool: &mut Vec<PatchEntry>) -> PatchEntry {
    let mut entry = patch_pool.pop().unwrap_or_default();
    entry.clear();
    entry
}

fn recycle_patch_entry(
    patch_pool: &mut Vec<PatchEntry>,
    mut entry: PatchEntry,
    max_entry_bytes: usize,
) {
    if patch_pool.len() < MAX_PATCH_LOG_LEN && entry.bytes.capacity() <= max_entry_bytes {
        entry.clear();
        patch_pool.push(entry);
    }
}

enum RecycledFrame {
    /// Recycled buffer is within `patch_log` coverage (`buf_gen + 1 >= log_base`),
    /// so we can replay logged patches and read back only dirty rects.
    DirtyPatchable { buf_gen: u64, buf: Vec<u8> },
    /// Recycled buffer has the right byte length (`frame_len`) but fell behind
    /// `log_base` (e.g. during full-screen 3D gaming where high-dirty frames clear
    /// `patch_log`). Reusing its backing memory for `copy_full` avoids 33 MB
    /// `VirtualAlloc` + zero-fill page faults on every 4K60 frame.
    FullReuse(Vec<u8>),
}

// Keep only a second stale buffer. The normal selector still gets its first
// full-copy candidate and every patchable frame. A spare has no generation
// and can only be used as the destination of a complete overwrite.
fn take_spare(
    recycled: &mut Vec<(u64, Vec<u8>)>,
    frame_len: usize,
    log_base: u64,
) -> Option<Vec<u8>> {
    // Bound the extra allocation even on displays larger than 4K.
    const MAX_SPARE_BYTES: usize = 32 * 1024 * 1024;
    let (index, _) = recycled
        .iter()
        .enumerate()
        .filter(|(_, (generation, buf))| {
            buf.len() == frame_len
                && buf.capacity() <= MAX_SPARE_BYTES
                && *generation < log_base.saturating_sub(1)
        })
        .nth(1)?;
    Some(recycled.remove(index).1)
}

fn select_recycled_buffer(
    recycled: Vec<(u64, Vec<u8>)>,
    frame_len: usize,
    log_base: u64,
    emit_gen: u64,
) -> Option<RecycledFrame> {
    let mut best_patchable: Option<(u64, Vec<u8>)> = None;
    let mut fallback_full: Option<Vec<u8>> = None;
    for (eg, buf) in recycled {
        if buf.len() != frame_len {
            continue;
        }
        if eg + 1 >= log_base && eg <= emit_gen {
            if best_patchable
                .as_ref()
                .is_none_or(|(best_eg, _)| eg > *best_eg)
            {
                best_patchable = Some((eg, buf));
            }
        } else if fallback_full.is_none() {
            fallback_full = Some(buf);
        }
    }
    if let Some((buf_gen, buf)) = best_patchable {
        Some(RecycledFrame::DirtyPatchable { buf_gen, buf })
    } else {
        fallback_full.map(RecycledFrame::FullReuse)
    }
}

pub(super) fn create_readback_texture(
    device: &GpuDevice,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D> {
    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut staging = None;
    unsafe {
        device
            .device()
            .CreateTexture2D(&staging_desc, None, Some(&mut staging))?;
    }
    let staging = staging.context("staging texture creation failed")?;
    Ok(staging)
}

/// When Windows presented a frame and the time now, both on its performance counter.
fn present_clock(presented: i64) -> (i64, i64) {
    use windows_sys::Win32::System::Performance::{
        QueryPerformanceCounter, QueryPerformanceFrequency,
    };
    let (mut now, mut per_second) = (0, 1);
    // SAFETY: both pointers are valid. These calls cannot fail since Windows XP.
    unsafe {
        QueryPerformanceFrequency(&mut per_second);
        QueryPerformanceCounter(&mut now);
    }
    let us = |ticks: i64| (i128::from(ticks) * 1_000_000 / i128::from(per_second.max(1))) as i64;
    (us(presented), us(now))
}

impl Duplication {
    fn new(h_monitor: HMONITOR, gpu_requested: bool) -> Result<Self> {
        let permit = OutputPermit::acquire(h_monitor)?;
        Self::with_permit(h_monitor, permit, gpu_requested, GpuDevice::create()?)
    }

    fn on_device(h_monitor: HMONITOR, gpu_requested: bool, device: Arc<GpuDevice>) -> Result<Self> {
        let permit = OutputPermit::acquire(h_monitor)?;
        Self::with_permit(h_monitor, permit, gpu_requested, device)
    }

    fn with_permit(
        h_monitor: HMONITOR,
        permit: OutputPermit,
        gpu_requested: bool,
        device: Arc<GpuDevice>,
    ) -> Result<Self> {
        unsafe {
            let dxgi_device = device.device().cast::<IDXGIDevice>()?;
            let adapter = dxgi_device.GetAdapter()?;
            let factory = adapter.GetParent::<IDXGIFactory1>()?;
            let mut index = 0;
            loop {
                let output = adapter
                    .EnumOutputs(index)
                    .context("DXGI output not found for monitor")?;
                index += 1;
                if output.GetDesc()?.Monitor == h_monitor {
                    let output1 = output.cast::<IDXGIOutput1>()?;
                    let duplication = output1
                        .DuplicateOutput(device.device())
                        .context("DuplicateOutput failed")?;
                    let desc = output.GetDesc()?;
                    let width =
                        (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left) as u32;
                    let height =
                        (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top) as u32;
                    return Ok(Self {
                        factory,
                        readback: crate::labs::active()
                            .contains(crate::labs::DXGI_MAPPED_READBACK)
                            .then(|| super::dxgi_readback::ReadbackPool::new(device.clone())),
                        device,
                        duplication,
                        staging: None,
                        gpu_requested,
                        on_demand: crate::labs::active().contains(crate::labs::CAPTURE_ON_DEMAND),
                        holding: false,
                        spare: None,
                        damage_copy: gpu_requested
                            && (crate::labs::active().contains(crate::labs::DXGI_DAMAGE_COPY)
                                || crate::labs::active().contains(crate::labs::DXGI_SPLIT_COPY)),
                        split_copy: crate::labs::active().contains(crate::labs::DXGI_SPLIT_COPY),
                        gpu_retry: crate::windows_gpu::GpuRetry::default(),
                        gpu_frames: Vec::new(),
                        dirty_rect_scratch: vec![RECT::default(); 256],
                        move_rect_scratch: vec![DXGI_OUTDUPL_MOVE_RECT::default(); 256],
                        _permit: permit,
                        width,
                        height,
                        emit_gen: 0,
                        patch_log: PatchLog::new(),
                        patch_pool: Vec::with_capacity(MAX_PATCH_LOG_LEN),
                        log_base: 0,
                    });
                }
            }
        }
    }

    fn is_current(&self) -> bool {
        // SAFETY: `self.factory` is a live COM interface owned by `self`.
        unsafe { self.factory.IsCurrent().as_bool() }
    }

    /// Waits up to `timeout_ms` for a compositor frame; when one arrives and it
    /// carries changed pixels, returns a full BGRA frame. Returns `None` on
    /// timeout or metadata-only frames (cursor moves without pixel changes).
    /// `latest` supplies recycled emit buffers: the frame this thread emitted
    /// last (emit_gen == self.emit_gen) comes back once every Arc is dropped,
    /// still holding the previous image — patching intervening and current
    /// dirty rects makes it current without a full-frame copy.
    fn acquire(&mut self, timeout_ms: u32, latest: &LatestFrame) -> Result<Option<AcquiredFrame>> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        unsafe {
            if std::mem::take(&mut self.holding) {
                let _ = self.duplication.ReleaseFrame();
            }
            if let Err(error) =
                self.duplication
                    .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
            {
                let _ = self.duplication.ReleaseFrame();
                if error.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    return Ok(None);
                }
                return Err(error.into());
            }
        }
        let result = (|| -> Result<Option<AcquiredFrame>> {
            if info.LastPresentTime == 0 {
                return Ok(None);
            }
            latest
                .stats
                .desktop_updates
                .fetch_add(u64::from(info.AccumulatedFrames), Ordering::Relaxed);
            if crate::flight_recorder::enabled() {
                let (presented_us, now_us) = present_clock(info.LastPresentTime);
                // Frames that Windows shows but never reports here are missing from the stream.
                crate::flight_recorder::record_json(
                    "video",
                    "video.desktop_update",
                    serde_json::json!({
                        "presented_us": presented_us,
                        "age_us": now_us - presented_us,
                        "updates": info.AccumulatedFrames,
                        "protected": info.ProtectedContentMaskedOut.as_bool(),
                    }),
                );
            }
            let dirty_count = self.collect_frame_rects()?;
            if dirty_count == 0 {
                return Ok(None);
            }
            let texture = resource
                .as_ref()
                .and_then(|r| r.cast::<ID3D11Texture2D>().ok())
                .context("acquired resource is not a texture")?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { texture.GetDesc(&mut desc) };
            let rect_count = if desc.Width != self.width || desc.Height != self.height {
                self.width = desc.Width;
                self.height = desc.Height;
                self.gpu_frames.clear();
                self.staging = None;
                self.spare = None;
                // Mode change: treat the whole frame as dirty.
                if self.dirty_rect_scratch.is_empty() {
                    self.dirty_rect_scratch.push(RECT::default());
                }
                self.dirty_rect_scratch[0] = RECT {
                    left: 0,
                    top: 0,
                    right: desc.Width as i32,
                    bottom: desc.Height as i32,
                };
                1
            } else {
                dirty_count
            };
            let dirty = clip_dirty_rects(
                self.width,
                self.height,
                &self.dirty_rect_scratch[..rect_count],
            );
            if self.gpu_requested
                && self.gpu_retry.cooled(Instant::now())
                && !latest.gpu_capture_disabled.load(Ordering::Acquire)
            {
                self.gpu_retry.note_attempt();
                let copy_started = Instant::now();
                match copy_gpu_frame(
                    &mut self.gpu_frames,
                    &self.device,
                    (self.width, self.height),
                    &texture,
                    self.damage_copy.then_some(dirty.as_slice()),
                    self.split_copy,
                ) {
                    Ok((gpu, bytes)) => {
                        self.spare = None;
                        self.gpu_retry.note_success();
                        latest
                            .stats
                            .capture_ns
                            .fetch_add(copy_started.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        latest
                            .stats
                            .dxgi_gpu_copy_bytes
                            .fetch_add(bytes, Ordering::Relaxed);
                        latest.stats.dxgi_gpu_full_frame_bytes.fetch_add(
                            u64::from(self.width) * u64::from(self.height) * 4,
                            Ordering::Relaxed,
                        );
                        self.emit_gen += 1;
                        self.patch_log.clear();
                        self.patch_pool.clear();
                        self.log_base = self.emit_gen + 1;
                        return Ok(Some((
                            Frame::new(self.width, self.height, Vec::new()),
                            dirty,
                            Some(gpu),
                            None,
                        )));
                    }
                    Err(error) => {
                        tracing::warn!(%error, "GPU capture texture unavailable; using CPU readback");
                        self.gpu_retry.note_failure(Instant::now());
                    }
                }
            }
            // CPU emissions leave a gap in GPU damage history.
            self.gpu_frames.clear();
            let frame_len = self.width as usize * self.height as usize * 4;
            let dirty_pixels: u64 = self.dirty_rect_scratch[..rect_count]
                .iter()
                .map(|r| {
                    (r.right.max(0) - r.left.max(0)).max(0) as u64
                        * (r.bottom.max(0) - r.top.max(0)).max(0) as u64
                })
                .sum();
            let frame_pixels = u64::from(self.width) * u64::from(self.height);
            let full_frame = dirty_pixels >= frame_pixels;
            // A near-full patch costs two writes now and another on each replay.
            // Require one large clipped region so overlaps cannot trigger a full copy.
            let dense_copy = !full_frame
                && dirty.iter().any(|r| {
                    let area = u64::from(r.right - r.left) * u64::from(r.bottom - r.top);
                    area * 4 >= frame_pixels * 3
                });
            let log_patches = !full_frame && !dense_copy;
            // Keep the mapped readback Lab limited to its original inputs.
            if full_frame && let Some(pool) = &mut self.readback {
                let started = Instant::now();
                match pool.acquire(&texture) {
                    Ok(Some(mapped)) => {
                        self.spare = None;
                        latest
                            .stats
                            .capture_ns
                            .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        latest
                            .stats
                            .dxgi_mapped_frames
                            .fetch_add(1, Ordering::Relaxed);
                        self.emit_gen += 1;
                        self.patch_log.clear();
                        self.patch_pool.clear();
                        self.log_base = self.emit_gen + 1;
                        return Ok(Some((
                            Frame::new(self.width, self.height, Vec::new()),
                            dirty,
                            None,
                            Some(mapped),
                        )));
                    }
                    Ok(None) => {} // All slots are in use. Copy this frame normally.
                    Err(error)
                        if crate::windows_gpu::is_device_lost(&error, Some(&self.device)) =>
                    {
                        return Err(error);
                    }
                    Err(error) => {
                        tracing::warn!(%error, "Mapped readback unavailable. Using CPU copies for this capture session");
                        self.readback = None;
                    }
                }
            }
            // Include buffer selection and allocation in capture time.
            let copy_started = Instant::now();
            let mut returned = latest.take_recycled();
            if log_patches {
                self.spare = None;
            } else if self.spare.is_none() {
                self.spare = take_spare(&mut returned, frame_len, self.log_base);
            }
            let recycled =
                select_recycled_buffer(returned, frame_len, self.log_base, self.emit_gen);
            let (emit, logged) = match recycled {
                Some(RecycledFrame::DirtyPatchable { buf_gen, mut buf }) if !dense_copy => {
                    let skipped =
                        replay_patch_log(self.width, buf_gen, &self.patch_log, &mut buf, &dirty);
                    if skipped != 0 {
                        latest
                            .stats
                            .dxgi_replay_bytes_skipped
                            .fetch_add(skipped, Ordering::Relaxed);
                    }
                    let mut entry = log_patches.then(|| take_patch_entry(&mut self.patch_pool));
                    self.copy_dirty(&texture, rect_count, &mut buf, entry.as_mut())?;
                    (buf, entry)
                }
                recycled => {
                    // Dense updates and missing history both need a complete
                    // overwrite. A same-size buffer that fell behind
                    // `log_base` (common in full-screen games, where large dirty
                    // frames clear the patch log) is still reused because
                    // `copy_full` overwrites every byte; this avoids a fresh
                    // multi-megabyte allocation and its page faults per frame.
                    let (mut buf, used_spare) = match recycled {
                        Some(
                            RecycledFrame::FullReuse(buf)
                            | RecycledFrame::DirtyPatchable { buf, .. },
                        ) => (buf, false),
                        None => match self.spare.take() {
                            Some(buf) => (buf, true),
                            None => (vec![0; frame_len], false),
                        },
                    };
                    self.copy_full(&texture, &mut buf)?;
                    if used_spare {
                        latest
                            .stats
                            .dxgi_spare_reuses
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    let logged = log_patches.then(|| {
                        let mut entry = take_patch_entry(&mut self.patch_pool);
                        self.frame_patches(rect_count, &buf, &mut entry);
                        entry
                    });
                    (buf, logged)
                }
            };
            latest
                .stats
                .capture_ns
                .fetch_add(copy_started.elapsed().as_nanos() as u64, Ordering::Relaxed);
            self.emit_gen += 1;
            match logged {
                Some(mut entry) => {
                    entry.emit_gen = self.emit_gen;
                    push_patch_entry(&mut self.patch_log, &mut self.patch_pool, entry, frame_len);
                    self.log_base = self
                        .patch_log
                        .front()
                        .map(|entry| entry.emit_gen)
                        .unwrap_or(self.emit_gen + 1);
                }
                None => {
                    // Release stale patches during full-screen motion.
                    self.patch_log.clear();
                    self.patch_pool.clear();
                    self.log_base = self.emit_gen + 1;
                }
            }
            Ok(Some((
                Frame::new(self.width, self.height, emit),
                dirty,
                None,
                None,
            )))
        })();
        // Windows copies every later change into a released frame. Holding it until the next
        // capture makes that one copy instead.
        self.holding = self.on_demand && matches!(result, Ok(Some(_)));
        if !self.holding {
            unsafe {
                let _ = self.duplication.ReleaseFrame();
            }
        }
        result
    }

    fn ensure_staging(&mut self) -> Result<ID3D11Texture2D> {
        if let Some((w, h, tex)) = &self.staging
            && *w == self.width
            && *h == self.height
        {
            return Ok(tex.clone());
        }
        let staging = create_readback_texture(&self.device, self.width, self.height)?;
        self.staging = Some((self.width, self.height, staging.clone()));
        Ok(staging)
    }

    /// Populates `self.dirty_rect_scratch[..count]` with both dirty rects and
    /// move-rect destinations using the persistent scratch buffers.
    fn collect_frame_rects(&mut self) -> Result<usize> {
        if self.dirty_rect_scratch.len() < 256 {
            self.dirty_rect_scratch.resize(256, RECT::default());
        }
        let dirty_count = unsafe {
            loop {
                let size = (self.dirty_rect_scratch.len() * size_of::<RECT>()) as u32;
                let mut needed = 0u32;
                match self.duplication.GetFrameDirtyRects(
                    size,
                    self.dirty_rect_scratch.as_mut_ptr(),
                    &mut needed,
                ) {
                    Ok(()) => break needed as usize / size_of::<RECT>(),
                    Err(error)
                        if needed as usize / size_of::<RECT>() > self.dirty_rect_scratch.len() =>
                    {
                        let want = needed as usize / size_of::<RECT>();
                        if want > 8192 {
                            return Err(error.into());
                        }
                        self.dirty_rect_scratch.resize(want, RECT::default());
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        };

        // A full desktop update already includes every move destination.
        // Skip the second driver call on full-screen motion.
        if self.damage_copy && dirty_count == 1 {
            let rect = self.dirty_rect_scratch[0];
            if rect.left == 0
                && rect.top == 0
                && rect.right == self.width as i32
                && rect.bottom == self.height as i32
            {
                return Ok(1);
            }
        }

        if self.move_rect_scratch.len() < 256 {
            self.move_rect_scratch
                .resize(256, DXGI_OUTDUPL_MOVE_RECT::default());
        }
        let move_count = unsafe {
            loop {
                let size =
                    (self.move_rect_scratch.len() * size_of::<DXGI_OUTDUPL_MOVE_RECT>()) as u32;
                let mut needed = 0u32;
                match self.duplication.GetFrameMoveRects(
                    size,
                    self.move_rect_scratch.as_mut_ptr(),
                    &mut needed,
                ) {
                    Ok(()) => break needed as usize / size_of::<DXGI_OUTDUPL_MOVE_RECT>(),
                    Err(error)
                        if needed as usize / size_of::<DXGI_OUTDUPL_MOVE_RECT>()
                            > self.move_rect_scratch.len() =>
                    {
                        let want = needed as usize / size_of::<DXGI_OUTDUPL_MOVE_RECT>();
                        if want > 8192 {
                            return Err(error.into());
                        }
                        self.move_rect_scratch
                            .resize(want, DXGI_OUTDUPL_MOVE_RECT::default());
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        };

        let total = dirty_count + move_count;
        if self.dirty_rect_scratch.len() < total {
            self.dirty_rect_scratch.resize(total, RECT::default());
        }
        for i in 0..move_count {
            self.dirty_rect_scratch[dirty_count + i] = self.move_rect_scratch[i].DestinationRect;
        }
        Ok(total)
    }

    /// Copies the complete current texture into a newly allocated emit buffer.
    /// This is the cold path used when no recyclable previous emission exists.
    fn copy_full(&mut self, texture: &ID3D11Texture2D, emit: &mut [u8]) -> Result<()> {
        let staging = self.ensure_staging()?;
        unsafe {
            let _guard = self.device.lock_context();
            let context = self.device.context();
            context.CopySubresourceRegion(&staging, 0, 0, 0, 0, texture, 0, None);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let src = mapped.pData as *const u8;
            let row_pitch = mapped.RowPitch as usize;
            let width = self.width as usize;
            let height = self.height as usize;
            let src_len = row_pitch
                .saturating_mul(height.saturating_sub(1))
                .saturating_add(width * 4);
            let src_slice = std::slice::from_raw_parts(src, src_len);
            copy_bgra_region(
                src_slice,
                row_pitch,
                width,
                CopyBounds {
                    left: 0,
                    top: 0,
                    right: width,
                    bottom: height,
                },
                emit,
                None,
            );
            context.Unmap(&staging, 0);
        }
        Ok(())
    }

    /// Extracts dirty-region bytes from a complete frame into `entry` for
    /// future recycled buffers. The rectangles are clipped the same way as
    /// `copy_dirty`.
    fn frame_patches(&self, rect_count: usize, frame: &[u8], entry: &mut PatchEntry) {
        let width = self.width as usize;
        let height = self.height as usize;
        let rects = &self.dirty_rect_scratch[..rect_count];
        entry.reserve_regions(rects, width, height);
        for rect in rects {
            let left = (rect.left.max(0) as usize).min(width);
            let right = (rect.right.max(0) as usize).min(width);
            let top = (rect.top.max(0) as usize).min(height);
            let bottom = (rect.bottom.max(0) as usize).min(height);
            if left >= right || top >= bottom {
                continue;
            }
            let cols = (right - left) * 4;
            let before = entry.bytes.len();
            if left == 0 && right == width {
                let start = top * width * 4;
                let len = (bottom - top) * width * 4;
                entry.bytes.extend_from_slice(&frame[start..start + len]);
            } else {
                for y in top..bottom {
                    let start = (y * width + left) * 4;
                    entry.bytes.extend_from_slice(&frame[start..start + cols]);
                }
            }
            let clipped = RECT {
                left: left as i32,
                top: top as i32,
                right: right as i32,
                bottom: bottom as i32,
            };
            entry.rects.push((clipped, entry.bytes.len() - before));
        }
    }

    /// Copies each dirty rect GPU→staging (sub-resource copies, so only dirty
    /// data crosses the bus), then copies native BGRA once into the emit
    /// buffer. When `patch_entry` is `Some`, the rect bytes are appended into
    /// its pooled contiguous buffer so future recycled buffers can catch up
    /// with zero per-frame heap allocations.
    fn copy_dirty(
        &mut self,
        texture: &ID3D11Texture2D,
        rect_count: usize,
        emit: &mut [u8],
        mut patch_entry: Option<&mut PatchEntry>,
    ) -> Result<()> {
        let staging = self.ensure_staging()?;
        let rects = &self.dirty_rect_scratch[..rect_count];
        if let Some(entry) = patch_entry.as_deref_mut() {
            entry.reserve_regions(rects, self.width as usize, self.height as usize);
        }
        unsafe {
            let _guard = self.device.lock_context();
            let context = self.device.context();
            for rect in rects {
                if rect.right <= rect.left || rect.bottom <= rect.top {
                    continue;
                }
                let region = D3D11_BOX {
                    left: rect.left as u32,
                    top: rect.top as u32,
                    right: rect.right as u32,
                    bottom: rect.bottom as u32,
                    front: 0,
                    back: 1,
                };
                context.CopySubresourceRegion(
                    &staging,
                    0,
                    rect.left as u32,
                    rect.top as u32,
                    0,
                    texture,
                    0,
                    Some(&region),
                );
            }
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let src = mapped.pData as *const u8;
            let row_pitch = mapped.RowPitch as usize;
            let width = self.width as usize;
            let height = self.height as usize;
            let src_len = row_pitch
                .saturating_mul(height.saturating_sub(1))
                .saturating_add(width * 4);
            let src_slice = std::slice::from_raw_parts(src, src_len);
            for rect in rects {
                let left = (rect.left.max(0) as usize).min(width);
                let right = (rect.right.max(0) as usize).min(width);
                let top = (rect.top.max(0) as usize).min(height);
                let bottom = (rect.bottom.max(0) as usize).min(height);
                if left >= right || top >= bottom {
                    continue;
                }
                let bounds = CopyBounds {
                    left,
                    top,
                    right,
                    bottom,
                };
                if let Some(entry) = patch_entry.as_deref_mut() {
                    let before = entry.bytes.len();
                    copy_bgra_region(
                        src_slice,
                        row_pitch,
                        width,
                        bounds,
                        emit,
                        Some(&mut entry.bytes),
                    );
                    let clipped = RECT {
                        left: left as i32,
                        top: top as i32,
                        right: right as i32,
                        bottom: bottom as i32,
                    };
                    entry.rects.push((clipped, entry.bytes.len() - before));
                } else {
                    copy_bgra_region(src_slice, row_pitch, width, bounds, emit, None);
                }
            }
            context.Unmap(&staging, 0);
            Ok(())
        }
    }
}

#[derive(Clone, Copy)]
struct CopyBounds {
    left: usize,
    top: usize,
    right: usize,
    bottom: usize,
}

/// Copies a BGRA rectangle from a mapped D3D11 staging buffer into `emit` and
/// optionally appends the exact same bytes into `patch_out` in a single pass
/// while each row is still hot in L1 cache. Uses a single contiguous `memcpy`
/// when a full-width region has matching pitch.
#[inline]
fn copy_bgra_region(
    src: &[u8],
    src_pitch: usize,
    width: usize,
    bounds: CopyBounds,
    emit: &mut [u8],
    mut patch_out: Option<&mut Vec<u8>>,
) {
    let CopyBounds {
        left,
        top,
        right,
        bottom,
    } = bounds;
    if left >= right || top >= bottom {
        return;
    }
    let row_bytes = (right - left) * 4;
    let frame_row_bytes = width * 4;
    if left == 0 && right == width && src_pitch == frame_row_bytes {
        let start = top * frame_row_bytes;
        let len = (bottom - top) * frame_row_bytes;
        let band = &src[start..start + len];
        emit[start..start + len].copy_from_slice(band);
        if let Some(out) = patch_out {
            out.extend_from_slice(band);
        }
        return;
    }
    for y in top..bottom {
        let src_start = y * src_pitch + left * 4;
        let src_row = &src[src_start..src_start + row_bytes];
        let dst_start = (y * width + left) * 4;
        emit[dst_start..dst_start + row_bytes].copy_from_slice(src_row);
        if let Some(out) = patch_out.as_deref_mut() {
            out.extend_from_slice(src_row);
        }
    }
}

/// Starts a DXGI duplication capture loop for `monitor`. Returns the latest
/// frame slot and the owning thread; mirrors `linux_damage::start`. On failure
/// the caller falls back to the xcap recorder path.
pub(super) fn start(
    monitor: &Monitor,
    stats: Arc<PipelineStats>,
    gpu_requested: bool,
) -> Result<(Arc<LatestFrame>, JoinHandle<()>)> {
    // xcap encodes the raw HMONITOR pointer in `id()`.
    let h_monitor_raw = monitor.id()? as usize;
    let h_monitor = HMONITOR(h_monitor_raw as *mut _);
    // Prove the duplication can be created on this thread before spawning —
    // failure here takes the xcap fallback instead of a dead capture thread.
    let dup = Duplication::new(h_monitor, gpu_requested)?;
    let latest = Arc::new(LatestFrame {
        stats,
        ..Default::default()
    });
    let slot = Arc::downgrade(&latest);
    let thread = std::thread::Builder::new()
        .name("nanoctl-dxgi-capture".to_owned())
        .spawn(move || {
            run(h_monitor_raw, dup, slot.clone());
            if let Some(latest) = slot.upgrade() {
                latest.finished.store(true, Ordering::Release);
                latest.ready.notify_one();
            }
        })
        .context("DXGI capture thread could not start")?;
    Ok((latest, thread))
}

const RESUME_GAP: Duration = Duration::from_secs(2);

fn capture_loop_resumed(previous_loop: Instant, loop_started: Instant) -> bool {
    loop_started.duration_since(previous_loop) >= RESUME_GAP
}

fn is_recoverable_dxgi_error(code: HRESULT) -> bool {
    matches!(
        code,
        DXGI_ERROR_ACCESS_LOST
            | DXGI_ERROR_ACCESS_DENIED
            | DXGI_ERROR_SESSION_DISCONNECTED
            | DXGI_ERROR_DEVICE_HUNG
            | DXGI_ERROR_DEVICE_REMOVED
            | DXGI_ERROR_DEVICE_RESET
    )
}

fn recreate_bounded(
    h_monitor: HMONITOR,
    dup: &mut Option<Duplication>,
    budget: &mut DxgiRecoveryBudget,
    gpu_requested: bool,
    keep_device: Option<Arc<GpuDevice>>,
) -> bool {
    // Windows allows only one duplication of an output. Release the stale COM
    // objects before opening their replacement; creating the replacement first
    // makes every recovery fail with DuplicateOutput/access-denied.
    drop(dup.take());
    let Some(delay) = budget.next_recovery_delay() else {
        return false;
    };
    std::thread::sleep(delay);
    let next = match keep_device {
        Some(device) => {
            // D3D11 can postpone releasing the old session while its device lives.
            {
                let _guard = device.lock_context();
                unsafe { device.context().Flush() };
            }
            Duplication::on_device(h_monitor, gpu_requested, device)
        }
        None => Duplication::new(h_monitor, gpu_requested),
    };
    match next {
        Ok(next) => {
            *dup = Some(next);
        }
        Err(recreate_error) => {
            tracing::warn!("DXGI duplication recreate failed: {recreate_error:#}");
        }
    }
    true
}

fn run(h_monitor_raw: usize, dup: Duplication, slot: Weak<LatestFrame>) {
    #[cfg(windows)]
    let _mmcss = crate::media::register_mmcss();
    let h_monitor = HMONITOR(h_monitor_raw as *mut _);
    let gpu_requested = dup.gpu_requested;
    let mut dup = Some(dup);
    let _composed = crate::labs::active()
        .contains(crate::labs::GENERATED_FRAMES)
        .then(|| {
            super::composed_flip::ComposedFlip::on(h_monitor)
                .inspect_err(|error| tracing::warn!(%error, "cannot keep the game on the desktop"))
                .ok()
        });
    // A process/system suspend can invalidate the desktop-duplication session
    // without returning ACCESS_LOST: after resume AcquireNextFrame only times
    // out. The same silent death happens after some desktop composition events
    // (observed: opening certain legacy windows): the session keeps timing out
    // while the real desktop changes underneath. Timeouts alone are normal on
    // a static desktop, but a session that delivers nothing for seconds at a
    // time is indistinguishable from a dead one, so rebuild it on sustained
    // starvation. On an idle desktop that costs one full frame every few seconds.
    // Keep the GPU device for these rebuilds: a new one also restarts the
    // encoder, and its opening keyframe visibly drops the picture quality.
    let mut previous_loop = Instant::now();
    let mut starvation_since: Option<Instant> = None;
    let mut recovery_budget = DxgiRecoveryBudget::default();
    let mut quiet = QuietRebuild::default();
    let mut foreground = ForegroundChange::default();
    let mut next_sample = previous_loop;
    let mut captured_at = None;
    loop {
        let Some(latest) = slot.upgrade() else {
            return;
        };
        if latest.stopped.load(Ordering::Acquire) {
            return;
        }
        let loop_started = Instant::now();
        let resumed = capture_loop_resumed(previous_loop, loop_started);
        previous_loop = loop_started;
        if dup.is_none()
            && !recreate_bounded(
                h_monitor,
                &mut dup,
                &mut recovery_budget,
                gpu_requested,
                None,
            )
        {
            tracing::warn!("DXGI duplication recovery failed repeatedly; capture thread exiting");
            return;
        }
        if dup.is_none() {
            continue;
        }
        if dup.as_ref().is_some_and(|active| !active.is_current()) {
            // Display topology, mode, or HDR state changed: rebuild immediately
            // rather than waiting for AcquireNextFrame starvation.
            foreground.clear();
            starvation_since = None;
            if !recreate_bounded(
                h_monitor,
                &mut dup,
                &mut recovery_budget,
                gpu_requested,
                None,
            ) {
                tracing::warn!(
                    "DXGI duplication recovery failed repeatedly after factory invalidation; capture thread exiting"
                );
                return;
            }
            continue;
        }
        if loop_started >= next_sample {
            next_sample = loop_started + Duration::from_millis(100);
            // These borrowed handles are only compared, never dereferenced.
            let window = unsafe { GetForegroundWindow() };
            let on_display = !window.0.is_null()
                && unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONULL) } == h_monitor;
            foreground.observe(loop_started, window.0 as usize, on_display);
        }
        if dup.as_ref().is_some_and(|active| active.on_demand) {
            latest.gate.wait(captured_at);
        }
        let acquire_started = Instant::now();
        let (acquired, emit_gen) = {
            let active = dup.as_mut().expect("duplication checked above");
            let acquired = active.acquire(100, &latest);
            (acquired, active.emit_gen)
        };
        let resumed = resumed || capture_loop_resumed(acquire_started, Instant::now());
        match acquired {
            Ok(Some((frame, dirty, gpu, mapped))) => {
                captured_at = Some(Instant::now());
                foreground.clear();
                quiet.record_frame();
                recovery_budget.record_healthy_capture();
                starvation_since = None;
                // Backend-verified change: producer skips the memcmp.
                if !latest.replace_hint_gpu(
                    frame,
                    super::PixelFormat::Bgra,
                    Some(true),
                    emit_gen,
                    Some(dirty),
                    gpu,
                    mapped,
                ) {
                    return;
                }
            }
            Ok(None) => {
                // A static desktop need not produce frames. A clean timeout
                // proves health only while the factory is still current.
                if dup.as_ref().is_some_and(Duplication::is_current) {
                    recovery_budget.record_healthy_capture();
                }
                let switched = foreground.stalled(Instant::now());
                let starved = switched
                    || match starvation_since {
                        Some(since) => since.elapsed() >= Duration::from_secs(3),
                        None => {
                            starvation_since = Some(Instant::now());
                            false
                        }
                    };
                // Give the existing session one acquire after a resume: if
                // the compositor can still deliver accumulated changes, no
                // rebuild is needed. The stale post-suspend session observed
                // in cycle 48 only timed out, so a timeout here is the safe
                // signal to replace it. Sustained starvation is treated the
                // same way: a live session on a changing desktop never goes
                // seconds without a frame.
                let keep_device = dup
                    .as_ref()
                    .filter(|_| starved && !resumed)
                    .map(|active| active.device.clone())
                    .filter(|device| quiet.keep_device(device.check_health().is_ok()));
                if (resumed || starved)
                    && !recreate_bounded(
                        h_monitor,
                        &mut dup,
                        &mut recovery_budget,
                        gpu_requested,
                        keep_device,
                    )
                {
                    tracing::warn!(
                        "DXGI duplication recovery failed repeatedly; capture thread exiting"
                    );
                    return;
                }
                if switched {
                    tracing::debug!("requested DXGI recovery after foreground change");
                }
                if starved || resumed {
                    foreground.clear();
                    // The rebuild restarts the starvation clock either way: a
                    // healthy fresh session delivers its initial frame, and a
                    // failing one must not be rebuilt every 100ms.
                    starvation_since = None;
                }
            }
            Err(error) => {
                let recoverable = error
                    .downcast_ref::<windows::core::Error>()
                    .is_some_and(|e| is_recoverable_dxgi_error(e.code()));
                if !recoverable {
                    tracing::warn!(%error, "DXGI duplication capture ended");
                    return;
                }
                // Desktop switch, UAC/secure desktop, mode change, or GPU TDR:
                // rebuild the duplication and D3D11 device.
                foreground.clear();
                starvation_since = None;
                if !recreate_bounded(
                    h_monitor,
                    &mut dup,
                    &mut recovery_budget,
                    gpu_requested,
                    None,
                ) {
                    tracing::warn!(
                        "DXGI duplication recovery failed repeatedly; capture thread exiting"
                    );
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use windows::Win32::Graphics::Gdi::HMONITOR;

    #[test]
    fn a_quiet_rebuild_captures_again_on_the_same_device() {
        let Some(h_monitor) = Monitor::all()
            .ok()
            .and_then(|monitors| monitors.first().and_then(|monitor| monitor.id().ok()))
            .map(|id| HMONITOR(id as usize as *mut _))
        else {
            eprintln!("skipped: no display");
            return;
        };
        let first = match Duplication::new(h_monitor, false) {
            Ok(first) => first,
            Err(error) => {
                eprintln!("skipped: desktop duplication is unavailable: {error:#}");
                return;
            }
        };
        let device = first.device.clone();
        let latest = LatestFrame::default();
        let mut dup = Some(first);
        for rebuild in 0..5 {
            let mut budget = DxgiRecoveryBudget::default();
            assert!(recreate_bounded(
                h_monitor,
                &mut dup,
                &mut budget,
                false,
                Some(device.clone()),
            ));
            let active = dup.as_mut().expect("rebuild on the same device");
            assert!(Arc::ptr_eq(&active.device, &device));
            let deadline = Instant::now() + Duration::from_secs(5);
            while active.acquire(100, &latest).unwrap().is_none() {
                assert!(Instant::now() < deadline, "rebuild {rebuild} sent no frame");
            }
        }
        eprintln!("captured after 5 rebuilds on one device");
    }

    static NEXT_TEST_OUTPUT: AtomicUsize = AtomicUsize::new(0x7000_0000);

    fn test_monitor() -> HMONITOR {
        HMONITOR(NEXT_TEST_OUTPUT.fetch_add(0x10, Ordering::Relaxed) as *mut _)
    }

    fn replay_patches_for_test(width: u32, buf_gen: u64, log: &PatchLog, buf: &mut [u8]) {
        replay_patch_log(width, buf_gen, log, buf, &[]);
    }

    #[test]
    fn split_gpu_copy_preserves_crossing_rectangles_and_full_refreshes() {
        let full = DirtyRect {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2160,
        };
        let game = DirtyRect {
            left: 40,
            top: 40,
            right: 1960,
            bottom: 1120,
        };
        let overlay = DirtyRect {
            left: 3500,
            top: 1900,
            ..full
        };
        let mut pending = SurfaceDamage::from_rects(&[game], full, true);
        pending.accumulate(&SurfaceDamage::from_rects(&[overlay], full, true));
        assert!(pending.regions(full).eq([game, overlay]));

        // Both explicit full-screen motion and missing damage metadata
        // override a partial update on a held surface.
        for refresh in [&[full][..], &[]] {
            let mut pending = SurfaceDamage::from_rects(&[overlay], full, true);
            pending.accumulate(&SurfaceDamage::from_rects(refresh, full, true));
            assert!(pending.regions(full).next().is_none());
        }
    }

    #[test]
    fn reused_gpu_surface_includes_damage_while_held_by_encoder() -> Result<()> {
        let Ok(device) = GpuDevice::create() else {
            return Ok(());
        };
        let source = device.create_texture(640, 320, DXGI_FORMAT_B8G8R8A8_UNORM, 0)?;
        for (enabled, split, expected_pixels) in [
            (false, false, 640 * 320),
            (true, false, 599 * 306),
            (true, true, 3),
        ] {
            let mut pool = Vec::new();
            let mut pixels = vec![37u8; 640 * 320 * 4];
            let mut held = None;
            for (i, (x, y)) in [(2, 1), (12, 4), (610, 8), (18, 309)]
                .into_iter()
                .enumerate()
            {
                let offset = ((y * 640 + x) * 4) as usize;
                pixels[offset] = 100 + i as u8;
                {
                    let _guard = device.lock_context();
                    unsafe {
                        device.context().UpdateSubresource(
                            &source,
                            0,
                            None,
                            pixels.as_ptr().cast(),
                            640 * 4,
                            0,
                        );
                    }
                }
                if i == 3 {
                    drop(held.take());
                }
                let dirty = DirtyRect {
                    left: x,
                    top: y,
                    right: x + 1,
                    bottom: y + 1,
                };
                let (frame, bytes) = copy_gpu_frame(
                    &mut pool,
                    &device,
                    (640, 320),
                    &source,
                    enabled.then_some(&[dirty]),
                    split,
                )?;
                assert_eq!(frame.read_pixels()?, pixels);
                if i == 0 {
                    held = Some(frame);
                } else if i == 3 {
                    assert!(Arc::ptr_eq(&frame, &pool[0].frame));
                    assert_eq!(bytes, expected_pixels * 4);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn real_gpu_capture_exposes_pixels_or_cpu_fallback() {
        let Some(monitor) = Monitor::all()
            .ok()
            .and_then(|monitors| monitors.into_iter().next())
        else {
            return;
        };
        let stats = Arc::new(PipelineStats::default());
        let Ok((latest, thread)) = start(&monitor, stats, true) else {
            return;
        };
        let acquired = latest.take(Duration::from_secs(3));
        latest.stopped.store(true, Ordering::Release);
        let _ = thread.join();
        let Ok((captured, _)) = acquired else {
            return;
        };
        if let Some(gpu) = captured.gpu.as_deref() {
            assert_eq!(
                gpu.dimensions(),
                (captured.frame.width, captured.frame.height)
            );
            assert!(captured.frame.raw.is_empty());
            assert_eq!(
                gpu.read_pixels().unwrap().len(),
                captured.frame.width as usize * captured.frame.height as usize * 4
            );
        } else {
            assert_eq!(
                captured.cpu_pixels().len(),
                captured.frame.width as usize * captured.frame.height as usize * 4
            );
        }
    }

    #[test]
    fn output_permit_rejects_overlapping_try_acquire() {
        let monitor = test_monitor();
        let first = OutputPermit::try_acquire(monitor).expect("first permit");
        assert!(OutputPermit::try_acquire(monitor).is_err());
        drop(first);
        assert!(OutputPermit::try_acquire(monitor).is_ok());
    }

    #[test]
    fn output_permit_waits_for_release() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let monitor = test_monitor();
        let first = OutputPermit::try_acquire(monitor).expect("first permit");
        let released = Arc::new(AtomicBool::new(false));
        let released_flag = Arc::clone(&released);
        let started = Instant::now();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            released_flag.store(true, Ordering::Release);
            drop(first);
        });
        let second = OutputPermit::acquire(monitor).expect("second permit");
        assert!(released.load(Ordering::Acquire));
        assert!(started.elapsed() >= Duration::from_millis(40));
        drop(second);
        releaser.join().expect("releaser thread");
    }

    #[test]
    fn resume_detection_ignores_normal_static_capture_cadence() {
        let start = Instant::now();
        assert!(!capture_loop_resumed(start, start));
        assert!(!capture_loop_resumed(
            start,
            start + Duration::from_millis(100)
        ));
        assert!(!capture_loop_resumed(
            start,
            start + RESUME_GAP - Duration::from_millis(1)
        ));
    }

    #[test]
    fn resume_detection_catches_process_or_system_suspend() {
        let start = Instant::now();
        assert!(capture_loop_resumed(start, start + RESUME_GAP));
        assert!(capture_loop_resumed(start, start + Duration::from_secs(7)));
    }

    #[test]
    fn patch_replay_skips_generations_already_in_recycled_buffer() {
        let first = RECT {
            left: 0,
            top: 0,
            right: 1,
            bottom: 1,
        };
        let second = RECT {
            left: 1,
            top: 0,
            right: 2,
            bottom: 1,
        };
        let mut log = PatchLog::new();
        log.push_back(PatchEntry {
            emit_gen: 1,
            rects: vec![(first, 4)],
            bytes: vec![10, 0, 0, 255],
        });
        log.push_back(PatchEntry {
            emit_gen: 2,
            rects: vec![(second, 4)],
            bytes: vec![30, 0, 0, 255],
        });
        // The recycled generation-2 buffer already has generation 2's first-pixel
        // contents. Replaying generation 1 must not overwrite them merely because
        // generation 2 touched a different rectangle.
        let mut buf = vec![20, 0, 0, 255, 30, 0, 0, 255];
        replay_patches_for_test(2, 2, &log, &mut buf);
        assert_eq!(buf, [20, 0, 0, 255, 30, 0, 0, 255]);
    }

    #[test]
    fn replay_skips_covered_pixels_but_keeps_partial_overlaps_and_gaps() {
        let row = |left, right| RECT {
            left,
            top: 0,
            right,
            bottom: 1,
        };
        let log = PatchLog::from([PatchEntry {
            emit_gen: 1,
            rects: vec![(row(0, 2), 8), (row(2, 4), 8), (row(4, 5), 4)],
            bytes: [vec![1; 8], vec![2; 8], vec![3; 4]].concat(),
        }]);
        let dirty = clip_dirty_rects(6, 1, &[row(0, 3), row(5, 6)]);
        let mut buf = [0; 24];
        let mut baseline = buf;
        assert_eq!(replay_patch_log(6, 0, &log, &mut baseline, &[]), 0);
        assert_eq!(replay_patch_log(6, 0, &log, &mut buf, &dirty), 8);
        assert_eq!(buf[..8], [0; 8]);
        assert_eq!(buf[8..16], [2; 8]);
        assert_eq!(buf[16..20], [3; 4]);
        assert_eq!(buf[20..], [0; 4]);
        for rect in dirty {
            let range = rect.left as usize * 4..rect.right as usize * 4;
            baseline[range.clone()].fill(9);
            buf[range].fill(9);
        }
        assert_eq!(buf, baseline);
    }

    #[test]
    fn shifted_patch_edges_match_full_replay_after_current_update() {
        let width = 224;
        let height = 192;
        let patch = |left, top| RECT {
            left,
            top,
            right: left + 160,
            bottom: top + 144,
        };
        let mut log = PatchLog::new();
        let len = 160 * 144 * 4;
        for generation in 1..=3 {
            let rect = patch(10 + generation * 6, 32 - generation * 4);
            log.push_back(PatchEntry {
                emit_gen: generation as u64,
                rects: vec![(rect, len)],
                bytes: (0..len)
                    .map(|i| (i / 7 + generation as usize) as u8)
                    .collect(),
            });
        }
        let mut full = vec![0; width * height * 4];
        replay_patch_log(width as u32, 0, &log, &mut full, &[]);
        for (x, y) in [(12, 12), (32, 32), (14, 30), (30, 14), (22, 24)] {
            let dirty = clip_dirty_rects(width as u32, height as u32, &[patch(x, y)]);
            let mut actual = vec![0; full.len()];
            let mut expected = full.clone();
            let skipped = replay_patch_log(width as u32, 0, &log, &mut actual, &dirty);
            assert!(skipped > len as u64 * 2);
            for row in y as usize..y as usize + 144 {
                let start = (row * width + x as usize) * 4;
                actual[start..start + 640].fill(42);
                expected[start..start + 640].fill(42);
            }
            assert!(actual == expected, "mismatch at ({x}, {y})");
        }
    }

    #[test]
    fn patch_replay_preserves_newest_overlapping_pixels() {
        let rect = RECT {
            left: 0,
            top: 0,
            right: 1,
            bottom: 1,
        };
        let mut log = PatchLog::new();
        log.push_back(PatchEntry {
            emit_gen: 1,
            rects: vec![(rect, 4)],
            bytes: vec![10, 0, 0, 255],
        });
        log.push_back(PatchEntry {
            emit_gen: 2,
            rects: vec![(rect, 4)],
            bytes: vec![20, 0, 0, 255],
        });
        let mut buf = vec![0, 0, 0, 255];
        replay_patches_for_test(1, 0, &log, &mut buf);
        assert_eq!(buf, [20, 0, 0, 255]);
    }

    #[test]
    fn recoverable_dxgi_errors_include_access_denied_session_disconnect_and_tdr() {
        for code in [
            DXGI_ERROR_ACCESS_LOST,
            DXGI_ERROR_ACCESS_DENIED,
            DXGI_ERROR_SESSION_DISCONNECTED,
            DXGI_ERROR_DEVICE_HUNG,
            DXGI_ERROR_DEVICE_REMOVED,
            DXGI_ERROR_DEVICE_RESET,
        ] {
            assert!(
                is_recoverable_dxgi_error(code),
                "expected {code:?} to recover"
            );
        }
        assert!(!is_recoverable_dxgi_error(DXGI_ERROR_WAIT_TIMEOUT));
        assert!(!is_recoverable_dxgi_error(HRESULT(0x80070057_u32 as i32)));
    }

    #[test]
    fn copy_bgra_region_matches_two_pass_reference_for_contiguous_and_pitched_buffers() {
        for (width, height, pitch_pad, left, top, right, bottom) in [
            (16usize, 8usize, 0usize, 0, 0, 16, 8),
            (16, 8, 12, 0, 0, 16, 8),
            (16, 8, 0, 2, 1, 14, 7),
            (16, 8, 20, 3, 2, 15, 6),
        ] {
            let pitch = width * 4 + pitch_pad;
            let src: Vec<u8> = (0..pitch * height)
                .map(|i| ((i.wrapping_mul(37) ^ (i >> 2)) & 0xFF) as u8)
                .collect();
            let mut emit_ref = vec![0xAAu8; width * height * 4];
            let mut emit_new = emit_ref.clone();
            let row_bytes = (right - left) * 4;
            for y in top..bottom {
                let s = y * pitch + left * 4;
                let d = (y * width + left) * 4;
                emit_ref[d..d + row_bytes].copy_from_slice(&src[s..s + row_bytes]);
            }
            let mut patch_ref = Vec::with_capacity(row_bytes * (bottom - top));
            for y in top..bottom {
                let d = (y * width + left) * 4;
                patch_ref.extend_from_slice(&emit_ref[d..d + row_bytes]);
            }
            let mut patch_new = Vec::with_capacity(row_bytes * (bottom - top));
            copy_bgra_region(
                &src,
                pitch,
                width,
                CopyBounds {
                    left,
                    top,
                    right,
                    bottom,
                },
                &mut emit_new,
                Some(&mut patch_new),
            );
            assert_eq!(emit_new, emit_ref);
            assert_eq!(patch_new, patch_ref);
        }
    }

    #[test]
    #[ignore = "manual release benchmark for DXGI single-pass dirty-region copy"]
    fn benchmark_dxgi_single_pass_dirty_copy() {
        let cases = [
            (
                "1080p_full_band_with_patch",
                1920usize,
                1080usize,
                0,
                0,
                1920,
                540,
            ),
            (
                "1080p_scroll_window_with_patch",
                1920,
                1080,
                160,
                100,
                1760,
                980,
            ),
            ("1440p_game_hud_with_patch", 2560, 1440, 0, 900, 2560, 1440),
            ("4k_full_frame_no_patch", 3840, 2160, 0, 0, 3840, 2160),
        ];
        for (name, width, height, left, top, right, bottom) in cases {
            let pitch = width * 4;
            let src: Vec<u8> = (0..pitch * height)
                .map(|i| ((i.wrapping_mul(131) ^ (i >> 4)) & 0xFF) as u8)
                .collect();
            let mut emit_old = vec![0u8; width * height * 4];
            let mut emit_new = vec![0u8; width * height * 4];
            let with_patch = !name.contains("no_patch");
            let row_bytes = (right - left) * 4;
            let iters = 120usize;

            let mut old_ns = Vec::with_capacity(iters);
            for _ in 0..iters {
                let start = Instant::now();
                for y in top..bottom {
                    let s = y * pitch + left * 4;
                    let d = (y * width + left) * 4;
                    emit_old[d..d + row_bytes].copy_from_slice(&src[s..s + row_bytes]);
                }
                if with_patch {
                    let mut bytes = Vec::with_capacity(row_bytes * (bottom - top));
                    for y in top..bottom {
                        let d = (y * width + left) * 4;
                        bytes.extend_from_slice(&emit_old[d..d + row_bytes]);
                    }
                    std::hint::black_box(&bytes);
                }
                std::hint::black_box(&emit_old);
                old_ns.push(start.elapsed().as_nanos() as u64);
            }

            let mut new_ns = Vec::with_capacity(iters);
            for _ in 0..iters {
                let start = Instant::now();
                let bounds = CopyBounds {
                    left,
                    top,
                    right,
                    bottom,
                };
                if with_patch {
                    let mut bytes = Vec::with_capacity(row_bytes * (bottom - top));
                    copy_bgra_region(&src, pitch, width, bounds, &mut emit_new, Some(&mut bytes));
                    std::hint::black_box(&bytes);
                } else {
                    copy_bgra_region(&src, pitch, width, bounds, &mut emit_new, None);
                }
                std::hint::black_box(&emit_new);
                new_ns.push(start.elapsed().as_nanos() as u64);
            }
            assert_eq!(emit_old, emit_new);

            old_ns.sort_unstable();
            new_ns.sort_unstable();
            let o_p50 = old_ns[iters / 2] as f64 / 1000.0;
            let o_p95 = old_ns[(iters * 95) / 100] as f64 / 1000.0;
            let n_p50 = new_ns[iters / 2] as f64 / 1000.0;
            let n_p95 = new_ns[(iters * 95) / 100] as f64 / 1000.0;
            eprintln!(
                "DXGI_COPY {name}: old p50={o_p50:.1}us p95={o_p95:.1}us | new p50={n_p50:.1}us p95={n_p95:.1}us | speedup={:.2}x",
                o_p50 / n_p50.max(0.001),
            );
        }
    }

    #[test]
    fn spare_preserves_the_best_patch_and_the_first_full_copy() {
        let mut returned = vec![(3, vec![1; 16]), (9, vec![2; 16]), (6, vec![3; 16])];
        assert_eq!(take_spare(&mut returned, 16, 10), Some(vec![3; 16]));
        assert!(take_spare(&mut returned, 16, 10).is_none());
        assert!(matches!(
            select_recycled_buffer(returned, 16, 10, 10),
            Some(RecycledFrame::DirtyPatchable { buf_gen: 9, .. })
        ));
        let mut resized = vec![(3, vec![1; 16]), (4, vec![2; 32])];
        assert!(take_spare(&mut resized, 32, 10).is_none());
    }

    #[test]
    fn select_recycled_buffer_reuses_allocation_even_when_patch_log_cleared() {
        let frame_len = 1920 * 1080 * 4;
        // Full-screen gaming frame at emit_gen=10 cleared patch_log (log_base = 11).
        // A recycled buffer from emit_gen=9 (9 + 1 < 11) cannot be patch-replayed,
        // so it must still be reused as FullReuse instead of reallocating 8-33 MB.
        let stale = vec![7u8; frame_len];
        let stale_ptr = stale.as_ptr();
        match select_recycled_buffer(vec![(9, stale)], frame_len, 11, 10) {
            Some(RecycledFrame::FullReuse(buf)) => assert_eq!(buf.as_ptr(), stale_ptr),
            _ => panic!("expected FullReuse for stale-gen same-size buffer"),
        }

        // When a patch-eligible buffer exists alongside a stale one, prefer DirtyPatchable.
        let older = vec![1u8; frame_len];
        let newer = vec![2u8; frame_len];
        let newer_ptr = newer.as_ptr();
        match select_recycled_buffer(vec![(5, older), (9, newer)], frame_len, 9, 10) {
            Some(RecycledFrame::DirtyPatchable { buf_gen, buf }) => {
                assert_eq!(buf_gen, 9);
                assert_eq!(buf.as_ptr(), newer_ptr);
            }
            _ => panic!("expected DirtyPatchable for in-range buffer"),
        }

        // Wrong-size buffers after a mode change are never reused.
        let wrong_size = vec![0u8; 1280 * 720 * 4];
        assert!(select_recycled_buffer(vec![(10, wrong_size)], frame_len, 10, 10).is_none());
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --manifest-path crates/nanoctl-agent/Cargo.toml --features media benchmark_dxgi_fullscreen_buffer_reuse -- --ignored --nocapture --test-threads=1"]
    fn benchmark_dxgi_fullscreen_buffer_reuse() {
        for (label, width, height, frames) in [
            ("1080p60 full-screen gaming", 1920usize, 1080usize, 120usize),
            ("4K60 full-screen gaming", 3840usize, 2160usize, 60usize),
        ] {
            let frame_len = width * height * 4;
            let src = vec![0x5Au8; frame_len];

            // Baseline: full-screen gaming cleared patch_log -> vec![0; frame_len] + copy every frame
            let t_alloc = Instant::now();
            let mut alloc_sum = 0u64;
            for _ in 0..frames {
                let mut buf = vec![0u8; frame_len];
                buf.copy_from_slice(&src);
                alloc_sum += u64::from(std::hint::black_box(buf[frame_len - 1]));
            }
            let alloc_ms = t_alloc.elapsed().as_secs_f64() * 1000.0;

            // Candidate: FullReuse recycles the backing allocation (0 VirtualAlloc + 0 zero-fill)
            let t_reuse = Instant::now();
            let mut reuse_sum = 0u64;
            let mut recycled = Some(vec![0u8; frame_len]);
            for _ in 0..frames {
                let mut buf = match select_recycled_buffer(
                    recycled.take().map(|b| (9, b)).into_iter().collect(),
                    frame_len,
                    11,
                    10,
                ) {
                    Some(RecycledFrame::FullReuse(b)) => b,
                    _ => unreachable!(),
                };
                buf.copy_from_slice(&src);
                reuse_sum += u64::from(std::hint::black_box(buf[frame_len - 1]));
                recycled = Some(buf);
            }
            let reuse_ms = t_reuse.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(alloc_sum, reuse_sum);

            eprintln!(
                "[dxgi-reuse] {label} ({frames} frames): alloc+copy={:.2}ms/frame reuse+copy={:.2}ms/frame speedup={:.2}x (saved {:.2}ms/frame)",
                alloc_ms / frames as f64,
                reuse_ms / frames as f64,
                alloc_ms / reuse_ms.max(1e-6),
                (alloc_ms - reuse_ms) / frames as f64,
            );
        }
    }

    #[test]
    fn growing_dirty_band_remains_reusable() {
        let mut entry = PatchEntry::default();
        let mut pool = Vec::new();
        for bottom in [60, 70] {
            let rect = RECT {
                left: -1,
                top: 0,
                right: 110,
                bottom,
            };
            entry.reserve_regions(&[rect], 100, 100);
            assert!(entry.bytes.capacity() >= bottom as usize * 400);
            let buffer = entry.bytes.as_ptr();
            recycle_patch_entry(&mut pool, entry, 40000);
            assert_eq!(pool.len(), 1);
            entry = take_patch_entry(&mut pool);
            assert_eq!(buffer, entry.bytes.as_ptr());
        }
    }

    #[test]
    fn patch_pool_recycles_backing_allocations_and_drops_oversized() {
        let frame_len = 1920 * 1080 * 4;
        let mut log = PatchLog::new();
        let mut pool = Vec::with_capacity(MAX_PATCH_LOG_LEN);
        let rect = RECT {
            left: 0,
            top: 0,
            right: 64,
            bottom: 64,
        };
        let mut first_ptr = std::ptr::null();
        for emit_gen in 1..=(MAX_PATCH_LOG_LEN as u64 + 1) {
            let mut entry = take_patch_entry(&mut pool);
            entry.emit_gen = emit_gen;
            entry.bytes.resize(64 * 64 * 4, emit_gen as u8);
            entry.rects.push((rect, 64 * 64 * 4));
            if emit_gen == 1 {
                first_ptr = entry.bytes.as_ptr();
            }
            push_patch_entry(&mut log, &mut pool, entry, frame_len);
        }
        assert_eq!(log.len(), MAX_PATCH_LOG_LEN);
        assert_eq!(pool.len(), 1);
        let recycled = take_patch_entry(&mut pool);
        assert_eq!(recycled.bytes.as_ptr(), first_ptr);
        assert!(recycled.bytes.is_empty());
        assert!(recycled.rects.is_empty());

        // Oversized entry after monitor resolution shrink is dropped, not pooled.
        let mut oversized = PatchEntry::default();
        oversized.bytes.reserve(frame_len + 4096);
        recycle_patch_entry(&mut pool, oversized, frame_len);
        assert!(pool.is_empty());
    }

    #[test]
    fn replay_patch_log_handles_full_width_and_multi_subrect_entries() {
        let width = 8u32;
        let height = 4u32;
        let mut buf = vec![0u8; (width * height * 4) as usize];
        let full_band = RECT {
            left: 0,
            top: 1,
            right: 8,
            bottom: 3,
        };
        let sub_rect = RECT {
            left: 2,
            top: 2,
            right: 5,
            bottom: 4,
        };
        let full_len = 8 * 2 * 4;
        let sub_len = 3 * 2 * 4;
        let mut bytes = Vec::with_capacity(full_len + sub_len);
        bytes.extend(std::iter::repeat_n(0x11u8, full_len));
        bytes.extend(std::iter::repeat_n(0x22u8, sub_len));
        let mut log = PatchLog::new();
        log.push_back(PatchEntry {
            emit_gen: 1,
            rects: vec![(full_band, full_len), (sub_rect, sub_len)],
            bytes,
        });
        replay_patch_log(width, 0, &log, &mut buf, &[]);
        // Row 0 untouched
        assert!(buf[..8 * 4].iter().all(|&b| b == 0));
        // Row 1 fully 0x11
        assert!(buf[8 * 4..16 * 4].iter().all(|&b| b == 0x11));
        // Row 2: cols 0..2 are 0x11, cols 2..5 overwritten to 0x22, cols 5..8 are 0x11
        let row2 = &buf[16 * 4..24 * 4];
        assert!(row2[..2 * 4].iter().all(|&b| b == 0x11));
        assert!(row2[2 * 4..5 * 4].iter().all(|&b| b == 0x22));
        assert!(row2[5 * 4..].iter().all(|&b| b == 0x11));
        // Row 3: cols 2..5 are 0x22, rest 0
        let row3 = &buf[24 * 4..32 * 4];
        assert!(row3[..2 * 4].iter().all(|&b| b == 0));
        assert!(row3[2 * 4..5 * 4].iter().all(|&b| b == 0x22));
        assert!(row3[5 * 4..].iter().all(|&b| b == 0));
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --manifest-path crates/nanoctl-agent/Cargo.toml --features media benchmark_dxgi_patch_log_pooling -- --ignored --nocapture --test-threads=1"]
    fn benchmark_dxgi_patch_log_pooling() {
        let cases: &[(&str, usize, usize, &[RECT])] = &[
            (
                "1080p windowed gaming (50% dirty)",
                1920,
                1080,
                &[RECT {
                    left: 160,
                    top: 90,
                    right: 1760,
                    bottom: 765,
                }],
            ),
            (
                "1080p IDE/browser scroll (full-width band)",
                1920,
                1080,
                &[RECT {
                    left: 0,
                    top: 120,
                    right: 1920,
                    bottom: 920,
                }],
            ),
            (
                "1440p windowed gaming (50% dirty)",
                2560,
                1440,
                &[RECT {
                    left: 200,
                    top: 120,
                    right: 2360,
                    bottom: 975,
                }],
            ),
            (
                "4K windowed gaming / video (50% dirty)",
                3840,
                2160,
                &[RECT {
                    left: 0,
                    top: 160,
                    right: 3840,
                    bottom: 1240,
                }],
            ),
            (
                "4K multi-rect HUD (16 dirty rects)",
                3840,
                2160,
                &[
                    RECT {
                        left: 0,
                        top: 0,
                        right: 960,
                        bottom: 270,
                    },
                    RECT {
                        left: 960,
                        top: 0,
                        right: 1920,
                        bottom: 270,
                    },
                    RECT {
                        left: 1920,
                        top: 0,
                        right: 2880,
                        bottom: 270,
                    },
                    RECT {
                        left: 2880,
                        top: 0,
                        right: 3840,
                        bottom: 270,
                    },
                    RECT {
                        left: 0,
                        top: 1890,
                        right: 960,
                        bottom: 2160,
                    },
                    RECT {
                        left: 960,
                        top: 1890,
                        right: 1920,
                        bottom: 2160,
                    },
                    RECT {
                        left: 1920,
                        top: 1890,
                        right: 2880,
                        bottom: 2160,
                    },
                    RECT {
                        left: 2880,
                        top: 1890,
                        right: 3840,
                        bottom: 2160,
                    },
                    RECT {
                        left: 64,
                        top: 400,
                        right: 576,
                        bottom: 656,
                    },
                    RECT {
                        left: 3264,
                        top: 400,
                        right: 3776,
                        bottom: 656,
                    },
                    RECT {
                        left: 64,
                        top: 800,
                        right: 576,
                        bottom: 1056,
                    },
                    RECT {
                        left: 3264,
                        top: 800,
                        right: 3776,
                        bottom: 1056,
                    },
                    RECT {
                        left: 1400,
                        top: 900,
                        right: 2440,
                        bottom: 1156,
                    },
                    RECT {
                        left: 1400,
                        top: 1200,
                        right: 2440,
                        bottom: 1456,
                    },
                    RECT {
                        left: 600,
                        top: 1500,
                        right: 1600,
                        bottom: 1756,
                    },
                    RECT {
                        left: 2240,
                        top: 1500,
                        right: 3240,
                        bottom: 1756,
                    },
                ],
            ),
        ];

        let iters = 120usize;
        for &(label, width, height, rects) in cases {
            let frame_len = width * height * 4;
            let pitch = width * 4;
            let src: Vec<u8> = (0..frame_len)
                .map(|i| ((i.wrapping_mul(131) ^ (i >> 4)) & 0xFF) as u8)
                .collect();
            let mut emit_old = vec![0u8; frame_len];
            let mut emit_new = vec![0u8; frame_len];

            // Baseline: fresh Vec<(RECT, Vec<u8>)> per frame + VecDeque eviction drop
            type LegacyPatch = (RECT, Vec<u8>);
            let mut old_log: std::collections::VecDeque<(u64, Vec<LegacyPatch>)> =
                std::collections::VecDeque::new();
            let mut old_ns = Vec::with_capacity(iters);
            for frame in 0..iters {
                let start = Instant::now();
                let mut patches = Vec::with_capacity(rects.len());
                for rect in rects {
                    let left = rect.left as usize;
                    let right = rect.right as usize;
                    let top = rect.top as usize;
                    let bottom = rect.bottom as usize;
                    let mut bytes = Vec::with_capacity((right - left) * 4 * (bottom - top));
                    copy_bgra_region(
                        &src,
                        pitch,
                        width,
                        CopyBounds {
                            left,
                            top,
                            right,
                            bottom,
                        },
                        &mut emit_old,
                        Some(&mut bytes),
                    );
                    patches.push((*rect, bytes));
                }
                old_log.push_back((frame as u64 + 1, patches));
                while old_log.len() > MAX_PATCH_LOG_LEN {
                    old_log.pop_front();
                }
                std::hint::black_box(&emit_old);
                old_ns.push(start.elapsed().as_nanos() as u64);
            }
            drop(old_log);

            // Candidate: pooled contiguous PatchEntry.
            let mut new_log = PatchLog::new();
            let mut pool = Vec::with_capacity(MAX_PATCH_LOG_LEN);
            // Fill the log before the first eviction.
            for frame in 0..MAX_PATCH_LOG_LEN {
                let mut entry = take_patch_entry(&mut pool);
                entry.emit_gen = frame as u64 + 1;
                entry.reserve_regions(rects, width, height);
                for rect in rects {
                    let left = rect.left as usize;
                    let right = rect.right as usize;
                    let top = rect.top as usize;
                    let bottom = rect.bottom as usize;
                    let before = entry.bytes.len();
                    copy_bgra_region(
                        &src,
                        pitch,
                        width,
                        CopyBounds {
                            left,
                            top,
                            right,
                            bottom,
                        },
                        &mut emit_new,
                        Some(&mut entry.bytes),
                    );
                    entry.rects.push((*rect, entry.bytes.len() - before));
                }
                push_patch_entry(&mut new_log, &mut pool, entry, frame_len);
            }
            let mut new_ns = Vec::with_capacity(iters);
            for frame in 0..iters {
                let start = Instant::now();
                let mut entry = take_patch_entry(&mut pool);
                entry.emit_gen = (frame + MAX_PATCH_LOG_LEN) as u64 + 1;
                entry.reserve_regions(rects, width, height);
                for rect in rects {
                    let left = rect.left as usize;
                    let right = rect.right as usize;
                    let top = rect.top as usize;
                    let bottom = rect.bottom as usize;
                    let before = entry.bytes.len();
                    copy_bgra_region(
                        &src,
                        pitch,
                        width,
                        CopyBounds {
                            left,
                            top,
                            right,
                            bottom,
                        },
                        &mut emit_new,
                        Some(&mut entry.bytes),
                    );
                    entry.rects.push((*rect, entry.bytes.len() - before));
                }
                push_patch_entry(&mut new_log, &mut pool, entry, frame_len);
                std::hint::black_box(&emit_new);
                new_ns.push(start.elapsed().as_nanos() as u64);
            }
            assert_eq!(emit_old, emit_new);

            // Verify bit-exact replay output
            let mut replay_buf = vec![0u8; frame_len];
            let latest_gen = new_log.back().unwrap().emit_gen;
            replay_patch_log(width as u32, latest_gen - 1, &new_log, &mut replay_buf, &[]);
            assert_eq!(replay_buf, emit_new);

            old_ns.sort_unstable();
            new_ns.sort_unstable();
            let o_p50 = old_ns[iters / 2] as f64 / 1000.0;
            let o_p95 = old_ns[(iters * 95) / 100] as f64 / 1000.0;
            let n_p50 = new_ns[iters / 2] as f64 / 1000.0;
            let n_p95 = new_ns[(iters * 95) / 100] as f64 / 1000.0;
            eprintln!(
                "[dxgi-patch-pool] {label}: old p50={o_p50:.1}us p95={o_p95:.1}us | new p50={n_p50:.1}us p95={n_p95:.1}us | p50={:.2}x p95={:.2}x",
                o_p50 / n_p50.max(0.001),
                o_p95 / n_p95.max(0.001),
            );
        }
    }
}
