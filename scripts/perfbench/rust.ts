import { readFile } from "node:fs/promises";
import { join } from "node:path";
import type { StageEvidence } from "./schema";
import { ProcessTreeSampler, runCommand, type ResourceSample } from "./process";

type RustRun = {
  stages: StageEvidence[];
  rawOutput: string;
  commands: string[];
  cleanup: string[];
  resources?: ResourceSample;
};

function aggregateStats(count: number, mean: number, p50: number, p95: number, p99: number) {
  return { count, mean, p50, p95, p99, ci95Mean: null };
}

function aggregateStage(options: {
  id: string;
  stage: StageEvidence["stage"];
  workload: string;
  pathType?: StageEvidence["pathType"];
  evidenceClass?: StageEvidence["evidenceClass"];
  boundary: string;
  unit?: StageEvidence["unit"];
  count: number;
  mean: number;
  p50: number;
  p95: number;
  p99: number;
  throughput?: StageEvidence["throughput"];
  quality?: StageEvidence["quality"];
  drops?: number;
  attempted?: number;
}): StageEvidence {
  return {
    id: options.id,
    stage: options.stage,
    status: "measured",
    pathType: options.pathType ?? "component",
    evidenceClass: options.evidenceClass ?? "production-component",
    workload: options.workload,
    measurementBoundary: options.boundary,
    unit: options.unit ?? "ms",
    samples: [],
    aggregateOnly: true,
    stats: aggregateStats(options.count, options.mean, options.p50, options.p95, options.p99),
    throughput: options.throughput,
    quality: options.quality,
    attempted: options.attempted ?? options.count,
    failures: 0,
    drops: options.drops ?? 0,
  };
}

function failureStage(
  id: string,
  suite: string,
  error: string,
  stage: StageEvidence["stage"] = "transport",
): StageEvidence {
  return {
    id,
    stage,
    status: "failed",
    pathType: "component",
    evidenceClass: "production-component",
    workload: suite,
    measurementBoundary: "cargo benchmark execution; no successful timing samples are inferred",
    unit: "ms",
    samples: [],
    attempted: 0,
    failures: 1,
    drops: 0,
    error,
  };
}

function parseHotPath(output: string): StageEvidence[] {
  const stages: StageEvidence[] = [];
  const frameRe =
    /\[perf\] (\S+) (keyframes|deltas): frames=(\d+) mean=([\d.]+)ms p50=([\d.]+)ms p95=([\d.]+)ms p99=([\d.]+)ms throughput=([\d.]+)Gbps alloc\/frame=([\d.]+) bytes\/frame=(\d+)/g;
  for (const match of output.matchAll(frameRe)) {
    const [, workload, kind, count, mean, p50, p95, p99, throughput, allocations, bytes] = match;
    stages.push(
      aggregateStage({
        id: `rust-udp-packetize-${workload}-${kind}`,
        stage: "transport",
        workload: `udp-${workload}-${kind}`,
        boundary:
          "production UDP packet encode plus incremental FEC encode for compressed gaming-shaped access units; socket transmit/receive excluded",
        count: Number(count),
        mean: Number(mean),
        p50: Number(p50),
        p95: Number(p95),
        p99: Number(p99),
        throughput: { value: Number(throughput), unit: "gbps" },
        quality: {
          allocationsPerFrame: Number(allocations),
          bytesPerFrame: Number(bytes),
          frameKind: kind,
        },
      }),
    );
  }
  const repairRe =
    /\[perf\] (\S+) repair-cache: remember mean=([\d.]+)ms p50=([\d.]+)ms p95=([\d.]+)ms p99=([\d.]+)ms alloc\/frame=([\d.]+); nack_lookup_p95=([\d.]+)us lookup_alloc=([\d.]+) cache_bytes=(\d+)/g;
  for (const match of output.matchAll(repairRe)) {
    const [, workload, mean, p50, p95, p99, allocations, lookupUs, lookupAllocations, cacheBytes] =
      match;
    stages.push(
      aggregateStage({
        id: `rust-udp-repair-cache-${workload}`,
        stage: "reassembly",
        workload: `udp-${workload}-repair-cache`,
        boundary:
          "production bounded retransmit-cache insertion for compressed video fragments; NACK lookup aggregate is reported separately in quality metadata",
        count: 180,
        mean: Number(mean),
        p50: Number(p50),
        p95: Number(p95),
        p99: Number(p99),
        quality: {
          allocationsPerFrame: Number(allocations),
          nackLookupP95Us: Number(lookupUs),
          nackLookupAllocations: Number(lookupAllocations),
          cacheBytes: Number(cacheBytes),
        },
      }),
    );
  }
  return stages;
}

async function cargoTest(options: {
  worktree: string;
  manifest: string;
  filter: string;
  ignored: boolean;
  features?: string;
  timeoutMs: number;
  targetDir: string;
}) {
  const args = [
    "test",
    "--release",
    "--manifest-path",
    options.manifest,
    ...(options.features ? ["--features", options.features] : []),
    options.filter,
    "--",
    ...(options.ignored ? ["--ignored"] : []),
    "--nocapture",
    "--test-threads=1",
  ];
  const sampler: { current: ProcessTreeSampler | null } = { current: null };
  const result = await runCommand("cargo", args, {
    cwd: options.worktree,
    timeoutMs: options.timeoutMs,
    maxOutputBytes: 4_000_000,
    env: {
      CARGO_TARGET_DIR: options.targetDir,
      CARGO_TERM_COLOR: "never",
    },
    onSpawn: (pid) => {
      sampler.current = new ProcessTreeSampler(pid);
      sampler.current.start();
    },
  });
  const resources = sampler.current?.stop();
  return { ...result, resources };
}

export async function runRustTransportSuite(options: {
  worktree: string;
  timeoutMs: number;
  targetDir: string;
}): Promise<RustRun> {
  const command = `cargo test --release --features udp benchmark_udp_transport_hot_paths_realistic_workloads`;
  const result = await cargoTest({
    worktree: options.worktree,
    manifest: "crates/nanoctl-agent/Cargo.toml",
    filter: "benchmark_udp_transport_hot_paths_realistic_workloads",
    ignored: false,
    features: "udp",
    timeoutMs: options.timeoutMs,
    targetDir: options.targetDir,
  });
  const rawOutput = `${result.stdout}\n${result.stderr}`;
  if (result.timedOut) {
    return {
      stages: [
        failureStage("rust-udp-transport-timeout", "rust-transport", "cargo benchmark timed out"),
      ],
      rawOutput,
      commands: [command],
      cleanup: ["killed bounded cargo test process tree"],
      resources: result.resources,
    };
  }
  if (result.code !== 0) {
    return {
      stages: [
        failureStage(
          "rust-udp-transport-failed",
          "rust-transport",
          `cargo benchmark exited with ${result.code ?? result.signal}`,
        ),
      ],
      rawOutput,
      commands: [command],
      cleanup: [],
      resources: result.resources,
    };
  }
  const stages = parseHotPath(rawOutput);
  if (stages.length === 0) {
    stages.push(
      failureStage(
        "rust-udp-transport-unparsed",
        "rust-transport",
        "cargo benchmark passed but emitted no recognized performance records",
      ),
    );
  }
  return { stages, rawOutput, commands: [command], cleanup: [], resources: result.resources };
}

function object(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function numberField(record: Record<string, unknown>, field: string): number | null {
  const value = record[field];
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

function statsRecord(record: Record<string, unknown>, field: string) {
  const stats = record[field];
  if (!object(stats)) return null;
  const mean = numberField(stats, "mean");
  const p50 = numberField(stats, "p50");
  const p95 = numberField(stats, "p95");
  const p99 = numberField(stats, "p99");
  if (mean === null || p50 === null || p95 === null || p99 === null) return null;
  return { mean, p50, p95, p99 };
}

export async function runDesktopVideoSuite(options: {
  worktree: string;
  timeoutMs: number;
  targetDir: string;
}): Promise<RustRun> {
  const command = "cargo test --release hot_path_benchmark_suite -- --ignored";
  const result = await cargoTest({
    worktree: join(options.worktree, "apps/desktop"),
    manifest: "Cargo.toml",
    filter: "hot_path_benchmark_suite",
    ignored: true,
    timeoutMs: options.timeoutMs,
    targetDir: options.targetDir,
  });
  const rawOutput = `${result.stdout}\n${result.stderr}`;
  if (result.timedOut || result.code !== 0) {
    return {
      stages: [
        failureStage(
          "desktop-video-hot-path-failed",
          "desktop-video",
          result.timedOut
            ? "desktop video benchmark timed out"
            : rawOutput.includes("fixture encoding failed")
              ? `desktop video fixture/decoder setup failed: ${rawOutput.match(/fixture encoding failed: ([^\n]+)/)?.[1]?.slice(0, 240) ?? `exit ${result.code ?? result.signal}`}`
              : `desktop video benchmark exited with ${result.code ?? result.signal}`,
          rawOutput.includes("fixture encoding failed") || rawOutput.includes("decode")
            ? "decoding"
            : "transport",
        ),
      ],
      rawOutput,
      commands: [command],
      cleanup: result.timedOut ? ["killed bounded cargo test process tree"] : [],
      resources: result.resources,
    };
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(
      await readFile(
        join(options.worktree, "apps/desktop/target/desktop-video-hot-path-benchmark.json"),
        "utf8",
      ),
    );
  } catch (error) {
    return {
      stages: [
        failureStage(
          "desktop-video-hot-path-missing-json",
          "desktop-video",
          `benchmark JSON missing or invalid: ${error instanceof Error ? error.message : String(error)}`,
        ),
      ],
      rawOutput,
      commands: [command],
      cleanup: [],
      resources: result.resources,
    };
  }
  return {
    stages: parseDesktopVideoReport(parsed),
    rawOutput,
    commands: [command],
    cleanup: [],
    resources: result.resources,
  };
}

export function parseDesktopVideoReport(parsed: unknown): StageEvidence[] {
  const stages: StageEvidence[] = [];
  if (object(parsed) && Array.isArray(parsed.scenarios)) {
    for (const unknownScenario of parsed.scenarios) {
      if (!object(unknownScenario)) continue;
      const profile = String(unknownScenario.profile ?? "unknown");
      if (typeof unknownScenario.loss_rate === "number") {
        const stats = statsRecord(unknownScenario, "latency_ms");
        if (stats) {
          const completed = numberField(unknownScenario, "completed_frames") ?? 0;
          const measuredFrames = numberField(unknownScenario, "measured_frames") ?? completed;
          const loss = Number(unknownScenario.loss_rate);
          stages.push(
            aggregateStage({
              id: `desktop-reassembly-${profile}-loss${loss}`,
              stage: "reassembly",
              workload: `desktop-${profile}-loss${loss}`,
              evidenceClass: "simulated-component",
              boundary:
                "production desktop UDP fragment receive/FEC/reassembly actions through complete access-unit handoff in a deterministic shared-link loss simulation; decode excluded",
              count: completed,
              ...stats,
              attempted: measuredFrames,
              drops: Math.max(0, measuredFrames - completed),
              throughput: {
                value: numberField(unknownScenario, "media_goodput_mbps") ?? 0,
                unit: "mbps",
              },
              quality: {
                completionPercent: numberField(unknownScenario, "completion_percent"),
                offeredVideoBitrateMbps: numberField(unknownScenario, "offered_video_bitrate_mbps"),
                repairRequests: numberField(unknownScenario, "repair_requests"),
                keyframeRequests: numberField(unknownScenario, "keyframe_requests"),
                allocationsPerCompletedFrame: numberField(
                  unknownScenario,
                  "allocations_per_completed_frame",
                ),
                allocatedBytesPerCompletedFrame: numberField(
                  unknownScenario,
                  "allocated_bytes_per_completed_frame",
                ),
              },
            }),
          );
        }
      } else if (unknownScenario.decode_benchmark === "videotoolbox-real-h264-testsrc2") {
        const stats = statsRecord(unknownScenario, "decode_plus_handoff_latency_ms");
        if (stats) {
          stages.push(
            aggregateStage({
              id: `desktop-h264-decode-${profile}`,
              stage: "decoding",
              workload: `desktop-${profile}-h264-testsrc2`,
              evidenceClass: "production-component",
              boundary:
                "production desktop H.264 Annex-B parse, VideoToolbox submission, decode callback and frame handoff for generated FFmpeg testsrc2 motion pattern at 1080p/4K; presentation excluded",
              count: numberField(unknownScenario, "measured_frames") ?? 0,
              ...stats,
              quality: {
                frames: numberField(unknownScenario, "frames"),
                rustAllocationsPerFrame: numberField(unknownScenario, "rust_allocations_per_frame"),
                rustAllocatedBytesPerFrame: numberField(
                  unknownScenario,
                  "rust_allocated_bytes_per_frame",
                ),
              },
            }),
          );
        }
      } else if (
        unknownScenario.decode_benchmark === "videotoolbox-av1-scrolling-editor-low-delay"
      ) {
        const stats = statsRecord(unknownScenario, "decode_plus_handoff_latency_ms");
        if (stats) {
          stages.push(
            aggregateStage({
              id: `desktop-av1-decode-${profile}`,
              stage: "decoding",
              workload: `desktop-${profile}-av1-scrolling-editor`,
              evidenceClass: "production-component",
              boundary:
                "production desktop AV1 temporal-unit scan, VideoToolbox submission, decode callback and frame handoff for scrolling-editor video; presentation excluded",
              count: numberField(unknownScenario, "measured_frames") ?? 0,
              ...stats,
              quality: {
                frames: numberField(unknownScenario, "frames"),
                rustAllocationsPerFrame: numberField(unknownScenario, "rust_allocations_per_frame"),
                output: object(unknownScenario.output)
                  ? JSON.stringify(unknownScenario.output)
                  : null,
              },
            }),
          );
        }
      } else if (
        unknownScenario.decode_benchmark === "skipped" ||
        unknownScenario.decode_benchmark === "failed"
      ) {
        stages.push({
          id: `desktop-decode-${profile}-${String(unknownScenario.decode_benchmark)}`,
          stage: "decoding",
          status: unknownScenario.decode_benchmark === "skipped" ? "unsupported" : "failed",
          pathType: "component",
          evidenceClass: "production-component",
          workload: `desktop-${profile}`,
          measurementBoundary:
            "production desktop decoder benchmark setup; no successful timing samples are inferred",
          unit: "ms",
          samples: [],
          attempted: 0,
          failures: unknownScenario.decode_benchmark === "failed" ? 1 : 0,
          drops: 0,
          unsupportedReason:
            unknownScenario.decode_benchmark === "skipped"
              ? String(unknownScenario.reason ?? "decoder fixture or hardware unsupported")
              : undefined,
          error:
            unknownScenario.decode_benchmark === "failed"
              ? String(unknownScenario.error ?? "decoder benchmark failed")
              : undefined,
        });
      }
    }
  }
  if (stages.length === 0) {
    stages.push(
      failureStage(
        "desktop-video-hot-path-unparsed",
        "desktop-video",
        "desktop benchmark emitted no recognized scenarios",
      ),
    );
  }
  return stages;
}
