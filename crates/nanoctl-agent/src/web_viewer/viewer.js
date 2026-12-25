const $ = (selector) => document.querySelector(selector);
const canvas = $("canvas");
const context = canvas.getContext("2d", { alpha: false, desynchronized: true });
const status = $("p");
const connect = $("#connect");
const fullscreen = $("#fullscreen");
const disconnect = $("#disconnect");
const stats = $("#stats");
const videoConfig = { codec: "avc1.64002a", optimizeForLatency: true };
const view = (data) => new DataView(data.buffer, data.byteOffset, data.byteLength);

let socket, token, active, baseline, candidate, timer, decoder;
let stopped = false,
  control = false,
  received = 0,
  lost = 0,
  displayed = 0;
let rtt = 0,
  lastPong = 0,
  lastFrame = 0,
  acknowledged = false;
const paths = new Set();

function stop(reason) {
  if (stopped) return;
  stopped = true;
  clearInterval(timer);
  if (socket?.readyState === WebSocket.OPEN) socket.send('{"type":"end"}');
  socket?.close();
  for (const path of paths) path.transport.close();
  paths.clear();
  pending.clear();
  canvas.width = 0;
  if (decoder?.state === "configured") decoder.close();
  if (document.fullscreenElement) document.exitFullscreen();
  canvas.hidden = fullscreen.hidden = disconnect.hidden = true;
  $("section").hidden = false;
  status.textContent = reason;
  stats.textContent = "Web viewer";
  connect.hidden = connect.disabled = false;
  connect.textContent = "Return to host";
  connect.onclick = () => location.reload();
}

function send(path, data) {
  if (!path || stopped) return;
  path.writer.write(data).catch(() => failed(path));
}

function packet(kind, payload = new Uint8Array()) {
  const data = new Uint8Array(10 + payload.length);
  data[0] = 0x40 | kind;
  view(data).setBigUint64(2, token, true);
  data.set(payload, 10);
  send(active, data);
}

function activate(path) {
  active = path;
  acknowledged = false;
  lastPong = performance.now();
  packet(1);
}

function failed(path) {
  if (!paths.delete(path) || stopped) return;
  path.transport.close();
  if (!path.direct) return stop("Could not keep the connection to the host.");
  candidate = null;
  if (path === active) activate(baseline);
}

async function openPath(offer) {
  const transport = new WebTransport(offer.url, {
    requireUnreliable: true,
    serverCertificateHashes: [{ algorithm: "sha-256", value: new Uint8Array(offer.hash) }],
  });
  const path = { transport, direct: offer.direct, samples: [] };
  paths.add(path);
  const deadline = setTimeout(() => failed(path), 8000);
  transport.closed.then(
    () => failed(path),
    () => failed(path),
  );
  try {
    await transport.ready;
    clearTimeout(deadline);
    if (!paths.has(path) || stopped) return;
    // Allow a short burst during decode, but discard stale video.
    transport.datagrams.incomingMaxAge = 150;
    if ("incomingMaxBufferedDatagrams" in transport.datagrams)
      transport.datagrams.incomingMaxBufferedDatagrams = 256;
    else transport.datagrams.incomingHighWaterMark = 256;
    path.writer = transport.datagrams.writable.getWriter();
    const reader = transport.datagrams.readable.getReader();
    if (path.direct) {
      candidate = path;
      path.started = performance.now();
      baseline.samples = [];
    } else {
      baseline = path;
      activate(path);
      lastFrame = lastPong;
      timer = setInterval(tick, 250);
    }
    while (!stopped) {
      const { value: data, done } = await reader.read();
      if (done) break;
      if (data.length === 9 && data[0] === 0) {
        path.samples.push(performance.now() - view(data).getFloat64(1));
        if (path.samples.length > 5) path.samples.shift();
      } else if (
        active === path &&
        data.length >= 10 &&
        view(data).getBigUint64(2, true) === token
      ) {
        if (data[0] === 0x42) acknowledged = true;
        if (data[0] === 0x44 && data.length === 18) {
          lastPong = performance.now();
          rtt = Math.round(lastPong - view(data).getFloat64(10));
        }
        if (data[0] === 0x50) video(data.subarray(10));
      }
    }
  } catch (error) {
    console.warn("WebTransport", error.message);
  } finally {
    clearTimeout(deadline);
    failed(path);
  }
}

let ticks = 0;
function tick() {
  const now = performance.now();
  const stamp = new Uint8Array(9);
  view(stamp).setFloat64(1, now);
  if (candidate && candidate !== active) {
    send(baseline, stamp);
    send(candidate, stamp);
    const median = (path) => [...path.samples].sort((a, b) => a - b)[2];
    if (candidate.samples.length === 5 && baseline.samples.length === 5) {
      if (median(candidate) < median(baseline) * 0.9) activate(candidate);
      else failed(candidate);
    } else if (now - candidate.started > 3500) failed(candidate);
  }
  if (active.direct) {
    if (now - lastPong > 1250) failed(active);
    else if (ticks % 8 === 0) send(baseline, stamp);
  } else if (now - lastPong > 6000) return stop("The host stopped responding.");
  if (!acknowledged) packet(1);
  packet(3, stamp.subarray(1));
  if (canvas.hidden && now - lastFrame > 10000) return stop("The host did not send a picture.");
  if (++ticks % 4 !== 0) return;
  if (needKey && !pending.size) packet(0x21);
  const report = new Uint8Array(10);
  view(report).setUint32(0, received, true);
  view(report).setUint32(4, lost, true);
  view(report).setUint16(8, rtt, true);
  packet(0x22, report);
  stats.textContent = [
    active.direct ? "Direct" : "Tailscale",
    rtt + " ms",
    displayed + " fps",
    control ? "" : "View only",
  ]
    .filter(Boolean)
    .join(" · ");
  received = lost = displayed = 0;
}

// Keep a short reordering window. Ask for missing fragments before abandoning
// the reference chain. A complete new keyframe can always skip a gap.
const pending = new Map();
let next = null,
  needKey = true,
  lastRequest = -Infinity;
function recover() {
  pending.clear();
  next = null;
  needKey = true;
  if (performance.now() - lastRequest > 350) {
    packet(0x21);
    lastRequest = performance.now();
  }
}

function repair() {
  if (stopped || !pending.size) return;
  const now = performance.now();
  const frame = pending.get(next);
  if (!frame) return;
  if (now - frame.arrived > (frame.key ? 420 : 180)) {
    lost++;
    recover();
    return;
  }
  if (now - frame.arrived < 16 || now - frame.requested < Math.max(45, rtt)) return;
  const request = new Uint8Array(4 + 256 * 2);
  const fields = view(request);
  fields.setUint32(0, next, true);
  let length = 4;
  for (let i = 0; i < frame.parts.length && length < request.length; i++) {
    if (!frame.parts[i]) {
      fields.setUint16(length, i, true);
      length += 2;
    }
  }
  packet(0x24, request.subarray(0, length));
  frame.requested = now;
}

function emptyFrame() {
  return { parts: [], size: 0, count: 0, arrived: performance.now(), requested: -Infinity };
}

function video(data) {
  if (data.length < 5) return;
  const fields = view(data);
  const seq = fields.getUint32(0, true);
  const flags = data[4];
  const key = !!(flags & 1);
  if (flags & 8) {
    if (next !== null && seq !== next && (seq - next) >>> 0 < 0x80000000 && !pending.has(next))
      pending.set(next, emptyFrame());
    return;
  }
  if (needKey && !key && !pending.size) return recover();
  if (next === null) next = seq;
  const distance = (seq - next) >>> 0;
  if (distance > 0x7fffffff) return;
  if (distance > 12) {
    lost++;
    recover();
    if (!key) return;
    next = seq;
  }
  const offset = 5 + (flags & 2 ? 4 : 0) + (flags & 4 ? 8 : 0);
  if (data.length <= offset) return;
  const part = flags & 2 ? fields.getUint16(5, true) : 0;
  const total = flags & 2 ? fields.getUint16(7, true) : 1;
  if (part >= total || total > 8192) return;
  if (!pending.has(next)) pending.set(next, emptyFrame());
  if (!pending.has(seq)) pending.set(seq, emptyFrame());
  const frame = pending.get(seq);
  if (!frame.parts.length) {
    frame.parts.length = total;
    frame.key = key;
  }
  if (frame.parts[part] || total !== frame.parts.length || key !== frame.key) return;
  frame.parts[part] = data.subarray(offset);
  frame.size += data.length - offset;
  if (++frame.count !== total) return;
  if (key && seq !== next) {
    for (const id of pending.keys())
      if ((seq - id) >>> 0 < 0x80000000 && id !== seq) pending.delete(id);
    lost++;
    next = seq;
  }
  while (pending.size) {
    if (!pending.has(next)) pending.set(next, emptyFrame());
    const ready = pending.get(next);
    if (!ready.count || ready.count !== ready.parts.length) return;
    if (decoder.decodeQueueSize > 6 && videoConfig.optimizeForLatency) {
      // Some software decoders need frame parallelism to sustain 60 fps.
      videoConfig.optimizeForLatency = false;
      decoder.configure(videoConfig);
      return recover();
    }
    if (decoder.decodeQueueSize > 12 || (needKey && !ready.key)) return recover();
    const bytes = new Uint8Array(ready.size);
    let at = 0;
    for (const chunk of ready.parts) {
      bytes.set(chunk, at);
      at += chunk.length;
    }
    decoder.decode(
      new EncodedVideoChunk({
        type: ready.key ? "key" : "delta",
        timestamp: Math.round(performance.now() * 1000),
        data: bytes,
      }),
    );
    received++;
    needKey = false;
    pending.delete(next);
    next = (next + 1) >>> 0;
  }
}

function display(frame) {
  if (!stopped) {
    if (canvas.width !== frame.displayWidth || canvas.height !== frame.displayHeight) {
      canvas.width = frame.displayWidth;
      canvas.height = frame.displayHeight;
    }
    context.drawImage(frame, 0, 0);
    displayed++;
    lastFrame = performance.now();
    if (canvas.hidden) {
      $("section").hidden = true;
      canvas.hidden = false;
      fullscreen.hidden = !document.fullscreenEnabled;
      canvas.focus();
    }
  }
  frame.close();
}

function controls() {
  const reliable = (data) => {
    if (control && socket.readyState === WebSocket.OPEN) socket.send(data);
  };
  function position(event, data, offset) {
    const rect = canvas.getBoundingClientRect();
    const unit = (n) => Math.round(Math.max(0, Math.min(1, n)) * 65535);
    view(data).setUint16(offset, unit((event.clientX - rect.left) / rect.width), true);
    view(data).setUint16(offset + 2, unit((event.clientY - rect.top) / rect.height), true);
    return data;
  }
  canvas.onpointermove = (event) =>
    packet(0x20, position(event, new Uint8Array([1, 0, 0, 0, 0]), 1));
  canvas.oncontextmenu = (event) => event.preventDefault();
  canvas.onpointerdown = canvas.onpointerup = (event) => {
    event.preventDefault();
    if (event.button < 0 || event.button > 2) return;
    const down = event.type === "pointerdown";
    if (down) {
      canvas.focus();
      canvas.setPointerCapture(event.pointerId);
    }
    reliable(position(event, new Uint8Array([3, event.button | (down ? 0 : 128), 0, 0, 0, 0]), 2));
  };
  canvas.addEventListener(
    "wheel",
    (event) => {
      event.preventDefault();
      const data = position(event, new Uint8Array(22), 1);
      data[0] = 4;
      data[5] = 0x88;
      const scale = [1, 16, canvas.clientHeight][event.deltaMode];
      view(data).setFloat64(6, event.deltaX * scale);
      view(data).setFloat64(14, event.deltaY * scale);
      reliable(data);
    },
    { passive: false },
  );
  const encoder = new TextEncoder();
  window.onkeydown = window.onkeyup = (event) => {
    if (canvas.hidden || document.activeElement !== canvas) return;
    event.preventDefault();
    if (event.repeat) return;
    const code = encoder.encode(event.code);
    const key = encoder.encode(event.key);
    if (!key.length || key.length > 255 || code.length > 255) return;
    reliable(
      new Uint8Array([
        13,
        Number(event.type === "keyup"),
        code.length,
        key.length,
        ...code,
        ...key,
      ]),
    );
  };
  window.onblur = canvas.onblur = canvas.onpointercancel = () => reliable(new Uint8Array([7]));
}

async function start() {
  connect.disabled = true;
  disconnect.hidden = false;
  status.textContent = "Connecting…";
  decoder = new VideoDecoder({ output: display, error: () => stop("Could not decode the video.") });
  decoder.configure(videoConfig);
  socket = new WebSocket("/v1/connect?web=1&udp=1&codecs=h264&audio=0&maxFps=60");
  socket.onclose = () => stop("Connection closed.");
  socket.onmessage = (event) => {
    if (stopped || typeof event.data !== "string") return;
    const message = JSON.parse(event.data);
    if (message.type === "hello") {
      if (message.udp?.codec !== "h264") return stop("This host cannot stream H.264.");
      token = BigInt("0x" + message.udp.token);
      control = message.host.remoteInput && message.host.viewer.mayControl;
      if (control) controls();
    } else if (message.type === "web-path") {
      openPath(message).catch(() => {
        if (!message.direct) stop("Could not start WebTransport.");
      });
    } else if (message.type === "web-closed" || message.type === "end") {
      stop("The host ended the connection.");
    }
  };
  const repairs = setInterval(repair, 15);
  socket.addEventListener("close", () => clearInterval(repairs));
}

fullscreen.onclick = () =>
  $("main")
    .requestFullscreen()
    .then(() => canvas.focus())
    .catch(() => (fullscreen.hidden = true));
disconnect.onclick = () => stop("Disconnected.");
window.addEventListener("pagehide", () => stop("Disconnected."));
try {
  if (!window.isSecureContext) throw Error("Open the host over HTTPS.");
  if (
    !window.WebTransport ||
    !window.VideoDecoder ||
    !(await VideoDecoder.isConfigSupported(videoConfig)).supported
  )
    throw Error("Use a browser with WebTransport and H.264 decoding.");
  const response = await fetch("/v1/info");
  if (!response.ok) throw Error("Could not access this host.");
  const host = await response.json();
  $("h1").textContent = host.hostName;
  document.title = host.hostName + " · nanoctl";
  status.textContent = "Connecting will end any other session on this computer.";
  connect.hidden = false;
  connect.onclick = () => start().catch(() => stop("Could not start the viewer."));
} catch (error) {
  status.textContent = error.message;
}
