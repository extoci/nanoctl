import { describe, expect, test } from "bun:test";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
const { request, authorize } = require("../.github/scripts/pr-builds.cjs");
const sha = "a".repeat(40);

function fixture(permission = "write") {
  const calls = { permissions: [] as string[], dispatches: [] as unknown[] };
  const outputs: Record<string, string> = {};
  const pr = {
    number: 405,
    state: "open",
    changed_files: 1,
    base: { repo: { full_name: "extoci/nanoctl" } },
    head: { sha, repo: { full_name: "contributor/nanoctl" } },
  };
  const files: { filename: string; previous_filename?: string }[] = [
    { filename: "crates/nanoctl-agent/src/main.rs" },
  ];
  const github = {
    paginate: async (_list: unknown, _query: unknown) => files,
    rest: {
      repos: {
        getCollaboratorPermissionLevel: async ({ username }: { username: string }) => {
          calls.permissions.push(username);
          return { data: { permission } };
        },
      },
      pulls: { get: async () => ({ data: pr }), listFiles: {} },
      actions: {
        createWorkflowDispatch: async (value: unknown) => calls.dispatches.push(value),
      },
    },
  };
  const summary = {
    addHeading: () => summary,
    addRaw: () => summary,
    addLink: () => summary,
    write: async () => {},
  };
  const core = {
    summary,
    setOutput: (key: string, value: string) => (outputs[key] = value),
    warning: () => {},
  };
  const context = {
    actor: "maintainer",
    eventName: "issue_comment",
    repo: { owner: "extoci", repo: "nanoctl" },
    serverUrl: "https://github.com",
    payload: {
      repository: { default_branch: "master" },
      issue: { number: 405, pull_request: {} },
      comment: { body: "/upload-build" },
      action: "labeled",
      label: { name: "upload-build" },
      pull_request: { number: 405, head: { sha } },
      inputs: { pr: "405", sha, requested_by: "maintainer" },
    },
  };
  return { github, core, context, pr, files, calls, outputs };
}

describe("on-demand PR build requests", () => {
  test("a trusted contributor can request a fork's exact current commit", async () => {
    const env = fixture();
    env.context.payload.comment.body = "  /upload-build\n";
    await request(env);
    expect(env.calls.permissions).toEqual(["maintainer"]);
    expect(env.calls.dispatches).toEqual([
      {
        owner: "extoci",
        repo: "nanoctl",
        workflow_id: "pr-builds.yml",
        ref: "master",
        inputs: { pr: "405", sha, requested_by: "maintainer" },
      },
    ]);
  });

  test.each(["read", "none"])("%s access cannot dispatch a build", async (permission) => {
    const env = fixture(permission);
    await expect(request(env)).rejects.toThrow("write access");
    expect(env.calls.dispatches).toEqual([]);
  });

  test.each(["Please /upload-build", "> /upload-build", "`/upload-build`", "hello"])(
    "ordinary and quoted comments do not request builds: %s",
    async (body) => {
      const env = fixture();
      env.context.payload.comment.body = body;
      await request(env);
      expect(env.calls.permissions).toEqual([]);
      expect(env.calls.dispatches).toEqual([]);
    },
  );

  test("issue comments cannot request PR builds", async () => {
    const env = fixture();
    delete (env.context.payload.issue as { pull_request?: object }).pull_request;
    await request(env);
    expect(env.calls.dispatches).toEqual([]);
  });

  test("closed PRs cannot request builds", async () => {
    const env = fixture();
    env.pr.state = "closed";
    await expect(request(env)).rejects.toThrow("open PR");
    expect(env.calls.dispatches).toEqual([]);
  });

  test("a label authorizes only the event's exact head commit", async () => {
    const env = fixture();
    env.context.eventName = "pull_request";
    await authorize(env);
    expect(env.outputs).toEqual({ pr: "405", sha, ios: "false" });
    env.pr.head.sha = "b".repeat(40);
    await expect(authorize(env)).rejects.toThrow("head changed");
  });

  async function buildsIos(change: (env: ReturnType<typeof fixture>) => void) {
    const env = fixture();
    env.context.eventName = "pull_request";
    change(env);
    await authorize(env);
    return env.outputs.ios;
  }

  test.each(["apps/ios/project.yml", "package.json", ".github/workflows/pr-builds.yml"])(
    "iOS is built when the PR changes %s",
    async (filename) => {
      expect(await buildsIos((env) => env.files.push({ filename }))).toBe("true");
    },
  );

  test("iOS is built when a file leaves its folder", async () => {
    const moved = { filename: "docs/old.swift", previous_filename: "apps/ios/Old.swift" };
    expect(await buildsIos((env) => env.files.push(moved))).toBe("true");
  });

  test("iOS is not built for changes elsewhere", async () => {
    expect(await buildsIos(() => {})).toBe("false");
    expect(
      await buildsIos((env) => env.files.push({ filename: "apps/nanoctl/package.json" })),
    ).toBe("false");
  });

  test("iOS is built when the changed files are incomplete or unknown", async () => {
    expect(await buildsIos((env) => (env.pr.changed_files = 4000))).toBe("true");
    const broken = async () => {
      throw new Error("GitHub is down");
    };
    expect(await buildsIos((env) => (env.github.paginate = broken))).toBe("true");
  });

  test("unrelated labels do not authorize a build", async () => {
    const env = fixture();
    env.context.eventName = "pull_request";
    env.context.payload.label.name = "bug";
    await authorize(env);
    expect(env.calls.permissions).toEqual([]);
    expect(env.outputs).toEqual({});
  });

  test("dispatched requests recheck the original commenter's permission", async () => {
    const env = fixture("none");
    env.context.eventName = "workflow_dispatch";
    env.context.actor = "github-actions[bot]";
    await expect(authorize(env)).rejects.toThrow("write access");
    expect(env.calls.permissions).toEqual(["maintainer"]);
    expect(env.outputs).toEqual({});
  });

  test("manual dispatch checks the real actor and rejects a stale commit", async () => {
    const env = fixture();
    env.context.eventName = "workflow_dispatch";
    env.context.payload.inputs.requested_by = "somebody-else";
    await authorize(env);
    expect(env.calls.permissions).toEqual(["maintainer"]);
    env.context.payload.inputs.sha = "b".repeat(40);
    await expect(authorize(env)).rejects.toThrow("head changed");
  });

  test.each(["../405", "0", "405; echo bad", "9007199254740993"])(
    "malformed manual PR numbers cannot start a build: %s",
    async (pr) => {
      const env = fixture();
      env.context.eventName = "workflow_dispatch";
      env.context.payload.inputs.pr = pr;
      await expect(authorize(env)).rejects.toThrow("Invalid PR number");
      expect(env.outputs).toEqual({});
    },
  );
});
