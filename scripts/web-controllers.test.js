import vectors from "../packages/protocol/test/gamepad-extended-vectors.json";
import { expect, test } from "bun:test";
import { controllers } from "../crates/nanoctl-agent/src/web_viewer/controllers.js";
import { DualSense } from "../crates/nanoctl-agent/src/web_viewer/dualsense.js";

function pad(index) {
  return {
    id: "Xbox Controller",
    index,
    mapping: "standard",
    connected: true,
    buttons: Array.from({ length: 17 }, () => ({ pressed: false, value: 0 })),
    axes: [0, 0, 0, 0],
  };
}

function session() {
  const reliable = [];
  const udp = [];
  const manager = controllers(
    (data) => reliable.push([...data]),
    (data) => udp.push([...data]),
    true,
    () => {},
  );
  return { ...manager, reliable, udp };
}

test("wire v3 preserves the player slot, retries a lost release and detaches reliably", () => {
  const { poll, detach, reliable, udp } = session();
  const player = pad(2);
  const devices = [pad(0), null, player];
  poll(devices, 0);
  devices[0] = null;
  player.buttons[0].pressed = true;
  player.buttons[12].pressed = true;
  player.buttons[7].value = 0.5;
  player.axes = [-1, -1, 0, 0];
  poll(devices, 1);
  // Slot 1 stays put. A + D-pad up, half trigger, left stick at top left.
  expect(reliable.at(-1)).toEqual([2, 1, 2, 1, 16, 0, 128, 0, 128, 255, 127, 0, 0, 0, 0, 0]);
  poll(devices, 6);
  expect(udp[0]).toEqual([12, 2, 2, 0x1d, 129, 32, 128, 0, 128, 255, 127]);
  devices[2] = pad(2);
  for (const now of [10, 15, 26, 76]) poll(devices, now);
  expect(udp.slice(1)).toEqual([3, 4, 5, 6].map((seq) => [12, seq, 2, 0]));
  detach();
  expect(reliable.at(-1)).toEqual([2, 7, 0]);
});

test("delayed rumble cannot restart stopped motors after the host sequence wraps", () => {
  const { poll, feedback, reliable } = session();
  const player = pad(0);
  const effects = [];
  player.vibrationActuator = {
    effects: ["dual-rumble", "trigger-rumble"],
    playEffect: (name, params) => effects.push([name, params.duration]),
  };
  poll([player], 0);
  expect(reliable[0]).toEqual([15, 0, 1, 0, 3, 0]);
  const start = Uint8Array.of(255, 255, 255, 255, 19, 1, 0, 6, 255, 255, 0, 0, 80, 0);
  feedback(start);
  feedback(Uint8Array.of(0, 0, 0, 0, 19, 1, 0, 6, 0, 0, 0, 0, 0, 0));
  feedback(start);
  feedback(Uint8Array.of(0, 0, 0, 0, 19, 2, 0, 4, 0, 0, 255, 255));
  expect(effects).toEqual([
    ["dual-rumble", 80],
    ["dual-rumble", 0],
    ["trigger-rumble", 750],
  ]);
});

test("WebHID relays raw DualSense inputs and resets both adaptive triggers on detach", async () => {
  for (const bluetooth of [false, true]) {
    const reports = [];
    const pad = new DualSense({ sendReport: async (id, bytes) => reports.push([id, bytes]) });
    const { poll, reliable, configure, detach, udp } = session();
    const data = new Uint8Array(bluetooth ? 77 : 63);
    const offset = Number(bluetooth);
    const input = () => pad.input(bluetooth ? 0x31 : 1, new DataView(data.buffer));
    data.set([128, 128, 128, 128, 70, 0, 0, 0x28, 4, 2], offset);
    data.set([1, 0x7f, 0x77, 0x43, 128], offset + 32);
    input();
    poll([pad], 0);
    expect(reliable[0]).toEqual([15, 0, 3, 0, 0xfd, 0]);
    expect(reliable).toContainEqual([16, 0, 0, 0, 255, 255, 255, 255]);
    expect(reliable.at(-1)).toEqual([2, 0, 1, 0, 16, 70, 0, 0, 0, 0, 0, 0, 0, 0, 0, 11]);
    configure(Uint8Array.of(19, 4, 0, 3, 1, 100, 0));
    data[offset + 22] = 32;
    input();
    poll([pad], 12);
    expect(new DataView(Uint8Array.from(udp[0]).buffer).getFloat32(7, true)).toBe(1);
    const triggers = [2, 32, 80, 0, 0, 0, 0, 0, 0, 0, 0, 1, 48, 5, 0, 0, 0, 0, 0, 0, 0, 0];
    configure(Uint8Array.of(19, 5, 0, 22, ...triggers));
    detach();
    await pad.writing;
    expect(reports.map(([id]) => id)).toEqual(bluetooth ? [49, 49] : [2, 2]);
    const start = bluetooth ? 12 : 10;
    expect(Array.from(reports[0][1].subarray(start, start + 22))).toEqual(triggers);
    if (bluetooth) expect(new DataView(reports[0][1].buffer).getUint32(73, true)).toBe(0xc1e0c100);
    expect(reports[1][1][start]).toBe(5);
    expect(reports[1][1][start + 11]).toBe(5);
    input();
    expect(poll([pad], 30)).toBe(false);
    pad.resume();
    expect(poll([pad], 40)).toBe(false);
    input();
    poll([pad], 50);
    expect(reliable.slice(-4, -1)).toEqual(reliable.slice(0, 3));
    configure(Uint8Array.of(19, 4, 0, 3, 1, 100, 0));
    input();
    poll([pad], 62);
    expect(udp.at(-2).slice(0, 3)).toEqual([17, 0, 1]);
    // Use the shared right-only fixture on our single WebHID slot.
    const right = Buffer.from(vectors.feedback.adaptiveTriggers.hex, "hex");
    right[2] = 0;
    configure(right);
    await pad.writing;
    expect(reports.at(-1)[1][start - 10] & 12).toBe(4);
    expect(Array.from(reports.at(-1)[1].subarray(start, start + 4))).toEqual([1, 16, 32, 48]);
  }
});
