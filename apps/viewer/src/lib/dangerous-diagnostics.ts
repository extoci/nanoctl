/**
 * Opt-in browser half of `--dangerously-log-everything`.
 *
 * Events are structured metadata only — counters, byte sizes, timings, sequence
 * numbers and state transitions. Never put pixels, encoded bitstream contents,
 * clipboard text, key contents, credentials, SDP or tailnet identities here.
 */

type Fields = Record<string, unknown>;

const MAX_BUFFERED_LINES = 2_000;
const startedAt = typeof performance !== "undefined" ? performance.now() : 0;
let enabled = false;
let sessionId = "";
let sequence = 0;
let droppedLines = 0;
let buffer: string[] = [];
let flushTimer: number | null = null;
let flushInFlight = false;

function nowMonoMs(): number {
  return (
    Math.round(((typeof performance !== "undefined" ? performance.now() : 0) - startedAt) * 1000) /
    1000
  );
}

export function dangerousDiagnosticsEnabled(): boolean {
  return enabled;
}

function scheduleFlush(): void {
  if (!enabled || flushTimer !== null || typeof window === "undefined") return;
  flushTimer = window.setTimeout(() => {
    flushTimer = null;
    void flushDangerousDiagnostics();
  }, 1_000);
}

export function configureDangerousDiagnostics(nextEnabled: boolean, nextSessionId?: string): void {
  if (nextSessionId) sessionId = nextSessionId;
  if (!nextEnabled) return;
  const firstEnable = !enabled;
  enabled = true;
  if (firstEnable) {
    diagEvent("client.diagnostics.enabled", {
      userAgent: navigator.userAgent,
      platform: navigator.platform,
      cores: navigator.hardwareConcurrency ?? null,
      devicePixelRatio: window.devicePixelRatio ?? null,
      screen: { width: screen.width, height: screen.height },
    });
  } else {
    diagEvent("client.diagnostics.session", {});
  }
  scheduleFlush();
}

export function diagEvent(event: string, fields: Fields = {}): void {
  if (!enabled) return;
  sequence += 1;
  const line = JSON.stringify({
    v: 1,
    side: "client",
    event,
    seq: sequence,
    sessionId,
    tsMs: Date.now(),
    monoMs: nowMonoMs(),
    ...fields,
  });
  if (buffer.length >= MAX_BUFFERED_LINES) {
    droppedLines += 1;
    return;
  }
  buffer.push(line);
  if (buffer.length >= 200) void flushDangerousDiagnostics();
  else scheduleFlush();
}

export async function flushDangerousDiagnostics(): Promise<void> {
  if (!enabled || flushInFlight || buffer.length === 0) return;
  flushInFlight = true;
  const lines = buffer;
  buffer = [];
  if (droppedLines > 0) {
    lines.push(
      JSON.stringify({
        v: 1,
        side: "client",
        event: "client.diagnostics.linesDropped",
        seq: ++sequence,
        sessionId,
        tsMs: Date.now(),
        monoMs: nowMonoMs(),
        dropped: droppedLines,
      }),
    );
    droppedLines = 0;
  }
  try {
    const response = await fetch("/v1/diagnostics/client-log", {
      method: "POST",
      cache: "no-store",
      headers: { "content-type": "application/x-ndjson" },
      body: `${lines.join("\n")}\n`,
    });
    if (!response.ok) throw new Error(`upload ${response.status}`);
  } catch {
    buffer = [...lines.slice(-MAX_BUFFERED_LINES), ...buffer].slice(0, MAX_BUFFERED_LINES);
  } finally {
    flushInFlight = false;
    if (buffer.length > 0) scheduleFlush();
  }
}

if (typeof window !== "undefined") {
  window.addEventListener("pagehide", () => {
    if (!enabled || buffer.length === 0) return;
    const body = `${buffer.join("\n")}\n`;
    if (body.length < 60_000 && typeof navigator.sendBeacon === "function") {
      navigator.sendBeacon(
        "/v1/diagnostics/client-log",
        new Blob([body], { type: "application/x-ndjson" }),
      );
    }
  });
}
