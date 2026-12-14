//! Native video codec selection and bitstream inspection.

use std::sync::RwLock;

use anyhow::{Result, bail};

use crate::config::CodecPreference;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    #[default]
    H264,
    Hevc,
    Av1,
}

impl VideoCodec {
    /// Highest compression efficiency first.
    pub const BY_EFFICIENCY: [Self; 3] = [Self::Av1, Self::Hevc, Self::H264];

    pub fn id(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Av1 => "av1",
        }
    }

    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    pub fn parse(name: &str) -> Result<Self> {
        Ok(match name.to_ascii_lowercase().as_str() {
            "h264" | "h.264" | "avc" => Self::H264,
            "hevc" | "h265" | "h.265" => Self::Hevc,
            "av1" | "av01" => Self::Av1,
            _ => bail!("codec must be h264, hevc or av1"),
        })
    }

    #[cfg_attr(not(feature = "media"), allow(dead_code))]
    pub fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }
}

static HOST_CODECS: RwLock<Vec<VideoCodec>> = RwLock::new(Vec::new());
static HOST_PREFERENCE: RwLock<CodecPreference> = RwLock::new(CodecPreference::Auto);

/// The operator's `quality.codec` setting, applied to every negotiation.
pub fn set_host_preference(preference: CodecPreference) {
    if let Ok(mut current) = HOST_PREFERENCE.write() {
        *current = preference;
    }
}

pub fn host_preference() -> CodecPreference {
    HOST_PREFERENCE
        .read()
        .map_or(CodecPreference::Auto, |current| *current)
}

/// Codecs this host can currently encode, most efficient first. H.264 is always available
/// because a software encoder backs it. HEVC and AV1 require a successful probe
/// and are withdrawn when all permitted backends fail mid-session.
pub fn host_codecs() -> Vec<VideoCodec> {
    let mut codecs = HOST_CODECS
        .read()
        .map(|codecs| codecs.clone())
        .unwrap_or_default();
    if !codecs.contains(&VideoCodec::H264) {
        codecs.push(VideoCodec::H264);
    }
    codecs.sort_by_key(|codec| VideoCodec::BY_EFFICIENCY.iter().position(|c| c == codec));
    codecs
}

#[cfg_attr(not(feature = "media"), allow(dead_code))]
pub fn set_host_codecs(codecs: &[VideoCodec]) {
    if let Ok(mut current) = HOST_CODECS.write() {
        current.clear();
        current.extend_from_slice(codecs);
    }
}

#[cfg_attr(not(feature = "media"), allow(dead_code))]
pub fn withdraw_host_codec(codec: VideoCodec) {
    if codec == VideoCodec::H264 {
        return;
    }
    if let Ok(mut current) = HOST_CODECS.write() {
        current.retain(|candidate| *candidate != codec);
    }
}

#[inline]
fn find_start_code_scalar(bytes: &[u8], mut offset: usize) -> Option<usize> {
    let len = bytes.len();
    // Boyer-Moore-style 3-byte skip: any [0, 0, 1] or [0, 0, 0, 1] start code
    // ends with [0, 0, 1]. If `bytes[offset + 2] > 1`, none of `offset`,
    // `offset + 1`, or `offset + 2` can start a [0, 0, 1] prefix.
    while offset + 2 < len {
        let b2 = bytes[offset + 2];
        if b2 > 1 {
            offset += 3;
            continue;
        }
        if b2 == 1 && bytes[offset] == 0 && bytes[offset + 1] == 0 {
            return Some(offset);
        }
        offset += 1;
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn find_start_code_avx2(bytes: &[u8], start: usize) -> Option<usize> {
    use std::arch::x86_64::*;

    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let zero = _mm256_setzero_si256();
    let one = _mm256_set1_epi8(1);
    let mut i = start;
    while i + 34 <= len {
        // SAFETY: `i + 34 <= len` guarantees `i..i+34` is in-bounds for all three
        // unaligned 32-byte loads (`i`, `i+1`, `i+2`).
        let (v0, v1, v2) = unsafe {
            (
                _mm256_loadu_si256(ptr.add(i) as *const __m256i),
                _mm256_loadu_si256(ptr.add(i + 1) as *const __m256i),
                _mm256_loadu_si256(ptr.add(i + 2) as *const __m256i),
            )
        };
        let eq0 = _mm256_cmpeq_epi8(v0, zero);
        let eq1 = _mm256_cmpeq_epi8(v1, zero);
        let eq2 = _mm256_cmpeq_epi8(v2, one);
        let hit = _mm256_and_si256(_mm256_and_si256(eq0, eq1), eq2);
        let mask = _mm256_movemask_epi8(hit) as u32;
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += 32;
    }
    find_start_code_scalar(bytes, i)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn find_start_code_sse2(bytes: &[u8], start: usize) -> Option<usize> {
    use std::arch::x86_64::*;

    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let zero = _mm_setzero_si128();
    let one = _mm_set1_epi8(1);
    let mut i = start;
    while i + 18 <= len {
        // SAFETY: `i + 18 <= len` guarantees `i..i+18` is in-bounds for all three
        // unaligned 16-byte loads (`i`, `i+1`, `i+2`).
        let (v0, v1, v2) = unsafe {
            (
                _mm_loadu_si128(ptr.add(i) as *const __m128i),
                _mm_loadu_si128(ptr.add(i + 1) as *const __m128i),
                _mm_loadu_si128(ptr.add(i + 2) as *const __m128i),
            )
        };
        let eq0 = _mm_cmpeq_epi8(v0, zero);
        let eq1 = _mm_cmpeq_epi8(v1, zero);
        let eq2 = _mm_cmpeq_epi8(v2, one);
        let hit = _mm_and_si128(_mm_and_si128(eq0, eq1), eq2);
        let mask = _mm_movemask_epi8(hit) as u32;
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += 16;
    }
    find_start_code_scalar(bytes, i)
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn find_start_code_neon(bytes: &[u8], start: usize) -> Option<usize> {
    use std::arch::aarch64::*;

    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let zero = vdupq_n_u8(0);
    let one = vdupq_n_u8(1);
    let mut i = start;
    while i + 18 <= len {
        // SAFETY: `i + 18 <= len` guarantees `i..i+18` is in-bounds for all three
        // unaligned 16-byte loads (`i`, `i+1`, `i+2`).
        let (v0, v1, v2) = unsafe {
            (
                vld1q_u8(ptr.add(i)),
                vld1q_u8(ptr.add(i + 1)),
                vld1q_u8(ptr.add(i + 2)),
            )
        };
        let hit = vandq_u8(
            vandq_u8(vceqq_u8(v0, zero), vceqq_u8(v1, zero)),
            vceqq_u8(v2, one),
        );
        if vmaxvq_u8(hit) != 0 {
            return find_start_code_scalar(bytes, i);
        }
        i += 16;
    }
    find_start_code_scalar(bytes, i)
}

#[inline]
fn find_start_code(bytes: &[u8], start: usize) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 availability verified above.
            unsafe { find_start_code_avx2(bytes, start) }
        } else {
            // SAFETY: SSE2 is baseline on x86_64.
            unsafe { find_start_code_sse2(bytes, start) }
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is baseline on aarch64.
        unsafe { find_start_code_neon(bytes, start) }
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        find_start_code_scalar(bytes, start)
    }
}

/// Calls `visit` for every Annex-B NAL unit header byte without allocating.
#[cfg_attr(not(feature = "media"), allow(dead_code))]
fn visit_annex_b_nal_headers(bytes: &[u8], mut visit: impl FnMut(u8)) -> Result<()> {
    if bytes.len() > 32 * 1024 * 1024 {
        bail!("access unit exceeds the size limit");
    }
    let mut found = false;
    let mut offset = 0_usize;
    while let Some(pos) = find_start_code(bytes, offset) {
        let header = pos + 3;
        let Some(&byte) = bytes.get(header) else {
            bail!("access unit ends after a start code");
        };
        found = true;
        visit(byte);
        offset = header + 1;
    }
    if !found {
        bail!("access unit contains no Annex-B NAL units");
    }
    Ok(())
}

/// H.264 profile constraints that matter to the encoder. `Main` and `High` both
/// permit CABAC; constraint_set0 in profile-iop means the bitstream is constrained
/// to Baseline even when profile_idc is Main (RFC 6184 §8.1 / H.264 §A.2).
#[cfg_attr(not(feature = "media"), allow(dead_code))]
pub fn annex_b_nal_headers(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut headers = Vec::new();
    visit_annex_b_nal_headers(bytes, |header| headers.push(header))?;
    Ok(headers)
}

const AV1_OBU_SEQUENCE_HEADER: u8 = 1;
const AV1_OBU_TEMPORAL_DELIMITER: u8 = 2;
const AV1_OBU_FRAME_HEADER: u8 = 3;
const AV1_OBU_FRAME: u8 = 6;
const AV1_OBU_PADDING: u8 = 15;

struct Av1Summary {
    sequence_header: bool,
    key_frame: bool,
    frames: usize,
}

fn next_av1_obu(bytes: &[u8], offset: usize) -> Result<(u8, usize, usize)> {
    let header = bytes[offset];
    if header & 0x80 != 0 {
        bail!("AV1 OBU forbidden bit is set");
    }
    let obu_type = (header >> 3) & 0x0f;
    let has_extension = header & 0x04 != 0;
    if header & 0x02 == 0 {
        bail!("AV1 OBU has no size field");
    }
    let mut cursor = offset + 1;
    if has_extension {
        if cursor >= bytes.len() {
            bail!("AV1 OBU extension header is truncated");
        }
        cursor += 1;
    }
    let mut size = 0_usize;
    let mut shift = 0;
    loop {
        let Some(&byte) = bytes.get(cursor) else {
            bail!("AV1 OBU size is truncated");
        };
        cursor += 1;
        size |= usize::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift > 28 {
            bail!("AV1 OBU size is too large");
        }
    }
    let end = cursor
        .checked_add(size)
        .filter(|end| *end <= bytes.len())
        .ok_or_else(|| anyhow::anyhow!("AV1 OBU exceeds the temporal unit"))?;
    Ok((obu_type, cursor, end))
}

/// Single-pass inspection of an AV1 temporal unit's OBUs.
#[cfg_attr(not(all(feature = "media", windows)), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Av1AccessUnit {
    first_padding: Option<usize>,
    /// Byte range of the first non-empty `OBU_SEQUENCE_HEADER` (including OBU header/size), if any.
    pub sequence_header: Option<std::ops::Range<usize>>,
    /// Byte offset immediately after a leading `OBU_TEMPORAL_DELIMITER`, or `0`.
    pub temporal_delimiter_end: usize,
    /// Whether any `OBU_FRAME_HEADER` or `OBU_FRAME` in the temporal unit is a coded keyframe.
    pub coded_keyframe: bool,
    /// Number of `OBU_FRAME_HEADER` / `OBU_FRAME` OBUs in the temporal unit.
    pub frames: usize,
}

#[cfg_attr(not(all(feature = "media", windows)), allow(dead_code))]
pub fn inspect_av1_access_unit(bytes: &[u8]) -> Result<Av1AccessUnit> {
    if bytes.len() > 32 * 1024 * 1024 {
        bail!("AV1 temporal unit exceeds the size limit");
    }
    let mut info = Av1AccessUnit {
        first_padding: None,
        sequence_header: None,
        temporal_delimiter_end: 0,
        coded_keyframe: false,
        frames: 0,
    };
    let mut offset = 0_usize;
    while offset < bytes.len() {
        let (obu_type, payload_start, end) = next_av1_obu(bytes, offset)?;
        let payload_len = end - payload_start;
        match obu_type {
            AV1_OBU_PADDING if info.first_padding.is_none() => info.first_padding = Some(offset),
            AV1_OBU_TEMPORAL_DELIMITER if offset == 0 => {
                info.temporal_delimiter_end = end;
            }
            AV1_OBU_SEQUENCE_HEADER if payload_len > 0 && info.sequence_header.is_none() => {
                info.sequence_header = Some(offset..end);
            }
            AV1_OBU_FRAME_HEADER | AV1_OBU_FRAME if payload_len > 0 => {
                info.frames += 1;
                // show_existing_frame = 0 followed by frame_type = KEY_FRAME (0).
                if bytes[payload_start] & 0xe0 == 0 {
                    info.coded_keyframe = true;
                }
            }
            _ => {}
        }
        offset = end;
    }
    Ok(info)
}

fn av1_summary(bytes: &[u8]) -> Result<Av1Summary> {
    let info = inspect_av1_access_unit(bytes)?;
    Ok(Av1Summary {
        sequence_header: info.sequence_header.is_some(),
        key_frame: info.coded_keyframe,
        frames: info.frames,
    })
}

/// Extracts the first non-empty `OBU_SEQUENCE_HEADER` from an AV1 OBU stream or an
/// `AV1CodecConfigurationRecord` (`av1C`, 4-byte header with marker `0x81` followed by
/// `configOBUs`, as returned by some Media Foundation AV1 MFTs in `MF_MT_MPEG_SEQUENCE_HEADER`).
#[cfg_attr(not(all(feature = "media", windows)), allow(dead_code))]
pub fn extract_av1_sequence_header(bytes: &[u8]) -> Option<Vec<u8>> {
    fn scan_raw(slice: &[u8]) -> Option<Vec<u8>> {
        let mut offset = 0_usize;
        while offset < slice.len() {
            let (obu_type, payload_start, end) = next_av1_obu(slice, offset).ok()?;
            if obu_type == AV1_OBU_SEQUENCE_HEADER && end > payload_start {
                return Some(slice[offset..end].to_vec());
            }
            offset = end;
        }
        None
    }

    if let Some(seq) = scan_raw(bytes) {
        return Some(seq);
    }
    // AV1CodecConfigurationRecord (av1C): byte 0 = (marker=1 << 7) | version=1 == 0x81,
    // followed by 3 bytes of profile/level/bitdepth flags, then configOBUs.
    if bytes.len() > 4 && bytes[0] == 0x81 {
        return scan_raw(&bytes[4..]);
    }
    None
}

/// Inserts a cached AV1 `OBU_SEQUENCE_HEADER` into a coded keyframe temporal unit,
/// placing it immediately after any leading `OBU_TEMPORAL_DELIMITER` so the temporal
/// unit stays spec-compliant (AV1 §5.6 / §7.5).
#[cfg(test)]
pub fn prepend_av1_sequence_header(sequence_header: &[u8], access_unit: &mut Vec<u8>) {
    let insert_at = if !access_unit.is_empty()
        && let Ok((AV1_OBU_TEMPORAL_DELIMITER, _, end)) = next_av1_obu(access_unit, 0)
    {
        end
    } else {
        0
    };
    prepend_av1_sequence_header_at(sequence_header, insert_at, access_unit);
}

/// Inserts a cached AV1 `OBU_SEQUENCE_HEADER` at a precomputed offset (immediately
/// after any leading `OBU_TEMPORAL_DELIMITER`) without re-parsing the leading OBU.
/// Reuse a warm output buffer when the header fits. Otherwise copy the
/// payload directly to its final offset in a right-sized allocation.
#[cfg_attr(not(all(feature = "media", windows)), allow(dead_code))]
pub fn prepend_av1_sequence_header_at(
    sequence_header: &[u8],
    insert_at: usize,
    access_unit: &mut Vec<u8>,
) {
    if sequence_header.is_empty() {
        return;
    }
    let old_len = access_unit.len();
    let insert_at = insert_at.min(old_len);
    let seq_len = sequence_header.len();
    if access_unit.capacity() - old_len < seq_len {
        let mut rebuilt = Vec::with_capacity(old_len + seq_len);
        rebuilt.extend_from_slice(&access_unit[..insert_at]);
        rebuilt.extend_from_slice(sequence_header);
        rebuilt.extend_from_slice(&access_unit[insert_at..]);
        *access_unit = rebuilt;
        return;
    }
    access_unit.resize(old_len + seq_len, 0);
    access_unit.copy_within(insert_at..old_len, insert_at + seq_len);
    access_unit[insert_at..insert_at + seq_len].copy_from_slice(sequence_header);
}

/// Validate before moving bytes, and refresh header offsets after compaction.
#[cfg_attr(not(feature = "media"), allow(dead_code))]
pub fn prepare_av1_access_unit(bytes: &mut Vec<u8>) -> Result<Av1AccessUnit> {
    let info = inspect_av1_access_unit(bytes)?;
    let Some(first) = info.first_padding else {
        return Ok(info);
    };
    let mut write = first;
    let mut read = first;
    while read < bytes.len() {
        let (obu_type, _, end) = next_av1_obu(bytes, read)?;
        if obu_type != AV1_OBU_PADDING {
            bytes.copy_within(read..end, write);
            write += end - read;
        }
        read = end;
    }
    bytes.truncate(write);
    inspect_av1_access_unit(bytes)
}

#[inline]
fn annex_b_nal_start(bytes: &[u8], sc_pos: usize) -> usize {
    if sc_pos > 0 && bytes[sc_pos - 1] == 0 {
        sc_pos - 1
    } else {
        sc_pos
    }
}

fn prepare_annex_b(
    bytes: &mut Vec<u8>,
    is_key: impl Fn(u8) -> bool,
    is_filler: impl Fn(u8) -> bool,
) -> bool {
    let mut key = false;
    let mut filler = false;
    if visit_annex_b_nal_headers(bytes, |header| {
        key |= is_key(header);
        filler |= is_filler(header);
    })
    .is_err()
    {
        return false;
    }
    if !filler {
        return key;
    }

    let len = bytes.len();
    let Some(mut cur_sc) = find_start_code(bytes, 0) else {
        return false;
    };
    let mut cur_start = annex_b_nal_start(bytes, cur_sc);
    let mut write = cur_start;
    loop {
        let header = bytes[cur_sc + 3];
        let next_sc = find_start_code(bytes, cur_sc + 4);
        let cur_end = match next_sc {
            Some(pos) => annex_b_nal_start(bytes, pos),
            None => len,
        };
        if !is_filler(header) {
            if write != cur_start {
                bytes.copy_within(cur_start..cur_end, write);
            }
            write += cur_end - cur_start;
        }
        match next_sc {
            Some(pos) => {
                cur_sc = pos;
                cur_start = cur_end;
            }
            None => break,
        }
    }
    bytes.truncate(write);
    key
}

/// Classify the frame and look for padding in the same header walk.
#[cfg_attr(not(feature = "media"), allow(dead_code))]
pub fn prepare_access_unit(codec: VideoCodec, bytes: &mut Vec<u8>) -> bool {
    match codec {
        VideoCodec::H264 => prepare_annex_b(bytes, |h| h & 0x1f == 5, |h| h & 0x1f == 12),
        VideoCodec::Hevc => prepare_annex_b(
            bytes,
            |h| (16..=21).contains(&((h >> 1) & 0x3f)),
            |h| (h >> 1) & 0x3f == 38,
        ),
        VideoCodec::Av1 => prepare_av1_access_unit(bytes)
            .is_ok_and(|info| info.sequence_header.is_some() && info.coded_keyframe),
    }
}

/// Whether an encoded access unit starts with a coded keyframe, even if the
/// encoder omitted in-band sequence headers (e.g. a forced AV1 IDR from a
/// Windows MFT that needs cached parameter sets prepended).
#[cfg(test)]
pub fn is_coded_keyframe(codec: VideoCodec, bytes: &[u8]) -> bool {
    match codec {
        VideoCodec::H264 | VideoCodec::Hevc => is_keyframe(codec, bytes),
        VideoCodec::Av1 => av1_summary(bytes).is_ok_and(|summary| summary.key_frame),
    }
}

/// Whether an encoded access unit can start decoding without earlier frames.
#[cfg_attr(not(feature = "media"), allow(dead_code))]
pub fn is_keyframe(codec: VideoCodec, bytes: &[u8]) -> bool {
    match codec {
        VideoCodec::H264 => {
            let mut key = false;
            visit_annex_b_nal_headers(bytes, |header| {
                if header & 0x1f == 5 {
                    key = true;
                }
            })
            .is_ok()
                && key
        }
        VideoCodec::Hevc => {
            let mut key = false;
            visit_annex_b_nal_headers(bytes, |header| {
                if (16..=21).contains(&((header >> 1) & 0x3f)) {
                    key = true;
                }
            })
            .is_ok()
                && key
        }
        VideoCodec::Av1 => {
            av1_summary(bytes).is_ok_and(|summary| summary.sequence_header && summary.key_frame)
        }
    }
}

/// Whether the stream configuration (SPS/PPS, VPS/SPS/PPS or AV1 sequence header) is present.
#[cfg_attr(not(all(feature = "media", windows)), allow(dead_code))]
pub fn has_parameter_sets(codec: VideoCodec, bytes: &[u8]) -> bool {
    match codec {
        VideoCodec::H264 => {
            let (mut sps, mut pps) = (false, false);
            visit_annex_b_nal_headers(bytes, |header| match header & 0x1f {
                7 => sps = true,
                8 => pps = true,
                _ => {}
            })
            .is_ok()
                && sps
                && pps
        }
        VideoCodec::Hevc => {
            let (mut vps, mut sps, mut pps) = (false, false, false);
            visit_annex_b_nal_headers(bytes, |header| match (header >> 1) & 0x3f {
                32 => vps = true,
                33 => sps = true,
                34 => pps = true,
                _ => {}
            })
            .is_ok()
                && vps
                && sps
                && pps
        }
        VideoCodec::Av1 => av1_summary(bytes).is_ok_and(|summary| summary.sequence_header),
    }
}

/// Rejects an opening access unit that a fresh decoder could not start from.
#[cfg_attr(not(feature = "media"), allow(dead_code))]
pub fn validate_initial_access_unit(codec: VideoCodec, bytes: &[u8]) -> Result<()> {
    match codec {
        VideoCodec::H264 => {
            let (mut idr, mut sps, mut pps) = (false, false, false);
            visit_annex_b_nal_headers(bytes, |header| match header & 0x1f {
                5 => idr = true,
                7 => sps = true,
                8 => pps = true,
                _ => {}
            })?;
            if !(idr && sps && pps) {
                bail!("first H.264 access unit did not contain IDR, SPS and PPS");
            }
        }
        VideoCodec::Hevc => {
            let (mut irap, mut vps, mut sps, mut pps) = (false, false, false, false);
            visit_annex_b_nal_headers(bytes, |header| match (header >> 1) & 0x3f {
                16..=21 => irap = true,
                32 => vps = true,
                33 => sps = true,
                34 => pps = true,
                _ => {}
            })?;
            if !(irap && vps && sps && pps) {
                bail!("first HEVC access unit did not contain IRAP, VPS, SPS and PPS");
            }
        }
        VideoCodec::Av1 => {
            let summary = av1_summary(bytes)?;
            if !summary.sequence_header || !summary.key_frame || summary.frames == 0 {
                bail!("first AV1 temporal unit did not contain a sequence header and key frame");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: &[VideoCodec] = &[VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264];

    #[test]
    fn host_codec_registry_keeps_h264_and_orders_by_efficiency() {
        set_host_codecs(&[VideoCodec::H264, VideoCodec::Av1, VideoCodec::Hevc]);
        assert_eq!(host_codecs(), ALL);
        withdraw_host_codec(VideoCodec::Av1);
        withdraw_host_codec(VideoCodec::H264);
        assert_eq!(host_codecs(), [VideoCodec::Hevc, VideoCodec::H264]);
        set_host_codecs(&[]);
        assert_eq!(host_codecs(), [VideoCodec::H264]);
    }

    #[test]
    fn detects_keyframes_per_codec() {
        let h264 = [0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1];
        assert!(is_keyframe(VideoCodec::H264, &h264));
        assert!(validate_initial_access_unit(VideoCodec::H264, &h264).is_ok());
        assert!(has_parameter_sets(VideoCodec::H264, &h264));
        assert!(!has_parameter_sets(VideoCodec::H264, &h264[10..]));
        assert!(!is_keyframe(VideoCodec::H264, &[0, 0, 1, 0x41, 1]));

        let hevc = [
            0, 0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 1, 0, 0, 1, 0x44, 1, 0, 0, 1, 0x26, 1,
        ];
        assert!(is_keyframe(VideoCodec::Hevc, &hevc));
        assert!(validate_initial_access_unit(VideoCodec::Hevc, &hevc).is_ok());
        assert!(has_parameter_sets(VideoCodec::Hevc, &hevc));
        assert!(!is_keyframe(VideoCodec::Hevc, &[0, 0, 1, 0x02, 1]));
        assert!(validate_initial_access_unit(VideoCodec::Hevc, &[0, 0, 1, 0x26, 1]).is_err());

        // Temporal delimiter, sequence header, then a key frame OBU.
        let av1_key = [0x12, 0x00, 0x0a, 0x02, 0xaa, 0xbb, 0x32, 0x02, 0x10, 0x00];
        assert!(is_keyframe(VideoCodec::Av1, &av1_key));
        assert!(validate_initial_access_unit(VideoCodec::Av1, &av1_key).is_ok());
        assert!(has_parameter_sets(VideoCodec::Av1, &av1_key));
        let av1_inter = [0x12, 0x00, 0x32, 0x02, 0x30, 0x00];
        assert!(!is_keyframe(VideoCodec::Av1, &av1_inter));
        assert!(validate_initial_access_unit(VideoCodec::Av1, &av1_inter).is_err());
        assert!(!is_keyframe(VideoCodec::Av1, &[0x32, 0x09, 0x10]));
    }

    #[test]
    fn av1_obu_parsing_handles_keyframes_extensions_and_malformed_inputs() {
        // Forced AV1 IDR without sequence header: coded keyframe, not self-contained keyframe.
        let forced_idr_with_td = [0x12, 0x00, 0x32, 0x02, 0x00, 0x00];
        assert!(is_coded_keyframe(VideoCodec::Av1, &forced_idr_with_td));
        assert!(!is_keyframe(VideoCodec::Av1, &forced_idr_with_td));
        assert!(!has_parameter_sets(VideoCodec::Av1, &forced_idr_with_td));
        assert!(validate_initial_access_unit(VideoCodec::Av1, &forced_idr_with_td).is_err());

        // OBU_FRAME_HEADER (type 3 -> 0x1a) with extension byte (0x1e) and multi-byte LEB128 size.
        let mut ext_key = vec![0x0a, 0x02, 0xaa, 0xbb, 0x1e, 0x00, 0x82, 0x00, 0x10, 0x00];
        assert!(is_coded_keyframe(VideoCodec::Av1, &ext_key));
        assert!(is_keyframe(VideoCodec::Av1, &ext_key));
        assert!(validate_initial_access_unit(VideoCodec::Av1, &ext_key).is_ok());

        // show_existing_frame = 1 (0x80) is not a coded keyframe even when frame_type bits are 0.
        let show_existing = [0x0a, 0x02, 0xaa, 0xbb, 0x32, 0x02, 0x80, 0x00];
        assert!(!is_coded_keyframe(VideoCodec::Av1, &show_existing));
        assert!(!is_keyframe(VideoCodec::Av1, &show_existing));

        // Empty 0-byte sequence header or 0-byte frame OBU must be rejected.
        let empty_seq = [0x0a, 0x00, 0x32, 0x02, 0x10, 0x00];
        assert!(!has_parameter_sets(VideoCodec::Av1, &empty_seq));
        assert!(!is_keyframe(VideoCodec::Av1, &empty_seq));
        let empty_frame = [0x0a, 0x02, 0xaa, 0xbb, 0x32, 0x00];
        assert!(!is_coded_keyframe(VideoCodec::Av1, &empty_frame));
        assert!(validate_initial_access_unit(VideoCodec::Av1, &empty_frame).is_err());

        // Malformed OBUs: forbidden bit, missing size field, truncated extension, truncated/oversized LEB128, overrun.
        for malformed in [
            &[0x8a, 0x02, 0xaa, 0xbb][..],                   // forbidden bit set
            &[0x08, 0xaa, 0xbb][..],                         // obu_has_size_field == 0
            &[0x1e][..],                                     // truncated extension header
            &[0x32, 0x80][..],                               // truncated LEB128
            &[0x32, 0x80, 0x80, 0x80, 0x80, 0x80, 0x01][..], // oversized LEB128 (>28 shift)
            &[0x32, 0x05, 0x00, 0x00][..],                   // payload exceeds buffer
        ] {
            assert!(!is_coded_keyframe(VideoCodec::Av1, malformed));
            assert!(!has_parameter_sets(VideoCodec::Av1, malformed));
            assert!(validate_initial_access_unit(VideoCodec::Av1, malformed).is_err());
        }
        ext_key.clear();
        assert!(!is_coded_keyframe(VideoCodec::Av1, &ext_key));
    }

    #[test]
    fn av1_sequence_header_extraction_and_prepending_preserve_temporal_delimiter() {
        let seq_obu = [0x0a, 0x03, 0x11, 0x22, 0x33];
        // 1) Extract from an in-band temporal unit (TD + Sequence Header + Key Frame).
        let mut initial_tu = vec![0x12, 0x00];
        initial_tu.extend_from_slice(&seq_obu);
        initial_tu.extend_from_slice(&[0x32, 0x02, 0x10, 0x00]);
        assert_eq!(
            extract_av1_sequence_header(&initial_tu).as_deref(),
            Some(seq_obu.as_slice())
        );

        // 2) Extract from an AV1CodecConfigurationRecord (av1C) blob returned by MF_MT_MPEG_SEQUENCE_HEADER.
        let mut av1c = vec![0x81, 0x04, 0x0c, 0x00];
        av1c.extend_from_slice(&seq_obu);
        assert_eq!(
            extract_av1_sequence_header(&av1c).as_deref(),
            Some(seq_obu.as_slice())
        );

        // 3) Prepending to a forced IDR that starts with OBU_TEMPORAL_DELIMITER places the
        //    sequence header AFTER the temporal delimiter, not before it.
        let mut forced_idr = vec![0x12, 0x00, 0x32, 0x02, 0x10, 0x00];
        prepend_av1_sequence_header(&seq_obu, &mut forced_idr);
        assert_eq!(&forced_idr[0..2], &[0x12, 0x00]);
        assert_eq!(&forced_idr[2..7], &seq_obu);
        assert_eq!(&forced_idr[7..], &[0x32, 0x02, 0x10, 0x00]);
        assert!(validate_initial_access_unit(VideoCodec::Av1, &forced_idr).is_ok());

        // 4) Prepending to a forced IDR without a leading temporal delimiter places it at offset 0.
        let mut no_td_idr = vec![0x32, 0x02, 0x10, 0x00];
        prepend_av1_sequence_header(&seq_obu, &mut no_td_idr);
        assert_eq!(&no_td_idr[0..5], &seq_obu);
        assert!(validate_initial_access_unit(VideoCodec::Av1, &no_td_idr).is_ok());
    }

    #[test]
    fn inspect_av1_access_unit_extracts_header_range_and_delimiter_in_one_pass() {
        let seq = vec![0x0a, 0x04, 0x00, 0x00, 0x00, 0x42];
        let mut with_td = vec![0x12, 0x00];
        with_td.extend_from_slice(&seq);
        with_td.extend_from_slice(&[0x32, 0x02, 0x00, 0xaa]);
        let info = inspect_av1_access_unit(&with_td).unwrap();
        assert_eq!(info.temporal_delimiter_end, 2);
        assert_eq!(info.sequence_header, Some(2..8));
        assert_eq!(&with_td[info.sequence_header.unwrap()], seq.as_slice());
        assert!(info.coded_keyframe);
        assert_eq!(info.frames, 1);

        let forced_idr = vec![0x12, 0x00, 0x32, 0x02, 0x00, 0xaa];
        let forced_info = inspect_av1_access_unit(&forced_idr).unwrap();
        assert_eq!(forced_info.temporal_delimiter_end, 2);
        assert_eq!(forced_info.sequence_header, None);
        assert!(forced_info.coded_keyframe);

        let delta = vec![0x12, 0x00, 0x32, 0x02, 0x20, 0xaa];
        let delta_info = inspect_av1_access_unit(&delta).unwrap();
        assert_eq!(delta_info.temporal_delimiter_end, 2);
        assert_eq!(delta_info.sequence_header, None);
        assert!(!delta_info.coded_keyframe);
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --features media codec::tests::benchmark_av1_access_unit_pipeline -- --ignored --nocapture"]
    fn benchmark_av1_access_unit_pipeline() {
        fn push_obu(out: &mut Vec<u8>, obu_type: u8, payload: &[u8]) {
            out.push((obu_type << 3) | 0x02);
            let mut n = payload.len();
            loop {
                let mut byte = (n & 0x7f) as u8;
                n >>= 7;
                if n != 0 {
                    byte |= 0x80;
                }
                out.push(byte);
                if n == 0 {
                    break;
                }
            }
            out.extend_from_slice(payload);
        }

        // Realistic multi-OBU AV1 gaming temporal units: temporal delimiter,
        // sequence header (on IDRs), metadata OBU, frame header, and multiple
        // tile-group OBUs matching 1080p60 and 4K60 gaming bitstreams.
        let seq_payload = [
            0x02, 0x00, 0x00, 0x05, 0x5d, 0xa7, 0xfb, 0x8d, 0x5f, 0x30, 0x08,
        ];
        let meta_payload = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        let mut rng = 0x9e37_79b9_u32;
        let mut next_bytes = |len: usize| -> Vec<u8> {
            (0..len)
                .map(|_| {
                    rng ^= rng << 13;
                    rng ^= rng >> 17;
                    rng ^= rng << 5;
                    rng as u8
                })
                .collect()
        };

        let mut make_av1_au = |payload_kb: usize, keyframe: bool, with_seq: bool, tiles: usize| {
            let mut au = Vec::with_capacity(payload_kb * 1024 + 256);
            push_obu(&mut au, AV1_OBU_TEMPORAL_DELIMITER, &[]);
            if with_seq {
                push_obu(&mut au, AV1_OBU_SEQUENCE_HEADER, &seq_payload);
            }
            push_obu(&mut au, 5, &meta_payload); // OBU_METADATA
            let frame_hdr = if keyframe {
                [0x00, 0x11, 0x22, 0x33]
            } else {
                [0x20, 0x11, 0x22, 0x33]
            };
            push_obu(&mut au, AV1_OBU_FRAME_HEADER, &frame_hdr);
            let tile_bytes = (payload_kb * 1024) / tiles.max(1);
            for _ in 0..tiles {
                let tile = next_bytes(tile_bytes);
                push_obu(&mut au, 4, &tile); // OBU_TILE_GROUP
            }
            au
        };

        for (label, payload_kb, keyframe, with_seq, tiles) in [
            (
                "1080p60 AV1 delta    (36 KB, 4 tiles) ",
                36usize,
                false,
                false,
                4usize,
            ),
            (
                "1080p60 AV1 keyframe (180 KB, 8 tiles)",
                180usize,
                true,
                true,
                8usize,
            ),
            (
                "4K60    AV1 delta    (96 KB, 8 tiles) ",
                96usize,
                false,
                false,
                8usize,
            ),
            (
                "4K60    AV1 keyframe (450 KB, 16 tiles)",
                450usize,
                true,
                true,
                16usize,
            ),
        ] {
            let au = make_av1_au(payload_kb, keyframe, with_seq, tiles);
            let samples = 200;
            let batch = 256;

            // Old pipeline: repair_access_unit_headers (2 passes on keyframe) +
            // producer is_keyframe + slot incoming + slot occupied + consumer is_keyframe.
            let mut old_ns = Vec::with_capacity(samples);
            for _ in 0..samples {
                let t = std::time::Instant::now();
                for _ in 0..batch {
                    let coded = is_coded_keyframe(VideoCodec::Av1, &au);
                    let has_ps = if coded {
                        has_parameter_sets(VideoCodec::Av1, &au)
                    } else {
                        false
                    };
                    let prod_key = is_keyframe(VideoCodec::Av1, &au);
                    let slot_in = is_keyframe(VideoCodec::Av1, &au);
                    let slot_cur = is_keyframe(VideoCodec::Av1, &au);
                    let cons_key = is_keyframe(VideoCodec::Av1, &au);
                    std::hint::black_box((coded, has_ps, prod_key, slot_in, slot_cur, cons_key));
                }
                old_ns.push(t.elapsed().as_nanos() as f64 / batch as f64);
            }

            // New pipeline: single-pass inspect_av1_access_unit + single producer is_keyframe
            // (cached across EncodedFrameSlot, ReferenceRecovery, and UDP send).
            let mut new_ns = Vec::with_capacity(samples);
            for _ in 0..samples {
                let t = std::time::Instant::now();
                for _ in 0..batch {
                    let info = inspect_av1_access_unit(&au).unwrap();
                    let prod_key = is_keyframe(VideoCodec::Av1, &au);
                    std::hint::black_box((
                        info.coded_keyframe,
                        info.sequence_header.is_some(),
                        prod_key,
                    ));
                }
                new_ns.push(t.elapsed().as_nanos() as f64 / batch as f64);
            }

            old_ns.sort_by(|a, b| a.total_cmp(b));
            new_ns.sort_by(|a, b| a.total_cmp(b));
            let old_p50 = old_ns[samples / 2];
            let new_p50 = new_ns[samples / 2];
            let old_p95 = old_ns[(samples * 95) / 100];
            let new_p95 = new_ns[(samples * 95) / 100];
            println!(
                "{label} | old P50={old_p50:.1}ns P95={old_p95:.1}ns | new P50={new_p50:.1}ns P95={new_p95:.1}ns ({:.2}x)",
                old_p50 / new_p50.max(0.1),
            );
        }
    }

    fn reference_annex_b_nal_headers(bytes: &[u8]) -> Result<Vec<u8>> {
        let mut headers = Vec::new();
        let mut offset = 0_usize;
        while offset + 3 < bytes.len() {
            let start_length = if bytes[offset..].starts_with(&[0, 0, 0, 1]) {
                4
            } else if bytes[offset..].starts_with(&[0, 0, 1]) {
                3
            } else {
                offset += 1;
                continue;
            };
            let header = offset + start_length;
            let Some(&byte) = bytes.get(header) else {
                bail!("access unit ends after a start code");
            };
            headers.push(byte);
            offset = header + 1;
        }
        if headers.is_empty() {
            bail!("access unit contains no Annex-B NAL units");
        }
        Ok(headers)
    }

    #[test]
    fn fast_annex_b_scanner_matches_reference_including_edge_cases() {
        let cases: &[&[u8]] = &[
            &[
                0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x68, 0xce, 0, 0, 0, 0, 1, 0x65, 0x88,
            ],
            &[0, 0, 1, 0x41, 0, 0, 3, 0, 0, 3, 1, 0, 0, 0, 1, 0x41, 0xff],
            &[0xff, 0, 0, 1, 0x67, 0, 0, 0, 1, 0x68, 0, 0, 1, 0x65, 0xaa],
        ];
        for case in cases {
            assert_eq!(
                annex_b_nal_headers(case).unwrap(),
                reference_annex_b_nal_headers(case).unwrap()
            );
        }
        assert!(annex_b_nal_headers(&[0, 0, 0, 1, 0x65, 0, 0, 0, 1]).is_err());
        assert!(annex_b_nal_headers(&[1, 2, 3, 4, 5]).is_err());
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --features media codec::tests::benchmark_annex_b_scan -- --ignored --nocapture"]
    fn benchmark_annex_b_scan() {
        // Synthetic H.264 access units with full-range entropy bytes encoded as
        // EBSP, so payload zeros and ones exercise the scanner's fallback path.
        for (label, payload_kb, keyframe) in [
            ("1080p P-frame (64 KB) ", 64usize, false),
            ("1080p IDR     (256 KB)", 256usize, true),
            ("4K IDR        (512 KB)", 512usize, true),
        ] {
            let mut au = Vec::with_capacity(payload_kb * 1024 + 64);
            if keyframe {
                au.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2a, 0xac, 0xd9]);
                au.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb]);
                au.extend_from_slice(&[0, 0, 0, 1, 0x65]);
            } else {
                au.extend_from_slice(&[0, 0, 0, 1, 0x41]);
            }
            let payload_start = au.len();
            let mut state = 0x1234_5678_u32;
            let entropy = std::iter::from_fn(|| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                Some(state as u8)
            });
            // Include an unescaped 0x00 0x01 pair and all four escape cases in
            // every size, even when the random bytes contain no rare zero runs.
            let prefix = [0, 1, 0, 0, 0, 0, 1, 0, 0, 2, 0, 0, 3];
            let mut zeros = 0;
            for byte in prefix.into_iter().chain(entropy).take(payload_kb * 1024) {
                if zeros == 2 && byte <= 3 {
                    au.push(3);
                    zeros = 0;
                }
                au.push(byte);
                zeros = if byte == 0 { zeros + 1 } else { 0 };
            }
            let payload = &au[payload_start..];
            assert!(payload.windows(2).any(|bytes| bytes == [0, 1]));
            for byte in 0..=3 {
                assert!(payload.windows(4).any(|bytes| bytes == [0, 0, 3, byte]));
            }
            assert!(
                !payload
                    .windows(3)
                    .any(|bytes| { bytes[0] == 0 && bytes[1] == 0 && bytes[2] <= 2 })
            );
            let expected_headers = if keyframe {
                vec![0x67, 0x68, 0x65]
            } else {
                vec![0x41]
            };
            assert_eq!(annex_b_nal_headers(&au).unwrap(), expected_headers);
            assert_eq!(
                reference_annex_b_nal_headers(&au).unwrap(),
                expected_headers
            );
            assert_eq!(is_keyframe(VideoCodec::H264, &au), keyframe);
            let iters = 200;
            let mut ref_us = Vec::with_capacity(iters);
            for _ in 0..iters {
                let t = std::time::Instant::now();
                let key = reference_annex_b_nal_headers(&au)
                    .is_ok_and(|h| h.iter().any(|b| b & 0x1f == 5));
                std::hint::black_box(key);
                ref_us.push(t.elapsed().as_secs_f64() * 1_000_000.0);
            }
            let mut fast_us = Vec::with_capacity(iters);
            for _ in 0..iters {
                let t = std::time::Instant::now();
                let key = is_keyframe(VideoCodec::H264, &au);
                std::hint::black_box(key);
                fast_us.push(t.elapsed().as_secs_f64() * 1_000_000.0);
            }
            ref_us.sort_by(|a, b| a.total_cmp(b));
            fast_us.sort_by(|a, b| a.total_cmp(b));
            println!(
                "{label} | old P50={:.1}us P95={:.1}us | new P50={:.1}us P95={:.1}us ({:.2}x)",
                ref_us[iters / 2],
                ref_us[(iters * 95) / 100],
                fast_us[iters / 2],
                fast_us[(iters * 95) / 100],
                ref_us[iters / 2] / fast_us[iters / 2],
            );
        }
    }

    #[test]
    fn simd_start_code_matches_scalar_on_boundary_and_adversarial_inputs() {
        let scalar_headers = |bytes: &[u8]| -> Option<Vec<u8>> {
            let mut out = Vec::new();
            let mut offset = 0usize;
            while let Some(pos) = find_start_code_scalar(bytes, offset) {
                let header = pos + 3;
                let &byte = bytes.get(header)?;
                out.push(byte);
                offset = header + 1;
            }
            (!out.is_empty()).then_some(out)
        };

        // Test every alignment around 16/18/32/34-byte SIMD boundaries and overlapping [0,0,1] patterns.
        let mut seed = 0x1234_5678_9abc_def0u64;
        for len in 0..=160 {
            let mut buf = vec![0u8; len];
            for b in &mut buf {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                // Bias heavily toward 0x00 and 0x01 to stress false starts and overlaps.
                *b = match (seed >> 56) % 5 {
                    0 | 1 => 0,
                    2 => 1,
                    3 => 2,
                    _ => (seed >> 48) as u8,
                };
            }
            let expected = scalar_headers(&buf);
            let actual = annex_b_nal_headers(&buf).ok();
            assert_eq!(actual, expected, "mismatch for len={len} buf={buf:?}");
        }

        // Explicitly verify trailing dangling start code across SIMD chunk boundaries.
        for pad in [0usize, 15, 16, 17, 31, 32, 33, 34, 63, 64] {
            let mut buf = vec![0xAAu8; pad];
            buf.extend_from_slice(&[0, 0, 1, 0x65]);
            buf.extend_from_slice(&[0xBBu8; 37]);
            buf.extend_from_slice(&[0, 0, 1]);
            assert!(annex_b_nal_headers(&buf).is_err());
            assert!(scalar_headers(&buf).is_none());
        }
    }

    #[test]
    fn prepend_av1_sequence_header_at_inserts_in_place_without_reallocating() {
        let seq = [
            0x0a, 0x0b, 0x02, 0x00, 0x00, 0x05, 0x5d, 0xa7, 0xfb, 0x8d, 0x5f, 0x30, 0x08,
        ];
        // Pre-warmed recycled buffer with spare capacity: pointer must not move.
        let mut au = Vec::with_capacity(256 * 1024);
        au.extend_from_slice(&[0x12, 0x00]); // OBU_TEMPORAL_DELIMITER
        au.extend_from_slice(&[0x32, 0x04, 0x00, 0x11, 0x22, 0x33]); // OBU_FRAME
        let ptr_before = au.as_ptr();

        prepend_av1_sequence_header_at(&seq, 2, &mut au);
        assert_eq!(au.as_ptr(), ptr_before);
        assert_eq!(&au[..2], &[0x12, 0x00]);
        assert_eq!(&au[2..2 + seq.len()], &seq);
        assert_eq!(&au[2 + seq.len()..], &[0x32, 0x04, 0x00, 0x11, 0x22, 0x33]);

        // Empty sequence header is a no-op.
        let snapshot = au.clone();
        prepend_av1_sequence_header_at(&[], 2, &mut au);
        assert_eq!(au, snapshot);

        let mut full = vec![0x44; 900 * 1024];
        let len = full.len();
        prepend_av1_sequence_header_at(&seq, 2, &mut full);
        assert_eq!(full.capacity(), len + seq.len());
        assert_eq!(&full[..2], &[0x44; 2]);
        assert_eq!(&full[2..2 + seq.len()], &seq);
        assert!(full[2 + seq.len()..].iter().all(|&byte| byte == 0x44));

        // insert_at == 0 prepends at start; insert_at past len appends at end.
        let mut no_td = vec![0x32, 0x02, 0x00, 0xaa];
        prepend_av1_sequence_header_at(&seq, 0, &mut no_td);
        assert_eq!(&no_td[..seq.len()], &seq);
        assert_eq!(&no_td[seq.len()..], &[0x32, 0x02, 0x00, 0xaa]);

        let mut clamped = vec![0x12, 0x00];
        prepend_av1_sequence_header_at(&seq, 999, &mut clamped);
        assert_eq!(&clamped[..2], &[0x12, 0x00]);
        assert_eq!(&clamped[2..], &seq);
    }

    #[test]
    #[ignore = "timing benchmark: cargo test --release --features media codec::tests::benchmark_prepend_av1_sequence_header_inplace -- --ignored --nocapture"]
    fn benchmark_prepend_av1_sequence_header_inplace() {
        use std::time::Instant;

        let seq = [
            0x0a, 0x0b, 0x02, 0x00, 0x00, 0x05, 0x5d, 0xa7, 0xfb, 0x8d, 0x5f, 0x30, 0x08,
        ];
        // Realistic gaming AV1 forced-IDR sizes (1080p60 through 4K60 heavy IDR)
        // stored in warm recycled encoder output buffers.
        let workloads = [
            ("1080p60 AV1 forced IDR (180 KB)", 180 * 1024usize),
            ("1440p120 AV1 forced IDR (300 KB)", 300 * 1024usize),
            ("4K60 AV1 forced IDR     (450 KB)", 450 * 1024usize),
            ("4K60 AV1 heavy IDR      (900 KB)", 900 * 1024usize),
        ];
        let iters_per_block = 300usize;
        let blocks = 4usize;

        for (label, len) in workloads {
            let mut rng = 0x7f4a_7c15_u32;
            let mut template = Vec::with_capacity(len);
            template.extend_from_slice(&[0x12, 0x00]);
            for _ in 2..len {
                rng ^= rng << 13;
                rng ^= rng >> 17;
                rng ^= rng << 5;
                template.push(rng as u8);
            }

            let mut alloc_ns = Vec::with_capacity(iters_per_block * blocks);
            let mut inplace_ns = Vec::with_capacity(iters_per_block * blocks);
            // Warm recycled buffer with spare capacity for sequence header.
            let mut warm = Vec::with_capacity(len + 64);
            let mut baseline = Vec::with_capacity(len + 64);

            let run_alloc = |au: &mut Vec<u8>, out: &mut Vec<u64>| {
                for _ in 0..iters_per_block {
                    au.clear();
                    au.extend_from_slice(&template);
                    let start = Instant::now();
                    let insert_at = 2usize.min(au.len());
                    let mut rebuilt = Vec::with_capacity(au.len() + seq.len());
                    rebuilt.extend_from_slice(&au[..insert_at]);
                    rebuilt.extend_from_slice(&seq);
                    rebuilt.extend_from_slice(&au[insert_at..]);
                    *au = rebuilt;
                    std::hint::black_box(&*au);
                    out.push(start.elapsed().as_nanos() as u64);
                }
            };
            let run_inplace = |warm: &mut Vec<u8>, out: &mut Vec<u64>| {
                for _ in 0..iters_per_block {
                    warm.clear();
                    warm.extend_from_slice(&template);
                    let start = Instant::now();
                    prepend_av1_sequence_header_at(&seq, 2, warm);
                    std::hint::black_box(&*warm);
                    out.push(start.elapsed().as_nanos() as u64);
                }
            };

            for b in 0..blocks {
                if b % 2 == 0 {
                    run_alloc(&mut baseline, &mut alloc_ns);
                    run_inplace(&mut warm, &mut inplace_ns);
                } else {
                    run_inplace(&mut warm, &mut inplace_ns);
                    run_alloc(&mut baseline, &mut alloc_ns);
                }
                assert_eq!(baseline, warm);
            }

            alloc_ns.sort_unstable();
            inplace_ns.sort_unstable();
            let n = alloc_ns.len();
            let a_p50 = alloc_ns[n / 2] as f64 / 1_000.0;
            let a_p95 = alloc_ns[(n * 95) / 100] as f64 / 1_000.0;
            let i_p50 = inplace_ns[n / 2] as f64 / 1_000.0;
            let i_p95 = inplace_ns[(n * 95) / 100] as f64 / 1_000.0;
            println!(
                "AV1_PREPEND {label} | alloc P50={a_p50:6.2}us P95={a_p95:6.2}us | inplace P50={i_p50:6.2}us P95={i_p95:6.2}us | speedup={:.2}x (P95 {:.2}x)",
                a_p50 / i_p50.max(0.01),
                a_p95 / i_p95.max(0.01),
            );
        }
    }

    #[test]
    #[ignore = "requires a corpus and ffprobe packet sizes"]
    fn padding_corpus() {
        use std::{fs, hint::black_box, time::Instant};
        let root = std::env::var("CORPUS").unwrap();
        for scene in ["gaming", "text"] {
            for (extension, codec) in [
                ("h264", VideoCodec::H264),
                ("openh264", VideoCodec::H264),
                ("hevc", VideoCodec::Hevc),
                ("obu", VideoCodec::Av1),
            ] {
                let path = format!("{root}/nbr-{scene}.{extension}");
                let data = fs::read(&path).unwrap();
                let mut offset = 0;
                let mut stripped = Vec::new();
                let mut padded = Vec::new();
                let mut frames = Vec::new();
                for size in fs::read_to_string(format!("{path}.sizes"))
                    .unwrap()
                    .split_whitespace()
                {
                    let end = offset + size.parse::<usize>().unwrap();
                    let mut frame = data[offset..end].to_vec();
                    offset = end;
                    let key = is_keyframe(codec, &frame);
                    let original = frame.as_ptr();
                    strip_padding_in_place(codec, &mut frame);
                    assert_eq!(frame.as_ptr(), original);
                    assert_eq!(key, is_keyframe(codec, &frame));
                    assert!(!frame.is_empty());
                    stripped.extend_from_slice(&frame);
                    let mut injected = frame.clone();
                    let pad: &[u8] = match codec {
                        VideoCodec::H264 => &[0, 0, 0, 1, 12, 255, 128],
                        VideoCodec::Hevc => &[0, 0, 0, 1, 76, 1, 255, 128],
                        VideoCodec::Av1 => &[122, 1, 128],
                    };
                    injected.extend_from_slice(pad);
                    padded.extend_from_slice(&injected);
                    assert_eq!(strip_padding_in_place(codec, &mut injected), pad.len());
                    assert_eq!(injected, frame);
                    frames.push(frame);
                }
                assert_eq!(offset, data.len());
                fs::write(format!("{path}.stripped"), &stripped).unwrap();
                fs::write(format!("{path}.padded"), &padded).unwrap();
                for candidate in [false, true] {
                    let mut timings = Vec::new();
                    for _ in 0..101 {
                        let start = Instant::now();
                        for frame in &mut frames {
                            if candidate {
                                black_box(prepare_access_unit(codec, black_box(frame)));
                            } else {
                                black_box(is_keyframe(codec, black_box(frame)));
                            }
                        }
                        timings.push(start.elapsed().as_nanos() / frames.len() as u128);
                    }
                    timings.sort_unstable();
                    eprintln!(
                        "{scene} {extension} frames={} bytes={} removed={} unpadded candidate={candidate} ns/frame={} p95={}",
                        frames.len(),
                        offset,
                        offset - stripped.len(),
                        timings[50],
                        timings[95]
                    );
                }
            }
        }
    }

    fn strip_padding_in_place(codec: VideoCodec, bytes: &mut Vec<u8>) -> usize {
        let len = bytes.len();
        let key = is_keyframe(codec, bytes);
        assert_eq!(prepare_access_unit(codec, bytes), key);
        len - bytes.len()
    }

    #[test]
    fn padding_only_and_truncated_units() {
        for (codec, mut bytes) in [
            (VideoCodec::H264, vec![0, 0, 1, 12, 255, 128]),
            (VideoCodec::Hevc, vec![0, 0, 1, 76, 1, 128]),
            (VideoCodec::Av1, vec![122, 1, 128]),
        ] {
            let mut malformed = bytes.clone();
            malformed.extend_from_slice(&[0, 0, 1]);
            let original = malformed.clone();
            assert!(!prepare_access_unit(codec, &mut malformed));
            assert_eq!(malformed, original);
            assert!(!prepare_access_unit(codec, &mut bytes));
            assert!(bytes.is_empty());
        }
    }

    #[test]
    fn strip_padding_removes_av1_obu_padding_losslessly() {
        let td = vec![0x12, 0x00]; // OBU_TEMPORAL_DELIMITER (type=2, has_size=1, size=0)
        let seq = vec![0x0a, 0x03, 0x01, 0x02, 0x03]; // OBU_SEQUENCE_HEADER (type=1, size=3)
        let mut pad = vec![0x7a, 0x80, 0x04]; // OBU_PADDING (type=15, has_size=1, size=512 LEB128)
        pad.extend(std::iter::repeat_n(0x00, 512));
        let frame = vec![0x32, 0x04, 0x00, 0xaa, 0xbb, 0xcc]; // OBU_FRAME (type=6, keyframe, size=4)

        let mut clean = Vec::new();
        clean.extend_from_slice(&td);
        clean.extend_from_slice(&seq);
        clean.extend_from_slice(&frame);

        let mut padded = Vec::new();
        padded.extend_from_slice(&td);
        padded.extend_from_slice(&seq);
        padded.extend_from_slice(&pad);
        padded.extend_from_slice(&frame);
        padded.extend_from_slice(&pad);

        let removed = strip_padding_in_place(VideoCodec::Av1, &mut padded);
        assert_eq!(removed, pad.len() * 2);
        assert_eq!(padded, clean);
        assert!(is_keyframe(VideoCodec::Av1, &padded));

        // Media Foundation uses these offsets to cache the sequence header.
        let mut leading_padding = [pad.as_slice(), clean.as_slice()].concat();
        let info = prepare_av1_access_unit(&mut leading_padding).unwrap();
        assert_eq!(info.temporal_delimiter_end, td.len());
        assert_eq!(&leading_padding[info.sequence_header.unwrap()], &seq);

        // Second pass is a no-op fast path.
        assert_eq!(strip_padding_in_place(VideoCodec::Av1, &mut padded), 0);
        assert_eq!(padded, clean);

        // Malformed trailing OBU leaves the buffer untouched.
        let mut malformed = vec![0x7a, 0x01, 0x00, 0x32, 0x7f];
        let snapshot = malformed.clone();
        assert_eq!(strip_padding_in_place(VideoCodec::Av1, &mut malformed), 0);
        assert_eq!(malformed, snapshot);
    }

    #[test]
    fn strip_padding_removes_h264_and_hevc_filler_nals_losslessly() {
        // H.264: SPS (7) + filler (12, 4-byte SC) + IDR (5, 3-byte SC) + trailing filler (12)
        let mut h264 = Vec::new();
        h264.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e]);
        h264.extend_from_slice(&[0, 0, 0, 1, 0x0c, 0xff, 0xff, 0xff, 0x80]);
        h264.extend_from_slice(&[0, 0, 1, 0x65, 0x88, 0x84, 0x21]);
        h264.extend_from_slice(&[0, 0, 1, 0x0c, 0xff, 0x80]);

        let expected_h264 = vec![
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0, 0, 1, 0x65, 0x88, 0x84, 0x21,
        ];
        let removed_h264 = strip_padding_in_place(VideoCodec::H264, &mut h264);
        assert_eq!(removed_h264, 9 + 6);
        assert_eq!(h264, expected_h264);
        assert!(is_keyframe(VideoCodec::H264, &h264));
        assert_eq!(strip_padding_in_place(VideoCodec::H264, &mut h264), 0);

        // HEVC: IDR_W_RADL (type 19 -> header 0x26) + FD_NUT (type 38 -> header 0x4c)
        let mut hevc = Vec::new();
        hevc.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0c]); // VPS (32)
        hevc.extend_from_slice(&[0, 0, 0, 1, 0x4c, 0x01, 0xff, 0xff, 0x80]); // FD_NUT (38)
        hevc.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xaf, 0x02]); // IDR_W_RADL (19)

        let expected_hevc = vec![
            0, 0, 0, 1, 0x40, 0x01, 0x0c, 0, 0, 0, 1, 0x26, 0x01, 0xaf, 0x02,
        ];
        let removed_hevc = strip_padding_in_place(VideoCodec::Hevc, &mut hevc);
        assert_eq!(removed_hevc, 9);
        assert_eq!(hevc, expected_hevc);
        assert_eq!(strip_padding_in_place(VideoCodec::Hevc, &mut hevc), 0);
    }
}
