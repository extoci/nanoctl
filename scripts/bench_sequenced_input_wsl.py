"""Compare ordered TCP input with sequenced TCP+UDP input through WSL netem.

The WSL VM is the sending viewer and this Windows machine is the receiving host.
Outbound netem impairment inside WSL therefore affects client-to-host input
packets directly. The receiver applies input-wire sequence ordering before
recording an event: a fast out-of-order UDP copy is buffered until earlier
sequences arrive, matching the nanoctl host. Reports are excess queueing in
milliseconds from the actual first send call to sequence application, after
removing the best constant clock offset and minimum path delay.

Example:
    python scripts/bench_sequenced_input_wsl.py --loss-percent 5 --delay-ms 25
"""

from __future__ import annotations

import argparse
from contextlib import contextmanager
import json
import math
import os
import re
import statistics
import subprocess
import sys
import tempfile
import time
import uuid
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
import json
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
sent = {}
for index in range(count):
    target = started + index * interval
    while True:
        remaining = target - time.perf_counter()
        if remaining <= 0:
            break
        if remaining > 0.002:
            time.sleep(remaining - 0.001)
    payload = str(index).encode() + b"\n"
    sent[index] = time.perf_counter()
    tcp.sendall(payload)
    if udp is not None:
        udp.sendto(payload, (host, port))
print(json.dumps({"sends": sent}), flush=True)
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


def checked_wsl(args: list[str], distro: str) -> str:
    result = run_wsl(args, distro)
    if result.returncode != 0:
        raise RuntimeError(f"WSL command failed: {args!r}: {result.stderr.strip()}")
    return result.stdout


def tc_entries(kind: str, output: str) -> list[dict]:
    text = output.strip()
    if not text:
        return []
    try:
        return json.loads(text)
    except json.JSONDecodeError:
        if kind != "class":
            raise
    entries = []
    for line in text.splitlines():
        parts = line.split()
        if len(parts) >= 3 and parts[0] == "class":
            entries.append({"kind": parts[1], "handle": parts[2], "root": "root" in parts})
        else:
            entries.append({"kind": "unknown", "raw": line})
    return entries


def policy(distro: str, interface: str) -> dict:
    return {
        kind: tc_entries(kind, checked_wsl(["tc", "-json", kind, "show", "dev", interface], distro))
        for kind in ("qdisc", "class", "filter")
    }


def is_default_policy(state: dict) -> bool:
    qdiscs = state["qdisc"]
    roots = [qdisc for qdisc in qdiscs if qdisc.get("root") is True]
    children = [qdisc for qdisc in qdiscs if qdisc.get("root") is not True]
    default_qdiscs = (
        len(roots) == 1
        and roots[0].get("handle") == "0:"
        and (
            roots[0].get("kind") == "noqueue" and not children
            or roots[0].get("kind") == "mq"
            and all(qdisc.get("kind") == "pfifo_fast" for qdisc in children)
        )
    )
    default_classes = all(entry.get("kind") == "mq" and entry.get("root") is True for entry in state["class"])
    return default_qdiscs and default_classes and not state["filter"]


def parse_gemodel(value: str) -> list[str]:
    try:
        parts = [float(part.strip().removesuffix("%")) for part in value.split(",")]
    except ValueError as exc:
        raise ValueError("gemodel parameters must be comma-separated percentages") from exc
    if len(parts) != 4 or any(not math.isfinite(part) or not 0 <= part <= 100 for part in parts):
        raise ValueError("gemodel requires four percentages from 0 to 100")
    return [f"{part:g}%" for part in parts]


@contextmanager
def netem(distro: str, interface: str, delay_ms: float, loss_percent: float, gemodel: list[str] | None = None):
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.:-]{0,14}", interface):
        raise ValueError("invalid interface name")
    if not math.isfinite(delay_ms) or not 0 <= delay_ms <= 1000:
        raise ValueError("delay must be from 0 to 1000 ms")
    if not math.isfinite(loss_percent) or not 0 <= loss_percent <= 100:
        raise ValueError("loss must be from 0 to 100 percent")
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
            if delay_ms or loss_percent or gemodel:
                args = ["tc", "qdisc", "replace", "dev", interface, "root", "handle", handle, "netem"]
                if delay_ms:
                    args.extend(["delay", f"{delay_ms:g}ms"])
                if gemodel:
                    args.extend(["loss", "gemodel", *gemodel])
                elif loss_percent:
                    args.extend(["loss", f"{loss_percent:g}%"])
                # replace is safe only after proving that the current policy is the kernel default.
                attempted = True
                checked_wsl(args, distro)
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


def excess_queueing(applied: dict[int, float], sent: dict[int, float]) -> list[float]:
    if not applied or not applied.keys() <= sent.keys():
        raise RuntimeError("missing actual send timestamps")
    delays = [timestamp - sent[sequence] for sequence, timestamp in applied.items()]
    if any(not math.isfinite(value) for value in delays):
        raise RuntimeError("invalid probe timestamps")
    # Windows and WSL perf_counter epochs can differ. The minimum also removes
    # constant path delay, leaving excess time after the first TCP send call.
    offset = min(delays)
    return [max(0.0, value - offset) * 1000.0 for value in delays]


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
    sent = {
        int(sequence): float(timestamp)
        for sequence, timestamp in json.loads(client.stdout)["sends"].items()
    }
    if set(sent) != set(range(events)):
        raise RuntimeError("incomplete actual send timestamps")
    return excess_queueing(applied, sent)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--distro", default="Ubuntu")
    parser.add_argument("--interface", default="eth0")
    parser.add_argument("--delay-ms", type=float, default=25.0)
    loss_group = parser.add_mutually_exclusive_group()
    loss_group.add_argument("--loss-percent", type=float, default=5.0)
    loss_group.add_argument("--loss-gemodel", type=parse_gemodel, metavar="P,R,ONE_MINUS_H,K", help="use correlated burst loss, for example 2,50,90,0")
    parser.add_argument("--events", type=int, default=180)
    parser.add_argument("--interval-ms", type=float, default=25.0)
    parser.add_argument("--trials", type=int, default=3)
    parser.add_argument("--base-port", type=int, default=45991)
    parser.add_argument("--report", default=None)
    args = parser.parse_args()

    with netem(args.distro, args.interface, args.delay_ms, args.loss_percent, args.loss_gemodel):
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

    summaries = {mode: summarize(samples) for mode, samples in pooled.items()}
    print("pooled excess queueing, first TCP send call to sequence application:")
    for mode, summary in summaries.items():
        print(
            f"{mode}: mean={summary['mean_ms']:.3f} p50={summary['p50_ms']:.3f} "
            f"p95={summary['p95_ms']:.3f} max={summary['max_ms']:.3f} ms"
        )
    report = {
        "scenario": {
            "delay_ms": args.delay_ms,
            "loss_percent": args.loss_percent,
            "loss_gemodel": args.loss_gemodel,
            "events_per_trial": args.events,
            "interval_ms": args.interval_ms,
            "trials": args.trials,
            "metric": "first TCP send call to sequence application, excess after constant clock offset and minimum path delay removal",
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
