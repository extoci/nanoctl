import { afterEach, describe, expect, test } from "bun:test";
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawnSync } from "node:child_process";

// Run the actual workflow shell. Only GitHub's API is replaced.
const workflow = Bun.YAML.parse(
  readFileSync(new URL("../.github/workflows/ci.yml", import.meta.url), "utf8"),
) as { jobs: Record<string, { steps: { id?: string; run?: string }[] }> };
const script = workflow.jobs.changes!.steps.find((step) => step.id === "detect")!.run!;
const dirs: string[] = [];
afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function detect(files: string[] | "api error", event = "pull_request", count = 1) {
  const dir = mkdtempSync(join(tmpdir(), "nanoctl-changes-"));
  dirs.push(dir);
  const output = join(dir, "output");
  writeFileSync(output, "");
  writeFileSync(join(dir, "files"), files === "api error" ? "" : files.join("\n"));
  writeFileSync(
    join(dir, "gh"),
    files === "api error" ? "#!/bin/sh\nexit 1\n" : `#!/bin/sh\ncat "${join(dir, "files")}"\n`,
  );
  chmodSync(join(dir, "gh"), 0o755);
  const result = spawnSync("bash", ["-c", script], {
    encoding: "utf8",
    env: {
      ...process.env,
      PATH: `${dir}:${process.env.PATH ?? ""}`,
      GITHUB_EVENT_NAME: event,
      GITHUB_REPOSITORY: "example/repository",
      GITHUB_OUTPUT: output,
      PR: "1",
      CHANGED_FILES: String(count),
    },
  });
  expect(result.status).toBe(0);
  return readFileSync(output, "utf8").trim();
}

describe.skipIf(process.platform === "win32")("CI change detection", () => {
  const both = "agent=true\ndesktop=true";
  test.each([
    [["apps/ios/Nanoctl/App.swift", "docs/PROTOCOL.md"], "agent=false\ndesktop=false"],
    [["apps/desktop/src/main.rs"], "agent=false\ndesktop=true"],
    [["crates/nanoctl-agent/src/main.rs", "apps/ios/project.yml"], "agent=true\ndesktop=false"],
    [["apps/ios/project.yml", "packages/protocol/src/index.ts"], both],
    [[".github/workflows/ci.yml"], both],
    [["brand-new/file.txt"], both],
  ])("%j -> %j", (files, expected) => {
    expect(detect(files)).toBe(expected);
  });

  test("runs everything on master and whenever the file list is not trustworthy", () => {
    expect(detect(["apps/ios/project.yml"], "push")).toBe(both);
    expect(detect("api error")).toBe(both);
    expect(detect([])).toBe(both);
    expect(detect(["apps/ios/project.yml"], "pull_request", 3000)).toBe(both);
  });
});

describe.skipIf(process.platform === "win32")("native pass reuse", () => {
  const steps = workflow.jobs.changes!.steps;
  const step = (id: string) => steps.find((candidate) => candidate.id === id)!.run!;

  function reuse(passed: boolean, cached: boolean, event: string, caches: string) {
    const dir = mkdtempSync(join(tmpdir(), "nanoctl-reuse-"));
    dirs.push(dir);
    const output = join(dir, "output");
    writeFileSync(output, "");
    // `caches` is a shell case body, so a test can answer differently for each cache.
    writeFileSync(join(dir, "gh"), `#!/bin/sh\ncase "$2" in ${caches} esac\n`);
    chmodSync(join(dir, "gh"), 0o755);
    const result = spawnSync("bash", ["-c", step("reuse")], {
      encoding: "utf8",
      env: {
        ...process.env,
        PATH: `${dir}:${process.env.PATH ?? ""}`,
        GITHUB_EVENT_NAME: event,
        GITHUB_REPOSITORY: "example/repository",
        GITHUB_OUTPUT: output,
        PASSED: String(passed),
        CACHED: String(cached),
      },
    });
    expect(result.status).toBe(0);
    return readFileSync(output, "utf8").trim() === "reuse=true";
  }

  test("a pull request needs only an earlier pass", () => {
    expect(reuse(true, false, "pull_request", "*) exit 1;;")).toBe(true);
    expect(reuse(false, true, "pull_request", "*) echo 1;;")).toBe(false);
  });

  test("master also needs its build caches, or it runs and saves them", () => {
    expect(reuse(true, true, "push", "*) echo 1;;")).toBe(true);
    expect(reuse(false, true, "push", "*) echo 1;;")).toBe(false);
    expect(reuse(true, false, "push", "*) echo 1;;")).toBe(false);
    expect(reuse(true, true, "push", "*-lint-*) echo 0;; *) echo 1;;")).toBe(false);
    expect(reuse(true, true, "push", "*-udp-*) echo 0;; *) echo 1;;")).toBe(false);
    expect(reuse(true, true, "push", "*) exit 1;;")).toBe(false);
  });

  test.each([
    ["passed", "apps/desktop/*", "agent=false"],
    ["desktop", "crates/*", "desktop=false"],
  ])("%s excludes only paths that change detection skips", (id, otherApp, result) => {
    const excluded = [...step(id).matchAll(/':\(exclude\)([^']+)'/g)].map((match) => match[1]!);
    for (const path of excluded) {
      const file = /\.\w+$|LICENSE$/.test(path) ? path : `${path}/file`;
      expect(detect([file]).split("\n")).toContain(result);
    }
    const ignored = script.match(/^\s*(apps\/ios\/\*.*)\) ;;$/m)![1]!.split(" | ");
    const expected = [...ignored, otherApp].map((path) => path.replace(/\/\*$/, ""));
    expect(excluded.toSorted()).toEqual(expected.toSorted());
  });
});
