import { repairFrame } from "./fec.js";
import { rememberChoices, sessionControls } from "./controls.js";
import { soundPlayer, supportsSound } from "./audio.js";
import { enableControllers } from "./controllers.js";
import { recorder } from "./recorder.js";

const $ = (selector) => document.querySelector(selector);
const canvas = $("canvas");
const context = canvas.getContext("2d", { alpha: false, desynchronized: true });
const status = $("p");
const connect = $("#connect");
const fullscreen = $("#fullscreen");
const disconnect = $("#disconnect");
const stats = $("#stats");
const codecChoice = $("#codec");
// UDP v1 wire tags, including the version bits. See udp_transport::PacketKind.
const wire = {
  hello: 0x41,
  helloAck: 0x42,
  ping: 0x43,
  pong: 0x44,
  video: 0x50,
  audio: 0x51,
  fec: 0x52,
  input: 0x60,
  keyframe: 0x61,
  stats: 0x62,
  feedback: 0x63,
  repair: 0x64,
};
const formats = {
  av1: ["av01.0.08M.08"],
  hevc: ["hev1.1.6.L123.B0", "hvc1.1.6.L123.B0"],
  h264: ["avc1.64002a"],
};
const labels = { av1: "AV1", hevc: "HEVC", h264: "H.264" };

// No description: the host sends Annex B for H.26x and low-overhead OBUs for AV1.
async function probe(id) {
  for (const hardwareAcceleration of ["prefer-hardware", "no-preference"]) {
    for (const codec of formats[id]) {
      const config = { codec, hardwareAcceleration, optimizeForLatency: true };
      try {
        if ((await VideoDecoder.isConfigSupported(config)).supported)
          return { id, config, hardware: hardwareAcceleration === "prefer-hardware" };
      } catch {
        // Some browsers reject unsupported profiles instead of returning false.
      }
    }
  }
  return null;
}
const view = (data) => new DataView(data.buffer, data.byteOffset, data.byteLength);

// Waits between attempts to get a lost session back, in milliseconds.
const RETRIES = [500, 1000, 2000, 4000, 8000, 8000, 8000];
let attempts = 0;

function start(offers, sound) {
  const events = new AbortController();
  let socket, token, active, baseline, candidate, timer, decoder, videoConfig, selected, pads;
  let host, repairs, updateControls, remoteText, noticeTimer, record, awake;
  const copyText = $("#copy-text");
  const sendText = $("#send-text");
  const notice = $("#notice");

  function notify(message) {
    if (stopped) return;
    notice.textContent = message;
    notice.hidden = false;
    clearTimeout(noticeTimer);
    noticeTimer = setTimeout(() => (notice.hidden = true), 3000);
  }

  function clipboard() {
    if (!host.capabilities.clipboard || !navigator.clipboard) return;
    sendText.hidden = !navigator.clipboard.readText;
    copyText.hidden = !navigator.clipboard.writeText;
    copyText.disabled = remoteText === undefined;
    const options = { signal: events.signal };
    sendText.addEventListener(
      "click",
      async () => {
        try {
          const text = await navigator.clipboard.readText();
          if (stopped || socket.readyState !== WebSocket.OPEN) return;
          if (!text) return notify("No text on this clipboard.");
          const message = JSON.stringify({ type: "clipboard", text });
          if (new TextEncoder().encode(message).length >= 65536)
            return notify("Too much text. Copy a smaller selection.");
          socket.send(message);
          notify("Text sent. Paste it on the remote computer.");
        } catch {
          notify("Allow clipboard access to send text.");
        } finally {
          if (!stopped) canvas.focus();
        }
      },
      options,
    );
    copyText.addEventListener(
      "click",
      async () => {
        if (remoteText === undefined) return;
        try {
          await navigator.clipboard.writeText(remoteText);
          notify("Copied to this device.");
        } catch {
          notify("Allow clipboard access to copy text.");
        } finally {
          if (!stopped) canvas.focus();
        }
      },
      options,
    );
  }

  const mute = $("#sound");
  let player = !sound
    ? null
    : soundPlayer(
        mute,
        (on) => {
          if (socket?.readyState === WebSocket.OPEN) socket.send(new Uint8Array([9, Number(on)]));
        },
        events.signal,
      );
  let stopped = false,
    control = false,
    received = 0,
    lost = 0,
    displayed = 0;
  let rtt = 0,
    lastPong = 0,
    lastFrame = 0,
    lastReset = 0,
    acknowledged = false;
  const paths = new Set();

  const pointerImage = $("#pointer");
  let hot, position;
  function placeCursor() {
    pointerImage.hidden = !position || !hot || canvas.hidden;
    if (pointerImage.hidden) return;
    const x = canvas.offsetLeft + canvas.clientWidth * position[0] - hot[0] / devicePixelRatio;
    const y = canvas.offsetTop + canvas.clientHeight * position[1] - hot[1] / devicePixelRatio;
    pointerImage.style.transform = "translate(" + x + "px," + y + "px)";
  }
  const layout = new ResizeObserver(placeCursor);
  layout.observe(canvas);
  layout.observe($("main"));
  function cursor(message) {
    if (message.image) {
      const { width, height, rgba, hot: point } = message.image;
      if (
        !(width > 0 && width <= 128 && height > 0 && height <= 128) ||
        rgba.length > 88000 ||
        !point
      )
        return;
      let pixels;
      try {
        pixels = Uint8ClampedArray.from(atob(rgba), (c) => c.charCodeAt(0));
      } catch {
        return;
      }
      if (pixels.length !== width * height * 4) return;
      pointerImage.width = width;
      pointerImage.height = height;
      pointerImage.style.width = width / devicePixelRatio + "px";
      pointerImage.getContext("2d").putImageData(new ImageData(pixels, width, height), 0, 0);
      hot = point;
    }
    position = message.position;
    canvas.style.cursor = !position || hot ? "none" : "";
    placeCursor();
  }

  // A screen that goes dark during a controller game or a film is not wanted.
  async function stayAwake() {
    if (stopped || document.hidden || !navigator.wakeLock) return;
    try {
      const lock = await navigator.wakeLock.request("screen");
      if (stopped) lock.release();
      else awake = lock;
    } catch {
      // Low battery, for example.
    }
  }
  document.addEventListener("visibilitychange", () => !canvas.hidden && stayAwake(), {
    signal: events.signal,
  });

  // Only a connection that broke comes back by itself. Anything else is somebody's choice.
  function broke(reason) {
    if (stopped) return;
    const wait = lastFrame || attempts ? RETRIES[attempts] : undefined;
    const sized = document.fullscreenElement;
    stop(reason, false, wait !== undefined && !!sized);
    if (wait === undefined) return (attempts = 0);
    attempts++;
    status.textContent = "Connection lost. Reconnecting…";
    connect.hidden = codecChoice.disabled = true;
    disconnect.hidden = false;
    const again = setTimeout(() => start(offers, sound), wait);
    disconnect.onclick = () => {
      clearTimeout(again);
      attempts = 0;
      disconnect.hidden = true;
      disconnect.onclick = null;
      connect.hidden = codecChoice.disabled = false;
      status.textContent = "Disconnected.";
      if (document.fullscreenElement) document.exitFullscreen();
    };
  }

  function stop(reason, retry = false, keepFullscreen = false) {
    if (stopped) return;
    stopped = true;
    events.abort();
    awake?.release();
    $("#logging").hidden = true;
    layout.disconnect();
    pointerImage.hidden = $("#input").hidden = true;
    canvas.style.cursor = "";
    if (document.pointerLockElement === canvas) document.exitPointerLock();
    clearInterval(timer);
    clearTimeout(noticeTimer);
    remoteText = undefined;
    copyText.hidden = sendText.hidden = notice.hidden = true;
    clearInterval(repairs);
    disconnect.onclick = null;
    if (socket?.readyState === WebSocket.OPEN) socket.send('{"type":"end"}');
    socket?.close();
    for (const path of paths) path.transport.close();
    paths.clear();
    pending.clear();
    canvas.width = 0;
    if (decoder?.state === "configured") decoder.close();
    if (document.fullscreenElement && !keepFullscreen) document.exitFullscreen();
    canvas.hidden = fullscreen.hidden = disconnect.hidden = true;
    $("section").hidden = false;
    status.textContent = reason;
    stats.textContent = "Web viewer";
    if (retry) {
      const remaining = offers.filter((offer) => offer.id !== selected);
      if (remaining.length) return start(remaining, sound);
    }
    codecChoice.disabled = false;
    connect.hidden = connect.disabled = false;
    connect.textContent = "Reconnect";
  }

  function decoderFailed() {
    stop("Could not decode " + labels[selected] + ". Try another codec.", true);
  }

  function send(path, data) {
    if (!path || stopped) return;
    path.writer.write(data).catch(() => failed(path));
  }

  function packet(kind, payload = new Uint8Array()) {
    const data = new Uint8Array(10 + payload.length);
    data[0] = kind;
    if (kind === wire.hello) data[1] = 1; // UDP_CAP_VIDEO_FEC
    view(data).setBigUint64(2, token, true);
    data.set(payload, 10);
    send(active, data);
  }

  function activate(path) {
    const switching = !!active;
    active = path;
    acknowledged = false;
    lastPong = lastFrame = performance.now();
    packet(wire.hello);
    if (switching) resetDecoder();
  }

  function failed(path) {
    if (!paths.delete(path) || stopped) return;
    path.transport.close();
    if (!path.direct) return broke("Could not keep the connection to the host.");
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
        timer = setInterval(tick, 250);
        repairs = setInterval(repair, 15);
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
          if (data[0] === wire.helloAck) acknowledged = true;
          if (data[0] === wire.pong && data.length === 18) {
            lastPong = performance.now();
            rtt = Math.round(lastPong - view(data).getFloat64(10));
            record?.note("udp.rtt_sample", { rtt_ms: rtt });
          }
          if (data[0] === wire.audio) player?.receive(data.subarray(10));
          if (data[0] === wire.video || data[0] === wire.fec)
            video(data.subarray(10), data[0] === wire.fec);
          if (data[0] === wire.feedback) pads?.feedback(data.subarray(10));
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
    } else if (now - lastPong > 6000) return broke("The host stopped responding.");
    if (!acknowledged) packet(wire.hello);
    packet(wire.ping, stamp.subarray(1));
    // A responsive ping does not guarantee that video fits this path.
    // Ask for a fresh reference first, including on an idle desktop.
    const stalled = now - lastFrame;
    if (active.direct && stalled > 4000) return failed(active);
    if (stalled > 10000) return stop("Video stopped. Try another codec.", true);
    if (!canvas.hidden && stalled > 2000 && lastReset <= lastFrame) resetDecoder();
    if (++ticks % 4 !== 0) return;
    if (needKey && !pending.size) packet(wire.keyframe);
    const report = new Uint8Array(10);
    view(report).setUint32(0, received, true);
    view(report).setUint32(4, lost, true);
    view(report).setUint16(8, rtt, true);
    packet(wire.stats, report);
    record?.note("stream.stats", {
      codec: selected,
      path: active.direct ? "direct" : "tailscale",
      fps: displayed,
      received,
      lost,
      rtt_ms: rtt,
      hidden: document.hidden,
    });
    stats.textContent = [
      labels[selected],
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
  // Frames in the decoder, by timestamp. Only while recording.
  const decoding = new Map();
  let lastPart = 0;
  let next = null,
    needKey = true,
    lastRequest = -Infinity;
  function recover() {
    pending.clear();
    next = null;
    needKey = true;
    if (performance.now() - lastRequest > 350) {
      packet(wire.keyframe);
      lastRequest = performance.now();
    }
  }

  function resetDecoder() {
    lastReset = performance.now();
    try {
      decoder.reset();
      decoder.configure(videoConfig);
    } catch {
      return decoderFailed();
    }
    recover();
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
    packet(wire.repair, request.subarray(0, length));
    frame.requested = now;
  }

  function emptyFrame() {
    return { parts: [], size: 0, count: 0, arrived: performance.now(), requested: -Infinity };
  }

  function video(data, fec) {
    if (data.length < 5) return;
    lastPart = performance.now();
    const fields = view(data);
    const seq = fields.getUint32(0, true);
    const flags = data[4];
    const key = !!(flags & 1);
    if (fec !== !!(flags & 16)) return;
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
    const offset = fec ? 10 : 5 + (flags & 2 ? 4 : 0) + (flags & 4 ? 8 : 0);
    if (data.length <= offset) return;
    const part = fec || flags & 2 ? fields.getUint16(5, true) : 0;
    const total = fec || flags & 2 ? fields.getUint16(7, true) : 1;
    if (fec) {
      if (total < 2 || total > 239 || part >= data[9] || data[9] > 16 || data.length > 1172) return;
    } else if (part >= total || total > 8192) return;
    if (!pending.has(next)) pending.set(next, emptyFrame());
    if (!pending.has(seq)) pending.set(seq, emptyFrame());
    const frame = pending.get(seq);
    if (!frame.parts.length) {
      frame.parts.length = total;
      frame.key = key;
    }
    if (total !== frame.parts.length || key !== frame.key || frame.count === total) return;
    if (fec) {
      frame.parity ??= new Map();
      frame.parityCount ??= data[9];
      frame.shardLength ??= data.length;
      if (
        frame.parity.has(part) ||
        frame.parityCount !== data[9] ||
        frame.shardLength !== data.length
      )
        return;
      frame.parity.set(part, data.subarray(offset));
    } else {
      if (frame.parts[part]) return;
      frame.parts[part] = data.subarray(offset);
      frame.size += data.length - offset;
      frame.count++;
    }
    if (frame.count !== total && !repairFrame(frame)) return;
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
        return resetDecoder();
      }
      if (decoder.decodeQueueSize > 12) return resetDecoder();
      if (needKey && !ready.key) return recover();
      const bytes = new Uint8Array(ready.size);
      let at = 0;
      for (const chunk of ready.parts) {
        bytes.set(chunk, at);
        at += chunk.length;
      }
      const timestamp = Math.round(performance.now() * 1000);
      if (record?.on()) {
        if (decoding.size > 64) decoding.clear();
        decoding.set(timestamp, next);
        record.note("video.reassembled", {
          frame_id: next,
          bytes: ready.size,
          keyframe: ready.key,
          parts: ready.parts.length,
          reassembly_us: Math.round((lastPart - ready.arrived) * 1000),
          decode_queue: decoder.decodeQueueSize,
        });
      }
      try {
        decoder.decode(
          new EncodedVideoChunk({
            type: ready.key ? "key" : "delta",
            timestamp,
            data: bytes,
          }),
        );
      } catch {
        return decoderFailed();
      }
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
      const id = decoding.get(frame.timestamp);
      if (id !== undefined) {
        decoding.delete(frame.timestamp);
        const decode_us = Math.round(performance.now() * 1000) - frame.timestamp;
        record.note("video.decode_complete", { frame_id: id, decode_us });
      }
      context.drawImage(frame, 0, 0);
      if (id !== undefined) record.note("video.render_complete", { frame_id: id });
      displayed++;
      lastFrame = performance.now();
      if (canvas.hidden) {
        $("section").hidden = true;
        canvas.hidden = false;
        placeCursor();
        fullscreen.hidden = !document.fullscreenEnabled;
        canvas.focus();
        attempts = 0;
        stayAwake();
        if (control) controls();
      }
    }
    frame.close();
  }

  function controls() {
    clipboard();
    const reliable = (data) => {
      if (control && socket.readyState === WebSocket.OPEN) socket.send(data);
    };
    if (host.capabilities.gamepad && (navigator.getGamepads || navigator.hid)) {
      pads = enableControllers(
        $("#controllers"),
        $("#dualsense"),
        canvas,
        reliable,
        (data) => packet(wire.input, data),
        host.capabilities.gamepadExtended,
        events.signal,
      );
    }
    function position(event, data, offset) {
      const rect = canvas.getBoundingClientRect();
      const unit = (n) => Math.round(Math.max(0, Math.min(1, n)) * 65535);
      view(data).setUint16(offset, unit((event.clientX - rect.left) / rect.width), true);
      view(data).setUint16(offset + 2, unit((event.clientY - rect.top) / rect.height), true);
      return data;
    }
    const options = { signal: events.signal };
    const locked = () => document.pointerLockElement === canvas;
    // Buttons and keys go both ways at once. The datagram does not wait for a lost packet, and the
    // socket makes sure that nothing is missing. The host uses whichever is first.
    let sequence = 0;
    function critical(data) {
      if (!host.capabilities.sequencedInput) return reliable(data);
      const numbered = new Uint8Array(5 + data.length);
      numbered[0] = 20;
      view(numbered).setUint32(1, sequence++, true);
      numbered.set(data, 5);
      packet(wire.input, numbered);
      reliable(numbered);
    }
    const release = () => critical(new Uint8Array([7]));
    const menu = $("#controls");
    const game = $("#game");
    const speed = $("#speed");
    const scroll = $("#scroll");
    let fractionX = 0,
      fractionY = 0;
    $("#input").hidden = false;
    game.hidden = !canvas.requestPointerLock;
    game.addEventListener(
      "click",
      async () => {
        menu.hidePopover();
        canvas.focus();
        try {
          try {
            // The host's own mouse settings apply. Without this, both computers speed it up.
            await canvas.requestPointerLock({ unadjustedMovement: true });
          } catch {
            await canvas.requestPointerLock();
          }
          if (stopped && locked()) document.exitPointerLock();
        } catch {
          notify("Game mouse is unavailable in this browser.");
        }
      },
      options,
    );
    $("#release").addEventListener(
      "click",
      () => {
        release();
        menu.hidePopover();
        canvas.focus();
      },
      options,
    );
    document.addEventListener(
      "pointerlockchange",
      () => {
        release();
        fractionX = fractionY = 0;
        if (locked())
          notify(
            "Game mouse on. " + (systemKeys ? "Hold Esc" : "Press Esc") + " to release the mouse.",
          );
      },
      options,
    );
    // Browsers hold `pointermove` back until they draw. The raw event arrives at once, but not all
    // of them fill in its movement. `pointermove` still sends the last position.
    let rawMovement = false,
      lastMove = 0;
    function move(event) {
      const raw = event.type === "pointerrawupdate";
      if (locked()) {
        if (raw) rawMovement ||= !!(event.movementX || event.movementY);
        if (raw === rawMovement) {
          fractionX += event.movementX * Number(speed.value);
          fractionY += event.movementY * Number(speed.value);
        }
      }
      const now = performance.now();
      if (raw && now - lastMove < 2) return;
      lastMove = now;
      if (!locked()) return packet(wire.input, position(event, new Uint8Array([1, 0, 0, 0, 0]), 1));
      const delta = (n) => Math.max(-32768, Math.min(32767, Math.trunc(n)));
      const dx = delta(fractionX),
        dy = delta(fractionY);
      fractionX %= 1;
      fractionY %= 1;
      if (!dx && !dy) return;
      const data = new Uint8Array(5);
      data[0] = 14;
      view(data).setInt16(1, dx, true);
      view(data).setInt16(3, dy, true);
      packet(wire.input, data);
    }
    canvas.addEventListener("pointerrawupdate", move, options);
    canvas.addEventListener("pointermove", move, options);
    canvas.addEventListener("contextmenu", (event) => event.preventDefault(), options);
    function pointer(event) {
      event.preventDefault();
      // 3 and 4 are back and forward, which older hosts refuse.
      if (event.button < 0 || event.button > (host.capabilities.mouseSideButtons ? 4 : 2)) return;
      const down = event.type === "pointerdown";
      if (locked())
        return critical(new Uint8Array([3, event.button | 64 | (down ? 0 : 128), 0, 0, 0, 0]));
      if (down) {
        canvas.focus();
        canvas.setPointerCapture(event.pointerId);
      }
      critical(
        position(event, new Uint8Array([3, event.button | (down ? 0 : 128), 0, 0, 0, 0]), 2),
      );
    }
    canvas.addEventListener("pointerdown", pointer, options);
    canvas.addEventListener("pointerup", pointer, options);
    // Otherwise the browser itself goes back or forward.
    for (const name of ["mousedown", "mouseup"])
      canvas.addEventListener(
        name,
        (event) => {
          if (event.button > 2) event.preventDefault();
        },
        options,
      );
    canvas.addEventListener(
      "wheel",
      (event) => {
        event.preventDefault();
        const data = locked() ? new Uint8Array(23) : position(event, new Uint8Array(22), 1);
        if (locked()) data[22] = 64;
        data[0] = 4;
        data[5] = 0x88;
        const scale = [1, 16, canvas.clientHeight][event.deltaMode] * Number(scroll.value);
        view(data).setFloat64(6, event.deltaX * scale);
        view(data).setFloat64(14, event.deltaY * scale);
        reliable(data);
      },
      { passive: false, signal: events.signal },
    );
    const encoder = new TextEncoder();
    function sendKey(physical, value, up) {
      const code = encoder.encode(physical);
      const key = encoder.encode(value);
      if (!key.length || key.length > 255 || code.length > 255) return;
      critical(new Uint8Array([13, Number(up), code.length, key.length, ...code, ...key]));
    }
    const mac = /^(macos|darwin)$/i.test(host.platform);
    const meta = ["MetaLeft", "Meta"],
      alt = ["AltLeft", "Alt"],
      tab = ["Tab", "Tab"];
    const shortcuts = mac
      ? [
          ["Spotlight", [meta, ["Space", " "]]],
          ["Switch app", [meta, tab]],
          ["Force Quit", [meta, alt, ["Escape", "Escape"]]],
        ]
      : [
          ["Start menu", [meta]],
          ["Switch app", [alt, tab]],
          [
            "Task Manager",
            [
              ["ControlLeft", "Control"],
              ["ShiftLeft", "Shift"],
              ["Escape", "Escape"],
            ],
          ],
        ];
    // These shortcuts are normally consumed by the browser or local OS.
    $("#keys").replaceChildren(
      ...shortcuts.map(([title, chord]) => {
        const button = document.createElement("button");
        button.textContent = title;
        button.addEventListener(
          "click",
          () => {
            release();
            for (const [code, key] of chord) sendKey(code, key, false);
            for (const [code, key] of [...chord].reverse()) sendKey(code, key, true);
            menu.hidePopover();
            canvas.focus();
          },
          options,
        );
        return button;
      }),
    );
    function keyboard(event) {
      if (canvas.hidden || document.activeElement !== canvas) return;
      event.preventDefault();
      if (event.repeat) return;
      sendKey(event.code, event.key, event.type === "keyup");
    }
    window.addEventListener("keydown", keyboard, options);
    window.addEventListener("keyup", keyboard, options);
    window.addEventListener("blur", release, options);
    canvas.addEventListener("blur", release, options);
    canvas.addEventListener("pointercancel", release, options);
  }

  connect.disabled = codecChoice.disabled = true;
  disconnect.hidden = false;
  status.textContent = "Connecting…";
  disconnect.onclick = () => stop("Disconnected.");
  window.addEventListener("pagehide", () => stop("Disconnected."), { signal: events.signal });
  try {
    const params = new URLSearchParams({
      web: "1",
      cursor: "1",
      udp: "1",
      codecs: offers.map((offer) => offer.id).join(","),
      audio: player ? "1" : "0",
    });
    if (codecChoice.value === "av1") params.set("softwareAv1", "1");
    socket = new WebSocket("/v1/connect?" + params);
  } catch {
    return stop("Could not start the viewer.");
  }
  socket.onclose = () => broke("Connection closed.");
  socket.onmessage = (event) => {
    if (stopped || typeof event.data !== "string") return;
    const message = JSON.parse(event.data);
    if (message.type === "hello") {
      selected = message.udp?.codec;
      const offer = offers.find((offer) => offer.id === selected);
      if (!offer) return stop("No shared codec. Try Auto.");
      host = message.host;
      if (/^(macos|darwin)$/i.test(host.platform)) canvas.style.cursor = "none";
      if (!message.udp.audio) {
        player?.close();
        player = null;
      }
      mute.hidden = !player;
      token = BigInt("0x" + message.udp.token);
      control = host.remoteInput && host.viewer.mayControl;
      updateControls = sessionControls(
        host,
        control,
        (data) => {
          if (socket.readyState === WebSocket.OPEN) socket.send(data);
        },
        notify,
        events.signal,
      );
      if (control && host.capabilities.liveRecording)
        record = recorder(
          host,
          (data) => {
            if (socket.readyState === WebSocket.OPEN) socket.send(data);
          },
          (on) => updateControls({ type: "limits", bypass: on }),
          notify,
          events.signal,
        );
      videoConfig = { ...offer.config };
      try {
        decoder = new VideoDecoder({ output: display, error: decoderFailed });
        decoder.configure(videoConfig);
      } catch {
        decoderFailed();
      }
    } else if (
      message.type === "clipboard" &&
      control &&
      host.capabilities.clipboard &&
      typeof message.text === "string"
    ) {
      remoteText = message.text || undefined;
      copyText.disabled = remoteText === undefined;
    } else if (message.type === "udp-feedback" && pads) {
      pads.configure(Uint8Array.from(atob(message.base64), (c) => c.charCodeAt(0)));
    } else if (message.type === "web-path") {
      openPath(message).catch(() => {
        if (!message.direct) stop("Could not start WebTransport.");
      });
    } else if (message.type === "end") {
      stop("The host ended the connection.");
    } else if (message.type === "cursor") cursor(message);
    else if (message.type === "recording") record?.message(message);
    else updateControls?.(message);
  };
}

// Keep the toolbar in the fullscreen subtree without resizing the video when it opens.
const toolbar = $("#toolbar-toggle");
function collapseToolbar() {
  toolbar.setAttribute("aria-expanded", "false");
}
toolbar.onclick = () => {
  const opening = toolbar.getAttribute("aria-expanded") !== "true";
  toolbar.setAttribute("aria-expanded", String(opening));
  if (opening) toolbar.focus();
  else canvas.focus();
};
canvas.addEventListener("focus", collapseToolbar);
document.addEventListener("pointerlockchange", () => {
  document.body.classList.toggle("locked", document.pointerLockElement === canvas);
});
// In full screen, Chromium can hand over the keys that the browser or computer normally keeps, such
// as Esc, Alt+Tab and the Windows key. Holding Esc still leaves.
let systemKeys = false;
document.addEventListener("fullscreenchange", async () => {
  collapseToolbar();
  fullscreen.textContent = document.fullscreenElement ? "Exit full screen" : "Full screen";
  if (!canvas.hidden) canvas.focus();
  systemKeys = false;
  if (!navigator.keyboard?.lock) return;
  if (!document.fullscreenElement) return navigator.keyboard.unlock();
  try {
    await navigator.keyboard.lock();
    systemKeys = true;
  } catch {
    // The shortcut buttons under Controls still work.
  }
});
fullscreen.onclick = async () => {
  try {
    if (document.fullscreenElement) await document.exitFullscreen();
    else await document.body.requestFullscreen();
  } catch {
    canvas.focus();
  }
};
try {
  if (!window.isSecureContext) throw Error("Open the host over HTTPS.");
  if (!window.WebTransport || !window.VideoDecoder)
    throw Error("Use a browser with WebTransport and WebCodecs.");
  const response = await fetch("/v1/info");
  if (!response.ok) throw Error("Could not access this host.");
  const host = await response.json();
  $("h1").textContent = host.hostName;
  document.title = host.hostName + " · nanoctl";
  const choices = Object.keys(formats).filter((id) => host.capabilities.codecs.includes(id));
  const offers = (await Promise.all(choices.map(probe)))
    .filter(Boolean)
    .sort((a, b) => Number(b.hardware) - Number(a.hardware));
  if (!offers.length) throw Error("This browser and host have no video codec in common.");
  for (const { id } of offers) codecChoice.add(new Option(labels[id], id));
  rememberChoices();
  codecChoice.parentElement.hidden = offers.length < 2;
  status.textContent = "Connecting will end any other session on this computer.";
  const sound = await supportsSound();
  connect.hidden = false;
  connect.onclick = () =>
    start(
      offers.filter((offer) => !codecChoice.value || offer.id === codecChoice.value),
      sound,
    );
} catch (error) {
  status.textContent = error.message;
}
