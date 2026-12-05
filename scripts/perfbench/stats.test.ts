import { expect, test } from "bun:test";
import { bootstrapMeanDifference, median, spread, summarize } from "./stats";

test("summarize computes percentiles and a mean confidence interval", () => {
  const stats = summarize([4, 1, 2, 3, 5]);
  expect(stats.count).toBe(5);
  expect(stats.mean).toBe(3);
  expect(stats.p50).toBe(3);
  expect(stats.p95).toBe(5);
  expect(stats.p99).toBe(5);
  expect(stats.max).toBe(5);
  expect(stats.ci95Mean[0]).toBeLessThan(stats.mean);
  expect(stats.ci95Mean[1]).toBeGreaterThan(stats.mean);
});

test("spread reports repeated-run variation", () => {
  expect(median([3, 1, 2])).toBe(2);
  const result = spread([3, 1, 2, 4]);
  expect(result.median).toBe(2.5);
  expect(result.min).toBe(1);
  expect(result.max).toBe(4);
});

test("bootstrap mean difference is deterministic and signed candidate minus baseline", () => {
  const result = bootstrapMeanDifference([10, 11, 9], [8, 8, 9], 100, 42)!;
  expect(result.meanDifference).toBeCloseTo(-1.666, 2);
  expect(result.ci95[0]).toBeLessThanOrEqual(result.ci95[1]);
  const again = bootstrapMeanDifference([10, 11, 9], [8, 8, 9], 100, 42)!;
  expect(again).toEqual(result);
});
