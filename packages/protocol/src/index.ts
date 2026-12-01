export * from "./gamepad-extended";

export type HostLocation = { hostName: string; dnsName: string; url: string };
export type HostsResponse = {
  self: HostLocation;
  hosts: (HostLocation & { os: string; online: boolean })[];
};

export function assertHostsResponse(value: unknown): asserts value is HostsResponse {
  const location = (v: unknown): v is HostLocation => {
    if (!v || typeof v !== "object") return false;
    const h = v as Record<string, unknown>;
    if (
      typeof h.hostName !== "string" ||
      typeof h.dnsName !== "string" ||
      typeof h.url !== "string"
    )
      return false;
    try {
      const url = new URL(h.url);
      return ["http:", "https:"].includes(url.protocol) && !url.username && !url.password;
    } catch {
      return false;
    }
  };
  if (!value || typeof value !== "object") throw new Error("invalid hosts response");
  const response = value as Record<string, unknown>;
  if (
    !location(response.self) ||
    !Array.isArray(response.hosts) ||
    !response.hosts.every(
      (h: unknown) =>
        location(h) &&
        typeof (h as Record<string, unknown>).os === "string" &&
        typeof (h as Record<string, unknown>).online === "boolean",
    )
  )
    throw new Error("invalid hosts response");
}

export type ClipboardMessage = { readonly type: "clipboard"; readonly text: string };

export function parseClipboardMessage(data: unknown): ClipboardMessage | null {
  if (
    typeof data !== "string" ||
    new TextEncoder().encode(data).length >= MAX_CONTROL_MESSAGE_BYTES
  )
    return null;
  try {
    const value: unknown = JSON.parse(data);
    if (
      typeof value !== "object" ||
      value === null ||
      !("type" in value) ||
      value.type !== "clipboard" ||
      !("text" in value) ||
      typeof value.text !== "string"
    )
      return null;
    return { type: "clipboard", text: value.text };
  } catch {
    return null;
  }
}
/** The wire contract shared by the tailnet viewer and native agent. */
export const PROTOCOL_VERSION = 2 as const;
export type SupportedProtocolVersion = typeof PROTOCOL_VERSION;

export type GamepadReport = readonly [
  slot: number,
  buttons: number,
  leftTrigger: number,
  rightTrigger: number,
  leftX: number,
  leftY: number,
  rightX: number,
  rightY: number,
];

export type ControlMessage =
  | {
      readonly type: "pointer";
      readonly action: "move" | "down" | "up" | "wheel";
      readonly x: number;
      readonly y: number;
      readonly button?: 0 | 1 | 2;
      readonly deltaX?: number;
      readonly deltaY?: number;
    }
  | {
      readonly type: "key";
      readonly action: "down" | "up";
      readonly code: string;
      readonly key: string;
      readonly modifiers: number;
      readonly repeat: boolean;
    }
  | { readonly type: "display"; readonly displayId: string }
  | {
      /** Viewer caps below the host's configured maximums; omitted fields mean the maximum. */
      readonly type: "quality";
      readonly maxFps?: number;
      readonly maxBitrateKbps?: number;
      /** Physical pixels available to the rendered video; caps host encode dimensions. */
      readonly maxWidth?: number;
      readonly maxHeight?: number;
    }
  | {
      readonly type: "gamepad";
      readonly pads: readonly GamepadReport[];
      readonly dualShock4?: readonly {
        readonly slot: number;
        readonly leftTriggerPressed: boolean;
        readonly rightTriggerPressed: boolean;
        readonly touchpadPressed: boolean;
      }[];
    }
  | { readonly type: "release" }
  | { readonly type: "audio"; readonly enabled: boolean }
  | { readonly type: "text"; readonly text: string }
  | { readonly type: "ping"; readonly nonce: number; readonly sentAt: number }
  | { readonly type: "pong"; readonly nonce: number; readonly sentAt: number }
  | {
      /** Viewer-measured video loss fraction; the host adapts bitrate and fps to it. */
      readonly type: "link-stats";
      readonly loss: number;
      /** Unrecovered/received frame counts behind `loss`, for feedback confidence. */
      readonly lost?: number;
      readonly received?: number;
      /** Latest UDP round-trip time in milliseconds, when already known. */
      readonly rttMs?: number;
    };

export type DeviceCapabilities = {
  readonly protocolVersion: SupportedProtocolVersion;
  readonly platform: "windows" | "macos" | "linux";
  readonly architecture: "x64" | "arm64";
  readonly displays: readonly DisplayInfo[];
  readonly codecs: readonly VideoCodec[];
  readonly input: boolean;
  readonly clipboard: boolean;
  /** One-way host output audio; independent of permission to control the host. */
  readonly systemAudio: boolean;
  readonly audioOutputs?: readonly AudioOutput[];
  /** Whether the agent can accept remote input in this capability state. */
  readonly remoteInput?: boolean;
  /** Compact binary pointer-motion/gamepad messages on the native input lanes. */
  readonly binaryInput?: boolean;
  readonly gamepad?: boolean;
  readonly gamepadExtended?: boolean;
  readonly ready?: boolean;
  readonly readiness?: ReadinessState;
};

export type ReadinessState =
  | "ready"
  | "upgrade-required"
  | "capture-permission"
  | "input-permission"
  | "no-display"
  | "encoder-unavailable"
  | "starting";

export type DisplayInfo = {
  readonly id: string;
  readonly name: string;
  readonly width: number;
  readonly height: number;
  readonly scaleFactor: number;
  readonly primary: boolean;
};

export type AudioOutput = {
  readonly id: string;
  readonly name: string;
  readonly isDefault: boolean;
};

export type AudioOutputState = {
  readonly type: "audio-outputs";
  readonly outputs: readonly AudioOutput[];
  readonly selectedId: string | null;
};

export type VideoCodec = "h264" | "hevc" | "av1";

export type HostInfo = {
  readonly hostName: string;
  readonly platform: string;
  readonly version: string;
  readonly displays: readonly DisplayInfo[];
  readonly remoteInput: boolean;
  readonly capabilities: DeviceCapabilities & { readonly encoderBackends?: readonly string[] };
  readonly udpTransport?: boolean;
  readonly dangerouslyLogEverything?: boolean;
  readonly viewer: {
    readonly identity: {
      readonly login: string;
      readonly displayName: string;
      readonly tags: readonly string[];
    };
    readonly mayControl: boolean;
  };
};

export type UdpReadyMessage = {
  readonly type: "udp-ready";
  readonly port: number;
  readonly address: string;
  readonly token: string;
  readonly codec: VideoCodec;
  readonly audio: boolean;
  readonly mtu: number;
  readonly videoRepair?: boolean;
};

export type AgentClientMessage =
  | { readonly type: "udp-start"; readonly codecs: readonly VideoCodec[]; readonly audio: boolean }
  | { readonly type: "udp-control"; readonly base64: string }
  | ClipboardMessage
  | { readonly type: "end" }
  | { readonly type: "select-audio-output"; readonly outputId: string | null };

export type AgentServerMessage =
  | { readonly type: "hello"; readonly sessionId: string; readonly host: HostInfo }
  | UdpReadyMessage
  | { readonly type: "udp-feedback"; readonly base64: string }
  | ClipboardMessage
  | { readonly type: "end"; readonly reason: string }
  | AudioOutputState;

export function assertHostInfo(value: unknown): asserts value is HostInfo {
  if (
    !isRecord(value) ||
    typeof value.hostName !== "string" ||
    typeof value.platform !== "string" ||
    typeof value.version !== "string" ||
    typeof value.remoteInput !== "boolean" ||
    !Array.isArray(value.displays) ||
    !value.displays.every(isDisplayInfo) ||
    !isRecord(value.capabilities) ||
    (value.capabilities.audioOutputs !== undefined &&
      !isAudioOutputList(value.capabilities.audioOutputs)) ||
    !Array.isArray(value.capabilities.displays) ||
    !value.capabilities.displays.every(isDisplayInfo) ||
    !isRecord(value.viewer) ||
    typeof value.viewer.mayControl !== "boolean" ||
    !isRecord(value.viewer.identity) ||
    typeof value.viewer.identity.login !== "string" ||
    typeof value.viewer.identity.displayName !== "string" ||
    !Array.isArray(value.viewer.identity.tags) ||
    !value.viewer.identity.tags.every((tag) => typeof tag === "string")
  ) {
    throw new Error("invalid host info");
  }
}

export function parseAgentMessage(value: unknown): AgentServerMessage {
  if (!isRecord(value)) throw new Error("invalid agent message");
  switch (value.type) {
    case "hello":
      if (!isBoundedString(value.sessionId, 1, 128)) throw new Error("invalid session ID");
      assertHostInfo(value.host);
      return { type: "hello", sessionId: value.sessionId, host: value.host };
    case "udp-ready": {
      const { port, address, token, codec, audio, mtu, videoRepair } = value;
      if (
        typeof port !== "number" ||
        !Number.isInteger(port) ||
        port < 1 ||
        port > 65535 ||
        !isBoundedString(address, 1, 253) ||
        typeof token !== "string" ||
        !/^[0-9a-f]{16}$/i.test(token) ||
        (codec !== "av1" && codec !== "hevc" && codec !== "h264") ||
        typeof audio !== "boolean" ||
        typeof mtu !== "number" ||
        !Number.isInteger(mtu) ||
        mtu < 1 ||
        mtu > 1200 ||
        (videoRepair !== undefined && typeof videoRepair !== "boolean")
      )
        throw new Error("invalid UDP transport");
      return {
        type: "udp-ready",
        port,
        address,
        token,
        codec,
        audio,
        mtu,
        ...(videoRepair === undefined ? {} : { videoRepair }),
      };
    }
    case "udp-feedback":
      if (!isBoundedString(value.base64, 1, MAX_CONTROL_MESSAGE_BYTES))
        throw new Error("invalid feedback");
      return { type: "udp-feedback", base64: value.base64 };
    case "clipboard":
      if (!isBoundedString(value.text, 0, MAX_CONTROL_MESSAGE_BYTES - 1))
        throw new Error("invalid clipboard");
      return { type: "clipboard", text: value.text };
    case "end":
      if (!isBoundedString(value.reason, 1, 512)) throw new Error("invalid end reason");
      return { type: "end", reason: value.reason };
    case "audio-outputs": {
      const { outputs, selectedId } = value;
      if (
        !isAudioOutputList(outputs) ||
        (selectedId !== null &&
          (typeof selectedId !== "string" || !outputs.some((output) => output.id === selectedId)))
      ) {
        throw new Error("invalid audio outputs");
      }
      return { type: "audio-outputs", outputs, selectedId };
    }
    default:
      throw new Error("unknown agent message");
  }
}

function isAudioOutputList(value: unknown): value is AudioOutput[] {
  return (
    Array.isArray(value) &&
    value.every(
      (output) =>
        isRecord(output) &&
        isBoundedString(output.id, 1, 128) &&
        typeof output.name === "string" &&
        typeof output.isDefault === "boolean",
    )
  );
}

function isDisplayInfo(value: unknown): value is DisplayInfo {
  return (
    isRecord(value) &&
    typeof value.id === "string" &&
    typeof value.name === "string" &&
    typeof value.width === "number" &&
    typeof value.height === "number" &&
    typeof value.scaleFactor === "number" &&
    typeof value.primary === "boolean"
  );
}

export const MAX_CONTROL_MESSAGE_BYTES = 64 * 1024;

export function clampNormalizedCoordinate(value: number): number {
  if (!Number.isFinite(value)) return 0;
  return Math.max(0, Math.min(1, value));
}

const boundedStringEncoder = new TextEncoder();

function isBoundedString(value: unknown, min: number, max: number): value is string {
  if (typeof value !== "string") return false;
  const bytes = boundedStringEncoder.encode(value).length;
  return bytes >= min && bytes <= max;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
