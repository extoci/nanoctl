# Unified performance benchmark engine

One entry point runs selected benchmark suites for two Git revisions, alternates
baseline/candidate order on the same machine, validates the evidence schema, and
writes machine-readable JSON plus a standalone HTML report.

```sh
bun run bench -- compare \
  --baseline origin/master \
  --candidate HEAD \
  --suites synthetic,rust-transport,desktop-video \
  --workloads gaming-1080p60,network-impaired-1080p60 \
  --repeat 3 \
  --samples 32 \
  --out artifacts/perfbench/demo
```

Useful smaller commands:

```sh
bun run bench -- inventory
bun run bench -- validate artifacts/perfbench/demo/evidence/*.json
```

## Suites

- `synthetic` — portable harness components for input delivery, capture,
  conversion, access-unit formation, controlled transport, reassembly, decode
  expansion, presentation pacing, audio framing, loopback connection setup, and
  a composed synthetic complete path. These results are explicit simulation or
  loopback reference evidence. They are useful for harness regression and for
  exercising evidence handling, never for hardware/production claims.
- `rust-transport` — production UDP packetization, incremental FEC, repair-cache,
  and pacing hot paths from `udp_perf_benchmark.rs`. Network loss rates select
  the production FEC policy; socket transmit/receive remains outside the
  measurement boundary.
- `desktop-video` — production desktop UDP reassembly/FEC repair under controlled
  loss plus real VideoToolbox H.264/AV1 decode fixtures when the platform and
  ffmpeg support them. Network queueing is a deterministic shared-link model;
  decode is production component evidence. This suite is expensive because it
  builds the desktop test binary.
- `windows-input` — the existing production Windows input benchmark. It moves
  the real cursor and injects real input, so it is never selected implicitly.
  On non-Windows platforms the suite records explicit unsupported evidence
  rather than zero latency.

## Workloads

The portable workload definitions cover realistic gaming-shaped high motion,
scrolling code/editor text, idle-to-motion transitions, concurrent audio/input,
and controlled loss, jitter, reordering, RTT, and bandwidth. Video shapes are
1080p60 or larger in production adapters. Generated scene bytes are created
outside timed regions.

## Evidence semantics

Every run records hardware, OS, build/toolchain, commit SHA, workload config,
warm-up/sample counts, failures, drops, throughput where available, CPU/RSS
measurement boundaries, clock domains, timing uncertainty, instrumentation
overhead, raw artifacts, and cleanup actions. Stage records carry p50/p95/p99,
mean confidence intervals when raw samples exist, raw samples when the underlying
benchmark emits them, and aggregate-only markers when an existing Rust benchmark
emits only aggregate percentiles.

Missing samples, timeouts, failed delivery, expired frames, and unsupported
hardware are explicit. They never become successful zero-latency samples. The
validator rejects all-zero successful sample sets, percentile tampering, low
sample coverage, unsupported records carrying successful samples, and failed
records with impossible complete coverage.

Latency uses one monotonic clock domain per component (`performance.now` in the
portable harness, `Instant` in Rust). Wall-clock timestamps are metadata only.
Cross-machine latency claims require explicit clock synchronization and are not
inferred from loopback evidence. Simulated network reassembly can verify the
simulation or the production code inside that simulation, but it cannot verify
physical hardware, OS input injection, display scanout, iPhone behavior, Windows
GPU behavior, or a complete production path.

## Claims inventory

`claims.json` inventories documentation and recent performance-PR claims with
metric, measurement boundary, workload, baseline, acceptance rule, and recorded
evidence. `compare` evaluates each claim as `verified`, `failed`, or
`unverified`. Evidence outside the claim's accepted evidence classes is
unverified; in particular, simulation cannot verify a hardware claim.

## Execution bounds and cleanup

External commands have hard timeouts and are killed as process trees. Git
worktrees are removed after use. Cargo uses `.perfbench-cache/cargo-target` as a
reusable build cache; benchmark output directories contain only evidence,
reports and raw output. Temporary Git worktrees live outside the repository so test discovery never scans their nested test files, and are removed after use. The portable
suite creates no windows and injects no input. `windows-input` delegates input
state/window cleanup to the existing Windows benchmark and remains explicit
opt-in.

## Production tracing coordination

The engine does not modify production tracing or add always-on instrumentation.
Existing opt-in production benchmarks are invoked as external commands. Any
future production trace hooks in the latency or negotiation paths should be
coordinated with the agents owning those paths before being added here.

Claims require exact selectors for the suite, implementation, platform, metric,
measurement boundary, workload and path type. Missing requirements leave a claim
unverified. Broad inventory hints do not prove a claim. Reference and simulation
evidence cannot verify hardware claims. Each comparison requires all planned
repetitions with complete probe accounting. Confidence intervals and displayed
deltas both use the median of per-run statistics.
