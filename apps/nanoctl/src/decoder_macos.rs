#![cfg(target_os = "macos")]
use anyhow::{Result, bail};
use core_foundation::{
    base::{CFType, TCFType},
    boolean::CFBoolean,
    data::CFData,
    dictionary::CFDictionary,
    number::CFNumber,
    string::CFString,
};
use core_video::pixel_buffer::{
    CVPixelBuffer, CVPixelBufferRef, CVPixelBufferRetain, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
};
use smallvec::SmallVec;
use std::time::{Duration, Instant};
use std::{
    collections::HashMap,
    ffi::c_void,
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering},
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
    fn CMVideoFormatDescriptionCreate(
        allocator: CFAllocatorRef,
        codec_type: CMVideoCodecType,
        width: i32,
        height: i32,
        extensions: CFDictionaryRef,
        format_description_out: *mut CMFormatDescriptionRef,
    ) -> OSStatus;
    static kCMFormatDescriptionExtension_BitsPerComponent: CFStringRef;
    static kCMFormatDescriptionExtension_Depth: CFStringRef;
    static kCMFormatDescriptionExtension_FormatName: CFStringRef;
    static kCMFormatDescriptionExtension_FullRangeVideo: CFStringRef;
    static kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms: CFStringRef;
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
    fn VTRegisterSupplementalVideoDecoderIfAvailable(codec_type: CMVideoCodecType);
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    static kCVImageBufferFieldCountKey: CFStringRef;
    static kCVImageBufferChromaLocationTopFieldKey: CFStringRef;
    static kCVImageBufferChromaLocationBottomFieldKey: CFStringRef;
    static kCVImageBufferChromaLocation_Left: CFStringRef;
    static kCVImageBufferChromaLocation_TopLeft: CFStringRef;
    static kCVImageBufferColorPrimariesKey: CFStringRef;
    static kCVImageBufferColorPrimaries_ITU_R_709_2: CFStringRef;
    static kCVImageBufferColorPrimaries_EBU_3213: CFStringRef;
    static kCVImageBufferColorPrimaries_SMPTE_C: CFStringRef;
    static kCVImageBufferColorPrimaries_ITU_R_2020: CFStringRef;
    static kCVImageBufferColorPrimaries_DCI_P3: CFStringRef;
    static kCVImageBufferColorPrimaries_P3_D65: CFStringRef;
    static kCVImageBufferTransferFunctionKey: CFStringRef;
    static kCVImageBufferTransferFunction_ITU_R_709_2: CFStringRef;
    static kCVImageBufferTransferFunction_Linear: CFStringRef;
    static kCVImageBufferTransferFunction_sRGB: CFStringRef;
    static kCVImageBufferTransferFunction_ITU_R_2020: CFStringRef;
    static kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ: CFStringRef;
    static kCVImageBufferTransferFunction_ITU_R_2100_HLG: CFStringRef;
    static kCVImageBufferYCbCrMatrixKey: CFStringRef;
    static kCVImageBufferYCbCrMatrix_ITU_R_709_2: CFStringRef;
    static kCVImageBufferYCbCrMatrix_ITU_R_601_4: CFStringRef;
    static kCVImageBufferYCbCrMatrix_SMPTE_240M_1995: CFStringRef;
    static kCVImageBufferYCbCrMatrix_ITU_R_2020: CFStringRef;
    fn CVPixelBufferGetIOSurface(pixel_buffer: CVPixelBufferRef) -> *mut c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFArrayGetCount(array: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFArrayRef, index: isize) -> *const c_void;
    fn CFDictionarySetValue(dict: CFMutableDictionaryRef, key: CFTypeRef, value: CFTypeRef);
}

const H264: u32 = u32::from_be_bytes(*b"avc1");
#[path = "av2_macos.rs"]
mod av2;
pub fn av2_installed() -> bool {
    static INSTALLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *INSTALLED.get_or_init(av2::installed)
}

const HEVC: u32 = u32::from_be_bytes(*b"hvc1");
const AV1: u32 = u32::from_be_bytes(*b"av01");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
    /// Only on request, never picked on its own.
    Av2,
}
impl Codec {
    pub fn negotiate(host: &[String], preference: Option<&str>) -> Self {
        Self::negotiate_with_hardware(host, preference, Self::hardware)
    }

    fn negotiate_with_hardware(
        host: &[String],
        preference: Option<&str>,
        hardware: impl Fn(Self) -> bool,
    ) -> Self {
        let has = |name| host.iter().any(|c| c.eq_ignore_ascii_case(name));
        let wants = |name: &str| preference.is_some_and(|p| p.eq_ignore_ascii_case(name));
        if wants("av2") && has("av2") {
            return Self::Av2;
        }
        if wants("h264") && has("h264") {
            return Self::H264;
        }
        if wants("hevc") && has("hevc") {
            return Self::Hevc;
        }
        if wants("av1") && has("av1") && hardware(Self::Av1) {
            return Self::Av1;
        }
        if has("av1") && hardware(Self::Av1) {
            Self::Av1
        } else if has("hevc") && hardware(Self::Hevc) {
            Self::Hevc
        } else {
            Self::H264
        }
    }

    pub fn hardware(self) -> bool {
        match self {
            Self::Av1 => matches!(av1_hardware(), Ok(true)),
            Self::Av2 => false,
            Self::H264 => unsafe { VTIsHardwareDecodeSupported(H264) },
            Self::Hevc => unsafe { VTIsHardwareDecodeSupported(HEVC) },
        }
    }
}

// A virtualized Mac can report AV1 support without exposing a decoder.
// Check once with the same pixel format and hardware requirement as a real stream.
fn av1_hardware() -> &'static Result<bool> {
    static AVAILABLE: std::sync::OnceLock<Result<bool>> = std::sync::OnceLock::new();
    AVAILABLE.get_or_init(|| {
        unsafe { VTRegisterSupplementalVideoDecoderIfAvailable(AV1) };
        if !unsafe { VTIsHardwareDecodeSupported(AV1) } {
            return Ok(false);
        }
        let (_, _, header) = av1_configuration(include_bytes!("../assets/svt-av1-fixture.av1"))
            .ok_or_else(|| anyhow::anyhow!("invalid AV1 probe sequence header"))?;
        let (sender, _receiver) = mpsc::channel();
        let mut decoder = Decoder::new(Codec::Av1, sender);
        decoder.parameters.update_av1(&header);
        decoder.create_session()
    })
}

#[derive(Clone)]
pub struct SendFrame(pub CVPixelBuffer, pub Option<Timing>);

#[derive(Clone, Copy)]
pub struct Timing {
    pub seq: u32,
    pub arrived: Instant,
    pub decoded: Instant,
    pub bytes: usize,
    pub key: bool,
}
unsafe impl Send for SendFrame {}

struct CallbackState {
    sender: mpsc::Sender<Result<SendFrame, String>>,
    generation: AtomicU64,
    output_order: Mutex<OutputOrder>,
    pending_fault: AtomicBool,
    faulted_generation: AtomicU64,
    fault_status: AtomicI32,
}

impl CallbackState {
    // Called with output_order held, so a fault and successful output cannot race.
    fn accepts_generation(&self, generation: u64) -> bool {
        generation == (self.generation.load(Ordering::Acquire) & 0xffff_ffff)
            && generation != self.faulted_generation.load(Ordering::Acquire)
    }

    fn record_fault(&self, generation: u64, status: OSStatus) {
        self.fault_status.store(status, Ordering::Relaxed);
        self.faulted_generation.store(generation, Ordering::Release);
        self.pending_fault.store(true, Ordering::Release);
    }
}

#[derive(Default)]
struct OutputOrder {
    generation: u64,
    last_seq: Option<u32>,
    // VideoToolbox may drop frames without returning an image. Bound outstanding
    // measurements and match the full generation and sequence on callback.
    pending: std::collections::VecDeque<(u64, Instant, usize, bool)>,
}

impl OutputOrder {
    fn submitted(&mut self, source: u64, arrived: Instant, bytes: usize, key: bool) {
        if self.pending.len() == 64 {
            self.pending.pop_front();
        }
        self.pending.push_back((source, arrived, bytes, key));
    }

    fn completed(&mut self, source: u64) -> Option<Timing> {
        let index = self.pending.iter().position(|p| p.0 == source)?;
        // accept() has ruled out showing earlier frames after this one.
        let (_, arrived, bytes, key) = self.pending.drain(..=index).next_back()?;
        Some(Timing {
            seq: source as u32,
            arrived,
            decoded: Instant::now(),
            bytes,
            key,
        })
    }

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
#[allow(non_upper_case_globals)] // CoreVideo's names.
fn validate_pixel_buffer(pixel: &CVPixelBuffer) -> Result<(), &'static str> {
    let planar = match pixel.get_pixel_format() {
        kCVPixelFormatType_420YpCbCr8BiPlanarFullRange => true,
        kCVPixelFormatType_32BGRA => false,
        _ => return Err("unexpected pixel format"),
    };
    if planar && (!pixel.is_planar() || pixel.get_plane_count() < 2) {
        return Err("missing bi-planar layout");
    }
    if pixel.get_width() == 0 || pixel.get_height() == 0 {
        return Err("empty dimensions");
    }
    if planar
        && (pixel.get_width_of_plane(0) == 0
            || pixel.get_height_of_plane(0) == 0
            || pixel.get_width_of_plane(1) == 0
            || pixel.get_height_of_plane(1) == 0)
    {
        return Err("empty plane dimensions");
    }
    if unsafe { CVPixelBufferGetIOSurface(pixel.as_concrete_TypeRef()) }.is_null() {
        return Err("missing IOSurface backing");
    }
    Ok(())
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
    let mut output_order = match state.output_order.lock() {
        Ok(order) => order,
        Err(poisoned) => poisoned.into_inner(),
    };
    // Ignore stale output and all output after the first fault in this generation.
    if !state.accepts_generation(generation) {
        return;
    }
    if status != 0 {
        state.record_fault(generation, status);
        let _ = state
            .sender
            .send(Err(format!("VideoToolbox decode failed ({status})")));
        return;
    }
    if image.is_null() {
        return;
    }
    if !output_order.accept(generation, seq) {
        return;
    }
    let pixel = unsafe {
        CVPixelBufferRetain(image);
        CVPixelBuffer::wrap_under_create_rule(image)
    };
    if let Err(reason) = validate_pixel_buffer(&pixel) {
        state.record_fault(generation, -12909);
        let _ = state.sender.send(Err(format!(
            "VideoToolbox output incompatible with Metal surface ({reason})"
        )));
        return;
    }
    let timing = output_order.completed(packed_source);
    let _ = state.sender.send(Ok(SendFrame(pixel, timing)));
}

const AV1_OBU_SEQUENCE_HEADER: u8 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Av1Obu {
    obu_type: u8,
    range: std::ops::Range<usize>,
    payload: std::ops::Range<usize>,
}

fn av1_leb128(data: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut value = 0u64;
    for index in 0..8 {
        let byte = *data.get(start.checked_add(index)?)?;
        value |= u64::from(byte & 0x7f) << (index * 7);
        if byte & 0x80 == 0 {
            return (value <= u64::from(u32::MAX)).then_some((value as usize, index + 1));
        }
    }
    None
}

fn append_av1_leb128(mut value: usize, out: &mut Vec<u8>) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            return;
        }
    }
}

fn av1_obus(data: &[u8]) -> SmallVec<[Av1Obu; 16]> {
    let mut result = SmallVec::new();
    let mut offset = 0usize;
    while offset < data.len() {
        let start = offset;
        let header = data[offset];
        if header & 0x80 != 0 {
            return result;
        }
        let obu_type = (header >> 3) & 0x0f;
        let has_extension = header & 0x04 != 0;
        let has_size = header & 0x02 != 0;
        offset += 1;
        if has_extension {
            if offset >= data.len() {
                return result;
            }
            offset += 1;
        }
        let size = if has_size {
            let Some((size, length)) = av1_leb128(data, offset) else {
                return result;
            };
            offset += length;
            size
        } else {
            data.len() - offset
        };
        let Some(end) = offset.checked_add(size) else {
            return result;
        };
        if end > data.len() {
            return result;
        }
        result.push(Av1Obu {
            obu_type,
            range: start..end,
            payload: offset..end,
        });
        offset = end;
    }
    result
}

#[cfg(test)]
pub(crate) fn av1_temporal_units(stream: &[u8]) -> Vec<&[u8]> {
    let obus = av1_obus(stream);
    let mut units = Vec::new();
    let mut unit_start = 0usize;
    for obu in &obus {
        if obu.obu_type == 2 && obu.range.start > unit_start {
            units.push(&stream[unit_start..obu.range.start]);
            unit_start = obu.range.start;
        }
    }
    if let Some(last_end) = obus.last().map(|obu| obu.range.end)
        && unit_start < last_end
    {
        units.push(&stream[unit_start..last_end]);
    }
    units
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Av1SequenceInfo {
    profile: usize,
    level: usize,
    tier: usize,
    high_bitdepth: usize,
    twelve_bit: usize,
    monochrome: usize,
    subsampling_x: usize,
    subsampling_y: usize,
    chroma_sample_position: usize,
    width: usize,
    height: usize,
    bitdepth: usize,
    color_primaries: usize,
    transfer_characteristics: usize,
    matrix_coefficients: usize,
    color_range: usize,
}

impl Default for Av1SequenceInfo {
    fn default() -> Self {
        Self {
            profile: 0,
            level: 0,
            tier: 0,
            high_bitdepth: 0,
            twelve_bit: 0,
            monochrome: 0,
            subsampling_x: 1,
            subsampling_y: 1,
            chroma_sample_position: 0,
            width: 0,
            height: 0,
            bitdepth: 8,
            color_primaries: 2,
            transfer_characteristics: 2,
            matrix_coefficients: 2,
            color_range: 0,
        }
    }
}

struct Av1Bits<'a> {
    data: &'a [u8],
    offset: usize,
    overflowed: bool,
}

impl<'a> Av1Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            offset: 0,
            overflowed: false,
        }
    }

    fn bit(&mut self) -> usize {
        if self.offset / 8 >= self.data.len() {
            self.overflowed = true;
            return 0;
        }
        let value = usize::from((self.data[self.offset / 8] >> (7 - self.offset % 8)) & 1);
        self.offset += 1;
        value
    }

    fn bits(&mut self, count: usize) -> usize {
        let mut value = 0usize;
        for _ in 0..count {
            value = (value << 1) | self.bit();
        }
        value
    }

    fn uvlc(&mut self) -> usize {
        let mut zeros = 0usize;
        while zeros < 32 && self.bit() == 0 {
            zeros += 1;
        }
        if zeros >= 32 {
            self.overflowed = true;
            return 0;
        }
        let mut suffix = 0usize;
        for _ in 0..zeros {
            suffix = (suffix << 1) | self.bit();
        }
        (1usize << zeros) - 1 + suffix
    }
}

fn parse_av1_sequence_header(payload: &[u8]) -> Option<Av1SequenceInfo> {
    let mut bits = Av1Bits::new(payload);
    let mut info = Av1SequenceInfo {
        profile: bits.bits(3),
        ..Default::default()
    };
    let _ = bits.bit(); // still_picture
    let reduced_still_picture = bits.bit() == 1;
    let mut decoder_model_info_present = false;
    let mut buffer_delay_length = 0;
    if reduced_still_picture {
        info.level = bits.bits(5);
    } else {
        if bits.bit() == 1 {
            let _ = bits.bits(32);
            let _ = bits.bits(32);
            if bits.bit() == 1 {
                let _ = bits.uvlc();
            }
            decoder_model_info_present = bits.bit() == 1;
            if decoder_model_info_present {
                buffer_delay_length = bits.bits(5) + 1;
                let _ = bits.bits(32);
                let _ = bits.bits(5);
                let _ = bits.bits(5);
            }
        }
        let initial_display_delay_present = bits.bit() == 1;
        let operating_points = bits.bits(5) + 1;
        for index in 0..operating_points {
            let _ = bits.bits(12);
            let level = bits.bits(5);
            let mut tier = 0;
            if level > 7 {
                tier = bits.bit();
            }
            if index == 0 {
                info.level = level;
                info.tier = tier;
            }
            if decoder_model_info_present && bits.bit() == 1 {
                let _ = bits.bits(buffer_delay_length); // decoder_buffer_delay
                let _ = bits.bits(buffer_delay_length); // encoder_buffer_delay
                let _ = bits.bit(); // low_delay_mode_flag
            }
            if initial_display_delay_present && bits.bit() == 1 {
                let _ = bits.bits(4); // initial_display_delay_minus_1
            }
        }
    }
    let width_bits = bits.bits(4) + 1;
    let height_bits = bits.bits(4) + 1;
    info.width = bits.bits(width_bits) + 1;
    info.height = bits.bits(height_bits) + 1;
    if info.width == 0 || info.height == 0 {
        return None;
    }

    if !reduced_still_picture && bits.bit() == 1 {
        let _ = bits.bits(4);
        let _ = bits.bits(3);
    }
    let _ = bits.bit(); // use_128x128_superblock
    let _ = bits.bit(); // enable_filter_intra
    let _ = bits.bit(); // enable_intra_edge_filter
    if !reduced_still_picture {
        let _ = bits.bit(); // enable_interintra_compound
        let _ = bits.bit(); // enable_masked_compound
        let _ = bits.bit(); // enable_warped_motion
        let _ = bits.bit(); // enable_dual_filter
        let order_hint = bits.bit();
        if order_hint == 1 {
            let _ = bits.bit(); // enable_jnt_comp
            let _ = bits.bit(); // enable_ref_frame_mvs
        }
        let choose_screen_content = bits.bit();
        let screen_content_tools = if choose_screen_content == 1 {
            2
        } else {
            bits.bit()
        };
        if screen_content_tools > 0 && bits.bit() == 0 {
            let _ = bits.bit();
        }
        if order_hint == 1 {
            let _ = bits.bits(3);
        }
    }
    let _ = bits.bit(); // enable_superres
    let _ = bits.bit(); // enable_cdef
    let _ = bits.bit(); // enable_restoration

    info.high_bitdepth = bits.bit();
    if info.profile == 2 && info.high_bitdepth == 1 {
        info.twelve_bit = bits.bit();
        info.bitdepth = if info.twelve_bit == 1 { 12 } else { 10 };
    } else {
        info.bitdepth = if info.high_bitdepth == 1 { 10 } else { 8 };
    }
    if info.profile != 1 {
        info.monochrome = bits.bit();
    }
    let color_description_present = bits.bit();
    if color_description_present == 1 {
        info.color_primaries = bits.bits(8);
        info.transfer_characteristics = bits.bits(8);
        info.matrix_coefficients = bits.bits(8);
    }
    if info.monochrome == 1 {
        info.color_range = bits.bit();
    } else if info.color_primaries == 1
        && info.transfer_characteristics == 13
        && info.matrix_coefficients == 0
    {
        // AV1 §5.5.2: sRGB identity implies full range without reading color_range.
        info.color_range = 1;
        info.subsampling_x = 0;
        info.subsampling_y = 0;
    } else {
        info.color_range = bits.bit();
        if info.profile == 0 {
            info.subsampling_x = 1;
            info.subsampling_y = 1;
        } else if info.profile == 1 {
            info.subsampling_x = 0;
            info.subsampling_y = 0;
        } else if info.bitdepth == 12 {
            info.subsampling_x = bits.bit();
            info.subsampling_y = if info.subsampling_x == 1 {
                bits.bit()
            } else {
                0
            };
        } else {
            info.subsampling_x = 1;
            info.subsampling_y = 0;
        }
        if info.subsampling_x == 1 && info.subsampling_y == 1 {
            info.chroma_sample_position = bits.bits(2);
        }
    }
    if info.monochrome == 0 {
        let _ = bits.bit(); // separate_uv_delta_q
    }
    let _ = bits.bit(); // film_grain_params_present
    (!bits.overflowed).then_some(info)
}

/// Builds the normalized sequence-header OBU and AV1CodecConfigurationRecord
/// (`av1C`) VideoToolbox expects inside the format description extensions.
fn av1_configuration_from_obus(
    temporal_unit: &[u8],
    obus: &[Av1Obu],
) -> Option<(Av1SequenceInfo, Vec<u8>, Vec<u8>)> {
    let sequence = obus
        .iter()
        .find(|obu| obu.obu_type == AV1_OBU_SEQUENCE_HEADER)?;
    let payload = temporal_unit.get(sequence.payload.clone())?;
    let info = parse_av1_sequence_header(payload)?;
    // Normalize the OBU framing too. Size-field padding is not a sequence change.
    let mut config_obu = vec![temporal_unit[sequence.range.start] | 0x02];
    if temporal_unit[sequence.range.start] & 0x04 != 0 {
        config_obu.push(temporal_unit[sequence.range.start + 1]);
    }
    append_av1_leb128(payload.len(), &mut config_obu);
    config_obu.extend_from_slice(payload);
    let mut record = vec![0x81];
    record.push(((info.profile & 7) << 5) as u8 | (info.level & 0x1f) as u8);
    let flags = ((info.tier & 1) << 7)
        | ((info.high_bitdepth & 1) << 6)
        | ((info.twelve_bit & 1) << 5)
        | ((info.monochrome & 1) << 4)
        | ((info.subsampling_x & 1) << 3)
        | ((info.subsampling_y & 1) << 2)
        | (info.chroma_sample_position & 3);
    record.push(flags as u8);
    // AV1 ISOBMFF 2.3.4 uses sample presentation delay, not sequence display delay.
    // We do not calculate sample-level delay, so all four bits and the flag are zero.
    record.push(0);
    record.extend_from_slice(&config_obu);
    Some((info, record, config_obu))
}

fn av1_configuration(temporal_unit: &[u8]) -> Option<(Av1SequenceInfo, Vec<u8>, Vec<u8>)> {
    let obus = av1_obus(temporal_unit);
    av1_configuration_from_obus(temporal_unit, &obus)
}

unsafe fn cf_string_constant(raw: CFStringRef) -> CFString {
    unsafe { CFString::wrap_under_get_rule(raw.cast()) }
}

fn av1_color_primaries(value: usize) -> Option<CFString> {
    unsafe {
        match value {
            1 => Some(cf_string_constant(kCVImageBufferColorPrimaries_ITU_R_709_2)),
            5 => Some(cf_string_constant(kCVImageBufferColorPrimaries_EBU_3213)),
            6 => Some(cf_string_constant(kCVImageBufferColorPrimaries_SMPTE_C)),
            9 => Some(cf_string_constant(kCVImageBufferColorPrimaries_ITU_R_2020)),
            11 => Some(cf_string_constant(kCVImageBufferColorPrimaries_DCI_P3)),
            12 => Some(cf_string_constant(kCVImageBufferColorPrimaries_P3_D65)),
            _ => None,
        }
    }
}

fn av1_transfer_function(value: usize) -> Option<CFString> {
    unsafe {
        match value {
            1 | 6 => Some(cf_string_constant(
                kCVImageBufferTransferFunction_ITU_R_709_2,
            )),
            8 => Some(cf_string_constant(kCVImageBufferTransferFunction_Linear)),
            13 => Some(cf_string_constant(kCVImageBufferTransferFunction_sRGB)),
            14 | 15 => Some(cf_string_constant(
                kCVImageBufferTransferFunction_ITU_R_2020,
            )),
            16 => Some(cf_string_constant(
                kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ,
            )),
            18 => Some(cf_string_constant(
                kCVImageBufferTransferFunction_ITU_R_2100_HLG,
            )),
            _ => None,
        }
    }
}

fn av1_ycbcr_matrix(value: usize) -> Option<CFString> {
    unsafe {
        match value {
            1 => Some(cf_string_constant(kCVImageBufferYCbCrMatrix_ITU_R_709_2)),
            5 | 6 => Some(cf_string_constant(kCVImageBufferYCbCrMatrix_ITU_R_601_4)),
            7 => Some(cf_string_constant(
                kCVImageBufferYCbCrMatrix_SMPTE_240M_1995,
            )),
            9 | 10 => Some(cf_string_constant(kCVImageBufferYCbCrMatrix_ITU_R_2020)),
            _ => None,
        }
    }
}

fn av1_format_extensions(info: &Av1SequenceInfo, record: &[u8]) -> CFDictionary<CFString, CFType> {
    let av1c = CFData::from_buffer(record);
    let sample_description_extension_atoms =
        CFDictionary::from_CFType_pairs(&[(CFString::new("av1C"), av1c.as_CFType())]);
    let chroma_location = unsafe {
        if info.chroma_sample_position == 2 {
            cf_string_constant(kCVImageBufferChromaLocation_TopLeft)
        } else {
            cf_string_constant(kCVImageBufferChromaLocation_Left)
        }
    };
    let mut pairs: Vec<(CFString, CFType)> = unsafe {
        vec![
            (
                cf_string_constant(kCMFormatDescriptionExtension_BitsPerComponent),
                CFNumber::from(info.bitdepth as i32).as_CFType(),
            ),
            (
                cf_string_constant(kCVImageBufferFieldCountKey),
                CFNumber::from(1).as_CFType(),
            ),
            (
                cf_string_constant(kCVImageBufferChromaLocationBottomFieldKey),
                chroma_location.as_CFType(),
            ),
            (
                cf_string_constant(kCVImageBufferChromaLocationTopFieldKey),
                chroma_location.as_CFType(),
            ),
            (
                cf_string_constant(kCMFormatDescriptionExtension_Depth),
                CFNumber::from((info.bitdepth * 3) as i32).as_CFType(),
            ),
            (
                cf_string_constant(kCMFormatDescriptionExtension_FormatName),
                CFString::new("av01").as_CFType(),
            ),
            (
                cf_string_constant(kCMFormatDescriptionExtension_FullRangeVideo),
                CFBoolean::from(info.color_range == 1).as_CFType(),
            ),
            (
                cf_string_constant(kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms),
                sample_description_extension_atoms.as_CFType(),
            ),
        ]
    };
    unsafe {
        if let Some(primaries) = av1_color_primaries(info.color_primaries) {
            pairs.push((
                cf_string_constant(kCVImageBufferColorPrimariesKey),
                primaries.as_CFType(),
            ));
        }
        if let Some(transfer) = av1_transfer_function(info.transfer_characteristics) {
            pairs.push((
                cf_string_constant(kCVImageBufferTransferFunctionKey),
                transfer.as_CFType(),
            ));
        }
        if let Some(matrix) = av1_ycbcr_matrix(info.matrix_coefficients) {
            pairs.push((
                cf_string_constant(kCVImageBufferYCbCrMatrixKey),
                matrix.as_CFType(),
            ));
        }
    }
    CFDictionary::from_CFType_pairs(&pairs)
}

/// Tracks the active codec parameter sets (SPS/PPS for H.264, VPS/SPS/PPS for HEVC)
/// across access units so partial parameter updates never clobber existing sets and
/// identical parameter sets on periodic keyframes do not trigger decoder recreation.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParameterSets {
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    av1_sequence_header: Option<Vec<u8>>,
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
            Codec::Av1 | Codec::Av2 => return false,
        };
        if slot.as_deref() == Some(nal) {
            return false;
        }
        *slot = Some(nal.to_vec());
        true
    }

    fn update_av1(&mut self, sequence_header: &[u8]) -> bool {
        if self.av1_sequence_header.as_deref() == Some(sequence_header) {
            return false;
        }
        self.av1_sequence_header = Some(sequence_header.to_vec());
        true
    }

    fn is_complete(&self, codec: Codec) -> bool {
        match codec {
            Codec::H264 => self.sps.is_some() && self.pps.is_some(),
            Codec::Hevc => self.vps.is_some() && self.sps.is_some() && self.pps.is_some(),
            Codec::Av1 => self.av1_sequence_header.is_some(),
            Codec::Av2 => true,
        }
    }

    /// The range extensions profile, which nanoctl hosts only use for 4:4:4.
    fn full_color(&self, codec: Codec) -> bool {
        // general_profile_idc is the low five bits after the NAL header and one byte of ids.
        codec == Codec::Hevc
            && self
                .sps
                .as_ref()
                .and_then(|sps| sps.get(3))
                .is_some_and(|byte| byte & 0x1f == 4)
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
            Codec::Av1 => self.av1_sequence_header.as_deref().into_iter().collect(),
            Codec::Av2 => Vec::new(),
        }
    }
}

fn decoder_specification(codec: Codec) -> CFDictionary<CFString, CFType> {
    let mut pairs = vec![(
        CFString::new("EnableHardwareAcceleratedVideoDecoder"),
        CFBoolean::true_value().as_CFType(),
    )];
    if codec == Codec::Av1 {
        pairs.push((
            CFString::new("RequireHardwareAcceleratedVideoDecoder"),
            CFBoolean::true_value().as_CFType(),
        ));
    }
    CFDictionary::from_CFType_pairs(&pairs)
}

pub struct Decoder {
    codec: Codec,
    av2: Option<av2::Worker>,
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
        let av2 = (codec == Codec::Av2).then(|| av2::Worker::new(sender.clone()));
        let state = Box::new(CallbackState {
            sender,
            generation: AtomicU64::new(1),
            output_order: Mutex::new(OutputOrder::default()),
            pending_fault: AtomicBool::new(false),
            faulted_generation: AtomicU64::new(u64::MAX),
            fault_status: AtomicI32::new(0),
        });
        let refcon = &*state as *const CallbackState as *mut c_void;
        Self {
            codec,
            av2,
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

    /// Consume callback faults on the owning thread, including when input stops.
    pub fn poll_error(&mut self) -> Result<()> {
        let status = {
            let _order = self
                .state
                .output_order
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !self.state.pending_fault.swap(false, Ordering::AcqRel)
                || self.state.faulted_generation.load(Ordering::Acquire)
                    != (self.state.generation.load(Ordering::Acquire) & 0xffff_ffff)
            {
                return Ok(());
            }
            self.state.fault_status.load(Ordering::Relaxed)
        };
        // Never invalidate or wait for VideoToolbox from inside decoded().
        self.invalidate();
        self.awaiting_keyframe = true;
        bail!("VideoToolbox decode failed ({status})")
    }

    pub fn decode(&mut self, au: &[u8], key: bool, seq: u32) -> Result<()> {
        if let Some(worker) = &mut self.av2 {
            return worker.decode(au, key, seq);
        }
        self.poll_error()?;
        let decode_started = Instant::now();
        let scan = if self.codec == Codec::Av1 {
            scan_av1(au, &mut self.parameters)
        } else {
            scan_avcc(au, self.codec, &mut self.parameters)
        };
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
        let copy_result = if self.codec == Codec::Av1 {
            copy_av1_to_block(au, &scan, block)
        } else {
            copy_avcc_to_block(au, self.codec, &scan, block)
        };
        if let Err(status) = copy_result {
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
        // A callback can run before DecodeFrame returns. Release the lock first.
        self.state
            .output_order
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .submitted(source as u64, decode_started, au.len(), key);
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
        self.poll_error()?;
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
        let format = if self.codec == Codec::Av1 {
            self.create_av1_format_description()?
        } else {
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
            format
        };
        self.create_vt_session(format)
    }

    fn create_av1_format_description(&mut self) -> Result<CMFormatDescriptionRef> {
        let Some(sequence_header) = self.parameters.av1_sequence_header.as_deref() else {
            bail!("AV1 sequence header is missing")
        };
        let Some((info, record, _)) = av1_configuration(sequence_header) else {
            bail!("AV1 sequence header could not be parsed")
        };
        if info.width > i32::MAX as usize || info.height > i32::MAX as usize {
            bail!("AV1 dimensions exceed CMVideoFormatDescription range")
        }
        let extensions = av1_format_extensions(&info, &record);
        let mut format: CMFormatDescriptionRef = ptr::null_mut();
        let status = unsafe {
            CMVideoFormatDescriptionCreate(
                ptr::null(),
                AV1,
                info.width as i32,
                info.height as i32,
                extensions.as_concrete_TypeRef().cast(),
                &mut format,
            )
        };
        if status != 0 || format.is_null() {
            bail!("AV1 format description creation failed ({status})")
        }
        Ok(format)
    }

    fn create_vt_session(&mut self, format: CMFormatDescriptionRef) -> Result<bool> {
        if self.codec == Codec::Av1 {
            unsafe { VTRegisterSupplementalVideoDecoderIfAvailable(AV1) };
        }
        let mut session: VTDecompressionSessionRef = ptr::null_mut();
        let record = &*self.callback_record as *const OutputCallbackRecord;
        let decoder_spec = decoder_specification(self.codec);
        // Request IOSurface + Metal-compatible buffers for zero-copy drawing. NV12 would throw
        // away the extra color of a 4:4:4 stream, and the renderer has no planar 4:4:4.
        let pixel_format = if self.parameters.full_color(self.codec) {
            kCVPixelFormatType_32BGRA
        } else {
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
        };
        let empty_iosurface_props: CFDictionary<CFString, CFType> =
            CFDictionary::from_CFType_pairs(&[]);
        let attributes = unsafe {
            let pixel_fmt_key = CFString::wrap_under_get_rule(kCVPixelBufferPixelFormatTypeKey);
            let pixel_fmt_val = CFNumber::from(pixel_format as i32).as_CFType();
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
            const NO_VIDEO_DECODER: OSStatus = -12906;
            if self.codec == Codec::Av1 && status == NO_VIDEO_DECODER {
                return Ok(false);
            }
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
        {
            let _order = self
                .state
                .output_order
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.state.generation.fetch_add(1, Ordering::AcqRel);
        }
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

const H264_WARMUP_AU: &[u8] = include_bytes!("../assets/decoder-warmup.h264");
const DECODER_PREWARM_TIMEOUT: Duration = Duration::from_millis(250);
static DECODER_PREWARM_STARTED: AtomicBool = AtomicBool::new(false);

/// Starts at most one decoder warmup worker per process.
/// The callback wait has a timeout. Native initialization, decode submission,
/// and destruction may take longer. Connection setup does not wait for this
/// worker, and any benefit depends on when warmup completes.
pub(crate) fn spawn_decoder_prewarm() -> bool {
    if DECODER_PREWARM_STARTED.swap(true, Ordering::AcqRel) {
        return false;
    }
    std::thread::Builder::new()
        .name("decoder-prewarm-h264".to_owned())
        .spawn(move || {
            let _ = prewarm_h264_decoder();
        })
        .is_ok()
}

fn prewarm_h264_decoder() -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let mut decoder = Decoder::new(Codec::H264, tx);
    decoder.decode(H264_WARMUP_AU, true, 1)?;
    match rx.recv_timeout(DECODER_PREWARM_TIMEOUT) {
        Ok(Ok(_frame)) => Ok(()),
        Ok(Err(error)) => bail!("decoder prewarm decode failed: {error}"),
        Err(error) => bail!("decoder prewarm timed out: {error}"),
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
        Codec::Av1 | Codec::Av2 => false,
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

fn scan_av1(au: &[u8], parameters: &mut ParameterSets) -> AvccScan {
    let obus = av1_obus(au);
    let mut scan = AvccScan {
        len: 0,
        changed: false,
        ranges: SmallVec::new(),
    };
    if let Some((_, _, sequence_header)) = av1_configuration_from_obus(au, &obus) {
        scan.changed |= parameters.update_av1(&sequence_header);
    }
    let complete = !au.is_empty() && obus.last().is_some_and(|obu| obu.range.end == au.len());
    let has_frame = obus
        .iter()
        .any(|obu| matches!(obu.obu_type, 3 | 4 | 6 | 7 | 8));
    if complete && has_frame {
        scan.len = au.len();
    }
    scan
}

fn copy_av1_to_block(au: &[u8], scan: &AvccScan, block: CMBlockBufferRef) -> Result<(), OSStatus> {
    if scan.len != au.len() {
        return Err(-2);
    }
    let mut destination = ptr::null_mut();
    let status = unsafe {
        CMBlockBufferGetDataPointer(block, 0, ptr::null_mut(), ptr::null_mut(), &mut destination)
    };
    if status != 0 || destination.is_null() {
        return Err(status);
    }
    unsafe {
        ptr::copy_nonoverlapping(au.as_ptr(), destination, au.len());
    }
    Ok(())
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

// Avoid competing for VideoToolbox startup during the timed H.264 prewarm.
#[cfg(test)]
static DECODE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod prewarm_tests {
    use super::*;

    #[test]
    fn warmup_fixtures_are_decodable_keyframes() {
        let _guard = DECODE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        prewarm_h264_decoder().expect("H.264 warmup fixture should decode");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AV1_SEQUENCE_PAYLOAD: [u8; 11] = [
        0x02, 0x00, 0x00, 0x05, 0x5d, 0xa7, 0xfb, 0x8d, 0x5f, 0x30, 0x08,
    ];
    const AV1_SEQUENCE_PAYLOAD_320X180: [u8; 11] = [
        0x02, 0x00, 0x00, 0x05, 0x61, 0xe7, 0xf6, 0x63, 0x57, 0xcc, 0x02,
    ];

    fn av1_test_temporal_unit(payload: [u8; 11]) -> Vec<u8> {
        let mut unit = vec![0x12, 0x00, 0x0a, 0x0b];
        unit.extend_from_slice(&payload);
        unit.extend_from_slice(&[0x32, 0x02, 0x10, 0x00]);
        unit
    }

    fn codec_names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    fn iosurface_buffer_attributes() -> CFDictionary<CFString, CFType> {
        let empty_iosurface: CFDictionary<CFString, CFType> = CFDictionary::from_CFType_pairs(&[]);
        unsafe {
            let iosurface_key = CFString::wrap_under_get_rule(kCVPixelBufferIOSurfacePropertiesKey);
            let metal_key = CFString::wrap_under_get_rule(kCVPixelBufferMetalCompatibilityKey);
            CFDictionary::from_CFType_pairs(&[
                (iosurface_key, empty_iosurface.as_CFType()),
                (metal_key, CFBoolean::true_value().as_CFType()),
            ])
        }
    }

    fn iosurface_nv12_pixel(width: usize, height: usize) -> CVPixelBuffer {
        let attributes = iosurface_buffer_attributes();
        CVPixelBuffer::new(
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
            width,
            height,
            Some(&attributes),
        )
        .expect("create IOSurface-backed NV12 full-range buffer")
    }

    #[test]
    fn av1_leb128_accepts_padding_through_eight_bytes_and_rejects_overflow() {
        for length in 6..=8 {
            let mut padded = vec![0x80; length];
            padded[0] = 0x8b;
            padded[length - 1] = 0;
            assert_eq!(av1_leb128(&padded, 0), Some((11, length)));
            let mut unit = vec![0x0a];
            unit.extend_from_slice(&padded);
            unit.extend_from_slice(&AV1_SEQUENCE_PAYLOAD);
            assert_eq!(av1_obus(&unit)[0].payload.len(), 11);
            unit.pop();
            assert!(av1_obus(&unit).is_empty());
        }
        assert_eq!(
            av1_leb128(&[0xff, 0xff, 0xff, 0xff, 0x0f], 0),
            Some((u32::MAX as usize, 5))
        );
        assert_eq!(av1_leb128(&[0x80; 8], 0), None);
        assert_eq!(av1_leb128(&[0x80, 0x80, 0x80, 0x80, 0x10], 0), None);
        assert_eq!(av1_leb128(&[0xff; 9], 0), None);
    }

    #[test]
    fn av1_obu_parser_reads_low_overhead_units_and_stops_on_truncation() {
        let unit = av1_test_temporal_unit(AV1_SEQUENCE_PAYLOAD);
        let obus = av1_obus(&unit);
        assert_eq!(obus.len(), 3);
        assert_eq!(obus[0].obu_type, 2);
        assert_eq!(obus[0].range, 0..2);
        assert_eq!(obus[1].obu_type, 1);
        assert_eq!(obus[1].payload, 4..15);
        assert_eq!(obus[2].obu_type, 6);
        assert_eq!(obus[2].payload, 17..19);

        let truncated = &unit[..unit.len() - 1];
        assert_eq!(av1_obus(truncated).len(), 2);
        assert!(av1_obus(&[0x8a, 0x00]).is_empty());
    }

    #[test]
    fn av1_temporal_unit_splitter_preserves_low_overhead_frame_boundaries() {
        let first = av1_test_temporal_unit(AV1_SEQUENCE_PAYLOAD);
        let second = vec![0x12, 0x00, 0x32, 0x02, 0x30, 0x00];
        let mut stream = first.clone();
        stream.extend_from_slice(&second);
        let units = av1_temporal_units(&stream);
        assert_eq!(units, vec![&first[..], &second[..]]);

        let mut truncated = stream.clone();
        truncated.push(0x32);
        assert_eq!(
            av1_temporal_units(&truncated),
            vec![&first[..], &second[..]]
        );
    }

    #[test]
    fn av1_sequence_header_parsing_and_av1c_generation_match_bitstream_fields() {
        let unit = av1_test_temporal_unit(AV1_SEQUENCE_PAYLOAD);
        let (info, record, sequence_header) = av1_configuration(&unit).unwrap();
        assert_eq!(info.profile, 0);
        assert_eq!(info.width, 160);
        assert_eq!(info.height, 120);
        assert_eq!(info.bitdepth, 8);
        assert_eq!(info.subsampling_x, 1);
        assert_eq!(info.subsampling_y, 1);
        assert_eq!(&sequence_header[..2], &[0x0a, 0x0b]);
        assert_eq!(&record[..4], &[0x81, 0x00, 0x0c, 0x00]);
        assert_eq!(&record[4..6], &[0x0a, 0x0b]);
        assert_eq!(&record[6..], &AV1_SEQUENCE_PAYLOAD);

        let mut without_size = vec![0x08];
        without_size.extend_from_slice(&AV1_SEQUENCE_PAYLOAD);
        let (_, normalized_record, normalized_sequence) = av1_configuration(&without_size).unwrap();
        assert_eq!(normalized_sequence, sequence_header);
        assert_eq!(normalized_record, record);
    }

    #[test]
    fn av1_sequence_repeats_do_not_mark_decoder_for_rebuild_but_semantic_changes_do() {
        let unit = av1_test_temporal_unit(AV1_SEQUENCE_PAYLOAD);
        let mut parameters = ParameterSets::default();
        let first = scan_av1(&unit, &mut parameters);
        assert!(first.changed);
        assert_eq!(first.len, unit.len());
        assert!(parameters.is_complete(Codec::Av1));

        let repeat = scan_av1(&unit, &mut parameters);
        assert!(!repeat.changed);

        // A coding-tool change has the same dimensions, color and av1C fields.
        for (byte, mask) in [(7, 0x20), (10, 0x10)] {
            let mut payload = AV1_SEQUENCE_PAYLOAD;
            payload[byte] ^= mask; // use_128x128_superblock / film_grain_params_present
            let variant = av1_test_temporal_unit(payload);
            let (info, _, header) = av1_configuration(&variant).unwrap();
            assert_eq!(info, av1_configuration(&unit).unwrap().0);
            assert!(scan_av1(&variant, &mut parameters).changed);
            assert_eq!(
                parameters.av1_sequence_header.as_deref(),
                Some(header.as_slice())
            );
            assert!(!scan_av1(&variant, &mut parameters).changed);
            assert!(scan_av1(&unit, &mut parameters).changed);
        }

        let resized = av1_test_temporal_unit(AV1_SEQUENCE_PAYLOAD_320X180);
        let resized_scan = scan_av1(&resized, &mut parameters);
        assert!(resized_scan.changed);
        let (resized_info, _, _) = av1_configuration(&resized).unwrap();
        assert_eq!((resized_info.width, resized_info.height), (320, 180));
    }

    #[test]
    fn av1_decoder_model_operating_parameters_preserve_following_fields() {
        let original: String = AV1_SEQUENCE_PAYLOAD
            .iter()
            .map(|b| format!("{b:08b}"))
            .collect();
        let expected = parse_av1_sequence_header(&AV1_SEQUENCE_PAYLOAD).unwrap();
        for delay_length in [1, 6, 32] {
            for operating_model_present in [false, true] {
                let mut encoded = original[..5].to_string();
                encoded.push('1'); // timing_info_present_flag
                encoded.push_str(&format!("{:032b}{:032b}01", 1, 60));
                encoded.push_str(&format!(
                    "{:05b}{:032b}{:05b}{:05b}",
                    delay_length - 1,
                    1,
                    0,
                    0
                ));
                encoded.push_str(&original[6..29]);
                encoded.push(if operating_model_present { '1' } else { '0' });
                if operating_model_present {
                    encoded.push_str(&"1".repeat(delay_length)); // decoder_buffer_delay
                    encoded.push_str(&"0".repeat(delay_length)); // encoder_buffer_delay
                    encoded.push('1'); // low_delay_mode_flag
                }
                encoded.push_str(&original[29..]);
                while !encoded.len().is_multiple_of(8) {
                    encoded.push('0');
                }
                let payload: Vec<u8> = encoded
                    .as_bytes()
                    .chunks(8)
                    .map(|chunk| {
                        chunk
                            .iter()
                            .fold(0, |value, bit| (value << 1) | (bit - b'0'))
                    })
                    .collect();
                assert_eq!(parse_av1_sequence_header(&payload), Some(expected.clone()));
                let mut unit = vec![0x0a];
                append_av1_leb128(payload.len(), &mut unit);
                unit.extend_from_slice(&payload);
                assert_eq!(av1_configuration(&unit).unwrap().1[3], 0);
                assert!(parse_av1_sequence_header(&payload[..payload.len() - 3]).is_none());
            }
        }
    }

    #[test]
    fn av1_sequence_framing_is_normalized_before_change_detection() {
        let unit = av1_test_temporal_unit(AV1_SEQUENCE_PAYLOAD);
        let mut parameters = ParameterSets::default();
        assert!(scan_av1(&unit, &mut parameters).changed);
        let cached = parameters.av1_sequence_header.clone();
        let mut padded = vec![0x0a, 0x8b, 0x80, 0x80, 0x80, 0x80, 0];
        padded.extend_from_slice(&AV1_SEQUENCE_PAYLOAD);
        assert!(!scan_av1(&padded, &mut parameters).changed);
        assert_eq!(parameters.av1_sequence_header, cached);
    }

    #[test]
    fn av1_coding_tool_change_invalidates_decoder_and_requires_keyframe() {
        let (sender, _) = mpsc::channel();
        let mut decoder = Decoder::new(Codec::Av1, sender);
        let unit = av1_test_temporal_unit(AV1_SEQUENCE_PAYLOAD);
        scan_av1(&unit, &mut decoder.parameters);
        decoder.awaiting_keyframe = false;
        let generation = decoder.state.generation.load(Ordering::Acquire);
        let mut payload = AV1_SEQUENCE_PAYLOAD;
        payload[7] ^= 0x20;
        assert!(
            decoder
                .decode(&av1_test_temporal_unit(payload), false, 1)
                .is_err()
        );
        assert!(decoder.awaiting_keyframe);
        assert!(decoder.state.generation.load(Ordering::Acquire) > generation);
        assert_eq!(
            decoder.parameters.av1_sequence_header.as_deref().unwrap()[2..],
            payload
        );
    }

    fn callback_fault(decoder: &Decoder, generation: u64, status: OSStatus) {
        decoded(
            (&*decoder.state as *const CallbackState).cast_mut().cast(),
            ((generation << 32) | 1) as *mut c_void,
            status,
            0,
            ptr::null_mut(),
            CMTime::default(),
            CMTime::default(),
        );
    }

    fn callback_frame(decoder: &Decoder, generation: u64, seq: u32, pixel: &CVPixelBuffer) {
        decoded(
            (&*decoder.state as *const CallbackState).cast_mut().cast(),
            ((generation << 32) | u64::from(seq)) as *mut c_void,
            0,
            0,
            pixel.as_concrete_TypeRef(),
            CMTime::default(),
            CMTime::default(),
        );
    }

    #[test]
    fn callback_fault_suppresses_generation_until_owner_consumes_it() {
        let (sender, receiver) = mpsc::channel();
        let mut decoder = Decoder::new(Codec::Av1, sender);
        decoder.awaiting_keyframe = false;
        let generation = decoder.state.generation.load(Ordering::Acquire);
        callback_fault(&decoder, generation, -12909);
        assert!(receiver.recv().unwrap().err().unwrap().contains("-12909"));
        assert!(!decoder.state.accepts_generation(generation));
        callback_fault(&decoder, generation, -1);
        let pixel = iosurface_nv12_pixel(64, 64);
        callback_frame(&decoder, generation, 2, &pixel);
        assert!(receiver.try_recv().is_err());
        // Callback never invalidates the session or changes recovery state.
        assert_eq!(decoder.state.generation.load(Ordering::Acquire), generation);
        assert!(!decoder.awaiting_keyframe);
        let error = decoder.poll_error().unwrap_err();
        assert!(error.to_string().contains("-12909"));
        assert!(decoder.awaiting_keyframe);
        assert!(decoder.session.is_null());
        assert!(decoder.format.is_null());
        assert!(decoder.state.accepts_generation(generation + 1));
        assert!(!decoder.state.accepts_generation(generation));
        assert!(decoder.poll_error().is_ok());
        callback_fault(&decoder, generation, -12909);
        callback_frame(&decoder, generation, 3, &pixel);
        assert!(receiver.try_recv().is_err());
        assert!(decoder.poll_error().is_ok());
        callback_frame(&decoder, generation + 1, 1, &pixel);
        assert!(receiver.recv().unwrap().is_ok());
    }

    #[test]
    fn incompatible_callback_frame_records_fault_for_owner_without_invalidate() {
        let (sender, receiver) = mpsc::channel();
        let mut decoder = Decoder::new(Codec::H264, sender);
        decoder.awaiting_keyframe = false;
        let generation = decoder.state.generation.load(Ordering::Acquire);
        let invalid =
            CVPixelBuffer::new(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, 64, 64, None)
                .expect("create non-IOSurface NV12 buffer");

        callback_frame(&decoder, generation, 1, &invalid);
        let error = receiver.recv().unwrap().err().unwrap();
        assert!(error.contains("missing IOSurface backing"));
        assert!(!decoder.state.accepts_generation(generation));
        assert_eq!(decoder.state.generation.load(Ordering::Acquire), generation);
        assert!(!decoder.awaiting_keyframe);
        assert!(decoder.session.is_null());
        assert!(decoder.format.is_null());

        let owner_error = decoder.poll_error().unwrap_err();
        assert!(owner_error.to_string().contains("-12909"));
        assert!(decoder.awaiting_keyframe);
        assert!(decoder.state.accepts_generation(generation + 1));
    }

    #[test]
    fn submission_consumes_pending_callback_fault_before_processing_input() {
        let (sender, _) = mpsc::channel();
        let mut decoder = Decoder::new(Codec::Hevc, sender);
        callback_fault(&decoder, 1, -12911);
        let error = decoder.decode(&[], false, 2).unwrap_err();
        assert!(error.to_string().contains("-12911"));
        assert!(decoder.awaiting_keyframe);
        assert_eq!(decoder.state.generation.load(Ordering::Acquire), 2);
        assert!(!decoder.state.pending_fault.load(Ordering::Acquire));
    }

    #[test]
    fn stale_pending_callback_fault_cannot_invalidate_replacement_session() {
        let (sender, _) = mpsc::channel();
        let mut decoder = Decoder::new(Codec::Av1, sender);
        callback_fault(&decoder, 1, -12909);
        decoder.invalidate();
        decoder.awaiting_keyframe = false;
        assert!(decoder.poll_error().is_ok());
        assert_eq!(decoder.state.generation.load(Ordering::Acquire), 2);
        assert!(!decoder.awaiting_keyframe);
    }

    #[test]
    fn av1_sessions_require_hardware_while_other_codecs_can_use_software() {
        let key = CFString::new("RequireHardwareAcceleratedVideoDecoder");
        let av1 = decoder_specification(Codec::Av1);
        assert_eq!(
            *av1.find(&key).unwrap(),
            CFBoolean::true_value().as_CFType()
        );
        for codec in [Codec::Hevc, Codec::H264] {
            assert!(decoder_specification(codec).find(&key).is_none());
        }
    }

    #[test]
    fn av1_format_description_is_accepted_by_coremedia() {
        let unit = av1_test_temporal_unit(AV1_SEQUENCE_PAYLOAD);
        let mut parameters = ParameterSets::default();
        assert!(scan_av1(&unit, &mut parameters).changed);
        let (sender, _receiver) = mpsc::channel();
        let mut decoder = Decoder::new(Codec::Av1, sender);
        decoder.parameters = parameters;
        let format = decoder.create_av1_format_description().unwrap();
        assert!(!format.is_null());
        unsafe { CFRelease(format.cast()) };
    }

    #[test]
    fn codec_negotiation_prefers_hardware_av1_then_hevc_then_h264() {
        let all = codec_names(&["h264", "hevc", "av1"]);
        let hardware_all = |codec| matches!(codec, Codec::Hevc | Codec::Av1);
        assert_eq!(
            Codec::negotiate_with_hardware(&all, None, hardware_all),
            Codec::Av1
        );
        assert_eq!(
            Codec::negotiate_with_hardware(&all, Some("av1"), hardware_all),
            Codec::Av1
        );
        assert_eq!(
            Codec::negotiate_with_hardware(&all, Some("h264"), hardware_all),
            Codec::H264
        );

        let no_av1_hardware = |codec| codec == Codec::Hevc;
        assert_eq!(
            Codec::negotiate_with_hardware(&all, None, no_av1_hardware),
            Codec::Hevc
        );
        assert_eq!(
            Codec::negotiate_with_hardware(&all, Some("av1"), no_av1_hardware),
            Codec::Hevc
        );

        let h264_only = codec_names(&["h264", "av1"]);
        assert_eq!(
            Codec::negotiate_with_hardware(&h264_only, None, no_av1_hardware),
            Codec::H264
        );
        assert_eq!(
            Codec::negotiate_with_hardware(&codec_names(&["AV1", "HEVC"]), None, hardware_all),
            Codec::Av1
        );
    }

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

    #[test]
    fn videotoolbox_preserves_frame_timing_across_session_rebuilds() {
        let _guard = DECODE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, rx) = mpsc::channel();
        let mut decoder = Decoder::new(Codec::H264, tx);
        for _ in 0..2 {
            let start = Instant::now();
            decoder.decode(H264_WARMUP_AU, true, 1).unwrap();
            let frame = rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
            let timing = frame.1.expect("missing timing");
            assert_eq!(timing.seq, 1);
            assert_eq!(timing.bytes, H264_WARMUP_AU.len());
            assert!(timing.key);
            assert!(start <= timing.arrived && timing.arrived <= timing.decoded);
            decoder.invalidate();
        }
    }

    #[test]
    fn svt_av1_encoder_output_decodes_through_videotoolbox() {
        // Captured from media-bench, 320x180 gaming, 12 low-delay temporal units.
        let stream = include_bytes!("../assets/svt-av1-fixture.av1");
        let units = av1_temporal_units(stream);
        assert_eq!(units.len(), 12);
        assert_eq!(
            units.iter().map(|unit| unit.len()).sum::<usize>(),
            stream.len()
        );
        let (info, _, _) = av1_configuration(units[0]).expect("SVT sequence header");
        assert_eq!((info.width, info.height, info.bitdepth), (320, 180, 8));
        let _guard = DECODE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if !*av1_hardware().as_ref().expect("AV1 hardware probe failed") {
            eprintln!("verified fixture only, AV1 hardware decode unsupported");
            return;
        }

        let (tx, rx) = mpsc::channel();
        let mut decoder = Decoder::new(Codec::Av1, tx);
        for (index, unit) in units.iter().enumerate() {
            decoder
                .decode(unit, index == 0, index as u32 + 1)
                .unwrap_or_else(|error| panic!("submission {index} failed: {error}"));
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        for index in 0..units.len() {
            let SendFrame(pixel, timing) = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| panic!("missing output {index}: {error}"))
                .unwrap_or_else(|error| panic!("decode {index} failed: {error}"));
            let timing = timing.expect("missing VideoToolbox timing");
            assert_eq!(timing.seq, index as u32 + 1);
            assert_eq!(timing.bytes, units[index].len());
            assert!(timing.decoded >= timing.arrived);
            assert_eq!((pixel.get_width(), pixel.get_height()), (320, 180));
        }
    }

    #[test]
    fn validate_pixel_buffer_rejects_incompatible_buffers() {
        let valid = iosurface_nv12_pixel(64, 64);
        assert_eq!(validate_pixel_buffer(&valid), Ok(()));

        let no_iosurface =
            CVPixelBuffer::new(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, 64, 64, None)
                .expect("create non-IOSurface NV12 buffer");
        assert_eq!(
            validate_pixel_buffer(&no_iosurface),
            Err("missing IOSurface backing")
        );

        let iosurface_attrs = iosurface_buffer_attributes();
        let video_range =
            CVPixelBuffer::new(u32::from_be_bytes(*b"420v"), 64, 64, Some(&iosurface_attrs))
                .expect("create video-range NV12 buffer");
        assert_eq!(
            validate_pixel_buffer(&video_range),
            Err("unexpected pixel format")
        );
    }
}
