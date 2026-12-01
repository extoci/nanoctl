import { describe, expect, test } from "bun:test";
import { clampNormalizedCoordinate } from "../src";

describe("coordinates", () => {
  test("clamps invalid and out-of-range coordinates", () => {
    expect(clampNormalizedCoordinate(-1)).toBe(0);
    expect(clampNormalizedCoordinate(0.4)).toBe(0.4);
    expect(clampNormalizedCoordinate(2)).toBe(1);
    expect(clampNormalizedCoordinate(Number.NaN)).toBe(0);
  });
});
