import { DualSense, chooseDualSense } from "./dualsense.js";

const wire = { full: 2, sparse: 12, arrival: 15, feedback: 19 };

// Browser standard mapping to XInput. Triggers 6 and 7 have separate analog fields.
const buttons = [
  0x1000, 0x2000, 0x4000, 0x8000, 0x100, 0x200, 0, 0, 0x20, 0x10, 0x40, 0x80, 1, 2, 4, 8, 0x400,
];

function kind(id) {
  if (/dualsense|0ce6|0df2/i.test(id)) return 3;
  if (/dualshock|playstation|054c|^wireless controller$/i.test(id)) return 2;
  if (/xbox/i.test(id)) return 1;
  if (/nintendo|joy-con|switch pro/i.test(id)) return 4;
  return 0;
}

function read(pad, fields, playstation) {
  let mask = 0;
  for (let i = 0; i < buttons.length; i++) if (pad.buttons[i]?.pressed) mask |= buttons[i];
  fields[0] = mask;
  fields[1] = Math.round((pad.buttons[6]?.value ?? 0) * 255);
  fields[2] = Math.round((pad.buttons[7]?.value ?? 0) * 255);
  for (let i = 0; i < 4; i++) {
    const value = (pad.axes[i] ?? 0) * (i % 2 ? -1 : 1);
    fields[3 + i] = Math.round(value * (value < 0 ? 32768 : 32767));
  }
  fields[7] = playstation
    ? 1 | (fields[1] ? 2 : 0) | (fields[2] ? 4 : 0) | (pad.buttons[17]?.pressed ? 8 : 0)
    : 0;
}

// A sparse report is still absolute. An all-zero record cancels a held input
// even if an earlier release went missing. See docs/PROTOCOL.md, Gamepads.
function snapshot(slots, sequence, full) {
  const data = new Uint8Array(3 + 4 * 15);
  data[0] = full ? wire.full : wire.sparse;
  data[1] = sequence;
  let offset = 3;
  for (let i = 0; i < slots.length; i++) {
    const slot = slots[i];
    if (!slot) continue;
    data[2] |= 1 << i;
    const mask = offset;
    if (!full) offset++;
    for (let field = 0; field < 8; field++) {
      let value = slot.state[field];
      if (!full) {
        if (!value) continue;
        data[mask] |= 1 << field;
        if (field === 0) {
          while (value >= 128) {
            data[offset++] = (value & 127) | 128;
            value >>>= 7;
          }
        }
      }
      data[offset++] = value;
      if ((full && field === 0) || (field >= 3 && field <= 6)) data[offset++] = value >> 8;
    }
  }
  return data.subarray(0, offset);
}

async function vibrate(motor, effect, params) {
  try {
    if (effect) await motor.playEffect(effect, params);
    else await motor?.reset?.();
  } catch {
    // A disconnected or blocked actuator must not interrupt the video session.
  }
}

export function controllers(reliable, datagram, extended, showCount) {
  const slots = Array(4).fill(null);
  const fields = new Int32Array(8);
  // Sequence numbers belong to the host session, even across a focus change.
  const sequences = Array.from({ length: 4 }, () => []);
  let sequence = 0,
    lastFull = 0,
    lastSend = 0,
    changedAt = 0,
    retries = 0;

  function poll(pads, now) {
    let membership = false,
      changed = false;
    for (let i = 0; i < slots.length; i++) {
      const slot = slots[i];
      if (!slot) continue;
      const pad = pads[slot.index];
      if (!pad?.connected || pad.id !== slot.id || pad.mapping !== "standard") {
        vibrate(slot.motor);
        slots[i] = null;
        membership = true;
      }
    }
    for (const pad of pads) {
      if (!pad?.connected || pad.mapping !== "standard") continue;
      let i = slots.findIndex((slot) => slot?.index === pad.index);
      if (i < 0) {
        i = slots.indexOf(null);
        if (i < 0) continue;
        const type = kind(pad.id);
        const hid = pad instanceof DualSense ? pad : null;
        const motor = hid ?? pad.vibrationActuator;
        const effects = motor?.effects ?? ["dual-rumble"];
        const caps = hid
          ? 0xfd
          : motor?.playEffect
            ? Number(effects.includes("dual-rumble")) | (effects.includes("trigger-rumble") ? 2 : 0)
            : 0;
        slots[i] = {
          index: pad.index,
          id: pad.id,
          playstation: type === 2 || type === 3,
          state: new Int32Array(8),
          hid,
          motor,
          caps,
        };
        if (extended) reliable(new Uint8Array([wire.arrival, i, type, 0, caps, 0]));
        membership = true;
      }
      const slot = slots[i];
      if (slot.hid) fields.set(slot.hid.fields);
      else read(pad, fields, slot.playstation);
      for (let j = 0; j < fields.length; j++) {
        if (fields[j] !== slot.state[j]) {
          changed = true;
          slot.state.set(fields);
          break;
        }
      }
    }
    slots[0]?.hid?.extended(now, reliable, datagram);
    if (membership) showCount(slots.filter(Boolean).length);
    if (!membership && !slots.some(Boolean)) return false;
    if (changed || membership) {
      changedAt = now;
      retries = 2;
    }
    if (membership || now - lastFull >= 2000) {
      reliable(snapshot(slots, sequence++, true));
      lastFull = now;
    } else {
      const retry = retries && now - changedAt >= (retries === 2 ? 5 : 16);
      if (!changed && !retry && now - lastSend < 50) return true;
      if (retry) retries--;
      datagram(snapshot(slots, sequence++, false));
    }
    lastSend = now;
    return slots.some(Boolean);
  }

  function detach() {
    if (!slots.some(Boolean)) return;
    for (const slot of slots) {
      if (slot?.hid) slot.hid.pause();
      else if (slot) vibrate(slot.motor);
    }
    slots.fill(null);
    reliable(snapshot(slots, sequence++, true));
    showCount(0);
  }

  function feedback(data) {
    // Each motor pair has its own wrapping u32 sequence. A delayed packet
    // must not restart a motor after the game has stopped it.
    if (data.length < 12 || data[4] !== wire.feedback) return;
    const tag = data[5];
    const slot = slots[data[6]];
    const lane = sequences[data[6]];
    if (!lane || (tag !== 1 && tag !== 2)) return;
    if (data[7] !== (tag === 1 ? 6 : 4) || data.length !== 8 + data[7]) return;
    const bytes = new DataView(data.buffer, data.byteOffset, data.byteLength);
    const seq = bytes.getUint32(0, true);
    const prev = lane[tag];
    if (prev !== undefined && ((seq - prev) | 0) <= 0) return;
    lane[tag] = seq;
    if (!slot || !(slot.caps & tag)) return;
    const left = bytes.getUint16(8, true) / 65535;
    const right = bytes.getUint16(10, true) / 65535;
    const duration = left || right ? (tag === 1 && bytes.getUint16(12, true)) || 750 : 0;
    if (slot.hid) return slot.hid.rumble(left, right, duration);
    const effect = tag === 1 ? "dual-rumble" : "trigger-rumble";
    const strength =
      tag === 1
        ? { strongMagnitude: left, weakMagnitude: right }
        : { leftTrigger: left, rightTrigger: right };
    vibrate(slot.motor, effect, { duration, ...strength });
  }

  function configure(data) {
    if (data.length < 4 || data[0] !== wire.feedback || data.length !== 4 + data[3]) return;
    slots[data[2]]?.hid?.configure(data[1], data.subarray(4));
  }
  return { poll, detach, feedback, configure };
}

// No polling while disabled or out of focus. Browsers expose a newly attached
// controller only after the user presses a button or moves a stick.
export function enableControllers(button, sony, canvas, reliable, datagram, extended, signal) {
  let timer,
    hid,
    standard = false;
  const showCount = (count) => {
    button.textContent = !standard
      ? "Controllers"
      : count
        ? "Controllers · " + count
        : "Press a pad button";
    button.setAttribute("aria-pressed", String(standard));
    sony.setAttribute("aria-pressed", String(!!hid));
  };
  const pads = controllers(reliable, datagram, extended, showCount);
  function pause() {
    clearTimeout(timer);
    pads.detach();
    if (hid && !hid.paused) hid.pause();
  }
  function update() {
    clearTimeout(timer);
    if ((!standard && !hid) || document.hidden || !document.hasFocus()) return pause();
    hid?.resume();
    let devices;
    try {
      devices = hid ? [hid] : navigator.getGamepads();
    } catch {
      pause();
      standard = false;
      showCount(0);
      button.textContent = "Controllers blocked";
      button.disabled = true;
      return;
    }
    const active = pads.poll(devices, performance.now());
    if (standard && !active) {
      button.textContent = devices.some((pad) => pad?.connected)
        ? "Unsupported controller"
        : "Press a pad button";
    }
    timer = setTimeout(update, active || hid ? 4 : 250);
  }
  // The same physical device can appear through both APIs. Use one at a time.
  function select(generic, device) {
    pause();
    if (hid) hid.close();
    hid = device;
    standard = generic;
    showCount(0);
    if (!signal.aborted) {
      canvas.focus();
      update();
    }
  }
  button.hidden = !navigator.getGamepads;
  sony.hidden = !extended || !navigator.hid;
  button.disabled = sony.disabled = false;
  sony.textContent = "DualSense";
  showCount(0);
  button.addEventListener("click", () => select(!standard), { signal });
  sony.addEventListener(
    "click",
    async () => {
      if (hid) return select(false);
      sony.disabled = true;
      sony.textContent = "DualSense";
      try {
        const device = await chooseDualSense(signal, (pad) => {
          if (hid === pad) select(false);
        });
        if (device && !signal.aborted) select(false, device);
      } catch {
        if (!signal.aborted) sony.textContent = "Retry DualSense";
      } finally {
        if (!signal.aborted) sony.disabled = false;
      }
    },
    { signal },
  );
  for (const event of ["focus", "gamepadconnected", "gamepaddisconnected"]) {
    window.addEventListener(event, update, { signal });
  }
  window.addEventListener("blur", pause, { signal });
  document.addEventListener("visibilitychange", update, { signal });
  signal.addEventListener(
    "abort",
    () => {
      select(false);
      button.hidden = sony.hidden = true;
    },
    { once: true },
  );
  return pads;
}
