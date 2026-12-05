import { expect, test } from "bun:test";
import { environmentHtml, importInputReport, inputBenchmarkRan } from "./cli";
import type { RunEvidence } from "./schema";
import { parseDesktopVideoReport } from "./rust";
import { megabitsPerSecond } from "./synthetic";

function inputReport() {
  return {
    scenarios: { gaming: { key_down_host_queue_ms: [1, 2] } },
    summaries: { "gaming.key_down_host_queue": { attempted: 3, succeeded: 2, timed_out: 1 } },
  };
}

test("input adapter retains lost probes and names the actual direct-control boundary", () => {
  const [stage] = importInputReport(inputReport());
  expect(stage!.attempted).toBe(3);
  expect(stage!.stats!.count).toBe(2);
  expect(stage!.failures).toBe(1);
  expect(stage!.implementation).toBe("agent-direct-reliable-control");
  expect(stage!.measurementBoundary).toContain("observed OS key/button state");
  expect(stage!.measurementBoundary).toContain(
    "WebSocket receive, application response and photons excluded",
  );
});

test("input adapter rejects missing or inconsistent source counts", () => {
  expect(() => importInputReport({ scenarios: inputReport().scenarios })).toThrow("counts");
  const data = inputReport();
  data.summaries["gaming.key_down_host_queue"].succeeded = 3;
  expect(() => importInputReport(data)).toThrow("counts");
});

test("one million bits over one second is one Mbps", () => {
  expect(megabitsPerSecond(125_000, 1000)).toBe(1);
  expect(megabitsPerSecond(125_000, 10)).toBe(100);
});

test("environment and tool metadata is HTML text", () => {
  const attack = '<img src=x onerror="alert(1)">';
  const html = environmentHtml({
    environment: {
      hardware: { model: attack, cpu: attack, logicalCpus: 1, memoryBytes: 1 },
      platform: attack,
      osVersion: attack,
      arch: attack,
      build: {
        profile: attack,
        features: [attack],
        bunVersion: attack,
        rustVersion: attack,
        ffmpegVersion: attack,
      },
    },
  } as RunEvidence);
  expect(html).not.toContain("<img");
  expect(html.match(/&lt;img/g)?.length).toBe(10);
});

test("desktop fixture labels name testsrc2 and simulated recovery stays simulation evidence", () => {
  const stages = parseDesktopVideoReport({
    scenarios: [
      {
        profile: "1080p",
        decode_benchmark: "videotoolbox-real-h264-testsrc2",
        measured_frames: 10,
        decode_plus_handoff_latency_ms: { mean: 2, p50: 1, p95: 3, p99: 4 },
      },
      {
        profile: "1080p",
        loss_rate: 0.1,
        completed_frames: 9,
        measured_frames: 10,
        latency_ms: { mean: 2, p50: 1, p95: 3, p99: 4 },
      },
    ],
  });
  expect(stages[0]!.workload).toContain("h264-testsrc2");
  expect(stages[0]!.measurementBoundary).not.toContain("scrolling-editor");
  expect(stages[1]!.evidenceClass).toBe("simulated-component");
  expect(stages[1]!.drops).toBe(1);
});

test("libtest must run the intended test once, including nocapture report output", () => {
  expect(inputBenchmarkRan("test result: ok. 0 passed;")).toBe(false);
  expect(inputBenchmarkRan("test other_test ... ok\ntest result: ok. 1 passed;")).toBe(false);
  expect(
    inputBenchmarkRan(
      "test input::windows_gaming_input_latency_benchmark ... input-latency-benchmark {}\nok\ntest result: ok. 1 passed;",
    ),
  ).toBe(true);
});
