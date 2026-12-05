import { execFile, spawn, type SpawnOptionsWithoutStdio } from "node:child_process";
import os from "node:os";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { writeFileSync } from "node:fs";
import { join } from "node:path";

export type CommandResult = {
  code: number | null;
  signal: NodeJS.Signals | null;
  stdout: string;
  stderr: string;
  timedOut: boolean;
  durationMs: number;
};

export async function runCommand(
  command: string,
  args: readonly string[],
  options: {
    cwd: string;
    env?: NodeJS.ProcessEnv;
    timeoutMs: number;
    maxOutputBytes?: number;
    onSpawn?: (pid: number) => void;
    cooperativeCancelPath?: string;
  },
): Promise<CommandResult> {
  const started = performance.now();
  const maxOutputBytes = options.maxOutputBytes ?? 2_000_000;
  return await new Promise((resolve, reject) => {
    const spawnOptions: SpawnOptionsWithoutStdio = {
      cwd: options.cwd,
      env: { ...process.env, ...options.env },
      detached: process.platform !== "win32" || Boolean(options.cooperativeCancelPath),
      windowsHide: true,
    };
    const child = spawn(command, args, spawnOptions);
    if (child.pid) options.onSpawn?.(child.pid);
    let stdout = "";
    let stderr = "";
    let timedOut = false;
    let settled = false;
    const append = (current: string, chunk: Buffer) =>
      current.length + chunk.length <= maxOutputBytes
        ? current + chunk.toString("utf8")
        : current +
          chunk.subarray(0, Math.max(0, maxOutputBytes - current.length)).toString("utf8");
    child.stdout.on("data", (chunk: Buffer) => {
      stdout = append(stdout, chunk);
    });
    child.stderr.on("data", (chunk: Buffer) => {
      stderr = append(stderr, chunk);
    });
    let forceTimer: ReturnType<typeof setTimeout> | undefined;
    let killTimer: ReturnType<typeof setTimeout> | undefined;
    let interrupted = false;
    const forceStop = () => {
      if (settled || !child.pid) return;
      if (process.platform === "win32") {
        const killer = spawn("taskkill", ["/pid", String(child.pid), "/t", "/f"], {
          stdio: "ignore",
          windowsHide: true,
        });
        killer.on("error", (error) => {
          stderr += `\nprocess tree cleanup failed: ${error.message}`;
        });
        const bound = setTimeout(() => killer.kill(), 5000);
        killer.once("close", () => clearTimeout(bound));
      } else {
        try {
          process.kill(-child.pid, "SIGKILL");
        } catch {
          /* Already gone. */
        }
      }
      killTimer = setTimeout(() => {
        stderr += "\nprocess tree did not close after forced termination";
        child.stdout.destroy();
        child.stderr.destroy();
        child.unref();
        finish(null, "SIGKILL");
      }, 10_000);
    };
    const stop = () => {
      if (settled || forceTimer) return;
      if (options.cooperativeCancelPath) {
        try {
          writeFileSync(options.cooperativeCancelPath, "stop");
        } catch (error) {
          stderr += `\ncannot request cooperative shutdown: ${String(error)}`;
        }
      } else if (process.platform !== "win32" && child.pid) {
        try {
          process.kill(-child.pid, "SIGTERM");
        } catch {
          /* Already gone. */
        }
      }
      forceTimer = setTimeout(forceStop, options.cooperativeCancelPath ? 20_000 : 2000);
    };
    const interrupt = () => {
      interrupted = true;
      stop();
    };
    process.once("SIGINT", interrupt);
    process.once("SIGTERM", interrupt);
    const timeout = setTimeout(() => {
      timedOut = true;
      stop();
    }, options.timeoutMs);
    const finish = (code: number | null, signal: NodeJS.Signals | null) => {
      if (settled) return;
      settled = true;
      clearTimeout(timeout);
      clearTimeout(forceTimer);
      clearTimeout(killTimer);
      process.removeListener("SIGINT", interrupt);
      process.removeListener("SIGTERM", interrupt);
      if (interrupted) {
        reject(new Error("command interrupted after process cleanup"));
        return;
      }
      resolve({
        code,
        signal,
        stdout,
        stderr,
        timedOut,
        durationMs: performance.now() - started,
      });
    };
    child.once("error", (error) => {
      stderr += `${stderr.endsWith("\n") || stderr.length === 0 ? "" : "\n"}${error.message}`;
      finish(null, null);
    });
    child.once("close", finish);
  });
}

export async function runGuardedInputCommand(
  command: string,
  args: readonly string[],
  options: { cwd: string; timeoutMs: number; env?: NodeJS.ProcessEnv; maxOutputBytes?: number },
): Promise<CommandResult> {
  if (process.platform !== "win32") throw new Error("physical input requires Windows");
  const root = await mkdtemp(join(os.tmpdir(), "nanoctl-input-owner-"));
  const configPath = join(root, "command.json");
  const cancelPath = join(root, "cancel");
  try {
    await writeFile(
      configPath,
      JSON.stringify({
        command,
        args,
        cwd: options.cwd,
        timeoutMs: options.timeoutMs,
        parentPid: process.pid,
        cancelPath,
      }),
    );
    const result = await runCommand(
      "powershell.exe",
      [
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
        join(import.meta.dir, "..", "windows_input_guard.ps1"),
        "-ConfigPath",
        configPath,
      ],
      { ...options, timeoutMs: options.timeoutMs + 20_000, cooperativeCancelPath: cancelPath },
    );
    if (result.code === 124) result.timedOut = true;
    return result;
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

export async function firstLine(
  command: string,
  args: readonly string[],
  cwd: string,
): Promise<string | null> {
  const result = await runCommand(command, args, { cwd, timeoutMs: 5_000, maxOutputBytes: 16_384 });
  if (result.code !== 0) return null;
  return (result.stdout || result.stderr).split(/\r?\n/, 1)[0] ?? null;
}

export async function environmentMetadata(cwd: string) {
  const cpus = os.cpus();
  const [rustVersion, ffmpegVersion] = await Promise.all([
    firstLine("cargo", ["--version"], cwd),
    firstLine("ffmpeg", ["-version"], cwd),
  ]);
  let model = os.hostname();
  let cpu = cpus[0]?.model ?? "unknown CPU";
  const drivers: Record<string, string> = {};
  if (process.platform === "darwin") {
    model = (await firstLine("sysctl", ["-n", "hw.model"], cwd)) ?? model;
    cpu = (await firstLine("sysctl", ["-n", "machdep.cpu.brand_string"], cwd)) ?? cpu;
    const display = await firstLine("system_profiler", ["SPDisplaysDataType"], cwd);
    drivers.display = display?.trim()
      ? display.trim()
      : "system_profiler returned no display data (headless or display-less host)";
  } else if (process.platform === "win32") {
    drivers.display = "not queried by the portable harness on Windows";
  } else {
    drivers.display = "not queried by the portable harness on this platform";
  }
  return {
    platform: process.platform,
    osVersion: `${os.type()} ${os.release()} (${os.version()})`,
    arch: process.arch,
    hardware: {
      model,
      cpu,
      logicalCpus: cpus.length,
      memoryBytes: os.totalmem(),
    },
    drivers,
    build: {
      profile: "release",
      features: [] as string[],
      rustVersion,
      bunVersion: Bun.version,
      ffmpegVersion,
    },
  };
}

export function measureInstrumentationOverhead(samples = 1_000): {
  overheadPerSampleMs: number;
  overheadSamples: number;
} {
  const values: number[] = [];
  const started = performance.now();
  for (let index = 0; index < samples; index += 1) {
    const before = performance.now();
    values.push(performance.now() - before);
  }
  const elapsed = performance.now() - started;
  return {
    overheadPerSampleMs: elapsed / samples,
    overheadSamples: samples,
  };
}

export type ResourceSample = {
  cpuPercent: number | null;
  rssPeakBytes: number | null;
  samples: number;
  boundary: string;
};

export class ProcessTreeSampler {
  private readonly rootPid: number;
  private timer: ReturnType<typeof setInterval> | null = null;
  private peakRssBytes = 0;
  private maxCpuPercent = 0;
  private samples = 0;

  constructor(rootPid: number) {
    this.rootPid = rootPid;
  }

  start(): void {
    if (process.platform === "win32" || this.timer) return;
    void this.sample();
    this.timer = setInterval(() => void this.sample(), 100);
    this.timer.unref?.();
  }

  stop(): ResourceSample {
    if (this.timer) clearInterval(this.timer);
    this.timer = null;
    if (process.platform === "win32") {
      return {
        cpuPercent: null,
        rssPeakBytes: null,
        samples: this.samples,
        boundary:
          "process-tree resource sampling is not implemented on Windows in this portable harness",
      };
    }
    return {
      cpuPercent: this.samples ? this.maxCpuPercent : null,
      rssPeakBytes: this.samples ? this.peakRssBytes : null,
      samples: this.samples,
      boundary:
        "sum of live descendant RSS and maximum observed sum of ps percent-CPU at 100 ms intervals; short-lived grandchildren can be missed",
    };
  }

  private async sample(): Promise<void> {
    if (process.platform === "win32") return;
    try {
      const output = await new Promise<string>((resolve, reject) => {
        execFile("ps", ["-eo", "pid=,ppid=,pcpu=,rss="], (error, stdout) => {
          if (error) reject(error);
          else resolve(stdout);
        });
      });
      const rows = output
        .split("\n")
        .map((line) => line.trim().split(/\s+/).map(Number))
        .filter((row) => row.length >= 4 && row.every((value) => Number.isFinite(value)));
      const children = new Map<number, number[]>();
      for (const [pid, ppid] of rows) {
        const list = children.get(ppid!) ?? [];
        list.push(pid!);
        children.set(ppid!, list);
      }
      const descendants = new Set<number>([this.rootPid]);
      const queue = [this.rootPid];
      while (queue.length) {
        const pid = queue.shift()!;
        for (const child of children.get(pid) ?? []) {
          if (!descendants.has(child)) {
            descendants.add(child);
            queue.push(child);
          }
        }
      }
      let rss = 0;
      let cpu = 0;
      for (const [pid, , percentCpu, rssKiB] of rows) {
        if (!descendants.has(pid!)) continue;
        rss += rssKiB! * 1024;
        cpu += percentCpu!;
      }
      this.samples += 1;
      this.peakRssBytes = Math.max(this.peakRssBytes, rss);
      this.maxCpuPercent = Math.max(this.maxCpuPercent, cpu);
    } catch {
      // Resource sampling is diagnostic only; never fail the benchmark for ps.
    }
  }
}
