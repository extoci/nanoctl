import { afterEach, describe, expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync, writeFileSync, chmodSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawnSync } from "node:child_process";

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
afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

type Options = {
  fail?: string;
  moveMaster?: string;
  moveParent?: string;
  failRecheck?: boolean;
  postFails?: boolean;
};

function fixture() {
  const dir = mkdtempSync(join(tmpdir(), "nanoctl-freshness-"));
  dirs.push(dir);
  function git(...args: string[]) {
    const result = spawnSync("git", args, { cwd: dir, encoding: "utf8" });
    if (result.status !== 0) throw new Error(result.stderr);
    return result.stdout.trim();
  }
  git("init", "-q");
  git("config", "user.name", "Freshness fixture");
  git("config", "user.email", "fixture@example.invalid");
  const tree = git("mktree");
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
  const root = commit();
  const parent = commit(root);
  const child = commit(parent);
  const movedMaster = commit(root);
  const movedParent = commit(parent);
  git("update-ref", "refs/heads/master", root);
  git("update-ref", "refs/heads/parent", parent);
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
  function run(
    event: "pull_request" | "push",
    base = "parent",
    head = child,
    options: Options = {},
    prs = [{ baseRefName: base, headRefOid: head, isCrossRepository: false }],
  ) {
    const config = join(dir, "config.json");
    writeFileSync(config, JSON.stringify({ dir, prs, ...options }));
    const result = spawnSync("bash", [join(dir, "workflow.sh")], {
      cwd: dir,
      encoding: "utf8",
      env: {
        ...process.env,
        PATH: `${dir}:${process.env.PATH}`,
        FIXTURE: config,
        GITHUB_REPOSITORY: "fixture/repo",
        GITHUB_EVENT_NAME: event,
        BASE_REF: base,
        HEAD_SHA: head,
      },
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
    test.each(["master", "parent"])(
      `${event} accepts a head containing current %s and master`,
      (base) => {
        const f = fixture();
        const result = f.run(event, base);
        expect(result.status).toBe(0);
        expect(result.statuses.map((s) => s.state)).toEqual(["success"]);
      },
    );

    test(`${event} accepts a head identical to master`, () => {
      const f = fixture();
      expect(f.run(event, "master", f.root).statuses.map((s) => s.state)).toEqual(["success"]);
    });

    test(`${event} rejects parent and child that both miss current master`, () => {
      const f = fixture();
      f.git("update-ref", "refs/heads/master", f.movedMaster);
      const result = f.run(event);
      expect(result.status === 0).toBe(event === "push");
      expect(result.statuses.map((s) => s.state)).toEqual(["failure"]);
    });

    test(`${event} rejects a child that contains master but misses its latest parent`, () => {
      const f = fixture();
      f.git("update-ref", "refs/heads/parent", f.movedParent);
      const result = f.run(event);
      expect(result.status === 0).toBe(event === "push");
      expect(result.statuses.map((s) => s.state)).toEqual(["failure"]);
    });

    test.each(["branches/master", "branches/parent", "compare/"])(
      `${event} replaces old success with error when %s fails`,
      (fail) => {
        const f = fixture();
        const result = f.run(event, "parent", f.child, { fail });
        expect(result.status).not.toBe(0);
        expect(result.statuses.map((s) => s.state)).toEqual(["error"]);
      },
    );

    test.each(["moveMaster", "moveParent"] as const)(
      `${event} rejects tips that move during comparison: %s`,
      (tip) => {
        const f = fixture();
        const result = f.run(event, "parent", f.child, {
          [tip]: tip === "moveMaster" ? f.movedMaster : f.movedParent,
        });
        expect(result.status === 0).toBe(event === "push");
        expect(result.statuses.map((s) => s.state)).toEqual(["failure"]);
      },
    );

    test(`${event} does not hide a failed status write`, () => {
      const f = fixture();
      expect(f.run(event, "parent", f.child, { postFails: true }).status).not.toBe(0);
    });

    test(`${event} replaces old success with error if tip revalidation fails`, () => {
      const f = fixture();
      expect(
        f.run(event, "parent", f.child, { failRecheck: true }).statuses.map((s) => s.state),
      ).toEqual(["error"]);
    });
  }

  test("master push checks PR 101 and skips forks", () => {
    const f = fixture();
    const prs = Array.from({ length: 99 }, () => ({
      baseRefName: "master",
      headRefOid: f.child,
      isCrossRepository: true,
    }));
    prs.push({ baseRefName: "master", headRefOid: f.child, isCrossRepository: false });
    prs.push({ baseRefName: "parent", headRefOid: f.root, isCrossRepository: false });
    prs.push({ baseRefName: "master", headRefOid: f.root, isCrossRepository: true });
    const result = f.run("push", "master", f.child, {}, prs);
    expect(result.status).toBe(0);
    expect(result.statuses).toHaveLength(2);
    expect(result.statuses.at(-1)?.state).toBe("failure");
  }, 60_000);

  test.each(["list", "cap"])("master push fails explicitly at the scan boundary: %s", (failure) => {
    const f = fixture();
    const prs = Array.from({ length: 1000 }, () => ({
      baseRefName: "master",
      headRefOid: f.child,
      isCrossRepository: false,
    }));
    const result = f.run(
      "push",
      "master",
      f.child,
      { fail: failure === "list" ? "list" : undefined },
      prs,
    );
    expect(result.status).not.toBe(0);
    expect(result.statuses).toEqual([]);
  });
});
