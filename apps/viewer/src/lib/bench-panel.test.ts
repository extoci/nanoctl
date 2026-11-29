import { describe, expect, test } from "bun:test";
import type { BenchModeSource } from "@nanoctl/protocol";
import {
  buildBatchBundle,
  selectBatchSources,
  summarizeClientSamples,
  type MultiHostBenchResult,
} from "./bench-summary";
import type { RemoteSessionMetrics } from "./remote-session";

function sample(overrides: Partial<RemoteSessionMetrics>): RemoteSessionMetrics {
  return {
    resolution: "1280x720",
    fps: 60,
    bitrateKbps: 4500,
    rttMs: 12,
    packetsLost: 0,
    framesDropped: 0,
    lossPercent: 0,
    jitterMs: 1,
    route: "direct",
    codec: "H.264",
    decoder: "WebCodecs",
    decodeMs: 1.5,
    ...overrides,
  };
}

const sampleSources: BenchModeSource[] = [
  { id: "synthetic:scroll-grid", label: "Scroll Grid", kind: "synthetic", bucket: "synthetic" },
  { id: "synthetic:noise", label: "Noise", kind: "synthetic", bucket: "synthetic" },
  { id: "clip:osu", label: "osu (mixed)", kind: "clip", bucket: "mixed" },
  { id: "clip:dvr", label: "dvr (3d)", kind: "clip", bucket: "3d" },
];

describe("bench-panel client summary", () => {
  test("computes p50/p05/p99 distributions and drop deltas", () => {
    const summary = summarizeClientSamples([
      sample({
        fps: 58,
        bitrateKbps: 4000,
        rttMs: 10,
        decodeMs: 1.2,
        framesDropped: 2,
        packetsLost: 1,
      }),
      sample({
        fps: 60,
        bitrateKbps: 5000,
        rttMs: 14,
        decodeMs: 1.8,
        framesDropped: 3,
        packetsLost: 2,
      }),
      sample({
        fps: 54,
        bitrateKbps: 6000,
        rttMs: 25,
        decodeMs: 3.1,
        framesDropped: 5,
        packetsLost: 4,
      }),
    ]);
    expect(summary.samples).toBe(3);
    expect(summary.fpsP50).toBe(58);
    expect(summary.fpsP05).toBe(54);
    expect(summary.rttMsP99).toBe(25);
    expect(summary.bitrateMbpsP50).toBe(5);
    expect(summary.framesDroppedDelta).toBe(3);
    expect(summary.packetsLostDelta).toBe(3);
    expect(summary.codec).toBe("H.264");
    expect(summary.route).toBe("direct");

    const withBaseline = summarizeClientSamples(
      [sample({ framesDropped: 5, packetsLost: 4 }), sample({ framesDropped: 7, packetsLost: 6 })],
      { framesDropped: 2, packetsLost: 1 },
    );
    expect(withBaseline.framesDroppedDelta).toBe(5);
    expect(withBaseline.packetsLostDelta).toBe(5);
  });

  test("selectBatchSources filters single, clips, synthetics, and all presets", () => {
    expect(selectBatchSources(sampleSources, "single", "clip:osu").map((s) => s.id)).toEqual([
      "clip:osu",
    ]);
    expect(
      selectBatchSources(sampleSources, "clips", "synthetic:scroll-grid").map((s) => s.id),
    ).toEqual(["clip:osu", "clip:dvr"]);
    expect(selectBatchSources(sampleSources, "synthetics", "clip:osu").map((s) => s.id)).toEqual([
      "synthetic:scroll-grid",
      "synthetic:noise",
    ]);
    expect(selectBatchSources(sampleSources, "all", "clip:osu").map((s) => s.id)).toEqual([
      "clip:osu",
      "clip:dvr",
      "synthetic:scroll-grid",
      "synthetic:noise",
    ]);
  });

  test("buildBatchBundle packages multiple runs with session metadata", () => {
    const run: MultiHostBenchResult = {
      schemaVersion: 2,
      mode: "multi-host",
      sessionId: "bench-test",
      batchIndex: 1,
      batchTotal: 2,
      createdAt: "2026-11-29T02:00:00.000Z",
      hostName: "malachite",
      source: "clip:osu",
      durationSeconds: 15,
      clientInfo: {
        userAgent: "test",
        platform: "MacIntel",
        hardwareConcurrency: 8,
        devicePixelRatio: 2,
      },
      client: summarizeClientSamples([sample({})]),
      clientSamples: [{ ...sample({}), tSec: 0.5 }],
      host: { sendKbpsAvg: 2400 },
    };
    const bundle = buildBatchBundle("bench-test", "malachite", [run], run.clientInfo);
    expect(bundle.schemaVersion).toBe(2);
    expect(bundle.mode).toBe("multi-host-batch");
    expect(bundle.runCount).toBe(1);
    expect(bundle.runs[0]?.clientSamples).toHaveLength(1);
  });
});
