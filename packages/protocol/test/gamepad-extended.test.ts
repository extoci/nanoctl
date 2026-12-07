import { describe, expect, test } from "bun:test";
import {
  decodeGamepadExtendedInput,
  decodeGamepadFeedback,
  encodeGamepadExtendedInput,
  encodeGamepadFeedback,
  type GamepadExtendedInput,
  type GamepadFeedback,
} from "../src";
import vectors from "./gamepad-extended-vectors.json";

function bytes(hex: string): number[] {
  return [...(hex.match(/../g) ?? [])].map((byte) => Number.parseInt(byte, 16));
}

function payload(value: { payloadHex?: string }): Uint8Array | undefined {
  return value.payloadHex ? new Uint8Array(bytes(value.payloadHex)) : undefined;
}

describe("extended gamepad golden vectors", () => {
  test("viewer-to-host messages encode and decode identically in TypeScript", () => {
    for (const vector of Object.values(vectors.inputs)) {
      const value = vector.value as GamepadExtendedInput;
      const encoded = encodeGamepadExtendedInput(value);
      expect(encoded).not.toBeNull();
      expect([...new Uint8Array(encoded!)]).toEqual(bytes(vector.hex));
      expect(decodeGamepadExtendedInput(new Uint8Array(bytes(vector.hex)))).toEqual(value);
    }
  });

  test("host feedback messages encode and decode identically in TypeScript", () => {
    for (const vector of Object.values(vectors.feedback)) {
      const decodedPayload = payload(vector.value);
      const value = {
        ...vector.value,
        ...(decodedPayload ? { payload: decodedPayload } : {}),
      } as GamepadFeedback;
      const encoded = encodeGamepadFeedback(value);
      expect(encoded).not.toBeNull();
      expect([...new Uint8Array(encoded!)]).toEqual(bytes(vector.hex));
      const decoded = decodeGamepadFeedback(new Uint8Array(bytes(vector.hex)));
      expect(decoded).toMatchObject({
        type: vector.value.type,
        slot: vector.value.slot,
      });
      if (decodedPayload)
        expect([...(decoded as { payload: Uint8Array }).payload]).toEqual([...decodedPayload]);
    }
  });

  test("rejects malformed input and feedback messages", () => {
    expect(decodeGamepadExtendedInput([15, 4, 3, 2, 0, 0])).toBeNull();
    expect(decodeGamepadExtendedInput([16, 0, 2, 1, 0, 0, 0, 0])).toBeNull();
    expect(
      decodeGamepadExtendedInput([17, 0, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
    ).toBeNull();
    expect(decodeGamepadExtendedInput([18, 0, 2, 101])).toBeNull();
    expect(decodeGamepadFeedback([19, 1, 0, 5, 0, 0, 0, 0, 0])).toBeNull();
    expect(decodeGamepadFeedback([19, 3, 0, 2, 0, 0])).toBeNull();
    expect(decodeGamepadFeedback([19, 4, 0, 3, 9, 0, 0])).toBeNull();
    expect(decodeGamepadFeedback([19, 5, 0, 0])).toBeNull();
    expect(decodeGamepadFeedback([19, 99, 0, 65, ...Array(65).fill(0)])).toBeNull();
  });

  test("round-trips dualSense emulation mode and HD haptics/speaker capabilities", () => {
    const arrival: GamepadExtendedInput = {
      type: "gamepad-arrival",
      slot: 0,
      controllerKind: "dualSense",
      emulation: "dualSense",
      capabilities: 0x03fd,
    };
    const encoded = encodeGamepadExtendedInput(arrival);
    expect(encoded).not.toBeNull();
    expect([...new Uint8Array(encoded!)]).toEqual([15, 0, 3, 3, 0xfd, 0x03]);
    expect(decodeGamepadExtendedInput(new Uint8Array(encoded!))).toEqual(arrival);
  });
});
