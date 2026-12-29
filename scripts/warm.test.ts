import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  utimesSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { restore, save } from "./warm.ts";

const target = "crates/nanoctl-agent/target";
const depHash = "aaaaaaaaaaaaaaaa";
const ownHash = "bbbbbbbbbbbbbbbb";
const old = new Date("2026-01-01T00:00:00Z");
let dir: string;
let store: string;

beforeEach(() => {
  dir = mkdtempSync(join(tmpdir(), "nanoctl-warm-"));
  store = join(dir, "store");
});
afterEach(() => rmSync(dir, { recursive: true, force: true }));

function worktree(name: string, lock = "lock") {
  const root = join(dir, name);
  mkdirSync(join(root, "crates/nanoctl-agent"), { recursive: true });
  writeFileSync(join(root, "crates/nanoctl-agent/Cargo.lock"), lock);
  return root;
}

function build(root: string, profile = "debug") {
  const files = [
    `.fingerprint/serde-${depHash}/lib-serde`,
    `.fingerprint/nanoctl-agent-${ownHash}/bin-nanoctl`,
    `deps/libserde-${depHash}.rlib`,
    `deps/nanoctl-${ownHash}`,
    `deps/udp_test-${ownHash}.d`,
    `incremental/nanoctl-1/state`,
    "nanoctl",
  ];
  for (const file of files) {
    const path = join(root, target, profile, file);
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, "built");
    utimesSync(path, old, old);
  }
}

const list = (root: string, profile = "debug") =>
  (readdirSync(join(root, target, profile), { recursive: true }) as string[])
    .filter((path) => statSync(join(root, target, profile, path)).isFile())
    .sort();

describe.skipIf(process.platform === "win32" || !Bun.which("rustc"))("warm Rust builds", () => {
  test("a new worktree gets the dependencies but none of our own crates", async () => {
    const first = worktree("first");
    build(first);
    expect(await save(first, target, store)).toBe(true);
    const second = worktree("second");
    expect(await restore(second, target, store)).toBe(true);
    expect(list(second)).toEqual([
      `.fingerprint/serde-${depHash}/lib-serde`,
      `deps/libserde-${depHash}.rlib`,
    ]);
    // Cargo compares these times, so a copy that looks new would be compiled again.
    const copied = join(second, target, `debug/deps/libserde-${depHash}.rlib`);
    expect(statSync(copied).mtimeMs).toBe(old.getTime());
    // The worktree that saved keeps everything it built.
    expect(list(first)).toContain("nanoctl");
  });

  test("the copy is separate, so one worktree cannot change another", async () => {
    const first = worktree("first");
    build(first);
    await save(first, target, store);
    const second = worktree("second");
    const third = worktree("third");
    await restore(second, target, store);
    const file = `debug/.fingerprint/serde-${depHash}/lib-serde`;
    writeFileSync(join(second, target, file), "changed");
    await restore(third, target, store);
    expect(readFileSync(join(third, target, file), "utf8")).toBe("built");
  });

  test("existing build files are never replaced", async () => {
    const first = worktree("first");
    build(first);
    await save(first, target, store);
    const second = worktree("second");
    mkdirSync(join(second, target));
    expect(await restore(second, target, store)).toBe(false);
    expect(readdirSync(join(second, target))).toEqual([]);
  });

  test("other profiles and targets are added to the same copy", async () => {
    const first = worktree("first");
    build(first);
    await save(first, target, store);
    build(first, "x86_64-pc-windows-gnu/release");
    expect(await save(first, target, store)).toBe(true);
    expect(await save(first, target, store)).toBe(false);
    const second = worktree("second");
    await restore(second, target, store);
    expect(list(second)).toHaveLength(2);
    expect(list(second, "x86_64-pc-windows-gnu/release")).toHaveLength(2);
  });

  test("another lockfile starts from the latest copy, and old copies go away", async () => {
    for (const lock of ["one", "two", "three"]) {
      const root = worktree(lock, lock);
      build(root);
      await save(root, target, store);
      await Bun.sleep(5);
    }
    const [folder] = readdirSync(store);
    expect(readdirSync(join(store, folder!))).toHaveLength(2);
    const next = worktree("next", "four");
    expect(await restore(next, target, store)).toBe(true);
    expect(existsSync(join(next, target, "debug/deps"))).toBe(true);
  });

  test("nothing saved means a normal cold build", async () => {
    const root = worktree("first");
    expect(await restore(root, target, store)).toBe(false);
    expect(await save(root, target, store)).toBe(false);
    expect(existsSync(join(root, target))).toBe(false);
  });
});
