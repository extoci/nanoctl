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
    implementation: "test-encoder",
    metric: "encode-latency",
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

let sequence = 0;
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
    repetition: ++sequence,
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
  selector: {
    stage: "encoding",
    pathType: "component",
    suite: "test",
    platform: "test",
    implementation: "test-encoder",
    metric: "encode-latency",
    measurementBoundary: "test boundary with explicit limits",
    workload: "gaming",
  },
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

test("a timeout under a different stage ID blocks all affected repetitions", () => {
  const runs = [
    run("baseline", [10]),
    run("baseline", [10]),
    run("baseline", [10]),
    run("candidate", [2]),
    run("candidate", [2]),
    run("candidate", [2]),
  ];
  const failed = runs.at(-1)!;
  failed.execution.timeouts = 1;
  failed.stages = [
    {
      ...failed.stages[0]!,
      id: "entire-suite-failed",
      status: "failed",
      samples: [],
      stats: undefined,
      attempted: 1,
      failures: 1,
      error: "timed out",
    },
  ];
  const result = evaluateClaims([claim()], compareRuns(runs))[0]!;
  expect(result.status).toBe("unverified");
});

test("missing expected repetitions and duplicate repetition IDs block verification", () => {
  const runs = [
    run("baseline", [10]),
    run("baseline", [10]),
    run("candidate", [2]),
    run("candidate", [2]),
  ];
  for (const row of runs) row.execution.expectedRepetitions = 3;
  expect(evaluateClaims([claim()], compareRuns(runs))[0]!.status).toBe("unverified");
  for (const row of runs) {
    row.execution.expectedRepetitions = 2;
    row.repetition = 1;
  }
  expect(evaluateClaims([claim()], compareRuns(runs))[0]!.status).toBe("unverified");
});

test("claim identity requires suite, implementation, platform, metric, boundary and workload", () => {
  const comparisons = compareRuns([
    run("baseline", [10]),
    run("baseline", [10]),
    run("candidate", [2]),
    run("candidate", [2]),
  ]);
  for (const field of [
    "suite",
    "implementation",
    "platform",
    "metric",
    "measurementBoundary",
    "workload",
    "pathType",
  ] as const) {
    for (const invalid of [undefined, "*", "another-path"]) {
      const spec = claim();
      Object.assign(spec.selector, { [field]: invalid });
      expect(evaluateClaims([spec], comparisons)[0]!.status).toBe("unverified");
    }
  }
});

test("desktop decoder evidence cannot verify an iOS claim or a socket claim", () => {
  const runs = [
    run("baseline", [10]),
    run("baseline", [10]),
    run("candidate", [2]),
    run("candidate", [2]),
  ];
  for (const row of runs) {
    row.suite = "desktop-video";
    row.environment.platform = "darwin";
  }
  const spec = claim();
  spec.selector.platform = "ios";
  spec.selector.suite = "ios-video";
  expect(evaluateClaims([spec], compareRuns(runs))[0]!.status).toBe("unverified");
  spec.selector.suite = "rust-transport";
  spec.selector.implementation = "udp-socket-qos";
  expect(evaluateClaims([spec], compareRuns(runs))[0]!.status).toBe("unverified");
});

test("median regression cannot verify an improvement because of a mean interval", () => {
  const runs = [
    ...Array.from({ length: 12 }, () => run("baseline", [1])),
    ...Array.from({ length: 8 }, () => run("baseline", [100])),
    ...Array.from({ length: 20 }, () => run("candidate", [2])),
  ];
  const comparisons = compareRuns(runs);
  expect(comparisons[0]!.deltaP95).toBe(1);
  expect(evaluateClaims([claim()], comparisons)[0]!.status).not.toBe("verified");
});

test("reference and simulation cannot verify hardware even if mistakenly accepted by the claim", () => {
  for (const evidenceClass of [
    "reference-component",
    "simulated-component",
    "simulated-complete-path",
  ] as const) {
    const runs = [
      run("baseline", [10], evidenceClass),
      run("baseline", [10], evidenceClass),
      run("candidate", [2], evidenceClass),
      run("candidate", [2], evidenceClass),
    ];
    expect(
      evaluateClaims([claim({ acceptedEvidenceClasses: [evidenceClass] })], compareRuns(runs))[0]!
        .status,
    ).toBe("unverified");
  }
});
