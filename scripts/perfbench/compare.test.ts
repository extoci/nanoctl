import { expect, test } from "bun:test";
import { compareRuns, evaluateClaims, type Claim } from "./compare";
import type { RunEvidence, StageEvidence } from "./schema";
import { summarize } from "./stats";

function stage(options: {
  samples: number[];
  evidenceClass?: StageEvidence["evidenceClass"];
  stage?: StageEvidence["stage"];
}): StageEvidence {
  return {
    id: "stage",
    stage: options.stage ?? "encoding",
    status: "measured",
    pathType: "component",
    evidenceClass: options.evidenceClass ?? "production-component",
    workload: "gaming",
    measurementBoundary: "test boundary with explicit limits",
    unit: "ms",
    samples: options.samples,
    stats: summarize(options.samples),
    attempted: options.samples.length,
    failures: 0,
    drops: 0,
  };
}

function run(
  label: "baseline" | "candidate",
  samples: number[],
  evidenceClass?: StageEvidence["evidenceClass"],
): RunEvidence {
  return {
    schemaVersion: 1,
    runId: label,
    suite: "test",
    revision: { label, requested: label, sha: "0".repeat(40), worktree: "/tmp" },
    startedAt: "",
    finishedAt: "",
    durationMs: 1,
    repetition: 1,
    orderIndex: 0,
    environment: {
      platform: "test",
      osVersion: "test",
      arch: "test",
      hardware: { model: "test", cpu: "test", logicalCpus: 1, memoryBytes: 1 },
      drivers: {},
      build: {
        profile: "test",
        features: [],
        rustVersion: null,
        bunVersion: "test",
        ffmpegVersion: null,
      },
    },
    clock: {
      latencyDomain: "test",
      wallClockDomain: "test",
      uncertaintyMs: 0,
      crossDomainWarning: "test",
    },
    instrumentation: { optIn: true, enabled: true, overheadPerSampleMs: 0, overheadSamples: 1 },
    execution: {
      warmupIterations: 0,
      samplesRequested: samples.length,
      samplesCompleted: samples.length,
      failures: 0,
      drops: 0,
      timeouts: 0,
      boundedMs: 1,
      cleanup: [],
    },
    workload: {},
    resources: {
      cpuPercent: null,
      rssStartBytes: null,
      rssEndBytes: null,
      rssPeakBytes: null,
      measurementBoundary: "test",
    },
    stages: [stage({ samples, evidenceClass })],
    artifacts: [],
  };
}

const claim = (overrides: Partial<Claim> = {}): Claim => ({
  id: "claim",
  source: "test",
  claim: "test claim",
  metric: "latency",
  measurementBoundary: "test",
  workload: "test",
  baseline: "test baseline",
  acceptanceRule: { kind: "comparative", metric: "deltaP95", op: "lt", value: 0, unit: "ms" },
  evidence: "test",
  hardwareRequired: true,
  acceptedEvidenceClasses: ["production-component"],
  selector: { stage: "encoding" },
  ...overrides,
});

test("compares baseline and candidate with repeated-run variation", () => {
  const comparisons = compareRuns([
    run("baseline", [10, 11, 12]),
    run("baseline", [10, 11, 12]),
    run("candidate", [7, 8, 9]),
    run("candidate", [7, 8, 9]),
  ]);
  expect(comparisons).toHaveLength(1);
  expect(comparisons[0]!.status).toBe("compared");
  expect(comparisons[0]!.deltaP95).toBeLessThan(0);
  expect(comparisons[0]!.baseline.p95.median).toBe(12);
  expect(comparisons[0]!.candidate.p95.median).toBe(9);
});

test("production improvement verifies a comparative hardware claim", () => {
  const comparisons = compareRuns([
    run("baseline", [10, 11, 12]),
    run("baseline", [10, 11, 12]),
    run("candidate", [7, 8, 9]),
    run("candidate", [7, 8, 9]),
  ]);
  const [result] = evaluateClaims([claim()], comparisons);
  expect(result!.status).toBe("verified");
});

test("simulation can never verify a hardware claim", () => {
  const comparisons = compareRuns([
    run("baseline", [10, 11, 12], "simulated-component"),
    run("baseline", [10, 11, 12], "simulated-component"),
    run("candidate", [7, 8, 9], "simulated-component"),
    run("candidate", [7, 8, 9], "simulated-component"),
  ]);
  const [result] = evaluateClaims([claim()], comparisons);
  expect(result!.status).toBe("unverified");
  expect(result!.reason).toContain("hardware");
});

test("an acceptance rule violation is failed rather than unverified", () => {
  const comparisons = compareRuns([
    run("baseline", [7, 8, 9]),
    run("baseline", [7, 8, 9]),
    run("candidate", [10, 11, 12]),
    run("candidate", [10, 11, 12]),
  ]);
  const [result] = evaluateClaims([claim()], comparisons);
  expect(result!.status).toBe("failed");
});

test("missing evidence is unverified", () => {
  const [result] = evaluateClaims([claim()], []);
  expect(result!.status).toBe("unverified");
});
