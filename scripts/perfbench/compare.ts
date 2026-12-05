import type { RunEvidence, StageEvidence } from "./schema";
import { bootstrapMeanDifference, median, spread } from "./stats";

export type Claim = {
  id: string;
  source: string;
  claim: string;
  metric: string;
  measurementBoundary: string;
  workload: string;
  baseline: string;
  acceptanceRule: {
    kind: "absolute" | "comparative";
    metric: "p50" | "p95" | "p99" | "mean" | "deltaP50" | "deltaP95" | "deltaMean";
    op: "lt" | "lte" | "gt" | "gte";
    value: number;
    unit: string;
  };
  evidence: string;
  hardwareRequired: boolean;
  acceptedEvidenceClasses: StageEvidence["evidenceClass"][];
  selector: {
    stage: StageEvidence["stage"];
    workloadIncludes?: string;
    pathType?: StageEvidence["pathType"];
  };
};

export type StageComparison = {
  key: string;
  stage: StageEvidence["stage"];
  workload: string;
  pathType: StageEvidence["pathType"];
  evidenceClass: StageEvidence["evidenceClass"];
  measurementBoundary: string;
  unit: StageEvidence["unit"];
  baseline: ReturnType<typeof revisionSummary>;
  candidate: ReturnType<typeof revisionSummary>;
  deltaP50: number | null;
  deltaP95: number | null;
  deltaMean: number | null;
  meanDifferenceCi95: [number, number] | null;
  p50DifferenceCi95: [number, number] | null;
  p95DifferenceCi95: [number, number] | null;
  status: "compared" | "missing-baseline" | "missing-candidate" | "failed-or-unsupported";
};

export type ClaimResult = {
  id: string;
  status: "verified" | "failed" | "unverified";
  reason: string;
  claim: Claim;
  evidenceKeys: string[];
  measuredValue?: number;
};

function revisionSummary(stages: StageEvidence[]) {
  const measured = stages.filter((stage) => stage.status === "measured" && stage.stats);
  const metric = (field: "mean" | "p50" | "p95" | "p99") =>
    measured
      .map((stage) => stage.stats?.[field])
      .filter((value): value is number => typeof value === "number" && Number.isFinite(value));
  const means = metric("mean");
  const p50s = metric("p50");
  const p95s = metric("p95");
  const p99s = metric("p99");
  const pooled = measured.flatMap((stage) => stage.samples);
  return {
    runs: measured.length,
    failures: stages.reduce((sum, stage) => sum + stage.failures, 0),
    drops: stages.reduce((sum, stage) => sum + stage.drops, 0),
    mean: spread(means),
    p50: spread(p50s),
    p95: spread(p95s),
    p99: spread(p99s),
    pooledSamples: pooled.length,
  };
}

function keyFor(stage: StageEvidence): string {
  return [stage.id, stage.stage, stage.workload, stage.pathType].join("|");
}

export function compareRuns(runs: readonly RunEvidence[]): StageComparison[] {
  const groups = new Map<
    string,
    { baseline: StageEvidence[]; candidate: StageEvidence[]; template?: StageEvidence }
  >();
  for (const run of runs) {
    for (const stage of run.stages) {
      const key = keyFor(stage);
      const group = groups.get(key) ?? { baseline: [], candidate: [] };
      if (run.revision.label === "baseline") group.baseline.push(stage);
      if (run.revision.label === "candidate") group.candidate.push(stage);
      group.template ??= stage;
      groups.set(key, group);
    }
  }
  return [...groups.entries()]
    .map(([key, group]) => {
      const template = group.template!;
      const baseline = revisionSummary(group.baseline);
      const candidate = revisionSummary(group.candidate);
      const delta = (a: ReturnType<typeof spread>, b: ReturnType<typeof spread>) =>
        a.median === null || b.median === null ? null : a.median - b.median;
      const failed = [...group.baseline, ...group.candidate].some(
        (stage) => stage.status !== "measured",
      );
      const status =
        baseline.runs === 0
          ? "missing-baseline"
          : candidate.runs === 0
            ? "missing-candidate"
            : failed
              ? "failed-or-unsupported"
              : "compared";
      const baselineMeans = group.baseline
        .map((stage) => stage.stats?.mean)
        .filter((value): value is number => typeof value === "number");
      const candidateMeans = group.candidate
        .map((stage) => stage.stats?.mean)
        .filter((value): value is number => typeof value === "number");
      const runStats = (stages: StageEvidence[], field: "mean" | "p50" | "p95") =>
        stages
          .map((stage) => stage.stats?.[field])
          .filter((value): value is number => typeof value === "number");
      const difference = bootstrapMeanDifference(baselineMeans, candidateMeans);
      const p50Difference = bootstrapMeanDifference(
        runStats(group.baseline, "p50"),
        runStats(group.candidate, "p50"),
      );
      const p95Difference = bootstrapMeanDifference(
        runStats(group.baseline, "p95"),
        runStats(group.candidate, "p95"),
      );
      return {
        key,
        stage: template.stage,
        workload: template.workload,
        pathType: template.pathType,
        evidenceClass: template.evidenceClass,
        measurementBoundary: template.measurementBoundary,
        unit: template.unit,
        baseline,
        candidate,
        deltaP50: delta(candidate.p50, baseline.p50),
        deltaP95: delta(candidate.p95, baseline.p95),
        deltaMean: delta(candidate.mean, baseline.mean),
        meanDifferenceCi95: difference?.ci95 ?? null,
        p50DifferenceCi95: p50Difference?.ci95 ?? null,
        p95DifferenceCi95: p95Difference?.ci95 ?? null,
        status,
      } satisfies StageComparison;
    })
    .toSorted((a, b) => a.key.localeCompare(b.key));
}

function comparisonMatches(claim: Claim, comparison: StageComparison): boolean {
  if (comparison.stage !== claim.selector.stage) return false;
  if (claim.selector.pathType && comparison.pathType !== claim.selector.pathType) return false;
  if (
    claim.selector.workloadIncludes &&
    !comparison.workload.includes(claim.selector.workloadIncludes)
  ) {
    return false;
  }
  return true;
}

function pass(op: Claim["acceptanceRule"]["op"], actual: number, expected: number): boolean {
  switch (op) {
    case "lt":
      return actual < expected;
    case "lte":
      return actual <= expected;
    case "gt":
      return actual > expected;
    case "gte":
      return actual >= expected;
  }
}

function claimMetric(claim: Claim, comparison: StageComparison): number | null {
  switch (claim.acceptanceRule.metric) {
    case "p50":
      return comparison.candidate.p50.median;
    case "p95":
      return comparison.candidate.p95.median;
    case "p99":
      return comparison.candidate.p99.median;
    case "mean":
      return comparison.candidate.mean.median;
    case "deltaP50":
      return comparison.deltaP50;
    case "deltaP95":
      return comparison.deltaP95;
    case "deltaMean":
      return comparison.deltaMean;
  }
}

export function evaluateClaims(
  claims: readonly Claim[],
  comparisons: readonly StageComparison[],
): ClaimResult[] {
  return claims.map((claim) => {
    const matches = comparisons.filter((comparison) => comparisonMatches(claim, comparison));
    if (matches.length === 0) {
      return {
        id: claim.id,
        status: "unverified",
        reason: "no benchmark stage matches the claim selector",
        claim,
        evidenceKeys: [],
      } satisfies ClaimResult;
    }
    const compared = matches.filter(
      (comparison) =>
        comparison.status === "compared" &&
        comparison.baseline.p95.median !== null &&
        comparison.candidate.p95.median !== null,
    );
    if (compared.length === 0) {
      return {
        id: claim.id,
        status: "unverified",
        reason: "matching stages are missing, failed, unsupported, or lack measured p95 evidence",
        claim,
        evidenceKeys: matches.map((comparison) => comparison.key),
      } satisfies ClaimResult;
    }
    const accepted = compared.filter((comparison) =>
      claim.acceptedEvidenceClasses.includes(comparison.evidenceClass),
    );
    if (accepted.length === 0) {
      return {
        id: claim.id,
        status: "unverified",
        reason: `no measured evidence uses an accepted evidence class for this ${claim.hardwareRequired ? "hardware" : "portable"} claim`,
        claim,
        evidenceKeys: compared.map((comparison) => comparison.key),
      } satisfies ClaimResult;
    }
    compared.length = 0;
    compared.push(...accepted);
    if (claim.acceptanceRule.kind === "comparative") {
      if (
        compared.some((comparison) => comparison.baseline.runs < 2 || comparison.candidate.runs < 2)
      ) {
        return {
          id: claim.id,
          status: "unverified",
          reason: "comparative claims require at least two measured repetitions per revision",
          claim,
          evidenceKeys: compared.map((comparison) => comparison.key),
        } satisfies ClaimResult;
      }
      const intervalFor = (comparison: StageComparison) => {
        switch (claim.acceptanceRule.metric) {
          case "deltaP50":
            return comparison.p50DifferenceCi95;
          case "deltaP95":
            return comparison.p95DifferenceCi95;
          default:
            return comparison.meanDifferenceCi95;
        }
      };
      const confidenceTests = compared.map((comparison) => {
        const ci = intervalFor(comparison);
        if (!ci) return "unknown" as const;
        const threshold = claim.acceptanceRule.value;
        const accepted =
          (claim.acceptanceRule.op === "lt" && ci[1] < threshold) ||
          (claim.acceptanceRule.op === "lte" && ci[1] <= threshold) ||
          (claim.acceptanceRule.op === "gt" && ci[0] > threshold) ||
          (claim.acceptanceRule.op === "gte" && ci[0] >= threshold);
        if (accepted) return "accepted" as const;
        const rejected =
          ((claim.acceptanceRule.op === "lt" || claim.acceptanceRule.op === "lte") &&
            ci[0] > threshold) ||
          ((claim.acceptanceRule.op === "gt" || claim.acceptanceRule.op === "gte") &&
            ci[1] < threshold);
        if (rejected) return "rejected" as const;
        return "inconclusive" as const;
      });
      const values = compared
        .map((comparison) => claimMetric(claim, comparison))
        .filter((value): value is number => typeof value === "number" && Number.isFinite(value));
      const representative = values.length ? median(values)! : 0;
      if (confidenceTests.includes("inconclusive") || confidenceTests.includes("unknown")) {
        return {
          id: claim.id,
          status: "unverified",
          reason: "baseline/candidate confidence intervals cross the acceptance threshold",
          claim,
          evidenceKeys: compared.map((comparison) => comparison.key),
          measuredValue: representative,
        } satisfies ClaimResult;
      }
      if (confidenceTests.every((result) => result === "accepted")) {
        return {
          id: claim.id,
          status: "verified",
          reason: "all selected confidence intervals satisfy the comparative acceptance rule",
          claim,
          evidenceKeys: compared.map((comparison) => comparison.key),
          measuredValue: representative,
        } satisfies ClaimResult;
      }
      if (confidenceTests.every((result) => result === "rejected")) {
        return {
          id: claim.id,
          status: "failed",
          reason: "all selected confidence intervals reject the comparative acceptance rule",
          claim,
          evidenceKeys: compared.map((comparison) => comparison.key),
          measuredValue: representative,
        } satisfies ClaimResult;
      }
      return {
        id: claim.id,
        status: "unverified",
        reason: "selected stages disagree about the comparative acceptance rule",
        claim,
        evidenceKeys: compared.map((comparison) => comparison.key),
        measuredValue: representative,
      } satisfies ClaimResult;
    }
    const values = compared
      .map((comparison) => claimMetric(claim, comparison))
      .filter((value): value is number => typeof value === "number" && Number.isFinite(value));
    if (values.length === 0) {
      return {
        id: claim.id,
        status: "unverified",
        reason: "matching evidence does not contain the acceptance metric",
        claim,
        evidenceKeys: compared.map((comparison) => comparison.key),
      } satisfies ClaimResult;
    }
    const representative = median(values)!;
    const verified = pass(claim.acceptanceRule.op, representative, claim.acceptanceRule.value);
    return {
      id: claim.id,
      status: verified ? "verified" : "failed",
      reason: verified
        ? `median selected metric ${representative.toFixed(4)} ${claim.acceptanceRule.unit} satisfies ${claim.acceptanceRule.op} ${claim.acceptanceRule.value}`
        : `median selected metric ${representative.toFixed(4)} ${claim.acceptanceRule.unit} does not satisfy ${claim.acceptanceRule.op} ${claim.acceptanceRule.value}`,
      claim,
      evidenceKeys: compared.map((comparison) => comparison.key),
      measuredValue: representative,
    } satisfies ClaimResult;
  });
}

export function comparisonSummary(comparisons: readonly StageComparison[]) {
  return {
    stages: comparisons.length,
    compared: comparisons.filter((comparison) => comparison.status === "compared").length,
    missingBaseline: comparisons.filter((comparison) => comparison.status === "missing-baseline")
      .length,
    missingCandidate: comparisons.filter((comparison) => comparison.status === "missing-candidate")
      .length,
    failedOrUnsupported: comparisons.filter(
      (comparison) => comparison.status === "failed-or-unsupported",
    ).length,
  };
}
