"""Measure TCP_NODELAY effects through a WSL netem-delayed link.

This Windows-side harness uses the WSL VM as the remote endpoint and applies
outbound netem delay inside WSL. The delay primarily postpones TCP ACKs, which
is exactly the condition that makes Nagle batch small interactive writes.

Example:
    python scripts/bench_tcp_nodelay_wsl.py --ack-delay-ms 100
"""

from __future__ import annotations

import argparse
import json
import math
import os
import queue
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

SERVER_SOURCE = r'''
import json
import socket
import sys
import time

port = int(sys.argv[1])
count = int(sys.argv[2])
listener = socket.socket()
listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
listener.bind(("0.0.0.0", port))
listener.listen(1)
print("READY", flush=True)
conn, _ = listener.accept()
conn.settimeout(10)
buf = b""
times = []
t0 = None
while len(times) < count:
    chunk = conn.recv(65536)
    if not chunk:
        break
    if t0 is None:
        t0 = time.perf_counter()
    now = time.perf_counter() - t0
    buf += chunk
    while b"\n" in buf:
        line, buf = buf.split(b"\n", 1)
        if line:
            times.append(now)
print(json.dumps({"times": times}), flush=True)
'''


def wsl_path(path: Path) -> str:
    text = str(path.resolve())
    drive = text[0].lower()
    rest = text[2:].replace("\\", "/")
    return f"/mnt/{drive}/{rest}"


def wsl_executable() -> str:
    system32 = Path(os.environ.get("SystemRoot", r"C:\Windows")) / "System32" / "wsl.exe"
    return str(system32) if system32.exists() else "wsl"


def run_wsl(args: list[str], distro: str, **kwargs) -> subprocess.CompletedProcess:
    return subprocess.run(
        [wsl_executable(), "-d", distro, "-u", "root", "--", *args],
        capture_output=True,
        text=True,
        timeout=10,
        **kwargs,
    )


def set_ack_delay(distro: str, interface: str, delay_ms: float | None) -> None:
    if delay_ms is None:
        command = f"tc qdisc del dev {interface} root 2>/dev/null || true"
    else:
        command = f"tc qdisc replace dev {interface} root netem delay {delay_ms:g}ms"
    result = run_wsl(["sh", "-lc", command], distro)
    if result.returncode != 0:
        raise RuntimeError(f"failed to configure WSL netem: {result.stderr.strip()}")


def read_ready(proc: subprocess.Popen, timeout: float) -> None:
    lines: queue.Queue[str] = queue.Queue()

    def reader() -> None:
        if proc.stdout is not None:
            line = proc.stdout.readline()
            lines.put(line)

    thread = threading.Thread(target=reader, daemon=True)
    thread.start()
    try:
        line = lines.get(timeout=timeout)
    except queue.Empty as exc:
        proc.kill()
        raise RuntimeError("timed out waiting for the WSL TCP probe server") from exc
    if line.strip() != "READY":
        proc.kill()
        raise RuntimeError(f"WSL TCP probe server failed before readiness: {line!r}")


def run_trial(
    server_script: Path,
    distro: str,
    interface: str,
    port: int,
    nodelay: bool,
    count: int,
    interval_ms: float,
) -> list[float]:
    proc = subprocess.Popen(
        [
            wsl_executable(),
            "-d",
            distro,
            "-u",
            "root",
            "--",
            "python3",
            wsl_path(server_script),
            str(port),
            str(count),
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        read_ready(proc, 5)
        host = wsl_host(distro, interface)
        sock = socket_create(host, port)
        try:
            sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1 if nodelay else 0)
            interval = interval_ms / 1000.0
            start = time.perf_counter()
            for index in range(count):
                target = start + index * interval
                while True:
                    remaining = target - time.perf_counter()
                    if remaining <= 0:
                        break
                    if remaining > 0.002:
                        time.sleep(remaining - 0.001)
                sock.sendall(f"event-{index:04d}\n".encode("ascii"))
            sock.shutdown(socket.SHUT_WR)
        finally:
            sock.close()
        stdout, stderr = proc.communicate(timeout=10)
    except Exception:
        proc.kill()
        proc.communicate()
        raise
    if proc.returncode != 0:
        raise RuntimeError(f"WSL TCP probe server exited with {proc.returncode}: {stderr.strip()}")
    json_lines = [line for line in stdout.splitlines() if line.startswith("{")]
    if not json_lines:
        raise RuntimeError(f"WSL TCP probe server produced no result: {stdout!r}")
    return [float(value) for value in json.loads(json_lines[-1])["times"]]


def wsl_host(distro: str, interface: str) -> str:
    cache_key = (distro, interface)
    cached = getattr(wsl_host, "cached", {})
    if cache_key in cached:
        return cached[cache_key]
    result = run_wsl(["ip", "-4", "-o", "addr", "show", "dev", interface], distro)
    if result.returncode != 0 or not result.stdout.strip():
        raise RuntimeError(f"could not discover WSL address: {result.stderr.strip()}")
    fields = result.stdout.strip().splitlines()[0].split()
    try:
        host = fields[fields.index("inet") + 1].split("/", 1)[0]
    except (ValueError, IndexError) as exc:
        raise RuntimeError(f"could not parse WSL address from {result.stdout!r}") from exc
    cached[cache_key] = host
    setattr(wsl_host, "cached", cached)
    return host


def socket_create(host: str, port: int):
    return socket.create_connection((host, port), timeout=5)


def percentile(samples: list[float], p: float) -> float:
    if not samples:
        return math.nan
    ordered = sorted(samples)
    return ordered[min(len(ordered) - 1, math.ceil(p / 100.0 * len(ordered)) - 1)]


def stats(samples: list[float]) -> dict[str, float]:
    return {
        "mean_ms": statistics.mean(samples),
        "p50_ms": percentile(samples, 50),
        "p95_ms": percentile(samples, 95),
        "max_ms": max(samples),
    }


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--distro", default="Ubuntu")
    parser.add_argument("--interface", default="eth0")
    parser.add_argument("--port", type=int, default=45678)
    parser.add_argument("--ack-delay-ms", type=float, default=100.0)
    parser.add_argument("--interval-ms", type=float, default=25.0)
    parser.add_argument("--events", type=int, default=8)
    parser.add_argument("--blocks", type=int, default=3)
    parser.add_argument("--report", default=None)
    args = parser.parse_args()

    if os.name != "nt":
        raise RuntimeError("this harness must run on the Windows host side of WSL")

    with tempfile.TemporaryDirectory(prefix="nanoctl-nagle-probe-") as temp:
        server_script = Path(temp) / "tcp_probe_server.py"
        server_script.write_text(SERVER_SOURCE, encoding="utf-8")
        trials = []
        set_ack_delay(args.distro, args.interface, args.ack_delay_ms)
        try:
            sequence = []
            for block in range(args.blocks):
                sequence.extend(
                    [
                        (block, 0, False),
                        (block, 0, True),
                        (block, 1, True),
                        (block, 1, False),
                    ]
                )
            for ordinal, (block, replication, nodelay) in enumerate(sequence):
                times = run_trial(
                    server_script,
                    args.distro,
                    args.interface,
                    args.port,
                    nodelay,
                    args.events,
                    args.interval_ms,
                )
                interval = args.interval_ms / 1000.0
                extra_ms = [(value - index * interval) * 1000.0 for index, value in enumerate(times)]
                trials.append(
                    {
                        "ordinal": ordinal,
                        "block": block,
                        "replication": replication,
                        "nodelay": nodelay,
                        "arrival_ms": [value * 1000.0 for value in times],
                        "extra_queue_ms": extra_ms,
                    }
                )
                print(
                    f"{ordinal + 1}/{len(sequence)} nodelay={int(nodelay)} "
                    f"mean-extra={statistics.mean(extra_ms):.2f}ms max-extra={max(extra_ms):.2f}ms"
                )
        finally:
            set_ack_delay(args.distro, args.interface, None)

    grouped = {}
    for nodelay in (False, True):
        samples = [
            sample
            for trial in trials
            if trial["nodelay"] == nodelay
            for sample in trial["extra_queue_ms"]
        ]
        grouped[str(nodelay)] = stats(samples)
    report = {
        "scenario": {
            "ack_delay_ms": args.ack_delay_ms,
            "event_interval_ms": args.interval_ms,
            "events_per_trial": args.events,
            "blocks": args.blocks,
        },
        "extra_queue_ms": grouped,
        "trials": trials,
    }
    output = json.dumps(report, indent=2)
    if args.report:
        Path(args.report).write_text(output + "\n", encoding="utf-8")
    print("extra queueing milliseconds:")
    for nodelay in ("False", "True"):
        row = grouped[nodelay]
        print(
            f"TCP_NODELAY={nodelay}: mean={row['mean_ms']:.2f} "
            f"p50={row['p50_ms']:.2f} p95={row['p95_ms']:.2f} max={row['max_ms']:.2f}"
        )
    if args.report:
        print(f"report: {args.report}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
