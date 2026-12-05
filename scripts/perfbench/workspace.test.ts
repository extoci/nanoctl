import { expect, test } from "bun:test";
import { withOwnedWorktree } from "./workspace";

function workspace() {
  let exists = false;
  const cleanup: string[] = [];
  return {
    path: "/temporary/source",
    cleanup,
    exists: async () => exists,
    acquire: async () => {
      exists = true;
    },
    remove: async () => {
      exists = false;
    },
    run: async () => ({ samples: [1, 2] }),
  };
}

test("cleanup reports success only after removal", async () => {
  const options = workspace();
  options.remove = async () => {
    expect(options.cleanup).toEqual([]);
    options.exists = async () => false;
  };
  await withOwnedWorktree(options);
  expect(options.cleanup[0]).toContain("worktree removed");
});

test("failed cleanup preserves evidence and reports the leftover path", async () => {
  const options = workspace();
  options.remove = async () => {
    throw new Error("locked binary");
  };
  const evidence = await withOwnedWorktree(options);
  expect(evidence.samples).toEqual([1, 2]);
  expect(options.cleanup[0]).toContain("cleanup failed; retained worktree /temporary/source");
  expect(options.cleanup.join(" ")).not.toContain("worktree removed");
});

test("partial acquisition and benchmark exceptions still run cleanup", async () => {
  for (const failAcquire of [true, false]) {
    const options = workspace();
    options.acquire = async () => {
      options.exists = async () => true;
      if (failAcquire) throw new Error("partial acquisition");
    };
    options.run = async () => {
      throw new Error("benchmark failed");
    };
    options.remove = async () => {
      options.exists = async () => false;
    };
    await expect(withOwnedWorktree(options)).rejects.toThrow(
      failAcquire ? "partial acquisition" : "benchmark failed",
    );
    expect(options.cleanup[0]).toContain("worktree removed");
  }
});
