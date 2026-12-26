import { afterEach, describe, expect, test } from "bun:test";
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

// Run the real script in a real repository. Only GitHub's API is replaced, and its reply still
// goes through the script's own jq filter.
const script = fileURLToPath(new URL("../.github/scripts/content-pass.sh", import.meta.url));
const dirs: string[] = [];
afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

const own = { id: 7, repository_id: 1, head_repository_id: 1 };
type Artifact = { expired: boolean; workflow_run: object | null };

function repository() {
  const dir = mkdtempSync(join(tmpdir(), "nanoctl-pass-"));
  dirs.push(dir);
  const write = (path: string, text: string) => {
    mkdirSync(join(dir, path, ".."), { recursive: true });
    writeFileSync(join(dir, path), text);
    expect(spawnSync("git", ["add", path], { cwd: dir }).status).toBe(0);
  };
  expect(spawnSync("git", ["init", "-q"], { cwd: dir }).status).toBe(0);
  write("app/main.txt", "one");
  write("docs/readme.txt", "one");
  function check(artifacts: Artifact[] | "api error", env: Record<string, string> = {}) {
    writeFileSync(join(dir, "reply"), JSON.stringify({ artifacts }));
    writeFileSync(
      join(dir, "gh"),
      artifacts === "api error"
        ? "#!/bin/sh\nexit 1\n"
        : `#!/bin/sh\n[ "$3" = --jq ] || exit 2\njq -r "$4" "${join(dir, "reply")}"\n`,
    );
    chmodSync(join(dir, "gh"), 0o755);
    const output = join(dir, "output");
    writeFileSync(output, "");
    const result = spawnSync("bash", [script, "test", ".", ":(exclude)docs"], {
      cwd: dir,
      encoding: "utf8",
      env: {
        ...process.env,
        PATH: `${dir}:${process.env.PATH ?? ""}`,
        GITHUB_EVENT_NAME: "push",
        GITHUB_REPOSITORY: "example/repository",
        GITHUB_RUN_ATTEMPT: "1",
        GITHUB_OUTPUT: output,
        ...env,
      },
    });
    expect(result.stderr).toBe("");
    expect(result.status).toBe(0);
    return Object.fromEntries(
      readFileSync(output, "utf8")
        .trim()
        .split("\n")
        .map((line) => line.split("=")),
    ) as { artifact: string; passed: string };
  }
  return { write, check };
}

describe.skipIf(process.platform === "win32" || !Bun.which("jq"))("content pass", () => {
  test("changes its key only when a file the job depends on changes", () => {
    const { write, check } = repository();
    const first = check([]).artifact;
    write("docs/readme.txt", "two");
    expect(check([]).artifact).toBe(first);
    write("app/main.txt", "two");
    const edited = check([]).artifact;
    expect(edited).not.toBe(first);
    write("app/new.txt", "");
    expect(check([]).artifact).not.toBe(edited);
  });

  test("reuses a live pass from this repository", () => {
    expect(repository().check([{ expired: false, workflow_run: own }]).passed).toBe("true");
  });

  test.each([
    ["no marker", []],
    ["an expired marker", [{ expired: true, workflow_run: own }]],
    ["a fork's marker", [{ expired: false, workflow_run: { ...own, head_repository_id: 2 } }]],
    ["a marker without a run", [{ expired: false, workflow_run: null }]],
    ["an API error", "api error"],
  ] as [string, Artifact[] | "api error"][])("runs the job for %s", (_, artifacts) => {
    expect(repository().check(artifacts).passed).toBe("false");
  });

  test("manual runs and re-runs always run the job", () => {
    const live = [{ expired: false, workflow_run: own }];
    const { check } = repository();
    expect(check(live, { GITHUB_EVENT_NAME: "workflow_dispatch" }).passed).toBe("false");
    expect(check(live, { GITHUB_RUN_ATTEMPT: "2" }).passed).toBe("false");
  });
});
