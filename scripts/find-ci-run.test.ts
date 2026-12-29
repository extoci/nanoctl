import { afterEach, describe, expect, test } from "bun:test";
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

// Run the real script. Only GitHub's replies are replaced, and they still go through the script's
// own jq filters. Waiting is skipped.
const script = fileURLToPath(new URL("../.github/scripts/find-ci-run.sh", import.meta.url));
const dirs: string[] = [];
afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

const passed = { name: "checks", conclusion: "success", steps: [{}] };
const neverStarted = { name: "app-macos", conclusion: "cancelled", steps: [] };
const downstream = { name: "release-candidate", conclusion: "skipped", steps: [] };
const reallyFailed = { name: "agent", conclusion: "failure", steps: [{}] };

const run = (conclusion: string | null, attempt = 1) => ({
  id: 7,
  head_branch: "master",
  status: conclusion ? "completed" : "in_progress",
  conclusion,
  run_attempt: attempt,
  created_at: "2026-12-28T00:00:00Z",
  html_url: "https://example.com/7",
});

/** `states` is what GitHub reports on each look. The last one repeats. */
function find(
  states: (ReturnType<typeof run> | undefined)[],
  { jobs = [passed, neverStarted, downstream] as object[], rerun = "exit 0" } = {},
) {
  const dir = mkdtempSync(join(tmpdir(), "nanoctl-find-ci-"));
  dirs.push(dir);
  states.forEach((state, index) =>
    writeFileSync(
      join(dir, `runs-${index}.json`),
      JSON.stringify({ workflow_runs: state ? [state] : [] }),
    ),
  );
  writeFileSync(join(dir, "jobs.json"), JSON.stringify({ jobs }));
  writeFileSync(join(dir, "look"), "0");
  writeFileSync(join(dir, "output"), "");
  const tool = (name: string, body: string) => {
    writeFileSync(join(dir, name), `#!/bin/bash\n${body}\n`);
    chmodSync(join(dir, name), 0o755);
  };
  tool("sleep", `look=$(<"${dir}/look"); echo $((look + 1)) >"${dir}/look"`);
  tool(
    "gh",
    `if [ "$1 $2" = "run rerun" ]; then echo "RERUN \${*:5}"; ${rerun}; fi
look=$(<"${dir}/look"); [ "$look" -lt ${states.length} ] || look=${states.length - 1}
case "$*" in */jobs*) reply=jobs ;; *) reply=runs-$look ;; esac
while [ "$1" != --jq ]; do shift; done
jq -r "$2" "${dir}/$reply.json"`,
  );
  const result = spawnSync("bash", [script], {
    encoding: "utf8",
    env: {
      ...process.env,
      PATH: `${dir}:${process.env.PATH ?? ""}`,
      GITHUB_REPOSITORY: "example/repository",
      GITHUB_SHA: "abc",
      GITHUB_OUTPUT: join(dir, "output"),
    },
  });
  return {
    ok: result.status === 0,
    output: readFileSync(join(dir, "output"), "utf8").trim(),
    reruns: result.stdout.match(/^RERUN .*$/gm) ?? [],
    error: result.stderr,
  };
}

describe.skipIf(process.platform === "win32" || !Bun.which("jq"))("release CI lookup", () => {
  test("waits for a run that is missing or still going", () => {
    expect(find([undefined, run(null), run("success")])).toEqual({
      ok: true,
      output: "run_id=7",
      reruns: [],
      error: "",
    });
  });

  test("re-runs only the jobs GitHub never started, then uses the result", () => {
    const result = find([run("failure"), run(null, 2), run("success", 2)]);
    expect(result).toMatchObject({ ok: true, output: "run_id=7", reruns: ["RERUN 7 --failed"] });
  });

  test("keeps waiting when ci-rescue started the re-run first", () => {
    const states = [run("failure"), run(null, 2), run("success", 2)];
    expect(find(states, { rerun: "exit 1" })).toMatchObject({ ok: true, output: "run_id=7" });
  });

  test("fails at once when a job really failed, even next to one that never started", () => {
    const result = find([run("failure")], { jobs: [neverStarted, reallyFailed] });
    expect(result).toMatchObject({ ok: false, output: "", reruns: [] });
    expect(result.error).toContain("failed in: agent");
  });

  test("gives up after three attempts or when GitHub keeps refusing", () => {
    expect(find([run("failure", 3)])).toMatchObject({ ok: false, output: "", reruns: [] });
    const refused = find([run("failure")], { rerun: "exit 1" });
    expect(refused).toMatchObject({ ok: false, output: "" });
    expect(refused.reruns).toHaveLength(4);
  });

  test("still re-runs a cancelled run once, in full", () => {
    const states = [run("cancelled"), run(null, 2), run("success", 2)];
    expect(find(states)).toMatchObject({ ok: true, reruns: ["RERUN 7"] });
    expect(find([run("cancelled")])).toMatchObject({ ok: false, output: "" });
  });
});
