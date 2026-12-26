import { rm } from "node:fs/promises";
import { join } from "node:path";

// The crates are separate Cargo workspaces, so each one has its own build directory.
export const cargoTargetPaths = [
  "apps/desktop/target",
  "crates/nanoctl-agent/fuzz/target",
  "crates/nanoctl-agent/target",
  "crates/nanoctl-update/target",
];

const generatedPaths = [
  ...cargoTargetPaths,
  "packages/protocol/dist",
  "target",
  "coverage",
  "playwright-report",
  "test-results",
];

export async function clean(root: string): Promise<void> {
  await Promise.all(
    generatedPaths.map(async (path) => {
      await rm(join(root, path), { recursive: true, force: true });
    }),
  );
}

if (import.meta.main) await clean(join(import.meta.dir, ".."));
