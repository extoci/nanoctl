import { afterEach, describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, utimesSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, relative } from "node:path";
import { ownCrateNames, staleBuilds } from "./clean-builds";

const dirs: string[] = [];
afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

const names = ownCrateNames([
  {
    target_directory: "",
    packages: [
      {
        name: "nanoctl-agent",
        targets: [{ name: "nanoctl" }, { name: "media_bench" }, { name: "build-script-build" }],
      },
      { name: "nanoctl-update", targets: [{ name: "nanoctl_update" }] },
    ],
  },
]);

function stale(entries: Record<string, number>) {
  const root = mkdtempSync(join(tmpdir(), "nanoctl-builds-"));
  dirs.push(root);
  for (const [path, mtime] of Object.entries(entries)) {
    mkdirSync(join(root, path), { recursive: true });
    utimesSync(join(root, path), mtime, mtime);
  }
  return staleBuilds(root, names, 1_000_000)
    .map((path) => relative(root, path).replaceAll("\\", "/"))
    .sort();
}

describe("shared Cargo build cleanup", () => {
  test("removes only our own old builds", () => {
    expect(
      stale({
        "debug/deps/nanoctl-8e27dff96a10e2f6": 10,
        "debug/deps/libnanoctl_update-8e27dff96a10e2f6.rlib": 10,
        "debug/incremental/media_bench-1abc2def": 10,
        "x86_64-pc-windows-msvc/debug/.fingerprint/nanoctl-agent-8e27dff96a10e2f6": 10,
        // Recent, so another worktree may still be using it.
        "debug/deps/nanoctl-1111111111111111": 2_000,
        // Dependencies are the reason the directory is shared.
        "debug/deps/libtokio-8e27dff96a10e2f6.rlib": 10,
        "debug/build/ring-8e27dff96a10e2f6": 10,
        "debug/deps/build_script_build-8e27dff96a10e2f6": 10,
      }),
    ).toEqual([
      "debug/deps/libnanoctl_update-8e27dff96a10e2f6.rlib",
      "debug/deps/nanoctl-8e27dff96a10e2f6",
      "debug/incremental/media_bench-1abc2def",
      "x86_64-pc-windows-msvc/debug/.fingerprint/nanoctl-agent-8e27dff96a10e2f6",
    ]);
  });

  test("does nothing before the first build", () => {
    expect(staleBuilds(join(tmpdir(), "nanoctl-missing-build-dir"), names, 1)).toEqual([]);
  });
});

test("every workflow that runs cargo keeps build files where its cache can save them", () => {
  const dir = new URL("../.github/workflows/", import.meta.url);
  const cargo = readdirSync(dir).filter((file) =>
    /\bcargo (build|test|clippy|check|fuzz|run)\b/.test(readFileSync(new URL(file, dir), "utf8")),
  );
  expect(cargo).toContain("ci.yml");
  for (const file of cargo) {
    const workflow = Bun.YAML.parse(readFileSync(new URL(file, dir), "utf8")) as {
      env?: Record<string, string>;
    };
    expect([file, workflow.env?.CARGO_BUILD_BUILD_DIR]).toEqual([file, "{workspace-root}/target"]);
  }
});
