import type { RemoteSessionMetrics } from "./remote-session";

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
  schemaVersion: 1;
  mode: "multi-host";
  createdAt: string;
  hostName: string;
  source: string;
  durationSeconds: number;
  client: ClientBenchSummary;
  host: Record<string, unknown>;
}

function percentile(values: number[], fraction: number): number | null {
  if (values.length === 0) return null;
  const sorted = [...values].sort((a, b) => a - b);
  const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil(sorted.length * fraction) - 1));
  return sorted[idx] ?? null;
}

function nums(values: Array<number | null | undefined>): number[] {
  return values.filter((v): v is number => typeof v === "number" && Number.isFinite(v));
}

export function summarizeClientSamples(
  samples: readonly RemoteSessionMetrics[],
): ClientBenchSummary {
  const fps = nums(samples.map((s) => s.fps));
  const mbps = nums(samples.map((s) => (s.bitrateKbps === null ? null : s.bitrateKbps / 1000)));
  const rtt = nums(samples.map((s) => s.rttMs));
  const decode = nums(samples.map((s) => s.decodeMs));
  const loss = nums(samples.map((s) => s.lossPercent));
  const first = samples[0];
  const last = samples.at(-1);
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
    framesDroppedDelta: first && last ? Math.max(0, last.framesDropped - first.framesDropped) : 0,
    packetsLostDelta: first && last ? Math.max(0, last.packetsLost - first.packetsLost) : 0,
    codec: last?.codec ?? null,
    decoder: last?.decoder ?? null,
    resolution: last?.resolution ?? null,
    route: last?.route ?? null,
  };
}
