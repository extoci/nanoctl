import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";

type Step = { uses?: string; with?: Record<string, string> };
type Workflow = { env: object; jobs: Record<string, { steps: Step[] }> };

const read = (name: string) =>
  Bun.YAML.parse(
    readFileSync(new URL(`../.github/workflows/${name}`, import.meta.url), "utf8"),
  ) as Workflow;
const step = (workflow: Workflow, job: string, action: string) =>
  workflow.jobs[job]!.steps.find(({ uses }) => uses?.startsWith(action))!;

// A different key is no error. The PR build only becomes several times slower, which nobody notices.
test("PR builds restore the cache the release-candidate job saves", () => {
  const ci = read("ci.yml");
  const pr = read("pr-builds.yml");
  const saved = step(ci, "release-candidate", "Swatinem/rust-cache@");
  const restored = step(pr, "computers", "Swatinem/rust-cache@");
  expect(restored.uses).toBe(saved.uses!);
  // The action joins the key and the job name. A shared key replaces both.
  expect(restored.with!["shared-key"]).toBe(`${saved.with!.key}-release-candidate`);
  expect(restored.with!.workspaces).toBe(saved.with!.workspaces!);
  expect(pr.env).toEqual(ci.env);
  expect(step(pr, "computers", "dtolnay/rust-toolchain@")).toEqual(
    step(ci, "release-candidate", "dtolnay/rust-toolchain@"),
  );
});
