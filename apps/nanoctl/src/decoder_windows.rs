//! Windows video decoder behind the same interface as the Mac one.
//!
//! The graphics card decodes into its own memory and Rune draws that texture, so frames never pass
//! through system memory. PCs without usable video hardware fall back to OpenH264 on the CPU.
use anyhow::{Result, anyhow};
use rune::{
    ColorInfo,
    native_surface::{
        ByteFrame, Format,
        windows::{D3d11FrameBridge, SharedTexture, adapter_luid},
    },
};
use std::{
    collections::VecDeque,
    mem::ManuallyDrop,
    sync::{Arc, Mutex, OnceLock, mpsc},
    time::Instant,
};
use windows::{
    Win32::{
        Foundation::{HMODULE, LUID},
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN},
            Direct3D11::*,
            Dxgi::{Common::DXGI_FORMAT_NV12, CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory4},
        },
        Media::MediaFoundation::*,
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree,
            },
            Variant::VARIANT,
        },
    },
    core::Interface,
};

/// Frames waiting for the decoder. A longer queue only adds delay.
const BACKLOG: usize = 8;
/// Give up on the graphics card after this many failures without a single picture.
const HARDWARE_ATTEMPTS: u32 = 3;

/// A decoder that keeps this many pictures in a row to itself is told where each one ends.
const HELD_TOO_LONG: u32 = 8;
/// The time between two pictures as far as the decoder knows, in its units of 100 ns.
const STEP: i64 = 10_000;

pub use crate::low_delay::Codec;
#[path = "../../../labs/av2/pipe.rs"]
mod av2;
pub fn av2_installed() -> bool {
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    *INSTALLED.get_or_init(av2::installed)
}

impl Codec {
    /// The session already removed unsupported and previously failed decoders.
    pub fn negotiate(available: &[String], preference: Option<&str>) -> Self {
        let has = |name: &str| available.iter().any(|c| c.eq_ignore_ascii_case(name));
        let wants = |name: &str| preference.is_some_and(|p| p.eq_ignore_ascii_case(name));
        if wants("av2") && has("av2") {
            Self::Av2
        } else if wants("h264") && has("h264") {
            Self::H264
        } else if wants("hevc") && has("hevc") {
            Self::Hevc
        } else if has("av1") {
            Self::Av1
        } else if has("hevc") {
            Self::Hevc
        } else {
            Self::H264
        }
    }

    pub fn hardware(self) -> bool {
        static AV1: OnceLock<bool> = OnceLock::new();
        static HEVC: OnceLock<bool> = OnceLock::new();
        let probe = match self {
            Self::H264 => return true, // OpenH264 is always available.
            Self::Av2 => return false,
            Self::Av1 => &AV1,
            Self::Hevc => &HEVC,
        };
        // Probe the adapter and the installed transform in a private COM apartment.
        *probe.get_or_init(|| {
            std::thread::spawn(move || Hardware::new(self).is_ok())
                .join()
                .unwrap_or(false)
        })
    }
}

/// How long one picture took from arriving to being ready.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub seq: u32,
    pub bytes: usize,
    pub key: bool,
    pub arrived: Instant,
    pub decoded: Instant,
    /// Newer pictures the decoder had already taken when it let go of this one.
    pub held: u32,
    pub hardware: bool,
}

/// A compressed picture on its way to the decoder.
struct Packet {
    au: Vec<u8>,
    seq: u32,
    key: bool,
    arrived: Instant,
}

impl Packet {
    fn done(&self, held: u32, hardware: bool) -> Timing {
        Timing {
            seq: self.seq,
            bytes: self.au.len(),
            key: self.key,
            arrived: self.arrived,
            decoded: Instant::now(),
            held,
            hardware,
        }
    }
}

pub enum Picture {
    Shared(SharedTexture),
    Bytes(ByteFrame),
}

/// One picture on its way to the window. The first `take` gets it.
#[derive(Clone)]
pub struct SendFrame(Arc<Mutex<Option<Picture>>>, pub Timing);

impl SendFrame {
    fn new(picture: Picture, timing: Timing) -> Self {
        Self(Arc::new(Mutex::new(Some(picture))), timing)
    }
    pub fn take(&self) -> Option<Picture> {
        self.0.lock().unwrap().take()
    }
}

pub struct Decoder {
    codec: Codec,
    queue: mpsc::SyncSender<Packet>,
    returned: mpsc::Receiver<Vec<u8>>,
    /// After a dropped frame, later ones refer to a picture we never decoded.
    needs_key: bool,
}

impl Decoder {
    pub fn new(codec: Codec, out: mpsc::Sender<Result<SendFrame, String>>) -> Self {
        let (queue, packets) = mpsc::sync_channel::<Packet>(BACKLOG);
        let (recycle, returned) = mpsc::sync_channel(BACKLOG);
        std::thread::Builder::new()
            .name("video-decode".into())
            .spawn(move || work(codec, packets, recycle, out))
            .expect("start the video thread");
        Self {
            codec,
            queue,
            returned,
            needs_key: false,
        }
    }

    /// Move the assembled frame to the worker and return an older buffer for reassembly.
    pub fn decode_owned(&mut self, au: &mut Vec<u8>, key: bool, seq: u32) -> Result<()> {
        if self.needs_key && !key && !starts_fresh(self.codec, au) {
            return Ok(());
        }
        let packet = Packet {
            au: crate::low_delay::rewrite(self.codec, au).unwrap_or_else(|| {
                std::mem::replace(au, self.returned.try_recv().unwrap_or_default())
            }),
            seq,
            key,
            arrived: Instant::now(),
        };
        match self.queue.try_send(packet) {
            Ok(()) => {
                self.needs_key = false;
                Ok(())
            }
            Err(mpsc::TrySendError::Full(_)) => {
                self.needs_key = true;
                Err(anyhow!("Video decoding fell behind"))
            }
            Err(mpsc::TrySendError::Disconnected(_)) => Err(anyhow!("Video decoding stopped")),
        }
    }
}

/// Whether an Annex B access unit holds a picture that needs no earlier ones.
fn starts_fresh(codec: Codec, au: &[u8]) -> bool {
    if matches!(codec, Codec::Av1 | Codec::Av2) {
        return false; // Only the transport keyframe flag applies.
    }
    au.windows(4).any(|w| {
        w[..3] == [0, 0, 1]
            && match codec {
                Codec::Av1 | Codec::Av2 => unreachable!(),
                Codec::H264 => w[3] & 0x1f == 5,
                Codec::Hevc => (16..=21).contains(&(w[3] >> 1 & 0x3f)),
            }
    })
}

fn decode_av2(
    recycle: &mpsc::SyncSender<Vec<u8>>,
    packets: mpsc::Receiver<Packet>,
    out: &mpsc::Sender<Result<SendFrame, String>>,
) -> Result<()> {
    use std::io::Read;
    let mut worker = av2::Pipe::spawn("decode")?;
    for packet in packets {
        let Some((&flag, unit)) = packet.au.split_first() else {
            continue;
        };
        anyhow::ensure!(
            flag <= 1 && !unit.is_empty() && unit.len() <= 32 * 1024 * 1024,
            "invalid AV2 unit"
        );
        worker.start(3, &[unit.len() as u32], unit)?;
        let w = worker.number()?;
        let h = worker.number()?;
        anyhow::ensure!(
            (16..=8192).contains(&w) && (16..=8192).contains(&h) && (w | h) & 1 == 0,
            "invalid AV2 dimensions"
        );
        let n = (w * h) as usize;
        let mut y = vec![0; n];
        let mut uv = vec![0; n / 2];
        worker.output.read_exact(&mut y)?;
        worker.output.read_exact(&mut uv)?;
        worker.finish()?;
        let picture = Picture::Bytes(ByteFrame::new(
            w,
            h,
            Format::Nv12Video,
            // The host feeds limited-range BT.601 I420 to the raw plane API.
            ColorInfo {
                matrix: rune::native_surface::Matrix::Bt601,
                ..ColorInfo::default()
            },
            [y, uv],
        ));
        let timing = packet.done(0, false);
        let _ = recycle.try_send(packet.au);
        if out.send(Ok(SendFrame::new(picture, timing))).is_err() {
            break;
        }
    }
    Ok(())
}

fn work(
    codec: Codec,
    packets: mpsc::Receiver<Packet>,
    recycle: mpsc::SyncSender<Vec<u8>>,
    out: mpsc::Sender<Result<SendFrame, String>>,
) {
    if codec == Codec::Av2 {
        if let Err(error) = decode_av2(&recycle, packets, &out) {
            let _ = out.send(Err(format!("AV2 decoder failed. {error:#}")));
        }
        return;
    }
    let mut hardware = match Hardware::new(codec) {
        Ok(hardware) => Some(hardware),
        Err(error) if codec != Codec::H264 => {
            let _ = out.send(Err(format!("{error:#}")));
            return;
        }
        Err(_) => None,
    };
    let mut software = None;
    let mut proven = false;
    let mut failures = 0;
    while let Ok(mut packet) = packets.recv() {
        let result = if let Some(decoder) = &mut hardware {
            decoder.decode(&mut packet)
        } else {
            decode_software(&mut software, &packet.au)
                .map(|picture| picture.map(|picture| (picture, packet.done(0, false))))
        };
        // Media Foundation and OpenH264 have consumed the compressed bytes.
        let _ = recycle.try_send(packet.au);
        match result {
            Ok(Some((picture, timing))) => {
                proven = true;
                failures = 0;
                if out.send(Ok(SendFrame::new(picture, timing))).is_err() {
                    return;
                }
            }
            Ok(None) => {}
            Err(error) => {
                failures += 1;
                if hardware.is_some() {
                    if codec == Codec::H264 && !proven && failures >= HARDWARE_ATTEMPTS {
                        hardware = None;
                    } else if let Some(decoder) = &mut hardware {
                        decoder.flush();
                    }
                } else {
                    software = None;
                }
                // The session answers an error by asking the host for a fresh picture.
                if out.send(Err(format!("{error:#}"))).is_err() {
                    return;
                }
            }
        }
    }
}

fn decode_software(
    decoder: &mut Option<openh264::decoder::Decoder>,
    au: &[u8],
) -> Result<Option<Picture>> {
    use openh264::formats::YUVSource;
    if decoder.is_none() {
        // Without parameter sets a new decoder can only fail.
        if !starts_fresh(Codec::H264, au) {
            return Ok(None);
        }
        *decoder = Some(openh264::decoder::Decoder::new()?);
    }
    let Some(yuv) = decoder.as_mut().unwrap().decode(au)? else {
        return Ok(None);
    };
    let (w, h) = yuv.dimensions();
    let (w, h) = (w & !1, h & !1);
    let (ys, us, vs) = yuv.strides();
    let mut luma = Vec::with_capacity(w * h);
    for row in yuv.y().chunks(ys).take(h) {
        luma.extend_from_slice(&row[..w]);
    }
    let mut chroma = Vec::with_capacity(w * h / 2);
    for (u, v) in yuv.u().chunks(us).zip(yuv.v().chunks(vs)).take(h / 2) {
        for (u, v) in u[..w / 2].iter().zip(&v[..w / 2]) {
            chroma.extend_from_slice(&[*u, *v]);
        }
    }
    Ok(Some(Picture::Bytes(ByteFrame::new(
        w as u32,
        h as u32,
        Format::Nv12Video,
        ColorInfo::default(),
        [luma, chroma],
    ))))
}

/// Media Foundation on the adapter that draws the window. Lives on one thread.
struct Hardware {
    transform: IMFTransform,
    context: ID3D11DeviceContext,
    bridge: D3d11FrameBridge,
    /// The visible part of the decoded texture, which is padded to whole blocks.
    crop: Option<[u32; 4]>,
    color: ColorInfo,
    full_range: bool,
    /// One step per picture, which is also how a finished one is matched to its packet.
    clock: i64,
    waiting: VecDeque<(i64, Timing)>,
    /// Pictures in a row that came out late.
    late: u32,
    /// Mark the end of every picture, so the decoder need not wait for the next one to see it.
    mark_end: bool,
    codec: Codec,
    _manager: IMFDXGIDeviceManager,
}

impl Hardware {
    fn new(codec: Codec) -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
            let device = device()?;
            let profile = match codec {
                Codec::H264 => D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
                Codec::Hevc => D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
                Codec::Av2 => unreachable!("AV2 uses dav2d"),
                Codec::Av1 => D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0,
            };
            let video: ID3D11VideoDevice = device.cast()?;
            if !video
                .CheckVideoDecoderFormat(&profile, DXGI_FORMAT_NV12)?
                .as_bool()
            {
                return Err(anyhow!("This graphics card cannot decode {codec:?}"));
            }
            let _ = device
                .cast::<ID3D11Multithread>()?
                .SetMultithreadProtected(true);
            let mut token = 0;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or_else(|| anyhow!("No video device manager"))?;
            manager.ResetDevice(&device, token)?;

            let transform = transform(codec)?;
            let attributes = transform.GetAttributes()?;
            if attributes.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 {
                return Err(anyhow!("The installed decoder does not use the graphics card"));
            }
            // Show each picture as soon as it is ready instead of holding some back.
            let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            if let Ok(options) = transform.cast::<ICodecAPI>() {
                // The type of the value is only documented for the encoder, so try both.
                let _ = options
                    .SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true))
                    .or_else(|_| {
                        options.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(1u32))
                    });
            }
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &subtype(codec))?;
            input.SetUINT32(
                &MF_MT_INTERLACE_MODE,
                MFVideoInterlace_Progressive.0 as u32,
            )?;
            // The real size replaces this one as soon as the first picture arrives.
            input.SetUINT64(&MF_MT_FRAME_SIZE, 1920 << 32 | 1080)?;
            input.SetUINT64(&MF_MT_FRAME_RATE, 60 << 32 | 1)?;
            transform.SetInputType(0, &input, 0)?;
            let context = device.GetImmediateContext()?;
            // SAFETY: Rune's D3D11 types and these are both a single non-null pointer to the same
            // COM interface. The bridge takes its own reference.
            let bridge = D3d11FrameBridge::new(&*(&raw const device).cast())
                .map_err(|error| anyhow!(error))?;
            let mut this = Self {
                transform,
                context,
                bridge,
                crop: None,
                color: ColorInfo::default(),
                full_range: false,
                clock: 0,
                waiting: VecDeque::new(),
                late: 0,
                mark_end: false,
                codec,
                _manager: manager,
            };
            this.pick_output()?;
            this.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            this.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(this)
        }
    }

    unsafe fn pick_output(&mut self) -> Result<()> {
        unsafe {
            for i in 0.. {
                let kind = self.transform.GetOutputAvailableType(0, i)?;
                let format = kind.GetGUID(&MF_MT_SUBTYPE)?;
                if format != MFVideoFormat_NV12 && format != MFVideoFormat_P010 {
                    continue;
                }
                self.transform.SetOutputType(0, &kind, 0)?;
                let size = kind.GetUINT64(&MF_MT_FRAME_SIZE)?;
                let mut area = [0u8; size_of::<MFVideoArea>()];
                self.crop = Some(
                    match kind.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area, None) {
                        Ok(()) => {
                            let area: MFVideoArea = std::ptr::read_unaligned(area.as_ptr().cast());
                            [
                                area.OffsetX.value as u32 & !1,
                                area.OffsetY.value as u32 & !1,
                                area.Area.cx as u32 & !1,
                                area.Area.cy as u32 & !1,
                            ]
                        }
                        Err(_) => [0, 0, (size >> 32) as u32 & !1, size as u32 & !1],
                    },
                );
                self.full_range = kind.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).unwrap_or(0)
                    == MFNominalRange_0_255.0 as u32;
                self.color = ColorInfo {
                    matrix: if kind.GetUINT32(&MF_MT_YUV_MATRIX).unwrap_or(0)
                        == MFVideoTransferMatrix_BT601.0 as u32
                    {
                        rune::native_surface::Matrix::Bt601
                    } else {
                        rune::native_surface::Matrix::Bt709
                    },
                    ..ColorInfo::default()
                };
                return Ok(());
            }
            unreachable!()
        }
    }

    fn decode(&mut self, packet: &mut Packet) -> Result<Option<(Picture, Timing)>> {
        if self.mark_end {
            // An access unit delimiter belongs to the next picture, so it completes this one.
            packet.au.extend_from_slice(match self.codec {
                Codec::Av1 | Codec::Av2 => &[],
                Codec::H264 => &[0, 0, 0, 1, 0x09, 0xf0],
                Codec::Hevc => &[0, 0, 0, 1, 0x46, 0x01, 0x50],
            });
        }
        let au = packet.au.as_slice();
        unsafe {
            let buffer = MFCreateMemoryBuffer(au.len() as u32)?;
            let mut target = std::ptr::null_mut();
            buffer.Lock(&mut target, None, None)?;
            std::ptr::copy_nonoverlapping(au.as_ptr(), target, au.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(au.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            if self.codec == Codec::Av1 && packet.key {
                sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
            }
            // The decoder only needs increasing times. Pictures are shown on arrival.
            self.clock += STEP;
            sample.SetSampleTime(self.clock)?;
            sample.SetSampleDuration(STEP)?;
            if self.waiting.len() == 64 {
                self.waiting.pop_front();
            }
            self.waiting.push_back((self.clock, packet.done(0, true)));
            let mut latest = None;
            if let Err(error) = self.transform.ProcessInput(0, &sample, 0) {
                if error.code() != MF_E_NOTACCEPTING {
                    return Err(error.into());
                }
                latest = self.drain()?;
                self.transform.ProcessInput(0, &sample, 0)?;
            }
            let picture = self.drain()?.or(latest);
            // Treat a transform that silently accepts frames as a decoder fault.
            // Otherwise a reconnect would keep offering the same broken codec.
            if self.codec == Codec::Av1 && picture.is_none() && self.waiting.len() >= 32 {
                return Err(anyhow!("AV1 decoder returned no pictures"));
            }
            Ok(picture)
        }
    }

    /// Take every finished picture and keep the newest.
    unsafe fn drain(&mut self) -> Result<Option<(Picture, Timing)>> {
        let mut latest = None;
        loop {
            let mut output = [MFT_OUTPUT_DATA_BUFFER::default()];
            let mut status = 0;
            let result = unsafe { self.transform.ProcessOutput(0, &mut output, &mut status) };
            let [output] = output;
            let sample = ManuallyDrop::into_inner(output.pSample);
            drop(ManuallyDrop::into_inner(output.pEvents));
            match result {
                Ok(()) => latest = sample.or(latest),
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // Copy out what the old size produced before the decoder drops it.
                    unsafe { self.pick_output()? };
                    latest = None;
                }
                Err(e) => return Err(e.into()),
            }
        }
        let Some(sample) = latest else {
            return Ok(None);
        };
        let at = unsafe { sample.GetSampleTime() }.unwrap_or(self.clock);
        // Keep the last one, in case the decoder makes up its own times.
        while self.waiting.len() > 1 && self.waiting[0].0 < at {
            self.waiting.pop_front();
        }
        let picture = self.share(&sample)?;
        let mut timing = match self.waiting.front() {
            Some((_, timing)) => *timing,
            None => return Err(anyhow!("The decoder returned an unknown picture")),
        };
        timing.decoded = Instant::now();
        timing.held = ((self.clock - at) / STEP).max(0) as u32;
        self.late = if timing.held > 0 { self.late + 1 } else { 0 };
        self.mark_end |= self.late >= HELD_TOO_LONG;
        Ok(Some((picture, timing)))
    }

    fn share(&mut self, sample: &IMFSample) -> Result<Picture> {
        unsafe {
            let buffer: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
            let mut texture: Option<ID3D11Texture2D> = None;
            buffer.GetResource(&ID3D11Texture2D::IID, (&raw mut texture).cast())?;
            let texture = texture.ok_or_else(|| anyhow!("The decoder returned no texture"))?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            texture.GetDesc(&mut desc);
            let [x, y, w, h] = self.crop.unwrap_or([0, 0, desc.Width, desc.Height]);
            let (x, y) = (x.min(desc.Width - 2), y.min(desc.Height - 2));
            let crop = [x, y, w.min(desc.Width - x), h.min(desc.Height - y)];
            // SAFETY: see `Hardware::new`; both borrows end with this call.
            let shared = self
                .bridge
                .import_slice_rect(
                    &*(&raw const self.context).cast(),
                    &*(&raw const texture).cast(),
                    buffer.GetSubresourceIndex()?,
                    crop,
                )
                .map_err(|error| anyhow!(error))?;
            Ok(Picture::Shared(
                shared
                    .with_color(self.color)
                    .with_full_range(self.full_range),
            ))
        }
    }

    fn flush(&mut self) {
        self.waiting.clear();
        let _ = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
    }
}

fn subtype(codec: Codec) -> windows::core::GUID {
    match codec {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Hevc => MFVideoFormat_HEVC,
        Codec::Av2 => unreachable!("AV2 uses dav2d"),
        Codec::Av1 => MFVideoFormat_AV1,
    }
}

unsafe fn transform(codec: Codec) -> Result<IMFTransform> {
    unsafe {
        if codec == Codec::H264
            && let Ok(found) =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
        {
            return Ok(found);
        }
        let kind = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: subtype(codec),
        };
        let mut list = std::ptr::null_mut();
        let mut count = 0;
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&kind),
            None,
            &mut list,
            &mut count,
        )?;
        let mut found = Err(anyhow!("Windows has no {codec:?} decoder installed"));
        for i in 0..count as usize {
            // Take each entry so its reference is released.
            if let Some(entry) = std::ptr::read(list.add(i))
                && found.is_err()
                && let Ok(transform) = entry.ActivateObject()
            {
                found = Ok(transform);
            }
        }
        CoTaskMemFree(Some(list.cast()));
        found
    }
}

/// A device on the adapter Rune draws with. Another adapter could not share its textures.
unsafe fn device() -> Result<ID3D11Device> {
    unsafe {
        let adapter: Option<IDXGIAdapter> = adapter_luid().and_then(|(high, low)| {
            CreateDXGIFactory1::<IDXGIFactory4>()
                .and_then(|factory| {
                    factory.EnumAdapterByLuid(LUID {
                        LowPart: low,
                        HighPart: high,
                    })
                })
                .ok()
        });
        let mut device = None;
        D3D11CreateDevice(
            adapter.as_ref(),
            if adapter.is_some() {
                D3D_DRIVER_TYPE_UNKNOWN
            } else {
                D3D_DRIVER_TYPE_HARDWARE
            },
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
        device.ok_or_else(|| anyhow!("No graphics device"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn av1_respects_preferences_and_decoder_availability() {
        let codecs = ["AV1".into(), "hevc".into(), "h264".into()];
        assert_eq!(Codec::negotiate(&codecs, None), Codec::Av1);
        assert_eq!(Codec::negotiate(&codecs, Some("hevc")), Codec::Hevc);
        assert_eq!(Codec::negotiate(&codecs, Some("h264")), Codec::H264);
        assert_eq!(Codec::negotiate(&codecs[1..], Some("av1")), Codec::Hevc);
        assert_eq!(Codec::negotiate(&codecs[2..], None), Codec::H264);
    }

    #[test]
    fn only_a_complete_picture_restarts_the_stream() {
        assert!(starts_fresh(Codec::H264, &[0, 0, 0, 1, 0x67, 9, 0, 0, 1, 0x65, 1]));
        assert!(!starts_fresh(Codec::H264, &[0, 0, 0, 1, 0x41, 9]));
        assert!(starts_fresh(Codec::Hevc, &[0, 0, 1, 19 << 1, 1]));
        assert!(!starts_fresh(Codec::Hevc, &[0, 0, 1, 1 << 1, 1]));
    }
}
