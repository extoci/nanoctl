import {
  GAMEPAD_CAPABILITY,
  type ControlMessage,
  type GamepadControllerKind,
  type GamepadEmulation,
  type GamepadExtendedInput,
  type GamepadReport,
} from "@nanoctl/protocol";
import type { GamepadStateInput } from "./binary-input";

const XINPUT_BUTTONS = [
  0x1000, 0x2000, 0x4000, 0x8000, 0x0100, 0x0200, 0, 0, 0x0020, 0x0010, 0x0040, 0x0080, 0x0001,
  0x0002, 0x0004, 0x0008, 0x0400,
];
const MAX_SLOTS = 4;
/**
 * Briefly repeat a changed snapshot while bounded SCTP retransmission handles
 * loss. The window only anchors final state if every transport repair expires.
 */
const REPEAT_MS = 30;
/**
 * Unchanged pads send a one-byte heartbeat at this interval once the repeat
 * window ends. The host neutralizes pads after 750 ms of silence, so two
 * consecutive lost heartbeats are still tolerated.
 */
const KEEPALIVE_MS = 250;
/**
 * Full snapshots rebaseline sparse reporting. They ride the reliable control
 * lane, so they only need an occasional consistency refresh rather than
 * constant loss repair.
 */
const FULL_REFRESH_MS = 2_000;
type InputTouch = {
  position?: ArrayLike<number> | { x?: number; y?: number };
  x?: number;
  y?: number;
  pressed?: boolean;
  touchId?: number;
};
export type GamepadHapticActuator = {
  type?: string;
  playEffect?: (
    type: any,
    params?: { duration?: number; strongMagnitude?: number; weakMagnitude?: number },
  ) => Promise<unknown>;
  reset?: () => Promise<unknown>;
};
type InputPad = Pick<Gamepad, "axes" | "buttons" | "connected" | "id" | "index" | "mapping"> & {
  touches?: ArrayLike<InputTouch>;
  vibrationActuator?: GamepadHapticActuator;
};
type GamepadMessage = Extract<ControlMessage, { type: "gamepad" }>;
type GamepadHeartbeat = { type: "gamepad-heartbeat" };
type GamepadWireMessage = GamepadStateInput | GamepadHeartbeat | GamepadExtendedInput;
type DualShock4Pad = NonNullable<GamepadMessage["dualShock4"]>[number];
export type GamepadStatus = "waiting" | "connected" | "unsupported";

function isPlayStation(id: string): boolean {
  return (
    /\b(?:dualsense|dualshock\s*4?|playstation)\b|\bvendor:\s*054c\b/i.test(id) ||
    /^wireless controller(?: extended gamepad| gamepad)?$/i.test(id.trim())
  );
}

export function gamepadRumbleEffect(
  lowFrequency: number,
  highFrequency: number,
  durationMs: number,
) {
  return {
    duration: durationMs || 750,
    strongMagnitude: Math.min(1, Math.max(0, lowFrequency / 65535)),
    weakMagnitude: Math.min(1, Math.max(0, highFrequency / 65535)),
    watchdogMs: durationMs ? durationMs + 100 : 750,
  };
}

export function gamepadControllerKind(id: string): GamepadControllerKind {
  if (/dualsense|0ce6|0df2/i.test(id)) return "dualSense";
  if (isPlayStation(id)) return "dualShock4";
  if (/xbox/i.test(id)) return "xbox360";
  if (/nintendo|joy-con|switch pro/i.test(id)) return "nintendo";
  return "generic";
}

function touchCoordinate(value: number | undefined): number {
  return Math.round(((clamp(value, -1, 1) + 1) / 2) * 65535);
}

function clamp(value: number | undefined, min: number, max: number): number {
  return typeof value === "number" && Number.isFinite(value)
    ? Math.min(max, Math.max(min, value))
    : 0;
}

function axis(value: number | undefined, invert = false): number {
  const normalized = clamp(value, -1, 1) * (invert ? -1 : 1);
  return Math.round(normalized * (normalized < 0 ? 32768 : 32767)) || 0;
}

function report(pad: InputPad, slot: number, nintendoSwap = false): GamepadReport {
  const trigger = (index: number) => Math.round(clamp(pad.buttons[index]?.value, 0, 1) * 255);
  const faceSwap = [1, 0, 3, 2];
  const buttons = XINPUT_BUTTONS.reduce((mask, flag, index) => {
    const source = nintendoSwap && index < 4 ? (faceSwap[index] ?? index) : index;
    return mask | (pad.buttons[source]?.pressed ? flag : 0);
  }, 0);
  return [
    slot,
    buttons,
    trigger(6),
    trigger(7),
    axis(pad.axes[0]),
    axis(pad.axes[1], true),
    axis(pad.axes[2]),
    axis(pad.axes[3], true),
  ];
}

function slotStates(message: GamepadMessage) {
  const ds4 = new Map(message.dualShock4?.map((pad) => [pad.slot, pad]) ?? []);
  return new Map(
    message.pads.map((report) => {
      const slot = report[0];
      const extension = ds4.get(slot);
      return [
        slot,
        {
          report,
          flags: extension
            ? 1 |
              (extension.leftTriggerPressed ? 2 : 0) |
              (extension.rightTriggerPressed ? 4 : 0) |
              (extension.touchpadPressed ? 8 : 0)
            : 0,
        },
      ];
    }),
  );
}

function sameSlot(
  left: { report: GamepadReport; flags: number } | undefined,
  right: { report: GamepadReport; flags: number } | undefined,
): boolean {
  return (
    left?.flags === right?.flags &&
    !!left === !!right &&
    (!left ||
      !right ||
      left.report.every((value, field) => field === 0 || value === right.report[field]))
  );
}

function sameMessage(left: GamepadMessage, right: GamepadMessage): boolean {
  const leftSlots = slotStates(left);
  const rightSlots = slotStates(right);
  return (
    leftSlots.size === rightSlots.size &&
    [...leftSlots].every(([slot, state]) => sameSlot(state, rightSlots.get(slot)))
  );
}

function changedSlots(
  baseline: GamepadMessage,
  current: GamepadMessage,
): { topology: boolean; slots: Set<number> } {
  const before = slotStates(baseline);
  const after = slotStates(current);
  const slots = new Set<number>();
  let topology = before.size !== after.size;
  for (const slot of new Set([...before.keys(), ...after.keys()])) {
    if (!before.has(slot) || !after.has(slot)) topology = true;
    if (!sameSlot(before.get(slot), after.get(slot))) slots.add(slot);
  }
  return { topology, slots };
}

function subset(message: GamepadMessage, slots: Set<number>): GamepadMessage {
  return {
    type: "gamepad",
    pads: message.pads.filter(([slot]) => slots.has(slot)),
    ...(message.dualShock4?.length && {
      dualShock4: message.dualShock4.filter(({ slot }) => slots.has(slot)),
    }),
  };
}

/**
 * A slot is one virtual controller on the host, tracked by browser pad identity rather than by
 * position: `navigator.getGamepads()` renumbers pads as devices come and go, so identity keeps a
 * pad that re-enumerates on the same host controller instead of unplugging and replugging it.
 */
type TrackedPad = { index: number; id: string };

/**
 * Maps browser gamepads onto host-side virtual controller slots and publishes their state.
 *
 * Slots that go silent are released by omission: a report list without a slot detaches that slot's
 * virtual controller on the host. `release` instead zeroes the occupied slots — the controllers
 * stay plugged in and go idle — which is what a transient disconnect or window blur wants.
 * `detach` is the opposite and is reserved for an explicit "gamepad off"/session end.
 */
export class GamepadForwarder {
  private readonly slots: (TrackedPad | undefined)[] = Array.from({
    length: MAX_SLOTS,
  });
  private sentSlots = new Set<number>();
  private lastSentEmpty = true;
  private lastSent: GamepadMessage | null = null;
  private baseline: GamepadMessage | null = null;
  private sequence = 0;
  private changedAt = -Infinity;
  private sentAt = -Infinity;
  private fullAt = -Infinity;
  private extended = false;
  private emulation: GamepadEmulation = "auto";
  private nintendoSwap = false;
  private arrivals = new Map<number, string>();
  private touches = new Map<number, ({ id: number; x: number; y: number } | undefined)[]>();
  private excludedSonyIndexes = new Set<number>();
  private externalPads = new Map<number, { report: GamepadReport; dualShock4?: DualShock4Pad }>();
  private currentPads = new Map<number, { report: GamepadReport; dualShock4?: DualShock4Pad }>();
  private externalBaseline = new Set<number>();
  private sampled = false;

  constructor(
    private readonly send: (message: GamepadWireMessage) => boolean,
    private readonly timing: {
      repeatMs: number;
      keepaliveMs: number;
      heartbeat: boolean;
      sparse?: boolean;
      fullRefreshMs?: number;
    } = {
      repeatMs: REPEAT_MS,
      keepaliveMs: KEEPALIVE_MS,
      heartbeat: true,
    },
    /** Latest viewer-to-host input packet time; any input proves the same liveness as a heartbeat. */
    private readonly inputLivenessAt?: () => number,
  ) {}

  setExtendedOptions(options: {
    enabled: boolean;
    emulation?: GamepadEmulation;
    nintendoSwap?: boolean;
  }): void {
    const emulation = options.emulation ?? "auto";
    const nintendoSwap = options.nintendoSwap ?? false;
    if (
      this.extended === options.enabled &&
      this.emulation === emulation &&
      this.nintendoSwap === nintendoSwap
    )
      return;
    this.extended = options.enabled;
    this.emulation = emulation;
    this.nintendoSwap = nintendoSwap;
    this.arrivals.clear();
  }

  setSonyExcludedIndexes(indexes: readonly number[]): void {
    this.excludedSonyIndexes = new Set(indexes);
  }

  claimExternalSlot(id: string, standardIndex?: number): number | null {
    const existing =
      standardIndex === undefined
        ? -1
        : this.slots.findIndex((tracked) => tracked?.index === standardIndex);
    const slot =
      existing >= 0
        ? existing
        : this.slots.findIndex(
            (tracked, index) => tracked === undefined && !this.sentSlots.has(index),
          );
    if (slot === -1) return null;
    this.slots[slot] = { index: -1000 - slot, id };
    this.arrivals.delete(slot);
    this.touches.delete(slot);
    this.currentPads.delete(slot);
    return slot;
  }

  setExternalState(slot: number, report: GamepadReport, dualShock4?: DualShock4Pad): void {
    if (this.slots[slot]?.index !== -1000 - slot) return;
    this.externalPads.set(slot, { report, ...(dualShock4 ? { dualShock4 } : {}) });
  }

  publishExternalState(slot: number, report: GamepadReport, dualShock4?: DualShock4Pad): void {
    if (this.slots[slot]?.index !== -1000 - slot) return;
    const entry = { report, ...(dualShock4 ? { dualShock4 } : {}) };
    this.externalPads.set(slot, entry);
    this.currentPads.set(slot, entry);
    if (!this.sampled) return;
    if (!this.externalBaseline.has(slot) || this.lastSent === null) {
      const pads = [...this.currentPads.values()].map((item) => item.report);
      const ds4 = [...this.currentPads.values()]
        .map((item) => item.dualShock4)
        .filter((item): item is DualShock4Pad => !!item);
      if (this.sendState({ type: "gamepad", pads, ...(ds4.length && { dualShock4: ds4 }) }, false))
        this.externalBaseline.add(slot);
      return;
    }
    this.sendState(
      {
        type: "gamepad",
        pads: [report],
        ...(dualShock4 && { dualShock4: [dualShock4] }),
      },
      true,
    );
  }

  releaseExternalSlot(slot: number): void {
    if (this.slots[slot]?.index !== -1000 - slot) return;
    this.slots[slot] = undefined;
    this.sentSlots.delete(slot);
    this.arrivals.delete(slot);
    this.touches.delete(slot);
    this.externalPads.delete(slot);
    this.currentPads.delete(slot);
    this.externalBaseline.delete(slot);
  }

  actuatorForSlot(slot: number): GamepadHapticActuator | undefined {
    const tracked = this.slots[slot];
    if (!tracked) return undefined;
    const pads = navigator.getGamepads?.();
    return pads ? (pads[tracked.index] as InputPad | null)?.vibrationActuator : undefined;
  }

  private capabilities(pad: InputPad): number {
    return (
      (pad.vibrationActuator?.playEffect ? GAMEPAD_CAPABILITY.rumble : 0) |
      (pad.touches && pad.touches.length > 0 ? GAMEPAD_CAPABILITY.touchpad : 0)
    );
  }

  private sendArrival(slot: number, pad: InputPad): void {
    if (!this.extended) return;
    const kind = gamepadControllerKind(pad.id);
    const emulation =
      this.emulation !== "auto"
        ? this.emulation
        : kind === "dualSense" || kind === "dualShock4"
          ? "dualShock4"
          : "xbox360";
    const capabilities = this.capabilities(pad);
    const signature = `${kind}:${emulation}:${capabilities}`;
    if (this.arrivals.get(slot) === signature) return;
    if (this.send({ type: "gamepad-arrival", slot, controllerKind: kind, emulation, capabilities }))
      this.arrivals.set(slot, signature);
  }

  private sendTouches(slot: number, pad: InputPad): void {
    if (!this.extended || !pad.touches) return;
    const previous = this.touches.get(slot) ?? [];
    const contacts = Array.from(pad.touches)
      .filter((touch) => touch.pressed !== false)
      .slice(0, 2)
      .map((touch, index) => ({
        id: touch.touchId ?? index,
        x: touchCoordinate(
          touch.position && "length" in touch.position
            ? touch.position[0]
            : (touch.position?.x ?? touch.x),
        ),
        y: touchCoordinate(
          touch.position && "length" in touch.position
            ? touch.position[1]
            : (touch.position?.y ?? touch.y),
        ),
      }));
    const pending = new Map(contacts.map((touch) => [touch.id, touch]));
    const next = [...previous];
    // Retain pointer ownership by touchId when the browser compacts its array.
    // Only change cached state after the reliable channel accepts the event.
    for (let pointer = 0; pointer < 2; pointer++) {
      const prior = previous[pointer];
      if (!prior) continue;
      const contact = pending.get(prior.id);
      if (contact) {
        pending.delete(prior.id);
        if (
          (prior.x !== contact.x || prior.y !== contact.y) &&
          this.send({
            type: "gamepad-touch",
            slot,
            pointer,
            event: "move",
            x: contact.x,
            y: contact.y,
          })
        )
          next[pointer] = contact;
      } else if (
        this.send({
          type: "gamepad-touch",
          slot,
          pointer,
          event: "up",
          x: prior.x,
          y: prior.y,
        })
      )
        next[pointer] = undefined;
    }
    for (const contact of pending.values()) {
      const pointer = [0, 1].find((index) => !next[index]);
      if (pointer === undefined) break;
      if (
        this.send({
          type: "gamepad-touch",
          slot,
          pointer,
          event: "down",
          x: contact.x,
          y: contact.y,
        })
      )
        next[pointer] = contact;
    }
    this.touches.set(slot, next);
  }

  sample(pads: ArrayLike<InputPad | null>, now: number): GamepadStatus {
    const available = new Map<number, InputPad>();
    let unsupported = false;
    for (const pad of Array.from(pads)) {
      if (!pad?.connected) continue;
      if (this.excludedSonyIndexes.has(pad.index)) continue;
      // Non-standard browser layouts still use the common positional fallback;
      // this covers most Xbox/PlayStation/Nintendo pads instead of rejecting them.
      available.set(pad.index, pad);
      unsupported = unsupported || pad.mapping !== "standard";
    }
    const unclaimed = new Map(available);
    for (let slot = 0; slot < this.slots.length; slot++) {
      const tracked = this.slots[slot];
      if (!tracked) continue;
      if (tracked.index < 0) continue;
      const current = unclaimed.get(tracked.index);
      if (current?.id === tracked.id) {
        unclaimed.delete(tracked.index);
        continue;
      }
      const moved = [...unclaimed.values()].find((pad) => pad.id === tracked.id);
      if (moved) {
        this.slots[slot] = { index: moved.index, id: moved.id };
        unclaimed.delete(moved.index);
      } else {
        this.slots[slot] = undefined;
        this.arrivals.delete(slot);
        this.touches.delete(slot);
      }
    }
    for (const pad of unclaimed.values()) {
      const free = this.slots.findIndex(
        (tracked, slot) => tracked === undefined && !this.sentSlots.has(slot),
      );
      if (free === -1) break;
      this.slots[free] = { index: pad.index, id: pad.id };
    }
    const reports: GamepadReport[] = [];
    const dualShock4: DualShock4Pad[] = [];
    this.currentPads.clear();
    this.slots.forEach((tracked, slot) => {
      const pad = tracked === undefined ? undefined : available.get(tracked.index);
      if (!tracked) return;
      if (tracked.index < 0) {
        const external = this.externalPads.get(slot);
        if (external) {
          this.currentPads.set(slot, external);
          reports.push(external.report);
          if (external.dualShock4) dualShock4.push(external.dualShock4);
        }
        return;
      }
      if (!pad) return;
      this.sendArrival(slot, pad);
      this.sendTouches(slot, pad);
      const standardReport = report(pad, slot, this.nintendoSwap);
      reports.push(standardReport);
      this.currentPads.set(slot, { report: standardReport });
      if (isPlayStation(tracked.id)) {
        const ds4 = {
          slot,
          leftTriggerPressed: pad.buttons[6]?.pressed ?? false,
          rightTriggerPressed: pad.buttons[7]?.pressed ?? false,
          touchpadPressed: pad.buttons[17]?.pressed ?? false,
        };
        dualShock4.push(ds4);
        this.currentPads.set(slot, { report: standardReport, dualShock4: ds4 });
      }
    });
    this.flush(
      {
        type: "gamepad",
        pads: reports,
        ...(dualShock4.length && { dualShock4 }),
      },
      now,
    );
    this.sampled = true;
    return available.size || this.externalPads.size
      ? "connected"
      : unsupported
        ? "unsupported"
        : "waiting";
  }

  /** Force the next sample to publish full state after a transport or input restart. */
  resume(): void {
    this.lastSent = null;
    this.baseline = null;
    this.changedAt = -Infinity;
    this.sentAt = -Infinity;
    this.fullAt = -Infinity;
    this.arrivals.clear();
    this.touches.clear();
    this.externalBaseline.clear();
  }

  /** Zero every occupied slot without detaching it: the host keeps an idle controller. */
  release(): void {
    for (const slot of this.touches.keys()) {
      this.sendTouches(slot, { touches: [] } as unknown as InputPad);
    }
    const pads: GamepadReport[] = [];
    const dualShock4: DualShock4Pad[] = [];
    this.slots.forEach((tracked, slot) => {
      if (!tracked) return;
      pads.push([slot, 0, 0, 0, 0, 0, 0, 0]);
      if (isPlayStation(tracked.id)) {
        dualShock4.push({
          slot,
          leftTriggerPressed: false,
          rightTriggerPressed: false,
          touchpadPressed: false,
        });
      }
    });
    this.flush({ type: "gamepad", pads, ...(dualShock4.length && { dualShock4 }) }, 0);
  }

  /** Tell the host to unplug every slot and forget the pad-to-slot mapping. */
  detach(): void {
    this.flush({ type: "gamepad", pads: [] }, 0);
    this.slots.fill(undefined);
    this.sentSlots.clear();
    this.arrivals.clear();
    this.touches.clear();
    this.currentPads.clear();
    this.externalPads.clear();
    this.externalBaseline.clear();
  }

  private sendState(message: GamepadMessage, sparse: boolean): boolean {
    const wire = {
      ...message,
      type: sparse ? "gamepad-sparse" : "gamepad",
      sequence: this.sequence,
    } as GamepadStateInput;
    if (!this.send(wire)) return false;
    this.sequence = (this.sequence + 1) & 0xff;
    return true;
  }

  private flush(message: GamepadMessage, now: number): void {
    const { pads } = message;
    // Active state uses an unordered lossy lane. Full snapshots rebase the
    // receiver; sparse snapshots carry only slots changed since that baseline
    // (plus slots in the latest transition), so every received sparse packet
    // repairs earlier sparse loss without giving up exact controller state.
    if (!pads.length && this.lastSentEmpty) return;
    if (pads.length) {
      if (!this.lastSent || !sameMessage(message, this.lastSent)) this.changedAt = now;
      else if (
        now - this.changedAt >= this.timing.repeatMs &&
        now - this.sentAt < this.timing.keepaliveMs
      )
        return;
      else if (
        this.timing.heartbeat &&
        now - this.changedAt >= this.timing.repeatMs &&
        now - this.fullAt < (this.timing.fullRefreshMs ?? FULL_REFRESH_MS)
      ) {
        const inputLivenessAt = this.inputLivenessAt?.() ?? -Infinity;
        if (now - inputLivenessAt < this.timing.keepaliveMs) return;
        if (this.send({ type: "gamepad-heartbeat" })) this.sentAt = now;
        return;
      }
    }
    const diff = this.baseline
      ? changedSlots(this.baseline, message)
      : { topology: true, slots: new Set<number>() };
    const full =
      !pads.length ||
      !this.baseline ||
      diff.topology ||
      this.timing.sparse === false ||
      now - this.fullAt >= (this.timing.fullRefreshMs ?? FULL_REFRESH_MS);
    let outgoing = message;
    if (!full) {
      const slots = new Set(diff.slots);
      if (this.lastSent) {
        for (const slot of changedSlots(this.lastSent, message).slots) slots.add(slot);
      }
      if (!slots.size) {
        // The first full snapshot is repeated through the loss-repair window
        // too; after that this branch is unreachable because either the state
        // is unchanged (heartbeat/throttled) or a transition names its slots.
        for (const [slot] of message.pads) slots.add(slot);
      }
      outgoing = subset(message, slots);
    }
    if (this.sendState(outgoing, !full)) {
      this.lastSentEmpty = !pads.length;
      this.lastSent = pads.length ? structuredClone(message) : null;
      if (full) {
        this.baseline = structuredClone(message);
        for (const slot of this.externalPads.keys()) this.externalBaseline.add(slot);
      }
      this.sentAt = now;
      this.fullAt = full ? now : this.fullAt;
      this.sentSlots = new Set(pads.map(([slot]) => slot));
    }
  }
}
