export type SonyHidModel = "dualSense" | "dualShock4";

export type SonyHidState = {
  model: SonyHidModel;
  transport: "usb" | "bluetooth";
  buttons: number;
  leftTrigger: number;
  rightTrigger: number;
  axes: [number, number, number, number];
  touchpadPressed: boolean;
  touches: { pointer: number; down: boolean; x: number; y: number }[];
  gyro: [number, number, number];
  accel: [number, number, number];
  battery: number;
  charging: boolean;
};

function axis(byte: number): number {
  return Math.round(((byte - 128) / (byte < 128 ? 128 : 127)) * (byte < 128 ? 32768 : 32767));
}

function invertAxis(byte: number): number {
  return Math.max(-32768, Math.min(32767, -axis(byte)));
}

function readI16(view: DataView, offset: number) {
  return view.getInt16(offset, true);
}

function crc32(bytes: Uint8Array): number {
  let crc = 0xffffffff;
  for (const byte of bytes) {
    crc ^= byte;
    for (let bit = 0; bit < 8; bit++) crc = (crc >>> 1) ^ (crc & 1 ? 0xedb88320 : 0);
  }
  return (crc ^ 0xffffffff) >>> 0;
}

function decodeTouch(view: DataView, offset: number, maxY: number) {
  const touches = [];
  for (let index = 0; index < 2; index++) {
    const at = offset + index * 4;
    const first = view.getUint8(at);
    const down = (first & 0x80) === 0;
    const x = ((view.getUint8(at + 1) | ((view.getUint8(at + 2) & 0x0f) << 8)) * 65535) / 1919;
    const y = (((view.getUint8(at + 2) >> 4) | (view.getUint8(at + 3) << 4)) * 65535) / maxY;
    touches.push({ pointer: index, down, x: Math.min(65535, x), y: Math.min(65535, y) });
  }
  return touches;
}

function xinputButtons(b0: number, b1: number, b2: number): number {
  const dpad = b0 & 0x0f;
  return (
    (b0 & 0x20 ? 0x1000 : 0) |
    (b0 & 0x40 ? 0x2000 : 0) |
    (b0 & 0x10 ? 0x4000 : 0) |
    (b0 & 0x80 ? 0x8000 : 0) |
    (b1 & 0x01 ? 0x0100 : 0) |
    (b1 & 0x02 ? 0x0200 : 0) |
    (b1 & 0x10 ? 0x0020 : 0) |
    (b1 & 0x20 ? 0x0010 : 0) |
    (b1 & 0x40 ? 0x0040 : 0) |
    (b1 & 0x80 ? 0x0080 : 0) |
    (b2 & 0x01 ? 0x0400 : 0) |
    (dpad === 0 || dpad === 1 || dpad === 7 ? 0x0001 : 0) |
    (dpad === 1 || dpad === 2 || dpad === 3 ? 0x0008 : 0) |
    (dpad === 3 || dpad === 4 || dpad === 5 ? 0x0002 : 0) |
    (dpad === 5 || dpad === 6 || dpad === 7 ? 0x0004 : 0)
  );
}

function decodeDualSense(data: Uint8Array): SonyHidState | null {
  const usb = data[0] === 0x01 && data.length >= 10;
  const bluetooth = data[0] === 0x31 && data.length >= 12;
  if (!usb && !bluetooth) return null;
  const simple = data[0] === 0x01 && (data.length === 10 || data.length === 78);
  const o = bluetooth ? 2 : 1;
  const view = new DataView(data.buffer, data.byteOffset, data.byteLength);
  if (simple) {
    const b0 = view.getUint8(o + 4);
    const b1 = view.getUint8(o + 5);
    const b2 = view.getUint8(o + 6);
    return {
      model: "dualSense",
      transport: "bluetooth",
      buttons: xinputButtons(b0, b1, b2),
      leftTrigger: view.getUint8(o + 7),
      rightTrigger: view.getUint8(o + 8),
      axes: [
        axis(view.getUint8(o)),
        invertAxis(view.getUint8(o + 1)),
        axis(view.getUint8(o + 2)),
        invertAxis(view.getUint8(o + 3)),
      ],
      touchpadPressed: (b2 & 0x02) !== 0,
      touches: [],
      gyro: [0, 0, 0],
      accel: [0, 0, 0],
      battery: 255,
      charging: false,
    };
  }
  if (data.length < o + 54) return null;
  const b0 = view.getUint8(o + 7);
  const b1 = view.getUint8(o + 8);
  const b2 = view.getUint8(o + 9);
  const batteryRaw = view.getUint8(o + 52);
  const connectState = view.getUint8(o + 53);
  return {
    model: "dualSense",
    transport: bluetooth ? "bluetooth" : "usb",
    buttons: xinputButtons(b0, b1, b2),
    leftTrigger: view.getUint8(o + 4),
    rightTrigger: view.getUint8(o + 5),
    axes: [
      axis(view.getUint8(o)),
      invertAxis(view.getUint8(o + 1)),
      axis(view.getUint8(o + 2)),
      invertAxis(view.getUint8(o + 3)),
    ],
    touchpadPressed: (b2 & 0x02) !== 0,
    touches: data.length >= o + 40 ? decodeTouch(view, o + 32, 1079) : [],
    gyro: [readI16(view, o + 15), readI16(view, o + 17), readI16(view, o + 19)],
    accel: [readI16(view, o + 21), readI16(view, o + 23), readI16(view, o + 25)],
    battery: Math.min(100, (batteryRaw & 0x0f) * 10),
    charging: (connectState & 0x08) !== 0 || (batteryRaw & 0x10) !== 0,
  };
}

function decodeDualShock4(data: Uint8Array): SonyHidState | null {
  const reportId = data[0] ?? 0;
  const usb = reportId === 0x01 && data.length >= 10;
  const bluetooth = reportId >= 0x11 && reportId <= 0x19 && data.length >= 12;
  if (!usb && !bluetooth) return null;
  const simple = usb && data.length === 10;
  const o = bluetooth ? 3 : 1;
  if (!simple && data.length < o + 42) return null;
  const view = new DataView(data.buffer, data.byteOffset, data.byteLength);
  if (simple) {
    const b0 = view.getUint8(o + 4);
    const b1 = view.getUint8(o + 5);
    const b2 = view.getUint8(o + 6);
    return {
      model: "dualShock4",
      transport: "bluetooth",
      buttons: xinputButtons(b0, b1, b2),
      leftTrigger: view.getUint8(o + 7),
      rightTrigger: view.getUint8(o + 8),
      axes: [
        axis(view.getUint8(o)),
        invertAxis(view.getUint8(o + 1)),
        axis(view.getUint8(o + 2)),
        invertAxis(view.getUint8(o + 3)),
      ],
      touchpadPressed: (b2 & 0x02) !== 0,
      touches: [],
      gyro: [0, 0, 0],
      accel: [0, 0, 0],
      battery: 255,
      charging: false,
    };
  }
  const b0 = view.getUint8(o + 4);
  const b1 = view.getUint8(o + 5);
  const b2 = view.getUint8(o + 6);
  const batteryRaw = view.getUint8(o + 29);
  return {
    model: "dualShock4",
    transport: bluetooth ? "bluetooth" : "usb",
    buttons: xinputButtons(b0, b1, b2),
    leftTrigger: view.getUint8(o + 7),
    rightTrigger: view.getUint8(o + 8),
    axes: [
      axis(view.getUint8(o)),
      invertAxis(view.getUint8(o + 1)),
      axis(view.getUint8(o + 2)),
      invertAxis(view.getUint8(o + 3)),
    ],
    touchpadPressed: (b2 & 0x02) !== 0,
    touches: data.length >= o + 42 ? decodeTouch(view, o + 34, 943) : [],
    gyro: [readI16(view, o + 12), readI16(view, o + 14), readI16(view, o + 16)],
    accel: [readI16(view, o + 18), readI16(view, o + 20), readI16(view, o + 22)],
    battery: batteryRaw === 0xff ? 100 : Math.min(100, (batteryRaw & 0x0f) * 11),
    charging: batteryRaw === 0xff || (batteryRaw & 0x10) !== 0,
  };
}

export function decodeSonyInput(data: Uint8Array, productId: number): SonyHidState | null {
  return productId === 0x05c4 || productId === 0x09cc
    ? decodeDualShock4(data)
    : decodeDualSense(data);
}

export function encodeSonyOutput(options: {
  model: SonyHidModel;
  transport: "usb" | "bluetooth";
  smallMotor: number;
  largeMotor: number;
  red: number;
  green: number;
  blue: number;
  sequence?: number;
}): Uint8Array {
  const usb = options.transport === "usb";
  const dualSense = options.model === "dualSense";
  const length = usb ? (dualSense ? 48 : 32) : 78;
  const out = new Uint8Array(length);
  out[0] = usb ? (dualSense ? 0x02 : 0x05) : dualSense ? 0x31 : 0x11;
  if (!usb) {
    out[1] = dualSense ? ((options.sequence ?? 0) & 0x0f) << 4 : 0xc4;
    out[2] = dualSense ? 0x10 : 0x00;
  }
  if (dualSense) {
    const effect = usb ? 1 : 3;
    out[effect] = 0x03; // emulated rumble, audio haptics disabled
    out[effect + 1] = 0x04; // light bar update
    out[effect + 2] = Math.round(Math.max(0, Math.min(1, options.smallMotor)) * 255);
    out[effect + 3] = Math.round(Math.max(0, Math.min(1, options.largeMotor)) * 255);
    out[effect + 44] = Math.round(Math.max(0, Math.min(1, options.red)) * 255);
    out[effect + 45] = Math.round(Math.max(0, Math.min(1, options.green)) * 255);
    out[effect + 46] = Math.round(Math.max(0, Math.min(1, options.blue)) * 255);
  } else {
    const effect = usb ? 4 : 6;
    out[usb ? 1 : 3] = 0x03; // rumble + light bar valid
    out[effect] = Math.round(Math.max(0, Math.min(1, options.smallMotor)) * 255);
    out[effect + 1] = Math.round(Math.max(0, Math.min(1, options.largeMotor)) * 255);
    out[effect + 2] = Math.round(Math.max(0, Math.min(1, options.red)) * 255);
    out[effect + 3] = Math.round(Math.max(0, Math.min(1, options.green)) * 255);
    out[effect + 4] = Math.round(Math.max(0, Math.min(1, options.blue)) * 255);
  }
  if (!usb) {
    const crcInput = new Uint8Array(length - 4 + 1);
    crcInput[0] = 0xa2;
    crcInput.set(out.slice(0, length - 4), 1);
    const crc = crc32(crcInput);
    out[length - 4] = crc & 0xff;
    out[length - 3] = (crc >>> 8) & 0xff;
    out[length - 2] = (crc >>> 16) & 0xff;
    out[length - 1] = (crc >>> 24) & 0xff;
  }
  return out;
}

export function crc32ForTest(bytes: Uint8Array): number {
  return crc32(bytes);
}

export const SONY_HID_FILTERS = [
  { vendorId: 0x054c, productId: 0x0ce6 },
  { vendorId: 0x054c, productId: 0x0df2 },
  { vendorId: 0x054c, productId: 0x05c4 },
  { vendorId: 0x054c, productId: 0x09cc },
];

type SonyCalibration = {
  gyroBias: [number, number, number];
  gyroScale: [number, number, number];
  accelBias: [number, number, number];
  accelScale: [number, number, number];
};

function i16(data: Uint8Array, offset: number): number {
  return new DataView(data.buffer, data.byteOffset, data.byteLength).getInt16(offset, true);
}

// SDL's Sony HID drivers carry per-unit IMU calibration in feature reports.
// The arrays below retain raw calibration scales; scaledMotion() performs the
// final conversion into radians/second and g units expected by nanoctl.
export function parseSonyCalibration(
  report: Uint8Array,
  model: SonyHidModel,
  bluetooth: boolean,
): SonyCalibration | null {
  if (report.length < 35 || report[0] !== (model === "dualSense" ? 0x05 : bluetooth ? 0x05 : 0x02))
    return null;
  const gyroBias: [number, number, number] = [i16(report, 1), i16(report, 3), i16(report, 5)];
  let plus: [number, number, number];
  let minus: [number, number, number];
  if (model === "dualShock4" && bluetooth) {
    plus = [i16(report, 7), i16(report, 9), i16(report, 11)];
    minus = [i16(report, 13), i16(report, 15), i16(report, 17)];
  } else {
    plus = [i16(report, 7), i16(report, 11), i16(report, 15)];
    minus = [i16(report, 9), i16(report, 13), i16(report, 17)];
  }
  const speedPlus = i16(report, 19);
  const speedMinus = i16(report, 21);
  const gyroScale = plus.map((value, index) => {
    if (model === "dualSense") {
      const denominator = value - (minus[index] ?? 0);
      return denominator === 0 ? 1 : ((speedPlus + speedMinus) * 1024) / denominator;
    }
    const bias = gyroBias[index] ?? 0;
    const denominator = Math.abs(value - bias) + Math.abs((minus[index] ?? 0) - bias);
    return denominator === 0 ? 1 : ((speedPlus + speedMinus) * 16) / denominator;
  }) as [number, number, number];
  const accelPlus = [i16(report, 23), i16(report, 27), i16(report, 31)];
  const accelMinus = [i16(report, 25), i16(report, 29), i16(report, 33)];
  const accelBias = [0, 1, 2].map((index) => {
    const range = (accelPlus[index] ?? 0) - (accelMinus[index] ?? 0);
    return (accelPlus[index] ?? 0) - range / 2;
  }) as [number, number, number];
  const accelScale = [0, 1, 2].map((index) => {
    const range = (accelPlus[index] ?? 0) - (accelMinus[index] ?? 0);
    return range === 0 ? 1 : (2 * 8192) / range;
  }) as [number, number, number];
  const valid =
    gyroBias.every((value) => Math.abs(value) <= 1024) &&
    gyroScale.every((value, index) => {
      const expected = model === "dualSense" ? 64 : 1;
      return Math.abs(1 - value / expected) <= 0.5 && gyroBias[index] !== undefined;
    }) &&
    accelBias.every((value) => Math.abs(value) <= 1024) &&
    accelScale.every((value) => Math.abs(1 - value) <= 0.5);
  return valid ? { gyroBias, gyroScale, accelBias, accelScale } : null;
}

type HidInputReportEventLike = { device: unknown; reportId: number; data: DataView };
type HidDeviceLike = {
  vendorId: number;
  productId: number;
  opened: boolean;
  open: () => Promise<void>;
  close: () => Promise<void>;
  sendReport: (reportId: number, data: Uint8Array) => Promise<void>;
  receiveFeatureReport?: (reportId: number) => Promise<DataView>;
  addEventListener: (
    type: "inputreport",
    listener: (event: HidInputReportEventLike) => void,
  ) => void;
  removeEventListener: (
    type: "inputreport",
    listener: (event: HidInputReportEventLike) => void,
  ) => void;
};
type HidLike = {
  addEventListener?: (type: "disconnect", listener: (event: { device: unknown }) => void) => void;
  removeEventListener?: (
    type: "disconnect",
    listener: (event: { device: unknown }) => void,
  ) => void;
  requestDevice: (options: { filters: typeof SONY_HID_FILTERS }) => Promise<HidDeviceLike[]>;
};

// WebHID and Gamepad have no shared device identifier. Use the model when
// unique, otherwise require a face-button state unique to one browser pad.
export function matchSonyGamepad(
  state: SonyHidState,
  pads: ArrayLike<Pick<Gamepad, "connected" | "index" | "id" | "buttons"> | null>,
  productId: number,
): number | null {
  const candidates = Array.from(pads).filter((pad) => {
    if (!pad?.connected) return false;
    const product = /product:\s*([0-9a-f]{4})/i.exec(pad.id)?.[1];
    if (product) return product.toLowerCase() === productId.toString(16).padStart(4, "0");
    if (/dualsense/i.test(pad.id)) return state.model === "dualSense";
    if (/dualshock/i.test(pad.id)) return state.model === "dualShock4";
    return /playstation|wireless controller|vendor:\s*054c/i.test(pad.id);
  });
  if (candidates.length === 1) return candidates[0]!.index;
  const face = state.buttons & 0xf000;
  if (!face) return null;
  const matches = candidates.filter(
    (pad) =>
      pad &&
      [0x1000, 0x2000, 0x4000, 0x8000].reduce(
        (mask, flag, index) => mask | (pad.buttons[index]?.pressed ? flag : 0),
        0,
      ) === face,
  );
  return matches.length === 1 ? matches[0]!.index : null;
}

export class SonyWebHidController {
  private device: HidDeviceLike | null = null;
  private sequence = 0;
  private transport: "usb" | "bluetooth" = "usb";
  private hid: HidLike | null = null;
  private stopTimer: ReturnType<typeof setTimeout> | null = null;
  private output = { smallMotor: 0, largeMotor: 0, red: 0, green: 0, blue: 0 };
  private calibration: SonyCalibration | null = null;
  private calibrationStarted = false;
  private generation = 0;
  private disconnecting: Promise<void> | null = null;
  private opening: Promise<boolean> | null = null;
  private outputQueue: Promise<void> = Promise.resolve();
  private pendingOutput: { device: HidDeviceLike; report: Uint8Array } | null = null;
  private writingOutput = false;
  onState: ((state: SonyHidState) => void) | null = null;
  onDisconnect: (() => void) | null = null;

  get productId(): number | null {
    return this.device?.productId ?? null;
  }

  async connect(hid: HidLike): Promise<boolean> {
    const disconnected = this.disconnect();
    const generation = this.generation;
    await disconnected;
    if (generation !== this.generation) return false;
    let device: HidDeviceLike | undefined;
    try {
      [device] = await hid.requestDevice({ filters: SONY_HID_FILTERS });
    } catch {
      return false;
    }
    if (!device) return false;
    if (generation !== this.generation) return false;
    const opening = (async () => {
      try {
        if (!device.opened) await device.open();
        if (generation !== this.generation) {
          await device.close();
          return false;
        }
        this.device = device;
        this.transport = "usb";
        this.sequence = 0;
        this.output = { smallMotor: 0, largeMotor: 0, red: 0, green: 0, blue: 0 };
        this.calibration = null;
        this.calibrationStarted = false;
        this.hid = hid;
        hid.addEventListener?.("disconnect", this.hidDisconnect);
        globalThis.addEventListener?.("pagehide", this.pageHide);
        device.addEventListener("inputreport", this.inputReport);
        return true;
      } catch {
        await device.close().catch(() => {});
        return false;
      }
    })();
    this.opening = opening;
    try {
      return await opening;
    } finally {
      if (this.opening === opening) this.opening = null;
    }
  }

  private readonly hidDisconnect = (event: { device: unknown }) => {
    if (event.device === this.device) void this.disconnect();
  };

  private readonly pageHide = () => {
    void this.feedback({ lowFrequency: 0, highFrequency: 0, red: 0, green: 0, blue: 0 }).catch(
      () => {},
    );
    void this.disconnect();
  };

  private async loadCalibration(): Promise<void> {
    const device = this.device;
    if (!device?.receiveFeatureReport || this.calibrationStarted) return;
    this.calibrationStarted = true;
    const transport = this.transport;
    try {
      const model: SonyHidModel =
        device.productId === 0x05c4 || device.productId === 0x09cc ? "dualShock4" : "dualSense";
      if (model === "dualShock4") {
        // SDL always reads report 2 first; on Bluetooth it also switches the
        // controller into its advanced report mode before report 5 is valid.
        await device.receiveFeatureReport(0x02).catch(() => new DataView(new ArrayBuffer(0)));
      }
      const reportId = model === "dualSense" || this.transport === "bluetooth" ? 0x05 : 0x02;
      const view = await device.receiveFeatureReport(reportId);
      const bytes = new Uint8Array(view.buffer, view.byteOffset, view.byteLength);
      // WebHID includes the feature report ID in its DataView.
      const calibration = parseSonyCalibration(bytes, model, this.transport === "bluetooth");
      if (this.device === device && this.transport === transport) this.calibration = calibration;
    } catch {
      if (this.device === device && this.transport === transport) this.calibration = null;
    }
  }

  scaledMotion(state: SonyHidState): {
    gyro: [number, number, number];
    accel: [number, number, number];
  } {
    const fallbackScale = state.model === "dualSense" ? 64 : 1;
    const gyro = state.gyro.map((raw, index) => {
      const calibrated = this.calibration
        ? (raw - (this.calibration.gyroBias[index] ?? 0)) * (this.calibration.gyroScale[index] ?? 1)
        : raw * fallbackScale;
      if (state.model === "dualShock4") return calibrated * (1 / 16) * (Math.PI / 180);
      return (calibrated / 1024) * (Math.PI / 180);
    }) as [number, number, number];
    const accel = state.accel.map((raw, index) => {
      const calibrated = this.calibration
        ? (raw - (this.calibration.accelBias[index] ?? 0)) *
          (this.calibration.accelScale[index] ?? 1)
        : raw;
      return calibrated / 8192;
    }) as [number, number, number];
    return { gyro, accel };
  }

  private readonly inputReport = (event: HidInputReportEventLike) => {
    if (!this.device || event.device !== this.device) return;
    const bytes = new Uint8Array(event.data.buffer, event.data.byteOffset, event.data.byteLength);
    const state = decodeSonyInput(
      new Uint8Array([event.reportId, ...bytes]),
      this.device.productId,
    );
    if (!state) return;
    if (this.transport !== state.transport) {
      this.calibrationStarted = false;
      this.calibration = null;
    }
    this.transport = state.transport;
    void this.loadCalibration();
    this.onState?.(state);
  };

  private sendOutput(device: HidDeviceLike, report: Uint8Array): Promise<void> {
    this.pendingOutput = { device, report };
    if (!this.writingOutput) {
      this.writingOutput = true;
      this.outputQueue = (async () => {
        try {
          while (this.pendingOutput) {
            const next = this.pendingOutput;
            this.pendingOutput = null;
            await next.device.sendReport(next.report[0] ?? 0, next.report.slice(1));
          }
        } finally {
          this.writingOutput = false;
        }
      })();
    }
    return this.outputQueue;
  }

  async feedback(feedback: {
    lowFrequency?: number;
    highFrequency?: number;
    red?: number;
    green?: number;
    blue?: number;
    durationMs?: number;
  }): Promise<void> {
    if (!this.device) return;
    const model: SonyHidModel =
      this.device.productId === 0x05c4 || this.device.productId === 0x09cc
        ? "dualShock4"
        : "dualSense";
    this.output = {
      smallMotor:
        feedback.highFrequency === undefined
          ? this.output.smallMotor
          : feedback.highFrequency / 65535,
      largeMotor:
        feedback.lowFrequency === undefined
          ? this.output.largeMotor
          : feedback.lowFrequency / 65535,
      red: feedback.red === undefined ? this.output.red : feedback.red / 255,
      green: feedback.green === undefined ? this.output.green : feedback.green / 255,
      blue: feedback.blue === undefined ? this.output.blue : feedback.blue / 255,
    };
    const report = encodeSonyOutput({
      model,
      transport: this.transport,
      ...this.output,
      sequence: this.sequence++,
    });
    const device = this.device;
    const sent = this.sendOutput(device, report);
    // LED changes must not extend the motor watchdog.
    if (feedback.lowFrequency !== undefined || feedback.highFrequency !== undefined) {
      if (this.stopTimer !== null) clearTimeout(this.stopTimer);
      this.stopTimer = null;
      if (this.output.smallMotor !== 0 || this.output.largeMotor !== 0) {
        this.stopTimer = setTimeout(
          () => {
            const device = this.device;
            if (!device) return;
            this.output.smallMotor = 0;
            this.output.largeMotor = 0;
            const stop = encodeSonyOutput({
              model:
                device.productId === 0x05c4 || device.productId === 0x09cc
                  ? "dualShock4"
                  : "dualSense",
              transport: this.transport,
              smallMotor: 0,
              largeMotor: 0,
              red: this.output.red,
              green: this.output.green,
              blue: this.output.blue,
              sequence: this.sequence++,
            });
            void this.sendOutput(device, stop).catch(() => {});
          },
          (feedback.durationMs || 750) + 100,
        );
      }
    }
    await sent;
  }

  disconnect(): Promise<void> {
    this.generation++;
    if (this.disconnecting) return this.disconnecting;
    const device = this.device;
    const opening = this.opening;
    this.device = null;
    if (!device) {
      if (!opening) return Promise.resolve();
      const pending: Promise<void> = opening
        .then(() => {})
        .finally(() => {
          if (this.disconnecting === pending) this.disconnecting = null;
        });
      this.disconnecting = pending;
      return pending;
    }
    if (this.stopTimer !== null) clearTimeout(this.stopTimer);
    this.stopTimer = null;
    this.hid?.removeEventListener?.("disconnect", this.hidDisconnect);
    globalThis.removeEventListener?.("pagehide", this.pageHide);
    this.hid = null;
    device.removeEventListener("inputreport", this.inputReport);
    const stop = encodeSonyOutput({
      model:
        device.productId === 0x05c4 || device.productId === 0x09cc ? "dualShock4" : "dualSense",
      transport: this.transport,
      smallMotor: 0,
      largeMotor: 0,
      red: 0,
      green: 0,
      blue: 0,
      sequence: this.sequence++,
    });
    const pending: Promise<void> = this.outputQueue
      .catch(() => {})
      .then(async () => {
        await device.sendReport(stop[0] ?? 0, stop.slice(1)).catch(() => {});
        await device.close().catch(() => {});
      })
      .finally(() => {
        if (this.disconnecting === pending) this.disconnecting = null;
      });
    this.disconnecting = pending;
    this.onDisconnect?.();
    return pending;
  }
}

export function sonyHidAvailable(): boolean {
  return typeof navigator !== "undefined" && "hid" in navigator;
}
