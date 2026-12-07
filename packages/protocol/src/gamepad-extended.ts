export const GAMEPAD_ARRIVAL_KIND = 15;
export const GAMEPAD_TOUCH_KIND = 16;
export const GAMEPAD_MOTION_KIND = 17;
export const GAMEPAD_BATTERY_KIND = 18;
export const GAMEPAD_FEEDBACK_KIND = 19;
export const GAMEPAD_FEEDBACK_MAX_PAYLOAD = 64;

export const GAMEPAD_CAPABILITY = {
  rumble: 0x0001,
  triggerRumble: 0x0002,
  touchpad: 0x0004,
  gyro: 0x0008,
  accel: 0x0010,
  rgbLed: 0x0020,
  battery: 0x0040,
  adaptiveTriggers: 0x0080,
  hdHaptics: 0x0100,
  speaker: 0x0200,
} as const;

export type GamepadControllerKind = "generic" | "xbox360" | "dualShock4" | "dualSense" | "nintendo";
export type GamepadEmulation = "auto" | "xbox360" | "dualShock4" | "dualSense";
export type GamepadTouchEvent = "down" | "move" | "up";
export type GamepadSensor = "gyro" | "accel";
export type GamepadBatteryState = "unknown" | "discharging" | "charging" | "full" | "wired";

export type GamepadArrival = {
  type: "gamepad-arrival";
  slot: number;
  controllerKind: GamepadControllerKind;
  emulation: GamepadEmulation;
  capabilities: number;
};
export type GamepadTouch = {
  type: "gamepad-touch";
  slot: number;
  pointer: number;
  event: GamepadTouchEvent;
  x: number;
  y: number;
};
export type GamepadMotion = {
  type: "gamepad-motion";
  slot: number;
  sensor: GamepadSensor;
  timestampUs: number;
  x: number;
  y: number;
  z: number;
};
export type GamepadBattery = {
  type: "gamepad-battery";
  slot: number;
  state: GamepadBatteryState;
  percent: number;
};
export type GamepadExtendedInput = GamepadArrival | GamepadTouch | GamepadMotion | GamepadBattery;

export type GamepadFeedback =
  | {
      type: "gamepad-rumble";
      slot: number;
      lowFrequency: number;
      highFrequency: number;
      durationMs: number;
    }
  | { type: "gamepad-trigger-rumble"; slot: number; left: number; right: number }
  | { type: "gamepad-led"; slot: number; red: number; green: number; blue: number }
  | { type: "gamepad-sensor-rate"; slot: number; sensor: GamepadSensor; rateHz: number }
  | { type: "gamepad-adaptive-triggers"; slot: number; payload: Uint8Array }
  | { type: "gamepad-unknown-feedback"; tag: number; slot: number; payload: Uint8Array };

const controllerKinds = new Map<GamepadControllerKind, number>([
  ["generic", 0],
  ["xbox360", 1],
  ["dualShock4", 2],
  ["dualSense", 3],
  ["nintendo", 4],
]);
const emulationModes = new Map<GamepadEmulation, number>([
  ["auto", 0],
  ["xbox360", 1],
  ["dualShock4", 2],
  ["dualSense", 3],
]);
const touchEvents = new Map<GamepadTouchEvent, number>([
  ["down", 0],
  ["move", 1],
  ["up", 2],
]);
const sensors = new Map<GamepadSensor, number>([
  ["gyro", 0],
  ["accel", 1],
]);
const batteryStates = new Map<GamepadBatteryState, number>([
  ["unknown", 0],
  ["discharging", 1],
  ["charging", 2],
  ["full", 3],
  ["wired", 4],
]);

function reverse<Value extends string>(map: Map<Value, number>, value: number): Value | null {
  for (const [name, encoded] of map) if (encoded === value) return name;
  return null;
}

function validSlot(slot: number): boolean {
  return Number.isInteger(slot) && slot >= 0 && slot <= 3;
}

function validU8(value: number): boolean {
  return Number.isInteger(value) && value >= 0 && value <= 0xff;
}

function validU16(value: number): boolean {
  return Number.isInteger(value) && value >= 0 && value <= 0xffff;
}

function validU32(value: number): boolean {
  return Number.isInteger(value) && value >= 0 && value <= 0xffffffff;
}

function viewFor(length: number, kind: number): DataView<ArrayBuffer> {
  const out = new DataView(new ArrayBuffer(length));
  out.setUint8(0, kind);
  return out;
}

function bytes(data: ArrayBuffer | Uint8Array): Uint8Array {
  return data instanceof Uint8Array ? data : new Uint8Array(data);
}

export function encodeGamepadExtendedInput(message: GamepadExtendedInput): ArrayBuffer | null {
  if (!validSlot(message.slot)) return null;
  switch (message.type) {
    case "gamepad-arrival": {
      const controllerKind = controllerKinds.get(message.controllerKind);
      const emulation = emulationModes.get(message.emulation);
      if (
        controllerKind === undefined ||
        emulation === undefined ||
        !validU16(message.capabilities)
      )
        return null;
      const out = viewFor(6, GAMEPAD_ARRIVAL_KIND);
      out.setUint8(1, message.slot);
      out.setUint8(2, controllerKind);
      out.setUint8(3, emulation);
      out.setUint16(4, message.capabilities, true);
      return out.buffer;
    }
    case "gamepad-touch": {
      const event = touchEvents.get(message.event);
      if (
        event === undefined ||
        !Number.isInteger(message.pointer) ||
        message.pointer < 0 ||
        message.pointer > 1 ||
        !validU16(message.x) ||
        !validU16(message.y)
      )
        return null;
      const out = viewFor(8, GAMEPAD_TOUCH_KIND);
      out.setUint8(1, message.slot);
      out.setUint8(2, message.pointer);
      out.setUint8(3, event);
      out.setUint16(4, message.x, true);
      out.setUint16(6, message.y, true);
      return out.buffer;
    }
    case "gamepad-motion": {
      const sensor = sensors.get(message.sensor);
      if (
        sensor === undefined ||
        !validU32(message.timestampUs) ||
        ![message.x, message.y, message.z].every(Number.isFinite)
      )
        return null;
      const out = viewFor(19, GAMEPAD_MOTION_KIND);
      out.setUint8(1, message.slot);
      out.setUint8(2, sensor);
      out.setUint32(3, message.timestampUs, true);
      out.setFloat32(7, message.x, true);
      out.setFloat32(11, message.y, true);
      out.setFloat32(15, message.z, true);
      return out.buffer;
    }
    case "gamepad-battery": {
      const state = batteryStates.get(message.state);
      if (
        state === undefined ||
        !Number.isInteger(message.percent) ||
        !((message.percent >= 0 && message.percent <= 100) || message.percent === 255)
      )
        return null;
      const out = viewFor(4, GAMEPAD_BATTERY_KIND);
      out.setUint8(1, message.slot);
      out.setUint8(2, state);
      out.setUint8(3, message.percent);
      return out.buffer;
    }
  }
}

export function decodeGamepadExtendedInput(
  data: ArrayBuffer | Uint8Array,
): GamepadExtendedInput | null {
  const input = bytes(data);
  if (input.length === 0) return null;
  const view = new DataView(input.buffer, input.byteOffset, input.byteLength);
  const slot = input[1];
  if (slot === undefined || !validSlot(slot)) return null;
  switch (input[0]) {
    case GAMEPAD_ARRIVAL_KIND: {
      if (input.length !== 6) return null;
      const controllerKind = reverse(controllerKinds, view.getUint8(2));
      const emulation = reverse(emulationModes, view.getUint8(3));
      if (!controllerKind || !emulation) return null;
      return {
        type: "gamepad-arrival",
        slot,
        controllerKind,
        emulation,
        capabilities: view.getUint16(4, true),
      };
    }
    case GAMEPAD_TOUCH_KIND: {
      if (input.length !== 8) return null;
      const event = reverse(touchEvents, view.getUint8(3));
      const pointer = view.getUint8(2);
      if (!event || pointer > 1) return null;
      return {
        type: "gamepad-touch",
        slot,
        pointer,
        event,
        x: view.getUint16(4, true),
        y: view.getUint16(6, true),
      };
    }
    case GAMEPAD_MOTION_KIND: {
      if (input.length !== 19) return null;
      const sensor = reverse(sensors, view.getUint8(2));
      if (!sensor) return null;
      return {
        type: "gamepad-motion",
        slot,
        sensor,
        timestampUs: view.getUint32(3, true),
        x: view.getFloat32(7, true),
        y: view.getFloat32(11, true),
        z: view.getFloat32(15, true),
      };
    }
    case GAMEPAD_BATTERY_KIND: {
      if (input.length !== 4) return null;
      const state = reverse(batteryStates, view.getUint8(2));
      const percent = view.getUint8(3);
      if (!state || !(percent <= 100 || percent === 255)) return null;
      return { type: "gamepad-battery", slot, state, percent };
    }
    default:
      return null;
  }
}

function feedbackTag(message: GamepadFeedback): number {
  switch (message.type) {
    case "gamepad-rumble":
      return 1;
    case "gamepad-trigger-rumble":
      return 2;
    case "gamepad-led":
      return 3;
    case "gamepad-sensor-rate":
      return 4;
    case "gamepad-adaptive-triggers":
      return 5;
    case "gamepad-unknown-feedback":
      return message.tag;
  }
}

function feedbackPayload(message: GamepadFeedback): Uint8Array | null {
  switch (message.type) {
    case "gamepad-rumble": {
      if (
        !validU16(message.lowFrequency) ||
        !validU16(message.highFrequency) ||
        !validU16(message.durationMs)
      )
        return null;
      const payload = new Uint8Array(6);
      const out = new DataView(payload.buffer);
      out.setUint16(0, message.lowFrequency, true);
      out.setUint16(2, message.highFrequency, true);
      out.setUint16(4, message.durationMs, true);
      return payload;
    }
    case "gamepad-trigger-rumble": {
      if (!validU16(message.left) || !validU16(message.right)) return null;
      const payload = new Uint8Array(4);
      const out = new DataView(payload.buffer);
      out.setUint16(0, message.left, true);
      out.setUint16(2, message.right, true);
      return payload;
    }
    case "gamepad-led": {
      if (!validU8(message.red) || !validU8(message.green) || !validU8(message.blue)) return null;
      return new Uint8Array([message.red, message.green, message.blue]);
    }
    case "gamepad-sensor-rate": {
      const sensor = sensors.get(message.sensor);
      if (sensor === undefined || !validU16(message.rateHz)) return null;
      const payload = new Uint8Array(3);
      const out = new DataView(payload.buffer);
      out.setUint8(0, sensor);
      out.setUint16(1, message.rateHz, true);
      return payload;
    }
    case "gamepad-adaptive-triggers":
      return message.payload.length >= 1 && message.payload.length <= 22
        ? new Uint8Array(message.payload)
        : null;
    case "gamepad-unknown-feedback":
      return message.tag >= 6 && validU8(message.tag) ? new Uint8Array(message.payload) : null;
  }
}

export function encodeGamepadFeedback(message: GamepadFeedback): ArrayBuffer | null {
  if (!validSlot(message.slot)) return null;
  const tag = feedbackTag(message);
  const payload = feedbackPayload(message);
  if (!payload || payload.length > GAMEPAD_FEEDBACK_MAX_PAYLOAD) return null;
  const out = viewFor(4 + payload.length, GAMEPAD_FEEDBACK_KIND);
  out.setUint8(1, tag);
  out.setUint8(2, message.slot);
  out.setUint8(3, payload.length);
  new Uint8Array(out.buffer, 4).set(payload);
  return out.buffer;
}

export function decodeGamepadFeedback(data: ArrayBuffer | Uint8Array): GamepadFeedback | null {
  const input = bytes(data);
  if (input.length < 4 || input[0] !== GAMEPAD_FEEDBACK_KIND) return null;
  const view = new DataView(input.buffer, input.byteOffset, input.byteLength);
  const tag = view.getUint8(1);
  const slot = view.getUint8(2);
  const length = view.getUint8(3);
  if (!validSlot(slot) || length > GAMEPAD_FEEDBACK_MAX_PAYLOAD || input.length !== 4 + length)
    return null;
  const payload = input.slice(4);
  const u16 = (offset: number) => view.getUint16(4 + offset, true);
  switch (tag) {
    case 1:
      return length === 6
        ? {
            type: "gamepad-rumble",
            slot,
            lowFrequency: u16(0),
            highFrequency: u16(2),
            durationMs: u16(4),
          }
        : null;
    case 2:
      return length === 4
        ? { type: "gamepad-trigger-rumble", slot, left: u16(0), right: u16(2) }
        : null;
    case 3:
      return length === 3
        ? {
            type: "gamepad-led",
            slot,
            red: payload[0] ?? 0,
            green: payload[1] ?? 0,
            blue: payload[2] ?? 0,
          }
        : null;
    case 4: {
      if (length !== 3) return null;
      const sensor = reverse(sensors, payload[0] ?? 255);
      return sensor ? { type: "gamepad-sensor-rate", slot, sensor, rateHz: u16(1) } : null;
    }
    case 5:
      return length >= 1 && length <= 22
        ? { type: "gamepad-adaptive-triggers", slot, payload }
        : null;
    default:
      return tag >= 6 ? { type: "gamepad-unknown-feedback", tag, slot, payload } : null;
  }
}
