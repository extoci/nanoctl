//! Cross-platform, zero-temp-disk replay benchmark for the real nanoctl
//! encode and WebRTC transfer pipeline.
//!
//! Feeds either built-in deterministic synthetic scenes or a streaming
//! YUV4MPEG2 (`.y4m`) source (file or stdin pipe from `ffmpeg`) directly into
//! `spawn_video_injected` -> `HostPeer` -> loopback WebRTC receiver (both the
//! real low-latency DataChannel path and RTP fallback).
//!
//! Every frame carries a tiny 8px-tall CRC8-protected barcode in the top-left
//! corner so post-run decoding can match every delivered picture to its exact
//! source frame even across packet loss, reordering, and keyframe recovery —
//! without writing uncompressed video to disk or adding decode overhead to the
//! timed window.

#![cfg_attr(not(feature = "media"), allow(dead_code))]

use std::collections::{BTreeMap, HashMap};
#[cfg(feature = "media")]
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
#[cfg(feature = "media")]
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Instant;
#[cfg(feature = "media")]
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
#[cfg(feature = "media")]
use openh264::decoder::Decoder;
#[cfg(feature = "media")]
use openh264::formats::YUVSource;
#[cfg(feature = "media")]
use serde_json::{Value, json};
#[cfg(feature = "media")]
use tokio::time::timeout;
#[cfg(feature = "media")]
use webrtc::api::APIBuilder;
#[cfg(feature = "media")]
use webrtc::api::interceptor_registry::register_default_interceptors;
#[cfg(feature = "media")]
use webrtc::api::media_engine::MediaEngine;
#[cfg(feature = "media")]
use webrtc::api::setting_engine::SettingEngine;
#[cfg(feature = "media")]
use webrtc::data_channel::RTCDataChannel;
#[cfg(feature = "media")]
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
#[cfg(feature = "media")]
use webrtc::ice_transport::ice_candidate::RTCIceCandidateInit;
#[cfg(feature = "media")]
use webrtc::interceptor::registry::Registry;
#[cfg(feature = "media")]
use webrtc::peer_connection::configuration::RTCConfiguration;
#[cfg(feature = "media")]
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
#[cfg(feature = "media")]
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
#[cfg(feature = "media")]
use webrtc::rtp_transceiver::rtp_codec::RTPCodecType;

use crate::codec::VideoCodec;
use crate::config::{EncoderPreference, LatencyMode};
#[cfg(feature = "media")]
use crate::media::{VideoPipeline, VideoQuality, spawn_video_injected};
#[cfg(feature = "media")]
use crate::rtc::HostPeer;

const TAG_BITS: usize = 32;
const TAG_CELL_W: usize = 4;
const TAG_HEIGHT: usize = 8;
const TAG_WIDTH: usize = TAG_BITS * TAG_CELL_W; // 128 px

const DC_FLAG_KEYFRAME: u8 = 1;
const DC_FLAG_FRAGMENTED: u8 = 2;
const DC_FLAG_TIMESTAMP: u8 = 4;
const DC_FLAG_HEARTBEAT: u8 = 8;

const DC_REORDER_WINDOW: usize = 16;
const DC_PARTIAL_REORDER_WINDOW: i32 = 16;
const DC_REORDER_AGE_MS: u128 = 400;
const DC_PRUNED_PARTIAL_LOSS_AGE_MS: u128 = 120;
const DC_KEYFRAME_REORDER_AGE_MS: u128 = 10_000;
const DC_KF_COOLDOWN_MS: u128 = 250;

/// Cap retained compressed access units in RAM so long high-bitrate runs never
/// exhaust memory (64 MiB holds >30s at 16 Mbps).
const MAX_STORED_AU_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntheticScene {
    ScrollGrid,
    CodeScroll,
    StaticBurst,
    Noise,
    Gradient,
}

impl SyntheticScene {
    pub(crate) fn parse(name: &str) -> Result<Self> {
        match name {
            "scroll-grid" => Ok(Self::ScrollGrid),
            "code-scroll" => Ok(Self::CodeScroll),
            "static-burst" => Ok(Self::StaticBurst),
            "noise" => Ok(Self::Noise),
            "gradient" => Ok(Self::Gradient),
            other => bail!(
                "unknown synthetic scene '{other}' (expected scroll-grid, code-scroll, static-burst, noise, or gradient)"
            ),
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ScrollGrid => "scroll-grid",
            Self::CodeScroll => "code-scroll",
            Self::StaticBurst => "static-burst",
            Self::Noise => "noise",
            Self::Gradient => "gradient",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportMode {
    DataChannel,
    Rtp,
}

impl TransportMode {
    fn parse(name: &str) -> Result<Self> {
        match name {
            "dc" | "datachannel" => Ok(Self::DataChannel),
            "rtp" => Ok(Self::Rtp),
            other => bail!("unknown transport '{other}' (expected dc or rtp)"),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::DataChannel => "dc",
            Self::Rtp => "rtp",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ReplayOptions {
    pub scene: SyntheticScene,
    pub input: Option<PathBuf>,
    pub width: u32,
    pub height: u32,
    pub fps: u16,
    pub seconds: u64,
    pub warmup_seconds: u64,
    pub bitrate_kbps: u32,
    pub encoder: EncoderPreference,
    pub codec: VideoCodec,
    pub latency_mode: LatencyMode,
    pub transport: TransportMode,
    pub measure_quality: bool,
    pub max_ref_frames: usize,
}

impl ReplayOptions {
    #[allow(clippy::too_many_arguments)]
    pub fn parse(
        scene: &str,
        input: Option<PathBuf>,
        width: u32,
        height: u32,
        fps: u16,
        seconds: u64,
        warmup_seconds: u64,
        bitrate_kbps: u32,
        encoder: &str,
        codec: &str,
        latency_mode: &str,
        transport: &str,
        measure_quality: bool,
        max_ref_frames: usize,
    ) -> Result<Self> {
        ensure!(
            width >= TAG_WIDTH as u32 && width.is_multiple_of(2),
            "width must be even and >= {TAG_WIDTH}"
        );
        ensure!(
            height >= 64 && height.is_multiple_of(2),
            "height must be even and >= 64"
        );
        ensure!(bitrate_kbps >= 100, "bitrate_kbps must be >= 100");
        let encoder = match encoder {
            "auto" => EncoderPreference::Auto,
            "hardware" | "hw" => EncoderPreference::Hardware,
            "software" | "sw" => EncoderPreference::Software,
            other => bail!("unknown encoder '{other}' (expected auto, hardware, or software)"),
        };
        let codec = match codec {
            "h264" => VideoCodec::H264,
            "hevc" | "h265" => VideoCodec::Hevc,
            "av1" => VideoCodec::Av1,
            other => bail!("unknown codec '{other}' (expected h264, hevc, or av1)"),
        };
        let latency_mode = match latency_mode {
            "responsiveness" => LatencyMode::Responsiveness,
            "balanced" => LatencyMode::Balanced,
            "quality" => LatencyMode::Quality,
            other => {
                bail!(
                    "unknown latency mode '{other}' (expected responsiveness, balanced, or quality)"
                )
            }
        };
        Ok(Self {
            scene: SyntheticScene::parse(scene)?,
            input,
            width,
            height,
            fps,
            seconds,
            warmup_seconds,
            bitrate_kbps,
            encoder,
            codec,
            latency_mode,
            transport: TransportMode::parse(transport)?,
            measure_quality,
            max_ref_frames,
        })
    }
}

/// Minimal planar 4:2:0 view shared between `CompactI420` (tests) and OpenH264's `YUVSource`.
trait YuvPlanes {
    fn strides(&self) -> (usize, usize, usize);
    fn y(&self) -> &[u8];
    fn u(&self) -> &[u8];
    fn v(&self) -> &[u8];
}

/// Compact I420 frame kept in RAM for bounded quality reference sampling.
#[derive(Clone)]
pub(crate) struct CompactI420 {
    width: usize,
    height: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl YuvPlanes for CompactI420 {
    fn strides(&self) -> (usize, usize, usize) {
        (self.width, self.width / 2, self.width / 2)
    }
    fn y(&self) -> &[u8] {
        &self.y
    }
    fn u(&self) -> &[u8] {
        &self.u
    }
    fn v(&self) -> &[u8] {
        &self.v
    }
}

#[cfg(feature = "media")]
struct DecodedYuvView<'a, T: YUVSource>(&'a T);

#[cfg(feature = "media")]
impl<T: YUVSource> YuvPlanes for DecodedYuvView<'_, T> {
    fn strides(&self) -> (usize, usize, usize) {
        self.0.strides()
    }
    fn y(&self) -> &[u8] {
        self.0.y()
    }
    fn u(&self) -> &[u8] {
        self.0.u()
    }
    fn v(&self) -> &[u8] {
        self.0.v()
    }
}

impl CompactI420 {
    fn from_rgba(width: usize, height: usize, rgba: &[u8]) -> Result<Self> {
        let y_len = width * height;
        let uv_len = (width / 2) * (height / 2);
        let mut y = vec![0u8; y_len];
        let mut u = vec![0u8; uv_len];
        let mut v = vec![0u8; uv_len];
        let mut planar = yuv::YuvPlanarImageMut {
            y_plane: yuv::BufferStoreMut::Borrowed(&mut y),
            y_stride: width as u32,
            u_plane: yuv::BufferStoreMut::Borrowed(&mut u),
            u_stride: (width / 2) as u32,
            v_plane: yuv::BufferStoreMut::Borrowed(&mut v),
            v_stride: (width / 2) as u32,
            width: width as u32,
            height: height as u32,
        };
        yuv::rgba_to_yuv420(
            &mut planar,
            rgba,
            (width * 4) as u32,
            yuv::YuvRange::Limited,
            yuv::YuvStandardMatrix::Bt601,
            yuv::YuvConversionMode::Balanced,
        )
        .map_err(|err| anyhow!("RGBA->I420 reference conversion failed: {err}"))?;
        Ok(Self {
            width,
            height,
            y,
            u,
            v,
        })
    }

    pub(crate) fn to_rgba(&self) -> Result<Vec<u8>> {
        let mut rgba = vec![0u8; self.width * self.height * 4];
        let planar = yuv::YuvPlanarImage {
            y_plane: &self.y,
            y_stride: self.width as u32,
            u_plane: &self.u,
            u_stride: (self.width / 2) as u32,
            v_plane: &self.v,
            v_stride: (self.width / 2) as u32,
            width: self.width as u32,
            height: self.height as u32,
        };
        yuv::yuv420_to_rgba(
            &planar,
            &mut rgba,
            (self.width * 4) as u32,
            yuv::YuvRange::Limited,
            yuv::YuvStandardMatrix::Bt601,
        )
        .map_err(|err| anyhow!("I420->RGBA replay conversion failed: {err}"))?;
        Ok(rgba)
    }
}

fn crc8(bytes: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &byte in bytes {
        crc ^= byte;
        for _ in 0..8 {
            crc = if (crc & 0x80) != 0 {
                (crc << 1) ^ 0x07
            } else {
                crc << 1
            };
        }
    }
    crc
}

fn encode_tag_word(frame_id: u32) -> u32 {
    let payload = [
        (frame_id & 0xff) as u8,
        ((frame_id >> 8) & 0xff) as u8,
        ((frame_id >> 16) & 0xff) as u8,
    ];
    let check = crc8(&payload);
    (frame_id & 0x00ff_ffff) | ((check as u32) << 24)
}

fn decode_tag_word(word: u32) -> Option<u32> {
    let frame_id = word & 0x00ff_ffff;
    let payload = [
        (frame_id & 0xff) as u8,
        ((frame_id >> 8) & 0xff) as u8,
        ((frame_id >> 16) & 0xff) as u8,
    ];
    let expected = crc8(&payload);
    (((word >> 24) as u8) == expected).then_some(frame_id)
}

/// Stamps a high-contrast 128×8 black/white barcode in the top-left corner of
/// an RGBA frame so every decoded picture can be matched to its exact source
/// frame ID even under heavy compression or packet loss.
pub(crate) fn stamp_tag_rgba(rgba: &mut [u8], width: usize, height: usize, frame_id: u32) {
    if width < TAG_WIDTH || height < TAG_HEIGHT {
        return;
    }
    let word = encode_tag_word(frame_id);
    for bit in 0..TAG_BITS {
        let on = ((word >> bit) & 1) != 0;
        let lum = if on { 255u8 } else { 0u8 };
        let x0 = bit * TAG_CELL_W;
        for y in 0..TAG_HEIGHT {
            let row = y * width * 4;
            for dx in 0..TAG_CELL_W {
                let offset = row + (x0 + dx) * 4;
                rgba[offset] = lum;
                rgba[offset + 1] = lum;
                rgba[offset + 2] = lum;
                rgba[offset + 3] = 255;
            }
        }
    }
}

/// Decodes the 128×8 barcode from a decoded luma (`Y`) plane by averaging the
/// central pixels of each cell, ignoring edge ringing from 4:2:0/DCT coding.
fn read_tag_luma(y_plane: &[u8], y_stride: usize, width: usize, height: usize) -> Option<u32> {
    if width < TAG_WIDTH || height < TAG_HEIGHT {
        return None;
    }
    let mut word = 0u32;
    for bit in 0..TAG_BITS {
        let x0 = bit * TAG_CELL_W;
        let mut sum = 0u32;
        let mut count = 0u32;
        for row in 2..(TAG_HEIGHT - 2) {
            let base = row * y_stride + x0;
            for dx in 1..(TAG_CELL_W - 1) {
                sum += u32::from(y_plane[base + dx]);
                count += 1;
            }
        }
        if count > 0 && (sum / count) >= 128 {
            word |= 1u32 << bit;
        }
    }
    decode_tag_word(word)
}

/// Streaming YUV4MPEG2 (`.y4m`) reader supporting `C420*` planar 8-bit frames.
pub(crate) struct Y4mReader<R: Read> {
    reader: BufReader<R>,
    pub(crate) width: usize,
    pub(crate) height: usize,
    fps_num: u32,
    fps_den: u32,
}

impl<R: Read> Y4mReader<R> {
    pub(crate) fn new(inner: R) -> Result<Self> {
        let mut reader = BufReader::new(inner);
        let mut header = String::new();
        let n = reader.read_line(&mut header)?;
        ensure!(n > 0, "empty Y4M input");
        let trimmed = header.trim_end_matches(['\r', '\n']);
        let mut parts = trimmed.split_whitespace();
        ensure!(
            parts.next() == Some("YUV4MPEG2"),
            "input is not a YUV4MPEG2 (.y4m) stream"
        );
        let mut width = 0usize;
        let mut height = 0usize;
        let mut fps_num = 60u32;
        let mut fps_den = 1u32;
        for token in parts {
            if let Some(v) = token.strip_prefix('W') {
                width = v.parse().context("invalid Y4M width")?;
            } else if let Some(v) = token.strip_prefix('H') {
                height = v.parse().context("invalid Y4M height")?;
            } else if let Some(v) = token.strip_prefix('F')
                && let Some((num, den)) = v.split_once(':')
            {
                let parsed_num: u32 = num.parse().unwrap_or(60);
                let parsed_den: u32 = den.parse().unwrap_or(1);
                if parsed_num > 0 && parsed_den > 0 {
                    fps_num = parsed_num;
                    fps_den = parsed_den;
                }
            } else if let Some(cs) = token.strip_prefix('C') {
                ensure!(
                    cs.starts_with("420"),
                    "unsupported Y4M colorspace C{cs} (pipe through ffmpeg with -pix_fmt yuv420p)"
                );
            }
        }
        ensure!(
            width >= TAG_WIDTH
                && width.is_multiple_of(2)
                && height >= 64
                && height.is_multiple_of(2),
            "invalid Y4M dimensions {width}x{height} (must be even and >= {TAG_WIDTH}x64)"
        );
        Ok(Self {
            reader,
            width,
            height,
            fps_num,
            fps_den,
        })
    }

    pub(crate) fn next_frame(&mut self) -> Result<Option<CompactI420>> {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        ensure!(
            line.starts_with("FRAME"),
            "expected Y4M FRAME header, got {:?}",
            line.trim()
        );
        let y_len = self.width * self.height;
        let uv_len = (self.width / 2) * (self.height / 2);
        let mut y = vec![0u8; y_len];
        let mut u = vec![0u8; uv_len];
        let mut v = vec![0u8; uv_len];
        if let Err(err) = self.reader.read_exact(&mut y) {
            if err.kind() == std::io::ErrorKind::UnexpectedEof {
                return Ok(None);
            }
            return Err(err.into());
        }
        self.reader.read_exact(&mut u)?;
        self.reader.read_exact(&mut v)?;
        Ok(Some(CompactI420 {
            width: self.width,
            height: self.height,
            y,
            u,
            v,
        }))
    }
}

#[cfg(feature = "media")]
enum FrameGenerator {
    Synthetic {
        scene: SyntheticScene,
        width: usize,
        height: usize,
        fps: u16,
        noise_state: u64,
    },
    Y4mFile {
        path: PathBuf,
        reader: Y4mReader<File>,
    },
    Y4mStdin {
        reader: Y4mReader<std::io::Stdin>,
    },
}

#[cfg(feature = "media")]
impl FrameGenerator {
    fn open(options: &ReplayOptions) -> Result<(Self, u32, u32, f64)> {
        if let Some(path) = &options.input {
            if path.as_os_str() == "-" {
                let reader = Y4mReader::new(std::io::stdin())?;
                let w = reader.width as u32;
                let h = reader.height as u32;
                let native_fps = f64::from(reader.fps_num) / f64::from(reader.fps_den);
                Ok((Self::Y4mStdin { reader }, w, h, native_fps))
            } else {
                let file = File::open(path)
                    .with_context(|| format!("cannot open Y4M input {}", path.display()))?;
                let reader = Y4mReader::new(file)?;
                let w = reader.width as u32;
                let h = reader.height as u32;
                let native_fps = f64::from(reader.fps_num) / f64::from(reader.fps_den);
                Ok((
                    Self::Y4mFile {
                        path: path.clone(),
                        reader,
                    },
                    w,
                    h,
                    native_fps,
                ))
            }
        } else {
            Ok((
                Self::Synthetic {
                    scene: options.scene,
                    width: options.width as usize,
                    height: options.height as usize,
                    fps: options.fps,
                    noise_state: 0x9e37_79b9_7f4a_7c15,
                },
                options.width,
                options.height,
                f64::from(options.fps),
            ))
        }
    }

    fn next_rgba(&mut self, frame_index: u32) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Synthetic {
                scene,
                width,
                height,
                fps,
                noise_state,
            } => Ok(Some(render_synthetic(
                *scene,
                *width,
                *height,
                *fps,
                frame_index,
                noise_state,
            ))),
            Self::Y4mFile { path, reader } => match reader.next_frame()? {
                Some(i420) => Ok(Some(i420.to_rgba()?)),
                None => {
                    let file = File::open(path)?;
                    *reader = Y4mReader::new(file)?;
                    match reader.next_frame()? {
                        Some(i420) => Ok(Some(i420.to_rgba()?)),
                        None => Ok(None),
                    }
                }
            },
            Self::Y4mStdin { reader } => match reader.next_frame()? {
                Some(i420) => Ok(Some(i420.to_rgba()?)),
                None => Ok(None),
            },
        }
    }
}

pub(crate) fn render_synthetic(
    scene: SyntheticScene,
    width: usize,
    height: usize,
    fps: u16,
    frame: u32,
    rng: &mut u64,
) -> Vec<u8> {
    let mut rgba = vec![0u8; width * height * 4];
    match scene {
        SyntheticScene::ScrollGrid => {
            let shift_x = (frame as usize * 4) % 64;
            let shift_y = (frame as usize * 2) % 64;
            for y in 0..height {
                let cy = (y + shift_y) / 32;
                let row = y * width * 4;
                for x in 0..width {
                    let cx = (x + shift_x) / 32;
                    let checker = ((cx + cy) & 1) == 0;
                    let accent = ((x + frame as usize * 5) % 256) as u8;
                    let (r, g, b) = if checker {
                        (32, 48 + accent / 4, 72 + accent / 3)
                    } else {
                        (180 + accent / 5, 195, 215)
                    };
                    let o = row + x * 4;
                    rgba[o] = r;
                    rgba[o + 1] = g;
                    rgba[o + 2] = b;
                    rgba[o + 3] = 255;
                }
            }
        }
        SyntheticScene::CodeScroll => {
            let scroll = (frame as usize * 3) % 240;
            for y in 0..height {
                let row = y * width * 4;
                let line_y = y + scroll;
                let line_idx = line_y / 20;
                let in_line = line_y % 20;
                let is_text_band = (4..14).contains(&in_line);
                for x in 0..width {
                    let o = row + x * 4;
                    if x < 64 {
                        rgba[o] = 20;
                        rgba[o + 1] = 25;
                        rgba[o + 2] = 34;
                        rgba[o + 3] = 255;
                        continue;
                    }
                    let col = (x - 64) / 8;
                    let sub_x = (x - 64) % 8;
                    let line_len = 24 + ((line_idx * 37 + 11) % 64);
                    let glyph_hash = (line_idx
                        .wrapping_mul(131)
                        .wrapping_add(col.wrapping_mul(17)))
                        % 11;
                    let draw_stroke = is_text_band
                        && col < line_len
                        && glyph_hash != 0
                        && (sub_x == 1 || sub_x == 5 || (in_line == 8 && sub_x < 6));
                    if draw_stroke {
                        match (line_idx + col / 8) % 4 {
                            0 => {
                                rgba[o] = 225;
                                rgba[o + 1] = 230;
                                rgba[o + 2] = 238;
                            }
                            1 => {
                                rgba[o] = 130;
                                rgba[o + 1] = 210;
                                rgba[o + 2] = 255;
                            }
                            2 => {
                                rgba[o] = 240;
                                rgba[o + 1] = 155;
                                rgba[o + 2] = 120;
                            }
                            _ => {
                                rgba[o] = 195;
                                rgba[o + 1] = 140;
                                rgba[o + 2] = 235;
                            }
                        }
                    } else {
                        rgba[o] = 16;
                        rgba[o + 1] = 21;
                        rgba[o + 2] = 29;
                    }
                    rgba[o + 3] = 255;
                }
            }
        }
        SyntheticScene::StaticBurst => {
            let cycle = (fps.max(1) as u32) * 4;
            let phase = frame % cycle;
            let active_frame = phase.saturating_sub(cycle / 2);
            return render_synthetic(
                SyntheticScene::CodeScroll,
                width,
                height,
                fps,
                active_frame,
                rng,
            );
        }
        SyntheticScene::Noise => {
            let mut s = *rng ^ (u64::from(frame).wrapping_mul(0x517c_c1b7_2722_0a95));
            for chunk in rgba.chunks_exact_mut(4) {
                s ^= s >> 12;
                s ^= s << 25;
                s ^= s >> 27;
                let v = s.wrapping_mul(0x2545_f491_4f6c_dd1d);
                chunk[0] = (v >> 56) as u8;
                chunk[1] = (v >> 48) as u8;
                chunk[2] = (v >> 40) as u8;
                chunk[3] = 255;
            }
            *rng = s;
        }
        SyntheticScene::Gradient => {
            let phase = (frame as usize * 3) % 512;
            for y in 0..height {
                let row = y * width * 4;
                let gy = (y * 120 / height) as u8;
                for x in 0..width {
                    let gx = (((x * 160 / width) + phase) % 256) as u8;
                    let r = (gx / 2).saturating_add(16);
                    let g = (gy / 2).saturating_add(24);
                    let b = ((gx.wrapping_add(gy)) / 2).saturating_add(36);
                    let o = row + x * 4;
                    rgba[o] = r;
                    rgba[o + 1] = g;
                    rgba[o + 2] = b;
                    rgba[o + 3] = 255;
                }
            }
        }
    }
    rgba
}

/// Returns the barcode tag ID to stamp on synthetic frames.
///
/// For `StaticBurst`, the first half of every 4-second cycle is intentionally
/// static so the host pipeline's frame differ can exercise `skipped_unchanged`
/// and keepalive cadence. Holding the tag constant across that static half keeps
/// the pixel buffer byte-for-byte identical instead of forcing a diff on pixel 0.
pub(crate) fn synthetic_frame_tag(scene: SyntheticScene, fps: u16, frame_id: u32) -> u32 {
    match scene {
        SyntheticScene::StaticBurst => {
            let cycle = u32::from(fps.max(1)) * 4;
            let phase = frame_id % cycle;
            if phase < cycle / 2 {
                (frame_id - phase).max(1)
            } else {
                frame_id
            }
        }
        _ => frame_id,
    }
}

/// Builds a 32-byte IVF container header so `ffmpeg -f ivf` can decode raw AV1
/// temporal units across all ffmpeg versions without depending on `-f obu`.
fn build_ivf_header(width: u32, height: u32, fps: u16, frame_count: u32) -> [u8; 32] {
    let mut hdr = [0u8; 32];
    hdr[0..4].copy_from_slice(b"DKIF");
    hdr[4..6].copy_from_slice(&0u16.to_le_bytes()); // version
    hdr[6..8].copy_from_slice(&32u16.to_le_bytes()); // header size
    hdr[8..12].copy_from_slice(b"AV01");
    hdr[12..14].copy_from_slice(&(width as u16).to_le_bytes());
    hdr[14..16].copy_from_slice(&(height as u16).to_le_bytes());
    hdr[16..20].copy_from_slice(&u32::from(fps.max(1)).to_le_bytes()); // timebase den (fps)
    hdr[20..24].copy_from_slice(&1u32.to_le_bytes()); // timebase num
    hdr[24..28].copy_from_slice(&frame_count.to_le_bytes());
    hdr
}

/// Computes Y+U+V PSNR (dB) over rows `skip_rows..height`, capping identical frames at 99 dB.
fn i420_psnr_cropped(source: &CompactI420, decoded: &impl YuvPlanes, skip_rows: usize) -> f64 {
    let (w, h) = (source.width, source.height);
    let skip_y = skip_rows.min(h);
    let skip_uv = skip_y / 2;
    let (sy, su, sv) = decoded.strides();

    let mut mse_sum = 0.0f64;
    let y_rows = h - skip_y;
    for row in skip_y..h {
        let srow = &source.y[row * w..row * w + w];
        let drow = &decoded.y()[row * sy..row * sy + w];
        for (&a, &b) in srow.iter().zip(drow.iter()) {
            let d = f64::from(a) - f64::from(b);
            mse_sum += d * d;
        }
    }
    let cw = w / 2;
    let ch = h / 2;
    let uv_rows = ch - skip_uv;
    for row in skip_uv..ch {
        let su_row = &source.u[row * cw..row * cw + cw];
        let du_row = &decoded.u()[row * su..row * su + cw];
        for (&a, &b) in su_row.iter().zip(du_row.iter()) {
            let d = f64::from(a) - f64::from(b);
            mse_sum += d * d;
        }
        let sv_row = &source.v[row * cw..row * cw + cw];
        let dv_row = &decoded.v()[row * sv..row * sv + cw];
        for (&a, &b) in sv_row.iter().zip(dv_row.iter()) {
            let d = f64::from(a) - f64::from(b);
            mse_sum += d * d;
        }
    }
    let total_samples = (w * y_rows + 2 * cw * uv_rows) as f64;
    if total_samples <= 0.0 {
        return 99.0;
    }
    let mse = mse_sum / total_samples;
    if mse <= 0.0 {
        99.0
    } else {
        (10.0 * (255.0 * 255.0 / mse).log10()).min(99.0)
    }
}

/// Fast 8×8 block Luma SSIM over rows `skip_rows..height` (standard C1/C2 constants).
fn luma_ssim_cropped(source: &CompactI420, decoded: &impl YuvPlanes, skip_rows: usize) -> f64 {
    const C1: f64 = 6.5025; // (0.01 * 255)^2
    const C2: f64 = 58.5225; // (0.03 * 255)^2
    let (w, h) = (source.width, source.height);
    let (sy, _, _) = decoded.strides();
    let dec_y = decoded.y();

    let mut ssim_sum = 0.0f64;
    let mut blocks = 0u64;
    let mut by = skip_rows;
    while by + 8 <= h {
        let mut bx = 0;
        while bx + 8 <= w {
            let mut sum_x = 0.0f64;
            let mut sum_y = 0.0f64;
            let mut sum_xx = 0.0f64;
            let mut sum_yy = 0.0f64;
            let mut sum_xy = 0.0f64;
            for dy in 0..8 {
                let s_off = (by + dy) * w + bx;
                let d_off = (by + dy) * sy + bx;
                for dx in 0..8 {
                    let x = f64::from(source.y[s_off + dx]);
                    let y = f64::from(dec_y[d_off + dx]);
                    sum_x += x;
                    sum_y += y;
                    sum_xx += x * x;
                    sum_yy += y * y;
                    sum_xy += x * y;
                }
            }
            let mu_x = sum_x / 64.0;
            let mu_y = sum_y / 64.0;
            let var_x = (sum_xx / 64.0 - mu_x * mu_x).max(0.0);
            let var_y = (sum_yy / 64.0 - mu_y * mu_y).max(0.0);
            let cov_xy = sum_xy / 64.0 - mu_x * mu_y;
            let num = (2.0 * mu_x * mu_y + C1) * (2.0 * cov_xy + C2);
            let den = (mu_x * mu_x + mu_y * mu_y + C1) * (var_x + var_y + C2);
            ssim_sum += num / den;
            blocks += 1;
            bx += 8;
        }
        by += 8;
    }
    if blocks == 0 {
        1.0
    } else {
        (ssim_sum / blocks as f64).clamp(-1.0, 1.0)
    }
}

struct PartialAu {
    is_key: bool,
    parts: usize,
    got: Vec<Option<Vec<u8>>>,
    received_parts: usize,
    first_seen: Instant,
}

struct ReorderedAu {
    au: Vec<u8>,
    is_key: bool,
    first_seen: Instant,
}

struct StoredAu {
    received_at: Instant,
    in_measurement: bool,
    au: Vec<u8>,
}

/// Exact Rust mirror of the viewer's `attachDataChannelVideo` receiver state machine.
struct DcVideoReceiver {
    expected_seq: Option<u32>,
    newest_seq: Option<u32>,
    waiting_for_key: bool,
    gap_started_at: Option<Instant>,
    last_kf_requested: Option<Instant>,
    pending: HashMap<u32, PartialAu>,
    reordered: BTreeMap<u32, ReorderedAu>,

    measure_start: Option<Instant>,
    measure_seconds: usize,
    wire_bytes_per_second: Vec<u64>,
    messages_received: u64,
    delivered_frames: u64,
    keyframes_received: u64,
    reordered_frames: u64,
    late_frames: u64,
    gaps: u64,
    kf_requests: u64,
    dc_lost_window: u64,
    dc_received_window: u64,
    arrivals_ms: Vec<f64>,
    transit_ms: Vec<f64>,
    recovery_ms: Vec<f64>,
    stored_aus: Vec<StoredAu>,
    stored_au_bytes: usize,
    stored_au_overflow: bool,
    wire_trace: Option<std::io::BufWriter<std::fs::File>>,
    last_wall_ms: u64,
}

impl DcVideoReceiver {
    fn new(measure_seconds: usize) -> Self {
        Self {
            expected_seq: None,
            newest_seq: None,
            waiting_for_key: true,
            gap_started_at: None,
            last_kf_requested: None,
            pending: HashMap::new(),
            reordered: BTreeMap::new(),
            measure_start: None,
            measure_seconds,
            wire_bytes_per_second: vec![0; measure_seconds],
            messages_received: 0,
            delivered_frames: 0,
            keyframes_received: 0,
            reordered_frames: 0,
            late_frames: 0,
            gaps: 0,
            kf_requests: 0,
            dc_lost_window: 0,
            dc_received_window: 0,
            arrivals_ms: Vec::new(),
            transit_ms: Vec::new(),
            recovery_ms: Vec::new(),
            stored_aus: Vec::new(),
            stored_au_bytes: 0,
            stored_au_overflow: false,
            wire_trace: std::env::var("NANOCTL_BENCH_WIRE_TRACE").ok().and_then(|path| {
                std::fs::File::create(path).ok().map(std::io::BufWriter::new)
            }),
            last_wall_ms: 0,
        }
    }

    fn begin_measurement(&mut self, now: Instant) {
        self.measure_start = Some(now);
        self.wire_bytes_per_second = vec![0; self.measure_seconds];
        self.messages_received = 0;
        self.delivered_frames = 0;
        self.keyframes_received = 0;
        self.reordered_frames = 0;
        self.late_frames = 0;
        self.gaps = 0;
        self.kf_requests = 0;
        self.arrivals_ms.clear();
        self.transit_ms.clear();
        self.recovery_ms.clear();
        if let Some(last_idr_pos) = self
            .stored_aus
            .iter()
            .rposition(|item| crate::codec::is_keyframe(VideoCodec::H264, &item.au))
        {
            self.stored_aus.drain(..last_idr_pos);
            self.stored_au_bytes = self.stored_aus.iter().map(|i| i.au.len()).sum();
        } else {
            self.stored_aus.clear();
            self.stored_au_bytes = 0;
        }
        self.stored_au_overflow = false;
    }

    fn take_link_loss(&mut self) -> Option<f64> {
        let total = self.dc_received_window + self.dc_lost_window;
        if total == 0 {
            return None;
        }
        let loss = self.dc_lost_window as f64 / total as f64;
        self.dc_lost_window = 0;
        self.dc_received_window = 0;
        Some(loss)
    }

    fn should_request_kf(&mut self, now: Instant) -> bool {
        if self
            .last_kf_requested
            .is_some_and(|at| now.saturating_duration_since(at).as_millis() <= DC_KF_COOLDOWN_MS)
        {
            return false;
        }
        self.last_kf_requested = Some(now);
        if let Some(trace) = &mut self.wire_trace {
            use std::io::Write as _;
            let _ = writeln!(trace, "kfreq wall={} expected={:?}", self.last_wall_ms, self.expected_seq);
        }
        if self.measure_start.is_some() {
            self.kf_requests += 1;
        }
        true
    }

    fn count_missing_frames(&mut self) {
        let (Some(expected), Some(newest)) = (self.expected_seq, self.newest_seq) else {
            return;
        };
        let distance = newest.wrapping_sub(expected) as i32;
        if distance <= 0 {
            return;
        }
        let mut missing = 0u64;
        let mut seq = expected;
        for _ in 0..distance.min(256) {
            if !self.pending.contains_key(&seq) && !self.reordered.contains_key(&seq) {
                missing += 1;
            }
            seq = seq.wrapping_add(1);
        }
        self.dc_lost_window += missing;
    }

    fn note_reference_chain_loss(&mut self, now: Instant) -> bool {
        self.count_missing_frames();
        if let Some(trace) = &mut self.wire_trace {
            use std::io::Write as _;
            let _ = writeln!(
                trace,
                "chainloss wall={} expected={:?} newest={:?}",
                self.last_wall_ms, self.expected_seq, self.newest_seq
            );
        }
        self.waiting_for_key = true;
        if self.gap_started_at.is_none() {
            self.gap_started_at = Some(now);
        }
        if self.measure_start.is_some() {
            self.gaps += 1;
        }
        self.reordered.clear();
        self.should_request_kf(now)
    }

    fn expire(&mut self, now: Instant) -> bool {
        let mut expired = false;
        let newest = self.newest_seq;
        let expected = self.expected_seq;
        let waiting = self.waiting_for_key;
        let mut lost_in_wait = 0u64;
        self.pending.retain(|&seq, entry| {
            if expected.is_some_and(|exp| (seq.wrapping_sub(exp) as i32) < 0) {
                return false;
            }
            let age = now.saturating_duration_since(entry.first_seen).as_millis();
            if entry.is_key && age < DC_KEYFRAME_REORDER_AGE_MS {
                return true;
            }
            let distance = newest.map_or(0, |n| n.wrapping_sub(seq) as i32);
            if distance > DC_PARTIAL_REORDER_WINDOW || age >= DC_REORDER_AGE_MS {
                if waiting {
                    lost_in_wait += 1;
                }
                expired = true;
                false
            } else {
                true
            }
        });
        self.dc_lost_window += lost_in_wait;
        self.reordered.retain(|&seq, entry| {
            if expected.is_some_and(|exp| (seq.wrapping_sub(exp) as i32) < 0) {
                return false;
            }
            let keep =
                now.saturating_duration_since(entry.first_seen).as_millis() < DC_REORDER_AGE_MS;
            if !keep {
                expired = true;
            }
            keep
        });
        if expired && !self.waiting_for_key {
            self.note_reference_chain_loss(now)
        } else {
            false
        }
    }

    fn poll_keyframe_retry(&mut self, now: Instant) -> bool {
        self.waiting_for_key && self.should_request_kf(now)
    }

    fn on_message(&mut self, data: &[u8], now: Instant, wall_ms: u64) -> bool {
        if data.len() < 5 {
            return false;
        }
        if let Some(start) = self.measure_start {
            let sec = now.saturating_duration_since(start).as_secs() as usize;
            if sec < self.wire_bytes_per_second.len() {
                self.wire_bytes_per_second[sec] += data.len() as u64;
                self.messages_received += 1;
            }
        }
        let seq = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        self.last_wall_ms = wall_ms;
        if let Some(trace) = &mut self.wire_trace {
            use std::io::Write as _;
            let _ = writeln!(
                trace,
                "msg wall={wall_ms} seq={seq} flags={} len={}",
                data[4],
                data.len()
            );
        }
        if self
            .newest_seq
            .is_none_or(|newest| (seq.wrapping_sub(newest) as i32) > 0)
        {
            self.newest_seq = Some(seq);
        }
        let flags = data[4];
        let is_key = (flags & DC_FLAG_KEYFRAME) != 0;
        let mut offset = 5usize;
        let mut part = 0usize;
        let mut parts = 1usize;
        if (flags & DC_FLAG_FRAGMENTED) != 0 {
            if data.len() < offset + 5 {
                return false;
            }
            part = u16::from_le_bytes([data[offset], data[offset + 1]]) as usize;
            parts = u16::from_le_bytes([data[offset + 2], data[offset + 3]]) as usize;
            offset += 4;
            if parts == 0 || part >= parts {
                return false;
            }
        }
        if (flags & DC_FLAG_TIMESTAMP) != 0 {
            if data.len() < offset + 8 {
                return false;
            }
            let sent_ms = u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap());
            if self.measure_start.is_some() && wall_ms >= sent_ms {
                self.transit_ms.push((wall_ms - sent_ms) as f64);
            }
            offset += 8;
        }
        if (flags & DC_FLAG_HEARTBEAT) != 0 {
            if data.len() != offset {
                return false;
            }
            if let Some(expected) = self.expected_seq
                && (seq.wrapping_sub(expected) as i32) > 0
                && !self.waiting_for_key
            {
                return self.note_reference_chain_loss(now);
            }
            return false;
        }
        if data.len() <= offset {
            return false;
        }

        let mut need_kf = self.expire(now);
        if self
            .expected_seq
            .is_some_and(|exp| (seq.wrapping_sub(exp) as i32) < 0)
        {
            if self.measure_start.is_some() {
                self.late_frames += 1;
            }
            return need_kf;
        }
        let chunk = &data[offset..];
        let au = if parts > 1 {
            let entry = self.pending.entry(seq).or_insert_with(|| PartialAu {
                is_key,
                parts,
                got: vec![None; parts],
                received_parts: 0,
                first_seen: now,
            });
            if entry.parts != parts {
                return need_kf;
            }
            if entry.got[part].is_none() {
                entry.got[part] = Some(chunk.to_vec());
                entry.received_parts += 1;
            }
            if entry.received_parts < entry.parts {
                return need_kf;
            }
            let completed = self.pending.remove(&seq).unwrap();
            let total: usize = completed
                .got
                .iter()
                .map(|part| part.as_ref().map_or(0, Vec::len))
                .sum();
            let mut joined = Vec::with_capacity(total);
            for piece in completed.got.into_iter().flatten() {
                joined.extend_from_slice(&piece);
            }
            joined
        } else {
            chunk.to_vec()
        };

        if self.expected_seq.is_none() {
            self.expected_seq = Some(seq);
        }
        let diff = seq.wrapping_sub(self.expected_seq.unwrap()) as i32;
        if diff >= 0 {
            self.dc_received_window += 1;
        }
        if diff < 0 {
            if self.measure_start.is_some() {
                self.late_frames += 1;
            }
            return need_kf;
        }

        let mut deliver_now = diff == 0;
        if diff > 0 && is_key {
            deliver_now = true;
            self.reordered
                .retain(|&buffered, _| (buffered.wrapping_sub(seq) as i32) >= 0);
            let waiting = self.waiting_for_key;
            let mut pruned_lost = 0u64;
            self.pending.retain(|&buffered, entry| {
                if (buffered.wrapping_sub(seq) as i32) >= 0 {
                    return true;
                }
                if waiting
                    && !entry.is_key
                    && (now.saturating_duration_since(entry.first_seen).as_millis()
                        >= DC_PRUNED_PARTIAL_LOSS_AGE_MS
                        || (seq.wrapping_sub(buffered) as i32) > DC_PARTIAL_REORDER_WINDOW)
                {
                    pruned_lost += 1;
                }
                false
            });
            self.dc_lost_window += pruned_lost;
        } else if diff > 0 {
            self.reordered.insert(
                seq,
                ReorderedAu {
                    au,
                    is_key,
                    first_seen: now,
                },
            );
            if self.measure_start.is_some() {
                self.reordered_frames += 1;
            }
            if self.reordered.len() > DC_REORDER_WINDOW && !self.waiting_for_key {
                need_kf |= self.note_reference_chain_loss(now);
            }
            return need_kf;
        }

        if deliver_now {
            need_kf |= self.deliver(seq, au, is_key, now);
        }
        while let Some(expected) = self.expected_seq {
            let Some(entry) = self.reordered.remove(&expected) else {
                break;
            };
            need_kf |= self.deliver(expected, entry.au, entry.is_key, now);
        }
        need_kf
    }

    fn deliver(&mut self, seq: u32, au: Vec<u8>, is_key: bool, now: Instant) -> bool {
        let mut need_kf = false;
        if let Some(trace) = &mut self.wire_trace {
            use std::io::Write as _;
            let _ = writeln!(
                trace,
                "deliver wall={} seq={seq} key={is_key} waiting={}",
                self.last_wall_ms, self.waiting_for_key
            );
        }
        if let Some(expected) = self.expected_seq
            && (seq.wrapping_sub(expected) as i32) > 0
            && !self.waiting_for_key
        {
            self.count_missing_frames();
        }
        self.expected_seq = Some(seq.wrapping_add(1));
        if self.waiting_for_key {
            if !is_key {
                need_kf |= self.should_request_kf(now);
                return need_kf;
            }
            self.waiting_for_key = false;
            self.last_kf_requested = None;
            if let Some(gap_at) = self.gap_started_at.take()
                && self.measure_start.is_some()
            {
                self.recovery_ms
                    .push(now.saturating_duration_since(gap_at).as_secs_f64() * 1000.0);
            }
        }
        let in_measurement = self.measure_start.is_some_and(|start| {
            let elapsed = now.saturating_duration_since(start);
            (elapsed.as_secs() as usize) < self.measure_seconds
        });
        if let Some(start) = self.measure_start
            && in_measurement
        {
            self.delivered_frames += 1;
            if is_key {
                self.keyframes_received += 1;
            }
            self.arrivals_ms
                .push(now.saturating_duration_since(start).as_secs_f64() * 1000.0);
        }
        if self.stored_au_bytes + au.len() <= MAX_STORED_AU_BYTES {
            self.stored_au_bytes += au.len();
            self.stored_aus.push(StoredAu {
                received_at: now,
                in_measurement,
                au,
            });
        } else {
            self.stored_au_overflow = true;
        }
        need_kf
    }
}

#[cfg(feature = "media")]
#[derive(Default)]
struct RtpStats {
    measure_start: Option<Instant>,
    wire_bytes_per_second: Vec<u64>,
    frames_received: u64,
    timestamps: std::collections::HashSet<u32>,
    arrivals_ms: Vec<f64>,
}

#[cfg(feature = "media")]
pub(crate) struct ProcessCpuSample {
    pub(crate) cpu_seconds: f64,
}

#[cfg(feature = "media")]
pub(crate) fn sample_process_cpu() -> Option<ProcessCpuSample> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
        let (_, fields) = stat.rsplit_once(')')?;
        let fields: Vec<_> = fields.split_whitespace().collect();
        let ticks = fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?;
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if hz <= 0 {
            return None;
        }
        Some(ProcessCpuSample {
            cpu_seconds: ticks as f64 / hz as f64,
        })
    }
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
            .ok()?;
        }
        let to_secs = |ft: FILETIME| -> f64 {
            let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
            ticks as f64 / 10_000_000.0
        };
        Some(ProcessCpuSample {
            cpu_seconds: to_secs(kernel) + to_secs(user),
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

#[cfg(feature = "media")]
pub(crate) fn sample_peak_rss_mb() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmHWM:") {
                let kb: f64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb / 1024.0);
            }
        }
        None
    }
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::System::ProcessStatus::{
            GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
        };
        use windows::Win32::System::Threading::GetCurrentProcess;
        let mut counters = PROCESS_MEMORY_COUNTERS::default();
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        unsafe {
            GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size).ok()?;
        }
        Some(counters.PeakWorkingSetSize as f64 / (1024.0 * 1024.0))
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

#[cfg(feature = "media")]
pub(crate) fn sample_current_rss_mb() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                let kb: f64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb / 1024.0);
            }
        }
        None
    }
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::System::ProcessStatus::{
            GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
        };
        use windows::Win32::System::Threading::GetCurrentProcess;
        let mut counters = PROCESS_MEMORY_COUNTERS::default();
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        unsafe {
            GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size).ok()?;
        }
        Some(counters.WorkingSetSize as f64 / (1024.0 * 1024.0))
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

#[cfg(feature = "media")]
fn decode_aus_with_ffmpeg(
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u16,
    payloads: Vec<Vec<u8>>,
) -> Result<Vec<CompactI420>> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let input_fmt = match codec {
        VideoCodec::H264 => "h264",
        VideoCodec::Hevc => "hevc",
        VideoCodec::Av1 => "ivf",
    };
    let mut child = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            input_fmt,
            "-i",
            "pipe:0",
            "-f",
            "yuv4mpegpipe",
            "-pix_fmt",
            "yuv420p",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("ffmpeg not available on PATH for post-run quality decode")?;

    let mut stdin = child.stdin.take().context("ffmpeg stdin unavailable")?;
    let stdout = child.stdout.take().context("ffmpeg stdout unavailable")?;
    let writer = std::thread::Builder::new()
        .name("nanoctl-bench-ffmpeg-in".into())
        .spawn(move || {
            if codec == VideoCodec::Av1 {
                let header = build_ivf_header(width, height, fps, payloads.len() as u32);
                if stdin.write_all(&header).is_err() {
                    return;
                }
            }
            for (idx, au) in payloads.into_iter().enumerate() {
                if codec == VideoCodec::Av1 {
                    let mut frame_hdr = [0u8; 12];
                    frame_hdr[0..4].copy_from_slice(&(au.len() as u32).to_le_bytes());
                    frame_hdr[4..12].copy_from_slice(&(idx as u64).to_le_bytes());
                    if stdin.write_all(&frame_hdr).is_err() {
                        return;
                    }
                }
                if stdin.write_all(&au).is_err() {
                    return;
                }
            }
            let _ = stdin.flush();
        })?;

    let mut frames = Vec::new();
    if let Ok(mut reader) = Y4mReader::new(stdout) {
        while let Ok(Some(frame)) = reader.next_frame() {
            frames.push(frame);
        }
    }
    let _ = writer.join();
    let _ = child.wait();
    Ok(frames)
}

fn percentile(sorted: &[f64], fraction: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let idx = ((sorted.len() as f64 * fraction).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    Some(sorted[idx])
}

#[cfg(feature = "media")]
fn distribution(values: &mut [f64]) -> Value {
    if values.is_empty() {
        return json!({
            "count": 0,
            "mean": Value::Null,
            "min": Value::Null,
            "p05": Value::Null,
            "p50": Value::Null,
            "p95": Value::Null,
            "p99": Value::Null,
            "max": Value::Null,
        });
    }
    values.sort_by(f64::total_cmp);
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    json!({
        "count": values.len(),
        "mean": mean,
        "min": values.first(),
        "p05": percentile(values, 0.05),
        "p50": percentile(values, 0.50),
        "p95": percentile(values, 0.95),
        "p99": percentile(values, 0.99),
        "max": values.last(),
    })
}

#[cfg(feature = "media")]
pub(crate) fn pipeline_snapshot(pipeline: &VideoPipeline) -> HashMap<&'static str, u64> {
    pipeline_stats_snapshot(&pipeline.stats)
}

#[cfg(feature = "media")]
pub(crate) fn pipeline_stats_snapshot(
    s: &crate::media::PipelineStats,
) -> HashMap<&'static str, u64> {
    HashMap::from([
        ("frames_captured", s.frames_captured.load(Ordering::Relaxed)),
        ("frames_encoded", s.frames_encoded.load(Ordering::Relaxed)),
        ("changed_encodes", s.changed_encodes.load(Ordering::Relaxed)),
        (
            "unchanged_encodes",
            s.unchanged_encodes.load(Ordering::Relaxed),
        ),
        (
            "skipped_unchanged",
            s.skipped_unchanged.load(Ordering::Relaxed),
        ),
        ("keepalives", s.keepalives.load(Ordering::Relaxed)),
        ("bytes_sent", s.bytes_sent.load(Ordering::Relaxed)),
        ("fresh_frames", s.fresh_frames.load(Ordering::Relaxed)),
        ("compare_ns", s.compare_ns.load(Ordering::Relaxed)),
        ("capture_wait_ns", s.capture_wait_ns.load(Ordering::Relaxed)),
        ("preprocess_ns", s.preprocess_ns.load(Ordering::Relaxed)),
        ("backend_ns", s.backend_ns.load(Ordering::Relaxed)),
        (
            "color_convert_ns",
            s.color_convert_ns.load(Ordering::Relaxed),
        ),
        ("queue_ns", s.queue_ns.load(Ordering::Relaxed)),
        ("send_ns", s.send_ns.load(Ordering::Relaxed)),
        ("encode_attempts", s.encode_attempts.load(Ordering::Relaxed)),
        ("empty_encodes", s.empty_encodes.load(Ordering::Relaxed)),
        ("pacer_skips", s.pacer_skips.load(Ordering::Relaxed)),
        (
            "backpressure_skips",
            s.backpressure_skips.load(Ordering::Relaxed),
        ),
        (
            "dc_backpressure_events",
            s.dc_backpressure_events.load(Ordering::Relaxed),
        ),
    ])
}

#[cfg(feature = "media")]
fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(feature = "media")]
pub async fn run(options: ReplayOptions) -> Result<Value> {
    let (mut generator, source_width, source_height, native_fps) = FrameGenerator::open(&options)?;
    let target_fps = if options.input.is_some() && options.fps == 60 && native_fps > 0.5 {
        native_fps.round().clamp(1.0, 240.0) as u16
    } else {
        options.fps
    };

    let dc_receiver = Arc::new(Mutex::new(DcVideoReceiver::new(options.seconds as usize)));
    let rtp_stats = Arc::new(Mutex::new(RtpStats {
        wire_bytes_per_second: vec![0; options.seconds as usize],
        ..Default::default()
    }));

    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs()?;
    let registry = register_default_interceptors(Registry::new(), &mut media_engine)?;
    let mut settings = SettingEngine::default();
    settings.set_include_loopback_candidate(true);
    settings.set_ip_filter(Box::new(|ip| ip.is_ipv4() && ip.is_loopback()));
    let controller = Arc::new(
        APIBuilder::new()
            .with_setting_engine(settings)
            .with_media_engine(media_engine)
            .with_interceptor_registry(registry)
            .build()
            .new_peer_connection(RTCConfiguration::default())
            .await?,
    );

    controller.on_track({
        let rtp_stats = rtp_stats.clone();
        Box::new(move |track, receiver, _| {
            let rtp_stats = rtp_stats.clone();
            Box::pin(async move {
                tokio::spawn(async move { while receiver.read_rtcp().await.is_ok() {} });
                while let Ok((packet, _)) = track.read_rtp().await {
                    let now = Instant::now();
                    let mut stats = rtp_stats.lock().unwrap();
                    let Some(start) = stats.measure_start else {
                        continue;
                    };
                    let elapsed = now.saturating_duration_since(start);
                    let idx = elapsed.as_secs() as usize;
                    if idx >= stats.wire_bytes_per_second.len() {
                        continue;
                    }
                    stats.wire_bytes_per_second[idx] += packet.payload.len() as u64;
                    if packet.header.marker && stats.timestamps.insert(packet.header.timestamp) {
                        stats.frames_received += 1;
                        stats.arrivals_ms.push(elapsed.as_secs_f64() * 1000.0);
                    }
                }
            })
        })
    });

    controller
        .add_transceiver_from_kind(RTPCodecType::Video, None)
        .await?;
    let control_dc = controller
        .create_data_channel("nanoctl.control.v1", None)
        .await?;

    let mut idr_dc_opt: Option<Arc<RTCDataChannel>> = None;
    let mut delta_dc_opt: Option<Arc<RTCDataChannel>> = None;
    if options.transport == TransportMode::DataChannel {
        let delta_dc = controller
            .create_data_channel(
                "nanoctl.video.v1",
                Some(RTCDataChannelInit {
                    ordered: Some(false),
                    // Mirror the real viewer: unordered delivery with
                    // time-bounded retransmission (160ms) rather than pure
                    // fire-and-forget. NANOCTL_BENCH_DELTA_RETRANSMITS=0
                    // reproduces the older pure-unstable harness behavior.
                    max_packet_life_time: match std::env::var("NANOCTL_BENCH_DELTA_RETRANSMITS") {
                        Ok(_) => None,
                        Err(_) => match std::env::var("NANOCTL_BENCH_DELTA_MAX_LIFE_MS") {
                            Ok(v) => v.parse::<u16>().ok().filter(|ms| *ms > 0),
                            Err(_) => Some(160),
                        },
                    },
                    max_retransmits: std::env::var("NANOCTL_BENCH_DELTA_RETRANSMITS")
                        .ok()
                        .and_then(|v| v.parse::<u16>().ok()),
                    ..Default::default()
                }),
            )
            .await?;
        let idr_dc = controller
            .create_data_channel("nanoctl.video-idr.v1", None)
            .await?;
        let attach_handler = |channel: &Arc<RTCDataChannel>, kf_target: Arc<RTCDataChannel>| {
            let rx = dc_receiver.clone();
            channel.on_message(Box::new(move |msg| {
                // The reliable IDR lane also carries tiny "KI<seq>" text
                // in-flight hints. They are not video wire format; feeding
                // them to the binary parser corrupts the sequence tracker
                // ("KI18" reads as a huge u32) and causes a keyframe storm
                // the real viewer never experiences.
                if msg.is_string {
                    return Box::pin(async {});
                }
                let need_kf = {
                    let mut guard = rx.lock().unwrap();
                    guard.on_message(&msg.data, Instant::now(), now_unix_ms())
                };
                let kf_target = kf_target.clone();
                Box::pin(async move {
                    if need_kf {
                        let _ = kf_target.send_text("KF".to_owned()).await;
                    }
                })
            }));
        };
        attach_handler(&delta_dc, idr_dc.clone());
        attach_handler(&idr_dc, idr_dc.clone());
        delta_dc_opt = Some(delta_dc);
        idr_dc_opt = Some(idr_dc);
    }

    let offer = controller.create_offer(None).await?;
    let mut gathering = controller.gathering_complete_promise().await;
    controller.set_local_description(offer).await?;
    let _ = timeout(Duration::from_secs(10), gathering.recv()).await?;
    let offer = controller
        .local_description()
        .await
        .context("missing local offer")?;
    let serialized = json!({
        "version": 2,
        "sessionId": "replay-bench",
        "controllerEpoch": "replay-controller",
        "hostEpoch": "",
        "sequence": 0,
        "sender": "controller",
        "sentAt": 1,
        "payload": {"type": "offer", "sdp": offer.sdp}
    })
    .to_string();
    let (signals_tx, mut signals_rx) = tokio::sync::mpsc::channel(256);
    let host = HostPeer::answer_loopback_bench(
        signals_tx,
        "replay-bench".into(),
        &serialized,
        "replay-host".into(),
    )
    .await?;

    timeout(Duration::from_secs(20), async {
        while controller.connection_state() != RTCPeerConnectionState::Connected {
            if let Ok(Some(signal)) = timeout(Duration::from_millis(100), signals_rx.recv()).await {
                let payload = &signal["envelope"]["payload"];
                match payload["type"].as_str() {
                    Some("answer") => {
                        controller
                            .set_remote_description(RTCSessionDescription::answer(
                                payload["sdp"]
                                    .as_str()
                                    .context("missing answer SDP")?
                                    .into(),
                            )?)
                            .await?;
                    }
                    Some("ice-candidate") => {
                        controller
                            .add_ice_candidate(RTCIceCandidateInit {
                                candidate: payload["candidate"]
                                    .as_str()
                                    .context("missing candidate")?
                                    .into(),
                                sdp_mid: payload["sdpMid"].as_str().map(str::to_owned),
                                sdp_mline_index: payload["sdpMLineIndex"]
                                    .as_u64()
                                    .map(|v| v as u16),
                                username_fragment: None,
                            })
                            .await?;
                    }
                    _ => {}
                }
            }
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("loopback ICE connection timed out")??;

    let mut dc_open = false;
    let mut idr_open = false;
    if let (Some(delta_dc), Some(idr_dc)) = (&delta_dc_opt, &idr_dc_opt) {
        let host_dc = host.video_data_channel();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            dc_open = delta_dc.ready_state()
                == webrtc::data_channel::data_channel_state::RTCDataChannelState::Open
                && host_dc.channel.lock().unwrap().is_some();
            idr_open = idr_dc.ready_state()
                == webrtc::data_channel::data_channel_state::RTCDataChannelState::Open
                && host_dc.idr_channel.lock().unwrap().is_some();
            if dc_open && idr_open {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        ensure!(
            dc_open && idr_open,
            "loopback video data channels failed to open within 5s (delta_open={dc_open}, idr_open={idr_open})"
        );
    }

    let (pipeline, feeder) = spawn_video_injected(
        host.video_track(),
        host.video_data_channel(),
        host.keyframe_requests(),
        host.link_feedback(),
        host.video_network_sender(),
        host.viewer_limits(),
        host.display_selection(),
        host.display_selection_feedback_sender(),
        host.connection_state(),
        VideoQuality {
            max_bitrate_kbps: options.bitrate_kbps,
            max_fps: target_fps,
            max_width: source_width,
            max_height: source_height,
            latency_mode: options.latency_mode,
            encoder_preference: options.encoder,
            codec: options.codec,
            h264_high: false,
            h264_cabac: false,
        },
        source_width,
        source_height,
    );

    if let Some(idr_dc) = &idr_dc_opt {
        let _ = idr_dc.send_text("KF".to_owned()).await;
    }

    let maintenance_stop = Arc::new(AtomicBool::new(false));
    let maintenance_task = if let Some(idr_dc) = idr_dc_opt.clone() {
        let rx = dc_receiver.clone();
        let stop = maintenance_stop.clone();
        let control = control_dc.clone();
        Some(tokio::spawn(async move {
            let mut tick_count = 0u64;
            let mut interval = tokio::time::interval(Duration::from_millis(100));
            while !stop.load(Ordering::Acquire) {
                interval.tick().await;
                tick_count += 1;
                let now = Instant::now();
                let need_kf = {
                    let mut guard = rx.lock().unwrap();
                    let expired_kf = guard.expire(now);
                    let retry_kf = tick_count.is_multiple_of(4) && guard.poll_keyframe_retry(now);
                    expired_kf || retry_kf
                };
                if need_kf {
                    let _ = idr_dc.send_text("KF".to_owned()).await;
                }
                let loss = if tick_count.is_multiple_of(10) {
                    rx.lock().unwrap().take_link_loss()
                } else {
                    None
                };
                if let Some(loss) = loss {
                    let msg = json!({ "type": "link-stats", "loss": loss }).to_string();
                    let _ = control.send_text(msg).await;
                }
            }
        }))
    } else {
        None
    };

    let total_measured_frames = (u64::from(target_fps) * options.seconds).max(1) as usize;
    let ref_stride = if options.measure_quality && options.max_ref_frames > 0 {
        (total_measured_frames / options.max_ref_frames).max(1)
    } else {
        usize::MAX
    };

    let pushed_times = Arc::new(Mutex::new(HashMap::<u32, Instant>::new()));
    let source_refs = Arc::new(Mutex::new(HashMap::<u32, CompactI420>::new()));
    let feeder_stop = Arc::new(AtomicBool::new(false));
    let feeder_eof = Arc::new(AtomicBool::new(false));
    let in_measure_flag = Arc::new(AtomicBool::new(false));

    let feeder_thread = {
        let pushed_times = pushed_times.clone();
        let source_refs = source_refs.clone();
        let feeder_stop = feeder_stop.clone();
        let feeder_eof = feeder_eof.clone();
        let in_measure_flag = in_measure_flag.clone();
        let max_ref_frames = options.max_ref_frames;
        let measure_quality = options.measure_quality;
        let synthetic_scene = options.input.is_none().then_some(options.scene);
        std::thread::Builder::new()
            .name("nanoctl-replay-feeder".into())
            .spawn(move || -> Result<u64> {
                let frame_interval = Duration::from_secs_f64(1.0 / f64::from(target_fps.max(1)));
                let origin = Instant::now();
                let mut frame_id = 1u32;
                let mut last_tag_id = 0u32;
                let mut measured_index = 0usize;
                let mut pushed_measured = 0u64;
                while !feeder_stop.load(Ordering::Acquire) {
                    let Some(mut rgba) = generator.next_rgba(frame_id)? else {
                        feeder_eof.store(true, Ordering::Release);
                        break;
                    };
                    let tag_id = synthetic_scene
                        .map(|scene| synthetic_frame_tag(scene, target_fps, frame_id))
                        .unwrap_or(frame_id);
                    stamp_tag_rgba(
                        &mut rgba,
                        source_width as usize,
                        source_height as usize,
                        tag_id,
                    );
                    let tag_changed = tag_id != last_tag_id;
                    last_tag_id = tag_id;
                    let measuring = in_measure_flag.load(Ordering::Acquire);
                    if measuring {
                        if tag_changed
                            && measure_quality
                            && max_ref_frames > 0
                            && measured_index.is_multiple_of(ref_stride)
                        {
                            let mut refs = source_refs.lock().unwrap();
                            if refs.len() < max_ref_frames
                                && let Ok(i420) = CompactI420::from_rgba(
                                    source_width as usize,
                                    source_height as usize,
                                    &rgba,
                                )
                            {
                                refs.insert(tag_id, i420);
                            }
                        }
                        measured_index += 1;
                    }
                    let push_at = Instant::now();
                    if !feeder.push_rgba(source_width, source_height, rgba) {
                        break;
                    }
                    if measuring {
                        if tag_changed {
                            pushed_times.lock().unwrap().insert(tag_id, push_at);
                        }
                        pushed_measured += 1;
                    }
                    frame_id = frame_id.wrapping_add(1).max(1);
                    let next_due = origin + frame_interval.saturating_mul(frame_id);
                    if let Some(sleep_for) = next_due.checked_duration_since(Instant::now()) {
                        std::thread::sleep(sleep_for);
                    }
                }
                feeder.finish();
                Ok(pushed_measured)
            })?
    };

    if options.warmup_seconds > 0 {
        let warmup_end = Instant::now() + Duration::from_secs(options.warmup_seconds);
        while Instant::now() < warmup_end && !feeder_eof.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    let initial_pipe = pipeline_snapshot(&pipeline);
    let cpu_start = sample_process_cpu();
    let measure_start = Instant::now();
    in_measure_flag.store(true, Ordering::Release);
    dc_receiver.lock().unwrap().begin_measurement(measure_start);
    {
        let mut rtp = rtp_stats.lock().unwrap();
        rtp.measure_start = Some(measure_start);
        rtp.wire_bytes_per_second = vec![0; options.seconds as usize];
        rtp.frames_received = 0;
        rtp.timestamps.clear();
        rtp.arrivals_ms.clear();
    }

    let mut per_second_target_kbps = Vec::with_capacity(options.seconds as usize);
    let mut per_second_target_fps = Vec::with_capacity(options.seconds as usize);
    for second in 1..=options.seconds {
        let target_at = measure_start + Duration::from_secs(second);
        while Instant::now() < target_at {
            if feeder_eof.load(Ordering::Acquire) {
                break;
            }
            let rem = target_at.saturating_duration_since(Instant::now());
            tokio::time::sleep(rem.min(Duration::from_millis(50))).await;
        }
        per_second_target_kbps.push(pipeline.stats.target_kbps.load(Ordering::Relaxed));
        per_second_target_fps.push(pipeline.stats.target_fps.load(Ordering::Relaxed));
        if feeder_eof.load(Ordering::Acquire) {
            break;
        }
    }

    let elapsed = measure_start.elapsed().as_secs_f64().max(0.001);
    in_measure_flag.store(false, Ordering::Release);
    let cpu_end = sample_process_cpu();
    let peak_rss_mb = sample_peak_rss_mb();
    let final_pipe = pipeline_snapshot(&pipeline);
    let finished_early = pipeline.is_finished();

    feeder_stop.store(true, Ordering::Release);
    maintenance_stop.store(true, Ordering::Release);
    if let Some(task) = maintenance_task {
        let _ = task.await;
    }
    pipeline.stop().await;
    let frames_pushed = feeder_thread
        .join()
        .map_err(|_| anyhow!("replay feeder thread panicked"))??;
    host.close().await?;
    controller.close().await?;
    ensure!(
        !finished_early,
        "video pipeline terminated early during replay benchmark"
    );

    let mut dc = dc_receiver.lock().unwrap();
    let rtp = rtp_stats.lock().unwrap();

    let (
        delivered_frames,
        wire_bytes_per_second,
        arrivals_ms,
        keyframes_received,
        reordered_frames,
        late_frames,
        gaps,
        kf_requests,
        mut transit_ms,
        mut recovery_ms,
    ) = if options.transport == TransportMode::DataChannel {
        (
            dc.delivered_frames,
            dc.wire_bytes_per_second.clone(),
            dc.arrivals_ms.clone(),
            dc.keyframes_received,
            dc.reordered_frames,
            dc.late_frames,
            dc.gaps,
            dc.kf_requests,
            std::mem::take(&mut dc.transit_ms),
            std::mem::take(&mut dc.recovery_ms),
        )
    } else {
        (
            rtp.frames_received,
            rtp.wire_bytes_per_second.clone(),
            rtp.arrivals_ms.clone(),
            0,
            0,
            0,
            0,
            0,
            Vec::new(),
            Vec::new(),
        )
    };
    let stored_aus = std::mem::take(&mut dc.stored_aus);
    let stored_au_overflow = dc.stored_au_overflow;
    drop(dc);
    drop(rtp);

    let mut pipe_delta = serde_json::Map::new();
    for (key, end_val) in &final_pipe {
        let start_val = initial_pipe.get(key).copied().unwrap_or(0);
        pipe_delta.insert((*key).to_owned(), json!(end_val.saturating_sub(start_val)));
    }
    let frames_encoded_delta = pipe_delta
        .get("frames_encoded")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let bytes_sent_delta = pipe_delta
        .get("bytes_sent")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    ensure!(
        delivered_frames > 0 || options.seconds == 0,
        "replay benchmark delivered 0 frames over {} ({}s): frames_pushed={frames_pushed}, frames_encoded={frames_encoded_delta}, bytes_sent={bytes_sent_delta}, codec={}, dc_open={dc_open}, idr_open={idr_open}",
        options.transport.as_str(),
        options.seconds,
        options.codec.id(),
    );

    let total_wire_bytes: u64 = wire_bytes_per_second.iter().sum();
    let wire_kbps_avg = total_wire_bytes as f64 * 8.0 / elapsed / 1000.0;
    let delivered_fps = delivered_frames as f64 / elapsed;

    let mut inter_frame_ms: Vec<f64> = arrivals_ms.windows(2).map(|w| w[1] - w[0]).collect();
    let stalls_gt_50ms = inter_frame_ms.iter().filter(|&&d| d > 50.0).count() as u64;
    let stalls_gt_100ms = inter_frame_ms.iter().filter(|&&d| d > 100.0).count() as u64;

    let mut e2e_latency_ms = Vec::new();
    let mut psnr_samples = Vec::new();
    let mut ssim_samples = Vec::new();
    let mut decoded_frames = 0u64;
    let mut decode_errors = 0u64;
    let mut tag_matches = 0u64;
    let mut quality_matched_frames = 0u64;
    let mut quality_decoder = "none";
    let mut quality_note: Option<String> = None;

    if options.measure_quality
        && options.transport == TransportMode::DataChannel
        && !stored_aus.is_empty()
    {
        let pushed_map = pushed_times.lock().unwrap();
        let ref_map = source_refs.lock().unwrap();
        let mut seen_e2e_tags = std::collections::HashSet::<u32>::new();

        // Fast path: OpenH264 in-process decode (works for Baseline H.264).
        if options.codec == VideoCodec::H264
            && let Ok(mut decoder) = Decoder::new()
        {
            for item in &stored_aus {
                match decoder.decode(&item.au) {
                    Ok(Some(decoded)) => {
                        if !item.in_measurement {
                            continue;
                        }
                        decoded_frames += 1;
                        let (dw, dh) = decoded.dimensions();
                        let (sy, _, _) = decoded.strides();
                        if let Some(fid) = read_tag_luma(decoded.y(), sy, dw, dh) {
                            tag_matches += 1;
                            if seen_e2e_tags.insert(fid)
                                && let Some(&pushed_at) = pushed_map.get(&fid)
                                && item.received_at >= pushed_at
                            {
                                e2e_latency_ms.push(
                                    item.received_at.duration_since(pushed_at).as_secs_f64()
                                        * 1000.0,
                                );
                            }
                            if let Some(reference) = ref_map.get(&fid)
                                && reference.width == dw
                                && reference.height == dh
                            {
                                quality_matched_frames += 1;
                                let view = DecodedYuvView(&decoded);
                                psnr_samples.push(i420_psnr_cropped(reference, &view, TAG_HEIGHT));
                                ssim_samples.push(luma_ssim_cropped(reference, &view, TAG_HEIGHT));
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(_) => {
                        if item.in_measurement {
                            decode_errors += 1;
                        }
                    }
                }
            }
            if decoded_frames > 0 {
                quality_decoder = "openh264";
            }
        }

        // Fallback: pipe captured AUs through `ffmpeg` for HW H.264 High/Main,
        // HEVC, and AV1 streams that OpenH264's Baseline decoder cannot decode.
        if decoded_frames == 0 {
            let au_meta: Vec<(Instant, bool)> = stored_aus
                .iter()
                .map(|item| (item.received_at, item.in_measurement))
                .collect();
            let payloads: Vec<Vec<u8>> = stored_aus.into_iter().map(|item| item.au).collect();
            match decode_aus_with_ffmpeg(
                options.codec,
                source_width,
                source_height,
                target_fps,
                payloads,
            ) {
                Ok(frames) if !frames.is_empty() => {
                    quality_decoder = "ffmpeg";
                    decode_errors = 0;
                    seen_e2e_tags.clear();
                    for (idx, frame) in frames.iter().enumerate() {
                        let meta = au_meta.get(idx).copied();
                        let in_measurement = meta.map(|(_, m)| m).unwrap_or(true);
                        if !in_measurement {
                            continue;
                        }
                        decoded_frames += 1;
                        if let Some(fid) =
                            read_tag_luma(&frame.y, frame.width, frame.width, frame.height)
                        {
                            tag_matches += 1;
                            if seen_e2e_tags.insert(fid)
                                && let Some((received_at, _)) = meta
                                && let Some(&pushed_at) = pushed_map.get(&fid)
                                && received_at >= pushed_at
                            {
                                let ms =
                                    received_at.duration_since(pushed_at).as_secs_f64() * 1000.0;
                                if ms < 10_000.0 {
                                    e2e_latency_ms.push(ms);
                                }
                            }
                            if let Some(reference) = ref_map.get(&fid)
                                && reference.width == frame.width
                                && reference.height == frame.height
                            {
                                quality_matched_frames += 1;
                                psnr_samples.push(i420_psnr_cropped(reference, frame, TAG_HEIGHT));
                                ssim_samples.push(luma_ssim_cropped(reference, frame, TAG_HEIGHT));
                            }
                        }
                    }
                }
                Ok(_) => {
                    quality_note = Some(format!(
                        "ffmpeg decoded 0 {} frames from captured access units",
                        options.codec.id()
                    ));
                }
                Err(error) => {
                    quality_note = Some(format!(
                        "install ffmpeg on PATH for {} PSNR/SSIM/e2e scoring ({error})",
                        options.codec.id()
                    ));
                }
            }
        }
    }

    let backend_ns_delta = pipe_delta
        .get("backend_ns")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let color_convert_ns_delta = pipe_delta
        .get("color_convert_ns")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let avg_encode_ms = (frames_encoded_delta > 0)
        .then(|| backend_ns_delta as f64 / frames_encoded_delta as f64 / 1e6);
    let avg_color_convert_ms = (frames_encoded_delta > 0)
        .then(|| color_convert_ns_delta as f64 / frames_encoded_delta as f64 / 1e6);

    let process_cpu_percent = match (cpu_start, cpu_end) {
        (Some(s), Some(e)) => Some(((e.cpu_seconds - s.cpu_seconds).max(0.0) / elapsed) * 100.0),
        _ => None,
    };

    let source_label = options
        .input
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| format!("synthetic:{}", options.scene.as_str()));

    Ok(json!({
        "schema_version": 1,
        "source": source_label,
        "dimensions": { "width": source_width, "height": source_height },
        "target_fps": target_fps,
        "seconds": elapsed,
        "warmup_seconds": options.warmup_seconds,
        "config": {
            "bitrate_kbps": options.bitrate_kbps,
            "codec": options.codec.id(),
            "transport": options.transport.as_str(),
            "latency_mode": format!("{:?}", options.latency_mode).to_lowercase(),
            "encoder_preference": format!("{:?}", options.encoder).to_lowercase(),
            "impairment": {
                "loss_ppm": std::env::var("NANOCTL_TEST_VIDEO_LOSS_PPM").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0),
                "reorder_ppm": std::env::var("NANOCTL_TEST_VIDEO_REORDER_PPM").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0),
                "jitter_ms": std::env::var("NANOCTL_TEST_VIDEO_JITTER_MS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0),
                "bandwidth_kbps": std::env::var("NANOCTL_TEST_VIDEO_BANDWIDTH_KBPS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0),
            }
        },
        "delivery": {
            "frames_pushed": frames_pushed,
            "frames_delivered": delivered_frames,
            "delivered_fps": delivered_fps,
            "drop_rate": if frames_pushed > 0 {
                (frames_pushed.saturating_sub(delivered_frames)) as f64 / frames_pushed as f64
            } else {
                0.0
            },
            "keyframes_received": keyframes_received,
            "reordered_frames": reordered_frames,
            "late_frames": late_frames,
            "gaps": gaps,
            "kf_requests": kf_requests,
            "stalls_gt_50ms": stalls_gt_50ms,
            "stalls_gt_100ms": stalls_gt_100ms,
            "inter_frame_ms": distribution(&mut inter_frame_ms),
            "recovery_ms": distribution(&mut recovery_ms),
        },
        "latency": {
            "e2e_ms": distribution(&mut e2e_latency_ms),
            "wire_transit_ms": distribution(&mut transit_ms),
            "avg_encode_ms": avg_encode_ms,
            "avg_color_convert_ms": avg_color_convert_ms,
        },
        "bitrate": {
            "wire_bytes": total_wire_bytes,
            "wire_kbps_avg": wire_kbps_avg,
            "wire_mbps_avg": wire_kbps_avg / 1000.0,
            "wire_kbps_per_second": wire_bytes_per_second.iter().map(|&b| b as f64 * 8.0 / 1000.0).collect::<Vec<_>>(),
            "target_kbps_per_second": per_second_target_kbps,
            "target_fps_per_second": per_second_target_fps,
        },
        "quality": {
            "enabled": options.measure_quality,
            "decoder": quality_decoder,
            "note": quality_note,
            "decoded_frames": decoded_frames,
            "decode_errors": decode_errors,
            "tag_matches": tag_matches,
            "matched_ref_frames": quality_matched_frames,
            "au_buffer_overflow": stored_au_overflow,
            "psnr_db": distribution(&mut psnr_samples),
            "ssim": distribution(&mut ssim_samples),
        },
        "resources": {
            "process_cpu_percent": process_cpu_percent,
            "peak_rss_mb": peak_rss_mb,
        },
        "pipeline": pipe_delta,
    }))
}

#[cfg(feature = "media")]
pub fn print_summary(report: &Value) {
    let source = report["source"].as_str().unwrap_or("?");
    let fps = report["delivery"]["delivered_fps"].as_f64().unwrap_or(0.0);
    let mbps = report["bitrate"]["wire_mbps_avg"].as_f64().unwrap_or(0.0);
    let e2e_p50 = report["latency"]["e2e_ms"]["p50"].as_f64();
    let e2e_p99 = report["latency"]["e2e_ms"]["p99"].as_f64();
    let psnr_p50 = report["quality"]["psnr_db"]["p50"].as_f64();
    let psnr_p05 = report["quality"]["psnr_db"]["p05"].as_f64();
    let ssim_p50 = report["quality"]["ssim"]["p50"].as_f64();
    let ssim_p05 = report["quality"]["ssim"]["p05"].as_f64();
    let stalls = report["delivery"]["stalls_gt_50ms"].as_u64().unwrap_or(0);
    let kf = report["delivery"]["keyframes_received"]
        .as_u64()
        .unwrap_or(0);
    let cpu = report["resources"]["process_cpu_percent"].as_f64();
    let rss = report["resources"]["peak_rss_mb"].as_f64();
    let fmt = |v: Option<f64>, d: usize| v.map_or_else(|| "n/a".into(), |x| format!("{x:.d$}"));
    println!(
        "replay-bench source={source} fps={fps:.1} wire={mbps:.2}Mbps e2e_p50={}ms e2e_p99={}ms psnr_p50={}dB psnr_p05={}dB ssim_p50={} ssim_p05={} stalls50={stalls} kf={kf} cpu={}% rss={}MB",
        fmt(e2e_p50, 1),
        fmt(e2e_p99, 1),
        fmt(psnr_p50, 2),
        fmt(psnr_p05, 2),
        fmt(ssim_p50, 4),
        fmt(ssim_p05, 4),
        fmt(cpu, 1),
        fmt(rss, 1),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn frame_tag_roundtrips_through_luma_with_quantization_noise() {
        let (w, h) = (320usize, 180usize);
        for &id in &[1u32, 42, 65_535, 0x00ab_cdef, 0x00ff_ffff] {
            let mut rgba = vec![100u8; w * h * 4];
            stamp_tag_rgba(&mut rgba, w, h, id);
            let mut i420 = CompactI420::from_rgba(w, h, &rgba).unwrap();
            for (idx, px) in i420.y.iter_mut().enumerate() {
                let delta: i16 = if idx.is_multiple_of(2) { 25 } else { -25 };
                *px = (i16::from(*px) + delta).clamp(0, 255) as u8;
            }
            assert_eq!(read_tag_luma(&i420.y, w, w, h), Some(id));
        }
    }

    #[test]
    fn frame_tag_rejects_corrupted_crc() {
        let word = encode_tag_word(1234);
        assert_eq!(decode_tag_word(word), Some(1234));
        assert_eq!(decode_tag_word(word ^ (1 << 3)), None);
        assert_eq!(decode_tag_word(word ^ (1 << 27)), None);
    }

    #[test]
    fn y4m_reader_parses_stream_without_disk_files() {
        let (w, h) = (160usize, 64usize);
        let y_len = w * h;
        let uv_len = (w / 2) * (h / 2);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"YUV4MPEG2 W160 H64 F60:1 Ip A1:1 C420jpeg\n");
        bytes.extend_from_slice(b"FRAME\n");
        bytes.extend(std::iter::repeat_n(120u8, y_len));
        bytes.extend(std::iter::repeat_n(128u8, uv_len * 2));
        bytes.extend_from_slice(b"FRAME\n");
        bytes.extend(std::iter::repeat_n(200u8, y_len));
        bytes.extend(std::iter::repeat_n(128u8, uv_len * 2));

        let mut reader = Y4mReader::new(bytes.as_slice()).unwrap();
        assert_eq!((reader.width, reader.height), (160, 64));
        assert_eq!((reader.fps_num, reader.fps_den), (60, 1));
        let f1 = reader.next_frame().unwrap().unwrap();
        assert_eq!(f1.y[0], 120);
        let f2 = reader.next_frame().unwrap().unwrap();
        assert_eq!(f2.y[0], 200);
        assert!(reader.next_frame().unwrap().is_none());
    }

    #[test]
    fn psnr_and_ssim_score_identical_and_degraded_frames() {
        let (w, h) = (160usize, 80usize);
        let mut rng = 12345u64;
        let rgba = render_synthetic(SyntheticScene::ScrollGrid, w, h, 60, 7, &mut rng);
        let src = CompactI420::from_rgba(w, h, &rgba).unwrap();

        assert_eq!(i420_psnr_cropped(&src, &src, TAG_HEIGHT), 99.0);
        assert!((luma_ssim_cropped(&src, &src, TAG_HEIGHT) - 1.0).abs() < 1e-6);

        let mut degraded = src.clone();
        for (idx, px) in degraded.y[TAG_HEIGHT * w..].iter_mut().enumerate() {
            let delta: i16 = if idx.is_multiple_of(2) { 24 } else { -24 };
            *px = (i16::from(*px) + delta).clamp(0, 255) as u8;
        }
        let psnr = i420_psnr_cropped(&src, &degraded, TAG_HEIGHT);
        let ssim = luma_ssim_cropped(&src, &degraded, TAG_HEIGHT);
        assert!(psnr > 18.0 && psnr < 30.0, "unexpected psnr {psnr}");
        assert!(ssim > 0.3 && ssim < 0.95, "unexpected ssim {ssim}");
    }

    #[test]
    fn dc_receiver_reassembles_reorders_and_requests_kf_on_gap() {
        let start = Instant::now();
        let mut rx = DcVideoReceiver::new(10);
        rx.begin_measurement(start);

        let make_msg = |seq: u32, is_key: bool, payload: &[u8]| -> Vec<u8> {
            let mut msg = Vec::new();
            msg.extend_from_slice(&seq.to_le_bytes());
            msg.push(if is_key { DC_FLAG_KEYFRAME } else { 0 });
            msg.extend_from_slice(payload);
            msg
        };

        assert!(!rx.on_message(&make_msg(0, true, &[0, 0, 0, 1, 0x65, 1]), start, 100));
        assert_eq!(rx.delivered_frames, 1);
        assert_eq!(rx.keyframes_received, 1);

        assert!(!rx.on_message(&make_msg(2, false, &[0, 0, 0, 1, 0x41, 2]), start, 116));
        assert_eq!(rx.delivered_frames, 1);
        assert_eq!(rx.reordered_frames, 1);
        assert!(!rx.on_message(&make_msg(1, false, &[0, 0, 0, 1, 0x41, 1]), start, 118));
        assert_eq!(rx.delivered_frames, 3);

        let mut kf_requested = false;
        for seq in 4..=21u32 {
            kf_requested |=
                rx.on_message(&make_msg(seq, false, &[0, 0, 0, 1, 0x41, 9]), start, 200);
        }
        assert!(kf_requested);
        assert_eq!(rx.gaps, 1);
        assert!(rx.waiting_for_key);

        let recover_at = start + Duration::from_millis(85);
        assert!(!rx.on_message(&make_msg(22, true, &[0, 0, 0, 1, 0x65, 5]), recover_at, 285));
        assert!(!rx.waiting_for_key);
        assert_eq!(rx.recovery_ms.len(), 1);
        assert!((rx.recovery_ms[0] - 85.0).abs() < 1.0);
    }

    #[test]
    fn replay_options_validates_dimensions_and_modes() {
        let ok = ReplayOptions::parse(
            "code-scroll",
            None,
            1280,
            720,
            60,
            10,
            2,
            12_000,
            "auto",
            "h264",
            "responsiveness",
            "dc",
            true,
            48,
        )
        .unwrap();
        assert_eq!(ok.scene, SyntheticScene::CodeScroll);
        assert_eq!(ok.transport, TransportMode::DataChannel);
        assert!(
            ReplayOptions::parse(
                "scroll-grid",
                None,
                127,
                720,
                60,
                10,
                2,
                12_000,
                "auto",
                "h264",
                "responsiveness",
                "dc",
                true,
                48,
            )
            .is_err()
        );
    }

    #[test]
    fn static_burst_holds_constant_tag_during_static_half() {
        // 60fps => 240-frame cycle; frames 0..120 static, 120..240 scrolling.
        let t1 = synthetic_frame_tag(SyntheticScene::StaticBurst, 60, 1);
        let t50 = synthetic_frame_tag(SyntheticScene::StaticBurst, 60, 50);
        let t119 = synthetic_frame_tag(SyntheticScene::StaticBurst, 60, 119);
        assert_eq!(t1, 1);
        assert_eq!(t50, 1);
        assert_eq!(t119, 1);

        // Active half advances every frame.
        assert_eq!(
            synthetic_frame_tag(SyntheticScene::StaticBurst, 60, 120),
            120
        );
        assert_eq!(
            synthetic_frame_tag(SyntheticScene::StaticBurst, 60, 180),
            180
        );

        // Next cycle's static half holds constant at cycle boundary 240.
        assert_eq!(
            synthetic_frame_tag(SyntheticScene::StaticBurst, 60, 240),
            240
        );
        assert_eq!(
            synthetic_frame_tag(SyntheticScene::StaticBurst, 60, 300),
            240
        );

        // Non-static scenes advance every frame.
        assert_eq!(synthetic_frame_tag(SyntheticScene::ScrollGrid, 60, 50), 50);
    }

    #[test]
    fn ivf_header_encodes_av1_metadata() {
        let hdr = build_ivf_header(1280, 720, 60, 180);
        assert_eq!(&hdr[0..4], b"DKIF");
        assert_eq!(&hdr[8..12], b"AV01");
        assert_eq!(u16::from_le_bytes([hdr[12], hdr[13]]), 1280);
        assert_eq!(u16::from_le_bytes([hdr[14], hdr[15]]), 720);
        assert_eq!(u32::from_le_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]), 60);
        assert_eq!(
            u32::from_le_bytes([hdr[24], hdr[25], hdr[26], hdr[27]]),
            180
        );
    }
}
