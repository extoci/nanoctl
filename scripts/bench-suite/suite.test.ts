import { describe, expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { compareSuiteRuns, formatComparisonMarkdown } from "./compare.ts";
import { buildFfmpegY4mArgs, initLocalCorpusManifest, loadLocalCorpus } from "./corpus.ts";
import {
  NETWORK_PROFILES,
  parseNetworkProfiles,
  profileToEnv,
  type ReplayBenchReport,
  type SuiteRunReport,
} from "./profiles.ts";
import {
  buildWizardCommandArgs,
  loadWizardState,
  pickNumberedOption,
  saveWizardState,
} from "./wizard.ts";

function fakeReport(overrides: {
  e2eP50?: number;
  e2eP99?: number;
  ssimP05?: number;
  psnrP05?: number;
  wireMbps?: number;
  fps?: number;
  stalls?: number;
  cpu?: number;
}): ReplayBenchReport {
  return {
    schema_version: 1,
    source: "synthetic:scroll-grid",
    dimensions: { width: 1280, height: 720 },
    target_fps: 60,
    seconds: 10,
    warmup_seconds: 2,
    config: {
      bitrate_kbps: 12000,
      codec: "h264",
      transport: "dc",
      latency_mode: "responsiveness",
      encoder_preference: "software",
      impairment: { loss_ppm: 0, reorder_ppm: 0, jitter_ms: 0, bandwidth_kbps: 0 },
    },
    delivery: {
      frames_pushed: 600,
      frames_delivered: Math.round((overrides.fps ?? 60) * 10),
      delivered_fps: overrides.fps ?? 60,
      drop_rate: 0,
      keyframes_received: 1,
      reordered_frames: 0,
      late_frames: 0,
      gaps: 0,
      kf_requests: 0,
      stalls_gt_50ms: overrides.stalls ?? 0,
      stalls_gt_100ms: 0,
      inter_frame_ms: {
        count: 599,
        mean: 16.6,
        min: 15,
        p05: 16,
        p50: 16.6,
        p95: 18,
        p99: 20,
        max: 25,
      },
      recovery_ms: {
        count: 0,
        mean: null,
        min: null,
        p05: null,
        p50: null,
        p95: null,
        p99: null,
        max: null,
      },
    },
    latency: {
      e2e_ms: {
        count: 600,
        mean: overrides.e2eP50 ?? 12,
        min: 8,
        p05: 9,
        p50: overrides.e2eP50 ?? 12,
        p95: 18,
        p99: overrides.e2eP99 ?? 20,
        max: 24,
      },
      wire_transit_ms: { count: 60, mean: 2, min: 1, p05: 1, p50: 2, p95: 4, p99: 5, max: 6 },
      avg_encode_ms: 4.2,
      avg_color_convert_ms: 0.4,
    },
    bitrate: {
      wire_bytes: Math.round(((overrides.wireMbps ?? 2.0) * 1_000_000 * 10) / 8),
      wire_kbps_avg: (overrides.wireMbps ?? 2.0) * 1000,
      wire_mbps_avg: overrides.wireMbps ?? 2.0,
      wire_kbps_per_second: [2000],
      target_kbps_per_second: [12000],
      target_fps_per_second: [60],
    },
    quality: {
      enabled: true,
      decoded_frames: 600,
      decode_errors: 0,
      tag_matches: 600,
      matched_ref_frames: 48,
      au_buffer_overflow: false,
      psnr_db: {
        count: 48,
        mean: 45,
        min: 43,
        p05: overrides.psnrP05 ?? 44,
        p50: 45.5,
        p95: 47,
        p99: 48,
        max: 49,
      },
      ssim: {
        count: 48,
        mean: 0.99,
        min: 0.98,
        p05: overrides.ssimP05 ?? 0.985,
        p50: 0.992,
        p95: 0.996,
        p99: 0.998,
        max: 0.999,
      },
    },
    resources: {
      process_cpu_percent: overrides.cpu ?? 45,
      peak_rss_mb: 120,
    },
    pipeline: {},
  };
}

function fakeSuite(label: string, report: ReplayBenchReport): SuiteRunReport {
  return {
    schemaVersion: 1,
    label,
    createdAt: "2026-11-28T00:00:00.000Z",
    gitCommit: "abc1234",
    host: { platform: "linux", arch: "x64", cpus: 8 },
    binary: "/bin/nanoctl",
    results: [
      {
        caseId: "synthetic:scroll-grid",
        bucket: "synthetic",
        sourceKind: "synthetic",
        profile: "wifi",
        report,
      },
    ],
  };
}

describe("bench-suite profiles", () => {
  test("parses valid profiles and maps impairment env vars", () => {
    expect(parseNetworkProfiles("lan, wifi, burst-loss")).toEqual(["lan", "wifi", "burst-loss"]);
    expect(() => parseNetworkProfiles("unknown")).toThrow();
    expect(profileToEnv(NETWORK_PROFILES.constrained)).toEqual({
      NANOCTL_TEST_VIDEO_LOSS_PPM: "20000",
      NANOCTL_TEST_VIDEO_REORDER_PPM: "20000",
      NANOCTL_TEST_VIDEO_JITTER_MS: "40",
      NANOCTL_TEST_VIDEO_BANDWIDTH_KBPS: "6000",
    });
  });
});

describe("bench-suite local corpus", () => {
  test("discovers clips, writes manifest, and builds zero-disk ffmpeg pipe args", () => {
    const dir = mkdtempSync(join(tmpdir(), "nanoctl-corpus-test-"));
    try {
      writeFileSync(join(dir, "3dmark-scene.mp4"), "fake");
      writeFileSync(join(dir, "ide-code-scroll.mkv"), "fake");
      writeFileSync(join(dir, "raw-clip.y4m"), "fake");
      writeFileSync(join(dir, "notes.txt"), "ignore");

      const discovered = loadLocalCorpus(dir);
      expect(discovered.map((c) => [c.id, c.bucket, c.isRawY4m])).toEqual([
        ["3dmark-scene", "3d", false],
        ["ide-code-scroll", "text", false],
        ["raw-clip", "mixed", true],
      ]);

      const manifestPath = initLocalCorpusManifest(dir);
      expect(manifestPath).toBe(join(dir, "corpus.json"));
      const fromManifest = loadLocalCorpus(dir);
      expect(fromManifest).toHaveLength(3);

      const ffArgs = buildFfmpegY4mArgs(fromManifest[0]!, 12);
      expect(ffArgs).toContain("yuv4mpegpipe");
      expect(ffArgs.at(-1)).toBe("-");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

describe("bench-suite A/B comparator", () => {
  test("passes wins and flags latency/quality/stall regressions", () => {
    const base = fakeSuite("base", fakeReport({ e2eP99: 20, ssimP05: 0.985, wireMbps: 4.0 }));
    const better = fakeSuite("cand", fakeReport({ e2eP99: 14, ssimP05: 0.986, wireMbps: 2.8 }));
    const winDiff = compareSuiteRuns([base], [better]);
    expect(winDiff.passed).toBe(true);
    expect(winDiff.cells[0]?.wins).toContain("p99 -6.0ms");
    expect(winDiff.cells[0]?.wins).toContain("wire -30%");

    const worse = fakeSuite(
      "bad",
      fakeReport({ e2eP99: 35, ssimP05: 0.95, psnrP05: 40, stalls: 5 }),
    );
    const badDiff = compareSuiteRuns([base], [worse]);
    expect(badDiff.passed).toBe(false);
    expect(badDiff.cells[0]?.regressions.length).toBeGreaterThanOrEqual(3);

    const md = formatComparisonMarkdown(badDiff);
    expect(md).toContain("REGRESSION");
    expect(md).toContain("synthetic:scroll-grid");
  });
});

describe("bench-suite wizard helpers", () => {
  test("picks numbered options, builds CLI args, and persists state", () => {
    expect(pickNumberedOption("", ["a", "b", "c"], 1)).toBe("b");
    expect(pickNumberedOption("3", ["a", "b", "c"], 0)).toBe("c");
    expect(pickNumberedOption("9", ["a", "b", "c"], 0)).toBeNull();

    expect(
      buildWizardCommandArgs({
        action: "ab",
        baseBin: "/bin/a",
        candBin: "/bin/b",
        suite: "quick",
        encoder: "hardware",
        corpusDir: "/clips",
        repeats: 2,
        candEnv: "NANOCTL_X264_CRF=18",
      }),
    ).toEqual([
      "ab",
      "/bin/a",
      "/bin/b",
      "--repeats",
      "2",
      "--suite",
      "quick",
      "--encoder",
      "hardware",
      "--corpus",
      "/clips",
      "--cand-env",
      "NANOCTL_X264_CRF=18",
    ]);

    const dir = mkdtempSync(join(tmpdir(), "nanoctl-wizard-test-"));
    try {
      const statePath = join(dir, "state.json");
      saveWizardState({ lastCorpusDir: "/my-clips", lastSuite: "full" }, statePath);
      expect(loadWizardState(statePath)).toEqual({
        lastCorpusDir: "/my-clips",
        lastSuite: "full",
      });
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
