// This tab's half of "Log everything". It notes when pictures arrived, were decoded and were drawn,
// and hands that to the host afterwards. Never keys, text, clipboard contents or pixels.
const $ = (selector) => document.querySelector(selector);
const LOG = "/v1/diagnostics/client-log";
const SAVED = "/v1/diagnostics/recordings";
// Several hours at 60 fps. After that the oldest events go first.
const LIMIT = 1_000_000;
const CHUNK = 400_000;

const wait = (ms) => new Promise((done) => setTimeout(done, ms));
const now = () => performance.timeOrigin + performance.now();

async function request(url, body) {
  for (let tries = 1; ; tries++) {
    let answer;
    try {
      answer = await fetch(url, body === undefined ? {} : { method: "POST", body });
    } catch (error) {
      if (tries === 4) throw error;
      await wait(tries * 1000);
      continue;
    }
    if (!answer.ok) throw Error(await answer.text());
    return answer;
  }
}

async function upload(recording, lines) {
  // The fastest of a few round trips has the smallest clock error.
  let fastest = Infinity,
    offset = 0,
    gzip = false;
  for (let i = 0; i < 5; i++) {
    const sent = now();
    const answer = await (await request(LOG, "")).json();
    const trip = now() - sent;
    gzip = answer.gzip === true && "CompressionStream" in window;
    if (trip < fastest) {
      fastest = trip;
      offset = Math.round(answer.epochMs - (sent + trip / 2));
    }
  }
  async function post(text, done) {
    text = JSON.stringify({ recording, offset_ms: offset, done }) + "\n" + text;
    const body = gzip
      ? await new Response(
          new Blob([text]).stream().pipeThrough(new CompressionStream("gzip")),
        ).arrayBuffer()
      : text;
    await request(LOG, body);
  }
  let chunk = "";
  for (const line of lines) {
    chunk += line + "\n";
    if (chunk.length < CHUNK) continue;
    await post(chunk, false);
    chunk = "";
  }
  if (chunk) await post(chunk, false);
  await post("", true);
}

async function download() {
  let list;
  do {
    if (list) await wait(1000);
    list = await (await request(SAVED)).json();
  } while (list.saving);
  const [newest] = list.recordings;
  if (!newest) return "No recording yet.";
  const parts = [];
  let size = 0;
  for (;;) {
    const part = await (await request(SAVED + "/" + newest.id + "/" + size)).arrayBuffer();
    if (!part.byteLength) break;
    parts.push(part);
    size += part.byteLength;
  }
  if (size !== newest.bytes) throw Error("incomplete");
  const link = document.createElement("a");
  link.href = URL.createObjectURL(new Blob(parts));
  link.download = newest.name;
  link.click();
  setTimeout(() => URL.revokeObjectURL(link.href), 60_000);
  return "Recording saved to your downloads.";
}

// `bypass` turns the host's stream limits off and on again.
export function recorder(host, send, bypass, notify, signal) {
  const all = $("#log");
  const limits = $("#bypass");
  const save = $("#recording");
  const options = { signal };
  let id, lines, sequence, unlimited;
  function show() {
    const on = id !== undefined;
    all.disabled = false;
    all.setAttribute("aria-pressed", String(on));
    limits.hidden = !on || !host.capabilities.bypassLimits;
    limits.setAttribute("aria-pressed", String(unlimited));
  }
  function setUnlimited(on) {
    if (unlimited === on) return;
    unlimited = on;
    bypass(on);
  }
  function finish() {
    if (id === undefined) return;
    note("viewer.recording_end", { dropped_count: 0, size_limit: sequence > lines.length });
    upload(id, lines).catch((error) => console.warn("Recording", error.message));
    id = lines = undefined;
  }
  function note(event, fields) {
    if (id === undefined) return;
    // Hosts accept only the phone's role from a viewer. `platform` says what this is.
    const line = { role: "ios", platform: "web", event, seq: ++sequence, ...fields };
    line.epoch_ms = Math.round(now());
    line.mono_us = Math.round(performance.now() * 1000);
    lines.push(JSON.stringify(line));
    if (lines.length > LIMIT * 1.1) lines.splice(0, lines.length - LIMIT);
  }
  $("#logging").hidden = false;
  save.hidden = !host.capabilities.savedRecordings;
  all.addEventListener(
    "click",
    () => {
      all.disabled = true;
      send(JSON.stringify({ type: "recording", enabled: id === undefined }));
    },
    options,
  );
  limits.addEventListener(
    "click",
    () => {
      setUnlimited(!unlimited);
      show();
    },
    options,
  );
  save.addEventListener(
    "click",
    async () => {
      save.disabled = true;
      try {
        notify(await download());
      } catch {
        notify("Could not download the recording.");
      }
      save.disabled = false;
    },
    options,
  );
  signal.addEventListener("abort", finish, { once: true });
  unlimited = false;
  show();
  send('{"type":"recording"}');
  return {
    note,
    on: () => id !== undefined,
    message(state) {
      const next = state.enabled ? state.recordingId : undefined;
      if (next !== id) {
        finish();
        id = next;
        lines = [];
        sequence = 0;
        if (id === undefined) setUnlimited(false);
        else note("session.host", { version: host.version, browser: navigator.userAgent });
      }
      show();
    },
  };
}
