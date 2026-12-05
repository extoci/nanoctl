import dgram from "node:dgram";
import { summarize } from "./stats";
import type { StageEvidence } from "./schema";
import { compressedFrameBytes, lcg, makeRgbaFrame, type Workload } from "./workloads";

const milliseconds = () => performance.now();

type Measured = {
  samples: number[];
  attempted: number;
  failures: number;
  drops: number;
  throughput?: StageEvidence["throughput"];
  quality?: StageEvidence["quality"];
};

function measured(samples: number[], attempted = samples.length, drops = 0): Measured {
  return { samples, attempted, failures: Math.max(0, attempted - samples.length - drops), drops };
}

function finish(
  id: string,
  stage: StageEvidence["stage"],
  workload: Workload,
  pathType: StageEvidence["pathType"],
  evidenceClass: StageEvidence["evidenceClass"],
  boundary: string,
  result: Measured,
): StageEvidence {
  const common = {
    id: `${id}-${workload.name}`,
    stage,
    pathType,
    evidenceClass,
    workload: workload.name,
    measurementBoundary: boundary,
    unit: "ms" as const,
    throughput: result.throughput,
    quality: result.quality,
    attempted: result.attempted,
    failures: result.failures,
    drops: result.drops,
  };
  if (result.samples.length === 0) {
    return {
      ...common,
      status: "failed",
      samples: [],
      error:
        "no successful samples were recorded; missing, dropped, or timed-out work is not converted into zero-latency evidence",
    };
  }
  return {
    ...common,
    status: "measured",
    samples: result.samples,
    stats: summarize(result.samples),
  };
}

function timeOne<T>(fn: () => T): { elapsed: number; value: T } {
  const started = milliseconds();
  const value = fn();
  return { elapsed: milliseconds() - started, value };
}

function captureComponents(frames: Uint8Array[], samples: number, _workload: Workload): Measured {
  const output = new Uint8Array(frames[0]!.length);
  const damage = new Uint8Array(120 * 68);
  const latencies: number[] = [];
  for (let index = 0; index < samples; index += 1) {
    const previous = frames[index % frames.length]!;
    const current = frames[(index + 1) % frames.length]!;
    const { elapsed } = timeOne(() => {
      output.set(current);
      damage.fill(0);
      // Sparse damage scan at byte granularity over the same 1080p frame. This
      // deliberately resembles dirty-rect capture cost, not just a memcpy.
      for (let y = 0, block = 0; y < 1080; y += 16) {
        for (let x = 0; x < 1920; x += 16, block += 1) {
          const pixel = (y * 1920 + x) * 4;
          if (
            current[pixel] !== previous[pixel] ||
            current[pixel + 1] !== previous[pixel + 1] ||
            current[pixel + 2] !== previous[pixel + 2]
          ) {
            damage[block] = 1;
          }
        }
      }
    });
    latencies.push(elapsed);
  }
  return {
    ...measured(latencies),
    throughput: {
      value:
        (1920 * 1080 * 4 * 8) / (latencies.reduce((a, b) => a + b, 0) / latencies.length) / 1000,
      unit: "mbps",
    },
  };
}

function conversionComponents(frames: Uint8Array[], samples: number, workload: Workload): Measured {
  const width = workload.width;
  const height = workload.height;
  const nv12 = new Uint8Array(width * height * 1.5);
  const latencies: number[] = [];
  for (let index = 0; index < samples; index += 1) {
    const rgba = frames[index % frames.length]!;
    const { elapsed } = timeOne(() => {
      let lumaOffset = 0;
      for (let y = 0; y < height; y += 1) {
        for (let x = 0; x < width; x += 1) {
          const source = (y * width + x) * 4;
          const r = rgba[source]!;
          const g = rgba[source + 1]!;
          const b = rgba[source + 2]!;
          nv12[lumaOffset] = 16 + ((66 * r + 129 * g + 25 * b + 128) >> 8);
          lumaOffset += 1;
          if ((x & 1) === 0 && (y & 1) === 0) {
            const chroma = width * height + (y / 2) * width + x;
            nv12[chroma] = 128 + ((-38 * r - 74 * g + 112 * b + 128) >> 8);
            nv12[chroma + 1] = 128 + ((112 * r - 94 * g - 18 * b + 128) >> 8);
          }
        }
      }
    });
    if (nv12[0] === 255 && nv12[nv12.length - 1] === 255) throw new Error("impossible NV12 guard");
    latencies.push(elapsed);
  }
  return {
    ...measured(latencies),
    throughput: {
      value:
        (width * height * 4 * 8) / (latencies.reduce((a, b) => a + b, 0) / latencies.length) / 1000,
      unit: "mbps",
    },
  };
}

export function megabitsPerSecond(bytes: number, elapsedMs: number): number {
  return (bytes * 8) / elapsedMs / 1000;
}

function encodingComponents(frames: Uint8Array[], samples: number, workload: Workload): Measured {
  const latencies: number[] = [];
  let totalBytes = 0;
  for (let index = 0; index < samples; index += 1) {
    const rgba = frames[index % frames.length]!;
    const compressed = compressedFrameBytes(workload, index);
    const { elapsed, value } = timeOne(() => {
      // This is an access-unit formation and entropy-cost model over the real
      // 1080p frame bytes. It is not an H.264/HEVC/AV1 encoder and is never
      // accepted as hardware encoder evidence.
      let hash = 2_166_136_261 >>> 0;
      const stride = Math.max(4, Math.floor(rgba.length / compressed.bytes));
      for (let offset = 0; offset < rgba.length; offset += stride) {
        hash ^= rgba[offset]!;
        hash = Math.imul(hash, 16_777_619);
      }
      const au = new Uint8Array(compressed.bytes + 5);
      au[0] = compressed.key ? 1 : 0;
      new DataView(au.buffer).setUint32(1, compressed.bytes, true);
      for (let fill = 5; fill < au.length; fill += 257) au[fill] = hash & 255;
      return au;
    });
    totalBytes += compressed.bytes;
    if (value.length <= 5) throw new Error("empty synthetic access unit");
    latencies.push(elapsed);
  }
  const meanMs = latencies.reduce((a, b) => a + b, 0) / latencies.length;
  return {
    ...measured(latencies),
    throughput: { value: megabitsPerSecond(totalBytes, meanMs * samples), unit: "mbps" },
    quality: { compressedModel: true, realEncoder: false },
  };
}

type TransportResult = Measured & {
  frameLatencies: number[];
  expired: number;
  repaired: number;
  wireBytes: number;
};

function transportFrames(workload: Workload): TransportResult {
  const random = lcg(0xbeef + workload.name.length);
  const chunk = 1160;
  const sideKbps = (workload.audio ? 128 : 0) + (workload.inputRateHz * 18 * 8) / 1000;
  const capacityBytesPerMs = Math.max(1, workload.network.bandwidthKbps - sideKbps) / 8;
  const frameInterval = 1000 / workload.fps;
  let linkFreeMs = 0;
  const latencies: number[] = [];
  let expired = 0;
  let repaired = 0;
  let wireBytes = 0;
  for (let frame = 0; frame < workload.frames; frame += 1) {
    const compressed = compressedFrameBytes(workload, frame);
    const parts = Math.ceil(compressed.bytes / chunk);
    const frameAt = frame * frameInterval;
    const arrivals: number[] = [];
    const missing: number[] = [];
    for (let part = 0; part < parts; part += 1) {
      const length = Math.min(chunk, compressed.bytes - part * chunk) + 10;
      const start = Math.max(frameAt, linkFreeMs);
      const serialization = length / capacityBytesPerMs;
      const finished = start + serialization;
      linkFreeMs = finished;
      wireBytes += length;
      if (random() * 100 < workload.network.lossPercent) {
        missing.push(part);
      } else {
        const jitter = (random() * 2 - 1) * workload.network.jitterMs;
        const reorder = random() * 100 < workload.network.reorderPercent ? random() * 8 : 0;
        arrivals[part] = finished + workload.network.rttMs / 2 + Math.max(0, jitter) + reorder;
      }
    }
    const firstComplete = Math.max(...arrivals.filter(Number.isFinite), frameAt);
    let complete = firstComplete;
    let dropped = false;
    for (const part of missing) {
      const repairFinished = firstComplete + workload.network.rttMs + 8;
      if (random() * 100 < workload.network.lossPercent * 1.5) {
        dropped = true;
      } else {
        repaired += 1;
        wireBytes += chunk + 10;
        complete = Math.max(complete, repairFinished);
      }
      void part;
    }
    if (dropped || complete - frameAt > 400) {
      expired += 1;
    } else {
      latencies.push(complete - frameAt);
    }
  }
  return {
    ...measured(latencies, workload.frames, expired),
    frameLatencies: latencies,
    expired,
    repaired,
    wireBytes,
    throughput: {
      value: (wireBytes * 8) / ((workload.frames / workload.fps) * 1000) / 1000,
      unit: "mbps",
    },
    quality: {
      repairedFragments: repaired,
      expiredFrames: expired,
      lossPercent: workload.network.lossPercent,
      jitterMs: workload.network.jitterMs,
      reorderPercent: workload.network.reorderPercent,
      bandwidthKbps: workload.network.bandwidthKbps,
    },
  };
}

function decodeComponents(samples: number, workload: Workload): Measured {
  const latencies: number[] = [];
  const output = new Uint8Array(workload.width * workload.height * 1.5);
  for (let index = 0; index < samples; index += 1) {
    const compressed = compressedFrameBytes(workload, index);
    const au = new Uint8Array(compressed.bytes);
    for (let fill = 0; fill < au.length; fill += 251) au[fill] = fill & 255;
    const { elapsed } = timeOne(() => {
      // Inverse access-unit expansion model: parse every compressed byte and
      // write deterministic NV12 output at realistic 1080p size. Not a codec.
      let hash = 0;
      for (let offset = 0; offset < au.length; offset += 1) {
        hash = (Math.imul(hash, 33) ^ au[offset]!) >>> 0;
      }
      const stride = Math.max(1, Math.floor(output.length / au.length));
      for (let offset = hash % stride; offset < output.length; offset += stride) {
        output[offset] = hash & 255;
      }
    });
    latencies.push(elapsed);
  }
  return { ...measured(latencies), quality: { compressedModel: true, realDecoder: false } };
}

function presentationComponents(frameLatencies: number[], workload: Workload): Measured {
  const frameInterval = 1000 / workload.fps;
  const samples = frameLatencies.map((latency, index) => {
    const arrival = index * frameInterval + latency;
    const presented = Math.ceil(arrival / frameInterval) * frameInterval;
    return presented - arrival;
  });
  return { ...measured(samples), quality: { scanoutIncluded: false, latestFrameOnly: true } };
}

function inputComponents(samples: number, workload: Workload): Measured {
  const latencies: number[] = [];
  for (let index = 0; index < samples; index += 1) {
    const { elapsed, value } = timeOne(() => {
      // Binary wire-v3-shaped relative pointer/gamepad/keyboard messages.
      const pointer = new Uint8Array(5);
      pointer[0] = 14;
      new DataView(pointer.buffer).setInt16(1, (index % 97) - 48, true);
      new DataView(pointer.buffer).setInt16(3, 48 - (index % 89), true);
      const gamepad = new Uint8Array(4 + 13);
      gamepad[0] = 2;
      gamepad[1] = index & 255;
      gamepad[2] = 1;
      new DataView(gamepad.buffer).setUint16(4, index & 0xffff, true);
      const key = new TextEncoder().encode(`\rkey\0Key${String.fromCharCode(65 + (index % 26))}`);
      const parsed = pointer[0] === 14 && gamepad[0] === 2 && key.length > 5;
      return parsed ? pointer.length + gamepad.length + key.length : 0;
    });
    if (value === 0) throw new Error("invalid synthetic input");
    latencies.push(elapsed);
  }
  return {
    ...measured(latencies),
    throughput: { value: workload.inputRateHz, unit: "operations-per-second" },
  };
}

function audioComponents(samples: number): Measured {
  const callbacks = Array.from({ length: Math.max(2, samples) }, (_, callback) => {
    const pcm = new Float32Array(480 * 2);
    for (let index = 0; index < 480; index += 1) {
      const t = (callback * 480 + index) / 48_000;
      const noise = (((callback + 1) * (index + 17) * 11_009) % 65536) / 65536 - 0.5;
      pcm[index * 2] = Math.sin(t * 440 * Math.PI * 2) * 0.2 + noise * 0.2;
      pcm[index * 2 + 1] = Math.sin(t * 1_700 * Math.PI * 2) * 0.1 + noise * 0.15;
    }
    return pcm;
  });
  const latencies: number[] = [];
  let payloadBytes = 0;
  callbacks.forEach((pcm) => {
    const { elapsed, value } = timeOne(() => {
      const framed = new Uint8Array(960 * 2);
      const view = new DataView(framed.buffer);
      for (let index = 0; index < 960; index += 1) {
        view.setInt16(index * 2, Math.round(pcm[index]! * 32_767), true);
      }
      return framed.length;
    });
    payloadBytes += value;
    latencies.push(elapsed);
  });
  return {
    ...measured(latencies),
    throughput: { value: (payloadBytes * 8) / (latencies.length * 0.02) / 1000, unit: "kbps" },
    quality: { codecModel: "PCM16 framing fallback, not Opus" },
  };
}

async function connectionSetup(samples: number): Promise<Measured> {
  const server = dgram.createSocket("udp4");
  const failuresBefore = 0;
  try {
    await new Promise<void>((resolve, reject) => {
      server.once("error", reject);
      server.bind(0, "127.0.0.1", resolve);
    });
    const port = (server.address() as { port: number }).port;
    const client = dgram.createSocket("udp4");
    const latencies: number[] = [];
    let failures = failuresBefore;
    try {
      server.on("message", (message, remote) => {
        server.send(message, remote.port, remote.address);
      });
      for (let index = 0; index < samples; index += 1) {
        const token = Buffer.from(`nanoctl-bench-${index}`);
        const started = milliseconds();
        const latency = await new Promise<number | null>((resolve) => {
          const timeout = setTimeout(() => {
            client.off("message", onMessage);
            resolve(null);
          }, 150);
          const onMessage = (message: Buffer) => {
            if (!message.equals(token)) return;
            clearTimeout(timeout);
            client.off("message", onMessage);
            resolve(milliseconds() - started);
          };
          client.on("message", onMessage);
          client.send(token, port, "127.0.0.1");
        });
        if (latency === null) failures += 1;
        else latencies.push(latency);
      }
    } finally {
      client.close();
    }
    return { samples: latencies, attempted: samples, failures, drops: 0 };
  } finally {
    server.close();
  }
}

export async function runSyntheticSuite(options: {
  workload: Workload;
  samples: number;
  warmup: number;
}): Promise<StageEvidence[]> {
  const { workload, samples, warmup } = options;
  const ringFrames = 4;
  const frames = Array.from({ length: ringFrames }, (_, frame) =>
    makeRgbaFrame(workload.width, workload.height, frame + warmup, workload.name),
  );
  for (let index = 0; index < warmup; index += 1) {
    captureComponents(frames, 1, workload);
    inputComponents(1, workload);
  }

  const transport = transportFrames(workload);
  const presentation = presentationComponents(transport.frameLatencies, workload);
  const stages: StageEvidence[] = [
    finish(
      "capture-component",
      "capture",
      workload,
      "component",
      "reference-component",
      "source framebuffer available to copied newest 1080p frame plus sparse damage map; OS capture and scanout excluded",
      captureComponents(frames, samples, workload),
    ),
    finish(
      "conversion-component",
      "conversion",
      workload,
      "component",
      "reference-component",
      "RGBA host frame in memory through integer NV12 conversion; GPU conversion and encoder-owned IOSurface/D3D paths excluded",
      conversionComponents(frames, samples, workload),
    ),
    finish(
      "encoding-component",
      "encoding",
      workload,
      "component",
      "simulated-component",
      "NV12-sized source bytes to compressed-size-shaped access-unit formation; real codec bitstream encoding explicitly excluded",
      encodingComponents(frames, samples, workload),
    ),
    finish(
      "transport-component",
      "transport",
      workload,
      "component",
      "simulated-component",
      "compressed access-unit fragmentation through deterministic loss/jitter/reorder/bandwidth queue; host NIC and Tailscale encryption excluded",
      transport,
    ),
    finish(
      "reassembly-component",
      "reassembly",
      workload,
      "component",
      "simulated-component",
      "fragment arrival through complete access-unit reassembly or explicit expiry; decoder input queue excluded",
      {
        ...transport,
        samples: transport.frameLatencies,
      },
    ),
    finish(
      "decoding-component",
      "decoding",
      workload,
      "component",
      "simulated-component",
      "compressed access-unit parse and deterministic full-size NV12 expansion; hardware/software codec decode explicitly excluded",
      decodeComponents(samples, workload),
    ),
    finish(
      "presentation-component",
      "presentation",
      workload,
      "component",
      "simulated-component",
      "decoded-frame handoff to next fixed refresh boundary in a latest-frame-only queue; physical scanout excluded",
      presentation,
    ),
    finish(
      "audio-component",
      "audio",
      workload,
      "component",
      "reference-component",
      "10 ms stereo float capture callbacks through 20 ms PCM frame formation; real Opus encode and device playback excluded",
      audioComponents(samples),
    ),
    finish(
      "input-component",
      "input-delivery",
      workload,
      "component",
      "reference-component",
      "wire-v3 binary input serialization and local validation; OS injection, application receipt, and input-to-photon excluded",
      inputComponents(samples, workload),
    ),
    finish(
      "connection-component",
      "connection-setup",
      workload,
      "component",
      "reference-component",
      "real loopback UDP request/ack round trip including datagram send/receive; nanoctl signaling and Tailscale path setup excluded",
      await connectionSetup(Math.min(samples, 40)),
    ),
  ];

  const completeSamples = Math.max(6, Math.floor(samples / 3));
  const completeLatencies: number[] = [];
  for (let index = 0; index < completeSamples; index += 1) {
    const { elapsed } = timeOne(() => {
      const capture = captureComponents(frames, 1, workload).samples[0]!;
      const conversion = conversionComponents(frames, 1, workload).samples[0]!;
      const encoding = encodingComponents(frames, 1, workload).samples[0]!;
      return capture + conversion + encoding;
    });
    const network = transport.frameLatencies[index % transport.frameLatencies.length]!;
    const decode = decodeComponents(1, workload).samples[0]!;
    const present = presentation.samples[index % presentation.samples.length]!;
    completeLatencies.push(elapsed + network + decode + present);
  }
  stages.push(
    finish(
      "synthetic-complete-path",
      "presentation",
      workload,
      "complete-path",
      "simulated-complete-path",
      "captured-frame availability through simulated encode, impaired network, reassembly, decode expansion, and refresh handoff; hardware scanout and production codecs excluded",
      {
        ...measured(completeLatencies),
        quality: {
          composition: "measured synthetic stages plus deterministic network/pacing model",
        },
      },
    ),
  );
  return stages;
}
