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

Worktrees share compiled dependencies in `$CARGO_HOME/nanoctl-build`, so a new
worktree only compiles nanoctl itself. Finished binaries stay in each checkout's
own `target`. Builds that share the directory take turns. Run
`bun run clean:builds` to remove nanoctl builds older than three days and keep
the dependencies. `cargo clean` deletes the shared directory for every worktree.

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

### First video frame

Use the release host to encode a single frame. Run the same command with
`--scene text` for the scrolling editor. The example uses a POSIX shell.

```sh
frame=$(mktemp)
nanoctl media-bench --frames 1 --encoder software --codec h264 --scene gaming \
  --width 1920 --height 1080 --seed 1193046 --bitrate-kbps 2000 --fps 60 --bitstream-out "$frame"
NANOCTL_BENCH_KEYFRAME="$frame" cargo test --release --locked --features udp \
  --manifest-path crates/nanoctl-agent/Cargo.toml --bin nanoctl benchmark_startup_delivery \
  -- --ignored --nocapture
rm "$frame"
```

The benchmark runs the production UDP sender on loopback with startup
receipts off and on. It models link capacity and round-trip delay, checks
the reassembled frame byte for byte and compares parity traffic. Each
result is the median of five transfers from the start of sending to arrival
of the last video chunk. It excludes connection setup, encoding, decoding
and display. Use a device test to measure the full time to first picture.

## On-demand PR builds

To build downloadable apps for an open PR, add the `upload-build` label or post
`/upload-build` as a PR conversation comment. `upload-build` without the slash
also works. The requester must have write or admin access to this repository.
The workflow checks current permissions and pins the PR head commit, including
for a fork. A changed head requires a new request. An existing label does not
build later pushes automatically. Remove and add the label again, or post a new
command, to request another build.

The `PR builds` workflow produces these artifacts for that commit:

- The Windows x64 release EXE and its SHA-256 checksum.
- The macOS arm64 release binary and its SHA-256 checksum.
- The iOS simulator app ZIP.
- An unsigned iOS device archive ZIP. Sign it with your Apple team before
  installing it on an iPhone. The workflow needs no signing credentials.

Download them from the workflow run's summary or Artifacts section. Artifacts
expire after seven days. They include the source commit; desktop and iOS
packages also include checksums. These builds do not create a release or install
anything. Normal PR checks do not run these full app builds.

The comment handler only reads workflow code from the default branch and can
dispatch builds. Build jobs use a read-only token, do not persist checkout
credentials, and do not save caches. They never receive signing secrets.
The comment command becomes available after these workflow files reach the
default branch. The workflow also has a manual PR-number input in Actions.

Run the request authorization tests locally with:

```sh
bun test scripts/pr-builds.test.ts
```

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
