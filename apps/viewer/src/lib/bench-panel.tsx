import { useEffect, useRef, useState } from "react";
import type { BenchModeInfo, BenchModeSource } from "@nanoctl/protocol";
import {
  buildBatchBundle,
  collectClientInfo,
  makeBenchSessionId,
  selectBatchSources,
  summarizeClientSamples,
  type BatchPreset,
  type HostSavedReportInfo,
  type MultiHostBenchResult,
  type TimedClientSample,
} from "./bench-summary";
import type { RemoteSessionMetrics } from "./remote-session";

function fmt(value: number | null | undefined, digits: number, suffix = ""): string {
  return typeof value !== "number" || !Number.isFinite(value)
    ? "n/a"
    : `${value.toFixed(digits)}${suffix}`;
}

function shortSourceLabel(sourceId: string): string {
  return sourceId.replace(/^(synthetic|clip):/, "");
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => {
    window.setTimeout(resolve, ms);
  });
}

export function BenchHostPanel(props: {
  benchMode: BenchModeInfo;
  hostName: string;
  metrics: RemoteSessionMetrics | null;
  live: boolean;
}) {
  const { benchMode, hostName, metrics, live } = props;
  const [sources, setSources] = useState<readonly BenchModeSource[]>(benchMode.sources);
  const [corpusPath, setCorpusPath] = useState(benchMode.corpusDir ?? "");
  const [loadingCorpus, setLoadingCorpus] = useState(false);
  const clipCount = sources.filter((s) => s.kind === "clip").length;
  const syntheticCount = sources.filter((s) => s.kind === "synthetic").length;

  const [collapsed, setCollapsed] = useState(false);
  const [preset, setPreset] = useState<BatchPreset>("single");
  const [source, setSource] = useState(benchMode.source);
  const [seconds, setSeconds] = useState(15);
  const [running, setRunning] = useState(false);
  const [statusText, setStatusText] = useState("");
  const [remaining, setRemaining] = useState(0);
  const [error, setError] = useState("");
  const [copied, setCopied] = useState(false);
  const [sessionId, setSessionId] = useState("");
  const [results, setResults] = useState<MultiHostBenchResult[]>([]);
  const [lastSaved, setLastSaved] = useState<HostSavedReportInfo | null>(null);

  const metricsRef = useRef<RemoteSessionMetrics | null>(metrics);
  metricsRef.current = metrics;
  const cancelledRef = useRef(false);
  const activeRunAbortRef = useRef<(() => void) | null>(null);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      cancelledRef.current = true;
      activeRunAbortRef.current?.();
    };
  }, []);

  const loadCorpusFolder = async () => {
    const trimmed = corpusPath.trim();
    if (!trimmed) {
      setError("Enter a host folder path (e.g. C:\\Users\\You\\Videos).");
      return;
    }
    setError("");
    setLoadingCorpus(true);
    try {
      const response = await fetch("/v1/bench/corpus", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ path: trimmed }),
      });
      if (!response.ok) {
        throw new Error((await response.text()).trim() || `Load failed (${response.status})`);
      }
      const payload = (await response.json()) as {
        corpusDir?: string;
        clipCount?: number;
        sources?: BenchModeSource[];
      };
      if (mountedRef.current && Array.isArray(payload.sources)) {
        setSources(payload.sources);
        if (payload.corpusDir) setCorpusPath(payload.corpusDir);
        const loadedClips = payload.clipCount ?? 0;
        if (loadedClips > 0) {
          setPreset("clips");
        } else {
          setError("No supported video clips found in that folder or its subfolders.");
        }
      }
    } catch (err) {
      if (mountedRef.current) {
        setError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      if (mountedRef.current) {
        setLoadingCorpus(false);
      }
    }
  };

  const runSingleSource = async (
    sourceId: string,
    durationSec: number,
    activeSessionId: string,
    batchIndex?: number,
    batchTotal?: number,
  ): Promise<MultiHostBenchResult | null> => {
    const progressPrefix =
      batchIndex !== undefined && batchTotal !== undefined && batchTotal > 1
        ? `Run ${batchIndex}/${batchTotal} · `
        : "";
    if (mountedRef.current) {
      setStatusText(`${progressPrefix}Loading ${shortSourceLabel(sourceId)}…`);
    }
    const startResponse = await fetch("/v1/bench/start", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ source: sourceId, seconds: durationSec }),
    });
    if (!startResponse.ok) {
      throw new Error(
        (await startResponse.text()).trim() || `Start failed (${startResponse.status})`,
      );
    }

    const samples: TimedClientSample[] = [];
    const baselineMetrics = metricsRef.current;
    const baseline = baselineMetrics
      ? {
          framesDropped: baselineMetrics.framesDropped,
          packetsLost: baselineMetrics.packetsLost,
        }
      : null;
    let lastRecordedMetrics: RemoteSessionMetrics | null = baselineMetrics;
    const startedAt = Date.now();
    const durationMs = durationSec * 1000;

    if (mountedRef.current) {
      setRemaining(durationSec);
      setStatusText(`${progressPrefix}${shortSourceLabel(sourceId)} · ${durationSec}s`);
    }

    await new Promise<void>((resolve) => {
      let finished = false;
      let timerId: number | null = null;
      const done = () => {
        if (finished) return;
        finished = true;
        if (timerId !== null) {
          window.clearInterval(timerId);
          timerId = null;
        }
        activeRunAbortRef.current = null;
        resolve();
      };
      activeRunAbortRef.current = done;
      timerId = window.setInterval(() => {
        const elapsedMs = Date.now() - startedAt;
        const current = metricsRef.current;
        // Record only fresh metrics snapshots so faster panel polling never
        // duplicates unchanged browser stats windows.
        if (current && current !== lastRecordedMetrics) {
          lastRecordedMetrics = current;
          samples.push({
            ...current,
            tSec: Math.round(elapsedMs / 100) / 10,
          });
        }
        const left = Math.max(0, Math.ceil((durationMs - elapsedMs) / 1000));
        if (mountedRef.current) {
          setRemaining(left);
          setStatusText(`${progressPrefix}${shortSourceLabel(sourceId)} · ${left}s`);
        }
        if (elapsedMs >= durationMs || cancelledRef.current) {
          done();
        }
      }, 250);
    });

    const stopResponse = await fetch("/v1/bench/stop", { method: "POST" });
    if (!stopResponse.ok) {
      throw new Error(`Host stop failed (${stopResponse.status})`);
    }
    const payload = (await stopResponse.json()) as {
      source?: string;
      host?: Record<string, unknown>;
    };

    const clientInfo = collectClientInfo();
    const runResult: MultiHostBenchResult = {
      schemaVersion: 2,
      mode: "multi-host",
      sessionId: activeSessionId,
      ...(batchIndex !== undefined ? { batchIndex } : {}),
      ...(batchTotal !== undefined ? { batchTotal } : {}),
      createdAt: new Date().toISOString(),
      hostName,
      source: payload.source ?? sourceId,
      durationSeconds: durationSec,
      clientInfo,
      client: summarizeClientSamples(samples, baseline),
      clientSamples: samples,
      host: payload.host ?? {},
    };

    try {
      const reportResponse = await fetch("/v1/bench/report", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(runResult),
      });
      if (reportResponse.ok) {
        const saved = (await reportResponse.json()) as HostSavedReportInfo;
        runResult.savedOnHost = saved;
        if (mountedRef.current) {
          setLastSaved(saved);
        }
      } else if (mountedRef.current) {
        const body = (await reportResponse.text()).trim();
        setError(body || `Host report save failed (${reportResponse.status})`);
      }
    } catch (err) {
      if (mountedRef.current) {
        setError(
          `Saved locally only (host upload failed: ${err instanceof Error ? err.message : String(err)})`,
        );
      }
    }

    return runResult;
  };

  const stopRun = () => {
    cancelledRef.current = true;
    activeRunAbortRef.current?.();
  };

  const startRun = async () => {
    const queue = selectBatchSources(sources, preset, source);
    if (queue.length === 0) {
      setError("No clips loaded. Paste a host folder path below or pass --corpus <folder>.");
      return;
    }
    const newSessionId = makeBenchSessionId();
    cancelledRef.current = false;
    setError("");
    setCopied(false);
    setResults([]);
    setLastSaved(null);
    setSessionId(newSessionId);
    setRunning(true);

    try {
      for (let idx = 0; idx < queue.length; idx++) {
        if (cancelledRef.current || !mountedRef.current) break;
        const item = queue[idx];
        if (!item) continue;
        const runResult = await runSingleSource(
          item.id,
          seconds,
          newSessionId,
          queue.length > 1 ? idx + 1 : undefined,
          queue.length > 1 ? queue.length : undefined,
        );
        if (runResult && mountedRef.current) {
          setResults((prev) => [...prev, runResult]);
        }
        if (idx + 1 < queue.length && !cancelledRef.current && mountedRef.current) {
          const nextItem = queue[idx + 1];
          setStatusText(
            `Run ${idx + 1}/${queue.length} saved · Next: ${shortSourceLabel(nextItem?.id ?? "")}…`,
          );
          await sleep(1500);
        }
      }
    } catch (err) {
      if (mountedRef.current) {
        setError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      if (mountedRef.current) {
        setRunning(false);
        setRemaining(0);
        setStatusText("");
      }
    }
  };

  const exportPayload = () => {
    if (results.length === 0) return null;
    if (results.length === 1) return results[0];
    return buildBatchBundle(sessionId || makeBenchSessionId(), hostName, results);
  };

  const copyJson = async () => {
    const payload = exportPayload();
    if (!payload) return;
    try {
      await navigator.clipboard.writeText(JSON.stringify(payload, null, 2));
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1800);
    } catch {
      setError("Clipboard blocked — use Download JSON instead.");
    }
  };

  const downloadJson = () => {
    const payload = exportPayload();
    if (!payload) return;
    const blob = new Blob([`${JSON.stringify(payload, null, 2)}\n`], {
      type: "application/json",
    });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    const filename =
      results.length === 1 && results[0]
        ? `nanoctl-bench-${results[0].source.replaceAll(/[^a-zA-Z0-9_-]+/g, "-")}.json`
        : `nanoctl-${sessionId || "bench-batch"}.json`;
    a.download = filename;
    a.click();
    URL.revokeObjectURL(url);
  };

  if (collapsed) {
    return (
      <button className="bench-pill" type="button" onClick={() => setCollapsed(false)}>
        {running ? `Bench · ${statusText || `${remaining}s`}` : "Bench Mode"}
      </button>
    );
  }

  const latest = results.at(-1) ?? null;
  const hostEncodeMs =
    typeof latest?.host.avgEncodeMs === "number" ? latest.host.avgEncodeMs : null;
  const hostSendKbps =
    typeof latest?.host.sendKbpsAvg === "number" ? latest.host.sendKbpsAvg : null;
  const hostCpu =
    typeof latest?.host.processCpuPercent === "number" ? latest.host.processCpuPercent : null;
  const hostRss = typeof latest?.host.peakRssMb === "number" ? latest.host.peakRssMb : null;
  const selectedQueueCount = selectBatchSources(sources, preset, source).length;

  return (
    <div
      className={`bench-panel${results.length > 1 ? " bench-panel-wide" : ""}`}
      role="region"
      aria-label="Benchmark Mode"
    >
      <div className="bench-header">
        <strong>Bench Mode</strong>
        <button type="button" onClick={() => setCollapsed(true)} aria-label="Minimize bench panel">
          —
        </button>
      </div>
      <div className="bench-corpus-row">
        <input
          type="text"
          aria-label="Host clips folder path"
          placeholder="Host clips folder (e.g. C:\Users\You\Videos)"
          value={corpusPath}
          disabled={running || loadingCorpus}
          onChange={(e) => setCorpusPath(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") void loadCorpusFolder();
          }}
        />
        <button
          type="button"
          disabled={running || loadingCorpus || !corpusPath.trim()}
          onClick={() => void loadCorpusFolder()}
        >
          {loadingCorpus ? "…" : "Load"}
        </button>
      </div>
      <div className="bench-controls">
        <select
          aria-label="Benchmark run mode"
          value={preset}
          disabled={running}
          onChange={(e) => setPreset(e.target.value as BatchPreset)}
        >
          <option value="single">Single source</option>
          <option value="clips" disabled={clipCount === 0}>
            All Clips ({clipCount})
          </option>
          <option value="synthetics">All Synthetics ({syntheticCount})</option>
          <option value="all">Everything ({sources.length})</option>
        </select>
        {preset === "single" && (
          <select
            aria-label="Benchmark source"
            value={source}
            disabled={running}
            onChange={(e) => setSource(e.target.value)}
          >
            {sources.map((item) => (
              <option key={item.id} value={item.id}>
                {item.label}
              </option>
            ))}
          </select>
        )}
        <select
          aria-label="Benchmark duration"
          value={seconds}
          disabled={running}
          onChange={(e) => setSeconds(Number(e.target.value))}
        >
          <option value={10}>10s</option>
          <option value={15}>15s</option>
          <option value={30}>30s</option>
          <option value={60}>60s</option>
        </select>
        {running ? (
          <button type="button" onClick={stopRun}>
            Stop ({remaining}s)
          </button>
        ) : (
          <button
            type="button"
            className="primary"
            disabled={!live || selectedQueueCount === 0}
            onClick={() => void startRun()}
          >
            {preset === "single" ? "Start Bench" : `Run Batch (${selectedQueueCount})`}
          </button>
        )}
      </div>
      {running && statusText && <div className="bench-status">{statusText}</div>}
      {!running && !lastSaved && benchMode.outDir && (
        <div className="bench-hint">Host auto-save: {benchMode.outDir}</div>
      )}
      {lastSaved && (
        <div className="bench-saved" title={lastSaved.markdownPath}>
          Saved on host ({lastSaved.runCount}): {lastSaved.markdownPath}
        </div>
      )}
      {error && <div className="bench-error">{error}</div>}
      {latest && (
        <div className="bench-result">
          <div className="bench-grid">
            <span>Latest</span>
            <strong>{shortSourceLabel(latest.source)}</strong>
            <span>FPS p50/p05</span>
            <strong>
              {fmt(latest.client.fpsP50, 1)} / {fmt(latest.client.fpsP05, 1)}
            </strong>
            <span>Wire (client/host)</span>
            <strong>
              {fmt(latest.client.bitrateMbpsP50, 2, "M")} /{" "}
              {hostSendKbps !== null ? `${(hostSendKbps / 1000).toFixed(2)}M` : "n/a"}
            </strong>
            <span>RTT p50/p99</span>
            <strong>
              {fmt(latest.client.rttMsP50, 1, "ms")} / {fmt(latest.client.rttMsP99, 1, "ms")}
            </strong>
            <span>Decode / Encode</span>
            <strong>
              {fmt(latest.client.decodeMsP50, 1, "ms")} / {fmt(hostEncodeMs, 1, "ms")}
            </strong>
            <span>Drops / Loss</span>
            <strong>
              {latest.client.framesDroppedDelta}f / {fmt(latest.client.lossPercentAvg, 2, "%")}
            </strong>
            <span>Codec / Route</span>
            <strong>
              {latest.client.codec ?? "?"} · {latest.client.route ?? "?"}
            </strong>
            {(hostCpu !== null || hostRss !== null) && (
              <>
                <span>Host CPU / RSS</span>
                <strong>
                  {fmt(hostCpu, 1, "%")} · {fmt(hostRss, 0, "MB")}
                </strong>
              </>
            )}
          </div>
          {results.length > 1 && (
            <div className="bench-table-wrap">
              <table className="bench-table">
                <thead>
                  <tr>
                    <th>Source</th>
                    <th>FPS</th>
                    <th>Mbps</th>
                    <th>RTT</th>
                    <th>Loss</th>
                  </tr>
                </thead>
                <tbody>
                  {results.map((run, idx) => (
                    <tr key={`${run.source}-${idx}`}>
                      <td title={run.source}>{shortSourceLabel(run.source)}</td>
                      <td>
                        {fmt(run.client.fpsP50, 0)}/{fmt(run.client.fpsP05, 0)}
                      </td>
                      <td>{fmt(run.client.bitrateMbpsP50, 2)}</td>
                      <td>{fmt(run.client.rttMsP50, 0, "ms")}</td>
                      <td>{fmt(run.client.lossPercentAvg, 2, "%")}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
          <div className="bench-actions">
            <button type="button" onClick={() => void copyJson()}>
              {copied ? "Copied!" : results.length > 1 ? "Copy Bundle JSON" : "Copy JSON"}
            </button>
            <button type="button" onClick={downloadJson}>
              {results.length > 1 ? `Download Bundle (${results.length})` : "Download JSON"}
            </button>
          </div>
        </div>
      )}
    </div>
  );
}
