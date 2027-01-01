import { afterAll, describe, expect, setDefaultTimeout, test } from "bun:test";
import { existsSync } from "node:fs";
import {
  chmod,
  lstat,
  mkdir,
  mkdtemp,
  readFile,
  readdir,
  readlink,
  rename,
  rm,
  symlink,
  writeFile,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const temporaryDirectories: string[] = [];
const repository = resolve(import.meta.dir, "..");
// Each installer test has its own home and tools, and mostly waits for shell scripts.
const registration = "Library/LaunchAgents/dev.nanoctl.agent.plist";
const describeUnix = process.platform === "win32" ? describe.skip : describe.concurrent;
const testUnix = test.skipIf(process.platform === "win32");

// Concurrent tests share this list, so clean up once at the end.
setDefaultTimeout(60_000);
afterAll(async () => {
  await Promise.all(
    temporaryDirectories.splice(0).map(async (directory) => {
      await rm(directory, { recursive: true, force: true });
    }),
  );
});

async function fixture() {
  const directory = await mkdtemp(join(tmpdir(), "nanoctl-package-test-"));
  temporaryDirectories.push(directory);
  const home = join(directory, "home");
  const tools = join(directory, "tools");
  await Promise.all([
    mkdir(join(home, ".config/nanoctl"), { recursive: true }),
    mkdir(tools, { recursive: true }),
  ]);
  await writeFile(join(home, ".config/nanoctl/config.toml"), 'device_id = "test"\n');
  const source = join(directory, "nanoctl");
  await writeFile(
    source,
    `#!/bin/sh
case "\${1:-}" in
  --version) printf 'nanoctl 1.0.0\\n' ;;
  config) exit 0 ;;
  paths) printf 'config=%s\\n' "$HOME/.config/nanoctl/config.toml" ;;
  url)
    [ "\${NANOCTL_TEST_URL_FAIL:-}" != 1 ] || exit 1
    printf 'https://test.tailnet.ts.net:7337\\n' ;;
  *) exit 42 ;;
esac
`,
  );
  await chmod(source, 0o755);
  async function command(name: string, script: string) {
    const path = join(tools, name);
    await writeFile(path, `#!/bin/sh\n${script}\n`);
    await chmod(path, 0o755);
  }

  await Promise.all([
    command("tailscale", `printf '{"BackendState":"%s"}\\n' "\${NANOCTL_TEST_TAILNET:-Running}"`),
    command(
      "security",
      `printf '%s\\n' "$*" >>"$HOME/credential-cleanup"; exit "\${NANOCTL_TEST_CLEANUP_EXIT:-0}"`,
    ),
    command("uname", `case "$1" in -s) echo Darwin ;; -m) echo arm64 ;; esac`),
    command(
      "launchctl",
      `printf '%s\\n' "$*" >>"$HOME/service-calls"
case "$1" in
  print)
    case "$2" in
      */dev.nanoctl.agent)
        [ -f "$HOME/registered" ] || exit 1
        if [ -f "$HOME/leaving" ]; then rm "$HOME/leaving" "$HOME/registered" "$HOME/running"; fi
        if [ -f "$HOME/running" ]; then printf '\\tpid = 123\\n'; fi ;;
    esac ;;
  bootout)
    if [ -f "$HOME/slow" ]; then : >"$HOME/leaving"; exit 36; fi
    rm -f "$HOME/registered" "$HOME/running" ;;
  bootstrap|kickstart)
    if [ -f "$HOME/leaving" ]; then exit 5; fi
    : >"$HOME/registered"
    "$HOME/.local/bin/nanoctl" --version >"$HOME/running" ;;
esac`,
    ),
    command(
      "sleep",
      `if [ "\${NANOCTL_TEST_PAUSE_STARTUP:-}" = 1 ]; then
  : >"$HOME/paused-startup"
  while [ ! -f "$HOME/resume-startup" ]; do /bin/sleep 0.01; done
fi
if [ -f "$HOME/running" ] && grep -q 'nanoctl 2.0.0-broken' "$HOME/running"; then
  rm "$HOME/running"
fi`,
    ),
  ]);
  return {
    home,
    tools,
    source,
    environment: {
      ...process.env,
      HOME: home,
      PATH: `${tools}:${process.env.PATH ?? ""}`,
    },
  };
}

async function installUnix(environment: NodeJS.ProcessEnv, source: string, script = "install.sh") {
  const install = Bun.spawn(["sh", script], {
    cwd: repository,
    env: {
      ...environment,
      NANOCTL_BINARY: source,
    },
    stdout: "pipe",
    stderr: "pipe",
  });
  const [exit, stdout, stderr] = await Promise.all([
    install.exited,
    install.stdout.text(),
    install.stderr.text(),
  ]);
  return { exit, stdout, stderr };
}

describeUnix("one-command macOS installer", () => {
  test("rejects a concurrent installation until the first installer finishes", async () => {
    const { home, source, environment } = await fixture();
    const paused = join(home, "paused-startup");
    const first = installUnix({ ...environment, NANOCTL_TEST_PAUSE_STARTUP: "1" }, source);
    try {
      for (let attempt = 0; attempt < 1000 && !existsSync(paused); attempt++) {
        await Bun.sleep(10);
      }
      expect(existsSync(paused)).toBe(true);
      const concurrent = await installUnix(environment, source);
      expect(concurrent.exit).not.toBe(0);
      expect(concurrent.stderr).toContain("another installation may be running");
    } finally {
      await writeFile(join(home, "resume-startup"), "");
      await first;
    }
    expect((await first).exit).toBe(0);
    expect((await installUnix(environment, source)).exit).toBe(0);
  });
});

testUnix("prints the macOS URL from its stable launch path", async () => {
  const { home, source, environment } = await fixture();
  const original = await Bun.file(source).text();
  await writeFile(
    source,
    original.replace("  url)", '  url) [ "$0" = "$HOME/.local/bin/nanoctl" ] || exit 42;'),
  );

  expect((await installUnix(environment, source)).exit).toBe(0);
  expect(await Bun.file(join(home, "running")).text()).toBe("nanoctl 1.0.0\n");
});

describeUnix("macOS app installer", () => {
  async function appFixture(version = "1.0.0") {
    const base = await fixture();
    const app = join(base.home, "../release/nanoctl.app");
    await mkdir(join(app, "Contents/MacOS"), { recursive: true });
    const script = await Bun.file(base.source).text();
    async function release(next: string) {
      for (const name of ["nanoctl", "nanoctl-app"]) {
        const path = join(app, "Contents/MacOS", name);
        await writeFile(path, script.replace("nanoctl 1.0.0", `nanoctl ${next}`));
        await chmod(path, 0o755);
      }
    }
    await release(version);
    const apps = join(base.home, "Applications");
    const environment = { ...base.environment, NANOCTL_APP_DIR: apps };
    const installed = join(apps, "nanoctl.app/Contents/MacOS/nanoctl");
    const link = join(base.home, ".local/bin/nanoctl");
    return { ...base, app, apps, environment, installed, link, release };
  }

  test("puts one app in place and links the command into it", async () => {
    const { home, app, apps, environment, installed, link, release } = await appFixture();
    expect((await installUnix(environment, app)).exit).toBe(0);
    expect(await readlink(link)).toBe(installed);
    expect(await Bun.file(join(home, "running")).text()).toBe("nanoctl 1.0.0\n");

    await release("1.1.0");
    expect((await installUnix(environment, app)).exit).toBe(0);
    expect(await Bun.file(join(home, "running")).text()).toBe("nanoctl 1.1.0\n");
    expect(await readdir(apps)).toEqual(["nanoctl.app"]);
    expect((await readdir(join(home, ".local/bin"))).toSorted()).toEqual(["nanoctl"]);
  });

  test("waits for a Mac host that launchd is still stopping", async () => {
    const { home, app, environment, release } = await appFixture();
    expect((await installUnix(environment, app)).exit).toBe(0);
    await writeFile(join(home, "slow"), "");
    await release("1.1.0");
    expect((await installUnix({ ...environment, NANOCTL_UPDATE: "1" }, app)).exit).toBe(0);
    expect(await Bun.file(join(home, "running")).text()).toBe("nanoctl 1.1.0\n");
  });

  test("refuses a different app version before stopping the Mac host", async () => {
    const { home, app, environment, release } = await appFixture("3.0.1");
    expect((await installUnix(environment, app)).exit).toBe(0);
    const calls = Bun.file(join(home, "service-calls"));
    const before = await calls.text();
    const update = { ...environment, NANOCTL_VERSION: "v3.1.0-alpha.1", NANOCTL_UPDATE: "1" };
    await release("3.1.0-alpha.2");
    expect((await installUnix(update, app)).exit).not.toBe(0);
    expect(await calls.text()).toBe(before);
    expect(await Bun.file(join(home, "running")).text()).toBe("nanoctl 3.0.1\n");
    await release("3.1.0-alpha.1");
    expect((await installUnix(update, app)).exit).toBe(0);
    expect(await Bun.file(join(home, "running")).text()).toBe("nanoctl 3.1.0-alpha.1\n");
  });

  test("replaces the single program of an older release and puts it back on failure", async () => {
    const { home, source, app, apps, environment, link, release } = await appFixture();
    expect((await installUnix(environment, source)).exit).toBe(0);
    const old = await Bun.file(link).text();

    await release("2.0.0-broken");
    expect((await installUnix(environment, app)).exit).not.toBe(0);
    expect((await lstat(link)).isSymbolicLink()).toBe(false);
    expect(await Bun.file(link).text()).toBe(old);
    expect(await Bun.file(join(home, "running")).text()).toBe("nanoctl 1.0.0\n");
    expect(await readdir(apps)).toEqual([]);

    await release("1.1.0");
    expect((await installUnix(environment, app)).exit).toBe(0);
    expect((await lstat(link)).isSymbolicLink()).toBe(true);

    await release("2.0.0-broken");
    expect((await installUnix(environment, app)).exit).not.toBe(0);
    expect(await Bun.file(link).text()).toContain("nanoctl 1.1.0");
    expect(await readdir(apps)).toEqual(["nanoctl.app"]);
  });

  test("replaces an app with the old capital name, and keeps it if the new one fails", async () => {
    const { home, app, apps, environment, link, release } = await appFixture();
    expect((await installUnix(environment, app)).exit).toBe(0);
    const old = join(apps, "Nanoctl.app");
    await rename(join(apps, "nanoctl.app"), old);
    await rm(link);
    await symlink(join(old, "Contents/MacOS/nanoctl"), link);

    await release("2.0.0-broken");
    expect((await installUnix(environment, app)).exit).not.toBe(0);
    expect(await Bun.file(link).text()).toContain("nanoctl 1.0.0");
    expect(await Bun.file(join(home, "running")).text()).toBe("nanoctl 1.0.0\n");

    await release("1.1.0");
    expect((await installUnix(environment, app)).exit).toBe(0);
    expect(await readdir(apps)).toEqual(["nanoctl.app"]);
    expect(await Bun.file(join(home, "running")).text()).toBe("nanoctl 1.1.0\n");
  });

  test("rejects a host-only app before stopping the running service", async () => {
    const { app, environment, home, installed, release } = await appFixture();
    expect((await installUnix(environment, app)).exit).toBe(0);
    const calls = await readFile(join(home, "service-calls"), "utf8");
    const original = await readFile(installed);
    await release("1.1.0");
    await rm(join(app, "Contents/MacOS/nanoctl-app"));

    const update = await installUnix(environment, app);
    expect(update.exit).not.toBe(0);
    expect(update.stderr).toContain("nanoctl-app");
    expect(await readFile(join(home, "service-calls"), "utf8")).toBe(calls);
    expect(await readFile(installed)).toEqual(original);
  });

  test("keeps the installed app if moving it to backup fails", async () => {
    const { home, tools, app, apps, environment, installed, link, release } = await appFixture();
    expect((await installUnix(environment, app)).exit).toBe(0);
    const original = await readFile(installed);
    await release("1.1.0");
    const move = join(tools, "mv");
    await writeFile(
      move,
      `#!/bin/sh
if [ "$1" = "$NANOCTL_APP_DIR/nanoctl.app" ]; then exit 1; fi
exec /bin/mv "$@"
`,
    );
    await chmod(move, 0o755);

    expect((await installUnix(environment, app)).exit).not.toBe(0);
    expect(await readFile(installed)).toEqual(original);
    expect(await readlink(link)).toBe(installed);
    expect(await readFile(join(home, "running"), "utf8")).toBe("nanoctl 1.0.0\n");
    expect(await readdir(apps)).toEqual(["nanoctl.app"]);
  });

  test("an update does not start sharing a Mac that was not shared", async () => {
    const { home, app, environment, link, release } = await appFixture();
    const update = { ...environment, NANOCTL_UPDATE: "1" };
    const first = await installUnix(update, app);
    expect(first.exit).toBe(0);
    expect(first.stdout).toContain("not shared");
    expect(existsSync(join(home, "running"))).toBe(false);
    expect(existsSync(join(home, "Library/LaunchAgents/dev.nanoctl.agent.plist"))).toBe(false);

    expect((await installUnix(environment, app)).exit).toBe(0);
    await release("1.1.0");
    expect((await installUnix(update, app)).exit).toBe(0);
    expect(await Bun.file(join(home, "running")).text()).toBe("nanoctl 1.1.0\n");
    expect(await Bun.file(link).text()).toContain("nanoctl 1.1.0");
  });
});

describeUnix("one-command macOS installer rollback", () => {
  test("rejects an invalid candidate before contacting the service manager", async () => {
    const { home, source, environment } = await fixture();
    expect((await installUnix(environment, source)).exit).toBe(0);
    const original = await Bun.file(source).text();
    const calls = Bun.file(join(home, "service-calls"));
    const before = await calls.text();
    await writeFile(source, original.replace("printf 'config=%s", "printf 'invalid=%s"));

    const upgrade = await installUnix(environment, source);
    expect(upgrade.exit).not.toBe(0);
    expect(await calls.text()).toBe(before);
    expect(await Bun.file(join(home, ".local/bin/nanoctl")).text()).toBe(original);
    expect(await Bun.file(join(home, "running")).text()).toBe("nanoctl 1.0.0\n");
    expect(upgrade.stderr).toContain("invalid configuration path");
  });

  test("restores the previous binary and service when the candidate exits during startup", async () => {
    const { home, source, environment } = await fixture();
    expect((await installUnix(environment, source)).exit).toBe(0);
    const original = await Bun.file(source).text();
    const servicePath = join(home, registration);
    const service = `${await Bun.file(servicePath).text()}\n# Local service customization\n`;
    await writeFile(servicePath, service);
    await writeFile(source, original.replace("nanoctl 1.0.0", "nanoctl 2.0.0-broken"));

    const upgrade = await installUnix(environment, source);
    expect(upgrade.exit).not.toBe(0);
    expect(upgrade.stderr).toContain("candidate service did not stay running");
    expect(upgrade.stdout).not.toContain("installed and running");
    expect(await Bun.file(join(home, ".local/bin/nanoctl")).text()).toBe(original);
    expect(await Bun.file(servicePath).text()).toBe(service);
    expect(await Bun.file(join(home, "running")).text()).toBe("nanoctl 1.0.0\n");
    expect(await Bun.file(join(home, ".config/nanoctl/config.toml")).text()).toBe(
      'device_id = "test"\n',
    );
  });

  test("keeps a previously stopped service stopped after rollback", async () => {
    const { home, source, environment } = await fixture();
    expect((await installUnix(environment, source)).exit).toBe(0);
    const original = await Bun.file(source).text();
    await rm(join(home, "running"));
    await writeFile(source, original.replace("nanoctl 1.0.0", "nanoctl 2.0.0-broken"));

    const upgrade = await installUnix(environment, source);
    expect(upgrade.exit).not.toBe(0);
    expect(upgrade.stderr).toContain("candidate service did not stay running");
    expect(await Bun.file(join(home, ".local/bin/nanoctl")).text()).toBe(original);
    expect(await Bun.file(join(home, registration)).exists()).toBe(true);
    expect(await Bun.file(join(home, "running")).exists()).toBe(false);
  });

  test("removes the broken binary and registration on a failed first install", async () => {
    const { home, source, environment } = await fixture();
    const original = await Bun.file(source).text();
    await writeFile(source, original.replace("nanoctl 1.0.0", "nanoctl 2.0.0-broken"));

    const install = await installUnix(environment, source);
    expect(install.exit).not.toBe(0);
    expect(install.stderr).toContain("candidate service did not stay running");
    expect(await Bun.file(join(home, ".local/bin/nanoctl")).exists()).toBe(false);
    expect(await Bun.file(join(home, registration)).exists()).toBe(false);
    expect(await Bun.file(join(home, "running")).exists()).toBe(false);

    await writeFile(source, original);
    expect((await installUnix(environment, source)).exit).toBe(0);
  });

  test("rejects invalid config without starting or replacing the service", async () => {
    const { home, source, environment } = await fixture();
    const original = await Bun.file(source).text();
    await writeFile(source, original.replace("  config)", "  config) exit 42;"));

    const install = await installUnix(environment, source);
    expect(install.exit).toBe(1);
    expect(install.stderr).toContain("candidate configuration is invalid");
    expect(await Bun.file(join(home, ".local/bin/nanoctl")).exists()).toBe(false);
    expect(await Bun.file(join(home, registration)).exists()).toBe(false);
    expect(await Bun.file(join(home, "running")).exists()).toBe(false);
    expect(await Bun.file(join(home, "service-calls")).exists()).toBe(false);
  });

  test("installs without a config, warns for stopped Tailscale and tolerates unavailable URL", async () => {
    const { home, source, environment } = await fixture();
    await rm(join(home, ".config/nanoctl"), { recursive: true });
    const install = await installUnix(
      { ...environment, NANOCTL_TEST_TAILNET: "Stopped", NANOCTL_TEST_URL_FAIL: "1" },
      source,
    );
    expect(install.exit).toBe(0);
    expect(install.stderr).toContain("https://tailscale.com/download");
    expect(install.stderr).toContain("URL unavailable yet");
    expect(install.stdout).toContain("installed and running");
  });

  test("prints the URL and removes only the legacy credential best-effort", async () => {
    const { home, source, environment } = await fixture();
    const install = await installUnix(environment, source);
    expect(install.exit).toBe(0);
    expect(install.stdout.trim().endsWith("https://test.tailnet.ts.net:7337")).toBe(true);
    expect(install.stderr).not.toContain("https://tailscale.com/download");
    const cleanup = await Bun.file(join(home, "credential-cleanup")).text();
    expect(cleanup).toContain("-s dev.nanoctl.agent -a test");
    expect(await Bun.file(join(home, ".config/nanoctl/config.toml")).text()).toBe(
      'device_id = "test"\n',
    );
    expect(
      (await installUnix({ ...environment, NANOCTL_TEST_CLEANUP_EXIT: "1" }, source)).exit,
    ).toBe(0);
  });

  test("missing Tailscale is nonfatal", async () => {
    const { home, source, tools, environment } = await fixture();
    await rm(join(tools, "tailscale"));
    // Expose only the utilities used by a local install, even on a Tailscale host.
    const utilities = "awk cat chmod cp grep id mkdir mktemp mv rm rmdir sed sh".split(" ");
    for (const name of utilities) {
      const path = Bun.which(name);
      if (!path) throw new Error(`Missing installer utility: ${name}`);
      await symlink(path, join(tools, name));
    }
    // The macOS app lookup bypasses PATH. Redirect it to the empty test home.
    const script = join(home, "install.sh");
    const installer = await readFile(join(repository, "install.sh"), "utf8");
    await writeFile(script, installer.replaceAll("/Applications/", '"$HOME"/Applications/'));
    const install = await installUnix({ ...environment, PATH: tools }, source, script);
    expect(install.exit).toBe(0);
    expect(install.stderr).toContain("https://tailscale.com/download");
  });
});

describe("one-command Windows installer", () => {
  test.skipIf(process.platform !== "win32")(
    "checks native job lifetime and stop edge cases",
    async () => {
      const child = Bun.spawn(
        [
          "powershell.exe",
          "-NoProfile",
          "-NonInteractive",
          "-File",
          join(repository, "scripts/windows-lifecycle.test.ps1"),
        ],
        { stdout: "pipe", stderr: "pipe" },
      );
      const [stdout, stderr, code] = await Promise.all([
        new Response(child.stdout).text(),
        new Response(child.stderr).text(),
        child.exited,
      ]);
      expect(stderr).toBe("");
      expect(stdout).toContain("WINDOWS_LIFECYCLE_OK");
      expect(code).toBe(0);
    },
    30_000,
  );
});

describe("release packaging", () => {
  type Step = { name?: string; if?: string; run?: string };

  function stepScript(steps: Step[], name: string) {
    const script = steps.find((step) => step.name === name)?.run;
    if (!script) throw new Error(`Missing workflow step: ${name}`);
    return script;
  }

  async function releaseFixture() {
    const directory = await mkdtemp(join(tmpdir(), "nanoctl-release-test-"));
    temporaryDirectories.push(directory);
    const tools = join(directory, "tools");
    await mkdir(tools);
    const sha256sum = join(tools, "sha256sum");
    await writeFile(sha256sum, '#!/bin/sh\nexec shasum -a 256 "$@"\n');
    await chmod(sha256sum, 0o755);
    const environment = {
      ...process.env,
      PATH: `${tools}:${process.env.PATH ?? ""}`,
      GITHUB_ENV: join(directory, "github-env"),
    };
    return {
      directory,
      async run(script: string, overrides: Record<string, string> = {}) {
        const child = Bun.spawn(
          [
            "bash",
            "-c",
            script
              .replaceAll("${{ matrix.platform }}", "macos")
              .replaceAll("${{ matrix.architecture }}", "arm64"),
          ],
          { cwd: directory, env: { ...environment, ...overrides }, stdout: "pipe", stderr: "pipe" },
        );
        const [stdout, stderr, exit] = await Promise.all([
          new Response(child.stdout).text(),
          new Response(child.stderr).text(),
          child.exited,
        ]);
        return { stdout, stderr, exit };
      },
    };
  }

  testUnix.each([
    [true, 0],
    [false, 1],
  ])(
    "validates release promotion when the ad-hoc signature entry is present: %s",
    async (signed, expectedExit) => {
      const fixture = await releaseFixture();
      const workflow = Bun.YAML.parse(
        await Bun.file(join(repository, ".github/workflows/release.yml")).text(),
      ) as { jobs: Record<string, { steps: Step[] }> };
      const dist = join(fixture.directory, "dist");
      await mkdir(dist);
      const assets = [
        "nanoctl-macos-arm64.zip",
        "nanoctl-macos-arm64.dmg",
        "nanoctl-windows-x64.exe",
        "nanoctl-ios.ipa",
        "nanoctl-android-tv-early-prealpha.apk",
      ];
      const archive = await fixture.run(
        `python3 - <<'PY'
import os, zipfile
with zipfile.ZipFile("dist/nanoctl-macos-arm64.zip", "w") as archive:
    for path in ["MacOS/nanoctl-app", "MacOS/nanoctl"]:
        archive.writestr("nanoctl.app/Contents/" + path, "signed")
    if os.environ["SIGNATURE_ENTRY"] == "1":
        archive.writestr("nanoctl.app/Contents/_CodeSignature/CodeResources", "signed")
    archive.writestr("nanoctl.app/Contents/Info.plist", "<string>1.0.0</string>")
    for index in range(2048):
        archive.writestr(f"nanoctl.app/Contents/Resources/padding-{index}.dat", "x")
with zipfile.ZipFile("dist/nanoctl-ios.ipa", "w") as ipa:
    ipa.writestr("Payload/Nanoctl.app/Info.plist", "<string>1.0.0</string>")
with zipfile.ZipFile("dist/nanoctl-android-tv-early-prealpha.apk", "w") as apk:
    apk.writestr("classes.dex", "code")
PY`,
        { SIGNATURE_ENTRY: signed ? "1" : "0" },
      );
      expect(archive.exit).toBe(0);
      for (const asset of assets) {
        const path = join(dist, asset);
        if (!existsSync(path)) await writeFile(path, "binary");
        const checksum = new Bun.CryptoHasher("sha256")
          .update(await Bun.file(path).arrayBuffer())
          .digest("hex");
        // Nothing on a phone or TV reads one.
        if (/\.(ipa|apk)$/.test(asset)) continue;
        await writeFile(`${path}.sha256`, `${checksum}  ${asset}\n`);
      }
      const result = await fixture.run(
        stepScript(workflow.jobs.candidate!.steps, "Validate release artifacts"),
        { GITHUB_REF_NAME: "v1.0.0" },
      );
      expect(result.exit).toBe(expectedExit);
    },
  );

  testUnix(
    "publishes the scripts that older Macs and the public install links download",
    async () => {
      const fixture = await releaseFixture();
      const workflow = Bun.YAML.parse(
        await Bun.file(join(repository, ".github/workflows/release.yml")).text(),
      ) as { jobs: Record<string, { steps: Step[] }> };
      const dist = join(fixture.directory, "dist");
      await mkdir(dist);
      for (const asset of [
        "nanoctl-macos-arm64.zip",
        "nanoctl-macos-arm64.zip.sha256",
        "nanoctl-macos-arm64.dmg",
        "nanoctl-macos-arm64.dmg.sha256",
        "nanoctl-windows-x64.exe",
        "nanoctl-windows-x64.exe.sha256",
        "nanoctl-ios.ipa",
        "nanoctl-android-tv-early-prealpha.apk",
      ]) {
        await writeFile(join(dist, asset), "asset");
      }
      const steps = workflow.jobs.publish!.steps;
      const verify = stepScript(steps, "Verify release bundle");
      expect((await fixture.run(verify)).exit).toBe(1);

      const scripts = ["install.sh", "install.ps1"];
      for (const script of scripts) {
        await writeFile(
          join(fixture.directory, script),
          await readFile(join(repository, script), "utf8"),
        );
      }
      expect((await fixture.run(stepScript(steps, "Add installers"))).exit).toBe(0);
      expect((await fixture.run(verify)).exit).toBe(0);
      for (const script of scripts) {
        expect(await readFile(join(dist, script), "utf8")).toBe(
          await readFile(join(repository, script), "utf8"),
        );
      }
    },
  );
});

test("AltStore sources match the released iPhone app", () => {
  const run = Bun.spawnSync(["python3", "scripts/test_altstore_source.py"], { stderr: "pipe" });
  expect(run.stderr.toString()).toContain("OK");
  expect(run.exitCode).toBe(0);
});
