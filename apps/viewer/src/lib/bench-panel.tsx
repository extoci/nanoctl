import { useEffect, useRef, useState } from "react";
import type { BenchModeInfo } from "@nanoctl/protocol";
import { summarizeClientSamples, type MultiHostBenchResult } from "./bench-summary";
import type { RemoteSessionMetrics } from "./remote-session";

function fmt(value: number | null, digits: number, suffix = ""): string {
  return value === null ? "n/a" : `${value.toFixed(digits)}${suffix}`;
}

export function BenchHostPanel(props: {
  benchMode: BenchModeInfo;
  hostName: string;
  metrics: RemoteSessionMetrics | null;
  live: boolean;
}) {
  const { benchMode, hostName, metrics, live } = props;
  const [collapsed, setCollapsed] = useState(false);
  const [source, setSource] = useState(benchMode.source);
  const [seconds, setSeconds] = useState(15);
  const [running, setRunning] = useState(false);
  const [remaining, setRemaining] = useState(0);
  const [error, setError] = useState("");
  const [copied, setCopied] = useState(false);
  const [result, setResult] = useState<MultiHostBenchResult | null>(null);

  const metricsRef = useRef<RemoteSessionMetrics | null>(metrics);
  metricsRef.current = metrics;
  const samplesRef = useRef<RemoteSessionMetrics[]>([]);
  const timerRef = useRef<number | null>(null);
  const runningRef = useRef(false);

  const stopRun = async () => {
    if (!runningRef.current) return;
    runningRef.current = false;
    if (timerRef.current !== null) {
      window.clearInterval(timerRef.current);
      timerRef.current = null;
    }
    setRunning(false);
    setRemaining(0);
    try {
      const response = await fetch("/v1/bench/stop", { method: "POST" });
      if (!response.ok) {
        throw new Error(`Host stop failed (${response.status})`);
      }
      const payload = (await response.json()) as {
        source?: string;
        host?: Record<string, unknown>;
      };
      setResult({
        schemaVersion: 1,
        mode: "multi-host",
        createdAt: new Date().toISOString(),
        hostName,
        source: payload.source ?? source,
        durationSeconds: seconds,
        client: summarizeClientSamples(samplesRef.current),
        host: payload.host ?? {},
      });
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  };

  const startRun = async () => {
    setError("");
    setResult(null);
    setCopied(false);
    try {
      const response = await fetch("/v1/bench/start", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ source, seconds }),
      });
      if (!response.ok) {
        throw new Error((await response.text()).trim() || `Start failed (${response.status})`);
      }
      samplesRef.current = [];
      runningRef.current = true;
      setRunning(true);
      const startedAt = Date.now();
      const durationMs = seconds * 1000;
      setRemaining(seconds);

      timerRef.current = window.setInterval(() => {
        const current = metricsRef.current;
        if (current) samplesRef.current.push(current);
        const elapsedMs = Date.now() - startedAt;
        const left = Math.max(0, Math.ceil((durationMs - elapsedMs) / 1000));
        setRemaining(left);
        if (elapsedMs >= durationMs) {
          void stopRun();
        }
      }, 500);
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    }
  };

  useEffect(() => {
    return () => {
      if (timerRef.current !== null) {
        window.clearInterval(timerRef.current);
      }
    };
  }, []);

  const copyJson = async () => {
    if (!result) return;
    try {
      await navigator.clipboard.writeText(JSON.stringify(result, null, 2));
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1800);
    } catch {
      setError("Clipboard blocked — use Download JSON instead.");
    }
  };

  const downloadJson = () => {
    if (!result) return;
    const blob = new Blob([`${JSON.stringify(result, null, 2)}\n`], {
      type: "application/json",
    });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = `nanoctl-bench-${result.source.replaceAll(/[^a-zA-Z0-9_-]+/g, "-")}.json`;
    a.click();
    URL.revokeObjectURL(url);
  };

  if (collapsed) {
    return (
      <button className="bench-pill" type="button" onClick={() => setCollapsed(false)}>
        {running ? `Bench · ${remaining}s` : "Bench Mode"}
      </button>
    );
  }

  const hostEncodeMs =
    typeof result?.host.avgEncodeMs === "number" ? result.host.avgEncodeMs : null;
  const hostSendKbps =
    typeof result?.host.sendKbpsAvg === "number" ? result.host.sendKbpsAvg : null;

  return (
    <div className="bench-panel" role="region" aria-label="Benchmark Mode">
      <div className="bench-header">
        <strong>Bench Mode</strong>
        <button type="button" onClick={() => setCollapsed(true)} aria-label="Minimize bench panel">
          —
        </button>
      </div>
      <div className="bench-controls">
        <select
          aria-label="Benchmark source"
          value={source}
          disabled={running}
          onChange={(e) => setSource(e.target.value)}
        >
          {benchMode.sources.map((item) => (
            <option key={item.id} value={item.id}>
              {item.label}
            </option>
          ))}
        </select>
        <select
          aria-label="Benchmark duration"
          value={seconds}
          disabled={running}
          onChange={(e) => setSeconds(Number(e.target.value))}
        >
          <option value={10}>10s</option>
          <option value={15}>15s</option>
          <option value={30}>30s</option>
        </select>
        {running ? (
          <button type="button" onClick={() => void stopRun()}>
            Stop ({remaining}s)
          </button>
        ) : (
          <button
            type="button"
            className="primary"
            disabled={!live}
            onClick={() => void startRun()}
          >
            Start Bench
          </button>
        )}
      </div>
      {error && <div className="bench-error">{error}</div>}
      {result && (
        <div className="bench-result">
          <div className="bench-grid">
            <span>FPS p50/p05</span>
            <strong>
              {fmt(result.client.fpsP50, 1)} / {fmt(result.client.fpsP05, 1)}
            </strong>
            <span>Wire (client/host)</span>
            <strong>
              {fmt(result.client.bitrateMbpsP50, 2, "M")} /{" "}
              {hostSendKbps !== null ? `${(hostSendKbps / 1000).toFixed(2)}M` : "n/a"}
            </strong>
            <span>RTT p50/p99</span>
            <strong>
              {fmt(result.client.rttMsP50, 1, "ms")} / {fmt(result.client.rttMsP99, 1, "ms")}
            </strong>
            <span>Decode / Encode</span>
            <strong>
              {fmt(result.client.decodeMsP50, 1, "ms")} / {fmt(hostEncodeMs, 1, "ms")}
            </strong>
            <span>Drops / Loss</span>
            <strong>
              {result.client.framesDroppedDelta}f / {fmt(result.client.lossPercentAvg, 2, "%")}
            </strong>
            <span>Codec / Route</span>
            <strong>
              {result.client.codec ?? "?"} · {result.client.route ?? "?"}
            </strong>
          </div>
          <div className="bench-actions">
            <button type="button" onClick={() => void copyJson()}>
              {copied ? "Copied!" : "Copy JSON"}
            </button>
            <button type="button" onClick={downloadJson}>
              Download JSON
            </button>
          </div>
        </div>
      )}
    </div>
  );
}
