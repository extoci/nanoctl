// Match apps/desktop/src/dualsense.rs. WebHID carries the report ID separately.
const filters = [0x0ce6, 0x0df2].map((productId) => ({
  vendorId: 0x054c,
  productId,
  usagePage: 1,
  usage: 5,
}));

export async function chooseDualSense(signal, disconnected) {
  const [device] = await navigator.hid.requestDevice({ filters });
  if (!device || signal.aborted) return;
  await device.open();
  const pad = new DualSense(device);
  if (signal.aborted) {
    await pad.close();
    return;
  }
  navigator.hid.addEventListener(
    "disconnect",
    (event) => {
      if (event.device === device) disconnected(pad);
    },
    { signal: pad.events.signal },
  );
  device.addEventListener(
    "inputreport",
    (event) => {
      pad.input(event.reportId, event.data);
    },
    { signal: pad.events.signal },
  );
  // Bluetooth starts with compact reports until the calibration read.
  device.receiveFeatureReport(5).catch(() => {});
  return pad;
}

function outputReport(state, bluetooth, sequence) {
  if (!bluetooth) return state.slice();
  const bytes = new Uint8Array(77);
  bytes[0] = (sequence & 15) << 4;
  bytes[1] = 0x10;
  bytes.set(state, 2);
  // Sony Bluetooth output CRC includes the HID prefix and report ID.
  let crc = 0xffffffff;
  for (let i = -2; i < 73; i++) {
    crc ^= i === -2 ? 0xa2 : i === -1 ? 0x31 : bytes[i];
    for (let bit = 0; bit < 8; bit++) crc = (crc >>> 1) ^ (crc & 1 ? 0xedb88320 : 0);
  }
  new DataView(bytes.buffer).setUint32(73, ~crc, true);
  return bytes;
}

export class DualSense {
  events = new AbortController();
  index = 0;
  id = "DualSense";
  mapping = "standard";
  connected = false;
  fields = new Int32Array(8);
  touches = [null, null];
  rates = [0, 0];
  lastMotion = [0, 0];
  state = new Uint8Array(47);
  sequence = 0;
  constructor(device) {
    this.device = device;
    this.state[10] = this.state[21] = 5; // Trigger off
  }

  pause() {
    this.paused = true;
    return this.reset();
  }

  resume() {
    this.paused = false;
  }

  input(id, data) {
    if (this.paused) return;
    const compact = id === 1 && (data.byteLength === 9 || data.byteLength === 77);
    const o = id === 0x31 ? 1 : 0;
    if ((id !== 1 && id !== 0x31) || (!compact && data.byteLength < o + 54)) return;
    this.bluetooth = compact || id === 0x31;
    const byte = (i) => data.getUint8(o + i);
    const face = byte(compact ? 4 : 7),
      middle = byte(compact ? 5 : 8),
      system = byte(compact ? 6 : 9);
    const dpad = [1, 9, 8, 10, 2, 6, 4, 5][face & 15] ?? 0;
    this.fields[0] =
      dpad |
      ((face & 0x60) << 7) |
      ((face & 16) << 10) |
      ((face & 128) << 8) |
      ((middle & 3) << 8) |
      ((middle & 16) << 1) |
      ((middle & 32) >> 1) |
      (middle & 192) |
      ((system & 1) << 10);
    this.fields[1] = byte(compact ? 7 : 4);
    this.fields[2] = byte(compact ? 8 : 5);
    for (let i = 0; i < 4; i++) {
      const n = byte(i) - 128;
      const axis = (i % 2 ? -n : n) / (n < 0 ? 128 : 127);
      this.fields[i + 3] = Math.round(axis * (axis < 0 ? 32768 : 32767));
    }
    this.fields[7] = 1 | ((middle & 12) >> 1) | ((system & 2) << 2);
    this.sample = compact
      ? null
      : new DataView(data.buffer, data.byteOffset + o, data.byteLength - o);
    this.connected = true;
  }

  // Forward the latest sensor sample only at the rates requested by the host.
  extended(now, reliable, datagram) {
    const sample = this.sample;
    if (!sample) return;
    this.sample = null;
    const battery = sample.getUint8(52);
    if (battery !== this.battery) {
      this.battery = battery;
      const charging = battery >> 4;
      reliable(
        Uint8Array.of(
          18,
          0,
          charging <= 2 ? charging + 1 : 0,
          Math.min(100, (battery & 15) * 10 + 5),
        ),
      );
    }
    for (let i = 0; i < 2; i++) {
      const at = 32 + i * 4;
      const point = sample.getUint8(at) & 128 ? null : sample.getUint32(at, true);
      const old = this.touches[i];
      if (point !== old) {
        this.touches[i] = point;
        const pos = point ?? old;
        const msg = Uint8Array.of(16, 0, i, point === null ? 2 : old === null ? 0 : 1, 0, 0, 0, 0);
        const view = new DataView(msg.buffer);
        view.setUint16(4, Math.min(65535, (((pos >>> 8) & 4095) * 65535) / 1919), true);
        view.setUint16(6, Math.min(65535, ((pos >>> 20) * 65535) / 1079), true);
        reliable(msg);
      }
      if (!this.rates[i] || now - this.lastMotion[i] < 1000 / this.rates[i]) continue;
      this.lastMotion[i] = now;
      const motion = new Uint8Array(19);
      motion[0] = 17;
      motion[2] = i;
      const fields = new DataView(motion.buffer);
      fields.setUint32(3, now * 1000, true);
      for (let j = 0; j < 3; j++)
        fields.setFloat32(
          7 + j * 4,
          sample.getInt16(15 + i * 6 + j * 2, true) * (i ? 1 / 8192 : Math.PI / 2880),
          true,
        );
      datagram(motion);
    }
  }

  configure(tag, bytes) {
    if (tag === 4 && bytes.length === 3 && bytes[0] < 2) {
      this.rates[bytes[0]] = bytes[1] | (bytes[2] << 8);
      return;
    }
    if (tag === 3 && bytes.length === 3) {
      this.state[1] |= 4;
      this.state.set(bytes, 44);
    } else if (tag === 5 && bytes.length >= 1 && bytes.length <= 22) {
      // A partial update targets only the right trigger. Preserve a pending
      // left update if the previous write has not reached the device yet.
      if (!this.dirty) this.state[0] &= ~8;
      this.state[0] |= bytes.length > 11 ? 12 : 4;
      this.state.fill(0, 10, bytes.length > 11 ? 32 : 21);
      this.state.set(bytes, 10);
    } else return;
    this.write();
  }

  rumble(left, right, duration) {
    clearTimeout(this.stop);
    this.state[0] |= 3;
    this.state[2] = Math.round(right * 255);
    this.state[3] = Math.round(left * 255);
    if (duration) this.stop = setTimeout(() => this.rumble(0, 0, 0), duration);
    this.write();
  }

  // Keep one pending state while an OS write is in flight.
  write() {
    this.dirty = true;
    if (!this.writing)
      this.writing = this.flush().finally(() => {
        this.writing = null;
        if (this.dirty) this.write();
      });
    return this.writing;
  }

  async flush() {
    while (this.dirty) {
      this.dirty = false;
      try {
        await this.device.sendReport(
          this.bluetooth ? 0x31 : 2,
          outputReport(this.state, this.bluetooth, this.sequence++),
        );
      } catch {
        // Unplugging can reject an in-flight write.
      }
    }
  }

  reset() {
    clearTimeout(this.stop);
    this.connected = false;
    this.touches.fill(null);
    this.rates.fill(0);
    this.battery = undefined;
    this.sample = null;
    if (!this.state[0] && !this.state[1]) return;
    this.state[0] |= 12;
    this.state.fill(0, 2);
    this.state[10] = this.state[21] = 5;
    return this.write();
  }

  async close() {
    this.events.abort();
    await (this.paused ? this.writing : this.pause());
    await this.device.close().catch(() => {});
  }
}
