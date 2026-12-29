import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync } from "node:fs";
import { mkdir, readdir, readFile, rename, rm, stat, utimes } from "node:fs/promises";
import { homedir } from "node:os";
import { dirname, join } from "node:path";
import { cargoTargetPaths } from "./clean.ts";

// A new worktree has no Rust build files, so its first build compiles every dependency again. This
// keeps one copy of the compiled dependencies outside the repository and puts it into worktrees that
// have none yet.
//
// Worktrees must not share one build directory instead. Cargo judges our own crates by file times, so
// it could take the program another worktree built for this one's. Our own crates are therefore never
// kept, and Cargo still checks everything else and compiles again whatever does not match.

const defaultStore = join(
  process.env.XDG_CACHE_HOME || join(homedir(), ".cache"),
  "nanoctl",
  "cargo-target",
);

// Branches differ in their lockfiles, so keep the latest two per crate.
const kept = 2;

function copy(from: string, to: string): boolean {
  // Cargo compares file times, which both forms keep. Where the disk can share blocks, the copy is
  // instant and takes no space.
  const flags = process.platform === "darwin" ? ["-Rpc"] : ["-a", "--reflink=auto"];
  return spawnSync("cp", [...flags, from, to], { stdio: "ignore" }).status === 0;
}

async function names(path: string): Promise<string[]> {
  return existsSync(path) ? await readdir(path) : [];
}

/** The folders Cargo builds into: `debug`, `release` and the same below a target like `x86_64-…`. */
async function profiles(target: string): Promise<string[]> {
  const found: string[] = [];
  for (const name of await names(target)) {
    if (existsSync(join(target, name, ".fingerprint"))) found.push(name);
    else if (name.includes("-")) {
      for (const child of await names(join(target, name))) {
        if (existsSync(join(target, name, child, ".fingerprint"))) found.push(join(name, child));
      }
    }
  }
  return found;
}

/** Remove what belongs to the crates in this repository. Everything else comes from the lockfile. */
async function dropOwnCrates(profile: string): Promise<void> {
  const own = (await names(join(profile, ".fingerprint"))).filter((name) =>
    name.startsWith("nanoctl"),
  );
  const hashes = new Set(own.map((name) => name.slice(name.lastIndexOf("-") + 1)));
  const remove = (await readdir(profile))
    .filter((name) => ![".fingerprint", "build", "deps", ".cargo-lock"].includes(name))
    .map((name) => join(profile, name));
  for (const folder of [".fingerprint", "build", "deps"]) {
    for (const name of await names(join(profile, folder))) {
      const hash = /-([0-9a-f]{16})(\.|$)/.exec(name)?.[1];
      if (/^(lib)?nanoctl/.test(name) || (hash && hashes.has(hash))) {
        remove.push(join(profile, folder, name));
      }
    }
  }
  await Promise.all(remove.map((path) => rm(path, { recursive: true, force: true })));
}

async function entryName(crate: string): Promise<string> {
  const rustc = spawnSync("rustc", ["-vV"], { cwd: crate, encoding: "utf8" });
  if (rustc.status !== 0) throw new Error("rustc is not available");
  return createHash("sha256")
    .update(rustc.stdout)
    .update(await readFile(join(crate, "Cargo.lock")))
    .digest("hex")
    .slice(0, 16);
}

/** Saved copies for one crate, latest first. Names with a dot are still being written. */
async function entries(folder: string): Promise<string[]> {
  const found = (await names(folder)).filter((name) => !name.includes("."));
  const times = new Map<string, number>();
  for (const name of found) times.set(name, (await stat(join(folder, name))).mtimeMs);
  return found.sort((a, b) => times.get(b)! - times.get(a)!);
}

/** Give a worktree without build files the best saved copy. Returns whether it did. */
export async function restore(root: string, targetPath: string, store = defaultStore) {
  const target = join(root, targetPath);
  if (existsSync(target)) return false;
  const folder = join(store, targetPath.replaceAll("/", "-"));
  const saved = await entries(folder);
  const exact = await entryName(dirname(target));
  // Another lockfile usually still shares most dependencies.
  const best = saved.includes(exact) ? exact : saved[0];
  if (!best) return false;
  const incoming = `${target}.${process.pid}`;
  try {
    if (!copy(join(folder, best), incoming)) return false;
    await rename(incoming, target);
    return true;
  } catch {
    return false;
  } finally {
    await rm(incoming, { recursive: true, force: true });
  }
}

/** Keep the dependencies this worktree compiled, unless the store has them already. */
export async function save(root: string, targetPath: string, store = defaultStore) {
  const target = join(root, targetPath);
  const folder = join(store, targetPath.replaceAll("/", "-"));
  const entry = join(folder, await entryName(dirname(target)));
  let added = false;
  for (const profile of await profiles(target)) {
    if (existsSync(join(entry, profile))) continue;
    const incoming = `${entry}.${process.pid}`;
    try {
      await mkdir(incoming, { recursive: true });
      if (!copy(join(target, profile), join(incoming, "profile"))) continue;
      await dropOwnCrates(join(incoming, "profile"));
      await mkdir(dirname(join(entry, profile)), { recursive: true });
      await rename(join(incoming, "profile"), join(entry, profile));
      added = true;
    } catch (error) {
      // Another worktree may have saved the same thing first.
      if (!existsSync(join(entry, profile))) throw error;
    } finally {
      await rm(incoming, { recursive: true, force: true });
    }
  }
  if (added) {
    await utimes(entry, new Date(), new Date());
    for (const old of (await entries(folder)).slice(kept)) {
      await rm(join(folder, old), { recursive: true, force: true });
    }
  }
  return added;
}

if (import.meta.main) {
  const root = join(import.meta.dir, "..");
  const saving = process.argv.includes("--save");
  for (const targetPath of cargoTargetPaths) {
    const start = performance.now();
    if (!(await (saving ? save : restore)(root, targetPath))) continue;
    const seconds = ((performance.now() - start) / 1000).toFixed(1);
    console.log(`${saving ? "Saved" : "Restored"} ${targetPath} in ${seconds} s`);
  }
}
