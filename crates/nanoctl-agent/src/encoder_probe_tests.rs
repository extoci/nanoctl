use super::*;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::mpsc;

const WAIT: Duration = Duration::from_secs(5);
const DEADLINE: Duration = Duration::from_millis(50);

#[cfg(feature = "svt-av1")]
#[test]
fn software_av1_probe_requires_an_explicit_request_and_no_native_av1() {
    use crate::config::CodecPreference;
    use EncoderPreference::{Auto, Hardware, Software};

    for encoder in [Auto, Software] {
        assert!(should_probe_svt(encoder, CodecPreference::Av1, &[]));
        assert!(should_probe_svt(
            encoder,
            CodecPreference::Av1,
            &[VideoCodec::Hevc]
        ));
        assert!(!should_probe_svt(
            encoder,
            CodecPreference::Av1,
            &[VideoCodec::Av1]
        ));
        for codec in [
            CodecPreference::Auto,
            CodecPreference::Hevc,
            CodecPreference::H264,
        ] {
            assert!(!should_probe_svt(encoder, codec, &[]));
        }
    }
    assert!(!should_probe_svt(Hardware, CodecPreference::Av1, &[]));
}

struct BufferedProbe {
    owner: std::thread::ThreadId,
    calls: Rc<Cell<usize>>,
    empty_frames: usize,
    bytes: Vec<u8>,
    fail: bool,
    keyframe: bool,
}

impl FrameEncoder for BufferedProbe {
    fn force_keyframe(&mut self) {
        assert_eq!(self.owner, std::thread::current().id());
        self.keyframe = true;
    }

    fn set_bitrate(&mut self, _: u32) -> Result<()> {
        Ok(())
    }

    fn encode(&mut self, image: &RgbaFrame<'_>) -> Result<EncodedFrame> {
        assert_eq!(self.owner, std::thread::current().id());
        assert!(self.keyframe);
        assert_eq!(image.dimensions(), (1_280, 720));
        assert!(image.as_raw().iter().all(|pixel| *pixel == 0));
        self.calls.set(self.calls.get() + 1);
        if self.fail {
            bail!("native submission failed");
        }
        Ok(EncodedFrame {
            bytes: if self.calls.get() <= self.empty_frames {
                Vec::new()
            } else {
                self.bytes.clone()
            },
            width: image.width(),
            height: image.height(),
        })
    }
}

impl Drop for BufferedProbe {
    fn drop(&mut self) {
        assert_eq!(self.owner, std::thread::current().id());
    }
}

#[test]
fn warmup_waits_for_valid_output_on_the_native_thread() {
    for (codec, bytes) in [
        (
            VideoCodec::H264,
            vec![0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1],
        ),
        (
            VideoCodec::Hevc,
            vec![
                0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 1, 0, 0, 1, 0x44, 1, 0, 0, 1, 0x26, 1,
            ],
        ),
        (
            VideoCodec::Av1,
            vec![0x12, 0x00, 0x0a, 0x02, 0xaa, 0xbb, 0x32, 0x02, 0x10, 0x00],
        ),
    ] {
        for (empty_frames, valid, fail, expected, submissions) in [
            (2, true, false, true, 3),
            (
                usize::MAX,
                true,
                false,
                false,
                ENCODER_PROBE_MAX_SUBMISSIONS,
            ),
            (1, false, false, false, 2),
            (0, true, true, false, 1),
        ] {
            let calls = Rc::new(Cell::new(0));
            let mut encoder = BufferedProbe {
                owner: std::thread::current().id(),
                calls: calls.clone(),
                empty_frames,
                bytes: if valid { bytes.clone() } else { vec![0xff] },
                fail,
                keyframe: false,
            };
            assert_eq!(warm_encoder_probe(&mut encoder, codec).is_ok(), expected);
            assert_eq!(calls.get(), submissions);
        }
    }
}

#[test]
fn advanced_probe_uses_the_native_factory_and_validates_before_drop() {
    static BACKEND: HardwareBackend = HardwareBackend {
        id: "test-warmup-owner",
        name: "Warmup owner",
        codecs: &[VideoCodec::Hevc],
        open: |settings, dimensions| {
            assert_eq!(dimensions, (1_280, 720));
            assert_eq!(settings.codec, VideoCodec::Hevc);
            Ok(Box::new(BufferedProbe {
                owner: std::thread::current().id(),
                calls: Rc::new(Cell::new(0)),
                empty_frames: 2,
                bytes: vec![
                    0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 1, 0, 0, 1, 0x44, 1, 0, 0, 1, 0x26, 1,
                ],
                fail: false,
                keyframe: false,
            }))
        },
    };
    let settings = EncoderSettings {
        codec: VideoCodec::Hevc,
        h264_high: false,
        h264_cabac: false,
        full_color: false,
        bitrate_kbps: 1_000,
        max_fps: 30,
        latency_mode: LatencyMode::Balanced,
    };
    assert_eq!(
        probe_native_encoder(&BACKEND, settings).unwrap(),
        (BACKEND.id, BACKEND.name)
    );
    static INVALID: HardwareBackend = HardwareBackend {
        id: "test-invalid-warmup",
        name: "Invalid warmup",
        codecs: &[VideoCodec::Hevc],
        open: |_, _| {
            Ok(Box::new(BufferedProbe {
                owner: std::thread::current().id(),
                calls: Rc::new(Cell::new(0)),
                empty_frames: 0,
                bytes: vec![0xff],
                fail: false,
                keyframe: false,
            }))
        },
    };
    assert!(probe_native_encoder(&INVALID, settings).is_err());
}

struct StalledWarmup {
    owner: std::thread::ThreadId,
    _local: Rc<()>,
    events: mpsc::Sender<&'static str>,
    encode_release: Option<mpsc::Receiver<()>>,
    drop_release: Option<mpsc::Receiver<()>>,
}

impl FrameEncoder for StalledWarmup {
    fn force_keyframe(&mut self) {}
    fn set_bitrate(&mut self, _: u32) -> Result<()> {
        Ok(())
    }
    fn encode(&mut self, image: &RgbaFrame<'_>) -> Result<EncodedFrame> {
        assert_eq!(self.owner, std::thread::current().id());
        self.events.send("encode").unwrap();
        if let Some(release) = self.encode_release.take() {
            release.recv_timeout(WAIT).unwrap();
        }
        Ok(EncodedFrame {
            bytes: vec![0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 1],
            width: image.width(),
            height: image.height(),
        })
    }
}

impl Drop for StalledWarmup {
    fn drop(&mut self) {
        assert_eq!(self.owner, std::thread::current().id());
        self.events.send("drop").unwrap();
        if let Some(release) = self.drop_release.take() {
            release.recv_timeout(WAIT).unwrap();
        }
    }
}

#[test]
fn warmup_timeout_retains_admission_through_encode_and_drop() {
    use native_encoder_owner::{Admission, probe_with};
    for stall_encode in [true, false] {
        let (changed, invalidations) = mpsc::channel();
        let admission = Admission::new(move || {
            changed.send(()).unwrap();
        });
        let (events, rx) = mpsc::channel();
        let (encode_release, encode_stalled) = mpsc::channel();
        let (drop_release, drop_stalled) = mpsc::channel();
        let result = probe_with(admission.clone(), "warmup", DEADLINE, move || {
            let mut encoder = StalledWarmup {
                owner: std::thread::current().id(),
                _local: Rc::new(()),
                events,
                encode_release: stall_encode.then_some(encode_stalled),
                drop_release: Some(drop_stalled),
            };
            warm_encoder_probe(&mut encoder, VideoCodec::H264)?;
            drop(encoder);
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(rx.recv_timeout(WAIT).unwrap(), "encode");
        invalidations.recv_timeout(WAIT).unwrap();
        assert!(
            probe_with::<()>(admission.clone(), "warmup", WAIT, || {
                panic!("a second owner entered during warmup")
            })
            .is_err()
        );
        assert_eq!(
            probe_with(admission.clone(), "other-api", WAIT, || Ok(42)).unwrap(),
            42
        );
        if stall_encode {
            encode_release.send(()).unwrap();
        }
        assert_eq!(rx.recv_timeout(WAIT).unwrap(), "drop");
        assert!(
            probe_with::<()>(admission.clone(), "warmup", WAIT, || {
                panic!("a second owner entered during drop")
            })
            .is_err()
        );
        drop_release.send(()).unwrap();
        // The sender is owned by the native object. Disconnection follows drop.
        assert!(rx.recv_timeout(WAIT).is_err());
        invalidations.recv_timeout(WAIT).unwrap();
        assert!(probe_with(admission, "warmup", WAIT, || Ok(())).is_ok());
    }
}
