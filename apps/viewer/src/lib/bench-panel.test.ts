import { describe, expect, test } from "bun:test";
import { summarizeClientSamples } from "./bench-summary";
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
  });
});
