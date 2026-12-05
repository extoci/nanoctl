import { expect, test } from "bun:test";
import { summarize } from "./stats";
import {
  validateRunEvidence,
  validateStageEvidence,
  type RunEvidence,
  type StageEvidence,
} from "./schema";

function stage(samples = [1, 2, 3, 4, 5]): StageEvidence {
  return {
    id: "transport-test",
    stage: "transport",
    status: "measured",
    pathType: "component",
    evidenceClass: "simulated-component",
    workload: "gaming-1080p60",
    measurementBoundary: "test boundary with explicit start and end",
    unit: "ms",
    samples,
    stats: summarize(samples),
    attempted: samples.length,
    failures: 0,
    drops: 0,
  };
}

function evidence(): RunEvidence {
  return {
    schemaVersion: 1,
    runId: "test-run",
    suite: "synthetic",
    revision: {
      label: "baseline",
      requested: "HEAD",
      sha: "0".repeat(40),
      worktree: "/repo",
    },
    startedAt: new Date(0).toISOString(),
    finishedAt: new Date(1000).toISOString(),
    durationMs: 1000,
    repetition: 1,
    orderIndex: 0,
    environment: {
      platform: "darwin",
      osVersion: "test OS",
      arch: "arm64",
      hardware: { model: "test", cpu: "test", logicalCpus: 8, memoryBytes: 1 },
      drivers: {},
      build: {
        profile: "release",
        features: [],
        rustVersion: null,
        bunVersion: "test",
        ffmpegVersion: null,
      },
    },
    clock: {
      latencyDomain: "test monotonic",
      wallClockDomain: "test wall",
      uncertaintyMs: 0.001,
      crossDomainWarning: "none",
    },
    instrumentation: {
      optIn: true,
      enabled: true,
      overheadPerSampleMs: 0.001,
      overheadSamples: 10,
    },
    execution: {
      warmupIterations: 1,
      samplesRequested: 5,
      samplesCompleted: 5,
      failures: 0,
      drops: 0,
      timeouts: 0,
      boundedMs: 1000,
      cleanup: [],
    },
    workload: {},
    resources: {
      cpuPercent: 1,
      rssStartBytes: 1,
      rssEndBytes: 1,
      rssPeakBytes: 1,
      measurementBoundary: "test",
    },
    stages: [stage()],
    artifacts: [],
  };
}

test("accepts internally consistent machine-readable evidence", () => {
  expect(validateRunEvidence(evidence())).toEqual([]);
});

test("rejects missing samples instead of treating them as success", () => {
  const invalid = stage();
  invalid.samples = [];
  invalid.stats = undefined;
  invalid.attempted = 5;
  const errors = validateStageEvidence(invalid).join("\n");
  expect(errors).toContain("no samples");
});

test("rejects all-zero successful latency samples", () => {
  const invalid = stage([0, 0, 0, 0, 0]);
  expect(validateStageEvidence(invalid).join("\n")).toContain("all-zero");
});

test("rejects percentile tampering", () => {
  const invalid = stage();
  invalid.stats!.p95 = invalid.stats!.p50;
  expect(validateStageEvidence(invalid).join("\n")).toContain("p95 does not match");
});

test("rejects low sample coverage caused by missing or failed delivery", () => {
  const invalid = stage([1, 2, 3]);
  invalid.attempted = 10;
  invalid.failures = 0;
  expect(validateStageEvidence(invalid).join("\n")).toContain("below 90%");
});

test("explicit failures and drops do not fabricate successful sample coverage", () => {
  const failed = stage([1, 2, 3]);
  failed.attempted = 10;
  failed.failures = 7;
  expect(validateStageEvidence(failed)).toEqual([]);

  const dropped = stage([1, 2, 3]);
  dropped.attempted = 10;
  dropped.drops = 7;
  expect(validateStageEvidence(dropped)).toEqual([]);
});

test("unsupported hardware cannot carry successful samples", () => {
  const invalid = stage();
  invalid.status = "unsupported";
  invalid.unsupportedReason = "hardware absent";
  expect(validateStageEvidence(invalid).join("\n")).toContain(
    "unsupported evidence cannot contain",
  );
});

test("failed evidence cannot report complete successful coverage", () => {
  const invalid = stage();
  invalid.status = "failed";
  invalid.error = "timeout";
  invalid.stats = undefined;
  expect(validateStageEvidence(invalid).join("\n")).toContain("complete successful coverage");
});

test("aggregate-only production output is allowed without inventing raw samples", () => {
  const aggregate = stage();
  aggregate.samples = [];
  aggregate.aggregateOnly = true;
  aggregate.stats = { count: 10, mean: 2, p50: 1, p95: 4, p99: 5, ci95Mean: null };
  aggregate.attempted = 10;
  expect(validateStageEvidence(aggregate)).toEqual([]);
});

test("aggregate evidence must reconcile sample, failure and drop counts", () => {
  const aggregate = {
    ...stage(),
    samples: [],
    aggregateOnly: true,
    stats: { count: 10, mean: 2, p50: 1, p95: 4, p99: 5, ci95Mean: null },
    attempted: 10,
  };
  for (const changes of [{ attempted: 9 }, { failures: 1 }, { drops: 1 }, { attempted: 20 }]) {
    expect(validateStageEvidence({ ...aggregate, ...changes }).join("\n")).toContain("accounting");
  }
  for (const value of [0, -1, NaN, Infinity]) {
    expect(
      validateStageEvidence({
        ...aggregate,
        stats: { ...aggregate.stats, mean: value, p50: value, p95: value, p99: value },
      }).length,
    ).toBeGreaterThan(0);
  }
});
