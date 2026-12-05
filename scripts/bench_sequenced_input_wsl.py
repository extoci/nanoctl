"""Compare ordered TCP input with sequenced TCP+UDP input through WSL netem.

The WSL VM is the sending viewer and this Windows machine is the receiving host.
Outbound netem impairment inside WSL therefore affects client-to-host input
packets directly. The receiver applies input-wire sequence ordering before
recording an event: a fast out-of-order UDP copy is buffered until earlier
sequences arrive, matching the nanoctl host. Reports are excess queueing in
milliseconds after removing the best constant clock/cadence offset.

Example:
    python scripts/bench_sequenced_input_wsl.py --loss-percent 5 --delay-ms 25
"""

from __future__ import annotations

import argparse
import json
import math
import os
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

SERVER_SOURCE = r'''
import json
import select
import socket
import sys
import time

port = int(sys.argv[1])
count = int(sys.argv[2])
tcp = socket.socket()
tcp.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
tcp.bind(("0.0.0.0", port))
tcp.listen(1)
udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
udp.bind(("0.0.0.0", port))
print("READY", flush=True)
conn, _ = tcp.accept()
conn.setblocking(False)
udp.setblocking(False)
next_seq = 0
pending = {}
applied = {}
buf = b""
end = time.perf_counter() + 15


def apply(seq, now):
    global next_seq
    applied[seq] = now
    next_seq = seq + 1


def arrive(seq, now):
    if seq < next_seq:
        return
    if seq > next_seq:
        pending.setdefault(seq, now)
        return
    apply(seq, now)
    while next_seq in pending:
        pending.pop(next_seq)
        apply(next_seq, now)


while len(applied) < count and time.perf_counter() < end:
    ready, _, _ = select.select([conn, udp], [], [], 0.5)
    now = time.perf_counter()
    for sock in ready:
        try:
            lines = []
            if sock is udp:
                data, _ = sock.recvfrom(2048)
                lines = data.splitlines()
            else:
                chunk = sock.recv(65536)
                if chunk:
                    buf += chunk
                    while b"\n" in buf:
                        line, buf = buf.split(b"\n", 1)
                        lines.append(line)
            for line in lines:
                if line:
                    arrive(int(line), now)
        except (BlockingIOError, ValueError):
            pass
print(json.dumps({"events": {str(k): v for k, v in applied.items()}}), flush=True)
'''

CLIENT_SOURCE = r'''
import socket
import sys
import time

mode, host, port = sys.argv[1], sys.argv[2], int(sys.argv[3])
count = int(sys.argv[4])
interval = float(sys.argv[5])
tcp = socket.create_connection((host, port), timeout=5)
tcp.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM) if mode == "seq" else None
started = time.perf_counter()
for index in range(count):
    target = started + index * interval
    while True:
        remaining = target - time.perf_counter()
        if remaining <= 0:
            break
        if remaining > 0.002:
            time.sleep(remaining - 0.001)
    payload = str(index).encode() + b"\n"
    tcp.sendall(payload)
    if udp is not None:
        udp.sendto(payload, (host, port))
time.sleep(0.2)
'''


def wsl_executable() -> str:
    system32 = Path(os.environ.get("SystemRoot", r"C:\Windows")) / "System32" / "wsl.exe"
    return str(system32) if system32.exists() else "wsl"


def run_wsl(args: list[str], distro: str, timeout: float = 30) -> subprocess.CompletedProcess:
    return subprocess.run(
        [wsl_executable(), "-d", distro, "-u", "root", "--", *args],
        capture_output=True,
        text=True,
        timeout=timeout,
    )


def wsl_path(path: Path) -> str:
    text = str(path.resolve())
    drive = text[0].lower()
    rest = text[2:].replace("\\", "/")
    return f"/mnt/{drive}/{rest}"


def percentile(samples: list[float], p: float) -> float:
    if not samples:
        return math.nan
    ordered = sorted(samples)
    return ordered[min(len(ordered) - 1, math.ceil(p / 100.0 * len(ordered)) - 1)]


def summarize(samples: list[float]) -> dict[str, float | int]:
    return {
        "events": len(samples),
        "mean_ms": statistics.mean(samples),
        "p50_ms": percentile(samples, 50),
        "p95_ms": percentile(samples, 95),
        "max_ms": max(samples),
    }


def configure_netem(distro: str, interface: str, delay_ms: float, loss_percent: float) -> None:
    if delay_ms == 0 and loss_percent == 0:
        command = f"tc qdisc del dev {interface} root 2>/dev/null || true"
    else:
        parts = []
        if delay_ms:
            parts.append(f"delay {delay_ms:g}ms")
        if loss_percent:
            parts.append(f"loss {loss_percent:g}%")
        command = f"tc qdisc replace dev {interface} root netem {' '.join(parts)}"
    result = run_wsl(["sh", "-lc", command], distro)
    if result.returncode != 0:
        raise RuntimeError(f"failed to configure WSL netem: {result.stderr.strip()}")


def clear_netem(distro: str, interface: str) -> None:
    run_wsl(["sh", "-lc", f"tc qdisc del dev {interface} root 2>/dev/null || true"], distro)


def wsl_host(distro: str) -> str:
    result = run_wsl(["ip", "route"], distro)
    if result.returncode != 0:
        raise RuntimeError(f"could not read WSL routes: {result.stderr.strip()}")
    try:
        return result.stdout.split("default via ", 1)[1].split()[0]
    except IndexError as exc:
        raise RuntimeError(f"could not find WSL default host route in {result.stdout!r}") from exc


def run_trial(
    *,
    mode: str,
    server_script: Path,
    client_script: Path,
    distro: str,
    host: str,
    port: int,
    events: int,
    interval_ms: float,
) -> list[float]:
    proc = subprocess.Popen(
        [sys.executable, str(server_script), str(port), str(events)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        if proc.stdout is None:
            raise RuntimeError("server stdout unavailable")
        ready = proc.stdout.readline().strip()
        if ready != "READY":
            raise RuntimeError(f"sequenced-input probe server failed before readiness: {ready!r}")
        client = run_wsl(
            [
                "python3",
                wsl_path(client_script),
                mode,
                host,
                str(port),
                str(events),
                str(interval_ms / 1000.0),
            ],
            distro,
            timeout=max(30.0, events * interval_ms / 1000.0 + 10.0),
        )
        if client.returncode != 0:
            raise RuntimeError(f"WSL probe client failed: {client.stderr.strip()}")
        stdout, stderr = proc.communicate(timeout=18)
    except Exception:
        if proc.poll() is None:
            proc.kill()
        proc.communicate()
        raise
    if proc.returncode != 0:
        raise RuntimeError(f"probe server exited with {proc.returncode}: {stderr.strip()}")
    json_lines = [line for line in stdout.splitlines() if line.startswith("{")]
    if not json_lines:
        raise RuntimeError(f"probe server produced no result: {stdout!r}")
    applied = {
        int(sequence): float(timestamp)
        for sequence, timestamp in json.loads(json_lines[-1])["events"].items()
    }
    if 0 not in applied or len(applied) < events * 0.9:
        raise RuntimeError(f"probe applied only {len(applied)}/{events} events")
    scheduled = [(timestamp - applied[0]) - sequence * interval_ms / 1000.0 for sequence, timestamp in applied.items()]
    # WSL and Windows clocks are not guaranteed to share a perf_counter epoch.
    # Remove the best constant offset; the remaining quantity is transport-induced
    # excess queueing rather than path RTT itself.
    offset = min(scheduled)
    return [max(0.0, value - offset) * 1000.0 for value in scheduled]


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--distro", default="Ubuntu")
    parser.add_argument("--interface", default="eth0")
    parser.add_argument("--delay-ms", type=float, default=25.0)
    parser.add_argument("--loss-percent", type=float, default=5.0)
    parser.add_argument("--events", type=int, default=180)
    parser.add_argument("--interval-ms", type=float, default=25.0)
    parser.add_argument("--trials", type=int, default=3)
    parser.add_argument("--base-port", type=int, default=45991)
    parser.add_argument("--report", default=None)
    args = parser.parse_args()

    configure_netem(args.distro, args.interface, args.delay_ms, args.loss_percent)
    try:
        with tempfile.TemporaryDirectory(prefix="nanoctl-seq-probe-") as temp:
            tempdir = Path(temp)
            server_script = tempdir / "server.py"
            client_script = tempdir / "client.py"
            server_script.write_text(SERVER_SOURCE, encoding="utf-8")
            client_script.write_text(CLIENT_SOURCE, encoding="utf-8")
            host = wsl_host(args.distro)
            pooled: dict[str, list[float]] = {"tcp": [], "seq": []}
            trials = []
            for trial in range(args.trials):
                modes = ["tcp", "seq"] if trial % 2 == 0 else ["seq", "tcp"]
                for mode in modes:
                    samples = run_trial(
                        mode=mode,
                        server_script=server_script,
                        client_script=client_script,
                        distro=args.distro,
                        host=host,
                        port=args.base_port + trial * 2 + (mode == "seq"),
                        events=args.events,
                        interval_ms=args.interval_ms,
                    )
                    pooled[mode].extend(samples)
                    trials.append({"trial": trial, "mode": mode, **summarize(samples)})
                    print(
                        f"{trial + 1}/{args.trials} {mode}: mean={trials[-1]['mean_ms']:.3f} "
                        f"p50={trials[-1]['p50_ms']:.3f} p95={trials[-1]['p95_ms']:.3f} "
                        f"max={trials[-1]['max_ms']:.3f} ms"
                    )
    finally:
        clear_netem(args.distro, args.interface)

    summaries = {mode: summarize(samples) for mode, samples in pooled.items()}
    print("pooled excess queueing:")
    for mode, summary in summaries.items():
        print(
            f"{mode}: mean={summary['mean_ms']:.3f} p50={summary['p50_ms']:.3f} "
            f"p95={summary['p95_ms']:.3f} max={summary['max_ms']:.3f} ms"
        )
    report = {
        "scenario": {
            "delay_ms": args.delay_ms,
            "loss_percent": args.loss_percent,
            "events_per_trial": args.events,
            "interval_ms": args.interval_ms,
            "trials": args.trials,
            "metric": "sequence-applied excess queueing after constant clock/cadence offset removal",
        },
        "pooled": summaries,
        "trials": trials,
    }
    if args.report:
        Path(args.report).write_text(json.dumps(report, indent=2), encoding="utf-8")
        print(f"report: {args.report}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
