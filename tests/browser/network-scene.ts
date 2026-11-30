/** Self-contained so Playwright can run it in the captured desktop page. */
export function startNetworkScene(): void {
  const canvas = document.querySelector("canvas")!;
  canvas.width = 1440;
  canvas.height = 1080;
  const context = canvas.getContext("2d")!;
  const state = { enabled: true, paints: 0 };
  (window as unknown as { badNetworkMotion: typeof state }).badNetworkMotion = state;
  const render = () => {
    if (state.enabled) {
      state.paints += 1;
      context.fillStyle = "#121820";
      context.fillRect(0, 0, canvas.width, canvas.height);
      // Dense scrolling text exercises desktop detail as well as movement.
      // Moving panels add changing regions that cannot all use scroll prediction.
      context.font = "16px monospace";
      const scroll = (state.paints * 4) % 20;
      for (let row = 0; row < 56; row += 1) {
        const line = row + Math.floor(state.paints / 5);
        context.fillStyle = row % 3 === 0 ? "#b2d9ff" : "#d8dee8";
        context.fillText(
          `${line.toString().padStart(5)}  const frame${line % 97} = await receiver.read({ sequence: ${line * 31}, repair: true });`,
          12,
          row * 20 - scroll,
        );
      }
      for (let index = 0; index < 32; index += 1) {
        const x = (state.paints * (3 + (index % 5)) + index * 173) % canvas.width;
        const y = (state.paints * (2 + (index % 3)) + index * 97) % canvas.height;
        context.fillStyle = `hsl(${(state.paints * 7 + index * 31) % 360} 90% 55%)`;
        context.fillRect(x, y, 90 + (index % 4) * 30, 34 + (index % 3) * 24);
      }
    }
    requestAnimationFrame(render);
  };
  requestAnimationFrame(render);
}
