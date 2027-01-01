const $ = (selector) => document.querySelector(selector);
const canvas = $("canvas");
const stage = $("main");
const menu = $("#controls");
const fps = $("#fps");
const size = $("#size");
const bitrate = $("#bitrate");

// Measure what this tab can present. Ignore hidden tabs and resample on a move or resize.
function measure(signal, done) {
  let frame, last;
  const samples = [];
  function tick(now) {
    if (signal.aborted || document.hidden) return;
    if (last !== undefined && now > last) samples.push(now - last);
    last = now;
    if (samples.length < 24) {
      frame = requestAnimationFrame(tick);
      return;
    }
    const interval = samples.sort((a, b) => a - b)[12];
    const hz = Math.round(1000 / interval);
    if (hz >= 30) done(Math.min(hz, 240));
  }
  frame = requestAnimationFrame(tick);
  return () => cancelAnimationFrame(frame);
}

// The next visit starts with the same picture and mouse settings.
export function rememberChoices() {
  const selects = ["size", "fps", "bitrate", "scroll", "speed", "codec"].map((id) => $("#" + id));
  for (const select of selects) {
    const key = "nanoctl." + select.id;
    try {
      const saved = localStorage.getItem(key);
      if ([...select.options].some((option) => option.value === saved)) select.value = saved;
      select.addEventListener("change", () => localStorage.setItem(key, select.value));
    } catch {
      return; // Storage is blocked. Everything else works without it.
    }
  }
}

export function sessionControls(host, control, send, notify, signal) {
  const button = $("#settings");
  const display = $("#display");
  const output = $("#output");
  const options = { signal };
  let timer,
    cancel,
    measured,
    previous,
    bypass = false;
  function quality() {
    const limits = { type: "quality" };
    const maxFps = Number(fps.value) || measured;
    if (maxFps) limits.maxFps = maxFps;
    if (bitrate.value) limits.maxBitrateKbps = Number(bitrate.value);
    if (size.value === "fit") {
      const px = (n) => 2 * Math.ceil((n * devicePixelRatio) / 2);
      const w = px(stage.clientWidth),
        h = px(stage.clientHeight);
      if (w >= 320 && h >= 240) {
        limits.maxWidth = w;
        limits.maxHeight = h;
      }
    } else if (size.value) {
      limits.maxHeight = Number(size.value);
      limits.maxWidth = Math.round((limits.maxHeight * 16) / 9);
    }
    if (bypass) limits.unlimited = true;
    const json = JSON.stringify(limits);
    if (json !== previous) send(new TextEncoder().encode(json));
    previous = json;
  }
  function sample() {
    cancel?.();
    if (!document.hidden) {
      quality();
      cancel = measure(signal, (hz) => {
        measured = hz;
        fps.options[0].textContent = "Display (" + hz + " fps)";
        quality();
      });
    }
  }
  function resize() {
    clearTimeout(timer);
    timer = setTimeout(sample, 250);
  }
  const observer = new ResizeObserver(resize);
  observer.observe(stage);
  window.addEventListener("resize", resize, options);
  window.addEventListener("focus", resize, options);
  document.addEventListener("visibilitychange", resize, options);
  for (const select of [fps, size, bitrate]) select.addEventListener("change", quality, options);
  const screens = host.displays ?? host.capabilities.displays ?? [];
  display.parentElement.hidden = screens.length < 2;
  display.replaceChildren(
    ...screens.map((d) => new Option(d.name + " · " + d.width + "×" + d.height, d.id)),
  );
  display.addEventListener(
    "change",
    () => send(JSON.stringify({ type: "select-display", displayId: display.value })),
    options,
  );
  function outputs(list, id) {
    output.parentElement.hidden = !control || !list?.length;
    output.replaceChildren(
      new Option("System default", ""),
      ...(list ?? []).map((o) => new Option(o.name, o.id)),
    );
    output.value = id ?? "";
  }
  outputs(host.capabilities.audioOutputs);
  output.addEventListener(
    "change",
    () => send(JSON.stringify({ type: "select-audio-output", outputId: output.value || null })),
    options,
  );
  button.hidden = false;
  menu.addEventListener(
    "toggle",
    () => {
      if (!menu.matches(":popover-open") && !canvas.hidden) canvas.focus();
    },
    options,
  );
  sample();
  signal.addEventListener(
    "abort",
    () => {
      observer.disconnect();
      clearTimeout(timer);
      cancel?.();
      menu.hidePopover();
      button.hidden = true;
      fps.options[0].textContent = "Display";
    },
    { once: true },
  );
  return (message) => {
    if (message.type === "limits") {
      bypass = message.bypass;
      quality();
    }
    if (message.type === "display") {
      display.value = message.selectedId;
      if (!message.accepted) notify("Could not switch displays.");
    }
    if (message.type === "audio-outputs") outputs(message.outputs, message.selectedId);
    if (message.type === "av1-encoder" && message.software) notify("AV1 is using the host CPU.");
  };
}
