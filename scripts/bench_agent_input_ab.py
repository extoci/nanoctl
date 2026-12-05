#!/usr/bin/env python3
"""Repeatable A/B runner for the Windows gaming input benchmark.

Builds baseline and candidate agent test binaries in detached worktrees, copies
both binaries once, then alternates benchmark executions without further source
or target-dir mutation. Reports the loaded gaming scenario plus regression
metrics for keys and pointer motion.

Example:
    python scripts/bench_agent_input_ab.py --base-ref origin/master         --candidate-ref <commit-or-branch> --blocks 4
"""

import argparse
import json
import math
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

SCENARIO = "gaming_video_1080p60_25mbps_motion120hz"
METRICS = [
    "mouse_down_host_queue_ms",
    "mouse_up_host_queue_ms",
    "key_down_host_queue_ms",
    "key_up_host_queue_ms",
    "pointer_udp_ms",
    "isolated_relative_raw_input_udp_ms",
]


def run(cmd, cwd=None, env=None, check=True):
    result = subprocess.run(
        [str(part) for part in cmd],
        cwd=cwd,
        env=env,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    if check and result.returncode != 0:
        raise RuntimeError(f"command failed ({result.returncode}): {cmd}\n{result.stdout}")
    return result.stdout


def reset_worktree(repo, path, ref):
    if path.exists():
        run(["git", "worktree", "remove", "--force", str(path)], cwd=repo)
    run(["git", "worktree", "add", "--detach", str(path), ref], cwd=repo)


def build_binary(worktree, shared_target, out_path):
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(shared_target)
    output = run(
        [
            "cargo",
            "test",
            "--release",
            "--manifest-path",
            worktree / "crates" / "nanoctl-agent" / "Cargo.toml",
            "--features",
            "media",
            "--no-run",
        ],
        cwd=worktree,
        env=env,
    )
    matches = re.findall(r"Executable unittests .*?\(([^()]*nanoctl-[^()]+\.exe)\)", output)
    if matches:
        binary = Path(matches[-1])
    else:
        deps = shared_target / "release" / "deps"
        candidates = sorted(deps.glob("nanoctl-*.exe"), key=lambda p: p.stat().st_mtime)
        if not candidates:
            raise RuntimeError(f"no agent test executable found in {deps}\n{output}")
        binary = candidates[-1]
    out_path.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(binary, out_path)
    return binary


def percentile(sorted_values, p):
    if not sorted_values:
        return math.nan
    return sorted_values[math.ceil((len(sorted_values) - 1) * p)]


def stats(samples):
    values = sorted(samples)
    return {
        "count": len(values),
        "mean_ms": sum(values) / len(values) if values else math.nan,
        "p50_ms": percentile(values, 0.50),
        "p95_ms": percentile(values, 0.95),
        "max_ms": values[-1] if values else math.nan,
    }


def run_benchmark(binary, output_json, timeout=30):
    env = os.environ.copy()
    env["NANOCTL_INPUT_BENCH_OUT"] = str(output_json)
    started = time.time()
    result = subprocess.run(
        [
            str(binary),
            "windows_gaming_input_latency_benchmark",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ],
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        env=env,
        timeout=timeout,
    )
    if result.returncode != 0 or not output_json.exists():
        raise RuntimeError(f"benchmark failed ({result.returncode}) for {binary}\n{result.stdout}")
    data = json.loads(output_json.read_text())
    data["elapsed_seconds"] = time.time() - started
    return data


def extract(data):
    scenario = data["scenarios"][SCENARIO]
    return {metric: scenario[metric] for metric in METRICS}


def paired_block_comparison(runs):
    """Compare like-with-like within each interleaved block.

    Pooling alone can hide slow machine drift. Since every block runs
    baseline/candidate/candidate/baseline, the per-block mean ratios are the
    strongest consistency signal in this report.
    """
    result = {}
    blocks = sorted({run_data["block"] for run_data in runs})
    for metric in METRICS:
        deltas = []
        for block in blocks:
            means = {}
            for side in ("baseline", "candidate"):
                samples = [
                    sample
                    for run_data in runs
                    if run_data["block"] == block and run_data["side"] == side
                    for sample in run_data["metrics"][metric]
                ]
                if samples:
                    means[side] = sum(samples) / len(samples)
            if means.get("baseline"):
                deltas.append((means["candidate"] / means["baseline"] - 1.0) * 100.0)
        if deltas:
            ordered = sorted(deltas)
            result[metric] = {
                "mean_delta_percent_by_block": deltas,
                "median_delta_percent": ordered[len(ordered) // 2]
                if len(ordered) % 2
                else (ordered[len(ordered) // 2 - 1] + ordered[len(ordered) // 2]) / 2.0,
                "blocks_improved": sum(delta < 0.0 for delta in deltas),
                "blocks_regressed": sum(delta > 0.0 for delta in deltas),
                "block_count": len(deltas),
            }
    return result


def paired_block_comparison(runs):
    """Compare like-with-like within each interleaved block.

    Pooling alone can hide slow machine drift. Since every block runs
    baseline/candidate/candidate/baseline, the per-block mean ratios are the
    strongest consistency signal in this report.
    """
    result = {}
    blocks = sorted({run_data["block"] for run_data in runs})
    for metric in METRICS:
        deltas = []
        for block in blocks:
            means = {}
            for side in ("baseline", "candidate"):
                samples = [
                    sample
                    for run_data in runs
                    if run_data["block"] == block and run_data["side"] == side
                    for sample in run_data["metrics"][metric]
                ]
                if samples:
                    means[side] = sum(samples) / len(samples)
            if means.get("baseline"):
                deltas.append((means["candidate"] / means["baseline"] - 1.0) * 100.0)
        if deltas:
            ordered = sorted(deltas)
            result[metric] = {
                "mean_delta_percent_by_block": deltas,
                "median_delta_percent": ordered[len(ordered) // 2]
                if len(ordered) % 2
                else (ordered[len(ordered) // 2 - 1] + ordered[len(ordered) // 2]) / 2.0,
                "blocks_improved": sum(delta < 0.0 for delta in deltas),
                "blocks_regressed": sum(delta > 0.0 for delta in deltas),
                "block_count": len(deltas),
            }
    return result


def compare_runs(runs):
    pooled = {}
    for side in ("baseline", "candidate"):
        side_runs = [run_data for run_data in runs if run_data["side"] == side]
        pooled[side] = {}
        for metric in METRICS:
            samples = [
                sample
                for run_data in side_runs
                for sample in run_data["metrics"][metric]
            ]
            pooled[side][metric] = stats(samples)

    comparison = {}
    for metric in METRICS:
        comparison[metric] = {}
        for key in ("mean_ms", "p50_ms", "p95_ms", "max_ms"):
            base = pooled["baseline"][metric][key]
            candidate = pooled["candidate"][metric][key]
            comparison[metric][key] = {
                "delta_ms": candidate - base,
                "delta_percent": (candidate / base - 1.0) * 100.0 if base else math.nan,
            }
    return pooled, comparison


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo", default=Path(__file__).resolve().parents[1])
    parser.add_argument("--base-ref", required=True)
    parser.add_argument("--candidate-ref", required=True)
    parser.add_argument("--blocks", type=int, default=3, help="base/candidate/candidate/base blocks")
    parser.add_argument("--report", default=None)
    args = parser.parse_args()

    repo = Path(args.repo).resolve()
    root = Path.home() / ".devin-agent-input-ab"
    base_tree = root / "base-src"
    candidate_tree = root / "candidate-src"
    shared_target = root / "cargo-target"
    bin_dir = root / "bin"
    results_dir = root / "results"
    for directory in (root, shared_target, bin_dir, results_dir):
        directory.mkdir(parents=True, exist_ok=True)

    print(f"preparing baseline={args.base_ref}")
    reset_worktree(repo, base_tree, args.base_ref)
    print(f"preparing candidate={args.candidate_ref}")
    reset_worktree(repo, candidate_tree, args.candidate_ref)

    print("building baseline and candidate once; later runs execute copied binaries")
    base_exe = bin_dir / "baseline.exe"
    candidate_exe = bin_dir / "candidate.exe"
    print(f"baseline binary: {build_binary(base_tree, shared_target, base_exe)}")
    print(f"candidate binary: {build_binary(candidate_tree, shared_target, candidate_exe)}")

    sequence = []
    for block in range(args.blocks):
        sequence.extend(
            [
                ("baseline", base_exe, block, 0),
                ("candidate", candidate_exe, block, 0),
                ("candidate", candidate_exe, block, 1),
                ("baseline", base_exe, block, 1),
            ]
        )

    runs = []
    for ordinal, (side, binary, block, replication) in enumerate(sequence):
        output_json = results_dir / f"{ordinal:02d}-{side}-b{block}r{replication}.json"
        data = run_benchmark(binary, output_json)
        metrics = extract(data)
        row = {
            "side": side,
            "ordinal": ordinal,
            "block": block,
            "replication": replication,
            "metrics": metrics,
            "elapsed_seconds": data["elapsed_seconds"],
        }
        runs.append(row)
        down = stats(metrics["mouse_down_host_queue_ms"])
        print(
            f"{ordinal + 1}/{len(sequence)} {side}: mouse-down "
            f"mean={down['mean_ms']:.3f} p50={down['p50_ms']:.3f} "
            f"p95={down['p95_ms']:.3f} max={down['max_ms']:.3f} ms"
        )

    pooled, comparison = compare_runs(runs)
    paired_blocks = paired_block_comparison(runs)
    paired_blocks = paired_block_comparison(runs)
    report = {
        "schema_version": 1,
        "base_ref": args.base_ref,
        "candidate_ref": args.candidate_ref,
        "scenario": SCENARIO,
        "sequence": "baseline/candidate/candidate/baseline blocks",
        "pooled": pooled,
        "candidate_minus_baseline": comparison,
        "paired_block_mean_delta_percent": paired_blocks,
        "runs": runs,
    }
    report_path = Path(args.report) if args.report else results_dir / "report.json"
    report_path.write_text(json.dumps(report, indent=2))
    print("pooled candidate-minus-baseline percentages:")
    for metric in METRICS:
        row = comparison[metric]
        paired = paired_blocks.get(metric, {})
        print(
            f"{metric}: mean={row['mean_ms']['delta_percent']:+.1f}% "
            f"p50={row['p50_ms']['delta_percent']:+.1f}% "
            f"p95={row['p95_ms']['delta_percent']:+.1f}% "
            f"paired-median={paired.get('median_delta_percent', math.nan):+.1f}% "
            f"blocks improved/regressed={paired.get('blocks_improved', 0)}/{paired.get('blocks_regressed', 0)}"
        )
    print(f"report: {report_path}")


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(f"error: {error}", file=sys.stderr)
        sys.exit(1)
