// One UDP audio payload is a sequence, a 48 kHz sample clock and 20 ms of stereo Opus.
const config = { codec: "opus", sampleRate: 48000, numberOfChannels: 2 };

export async function supportsSound() {
  try {
    return !!window.AudioContext && (await AudioDecoder.isConfigSupported(config)).supported;
  } catch {
    return false;
  }
}

// Create and resume the context inside the Connect gesture, before the handshake.
export function soundPlayer(button, send, signal) {
  let context,
    decoder,
    timer,
    next,
    anchor,
    base,
    enabled = true;
  const pending = new Map();
  const playing = new Set();
  // Chromium can assign continuous timestamps even across missing packets.
  const timestamps = [];

  function clear() {
    clearTimeout(timer);
    timer = next = anchor = undefined;
    pending.clear();
    timestamps.length = 0;
    for (const source of playing) source.stop();
    playing.clear();
    if (decoder?.state === "configured") decoder.reset();
  }

  function close() {
    clear();
    if (decoder && decoder.state !== "closed") decoder.close();
    if (context && context.state !== "closed") context.close().catch(() => {});
    button.hidden = true;
  }

  function failed() {
    if (signal.aborted || !enabled) return;
    enabled = false;
    close();
    send(false);
    button.hidden = false;
    button.disabled = true;
    button.textContent = "Sound unavailable";
  }

  function output(frame) {
    try {
      const stamp = timestamps.shift();
      if (!enabled || signal.aborted || context.state !== "running") return;
      const now = context.currentTime;
      if (stamp === undefined) return;
      // Preserve holes for lost packets. Never replay a backlog after a stall.
      if (anchor === undefined || anchor + stamp < now || anchor + stamp > now + 0.12) {
        for (const source of playing) source.stop();
        playing.clear();
        anchor = now + 0.03 - stamp;
      }
      const buffer = context.createBuffer(
        frame.numberOfChannels,
        frame.numberOfFrames,
        frame.sampleRate,
      );
      for (let i = 0; i < frame.numberOfChannels; i++)
        frame.copyTo(buffer.getChannelData(i), { planeIndex: i, format: "f32-planar" });
      const source = context.createBufferSource();
      source.buffer = buffer;
      source.connect(context.destination);
      source.onended = () => playing.delete(source);
      playing.add(source);
      source.start(anchor + stamp);
    } catch {
      failed();
    } finally {
      frame.close();
    }
  }

  function drain(skip = false) {
    clearTimeout(timer);
    timer = undefined;
    while (pending.size) {
      if (!pending.has(next)) {
        if (!skip) {
          timer = setTimeout(() => drain(true), 22);
          return;
        }
        next = (next + 1) >>> 0;
        continue;
      }
      const packet = pending.get(next);
      pending.delete(next);
      next = (next + 1) >>> 0;
      const timestamp = Math.round((((packet.getUint32(4, true) - base) >>> 0) * 1e6) / 48000);
      try {
        timestamps.push(timestamp / 1e6);
        decoder.decode(
          new EncodedAudioChunk({
            type: "key",
            timestamp,
            data: new Uint8Array(packet.buffer, packet.byteOffset + 8, packet.byteLength - 8),
          }),
        );
      } catch {
        return failed();
      }
    }
  }

  function receive(bytes) {
    if (!enabled || bytes.length <= 8 || context.state !== "running") return;
    const packet = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    const seq = packet.getUint32(0, true);
    if (next !== undefined) {
      const distance = (seq - next) >>> 0;
      if (distance >= 0x80000000 || pending.has(seq)) return;
      if (distance > 5 || timestamps.length > 5) clear();
    }
    if (next === undefined) {
      next = seq;
      base = packet.getUint32(4, true);
      try {
        decoder.configure(config);
      } catch {
        return failed();
      }
    }
    pending.set(seq, packet);
    if (seq === next || !timer) drain();
  }

  function label() {
    button.textContent = enabled ? "Mute" : "Unmute";
    button.disabled = false;
  }
  try {
    context = new AudioContext({ latencyHint: "interactive" });
    decoder = new AudioDecoder({ output, error: failed });
    context.resume().catch(failed);
  } catch {
    close();
    return null;
  }
  signal.addEventListener("abort", close, { once: true });
  label();
  button.addEventListener(
    "click",
    () => {
      enabled = !enabled;
      clear();
      if (enabled) context.resume().catch(failed);
      send(enabled);
      label();
      document.querySelector("canvas").focus();
    },
    { signal },
  );
  return { receive, close };
}
