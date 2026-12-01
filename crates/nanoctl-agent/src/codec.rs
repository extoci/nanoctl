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

/// H.264 profile constraints that matter to the encoder. `Main` and `High` both
/// permit CABAC; constraint_set0 in profile-iop means the bitstream is constrained
/// to Baseline even when profile_idc is Main (RFC 6184 §8.1 / H.264 §A.2).
#[cfg_attr(not(feature = "media"), allow(dead_code))]
pub fn annex_b_nal_headers(bytes: &[u8]) -> Result<Vec<u8>> {
    if bytes.len() > 32 * 1024 * 1024 {
        bail!("access unit exceeds the size limit");
    }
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

/// Whether an encoded access unit can start decoding without earlier frames.
#[cfg_attr(not(feature = "media"), allow(dead_code))]
pub fn is_keyframe(codec: VideoCodec, bytes: &[u8]) -> bool {
    match codec {
        VideoCodec::H264 => annex_b_nal_headers(bytes)
            .is_ok_and(|headers| headers.iter().any(|header| header & 0x1f == 5)),
        VideoCodec::Hevc => annex_b_nal_headers(bytes).is_ok_and(|headers| {
            headers
                .iter()
                .any(|header| (16..=21).contains(&((header >> 1) & 0x3f)))
        }),
        VideoCodec::Av1 => {
            av1_summary(bytes).is_ok_and(|summary| summary.sequence_header && summary.key_frame)
        }
    }
}

/// Whether the stream configuration (SPS/PPS, VPS/SPS/PPS or AV1 sequence header) is present.
#[cfg_attr(not(all(feature = "media", windows)), allow(dead_code))]
pub fn has_parameter_sets(codec: VideoCodec, bytes: &[u8]) -> bool {
    match codec {
        VideoCodec::H264 => annex_b_nal_headers(bytes).is_ok_and(|headers| {
            let types: Vec<u8> = headers.iter().map(|header| header & 0x1f).collect();
            types.contains(&7) && types.contains(&8)
        }),
        VideoCodec::Hevc => annex_b_nal_headers(bytes).is_ok_and(|headers| {
            let types: Vec<u8> = headers.iter().map(|header| (header >> 1) & 0x3f).collect();
            [32, 33, 34].iter().all(|nal| types.contains(nal))
        }),
        VideoCodec::Av1 => av1_summary(bytes).is_ok_and(|summary| summary.sequence_header),
    }
}

/// Rejects an opening access unit that a fresh decoder could not start from.
#[cfg_attr(not(feature = "media"), allow(dead_code))]
pub fn validate_initial_access_unit(codec: VideoCodec, bytes: &[u8]) -> Result<()> {
    match codec {
        VideoCodec::H264 => {
            let types: Vec<u8> = annex_b_nal_headers(bytes)?
                .into_iter()
                .map(|header| header & 0x1f)
                .collect();
            if ![5, 7, 8].iter().all(|nal| types.contains(nal)) {
                bail!("first H.264 access unit did not contain IDR, SPS and PPS");
            }
        }
        VideoCodec::Hevc => {
            let types: Vec<u8> = annex_b_nal_headers(bytes)?
                .into_iter()
                .map(|header| (header >> 1) & 0x3f)
                .collect();
            if ![32, 33, 34].iter().all(|nal| types.contains(nal))
                || !types.iter().any(|nal| (16..=21).contains(nal))
            {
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
}
