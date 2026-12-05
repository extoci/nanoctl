export type WorkloadName =
  | "gaming-1080p60"
  | "scrolling-text-1080p60"
  | "idle-to-motion-1080p60"
  | "concurrent-audio-input-1080p60"
  | "network-impaired-1080p60";

export type NetworkProfile = {
  bandwidthKbps: number;
  rttMs: number;
  lossPercent: number;
  jitterMs: number;
  reorderPercent: number;
};

export type Workload = {
  name: WorkloadName;
  width: number;
  height: number;
  fps: number;
  frames: number;
  keyframeInterval: number;
  keyBytes: [number, number];
  deltaBytes: [number, number];
  network: NetworkProfile;
  audio: boolean;
  inputRateHz: number;
  description: string;
};

const cleanLan: NetworkProfile = {
  bandwidthKbps: 30_000,
  rttMs: 8,
  lossPercent: 0,
  jitterMs: 1,
  reorderPercent: 0,
};

export const workloads: Record<WorkloadName, Workload> = {
  "gaming-1080p60": {
    name: "gaming-1080p60",
    width: 1920,
    height: 1080,
    fps: 60,
    frames: 180,
    keyframeInterval: 120,
    keyBytes: [92_000, 114_000],
    deltaBytes: [23_000, 34_000],
    network: cleanLan,
    audio: true,
    inputRateHz: 500,
    description:
      "high-motion 1080p60 gaming-shaped compressed sizes with dense pixel detail and concurrent input/audio rates",
  },
  "scrolling-text-1080p60": {
    name: "scrolling-text-1080p60",
    width: 1920,
    height: 1080,
    fps: 60,
    frames: 180,
    keyframeInterval: 120,
    keyBytes: [70_000, 95_000],
    deltaBytes: [11_000, 24_000],
    network: cleanLan,
    audio: false,
    inputRateHz: 60,
    description:
      "1080p60 code/editor scrolling with fixed chrome, dense text rows, and large vertical motion",
  },
  "idle-to-motion-1080p60": {
    name: "idle-to-motion-1080p60",
    width: 1920,
    height: 1080,
    fps: 60,
    frames: 180,
    keyframeInterval: 120,
    keyBytes: [80_000, 110_000],
    deltaBytes: [900, 31_000],
    network: cleanLan,
    audio: false,
    inputRateHz: 120,
    description:
      "static desktop for two seconds followed by an abrupt full-screen motion transition and input burst",
  },
  "concurrent-audio-input-1080p60": {
    name: "concurrent-audio-input-1080p60",
    width: 1920,
    height: 1080,
    fps: 60,
    frames: 180,
    keyframeInterval: 120,
    keyBytes: [92_000, 114_000],
    deltaBytes: [23_000, 34_000],
    network: {
      bandwidthKbps: 18_000,
      rttMs: 35,
      lossPercent: 1,
      jitterMs: 10,
      reorderPercent: 0.5,
    },
    audio: true,
    inputRateHz: 500,
    description:
      "gaming video sharing an 18 Mbps lossy/jittering link with 20 ms audio and 500 Hz pointer/gamepad input",
  },
  "network-impaired-1080p60": {
    name: "network-impaired-1080p60",
    width: 1920,
    height: 1080,
    fps: 60,
    frames: 180,
    keyframeInterval: 120,
    keyBytes: [92_000, 114_000],
    deltaBytes: [23_000, 34_000],
    network: {
      bandwidthKbps: 15_000,
      rttMs: 45,
      lossPercent: 8,
      jitterMs: 20,
      reorderPercent: 2,
    },
    audio: true,
    inputRateHz: 500,
    description:
      "controlled 8% loss, 20 ms jitter, 2% reordering, 45 ms RTT, and 15 Mbps capacity with repair",
  },
};

export function workloadNames(value: string): WorkloadName[] {
  const names = value
    .split(",")
    .map((name) => name.trim())
    .filter(Boolean);
  if (names.length === 0) return Object.keys(workloads) as WorkloadName[];
  for (const name of names) {
    if (!(name in workloads)) throw new Error(`unknown workload ${name}`);
  }
  return names as WorkloadName[];
}

export function lcg(seed: number): () => number {
  let state = seed >>> 0;
  return () => {
    state = (Math.imul(state, 1_664_525) + 1_013_904_223) >>> 0;
    return state / 0x1_0000_0000;
  };
}

export function compressedFrameBytes(
  workload: Workload,
  frame: number,
): { key: boolean; bytes: number } {
  const key = frame % workload.keyframeInterval === 0;
  const [min, max] = key ? workload.keyBytes : workload.deltaBytes;
  let shaped = min + ((frame * 7_919) % (max - min + 1));
  if (workload.name === "idle-to-motion-1080p60" && !key) {
    shaped = frame < 120 ? 900 + ((frame * 37) % 300) : 23_000 + ((frame * 7_919) % 9_000);
  }
  return { key, bytes: shaped };
}

export function makeRgbaFrame(
  width: number,
  height: number,
  frame: number,
  workload: WorkloadName,
): Uint8Array {
  const pixels = new Uint8Array(width * height * 4);
  const scrolling = workload.includes("scrolling");
  const idle = workload === "idle-to-motion-1080p60" && frame < 120;
  const motion = idle ? 0 : scrolling ? frame * 5 : frame * 11;
  for (let y = 0; y < height; y += 1) {
    const row = y * width * 4;
    const worldY = y + (scrolling ? motion : Math.floor(motion / 3));
    for (let x = 0; x < width; x += 4) {
      // Striding x by four pixels and filling a small block keeps generation
      // cost outside the measured region low while preserving dense detail.
      const worldX = x + (scrolling ? 0 : motion);
      const grain = ((worldX * 13 + worldY * 31 + frame * 17) ^ (worldX >> 3) ^ (worldY >> 4)) & 31;
      const textRow = scrolling && worldY % 23 < 2 && worldX % 97 > 8;
      const r = scrolling ? (textRow ? 220 : 24 + grain) : (worldX + grain) & 255;
      const g = scrolling ? (textRow ? 230 : 34 + grain) : (worldY + grain * 2) & 255;
      const b = scrolling ? (textRow ? 235 : 48 + grain) : ((worldX ^ worldY) + grain) & 255;
      for (let block = 0; block < 4 && x + block < width; block += 1) {
        const offset = row + (x + block) * 4;
        pixels[offset] = r;
        pixels[offset + 1] = g;
        pixels[offset + 2] = b;
        pixels[offset + 3] = 255;
      }
    }
  }
  return pixels;
}
