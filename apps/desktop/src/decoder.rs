#![cfg(target_os = "macos")]
use anyhow::{Result, bail};
use core_foundation::{
    base::TCFType, dictionary::CFDictionary, number::CFNumber, string::CFString,
};
use core_video::pixel_buffer::{
    CVPixelBuffer, CVPixelBufferRef, CVPixelBufferRetain, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
};
use std::{collections::HashSet, ffi::c_void, ptr, sync::mpsc};

type OSStatus = i32;
type CFAllocatorRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CMFormatDescriptionRef = *mut c_void;
type CMBlockBufferRef = *mut c_void;
type CMSampleBufferRef = *mut c_void;
type VTDecompressionSessionRef = *mut c_void;
type CMVideoCodecType = u32;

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

#[link(name = "VideoToolbox", kind = "framework")]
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
    fn CMBlockBufferReplaceDataBytes(
        source_bytes: *const c_void,
        destination_buffer: CMBlockBufferRef,
        offset_into_destination: usize,
        data_length: usize,
    ) -> OSStatus;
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
    fn VTDecompressionSessionCreate(
        allocator: CFAllocatorRef,
        format_description: CMFormatDescriptionRef,
        decoder_specification: CFDictionaryRef,
        image_buffer_attributes: CFDictionaryRef,
        output_callback: *const OutputCallbackRecord,
        decompression_session_out: *mut VTDecompressionSessionRef,
    ) -> OSStatus;
    fn VTDecompressionSessionDecodeFrame(
        session: VTDecompressionSessionRef,
        sample_buffer: CMSampleBufferRef,
        flags: u32,
        source_frame_refcon: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;
    fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
    fn VTIsHardwareDecodeSupported(codec_type: CMVideoCodecType) -> bool;
    fn CFRelease(cf: *const c_void);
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
}
extern "C" fn decoded(
    refcon: *mut c_void,
    _source: *mut c_void,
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
    if status != 0 {
        let _ = state
            .sender
            .send(Err(format!("VideoToolbox decode failed ({status})")));
        return;
    }
    if image.is_null() {
        return;
    }
    unsafe {
        CVPixelBufferRetain(image);
        let pixel = CVPixelBuffer::wrap_under_create_rule(image);
        let _ = state.sender.send(Ok(SendFrame(pixel)));
    }
}

pub struct Decoder {
    codec: Codec,
    session: VTDecompressionSessionRef,
    format: CMFormatDescriptionRef,
    parameters: Vec<Vec<u8>>,
    state: Box<CallbackState>,
    callback_record: Box<OutputCallbackRecord>,
    pub decoded: usize,
    pub dropped: usize,
}
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new(codec: Codec, sender: mpsc::Sender<Result<SendFrame, String>>) -> Self {
        let state = Box::new(CallbackState { sender });
        let refcon = &*state as *const CallbackState as *mut c_void;
        Self {
            codec,
            session: ptr::null_mut(),
            format: ptr::null_mut(),
            parameters: vec![],
            state,
            callback_record: Box::new(OutputCallbackRecord {
                callback: Some(decoded),
                refcon,
            }),
            decoded: 0,
            dropped: 0,
        }
    }

    pub fn decode(&mut self, au: &[u8], key: bool, seq: u32) -> Result<()> {
        let mut found = Vec::new();
        let Some(avcc) = avcc(au, self.codec, &mut found) else {
            self.dropped += 1;
            bail!("empty or unsupported compressed frame")
        };
        if !found.is_empty() && !same_sets(&found, &self.parameters) {
            self.invalidate();
            self.parameters = found;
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
        let mut block: CMBlockBufferRef = ptr::null_mut();
        let status = unsafe {
            CMBlockBufferCreateWithMemoryBlock(
                ptr::null(),
                ptr::null_mut(),
                avcc.len(),
                ptr::null(),
                ptr::null(),
                0,
                avcc.len(),
                0,
                &mut block,
            )
        };
        if status != 0 || block.is_null() {
            bail!("CMBlockBuffer creation failed ({status})")
        }
        let status =
            unsafe { CMBlockBufferReplaceDataBytes(avcc.as_ptr().cast(), block, 0, avcc.len()) };
        if status != 0 {
            unsafe { CFRelease(block.cast()) };
            bail!("CMBlockBuffer copy failed ({status})")
        }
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
        let size = avcc.len();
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
                &size,
                &mut sample,
            )
        };
        unsafe { CFRelease(block.cast()) };
        if status != 0 || sample.is_null() {
            bail!("CMSampleBuffer creation failed ({status})")
        }
        let mut info = 0;
        let status = unsafe {
            VTDecompressionSessionDecodeFrame(self.session, sample, 1, ptr::null_mut(), &mut info)
        };
        unsafe { CFRelease(sample.cast()) };
        if status != 0 {
            self.invalidate();
            bail!("VideoToolbox rejected a frame ({status})")
        }
        self.decoded += 1;
        Ok(())
    }

    fn create_session(&mut self) -> Result<bool> {
        if self.parameters.is_empty() {
            return Ok(false);
        }
        let ordered = ordered_sets(&self.parameters, self.codec);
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
        let attributes = unsafe {
            let key = CFString::wrap_under_get_rule(kCVPixelBufferPixelFormatTypeKey);
            let value = CFNumber::from(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange as i32);
            CFDictionary::from_CFType_pairs(&[(key, value)])
        };
        let status = unsafe {
            VTDecompressionSessionCreate(
                ptr::null(),
                format,
                ptr::null(),
                attributes.as_concrete_TypeRef().cast(),
                record,
                &mut session,
            )
        };
        if status != 0 || session.is_null() {
            unsafe { CFRelease(format.cast()) };
            bail!("decoder creation failed ({status})")
        }
        self.format = format;
        self.session = session;
        Ok(true)
    }

    fn invalidate(&mut self) {
        if !self.session.is_null() {
            unsafe {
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

fn same_sets(a: &[Vec<u8>], b: &[Vec<u8>]) -> bool {
    let x: HashSet<_> = a.iter().collect();
    let y: HashSet<_> = b.iter().collect();
    x == y
}
fn rank(set: &[u8], codec: Codec) -> usize {
    let Some(&first) = set.first() else {
        return usize::MAX;
    };
    if codec == Codec::H264 {
        match first & 0x1f {
            7 => 0,
            8 => 1,
            _ => usize::MAX,
        }
    } else {
        match (first >> 1) & 0x3f {
            32 => 0,
            33 => 1,
            34 => 2,
            _ => usize::MAX,
        }
    }
}
fn ordered_sets(sets: &[Vec<u8>], codec: Codec) -> Vec<Vec<u8>> {
    let mut out = sets.to_vec();
    out.sort_by_key(|x| rank(x, codec));
    out
}

pub fn annexb_nals(au: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut i = 0;
    let mut start = None;
    while i + 3 < au.len() {
        let three = au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1;
        let four =
            au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 0 && i + 3 < au.len() && au[i + 3] == 1;
        if three || four {
            let head = if three { 3 } else { 4 };
            if let Some(from) = start {
                if i > from {
                    nals.push(&au[from..i]);
                }
            }
            start = Some(i + head);
            i += head;
        } else {
            i += 1
        }
    }
    if let Some(from) = start {
        if au.len() > from {
            nals.push(&au[from..]);
        }
    }
    nals
}

fn avcc(au: &[u8], codec: Codec, parameters: &mut Vec<Vec<u8>>) -> Option<Vec<u8>> {
    let nals = annexb_nals(au);
    if nals.is_empty() {
        return None;
    }
    for nal in &nals {
        let Some(&first) = nal.first() else { continue };
        let ty = if codec == Codec::H264 {
            first & 0x1f
        } else {
            (first >> 1) & 0x3f
        };
        let wanted = if codec == Codec::H264 {
            ty == 7 || ty == 8
        } else {
            ty == 32 || ty == 33 || ty == 34
        };
        if wanted {
            parameters.retain(|x| {
                let t = if codec == Codec::H264 {
                    x[0] & 0x1f
                } else {
                    (x[0] >> 1) & 0x3f
                };
                t != ty
            });
            parameters.push(nal.to_vec());
        }
    }
    let mut out = Vec::with_capacity(au.len() + nals.len() * 4);
    for nal in nals {
        let Some(&first) = nal.first() else { continue };
        let ty = if codec == Codec::H264 {
            first & 0x1f
        } else {
            (first >> 1) & 0x3f
        };
        let parameter = if codec == Codec::H264 {
            ty == 7 || ty == 8
        } else {
            ty == 32 || ty == 33 || ty == 34
        };
        if parameter {
            continue;
        }
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nals_convert() {
        let au = [0, 0, 1, 7, 1, 0, 0, 1, 5, 2];
        assert_eq!(annexb_nals(&au).len(), 2);
        let mut p: Vec<Vec<u8>> = vec![];
        let out = avcc(&au, Codec::H264, &mut p).unwrap();
        assert_eq!(&out[..4], &[0, 0, 0, 2]);
        assert_eq!(p.len(), 1);
    }
}
