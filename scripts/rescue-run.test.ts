import { afterEach, describe, expect, test } from "bun:test";
import { chmodSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

// Run the real script. Only GitHub's replies are replaced, and they still go through the script's
// own jq filters.
const script = fileURLToPath(new URL("../.github/scripts/rescue-run.sh", import.meta.url));
const dirs: string[] = [];
afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

const dropped = "The job was not acquired by Runner of type hosted even after multiple attempts";
const superseded = "Canceling since a higher priority waiting request exists";
const passed = { id: 1, conclusion: "success", steps: [{}] };
const neverStarted = { id: 2, conclusion: "cancelled", steps: [] };
const reallyFailed = { id: 3, conclusion: "failure", steps: [{}] };

function rescue({
  jobs = [passed, neverStarted] as object[],
  message = dropped,
  tip = [{ ref: "refs/heads/topic", object: { sha: "abc" } }] as object[],
  runs = [{ id: 7 }],
  pulls = [{ state: "open" }],
  queued = 4,
  env = {} as Record<string, string>,
}) {
  const dir = mkdtempSync(join(tmpdir(), "nanoctl-rescue-"));
  dirs.push(dir);
  const reply = (name: string, body: unknown) =>
    writeFileSync(join(dir, `${name}.json`), JSON.stringify(body));
  reply("jobs", { jobs });
  reply("annotations", [{ message: "Longer queue times" }, { message }]);
  reply("refs", tip);
  reply("runs", { workflow_runs: runs });
  reply("pulls", pulls);
  reply("queued", { total_count: queued });
  writeFileSync(
    join(dir, "gh"),
    `#!/bin/bash
if [ "$1 $2" = "run rerun" ]; then echo "RERUN \${*:3}"; exit; fi
case "$*" in
  */jobs*) reply=jobs ;; */annotations*) reply=annotations ;;
  */matching-refs/*) reply=refs ;; */workflows/*) reply=runs ;;
  */pulls*) reply=pulls ;; *status=queued*) reply=queued ;; *) exit 2 ;;
esac
while [ "$1" != --jq ]; do shift; done
jq -r "$2" "${dir}/$reply.json"
`,
  );
  chmodSync(join(dir, "gh"), 0o755);
  const result = spawnSync("bash", [script], {
    encoding: "utf8",
    env: {
      ...process.env,
      PATH: `${dir}:${process.env.PATH ?? ""}`,
      GITHUB_REPOSITORY: "example/repository",
      RUN_ID: "7",
      RUN_ATTEMPT: "1",
      RUN_EVENT: "pull_request",
      WORKFLOW_ID: "5",
      WORKFLOW_NAME: "ci",
      HEAD_BRANCH: "topic",
      HEAD_SHA: "abc",
      CONCLUSION: "failure",
      ...env,
    },
  });
  expect(result.stderr).toBe("");
  expect(result.status).toBe(0);
  return result.stdout.match(/^RERUN .*$/m)?.[0];
}

describe.skipIf(process.platform === "win32" || !Bun.which("jq"))("CI rescue", () => {
  test("re-runs only the jobs GitHub never started", () => {
    expect(rescue({})).toBe("RERUN -R example/repository 7 --failed");
  });

  test("leaves real failures alone, even next to a dropped job", () => {
    expect(rescue({ jobs: [reallyFailed] })).toBeUndefined();
    expect(rescue({ jobs: [neverStarted, reallyFailed] })).toBeUndefined();
  });

  test("leaves a run alone when a newer push cancelled it", () => {
    expect(rescue({ message: superseded, env: { CONCLUSION: "cancelled" } })).toBeUndefined();
  });

  test("leaves a run alone when its commit is not the branch tip", () => {
    const at = (name: string, sha: string) => ({ ref: `refs/heads/${name}`, object: { sha } });
    expect(rescue({ tip: [at("topic", "def")] })).toBeUndefined();
    expect(rescue({ tip: [] })).toBeUndefined();
    // The lookup also returns branches that merely start with the same name.
    expect(rescue({ tip: [at("topic-2", "abc")] })).toBeUndefined();
  });

  test("leaves a run alone when a newer run tests the same commit", () => {
    expect(rescue({ runs: [{ id: 7 }, { id: 8 }] })).toBeUndefined();
  });

  test("re-runs a run at most once", () => {
    expect(rescue({ env: { RUN_ATTEMPT: "2" } })).toBeUndefined();
  });

  test("adds nothing to a queue that is already long", () => {
    expect(rescue({ queued: 5 })).toBeUndefined();
  });

  test("ignores closed pull requests, but not pushes", () => {
    expect(rescue({ pulls: [{ state: "closed" }] })).toBeUndefined();
    expect(rescue({ pulls: [], env: { RUN_EVENT: "push" } })).toBeDefined();
  });

  test("still re-runs a cancelled master ci run once, in full", () => {
    const env = { CONCLUSION: "cancelled", HEAD_BRANCH: "master" };
    const full = "RERUN -R example/repository 7";
    expect(rescue({ message: superseded, env })).toBe(full);
    expect(rescue({ message: superseded, env: { ...env, RUN_ATTEMPT: "2" } })).toBeUndefined();
    const ios = { ...env, WORKFLOW_NAME: "iOS prototype" };
    expect(rescue({ message: superseded, env: ios })).toBeUndefined();
  });
});
