import { expect, test } from "bun:test";
import { GamepadForwarder, gamepadControllerKind, gamepadRumbleEffect } from "./gamepad";

function pad(index: number, mapping: GamepadMappingType = "standard") {
  return {
    axes: [-1, -1, 0.5, 1],
    buttons: Array.from({ length: 17 }, (_, button) => ({
      pressed: [0, 6, 12, 16].includes(button),
      touched: false,
      value: button === 6 ? 0.5 : button === 7 ? 1 : 0,
    })),
    connected: true,
    id: "Xbox Wireless Controller",
    index,
    mapping,
  };
}

test("reports whether the browser sees a supported controller", () => {
  const gamepad = new GamepadForwarder(() => true);
  expect(gamepad.sample([], 0)).toBe("waiting");
  expect(gamepad.sample([pad(1, "")], 1)).toBe("connected");
  expect(gamepad.sample([pad(1, ""), pad(2)], 2)).toBe("connected");
});

test("maps standard controls and repeats active snapshots every poll", () => {
  const messages: unknown[] = [];
  const gamepad = new GamepadForwarder((message) => Boolean(messages.push(message)));
  const controller = pad(10);
  gamepad.sample([null, controller], 0);
  gamepad.sample([controller], 16);
  const pads = [[0, 5121, 128, 255, -32768, 32767, 16384, -32768]];
  expect(messages).toEqual([
    { type: "gamepad", sequence: 0, pads },
    { type: "gamepad-sparse", sequence: 1, pads },
  ]);
  gamepad.sample([controller], 32);
  gamepad.sample([{ ...controller, axes: [NaN] }], 48);
  gamepad.sample([], 64);
  gamepad.release();
  expect(messages).toEqual([
    { type: "gamepad", sequence: 0, pads },
    { type: "gamepad-sparse", sequence: 1, pads },
    { type: "gamepad-sparse", sequence: 2, pads: [[0, 5121, 128, 255, 0, 0, 0, 0]] },
    { type: "gamepad", sequence: 3, pads: [] },
  ]);
});

test.each([
  "DualSense Wireless Controller Extended Gamepad",
  "DualShock 4 Wireless Controller",
  "DUALSHOCK4",
  "Wireless Controller",
  "Wireless Controller Extended Gamepad",
  "054c device (STANDARD GAMEPAD Vendor: 054c Product: 0ce6)",
  "PlayStation Controller",
])("identifies %s as a DualShock 4 target", (id) => {
  const messages: unknown[] = [];
  const gamepad = new GamepadForwarder((message) => Boolean(messages.push(message)));
  const controller = { ...pad(10), id };
  gamepad.sample([controller], 0);
  gamepad.sample(
    [
      {
        ...controller,
        buttons: [...controller.buttons, { pressed: true, touched: false, value: 1 }],
      },
    ],
    1,
  );
  const reports = [[0, 5121, 128, 255, -32768, 32767, 16384, -32768]];
  const extra = {
    slot: 0,
    leftTriggerPressed: true,
    rightTriggerPressed: false,
  };
  expect(messages).toEqual([
    {
      type: "gamepad",
      sequence: 0,
      pads: reports,
      dualShock4: [{ ...extra, touchpadPressed: false }],
    },
    {
      type: "gamepad-sparse",
      sequence: 1,
      pads: reports,
      dualShock4: [{ ...extra, touchpadPressed: true }],
    },
  ]);
});

test("bounds to four controllers, preserves slots, and retries a blocked release", () => {
  let blocked = false;
  const slots: number[][] = [];
  const gamepad = new GamepadForwarder((message) => {
    if ((message.type !== "gamepad" && message.type !== "gamepad-sparse") || blocked) return false;
    slots.push(message.pads.map((pad) => pad[0] ?? -1));
    return true;
  });
  gamepad.sample([pad(2), pad(3), pad(4), pad(8), pad(9)], 0);
  // Renumbered controllers keep their slots when the pad id is still present.
  gamepad.sample([pad(8), pad(3), pad(9)], 1);
  gamepad.sample([pad(8), pad(3), pad(9)], 2);
  blocked = true;
  gamepad.release();
  blocked = false;
  gamepad.release();
  expect(slots).toEqual([
    [0, 1, 2, 3],
    [0, 1, 2],
    [0, 1, 2],
    [0, 1, 2],
  ]);
});

test("repeats a change for 30ms, then heartbeats an unchanged pad about every 250ms", () => {
  const sentAt: number[] = [];
  const gamepad = new GamepadForwarder(() => Boolean(sentAt.push(now)));
  const controller = pad(0);
  let now = 0;
  for (; now <= 400; now += 20) gamepad.sample([controller], now);
  expect(sentAt).toEqual([0, 20, 280]);
  const pressed = { ...controller, axes: [0, 0, 0, 0] };
  for (; now <= 800; now += 20) gamepad.sample([pressed], now);
  expect(sentAt.slice(3)).toEqual([420, 440, 700]);
});

test("other input liveness suppresses redundant idle heartbeats", () => {
  const types: string[] = [];
  let inputLivenessAt = 0;
  const gamepad = new GamepadForwarder(
    (message) => Boolean(types.push(message.type)),
    undefined,
    () => inputLivenessAt,
  );
  const controller = pad(0);
  gamepad.sample([controller], 0);
  for (let now = 20; now <= 500; now += 20) {
    inputLivenessAt = now;
    gamepad.sample([controller], now);
  }
  expect(types).toEqual(["gamepad", "gamepad-sparse"]);
  inputLivenessAt = -Infinity;
  gamepad.sample([controller], 520);
  expect(types).toEqual(["gamepad", "gamepad-sparse", "gamepad-heartbeat"]);
});

test("forwards browser capabilities, touch contacts, and applies layout options", () => {
  const messages: any[] = [];
  const gamepad = new GamepadForwarder((message) => Boolean(messages.push(message)));
  gamepad.setExtendedOptions({ enabled: true, emulation: "xbox360", nintendoSwap: true });
  const controller = {
    ...pad(3),
    id: "DualSense Wireless Controller",
    vibrationActuator: { playEffect: async () => ({ preempted: false }) },
    touches: [
      { position: new Float32Array([-1, 1]) },
      { position: new Float32Array([1, -1]), pressed: false },
    ],
  };
  gamepad.sample([controller], 0);
  expect(messages[0]).toEqual({
    type: "gamepad-arrival",
    slot: 0,
    controllerKind: "dualSense",
    emulation: "xbox360",
    capabilities: 0x0005,
  });
  expect(messages[1]).toEqual({
    type: "gamepad-touch",
    slot: 0,
    pointer: 0,
    event: "down",
    x: 0,
    y: 65535,
  });
  const full = messages.find((message) => message.type === "gamepad");
  // Nintendo swap turns the original button 0 press into button 1's XInput B bit.
  expect(full?.pads[0]?.[1] & 0x2000).toBe(0x2000);
  expect(full?.pads[0]?.[1] & 0x1000).toBe(0);
  const touchCount = messages.filter((message) => message.type === "gamepad-touch").length;
  gamepad.sample([controller], 2);
  expect(messages.filter((message) => message.type === "gamepad-touch")).toHaveLength(touchCount);
  gamepad.sample([{ ...controller, touches: [] }], 4);
  expect(
    messages.some((message) => message.type === "gamepad-touch" && message.event === "up"),
  ).toBe(true);
  expect(gamepadControllerKind("Nintendo Switch Pro Controller")).toBe("nintendo");
});

test("creates bounded standard rumble effects with a continuous-effect watchdog", () => {
  expect(gamepadRumbleEffect(32768, 65535, 250)).toEqual({
    duration: 250,
    strongMagnitude: 32768 / 65535,
    weakMagnitude: 1,
    watchdogMs: 350,
  });
  expect(gamepadRumbleEffect(0, 0, 0).watchdogMs).toBe(750);
});

test("WebHID Sony controllers reserve a slot and suppress duplicate standard Sony pads", () => {
  const messages: any[] = [];
  const gamepad = new GamepadForwarder((message) => Boolean(messages.push(message)));
  expect(gamepad.claimExternalSlot("sony-webhid")).toBe(0);
  gamepad.setSonyExcludedIndexes([1]);
  gamepad.sample(
    [
      { ...pad(1), id: "DualSense Wireless Controller" },
      { ...pad(2), id: "Xbox Controller" },
    ],
    0,
  );
  const full = messages.find((message) => message.type === "gamepad");
  expect(full?.pads.map((entry: number[]) => entry[0])).toEqual([1]);
  gamepad.releaseExternalSlot(0);
  gamepad.setSonyExcludedIndexes([]);
  expect(gamepad.claimExternalSlot("sony-webhid")).toBe(0);
});

test("publishes WebHID slot state immediately without sequence ordering conflicts", () => {
  const messages: any[] = [];
  const gamepad = new GamepadForwarder((message) => Boolean(messages.push(message)));
  const slot = gamepad.claimExternalSlot("sony-webhid")!;
  gamepad.publishExternalState(slot, [slot, 0, 0, 0, 0, 0, 0, 0]);
  expect(messages).toEqual([]);
  gamepad.sample([], 0);
  gamepad.publishExternalState(slot, [slot, 1, 0, 0, 0, 0, 0, 0]);
  gamepad.publishExternalState(slot, [slot, 2, 0, 0, 0, 0, 0, 0]);
  expect(messages.map((message) => [message.type, message.sequence])).toEqual([
    ["gamepad", 0],
    ["gamepad-sparse", 1],
    ["gamepad-sparse", 2],
  ]);
  expect(messages.at(-1).pads).toEqual([[slot, 2, 0, 0, 0, 0, 0, 0]]);
});

test("retries touch release and preserves the second finger when touches are reordered", () => {
  const messages: any[] = [];
  let writable = true;
  const forwarder = new GamepadForwarder((message) => {
    if (!writable) return false;
    messages.push(message);
    return true;
  });
  forwarder.setExtendedOptions({ enabled: true });
  const first = { touchId: 10, position: new Float32Array([-1, 0]) };
  const second = { touchId: 20, position: new Float32Array([1, 0]) };
  forwarder.sample([{ ...pad(0), touches: [first, second] }], 0);
  messages.length = 0;
  writable = false;
  forwarder.sample([{ ...pad(0), touches: [second] }], 10);
  writable = true;
  forwarder.sample([{ ...pad(0), touches: [second] }], 20);
  expect(messages.filter((message) => message.type === "gamepad-touch")).toEqual([
    { type: "gamepad-touch", slot: 0, pointer: 0, event: "up", x: 0, y: 32768 },
  ]);
  messages.length = 0;
  forwarder.release();
  expect(messages.find((message) => message.type === "gamepad-touch")).toMatchObject({
    pointer: 1,
    event: "up",
  });
});

test("claiming an already sampled Sony pad reuses its slot and keeps the other player", () => {
  const messages: any[] = [];
  const forwarder = new GamepadForwarder((message) => Boolean(messages.push(message)));
  const pads = [0, 1].map((index) => ({ ...pad(index), id: "DualSense Wireless Controller" }));
  forwarder.sample(pads, 0);
  const slot = forwarder.claimExternalSlot("sony-webhid", 1)!;
  expect(slot).toBe(1);
  forwarder.setSonyExcludedIndexes([1]);
  forwarder.publishExternalState(slot, [slot, 0x1000, 0, 0, 0, 0, 0, 0]);
  forwarder.sample(pads, 2001);
  expect(messages.at(-1).pads.map((entry: number[]) => entry[0])).toEqual([0, 1]);
});

test("forwards Chromium typed-array touch movement", () => {
  const messages: any[] = [];
  const forwarder = new GamepadForwarder((message) => Boolean(messages.push(message)));
  forwarder.setExtendedOptions({ enabled: true });
  forwarder.sample(
    [{ ...pad(0), touches: [{ touchId: 1, position: new Float32Array([-1, -1]) }] }],
    0,
  );
  forwarder.sample(
    [{ ...pad(0), touches: [{ touchId: 1, position: new Float32Array([1, 1]) }] }],
    4,
  );
  expect(messages.filter((message) => message.type === "gamepad-touch")).toEqual([
    { type: "gamepad-touch", slot: 0, pointer: 0, event: "down", x: 0, y: 0 },
    { type: "gamepad-touch", slot: 0, pointer: 0, event: "move", x: 65535, y: 65535 },
  ]);
});
