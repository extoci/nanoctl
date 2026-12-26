import { expect, test } from "bun:test";
import { existsSync } from "node:fs";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { cargoTargetPaths, clean } from "./clean";

test("clean covers the build directory of every crate in the repository", () => {
  const manifests = Bun.spawnSync(["git", "ls-files", "*Cargo.toml"], {
    cwd: join(import.meta.dir, ".."),
  });
  expect(manifests.exitCode).toBe(0);
  const targets = manifests.stdout
    .toString()
    .trim()
    .split("\n")
    .filter((path) => !path.includes("/vendor/"))
    .map((path) => `${dirname(path)}/target`);
  expect(targets.sort()).toEqual([...cargoTargetPaths].sort());
});

test("clean removes build output and keeps source files", async () => {
  const root = await mkdtemp(join(tmpdir(), "nanoctl-clean-test-"));
  try {
    for (const target of cargoTargetPaths) {
      await mkdir(join(root, target, "debug"), { recursive: true });
      await writeFile(join(root, dirname(target), "Cargo.toml"), "");
    }
    await clean(root);
    for (const target of cargoTargetPaths) {
      expect(existsSync(join(root, target))).toBe(false);
      expect(existsSync(join(root, dirname(target), "Cargo.toml"))).toBe(true);
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});
