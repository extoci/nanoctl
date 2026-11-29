import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { createInterface } from "node:readline/promises";

import type { SuitePresetName } from "./profiles.ts";

export interface WizardState {
  lastBinaryPath?: string;
  lastCorpusDir?: string;
  lastReportPath?: string;
  lastSuite?: SuitePresetName;
  lastEncoder?: string;
}

export function defaultWizardStatePath(): string {
  return join(homedir(), ".nanoctl", "bench-wizard.json");
}

export function loadWizardState(path = defaultWizardStatePath()): WizardState {
  try {
    if (!existsSync(path)) return {};
    return JSON.parse(readFileSync(path, "utf8")) as WizardState;
  } catch {
    return {};
  }
}

export function saveWizardState(state: WizardState, path = defaultWizardStatePath()): void {
  try {
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, `${JSON.stringify(state, null, 2)}\n`);
  } catch {
    // Non-fatal: wizard still works if home dir is read-only.
  }
}

export function hasFfmpegOnPath(): boolean {
  const res = spawnSync("ffmpeg", ["-version"], { stdio: "ignore" });
  return res.status === 0;
}

export function pickNumberedOption<T>(
  raw: string,
  options: readonly T[],
  defaultIndex = 0,
): T | null {
  const trimmed = raw.trim();
  if (!trimmed) return options[defaultIndex] ?? null;
  const idx = Number.parseInt(trimmed, 10) - 1;
  if (!Number.isFinite(idx) || idx < 0 || idx >= options.length) return null;
  return options[idx] ?? null;
}

export function defaultReportPath(label: string): string {
  const stamp = new Date().toISOString().replaceAll(/[:.]/g, "-").slice(0, 19);
  const safe = label.replaceAll(/[^a-zA-Z0-9_-]+/g, "-") || "run";
  return join(tmpdir(), `nanoctl-bench-${safe}-${stamp}.json`);
}

export function buildWizardCommandArgs(input: {
  action: "run" | "ab" | "compare" | "init-corpus";
  bin?: string;
  corpusDir?: string;
  suite?: SuitePresetName;
  encoder?: string;
  label?: string;
  outPath?: string;
  baseBin?: string;
  candBin?: string;
  baseLabel?: string;
  candLabel?: string;
  baseEnv?: string;
  candEnv?: string;
  repeats?: number;
  baseReport?: string;
  candReport?: string;
}): string[] {
  if (input.action === "init-corpus") {
    return ["init-corpus", input.corpusDir ?? ""];
  }
  if (input.action === "compare") {
    return ["compare", input.baseReport ?? "", input.candReport ?? ""];
  }
  if (input.action === "ab") {
    const args = ["ab", input.baseBin ?? "", input.candBin ?? ""];
    if (input.repeats) args.push("--repeats", String(input.repeats));
    if (input.suite) args.push("--suite", input.suite);
    if (input.encoder) args.push("--encoder", input.encoder);
    if (input.corpusDir) args.push("--corpus", input.corpusDir);
    if (input.baseLabel) args.push("--base-label", input.baseLabel);
    if (input.candLabel) args.push("--cand-label", input.candLabel);
    if (input.baseEnv) args.push("--base-env", input.baseEnv);
    if (input.candEnv) args.push("--cand-env", input.candEnv);
    if (input.outPath) args.push("--out", input.outPath);
    return args;
  }
  const args = ["run"];
  if (input.bin) args.push("--bin", input.bin);
  if (input.suite) args.push("--suite", input.suite);
  if (input.encoder) args.push("--encoder", input.encoder);
  if (input.label) args.push("--label", input.label);
  if (input.corpusDir) args.push("--corpus", input.corpusDir);
  if (input.outPath) args.push("--out", input.outPath);
  return args;
}

export async function runBenchmarkWizard(opts: {
  defaultBinaryPath: string;
  repoRoot: string;
}): Promise<string[] | null> {
  const rl = createInterface({ input: process.stdin, output: process.stdout });
  const state = loadWizardState();
  const binaryReady = existsSync(opts.defaultBinaryPath);
  const ffmpegReady = hasFfmpegOnPath();

  const ask = async (prompt: string, fallback = ""): Promise<string> => {
    const suffix = fallback ? ` [${fallback}]` : "";
    const answer = (await rl.question(`${prompt}${suffix}: `)).trim();
    return answer || fallback;
  };

  try {
    console.log("");
    console.log("nanoctl Benchmark Wizard (0 temp video on disk)");
    console.log("-----------------------------------------------");
    console.log(
      `  Agent binary : ${binaryReady ? `ready (${opts.defaultBinaryPath})` : "not built yet"}`,
    );
    console.log(
      `  ffmpeg       : ${ffmpegReady ? "ready (MP4/MKV clips enabled)" : "not on PATH (synthetic + .y4m only)"}`,
    );
    console.log("");

    console.log("What do you want to do?");
    console.log("  1) Run benchmark           (default)");
    console.log("  2) A/B compare             (interleaved A -> B -> A -> B)");
    console.log("  3) Compare 2 saved reports (JSON diff table)");
    console.log("  4) Init local clips folder (writes corpus.json outside git)");
    const actionRaw = await ask("Pick 1-4", "1");
    const action = pickNumberedOption(
      actionRaw,
      ["run", "ab", "compare", "init-corpus"] as const,
      0,
    );
    if (!action) {
      console.log("Invalid choice. Exiting.");
      return null;
    }

    if (action === "init-corpus") {
      const dir = await ask(
        "Local clips folder (never inside this repo)",
        state.lastCorpusDir ?? process.env.NANOCTL_BENCH_CORPUS ?? "",
      );
      if (!dir) {
        console.log("No folder provided. Exiting.");
        return null;
      }
      saveWizardState({ ...state, lastCorpusDir: resolve(dir) });
      return buildWizardCommandArgs({ action: "init-corpus", corpusDir: resolve(dir) });
    }

    if (action === "compare") {
      const baseReport = await ask("Baseline JSON path", state.lastReportPath ?? "");
      const candReport = await ask("Candidate JSON path");
      if (!baseReport || !candReport) {
        console.log("Both JSON paths are required. Exiting.");
        return null;
      }
      return buildWizardCommandArgs({ action: "compare", baseReport, candReport });
    }

    let selectedBinary =
      state.lastBinaryPath && existsSync(state.lastBinaryPath)
        ? state.lastBinaryPath
        : opts.defaultBinaryPath;
    if (!existsSync(selectedBinary)) {
      console.log("\nnanoctl binary not found in target/.");
      console.log("  1) Point to an existing nanoctl / nanoctl.exe (no Rust needed)");
      console.log("  2) Build now with cargo (bun run build:agent)");
      const binChoice = await ask("Pick 1-2", "1");
      if (binChoice === "2") {
        console.log("\nBuilding nanoctl (bun run build:agent)...\n");
        const res = spawnSync(process.execPath, ["run", "build:agent"], {
          cwd: opts.repoRoot,
          stdio: "inherit",
        });
        if (res.status !== 0) {
          throw new Error("Build failed. Fix build errors or point to a prebuilt nanoctl binary.");
        }
        selectedBinary = opts.defaultBinaryPath;
      } else {
        const custom = await ask("Path to nanoctl / nanoctl.exe");
        if (!custom) {
          console.log("No binary provided. Exiting.");
          return null;
        }
        selectedBinary = resolve(custom);
      }
    }

    const defaultCorpus = state.lastCorpusDir ?? process.env.NANOCTL_BENCH_CORPUS ?? "none";
    const corpusInput = await ask(
      "Local clips folder (or 'none' for synthetic-only)",
      defaultCorpus,
    );
    const corpusDir =
      corpusInput.toLowerCase() === "none" || corpusInput === "" ? undefined : resolve(corpusInput);

    console.log("\nSuite preset:");
    console.log("  1) quick  (~30s: 3 scenes x lan,wifi)");
    console.log("  2) full   (all 5 scenes x all 4 networks)");
    console.log("  3) stress (noise + bursts x constrained,burst-loss)");
    const defaultSuiteIdx = state.lastSuite === "full" ? 1 : state.lastSuite === "stress" ? 2 : 0;
    const suite =
      pickNumberedOption(
        await ask("Pick 1-3", String(defaultSuiteIdx + 1)),
        ["quick", "full", "stress"] as const,
        defaultSuiteIdx,
      ) ?? "quick";

    console.log("\nEncoder:");
    console.log("  1) auto (HW if available, else SW)");
    console.log("  2) hardware");
    console.log("  3) software");
    const defaultEncIdx =
      state.lastEncoder === "hardware" ? 1 : state.lastEncoder === "software" ? 2 : 0;
    const encoder =
      pickNumberedOption(
        await ask("Pick 1-3", String(defaultEncIdx + 1)),
        ["auto", "hardware", "software"] as const,
        defaultEncIdx,
      ) ?? "auto";

    if (action === "run") {
      const label = await ask("Label for this run", "current");
      const outPath = await ask("Save JSON report to", defaultReportPath(label));
      saveWizardState({
        ...state,
        lastBinaryPath: selectedBinary,
        lastCorpusDir: corpusDir,
        lastReportPath: outPath,
        lastSuite: suite,
        lastEncoder: encoder,
      });
      const args = buildWizardCommandArgs({
        action: "run",
        bin: selectedBinary !== opts.defaultBinaryPath ? selectedBinary : undefined,
        corpusDir,
        suite,
        encoder,
        label,
        outPath,
      });
      console.log(`\nRunning: bun run benchmark ${args.join(" ")}\n`);
      return args;
    }

    // A/B mode
    const baseBin = await ask("Baseline nanoctl binary", selectedBinary);
    const candBin = await ask("Candidate nanoctl binary", selectedBinary);
    const baseLabel = await ask("Baseline label", "baseline");
    const candLabel = await ask("Candidate label", "candidate");
    const baseEnv = await ask("Baseline extra env KEY=VAL (optional)");
    const candEnv = await ask("Candidate extra env KEY=VAL (optional)");
    const repeats = Math.max(1, Number.parseInt(await ask("Interleaved A/B rounds", "2"), 10) || 2);
    const outPath = await ask("Save A/B report to", defaultReportPath(`ab-${candLabel}`));

    saveWizardState({
      ...state,
      lastCorpusDir: corpusDir,
      lastReportPath: outPath,
      lastSuite: suite,
      lastEncoder: encoder,
    });
    const args = buildWizardCommandArgs({
      action: "ab",
      corpusDir,
      suite,
      encoder,
      baseBin,
      candBin,
      baseLabel,
      candLabel,
      baseEnv: baseEnv || undefined,
      candEnv: candEnv || undefined,
      repeats,
      outPath,
    });
    console.log(`\nRunning: bun run benchmark ${args.join(" ")}\n`);
    return args;
  } finally {
    rl.close();
  }
}
