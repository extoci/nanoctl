#!/usr/bin/env bun
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { cpus } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { compareSuiteRuns, formatComparisonMarkdown } from "./compare.ts";
import {
  buildFfmpegY4mArgs,
  initLocalCorpusManifest,
  loadLocalCorpus,
  type ResolvedClip,
} from "./corpus.ts";
import {
  NETWORK_PROFILES,
  parseNetworkProfiles,
  profileToEnv,
  SUITE_PRESETS,
  SYNTHETIC_SCENES,
  type NetworkProfileName,
  type ReplayBenchReport,
  type SuiteCaseResult,
  type SuitePresetName,
  type SuiteRunReport,
  type SyntheticSceneName,
} from "./profiles.ts";
import { runBenchmarkWizard } from "./wizard.ts";

interface RunConfig {
  binary: string;
  label: string;
  suite: SuitePresetName;
  profiles: NetworkProfileName[];
  scenes: SyntheticSceneName[];
  includeSynthetic: boolean;
  corpusDir?: string;
  seconds: number;
  warmupSeconds: number;
  width: number;
  height: number;
  fps: number;
  encoder: string;
  codec: string;
  latencyMode: string;
  transport: string;
  noQuality: boolean;
  extraEnv: Record<string, string>;
}

function repoRoot(): string {
  return resolve(fileURLToPath(new URL("../..", import.meta.url)));
}

function defaultBinary(): string {
  const exe = process.platform === "win32" ? "nanoctl.exe" : "nanoctl";
  const release = join(repoRoot(), "crates/nanoctl-agent/target/release", exe);
  if (existsSync(release)) return release;
  const debug = join(repoRoot(), "crates/nanoctl-agent/target/debug", exe);
  if (existsSync(debug)) return debug;
  return release;
}

function currentGitCommit(): string | null {
  const res = spawnSync("git", ["rev-parse", "--short", "HEAD"], {
    cwd: repoRoot(),
    encoding: "utf8",
  });
  return res.status === 0 ? res.stdout.trim() : null;
}

function parseEnvList(values: string[]): Record<string, string> {
  const out: Record<string, string> = {};
  for (const item of values) {
    const eq = item.indexOf("=");
    if (eq <= 0) throw new Error(`Invalid --env "${item}" (expected KEY=VALUE)`);
    out[item.slice(0, eq)] = item.slice(eq + 1);
  }
  return out;
}

function parseArgs(argv: string[]): { flags: Map<string, string[]>; positionals: string[] } {
  const flags = new Map<string, string[]>();
  const positionals: string[] = [];
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]!;
    if (arg.startsWith("--")) {
      const eq = arg.indexOf("=");
      if (eq !== -1) {
        const key = arg.slice(2, eq);
        const val = arg.slice(eq + 1);
        const list = flags.get(key) ?? [];
        list.push(val);
        flags.set(key, list);
      } else {
        const key = arg.slice(2);
        const next = argv[i + 1];
        if (next && !next.startsWith("--")) {
          const list = flags.get(key) ?? [];
          list.push(next);
          flags.set(key, list);
          i += 1;
        } else {
          const list = flags.get(key) ?? [];
          list.push("true");
          flags.set(key, list);
        }
      }
    } else {
      positionals.push(arg);
    }
  }
  return { flags, positionals };
}

function flagOne(flags: Map<string, string[]>, key: string): string | undefined {
  return flags.get(key)?.at(-1);
}

function flagBool(flags: Map<string, string[]>, key: string): boolean {
  const val = flagOne(flags, key);
  return val === "true" || val === "1";
}

async function runSingleCase(
  cfg: RunConfig,
  profileName: NetworkProfileName,
  target: { kind: "synthetic"; scene: SyntheticSceneName } | { kind: "clip"; clip: ResolvedClip },
): Promise<ReplayBenchReport> {
  const profile = NETWORK_PROFILES[profileName];
  const seconds = target.kind === "clip" && target.clip.seconds ? target.clip.seconds : cfg.seconds;
  const fps = target.kind === "clip" && target.clip.fps ? target.clip.fps : cfg.fps;
  const width = target.kind === "clip" && target.clip.width ? target.clip.width : cfg.width;
  const height = target.kind === "clip" && target.clip.height ? target.clip.height : cfg.height;

  const benchArgs = [
    "replay-bench",
    "--seconds",
    String(seconds),
    "--warmup-seconds",
    String(cfg.warmupSeconds),
    "--fps",
    String(fps),
    "--bitrate-kbps",
    String(profile.bitrateCeilingKbps),
    "--encoder",
    cfg.encoder,
    "--codec",
    cfg.codec,
    "--latency-mode",
    cfg.latencyMode,
    "--transport",
    cfg.transport,
    "--json",
  ];
  if (cfg.noQuality) benchArgs.push("--no-quality");

  let useFfmpegPipe = false;
  if (target.kind === "synthetic") {
    benchArgs.push("--scene", target.scene, "--width", String(width), "--height", String(height));
  } else if (target.clip.isRawY4m) {
    benchArgs.push("--input", target.clip.absolutePath);
  } else {
    benchArgs.push("--input", "-");
    useFfmpegPipe = true;
  }

  const env: NodeJS.ProcessEnv = {
    ...process.env,
    RUST_LOG: process.env.RUST_LOG ?? "error",
    ...profileToEnv(profile),
    ...cfg.extraEnv,
  };

  const benchProc = spawn(cfg.binary, benchArgs, {
    stdio: [useFfmpegPipe ? "pipe" : "ignore", "pipe", "pipe"],
    env,
  });

  let ffmpegProc: ReturnType<typeof spawn> | undefined;
  let ffmpegStderr = "";
  if (useFfmpegPipe && target.kind === "clip") {
    const ffArgs = buildFfmpegY4mArgs(target.clip, seconds + cfg.warmupSeconds, width, height, fps);
    ffmpegProc = spawn("ffmpeg", ffArgs, { stdio: ["ignore", "pipe", "pipe"] });
    ffmpegProc.stderr?.on("data", (chunk: Buffer) => {
      ffmpegStderr += chunk.toString("utf8");
    });
    if (ffmpegProc.stdout && benchProc.stdin) {
      ffmpegProc.stdout.pipe(benchProc.stdin);
      benchProc.stdin.on("error", () => {
        // Expected when nanoctl finishes measuring and closes stdin before ffmpeg hits -t.
      });
    }
  }

  let stdout = "";
  let stderr = "";
  benchProc.stdout?.on("data", (chunk: Buffer) => {
    stdout += chunk.toString("utf8");
  });
  benchProc.stderr?.on("data", (chunk: Buffer) => {
    stderr += chunk.toString("utf8");
  });

  const exitCode = await new Promise<number>((resolveCode, reject) => {
    benchProc.once("error", reject);
    benchProc.once("exit", (code) => resolveCode(code ?? 1));
  });

  if (ffmpegProc && ffmpegProc.exitCode === null) {
    ffmpegProc.kill();
  }

  if (exitCode !== 0) {
    throw new Error(
      `nanoctl replay-bench exited with ${exitCode}\nstderr: ${stderr.trim()}${
        ffmpegStderr ? `\nffmpeg: ${ffmpegStderr.trim()}` : ""
      }`,
    );
  }

  return JSON.parse(stdout) as ReplayBenchReport;
}

async function executeSuite(cfg: RunConfig): Promise<SuiteRunReport> {
  if (!existsSync(cfg.binary)) {
    throw new Error(
      `nanoctl binary not found at ${cfg.binary}\nBuild it first with: bun run build:agent (or pass --bin <path>)`,
    );
  }

  const clips = cfg.corpusDir ? loadLocalCorpus(cfg.corpusDir) : [];
  const results: SuiteCaseResult[] = [];

  for (const profile of cfg.profiles) {
    if (cfg.includeSynthetic) {
      for (const scene of cfg.scenes) {
        process.stderr.write(`[${cfg.label}] synthetic:${scene} @ ${profile}...\n`);
        const report = await runSingleCase(cfg, profile, { kind: "synthetic", scene });
        results.push({
          caseId: `synthetic:${scene}`,
          bucket: "synthetic",
          sourceKind: "synthetic",
          profile,
          report,
        });
      }
    }
    for (const clip of clips) {
      process.stderr.write(`[${cfg.label}] clip:${clip.id} (${clip.bucket}) @ ${profile}...\n`);
      const report = await runSingleCase(cfg, profile, { kind: "clip", clip });
      results.push({
        caseId: `clip:${clip.id}`,
        bucket: clip.bucket,
        sourceKind: "clip",
        profile,
        report,
      });
    }
  }

  return {
    schemaVersion: 1,
    label: cfg.label,
    createdAt: new Date().toISOString(),
    gitCommit: currentGitCommit(),
    host: {
      platform: process.platform,
      arch: process.arch,
      cpus: cpus().length,
    },
    binary: cfg.binary,
    results,
  };
}

function buildRunConfig(flags: Map<string, string[]>, overrides?: Partial<RunConfig>): RunConfig {
  const suiteName = (flagOne(flags, "suite") ?? "quick") as SuitePresetName;
  if (!(suiteName in SUITE_PRESETS)) {
    throw new Error(
      `Unknown --suite "${suiteName}" (expected: ${Object.keys(SUITE_PRESETS).join(", ")})`,
    );
  }
  const preset = SUITE_PRESETS[suiteName];
  const profiles = flagOne(flags, "profiles")
    ? parseNetworkProfiles(flagOne(flags, "profiles")!)
    : [...preset.profiles];
  const scenesRaw = flagOne(flags, "scenes");
  const scenes = scenesRaw
    ? scenesRaw.split(",").map((s) => {
        const name = s.trim() as SyntheticSceneName;
        if (!SYNTHETIC_SCENES.includes(name)) {
          throw new Error(`Unknown scene "${name}"`);
        }
        return name;
      })
    : [...preset.scenes];

  return {
    binary: overrides?.binary ?? flagOne(flags, "bin") ?? defaultBinary(),
    label: overrides?.label ?? flagOne(flags, "label") ?? "current",
    suite: suiteName,
    profiles,
    scenes,
    includeSynthetic: !flagBool(flags, "clips-only"),
    corpusDir: flagOne(flags, "corpus") ?? process.env.NANOCTL_BENCH_CORPUS,
    seconds: Number(flagOne(flags, "seconds") ?? preset.seconds),
    warmupSeconds: Number(flagOne(flags, "warmup") ?? 2),
    width: Number(flagOne(flags, "width") ?? 1280),
    height: Number(flagOne(flags, "height") ?? 720),
    fps: Number(flagOne(flags, "fps") ?? 60),
    encoder: flagOne(flags, "encoder") ?? "auto",
    codec: flagOne(flags, "codec") ?? "h264",
    latencyMode: flagOne(flags, "latency-mode") ?? "responsiveness",
    transport: flagOne(flags, "transport") ?? "dc",
    noQuality: flagBool(flags, "no-quality"),
    extraEnv: overrides?.extraEnv ?? parseEnvList(flags.get("env") ?? []),
  };
}

function printSingleRunTable(run: SuiteRunReport) {
  console.log(`## Benchmark Run: ${run.label} (${run.gitCommit ?? "unknown"})`);
  console.log("");
  console.log(
    "| Case | Net | e2e p50/p99 | SSIM p50/p05 | PSNR p50/p05 | Wire Mbps | FPS | Stalls | KF | CPU% |",
  );
  console.log("| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |");
  for (const item of run.results) {
    const r = item.report;
    const fmt = (v: number | null, d: number) => (v === null ? "n/a" : v.toFixed(d));
    console.log(
      `| ${item.caseId} | ${item.profile} | ${fmt(r.latency.e2e_ms.p50, 1)}/${fmt(r.latency.e2e_ms.p99, 1)}ms | ${fmt(r.quality.ssim.p50, 4)}/${fmt(r.quality.ssim.p05, 4)} | ${fmt(r.quality.psnr_db.p50, 1)}/${fmt(r.quality.psnr_db.p05, 1)}dB | ${r.bitrate.wire_mbps_avg.toFixed(2)} | ${r.delivery.delivered_fps.toFixed(1)} | ${r.delivery.stalls_gt_50ms} | ${r.delivery.keyframes_received} | ${fmt(r.resources.process_cpu_percent, 1)} |`,
    );
  }
}

function printUsage() {
  console.log(`nanoctl local encode & transfer benchmark suite (zero temp video disk usage)

Usage:
  bun run benchmark                                  (interactive wizard)
  bun run benchmark run [options]
  bun run benchmark ab <base-bin> <candidate-bin> [--repeats 2] [options]
  bun run benchmark compare <base.json> <candidate.json>
  bun run benchmark init-corpus <local-clips-dir>
  bun run benchmark list

Key options:
  --corpus <dir>       Local clips folder (or set NANOCTL_BENCH_CORPUS)
  --suite <name>       quick | full | stress (default: quick)
  --profiles <list>    Comma-separated: lan,wifi,constrained,burst-loss
  --scenes <list>      Comma-separated: scroll-grid,code-scroll,static-burst,noise,gradient
  --clips-only         Skip synthetic scenes and run only --corpus clips
  --seconds <n>        Measured seconds per case (default: 6 quick, 10 full)
  --encoder <mode>     auto | hardware | software (default: auto)
  --transport <mode>   dc | rtp (default: dc)
  --out <file.json>    Save JSON report (tiny, ~10-30 KB)
  --env KEY=VALUE      Pass extra env var (repeatable; ab also accepts --base-env / --cand-env)`);
}

async function runCommand(argv: string[]) {
  const [command, ...rest] = argv;
  if (!command) {
    if (process.stdin.isTTY && process.stdout.isTTY) {
      const wizardArgs = await runBenchmarkWizard({
        defaultBinaryPath: defaultBinary(),
        repoRoot: repoRoot(),
      });
      if (wizardArgs && wizardArgs.length > 0) {
        await runCommand(wizardArgs);
      }
      return;
    }
    printUsage();
    return;
  }

  if (command === "--help" || command === "-h") {
    printUsage();
    return;
  }

  if (command === "wizard") {
    const wizardArgs = await runBenchmarkWizard({
      defaultBinaryPath: defaultBinary(),
      repoRoot: repoRoot(),
    });
    if (wizardArgs && wizardArgs.length > 0) {
      await runCommand(wizardArgs);
    }
    return;
  }

  if (command === "list") {
    console.log("Suites:", Object.keys(SUITE_PRESETS).join(", "));
    console.log("Synthetic scenes:", SYNTHETIC_SCENES.join(", "));
    console.log("Network profiles:");
    for (const p of Object.values(NETWORK_PROFILES)) {
      console.log(`  - ${p.name}: ${p.description}`);
    }
    return;
  }

  if (command === "init-corpus") {
    const dir = rest[0] ?? process.env.NANOCTL_BENCH_CORPUS;
    if (!dir) {
      throw new Error("Usage: init-corpus <local-clips-dir>");
    }
    const manifestPath = initLocalCorpusManifest(dir);
    console.log(`Wrote starter corpus manifest: ${manifestPath}`);
    return;
  }

  if (command === "compare") {
    const [basePath, candPath] = rest;
    if (!basePath || !candPath) {
      throw new Error("Usage: compare <base.json> <candidate.json>");
    }
    const base = JSON.parse(readFileSync(basePath, "utf8")) as SuiteRunReport;
    const cand = JSON.parse(readFileSync(candPath, "utf8")) as SuiteRunReport;
    const diff = compareSuiteRuns([base], [cand]);
    console.log(formatComparisonMarkdown(diff));
    if (!diff.passed) process.exit(1);
    return;
  }

  const { flags, positionals } = parseArgs(rest);

  if (command === "run") {
    const cfg = buildRunConfig(flags);
    const report = await executeSuite(cfg);
    printSingleRunTable(report);
    const outPath = flagOne(flags, "out");
    if (outPath) {
      mkdirSync(dirname(resolve(outPath)), { recursive: true });
      writeFileSync(outPath, `${JSON.stringify(report, null, 2)}\n`);
      console.error(`Saved report: ${outPath}`);
    }
    return;
  }

  if (command === "ab") {
    const [baseBin, candBin] = positionals;
    if (!baseBin || !candBin) {
      throw new Error("Usage: ab <base-bin> <candidate-bin> [--repeats 2] [options]");
    }
    const repeats = Math.max(1, Number(flagOne(flags, "repeats") ?? 2));
    const baseEnv = parseEnvList([...(flags.get("env") ?? []), ...(flags.get("base-env") ?? [])]);
    const candEnv = parseEnvList([...(flags.get("env") ?? []), ...(flags.get("cand-env") ?? [])]);
    const baseCfg = buildRunConfig(flags, {
      binary: baseBin,
      label: flagOne(flags, "base-label") ?? "baseline",
      extraEnv: baseEnv,
    });
    const candCfg = buildRunConfig(flags, {
      binary: candBin,
      label: flagOne(flags, "cand-label") ?? "candidate",
      extraEnv: candEnv,
    });

    // Interleave A -> B -> A -> B so thermal drift never biases one side.
    const baseRuns: SuiteRunReport[] = [];
    const candRuns: SuiteRunReport[] = [];
    for (let i = 0; i < repeats; i++) {
      process.stderr.write(`\n=== Interleaved round ${i + 1}/${repeats} ===\n`);
      baseRuns.push(await executeSuite(baseCfg));
      candRuns.push(await executeSuite(candCfg));
    }

    const diff = compareSuiteRuns(baseRuns, candRuns);
    console.log(formatComparisonMarkdown(diff));
    const outPath = flagOne(flags, "out");
    if (outPath) {
      mkdirSync(dirname(resolve(outPath)), { recursive: true });
      writeFileSync(outPath, `${JSON.stringify({ baseRuns, candRuns, diff }, null, 2)}\n`);
      console.error(`Saved A/B report: ${outPath}`);
    }
    if (!diff.passed) process.exit(1);
    return;
  }

  throw new Error(`Unknown command "${command}". Run with --help for usage.`);
}

async function main() {
  await runCommand(process.argv.slice(2));
}

main().catch((error: unknown) => {
  console.error(error instanceof Error ? error.message : String(error));
  process.exit(1);
});
