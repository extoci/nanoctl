import type { BenchModeSource } from "@nanoctl/protocol";
import type { RemoteSessionMetrics } from "./remote-session";

export interface TimedClientSample extends RemoteSessionMetrics {
  tSec: number;
}

export interface ClientEnvironmentInfo {
  userAgent: string;
  platform: string;
  hardwareConcurrency: number | null;
  devicePixelRatio: number | null;
}

export interface HostSavedReportInfo {
  savedPath: string;
  sessionDir: string;
  summaryPath: string;
  markdownPath: string;
  runCount: number;
}

export interface ClientBenchSummary {
  samples: number;
  fpsP50: number | null;
  fpsP05: number | null;
  bitrateMbpsP50: number | null;
  bitrateMbpsP95: number | null;
  rttMsP50: number | null;
  rttMsP99: number | null;
  decodeMsP50: number | null;
  decodeMsP95: number | null;
  lossPercentAvg: number | null;
  framesDroppedDelta: number;
  packetsLostDelta: number;
  codec: string | null;
  decoder: string | null;
  resolution: string | null;
  route: string | null;
}

export interface MultiHostBenchResult {
  schemaVersion: 2;
  mode: "multi-host";
  sessionId: string;
  batchIndex?: number;
  batchTotal?: number;
  createdAt: string;
  hostName: string;
  source: string;
  durationSeconds: number;
  clientInfo: ClientEnvironmentInfo;
  client: ClientBenchSummary;
  clientSamples: TimedClientSample[];
  host: Record<string, unknown>;
  savedOnHost?: HostSavedReportInfo;
}

export interface MultiHostBenchBundle {
  schemaVersion: 2;
  mode: "multi-host-batch";
  sessionId: string;
  createdAt: string;
  hostName: string;
  clientInfo: ClientEnvironmentInfo;
  runCount: number;
  runs: MultiHostBenchResult[];
}

export type BatchPreset = "single" | "clips" | "synthetics" | "all";

function percentile(values: number[], fraction: number): number | null {
  if (values.length === 0) return null;
  const sorted = [...values].sort((a, b) => a - b);
  const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil(sorted.length * fraction) - 1));
  return sorted[idx] ?? null;
}

function nums(values: Array<number | null | undefined>): number[] {
  return values.filter((v): v is number => typeof v === "number" && Number.isFinite(v));
}

export interface ClientCounterBaseline {
  framesDropped: number;
  packetsLost: number;
}

export function summarizeClientSamples(
  samples: readonly RemoteSessionMetrics[],
  baseline?: ClientCounterBaseline | null,
): ClientBenchSummary {
  const fps = nums(samples.map((s) => s.fps));
  const mbps = nums(samples.map((s) => (s.bitrateKbps === null ? null : s.bitrateKbps / 1000)));
  const rtt = nums(samples.map((s) => s.rttMs));
  const decode = nums(samples.map((s) => s.decodeMs));
  const loss = nums(samples.map((s) => s.lossPercent));
  const first = samples[0];
  const last = samples.at(-1);
  const startDropped = baseline?.framesDropped ?? first?.framesDropped ?? 0;
  const startLost = baseline?.packetsLost ?? first?.packetsLost ?? 0;
  return {
    samples: samples.length,
    fpsP50: percentile(fps, 0.5),
    fpsP05: percentile(fps, 0.05),
    bitrateMbpsP50: percentile(mbps, 0.5),
    bitrateMbpsP95: percentile(mbps, 0.95),
    rttMsP50: percentile(rtt, 0.5),
    rttMsP99: percentile(rtt, 0.99),
    decodeMsP50: percentile(decode, 0.5),
    decodeMsP95: percentile(decode, 0.95),
    lossPercentAvg: loss.length > 0 ? loss.reduce((a, b) => a + b, 0) / loss.length : null,
    framesDroppedDelta: last ? Math.max(0, last.framesDropped - startDropped) : 0,
    packetsLostDelta: last ? Math.max(0, last.packetsLost - startLost) : 0,
    codec: last?.codec ?? null,
    decoder: last?.decoder ?? null,
    resolution: last?.resolution ?? null,
    route: last?.route ?? null,
  };
}

export function selectBatchSources(
  sources: readonly BenchModeSource[],
  preset: BatchPreset,
  selectedSingleId: string,
): BenchModeSource[] {
  if (preset === "single") {
    const match = sources.find((s) => s.id === selectedSingleId);
    return match ? [match] : sources.slice(0, 1);
  }
  if (preset === "clips") {
    return sources.filter((s) => s.kind === "clip");
  }
  if (preset === "synthetics") {
    return sources.filter((s) => s.kind === "synthetic");
  }
  // "all": run clips first (if present), then synthetics for a consistent baseline.
  const clips = sources.filter((s) => s.kind === "clip");
  const synthetics = sources.filter((s) => s.kind === "synthetic");
  return [...clips, ...synthetics];
}

export function collectClientInfo(): ClientEnvironmentInfo {
  const nav = typeof navigator !== "undefined" ? navigator : undefined;
  const win = typeof window !== "undefined" ? window : undefined;
  return {
    userAgent: nav?.userAgent ?? "unknown",
    platform: nav?.platform ?? "unknown",
    hardwareConcurrency:
      typeof nav?.hardwareConcurrency === "number" ? nav.hardwareConcurrency : null,
    devicePixelRatio: typeof win?.devicePixelRatio === "number" ? win.devicePixelRatio : null,
  };
}

export function makeBenchSessionId(now = new Date()): string {
  return `bench-${now.toISOString().replaceAll(/[:.]/g, "-").replace(/Z$/, "z")}`;
}

export function buildBatchBundle(
  sessionId: string,
  hostName: string,
  runs: readonly MultiHostBenchResult[],
  clientInfo: ClientEnvironmentInfo = collectClientInfo(),
): MultiHostBenchBundle {
  return {
    schemaVersion: 2,
    mode: "multi-host-batch",
    sessionId,
    createdAt: new Date().toISOString(),
    hostName,
    clientInfo,
    runCount: runs.length,
    runs: [...runs],
  };
}
