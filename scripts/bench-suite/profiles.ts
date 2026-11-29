export type NetworkProfileName = "lan" | "wifi" | "constrained" | "burst-loss";

export type SyntheticSceneName =
  | "scroll-grid"
  | "code-scroll"
  | "static-burst"
  | "noise"
  | "gradient";

export type SuitePresetName = "quick" | "full" | "stress";

export interface NetworkProfile {
  name: NetworkProfileName;
  description: string;
  lossPpm: number;
  reorderPpm: number;
  jitterMs: number;
  bandwidthKbps: number;
  bitrateCeilingKbps: number;
}

export const NETWORK_PROFILES: Record<NetworkProfileName, NetworkProfile> = {
  lan: {
    name: "lan",
    description: "Clean local link (0% loss, 0ms jitter, uncapped)",
    lossPpm: 0,
    reorderPpm: 0,
    jitterMs: 0,
    bandwidthKbps: 0,
    bitrateCeilingKbps: 20_000,
  },
  wifi: {
    name: "wifi",
    description: "Typical Wi-Fi (0.5% loss, 1% reorder, 15ms jitter, 25 Mbps)",
    lossPpm: 5_000,
    reorderPpm: 10_000,
    jitterMs: 15,
    bandwidthKbps: 25_000,
    bitrateCeilingKbps: 20_000,
  },
  constrained: {
    name: "constrained",
    description: "Constrained WAN (2% loss, 2% reorder, 40ms jitter, 6 Mbps)",
    lossPpm: 20_000,
    reorderPpm: 20_000,
    jitterMs: 40,
    bandwidthKbps: 6_000,
    bitrateCeilingKbps: 12_000,
  },
  "burst-loss": {
    name: "burst-loss",
    description: "Heavy loss & reorder (5% loss, 8% reorder, 60ms jitter, 10 Mbps)",
    lossPpm: 50_000,
    reorderPpm: 80_000,
    jitterMs: 60,
    bandwidthKbps: 10_000,
    bitrateCeilingKbps: 12_000,
  },
};

export const SYNTHETIC_SCENES: readonly SyntheticSceneName[] = [
  "scroll-grid",
  "code-scroll",
  "static-burst",
  "noise",
  "gradient",
];

export const SUITE_PRESETS: Record<
  SuitePresetName,
  {
    scenes: readonly SyntheticSceneName[];
    profiles: readonly NetworkProfileName[];
    seconds: number;
  }
> = {
  quick: {
    scenes: ["scroll-grid", "code-scroll", "noise"],
    profiles: ["lan", "wifi"],
    seconds: 6,
  },
  full: {
    scenes: SYNTHETIC_SCENES,
    profiles: ["lan", "wifi", "constrained", "burst-loss"],
    seconds: 10,
  },
  stress: {
    scenes: ["noise", "static-burst"],
    profiles: ["constrained", "burst-loss"],
    seconds: 10,
  },
};

export function parseNetworkProfiles(raw: string): NetworkProfileName[] {
  const names = raw
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean);
  if (names.length === 0) {
    throw new Error("At least one network profile is required");
  }
  const out: NetworkProfileName[] = [];
  for (const name of names) {
    if (!(name in NETWORK_PROFILES)) {
      throw new Error(
        `Unknown network profile "${name}" (expected: ${Object.keys(NETWORK_PROFILES).join(", ")})`,
      );
    }
    out.push(name as NetworkProfileName);
  }
  return out;
}

export function profileToEnv(profile: NetworkProfile): Record<string, string> {
  return {
    NANOCTL_TEST_VIDEO_LOSS_PPM: String(profile.lossPpm),
    NANOCTL_TEST_VIDEO_REORDER_PPM: String(profile.reorderPpm),
    NANOCTL_TEST_VIDEO_JITTER_MS: String(profile.jitterMs),
    NANOCTL_TEST_VIDEO_BANDWIDTH_KBPS: String(profile.bandwidthKbps),
  };
}

export interface Distribution {
  count: number;
  mean: number | null;
  min: number | null;
  p05: number | null;
  p50: number | null;
  p95: number | null;
  p99: number | null;
  max: number | null;
}

export interface ReplayBenchReport {
  schema_version: number;
  source: string;
  dimensions: { width: number; height: number };
  target_fps: number;
  seconds: number;
  warmup_seconds: number;
  config: {
    bitrate_kbps: number;
    codec: string;
    transport: string;
    latency_mode: string;
    encoder_preference: string;
    impairment: {
      loss_ppm: number;
      reorder_ppm: number;
      jitter_ms: number;
      bandwidth_kbps: number;
    };
  };
  delivery: {
    frames_pushed: number;
    frames_delivered: number;
    delivered_fps: number;
    drop_rate: number;
    keyframes_received: number;
    reordered_frames: number;
    late_frames: number;
    gaps: number;
    kf_requests: number;
    stalls_gt_50ms: number;
    stalls_gt_100ms: number;
    inter_frame_ms: Distribution;
    recovery_ms: Distribution;
  };
  latency: {
    e2e_ms: Distribution;
    wire_transit_ms: Distribution;
    avg_encode_ms: number | null;
    avg_color_convert_ms: number | null;
  };
  bitrate: {
    wire_bytes: number;
    wire_kbps_avg: number;
    wire_mbps_avg: number;
    wire_kbps_per_second: number[];
    target_kbps_per_second: number[];
    target_fps_per_second: number[];
  };
  quality: {
    enabled: boolean;
    decoded_frames: number;
    decode_errors: number;
    tag_matches: number;
    matched_ref_frames: number;
    au_buffer_overflow: boolean;
    psnr_db: Distribution;
    ssim: Distribution;
  };
  resources: {
    process_cpu_percent: number | null;
    peak_rss_mb: number | null;
  };
  pipeline: Record<string, number>;
}

export interface SuiteCaseResult {
  caseId: string;
  bucket: string;
  sourceKind: "synthetic" | "clip";
  profile: NetworkProfileName;
  report: ReplayBenchReport;
}

export interface SuiteRunReport {
  schemaVersion: 1;
  label: string;
  createdAt: string;
  gitCommit: string | null;
  host: {
    platform: string;
    arch: string;
    cpus: number;
  };
  binary: string;
  results: SuiteCaseResult[];
}
