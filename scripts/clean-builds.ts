import { execFileSync } from "node:child_process";
import { existsSync, readdirSync, rmSync, statSync } from "node:fs";
import { join } from "node:path";

type Metadata = {
  build_directory?: string;
  target_directory: string;
  packages: { name: string; targets: { name: string }[] }[];
};

const DAY_MS = 24 * 60 * 60 * 1000;
const UNIT_DIRS = ["deps", "incremental", ".fingerprint", "build", "examples"];

/** Names Cargo gives our own crates' build files. Dependencies never match. */
export function ownCrateNames(metadata: Metadata[]): Set<string> {
  const names = metadata
    .flatMap((m) => m.packages)
    .flatMap((p) => [p.name, ...p.targets.map((t) => t.name)])
    // Every build script shares this name, including those of dependencies.
    .filter((name) => name !== "build-script-build");
  return new Set(names.flatMap((name) => [name, name.replaceAll("-", "_")]));
}

/** Lists our own build files last written before `cutoff`, keeping all dependencies. */
export function staleBuilds(buildDir: string, names: Set<string>, cutoff: number): string[] {
  const list = (dir: string) => (existsSync(dir) ? readdirSync(dir, { withFileTypes: true }) : []);
  const dirs = (dir: string) =>
    list(dir)
      .filter((entry) => entry.isDirectory())
      .map((entry) => join(dir, entry.name));
  // Profiles sit at the top level, or one level down for cross-compiled targets.
  const profiles = dirs(buildDir).flatMap((dir) => [dir, ...dirs(dir)]);
  return profiles
    .flatMap((profile) => UNIT_DIRS.map((unit) => join(profile, unit)))
    .flatMap((dir) => list(dir).map((entry) => ({ path: join(dir, entry.name), name: entry.name })))
    .filter(({ name }) => {
      const crate = /^(.+)-[0-9a-z]+(\.|$)/.exec(name)?.[1];
      return crate && (names.has(crate) || names.has(crate.replace(/^lib/, "")));
    })
    .map(({ path }) => path)
    .filter((path) => statSync(path).mtimeMs < cutoff);
}

if (import.meta.main) {
  const root = new URL("..", import.meta.url);
  const metadata = ["crates/nanoctl-agent", "crates/nanoctl-update", "apps/desktop"].map(
    (crate) =>
      JSON.parse(
        execFileSync(
          "cargo",
          ["metadata", "--no-deps", "--format-version=1", `--manifest-path=${crate}/Cargo.toml`],
          { cwd: root, encoding: "utf8" },
        ),
      ) as Metadata,
  );
  const buildDir = metadata[0]!.build_directory ?? metadata[0]!.target_directory;
  const stale = staleBuilds(buildDir, ownCrateNames(metadata), Date.now() - 3 * DAY_MS);
  for (const path of stale) rmSync(path, { recursive: true, force: true });
  console.log(`Removed ${stale.length} old nanoctl build entries from ${buildDir}`);
}
