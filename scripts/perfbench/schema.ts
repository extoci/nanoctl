import { quantile } from "./stats";

export const evidenceSchemaVersion = 1;

export const stages = [
  "input-delivery",
  "capture",
  "conversion",
  "encoding",
  "transport",
  "reassembly",
  "decoding",
  "presentation",
  "audio",
  "connection-setup",
] as const;
export type Stage = (typeof stages)[number];

export const evidenceClasses = [
  "production-component",
  "production-complete-path",
  "reference-component",
  "simulated-component",
  "simulated-complete-path",
] as const;
export type EvidenceClass = (typeof evidenceClasses)[number];

export type StageStatus = "measured" | "failed" | "unsupported";

export type StageEvidence = {
  id: string;
  suite?: string;
  implementation?: string;
  metric?: string;
  stage: Stage;
  status: StageStatus;
  pathType: "component" | "complete-path";
  evidenceClass: EvidenceClass;
  workload: string;
  measurementBoundary: string;
  unit: "ms" | "us" | "fps" | "kbps" | "percent" | "count";
  samples: number[];
  aggregateOnly?: boolean;
  stats?: {
    count: number;
    mean: number;
    stddev?: number;
    p50: number;
    p95: number;
    p99: number;
    max?: number;
    ci95Mean: [number, number] | null;
  };
  throughput?: { value: number; unit: "kbps" | "mbps" | "gbps" | "fps" | "operations-per-second" };
  quality?: Record<string, number | string | boolean | null>;
  attempted: number;
  failures: number;
  drops: number;
  unsupportedReason?: string;
  error?: string;
};

export type RunEvidence = {
  schemaVersion: 1;
  runId: string;
  suite: string;
  revision: {
    label: "baseline" | "candidate" | "single";
    requested: string;
    sha: string;
    worktree: string;
  };
  startedAt: string;
  finishedAt: string;
  durationMs: number;
  repetition: number;
  orderIndex: number;
  environment: {
    platform: string;
    osVersion: string;
    arch: string;
    hardware: {
      model: string;
      cpu: string;
      logicalCpus: number;
      memoryBytes: number;
    };
    drivers: Record<string, string>;
    build: {
      profile: string;
      features: string[];
      rustVersion: string | null;
      bunVersion: string;
      ffmpegVersion: string | null;
    };
  };
  clock: {
    latencyDomain: string;
    wallClockDomain: string;
    uncertaintyMs: number;
    crossDomainWarning: string;
  };
  instrumentation: {
    optIn: true;
    enabled: boolean;
    overheadPerSampleMs: number;
    overheadSamples: number;
  };
  execution: {
    expectedRepetitions?: number;
    warmupIterations: number;
    samplesRequested: number;
    samplesCompleted: number;
    failures: number;
    drops: number;
    timeouts: number;
    boundedMs: number;
    cleanup: string[];
  };
  workload: Record<string, unknown>;
  resources: {
    cpuPercent: number | null;
    rssStartBytes: number | null;
    rssEndBytes: number | null;
    rssPeakBytes: number | null;
    measurementBoundary: string;
  };
  stages: StageEvidence[];
  artifacts: { path: string; kind: string }[];
};

function finite(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

function object(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function close(actual: number, expected: number): boolean {
  return Math.abs(actual - expected) <= Math.max(0.000_001, Math.abs(expected) * 0.000_001);
}

export function validateStageEvidence(stage: unknown, label = "stage"): string[] {
  const errors: string[] = [];
  if (!object(stage)) return [`${label}: expected an object`];
  if (typeof stage.id !== "string" || stage.id.length === 0) errors.push(`${label}: missing id`);
  if (!stages.includes(stage.stage as Stage)) errors.push(`${label}: invalid stage`);
  if (!["measured", "failed", "unsupported"].includes(String(stage.status))) {
    errors.push(`${label}: invalid status`);
  }
  if (!["component", "complete-path"].includes(String(stage.pathType))) {
    errors.push(`${label}: invalid pathType`);
  }
  if (!evidenceClasses.includes(stage.evidenceClass as EvidenceClass)) {
    errors.push(`${label}: invalid evidenceClass`);
  }
  if (typeof stage.workload !== "string" || stage.workload.length === 0) {
    errors.push(`${label}: missing workload`);
  }
  if (typeof stage.measurementBoundary !== "string" || stage.measurementBoundary.length < 12) {
    errors.push(`${label}: missing measurement boundary`);
  }
  if (!Number.isSafeInteger(stage.attempted) || Number(stage.attempted) < 0) {
    errors.push(`${label}: invalid attempted count`);
  }
  if (!Number.isSafeInteger(stage.failures) || Number(stage.failures) < 0) {
    errors.push(`${label}: invalid failures count`);
  }
  if (!Number.isSafeInteger(stage.drops) || Number(stage.drops) < 0) {
    errors.push(`${label}: invalid drops count`);
  }
  if (!Array.isArray(stage.samples) || !stage.samples.every(finite)) {
    errors.push(`${label}: samples must be finite numbers`);
    return errors;
  }
  const samples = stage.samples;
  if (samples.some((sample) => sample < 0)) {
    errors.push(`${label}: negative latency/sample values are invalid`);
  }
  if (stage.status === "measured") {
    if (samples.length === 0 && stage.aggregateOnly !== true)
      errors.push(`${label}: measured evidence has no samples`);
    if (samples.length > 0 && samples.every((sample) => sample === 0)) {
      errors.push(`${label}: all-zero samples cannot prove successful zero latency`);
    }
    const count =
      stage.aggregateOnly === true && object(stage.stats)
        ? Number(stage.stats.count)
        : samples.length;
    const accounted = count + Number(stage.failures) + Number(stage.drops);
    if (accounted !== Number(stage.attempted)) {
      errors.push(`${label}: sample/failure/drop accounting must equal attempted count`);
    }
    if (Number(stage.attempted) <= 0 || accounted / Number(stage.attempted) < 0.9) {
      errors.push(`${label}: measured evidence has below 90% sample coverage`);
    }
    if (!object(stage.stats)) {
      errors.push(`${label}: measured evidence is missing statistics`);
    } else {
      const stats = stage.stats;
      for (const field of ["mean", "p50", "p95", "p99"] as const) {
        if (!finite(stats[field]) || Number(stats[field]) < 0) {
          errors.push(`${label}: invalid stats.${field}`);
        }
      }
      for (const field of ["stddev", "max"] as const) {
        if (stats[field] !== undefined && (!finite(stats[field]) || Number(stats[field]) < 0)) {
          errors.push(`${label}: invalid stats.${field}`);
        }
      }
      if (finite(stats.p50) && finite(stats.p95) && stats.p95 < stats.p50) {
        errors.push(`${label}: stats p95 is below p50`);
      }
      if (finite(stats.p95) && finite(stats.p99) && stats.p99 < stats.p95) {
        errors.push(`${label}: stats p99 is below p95`);
      }
      if (finite(stats.p99) && finite(stats.max) && stats.max! < stats.p99) {
        errors.push(`${label}: stats max is below p99`);
      }
      if (stats.ci95Mean !== null) {
        if (
          !Array.isArray(stats.ci95Mean) ||
          stats.ci95Mean.length !== 2 ||
          !stats.ci95Mean.every(finite) ||
          stats.ci95Mean[0]! > stats.ci95Mean[1]!
        ) {
          errors.push(`${label}: invalid mean confidence interval`);
        }
      }
      if (stage.aggregateOnly === true) {
        if (!Number.isSafeInteger(stats.count) || Number(stats.count) < 1) {
          errors.push(`${label}: aggregate-only stats must include a positive sample count`);
        }
        if (samples.length > 0)
          errors.push(`${label}: aggregate-only evidence cannot also contain raw samples`);
        if (
          (stage.unit === "ms" || stage.unit === "us") &&
          [stats.mean, stats.p50, stats.p95, stats.p99].some(
            (value) => !finite(value) || value <= 0,
          )
        ) {
          errors.push(`${label}: aggregate latency is zero or below the reported timer resolution`);
        }
      } else if (samples.length > 0) {
        const sorted = [...samples].sort((a, b) => a - b);
        const mean = samples.reduce((sum, sample) => sum + sample, 0) / samples.length;
        if (stats.count !== samples.length) errors.push(`${label}: stats count mismatch`);
        if (!finite(stats.mean) || !close(stats.mean, mean)) {
          errors.push(`${label}: stats mean does not match raw samples`);
        }
        for (const [field, q] of [
          ["p50", 0.5],
          ["p95", 0.95],
          ["p99", 0.99],
        ] as const) {
          if (!finite(stats[field]) || !close(stats[field], quantile(sorted, q))) {
            errors.push(`${label}: stats ${field} does not match raw samples`);
          }
        }
        if (!finite(stats.max) || !close(stats.max, sorted[sorted.length - 1]!)) {
          errors.push(`${label}: stats max does not match raw samples`);
        }
      }
    }
  } else if (stage.status === "failed") {
    if (typeof stage.error !== "string" || stage.error.length === 0) {
      errors.push(`${label}: failed evidence must explain the failure`);
    }
    if (samples.length === Number(stage.attempted) && Number(stage.attempted) > 0) {
      errors.push(`${label}: failed evidence cannot report complete successful coverage`);
    }
  } else if (stage.status === "unsupported") {
    if (typeof stage.unsupportedReason !== "string" || stage.unsupportedReason.length === 0) {
      errors.push(`${label}: unsupported evidence must explain what is unsupported`);
    }
    if (samples.length > 0) {
      errors.push(`${label}: unsupported evidence cannot contain successful samples`);
    }
  }
  return errors;
}

export function validateRunEvidence(record: unknown): string[] {
  const errors: string[] = [];
  if (!object(record)) return ["evidence: expected a JSON object"];
  if (record.schemaVersion !== evidenceSchemaVersion)
    errors.push("evidence: unsupported schemaVersion");
  for (const field of ["runId", "suite", "startedAt", "finishedAt"] as const) {
    if (typeof record[field] !== "string" || record[field] === "") {
      errors.push(`evidence: missing ${field}`);
    }
  }
  if (!object(record.revision)) errors.push("evidence: missing revision");
  else {
    for (const field of ["label", "requested", "sha", "worktree"] as const) {
      if (typeof record.revision[field] !== "string" || record.revision[field] === "") {
        errors.push(`evidence: missing revision.${field}`);
      }
    }
    if (!/^[0-9a-f]{40}$/.test(String(record.revision.sha))) {
      errors.push("evidence: revision.sha must be a full commit SHA");
    }
  }
  if (!object(record.environment)) errors.push("evidence: missing environment");
  else {
    if (!object(record.environment.hardware)) errors.push("evidence: missing hardware");
    if (!object(record.environment.build)) errors.push("evidence: missing build metadata");
  }
  if (!object(record.clock)) {
    errors.push("evidence: missing clock metadata");
  } else {
    if (!finite(record.clock.uncertaintyMs) || record.clock.uncertaintyMs < 0) {
      errors.push("evidence: invalid clock uncertainty");
    }
    if (typeof record.clock.latencyDomain !== "string" || record.clock.latencyDomain === "") {
      errors.push("evidence: missing latency clock domain");
    }
  }
  if (!object(record.instrumentation)) {
    errors.push("evidence: missing instrumentation metadata");
  } else {
    if (record.instrumentation.optIn !== true)
      errors.push("evidence: instrumentation must be opt-in");
    if (
      !finite(record.instrumentation.overheadPerSampleMs) ||
      record.instrumentation.overheadPerSampleMs < 0
    ) {
      errors.push("evidence: invalid instrumentation overhead");
    }
  }
  if (!object(record.execution)) {
    errors.push("evidence: missing execution metadata");
  } else {
    if (
      record.execution.expectedRepetitions !== undefined &&
      (!Number.isSafeInteger(record.execution.expectedRepetitions) ||
        Number(record.execution.expectedRepetitions) < 1)
    ) {
      errors.push("evidence: invalid expected repetition count");
    }
    for (const field of [
      "warmupIterations",
      "samplesRequested",
      "samplesCompleted",
      "failures",
      "drops",
      "timeouts",
      "boundedMs",
    ] as const) {
      if (!finite(record.execution[field]) || Number(record.execution[field]) < 0) {
        errors.push(`evidence: invalid execution.${field}`);
      }
    }
  }
  if (!object(record.resources)) {
    errors.push("evidence: missing resources metadata");
  } else {
    for (const field of ["cpuPercent", "rssStartBytes", "rssEndBytes", "rssPeakBytes"] as const) {
      const value = record.resources[field];
      if (value !== null && (!finite(value) || value < 0)) {
        errors.push(`evidence: invalid resources.${field}`);
      }
    }
  }
  if (!Array.isArray(record.stages) || record.stages.length === 0) {
    errors.push("evidence: stages missing");
  } else {
    const ids = new Set<string>();
    record.stages.forEach((stage, index) => {
      errors.push(...validateStageEvidence(stage, `stage ${index + 1}`));
      if (object(stage) && typeof stage.id === "string") {
        if (ids.has(stage.id)) errors.push(`stage ${index + 1}: duplicate id`);
        ids.add(stage.id);
      }
    });
  }
  return errors;
}
