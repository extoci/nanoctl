import { validateStageEvidence, type RunEvidence, type StageEvidence } from "./schema";
import { bootstrapMedianDifference, median, spread } from "./stats";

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
    workloadIncludes?: string; // Legacy inventory hint, never proof.
    suite?: string;
    implementation?: string;
    platform?: string;
    metric?: string;
    measurementBoundary?: string;
    workload?: string;
    pathType?: StageEvidence["pathType"];
  };
};

export type StageComparison = {
  key: string;
  suite: string;
  platform: string;
  implementation?: string;
  metric?: string;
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

function revisionSummary(stages: StageEvidence[], expectedRuns: number) {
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
    expectedRuns,
    missingRuns: Math.max(0, expectedRuns - measured.length),
    failures: stages.reduce((sum, stage) => sum + stage.failures, 0),
    drops: stages.reduce((sum, stage) => sum + stage.drops, 0),
    mean: spread(means),
    p50: spread(p50s),
    p95: spread(p95s),
    p99: spread(p99s),
    pooledSamples: pooled.length,
  };
}

function suiteFor(run: RunEvidence, stage: StageEvidence): string {
  return stage.suite ?? run.suite;
}

function keyFor(run: RunEvidence, stage: StageEvidence): string {
  return JSON.stringify([
    suiteFor(run, stage),
    run.environment.platform,
    stage.implementation,
    stage.metric,
    stage.id,
    stage.stage,
    stage.workload,
    stage.pathType,
    stage.evidenceClass,
    stage.measurementBoundary,
    stage.unit,
  ]);
}

export function compareRuns(runs: readonly RunEvidence[]): StageComparison[] {
  const groups = new Map<
    string,
    {
      baseline: StageEvidence[];
      candidate: StageEvidence[];
      template?: StageEvidence;
      run?: RunEvidence;
    }
  >();
  for (const run of runs) {
    for (const stage of run.stages) {
      const key = keyFor(run, stage);
      const group = groups.get(key) ?? { baseline: [], candidate: [] };
      if (run.revision.label === "baseline") group.baseline.push(stage);
      if (run.revision.label === "candidate") group.candidate.push(stage);
      group.template ??= stage;
      group.run ??= run;
      groups.set(key, group);
    }
  }
  return [...groups.entries()]
    .map(([key, group]) => {
      const template = group.template!;
      const delta = (a: ReturnType<typeof spread>, b: ReturnType<typeof spread>) =>
        a.median === null || b.median === null ? null : a.median - b.median;
      const suite = suiteFor(group.run!, template);
      const relevant = runs.filter(
        (run) =>
          run.environment.platform === group.run!.environment.platform &&
          (run.suite === suite || run.suite.split("+").includes(suite)),
      );
      const expectedFor = (label: "baseline" | "candidate") => {
        const side = relevant.filter((run) => run.revision.label === label);
        return Math.max(0, ...side.map((run) => run.execution.expectedRepetitions ?? side.length));
      };
      const baseline = revisionSummary(group.baseline, expectedFor("baseline"));
      const candidate = revisionSummary(group.candidate, expectedFor("candidate"));
      const complete = (label: "baseline" | "candidate") => {
        const side = relevant.filter((run) => run.revision.label === label);
        const expected = Math.max(
          0,
          ...side.map((run) => run.execution.expectedRepetitions ?? side.length),
        );
        return (
          side.length > 0 &&
          side.length === expected &&
          new Set(side.map((run) => run.repetition)).size === expected &&
          side.every((run) => {
            const matches = run.stages.filter((stage) => keyFor(run, stage) === key);
            return (
              run.execution.timeouts === 0 &&
              matches.length === 1 &&
              matches.every(
                (stage) =>
                  stage.status === "measured" &&
                  stage.failures === 0 &&
                  stage.drops === 0 &&
                  validateStageEvidence(stage).length === 0,
              )
            );
          })
        );
      };
      const failed = !complete("baseline") || !complete("candidate");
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
      const difference = bootstrapMedianDifference(baselineMeans, candidateMeans);
      const p50Difference = bootstrapMedianDifference(
        runStats(group.baseline, "p50"),
        runStats(group.candidate, "p50"),
      );
      const p95Difference = bootstrapMedianDifference(
        runStats(group.baseline, "p95"),
        runStats(group.candidate, "p95"),
      );
      return {
        key,
        suite,
        platform: group.run!.environment.platform,
        implementation: template.implementation,
        metric: template.metric,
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
  // Omitted fields and broad stage/category hints cannot prove a claim.
  for (const field of [
    "suite",
    "platform",
    "implementation",
    "metric",
    "measurementBoundary",
    "workload",
    "pathType",
  ] as const) {
    const required = claim.selector[field];
    if (
      typeof required !== "string" ||
      required.length === 0 ||
      required.includes("*") ||
      comparison[field] !== required
    )
      return false;
  }
  if (comparison.unit !== claim.acceptanceRule.unit) return false;
  if (comparison.stage !== claim.selector.stage) return false;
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
    if (compared.length !== matches.length) {
      return {
        id: claim.id,
        status: "unverified",
        reason: "matching stages are missing, failed, unsupported, or lack measured p95 evidence",
        claim,
        evidenceKeys: matches.map((comparison) => comparison.key),
      } satisfies ClaimResult;
    }
    const accepted = compared.filter(
      (comparison) =>
        claim.acceptedEvidenceClasses.includes(comparison.evidenceClass) &&
        (!claim.hardwareRequired ||
          comparison.evidenceClass === "production-component" ||
          comparison.evidenceClass === "production-complete-path"),
    );
    if (accepted.length !== compared.length) {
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
      if (
        confidenceTests.every((result) => result === "accepted") &&
        values.length === compared.length &&
        values.every((value) => pass(claim.acceptanceRule.op, value, claim.acceptanceRule.value))
      ) {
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
