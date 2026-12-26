import { afterAll, describe, expect, setDefaultTimeout, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync, writeFileSync, chmodSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

// Run the actual workflow shell. Only GitHub's API is replaced; ancestry is
// evaluated by git against real commits, including divergent stacked branches.
const workflow = readFileSync(
  new URL("../.github/workflows/ci.yml", import.meta.url),
  "utf8",
).replaceAll("\r\n", "\n");
const job = workflow.split("  branch-freshness:\n")[1]!.split("\n  checks:")[0]!;
const shell = job.split("        run: |\n")[1]!.replace(/^          /gm, "");
const describeUnix = describe.skipIf(process.platform === "win32");
const dirs: string[] = [];
// Every test has its own repository and mostly waits for git and the workflow shell,
// so they run concurrently. Clean up once at the end: another test may still be running.
setDefaultTimeout(60_000);
afterAll(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

type Options = {
  fail?: string;
  moveMaster?: string;
  moveParent?: string;
  failRecheck?: boolean;
  postFails?: boolean;
};

async function spawn(command: string[], cwd: string, env = process.env) {
  const child = Bun.spawn(command, { cwd, env, stdout: "pipe", stderr: "pipe" });
  const [status, stdout, stderr] = await Promise.all([
    child.exited,
    child.stdout.text(),
    child.stderr.text(),
  ]);
  return { status, stdout, stderr };
}

async function fixture() {
  const dir = mkdtempSync(join(tmpdir(), "nanoctl-freshness-"));
  dirs.push(dir);
  async function git(...args: string[]) {
    const result = await spawn(["git", ...args], dir);
    if (result.status !== 0) throw new Error(result.stderr);
    return result.stdout.trim();
  }
  await git("init", "-q");
  await git("config", "user.name", "Freshness fixture");
  await git("config", "user.email", "fixture@example.invalid");
  const tree = await git("mktree");
  let sequence = 0;
  function commit(parent?: string) {
    return git(
      "commit-tree",
      tree,
      "-m",
      `commit ${sequence++}`,
      ...(parent ? ["-p", parent] : []),
    );
  }
  const root = await commit();
  const parent = await commit(root);
  const child = await commit(parent);
  const movedMaster = await commit(root);
  const movedParent = await commit(parent);
  await git("update-ref", "refs/heads/master", root);
  await git("update-ref", "refs/heads/parent", parent);
  writeFileSync(join(dir, "workflow.sh"), shell);
  writeFileSync(
    join(dir, "gh"),
    `#!/usr/bin/env bun
const fs = require("node:fs");
const { spawnSync } = require("node:child_process");
const cfg = JSON.parse(fs.readFileSync(process.env.FIXTURE, "utf8"));
const args = process.argv.slice(2);
const git = (...args) => {
  const r = spawnSync("git", args, { cwd: cfg.dir, encoding: "utf8" });
  if (r.status !== 0) process.exit(1);
  return r.stdout.trim();
};
if (args[0] === "pr") {
  if (cfg.fail === "list") process.exit(1);
  const limit = Number(args[args.indexOf("--limit") + 1]);
  const prs = cfg.prs.slice(0, limit);
  if (prs.length >= 1000) process.exit(1);
  for (const pr of prs) if (!pr.isCrossRepository)
    console.log(pr.baseRefName + "\\t" + pr.headRefOid);
  process.exit(0);
}
const route = args[1];
if (cfg.fail && route.includes(cfg.fail)) process.exit(1);
const branch = route.split("/branches/")[1];
if (branch) {
  const countPath = cfg.dir + "/reads-" + branch;
  const reads = fs.existsSync(countPath) ? Number(fs.readFileSync(countPath, "utf8")) : 0;
  fs.writeFileSync(countPath, String(reads + 1));
  if (cfg.failRecheck && reads > 0) process.exit(1);
  console.log(git("rev-parse", "refs/heads/" + branch));
} else if (route.includes("/compare/")) {
  const [base, head] = route.split("/compare/")[1].split("...");
  const ancestor = (a, b) => spawnSync("git", ["merge-base", "--is-ancestor", a, b], { cwd: cfg.dir }).status === 0;
  console.log(base === head ? "identical" : ancestor(base, head) ? "ahead" : ancestor(head, base) ? "behind" : "diverged");
  if (cfg.moveMaster) git("update-ref", "refs/heads/master", cfg.moveMaster);
  if (cfg.moveParent) git("update-ref", "refs/heads/parent", cfg.moveParent);
} else if (route.includes("/statuses/")) {
  if (cfg.postFails) process.exit(1);
  const fields = Object.fromEntries(args.filter((_, i) => args[i - 1] === "-f").map(x => {
    const i = x.indexOf("="); return [x.slice(0, i), x.slice(i + 1)];
  }));
  fs.appendFileSync(cfg.dir + "/statuses", JSON.stringify({ head: route.split("/statuses/")[1], ...fields }) + "\\n");
} else { throw new Error("Unexpected API route: " + route); }
`,
  );
  chmodSync(join(dir, "gh"), 0o755);
  async function run(
    event: "pull_request" | "push",
    base = "parent",
    head = child,
    options: Options = {},
    prs = [{ baseRefName: base, headRefOid: head, isCrossRepository: false }],
  ) {
    const config = join(dir, "config.json");
    writeFileSync(config, JSON.stringify({ dir, prs, ...options }));
    const result = await spawn(["bash", join(dir, "workflow.sh")], dir, {
      ...process.env,
      PATH: `${dir}:${process.env.PATH}`,
      FIXTURE: config,
      GITHUB_REPOSITORY: "fixture/repo",
      GITHUB_EVENT_NAME: event,
      BASE_REF: base,
      HEAD_SHA: head,
    });
    const statuses = (() => {
      try {
        return readFileSync(join(dir, "statuses"), "utf8")
          .trim()
          .split("\n")
          .filter(Boolean)
          .map((line) => JSON.parse(line) as { state: string; head: string });
      } catch {
        return [];
      }
    })();
    return { ...result, statuses };
  }
  return { git, root, parent, child, movedMaster, movedParent, run };
}

test("extracts branch-freshness workflow shell regardless of line endings", () => {
  expect(shell.length).toBeGreaterThan(0);
  expect(shell).not.toContain("\r");
});

describeUnix("branch-freshness workflow shell", () => {
  for (const event of ["pull_request", "push"] as const) {
    test.concurrent.each(["master", "parent"])(
      `${event} accepts a head containing current %s and master`,
      async (base) => {
        const f = await fixture();
        const result = await f.run(event, base);
        expect(result.status).toBe(0);
        expect(result.statuses.map((s) => s.state)).toEqual(["success"]);
      },
    );

    test.concurrent(`${event} accepts a head identical to master`, async () => {
      const f = await fixture();
      expect((await f.run(event, "master", f.root)).statuses.map((s) => s.state)).toEqual([
        "success",
      ]);
    });

    test.concurrent(`${event} rejects parent and child that both miss current master`, async () => {
      const f = await fixture();
      await f.git("update-ref", "refs/heads/master", f.movedMaster);
      const result = await f.run(event);
      expect(result.status === 0).toBe(event === "push");
      expect(result.statuses.map((s) => s.state)).toEqual(["failure"]);
    });

    test.concurrent(`${event} rejects a child that contains master but misses its latest parent`, async () => {
      const f = await fixture();
      await f.git("update-ref", "refs/heads/parent", f.movedParent);
      const result = await f.run(event);
      expect(result.status === 0).toBe(event === "push");
      expect(result.statuses.map((s) => s.state)).toEqual(["failure"]);
    });

    test.concurrent.each(["branches/master", "branches/parent", "compare/"])(
      `${event} replaces old success with error when %s fails`,
      async (fail) => {
        const f = await fixture();
        const result = await f.run(event, "parent", f.child, { fail });
        expect(result.status).not.toBe(0);
        expect(result.statuses.map((s) => s.state)).toEqual(["error"]);
      },
    );

    test.concurrent.each(["moveMaster", "moveParent"] as const)(
      `${event} rejects tips that move during comparison: %s`,
      async (tip) => {
        const f = await fixture();
        const result = await f.run(event, "parent", f.child, {
          [tip]: tip === "moveMaster" ? f.movedMaster : f.movedParent,
        });
        expect(result.status === 0).toBe(event === "push");
        expect(result.statuses.map((s) => s.state)).toEqual(["failure"]);
      },
    );

    test.concurrent(`${event} does not hide a failed status write`, async () => {
      const f = await fixture();
      expect((await f.run(event, "parent", f.child, { postFails: true })).status).not.toBe(0);
    });

    test.concurrent(`${event} replaces old success with error if tip revalidation fails`, async () => {
      const f = await fixture();
      expect(
        (await f.run(event, "parent", f.child, { failRecheck: true })).statuses.map((s) => s.state),
      ).toEqual(["error"]);
    });
  }

  test.concurrent("master push checks PR 101 and skips forks", async () => {
    const f = await fixture();
    const prs = Array.from({ length: 99 }, () => ({
      baseRefName: "master",
      headRefOid: f.child,
      isCrossRepository: true,
    }));
    prs.push({ baseRefName: "master", headRefOid: f.child, isCrossRepository: false });
    prs.push({ baseRefName: "parent", headRefOid: f.root, isCrossRepository: false });
    prs.push({ baseRefName: "master", headRefOid: f.root, isCrossRepository: true });
    const result = await f.run("push", "master", f.child, {}, prs);
    expect(result.status).toBe(0);
    expect(result.statuses).toHaveLength(2);
    expect(result.statuses.at(-1)?.state).toBe("failure");
  }, 60_000);

  test.concurrent.each(["list", "cap"])(
    "master push fails explicitly at the scan boundary: %s",
    async (failure) => {
      const f = await fixture();
      const prs = Array.from({ length: 1000 }, () => ({
        baseRefName: "master",
        headRefOid: f.child,
        isCrossRepository: false,
      }));
      const result = await f.run(
        "push",
        "master",
        f.child,
        { fail: failure === "list" ? "list" : undefined },
        prs,
      );
      expect(result.status).not.toBe(0);
      expect(result.statuses).toEqual([]);
    },
  );
});
