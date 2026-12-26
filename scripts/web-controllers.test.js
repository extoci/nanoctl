import { expect, test } from "bun:test";
import { controllers } from "../crates/nanoctl-agent/src/web_viewer/controllers.js";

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
