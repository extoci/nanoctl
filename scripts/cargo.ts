import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { join } from "node:path";
import { restore, save } from "./warm.ts";

const args = process.argv.slice(2);
if (args.length === 0) throw new Error("usage: bun scripts/cargo.ts <cargo arguments>");
const separator = args.indexOf("--");
const cargoArgs =
  separator === -1
    ? [...args, "--manifest-path", "crates/nanoctl-agent/Cargo.toml"]
    : [
        ...args.slice(0, separator),
        "--manifest-path",
        "crates/nanoctl-agent/Cargo.toml",
        ...args.slice(separator),
      ];

const cargoHome = process.env.CARGO_HOME;
const cargoFromHome = cargoHome
  ? join(cargoHome, "bin", process.platform === "win32" ? "cargo.exe" : "cargo")
  : undefined;
const cargo = cargoFromHome && existsSync(cargoFromHome) ? cargoFromHome : "cargo";

// CI has its own cache, and a custom build directory is somebody else's choice.
const warms = process.platform !== "win32" && !process.env.CI && !process.env.CARGO_TARGET_DIR;
const root = join(import.meta.dir, "..");
const target = "crates/nanoctl-agent/target";
const optional = (error: unknown) => {
  console.warn(`Continuing without the shared build cache: ${error}`);
  return false;
};
if (warms && (await restore(root, target).catch(optional))) {
  console.log("Started from the dependencies another worktree compiled.");
}

const subprocess = spawn(cargo, cargoArgs, {
  cwd: new URL("..", import.meta.url).pathname,
  // Bun 1.3 on Windows cannot launch Rust's rustup proxy executables directly even when the
  // absolute path exists. Route that platform through ComSpec; other platforms stay direct.
  shell: process.platform === "win32",
  env: {
    ...process.env,
    // Some development shells expose `cc` as a cross-target wrapper. Prefer the conventional
    // compiler name for crates that build portable C/assembly sources.
    ...(process.platform === "linux" && !process.env.CC ? { CC: "gcc" } : {}),
  },
  stdio: "inherit",
});

const exitCode = await new Promise<number>((resolve, reject) => {
  subprocess.once("error", reject);
  subprocess.once("exit", (code, signal) => {
    if (signal) {
      reject(new Error(`cargo terminated by ${signal}`));
      return;
    }
    resolve(code ?? 1);
  });
});
// Only complete builds are worth keeping. `cargo check` leaves most of the work undone.
if (warms && exitCode === 0 && ["build", "test"].includes(args[0]!)) {
  await save(root, target).catch(optional);
}
process.exit(exitCode);
