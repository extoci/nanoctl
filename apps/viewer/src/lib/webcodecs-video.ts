/**
 * Low-latency video decode path: snoops RTP payloads from the WebRTC encoded
 * transform stream, depacketizes H.264, decodes with WebCodecs and draws to a
 * canvas. This bypasses the <video> element's jitter buffer / render queue
 * (~20-35ms floor in Chrome) at the cost of doing depacketization ourselves.
 *
 * The track still flows through to the normal media pipeline (frames are
 * re-enqueued downstream), so stats and the <video> fallback keep working.
 */

import { readV4IceStats, V4_VIDEO_REORDER_CAPACITY, V4VideoReceiver } from "@nanoctl/client-core";
import { v4DebugVideo, V4VideoMetrics } from "./v4-video-metrics";

export interface WebCodecsVideoHandle {
  canvas: HTMLCanvasElement;
  drop(): void;
  stats(): { decoded: number; dropped: number; bytes: number };
  /** Rolling data-channel loss fraction since the previous call, when the
   * handle tracks sequence numbers (data-channel video). */
  takeLinkLoss?(): number | undefined;
}

interface EncodedVideoFrameLike {
  type: string;
  timestamp: number;
  data: ArrayBuffer;
  getMetadata(): { rtpTimestamp?: number; synchronizationSource?: number };
}

interface EncodedStreams {
  readable: ReadableStream<EncodedVideoFrameLike>;
  writable: WritableStream<EncodedVideoFrameLike>;
}

export function supportsWebCodecsVideo(receiver: RTCRtpReceiver): boolean {
  return (
    typeof VideoDecoder === "function" &&
    typeof (receiver as RTCRtpReceiver & { createEncodedStreams?: unknown })
      .createEncodedStreams === "function"
  );
}

/**
 * Chrome only allows createEncodedStreams before the receiver has seen any
 * traffic, so this must be called on the recvonly transceiver's receiver
 * right after addTransceiver — before negotiation, not in ontrack.
 */
export function createVideoEncodedStreams(receiver: RTCRtpReceiver): EncodedStreams | null {
  try {
    return (
      (
        receiver as RTCRtpReceiver & { createEncodedStreams?: () => EncodedStreams }
      ).createEncodedStreams?.() ?? null
    );
  } catch {
    return null;
  }
}

export type DirectVideoCodec = "h264" | "hevc" | "av1";

/**
 * True when an Annex-B access unit starts a random-access picture. Every
 * slice of a picture shares its keyframe-ness and parameter sets precede the
 * first slice, so the scan stops at the first VCL NAL instead of walking the
 * whole (often tens of KB) slice payload of every delta frame.
 */
export function containsIdr(annexB: Uint8Array, codec: DirectVideoCodec = "h264"): boolean {
  if (codec === "av1") return av1IsRandomAccess(annexB);
  if (codec === "h264") return inspectH264AnnexB(annexB, false).key;
  for (let i = 0; i + 4 < annexB.length; i++) {
    if (annexB[i] === 0 && annexB[i + 1] === 0 && annexB[i + 2] === 1) {
      const type = (annexB[i + 3]! >> 1) & 0x3f;
      // BLA/IDR/CRA pictures and the VPS/SPS/PPS that precede them.
      if ((type >= 16 && type <= 21) || (type >= 32 && type <= 34)) return true;
      if (type <= 18) return false;
      i += 3;
    }
  }
  return false;
}

function stripEmulationPrevention(bytes: Uint8Array): Uint8Array {
  const out = new Uint8Array(bytes.length);
  let n = 0;
  for (let i = 0; i < bytes.length; i++) {
    if (i + 2 < bytes.length && bytes[i] === 0 && bytes[i + 1] === 0 && bytes[i + 2] === 3) {
      out[n++] = 0;
      out[n++] = 0;
      i += 2;
    } else {
      out[n++] = bytes[i]!;
    }
  }
  return out.subarray(0, n);
}

export interface H264Nal {
  type: number;
  data: Uint8Array;
}

function findH264StartCode(
  bitstream: Uint8Array,
  from: number,
): { start: number; length: number; header: number } | null {
  // TypedArray indexOf is a native memchr-style scan in every modern JS engine.
  // Checking the two zero bytes only when a one is found avoids a per-byte
  // three-byte comparator over large slice NALs.
  let scan = Math.max(from, 2);
  // Leading parameter sets are only a few bytes apart; a scalar prefix scan is
  // cheaper than repeated native indexOf calls there. Large slices then use the
  // native memchr-style scan below.
  const scalarEnd = Math.min(bitstream.length, 64);
  while (scan < scalarEnd) {
    if (bitstream[scan] === 1 && bitstream[scan - 1] === 0 && bitstream[scan - 2] === 0) {
      const long = scan >= 3 && bitstream[scan - 3] === 0;
      const start = scan - (long ? 3 : 2);
      return { start, length: long ? 4 : 3, header: scan + 1 };
    }
    scan += 1;
  }
  while (scan < bitstream.length) {
    const one = bitstream.indexOf(1, scan);
    if (one < 0) return null;
    if (bitstream[one - 1] === 0 && bitstream[one - 2] === 0) {
      const long = one >= 3 && bitstream[one - 3] === 0;
      const start = one - (long ? 3 : 2);
      return { start, length: long ? 4 : 3, header: one + 1 };
    }
    scan = one + 1;
  }
  return null;
}

/** Splits an H.264 Annex-B access unit into its NAL units (3- or 4-byte start codes). */
export function parseH264AnnexB(bitstream: Uint8Array): H264Nal[] {
  const nals: H264Nal[] = [];
  let nalStart = -1;
  let nalType = 0;
  let scan = 0;
  for (;;) {
    const startCode = findH264StartCode(bitstream, scan);
    if (!startCode) break;
    if (nalStart >= 0 && startCode.start > nalStart) {
      nals.push({ type: nalType, data: bitstream.subarray(nalStart, startCode.start) });
    }
    nalStart = startCode.header;
    nalType = (bitstream[nalStart] ?? 0) & 0x1f;
    scan = startCode.header + 1;
  }
  if (nalStart >= 0 && bitstream.length > nalStart) {
    nals.push({ type: nalType, data: bitstream.subarray(nalStart) });
  }
  return nals;
}

function inspectH264AnnexB(
  bitstream: Uint8Array,
  includeCodec = true,
): { key: boolean; codec: string } {
  let key = false;
  let codec = "avc1.640028";
  const hex = (byte: number) => byte.toString(16).padStart(2, "0");
  let scan = 0;
  for (;;) {
    const startCode = findH264StartCode(bitstream, scan);
    if (!startCode) break;
    const header = startCode.header;
    if (header + 1 >= bitstream.length) break;
    const type = bitstream[header]! & 0x1f;
    if (type === 7) {
      key = true;
      if (includeCodec && header + 3 < bitstream.length) {
        codec = `avc1.${hex(bitstream[header + 1]!)}${hex(bitstream[header + 2]!)}${hex(bitstream[header + 3]!)}`;
      }
    } else if (type === 5) {
      return { key: true, codec };
    } else if (type >= 1 && type <= 4) {
      return { key, codec };
    }
    scan = header + 1;
  }
  return { key, codec };
}

/** Builds the avcC decoder configuration record WebKit requires for H.264. */
export function buildAvcCDescription(sps: Uint8Array, pps: Uint8Array): Uint8Array {
  const out = new Uint8Array(11 + sps.length + pps.length);
  out[0] = 1;
  out[1] = sps[1] ?? 0;
  out[2] = sps[2] ?? 0;
  out[3] = sps[3] ?? 0;
  out[4] = 0xff; // 6 reserved bits + lengthSizeMinusOne = 3 (4-byte lengths)
  out[5] = 0xe1; // 3 reserved bits + one SPS
  out[6] = sps.length >> 8;
  out[7] = sps.length & 0xff;
  out.set(sps, 8);
  let offset = 8 + sps.length;
  out[offset] = 1; // one PPS
  out[offset + 1] = pps.length >> 8;
  out[offset + 2] = pps.length & 0xff;
  out.set(pps, offset + 3);
  return out;
}

/** Repacks NAL units as a length-prefixed AVCC sample, dropping parameter sets. */
export function buildAvccPayload(nals: H264Nal[]): Uint8Array {
  let total = 0;
  for (const nal of nals) {
    if (nal.type !== 7 && nal.type !== 8) total += 4 + nal.data.length;
  }
  const out = new Uint8Array(total);
  let offset = 0;
  for (const nal of nals) {
    if (nal.type === 7 || nal.type === 8) continue;
    const length = nal.data.length;
    out[offset] = length >>> 24;
    out[offset + 1] = (length >>> 16) & 0xff;
    out[offset + 2] = (length >>> 8) & 0xff;
    out[offset + 3] = length & 0xff;
    out.set(nal.data, offset + 4);
    offset += 4 + length;
  }
  return out;
}

class BitReader {
  private bit = 0;

  constructor(private readonly bytes: Uint8Array) {}

  read(width: number): number | null {
    let value = 0;
    for (let i = 0; i < width; i++) {
      const byte = this.bytes[this.bit >> 3];
      if (byte === undefined) return null;
      value = (value << 1) | ((byte >> (7 - (this.bit & 7))) & 1);
      this.bit += 1;
    }
    return value >>> 0;
  }

  skip(width: number): boolean {
    if (this.bit + width > this.bytes.length * 8) return false;
    this.bit += width;
    return true;
  }

  readUvlc(): number | null {
    let leadingZeros = 0;
    while (leadingZeros < 32) {
      const bit = this.read(1);
      if (bit === null) return null;
      if (bit !== 0) break;
      leadingZeros += 1;
    }
    if (leadingZeros === 32) return null;
    const suffix = leadingZeros === 0 ? 0 : this.read(leadingZeros);
    if (suffix === null) return null;
    return (1 << leadingZeros) - 1 + suffix;
  }
}

/**
 * Derives the fully-qualified HEVC codec string from the profile_tier_level
 * at the start of an SPS NAL. HEVC's Annex-B wire format carries that SPS
 * in-band, so no out-of-band HEVCDecoderConfigurationRecord is needed.
 */
export function hevcCodecOf(annexB: Uint8Array): string {
  const fallback = "hev1.1.6.L153.B0";
  for (let i = 0; i + 5 < annexB.length; i++) {
    if (!(annexB[i] === 0 && annexB[i + 1] === 0 && annexB[i + 2] === 1)) continue;
    const header = i + 3;
    if (((annexB[header]! >> 1) & 0x3f) !== 33) {
      i += 3;
      continue;
    }
    let end = annexB.length;
    for (let j = header + 2; j + 2 < annexB.length; j++) {
      if (annexB[j] === 0 && annexB[j + 1] === 0 && annexB[j + 2] === 1) {
        end = j;
        break;
      }
    }
    const rbsp = stripEmulationPrevention(annexB.subarray(header + 2, end));
    const bits = new BitReader(rbsp);
    if (!bits.skip(8)) return fallback; // vps id, max sub layers, temporal nesting
    const profileSpace = bits.read(2);
    const tier = bits.read(1);
    const profileIdc = bits.read(5);
    const rawCompat = bits.read(32);
    if (profileSpace === null || tier === null || profileIdc === null || rawCompat === null) {
      return fallback;
    }
    let compat = 0;
    for (let flag = 0; flag < 32; flag++) {
      if ((rawCompat & (1 << (31 - flag))) !== 0) compat |= 1 << flag;
    }
    compat >>>= 0;
    const constraint: number[] = [];
    for (let byte = 0; byte < 6; byte++) {
      const value = bits.read(8);
      if (value === null) return fallback;
      constraint.push(value);
    }
    const level = bits.read(8);
    if (level === null) return fallback;
    let lastConstraint = constraint.length - 1;
    while (lastConstraint > 0 && constraint[lastConstraint] === 0) lastConstraint -= 1;
    const constraintText = constraint
      .slice(0, lastConstraint + 1)
      .map((value) => value.toString(16).padStart(2, "0").toUpperCase())
      .join(".");
    const space = profileSpace === 0 ? "" : String.fromCharCode(64 + profileSpace);
    return `hev1.${space}${profileIdc}.${compat.toString(16).toUpperCase()}.${
      tier === 0 ? "L" : "H"
    }${level}.${constraintText}`;
  }
  return fallback;
}

interface Av1Obu {
  type: number;
  payload: Uint8Array;
}

/** Iterates low-overhead AV1 OBUs, the same temporal-unit format WebCodecs consumes. */
function av1Obus(data: Uint8Array): Av1Obu[] {
  const out: Av1Obu[] = [];
  let offset = 0;
  while (offset < data.length) {
    const header = data[offset++]!;
    if ((header & 0x80) !== 0 || (header & 0x02) === 0) break;
    const type = (header >> 3) & 0x0f;
    if ((header & 0x04) !== 0) offset += 1;
    let size = 0;
    let shift = 0;
    for (;;) {
      const byte = data[offset++];
      if (byte === undefined) return out;
      size += (byte & 0x7f) * 2 ** shift;
      if ((byte & 0x80) === 0) break;
      shift += 7;
      if (shift > 28) return out;
    }
    const end = offset + size;
    if (end > data.length) break;
    out.push({ type, payload: data.subarray(offset, end) });
    offset = end;
  }
  return out;
}

function av1IsRandomAccess(data: Uint8Array): boolean {
  let sequence = false;
  let key = false;
  let frames = 0;
  for (const obu of av1Obus(data)) {
    if (obu.type === 1) sequence = true;
    if (obu.type === 3 || obu.type === 6) {
      frames += 1;
      // show_existing_frame = 0 followed by frame_type = KEY_FRAME (0),
      // matching the agent's keyframe classifier.
      if ((obu.payload[0]! & 0xe0) === 0) key = true;
    }
  }
  return sequence && key && frames > 0;
}

/**
 * Derives the AV1 codec string from the first operating point in the sequence
 * header. nanoctl currently only negotiates Main 4:2:0 8-bit AV1, so the
 * bit-depth suffix is fixed to 08 rather than parsing the full color config.
 */
export function av1CodecOf(data: Uint8Array): string {
  const fallback = "av01.0.08M.08";
  const sequence = av1Obus(data).find((obu) => obu.type === 1);
  if (!sequence) return fallback;
  const bits = new BitReader(sequence.payload);
  const profile = bits.read(3);
  if (profile === null || !bits.skip(2)) return fallback;
  let level: number | null;
  let tier = 0;
  const reduced = (sequence.payload[0]! & 0x08) !== 0;
  if (reduced) {
    level = bits.read(5);
  } else {
    const timingInfoPresent = bits.read(1);
    if (timingInfoPresent === null) return fallback;
    let decoderModelInfoPresent = 0;
    if (timingInfoPresent !== 0) {
      if (!bits.skip(64)) return fallback;
      const equalPictureInterval = bits.read(1);
      if (equalPictureInterval === null) return fallback;
      if (equalPictureInterval !== 0 && bits.readUvlc() === null) return fallback;
      const present = bits.read(1);
      if (present === null) return fallback;
      decoderModelInfoPresent = present;
      if (decoderModelInfoPresent !== 0 && !bits.skip(5 + 32 + 5 + 5)) return fallback;
    }
    if (!bits.skip(1)) return fallback; // initial_display_delay_present
    if (!bits.skip(5 + 12)) return fallback; // op count + first operating point idc
    level = bits.read(5);
    if (level !== null && level > 7) {
      const value = bits.read(1);
      if (value === null) return fallback;
      tier = value;
    }
  }
  if (profile === null || profile > 2 || level === null || level > 31) return fallback;
  return `av01.${profile}.${String(level).padStart(2, "0")}${tier === 0 ? "M" : "H"}.08`;
}

interface VideoSink {
  canvas: HTMLCanvasElement;
  feed(data: Uint8Array, isKey: boolean, timestampUs: number): boolean;
  teardown(notify?: boolean): void;
  stats(): { decoded: number; dropped: number; bytes: number };
}

interface VideoTrackGeneratorLike {
  track: MediaStreamTrack;
  writable: WritableStream<VideoFrame>;
}

interface VideoSinkHooks {
  decodeQueueLimit?: number;
  /** First decoded frame reached the screen: the session is visibly live. */
  onFirstFrame?: () => void;
  onDecodedFrame?: (width: number, height: number, decodeMs: number | undefined) => void;
  /** Decoder failed beyond recovery; the caller should abandon this path. */
  onFatal?: () => void;
}

function createVideoSink(
  video: HTMLVideoElement,
  onTeardown?: () => void,
  joinAt?: number,
  videoCodec: DirectVideoCodec = "h264",
  hooks?: VideoSinkHooks,
): VideoSink {
  const decodeQueueLimit = hooks?.decodeQueueLimit ?? 2;
  // Prefer VideoTrackGenerator: it presents decoded frames through the same
  // composited video layer as a media stream track, avoiding both the jitter
  // buffer and the costly software canvas composite. Fall back to a 2D canvas
  // where the generator does not exist (e.g. Firefox).
  const g = globalThis as {
    MediaStreamTrackGenerator?: new (init: { kind: string }) => VideoTrackGeneratorLike;
    VideoTrackGenerator?: new () => VideoTrackGeneratorLike;
  };
  let generator: VideoTrackGeneratorLike | null = null;
  try {
    generator = g.MediaStreamTrackGenerator
      ? new g.MediaStreamTrackGenerator({ kind: "video" })
      : g.VideoTrackGenerator
        ? new g.VideoTrackGenerator()
        : null;
  } catch {
    generator = null;
  }
  const writer = generator?.writable.getWriter() ?? null;
  let generatorStream: MediaStream | null = null;
  if (generator) {
    // Older builds expose `.track`; current Chrome makes the generator itself
    // a MediaStreamTrack subclass.
    const track = generator.track ?? (generator as unknown as MediaStreamTrack);
    generatorStream = new MediaStream([track]);
    video.srcObject = generatorStream;
    void video.play().catch(() => {});
  }
  let canvas: HTMLCanvasElement | null = null;
  let ctx: CanvasRenderingContext2D | null = null;
  if (!generator) {
    canvas = document.createElement("canvas");
    canvas.className = "webcodecs-video";
    canvas.setAttribute("aria-hidden", "true");
    video.insertAdjacentElement("afterend", canvas);
    ctx = canvas.getContext("2d", { alpha: false });
  }

  let closed = false;
  let decoder: VideoDecoder | null = null;
  let decoded = 0;
  let dropped = 0;
  let receivedBytes = 0;
  let decoderErrors = 0;
  let firstFrameFired = false;
  const fireFirstFrame = () => {
    if (firstFrameFired) return;
    firstFrameFired = true;
    hooks?.onFirstFrame?.();
  };
  // A decoder error is not necessarily fatal: throw the instance away and
  // rebuild it on the next keyframe. Only repeated failure abandons the
  // WebCodecs path so the session can fall back to the RTP leg.
  const decoderFault = (error: unknown) => {
    console.warn("webcodecs video decoder error", error);
    if (closed) return;
    decoderErrors += 1;
    try {
      decoder?.close();
    } catch {}
    decoder = null;
    decoderConfigured = false;
    resyncing = true;
    if (decoderErrors >= 3) {
      teardown(true);
      hooks?.onFatal?.();
    }
  };
  // Decode latency probe: chunk timestampUs -> performance.now() at decode().
  const decodeSubmit = new Map<number, number>();
  // Present latency probe: decoder-output times keyed by frame timestamp.
  // rVFC mediaTime is seconds; its timeline base and fractional precision
  // vary, so match the nearest decoded-frame timestamp within 5ms instead
  // of an exact key.
  const decodeOutput = new Map<number, number>();
  const armPresentProbe = () => {
    if (
      typeof (video as { requestVideoFrameCallback?: unknown }).requestVideoFrameCallback !==
      "function"
    ) {
      return;
    }
    const onFrame = (now: number, meta: { mediaTime?: number }) => {
      const dbg = ((window as unknown as { __dcv?: Record<string, unknown> }).__dcv ??= {});
      if (meta.mediaTime !== undefined && decodeOutput.size > 0) {
        const stampUs = Math.round(meta.mediaTime * 1e6);
        let bestKey = 0;
        let bestDiff = Number.POSITIVE_INFINITY;
        for (const key of decodeOutput.keys()) {
          const diff = Math.abs(key - stampUs);
          if (diff < bestDiff) {
            bestDiff = diff;
            bestKey = key;
          }
        }
        if (bestDiff <= 5000) {
          const out = decodeOutput.get(bestKey)!;
          decodeOutput.delete(bestKey);
          const ms = now - out;
          dbg.presentSum = ((dbg.presentSum as number) ?? 0) + ms;
          dbg.presentN = ((dbg.presentN as number) ?? 0) + 1;
          dbg.presentMax = Math.max((dbg.presentMax as number) ?? 0, ms);
        }
      }
      if (!closed) {
        (
          video as HTMLVideoElement & {
            requestVideoFrameCallback: (cb: typeof onFrame) => void;
          }
        ).requestVideoFrameCallback(onFrame);
      }
    };
    (
      video as HTMLVideoElement & {
        requestVideoFrameCallback: (cb: typeof onFrame) => void;
      }
    ).requestVideoFrameCallback(onFrame);
  };
  armPresentProbe();

  // Derive the codec string from parameter sets in an access unit.
  const codecOf = (bitstream: Uint8Array): string => {
    if (videoCodec === "av1") return av1CodecOf(bitstream);
    if (videoCodec === "hevc") return hevcCodecOf(bitstream);
    let codec = "avc1.640028";
    for (let i = 0; i + 7 < bitstream.length; i++) {
      if (bitstream[i] === 0 && bitstream[i + 1] === 0 && bitstream[i + 2] === 1) {
        const nal = bitstream[i + 3]!;
        if ((nal & 0x1f) === 7 && i + 7 < bitstream.length) {
          const hex = (b: number) => b.toString(16).padStart(2, "0");
          codec = `avc1.${hex(bitstream[i + 4]!)}${hex(bitstream[i + 5]!)}${hex(bitstream[i + 6]!)}`;
          break;
        }
      }
    }
    return codec;
  };

  const decoderConfig = (codec: string, description?: Uint8Array | null) => {
    const config = {
      codec,
      optimizeForLatency: true,
      latencyMode: "realtime",
    } as VideoDecoderConfig & { latencyMode: "realtime" };
    // WebKit's H.264 decoder only accepts length-prefixed samples with the
    // parameter sets carried in the configuration record. Chromium also
    // accepts Annex-B, which lets its hot path skip the AVCC repack copy.
    if (description) config.description = description;
    return config;
  };

  let configuredCodec: string | undefined;
  // WebKit requires AVCC samples plus an avcC description. Chromium accepts
  // Annex-B directly, and using it there avoids a full per-frame repack copy.
  const h264UsesAvcc =
    typeof navigator !== "undefined" && navigator.vendor?.includes("Apple") === true;

  const ensureDecoder = (annexB: Uint8Array, knownCodec?: string) => {
    if (decoder || typeof VideoDecoder !== "function") return;
    const codec = knownCodec ?? codecOf(annexB);
    const next = new VideoDecoder({
      output: (frame) => {
        const dbg = (window as unknown as { __dcv?: Record<string, unknown> }).__dcv;
        if (dbg && joinAt !== undefined && dbg.firstDecodeMs === undefined) {
          dbg.firstDecodeMs = performance.now() - joinAt;
        }
        const submit = decodeSubmit.get(frame.timestamp);
        const elapsed = submit === undefined ? undefined : performance.now() - submit;
        hooks?.onDecodedFrame?.(frame.displayWidth, frame.displayHeight, elapsed);
        if (elapsed !== undefined) {
          decodeSubmit.delete(frame.timestamp);
          const ms = elapsed;
          if (dbg) {
            dbg.decodeSum = ((dbg.decodeSum as number) ?? 0) + ms;
            dbg.decodeN = ((dbg.decodeN as number) ?? 0) + 1;
            dbg.decodeMax = Math.max((dbg.decodeMax as number) ?? 0, ms);
          }
        }
        if (decodeSubmit.size > 64) decodeSubmit.clear();
        decodeOutput.set(frame.timestamp, performance.now());
        if (decodeOutput.size > 256) {
          decodeOutput.delete(decodeOutput.keys().next().value!);
        }
        fireFirstFrame();
        if (writer) {
          decoded += 1;
          // Close once the generator has consumed the frame.
          void writer
            .write(frame)
            .then(() => frame.close())
            .catch(() => frame.close());
          return;
        }
        try {
          if (ctx && canvas) {
            if (canvas.width !== frame.displayWidth || canvas.height !== frame.displayHeight) {
              canvas.width = frame.displayWidth;
              canvas.height = frame.displayHeight;
            }
            ctx.drawImage(frame, 0, 0, canvas.width, canvas.height);
            decoded += 1;
          }
        } finally {
          frame.close();
        }
      },
      error: decoderFault,
    });
    try {
      next.configure(decoderConfig(codec, h264UsesAvcc ? avcDescription : null));
      decoder = next;
      configuredCodec = codec;
      descriptionDirty = false;
    } catch (error) {
      console.warn("webcodecs video configure failed", error);
      decoderFault(error);
    }
  };

  // Receiver-side encoded-transform frames are already depacketized AUs;
  // Chrome delivers H.264 in Annex-B. Keep an AVCC/packetized fallback just in
  // case the framing differs.
  let decoderConfigured = false;
  let resyncing = false;
  // Active avcC record built from in-band SPS/PPS. Once present, chunks are
  // fed length-prefixed and the record rides in the decoder configuration.
  let avcDescription: Uint8Array | null = null;
  let descriptionDirty = false;

  const toAnnexB = (data: Uint8Array): Uint8Array => {
    if (
      data.length >= 4 &&
      ((data[0] === 0 && data[1] === 0 && data[2] === 1) ||
        (data[0] === 0 && data[1] === 0 && data[2] === 0 && data[3] === 1))
    ) {
      return data;
    }
    // Try length-prefixed (AVCC) NAL units -> Annex-B. Size and validate in
    // one header-only pass, then bulk-copy NAL payloads into one exact output.
    let total = 0;
    let offset = 0;
    let ok = true;
    while (offset + 4 <= data.length) {
      const len =
        (data[offset]! << 24) |
        (data[offset + 1]! << 16) |
        (data[offset + 2]! << 8) |
        data[offset + 3]!;
      offset += 4;
      if (len <= 0 || offset + len > data.length) {
        ok = false;
        break;
      }
      total += 4 + len;
      offset += len;
    }
    if (!ok || offset !== data.length) {
      // Unknown framing: wrap the whole payload as a single NAL.
      const single = new Uint8Array(data.length + 4);
      single.set([0, 0, 0, 1], 0);
      single.set(data, 4);
      return single;
    }
    const out = new Uint8Array(total);
    let input = 0;
    let output = 0;
    while (input + 4 <= data.length) {
      const len =
        (data[input]! << 24) |
        (data[input + 1]! << 16) |
        (data[input + 2]! << 8) |
        data[input + 3]!;
      input += 4;
      out.set([0, 0, 0, 1], output);
      out.set(data.subarray(input, input + len), output + 4);
      input += len;
      output += 4 + len;
    }
    return out;
  };

  const feed = (data: Uint8Array, isKey: boolean, timestampUs: number): boolean => {
    if (closed) return false;
    receivedBytes += data.byteLength;
    // Scan the Annex-B form for random-access pictures and parameter sets;
    // the payload actually fed may be repacked as AVCC below.
    const scanned = videoCodec === "av1" ? data : toAnnexB(data);
    const h264Info = videoCodec === "h264" ? inspectH264AnnexB(scanned) : null;
    let avcc: Uint8Array | null = null;
    if (videoCodec === "h264" && h264UsesAvcc) {
      const nals = parseH264AnnexB(scanned);
      if (nals.length > 0) {
        const sps = nals.find((nal) => nal.type === 7)?.data;
        const pps = nals.find((nal) => nal.type === 8)?.data;
        if (sps && pps && sps.length >= 4) {
          const discovered = buildAvcCDescription(sps, pps);
          const current = avcDescription;
          const unchanged =
            current !== null &&
            discovered.length === current.length &&
            discovered.every((byte, index) => byte === current[index]);
          if (!unchanged) {
            avcDescription = discovered;
            descriptionDirty = true;
          }
        }
        if (avcDescription) avcc = buildAvccPayload(nals);
      } else if (avcDescription) {
        // Unparseable frame while AVCC decoding is configured: feeding it
        // would corrupt the decoder's input format.
        dropped += 1;
        return false;
      }
    }
    const bitstream = avcc ?? scanned;
    const scannedKey = h264Info?.key ?? containsIdr(scanned, videoCodec);
    if (!decoderConfigured) {
      if (!isKey && !scannedKey) {
        dropped += 1;
        return false;
      }
      ensureDecoder(scanned, h264Info?.codec);
      if (!decoder) return false;
      decoderConfigured = true;
    }
    if (!decoder) return false;
    const key = isKey || scannedKey;
    if (resyncing && !key) {
      dropped += 1;
      return false;
    }
    // Adaptive encoders may switch profiles between random-access pictures.
    // Bitstreams carry the new sequence parameters in-band; re-configure the
    // decoder so the codec string tracks them. A recovery keyframe also resets
    // the decoder: its queue may still contain deltas whose reference chain
    // was deliberately abandoned.
    if (key) {
      const codec = h264Info?.codec ?? codecOf(scanned);
      if (resyncing || codec !== configuredCodec || descriptionDirty) {
        try {
          decoder.reset();
          decoder.configure(decoderConfig(codec, h264UsesAvcc ? avcDescription : null));
          configuredCodec = codec;
          descriptionDirty = false;
          resyncing = false;
        } catch {
          decoderConfigured = false;
          return false;
        }
      }
    }
    if (decoder.decodeQueueSize >= decodeQueueLimit && !key) {
      // Never decode deltas after a local drop: their reference chain is broken
      // and decoding them produces persistent smearing. Drop forward to the
      // next keyframe instead; the data-channel caller requests one.
      dropped += 1;
      resyncing = true;
      return false;
    }
    try {
      decodeSubmit.set(timestampUs, performance.now());
      decoder.decode(
        new EncodedVideoChunk({
          type: key ? "key" : "delta",
          timestamp: timestampUs,
          data: bitstream,
        }),
      );
      return true;
    } catch {
      decoderConfigured = false;
      resyncing = true;
      return false;
    }
  };

  const teardown = (notify = false) => {
    if (closed) return;
    closed = true;
    try {
      decoder?.close();
    } catch {}
    if (generator) {
      void writer?.close().catch(() => {});
      (generator.track ?? (generator as unknown as MediaStreamTrack)).stop();
      if (generatorStream && video.srcObject === generatorStream) {
        video.srcObject = null;
      }
    }
    canvas?.remove();
    if (notify) onTeardown?.();
  };

  return {
    canvas: canvas ?? video.ownerDocument.createElement("canvas"),
    feed,
    teardown,
    stats: () => ({ decoded, dropped, bytes: receivedBytes }),
  };
}

export function attachWebCodecsVideo(
  streams: EncodedStreams,
  video: HTMLVideoElement,
  onTeardown?: () => void,
  onFirstFrame?: () => void,
): WebCodecsVideoHandle {
  const sink = createVideoSink(video, onTeardown, performance.now(), "h264", { onFirstFrame });
  const wrappedTransform = new TransformStream<EncodedVideoFrameLike, EncodedVideoFrameLike>({
    transform: (frame, controller) => {
      try {
        const rtpTimestamp = frame.getMetadata().rtpTimestamp ?? 0;
        const data = new Uint8Array(frame.data);
        const isKey = frame.type === "key" || containsIdr(data);
        sink.feed(data, isKey, Math.round(rtpTimestamp * (1e6 / 90_000)));
      } catch {
        // Tap must never break the normal pipeline.
      }
      controller.enqueue(frame);
    },
  });
  streams.readable
    .pipeThrough(wrappedTransform)
    .pipeTo(streams.writable)
    .catch(() => sink.teardown(true));
  return { canvas: sink.canvas, drop: () => sink.teardown(false), stats: sink.stats };
}

/**
 * Direct video delivery over the nanoctl.video.v1 unordered bounded-retransmit data channel:
 * each message is one compressed access unit — no jitter buffer at all.
 */
export function attachDataChannelVideo(
  channel: RTCDataChannel,
  idrChannel: RTCDataChannel | null,
  video: HTMLVideoElement,
  onTeardown?: () => void,
  videoCodec: DirectVideoCodec = "h264",
  onFirstFrame?: () => void,
): WebCodecsVideoHandle {
  // Join latency: attach -> first keyframe fed to the decoder.
  const joinAt = performance.now();
  // A decoder that fails beyond recovery must not keep the RTP leg suppressed:
  // closing the channels tells the agent to resume normal RTP video.
  const sink = createVideoSink(video, onTeardown, joinAt, videoCodec, {
    onFirstFrame,
    onFatal: () => {
      try {
        channel.close();
      } catch {}
      try {
        idrChannel?.close();
      } catch {}
    },
  });
  // Wire format: [u32 seq][u8 flags][access-unit bytes]. Deltas ride the unordered,
  // bounded-retransmit channel; keyframes (large, loss-fatal) ride the reliable
  // `nanoctl.video-idr.v1` channel. A gap or reorder breaks the reference
  // chain — drop deltas until the next keyframe and ask the host for one.
  let expectedSeq: number | null = null;
  let waitingForKey = true;
  let kfRequestedAt = 0;
  let dcLost = 0;
  let dcReceived = 0;
  const dbg = ((
    window as unknown as { __dcv?: Record<string, number | boolean | string> }
  ).__dcv ??= { msgs: 0, fed: 0, gaps: 0, nonArrayBuffer: 0, kf: 0 });
  dbg.waitingForKey = true;
  dbg.joinAt = joinAt;
  delete dbg.joinMs;
  delete dbg.firstMsgMs;
  delete dbg.firstDecodeMs;
  const requestKeyframe = () => {
    if (Date.now() - kfRequestedAt <= 250) return;
    kfRequestedAt = Date.now();
    dbg.kf = (dbg.kf as number) + 1;
    try {
      // The bounded-retransmit delta channel can still drop this one-byte recovery request
      // exactly when loss recovery is needed. The IDR channel is reliable and
      // the host accepts the request on either channel.
      (idrChannel ?? channel).send("KF");
    } catch {}
  };
  // Ask for a keyframe immediately: without it the request only goes out
  // after the first delta arrives, and an idle producer can delay that.
  if (!(window as unknown as { __noEarlyKf?: boolean }).__noEarlyKf) {
    requestKeyframe();
  }
  const pending = new Map<
    number,
    { isKey: boolean; parts: number; got: Uint8Array[]; n: number }
  >();
  const reordered = new Map<number, { au: Uint8Array; isKey: boolean }>();
  const onFrame = (event: MessageEvent) => {
    try {
      const data = event.data instanceof ArrayBuffer ? new Uint8Array(event.data) : null;
      if (!data || data.length < 5) {
        dbg.nonArrayBuffer = (dbg.nonArrayBuffer as number) + 1;
        return;
      }
      dbg.msgs = (dbg.msgs as number) + 1;
      dbg.bytes = ((dbg.bytes as number) || 0) + data.byteLength;
      if (dbg.firstMsgMs === undefined) {
        dbg.firstMsgMs = performance.now() - joinAt;
      }
      const seq = data[0]! | (data[1]! << 8) | (data[2]! << 16) | (data[3]! << 24);
      const flags = data[4]!;
      const isKey = (flags & 1) !== 0;
      let offset = 5;
      let part = 0;
      let parts = 1;
      if ((flags & 2) !== 0) {
        if (data.length < offset + 5) return;
        part = data[offset]! | (data[offset + 1]! << 8);
        parts = data[offset + 2]! | (data[offset + 3]! << 8);
        offset += 4;
        if (part >= parts) return;
      }
      if ((flags & 4) !== 0) {
        if (data.length < offset + 8) return;
        const dv = new DataView(data.buffer, data.byteOffset + offset);
        const transitMs = Date.now() - Number(dv.getBigUint64(0, true));
        dbg.transitMs = transitMs;
        dbg.transitSum = ((dbg.transitSum as number) || 0) + transitMs;
        offset += 8;
      }
      if ((flags & 8) !== 0) {
        // Idle heartbeats carry the host's next live sequence as a watermark;
        // they are not frames and do not advance it themselves. If that
        // watermark is ahead, the final delta before the idle period was lost
        // even though no newer video frame exists to expose the gap.
        if (data.length !== offset) return;
        if (expectedSeq === null) return;
        const heartbeatDiff = (seq - expectedSeq) | 0;
        if (heartbeatDiff > 0 && !waitingForKey) {
          waitingForKey = true;
          dbg.waitingForKey = true;
          dbg.gaps = (dbg.gaps as number) + 1;
          reordered.clear();
          requestKeyframe();
        }
        return;
      }
      if (data.length <= offset) return;
      const chunk = data.subarray(offset);
      let au: Uint8Array | null = chunk;
      if (parts > 1) {
        let entry = pending.get(seq);
        if (!entry) {
          entry = { isKey, parts, got: [], n: 0 };
          entry.got.length = parts;
          pending.set(seq, entry);
        }
        if (!entry.got[part]) {
          entry.got[part] = chunk;
          entry.n += 1;
        }
        if (entry.n < parts) return;
        pending.delete(seq);
        const total = entry.got.reduce((a, b) => a + b.length, 0);
        const joined = new Uint8Array(total);
        let off = 0;
        for (const g of entry.got) {
          joined.set(g, off);
          off += g.length;
        }
        au = joined;
      }
      // Drop stale partials that can never complete. An incomplete delta
      // means the reference chain is already broken, so start keyframe
      // recovery now instead of waiting for the reorder window to overflow.
      let lostIncomplete = false;
      for (const key of pending.keys()) {
        if (((seq - key) | 0) > 0) {
          pending.delete(key);
          lostIncomplete = true;
        }
      }
      if (lostIncomplete && !waitingForKey) {
        waitingForKey = true;
        dbg.gaps = (dbg.gaps as number) + 1;
        reordered.clear();
        requestKeyframe();
      }
      if (!au) return;
      if (expectedSeq === null) {
        expectedSeq = seq;
      }
      const diff = (seq - expectedSeq) | 0;
      if (diff < 0) {
        dbg.late = ((dbg.late as number) || 0) + 1;
        return; // Already delivered (or already declared lost).
      }
      let deliverNow = diff === 0;
      if (diff > 0 && isKey) {
        // An IDR does not reference any missing predecessor, so it always
        // jumps the reorder window. Older reordered deltas are both undecodable
        // and temporally stale once this newer keyframe exists.
        deliverNow = true;
        for (const buffered of reordered.keys()) {
          if (((buffered - seq) | 0) < 0) reordered.delete(buffered);
        }
      } else if (diff > 0) {
        // Unordered delivery reorders constantly; hold ahead-of-order frames
        // in a small reorder window instead of declaring a gap. While waiting
        // for a key only keys are worth holding.
        if (isKey || !waitingForKey) {
          reordered.set(seq, { au, isKey });
          dbg.reordered = ((dbg.reordered as number) || 0) + 1;
        }
        if (reordered.size > 4 && !waitingForKey) {
          waitingForKey = true;
          dbg.gaps = (dbg.gaps as number) + 1;
          reordered.clear();
          // Nothing can drain while the missing sequence is absent, so asking
          // here rather than in deliver() is what bounds recovery time.
          requestKeyframe();
        }
      }
      // Drain the reorder window in sequence.
      const deliver = (s: number, a: Uint8Array, k: boolean) => {
        if (expectedSeq !== null) {
          const skipped = (s - expectedSeq) | 0;
          if (skipped > 0) dcLost += skipped;
        }
        dcReceived += 1;
        expectedSeq = (s + 1) >>> 0;
        if (waitingForKey) {
          requestKeyframe();
          if (!k) return;
          waitingForKey = false;
          kfRequestedAt = 0;
          dbg.waitingForKey = false;
          dbg.joinMs = performance.now() - joinAt;
        }
        dbg.fed = (dbg.fed as number) + 1;
        const accepted = sink.feed(a, k, s * 16_000);
        if (!accepted && !k && !waitingForKey) {
          waitingForKey = true;
          dbg.waitingForKey = true;
          dbg.gaps = (dbg.gaps as number) + 1;
          reordered.clear();
          requestKeyframe();
        }
      };
      if (deliverNow) {
        deliver(seq, au, isKey);
      }
      while (expectedSeq !== null && reordered.has(expectedSeq)) {
        const e = reordered.get(expectedSeq)!;
        reordered.delete(expectedSeq);
        deliver(expectedSeq, e.au, e.isKey);
      }
      dbg.waitingForKey = waitingForKey;
      const st = sink.stats();
      dbg.decoded = st.decoded;
      dbg.decodeDropped = st.dropped;
      return;
    } catch {
      // Decoder must never break the channel.
    }
  };
  channel.onmessage = onFrame;
  if (idrChannel) idrChannel.onmessage = onFrame;
  // Watchdog: a join always begins with a keyframe, so a healthy decoder
  // produces its first frame quickly. Some engines accept the configuration
  // but never decode (codec/profile unsupported in practice) — black-holing
  // video while the agent keeps the RTP leg suppressed. Abandon the path so
  // the agent resumes ordinary RTP video instead.
  const watchdog = window.setTimeout(() => {
    if (sink.stats().decoded > 0) return;
    dbg.watchdog = 1;
    try {
      channel.close();
    } catch {}
    try {
      idrChannel?.close();
    } catch {}
    sink.teardown(true);
  }, 4000);
  const onClosed = () => {
    window.clearTimeout(watchdog);
    sink.teardown(true);
  };
  channel.onclose = onClosed;
  if (idrChannel) idrChannel.onclose = onClosed;
  return {
    canvas: sink.canvas,
    drop: () => {
      window.clearTimeout(watchdog);
      sink.teardown(false);
    },
    stats: sink.stats,
    takeLinkLoss: () => {
      const lost = dcLost;
      const received = dcReceived;
      dcLost = 0;
      dcReceived = 0;
      const total = lost + received;
      return total > 0 ? lost / total : 0;
    },
  };
}

/** v4 video delivery: the protocol package owns bounded chunk reassembly and
 * reference-chain recovery; this adapter only decodes emitted access units. */
export function attachV4DataChannelVideo(
  videoDelta: RTCDataChannel,
  videoReference: RTCDataChannel,
  video: HTMLVideoElement,
  onTeardown?: () => void,
  onFirstFrame?: () => void,
  onFailure?: (reason: string) => void,
): WebCodecsVideoHandle {
  const joinedAt = performance.now();
  const placeholder = video.ownerDocument.createElement("canvas");
  const metrics = new V4VideoMetrics();
  const debug = { metrics, readIceStats: () => readV4IceStats(videoDelta) };
  v4DebugVideo.set(video, debug);
  let active: { codec: DirectVideoCodec; sink: VideoSink } | undefined;
  let watchdog: number | undefined;
  let firstFrame = false;
  let closed = false;

  const stopWatchdog = () => {
    window.clearTimeout(watchdog);
    watchdog = undefined;
  };
  const onOpen = () => {
    if (
      !closed &&
      !active &&
      videoDelta.readyState === "open" &&
      videoReference.readyState === "open"
    ) {
      watchdog ??= window.setTimeout(() => finish("v4 video did not start"), 3_000);
    }
  };
  const finish = (reason?: string) => {
    if (closed) return;
    closed = true;
    stopWatchdog();
    videoDelta.removeEventListener("open", onOpen);
    videoReference.removeEventListener("open", onOpen);
    receiver.dispose();
    if (v4DebugVideo.get(video) === debug) v4DebugVideo.delete(video);
    active?.sink.teardown(false);
    if (reason === undefined) return;
    for (const channel of [videoDelta, videoReference]) {
      try {
        channel.close();
      } catch {}
    }
    onTeardown?.();
    onFailure?.(reason);
  };
  const receiver = new V4VideoReceiver({
    videoDelta,
    videoReference,
    onReceivedAccessUnit: (unit) => {
      metrics.received(unit.streamSequence, unit.captureTimeUs, performance.now());
    },
    onAccessUnit: (unit) => {
      if (!active || active.codec !== unit.codec) {
        if (!unit.keyframe) {
          receiver.requestKeyframe();
          return;
        }
        stopWatchdog();
        active?.sink.teardown();
        const sink = createVideoSink(video, undefined, joinedAt, unit.codec, {
          // A repair can release the missing frame and the full reorder window
          // in one callback while two ordinary decodes are still queued.
          decodeQueueLimit: V4_VIDEO_REORDER_CAPACITY + 3,
          onFirstFrame: () => {
            if (firstFrame) return;
            firstFrame = true;
            onFirstFrame?.();
          },
          onDecodedFrame: (width, height, elapsedMs) => {
            stopWatchdog();
            metrics.decoded(width, height, elapsedMs);
          },
          onFatal: () => finish("v4 video decoder failed"),
        });
        active = { codec: unit.codec, sink };
      }
      // Arm only when there is encoded video to decode. An idle screen does
      // not start or extend the timer.
      watchdog ??= window.setTimeout(() => finish("v4 video decoder stalled"), 4_000);
      if (!active.sink.feed(unit.payload, unit.keyframe, unit.captureTimeUs)) {
        receiver.requestKeyframe();
      } else {
        metrics.delivered(unit.streamSequence);
      }
    },
    sendVideoControl: (bytes) => {
      if (videoReference.readyState === "open") {
        const copy = new Uint8Array(new ArrayBuffer(bytes.length));
        copy.set(bytes);
        videoReference.send(copy);
      }
    },
    onError: (error) => console.warn("v4 video lane error", error),
  });
  const onClosed = () => finish("v4 video channel closed");
  videoDelta.onclose = onClosed;
  videoReference.onclose = onClosed;
  videoDelta.addEventListener("open", onOpen);
  videoReference.addEventListener("open", onOpen);
  onOpen();
  return {
    get canvas() {
      return active?.sink.canvas ?? placeholder;
    },
    drop: () => finish(),
    stats: () => active?.sink.stats() ?? { decoded: 0, dropped: 0, bytes: 0 },
    takeLinkLoss: () => receiver.takeLinkLoss(),
  };
}
