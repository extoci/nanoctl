import { createSocket } from "node:dgram";
import { createServer } from "node:net";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

// Exercises the native client's reliable full baseline plus lossy sparse lane
// through the real agent. The existing debug-only backend records OS injection.
const agent = resolve(
  process.argv[2] ??
    `crates/nanoctl-agent/target/debug/nanoctl${process.platform === "win32" ? ".exe" : ""}`,
);
const directory = await mkdtemp(join(tmpdir(), "nanoctl-udp-gamepad-"));
const config = join(directory, "config.toml");
const reports = join(directory, "gamepads.log");
const listener = createServer();
await new Promise<void>((done) => listener.listen(0, "127.0.0.1", done));
const address = listener.address();
if (!address || typeof address === "string") throw new Error("No test port");
const port = address.port;
await new Promise<void>((done) => listener.close(() => done()));
await writeFile(
  config,
  `[tailnet]\nport = ${port}\ntls = "off"\nallow_users = ["dev@example.com"]\n[features]\nsystem_audio = false\nclipboard = false\nremote_input = true\n[quality]\nencoder = "software"\nmax_width = 640\nmax_height = 360\nmax_fps = 30\nmax_bitrate_kbps = 2000\n`,
);
await mkdir(join(directory, "data"));
const child = Bun.spawn([agent, "--config", config, "run", "--verbose"], {
  env: {
    ...process.env,
    XDG_DATA_HOME: join(directory, "data"),
    XDG_CONFIG_HOME: directory,
    NANOCTL_DEV_LOOPBACK_USER: "dev@example.com",
    NANOCTL_DEV_GAMEPAD_REPORTS: reports,
  },
  stdout: "pipe",
  stderr: "pipe",
});
let diagnostics = "";
async function drain(stream: ReadableStream<Uint8Array>) {
  const decoder = new TextDecoder();
  for await (const bytes of stream)
    diagnostics = (diagnostics + decoder.decode(bytes)).slice(-32_000);
}
const drains = [drain(child.stdout), drain(child.stderr)];
let socket: WebSocket | undefined;
const udp = createSocket("udp4");
let bound = false;
async function waitFor<T>(check: () => T | Promise<T>, name: string): Promise<NonNullable<T>> {
  const deadline = Date.now() + 10_000;
  while (Date.now() < deadline) {
    const value = await check();
    if (value) return value as NonNullable<T>;
    await Bun.sleep(20);
  }
  throw new Error(`Timed out waiting for ${name}.\n${diagnostics}`);
}
try {
  const base = `http://127.0.0.1:${port}`;
  await waitFor(
    async () =>
      fetch(`${base}/v1/info`)
        .then((r) => r.ok)
        .catch(() => false),
    "agent startup",
  );
  const messages: Record<string, unknown>[] = [];
  socket = new WebSocket(base.replace("http", "ws") + "/v1/connect", { headers: { Origin: base } });
  socket.onmessage = (event) => messages.push(JSON.parse(String(event.data)));
  const hello = await waitFor(() => messages.find((m) => m.type === "hello"), "hello");
  const host = hello.host as { remoteInput: boolean; capabilities: { gamepad: boolean } };
  if (!host.remoteInput || !host.capabilities.gamepad)
    throw new Error(`Mock input unavailable.\n${diagnostics}`);
  socket.send(JSON.stringify({ type: "udp-start", codecs: ["h264"], audio: false }));
  const ready = await waitFor(() => messages.find((m) => m.type === "udp-ready"), "UDP bootstrap");
  const token = BigInt(`0x${ready.token}`);
  await new Promise<void>((done) => udp.bind(0, "127.0.0.1", done));
  bound = true;
  let acknowledged = false;
  udp.on("message", (data) => {
    if (data.length >= 10 && data.readBigUInt64LE(2) === token && (data[0]! & 63) === 2)
      acknowledged = true;
  });
  const send = (kind: number, body = Buffer.alloc(0)) => {
    const header = Buffer.alloc(10);
    header[0] = 0x40 | kind;
    header.writeBigUInt64LE(token, 2);
    udp.send(Buffer.concat([header, body]), Number(ready.port), "127.0.0.1");
  };
  send(1);
  await waitFor(() => acknowledged, "UDP hello acknowledgment");
  const reliable = (bytes: number[]) =>
    socket!.send(
      JSON.stringify({ type: "udp-control", base64: Buffer.from(bytes).toString("base64") }),
    );
  const events = () => readFile(reports, "utf8").catch(() => "");
  reliable([15, 0, 1, 1, 1, 0]);
  reliable([2, 0, 1, ...Array<number>(13).fill(0)]);
  await waitFor(
    async () => (await events()).includes("0 attached xbox360"),
    "reliable baseline attachment",
  );
  send(0x20, Buffer.from([12, 1, 1, 1, 0x80, 0x20]));
  await waitFor(async () => (await events()).includes("0 4096 0 0 0 0 0 0"), "UDP button press");
  send(0x20, Buffer.from([12, 2, 1, 0]));
  await waitFor(
    async () => /0 4096 0 0 0 0 0 0[\s\S]*0 0 0 0 0 0 0 0/.test(await events()),
    "UDP button release",
  );
  reliable([2, 3, 0]);
  await waitFor(async () => (await events()).includes("0 detached"), "reliable detach");
  if (messages.some((m) => m.type === "end"))
    throw new Error("The session ended during gamepad forwarding");
  console.log("PASS: native UDP gamepad baseline, press, release and detach reach host injection.");
} finally {
  socket?.close();
  if (bound) udp.close();
  child.kill("SIGINT");
  await Promise.race([child.exited, Bun.sleep(5000).then(() => child.kill("SIGKILL"))]);
  await Promise.all(drains);
  await rm(directory, { recursive: true, force: true });
}
