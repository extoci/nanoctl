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
/// because a software encoder backs it; HEVC and AV1 are recorded only after a native hardware
/// encoder opened successfully, and are withdrawn again when that encoder fails mid-session.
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

/// Calls `visit` for every Annex-B NAL unit header byte without allocating.
#[cfg_attr(not(feature = "media"), allow(dead_code))]
fn visit_annex_b_nal_headers(bytes: &[u8], mut visit: impl FnMut(u8)) -> Result<()> {
    if bytes.len() > 32 * 1024 * 1024 {
        bail!("access unit exceeds the size limit");
    }
    let mut found = false;
    let mut offset = 0_usize;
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
            let header = offset + 3;
            let Some(&byte) = bytes.get(header) else {
                bail!("access unit ends after a start code");
            };
            found = true;
            visit(byte);
            offset = header + 1;
        } else {
            offset += 1;
        }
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
const AV1_OBU_FRAME_HEADER: u8 = 3;
const AV1_OBU_FRAME: u8 = 6;

struct Av1Summary {
    sequence_header: bool,
    key_frame: bool,
    frames: usize,
}

fn av1_summary(bytes: &[u8]) -> Result<Av1Summary> {
    let mut summary = Av1Summary {
        sequence_header: false,
        key_frame: false,
        frames: 0,
    };
    let mut offset = 0_usize;
    while offset < bytes.len() {
        let header = bytes[offset];
        if header & 0x80 != 0 {
            bail!("AV1 OBU forbidden bit is set");
        }
        let obu_type = (header >> 3) & 0x0f;
        let has_extension = header & 0x04 != 0;
        if header & 0x02 == 0 {
            bail!("AV1 OBU has no size field");
        }
        offset += 1 + usize::from(has_extension);
        let mut size = 0_usize;
        let mut shift = 0;
        loop {
            let Some(&byte) = bytes.get(offset) else {
                bail!("AV1 OBU size is truncated");
            };
            offset += 1;
            size |= usize::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                break;
            }
            shift += 7;
            if shift > 28 {
                bail!("AV1 OBU size is too large");
            }
        }
        let end = offset
            .checked_add(size)
            .filter(|end| *end <= bytes.len())
            .ok_or_else(|| anyhow::anyhow!("AV1 OBU exceeds the temporal unit"))?;
        match obu_type {
            AV1_OBU_SEQUENCE_HEADER => summary.sequence_header = true,
            AV1_OBU_FRAME_HEADER | AV1_OBU_FRAME => {
                summary.frames += 1;
                // show_existing_frame = 0 followed by frame_type = KEY_FRAME (0).
                if bytes.get(offset).is_some_and(|first| first & 0xe0 == 0) {
                    summary.key_frame = true;
                }
            }
            _ => {}
        }
        offset = end;
    }
    Ok(summary)
}

/// Whether an encoded access unit starts with a coded keyframe, even if the
/// encoder omitted in-band sequence headers (e.g. a forced AV1 IDR from a
/// Windows MFT that needs cached parameter sets prepended).
#[cfg_attr(not(all(feature = "media", windows)), allow(dead_code))]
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
}
