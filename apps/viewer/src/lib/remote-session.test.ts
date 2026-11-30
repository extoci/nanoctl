import { afterEach, describe, expect, spyOn, test } from "bun:test";

import { encodeGamepadFeedback, decodeGamepadExtendedInput } from "@nanoctl/protocol";
import { RemoteSessionController, wheelPixels, type HostSignalRow } from "./remote-session";
import { attachDataChannelVideo, attachWebCodecsVideo } from "./webcodecs-video";

const originalWindow = globalThis.window;
const originalDocument = globalThis.document;
const originalMediaStream = globalThis.MediaStream;
const originalNavigator = globalThis.navigator;
const originalVideoDecoder = (globalThis as { VideoDecoder?: unknown }).VideoDecoder;
const originalEncodedVideoChunk = (globalThis as { EncodedVideoChunk?: unknown }).EncodedVideoChunk;
const originalMediaStreamTrackGenerator = (globalThis as { MediaStreamTrackGenerator?: unknown })
  .MediaStreamTrackGenerator;

afterEach(() => {
  defineGlobal("window", originalWindow);
  defineGlobal("document", originalDocument);
  defineGlobal("MediaStream", originalMediaStream);
  defineGlobal("navigator", originalNavigator);
  defineGlobal("VideoDecoder", originalVideoDecoder);
  defineGlobal("EncodedVideoChunk", originalEncodedVideoChunk);
  defineGlobal("MediaStreamTrackGenerator", originalMediaStreamTrackGenerator);
});

describe("remote session lifecycle", () => {
  test("uses the selected video ICE pair and distinguishes missing RTT from zero latency", async () => {
    const intervals: (() => void)[] = [];
    installBrowserGlobals((callback) => {
      intervals.push(callback);
      return 0;
    });
    const peer = new FakePeer();
    const video = new FakeVideo();
    const controller = new RemoteSessionController({
      sessionId: "session",
      controllerEpoch: "controller",
      displays: [],
      iceServers: [],
      video: video as unknown as HTMLVideoElement,
      operations: { sendSignal: async () => null, endSession: async () => null },
      peerFactory: () => peer as unknown as RTCPeerConnection,
      onSnapshot: () => {},
    });
    await controller.start();
    peer.stats.set("video", {
      id: "video",
      type: "inbound-rtp",
      timestamp: 1_000,
      kind: "video",
      transportId: "transport",
    });
    for (const callback of intervals) callback();
    await flushSignals();
    expect(controller.snapshot.metrics).toMatchObject({ route: "unknown", rttMs: null });

    peer.stats.set("transport", {
      type: "transport",
      selectedCandidatePairId: "selected",
    });
    peer.stats.set("other", {
      type: "candidate-pair",
      state: "succeeded",
      nominated: true,
      currentRoundTripTime: 0.5,
    });
    peer.stats.set("selected", {
      type: "candidate-pair",
      localCandidateId: "local",
      remoteCandidateId: "remote",
      currentRoundTripTime: 0.042,
    });
    peer.stats.set("local", { type: "local-candidate", candidateType: "relay" });
    peer.stats.set("remote", { type: "remote-candidate", candidateType: "host" });
    for (const callback of intervals) callback();
    await flushSignals();
    expect(controller.snapshot.metrics).toMatchObject({ route: "relay", rttMs: 42 });
    await controller.stop();
  });

  test("direct video stats publish even when inbound RTP stats are unavailable", async () => {
    const intervals: (() => void)[] = [];
    installBrowserGlobals((callback) => {
      intervals.push(callback);
      return intervals.length;
    });
    const peer = new FakePeer();
    const video = new FakeVideo();
    const controller = new RemoteSessionController({
      sessionId: "session",
      controllerEpoch: "controller",
      displays: [],
      iceServers: [],
      video: video as unknown as HTMLVideoElement,
      operations: { sendSignal: async () => null, endSession: async () => null },
      peerFactory: () => peer as unknown as RTCPeerConnection,
      onSnapshot: () => {},
    });
    await controller.start();
    let linkLossCalls = 0;
    (
      controller as unknown as {
        webCodecsVideo: {
          directDataChannel: boolean;
          stats: () => Record<string, unknown>;
          takeLinkLoss: () => { loss: number; lost: number; received: number };
          drop: () => void;
        };
      }
    ).webCodecsVideo = {
      directDataChannel: true,
      stats: () => ({
        bytes: 12_000,
        decoded: 30,
        width: 1280,
        height: 720,
        codec: "h264",
        packetsLost: 0,
        dropped: 0,
        decodeTimeMs: 30,
        decodeTimedFrames: 30,
      }),
      takeLinkLoss: () => {
        linkLossCalls += 1;
        return { loss: 0.02, lost: 1, received: 49 };
      },
      drop: () => {},
    };

    peer.stats.set("transport", {
      type: "transport",
      selectedCandidatePairId: "pair-1",
    });
    peer.stats.set("pair-1", {
      type: "candidate-pair",
      state: "succeeded",
      nominated: true,
      localCandidateId: "local-1",
      remoteCandidateId: "remote-1",
      currentRoundTripTime: 0.008,
    });
    peer.stats.set("local-1", { type: "local-candidate", candidateType: "host" });
    peer.stats.set("remote-1", { type: "remote-candidate", candidateType: "srflx" });
    const control = peer.channels.get("nanoctl.control.v1")!;
    control.onopen?.();

    for (const callback of intervals) callback();
    await flushSignals();

    const linkStats = control.sent
      .map((message) => JSON.parse(message))
      .find((message) => message.type === "link-stats");
    expect(linkStats).toMatchObject({ loss: 0.02, lost: 1, received: 49, rttMs: 8 });
    expect(linkLossCalls).toBe(1);
    const internals = controller as unknown as { lastLinkStatsReportAt: number };
    internals.lastLinkStatsReportAt = performance.now();
    for (const callback of intervals) callback();
    await flushSignals();
    expect(linkLossCalls).toBe(1);
    internals.lastLinkStatsReportAt = performance.now() - 1_001;
    for (const callback of intervals) callback();
    await flushSignals();
    expect(linkLossCalls).toBe(2);
    expect(controller.snapshot.metrics).toMatchObject({
      resolution: "1280×720",
      codec: "H.264",
      decoder: "WebCodecs",
      lossPercent: 2,
      packetsLost: 0,
      framesDropped: 0,
      rttMs: 8,
      route: "direct",
    });
    await controller.stop();
  });

  test("audio is recvonly when advertised, even for view-only sessions", async () => {
    installBrowserGlobals();
    for (const enabled of [false, true]) {
      const peer = new FakePeer();
      const video = new FakeVideo();
      const sources: unknown[] = [];
      const audio = {
        srcObject: null as unknown,
        muted: true,
        play: async () => {},
        pause: () => {},
      };
      const controller = new RemoteSessionController({
        sessionId: "session",
        controllerEpoch: "controller",
        displays: [],
        iceServers: [],
        video: video as unknown as HTMLVideoElement,
        audio: audio as unknown as HTMLAudioElement,
        onAudioTrackChange: () => sources.push(audio.srcObject),
        systemAudioEnabled: enabled,
        remoteInputPolicy: false,
        operations: { sendSignal: async () => null, endSession: async () => null },
        peerFactory: () => peer as unknown as RTCPeerConnection,
        onSnapshot: () => {},
      });
      await controller.start();
      expect(peer.transceivers).toEqual(
        enabled
          ? [
              ["video", "recvonly"],
              ["audio", "recvonly"],
            ]
          : [["video", "recvonly"]],
      );
      peer.ontrack?.({
        receiver: { playoutDelayHint: 1, jitterBufferTarget: 100 },
        streams: [],
        track: { kind: "audio" },
      } as unknown as RTCTrackEvent);
      expect(audio.srcObject instanceof FakeMediaStream).toBe(enabled);
      expect(sources).toEqual(enabled ? [audio.srcObject] : []);
      expect(video.srcObject).toBeNull();
      expect(audio.muted).toBe(true);
      await controller.stop();
      expect(audio.srcObject).toBeNull();
      if (enabled) expect(sources.at(-1)).toBeNull();
    }
  });

  test("publishes audio preference when control opens and when it changes", async () => {
    installBrowserGlobals();
    for (const initialAudioEnabled of [false, true]) {
      const peer = new FakePeer();
      const controller = new RemoteSessionController({
        sessionId: "session",
        controllerEpoch: "controller",
        displays: [],
        iceServers: [],
        video: new FakeVideo() as unknown as HTMLVideoElement,
        initialAudioEnabled,
        operations: { sendSignal: async () => null, endSession: async () => null },
        peerFactory: () => peer as unknown as RTCPeerConnection,
        onSnapshot: () => {},
      });
      await controller.start();
      const channel = peer.channels.get("nanoctl.control.v1")!;
      channel.sent = [];
      channel.onopen?.();
      expect(channel.sent.map((message) => JSON.parse(message))).toContainEqual({
        type: "audio",
        enabled: initialAudioEnabled,
      });
      channel.sent = [];
      expect(controller.setAudioEnabled(!initialAudioEnabled)).toBe(true);
      expect(channel.sent.map((message) => JSON.parse(message))).toContainEqual({
        type: "audio",
        enabled: !initialAudioEnabled,
      });
      await controller.stop();
    }
  });

  test("publishes physical viewport dimensions when control opens", async () => {
    installBrowserGlobals();
    Object.assign(window, { devicePixelRatio: 2 });
    const peer = new FakePeer();
    const video = Object.assign(new FakeVideo(), {
      getBoundingClientRect: () => ({ width: 640, height: 360 }),
    });
    const controller = new RemoteSessionController({
      sessionId: "session",
      controllerEpoch: "controller",
      displays: [
        {
          id: "display",
          name: "Display",
          width: 1920,
          height: 1080,
          scaleFactor: 1,
          primary: true,
        },
      ],
      iceServers: [],
      video: video as unknown as HTMLVideoElement,
      operations: { sendSignal: async () => null, endSession: async () => null },
      peerFactory: () => peer as unknown as RTCPeerConnection,
      onSnapshot: () => {},
    });
    await controller.start();
    peer.channels.get("nanoctl.control.v1")!.onopen?.();
    expect(
      peer.channels.get("nanoctl.control.v1")!.sent.map((message) => JSON.parse(message)),
    ).toContainEqual({ type: "quality", maxWidth: 1280, maxHeight: 720 });
    await controller.stop();
  });

  test("clipboard is control-only and sends text before a remote paste key", async () => {
    installBrowserGlobals();
    Object.assign(document, { hasFocus: () => true });
    defineGlobal("navigator", {
      clipboard: { readText: async () => "local paste", writeText: async () => {} },
    });
    for (const [mayControl, remoteInput] of [
      [false, true],
      [true, false],
      [false, false],
      [true, true],
    ]) {
      const peer = new FakePeer();
      const video = new FakeVideo();
      const controller = new RemoteSessionController({
        sessionId: "session",
        controllerEpoch: "controller",
        displays: [],
        iceServers: [],
        video: video as unknown as HTMLVideoElement,
        clipboardEnabled: true,
        remoteInputPolicy: mayControl,
        remoteInputEnabled: remoteInput,
        operations: { sendSignal: async () => null, endSession: async () => null },
        peerFactory: () => peer as unknown as RTCPeerConnection,
        onSnapshot: () => {},
      });
      await controller.start();
      expect(peer.channels.has("nanoctl.clipboard.v1")).toBe(!!mayControl && !!remoteInput);
      if (mayControl && remoteInput) {
        pressKey("keydown", video, { code: "KeyV", key: "v", ctrlKey: true });
        await flushSignals();
        expect(peer.sent.map(([label]) => label)).toEqual([
          "nanoctl.clipboard.v1",
          "nanoctl.control.v1",
        ]);
        expect(JSON.parse(peer.sent[0]![1]).text).toBe("local paste");
      }
      await controller.stop();
    }
  });

  test("gamepad polling resumes by itself when the connection recovers", async () => {
    const intervalCallbacks: (() => void)[] = [];
    installBrowserGlobals((callback) => {
      intervalCallbacks.push(callback);
      return intervalCallbacks.length;
    });
    const flushGamepadPoll = () => {
      for (const callback of intervalCallbacks.splice(0)) callback();
    };
    const effects: unknown[] = [];
    let resets = 0;
    const pad = {
      axes: [0, 0, 0, 0],
      buttons: Array.from({ length: 17 }, () => ({ pressed: false, value: 0 })),
      connected: true,
      id: "Xbox Wireless Controller",
      index: 0,
      mapping: "standard",
      vibrationActuator: {
        playEffect: async (_type: string, params: unknown) => {
          effects.push(params);
          return {};
        },
        reset: async () => {
          resets += 1;
          return {};
        },
      },
    };
    defineGlobal("navigator", { getGamepads: () => [pad] });
    const peer = new FakePeer();
    const controller = new RemoteSessionController({
      sessionId: "session",
      controllerEpoch: "controller",
      displays: [],
      iceServers: [],
      video: new FakeVideo() as unknown as HTMLVideoElement,
      gamepadAvailable: true,
      preferences: { inputEnabled: true },
      operations: { sendSignal: async () => null, endSession: async () => null },
      peerFactory: () => peer as unknown as RTCPeerConnection,
      onSnapshot: () => {},
    });
    await controller.start();
    peer.connectionState = "connected";
    peer.onconnectionstatechange?.();
    const controlChannel = peer.channels.get("nanoctl.control.v1")!;
    const channel = peer.channels.get("nanoctl.gamepad.v1")!;
    expect(peer.channelConfigs.get("nanoctl.gamepad.v1")).toMatchObject({
      ordered: false,
      maxPacketLifeTime: 100,
    });
    controller.setGamepadEnabled(true);
    expect(controller.snapshot.gamepadEnabled).toBe(true);
    controlChannel.sent = [];
    channel.sent = [];
    flushGamepadPoll();
    expect(JSON.parse(controlChannel.sent.at(-1)!)).toMatchObject({
      type: "gamepad",
      pads: [[0, 0, 0, 0, 0, 0, 0, 0]],
    });
    expect(channel.sent).toEqual([]);
    controlChannel.onmessage?.({
      data: encodeGamepadFeedback({
        type: "gamepad-rumble",
        slot: 0,
        lowFrequency: 65535,
        highFrequency: 32768,
        durationMs: 100,
      }),
    } as MessageEvent);
    expect(effects).toEqual([
      { duration: 100, strongMagnitude: 1, weakMagnitude: 32768 / 65535, watchdogMs: 200 },
    ]);
    channel.sent = [];
    expect(controller.sendControl({ type: "gamepad", pads: [] })).toBe(true);
    expect(JSON.parse(controlChannel.sent.at(-1)!)).toEqual({ type: "gamepad", pads: [] });
    expect(channel.sent).toEqual([]);
    controlChannel.sent = [];

    peer.connectionState = "disconnected";
    peer.onconnectionstatechange?.();
    expect(controller.snapshot.inputEnabled).toBe(false);
    expect(controller.snapshot.gamepadEnabled).toBe(false);

    peer.connectionState = "connected";
    peer.onconnectionstatechange?.();
    expect(controller.snapshot.inputEnabled).toBe(true);
    expect(controller.snapshot.gamepadEnabled).toBe(true);
    channel.sent = [];
    flushGamepadPoll();
    expect(JSON.parse(controlChannel.sent.at(-1)!)).toMatchObject({
      type: "gamepad",
      pads: [[0, 0, 0, 0, 0, 0, 0, 0]],
    });
    expect(channel.sent).toEqual([]);

    controller.setInputEnabled(false);
    expect(controller.snapshot.gamepadEnabled).toBe(false);
    controller.setInputEnabled(true);
    expect(controller.snapshot.gamepadEnabled).toBe(true);
    channel.sent = [];
    flushGamepadPoll();
    expect(JSON.parse(controlChannel.sent.at(-1)!)).toMatchObject({
      type: "gamepad",
      pads: [[0, 0, 0, 0, 0, 0, 0, 0]],
    });
    expect(channel.sent).toEqual([]);
    await controller.stop();
    expect(resets).toBeGreaterThan(0);
  });

  test("enhanced Sony input reuses its browser slot, retries releases, and updates emulation", async () => {
    const polls: (() => void)[] = [];
    installBrowserGlobals((callback) => {
      polls.push(callback);
      return polls.length;
    });
    const pads = [0, 1].map((index) => ({
      index,
      id: "DualSense Wireless Controller",
      connected: true,
      mapping: "standard",
      axes: [0, 0, 0, 0],
      buttons: Array.from({ length: 18 }, () => ({ pressed: false, value: 0 })),
    }));
    let input: ((event: { device: unknown; reportId: number; data: DataView }) => void) | undefined;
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
      sendReport: async () => {},
      addEventListener: (_type: "inputreport", listener: NonNullable<typeof input>) => {
        input = listener;
      },
      removeEventListener: () => {
        input = undefined;
      },
    };
    defineGlobal("navigator", {
      getGamepads: () => pads,
      hid: { requestDevice: async () => [device] },
    });
    const peer = new FakePeer();
    const controller = new RemoteSessionController({
      sessionId: "session",
      controllerEpoch: "controller",
      displays: [],
      iceServers: [],
      video: new FakeVideo() as unknown as HTMLVideoElement,
      gamepadAvailable: true,
      gamepadExtended: true,
      preferences: { inputEnabled: true },
      operations: { sendSignal: async () => null, endSession: async () => null },
      peerFactory: () => peer as unknown as RTCPeerConnection,
      onSnapshot: () => {},
    });
    await controller.start();
    peer.connectionState = "connected";
    peer.onconnectionstatechange?.();
    controller.setGamepadEnabled(true);
    for (const poll of polls) poll();
    expect(await controller.connectEnhancedGamepad()).toBe(true);
    expect(controller.snapshot.enhancedGamepadStatus).toBe("matching");
    const full = new Uint8Array(64);
    full.fill(128, 1, 5);
    full[0] = 1;
    full[8] = 8;
    full[33] = 128;
    full[37] = 128;
    const emit = () => input!({ device, reportId: 1, data: new DataView(full.buffer, 1) });
    emit();
    expect(controller.snapshot.enhancedGamepadStatus).toBe("matching");
    pads[1]!.buttons[0] = { pressed: true, value: 1 };
    full[8] = 0x28;
    emit();
    expect(controller.snapshot.enhancedGamepadStatus).toBe("connected");
    const control = peer.channels.get("nanoctl.control.v1")!;
    const extended = () =>
      (control.sent as unknown[])
        .filter((item): item is ArrayBuffer => item instanceof ArrayBuffer)
        .map((item) => decodeGamepadExtendedInput(item));
    expect(
      extended().find((item) => item?.type === "gamepad-arrival" && item.slot === 1),
    ).toMatchObject({ emulation: "dualShock4" });
    const fullSnapshot = control.sent
      .filter((item) => typeof item === "string")
      .map((item) => JSON.parse(item))
      .filter((item) => item.type === "gamepad")
      .at(-1);
    expect(fullSnapshot.pads.map((entry: number[]) => entry[0])).toEqual([0, 1]);
    full[33] = 0;
    emit();
    control.bufferedAmount = 5000;
    full[33] = 128;
    emit();
    control.bufferedAmount = 0;
    for (const poll of polls) poll();
    expect(
      extended()
        .filter((item) => item?.type === "gamepad-touch")
        .map((item) => item?.type === "gamepad-touch" && item.event),
    ).toEqual(["down", "up"]);
    controller.setGamepadLayoutOptions({ emulation: "xbox360" });
    for (const poll of polls) poll();
    expect(
      extended()
        .filter((item) => item?.type === "gamepad-arrival" && item.slot === 1)
        .at(-1),
    ).toMatchObject({ emulation: "xbox360" });
    controller.setGamepadEnabled(false);
    await flushSignals();
    expect(device.opened).toBe(false);
    controller.setGamepadEnabled(true);
    expect(await controller.connectEnhancedGamepad()).toBe(true);
    emit();
    expect(controller.snapshot.enhancedGamepadStatus).toBe("connected");
    await controller.stop();
    expect(device.opened).toBe(false);
    expect(input).toBeUndefined();
  });

  test("requests zero receiver buffering only through supported browser APIs", async () => {
    installBrowserGlobals();
    for (const receiver of [
      { jitterBufferTarget: 100, playoutDelayHint: 0.1 },
      { playoutDelayHint: 0.1 },
      {},
    ]) {
      const peer = new FakePeer();
      const controller = new RemoteSessionController({
        sessionId: "session",
        controllerEpoch: "controller",
        displays: [],
        iceServers: [],
        video: new FakeVideo() as unknown as HTMLVideoElement,
        operations: { sendSignal: async () => null, endSession: async () => null },
        peerFactory: () => peer as unknown as RTCPeerConnection,
        onSnapshot: () => {},
      });
      const supported = Object.keys(receiver);
      await controller.start();
      peer.ontrack?.({ receiver, streams: [], track: {} } as unknown as RTCTrackEvent);
      for (const property of supported) expect(Reflect.get(receiver, property)).toBe(0);
      expect(Object.keys(receiver)).toEqual(supported);
      await controller.stop();
    }
  });
  test("normal pointer capture loss preserves keyboard focus; cancellation still releases input", async () => {
    installBrowserGlobals();
    const peer = new FakePeer();
    const video = new FakeVideo();
    const controller = new RemoteSessionController({
      sessionId: "session",
      controllerEpoch: "controller",
      displays: [],
      iceServers: [],
      video: video as unknown as HTMLVideoElement,
      operations: { sendSignal: async () => null, endSession: async () => null },
      peerFactory: () => peer as unknown as RTCPeerConnection,
      onSnapshot: () => {},
    });
    await controller.start();
    const channel = peer.channels.get("nanoctl.control.v1")!;
    channel.sent = [];
    video.focus();
    video.dispatchEvent(Object.assign(new Event("lostpointercapture"), { buttons: 0 }));
    expect(video.focused).toBe(true);
    expect(channel.sent).toEqual([]);
    pressKey("keydown", video, { code: "Space", key: " ", repeat: false });
    expect(JSON.parse(channel.sent.at(-1)!)).toMatchObject({
      type: "key",
      action: "down",
      code: "Space",
    });
    for (const [type, buttons] of [
      ["lostpointercapture", 1],
      ["pointercancel", 0],
    ] as const) {
      video.focus();
      video.dispatchEvent(Object.assign(new Event(type), { buttons }));
      expect(video.focused).toBe(false);
      expect(JSON.parse(channel.sent.at(-1)!)).toEqual({ type: "release" });
    }
    controller.setInputEnabled(false);
    channel.sent = [];
    video.dispatchEvent(Object.assign(new Event("lostpointercapture"), { buttons: 0 }));
    pressKey("keydown", video, { code: "Space", key: " " });
    expect(channel.sent).toEqual([]);
    channel.readyState = "closed";
    video.dispatchEvent(Object.assign(new Event("lostpointercapture"), { buttons: 1 }));
    expect(channel.sent).toEqual([]);
    await controller.stop();
  });
  test("keys reach the host from the video or page but not from panel controls", async () => {
    installBrowserGlobals();
    const body = {};
    Object.assign(globalThis.document, { body });
    const peer = new FakePeer();
    const video = new FakeVideo();
    const controller = new RemoteSessionController({
      sessionId: "session",
      controllerEpoch: "controller",
      displays: [],
      iceServers: [],
      video: video as unknown as HTMLVideoElement,
      operations: { sendSignal: async () => null, endSession: async () => null },
      peerFactory: () => peer as unknown as RTCPeerConnection,
      onSnapshot: () => {},
    });
    await controller.start();
    const channel = peer.channels.get("nanoctl.control.v1")!;
    channel.sent = [];
    pressKey("keydown", { tagName: "BUTTON" }, { code: "Space", key: " " });
    pressKey("keydown", body, { code: "Tab", key: "Tab" });
    expect(channel.sent).toEqual([]);
    for (const [target, code] of [
      [video, "KeyA"],
      [body, "KeyB"],
    ] as const) {
      pressKey("keydown", target, { code, key: code.at(-1)!.toLowerCase() });
      expect(JSON.parse(channel.sent.at(-1)!)).toMatchObject({ type: "key", code });
    }
    channel.sent = [];
    pressKey("keyup", { tagName: "BUTTON" }, { code: "KeyC", key: "c" });
    expect(channel.sent).toEqual([]);
    pressKey("keydown", body, { code: "ShiftLeft", key: "Shift", shiftKey: true });
    pressKey("keyup", { tagName: "BUTTON" }, { code: "ShiftLeft", key: "Shift" });
    expect(channel.sent.map((data) => JSON.parse(data).action)).toEqual(["down", "up"]);
    channel.sent = [];
    for (const timeStamp of [1000, 1499, 2000, 3001])
      pressKey("keydown", body, { code: "KeyD", key: "d", repeat: true, timeStamp });
    expect(channel.sent.map((data) => JSON.parse(data).repeat)).toEqual([true, true, true]);
    await controller.stop();
  });

  test("counts host input-blocked notices on the control channel", async () => {
    installBrowserGlobals();
    const peer = new FakePeer();
    const snapshots: number[] = [];
    const controller = new RemoteSessionController({
      sessionId: "session",
      controllerEpoch: "controller",
      displays: [],
      iceServers: [],
      video: new FakeVideo() as unknown as HTMLVideoElement,
      operations: { sendSignal: async () => null, endSession: async () => null },
      peerFactory: () => peer as unknown as RTCPeerConnection,
      onSnapshot: (snapshot) => snapshots.push(snapshot.inputBlocked),
    });
    await controller.start();
    const channel = peer.channels.get("nanoctl.control.v1")!;
    for (const data of ["not json", '{"type":"other"}', '{"type":"inputBlocked"}'])
      channel.onmessage?.({ data } as MessageEvent);
    expect(controller.snapshot.inputBlocked).toBe(1);
    expect(snapshots.at(-1)).toBe(1);
    await controller.stop();
  });

  test("forwards host cursor metadata from control and pointer channels", async () => {
    installBrowserGlobals();
    const peer = new FakePeer();
    const shapes: unknown[] = [];
    const positions: unknown[] = [];
    const controller = new RemoteSessionController({
      sessionId: "session",
      controllerEpoch: "controller",
      displays: [],
      iceServers: [],
      video: new FakeVideo() as unknown as HTMLVideoElement,
      operations: { sendSignal: async () => null, endSession: async () => null },
      peerFactory: () => peer as unknown as RTCPeerConnection,
      onSnapshot: () => {},
      onCursorShape: (shape) => shapes.push(shape),
      onCursorPosition: (position) => positions.push(position),
    });
    await controller.start();
    const control = peer.channels.get("nanoctl.control.v1")!;
    const cursor = peer.channels.get("nanoctl.cursor.v1")!;
    control.onmessage?.({
      data: '{"type":"cursorShape","width":32,"height":32,"hotspotX":4,"hotspotY":2,"pixels":"AAAA"}',
    } as MessageEvent);
    cursor.onmessage?.({
      data: '{"type":"cursor","x":0.25,"y":0.75,"visible":true}',
    } as MessageEvent);
    expect(shapes).toEqual([
      { type: "cursorShape", width: 32, height: 32, hotspotX: 4, hotspotY: 2, pixels: "AAAA" },
    ]);
    expect(positions).toEqual([{ type: "cursor", x: 0.25, y: 0.75, visible: true }]);
    await controller.stop();
  });

  test("drops reordered remote cursor positions", async () => {
    installBrowserGlobals();
    const peer = new FakePeer();
    const positions: unknown[] = [];
    const controller = new RemoteSessionController({
      sessionId: "session",
      controllerEpoch: "controller",
      displays: [],
      iceServers: [],
      video: new FakeVideo() as unknown as HTMLVideoElement,
      operations: { sendSignal: async () => null, endSession: async () => null },
      peerFactory: () => peer as unknown as RTCPeerConnection,
      onSnapshot: () => {},
      onCursorPosition: (position) => positions.push(position),
    });
    await controller.start();
    const cursor = peer.channels.get("nanoctl.cursor.v1")!;
    for (const data of [
      '{"type":"cursor","seq":2,"x":0.5,"y":0.5,"visible":true}',
      '{"type":"cursor","seq":1,"x":0.1,"y":0.1,"visible":true}',
      '{"type":"cursor","seq":3,"x":0.7,"y":0.7,"visible":true}',
    ])
      cursor.onmessage?.({ data } as MessageEvent);
    expect(positions).toEqual([
      { type: "cursor", seq: 2, x: 0.5, y: 0.5, visible: true },
      { type: "cursor", seq: 3, x: 0.7, y: 0.7, visible: true },
    ]);
    await controller.stop();
  });

  test("restores a valid display while input is off, but not for view-only or missing displays", async () => {
    installBrowserGlobals();
    const preferences = { inputEnabled: true, displayId: "secondary" };
    const display = {
      id: "secondary",
      name: "Secondary",
      width: 1920,
      height: 1080,
      scaleFactor: 1,
      primary: false,
    };
    for (const [mayControl, displays] of [
      [true, [display]],
      [false, [display]],
      [true, []],
    ] as const) {
      const peer = new FakePeer();
      const controller = new RemoteSessionController({
        sessionId: "session",
        controllerEpoch: "controller",
        displays,
        iceServers: [],
        preferences,
        remoteInputPolicy: mayControl,
        video: new FakeVideo() as unknown as HTMLVideoElement,
        operations: { sendSignal: async () => null, endSession: async () => null },
        peerFactory: () => peer as unknown as RTCPeerConnection,
        onSnapshot: () => {},
      });
      await controller.start();
      if (mayControl && displays.length) expect(controller.selectDisplay("secondary")).toBe(true);
      controller.setInputEnabled(false);
      peer.channels.get("nanoctl.control.v1")!.sent = [];
      peer.channels.get("nanoctl.control.v1")!.onopen?.();
      expect(controller.snapshot.inputEnabled).toBe(false);
      const audio = JSON.stringify({ type: "audio", enabled: true });
      expect(peer.channels.get("nanoctl.control.v1")!.sent).toEqual(
        mayControl && displays.length
          ? [JSON.stringify({ type: "display", displayId: "secondary" }), audio]
          : [audio],
      );
      await controller.stop();
    }
  });
  test("input preference survives new peers and never overrides view-only policy", async () => {
    installBrowserGlobals();
    const preferences = { inputEnabled: true };
    for (const mayControl of [true, true, false]) {
      const peer = new FakePeer();
      const controller = new RemoteSessionController({
        sessionId: "session",
        controllerEpoch: "controller",
        displays: [],
        iceServers: [],
        preferences,
        remoteInputPolicy: mayControl,
        video: new FakeVideo() as unknown as HTMLVideoElement,
        operations: { sendSignal: async () => null, endSession: async () => null },
        peerFactory: () => peer as unknown as RTCPeerConnection,
        onSnapshot: () => {},
      });
      await controller.start();
      expect(controller.snapshot.inputEnabled).toBe(preferences.inputEnabled && mayControl);
      peer.channels.get("nanoctl.control.v1")!.onopen?.();
      expect(controller.snapshot.inputEnabled).toBe(preferences.inputEnabled && mayControl);
      controller.setInputEnabled(false);
      expect(preferences.inputEnabled).toBe(false);
      await controller.stop();
      if (!mayControl) {
        preferences.inputEnabled = true;
        const viewOnly = new RemoteSessionController({
          sessionId: "view",
          controllerEpoch: "controller",
          displays: [],
          iceServers: [],
          preferences,
          remoteInputPolicy: false,
          video: new FakeVideo() as unknown as HTMLVideoElement,
          operations: { sendSignal: async () => null, endSession: async () => null },
          peerFactory: () => new FakePeer() as unknown as RTCPeerConnection,
          onSnapshot: () => {},
        });
        await viewOnly.start();
        expect(viewOnly.snapshot.inputEnabled).toBe(false);
        await viewOnly.stop();
      }
    }
  });
  test("refreshes mutable input capabilities without tearing down the peer", async () => {
    installBrowserGlobals();
    const peer = new FakePeer();
    const controller = new RemoteSessionController({
      sessionId: "session",
      controllerEpoch: "controller",
      displays: [],
      iceServers: [],
      remoteInputEnabled: false,
      video: new FakeVideo() as unknown as HTMLVideoElement,
      operations: {
        sendSignal: async () => null,
        endSession: async () => null,
      },
      peerFactory: () => peer as unknown as RTCPeerConnection,
      onSnapshot: () => {},
    });

    await controller.start();
    controller.setInputEnabled(true);
    expect(controller.snapshot.inputEnabled).toBe(false);
    controller.updateCapabilities([], true);
    controller.setInputEnabled(true);
    expect(controller.snapshot.inputEnabled).toBe(true);
    await controller.stop();
  });

  test("restarts ICE when a native host epoch changes after an answer", async () => {
    installBrowserGlobals();
    const peer = new FakePeer();
    const offers: string[] = [];
    const remoteDescriptions: string[] = [];
    const video = new FakeVideo();
    let controller: RemoteSessionController;
    controller = new RemoteSessionController({
      sessionId: "session",
      controllerEpoch: "controller",
      displays: [],
      iceServers: [],
      video: video as unknown as HTMLVideoElement,
      operations: {
        sendSignal: async ({ envelope }) => {
          const parsed = JSON.parse(envelope) as {
            payload?: { type?: string };
          };
          if (parsed.payload?.type === "offer") {
            offers.push(envelope);
            if (offers.length === 2) {
              // The replacement host arrives after the restart offer is already published. The
              // matching offer must be shared by B and C until its answer is applied.
              controller.ingestHostSignals([
                hostSignal(3, "host-c", 0, { type: "answer", sdp: "bootstrap-answer-c" }),
              ]);
            }
          }
        },
        endSession: async () => null,
      },
      peerFactory: () => peer as unknown as RTCPeerConnection,
      onSnapshot: () => {},
    });

    peer.onRemoteDescription = (sdp) => remoteDescriptions.push(sdp);
    await controller.start();
    expect(offers).toHaveLength(1);

    controller.ingestHostSignals([hostSignal(1, "host-a", 0, { type: "answer", sdp: "answer-a" })]);
    await flushSignals();
    expect(remoteDescriptions).toEqual(["answer-a"]);

    controller.ingestHostSignals([
      hostSignal(2, "host-b", 0, { type: "answer", sdp: "bootstrap-answer-b" }),
    ]);
    await flushSignals();
    expect(offers).toHaveLength(2);
    expect(remoteDescriptions).toEqual(["answer-a"]);
    expect(controller.snapshot.iceGeneration).toBe(1);

    controller.ingestHostSignals([hostSignal(4, "host-c", 1, { type: "answer", sdp: "answer-c" })]);
    await flushSignals();
    await flushSignals();
    expect(remoteDescriptions).toEqual(["answer-a", "answer-c"]);

    await controller.stop();
  });

  test("shows a host terminal signal as a failed session", async () => {
    installBrowserGlobals();
    const peer = new FakePeer();
    const controller = new RemoteSessionController({
      sessionId: "session",
      controllerEpoch: "controller",
      displays: [],
      iceServers: [],
      video: new FakeVideo() as unknown as HTMLVideoElement,
      operations: {
        sendSignal: async () => null,
        endSession: async () => null,
      },
      peerFactory: () => peer as unknown as RTCPeerConnection,
      onSnapshot: () => {},
    });

    await controller.start();
    controller.ingestHostSignals([
      hostSignal(1, "host", 0, { type: "end", reason: "encoder unavailable" }),
    ]);
    await flushSignals();

    expect(controller.snapshot.phase).toBe("failed");
    expect(controller.snapshot.reason).toBe("failed: encoder unavailable");
  });

  test("revalidates ownership before restoring a BFCache page", async () => {
    installBrowserGlobals();
    const peer = new FakePeer();
    let restoredEpoch: string | undefined;
    const controller = new RemoteSessionController({
      sessionId: "session",
      controllerEpoch: "controller-old",
      displays: [],
      iceServers: [],
      video: new FakeVideo() as unknown as HTMLVideoElement,
      operations: {
        sendSignal: async () => null,
        endSession: async () => null,
      },
      revalidateController: async () => ({
        owned: false,
        controllerEpoch: "controller-new",
      }),
      onPageRestore: (controllerEpoch) => {
        restoredEpoch = controllerEpoch;
      },
      peerFactory: () => peer as unknown as RTCPeerConnection,
      onSnapshot: () => {},
    });

    await controller.start();
    const onPageShow = (
      controller as unknown as { onPageShow: (event: PageTransitionEvent) => void }
    ).onPageShow;
    onPageShow({ persisted: true } as PageTransitionEvent);
    await flushSignals();

    expect(controller.snapshot.phase).toBe("ended");
    expect(restoredEpoch).toBe("controller-new");
  });

  test("recreates after BFCache revalidation fails on a closed peer", async () => {
    installBrowserGlobals();
    const peer = new FakePeer();
    let restored = false;
    const controller = new RemoteSessionController({
      sessionId: "session",
      controllerEpoch: "controller",
      displays: [],
      iceServers: [],
      video: new FakeVideo() as unknown as HTMLVideoElement,
      operations: {
        sendSignal: async () => null,
        endSession: async () => null,
      },
      revalidateController: async () => {
        throw new Error("control plane unavailable");
      },
      onPageRestore: () => {
        restored = true;
      },
      peerFactory: () => peer as unknown as RTCPeerConnection,
      onSnapshot: () => {},
    });

    await controller.start();
    peer.close();
    const onPageShow = (
      controller as unknown as { onPageShow: (event: PageTransitionEvent) => void }
    ).onPageShow;
    onPageShow({ persisted: true } as PageTransitionEvent);
    await flushSignals();

    expect(controller.snapshot.phase).toBe("ended");
    expect(restored).toBe(true);
  });

  test("restores input after a transient ICE disconnected-to-connected flap", async () => {
    installBrowserGlobals();
    const peer = new FakePeer();
    const video = new FakeVideo();
    const controller = new RemoteSessionController({
      sessionId: "session",
      controllerEpoch: "controller",
      displays: [],
      iceServers: [],
      video: video as unknown as HTMLVideoElement,
      operations: { sendSignal: async () => null, endSession: async () => null },
      peerFactory: () => peer as unknown as RTCPeerConnection,
      onSnapshot: () => {},
    });

    await controller.start();
    expect(controller.snapshot.inputEnabled).toBe(true);

    peer.connectionState = "disconnected";
    peer.onconnectionstatechange?.();
    expect(controller.snapshot.inputEnabled).toBe(false);

    peer.connectionState = "connected";
    peer.onconnectionstatechange?.();
    expect(controller.snapshot.inputEnabled).toBe(true);

    // Respect explicit user preference when input was intentionally turned off.
    controller.setInputEnabled(false);
    peer.connectionState = "disconnected";
    peer.onconnectionstatechange?.();
    peer.connectionState = "connected";
    peer.onconnectionstatechange?.();
    expect(controller.snapshot.inputEnabled).toBe(false);

    await controller.stop();
  });

  test("a hanging clipboard read on Ctrl+V does not stall subsequent keyboard input", async () => {
    installBrowserGlobals();
    defineGlobal("navigator", {
      clipboard: {
        readText: () => new Promise<string>(() => {}),
        writeText: async () => {},
      },
    });
    const peer = new FakePeer();
    const video = new FakeVideo();
    const controller = new RemoteSessionController({
      sessionId: "session",
      controllerEpoch: "controller",
      displays: [],
      iceServers: [],
      clipboardEnabled: true,
      video: video as unknown as HTMLVideoElement,
      operations: { sendSignal: async () => null, endSession: async () => null },
      peerFactory: () => peer as unknown as RTCPeerConnection,
      onSnapshot: () => {},
    });

    await controller.start();
    pressKey("keydown", video, {
      code: "KeyV",
      key: "v",
      ctrlKey: true,
      metaKey: false,
      shiftKey: false,
      altKey: false,
      repeat: false,
    });
    pressKey("keydown", video, {
      code: "KeyA",
      key: "a",
      ctrlKey: false,
      metaKey: false,
      shiftKey: false,
      altKey: false,
      repeat: false,
    });

    await new Promise((resolve) => setTimeout(resolve, 320));
    const keys = peer.sent
      .filter(([label]) => label === "nanoctl.control.v1")
      .map(([, message]) => JSON.parse(message) as { type?: string; code?: string })
      .filter((message) => message.type === "key")
      .map((message) => message.code);
    expect(keys).toEqual(["KeyV", "KeyA"]);

    await controller.stop();
  });
});

function hostSignal(
  sequence: number,
  hostEpoch: string,
  generation: number,
  payload: Record<string, unknown>,
): HostSignalRow {
  return {
    sequence,
    envelope: JSON.stringify({
      version: 2,
      sessionId: "session",
      controllerEpoch: "controller",
      hostEpoch,
      generation,
      sequence,
      sender: "host",
      sentAt: 1,
      payload,
    }),
  };
}

async function flushSignals(): Promise<void> {
  await new Promise<void>((resolve) => setTimeout(resolve, 0));
  await Promise.resolve();
}

const windowListeners = new Map<string, Set<(event: Event) => void>>();

/** Delivers a key event to window listeners as if it bubbled up from `target`. */
function pressKey(type: string, target: unknown, properties: object): void {
  const { timeStamp, ...assignable } = properties as { timeStamp?: number };
  const event = Object.assign(new Event(type, { cancelable: true }), assignable);
  if (timeStamp !== undefined) Object.defineProperty(event, "timeStamp", { value: timeStamp });
  Object.defineProperty(event, "target", { value: target });
  for (const listener of windowListeners.get(type) ?? []) listener(event);
}

const animationFrames = new Map<number, FrameRequestCallback>();
let animationFrameId = 0;

function installBrowserGlobals(setInterval?: (callback: () => void) => number): void {
  windowListeners.clear();
  animationFrames.clear();
  const eventTarget = {
    addEventListener: () => {},
    removeEventListener: () => {},
  };
  defineGlobal("window", {
    addEventListener: (type: string, listener: (event: Event) => void) => {
      if (!windowListeners.has(type)) windowListeners.set(type, new Set());
      windowListeners.get(type)!.add(listener);
    },
    removeEventListener: (type: string, listener: (event: Event) => void) =>
      windowListeners.get(type)?.delete(listener),
    setInterval: setInterval ?? globalThis.setInterval.bind(globalThis),
    clearInterval: globalThis.clearInterval.bind(globalThis),
    setTimeout: globalThis.setTimeout.bind(globalThis),
    clearTimeout: globalThis.clearTimeout.bind(globalThis),
    requestAnimationFrame: (callback: FrameRequestCallback) => {
      animationFrames.set(++animationFrameId, callback);
      return animationFrameId;
    },
    cancelAnimationFrame: (id: number) => {
      animationFrames.delete(id);
    },
  });
  defineGlobal("document", {
    ...eventTarget,
    visibilityState: "visible",
    fullscreenElement: null,
    hasFocus: () => true,
  });
  defineGlobal("MediaStream", FakeMediaStream);
}

function defineGlobal(name: string, value: unknown): void {
  Object.defineProperty(globalThis, name, {
    configurable: true,
    value,
  });
}

class FakeVideo extends EventTarget {
  srcObject: unknown = null;
  videoWidth = 1920;
  videoHeight = 1080;

  focused = false;

  async play(): Promise<void> {}

  focus(): void {
    this.focused = true;
  }

  blur(): void {
    this.focused = false;
  }
}

class FakeMediaStream {
  getTracks(): MediaStreamTrack[] {
    return [];
  }
}

class FakeDataChannel {
  constructor(private readonly record: (message: string) => void = () => {}) {}
  sent: string[] = [];
  readyState: RTCDataChannelState = "open";
  bufferedAmount = 0;
  onopen: (() => void) | null = null;
  onclose: (() => void) | null = null;
  onmessage: ((event: MessageEvent) => void) | null = null;

  send(message: string): void {
    this.sent.push(message);
    this.record(message);
  }

  close(): void {
    this.readyState = "closed";
    this.onclose?.();
  }
}

class FakePeer {
  stats = new Map<string, Record<string, unknown>>();
  transceivers: [string, RTCRtpTransceiverDirection | undefined][] = [];
  channels = new Map<string, FakeDataChannel>();
  channelConfigs = new Map<string, RTCDataChannelInit | undefined>();
  sent: [string, string][] = [];
  connectionState: RTCPeerConnectionState = "new";
  signalingState: RTCSignalingState = "stable";
  localDescription: RTCSessionDescriptionInit | null = null;
  onconnectionstatechange: (() => void) | null = null;
  onicecandidate: ((event: RTCPeerConnectionIceEvent) => void) | null = null;
  ontrack: ((event: RTCTrackEvent) => void) | null = null;
  onRemoteDescription: ((sdp: string) => void) | null = null;

  createDataChannel(label: string, init?: RTCDataChannelInit): FakeDataChannel {
    const channel = new FakeDataChannel((message) => this.sent.push([label, message]));
    this.channels.set(label, channel);
    this.channelConfigs.set(label, init);
    return channel;
  }

  addTransceiver(kind: string, init: RTCRtpTransceiverInit): void {
    this.transceivers.push([kind, init.direction]);
  }

  async createOffer(): Promise<RTCSessionDescriptionInit> {
    return { type: "offer", sdp: "v=0\r\na=ice-ufrag:fake" };
  }

  async setLocalDescription(description: RTCSessionDescriptionInit): Promise<void> {
    this.localDescription = description;
    this.signalingState = "have-local-offer";
  }

  async setRemoteDescription(description: RTCSessionDescriptionInit): Promise<void> {
    this.onRemoteDescription?.(description.sdp ?? "");
    this.signalingState = "stable";
  }

  async addIceCandidate(): Promise<void> {}

  setConfiguration(): void {}

  restartIce(): void {}

  async getStats(): Promise<Map<string, Record<string, unknown>>> {
    return this.stats;
  }

  close(): void {
    this.connectionState = "closed";
    this.signalingState = "closed";
  }
}

describe("direct video RTP fallback", () => {
  test("persistent loss on a high-RTT path abandons data-channel video once", () => {
    installBrowserGlobals(() => 0);
    const clock = spyOn(performance, "now").mockReturnValue(1_000);
    const controller = new RemoteSessionController({
      sessionId: "session",
      controllerEpoch: "controller",
      displays: [],
      iceServers: [],
      video: new FakeVideo() as unknown as HTMLVideoElement,
      operations: { sendSignal: async () => null, endSession: async () => null },
      peerFactory: () => new FakePeer() as unknown as RTCPeerConnection,
      onSnapshot: () => {},
    });
    let fallbacks = 0;
    (
      controller as unknown as {
        webCodecsVideo: { directDataChannel: boolean; fallbackToRtp(): void };
      }
    ).webCodecsVideo = {
      directDataChannel: true,
      fallbackToRtp: () => {
        fallbacks += 1;
      },
    };
    const privateController = controller as unknown as {
      considerDirectVideoRtpFallback(
        sample: { lost: number; received: number },
        rttMs: number | null,
      ): void;
    };

    privateController.considerDirectVideoRtpFallback({ lost: 1, received: 19 }, 100);
    expect(fallbacks).toBe(0);
    clock.mockReturnValue(2_000);
    privateController.considerDirectVideoRtpFallback({ lost: 0, received: 20 }, 100);
    expect(fallbacks).toBe(0);
    clock.mockReturnValue(2_500);
    privateController.considerDirectVideoRtpFallback({ lost: 1, received: 19 }, 100);
    expect(fallbacks).toBe(1);
    expect((controller as unknown as { webCodecsVideo: unknown }).webCodecsVideo).toBeNull();
    privateController.considerDirectVideoRtpFallback({ lost: 20, received: 0 }, 100);
    expect(fallbacks).toBe(1);
    clock.mockRestore();
  });

  test.each(["loss fallback", "IDR channel closes"])(
    "%s restores RTP rendering and metrics",
    async (reason) => {
      const intervals: (() => void)[] = [];
      installBrowserGlobals((callback) => {
        intervals.push(callback);
        return intervals.length;
      });
      defineGlobal(
        "VideoDecoder",
        class {
          close() {}
        },
      );
      defineGlobal("EncodedVideoChunk", class {});
      defineGlobal(
        "MediaStreamTrackGenerator",
        class {
          track = { stop() {} };
          writable = new WritableStream();
        },
      );
      const peer = Object.assign(new FakePeer(), {
        remoteDescription: {
          sdp: "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=rtpmap:96 H264/90000\r\n",
        },
      });
      const encoded = { readable: new ReadableStream(), writable: new WritableStream() };
      peer.addTransceiver = (kind: string, init: RTCRtpTransceiverInit) => {
        peer.transceivers.push([kind, init.direction]);
        return {
          receiver: { createEncodedStreams: () => encoded },
        } as unknown as RTCRtpTransceiver;
      };
      const video = Object.assign(new FakeVideo(), {
        ownerDocument: { createElement: () => ({}) },
      });
      const controller = new RemoteSessionController({
        sessionId: "fallback-session",
        controllerEpoch: "controller",
        displays: [],
        iceServers: [],
        video: video as unknown as HTMLVideoElement,
        operations: { sendSignal: async () => null, endSession: async () => null },
        peerFactory: () => peer as unknown as RTCPeerConnection,
        onSnapshot: () => {},
      });
      await controller.start();
      peer.channels.get("nanoctl.video.v1")!.onopen?.();
      const stream = new FakeMediaStream();
      peer.ontrack?.({
        track: { kind: "video" },
        receiver: {},
        streams: [stream],
      } as unknown as RTCTrackEvent);
      const internals = controller as unknown as {
        webCodecsVideo: { fallbackToRtp(): void } | null;
      };
      expect(internals.webCodecsVideo).not.toBeNull();
      expect(encoded.readable.locked).toBe(false);
      if (reason === "loss fallback") internals.webCodecsVideo!.fallbackToRtp();
      else peer.channels.get("nanoctl.video-idr.v1")!.close();
      expect(peer.channels.get("nanoctl.video.v1")!.readyState).toBe("closed");
      expect(internals.webCodecsVideo).toBeNull();
      expect(video.srcObject).toBe(stream);
      expect(encoded.readable.locked).toBe(true);
      for (const second of [1, 2]) {
        peer.stats.set("video", {
          id: "video",
          type: "inbound-rtp",
          kind: "video",
          timestamp: second * 1000,
          bytesReceived: second * 100_000,
          framesDecoded: second * 60,
          frameWidth: 1920,
          frameHeight: 1080,
          decoderImplementation: "native",
        });
        for (const callback of intervals) callback();
        await flushSignals();
      }
      expect(controller.snapshot.metrics).toMatchObject({
        fps: 60,
        bitrateKbps: 800,
        decoder: "native",
      });
      expect(
        peer.sent.filter(([, message]) => message.includes('"type":"link-stats"')),
      ).toHaveLength(0);
      await controller.stop();
    },
  );
});

describe("webcodecs video gating and teardown", () => {
  test("creates WebCodecs encoded streams whenever the choice allows H.264", async () => {
    installBrowserGlobals(() => 0);
    defineGlobal("VideoDecoder", class FakeVideoDecoder {});
    for (const codecChoice of ["auto", "av1", "hevc", "h264"] as const) {
      let createEncodedStreamsCalls = 0;
      const peer = new FakePeer();
      peer.addTransceiver = (kind: string, init: RTCRtpTransceiverInit) => {
        peer.transceivers.push([kind, init.direction]);
        return {
          receiver: {
            createEncodedStreams: () => {
              createEncodedStreamsCalls += 1;
              return {
                readable: new ReadableStream(),
                writable: new WritableStream(),
              };
            },
          },
        } as unknown as RTCRtpTransceiver;
      };
      const video = new FakeVideo();
      const controller = new RemoteSessionController({
        sessionId: `session-${codecChoice}`,
        controllerEpoch: "controller",
        displays: [],
        iceServers: [],
        codecChoice,
        video: video as unknown as HTMLVideoElement,
        operations: { sendSignal: async () => null, endSession: async () => null },
        peerFactory: () => peer as unknown as RTCPeerConnection,
        onSnapshot: () => {},
      });
      await controller.start();
      expect(createEncodedStreamsCalls).toBe(
        codecChoice === "av1" || codecChoice === "hevc" ? 0 : 1,
      );
      expect(peer.channelConfigs.get("nanoctl.video.v1")).toMatchObject({
        ordered: false,
        maxPacketLifeTime: 320,
      });
      await controller.stop("done", false);
    }
  });

  test("data-channel decode drops resync at a keyframe instead of decoding corrupt deltas", () => {
    installBrowserGlobals(() => 0);
    const decoded: string[] = [];
    let resets = 0;
    const decoderInstances: FakeVideoDecoderForRecovery[] = [];
    class FakeVideoDecoderForRecovery {
      decodeQueueSize = 0;
      constructor() {
        decoderInstances.push(this);
      }
      configure() {}
      reset() {
        resets += 1;
        this.decodeQueueSize = 0;
      }
      decode(chunk: { init: { type: string } }) {
        decoded.push(chunk.init.type);
      }
      close() {}
    }
    class FakeEncodedVideoChunk {
      constructor(public readonly init: unknown) {}
    }
    class FakeTrackGenerator {
      track = { stop() {} };
      writable = new WritableStream();
    }
    defineGlobal("VideoDecoder", FakeVideoDecoderForRecovery);
    defineGlobal("EncodedVideoChunk", FakeEncodedVideoChunk);
    defineGlobal("MediaStreamTrackGenerator", FakeTrackGenerator);
    const video = Object.assign(new FakeVideo(), {
      ownerDocument: { createElement: () => ({}) },
    });
    const channel = new FakeDataChannel();
    attachDataChannelVideo(
      channel as unknown as RTCDataChannel,
      null,
      video as unknown as HTMLVideoElement,
    );
    const message = (seq: number, key: boolean) => {
      const au = key ? [0, 0, 0, 1, 0x65, 1] : [0, 0, 0, 1, 0x41, 1];
      const bytes = new Uint8Array(5 + au.length);
      bytes[0] = seq;
      bytes[4] = key ? 1 : 0;
      bytes.set(au, 5);
      return bytes.buffer;
    };
    const receive = (seq: number, key = false) =>
      channel.onmessage?.({ data: message(seq, key) } as MessageEvent);
    channel.sent = [];
    receive(0, true);
    receive(1);
    expect(decoded).toEqual(["key", "delta"]);

    decoderInstances[0]!.decodeQueueSize = 2;
    receive(2);
    expect(channel.sent).toContain("KF");
    expect(decoded).toEqual(["key", "delta"]);
    receive(3);
    expect(decoded).toEqual(["key", "delta"]);
    receive(4, true);
    expect(decoded).toEqual(["key", "delta", "key"]);
    expect(resets).toBeGreaterThan(0);
  });

  const decodeH264KeyframeAs = (nav: Record<string, unknown>) => {
    installBrowserGlobals(() => 0);
    defineGlobal("navigator", nav);
    const configs: { codec: string; description?: Uint8Array }[] = [];
    const chunks: { type: string; data: Uint8Array }[] = [];
    class FakeVideoDecoder {
      decodeQueueSize = 0;
      configure(config: { codec: string; description?: Uint8Array }) {
        configs.push(config);
      }
      reset() {}
      decode(chunk: { init: { type: string; data: Uint8Array } }) {
        chunks.push(chunk.init);
      }
      close() {}
    }
    class FakeEncodedVideoChunk {
      constructor(public readonly init: unknown) {}
    }
    class FakeTrackGenerator {
      track = { stop() {} };
      writable = new WritableStream();
    }
    defineGlobal("VideoDecoder", FakeVideoDecoder);
    defineGlobal("EncodedVideoChunk", FakeEncodedVideoChunk);
    defineGlobal("MediaStreamTrackGenerator", FakeTrackGenerator);
    const video = Object.assign(new FakeVideo(), {
      ownerDocument: { createElement: () => ({}) },
    });
    const channel = new FakeDataChannel();
    const handle = attachDataChannelVideo(
      channel as unknown as RTCDataChannel,
      null,
      video as unknown as HTMLVideoElement,
    );
    const sps = [0x67, 0x42, 0xc0, 0x1f, 0xda];
    const pps = [0x68, 0xce, 0x3c, 0x80];
    const idr = [0x65, 0x88, 0x84, 0x00, 0x33];
    const au = new Uint8Array([0, 0, 0, 1, ...sps, 0, 0, 0, 1, ...pps, 0, 0, 1, ...idr]);
    const message = new Uint8Array(5 + au.length);
    message[4] = 1;
    message.set(au, 5);
    channel.onmessage?.({ data: message.buffer } as MessageEvent);
    handle.drop();
    return { configs, chunks, au, sps, pps, idr };
  };

  test("Chromium decodes H264 Annex-B directly without an avcC description", () => {
    const { configs, chunks, au } = decodeH264KeyframeAs({
      vendor: "Google Inc.",
      userAgent: "Mozilla/5.0 (X11; Linux x86_64) Chrome/131.0.0.0 Safari/537.36",
      platform: "Linux x86_64",
      maxTouchPoints: 0,
    });
    expect(configs).toHaveLength(1);
    expect(configs[0]!.codec).toBe("avc1.42c01f");
    expect(configs[0]!.description).toBeUndefined();
    expect(chunks).toHaveLength(1);
    expect(chunks[0]!.type).toBe("key");
    expect(Array.from(chunks[0]!.data)).toEqual(Array.from(au));
  });

  test("Apple WebKit decodes H264 as AVCC with an avcC description", () => {
    const { configs, chunks, sps, pps, idr } = decodeH264KeyframeAs({
      vendor: "Apple Computer, Inc.",
      userAgent:
        "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 Version/18.0 Mobile/15E148 Safari/604.1",
      platform: "iPhone",
      maxTouchPoints: 5,
    });
    expect(configs).toHaveLength(1);
    expect(configs[0]!.codec).toBe("avc1.42c01f");
    const description = configs[0]!.description;
    expect(description).toBeDefined();
    // avcC: version 1, profile/compat/level copied from the SPS.
    expect(Array.from(description!.subarray(0, 4))).toEqual([1, 0x42, 0xc0, 0x1f]);
    expect(chunks).toHaveLength(1);
    const lengthPrefixed = (nal: number[]) => [0, 0, 0, nal.length, ...nal];
    const data = Array.from(chunks[0]!.data);
    expect(data.slice(-lengthPrefixed(idr).length)).toEqual(lengthPrefixed(idr));
    // No Annex-B start codes may reach WebKit's decoder.
    for (const nal of [sps, pps, idr]) {
      const start = data.indexOf(nal[0]!);
      if (start >= 4) expect(data.slice(start - 4, start)).not.toEqual([0, 0, 0, 1]);
    }
  });

  test("clean H.264 profile switches reconfigure without resetting queued frames", async () => {
    let now = 0;
    installBrowserGlobals(() => now);
    const queued: { type: string; timestamp: number }[] = [];
    const presented: number[] = [];
    const decoders: FakeVideoDecoderForProfileSwitch[] = [];
    const configuredCodecs: string[] = [];
    let resets = 0;
    class FakeVideoDecoderForProfileSwitch {
      constructor(private readonly init: { output: (frame: unknown) => void }) {
        decoders.push(this);
      }
      get decodeQueueSize() {
        return queued.length;
      }
      configure(config: { codec: string }) {
        configuredCodecs.push(config.codec);
      }
      reset() {
        resets += 1;
        queued.length = 0;
      }
      decode(chunk: { init: { type: string; timestamp: number } }) {
        queued.push(chunk.init);
      }
      drain() {
        for (const chunk of queued.splice(0)) {
          this.init.output({
            timestamp: chunk.timestamp,
            displayWidth: 64,
            displayHeight: 64,
            close() {},
          });
        }
      }
      close() {}
    }
    class FakeEncodedVideoChunk {
      constructor(public readonly init: unknown) {}
    }
    class FakeTrackGenerator {
      track = { stop() {} };
      writable = new WritableStream({
        write(frame: { timestamp: number }) {
          presented.push(frame.timestamp);
        },
      });
    }
    defineGlobal("VideoDecoder", FakeVideoDecoderForProfileSwitch);
    defineGlobal("EncodedVideoChunk", FakeEncodedVideoChunk);
    defineGlobal("MediaStreamTrackGenerator", FakeTrackGenerator);
    const video = Object.assign(new FakeVideo(), {
      ownerDocument: { createElement: () => ({}) },
    });
    const channel = new FakeDataChannel();
    const attached = attachDataChannelVideo(
      channel as unknown as RTCDataChannel,
      null,
      video as unknown as HTMLVideoElement,
    );
    const keyframe = (seq: number, profile: number) => {
      const au = [
        0,
        0,
        0,
        1,
        0x67,
        profile,
        0x00,
        0x1f,
        0x00,
        0x00,
        0,
        0,
        0,
        1,
        0x68,
        0xee,
        0x3c,
        0x80,
        0,
        0,
        0,
        1,
        0x65,
        0x88,
      ];
      const bytes = new Uint8Array(5 + au.length);
      bytes[0] = seq;
      bytes[4] = 1;
      bytes.set(au, 5);
      return bytes.buffer;
    };
    channel.onmessage?.({ data: keyframe(0, 0x42) } as MessageEvent);
    expect(decoders[0]!.decodeQueueSize).toBe(1);
    const firstTimestamp = queued[0]!.timestamp;
    now = 16;
    channel.onmessage?.({ data: keyframe(1, 0x4d) } as MessageEvent);
    expect(decoders[0]!.decodeQueueSize).toBe(2);
    expect(queued.map((chunk) => chunk.type)).toEqual(["key", "key"]);
    const expectedTimestamps = queued.map((chunk) => chunk.timestamp);
    expect(expectedTimestamps[0]).toBe(firstTimestamp);
    expect(expectedTimestamps[1]).toBeGreaterThan(firstTimestamp);
    decoders[0]!.drain();
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(presented).toEqual(expectedTimestamps);
    expect(decoders[0]!.decodeQueueSize).toBe(0);
    expect(configuredCodecs).toEqual(["avc1.42001f", "avc1.4d001f"]);
    expect(resets).toBe(0);
    attached?.drop();
  });

  test("data-channel stats expose wire bytes, decode shape, and loss counters", () => {
    installBrowserGlobals(() => 0);
    let output: ((frame: unknown) => void) | null = null;
    class FakeVideoDecoder {
      decodeQueueSize = 0;
      constructor(init: { output: (frame: unknown) => void }) {
        output = init.output;
      }
      configure() {}
      reset() {}
      decode(chunk: { init: { timestamp: number } }) {
        output?.({
          timestamp: chunk.init.timestamp,
          displayWidth: 1280,
          displayHeight: 720,
          close() {},
        });
      }
      close() {}
    }
    class FakeEncodedVideoChunk {
      constructor(public readonly init: unknown) {}
    }
    class FakeTrackGenerator {
      track = { stop() {} };
      writable = new WritableStream();
    }
    defineGlobal("VideoDecoder", FakeVideoDecoder);
    defineGlobal("EncodedVideoChunk", FakeEncodedVideoChunk);
    defineGlobal("MediaStreamTrackGenerator", FakeTrackGenerator);
    const video = Object.assign(new FakeVideo(), {
      ownerDocument: { createElement: () => ({}) },
    });
    const channel = new FakeDataChannel();
    const handle = attachDataChannelVideo(
      channel as unknown as RTCDataChannel,
      null,
      video as unknown as HTMLVideoElement,
    );
    const message = (seq: number, key: boolean) => {
      const au = key ? [0, 0, 0, 1, 0x65, 1] : [0, 0, 0, 1, 0x41, 1];
      const bytes = new Uint8Array(5 + au.length);
      bytes[0] = seq;
      bytes[4] = key ? 1 : 0;
      bytes.set(au, 5);
      return bytes.buffer;
    };
    channel.onmessage?.({ data: message(0, true) } as MessageEvent);
    channel.onmessage?.({ data: message(1, false) } as MessageEvent);
    expect(handle.stats()).toMatchObject({
      decoded: 2,
      width: 1280,
      height: 720,
      codec: "h264",
      bytes: 22,
      packetsLost: 0,
    });
    expect(handle.stats().decodeTimedFrames).toBe(2);
    handle.drop();
  });

  test("keyframe recovery skips do not amplify data-channel loss feedback", () => {
    installBrowserGlobals(() => 0);
    class FakeVideoDecoder {
      decodeQueueSize = 0;
      configure() {}
      reset() {}
      decode() {}
      close() {}
    }
    class FakeEncodedVideoChunk {
      constructor(public readonly init: unknown) {}
    }
    class FakeTrackGenerator {
      track = { stop() {} };
      writable = new WritableStream();
    }
    defineGlobal("VideoDecoder", FakeVideoDecoder);
    defineGlobal("EncodedVideoChunk", FakeEncodedVideoChunk);
    defineGlobal("MediaStreamTrackGenerator", FakeTrackGenerator);
    const video = Object.assign(new FakeVideo(), {
      ownerDocument: { createElement: () => ({}) },
    });
    const channel = new FakeDataChannel();
    const handle = attachDataChannelVideo(
      channel as unknown as RTCDataChannel,
      null,
      video as unknown as HTMLVideoElement,
    );
    const message = (seq: number, key: boolean) => {
      const au = key ? [0, 0, 0, 1, 0x65, 1] : [0, 0, 0, 1, 0x41, 1];
      const bytes = new Uint8Array(5 + au.length);
      bytes[0] = seq;
      bytes[4] = key ? 1 : 0;
      bytes.set(au, 5);
      return bytes.buffer;
    };
    const receive = (seq: number, key = false) =>
      channel.onmessage?.({ data: message(seq, key) } as MessageEvent);

    receive(0, true);
    for (let seq = 1; seq <= 10; seq += 1) receive(seq);
    expect(handle.takeLinkLoss?.()).toEqual({ loss: 0, lost: 0, received: 11 });

    // Lose only sequence 11. Complete successors overflow the reorder window
    // and are discarded while waiting for IDR 40. All of them arrived, so only
    // the actual hole may contribute loss evidence.
    for (let seq = 12; seq < 40; seq += 1) receive(seq);
    expect(channel.sent).toContain("KF");
    receive(40, true);

    const stats = handle.takeLinkLoss?.();
    expect(stats?.loss).toBeGreaterThan(0);
    expect(stats?.loss).toBeLessThan(0.1);
    expect(stats?.lost).toBe(1);
    handle.drop();
  });

  test("post-key deltas arriving before the recovery keyframe are preserved", () => {
    installBrowserGlobals(() => 0);
    const decoded: number[] = [];
    class FakeVideoDecoder {
      decodeQueueSize = 0;
      configure() {}
      reset() {}
      decode(chunk: { init: { timestamp: number } }) {
        decoded.push(Math.round(chunk.init.timestamp / 16_000));
      }
      close() {}
    }
    class FakeEncodedVideoChunk {
      constructor(public readonly init: unknown) {}
    }
    class FakeTrackGenerator {
      track = { stop() {} };
      writable = new WritableStream();
    }
    defineGlobal("VideoDecoder", FakeVideoDecoder);
    defineGlobal("EncodedVideoChunk", FakeEncodedVideoChunk);
    defineGlobal("MediaStreamTrackGenerator", FakeTrackGenerator);
    const video = Object.assign(new FakeVideo(), {
      ownerDocument: { createElement: () => ({}) },
    });
    const channel = new FakeDataChannel();
    const handle = attachDataChannelVideo(
      channel as unknown as RTCDataChannel,
      null,
      video as unknown as HTMLVideoElement,
    );
    const message = (seq: number, key: boolean) => {
      const au = key ? [0, 0, 0, 1, 0x65, 1] : [0, 0, 0, 1, 0x41, 1];
      const bytes = new Uint8Array(5 + au.length);
      bytes[0] = seq;
      bytes[4] = key ? 1 : 0;
      bytes.set(au, 5);
      return bytes.buffer;
    };
    const receive = (seq: number, key = false) =>
      channel.onmessage?.({ data: message(seq, key) } as MessageEvent);

    receive(0, true);
    for (let seq = 1; seq <= 10; seq += 1) receive(seq);
    for (let seq = 12; seq <= 28; seq += 1) receive(seq);
    expect(channel.sent).toContain("KF");

    // The unordered delta lane can overtake the reliable IDR lane. Sequences
    // 41 and 42 belong after the recovery IDR at sequence 40, so they must
    // drain immediately after it instead of becoming another artificial gap.
    receive(41);
    receive(42);
    receive(40, true);

    expect(decoded).toEqual([...Array.from({ length: 11 }, (_, seq) => seq), 40, 41, 42]);
    handle.drop();
  });

  test.each(["startup", "recovery"])(
    "fragmented %s keyframes preserve overtaking deltas",
    (phase) => {
      const intervals: (() => void)[] = [];
      installBrowserGlobals((callback) => {
        intervals.push(callback);
        return intervals.length;
      });
      const decoded: number[] = [];
      class FakeVideoDecoder {
        decodeQueueSize = 0;
        configure() {}
        reset() {}
        decode(chunk: { init: { timestamp: number } }) {
          decoded.push(Math.round(chunk.init.timestamp / 16_000));
        }
        close() {}
      }
      class FakeEncodedVideoChunk {
        constructor(public readonly init: unknown) {}
      }
      class FakeTrackGenerator {
        track = { stop() {} };
        writable = new WritableStream();
      }
      defineGlobal("VideoDecoder", FakeVideoDecoder);
      defineGlobal("EncodedVideoChunk", FakeEncodedVideoChunk);
      defineGlobal("MediaStreamTrackGenerator", FakeTrackGenerator);
      const video = Object.assign(new FakeVideo(), {
        ownerDocument: { createElement: () => ({}) },
      });
      const channel = new FakeDataChannel();
      const handle = attachDataChannelVideo(
        channel as unknown as RTCDataChannel,
        null,
        video as unknown as HTMLVideoElement,
      );
      const message = (seq: number, key: boolean, part = 0, parts = 1) => {
        const au = key ? [0, 0, 0, 1, 0x65, 1] : [0, 0, 0, 1, 0x41, 1];
        const fragmented = parts > 1;
        const bytes = new Uint8Array((fragmented ? 9 : 5) + au.length);
        bytes[0] = seq;
        bytes[4] = (key ? 1 : 0) | (fragmented ? 2 : 0);
        let offset = 5;
        if (fragmented) {
          bytes[5] = part;
          bytes[7] = parts;
          offset = 9;
        }
        bytes.set(au, offset);
        return bytes.buffer;
      };
      const receive = (seq: number, key = false, part = 0, parts = 1) =>
        channel.onmessage?.({ data: message(seq, key, part, parts) } as MessageEvent);

      if (phase === "recovery") {
        receive(0, true);
        for (let seq = 2; seq <= 18; seq += 1) receive(seq);
        expect(channel.sent).toContain("KF");
      }
      const key = phase === "startup" ? 0 : 30;
      receive(key, true, 0, 2);
      receive(key + 1);
      receive(key + 2);
      for (const callback of intervals) callback();

      // A constrained reliable IDR lane may need longer than the lossy delta
      // reorder window. The half-received keyframe must still accept its final
      // fragment and drain the post-key deltas that overtook it.
      receive(key, true, 1, 2);
      expect(decoded).toEqual(phase === "startup" ? [0, 1, 2] : [0, 30, 31, 32]);
      handle.drop();
    },
  );

  test("stale pre-keyframe partial deltas and late fragments do not trigger follow-up keyframe requests", () => {
    const intervals: (() => void)[] = [];
    installBrowserGlobals((callback) => {
      intervals.push(callback);
      return intervals.length;
    });
    const decoded: number[] = [];
    class FakeVideoDecoder {
      decodeQueueSize = 0;
      configure() {}
      reset() {}
      decode(chunk: { init: { timestamp: number } }) {
        decoded.push(Math.round(chunk.init.timestamp / 16_000));
      }
      close() {}
    }
    class FakeEncodedVideoChunk {
      constructor(public readonly init: unknown) {}
    }
    class FakeTrackGenerator {
      track = { stop() {} };
      writable = new WritableStream();
    }
    defineGlobal("VideoDecoder", FakeVideoDecoder);
    defineGlobal("EncodedVideoChunk", FakeEncodedVideoChunk);
    defineGlobal("MediaStreamTrackGenerator", FakeTrackGenerator);
    const video = Object.assign(new FakeVideo(), {
      ownerDocument: { createElement: () => ({}) },
    });
    const channel = new FakeDataChannel();
    const idrChannel = new FakeDataChannel();
    let now = 10_000;
    const realDateNow = Date.now;
    Date.now = () => now;
    try {
      const handle = attachDataChannelVideo(
        channel as unknown as RTCDataChannel,
        idrChannel as unknown as RTCDataChannel,
        video as unknown as HTMLVideoElement,
      );
      const message = (seq: number, key: boolean, part = 0, parts = 1) => {
        const au = key ? [0, 0, 0, 1, 0x65, 1] : [0, 0, 0, 1, 0x41, 1];
        const fragmented = parts > 1;
        const bytes = new Uint8Array((fragmented ? 9 : 5) + au.length);
        bytes[0] = seq;
        bytes[4] = (key ? 1 : 0) | (fragmented ? 2 : 0);
        let offset = 5;
        if (fragmented) {
          bytes[5] = part;
          bytes[7] = parts;
          offset = 9;
        }
        bytes.set(au, offset);
        return bytes.buffer;
      };
      const receive = (seq: number, key = false, part = 0, parts = 1) =>
        (key ? idrChannel : channel).onmessage?.({
          data: message(seq, key, part, parts),
        } as MessageEvent);

      // Deliver initial IDR, then drop seq 1 to enter recovery while leaving
      // an incomplete partial delta (seq 10, within the 16-frame window) in
      // `pending` long enough to prove fragment loss before IDR seq 20 supersedes it.
      receive(0, true);
      idrChannel.sent = [];
      for (let seq = 2; seq <= 19; seq += 1) {
        if (seq === 10) {
          receive(seq, false, 0, 2);
        } else {
          receive(seq);
        }
      }
      expect(idrChannel.sent).toEqual(["KF"]);
      now += 150;
      receive(20, true);
      idrChannel.sent = [];

      // Pruning the stalled partial delta (seq 10) must still report it to
      // congestion control (seq 1 + seq 10 lost) without firing a follow-up KF.
      expect(handle.stats().packetsLost).toBe(2);

      // A late trailing fragment of seq 10 arrives after recovery, followed by
      // normal post-recovery deltas and expiry ticks past DC_REORDER_AGE_MS.
      receive(10, false, 1, 2);
      now += 500;
      for (const callback of intervals) callback();
      receive(21);
      receive(22);

      expect(idrChannel.sent).toEqual([]);
      expect(decoded).toEqual([0, 20, 21, 22]);
      handle.drop();
    } finally {
      Date.now = realDateNow;
    }
  });

  test("delivering a delayed recovery keyframe does not emit an extra keyframe request", () => {
    installBrowserGlobals(() => 0);
    const decoded: number[] = [];
    class FakeVideoDecoder {
      decodeQueueSize = 0;
      configure() {}
      reset() {}
      decode(chunk: { init: { timestamp: number } }) {
        decoded.push(Math.round(chunk.init.timestamp / 16_000));
      }
      close() {}
    }
    class FakeEncodedVideoChunk {
      constructor(public readonly init: unknown) {}
    }
    class FakeTrackGenerator {
      track = { stop() {} };
      writable = new WritableStream();
    }
    defineGlobal("VideoDecoder", FakeVideoDecoder);
    defineGlobal("EncodedVideoChunk", FakeEncodedVideoChunk);
    defineGlobal("MediaStreamTrackGenerator", FakeTrackGenerator);
    const video = Object.assign(new FakeVideo(), {
      ownerDocument: { createElement: () => ({}) },
    });
    const channel = new FakeDataChannel();
    const idrChannel = new FakeDataChannel();
    let now = 20_000;
    const realDateNow = Date.now;
    Date.now = () => now;
    try {
      const handle = attachDataChannelVideo(
        channel as unknown as RTCDataChannel,
        idrChannel as unknown as RTCDataChannel,
        video as unknown as HTMLVideoElement,
      );
      const message = (seq: number, key: boolean) => {
        const au = key ? [0, 0, 0, 1, 0x65, 1] : [0, 0, 0, 1, 0x41, 1];
        const bytes = new Uint8Array(5 + au.length);
        bytes[0] = seq;
        bytes[4] = key ? 1 : 0;
        bytes.set(au, 5);
        return bytes.buffer;
      };
      const receive = (seq: number, key = false) =>
        (key ? idrChannel : channel).onmessage?.({
          data: message(seq, key),
        } as MessageEvent);

      receive(0, true);
      idrChannel.sent = [];
      for (let seq = 2; seq <= 18; seq += 1) receive(seq);
      expect(idrChannel.sent).toEqual(["KF"]);

      // Recovery IDR arrives > 250ms after the KF request; accepting it must
      // clear waitingForKey without firing a second KF request.
      now += 350;
      receive(25, true);
      expect(idrChannel.sent).toEqual(["KF"]);
      expect(decoded).toEqual([0, 25]);
      handle.drop();
    } finally {
      Date.now = realDateNow;
    }
  });

  test("keyframe requests use the reliable idr channel when present", () => {
    installBrowserGlobals(() => 0);
    class FakeVideoDecoder {
      decodeQueueSize = 0;
      configure() {}
      reset() {}
      decode() {}
      close() {}
    }
    class FakeEncodedVideoChunk {
      constructor(public readonly init: unknown) {}
    }
    class FakeTrackGenerator {
      track = { stop() {} };
      writable = new WritableStream();
    }
    defineGlobal("VideoDecoder", FakeVideoDecoder);
    defineGlobal("EncodedVideoChunk", FakeEncodedVideoChunk);
    defineGlobal("MediaStreamTrackGenerator", FakeTrackGenerator);
    const video = Object.assign(new FakeVideo(), {
      ownerDocument: { createElement: () => ({}) },
    });
    const channel = new FakeDataChannel();
    const idrChannel = new FakeDataChannel();
    attachDataChannelVideo(
      channel as unknown as RTCDataChannel,
      idrChannel as unknown as RTCDataChannel,
      video as unknown as HTMLVideoElement,
    );
    expect(idrChannel.sent).toContain("KF");
    expect(channel.sent).not.toContain("KF");
  });

  test("data-channel loss requests recovery as soon as the reorder window overflows", () => {
    installBrowserGlobals(() => 0);
    class FakeVideoDecoder {
      decodeQueueSize = 0;
      configure() {}
      reset() {}
      decode() {}
      close() {}
    }
    class FakeEncodedVideoChunk {
      constructor(public readonly init: unknown) {}
    }
    class FakeTrackGenerator {
      track = { stop() {} };
      writable = new WritableStream();
    }
    defineGlobal("VideoDecoder", FakeVideoDecoder);
    defineGlobal("EncodedVideoChunk", FakeEncodedVideoChunk);
    defineGlobal("MediaStreamTrackGenerator", FakeTrackGenerator);
    const video = Object.assign(new FakeVideo(), {
      ownerDocument: { createElement: () => ({}) },
    });
    const channel = new FakeDataChannel();
    attachDataChannelVideo(
      channel as unknown as RTCDataChannel,
      null,
      video as unknown as HTMLVideoElement,
    );
    const message = (seq: number, key: boolean) => {
      const au = key ? [0, 0, 0, 1, 0x65, 1] : [0, 0, 0, 1, 0x41, 1];
      const bytes = new Uint8Array(17 + au.length);
      bytes[0] = seq;
      bytes[4] = key ? 1 : 0;
      bytes[7] = 1;
      bytes.set(au, 17);
      return bytes.buffer;
    };
    const receive = (seq: number, key = false) =>
      channel.onmessage?.({ data: message(seq, key) } as MessageEvent);
    receive(0, true);
    channel.sent = [];
    for (let seq = 2; seq <= 17; seq += 1) receive(seq);
    expect(channel.sent).not.toContain("KF");
    receive(18);
    expect(channel.sent).toContain("KF");
  });

  test.each([0, 0x7fff_ffff, 0xffff_fffe])(
    "loss accounting survives expiry and recovery from sequence %i",
    (start) => {
      const intervals: (() => void)[] = [];
      installBrowserGlobals((callback) => {
        intervals.push(callback);
        return intervals.length;
      });
      class FakeVideoDecoder {
        decodeQueueSize = 0;
        configure() {}
        reset() {}
        decode() {}
        close() {}
      }
      class FakeEncodedVideoChunk {
        constructor(public readonly init: unknown) {}
      }
      class FakeTrackGenerator {
        track = { stop() {} };
        writable = new WritableStream();
      }
      defineGlobal("VideoDecoder", FakeVideoDecoder);
      defineGlobal("EncodedVideoChunk", FakeEncodedVideoChunk);
      defineGlobal("MediaStreamTrackGenerator", FakeTrackGenerator);
      const video = Object.assign(new FakeVideo(), {
        ownerDocument: { createElement: () => ({}) },
      });
      const channel = new FakeDataChannel();
      const handle = attachDataChannelVideo(
        channel as unknown as RTCDataChannel,
        null,
        video as unknown as HTMLVideoElement,
      );
      const message = (seq: number, key: boolean) => {
        const au = key ? [0, 0, 0, 1, 0x65, 1] : [0, 0, 0, 1, 0x41, 1];
        const bytes = new Uint8Array(5 + au.length);
        new DataView(bytes.buffer).setUint32(0, seq >>> 0, true);
        bytes[4] = key ? 1 : 0;
        bytes.set(au, 5);
        return bytes.buffer;
      };
      const receive = (seq: number, key = false) =>
        channel.onmessage?.({ data: message((start + seq) >>> 0, key) } as MessageEvent);
      const originalNow = Date.now;
      let now = 1_000;
      Date.now = () => now;
      try {
        receive(0, true);
        channel.sent = [];
        now = 1_100;
        receive(2);
        receive(3);
        expect(channel.sent).not.toContain("KF");
        now = 1_501;
        for (const callback of intervals) callback();
        expect(channel.sent).toContain("KF");
        expect(handle.takeLinkLoss?.()).toEqual({ loss: 0.25, lost: 1, received: 3 });
        expect(handle.takeLinkLoss?.()).toEqual({ loss: 0, lost: 0, received: 0 });
        // A duplicate fragment must not recreate a partial AU for a frame that
        // already arrived complete, even while reference repair is pending.
        now = 1_600;
        const partial = new Uint8Array([0, 0, 0, 0, 2, 0, 0, 2, 0, 1]);
        const partialHeader = new DataView(partial.buffer);
        partialHeader.setUint32(0, (start + 2) >>> 0, true);
        channel.onmessage?.({ data: partial.buffer } as MessageEvent);
        now = 2_101;
        for (const callback of intervals) callback();
        expect(handle.takeLinkLoss?.()).toEqual({ loss: 0, lost: 0, received: 0 });
        now = 2_200;
        partialHeader.setUint32(0, (start + 1) >>> 0, true);
        channel.onmessage?.({ data: partial.buffer } as MessageEvent);
        now = 2_701;
        for (const callback of intervals) callback();
        expect(handle.takeLinkLoss?.()).toEqual({ loss: 0, lost: 0, received: 0 });
        receive(4, true);
        expect(handle.takeLinkLoss?.()).toEqual({ loss: 0, lost: 0, received: 1 });
        // An incomplete frame still contributes exactly one loss, including
        // after late fragments arrive in a later reporting window.
        now = 2_800;
        partialHeader.setUint32(0, (start + 5) >>> 0, true);
        channel.onmessage?.({ data: partial.buffer } as MessageEvent);
        receive(6);
        now = 3_301;
        for (const callback of intervals) callback();
        expect(handle.takeLinkLoss?.()).toEqual({ loss: 0.5, lost: 1, received: 1 });
        now = 3_400;
        partial[5] = 1;
        channel.onmessage?.({ data: partial.buffer } as MessageEvent);
        now = 3_901;
        for (const callback of intervals) callback();
        expect(handle.takeLinkLoss?.()).toEqual({ loss: 0, lost: 0, received: 0 });
        receive(7, true);
        handle.takeLinkLoss?.();
        now = 4_000;
        partial[5] = 0;
        partialHeader.setUint32(0, (start + 8) >>> 0, true);
        channel.onmessage?.({ data: partial.buffer } as MessageEvent);
        now = 4_501;
        for (const callback of intervals) callback();
        expect(handle.takeLinkLoss?.()).toEqual({ loss: 1, lost: 1, received: 0 });
        // Loss feedback continues while the decoder waits for a replacement IDR.
        receive(10);
        receive(12);
        now = 5_002;
        for (const callback of intervals) callback();
        expect(handle.takeLinkLoss?.()).toEqual({ loss: 0.5, lost: 2, received: 2 });
        receive(13, true);
        expect(handle.takeLinkLoss?.()).toEqual({ loss: 0, lost: 0, received: 1 });

        // A keyframe that skips an old hole cannot declare future deltas lost.
        receive(17);
        receive(15, true);
        receive(16);
        expect(handle.takeLinkLoss?.()).toEqual({ loss: 0.25, lost: 1, received: 3 });
        expect((window as unknown as { __dcv: { fed: number } }).__dcv.fed).toBe(7);
      } finally {
        Date.now = originalNow;
        handle.drop();
      }
    },
  );

  test("data-channel reassembly tolerates fragmented frames interleaved with newer sequences", () => {
    installBrowserGlobals(() => 0);
    class FakeVideoDecoder {
      decodeQueueSize = 0;
      configure() {}
      reset() {}
      decode() {}
      close() {}
    }
    class FakeEncodedVideoChunk {
      constructor(public readonly init: unknown) {}
    }
    class FakeTrackGenerator {
      track = { stop() {} };
      writable = new WritableStream();
    }
    defineGlobal("VideoDecoder", FakeVideoDecoder);
    defineGlobal("EncodedVideoChunk", FakeEncodedVideoChunk);
    defineGlobal("MediaStreamTrackGenerator", FakeTrackGenerator);
    const video = Object.assign(new FakeVideo(), {
      ownerDocument: { createElement: () => ({}) },
    });
    const channel = new FakeDataChannel();
    attachDataChannelVideo(
      channel as unknown as RTCDataChannel,
      null,
      video as unknown as HTMLVideoElement,
    );
    const message = (seq: number, key: boolean, part = 0, parts = 1) => {
      const au = key ? [0, 0, 0, 1, 0x65, 1] : [0, 0, 0, 1, 0x41, 1];
      const fragmented = parts > 1;
      const bytes = new Uint8Array((fragmented ? 9 : 5) + au.length);
      bytes[0] = seq;
      bytes[4] = (key ? 1 : 0) | (fragmented ? 2 : 0);
      let offset = 5;
      if (fragmented) {
        bytes[5] = part;
        bytes[7] = parts;
        offset = 9;
      }
      bytes.set(au, offset);
      return bytes.buffer;
    };
    const receive = (seq: number, key = false, part = 0, parts = 1) =>
      channel.onmessage?.({ data: message(seq, key, part, parts) } as MessageEvent);
    receive(0, true);
    channel.sent = [];
    receive(1, false, 0, 2);
    for (let seq = 2; seq <= 17; seq += 1) receive(seq);
    expect(channel.sent).not.toContain("KF");
    receive(1, false, 1, 2);
    expect(channel.sent).not.toContain("KF");
  });

  test("idle heartbeat sequence watermarks expose a lost final delta", () => {
    installBrowserGlobals(() => 0);
    class FakeVideoDecoder {
      decodeQueueSize = 0;
      configure() {}
      reset() {}
      decode() {}
      close() {}
    }
    class FakeEncodedVideoChunk {
      constructor(public readonly init: unknown) {}
    }
    class FakeTrackGenerator {
      track = { stop() {} };
      writable = new WritableStream();
    }
    defineGlobal("VideoDecoder", FakeVideoDecoder);
    defineGlobal("EncodedVideoChunk", FakeEncodedVideoChunk);
    defineGlobal("MediaStreamTrackGenerator", FakeTrackGenerator);
    const video = Object.assign(new FakeVideo(), {
      ownerDocument: { createElement: () => ({}) },
    });
    const channel = new FakeDataChannel();
    attachDataChannelVideo(
      channel as unknown as RTCDataChannel,
      null,
      video as unknown as HTMLVideoElement,
    );
    const frame = (seq: number, key: boolean) => {
      const au = key ? [0, 0, 0, 1, 0x65, 1] : [0, 0, 0, 1, 0x41, 1];
      const bytes = new Uint8Array(5 + au.length);
      bytes[0] = seq;
      bytes[4] = key ? 1 : 0;
      bytes.set(au, 5);
      return bytes.buffer;
    };
    const heartbeat = (seq: number) => {
      const bytes = new Uint8Array(5);
      bytes[0] = seq;
      bytes[4] = 8;
      return bytes.buffer;
    };
    const receive = (data: ArrayBuffer) => channel.onmessage?.({ data } as MessageEvent);
    receive(frame(0, true));
    channel.sent = [];
    receive(heartbeat(1));
    expect(channel.sent).not.toContain("KF");
    receive(heartbeat(2));
    expect(channel.sent).toContain("KF");
  });

  test("incomplete access-unit loss requests keyframe recovery after the reorder window", () => {
    installBrowserGlobals(() => 0);
    class FakeVideoDecoder {
      decodeQueueSize = 0;
      configure() {}
      reset() {}
      decode() {}
      close() {}
    }
    class FakeEncodedVideoChunk {
      constructor(public readonly init: unknown) {}
    }
    class FakeTrackGenerator {
      track = { stop() {} };
      writable = new WritableStream();
    }
    defineGlobal("VideoDecoder", FakeVideoDecoder);
    defineGlobal("EncodedVideoChunk", FakeEncodedVideoChunk);
    defineGlobal("MediaStreamTrackGenerator", FakeTrackGenerator);
    const video = Object.assign(new FakeVideo(), {
      ownerDocument: { createElement: () => ({}) },
    });
    const channel = new FakeDataChannel();
    attachDataChannelVideo(
      channel as unknown as RTCDataChannel,
      null,
      video as unknown as HTMLVideoElement,
    );
    const message = (seq: number, key: boolean, part = 0, parts = 1) => {
      const au = key ? [0, 0, 0, 1, 0x65, 1] : [0, 0, 0, 1, 0x41, 1];
      const fragmented = parts > 1;
      const bytes = new Uint8Array((fragmented ? 9 : 5) + au.length);
      bytes[0] = seq;
      bytes[4] = (key ? 1 : 0) | (fragmented ? 2 : 0);
      let offset = 5;
      if (fragmented) {
        bytes[5] = part;
        bytes[7] = parts;
        offset = 9;
      }
      bytes.set(au, offset);
      return bytes.buffer;
    };
    const receive = (seq: number, key = false, part = 0, parts = 1) =>
      channel.onmessage?.({ data: message(seq, key, part, parts) } as MessageEvent);
    receive(0, true);
    channel.sent = [];
    receive(1, false, 0, 2);
    for (let seq = 2; seq <= 17; seq += 1) receive(seq);
    expect(channel.sent).not.toContain("KF");
    receive(18);
    expect(channel.sent).toContain("KF");
  });

  test("keyframe retry pauses after an in-flight keyframe signal", () => {
    const intervals: (() => void)[] = [];
    installBrowserGlobals((callback) => {
      intervals.push(callback);
      return intervals.length;
    });
    class FakeVideoDecoder {
      decodeQueueSize = 0;
      configure() {}
      reset() {}
      decode() {}
      close() {}
    }
    class FakeEncodedVideoChunk {
      constructor(public readonly init: unknown) {}
    }
    class FakeTrackGenerator {
      track = { stop() {} };
      writable = new WritableStream();
    }
    defineGlobal("VideoDecoder", FakeVideoDecoder);
    defineGlobal("EncodedVideoChunk", FakeEncodedVideoChunk);
    defineGlobal("MediaStreamTrackGenerator", FakeTrackGenerator);
    const video = Object.assign(new FakeVideo(), {
      ownerDocument: { createElement: () => ({}) },
    });
    const channel = new FakeDataChannel();
    (window as unknown as { __noEarlyKf?: boolean }).__noEarlyKf = true;
    const handle = attachDataChannelVideo(
      channel as unknown as RTCDataChannel,
      null,
      video as unknown as HTMLVideoElement,
    );
    for (const callback of intervals) callback();
    expect(channel.sent).toContain("KF");
    channel.sent = [];

    channel.onmessage?.({ data: "KI9" } as MessageEvent);
    for (const callback of intervals) callback();
    expect(channel.sent).not.toContain("KF");
    handle.drop();
  });

  test("keyframe retry pauses while recovery fragments are in flight", () => {
    const intervals: (() => void)[] = [];
    installBrowserGlobals((callback) => {
      intervals.push(callback);
      return intervals.length;
    });
    class FakeVideoDecoder {
      decodeQueueSize = 0;
      configure() {}
      reset() {}
      decode() {}
      close() {}
    }
    class FakeEncodedVideoChunk {
      constructor(public readonly init: unknown) {}
    }
    class FakeTrackGenerator {
      track = { stop() {} };
      writable = new WritableStream();
    }
    defineGlobal("VideoDecoder", FakeVideoDecoder);
    defineGlobal("EncodedVideoChunk", FakeEncodedVideoChunk);
    defineGlobal("MediaStreamTrackGenerator", FakeTrackGenerator);
    const video = Object.assign(new FakeVideo(), {
      ownerDocument: { createElement: () => ({}) },
    });
    const channel = new FakeDataChannel();
    (window as unknown as { __noEarlyKf?: boolean }).__noEarlyKf = true;
    const handle = attachDataChannelVideo(
      channel as unknown as RTCDataChannel,
      null,
      video as unknown as HTMLVideoElement,
    );
    for (const callback of intervals) callback();
    expect(channel.sent).toContain("KF");
    channel.sent = [];

    const fragment = (part: number) => {
      const au = [0, 0, 0, 1, 0x65, 1];
      const bytes = new Uint8Array(9 + au.length);
      bytes[0] = 7;
      bytes[4] = 1 | 2;
      bytes[5] = part;
      bytes[7] = 2;
      bytes.set(au, 9);
      return bytes.buffer;
    };
    channel.onmessage?.({ data: fragment(0) } as MessageEvent);
    for (const callback of intervals) callback();
    expect(channel.sent).not.toContain("KF");
    handle.drop();
  });

  test("waiting for a keyframe retries the recovery request", () => {
    const intervals: (() => void)[] = [];
    installBrowserGlobals((callback) => {
      intervals.push(callback);
      return intervals.length;
    });
    class FakeVideoDecoder {
      decodeQueueSize = 0;
      configure() {}
      reset() {}
      decode() {}
      close() {}
    }
    class FakeEncodedVideoChunk {
      constructor(public readonly init: unknown) {}
    }
    class FakeTrackGenerator {
      track = { stop() {} };
      writable = new WritableStream();
    }
    defineGlobal("VideoDecoder", FakeVideoDecoder);
    defineGlobal("EncodedVideoChunk", FakeEncodedVideoChunk);
    defineGlobal("MediaStreamTrackGenerator", FakeTrackGenerator);
    const video = Object.assign(new FakeVideo(), {
      ownerDocument: { createElement: () => ({}) },
    });
    const channel = new FakeDataChannel();
    (window as unknown as { __noEarlyKf?: boolean }).__noEarlyKf = true;
    const handle = attachDataChannelVideo(
      channel as unknown as RTCDataChannel,
      null,
      video as unknown as HTMLVideoElement,
    );
    expect(channel.sent).not.toContain("KF");
    for (const callback of intervals) callback();
    expect(channel.sent).toContain("KF");
    channel.sent = [];
    handle.drop();
    for (const callback of intervals) callback();
    expect(channel.sent).not.toContain("KF");
  });

  test("webcodecs teardown does not clear an unowned video srcObject", async () => {
    installBrowserGlobals(() => 0);
    let decoderError: ((error: Error) => void) | null = null;
    class FakeVideoDecoder {
      decodeQueueSize = 0;
      constructor(init: { error: (error: Error) => void }) {
        decoderError = init.error;
      }
      configure() {}
      decode() {}
      close() {}
    }
    class FakeEncodedVideoChunk {
      constructor(public readonly init: unknown) {}
    }
    class FakeTrackGenerator {
      track = { stop() {} };
      writable = new WritableStream();
    }
    defineGlobal("VideoDecoder", FakeVideoDecoder);
    defineGlobal("EncodedVideoChunk", FakeEncodedVideoChunk);
    defineGlobal("MediaStreamTrackGenerator", FakeTrackGenerator);

    const video = Object.assign(new FakeVideo(), {
      ownerDocument: { createElement: () => ({}) },
    });
    let readableController: ReadableStreamDefaultController<unknown> | null = null;
    const readable = new ReadableStream({
      start(controller) {
        readableController = controller;
      },
    });
    const writable = new WritableStream();
    let teardownNotified = 0;
    const handle = attachWebCodecsVideo(
      { readable, writable } as unknown as Parameters<typeof attachWebCodecsVideo>[0],
      video as unknown as HTMLVideoElement,
      () => {
        teardownNotified += 1;
      },
    );

    const liveStream = new FakeMediaStream();
    video.srcObject = liveStream;
    readableController!.enqueue({
      type: "key",
      timestamp: 0,
      data: new Uint8Array([0, 0, 0, 1, 0x65, 0x01]).buffer,
      getMetadata: () => ({ rtpTimestamp: 0 }),
    });
    await new Promise((resolve) => setTimeout(resolve, 10));
    expect(decoderError).not.toBeNull();
    // A single decoder error is not fatal: the decoder is rebuilt on the next
    // keyframe and the RTP leg stays untouched.
    decoderError!(new Error("Decoding error"));
    expect(video.srcObject).toBe(liveStream);
    expect(teardownNotified).toBe(0);
    // Repeated failure gives up on the WebCodecs path so the session falls
    // back to RTP video.
    decoderError!(new Error("Decoding error"));
    decoderError!(new Error("Decoding error"));
    expect(video.srcObject).toBe(liveStream);
    expect(teardownNotified).toBe(1);
    handle.drop();
  });
});

describe("wheel normalization", () => {
  test("keeps fine-grained trackpad deltas and normalizes delta modes", () => {
    expect(wheelPixels(1, 0)).toBe(1);
    expect(wheelPixels(0.5, 0)).toBe(0.5);
    expect(wheelPixels(100, 0)).toBe(100);
    expect(wheelPixels(3, 1)).toBeCloseTo(100, 5);
    expect(wheelPixels(0.5, 2)).toBe(400);
    expect(wheelPixels(10_000, 0)).toBe(4_000);
    expect(wheelPixels(Number.NaN, 0)).toBe(0);
  });
});
