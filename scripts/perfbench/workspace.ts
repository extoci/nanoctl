// Run cleanup even when git leaves a partial worktree after a failed acquisition.
export async function withOwnedWorktree<T>(options: {
  path: string;
  acquire: () => Promise<void>;
  remove: () => Promise<void>;
  exists: () => Promise<boolean>;
  run: () => Promise<T>;
  cleanup: string[];
}): Promise<T> {
  try {
    await options.acquire();
    return await options.run();
  } finally {
    if (await options.exists()) {
      try {
        await options.remove();
        if (await options.exists()) {
          options.cleanup.push(
            `cleanup failed; retained worktree ${options.path}: path still exists after removal`,
          );
        } else {
          options.cleanup.push(`git worktree removed: ${options.path}`);
        }
      } catch (error) {
        options.cleanup.push(`cleanup failed; retained worktree ${options.path}: ${String(error)}`);
      }
    } else {
      options.cleanup.push(`no worktree remains: ${options.path}`);
    }
  }
}
