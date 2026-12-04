#![cfg(target_os = "macos")]
use anyhow::{Result, bail};
use core_foundation::{
    base::{CFType, TCFType},
    boolean::CFBoolean,
    dictionary::CFDictionary,
    number::CFNumber,
    string::CFString,
};
use core_video::pixel_buffer::{
    CVPixelBuffer, CVPixelBufferRef, CVPixelBufferRetain, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
};
use smallvec::SmallVec;
#[cfg(test)]
use std::time::Instant;
use std::{
    collections::HashMap,
    ffi::c_void,
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
};

type OSStatus = i32;
type CFAllocatorRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFStringRef = *const c_void;
type CFTypeRef = *const c_void;
type CFArrayRef = *const c_void;
type CFMutableDictionaryRef = *mut c_void;
type CMFormatDescriptionRef = *mut c_void;
type CMBlockBufferRef = *mut c_void;
type CMSampleBufferRef = *mut c_void;
type VTDecompressionSessionRef = *mut c_void;
type CMVideoCodecType = u32;

// kVTDecodeFrame_EnableAsynchronousDecompression | kVTDecodeFrame_1xRealTimePlayback
const VT_DECODE_FLAGS_REALTIME_ASYNC: u32 = (1 << 0) | (1 << 2);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}
#[repr(C)]
struct CMSampleTimingInfo {
    duration: CMTime,
    presentation_time_stamp: CMTime,
    decode_time_stamp: CMTime,
}
type DecodeCallback =
    extern "C" fn(*mut c_void, *mut c_void, OSStatus, u32, CVPixelBufferRef, CMTime, CMTime);
#[repr(C)]
struct OutputCallbackRecord {
    callback: Option<DecodeCallback>,
    refcon: *mut c_void,
}

type AllocateBlockCallback = extern "C" fn(*mut c_void, usize) -> *mut c_void;
type FreeBlockCallback = extern "C" fn(*mut c_void, *mut c_void, usize);

#[repr(C, packed(4))]
struct CMBlockBufferCustomBlockSource {
    version: u32,
    allocate_block: Option<AllocateBlockCallback>,
    free_block: Option<FreeBlockCallback>,
    refcon: *mut c_void,
}

#[derive(Default)]
struct CompressedBlockPoolState {
    available: Vec<Vec<u8>>,
    available_bytes: usize,
    in_use: HashMap<usize, usize>,
}

#[derive(Default)]
struct CompressedBlockPool {
    state: Mutex<CompressedBlockPoolState>,
}

struct CompressedBlockSource {
    pool: Arc<CompressedBlockPool>,
    callback_ref_pending: AtomicBool,
}

impl CompressedBlockSource {
    /// Safety: `raw` must be the exact raw pointer produced by `Arc::into_raw`
    /// for this `CompressedBlockSource` (preserving `Arc` header provenance),
    /// and must remain valid for the duration of this call.
    unsafe fn take_callback_reference(raw: *const Self) -> Option<Arc<Self>> {
        if unsafe { (*raw).callback_ref_pending.swap(false, Ordering::AcqRel) } {
            // The creation guard keeps this source alive if FreeBlock runs before
            // CMBlockBufferCreateWithMemoryBlock returns an error.
            Some(unsafe { Arc::from_raw(raw) })
        } else {
            None
        }
    }
}

struct CompressedBlockSourceGuard {
    _source: Arc<CompressedBlockSource>,
    raw_callback_ref: *const CompressedBlockSource,
    transferred: bool,
}

impl CompressedBlockSourceGuard {
    fn new(pool: Arc<CompressedBlockPool>) -> Self {
        let source = Arc::new(CompressedBlockSource {
            pool,
            callback_ref_pending: AtomicBool::new(true),
        });
        let raw_callback_ref = Arc::into_raw(source.clone());
        Self {
            _source: source,
            raw_callback_ref,
            transferred: false,
        }
    }

    fn refcon(&self) -> *mut c_void {
        self.raw_callback_ref as *mut c_void
    }

    fn transfer_to_block(mut self) {
        self.transferred = true;
    }
}

impl Drop for CompressedBlockSourceGuard {
    fn drop(&mut self) {
        if !self.transferred {
            drop(unsafe { CompressedBlockSource::take_callback_reference(self.raw_callback_ref) });
        }
    }
}

extern "C" fn allocate_compressed_block(refcon: *mut c_void, size: usize) -> *mut c_void {
    if refcon.is_null() || size == 0 {
        return ptr::null_mut();
    }
    let source = unsafe { &*(refcon as *const CompressedBlockSource) };
    let pool = &source.pool;
    let mut state = match pool.state.lock() {
        Ok(state) => state,
        Err(poisoned) => poisoned.into_inner(),
    };
    let reuse = state
        .available
        .iter()
        .enumerate()
        .filter(|(_, block)| block.capacity() >= size)
        .min_by_key(|(_, block)| block.capacity() - size)
        .map(|(index, _)| index);
    let mut block = reuse.map_or_else(
        || Vec::with_capacity(size),
        |index| {
            let block = state.available.swap_remove(index);
            state.available_bytes -= block.capacity();
            block
        },
    );
    let capacity = block.capacity();
    let ptr = block.as_mut_ptr();
    std::mem::forget(block);
    state.in_use.insert(ptr as usize, capacity);
    ptr.cast()
}

extern "C" fn free_compressed_block(refcon: *mut c_void, doomed: *mut c_void, _size: usize) {
    if refcon.is_null() {
        return;
    }
    let raw = refcon as *const CompressedBlockSource;
    if doomed.is_null() {
        drop(unsafe { CompressedBlockSource::take_callback_reference(raw) });
        return;
    }
    {
        let pool = unsafe { &(*raw).pool };
        let mut state = match pool.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(capacity) = state.in_use.remove(&(doomed as usize)) {
            let block = unsafe { Vec::from_raw_parts(doomed.cast::<u8>(), 0, capacity) };
            const MAX_CACHED_BLOCKS: usize = 12;
            const MAX_CACHED_BLOCK_BYTES: usize = 2 * 1024 * 1024;
            const MAX_CACHED_TOTAL_BYTES: usize = 4 * 1024 * 1024;
            if capacity <= MAX_CACHED_BLOCK_BYTES
                && state.available.len() < MAX_CACHED_BLOCKS
                && state.available_bytes + capacity <= MAX_CACHED_TOTAL_BYTES
            {
                state.available_bytes += capacity;
                state.available.push(block);
            }
        }
    }
    drop(unsafe { CompressedBlockSource::take_callback_reference(raw) });
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        allocator: CFAllocatorRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        format_description_out: *mut CMFormatDescriptionRef,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
        allocator: CFAllocatorRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        extensions: CFDictionaryRef,
        format_description_out: *mut CMFormatDescriptionRef,
    ) -> OSStatus;
    fn CMBlockBufferCreateWithMemoryBlock(
        allocator: CFAllocatorRef,
        memory_block: *mut c_void,
        block_length: usize,
        block_allocator: CFAllocatorRef,
        custom_block_source: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        flags: u32,
        block_buffer_out: *mut CMBlockBufferRef,
    ) -> OSStatus;
    fn CMBlockBufferGetDataPointer(
        destination_buffer: CMBlockBufferRef,
        offset_into_destination: usize,
        length_at_offset_out: *mut usize,
        total_length_out: *mut usize,
        data_pointer_out: *mut *mut u8,
    ) -> OSStatus;
    fn CMSampleBufferGetSampleAttachmentsArray(
        sample_buffer: CMSampleBufferRef,
        create_if_necessary: u8,
    ) -> CFArrayRef;
    static kCMSampleAttachmentKey_DisplayImmediately: CFStringRef;
    fn CMSampleBufferCreate(
        allocator: CFAllocatorRef,
        data_buffer: CMBlockBufferRef,
        data_ready: bool,
        make_data_ready_callback: *const c_void,
        refcon: *mut c_void,
        format_description: CMFormatDescriptionRef,
        sample_count: isize,
        sample_timing_entry_count: isize,
        sample_timing_array: *const CMSampleTimingInfo,
        sample_size_entry_count: isize,
        sample_size_array: *const usize,
        sample_buffer_out: *mut CMSampleBufferRef,
    ) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    fn VTDecompressionSessionCreate(
        allocator: CFAllocatorRef,
        format_description: CMFormatDescriptionRef,
        decoder_specification: CFDictionaryRef,
        image_buffer_attributes: CFDictionaryRef,
        output_callback: *const OutputCallbackRecord,
        decompression_session_out: *mut VTDecompressionSessionRef,
    ) -> OSStatus;
    fn VTSessionSetProperty(
        session: VTDecompressionSessionRef,
        property_key: CFStringRef,
        property_value: CFTypeRef,
    ) -> OSStatus;
    fn VTDecompressionSessionDecodeFrame(
        session: VTDecompressionSessionRef,
        sample_buffer: CMSampleBufferRef,
        flags: u32,
        source_frame_refcon: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;
    fn VTDecompressionSessionWaitForAsynchronousFrames(
        session: VTDecompressionSessionRef,
    ) -> OSStatus;
    fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
    fn VTIsHardwareDecodeSupported(codec_type: CMVideoCodecType) -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFArrayGetCount(array: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFArrayRef, index: isize) -> *const c_void;
    fn CFDictionarySetValue(dict: CFMutableDictionaryRef, key: CFTypeRef, value: CFTypeRef);
}

const H264: u32 = u32::from_be_bytes(*b"avc1");
const HEVC: u32 = u32::from_be_bytes(*b"hvc1");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
}
impl Codec {
    pub fn negotiate(host: &[String], preference: Option<&str>) -> Self {
        let has = |name| host.iter().any(|c| c.eq_ignore_ascii_case(name));
        match preference {
            Some("h264") if has("h264") => Self::H264,
            Some("hevc") if has("hevc") => Self::Hevc,
            _ if has("hevc") && Self::hardware(Self::Hevc) => Self::Hevc,
            _ => Self::H264,
        }
    }
    pub fn hardware(self) -> bool {
        unsafe {
            VTIsHardwareDecodeSupported(match self {
                Self::H264 => H264,
                Self::Hevc => HEVC,
            })
        }
    }
    #[allow(dead_code)]
    pub fn sdp_name(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
        }
    }
}

#[derive(Clone)]
pub struct SendFrame(pub CVPixelBuffer);
unsafe impl Send for SendFrame {}

struct CallbackState {
    sender: mpsc::Sender<Result<SendFrame, String>>,
    generation: AtomicU64,
    output_order: Mutex<OutputOrder>,
}

#[derive(Default)]
struct OutputOrder {
    generation: u64,
    last_seq: Option<u32>,
}

impl OutputOrder {
    fn accept(&mut self, generation: u64, seq: u32) -> bool {
        if self.generation != generation {
            self.generation = generation;
            self.last_seq = None;
        }
        if let Some(last) = self.last_seq
            && seq.wrapping_sub(last) as i32 <= 0
        {
            return false;
        }
        self.last_seq = Some(seq);
        true
    }
}
extern "C" fn decoded(
    refcon: *mut c_void,
    source: *mut c_void,
    status: OSStatus,
    _flags: u32,
    image: CVPixelBufferRef,
    _pts: CMTime,
    _duration: CMTime,
) {
    if refcon.is_null() {
        return;
    }
    let state = unsafe { &*(refcon as *const CallbackState) };
    let packed_source = source as u64;
    let generation = packed_source >> 32;
    let seq = packed_source as u32;
    // Ignore stale callbacks from an invalidated or superseded session generation.
    if generation != (state.generation.load(Ordering::Acquire) & 0xffff_ffff) {
        return;
    }
    if status != 0 {
        let _ = state
            .sender
            .send(Err(format!("VideoToolbox decode failed ({status})")));
        return;
    }
    if image.is_null() {
        return;
    }
    let mut output_order = match state.output_order.lock() {
        Ok(order) => order,
        Err(poisoned) => poisoned.into_inner(),
    };
    if !output_order.accept(generation, seq) {
        return;
    }
    unsafe {
        CVPixelBufferRetain(image);
        let pixel = CVPixelBuffer::wrap_under_create_rule(image);
        let _ = state.sender.send(Ok(SendFrame(pixel)));
    }
}

/// Tracks the active codec parameter sets (SPS/PPS for H.264, VPS/SPS/PPS for HEVC)
/// across access units so partial parameter updates never clobber existing sets and
/// identical parameter sets on periodic keyframes do not trigger decoder recreation.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParameterSets {
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl ParameterSets {
    fn update(&mut self, codec: Codec, nal: &[u8]) -> bool {
        let Some(&first) = nal.first() else {
            return false;
        };
        let slot = match codec {
            Codec::H264 => match first & 0x1f {
                7 => &mut self.sps,
                8 => &mut self.pps,
                _ => return false,
            },
            Codec::Hevc => match (first >> 1) & 0x3f {
                32 => &mut self.vps,
                33 => &mut self.sps,
                34 => &mut self.pps,
                _ => return false,
            },
        };
        if slot.as_deref() == Some(nal) {
            return false;
        }
        *slot = Some(nal.to_vec());
        true
    }

    fn is_complete(&self, codec: Codec) -> bool {
        match codec {
            Codec::H264 => self.sps.is_some() && self.pps.is_some(),
            Codec::Hevc => self.vps.is_some() && self.sps.is_some() && self.pps.is_some(),
        }
    }

    fn ordered_slices(&self, codec: Codec) -> Vec<&[u8]> {
        match codec {
            Codec::H264 => [self.sps.as_deref(), self.pps.as_deref()]
                .into_iter()
                .flatten()
                .collect(),
            Codec::Hevc => [
                self.vps.as_deref(),
                self.sps.as_deref(),
                self.pps.as_deref(),
            ]
            .into_iter()
            .flatten()
            .collect(),
        }
    }
}

pub struct Decoder {
    codec: Codec,
    session: VTDecompressionSessionRef,
    format: CMFormatDescriptionRef,
    parameters: ParameterSets,
    awaiting_keyframe: bool,
    block_pool: Arc<CompressedBlockPool>,
    state: Box<CallbackState>,
    callback_record: Box<OutputCallbackRecord>,
    pub decoded: usize,
    pub dropped: usize,
    #[cfg(test)]
    pub(crate) last_decode_stage_ns: [u64; 5],
}
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new(codec: Codec, sender: mpsc::Sender<Result<SendFrame, String>>) -> Self {
        let state = Box::new(CallbackState {
            sender,
            generation: AtomicU64::new(1),
            output_order: Mutex::new(OutputOrder::default()),
        });
        let refcon = &*state as *const CallbackState as *mut c_void;
        Self {
            codec,
            session: ptr::null_mut(),
            format: ptr::null_mut(),
            parameters: ParameterSets::default(),
            awaiting_keyframe: true,
            block_pool: Arc::new(CompressedBlockPool::default()),
            state,
            callback_record: Box::new(OutputCallbackRecord {
                callback: Some(decoded),
                refcon,
            }),
            decoded: 0,
            dropped: 0,
            #[cfg(test)]
            last_decode_stage_ns: [0; 5],
        }
    }

    pub fn decode(&mut self, au: &[u8], key: bool, seq: u32) -> Result<()> {
        #[cfg(test)]
        let decode_started = Instant::now();
        let scan = scan_avcc(au, self.codec, &mut self.parameters);
        #[cfg(test)]
        {
            self.last_decode_stage_ns = [0; 5];
            self.last_decode_stage_ns[0] = decode_started.elapsed().as_nanos() as u64;
        }
        let avcc_len = scan.len;
        let params_changed = scan.changed;
        if params_changed {
            // Parameter sets changed (e.g. resolution or display switch): rebuild session cleanly
            // and require a keyframe before submitting inter-predicted frames.
            self.invalidate();
            self.awaiting_keyframe = true;
        }
        if avcc_len == 0 {
            self.dropped += 1;
            bail!("empty or unsupported compressed frame")
        }
        if self.awaiting_keyframe && !key {
            self.dropped += 1;
            if params_changed {
                bail!("codec parameters changed; keyframe required")
            }
            return Ok(());
        }
        if self.session.is_null() && !self.create_session()? {
            self.dropped += 1;
            if key {
                bail!("could not create hardware decoder")
            }
            return Ok(());
        }
        if self.session.is_null() {
            self.dropped += 1;
            return Ok(());
        }
        #[cfg(test)]
        let block_started = Instant::now();
        let block_source_guard = CompressedBlockSourceGuard::new(self.block_pool.clone());
        let block_source = CMBlockBufferCustomBlockSource {
            version: 0,
            allocate_block: Some(allocate_compressed_block),
            free_block: Some(free_compressed_block),
            refcon: block_source_guard.refcon(),
        };
        let mut block: CMBlockBufferRef = ptr::null_mut();
        let status = unsafe {
            CMBlockBufferCreateWithMemoryBlock(
                ptr::null(),
                ptr::null_mut(),
                avcc_len,
                ptr::null(),
                (&block_source as *const CMBlockBufferCustomBlockSource).cast(),
                0,
                avcc_len,
                1,
                &mut block,
            )
        };
        if status != 0 || block.is_null() {
            bail!("CMBlockBuffer creation failed ({status})")
        }
        block_source_guard.transfer_to_block();
        #[cfg(test)]
        {
            self.last_decode_stage_ns[1] = block_started.elapsed().as_nanos() as u64;
        }
        #[cfg(test)]
        let copy_started = Instant::now();
        if let Err(status) = copy_avcc_to_block(au, self.codec, &scan, block) {
            unsafe { CFRelease(block.cast()) };
            bail!("CMBlockBuffer copy failed ({status})")
        }
        #[cfg(test)]
        {
            self.last_decode_stage_ns[2] = copy_started.elapsed().as_nanos() as u64;
        }
        #[cfg(test)]
        let sample_started = Instant::now();
        let timing = CMSampleTimingInfo {
            duration: CMTime::default(),
            presentation_time_stamp: CMTime {
                value: i64::from(seq) * 16_000,
                timescale: 1_000_000,
                flags: 1,
                epoch: 0,
            },
            decode_time_stamp: CMTime::default(),
        };
        let mut sample: CMSampleBufferRef = ptr::null_mut();
        let status = unsafe {
            CMSampleBufferCreate(
                ptr::null(),
                block,
                true,
                ptr::null(),
                ptr::null_mut(),
                self.format,
                1,
                1,
                &timing,
                1,
                &avcc_len,
                &mut sample,
            )
        };
        unsafe { CFRelease(block.cast()) };
        if status != 0 || sample.is_null() {
            bail!("CMSampleBuffer creation failed ({status})")
        }
        unsafe {
            let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, 1);
            if !attachments.is_null() && CFArrayGetCount(attachments) > 0 {
                let attachment = CFArrayGetValueAtIndex(attachments, 0).cast_mut();
                CFDictionarySetValue(
                    attachment,
                    kCMSampleAttachmentKey_DisplayImmediately.cast(),
                    CFBoolean::true_value().as_concrete_TypeRef().cast(),
                );
            }
        }
        #[cfg(test)]
        {
            self.last_decode_stage_ns[3] = sample_started.elapsed().as_nanos() as u64;
        }
        #[cfg(test)]
        let submit_started = Instant::now();
        let generation = self.state.generation.load(Ordering::Acquire) & 0xffff_ffff;
        let source = ((generation << 32) | u64::from(seq)) as *mut c_void;
        let mut info = 0;
        let status = unsafe {
            VTDecompressionSessionDecodeFrame(
                self.session,
                sample,
                VT_DECODE_FLAGS_REALTIME_ASYNC,
                source,
                &mut info,
            )
        };
        unsafe { CFRelease(sample.cast()) };
        #[cfg(test)]
        {
            self.last_decode_stage_ns[4] = submit_started.elapsed().as_nanos() as u64;
        }
        if status != 0 {
            self.invalidate();
            self.awaiting_keyframe = true;
            bail!("VideoToolbox rejected a frame ({status})")
        }
        if key {
            self.awaiting_keyframe = false;
        }
        self.decoded += 1;
        Ok(())
    }

    fn create_session(&mut self) -> Result<bool> {
        if !self.parameters.is_complete(self.codec) {
            return Ok(false);
        }
        let ordered = self.parameters.ordered_slices(self.codec);
        let mut ptrs: Vec<*const u8> = ordered.iter().map(|x| x.as_ptr()).collect();
        let mut sizes: Vec<usize> = ordered.iter().map(|x| x.len()).collect();
        let mut format: CMFormatDescriptionRef = ptr::null_mut();
        let status = unsafe {
            if self.codec == Codec::H264 {
                CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    ptr::null(),
                    ordered.len(),
                    ptrs.as_mut_ptr(),
                    sizes.as_mut_ptr(),
                    4,
                    &mut format,
                )
            } else {
                CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                    ptr::null(),
                    ordered.len(),
                    ptrs.as_mut_ptr(),
                    sizes.as_mut_ptr(),
                    4,
                    ptr::null(),
                    &mut format,
                )
            }
        };
        if status != 0 || format.is_null() {
            bail!("format description creation failed ({status})")
        }
        let mut session: VTDecompressionSessionRef = ptr::null_mut();
        let record = &*self.callback_record as *const OutputCallbackRecord;
        let decoder_spec = CFDictionary::from_CFType_pairs(&[(
            CFString::new("EnableHardwareAcceleratedVideoDecoder"),
            CFBoolean::true_value().as_CFType(),
        )]);
        // Request IOSurface + Metal-compatible full-range NV12 buffers for zero-copy GPUI paint.
        let empty_iosurface_props: CFDictionary<CFString, CFType> =
            CFDictionary::from_CFType_pairs(&[]);
        let attributes = unsafe {
            let pixel_fmt_key = CFString::wrap_under_get_rule(kCVPixelBufferPixelFormatTypeKey);
            let pixel_fmt_val =
                CFNumber::from(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange as i32).as_CFType();
            let iosurface_key = CFString::wrap_under_get_rule(kCVPixelBufferIOSurfacePropertiesKey);
            let metal_key = CFString::wrap_under_get_rule(kCVPixelBufferMetalCompatibilityKey);
            CFDictionary::from_CFType_pairs(&[
                (pixel_fmt_key, pixel_fmt_val),
                (iosurface_key, empty_iosurface_props.as_CFType()),
                (metal_key, CFBoolean::true_value().as_CFType()),
            ])
        };
        let status = unsafe {
            VTDecompressionSessionCreate(
                ptr::null(),
                format,
                decoder_spec.as_concrete_TypeRef().cast(),
                attributes.as_concrete_TypeRef().cast(),
                record,
                &mut session,
            )
        };
        if status != 0 || session.is_null() {
            unsafe { CFRelease(format.cast()) };
            bail!("decoder creation failed ({status})")
        }
        // Best-effort low-latency real-time hints on the VTDecompressionSession.
        let realtime_key = CFString::new("RealTime");
        let max_power_key = CFString::new("MaximizePowerEfficiency");
        unsafe {
            let _ = VTSessionSetProperty(
                session,
                realtime_key.as_concrete_TypeRef().cast(),
                CFBoolean::true_value().as_concrete_TypeRef().cast(),
            );
            let _ = VTSessionSetProperty(
                session,
                max_power_key.as_concrete_TypeRef().cast(),
                CFBoolean::false_value().as_concrete_TypeRef().cast(),
            );
        }
        self.format = format;
        self.session = session;
        Ok(true)
    }

    fn invalidate(&mut self) {
        self.state.generation.fetch_add(1, Ordering::AcqRel);
        if !self.session.is_null() {
            unsafe {
                let _ = VTDecompressionSessionWaitForAsynchronousFrames(self.session);
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session.cast())
            };
            self.session = ptr::null_mut();
        }
        if !self.format.is_null() {
            unsafe { CFRelease(self.format.cast()) };
            self.format = ptr::null_mut();
        }
    }
}
impl Drop for Decoder {
    fn drop(&mut self) {
        self.invalidate()
    }
}

fn for_each_annexb_nal<'a>(au: &'a [u8], mut visit: impl FnMut(&'a [u8])) {
    let finder = memchr::memmem::Finder::new(&[0, 0, 1]);
    let mut search_from = 0usize;
    let mut nal_from = None;
    while let Some(relative) = finder.find(&au[search_from..]) {
        let pattern = search_from + relative;
        // A 4-byte start code is the same 00 00 01 suffix preceded by zero_byte.
        // Exclude that zero_byte from the preceding NAL, matching Annex-B parsing.
        let start = if pattern > 0 && au[pattern - 1] == 0 {
            pattern - 1
        } else {
            pattern
        };
        if let Some(from) = nal_from
            && start > from
        {
            visit(&au[from..start]);
        }
        nal_from = Some(pattern + 3);
        search_from = pattern + 3;
    }
    if let Some(from) = nal_from
        && au.len() > from
    {
        visit(&au[from..]);
    }
}

#[cfg(test)]
pub fn annexb_nals(au: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    for_each_annexb_nal(au, |nal| nals.push(nal));
    nals
}

fn is_parameter_nal(codec: Codec, first: u8) -> bool {
    match codec {
        Codec::H264 => matches!(first & 0x1f, 7 | 8),
        Codec::Hevc => matches!((first >> 1) & 0x3f, 32..=34),
    }
}

struct AvccScan {
    len: usize,
    changed: bool,
    ranges: SmallVec<[(usize, usize); 16]>,
}

fn scan_avcc(au: &[u8], codec: Codec, parameters: &mut ParameterSets) -> AvccScan {
    let mut scan = AvccScan {
        len: 0,
        changed: false,
        ranges: SmallVec::new(),
    };
    for_each_annexb_nal(au, |nal| {
        let Some(&first) = nal.first() else { return };
        if is_parameter_nal(codec, first) {
            scan.changed |= parameters.update(codec, nal);
        } else {
            scan.len += 4 + nal.len();
            scan.ranges
                .push((nal.as_ptr() as usize - au.as_ptr() as usize, nal.len()));
        }
    });
    scan
}

fn copy_avcc_to_block(
    au: &[u8],
    codec: Codec,
    scan: &AvccScan,
    block: CMBlockBufferRef,
) -> Result<(), OSStatus> {
    let mut destination = ptr::null_mut();
    let status = unsafe {
        CMBlockBufferGetDataPointer(block, 0, ptr::null_mut(), ptr::null_mut(), &mut destination)
    };
    if status != 0 || destination.is_null() {
        return Err(status);
    }
    let mut offset = 0usize;
    for &(start, len) in &scan.ranges {
        let nal = &au[start..start + len];
        let Some(&first) = nal.first() else { continue };
        if is_parameter_nal(codec, first) {
            continue;
        }
        let prefix = (len as u32).to_be_bytes();
        unsafe {
            ptr::copy_nonoverlapping(prefix.as_ptr(), destination.add(offset), prefix.len());
        }
        offset += prefix.len();
        unsafe {
            ptr::copy_nonoverlapping(nal.as_ptr(), destination.add(offset), len);
        }
        offset += len;
    }
    if offset == scan.len { Ok(()) } else { Err(-1) }
}

/// Converts an Annex-B access unit into length-prefixed AVCC/HVCC bytes in `out`
/// (reusing its allocation) and updates `parameters`. Returns `true` if any active
/// parameter set changed.
#[cfg(test)]
pub(crate) fn avcc_into(
    au: &[u8],
    codec: Codec,
    parameters: &mut ParameterSets,
    out: &mut Vec<u8>,
) -> bool {
    out.clear();
    let scan = scan_avcc(au, codec, parameters);
    for &(start, len) in &scan.ranges {
        let nal = &au[start..start + len];
        out.extend_from_slice(&(len as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    scan.changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compressed_block_pool_reuses_memory_and_balances_refcounts() {
        let pool = Arc::new(CompressedBlockPool::default());
        let source = CompressedBlockSourceGuard::new(pool.clone());
        let pool_ref = source.refcon();
        source.transfer_to_block();
        let first = allocate_compressed_block(pool_ref, 1024);
        assert!(!first.is_null());
        unsafe { first.cast::<u8>().write_bytes(0x5a, 1024) };
        free_compressed_block(pool_ref, first, 1024);

        let source = CompressedBlockSourceGuard::new(pool.clone());
        let pool_ref = source.refcon();
        source.transfer_to_block();
        let second = allocate_compressed_block(pool_ref, 512);
        assert_eq!(first, second);
        free_compressed_block(pool_ref, second, 512);
        let state = pool.state.lock().unwrap();
        assert_eq!(state.available.len(), 1);
        assert!(state.in_use.is_empty());
        drop(state);
        assert_eq!(Arc::strong_count(&pool), 1);
    }

    #[test]
    fn compressed_block_source_releases_pool_on_callback() {
        let pool = Arc::new(CompressedBlockPool::default());
        let weak = Arc::downgrade(&pool);
        let source = CompressedBlockSourceGuard::new(pool.clone());
        let refcon = source.refcon();
        let block = allocate_compressed_block(refcon, 1024);
        assert!(!block.is_null());
        source.transfer_to_block();
        drop(pool);
        assert!(weak.upgrade().is_some());
        free_compressed_block(refcon, block, 1024);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn compressed_block_source_releases_pool_on_creation_failure() {
        for callback_called in [false, true] {
            let pool = Arc::new(CompressedBlockPool::default());
            let weak = Arc::downgrade(&pool);
            let source = CompressedBlockSourceGuard::new(pool.clone());
            if callback_called {
                let refcon = source.refcon();
                let block = allocate_compressed_block(refcon, 1024);
                assert!(!block.is_null());
                free_compressed_block(refcon, block, 1024);
            }
            // An error return drops the guard, whether FreeBlock ran or not.
            drop(source);
            assert_eq!(Arc::strong_count(&pool), 1);
            drop(pool);
            assert!(weak.upgrade().is_none());
        }
    }

    #[test]
    fn annexb_scanner_matches_naive_parser_on_edge_cases() {
        fn naive(au: &[u8]) -> Vec<(usize, usize)> {
            let mut nals = Vec::new();
            let mut i = 0;
            let mut start = None;
            while i + 3 < au.len() {
                let three = au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1;
                let four = au[i] == 0
                    && au[i + 1] == 0
                    && au[i + 2] == 0
                    && i + 3 < au.len()
                    && au[i + 3] == 1;
                if three || four {
                    let head = if three { 3 } else { 4 };
                    if let Some(from) = start
                        && i > from
                    {
                        nals.push((from, i - from));
                    }
                    start = Some(i + head);
                    i += head;
                } else {
                    i += 1;
                }
            }
            if let Some(from) = start
                && au.len() > from
            {
                nals.push((from, au.len() - from));
            }
            nals
        }
        fn fast(au: &[u8]) -> Vec<(usize, usize)> {
            let base = au.as_ptr() as usize;
            let mut out = Vec::new();
            for_each_annexb_nal(au, |nal| {
                out.push((nal.as_ptr() as usize - base, nal.len()));
            });
            out
        }
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            vec![0],
            vec![0, 0, 1],
            vec![0, 0, 0, 1, 7, 1],
            vec![0, 0, 1, 7, 1, 0, 0, 0, 1, 8, 2],
            vec![9, 0, 0, 1, 7, 0, 0, 1, 8, 0, 0, 0, 1, 5],
            vec![0, 0, 0, 0, 1, 7, 1],
            vec![0, 0, 1, 7, 0, 0, 2, 3, 0, 0, 1, 5],
        ];
        for case in cases {
            assert_eq!(fast(&case), naive(&case), "case {case:x?}");
        }
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for len in 0..80usize {
            let mut case = Vec::new();
            for _ in 0..len {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                case.push((state >> 61) as u8);
            }
            assert_eq!(fast(&case), naive(&case), "random len {len} case {case:x?}");
        }
    }

    #[test]
    fn output_order_is_monotonic_per_generation_and_across_wraparound() {
        let mut order = OutputOrder::default();
        assert!(order.accept(7, u32::MAX - 1));
        assert!(order.accept(7, u32::MAX));
        assert!(!order.accept(7, u32::MAX - 1));
        assert!(order.accept(7, 0));
        assert!(!order.accept(7, u32::MAX));
        assert!(order.accept(8, 10));
        assert!(!order.accept(8, 9));
        assert!(order.accept(8, 11));
    }

    #[test]
    fn parameter_only_update_invalidates_before_identical_idr() {
        let (sender, _receiver) = mpsc::channel();
        let mut decoder = Decoder::new(Codec::H264, sender);
        let initial = [0, 0, 1, 7, 1, 0, 0, 1, 8, 9];
        let mut scratch = Vec::new();
        avcc_into(
            &initial,
            decoder.codec,
            &mut decoder.parameters,
            &mut scratch,
        );
        decoder.awaiting_keyframe = false;
        let generation = decoder.state.generation.load(Ordering::Acquire);

        let update = [0, 0, 1, 7, 2];
        assert!(decoder.decode(&update, false, 1).is_err());
        assert!(decoder.awaiting_keyframe);
        assert!(decoder.state.generation.load(Ordering::Acquire) > generation);
        assert!(decoder.session.is_null());
        assert!(decoder.format.is_null());

        // The next IDR repeats the new SPS. It must still need a new session and format.
        let idr = [0, 0, 1, 7, 2, 0, 0, 1, 8, 9, 0, 0, 1, 5, 3];
        assert!(!avcc_into(
            &idr,
            decoder.codec,
            &mut decoder.parameters,
            &mut scratch,
        ));
        assert!(!scratch.is_empty());
        assert!(decoder.session.is_null());
        assert!(decoder.format.is_null());
        assert!(decoder.awaiting_keyframe);
    }

    #[test]
    fn parameter_change_on_non_keyframe_requests_recovery() {
        let (sender, _receiver) = mpsc::channel();
        let mut decoder = Decoder::new(Codec::H264, sender);
        let initial = [0, 0, 1, 7, 1, 0, 0, 1, 8, 9];
        let mut scratch = Vec::new();
        avcc_into(
            &initial,
            decoder.codec,
            &mut decoder.parameters,
            &mut scratch,
        );
        decoder.awaiting_keyframe = false;
        let generation = decoder.state.generation.load(Ordering::Acquire);

        let update = [0, 0, 1, 7, 2, 0, 0, 1, 1, 3];
        let result = decoder.decode(&update, false, 1);
        assert!(decoder.awaiting_keyframe);
        assert!(decoder.state.generation.load(Ordering::Acquire) > generation);
        assert!(result.is_err());
        assert_eq!(decoder.dropped, 1);
    }

    #[test]
    fn nals_convert_and_reuse_scratch_buffer() {
        let au = [0, 0, 1, 7, 1, 0, 0, 0, 1, 8, 9, 0, 0, 1, 5, 2, 3];
        assert_eq!(annexb_nals(&au).len(), 3);
        let mut params = ParameterSets::default();
        let mut out = Vec::with_capacity(64);
        assert!(avcc_into(&au, Codec::H264, &mut params, &mut out));
        assert!(params.is_complete(Codec::H264));
        assert_eq!(&out, &[0, 0, 0, 3, 5, 2, 3]);

        // Re-receiving identical SPS/PPS on a periodic keyframe does not trigger rebuild
        assert!(!avcc_into(&au, Codec::H264, &mut params, &mut out));
        assert_eq!(&out, &[0, 0, 0, 3, 5, 2, 3]);
    }

    #[test]
    fn hevc_parameter_sets_merge_and_detect_resolution_change() {
        // HEVC NAL types: VPS=32 (0x40), SPS=33 (0x42), PPS=34 (0x44), IDR=19 (0x26)
        let mut params = ParameterSets::default();
        let mut out = Vec::new();

        // Partial update with VPS + SPS only is not yet complete
        let partial = [0, 0, 0, 1, 0x40, 1, 10, 0, 0, 0, 1, 0x42, 1, 20];
        assert!(avcc_into(&partial, Codec::Hevc, &mut params, &mut out));
        assert!(!params.is_complete(Codec::Hevc));

        // Adding PPS + IDR completes the parameter set without losing VPS/SPS
        let idr = [0, 0, 0, 1, 0x44, 1, 30, 0, 0, 0, 1, 0x26, 1, 99, 98];
        assert!(avcc_into(&idr, Codec::Hevc, &mut params, &mut out));
        assert!(params.is_complete(Codec::Hevc));
        assert_eq!(params.ordered_slices(Codec::Hevc).len(), 3);
        assert_eq!(&out, &[0, 0, 0, 4, 0x26, 1, 99, 98]);

        // Resolution change updates SPS while keeping VPS/PPS -> triggers rebuild
        let res_change = [0, 0, 0, 1, 0x42, 1, 21, 0, 0, 0, 1, 0x26, 1, 77];
        assert!(avcc_into(&res_change, Codec::Hevc, &mut params, &mut out));
        assert!(params.is_complete(Codec::Hevc));
        assert_eq!(params.sps.as_deref(), Some(&[0x42, 1, 21][..]));
    }
}
