import type { SuiteCaseResult, SuiteRunReport } from "./profiles.ts";

export interface RegressionThresholds {
  /** Max allowed relative increase in e2e p99 latency (e.g. 0.10 = +10%). */
  maxLatencyP99RelIncrease: number;
  /** Absolute floor (ms) below which latency jitter is ignored. */
  minLatencyP99AbsMs: number;
  /** Max allowed drop in worst-5% SSIM. */
  maxSsimP05Drop: number;
  /** Max allowed drop in worst-5% PSNR (dB). */
  maxPsnrP05DropDb: number;
  /** Max allowed relative drop in delivered FPS. */
  maxFpsRelDrop: number;
  /** Max allowed additional >50ms stalls per run. */
  maxExtraStalls50ms: number;
}

export const DEFAULT_THRESHOLDS: RegressionThresholds = {
  maxLatencyP99RelIncrease: 0.12,
  minLatencyP99AbsMs: 5.0,
  maxSsimP05Drop: 0.015,
  maxPsnrP05DropDb: 1.0,
  maxFpsRelDrop: 0.05,
  maxExtraStalls50ms: 2,
};

export interface MetricSummary {
  e2eP50Ms: number | null;
  e2eP99Ms: number | null;
  ssimP50: number | null;
  ssimP05: number | null;
  psnrP50Db: number | null;
  psnrP05Db: number | null;
  wireMbps: number;
  deliveredFps: number;
  stalls50ms: number;
  keyframes: number;
  cpuPercent: number | null;
  peakRssMb: number | null;
}

export interface CellComparison {
  key: string;
  caseId: string;
  profile: string;
  baseline: MetricSummary;
  candidate: MetricSummary;
  regressions: string[];
  wins: string[];
}

export interface ComparisonReport {
  passed: boolean;
  baselineLabel: string;
  candidateLabel: string;
  cells: CellComparison[];
}

function median(values: number[]): number | null {
  if (values.length === 0) return null;
  const sorted = [...values].sort((a, b) => a - b);
  const mid = Math.floor(sorted.length / 2);
  if (sorted.length % 2 === 1) return sorted[mid] ?? null;
  return ((sorted[mid - 1] ?? 0) + (sorted[mid] ?? 0)) / 2;
}

function medianOrNull(values: Array<number | null | undefined>): number | null {
  const present = values.filter((v): v is number => typeof v === "number" && Number.isFinite(v));
  return median(present);
}

export function summarizeCellRuns(runs: SuiteCaseResult[]): MetricSummary {
  return {
    e2eP50Ms: medianOrNull(runs.map((r) => r.report.latency.e2e_ms.p50)),
    e2eP99Ms: medianOrNull(runs.map((r) => r.report.latency.e2e_ms.p99)),
    ssimP50: medianOrNull(runs.map((r) => r.report.quality.ssim.p50)),
    ssimP05: medianOrNull(runs.map((r) => r.report.quality.ssim.p05)),
    psnrP50Db: medianOrNull(runs.map((r) => r.report.quality.psnr_db.p50)),
    psnrP05Db: medianOrNull(runs.map((r) => r.report.quality.psnr_db.p05)),
    wireMbps: median(runs.map((r) => r.report.bitrate.wire_mbps_avg)) ?? 0,
    deliveredFps: median(runs.map((r) => r.report.delivery.delivered_fps)) ?? 0,
    stalls50ms: Math.round(median(runs.map((r) => r.report.delivery.stalls_gt_50ms)) ?? 0),
    keyframes: Math.round(median(runs.map((r) => r.report.delivery.keyframes_received)) ?? 0),
    cpuPercent: medianOrNull(runs.map((r) => r.report.resources.process_cpu_percent)),
    peakRssMb: medianOrNull(runs.map((r) => r.report.resources.peak_rss_mb)),
  };
}

function groupByKey(reports: SuiteRunReport[]): Map<string, SuiteCaseResult[]> {
  const map = new Map<string, SuiteCaseResult[]>();
  for (const report of reports) {
    for (const item of report.results) {
      const key = `${item.caseId}::${item.profile}`;
      const list = map.get(key) ?? [];
      list.push(item);
      map.set(key, list);
    }
  }
  return map;
}

export function compareSuiteRuns(
  baselineRuns: SuiteRunReport[],
  candidateRuns: SuiteRunReport[],
  thresholds: RegressionThresholds = DEFAULT_THRESHOLDS,
): ComparisonReport {
  const baseMap = groupByKey(baselineRuns);
  const candMap = groupByKey(candidateRuns);
  const keys = [...new Set([...baseMap.keys(), ...candMap.keys()])].sort();

  const cells: CellComparison[] = [];
  for (const key of keys) {
    const bList = baseMap.get(key);
    const cList = candMap.get(key);
    if (!bList || !cList || bList.length === 0 || cList.length === 0) continue;

    const baseline = summarizeCellRuns(bList);
    const candidate = summarizeCellRuns(cList);
    const regressions: string[] = [];
    const wins: string[] = [];

    if (baseline.e2eP99Ms !== null && candidate.e2eP99Ms !== null) {
      const diff = candidate.e2eP99Ms - baseline.e2eP99Ms;
      const limit = Math.max(
        thresholds.minLatencyP99AbsMs,
        baseline.e2eP99Ms * thresholds.maxLatencyP99RelIncrease,
      );
      if (diff > limit) {
        regressions.push(`p99 +${diff.toFixed(1)}ms`);
      } else if (diff < -limit) {
        wins.push(`p99 ${diff.toFixed(1)}ms`);
      }
    }

    if (baseline.ssimP05 !== null && candidate.ssimP05 !== null) {
      const drop = baseline.ssimP05 - candidate.ssimP05;
      if (drop > thresholds.maxSsimP05Drop) {
        regressions.push(`ssim_p05 -${drop.toFixed(4)}`);
      } else if (drop < -thresholds.maxSsimP05Drop) {
        wins.push(`ssim_p05 +${(-drop).toFixed(4)}`);
      }
    }

    if (baseline.psnrP05Db !== null && candidate.psnrP05Db !== null) {
      const drop = baseline.psnrP05Db - candidate.psnrP05Db;
      if (drop > thresholds.maxPsnrP05DropDb) {
        regressions.push(`psnr_p05 -${drop.toFixed(2)}dB`);
      } else if (drop < -thresholds.maxPsnrP05DropDb) {
        wins.push(`psnr_p05 +${(-drop).toFixed(2)}dB`);
      }
    }

    if (baseline.deliveredFps > 1) {
      const relDrop = (baseline.deliveredFps - candidate.deliveredFps) / baseline.deliveredFps;
      if (relDrop > thresholds.maxFpsRelDrop) {
        regressions.push(`fps -${(relDrop * 100).toFixed(1)}%`);
      } else if (relDrop < -thresholds.maxFpsRelDrop) {
        wins.push(`fps +${(-relDrop * 100).toFixed(1)}%`);
      }
    }

    if (candidate.stalls50ms - baseline.stalls50ms > thresholds.maxExtraStalls50ms) {
      regressions.push(`stalls +${candidate.stalls50ms - baseline.stalls50ms}`);
    }

    if (baseline.wireMbps > 0.05) {
      const relBw = (candidate.wireMbps - baseline.wireMbps) / baseline.wireMbps;
      if (relBw <= -0.1 && regressions.length === 0) {
        wins.push(`wire ${(relBw * 100).toFixed(0)}%`);
      }
    }

    cells.push({
      key,
      caseId: bList[0]!.caseId,
      profile: bList[0]!.profile,
      baseline,
      candidate,
      regressions,
      wins,
    });
  }

  return {
    passed: cells.length > 0 && cells.every((c) => c.regressions.length === 0),
    baselineLabel: baselineRuns[0]?.label ?? "baseline",
    candidateLabel: candidateRuns[0]?.label ?? "candidate",
    cells,
  };
}

function fmtDelta(base: number | null, cand: number | null, digits: number, unit = ""): string {
  if (base === null || cand === null) return "n/a";
  const d = cand - base;
  const sign = d > 0 ? "+" : "";
  return `${cand.toFixed(digits)}${unit} (${sign}${d.toFixed(digits)})`;
}

export function formatComparisonMarkdown(comparison: ComparisonReport): string {
  const lines: string[] = [];
  const badge = comparison.passed ? "PASS" : "REGRESSION";
  lines.push(
    `## Benchmark Diff [${badge}]: ${comparison.baselineLabel} -> ${comparison.candidateLabel}`,
  );
  lines.push("");
  lines.push(
    "| Case | Net | e2e p50/p99 | SSIM p05 | PSNR p05 | Wire Mbps | FPS | Stalls | CPU% | Status |",
  );
  lines.push("| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |");

  for (const cell of comparison.cells) {
    const b = cell.baseline;
    const c = cell.candidate;
    const lat =
      b.e2eP50Ms !== null && c.e2eP50Ms !== null && b.e2eP99Ms !== null && c.e2eP99Ms !== null
        ? `${c.e2eP50Ms.toFixed(1)}/${c.e2eP99Ms.toFixed(1)}ms (${c.e2eP99Ms - b.e2eP99Ms >= 0 ? "+" : ""}${(c.e2eP99Ms - b.e2eP99Ms).toFixed(1)})`
        : "n/a";
    const ssim = fmtDelta(b.ssimP05, c.ssimP05, 4);
    const psnr = fmtDelta(b.psnrP05Db, c.psnrP05Db, 1, "dB");
    const wire = fmtDelta(b.wireMbps, c.wireMbps, 2);
    const fps = fmtDelta(b.deliveredFps, c.deliveredFps, 1);
    const stalls = `${c.stalls50ms} (${c.stalls50ms - b.stalls50ms >= 0 ? "+" : ""}${c.stalls50ms - b.stalls50ms})`;
    const cpu = fmtDelta(b.cpuPercent, c.cpuPercent, 1);
    const status =
      cell.regressions.length > 0
        ? `FAIL: ${cell.regressions.join(", ")}`
        : cell.wins.length > 0
          ? `WIN: ${cell.wins.join(", ")}`
          : "OK";
    lines.push(
      `| ${cell.caseId} | ${cell.profile} | ${lat} | ${ssim} | ${psnr} | ${wire} | ${fps} | ${stalls} | ${cpu} | ${status} |`,
    );
  }
  return lines.join("\n");
}
