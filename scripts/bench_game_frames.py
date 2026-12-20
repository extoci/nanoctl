#!/usr/bin/env python3
"""Compare matched PresentMon --v1_metrics captures of one game replay."""

import argparse
import csv
import json
import math
from pathlib import Path


def summarize(intervals):
    if len(intervals) < 100:
        raise ValueError("need at least 100 intervals to report p99")
    ordered = sorted(intervals)
    return {
        "intervals": len(ordered),
        "fps": round(1000 * len(ordered) / math.fsum(ordered), 2),
        "p95_ms": ordered[math.ceil(0.95 * len(ordered)) - 1],
        "p99_ms": ordered[math.ceil(0.99 * len(ordered)) - 1],
        "max_ms": ordered[-1],
    }


def read_trace(lines):
    reader = csv.DictReader(lines)
    columns = {s.strip().lower(): s for s in reader.fieldnames or []}
    required = {"application", "processid", "swapchainaddress", "dropped",
                "msbetweenpresents", "msbetweendisplaychange"}
    if not required <= columns.keys():
        raise ValueError("use PresentMon --v1_metrics with display tracking enabled")
    source = None
    submitted = []
    displayed = []
    drops = 0
    seen_display = False
    for row in reader:
        def field(name):
            value = row.get(columns[name])
            if not value or not value.strip():
                raise ValueError(f"line {reader.line_num} has no {name}")
            return value.strip()

        identity = (field("application").casefold(), field("processid"), field("swapchainaddress"))
        if source is not None and source != identity:
            raise ValueError("select a single process and swap chain per capture")
        # The first interval can start before recording, including after a long pause.
        if source is not None:
            submitted.append(float(field("msbetweenpresents")))
        source = identity
        dropped = field("dropped")
        if dropped == "1":
            drops += 1
        elif dropped == "0":
            if seen_display:
                displayed.append(float(field("msbetweendisplaychange")))
            seen_display = True
        else:
            raise ValueError(f"invalid Dropped flag on line {reader.line_num}")
    if source is None:
        raise ValueError("empty capture")
    if any(not math.isfinite(t) or t <= 0 for t in submitted + displayed):
        raise ValueError("expected positive, finite frame intervals")
    return {
        "game": source[0],
        "seconds": round(math.fsum(submitted) / 1000, 3),
        "submitted": summarize(submitted),
        "displayed": summarize(displayed),
        "dropped_percent": round(100 * drops / (len(submitted) + 1), 3),
    }


def compare(paths, seconds=60):
    if seconds <= 0:
        raise ValueError("expected duration must be positive")
    results = {}
    for label, path in paths.items():
        try:
            with path.open(encoding="utf-8-sig", newline="") as lines:
                results[label] = read_trace(lines)
            actual = results[label]["seconds"]
            if abs(actual - seconds) > seconds * 0.05:
                raise ValueError(f"recorded {actual}s, expected {seconds}s within 5%")
        except (ValueError, csv.Error, OSError) as exc:
            raise ValueError(f"{path} - {exc}") from exc
    if len({r["game"] for r in results.values()}) != 1:
        raise ValueError("captures must use the same game executable")
    durations = [r["seconds"] for r in results.values()]
    if max(durations) > min(durations) * 1.05:
        raise ValueError("capture lengths differ by more than 5%")
    return results


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seconds", type=int, default=60, help="expected capture duration (default 60)")
    for name in ("local", "stream", "lab"):
        parser.add_argument(name, type=Path)
    try:
        args = parser.parse_args()
        paths = {"local": args.local, "stream": args.stream, "lab": args.lab}
        print(json.dumps(compare(paths, args.seconds), indent=2))
    except ValueError as error:
        parser.error(str(error))
