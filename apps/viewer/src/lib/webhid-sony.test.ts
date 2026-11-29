import { expect, test } from "bun:test";
import {
  crc32ForTest,
  decodeSonyInput,
  encodeSonyOutput,
  SonyWebHidController,
  SONY_HID_FILTERS,
  matchSonyGamepad,
} from "./webhid-sony";

function dualSenseUsbReport(): Uint8Array {
  const report = new Uint8Array(64);
  report[0] = 1;
  report[1] = 0;
  report[2] = 255;
  report[3] = 128;
  report[4] = 128;
  report[5] = 128;
  report[6] = 255;
  report[8] = 0x21; // down + cross
  report[9] = 0x41; // L1 + L3
  report[10] = 0x02; // touchpad click
  report[16] = 1;
  report[18] = 2;
  report[20] = 3;
  report[22] = 4;
  report[24] = 5;
  report[26] = 6;
  report[33] = 0;
  report[34] = 100;
  report[35] = 32;
  report[36] = 2;
  report[53] = 0x1a;
  return report;
}

test("decodes USB DualSense input reports", () => {
  const state = decodeSonyInput(dualSenseUsbReport(), 0x0ce6)!;
  expect(state.transport).toBe("usb");
  expect(state.axes[0]).toBe(-32768);
  expect(state.axes[1]).toBe(-32767);
  expect(state.leftTrigger).toBe(128);
  expect(state.rightTrigger).toBe(255);
  expect(state.touchpadPressed).toBe(true);
  expect(state.gyro).toEqual([1, 2, 3]);
  expect(state.accel).toEqual([4, 5, 6]);
  expect(state.touches[0]).toMatchObject({ pointer: 0, down: true });
  expect(state.battery).toBe(100);
  expect(state.charging).toBe(true);
});

test("maps every Sony hat direction and clamps upward stick travel", () => {
  const expected = [
    0x0001, // up
    0x0009, // up-right
    0x0008, // right
    0x000a, // down-right
    0x0002, // down
    0x0006, // down-left
    0x0004, // left
    0x0005, // up-left
    0, // neutral
  ];
  for (let hat = 0; hat <= 8; hat++) {
    const report = dualSenseUsbReport();
    report[8] = hat;
    expect(decodeSonyInput(report, 0x0ce6)!.buttons & 0x000f).toBe(expected[hat] ?? 0);
  }
  const up = dualSenseUsbReport();
  up[2] = 0;
  expect(decodeSonyInput(up, 0x0ce6)!.axes[1]).toBe(32767);
});

test("decodes Bluetooth DualShock 4 framing", () => {
  const report = new Uint8Array(78);
  report[0] = 0x11;
  report[1] = 0xc0;
  report[2] = 0;
  report[3] = 128;
  report[4] = 128;
  report[5] = 128;
  report[6] = 128;
  report[7] = 0x80;
  report[32] = 0x14;
  const state = decodeSonyInput(report, 0x09cc)!;
  expect(state.transport).toBe("bluetooth");
  expect(state.model).toBe("dualShock4");
  expect(state.buttons & 0x8000).toBe(0x8000);
  expect(state.battery).toBe(44);
});

test("decodes Bluetooth DualSense and USB DualShock 4 fixtures", () => {
  const usb = dualSenseUsbReport();
  const bt = new Uint8Array([0x31, 0, ...usb.slice(1)]);
  const ds5 = decodeSonyInput(bt, 0x0ce6)!;
  expect(ds5.transport).toBe("bluetooth");
  expect(ds5.axes[0]).toBe(-32768);
  expect(ds5.gyro).toEqual([1, 2, 3]);
  expect(ds5.touches[0]?.down).toBe(true);

  const ds4 = new Uint8Array(64);
  ds4[0] = 1;
  ds4[1] = 0;
  ds4[2] = 255;
  ds4[5] = 0x80; // triangle
  ds4[8] = 200;
  ds4[9] = 20;
  ds4[13] = 7;
  ds4[15] = 8;
  ds4[17] = 9;
  ds4[19] = 10;
  ds4[21] = 11;
  ds4[23] = 12;
  ds4[30] = 0x18;
  const state = decodeSonyInput(ds4, 0x05c4)!;
  expect(state.transport).toBe("usb");
  expect(state.buttons & 0x8000).toBe(0x8000);
  expect(state.leftTrigger).toBe(200);
  expect(state.rightTrigger).toBe(20);
  expect(state.gyro).toEqual([7, 8, 9]);
  expect(state.accel).toEqual([10, 11, 12]);
  expect(state.battery).toBe(88);
  expect(state.charging).toBe(true);
});

test("decodes simple startup reports without inventing extended sensors", () => {
  const report = new Uint8Array(10);
  report[0] = 1;
  report[1] = 128;
  report[2] = 128;
  report[3] = 128;
  report[4] = 128;
  report[5] = 0x20; // cross
  report[8] = 255;
  const state = decodeSonyInput(report, 0x0ce6)!;
  expect(state.buttons & 0x1000).toBe(0x1000);
  expect(state.leftTrigger).toBe(255);
  expect(state.touches).toEqual([]);
  expect(state.battery).toBe(255);

  const paddedBluetoothSimple = new Uint8Array(78);
  paddedBluetoothSimple.set(report);
  const bluetoothState = decodeSonyInput(paddedBluetoothSimple, 0x0ce6)!;
  expect(bluetoothState.transport).toBe("bluetooth");
  expect(bluetoothState.buttons & 0x1000).toBe(0x1000);
});

test("encodes USB and Bluetooth output reports with CRC-32", () => {
  const usb = encodeSonyOutput({
    model: "dualSense",
    transport: "usb",
    smallMotor: 1,
    largeMotor: 0.5,
    red: 1,
    green: 0,
    blue: 0,
  });
  expect(usb[0]).toBe(2);
  expect(usb[3]).toBe(255);
  expect(usb[4]).toBe(128);
  expect(usb[45]).toBe(255);
  const bt = encodeSonyOutput({
    model: "dualSense",
    transport: "bluetooth",
    smallMotor: 0,
    largeMotor: 1,
    red: 0,
    green: 1,
    blue: 1,
    sequence: 7,
  });
  expect(bt).toHaveLength(78);
  expect(bt[0]).toBe(0x31);
  expect(bt[1]).toBe(0x70);
  const input = new Uint8Array(75);
  input[0] = 0xa2;
  input.set(bt.slice(0, 74), 1);
  const crc = crc32ForTest(input);
  expect(Array.from(bt.slice(-4))).toEqual([
    crc & 255,
    (crc >>> 8) & 255,
    (crc >>> 16) & 255,
    (crc >>> 24) & 255,
  ]);
});

test("filters every supported Sony controller", () => {
  expect(SONY_HID_FILTERS.map((filter) => filter.productId)).toEqual([
    0x0ce6, 0x0df2, 0x05c4, 0x09cc,
  ]);
});

test("event-driven driver emits state and merges independent rumble and LED feedback", async () => {
  const full = dualSenseUsbReport();
  const sent: [number, Uint8Array][] = [];
  let listener: ((event: { device: unknown; reportId: number; data: DataView }) => void) | null =
    null;
  const device = {
    vendorId: 0x054c,
    productId: 0x0ce6,
    opened: false,
    open: async function () {
      this.opened = true;
    },
    close: async function () {
      this.opened = false;
    },
    sendReport: async (reportId: number, data: Uint8Array) => {
      sent.push([reportId, data]);
    },
    addEventListener: (_type: "inputreport", next: typeof listener) => {
      listener = next;
    },
    removeEventListener: () => {
      listener = null;
    },
  };
  const hid = { requestDevice: async () => [device] };
  const controller = new SonyWebHidController();
  const states: unknown[] = [];
  controller.onState = (state) => states.push(state);
  expect(await controller.connect(hid)).toBe(true);
  (
    listener as unknown as
      | ((event: { device: unknown; reportId: number; data: DataView }) => void)
      | null
  )?.({ device, reportId: 1, data: new DataView(full.buffer, 1) });
  expect(states).toHaveLength(1);
  await controller.feedback({ lowFrequency: 65535, highFrequency: 32768, durationMs: 10 });
  await controller.feedback({ red: 255, green: 0, blue: 0 });
  expect(sent[0]?.[0]).toBe(2);
  expect(sent[0]?.[1]?.[2]).toBe(128); // high-frequency small motor
  expect(sent[0]?.[1]?.[3]).toBe(255); // low-frequency large motor
  expect(sent[1]?.[1]?.[2]).toBe(128);
  expect(sent[1]?.[1]?.[3]).toBe(255);
  expect(sent[1]?.[1]?.[44]).toBe(255); // report ID is omitted from sendReport data
  await controller.disconnect();
});

test("rejects truncated extended reports instead of reading past the buffer", () => {
  for (const [productId, reportId, minimum] of [
    [0x0ce6, 1, 55],
    [0x0ce6, 0x31, 56],
    [0x09cc, 0x11, 45],
  ]) {
    for (let length = 11; length < minimum!; length++) {
      const bytes = new Uint8Array(length);
      bytes[0] = reportId!;
      expect(decodeSonyInput(bytes, productId!)).toBeNull();
    }
  }
});

test("matches identical Sony pads only when a unique face-button state identifies one", () => {
  const state = decodeSonyInput(dualSenseUsbReport(), 0x0ce6)!;
  const pad = (index: number, pressed: boolean) => ({
    index,
    id: "DualSense Wireless Controller",
    connected: true,
    buttons: Array.from(
      { length: 4 },
      (_, i) => ({ pressed: i === 0 && pressed }) as GamepadButton,
    ),
  });
  expect(matchSonyGamepad(state, [pad(0, false), pad(1, false)], 0x0ce6)).toBeNull();
  expect(matchSonyGamepad(state, [pad(0, false), pad(1, true)], 0x0ce6)).toBe(1);
  expect(matchSonyGamepad(state, [pad(0, true), pad(1, true)], 0x0ce6)).toBeNull();
});

test("reads calibration from a WebHID feature report that includes its report ID", async () => {
  const report = new Uint8Array(41);
  report[0] = 5;
  const view = new DataView(report.buffer);
  for (const offset of [1, 3, 5]) view.setInt16(offset, 100, true);
  for (const offset of [7, 11, 15]) view.setInt16(offset, 16000, true);
  for (const offset of [9, 13, 17]) view.setInt16(offset, -16000, true);
  view.setInt16(19, 1000, true);
  view.setInt16(21, 1000, true);
  for (const offset of [23, 27, 31]) view.setInt16(offset, 8192, true);
  for (const offset of [25, 29, 33]) view.setInt16(offset, -8192, true);
  let input: ((event: { device: unknown; reportId: number; data: DataView }) => void) | undefined;
  const device = {
    vendorId: 0x054c,
    productId: 0x0ce6,
    opened: true,
    open: async () => {},
    close: async () => {},
    sendReport: async () => {},
    receiveFeatureReport: async () => view,
    addEventListener: (_type: "inputreport", listener: NonNullable<typeof input>) => {
      input = listener;
    },
    removeEventListener: () => {},
  };
  const controller = new SonyWebHidController();
  await controller.connect({ requestDevice: async () => [device] });
  const full = dualSenseUsbReport();
  input!({ device, reportId: 1, data: new DataView(full.buffer, 1) });
  await Promise.resolve();
  await Promise.resolve();
  const state = decodeSonyInput(full, device.productId)!;
  state.gyro = [100, 100, 100];
  expect(controller.scaledMotion(state).gyro).toEqual([0, 0, 0]);
  await controller.disconnect();
});

test("cancelling the device chooser prevents a late selection from reopening the controller", async () => {
  let choose: ((devices: any[]) => void) | undefined;
  let opens = 0;
  const controller = new SonyWebHidController();
  const pending = controller.connect({
    requestDevice: () =>
      new Promise((resolve) => {
        choose = resolve;
      }),
  });
  await Promise.resolve();
  await controller.disconnect();
  choose!([
    {
      opened: false,
      open: async () => {
        opens++;
      },
    },
  ]);
  expect(await pending).toBe(false);
  expect(opens).toBe(0);
});

test("maps the full DualSense touch height without clipping its lower area", () => {
  const positions = [943, 1000, 1079].map((y) => {
    const bytes = dualSenseUsbReport();
    bytes[35] = (y & 0xf) << 4;
    bytes[36] = y >> 4;
    return decodeSonyInput(bytes, 0x0ce6)!.touches[0]!.y;
  });
  expect(positions[0]).toBeLessThan(positions[1]!);
  expect(positions[1]).toBeLessThan(positions[2]!);
  expect(positions[2]).toBe(65535);
});

test("reconnect waits for an earlier device close before selecting and opening again", async () => {
  let finishClose!: () => void;
  let closing!: () => void;
  const closeStarted = new Promise<void>((resolve) => {
    closing = resolve;
  });
  const closeGate = new Promise<void>((resolve) => {
    finishClose = resolve;
  });
  let selections = 0;
  let listeners = 0;
  const device = {
    vendorId: 0x054c,
    productId: 0x0ce6,
    opened: false,
    open: async function () {
      this.opened = true;
    },
    close: async function () {
      closing();
      await closeGate;
      this.opened = false;
    },
    sendReport: async () => {},
    addEventListener: () => {
      listeners++;
    },
    removeEventListener: () => {
      listeners--;
    },
  };
  const hid = {
    requestDevice: async () => {
      selections++;
      return [device];
    },
  };
  const controller = new SonyWebHidController();
  expect(await controller.connect(hid)).toBe(true);
  const disconnecting = controller.disconnect();
  await closeStarted;
  const reconnecting = controller.connect(hid);
  await Promise.resolve();
  await Promise.resolve();
  expect(selections).toBe(1);
  finishClose();
  await disconnecting;
  expect(await reconnecting).toBe(true);
  expect(device.opened).toBe(true);
  expect(listeners).toBe(1);
  await controller.disconnect();
  expect(listeners).toBe(0);
});

test("disconnect waits for a cancelled device open before reconnect can proceed", async () => {
  let finishOpen!: () => void;
  let opening!: () => void;
  const openStarted = new Promise<void>((resolve) => {
    opening = resolve;
  });
  const openGate = new Promise<void>((resolve) => {
    finishOpen = resolve;
  });
  let selections = 0;
  const device = {
    vendorId: 0x054c,
    productId: 0x0ce6,
    opened: false,
    open: async function () {
      opening();
      await openGate;
      this.opened = true;
    },
    close: async function () {
      this.opened = false;
    },
    sendReport: async () => {},
    addEventListener: () => {},
    removeEventListener: () => {},
  };
  const hid = {
    requestDevice: async () => {
      selections++;
      return [device];
    },
  };
  const controller = new SonyWebHidController();
  const first = controller.connect(hid);
  await openStarted;
  let stopped = false;
  const stopping = controller.disconnect().then(() => {
    stopped = true;
  });
  const second = controller.connect(hid);
  await Promise.resolve();
  await Promise.resolve();
  expect(stopped).toBe(false);
  expect(selections).toBe(1);
  finishOpen();
  expect(await first).toBe(false);
  await stopping;
  expect(await second).toBe(true);
  expect(device.opened).toBe(true);
  await controller.disconnect();
});
