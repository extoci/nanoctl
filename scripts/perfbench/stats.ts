export type Distribution = {
  count: number;
  mean: number;
  stddev: number;
  p50: number;
  p95: number;
  p99: number;
  max: number;
  ci95Mean: [number, number];
};

export function finiteSamples(values: readonly unknown[]): values is number[] {
  return values.every((value) => typeof value === "number" && Number.isFinite(value));
}

export function quantile(sorted: readonly number[], q: number): number {
  if (sorted.length === 0) throw new Error("cannot take a quantile of no samples");
  return sorted[Math.ceil(sorted.length * q) - 1]!;
}

export function summarize(values: readonly number[]): Distribution {
  if (values.length === 0) throw new Error("cannot summarize no samples");
  if (!finiteSamples(values)) throw new Error("samples must be finite numbers");
  const sorted = [...values].sort((a, b) => a - b);
  const mean = values.reduce((sum, value) => sum + value, 0) / values.length;
  const variance =
    values.length < 2
      ? 0
      : values.reduce((sum, value) => sum + (value - mean) ** 2, 0) / (values.length - 1);
  const stddev = Math.sqrt(variance);
  const halfWidth = values.length < 2 ? 0 : (1.96 * stddev) / Math.sqrt(values.length);
  return {
    count: values.length,
    mean,
    stddev,
    p50: quantile(sorted, 0.5),
    p95: quantile(sorted, 0.95),
    p99: quantile(sorted, 0.99),
    max: sorted[sorted.length - 1]!,
    ci95Mean: [mean - halfWidth, mean + halfWidth],
  };
}

export function median(values: readonly number[]): number | null {
  const sorted = values.filter(Number.isFinite).toSorted((a, b) => a - b);
  if (sorted.length === 0) return null;
  return (
    (sorted[Math.floor((sorted.length - 1) / 2)]! + sorted[Math.floor(sorted.length / 2)]!) / 2
  );
}

export function spread(values: readonly number[]): {
  count: number;
  median: number | null;
  min: number | null;
  max: number | null;
  ci95Median: [number, number] | null;
} {
  const sorted = values.filter(Number.isFinite).toSorted((a, b) => a - b);
  const med = median(sorted);
  if (sorted.length === 0 || med === null) {
    return { count: 0, median: null, min: null, max: null, ci95Median: null };
  }
  // Distribution-free sign-test interval around the median. With very few
  // repeats this is intentionally wide or absent rather than fake precision.
  const lowIndex = Math.max(0, Math.floor((sorted.length - 1.96 * Math.sqrt(sorted.length)) / 2));
  const highIndex = Math.min(
    sorted.length - 1,
    Math.ceil((sorted.length - 1 + 1.96 * Math.sqrt(sorted.length)) / 2),
  );
  return {
    count: sorted.length,
    median: med,
    min: sorted[0]!,
    max: sorted[sorted.length - 1]!,
    ci95Median: sorted.length >= 3 ? [sorted[lowIndex]!, sorted[highIndex]!] : null,
  };
}

function lcg(seed: number): () => number {
  let state = seed >>> 0;
  return () => {
    state = (Math.imul(state, 1_664_525) + 1_013_904_223) >>> 0;
    return state / 0x1_0000_0000;
  };
}

export function bootstrapMeanDifference(
  baseline: readonly number[],
  candidate: readonly number[],
  iterations = 1_000,
  seed = 0x5eed,
): { meanDifference: number; ci95: [number, number] } | null {
  if (baseline.length === 0 || candidate.length === 0) return null;
  const random = lcg(seed);
  const differences: number[] = [];
  const mean = (values: readonly number[]) =>
    values.reduce((sum, value) => sum + value, 0) / values.length;
  const observed = mean(candidate) - mean(baseline);
  for (let index = 0; index < iterations; index += 1) {
    const b = mean(
      Array.from(
        { length: baseline.length },
        () => baseline[Math.floor(random() * baseline.length)]!,
      ),
    );
    const c = mean(
      Array.from(
        { length: candidate.length },
        () => candidate[Math.floor(random() * candidate.length)]!,
      ),
    );
    differences.push(c - b);
  }
  differences.sort((a, b) => a - b);
  return {
    meanDifference: observed,
    ci95: [quantile(differences, 0.025), quantile(differences, 0.975)],
  };
}

// Use the same median-of-runs estimator as the displayed comparison.
export function bootstrapMedianDifference(
  baseline: readonly number[],
  candidate: readonly number[],
  iterations = 1000,
  seed = 0x5eed,
): { difference: number; ci95: [number, number] } | null {
  if (!baseline.length || !candidate.length) return null;
  const random = lcg(seed);
  const resampleMedian = (values: readonly number[]) =>
    median(
      Array.from({ length: values.length }, () => values[Math.floor(random() * values.length)]!),
    )!;
  const differences = Array.from(
    { length: iterations },
    () => resampleMedian(candidate) - resampleMedian(baseline),
  );
  differences.sort((a, b) => a - b);
  return {
    difference: median(candidate)! - median(baseline)!,
    ci95: [quantile(differences, 0.025), quantile(differences, 0.975)],
  };
}
