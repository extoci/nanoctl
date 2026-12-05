"""Measure TCP_NODELAY effects through a WSL netem-delayed link.

This Windows-side harness uses the WSL VM as the remote endpoint and applies
outbound netem delay inside WSL. The delay primarily postpones TCP ACKs, which
is exactly the condition that makes Nagle batch small interactive writes.

Example:
    python scripts/bench_tcp_nodelay_wsl.py --ack-delay-ms 100
"""

from __future__ import annotations

import argparse
from contextlib import contextmanager
import json
import math
import os
import queue
import re
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from pathlib import Path

SERVER_SOURCE = r'''
import json
import os
import socket
import sys
import time
from pathlib import Path

port, count = int(sys.argv[1]), int(sys.argv[2])
token, pidfile, lifetime = sys.argv[3], Path(sys.argv[4]), float(sys.argv[5])
# The outer WSL timeout also bounds a stalled Python process.
deadline = time.monotonic() + lifetime
pidfile.write_text(json.dumps({"pid": os.getpid(), "token": token}))
try:
    with socket.socket() as listener:
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        listener.settimeout(min(5, lifetime))
        listener.bind(("0.0.0.0", port))
        listener.listen(1)
        print("READY", flush=True)
        conn, _ = listener.accept()
        with conn:
            buf, times, t0 = b"", [], None
            while len(times) < count:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError("probe lifetime expired")
                conn.settimeout(min(5, remaining))
                chunk = conn.recv(65536)
                if not chunk:
                    break
                if t0 is None:
                    t0 = time.perf_counter()
                now = time.perf_counter() - t0
                buf += chunk
                if len(buf) > 65536:
                    raise ValueError("probe line exceeds bound")
                while b"\n" in buf:
                    line, buf = buf.split(b"\n", 1)
                    if line:
                        if line != f"event-{len(times):04d}".encode("ascii"):
                            raise ValueError("unexpected probe event")
                        times.append(now)
            if len(times) != count:
                raise ValueError("incomplete event delivery")
            print(json.dumps({"times": times}), flush=True)
finally:
    pidfile.unlink(missing_ok=True)
'''

STOP_SOURCE = r'''
import json, os, signal, sys, time
from pathlib import Path
path, token = Path(sys.argv[1]), sys.argv[2]
if path.exists():
    owner = json.loads(path.read_text())
    if owner["token"] != token:
        raise RuntimeError("endpoint owner changed")
    pid = int(owner["pid"])
    proc = Path(f"/proc/{pid}/cmdline")
    if proc.exists() and token.encode() in proc.read_bytes().split(b"\0"):
        # pidfds keep a reused PID from receiving our termination signal.
        fd = None
        try:
            fd = os.pidfd_open(pid)
            if proc.exists() and token.encode() in proc.read_bytes().split(b"\0"):
                signal.pidfd_send_signal(fd, signal.SIGTERM)
                import select
                if not select.select([fd], [], [], 2)[0]:
                    signal.pidfd_send_signal(fd, signal.SIGKILL)
                    if not select.select([fd], [], [], 2)[0]:
                        raise RuntimeError("WSL endpoint survived termination")
        except ProcessLookupError:
            pass
        finally:
            if fd is not None:
                os.close(fd)
    path.unlink(missing_ok=True)
'''

LOCK_SOURCE = r'''
import sys
from pathlib import Path
path, token, action = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
if action == "acquire":
    path.mkdir()
    try:
        (path / "owner").write_text(token)
    except BaseException:
        path.rmdir()
        raise
else:
    if (path / "owner").read_text() != token:
        raise RuntimeError("network probe lock owner changed")
    (path / "owner").unlink()
    path.rmdir()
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
        [wsl_executable(), "-d", distro, "-u", "root", "--",
         "timeout", "--signal=TERM", "--kill-after=1s", "8s", *args],
        capture_output=True,
        text=True,
        timeout=10,
        **kwargs,
    )


def validate_interface(interface: str) -> str:
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.:-]{0,14}", interface):
        raise ValueError("invalid interface name")
    return interface


def checked_wsl(args, distro):
    result = run_wsl(args, distro)
    if result.returncode != 0:
        raise RuntimeError(f"WSL command failed: {args!r}: {result.stderr.strip()}")
    return result.stdout


def policy(distro, interface):
    validate_interface(interface)
    return {kind: json.loads(checked_wsl(["tc", "-json", kind, "show", "dev", interface], distro))
            for kind in ("qdisc", "class", "filter")}


def is_default_policy(state):
    qdiscs = state["qdisc"]
    return (len(qdiscs) == 1 and qdiscs[0].get("kind") == "noqueue"
            and qdiscs[0].get("root") is True and qdiscs[0].get("handle") == "0:"
            and not state["class"] and not state["filter"])


@contextmanager
def ack_delay(distro: str, interface: str, delay_ms: float):
    validate_interface(interface)
    if not math.isfinite(delay_ms) or not 0 <= delay_ms <= 1000:
        raise ValueError("ACK delay must be from 0 to 1000 ms")
    token = uuid.uuid4().hex
    handle = f"{int(token[:4], 16) % 65534 + 1:x}:"
    lock_path = f"/run/lock/nanoctl-netem-{interface}"
    checked_wsl(["python3", "-c", LOCK_SOURCE, lock_path, token, "acquire"], distro)
    attempted = False
    try:
        original = policy(distro, interface)
        if not is_default_policy(original):
            raise RuntimeError("refusing to change an existing custom network policy")
        try:
            attempted = True
            # add refuses a competing qdisc. Never replace another policy.
            checked_wsl(["tc", "qdisc", "add", "dev", interface, "root", "handle", handle,
                         "netem", "delay", f"{delay_ms:g}ms"], distro)
            yield
        finally:
            if attempted:
                current = policy(distro, interface)
                if current != original:
                    qdiscs = current["qdisc"]
                    if (len(qdiscs) != 1 or qdiscs[0].get("kind") != "netem"
                            or qdiscs[0].get("handle") != handle or not qdiscs[0].get("root")
                            or current["class"] or current["filter"]):
                        raise RuntimeError("network policy changed; refusing to remove a qdisc we do not own")
                    checked_wsl(["tc", "qdisc", "del", "dev", interface, "root", "handle", handle], distro)
                    if not is_default_policy(policy(distro, interface)):
                        raise RuntimeError("default qdisc was not restored after probe cleanup")
    finally:
        checked_wsl(["python3", "-c", LOCK_SOURCE, lock_path, token, "release"], distro)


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
        raise RuntimeError("timed out waiting for the WSL TCP probe server") from exc
    if line.strip() != "READY":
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
    validate_interface(interface)
    if count < 1 or count > 1000 or not math.isfinite(interval_ms) or not 1 <= interval_ms <= 1000 or count * interval_ms > 30000:
        raise ValueError("trial must have 1 to 1000 events, a 1 to 1000 ms interval and at most 30 seconds of events")
    token = uuid.uuid4().hex
    pidfile = f"/tmp/nanoctl-tcp-{token}.pid"
    lifetime = count * interval_ms / 1000 + 15
    deadline = time.monotonic() + lifetime
    proc = subprocess.Popen(
        [
            wsl_executable(),
            "-d",
            distro,
            "-u",
            "root",
            "--",
            "timeout", "--signal=TERM", "--kill-after=2s", f"{lifetime:g}s",
            "python3", wsl_path(server_script),
            str(port),
            str(count), token, pidfile, str(lifetime),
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
                remaining_budget = deadline - time.monotonic()
                if remaining_budget <= 0:
                    raise TimeoutError("TCP probe deadline expired")
                sock.settimeout(min(5, remaining_budget))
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
        stdout, stderr = proc.communicate(timeout=max(0.1, min(10, deadline - time.monotonic())))
    finally:
        # wsl.exe is only a launcher. Stop the Linux endpoint independently.
        try:
            checked_wsl(["python3", "-c", STOP_SOURCE, pidfile, token], distro)
        finally:
            if proc.poll() is None:
                proc.kill()
            try:
                proc.communicate(timeout=5)
            except subprocess.TimeoutExpired as error:
                raise RuntimeError(f"WSL launcher did not stop; endpoint has a {lifetime:g}s lifetime") from error
    if proc.returncode != 0:
        raise RuntimeError(f"WSL TCP probe server exited with {proc.returncode}: {stderr.strip()}")
    json_lines = [line for line in stdout.splitlines() if line.startswith("{")]
    if not json_lines:
        raise RuntimeError(f"WSL TCP probe server produced no result: {stdout!r}")
    times = [float(value) for value in json.loads(json_lines[-1])["times"]]
    if (len(times) != count or any(not math.isfinite(value) or value < 0 for value in times)
            or any(a > b for a, b in zip(times, times[1:]))):
        raise RuntimeError("incomplete or invalid TCP probe result")
    return times


def wsl_host(distro: str, interface: str) -> str:
    validate_interface(interface)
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

    validate_interface(args.interface)
    if not 1 <= args.port <= 65535 or not 1 <= args.blocks <= 20:
        raise ValueError("port must be from 1 to 65535 and blocks from 1 to 20")
    if not 1 <= args.events <= 1000 or not math.isfinite(args.interval_ms) or not 1 <= args.interval_ms <= 1000 or args.events * args.interval_ms > 30000:
        raise ValueError("invalid bounded event schedule")

    with tempfile.TemporaryDirectory(prefix="nanoctl-nagle-probe-") as temp:
        server_script = Path(temp) / "tcp_probe_server.py"
        server_script.write_text(SERVER_SOURCE, encoding="utf-8")
        trials = []
        with ack_delay(args.distro, args.interface, args.ack_delay_ms):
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
