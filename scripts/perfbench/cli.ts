import { mkdir, readFile, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { compareRuns, comparisonSummary, evaluateClaims, type Claim } from "./compare";
import { environmentMetadata, measureInstrumentationOverhead, runCommand } from "./process";
import { renderHtmlReport } from "./report";
import { validateRunEvidence, type RunEvidence, type StageEvidence } from "./schema";
import { runSyntheticSuite } from "./synthetic";
import { runDesktopVideoSuite, runRustTransportSuite } from "./rust";
import { summarize } from "./stats";
import { workloadNames, workloads } from "./workloads";

const allSuites = ["synthetic", "rust-transport", "desktop-video", "windows-input"] as const;
type Suite = (typeof allSuites)[number];

type CliOptions = {
  command: "compare" | "validate" | "inventory";
  baseline?: string;
  candidate?: string;
  suites: Suite[];
  workloadNames: string[];
  repeat: number;
  samples: number;
  warmup: number;
  out?: string;
  timeoutMs: number;
  files: string[];
};

function usage(): string {
  return `usage:
  bun scripts/perfbench/cli.ts compare --baseline REV --candidate REV [options]
  bun scripts/perfbench/cli.ts validate EVIDENCE.json...
  bun scripts/perfbench/cli.ts inventory

compare options:
  --suites synthetic,rust-transport,desktop-video,windows-input  (default synthetic,rust-transport)
  --workloads gaming-1080p60,scrolling-text-1080p60,idle-to-motion-1080p60,concurrent-audio-input-1080p60,network-impaired-1080p60
  --repeat N                    baseline/candidate repetitions, alternating order (default 2)
  --samples N                   samples per portable component (default 24)
  --warmup N                    warm-up iterations (default 3)
  --out DIR                     output directory
  --timeout-ms N                per-command hard bound (default 600000)

windows-input moves the real cursor and injects real input. It is never implicit.`;
}

function parseArgs(argv: string[]): CliOptions {
  const [command, ...rest] = argv;
  if (!command || !["compare", "validate", "inventory"].includes(command)) {
    throw new Error(usage());
  }
  const options: CliOptions = {
    command: command as CliOptions["command"],
    suites: ["synthetic", "rust-transport"],
    workloadNames: ["gaming-1080p60", "network-impaired-1080p60"],
    repeat: 2,
    samples: 24,
    warmup: 3,
    timeoutMs: 600_000,
    files: [],
  };
  for (let index = 0; index < rest.length; index += 1) {
    const arg = rest[index]!;
    const value = () => {
      const next = rest[index + 1];
      if (!next || next.startsWith("--")) throw new Error(`${arg} requires a value`);
      index += 1;
      return next;
    };
    if (arg === "--baseline") options.baseline = value();
    else if (arg === "--candidate") options.candidate = value();
    else if (arg === "--suites") {
      options.suites = value()
        .split(",")
        .map((suite) => suite.trim())
        .filter(Boolean)
        .map((suite) => {
          if (!allSuites.includes(suite as Suite)) throw new Error(`unknown suite ${suite}`);
          return suite as Suite;
        });
    } else if (arg === "--workloads") options.workloadNames = workloadNames(value());
    else if (arg === "--repeat") options.repeat = Number(value());
    else if (arg === "--samples") options.samples = Number(value());
    else if (arg === "--warmup") options.warmup = Number(value());
    else if (arg === "--out") options.out = value();
    else if (arg === "--timeout-ms") options.timeoutMs = Number(value());
    else if (arg.startsWith("--")) throw new Error(`unknown option ${arg}`);
    else options.files.push(arg);
  }
  if (!Number.isInteger(options.repeat) || options.repeat < 1 || options.repeat > 20) {
    throw new Error("--repeat must be an integer from 1 to 20");
  }
  if (!Number.isInteger(options.samples) || options.samples < 4 || options.samples > 1_000) {
    throw new Error("--samples must be an integer from 4 to 1000");
  }
  if (!Number.isInteger(options.warmup) || options.warmup < 0 || options.warmup > 100) {
    throw new Error("--warmup must be an integer from 0 to 100");
  }
  if (!Number.isInteger(options.timeoutMs) || options.timeoutMs < 5_000) {
    throw new Error("--timeout-ms must be at least 5000");
  }
  if (options.command === "compare" && (!options.baseline || !options.candidate)) {
    throw new Error("compare requires --baseline and --candidate");
  }
  return options;
}

async function git(repo: string, args: string[], timeoutMs = 30_000) {
  const result = await runCommand("git", args, { cwd: repo, timeoutMs, maxOutputBytes: 200_000 });
  if (result.code !== 0) {
    throw new Error(`git ${args.join(" ")} failed: ${result.stderr || result.stdout}`);
  }
  return result.stdout.trim();
}

async function repoRoot(cwd: string): Promise<string> {
  return await git(cwd, ["rev-parse", "--show-toplevel"]);
}

async function resolveRevision(repo: string, revision: string): Promise<string> {
  return await git(repo, ["rev-parse", "--verify", `${revision}^{commit}`]);
}

function unsupportedStage(options: {
  id: string;
  stage: StageEvidence["stage"];
  workload: string;
  evidenceClass?: StageEvidence["evidenceClass"];
  reason: string;
}): StageEvidence {
  return {
    id: options.id,
    stage: options.stage,
    status: "unsupported",
    pathType: "component",
    evidenceClass: options.evidenceClass ?? "production-component",
    workload: options.workload,
    measurementBoundary: "platform support probe; no successful timing samples are inferred",
    unit: "ms",
    samples: [],
    attempted: 0,
    failures: 0,
    drops: 0,
    unsupportedReason: options.reason,
  };
}

function inputRawSamplesStage(options: {
  id: string;
  workload: string;
  boundary: string;
  samples: number[];
  attempted: number;
}): StageEvidence {
  return {
    id: options.id,
    stage: "input-delivery",
    status: "measured",
    pathType: "component",
    evidenceClass: "production-component",
    workload: options.workload,
    measurementBoundary: options.boundary,
    unit: "ms",
    samples: options.samples,
    stats: summarize(options.samples),
    attempted: options.attempted,
    failures: Math.max(0, options.attempted - options.samples.length),
    drops: 0,
  };
}

async function runWindowsInputSuite(options: {
  worktree: string;
  timeoutMs: number;
  targetDir: string;
  artifactDir: string;
}) {
  if (process.platform !== "win32") {
    return {
      stages: [
        unsupportedStage({
          id: "windows-input-unsupported-platform",
          stage: "input-delivery",
          workload: "windows-gaming-input",
          reason:
            "the production input benchmark injects real Windows input and can only run on an interactive Windows host; this platform cannot support it",
        }),
      ],
      rawOutput: "",
      commands: [],
      cleanup: [],
      resources: undefined,
    };
  }
  const outputPath = join(options.artifactDir, "windows-input-report.json");
  const env = {
    CARGO_TARGET_DIR: options.targetDir,
    CARGO_TERM_COLOR: "never",
    NANOCTL_INPUT_BENCH_OUT: outputPath,
  };
  const command =
    "cargo test --release --features media windows_gaming_input_latency_benchmark -- --ignored";
  const result = await runCommand(
    "cargo",
    [
      "test",
      "--release",
      "--features",
      "media",
      "--manifest-path",
      "crates/nanoctl-agent/Cargo.toml",
      "windows_gaming_input_latency_benchmark",
      "--",
      "--ignored",
      "--nocapture",
      "--test-threads=1",
    ],
    { cwd: options.worktree, timeoutMs: options.timeoutMs, maxOutputBytes: 4_000_000, env },
  );
  const rawOutput = `${result.stdout}\n${result.stderr}`;
  if (result.timedOut || result.code !== 0) {
    return {
      stages: [
        {
          id: "windows-input-failed",
          stage: "input-delivery",
          status: "failed",
          pathType: "component",
          evidenceClass: "production-component",
          workload: "windows-gaming-input",
          measurementBoundary:
            "production Windows input benchmark execution; no successful timing samples are inferred",
          unit: "ms",
          samples: [],
          attempted: 0,
          failures: 1,
          drops: 0,
          error: result.timedOut
            ? "Windows input benchmark timed out"
            : `Windows input benchmark exited with ${result.code ?? result.signal}`,
        } satisfies StageEvidence,
      ],
      rawOutput,
      commands: [command],
      cleanup: result.timedOut ? ["killed bounded cargo test process tree"] : [],
      resources: undefined,
    };
  }
  try {
    const report = JSON.parse(await readFile(outputPath, "utf8")) as {
      scenarios?: Record<string, Record<string, unknown>>;
    };
    const stages: StageEvidence[] = [];
    for (const [scenario, measurements] of Object.entries(report.scenarios ?? {})) {
      for (const [name, value] of Object.entries(measurements)) {
        if (!name.endsWith("_ms") || !Array.isArray(value) || value.length === 0) continue;
        const samples = value.filter(
          (sample): sample is number => typeof sample === "number" && Number.isFinite(sample),
        );
        if (samples.length === 0) continue;
        stages.push(
          inputRawSamplesStage({
            id: `windows-input-${scenario}-${name.replaceAll("_ms", "")}`,
            workload: `windows-${scenario}`,
            boundary:
              name.includes("pointer") || name.includes("relative")
                ? "production UDP input receipt through confirmed raw-input delivery in the controlled recipient window; application response/photon excluded"
                : "production WebSocket/control input receipt through host queue/dispatch observation; OS delivery and application response excluded",
            samples,
            attempted: samples.length,
          }),
        );
      }
    }
    if (stages.length === 0) throw new Error("input report contained no raw millisecond samples");
    return { stages, rawOutput, commands: [command], cleanup: [], resources: undefined };
  } catch (error) {
    return {
      stages: [
        {
          id: "windows-input-unparsed",
          stage: "input-delivery",
          status: "failed",
          pathType: "component",
          evidenceClass: "production-component",
          workload: "windows-gaming-input",
          measurementBoundary:
            "production Windows input benchmark evidence parsing; no successful timing samples are inferred",
          unit: "ms",
          samples: [],
          attempted: 0,
          failures: 1,
          drops: 0,
          error: error instanceof Error ? error.message : String(error),
        } satisfies StageEvidence,
      ],
      rawOutput,
      commands: [command],
      cleanup: [],
      resources: undefined,
    };
  }
}

type SuiteResult = {
  stages: StageEvidence[];
  rawFiles: { path: string; label: string; content: string }[];
  commands: string[];
  cleanup: string[];
  resources: {
    cpuPercent: number | null;
    rssPeakBytes: number | null;
    measurementBoundary: string;
  } | null;
};

async function runSuites(options: {
  suites: Suite[];
  workloadNames: string[];
  samples: number;
  warmup: number;
  worktree: string;
  artifactDir: string;
  timeoutMs: number;
  targetDir: string;
}): Promise<SuiteResult> {
  const stages: StageEvidence[] = [];
  const rawFiles: SuiteResult["rawFiles"] = [];
  const commands: string[] = [];
  const cleanup: string[] = [];
  let resources: SuiteResult["resources"] = null;
  for (const suite of options.suites) {
    if (suite === "synthetic") {
      for (const name of options.workloadNames) {
        stages.push(
          ...(await runSyntheticSuite({
            workload: workloads[name as keyof typeof workloads],
            samples: options.samples,
            warmup: options.warmup,
          })),
        );
      }
    } else if (suite === "rust-transport") {
      const result = await runRustTransportSuite(options);
      stages.push(...result.stages);
      commands.push(...result.commands);
      cleanup.push(...result.cleanup);
      if (result.resources) {
        resources = {
          cpuPercent: result.resources.cpuPercent,
          rssPeakBytes: result.resources.rssPeakBytes,
          measurementBoundary: result.resources.boundary,
        };
      }
      rawFiles.push({
        path: "rust-transport.txt",
        label: "Rust UDP transport benchmark output",
        content: result.rawOutput,
      });
    } else if (suite === "desktop-video") {
      const result = await runDesktopVideoSuite(options);
      stages.push(...result.stages);
      commands.push(...result.commands);
      cleanup.push(...result.cleanup);
      if (result.resources) {
        resources = {
          cpuPercent: result.resources.cpuPercent,
          rssPeakBytes: result.resources.rssPeakBytes,
          measurementBoundary: result.resources.boundary,
        };
      }
      rawFiles.push({
        path: "desktop-video.txt",
        label: "Desktop video hot-path benchmark output",
        content: result.rawOutput,
      });
    } else if (suite === "windows-input") {
      const result = await runWindowsInputSuite(options);
      stages.push(...result.stages);
      commands.push(...result.commands);
      cleanup.push(...result.cleanup);
      if (result.rawOutput) {
        rawFiles.push({
          path: "windows-input.txt",
          label: "Windows input benchmark output",
          content: result.rawOutput,
        });
      }
    }
  }
  return { stages, rawFiles, commands, cleanup, resources };
}

async function executeRevision(
  options: CliOptions & {
    repo: string;
    out: string;
    label: "baseline" | "candidate";
    requested: string;
    sha: string;
    repetition: number;
    orderIndex: number;
    environment: RunEvidence["environment"];
    instrumentation: RunEvidence["instrumentation"];
  },
): Promise<{
  evidence: RunEvidence;
  evidenceFile: string;
  rawFiles: { path: string; label: string }[];
}> {
  const startedAt = new Date();
  const started = performance.now();
  const safeName = `${options.label}-r${options.repetition}-${options.sha.slice(0, 12)}`;
  const artifactDir = join(options.out, "artifacts", safeName);
  const worktree = join(tmpdir(), `nanoctl-perfbench-${process.pid}-${safeName}`);
  await mkdir(artifactDir, { recursive: true });
  const cleanup: string[] = [];
  const needsWorktree = options.suites.some((suite) => suite !== "synthetic");
  if (needsWorktree) {
    await git(options.repo, ["worktree", "add", "--detach", worktree, options.sha], 60_000);
    cleanup.push("git worktree removed");
  }
  const targetDir = join(options.repo, ".perfbench-cache", "cargo-target");
  const rssStart = process.memoryUsage().rss;
  const cpuStart = process.cpuUsage();
  try {
    const result = await runSuites({
      suites: options.suites,
      workloadNames: options.workloadNames,
      samples: options.samples,
      warmup: options.warmup,
      worktree: needsWorktree ? worktree : options.repo,
      artifactDir,
      timeoutMs: options.timeoutMs,
      targetDir,
    });
    cleanup.push(...result.cleanup);
    const rawFiles: { path: string; label: string }[] = [];
    for (const raw of result.rawFiles) {
      const path = join("artifacts", safeName, raw.path);
      await writeFile(join(options.out, path), raw.content, "utf8");
      rawFiles.push({ path, label: raw.label });
    }
    const finishedAt = new Date();
    const durationMs = performance.now() - started;
    const cpu = process.cpuUsage(cpuStart);
    const ownCpuPercent = (cpu.user + cpu.system) / 10 / durationMs;
    const rssEnd = process.memoryUsage().rss;
    const stageStats = result.stages.reduce(
      (acc, stage) => ({
        samples: acc.samples + stage.samples.length,
        failures: acc.failures + stage.failures,
        drops: acc.drops + stage.drops,
        attempted: acc.attempted + stage.attempted,
      }),
      { samples: 0, failures: 0, drops: 0, attempted: 0 },
    );
    const evidence: RunEvidence = {
      schemaVersion: 1,
      runId: `${safeName}-${startedAt.toISOString().replaceAll(/[^0-9A-Za-z]/g, "")}`,
      suite: options.suites.join("+"),
      revision: {
        label: options.label,
        requested: options.requested,
        sha: options.sha,
        worktree: needsWorktree ? worktree : options.repo,
      },
      startedAt: startedAt.toISOString(),
      finishedAt: finishedAt.toISOString(),
      durationMs,
      repetition: options.repetition,
      orderIndex: options.orderIndex,
      environment: options.environment,
      clock: {
        latencyDomain:
          "performance.now monotonic clock inside one process for portable stages; Rust production stages use std::time::Instant in one process; no cross-machine wall-clock latency is computed",
        wallClockDomain: "ISO wall clock is metadata only and is never subtracted across machines",
        uncertaintyMs: measureClockUncertainty(),
        crossDomainWarning:
          "UDP loopback connection setup is same-host loopback only; cross-machine timing requires explicitly synchronized clocks and remains unverified here",
      },
      instrumentation: options.instrumentation,
      execution: {
        warmupIterations: options.warmup,
        samplesRequested: options.samples,
        samplesCompleted: stageStats.samples,
        failures: stageStats.failures,
        drops: stageStats.drops,
        timeouts: result.stages.filter((stage) => stage.error?.includes("timed out")).length,
        boundedMs: options.timeoutMs,
        cleanup,
      },
      workload: {
        selected: options.workloadNames,
        definitions: Object.fromEntries(
          options.workloadNames.map((name) => [name, workloads[name as keyof typeof workloads]]),
        ),
      },
      resources: {
        cpuPercent: result.resources?.cpuPercent ?? ownCpuPercent,
        rssStartBytes: rssStart,
        rssEndBytes: rssEnd,
        rssPeakBytes: result.resources?.rssPeakBytes ?? rssEnd,
        measurementBoundary:
          result.resources?.measurementBoundary ??
          "Bun harness process memory/CPU only; no external production process was sampled for this suite",
      },
      stages: result.stages,
      artifacts: rawFiles.map((file) => ({ path: file.path, kind: "raw-command-output" })),
    };
    const validationErrors = validateRunEvidence(evidence);
    if (validationErrors.length > 0) {
      throw new Error(
        `generated invalid evidence for ${options.label}: ${validationErrors.join("; ")}`,
      );
    }
    const evidencePath = join("evidence", `${safeName}.json`);
    await mkdir(join(options.out, "evidence"), { recursive: true });
    await writeFile(
      join(options.out, evidencePath),
      `${JSON.stringify(evidence, null, 2)}\n`,
      "utf8",
    );
    return { evidence, evidenceFile: evidencePath, rawFiles };
  } finally {
    if (needsWorktree) {
      await git(options.repo, ["worktree", "remove", "--force", worktree], 60_000).catch(() => {
        // The evidence records the cleanup attempt requirement; stale worktrees
        // are visible to git and can be removed manually without affecting source.
      });
    }
  }
}

function measureClockUncertainty(): number {
  let minimum = Number.POSITIVE_INFINITY;
  let previous = performance.now();
  for (let index = 0; index < 10_000; index += 1) {
    const now = performance.now();
    const delta = now - previous;
    if (delta > 0) minimum = Math.min(minimum, delta);
    previous = now;
  }
  return Number.isFinite(minimum) ? minimum : 0.001;
}

function environmentHtml(evidence: RunEvidence): string {
  const env = evidence.environment;
  return `<dl>
    <dt>Hardware</dt><dd>${env.hardware.model}; ${env.hardware.cpu}; ${env.hardware.logicalCpus} logical CPUs; ${(env.hardware.memoryBytes / 1073741824).toFixed(1)} GiB</dd>
    <dt>OS</dt><dd>${env.platform} ${env.osVersion} ${env.arch}</dd>
    <dt>Build</dt><dd>${env.build.profile}; features ${env.build.features.join(",") || "none"}; Bun ${env.build.bunVersion}; ${env.build.rustVersion ?? "rust unknown"}; ${env.build.ffmpegVersion ?? "ffmpeg unavailable"}</dd>
  </dl>`;
}

async function compareCommand(options: CliOptions): Promise<void> {
  const cwd = process.cwd();
  const repo = await repoRoot(cwd);
  const [baselineSha, candidateSha] = await Promise.all([
    resolveRevision(repo, options.baseline!),
    resolveRevision(repo, options.candidate!),
  ]);
  const stamp = new Date().toISOString().replaceAll(/[:.]/g, "-");
  const out = resolve(
    options.out ??
      join(
        repo,
        "artifacts",
        "perfbench",
        `${stamp}-${baselineSha.slice(0, 8)}-${candidateSha.slice(0, 8)}`,
      ),
  );
  await mkdir(out, { recursive: true });
  const environment = await environmentMetadata(repo);
  environment.build.features = [
    ...(options.suites.includes("rust-transport") ? ["nanoctl-agent:udp"] : []),
    ...(options.suites.includes("desktop-video") ? ["nanoctl-desktop:default"] : []),
    ...(options.suites.includes("windows-input") ? ["nanoctl-agent:media"] : []),
  ];
  const instrumentation = {
    optIn: true as const,
    enabled: true,
    ...measureInstrumentationOverhead(),
  };
  const runs: RunEvidence[] = [];
  const evidenceFiles: {
    label: string;
    repetition: number;
    path: string;
    sha: string;
    suite: string;
  }[] = [];
  const rawFiles: { path: string; label: string }[] = [];
  const order: string[] = [];
  for (let repetition = 1; repetition <= options.repeat; repetition += 1) {
    const first = repetition % 2 === 1 ? "baseline" : "candidate";
    const second = first === "baseline" ? "candidate" : "baseline";
    order.push(`r${repetition}:${first}->${second}`);
    for (const [orderIndex, label] of [first, second].entries()) {
      const requested = label === "baseline" ? options.baseline! : options.candidate!;
      const sha = label === "baseline" ? baselineSha : candidateSha;
      console.log(
        `perfbench repetition ${repetition}/${options.repeat}: ${label} ${sha.slice(0, 12)}`,
      );
      const result = await executeRevision({
        ...options,
        repo,
        out,
        label: label as "baseline" | "candidate",
        requested,
        sha,
        repetition,
        orderIndex,
        environment,
        instrumentation,
      });
      runs.push(result.evidence);
      evidenceFiles.push({
        label,
        repetition,
        path: result.evidenceFile,
        sha,
        suite: result.evidence.suite,
      });
      rawFiles.push(...result.rawFiles);
    }
  }
  const claims = JSON.parse(
    await readFile(join(repo, "scripts/perfbench/claims.json"), "utf8"),
  ) as Claim[];
  const comparisons = compareRuns(runs);
  const claimResults = evaluateClaims(claims, comparisons);
  const summary = comparisonSummary(comparisons);
  const comparison = {
    schemaVersion: 1,
    generatedAt: new Date().toISOString(),
    baseline: { requested: options.baseline, sha: baselineSha },
    candidate: { requested: options.candidate, sha: candidateSha },
    repeat: options.repeat,
    alternatingOrder: order,
    suites: options.suites,
    workloads: options.workloadNames,
    summary,
    comparisons,
    claims: claimResults,
    evidenceFiles,
    rawFiles,
  };
  await writeFile(join(out, "comparison.json"), `${JSON.stringify(comparison, null, 2)}\n`, "utf8");
  const firstEvidence = runs[0]!;
  const html = renderHtmlReport({
    title: "nanoctl unified performance benchmark",
    generatedAt: comparison.generatedAt,
    baselineRevision: `${options.baseline} (${baselineSha})`,
    candidateRevision: `${options.candidate} (${candidateSha})`,
    repeats: options.repeat,
    order,
    suites: options.suites,
    workloads: options.workloadNames,
    comparisons,
    claims: claimResults,
    evidenceFiles,
    rawFiles,
    environmentHtml: environmentHtml(firstEvidence),
    clockHtml: `<p>${firstEvidence.clock.latencyDomain}</p><p>Uncertainty: ${firstEvidence.clock.uncertaintyMs.toFixed(6)} ms. ${firstEvidence.clock.crossDomainWarning}</p>`,
    instrumentationHtml: `<p>Opt-in benchmark harness only. Timer+recording overhead: ${instrumentation.overheadPerSampleMs.toFixed(6)} ms/sample over ${instrumentation.overheadSamples} samples.</p><p>Production tracing hooks are not enabled or modified by this harness.</p>`,
  });
  await writeFile(join(out, "index.html"), html, "utf8");
  console.log(`perfbench report: ${join(out, "index.html")}`);
  console.log(`perfbench comparison: ${join(out, "comparison.json")}`);
  console.log(
    `stage comparisons: ${summary.compared}/${summary.stages}; claims: ${claimResults.filter((claim) => claim.status === "verified").length} verified, ${claimResults.filter((claim) => claim.status === "failed").length} failed, ${claimResults.filter((claim) => claim.status === "unverified").length} unverified`,
  );
}

async function validateCommand(files: string[]): Promise<void> {
  if (files.length === 0) throw new Error("validate requires at least one evidence JSON file");
  let failed = false;
  for (const path of files) {
    const errors = validateRunEvidence(JSON.parse(await readFile(path, "utf8")));
    if (errors.length) {
      failed = true;
      for (const error of errors) console.error(`${path}: ${error}`);
    } else {
      console.log(`${path}: pass`);
    }
  }
  if (failed) process.exitCode = 2;
}

async function inventoryCommand(repo: string): Promise<void> {
  const claims = JSON.parse(
    await readFile(join(repo, "scripts/perfbench/claims.json"), "utf8"),
  ) as Claim[];
  for (const claim of claims) {
    console.log(
      `${claim.id}\n  ${claim.claim}\n  metric: ${claim.metric}\n  boundary: ${claim.measurementBoundary}\n  workload: ${claim.workload}\n  baseline: ${claim.baseline}\n  evidence: ${claim.evidence}`,
    );
  }
}

async function main(): Promise<void> {
  const options = parseArgs(Bun.argv.slice(2));
  if (options.command === "compare") await compareCommand(options);
  else if (options.command === "validate") await validateCommand(options.files);
  else if (options.command === "inventory") await inventoryCommand(await repoRoot(process.cwd()));
}

if (import.meta.main) {
  await main().catch((error) => {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 1;
  });
}
