# Testing

## Source and protocol

```sh
bun install --frozen-lockfile
bun run fmt:check
bun run lint
bun run typecheck
bun run test
bun run audit
cargo test --locked --features udp --manifest-path crates/nanoctl-agent/Cargo.toml
```

The UDP tests use real loopback sockets to verify bootstrap, ping, packet
repair, and recovery of bitrate after congestion. The shared input queue tests
cover ordered key/text bursts, the final gamepad release under queue pressure,
and independent pointer, touch, and motion lanes.

## Native hosts

On Windows and macOS, run:

```sh
cargo clippy --all-targets --features udp --manifest-path crates/nanoctl-agent/Cargo.toml -- -D warnings
cargo clippy --all-targets --features media --manifest-path crates/nanoctl-agent/Cargo.toml -- -D warnings
cargo test --features media --manifest-path crates/nanoctl-agent/Cargo.toml
cargo build --release --locked --features media --manifest-path crates/nanoctl-agent/Cargo.toml
```

Windows CI also builds a debug host and runs `scripts/verify-udp-gamepad.ts`.
This test exercises reliable controller attachment, UDP button press/release,
and reliable detach through the real host input path with its debug device backend.

`nanoctl media-smoke --seconds 30 --json` exercises real capture and encoding.
Use `--require-hardware` when software fallback would invalidate the result,
and `--psnr` when measuring decoded image quality rather than throughput.
Browser and loopback-WebRTC benchmark jobs have been removed.

## iPhone

Generate the Xcode project with `xcodegen` in `apps/ios`, then run its test scheme
with Xcode 26 or newer. CI tests an iPhone simulator and can build an unsigned
archive for a physical device. Signing is required before device installation.

Tests cover video reassembly, actual H.264 decoding after packet repair,
sequence wrap, UDP-only recovery decisions, input encoding, and controller
feedback vectors. A physical acceptance run must verify sustained motion,
audio, touch/keyboard, and a real controller against the Windows driver and game.
Check that bitrate recovers after congestion and that packet loss does not
select another codec or transport. Simulator and mock-driver results do not
replace that device test.
