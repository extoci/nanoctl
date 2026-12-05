import { expect, test } from "bun:test";
import { mkdtemp, rm, access } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { runCommand } from "./process";

test("a command deadline stops its descendants before they can write output", async () => {
  if (process.platform === "win32") return; // Windows uses taskkill and needs its native check.
  const root = await mkdtemp(join(tmpdir(), "perfbench-process-test-"));
  const marker = join(root, "orphan-output");
  try {
    const grandchild = `setTimeout(() => require('node:fs').writeFileSync(${JSON.stringify(marker)}, 'orphan'), 600);`;
    const parent = `require('node:child_process').spawn(process.execPath, ['-e', ${JSON.stringify(grandchild)}], {stdio:'inherit'}); setInterval(()=>{},1000);`;
    const result = await runCommand(process.execPath, ["-e", parent], {
      cwd: root,
      timeoutMs: 200,
    });
    expect(result.timedOut).toBe(true);
    expect(result.durationMs).toBeLessThan(4000);
    await new Promise((resolve) => setTimeout(resolve, 700));
    await expect(access(marker)).rejects.toThrow();
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});
