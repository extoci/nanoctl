import { expect, test } from "bun:test";
import { repairFrame } from "../crates/nanoctl-agent/src/web_viewer/fec.js";

// Four fragments including a one-byte tail. Independent GF(256) test vectors
// for the host's three parity rows, including the protected length prefix.
const parts = [[0, 0, 1, 101], [136, 132, 42, 255], [78, 125, 1, 2], [77]].map((row) =>
  Uint8Array.from(row),
);
const parity = [
  [42, 0, 167, 56, 215, 134],
  [31, 0, 197, 135, 146, 1],
  [100, 0, 203, 255, 67, 168],
].map((row) => Uint8Array.from(row));

test("web viewer reconstructs any recoverable mix of missing data and parity", () => {
  for (let mask = 1; mask < 16; mask++) {
    for (let lost = 0; lost < 8; lost++) {
      const remaining = parts.map((part, index) => (mask & (1 << index) ? undefined : part));
      const frame = {
        parts: remaining.slice(),
        count: remaining.filter(Boolean).length,
        size: remaining.reduce((size, part) => size + (part?.length ?? 0), 0),
        parityCount: 3,
        parity: new Map([...parity.entries()].filter(([index]) => !(lost & (1 << index)))),
      };
      const possible = frame.count + frame.parity.size >= parts.length;
      expect(repairFrame(frame)).toBe(possible);
      expect(frame.parts).toEqual(possible ? parts : remaining);
      if (possible) expect(frame.size).toBe(13);
    }
  }
});
